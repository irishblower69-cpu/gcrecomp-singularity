//! NWiiRecomp as a second recompiler on the Recompile page.
//!
//! NWiiRecomp (BlackLine Interactive, github.com/BlackLineInteractive/NWiiRecomp)
//! turns a DOL into C++ plus a copy of its HLE runtime (SDL2 + OpenGL), exported
//! as a CMake project. Its license allows personal, educational and
//! non-commercial use only and asks for credit to the author; the studio never
//! bundles it, it downloads and builds it into <studio>\tools\nwiirecomp\:
//!
//!   src\      git clone of the repository
//!   wrapper\  CMakeLists.txt that builds only the recompiler + runtime (not
//!             nWiiStudio, whose raylib/ImGui downloads aren't needed)
//!   deps\     SDL2, tomlplusplus and glad, fetched once by CMake and reused
//!             by every exported game build
//!   build\    nwiirecomp.exe
//!
//! A recompile writes <out>\<ID>-nwiirecomp\ with config.toml (recompiler and
//! runtime settings in one file), symbols.csv (from symbols.txt), export\ (the
//! generated project), build\ (its CMake build) and run.bat.

use crate::jobs::Ctx;
use crate::nwiirel;
use crate::ops::Input;
use crate::tools;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const REPO: &str = "https://github.com/BlackLineInteractive/NWiiRecomp.git";
pub const CREDIT: &str = "NWiiRecomp by Volodymyr Vovchok (BlackLine Interactive). \
    Custom license: personal, educational and non-commercial use only.";

/// Which recompiler the Recompile page uses.
#[derive(Clone, Copy, PartialEq, Default, Debug)]
pub enum Engine {
    #[default]
    GcRecomp,
    NWiiRecomp,
}

impl Engine {
    pub fn label(self) -> &'static str {
        match self {
            Engine::GcRecomp => "GCRecomp (built in, PowerPC -> Rust)",
            Engine::NWiiRecomp => "NWiiRecomp (external, PowerPC -> C++)",
        }
    }
}

pub fn home(root: &Path) -> PathBuf {
    tools::tools_dir(root).join("nwiirecomp")
}

/// nwiirecomp.exe, if it was built.
pub fn recompiler(root: &Path) -> Option<PathBuf> {
    let b = home(root).join("build");
    [b.join("nWiiRecomp/Release/nwiirecomp.exe"), b.join("nWiiRecomp/nwiirecomp.exe")]
        .into_iter()
        .find(|p| p.is_file())
        .or_else(|| tools::find_file(&b, "nwiirecomp.exe", 3))
}

fn runtime_src(root: &Path) -> PathBuf {
    home(root).join("src/nWiiRuntime")
}

fn sigdb(root: &Path) -> PathBuf {
    home(root).join("src/third_party/dolphin-sigdb/totaldb.dsy")
}

/// CMake that can drive Visual Studio: the copy inside Visual Studio first.
pub fn cmake(root: &Path) -> Option<PathBuf> {
    tools::find(root, "msvc")
        .map(|vs| vs.join(r"Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin\cmake.exe"))
        .filter(|p| p.is_file())
        .or_else(|| tools::which("cmake.exe"))
}

/// What is missing before NWiiRecomp can run / build, in words.
pub fn missing(root: &Path) -> Vec<String> {
    let mut m = Vec::new();
    if recompiler(root).is_none() {
        m.push(format!(
            "NWiiRecomp is not set up (expected nwiirecomp.exe under {})",
            home(root).join("build").display()
        ));
    }
    if tools::find(root, "msvc").is_none() {
        m.push("Visual Studio Build Tools (C++) - install them on the Dependencies page".into());
    }
    if cmake(root).is_none() {
        m.push("CMake (comes with Visual Studio's \"C++ CMake tools\" component)".into());
    }
    m
}

const WRAPPER: &str = r#"# Written by GCRecomp Studio. Builds NWiiRecomp (BlackLine Interactive,
# custom non-commercial license, see ../src/LICENSE) without nWiiStudio, whose
# raylib/ImGui downloads aren't needed to recompile. Shallow dependency clones.
cmake_minimum_required(VERSION 3.20)
project(nWiiRecomp LANGUAGES C CXX)
set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)
set(NWII_SRC "${CMAKE_CURRENT_LIST_DIR}/../src")
include(FetchContent)
FetchContent_Declare(tomlplusplus
    GIT_REPOSITORY https://github.com/marzer/tomlplusplus.git
    GIT_TAG v3.4.0 GIT_SHALLOW TRUE)
FetchContent_MakeAvailable(tomlplusplus)
FetchContent_Declare(SDL2
    GIT_REPOSITORY https://github.com/libsdl-org/SDL.git
    GIT_TAG release-2.28.5 GIT_SHALLOW TRUE)
set(SDL2_DISABLE_INSTALL ON CACHE BOOL "" FORCE)
FetchContent_MakeAvailable(SDL2)
add_subdirectory(${NWII_SRC}/nWiiAnalyzer nWiiAnalyzer)
add_subdirectory(${NWII_SRC}/nWiiRecomp nWiiRecomp)
add_subdirectory(${NWII_SRC}/nWiiRuntime nWiiRuntime)
"#;

fn slash(p: &Path) -> String {
    p.display().to_string().replace('\\', "/")
}

/// The studio's changes to NWiiRecomp, applied after cloning (and again to an
/// existing copy): an `hle_skip` list in config.toml (see vsync_thread_game)
/// and GCC byte-swap builtins mapped for MSVC in the runtime header.
const PATCH: &str = include_str!("nwiirecomp.patch");

/// Apply PATCH to the NWiiRecomp sources unless it already is.
fn apply_patch(ctx: &Ctx, git: &Path, h: &Path, src: &Path) -> Result<(), String> {
    let file = h.join("studio.patch");
    fs::write(&file, PATCH).map_err(|e| e.to_string())?;
    let git_apply = |extra: &[&str]| {
        let mut c = Command::new(git);
        c.current_dir(src).args(["apply", "--ignore-whitespace"]).args(extra).arg(&file);
        c
    };
    let applied = git_apply(&["--check", "--reverse"]).output().is_ok_and(|o| o.status.success());
    if applied {
        return Ok(());
    }
    ctx.log("Applying the studio's NWiiRecomp changes (hle_skip; MSVC byte-swap builtins)");
    ctx.run(&mut git_apply(&[]))
}

/// Download (git clone) and build NWiiRecomp into tools\nwiirecomp.
pub fn setup(ctx: &Ctx, root: &Path) -> Result<String, String> {
    let h = home(root);
    let src = h.join("src");
    let cm = cmake(root).ok_or("CMake not found: install Visual Studio's C++ CMake tools")?;
    if tools::find(root, "msvc").is_none() {
        return Err("Visual Studio Build Tools (C++) are needed to build NWiiRecomp".into());
    }
    let git = tools::find(root, "git").ok_or("Git is needed to download NWiiRecomp")?;
    if !src.join("CMakeLists.txt").is_file() {
        fs::create_dir_all(&h).map_err(|e| e.to_string())?;
        ctx.progress(0.0, "Downloading NWiiRecomp");
        ctx.run(Command::new(&git).args(["clone", "--depth", "1", REPO]).arg(&src))?;
    }
    apply_patch(ctx, &git, &h, &src)?;
    fs::create_dir_all(h.join("wrapper")).map_err(|e| e.to_string())?;
    fs::write(h.join("wrapper/CMakeLists.txt"), WRAPPER).map_err(|e| e.to_string())?;
    ctx.progress(0.0, "Configuring NWiiRecomp (downloads SDL2, tomlplusplus, glad once)");
    ctx.run(
        Command::new(&cm)
            .arg("-S")
            .arg(h.join("wrapper"))
            .arg("-B")
            .arg(h.join("build"))
            .args(["-A", "x64", "-DCMAKE_POLICY_VERSION_MINIMUM=3.5"])
            .arg(format!("-DFETCHCONTENT_BASE_DIR={}", slash(&h.join("deps")))),
    )?;
    ctx.progress(0.0, "Building NWiiRecomp");
    ctx.run(
        Command::new(&cm)
            .arg("--build")
            .arg(h.join("build"))
            .args(["--config", "Release", "--target", "nwiirecomp", "--", "-m"]),
    )?;
    let exe = recompiler(root).ok_or("the build finished but nwiirecomp.exe wasn't found")?;
    ctx.log(CREDIT);
    Ok(format!("NWiiRecomp ready: {}", exe.display()))
}

/// symbols.txt (decomp-toolkit) -> NWiiRecomp's CSV (header, then
/// Name,Location,Size). Functions only. Every name becomes an identifier with
/// its address appended (memset -> memset_80003400), NWiiRecomp's own
/// convention for signature names: the game's own C library functions then
/// don't clash with the C runtime's, names stay unique, and NWiiRecomp strips
/// the suffix again when it matches HLE hooks by name.
pub fn symbols_csv(dtk: &str) -> (String, usize) {
    let mut out = String::from("Name,Location,Size\n");
    let mut n = 0;
    for line in dtk.lines() {
        let (head, comment) = line.split_once("//").unwrap_or((line, ""));
        if !comment.contains("type:function") {
            continue;
        }
        let Some((name, rest)) = head.split_once('=') else { continue };
        let name = name.trim();
        let loc = rest.trim().trim_end_matches(';').trim();
        let loc = loc.rsplit(':').next().unwrap_or(loc);
        let Ok(addr) = u32::from_str_radix(loc.trim_start_matches("0x"), 16) else { continue };
        let size = comment
            .split_whitespace()
            .find_map(|w| w.strip_prefix("size:"))
            .and_then(|s| u32::from_str_radix(s.trim_start_matches("0x"), 16).ok())
            .unwrap_or(0);
        let clean: String = name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' })
            .collect();
        if clean.is_empty() {
            continue;
        }
        out.push_str(&format!("{clean}_{addr:08X},0x{addr:08X},0x{size:X}\n"));
        n += 1;
    }
    (out, n)
}

/// A TOML basic string (paths with forward slashes).
fn toml_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "/").replace('"', "\\\""))
}

/// CMake target / executable name for a game ID.
pub fn project_name(id: &str) -> String {
    let mut s: String = id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    if s.is_empty() || s.starts_with(|c: char| c.is_ascii_digit()) {
        s.insert_str(0, "game_");
    }
    s
}

pub struct ConfigPaths<'a> {
    pub game: &'a Path,
    pub runtime: &'a Path,
    pub symbols: Option<&'a Path>,
    pub sigdb: Option<&'a Path>,
}

/// Games whose vsync thread loops on VIWaitForRetrace (Sonic Adventure 2:
/// Battle, every region: CRI's ADX server threads). NWiiRecomp's built-in
/// VIWaitForRetrace returns at once, so that thread spins, floods VI interrupts
/// and nothing else runs; these games get the game's own VIWaitForRetrace (it
/// sleeps the thread until the retrace) and the OS's reschedule after each
/// interrupt (NWII_RESCHED), so threads it wakes - the ADX server - run.
fn vsync_thread_game(id: &str) -> bool {
    id.starts_with("GSN")
}

/// `__OSReschedule`'s address out of NWiiRecomp's sdk_symbols.csv
/// (`"__OSReschedule",800EBF68,48`).
fn os_reschedule(sdk_csv: &str) -> Option<u32> {
    sdk_csv.lines().find_map(|l| {
        let mut f = l.split(',');
        (f.next()?.trim_matches('"') == "__OSReschedule")
            .then(|| u32::from_str_radix(f.next()?.trim(), 16).ok())
            .flatten()
    })
}

/// run.bat: starts the game exe with the game folder and config.toml.
fn run_bat(exe_name: &str, game: &Path, resched: Option<u32>) -> String {
    let env = resched.map(|a| format!("set NWII_RESCHED={a:08X}\r\n")).unwrap_or_default();
    format!(
        "@echo off\r\nrem {CREDIT}\r\ncd /d \"%~dp0\"\r\n{env}\"build\\Release\\{exe_name}.exe\" \"{}\" \"%~dp0config.toml\"\r\n",
        game.display()
    )
}

/// config.toml: the recompiler's keys (top level) and the runtime's tables.
pub fn config_toml(input: &Input, p: &ConfigPaths) -> String {
    let opt = |o: Option<&Path>| toml_str(&o.map(|p| p.display().to_string()).unwrap_or_default());
    format!(
        "# Written by GCRecomp Studio for {id} - {title}.\n\
         # {credit}\n\
         project_name = {name}\n\
         input_game_dir = {game}\n\
         output_dir = \"export\"\n\
         runtime_source_dir = {runtime}\n\
         symbols_csv = {symbols}\n\
         sdk_sigdb = {sigdb}\n\
         split_output = true\n\
         instructions_per_file = 20000\n\
         {skip}\
         \n\
         [system]\n\
         platform = \"GameCube\"\n\
         \n\
         [game]\n\
         id = {gid}\n\
         \n\
         [graphics]\n\
         backend = \"OpenGL\"\n\
         vsync = true\n\
         window_width = 1280\n\
         window_height = 960\n",
        id = input.id,
        title = input.title.replace('\n', " "),
        credit = CREDIT,
        name = toml_str(&project_name(&input.id)),
        game = toml_str(&p.game.display().to_string()),
        runtime = toml_str(&p.runtime.display().to_string()),
        symbols = opt(p.symbols),
        sigdb = opt(p.sigdb),
        gid = toml_str(&input.id),
        skip = if vsync_thread_game(&input.id) { "hle_skip = [\"VIWaitForRetrace\"]\n" } else { "" },
    )
}

pub fn out_dir(out: &Path, id: &str) -> PathBuf {
    out.join(format!("{id}-nwiirecomp"))
}

/// Recompile with NWiiRecomp and, if `build`, build the exported project.
pub fn recompile(
    ctx: &Ctx,
    root: &Path,
    input: &Input,
    out: &Path,
    symbols: Option<&Path>,
    build: bool,
) -> Result<String, String> {
    ctx.log(CREDIT);
    let exe = recompiler(root).ok_or_else(|| {
        format!(
            "NWiiRecomp is not set up. Press \"Set up NWiiRecomp\" on the Recompile page \
             (it downloads ~200 MB into {}).",
            home(root).display()
        )
    })?;
    let dir = out_dir(out, &input.id);
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    // The game folder (sys\main.dol + files\) for library games, else the DOL.
    let game = match &input.game {
        Some(g) => g.dir.clone(),
        None => input.dol.clone(),
    };
    let mut csv_text = String::new();
    match symbols {
        Some(s) => {
            let text = fs::read_to_string(s).map_err(|e| format!("{}: {e}", s.display()))?;
            let (csv, n) = symbols_csv(&text);
            ctx.log(format!("Symbols: {n} functions from {}", s.display()));
            csv_text = csv;
        }
        None => {
            ctx.log("No symbols: NWiiRecomp finds functions itself (names come from the Dolphin SDK signature database).");
        }
    }
    // REL modules: recompiled ahead of time at the addresses earlier runs of
    // this build saw the game link them (rels-seen.txt, see nwiirel.rs).
    let rels = input.game.as_ref().map(|g| nwiirel::scan(&g.dir)).unwrap_or_default();
    let seen_file = dir.join("rels-seen.txt");
    let (aot, notes) = nwiirel::choose(&rels, &nwiirel::parse_seen(&fs::read_to_string(&seen_file).unwrap_or_default()));
    if !rels.is_empty() {
        ctx.log(format!(
            "REL modules: {} on the disc, {} recompiled ahead of time{}",
            rels.len(),
            aot.len(),
            if aot.is_empty() { "" } else { ":" }
        ));
        for a in &aot {
            ctx.log(format!(
                "  {} at 0x{:08X} (bss 0x{:08X}, {} entry points)",
                a.file.name,
                a.base,
                a.bss,
                a.file.roots.len()
            ));
        }
        for n in &notes {
            ctx.log(format!("  {n}"));
        }
        ctx.log(format!(
            "  The others run in NWiiRecomp's interpreter. Each run of this build saves the modules the game \
             links to {}; recompile again afterwards to include them.",
            seen_file.display()
        ));
        let (rows, n) = nwiirel::roots_csv(&aot);
        if n > 0 {
            if csv_text.is_empty() {
                csv_text.push_str("Name,Location,Size\n");
            }
            csv_text.push_str(&rows);
        }
    }
    let csv = if csv_text.is_empty() {
        None
    } else {
        let p = dir.join("symbols.csv");
        fs::write(&p, &csv_text).map_err(|e| e.to_string())?;
        Some(p)
    };
    let sig = Some(sigdb(root)).filter(|p| p.is_file());
    let cfg = dir.join("config.toml");
    let mut text = config_toml(
        input,
        &ConfigPaths {
            game: &game,
            runtime: &runtime_src(root),
            symbols: csv.as_deref(),
            sigdb: sig.as_deref(),
        },
    );
    text.push_str(&nwiirel::toml(&aot));
    fs::write(&cfg, text).map_err(|e| e.to_string())?;
    ctx.log(format!("Config: {}", cfg.display()));
    // NWiiRecomp asks for a clean export folder. The old one is kept aside so
    // files that come out the same keep their time and aren't compiled again.
    let export = dir.join("export");
    let old = dir.join("export.old");
    if old.exists() {
        fs::remove_dir_all(&old).map_err(|e| format!("{}: {e}", old.display()))?;
    }
    if export.exists() {
        fs::rename(&export, &old).map_err(|e| format!("{}: {e}", export.display()))?;
    }
    ctx.progress(0.0, "Recompiling PowerPC -> C++ (NWiiRecomp)");
    let ran = ctx.run(Command::new(&exe).arg("config.toml").current_dir(&dir));
    ran?;
    // It exits 0 even when exporting failed.
    if !export.join("CMakeLists.txt").is_file() {
        return Err(format!("NWiiRecomp didn't export a project into {}", export.display()));
    }
    let cpp = fs::read_dir(&export)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "cpp"))
                .count()
        })
        .unwrap_or(0);
    ctx.log(format!("C++ project: {} ({cpp} .cpp files)", export.display()));
    if !rels.is_empty() {
        let main = export.join("main_output.cpp");
        let dol = fs::read(&input.dol).map_err(|e| format!("{}: {e}", input.dol.display()))?;
        let end = nwiirel::dol_end(&dol).ok_or("main.dol: bad header")?;
        let src = fs::read_to_string(&main).map_err(|e| format!("{}: {e}", main.display()))?;
        match nwiirel::patch_dispatcher(&src, &nwiirel::guard_cpp(end, &aot)) {
            Some(p) => {
                fs::write(&main, p).map_err(|e| e.to_string())?;
                ctx.log("Added the REL module capture and guard to main_output.cpp");
            }
            None => ctx.log(
                "Warning: main_output.cpp doesn't look as expected; REL modules won't be captured or guarded",
            ),
        }
    }
    let kept = keep_times(&old, &export, &export);
    if kept > 0 {
        ctx.log(format!("{kept} files are unchanged since the last recompile and won't be rebuilt"));
    }
    let _ = fs::remove_dir_all(&old);
    let name = project_name(&input.id);
    let game_exe = dir.join("build/Release").join(format!("{name}.exe"));
    if vsync_thread_game(&input.id)
        && !fs::read_to_string(home(root).join("src/nWiiRecomp/src/main.cpp")).is_ok_and(|t| t.contains("hle_skip"))
    {
        ctx.log("Warning: this NWiiRecomp doesn't know hle_skip; press \"Set up NWiiRecomp\" again to update it");
    }
    let resched = if vsync_thread_game(&input.id) {
        let a = os_reschedule(&fs::read_to_string(export.join("sdk_symbols.csv")).unwrap_or_default());
        match a {
            Some(a) => ctx.log(format!(
                "Vsync-thread game: its own VIWaitForRetrace, and the OS reschedules after interrupts (__OSReschedule 0x{a:08X})"
            )),
            None => ctx.log("Warning: vsync-thread game, but __OSReschedule wasn't found; it may hang at the first loading screen"),
        }
        a
    } else {
        None
    };
    fs::write(dir.join("run.bat"), run_bat(&name, &game, resched)).map_err(|e| e.to_string())?;
    if !build {
        return Ok(format!("{} recompiled with NWiiRecomp to {}", input.id, export.display()));
    }
    let miss = missing(root);
    if !miss.is_empty() {
        return Err(format!(
            "Recompiled to {}, but it can't be built: missing {}",
            export.display(),
            miss.join("; ")
        ));
    }
    build_export(ctx, root, &dir, &name)?;
    if !game_exe.is_file() {
        return Err(format!("the build finished but {} wasn't found", game_exe.display()));
    }
    Ok(format!(
        "{} built with NWiiRecomp: {} (start it with {})",
        input.id,
        game_exe.display(),
        dir.join("run.bat").display()
    ))
}

/// Give every file under `new` that is byte-identical to its counterpart
/// under `old` the old file's modification time. Returns how many.
fn keep_times(old: &Path, new: &Path, dir: &Path) -> usize {
    let Ok(rd) = fs::read_dir(dir) else { return 0 };
    let mut n = 0;
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            n += keep_times(old, new, &p);
            continue;
        }
        let Ok(rel) = p.strip_prefix(new) else { continue };
        let o = old.join(rel);
        let Ok(t) = fs::metadata(&o).and_then(|m| m.modified()) else { continue };
        let same = match (fs::metadata(&p), fs::metadata(&o)) {
            (Ok(a), Ok(b)) if a.len() == b.len() => fs::read(&p).ok() == fs::read(&o).ok(),
            _ => false,
        };
        if same && fs::File::options().write(true).open(&p).and_then(|f| f.set_modified(t)).is_ok() {
            n += 1;
        }
    }
    n
}

/// Generated .cpp files (names) in `export` that use GCC builtins.
fn builtin_users(export: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(export)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "cpp"))
                .filter(|e| fs::read(e.path()).is_ok_and(|b| b.windows(10).any(|w| w == b"__builtin_")))
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// The CMake file included after `project()`: the runtime keeps its own
/// main() (SDL_MAIN_HANDLED), and with MSVC the files that use GCC builtins
/// get `compat` forced in (only those, so the others aren't rebuilt).
fn windows_cmake(builtin_files: &[String], compat: &str) -> String {
    let mut t = String::from(
        "# Written by GCRecomp Studio: keep the runtime's own main() on Windows.\n\
         set_source_files_properties(\"${CMAKE_SOURCE_DIR}/nWiiRuntime/src/core/main.cpp\"\n\
         \x20   PROPERTIES COMPILE_DEFINITIONS SDL_MAIN_HANDLED)\n",
    );
    if !builtin_files.is_empty() {
        t += "# GCC builtins (__builtin_bswap32...) in the generated code, for MSVC.\nif(MSVC)\n";
        for f in builtin_files {
            t += &format!("    set_source_files_properties(\"${{CMAKE_SOURCE_DIR}}/{f}\" PROPERTIES COMPILE_OPTIONS \"/FI{compat}\")\n");
        }
        t += "endif()\n";
    }
    t
}

/// cmake configure + build of export\ into build\, with the dependencies
/// NWiiRecomp's own build already fetched (no new downloads).
fn build_export(ctx: &Ctx, root: &Path, dir: &Path, name: &str) -> Result<(), String> {
    let cm = cmake(root).ok_or("CMake not found")?;
    let deps = home(root).join("deps");
    // SDL.h renames main() to SDL_main on Windows, and the export doesn't link
    // SDL2main: the runtime's main.cpp gets SDL_MAIN_HANDLED instead (only that
    // file, so the generated code isn't rebuilt for it).
    // The generated code uses GCC/Clang byte-swap builtins (lwbrx/stwbrx...),
    // which MSVC doesn't have: a header forced into every file maps them to
    // MSVC's _byteswap_* functions.
    let compat = dir.join("studio-msvc-compat.h");
    fs::write(
        &compat,
        "/* Written by GCRecomp Studio: GCC byte-swap builtins for MSVC. */\n\
         #pragma once\n\
         #if defined(_MSC_VER) && !defined(__clang__)\n\
         #include <stdlib.h>\n\
         #define __builtin_bswap16 _byteswap_ushort\n\
         #define __builtin_bswap32 _byteswap_ulong\n\
         #define __builtin_bswap64 _byteswap_uint64\n\
         #endif\n",
    )
    .map_err(|e| e.to_string())?;
    let fix = dir.join("studio-windows.cmake");
    fs::write(&fix, windows_cmake(&builtin_users(&dir.join("export")), &slash(&compat))).map_err(|e| e.to_string())?;
    let mut c = Command::new(&cm);
    c.args(["-S", "export", "-B", "build", "-A", "x64", "-DCMAKE_POLICY_VERSION_MINIMUM=3.5"])
        .arg(format!("-DCMAKE_PROJECT_{name}_INCLUDE={}", slash(&fix)))
        .current_dir(dir);
    for (key, sub) in [("SDL2", "sdl2-src"), ("TOMLPLUSPLUS", "tomlplusplus-src"), ("GLAD", "glad-src")] {
        let p = deps.join(sub);
        if p.join("CMakeLists.txt").is_file() {
            c.arg(format!("-DFETCHCONTENT_SOURCE_DIR_{key}={}", slash(&p)));
        } else {
            ctx.log(format!("{key} not in {}: CMake will download it", deps.display()));
        }
    }
    ctx.progress(0.0, "Configuring the C++ project (CMake)");
    ctx.run(&mut c)?;
    ctx.progress(0.0, "Building the C++ project (MSVC) - large games take a while");
    ctx.run(
        Command::new(&cm)
            .args(["--build", "build", "--config", "Release", "--", "-m"])
            .current_dir(dir),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vsync_thread_games_get_their_own_retrace_wait() {
        assert!(vsync_thread_game("GSNE8P") && vsync_thread_game("GSNP8P") && !vsync_thread_game("GP7P01"));
        let csv = "Name,Location,Size\n\"OSResumeThread\",800E9850,648\n\"__OSReschedule\",800EBF68,48\n";
        assert_eq!(os_reschedule(csv), Some(0x800EBF68));
        assert_eq!(os_reschedule("Name,Location,Size\n"), None);
        let bat = run_bat("GSNE8P", Path::new(r"C:\lib\GSNE8P"), Some(0x800EBF68));
        assert!(bat.contains("set NWII_RESCHED=800EBF68\r\n\"build\\Release\\GSNE8P.exe\" \"C:\\lib\\GSNE8P\""));
        assert!(!run_bat("X", Path::new("g"), None).contains("NWII_RESCHED"));
    }

    #[test]
    fn msvc_gets_builtins_only_where_used() {
        let t = windows_cmake(&["output_20.cpp".into()], "C:/x/studio-msvc-compat.h");
        assert!(t.contains("SDL_MAIN_HANDLED"));
        assert!(t.contains("if(MSVC)"));
        assert!(t.contains("\"${CMAKE_SOURCE_DIR}/output_20.cpp\" PROPERTIES COMPILE_OPTIONS \"/FIC:/x/studio-msvc-compat.h\""));
        assert!(!windows_cmake(&[], "c.h").contains("MSVC"));
    }

    #[test]
    fn converts_dtk_symbols() {
        let dtk = "\
__start = .init:0x80003100; // type:function size:0x140 scope:global
lbl_80004000 = .data:0x80004000; // type:object size:0x10
main = .text:0x80005000; // type:function size:0x20 scope:global
fn@1 = .text:0x80005100; // type:function size:0x8 scope:local
fn_1 = .text:0x80005200; // type:function size:0x8 scope:local
";
        let (csv, n) = symbols_csv(dtk);
        assert_eq!(n, 4);
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines[0], "Name,Location,Size");
        assert_eq!(lines[1], "__start_80003100,0x80003100,0x140");
        assert_eq!(lines[2], "main_80005000,0x80005000,0x20");
        // fn@1 and fn_1 are the same name once sanitized; the address keeps them apart.
        assert_eq!(lines[3], "fn_1_80005100,0x80005100,0x8");
        assert_eq!(lines[4], "fn_1_80005200,0x80005200,0x8");
    }

    #[test]
    fn writes_config() {
        let input = Input {
            id: "GP7P01".into(),
            title: "Mario Party 7".into(),
            dol: PathBuf::from(r"C:\lib\GP7P01\sys\main.dol"),
            symbols: None,
            game: None,
        };
        let t = config_toml(
            &input,
            &ConfigPaths {
                game: Path::new(r"C:\lib\GP7P01"),
                runtime: Path::new(r"C:\tools\nwiirecomp\src\nWiiRuntime"),
                symbols: Some(Path::new(r"C:\out\symbols.csv")),
                sigdb: None,
            },
        );
        assert!(t.contains("project_name = \"GP7P01\"\n"));
        assert!(t.contains("input_game_dir = \"C:/lib/GP7P01\"\n"));
        assert!(t.contains("runtime_source_dir = \"C:/tools/nwiirecomp/src/nWiiRuntime\"\n"));
        assert!(t.contains("symbols_csv = \"C:/out/symbols.csv\"\n"));
        assert!(t.contains("sdk_sigdb = \"\"\n"));
        assert!(t.contains("[system]\nplatform = \"GameCube\""));
        assert_eq!(project_name("01AB"), "game_01AB");
    }
}
