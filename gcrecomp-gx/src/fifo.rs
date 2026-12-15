//! GX FIFO command processor: decodes the write-gather pipe byte stream into register
//! loads (`GxState`), draw batches and host events. Opcode and BP side-effect
//! semantics follow Dolphin's OpcodeDecoding / BPStructs.

use std::sync::Arc;

use crate::state::{DrawBatch, GxEvent, GxState, Primitive, Tmem, TMEM_SIZE, XF_SIZE};

const CMD_NOP: u8 = 0x00;
const CMD_LOAD_CP_REG: u8 = 0x08;
const CMD_LOAD_XF_REG: u8 = 0x10;
const CMD_LOAD_INDX_A: u8 = 0x20;
const CMD_LOAD_INDX_D: u8 = 0x38;
const CMD_CALL_DL: u8 = 0x40;
const CMD_UNKNOWN_METRICS: u8 = 0x44;
const CMD_INVL_VC: u8 = 0x48;
const CMD_LOAD_BP_REG: u8 = 0x61;

const BP_PE_DONE: u8 = 0x45;
const BP_PE_TOKEN: u8 = 0x47;
const BP_PE_TOKEN_INT: u8 = 0x48;
const BP_EFB_TL: usize = 0x49;
const BP_EFB_WH: usize = 0x4A;
const BP_COPY_DEST: usize = 0x4B;
const BP_COPY_EXECUTE: u8 = 0x52;
const BP_PRELOAD_ADDR: usize = 0x60;
const BP_PRELOAD_TMEM_EVEN: usize = 0x61;
const BP_PRELOAD_TMEM_ODD: usize = 0x62;
const BP_PRELOAD_MODE: u8 = 0x63;
const BP_LOADTLUT0: usize = 0x64;
const BP_LOADTLUT1: u8 = 0x65;

const TMEM_LINE: usize = 32;

/// Outcome of decoding one command from a buffer.
enum Step {
    /// Command handled; this many bytes consumed.
    Done(usize),
    /// Not enough bytes yet for the full command.
    Incomplete,
}

pub struct FifoProcessor {
    pub state: Arc<GxState>,
    /// Trailing bytes of a command split across `feed` calls.
    pending: Vec<u8>,
    /// Bitset of unknown opcodes already logged.
    warned: [u64; 4],
    /// Command log for the GX dumper (debug tools): one line per command
    /// while `Some`. Display-list contents are indented.
    pub trace: Option<Vec<String>>,
}

impl Default for FifoProcessor {
    fn default() -> Self {
        Self::new()
    }
}

impl FifoProcessor {
    pub fn new() -> Self {
        Self {
            state: Arc::new(GxState::new()),
            pending: Vec::new(),
            warned: [0; 4],
            trace: None,
        }
    }

    /// Consume bytes from the write-gather pipe. Commands may be split across calls:
    /// incomplete trailing bytes are kept and finished on the next call.
    pub fn feed(
        &mut self,
        bytes: &[u8],
        ram: &[u8],
        draws: &mut Vec<DrawBatch>,
        events: &mut Vec<GxEvent>,
    ) {
        if self.pending.is_empty() {
            let used = self.run(bytes, ram, draws, events, false);
            self.pending.extend_from_slice(&bytes[used..]);
        } else {
            let mut buf = std::mem::take(&mut self.pending);
            buf.extend_from_slice(bytes);
            let used = self.run(&buf, ram, draws, events, false);
            buf.drain(..used);
            self.pending = buf;
        }
    }

    /// Decode as many complete commands as possible; returns bytes consumed.
    fn run(
        &mut self,
        data: &[u8],
        ram: &[u8],
        draws: &mut Vec<DrawBatch>,
        events: &mut Vec<GxEvent>,
        in_dl: bool,
    ) -> usize {
        let mut pos = 0;
        while pos < data.len() {
            match self.step(&data[pos..], ram, draws, events, in_dl) {
                Step::Done(n) => {
                    if self.trace.is_some() {
                        let line = crate::inspect::describe_command(&data[pos..], n, &self.state);
                        if let Some(t) = self.trace.as_mut() {
                            if t.len() < 200_000 {
                                t.push(if in_dl { format!("    {line}") } else { line });
                            }
                        }
                    }
                    pos += n
                }
                Step::Incomplete => break,
            }
        }
        pos
    }

    fn step(
        &mut self,
        d: &[u8],
        ram: &[u8],
        draws: &mut Vec<DrawBatch>,
        events: &mut Vec<GxEvent>,
        in_dl: bool,
    ) -> Step {
        let cmd = d[0];
        match cmd {
            CMD_NOP | CMD_UNKNOWN_METRICS | CMD_INVL_VC => Step::Done(1),
            CMD_LOAD_CP_REG => {
                let Some(val) = be32(d, 2) else {
                    return Step::Incomplete;
                };
                Arc::make_mut(&mut self.state).cp[d[1] as usize] = val;
                Step::Done(6)
            }
            CMD_LOAD_XF_REG => {
                let Some(hdr) = be32(d, 1) else {
                    return Step::Incomplete;
                };
                let count = ((hdr >> 16) & 0xF) as usize + 1;
                let len = 5 + count * 4;
                if d.len() < len {
                    return Step::Incomplete;
                }
                let base = (hdr & 0xFFFF) as usize;
                let st = Arc::make_mut(&mut self.state);
                for i in 0..count {
                    if let Some(slot) = st.xf.get_mut(base + i) {
                        *slot = be32(d, 5 + i * 4).unwrap_or(0);
                    }
                }
                Step::Done(len)
            }
            CMD_LOAD_INDX_A..=CMD_LOAD_INDX_D if cmd & 7 == 0 => {
                let Some(val) = be32(d, 1) else {
                    return Step::Incomplete;
                };
                self.load_indexed_xf(val, 12 + ((cmd >> 3) & 3) as usize, ram);
                Step::Done(5)
            }
            CMD_CALL_DL => {
                let (Some(addr), Some(size)) = (be32(d, 1), be32(d, 5)) else {
                    return Step::Incomplete;
                };
                if in_dl {
                    // Hardware does not support nested display lists (Dolphin ignores them).
                    log::warn!("GX: nested CALL_DL {addr:#010x} ignored");
                } else {
                    let start = crate::phys(addr).min(ram.len());
                    let end = start.saturating_add(size as usize).min(ram.len());
                    let used = self.run(&ram[start..end], ram, draws, events, true);
                    if used != end - start {
                        log::warn!("GX: display list {addr:#010x} ends mid-command");
                    }
                }
                Step::Done(9)
            }
            CMD_LOAD_BP_REG => {
                let Some(val) = be32(d, 1) else {
                    return Step::Incomplete;
                };
                self.load_bp((val >> 24) as u8, val & 0x00FF_FFFF, ram, events);
                Step::Done(5)
            }
            0x80..=0xBF => {
                let Some(count) = d.get(1..3).map(|b| u16::from_be_bytes([b[0], b[1]])) else {
                    return Step::Incomplete;
                };
                let vat = cmd & 7;
                let vsize = crate::vertex::vertex_size(&self.state, vat);
                let len = 3 + count as usize * vsize;
                if d.len() < len {
                    return Step::Incomplete;
                }
                // 0x80-0xBF always maps to a primitive.
                let prim = Primitive::from_cmd(cmd).unwrap_or(Primitive::Points);
                if count > 0 {
                    draws.push(DrawBatch {
                        prim,
                        vat,
                        count,
                        data: d[3..len].to_vec(),
                        state: Arc::clone(&self.state),
                    });
                }
                Step::Done(len)
            }
            _ => {
                let (w, b) = ((cmd >> 6) as usize, 1u64 << (cmd & 63));
                if self.warned[w] & b == 0 {
                    self.warned[w] |= b;
                    log::warn!("GX: unknown FIFO opcode {cmd:#04x}, skipping");
                }
                Step::Done(1)
            }
        }
    }

    /// LOAD_INDX_A-D: copy `len` words from an indexed CP array into XF memory.
    fn load_indexed_xf(&mut self, val: u32, array: usize, ram: &[u8]) {
        let index = val >> 16;
        let len = ((val >> 12) & 0xF) as usize + 1;
        let xf_addr = (val & 0xFFF) as usize;
        let src = self.state.cp[0xA0 + array]
            .wrapping_add(index.wrapping_mul(self.state.cp[0xB0 + array]));
        let src = crate::phys(src);
        let st = Arc::make_mut(&mut self.state);
        for i in 0..len {
            if xf_addr + i >= XF_SIZE {
                break;
            }
            st.xf[xf_addr + i] = be32(ram, src + i * 4).unwrap_or(0);
        }
    }

    fn load_bp(&mut self, reg: u8, value: u32, ram: &[u8], events: &mut Vec<GxEvent>) {
        let st = Arc::make_mut(&mut self.state);
        st.write_bp(reg, value);
        // Side effects read the post-mask register value, as Dolphin does.
        let v = st.bp[reg as usize];
        match reg {
            // GXSetDrawDone writes 0x45000002; Dolphin only finishes on value 2.
            BP_PE_DONE if v & 0xFFFF == 2 => events.push(GxEvent::Finish),
            BP_PE_TOKEN | BP_PE_TOKEN_INT => events.push(GxEvent::Token(v as u16)),
            BP_COPY_EXECUTE => {
                let tl = st.bp[BP_EFB_TL];
                let wh = st.bp[BP_EFB_WH];
                events.push(GxEvent::EfbCopy {
                    to_xfb: v & (1 << 14) != 0,
                    dest: st.bp[BP_COPY_DEST] << 5,
                    src_x: tl & 0x3FF,
                    src_y: (tl >> 10) & 0x3FF,
                    width: (wh & 0x3FF) + 1,
                    height: ((wh >> 10) & 0x3FF) + 1,
                    clear: v & (1 << 11) != 0,
                });
            }
            BP_LOADTLUT1 => {
                // Dolphin LoadTLUT: src = bp64 << 5, tmem = (v & 0x3FF) << 9,
                // size = bits 10-20 in 32-byte lines. The SDK encodes the offset relative
                // to TMEM 0x80000; like Dolphin we store it un-biased (texture reads match).
                let src = crate::phys(st.bp[BP_LOADTLUT0] << 5);
                let tmem = ((v & 0x3FF) << 9) as usize;
                let len = ((v >> 10) & 0x7FF) as usize * TMEM_LINE;
                copy_to_tmem(&mut st.tmem, tmem, ram, src, len);
            }
            BP_PRELOAD_MODE if v != 0 => {
                // TX_LOADBLOCK: count bits 0-14 (32-byte lines), type bits 15-16.
                let src = crate::phys(st.bp[BP_PRELOAD_ADDR] << 5);
                let count = (v & 0x7FFF) as usize;
                let mut even = (st.bp[BP_PRELOAD_TMEM_EVEN] & 0x7FFF) as usize * TMEM_LINE;
                if (v >> 15) & 3 != 3 {
                    copy_to_tmem(&mut st.tmem, even, ram, src, count * TMEM_LINE);
                } else {
                    // RGBA8/CI14: 64-byte tiles split between even (AR) and odd (GB) banks.
                    let mut odd = (st.bp[BP_PRELOAD_TMEM_ODD] & 0x7FFF) as usize * TMEM_LINE;
                    for i in 0..count {
                        if even + TMEM_LINE > TMEM_SIZE || odd + TMEM_LINE > TMEM_SIZE {
                            break;
                        }
                        let s = src + i * 2 * TMEM_LINE;
                        copy_to_tmem(&mut st.tmem, even, ram, s, TMEM_LINE);
                        copy_to_tmem(&mut st.tmem, odd, ram, s + TMEM_LINE, TMEM_LINE);
                        even += TMEM_LINE;
                        odd += TMEM_LINE;
                    }
                }
            }
            _ => {}
        }
    }
}

/// Copy `len` bytes RAM[src..] -> TMEM[dst..], clipped to both buffers.
fn copy_to_tmem(tmem: &mut Arc<Tmem>, dst: usize, ram: &[u8], src: usize, len: usize) {
    let n = len.min(ram.len().saturating_sub(src));
    if n > 0 && dst < TMEM_SIZE {
        Arc::make_mut(tmem).write(dst, &ram[src..src + n]);
    }
}

#[inline]
fn be32(d: &[u8], at: usize) -> Option<u32> {
    let b = d.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cp(addr: u8, val: u32) -> Vec<u8> {
        let mut v = vec![CMD_LOAD_CP_REG, addr];
        v.extend_from_slice(&val.to_be_bytes());
        v
    }

    fn bp(reg: u8, val: u32) -> Vec<u8> {
        let mut v = vec![CMD_LOAD_BP_REG];
        v.extend_from_slice(&((reg as u32) << 24 | (val & 0xFF_FFFF)).to_be_bytes());
        v
    }

    fn xf(addr: u16, vals: &[u32]) -> Vec<u8> {
        let mut v = vec![CMD_LOAD_XF_REG];
        v.extend_from_slice(&(((vals.len() as u32 - 1) << 16) | addr as u32).to_be_bytes());
        for x in vals {
            v.extend_from_slice(&x.to_be_bytes());
        }
        v
    }

    /// VCD: direct position only; VAT A of `vat`: xyz, f32 -> 12 bytes/vertex.
    fn pos_f32_layout(vat: u8) -> Vec<u8> {
        let mut v = cp(0x50, 1 << 9);
        v.extend(cp(0x60, 0));
        v.extend(cp(0x70 + vat, 1 | (4 << 1)));
        v
    }

    fn feed(f: &mut FifoProcessor, b: &[u8], ram: &[u8]) -> (Vec<DrawBatch>, Vec<GxEvent>) {
        let (mut d, mut e) = (Vec::new(), Vec::new());
        f.feed(b, ram, &mut d, &mut e);
        (d, e)
    }

    #[test]
    fn cp_xf_bp_loads() {
        let mut f = FifoProcessor::new();
        let mut s = vec![CMD_NOP, CMD_INVL_VC];
        s.extend(cp(0xA0, 0x8012_3400));
        s.extend(xf(0x101A, &[1.5f32.to_bits(), 7, 9]));
        s.extend(xf(0x1057, &[1, 2])); // second word out of range: ignored
        s.extend(bp(0x28, 0x123456));
        let (d, e) = feed(&mut f, &s, &[]);
        assert!(d.is_empty() && e.is_empty());
        assert_eq!(f.state.cp[0xA0], 0x8012_3400);
        assert_eq!(f.state.xf_f32(0x101A), 1.5);
        assert_eq!(f.state.xf[0x101C], 9);
        assert_eq!(f.state.xf[0x1057], 1);
        assert_eq!(f.state.bp[0x28], 0x123456);
        assert!(f.pending.is_empty());
    }

    #[test]
    fn bp_mask_register() {
        let mut f = FifoProcessor::new();
        let mut s = bp(0x40, 0xABCDEF);
        s.extend(bp(0xFE, 0x0000FF));
        s.extend(bp(0x40, 0x111111));
        s.extend(bp(0x41, 0x222222)); // mask reset after previous write
        feed(&mut f, &s, &[]);
        assert_eq!(f.state.bp[0x40], 0xABCD11);
        assert_eq!(f.state.bp[0x41], 0x222222);
        assert_eq!(f.state.bp[0xFE], 0xFFFFFF);
    }

    #[test]
    fn split_commands_across_feeds() {
        let mut f = FifoProcessor::new();
        let mut s = cp(0x30, 0xDEAD_BEEF);
        s.extend(xf(0x0000, &[1, 2, 3, 4]));
        s.extend(bp(0x47, 0x00_1234));
        for cut in 1..s.len() {
            let mut f2 = FifoProcessor::new();
            let (_, mut e) = feed(&mut f2, &s[..cut], &[]);
            e.extend(feed(&mut f2, &s[cut..], &[]).1);
            assert_eq!(f2.state.cp[0x30], 0xDEAD_BEEF, "cut {cut}");
            assert_eq!((0..4).map(|i| f2.state.xf[i]).collect::<Vec<_>>(), [1, 2, 3, 4], "cut {cut}");
            assert_eq!(e, vec![GxEvent::Token(0x1234)], "cut {cut}");
            assert!(f2.pending.is_empty());
        }
        // Byte-at-a-time feeding.
        for b in &s {
            feed(&mut f, std::slice::from_ref(b), &[]);
        }
        assert_eq!(f.state.xf[3], 4);
    }

    #[test]
    fn draw_batch_byte_count_and_snapshot() {
        let mut f = FifoProcessor::new();
        let mut s = pos_f32_layout(2);
        s.push(0x90 | 2); // triangles, VAT 2
        s.extend_from_slice(&3u16.to_be_bytes());
        let verts: Vec<u8> = (0..36).collect();
        s.extend_from_slice(&verts);
        s.extend(cp(0xA1, 5)); // after the draw: must not leak into its snapshot
        let (d, _) = feed(&mut f, &s[..20], &[]);
        assert!(d.is_empty());
        let (d, _) = feed(&mut f, &s[20..], &[]);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].prim, Primitive::Triangles);
        assert_eq!((d[0].vat, d[0].count), (2, 3));
        assert_eq!(d[0].data, verts);
        assert_eq!(d[0].state.cp[0xA1], 0);
        assert_eq!(f.state.cp[0xA1], 5);
        assert!(f.pending.is_empty());
    }

    #[test]
    fn call_display_list_from_ram() {
        let mut ram = vec![0u8; 0x10000];
        let mut dl = pos_f32_layout(0);
        dl.push(0x98); // triangle strip, VAT 0
        dl.extend_from_slice(&4u16.to_be_bytes());
        dl.extend_from_slice(&[0x3F; 48]);
        dl.extend(bp(0x45, 2));
        dl.resize((dl.len() + 31) & !31, CMD_NOP);
        ram[0x2000..0x2000 + dl.len()].copy_from_slice(&dl);
        let mut s = vec![CMD_CALL_DL];
        s.extend_from_slice(&0x8000_2000u32.to_be_bytes());
        s.extend_from_slice(&(dl.len() as u32).to_be_bytes());
        s.extend(cp(0xA2, 1));
        let mut f = FifoProcessor::new();
        let (d, e) = feed(&mut f, &s, &ram);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].prim, Primitive::TriangleStrip);
        assert_eq!(d[0].data.len(), 48);
        assert_eq!(e, vec![GxEvent::Finish]);
        assert_eq!(f.state.cp[0xA2], 1);
    }

    #[test]
    fn efb_copy_event() {
        let mut f = FifoProcessor::new();
        let mut s = bp(0x49, 16 | (8 << 10));
        s.extend(bp(0x4A, 639 | (479 << 10)));
        s.extend(bp(0x4B, 0x0030_0000 >> 5));
        s.extend(bp(0x52, (1 << 14) | (1 << 11)));
        s.extend(bp(0x4B, 0x0040_0000 >> 5));
        s.extend(bp(0x52, 0));
        let (_, e) = feed(&mut f, &s, &[]);
        let copy = |to_xfb, dest, clear| GxEvent::EfbCopy {
            to_xfb,
            dest,
            src_x: 16,
            src_y: 8,
            width: 640,
            height: 480,
            clear,
        };
        assert_eq!(
            e,
            vec![copy(true, 0x30_0000, true), copy(false, 0x40_0000, false)]
        );
    }

    #[test]
    fn token_and_finish_events() {
        let mut f = FifoProcessor::new();
        let mut s = bp(0x48, 0x00BEEF);
        s.extend(bp(0x47, 0x00BEEF));
        s.extend(bp(0x45, 0x000002));
        let (_, e) = feed(&mut f, &s, &[]);
        let t = GxEvent::Token(0xBEEF);
        assert_eq!(e, vec![t.clone(), t, GxEvent::Finish]);
    }

    #[test]
    fn indexed_xf_load() {
        let mut ram = vec![0u8; 0x1000];
        for i in 0..12u32 {
            ram[0x500 + i as usize * 4..][..4].copy_from_slice(&(100 + i).to_be_bytes());
        }
        let mut s = cp(0xAC, 0x8000_0400); // array A base
        s.extend(cp(0xBC, 0x40)); // stride
        s.push(CMD_LOAD_INDX_A);
        s.extend_from_slice(&((4u32 << 16) | (11 << 12) | 0x30).to_be_bytes());
        let mut f = FifoProcessor::new();
        feed(&mut f, &s, &ram);
        assert_eq!(f.state.xf[0x30], 100);
        assert_eq!(f.state.xf[0x3B], 111);
        assert_eq!(f.state.xf[0x3C], 0);
    }

    #[test]
    fn tlut_and_preload() {
        let mut ram = vec![0u8; 0x4000];
        for (i, b) in ram.iter_mut().enumerate() {
            *b = i as u8;
        }
        let mut s = bp(0x64, 0x1000 >> 5);
        s.extend(bp(0x65, 2 | (2 << 10))); // tmem 0x400, 64 bytes
        s.extend(bp(0x60, 0x2000 >> 5));
        s.extend(bp(0x61, 0x100)); // even tmem 0x2000
        s.extend(bp(0x63, 1)); // 1 line
        let mut f = FifoProcessor::new();
        feed(&mut f, &s, &ram);
        assert_eq!(&f.state.tmem.read(0x400, 0x40)[..], &ram[0x1000..0x1040]);
        assert_eq!(f.state.tmem.read(0x440, 1)[0], 0);
        assert_eq!(&f.state.tmem.read(0x2000, 0x20)[..], &ram[0x2000..0x2020]);
        assert_eq!(f.state.tmem.read(0x2020, 1)[0], 0);
    }

    #[test]
    fn unknown_opcode_skips_one_byte() {
        let mut f = FifoProcessor::new();
        let mut s = vec![0x07, 0xFF];
        s.extend(cp(0x40, 3));
        feed(&mut f, &s, &[]);
        assert_eq!(f.state.cp[0x40], 3);
    }
}
