use super::*;

const RAM_SIZE: usize = 0x10000;
const ARAM_SIZE: usize = 0x10000;

fn w16(mem: &mut [u8], addr: usize, v: u16) {
    mem[addr..addr + 2].copy_from_slice(&v.to_be_bytes());
}

fn w32(mem: &mut [u8], addr: usize, v: u32) {
    w16(mem, addr, (v >> 16) as u16);
    w16(mem, addr + 2, v as u16);
}

fn r16(mem: &[u8], addr: usize) -> u16 {
    u16::from_be_bytes([mem[addr], mem[addr + 1]])
}

fn r32(mem: &[u8], addr: usize) -> u32 {
    ((r16(mem, addr) as u32) << 16) | r16(mem, addr + 2) as u32
}

fn apply(ram: &mut [u8], writes: &[(u32, Vec<u8>)]) {
    for (addr, bytes) in writes {
        let a = *addr as usize;
        ram[a..a + bytes.len()].copy_from_slice(bytes);
    }
}

/// Basic running voice: unity envelope and L/R volume, SRC none at ratio 1.0.
struct PbSpec {
    format: u16,
    loop_flag: u16,
    loop_addr: u32,
    end: u32,
    cur: u32,
}

fn make_pb(ram: &mut [u8], at: usize, next: u32, s: &PbSpec) {
    ram[at..at + PB_SIZE].fill(0);
    w32(ram, at + pb::NEXT, next);
    w32(ram, at + 0x04, 0x8000_0000 | at as u32);
    w16(ram, at + pb::SRC_SELECT, SRC_NONE);
    w16(ram, at + pb::STATE, STATE_RUNNING);
    w16(ram, at + pb::MIX, 0x8000); // vL
    w16(ram, at + pb::MIX + 4, 0x8000); // vR
    w16(ram, at + pb::VE_VOL, 0x8000);
    w16(ram, at + pb::LOOP_FLAG, s.loop_flag);
    w16(ram, at + pb::FORMAT, s.format);
    w32(ram, at + pb::LOOP_ADDR, s.loop_addr);
    w32(ram, at + pb::END_ADDR, s.end);
    w32(ram, at + pb::CUR_ADDR, s.cur);
    w32(ram, at + pb::RATIO, 0x0001_0000);
    if s.format == FORMAT_PCM16 {
        w16(ram, at + 0x9E, 0x0800); // gain, as AXSetVoiceAddr sets it
    }
}

fn frame_for(pb: usize) -> Frame {
    Frame {
        pb_list: pb as u32,
        process_pbs: true,
        ..Default::default()
    }
}

fn left(out: &[i16]) -> Vec<i16> {
    out.iter().step_by(2).copied().collect()
}

fn setup() -> (Vec<u8>, Vec<u8>) {
    (vec![0u8; RAM_SIZE], vec![0u8; ARAM_SIZE])
}

#[test]
fn adpcm_one_shot_decodes_and_stops() {
    let (mut ram, mut aram) = setup();
    // One 8-byte ADPCM frame at ARAM 0x100: header (coef 0, scale 2^2), 14 nibbles.
    let nibbles: [u8; 14] = [1, 2, 3, 0xF, 7, 8, 0, 1, 1, 1, 0xE, 2, 3, 4];
    aram[0x100] = 0x02;
    for (i, pair) in nibbles.chunks(2).enumerate() {
        aram[0x101 + i] = (pair[0] << 4) | pair[1];
    }
    let start = 0x100 * 2 + 2; // dcs.c: address * 2 + 2
    let end = (0x100 + 8) * 2 - 1;
    make_pb(
        &mut ram,
        0x1000,
        0,
        &PbSpec {
            format: FORMAT_ADPCM,
            loop_flag: 0,
            loop_addr: start,
            end,
            cur: start,
        },
    );
    w16(&mut ram, 0x1000 + pb::PRED_SCALE, 0x02);

    let mut m = Mixer::new();
    let (out, writes) = m.mix_frame(&ram, &aram, &frame_for(0x1000));
    let expect: Vec<i16> = nibbles
        .iter()
        .map(|&n| ((((n as i8) << 4) >> 4) as i16) * 4)
        .collect();
    let l = left(&out);
    assert_eq!(&l[..14], &expect[..]);
    assert!(l[14..].iter().all(|&s| s == 0));
    assert_eq!(out[1], expect[0]); // right channel too

    apply(&mut ram, &writes);
    assert_eq!(r16(&ram, 0x1000 + pb::STATE), STATE_STOPPED);
    assert_eq!(r32(&ram, 0x1000 + pb::CUR_ADDR), end);
    assert_eq!(r16(&ram, 0x1000 + pb::YN1) as i16, *expect.last().unwrap());
    assert_eq!(r16(&ram, 0x1000 + pb::YN2) as i16, expect[12]);

    // Stopped voice is skipped next frame.
    let (out, writes) = m.mix_frame(&ram, &aram, &frame_for(0x1000));
    assert!(out.iter().all(|&s| s == 0));
    assert!(writes.is_empty());
}

fn looping_adpcm(voice_type: u16) -> Vec<i16> {
    let (mut ram, mut aram) = setup();
    // Coef pair 1 = (1.0, 0): every sample is previous + nibble. Header 0x10, nibbles all 1.
    aram[0x200] = 0x10;
    aram[0x201..0x208].fill(0x11);
    let start = 0x200 * 2 + 2;
    let end = 0x208 * 2 - 1;
    make_pb(
        &mut ram,
        0x1000,
        0,
        &PbSpec {
            format: FORMAT_ADPCM,
            loop_flag: 1,
            loop_addr: start,
            end,
            cur: start,
        },
    );
    w16(&mut ram, 0x1000 + pb::TYPE, voice_type);
    w16(&mut ram, 0x1000 + pb::COEFS + 4, 0x0800);
    w16(&mut ram, 0x1000 + pb::PRED_SCALE, 0x10);
    w16(&mut ram, 0x1000 + pb::LOOP_PRED_SCALE, 0x10);
    w16(&mut ram, 0x1000 + pb::LOOP_YN1, 100);
    let mut m = Mixer::new();
    let (out, writes) = m.mix_frame(&ram, &aram, &frame_for(0x1000));
    apply(&mut ram, &writes);
    assert_eq!(r16(&ram, 0x1000 + pb::STATE), STATE_RUNNING);
    // 160 samples = 11 loops of 14 + 6.
    assert_eq!(r32(&ram, 0x1000 + pb::CUR_ADDR), start + 6);
    left(&out)
}

#[test]
fn adpcm_loop_reloads_predictor_context() {
    let l = looping_adpcm(0);
    let first: Vec<i16> = (1..=14).collect();
    assert_eq!(&l[..14], &first[..]);
    // After wrapping, history comes from loop_yn1 = 100.
    let second: Vec<i16> = (101..=114).collect();
    assert_eq!(&l[14..28], &second[..]);
    assert_eq!(&l[28..42], &second[..]);
}

#[test]
fn adpcm_stream_loop_keeps_history() {
    let l = looping_adpcm(1);
    let expect: Vec<i16> = (1..=160).collect();
    assert_eq!(l, expect);
}

fn pcm16_voice(ratio: u32) -> (Vec<i16>, Vec<u8>) {
    let (mut ram, mut aram) = setup();
    for k in 0..1000usize {
        w16(&mut aram, 0x1000 + k * 2, (k as i16 * 10) as u16);
    }
    let base = 0x1000 / 2; // halfword address
    make_pb(
        &mut ram,
        0x1000,
        0,
        &PbSpec {
            format: FORMAT_PCM16,
            loop_flag: 0,
            loop_addr: base,
            end: base + 999,
            cur: base,
        },
    );
    w32(&mut ram, 0x1000 + pb::RATIO, ratio);
    let mut m = Mixer::new();
    let (out, writes) = m.mix_frame(&ram, &aram, &frame_for(0x1000));
    apply(&mut ram, &writes);
    (left(&out), ram)
}

#[test]
fn pcm16_ratio_half() {
    let (l, ram) = pcm16_voice(0x8000);
    assert_eq!(l[0], 0); // first output still on the (empty) history
    for i in 0..79 {
        assert_eq!(l[2 * i + 1], i as i16 * 10);
        assert_eq!(l[2 * i + 2], i as i16 * 10);
    }
    assert_eq!(r32(&ram, 0x1000 + pb::CUR_ADDR), 0x800 + 80);
    assert_eq!(r16(&ram, 0x1000 + pb::FRAC), 0);
    assert_eq!(r16(&ram, 0x1000 + pb::LAST_SAMPLES + 6) as i16, 790);
}

#[test]
fn pcm16_ratio_double() {
    let (l, ram) = pcm16_voice(0x2_0000);
    for (i, &s) in l.iter().enumerate() {
        assert_eq!(s, (2 * i as i16 + 1) * 10);
    }
    assert_eq!(r32(&ram, 0x1000 + pb::CUR_ADDR), 0x800 + 320);
}

#[test]
fn pcm16_linear_interpolates_and_keeps_fraction() {
    let (mut ram, mut aram) = setup();
    for k in 0..300usize {
        w16(&mut aram, k * 2, (k as i16 * 100) as u16);
    }
    make_pb(
        &mut ram,
        0x1000,
        0,
        &PbSpec {
            format: FORMAT_PCM16,
            loop_flag: 0,
            loop_addr: 0,
            end: 299,
            cur: 0,
        },
    );
    w16(&mut ram, 0x1000 + pb::SRC_SELECT, SRC_LINEAR);
    w32(&mut ram, 0x1000 + pb::RATIO, 0x1_4000); // 1.25
    let mut m = Mixer::new();
    let (out, writes) = m.mix_frame(&ram, &aram, &frame_for(0x1000));
    let l = left(&out);
    // Output lags one source sample; slope is 100 per sample, 125 per output.
    for w in l[4..].windows(2) {
        assert_eq!(w[1] - w[0], 125);
    }
    apply(&mut ram, &writes);
    // 160 * 1.25 = 200 samples consumed exactly, fraction back to 0.
    assert_eq!(r32(&ram, 0x1000 + pb::CUR_ADDR), 200);
    assert_eq!(r16(&ram, 0x1000 + pb::FRAC), 0);
}

#[test]
fn pcm8_format_bytes() {
    let (mut ram, mut aram) = setup();
    aram[0x300..0x304].copy_from_slice(&[0x10, 0xF0, 0x7F, 0x80]);
    make_pb(
        &mut ram,
        0x1000,
        0,
        &PbSpec {
            format: FORMAT_PCM8,
            loop_flag: 0,
            loop_addr: 0x300,
            end: 0x303,
            cur: 0x300,
        },
    );
    let (out, writes) = Mixer::new().mix_frame(&ram, &aram, &frame_for(0x1000));
    assert_eq!(&left(&out)[..5], &[0x1000, -0x1000, 0x7F00, -0x8000, 0]);
    apply(&mut ram, &writes);
    assert_eq!(r16(&ram, 0x1000 + pb::STATE), STATE_STOPPED);
}

fn constant_pcm16(ram: &mut [u8], aram: &mut [u8], at: usize, next: u32, value: i16) {
    let base = 0x8000 / 2;
    for k in 0..400usize {
        w16(aram, 0x8000 + k * 2, value as u16);
    }
    make_pb(
        ram,
        at,
        next,
        &PbSpec {
            format: FORMAT_PCM16,
            loop_flag: 1,
            loop_addr: base,
            end: base + 399,
            cur: base,
        },
    );
}

#[test]
fn volume_envelope_and_ramp() {
    let (mut ram, mut aram) = setup();
    constant_pcm16(&mut ram, &mut aram, 0x1000, 0, 10000);
    w16(&mut ram, 0x1000 + pb::MIX, 0x4000); // vL = 0.5
    w16(&mut ram, 0x1000 + pb::MIX + 4, 0x2000); // vR = 0.25
    w16(&mut ram, 0x1000 + pb::MIX + 6, 0x10); // vDeltaR (only with ramp bit)
    w16(&mut ram, 0x1000 + pb::MIXER_CTRL, MIXCTRL_RAMP);
    w16(&mut ram, 0x1000 + pb::VE_DELTA, (-0x80i16) as u16);
    let (out, writes) = Mixer::new().mix_frame(&ram, &aram, &frame_for(0x1000));
    for i in 0..FRAME_SAMPLES {
        let env = 0x8000 - 0x80 * i as i32;
        let s = (10000 * env) >> 15;
        assert_eq!(out[2 * i] as i32, (s * 0x4000) >> 15, "L sample {i}");
        let vr = 0x2000 + 0x10 * i as i32;
        assert_eq!(out[2 * i + 1] as i32, (s * vr) >> 15, "R sample {i}");
    }
    apply(&mut ram, &writes);
    assert_eq!(r16(&ram, 0x1000 + pb::VE_VOL), 0x8000 - 0x80 * 160);
    assert_eq!(r16(&ram, 0x1000 + pb::MIX + 4), 0x2000 + 0x10 * 160);
    assert_eq!(r16(&ram, 0x1000 + pb::MIX), 0x4000);
    // dpop.aL holds the last left contribution.
    assert_eq!(r16(&ram, 0x1000 + pb::DPOP) as i16, out[2 * 159]);
}

#[test]
fn two_voices_sum_and_clamp() {
    let (mut ram, mut aram) = setup();
    constant_pcm16(&mut ram, &mut aram, 0x1000, 0x8000_1100, 30000);
    constant_pcm16(&mut ram, &mut aram, 0x1100, 0, 30000);
    let (out, _) = Mixer::new().mix_frame(&ram, &aram, &frame_for(0x1000));
    assert!(out.iter().all(|&s| s == i16::MAX));

    for k in 0..400usize {
        w16(&mut aram, 0x8000 + k * 2, (-1000i16) as u16);
    }
    let mut m = Mixer::new();
    let (out, _) = m.mix_frame(&ram, &aram, &frame_for(0x1000));
    assert!(out.iter().all(|&s| s == -2000));
    assert_eq!(m.last_voice_count, 2);
}

#[test]
fn linked_list_traversal_skips_stopped() {
    let (mut ram, mut aram) = setup();
    // 0x1000 -> 0x1200 (stopped) -> 0x1400 -> end, using cached virtual addresses.
    constant_pcm16(&mut ram, &mut aram, 0x1000, 0x8000_1200, 1000);
    constant_pcm16(&mut ram, &mut aram, 0x1200, 0x8000_1400, 1000);
    constant_pcm16(&mut ram, &mut aram, 0x1400, 0, 1000);
    w16(&mut ram, 0x1200 + pb::STATE, STATE_STOPPED);
    let mut m = Mixer::new();
    let frame = Frame {
        pb_list: 0x1000,
        ..Default::default()
    };
    let (out, writes) = m.mix_frame(&ram, &aram, &frame);
    assert_eq!(m.last_voice_count, 2);
    assert!(out.iter().all(|&s| s == 2000));
    assert!(writes
        .iter()
        .all(|(a, _)| (0x1000..0x10C0).contains(a) || (0x1400..0x14C0).contains(a)));
    apply(&mut ram, &writes);
    assert_eq!(r32(&ram, 0x1000 + pb::CUR_ADDR), 0x4000 + 160);
    assert_eq!(r32(&ram, 0x1200 + pb::CUR_ADDR), 0x4000);
    assert_eq!(r32(&ram, 0x1400 + pb::CUR_ADDR), 0x4000 + 160);
}

#[test]
fn aux_send_and_return() {
    let (mut ram, mut aram) = setup();
    constant_pcm16(&mut ram, &mut aram, 0x1000, 0, 8000);
    w16(&mut ram, 0x1000 + pb::MIXER_CTRL, MIXCTRL_AUX_A);
    w16(&mut ram, 0x1000 + pb::MIX + 0x08, 0x4000); // vAuxAL
    w16(&mut ram, 0x1000 + pb::MIX + 0x0C, 0x2000); // vAuxAR
                                                    // Processed aux A return buffer: L = 7, R = -3 every sample.
    for i in 0..FRAME_SAMPLES {
        w32(&mut ram, 0x4000 + i * 4, 7);
        w32(&mut ram, 0x4000 + (FRAME_SAMPLES + i) * 4, (-3i32) as u32);
    }
    let frame = Frame {
        pb_list: 0x1000,
        aux_a: Some(AuxBus {
            input: 0x3000,
            output: 0x4000,
        }),
        ..Default::default()
    };
    let (out, writes) = Mixer::new().mix_frame(&ram, &aram, &frame);
    assert_eq!(out[0], 8007);
    assert_eq!(out[1], 7997);
    apply(&mut ram, &writes);
    assert_eq!(r32(&ram, 0x3000) as i32, 4000);
    assert_eq!(r32(&ram, 0x3000 + FRAME_SAMPLES * 4) as i32, 2000);
    assert_eq!(r32(&ram, 0x3000 + 2 * FRAME_SAMPLES * 4) as i32, 0);
}

#[test]
fn studio_depop_fades_into_main() {
    let (mut ram, aram) = setup();
    w32(&mut ram, 0x2000, 320); // dpopL
    w16(&mut ram, 0x2004, (-2i16) as u16);
    let frame = Frame {
        studio: 0x8000_2000 & PHYS_MASK,
        ..Default::default()
    };
    let (out, _) = Mixer::new().mix_frame(&ram, &aram, &frame);
    assert_eq!(out[0], 320);
    assert_eq!(out[2], 318);
    assert_eq!(out[1], 0);
}

#[test]
fn parse_command_list_matches_axcl() {
    let mut ram = vec![0u8; RAM_SIZE];
    // __AXNextFrame in __AXClMode 0 with aux A and aux B callbacks registered.
    let words: [u16; 26] = [
        0x0000, 0x8000, 0x2000, // studio
        0x0007, 0x8000, 0x2100, // sbuffer
        0x0002, 0x8000, 0x3000, // PB list
        0x0003, // process PBs
        0x0004, 0x8000, 0x4000, 0x8000, 0x4780, // aux A in/out
        0x0005, 0x8000, 0x5000, 0x8000, 0x5780, // aux B in/out
        0x000E, 0x8000, 0x2100, 0x8000, 0x6000, // output (sbuffer, buffer)
        0x000F,
    ];
    for (i, w) in words.iter().enumerate() {
        w16(&mut ram, 0x800 + i * 2, *w);
    }
    let f = parse_command_list(&ram, 0x8000_0800);
    assert_eq!(
        f,
        Frame {
            pb_list: 0x3000,
            studio: 0x2000,
            aux_a: Some(AuxBus {
                input: 0x4000,
                output: 0x4780
            }),
            aux_b: Some(AuxBus {
                input: 0x5000,
                output: 0x5780
            }),
            surround_buffer: 0x2100,
            output_buffer: 0x6000,
            surround_cmd: 7,
            process_pbs: true,
        }
    );

    // Mode 2/3 without aux: no surround command.
    let words: [u16; 13] = [
        0, 0x8000, 0x2000, 2, 0x8000, 0x3000, 3, 0xE, 0x8000, 0x2100, 0x8000, 0x6280, 0xF,
    ];
    for (i, w) in words.iter().enumerate() {
        w16(&mut ram, 0x900 + i * 2, *w);
    }
    let f = parse_command_list(&ram, 0x900);
    assert_eq!(f.pb_list, 0x3000);
    assert_eq!(f.output_buffer, 0x6280);
    assert_eq!(f.aux_a, None);
    assert_eq!(f.surround_cmd, 0);
}

#[test]
fn parse_command_list_skips_compressor_and_finds_output() {
    // Newer AX (e.g. the Ocarina of Time multi-boot disc) puts a compressor command
    // (0x12) before the output command; the output buffer must still be found.
    let mut ram = vec![0u8; RAM_SIZE];
    let words: [u16; 18] = [
        0x0000, 0x8000, 0x2000, // studio
        0x0002, 0x8000, 0x3000, // PB list
        0x0003, // process PBs
        0x0012, 0x7FFF, 0x0010, 0x8000, 0x7000, // compressor: threshold, release, table
        0x000E, 0x8000, 0x2100, 0x8000, 0x6000, // output
        0x000F,
    ];
    for (i, w) in words.iter().enumerate() {
        w16(&mut ram, 0xA00 + i * 2, *w);
    }
    let f = parse_command_list(&ram, 0x8000_0A00);
    assert_eq!(f.pb_list, 0x3000);
    assert!(f.process_pbs);
    assert_eq!(f.output_buffer, 0x6000);
}

#[test]
fn parse_command_list_follows_more() {
    // 0x0D chains to a second list.
    let mut ram = vec![0u8; RAM_SIZE];
    let first: [u16; 7] = [0x0002, 0x8000, 0x3000, 0x000D, 0x8000, 0x0C00, 6];
    let second: [u16; 6] = [0x000E, 0x8000, 0x2100, 0x8000, 0x6000, 0x000F];
    for (i, w) in first.iter().enumerate() {
        w16(&mut ram, 0xB00 + i * 2, *w);
    }
    for (i, w) in second.iter().enumerate() {
        w16(&mut ram, 0xC00 + i * 2, *w);
    }
    let f = parse_command_list(&ram, 0xB00);
    assert_eq!(f.pb_list, 0x3000);
    assert_eq!(f.output_buffer, 0x6000);
}
