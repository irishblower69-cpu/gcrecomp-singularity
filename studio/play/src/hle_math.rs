//! Native versions of the game's hottest small math routines (matrix * vector,
//! 4x4 multiply, float->int, clamp, matrix copy). They run tens of thousands of
//! times a frame; natively they are several times faster than the recompiled
//! code. Each one performs the same operations in the same order with the same
//! single-precision rounding as the recompiled original, so results are
//! bit-identical. Paired-single versions fall back to the original when GQR0
//! isn't the plain-float setting they assume.

use gcrecomp_core::runtime::context::CpuContext;
use gcrecomp_core::runtime::memory::MemoryManager;
use gcrecomp_core::runtime::ppc::{fctiw, lfs, rs, stfs};

/// GQR0 holds the plain-float quantization the SDK's paired-single code expects.
fn gqr0_is_float(ctx: &CpuContext) -> bool {
    ctx.spr[912] == 0
}

/// PSMTXMultVec(m, src, dst): dst = m (3x4) * (src, 1).
pub fn psmtx_mult_vec(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    if !gqr0_is_float(ctx) {
        return false;
    }
    let (m, src, dst) = (ctx.gpr[3], ctx.gpr[4], ctx.gpr[5]);
    let s = [lfs(mem, src), lfs(mem, src + 4), lfs(mem, src + 8)];
    for row in 0..3u32 {
        let r = m + row * 16;
        let [m0, m1, m2, m3] = [lfs(mem, r), lfs(mem, r + 4), lfs(mem, r + 8), lfs(mem, r + 12)];
        // ps_mul, ps_madd (ps1 multiplies by the 1.0 loaded with w=1), ps_sum0.
        let (p0, p1) = (rs(m0 * s[0]), rs(m1 * s[1]));
        let (q0, q1) = (rs(m2 * s[2] + p0), rs(m3 * 1.0 + p1));
        stfs(mem, dst + row * 4, rs(q0 + q1));
    }
    true
}

/// PSMTXCopy(src, dst): copy a 3x4 matrix.
pub fn psmtx_copy(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    if !gqr0_is_float(ctx) {
        return false;
    }
    let (src, dst) = (ctx.gpr[3], ctx.gpr[4]);
    for i in 0..12 {
        let v = lfs(mem, src + i * 4);
        stfs(mem, dst + i * 4, v);
    }
    true
}

/// mat44Mult(d, a, b): d[i][j] = sum_k b[i][k] * a[k][j]. `b` is copied first
/// (as the original does), and `d` is written element by element in the same
/// order, so aliasing behaves identically.
pub fn mat44_mult(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let (d, a, b) = (ctx.gpr[3], ctx.gpr[4], ctx.gpr[5]);
    let mut t = [0f64; 16];
    for (k, v) in t.iter_mut().enumerate() {
        *v = lfs(mem, b + k as u32 * 4);
    }
    for i in 0..4usize {
        for j in 0..4u32 {
            let col = |k: u32, mem: &MemoryManager| lfs(mem, a + k * 16 + j * 4);
            let mut acc = rs(col(0, mem) * t[i * 4]);
            acc = rs(col(1, mem) * t[i * 4 + 1] + acc);
            acc = rs(col(2, mem) * t[i * 4 + 2] + acc);
            acc = rs(col(3, mem) * t[i * 4 + 3] + acc);
            stfs(mem, d + i as u32 * 16 + j * 4, acc);
        }
    }
    true
}

/// vec4FTOI(long* d, vec4& v): truncate each component to an int (fctiwz).
pub fn vec4_ftoi(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let (d, v) = (ctx.gpr[3], ctx.gpr[4]);
    for i in 0..4 {
        let x = fctiw(lfs(mem, v + i * 4), true);
        gcrecomp_core::runtime::ppc::w32(mem, d + i * 4, x.to_bits() as u32);
    }
    true
}

/// vec3Clamp(vec4& d, vec4& s, f32 lo, f32 hi): d = s, then clamp x/y/z.
pub fn vec3_clamp(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let (d, s) = (ctx.gpr[3], ctx.gpr[4]);
    let (lo, hi) = (ctx.fpr[1], ctx.fpr[2]);
    for i in 0..4 {
        let w = gcrecomp_core::runtime::ppc::r32(mem, s + i * 4);
        gcrecomp_core::runtime::ppc::w32(mem, d + i * 4, w);
    }
    for i in 0..3 {
        if lfs(mem, d + i * 4) < lo {
            stfs(mem, d + i * 4, lo);
        }
    }
    for i in 0..3 {
        if lfs(mem, d + i * 4) > hi {
            stfs(mem, d + i * 4, hi);
        }
    }
    true
}
