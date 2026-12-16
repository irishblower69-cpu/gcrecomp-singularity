//! Extra programs on a disc besides main.dol: executables inside .tgc files
//! (Nintendo's multi-game format used by bonus and demo discs) and loose .dol
//! files that a game boots with OSExec / a reboot. Each one is recompiled into
//! its own module of the game crate, and the runtime switches to it when the
//! game boots it.
//!
//! The assembled crate (recompiled/src) looks like:
//!   lib.rs        generated here: program table, active-program dispatch,
//!                 switchable SDK hook table
//!   p0.rs         main.dol      (+ game_image.bin)
//!   p<N>.rs       extra program (+ p<N>_image.bin)

use crate::library::{sha1_file, Game};
use std::fs;
use std::path::{Path, PathBuf};

pub const TGC_MAGIC: u32 = 0xAE0F_38A2;

#[derive(Clone, Debug)]
pub struct Extra {
    /// Module-safe name, e.g. "zlj_f".
    pub name: String,
    /// Where it was found on the disc ("zlj_f.tgc", "files/boot2.dol").
    pub source: String,
    /// The program, extracted to library/<ID>/programs/<name>.dol.
    pub dol: PathBuf,
    pub sha1: String,
    /// library/<ID>/programs/<name>.symbols.txt, if there is one.
    pub symbols: Option<PathBuf>,
}

fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn module_name(stem: &str) -> String {
    let s: String = stem
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    if s.starts_with(|c: char| c.is_ascii_digit()) {
        format!("p_{s}")
    } else {
        s
    }
}

/// The DOL inside a .tgc file: (offset, size) from its header.
pub fn tgc_dol(path: &Path) -> Option<(u64, usize)> {
    use std::io::Read;
    let mut h = [0u8; 0x40];
    fs::File::open(path).ok()?.read_exact(&mut h).ok()?;
    (be32(&h, 0) == TGC_MAGIC).then(|| (be32(&h, 0x1C) as u64, be32(&h, 0x20) as usize))
}

fn read_at(path: &Path, off: u64, len: usize) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = fs::File::open(path).ok()?;
    f.seek(SeekFrom::Start(off)).ok()?;
    let mut b = vec![0u8; len];
    f.read_exact(&mut b).ok()?;
    Some(b)
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut v: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    v.sort();
    for p in v {
        if p.is_dir() {
            walk(&p, out);
        } else {
            out.push(p);
        }
    }
}

/// Find, extract and de-duplicate the extra programs of a library game.
pub fn find(game: &Game) -> Vec<Extra> {
    let files = game.dir.join("files");
    let progs = game.dir.join("programs");
    let main_sha = sha1_file(&game.dol());
    let mut all = Vec::new();
    walk(&files, &mut all);
    let mut out: Vec<Extra> = Vec::new();
    for p in all {
        let ext = p
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let data = match ext.as_str() {
            "tgc" => tgc_dol(&p).and_then(|(o, n)| read_at(&p, o, n)),
            "dol" => fs::read(&p).ok(),
            _ => None,
        };
        let Some(data) = data.filter(|d| d.len() > 0x100) else { continue };
        let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let name = module_name(&stem);
        let dol = progs.join(format!("{name}.dol"));
        if fs::read(&dol).ok().as_deref() != Some(&data[..]) {
            let _ = fs::create_dir_all(&progs);
            if fs::write(&dol, &data).is_err() {
                continue;
            }
        }
        let sha1 = sha1_file(&dol);
        if sha1 == main_sha || out.iter().any(|e| e.sha1 == sha1) {
            let _ = fs::remove_file(&dol);
            continue;
        }
        let sym = progs.join(format!("{name}.symbols.txt"));
        out.push(Extra {
            name,
            source: p
                .strip_prefix(&files)
                .unwrap_or(&p)
                .to_string_lossy()
                .replace('\\', "/"),
            dol,
            sha1,
            symbols: sym.is_file().then_some(sym),
        });
    }
    out
}

/// Generated code of one program, turned into a module of the multi-program
/// crate: SDK hooks go through the crate's switchable table, and the data
/// image gets its own file name.
pub fn as_module(code: &str, image: &str) -> String {
    let code = code.replace("gcrecomp_core::runtime::hle::hook(", "crate::hook(");
    if image == "game_image.bin" {
        code
    } else {
        code.replace(
            "include_bytes!(\"game_image.bin\")",
            &format!("include_bytes!(\"{image}\")"),
        )
    }
}

/// Number of crates the recompiled REL modules are spread over
/// (`recompiled/rels/r0` .. `r15`).
pub const REL_SHARDS: usize = 16;

/// lib.rs of the multi-program crate. `progs` = (module, label, DOL SHA-1);
/// `rels`: the source has the REL module crates (`recompiled/rels`).
pub fn wrapper(progs: &[(String, String, String)], rels: bool) -> String {
    let mut s = String::from(
        "//! Generated by GCRecomp Studio: every program on the disc, recompiled.\n\
         //! The runtime switches the active program when the game boots another one.\n\
         #![allow(warnings, clippy::all, clippy::pedantic, clippy::nursery)]\n\n\
         use gcrecomp_core::runtime::context::CpuContext;\n\
         use gcrecomp_core::runtime::hle::HookFn;\n\
         use gcrecomp_core::runtime::memory::MemoryManager;\n\
         use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};\n\n",
    );
    for (m, _, _) in progs {
        s += &format!("#[path = \"{m}.rs\"]\npub mod {m};\n");
    }
    s += "\npub struct Program {\n    pub name: &'static str,\n    pub dol_sha1: &'static str,\n    \
          pub entry: u32,\n    pub symbols: &'static [(u32, &'static str)],\n    \
          pub patches: &'static [(&'static str, &'static [(u32, u32)])],\n    \
          pub load_image: fn(&mut MemoryManager),\n    \
          pub call: fn(u32, &mut CpuContext, &mut MemoryManager) -> anyhow::Result<Option<u32>>,\n}\n\n\
          pub static PROGRAMS: &[Program] = &[\n";
    for (m, label, sha) in progs {
        s += &format!(
            "    Program {{ name: {label:?}, dol_sha1: {sha:?}, entry: {m}::ENTRY_POINT, symbols: {m}::SYMBOLS, \
             patches: {m}::PATCHES, load_image: {m}::load_image, call: {m}::call_function_by_address }},\n"
        );
    }
    s += "];\n\n\
          pub use p0::{load_image, ENTRY_POINT, GAME_IMAGE, PATCHES, SYMBOLS};\n\n\
          /// Recompiled REL modules: one slice per crate in recompiled/rels.\n\
          pub static REL_SHARDS: &[&[gcrecomp_core::runtime::rel::Module]] = &[";
    if rels {
        for i in 0..REL_SHARDS {
            s += &format!("rels{i}::MODULES, ");
        }
    }
    s += "];\n\n\
          static ACTIVE: AtomicUsize = AtomicUsize::new(0);\n\n\
          /// Make program `i` of [`PROGRAMS`] the one that runs.\n\
          pub fn set_active(i: usize) {\n    ACTIVE.store(i.min(PROGRAMS.len() - 1), Ordering::Relaxed);\n}\n\n\
          pub fn active() -> &'static Program {\n    &PROGRAMS[ACTIVE.load(Ordering::Relaxed)]\n}\n\n\
          pub fn call_function_by_address(address: u32, ctx: &mut CpuContext, memory: &mut MemoryManager) -> anyhow::Result<Option<u32>> {\n    \
          (active().call)(address, ctx, memory)\n}\n\n\
          const HOOK_BASE: u32 = 0x8000_0000;\n\
          const HOOK_SPAN: usize = 0x0180_0000 / 4;\n\
          static HOOKS: AtomicPtr<Vec<Option<HookFn>>> = AtomicPtr::new(std::ptr::null_mut());\n\n\
          /// Install the SDK replacements for the active program (by symbol name).\n\
          /// Returns how many were installed. Replaces the previous program's table.\n\
          pub fn install_hooks(handlers: &std::collections::HashMap<&str, HookFn>) -> usize {\n    \
          let mut table: Vec<Option<HookFn>> = vec![None; HOOK_SPAN];\n    let mut n = 0;\n    \
          for &(addr, name) in active().symbols {\n        \
          if let (Some(f), Some(slot)) = (handlers.get(name), table.get_mut((addr.wrapping_sub(HOOK_BASE) / 4) as usize)) {\n            \
          *slot = Some(*f);\n            n += 1;\n        }\n    }\n    \
          // The old table is leaked on purpose: other threads may still be reading it.\n    \
          HOOKS.store(Box::into_raw(Box::new(table)), Ordering::Release);\n    n\n}\n\n\
          /// Called at the top of every generated function.\n\
          #[inline(always)]\n\
          pub fn hook(addr: u32, ctx: &mut CpuContext, memory: &mut MemoryManager) -> bool {\n    \
          if gcrecomp_core::runtime::tools::enter(addr, ctx, memory) {\n        return true;\n    }\n    \
          let p = HOOKS.load(Ordering::Acquire);\n    if p.is_null() {\n        return false;\n    }\n    \
          match unsafe { &*p }.get((addr.wrapping_sub(HOOK_BASE) / 4) as usize) {\n        \
          Some(Some(f)) => f(ctx, memory),\n        _ => false,\n    }\n}\n";
    s
}

// --- Names for programs nobody published symbols for --------------------------
//
// Games link the same SDK and library code. A function's instructions, with
// the fields the linker fills in (branch targets, address halves, offsets)
// masked out, identify it across games. Every library game with named
// symbols contributes a signature database; an unnamed program's functions
// (boundaries from decomp-toolkit) get the names whose signature they match.

/// One instruction with its relocatable fields cleared.
fn mask(w: u32) -> u32 {
    match w >> 26 {
        18 => w & 0xFC00_0003,                    // b / bl: target
        16 => w & 0xFFFF_0003,                    // bc: displacement
        14 | 15 | 24 | 25 => w & 0xFFFF_0000,     // addi addis ori oris: address halves
        32..=55 | 56 | 57 | 60 | 61 => w & 0xFFFF_0000, // loads/stores: offsets
        _ => w,
    }
}

fn signature(code: &[u8]) -> u64 {
    use std::hash::Hasher;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    h.write_usize(code.len());
    for w in code.chunks_exact(4) {
        h.write_u32(mask(u32::from_be_bytes([w[0], w[1], w[2], w[3]])));
    }
    h.finish()
}

/// (name, address, size) of every function in a symbols.txt.
fn functions(symbols: &str) -> Vec<(String, u32, u32)> {
    symbols
        .lines()
        .filter(|l| l.contains("type:function"))
        .filter_map(|l| {
            let (name, rest) = l.split_once(" = ")?;
            let addr = u32::from_str_radix(rest.split_once(":0x")?.1.split(';').next()?.trim(), 16).ok()?;
            let size = u32::from_str_radix(rest.split_once("size:0x")?.1.split_whitespace().next()?, 16).ok()?;
            Some((name.trim().to_string(), addr, size))
        })
        .collect()
}

fn unnamed(n: &str) -> bool {
    n.starts_with("fn_") || n.starts_with("func_") || n.starts_with("zz_") || n.starts_with("sub_")
}

fn code_of<'a>(img: &'a (u32, Vec<u8>), addr: u32, size: u32) -> Option<&'a [u8]> {
    let at = addr.checked_sub(img.0)? as usize;
    img.1.get(at..at + size as usize)
}

/// Signature -> name, from every named function of every library game.
/// Signatures that mean different names in different games are dropped.
pub fn signature_db(games: &[Game]) -> std::collections::HashMap<u64, String> {
    let mut db: std::collections::HashMap<u64, Option<String>> = Default::default();
    for g in games {
        let (Some(sym), Ok(dol)) = (g.symbols.as_ref(), fs::read(g.dol())) else { continue };
        let Some(img) = crate::ops::flat_image(&dol) else { continue };
        for (name, addr, size) in functions(&fs::read_to_string(sym).unwrap_or_default()) {
            if unnamed(&name) || size < 16 {
                continue;
            }
            let Some(code) = code_of(&img, addr, size) else { continue };
            db.entry(signature(code))
                .and_modify(|v| {
                    if v.as_deref() != Some(name.as_str()) {
                        *v = None;
                    }
                })
                .or_insert(Some(name));
        }
    }
    db.into_iter().filter_map(|(k, v)| Some((k, v?))).collect()
}

/// Rename the unnamed functions of `symbols` (for `dol`) that match the
/// database. Returns the new text and how many were named.
pub fn apply_signatures(
    symbols: &str,
    dol: &[u8],
    db: &std::collections::HashMap<u64, String>,
) -> (String, usize) {
    let Some(img) = crate::ops::flat_image(dol) else { return (symbols.to_string(), 0) };
    let mut used = std::collections::HashSet::new();
    let mut n = 0;
    let out: Vec<String> = symbols
        .lines()
        .map(|l| {
            let Some((name, addr, size)) = functions(l).pop() else { return l.to_string() };
            if !unnamed(&name) {
                return l.to_string();
            }
            match code_of(&img, addr, size).and_then(|c| db.get(&signature(c))) {
                Some(new) if used.insert(new.clone()) => {
                    n += 1;
                    let rest = l.split_once(" = ").map_or("", |p| p.1);
                    format!("{new} = {rest}")
                }
                _ => l.to_string(),
            }
        })
        .collect();
    (out.join("\n") + "\n", n)
}

/// Symbols for an extra program: programs/<name>.symbols.txt if someone put
/// one there; otherwise decomp-toolkit finds its functions and the signature
/// database names what it can.
pub fn ensure_symbols(
    ctx: &crate::jobs::Ctx,
    root: &Path,
    game: &Game,
    e: &Extra,
    out: &Path,
) -> Result<Option<PathBuf>, String> {
    if let Some(s) = &e.symbols {
        return Ok(Some(s.clone()));
    }
    if crate::tools::find(root, "dtk").is_none() {
        ctx.log("decomp-toolkit isn't installed: the extra program is recompiled by scanning, without SDK names");
        return Ok(None);
    }
    let input = crate::ops::Input {
        id: format!("{}_{}", game.id, e.name),
        title: e.source.clone(),
        dol: e.dol.clone(),
        symbols: None,
        game: None,
    };
    let opts = crate::ops::DecompileOptions { asm: true, c: false, feed_library: false };
    crate::ops::decompile(ctx, root, &input, out, &opts)?;
    let found = out
        .join(format!("{}-decomp", input.id))
        .join("config")
        .join(&input.id)
        .join("symbols.txt");
    let text = fs::read_to_string(&found).map_err(|err| format!("{}: {err}", found.display()))?;
    let games = crate::library::scan(root);
    let db = signature_db(&games);
    let dol = fs::read(&e.dol).map_err(|err| err.to_string())?;
    let (named, n) = apply_signatures(&text, &dol, &db);
    let total = functions(&named).len();
    ctx.log(format!(
        "{}: {total} functions, {n} named from other games' symbols ({} signatures)",
        e.name,
        db.len()
    ));
    let dst = game.dir.join("programs").join(format!("{}.symbols.txt", e.name));
    fs::write(&dst, named).map_err(|err| err.to_string())?;
    Ok(Some(dst))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signatures_ignore_relocated_fields() {
        // bl to different targets, lis/addi of different addresses: same signature.
        let a = [0x4800_1235u32, 0x3C60_8012, 0x3863_4560, 0x4E80_0020];
        let b = [0x4800_0F01u32, 0x3C60_8034, 0x3863_0010, 0x4E80_0020];
        let c = [0x4800_0F01u32, 0x3C60_8034, 0x3864_0010, 0x4E80_0020]; // other register
        let bytes = |w: &[u32]| w.iter().flat_map(|x| x.to_be_bytes()).collect::<Vec<u8>>();
        assert_eq!(signature(&bytes(&a)), signature(&bytes(&b)));
        assert_ne!(signature(&bytes(&a)), signature(&bytes(&c)));
    }

    #[test]
    fn module_names_are_rust_identifiers() {
        assert_eq!(module_name("zlj_f"), "zlj_f");
        assert_eq!(module_name("S-Zelda.v2"), "s_zelda_v2");
        assert_eq!(module_name("1080"), "p_1080");
    }

    #[test]
    fn module_rewrite_routes_hooks_and_image() {
        let code = "if gcrecomp_core::runtime::hle::hook(0x80003100u32, ctx, memory) {}\n\
                    pub static GAME_IMAGE: &[u8] = include_bytes!(\"game_image.bin\");";
        let m = as_module(code, "p1_image.bin");
        assert!(m.contains("crate::hook(0x80003100u32"));
        assert!(m.contains("include_bytes!(\"p1_image.bin\")"));
        let w = wrapper(&[("p0".into(), "main.dol".into(), "aa".into())], false);
        assert!(w.contains("pub static REL_SHARDS: &[&[gcrecomp_core::runtime::rel::Module]] = &[];"));
        let r = wrapper(&[("p0".into(), "main.dol".into(), "aa".into())], true);
        assert!(r.contains("rels0::MODULES, ") && r.contains("rels15::MODULES, "));
        assert!(w.contains("#[path = \"p0.rs\"]\npub mod p0;"));
        assert!(w.contains("pub fn install_hooks"));
        // For the runtime's test stub crate: GCSTUDIO_WRAPPER_OUT=<lib.rs path>.
        if let Ok(p) = std::env::var("GCSTUDIO_WRAPPER_OUT") {
            std::fs::write(p, &w).unwrap();
        }
    }
}
