//! TEV (texture environment) + pixel engine: BP state -> WGSL shader, uniforms and
//! fixed-function pixel-op description.
//!
//! Register layouts follow the GX SDK (GXTev.c / GXPixel.c) and Dolphin's BPMemory.
//! Arithmetic is done in float (approximating the 8/11-bit integer TEV datapath).
//! Indirect texturing is ignored; range-adjusted fog is ignored.

use crate::GxState;
use std::collections::hash_map::DefaultHasher;
use std::fmt::Write as _;
use std::hash::{Hash, Hasher};

// BP register addresses.
const BP_GENMODE: usize = 0x00;
const BP_TREF: usize = 0x28;
const BP_ZMODE: usize = 0x40;
const BP_BLENDMODE: usize = 0x41;
const BP_PE_CONTROL: usize = 0x43;
const BP_TEV_COLOR_ENV: usize = 0xC0;
const BP_TEV_REGS: usize = 0xE0;
const BP_FOG0: usize = 0xEE;
const BP_FOG1: usize = 0xEF;
const BP_FOG2: usize = 0xF0;
const BP_FOG3: usize = 0xF1;
const BP_FOG_COLOR: usize = 0xF2;
const BP_ALPHA_COMPARE: usize = 0xF3;
const BP_KSEL: usize = 0xF6;

/// Signed 11-bit TEV register range, normalised by 255.
const S11_MIN: f32 = -1024.0 / 255.0;
const S11_MAX: f32 = 1023.0 / 255.0;

#[inline]
fn bits(v: u32, shift: u32, n: u32) -> u32 {
    (v >> shift) & ((1 << n) - 1)
}

// ---------------------------------------------------------------------------
// Decoded shader-relevant configuration
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct StageCfg {
    /// Raw TEV_COLOR_ENV / TEV_ALPHA_ENV words (all bits affect codegen).
    color_env: u32,
    alpha_env: u32,
    /// (texmap, texcoord) when the stage samples a texture.
    tex: Option<(u8, u8)>,
    /// Rasterised channel: 0 = COLOR0A0, 1 = COLOR1A1, other = zero.
    ras: u8,
    kcsel: u8,
    kasel: u8,
    /// Swap tables (component index per output r,g,b,a) for raster / texture.
    rswap: [u8; 4],
    tswap: [u8; 4],
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ShaderConfig {
    num_texgens: u8,
    num_chans: u8,
    stages: Vec<StageCfg>,
    /// comp0, comp1, logic op.
    alpha_test: (u8, u8, u8),
    /// Fog function (fsel) and orthographic flag.
    fog: u8,
    fog_ortho: bool,
}

fn swap_table(state: &GxState, table: u32) -> [u8; 4] {
    let lo = state.bp[BP_KSEL + 2 * table as usize];
    let hi = state.bp[BP_KSEL + 2 * table as usize + 1];
    [
        bits(lo, 0, 2) as u8,
        bits(lo, 2, 2) as u8,
        bits(hi, 0, 2) as u8,
        bits(hi, 2, 2) as u8,
    ]
}

fn config(state: &GxState) -> ShaderConfig {
    let gen = state.bp[BP_GENMODE];
    let num_stages = bits(gen, 10, 4) as usize + 1;
    let stages = (0..num_stages)
        .map(|s| {
            let color_env = state.bp[BP_TEV_COLOR_ENV + 2 * s];
            let alpha_env = state.bp[BP_TEV_COLOR_ENV + 2 * s + 1];
            let tref = state.bp[BP_TREF + s / 2] >> ((s as u32 & 1) * 12);
            let ksel = state.bp[BP_KSEL + s / 2] >> ((s as u32 & 1) * 10);
            ShaderConfig::stage(state, color_env, alpha_env, tref, ksel)
        })
        .collect();
    let ac = state.bp[BP_ALPHA_COMPARE];
    let fog3 = state.bp[BP_FOG3];
    ShaderConfig {
        num_texgens: bits(gen, 0, 4) as u8,
        num_chans: bits(gen, 4, 3) as u8,
        stages,
        alpha_test: (
            bits(ac, 16, 3) as u8,
            bits(ac, 19, 3) as u8,
            bits(ac, 22, 2) as u8,
        ),
        fog: bits(fog3, 21, 3) as u8,
        fog_ortho: bits(fog3, 20, 1) != 0,
    }
}

impl ShaderConfig {
    fn stage(state: &GxState, color_env: u32, alpha_env: u32, tref: u32, ksel: u32) -> StageCfg {
        let tex = (bits(tref, 6, 1) != 0).then(|| (bits(tref, 0, 3) as u8, bits(tref, 3, 3) as u8));
        StageCfg {
            color_env,
            alpha_env,
            tex,
            ras: bits(tref, 7, 3) as u8,
            kcsel: bits(ksel, 4, 5) as u8,
            kasel: bits(ksel, 9, 5) as u8,
            rswap: swap_table(state, bits(alpha_env, 0, 2)),
            tswap: swap_table(state, bits(alpha_env, 2, 2)),
        }
    }
}

/// Hash of only the BP state that changes the generated shader.
pub fn shader_key(state: &GxState) -> u64 {
    let mut h = DefaultHasher::new();
    config(state).hash(&mut h);
    h.finish()
}

// ---------------------------------------------------------------------------
// WGSL generation
// ---------------------------------------------------------------------------

const PREAMBLE: &str = r#"struct TevUniforms {
    konst: array<vec4<f32>, 4>,
    regs: array<vec4<f32>, 4>,
    alpha_ref: vec4<f32>,
    fog: array<vec4<f32>, 2>,
};
@group(0) @binding(0) var<uniform> u: TevUniforms;

struct VsIn {
    @location(0) clip: vec4<f32>,
    @location(1) color0: vec4<f32>,
    @location(2) color1: vec4<f32>,
    @location(3) tex0: vec3<f32>,
    @location(4) tex1: vec3<f32>,
    @location(5) tex2: vec3<f32>,
    @location(6) tex3: vec3<f32>,
    @location(7) tex4: vec3<f32>,
    @location(8) tex5: vec3<f32>,
    @location(9) tex6: vec3<f32>,
    @location(10) tex7: vec3<f32>,
};

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) @interpolate(perspective, centroid) color0: vec4<f32>,
    @location(1) @interpolate(perspective, centroid) color1: vec4<f32>,
    @location(2) @interpolate(perspective, centroid) tex0: vec3<f32>,
    @location(3) @interpolate(perspective, centroid) tex1: vec3<f32>,
    @location(4) @interpolate(perspective, centroid) tex2: vec3<f32>,
    @location(5) @interpolate(perspective, centroid) tex3: vec3<f32>,
    @location(6) @interpolate(perspective, centroid) tex4: vec3<f32>,
    @location(7) @interpolate(perspective, centroid) tex5: vec3<f32>,
    @location(8) @interpolate(perspective, centroid) tex6: vec3<f32>,
    @location(9) @interpolate(perspective, centroid) tex7: vec3<f32>,
};

@vertex
fn vs_main(v: VsIn) -> VsOut {
    var o: VsOut;
    o.pos = v.clip;
    o.color0 = v.color0;
    o.color1 = v.color1;
    o.tex0 = v.tex0;
    o.tex1 = v.tex1;
    o.tex2 = v.tex2;
    o.tex3 = v.tex3;
    o.tex4 = v.tex4;
    o.tex5 = v.tex5;
    o.tex6 = v.tex6;
    o.tex7 = v.tex7;
    return o;
}

fn stq(t: vec3<f32>) -> vec2<f32> {
    let q = select(t.z, 1.0, t.z == 0.0);
    return t.xy / q;
}

fn pack16(v: vec4<f32>) -> f32 {
    return v.g * 256.0 + v.r;
}

fn pack24(v: vec4<f32>) -> f32 {
    return v.b * 65536.0 + v.g * 256.0 + v.r;
}
"#;

const COMPONENTS: [char; 4] = ['r', 'g', 'b', 'a'];
const REG_NAMES: [&str; 4] = ["prev", "c0", "c1", "c2"];

fn swizzle(swap: [u8; 4]) -> String {
    swap.iter().map(|&c| COMPONENTS[c as usize & 3]).collect()
}

fn f(v: f32) -> String {
    format!("{v:?}")
}

fn color_input(sel: u32) -> String {
    match sel {
        0 => "prev.rgb".into(),
        1 => "vec3<f32>(prev.a)".into(),
        2 => "c0.rgb".into(),
        3 => "vec3<f32>(c0.a)".into(),
        4 => "c1.rgb".into(),
        5 => "vec3<f32>(c1.a)".into(),
        6 => "c2.rgb".into(),
        7 => "vec3<f32>(c2.a)".into(),
        8 => "tex.rgb".into(),
        9 => "vec3<f32>(tex.a)".into(),
        10 => "ras.rgb".into(),
        11 => "vec3<f32>(ras.a)".into(),
        12 => "vec3<f32>(1.0)".into(),
        13 => "vec3<f32>(0.5)".into(),
        14 => "konst.rgb".into(),
        _ => "vec3<f32>(0.0)".into(),
    }
}

fn alpha_input(sel: u32) -> &'static str {
    [
        "prev.a", "c0.a", "c1.a", "c2.a", "tex.a", "ras.a", "konst.a", "0.0",
    ][sel as usize & 7]
}

/// Konst selector: 0-7 fixed fractions, 12-15 K0-K3 rgb, 16-31 single components.
fn konst_color(sel: u8) -> String {
    match sel {
        0..=7 => format!("vec3<f32>({})", f((8 - sel) as f32 / 8.0)),
        12..=15 => format!("u.konst[{}].rgb", sel - 12),
        16..=31 => format!(
            "vec3<f32>(u.konst[{}].{})",
            sel & 3,
            COMPONENTS[(sel as usize - 16) / 4]
        ),
        _ => "vec3<f32>(0.0)".into(),
    }
}

fn konst_alpha(sel: u8) -> String {
    match sel {
        0..=7 => f((8 - sel) as f32 / 8.0),
        16..=31 => format!(
            "u.konst[{}].{}",
            sel & 3,
            COMPONENTS[(sel as usize - 16) / 4]
        ),
        _ => "0.0".into(),
    }
}

/// Common env fields: (bias, sub, clamp, scale, dest).
fn env_ops(env: u32) -> (u32, bool, bool, u32, usize) {
    (
        bits(env, 16, 2),
        bits(env, 18, 1) != 0,
        bits(env, 19, 1) != 0,
        bits(env, 20, 2),
        bits(env, 22, 2) as usize,
    )
}

/// Arithmetic or compare expression for one channel group (`sw` = "rgb" or "a").
fn combiner_expr(env: u32, sw: &str, zero: &str) -> String {
    let (bias, sub, clamp, scale, _) = env_ops(env);
    let ty = if sw == "a" { "f32" } else { "vec3<f32>" };
    let (lo, hi) = if clamp {
        (0.0, 1.0)
    } else {
        (S11_MIN, S11_MAX)
    };
    let body = if bias == 3 {
        // Compare mode: d + (cmp(a, b) ? c : 0).
        let mode = (scale << 1) | sub as u32;
        let gt = mode & 1 == 0;
        let op = if gt { ">" } else { "==" };
        let cond = match mode >> 1 {
            0 => format!("qa.r {op} qb.r"),
            1 => format!("pack16(qa) {op} pack16(qb)"),
            2 => format!("pack24(qa) {op} pack24(qb)"),
            _ => format!("qa.{sw} {op} qb.{sw}"), // RGB8 per component / A8
        };
        format!("id.{sw} + select({zero}, ic.{sw}, {cond})")
    } else {
        let op = if sub { "-" } else { "+" };
        let bias_v = [0.0, 0.5, -0.5, 0.0][bias as usize];
        let scale_v = [1.0, 2.0, 4.0, 0.5][scale as usize];
        format!(
            "(id.{sw} {op} mix(ia.{sw}, ib.{sw}, ic.{sw}) + {}) * {}",
            f(bias_v),
            f(scale_v)
        )
    };
    format!("clamp({body}, {ty}({}), {ty}({}))", f(lo), f(hi))
}

fn alpha_cmp(func: u8, r: &str) -> String {
    match func {
        0 => "false".into(),
        1 => format!("pa < {r}"),
        2 => format!("pa == {r}"),
        3 => format!("pa <= {r}"),
        4 => format!("pa > {r}"),
        5 => format!("pa != {r}"),
        6 => format!("pa >= {r}"),
        _ => "true".into(),
    }
}

/// Complete WGSL module with `vs_main` and `fs_main`.
pub fn generate_wgsl(state: &GxState) -> String {
    let cfg = config(state);
    let mut s = String::with_capacity(8192);
    s.push_str(PREAMBLE);
    for i in 0..8 {
        let _ = writeln!(s, "@group(1) @binding({i}) var t{i}: texture_2d<f32>;");
    }
    for i in 0..8 {
        let _ = writeln!(s, "@group(1) @binding({}) var s{i}: sampler;", i + 8);
    }
    let _ = writeln!(
        s,
        "\n// stages={} texgens={} chans={}",
        cfg.stages.len(),
        cfg.num_texgens,
        cfg.num_chans
    );
    s.push_str("@fragment\nfn fs_main(in: VsOut) -> @location(0) vec4<f32> {\n");
    s.push_str("    var prev = u.regs[0];\n    var c0 = u.regs[1];\n");
    s.push_str("    var c1 = u.regs[2];\n    var c2 = u.regs[3];\n");

    for (n, st) in cfg.stages.iter().enumerate() {
        let (ce, ae) = (st.color_env, st.alpha_env);
        let _ = writeln!(s, "    // stage {n}: color {ce:06x} alpha {ae:06x}\n    {{");
        match st.tex {
            Some((map, coord)) => {
                let _ = writeln!(
                    s,
                    "        let tex = textureSample(t{map}, s{map}, stq(in.tex{coord})).{};",
                    swizzle(st.tswap)
                );
            }
            None => s.push_str("        let tex = vec4<f32>(1.0);\n"),
        }
        match st.ras {
            0 | 1 => {
                let _ = writeln!(
                    s,
                    "        let ras = in.color{}.{};",
                    st.ras,
                    swizzle(st.rswap)
                );
            }
            _ => s.push_str("        let ras = vec4<f32>(0.0);\n"),
        }
        let _ = writeln!(
            s,
            "        let konst = vec4<f32>({}, {});",
            konst_color(st.kcsel),
            konst_alpha(st.kasel)
        );
        // a,b,c are 8-bit unsigned on hardware; d keeps the full signed range.
        for (name, cs, as_) in [("ia", 12, 13), ("ib", 8, 10), ("ic", 4, 7)] {
            let _ = writeln!(
                s,
                "        let {name} = clamp(vec4<f32>({}, {}), vec4<f32>(0.0), vec4<f32>(1.0));",
                color_input(bits(ce, cs, 4)),
                alpha_input(bits(ae, as_, 3))
            );
        }
        let _ = writeln!(
            s,
            "        let id = vec4<f32>({}, {});",
            color_input(bits(ce, 0, 4)),
            alpha_input(bits(ae, 4, 3))
        );
        if bits(ce, 16, 2) == 3 || bits(ae, 16, 2) == 3 {
            s.push_str(
                "        let qa = round(ia * 255.0);\n        let qb = round(ib * 255.0);\n",
            );
        }
        let _ = writeln!(
            s,
            "        let rc = {};",
            combiner_expr(ce, "rgb", "vec3<f32>(0.0)")
        );
        let _ = writeln!(s, "        let ra = {};", combiner_expr(ae, "a", "0.0"));
        let cd = REG_NAMES[env_ops(ce).4];
        let ad = REG_NAMES[env_ops(ae).4];
        let _ = writeln!(s, "        {cd} = vec4<f32>(rc, {cd}.a);");
        let _ = writeln!(s, "        {ad} = vec4<f32>({ad}.rgb, ra);\n    }}");
    }

    // Output is the last stage's destination registers.
    let last = cfg.stages.last().expect("at least one stage");
    let _ = writeln!(
        s,
        "    var out = clamp(vec4<f32>({}.rgb, {}.a), vec4<f32>(0.0), vec4<f32>(1.0));",
        REG_NAMES[env_ops(last.color_env).4],
        REG_NAMES[env_ops(last.alpha_env).4]
    );

    // Alpha test.
    let (c0, c1, logic) = cfg.alpha_test;
    let t0 = alpha_cmp(c0, "r0");
    let t1 = alpha_cmp(c1, "r1");
    let pass = match logic {
        0 => format!("({t0}) && ({t1})"),
        1 => format!("({t0}) || ({t1})"),
        2 => format!("({t0}) != ({t1})"),
        _ => format!("({t0}) == ({t1})"),
    };
    let always = match logic {
        0 => c0 == 7 && c1 == 7,
        1 => c0 == 7 || c1 == 7,
        2 => (c0 == 7 && c1 == 0) || (c0 == 0 && c1 == 7),
        _ => (c0 == 7 && c1 == 7) || (c0 == 0 && c1 == 0),
    };
    if !always {
        s.push_str("    let pa = round(out.a * 255.0);\n");
        s.push_str("    let r0 = round(u.alpha_ref.x * 255.0);\n");
        s.push_str("    let r1 = round(u.alpha_ref.y * 255.0);\n");
        let _ = writeln!(s, "    if !({pass}) {{\n        discard;\n    }}");
    }

    // Fog.
    if cfg.fog != 0 {
        s.push_str("    let fp = u.fog[0];\n");
        if cfg.fog_ortho {
            s.push_str("    let ze = fp.x * in.pos.z;\n");
        } else {
            s.push_str("    let zc = floor(in.pos.z * 16777215.0);\n");
            s.push_str("    let ze = fp.x * 16777216.0 / (fp.y - floor(zc / fp.z));\n");
        }
        s.push_str("    var fog = clamp(ze - fp.w, 0.0, 1.0);\n");
        match cfg.fog {
            4 => s.push_str("    fog = 1.0 - exp2(-8.0 * fog);\n"),
            5 => s.push_str("    fog = 1.0 - exp2(-8.0 * fog * fog);\n"),
            6 => s.push_str("    fog = exp2(-8.0 * (1.0 - fog));\n"),
            7 => s.push_str("    fog = exp2(-8.0 * (1.0 - fog) * (1.0 - fog));\n"),
            _ => {} // 2 = linear (others reserved: treat as linear)
        }
        s.push_str("    out = vec4<f32>(mix(out.rgb, u.fog[1].rgb, fog), out.a);\n");
    }
    s.push_str("    return out;\n}\n");
    s
}

// ---------------------------------------------------------------------------
// Uniforms
// ---------------------------------------------------------------------------

/// Uniform block contents for the shader (std140-compatible, f32 words).
/// `fog` = [A, B magnitude, 2^B shift, C, fog r, g, b, ortho flag].
#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(C)]
pub struct TevUniforms {
    pub konst: [[f32; 4]; 4],
    /// PREV, C0, C1, C2.
    pub regs: [[f32; 4]; 4],
    pub alpha_ref: [f32; 4],
    pub fog: [f32; 8],
}

fn s11(v: u32) -> f32 {
    (((v << 21) as i32) >> 21) as f32 / 255.0
}

/// 20-bit GX float (11-bit mantissa, 8-bit exponent, sign) -> f32.
fn fog_float(v: u32) -> f32 {
    f32::from_bits((bits(v, 19, 1) << 31) | (bits(v, 11, 8) << 23) | (bits(v, 0, 11) << 12))
}

impl TevUniforms {
    /// Size in bytes of the uniform block.
    pub const SIZE: usize = 44 * 4;

    pub fn from_state(state: &GxState) -> Self {
        let mut konst = [[0.0; 4]; 4];
        let mut regs = [[0.0; 4]; 4];
        for i in 0..4 {
            // TEV colour registers live in bp[0xE0..]; konst colours (bit 23 writes to
            // the same addresses) are kept separately in `state.konst`.
            let ra = state.bp[BP_TEV_REGS + 2 * i];
            let bg = state.bp[BP_TEV_REGS + 2 * i + 1];
            for (word, ci, cj) in [(ra, 0, 3), (bg, 2, 1)] {
                regs[i][ci] = s11(bits(word, 0, 11));
                regs[i][cj] = s11(bits(word, 12, 11));
            }
            let (ka, kg) = (state.konst[2 * i], state.konst[2 * i + 1]);
            for (word, ci, cj) in [(ka, 0, 3), (kg, 2, 1)] {
                konst[i][ci] = (bits(word, 0, 11) & 0xFF) as f32 / 255.0;
                konst[i][cj] = (bits(word, 12, 11) & 0xFF) as f32 / 255.0;
            }
        }
        let ac = state.bp[BP_ALPHA_COMPARE];
        let alpha_ref = [
            bits(ac, 0, 8) as f32 / 255.0,
            bits(ac, 8, 8) as f32 / 255.0,
            0.0,
            0.0,
        ];
        let fc = state.bp[BP_FOG_COLOR];
        let fog3 = state.bp[BP_FOG3];
        let fog = [
            fog_float(state.bp[BP_FOG0]),
            bits(state.bp[BP_FOG1], 0, 24) as f32,
            (1u32 << bits(state.bp[BP_FOG2], 0, 5)) as f32,
            fog_float(fog3),
            bits(fc, 16, 8) as f32 / 255.0,
            bits(fc, 8, 8) as f32 / 255.0,
            bits(fc, 0, 8) as f32 / 255.0,
            bits(fog3, 20, 1) as f32,
        ];
        Self {
            konst,
            regs,
            alpha_ref,
            fog,
        }
    }

    /// Native-endian bytes ready for `queue.write_buffer` (owned, no unsafe).
    pub fn as_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::SIZE);
        let words = self.konst.iter().chain(self.regs.iter()).flatten();
        for w in words.chain(self.alpha_ref.iter()).chain(self.fog.iter()) {
            out.extend_from_slice(&w.to_ne_bytes());
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Pixel ops
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BlendFactor {
    Zero,
    One,
    SrcColor,
    InvSrcColor,
    DstColor,
    InvDstColor,
    SrcAlpha,
    InvSrcAlpha,
    DstAlpha,
    InvDstAlpha,
}

/// `subtract`: result = dst - src (factors are One/One). Otherwise src*sf + dst*df.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BlendMode {
    pub enabled: bool,
    pub subtract: bool,
    pub src: BlendFactor,
    pub dst: BlendFactor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Compare {
    Never,
    Less,
    Equal,
    LessEqual,
    Greater,
    NotEqual,
    GreaterEqual,
    Always,
}

impl Compare {
    fn from_bits(v: u32) -> Self {
        use Compare::*;
        [
            Never,
            Less,
            Equal,
            LessEqual,
            Greater,
            NotEqual,
            GreaterEqual,
            Always,
        ][v as usize & 7]
    }
}

/// Hardware cull mode (genmode bits 14-15). GX treats clockwise-on-screen as front
/// facing, so the renderer should use `FrontFace::Cw` (y-up clip space).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Cull {
    None,
    /// Cull back faces (hardware 1 = GX_CULL_BACK after the SDK's swap).
    Back,
    Front,
    All,
}

/// Fixed-function pixel ops decoded from BP.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PixelOps {
    pub blend: BlendMode,
    pub depth_test: Option<Compare>,
    pub depth_write: bool,
    pub color_write: bool,
    /// Only true for an EFB format with alpha (RGBA6_Z24).
    pub alpha_write: bool,
    pub cull: Cull,
    /// Raw GX logic op (0-15) when logic-op mode is active instead of blending.
    pub logic_op: Option<u8>,
}

pub fn pixel_ops(state: &GxState) -> PixelOps {
    use BlendFactor::*;
    let bm = state.bp[BP_BLENDMODE];
    let zm = state.bp[BP_ZMODE];
    let subtract = bits(bm, 11, 1) != 0;
    let enabled = bits(bm, 0, 1) != 0 || subtract;
    let src_tab = [
        Zero,
        One,
        DstColor,
        InvDstColor,
        SrcAlpha,
        InvSrcAlpha,
        DstAlpha,
        InvDstAlpha,
    ];
    let dst_tab = [
        Zero,
        One,
        SrcColor,
        InvSrcColor,
        SrcAlpha,
        InvSrcAlpha,
        DstAlpha,
        InvDstAlpha,
    ];
    let (src, dst) = if subtract {
        (One, One)
    } else if enabled {
        (
            src_tab[bits(bm, 8, 3) as usize],
            dst_tab[bits(bm, 5, 3) as usize],
        )
    } else {
        (One, Zero)
    };
    let logic_op = (!enabled && bits(bm, 1, 1) != 0).then(|| bits(bm, 12, 4) as u8);
    let z_enable = bits(zm, 0, 1) != 0;
    let has_alpha = bits(state.bp[BP_PE_CONTROL], 0, 3) == 1;
    PixelOps {
        blend: BlendMode {
            enabled,
            subtract,
            src,
            dst,
        },
        depth_test: z_enable.then(|| Compare::from_bits(bits(zm, 1, 3))),
        depth_write: z_enable && bits(zm, 4, 1) != 0,
        color_write: bits(bm, 3, 1) != 0,
        alpha_write: bits(bm, 4, 1) != 0 && has_alpha,
        cull: [Cull::None, Cull::Back, Cull::Front, Cull::All]
            [bits(state.bp[BP_GENMODE], 14, 2) as usize],
        logic_op,
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
mod tests {
    use super::*;

    // Color/alpha arg ids.
    const CPREV: u32 = 0;
    const C0: u32 = 2;
    const TEXC: u32 = 8;
    const RASC: u32 = 10;
    const KONST: u32 = 14;
    const CZERO: u32 = 15;
    const APREV: u32 = 0;
    const TEXA: u32 = 4;
    const RASA: u32 = 5;
    const AKONST: u32 = 6;
    const AZERO: u32 = 7;

    fn cenv(a: u32, b: u32, c: u32, d: u32, bias: u32, sub: u32, scale: u32, dest: u32) -> u32 {
        d | c << 4 | b << 8 | a << 12 | bias << 16 | sub << 18 | 1 << 19 | scale << 20 | dest << 22
    }

    fn aenv(a: u32, b: u32, c: u32, d: u32, bias: u32, sub: u32, scale: u32, dest: u32) -> u32 {
        d << 4
            | c << 7
            | b << 10
            | a << 13
            | bias << 16
            | sub << 18
            | 1 << 19
            | scale << 20
            | dest << 22
    }

    /// GXInit-like base: identity swap tables, alpha test always, 1 stage.
    fn base(stages: u32) -> GxState {
        let mut s = GxState::new();
        s.bp[BP_GENMODE] = 1 | 1 << 4 | (stages - 1) << 10;
        for t in 0..4 {
            s.bp[BP_KSEL + 2 * t] = 1 << 2;
            s.bp[BP_KSEL + 2 * t + 1] = 2 | 3 << 2;
        }
        s.bp[BP_ALPHA_COMPARE] = 7 << 16 | 7 << 19;
        // Stage order: tex map n / coord n, color0 for every stage.
        for p in 0..8 {
            s.bp[BP_TREF + p] = 0x7 << 7 | 0x7 << 19; // no tex, zero raster
        }
        s
    }

    fn set_order(s: &mut GxState, stage: usize, tex: Option<(u32, u32)>, chan: u32) {
        let sh = (stage as u32 & 1) * 12;
        let mut v = chan << 7;
        if let Some((m, c)) = tex {
            v |= m | c << 3 | 1 << 6;
        }
        let r = &mut s.bp[BP_TREF + stage / 2];
        *r = (*r & !(0xFFF << sh)) | v << sh;
    }

    fn set_stage(s: &mut GxState, n: usize, c: u32, a: u32) {
        s.bp[BP_TEV_COLOR_ENV + 2 * n] = c;
        // keep swap selects (bits 0-3) from the caller
        s.bp[BP_TEV_COLOR_ENV + 2 * n + 1] = a;
    }

    fn validate(state: &GxState) -> String {
        let src = generate_wgsl(state);
        let module = naga::front::wgsl::parse_str(&src)
            .unwrap_or_else(|e| panic!("parse error: {}\n{src}", e.emit_to_string(&src)));
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module)
        .unwrap_or_else(|e| panic!("validation error: {e:?}\n{src}"));
        src
    }

    fn passthrough() -> GxState {
        let mut s = base(1);
        set_order(&mut s, 0, None, 0);
        set_stage(
            &mut s,
            0,
            cenv(CZERO, CZERO, CZERO, RASC, 0, 0, 0, 0),
            aenv(AZERO, AZERO, AZERO, RASA, 0, 0, 0, 0),
        );
        s
    }

    #[test]
    fn passthrough_rasc() {
        let src = validate(&passthrough());
        assert!(src.contains("let ras = in.color0.rgba;"));
        assert!(!src.contains("discard"));
    }

    #[test]
    fn modulate_tex_ras() {
        let mut s = base(1);
        set_order(&mut s, 0, Some((2, 1)), 0);
        set_stage(
            &mut s,
            0,
            cenv(CZERO, TEXC, RASC, CZERO, 0, 0, 0, 0),
            aenv(AZERO, TEXA, RASA, AZERO, 0, 0, 0, 0),
        );
        let src = validate(&s);
        assert!(src.contains("textureSample(t2, s2, stq(in.tex1))"));
    }

    #[test]
    fn four_stage_konst_combo() {
        let mut s = base(4);
        for n in 0..4 {
            set_order(&mut s, n, Some((n as u32, n as u32)), (n as u32) & 1);
        }
        set_stage(
            &mut s,
            0,
            cenv(CZERO, TEXC, RASC, CZERO, 0, 0, 0, 1),
            aenv(AZERO, TEXA, RASA, AZERO, 0, 0, 0, 1),
        );
        set_stage(
            &mut s,
            1,
            cenv(C0, TEXC, KONST, CZERO, 1, 0, 1, 0),
            aenv(AKONST, TEXA, AZERO, APREV, 2, 1, 3, 0),
        );
        set_stage(
            &mut s,
            2,
            cenv(CPREV, KONST, TEXC, CPREV, 0, 1, 2, 2),
            aenv(AZERO, AZERO, AZERO, APREV, 0, 0, 0, 0),
        );
        set_stage(
            &mut s,
            3,
            cenv(CZERO, CZERO, CZERO, CPREV, 0, 0, 0, 0),
            aenv(AZERO, AZERO, AZERO, AKONST, 0, 0, 0, 0),
        );
        // ksel: stage1 kcsel K1 rgb (13), stage3 kasel K2_A (30); stage2 kcsel 3/4.
        s.bp[BP_KSEL] |= 13 << 14;
        s.bp[BP_KSEL + 1] |= 2 << 4 | 30 << 19;
        let src = validate(&s);
        assert!(src.contains("u.konst[1].rgb"));
        assert!(src.contains("u.konst[2].a"));
        assert!(src.contains("vec3<f32>(0.75)"));
    }

    #[test]
    fn compare_mode_stage() {
        let mut s = base(2);
        set_order(&mut s, 0, Some((0, 0)), 0);
        // GR16_GT color (bias 3, op 0, scale 1), A8_EQ alpha (scale 3, op 1).
        set_stage(
            &mut s,
            0,
            cenv(TEXC, KONST, RASC, CZERO, 3, 0, 1, 0),
            aenv(TEXA, AKONST, RASA, AZERO, 3, 1, 3, 0),
        );
        // RGB8_GT on stage 1.
        set_stage(
            &mut s,
            1,
            cenv(CPREV, KONST, RASC, CPREV, 3, 0, 3, 0),
            aenv(AZERO, AZERO, AZERO, APREV, 0, 0, 0, 0),
        );
        let src = validate(&s);
        assert!(src.contains("pack16(qa) > pack16(qb)"));
        assert!(src.contains("qa.a == qb.a"));
        assert!(src.contains("qa.rgb > qb.rgb"));
    }

    #[test]
    fn alpha_test_and_fog() {
        let mut s = passthrough();
        s.bp[BP_ALPHA_COMPARE] = 0x80 | 0x10 << 8 | 6 << 16 | 1 << 19 | 1 << 22; // GEQ OR LESS
        s.bp[BP_FOG3] = 5 << 21;
        let src = validate(&s);
        assert!(src.contains("discard"));
        assert!(src.contains("(pa >= r0) || (pa < r1)"));
        assert!(src.contains("exp2(-8.0 * fog * fog)"));
        s.bp[BP_FOG3] = 2 << 21 | 1 << 20;
        validate(&s);
    }

    #[test]
    fn swap_table() {
        let mut s = passthrough();
        // Table 2 = (b, g, r, a); stage uses it for raster and texture.
        s.bp[BP_KSEL + 4] = 2 | 1 << 2;
        s.bp[BP_KSEL + 5] = 3 << 2;
        set_order(&mut s, 0, Some((0, 0)), 1);
        s.bp[BP_TEV_COLOR_ENV] = cenv(CZERO, TEXC, RASC, CZERO, 0, 0, 0, 0);
        s.bp[BP_TEV_COLOR_ENV + 1] |= 2 | 2 << 2;
        let src = validate(&s);
        assert!(src.contains("in.color1.bgra"));
        assert!(src.contains("stq(in.tex0)).bgra"));
    }

    #[test]
    fn shader_key_sensitivity() {
        let mut s = passthrough();
        let k = shader_key(&s);
        // Konst/register colour and alpha refs do not affect the key.
        s.write_bp(0xE2, 1 << 23 | 0xFF);
        s.bp[0xE4] = 0x123;
        s.bp[BP_ALPHA_COMPARE] |= 0x40;
        assert_eq!(shader_key(&s), k);
        // A TEV op change does.
        s.bp[BP_TEV_COLOR_ENV] ^= 1 << 18;
        assert_ne!(shader_key(&s), k);
        s.bp[BP_TEV_COLOR_ENV] ^= 1 << 18;
        assert_eq!(shader_key(&s), k);
        s.bp[BP_GENMODE] += 1 << 10;
        assert_ne!(shader_key(&s), k);
    }

    #[test]
    fn uniforms_from_regs() {
        let mut s = GxState::new();
        // C0 (index 1): r = 255, a = -255 (11-bit), b = 128, g = 1023.
        s.bp[0xE2] = 0xFF | (0x800 - 0xFF) << 12;
        s.bp[0xE3] = 0x80 | 0x3FF << 12;
        // K2 (konst, index 2): r = 0x40, a = 0xFF, b = 0, g = 0x20.
        s.write_bp(0xE4, 1 << 23 | 0x40 | 0xFF << 12);
        s.write_bp(0xE5, 1 << 23 | 0x20 << 12);
        s.bp[BP_ALPHA_COMPARE] = 0x80 | 0xFF << 8;
        s.bp[BP_FOG_COLOR] = 0xFF0000;
        s.bp[BP_FOG2] = 3;
        let u = TevUniforms::from_state(&s);
        assert_eq!(u.regs[1], [1.0, 1023.0 / 255.0, 128.0 / 255.0, -1.0]);
        assert_eq!(u.konst[2], [64.0 / 255.0, 32.0 / 255.0, 0.0, 1.0]);
        assert_eq!(u.regs[2], [0.0; 4]);
        assert_eq!(u.alpha_ref[..2], [128.0 / 255.0, 1.0]);
        assert_eq!(u.fog[2], 8.0);
        assert_eq!(&u.fog[4..7], &[1.0, 0.0, 0.0]);
        let b = u.as_bytes();
        assert_eq!(b.len(), TevUniforms::SIZE);
        assert_eq!(&b[80..84], &1.0f32.to_ne_bytes()); // regs[1].r
                                                       // Fog float decode round trip (sign/exp/mantissa layout from GXSetFog).
        let a = 0.75f32.to_bits();
        s.bp[BP_FOG0] = (a >> 12) & 0x7FF | ((a >> 23) & 0xFF) << 11;
        assert_eq!(TevUniforms::from_state(&s).fog[0], 0.75);
    }

    #[test]
    fn pixel_ops_decode() {
        let mut s = GxState::new();
        // Blend SRCALPHA / INVSRCALPHA, color+alpha update, RGBA6 EFB.
        s.bp[BP_BLENDMODE] = 1 | 1 << 3 | 1 << 4 | 5 << 5 | 4 << 8;
        s.bp[BP_ZMODE] = 1 | 3 << 1 | 1 << 4;
        s.bp[BP_PE_CONTROL] = 1;
        s.bp[BP_GENMODE] = 2 << 14;
        let p = pixel_ops(&s);
        assert!(p.blend.enabled && !p.blend.subtract);
        assert_eq!(
            (p.blend.src, p.blend.dst),
            (BlendFactor::SrcAlpha, BlendFactor::InvSrcAlpha)
        );
        assert_eq!(p.depth_test, Some(Compare::LessEqual));
        assert!(p.depth_write && p.color_write && p.alpha_write);
        assert_eq!(p.cull, Cull::Front);
        assert_eq!(p.logic_op, None);
        // Subtract, z disabled (update bit ignored), RGB8 EFB -> no alpha write.
        s.bp[BP_BLENDMODE] = 1 << 11 | 1 << 3 | 1 << 4;
        s.bp[BP_ZMODE] = 1 << 4;
        s.bp[BP_PE_CONTROL] = 0;
        let p = pixel_ops(&s);
        assert!(p.blend.enabled && p.blend.subtract);
        assert_eq!(p.depth_test, None);
        assert!(!p.depth_write && !p.alpha_write);
        // Logic op (copy = 3).
        s.bp[BP_BLENDMODE] = 1 << 1 | 3 << 12;
        assert_eq!(pixel_ops(&s).logic_op, Some(3));
        assert!(!pixel_ops(&s).blend.enabled);
    }
}
