//! The asset library: one folder per game (library/<GAMEID>/) holding everything
//! the decompiler and recompiler need, so nothing has to be hunted down later:
//!
//!   disc.iso            the disc image (ISO; converted from RVZ etc. if needed)
//!   sys/                boot.bin, bi2.bin, apploader.img, main.dol, fst.bin
//!   files/              the disc's file system (models, textures, audio, ...)
//!   symbols.txt         function/data symbols (from a decomp project or Decompile)
//!   splits.txt          (when known) object boundaries
//!   patches/*.ini       Dolphin game settings / AR codes; *-switches.ini = runtime
//!                       switchable patches compiled into the recompiled game
//!   game.ini            what was found and where it came from

use crate::disc::{self, DiscInfo};
use crate::jobs::Ctx;
use crate::tools;
use sha1::{Digest, Sha1};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Debug, Default)]
pub struct Game {
    pub id: String,
    pub title: String,
    pub revision: u8,
    pub dir: PathBuf,
    /// ISO the native game can run from.
    pub disc: Option<PathBuf>,
    pub dol_sha1: String,
    pub symbols: Option<PathBuf>,
    pub symbols_from: String,
    pub patches: Vec<PathBuf>,
    pub switches: Option<PathBuf>,
    pub switch_names: String,
    pub file_count: usize,
}

impl Game {
    pub fn dol(&self) -> PathBuf {
        self.dir.join("sys").join("main.dol")
    }

    pub fn label(&self) -> String {
        let rev = if self.revision > 0 {
            format!(" (Rev {})", self.revision)
        } else {
            String::new()
        };
        format!("{} - {}{rev}", self.id, self.title)
    }
}

/// Folders never worth descending into when searching for assets.
pub fn skip_dir(name: &str) -> bool {
    name.starts_with('.')
        || name.starts_with("target")
        || matches!(
            name,
            "node_modules"
                | "build"
                | "files"
                | "asm"
                | "obj"
                | "src"
                | "include"
                | "appdata"
                | "windows"
                | "program files"
                | "$recycle.bin"
                | "library"
                | "tools"
                | "source"
                // Read through its index instead (gcdata.rs).
                | "gcdata"
        )
}

pub fn library_dir(root: &Path) -> PathBuf {
    root.join("library")
}

fn read_ini(path: &Path) -> BTreeMap<String, String> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect()
}

/// Load one library entry.
pub fn load(dir: &Path) -> Option<Game> {
    let ini = read_ini(&dir.join("game.ini"));
    let id = ini.get("id")?.clone();
    let get = |k: &str| ini.get(k).cloned().unwrap_or_default();
    let disc = match get("disc") {
        d if d.is_empty() => None,
        d => {
            let p = PathBuf::from(&d);
            Some(if p.is_absolute() { p } else { dir.join(p) })
        }
    };
    let mut patches = Vec::new();
    let mut switches = None;
    if let Ok(rd) = fs::read_dir(dir.join("patches")) {
        let mut v: Vec<_> = rd.flatten().map(|e| e.path()).collect();
        v.sort();
        for p in v {
            if disc::ext(&p) != "ini" {
                continue;
            }
            if disc::file_name(&p).ends_with("-switches.ini") {
                switches.get_or_insert(p);
            } else {
                patches.push(p);
            }
        }
    }
    let symbols = Some(dir.join("symbols.txt")).filter(|p| p.is_file());
    Some(Game {
        title: get("title"),
        revision: get("revision").parse().unwrap_or(0),
        disc: disc.filter(|p| p.is_file()),
        dol_sha1: get("dol_sha1"),
        symbols,
        symbols_from: get("symbols_from"),
        switch_names: switches.as_deref().map(switch_names).unwrap_or_default(),
        switches,
        patches,
        file_count: get("files").parse().unwrap_or(0),
        dir: dir.to_path_buf(),
        id,
    })
}

/// All games in the library.
pub fn scan(root: &Path) -> Vec<Game> {
    let mut v: Vec<Game> = fs::read_dir(library_dir(root))
        .map(|rd| rd.flatten().filter_map(|e| load(&e.path())).collect())
        .unwrap_or_default();
    v.sort_by(|a, b| a.id.cmp(&b.id));
    v
}

fn save(g: &Game) -> Result<(), String> {
    let disc = g
        .disc
        .as_ref()
        .map(|d| {
            d.strip_prefix(&g.dir)
                .unwrap_or(d)
                .to_string_lossy()
                .to_string()
        })
        .unwrap_or_default();
    let text = format!(
        "id={}\ntitle={}\nrevision={}\ndisc={}\ndol_sha1={}\nsymbols_from={}\nfiles={}\n",
        g.id, g.title, g.revision, disc, g.dol_sha1, g.symbols_from, g.file_count
    );
    fs::write(g.dir.join("game.ini"), text).map_err(|e| e.to_string())
}

/// Public GameCube decompilation projects with symbols for a game ID:
/// (game ID, GitHub repo, "<branch>/<config folder>").
pub const ONLINE_SYMBOLS: &[(&str, &str, &str)] = &[
    ("GALE01", "doldecomp/melee", "master/config/GALE01"),
    ("GZLE01", "zeldaret/tww", "main/config/GZLE01"),
    ("GZ2E01", "zeldaret/tp", "main/config/GZ2E01"),
    (
        "GMPE01",
        "mariopartyrd/marioparty4",
        "main/config/GMPE01_00",
    ),
    ("GMSE01", "doldecomp/sms", "main/config/GMSE01"),
    ("GMSJ01", "doldecomp/sms", "main/config/GMSJ01"),
    ("GPIE01", "projectPiki/pikmin", "main/config/GPIE01_01"),
    ("GPVE01", "projectPiki/pikmin2", "main/config/GPVE01"),
    (
        "GUNE5D",
        "sabishii-bit/Gauntlet-Dark-Legacy-Decompilation",
        "main/config/GUNE5D",
    ),
];

pub fn online_source(id: &str) -> Option<(&'static str, &'static str)> {
    ONLINE_SYMBOLS
        .iter()
        .find(|e| e.0 == id)
        .map(|e| (e.1, e.2))
}

fn http_text(url: &str) -> Result<String, String> {
    ureq::get(url)
        .set("User-Agent", crate::tools::UA)
        .call()
        .map_err(|e| format!("{url}: {e}"))?
        .into_string()
        .map_err(|e| format!("{url}: {e}"))
}

/// Download symbols.txt (+ splits.txt) from the game's public decomp project,
/// after checking that the project targets this exact main.dol.
pub fn fetch_online_symbols(ctx: &Ctx, g: &Game) -> Result<String, String> {
    let (repo, path) = online_source(&g.id)
        .ok_or_else(|| format!("No known public decomp project for {}", g.id))?;
    let base = format!("https://raw.githubusercontent.com/{repo}/{path}");
    ctx.log(format!("Checking {base}/config.yml"));
    let cfg = http_text(&format!("{base}/config.yml"))?;
    let hash = cfg
        .lines()
        .find_map(|l| l.trim().strip_prefix("hash:"))
        .map(|h| h.trim().to_lowercase());
    match &hash {
        Some(h) if *h != g.dol_sha1 => {
            return Err(format!(
                "github.com/{repo} is for a different version of this game (its main.dol \
                 SHA-1 is {h}, yours is {})",
                g.dol_sha1
            ))
        }
        Some(_) => ctx.log("The project's main.dol hash matches this disc."),
        None => ctx.log("The project lists no hash; names may not fit perfectly."),
    }
    let tmp = g.dir.join("symbols.download");
    crate::tools::download(ctx, &format!("{base}/symbols.txt"), &tmp)?;
    let funcs = fs::read_to_string(&tmp)
        .map(|t| t.lines().filter(|l| l.contains("type:function")).count())
        .unwrap_or(0);
    if funcs == 0 {
        let _ = fs::remove_file(&tmp);
        return Err("the downloaded symbols.txt has no functions".into());
    }
    fs::rename(&tmp, g.dir.join("symbols.txt")).map_err(|e| e.to_string())?;
    match crate::tools::download(
        ctx,
        &format!("{base}/splits.txt"),
        &g.dir.join("splits.txt"),
    ) {
        Ok(()) => ctx.log("Got splits.txt (object/file boundaries) too."),
        Err(_) => {
            let _ = fs::remove_file(g.dir.join("splits.txt"));
        }
    }
    let mut g = g.clone();
    g.symbols_from = format!("github.com/{repo}");
    save(&g)?;
    Ok(format!(
        "{}: {funcs} named functions from github.com/{repo}",
        g.id
    ))
}

/// Give a library game a symbols file (e.g. one Decompile generated).
pub fn set_symbols(g: &Game, symbols: &Path, from: &str) -> Result<(), String> {
    fs::copy(symbols, g.dir.join("symbols.txt")).map_err(|e| e.to_string())?;
    let splits = symbols.with_file_name("splits.txt");
    if splits.is_file() {
        let _ = fs::copy(&splits, g.dir.join("splits.txt"));
    }
    let mut g = g.clone();
    g.symbols_from = from.to_string();
    save(&g)
}

/// One function from a CodeWarrior linker map: (address, size, name).
type MapFn = (u32, u32, String);

/// Functions in a CodeWarrior `.map` file's ".text section layout" (and
/// `.init`): lines like `  000139f8 0000c8 800191b8  4 DVDOpen \tdvd.a dvdfs.c`.
/// Object-start lines (`.text`), UNUSED entries and local labels are skipped.
pub fn parse_cw_map(text: &str) -> Vec<MapFn> {
    let mut out = Vec::new();
    let mut code = false;
    for l in text.lines() {
        if let Some(sec) = l.trim().strip_suffix(" section layout") {
            code = matches!(sec.trim(), ".text" | ".init");
            continue;
        }
        if !code {
            continue;
        }
        let mut it = l.split_whitespace();
        let (Some(_off), Some(size), Some(addr), Some(_align), Some(name)) =
            (it.next(), it.next(), it.next(), it.next(), it.next())
        else {
            continue;
        };
        let (Ok(size), Ok(addr)) = (
            u32::from_str_radix(size, 16),
            u32::from_str_radix(addr, 16),
        ) else {
            continue;
        };
        if size == 0 || addr < 0x8000_0000 || name.starts_with('.') || name.starts_with('@') {
            continue;
        }
        if name.contains(['=', ';']) {
            continue;
        }
        out.push((addr, size, name.to_string()));
    }
    out
}

/// Executable sections of a DOL: (address, size).
fn dol_text(dol: &[u8]) -> Vec<(u32, u32)> {
    let be = |o: usize| u32::from_be_bytes([dol[o], dol[o + 1], dol[o + 2], dol[o + 3]]);
    if dol.len() < 0x100 {
        return Vec::new();
    }
    (0..7)
        .map(|i| (be(0x48 + i * 4), be(0x90 + i * 4)))
        .filter(|&(_, s)| s > 0)
        .collect()
}

/// Linker maps shipped on the disc (many games left them in): pick the one
/// that describes this DOL and use its names. Existing symbols.txt entries
/// keep their boundaries and get the map's name where the address matches;
/// with no symbols.txt one is written from the map. Returns names applied.
pub fn apply_disc_map(ctx: &Ctx, game: &mut Game) -> Result<usize, String> {
    let dol = fs::read(game.dol()).unwrap_or_default();
    let text = dol_text(&dol);
    let in_text = |a: u32| text.iter().any(|&(s, n)| a >= s && a < s + n);
    let mut maps = Vec::new();
    collect_maps(&game.dir.join("files"), 2, &mut maps);
    let mut best: Option<(PathBuf, Vec<MapFn>)> = None;
    for m in maps {
        let Ok(t) = fs::read(&m) else { continue };
        let fns = parse_cw_map(&String::from_utf8_lossy(&t));
        if fns.len() < 16 {
            continue;
        }
        let hits = fns.iter().filter(|f| in_text(f.0) && in_text(f.0 + f.1 - 1)).count();
        // A map from another build (e.g. the debug one) points outside the code.
        if hits * 100 < fns.len() * 98 {
            ctx.log(format!("{} doesn't match this DOL; skipped", m.display()));
            continue;
        }
        if best.as_ref().map_or(true, |b| fns.len() > b.1.len()) {
            best = Some((m, fns));
        }
    }
    let Some((map, fns)) = best else { return Ok(0) };
    let by_addr: BTreeMap<u32, &MapFn> = fns.iter().map(|f| (f.0, f)).collect();
    let sym = game.dir.join("symbols.txt");
    let mut renamed = 0;
    let out = match fs::read_to_string(&sym) {
        Ok(old) => {
            // Existing (decomp-toolkit) symbols: rename unnamed functions.
            let mut seen = std::collections::HashSet::new();
            let mut lines: Vec<String> = Vec::new();
            for l in old.lines() {
                let mut line = l.to_string();
                if let Some((name, rest)) = l.split_once(" = ") {
                    let addr = rest
                        .split(':')
                        .nth(1)
                        .and_then(|a| a.split(';').next())
                        .and_then(|a| u32::from_str_radix(a.trim().trim_start_matches("0x"), 16).ok());
                    if let Some(a) = addr {
                        seen.insert(a);
                        let unnamed = name.starts_with("fn_") || name.starts_with("func_");
                        if let (true, true, Some(f)) =
                            (unnamed, l.contains("type:function"), by_addr.get(&a))
                        {
                            line = format!("{} = {rest}", f.2);
                            renamed += 1;
                        }
                    }
                }
                lines.push(line);
            }
            // Functions decomp-toolkit didn't find.
            for f in &fns {
                if !seen.contains(&f.0) {
                    lines.push(format!(
                        "{} = {}:0x{:08X}; // type:function size:0x{:X} scope:global",
                        f.2,
                        crate::symmatch::code_section(&text, f.0),
                        f.0,
                        f.1
                    ));
                    renamed += 1;
                }
            }
            lines.join("\n") + "\n"
        }
        Err(_) => {
            renamed = fns.len();
            fns.iter()
                .map(|f| {
                    format!(
                        "{} = {}:0x{:08X}; // type:function size:0x{:X} scope:global\n",
                        f.2,
                        crate::symmatch::code_section(&text, f.0),
                        f.0,
                        f.1
                    )
                })
                .collect()
        }
    };
    if renamed == 0 {
        return Ok(0);
    }
    fs::write(&sym, out).map_err(|e| e.to_string())?;
    game.symbols = Some(sym);
    let from = format!("disc map {}", disc::file_name(&map));
    if !game.symbols_from.contains(&from) {
        game.symbols_from = if game.symbols_from.is_empty() {
            from
        } else {
            format!("{} + {from}", game.symbols_from)
        };
    }
    save(game)?;
    ctx.log(format!(
        "Symbols: {renamed} function names from the disc's {}",
        map.display()
    ));
    Ok(renamed)
}

fn collect_maps(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            if depth > 0 {
                collect_maps(&p, depth - 1, out);
            }
        } else if p
            .extension()
            .is_some_and(|x| x.eq_ignore_ascii_case("map"))
        {
            out.push(p);
        }
    }
}

/// Names of the AR/Gecko codes in a Dolphin-style INI ("$Name" lines).
pub fn switch_names(ini: &Path) -> String {
    let text = fs::read_to_string(ini).unwrap_or_default();
    let mut names: Vec<String> = Vec::new();
    for l in text.lines() {
        if let Some(n) = l.trim().strip_prefix('$') {
            let n = n.trim().to_string();
            if !names.contains(&n) {
                names.push(n);
            }
        }
    }
    names.join(",")
}

pub fn sha1_file(p: &Path) -> String {
    fs::read(p)
        .map(|d| {
            Sha1::digest(&d)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect()
        })
        .unwrap_or_default()
}

pub struct ImportOptions {
    /// Copy the disc image into the library (needed to run the native game).
    pub copy_disc: bool,
    /// Extract the disc's file system into files/.
    pub extract_files: bool,
}

/// Import a disc image (any format) or a bare main.dol into the library.
pub fn import(
    ctx: &Ctx,
    root: &Path,
    src: &Path,
    opts: &ImportOptions,
    search: &[PathBuf],
) -> Result<String, String> {
    import_game(ctx, root, src, opts, search).map(|g| format!("{} added to the library", g.label()))
}

/// Copy a folder tree (files that already exist with the same size are kept).
fn copy_tree(src: &Path, dst: &Path) -> Result<usize, String> {
    let mut n = 0;
    fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    for e in fs::read_dir(src).map_err(|e| e.to_string())?.flatten() {
        let (s, d) = (e.path(), dst.join(e.file_name()));
        if s.is_dir() {
            n += copy_tree(&s, &d)?;
        } else if fs::metadata(&d).map(|m| m.len()).ok() != fs::metadata(&s).map(|m| m.len()).ok() {
            fs::copy(&s, &d).map_err(|e| format!("{}: {e}", s.display()))?;
            n += 1;
        }
    }
    Ok(n)
}

/// Import a disc image, archive or .dol into the library and return the game.
pub fn import_game(
    ctx: &Ctx,
    root: &Path,
    src: &Path,
    opts: &ImportOptions,
    search: &[PathBuf],
) -> Result<Game, String> {
    let lib = library_dir(root);
    fs::create_dir_all(&lib).map_err(|e| e.to_string())?;
    if disc::ARCHIVE_EXTS.contains(&disc::ext(src).as_str()) {
        let tmp = lib.join("_unpack");
        let _ = fs::remove_dir_all(&tmp);
        let inner = disc::unpack_disc(ctx, root, src, &tmp)?;
        let r = import_game(ctx, root, &inner, opts, search);
        let _ = fs::remove_dir_all(&tmp);
        return r;
    }
    let mut game;
    if disc::ext(src) == "dol" {
        // A loose executable. Work out which game it is: a boot.bin next to it
        // (an extracted disc's sys\ folder), else its SHA-1 against every decomp
        // project's config.yml in gcdata, else the folder name.
        let sys = src.parent().map(Path::to_path_buf).unwrap_or_default();
        let header = fs::read(sys.join("boot.bin")).ok().and_then(|h| disc::parse_header(&h));
        let known = crate::gcdata::find_by_sha1(root, &sha1_file(src));
        let fallback = || {
            sys.file_name()
                .map(|n| n.to_string_lossy().to_uppercase())
                .unwrap_or_else(|| "DOL".into())
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .take(16)
                .collect::<String>()
        };
        let id = header
            .as_ref()
            .map(|h| h.id.clone())
            .or_else(|| known.as_ref().map(|c| c.game_id()))
            .unwrap_or_else(fallback);
        match (&header, &known) {
            (Some(h), _) => ctx.log(format!("{}: {} (from boot.bin next to the DOL)", h.id, h.title)),
            (None, Some(c)) => ctx.log(format!("{id}: recognised by SHA-1 ({} decomp, config {})", c.project, c.name)),
            _ => ctx.log(format!("{id}: unknown DOL (no boot.bin, no decomp project matches its SHA-1)")),
        }
        let dir = lib.join(&id);
        fs::create_dir_all(dir.join("sys")).map_err(|e| e.to_string())?;
        fs::copy(src, dir.join("sys/main.dol")).map_err(|e| e.to_string())?;
        // The rest of an extracted disc: sys\*.bin/img and the files\ folder.
        for f in ["boot.bin", "bi2.bin", "apploader.img", "fst.bin"] {
            if sys.join(f).is_file() {
                let _ = fs::copy(sys.join(f), dir.join("sys").join(f));
            }
        }
        let files = sys.parent().map(|p| p.join("files")).filter(|p| p.is_dir());
        if let (Some(files), true) = (files, opts.extract_files) {
            ctx.progress(0.0, "Copying the game's files");
            let n = copy_tree(&files, &dir.join("files"))?;
            ctx.log(format!("Files: {n} copied from {}", files.display()));
        }
        game = match header {
            Some(h) => from_info(h, dir),
            None => Game {
                title: known
                    .as_ref()
                    .map(|c| format!("{} ({})", c.project, c.name))
                    .unwrap_or_else(|| disc::file_name(src)),
                id,
                dir,
                ..Game::default()
            },
        };
    } else if let Some(info) = disc::read_info(src) {
        let dir = lib.join(&info.id);
        ctx.log(format!("{} - {} -> {}", info.id, info.title, dir.display()));
        disc::extract_gcm(ctx, src, &dir, opts.extract_files)?;
        let disc_path = if opts.copy_disc {
            let dst = dir.join("disc.iso");
            if !same_file(src, &dst) {
                disc::copy_with_progress(ctx, src, &dst)?;
            }
            dst
        } else {
            src.to_path_buf()
        };
        game = from_info(info, dir);
        game.disc = Some(disc_path);
    } else if let Some((info, iso)) = {
        // Compressed formats: rebuilt into an ISO with nod (built in).
        let iso = lib.join(format!("_import-{}.iso", std::process::id()));
        match disc::to_iso(ctx, src, &iso) {
            Ok(info) => Some((info, iso)),
            Err(e) => {
                let _ = fs::remove_file(&iso);
                ctx.log(format!("Built-in disc reader: {e}; trying decomp-toolkit"));
                None
            }
        }
    } {
        let dir = lib.join(&info.id);
        ctx.log(format!("{} - {} -> {}", info.id, info.title, dir.display()));
        disc::extract_gcm(ctx, &iso, &dir, opts.extract_files)?;
        let disc_path = if opts.copy_disc {
            let dst = dir.join("disc.iso");
            fs::rename(&iso, &dst)
                .or_else(|_| fs::copy(&iso, &dst).map(|_| ()).and_then(|_| fs::remove_file(&iso)))
                .map_err(|e| e.to_string())?;
            dst
        } else {
            let _ = fs::remove_file(&iso);
            src.to_path_buf()
        };
        game = from_info(info, dir);
        game.disc = Some(disc_path);
    } else {
        // Fallback: decomp-toolkit reads them all too.
        let dtk = tools::find(root, "dtk")
            .ok_or("This disc format needs decomp-toolkit. Install it on the Dependencies page.")?;
        let tmp = lib.join("_import");
        let _ = fs::remove_dir_all(&tmp);
        ctx.progress(0.0, "Extracting with decomp-toolkit");
        ctx.run(
            Command::new(&dtk)
                .arg("disc")
                .arg("extract")
                .arg(src)
                .arg(&tmp),
        )?;
        let boot = fs::read(tmp.join("sys/boot.bin")).map_err(|e| format!("extract: {e}"))?;
        let info = disc::parse_header(&boot).ok_or("extracted disc has no valid header")?;
        let dir = lib.join(&info.id);
        if dir.exists() {
            for sub in ["sys", "files"] {
                let _ = fs::remove_dir_all(dir.join(sub));
            }
        }
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        for sub in ["sys", "files"] {
            if tmp.join(sub).exists() {
                fs::rename(tmp.join(sub), dir.join(sub)).map_err(|e| e.to_string())?;
            }
        }
        let _ = fs::remove_dir_all(&tmp);
        if !opts.extract_files {
            let _ = fs::remove_dir_all(dir.join("files"));
        }
        game = from_info(info, dir);
        if opts.copy_disc {
            let iso = game.dir.join("disc.iso");
            ctx.progress(0.0, "Converting to ISO");
            ctx.run(
                Command::new(&dtk)
                    .arg("disc")
                    .arg("convert")
                    .arg(src)
                    .arg(&iso),
            )?;
            game.disc = Some(iso);
        }
    }
    game.file_count = count_files(&game.dir.join("files"));
    game.dol_sha1 = sha1_file(&game.dol());
    save(&game)?;
    ctx.log(format!("main.dol SHA-1 {}", game.dol_sha1));
    gather_assets(ctx, root, &mut game, search)?;
    Ok(game)
}

fn from_info(info: DiscInfo, dir: PathBuf) -> Game {
    Game {
        id: info.id,
        title: info.title,
        revision: info.revision,
        dir,
        ..Game::default()
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn count_files(dir: &Path) -> usize {
    let Ok(rd) = fs::read_dir(dir) else { return 0 };
    rd.flatten()
        .map(|e| {
            if e.path().is_dir() {
                count_files(&e.path())
            } else {
                1
            }
        })
        .sum()
}

/// Where Dolphin keeps per-game settings on this PC (besides portable installs
/// found by the folder search).
fn dolphin_user_dirs() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(home) = std::env::var("USERPROFILE") {
        v.push(
            Path::new(&home)
                .join("Documents")
                .join("Dolphin Emulator")
                .join("GameSettings"),
        );
    }
    if let Ok(app) = std::env::var("APPDATA") {
        v.push(
            Path::new(&app)
                .join("Dolphin Emulator")
                .join("GameSettings"),
        );
    }
    v
}

struct Found {
    /// (symbols.txt, matching config.yml hash?)
    symbols: Vec<(PathBuf, bool)>,
    settings_dirs: Vec<PathBuf>,
}

fn search_tree(dir: &Path, depth: u32, id: &str, sha1: &str, f: &mut Found) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        if !ft.is_dir() {
            continue;
        }
        let name = e.file_name().to_string_lossy().to_string();
        let p = e.path();
        if name.eq_ignore_ascii_case("config") {
            let sym = p.join(id).join("symbols.txt");
            if sym.is_file() {
                let cfg = fs::read_to_string(p.join(id).join("config.yml")).unwrap_or_default();
                let matches = !sha1.is_empty() && cfg.to_lowercase().contains(sha1);
                f.symbols.push((sym, matches));
            }
            continue;
        }
        if name == "GameSettings" {
            f.settings_dirs.push(p);
            continue;
        }
        if depth > 0 && !skip_dir(&name.to_lowercase()) {
            search_tree(&p, depth - 1, id, sha1, f);
        }
    }
}

/// Find this game's symbols (decomp projects) and Dolphin patches on this PC and
/// copy them into the library entry; add the recompiler's switchable patches.
pub fn gather_assets(ctx: &Ctx, root: &Path, game: &mut Game, search: &[PathBuf]) -> Result<(), String> {
    ctx.progress(0.0, "Looking up the shared GameCube data (gcdata)");
    let mut found = Found {
        symbols: Vec::new(),
        settings_dirs: dolphin_user_dirs(),
    };
    // The shared data tree first: decomp configs for this game ID (the one whose
    // config.yml names this DOL wins), and Dolphin's GameSettings patches.
    for (c, matches) in crate::gcdata::find_for(root, &game.id, &game.dol_sha1) {
        found.symbols.push((c.symbols, matches));
    }
    let gs = crate::gcdata::game_settings(root);
    if gs.is_dir() {
        found.settings_dirs.push(gs);
    }
    let data = crate::gcdata::dir(root);
    for (i, dir) in search.iter().filter(|d| !d.starts_with(&data)).enumerate() {
        ctx.check()?;
        ctx.progress(
            i as f32 / search.len().max(1) as f32,
            format!("Searching {}", dir.display()),
        );
        search_tree(dir, 7, &game.id, &game.dol_sha1, &mut found);
    }
    ctx.clear_progress();

    // Symbols: prefer a decomp project whose config.yml names this exact DOL.
    if game.symbols.is_none() || game.symbols_from.is_empty() {
        found.symbols.sort_by_key(|(_, m)| !m);
        match found.symbols.first() {
            Some((p, matches)) => {
                fs::copy(p, game.dir.join("symbols.txt")).map_err(|e| e.to_string())?;
                let splits = p.with_file_name("splits.txt");
                if splits.is_file() {
                    let _ = fs::copy(&splits, game.dir.join("splits.txt"));
                }
                game.symbols = Some(game.dir.join("symbols.txt"));
                game.symbols_from = p.parent().unwrap_or(p).display().to_string();
                ctx.log(format!(
                    "Symbols: {}{}",
                    p.display(),
                    if *matches {
                        " (matches this DOL)"
                    } else {
                        " (hash not verified)"
                    }
                ));
            }
            None => ctx.log(
                "Symbols: none found on this PC. Run Decompile to generate them (needed \
                 for good recompiles).",
            ),
        }
    }
    // Names from a linker map left on the disc fill in what's still unnamed.
    apply_disc_map(ctx, game)?;

    // Dolphin game settings / patch codes.
    let patches = game.dir.join("patches");
    let wanted = |n: &str| {
        let n = n.to_uppercase();
        n == format!("{}.INI", game.id) || n == format!("{}R{}.INI", game.id, game.revision)
    };
    let mut copied = 0;
    for (i, d) in found.settings_dirs.iter().enumerate() {
        let Ok(rd) = fs::read_dir(d) else { continue };
        let user = !d.to_string_lossy().contains("Sys");
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if wanted(&n) {
                fs::create_dir_all(&patches).map_err(|e| e.to_string())?;
                let dst = if user {
                    format!("user{i}-{n}")
                } else {
                    n.clone()
                };
                if fs::copy(e.path(), patches.join(&dst)).is_ok() {
                    copied += 1;
                    ctx.log(format!("Patches: {}", e.path().display()));
                }
            }
        }
    }
    // Runtime-switchable patches shipped with the recompiler for this game.
    for (name, data) in crate::source::files_matching(&format!("game/patches/{}", game.id)) {
        if name.ends_with("-switches.ini") {
            fs::create_dir_all(&patches).map_err(|e| e.to_string())?;
            let file = name.rsplit('/').next().unwrap_or(&name).to_string();
            fs::write(patches.join(&file), data).map_err(|e| e.to_string())?;
            copied += 1;
            ctx.log(format!("Switchable patches: {file}"));
        }
    }
    if copied == 0 {
        ctx.log("Patches: none found (optional).");
    }
    save(game)?;
    if let Some(g) = load(&game.dir) {
        *game = g;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_codewarrior_map() {
        let map = ".text section layout\n  Starting        Virtual\n  address  Size   address\n  \
                   -----------------------\n  00000000 0087e4 800057c0  1 .text \tmain.o \n  \
                   00000000 000158 800057c0  4 resetSystem__Fv \tmain.o \n  \
                   000139f8 0000c8 800191b8  4 DVDOpen \tdvd.a dvdfs.c\n  \
                   UNUSED   000080 ........ OSUnused os.a\n\
                   .data section layout\n  00000000 000010 80100000  4 gData \tmain.o\n";
        let f = parse_cw_map(map);
        assert_eq!(
            f,
            vec![
                (0x800057C0, 0x158, "resetSystem__Fv".to_string()),
                (0x800191B8, 0xC8, "DVDOpen".to_string()),
            ]
        );
    }

    #[test]
    fn switch_names_lists_codes() {
        let dir = std::env::temp_dir().join("gcstudio_test_sw");
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("X-switches.ini");
        fs::write(
            &p,
            "[ActionReplay]\n$60 FPS\n040B6F08 60000000\n$16:9 Widescreen\n00 00\n",
        )
        .unwrap();
        assert_eq!(switch_names(&p), "60 FPS,16:9 Widescreen");
    }

    #[test]
    fn game_ini_round_trips() {
        let dir = std::env::temp_dir().join("gcstudio_test_lib/GTEST1");
        fs::create_dir_all(dir.join("patches")).unwrap();
        fs::write(dir.join("patches/GTEST1-switches.ini"), "$A\n").unwrap();
        fs::write(dir.join("patches/GTEST1.ini"), "").unwrap();
        let g = Game {
            id: "GTEST1".into(),
            title: "Test".into(),
            revision: 1,
            dir: dir.clone(),
            ..Game::default()
        };
        save(&g).unwrap();
        let back = load(&dir).unwrap();
        assert_eq!(back.label(), "GTEST1 - Test (Rev 1)");
        assert_eq!(back.switch_names, "A");
        assert_eq!(back.patches.len(), 1);
    }
}
