//! Player options. Defaults come from `game.ini` next to the executable
//! (written by GCRecomp Studio for each game, editable by hand), and the
//! command line overrides them:
//!
//!   game.exe [--res WIDTHxHEIGHT] [--fullscreen] [--widescreen] [--fps60]
//!            [--msaa 1|2|4|8] [--backend auto|dx12|vulkan|metal|gl]
//!            [--iso PATH] [--patch NAME]...
//!
//! `--res` is both the window size and the internal render resolution.
//! `--patch NAME` turns on a switchable patch compiled into the game
//! (see `patches` in game.ini for the list).

use std::sync::OnceLock;

#[derive(Clone, Debug)]
pub struct Settings {
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub fullscreen: bool,
    pub widescreen: bool,
    pub fps60: bool,
    /// MSAA samples (1 = off); lowered to what the GPU supports.
    pub msaa: u32,
    /// Graphics API: "auto", "dx12", "vulkan", "metal", "gl".
    pub backend: String,
    pub iso: Option<String>,
    /// Switchable patches to turn on, by name.
    pub patches: Vec<String>,
    /// Save every texture under its Dolphin texture-pack name.
    pub dump_textures: bool,
    /// Skip boot logo / intro movies (see intro.rs).
    pub skip_intro: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            title: String::new(),
            width: 1280,
            height: 960,
            fullscreen: false,
            widescreen: false,
            fps60: false,
            msaa: 1,
            backend: "auto".into(),
            iso: None,
            patches: Vec::new(),
            dump_textures: false,
            skip_intro: true,
        }
    }
}

static SETTINGS: OnceLock<Settings> = OnceLock::new();

pub fn get() -> &'static Settings {
    SETTINGS.get_or_init(|| {
        let mut s = Settings::default();
        if let Some(ini) = exe_dir().map(|d| d.join("game.ini")) {
            if let Ok(text) = std::fs::read_to_string(&ini) {
                apply_ini(&mut s, &text);
            }
        }
        apply_args(&mut s, std::env::args().skip(1));
        log::info!("[settings] {s:?}");
        s
    })
}

pub fn widescreen() -> bool {
    get().widescreen
}

pub fn exe_dir() -> Option<std::path::PathBuf> {
    std::env::current_exe().ok()?.parent().map(|p| p.to_path_buf())
}

fn flag(v: &str) -> bool {
    matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

fn set_res(s: &mut Settings, v: &str) {
    if let Some((w, h)) = v.trim().split_once('x') {
        if let (Ok(w), Ok(h)) = (w.trim().parse::<u32>(), h.trim().parse::<u32>()) {
            s.width = w.clamp(320, 7680);
            s.height = h.clamp(240, 4320);
        }
    }
}

/// `key = value` lines; `#` / `;` start comments.
fn apply_ini(s: &mut Settings, text: &str) {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') || line.starts_with('[') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let v = v.trim();
        match k.trim().to_ascii_lowercase().as_str() {
            "title" => s.title = v.to_string(),
            "resolution" => set_res(s, v),
            "fullscreen" => s.fullscreen = flag(v),
            "widescreen" => s.widescreen = flag(v),
            "fps60" => s.fps60 = flag(v),
            "dump_textures" => s.dump_textures = flag(v),
            "skip_intro" => s.skip_intro = flag(v),
            "msaa" => s.msaa = v.parse::<u32>().unwrap_or(1).clamp(1, 8).next_power_of_two(),
            "backend" => s.backend = v.to_ascii_lowercase(),
            "iso" | "disc" if !v.is_empty() => s.iso = Some(v.to_string()),
            "enable_patches" => {
                s.patches = v.split(',').map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect()
            }
            _ => {}
        }
    }
}

fn apply_args(s: &mut Settings, args: impl Iterator<Item = String>) {
    let mut args = args.peekable();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--res" => set_res(s, &args.next().unwrap_or_default()),
            "--fullscreen" => s.fullscreen = true,
            "--widescreen" => s.widescreen = true,
            "--fps60" => s.fps60 = true,
            "--dump-textures" => s.dump_textures = true,
            "--play-intro" => s.skip_intro = false,
            "--msaa" => {
                if let Some(n) = args.next().and_then(|v| v.parse::<u32>().ok()) {
                    s.msaa = n.clamp(1, 8).next_power_of_two();
                }
            }
            "--backend" => s.backend = args.next().unwrap_or_default().to_ascii_lowercase(),
            "--iso" => s.iso = args.next(),
            "--patch" => {
                if let Some(p) = args.next() {
                    s.patches.push(p);
                }
            }
            other => log::warn!("unknown option {other}"),
        }
    }
}

/// wgpu backends for the chosen graphics API.
pub fn backends() -> wgpu::Backends {
    match get().backend.as_str() {
        "dx12" | "d3d12" => wgpu::Backends::DX12,
        "vulkan" | "vk" => wgpu::Backends::VULKAN,
        "metal" => wgpu::Backends::METAL,
        "gl" | "opengl" => wgpu::Backends::GL,
        _ => wgpu::Backends::PRIMARY,
    }
}

static WIDESCREEN_HACK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 16:9 without a game patch for it: widen 3D projections on the host.
pub fn widescreen_hack() -> bool {
    WIDESCREEN_HACK.load(std::sync::atomic::Ordering::Relaxed)
}

/// Turn on the switchable game patches that match the settings.
pub fn apply_patches() {
    let s = get();
    let has_ws_patch = recompiled::active().patches.iter().any(|(n, _)| {
        let l = n.to_ascii_lowercase();
        l.contains("16:9") || l.contains("widescreen")
    });
    WIDESCREEN_HACK.store(s.widescreen && !has_ws_patch, std::sync::atomic::Ordering::Relaxed);
    for (i, (name, _)) in recompiled::active().patches.iter().enumerate() {
        let lower = name.to_ascii_lowercase();
        let on = s.patches.iter().any(|p| p.eq_ignore_ascii_case(name))
            || (s.widescreen && (lower.contains("16:9") || lower.contains("widescreen")))
            || (s.fps60 && lower.contains("60 fps"));
        gcrecomp_core::runtime::set_patch(i, on);
        if on {
            log::info!("[settings] patch on: {name}");
        }
    }
}

/// Re-apply the data side of enabled patches (writes the game may overwrite);
/// called once per retrace, as Dolphin applies AR codes.
pub fn apply_patch_data(mem: &mut gcrecomp_core::runtime::memory::MemoryManager) {
    for (i, (_, writes)) in recompiled::active().patches.iter().enumerate() {
        if !gcrecomp_core::runtime::patch_on(i) {
            continue;
        }
        for &(addr, value) in writes.iter() {
            gcrecomp_core::runtime::ppc::w32(mem, addr, value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ini_then_args() {
        let mut s = Settings::default();
        apply_ini(&mut s, "title = Test\nresolution = 1920x1080\nwidescreen = yes\nenable_patches = A, B\n");
        apply_args(&mut s, ["--msaa", "4", "--patch", "C"].into_iter().map(String::from));
        assert_eq!((s.width, s.height, s.msaa), (1920, 1080, 4));
        assert!(s.widescreen);
        assert_eq!(s.patches, ["A", "B", "C"]);
    }
}
