//! Packs the GCRecomp source tree (the recompiler + the native game runtime) into
//! a zip that is embedded in the studio executable, so the studio can build native
//! games on a PC that only has the one .exe.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use zip::write::SimpleFileOptions;

/// Workspace-relative paths that make up a buildable source tree.
const ITEMS: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    ".cargo/config.toml",
    "gcrecomp-core",
    "gcrecomp-gx",
    "gcrecomp-ax",
    "gcrecomp-cli",
    "gcrecomp-ui",
    "gcrecomp-runtime",
    "gcrecomp-lua",
    "gcrecomp-web",
    "game",
    "lua",
    "launcher/Cargo.toml",
    "launcher/src",
    "recompiled/Cargo.toml",
    "recompiled/rels",
    "GameCubeRecompiled/SDL2.lib",
    "GameCubeRecompiled/SDL2.dll",
    "scripts/ghidra_export.py",
];

fn skip(name: &str) -> bool {
    name.starts_with("target") || name == ".git" || name == ".vs" || name == "node_modules"
}

fn add(zip: &mut zip::ZipWriter<File>, root: &Path, rel: &Path) {
    let path = root.join(rel);
    if path.is_dir() {
        let mut entries: Vec<_> = std::fs::read_dir(&path).unwrap().flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let name = e.file_name().to_string_lossy().to_string();
            if !skip(&name) {
                add(zip, root, &rel.join(name));
            }
        }
    } else if path.is_file() {
        let mut data = Vec::new();
        File::open(&path).unwrap().read_to_end(&mut data).unwrap();
        let name = rel.to_string_lossy().replace('\\', "/");
        zip.start_file(name, SimpleFileOptions::default()).unwrap();
        zip.write_all(&data).unwrap();
    }
}

/// Add `base/rel` (file or folder) to the zip under `prefix/rel`.
fn add_as(zip: &mut zip::ZipWriter<File>, base: &Path, rel: &Path, prefix: &str) {
    let path = base.join(rel);
    if path.is_dir() {
        let mut entries: Vec<_> = std::fs::read_dir(&path).unwrap().flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let name = e.file_name().to_string_lossy().to_string();
            if !skip(&name) {
                add_as(zip, base, &rel.join(name), prefix);
            }
        }
    } else if path.is_file() {
        let mut data = Vec::new();
        File::open(&path).unwrap().read_to_end(&mut data).unwrap();
        let name = format!("{prefix}/{}", rel.to_string_lossy().replace('\\', "/"));
        zip.start_file(name, SimpleFileOptions::default()).unwrap();
        zip.write_all(&data).unwrap();
    }
}

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let root = manifest.parent().unwrap().to_path_buf();
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("source.zip");
    let mut zip = zip::ZipWriter::new(File::create(&out).unwrap());
    for item in ITEMS {
        if *item == "Cargo.toml" {
            // The workspace manifest, plus the generic runtime as a member.
            let text = std::fs::read_to_string(root.join(item)).unwrap();
            let text = if text.contains("\"play\"") {
                text
            } else {
                text.replacen("\"recompiled\",", "\"recompiled\",\n    \"play\",", 1)
            };
            zip.start_file("Cargo.toml", SimpleFileOptions::default()).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        } else {
            add(&mut zip, &root, Path::new(item));
        }
        println!("cargo:rerun-if-changed=../{item}");
    }
    // The generic runtime (studio/play) becomes <source>/play.
    add_as(&mut zip, &manifest.join("play"), Path::new(""), "play");
    println!("cargo:rerun-if-changed=play");
    // The generated crate is produced by the studio itself; ship a stub.
    zip.start_file("recompiled/src/lib.rs", SimpleFileOptions::default())
        .unwrap();
    zip.write_all(b"// Filled in by GCRecomp Studio (Recompile).\n")
        .unwrap();
    zip.finish().unwrap();
}
