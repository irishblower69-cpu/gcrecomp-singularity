//! Dolphin-compatible symbol mapping, written for GCRecomp from the formats
//! and behaviour of Dolphin's "Generate Symbols From" / "Signature Database"
//! tools (no Dolphin code is included; Dolphin is GPL-2.0-or-later):
//!
//! * The opcode-only function checksum Dolphin keys its signature databases
//!   on (rotate-left 17, xor the opcode bits of each instruction).
//! * Signature files: `.dsy` (binary, Dolphin's `totaldb.dsy`), `.csv`
//!   (tab separated, hex) and `.mega` (code words with `........` wildcards).
//! * Dolphin's function finder: every `bl` target, the exception vectors and
//!   functions chained after each return, each running to the `blr`/`rfi`
//!   past its farthest internal conditional branch.
//! * Export: a Dolphin symbol map (`.map`, Dolphin > Symbols > Load Other Map
//!   File) and a `.dsy` of the game's named functions, so Dolphin's debugger
//!   shows the same names as the recompiled game.

use crate::library::Game;
use crate::symmatch::{is_generic, parse_symbols_txt, Dol, Rename, Sym};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Where Dolphin keeps its signature database.
pub const TOTALDB_URL: &str = "https://raw.githubusercontent.com/dolphin-emu/dolphin/master/Data/Sys/totaldb.dsy";

// --------------------------------------------------------------- checksum --

/// The opcode bits of one instruction Dolphin's checksum uses.
fn opcode_bits(w: u32) -> u32 {
    let op = w & 0xFC00_0000;
    let primary = op >> 26;
    let (mut op2, mut op3) = (0, 0);
    match primary {
        4 => {
            op2 = w & 0x3F;
            if matches!(op2, 0 | 8 | 16 | 21 | 22) {
                op3 = w & 0x7C0;
            }
        }
        7 | 8 | 10..=15 => op2 = w & 0x03FF_0000,
        19 | 31 | 63 => op2 = w & 0x7FF,
        59 => {
            op2 = w & 0x3F;
            if op2 < 16 {
                op3 = w & 0x7C0;
            }
        }
        32..=55 => op2 = w & 0x03FF_0000,
        _ => {}
    }
    op | op2 | op3
}

/// Dolphin's checksum of the instructions from `start` to `last` (inclusive).
pub fn checksum(dol: &Dol, start: u32, last: u32) -> Option<u32> {
    let mut sum: u32 = 0;
    let mut a = start;
    while a <= last {
        sum = sum.rotate_left(17) ^ opcode_bits(dol.word(a)?);
        a += 4;
    }
    Some(sum)
}

// --------------------------------------------------------- function finder --

/// Primary opcodes that are not Gekko instructions.
fn valid(w: u32) -> bool {
    w != 0 && !matches!(w >> 26, 0 | 1 | 2 | 5 | 6 | 9 | 22 | 30 | 58 | 62)
}

fn branch_target(pc: u32, w: u32) -> Option<u32> {
    match w >> 26 {
        16 => {
            let bd = ((w & 0xFFFC) as i16) as i32 as u32;
            Some(if w & 2 != 0 { bd } else { pc.wrapping_add(bd) })
        }
        18 => {
            let li = (((w & 0x03FF_FFFC) << 6) as i32 >> 6) as u32;
            Some(if w & 2 != 0 { li } else { pc.wrapping_add(li) })
        }
        _ => None,
    }
}

/// One function the way Dolphin analyses it: size and checksum. `max_size`
/// (0 = none) cuts it, as Dolphin does for a symbol of known size.
pub fn analyze(dol: &Dol, start: u32, max_size: u32) -> Option<(u32, u32)> {
    let mut farthest = 0u32;
    let mut size = 0u32;
    let mut a = start;
    loop {
        size += 4;
        if size > 0x40000 {
            return None;
        }
        if max_size != 0 && size > max_size {
            return Some((size - 4, checksum(dol, start, a - 4)?));
        }
        let w = dol.word(a)?;
        if !valid(w) {
            return None;
        }
        if (w == 0x4E80_0020 || w == 0x4C00_0064) && farthest <= a {
            return Some((size, checksum(dol, start, a)?));
        }
        if let Some(t) = branch_target(a, w) {
            let external = t < start || (max_size != 0 && t >= start + max_size);
            if w & 1 == 0 && !external && w >> 26 == 16 {
                farthest = farthest.max(t);
            }
        }
        a += 4;
    }
}

/// Dolphin's function finder over the DOL's code: `bl` targets, the
/// exception vectors and the entry point, then functions that follow each
/// return (after nop / zero padding up to 16-byte alignment).
pub fn find_functions(dol: &Dol, entry: u32) -> Vec<Sym> {
    let mut starts: Vec<u32> = Vec::new();
    for &(base, _, size) in &dol.text {
        let mut a = base;
        while a < base + size {
            if let Some(w) = dol.word(a) {
                if w >> 26 == 18 && w & 1 != 0 {
                    if let Some(t) = branch_target(a, w) {
                        if dol.in_text(t) {
                            starts.push(t);
                        }
                    }
                }
            }
            a += 4;
        }
    }
    for v in [0x100u32, 0x200, 0x300, 0x400, 0x500, 0x600, 0x700, 0x800, 0x900, 0xC00, 0xD00, 0xE00, 0xF00, 0x1300, 0x1400, 0x1700] {
        if dol.in_text(0x8000_0000 | v) {
            starts.push(0x8000_0000 | v);
        }
    }
    if dol.in_text(entry) {
        starts.push(entry);
    }
    let mut found: BTreeMap<u32, u32> = BTreeMap::new();
    let mut queue: Vec<u32> = starts;
    let mut seen: HashSet<u32> = HashSet::new();
    while let Some(s) = queue.pop() {
        if !seen.insert(s) {
            continue;
        }
        let Some((size, _)) = analyze(dol, s, 0) else { continue };
        found.insert(s, size);
        // Chain: the next function right after this one's return.
        let mut n = s + size;
        while n & 0xF != 0 && matches!(dol.word(n), Some(0) | Some(0x6000_0000)) {
            n += 4;
        }
        if dol.word(n).is_some_and(valid) && !found.contains_key(&n) {
            queue.push(n);
        }
    }
    found
        .into_iter()
        .map(|(addr, size)| Sym { addr, size, name: format!("fn_{addr:08X}") })
        .collect()
}

// --------------------------------------------------------- signature files --

/// A Dolphin signature database entry (checksum signatures).
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub checksum: u32,
    pub size: u32,
    pub name: String,
}

/// A `.mega` signature: code words (0 = `........` wildcard) and a name.
#[derive(Clone, Debug)]
pub struct Mega {
    pub code: Vec<u32>,
    pub name: String,
}

/// One loaded signature file.
pub enum Db {
    Hash(Vec<Entry>),
    Mega(Vec<Mega>),
}

/// `.dsy`: u32 count, then count records of (u32 checksum, u32 size,
/// char name[128]), little-endian as Dolphin writes them on PCs.
pub fn parse_dsy(b: &[u8]) -> Vec<Entry> {
    let le = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
    if b.len() < 4 {
        return Vec::new();
    }
    let n = le(0) as usize;
    let mut v = Vec::with_capacity(n.min(b.len() / 136));
    for i in 0..n {
        let o = 4 + i * 136;
        if o + 136 > b.len() {
            break;
        }
        let raw = &b[o + 8..o + 136];
        let end = raw.iter().position(|&c| c == 0).unwrap_or(127).min(127);
        v.push(Entry { checksum: le(o), size: le(o + 4), name: String::from_utf8_lossy(&raw[..end]).into_owned() });
    }
    v
}

pub fn write_dsy(v: &[Entry]) -> Vec<u8> {
    // One record per checksum (Dolphin's database is a map), in checksum order.
    let mut m: BTreeMap<u32, &Entry> = BTreeMap::new();
    for e in v {
        m.entry(e.checksum).or_insert(e);
    }
    let mut out = (m.len() as u32).to_le_bytes().to_vec();
    for e in m.values() {
        out.extend_from_slice(&e.checksum.to_le_bytes());
        out.extend_from_slice(&e.size.to_le_bytes());
        let mut name = [0u8; 128];
        let b = e.name.as_bytes();
        name[..b.len().min(127)].copy_from_slice(&b[..b.len().min(127)]);
        out.extend_from_slice(&name);
    }
    out
}

/// `.csv`: `checksum<TAB>size<TAB>symbol<TAB>[object location<TAB>]object name`, hex.
pub fn parse_csv(t: &str) -> Vec<Entry> {
    t.lines()
        .filter_map(|l| {
            let mut f = l.split('\t');
            let mut first = f.next()?.split_whitespace();
            let checksum = u32::from_str_radix(first.next()?, 16).ok()?;
            let size_s = match first.next() {
                Some(s) => s.to_string(),
                None => f.next()?.trim().to_string(),
            };
            let size = u32::from_str_radix(size_s.trim(), 16).ok()?;
            // Dolphin writes an empty field after the size.
            let name = f.find(|x| !x.trim().is_empty())?.trim().to_string();
            Some(Entry { checksum, size, name })
        })
        .collect()
}

pub fn write_csv(v: &[Entry], object: &str) -> String {
    v.iter().map(|e| format!("{:08x}\t{:08x}\t{}\t\t{object}\n", e.checksum, e.size, e.name)).collect()
}

/// `.mega`: `<code> <unused> <name> [^<offset> <ref name> ...]`, the code a run
/// of 8-hex-digit words with `........` as a wildcard.
pub fn parse_mega(t: &str) -> Vec<Mega> {
    let mut v = Vec::new();
    for l in t.lines() {
        let mut it = l.split_whitespace();
        let Some(code_s) = it.next() else { continue };
        if code_s.is_empty() || code_s.len() % 8 != 0 {
            continue;
        }
        let mut code = Vec::new();
        let mut ok = true;
        for c in code_s.as_bytes().chunks(8) {
            let c = std::str::from_utf8(c).unwrap_or("");
            if c == "........" {
                code.push(0);
            } else {
                match u32::from_str_radix(c, 16) {
                    Ok(w) if w != 0 => code.push(w),
                    _ => ok = false,
                }
            }
        }
        if !ok || it.next().is_none() {
            continue;
        }
        let rest: Vec<&str> = it.collect();
        let rest = rest.join(" ");
        let name = rest.split(" ^").next().unwrap_or("").trim().to_string();
        let name = name.strip_prefix('^').map(|_| String::new()).unwrap_or(name);
        if !name.is_empty() {
            v.push(Mega { code, name });
        }
    }
    v
}

/// Any Dolphin signature file, by extension as Dolphin picks it.
pub fn load(path: &Path) -> Result<Db, String> {
    let b = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let n = path.to_string_lossy().to_lowercase();
    Ok(if n.ends_with(".csv") {
        Db::Hash(parse_csv(&String::from_utf8_lossy(&b)))
    } else if n.ends_with(".mega") {
        Db::Mega(parse_mega(&String::from_utf8_lossy(&b)))
    } else {
        Db::Hash(parse_dsy(&b))
    })
}

/// Every Dolphin signature file in `<studio>\signatures` (.dsy .mega, and
/// .csv files that parse as Dolphin's).
pub fn databases(root: &Path) -> Vec<(PathBuf, Db)> {
    let mut v = Vec::new();
    if let Ok(rd) = fs::read_dir(root.join("signatures")) {
        let mut paths: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        paths.sort();
        for p in paths {
            let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
            if matches!(ext.as_str(), "dsy" | "mega" | "csv") {
                if let Ok(db) = load(&p) {
                    let n = match &db {
                        Db::Hash(h) => h.len(),
                        Db::Mega(m) => m.len(),
                    };
                    if n > 0 {
                        v.push((p, db));
                    }
                }
            }
        }
    }
    v
}

// --------------------------------------------------------------- matching --

/// Name generic functions from Dolphin signature databases. Hash entries
/// match by checksum over the function as Dolphin analyses it (cut at the
/// known size), with the same size, at least 16 instructions and a checksum
/// unique in the game; `.mega` entries match code word by word.
pub fn match_dbs(dol: &Dol, targets: &[Sym], dbs: &[(PathBuf, Db)]) -> Vec<Rename> {
    let mut hashes: HashMap<u32, (u32, u32)> = HashMap::new(); // addr -> (checksum, size)
    let mut count: HashMap<u32, u32> = HashMap::new();
    for t in targets {
        if let Some((size, sum)) = analyze(dol, t.addr, t.size) {
            hashes.insert(t.addr, (sum, size));
            *count.entry(sum).or_default() += 1;
        }
    }
    let mut used: HashSet<String> = targets.iter().filter(|t| !is_generic(&t.name)).map(|t| t.name.clone()).collect();
    let mut out = Vec::new();
    let mut done: HashSet<u32> = HashSet::new();
    for (path, db) in dbs {
        let file = path.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default();
        match db {
            Db::Hash(entries) => {
                let mut by: HashMap<u32, &Entry> = HashMap::new();
                for e in entries {
                    by.insert(e.checksum, e); // last one wins, as in Dolphin
                }
                for t in targets {
                    if !is_generic(&t.name) || done.contains(&t.addr) {
                        continue;
                    }
                    let Some(&(sum, size)) = hashes.get(&t.addr) else { continue };
                    let Some(e) = by.get(&sum) else { continue };
                    let name = crate::symmatch::clean(e.name.split('\t').next().unwrap_or("").trim());
                    // The checksum keeps only opcodes, so short functions collide
                    // (Dolphin renames on any hit): require the same size, a
                    // checksum unique in this game, and 16+ instructions.
                    if e.size == size && size >= 64 && count[&sum] == 1 && !is_generic(&name) && !used.contains(&name) {
                        used.insert(name.clone());
                        done.insert(t.addr);
                        out.push(Rename { addr: t.addr, old: t.name.clone(), new: name, how: format!("Dolphin {file}") });
                    }
                }
            }
            Db::Mega(sigs) => {
                for t in targets {
                    if !is_generic(&t.name) || done.contains(&t.addr) || t.size == 0 {
                        continue;
                    }
                    let n = (t.size / 4) as usize;
                    let words: Option<Vec<u32>> = (0..n).map(|i| dol.word(t.addr + 4 * i as u32)).collect();
                    let Some(words) = words else { continue };
                    if let Some(s) = sigs.iter().find(|s| {
                        s.code.len() == n && s.code.iter().zip(&words).all(|(c, w)| *c == 0 || c == w)
                    }) {
                        let name = crate::symmatch::clean(s.name.split('\t').next().unwrap_or("").trim());
                        if !is_generic(&name) && !used.contains(&name) {
                            used.insert(name.clone());
                            done.insert(t.addr);
                            out.push(Rename { addr: t.addr, old: t.name.clone(), new: name, how: format!("Dolphin {file}") });
                        }
                    }
                }
            }
        }
    }
    out
}

// ------------------------------------------------------------------ export --

/// A Dolphin symbol map: `.text section layout` lines of
/// `address size address 0 name` (Dolphin > Symbols > Load Other Map File).
pub fn dolphin_map(syms: &[Sym]) -> String {
    let mut v: Vec<&Sym> = syms.iter().collect();
    v.sort_by_key(|s| s.addr);
    let mut s = String::from(".text section layout\n");
    for x in v {
        s += &format!("{:08x} {:08x} {:08x} 0 {}\n", x.addr, x.size, x.addr, x.name);
    }
    s
}

/// Checksum entries for the named functions (what Dolphin's "Create
/// Signature File" writes).
pub fn entries(dol: &Dol, syms: &[Sym]) -> Vec<Entry> {
    syms.iter()
        .filter(|s| !is_generic(&s.name) && !s.name.starts_with('.'))
        .filter_map(|s| {
            let (size, sum) = analyze(dol, s.addr, s.size)?;
            Some(Entry { checksum: sum, size, name: s.name.clone() })
        })
        .collect()
}

// -------------------------------------------------------------- operations --

fn load_game(g: &Game) -> Result<(Dol, Vec<Sym>, PathBuf), String> {
    let dol = Dol::load(&g.dol())?;
    let path = g.dir.join("symbols.txt");
    let syms = fs::read_to_string(&path).map(|t| parse_symbols_txt(&t)).unwrap_or_default();
    Ok((dol, syms, path))
}

fn entry_point(g: &Game) -> u32 {
    fs::read(g.dol())
        .ok()
        .filter(|b| b.len() >= 0xE4)
        .map(|b| u32::from_be_bytes([b[0xE0], b[0xE1], b[0xE2], b[0xE3]]))
        .unwrap_or(0)
}

/// Dolphin's "Generate Symbols From > Address": find functions with Dolphin's
/// method. With no symbols.txt, one is written from them; otherwise the
/// functions symbols.txt doesn't have are added.
pub fn run_scan(g: &Game, dry: bool) -> Result<String, String> {
    let (dol, syms, path) = load_game(g)?;
    let found = find_functions(&dol, entry_point(g));
    let have: Vec<(u32, u32)> = {
        let mut v: Vec<(u32, u32)> = syms.iter().map(|s| (s.addr, s.addr + s.size.max(4))).collect();
        v.sort();
        v
    };
    let inside = |a: u32| {
        let i = have.partition_point(|r| r.0 <= a);
        i > 0 && a < have[i - 1].1
    };
    let new: Vec<&Sym> = found.iter().filter(|f| !inside(f.addr)).collect();
    let mut msg = format!(
        "{}: Dolphin's function finder found {} functions; {} not in symbols.txt ({} functions there).",
        g.id,
        found.len(),
        new.len(),
        syms.len()
    );
    if !dry && !new.is_empty() {
        let mut text = fs::read_to_string(&path).unwrap_or_default();
        if !text.is_empty() {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            fs::write(path.with_file_name(format!("symbols.txt.bak-{stamp}")), &text).map_err(|e| e.to_string())?;
            if !text.ends_with('\n') {
                text.push('\n');
            }
        }
        for f in &new {
            text += &format!("{} = .text:0x{:08X}; // type:function size:0x{:X} scope:global\n", f.name, f.addr, f.size);
        }
        fs::write(&path, text).map_err(|e| e.to_string())?;
        if g.symbols.is_none() {
            crate::library::set_symbols(g, &path, "Dolphin function finder")?;
        }
        msg += " Added to symbols.txt.";
    }
    Ok(msg)
}

/// Name functions from the Dolphin signature databases in `<studio>\signatures`.
pub fn run_match(root: &Path, g: &Game, dry: bool) -> Result<(Vec<Rename>, String), String> {
    let (dol, syms, path) = load_game(g)?;
    if syms.is_empty() {
        return Err(format!("{} has no symbols.txt: run Generate symbols.txt or the Dolphin function finder first", g.id));
    }
    let dbs = databases(root);
    if dbs.is_empty() {
        return Err("No Dolphin signature files in <studio>\\signatures: press Get Dolphin's database (totaldb.dsy) or add .dsy/.csv/.mega files".into());
    }
    let r = match_dbs(&dol, &syms, &dbs);
    // Check against names the game already has: how often the database agrees.
    let (mut hit, mut same, mut same_size) = (0, 0, 0);
    for t in syms.iter().filter(|t| !is_generic(&t.name)) {
        let Some((size, sum)) = analyze(&dol, t.addr, t.size) else { continue };
        for (_, db) in &dbs {
            if let Db::Hash(h) = db {
                if let Some(e) = h.iter().rev().find(|e| e.checksum == sum) {
                    hit += 1;
                    let n = crate::symmatch::clean(e.name.split('\t').next().unwrap_or("").trim());
                    if n == t.name || n.starts_with(&format!("{}__", t.name)) || e.name.starts_with(&t.name) {
                        same += 1;
                        if e.size == size {
                            same_size += 1;
                        }
                    }
                    break;
                }
            }
        }
    }
    let names: Vec<String> = dbs
        .iter()
        .map(|(p, d)| {
            let n = match d {
                Db::Hash(h) => h.len(),
                Db::Mega(m) => m.len(),
            };
            format!("{} ({n})", p.file_name().unwrap_or_default().to_string_lossy())
        })
        .collect();
    let mut msg = format!(
        "{}: Dolphin signatures {}: matched {}. Check on already-named functions: {hit} found in the database, {same} with the same name ({same_size} same size too).",
        g.id,
        names.join(", "),
        r.len()
    );
    if !dry && !r.is_empty() {
        let bak = crate::symmatch::apply(&path, &r)?;
        msg += &format!(" Written to symbols.txt (backup {}). Recompile to use the names.", bak.display());
    }
    Ok((r, msg))
}

/// Download Dolphin's signature database into `<studio>\signatures\totaldb.dsy`.
pub fn get_totaldb(ctx: &crate::jobs::Ctx, root: &Path) -> Result<String, String> {
    let dir = root.join("signatures");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let dst = dir.join("totaldb.dsy");
    crate::tools::download(ctx, TOTALDB_URL, &dst)?;
    let n = parse_dsy(&fs::read(&dst).map_err(|e| e.to_string())?).len();
    if n == 0 {
        let _ = fs::remove_file(&dst);
        return Err("the downloaded totaldb.dsy has no entries".into());
    }
    Ok(format!("Dolphin's signature database: {n} functions in {}", dst.display()))
}

/// Write `<game>\dolphin\<ID>.map` and `<ID>.dsy` for Dolphin.
pub fn run_export(g: &Game) -> Result<String, String> {
    let (dol, syms, _) = load_game(g)?;
    let dir = g.dir.join("dolphin");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let map = dir.join(format!("{}.map", g.id));
    fs::write(&map, dolphin_map(&syms)).map_err(|e| e.to_string())?;
    let e = entries(&dol, &syms);
    let dsy = dir.join(format!("{}.dsy", g.id));
    fs::write(&dsy, write_dsy(&e)).map_err(|e| e.to_string())?;
    let csv = dir.join(format!("{}.csv", g.id));
    fs::write(&csv, write_csv(&e, &g.id)).map_err(|e| e.to_string())?;
    Ok(format!(
        "Dolphin files for {}: {} ({} functions; Dolphin > Symbols > Load Other Map File), {} and {} ({} named functions; Symbols > Apply Signature File)",
        g.id,
        map.display(),
        syms.len(),
        dsy.display(),
        csv.display(),
        e.len()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dsy_and_csv_round_trip() {
        let e = vec![
            Entry { checksum: 0x1234_5678, size: 0x40, name: "OSInit".into() },
            Entry { checksum: 0x0000_0001, size: 0x8, name: "x".repeat(200) },
        ];
        let b = write_dsy(&e);
        assert_eq!(b.len(), 4 + 2 * 136);
        let back = parse_dsy(&b);
        assert_eq!(back[0].checksum, 1);
        assert_eq!(back[0].name.len(), 127);
        assert_eq!(back[1], e[0]);
        let c = parse_csv(&write_csv(&e[..1], "os.a"));
        assert_eq!(c, e[..1].to_vec());
    }

    #[test]
    fn mega_and_checksum_bits() {
        let m = parse_mega("7C0802A6........4E800020 x MyFunc ^4 OSReport\n00000000 x Bad\n");
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].code, vec![0x7C08_02A6, 0, 0x4E80_0020]);
        assert_eq!(m[0].name, "MyFunc");
        // addi r3, r3, 8 keeps opcode + registers, drops the immediate.
        assert_eq!(opcode_bits(0x3863_0008), 0x3863_0000);
        // blr: primary 19 keeps the extended opcode bits.
        assert_eq!(opcode_bits(0x4E80_0020), 0x4C00_0020);
        // bl: primary 18 keeps only the opcode.
        assert_eq!(opcode_bits(0x4800_1235), 0x4800_0000);
    }
}
