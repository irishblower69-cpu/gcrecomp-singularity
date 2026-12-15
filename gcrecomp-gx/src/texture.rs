//! Texture setup (BP texture registers) and GameCube texture decoding to RGBA8.
//!
//! Reference: Dolphin `BPMemory.h` (TexMode0/TexImage0/TexImage3/TexTLUT) and
//! `TextureDecoder_Generic.cpp`.

use crate::state::GxState;

pub const FMT_I4: u32 = 0;
pub const FMT_I8: u32 = 1;
pub const FMT_IA4: u32 = 2;
pub const FMT_IA8: u32 = 3;
pub const FMT_RGB565: u32 = 4;
pub const FMT_RGB5A3: u32 = 5;
pub const FMT_RGBA8: u32 = 6;
pub const FMT_C4: u32 = 8;
pub const FMT_C8: u32 = 9;
pub const FMT_C14X2: u32 = 10;
pub const FMT_CMPR: u32 = 14;

pub const TLUT_IA8: u32 = 0;
pub const TLUT_RGB565: u32 = 1;
pub const TLUT_RGB5A3: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TexDesc {
    /// Physical address of the base level.
    pub addr: u32,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    /// Byte offset of the TLUT in tmem.
    pub tlut_tmem: u32,
    pub tlut_format: u32,
    /// 0 = clamp, 1 = repeat, 2 = mirror.
    pub wrap_s: u32,
    pub wrap_t: u32,
    pub mag_linear: bool,
    pub min_linear: bool,
    pub mipmaps: bool,
}

/// BP register for `unit` given the unit-0 register of a 4-register group.
#[inline]
fn tex_reg(base: usize, unit: usize) -> usize {
    let unit = unit & 7;
    // Units 0-3 at base+n, units 4-7 at base+0x20+(n-4).
    if unit < 4 {
        base + unit
    } else {
        base + 0x20 + (unit - 4)
    }
}

/// Texture unit 0..7 from BP regs (TX_SETMODE0, TX_SETIMAGE0, TX_SETIMAGE3, TX_SETTLUT).
pub fn texture_desc(state: &GxState, unit: usize) -> TexDesc {
    let mode0 = state.bp[tex_reg(0x80, unit)];
    let img0 = state.bp[tex_reg(0x88, unit)];
    let img3 = state.bp[tex_reg(0x94, unit)];
    let tlut = state.bp[tex_reg(0x98, unit)];
    let min_filter = (mode0 >> 5) & 7;
    TexDesc {
        addr: (img3 & 0x00FF_FFFF) << 5,
        width: (img0 & 0x3FF) + 1,
        height: ((img0 >> 10) & 0x3FF) + 1,
        format: (img0 >> 20) & 0xF,
        // tmem_offset is in 512-byte units (same encoding as the BP 0x65 TLUT load).
        tlut_tmem: (tlut & 0x3FF) << 9,
        tlut_format: (tlut >> 10) & 3,
        wrap_s: mode0 & 3,
        wrap_t: (mode0 >> 2) & 3,
        mag_linear: (mode0 >> 4) & 1 != 0,
        // Dolphin: Near=0, NearMipNear=1, NearMipLin=2, Linear=4, LinMipNear=5, LinMipLin=6.
        min_linear: min_filter & 4 != 0,
        mipmaps: min_filter & 3 != 0,
    }
}

/// (block width, block height, bytes per block) for a texture format.
fn block_info(format: u32) -> Option<(u32, u32, usize)> {
    Some(match format {
        FMT_I4 | FMT_C4 | FMT_CMPR => (8, 8, 32),
        FMT_I8 | FMT_IA4 | FMT_C8 => (8, 4, 32),
        FMT_IA8 | FMT_RGB565 | FMT_RGB5A3 | FMT_C14X2 => (4, 4, 32),
        FMT_RGBA8 => (4, 4, 64),
        _ => return None,
    })
}

/// Encoded byte size of the base level (dimensions padded to whole blocks).
pub fn encoded_size(width: u32, height: u32, format: u32) -> usize {
    match block_info(format) {
        Some((bw, bh, bytes)) => {
            let bx = width.div_ceil(bw) as usize;
            let by = height.div_ceil(bh) as usize;
            bx * by * bytes
        }
        None => 0,
    }
}

#[inline]
fn c3(v: u32) -> u8 {
    ((v << 5) | (v << 2) | (v >> 1)) as u8
}
#[inline]
fn c4(v: u32) -> u8 {
    ((v << 4) | v) as u8
}
#[inline]
fn c5(v: u32) -> u8 {
    ((v << 3) | (v >> 2)) as u8
}
#[inline]
fn c6(v: u32) -> u8 {
    ((v << 2) | (v >> 4)) as u8
}

#[inline]
fn be16(b: &[u8], off: usize) -> u32 {
    ((b[off] as u32) << 8) | b[off + 1] as u32
}

fn rgb565(v: u32) -> [u8; 4] {
    [c5((v >> 11) & 0x1F), c6((v >> 5) & 0x3F), c5(v & 0x1F), 255]
}

fn rgb5a3(v: u32) -> [u8; 4] {
    if v & 0x8000 != 0 {
        [c5((v >> 10) & 0x1F), c5((v >> 5) & 0x1F), c5(v & 0x1F), 255]
    } else {
        [
            c4((v >> 8) & 0xF),
            c4((v >> 4) & 0xF),
            c4(v & 0xF),
            c3((v >> 12) & 7),
        ]
    }
}

/// IA8 as a big-endian u16: high byte alpha, low byte intensity.
fn ia8(v: u32) -> [u8; 4] {
    let i = (v & 0xFF) as u8;
    [i, i, i, (v >> 8) as u8]
}

/// Look up palette entry `idx` (big-endian u16 in tmem); OOB -> transparent black.
fn tlut_color(desc: &TexDesc, tmem: &[u8], idx: u32) -> [u8; 4] {
    let off = desc.tlut_tmem as usize + idx as usize * 2;
    if off + 2 > tmem.len() {
        return [0; 4];
    }
    let v = be16(tmem, off);
    match desc.tlut_format {
        TLUT_IA8 => ia8(v),
        TLUT_RGB565 => rgb565(v),
        TLUT_RGB5A3 => rgb5a3(v),
        _ => [0; 4],
    }
}

/// Dolphin's hardware-accurate 3/8 + 5/8 blend for CMPR.
#[inline]
fn dxt_blend(v1: u8, v2: u8) -> u8 {
    ((v1 as u32 * 3 + v2 as u32 * 5) >> 3) as u8
}

/// Decode one pixel of an 8-byte CMPR (DXT1) sub-block.
fn cmpr_pixel(sb: &[u8], px: usize, py: usize) -> [u8; 4] {
    let c0 = be16(sb, 0);
    let c1 = be16(sb, 2);
    let sel = (sb[4 + py] >> (6 - 2 * px)) & 3;
    let a = rgb565(c0);
    let b = rgb565(c1);
    match sel {
        0 => a,
        1 => b,
        2 if c0 > c1 => [
            dxt_blend(b[0], a[0]),
            dxt_blend(b[1], a[1]),
            dxt_blend(b[2], a[2]),
            255,
        ],
        3 if c0 > c1 => [
            dxt_blend(a[0], b[0]),
            dxt_blend(a[1], b[1]),
            dxt_blend(a[2], b[2]),
            255,
        ],
        _ => {
            // 3-colour mode: average, with index 3 the same colour but transparent.
            let avg = |i: usize| ((a[i] as u32 + b[i] as u32) / 2) as u8;
            [avg(0), avg(1), avg(2), if sel == 2 { 255 } else { 0 }]
        }
    }
}

/// Decode pixel (px, py) inside block `b` (exactly one block of encoded bytes).
fn decode_pixel(desc: &TexDesc, b: &[u8], tmem: &[u8], px: usize, py: usize) -> [u8; 4] {
    match desc.format {
        FMT_I4 | FMT_C4 => {
            let byte = b[py * 4 + px / 2];
            let v = if px & 1 == 0 { byte >> 4 } else { byte & 0xF } as u32;
            if desc.format == FMT_C4 {
                tlut_color(desc, tmem, v)
            } else {
                let i = c4(v);
                [i, i, i, i]
            }
        }
        FMT_I8 => {
            let i = b[py * 8 + px];
            [i, i, i, i]
        }
        FMT_C8 => tlut_color(desc, tmem, b[py * 8 + px] as u32),
        FMT_IA4 => {
            let v = b[py * 8 + px] as u32;
            let i = c4(v & 0xF);
            [i, i, i, c4(v >> 4)]
        }
        FMT_IA8 => ia8(be16(b, (py * 4 + px) * 2)),
        FMT_RGB565 => rgb565(be16(b, (py * 4 + px) * 2)),
        FMT_RGB5A3 => rgb5a3(be16(b, (py * 4 + px) * 2)),
        FMT_C14X2 => tlut_color(desc, tmem, be16(b, (py * 4 + px) * 2) & 0x3FFF),
        FMT_RGBA8 => {
            let i = (py * 4 + px) * 2;
            [b[i + 1], b[32 + i], b[33 + i], b[i]]
        }
        FMT_CMPR => {
            let sub = (py / 4) * 2 + px / 4;
            cmpr_pixel(&b[sub * 8..sub * 8 + 8], px & 3, py & 3)
        }
        _ => [0; 4],
    }
}

/// Decode the base level to tightly-packed RGBA8 (width*height*4). Blocks that
/// lie (even partly) outside `ram` decode as transparent black.
pub fn decode(desc: &TexDesc, ram: &[u8], tmem: &[u8]) -> Vec<u8> {
    let (w, h) = (desc.width as usize, desc.height as usize);
    let mut out = vec![0u8; w * h * 4];
    let Some((bw, bh, bytes)) = block_info(desc.format) else {
        log::warn!("gx texture: unsupported format {}", desc.format);
        return out;
    };
    let (bw, bh) = (bw as usize, bh as usize);
    let blocks_x = w.div_ceil(bw);
    let blocks_y = h.div_ceil(bh);
    let base = crate::phys(desc.addr);
    for by in 0..blocks_y {
        for bx in 0..blocks_x {
            let start = base + (by * blocks_x + bx) * bytes;
            let Some(block) = ram.get(start..start + bytes) else {
                continue;
            };
            for py in 0..bh {
                let y = by * bh + py;
                if y >= h {
                    break;
                }
                for px in 0..bw {
                    let x = bx * bw + px;
                    if x >= w {
                        break;
                    }
                    let c = decode_pixel(desc, block, tmem, px, py);
                    let o = (y * w + x) * 4;
                    out[o..o + 4].copy_from_slice(&c);
                }
            }
        }
    }
    out
}

/// Number of TLUT entries a palette format can address.
fn tlut_entries(format: u32) -> usize {
    match format {
        FMT_C4 => 16,
        FMT_C8 => 256,
        FMT_C14X2 => 16384,
        _ => 0,
    }
}

fn hash_bytes(mut h: u64, data: &[u8]) -> u64 {
    const K: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut i = 0;
    while i + 8 <= data.len() {
        let mut w = [0u8; 8];
        w.copy_from_slice(&data[i..i + 8]);
        h = (h ^ u64::from_le_bytes(w)).wrapping_mul(K).rotate_left(29);
        i += 8;
    }
    for &b in &data[i..] {
        h = (h ^ b as u64).wrapping_mul(K);
    }
    h ^ (data.len() as u64)
}

/// Clamped sub-slice; empty when fully out of range.
fn clamp_slice(data: &[u8], start: usize, len: usize) -> &[u8] {
    let s = start.min(data.len());
    let e = start.saturating_add(len).min(data.len());
    &data[s..e]
}

/// Cheap content hash of the encoded bytes (+ TLUT for palette formats).
pub fn content_hash(desc: &TexDesc, ram: &[u8], tmem: &[u8]) -> u64 {
    tlut_hash(desc, tmem, ram_hash(desc, ram))
}

/// The palette bytes a colour-indexed texture reads, and a descriptor that
/// addresses them at offset 0 (pass both to `decode` / `tlut_hash` instead of
/// all of TMEM). Non-indexed formats get an empty palette.
pub fn tlut_window<'a>(
    desc: &TexDesc,
    tmem: &'a crate::state::Tmem,
) -> (TexDesc, std::borrow::Cow<'a, [u8]>) {
    let mut d = *desc;
    d.tlut_tmem = 0;
    (d, tmem.read(desc.tlut_tmem as usize, tlut_entries(desc.format) * 2))
}

/// Hash of the texel data in RAM plus the descriptor fields that shape it.
pub fn ram_hash(desc: &TexDesc, ram: &[u8]) -> u64 {
    let mut h = 0xCBF2_9CE4_8422_2325u64;
    h = hash_bytes(h, &[desc.format as u8, desc.tlut_format as u8]);
    h = hash_bytes(h, &desc.width.to_le_bytes());
    h = hash_bytes(h, &desc.height.to_le_bytes());
    let size = encoded_size(desc.width, desc.height, desc.format);
    hash_bytes(h, clamp_slice(ram, crate::phys(desc.addr), size))
}

/// Folds the palette (for colour-indexed formats) into a `ram_hash` value.
pub fn tlut_hash(desc: &TexDesc, tmem: &[u8], h: u64) -> u64 {
    let n = tlut_entries(desc.format);
    if n > 0 {
        return hash_bytes(h, clamp_slice(tmem, desc.tlut_tmem as usize, n * 2));
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn desc(format: u32, width: u32, height: u32) -> TexDesc {
        TexDesc {
            addr: 0x8000_0100,
            width,
            height,
            format,
            tlut_tmem: 0x200,
            tlut_format: TLUT_RGB565,
            wrap_s: 0,
            wrap_t: 0,
            mag_linear: false,
            min_linear: false,
            mipmaps: false,
        }
    }

    /// RAM with `data` placed at physical 0x100.
    fn ram_with(data: &[u8]) -> Vec<u8> {
        let mut ram = vec![0u8; 0x100 + data.len() + 64];
        ram[0x100..0x100 + data.len()].copy_from_slice(data);
        ram
    }

    fn px(out: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
        let o = ((y * w + x) * 4) as usize;
        [out[o], out[o + 1], out[o + 2], out[o + 3]]
    }

    #[test]
    fn sizes() {
        assert_eq!(encoded_size(8, 8, FMT_I4), 32);
        assert_eq!(encoded_size(9, 8, FMT_I4), 64);
        assert_eq!(encoded_size(8, 8, FMT_I8), 64);
        assert_eq!(encoded_size(4, 4, FMT_RGBA8), 64);
        assert_eq!(encoded_size(5, 5, FMT_RGB565), 128);
        assert_eq!(encoded_size(16, 16, FMT_CMPR), 128);
        assert_eq!(encoded_size(1, 1, FMT_C14X2), 32);
        assert_eq!(encoded_size(8, 8, 7), 0);
    }

    #[test]
    fn i4_two_blocks_tiling() {
        // 16x8: block 0 all 0x1 nibbles, block 1 all 0xF; first byte 0x2F.
        let mut d = vec![0x11u8; 32];
        d.extend(vec![0xFFu8; 32]);
        d[0] = 0x2F;
        let out = decode(&desc(FMT_I4, 16, 8), &ram_with(&d), &[]);
        assert_eq!(px(&out, 16, 0, 0), [0x22; 4]);
        assert_eq!(px(&out, 16, 1, 0), [0xFF; 4]);
        assert_eq!(px(&out, 16, 7, 7), [0x11; 4]);
        assert_eq!(px(&out, 16, 8, 0), [0xFF; 4]);
        assert_eq!(px(&out, 16, 15, 7), [0xFF; 4]);
    }

    #[test]
    fn i8_rows_and_padding() {
        // 10x5 -> 2x2 blocks of 8x4. Block 1 (top-right) holds 0x80.., block 2 bottom-left.
        let mut d = vec![0u8; 4 * 32];
        for i in 0..32 {
            d[i] = i as u8;
            d[32 + i] = 0x80 + i as u8;
            d[64 + i] = 0xC0;
        }
        let out = decode(&desc(FMT_I8, 10, 5), &ram_with(&d), &[]);
        assert_eq!(out.len(), 10 * 5 * 4);
        assert_eq!(px(&out, 10, 3, 2), [19; 4]);
        assert_eq!(px(&out, 10, 9, 1), [0x80 + 9; 4]);
        assert_eq!(px(&out, 10, 0, 4), [0xC0; 4]);
        assert_eq!(px(&out, 10, 9, 4), [0; 4]);
    }

    #[test]
    fn ia4_and_ia8() {
        let mut d = vec![0u8; 32];
        d[0] = 0xA5; // alpha 0xA, intensity 0x5
        let out = decode(&desc(FMT_IA4, 8, 4), &ram_with(&d), &[]);
        assert_eq!(px(&out, 8, 0, 0), [0x55, 0x55, 0x55, 0xAA]);

        let mut d = vec![0u8; 32];
        d[2] = 0x40; // pixel 1: alpha
        d[3] = 0xC8; // intensity
        let out = decode(&desc(FMT_IA8, 4, 4), &ram_with(&d), &[]);
        assert_eq!(px(&out, 4, 1, 0), [0xC8, 0xC8, 0xC8, 0x40]);
    }

    #[test]
    fn rgb565_two_blocks() {
        let mut d = vec![0u8; 64];
        d[0..2].copy_from_slice(&0xF800u16.to_be_bytes()); // red
        d[32 + 30..32 + 32].copy_from_slice(&0x07E0u16.to_be_bytes()); // block 1 last px green
        d[2..4].copy_from_slice(&0x8410u16.to_be_bytes()); // r=16,g=32,b=16
        let out = decode(&desc(FMT_RGB565, 8, 4), &ram_with(&d), &[]);
        assert_eq!(px(&out, 8, 0, 0), [255, 0, 0, 255]);
        assert_eq!(px(&out, 8, 1, 0), [0x84, 0x82, 0x84, 255]);
        assert_eq!(px(&out, 8, 7, 3), [0, 255, 0, 255]);
        assert_eq!(px(&out, 8, 4, 0), [0, 0, 0, 255]);
    }

    #[test]
    fn rgb5a3_both_modes() {
        let mut d = vec![0u8; 32];
        d[0..2].copy_from_slice(&0xFC00u16.to_be_bytes()); // opaque, r=31
        d[2..4].copy_from_slice(&0x4F84u16.to_be_bytes()); // a=4, r=F, g=8, b=4
        let out = decode(&desc(FMT_RGB5A3, 4, 4), &ram_with(&d), &[]);
        assert_eq!(px(&out, 4, 0, 0), [255, 0, 0, 255]);
        assert_eq!(px(&out, 4, 1, 0), [0xFF, 0x88, 0x44, 0x92]);
    }

    #[test]
    fn rgba8_ar_gb_halves() {
        let mut d = vec![0u8; 128];
        // Block 0 pixel 5 (x=1,y=1): A=0x11 R=0x22 G=0x33 B=0x44.
        d[10] = 0x11;
        d[11] = 0x22;
        d[42] = 0x33;
        d[43] = 0x44;
        // Block 1 pixel 0.
        d[64] = 0xAA;
        d[65] = 0xBB;
        d[96] = 0xCC;
        d[97] = 0xDD;
        let out = decode(&desc(FMT_RGBA8, 8, 4), &ram_with(&d), &[]);
        assert_eq!(px(&out, 8, 1, 1), [0x22, 0x33, 0x44, 0x11]);
        assert_eq!(px(&out, 8, 4, 0), [0xBB, 0xCC, 0xDD, 0xAA]);
    }

    fn tmem_with(desc: &TexDesc, entries: &[(usize, u16)]) -> Vec<u8> {
        let mut t = vec![0u8; 0x200 + 0x8000 + 16];
        for &(i, v) in entries {
            let o = desc.tlut_tmem as usize + i * 2;
            t[o..o + 2].copy_from_slice(&v.to_be_bytes());
        }
        t
    }

    #[test]
    fn palette_formats() {
        // C4 with RGB565 TLUT.
        let dc = desc(FMT_C4, 8, 8);
        let tm = tmem_with(&dc, &[(1, 0x001F), (0xF, 0xF800)]);
        let mut d = vec![0u8; 32];
        d[0] = 0x1F;
        let out = decode(&dc, &ram_with(&d), &tm);
        assert_eq!(px(&out, 8, 0, 0), [0, 0, 255, 255]);
        assert_eq!(px(&out, 8, 1, 0), [255, 0, 0, 255]);

        // C8 with IA8 TLUT.
        let mut dc = desc(FMT_C8, 8, 4);
        dc.tlut_format = TLUT_IA8;
        let tm = tmem_with(&dc, &[(200, 0x7F30)]);
        let mut d = vec![0u8; 32];
        d[9] = 200; // x=1,y=1
        let out = decode(&dc, &ram_with(&d), &tm);
        assert_eq!(px(&out, 8, 1, 1), [0x30, 0x30, 0x30, 0x7F]);

        // C14X2 with RGB5A3 TLUT, top two bits ignored.
        let mut dc = desc(FMT_C14X2, 4, 4);
        dc.tlut_format = TLUT_RGB5A3;
        let tm = tmem_with(&dc, &[(0x1234, 0x83E0)]);
        let mut d = vec![0u8; 32];
        d[0..2].copy_from_slice(&0xD234u16.to_be_bytes());
        let out = decode(&dc, &ram_with(&d), &tm);
        assert_eq!(px(&out, 4, 0, 0), [0, 255, 0, 255]);

        // TLUT beyond tmem -> transparent black.
        let out = decode(&dc, &ram_with(&d), &[0u8; 16]);
        assert_eq!(px(&out, 4, 0, 0), [0; 4]);
    }

    fn cmpr_sub(c0: u16, c1: u16, rows: [u8; 4]) -> [u8; 8] {
        let a = c0.to_be_bytes();
        let b = c1.to_be_bytes();
        [a[0], a[1], b[0], b[1], rows[0], rows[1], rows[2], rows[3]]
    }

    #[test]
    fn cmpr_four_colour() {
        // White (c0) > black (c1): indices 0,1,2,3 on row 0.
        let mut d = vec![0u8; 32];
        d[0..8].copy_from_slice(&cmpr_sub(0xFFFF, 0x0000, [0b00_01_10_11, 0, 0, 0]));
        // Sub-block 1 (top-right) solid red, sub-block 2 (bottom-left) solid blue.
        d[8..16].copy_from_slice(&cmpr_sub(0xF800, 0x0000, [0; 4]));
        d[16..24].copy_from_slice(&cmpr_sub(0x001F, 0x0000, [0; 4]));
        let out = decode(&desc(FMT_CMPR, 8, 8), &ram_with(&d), &[]);
        assert_eq!(px(&out, 8, 0, 0), [255, 255, 255, 255]);
        assert_eq!(px(&out, 8, 1, 0), [0, 0, 0, 255]);
        // Dolphin blend: (0*3 + 255*5) >> 3 = 159, (255*3 + 0*5) >> 3 = 95.
        assert_eq!(px(&out, 8, 2, 0), [159, 159, 159, 255]);
        assert_eq!(px(&out, 8, 3, 0), [95, 95, 95, 255]);
        assert_eq!(px(&out, 8, 4, 0), [255, 0, 0, 255]);
        assert_eq!(px(&out, 8, 0, 4), [0, 0, 255, 255]);
        assert_eq!(px(&out, 8, 4, 4), [0, 0, 0, 255]);
    }

    #[test]
    fn cmpr_three_colour_and_padding() {
        // c0 <= c1: index 2 = average, index 3 = transparent. 5x5 -> one 8x8 block.
        let mut d = vec![0u8; 32];
        d[0..8].copy_from_slice(&cmpr_sub(0x0000, 0xFFFF, [0, 0b10_11_00_00, 0, 0]));
        let out = decode(&desc(FMT_CMPR, 5, 5), &ram_with(&d), &[]);
        assert_eq!(out.len(), 5 * 5 * 4);
        assert_eq!(px(&out, 5, 0, 1), [127, 127, 127, 255]);
        assert_eq!(px(&out, 5, 1, 1)[3], 0);
        assert_eq!(px(&out, 5, 2, 1), [0, 0, 0, 255]);
    }

    #[test]
    fn texture_desc_from_bp() {
        let mut s = GxState::new();
        // Unit 5 -> registers 0xA1, 0xA9, 0xB5, 0xB9.
        s.write_bp(0xA1, 0x1 | (0x2 << 2) | (1 << 4) | (6 << 5));
        s.write_bp(0xA9, 63 | (31 << 10) | (FMT_CMPR << 20));
        s.write_bp(0xB5, 0x0012_3460 >> 5);
        s.write_bp(0xB9, 0x3 | (TLUT_RGB5A3 << 10));
        let d = texture_desc(&s, 5);
        assert_eq!(d.addr, 0x0012_3460);
        assert_eq!((d.width, d.height, d.format), (64, 32, FMT_CMPR));
        assert_eq!((d.wrap_s, d.wrap_t), (1, 2));
        assert!(d.mag_linear && d.min_linear && d.mipmaps);
        assert_eq!(d.tlut_tmem, 0x600);
        assert_eq!(d.tlut_format, TLUT_RGB5A3);

        // Unit 0 -> registers 0x80, 0x88, 0x94, 0x98; nearest without mips.
        s.write_bp(0x80, 0);
        s.write_bp(0x88, 7 | (3 << 10) | (FMT_I8 << 20));
        s.write_bp(0x94, 0x100 >> 5);
        let d = texture_desc(&s, 0);
        assert_eq!((d.addr, d.width, d.height, d.format), (0x100, 8, 4, FMT_I8));
        assert!(!d.mag_linear && !d.min_linear && !d.mipmaps);
        // Linear without mips.
        s.write_bp(0x80, 4 << 5);
        let d = texture_desc(&s, 0);
        assert!(d.min_linear && !d.mipmaps);
    }

    #[test]
    fn tlut_offset_matches_fifo_convention() {
        // FIFO stores BP 0x65 palettes at (field & 0x3FF) << 9; TX_SETTLUT must agree.
        let mut s = GxState::new();
        s.write_bp(0x98, 0x3FF | (TLUT_RGB565 << 10) | (0x80 << 12));
        s.write_bp(0x88, 7 | (7 << 10) | (FMT_C4 << 20));
        s.write_bp(0x94, 0x100 >> 5);
        let d = texture_desc(&s, 0);
        assert_eq!(d.tlut_tmem, 0x3FF << 9);
        Arc::make_mut(&mut s.tmem).write((0x3FF << 9) + 2, &0x07E0u16.to_be_bytes());
        let (d, tlut) = tlut_window(&d, &s.tmem);
        let out = decode(&d, &ram_with(&[0x11u8; 32]), &tlut);
        assert_eq!(px(&out, 8, 0, 0), [0, 255, 0, 255]);
    }

    #[test]
    fn out_of_range_is_safe() {
        // Address past RAM end: all transparent, no panic.
        let mut d = desc(FMT_RGB565, 8, 8);
        d.addr = 0x81FF_FFE0;
        let out = decode(&d, &[0u8; 64], &[]);
        assert!(out.iter().all(|&b| b == 0));
        // Partially in range: first block decodes, second is transparent.
        let ram = ram_with(&[0xFFu8; 32]);
        let ram = &ram[..0x100 + 32];
        let out = decode(&desc(FMT_RGB565, 8, 4), ram, &[]);
        assert_eq!(px(&out, 8, 0, 0), [255, 255, 255, 255]);
        assert_eq!(px(&out, 8, 4, 0), [0; 4]);
        // Unknown format and huge TLUT offsets.
        assert!(decode(&desc(7, 4, 4), ram, &[]).iter().all(|&b| b == 0));
        let mut c = desc(FMT_C14X2, 4, 4);
        c.tlut_tmem = !0x1FF;
        let _ = decode(&c, ram, &[0u8; 16]);
        let _ = content_hash(&c, ram, &[0u8; 16]);
        let _ = content_hash(&d, &[], &[]);
    }

    #[test]
    fn hash_tracks_content_and_tlut() {
        let d = desc(FMT_C4, 8, 8);
        let ram = ram_with(&[0x12u8; 32]);
        let tm = tmem_with(&d, &[(1, 0x1234)]);
        let h0 = content_hash(&d, &ram, &tm);
        assert_eq!(h0, content_hash(&d, &ram, &tm));
        let mut ram2 = ram.clone();
        ram2[0x100 + 31] ^= 1;
        assert_ne!(h0, content_hash(&d, &ram2, &tm));
        let tm2 = tmem_with(&d, &[(1, 0x1235)]);
        assert_ne!(h0, content_hash(&d, &ram, &tm2));
        // Non-palette formats ignore tmem.
        let d = desc(FMT_I4, 8, 8);
        assert_eq!(content_hash(&d, &ram, &tm), content_hash(&d, &ram, &tm2));
    }
}
