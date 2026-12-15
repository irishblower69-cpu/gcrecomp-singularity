//! Human-readable GX for debugging: one line per FIFO command (the frame
//! dumper) and the active GPU state (TEV stages, textures, blend, depth,
//! alpha test, scissor, viewport, vertex format). Register layouts follow
//! YAGCD and Dolphin's BPMemory / CPMemory / XFMemory.

use crate::state::GxState;

const CI: [&str; 16] = [
    "CPREV", "APREV", "C0", "A0", "C1", "A1", "C2", "A2", "TEXC", "TEXA", "RASC", "RASA", "ONE", "HALF", "KONST", "ZERO",
];
const AI: [&str; 8] = ["APREV", "A0", "A1", "A2", "TEXA", "RASA", "KONST", "ZERO"];
const DEST: [&str; 4] = ["PREV", "REG0", "REG1", "REG2"];
const BIAS: [&str; 4] = ["", " +0.5", " -0.5", " (compare)"];
const SCALE: [&str; 4] = ["", " x2", " x4", " /2"];
const CMP: [&str; 8] = ["NEVER", "LESS", "EQUAL", "LEQUAL", "GREATER", "NEQUAL", "GEQUAL", "ALWAYS"];
const BLEND: [&str; 8] = ["ZERO", "ONE", "SRCCLR/DSTCLR", "INV_SRCCLR/DSTCLR", "SRCALPHA", "INV_SRCALPHA", "DSTALPHA", "INV_DSTALPHA"];
const TEXFMT: [&str; 16] = [
    "I4", "I8", "IA4", "IA8", "RGB565", "RGB5A3", "RGBA8", "?7", "C4", "C8", "C14X2", "?11", "?12", "?13", "CMPR", "?15",
];
const CULL: [&str; 4] = ["none", "back", "front", "all"];
const PRIM: [&str; 8] = ["QUADS", "QUADS2", "TRIANGLES", "TRIANGLE_STRIP", "TRIANGLE_FAN", "LINES", "LINE_STRIP", "POINTS"];

/// Known BP register names (for the command log).
pub fn bp_name(reg: u8) -> &'static str {
    match reg {
        0x00 => "GENMODE",
        0x20 => "SCISSOR_TL",
        0x21 => "SCISSOR_BR",
        0x28..=0x2F => "TEV_ORDER",
        0x40 => "ZMODE",
        0x41 => "BLENDMODE",
        0x42 => "CONSTANT_ALPHA",
        0x43 => "PE_CONTROL",
        0x45 => "PE_DONE",
        0x47 | 0x48 => "PE_TOKEN",
        0x49 => "EFB_TL",
        0x4A => "EFB_WH",
        0x4B => "XFB_ADDR",
        0x4D => "COPY_STRIDE",
        0x4E => "COPY_SCALE",
        0x4F | 0x50 => "CLEAR_COLOR",
        0x51 => "CLEAR_Z",
        0x52 => "COPY_EXECUTE",
        0x59 => "SCISSOR_OFFSET",
        0x64 | 0x65 => "TLUT_LOAD",
        0x80..=0x83 | 0xA0..=0xA3 => "TX_MODE0",
        0x84..=0x87 | 0xA4..=0xA7 => "TX_MODE1",
        0x88..=0x8B | 0xA8..=0xAB => "TX_IMAGE0 (size/format)",
        0x94..=0x97 | 0xB4..=0xB7 => "TX_IMAGE3 (address)",
        0x98..=0x9B | 0xB8..=0xBB => "TX_TLUT",
        0xC0..=0xDF => "TEV_ENV",
        0xE0..=0xE7 => "TEV_REG/KONST",
        0xE8 => "FOG_RANGE",
        0xEE..=0xF2 => "FOG",
        0xF3 => "ALPHA_COMPARE",
        0xF4 => "Z_TEX_BIAS",
        0xF5 => "Z_TEX_TYPE",
        0xF6..=0xFD => "TEV_KSEL",
        0xFE => "BP_MASK",
        _ => "",
    }
}

fn be32(d: &[u8], at: usize) -> u32 {
    d.get(at..at + 4).map_or(0, |b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

/// One command of the FIFO stream as text (`len` = its size in bytes).
pub fn describe_command(d: &[u8], len: usize, state: &GxState) -> String {
    let cmd = d[0];
    match cmd {
        0x00 => "NOP".into(),
        0x44 => "UNKNOWN_METRICS".into(),
        0x48 => "INVALIDATE_VERTEX_CACHE".into(),
        0x08 => format!("LOAD_CP_REG {:02X} = {:08X}{}", d[1], be32(d, 2), cp_name(d[1])),
        0x10 => {
            let hdr = be32(d, 1);
            let n = ((hdr >> 16) & 0xF) + 1;
            let base = hdr & 0xFFFF;
            let vals: Vec<String> = (0..n.min(8) as usize).map(|i| format!("{:08X}", be32(d, 5 + i * 4))).collect();
            format!("LOAD_XF_REG {base:04X} x{n}: {}{}{}", vals.join(" "), if n > 8 { " ..." } else { "" }, xf_name(base))
        }
        0x20 | 0x28 | 0x30 | 0x38 => {
            let v = be32(d, 1);
            format!(
                "LOAD_INDX_{} index {} -> XF {:03X} x{}",
                (b'A' + ((cmd >> 3) & 3)) as char,
                v >> 16,
                v & 0xFFF,
                ((v >> 12) & 0xF) + 1
            )
        }
        0x40 => format!("CALL_DL 0x{:08X} size {}", be32(d, 1), be32(d, 5)),
        0x61 => {
            let v = be32(d, 1);
            let reg = (v >> 24) as u8;
            format!("LOAD_BP_REG {reg:02X} = {:06X}  {}", v & 0xFF_FFFF, bp_name(reg))
        }
        0x80..=0xBF => {
            let count = d.get(1..3).map_or(0, |b| u16::from_be_bytes([b[0], b[1]]));
            let vat = cmd & 7;
            let vsize = crate::vertex::vertex_size(state, vat);
            format!(
                "DRAW {} vat {vat}: {count} vertices x {vsize} bytes ({len} bytes)",
                PRIM[((cmd >> 3) & 7) as usize]
            )
        }
        _ => format!("UNKNOWN opcode {cmd:02X}"),
    }
}

fn cp_name(reg: u8) -> &'static str {
    match reg {
        0x30 | 0x40 => "  (matrix index)",
        0x50 => "  (VCD low)",
        0x60 => "  (VCD high)",
        0x70..=0x77 => "  (VAT A)",
        0x80..=0x87 => "  (VAT B)",
        0x90..=0x97 => "  (VAT C)",
        0xA0..=0xAF => "  (array base)",
        0xB0..=0xBF => "  (array stride)",
        _ => "",
    }
}

fn xf_name(base: u32) -> &'static str {
    match base {
        0x000..=0x0FF => "  (pos/tex matrices)",
        0x400..=0x45F => "  (normal matrices)",
        0x500..=0x5FF => "  (post-transform matrices)",
        0x600..=0x67F => "  (lights)",
        0x1008 => "  (inVertexSpec)",
        0x1009 => "  (num colours)",
        0x100A..=0x100B => "  (ambient)",
        0x100C..=0x100D => "  (material)",
        0x100E..=0x1011 => "  (colour channel control)",
        0x1018 => "  (matrix index A)",
        0x1019 => "  (matrix index B)",
        0x101A..=0x101F => "  (viewport)",
        0x1020..=0x1026 => "  (projection)",
        0x103F => "  (num texgens)",
        0x1040..=0x1047 => "  (texgen)",
        0x1050..=0x1057 => "  (post texgen)",
        _ => "",
    }
}

/// The GPU state as a readable report.
pub fn describe_state(st: &GxState) -> String {
    let bp = &st.bp;
    let mut s = String::new();
    let gen = bp[0x00];
    let ntev = ((gen >> 10) & 0xF) + 1;
    s += &format!(
        "GENMODE: {} texgens, {} colour channels, {} TEV stages, {} indirect stages, cull {}\n",
        gen & 0xF,
        (gen >> 4) & 7,
        ntev,
        (gen >> 16) & 7,
        CULL[((gen >> 14) & 3) as usize]
    );
    // Viewport / scissor.
    let vp = crate::xf::viewport(st);
    s += &format!(
        "VIEWPORT: x {:.1} y {:.1} w {:.1} h {:.1} depth {:.3}..{:.3}\n",
        vp[0], vp[1], vp[2], vp[3], vp[4], vp[5]
    );
    let (tl, br) = (bp[0x20], bp[0x21]);
    s += &format!(
        "SCISSOR: ({}, {}) - ({}, {})  offset reg {:06X}\n",
        ((tl >> 12) & 0x7FF) as i32 - 342,
        (tl & 0x7FF) as i32 - 342,
        ((br >> 12) & 0x7FF) as i32 - 342,
        (br & 0x7FF) as i32 - 342,
        bp[0x59]
    );
    // Pixel engine.
    let z = bp[0x40];
    s += &format!(
        "DEPTH: test {} func {} write {}\n",
        if z & 1 != 0 { "on" } else { "off" },
        CMP[((z >> 1) & 7) as usize],
        if z & 0x10 != 0 { "on" } else { "off" }
    );
    let b = bp[0x41];
    s += &format!(
        "BLEND: {} src {} dst {}{}{}; colour write {}, alpha write {}, dither {}\n",
        if b & 1 != 0 { "on" } else { "off" },
        BLEND[((b >> 8) & 7) as usize],
        BLEND[((b >> 5) & 7) as usize],
        if b & 0x800 != 0 { " SUBTRACT" } else { "" },
        if b & 2 != 0 { format!(" LOGIC op {}", (b >> 12) & 0xF) } else { String::new() },
        if b & 8 != 0 { "on" } else { "off" },
        if b & 0x10 != 0 { "on" } else { "off" },
        if b & 4 != 0 { "on" } else { "off" }
    );
    let ac = bp[0xF3];
    s += &format!(
        "ALPHA TEST: {} {} {} {} {} {}\n",
        CMP[((ac >> 16) & 7) as usize],
        ac & 0xFF,
        ["AND", "OR", "XOR", "XNOR"][((ac >> 22) & 3) as usize],
        CMP[((ac >> 19) & 7) as usize],
        (ac >> 8) & 0xFF,
        if ac == 0 { "(unset)" } else { "" }
    );
    let pe = bp[0x43];
    s += &format!(
        "EFB FORMAT: {} (PE_CONTROL {:06X}), z compare {}\n",
        ["RGB8_Z24", "RGBA6_Z24", "RGB565_Z16", "Z24", "Y8", "U8", "V8", "YUV420"][(pe & 7) as usize],
        pe,
        if pe & 0x40 != 0 { "before texturing" } else { "after texturing" }
    );
    // TEV.
    s += "TEV STAGES:\n";
    for i in 0..ntev.min(16) as usize {
        let order = bp[0x28 + i / 2] >> if i % 2 == 1 { 12 } else { 0 };
        let c = bp[0xC0 + 2 * i];
        let a = bp[0xC1 + 2 * i];
        let tex_on = order & 0x40 != 0;
        let chan = ["COLOR0A0", "COLOR1A1", "?", "?", "?", "ALPHA_BUMP", "ALPHA_BUMPN", "ZERO"][((order >> 7) & 7) as usize];
        s += &format!(
            "  stage {i}: {}, raster {chan}\n",
            if tex_on {
                format!("texmap {} texcoord {}", order & 7, (order >> 3) & 7)
            } else {
                "no texture".to_string()
            }
        );
        let sign = |v: u32| if v & (1 << 18) != 0 { "-" } else { "+" };
        s += &format!(
            "    colour: {} = {} {} ((1-{c}) * {} + {c} * {}){}{}{}\n",
            DEST[((c >> 22) & 3) as usize],
            CI[(c & 0xF) as usize],
            sign(c),
            CI[((c >> 12) & 0xF) as usize],
            CI[((c >> 8) & 0xF) as usize],
            BIAS[((c >> 16) & 3) as usize],
            SCALE[((c >> 20) & 3) as usize],
            if c & (1 << 19) != 0 { " clamp" } else { "" },
            c = CI[((c >> 4) & 0xF) as usize],
        );
        s += &format!(
            "    alpha:  {} = {} {} ((1-{c}) * {} + {c} * {}){}{}{}\n",
            DEST[((a >> 22) & 3) as usize],
            AI[((a >> 4) & 7) as usize],
            sign(a),
            AI[((a >> 13) & 7) as usize],
            AI[((a >> 10) & 7) as usize],
            BIAS[((a >> 16) & 3) as usize],
            SCALE[((a >> 20) & 3) as usize],
            if a & (1 << 19) != 0 { " clamp" } else { "" },
            c = AI[((a >> 7) & 7) as usize],
        );
    }
    s += "TEV COLOUR REGISTERS / KONST:\n";
    for i in 0..4 {
        s += &format!("  reg{i}: {:06X} {:06X}   konst{i}: {:08X}\n", bp[0xE0 + 2 * i], bp[0xE1 + 2 * i], st.konst[i]);
    }
    // Textures.
    s += "TEXTURES:\n";
    for i in 0..8usize {
        let (img0, img3, mode0, tlut) = if i < 4 {
            (bp[0x88 + i], bp[0x94 + i], bp[0x80 + i], bp[0x98 + i])
        } else {
            (bp[0xA8 + i - 4], bp[0xB4 + i - 4], bp[0xA0 + i - 4], bp[0xB8 + i - 4])
        };
        if img3 == 0 && img0 == 0 {
            continue;
        }
        let fmt = ((img0 >> 20) & 0xF) as usize;
        s += &format!(
            "  texmap {i}: {}x{} {} at 0x{:08X}, wrap s {} t {}, filter mag {} min {}{}\n",
            (img0 & 0x3FF) + 1,
            ((img0 >> 10) & 0x3FF) + 1,
            TEXFMT[fmt],
            0x8000_0000 | ((img3 & 0x00FF_FFFF) << 5),
            ["clamp", "repeat", "mirror", "?"][(mode0 & 3) as usize],
            ["clamp", "repeat", "mirror", "?"][((mode0 >> 2) & 3) as usize],
            if mode0 & 0x10 != 0 { "linear" } else { "near" },
            (mode0 >> 5) & 7,
            if matches!(fmt, 8..=10) {
                format!(", TLUT tmem 0x{:X} format {}", (tlut & 0x3FF) << 9, ["IA8", "RGB565", "RGB5A3", "?"][((tlut >> 10) & 3) as usize])
            } else {
                String::new()
            }
        );
    }
    // Vertex format.
    let (lo, hi) = (st.cp[0x50], st.cp[0x60]);
    let kind = |v: u32| ["-", "direct", "index8", "index16"][(v & 3) as usize];
    s += &format!(
        "VERTEX DESCRIPTOR: pos {} nrm {} clr0 {} clr1 {} tex0-7 [{}] (VCD {:08X} {:08X})\n",
        kind(lo >> 9),
        kind(lo >> 11),
        kind(lo >> 13),
        kind(lo >> 15),
        (0..8).map(|i| kind(hi >> (2 * i))).collect::<Vec<_>>().join(" "),
        lo,
        hi
    );
    for v in 0..8 {
        let a = st.cp[0x70 + v];
        if a != 0 {
            s += &format!("  VAT{v}: A {:08X} B {:08X} C {:08X}\n", a, st.cp[0x80 + v], st.cp[0x90 + v]);
        }
    }
    s
}
