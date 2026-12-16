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

/// Fewest bytes (16 instructions) a function needs before a signature match
/// is trusted: Dolphin's checksum keeps only opcodes and `.mega` code has
/// wildcards, so a 3-instruction getter "matches" functions of every game in
/// the database (Mario Party 7 got Mario Strikers and Wii names this way).
pub const MIN_SIZE: u32 = 64;

/// Same size as the database entry, long enough, checksum unique in the game.
fn hash_ok(entry_size: u32, size: u32, count: u32) -> bool {
    entry_size == size && size >= MIN_SIZE && count == 1
}

/// Dolphin checksums of `syms` (addr -> (checksum, size)) and how many
/// functions share each checksum.
fn checksums(dol: &Dol, syms: &[Sym]) -> (HashMap<u32, (u32, u32)>, HashMap<u32, u32>) {
    let mut hashes = HashMap::new();
    let mut count: HashMap<u32, u32> = HashMap::new();
    for t in syms {
        if let Some((size, sum)) = analyze(dol, t.addr, t.size) {
            hashes.insert(t.addr, (sum, size));
            *count.entry(sum).or_default() += 1;
        }
    }
    (hashes, count)
}

/// The first `.mega` signature whose code is this function's code.
fn mega_match(dol: &Dol, t: &Sym, sigs: &[Mega]) -> Option<usize> {
    let n = (t.size / 4) as usize;
    if n == 0 {
        return None;
    }
    let words: Vec<u32> = (0..n).map(|i| dol.word(t.addr + 4 * i as u32)).collect::<Option<_>>()?;
    sigs.iter()
        .position(|s| s.code.len() == n && s.code.iter().zip(&words).all(|(c, w)| *c == 0 || c == w))
}

/// Names that exist only in Wii software (Wii Remote, IOS/IPC, NAND, SYSCONF,
/// the Bluetooth stack, the Home Button menu, WiiConnect24): never right in a
/// GameCube game. Checked on the raw and the cleaned name.
pub fn wii_only(name: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "WPAD", "KPAD", "WUD", "IPC", "IOS_", "iosAlloc", "iosFree", "iosCreateHeap", "NAND", "SCGet", "SCSet",
        "SCInit", "SCCheckStatus", "SCFlush", "SCReload", "bta_", "btm_", "btu_", "bte_", "btsnd_", "l2c_", "l2cu_",
        "gap_", "sdp_", "hcisu_", "gdev_", "HBM", "nw4hbm", "homebutton", "NWC24", "WENC", "ESP_", "DWC_", "__OSInitIPC",
        "VI__AUTO", "OSGetResetCode", "__OSGetIOSRev", "SDK_RVL",
    ];
    let clean = crate::symmatch::clean(name);
    PREFIXES.iter().any(|p| name.starts_with(p) || clean.starts_with(p))
}

/// A name symbols.txt can't hold: whitespace cuts it short (`Foo::Bar(unsigned`
/// is all that's left of `Foo::Bar(unsigned long)`), and a cut demangled name
/// leaves unbalanced brackets in everything made from it.
pub fn broken_name(name: &str) -> bool {
    name.contains(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '"' | '\\' | ';' | '='))
}

/// A demangled C++ name (`Class::Method(args)`): in Dolphin's database these
/// come from one game's own code, unlike the SDK's plain C names.
fn cxx_name(name: &str) -> bool {
    let n = name.split('\t').next().unwrap_or("");
    n.contains("::") || n.contains('(')
}

/// Re-check names already in symbols.txt against today's rules: names from
/// another game's code a signature database gave a function too short or too
/// common to trust, Wii names in a GameCube game, and names written whole
/// (`Foo::Bar(int)`).
/// Names in `keep` (address, name) are trusted (the game's first symbols.txt,
/// before any matching). Returns renames: back to `fn_XXXXXXXX`, or to the
/// cleaned name.
pub fn recheck(dol: &Dol, syms: &[Sym], dbs: &[(PathBuf, Db)], keep: &HashSet<(u32, String)>) -> Vec<Rename> {
    let wii = dol.is_wii();
    let (hashes, count) = checksums(dol, syms);
    let clean = crate::symmatch::clean;
    let first = |n: &str| clean(n.split('\t').next().unwrap_or("").trim());
    // Database names by checksum (every entry, not only the last one).
    let mut by_sum: HashMap<u32, Vec<&Entry>> = HashMap::new();
    for (_, db) in dbs {
        if let Db::Hash(h) = db {
            for e in h {
                by_sum.entry(e.checksum).or_default().push(e);
            }
        }
    }
    let mut out = Vec::new();
    let mut taken: HashSet<String> = syms.iter().map(|s| s.name.clone()).collect();
    for s in syms {
        if is_generic(&s.name) || keep.contains(&(s.addr, s.name.clone())) {
            continue;
        }
        let name = clean(&s.name);
        let back = |how: &str| Rename { addr: s.addr, old: s.name.clone(), new: format!("fn_{:08X}", s.addr), how: how.into() };
        if !wii && wii_only(&s.name) {
            out.push(back("Wii-only name in a GameCube game"));
            continue;
        }
        // Came from a database entry of another game's own code (stored as a
        // C++ name, `Goalie::Strafe(unsigned long)`), under the old rules?
        // SDK and library functions are stored as plain C names and are kept:
        // every GameCube game links the same SDK.
        let mut foreign = false;
        let mut trusted = false;
        if let Some(&(sum, size)) = hashes.get(&s.addr) {
            for e in by_sum.get(&sum).into_iter().flatten() {
                if first(&e.name) == name {
                    foreign |= cxx_name(&e.name);
                    trusted |= hash_ok(e.size, size, count[&sum]);
                }
            }
        }
        for (_, db) in dbs {
            if let Db::Mega(sigs) = db {
                if let Some(i) = mega_match(dol, s, sigs) {
                    if first(&sigs[i].name) == name {
                        foreign |= cxx_name(&sigs[i].name);
                        trusted |= s.size >= MIN_SIZE;
                    }
                }
            }
        }
        if foreign && !trusted {
            out.push(back(&format!(
                "signature match on {} bytes: too short or not unique to trust",
                s.size
            )));
        } else if broken_name(&s.name) && name != s.name && taken.insert(name.clone()) {
            out.push(Rename { addr: s.addr, old: s.name.clone(), new: name, how: "name cleaned (written whole)".into() });
        } else if broken_name(&s.name) {
            out.push(back("broken name"));
        }
    }
    out
}

/// Drop proposed renames that `recheck` would take away again (a Wii name in
/// a GameCube game, another game's C++ name on a function too short or too
/// common to trust), whatever matcher proposed them: learned `.sig` files
/// can carry such names from an earlier, looser run. Returns how many.
pub fn drop_untrusted(root: &Path, dol: &Dol, syms: &[Sym], r: &mut Vec<Rename>) -> usize {
    let dbs = databases(root);
    let by: HashMap<u32, &str> = r.iter().map(|x| (x.addr, x.new.as_str())).collect();
    let after: Vec<Sym> = syms
        .iter()
        .map(|s| match by.get(&s.addr) {
            Some(n) => Sym { name: crate::symmatch::clean(n), ..s.clone() },
            None => s.clone(),
        })
        .collect();
    let bad: HashSet<u32> = recheck(dol, &after, &dbs, &HashSet::new())
        .into_iter()
        .filter(|x| by.contains_key(&x.addr) && is_generic(&x.new))
        .map(|x| x.addr)
        .collect();
    let n = r.len();
    r.retain(|x| !bad.contains(&x.addr));
    n - r.len()
}

/// Addresses whose current names `recheck` would remove (for Learn: such
/// names must not go into a .sig and spread).
pub fn untrusted_addrs(root: &Path, dol: &Dol, syms: &[Sym], symbols_path: &Path) -> HashSet<u32> {
    let keep = first_names(symbols_path);
    recheck(dol, syms, &databases(root), &keep).into_iter().filter(|x| is_generic(&x.new)).map(|x| x.addr).collect()
}

/// The game's first symbols.txt (its oldest backup), whose names came from
/// decomp-toolkit or a real map rather than from matching.
fn first_names(path: &Path) -> HashSet<(u32, String)> {
    let Some(dir) = path.parent() else { return HashSet::new() };
    let oldest = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("symbols.txt.bak-")))
        .min_by_key(|p| {
            p.file_name()
                .and_then(|n| n.to_string_lossy().rsplit('-').next().and_then(|s| s.parse::<u64>().ok()))
                .unwrap_or(u64::MAX)
        });
    let src = oldest.unwrap_or_else(|| path.to_path_buf());
    fs::read_to_string(src)
        .map(|t| parse_symbols_txt(&t).into_iter().filter(|s| !is_generic(&s.name)).map(|s| (s.addr, s.name)).collect())
        .unwrap_or_default()
}

/// Re-check the game's symbols.txt (see `recheck`) and write the fixes; a
/// learnt `<studio>\signatures\<ID>.sig` is learnt again so the bad names
/// don't spread to other games.
pub fn run_recheck(root: &Path, g: &Game, dry: bool) -> Result<(Vec<Rename>, String), String> {
    let (dol, syms, path) = load_game(g)?;
    if syms.is_empty() {
        return Err(format!("{} has no symbols.txt", g.id));
    }
    let dbs = databases(root);
    let keep = first_names(&path);
    let r = recheck(&dol, &syms, &dbs, &keep);
    let reverted = r.iter().filter(|x| is_generic(&x.new)).count();
    let mut msg = format!(
        "{}: re-checked {} named functions: {reverted} untrusted names removed, {} names cleaned.",
        g.id,
        syms.iter().filter(|s| !is_generic(&s.name)).count(),
        r.len() - reverted
    );
    if !dry && !r.is_empty() {
        let bak = crate::symmatch::apply(&path, &r)?;
        msg += &format!(" Written to symbols.txt (backup {}).", bak.display());
        if root.join("signatures").join(format!("{}.sig", g.id)).is_file() {
            msg += &format!(" {}", crate::symmatch::run_learn(root, g)?);
        }
    }
    Ok((r, msg))
}

/// Name generic functions from Dolphin signature databases. Hash entries
/// match by checksum over the function as Dolphin analyses it (cut at the
/// known size), with the same size, at least 16 instructions and a checksum
/// unique in the game; `.mega` entries match code word by word, also 16+
/// instructions and fitting one function only. Wii names are never given to
/// a GameCube game (`wii` = the DOL is a Wii program).
pub fn match_dbs(dol: &Dol, targets: &[Sym], dbs: &[(PathBuf, Db)], wii: bool) -> Vec<Rename> {
    let (hashes, count) = checksums(dol, targets);
    // Signatures a GameCube game can't contain, and names that only matched
    // because they are short (see MIN_SIZE).
    let fits = |name: &str| wii || !wii_only(name);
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
                    if hash_ok(e.size, size, count[&sum]) && fits(&name) && !is_generic(&name) && !used.contains(&name) {
                        used.insert(name.clone());
                        done.insert(t.addr);
                        out.push(Rename { addr: t.addr, old: t.name.clone(), new: name, how: format!("Dolphin {file}") });
                    }
                }
            }
            Db::Mega(sigs) => {
                // Code compared word by word, but wildcards make short
                // signatures fit many functions: 16+ instructions, and the
                // signature must fit one function of the game only.
                let mut hits: HashMap<usize, Vec<&Sym>> = HashMap::new();
                for t in targets {
                    if !is_generic(&t.name) || done.contains(&t.addr) || t.size < MIN_SIZE {
                        continue;
                    }
                    if let Some(i) = mega_match(dol, t, sigs) {
                        hits.entry(i).or_default().push(t);
                    }
                }
                let mut hits: Vec<(usize, Vec<&Sym>)> = hits.into_iter().collect();
                hits.sort_by_key(|(_, ts)| ts[0].addr);
                for (i, ts) in hits {
                    let [t] = ts[..] else { continue };
                    let name = crate::symmatch::clean(sigs[i].name.split('\t').next().unwrap_or("").trim());
                    if fits(&name) && !is_generic(&name) && !used.contains(&name) {
                        used.insert(name.clone());
                        done.insert(t.addr);
                        out.push(Rename { addr: t.addr, old: t.name.clone(), new: name, how: format!("Dolphin {file}") });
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
        let ranges = dol.text_ranges();
        for f in &new {
            let sec = crate::symmatch::code_section(&ranges, f.addr);
            text += &format!("{} = {sec}:0x{:08X}; // type:function size:0x{:X} scope:global\n", f.name, f.addr, f.size);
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
    // Names earlier, looser runs gave are checked first, so they don't block
    // the right names.
    let (fixed, mut pre) = run_recheck(root, g, dry)?;
    let syms = if dry || fixed.is_empty() { syms } else { load_game(g)?.1 };
    let r = match_dbs(&dol, &syms, &dbs, dol.is_wii());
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
    if !fixed.is_empty() {
        pre.insert(0, ' ');
        msg += &pre;
    }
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

    /// A DOL with one text section of `words` at 0x80003100.
    fn dol(words: &[u32], tag: &str) -> Dol {
        let mut b = vec![0u8; 0x100];
        b[0..4].copy_from_slice(&0x100u32.to_be_bytes());
        b[0x48..0x4C].copy_from_slice(&0x8000_3100u32.to_be_bytes());
        b[0x90..0x94].copy_from_slice(&((words.len() * 4) as u32).to_be_bytes());
        for w in words {
            b.extend_from_slice(&w.to_be_bytes());
        }
        let p = std::env::temp_dir().join(format!("gcrecomp-dolphinsym-{tag}-{}.dol", std::process::id()));
        fs::write(&p, &b).unwrap();
        let d = Dol::load(&p).unwrap();
        let _ = fs::remove_file(&p);
        d
    }

    #[test]
    fn names_symbols_txt_cant_hold() {
        assert!(broken_name("JASSeqCtrl::setIntrMask(unsigned"));
        assert!(broken_name("Foo::Bar(void)"));
        assert!(!broken_name("setIntrMask__10JASSeqCtrlFUl"));
        assert!(!broken_name("HuPrcCall"));
        assert!(wii_only("WPADGetDpdSensitivity"));
        assert!(wii_only("homebutton::MotorCallback(OSAlarm"));
        assert!(wii_only("bta_sys_set_trace_level"));
        assert!(!wii_only("OSReport"));
        assert!(!wii_only("HuPadRead"));
    }

    #[test]
    fn recheck_removes_short_signature_names_and_wii_names() {
        // f1: li r3,0 / blr (8 bytes), f2: 16 x addi + blr (68 bytes),
        // f3: li r3,1 / blr, named after a Wii function, f4: li r3,2 / blr,
        // an SDK function (plain C name in the database).
        let mut w = vec![0x3860_0000, 0x4E80_0020];
        w.extend(std::iter::repeat(0x3863_0001).take(16));
        w.push(0x4E80_0020);
        w.extend([0x3860_0001, 0x4E80_0020, 0x3880_0002, 0x4E80_0020]);
        let d = dol(&w, "recheck");
        let syms = vec![
            Sym { addr: 0x8000_3100, size: 8, name: "Goalie::Strafe(unsigned".into() },
            Sym { addr: 0x8000_3108, size: 68, name: "LongOne".into() },
            Sym { addr: 0x8000_314C, size: 8, name: "WPADInit".into() },
            Sym { addr: 0x8000_3154, size: 8, name: "GXSetCullMode".into() },
        ];
        let entry = |s: &Sym, name: &str| {
            let (size, sum) = analyze(&d, s.addr, s.size).unwrap();
            Entry { checksum: sum, size, name: name.into() }
        };
        let dbs = vec![(
            PathBuf::from("totaldb.dsy"),
            Db::Hash(vec![
                entry(&syms[0], "Goalie::Strafe(unsigned long)"),
                entry(&syms[1], "LongOne"),
                entry(&syms[3], "GXSetCullMode"),
            ]),
        )];
        let r = recheck(&d, &syms, &dbs, &HashSet::new());
        let by: HashMap<u32, &str> = r.iter().map(|x| (x.addr, x.new.as_str())).collect();
        assert_eq!(by.get(&0x8000_3100), Some(&"fn_80003100"), "8-byte match from another game's C++ code is dropped");
        assert_eq!(by.get(&0x8000_3108), None, "68-byte unique match is kept");
        assert_eq!(by.get(&0x8000_314C), Some(&"fn_8000314C"), "Wii name in a GameCube DOL is dropped");
        assert_eq!(by.get(&0x8000_3154), None, "short SDK name is kept");
        // A name from the game's first symbols.txt is trusted.
        let keep: HashSet<(u32, String)> = [(0x8000_3100, syms[0].name.clone())].into();
        assert!(recheck(&d, &syms, &dbs, &keep).iter().all(|x| x.addr != 0x8000_3100));
        // match_dbs no longer gives the short one a name.
        let generic = vec![Sym { name: "fn_80003100".into(), ..syms[0].clone() }];
        assert!(match_dbs(&d, &generic, &dbs, false).is_empty());
    }
}
