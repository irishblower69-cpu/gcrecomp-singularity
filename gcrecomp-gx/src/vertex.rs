//! Vertex decoding: raw FIFO vertex bytes (VCD/VAT driven) -> [`Vertex`].
//!
//! Follows Dolphin's VertexLoader / CPMemory semantics. Register layouts:
//! - VCD lo (cp 0x50): bit0 PNMTXIDX, bits 1-8 TEX0-7 MTXIDX, 9-10 POS, 11-12 NRM,
//!   13-14 CLR0, 15-16 CLR1. VCD hi (cp 0x60): 2 bits per TEX0-7 coordinate.
//! - VAT A/B/C (cp 0x70/0x80/0x90 + vat): see [`VertexLayout::new`].

use crate::{phys, DrawBatch, GxState, Vertex};

/// How an attribute is supplied in the vertex stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Direct,
    Index8,
    Index16,
}

impl Mode {
    fn from_bits(v: u32) -> Option<Self> {
        match v & 3 {
            1 => Some(Self::Direct),
            2 => Some(Self::Index8),
            3 => Some(Self::Index16),
            _ => None,
        }
    }

    fn index_size(self) -> usize {
        match self {
            Self::Direct => 0,
            Self::Index8 => 1,
            Self::Index16 => 2,
        }
    }
}

/// Component format for position / normal / texcoord.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Comp {
    U8,
    S8,
    U16,
    S16,
    F32,
}

impl Comp {
    fn from_bits(v: u32) -> Self {
        match v & 7 {
            0 => Self::U8,
            1 => Self::S8,
            2 => Self::U16,
            3 => Self::S16,
            _ => Self::F32, // 4; 5-7 are invalid, treated as float
        }
    }

    fn size(self) -> usize {
        match self {
            Self::U8 | Self::S8 => 1,
            Self::U16 | Self::S16 => 2,
            Self::F32 => 4,
        }
    }

    /// Dequantisation scale for `frac` fraction bits (floats are never scaled).
    fn scale(self, frac: u32) -> f32 {
        match self {
            Self::F32 => 1.0,
            _ => 1.0 / (1u32 << (frac & 31)) as f32,
        }
    }

    /// Fixed normal scale (Dolphin FracAdjust): u8 7, s8 6, u16 15, s16 14 bits.
    fn normal_scale(self) -> f32 {
        match self {
            Self::U8 => 1.0 / 128.0,
            Self::S8 => 1.0 / 64.0,
            Self::U16 => 1.0 / 32768.0,
            Self::S16 => 1.0 / 16384.0,
            Self::F32 => 1.0,
        }
    }

    #[inline]
    fn read(self, buf: &[u8], off: usize) -> f32 {
        match self {
            Self::U8 => rd8(buf, off) as f32,
            Self::S8 => rd8(buf, off) as i8 as f32,
            Self::U16 => rd16(buf, off) as f32,
            Self::S16 => rd16(buf, off) as i16 as f32,
            Self::F32 => f32::from_bits(rd32(buf, off)),
        }
    }
}

/// Colour formats (VAT ClrNComp).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClrFmt {
    Rgb565,
    Rgb888,
    Rgb888x,
    Rgba4444,
    Rgba6666,
    Rgba8888,
}

impl ClrFmt {
    fn from_bits(v: u32) -> Self {
        match v & 7 {
            0 => Self::Rgb565,
            1 => Self::Rgb888,
            2 => Self::Rgb888x,
            3 => Self::Rgba4444,
            4 => Self::Rgba6666,
            _ => Self::Rgba8888, // 5; 6-7 invalid
        }
    }

    fn size(self) -> usize {
        match self {
            Self::Rgb565 | Self::Rgba4444 => 2,
            Self::Rgb888 | Self::Rgba6666 => 3,
            Self::Rgb888x | Self::Rgba8888 => 4,
        }
    }

    fn read(self, buf: &[u8], off: usize) -> [f32; 4] {
        // Expand n-bit channels to 8 bits the way the hardware/Dolphin does.
        let e5 = |v: u32| ((v << 3) | (v >> 2)) as f32 / 255.0;
        let e6 = |v: u32| ((v << 2) | (v >> 4)) as f32 / 255.0;
        let e4 = |v: u32| (v * 0x11) as f32 / 255.0;
        let b = |i: usize| rd8(buf, off + i) as f32 / 255.0;
        match self {
            Self::Rgb565 => {
                let v = rd16(buf, off) as u32;
                [e5(v >> 11), e6((v >> 5) & 0x3F), e5(v & 0x1F), 1.0]
            }
            Self::Rgb888 | Self::Rgb888x => [b(0), b(1), b(2), 1.0],
            Self::Rgba4444 => {
                let v = rd16(buf, off) as u32;
                [
                    e4(v >> 12),
                    e4((v >> 8) & 0xF),
                    e4((v >> 4) & 0xF),
                    e4(v & 0xF),
                ]
            }
            Self::Rgba6666 => {
                let v = (rd8(buf, off) as u32) << 16
                    | (rd8(buf, off + 1) as u32) << 8
                    | rd8(buf, off + 2) as u32;
                [
                    e6(v >> 18),
                    e6((v >> 12) & 0x3F),
                    e6((v >> 6) & 0x3F),
                    e6(v & 0x3F),
                ]
            }
            Self::Rgba8888 => [b(0), b(1), b(2), b(3)],
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    PnMtx,
    TexMtx(usize),
    Pos {
        comp: Comp,
        n: usize,
        scale: f32,
    },
    /// `n` = 3 or 9 (NBT); `index3` = three separate indices for N, B, T.
    Nrm {
        comp: Comp,
        n: usize,
        scale: f32,
        index3: bool,
    },
    Clr {
        slot: usize,
        fmt: ClrFmt,
    },
    Tex {
        slot: usize,
        comp: Comp,
        n: usize,
        scale: f32,
    },
}

#[derive(Clone, Copy, Debug)]
struct Attr {
    kind: Kind,
    mode: Mode,
    /// CP array number (0 pos, 1 nrm, 2-3 clr, 4-11 tex) for indexed reads.
    array: usize,
}

/// Decoded per-VAT layout: attribute list in stream order plus defaults.
#[derive(Clone, Debug)]
struct VertexLayout {
    attrs: Vec<Attr>,
    size: usize,
    def_pnmtx: u8,
    def_texmtx: [u8; 8],
}

impl VertexLayout {
    fn new(state: &GxState, vat: u8) -> Self {
        let cp = &state.cp;
        let v = (vat & 7) as usize;
        let (vcd_lo, vcd_hi) = (cp[0x50], cp[0x60]);
        let (a, b, c) = (cp[0x70 + v], cp[0x80 + v], cp[0x90 + v]);
        let bits = |r: u32, s: u32, n: u32| (r >> s) & ((1 << n) - 1);

        // Texcoord VAT fields: (elements bit, format, frac) per TEX0-7.
        let tex_fmt: [(u32, u32, u32); 8] = [
            (bits(a, 21, 1), bits(a, 22, 3), bits(a, 25, 5)),
            (bits(b, 0, 1), bits(b, 1, 3), bits(b, 4, 5)),
            (bits(b, 9, 1), bits(b, 10, 3), bits(b, 13, 5)),
            (bits(b, 18, 1), bits(b, 19, 3), bits(b, 22, 5)),
            (bits(b, 27, 1), bits(b, 28, 3), bits(c, 0, 5)),
            (bits(c, 5, 1), bits(c, 6, 3), bits(c, 9, 5)),
            (bits(c, 14, 1), bits(c, 15, 3), bits(c, 18, 5)),
            (bits(c, 23, 1), bits(c, 24, 3), bits(c, 27, 5)),
        ];

        let mut attrs = Vec::with_capacity(8);
        if vcd_lo & 1 != 0 {
            attrs.push(Attr {
                kind: Kind::PnMtx,
                mode: Mode::Direct,
                array: 0,
            });
        }
        for t in 0..8 {
            if vcd_lo & (1 << (1 + t)) != 0 {
                attrs.push(Attr {
                    kind: Kind::TexMtx(t),
                    mode: Mode::Direct,
                    array: 0,
                });
            }
        }
        if let Some(mode) = Mode::from_bits(vcd_lo >> 9) {
            let comp = Comp::from_bits(bits(a, 1, 3));
            let n = if bits(a, 0, 1) != 0 { 3 } else { 2 };
            let scale = comp.scale(bits(a, 4, 5));
            attrs.push(Attr {
                kind: Kind::Pos { comp, n, scale },
                mode,
                array: 0,
            });
        }
        if let Some(mode) = Mode::from_bits(vcd_lo >> 11) {
            let comp = Comp::from_bits(bits(a, 10, 3));
            let nbt = bits(a, 9, 1) != 0;
            let index3 = nbt && mode != Mode::Direct && bits(a, 31, 1) != 0;
            let kind = Kind::Nrm {
                comp,
                n: if nbt { 9 } else { 3 },
                scale: comp.normal_scale(),
                index3,
            };
            attrs.push(Attr {
                kind,
                mode,
                array: 1,
            });
        }
        for slot in 0..2 {
            if let Some(mode) = Mode::from_bits(vcd_lo >> (13 + 2 * slot)) {
                let fmt = ClrFmt::from_bits(bits(a, 14 + 4 * slot as u32, 3));
                attrs.push(Attr {
                    kind: Kind::Clr { slot, fmt },
                    mode,
                    array: 2 + slot,
                });
            }
        }
        for (slot, &(elems, fmt, frac)) in tex_fmt.iter().enumerate() {
            if let Some(mode) = Mode::from_bits(vcd_hi >> (2 * slot)) {
                let comp = Comp::from_bits(fmt);
                let kind = Kind::Tex {
                    slot,
                    comp,
                    n: 1 + elems as usize,
                    scale: comp.scale(frac),
                };
                attrs.push(Attr {
                    kind,
                    mode,
                    array: 4 + slot,
                });
            }
        }

        let size = attrs.iter().map(Attr::stream_size).sum();
        // Matrix index A: PN 0-5, TEX0-3 at 6+6n. Matrix index B: TEX4-7 at 6n.
        let (ma, mb) = (cp[0x30], cp[0x40]);
        let mut def_texmtx = [0u8; 8];
        for (t, m) in def_texmtx.iter_mut().enumerate() {
            *m = if t < 4 {
                bits(ma, 6 + 6 * t as u32, 6)
            } else {
                bits(mb, 6 * (t as u32 - 4), 6)
            } as u8;
        }
        Self {
            attrs,
            size,
            def_pnmtx: bits(ma, 0, 6) as u8,
            def_texmtx,
        }
    }
}

impl Attr {
    /// Bytes this attribute occupies in the vertex stream.
    fn stream_size(&self) -> usize {
        match (self.kind, self.mode) {
            (Kind::PnMtx | Kind::TexMtx(_), _) => 1,
            (Kind::Nrm { index3: true, .. }, m) => 3 * m.index_size(),
            (_, m @ (Mode::Index8 | Mode::Index16)) => m.index_size(),
            (Kind::Pos { comp, n, .. } | Kind::Nrm { comp, n, .. }, _) => comp.size() * n,
            (Kind::Tex { comp, n, .. }, _) => comp.size() * n,
            (Kind::Clr { fmt, .. }, _) => fmt.size(),
        }
    }
}

#[inline]
fn rd8(buf: &[u8], off: usize) -> u8 {
    buf.get(off).copied().unwrap_or(0)
}

#[inline]
fn rd16(buf: &[u8], off: usize) -> u16 {
    (rd8(buf, off) as u16) << 8 | rd8(buf, off + 1) as u16
}

#[inline]
fn rd32(buf: &[u8], off: usize) -> u32 {
    (rd16(buf, off) as u32) << 16 | rd16(buf, off + 2) as u32
}

/// Bytes per vertex for VAT `vat` under the current CP VCD/VAT registers.
pub fn vertex_size(state: &GxState, vat: u8) -> usize {
    VertexLayout::new(state, vat).size
}

/// Decode all vertices of a draw. `ram` = 24 MB MEM1 slice (index with crate::phys).
pub fn decode(batch: &DrawBatch, ram: &[u8]) -> Vec<Vertex> {
    let lay = VertexLayout::new(&batch.state, batch.vat);
    let cp = &batch.state.cp;
    // Zero-size layout (no attributes): emit `count` default vertices.
    let avail = batch.data.len().checked_div(lay.size).unwrap_or(usize::MAX);
    if avail < batch.count as usize {
        log::warn!("vertex: draw has {} of {} vertices", avail, batch.count);
    }
    let count = avail.min(batch.count as usize);

    let mut out = Vec::with_capacity(count);
    let data = &batch.data[..];
    let mut p = 0usize;
    for _ in 0..count {
        let mut v = Vertex {
            pnmtx: lay.def_pnmtx,
            texmtx: lay.def_texmtx,
            ..Default::default()
        };
        for at in &lay.attrs {
            // Resolve (buffer, offset) of the attribute's data: inline or in RAM.
            let src = |p: usize, k: usize| -> (&[u8], usize) {
                let idx = match at.mode {
                    Mode::Direct => return (data, p),
                    Mode::Index8 => rd8(data, p + k) as u32,
                    Mode::Index16 => rd16(data, p + 2 * k) as u32,
                };
                let addr = cp[0xA0 + at.array].wrapping_add(idx.wrapping_mul(cp[0xB0 + at.array]));
                (ram, phys(addr))
            };
            match at.kind {
                Kind::PnMtx => v.pnmtx = rd8(data, p) & 0x3F,
                Kind::TexMtx(t) => v.texmtx[t] = rd8(data, p) & 0x3F,
                Kind::Pos { comp, n, scale } => {
                    let (buf, o) = src(p, 0);
                    for i in 0..n {
                        v.pos[i] = comp.read(buf, o + i * comp.size()) * scale;
                    }
                }
                Kind::Nrm { comp, scale, .. } => {
                    // Only the normal itself is kept; binormal/tangent are skipped.
                    let (buf, o) = src(p, 0);
                    for i in 0..3 {
                        v.nrm[i] = comp.read(buf, o + i * comp.size()) * scale;
                    }
                }
                Kind::Clr { slot, fmt } => {
                    let (buf, o) = src(p, 0);
                    v.clr[slot] = fmt.read(buf, o);
                }
                Kind::Tex {
                    slot,
                    comp,
                    n,
                    scale,
                } => {
                    let (buf, o) = src(p, 0);
                    for i in 0..n {
                        v.tex[slot][i] = comp.read(buf, o + i * comp.size()) * scale;
                    }
                }
            }
            p += at.stream_size();
        }
        out.push(v);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Primitive;
    use std::sync::Arc;

    const POS_F32_XYZ: u32 = 1 | (4 << 1);

    fn state(vcd_lo: u32, vcd_hi: u32, a: u32, b: u32, c: u32) -> GxState {
        let mut s = GxState::new();
        s.cp[0x50] = vcd_lo;
        s.cp[0x60] = vcd_hi;
        s.cp[0x70] = a;
        s.cp[0x80] = b;
        s.cp[0x90] = c;
        s
    }

    fn batch(s: GxState, count: u16, data: Vec<u8>) -> DrawBatch {
        DrawBatch {
            prim: Primitive::Triangles,
            vat: 0,
            count,
            data,
            state: Arc::new(s),
        }
    }

    fn f32s(v: &[f32]) -> Vec<u8> {
        v.iter().flat_map(|f| f.to_be_bytes()).collect()
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-4
    }

    #[test]
    fn direct_f32_xyz_position() {
        let s = state(1 << 9, 0, POS_F32_XYZ, 0, 0);
        assert_eq!(vertex_size(&s, 0), 12);
        let data = f32s(&[1.0, -2.5, 3.0, 4.0, 5.0, 6.0]);
        let vs = decode(&batch(s, 2, data), &[]);
        assert_eq!(vs.len(), 2);
        assert_eq!(vs[0].pos, [1.0, -2.5, 3.0]);
        assert_eq!(vs[1].pos, [4.0, 5.0, 6.0]);
    }

    #[test]
    fn s16_position_frac_and_xy() {
        // s16 xyz, frac 4.
        let s = state(1 << 9, 0, 1 | (3 << 1) | (4 << 4), 0, 0);
        assert_eq!(vertex_size(&s, 0), 6);
        let data = [0x00, 0x10, 0xFF, 0xE0, 0x01, 0x08].to_vec(); // 16, -32, 264
        let v = decode(&batch(s, 1, data), &[])[0];
        assert_eq!(v.pos, [1.0, -2.0, 16.5]);
        // xy only (elements bit 0): z = 0, u8 frac 1.
        let s = state(1 << 9, 0, 1 << 4, 0, 0);
        assert_eq!(vertex_size(&s, 0), 2);
        let v = decode(&batch(s, 1, vec![3, 200]), &[])[0];
        assert_eq!(v.pos, [1.5, 100.0, 0.0]);
    }

    #[test]
    fn indexed_positions() {
        let mut ram = vec![0u8; 0x200];
        for (i, f) in [10.0f32, 11.0, 12.0, 20.0, 21.0, 22.0].iter().enumerate() {
            // Stride 16: element 0 at 0x100, element 1 at 0x110.
            let off = 0x100 + (i / 3) * 16 + (i % 3) * 4;
            ram[off..off + 4].copy_from_slice(&f.to_be_bytes());
        }
        let mut s = state(2 << 9, 0, POS_F32_XYZ, 0, 0);
        s.cp[0xA0] = 0x8000_0100; // cached mirror, phys() strips it
        s.cp[0xB0] = 16;
        assert_eq!(vertex_size(&s, 0), 1);
        let vs = decode(&batch(s.clone(), 2, vec![1, 0]), &ram);
        assert_eq!(vs[0].pos, [20.0, 21.0, 22.0]);
        assert_eq!(vs[1].pos, [10.0, 11.0, 12.0]);

        s.cp[0x50] = 3 << 9;
        assert_eq!(vertex_size(&s, 0), 2);
        let vs = decode(&batch(s, 2, vec![0, 1, 0, 0]), &ram);
        assert_eq!(vs[0].pos, [20.0, 21.0, 22.0]);
        assert_eq!(vs[1].pos, [10.0, 11.0, 12.0]);
    }

    fn clr(fmt: u32, bytes: &[u8]) -> [f32; 4] {
        let s = state(1 << 13, 0, fmt << 14, 0, 0);
        assert_eq!(vertex_size(&s, 0), bytes.len());
        decode(&batch(s, 1, bytes.to_vec()), &[])[0].clr[0]
    }

    #[test]
    fn colour_formats() {
        assert_eq!(clr(0, &[0xF8, 0x1F]), [1.0, 0.0, 1.0, 1.0]); // RGB565
        assert_eq!(clr(1, &[0xFF, 0x00, 0x33]), [1.0, 0.0, 0.2, 1.0]); // RGB888
        assert_eq!(clr(2, &[0x00, 0xFF, 0x00, 0x12]), [0.0, 1.0, 0.0, 1.0]); // RGB888x
        assert_eq!(clr(3, &[0xF0, 0x5A]), [1.0, 0.0, 1.0 / 3.0, 10.0 / 15.0]); // RGBA4444
                                                                               // RGBA6666: r=63 g=0 b=63 a=0 -> 0b111111_000000_111111_000000
        assert_eq!(clr(4, &[0xFC, 0x0F, 0xC0]), [1.0, 0.0, 1.0, 0.0]);
        assert_eq!(clr(5, &[0x00, 0x33, 0x66, 0xFF]), [0.0, 0.2, 0.4, 1.0]); // RGBA8888
    }

    #[test]
    fn colour1_and_indexed_colour() {
        let mut ram = vec![0u8; 0x40];
        ram[0x24..0x28].copy_from_slice(&[0xFF, 0x00, 0x00, 0x80]);
        // CLR0 direct RGB888, CLR1 index8 RGBA8888.
        let mut s = state((1 << 13) | (2 << 15), 0, (1 << 14) | (5 << 18), 0, 0);
        s.cp[0xA3] = 0x20;
        s.cp[0xB3] = 4;
        assert_eq!(vertex_size(&s, 0), 4);
        let v = decode(&batch(s, 1, vec![0, 0xFF, 0, 1]), &ram)[0];
        assert_eq!(v.clr[0], [0.0, 1.0, 0.0, 1.0]);
        assert!(close(v.clr[1][3], 128.0 / 255.0) && v.clr[1][0] == 1.0);
    }

    #[test]
    fn normals() {
        // s8 normal: fixed frac 6 regardless of VAT frac fields.
        let s = state(1 << 11, 0, 1 << 10, 0, 0);
        assert_eq!(vertex_size(&s, 0), 3);
        let v = decode(&batch(s, 1, vec![0x40, 0xC0, 0x20]), &[])[0];
        assert_eq!(v.nrm, [1.0, -1.0, 0.5]);
        // s16 normal: frac 14.
        let s = state(1 << 11, 0, 3 << 10, 0, 0);
        let v = decode(&batch(s, 1, vec![0x40, 0, 0, 0, 0xC0, 0]), &[])[0];
        assert_eq!(v.nrm, [1.0, 0.0, -1.0]);
        // NBT f32 direct: 36 bytes, normal taken from the first triple.
        let s = state(1 << 11, 0, (1 << 9) | (4 << 10), 0, 0);
        assert_eq!(vertex_size(&s, 0), 36);
        let mut f = vec![0.0f32; 9];
        f[..3].copy_from_slice(&[0.0, 1.0, 0.0]);
        f[3] = 9.0;
        let v = decode(&batch(s, 1, f32s(&f)), &[])[0];
        assert_eq!(v.nrm, [0.0, 1.0, 0.0]);
    }

    #[test]
    fn normal_nbt_index3() {
        let mut ram = vec![0u8; 0x100];
        ram[0x10..0x13].copy_from_slice(&[0x40, 0, 0]); // element 2 (stride 8)
                                                        // NBT s8 index8 with NormalIndex3: three index bytes per vertex.
        let mut s = state(2 << 11, 0, (1 << 9) | (1 << 10) | (1 << 31), 0, 0);
        s.cp[0xB1] = 8;
        assert_eq!(vertex_size(&s, 0), 3);
        let v = decode(&batch(s.clone(), 1, vec![2, 5, 6]), &ram)[0];
        assert_eq!(v.nrm, [1.0, 0.0, 0.0]);
        // Without index3, a single index.
        s.cp[0x70] &= !(1 << 31);
        assert_eq!(vertex_size(&s, 0), 1);
    }

    #[test]
    fn tex_coords() {
        // TEX0: s16 st frac 8 (VAT A). TEX1: u8 s-only frac 2 (VAT B).
        let a = (1 << 21) | (3 << 22) | (8 << 25);
        let b = 2 << 4;
        let s = state(0, 1 | (1 << 2), a, b, 0);
        assert_eq!(vertex_size(&s, 0), 5);
        let v = decode(&batch(s, 1, vec![0x01, 0x80, 0xFF, 0x00, 6]), &[])[0];
        assert_eq!(v.tex[0], [1.5, -1.0]);
        assert_eq!(v.tex[1], [1.5, 0.0]);
        // TEX7 f32 st (VAT C), index16 from RAM.
        let mut ram = vec![0u8; 0x40];
        ram[0x30..0x38].copy_from_slice(&f32s(&[0.25, 0.75]));
        let mut s = state(0, 3 << 14, 0, 0, (1 << 23) | (4 << 24) | (31 << 27));
        s.cp[0xAB] = 0x10;
        s.cp[0xBB] = 8;
        let v = decode(&batch(s, 1, vec![0, 4]), &ram)[0];
        assert_eq!(v.tex[7], [0.25, 0.75]); // frac ignored for floats
    }

    #[test]
    fn matrix_indices_and_defaults() {
        let mut s = state(1 << 9, 0, POS_F32_XYZ, 0, 0);
        // Matrix index A: PN 3, TEX0 6, TEX3 9; B: TEX4 12, TEX7 15.
        s.cp[0x30] = 3 | (6 << 6) | (9 << 24);
        s.cp[0x40] = 12 | (15 << 18);
        let v = decode(&batch(s.clone(), 1, f32s(&[0.0; 3])), &[])[0];
        assert_eq!(v.pnmtx, 3);
        assert_eq!(v.texmtx, [6, 0, 0, 9, 12, 0, 0, 15]);
        // PNMTXIDX + TEX1MTXIDX present as direct bytes.
        s.cp[0x50] |= 1 | (1 << 2);
        assert_eq!(vertex_size(&s, 0), 14);
        let mut data = vec![30, 42];
        data.extend(f32s(&[1.0, 2.0, 3.0]));
        let v = decode(&batch(s, 1, data), &[])[0];
        assert_eq!(v.pnmtx, 30);
        assert_eq!(v.texmtx, [6, 42, 0, 9, 12, 0, 0, 15]);
        assert_eq!(v.pos, [1.0, 2.0, 3.0]);
    }

    #[test]
    fn multi_attribute_ordering() {
        // PNMTX, POS f32 xyz, NRM s8, CLR0 RGBA8888, CLR1 RGB565, TEX0 f32 st, TEX2 u8 s.
        let vcd_lo = 1 | (1 << 9) | (1 << 11) | (1 << 13) | (1 << 15);
        let vcd_hi = 1 | (1 << 4);
        let a = POS_F32_XYZ | (1 << 10) | (5 << 14) | (1 << 21) | (4 << 22);
        let b = 0; // TEX2 u8, s only, frac 0
        let s = state(vcd_lo, vcd_hi, a, b, 0);
        assert_eq!(vertex_size(&s, 0), 1 + 12 + 3 + 4 + 2 + 8 + 1);
        let mut vtx = vec![9];
        vtx.extend(f32s(&[1.0, 2.0, 3.0]));
        vtx.extend([0x40, 0, 0]);
        vtx.extend([0xFF, 0, 0, 0xFF]);
        vtx.extend([0x07, 0xE0]);
        vtx.extend(f32s(&[0.5, 0.25]));
        vtx.push(7);
        let mut data = vtx.clone();
        data.extend(&vtx);
        let vs = decode(&batch(s, 2, data), &[]);
        assert_eq!(vs.len(), 2);
        for v in vs {
            assert_eq!(v.pnmtx, 9);
            assert_eq!(v.pos, [1.0, 2.0, 3.0]);
            assert_eq!(v.nrm, [1.0, 0.0, 0.0]);
            assert_eq!(v.clr, [[1.0, 0.0, 0.0, 1.0], [0.0, 1.0, 0.0, 1.0]]);
            assert_eq!(v.tex[0], [0.5, 0.25]);
            assert_eq!(v.tex[2], [7.0, 0.0]);
        }
    }

    #[test]
    fn short_data_truncates() {
        let s = state(1 << 9, 0, POS_F32_XYZ, 0, 0);
        assert_eq!(decode(&batch(s, 3, vec![0; 20]), &[]).len(), 1);
    }
}
