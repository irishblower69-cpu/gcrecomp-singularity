//! Reference names for REL modules from a decomp project (decomp-toolkit
//! layout: `config/**/rels/<Module>/symbols.txt`), placed onto this game's
//! own modules by the shape of their code, so a decomp of one release (say
//! the USA one) names another (the European disc) too.
//!
//! Per module, the reference lists each function of its .text (offset, size).
//! This game's copy of the module can have code added or removed here and
//! there, so every reference function is placed at `offset + delta`, with
//! `delta` carried over from the function before it:
//!
//! * A placement fits when the word before it ends code (blr, b, bctr, rfi,
//!   or 0/nop padding: where a function can start) and its own last word ends
//!   code too.
//! * While the carried delta keeps fitting it is kept. When it stops, the
//!   nearest delta (one that puts the function on a start this game's module
//!   already has, or within 256 bytes) under which this function and the
//!   next two all fit is taken, and carried on from there (a function that
//!   fits the old delta on its own, with no better one, stays on it).
//! * A module where under half of the reference functions fit is a different
//!   module (or a different game): nothing is taken from it.
//!
//! Only real names are taken (not `fn_`/`lbl_`/...). The reference also
//! splits functions finer than the module scan does; the scan splits its
//! functions where a placed reference name starts inside one.

use crate::symmatch::{clean, code_section, is_generic, Dol, Rename, Sym};
use crate::tools;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Decomp projects with REL symbols, by game ID prefix.
pub const KNOWN: &[(&str, &str)] = &[
    ("GP7", "mariopartyrd/marioparty7"),
    ("GP6", "mariopartyrd/marioparty6"),
    ("GP5", "mariopartyrd/marioparty5"),
    ("GMP4", "mariopartyrd/marioparty4"),
];

/// One function of a reference module's .text.
#[derive(Clone, Debug)]
pub struct RefFn {
    pub off: u32,
    pub size: u32,
    pub name: String,
}

/// Reference functions per module (lower-case module name).
#[derive(Clone, Debug, Default)]
pub struct Reference {
    pub label: String,
    /// The decomp's folder (its main.dol symbols are in config\<version>).
    pub dir: PathBuf,
    pub modules: HashMap<String, Vec<RefFn>>,
}

pub fn real(name: &str) -> bool {
    !is_generic(name)
}

/// The known decomp for game `id`, if any.
pub fn known(id: &str) -> Option<&'static str> {
    KNOWN.iter().find(|(p, _)| id.to_uppercase().starts_with(p)).map(|k| k.1)
}

/// Where a downloaded reference is kept.
pub fn ref_dir(root: &Path, repo: &str) -> PathBuf {
    tools::tools_dir(root).join("refs").join(repo.replace('/', "-"))
}

/// Download (or, with `update`, refresh) the config folder of `repo` from
/// GitHub with git. Returns the folder.
pub fn fetch(root: &Path, repo: &str, update: bool) -> Result<PathBuf, String> {
    let dir = ref_dir(root, repo);
    let has = dir.join("config").is_dir();
    if has && !update {
        return Ok(dir);
    }
    let git = tools::find(root, "git").ok_or("Git is needed to download the reference decomp")?;
    let run = |c: &mut Command| -> Result<(), String> {
        let o = c.output().map_err(|e| format!("git: {e}"))?;
        if o.status.success() {
            Ok(())
        } else {
            Err(format!("git failed: {}", String::from_utf8_lossy(&o.stderr).trim()))
        }
    };
    if has {
        run(Command::new(&git).arg("-C").arg(&dir).args(["pull", "--depth", "1", "--ff-only"]))?;
    } else {
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.parent().unwrap_or(&dir)).map_err(|e| e.to_string())?;
        run(Command::new(&git)
            .args(["clone", "--depth", "1", "--filter=blob:none", "--sparse"])
            .arg(format!("https://github.com/{repo}.git"))
            .arg(&dir))?;
        run(Command::new(&git).arg("-C").arg(&dir).args(["sparse-checkout", "set", "config"]))?;
    }
    Ok(dir)
}

/// Read every `rels/<Module>/symbols.txt` under `dir`.
pub fn load(dir: &Path, label: &str) -> Result<Reference, String> {
    fn walk(d: &Path, out: &mut Vec<PathBuf>, depth: usize) {
        if depth > 8 {
            return;
        }
        for e in fs::read_dir(d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out, depth + 1);
            } else if p.file_name().is_some_and(|n| n == "symbols.txt") {
                out.push(p);
            }
        }
    }
    let mut files = Vec::new();
    walk(dir, &mut files, 0);
    let mut r = Reference { label: label.to_string(), dir: dir.to_path_buf(), modules: HashMap::new() };
    for f in files {
        // .../rels/<Module>/symbols.txt
        let Some(m) = f.parent() else { continue };
        if !m.parent().and_then(|p| p.file_name()).is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case("rels")) {
            continue;
        }
        let key = m.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        let text = fs::read_to_string(&f).unwrap_or_default();
        let fns = parse_text_functions(&text);
        if !fns.is_empty() {
            r.modules.insert(key, fns);
        }
    }
    if r.modules.is_empty() {
        return Err(format!("no REL symbols (rels\\<module>\\symbols.txt) under {}", dir.display()));
    }
    Ok(r)
}

/// `.text` functions of a decomp-toolkit symbols.txt, by offset.
pub fn parse_text_functions(text: &str) -> Vec<RefFn> {
    let mut out = Vec::new();
    for l in text.lines() {
        let Some((name, rest)) = l.split_once(" = ") else { continue };
        if !rest.contains("type:function") {
            continue;
        }
        let Some(loc) = rest.split(';').next() else { continue };
        let Some(off) = loc.trim().strip_prefix(".text:0x") else { continue };
        let Ok(off) = u32::from_str_radix(off, 16) else { continue };
        let Some(size) = rest.split("size:0x").nth(1).and_then(|s| u32::from_str_radix(s.split_whitespace().next().unwrap_or(""), 16).ok())
        else {
            continue;
        };
        if size >= 4 && off & 3 == 0 {
            out.push(RefFn { off, size, name: name.trim().to_string() });
        }
    }
    out.sort_by_key(|f| f.off);
    out
}

fn ends_code(w: u32) -> bool {
    w == 0x4E80_0020 || w == 0x4E80_0420 || w == 0x4C00_0064 || (w >> 26 == 18 && w & 1 == 0)
}

/// Placed reference functions: (offset in this module's section, size, name),
/// for every reference function that fits; None when the module doesn't match.
pub fn align(code: &[u8], fns: &[RefFn], starts: &[u32]) -> Option<Vec<(u32, u32, String)>> {
    let word = |o: i64| -> Option<u32> {
        let o = usize::try_from(o).ok()?;
        code.get(o..o + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    };
    let fits = |f: &RefFn, d: i64| -> bool {
        let o = f.off as i64 + d;
        if o < 0 || o + f.size as i64 > code.len() as i64 {
            return false;
        }
        let start_ok = o == 0 || word(o - 4).is_some_and(|p| ends_code(p) || p == 0 || p == 0x6000_0000);
        start_ok && word(o + f.size as i64 - 4).is_some_and(ends_code)
    };
    let run = |i: usize, d: i64| (i..(i + 3).min(fns.len())).all(|j| fits(&fns[j], d));
    let mut delta: i64 = 0;
    let mut out = Vec::new();
    for (i, f) in fns.iter().enumerate() {
        if !run(i, delta) {
            let mut cands: Vec<i64> = starts
                .iter()
                .map(|&s| s as i64 - f.off as i64)
                .filter(|d| (d - delta).abs() < 0x4000)
                .chain((-64..=64).map(|k| delta + 4 * k))
                .collect();
            cands.sort_by_key(|d| ((d - delta).abs(), *d));
            cands.dedup();
            match cands.into_iter().find(|&d| run(i, d)) {
                Some(d) => delta = d,
                // No delta fits a run from here: keep this one where it is
                // if it fits there on its own.
                None if fits(f, delta) => {}
                None => continue,
            }
        }
        out.push(((f.off as i64 + delta) as u32, f.size, f.name.clone()));
    }
    (out.len() * 2 >= fns.len()).then_some(out)
}

// --------------------------------------------------------------- main.dol --

/// Functions of a decomp's main symbols.txt (absolute addresses), by section
/// name (".init", ".text", ...).
fn parse_main_functions(text: &str) -> HashMap<String, Vec<RefFn>> {
    let mut out: HashMap<String, Vec<RefFn>> = HashMap::new();
    for l in text.lines() {
        let Some((name, rest)) = l.split_once(" = ") else { continue };
        if !rest.contains("type:function") {
            continue;
        }
        let Some((sec, addr)) = rest.split(';').next().and_then(|x| x.trim().split_once(":0x")) else { continue };
        let Ok(addr) = u32::from_str_radix(addr, 16) else { continue };
        let Some(size) = rest.split("size:0x").nth(1).and_then(|s| u32::from_str_radix(s.split_whitespace().next().unwrap_or(""), 16).ok())
        else {
            continue;
        };
        if size >= 4 && addr & 3 == 0 {
            out.entry(sec.to_string()).or_default().push(RefFn { off: addr, size, name: name.trim().to_string() });
        }
    }
    for v in out.values_mut() {
        v.sort_by_key(|f| f.off);
    }
    out
}

/// main.dol symbols files of a decomp (`config/<version>/symbols.txt`).
fn main_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir.join("config")).into_iter().flatten().flatten() {
        let p = e.path().join("symbols.txt");
        if p.is_file() {
            out.push(p);
        }
    }
    out.sort();
    out
}

/// Result of placing a decomp's main.dol names.
#[derive(Debug, Default)]
pub struct MainResult {
    pub renames: Vec<Rename>,
    /// Reference functions lined up with one of this game's (same size, in
    /// a run of equal sizes), with a real name.
    pub placed: usize,
    /// Names this game had that the reference calls something else, fixed
    /// (in a run of at least FIX_RUN equal sizes).
    pub fixed: usize,
    /// ... kept (a shorter run: not sure enough).
    pub conflicts: usize,
    /// Names left out because another function keeps that name.
    pub taken: usize,
    pub file: String,
}

/// Fewest functions of equal size in a row for a lined-up pair to count.
pub const MIN_RUN: usize = 3;
/// ... to replace a name this game already has.
pub const FIX_RUN: usize = 8;

/// Matching blocks (i, j, n) of two sequences: the longest common run first,
/// then recursively left and right of it (like Python's difflib).
pub fn matching_blocks(a: &[u32], b: &[u32]) -> Vec<(usize, usize, usize)> {
    let mut b2j: HashMap<u32, Vec<usize>> = HashMap::new();
    for (j, x) in b.iter().enumerate() {
        b2j.entry(*x).or_default().push(j);
    }
    let longest = |alo: usize, ahi: usize, blo: usize, bhi: usize| -> (usize, usize, usize) {
        let (mut bi, mut bj, mut bn) = (alo, blo, 0);
        let mut len: HashMap<usize, usize> = HashMap::new();
        for i in alo..ahi {
            let mut next: HashMap<usize, usize> = HashMap::new();
            if let Some(js) = b2j.get(&a[i]) {
                let start = js.partition_point(|&j| j < blo);
                for &j in &js[start..] {
                    if j >= bhi {
                        break;
                    }
                    let k = if j > 0 { len.get(&(j - 1)).copied().unwrap_or(0) } else { 0 } + 1;
                    next.insert(j, k);
                    if k > bn {
                        (bi, bj, bn) = (i + 1 - k, j + 1 - k, k);
                    }
                }
            }
            len = next;
        }
        (bi, bj, bn)
    };
    let mut out = Vec::new();
    let mut todo = vec![(0, a.len(), 0, b.len())];
    while let Some((alo, ahi, blo, bhi)) = todo.pop() {
        if alo >= ahi || blo >= bhi {
            continue;
        }
        let (i, j, n) = longest(alo, ahi, blo, bhi);
        if n == 0 {
            continue;
        }
        out.push((i, j, n));
        todo.push((alo, i, blo, j));
        todo.push((i + n, ahi, j + n, bhi));
    }
    out.sort_unstable();
    out
}

/// Real names from the decomp's main.dol symbols for this game's functions.
/// Both lists come from the same kind of analysis, so they are lined up by
/// their sequence of function sizes, per code section: a pair in a run of at
/// least MIN_RUN equal sizes is the same function. A generic name here takes
/// the reference's name; a different real name here is replaced only in a
/// run of at least FIX_RUN (and reported as "was ..."). A name is never given
/// to two functions.
pub fn main_renames(dir: &Path, label: &str, dol: &Dol, syms: &[Sym]) -> MainResult {
    let ranges = dol.text_ranges();
    let mut best = MainResult::default();
    for file in main_files(dir) {
        let Ok(text) = fs::read_to_string(&file) else { continue };
        let by_sec = parse_main_functions(&text);
        let mut r = MainResult { file: file.display().to_string(), ..Default::default() };
        // (our index, reference name, run length)
        let mut pairs: Vec<(usize, String, usize)> = Vec::new();
        for &(a, n) in &ranges {
            let sec = code_section(&ranges, a);
            let Some(rf) = by_sec.get(sec) else { continue };
            let ours: Vec<usize> = (0..syms.len()).filter(|&i| syms[i].addr >= a && syms[i].addr < a + n).collect();
            let mut ours = ours;
            ours.sort_by_key(|&i| syms[i].addr);
            let sa: Vec<u32> = rf.iter().map(|f| f.size).collect();
            let sb: Vec<u32> = ours.iter().map(|&i| syms[i].size).collect();
            for (i, j, len) in matching_blocks(&sa, &sb) {
                if len < MIN_RUN {
                    continue;
                }
                for k in 0..len {
                    let name = &rf[i + k].name;
                    if real(name) {
                        pairs.push((ours[j + k], clean(name), len));
                    }
                }
            }
        }
        r.placed = pairs.len();
        // Final names, then undo anything that would give a name twice.
        let mut fin: Vec<String> = syms.iter().map(|x| x.name.clone()).collect();
        let mut how: HashMap<usize, String> = HashMap::new();
        for (i, new, len) in &pairs {
            let old = &syms[*i].name;
            if old == new {
                continue;
            }
            if is_generic(old) {
                fin[*i] = new.clone();
                how.insert(*i, format!("reference {label}"));
            } else if *len >= FIX_RUN {
                fin[*i] = new.clone();
                how.insert(*i, format!("reference {label} (was {old}; {len} functions in a row line up)"));
            } else {
                r.conflicts += 1;
            }
        }
        loop {
            let mut count: HashMap<&str, usize> = HashMap::new();
            for n in &fin {
                *count.entry(n.as_str()).or_default() += 1;
            }
            let dup: Vec<usize> = how.keys().copied().filter(|&i| count.get(fin[i].as_str()).copied().unwrap_or(0) > 1).collect();
            if dup.is_empty() {
                break;
            }
            for i in dup {
                fin[i] = syms[i].name.clone();
                how.remove(&i);
                r.taken += 1;
            }
        }
        let mut idx: Vec<usize> = how.keys().copied().collect();
        idx.sort_by_key(|&i| syms[i].addr);
        for i in idx {
            if !is_generic(&syms[i].name) {
                r.fixed += 1;
            }
            r.renames.push(Rename { addr: syms[i].addr, old: syms[i].name.clone(), new: fin[i].clone(), how: how[&i].clone() });
        }
        if r.placed > best.placed {
            best = r;
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_be_bytes()).collect()
    }

    #[test]
    fn matching_blocks_like_difflib() {
        let a = [1, 2, 3, 4, 9, 5, 6, 7];
        let b = [1, 2, 3, 4, 8, 8, 5, 6, 7];
        assert_eq!(matching_blocks(&a, &b), vec![(0, 0, 4), (5, 6, 3)]);
    }

    #[test]
    fn parses_decomp_toolkit_functions() {
        let t = "fn_1_0 = .text:0x00000000; // type:function size:0x70\n\
                 ObjectSetup = .text:0x00000070; // type:function size:0x9C scope:global\n\
                 lbl_1_data_0 = .data:0x00000000; // type:object size:0x4\n";
        let f = parse_text_functions(t);
        assert_eq!(f.len(), 2);
        assert_eq!((f[1].off, f[1].size, f[1].name.as_str()), (0x70, 0x9C, "ObjectSetup"));
    }

    #[test]
    fn placement_follows_inserted_code() {
        const BLR: u32 = 0x4E80_0020;
        const ADD: u32 = 0x7C63_2214;
        // Reference: A (3 words), B (4), C (2), D (3). This module has an
        // extra 2-word function between A and B.
        let ours = code(&[ADD, ADD, BLR, ADD, BLR, ADD, ADD, ADD, BLR, ADD, BLR, ADD, ADD, BLR]);
        let fns: Vec<RefFn> = [(0, 12, "A"), (12, 16, "B"), (28, 8, "C"), (36, 12, "D")]
            .iter()
            .map(|&(off, size, n)| RefFn { off, size, name: n.into() })
            .collect();
        let p = align(&ours, &fns, &[0, 12, 20, 36, 44]).unwrap();
        let at: HashMap<&str, u32> = p.iter().map(|x| (x.2.as_str(), x.0)).collect();
        assert_eq!((at["A"], at["B"], at["C"], at["D"]), (0, 20, 36, 44));
    }
}
