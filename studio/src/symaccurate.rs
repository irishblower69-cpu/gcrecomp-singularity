//! Accurate symbol matching: names only what the evidence supports.
//!
//! Built on the fingerprints of `symmatch` (PowerPC words with call targets,
//! SDA offsets and lis/addi address halves masked out), with the checks the
//! established tools use to keep false positives out:
//!
//! * **Calls must agree** (decomp-toolkit checks every relocation of a matched
//!   signature; Ghidra Function ID's "specific hash" includes the callees): a
//!   candidate whose call list names a different function than the target
//!   already calls at that position is rejected outright.
//! * **Scores, not first hits** (Function ID): the score is the function's
//!   instruction count (half for a loose, opcode-only match) plus a bonus for
//!   each callee and caller that agrees. Short functions match by chance, so
//!   below a size threshold a match needs a callee or caller that agrees.
//! * **Ambiguity is resolved or skipped**: several reference names with the
//!   same code (or several target functions with the same code) are told apart
//!   by their calls and callers; if the best is not clearly ahead, nothing is
//!   named.
//! * **Neighbours**: references learned from a game are in address order (the
//!   linker keeps each source file together), so matching neighbours count as
//!   support, which lets short functions inside a matched file be named.
//! * **Propagation to a fixpoint** (BinDiff): every round's names become
//!   evidence for the next (callers and callees of matched functions), until a
//!   round adds nothing. Names spread along calls only when the callee's own
//!   code fits the reference, or nothing contradicts it.
//!
//! References: the built-in SDK / MSL / runtime signatures, every
//! `<studio>\signatures\*.sig`, and every other game in the library whose
//! symbols.txt has names (another region, revision or a game on the same engine).

use crate::symmatch::{
    apply, clean, fingerprint, is_generic, learn, parse_symbols_txt, Dol, Print, Rename, Sig, Sym,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

/// Smallest exact match (instructions) accepted without a callee or caller
/// that agrees; Function ID uses a similar code-unit threshold.
const MIN_ALONE: u32 = 10;
/// Smallest loose (opcode-only) match accepted at all, and without support.
const MIN_LOOSE: u32 = 12;
const MIN_LOOSE_ALONE: u32 = 40;
/// Score per agreeing callee / caller.
const AGREE: u32 = 4;
/// Callees called by more reference functions than this are too common to
/// count as agreement (they still reject on disagreement).
const COMMON: usize = 12;
/// The best candidate must beat the next by this much.
const MARGIN: u32 = 4;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Kind {
    CallGraph,
    Loose,
    Exact,
}

#[derive(Clone, Debug)]
struct Proposal {
    addr: u32,
    name: String,
    score: u32,
    kind: Kind,
    agree: u32,
    /// Reference signature (for later rounds), if the code matched one.
    sig: Option<usize>,
}

struct Refs<'a> {
    sigs: &'a [Sig],
    by_hash: HashMap<u64, Vec<usize>>,
    by_loose: HashMap<u64, Vec<usize>>,
    by_name: HashMap<String, Vec<usize>>,
    /// Callee name -> names of reference functions calling it.
    callers: HashMap<String, HashSet<String>>,
}

impl<'a> Refs<'a> {
    fn new(sigs: &'a [Sig]) -> Self {
        let mut r = Refs {
            sigs,
            by_hash: HashMap::new(),
            by_loose: HashMap::new(),
            by_name: HashMap::new(),
            callers: HashMap::new(),
        };
        let mut seen: HashSet<(u64, String)> = HashSet::new();
        for (i, s) in sigs.iter().enumerate() {
            let name = clean(&s.name);
            if is_generic(&name) || !seen.insert((s.hash, name.clone())) {
                continue;
            }
            r.by_hash.entry(s.hash).or_default().push(i);
            if s.size / 4 >= MIN_LOOSE {
                r.by_loose.entry(s.loose).or_default().push(i);
            }
            r.by_name.entry(name.clone()).or_default().push(i);
            for c in &s.calls {
                if c != "?" {
                    r.callers.entry(clean(c)).or_default().insert(name.clone());
                }
            }
        }
        r
    }
}

struct Target {
    prints: HashMap<u32, Print>,
    /// Previous / next function by address.
    around: HashMap<u32, (u32, u32)>,
    /// Callee address -> caller addresses.
    callers: HashMap<u32, Vec<u32>>,
    hash_count: HashMap<u64, u32>,
    loose_count: HashMap<u64, u32>,
}

/// Score reference `s` for target function `addr` (None: contradicted).
fn score(
    t: &Target,
    refs: &Refs,
    names: &HashMap<u32, String>,
    addr: u32,
    p: &Print,
    i: usize,
    kind: Kind,
) -> Option<(u32, u32)> {
    let s = &refs.sigs[i];
    if p.calls.len() != s.calls.len() {
        return None;
    }
    let mut agree = 0;
    for (c, want) in p.calls.iter().zip(&s.calls) {
        if want == "?" {
            continue;
        }
        if let Some(have) = names.get(c).filter(|n| !is_generic(n)) {
            if *have == clean(want) {
                // A helper called from everywhere (memcpy, OSReport, __dl...) says
                // little about which function this is.
                if refs.callers.get(have).map_or(0, |c| c.len()) <= COMMON {
                    agree += 1;
                }
            } else {
                return None; // calls something else: not this function
            }
        }
    }
    let sname = clean(&s.name);
    if let Some(rc) = refs.callers.get(&sname) {
        for c in t.callers.get(&addr).into_iter().flatten() {
            if let Some(n) = names.get(c).filter(|n| !is_generic(n)) {
                if rc.contains(n) {
                    agree += 1;
                }
            }
        }
    }
    // Neighbours: functions are learned in address order, which is the order
    // the linker laid out each source file, so the same neighbours on both
    // sides are evidence of the same place in the same file.
    if let Some(&(prev, next)) = t.around.get(&addr) {
        let side = |a: u32, j: Option<usize>| {
            let (Some(have), Some(j)) = (names.get(&a).filter(|n| !is_generic(n)), j) else { return false };
            refs.sigs.get(j).is_some_and(|r| clean(&r.name) == *have)
        };
        agree += side(prev, i.checked_sub(1)) as u32 + side(next, Some(i + 1)) as u32;
    }
    let n = p.size / 4;
    let base = if kind == Kind::Exact { n } else { n / 2 };
    Some((base + AGREE * agree, agree))
}

/// Is a match of this kind, size, support and uniqueness enough on its own?
fn enough(kind: Kind, n: u32, agree: u32, unique: bool) -> bool {
    match kind {
        Kind::Exact => agree >= 1 || n >= MIN_ALONE || (unique && n >= 6),
        Kind::Loose => n >= MIN_LOOSE && (agree >= 1 || (unique && n >= MIN_LOOSE_ALONE)),
        Kind::CallGraph => true,
    }
}

/// Name the target's generic functions from `sigs`. `targets` is the game's
/// full function list.
/// `strict` (per reference, may be empty): needs a caller, callee or neighbour.
pub fn match_accurate(dol: &Dol, targets: &[Sym], sigs: &[Sig], strict: &[bool]) -> Vec<Rename> {
    let mut targets = targets.to_vec();
    targets.sort_by_key(|s| s.addr);
    for i in 0..targets.len() {
        if targets[i].size == 0 {
            if let Some(n) = targets.get(i + 1).map(|n| n.addr) {
                targets[i].size = n - targets[i].addr;
            }
        }
    }
    let refs = Refs::new(sigs);
    let mut t = Target { prints: HashMap::new(), around: HashMap::new(), callers: HashMap::new(), hash_count: HashMap::new(), loose_count: HashMap::new() };
    for w in targets.windows(3) {
        t.around.insert(w[1].addr, (w[0].addr, w[2].addr));
    }
    for s in &targets {
        if let Some(p) = fingerprint(dol, s.addr, s.size) {
            for c in &p.calls {
                t.callers.entry(*c).or_default().push(s.addr);
            }
            *t.hash_count.entry(p.hash).or_default() += 1;
            *t.loose_count.entry(p.loose).or_default() += 1;
            t.prints.insert(s.addr, p);
        }
    }
    let orig: HashMap<u32, String> = targets.iter().map(|s| (s.addr, s.name.clone())).collect();
    let mut names = orig.clone();
    let mut used: HashSet<String> = names.values().filter(|n| !is_generic(n)).cloned().collect();
    // Matched (target, reference) pairs: names spread from these.
    let mut pairs: Vec<(u32, usize)> = Vec::new();
    for (a, n) in &names {
        if is_generic(n) {
            continue;
        }
        let (Some(p), Some(ix)) = (t.prints.get(a), refs.by_name.get(n)) else { continue };
        if let Some(&i) = ix.iter().find(|&&i| refs.sigs[i].hash == p.hash || refs.sigs[i].loose == p.loose) {
            pairs.push((*a, i));
        }
    }
    let mut out: Vec<Rename> = Vec::new();
    let mut how: HashMap<u32, String> = HashMap::new();
    for _round in 0..32 {
        let mut props: Vec<Proposal> = Vec::new();
        // Code matches.
        let mut addrs: Vec<u32> = t.prints.keys().copied().filter(|a| is_generic(&names[a])).collect();
        addrs.sort();
        for &a in &addrs {
            let p = &t.prints[&a];
            for (kind, ix, count) in [
                (Kind::Exact, refs.by_hash.get(&p.hash), t.hash_count[&p.hash]),
                (Kind::Loose, refs.by_loose.get(&p.loose), t.loose_count[&p.loose]),
            ] {
                let Some(ix) = ix else { continue };
                if kind == Kind::Loose && p.size / 4 < MIN_LOOSE {
                    continue;
                }
                let distinct: HashSet<String> = ix.iter().map(|&i| clean(&refs.sigs[i].name)).collect();
                let unique = count == 1 && distinct.len() == 1;
                let mut best: HashMap<String, (u32, u32, usize)> = HashMap::new();
                for &i in ix {
                    let s = &refs.sigs[i];
                    if let Some((sc, ag)) = score(&t, &refs, &names, a, p, i, kind) {
                        let e = best.entry(clean(&s.name)).or_insert((0, 0, i));
                        if sc > e.0 {
                            *e = (sc, ag, i);
                        }
                    }
                }
                for (name, (sc, ag, i)) in best {
                    // Names already taken stay in: if one is the best fit, the
                    // function is left alone rather than given the runner-up.
                    let alone_ok = !strict.get(i).copied().unwrap_or(false);
                    if !enough(kind, p.size / 4, ag, unique && alone_ok) || (!alone_ok && ag == 0) {
                        continue;
                    }
                    props.push(Proposal { addr: a, name, score: sc, kind, agree: ag, sig: Some(i) });
                }
                if !props.iter().any(|x| x.addr == a && x.kind == Kind::Exact) {
                    continue; // try loose only when exact found nothing
                }
                break;
            }
        }
        // Call graph: a matched function calls the same functions as its reference.
        for &(a, si) in &pairs {
            let (Some(p), s) = (t.prints.get(&a), &refs.sigs[si]) else { continue };
            if p.calls.len() != s.calls.len() || p.hash != s.hash {
                continue;
            }
            for (c, want) in p.calls.iter().zip(&s.calls) {
                let want = clean(want);
                if want == "?" || is_generic(&want) || used.contains(&want) || !names.get(c).is_some_and(|n| is_generic(n)) {
                    continue;
                }
                let cand = refs.by_name.get(&want);
                match (t.prints.get(c), cand) {
                    (Some(cp), Some(ix)) => {
                        if let Some(&i) = ix.iter().find(|&&i| refs.sigs[i].hash == cp.hash || refs.sigs[i].loose == cp.loose) {
                            props.push(Proposal { addr: *c, name: want, score: cp.size / 4 + 2 * AGREE, kind: Kind::CallGraph, agree: 1, sig: Some(i) });
                        } else if ix.iter().any(|&i| {
                            let r = refs.sigs[i].size;
                            cp.size * 4 >= r * 3 && cp.size * 3 <= r * 4
                        }) {
                            // Different code (another SDK version), similar size.
                            props.push(Proposal { addr: *c, name: want, score: AGREE + 2, kind: Kind::CallGraph, agree: 1, sig: None });
                        }
                        // Otherwise its code contradicts the reference: skipped.
                    }
                    _ => props.push(Proposal { addr: *c, name: want, score: AGREE + 2, kind: Kind::CallGraph, agree: 1, sig: None }),
                }
            }
        }
        // Resolve: per target, the best name clearly ahead of any other name.
        let mut per_addr: BTreeMap<u32, Vec<Proposal>> = BTreeMap::new();
        for p in props {
            per_addr.entry(p.addr).or_default().push(p);
        }
        let mut chosen: Vec<Proposal> = Vec::new();
        for (_, mut v) in per_addr {
            v.sort_by(|x, y| y.score.cmp(&x.score).then(y.kind.cmp(&x.kind)));
            let best = v[0].clone();
            let rival = v.iter().find(|x| x.name != best.name).map_or(0, |x| x.score);
            if (rival > 0 && best.score < rival + MARGIN) || used.contains(&best.name) {
                continue;
            }
            chosen.push(best);
        }
        // Per name, the best target clearly ahead of any other target.
        let mut per_name: HashMap<String, Vec<Proposal>> = HashMap::new();
        for p in chosen {
            per_name.entry(p.name.clone()).or_default().push(p);
        }
        let mut added = 0;
        let mut names_sorted: Vec<String> = per_name.keys().cloned().collect();
        names_sorted.sort();
        for name in names_sorted {
            let mut v = per_name.remove(&name).unwrap();
            v.sort_by(|x, y| y.score.cmp(&x.score));
            if v.len() > 1 && v[0].score < v[1].score + MARGIN {
                continue;
            }
            let p = &v[0];
            if used.contains(&p.name) || !is_generic(&names[&p.addr]) {
                continue;
            }
            used.insert(p.name.clone());
            names.insert(p.addr, p.name.clone());
            if let Some(i) = p.sig {
                pairs.push((p.addr, i));
            }
            let conf = match p.kind {
                Kind::Exact if p.agree >= 1 || p.score >= 2 * MIN_ALONE => "high",
                Kind::Loose if p.agree >= 2 => "high",
                Kind::CallGraph if p.sig.is_some() => "high",
                _ => "medium",
            };
            let kind = match p.kind {
                Kind::Exact => "same code",
                Kind::Loose => "similar code",
                Kind::CallGraph if p.sig.is_some() => "called the same way, code fits",
                Kind::CallGraph => "called the same way",
            };
            let support = match p.agree {
                0 => String::new(),
                1 => ", 1 call agrees".to_string(),
                n => format!(", {n} calls agree"),
            };
            how.insert(p.addr, format!("{conf}: {kind}{support}"));
            added += 1;
        }
        if added == 0 {
            break;
        }
    }
    for (a, n) in &names {
        if orig[a] != *n {
            out.push(Rename { addr: *a, old: orig[a].clone(), new: n.clone(), how: how.remove(a).unwrap_or_default() });
        }
    }
    out.sort_by_key(|r| r.addr);
    out
}

/// Reference functions for `g`: the built-in SDK set, every
/// `<studio>\signatures\*.sig` and every other named game in the library.
/// `strict[i]`: reference `i` is game code from a different game (not another
/// region / revision of `g`), so its code alone is no proof (games share many
/// look-alike small functions); it needs a caller, callee or neighbour.
pub struct References {
    pub sigs: Vec<Sig>,
    pub from: Vec<String>,
    pub strict: Vec<bool>,
}

/// Same game in another region / revision: the first three ID letters match.
fn same_family(a: &str, b: &str) -> bool {
    a.len() >= 3 && b.len() >= 3 && a[..3].eq_ignore_ascii_case(&b[..3])
}

fn looks_like_id(s: &str) -> bool {
    s.len() == 6 && s.chars().all(|c| c.is_ascii_alphanumeric())
}

/// `own`: also use `g`'s own learned .sig (off when testing accuracy).
pub fn references(root: &Path, g: &crate::library::Game, games: &[crate::library::Game], own: bool) -> References {
    let builtin = crate::symmatch::sigs_from_text(crate::symmatch::BUILTIN);
    let mut r = References {
        from: vec![format!("built-in SDK ({} functions)", builtin.len())],
        strict: vec![false; builtin.len()],
        sigs: builtin,
    };
    let mut files: Vec<_> = std::fs::read_dir(root.join("signatures"))
        .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "sig")).collect())
        .unwrap_or_default();
    files.sort();
    for p in files {
        let stem = p.file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        if !own && stem.eq_ignore_ascii_case(&g.id) {
            continue;
        }
        let Ok(t) = std::fs::read_to_string(&p) else { continue };
        let v = crate::symmatch::sigs_from_text(&t);
        let strict = looks_like_id(&stem) && !same_family(&stem, &g.id);
        r.from.push(format!("{}.sig ({} functions)", stem, v.len()));
        r.strict.extend(std::iter::repeat(strict).take(v.len()));
        r.sigs.extend(v);
    }
    for o in games.iter().filter(|o| o.id != g.id) {
        let Ok(text) = std::fs::read_to_string(o.dir.join("symbols.txt")) else { continue };
        let syms = parse_symbols_txt(&text);
        if syms.iter().filter(|s| !is_generic(&s.name)).count() < 50 {
            continue;
        }
        let Ok(dol) = Dol::load(&o.dol()) else { continue };
        let v = learn(&dol, &syms, |_| true);
        r.from.push(format!("{} ({} functions)", o.id, v.len()));
        r.strict.extend(std::iter::repeat(!same_family(&o.id, &g.id)).take(v.len()));
        r.sigs.extend(v);
    }
    r
}

/// Run the accurate matcher on `g` (`dry`: report only).
pub fn run(root: &Path, g: &crate::library::Game, games: &[crate::library::Game], dry: bool) -> Result<(Vec<Rename>, String), String> {
    let path = g.dir.join("symbols.txt");
    let text = std::fs::read_to_string(&path)
        .map_err(|_| format!("{} has no symbols.txt yet: run Decompile first (it finds the function boundaries)", g.id))?;
    let syms = parse_symbols_txt(&text);
    let dol = Dol::load(&g.dol())?;
    let References { sigs, from, strict } = references(root, g, games, true);
    let mut r = match_accurate(&dol, &syms, &sigs, &strict);
    crate::dolphinsym::drop_untrusted(root, &dol, &syms, &mut r);
    let high = r.iter().filter(|x| x.how.starts_with("high")).count();
    let before = syms.iter().filter(|s| !is_generic(&s.name)).count();
    let mut msg = format!(
        "{}: {} functions, {before} named before. References: {}. Named {} ({high} high confidence, {} medium).",
        g.id,
        syms.len(),
        from.join(", "),
        r.len(),
        r.len() - high
    );
    if !dry && !r.is_empty() {
        let bak = apply(&path, &r)?;
        msg += &format!(" Written to symbols.txt (backup {}). Recompile to use the names.", bak.display());
    }
    Ok((r, msg))
}

/// How accurate the matchers are on `g`: hide every name it has, match with
/// references that exclude it (its own learned .sig too), and compare with
/// the hidden names.
pub fn evaluate(root: &Path, g: &crate::library::Game, games: &[crate::library::Game]) -> Result<String, String> {
    let text = std::fs::read_to_string(g.dir.join("symbols.txt")).map_err(|e| e.to_string())?;
    let truth = parse_symbols_txt(&text);
    let dol = Dol::load(&g.dol())?;
    let References { sigs, from, strict } = references(root, g, games, false);
    let hidden: Vec<Sym> = truth.iter().map(|s| Sym { name: format!("fn_{:08X}", s.addr), ..s.clone() }).collect();
    let real: HashMap<u32, String> =
        truth.iter().filter(|s| !is_generic(&s.name)).map(|s| (s.addr, clean(&s.name))).collect();
    let mut out = format!(
        "{}: {} functions, {} with real names (hidden for this test). References: {}.\n",
        g.id,
        truth.len(),
        real.len(),
        from.join(", ")
    );
    let grade = |r: &[Rename]| {
        let (mut ok, mut bad, mut unknown) = (0, 0, 0);
        let mut wrong = Vec::new();
        for x in r {
            match real.get(&x.addr) {
                Some(n) if *n == x.new => ok += 1,
                Some(n) => {
                    bad += 1;
                    wrong.push(format!("  {:08X} named {} but is {} ({})", x.addr, x.new, n, x.how));
                }
                None => unknown += 1,
            }
        }
        (ok, bad, unknown, wrong)
    };
    let old = crate::symmatch::match_signatures(&dol, &hidden, &sigs);
    let new = match_accurate(&dol, &hidden, &sigs, &strict);
    let got: HashSet<u32> = new.iter().map(|x| x.addr).collect();
    let missed: Vec<&Rename> =
        old.iter().filter(|x| !got.contains(&x.addr) && real.get(&x.addr) == Some(&x.new)).collect();
    for (label, r) in [("Previous matcher", &old), ("Accurate matcher", &new)] {
        let (ok, bad, unknown, wrong) = grade(r);
        let checked = ok + bad;
        out += &format!(
            "{label}: named {}: {ok} right, {bad} wrong ({:.1}% right of those with a known name), {unknown} not in the hidden names.\n",
            r.len(),
            if checked > 0 { ok as f64 * 100.0 / checked as f64 } else { 0.0 }
        );
        if label.starts_with("Accurate") {
            for conf in ["high", "medium"] {
                let part: Vec<Rename> = r.iter().filter(|x| x.how.starts_with(conf)).cloned().collect();
                let (o, b, _, _) = grade(&part);
                out += &format!("  {conf} confidence: {o} right, {b} wrong\n");
            }
        }
        for w in wrong.iter().take(15) {
            out += w;
            out += "\n";
        }
    }
    if !missed.is_empty() {
        out += &format!("Right names only the previous matcher gave: {}\n", missed.len());
        for x in missed.iter().take(40) {
            let size = truth.iter().find(|s| s.addr == x.addr).map_or(0, |s| s.size);
            out += &format!("  {:08X} {} ({} bytes, {})\n", x.addr, x.new, size, x.how);
        }
    }
    let unknown: Vec<&Rename> = new.iter().filter(|x| !real.contains_key(&x.addr)).collect();
    for x in unknown.iter().take(15) {
        out += &format!("  not in the hidden names: {:08X} {} ({})\n", x.addr, x.new, x.how);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sig(hash: u64, size: u32, name: &str, calls: &[&str]) -> Sig {
        Sig { hash, loose: hash ^ 1, size, name: name.into(), calls: calls.iter().map(|s| s.to_string()).collect() }
    }

    fn print(hash: u64, size: u32, calls: Vec<u32>) -> Print {
        Print { hash, loose: hash ^ 1, size, calls }
    }

    fn target(prints: Vec<(u32, Print)>) -> Target {
        let mut t = Target { prints: HashMap::new(), around: HashMap::new(), callers: HashMap::new(), hash_count: HashMap::new(), loose_count: HashMap::new() };
        for (a, p) in prints {
            for c in &p.calls {
                t.callers.entry(*c).or_default().push(a);
            }
            *t.hash_count.entry(p.hash).or_default() += 1;
            *t.loose_count.entry(p.loose).or_default() += 1;
            t.prints.insert(a, p);
        }
        t
    }

    #[test]
    fn a_callee_that_disagrees_rejects_the_match() {
        let sigs = vec![sig(7, 80, "DVDOpen", &["DVDConvertPathToEntrynum"])];
        let refs = Refs::new(&sigs);
        let t = target(vec![(0x100, print(7, 80, vec![0x200]))]);
        let mut names: HashMap<u32, String> = [(0x100, "fn_100".into()), (0x200, "OSReport".into())].into();
        assert!(score(&t, &refs, &names, 0x100, &t.prints[&0x100], 0, Kind::Exact).is_none());
        names.insert(0x200, "DVDConvertPathToEntrynum".into());
        assert_eq!(score(&t, &refs, &names, 0x100, &t.prints[&0x100], 0, Kind::Exact), Some((20 + AGREE, 1)));
    }

    #[test]
    fn short_functions_need_support() {
        assert!(!enough(Kind::Exact, 4, 0, true));
        assert!(enough(Kind::Exact, 4, 1, false));
        assert!(enough(Kind::Exact, 7, 0, true));
        assert!(!enough(Kind::Exact, 7, 0, false));
        assert!(!enough(Kind::Loose, 20, 0, true));
        assert!(enough(Kind::Loose, 20, 1, false));
    }

    #[test]
    fn same_code_is_told_apart_by_callers() {
        // Two reference functions with identical code; only the caller differs.
        let sigs = vec![
            sig(5, 64, "GetA", &[]),
            sig(5, 64, "GetB", &[]),
            sig(9, 64, "UseA", &["GetA"]),
        ];
        let refs = Refs::new(&sigs);
        let t = target(vec![(0x100, print(5, 64, vec![])), (0x300, print(9, 64, vec![0x100]))]);
        let names: HashMap<u32, String> = [(0x100, "fn_100".into()), (0x300, "UseA".into())].into();
        let p = &t.prints[&0x100];
        let a = score(&t, &refs, &names, 0x100, p, 0, Kind::Exact).unwrap();
        let b = score(&t, &refs, &names, 0x100, p, 1, Kind::Exact).unwrap();
        assert!(a.0 >= b.0 + MARGIN);
    }
}
