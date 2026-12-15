// Link SDL2 (audio output) against the import library shipped in the workspace,
// and copy its matching DLL next to the built executable.
use std::path::PathBuf;

fn main() {
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("..");
    let sdl_dir = root.join("GameCubeRecompiled");
    println!("cargo:rustc-link-search=native={}", sdl_dir.display());
    println!("cargo:rerun-if-changed=build.rs");

    // OUT_DIR is target/<profile>/build/<pkg>/out; the exe lives three levels up.
    if let Ok(out) = std::env::var("OUT_DIR") {
        if let Some(profile_dir) = PathBuf::from(out).ancestors().nth(3) {
            let _ = std::fs::copy(sdl_dir.join("SDL2.dll"), profile_dir.join("SDL2.dll"));
        }
    }
}
