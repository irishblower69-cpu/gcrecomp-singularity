//! REL module matcher: names the functions in a game's REL modules (the
//! code it loads from the disc with `OSLink`: Mario Party's boards and
//! minigames, ...) from main.dol and from each other.
//!
//! * Modules are read and placed exactly as the recompiler places them
//!   (`gcrecomp_core::recompiler::rel`, same order and addresses), so a
//!   function here is the function the recompiled game runs, and calls into
//!   main.dol have their real targets.
//! * Each function gets a relocation-masked hash: branch displacements and
//!   address / small-data immediates are blanked (they differ wherever the
//!   code is linked), stack offsets and everything else are kept.
//! * Match to main.dol: a module function with the same size and masked code
//!   as a named main.dol function takes its name, unless a call into main.dol
//!   goes somewhere else. Short functions (under 16 instructions) need a call
//!   that agrees.
//! * Shared functions: identical unnamed functions (same masked code, same
//!   calls into main.dol) in two or more modules get one name, so a helper
//!   statically linked into many boards / minigames is worked out once.
//! * Names are kept per module in `<game>\rels\<stem>.txt` (symbols.txt
//!   format, section-relative); names found there are kept and used as
//!   references too. A report goes to `<game>\rels\matches.csv`.

use crate::library::Game;
use crate::relrefs::Reference;
use crate::symmatch::{is_generic, parse_symbols_txt, Dol};
use gcrecomp_core::recompiler::rel::{stem as rel_stem, Placed, RelFile};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Where the recompiler puts the first module (runtime::rel::STATIC_START).
const STATIC_START: u32 = 0x9000_0000;
/// Fewest bytes for a match with no call into main.dol that agrees.
pub const MIN_SIZE: u32 = 64;
/// Fewest bytes for any match or shared group.
pub const MIN_ANY: u32 = 16;

/// One module: main.dol (index 0) or a REL.
#[derive(Clone, Debug)]
pub struct Module {
    pub file: String,
    pub stem: String,
    pub id: u32,
    /// Recompile-time address of the module (main.dol: 0).
    pub base: u32,
    /// Recompile-time address of each REL section.
    pub sec_addr: Vec<u32>,
    pub code_bytes: u32,
    pub functions: usize,
    /// Functions with real names (not fn_/shared_/derived).
    pub named: usize,
    /// Functions named shared_XXXXXXXX (same code in several modules).
    pub shared: usize,
    /// Functions with a derived descriptive name (`<caller>_sub_...`, `<callee>_cb_...`).
    pub derived: usize,
}

/// One function of a module.
#[derive(Clone, Debug)]
pub struct Func {
    pub module: usize,
    /// Recompile-time address (main.dol: its real address).
    pub addr: u32,
    pub size: u32,
    pub name: String,
    pub masked: u64,
    /// Module functions: only what the module's relocations patch is masked
    /// (and `bl` displacements); everything else, constants included, must be
    /// equal. main.dol functions: the same as `masked`.
    pub precise: u64,
    pub exact: u64,
    /// Per `bl`: its target when that is in main.dol, else 0.
    pub dol_calls: Vec<u32>,
    /// Every `bl` target (recompile-time addresses).
    pub calls: Vec<u32>,
    /// Addresses built with lis + addi/ori, each with the target of the
    /// first `bl` within 8 instructions after it (0: none): a function
    /// pointer handed to that call.
    pub ptrs: Vec<(u32, u32)>,
}

#[derive(Clone, Debug, Default)]
pub struct Scan {
    pub modules: Vec<Module>,
    pub funcs: Vec<Func>,
    /// Names the reference gave (scan_with).
    pub from_ref: Vec<RelRename>,
    /// Reference modules that matched one of the game's, and real names placed.
    pub ref_modules: usize,
    pub ref_placed: usize,
}

/// A new name for a module function.
#[derive(Clone, Debug)]
pub struct RelRename {
    pub module: String,
    pub addr: u32,
    /// "sec<N>:0x<offset>" inside the REL.
    pub at: String,
    pub size: u32,
    pub old: String,
    pub new: String,
    pub how: String,
}

// ---------------------------------------------------------------- hashing --

/// The instruction with what linking changes blanked: `b`/`bl` displacement,
/// and the 16-bit immediate of addi/addis/ori/oris and loads/stores that
/// don't address the stack (r1): address halves and r2/r13 small-data offsets.
pub fn mask(w: u32) -> u32 {
    let op = w >> 26;
    let ra = (w >> 16) & 31;
    match op {
        18 => w & 0xFC00_0003,
        14 | 15 | 24 | 25 => {
            if ra == 1 && op <= 15 {
                w
            } else {
                w & 0xFFFF_0000
            }
        }
        32..=55 if ra != 1 => w & 0xFFFF_0000,
        _ => w,
    }
}

fn fnv(words: impl Iterator<Item = u32>) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for w in words {
        for b in w.to_be_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

/// The instruction with the field relocation `kind` (R_PPC_*) patches blanked.
pub fn mask_reloc(w: u32, kind: Option<u8>) -> u32 {
    match kind {
        Some(1) => 0,                                  // ADDR32
        Some(2) | Some(10) => w & 0xFC00_0003,         // ADDR24, REL24
        Some(3..=6) => w & 0xFFFF_0000,                // ADDR16, _LO, _HI, _HA
        Some(7..=9) | Some(11..=13) => w & 0xFFFF_0003, // ADDR14, REL14
        _ if w >> 26 == 18 => w & 0xFC00_0003,         // b/bl: callee distance differs per module
        _ => w,
    }
}

/// `far`: call sites whose target the relocations give (a module's calls into
/// main.dol, which the placed image leaves unpatched), call site -> target.
fn make_func(module: usize, addr: u32, name: String, words: &[u32], dol: &Dol, relocs: Option<&HashMap<u32, u8>>, far: &HashMap<u32, u32>) -> Func {
    let target = |i: usize, w: u32| -> u32 {
        let pc = addr + 4 * i as u32;
        if let Some(&t) = far.get(&pc) {
            return t;
        }
        let disp = ((w & 0x03FF_FFFC) as i32) << 6 >> 6;
        if (w >> 1) & 1 != 0 {
            disp as u32
        } else {
            pc.wrapping_add(disp as u32)
        }
    };
    let dol_calls = words
        .iter()
        .enumerate()
        .filter(|(_, w)| *w >> 26 == 18 && *w & 1 == 1)
        .map(|(i, &w)| {
            let t = target(i, w);
            if t < STATIC_START && dol.in_text(t) {
                t
            } else {
                0
            }
        })
        .collect();
    let is_bl = |w: u32| w >> 26 == 18 && w & 1 == 1;
    let calls: Vec<u32> = words.iter().enumerate().filter(|(_, w)| is_bl(**w)).map(|(i, &w)| target(i, w)).collect();
    let mut ptrs = Vec::new();
    let mut hi: [Option<(u32, usize)>; 32] = [None; 32];
    for (i, &w) in words.iter().enumerate() {
        let (op, rd, ra) = (w >> 26, ((w >> 21) & 31) as usize, ((w >> 16) & 31) as usize);
        if op == 15 && ra == 0 {
            hi[rd] = Some(((w & 0xFFFF) << 16, i));
        } else if (op == 14 || op == 24) && ra != 0 {
            if let Some((h, at)) = hi[ra].filter(|(_, at)| i - at <= 4) {
                let _ = at;
                let v = if op == 14 { h.wrapping_add((w & 0xFFFF) as i16 as i32 as u32) } else { h | (w & 0xFFFF) };
                // Handed to the next call: in an argument register (r3-r10)
                // that isn't stored or overwritten before it.
                let reg = rd as u32;
                let mut next = 0;
                if (3..=10).contains(&reg) {
                    for j in i + 1..(i + 9).min(words.len()) {
                        let x = words[j];
                        if is_bl(x) {
                            next = target(j, x);
                            break;
                        }
                        let (xo, xd) = (x >> 26, (x >> 21) & 31);
                        let store = matches!(xo, 36..=39 | 44 | 45 | 52..=55) || (xo == 31 && matches!((x >> 1) & 0x3FF, 151 | 183 | 215 | 247 | 407 | 439 | 663 | 695 | 727 | 759 | 918 | 662));
                        let branch = matches!(xo, 16 | 18 | 19);
                        let compare = xo == 10 || xo == 11 || (xo == 31 && ((x >> 1) & 0x3FF) <= 32 && ((x >> 1) & 0x3FF) % 32 == 0);
                        if xd == reg && (store || !(branch || compare)) {
                            break;
                        }
                        if branch {
                            break;
                        }
                    }
                }
                ptrs.push((v, next));
            }
        }
    }
    Func {
        module,
        addr,
        size: 4 * words.len() as u32,
        name,
        masked: fnv(words.iter().map(|&w| mask(w))),
        precise: match relocs {
            Some(r) => fnv(words.iter().enumerate().map(|(i, &w)| mask_reloc(w, r.get(&(addr + 4 * i as u32)).copied()))),
            None => fnv(words.iter().map(|&w| mask(w))),
        },
        exact: fnv(words.iter().copied()),
        dol_calls,
        calls,
        ptrs,
    }
}

// ------------------------------------------------------------------- scan --

/// The game's .rel files, in the order the recompiler places them.
pub fn rel_files(g: &Game) -> Vec<PathBuf> {
    rel_files_in(&g.dir)
}

fn rel_files_in(game_dir: &Path) -> Vec<PathBuf> {
    fn walk(d: &Path, out: &mut Vec<PathBuf>) {
        for e in fs::read_dir(d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("rel")) {
                out.push(p);
            }
        }
    }
    let mut out = Vec::new();
    walk(&game_dir.join("files"), &mut out);
    out.sort_by_key(|p| p.to_string_lossy().to_lowercase());
    out
}

pub fn names_dir(g: &Game) -> PathBuf {
    g.dir.join("rels")
}

/// Read main.dol (functions from symbols.txt) and every REL (functions found
/// from code and relocations, as the recompiler finds them). Names already
/// kept in `<game>\rels\<stem>.txt` are applied.
pub fn scan(g: &Game) -> Result<Scan, String> {
    scan_dir(&g.dir, &g.id)
}

/// `scan` for the library folder of game `id`.
pub fn scan_dir(game_dir: &Path, id: &str) -> Result<Scan, String> {
    scan_with(game_dir, id, None, &HashMap::new())
}

/// `scan`, with names from a reference decomp placed onto the modules
/// (relrefs.rs); what they rename is in `Scan::from_ref`.
/// `main_names` renames main.dol functions (by address) on top of symbols.txt.
pub fn scan_with(game_dir: &Path, id: &str, reference: Option<&Reference>, main_names: &HashMap<u32, String>) -> Result<Scan, String> {
    let dol = Dol::load(&game_dir.join("sys").join("main.dol"))?;
    let text = fs::read_to_string(game_dir.join("symbols.txt"))
        .map_err(|_| format!("{id} has no symbols.txt: generate it on the Functions page first"))?;
    let mut s = Scan::default();
    let syms = parse_symbols_txt(&text);
    let mut m0 = Module {
        file: "main.dol".into(),
        stem: "main".into(),
        id: 0,
        base: 0,
        sec_addr: Vec::new(),
        code_bytes: dol.text.iter().map(|t| t.2).sum(),
        functions: 0,
        named: 0,
        shared: 0,
        derived: 0,
    };
    for sy in syms.iter().filter(|x| x.size >= 4 && dol.in_text(x.addr)) {
        let words: Option<Vec<u32>> = (0..sy.size / 4).map(|i| dol.word(sy.addr + 4 * i)).collect();
        if let Some(words) = words {
            let name = main_names.get(&sy.addr).cloned().unwrap_or_else(|| sy.name.clone());
            s.funcs.push(make_func(0, sy.addr, name, &words, &dol, None, &HashMap::new()));
        }
    }
    m0.functions = s.funcs.len();
    m0.named = s.funcs.iter().filter(|f| !is_generic(&f.name)).count();
    s.modules.push(m0);

    let dir = game_dir.join("rels");
    let mut base = STATIC_START;
    let mut stems = HashSet::new();
    for path in rel_files_in(game_dir) {
        let file = path.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default();
        let Ok(rel) = fs::read(&path).map_err(|e| e.to_string()).and_then(|d| RelFile::parse(&file, d).map_err(|e| e.to_string()))
        else {
            continue;
        };
        let placed = Placed::new(&rel, base);
        let mut stem = rel_stem(&rel.name);
        let found = placed.functions(&stem);
        while !stems.insert(stem.clone()) {
            stem.push('_');
        }
        let mut kept = load_names(&dir.join(format!("{stem}.txt")), &placed);
        let old_kept = kept.clone();
        // Reference names: placed by code shape onto this module's code section.
        let mut ref_names: HashMap<u32, String> = HashMap::new();
        if let Some(fns) = reference.and_then(|r| r.modules.get(&stem.to_lowercase()).or_else(|| r.modules.get(&rel_stem(&rel.name).to_lowercase()))) {
            if let Some((si, sec)) = rel.sections.iter().enumerate().find(|(_, x)| x.exec && x.size > 0) {
                let a0 = placed.sec_addr.get(si).copied().unwrap_or(0);
                let o0 = a0.wrapping_sub(base) as usize;
                if a0 != 0 {
                    if let Some(code) = placed.image.get(o0..o0 + sec.size as usize) {
                        let starts: Vec<u32> = found.iter().filter_map(|f| f.0.checked_sub(a0)).collect();
                        if let Some(placed_fns) = crate::relrefs::align(code, fns, &starts) {
                            s.ref_modules += 1;
                            for (off, _, name) in placed_fns.into_iter().filter(|p| crate::relrefs::real(&p.2)) {
                                ref_names.insert(a0 + off, name);
                            }
                        }
                    }
                }
            }
        }
        // Split functions where a kept or reference name starts inside one
        // (right after code ends: the reference splits finer than the scan).
        let mut found = found;
        {
            let word = |a: u32| -> u32 {
                let o = a.wrapping_sub(base) as usize;
                placed.image.get(o..o + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]])).unwrap_or(1)
            };
            let mut extra: Vec<u32> = kept.keys().chain(ref_names.keys()).copied().collect();
            extra.sort_unstable();
            extra.dedup();
            for a in extra {
                let Some(i) = found.iter().position(|f| f.0 < a && a < f.1) else { continue };
                let p = word(a - 4);
                let ends = p == 0x4E80_0020 || p == 0x4E80_0420 || p == 0x4C00_0064 || p == 0 || p == 0x6000_0000 || (p >> 26 == 18 && p & 1 == 0);
                if ends {
                    let (st, en, nm) = found[i].clone();
                    found[i] = (st, a, nm.clone());
                    found.insert(i + 1, (a, en, nm));
                }
            }
        }
        for (a, n) in &ref_names {
            if !kept.get(a).is_some_and(|k| k == n) {
                kept.insert(*a, n.clone());
            }
        }
        // Recompile-time address of every patched word -> relocation type.
        let relocs: HashMap<u32, u8> = rel
            .relocs
            .iter()
            .filter_map(|r| placed.sec_addr.get(r.section as usize).filter(|a| **a != 0).map(|a| (a + (r.offset & !3), r.kind)))
            .collect();
        let mi = s.modules.len();
        let word = |a: u32| -> Option<u32> {
            let o = a.checked_sub(base)? as usize;
            placed.image.get(o..o + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
        };
        let before = s.funcs.len();
        for (start, end, name) in &found {
            let words: Option<Vec<u32>> = (0..(end - start) / 4).map(|i| word(start + 4 * i)).collect();
            let Some(words) = words else { continue };
            let new = kept.get(start).cloned().unwrap_or_else(|| default_name(name, *start, &placed.sec_addr));
            if let Some(r) = ref_names.get(start) {
                // What the name was before the reference (from the names file, or the default).
                let old = old_kept.get(start).cloned().unwrap_or_else(|| default_name(name, *start, &placed.sec_addr));
                s.ref_placed += 1;
                if &old != r {
                    let at = match section_of(&placed.sec_addr, *start) {
                        Some((i, off)) => format!("sec{i}:0x{off:X}"),
                        None => format!("0x{start:08X}"),
                    };
                    s.from_ref.push(RelRename {
                        module: file.clone(),
                        addr: *start,
                        at,
                        size: end - start,
                        old,
                        new: r.clone(),
                        how: format!("reference {}", reference.map(|x| x.label.as_str()).unwrap_or("")),
                    });
                }
            }
            s.funcs.push(make_func(mi, *start, new, &words, &dol, Some(&relocs), &placed.code.branch_abs));
        }
        let funcs = &s.funcs[before..];
        s.modules.push(Module {
            file,
            stem,
            id: rel.id,
            base,
            sec_addr: placed.sec_addr.clone(),
            code_bytes: placed.exec_ranges().iter().map(|r| r.1 - r.0).sum(),
            functions: funcs.len(),
            named: funcs.iter().filter(|f| !placeholder_rel(&f.name)).count(),
            shared: funcs.iter().filter(|f| f.name.starts_with("shared_")).count(),
            derived: funcs.iter().filter(|f| derived_rel(&f.name)).count(),
        });
        base = (base + placed.footprint + 0xFFFF) & !0xFFFF;
    }
    Ok(s)
}

/// The recompiler calls unnamed module functions `<stem>_fn`: give each its
/// own name from where it is (`<stem>_fn_<offset>` in section 1, the usual
/// .text; `<stem>_fn_s<N>_<offset>` in another section).
fn default_name(found: &str, addr: u32, sec_addr: &[u32]) -> String {
    if !(found.ends_with("_fn") || found.ends_with("_entry")) {
        return found.to_string();
    }
    match section_of(sec_addr, addr) {
        Some((1, off)) => format!("{found}_{off:06X}"),
        Some((i, off)) => format!("{found}_s{i}_{off:06X}"),
        None => format!("{found}_{addr:08X}"),
    }
}

/// (section, offset) of a recompile-time address.
fn section_of(sec_addr: &[u32], addr: u32) -> Option<(usize, u32)> {
    let mut best: Option<(usize, u32)> = None;
    for (i, &a) in sec_addr.iter().enumerate() {
        if a != 0 && a <= addr && best.is_none_or(|(_, b)| a > b) {
            best = Some((i, a));
        }
    }
    best.map(|(i, a)| (i, addr - a))
}

/// A module function with no name at all yet (kept names files skip these).
pub fn generic_rel(name: &str) -> bool {
    is_generic(name) || name.contains("_fn_") || name.contains("_entry_")
}

/// A derived descriptive name: `<caller>_sub_XXXXXX` (only called from that
/// function) or `<callee>_cb_XXXXXX` (its address is handed to that call).
pub fn derived_rel(name: &str) -> bool {
    name.len() > 11 && {
        let (h, t) = name.split_at(name.len() - 6);
        t.bytes().all(|c| c.is_ascii_digit() || (b'A'..=b'F').contains(&c)) && (h.ends_with("_sub_") || h.ends_with("_cb_"))
    }
}

/// Not a real name: unnamed, a shared-group name, or derived.
pub fn placeholder_rel(name: &str) -> bool {
    generic_rel(name) || name.starts_with("shared_") || derived_rel(name)
}

/// "sec<N>:0x<offset>" of a recompile-time address.
fn at_of(m: &Module, addr: u32) -> String {
    match section_of(&m.sec_addr, addr) {
        Some((i, off)) => format!("sec{i}:0x{off:X}"),
        None => format!("0x{addr:08X}"),
    }
}

/// Names kept in a module's names file (`name = .text:0xOFF; // ... section:N`
/// or `name = sec<N>:0xOFF; ...`), by recompile-time address.
fn load_names(path: &Path, placed: &Placed) -> HashMap<u32, String> {
    let mut out = HashMap::new();
    let Ok(t) = fs::read_to_string(path) else { return out };
    for l in t.lines() {
        let Some((name, rest)) = l.split_once(" = ") else { continue };
        let loc = rest.split(';').next().unwrap_or("").trim();
        let Some((sec, off)) = loc.split_once(':') else { continue };
        let sec: usize = match sec.strip_prefix("sec").and_then(|n| n.parse().ok()) {
            Some(n) => n,
            None => match rest.split("section:").nth(1).and_then(|s| s.split_whitespace().next()).and_then(|n| n.parse().ok()) {
                Some(n) => n,
                None => continue,
            },
        };
        let Ok(off) = u32::from_str_radix(off.trim().trim_start_matches("0x"), 16) else { continue };
        if let Some(&a) = placed.sec_addr.get(sec).filter(|a| **a != 0) {
            let name = name.trim();
            if !name.is_empty() && !generic_rel(name) {
                out.insert(a + off, name.to_string());
            }
        }
    }
    out
}

// ------------------------------------------------------------------ match --

/// Name module functions from main.dol and from named module functions
/// (`to_dol`), and give identical unnamed functions found in two or more
/// modules one shared name (`shared`).
pub fn match_modules(s: &Scan, to_dol: bool, shared: bool) -> Vec<RelRename> {
    match_names(s, to_dol, shared).0
}

/// `match_modules`, also returning every function's name afterwards.
fn match_names(s: &Scan, to_dol: bool, shared: bool) -> (Vec<RelRename>, Vec<String>) {
    let mut out = Vec::new();
    let mut names: Vec<String> = s.funcs.iter().map(|f| f.name.clone()).collect();
    // Names used in each module, so one module never gets a name twice.
    let mut used: Vec<HashSet<String>> = vec![HashSet::new(); s.modules.len()];
    for f in &s.funcs {
        used[f.module].insert(f.name.clone());
    }
    let mut give = |i: usize, new: String, how: String, names: &mut Vec<String>, out: &mut Vec<RelRename>| {
        let f = &s.funcs[i];
        let mut n = new.clone();
        let mut k = 2;
        while used[f.module].contains(&n) {
            n = format!("{new}_{k}");
            k += 1;
        }
        used[f.module].insert(n.clone());
        let m = &s.modules[f.module];
        out.push(RelRename { module: m.file.clone(), addr: f.addr, at: at_of(m, f.addr), size: f.size, old: f.name.clone(), new: n.clone(), how });
        names[i] = n;
    };

    if to_dol {
        // References: named main.dol functions and named module functions.
        let mut by_code: HashMap<(u32, u64), Vec<usize>> = HashMap::new();
        for (i, f) in s.funcs.iter().enumerate() {
            let named = if f.module == 0 { !is_generic(&f.name) } else { !placeholder_rel(&f.name) };
            if named && f.size >= MIN_ANY {
                by_code.entry((f.size, f.masked)).or_default().push(i);
            }
        }
        for (i, f) in s.funcs.iter().enumerate() {
            if f.module == 0 || !placeholder_rel(&names[i]) || f.size < MIN_ANY {
                continue;
            }
            let Some(cands) = by_code.get(&(f.size, f.masked)) else { continue };
            // Calls into main.dol must agree where both sides have one.
            let mut best: Vec<(usize, usize)> = Vec::new(); // (agree, cand)
            for &c in cands {
                let r = &s.funcs[c];
                // Another module's copy must be the same code but for what
                // its relocations patch (main.dol has no relocations to go by).
                if r.module != 0 && r.precise != f.precise {
                    continue;
                }
                let (mut agree, mut clash) = (0, false);
                for (a, b) in f.dol_calls.iter().zip(&r.dol_calls) {
                    if *a != 0 && *b != 0 {
                        if a == b {
                            agree += 1;
                        } else {
                            clash = true;
                        }
                    }
                }
                if !clash {
                    best.push((agree, c));
                }
            }
            let Some(&(top, _)) = best.iter().max_by_key(|b| b.0) else { continue };
            let top_names: HashSet<&str> = best.iter().filter(|b| b.0 == top).map(|b| s.funcs[b.1].name.as_str()).collect();
            if top_names.len() != 1 || (f.size < MIN_SIZE && top == 0) {
                continue;
            }
            let c = best.iter().find(|b| b.0 == top).unwrap().1;
            let r = &s.funcs[c];
            let exact = r.exact == f.exact;
            let how = format!(
                "{} {} {}{}",
                if exact { "same code as" } else { "same masked code as" },
                s.modules[r.module].file,
                r.name,
                if top > 0 { format!(", {top} calls into main.dol agree") } else { String::new() }
            );
            give(i, r.name.clone(), how, &mut names, &mut out);
        }
    }

    if shared {
        // Module copies compare by precise code (only relocated fields masked).
        let mut groups: BTreeMap<(u32, u64, Vec<u32>), Vec<usize>> = BTreeMap::new();
        for (i, f) in s.funcs.iter().enumerate() {
            let unnamed = if f.module == 0 { is_generic(&names[i]) } else { placeholder_rel(&names[i]) };
            let worth = f.size >= MIN_SIZE || (f.size >= MIN_ANY && f.dol_calls.iter().any(|&c| c != 0));
            if unnamed && worth {
                groups.entry((f.size, f.precise, f.dol_calls.clone())).or_default().push(i);
            }
        }
        // A shared name stays with one group (a group can split when calls
        // into main.dol are told apart).
        let mut taken_shared: HashSet<String> = HashSet::new();
        for ((size, h, group_calls), members) in groups {
            let mods: HashSet<usize> = members.iter().map(|&i| s.funcs[i].module).collect();
            if mods.len() < 2 {
                continue;
            }
            // A main.dol copy keeps its fn_ name: the group is named after it.
            // Else the group keeps a shared_ name it already has.
            let dol = members.iter().find(|&&i| s.funcs[i].module == 0).map(|&i| names[i].clone());
            let had = members.iter().map(|&i| names[i].clone()).filter(|n| n.starts_with("shared_") && !taken_shared.contains(n)).min();
            let fresh = || {
                let calls = fnv(group_calls.iter().copied());
                format!("shared_{:08X}", ((h ^ calls.rotate_left(17)) >> 32) as u32)
            };
            let name = dol.or(had).unwrap_or_else(fresh);
            taken_shared.insert(name.clone());
            let how = format!("same code in {} modules ({} bytes)", mods.len(), size);
            for &i in &members {
                if s.funcs[i].module != 0 && names[i] != name && !names[i].starts_with(&format!("{name}_")) {
                    give(i, name.clone(), how.clone(), &mut names, &mut out);
                }
            }
        }
    }
    (out, names)
}

// ----------------------------------------------------------------- derive --

/// Descriptive names for module functions that are still unnamed, from how
/// the code uses them (repeated until nothing changes):
/// * `<callee>_cb_XXXXXX`: its address is built (lis + addi) right before a
///   call to the named function `callee`, which gets it as an argument (a
///   process / object / callback function), and every such use agrees;
/// * `<root>_sub_XXXXXX`: every call to it comes from the function `root`
///   or from helpers already named `<root>_sub_...` (so names don't grow);
///   a caller with no name yet keeps it open for a later round.
///
/// XXXXXX is the offset in the module's section. Shared-group members keep
/// their shared name. Derived names are placeholders: a real name replaces
/// them whenever one is found.
pub fn derive(s: &Scan, names: &[String]) -> Vec<RelRename> {
    let mut names = names.to_vec();
    let mut out: Vec<RelRename> = Vec::new();
    let at: HashMap<u32, usize> = s.funcs.iter().enumerate().map(|(i, f)| (f.addr, i)).collect();
    let mut callers: Vec<Vec<usize>> = vec![Vec::new(); s.funcs.len()];
    let mut handed: Vec<Vec<usize>> = vec![Vec::new(); s.funcs.len()]; // (callee index) per pointer target
    for (i, f) in s.funcs.iter().enumerate() {
        for c in &f.calls {
            if let Some(&j) = at.get(c) {
                if j != i && !callers[j].contains(&i) {
                    callers[j].push(i);
                }
            }
        }
        for &(p, next) in &f.ptrs {
            if let (Some(&j), Some(&c)) = (at.get(&p), at.get(&next)) {
                handed[j].push(c);
            }
        }
    }
    let real = |n: &str, m: usize| if m == 0 { !is_generic(n) } else { !placeholder_rel(n) };
    let mut used: Vec<HashSet<String>> = vec![HashSet::new(); s.modules.len()];
    for (i, f) in s.funcs.iter().enumerate() {
        used[f.module].insert(names[i].clone());
    }
    // Derived names from an earlier run are worked out again.
    let open: Vec<usize> = (0..s.funcs.len())
        .filter(|&i| s.funcs[i].module != 0 && (generic_rel(&names[i]) || derived_rel(&names[i])))
        .collect();
    let mut done: HashSet<usize> = HashSet::new();
    for _round in 0..32 {
        let mut changed = false;
        for &i in &open {
            if done.contains(&i) {
                continue;
            }
            let f = &s.funcs[i];
            let m = &s.modules[f.module];
            let off = section_of(&m.sec_addr, f.addr).map(|x| x.1).unwrap_or(f.addr);
            let mut pick: Option<(String, String)> = None;
            // Callback: every use hands it to the same named function.
            let cbs: HashSet<&str> = handed[i].iter().map(|&c| names[c].as_str()).collect();
            if cbs.len() == 1 {
                let c = handed[i][0];
                if real(&names[c], s.funcs[c].module) {
                    pick = Some((format!("{}_cb_{off:06X}", names[c]), format!("address handed to {} ({} use(s))", names[c], handed[i].len())));
                }
            }
            // Helper: every caller is (or comes from) the same named function.
            if pick.is_none() && cbs.is_empty() && !callers[i].is_empty() {
                let mut roots: HashSet<String> = HashSet::new();
                let mut ready = true;
                for &g in &callers[i] {
                    let gn = &names[g];
                    let settled = !open.contains(&g) || done.contains(&g);
                    if real(gn, s.funcs[g].module) {
                        roots.insert(gn.clone());
                    } else if derived_rel(gn) && settled {
                        let r = if gn[..gn.len() - 6].ends_with("_sub_") { &gn[..gn.len() - 11] } else { gn.as_str() };
                        roots.insert(r.to_string());
                    } else {
                        ready = false;
                        break;
                    }
                }
                if ready && roots.len() == 1 {
                    let root = roots.into_iter().next().unwrap_or_default();
                    let how = if callers[i].len() == 1 {
                        format!("only called from {}", names[callers[i][0]])
                    } else {
                        format!("only called from {root} and its helpers ({} callers)", callers[i].len())
                    };
                    pick = Some((format!("{root}_sub_{off:06X}"), how));
                }
            }
            let Some((n, how)) = pick else { continue };
            done.insert(i);
            changed = true;
            // The offset makes it unique in the module: a clash means a real
            // function already has this name, so leave this one.
            if n == names[i] || used[f.module].contains(&n) {
                continue;
            }
            used[f.module].insert(n.clone());
            out.push(RelRename { module: m.file.clone(), addr: f.addr, at: at_of(m, f.addr), size: f.size, old: names[i].clone(), new: n.clone(), how });
            names[i] = n;
        }
        if !changed {
            break;
        }
    }
    out
}

// ------------------------------------------------------------------ write --

/// Write each module's names file (every function, with the new names) and
/// `matches.csv`. The old folder is kept as `rels.bak-<time>` for Undo.
pub fn write(g: &Game, s: &Scan, r: &[RelRename]) -> Result<PathBuf, String> {
    let dir = names_dir(g);
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let bak = g.dir.join(format!("rels.bak-{stamp}"));
    if dir.is_dir() {
        copy_dir(&dir, &bak)?;
    } else {
        // No names before: an empty backup, so Undo removes them again.
        fs::create_dir_all(&bak).map_err(|e| e.to_string())?;
    }
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let by: HashMap<(String, u32), &RelRename> = r.iter().map(|x| ((x.module.clone(), x.addr), x)).collect();
    for (mi, m) in s.modules.iter().enumerate().skip(1) {
        let mut t = format!("# {} (module {}): function names, offsets inside each REL section\n", m.file, m.id);
        for f in s.funcs.iter().filter(|f| f.module == mi) {
            let name = by.get(&(m.file.clone(), f.addr)).map(|x| x.new.clone()).unwrap_or_else(|| f.name.clone());
            t += &format!("{name} = {}; // type:function size:0x{:X}\n", at_of(m, f.addr), f.size);
        }
        fs::write(dir.join(format!("{}.txt", m.stem)), t).map_err(|e| e.to_string())?;
    }
    let mut csv = String::from("module,location,size,old,new,how\n");
    for x in r {
        csv += &format!("{},{},0x{:X},{},{},\"{}\"\n", x.module, x.at, x.size, x.old, x.new, x.how.replace('"', "'"));
    }
    fs::write(dir.join("matches.csv"), csv).map_err(|e| e.to_string())?;
    Ok(dir)
}

fn copy_dir(from: &Path, to: &Path) -> Result<(), String> {
    fs::create_dir_all(to).map_err(|e| e.to_string())?;
    for e in fs::read_dir(from).map_err(|e| e.to_string())?.flatten() {
        if e.path().is_file() {
            fs::copy(e.path(), to.join(e.file_name())).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Put the newest `rels.bak-*` back.
pub fn undo(g: &Game) -> Result<String, String> {
    let newest = fs::read_dir(&g.dir)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("rels.bak-")))
        .max()
        .ok_or("nothing to undo")?;
    let dir = names_dir(g);
    let _ = fs::remove_dir_all(&dir);
    let empty = fs::read_dir(&newest).map(|mut d| d.next().is_none()).unwrap_or(true);
    if !empty {
        copy_dir(&newest, &dir)?;
    }
    fs::remove_dir_all(&newest).map_err(|e| e.to_string())?;
    Ok(if empty {
        "Removed the module names (there were none before)".to_string()
    } else {
        format!("Restored module names from {}", newest.display())
    })
}

// ------------------------------------------------------------------- jobs --

/// (module file, functions, named) per REL module, for the progress view
/// (empty when the game has no modules or can't be read).
pub fn module_counts(game_dir: &Path, id: &str) -> Vec<(String, usize, usize)> {
    if rel_files_in(game_dir).is_empty() {
        return Vec::new();
    }
    scan_dir(game_dir, id)
        .map(|s| s.modules.into_iter().skip(1).map(|m| (m.file, m.functions, m.named)).collect())
        .unwrap_or_default()
}

/// One line per module.
pub fn summary(s: &Scan) -> String {
    let rels = s.modules.len() - 1;
    let funcs: usize = s.modules.iter().skip(1).map(|m| m.functions).sum();
    let named: usize = s.modules.iter().skip(1).map(|m| m.named).sum();
    format!(
        "{rels} REL modules, {funcs} functions, {named} with real names; main.dol {} functions ({} named)",
        s.modules[0].functions, s.modules[0].named
    )
}

/// Scan and match; with `!dry`, write the names. Returns (scan, renames, message).
pub fn run(g: &Game, to_dol: bool, shared: bool, dry: bool) -> Result<(Scan, Vec<RelRename>, String), String> {
    run_with(g, &Opts { reference: None, main: false, to_dol, shared, derive: false }, dry)
}

/// What a naming run does.
pub struct Opts {
    /// Names from a reference decomp, placed first.
    pub reference: Option<Reference>,
    /// Also the reference's main.dol names, into symbols.txt (first of all).
    pub main: bool,
    pub to_dol: bool,
    pub shared: bool,
    /// Derived descriptive names for what is still unnamed, last.
    pub derive: bool,
}

/// The reference for game `g`: `spec` a folder, or None for the known decomp
/// of this game (downloaded once into tools\refs; `update` refreshes it).
/// Ok(None): no reference known for this game.
pub fn reference_for(g: &Game, spec: Option<&str>, update: bool) -> Result<Option<Reference>, String> {
    if let Some(p) = spec.filter(|p| !p.trim().is_empty()) {
        let p = Path::new(p.trim());
        return crate::relrefs::load(p, &p.display().to_string()).map(Some);
    }
    let Some(repo) = crate::relrefs::known(&g.id) else { return Ok(None) };
    let root = g.dir.parent().and_then(|p| p.parent()).ok_or("can't find the studio folder")?;
    let dir = crate::relrefs::fetch(root, repo, update)?;
    crate::relrefs::load(&dir, repo).map(Some)
}

/// Reference names, then matching, then derived names; with `!dry`, one write
/// (one backup for Undo).
pub fn run_with(g: &Game, o: &Opts, dry: bool) -> Result<(Scan, Vec<RelRename>, String), String> {
    // main.dol names from the reference first: module code is matched to them.
    let mut main_msg = String::new();
    let mut main_names: HashMap<u32, String> = HashMap::new();
    if let (true, Some(rf)) = (o.main, &o.reference) {
        let path = g.dir.join("symbols.txt");
        let dol = Dol::load(&g.dir.join("sys").join("main.dol"))?;
        let syms = parse_symbols_txt(&fs::read_to_string(&path).map_err(|e| e.to_string())?);
        let before = syms.iter().filter(|x| !is_generic(&x.name)).count();
        let m = crate::relrefs::main_renames(&rf.dir, &rf.label, &dol, &syms);
        let added = m.renames.len() - m.fixed;
        main_msg = format!(
            " main.dol from the reference ({}): {} functions line up, {added} new names, {} wrong names fixed{}{} ({} named before, {} now).",
            if m.file.is_empty() { "no main symbols".to_string() } else { m.file.clone() },
            m.placed,
            m.fixed,
            if m.conflicts > 0 { format!(", {} differing names kept (short run, not sure)", m.conflicts) } else { String::new() },
            if m.taken > 0 { format!(", {} left out (name kept by another function)", m.taken) } else { String::new() },
            before,
            before + added
        );
        if !dry && !m.renames.is_empty() {
            let bak = crate::symmatch::apply(&path, &m.renames)?;
            main_msg += &format!(" Written to symbols.txt (backup {}): recompile to use them.", bak.display());
        }
        main_names = m.renames.iter().map(|r| (r.addr, r.new.clone())).collect();
    }
    let s = scan_with(&g.dir, &g.id, o.reference.as_ref(), &main_names)?;
    if s.modules.len() < 2 {
        return Err(format!("{} has no REL modules in its files folder", g.id));
    }
    let (r, names) = match_names(&s, o.to_dol, o.shared);
    let d = if o.derive { derive(&s, &names) } else { Vec::new() };
    let shared_n = r.iter().filter(|x| x.how.starts_with("same code in")).count();
    let from_dol = r.len() - shared_n;
    let mut all = s.from_ref.clone();
    all.extend(r);
    all.extend(d.iter().cloned());
    // Counts after this run.
    let mut fin: Vec<String> = s.funcs.iter().map(|f| f.name.clone()).collect();
    let idx: HashMap<(String, u32), usize> = s.funcs.iter().enumerate().map(|(i, f)| ((s.modules[f.module].file.clone(), f.addr), i)).collect();
    for x in &all {
        if let Some(&i) = idx.get(&(x.module.clone(), x.addr)) {
            fin[i] = x.new.clone();
        }
    }
    let mods = s.funcs.iter().enumerate().filter(|(_, f)| f.module != 0);
    let (mut tot, mut real, mut sh, mut dv) = (0, 0, 0, 0);
    for (i, _) in mods {
        tot += 1;
        let n = &fin[i];
        if n.starts_with("shared_") {
            sh += 1;
        } else if derived_rel(n) {
            dv += 1;
        } else if !generic_rel(n) {
            real += 1;
        }
    }
    let mut msg = format!("{}:{main_msg} {} REL modules, {tot} functions.", g.id, s.modules.len() - 1);
    if let Some(rf) = &o.reference {
        msg += &format!(
            " Reference {}: {} of {} modules matched, {} real names placed ({} new).",
            rf.label,
            s.ref_modules,
            rf.modules.len(),
            s.ref_placed,
            s.from_ref.len()
        );
    }
    msg += &format!(" Matched {from_dol} from named functions, {shared_n} shared between modules");
    if o.derive {
        msg += &format!(", derived {} descriptive names", d.len());
    }
    let pct = |n: usize| if tot > 0 { n as f64 * 100.0 / tot as f64 } else { 0.0 };
    msg += &format!(
        ". Now: {real} real names ({:.1}%), {sh} shared ({:.1}%), {dv} derived ({:.1}%), {} unnamed.",
        pct(real),
        pct(sh),
        pct(dv),
        tot - real - sh - dv
    );
    if !dry {
        let dir = write(g, &s, &all)?;
        msg += &format!(" Written to {} (names per module + matches.csv).", dir.display());
    }
    Ok((s, all, msg))
}

/// `debug <ID> rels [scan | match [dry] [nodol] [noshared] | auto [dry]
/// [noref | ref=<folder>] [update] [nomain] [nodol] [noshared] [noderive] | undo]`.
pub fn cli(g: &Game, rest: &[&str]) -> i32 {
    use serde_json::json;
    let out = |v: serde_json::Value| println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
    let has = |k: &str| rest.iter().any(|r| *r == k);
    let res = match rest.first().copied().unwrap_or("scan") {
        "scan" => scan(g).map(|s| {
            let mods: Vec<_> = s
                .modules
                .iter()
                .map(|m| json!({ "file": m.file, "id": m.id, "base": format!("{:08X}", m.base), "functions": m.functions, "named": m.named, "code_bytes": m.code_bytes }))
                .collect();
            json!({ "ok": true, "message": summary(&s), "modules": mods })
        }),
        "match" => run(g, !has("nodol"), !has("noshared"), has("dry")).map(|(_, r, msg)| {
            let rows: Vec<_> = r.iter().take(300).map(|x| json!({ "module": x.module, "at": x.at, "size": x.size, "old": x.old, "new": x.new, "how": x.how })).collect();
            json!({ "ok": true, "message": msg, "count": r.len(), "renamed": rows })
        }),
        "auto" => {
            let spec = rest.iter().find_map(|r| r.strip_prefix("ref="));
            let reference = if has("noref") { Ok(None) } else { reference_for(g, spec, has("update")) };
            reference.and_then(|reference| {
                let o = Opts { reference, main: !has("nomain"), to_dol: !has("nodol"), shared: !has("noshared"), derive: !has("noderive") };
                run_with(g, &o, has("dry")).map(|(_, r, msg)| {
                    let rows: Vec<_> = r.iter().take(300).map(|x| json!({ "module": x.module, "at": x.at, "size": x.size, "old": x.old, "new": x.new, "how": x.how })).collect();
                    json!({ "ok": true, "message": msg, "count": r.len(), "renamed": rows })
                })
            })
        }
        "undo" => undo(g).map(|m| json!({ "ok": true, "message": m })),
        o => Err(format!("rels {o}: scan, match [dry] [nodol] [noshared], auto [dry] [noref|ref=<folder>] [update] [nomain] [noderive], undo")),
    };
    match res {
        Ok(v) => {
            out(v);
            0
        }
        Err(e) => {
            out(json!({ "ok": false, "error": e }));
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_blanks_what_linking_changes() {
        // bl +0x100 and bl 0 (unrelocated REL call) mask the same.
        assert_eq!(mask(0x4800_0101), mask(0x4800_0001));
        // lis r3,0x8030 / addi r3,r3,0x1234 vs their REL placeholders.
        assert_eq!(mask(0x3C60_8030), mask(0x3C60_0000));
        assert_eq!(mask(0x3863_1234), mask(0x3863_0000));
        // lwz r3,-0x7FF0(r13) (small data) vs 0.
        assert_eq!(mask(0x806D_8010), mask(0x806D_0000));
        // Stack offsets stay: stw r0,0x14(r1) differs from stw r0,0x18(r1).
        assert_ne!(mask(0x9001_0014), mask(0x9001_0018));
        // stwu r1,-0x20(r1) stays.
        assert_eq!(mask(0x9421_FFE0), 0x9421_FFE0);
        // Register-only instructions stay.
        assert_eq!(mask(0x7C08_02A6), 0x7C08_02A6);
        // Precise: li r3,5 and li r3,6 differ unless relocated.
        assert_ne!(mask_reloc(0x3860_0005, None), mask_reloc(0x3860_0006, None));
        assert_eq!(mask_reloc(0x3863_1234, Some(4)), mask_reloc(0x3863_0000, Some(4)));
        assert_eq!(mask_reloc(0x4800_0101, None), mask_reloc(0x4800_0201, None));
    }

    fn f(module: usize, size: u32, name: &str, masked: u64, calls: &[u32]) -> Func {
        Func { module, addr: 0x9000_0000 + module as u32 * 0x1000 + size, size, name: name.into(), masked, precise: masked, exact: masked, dol_calls: calls.to_vec(), calls: Vec::new(), ptrs: Vec::new() }
    }

    fn modules(n: usize) -> Vec<Module> {
        (0..n)
            .map(|i| Module { file: format!("m{i}.rel"), stem: format!("m{i}"), id: i as u32, base: 0x9000_0000 + i as u32 * 0x1000, sec_addr: vec![0, 0x9000_0000 + i as u32 * 0x1000], code_bytes: 0, functions: 0, named: 0, shared: 0, derived: 0 })
            .collect()
    }

    #[test]
    fn derived_names_from_callers_and_callbacks() {
        // main.dol: HuPrcCreate. Module 1: ObjectSetup calls A; ObjectSetup
        // hands B to HuPrcCreate; A calls C (C: ObjectSetup's root, not A's).
        let mut s = Scan { modules: modules(2), ..Default::default() };
        let mk = |module: usize, addr: u32, name: &str| Func { module, addr, size: 0x40, name: name.into(), masked: 0, precise: 0, exact: 0, dol_calls: vec![], calls: vec![], ptrs: vec![] };
        let base = 0x9000_1000;
        let mut prc = mk(0, 0x8000_4000, "HuPrcCreate");
        prc.size = 0x80;
        let mut setup = mk(1, base, "ObjectSetup");
        setup.calls = vec![base + 0x40, 0x8000_4000];
        setup.ptrs = vec![(base + 0x80, 0x8000_4000)];
        let mut a = mk(1, base + 0x40, "m1_fn_000040");
        a.calls = vec![base + 0xC0];
        let b = mk(1, base + 0x80, "m1_fn_000080");
        let c = mk(1, base + 0xC0, "m1_fn_0000C0");
        s.funcs = vec![prc, setup, a, b, c];
        let names: Vec<String> = s.funcs.iter().map(|f| f.name.clone()).collect();
        let r = derive(&s, &names);
        let got: HashMap<&str, &str> = r.iter().map(|x| (x.old.as_str(), x.new.as_str())).collect();
        assert_eq!(got["m1_fn_000040"], "ObjectSetup_sub_000040");
        assert_eq!(got["m1_fn_000080"], "HuPrcCreate_cb_000080");
        assert_eq!(got["m1_fn_0000C0"], "ObjectSetup_sub_0000C0");
        assert!(r.iter().all(|x| derived_rel(&x.new)));
        assert!(!derived_rel("ObjectSetup") && placeholder_rel("shared_12345678") && !placeholder_rel("ObjectSetup"));
    }

    #[test]
    fn names_from_main_dol_and_shared_groups() {
        let s = Scan {
            modules: modules(4),
            funcs: vec![
                f(0, 0x80, "HuPrcCall", 1, &[0x8000_1000]),
                f(0, 0x20, "ShortOne", 2, &[]),
                // m1: copy of HuPrcCall with the same main.dol call -> named.
                f(1, 0x80, "m1_fn_000080", 1, &[0x8000_1000]),
                // m1: same code but a different main.dol call -> not named.
                f(1, 0x80, "m1_fn_000100", 1, &[0x8000_2000]),
                // m1: short copy with no call to confirm -> not named.
                f(1, 0x20, "m1_fn_000200", 2, &[]),
                // m2/m3: identical unnamed helper -> one shared name.
                f(2, 0x60, "m2_fn_000060", 9, &[0x8000_3000]),
                f(3, 0x60, "m3_fn_000060", 9, &[0x8000_3000]),
            ],
            ..Default::default()
        };
        let r = match_modules(&s, true, true);
        let by: HashMap<&str, &str> = r.iter().map(|x| (x.old.as_str(), x.new.as_str())).collect();
        assert_eq!(by.get("m1_fn_000080"), Some(&"HuPrcCall"));
        assert_eq!(by.get("m1_fn_000100"), None);
        assert_eq!(by.get("m1_fn_000200"), None);
        let a = by.get("m2_fn_000060").unwrap();
        assert!(a.starts_with("shared_"));
        assert_eq!(by.get("m3_fn_000060"), Some(a));
    }
}
