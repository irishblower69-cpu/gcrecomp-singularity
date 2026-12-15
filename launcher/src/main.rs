//! Launcher for any game built by GCRecomp Studio: pick a resolution
//! (360p .. 4K), anti-aliasing, graphics API, 60 FPS, widescreen and
//! fullscreen, then start `game.exe` (next to this executable) with the
//! matching command-line options.
//!
//! Everything game-specific comes from the files the studio puts next to
//! game.exe, so one launcher serves every game:
//!   game.ini      `id` and `title` (window title, heading)
//!   opening.bnr   the disc's own banner (shown as the header picture)
//! Choices are remembered in `launcher.ini` beside the executable.

#![windows_subsystem = "windows"]

use eframe::egui;
use std::path::{Path, PathBuf};

/// (label, width, height). The game renders internally at the chosen size and
/// keeps its 4:3 (or 16:9) picture inside the window.
const RESOLUTIONS: &[(&str, u32, u32)] = &[
    ("360p  (640 x 360)", 640, 360),
    ("480p  (854 x 480)", 854, 480),
    ("540p  (960 x 540)", 960, 540),
    ("720p  (1280 x 720)", 1280, 720),
    ("900p  (1600 x 900)", 1600, 900),
    ("1080p (1920 x 1080)", 1920, 1080),
    ("1440p (2560 x 1440)", 2560, 1440),
    ("4K    (3840 x 2160)", 3840, 2160),
];

/// (label, samples) for anti-aliasing (MSAA); the game lowers it to what the
/// GPU supports.
const MSAA: &[(&str, u32)] = &[("Off", 1), ("2x MSAA", 2), ("4x MSAA", 4), ("8x MSAA", 8)];

/// (label, --backend value).
const BACKENDS: &[(&str, &str)] = &[
    ("Automatic", "auto"),
    ("DirectX 12", "dx12"),
    ("Vulkan", "vulkan"),
    ("OpenGL", "gl"),
];

/// Disc image formats the runtime reads.
const DISC_EXTS: &[&str] = &["iso", "gcm", "rvz", "wia", "gcz", "ciso"];

#[derive(Clone)]
struct Options {
    resolution: usize,
    fps60: bool,
    widescreen: bool,
    fullscreen: bool,
    /// Index into `MSAA`.
    msaa: usize,
    /// Index into `BACKENDS`.
    backend: usize,
    iso: String,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            resolution: 5,
            fps60: false,
            widescreen: false,
            fullscreen: false,
            msaa: 2,
            backend: 0,
            iso: String::new(),
        }
    }
}

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// `key = value` pairs of an ini file (`;`/`#` comments and `[sections]` skipped).
fn ini_pairs(text: &str) -> Vec<(String, String)> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with(';') && !l.starts_with('#') && !l.starts_with('['))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect()
}

/// The game this launcher belongs to, from game.ini next to game.exe.
struct GameInfo {
    id: String,
    title: String,
}

impl GameInfo {
    fn load(dir: &Path) -> Self {
        let mut g = GameInfo {
            id: String::new(),
            title: String::new(),
        };
        if let Ok(text) = std::fs::read_to_string(dir.join("game.ini")) {
            for (k, v) in ini_pairs(&text) {
                match k.as_str() {
                    "id" => g.id = v,
                    "title" => g.title = v,
                    _ => {}
                }
            }
        }
        if g.title.is_empty() {
            g.title = if g.id.is_empty() {
                "GameCube game".into()
            } else {
                g.id.clone()
            };
        }
        g
    }
}

impl Options {
    fn path() -> PathBuf {
        exe_dir().join("launcher.ini")
    }

    /// Saved choices, else the defaults written into game.ini by the studio.
    fn load() -> Self {
        let mut o = Self::default();
        let dir = exe_dir();
        for file in ["game.ini", "launcher.ini"] {
            if let Ok(text) = std::fs::read_to_string(dir.join(file)) {
                o.apply(&ini_pairs(&text));
            }
        }
        o
    }

    fn apply(&mut self, pairs: &[(String, String)]) {
        let flag = |v: &str| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on");
        for (k, v) in pairs {
            match k.as_str() {
                "resolution" => {
                    if let Some(i) = RESOLUTIONS.iter().position(|r| format!("{}x{}", r.1, r.2) == *v) {
                        self.resolution = i;
                    }
                }
                "fps60" => self.fps60 = flag(v),
                "widescreen" => self.widescreen = flag(v),
                "fullscreen" => self.fullscreen = flag(v),
                "msaa" => {
                    if let Some(i) = MSAA.iter().position(|m| m.1.to_string() == *v) {
                        self.msaa = i;
                    }
                }
                "backend" => {
                    if let Some(i) = BACKENDS.iter().position(|b| b.1.eq_ignore_ascii_case(v)) {
                        self.backend = i;
                    }
                }
                "iso" | "disc" => self.iso = v.clone(),
                _ => {}
            }
        }
    }

    fn save(&self) {
        let (_, w, h) = RESOLUTIONS[self.resolution];
        let text = format!(
            "resolution={w}x{h}\nfps60={}\nwidescreen={}\nfullscreen={}\nmsaa={}\nbackend={}\niso={}\n",
            self.fps60,
            self.widescreen,
            self.fullscreen,
            MSAA[self.msaa].1,
            BACKENDS[self.backend].1,
            self.iso
        );
        let _ = std::fs::write(Self::path(), text);
    }

    fn args(&self) -> Vec<String> {
        let (_, w, h) = RESOLUTIONS[self.resolution];
        let mut a = vec!["--res".to_string(), format!("{w}x{h}")];
        a.push("--msaa".into());
        a.push(MSAA[self.msaa].1.to_string());
        a.push("--backend".into());
        a.push(BACKENDS[self.backend].1.to_string());
        for (on, flag) in [
            (self.fps60, "--fps60"),
            (self.widescreen, "--widescreen"),
            (self.fullscreen, "--fullscreen"),
        ] {
            if on {
                a.push(flag.into());
            }
        }
        let iso = self.iso.trim();
        if !iso.is_empty() {
            // A bare file name means "next to game.exe".
            let p = Path::new(iso);
            let p = if p.is_absolute() { p.to_path_buf() } else { exe_dir().join(p) };
            a.push("--iso".into());
            a.push(p.display().to_string());
        }
        a
    }
}

fn is_disc(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| DISC_EXTS.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// Native "open file" dialog for the game disc image, starting where the
/// current one is.
fn pick_iso(title: &str, current: &str) -> Option<PathBuf> {
    let mut d = rfd::FileDialog::new()
        .set_title(format!("Select the {title} disc image"))
        .add_filter("GameCube disc image", DISC_EXTS)
        .add_filter("All files", &["*"]);
    match Path::new(current.trim()).parent() {
        Some(dir) if dir.is_dir() => d = d.set_directory(dir),
        _ => d = d.set_directory(exe_dir()),
    }
    d.pick_file()
}

/// First disc image in `dir`, preferring one named after the game ID.
fn find_iso_beside(dir: &Path, id: &str) -> Option<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && is_disc(p))
        .collect();
    v.sort_by_key(|p| {
        let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        (!(id.len() >= 4 && stem.to_uppercase().starts_with(&id[..4].to_uppercase())), p.clone())
    });
    v.into_iter().next()
}

/// The disc image the game will use: the chosen one, else one next to the
/// game. Errors in plain words if there is none.
fn check_iso(opts: &Options, id: &str) -> Result<(), String> {
    let chosen = opts.iso.trim();
    if !chosen.is_empty() {
        let p = Path::new(chosen);
        let p = if p.is_absolute() { p.to_path_buf() } else { exe_dir().join(p) };
        return if p.is_file() {
            Ok(())
        } else {
            Err(format!("Disc image not found: {chosen}\nUse Browse... to pick it."))
        };
    }
    if find_iso_beside(&exe_dir(), id).is_some() {
        return Ok(());
    }
    Err("No game disc selected. Use Browse... to pick your disc image.".into())
}

/// Start game.exe with `opts`; its log goes to game.log beside it.
fn launch(opts: &Options) -> Result<(), String> {
    let dir = exe_dir();
    let game = dir.join("game.exe");
    if !game.exists() {
        return Err(format!("game.exe not found in {}", dir.display()));
    }
    let log = std::fs::File::create(dir.join("game.log")).map_err(|e| e.to_string())?;
    let log2 = log.try_clone().map_err(|e| e.to_string())?;
    let mut cmd = std::process::Command::new(&game);
    cmd.args(opts.args()).current_dir(&dir).stdout(log).stderr(log2);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.spawn().map(|_| ()).map_err(|e| format!("could not start game.exe: {e}"))
}

/// Expand an n-bit channel to 8 bits.
fn expand(v: u16, bits: u32) -> u8 {
    let max = (1u32 << bits) - 1;
    ((v as u32 * 255 + max / 2) / max) as u8
}

/// The disc banner (opening.bnr, BNR1/BNR2): a 96x32 RGB5A3 image in 4x4
/// tiles at offset 0x20, followed by the game's name strings.
fn decode_banner(bnr: &[u8]) -> Option<egui::ColorImage> {
    const W: usize = 96;
    const H: usize = 32;
    if bnr.len() < 0x20 + W * H * 2 || !bnr.starts_with(b"BNR") {
        return None;
    }
    let mut rgba = vec![0u8; W * H * 4];
    let mut i = 0x20;
    for ty in (0..H).step_by(4) {
        for tx in (0..W).step_by(4) {
            for y in 0..4 {
                for x in 0..4 {
                    let v = u16::from_be_bytes([bnr[i], bnr[i + 1]]);
                    i += 2;
                    let px = if v & 0x8000 != 0 {
                        // RGB555, opaque.
                        [expand((v >> 10) & 0x1f, 5), expand((v >> 5) & 0x1f, 5), expand(v & 0x1f, 5), 255]
                    } else {
                        // ARGB3444.
                        [expand((v >> 8) & 0xf, 4), expand((v >> 4) & 0xf, 4), expand(v & 0xf, 4), expand((v >> 12) & 0x7, 3)]
                    };
                    let o = ((ty + y) * W + tx + x) * 4;
                    rgba[o..o + 4].copy_from_slice(&px);
                }
            }
        }
    }
    Some(egui::ColorImage::from_rgba_unmultiplied([W, H], &rgba))
}

/// The game's long name from the banner (first language block), used when
/// game.ini has no title.
fn banner_title(bnr: &[u8]) -> Option<String> {
    let block = bnr.get(0x1820..0x1820 + 0x140)?;
    let field = |o: usize, n: usize| {
        let s = &block[o..o + n];
        let end = s.iter().position(|&b| b == 0).unwrap_or(n);
        s[..end].iter().map(|&b| b as char).collect::<String>().trim().to_string()
    };
    let long = field(0x40, 0x40);
    let short = field(0, 0x20);
    Some(if long.is_empty() { short } else { long }).filter(|s| !s.is_empty())
}

struct Launcher {
    game: GameInfo,
    opts: Options,
    banner: Option<egui::TextureHandle>,
    error: Option<String>,
}

const ACCENT: egui::Color32 = egui::Color32::from_rgb(130, 112, 230);

impl Launcher {
    fn new(cc: &eframe::CreationContext<'_>, game: GameInfo, bnr: Option<Vec<u8>>) -> Self {
        let banner = bnr
            .as_deref()
            .and_then(decode_banner)
            .map(|img| cc.egui_ctx.load_texture("banner", img, egui::TextureOptions::NEAREST));
        cc.egui_ctx.set_theme(egui::ThemePreference::Dark);
        cc.egui_ctx.style_mut_of(egui::Theme::Dark, |style| {
            style.text_styles.iter_mut().for_each(|(_, f)| f.size *= 1.15);
        });
        Self {
            game,
            opts: Options::load(),
            banner,
            error: None,
        }
    }
}

impl eframe::App for Launcher {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(egui::Color32::from_rgb(20, 19, 26)).inner_margin(22.0))
            .show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    if let Some(tex) = &self.banner {
                        // 96x32 banner, scaled 4x with crisp pixels.
                        ui.add(egui::Image::new(tex).fit_to_exact_size(egui::vec2(384.0, 128.0)));
                        ui.add_space(8.0);
                    }
                    ui.label(egui::RichText::new(&self.game.title).size(24.0).strong());
                    if !self.game.id.is_empty() {
                        ui.label(egui::RichText::new(&self.game.id).small().weak());
                    }
                });
                ui.add_space(14.0);
                egui::Grid::new("opts").num_columns(2).spacing([16.0, 12.0]).show(ui, |ui| {
                    ui.label(egui::RichText::new("Resolution").color(ACCENT));
                    egui::ComboBox::from_id_salt("resolution")
                        .width(240.0)
                        .selected_text(RESOLUTIONS[self.opts.resolution].0)
                        .show_ui(ui, |ui| {
                            for (i, r) in RESOLUTIONS.iter().enumerate() {
                                ui.selectable_value(&mut self.opts.resolution, i, r.0);
                            }
                        });
                    ui.end_row();

                    ui.label(egui::RichText::new("Anti-aliasing").color(ACCENT));
                    egui::ComboBox::from_id_salt("msaa")
                        .width(240.0)
                        .selected_text(MSAA[self.opts.msaa].0)
                        .show_ui(ui, |ui| {
                            for (i, m) in MSAA.iter().enumerate() {
                                ui.selectable_value(&mut self.opts.msaa, i, m.0);
                            }
                        });
                    ui.end_row();

                    ui.label(egui::RichText::new("Graphics API").color(ACCENT));
                    egui::ComboBox::from_id_salt("backend")
                        .width(240.0)
                        .selected_text(BACKENDS[self.opts.backend].0)
                        .show_ui(ui, |ui| {
                            for (i, b) in BACKENDS.iter().enumerate() {
                                ui.selectable_value(&mut self.opts.backend, i, b.0);
                            }
                        });
                    ui.end_row();

                    ui.label(egui::RichText::new("Frame rate").color(ACCENT));
                    ui.checkbox(&mut self.opts.fps60, "60 FPS (if the game supports it)");
                    ui.end_row();

                    ui.label(egui::RichText::new("Display").color(ACCENT));
                    ui.vertical(|ui| {
                        ui.checkbox(&mut self.opts.widescreen, "16:9 Widescreen");
                        ui.checkbox(&mut self.opts.fullscreen, "Fullscreen");
                    });
                    ui.end_row();

                    ui.label(egui::RichText::new("Game disc").color(ACCENT));
                    ui.horizontal(|ui| {
                        let hint = find_iso_beside(&exe_dir(), &self.game.id)
                            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                            .unwrap_or_else(|| "select your disc image".into());
                        ui.add(egui::TextEdit::singleline(&mut self.opts.iso).hint_text(hint).desired_width(170.0));
                        if ui.button("Browse...").clicked() {
                            if let Some(p) = pick_iso(&self.game.title, &self.opts.iso) {
                                self.opts.iso = p.display().to_string();
                                self.opts.save();
                                self.error = None;
                            }
                        }
                    });
                    ui.end_row();
                });
                ui.add_space(16.0);
                ui.vertical_centered(|ui| {
                    let play = egui::Button::new(egui::RichText::new("PLAY").size(28.0).strong().color(egui::Color32::WHITE))
                        .fill(ACCENT)
                        .min_size(egui::vec2(200.0, 46.0));
                    if ui.add(play).clicked() {
                        self.opts.save();
                        match check_iso(&self.opts, &self.game.id).and_then(|()| launch(&self.opts)) {
                            Ok(()) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                            Err(e) => self.error = Some(e),
                        }
                    }
                    if let Some(e) = &self.error {
                        ui.add_space(6.0);
                        ui.colored_label(egui::Color32::from_rgb(255, 110, 100), e);
                    }
                });
            });
    }
}

fn main() -> eframe::Result {
    // `--play`: start the game with the saved settings without showing the
    // launcher (same as pressing PLAY; handy for shortcuts).
    if std::env::args().any(|a| a == "--play") {
        let _ = launch(&Options::load());
        return Ok(());
    }
    let dir = exe_dir();
    let mut game = GameInfo::load(&dir);
    let bnr = std::fs::read(dir.join("opening.bnr")).ok();
    if game.title == game.id || game.title == "GameCube game" {
        if let Some(t) = bnr.as_deref().and_then(banner_title) {
            game.title = t;
        }
    }
    let title = game.title.clone();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(&title)
            .with_inner_size([520.0, if bnr.is_some() { 640.0 } else { 500.0 }])
            .with_resizable(false),
        centered: true,
        ..Default::default()
    };
    eframe::run_native(&title, options, Box::new(move |cc| Ok(Box::new(Launcher::new(cc, game, bnr)))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolutions_span_360p_to_4k() {
        assert_eq!(RESOLUTIONS.first().unwrap().2, 360);
        assert_eq!(RESOLUTIONS.last().unwrap().2, 2160);
    }

    #[test]
    fn args_match_game_options() {
        let o = Options {
            resolution: RESOLUTIONS.len() - 1,
            fps60: true,
            fullscreen: true,
            msaa: 3,
            backend: 1,
            ..Options::default()
        };
        let a = o.args();
        assert!(a.windows(2).any(|w| w == ["--res", "3840x2160"]));
        assert!(a.windows(2).any(|w| w == ["--msaa", "8"]));
        assert!(a.windows(2).any(|w| w == ["--backend", "dx12"]));
        assert!(a.contains(&"--fps60".to_string()));
        assert!(a.contains(&"--fullscreen".to_string()));
        assert!(!a.contains(&"--widescreen".to_string()));
    }

    #[test]
    fn reads_game_ini_defaults() {
        let mut o = Options::default();
        o.apply(&ini_pairs("; c\nid = GALE01\nresolution = 1280x720\nmsaa = 4\nbackend = vulkan\nwidescreen = true\ndisc = GALE01.iso\n"));
        assert_eq!(RESOLUTIONS[o.resolution].1, 1280);
        assert_eq!(MSAA[o.msaa].1, 4);
        assert_eq!(BACKENDS[o.backend].1, "vulkan");
        assert!(o.widescreen);
        assert_eq!(o.iso, "GALE01.iso");
    }

    #[test]
    fn decodes_banner_pixels() {
        let mut bnr = vec![0u8; 0x1960];
        bnr[..4].copy_from_slice(b"BNR1");
        // First pixel: opaque pure red in RGB555 (0x8000 | 31 << 10).
        bnr[0x20..0x22].copy_from_slice(&0xFC00u16.to_be_bytes());
        bnr[0x1820 + 0x40..0x1820 + 0x45].copy_from_slice(b"Hello");
        let img = decode_banner(&bnr).unwrap();
        assert_eq!(img.size, [96, 32]);
        assert_eq!(img.pixels[0], egui::Color32::from_rgb(255, 0, 0));
        assert_eq!(banner_title(&bnr).as_deref(), Some("Hello"));
    }
}
