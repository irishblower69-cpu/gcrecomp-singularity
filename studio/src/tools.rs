//! External dependencies: where they are, how to get them, and DEPENDENCIES.txt.
//!
//! Everything downloadable goes into <studio>/tools/<key>/ so the studio stays
//! portable and never needs administrator rights. Tools already installed on the
//! PC (in PATH or the usual places) are used as they are.

use crate::jobs::{no_window, Ctx};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const UA: &str = "GCRecompStudio/0.1";

#[derive(Clone, Copy, PartialEq)]
pub enum Need {
    Decompile,
    Recompile,
    Optional,
}

impl Need {
    pub fn label(self) -> &'static str {
        match self {
            Need::Decompile => "Decompile",
            Need::Recompile => "Recompile -> .exe",
            Need::Optional => "Optional",
        }
    }
}

pub enum Get {
    /// A single .exe saved as tools/<key>/<name>.
    Exe {
        url: &'static str,
        name: &'static str,
    },
    /// A zip extracted into tools/<key>/.
    Zip { url: &'static str },
    /// Newest GitHub release asset whose name contains all of `has` and none of `not`.
    GithubZip {
        repo: &'static str,
        has: &'static [&'static str],
        not: &'static [&'static str],
    },
    /// rustup-init into tools/rust (portable CARGO_HOME / RUSTUP_HOME).
    Rustup,
    /// Downloads and opens an installer the user has to finish (admin rights).
    Installer {
        url: &'static str,
        name: &'static str,
        args: &'static [&'static str],
    },
}

pub struct Dep {
    pub key: &'static str,
    pub name: &'static str,
    pub version: &'static str,
    pub purpose: &'static str,
    pub need: Need,
    pub size: &'static str,
    pub sites: &'static [&'static str],
    pub get: Get,
}

pub const DEPS: &[Dep] = &[
    Dep {
        key: "dtk",
        name: "decomp-toolkit (dtk)",
        version: "1.8.3",
        purpose: "Splits a DOL into assembly + symbols.txt (Decompile); reads RVZ/WIA/GCZ/CISO discs",
        need: Need::Decompile,
        size: "8 MB",
        sites: &["https://github.com/encounter/decomp-toolkit/releases/tag/v1.8.3"],
        get: Get::Exe {
            url: "https://github.com/encounter/decomp-toolkit/releases/download/v1.8.3/dtk-windows-x86_64.exe",
            name: "dtk.exe",
        },
    },
    Dep {
        key: "7zip",
        name: "7-Zip (7zr)",
        version: "26.x (any)",
        purpose: "Unpacks disc images that come in .7z archives",
        need: Need::Optional,
        size: "0.6 MB",
        sites: &["https://www.7-zip.org/download.html"],
        get: Get::Exe { url: "https://www.7-zip.org/a/7zr.exe", name: "7zr.exe" },
    },
    Dep {
        key: "rust",
        name: "Rust toolchain",
        version: "stable 1.85+",
        purpose: "Compiles the recompiled Rust code into a native .exe",
        need: Need::Recompile,
        size: "13 MB download, ~600 MB installed",
        sites: &["https://rustup.rs", "https://www.rust-lang.org/tools/install"],
        get: Get::Rustup,
    },
    Dep {
        key: "msvc",
        name: "Visual Studio Build Tools (C++)",
        version: "2022 (17.x) or newer",
        purpose: "Linker and Windows libraries Rust needs to build .exe files",
        need: Need::Recompile,
        size: "4 MB installer, ~3-6 GB installed",
        sites: &[
            "https://visualstudio.microsoft.com/visual-cpp-build-tools/",
            "https://aka.ms/vs/17/release/vs_BuildTools.exe",
        ],
        get: Get::Installer {
            url: "https://aka.ms/vs/17/release/vs_BuildTools.exe",
            name: "vs_BuildTools.exe",
            args: &[
                "--passive",
                "--wait",
                "--add",
                "Microsoft.VisualStudio.Workload.VCTools",
                "--includeRecommended",
            ],
        },
    },
    Dep {
        key: "jdk",
        name: "Java JDK 25 (Temurin)",
        version: "25 LTS",
        purpose: "Runs Ghidra (C decompilation). Ghidra 12 needs Java 25; Ghidra 11 needs 21",
        need: Need::Decompile,
        size: "140 MB",
        sites: &["https://adoptium.net/temurin/releases/?version=25"],
        get: Get::Zip {
            url: "https://api.adoptium.net/v3/binary/latest/25/ga/windows/x64/jdk/hotspot/normal/eclipse",
        },
    },
    Dep {
        key: "ghidra",
        name: "Ghidra",
        version: "12.2 (11.x+ works)",
        purpose: "Decompiles every function to C pseudocode (Decompile -> C code)",
        need: Need::Decompile,
        size: "570 MB",
        sites: &["https://github.com/NationalSecurityAgency/ghidra/releases", "https://ghidra-sre.org"],
        get: Get::GithubZip { repo: "NationalSecurityAgency/ghidra", has: &["_PUBLIC_", ".zip"], not: &[] },
    },
    Dep {
        key: "gcloader",
        name: "Ghidra GameCube Loader",
        version: "master (built against your Ghidra)",
        purpose: "Gekko/Broadway CPU and DOL loader for Ghidra, so paired-single code decompiles cleanly",
        need: Need::Decompile,
        size: "0.2 MB (Gradle, 140 MB, is fetched once when it is built)",
        sites: &["https://github.com/Cuyler36/Ghidra-GameCube-Loader"],
        get: Get::Zip {
            url: "https://github.com/Cuyler36/Ghidra-GameCube-Loader/archive/refs/heads/master.zip",
        },
    },
    Dep {
        key: "python",
        name: "Python",
        version: "3.12.10 (3.9+)",
        purpose: "Runs decomp projects' configure.py (dtk-template projects)",
        need: Need::Optional,
        size: "11 MB",
        sites: &["https://www.python.org/downloads/windows/"],
        get: Get::Zip { url: "https://www.python.org/ftp/python/3.12.10/python-3.12.10-embed-amd64.zip" },
    },
    Dep {
        key: "ninja",
        name: "Ninja build system",
        version: "1.13.1",
        purpose: "Builds decomp projects (python configure.py && ninja)",
        need: Need::Optional,
        size: "0.3 MB",
        sites: &["https://github.com/ninja-build/ninja/releases/tag/v1.13.1"],
        get: Get::Zip { url: "https://github.com/ninja-build/ninja/releases/download/v1.13.1/ninja-win.zip" },
    },
    Dep {
        key: "objdiff",
        name: "objdiff",
        version: "3.6.1",
        purpose: "Compares your decompiled C against the original assembly",
        need: Need::Optional,
        size: "23 MB",
        sites: &["https://github.com/encounter/objdiff/releases/tag/v3.6.1"],
        get: Get::Exe {
            url: "https://github.com/encounter/objdiff/releases/download/v3.6.1/objdiff-windows-x86_64.exe",
            name: "objdiff.exe",
        },
    },
    Dep {
        key: "git",
        name: "Git (MinGit)",
        version: "2.56+",
        purpose: "Clones decomp projects (for example from decomp.dev)",
        need: Need::Optional,
        size: "40 MB",
        sites: &["https://git-scm.com/download/win", "https://github.com/git-for-windows/git/releases"],
        get: Get::GithubZip { repo: "git-for-windows/git", has: &["MinGit-", "-64-bit.zip"], not: &["busybox"] },
    },
];

/// Things the studio cannot download (listed in DEPENDENCIES.txt).
const MANUAL: &[(&str, &str, &str, &[&str])] = &[
    (
        "Your GameCube disc image",
        "ISO/GCM, RVZ, WIA, GCZ, CISO or WBFS",
        "The game itself. It must be dumped from a disc you own; nobody may share it with \
         you. Dump it on a Wii with CleanRip, or copy your existing Dolphin dump.",
        &[
            "https://wiibrew.org/wiki/CleanRip",
            "https://dolphin-emu.org/docs/guides/ripping-games/",
        ],
    ),
    (
        "Visual Studio 2022 Build Tools",
        "17.x with \"Desktop development with C++\" (MSVC v143 x64 + Windows 10/11 SDK)",
        "Needs administrator rights, so the studio only downloads and opens the official \
         installer; click Yes/Install there. Without it, Rust cannot link .exe files.",
        &["https://visualstudio.microsoft.com/visual-cpp-build-tools/"],
    ),
    (
        "devkitPro / devkitPPC (optional)",
        "devkitPPC r46 or newer",
        "Only for hand-checking machine code (powerpc-eabi-objdump) or building GameCube \
         homebrew. Uses its own graphical installer.",
        &[
            "https://devkitpro.org/wiki/Getting_Started",
            "https://github.com/devkitPro/installer/releases",
        ],
    ),
    (
        "Dolphin emulator (optional)",
        "2503 or newer",
        "Reference for checking that a recompiled game behaves like the original, and the \
         source of per-game patches (Sys/GameSettings). The studio picks those patches up \
         automatically if Dolphin is in one of the search folders.",
        &["https://dolphin-emu.org/download/"],
    ),
    (
        "CodeWarrior (MWCC) compilers for matching decomp (optional)",
        "GC/1.x-3.x as the project's configure.py lists",
        "Decomp projects download them automatically from files.decomp.dev during \
         \"python configure.py && ninja\". Nothing to do unless that download is blocked.",
        &["https://files.decomp.dev", "https://decomp.dev"],
    ),
];

pub fn tools_dir(root: &Path) -> PathBuf {
    root.join("tools")
}

/// First file named `name` under `dir` (a few levels deep).
pub(crate) fn find_file(dir: &Path, name: &str, depth: u32) -> Option<PathBuf> {
    let rd = fs::read_dir(dir).ok()?;
    let mut dirs = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            dirs.push(p);
        } else if e.file_name().to_string_lossy().eq_ignore_ascii_case(name) {
            return Some(p);
        }
    }
    if depth == 0 {
        return None;
    }
    dirs.sort();
    dirs.iter().find_map(|d| find_file(d, name, depth - 1))
}

/// A program on PATH.
pub fn which(exe: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(exe)).find(|p| {
        p.is_file() && !p.to_string_lossy().contains("WindowsApps") // store stubs
    })
}

/// A Program Files folder from its environment variable (Windows may not be on C:).
fn program_files(var: &str) -> PathBuf {
    let fallback = if var.contains("x86") { r"C:\Program Files (x86)" } else { r"C:\Program Files" };
    PathBuf::from(std::env::var(var).unwrap_or_else(|_| fallback.into()))
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default())
}

/// Path of a dependency's main program, if available on this PC.
pub fn find(root: &Path, key: &str) -> Option<PathBuf> {
    let t = tools_dir(root).join(key);
    match key {
        "dtk" => find_file(&t, "dtk.exe", 0)
            .or_else(|| crate::gcdata::tool(root, "dtk.exe"))
            .or_else(|| which("dtk.exe")),
        "7zip" => find_file(&t, "7zr.exe", 0)
            .or_else(|| {
                Some(program_files("ProgramFiles").join(r"7-Zip\7z.exe")).filter(|p| p.is_file())
            })
            .or_else(|| which("7z.exe")),
        "objdiff" => find_file(&t, "objdiff.exe", 0)
            .or_else(|| crate::gcdata::tool(root, "objdiff.exe"))
            .or_else(|| which("objdiff.exe")),
        "ninja" => find_file(&t, "ninja.exe", 1).or_else(|| which("ninja.exe")),
        "python" => find_file(&t, "python.exe", 1)
            .or_else(|| which("python.exe"))
            .or_else(|| which("py.exe")),
        "git" => find_file(&t.join("cmd"), "git.exe", 0).or_else(|| which("git.exe")),
        "jdk" => find_file(&t, "java.exe", 3)
            .or_else(|| {
                std::env::var("JAVA_HOME")
                    .ok()
                    .map(|j| Path::new(&j).join("bin/java.exe"))
            })
            .filter(|p| p.is_file())
            .or_else(|| which("java.exe")),
        "ghidra" => find_file(&t, "analyzeHeadless.bat", 3).or_else(|| {
            let d = std::env::var("GHIDRA_INSTALL_DIR").ok()?;
            Some(Path::new(&d).join("support/analyzeHeadless.bat")).filter(|p| p.is_file())
        }),
        "gcloader" => gc_loader_src(root),
        "rust" => find_file(&t.join("cargo/bin"), "cargo.exe", 0)
            .or_else(|| Some(home().join(".cargo/bin/cargo.exe")).filter(|p| p.is_file()))
            .or_else(|| which("cargo.exe")),
        "msvc" => {
            let vswhere = program_files("ProgramFiles(x86)")
                .join(r"Microsoft Visual Studio\Installer\vswhere.exe");
            let mut c = Command::new(vswhere);
            c.args([
                "-latest",
                "-products",
                "*",
                "-requires",
                "Microsoft.VisualStudio.Component.VC.Tools.x86.x64",
                "-property",
                "installationPath",
            ]);
            no_window(&mut c);
            let out = c.output().ok()?;
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            Some(PathBuf::from(s)).filter(|p| !p.as_os_str().is_empty() && p.is_dir())
        }
        _ => None,
    }
}

/// Source folder of the Ghidra GameCube Loader (downloaded into tools/gcloader,
/// placed beside the studio, or in the gcdata copy).
pub fn gc_loader_src(root: &Path) -> Option<PathBuf> {
    [
        tools_dir(root).join("gcloader/Ghidra-GameCube-Loader-master"),
        root.join("Ghidra-GameCube-Loader-master"),
        crate::gcdata::dir(root).join("tools/src/Ghidra-GameCube-Loader"),
    ]
    .into_iter()
    .find(|p| p.join("build.gradle").is_file() && p.join("src/main/java/gamecubeloader").is_dir())
}

/// Environment for running cargo from a portable (tools/rust) install.
pub fn cargo_env(root: &Path, cmd: &mut Command) {
    let t = tools_dir(root).join("rust");
    if t.join("cargo/bin/cargo.exe").is_file() {
        cmd.env("CARGO_HOME", t.join("cargo"))
            .env("RUSTUP_HOME", t.join("rustup"));
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut dirs = vec![t.join("cargo/bin")];
        dirs.extend(std::env::split_paths(&path));
        if let Ok(p) = std::env::join_paths(dirs) {
            cmd.env("PATH", p);
        }
    }
}

/// Major version of a java.exe ("openjdk version \"25.0.1\"" -> 25).
pub fn java_major(java: &Path) -> Option<u32> {
    let mut c = Command::new(java);
    c.arg("-version");
    no_window(&mut c);
    let out = c.output().ok()?;
    let text =
        String::from_utf8_lossy(&out.stderr).to_string() + &String::from_utf8_lossy(&out.stdout);
    let v = text.split('"').nth(1)?;
    let mut parts = v.split('.');
    let first: u32 = parts.next()?.parse().ok()?;
    // Old style "1.8.0" means Java 8.
    if first == 1 {
        parts.next()?.parse().ok()
    } else {
        Some(first)
    }
}

/// Lowest Java version a Ghidra install accepts (Ghidra/application.properties).
pub fn ghidra_java_min(analyze_headless: &Path) -> Option<u32> {
    let props = analyze_headless
        .parent()?
        .parent()?
        .join("Ghidra/application.properties");
    fs::read_to_string(props)
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("application.java.min="))
        .and_then(|v| v.trim().parse().ok())
}

/// HTTP GET with progress, saved to `dst` (via a .part file).
pub fn download(ctx: &Ctx, url: &str, dst: &Path) -> Result<(), String> {
    ctx.log(format!("Downloading {url}"));
    let resp = ureq::get(url)
        .set("User-Agent", UA)
        .call()
        .map_err(|e| format!("{url}: {e}"))?;
    let total: u64 = resp
        .header("Content-Length")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if let Some(p) = dst.parent() {
        fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }
    let part = dst.with_extension("part");
    let mut out = File::create(&part).map_err(|e| e.to_string())?;
    let mut r = resp.into_reader();
    let mut buf = vec![0u8; 256 << 10];
    let mut done = 0u64;
    let name = crate::disc::file_name(dst);
    loop {
        ctx.check()?;
        let n = r.read(&mut buf).map_err(|e| format!("{url}: {e}"))?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        done += n as u64;
        let mb = done as f32 / 1048576.0;
        if total > 0 {
            ctx.progress(
                done as f32 / total as f32,
                format!("{name}  {mb:.1} / {:.1} MB", total as f32 / 1048576.0),
            );
        } else {
            ctx.progress(0.0, format!("{name}  {mb:.1} MB"));
        }
    }
    drop(out);
    if total > 0 && done != total {
        return Err(format!(
            "{url}: download incomplete ({done} of {total} bytes)"
        ));
    }
    let _ = fs::remove_file(dst);
    fs::rename(&part, dst).map_err(|e| e.to_string())
}

pub fn unzip(ctx: &Ctx, zip_path: &Path, dst: &Path) -> Result<(), String> {
    let f = File::open(zip_path).map_err(|e| e.to_string())?;
    let mut z = zip::ZipArchive::new(f).map_err(|e| format!("{}: {e}", zip_path.display()))?;
    let n = z.len();
    for i in 0..n {
        ctx.check()?;
        let mut e = z.by_index(i).map_err(|e| e.to_string())?;
        let Some(rel) = e.enclosed_name() else {
            continue;
        };
        let out = dst.join(rel);
        if e.is_dir() {
            fs::create_dir_all(&out).map_err(|e| e.to_string())?;
            continue;
        }
        if i % 64 == 0 {
            ctx.progress(
                i as f32 / n as f32,
                format!("Unpacking {}", crate::disc::file_name(zip_path)),
            );
        }
        if let Some(p) = out.parent() {
            fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        let mut o = File::create(&out).map_err(|e| format!("{}: {e}", out.display()))?;
        std::io::copy(&mut e, &mut o).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn github_asset(repo: &str, has: &[&str], not: &[&str]) -> Result<(String, String), String> {
    let api = format!("https://api.github.com/repos/{repo}/releases/latest");
    let body = ureq::get(&api)
        .set("User-Agent", UA)
        .call()
        .map_err(|e| format!("{api}: {e}"))?
        .into_string()
        .map_err(|e| e.to_string())?;
    let v: serde_json::Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    let assets = v["assets"].as_array().ok_or("no release assets")?;
    for a in assets {
        let name = a["name"].as_str().unwrap_or_default();
        if has.iter().all(|h| name.contains(h)) && !not.iter().any(|n| name.contains(n)) {
            let url = a["browser_download_url"].as_str().unwrap_or_default();
            return Ok((name.to_string(), url.to_string()));
        }
    }
    Err(format!("no matching download in {repo}'s latest release"))
}

/// Download and set up one dependency.
pub fn install(ctx: &Ctx, root: &Path, dep: &Dep) -> Result<String, String> {
    let t = tools_dir(root).join(dep.key);
    let dl = tools_dir(root).join("_downloads");
    match &dep.get {
        Get::Exe { url, name } => {
            download(ctx, url, &t.join(name))?;
        }
        Get::Zip { url } => {
            let z = dl.join(format!("{}.zip", dep.key));
            download(ctx, url, &z)?;
            let _ = fs::remove_dir_all(&t);
            unzip(ctx, &z, &t)?;
            let _ = fs::remove_file(&z);
            if dep.key == "python" {
                // The embeddable build ignores the script's folder while a ._pth
                // file exists; configure.py imports from its own folder.
                if let Ok(rd) = fs::read_dir(&t) {
                    for e in rd.flatten() {
                        if crate::disc::ext(&e.path()) == "_pth" {
                            let _ = fs::remove_file(e.path());
                        }
                    }
                }
            }
        }
        Get::GithubZip { repo, has, not } => {
            let (name, url) = github_asset(repo, has, not)?;
            ctx.log(format!("Latest: {name}"));
            let z = dl.join(&name);
            download(ctx, &url, &z)?;
            let _ = fs::remove_dir_all(&t);
            unzip(ctx, &z, &t)?;
            let _ = fs::remove_file(&z);
        }
        Get::Rustup => {
            let exe = dl.join("rustup-init.exe");
            download(
                ctx,
                "https://static.rust-lang.org/rustup/dist/x86_64-pc-windows-msvc/rustup-init.exe",
                &exe,
            )?;
            ctx.progress(0.0, "Installing Rust (a few minutes)");
            ctx.run(
                Command::new(&exe)
                    .args([
                        "-y",
                        "--no-modify-path",
                        "--profile",
                        "minimal",
                        "--default-toolchain",
                        "stable",
                    ])
                    .env("CARGO_HOME", t.join("cargo"))
                    .env("RUSTUP_HOME", t.join("rustup")),
            )?;
        }
        Get::Installer { url, name, args } => {
            let exe = dl.join(name);
            download(ctx, url, &exe)?;
            ctx.log(format!(
                "Opening {name}. Windows will ask for permission; then it installs by itself. \
                 Press Re-check when it has finished."
            ));
            // Not run through ctx.run: it needs elevation (UAC) and a window.
            Command::new(&exe)
                .args(*args)
                .spawn()
                .map_err(|e| format!("{name}: {e}"))?;
            return Ok(format!("{} installer opened", dep.name));
        }
    }
    match find(root, dep.key) {
        Some(p) => Ok(format!("{} ready: {}", dep.name, p.display())),
        None => Err(format!(
            "{} downloaded but its program wasn't found",
            dep.name
        )),
    }
}

/// Text of DEPENDENCIES.txt.
pub fn dependencies_txt() -> String {
    let mut s = String::from(
        "GCRecomp Studio - dependencies\r\n\
         ==============================\r\n\r\n\
         The Dependencies page of the studio downloads everything in part 1 into the\r\n\
         \"tools\" folder next to GCRecompStudio.exe (\"Download all missing\"). No\r\n\
         administrator rights are needed for those, and nothing is installed system-wide.\r\n\
         Tools you already have (on PATH or in their usual place) are used as they are.\r\n\
         Part 2 lists what has to be installed by hand, with the versions needed and where\r\n\
         to get it.\r\n\r\n\
         Built into GCRecompStudio.exe (nothing to install):\r\n\
         \x20 - GCRecomp recompiler (PowerPC DOL -> Rust), its game runtime source, and the\r\n\
         \x20   per-game switchable patches\r\n\
         \x20 - GameCube disc reader/extractor for ISO/GCM images\r\n\
         \x20 - SDL2 2.x import library + SDL2.dll (audio for built games)\r\n\
         \x20 - Ghidra scripts for C decompilation\r\n\r\n\
         PART 1 - downloaded by the studio\r\n\
         ---------------------------------\r\n",
    );
    for d in DEPS {
        if matches!(d.get, Get::Installer { .. }) {
            continue;
        }
        s += &format!(
            "\r\n{}\r\n  Version:    {}\r\n  Needed for: {}\r\n  What for:   {}\r\n  Download:   {}\r\n",
            d.name,
            d.version,
            d.need.label(),
            d.purpose,
            d.size
        );
        for site in d.sites {
            s += &format!("  Site:       {site}\r\n");
        }
    }
    s += "\r\nPART 2 - install by hand\r\n------------------------\r\n";
    for (name, version, why, sites) in MANUAL {
        s += &format!("\r\n{name}\r\n  Version:    {version}\r\n");
        let mut line = String::from("  Notes:      ");
        for w in why.split(' ') {
            if line.len() + w.len() > 78 {
                s += line.trim_end();
                s += "\r\n";
                line = String::from("              ");
            }
            line += w;
            line += " ";
        }
        s += line.trim_end();
        s += "\r\n";
        for site in *sites {
            s += &format!("  Site:       {site}\r\n");
        }
    }
    s += "\r\nWhat each task needs\r\n--------------------\r\n\
          \x20 Library (import a disc):   nothing for ISO/GCM; decomp-toolkit for RVZ/WIA/GCZ/CISO;\r\n\
          \x20                            7-Zip for .7z archives (.zip needs nothing)\r\n\
          \x20 Decompile -> assembly:     decomp-toolkit\r\n\
          \x20 Decompile -> C code:       Java JDK 25 + Ghidra\r\n\
          \x20 Recompile -> Rust code:    nothing\r\n\
          \x20 Recompile -> native .exe:  Rust + Visual Studio Build Tools (C++)\r\n";
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deps_txt_lists_everything_with_sites() {
        let t = dependencies_txt();
        for d in DEPS {
            assert!(
                d.sites.iter().all(|s| t.contains(s)) || matches!(d.get, Get::Installer { .. })
            );
        }
        assert!(t.contains("Visual Studio 2022 Build Tools"));
        assert!(t.contains("CleanRip"));
        assert!(
            t.lines().all(|l| l.len() <= 100),
            "lines stay readable in Notepad"
        );
    }
}
