//! High-level replacement for the GameCube AX DSP microcode.
//!
//! The game's CPU-side AX library (this SDK revision: `AXCL.c`, `AXVPB.c`, `AXOut.c`) builds a
//! command list every 5 ms and mails its address to the DSP. This crate parses that list, mixes
//! every running voice parameter block (PB) into 32 kHz stereo PCM, and reports the PB fields the
//! DSP would have written back (state, current address, ADPCM history, SRC position, envelope,
//! ramped mixer volumes, depop values) plus the aux-bus send buffers.

use log::{trace, warn};

/// Output rate of the AX mixer (32 kHz) and samples per AX frame (5 ms).
pub const SAMPLE_RATE: u32 = 32_000;
pub const FRAME_SAMPLES: usize = 160;

/// Size of one AXPB in bytes (`sizeof(AXPB)`).
pub const PB_SIZE: usize = 0xC0;

/// Mask turning a CPU address (0x80xxxxxx / 0xC0xxxxxx / physical) into a MEM1 offset.
const PHYS_MASK: u32 = 0x01FF_FFFF;

/// Upper bound on PBs followed in one list (the SDK has 64; guards against cycles).
const MAX_PBS: usize = 256;

/// Byte offsets inside AXPB (see `include/dolphin/ax.h`).
mod pb {
    pub const NEXT: usize = 0x00;
    pub const SRC_SELECT: usize = 0x08;
    pub const MIXER_CTRL: usize = 0x0C;
    pub const STATE: usize = 0x0E;
    pub const TYPE: usize = 0x10;
    pub const MIX: usize = 0x12;
    pub const DPOP: usize = 0x52;
    pub const VE_VOL: usize = 0x64;
    pub const VE_DELTA: usize = 0x66;
    pub const LOOP_FLAG: usize = 0x6E;
    pub const FORMAT: usize = 0x70;
    pub const LOOP_ADDR: usize = 0x72;
    pub const END_ADDR: usize = 0x76;
    pub const CUR_ADDR: usize = 0x7A;
    pub const COEFS: usize = 0x7E;
    pub const PRED_SCALE: usize = 0xA0;
    pub const YN1: usize = 0xA2;
    pub const YN2: usize = 0xA4;
    pub const RATIO: usize = 0xA6;
    pub const FRAC: usize = 0xAA;
    pub const LAST_SAMPLES: usize = 0xAC;
    pub const LOOP_PRED_SCALE: usize = 0xB4;
    pub const LOOP_YN1: usize = 0xB6;
    pub const LOOP_YN2: usize = 0xB8;
}

/// `AXPB.state` values.
pub const STATE_STOPPED: u16 = 0;
pub const STATE_RUNNING: u16 = 1;

/// `AXPBADDR.format` values (AXSetVoiceAddr special-cases 10 and 25).
pub const FORMAT_ADPCM: u16 = 0x00;
pub const FORMAT_PCM16: u16 = 0x0A;
pub const FORMAT_PCM8: u16 = 0x19;

/// `AXPB.srcSelect` values (AXSetVoiceSrcType).
pub const SRC_POLYPHASE: u16 = 0;
pub const SRC_LINEAR: u16 = 1;
pub const SRC_NONE: u16 = 2;

/// `AXPB.mixerCtrl` bits (Dolphin SDK AX, AX_PB_MIXCTRL_*).
pub const MIXCTRL_AUX_A: u16 = 0x01;
pub const MIXCTRL_AUX_B: u16 = 0x02;
pub const MIXCTRL_SURROUND: u16 = 0x04;
pub const MIXCTRL_RAMP: u16 = 0x08;

/// Mixing buses, in this order: main L/R/S, aux A L/R/S, aux B L/R/S.
const BUS_COUNT: usize = 9;
const BUS_L: usize = 0;
const BUS_R: usize = 1;
const BUS_AUXA_L: usize = 3;
const BUS_AUXB_L: usize = 6;

/// (volume offset within AXPBMIX, bus index) for each mixer volume; delta is at offset + 2.
const MIX_TABLE: [(usize, usize); BUS_COUNT] = [
    (0x00, 0), // vL
    (0x04, 1), // vR
    (0x1C, 2), // vS
    (0x08, 3), // vAuxAL
    (0x0C, 4), // vAuxAR
    (0x20, 5), // vAuxAS
    (0x10, 6), // vAuxBL
    (0x14, 7), // vAuxBR
    (0x18, 8), // vAuxBS
];

/// AXPBDPOP field order (aL, aAuxAL, aAuxBL, aR, aAuxAR, aAuxBR, aS, aAuxAS, aAuxBS) as buses.
const DPOP_BUSES: [usize; BUS_COUNT] = [0, 3, 6, 1, 4, 7, 2, 5, 8];

/// AXSPB depop entries (hi/lo s32 + s16 delta, 6 bytes each) in bus order of DPOP_BUSES.
const SPB_BUSES: [usize; BUS_COUNT] = [0, 1, 2, 3, 4, 5, 6, 7, 8];

/// One aux bus as passed in the command list: the DSP writes the voice sends to `input`
/// (3 x 160 big-endian s32: L, R, S) and mixes `output` (same layout) back into the main bus.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AuxBus {
    pub input: u32,
    pub output: u32,
}

/// What the CPU-side AX code handed the DSP for one frame, parsed from its command list.
/// All addresses are physical (masked with 0x01FFFFFF); 0 = not present.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Frame {
    /// First PB of the voice list (command 0x02, `__AXPB`).
    pub pb_list: u32,
    /// Studio parameter block (`__AXStudio`, AXSPB: bus depop values), command 0x00.
    pub studio: u32,
    /// Aux A send/return buffers (command 0x04).
    pub aux_a: Option<AuxBus>,
    /// Aux B send/return buffers (command 0x05, or 0x10 in `__AXClMode` 4).
    pub aux_b: Option<AuxBus>,
    /// Surround buffer `__AXOutSBuffer` (commands 0x07 / 0x11 / 0x0E).
    pub surround_buffer: u32,
    /// Main output buffer (`__AXOutBuffer[n]`, 160 interleaved stereo s16), command 0x0E.
    pub output_buffer: u32,
    /// Command list mode word seen for the surround stage: 0x07 (`__AXClMode` 0),
    /// 0x11 (modes 1/4) or 0 (modes 2/3).
    pub surround_cmd: u16,
    /// Whether command 0x03 (process PBs) was present.
    pub process_pbs: bool,
}

fn rd_u8(mem: &[u8], addr: usize) -> u8 {
    mem.get(addr).copied().unwrap_or(0)
}

fn rd_u16(mem: &[u8], addr: usize) -> u16 {
    u16::from_be_bytes([rd_u8(mem, addr), rd_u8(mem, addr.wrapping_add(1))])
}

fn rd_u32(mem: &[u8], addr: usize) -> u32 {
    ((rd_u16(mem, addr) as u32) << 16) | rd_u16(mem, addr.wrapping_add(2)) as u32
}

fn phys(addr: u32) -> u32 {
    addr & PHYS_MASK
}

/// Parse the AX command list at physical `cl_addr` (as built by `__AXNextFrame` in AXCL.c).
pub fn parse_command_list(ram: &[u8], cl_addr: u32) -> Frame {
    struct Cursor<'a> {
        ram: &'a [u8],
        pos: usize,
    }
    impl Cursor<'_> {
        fn word(&mut self) -> u16 {
            let w = rd_u16(self.ram, self.pos);
            self.pos += 2;
            w
        }
        fn addr(&mut self) -> u32 {
            let hi = self.word() as u32;
            let lo = self.word() as u32;
            phys((hi << 16) | lo)
        }
    }

    let mut frame = Frame::default();
    let start = phys(cl_addr) as usize;
    // Each __AXCommandList entry is 384 halfwords; never read beyond that.
    let mut limit = start + 384 * 2;
    let mut c = Cursor { ram, pos: start };
    // Command 0x0D may chain to another list; bound the hops so a corrupt list can't loop.
    let mut hops = 0;
    while c.pos < limit {
        let cmd = c.word();
        match cmd {
            // Argument sizes follow Dolphin's AXUCode::HandleCommandList (DSPHLE/UCodes/AX.cpp).
            // Commands that don't change what this mixer outputs are consumed and skipped,
            // so the commands after them (notably 0x0E, the output buffer) are still seen.
            0x01 => c.pos += 5 * 2, // download + volume mix: addr, main/auxA/auxB volume
            0x06 | 0x09 => c.pos += 2 * 2, // upload LRS / aux B mix without write-back: addr
            0x08 => c.pos += 10 * 2,       // unknown, 10 words
            0x0A..=0x0C => {}              // no-ops
            0x0D => {
                // "More": the list continues at addr for `size` halfwords.
                let next = c.addr() as usize;
                let size = c.word() as usize;
                hops += 1;
                if hops > 4 || next == 0 {
                    break;
                }
                c.pos = next;
                limit = next + size.clamp(1, 384) * 2;
            }
            0x12 => c.pos += 4 * 2, // compressor: threshold, release frames, table addr
            0x13 => {
                // Send aux and mix (newer AX ucode): six address pairs.
                warn_once(cmd, "AX: command 0x13 (send aux and mix) is not mixed yet");
                c.pos += 12 * 2;
            }
            0x00 => frame.studio = c.addr(),
            0x02 => frame.pb_list = c.addr(),
            0x03 => frame.process_pbs = true,
            0x04 => {
                let input = c.addr();
                let output = c.addr();
                frame.aux_a = Some(AuxBus { input, output });
            }
            0x05 | 0x10 => {
                let input = c.addr();
                let output = c.addr();
                frame.aux_b = Some(AuxBus { input, output });
            }
            0x07 | 0x11 => {
                frame.surround_cmd = cmd;
                frame.surround_buffer = c.addr();
            }
            0x0E => {
                frame.surround_buffer = c.addr();
                frame.output_buffer = c.addr();
            }
            0x0F => break,
            other => {
                warn_once(
                    other,
                    &format!("AX: unknown command list opcode {other:#06x} at {:#x}", c.pos - 2),
                );
                break;
            }
        }
    }
    frame
}

/// Log a command-list problem once per opcode instead of every audio frame (200/s).
fn warn_once(opcode: u16, msg: &str) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEEN: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
    let (word, bit) = ((opcode as usize / 64) % 4, opcode as u64 % 64);
    if SEEN[word].fetch_or(1 << bit, Ordering::Relaxed) & (1 << bit) == 0 {
        warn!("{msg} (further occurrences not logged)");
    }
}

/// Local, mutable copy of one PB plus per-frame bookkeeping.
struct Voice {
    b: [u8; PB_SIZE],
}

impl Voice {
    fn load(ram: &[u8], addr: usize) -> Self {
        let mut b = [0u8; PB_SIZE];
        for (i, v) in b.iter_mut().enumerate() {
            *v = rd_u8(ram, addr + i);
        }
        Voice { b }
    }

    fn r16(&self, off: usize) -> u16 {
        u16::from_be_bytes([self.b[off], self.b[off + 1]])
    }

    fn w16(&mut self, off: usize, v: u16) {
        self.b[off..off + 2].copy_from_slice(&v.to_be_bytes());
    }

    fn r32(&self, off: usize) -> u32 {
        ((self.r16(off) as u32) << 16) | self.r16(off + 2) as u32
    }

    fn w32(&mut self, off: usize, v: u32) {
        self.w16(off, (v >> 16) as u16);
        self.w16(off + 2, v as u16);
    }

    fn range(&self, start: usize, end: usize) -> Vec<u8> {
        self.b[start..end].to_vec()
    }

    /// Fetch the next source sample from ARAM, advancing the current address and handling
    /// end/loop exactly like the accelerator + ucode. Returns 0 once a one-shot has ended.
    fn fetch(&mut self, aram: &[u8]) -> i16 {
        if self.r16(pb::STATE) != STATE_RUNNING {
            return 0;
        }
        let format = self.r16(pb::FORMAT);
        let mut cur = self.r32(pb::CUR_ADDR);
        let end = self.r32(pb::END_ADDR);
        let sample = match format {
            FORMAT_ADPCM => {
                // Addresses are in nibbles; nibbles 0/1 of each 8-byte frame are the header.
                if cur & 0xF == 0 {
                    let ps = rd_u8(aram, (cur >> 1) as usize) as u16;
                    self.w16(pb::PRED_SCALE, ps);
                    cur = cur.wrapping_add(2);
                }
                self.decode_adpcm(aram, cur)
            }
            // PCM16 addresses are in samples (halfwords), PCM8 in bytes.
            FORMAT_PCM16 => rd_u16(aram, (cur as usize).wrapping_mul(2)) as i16,
            FORMAT_PCM8 => ((rd_u8(aram, cur as usize) as i8) as i16) << 8,
            other => {
                warn!("AX: unsupported sample format {other:#x}; stopping voice");
                self.w16(pb::STATE, STATE_STOPPED);
                return 0;
            }
        };
        if cur == end {
            if self.r16(pb::LOOP_FLAG) != 0 {
                cur = self.r32(pb::LOOP_ADDR);
                if format == FORMAT_ADPCM {
                    self.w16(pb::PRED_SCALE, self.r16(pb::LOOP_PRED_SCALE));
                    // Streamed voices (type 1) keep their running history across the loop.
                    if self.r16(pb::TYPE) == 0 {
                        self.w16(pb::YN1, self.r16(pb::LOOP_YN1));
                        self.w16(pb::YN2, self.r16(pb::LOOP_YN2));
                    }
                }
            } else {
                // One-shot finished: stop so the CPU side (AXServiceVPB) sees state 0.
                self.w16(pb::STATE, STATE_STOPPED);
            }
        } else {
            cur = cur.wrapping_add(1);
        }
        self.w32(pb::CUR_ADDR, cur);
        sample
    }

    fn decode_adpcm(&mut self, aram: &[u8], nibble_addr: u32) -> i16 {
        let byte = rd_u8(aram, (nibble_addr >> 1) as usize);
        let nib = if nibble_addr & 1 == 0 {
            byte >> 4
        } else {
            byte & 0xF
        };
        let nib = (((nib as i32) << 28) >> 28) as i64;
        let ps = self.r16(pb::PRED_SCALE);
        let scale = 1i64 << (ps & 0xF);
        let idx = ((ps >> 4) & 7) as usize;
        let c0 = self.r16(pb::COEFS + idx * 4) as i16 as i64;
        let c1 = self.r16(pb::COEFS + idx * 4 + 2) as i16 as i64;
        let yn1 = self.r16(pb::YN1) as i16 as i64;
        let yn2 = self.r16(pb::YN2) as i16 as i64;
        let acc = ((nib * scale) << 11) + c0 * yn1 + c1 * yn2;
        let s = ((acc + 1024) >> 11).clamp(i16::MIN as i64, i16::MAX as i64) as i16;
        self.w16(pb::YN2, yn1 as u16);
        self.w16(pb::YN1, s as u16);
        s
    }
}

/// Interpolate within the 4-sample history (`h[3]` newest) at fraction `frac` (0..0x10000).
fn interpolate(h: &[i16; 4], frac: u32, select: u16) -> i16 {
    let t = frac as i64;
    match select {
        SRC_NONE => h[3],
        SRC_LINEAR => {
            let a = h[2] as i64;
            let b = h[3] as i64;
            (a + (((b - a) * t) >> 16)) as i16
        }
        _ => {
            // 4-tap polyphase approximated by Catmull-Rom between h[1] and h[2].
            let [p0, p1, p2, p3] = h.map(|v| v as i64);
            let t2 = (t * t) >> 16;
            let t3 = (t2 * t) >> 16;
            let v = (2 * p1 * 65536
                + (p2 - p0) * t
                + (2 * p0 - 5 * p1 + 4 * p2 - p3) * t2
                + (3 * p1 - p0 - 3 * p2 + p3) * t3)
                >> 17;
            v.clamp(i16::MIN as i64, i16::MAX as i64) as i16
        }
    }
}

fn clamp16(v: i64) -> i16 {
    v.clamp(i16::MIN as i64, i16::MAX as i64) as i16
}

/// Software AX mixer.
pub struct Mixer {
    buses: Vec<[i32; FRAME_SAMPLES]>,
    /// Number of voices processed in the last frame (diagnostics).
    pub last_voice_count: usize,
}

impl Default for Mixer {
    fn default() -> Self {
        Self::new()
    }
}

impl Mixer {
    pub fn new() -> Self {
        Mixer {
            buses: vec![[0; FRAME_SAMPLES]; BUS_COUNT],
            last_voice_count: 0,
        }
    }

    /// Mix one 5 ms frame for every PB in the linked list (stop at a 0 next pointer).
    /// `ram` = MEM1 (indexed with addr & 0x01FFFFFF), `aram` = ARAM. Returns interleaved
    /// stereo L/R i16 for the main bus, and RAM writes (physical address, big-endian bytes):
    /// PB fields the DSP updates plus the aux-bus send buffers.
    pub fn mix_frame(
        &mut self,
        ram: &[u8],
        aram: &[u8],
        frame: &Frame,
    ) -> (Vec<i16>, Vec<(u32, Vec<u8>)>) {
        for bus in self.buses.iter_mut() {
            bus.fill(0);
        }
        let mut writes = Vec::new();

        self.apply_studio_depop(ram, frame.studio);

        self.last_voice_count = 0;
        let mut addr = frame.pb_list;
        let mut visited = 0;
        while addr != 0 && visited < MAX_PBS {
            visited += 1;
            let pa = phys(addr) as usize;
            let mut v = Voice::load(ram, pa);
            let next = v.r32(pb::NEXT);
            if v.r16(pb::STATE) == STATE_RUNNING {
                self.last_voice_count += 1;
                self.mix_voice(&mut v, aram);
                let base = pa as u32;
                writes.push((base + pb::STATE as u32, v.range(pb::STATE, pb::STATE + 2)));
                writes.push((base + pb::MIX as u32, v.range(pb::MIX, pb::MIX + 0x24)));
                // dpop + ve are adjacent (0x52..0x68).
                writes.push((base + pb::DPOP as u32, v.range(pb::DPOP, pb::VE_DELTA + 2)));
                writes.push((
                    base + pb::CUR_ADDR as u32,
                    v.range(pb::CUR_ADDR, pb::CUR_ADDR + 4),
                ));
                writes.push((
                    base + pb::PRED_SCALE as u32,
                    v.range(pb::PRED_SCALE, pb::YN2 + 2),
                ));
                writes.push((
                    base + pb::FRAC as u32,
                    v.range(pb::FRAC, pb::LAST_SAMPLES + 8),
                ));
            }
            addr = phys(next);
        }
        if visited >= MAX_PBS {
            warn!("AX: PB list exceeded {MAX_PBS} entries; truncated");
        }
        trace!("AX: mixed {} voices", self.last_voice_count);

        // Aux sends go to the CPU's callback buffers; processed returns come back into main.
        let mut ret_l = [0i64; FRAME_SAMPLES];
        let mut ret_r = [0i64; FRAME_SAMPLES];
        for (aux, first_bus) in [(frame.aux_a, BUS_AUXA_L), (frame.aux_b, BUS_AUXB_L)] {
            let Some(aux) = aux else { continue };
            if aux.input != 0 {
                let mut bytes = Vec::with_capacity(FRAME_SAMPLES * 3 * 4);
                for ch in 0..3 {
                    for s in self.buses[first_bus + ch].iter() {
                        bytes.extend_from_slice(&s.to_be_bytes());
                    }
                }
                writes.push((phys(aux.input), bytes));
            }
            if aux.output != 0 {
                let base = phys(aux.output) as usize;
                for i in 0..FRAME_SAMPLES {
                    ret_l[i] += rd_u32(ram, base + i * 4) as i32 as i64;
                    ret_r[i] += rd_u32(ram, base + (FRAME_SAMPLES + i) * 4) as i32 as i64;
                }
            }
        }

        let mut out = Vec::with_capacity(FRAME_SAMPLES * 2);
        for i in 0..FRAME_SAMPLES {
            out.push(clamp16(self.buses[BUS_L][i] as i64 + ret_l[i]));
            out.push(clamp16(self.buses[BUS_R][i] as i64 + ret_r[i]));
        }
        (out, writes)
    }

    /// Seed each bus with the fading depop value from the studio PB (AXSPB).
    fn apply_studio_depop(&mut self, ram: &[u8], studio: u32) {
        if studio == 0 {
            return;
        }
        let base = phys(studio) as usize;
        for (i, &bus) in SPB_BUSES.iter().enumerate() {
            let off = base + i * 6;
            let mut val = rd_u32(ram, off) as i32;
            let delta = rd_u16(ram, off + 4) as i16 as i32;
            if val == 0 && delta == 0 {
                continue;
            }
            for s in self.buses[bus].iter_mut() {
                *s = s.wrapping_add(val);
                val = val.wrapping_add(delta);
            }
        }
    }

    fn mix_voice(&mut self, v: &mut Voice, aram: &[u8]) {
        let ctrl = v.r16(pb::MIXER_CTRL);
        let select = v.r16(pb::SRC_SELECT);
        // Clamp absurd ratios (uninitialised PBs) to 16x so a frame stays bounded.
        let ratio = v.r32(pb::RATIO).min(0x0010_0000);
        let mut frac = v.r16(pb::FRAC) as u32;
        let mut hist = [0i16; 4];
        for (k, h) in hist.iter_mut().enumerate() {
            *h = v.r16(pb::LAST_SAMPLES + k * 2) as i16;
        }
        let mut env = v.r16(pb::VE_VOL) as i32;
        let env_delta = v.r16(pb::VE_DELTA) as i16 as i32;

        // Which buses this voice feeds.
        let mut enabled = [false; BUS_COUNT];
        enabled[0] = true;
        enabled[1] = true;
        let surround = ctrl & MIXCTRL_SURROUND != 0;
        enabled[2] = surround;
        let aux_a = ctrl & MIXCTRL_AUX_A != 0;
        let aux_b = ctrl & MIXCTRL_AUX_B != 0;
        enabled[3] = aux_a;
        enabled[4] = aux_a;
        enabled[5] = aux_a && surround;
        enabled[6] = aux_b;
        enabled[7] = aux_b;
        enabled[8] = aux_b && surround;
        let ramp = ctrl & MIXCTRL_RAMP != 0;

        let mut vols = [0i32; BUS_COUNT];
        let mut deltas = [0i32; BUS_COUNT];
        for (k, &(off, _)) in MIX_TABLE.iter().enumerate() {
            vols[k] = v.r16(pb::MIX + off) as i32;
            deltas[k] = if ramp {
                v.r16(pb::MIX + off + 2) as i16 as i32
            } else {
                0
            };
        }
        let mut last = [0i32; BUS_COUNT];

        for i in 0..FRAME_SAMPLES {
            let pos = frac + ratio;
            let steps = pos >> 16;
            frac = pos & 0xFFFF;
            for _ in 0..steps {
                let s = v.fetch(aram);
                hist.rotate_left(1);
                hist[3] = s;
            }
            let s = interpolate(&hist, frac, select) as i32;
            let s = (s * env) >> 15;
            env = (env + env_delta).clamp(0, 0xFFFF);
            for (k, &(_, bus)) in MIX_TABLE.iter().enumerate() {
                if !enabled[k] {
                    continue;
                }
                let c = (s * vols[k]) >> 15;
                self.buses[bus][i] = self.buses[bus][i].wrapping_add(c);
                last[bus] = c;
                vols[k] = (vols[k] + deltas[k]).clamp(0, 0xFFFF);
            }
        }

        v.w16(pb::FRAC, frac as u16);
        for (k, h) in hist.iter().enumerate() {
            v.w16(pb::LAST_SAMPLES + k * 2, *h as u16);
        }
        v.w16(pb::VE_VOL, env as u16);
        for (k, &(off, _)) in MIX_TABLE.iter().enumerate() {
            v.w16(pb::MIX + off, vols[k] as u16);
        }
        // Last per-bus contribution, so the CPU can depop when it stops the voice.
        for (k, &bus) in DPOP_BUSES.iter().enumerate() {
            v.w16(pb::DPOP + k * 2, clamp16(last[bus] as i64) as u16);
        }
    }
}

#[cfg(test)]
mod tests;
