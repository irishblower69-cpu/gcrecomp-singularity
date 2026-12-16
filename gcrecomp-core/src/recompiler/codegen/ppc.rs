//! Gekko (PowerPC 750CL) instruction -> Rust statement translator.
//!
//! Decodes straight from the raw instruction word, so it doesn't depend on the
//! decoder's operand lists. Generated code uses `ctx`/`memory` and the helpers in
//! `gcrecomp_core::runtime::ppc` (imported with a glob by the generated module).
//!
//! Branches (opcodes 16, 18 and the 19 branch forms) are not handled here; the
//! block terminator in `codegen::mod` owns control flow.

fn simm(raw: u32) -> i32 {
    (raw & 0xFFFF) as i16 as i32
}

fn uimm(raw: u32) -> u32 {
    raw & 0xFFFF
}

/// `rlw*` mask from PowerPC bit numbering (bit 0 = MSB), wrapping when mb > me.
pub fn rlw_mask(mb: u32, me: u32) -> u32 {
    let a = u32::MAX >> mb;
    let b = u32::MAX << (31 - me);
    if mb <= me {
        a & b
    } else {
        a | b
    }
}

/// `(rA|0)` as an expression: rA = 0 means the literal 0, not r0.
fn base(ra: u32) -> String {
    if ra == 0 {
        "0u32".to_string()
    } else {
        format!("ctx.gpr[{ra}]")
    }
}

/// D-form effective address `(rA|0) + d`.
fn ea_d(ra: u32, d: i32) -> String {
    if ra == 0 {
        format!("{}u32", d as u32)
    } else if d == 0 {
        format!("ctx.gpr[{ra}]")
    } else {
        format!("ctx.gpr[{ra}].wrapping_add({}u32)", d as u32)
    }
}

/// X-form effective address `(rA|0) + rB`.
fn ea_x(ra: u32, rb: u32) -> String {
    if ra == 0 {
        format!("ctx.gpr[{rb}]")
    } else {
        format!("ctx.gpr[{ra}].wrapping_add(ctx.gpr[{rb}])")
    }
}

/// Integer load/store family. `kind` selects width/sign; `update` writes EA to rA.
fn load_store(kind: &str, rt: u32, ra: u32, ea: String, update: bool) -> String {
    let upd = if update {
        format!(" ctx.gpr[{ra}] = ea;")
    } else {
        String::new()
    };
    let body = match kind {
        "lwz" => format!("ctx.gpr[{rt}] = r32(memory, ea);"),
        "lhz" => format!("ctx.gpr[{rt}] = r16(memory, ea);"),
        "lha" => format!("ctx.gpr[{rt}] = r16s(memory, ea);"),
        "lbz" => format!("ctx.gpr[{rt}] = r8(memory, ea);"),
        "stw" => format!("w32(memory, ea, ctx.gpr[{rt}]);"),
        "sth" => format!("w16(memory, ea, ctx.gpr[{rt}]);"),
        "stb" => format!("w8(memory, ea, ctx.gpr[{rt}]);"),
        "lwbrx" => format!("ctx.gpr[{rt}] = r32(memory, ea).swap_bytes();"),
        "lhbrx" => format!("ctx.gpr[{rt}] = (r16(memory, ea) as u16).swap_bytes() as u32;"),
        "stwbrx" => format!("w32(memory, ea, ctx.gpr[{rt}].swap_bytes());"),
        "sthbrx" => format!("w16(memory, ea, (ctx.gpr[{rt}] as u16).swap_bytes() as u32);"),
        "lfs" => format!("{{ let v = lfs(memory, ea); ctx.fpr[{rt}] = v; ctx.ps1[{rt}] = v; }}"),
        "lfd" => format!("ctx.fpr[{rt}] = lfd(memory, ea);"),
        "stfs" => format!("stfs(memory, ea, ctx.fpr[{rt}]);"),
        "stfd" => format!("stfd(memory, ea, ctx.fpr[{rt}]);"),
        "stfiwx" => format!("stfiw(memory, ea, ctx.fpr[{rt}]);"),
        _ => unreachable!("load_store kind {kind}"),
    };
    // Load-with-update into rA itself: EA must still win (architecturally invalid
    // form, but keep the order deterministic: data first, then EA).
    format!("{{ let ea = {ea}; {body}{upd} }}")
}

/// Write the result of a GPR op to rD, with optional CR0 update.
fn set_rd(rd: u32, expr: String, rc: bool) -> String {
    if rc {
        format!("{{ let v = {expr}; ctx.gpr[{rd}] = v; cr0(ctx, v); }}")
    } else {
        format!("ctx.gpr[{rd}] = {expr};")
    }
}

/// Translate one non-branch instruction at `addr`. `None` means it isn't a
/// recognised Gekko instruction (caller emits a trap comment).
pub fn translate(raw: u32, _addr: u32) -> Option<String> {
    let op = raw >> 26;
    let rd = (raw >> 21) & 0x1F; // rD / rS / frD / frS / crbD
    let ra = (raw >> 16) & 0x1F;
    let rb = (raw >> 11) & 0x1F;
    let rc = raw & 1 != 0;

    Some(match op {
        3 => "/* twi */".to_string(),
        4 => return paired(raw),
        7 => format!("ctx.gpr[{rd}] = ctx.gpr[{ra}].wrapping_mul({}u32);", simm(raw) as u32),
        8 => format!(
            "ctx.gpr[{rd}] = addc(ctx, !ctx.gpr[{ra}], {}u32, 1);",
            simm(raw) as u32
        ),
        10 => format!(
            "cmpu(ctx, {}, ctx.gpr[{ra}], {}u32);",
            (raw >> 23) & 7,
            uimm(raw)
        ),
        11 => format!(
            "cmps(ctx, {}, ctx.gpr[{ra}], {}u32);",
            (raw >> 23) & 7,
            simm(raw) as u32
        ),
        12 | 13 => set_rd(
            rd,
            format!("addc(ctx, ctx.gpr[{ra}], {}u32, 0)", simm(raw) as u32),
            op == 13,
        ),
        14 => {
            if ra == 0 {
                format!("ctx.gpr[{rd}] = {}u32;", simm(raw) as u32)
            } else {
                format!(
                    "ctx.gpr[{rd}] = ctx.gpr[{ra}].wrapping_add({}u32);",
                    simm(raw) as u32
                )
            }
        }
        15 => {
            let v = uimm(raw) << 16;
            if ra == 0 {
                format!("ctx.gpr[{rd}] = 0x{v:08X}u32;")
            } else {
                format!("ctx.gpr[{rd}] = ctx.gpr[{ra}].wrapping_add(0x{v:08X}u32);")
            }
        }
        17 => "/* sc */".to_string(),
        19 => return op19(raw),
        20 => {
            // rlwimi: insert rotated rS into rA under mask.
            let (sh, mb, me) = (rb, (raw >> 6) & 0x1F, (raw >> 1) & 0x1F);
            let m = rlw_mask(mb, me);
            set_rd(
                ra,
                format!(
                    "(ctx.gpr[{rd}].rotate_left({sh}) & 0x{m:08X}u32) | (ctx.gpr[{ra}] & 0x{:08X}u32)",
                    !m
                ),
                rc,
            )
        }
        21 => {
            let (sh, mb, me) = (rb, (raw >> 6) & 0x1F, (raw >> 1) & 0x1F);
            let m = rlw_mask(mb, me);
            let rot = if sh == 0 {
                format!("ctx.gpr[{rd}]")
            } else {
                format!("ctx.gpr[{rd}].rotate_left({sh})")
            };
            set_rd(ra, format!("{rot} & 0x{m:08X}u32"), rc)
        }
        23 => {
            let (mb, me) = ((raw >> 6) & 0x1F, (raw >> 1) & 0x1F);
            let m = rlw_mask(mb, me);
            set_rd(
                ra,
                format!("ctx.gpr[{rd}].rotate_left(ctx.gpr[{rb}] & 31) & 0x{m:08X}u32"),
                rc,
            )
        }
        24 => format!("ctx.gpr[{ra}] = ctx.gpr[{rd}] | 0x{:X}u32;", uimm(raw)),
        25 => format!("ctx.gpr[{ra}] = ctx.gpr[{rd}] | 0x{:X}u32;", uimm(raw) << 16),
        26 => format!("ctx.gpr[{ra}] = ctx.gpr[{rd}] ^ 0x{:X}u32;", uimm(raw)),
        27 => format!("ctx.gpr[{ra}] = ctx.gpr[{rd}] ^ 0x{:X}u32;", uimm(raw) << 16),
        28 => set_rd(ra, format!("ctx.gpr[{rd}] & 0x{:X}u32", uimm(raw)), true),
        29 => set_rd(ra, format!("ctx.gpr[{rd}] & 0x{:X}u32", uimm(raw) << 16), true),
        31 => return op31(raw),
        32..=55 => {
            let kind = match op {
                32 | 33 => "lwz",
                34 | 35 => "lbz",
                36 | 37 => "stw",
                38 | 39 => "stb",
                40 | 41 => "lhz",
                42 | 43 => "lha",
                44 | 45 => "sth",
                48 | 49 => "lfs",
                50 | 51 => "lfd",
                52 | 53 => "stfs",
                54 | 55 => "stfd",
                46 => {
                    return Some(format!(
                        "{{ let ea = {}; for i in {rd}..32usize {{ ctx.gpr[i] = r32(memory, ea.wrapping_add(((i - {rd}) * 4) as u32)); }} }}",
                        ea_d(ra, simm(raw))
                    ))
                }
                47 => {
                    return Some(format!(
                        "{{ let ea = {}; for i in {rd}..32usize {{ w32(memory, ea.wrapping_add(((i - {rd}) * 4) as u32), ctx.gpr[i]); }} }}",
                        ea_d(ra, simm(raw))
                    ))
                }
                _ => unreachable!(),
            };
            // Odd opcodes are the update forms (ra != 0 by definition).
            let update = op & 1 == 1 && op != 47;
            let ea = if update {
                format!("ctx.gpr[{ra}].wrapping_add({}u32)", simm(raw) as u32)
            } else {
                ea_d(ra, simm(raw))
            };
            load_store(kind, rd, ra, ea, update)
        }
        56 | 57 | 60 | 61 => {
            // psq_l / psq_lu / psq_st / psq_stu: 12-bit displacement, W, I.
            let d = ((raw & 0xFFF) as i32) << 20 >> 20;
            let w = (raw >> 15) & 1;
            let i = (raw >> 12) & 7;
            let update = op == 57 || op == 61;
            let ea = if update {
                format!("ctx.gpr[{ra}].wrapping_add({}u32)", d as u32)
            } else {
                ea_d(ra, d)
            };
            let upd = if update {
                format!(" ctx.gpr[{ra}] = ea;")
            } else {
                String::new()
            };
            if op < 60 {
                format!("{{ let ea = {ea}; psq_l(ctx, memory, {rd}, ea, {w}, {i});{upd} }}")
            } else {
                format!("{{ let ea = {ea}; psq_st(ctx, memory, {rd}, ea, {w}, {i});{upd} }}")
            }
        }
        59 => return fp(raw, true),
        63 => return fp(raw, false),
        _ => return None,
    })
}

/// Translate a D-form instruction whose 16-bit immediate is only known at run
/// time: `h` is a Rust expression (u32, 0..=0xFFFF) for the field. Used for REL
/// modules, where the game's `OSLink` fills in address halves (`@ha`/`@l`/`@h`)
/// when it loads the module. `None` for instructions that carry no such field.
pub fn translate_imm(raw: u32, h: &str) -> Option<String> {
    let op = raw >> 26;
    let rd = (raw >> 21) & 0x1F;
    let ra = (raw >> 16) & 0x1F;
    let s = format!("(({h}) as u16 as i16 as i32 as u32)");
    let u = format!("(({h}) & 0xFFFF)");
    let ea = |update: bool| {
        if ra == 0 && !update {
            s.clone()
        } else {
            format!("ctx.gpr[{ra}].wrapping_add({s})")
        }
    };
    Some(match op {
        7 => format!("ctx.gpr[{rd}] = ctx.gpr[{ra}].wrapping_mul({s});"),
        8 => format!("ctx.gpr[{rd}] = addc(ctx, !ctx.gpr[{ra}], {s}, 1);"),
        10 => format!("cmpu(ctx, {}, ctx.gpr[{ra}], {u});", (raw >> 23) & 7),
        11 => format!("cmps(ctx, {}, ctx.gpr[{ra}], {s});", (raw >> 23) & 7),
        12 | 13 => set_rd(rd, format!("addc(ctx, ctx.gpr[{ra}], {s}, 0)"), op == 13),
        14 => format!("ctx.gpr[{rd}] = {};", ea(false)),
        15 => {
            if ra == 0 {
                format!("ctx.gpr[{rd}] = {u} << 16;")
            } else {
                format!("ctx.gpr[{rd}] = ctx.gpr[{ra}].wrapping_add({u} << 16);")
            }
        }
        24 => format!("ctx.gpr[{ra}] = ctx.gpr[{rd}] | {u};"),
        25 => format!("ctx.gpr[{ra}] = ctx.gpr[{rd}] | ({u} << 16);"),
        26 => format!("ctx.gpr[{ra}] = ctx.gpr[{rd}] ^ {u};"),
        27 => format!("ctx.gpr[{ra}] = ctx.gpr[{rd}] ^ ({u} << 16);"),
        28 => set_rd(ra, format!("ctx.gpr[{rd}] & {u}"), true),
        29 => set_rd(ra, format!("ctx.gpr[{rd}] & ({u} << 16)"), true),
        46 => format!(
            "{{ let ea = {}; for i in {rd}..32usize {{ ctx.gpr[i] = r32(memory, ea.wrapping_add(((i - {rd}) * 4) as u32)); }} }}",
            ea(false)
        ),
        47 => format!(
            "{{ let ea = {}; for i in {rd}..32usize {{ w32(memory, ea.wrapping_add(((i - {rd}) * 4) as u32), ctx.gpr[i]); }} }}",
            ea(false)
        ),
        32..=55 => {
            let kind = match op {
                32 | 33 => "lwz",
                34 | 35 => "lbz",
                36 | 37 => "stw",
                38 | 39 => "stb",
                40 | 41 => "lhz",
                42 | 43 => "lha",
                44 | 45 => "sth",
                48 | 49 => "lfs",
                50 | 51 => "lfd",
                52 | 53 => "stfs",
                54 | 55 => "stfd",
                _ => return None,
            };
            let update = op & 1 == 1;
            load_store(kind, rd, ra, ea(update), update)
        }
        _ => return None,
    })
}

fn op19(raw: u32) -> Option<String> {
    let bt = (raw >> 21) & 0x1F;
    let ba = (raw >> 16) & 0x1F;
    let bb = (raw >> 11) & 0x1F;
    let xo = (raw >> 1) & 0x3FF;
    let (a, b) = (format!("crb(ctx, {ba})"), format!("crb(ctx, {bb})"));
    let expr = match xo {
        0 => {
            return Some(format!(
                "{{ let v = get_crf(ctx, {}); set_crf(ctx, {}, v); }}",
                ba >> 2,
                bt >> 2
            ))
        }
        33 => format!("!({a} | {b})"),
        129 => format!("{a} & !{b}"),
        193 => format!("{a} ^ {b}"),
        225 => format!("!({a} & {b})"),
        257 => format!("{a} & {b}"),
        289 => format!("!({a} ^ {b})"),
        417 => format!("{a} | !{b}"),
        449 => format!("{a} | {b}"),
        150 => return Some("/* isync */".to_string()),
        50 => return Some("/* rfi */".to_string()),
        _ => return None,
    };
    Some(format!("{{ let v = {expr}; set_crb(ctx, {bt}, v); }}"))
}

fn op31(raw: u32) -> Option<String> {
    let rd = (raw >> 21) & 0x1F;
    let ra = (raw >> 16) & 0x1F;
    let rb = (raw >> 11) & 0x1F;
    let rc = raw & 1 != 0;
    let xo = (raw >> 1) & 0x3FF;
    let (gd, ga, gb) = (
        format!("ctx.gpr[{rd}]"),
        format!("ctx.gpr[{ra}]"),
        format!("ctx.gpr[{rb}]"),
    );

    // X-form (10-bit XO) first; these never collide with XO-form codes below.
    let s = match xo {
        0 => format!("cmps(ctx, {}, {ga}, {gb});", rd >> 2),
        32 => format!("cmpu(ctx, {}, {ga}, {gb});", rd >> 2),
        4 => "/* tw */".to_string(),
        19 => format!("{gd} = mfcr(ctx);"),
        144 => format!("mtcrf(ctx, {}, {gd});", (raw >> 12) & 0xFF),
        512 => format!("mcrxr(ctx, {});", rd >> 2),
        83 => format!("{gd} = ctx.msr;"),
        146 => format!("ctx.msr = {gd};"),
        210 | 242 => "/* mtsr */".to_string(),
        595 | 659 => format!("{gd} = 0;"),
        339 | 467 | 371 => {
            let spr = ra | (rb << 5);
            let field = match spr {
                1 => "ctx.xer".to_string(),
                8 => "ctx.lr".to_string(),
                9 => "ctx.ctr".to_string(),
                _ => format!("ctx.spr[{spr}]"),
            };
            match xo {
                467 => format!("{field} = {gd};"),
                371 if spr == 269 => format!("{gd} = (timebase() >> 32) as u32;"),
                371 => format!("{gd} = timebase() as u32;"),
                // Timebase via mfspr (TBL=268/TBU=269 read forms).
                _ if spr == 268 => format!("{gd} = timebase() as u32;"),
                _ if spr == 269 => format!("{gd} = (timebase() >> 32) as u32;"),
                _ => format!("{gd} = {field};"),
            }
        }
        // Cache / sync / TLB: no-ops on the host.
        54 | 86 | 246 | 278 | 306 | 470 | 598 | 854 | 982 => "/* cache/sync */".to_string(),
        1014 => format!("dcbz(memory, {});", ea_x(ra, rb)),
        20 => load_store("lwz", rd, ra, ea_x(ra, rb), false), // lwarx
        150 => format!(
            "{{ let ea = {}; w32(memory, ea, {gd}); let so = ctx.xer >> 31; set_crf(ctx, 0, 2 | so); }}",
            ea_x(ra, rb)
        ), // stwcx.
        23 | 55 => load_store("lwz", rd, ra, ea_x(ra, rb), xo == 55),
        87 | 119 => load_store("lbz", rd, ra, ea_x(ra, rb), xo == 119),
        279 | 311 => load_store("lhz", rd, ra, ea_x(ra, rb), xo == 311),
        343 | 375 => load_store("lha", rd, ra, ea_x(ra, rb), xo == 375),
        151 | 183 => load_store("stw", rd, ra, ea_x(ra, rb), xo == 183),
        215 | 247 => load_store("stb", rd, ra, ea_x(ra, rb), xo == 247),
        407 | 439 => load_store("sth", rd, ra, ea_x(ra, rb), xo == 439),
        534 => load_store("lwbrx", rd, ra, ea_x(ra, rb), false),
        790 => load_store("lhbrx", rd, ra, ea_x(ra, rb), false),
        662 => load_store("stwbrx", rd, ra, ea_x(ra, rb), false),
        918 => load_store("sthbrx", rd, ra, ea_x(ra, rb), false),
        535 | 567 => load_store("lfs", rd, ra, ea_x(ra, rb), xo == 567),
        599 | 631 => load_store("lfd", rd, ra, ea_x(ra, rb), xo == 631),
        663 | 695 => load_store("stfs", rd, ra, ea_x(ra, rb), xo == 695),
        727 | 759 => load_store("stfd", rd, ra, ea_x(ra, rb), xo == 759),
        983 => load_store("stfiwx", rd, ra, ea_x(ra, rb), false),
        597 => format!("lswi(ctx, memory, {rd}, {}, {rb});", base(ra)),
        725 => format!("stswi(ctx, memory, {rd}, {}, {rb});", base(ra)),
        // Logical / shift: rS is in the rD slot, result goes to rA.
        28 => set_rd(ra, format!("{gd} & {gb}"), rc),
        60 => set_rd(ra, format!("{gd} & !{gb}"), rc),
        124 => set_rd(ra, format!("!({gd} | {gb})"), rc),
        284 => set_rd(ra, format!("!({gd} ^ {gb})"), rc),
        316 => set_rd(ra, format!("{gd} ^ {gb}"), rc),
        412 => set_rd(ra, format!("{gd} | !{gb}"), rc),
        444 => set_rd(ra, format!("{gd} | {gb}"), rc),
        476 => set_rd(ra, format!("!({gd} & {gb})"), rc),
        24 => set_rd(ra, format!("slw({gd}, {gb})"), rc),
        536 => set_rd(ra, format!("srw({gd}, {gb})"), rc),
        792 => set_rd(ra, format!("sraw(ctx, {gd}, {gb})"), rc),
        824 => set_rd(ra, format!("sraw(ctx, {gd}, {rb})"), rc), // srawi (SH in rB slot)
        26 => set_rd(ra, format!("{gd}.leading_zeros()"), rc),
        922 => set_rd(ra, format!("{gd} as i16 as i32 as u32"), rc),
        954 => set_rd(ra, format!("{gd} as i8 as i32 as u32"), rc),
        _ => {
            // XO-form arithmetic (9-bit XO; bit 10 is OE, ignored - SO/OV not tracked).
            let expr = match xo & 0x1FF {
                8 => format!("addc(ctx, !{ga}, {gb}, 1)"),             // subfc
                10 => format!("addc(ctx, {ga}, {gb}, 0)"),             // addc
                11 => format!("mulhwu({ga}, {gb})"),                   // mulhwu
                40 => format!("{gb}.wrapping_sub({ga})"),              // subf
                75 => format!("mulhw({ga}, {gb})"),                    // mulhw
                104 => format!("{ga}.wrapping_neg()"),                 // neg
                136 => format!("{{ let c = ca(ctx); addc(ctx, !{ga}, {gb}, c) }}"), // subfe
                138 => format!("{{ let c = ca(ctx); addc(ctx, {ga}, {gb}, c) }}"), // adde
                200 => format!("{{ let c = ca(ctx); addc(ctx, !{ga}, 0, c) }}"), // subfze
                202 => format!("{{ let c = ca(ctx); addc(ctx, {ga}, 0, c) }}"), // addze
                232 => format!("{{ let c = ca(ctx); addc(ctx, !{ga}, u32::MAX, c) }}"), // subfme
                234 => format!("{{ let c = ca(ctx); addc(ctx, {ga}, u32::MAX, c) }}"), // addme
                235 => format!("{ga}.wrapping_mul({gb})"),             // mullw
                266 => format!("{ga}.wrapping_add({gb})"),             // add
                459 => format!("divwu({ga}, {gb})"),                   // divwu
                491 => format!("divw({ga}, {gb})"),                    // divw
                _ => return None,
            };
            set_rd(rd, expr, rc)
        }
    };
    Some(s)
}

/// Opcode 59 (single) and 63 (double) floating point.
fn fp(raw: u32, single: bool) -> Option<String> {
    let d = (raw >> 21) & 0x1F;
    let a = (raw >> 16) & 0x1F;
    let b = (raw >> 11) & 0x1F;
    let c = (raw >> 6) & 0x1F;
    let xo5 = (raw >> 1) & 0x1F;
    let xo10 = (raw >> 1) & 0x3FF;
    let (fa, fb, fc) = (
        format!("ctx.fpr[{a}]"),
        format!("ctx.fpr[{b}]"),
        format!("ctx.fpr[{c}]"),
    );

    let expr = match xo5 {
        18 => Some(format!("{fa} / {fb}")),
        20 => Some(format!("{fa} - {fb}")),
        21 => Some(format!("{fa} + {fb}")),
        22 => Some(format!("{fb}.sqrt()")),
        23 if !single => Some(format!("fsel({fa}, {fb}, {fc})")),
        24 if single => Some(format!("1.0 / {fb}")), // fres
        25 => Some(format!("{fa} * {fc}")),
        26 if !single => Some(format!("1.0 / {fb}.sqrt()")), // frsqrte
        28 => Some(format!("{fa} * {fc} - {fb}")),
        29 => Some(format!("{fa} * {fc} + {fb}")),
        30 => Some(format!("-({fa} * {fc} - {fb})")),
        31 => Some(format!("-({fa} * {fc} + {fb})")),
        _ => None,
    };
    if let Some(e) = expr {
        // Single-precision results are rounded and mirrored into ps1 (Gekko).
        return Some(if single {
            format!("{{ let v = rs({e}); ctx.fpr[{d}] = v; ctx.ps1[{d}] = v; }}")
        } else {
            format!("ctx.fpr[{d}] = {e};")
        });
    }
    if single {
        return None;
    }
    Some(match xo10 {
        0 | 32 => format!("fcmp(ctx, {}, {fa}, {fb});", d >> 2),
        12 => format!("ctx.fpr[{d}] = rs({fb});"),
        14 => format!("ctx.fpr[{d}] = fctiw({fb}, false);"),
        15 => format!("ctx.fpr[{d}] = fctiw({fb}, true);"),
        40 => format!("ctx.fpr[{d}] = -{fb};"),
        72 => format!("ctx.fpr[{d}] = {fb};"),
        136 => format!("ctx.fpr[{d}] = -{fb}.abs();"),
        264 => format!("ctx.fpr[{d}] = {fb}.abs();"),
        583 => format!("ctx.fpr[{d}] = f64::from_bits(ctx.fpscr as u64);"),
        711 => format!("mtfsf(ctx, {}, {fb});", (raw >> 17) & 0xFF),
        38 => format!("ctx.fpscr |= 0x{:08X}u32;", 0x8000_0000u32 >> d),
        70 => format!("ctx.fpscr &= !0x{:08X}u32;", 0x8000_0000u32 >> d),
        134 => {
            let sh = 28 - 4 * (d >> 2);
            let imm = (raw >> 12) & 0xF;
            format!(
                "ctx.fpscr = (ctx.fpscr & !(0xFu32 << {sh})) | ({imm}u32 << {sh});"
            )
        }
        64 => format!(
            "set_crf(ctx, {}, (ctx.fpscr >> {}) & 0xF);",
            d >> 2,
            28 - 4 * (a >> 2)
        ),
        _ => return None,
    })
}

/// Opcode 4: Gekko paired-single.
fn paired(raw: u32) -> Option<String> {
    let d = (raw >> 21) & 0x1F;
    let a = (raw >> 16) & 0x1F;
    let b = (raw >> 11) & 0x1F;
    let c = (raw >> 6) & 0x1F;
    let xo5 = (raw >> 1) & 0x1F;
    let xo6 = (raw >> 1) & 0x3F;
    let xo10 = (raw >> 1) & 0x3FF;

    // Indexed quantized load/store.
    if matches!(xo6, 6 | 7 | 38 | 39) {
        let w = (raw >> 10) & 1;
        let i = (raw >> 7) & 7;
        let update = xo6 >= 38;
        let ea = ea_x(a, b);
        let upd = if update {
            format!(" ctx.gpr[{a}] = ea;")
        } else {
            String::new()
        };
        let call = if xo6 & 1 == 0 { "psq_l" } else { "psq_st" };
        return Some(format!(
            "{{ let ea = {ea}; {call}(ctx, memory, {d}, ea, {w}, {i});{upd} }}"
        ));
    }

    // Slot expressions: (ps0, ps1) for each operand.
    let s = |r: u32| (format!("ctx.fpr[{r}]"), format!("ctx.ps1[{r}]"));
    let ((a0, a1), (b0, b1), (c0, c1)) = (s(a), s(b), s(c));

    let pair = |e0: String, e1: String| {
        format!("{{ let v0 = rs({e0}); let v1 = rs({e1}); ctx.fpr[{d}] = v0; ctx.ps1[{d}] = v1; }}")
    };

    let r = match xo5 {
        10 => pair(format!("{a0} + {b1}"), c1.clone()),  // ps_sum0
        11 => pair(c0.clone(), format!("{a0} + {b1}")),  // ps_sum1
        12 => pair(format!("{a0} * {c0}"), format!("{a1} * {c0}")), // ps_muls0
        13 => pair(format!("{a0} * {c1}"), format!("{a1} * {c1}")), // ps_muls1
        14 => pair(format!("{a0} * {c0} + {b0}"), format!("{a1} * {c0} + {b1}")), // ps_madds0
        15 => pair(format!("{a0} * {c1} + {b0}"), format!("{a1} * {c1} + {b1}")), // ps_madds1
        18 => pair(format!("{a0} / {b0}"), format!("{a1} / {b1}")),
        20 => pair(format!("{a0} - {b0}"), format!("{a1} - {b1}")),
        21 => pair(format!("{a0} + {b0}"), format!("{a1} + {b1}")),
        23 => pair(format!("fsel({a0}, {b0}, {c0})"), format!("fsel({a1}, {b1}, {c1})")),
        24 => pair(format!("1.0 / {b0}"), format!("1.0 / {b1}")),
        25 => pair(format!("{a0} * {c0}"), format!("{a1} * {c1}")),
        26 => pair(format!("1.0 / {b0}.sqrt()"), format!("1.0 / {b1}.sqrt()")),
        28 => pair(format!("{a0} * {c0} - {b0}"), format!("{a1} * {c1} - {b1}")),
        29 => pair(format!("{a0} * {c0} + {b0}"), format!("{a1} * {c1} + {b1}")),
        30 => pair(format!("-({a0} * {c0} - {b0})"), format!("-({a1} * {c1} - {b1})")),
        31 => pair(format!("-({a0} * {c0} + {b0})"), format!("-({a1} * {c1} + {b1})")),
        _ => {
            let mv = |e0: String, e1: String| {
                format!("{{ let v0 = {e0}; let v1 = {e1}; ctx.fpr[{d}] = v0; ctx.ps1[{d}] = v1; }}")
            };
            match xo10 {
                0 | 32 => format!("fcmp(ctx, {}, {a0}, {b0});", d >> 2),
                64 | 96 => format!("fcmp(ctx, {}, {a1}, {b1});", d >> 2),
                40 => mv(format!("-{b0}"), format!("-{b1}")),
                72 => mv(b0, b1),
                136 => mv(format!("-{b0}.abs()"), format!("-{b1}.abs()")),
                264 => mv(format!("{b0}.abs()"), format!("{b1}.abs()")),
                528 => mv(a0, b0),
                560 => mv(a0, b1),
                592 => mv(a1, b0),
                624 => mv(a1, b1),
                1014 => format!("dcbz(memory, {});", ea_x(a, b)),
                _ => return None,
            }
        }
    };
    Some(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks() {
        assert_eq!(rlw_mask(0, 31), 0xFFFF_FFFF);
        assert_eq!(rlw_mask(16, 31), 0x0000_FFFF);
        assert_eq!(rlw_mask(0, 15), 0xFFFF_0000);
        assert_eq!(rlw_mask(31, 0), 0x8000_0001);
    }

    #[test]
    fn li_uses_literal_zero_base() {
        // li r3, -1  (addi r3, r0, -1)
        assert_eq!(translate(0x3860_FFFF, 0).unwrap(), "ctx.gpr[3] = 4294967295u32;");
        // lis r0, 0x8000
        assert_eq!(translate(0x3C00_8000, 0).unwrap(), "ctx.gpr[0] = 0x80000000u32;");
    }

    #[test]
    fn stwu_updates_base() {
        // stwu r1, -8(r1)
        let s = translate(0x9421_FFF8, 0).unwrap();
        assert!(s.contains("w32(memory, ea, ctx.gpr[1])"));
        assert!(s.contains("ctx.gpr[1] = ea;"));
    }

    #[test]
    fn covers_previously_untranslated() {
        for raw in [
            0x7C00_2FACu32, // icbi
            0xFC00_387A,    // fmadd
            0x7C63_0774,    // extsb
            0x7C63_2396,    // divwu? (divw)
            0x3463_FFF8,    // addic.
            0xE0A1_0008,    // psq_l
            0xF0A1_0008,    // psq_st
            0xEC21_0072,    // fmuls
        ] {
            assert!(translate(raw, 0).is_some(), "0x{raw:08X}");
        }
    }
}
