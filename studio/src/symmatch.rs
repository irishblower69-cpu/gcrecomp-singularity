//! Symbol & function matching: give the recompiler real names for a game's
//! anonymous functions (`fn_8001A4B0`).
//!
//! * Importers: CodeWarrior / Dolphin `.map` files, Ghidra / IDA CSV exports
//!   and decomp-toolkit `symbols.txt`, all normalised to (address, size, name).
//! * Fingerprints: each function's PowerPC words with everything that moves
//!   between builds masked out (branch-and-link targets, SDA offsets via
//!   r2/r13, and the 16-bit halves of addresses built with `lis`), hashed with
//!   its size. Equal fingerprints in two DOLs are the same function.
//! * Matching: a fingerprint unique on both sides names the target function;
//!   names then spread along the call graph (a matched function calls the same
//!   functions, in the same order, as its reference).
//! * Signature databases: the studio ships one for the Dolphin SDK, MSL C
//!   library, TRK, PPC runtime and zlib (learned from a fully named game), and
//!   any named game can be learned into `<studio>\signatures\<ID>.sig`.
//!
//! Results are written into the game's `symbols.txt` (renaming only generic
//! `fn_` names; a backup is kept for Undo), which the recompiler reads, so the
//! generated Rust, native debuggers, and the runtime debug tools (call trace,
//! crash handler, indirect-jump trap) all show the same names.

use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

/// One function: start address, size in bytes, name.
#[derive(Clone, Debug, PartialEq)]
pub struct Sym {
    pub addr: u32,
    pub size: u32,
    pub name: String,
}

/// A name the matcher can replace.
pub fn is_generic(name: &str) -> bool {
    crate::debug::generic_name(name)
        || name.starts_with("fn_")
        || name.starts_with("func_")
        || name.starts_with("FUN_")
        || name.starts_with("sub_")
        || name.starts_with("zz_")
        || name.starts_with("lbl_")
}

// ------------------------------------------------------------- importers --

fn hex(s: &str) -> Option<u32> {
    let s = s.trim().trim_matches('"');
    let s = s.rsplit(':').next().unwrap_or(s); // "ram:80003100", ".text:0x8000..."
    let s = s.trim_start_matches("0x").trim_start_matches("0X");
    u32::from_str_radix(s, 16).ok()
}

/// decomp-toolkit `symbols.txt`: `name = .text:0x80003100; // type:function size:0x40 ...`.
pub fn parse_symbols_txt(text: &str) -> Vec<Sym> {
    let mut v = Vec::new();
    for l in text.lines() {
        let Some((name, rest)) = l.split_once(" = ") else { continue };
        if !rest.contains("type:function") {
            continue;
        }
        let Some(addr) = rest.split(';').next().and_then(hex) else { continue };
        let size = rest
            .split_whitespace()
            .find_map(|w| w.strip_prefix("size:"))
            .and_then(hex)
            .unwrap_or(0);
        v.push(Sym { addr, size, name: name.trim().to_string() });
    }
    v
}

/// CodeWarrior linker maps and Dolphin symbol maps (both list
/// `[offset] size address [align] name` under a `.text section layout`
/// heading; Dolphin's own export may omit the offset/align columns).
pub fn parse_map(text: &str) -> Vec<Sym> {
    let mut v: Vec<Sym> = crate::library::parse_cw_map(text)
        .into_iter()
        .map(|(addr, size, name)| Sym { addr, size, name })
        .collect();
    if !v.is_empty() {
        return v;
    }
    // Dolphin: "80003100 00000040 80003100 0 name" or "80003100 00000040 name".
    let mut code = true;
    for l in text.lines() {
        let t = l.trim();
        if let Some(sec) = t.strip_suffix(" section layout") {
            code = matches!(sec.trim(), ".text" | ".init");
            continue;
        }
        if !code || t.is_empty() || t.starts_with('#') {
            continue;
        }
        let w: Vec<&str> = t.split_whitespace().collect();
        let nums = w.iter().take_while(|x| u32::from_str_radix(x, 16).is_ok()).count();
        if nums < 2 || nums >= w.len() {
            continue;
        }
        let vals: Vec<u32> = w[..nums].iter().filter_map(|x| u32::from_str_radix(x, 16).ok()).collect();
        let (addr, size) = match nums {
            2 => (vals[0], vals[1]),
            _ => (vals.iter().copied().find(|a| *a >= 0x8000_0000).unwrap_or(vals[0]), vals[1]),
        };
        let name = w[nums..].join(" ");
        let name = name.split_whitespace().next().unwrap_or("").to_string();
        if addr >= 0x8000_0000 && size > 0 && !name.starts_with('.') && !name.starts_with('@') {
            v.push(Sym { addr, size, name });
        }
    }
    v
}

/// Ghidra ("Name","Location","Function Size", ...) or IDA ("Function name",
/// "Address"/"Start", "Length") CSV exports. Columns are found by header.
pub fn parse_csv(text: &str) -> Vec<Sym> {
    let split = |l: &str| -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut q = false;
        for c in l.chars() {
            match c {
                '"' => q = !q,
                ',' | '\t' if !q => out.push(std::mem::take(&mut cur)),
                _ => cur.push(c),
            }
        }
        out.push(cur);
        out.into_iter().map(|s| s.trim().to_string()).collect()
    };
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let Some(head) = lines.next() else { return Vec::new() };
    let h: Vec<String> = split(head).into_iter().map(|s| s.to_lowercase()).collect();
    let col = |keys: &[&str]| h.iter().position(|c| keys.iter().any(|k| c.contains(k)));
    let (Some(ni), Some(ai)) = (col(&["name"]), col(&["location", "address", "entry", "start"])) else {
        return Vec::new();
    };
    let si = col(&["size", "length"]);
    let ei = col(&["end"]);
    let mut v = Vec::new();
    for l in lines {
        let c = split(l);
        let (Some(name), Some(addr)) = (c.get(ni), c.get(ai).and_then(|a| hex(a))) else { continue };
        let size = si
            .and_then(|i| c.get(i))
            .and_then(|s| s.trim().parse::<u32>().ok().or_else(|| hex(s)))
            .or_else(|| ei.and_then(|i| c.get(i)).and_then(|e| hex(e)).map(|e| e.saturating_sub(addr) + 1))
            .unwrap_or(0);
        if addr >= 0x8000_0000 && !name.is_empty() {
            v.push(Sym { addr, size, name: name.clone() });
        }
    }
    v
}

/// Any supported symbol file, by content.
pub fn import_file(path: &Path) -> Result<(Vec<Sym>, &'static str), String> {
    let data = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let text = String::from_utf8_lossy(&data);
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    let (v, kind) = if text.contains(" = .text:") || text.contains(" = .init:") {
        (parse_symbols_txt(&text), "decomp-toolkit symbols.txt")
    } else if ext == "csv" || text.lines().next().is_some_and(|h| h.contains(',') && h.to_lowercase().contains("name")) {
        (parse_csv(&text), "Ghidra/IDA CSV")
    } else if text.contains("section layout") && text.contains("Starting") {
        (parse_map(&text), "CodeWarrior map")
    } else {
        (parse_map(&text), "Dolphin/CodeWarrior map")
    };
    if v.is_empty() {
        return Err(format!("no functions found in {} (supported: CodeWarrior/Dolphin .map, Ghidra/IDA .csv, symbols.txt)", path.display()));
    }
    Ok((v, kind))
}

// ------------------------------------------------------------------- DOL --

/// A DOL's code sections, for reading instructions by address.
pub struct Dol {
    data: Vec<u8>,
    /// (address, file offset, size) of the text sections.
    text: Vec<(u32, u32, u32)>,
}

impl Dol {
    pub fn load(path: &Path) -> Result<Dol, String> {
        let data = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        if data.len() < 0x100 {
            return Err("not a DOL".into());
        }
        let be = |o: usize| u32::from_be_bytes([data[o], data[o + 1], data[o + 2], data[o + 3]]);
        let text = (0..7)
            .map(|i| (be(0x48 + i * 4), be(i * 4), be(0x90 + i * 4)))
            .filter(|t| t.2 > 0)
            .collect();
        Ok(Dol { data, text })
    }

    pub fn word(&self, addr: u32) -> Option<u32> {
        let &(a, off, _) = self.text.iter().find(|(a, _, s)| addr >= *a && addr + 4 <= a + s)?;
        let o = (off + addr - a) as usize;
        self.data.get(o..o + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn in_text(&self, addr: u32) -> bool {
        self.text.iter().any(|(a, _, s)| addr >= *a && addr < a + s)
    }
}

// ---------------------------------------------------------- fingerprints --

/// A function's build-independent shape: masked-instruction hash + size, and
/// the addresses it calls (in order).
#[derive(Clone, Debug)]
pub struct Print {
    pub hash: u64,
    /// Opcodes only (registers and immediates dropped): same function from
    /// a slightly different compiler/SDK version.
    pub loose: u64,
    pub size: u32,
    pub calls: Vec<u32>,
}

/// Mask what changes between builds of the same source: `bl` targets, SDA
/// offsets (r2/r13 bases), and immediates combined with an address built by
/// `lis` (addi / ori / loads / stores through that register).
pub fn fingerprint(dol: &Dol, addr: u32, size: u32) -> Option<Print> {
    let n = (size / 4) as usize;
    if n < 3 || n > 0x4000 {
        return None;
    }
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut lh: u64 = 0xcbf2_9ce4_8422_2325;
    let mut hi = [false; 32]; // registers holding a lis-built address
    let mut calls = Vec::new();
    for i in 0..n {
        let pc = addr + 4 * i as u32;
        let w = dol.word(pc)?;
        let op = w >> 26;
        let rd = ((w >> 21) & 31) as usize;
        let ra = ((w >> 16) & 31) as usize;
        let masked = match op {
            // b / bl / ba / bla: keep only the opcode and AA/LK.
            18 => {
                if w & 1 != 0 {
                    let li = ((w & 0x03FF_FFFC) as i32) << 6 >> 6;
                    let t = if w & 2 != 0 { li as u32 } else { pc.wrapping_add(li as u32) };
                    calls.push(t);
                }
                w & 0xFC00_0003
            }
            // addis (lis when rA = 0): the upper half of an address.
            15 => {
                if ra == 0 {
                    hi[rd] = true;
                }
                w & 0xFFFF_0000
            }
            // addi: SDA (r2/r13) or the low half of a lis address.
            14 => {
                let addr_like = ra == 2 || ra == 13 || (ra != 0 && hi[ra]);
                hi[rd] = ra != 0 && hi[ra];
                if addr_like { w & 0xFFFF_0000 } else { w }
            }
            // ori: low half of a lis address (rS = rd field, rA = target).
            24 => {
                let s = rd;
                let addr_like = hi[s];
                hi[ra] = hi[s];
                if addr_like { w & 0xFFFF_0000 } else { w }
            }
            // Loads / stores (lwz..stfdu, lmw/stmw, psq_l/st): SDA or lis-based.
            32..=57 | 60 | 61 => {
                let addr_like = ra == 2 || ra == 13 || (ra != 0 && hi[ra]);
                // Integer loads (lwz/lbz/lhz/lha and update forms, lmw) replace rD.
                if matches!(op, 32..=35 | 40..=43 | 46) {
                    hi[rd] = false;
                }
                if addr_like { w & 0xFFFF_0000 } else { w }
            }
            _ => {
                // Anything else writing rD ends its address role (approximation:
                // integer ops write rD in bits 21-25; logical ops write rA).
                if op == 31 {
                    hi[ra] = false;
                    hi[rd] = false;
                } else if matches!(op, 7 | 8 | 10 | 11 | 12 | 13 | 20 | 21 | 23) {
                    hi[rd] = false;
                    hi[ra] = false;
                }
                w
            }
        };
        h ^= masked as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
        let xo = if matches!(op, 4 | 19 | 31 | 59 | 63) { (w >> 1) & 0x3FF } else { 0 };
        lh ^= ((op << 10) | xo) as u64;
        lh = lh.wrapping_mul(0x100_0000_01b3);
    }
    h ^= size as u64;
    h = h.wrapping_mul(0x100_0000_01b3);
    lh ^= size as u64;
    lh = lh.wrapping_mul(0x100_0000_01b3);
    Some(Print { hash: h, loose: lh, size, calls })
}

/// Sizes for a function list that has none: distance to the next function.
fn fill_sizes(v: &mut [Sym]) {
    v.sort_by_key(|s| s.addr);
    for i in 0..v.len() {
        if v[i].size == 0 {
            if let Some(n) = v.get(i + 1) {
                v[i].size = n.addr - v[i].addr;
            }
        }
    }
}

// ------------------------------------------------------------- signatures --

/// One reference function: fingerprint, name, and the names it calls.
#[derive(Clone, Debug)]
pub struct Sig {
    pub hash: u64,
    pub loose: u64,
    pub size: u32,
    pub name: String,
    pub calls: Vec<String>,
}

/// Fingerprints of every named function of a DOL (`keep` filters which).
pub fn learn(dol: &Dol, syms: &[Sym], keep: impl Fn(&Sym) -> bool) -> Vec<Sig> {
    let mut syms = syms.to_vec();
    fill_sizes(&mut syms);
    let names: HashMap<u32, &str> = syms.iter().map(|s| (s.addr, s.name.as_str())).collect();
    syms.iter()
        .filter(|s| !is_generic(&s.name) && keep(s))
        .filter_map(|s| {
            let p = fingerprint(dol, s.addr, s.size)?;
            Some(Sig {
                hash: p.hash,
                loose: p.loose,
                size: p.size,
                name: s.name.clone(),
                calls: p
                    .calls
                    .iter()
                    .map(|c| names.get(c).map(|n| n.to_string()).unwrap_or_else(|| "?".into()))
                    .collect(),
            })
        })
        .collect()
}

/// `.sig` text: `hash size name callee,callee,...` per line.
pub fn sigs_to_text(v: &[Sig], header: &str) -> String {
    let mut s = format!("# GCRecomp function signatures: {header}\n# hash loose size name calls\n");
    for x in v {
        s += &format!("{:016x} {:016x} {:x} {} {}\n", x.hash, x.loose, x.size, x.name, x.calls.join(","));
    }
    s
}

pub fn sigs_from_text(t: &str) -> Vec<Sig> {
    t.lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| {
            let mut p = l.split(' ');
            let hash = u64::from_str_radix(p.next()?, 16).ok()?;
            let loose = u64::from_str_radix(p.next()?, 16).ok()?;
            let size = u32::from_str_radix(p.next()?, 16).ok()?;
            let name = p.next()?.to_string();
            let calls = p.next().unwrap_or("").split(',').filter(|c| !c.is_empty()).map(String::from).collect();
            Some(Sig { hash, loose, size, name, calls })
        })
        .collect()
}

/// The built-in set: Dolphin SDK, MSL, TRK, PPC runtime, zlib.
pub const BUILTIN: &str = include_str!("../signatures/sdk.sig");

/// Built-in plus every `<studio>\signatures\*.sig`.
pub fn all_signatures(root: &Path) -> (Vec<Sig>, Vec<String>) {
    let mut v = sigs_from_text(BUILTIN);
    let mut from = vec![format!("built-in SDK ({} functions)", v.len())];
    if let Ok(rd) = fs::read_dir(root.join("signatures")) {
        for e in rd.flatten() {
            if e.path().extension().is_some_and(|x| x == "sig") {
                if let Ok(t) = fs::read_to_string(e.path()) {
                    let s = sigs_from_text(&t);
                    from.push(format!("{} ({} functions)", e.file_name().to_string_lossy(), s.len()));
                    v.extend(s);
                }
            }
        }
    }
    (v, from)
}

// --------------------------------------------------------------- matching --

/// One name the matcher gave.
#[derive(Clone, Debug)]
pub struct Rename {
    pub addr: u32,
    pub old: String,
    pub new: String,
    /// "fingerprint", "call graph", "map", ...
    pub how: String,
}

/// Name the target's generic functions from the signatures. `targets` is the
/// game's full function list (with sizes where known).
pub fn match_signatures(dol: &Dol, targets: &[Sym], sigs: &[Sig]) -> Vec<Rename> {
    let mut targets = targets.to_vec();
    fill_sizes(&mut targets);
    // Reference side: fingerprint -> the one name it stands for (drop ambiguous).
    let mut by_hash: HashMap<u64, Option<&Sig>> = HashMap::new();
    for s in sigs {
        by_hash
            .entry(s.hash)
            .and_modify(|e| {
                if e.is_some_and(|x| x.name != s.name) {
                    *e = None;
                }
            })
            .or_insert(Some(s));
    }
    let by_name: HashMap<&str, &Sig> = sigs.iter().map(|s| (s.name.as_str(), s)).collect();
    // Target side.
    let prints: HashMap<u32, Print> =
        targets.iter().filter_map(|t| fingerprint(dol, t.addr, t.size).map(|p| (t.addr, p))).collect();
    let mut count: HashMap<u64, u32> = HashMap::new();
    for p in prints.values() {
        *count.entry(p.hash).or_default() += 1;
    }
    let mut name_of: HashMap<u32, String> = targets.iter().map(|t| (t.addr, t.name.clone())).collect();
    let mut used: HashSet<String> = targets.iter().filter(|t| !is_generic(&t.name)).map(|t| t.name.clone()).collect();
    let mut out: Vec<Rename> = Vec::new();
    let give = |addr: u32, new: &str, how: &str, name_of: &mut HashMap<u32, String>, used: &mut HashSet<String>, out: &mut Vec<Rename>| -> bool {
        let Some(old) = name_of.get(&addr).cloned() else { return false };
        if !is_generic(&old) || used.contains(new) || is_generic(new) || new == "?" {
            return false;
        }
        used.insert(new.to_string());
        name_of.insert(addr, new.to_string());
        out.push(Rename { addr, old, new: new.to_string(), how: how.into() });
        true
    };
    // 1. Unique fingerprints.
    let mut matched: Vec<(u32, &Sig)> = Vec::new();
    let mut addrs: Vec<u32> = prints.keys().copied().collect();
    addrs.sort();
    for a in &addrs {
        let p = &prints[a];
        if count[&p.hash] != 1 {
            continue;
        }
        if let Some(Some(s)) = by_hash.get(&p.hash) {
            let name = name_of[a].clone();
            if !is_generic(&name) {
                if name == s.name {
                    matched.push((*a, s));
                }
                continue;
            }
            if give(*a, &s.name, "fingerprint", &mut name_of, &mut used, &mut out) {
                matched.push((*a, s));
            }
        }
    }
    // 1b. Loose fingerprints (opcodes only) for what is left: unique on both
    // sides and big enough not to be a coincidence.
    let mut lref: HashMap<u64, Option<&Sig>> = HashMap::new();
    for s in sigs.iter().filter(|s| s.size >= 48) {
        lref.entry(s.loose)
            .and_modify(|e| {
                if e.is_some_and(|x| x.name != s.name) {
                    *e = None;
                }
            })
            .or_insert(Some(s));
    }
    let mut lcount: HashMap<u64, u32> = HashMap::new();
    for p in prints.values() {
        *lcount.entry(p.loose).or_default() += 1;
    }
    for a in &addrs {
        let p = &prints[a];
        if p.size < 48 || lcount[&p.loose] != 1 || !is_generic(&name_of[a]) {
            continue;
        }
        if let Some(Some(s)) = lref.get(&p.loose) {
            if give(*a, &s.name, "loose fingerprint", &mut name_of, &mut used, &mut out) {
                matched.push((*a, s));
            }
        }
    }
    // Already-named target functions anchor the call graph too.
    for (a, n) in name_of.clone() {
        if let (false, Some(s)) = (is_generic(&n), by_name.get(n.as_str())) {
            if prints.get(&a).is_some_and(|p| p.hash == s.hash || p.loose == s.loose) && !matched.iter().any(|m| m.0 == a) {
                matched.push((a, s));
            }
        }
    }
    // 2. Call graph: same shape => same callees in the same order.
    let mut i = 0;
    while i < matched.len() {
        let (a, s) = matched[i];
        i += 1;
        let Some(p) = prints.get(&a) else { continue };
        if p.calls.len() != s.calls.len() {
            continue;
        }
        for (t, n) in p.calls.iter().zip(&s.calls) {
            if give(*t, n, "call graph", &mut name_of, &mut used, &mut out) {
                if let Some(ns) = by_name.get(n.as_str()) {
                    if prints.get(t).is_some_and(|tp| tp.hash == ns.hash || tp.loose == ns.loose) {
                        matched.push((*t, ns));
                    }
                }
            }
        }
    }
    out
}

/// Names straight from an imported list: exact address matches.
pub fn match_imported(targets: &[Sym], imported: &[Sym]) -> Vec<Rename> {
    let by_addr: BTreeMap<u32, &Sym> = imported.iter().map(|s| (s.addr, s)).collect();
    let mut used: HashSet<String> = targets.iter().filter(|t| !is_generic(&t.name)).map(|t| t.name.clone()).collect();
    let mut out = Vec::new();
    for t in targets {
        if let Some(s) = by_addr.get(&t.addr) {
            if is_generic(&t.name) && !is_generic(&s.name) && !used.contains(&s.name) {
                used.insert(s.name.clone());
                out.push(Rename { addr: t.addr, old: t.name.clone(), new: s.name.clone(), how: "imported".into() });
            }
        }
    }
    out
}

// ------------------------------------------------------------ symbols.txt --

/// Characters the recompiler and the linker accept in a name.
fn clean(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_graphic() && !"=;/".contains(c) { c } else { '_' }).collect()
}

/// Apply renames to the game's symbols.txt (backup first). Returns the backup path.
pub fn apply(symbols: &Path, renames: &[Rename]) -> Result<PathBuf, String> {
    let text = fs::read_to_string(symbols).map_err(|e| format!("{}: {e}", symbols.display()))?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let bak = symbols.with_file_name(format!("symbols.txt.bak-{stamp}"));
    fs::write(&bak, &text).map_err(|e| e.to_string())?;
    let by_addr: HashMap<u32, &Rename> = renames.iter().map(|r| (r.addr, r)).collect();
    let mut out = String::with_capacity(text.len());
    for l in text.lines() {
        let mut line = l.to_string();
        if let Some((name, rest)) = l.split_once(" = ") {
            if rest.contains("type:function") {
                if let Some(r) = rest.split(';').next().and_then(hex).and_then(|a| by_addr.get(&a)) {
                    if name.trim() == r.old {
                        line = format!("{} = {rest}", clean(&r.new));
                    }
                }
            }
        }
        out += &line;
        out.push('\n');
    }
    fs::write(symbols, out).map_err(|e| e.to_string())?;
    // Report next to it (also what Undo shows).
    let report: Vec<Value> = renames
        .iter()
        .map(|r| json!({ "addr": format!("{:08X}", r.addr), "old": r.old, "new": r.new, "how": r.how }))
        .collect();
    let _ = fs::write(
        symbols.with_file_name("symbols-matched.json"),
        serde_json::to_string_pretty(&json!({ "backup": bak.display().to_string(), "renamed": report })).unwrap_or_default(),
    );
    Ok(bak)
}

/// Put the newest backup back.
pub fn undo(symbols: &Path) -> Result<PathBuf, String> {
    let dir = symbols.parent().ok_or("no folder")?;
    let mut baks: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("symbols.txt.bak-")))
        .collect();
    baks.sort();
    let b = baks.pop().ok_or("no backup to restore")?;
    fs::copy(&b, symbols).map_err(|e| e.to_string())?;
    fs::remove_file(&b).map_err(|e| e.to_string())?;
    let _ = fs::remove_file(symbols.with_file_name("symbols-matched.json"));
    Ok(b)
}

// ------------------------------------------------------------- operations --

use crate::library::Game;

fn game_syms(g: &Game) -> Result<(Dol, Vec<Sym>, PathBuf), String> {
    let sym = g.dir.join("symbols.txt");
    let text = fs::read_to_string(&sym)
        .map_err(|_| format!("{} has no symbols.txt yet: run Decompile first (it finds the function boundaries)", g.id))?;
    let dol = Dol::load(&g.dol())?;
    Ok((dol, parse_symbols_txt(&text), sym))
}

/// Summary line for one match run.
fn summary(renames: &[Rename]) -> String {
    let mut by: BTreeMap<&str, usize> = BTreeMap::new();
    for r in renames {
        *by.entry(r.how.as_str()).or_default() += 1;
    }
    by.iter().map(|(k, v)| format!("{v} by {k}")).collect::<Vec<_>>().join(", ")
}

/// Match from the signature databases (`dry`: report only).
pub fn run_signatures(root: &Path, g: &Game, dry: bool) -> Result<(Vec<Rename>, String), String> {
    let (dol, syms, path) = game_syms(g)?;
    let (sigs, from) = all_signatures(root);
    let r = match_signatures(&dol, &syms, &sigs);
    let before = syms.iter().filter(|s| !is_generic(&s.name)).count();
    let mut msg = format!(
        "{}: {} functions, {before} named before. Signatures: {}. Matched {} ({}).",
        g.id,
        syms.len(),
        from.join(", "),
        r.len(),
        summary(&r)
    );
    if !dry && !r.is_empty() {
        let bak = apply(&path, &r)?;
        msg += &format!(" Written to symbols.txt (backup {}). Recompile to use the names.", bak.display());
    }
    Ok((r, msg))
}

/// Match from another game (e.g. another region or revision, or a game on the
/// same engine) that has names.
pub fn run_reference(g: &Game, reference: &Game, dry: bool) -> Result<(Vec<Rename>, String), String> {
    let (dol, syms, path) = game_syms(g)?;
    let (rdol, rsyms, _) = game_syms(reference)?;
    let sigs = learn(&rdol, &rsyms, |_| true);
    let r = match_signatures(&dol, &syms, &sigs);
    let mut msg = format!("{} from {}: matched {} ({}).", g.id, reference.id, r.len(), summary(&r));
    if !dry && !r.is_empty() {
        let bak = apply(&path, &r)?;
        msg += &format!(" Written to symbols.txt (backup {}). Recompile to use the names.", bak.display());
    }
    Ok((r, msg))
}

/// Names from a map / CSV / symbols file for this exact DOL (by address).
pub fn run_import(g: &Game, file: &Path, dry: bool) -> Result<(Vec<Rename>, String), String> {
    let (dol, syms, path) = game_syms(g)?;
    let (imp, kind) = import_file(file)?;
    let in_code = imp.iter().filter(|s| dol.in_text(s.addr)).count();
    if in_code * 100 < imp.len() * 90 {
        return Err(format!(
            "{} ({kind}, {} functions) doesn't describe this DOL: only {in_code} addresses are in its code. For another build, use 'Match from another game'.",
            file.display(),
            imp.len()
        ));
    }
    let r = match_imported(&syms, &imp);
    let mut msg = format!("{} from {} ({kind}, {} functions): {} names.", g.id, file.display(), imp.len(), r.len());
    if !dry && !r.is_empty() {
        let bak = apply(&path, &r)?;
        msg += &format!(" Written to symbols.txt (backup {}). Recompile to use the names.", bak.display());
    }
    Ok((r, msg))
}

/// Learn this game's named functions into `<studio>\signatures\<ID>.sig`.
pub fn run_learn(root: &Path, g: &Game) -> Result<String, String> {
    let (dol, syms, _) = game_syms(g)?;
    let sigs = learn(&dol, &syms, |_| true);
    let dir = root.join("signatures");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let p = dir.join(format!("{}.sig", g.id));
    fs::write(&p, sigs_to_text(&sigs, &format!("{} {}", g.id, g.title))).map_err(|e| e.to_string())?;
    Ok(format!("Learned {} named functions of {} into {}", sigs.len(), g.id, p.display()))
}

/// Units of splits.txt that are libraries, not game code.
pub fn library_ranges(splits: &str) -> Vec<(u32, u32)> {
    let lib = ["dolphin/", "MSL", "TRK", "Runtime", "zlib", "musyx", "amcstubs", "odemuexi", "odenotstub", "libc", "sdk/"];
    let mut out = Vec::new();
    let mut is_lib = false;
    for l in splits.lines() {
        if !l.starts_with(char::is_whitespace) && l.trim_end().ends_with(':') {
            is_lib = lib.iter().any(|p| l.starts_with(p));
            continue;
        }
        if is_lib && l.trim_start().starts_with(".text") || is_lib && l.trim_start().starts_with(".init") {
            let get = |k: &str| l.split_whitespace().find_map(|w| w.strip_prefix(k)).and_then(hex);
            if let (Some(s), Some(e)) = (get("start:"), get("end:")) {
                out.push((s, e));
            }
        }
    }
    out
}

/// Build the shipped SDK signature file from a fully named game.
pub fn build_builtin(g: &Game, out: &Path) -> Result<String, String> {
    let (dol, syms, _) = game_syms(g)?;
    let splits = fs::read_to_string(g.dir.join("splits.txt")).map_err(|e| e.to_string())?;
    let ranges = library_ranges(&splits);
    let sigs = learn(&dol, &syms, |s| ranges.iter().any(|(a, b)| s.addr >= *a && s.addr < *b));
    fs::write(out, sigs_to_text(&sigs, &format!("Dolphin SDK, MSL, TRK, runtime, zlib (learned from {})", g.id)))
        .map_err(|e| e.to_string())?;
    Ok(format!("{} library functions from {}", sigs.len(), g.id))
}

pub fn renames_json(r: &[Rename], limit: usize) -> Value {
    json!(r
        .iter()
        .take(limit)
        .map(|r| json!({ "addr": format!("{:08X}", r.addr), "old": r.old, "new": r.new, "how": r.how }))
        .collect::<Vec<_>>())
}

/// `debug <ID> symbols ...` (JSON out).
pub fn cli(root: &Path, games: &[Game], g: &Game, rest: &[&str]) -> i32 {
    let out = |v: Value| println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
    let dry = rest.iter().any(|r| *r == "dry");
    let kv = |k: &str| rest.iter().find_map(|r| r.strip_prefix(&format!("{k}=")[..]).map(str::to_string));
    let res: Result<(Vec<Rename>, String), String> = match rest.first().copied().unwrap_or("status") {
        "status" => {
            return match game_syms(g) {
                Ok((_, syms, _)) => {
                    let named = syms.iter().filter(|s| !is_generic(&s.name)).count();
                    let (sigs, from) = all_signatures(root);
                    out(json!({ "functions": syms.len(), "named": named, "generic": syms.len() - named,
                        "signatures": sigs.len(), "signature_sets": from }));
                    0
                }
                Err(e) => {
                    out(json!({ "ok": false, "error": e }));
                    1
                }
            }
        }
        "match" => match kv("from") {
            Some(id) => match games.iter().find(|x| x.id.eq_ignore_ascii_case(&id)) {
                Some(r) => run_reference(g, r, dry),
                None => Err(format!("{id} is not in the library")),
            },
            None => run_signatures(root, g, dry),
        },
        "import" => match rest.get(1) {
            Some(f) => run_import(g, Path::new(f), dry),
            None => Err("give a .map, .csv or symbols.txt path".into()),
        },
        "learn" => run_learn(root, g).map(|m| (Vec::new(), m)),
        "undo" => undo(&g.dir.join("symbols.txt")).map(|b| (Vec::new(), format!("Restored {}", b.display()))),
        "buildsdk" => match rest.get(1) {
            Some(f) => build_builtin(g, Path::new(f)).map(|m| (Vec::new(), m)),
            None => Err("give the output .sig path".into()),
        },
        other => Err(format!("unknown symbols command {other}: status, match [from=<ID>] [dry], import <file> [dry], learn, undo")),
    };
    match res {
        Ok((r, msg)) => {
            out(json!({ "ok": true, "message": msg, "count": r.len(), "renamed": renames_json(&r, 300) }));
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
    fn parses_formats() {
        let s = parse_symbols_txt("OSInit = .text:0x800F0000; // type:function size:0x40 scope:global\nx = .data:0x80200000; // type:object");
        assert_eq!(s, vec![Sym { addr: 0x800F0000, size: 0x40, name: "OSInit".into() }]);
        let d = parse_map(".text section layout\n80003100 00000040 80003100 0 __check_pad3\n");
        assert_eq!(d[0].name, "__check_pad3");
        assert_eq!(d[0].size, 0x40);
        let c = parse_csv("\"Name\",\"Location\",\"Function Size\"\n\"OSReport\",\"ram:80100000\",\"64\"\n");
        assert_eq!(c[0], Sym { addr: 0x80100000, size: 64, name: "OSReport".into() });
        let i = parse_csv("Function name,Address,Length\nmain,0x80005000,0x20\n");
        assert_eq!(i[0].size, 0x20);
    }

    #[test]
    fn builtin_signatures_load() {
        assert!(sigs_from_text(BUILTIN).len() > 500);
    }
}
