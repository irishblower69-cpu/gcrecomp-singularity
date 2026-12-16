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
    pub named: usize,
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
}

#[derive(Clone, Debug, Default)]
pub struct Scan {
    pub modules: Vec<Module>,
    pub funcs: Vec<Func>,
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

fn make_func(module: usize, addr: u32, name: String, words: &[u32], dol: &Dol, relocs: Option<&HashMap<u32, u8>>) -> Func {
    let dol_calls = words
        .iter()
        .enumerate()
        .filter(|(_, w)| *w >> 26 == 18 && *w & 1 == 1)
        .map(|(i, &w)| {
            let disp = ((w & 0x03FF_FFFC) as i32) << 6 >> 6;
            let pc = addr + 4 * i as u32;
            let t = if (w >> 1) & 1 != 0 { disp as u32 } else { pc.wrapping_add(disp as u32) };
            if t < STATIC_START && dol.in_text(t) {
                t
            } else {
                0
            }
        })
        .collect();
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
    };
    for sy in syms.iter().filter(|x| x.size >= 4 && dol.in_text(x.addr)) {
        let words: Option<Vec<u32>> = (0..sy.size / 4).map(|i| dol.word(sy.addr + 4 * i)).collect();
        if let Some(words) = words {
            s.funcs.push(make_func(0, sy.addr, sy.name.clone(), &words, &dol, None));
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
        let kept = load_names(&dir.join(format!("{stem}.txt")), &placed);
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
            let name = kept.get(start).cloned().unwrap_or_else(|| default_name(name, *start, &placed.sec_addr));
            s.funcs.push(make_func(mi, *start, name, &words, &dol, Some(&relocs)));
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
            named: funcs.iter().filter(|f| !generic_rel(&f.name)).count(),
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

/// A module function with no real name yet.
pub fn generic_rel(name: &str) -> bool {
    is_generic(name) || name.contains("_fn_") || name.contains("_entry_")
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
            let named = if f.module == 0 { !is_generic(&f.name) } else { !generic_rel(&f.name) };
            if named && f.size >= MIN_ANY {
                by_code.entry((f.size, f.masked)).or_default().push(i);
            }
        }
        for (i, f) in s.funcs.iter().enumerate() {
            if f.module == 0 || !generic_rel(&names[i]) || f.size < MIN_ANY {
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
            let unnamed = if f.module == 0 { is_generic(&names[i]) } else { generic_rel(&names[i]) };
            let worth = f.size >= MIN_SIZE || (f.size >= MIN_ANY && f.dol_calls.iter().any(|&c| c != 0));
            if unnamed && worth {
                groups.entry((f.size, f.precise, f.dol_calls.clone())).or_default().push(i);
            }
        }
        for ((size, h, _), members) in groups {
            let mods: HashSet<usize> = members.iter().map(|&i| s.funcs[i].module).collect();
            if mods.len() < 2 {
                continue;
            }
            // A main.dol copy keeps its fn_ name: the group is named after it.
            let dol = members.iter().find(|&&i| s.funcs[i].module == 0).map(|&i| names[i].clone());
            let name = dol.clone().unwrap_or_else(|| format!("shared_{:08X}", (h >> 32) as u32));
            let how = format!("same code in {} modules ({} bytes)", mods.len(), size);
            for &i in &members {
                if s.funcs[i].module != 0 {
                    give(i, name.clone(), how.clone(), &mut names, &mut out);
                }
            }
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
    let s = scan(g)?;
    if s.modules.len() < 2 {
        return Err(format!("{} has no REL modules in its files folder", g.id));
    }
    let r = match_modules(&s, to_dol, shared);
    let from_dol = r.iter().filter(|x| !x.how.starts_with("same code in")).count();
    let mut msg = format!("{}: {}. Found {} names: {from_dol} from named functions, {} shared between modules.", g.id, summary(&s), r.len(), r.len() - from_dol);
    if !dry {
        let dir = write(g, &s, &r)?;
        msg += &format!(" Written to {} (names per module + matches.csv).", dir.display());
    }
    Ok((s, r, msg))
}

/// `debug <ID> rels [scan | match [dry] [nodol] [noshared] | undo]`.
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
        "undo" => undo(g).map(|m| json!({ "ok": true, "message": m })),
        o => Err(format!("rels {o}: scan, match [dry] [nodol] [noshared], undo")),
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
        Func { module, addr: 0x9000_0000 + module as u32 * 0x1000 + size, size, name: name.into(), masked, precise: masked, exact: masked, dol_calls: calls.to_vec() }
    }

    fn modules(n: usize) -> Vec<Module> {
        (0..n)
            .map(|i| Module { file: format!("m{i}.rel"), stem: format!("m{i}"), id: i as u32, base: 0x9000_0000 + i as u32 * 0x1000, sec_addr: vec![0, 0x9000_0000 + i as u32 * 0x1000], code_bytes: 0, functions: 0, named: 0 })
            .collect()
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
