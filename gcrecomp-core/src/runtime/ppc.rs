//! Helpers called by generated code to keep each translated instruction short.
//!
//! CR convention (shared with `CpuContext::get_cr_field`): field `f` lives in
//! bits `4f..4f+3` of `ctx.cr`, with LT=8, GT=4, EQ=2, SO=1 inside the nibble.
//! Architectural CR bit `bi` (0 = CR0.LT) is field `bi / 4`, nibble bit `3 - bi % 4`.

use super::context::CpuContext;
use super::memory::MemoryManager;

pub const XER_SO: u32 = 0x8000_0000;
pub const XER_CA: u32 = 0x2000_0000;

// --- Memory (big-endian; unmapped reads return 0, unmapped writes are dropped) ---

/// Offset of `n` bytes at cached main-RAM address `a`, if they lie entirely in
/// RAM (0x80000000-0x817FFFFF). Everything else takes the checked MMIO path.
#[inline(always)]
fn ram_off(a: u32, n: usize) -> Option<usize> {
    let o = a.wrapping_sub(0x8000_0000) as usize;
    (o + n <= 0x0180_0000).then_some(o)
}
#[inline(always)]
fn ram_get<const N: usize>(m: &MemoryManager, a: u32) -> Option<[u8; N]> {
    let o = ram_off(a, N)?;
    m.ram_slice().get(o..o + N)?.try_into().ok()
}
#[inline(always)]
fn ram_put<const N: usize>(m: &mut MemoryManager, a: u32, v: [u8; N]) -> bool {
    match ram_off(a, N).and_then(|o| m.ram_mut().get_mut(o..o + N)) {
        Some(dst) => {
            dst.copy_from_slice(&v);
            true
        }
        None => false,
    }
}

#[inline(always)]
fn watching() -> bool {
    super::tools::MEM_HOOK.load(AtomicOrdering::Relaxed)
}

#[inline]
pub fn r8(m: &MemoryManager, a: u32) -> u32 {
    let v = match ram_get::<1>(m, a) {
        Some(b) => b[0] as u32,
        None => m.read_u8(a).unwrap_or_else(|_| {
            super::tools::bad_access(a, 1, false);
            0
        }) as u32,
    };
    if watching() {
        super::tools::mem_access(a, 1, false, v as u64, 0);
    }
    v
}
#[inline]
pub fn r16(m: &MemoryManager, a: u32) -> u32 {
    let v = match ram_get::<2>(m, a) {
        Some(b) => u16::from_be_bytes(b) as u32,
        None => m.read_u16(a).unwrap_or_else(|_| {
            super::tools::bad_access(a, 2, false);
            0
        }) as u32,
    };
    if watching() {
        super::tools::mem_access(a, 2, false, v as u64, 0);
    }
    v
}
#[inline]
pub fn r16s(m: &MemoryManager, a: u32) -> u32 {
    r16(m, a) as u16 as i16 as i32 as u32
}
#[inline]
pub fn r32(m: &MemoryManager, a: u32) -> u32 {
    let v = match ram_get::<4>(m, a) {
        Some(b) => u32::from_be_bytes(b),
        None => m.read_u32(a).unwrap_or_else(|_| {
            super::tools::bad_access(a, 4, false);
            0
        }),
    };
    if watching() {
        super::tools::mem_access(a, 4, false, v as u64, 0);
    }
    v
}
#[inline]
pub fn w8(m: &mut MemoryManager, a: u32, v: u32) {
    if watching() {
        let old = ram_get::<1>(m, a).map_or(0, |b| b[0] as u64);
        super::tools::mem_access(a, 1, true, v as u8 as u64, old);
    }
    if !ram_put(m, a, [v as u8]) && m.write_u8(a, v as u8).is_err() {
        super::tools::bad_access(a, 1, true);
    }
}
#[inline]
pub fn w16(m: &mut MemoryManager, a: u32, v: u32) {
    if watching() {
        let old = ram_get::<2>(m, a).map_or(0, |b| u16::from_be_bytes(b) as u64);
        super::tools::mem_access(a, 2, true, v as u16 as u64, old);
    }
    if !ram_put(m, a, (v as u16).to_be_bytes()) && m.write_u16(a, v as u16).is_err() {
        super::tools::bad_access(a, 2, true);
    }
}
#[inline]
pub fn w32(m: &mut MemoryManager, a: u32, v: u32) {
    if watching() {
        let old = ram_get::<4>(m, a).map_or(0, |b| u32::from_be_bytes(b) as u64);
        super::tools::mem_access(a, 4, true, v as u64, old);
    }
    if !ram_put(m, a, v.to_be_bytes()) && m.write_u32(a, v).is_err() {
        super::tools::bad_access(a, 4, true);
    }
}
#[inline]
pub fn lfs(m: &MemoryManager, a: u32) -> f64 {
    f32::from_bits(r32(m, a)) as f64
}
#[inline]
pub fn lfd(m: &MemoryManager, a: u32) -> f64 {
    let v = match ram_get::<8>(m, a) {
        Some(b) => u64::from_be_bytes(b),
        None => m.read_u64(a).unwrap_or_else(|_| {
            super::tools::bad_access(a, 8, false);
            0
        }),
    };
    if watching() {
        super::tools::mem_access(a, 8, false, v, 0);
    }
    f64::from_bits(v)
}
#[inline]
pub fn stfs(m: &mut MemoryManager, a: u32, v: f64) {
    w32(m, a, (v as f32).to_bits());
}
#[inline]
pub fn stfd(m: &mut MemoryManager, a: u32, v: f64) {
    if watching() {
        let old = ram_get::<8>(m, a).map_or(0, u64::from_be_bytes);
        super::tools::mem_access(a, 8, true, v.to_bits(), old);
    }
    if !ram_put(m, a, v.to_bits().to_be_bytes()) && m.write_u64(a, v.to_bits()).is_err() {
        super::tools::bad_access(a, 8, true);
    }
}

/// dcbz / dcbz_l: zero the 32-byte cache block containing `a`.
pub fn dcbz(m: &mut MemoryManager, a: u32) {
    let base = a & !31;
    for i in 0..8 {
        w32(m, base + i * 4, 0);
    }
}

/// lswi: load `n` bytes (0 means 32) into consecutive registers from `rt`.
pub fn lswi(c: &mut CpuContext, m: &MemoryManager, rt: usize, ea: u32, n: u32) {
    let n = if n == 0 { 32 } else { n };
    let mut r = rt;
    for i in 0..n {
        let sh = 24 - 8 * (i % 4);
        if i % 4 == 0 {
            c.gpr[r] = 0;
        }
        c.gpr[r] |= r8(m, ea.wrapping_add(i)) << sh;
        if i % 4 == 3 {
            r = (r + 1) % 32;
        }
    }
}

/// stswi: store `n` bytes (0 means 32) from consecutive registers starting at `rs`.
pub fn stswi(c: &CpuContext, m: &mut MemoryManager, rs: usize, ea: u32, n: u32) {
    let n = if n == 0 { 32 } else { n };
    for i in 0..n {
        let r = (rs + (i / 4) as usize) % 32;
        let sh = 24 - 8 * (i % 4);
        w8(m, ea.wrapping_add(i), c.gpr[r] >> sh);
    }
}

// --- Condition register ---

#[inline]
fn so_bit(c: &CpuContext) -> u32 {
    (c.xer >> 31) & 1
}

#[inline]
pub fn set_crf(c: &mut CpuContext, f: u32, v: u32) {
    let sh = 4 * f;
    c.cr = (c.cr & !(0xF << sh)) | ((v & 0xF) << sh);
}

#[inline]
pub fn get_crf(c: &CpuContext, f: u32) -> u32 {
    (c.cr >> (4 * f)) & 0xF
}

/// Record form (`.`): CR0 = signed compare of `v` with 0, plus XER[SO].
#[inline]
pub fn cr0(c: &mut CpuContext, v: u32) {
    let s = v as i32;
    let r = if s < 0 {
        8
    } else if s > 0 {
        4
    } else {
        2
    };
    set_crf(c, 0, r | so_bit(c));
}

#[inline]
pub fn cmps(c: &mut CpuContext, f: u32, a: u32, b: u32) {
    let (a, b) = (a as i32, b as i32);
    let r = if a < b {
        8
    } else if a > b {
        4
    } else {
        2
    };
    set_crf(c, f, r | so_bit(c));
}

#[inline]
pub fn cmpu(c: &mut CpuContext, f: u32, a: u32, b: u32) {
    let r = if a < b {
        8
    } else if a > b {
        4
    } else {
        2
    };
    set_crf(c, f, r | so_bit(c));
}

/// fcmpu/fcmpo/ps_cmp*: unordered (NaN) sets the SO/FU bit.
#[inline]
pub fn fcmp(c: &mut CpuContext, f: u32, a: f64, b: f64) {
    let r = if a.is_nan() || b.is_nan() {
        1
    } else if a < b {
        8
    } else if a > b {
        4
    } else {
        2
    };
    set_crf(c, f, r);
}

#[inline]
pub fn crb(c: &CpuContext, bi: u32) -> bool {
    (c.cr >> (4 * (bi / 4) + (3 - bi % 4))) & 1 != 0
}

#[inline]
pub fn set_crb(c: &mut CpuContext, bi: u32, v: bool) {
    let sh = 4 * (bi / 4) + (3 - bi % 4);
    c.cr = (c.cr & !(1 << sh)) | ((v as u32) << sh);
}

/// mfcr: internal layout -> architectural (CR0 in bits 31..28).
pub fn mfcr(c: &CpuContext) -> u32 {
    (0..8).fold(0, |acc, f| acc | (get_crf(c, f) << (28 - 4 * f)))
}

/// mtcrf: write the fields selected by `crm` (bit 7 = CR0) from architectural `v`.
pub fn mtcrf(c: &mut CpuContext, crm: u32, v: u32) {
    for f in 0..8 {
        if crm & (0x80 >> f) != 0 {
            set_crf(c, f, (v >> (28 - 4 * f)) & 0xF);
        }
    }
}

/// mcrxr: CR field `f` = XER[0..3]; clear those XER bits.
pub fn mcrxr(c: &mut CpuContext, f: u32) {
    let v = c.xer >> 28;
    set_crf(c, f, v);
    c.xer &= 0x0FFF_FFFF;
}

// --- Carry arithmetic ---

#[inline]
pub fn ca(c: &CpuContext) -> u32 {
    (c.xer >> 29) & 1
}

#[inline]
pub fn set_ca(c: &mut CpuContext, v: bool) {
    if v {
        c.xer |= XER_CA;
    } else {
        c.xer &= !XER_CA;
    }
}

/// a + b + cin, setting XER[CA] from the 33-bit result.
#[inline]
pub fn addc(c: &mut CpuContext, a: u32, b: u32, cin: u32) -> u32 {
    let r = a as u64 + b as u64 + cin as u64;
    set_ca(c, r > 0xFFFF_FFFF);
    r as u32
}

pub fn sraw(c: &mut CpuContext, s: u32, n: u32) -> u32 {
    let si = s as i32;
    if n & 0x20 != 0 {
        set_ca(c, si < 0);
        return (si >> 31) as u32;
    }
    let n = n & 0x1F;
    set_ca(c, si < 0 && n != 0 && (s & ((1u32 << n) - 1)) != 0);
    (si >> n) as u32
}

#[inline]
pub fn slw(s: u32, n: u32) -> u32 {
    if n & 0x20 != 0 {
        0
    } else {
        s << (n & 0x1F)
    }
}

#[inline]
pub fn srw(s: u32, n: u32) -> u32 {
    if n & 0x20 != 0 {
        0
    } else {
        s >> (n & 0x1F)
    }
}

#[inline]
pub fn divw(a: u32, b: u32) -> u32 {
    let (a, b) = (a as i32, b as i32);
    if b == 0 || (a == i32::MIN && b == -1) {
        if a < 0 {
            u32::MAX
        } else {
            0
        }
    } else {
        (a / b) as u32
    }
}

#[inline]
pub fn divwu(a: u32, b: u32) -> u32 {
    a.checked_div(b).unwrap_or(0)
}

#[inline]
pub fn mulhw(a: u32, b: u32) -> u32 {
    ((a as i32 as i64 * b as i32 as i64) >> 32) as u32
}

#[inline]
pub fn mulhwu(a: u32, b: u32) -> u32 {
    ((a as u64 * b as u64) >> 32) as u32
}

// --- Floating point ---

/// Round to single precision (what every opcode-59 / paired-single result does).
#[inline]
pub fn rs(v: f64) -> f64 {
    v as f32 as f64
}

#[inline]
pub fn fsel(a: f64, b: f64, c: f64) -> f64 {
    if a >= 0.0 {
        c
    } else {
        b
    }
}

/// fctiw/fctiwz: saturating convert, result in the low word of the FPR bits.
pub fn fctiw(v: f64, truncate: bool) -> f64 {
    let r = if truncate {
        v.trunc()
    } else {
        // Round-half-to-even (FPSCR[RN] = 0, the SDK default).
        let t = v.round();
        if (v - v.trunc()).abs() == 0.5 {
            2.0 * (v / 2.0).round()
        } else {
            t
        }
    };
    let i = if v.is_nan() {
        i32::MIN
    } else if r >= 2_147_483_647.0 {
        i32::MAX
    } else if r <= -2_147_483_648.0 {
        i32::MIN
    } else {
        r as i32
    };
    f64::from_bits(0xFFF8_0000_0000_0000 | i as u32 as u64)
}

/// stfiwx: store the low word of the FPR's raw bits.
#[inline]
pub fn stfiw(m: &mut MemoryManager, a: u32, v: f64) {
    w32(m, a, v.to_bits() as u32);
}

/// mtfsf: copy the FPSCR fields selected by `fm` from the low word of `v`.
pub fn mtfsf(c: &mut CpuContext, fm: u32, v: f64) {
    let bits = v.to_bits() as u32;
    let mut mask = 0u32;
    for f in 0..8 {
        if fm & (0x80 >> f) != 0 {
            mask |= 0xF000_0000 >> (4 * f);
        }
    }
    c.fpscr = (c.fpscr & !mask) | (bits & mask);
}

// --- Paired-single quantized load/store (GQR-driven) ---

fn qscale(s: u32) -> f64 {
    // 6-bit signed exponent.
    let e = ((s as i32) << 26) >> 26;
    2f64.powi(e)
}

fn qload(m: &MemoryManager, a: u32, ty: u32, scale: f64) -> (f64, u32) {
    match ty {
        4 => (r8(m, a) as f64 / scale, 1),
        5 => (r16(m, a) as f64 / scale, 2),
        6 => (r8(m, a) as u8 as i8 as f64 / scale, 1),
        7 => (r16(m, a) as u16 as i16 as f64 / scale, 2),
        _ => (lfs(m, a), 4),
    }
}

fn qstore(m: &mut MemoryManager, a: u32, ty: u32, scale: f64, v: f64) -> u32 {
    let q = v * scale;
    match ty {
        4 => {
            w8(m, a, q.clamp(0.0, 255.0) as u32);
            1
        }
        5 => {
            w16(m, a, q.clamp(0.0, 65535.0) as u32);
            2
        }
        6 => {
            w8(m, a, q.clamp(-128.0, 127.0) as i32 as u32);
            1
        }
        7 => {
            w16(m, a, q.clamp(-32768.0, 32767.0) as i32 as u32);
            2
        }
        _ => {
            stfs(m, a, v);
            4
        }
    }
}

/// psq_l: load one (w=1, ps1=1.0) or two quantized values into FPR `d`.
pub fn psq_l(c: &mut CpuContext, m: &MemoryManager, d: usize, a: u32, w: u32, i: u32) {
    let gqr = c.spr[912 + i as usize];
    let ty = (gqr >> 16) & 7;
    let scale = qscale((gqr >> 24) & 0x3F);
    let (v0, sz) = qload(m, a, ty, scale);
    let v1 = if w != 0 {
        1.0
    } else {
        qload(m, a.wrapping_add(sz), ty, scale).0
    };
    c.fpr[d] = v0;
    c.ps1[d] = v1;
}

/// psq_st: store one (w=1) or both slots of FPR `s`, quantized per GQR `i`.
pub fn psq_st(c: &CpuContext, m: &mut MemoryManager, s: usize, a: u32, w: u32, i: u32) {
    let gqr = c.spr[912 + i as usize];
    let ty = gqr & 7;
    let scale = qscale((gqr >> 8) & 0x3F);
    let sz = qstore(m, a, ty, scale, c.fpr[s]);
    if w == 0 {
        qstore(m, a.wrapping_add(sz), ty, scale, c.ps1[s]);
    }
}

// --- Timebase ---

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};

/// Virtual timebase (netplay): when on, time is a counter that only the host
/// advances (to each video field) plus a fixed step per read, so every machine
/// sees exactly the same clock.
static VIRTUAL_TB: AtomicBool = AtomicBool::new(false);
static VTB: AtomicU64 = AtomicU64::new(0);
/// Ticks added per read of the virtual timebase (~1 µs), so code that spins on
/// the clock still makes progress.
const VTB_STEP: u64 = 41;

pub fn set_virtual_timebase(on: bool) {
    VIRTUAL_TB.store(on, AtomicOrdering::Relaxed);
}

pub fn virtual_timebase() -> bool {
    VIRTUAL_TB.load(AtomicOrdering::Relaxed)
}

/// Current virtual time without advancing it.
pub fn peek_timebase() -> u64 {
    VTB.load(AtomicOrdering::Relaxed)
}

/// Move the virtual clock forward to `t` (never backwards).
pub fn advance_timebase_to(t: u64) {
    VTB.fetch_max(t, AtomicOrdering::Relaxed);
}

/// mftb: timebase ticks (bus clock / 4 = 40.5 MHz) since the runtime started.
pub fn timebase() -> u64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    if VIRTUAL_TB.load(AtomicOrdering::Relaxed) {
        return VTB.fetch_add(VTB_STEP, AtomicOrdering::Relaxed);
    }
    static START: OnceLock<Instant> = OnceLock::new();
    let t = START.get_or_init(Instant::now).elapsed();
    (t.as_nanos() as u64).wrapping_mul(81) / 2000
}
