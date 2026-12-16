//! The GCRecomp source tree embedded in the studio (see build.rs). Building a
//! native game needs it on disk; it is unpacked into <studio>/source on demand,
//! unless the user points the studio at their own checkout.

use crate::jobs::Ctx;
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

static SOURCE_ZIP: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/source.zip"));

fn archive() -> zip::ZipArchive<Cursor<&'static [u8]>> {
    zip::ZipArchive::new(Cursor::new(SOURCE_ZIP)).expect("embedded source.zip")
}

/// Embedded files whose path starts with `prefix`.
pub fn files_matching(prefix: &str) -> Vec<(String, Vec<u8>)> {
    let mut z = archive();
    let mut out = Vec::new();
    for i in 0..z.len() {
        let Ok(mut f) = z.by_index(i) else { continue };
        if f.name().starts_with(prefix) && !f.is_dir() {
            let mut d = Vec::new();
            if f.read_to_end(&mut d).is_ok() {
                out.push((f.name().to_string(), d));
            }
        }
    }
    out
}

/// A folder that looks like a GCRecomp checkout.
pub fn is_source_tree(dir: &Path) -> bool {
    dir.join("Cargo.toml").is_file()
        && dir.join("game/Cargo.toml").is_file()
        && dir.join("gcrecomp-core/Cargo.toml").is_file()
}

/// Source tree to build in: `custom` if it is one, else the embedded copy
/// (unpacked once; refreshed when the studio's copy changes).
pub fn ensure(ctx: &Ctx, root: &Path, custom: &str) -> Result<PathBuf, String> {
    let custom = custom.trim();
    if !custom.is_empty() {
        let p = PathBuf::from(custom);
        if is_source_tree(&p) {
            return Ok(p);
        }
        // Another kind of folder (say NWiiRecomp's) set by mistake: build
        // with the studio's own copy rather than stop.
        ctx.log(format!(
            "warning: {custom} (Settings > GCRecomp source) is not a GCRecomp source folder \
             (no game/Cargo.toml): using the studio's own copy. Clear that setting to stop this warning."
        ));
    }
    let dir = root.join("source");
    // Content hash, so any change to the embedded source re-unpacks it.
    let stamp = {
        use sha1::{Digest, Sha1};
        format!("{:x}", Sha1::digest(SOURCE_ZIP))
    };
    if fs::read_to_string(dir.join(".studio-stamp"))
        .ok()
        .as_deref()
        == Some(stamp.as_str())
        && is_source_tree(&dir)
    {
        return Ok(dir);
    }
    ctx.log(format!(
        "Unpacking the recompiler source to {}",
        dir.display()
    ));
    let mut z = archive();
    for i in 0..z.len() {
        let mut f = z.by_index(i).map_err(|e| e.to_string())?;
        let Some(rel) = f.enclosed_name() else {
            continue;
        };
        let dst = dir.join(rel);
        if f.is_dir() {
            continue;
        }
        // Keep a generated crate from an earlier recompile.
        if f.name().starts_with("recompiled/src/") && dst.exists() {
            continue;
        }
        if let Some(p) = dst.parent() {
            fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        let mut d = Vec::new();
        f.read_to_end(&mut d).map_err(|e| e.to_string())?;
        fs::write(&dst, d).map_err(|e| format!("{}: {e}", dst.display()))?;
    }
    fs::write(dir.join(".studio-stamp"), stamp).map_err(|e| e.to_string())?;
    Ok(dir)
}

#[cfg(test)]
mod tests {
    #[test]
    fn embedded_source_has_the_game_crate() {
        let names: Vec<String> = super::files_matching("game/")
            .into_iter()
            .map(|f| f.0)
            .collect();
        assert!(names.iter().any(|n| n == "game/Cargo.toml"));
        assert!(names.iter().any(|n| n.ends_with("-switches.ini")));
        assert!(!names.iter().any(|n| n.contains("/target")));
    }

    #[test]
    fn embedded_source_has_the_generic_runtime() {
        let play: Vec<String> = super::files_matching("play/").into_iter().map(|f| f.0).collect();
        assert!(play.iter().any(|n| n == "play/Cargo.toml"));
        assert!(play.iter().any(|n| n == "play/src/sched.rs"));
        let ws = super::files_matching("Cargo.toml");
        let root = ws.iter().find(|f| f.0 == "Cargo.toml").unwrap();
        assert!(String::from_utf8_lossy(&root.1).contains("\"play\""));
    }
}
