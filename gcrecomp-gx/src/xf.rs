//! XF (transform unit) stage: model-space [`Vertex`] -> clip-space [`ClipVertex`],
//! including hardware lighting and texture coordinate generation, on the CPU.
//!
//! Layouts follow the GX SDK (GXTransform.c / GXLight.c / GXAttr.c) and Dolphin's
//! VertexShaderGen / LightingShaderGen.

use crate::state::{ClipVertex, GxState, Vertex};

// XF register addresses.
const NUM_COLORS: usize = 0x1009;
const AMBIENT0: usize = 0x100A;
const MATERIAL0: usize = 0x100C;
const COLOR0_CTRL: usize = 0x100E;
const ALPHA0_CTRL: usize = 0x1010;
const DUALTEX: usize = 0x1012;
const VIEWPORT: usize = 0x101A;
const PROJECTION: usize = 0x1020;
const PROJ_TYPE: usize = 0x1026;
const NUM_TEXGEN: usize = 0x103F;
const TEXGEN0: usize = 0x1040;
const POSTMTX0: usize = 0x1050;
const LIGHT0: usize = 0x600;

/// Viewport origins carry this offset (GXSetViewport adds 342).
const VP_OFFSET: f32 = 342.0;
const Z_MAX: f32 = 16_777_215.0;

// Matrix memory copies are padded so a 3x4 read at any 6-bit row index stays in bounds.
const MTX_WORDS: usize = 0x100 + 12;
const NRM_WORDS: usize = 0x60 + 12;

type V3 = [f32; 3];

#[inline]
fn dot(a: V3, b: V3) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline]
fn sub(a: V3, b: V3) -> V3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

/// Normalize, robust to huge vectors (directional lights sit at ~1e6..1e18).
#[inline]
fn normalize(v: V3) -> V3 {
    let m = v[0].abs().max(v[1].abs()).max(v[2].abs());
    if m == 0.0 || !m.is_finite() {
        return [0.0; 3];
    }
    let s = [v[0] / m, v[1] / m, v[2] / m];
    let inv = 1.0 / dot(s, s).sqrt();
    [s[0] * inv, s[1] * inv, s[2] * inv]
}

/// Row-major 3x4 matrix at `m[base..base+12]` times (v, w).
#[inline]
fn mul34(m: &[f32], base: usize, v: V3, w: f32) -> V3 {
    let r = &m[base..base + 12];
    [
        r[0] * v[0] + r[1] * v[1] + r[2] * v[2] + r[3] * w,
        r[4] * v[0] + r[5] * v[1] + r[6] * v[2] + r[7] * w,
        r[8] * v[0] + r[9] * v[1] + r[10] * v[2] + r[11] * w,
    ]
}

fn rgba8(c: u32) -> [f32; 4] {
    [
        (c >> 24) as u8 as f32 / 255.0,
        (c >> 16) as u8 as f32 / 255.0,
        (c >> 8) as u8 as f32 / 255.0,
        c as u8 as f32 / 255.0,
    ]
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Diffuse {
    None,
    Sign,
    Clamp,
}

/// Bits 9-10 of the channel control: bit 9 = attn enable, bit 10 = select (spot).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Attn {
    None,
    Spec,
    Dir,
    Spot,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Chan {
    mat_vtx: bool,
    amb_vtx: bool,
    enable: bool,
    mask: u8,
    diffuse: Diffuse,
    attn: Attn,
}

impl Chan {
    fn decode(r: u32) -> Self {
        Self {
            mat_vtx: r & 1 != 0,
            enable: r & 2 != 0,
            mask: (((r >> 2) & 0xF) | (((r >> 11) & 0xF) << 4)) as u8,
            amb_vtx: r & (1 << 6) != 0,
            diffuse: match (r >> 7) & 3 {
                1 => Diffuse::Sign,
                2 => Diffuse::Clamp,
                _ => Diffuse::None,
            },
            attn: match (r >> 9) & 3 {
                0 => Attn::None,
                1 => Attn::Spec,
                2 => Attn::Dir,
                _ => Attn::Spot,
            },
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Light {
    color: [f32; 4],
    cosatt: V3,
    distatt: V3,
    pos: V3,
    dir: V3,
}

#[derive(Clone, Copy, Default)]
struct TexGen {
    stq: bool,
    abc1: bool,
    kind: u32,
    row: u32,
    emboss_src: usize,
    post_base: usize,
    post_norm: bool,
}

/// Snapshot of everything `transform` needs, read once per call.
struct Xf {
    mtx: [f32; MTX_WORDS],
    nrm: [f32; NRM_WORDS],
    post: [f32; MTX_WORDS],
    proj: [f32; 6],
    ortho: bool,
    flip_x: bool,
    flip_y: bool,
    reverse_z: bool,
    num_colors: usize,
    amb: [[f32; 4]; 2],
    mat: [[f32; 4]; 2],
    /// [color0, color1, alpha0, alpha1]
    chans: [Chan; 4],
    lights: [Light; 8],
    num_tex: usize,
    dualtex: bool,
    texgens: [TexGen; 8],
}

impl Xf {
    fn new(s: &GxState) -> Self {
        let f = |a: usize| s.xf_f32(a);
        let r = |a: usize| s.xf.get(a).copied().unwrap_or(0);
        let mut mtx = [0.0; MTX_WORDS];
        let mut nrm = [0.0; NRM_WORDS];
        let mut post = [0.0; MTX_WORDS];
        for i in 0..0x100 {
            mtx[i] = f(i);
            post[i] = f(0x500 + i);
        }
        for (i, n) in nrm.iter_mut().enumerate().take(0x60) {
            *n = f(0x400 + i);
        }
        let mut lights = [Light::default(); 8];
        for (n, l) in lights.iter_mut().enumerate() {
            let b = LIGHT0 + n * 0x10;
            let v3 = |o: usize| [f(b + o), f(b + o + 1), f(b + o + 2)];
            *l = Light {
                color: rgba8(r(b + 3)),
                cosatt: v3(4),
                distatt: v3(7),
                pos: v3(10),
                dir: v3(13),
            };
        }
        let mut texgens = [TexGen::default(); 8];
        for (i, t) in texgens.iter_mut().enumerate() {
            let g = r(TEXGEN0 + i);
            let p = r(POSTMTX0 + i);
            *t = TexGen {
                stq: g & 2 != 0,
                abc1: g & 4 != 0,
                kind: (g >> 4) & 7,
                row: (g >> 7) & 0x1F,
                emboss_src: ((g >> 12) & 7) as usize,
                post_base: ((p & 0x3F) * 4) as usize,
                post_norm: p & (1 << 8) != 0,
            };
        }
        Self {
            mtx,
            nrm,
            post,
            proj: std::array::from_fn(|i| f(PROJECTION + i)),
            ortho: r(PROJ_TYPE) & 1 != 0,
            // GX normally uses wd > 0, ht < 0 (screen y down); mirror otherwise.
            flip_x: f(VIEWPORT) < 0.0,
            flip_y: f(VIEWPORT + 1) > 0.0,
            reverse_z: f(VIEWPORT + 2) < 0.0,
            num_colors: (r(NUM_COLORS) & 3).min(2) as usize,
            amb: [rgba8(r(AMBIENT0)), rgba8(r(AMBIENT0 + 1))],
            mat: [rgba8(r(MATERIAL0)), rgba8(r(MATERIAL0 + 1))],
            chans: [
                Chan::decode(r(COLOR0_CTRL)),
                Chan::decode(r(COLOR0_CTRL + 1)),
                Chan::decode(r(ALPHA0_CTRL)),
                Chan::decode(r(ALPHA0_CTRL + 1)),
            ],
            lights,
            num_tex: (r(NUM_TEXGEN) & 0xF).min(8) as usize,
            dualtex: r(DUALTEX) & 1 != 0,
            texgens,
        }
    }

    /// Projection to wgpu clip space.
    #[inline]
    fn project(&self, p: V3) -> [f32; 4] {
        let m = &self.proj;
        let (x, y, z, w) = if self.ortho {
            (
                m[0] * p[0] + m[1],
                m[2] * p[1] + m[3],
                m[4] * p[2] + m[5],
                1.0,
            )
        } else {
            (
                m[0] * p[0] + m[1] * p[2],
                m[2] * p[1] + m[3] * p[2],
                m[4] * p[2] + m[5],
                -p[2],
            )
        };
        // GX clip z runs -w (near) .. 0 (far); hardware depth = farZ + zRange * z/w.
        // wgpu wants 0..w. With the usual zRange > 0, near maps to the smaller depth,
        // so z' = z + w (near -> 0, far -> 1) matches the viewport's min..max depth
        // exactly. A negative zRange (inverted depth) maps near to the larger depth:
        // use z' = -z (near -> 1, far -> 0) since the viewport range is kept sorted.
        let z = if self.reverse_z { -z } else { z + w };
        let x = if self.flip_x { -x } else { x };
        let y = if self.flip_y { -y } else { y };
        [x, y, z, w]
    }

    /// Lit color for one control register; caller picks rgb or alpha from it.
    fn light_chan(&self, c: &Chan, ch: usize, vclr: [f32; 4], pos: V3, n: V3) -> [f32; 4] {
        let mat = if c.mat_vtx { vclr } else { self.mat[ch] };
        if !c.enable {
            return mat;
        }
        let mut lacc = if c.amb_vtx { vclr } else { self.amb[ch] };
        for (i, l) in self.lights.iter().enumerate() {
            if c.mask & (1 << i) == 0 {
                continue;
            }
            let k = light_term(l, c, pos, n);
            if k != 0.0 {
                for (a, c) in lacc.iter_mut().zip(l.color) {
                    *a += k * c;
                }
            }
        }
        std::array::from_fn(|j| mat[j] * lacc[j].clamp(0.0, 1.0))
    }

    fn vertex(&self, v: &Vertex) -> ClipVertex {
        let pb = (v.pnmtx & 63) as usize * 4;
        let pos = mul34(&self.mtx, pb, v.pos, 1.0);
        let mut out = ClipVertex {
            clip: self.project(pos),
            ..Default::default()
        };

        // Normal: 3x3 at 0x400 + (pnmtx & 31) * 3.
        let n = if self.chans.iter().any(|c| c.enable) {
            let nb = (v.pnmtx & 31) as usize * 3;
            let m = &self.nrm[nb..nb + 9];
            normalize([
                m[0] * v.nrm[0] + m[1] * v.nrm[1] + m[2] * v.nrm[2],
                m[3] * v.nrm[0] + m[4] * v.nrm[1] + m[5] * v.nrm[2],
                m[6] * v.nrm[0] + m[7] * v.nrm[1] + m[8] * v.nrm[2],
            ])
        } else {
            [0.0; 3]
        };

        for ch in 0..self.num_colors {
            let (cc, ac) = (&self.chans[ch], &self.chans[ch + 2]);
            let vclr = v.clr[ch];
            let rgb = self.light_chan(cc, ch, vclr, pos, n);
            let a = if ac == cc {
                rgb[3]
            } else {
                self.light_chan(ac, ch, vclr, pos, n)[3]
            };
            out.color[ch] = [rgb[0], rgb[1], rgb[2], a];
        }

        for i in 0..self.num_tex {
            out.tex[i] = self.texgen(i, v, &out);
        }
        out
    }

    fn texgen(&self, i: usize, v: &Vertex, out: &ClipVertex) -> [f32; 3] {
        let g = &self.texgens[i];
        match g.kind {
            0 => {
                // Inputs are model-space; the texture matrix does the transform.
                let mut c = match g.row {
                    0 => v.pos,
                    1 => v.nrm,
                    2 => [v.clr[0][0], v.clr[0][1], v.clr[0][2]],
                    5..=12 => {
                        let t = v.tex[(g.row - 5) as usize];
                        [t[0], t[1], 1.0]
                    }
                    _ => [0.0; 3], // binormal/tangent: not provided by the decoder
                };
                if !g.abc1 {
                    c[2] = 1.0;
                }
                let tb = (v.texmtx[i] & 63) as usize * 4;
                let mut t = mul34(&self.mtx, tb, c, 1.0);
                if !g.stq {
                    t[2] = 1.0;
                }
                if self.dualtex {
                    if g.post_norm {
                        t = normalize(t);
                    }
                    t = mul34(&self.post, g.post_base, t, 1.0);
                }
                t
            }
            1 => {
                // Emboss: source coords + light-direction offset along tangent/binormal.
                // No tangent space is decoded, so the offset is dropped.
                let s = out.tex[g.emboss_src.min(7)];
                [s[0], s[1], 1.0]
            }
            2 => [out.color[0][0], out.color[0][1], 1.0],
            3 => [out.color[1][0], out.color[1][1], 1.0],
            _ => [0.0, 0.0, 1.0],
        }
    }
}

/// Per-light scalar (attenuation * diffuse) multiplying the light color.
fn light_term(l: &Light, c: &Chan, pos: V3, n: V3) -> f32 {
    let (ldir, attn) = match c.attn {
        Attn::None | Attn::Dir => {
            let d = normalize(sub(l.pos, pos));
            (if d == [0.0; 3] { n } else { d }, 1.0)
        }
        Attn::Spec => {
            // `dir` holds the half-angle vector (GXInitSpecularDir).
            let d = normalize(sub(l.pos, pos));
            let a = if dot(n, d) >= 0.0 {
                dot(n, l.dir).max(0.0)
            } else {
                0.0
            };
            let k = if c.diffuse == Diffuse::None {
                l.distatt
            } else {
                normalize(l.distatt)
            };
            let num = (l.cosatt[0] + l.cosatt[1] * a + l.cosatt[2] * a * a).max(0.0);
            (d, finite_div(num, k[0] + k[1] * a + k[2] * a * a))
        }
        Attn::Spot => {
            let v = sub(l.pos, pos);
            let d = normalize(v);
            let dist2 = dot(v, v);
            let dist = dist2.sqrt();
            let a = dot(d, l.dir).max(0.0);
            let num = (l.cosatt[0] + l.cosatt[1] * a + l.cosatt[2] * a * a).max(0.0);
            let den = l.distatt[0] + l.distatt[1] * dist + l.distatt[2] * dist2;
            (d, finite_div(num, den))
        }
    };
    match c.diffuse {
        Diffuse::None => attn,
        Diffuse::Sign => attn * dot(ldir, n),
        Diffuse::Clamp => attn * dot(ldir, n).max(0.0),
    }
}

#[inline]
fn finite_div(a: f32, b: f32) -> f32 {
    let r = a / b;
    if r.is_finite() {
        r
    } else {
        0.0
    }
}

/// Transform, light and texgen a batch of vertices with the XF state in `state`.
pub fn transform(state: &GxState, verts: &[Vertex]) -> Vec<ClipVertex> {
    let xf = Xf::new(state);
    verts.iter().map(|v| xf.vertex(v)).collect()
}

/// Viewport from XF regs 0x101A-0x101F as (x, y, width, height, min_depth, max_depth)
/// in EFB pixels / 0..1 depth, ready for a wgpu viewport (top-left origin).
pub fn viewport(state: &GxState) -> [f32; 6] {
    let f = |a: usize| state.xf_f32(VIEWPORT + a);
    let (wd, ht, zr) = (f(0).abs(), f(1).abs(), f(2));
    let (xo, yo, far) = (f(3) - VP_OFFSET, f(4) - VP_OFFSET, f(5));
    let d0 = ((far - zr) / Z_MAX).clamp(0.0, 1.0);
    let d1 = (far / Z_MAX).clamp(0.0, 1.0);
    // wgpu requires min <= max; inverted ranges are handled by `transform` (z' = -z).
    [xo - wd, yo - ht, wd * 2.0, ht * 2.0, d0.min(d1), d0.max(d1)]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setf(s: &mut GxState, a: usize, v: f32) {
        s.xf[a] = v.to_bits();
    }

    fn set_mtx(s: &mut GxState, base: usize, m: [f32; 12]) {
        for (i, v) in m.iter().enumerate() {
            setf(s, base + i, *v);
        }
    }

    const IDENT: [f32; 12] = [1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0.];

    fn base_state() -> GxState {
        let mut s = GxState::new();
        set_mtx(&mut s, 0, IDENT);
        for (i, v) in [1., 0., 0., 0., 1., 0., 0., 0., 1.].iter().enumerate() {
            setf(&mut s, 0x400 + i, *v);
        }
        // Standard 640x480 viewport (ht negative as GXSetViewport writes it).
        for (i, v) in [320.0, -240.0, Z_MAX, 342.0 + 320.0, 342.0 + 240.0, Z_MAX]
            .iter()
            .enumerate()
        {
            setf(&mut s, VIEWPORT + i, *v);
        }
        s
    }

    fn ortho(s: &mut GxState) {
        for (i, v) in [0.5, 0.25, 0.5, 0.0, -0.01, -1.0].iter().enumerate() {
            setf(s, PROJECTION + i, *v);
        }
        s.xf[PROJ_TYPE] = 1;
    }

    fn close(a: &[f32], b: &[f32]) {
        assert_eq!(a.len(), b.len());
        for (x, y) in a.iter().zip(b) {
            assert!((x - y).abs() < 1e-4, "{a:?} != {b:?}");
        }
    }

    fn vtx(pos: V3) -> Vertex {
        Vertex {
            pos,
            ..Default::default()
        }
    }

    #[test]
    fn ortho_identity() {
        let mut s = base_state();
        ortho(&mut s);
        let o = transform(&s, &[vtx([1.0, 2.0, -50.0])]);
        // x = .5*1+.25, y = .5*2, z = -.01*-50-1 = -0.5 -> +w = 0.5
        close(&o[0].clip, &[0.75, 1.0, 0.5, 1.0]);
    }

    #[test]
    fn perspective_depth_range() {
        let mut s = base_state();
        // near 1, far 101: [2][2] = -n/(f-n), [2][3] = -fn/(f-n)
        for (i, v) in [1.0, 0.0, 1.0, 0.0, -0.01, -1.01].iter().enumerate() {
            setf(&mut s, PROJECTION + i, *v);
        }
        let o = transform(&s, &[vtx([1.0, 1.0, -1.0]), vtx([2.0, 0.0, -101.0])]);
        close(&o[0].clip, &[1.0, 1.0, 0.0, 1.0]); // near -> depth 0
        let c = o[1].clip;
        close(&[c[0], c[2] / c[3], c[3]], &[2.0, 1.0, 101.0]); // far -> depth 1
    }

    #[test]
    fn viewport_offset() {
        let s = base_state();
        close(&viewport(&s), &[0.0, 0.0, 640.0, 480.0, 0.0, 1.0]);
        let mut s = base_state();
        for (i, v) in [
            100.0,
            -50.0,
            Z_MAX * 0.5,
            342.0 + 150.0,
            342.0 + 70.0,
            Z_MAX,
        ]
        .iter()
        .enumerate()
        {
            setf(&mut s, VIEWPORT + i, *v);
        }
        close(&viewport(&s), &[50.0, 20.0, 200.0, 100.0, 0.5, 1.0]);
    }

    #[test]
    fn pnmtx_selection() {
        let mut s = base_state();
        ortho(&mut s);
        set_mtx(
            &mut s,
            12,
            [1., 0., 0., 10., 0., 1., 0., 0., 0., 0., 1., 0.],
        );
        let mut v3 = vtx([0.0, 0.0, -100.0]);
        v3.pnmtx = 3;
        let o = transform(&s, &[vtx([0.0, 0.0, -100.0]), v3]);
        close(&o[0].clip[..2], &[0.25, 0.0]);
        close(&o[1].clip[..2], &[5.25, 0.0]);
    }

    fn light_state(nrm_toward: bool) -> (GxState, Vertex) {
        let mut s = base_state();
        ortho(&mut s);
        s.xf[NUM_COLORS] = 1;
        s.xf[AMBIENT0] = 0x2020_20FF;
        s.xf[MATERIAL0] = 0xFFFF_FFFF;
        // Lighting on, light0, clamp diffuse, spot attn fn; material/ambient from regs.
        s.xf[COLOR0_CTRL] = 2 | (1 << 2) | (2 << 7) | (3 << 9);
        s.xf[ALPHA0_CTRL] = 0; // alpha: lighting off, material reg
                               // Directional light as GXInitLightDir sets it: far along +z, flat attenuation.
        let b = LIGHT0;
        s.xf[b + 3] = 0x8080_80FF;
        for (o, v) in [(4, 1.0), (7, 1.0), (12, 1.0e18), (15, -1.0)] {
            setf(&mut s, b + o, v);
        }
        let mut v = vtx([0.0, 0.0, -10.0]);
        v.nrm = if nrm_toward {
            [0.0, 0.0, 2.0]
        } else {
            [0.0, 0.0, -1.0]
        };
        (s, v)
    }

    #[test]
    fn directional_light_clamp() {
        let amb = 32.0 / 255.0;
        let lit = amb + 128.0 / 255.0;
        let (s, v) = light_state(true);
        close(&transform(&s, &[v])[0].color[0], &[lit, lit, lit, 1.0]);
        let (s, v) = light_state(false);
        close(&transform(&s, &[v])[0].color[0], &[amb, amb, amb, 1.0]);
    }

    #[test]
    fn material_ambient_sources() {
        let mut s = base_state();
        ortho(&mut s);
        s.xf[NUM_COLORS] = 2;
        s.xf[MATERIAL0] = 0xFF80_00FF;
        s.xf[MATERIAL0 + 1] = 0x8080_8080;
        // Channel 0: lighting off, material from vertex. Channel 1: off, register.
        s.xf[COLOR0_CTRL] = 1;
        s.xf[ALPHA0_CTRL] = 1;
        let mut v = vtx([0.0; 3]);
        v.clr[0] = [0.1, 0.2, 0.3, 0.4];
        v.clr[1] = [0.9; 4];
        let o = transform(&s, &[v]);
        close(&o[0].color[0], &[0.1, 0.2, 0.3, 0.4]);
        let h = 128.0 / 255.0;
        close(&o[0].color[1], &[h, h, h, h]);
        // Lighting on, no lights, ambient from vertex: mat(reg) * vertex color.
        s.xf[COLOR0_CTRL] = 2 | (1 << 6);
        let o = transform(&s, &[v]);
        close(&o[0].color[0][..3], &[0.1, 0.2 * h, 0.0]);
        close(&o[0].color[0][3..], &[0.4]); // alpha ctrl unchanged
    }

    #[test]
    fn texgen_tex0_and_position() {
        let mut s = base_state();
        ortho(&mut s);
        s.xf[NUM_TEXGEN] = 2;
        // texgen0: ST, AB11, regular, row tex0; texgen1: STQ, ABC1, regular, row pos.
        s.xf[TEXGEN0] = 5 << 7;
        s.xf[TEXGEN0 + 1] = 2 | 4;
        set_mtx(
            &mut s,
            120,
            [2., 0., 0., 0.5, 0., 2., 0., 0.5, 0., 0., 0., 0.],
        );
        set_mtx(
            &mut s,
            132,
            [1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 3.],
        );
        let mut v = vtx([4.0, 5.0, 6.0]);
        v.tex[0] = [0.25, 0.5];
        v.texmtx = [30, 33, 0, 0, 0, 0, 0, 0];
        let o = transform(&s, &[v]);
        close(&o[0].tex[0], &[1.0, 1.5, 1.0]);
        close(&o[0].tex[1], &[4.0, 5.0, 9.0]);
        close(&o[0].tex[2], &[0.0; 3]);
    }

    #[test]
    fn dualtex_post_matrix() {
        let mut s = base_state();
        ortho(&mut s);
        s.xf[NUM_TEXGEN] = 1;
        s.xf[TEXGEN0] = 5 << 7;
        set_mtx(&mut s, 120, IDENT);
        set_mtx(
            &mut s,
            0x504,
            [1., 0., 0., 0.1, 0., 1., 0., 0.2, 0., 0., 1., 0.],
        );
        s.xf[POSTMTX0] = 1;
        let mut v = vtx([0.0; 3]);
        v.tex[0] = [0.25, 0.5];
        v.texmtx[0] = 30;
        close(&transform(&s, &[v])[0].tex[0], &[0.25, 0.5, 1.0]);
        s.xf[DUALTEX] = 1;
        close(&transform(&s, &[v])[0].tex[0], &[0.35, 0.7, 1.0]);
    }

    #[test]
    fn color_texgen_uses_lit_color() {
        let mut s = base_state();
        ortho(&mut s);
        s.xf[NUM_COLORS] = 1;
        s.xf[COLOR0_CTRL] = 1;
        s.xf[NUM_TEXGEN] = 1;
        s.xf[TEXGEN0] = (2 << 4) | (2 << 7);
        let mut v = vtx([0.0; 3]);
        v.clr[0] = [0.3, 0.6, 0.0, 1.0];
        close(&transform(&s, &[v])[0].tex[0], &[0.3, 0.6, 1.0]);
    }
}
