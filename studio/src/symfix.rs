//! Overlapping symbols in a decomp-toolkit symbols.txt.
//!
//! decomp-toolkit stops with "Symbol A (..) overlaps with symbol B (..)" when
//! two sized symbols share bytes. They come from merging names from many
//! places (gap filling, signatures, other games) and from dtk's own analysis
//! (it names SDK objects such as `LastResetEnd` itself). Before dtk runs, the
//! overlaps in the file are resolved; if dtk still reports one (against a
//! symbol it made up), the generic name it names is dropped and dtk runs again.

use std::fs;
use std::path::Path;

/// A sized symbol: `name = section:0xADDR; // ... size:0xSIZE ...`.
struct Sym {
    line: usize,
    name: String,
    section: String,
    addr: u32,
    size: u32,
}

fn hex(s: &str) -> Option<u32> {
    u32::from_str_radix(s.trim().trim_start_matches("0x").trim_start_matches("0X"), 16).ok()
}

fn parse(line: &str) -> Option<(String, String, u32, Option<u32>)> {
    let (name, rest) = line.split_once(" = ")?;
    let (loc, comment) = rest.split_once(';').unwrap_or((rest, ""));
    let (section, addr) = loc.split_once(':')?;
    let size = comment
        .split_whitespace()
        .find_map(|t| t.strip_prefix("size:"))
        .and_then(hex);
    Some((name.trim().to_string(), section.trim().to_string(), hex(addr)?, size))
}

fn set_size(line: &str, size: u32) -> String {
    let old = line
        .split_whitespace()
        .find(|t| t.starts_with("size:"))
        .unwrap_or_default()
        .to_string();
    line.replacen(&old, &format!("size:0x{size:X}"), 1)
}

/// Resolve overlapping symbols in symbols.txt text. Returns the new text and
/// one line per change. Where two symbols overlap:
/// - same start: the generic one goes (else the shorter one);
/// - a generic symbol inside a named one goes;
/// - otherwise the earlier one is cut to end where the later one starts.
pub fn fix_overlaps_text(text: &str) -> (String, Vec<String>) {
    let mut lines: Vec<Option<String>> = text.lines().map(|l| Some(l.to_string())).collect();
    let mut syms: Vec<Sym> = text
        .lines()
        .enumerate()
        .filter_map(|(i, l)| {
            let (name, section, addr, size) = parse(l)?;
            Some(Sym { line: i, name, section, addr, size: size.filter(|&s| s > 0)? })
        })
        .collect();
    syms.sort_by(|a, b| (&a.section, a.addr, std::cmp::Reverse(a.size)).cmp(&(&b.section, b.addr, std::cmp::Reverse(b.size))));
    let generic = crate::debug::generic_name;
    let mut changes = Vec::new();
    // Index of the last kept symbol in this section.
    let mut prev: Option<usize> = None;
    for i in 0..syms.len() {
        let Some(p) = prev.filter(|&p| syms[p].section == syms[i].section) else {
            prev = Some(i);
            continue;
        };
        let (pa, pe) = (syms[p].addr, syms[p].addr as u64 + syms[p].size as u64);
        let (ca, ce) = (syms[i].addr, syms[i].addr as u64 + syms[i].size as u64);
        if (ca as u64) >= pe {
            prev = Some(i);
            continue;
        }
        let drop = |k: usize, lines: &mut Vec<Option<String>>, changes: &mut Vec<String>, why: &str| {
            lines[syms[k].line] = None;
            changes.push(format!("dropped {} ({why})", syms[k].name));
        };
        if ca == pa {
            // Sorted longest first: p is at least as long as i.
            if generic(&syms[p].name) && !generic(&syms[i].name) {
                drop(p, &mut lines, &mut changes, &format!("same address as {}", syms[i].name));
                prev = Some(i);
            } else {
                drop(i, &mut lines, &mut changes, &format!("same address as {}", syms[p].name));
            }
        } else if ce <= pe && generic(&syms[i].name) && !generic(&syms[p].name) {
            drop(i, &mut lines, &mut changes, &format!("inside {}", syms[p].name));
        } else {
            let size = ca - pa;
            let l = syms[p].line;
            if let Some(t) = lines[l].take() {
                lines[l] = Some(set_size(&t, size));
            }
            changes.push(format!(
                "{} cut to 0x{size:X} bytes (ran into {})",
                syms[p].name, syms[i].name
            ));
            prev = Some(i);
        }
    }
    let mut out: String = lines.into_iter().flatten().collect::<Vec<_>>().join("\n");
    if text.ends_with('\n') {
        out.push('\n');
    }
    (out, changes)
}

/// fix_overlaps_text on a file, written back when anything changed.
pub fn fix_overlaps(path: &Path) -> Result<Vec<String>, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let (out, changes) = fix_overlaps_text(&text);
    if !changes.is_empty() {
        fs::write(path, out).map_err(|e| e.to_string())?;
    }
    Ok(changes)
}

/// The two names in decomp-toolkit's "Symbol A (..) overlaps with symbol B (..)".
pub fn overlap_names(err: &str) -> Option<(String, String)> {
    let i = err.find(" overlaps with symbol ")?;
    let a = err[..i].rsplit("Symbol ").next()?.split(" (").next()?.trim().to_string();
    let b = err[i + " overlaps with symbol ".len()..].split(" (").next()?.trim().to_string();
    Some((a, b))
}

/// After dtk reported A overlapping B: drop whichever of them is a generic
/// name in the file (B first: the later one). False when neither can go.
pub fn drop_generic(path: &Path, a: &str, b: &str) -> Result<Option<String>, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    for n in [b, a] {
        if !crate::debug::generic_name(n) {
            continue;
        }
        let prefix = format!("{n} = ");
        if text.lines().any(|l| l.starts_with(&prefix)) {
            let mut out: String =
                text.lines().filter(|l| !l.starts_with(&prefix)).collect::<Vec<_>>().join("\n");
            if text.ends_with('\n') {
                out.push('\n');
            }
            fs::write(path, out).map_err(|e| e.to_string())?;
            return Ok(Some(n.to_string()));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_symbols_are_resolved() {
        let t = "\
fn_8011C130 = .text:0x8011C130; // type:function size:0x5C scope:global
PSMTXReorder = .text:0x8011C140; // type:function size:0x4C
Foo = .data:0x80200000; // type:object size:0x10
lbl_80200004 = .data:0x80200004; // type:object size:0x4
lbl_80200010 = .data:0x80200010; // type:object size:0x4
Bar = .data:0x80200010; // type:object size:0x4
fn_80003100 = .text:0x80003100; // type:function size:0x20
";
        let (out, changes) = fix_overlaps_text(t);
        assert!(out.contains("fn_8011C130 = .text:0x8011C130; // type:function size:0x10 scope:global"), "{out}");
        assert!(out.contains("PSMTXReorder = .text:0x8011C140; // type:function size:0x4C"));
        assert!(!out.contains("lbl_80200004"));
        assert!(!out.contains("lbl_80200010"));
        assert!(out.contains("Bar = ") && out.contains("Foo = ") && out.contains("fn_80003100"));
        assert_eq!(changes.len(), 3, "{changes:?}");
        // Nothing left to fix.
        assert!(fix_overlaps_text(&out).1.is_empty());
    }

    #[test]
    fn reads_dtk_overlap_message() {
        let e = "dtk.exe failed (exit code: 1): Caused by: | Symbol LastResetEnd (0x803ADFB8..0x803ADFC0) overlaps with symbol lbl_803ADFBC (0x803ADFBC..0x803ADFC0, align 1)";
        assert_eq!(overlap_names(e), Some(("LastResetEnd".into(), "lbl_803ADFBC".into())));
    }
}
