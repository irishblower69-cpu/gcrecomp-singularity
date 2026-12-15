//! Player-facing options, set by the launcher on the command line:
//!
//!   game.exe [--res WIDTHxHEIGHT] [--fullscreen] [--fps60] [--widescreen]
//!            [--msaa 1|2|4|8] [--iso PATH]
//!            [--host PORT --players N | --join ADDRESS:PORT] [--delay POLLS]
//!
//! `--res` is both the window size and the internal render resolution (the
//! GameCube frame is rendered at that height, from 360p up to 2160p / 4K).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

/// 60 FPS / widescreen in effect. Start from the command line; when joining an
/// online game the host's choice replaces them (`set_synced`).
static FPS60: AtomicBool = AtomicBool::new(false);
static WIDESCREEN: AtomicBool = AtomicBool::new(false);

pub fn fps60() -> bool {
    get();
    FPS60.load(Ordering::Relaxed)
}

pub fn widescreen() -> bool {
    get();
    WIDESCREEN.load(Ordering::Relaxed)
}

pub fn set_synced(fps60: bool, widescreen: bool) {
    FPS60.store(fps60, Ordering::Relaxed);
    WIDESCREEN.store(widescreen, Ordering::Relaxed);
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub width: u32,
    pub height: u32,
    pub fullscreen: bool,
    pub fps60: bool,
    pub widescreen: bool,
    /// MSAA samples (1 = off); lowered to what the GPU supports.
    pub msaa: u32,
    pub iso: Option<String>,
    /// Online play: host or join (None = offline).
    pub online: Option<crate::netplay::Role>,
    /// Online input delay in polls (frames).
    pub delay: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 960,
            fullscreen: false,
            fps60: false,
            widescreen: false,
            msaa: 1,
            iso: None,
            online: None,
            delay: 4,
        }
    }
}

static SETTINGS: OnceLock<Settings> = OnceLock::new();

pub fn get() -> &'static Settings {
    SETTINGS.get_or_init(|| {
        let s = parse(std::env::args().skip(1));
        set_synced(s.fps60, s.widescreen);
        s
    })
}

fn parse(args: impl Iterator<Item = String>) -> Settings {
    let mut s = Settings::default();
    let mut args = args.peekable();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--res" => {
                if let Some((w, h)) = args.next().as_deref().and_then(|v| v.split_once('x')) {
                    if let (Ok(w), Ok(h)) = (w.parse::<u32>(), h.parse::<u32>()) {
                        s.width = w.clamp(320, 7680);
                        s.height = h.clamp(240, 4320);
                    }
                }
            }
            "--fullscreen" => s.fullscreen = true,
            "--fps60" => s.fps60 = true,
            "--widescreen" => s.widescreen = true,
            "--msaa" => {
                if let Some(n) = args.next().and_then(|v| v.parse::<u32>().ok()) {
                    s.msaa = n.clamp(1, 8).next_power_of_two();
                }
            }
            "--iso" => s.iso = args.next(),
            "--host" => {
                let port = args.next().and_then(|v| v.parse().ok()).unwrap_or(7777);
                let players = match &s.online {
                    Some(crate::netplay::Role::Host { players, .. }) => *players,
                    _ => 2,
                };
                s.online = Some(crate::netplay::Role::Host { port, players });
            }
            "--players" => {
                let n = args.next().and_then(|v| v.parse().ok()).unwrap_or(2usize).clamp(2, 4);
                let port = match &s.online {
                    Some(crate::netplay::Role::Host { port, .. }) => *port,
                    _ => 7777,
                };
                s.online = Some(crate::netplay::Role::Host { port, players: n });
            }
            "--join" => {
                if let Some(addr) = args.next() {
                    let addr = if addr.contains(':') { addr } else { format!("{addr}:7777") };
                    s.online = Some(crate::netplay::Role::Join { addr });
                }
            }
            "--delay" => {
                if let Some(n) = args.next().and_then(|v| v.parse().ok()) {
                    s.delay = u32::clamp(n, 1, 30);
                }
            }
            other => log::warn!("unknown option {other}"),
        }
    }
    log::info!("[settings] {s:?}");
    s
}

/// Turn on the switchable game patches that match the settings.
pub fn apply_patches() {
    for (i, (name, _)) in recompiled::PATCHES.iter().enumerate() {
        let on = match *name {
            // Online, frame pacing always comes from video fields (no 34 ms spin).
            "60 FPS" => fps60() || crate::netplay::active(),
            "16:9 Widescreen" => widescreen(),
            _ => false,
        };
        gcrecomp_core::runtime::set_patch(i, on);
        if on {
            log::info!("[settings] patch on: {name}");
        }
    }
}

/// Re-apply the data side of enabled patches (writes outside the code, which
/// the game may overwrite); called once per frame, as Dolphin applies AR codes.
pub fn apply_patch_data(mem: &mut gcrecomp_core::runtime::memory::MemoryManager) {
    for (i, (_, writes)) in recompiled::PATCHES.iter().enumerate() {
        if !gcrecomp_core::runtime::patch_on(i) {
            continue;
        }
        for &(addr, value) in writes.iter() {
            // Code writes are compiled in; only data needs writing.
            if !(0x8000_3100..0x8011_06E0).contains(&addr) {
                gcrecomp_core::runtime::ppc::w32(mem, addr, value);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_launcher_args() {
        let s = parse(
            ["--res", "3840x2160", "--fps60", "--fullscreen", "--msaa", "4"]
                .into_iter()
                .map(String::from),
        );
        assert_eq!((s.width, s.height), (3840, 2160));
        assert!(s.fps60 && s.fullscreen && !s.widescreen);
        assert_eq!(s.msaa, 4);
    }
}
