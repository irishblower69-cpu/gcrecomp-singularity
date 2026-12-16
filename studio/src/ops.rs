//! The studio's two main jobs: Decompile and Recompile (+ native build).

use crate::disc;
use crate::jobs::Ctx;
use crate::library::{self, Game};
use crate::programs;
use crate::source;
use crate::tools;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// What to work on: a library game or a loose DOL.
#[derive(Clone)]
pub struct Input {
    pub id: String,
    pub title: String,
    pub dol: PathBuf,
    pub symbols: Option<PathBuf>,
    pub game: Option<Game>,
}

impl Input {
    pub fn from_game(g: &Game) -> Self {
        Input {
            id: g.id.clone(),
            title: g.title.clone(),
            dol: g.dol(),
            symbols: g.symbols.clone(),
            game: Some(g.clone()),
        }
    }

    pub fn from_dol(p: &Path) -> Self {
        let id = p
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "main".into());
        Input {
            id,
            title: disc::file_name(p),
            dol: p.to_path_buf(),
            symbols: None,
            game: None,
        }
    }
}

fn mkdir(p: &Path) -> Result<(), String> {
    fs::create_dir_all(p).map_err(|e| format!("{}: {e}", p.display()))
}

fn copy(a: &Path, b: &Path) -> Result<(), String> {
    if let Some(p) = b.parent() {
        mkdir(p)?;
    }
    fs::copy(a, b)
        .map(|_| ())
        .map_err(|e| format!("copy {} -> {}: {e}", a.display(), b.display()))
}

fn touch(p: &Path) -> Result<(), String> {
    fs::File::options()
        .write(true)
        .open(p)
        .and_then(|f| f.set_modified(std::time::SystemTime::now()))
        .map_err(|e| format!("{}: {e}", p.display()))
}

/// The files of the game crate's src/ folder. The Gauntlet runtime takes the
/// recompiler's lib.rs as is; the generic runtime gets a crate with every
/// program on the disc (see `programs`).
fn crate_files(
    ctx: &Ctx,
    input: &Input,
    dir: &Path,
    multi: bool,
    rels: bool,
) -> Result<Vec<(String, Vec<u8>)>, String> {
    let rs = dir.join("rust/src");
    let read = |p: &Path| fs::read(p).map_err(|e| format!("{}: {e}", p.display()));
    let main = read(&rs.join("lib.rs"))?;
    let image = read(&rs.join("game_image.bin"))?;
    if !multi {
        return Ok(vec![("lib.rs".into(), main), ("game_image.bin".into(), image)]);
    }
    let main_sha = library::sha1_file(&input.dol);
    let mut progs = vec![("p0".to_string(), "main.dol".to_string(), main_sha)];
    let mut files = vec![
        (
            "p0.rs".to_string(),
            programs::as_module(&String::from_utf8_lossy(&main), "game_image.bin").into_bytes(),
        ),
        ("game_image.bin".to_string(), image),
    ];
    if let Some(g) = &input.game {
        for e in programs::find(g) {
            let ex = dir.join("rust/extra").join(&e.name);
            let (Ok(code), Ok(img)) = (fs::read(ex.join("lib.rs")), fs::read(ex.join("game_image.bin"))) else {
                ctx.log(format!("{} was not recompiled; recompile to include it", e.source));
                continue;
            };
            let m = format!("p{}", progs.len());
            let image = format!("{m}_image.bin");
            files.push((
                format!("{m}.rs"),
                programs::as_module(&String::from_utf8_lossy(&code), &image).into_bytes(),
            ));
            files.push((image, img));
            progs.push((m, e.source.clone(), e.sha1.clone()));
        }
    }
    if progs.len() > 1 {
        ctx.log(format!(
            "Programs in this build: {}",
            progs.iter().map(|p| p.1.as_str()).collect::<Vec<_>>().join(", ")
        ));
    }
    files.push(("lib.rs".into(), programs::wrapper(&progs, rels).into_bytes()));
    Ok(files)
}

/// Before a custom source folder's recompiled crate is replaced by another
/// game's code, keep the old files in recompiled/src-backup-<n>/ so a folder
/// that belongs to a hand-made port can be put back.
fn backup_generated(ctx: &Ctx, gen: &Path, new: &[(String, Vec<u8>)]) -> Result<(), String> {
    let old: Vec<PathBuf> = fs::read_dir(gen)
        .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.is_file()).collect())
        .unwrap_or_default();
    let unchanged = old.iter().all(|p| {
        let n = p.file_name().unwrap_or_default().to_string_lossy();
        new.iter()
            .any(|(f, d)| *f == n && fs::read(p).ok().as_deref() == Some(&d[..]))
    });
    if old.is_empty() || unchanged {
        return Ok(());
    }
    let parent = gen.parent().unwrap_or(gen);
    let mut n = 1;
    while parent.join(format!("src-backup-{n}")).exists() {
        n += 1;
    }
    let bak = parent.join(format!("src-backup-{n}"));
    for p in &old {
        copy(p, &bak.join(p.file_name().unwrap_or_default()))?;
    }
    ctx.log(format!("Kept the previous recompiled code in {}", bak.display()));
    Ok(())
}

fn count_ext(dir: &Path, ext: &str) -> usize {
    let Ok(rd) = fs::read_dir(dir) else { return 0 };
    rd.flatten()
        .map(|e| {
            let p = e.path();
            if p.is_dir() {
                count_ext(&p, ext)
            } else {
                usize::from(disc::ext(&p) == ext)
            }
        })
        .sum()
}

// ---------------------------------------------------------------- Decompile --

pub struct DecompileOptions {
    /// decomp-toolkit: assembly per object + symbols.txt/splits.txt.
    pub asm: bool,
    /// Ghidra: C pseudocode for every function.
    pub c: bool,
    /// Give the library game the generated symbols if it has none.
    pub feed_library: bool,
}

pub fn decompile(
    ctx: &Ctx,
    root: &Path,
    input: &Input,
    out: &Path,
    o: &DecompileOptions,
) -> Result<String, String> {
    if !o.asm && !o.c {
        return Err("Pick assembly and/or C code.".into());
    }
    let proj = out.join(format!("{}-decomp", input.id));
    let cfg_dir = proj.join("config").join(&input.id);
    mkdir(&cfg_dir)?;
    let orig = proj.join("orig").join(&input.id).join("sys/main.dol");
    copy(&input.dol, &orig)?;
    let sha1 = library::sha1_file(&orig);
    let symbols = cfg_dir.join("symbols.txt");
    // The input's symbols win over ones left from an earlier run, unless they
    // are those same symbols coming back (Decompile fed them to the library).
    let fresh = input
        .symbols
        .as_ref()
        .is_some_and(|s| fs::read(s).ok() != fs::read(&symbols).ok());
    if fresh {
        let _ = fs::remove_file(&symbols);
        let _ = fs::remove_file(cfg_dir.join("splits.txt"));
    }
    if !symbols.exists() {
        if let Some(s) = &input.symbols {
            ctx.log(format!("Starting from known symbols: {}", s.display()));
            copy(s, &symbols)?;
            let splits = s.with_file_name("splits.txt");
            if splits.is_file() {
                copy(&splits, &cfg_dir.join("splits.txt"))?;
            }
        }
    }
    let mut summary = Vec::new();
    // Names are fetched automatically (maps on disk, signatures, Dolphin's
    // database) into this project's symbols.txt, and into the library's when
    // the studio feeds the library.
    let disk_files = disk_symbol_files(input);
    let fetch = |summary: &mut Vec<String>| {
        if !symbols.is_file() {
            return;
        }
        ctx.progress(0.0, "Fetching symbol names");
        match crate::symmatch::auto_fetch(ctx, root, &input.dol, &symbols, &disk_files, true) {
            Ok((r, msg)) => {
                ctx.log(msg);
                if !r.is_empty() {
                    summary.push(format!("{} names fetched", r.len()));
                }
            }
            Err(e) => ctx.log(format!("Symbol fetch skipped: {e}")),
        }
        if o.feed_library {
            if let Some(lib) = input.game.as_ref().map(|g| g.dir.join("symbols.txt")).filter(|p| p.is_file()) {
                match crate::symmatch::auto_fetch(ctx, root, &input.dol, &lib, &disk_files, true) {
                    Ok((r, msg)) if !r.is_empty() => ctx.log(format!("Library: {msg}")),
                    Ok(_) => {}
                    Err(e) => ctx.log(format!("Library symbol fetch skipped: {e}")),
                }
            }
        }
    };
    let had_symbols = symbols.is_file();
    if had_symbols {
        fetch(&mut summary);
    }

    if o.asm {
        let dtk = tools::find(root, "dtk")
            .ok_or("decomp-toolkit is missing. Get it on the Dependencies page.")?;
        let id = &input.id;
        let mut yml = format!(
            "# decomp-toolkit project config written by GCRecomp Studio.\n\
             object: orig/{id}/sys/main.dol\nhash: {sha1}\n\
             symbols: config/{id}/symbols.txt\n\
             # Full analysis (as dtk-template): every function boundary, data\n\
             # objects and strings, and gaps between them filled.\n\
             quick_analysis: false\ndetect_objects: true\ndetect_strings: true\nfill_gaps: true\n"
        );
        if cfg_dir.join("splits.txt").exists() || input.symbols.is_none() {
            yml += &format!("splits: config/{id}/splits.txt\n");
        }
        fs::write(cfg_dir.join("config.yml"), yml).map_err(|e| e.to_string())?;
        let _ = fs::remove_dir_all(proj.join("build").join(id));
        ctx.progress(0.0, "decomp-toolkit: analyzing and splitting");
        // decomp-toolkit stops at the first pair of overlapping symbols.
        if symbols.is_file() {
            let fixed = crate::symfix::fix_overlaps(&symbols)?;
            if !fixed.is_empty() {
                ctx.log(format!("Overlapping symbols fixed for decomp-toolkit ({}): {}", fixed.len(), fixed.join("; ")));
            }
        }
        let mut dropped = 0;
        loop {
            let r = ctx.run(
                Command::new(&dtk)
                    .args(["dol", "split"])
                    .arg(format!("config/{id}/config.yml"))
                    .arg(format!("build/{id}"))
                    .current_dir(&proj),
            );
            let Err(e) = r else { break };
            // An overlap with a symbol dtk names itself (SDK objects such as
            // LastResetEnd): drop our generic name there and run again.
            let gone = match crate::symfix::overlap_names(&e) {
                Some((a, b)) if dropped < 100 && symbols.is_file() => crate::symfix::drop_generic(&symbols, &a, &b)?,
                _ => None,
            };
            let Some(n) = gone else { return Err(e) };
            dropped += 1;
            ctx.log(format!("decomp-toolkit: {n} overlapped a symbol it found itself; dropped it, running again"));
            let _ = fs::remove_dir_all(proj.join("build").join(id));
        }
        let asm = proj.join("build").join(id).join("asm");
        let n = count_ext(&asm, "s");
        let funcs = fs::read_to_string(&symbols)
            .map(|s| s.lines().filter(|l| l.contains("type:function")).count())
            .unwrap_or(0);
        summary.push(format!("{n} assembly files, {funcs} functions"));
        ctx.log(format!("Assembly: {}", asm.display()));
        ctx.log(format!("Symbols:  {}", symbols.display()));
        if !had_symbols {
            fetch(&mut summary);
        }
        if o.feed_library {
            if let Some(g) = input.game.as_ref().filter(|g| g.symbols.is_none()) {
                library::set_symbols(g, &symbols, "Decompile (decomp-toolkit)")?;
                ctx.log(format!("The library now uses these symbols for {}", g.id));
                let mut g = g.clone();
                g.symbols = Some(g.dir.join("symbols.txt"));
                g.symbols_from = "Decompile (decomp-toolkit)".into();
                library::apply_disc_map(ctx, &mut g)?;
            }
        }
    }

    if o.c {
        let ghidra = tools::find(root, "ghidra")
            .ok_or("Ghidra is missing. Get it (and Java) on the Dependencies page.")?;
        let java =
            tools::find(root, "jdk").ok_or("Java is missing. Get it on the Dependencies page.")?;
        let need = tools::ghidra_java_min(&ghidra).unwrap_or(21);
        match tools::java_major(&java) {
            Some(v) if v >= need => ctx.log(format!("Java {v} ({}), Ghidra needs {need}+", java.display())),
            Some(v) => {
                return Err(format!(
                    "This Ghidra needs Java {need} or newer, but {} is Java {v}. Re-download Java on the Dependencies page.",
                    java.display()
                ))
            }
            None => ctx.log(format!("Couldn't read the Java version of {}", java.display())),
        }
        let real_home = real_java_home(&java);
        let java_home = match &real_home {
            Some(h) => h.as_path(),
            None => java.parent().and_then(Path::parent).ok_or("bad Java path")?,
        };
        // Best: the Ghidra GameCube Loader extension loads main.dol itself (DOL
        // sections, OS globals + hardware registers, Gekko CPU, GameCube
        // analyzers). Without it: a flat memory image on the Gekko language.
        // The GameCube Loader gives Ghidra the Gekko CPU (paired singles) and
        // the DOL's real sections; without it ~1 function in 9 decompiles to
        // "bad instruction". Fetch its source when it's missing.
        if tools::gc_loader_src(root).is_none() {
            if let Some(dep) = tools::DEPS.iter().find(|d| d.key == "gcloader") {
                ctx.log("Getting the Ghidra GameCube Loader (Gekko CPU + DOL loader)");
                if let Err(e) = tools::install(ctx, root, dep) {
                    ctx.log(format!("Couldn't get the GameCube Loader: {e}"));
                }
            }
        }
        let gc_loader = ghidra_gc_loader(ctx, root, &ghidra, java_home);
        let language = if gc_loader {
            ""
        } else {
            ghidra_language(ctx, root, &ghidra, java_home)
        };
        let gdir = proj.join("ghidra");
        let scripts = gdir.join("scripts");
        mkdir(&scripts)?;
        fs::write(
            scripts.join("ApplySymbols.java"),
            include_str!("../assets/ghidra/ApplySymbols.java"),
        )
        .map_err(|e| e.to_string())?;
        fs::write(
            scripts.join("DecompileAll.java"),
            include_str!("../assets/ghidra/DecompileAll.java"),
        )
        .map_err(|e| e.to_string())?;
        fs::write(scripts.join("FindMore.java"), include_str!("../assets/ghidra/FindMore.java"))
            .map_err(|e| e.to_string())?;
        let dol = fs::read(&input.dol).map_err(|e| e.to_string())?;
        let (base, image) = flat_image(&dol).ok_or("main.dol has no sections")?;
        let (r13, r2) = sda_bases(base, &image);
        let hex = |v: Option<u32>| {
            v.map(|v| format!("0x{v:08X}"))
                .unwrap_or_else(|| "-".into())
        };
        ctx.log(format!(
            "Small-data bases: r13 = {}, r2 = {}",
            hex(r13),
            hex(r2)
        ));
        // Symbol files already on disk (disc linker maps, Dolphin maps, maps
        // in the game folder) are loaded automatically.
        let disk_syms = gdir.join("disk_symbols.txt");
        let disk_n = write_disk_symbols(ctx, &disk_files, &disk_syms);
        if disk_n == 0 {
            ctx.log("No symbol maps found on disk (disc files, game folder, Dolphin Maps)");
        }
        let loader_maps: Vec<String> = crate::symmatch::Dol::load(&input.dol)
            .map(|d| {
                disk_files
                    .iter()
                    .filter(|f| f.extension().is_some_and(|x| x.eq_ignore_ascii_case("map")))
                    .filter(|f| crate::symmatch::fits_dol(&d, f))
                    .map(|f| f.display().to_string())
                    .collect()
            })
            .unwrap_or_default();
        for m in &loader_maps {
            ctx.log(format!("GameCube Loader: symbol map {m}"));
        }
        let img = gdir.join("memory.bin");
        fs::write(&img, &image).map_err(|e| e.to_string())?;
        let c_out = proj.join("c");
        // Start clean: a previous run's files would mix old and new names.
        let _ = fs::remove_dir_all(&c_out);
        mkdir(&c_out)?;
        let proj_dir = gdir.join("project");
        let _ = fs::remove_dir_all(&proj_dir);
        mkdir(&proj_dir)?;
        ctx.progress(
            0.0,
            "Ghidra: analyzing and decompiling (can take 10+ minutes)",
        );
        // Rust quotes arguments for .bat files safely itself.
        let mut cmd = Command::new(&ghidra);
        cmd.arg(&proj_dir).arg("gcrecomp").arg("-import");
        if gc_loader {
            cmd.arg(&input.dol)
                .args(["-loader", "GameCubeLoader", "-loader-addSystemMemorySections", "true"]);
        } else {
            cmd.arg(&img)
                .args(["-loader", "BinaryLoader", "-loader-baseAddr"])
                .arg(format!("0x{base:08X}"))
                .args(["-processor", language, "-cspec", "default"]);
        }
        ctx.run(
            cmd.arg("-scriptPath")
                .arg(&scripts)
                .args(["-preScript", "ApplySymbols.java"])
                .arg(&symbols)
                .arg(hex(r13))
                .arg(hex(r2))
                .arg(if disk_n > 0 { disk_syms.as_os_str() } else { std::ffi::OsStr::new("-") })
                .args(["-postScript", "FindMore.java"])
                .arg(&c_out)
                .arg(&symbols)
                .args(["-postScript", "DecompileAll.java"])
                .arg(&c_out)
                .arg("-deleteProject")
                // The symbol maps the GameCube Loader loads itself: only those
                // that fit this DOL (never ask, never guess).
                .env("GCRECOMP_SYMBOL_MAPS", loader_maps.join(";"))
                .env("JAVA_HOME", java_home)
                // Ghidra's own settings/cache folder inside the studio: keeps it
                // portable and away from caches left by other Java versions
                // (a stale OSGi cache makes scripts fail to start).
                .env("_JAVA_OPTIONS", ghidra_java_options(root)),
        )?;
        let n = count_ext(&c_out.join("functions"), "c");
        if n == 0 {
            return Err("Ghidra finished but wrote no C files (see the log)".into());
        }
        summary.push(format!("{n} functions in C"));
        if let Ok(q) = fs::read_to_string(c_out.join("quality.txt")) {
            ctx.log(format!("Decompile quality ({}):\n{q}", c_out.join("quality.txt").display()));
        }
        if let Ok(t) = fs::read_to_string(c_out.join("new_functions.txt")) {
            let k = t.lines().filter(|l| l.contains("type:function")).count();
            if k > 0 {
                summary.push(format!("{k} functions found beyond symbols.txt (c\\new_functions.txt)"));
            }
        }
        ctx.log(format!("C code: {}", c_out.display()));
    }

    fs::write(proj.join("README.txt"), decomp_readme(&input.id)).map_err(|e| e.to_string())?;
    Ok(format!(
        "{} -> {} ({})",
        input.id,
        proj.display(),
        summary.join(", ")
    ))
}

const GRADLE_VERSION: &str = "9.1.0";

/// Symbol files for this game that are already on disk: linker maps that
/// shipped on the disc (files\**\*.map, sys\main.map: the developers' own
/// names and sizes), maps and CSVs dropped in the game's library folder, and
/// Dolphin's map for the game (Dolphin Emulator\Maps\<ID>.map).
pub fn disk_symbol_files(input: &Input) -> Vec<PathBuf> {
    fn walk(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_lowercase();
            if p.is_dir() {
                // Studio output and backups aren't symbol sources.
                if depth > 0 && !name.ends_with("-decomp") && !name.starts_with('.') {
                    walk(&p, depth - 1, out);
                }
            } else if (name.ends_with(".map") || name.ends_with(".csv")) && !name.contains("matched") {
                out.push(p);
            }
        }
    }
    let mut v = Vec::new();
    let game_dir = input
        .game
        .as_ref()
        .map(|g| g.dir.clone())
        .or_else(|| input.dol.parent().and_then(Path::parent).map(Path::to_path_buf));
    if let Some(d) = game_dir {
        walk(&d, 6, &mut v);
    } else if let Some(d) = input.dol.parent() {
        walk(d, 0, &mut v);
    }
    let mut dolphin = Vec::new();
    if let Ok(h) = std::env::var("USERPROFILE") {
        dolphin.push(Path::new(&h).join("Documents/Dolphin Emulator/Maps"));
    }
    if let Ok(a) = std::env::var("APPDATA") {
        dolphin.push(Path::new(&a).join("Dolphin Emulator/Maps"));
    }
    for d in dolphin {
        let m = d.join(format!("{}.map", input.id));
        if m.is_file() {
            v.push(m);
        }
    }
    v.sort();
    v.dedup();
    v
}

/// Read the symbol files found on disk into one symbols.txt-style list for
/// Ghidra. Names from a CodeWarrior linker map (the developers' own) are
/// marked `prio:1` and win over every other name; the rest only replace
/// generated names (fn_80001234). Returns how many functions were written.
pub fn write_disk_symbols(ctx: &Ctx, files: &[PathBuf], out: &Path) -> usize {
    let mut text = String::from("// Symbols found on disk, for Ghidra (GCRecomp Studio).\n");
    let mut n = 0;
    for f in files {
        match crate::symmatch::import_file(f) {
            Ok((syms, kind)) => {
                let prio = kind == "CodeWarrior map";
                ctx.log(format!("Symbols from disk: {} ({kind}, {} functions)", f.display(), syms.len()));
                for s in syms {
                    let name = crate::symmatch::clean(&s.name);
                    text.push_str(&format!(
                        "{name} = .text:0x{:08X}; // type:function size:0x{:X}{}\n",
                        s.addr,
                        s.size,
                        if prio { " prio:1" } else { "" }
                    ));
                    n += 1;
                }
            }
            Err(e) if f.extension().is_some_and(|x| x == "map") => {
                ctx.log(format!("Skipped {}: {e}", f.display()))
            }
            Err(_) => {}
        }
    }
    if n > 0 {
        let _ = fs::write(out, text);
    } else {
        let _ = fs::remove_file(out);
    }
    n
}

/// The JDK folder a java.exe belongs to, as Java itself reports it. A java.exe
/// found on PATH is often a launcher shim (Oracle's Common Files\javapath),
/// whose parent folder is not a JDK, and Gradle refuses a wrong JAVA_HOME.
fn real_java_home(java: &Path) -> Option<PathBuf> {
    let mut c = Command::new(java);
    c.args(["-XshowSettings:properties", "-version"]);
    crate::jobs::no_window(&mut c);
    let out = c.output().ok()?;
    let text = String::from_utf8_lossy(&out.stderr).to_string() + &String::from_utf8_lossy(&out.stdout);
    let home = text.lines().find_map(|l| l.trim().strip_prefix("java.home = "))?;
    Some(PathBuf::from(home.trim())).filter(|p| p.join("bin/java.exe").is_file())
}

/// Copy a source tree for building, leaving out build output.
fn copy_src(from: &Path, to: &Path) -> Result<(), String> {
    mkdir(to)?;
    for e in fs::read_dir(from).map_err(|e| e.to_string())?.flatten() {
        let n = e.file_name().to_string_lossy().to_string();
        if matches!(n.as_str(), "build" | "dist" | ".gradle" | "bin" | ".git") {
            continue;
        }
        if e.path().is_dir() {
            copy_src(&e.path(), &to.join(&n))?;
        } else {
            fs::copy(e.path(), to.join(&n)).map_err(|err| format!("{n}: {err}"))?;
        }
    }
    Ok(())
}

/// Which GCRecomp changes the installed GameCube Loader has (a file next to
/// its jar). An older or unpatched install is rebuilt once.
const GC_LOADER_PATCH_FILE: &str = "gcrecomp-patch.txt";
const GC_LOADER_PATCH: &str = "1 automatic symbol maps";

/// Make the GameCube Loader find a game's symbol map by itself instead of
/// asking "Load Symbols?" (a dialog that stops Ghidra until someone answers).
/// It takes the maps GCRecomp Studio checked (GCRECOMP_SYMBOL_MAPS), or looks
/// next to the DOL, in the game folder and in Dolphin's Maps folder; the
/// question is only asked in Ghidra's own window, when nothing was found.
fn patch_gc_loader(ctx: &Ctx, work: &Path) -> Result<(), String> {
    let java = work.join("src/main/java/gamecubeloader");
    fs::write(
        java.join("common/GCRecompMaps.java"),
        include_str!("../assets/ghidra/gcloader/GCRecompMaps.java"),
    )
    .map_err(|e| e.to_string())?;
    let edit = |file: &str, from: &str, to: &str| -> Result<(), String> {
        let p = java.join(file);
        let text = fs::read_to_string(&p).map_err(|e| format!("{file}: {e}"))?;
        if text.contains(from) {
            fs::write(&p, text.replacen(from, to, 1)).map_err(|e| format!("{file}: {e}"))
        } else {
            ctx.log(format!("GameCube Loader: {file} has changed; its symbol map question is left as it is"));
            Ok(())
        }
    };
    edit(
        "dol/DOLProgramBuilder.java",
        "if (mapLoadedResult != null && !mapLoadedResult.loaded) {",
        "if (mapLoadedResult != null && !mapLoadedResult.loaded) {\n\
         \t\t\tmapLoadedResult = gamecubeloader.common.GCRecompMaps.find(provider.getFile(), program, settings.monitor(),\n\
         \t\t\t\tdol.textSectionMemoryAddresses[0], 32, dol.bssMemoryAddress, provider.getName());\n\
         \t\t}\n\
         \t\tif (mapLoadedResult != null && !mapLoadedResult.loaded && gamecubeloader.common.GCRecompMaps.mayAsk()) {",
    )?;
    for file in ["rel/RELProgramBuilder.java", "ramdump/RAMDumpProgramBuilder.java"] {
        edit(
            file,
            "OptionDialog.showOptionNoCancelDialog(null, \"Load Symbols?\"",
            "gamecubeloader.common.GCRecompMaps.mayAsk() && OptionDialog.showOptionNoCancelDialog(null, \"Load Symbols?\"",
        )?;
    }
    Ok(())
}

/// The Ghidra GameCube Loader extension (Cuyler36/Ghidra-GameCube-Loader),
/// installed in this Ghidra. If it isn't, build it from its source folder
/// (tools\gcloader from the Dependencies page, GCRecomp Studio\Ghidra-GameCube-Loader-master,
/// or the gcdata copy) with
/// Gradle (downloaded to tools\gradle if needed) against this Ghidra, install
/// it under Ghidra\Extensions and compile its Gekko language. Returns whether
/// it can be used.
fn ghidra_gc_loader(ctx: &Ctx, root: &Path, analyze_headless: &Path, java_home: &Path) -> bool {
    let Some(ghidra) = analyze_headless.parent().and_then(Path::parent) else {
        return false;
    };
    let ext = ghidra.join("Ghidra/Extensions/GameCubeLoader");
    let sla = ext.join("data/languages/ppc_gekko_broadway.slaspec").with_extension("sla");
    let ready = |ctx: &Ctx| {
        ctx.log("Ghidra: GameCube Loader extension (DOL sections, OS globals, hardware registers, Gekko CPU, GameCube analyzers)");
        true
    };
    let patched = fs::read_to_string(ext.join(GC_LOADER_PATCH_FILE)).is_ok_and(|v| v.trim() == GC_LOADER_PATCH);
    if ext.join("lib/GameCubeLoader.jar").is_file() && sla.is_file() && patched {
        return ready(ctx);
    }
    let src = tools::gc_loader_src(root);
    let Some(src) = src else {
        ctx.log("Ghidra GameCube Loader source not found; loading main.dol as a flat image instead");
        return false;
    };
    let build = || -> Result<(), String> {
        let t = tools::tools_dir(root);
        // Ghidra 12 builds extensions with Gradle 9.1+.
        let gradle_dir = t.join("gradle");
        let gradle = gradle_dir.join(format!("gradle-{GRADLE_VERSION}/bin/gradle.bat"));
        if !gradle.is_file() {
            let zip = t.join("_downloads").join(format!("gradle-{GRADLE_VERSION}-bin.zip"));
            mkdir(&t.join("_downloads"))?;
            if !zip.is_file() {
                ctx.progress(0.0, "Downloading Gradle (to build the Ghidra GameCube Loader)");
                tools::download(
                    ctx,
                    &format!("https://services.gradle.org/distributions/gradle-{GRADLE_VERSION}-bin.zip"),
                    &zip,
                )?;
            }
            tools::unzip(ctx, &zip, &gradle_dir)?;
        }
        // Build from a copy so the source folder stays as it is.
        let work = t.join("_build/GameCubeLoader");
        let _ = fs::remove_dir_all(&work);
        copy_src(&src, &work)?;
        // Its build asks git for a commit hash (Gradle 9 removed that API, and
        // a downloaded copy has no .git): use a fixed name instead.
        let bg = work.join("build.gradle");
        let text = fs::read_to_string(&bg).map_err(|e| e.to_string())?;
        if let Some(start) = text.find("def getGitHash = {") {
            if let Some(len) = text[start..].find("\n}") {
                let text = format!("{}def getGitHash = {{ 'local' }}{}", &text[..start], &text[start + len + 2..]);
                fs::write(&bg, text).map_err(|e| e.to_string())?;
            }
        }
        patch_gc_loader(ctx, &work)?;
        ctx.progress(0.0, "Building the Ghidra GameCube Loader extension (once)");
        ctx.run(
            Command::new(&gradle)
                .args(["--no-daemon", "-q", "buildExtension"])
                .current_dir(&work)
                .env("JAVA_HOME", java_home)
                .env("GHIDRA_INSTALL_DIR", ghidra),
        )?;
        let zip = fs::read_dir(work.join("dist"))
            .map_err(|e| e.to_string())?
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|x| x == "zip"))
            .ok_or("the extension built but no zip was made")?;
        let _ = fs::remove_dir_all(&ext);
        // A Gekko language installed earlier on its own would clash with the extension's.
        let _ = fs::remove_dir_all(ghidra.join("Ghidra/Processors/GekkoBroadway"));
        tools::unzip(ctx, &zip, &ghidra.join("Ghidra/Extensions"))?;
        ctx.run(
            Command::new(ghidra.join("support/sleigh.bat"))
                .arg(sla.with_extension("slaspec"))
                .env("JAVA_HOME", java_home),
        )?;
        if ext.join("lib/GameCubeLoader.jar").is_file() && sla.is_file() {
            fs::write(ext.join(GC_LOADER_PATCH_FILE), GC_LOADER_PATCH).map_err(|e| e.to_string())
        } else {
            Err("installed files are missing".into())
        }
    };
    ctx.log(format!("Installing the Ghidra GameCube Loader extension from {}", src.display()));
    match build() {
        Ok(()) => ready(ctx),
        Err(e) => {
            ctx.log(format!("Couldn't install the GameCube Loader extension ({e}); loading main.dol as a flat image instead"));
            false
        }
    }
}

/// Ghidra language for the GameCube CPU. Stock PowerPC doesn't know Gekko's
/// paired-single instructions (psq_l, ps_madd, ...), which is what Ghidra's
/// "pcode error: Unable to resolve constructor" means. The Ghidra GameCube
/// Loader extension has a Gekko/Broadway language: install it into this Ghidra
/// as its own processor module (stock PowerPC untouched), compile it once with
/// Ghidra's sleigh compiler, and use it. Falls back to stock PowerPC.
fn ghidra_language(ctx: &Ctx, root: &Path, analyze_headless: &Path, java_home: &Path) -> &'static str {
    const GEKKO: &str = "PowerPC:BE:32:Gekko_Broadway";
    const STOCK: &str = "PowerPC:BE:32:default";
    let Some(ghidra) = analyze_headless.parent().and_then(Path::parent) else {
        return STOCK;
    };
    // Already there through the GameCube Loader extension.
    if ghidra
        .join("Ghidra/Extensions/GameCubeLoader/data/languages/ppc_gekko_broadway.sla")
        .is_file()
    {
        ctx.log(format!("Ghidra language: {GEKKO} (GameCube Loader extension)"));
        return GEKKO;
    }
    let module = ghidra.join("Ghidra/Processors/GekkoBroadway");
    let langs = module.join("data/languages");
    if langs.join("ppc_gekko_broadway.sla").is_file() {
        ctx.log(format!("Ghidra language: {GEKKO} (GameCube Loader extension)"));
        return GEKKO;
    }
    let src = tools::gc_loader_src(root)
        .map(|p| p.join("data/languages"))
        .filter(|p| p.join("ppc_gekko_broadway.slaspec").is_file());
    let Some(src) = src else {
        ctx.log("Ghidra GameCube Loader extension not found: using stock PowerPC (paired-single code shows as pcode errors)");
        return STOCK;
    };
    let install = || -> Result<(), String> {
        let ppc = ghidra.join("Ghidra/Processors/PowerPC/data/languages");
        fs::create_dir_all(&langs).map_err(|e| e.to_string())?;
        fs::write(module.join("Module.manifest"), "").map_err(|e| e.to_string())?;
        // Base PowerPC includes first, then the extension's own files over them.
        for dir in [&ppc, &src] {
            for e in fs::read_dir(dir).map_err(|e| e.to_string())?.flatten() {
                let n = e.file_name().to_string_lossy().to_string();
                if dir == &src || n.ends_with(".sinc") {
                    fs::copy(e.path(), langs.join(&n)).map_err(|e| format!("{n}: {e}"))?;
                }
            }
        }
        // The manual index lives in the PowerPC module, not next to this one.
        let ldefs = langs.join("ppc_gekko_broadway.ldefs");
        let text = fs::read_to_string(&ldefs).map_err(|e| e.to_string())?;
        fs::write(&ldefs, text.replace("../manuals/PowerPC.idx", "../../../PowerPC/data/manuals/PowerPC.idx"))
            .map_err(|e| e.to_string())?;
        let sleigh = ghidra.join("support/sleigh.bat");
        ctx.progress(0.0, "Ghidra: compiling the GameCube (Gekko) language, once");
        ctx.run(
            Command::new(&sleigh)
                .arg(langs.join("ppc_gekko_broadway.slaspec"))
                .env("JAVA_HOME", java_home),
        )?;
        if langs.join("ppc_gekko_broadway.sla").is_file() {
            Ok(())
        } else {
            Err("sleigh wrote no .sla".into())
        }
    };
    ctx.log(format!("Installing the Gekko/Broadway language from {}", src.display()));
    match install() {
        Ok(()) => {
            ctx.log(format!("Ghidra language: {GEKKO} (GameCube Loader extension)"));
            GEKKO
        }
        Err(e) => {
            ctx.log(format!("Couldn't install the Gekko language ({e}); using stock PowerPC"));
            let _ = fs::remove_dir_all(&module);
            STOCK
        }
    }
}

fn ghidra_java_options(root: &Path) -> String {
    let dir = tools::tools_dir(root).join("ghidra-settings");
    let mut opts = format!("-Dapplication.settingsdir=\"{}\"", dir.display());
    if let Ok(old) = std::env::var("_JAVA_OPTIONS") {
        opts = format!("{old} {opts}");
    }
    opts
}

fn decomp_readme(id: &str) -> String {
    format!(
        "Decompilation of {id}, made by GCRecomp Studio\r\n\r\n\
         orig/{id}/sys/main.dol      the original executable\r\n\
         config/{id}/config.yml      decomp-toolkit project settings\r\n\
         config/{id}/symbols.txt     every function and variable (name, address, size)\r\n\
         config/{id}/splits.txt      which addresses belong to which object file\r\n\
         build/{id}/asm/*.s          assembly for every object (decomp-toolkit)\r\n\
         c/all_functions.c          C pseudocode for every function (Ghidra)\r\n\
         c/functions/*.c            the same, one file per function\r\n\
         c/functions.csv            address, name and size of every function\r\n\
         c/new_functions.txt        functions Ghidra found that symbols.txt lacks (symbols.txt format)\r\n\
         c/quality.txt              decompile problem counts (bad instructions, unaff_, ...)\r\n\
         c/export_table.txt         branch stubs (b X): thunks, and export entries that hold a data address\r\n\
         c/derived_signatures.txt   return types derived from callers (64-bit r3:r4, float f1)\r\n\
         ghidra/disk_symbols.txt    symbol maps found on disk (disc .map files, Dolphin Maps), applied\r\n\r\n\
         Rename functions in symbols.txt and run Decompile again to regenerate the\r\n\
         assembly with the new names; the recompiler uses symbols.txt too.\r\n\
         To turn this into a matching decomp project, start from\r\n\
         https://github.com/encounter/dtk-template and copy config/{id} into it.\r\n"
    )
}

fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

/// Small-data base registers (r13, r2) as the startup code (__init_registers)
/// sets them: `lis rN, hi` followed by `addi/ori rN, rN, lo`.
pub fn sda_bases(base: u32, image: &[u8]) -> (Option<u32>, Option<u32>) {
    let word = |i: usize| be32(image, i);
    let mut r13 = None;
    let mut r2 = None;
    let mut i = 0;
    while i + 8 <= image.len() && (r13.is_none() || r2.is_none()) {
        let a = word(i);
        let rd = (a >> 21) & 31;
        if a >> 26 == 15 && (a >> 16) & 31 == 0 && (rd == 13 || rd == 2) {
            let b = word(i + 4);
            let same = (b >> 21) & 31 == rd && (b >> 16) & 31 == rd;
            let hi = (a & 0xFFFF) << 16;
            let v = match b >> 26 {
                14 if same => Some(hi.wrapping_add(b as u16 as i16 as i32 as u32)),
                24 if same => Some(hi | (b & 0xFFFF)),
                _ => None,
            };
            if let Some(v) = v {
                let slot = if rd == 13 { &mut r13 } else { &mut r2 };
                if slot.is_none() && v >= 0x8000_0000 {
                    *slot = Some(v);
                }
            }
        }
        i += 4;
    }
    let _ = base;
    (r13, r2)
}

/// The DOL's sections laid out as they are in memory: (base address, bytes).
pub fn flat_image(dol: &[u8]) -> Option<(u32, Vec<u8>)> {
    if dol.len() < 0x100 {
        return None;
    }
    let secs: Vec<(u32, u32, u32)> = (0..18)
        .map(|i| {
            (
                be32(dol, i * 4),
                be32(dol, 0x48 + i * 4),
                be32(dol, 0x90 + i * 4),
            )
        })
        .filter(|&(off, addr, size)| {
            size > 0 && addr >= 0x8000_0000 && (off + size) as usize <= dol.len()
        })
        .collect();
    let base = secs.iter().map(|s| s.1).min()?;
    let end = secs.iter().map(|s| s.1 + s.2).max()?;
    let mut img = vec![0u8; (end - base) as usize];
    for (off, addr, size) in secs {
        let at = (addr - base) as usize;
        img[at..at + size as usize].copy_from_slice(&dol[off as usize..(off + size) as usize]);
    }
    Some((base, img))
}

// ---------------------------------------------------------------- Recompile --

/// Player defaults the studio writes into the built game's game.ini.
#[derive(Clone, Debug)]
pub struct PlayerConfig {
    pub resolution: String,
    pub fullscreen: bool,
    pub widescreen: bool,
    pub msaa: u32,
    /// "auto", "dx12", "vulkan", "gl"
    pub backend: String,
    /// Switchable patches on by default (comma-separated names).
    pub enable_patches: String,
}

impl Default for PlayerConfig {
    fn default() -> Self {
        Self {
            resolution: "1280x960".into(),
            fullscreen: false,
            widescreen: false,
            msaa: 4,
            backend: "auto".into(),
            enable_patches: String::new(),
        }
    }
}

pub struct RecompileOptions {
    pub player: PlayerConfig,
    pub symbols: Option<PathBuf>,
    pub switches: Option<PathBuf>,
    pub switch_names: String,
    pub build: bool,
    /// Custom GCRecomp checkout ("" = the studio's built-in copy).
    pub source_dir: String,
    /// Copy the disc image next to the built game.
    pub package_disc: Option<PathBuf>,
}

pub fn recompile(
    ctx: &Ctx,
    root: &Path,
    input: &Input,
    out: &Path,
    o: &RecompileOptions,
) -> Result<String, String> {
    let dir = out.join(format!("{}-recompiled", input.id));
    let out_dir = out;
    let rust = dir.join("rust");
    mkdir(&rust.join("src"))?;
    let lib_rs = rust.join("src/lib.rs");
    match &o.symbols {
        Some(s) => ctx.log(format!("Symbols: {}", s.display())),
        None => ctx.log(
            "No symbols: functions are found by scanning (works, but names are generic and \
             some code may be missed). Decompile first for better results.",
        ),
    }
    // The recompiler runs as a child process of this same .exe so its output
    // streams into the log and a crash can't take the window down.
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = Command::new(exe);
    cmd.arg("--recompile")
        .arg(&input.dol)
        .arg(&lib_rs)
        .current_dir(&dir);
    if let Some(s) = &o.symbols {
        // Functions the decompile found beyond symbols.txt (Ghidra's
        // c\new_functions.txt) are recompiled too.
        let extra = out.join(format!("{}-decomp", input.id)).join("c/new_functions.txt");
        let mut list = s.display().to_string();
        if extra.is_file() {
            let n = fs::read_to_string(&extra)
                .map(|t| t.lines().filter(|l| l.contains("type:function")).count())
                .unwrap_or(0);
            if n > 0 {
                ctx.log(format!("Also recompiling {n} functions the decompile found ({})", extra.display()));
                list = format!("{list};{}", extra.display());
            }
        }
        cmd.env("GCRECOMP_SYMBOLS", list);
    }
    if let Some(sw) = &o.switches {
        cmd.env("GCRECOMP_SWITCH_FILE", sw)
            .env("GCRECOMP_SWITCH_NAMES", &o.switch_names);
        ctx.log(format!(
            "Switchable patches: {} [{}]",
            disc::file_name(sw),
            o.switch_names
        ));
    }
    // REL modules (code the game loads with OSLink): recompiled too, each into
    // its own Rust module under rust/rels/.
    let rel_out = rust.join("rels");
    let _ = fs::remove_dir_all(&rel_out);
    if let Some(g) = &input.game {
        let rels = rel_files(g);
        if !rels.is_empty() {
            ctx.log(format!("Also recompiling {} REL modules from the disc", rels.len()));
            let list: Vec<String> = rels.iter().map(|p| p.display().to_string()).collect();
            cmd.env("GCRECOMP_RELS", list.join(";")).env("GCRECOMP_REL_OUT", &rel_out);
        }
    }
    ctx.progress(0.0, "Recompiling PowerPC -> Rust");
    ctx.run(&mut cmd)?;
    let size = fs::metadata(&lib_rs).map(|m| m.len()).unwrap_or(0);
    let lines = fs::read_to_string(&lib_rs)
        .map(|s| s.lines().count())
        .unwrap_or(0);
    let funcs = fs::read_to_string(&lib_rs)
        .map(|s| s.lines().filter(|l| l.starts_with("pub fn ")).count())
        .unwrap_or(0);
    ctx.log(format!(
        "Rust code: {} ({lines} lines, {funcs} functions, {} MB)",
        lib_rs.display(),
        size >> 20
    ));
    fs::write(rust.join("README.txt"), rust_readme(&input.id)).map_err(|e| e.to_string())?;
    if let Ok(code) = fs::read_to_string(&lib_rs) {
        let report = sdk_report(input, &code);
        for l in report.lines().take(14) {
            ctx.log(l.to_string());
        }
        fs::write(dir.join("sdk_report.txt"), report.replace('\n', "\r\n")).map_err(|e| e.to_string())?;
        ctx.log(format!("SDK report: {}", dir.join("sdk_report.txt").display()));
    }
    // Other programs on the disc (inside .tgc files, loose .dol files): each is
    // recompiled too, so the game can boot into them.
    if let Some(g) = &input.game {
        let extras = programs::find(g);
        let _ = fs::remove_dir_all(rust.join("extra"));
        for (i, e) in extras.iter().enumerate() {
            ctx.check()?;
            let out = rust.join("extra").join(&e.name);
            mkdir(&out)?;
            ctx.log(format!(
                "Extra program {}/{}: {} ({}, {} KB){}",
                i + 1,
                extras.len(),
                e.name,
                e.source,
                fs::metadata(&e.dol).map(|m| m.len() >> 10).unwrap_or(0),
                if e.symbols.is_some() { ", with symbols" } else { ", no symbols" }
            ));
            let symbols = programs::ensure_symbols(ctx, root, g, e, out_dir)?;
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let mut cmd = Command::new(exe);
            cmd.arg("--recompile").arg(&e.dol).arg(out.join("lib.rs")).current_dir(&out);
            if let Some(s) = &symbols {
                cmd.env("GCRECOMP_SYMBOLS", s);
            }
            ctx.progress(0.0, format!("Recompiling {}", e.name));
            ctx.run(&mut cmd)?;
        }
    }
    if !o.build {
        return Ok(format!("{} recompiled to {}", input.id, rust.display()));
    }
    build(ctx, root, input, &dir, o)
}

// --------------------------------------------------------------- Port to PC --

/// The whole flow in one job: disc image / archive / .dol (or a library game
/// ID) -> library (sys + files, symbols from gcdata, Dolphin patches) ->
/// symbols generated with decomp-toolkit if no decomp project has them ->
/// recompile -> native build -> <studio>\game-builds\<Title> (<ID>) with game.exe,
/// Launcher.exe, game.ini, input.ini, banner, saves/texture folders and the disc.
pub fn port(
    ctx: &Ctx,
    root: &Path,
    src: &str,
    out: &Path,
    search: &[PathBuf],
    player: PlayerConfig,
    source_dir: &str,
) -> Result<String, String> {
    // 1. The game, in the library.
    let mut game = match library::scan(root).into_iter().find(|g| g.id.eq_ignore_ascii_case(src)) {
        Some(g) => {
            ctx.log(format!("[1/4] {} is in the library", g.label()));
            g
        }
        None => {
            ctx.log(format!("[1/4] Importing {src}"));
            let opts = library::ImportOptions {
                copy_disc: true,
                extract_files: true,
            };
            library::import_game(ctx, root, Path::new(src), &opts, search)?
        }
    };
    ctx.check()?;
    // 2. Symbols: a decomp project's (gcdata) were taken at import. Without
    // them the recompiler and runtime only see generic names, so the runtime
    // can't replace SDK functions; generate them from the DOL instead.
    if game.symbols.is_none() {
        ctx.log("[2/4] No decomp project has symbols for this DOL: generating them with decomp-toolkit");
        if tools::find(root, "dtk").is_some() {
            let o = DecompileOptions {
                asm: true,
                c: false,
                feed_library: true,
            };
            match decompile(ctx, root, &Input::from_game(&game), out, &o) {
                Ok(_) => {
                    if let Some(g) = library::load(&game.dir) {
                        game = g;
                    }
                }
                Err(e) => ctx.log(format!("  symbol generation failed ({e}); continuing with function scanning")),
            }
        } else {
            ctx.log("  decomp-toolkit not found; continuing with function scanning");
        }
    } else {
        ctx.log(format!("[2/4] Symbols: {}", game.symbols_from));
    }
    ctx.check()?;
    // The native runtime reads all game data from a disc image. A loose DOL
    // that came with its sys\ + files\ gets one built from them.
    if game.disc.is_none() {
        let has = |p: &str| game.dir.join(p).exists();
        if has("sys/fst.bin") && has("sys/boot.bin") && has("sys/bi2.bin") && has("sys/apploader.img") && has("files") {
            let iso = game.dir.join("disc.iso");
            disc::build_gcm(ctx, &game.dir, &iso)?;
            game.disc = Some(iso);
        } else {
            ctx.log(
                "No disc image and no complete sys\\ + files\\ next to the DOL: game.exe will ask \
                 for the disc image at first start.",
            );
        }
    }
    // 3 + 4. Recompile and build, with the disc packaged next to game.exe.
    ctx.log("[3/4] Recompiling PowerPC -> Rust");
    let input = Input::from_game(&game);
    let o = RecompileOptions {
        player,
        symbols: game.symbols.clone(),
        switches: game.switches.clone(),
        switch_names: game.switch_names.clone(),
        build: true,
        source_dir: source_dir.to_string(),
        package_disc: game.disc.clone(),
    };
    let r = recompile(ctx, root, &input, out, &o)?;
    let pc = game_build_dir(root, &out.join(format!("{}-recompiled", game.id)), &game.id, &game.title);
    ctx.log(format!("[4/4] Ready: {}", pc.display()));
    Ok(format!("{r}\nStart {}", pc.join("Launcher.exe").display()))
}

/// Names of the SDK functions the generic runtime replaces, read from its
/// embedded source (`h.insert("NAME", ...)` and `for name in [...]` lists).
pub(crate) fn runtime_hooks() -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::new();
    for (_, data) in source::files_matching("play/src/") {
        let text = String::from_utf8_lossy(&data);
        for part in text.split("h.insert(\"").skip(1) {
            if let Some(end) = part.find('"') {
                out.insert(part[..end].to_string());
            }
        }
        for block in text.split("for name in [").skip(1) {
            let list = block.split(']').next().unwrap_or("");
            for n in list.split('"').skip(1).step_by(2) {
                out.insert(n.to_string());
            }
        }
    }
    out
}

/// What the game uses of the Dolphin SDK and how the runtime covers it.
pub fn sdk_report(input: &Input, lib_rs: &str) -> String {
    // Function names from the generated SYMBOLS table: `(0x800..., "name"),`
    let names: std::collections::BTreeSet<&str> = lib_rs
        .split("pub static SYMBOLS")
        .nth(1)
        .unwrap_or("")
        .lines()
        .filter_map(|l| l.split('"').nth(1))
        .collect();
    let hooks = runtime_hooks();
    let libs: &[(&str, &[&str])] = &[
        ("OS threads", &["OSCreateThread", "OSResumeThread", "OSSleepThread", "OSWakeupThread"]),
        ("OS alarms", &["OSSetAlarm", "OSSetPeriodicAlarm", "OSCancelAlarm"]),
        ("OS interrupts", &["OSRestoreInterrupts", "OSEnableInterrupts"]),
        ("VI (video)", &["VIWaitForRetrace", "VISetPreRetraceCallback", "VISetPostRetraceCallback"]),
        ("GX (graphics)", &["GXDrawDone", "GXFlush", "GXBegin", "GXSetDrawDoneCallback", "GXSetDrawSyncCallback", "GXWaitDrawDone"]),
        ("PAD (controllers)", &["PADRead", "PADReset", "PADControlMotor", "PADSetSamplingCallback"]),
        ("SI (serial)", &["SIProbe", "SIGetType", "SIGetTypeAsync"]),
        ("DVD (disc)", &["DVDReadAsyncPrio", "DVDReadPrio", "DVDReadAbsAsyncPrio", "DVDCancel", "DVDPrepareStreamAsync"]),
        ("CARD (memory card)", &["CARDMount", "CARDMountAsync", "CARDOpen", "CARDCreateAsync", "CARDReadAsync", "CARDWriteAsync", "CARDGetResultCode"]),
        ("AI (audio out)", &["AIInitDMA", "AIStartDMA", "AIRegisterDMACallback"]),
        ("AX (audio mixer)", &["__AXOutInitDSP", "DSPSendMailToDSP"]),
        ("DSP", &["DSPAddTask", "DSPSendMailToDSP", "DSPCheckMailFromDSP"]),
        ("ARAM / ARQ", &["ARStartDMA", "ARQPostRequest"]),
    ];
    let mut r = format!(
        "SDK report for {} ({})\n\nLibrary              used  handled by the runtime\n",
        input.title, input.id
    );
    let mut gaps = Vec::new();
    for (lib, funcs) in libs {
        let used: Vec<&str> = funcs.iter().copied().filter(|f| names.contains(f)).collect();
        if used.is_empty() {
            r += &format!("{lib:20} no\n");
            continue;
        }
        let handled = used.iter().filter(|f| hooks.contains(**f) || f.ends_with("Callback") || f.starts_with("VI")).count();
        r += &format!("{lib:20} yes   {handled}/{} key functions\n", used.len());
        for f in used.iter().filter(|f| !(hooks.contains(**f) || f.ends_with("Callback") || f.starts_with("VI"))) {
            gaps.push(format!("{lib}: {f} runs as recompiled code"));
        }
    }
    let any = |pats: &[&str]| names.iter().any(|n| pats.iter().any(|p| n.contains(p)));
    let audio = if any(&["JASystem", "JASDriver", "JAInter", "JAIBasic"]) {
        "JAudio (Nintendo EAD). Its own DSP microcode isn't emulated: the AI/DSP layers keep the game running, sound is silent."
    } else if any(&["sndInit", "sndPushGroup", "hwInit"]) && !names.contains("__AXOutNewFrame") {
        "MusyX with its own DSP microcode: not emulated, sound is silent."
    } else if names.contains("__AXOutNewFrame") {
        "AX: mixed on the host (gcrecomp-ax), full sound."
    } else if names.contains("AIInitDMA") {
        "AI DMA from CPU-mixed buffers: played as is."
    } else {
        "no known audio engine found"
    };
    r += &format!("\nAudio engine: {audio}\n");
    if names.contains("DVDPrepareStreamAsync") {
        r += "Disc audio streaming (DTK) is used: streamed music isn't played yet.\n";
    }
    let sdk_like = |n: &str| {
        ["OS", "GX", "VI", "PAD", "SI", "DVD", "CARD", "AI", "AX", "AR", "DSP", "EXI"]
            .iter()
            .any(|p| n.starts_with(p) && n[p.len()..].starts_with(|c: char| c.is_ascii_uppercase()))
    };
    let replaced: Vec<&str> = names.iter().copied().filter(|n| hooks.contains(*n)).collect();
    r += &format!(
        "\nReplaced by host code: {} functions\n  {}\n",
        replaced.len(),
        replaced.join(" ")
    );
    let sdk_total = names.iter().filter(|n| sdk_like(n)).count();
    r += &format!(
        "\nOther SDK functions ({}) run as recompiled code on the emulated hardware registers.\n",
        sdk_total.saturating_sub(replaced.len())
    );
    if !gaps.is_empty() {
        r += "\nNotes:\n";
        for g in gaps {
            r += &format!("  {g}\n");
        }
    }
    r
}

fn rust_readme(id: &str) -> String {
    format!(
        "Recompiled Rust code for {id}\r\n\r\n\
         src/lib.rs           every function of main.dol translated to Rust\r\n\
         src/game_image.bin   the DOL's data, loaded into memory at startup\r\n\r\n\
         This is the 'recompiled' crate of GCRecomp: it is built together with the\r\n\
         native runtime (game/) into game.exe. Tick \"Build native executable\" in the\r\n\
         studio to do that automatically.\r\n"
    )
}

/// Where a game's playable build goes: `<studio>\game-builds\<Title> (<ID>)`,
/// one folder per game with everything it needs to run (game.exe, Launcher,
/// game.ini, input.ini, DLLs, the disc, saves, textures). The generated code
/// and debug logs stay in `<out>\<ID>-recompiled`. A build from before this
/// layout (`<ID>-recompiled\pc`) is moved here the first time.
pub fn game_build_dir(root: &Path, rec_dir: &Path, id: &str, title: &str) -> PathBuf {
    let clean: String = title
        .chars()
        .map(|c| if "<>:\"/\\|?*".contains(c) || c.is_control() { ' ' } else { c })
        .collect();
    let clean = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    let clean = clean.trim_end_matches('.').trim();
    let name = if clean.is_empty() { id.to_string() } else { format!("{clean} ({id})") };
    let dir = root.join("game-builds").join(name);
    let old = rec_dir.join("pc");
    if !dir.exists() && old.join("game.exe").is_file() {
        let _ = fs::create_dir_all(root.join("game-builds"));
        match fs::rename(&old, &dir) {
            Ok(()) => log::info!("Moved the game build {} -> {}", old.display(), dir.display()),
            // In use (the game is running) or another drive: keep using it there.
            Err(_) => return old,
        }
    }
    dir
}

/// Build game.exe from the recompiled code and package it in game-builds.
fn build(
    ctx: &Ctx,
    root: &Path,
    input: &Input,
    dir: &Path,
    o: &RecompileOptions,
) -> Result<String, String> {
    let cargo_exe =
        tools::find(root, "rust").ok_or("Rust is missing. Get it on the Dependencies page.")?;
    if tools::find(root, "msvc").is_none() {
        ctx.log("Warning: Visual Studio Build Tools (C++) not found; linking will likely fail.");
    }
    let mut custom = o.source_dir.trim().to_string();
    let mut src = source::ensure(ctx, root, &custom)?;
    // Every game builds with the generic runtime (play/), which covers the
    // whole Dolphin SDK and takes everything game-specific from the game's
    // symbols (gcdata), disc and game.ini. The older hand-tuned runtime
    // (game/) is only used when asked for with GCRECOMP_RUNTIME=game.
    let tuned = std::env::var("GCRECOMP_RUNTIME").is_ok_and(|v| v.eq_ignore_ascii_case("game"))
        && src.join("game/Cargo.toml").is_file();
    // Check before writing anything: a folder without the generic runtime
    // can't build this game, so use the studio's own copy and leave that
    // folder's recompiled crate alone.
    if !tuned && !src.join("play/Cargo.toml").is_file() {
        ctx.log(format!(
            "{} has no play/ runtime; building with the studio's built-in source instead",
            src.display()
        ));
        custom.clear();
        src = source::ensure(ctx, root, "")?;
    }
    let (package, built_exe) = if tuned && src.join("game/Cargo.toml").is_file() {
        ("game", "game.exe")
    } else {
        ("gcrecomp-play", "play.exe")
    };
    let gen = src.join("recompiled/src");
    // REL modules: their crates exist in this source, and the recompile made some.
    let has_rels = dir.join("rust/rels/modules.txt").is_file();
    let rels = package == "gcrecomp-play" && has_rels && src.join("recompiled/rels/r0/Cargo.toml").is_file();
    if has_rels && !rels {
        ctx.log(format!(
            "{} can't build REL modules (no recompiled/rels); the game will stop at its first REL call",
            src.display()
        ));
    }
    let files = crate_files(ctx, input, dir, package == "gcrecomp-play", rels)?;
    if !custom.is_empty() {
        backup_generated(ctx, &gen, &files)?;
    }
    // Remove modules of programs from an earlier build.
    if let Ok(rd) = fs::read_dir(&gen) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if !files.iter().any(|(f, _)| *f == n) && (n.ends_with(".rs") || n.ends_with(".bin")) {
                let _ = fs::remove_file(e.path());
            }
        }
    }
    mkdir(&gen)?;
    for (name, data) in &files {
        let p = gen.join(name);
        // Unchanged files keep their time so cargo doesn't rebuild them;
        // changed ones get a new one (cargo compares times, not contents).
        if fs::read(&p).ok().as_deref() != Some(&data[..]) {
            fs::write(&p, data).map_err(|e| format!("{}: {e}", p.display()))?;
            touch(&p)?;
        }
    }
    if src.join("recompiled/rels/r0/Cargo.toml").is_file() {
        write_rel_shards(ctx, &src, &dir.join("rust/rels"), rels)?;
    }
    ctx.log(format!("Building in {} (runtime: {package})", src.display()));
    ctx.progress(0.0, "Building native game (first build: 15-30 minutes)");
    let mut cargo = Command::new(&cargo_exe);
    tools::cargo_env(root, &mut cargo);
    cargo
        .args(["build", "--profile", "game", "-p", package])
        .current_dir(&src);
    ctx.run(&mut cargo)?;

    let pc = game_build_dir(root, dir, &input.id, &input.title);
    mkdir(&pc)?;
    copy(&src.join("target/game").join(built_exe), &pc.join("game.exe"))?;
    if package == "gcrecomp-play" {
        write_game_files(ctx, input, &pc, o)?;
    }
    copy(
        &src.join("GameCubeRecompiled/SDL2.dll"),
        &pc.join("SDL2.dll"),
    )?;
    // The Visual C++ runtime, app-local so the game runs on PCs without it.
    let sys =
        PathBuf::from(std::env::var("SystemRoot").unwrap_or("C:\\Windows".into())).join("System32");
    for dll in ["vcruntime140.dll", "vcruntime140_1.dll"] {
        if sys.join(dll).is_file() {
            copy(&sys.join(dll), &pc.join(dll))?;
        }
    }
    // The disc banner: the launcher shows it (and reads the game's name from it).
    if let Some(bnr) = input
        .game
        .as_ref()
        .map(|g| g.dir.join("files/opening.bnr"))
        .filter(|p| p.is_file())
    {
        copy(&bnr, &pc.join("opening.bnr"))?;
    }
    // One launcher for every game: it reads game.ini and opening.bnr.
    if src.join("launcher/Cargo.toml").is_file() {
        ctx.progress(0.0, "Building the launcher");
        let mut l = Command::new(&cargo_exe);
        tools::cargo_env(root, &mut l);
        l.args(["build", "--release"])
            .current_dir(src.join("launcher"));
        ctx.run(&mut l)?;
        // .cargo/config.toml puts every build under the source's target/.
        let built = [
            src.join("target/release/GameLauncher.exe"),
            src.join("launcher/target/release/GameLauncher.exe"),
        ]
        .into_iter()
        .find(|p| p.is_file())
        .ok_or("the launcher built but GameLauncher.exe wasn't found")?;
        copy(&built, &pc.join("Launcher.exe"))?;
    }
    if let Some(iso) = &o.package_disc {
        let dst = pc.join(format!("{}.iso", input.id));
        if !dst.exists() {
            disc::copy_with_progress(ctx, iso, &dst)?;
        }
    }
    fs::write(
        pc.join("README.txt"),
        pc_readme(input, o.package_disc.is_some()),
    )
    .map_err(|e| e.to_string())?;
    Ok(format!(
        "{} built: {}",
        input.id,
        pc.join("game.exe").display()
    ))
}

/// Spread the recompiled REL modules (`rels`: the recompile's rust/rels/) over
/// the source's REL crates (recompiled/rels/r0..), largest first onto the
/// emptiest crate, so they compile in parallel. With `use_rels` false every
/// crate is emptied.
fn write_rel_shards(ctx: &Ctx, src: &Path, rels: &Path, use_rels: bool) -> Result<(), String> {
    let n = programs::REL_SHARDS;
    let mut mods: Vec<(String, u64)> = Vec::new();
    if use_rels {
        let index = fs::read_to_string(rels.join("modules.txt")).map_err(|e| e.to_string())?;
        for line in index.lines() {
            let Some(stem) = line.split('\t').next().filter(|s| !s.is_empty()) else { continue };
            let size = fs::metadata(rels.join(format!("{stem}.rs"))).map(|m| m.len()).unwrap_or(0);
            mods.push((stem.to_string(), size));
        }
    }
    mods.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut shards: Vec<(u64, Vec<String>)> = vec![(0, Vec::new()); n];
    for (stem, size) in mods.iter() {
        let i = (0..n).min_by_key(|&i| (shards[i].0, i)).unwrap_or(0);
        shards[i].0 += size;
        shards[i].1.push(stem.clone());
    }
    for (i, (_, stems)) in shards.iter_mut().enumerate() {
        stems.sort();
        let dst = src.join(format!("recompiled/rels/r{i}/src"));
        mkdir(&dst)?;
        let mut lib = format!(
            "//! Recompiled REL modules, shard {i} (written by GCRecomp Studio).\n\
             #![allow(warnings, clippy::all, clippy::pedantic, clippy::nursery)]\n\n"
        );
        for s in stems.iter() {
            lib += &format!("#[path = \"{s}.rs\"]\npub mod {s};\n");
        }
        lib += "\npub static MODULES: &[gcrecomp_core::runtime::rel::Module] = &[";
        for s in stems.iter() {
            lib += &format!("{s}::MODULE, ");
        }
        lib += "];\n";
        let mut want: Vec<(String, Vec<u8>)> = vec![("lib.rs".into(), lib.into_bytes())];
        for s in stems.iter() {
            let p = rels.join(format!("{s}.rs"));
            want.push((format!("{s}.rs"), fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?));
        }
        if let Ok(rd) = fs::read_dir(&dst) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if name.ends_with(".rs") && !want.iter().any(|(f, _)| *f == name) {
                    let _ = fs::remove_file(e.path());
                }
            }
        }
        for (name, data) in &want {
            let p = dst.join(name);
            if fs::read(&p).ok().as_deref() != Some(&data[..]) {
                fs::write(&p, data).map_err(|e| format!("{}: {e}", p.display()))?;
                touch(&p)?;
            }
        }
    }
    if !mods.is_empty() {
        ctx.log(format!("REL modules: {} in {n} crates", mods.len()));
    }
    Ok(())
}

/// The disc's REL modules (`.rel` files anywhere under files/).
fn rel_files(game: &Game) -> Vec<PathBuf> {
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
    walk(&game.dir.join("files"), &mut out);
    out.sort();
    out
}

/// Everything the generic runtime reads next to game.exe, made for this game:
/// game.ini (identity + player defaults + patch list), input.ini (controls),
/// the save folder, and the texture-pack folder.
fn write_game_files(ctx: &Ctx, input: &Input, pc: &Path, o: &RecompileOptions) -> Result<(), String> {
    let p = &o.player;
    let patches: Vec<&str> = o
        .switch_names
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let disc_line = o
        .package_disc
        .as_ref()
        .map(|_| format!("{}.iso", input.id))
        .unwrap_or_default();
    let ini = format!(
        "; {title} - made by GCRecomp Studio. Command-line options override these.\r\n\
         id = {id}\r\n\
         title = {title}\r\n\
         ; Disc image (empty = look next to game.exe, else ask once). Any format: iso gcm rvz wia gcz ciso.\r\n\
         disc = {disc_line}\r\n\
         ; Window size = render resolution (e.g. 1920x1080, 3840x2160).\r\n\
         resolution = {res}\r\n\
         fullscreen = {fs}\r\n\
         ; 16:9 output (also turns on patches named \"16:9\"/\"Widescreen\").\r\n\
         widescreen = {ws}\r\n\
         ; Anti-aliasing samples: 1, 2, 4, 8.\r\n\
         msaa = {msaa}\r\n\
         ; Graphics API: auto, dx12, vulkan, gl.\r\n\
         backend = {backend}\r\n\
         ; Patches compiled into this build: {list}\r\n\
         enable_patches = {on}\r\n",
        title = input.title,
        id = input.id,
        res = p.resolution,
        fs = p.fullscreen,
        ws = p.widescreen,
        msaa = p.msaa,
        backend = p.backend,
        list = if patches.is_empty() { "(none)".to_string() } else { patches.join(", ") },
        on = p.enable_patches,
    );
    fs::write(pc.join("game.ini"), ini).map_err(|e| e.to_string())?;
    let input_ini = pc.join("input.ini");
    if !input_ini.exists() {
        fs::write(&input_ini, DEFAULT_INPUT_INI).map_err(|e| e.to_string())?;
    }
    let saves = pc.join("saves").join(&input.id).join("card_a");
    mkdir(&saves)?;
    let tex = pc.join("textures").join(&input.id);
    mkdir(&tex)?;
    let _ = fs::write(
        pc.join("textures").join("README.txt"),
        "Texture packs: put Dolphin-format replacement textures (tex1_WxH_..._N.png)\r\n\
         in textures\\<GAME ID>\\ (sub-folders are fine). Run game.exe --dump-textures to\r\n\
         save the game's own textures to textures\\<GAME ID>\\dump with matching names.\r\n",
    );
    ctx.log(format!("Game files: game.ini, input.ini, {}, {}", saves.display(), tex.display()));
    Ok(())
}

/// Controls for the generic runtime (edit to remap).
const DEFAULT_INPUT_INI: &str = "; Controls. Keys use their names on a US keyboard layout (Space, Enter, A-Z,\r\n\
; 0-9, Up/Down/Left/Right, LShift, RShift, LCtrl, Tab, ...). Mouse buttons: Mouse1-3.\r\n\
; Gamepad buttons: South East West North Start Back LB RB LT RT LS RS DUp DDown DLeft DRight\r\n\
; (South = A on Xbox pads / B on Nintendo layouts). Sticks are analog automatically.\r\n\
[keyboard]\r\n\
A = Space\r\nB = X\r\nX = C\r\nY = V\r\nZ = Z\r\nL = Q\r\nR = E\r\nStart = Enter\r\n\
DUp = Up\r\nDDown = Down\r\nDLeft = Left\r\nDRight = Right\r\n\
StickUp = W\r\nStickDown = S\r\nStickLeft = A\r\nStickRight = D\r\n\
CUp = I\r\nCDown = K\r\nCLeft = J\r\nCRight = L\r\n\
; Hold to walk (half stick).\r\nModifier = LShift\r\n\
[gamepad]\r\n\
A = South\r\nB = West\r\nX = East\r\nY = North\r\nZ = RB\r\nL = LT\r\nR = RT\r\nStart = Start\r\n\
DUp = DUp\r\nDDown = DDown\r\nDLeft = DLeft\r\nDRight = DRight\r\n\
[ports]\r\n\
; What drives each controller port: keyboard, gamepad1-4, keyboard+gamepad1, none.\r\n\
port1 = keyboard+gamepad1\r\nport2 = gamepad2\r\nport3 = gamepad3\r\nport4 = gamepad4\r\n\
; Mouse movement moves the C-stick (yes/no).\r\nmouse_cstick = no\r\n";

fn pc_readme(input: &Input, has_disc: bool) -> String {
    let disc_line = if has_disc {
        format!(
            "  {}.iso       the disc image (game data is read from it)\r\n",
            input.id
        )
    } else {
        "  (put the game's disc image in this folder - iso, gcm, rvz, wia, gcz, ciso -\r\n\
         \x20  or the game asks for it once at the first start)\r\n"
            .to_string()
    };
    format!(
        "{title} - native PC build made by GCRecomp Studio\r\n\r\n\
         Start Launcher.exe (settings + PLAY) or game.exe directly.\r\n\r\n\
         \x20 Launcher.exe      resolution, anti-aliasing, graphics API, 60 FPS,\r\n\
         \x20                   widescreen, fullscreen, disc image; then starts the game\r\n\
         \x20 game.exe          the recompiled game\r\n\
         \x20 game.ini          settings: resolution, fullscreen, widescreen, anti-aliasing,\r\n\
         \x20                   graphics API, disc image, patches\r\n\
         \x20 input.ini         keyboard / gamepad controls and controller ports\r\n\
         \x20 saves\\{id}\\card_a  memory card saves (.gci, Dolphin-compatible; a Dolphin\r\n\
         \x20                   memory card image card_a.raw there is used instead if present)\r\n\
         \x20 textures\\{id}     Dolphin-format texture packs\r\n\
         \x20 SDL2.dll          audio / controllers\r\n\
         \x20 vcruntime140*.dll Visual C++ runtime\r\n\
         {disc_line}\r\n\
         Keys: Esc = quit, F11 = fullscreen. Controls are listed in input.ini.\r\n\
         Options: --res 1920x1080 --fullscreen --widescreen --msaa 4\r\n\
         \x20        --backend dx12|vulkan|gl --iso PATH --patch NAME\r\n",
        title = input.title,
        id = input.id
    )
}

/// `GCRecompStudio.exe --recompile <main.dol> <out lib.rs>`: the recompiler
/// itself, run as a child process by `recompile`.
pub fn recompile_child(dol: &str, out: &str) -> i32 {
    struct Stdout;
    impl log::Log for Stdout {
        fn enabled(&self, m: &log::Metadata) -> bool {
            m.level() <= log::Level::Info
        }
        fn log(&self, r: &log::Record) {
            if self.enabled(r.metadata()) {
                println!("{:5} {}", r.level(), r.args());
            }
        }
        fn flush(&self) {}
    }
    let _ = log::set_boxed_logger(Box::new(Stdout));
    log::set_max_level(log::LevelFilter::Info);
    use gcrecomp_core::recompiler::{parser::DolFile, pipeline::RecompilationPipeline};
    let data = match fs::read(dol) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("can't read {dol}: {e}");
            return 1;
        }
    };
    let parsed = match DolFile::parse(&data, dol) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("not a valid DOL: {e}");
            return 1;
        }
    };
    println!(
        "main.dol: {} text + {} data sections, entry 0x{:08X}",
        parsed.text_sections.len(),
        parsed.data_sections.len(),
        parsed.entry_point
    );
    match RecompilationPipeline::recompile(&parsed, out) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("recompile failed: {e:#}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_small_data_bases() {
        // lis r13,0x8035 ; addi r13,r13,-0x1000 ; lis r2,0x8034 ; ori r2,r2,0x1234
        let mut img = Vec::new();
        for w in [0x3DA0_8035u32, 0x39AD_F000, 0x3C40_8034, 0x6042_1234] {
            img.extend(w.to_be_bytes());
        }
        assert_eq!(
            sda_bases(0x8000_3100, &img),
            (Some(0x8034_F000), Some(0x8034_1234))
        );
    }

    #[test]
    fn flat_image_places_sections() {
        let mut dol = vec![0u8; 0x120];
        // text0: file 0x100, addr 0x80003100, size 0x10; data0: file 0x110 at +0x20.
        dol[0..4].copy_from_slice(&0x100u32.to_be_bytes());
        dol[0x48..0x4C].copy_from_slice(&0x8000_3100u32.to_be_bytes());
        dol[0x90..0x94].copy_from_slice(&0x10u32.to_be_bytes());
        dol[0x1C..0x20].copy_from_slice(&0x110u32.to_be_bytes());
        dol[0x64..0x68].copy_from_slice(&0x8000_3120u32.to_be_bytes());
        dol[0xAC..0xB0].copy_from_slice(&0x10u32.to_be_bytes());
        dol[0x100] = 0xAA;
        dol[0x110] = 0xBB;
        let (base, img) = flat_image(&dol).unwrap();
        assert_eq!(base, 0x8000_3100);
        assert_eq!(img.len(), 0x30);
        assert_eq!((img[0], img[0x20]), (0xAA, 0xBB));
    }

    #[test]
    fn finds_and_reads_symbol_maps_on_disk() {
        let d = std::env::temp_dir().join(format!("gcr-disksyms-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("sys")).unwrap();
        fs::create_dir_all(d.join("files/debug")).unwrap();
        fs::create_dir_all(d.join("GAME-decomp")).unwrap();
        fs::write(d.join("sys/main.dol"), b"").unwrap();
        fs::write(
            d.join("files/debug/framework.MAP"),
            "Link map of __start\n.text section layout\n  Starting        Virtual\n  address  Size   address\n  00000000 000040 80005940  4 DVDOpen \tdvd.a dvdfs.c\n  00000040 000020 80005980  4 Foo::Bar(int) \tfoo.o\n",
        )
        .unwrap();
        fs::write(d.join("names.csv"), "Name,Location,Function Size\nMyFunc,80006000,32\n").unwrap();
        fs::write(d.join("GAME-decomp/functions.csv"), "Name,Location\nX,80007000\n").unwrap();
        let input = Input {
            id: "GAME".into(),
            title: String::new(),
            dol: d.join("sys/main.dol"),
            symbols: None,
            game: None,
        };
        let found = disk_symbol_files(&input);
        let names: Vec<String> =
            found.iter().map(|p| p.file_name().unwrap().to_string_lossy().to_string()).collect();
        assert!(names.contains(&"framework.MAP".to_string()), "{names:?}");
        assert!(names.contains(&"names.csv".to_string()), "{names:?}");
        assert!(!names.contains(&"functions.csv".to_string()), "decomp output must be skipped");
        let out = d.join("disk_symbols.txt");
        let ctx = Ctx::default();
        assert_eq!(write_disk_symbols(&ctx, &found, &out), 3);
        let t = fs::read_to_string(&out).unwrap();
        assert!(t.contains("DVDOpen = .text:0x80005940; // type:function size:0x40 prio:1"), "{t}");
        assert!(t.contains("Foo__Bar = .text:0x80005980;"), "{t}");
        assert!(t.contains("MyFunc = .text:0x80006000; // type:function size:0x20\n"), "{t}");
        let _ = fs::remove_dir_all(&d);
    }
}
