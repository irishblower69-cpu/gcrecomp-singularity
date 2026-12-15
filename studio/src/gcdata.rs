//! The shared GameCube data tree, `gcdata\` next to GCRecompStudio.exe (or
//! the folder in GCRECOMP_DATA). It holds everything the tools know about the
//! GameCube that isn't a game itself, in one place for every game:
//!
//!   decomps\<project>\config\<GAMEID>\   symbols.txt, splits.txt, config.yml
//!                                       from public decomp projects
//!   maps\<project>\config\<GAMEID>\      the same, sparse (config only)
//!   sdk\        Dolphin SDK decomps (2001/2004), gc-apploader, libogc, devkitPPC
//!   tools\bin   dtk.exe, objdiff.exe; tools\src: dtk-template, nod, ppc750cl...
//!   runtimes\   other recompilers / PC-port runtimes (aurora, DolRecomp, ...)
//!   reference\  Dolphin source (Core, VideoCommon, Data\Sys\GameSettings), YAGCD
//!   index.json  every game ID found above (written by `--cli index`)
//!
//! Library import, Decompile and Recompile look here first, so any game with a
//! decomp project gets real function names - which is what lets the generic
//! runtime replace SDK functions (OS, GX, DVD, PAD, CARD, AX...) by name.

use std::fs;
use std::path::{Path, PathBuf};

/// The data tree's folder.
pub fn dir(root: &Path) -> PathBuf {
    std::env::var_os("GCRECOMP_DATA")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| root.join("gcdata"))
}

/// One `config/<GAMEID>` folder of a decomp project.
#[derive(Clone, Debug)]
pub struct Config {
    /// Folder name, e.g. GALE01, GMPE01_00, GM8E01_01.
    pub name: String,
    /// Project folder name under decomps\ or maps\.
    pub project: String,
    pub symbols: PathBuf,
    pub splits: Option<PathBuf>,
    pub config_yml: Option<PathBuf>,
}

impl Config {
    /// The 6-character game ID this config is for.
    pub fn game_id(&self) -> String {
        self.name.chars().take(6).collect::<String>().to_uppercase()
    }

    /// config.yml names this exact main.dol (by SHA-1).
    pub fn matches_dol(&self, sha1: &str) -> bool {
        !sha1.is_empty()
            && self
                .config_yml
                .as_ref()
                .and_then(|p| fs::read_to_string(p).ok())
                .is_some_and(|t| t.to_lowercase().contains(&sha1.to_lowercase()))
    }
}

/// `GALE01` matches config folders `GALE01`, `GALE01_00`, `GALE01_rev2`...
pub fn matches_id(folder: &str, id: &str) -> bool {
    let f = folder.to_uppercase();
    let id = id.to_uppercase();
    id.len() == 6 && (f == id || f.starts_with(&format!("{id}_")))
}

/// Folders that never hold a decomp's config.
fn skip(name: &str) -> bool {
    let n = name.to_lowercase();
    n.starts_with('.')
        || matches!(
            n.as_str(),
            "src" | "include" | "asm" | "build" | "orig" | "target" | "node_modules" | "libs" | "tools" | "docs" | "assets"
        )
}

fn scan_project(dir: &Path, project: &str, depth: u32, out: &mut Vec<Config>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = rd.flatten().filter(|e| e.path().is_dir()).collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().to_string();
        if name.eq_ignore_ascii_case("config") {
            let Ok(cfgs) = fs::read_dir(e.path()) else { continue };
            let mut cfgs: Vec<_> = cfgs.flatten().collect();
            cfgs.sort_by_key(|c| c.file_name());
            for c in cfgs {
                let p = c.path();
                let symbols = p.join("symbols.txt");
                if symbols.is_file() {
                    let opt = |f: &str| Some(p.join(f)).filter(|x| x.is_file());
                    out.push(Config {
                        name: c.file_name().to_string_lossy().to_string(),
                        project: project.to_string(),
                        symbols,
                        splits: opt("splits.txt"),
                        config_yml: opt("config.yml"),
                    });
                }
            }
        } else if depth > 0 && !skip(&name) {
            scan_project(&e.path(), project, depth - 1, out);
        }
    }
}

/// Every decomp config in the data tree: full decomps first, then the sparse
/// maps (the same project may be in both; decomps\ wins when both match).
pub fn configs(root: &Path) -> Vec<Config> {
    let base = dir(root);
    let mut out = Vec::new();
    for area in ["decomps", "maps"] {
        let Ok(rd) = fs::read_dir(base.join(area)) else { continue };
        let mut projects: Vec<_> = rd.flatten().filter(|e| e.path().is_dir()).collect();
        projects.sort_by_key(|e| e.file_name());
        for p in projects {
            let name = p.file_name().to_string_lossy().to_string();
            scan_project(&p.path(), &name, 3, &mut out);
        }
    }
    out
}

/// Configs for a game ID, best first: the one whose config.yml names this DOL,
/// then the plain `<ID>` folder, then revisions/variants.
pub fn find_for(root: &Path, id: &str, dol_sha1: &str) -> Vec<(Config, bool)> {
    let mut v: Vec<(Config, bool)> = configs(root)
        .into_iter()
        .filter(|c| matches_id(&c.name, id))
        .map(|c| {
            let m = c.matches_dol(dol_sha1);
            (c, m)
        })
        .collect();
    v.sort_by_key(|(c, m)| (!*m, !c.name.eq_ignore_ascii_case(id)));
    v
}

/// The decomp config whose config.yml names a main.dol with this SHA-1: how a
/// loose .dol (no disc header) is recognised.
pub fn find_by_sha1(root: &Path, dol_sha1: &str) -> Option<Config> {
    if dol_sha1.is_empty() {
        return None;
    }
    configs(root).into_iter().find(|c| c.matches_dol(dol_sha1))
}

/// Dolphin's per-game settings / patch files (Data\Sys\GameSettings).
pub fn game_settings(root: &Path) -> PathBuf {
    dir(root).join("reference/dolphin/Data/Sys/GameSettings")
}

/// A program in tools\bin.
pub fn tool(root: &Path, exe: &str) -> Option<PathBuf> {
    Some(dir(root).join("tools/bin").join(exe)).filter(|p| p.is_file())
}

fn json_path(p: &Option<PathBuf>) -> serde_json::Value {
    p.as_ref()
        .map(|p| serde_json::Value::String(p.display().to_string()))
        .unwrap_or(serde_json::Value::Null)
}

fn count_dirs(p: &Path) -> usize {
    fs::read_dir(p)
        .map(|rd| rd.flatten().filter(|e| e.path().is_dir()).count())
        .unwrap_or(0)
}

/// Write gcdata\index.json (every game ID with its symbols) and return a summary.
pub fn write_index(root: &Path) -> Result<String, String> {
    let base = dir(root);
    if !base.is_dir() {
        return Err(format!("{} not found (run gcdata\\fetch.ps1)", base.display()));
    }
    let all = configs(root);
    let games: Vec<serde_json::Value> = all
        .iter()
        .map(|c| {
            let funcs = fs::read_to_string(&c.symbols)
                .map(|t| t.lines().filter(|l| l.contains("type:function")).count())
                .unwrap_or(0);
            serde_json::json!({
                "id": c.game_id(),
                "config": c.name,
                "project": c.project,
                "functions": funcs,
                "symbols": c.symbols.display().to_string(),
                "splits": json_path(&c.splits),
                "config_yml": json_path(&c.config_yml),
            })
        })
        .collect();
    let mut ids: Vec<String> = all.iter().map(Config::game_id).collect();
    ids.sort();
    ids.dedup();
    let doc = serde_json::json!({
        "games": games,
        "sdk": count_dirs(&base.join("sdk")),
        "decomps": count_dirs(&base.join("decomps")),
        "runtimes": count_dirs(&base.join("runtimes")),
    });
    let out = base.join("index.json");
    fs::write(&out, serde_json::to_string_pretty(&doc).unwrap()).map_err(|e| e.to_string())?;
    Ok(format!(
        "{} configs for {} game IDs from {} decomps; {} SDK/library folders; {} runtimes -> {}\n  {}",
        all.len(),
        ids.len(),
        count_dirs(&base.join("decomps")),
        count_dirs(&base.join("sdk")),
        count_dirs(&base.join("runtimes")),
        out.display(),
        ids.join(" ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_match_variants() {
        assert!(matches_id("GALE01", "GALE01"));
        assert!(matches_id("GMPE01_00", "gmpe01"));
        assert!(!matches_id("GALE01", "GALE0"));
        assert!(!matches_id("GALJ01", "GALE01"));
    }

    #[test]
    fn finds_configs_in_a_tree() {
        let t = std::env::temp_dir().join(format!("gcdata-test-{}", std::process::id()));
        let cfg = t.join("gcdata/decomps/proj/decomp/config/GXXE01_01");
        fs::create_dir_all(&cfg).unwrap();
        fs::write(cfg.join("symbols.txt"), "f = .text:0x80003100; // type:function\n").unwrap();
        fs::write(cfg.join("config.yml"), "object: sys/main.dol\nhash: ABCDEF\n").unwrap();
        std::env::remove_var("GCRECOMP_DATA");
        let found = find_for(&t, "GXXE01", "abcdef");
        assert_eq!(found.len(), 1);
        assert!(found[0].1, "config.yml hash should match");
        assert_eq!(found[0].0.game_id(), "GXXE01");
        let _ = fs::remove_dir_all(&t);
    }
}
