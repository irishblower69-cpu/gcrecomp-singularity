//! REL modules for NWiiRecomp: where the game links them, so NWiiRecomp can
//! recompile them ahead of time (`[[rel_aot]]` in config.toml).
//!
//! A REL lands wherever the game's heap has room when it calls `OSLink`, so
//! its address is only known at run time, and different modules reuse the same
//! addresses. NWiiRecomp's dispatcher only knows addresses, so the studio adds
//! two things to the exported project (see `patch_dispatcher`):
//!
//! * capture: whenever the game runs code above the DOL, the OS module list
//!   (`0x800030C8` head / `0x800030CC` tail, as `__OSModuleInit` sets it up) is
//!   read and every newly linked module is appended to `rels-seen.txt` next to
//!   `config.toml`: its address and the section table `OSLink` made absolute;
//! * guard: code inside a recompiled module only runs natively while that very
//!   module is linked at that address (in the module list, header matches);
//!   anything else above the DOL - other modules, the same addresses reused -
//!   goes to NWiiRecomp's interpreter.
//!
//! The next NWiiRecomp recompile matches `rels-seen.txt` against the disc's
//! .rel files and writes `[[rel_aot]]` for them. Modules are matched by header
//! fields `OSLink` leaves alone (section count and sizes, bss size, import
//! table size): module IDs can't be used, Mario Party 7 gives all 129 ID 1.

use std::fs;
use std::path::{Path, PathBuf};

/// One section of a .rel file (offset 0 = not in the file: bss, or unused).
#[derive(Clone, Debug, PartialEq)]
pub struct Sec {
    pub off: u32,
    pub size: u32,
    pub exec: bool,
}

/// What the studio needs from a .rel file.
#[derive(Clone, Debug)]
pub struct RelFile {
    /// Path relative to the game folder, with forward slashes.
    pub rel_path: String,
    /// File name without extension.
    pub name: String,
    pub secs: Vec<Sec>,
    pub bss_size: u32,
    pub imp_size: u32,
    /// Module IDs it imports from other than the DOL (0) and itself.
    pub foreign_imports: bool,
    /// Function entry points as (section, offset): prolog, epilog, unresolved,
    /// and every address relocation into its own code (function pointers).
    pub roots: Vec<(usize, u32, &'static str)>,
}

fn be32(d: &[u8], o: usize) -> Option<u32> {
    d.get(o..o + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

fn be16(d: &[u8], o: usize) -> Option<u16> {
    d.get(o..o + 2).map(|b| u16::from_be_bytes([b[0], b[1]]))
}

/// Parse a .rel (versions 1-3).
pub fn parse(d: &[u8], rel_path: &str) -> Option<RelFile> {
    let id = be32(d, 0)?;
    let nsec = be32(d, 0x0C)? as usize;
    let sec_off = be32(d, 0x10)? as usize;
    if nsec == 0 || nsec > 256 {
        return None;
    }
    let mut secs = Vec::with_capacity(nsec);
    for i in 0..nsec {
        let raw = be32(d, sec_off + i * 8)?;
        secs.push(Sec { off: raw & !3, size: be32(d, sec_off + i * 8 + 4)?, exec: raw & 1 != 0 });
    }
    let bss_size = be32(d, 0x20)?;
    let (imp_off, imp_size) = (be32(d, 0x28)? as usize, be32(d, 0x2C)?);
    let mut roots = Vec::new();
    for (k, what) in [(0usize, "prolog"), (1, "epilog"), (2, "unresolved")] {
        let s = *d.get(0x30 + k)? as usize;
        let off = be32(d, 0x34 + k * 4)?;
        if s != 0 && s < nsec && secs[s].exec {
            roots.push((s, off, what));
        }
    }
    let mut foreign_imports = false;
    for e in 0..(imp_size as usize / 8) {
        let module = be32(d, imp_off + e * 8)?;
        let mut o = be32(d, imp_off + e * 8 + 4)? as usize;
        if module != 0 && module != id {
            foreign_imports = true;
            continue;
        }
        if module == 0 {
            continue;
        }
        // Relocations against this module itself: any address of its own
        // code that isn't a branch is a function pointer.
        while let (Some(_), Some(&kind), Some(&rsec), Some(addend)) =
            (be16(d, o), d.get(o + 2), d.get(o + 3), be32(d, o + 4))
        {
            o += 8;
            match kind {
                203 => break,
                202 => continue,
                _ => {}
            }
            // R_PPC_ADDR32 (1) and @l halves (4, 5): data/code addresses.
            if matches!(kind, 1 | 4 | 5) {
                if let Some(s) = secs.get(rsec as usize) {
                    if s.exec && s.off != 0 && addend < s.size && addend % 4 == 0 {
                        roots.push((rsec as usize, addend, "ptr"));
                    }
                }
            }
        }
    }
    roots.sort_by_key(|r| (r.0, r.1));
    roots.dedup_by_key(|r| (r.0, r.1));
    let name = Path::new(rel_path)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    Some(RelFile { rel_path: rel_path.into(), name, secs, bss_size, imp_size, foreign_imports, roots })
}

/// Every .rel under the game folder's files\.
pub fn scan(game_dir: &Path) -> Vec<RelFile> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        let mut v: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        v.sort();
        for p in v {
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("rel")) {
                out.push(p);
            }
        }
    }
    let mut paths = Vec::new();
    walk(&game_dir.join("files"), &mut paths);
    paths
        .iter()
        .filter_map(|p| {
            let rel = p.strip_prefix(game_dir).ok()?.to_string_lossy().replace('\\', "/");
            parse(&fs::read(p).ok()?, &rel)
        })
        .collect()
}

/// One module the running game had linked (a line of rels-seen.txt).
#[derive(Clone, Debug, PartialEq)]
pub struct Seen {
    pub base: u32,
    pub bss_size: u32,
    pub imp_size: u32,
    /// Section table as OSLink left it: (absolute address | exec bit, size).
    pub secs: Vec<(u32, u32)>,
}

/// rels-seen.txt: `base=8051DE60 nsec=19 bss=00000090 imp=00000020 sec=0:0,8051DF45:4E90,...`
pub fn parse_seen(text: &str) -> Vec<Seen> {
    let hex = |s: &str| u32::from_str_radix(s.trim(), 16).ok();
    let mut out: Vec<Seen> = Vec::new();
    for line in text.lines() {
        let mut s = Seen { base: 0, bss_size: 0, imp_size: 0, secs: Vec::new() };
        let mut ok = true;
        for kv in line.split_whitespace() {
            let Some((k, v)) = kv.split_once('=') else { continue };
            match k {
                "base" => s.base = hex(v).unwrap_or(0),
                "bss" => s.bss_size = hex(v).unwrap_or(0),
                "imp" => s.imp_size = hex(v).unwrap_or(0),
                "sec" => {
                    for p in v.split(',').filter(|p| !p.is_empty()) {
                        match p.split_once(':').and_then(|(a, b)| Some((hex(a)?, hex(b)?))) {
                            Some(x) => s.secs.push(x),
                            None => ok = false,
                        }
                    }
                }
                _ => {}
            }
        }
        if ok && s.base != 0 && !s.secs.is_empty() && !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

impl RelFile {
    fn matches(&self, s: &Seen) -> bool {
        self.secs.len() == s.secs.len()
            && self.bss_size == s.bss_size
            && self.imp_size == s.imp_size
            && self.secs.iter().zip(&s.secs).all(|(a, b)| a.size == b.1)
    }

    /// Address range of its code when linked at `base`.
    pub fn code_range(&self, base: u32) -> Option<(u32, u32)> {
        let code = self.secs.iter().filter(|s| s.exec && s.off != 0 && s.size > 0);
        let lo = code.clone().map(|s| base.wrapping_add(s.off)).min()?;
        let hi = code.map(|s| base.wrapping_add(s.off + s.size)).max()?;
        Some((lo, hi))
    }
}

/// A module to recompile ahead of time at the address the game used.
#[derive(Clone, Debug)]
pub struct Aot {
    pub file: RelFile,
    pub base: u32,
    pub bss: u32,
    pub lo: u32,
    pub hi: u32,
}

/// Match what the game linked to the disc's files and pick the modules to
/// recompile: one address per file (the first seen), code ranges that don't
/// overlap (NWiiRecomp keys code by address), and no imports from other
/// modules (NWiiRecomp's loader only resolves the DOL and the module itself).
/// Returns the modules and a note for every one left to the interpreter.
pub fn choose(files: &[RelFile], seen: &[Seen]) -> (Vec<Aot>, Vec<String>) {
    let mut aot: Vec<Aot> = Vec::new();
    let mut notes = Vec::new();
    for s in seen {
        let Some(f) = files.iter().find(|f| f.matches(s)) else {
            notes.push(format!("module at 0x{:08X} matches no .rel file on the disc", s.base));
            continue;
        };
        if aot.iter().any(|a| a.file.rel_path == f.rel_path) {
            if !aot.iter().any(|a| a.file.rel_path == f.rel_path && a.base == s.base) {
                notes.push(format!("{} also ran at 0x{:08X}; only one address can be recompiled", f.name, s.base));
            }
            continue;
        }
        if f.foreign_imports {
            notes.push(format!("{} imports from other modules: left to the interpreter", f.name));
            continue;
        }
        let Some((lo, hi)) = f.code_range(s.base) else { continue };
        if let Some(o) = aot.iter().find(|a| lo < a.hi && a.lo < hi) {
            notes.push(format!(
                "{} (0x{:08X}) overlaps {} (0x{:08X}): left to the interpreter",
                f.name, s.base, o.file.name, o.base
            ));
            continue;
        }
        // The bss section is the one with no file offset; OSLink wrote its address.
        let bss = f
            .secs
            .iter()
            .zip(&s.secs)
            .find(|(fs, _)| fs.off == 0 && fs.size > 0)
            .map(|(_, r)| r.0 & !3)
            .unwrap_or(0);
        aot.push(Aot { file: f.clone(), base: s.base, bss, lo, hi });
    }
    (aot, notes)
}

/// `[[rel_aot]]` tables for config.toml.
pub fn toml(aot: &[Aot]) -> String {
    aot.iter()
        .map(|a| {
            format!(
                "\n# {} (code 0x{:08X}-0x{:08X})\n[[rel_aot]]\npath = \"{}\"\nmodule_base = 0x{:08X}\nbss_base = 0x{:08X}\n",
                a.file.name, a.lo, a.hi, a.file.rel_path, a.base, a.bss
            )
        })
        .collect()
}

/// symbols.csv rows naming each recompiled module's entry points, so
/// NWiiRecomp's analyzer starts from them (it only follows calls otherwise).
pub fn roots_csv(aot: &[Aot]) -> (String, usize) {
    let mut s = String::new();
    let mut n = 0;
    for a in aot {
        let id: String = a
            .file
            .name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        for &(sec, off, what) in &a.file.roots {
            let addr = a.base.wrapping_add(a.file.secs[sec].off).wrapping_add(off);
            let name = if what == "ptr" { format!("{id}_{addr:08X}") } else { format!("{id}_{what}_{addr:08X}") };
            s.push_str(&format!("{name},0x{addr:08X},0x0\n"));
            n += 1;
        }
    }
    (s, n)
}

/// End of the DOL in memory (its highest section or bss end).
pub fn dol_end(dol: &[u8]) -> Option<u32> {
    let mut end = 0u32;
    for i in 0..18 {
        let (a, s) = (be32(dol, 0x48 + i * 4)?, be32(dol, 0x90 + i * 4)?);
        if s > 0 {
            end = end.max(a.wrapping_add(s));
        }
    }
    let (ba, bs) = (be32(dol, 0xD8)?, be32(dol, 0xDC)?);
    Some(end.max(ba.wrapping_add(bs)))
}

/// C++ put into main_output.cpp: capture + guard (see the module comment).
pub fn guard_cpp(dol_end: u32, aot: &[Aot]) -> String {
    let mut table = String::new();
    for a in aot {
        table.push_str(&format!(
            "    {{0x{:08X}u, 0x{:08X}u, 0x{:08X}u, {}u, 0x{:X}u, 0x{:X}u}}, // {}\n",
            a.base,
            a.lo,
            a.hi,
            a.file.secs.len(),
            a.file.bss_size,
            a.file.imp_size,
            a.file.name
        ));
    }
    GUARD_CPP
        .replace("@DOL_END@", &format!("0x{dol_end:08X}u"))
        .replace("@TABLE@", &table)
}

const GUARD_CPP: &str = r#"
// --- GCRecomp Studio: REL modules -------------------------------------------
// Capture: every module the game links is appended to rels-seen.txt; the next
// NWiiRecomp recompile in GCRecomp Studio turns them into [[rel_aot]] entries.
// Guard: a recompiled module's code runs natively only while that module is
// linked at that address; other code above the DOL goes to the interpreter.
#include <cstdio>
namespace gcs_rel {
struct Aot { uint32_t base, lo, hi, nsec, bss_size, imp_size; };
static const Aot k_aot[] = {
@TABLE@    {0, 0, 0, 0, 0, 0}
};
static const uint32_t k_dol_end = @DOL_END@;
static uint32_t g_key[4] = {1, 1, 1, 1};
static uint32_t g_nodes[64];
static int g_count = 0;
static uint32_t g_logged[1024][2];
static int g_nlogged = 0;
static inline bool ram(uint32_t a) { return a >= 0x80000000u && a < 0x81800000u; }
static void refresh(CPUContext& ctx, uint32_t head) {
    g_count = 0;
    for (uint32_t m = head; ram(m) && g_count < 64; m = ctx.mmu.read32(m + 4)) {
        bool dup = false;
        for (int i = 0; i < g_count; ++i) dup |= g_nodes[i] == m;
        if (dup) break;
        g_nodes[g_count++] = m;
        uint32_t nsec = ctx.mmu.read32(m + 0x0C), st = ctx.mmu.read32(m + 0x10);
        uint32_t bss = ctx.mmu.read32(m + 0x20), imp = ctx.mmu.read32(m + 0x2C);
        if (nsec == 0 || nsec > 64 || !ram(st)) continue;
        uint32_t fp = bss ^ (nsec << 24) ^ (imp << 8) ^ ctx.mmu.read32(st + 12);
        bool seen = false;
        for (int i = 0; i < g_nlogged && !seen; ++i) seen = g_logged[i][0] == m && g_logged[i][1] == fp;
        if (seen) continue;
        if (g_nlogged < 1024) { g_logged[g_nlogged][0] = m; g_logged[g_nlogged][1] = fp; ++g_nlogged; }
        if (FILE* f = std::fopen("rels-seen.txt", "a")) {
            std::fprintf(f, "base=%08X nsec=%u bss=%08X imp=%08X sec=", m, nsec, bss, imp);
            for (uint32_t i = 0; i < nsec; ++i)
                std::fprintf(f, "%X:%X%s", ctx.mmu.read32(st + i * 8), ctx.mmu.read32(st + i * 8 + 4),
                             i + 1 < nsec ? "," : "");
            std::fprintf(f, "\n");
            std::fclose(f);
        }
        std::cout << "[GCRecomp Studio] REL module linked at 0x" << std::hex << m << std::dec
                  << " (saved to rels-seen.txt)" << std::endl;
    }
}
static inline bool linked(CPUContext& ctx, const Aot& a) {
    bool in_list = false;
    for (int i = 0; i < g_count; ++i) in_list |= g_nodes[i] == a.base;
    return in_list && ctx.mmu.read32(a.base + 0x0C) == a.nsec &&
           ctx.mmu.read32(a.base + 0x20) == a.bss_size && ctx.mmu.read32(a.base + 0x2C) == a.imp_size;
}
// true: interpret `target` (code above the DOL that isn't a linked recompiled module).
static bool interpret(CPUContext& ctx, uint32_t target) {
    if (target < k_dol_end || target >= 0x81800000u) return false;
    uint32_t h = ctx.mmu.read32(0x800030C8u), t = ctx.mmu.read32(0x800030CCu);
    uint32_t key[4] = {h, t, ram(h) ? ctx.mmu.read32(h + 0x20) : 0, ram(t) ? ctx.mmu.read32(t + 0x2C) : 0};
    if (key[0] != g_key[0] || key[1] != g_key[1] || key[2] != g_key[2] || key[3] != g_key[3]) {
        for (int i = 0; i < 4; ++i) g_key[i] = key[i];
        refresh(ctx, h);
    }
    for (const Aot& a : k_aot) {
        if (a.base == 0) break;
        if (target >= a.lo && target < a.hi) return !linked(ctx, a);
    }
    return true;
}
} // namespace gcs_rel
"#;

const HOOK_AT: &str = "        uint32_t target = ctx.pc;\n";
const HOOK: &str = "        if (gcs_rel::interpret(ctx, target)) { nwii::runtime::interpret_step(ctx); continue; } // GCRecomp Studio\n";

/// Add the capture/guard to NWiiRecomp's main_output.cpp (after functions.h,
/// and at the top of its dispatcher). None if the file doesn't look as expected.
pub fn patch_dispatcher(src: &str, cpp: &str) -> Option<String> {
    let src = src.replace("\r\n", "\n");
    let inc = "#include \"functions.h\"\n";
    if src.matches(HOOK_AT).count() != 1 || !src.contains(inc) || src.contains("gcs_rel::") {
        return None;
    }
    let out = src.replacen(inc, &format!("{inc}{cpp}"), 1);
    Some(out.replacen(HOOK_AT, &format!("{HOOK_AT}{HOOK}"), 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A small .rel: 4 sections (null, .text exec @0x40 size 0x20, .data
    /// @0x60 size 8, .bss size 0x10), prolog at .text+0, one ADDR32 in .data
    /// pointing at .text+0x10, imports for itself (id 1) and the DOL.
    fn sample() -> Vec<u8> {
        let mut d = vec![0u8; 0x100];
        let w = |d: &mut Vec<u8>, o: usize, v: u32| d[o..o + 4].copy_from_slice(&v.to_be_bytes());
        w(&mut d, 0x00, 1); // id
        w(&mut d, 0x0C, 4); // numSections
        w(&mut d, 0x10, 0x80); // section table
        w(&mut d, 0x1C, 3); // version
        w(&mut d, 0x20, 0x10); // bss size
        w(&mut d, 0x28, 0xA0); // imp
        w(&mut d, 0x2C, 0x10); // imp size: 2 entries
        d[0x30] = 1; // prolog section
        w(&mut d, 0x34, 0); // prolog offset
        // sections
        w(&mut d, 0x88, 0x40 | 1);
        w(&mut d, 0x8C, 0x20);
        w(&mut d, 0x90, 0x60);
        w(&mut d, 0x94, 8);
        w(&mut d, 0x98, 0);
        w(&mut d, 0x9C, 0x10);
        // imp: module 1 -> relocs at 0xB0, module 0 -> 0xC8
        w(&mut d, 0xA0, 1);
        w(&mut d, 0xA4, 0xB0);
        w(&mut d, 0xA8, 0);
        w(&mut d, 0xAC, 0xC8);
        // R_SECTION 2; ADDR32 at +4 -> sec 1 + 0x10; R_END
        d[0xB2] = 202;
        d[0xB3] = 2;
        d[0xB8..0xBA].copy_from_slice(&4u16.to_be_bytes());
        d[0xBA] = 1;
        d[0xBB] = 1;
        w(&mut d, 0xBC, 0x10);
        d[0xC2] = 203;
        d[0xCA] = 203;
        d
    }

    #[test]
    fn parses_rel_and_finds_roots() {
        let f = parse(&sample(), "files/dll/test.rel").unwrap();
        assert_eq!(f.name, "test");
        assert_eq!(f.secs.len(), 4);
        assert_eq!(f.secs[1], Sec { off: 0x40, size: 0x20, exec: true });
        assert!(!f.foreign_imports);
        assert_eq!(f.roots, vec![(1, 0, "prolog"), (1, 0x10, "ptr")]);
        assert_eq!(f.code_range(0x80500000), Some((0x80500040, 0x80500060)));
    }

    #[test]
    fn matches_seen_modules_and_skips_overlaps() {
        let f = parse(&sample(), "files/dll/test.rel").unwrap();
        let mut g = f.clone();
        g.name = "other".into();
        g.rel_path = "files/dll/other.rel".into();
        g.secs[1].size = 0x24; // a different module
        let text = "\
base=80500000 nsec=4 bss=00000010 imp=00000010 sec=0:0,80500041:20,80500060:8,80600000:10
base=80500000 nsec=4 bss=00000010 imp=00000010 sec=0:0,80500041:20,80500060:8,80600000:10
base=80500010 nsec=4 bss=00000010 imp=00000010 sec=0:0,80500051:24,80500070:8,80600100:10
bad line
";
        let seen = parse_seen(text);
        assert_eq!(seen.len(), 2);
        let (aot, notes) = choose(&[f, g], &seen);
        assert_eq!(aot.len(), 1);
        assert_eq!((aot[0].base, aot[0].bss), (0x80500000, 0x80600000));
        assert!(notes[0].contains("overlaps"), "{notes:?}");
        let t = toml(&aot);
        assert!(t.contains("path = \"files/dll/test.rel\"\nmodule_base = 0x80500000\nbss_base = 0x80600000\n"));
        let (csv, n) = roots_csv(&aot);
        assert_eq!(n, 2);
        assert!(csv.contains("test_prolog_80500040,0x80500040,0x0\n"));
        assert!(csv.contains("test_80500050,0x80500050,0x0\n"));
    }

    #[test]
    fn patches_dispatcher_once() {
        let src = "#include \"functions.h\"\nvoid f() {\n        uint32_t target = ctx.pc;\n        switch (target) {}\n}\n";
        let cpp = guard_cpp(0x8031AD50, &[]);
        let out = patch_dispatcher(src, &cpp).unwrap();
        assert!(out.contains("k_dol_end = 0x8031AD50u"));
        assert!(out.contains("uint32_t target = ctx.pc;\n        if (gcs_rel::interpret(ctx, target))"));
        assert!(patch_dispatcher(&out, &cpp).is_none());
        assert!(patch_dispatcher("nothing", &cpp).is_none());
    }

    #[test]
    fn finds_dol_end() {
        let mut d = vec![0u8; 0x100];
        d[0x48..0x4C].copy_from_slice(&0x80003100u32.to_be_bytes());
        d[0x90..0x94].copy_from_slice(&0x100u32.to_be_bytes());
        d[0xD8..0xDC].copy_from_slice(&0x80010000u32.to_be_bytes());
        d[0xDC..0xE0].copy_from_slice(&0x50u32.to_be_bytes());
        assert_eq!(dol_end(&d), Some(0x80010050));
    }
}
