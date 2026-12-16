//! GCRecomp Studio: one window for the whole GameCube decompile / recompile flow.
//!
//!   Library       import discs; gathers each game's assets in one place
//!   Decompile     DOL -> assembly + symbols (decomp-toolkit), C code (Ghidra)
//!   Recompile     DOL -> Rust (GCRecomp) -> native game.exe
//!   Functions     found / unfound / unmatched functions, search, per-function test + log
//!   Debug         every function's status, code and issues; runs the game with
//!                 debug switches and sorts its log (also `--cli debug`, JSON)
//!   Dependencies  checks / downloads the external tools; DEPENDENCIES.txt

#![cfg_attr(not(test), windows_subsystem = "windows")]

mod debug;
mod commands;
mod debug_ui;
mod dolphinsym;
mod dbgtools_ui;
mod functions_ui;
mod disc;
mod gcdata;
mod jobs;
mod library;
mod nwii;
mod nwiirel;
mod ops;
mod programs;
mod relmatch;
mod relmatch_ui;
mod relrefs;
mod source;
mod symaccurate;
mod symfix;
mod symmatch;
mod tools;
mod toolsrun;

use eframe::egui::{self, Color32, RichText};
use jobs::Ctx;
use library::Game;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

const ACCENT: Color32 = Color32::from_rgb(130, 112, 230);
const OK: Color32 = Color32::from_rgb(110, 200, 120);
const BAD: Color32 = Color32::from_rgb(240, 110, 100);
const DIM: Color32 = Color32::from_rgb(150, 150, 165);

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Library,
    Decompile,
    Recompile,
    Functions,
    Modules,
    Debug,
    Commands,
    Dependencies,
}

/// Settings kept in studio.ini.
struct Settings {
    search_dirs: Vec<String>,
    source_dir: String,
    dec_out: String,
    rec_out: String,
}

impl Settings {
    fn load(root: &Path) -> Self {
        let home = std::env::var("USERPROFILE").unwrap_or_default();
        let mut s = Settings {
            search_dirs: ["Desktop", "Documents", "Downloads"]
                .iter()
                .map(|d| Path::new(&home).join(d).display().to_string())
                .collect(),
            source_dir: String::new(),
            dec_out: root.join("projects").display().to_string(),
            rec_out: root.join("projects").display().to_string(),
        };
        let text = std::fs::read_to_string(root.join("studio.ini")).unwrap_or_default();
        for (k, v) in text.lines().filter_map(|l| l.split_once('=')) {
            let v = v.trim().to_string();
            match k.trim() {
                "search_dirs" => {
                    s.search_dirs = v
                        .split(';')
                        .filter(|d| !d.is_empty())
                        .map(String::from)
                        .collect()
                }
                "source_dir" => s.source_dir = v,
                "dec_out" if !v.is_empty() => s.dec_out = v,
                "rec_out" if !v.is_empty() => s.rec_out = v,
                _ => {}
            }
        }
        s
    }

    fn save(&self, root: &Path) {
        let text = format!(
            "search_dirs={}\nsource_dir={}\ndec_out={}\nrec_out={}\n",
            self.search_dirs.join(";"),
            self.source_dir,
            self.dec_out,
            self.rec_out
        );
        let _ = std::fs::write(root.join("studio.ini"), text);
    }

    fn search_paths(&self) -> Vec<PathBuf> {
        self.search_dirs
            .iter()
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .collect()
    }
}

/// Which game a page works on: a library ID, or "" for a loose file.
#[derive(Default)]
struct Pick {
    game: String,
    file: String,
}

struct App {
    root: PathBuf,
    page: Page,
    job: Ctx,
    games: Vec<Game>,
    settings: Settings,
    copy_disc: bool,
    extract_files: bool,
    found: Arc<Mutex<Option<Vec<PathBuf>>>>,
    dec: Pick,
    dec_asm: bool,
    dec_c: bool,
    dec_feed: bool,
    rec: Pick,
    rec_symbols: String,
    rec_switches: String,
    rec_switch_names: String,
    rec_build: bool,
    rec_disc: bool,
    /// Recompiler on the Recompile page.
    rec_engine: nwii::Engine,
    /// NWiiRecomp: build the exported CMake project.
    nwii_build: bool,
    player: ops::PlayerConfig,
    deps: Vec<Option<PathBuf>>,
    last_output: Option<PathBuf>,
    dbg: DebugState,
    fx: functions_ui::FunctionsState,
    rm: relmatch_ui::ModulesState,
    /// The Commands page.
    cmds: commands::CommandsState,
    /// Game <ID> stands for on the Commands page ("" = automatic).
    cmds_game: String,
}

#[derive(Clone, Copy, PartialEq, Default)]
enum DebugView {
    #[default]
    Issues,
    Functions,
    Run,
    Tools,
}

/// The Debug page's state.
#[derive(Default)]
struct DebugState {
    game: String,
    analysis: Option<debug::Analysis>,
    view: DebugView,
    selected: Option<u32>,
    history: Vec<u32>,
    filter: String,
    status: Option<debug::Status>,
    severity: Option<debug::Severity>,
    run: debug::RunOptions,
    switches: Vec<bool>,
    /// Code of the selected function: (addr, rust, asm, c, machine code).
    code: Option<(u32, String, Option<String>, Option<String>, Option<String>)>,
    reload_after_job: bool,
    tools: dbgtools_ui::ToolsUi,
}

fn open_path(p: &Path) {
    let _ = Command::new("explorer").arg(p).spawn();
}

pub(crate) fn studio_root() -> PathBuf {
    if let Ok(h) = std::env::var("GCSTUDIO_HOME") {
        return PathBuf::from(h);
    }
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        cc.egui_ctx.set_theme(egui::ThemePreference::Dark);
        cc.egui_ctx.style_mut_of(egui::Theme::Dark, |s| {
            s.visuals.selection.bg_fill = ACCENT;
            s.visuals.hyperlink_color = ACCENT;
            s.spacing.item_spacing = egui::vec2(8.0, 7.0);
            s.spacing.button_padding = egui::vec2(10.0, 5.0);
        });
        let root = studio_root();
        let _ = std::fs::create_dir_all(&root);
        let _ = std::fs::write(root.join("DEPENDENCIES.txt"), tools::dependencies_txt());
        let settings = Settings::load(&root);
        let mut app = App {
            games: library::scan(&root),
            deps: Vec::new(),
            settings,
            page: Page::Library,
            job: Ctx::default(),
            copy_disc: true,
            extract_files: true,
            found: Arc::new(Mutex::new(None)),
            dec: Pick::default(),
            dec_asm: true,
            dec_c: false,
            dec_feed: true,
            rec: Pick::default(),
            rec_symbols: String::new(),
            rec_switches: String::new(),
            rec_switch_names: String::new(),
            rec_build: false,
            rec_disc: true,
            rec_engine: nwii::Engine::default(),
            nwii_build: true,
            player: ops::PlayerConfig::default(),
            last_output: None,
            dbg: DebugState {
                run: debug::RunOptions {
                    seconds: 60,
                    ..Default::default()
                },
                switches: vec![false; debug::SWITCHES.len()],
                ..Default::default()
            },
            fx: functions_ui::FunctionsState::default(),
            rm: relmatch_ui::ModulesState::default(),
            cmds: commands::CommandsState::default(),
            cmds_game: String::new(),
            root,
        };
        app.refresh_deps();
        if let Some(g) = app.games.first().map(|g| g.id.clone()) {
            app.dec.game = g.clone();
            app.select_rec_game(&g);
        }
        app.dec_c = app.has("ghidra") && app.has("jdk");
        // --page library|decompile|recompile|dependencies opens on that page.
        let args: Vec<String> = std::env::args().collect();
        if let Some(i) = args.iter().position(|a| a == "--page") {
            app.page = match args.get(i + 1).map(String::as_str) {
                Some("decompile") => Page::Decompile,
                Some("recompile") => Page::Recompile,
                Some("debug") => Page::Debug,
                Some("functions") => Page::Functions,
                Some("modules") => Page::Modules,
                Some("commands") => Page::Commands,
                Some("dependencies") => Page::Dependencies,
                _ => Page::Library,
            };
        }
        app
    }

    fn has(&self, key: &str) -> bool {
        tools::DEPS
            .iter()
            .position(|d| d.key == key)
            .and_then(|i| self.deps.get(i))
            .is_some_and(|s| s.is_some())
    }

    fn refresh_deps(&mut self) {
        self.deps = tools::DEPS
            .iter()
            .map(|d| tools::find(&self.root, d.key))
            .collect();
    }

    fn game(&self, id: &str) -> Option<&Game> {
        self.games.iter().find(|g| g.id == id)
    }

    fn select_rec_game(&mut self, id: &str) {
        self.rec.game = id.to_string();
        if let Some(g) = self.game(id).cloned() {
            self.rec_symbols = g
                .symbols
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            self.rec_switches = g
                .switches
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            self.rec_switch_names = g.switch_names;
        }
    }

    fn start(
        &mut self,
        ctx: &egui::Context,
        title: &str,
        f: impl FnOnce(&Ctx) -> jobs::JobResult + Send + 'static,
    ) {
        if !self.job.start(title, ctx.clone(), f) {
            rfd::MessageDialog::new()
                .set_title("GCRecomp Studio")
                .set_description("Another task is still running. Wait for it or press Cancel.")
                .show();
        }
    }

    // ------------------------------------------------------------- Library --

    fn import(&mut self, ctx: &egui::Context, src: PathBuf) {
        let (root, search) = (self.root.clone(), self.settings.search_paths());
        let opts = library::ImportOptions {
            copy_disc: self.copy_disc,
            extract_files: self.extract_files,
        };
        self.start(
            ctx,
            &format!("Import {}", disc::file_name(&src)),
            move |c| library::import(c, &root, &src, &opts, &search),
        );
    }

    /// Disc image / archive / .dol / library game ID -> finished PC folder.
    fn port(&mut self, ctx: &egui::Context, src: String) {
        let (root, search) = (self.root.clone(), self.settings.search_paths());
        let out = PathBuf::from(self.settings.rec_out.trim());
        let player = self.player.clone();
        let source_dir = self.settings.source_dir.clone();
        let name = Path::new(&src)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| src.clone());
        self.start(ctx, &format!("Port {name} to PC"), move |c| {
            ops::port(c, &root, &src, &out, &search, player, &source_dir)
        });
    }

    fn page_library(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.heading("Game library");
        ui.label(
            RichText::new(
                "Every game you add gets its own folder with the disc, its extracted files, the \
                 executable, symbols and patches, so the decompiler and recompiler always find \
                 everything they need.",
            )
            .color(DIM),
        );
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(library::library_dir(&self.root).display().to_string())
                    .monospace()
                    .small(),
            );
            if ui.small_button("Open folder").clicked() {
                let _ = std::fs::create_dir_all(library::library_dir(&self.root));
                open_path(&library::library_dir(&self.root));
            }
        });
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if ui
                .button(RichText::new("Port a disc or DOL to PC...").strong().color(ACCENT))
                .on_hover_text("Add the game and build it in one go: game-builds\\<game> folder with game.exe, Launcher.exe, settings and the disc")
                .clicked()
            {
                let mut exts: Vec<&str> = disc::DISC_EXTS.to_vec();
                exts.extend(disc::ARCHIVE_EXTS);
                exts.push("dol");
                if let Some(p) = rfd::FileDialog::new()
                    .set_title("Choose a GameCube disc image or main.dol to port")
                    .add_filter("GameCube disc / archive / DOL", &exts)
                    .pick_file_safe()
                {
                    self.port(&ctx, p.display().to_string());
                }
            }
            if ui.button(RichText::new("+ Add disc image or DOL...").strong()).clicked() {
                let mut exts: Vec<&str> = disc::DISC_EXTS.to_vec();
exts.extend(disc::ARCHIVE_EXTS);
                exts.push("dol");
                if let Some(p) = rfd::FileDialog::new()
                    .set_title("Choose a GameCube disc image or main.dol")
                    .add_filter("GameCube disc / archive / DOL", &exts)
                    .pick_file_safe()
                {
                    self.import(&ctx, p);
                }
            }
            if ui.button("Find discs on this PC").clicked() {
                let dirs = self.settings.search_paths();
                let found = self.found.clone();
                self.start(&ctx, "Find disc images", move |c| {
                    let mut v = Vec::new();
                    for d in &dirs {
                        c.progress(0.0, format!("Searching {}", d.display()));
                        disc::find_discs(d, 5, &mut v);
                    }
                    v.retain(|p| disc::ext(p) != "iso" || disc::is_gcm(p));
                    let n = v.len();
                    *found.lock().unwrap() = Some(v);
                    Ok(format!("{n} disc image(s) found"))
                });
            }
            ui.checkbox(&mut self.copy_disc, "Copy disc into library")
                .on_hover_text("The recompiled game reads its data from the disc image. RVZ etc. are converted to ISO.");
            ui.checkbox(&mut self.extract_files, "Extract disc files")
                .on_hover_text("Models, textures, sounds... into files/ (like Dolphin's Extract Entire Disc).");
        });

        let found = self.found.lock().unwrap().clone();
        if let Some(found) = found {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong(format!("Disc images found ({})", found.len()));
                    if ui.small_button("Hide").clicked() {
                        *self.found.lock().unwrap() = None;
                    }
                });
                if found.is_empty() {
                    ui.label(RichText::new("None in the search folders below.").color(DIM));
                }
                for p in &found {
                    ui.horizontal(|ui| {
                        let info = disc::read_info(p);
                        let have = info.as_ref().is_some_and(|i| self.game(&i.id).is_some());
                        if ui
                            .add_enabled(
                                !have,
                                egui::Button::new(if have { "In library" } else { "Add" }),
                            )
                            .clicked()
                        {
                            self.import(&ctx, p.clone());
                        }
                        let label = info
                            .map(|i| format!("{} {}  ", i.id, i.title))
                            .unwrap_or_default();
                        ui.label(RichText::new(label).strong());
                        ui.label(RichText::new(p.display().to_string()).small().color(DIM));
                    });
                }
            });
        }

        ui.add_space(8.0);
        if self.games.is_empty() {
            ui.label(
                RichText::new(
                    "No games yet. Add a disc image (ISO, RVZ, GCZ, ...) of a game you own.",
                )
                .italics(),
            );
        }
        let mut action: Option<(String, &str)> = None;
        for g in &self.games {
            egui::Frame::group(ui.style())
                .inner_margin(10.0)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(g.label()).size(17.0).strong().color(ACCENT));
                    });
                    let row = |ui: &mut egui::Ui, name: &str, ok: bool, text: String| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(if ok { "✔" } else { "✖" }).color(if ok {
                                OK
                            } else {
                                BAD
                            }));
                            ui.label(RichText::new(format!("{name:<10}")).monospace());
                            ui.label(RichText::new(text).small());
                        });
                    };
                    row(
                        ui,
                        "Disc",
                        g.disc.is_some(),
                        g.disc
                            .as_ref()
                            .map(|d| d.display().to_string())
                            .unwrap_or("not in library (needed to run the built game)".into()),
                    );
                    row(
                        ui,
                        "main.dol",
                        g.dol().is_file(),
                        format!("SHA-1 {}", g.dol_sha1),
                    );
                    row(
                        ui,
                        "Symbols",
                        g.symbols.is_some(),
                        if g.symbols.is_some() {
                            format!("from {}", g.symbols_from)
                        } else {
                            "none - run Decompile to generate them".into()
                        },
                    );
                    row(
                        ui,
                        "Patches",
                        !g.patches.is_empty() || g.switches.is_some(),
                        {
                            let mut t = format!("{} Dolphin file(s)", g.patches.len());
                            if g.switches.is_some() {
                                t += &format!("; switchable: {}", g.switch_names);
                            }
                            t
                        },
                    );
                    row(
                        ui,
                        "Files",
                        g.file_count > 0,
                        format!("{} extracted disc files", g.file_count),
                    );
                    ui.horizontal(|ui| {
                        if ui
                            .button(RichText::new("Port to PC").strong().color(ACCENT))
                            .on_hover_text("One step: symbols -> recompile -> build -> game-builds\\<game> folder with game.exe, Launcher.exe, settings and the disc")
                            .clicked()
                        {
                            action = Some((g.id.clone(), "port"));
                        }
                        if ui.button("Decompile").clicked() {
                            action = Some((g.id.clone(), "dec"));
                        }
                        if ui.button("Recompile").clicked() {
                            action = Some((g.id.clone(), "rec"));
                        }
                        if let Some((repo, _)) = library::online_source(&g.id) {
                        if ui
                            .button("Get symbols online")
                            .on_hover_text(format!(
                                "Download function/variable names from the public decomp project github.com/{repo} (checked against this disc first)"
                            ))
                            .clicked()
                        {
                            action = Some((g.id.clone(), "online"));
                        }
                    }
                    if ui.button("Search for symbols/patches again").clicked() {
                            action = Some((g.id.clone(), "rescan"));
                        }
                        if ui.button("Open folder").clicked() {
                            open_path(&g.dir);
                        }
                        if ui.button(RichText::new("Remove").color(BAD)).clicked() {
                            action = Some((g.id.clone(), "remove"));
                        }
                    });
                });
        }
        if let Some((id, what)) = action {
            match what {
                "dec" => {
                    self.dec.game = id;
                    self.page = Page::Decompile;
                }
                "rec" => {
                    self.select_rec_game(&id);
                    self.page = Page::Recompile;
                }
                "port" => self.port(&ctx, id),
                "online" => {
                    let g = self.game(&id).cloned().unwrap();
                    self.start(&ctx, &format!("Get symbols for {id}"), move |c| {
                        library::fetch_online_symbols(c, &g)
                    });
                }
                "rescan" => {
                    let search = self.settings.search_paths();
                    let root = self.root.clone();
                    let mut g = self.game(&id).cloned().unwrap();
                    g.symbols_from.clear();
                    self.start(&ctx, &format!("Search assets for {id}"), move |c| {
                        library::gather_assets(c, &root, &mut g, &search)?;
                        Ok(format!("{} updated", g.id))
                    });
                }
                "remove" => {
                    let g = self.game(&id).cloned().unwrap();
                    let yes = rfd::MessageDialog::new()
                        .set_title("Remove game")
                        .set_description(format!(
                            "Delete {} from the library?\n\nThis permanently deletes {}\n(the copied disc and extracted files). Your original disc image is not touched.",
                            g.label(),
                            g.dir.display()
                        ))
                        .set_buttons(rfd::MessageButtons::YesNo)
                        .show()
                        == rfd::MessageDialogResult::Yes;
                    if yes {
                        let _ = std::fs::remove_dir_all(&g.dir);
                        self.games = library::scan(&self.root);
                    }
                }
                _ => {}
            }
        }

        ui.add_space(8.0);
        egui::CollapsingHeader::new(
            "Search folders (for disc images, decomp symbols and Dolphin patches)",
        )
        .show(ui, |ui| {
            let mut remove = None;
            for (i, d) in self.settings.search_dirs.iter().enumerate() {
                ui.horizontal(|ui| {
                    if ui.small_button("✖").clicked() {
                        remove = Some(i);
                    }
                    ui.label(RichText::new(d).monospace());
                });
            }
            if let Some(i) = remove {
                self.settings.search_dirs.remove(i);
                self.settings.save(&self.root);
            }
            ui.horizontal(|ui| {
                if ui.button("Add folder...").clicked() {
                    if let Some(p) = rfd::FileDialog::new().pick_folder_safe() {
                        self.settings.search_dirs.push(p.display().to_string());
                        self.settings.save(&self.root);
                    }
                }
            });
        });
    }

    // ---------------------------------------------------- input selectors --

    /// Game picker shared by Decompile and Recompile. Returns true if changed.
    fn pick_input(ui: &mut egui::Ui, id: &str, pick: &mut Pick, games: &[Game]) -> bool {
        let mut changed = false;
        ui.horizontal(|ui| {
            let current = games
                .iter()
                .find(|g| g.id == pick.game)
                .map(|g| g.label())
                .unwrap_or_else(|| "Other DOL file...".into());
            egui::ComboBox::from_id_salt(id)
                .width(380.0)
                .selected_text(current)
                .show_ui(ui, |ui| {
                    for g in games {
                        changed |= ui
                            .selectable_value(&mut pick.game, g.id.clone(), g.label())
                            .changed();
                    }
                    changed |= ui
                        .selectable_value(&mut pick.game, String::new(), "Other DOL file...")
                        .changed();
                });
        });
        if pick.game.is_empty() {
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut pick.file)
                        .hint_text("path to main.dol")
                        .desired_width(380.0),
                );
                if ui.button("Browse...").clicked() {
                    if let Some(p) = rfd::FileDialog::new()
                        .add_filter("GameCube executable", &["dol"])
                        .pick_file_safe()
                    {
                        pick.file = p.display().to_string();
                        changed = true;
                    }
                }
            });
        }
        changed
    }

    fn input_of(&self, pick: &Pick) -> Result<ops::Input, String> {
        if let Some(g) = self.game(&pick.game) {
            return Ok(ops::Input::from_game(g));
        }
        let p = PathBuf::from(pick.file.trim());
        if p.is_file() {
            Ok(ops::Input::from_dol(&p))
        } else {
            Err("Choose a game from the library or a main.dol file.".into())
        }
    }

    fn folder_row(ui: &mut egui::Ui, label: &str, value: &mut String) -> bool {
        let mut changed = false;
        ui.horizontal(|ui| {
            ui.label(label);
            changed |= ui
                .add(egui::TextEdit::singleline(value).desired_width(330.0))
                .changed();
            if ui.button("Browse...").clicked() {
                if let Some(p) = rfd::FileDialog::new().pick_folder_safe() {
                    *value = p.display().to_string();
                    changed = true;
                }
            }
        });
        changed
    }

    fn need(&self, ui: &mut egui::Ui, keys: &[&str]) -> bool {
        let missing: Vec<&str> = keys
            .iter()
            .filter(|k| !self.has(k))
            .map(|k| {
                tools::DEPS
                    .iter()
                    .find(|d| d.key == *k)
                    .map(|d| d.name)
                    .unwrap_or(k)
            })
            .collect();
        if missing.is_empty() {
            ui.label(RichText::new("ready").small().color(OK));
            true
        } else {
            ui.label(
                RichText::new(format!("needs {}", missing.join(" + ")))
                    .small()
                    .color(BAD),
            );
            false
        }
    }

    // ----------------------------------------------------------- Decompile --

    fn page_decompile(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.heading("Decompile");
        ui.label(RichText::new("Turns a game's executable back into readable code: assembly with names (decomp-toolkit) and C pseudocode (Ghidra). The symbols it finds also make recompiling better.").color(DIM));
        ui.add_space(6.0);
        ui.strong("Input");
        Self::pick_input(ui, "dec_in", &mut self.dec, &self.games);
        ui.add_space(4.0);
        ui.strong("Output");
        if Self::folder_row(ui, "Folder", &mut self.settings.dec_out) {
            self.settings.save(&self.root);
        }
        ui.add_space(4.0);
        ui.strong("What to produce");
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.dec_asm, "Assembly + symbols (decomp-toolkit)");
            self.need(ui, &["dtk"]);
        });
        ui.horizontal(|ui| {
            ui.checkbox(
                &mut self.dec_c,
                "C code for every function (Ghidra, 10+ minutes)",
            );
            self.need(ui, &["ghidra", "jdk"]);
        });
        ui.checkbox(
            &mut self.dec_feed,
            "Use the generated symbols for recompiling (if the game has none yet)",
        );
        ui.add_space(8.0);
        let run = ui.add_sized(
            [180.0, 36.0],
            egui::Button::new(RichText::new("Decompile").size(18.0).strong()),
        );
        if run.clicked() {
            match self.input_of(&self.dec) {
                Ok(input) => {
                    let out = PathBuf::from(self.settings.dec_out.trim());
                    self.last_output = Some(out.join(format!("{}-decomp", input.id)));
                    let root = self.root.clone();
                    let o = ops::DecompileOptions {
                        asm: self.dec_asm,
                        c: self.dec_c,
                        feed_library: self.dec_feed,
                    };
                    self.start(&ctx, &format!("Decompile {}", input.id), move |c| {
                        ops::decompile(c, &root, &input, &out, &o)
                    });
                }
                Err(e) => self.error(&e),
            }
        }
        self.output_link(ui, "-decomp");
    }

    fn output_link(&self, ui: &mut egui::Ui, suffix: &str) {
        if let Some(p) = &self.last_output {
            if p.to_string_lossy().ends_with(suffix) && p.exists() {
                ui.horizontal(|ui| {
                    ui.label("Output:");
                    if ui.link(p.display().to_string()).clicked() {
                        open_path(p);
                    }
                });
            }
        }
    }

    fn error(&self, e: &str) {
        rfd::MessageDialog::new()
            .set_title("GCRecomp Studio")
            .set_level(rfd::MessageLevel::Warning)
            .set_description(e)
            .show();
    }

    // ----------------------------------------------------------- Recompile --

    fn page_recompile(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.heading("Recompile");
        ui.label(RichText::new("Translates the game's PowerPC code into Rust and, if you like, builds it into a native Windows game (game.exe) with the GCRecomp runtime.").color(DIM));
        ui.add_space(6.0);
        ui.strong("Input");
        if Self::pick_input(ui, "rec_in", &mut self.rec, &self.games) {
            let id = self.rec.game.clone();
            self.select_rec_game(&id);
        }
        ui.horizontal(|ui| {
            ui.label("Recompiler");
            egui::ComboBox::from_id_salt("rec_engine")
                .selected_text(self.rec_engine.label())
                .width(300.0)
                .show_ui(ui, |ui| {
                    for e in [nwii::Engine::GcRecomp, nwii::Engine::NWiiRecomp] {
                        ui.selectable_value(&mut self.rec_engine, e, e.label());
                    }
                });
        });
        if self.rec_engine == nwii::Engine::NWiiRecomp {
            return self.page_recompile_nwii(ui);
        }
        ui.horizontal(|ui| {
            ui.label("Symbols");
            ui.add(
                egui::TextEdit::singleline(&mut self.rec_symbols)
                    .hint_text("symbols.txt (optional, from Decompile or a decomp project)")
                    .desired_width(330.0),
            );
            if ui.button("Browse...").clicked() {
                if let Some(p) = rfd::FileDialog::new()
                    .add_filter("symbols", &["txt"])
                    .pick_file_safe()
                {
                    self.rec_symbols = p.display().to_string();
                }
            }
        });
        ui.horizontal(|ui| {
            ui.label("Patches");
            ui.add(
                egui::TextEdit::singleline(&mut self.rec_switches)
                    .hint_text("*-switches.ini (optional): codes the built game can turn on/off")
                    .desired_width(330.0),
            );
            if ui.button("Browse...").clicked() {
                if let Some(p) = rfd::FileDialog::new()
                    .add_filter("patch INI", &["ini"])
                    .pick_file_safe()
                {
                    self.rec_switch_names = library::switch_names(&p);
                    self.rec_switches = p.display().to_string();
                }
            }
        });
        if !self.rec_switches.trim().is_empty() {
            ui.horizontal(|ui| {
                ui.label("Codes");
                ui.add(egui::TextEdit::singleline(&mut self.rec_switch_names).desired_width(330.0));
            });
        }
        ui.add_space(4.0);
        ui.strong("Output");
        if Self::folder_row(ui, "Folder", &mut self.settings.rec_out) {
            self.settings.save(&self.root);
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.rec_build, "Build native executable (game.exe)");
            self.need(ui, &["rust", "msvc"]);
        });
        let game = self.game(&self.rec.game).cloned();
        if self.rec_build {
            ui.indent("build", |ui| {
                let has_disc = game.as_ref().and_then(|g| g.disc.as_ref()).is_some();
                ui.add_enabled(has_disc, egui::Checkbox::new(&mut self.rec_disc, "Put the disc image next to game.exe (ready to play)"));
                {
                    ui.label(RichText::new("Built with the generic GameCube runtime: OS threads/alarms/interrupts, VI, GX (wgpu), PAD/SI, DVD (any disc format), CARD (.gci/.raw saves), AX/AI/DSP audio, ARAM. The studio writes game.ini, input.ini, the save folder and the texture-pack folder for this game.").small().color(DIM));
                    egui::CollapsingHeader::new("Game settings (game.ini)").default_open(true).show(ui, |ui| {
                        egui::Grid::new("player").num_columns(2).show(ui, |ui| {
                            ui.label("Resolution");
                            egui::ComboBox::from_id_salt("res")
                                .selected_text(self.player.resolution.clone())
                                .show_ui(ui, |ui| {
                                    for r in ["640x480", "1280x960", "1440x1080", "1920x1080", "2560x1440", "3840x2160"] {
                                        ui.selectable_value(&mut self.player.resolution, r.to_string(), r);
                                    }
                                });
                            ui.end_row();
                            ui.label("Graphics API");
                            egui::ComboBox::from_id_salt("backend")
                                .selected_text(self.player.backend.clone())
                                .show_ui(ui, |ui| {
                                    for (v, l) in [("auto", "auto"), ("dx12", "Direct3D 12"), ("vulkan", "Vulkan"), ("gl", "OpenGL")] {
                                        ui.selectable_value(&mut self.player.backend, v.to_string(), l);
                                    }
                                });
                            ui.end_row();
                            ui.label("Anti-aliasing");
                            egui::ComboBox::from_id_salt("msaa")
                                .selected_text(if self.player.msaa <= 1 { "off".to_string() } else { format!("{}x", self.player.msaa) })
                                .show_ui(ui, |ui| {
                                    for n in [1u32, 2, 4, 8] {
                                        ui.selectable_value(&mut self.player.msaa, n, if n == 1 { "off".to_string() } else { format!("{n}x") });
                                    }
                                });
                            ui.end_row();
                            ui.label("Display");
                            ui.horizontal(|ui| {
                                ui.checkbox(&mut self.player.fullscreen, "Fullscreen");
                                ui.checkbox(&mut self.player.widescreen, "16:9 widescreen");
                            });
                            ui.end_row();
                            if !self.rec_switch_names.trim().is_empty() {
                                ui.label("Patches on");
                                ui.add(egui::TextEdit::singleline(&mut self.player.enable_patches)
                                    .hint_text(self.rec_switch_names.clone())
                                    .desired_width(300.0));
                                ui.end_row();
                            }
                        });
                        ui.label(RichText::new("Players can change all of this later in game.ini / input.ini next to game.exe.").small().color(DIM));
                    });
                }
                ui.label(RichText::new("The first build downloads Rust libraries and takes 15-30 minutes; later builds are faster.").small().color(DIM));
                egui::CollapsingHeader::new("Advanced").show(ui, |ui| {
                    if Self::folder_row(ui, "Recompiler source", &mut self.settings.source_dir) {
                        self.settings.save(&self.root);
                    }
                    ui.label(RichText::new("Empty = the copy built into the studio (unpacked to the source folder next to it).").small().color(DIM));
                });
            });
        }
        ui.add_space(8.0);
        let run = ui.add_sized(
            [180.0, 36.0],
            egui::Button::new(RichText::new("Recompile").size(18.0).strong()),
        );
        if run.clicked() {
            match self.input_of(&self.rec) {
                Ok(input) => {
                    let opt_path = |s: &str| {
                        Some(PathBuf::from(s.trim()))
                            .filter(|p| !s.trim().is_empty() && p.is_file())
                    };
                    if !self.rec_symbols.trim().is_empty() && opt_path(&self.rec_symbols).is_none()
                    {
                        return self.error("The symbols file doesn't exist.");
                    }
                    let o = ops::RecompileOptions {
                        player: self.player.clone(),
                        symbols: opt_path(&self.rec_symbols),
                        switches: opt_path(&self.rec_switches),
                        switch_names: self.rec_switch_names.clone(),
                        build: self.rec_build,
                        source_dir: self.settings.source_dir.clone(),
                        package_disc: game.and_then(|g| g.disc).filter(|_| self.rec_disc),
                    };
                    let out = PathBuf::from(self.settings.rec_out.trim());
                    self.last_output = Some(out.join(format!("{}-recompiled", input.id)));
                    let root = self.root.clone();
                    self.start(&ctx, &format!("Recompile {}", input.id), move |c| {
                        ops::recompile(c, &root, &input, &out, &o)
                    });
                }
                Err(e) => self.error(&e),
            }
        }
        self.output_link(ui, "-recompiled");
        let builds = self.root.join("game-builds");
        if builds.is_dir() {
            ui.horizontal(|ui| {
                ui.label("Playable games (one folder each):");
                if ui.link(builds.display().to_string()).clicked() {
                    open_path(&builds);
                }
            });
        }
    }

    /// The Recompile page with NWiiRecomp picked (see nwii.rs).
    fn page_recompile_nwii(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.label(RichText::new("NWiiRecomp translates the DOL into C++ and exports a CMake project with its own HLE runtime (SDL2 + OpenGL). It is a separate project; the studio downloads and builds it into the tools folder.").small().color(DIM));
        ui.label(RichText::new(nwii::CREDIT).small().color(DIM));
        let ready = nwii::recompiler(&self.root);
        ui.horizontal(|ui| {
            match &ready {
                Some(p) => {
                    ui.label(RichText::new("ready").small().color(OK));
                    ui.label(RichText::new(p.display().to_string()).small().color(DIM));
                }
                None => {
                    ui.label(RichText::new("not set up").small().color(BAD));
                }
            }
            let label = if ready.is_some() { "Rebuild NWiiRecomp" } else { "Set up NWiiRecomp (~200 MB download)" };
            if ui
                .button(label)
                .on_hover_text("git clone github.com/BlackLineInteractive/NWiiRecomp into tools\\nwiirecomp, then build it with Visual Studio (CMake downloads SDL2, tomlplusplus and glad once)")
                .clicked()
            {
                let root = self.root.clone();
                self.start(&ctx, "Set up NWiiRecomp", move |c| nwii::setup(c, &root));
            }
        });
        ui.horizontal(|ui| {
            ui.label("Symbols");
            ui.add(
                egui::TextEdit::singleline(&mut self.rec_symbols)
                    .hint_text("symbols.txt (optional; converted to NWiiRecomp's CSV)")
                    .desired_width(330.0),
            );
            if ui.button("Browse...").clicked() {
                if let Some(p) = rfd::FileDialog::new()
                    .add_filter("symbols", &["txt"])
                    .pick_file_safe()
                {
                    self.rec_symbols = p.display().to_string();
                }
            }
        });
        ui.add_space(4.0);
        ui.strong("Output");
        if Self::folder_row(ui, "Folder", &mut self.settings.rec_out) {
            self.settings.save(&self.root);
        }
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.nwii_build, "Build the exported C++ project (CMake + MSVC)");
            self.need(ui, &["msvc"]);
        });
        if let Some(g) = self.game(&self.rec.game) {
            let dir = nwii::out_dir(Path::new(self.settings.rec_out.trim()), &g.id);
            let seen = std::fs::read_to_string(dir.join("rels-seen.txt")).unwrap_or_default();
            let n = nwiirel::parse_seen(&seen).len();
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!(
                    "REL modules captured so far: {n}. Each run of the NWiiRecomp build saves the modules the game links; recompile afterwards to recompile them ahead of time."
                )).small().color(DIM));
            });
            let bat = dir.join("run.bat");
            let exe = dir.join("build/Release").join(format!("{}.exe", nwii::project_name(&g.id)));
            if bat.is_file() && exe.is_file() && ui.button("Play the NWiiRecomp build").clicked() {
                let mut c = Command::new("cmd");
                c.arg("/c").arg("start").arg("").arg(&bat).current_dir(&dir);
                let _ = c.spawn();
            }
        }
        ui.add_space(8.0);
        let run = ui.add_enabled(
            ready.is_some(),
            egui::Button::new(RichText::new("Recompile").size(18.0).strong()).min_size(egui::vec2(180.0, 36.0)),
        );
        if run.clicked() {
            match self.input_of(&self.rec) {
                Ok(input) => {
                    let sym = PathBuf::from(self.rec_symbols.trim());
                    let symbols = if self.rec_symbols.trim().is_empty() {
                        None
                    } else if sym.is_file() {
                        Some(sym)
                    } else {
                        return self.error("The symbols file doesn't exist.");
                    };
                    let out = PathBuf::from(self.settings.rec_out.trim());
                    self.last_output = Some(nwii::out_dir(&out, &input.id));
                    let (root, build) = (self.root.clone(), self.nwii_build);
                    self.start(&ctx, &format!("NWiiRecomp {}", input.id), move |c| {
                        nwii::recompile(c, &root, &input, &out, symbols.as_deref(), build)
                    });
                }
                Err(e) => self.error(&e),
            }
        }
        self.output_link(ui, "-nwiirecomp");
    }

    // -------------------------------------------------------- Dependencies --

    fn page_deps(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.heading("Dependencies");
        ui.label(RichText::new("External tools the decompiler and recompiler use. Downloads go into the tools folder next to the studio; nothing is installed system-wide. Tools you already have are used as they are.").color(DIM));
        ui.horizontal(|ui| {
            let missing: Vec<usize> = (0..tools::DEPS.len())
                .filter(|&i| {
                    self.deps[i].is_none()
                        && matches!(
                            tools::DEPS[i].get,
                            tools::Get::Exe { .. }
                                | tools::Get::Zip { .. }
                                | tools::Get::GithubZip { .. }
                                | tools::Get::Rustup
                        )
                })
                .collect();
            let label = if missing.is_empty() {
                "Everything downloadable is here".to_string()
            } else {
                format!("Download all missing ({})", missing.len())
            };
            if ui
                .add_enabled(
                    !missing.is_empty(),
                    egui::Button::new(RichText::new(label).strong()),
                )
                .clicked()
            {
                let root = self.root.clone();
                self.start(&ctx, "Download dependencies", move |c| {
                    let mut done = Vec::new();
                    let mut failed = Vec::new();
                    for i in missing {
                        let d = &tools::DEPS[i];
                        c.check()?;
                        match tools::install(c, &root, d) {
                            Ok(m) => {
                                c.log(m);
                                done.push(d.name);
                            }
                            Err(e) if e == "Cancelled" => return Err(e),
                            Err(e) => {
                                c.log(format!("{}: {e}", d.name));
                                failed.push(d.name);
                            }
                        }
                    }
                    if failed.is_empty() {
                        Ok(format!("installed {}", done.join(", ")))
                    } else {
                        Err(format!("couldn't install {}", failed.join(", ")))
                    }
                });
            }
            if ui.button("Re-check").clicked() {
                self.refresh_deps();
            }
            if ui.button("Open DEPENDENCIES.txt").clicked() {
                let p = self.root.join("DEPENDENCIES.txt");
                let _ = std::fs::write(&p, tools::dependencies_txt());
                let _ = Command::new("notepad").arg(&p).spawn();
            }
            if ui.button("Open tools folder").clicked() {
                let _ = std::fs::create_dir_all(tools::tools_dir(&self.root));
                open_path(&tools::tools_dir(&self.root));
            }
        });
        ui.add_space(6.0);
        let mut install = None;
        egui::Grid::new("deps")
            .striped(true)
            .num_columns(5)
            .spacing([14.0, 8.0])
            .show(ui, |ui| {
                for h in ["Tool", "Version", "Needed for", "Status", ""] {
                    ui.label(RichText::new(h).strong());
                }
                ui.end_row();
                for (i, d) in tools::DEPS.iter().enumerate() {
                    ui.label(RichText::new(d.name).strong())
                        .on_hover_text(d.purpose);
                    ui.label(d.version);
                    ui.label(d.need.label());
                    match &self.deps[i] {
                        Some(p) => ui
                            .label(RichText::new("✔ found").color(OK))
                            .on_hover_text(p.display().to_string()),
                        None => ui.label(RichText::new("✖ missing").color(
                            if d.need == tools::Need::Optional {
                                DIM
                            } else {
                                BAD
                            },
                        )),
                    };
                    let text = match (&d.get, self.deps[i].is_some()) {
                        (tools::Get::Installer { .. }, false) => {
                            format!("Get installer ({})", d.size)
                        }
                        (tools::Get::Installer { .. }, true) => "Modify...".to_string(),
                        (_, false) => format!("Download ({})", d.size),
                        (_, true) => "Re-download".to_string(),
                    };
                    let show =
                        !(matches!(d.get, tools::Get::Installer { .. }) && self.deps[i].is_some());
                    if show && ui.small_button(text).clicked() {
                        install = Some(i);
                    }
                    if !show {
                        ui.label("");
                    }
                    ui.end_row();
                }
            });
        if let Some(i) = install {
            let root = self.root.clone();
            let d = &tools::DEPS[i];
            self.start(&ctx, &format!("Get {}", d.name), move |c| {
                tools::install(c, &root, &tools::DEPS[i])
            });
        }
        ui.add_space(8.0);
        ui.label(RichText::new("Hover a tool's name to see what it is for. Everything that cannot be downloaded here (your game disc, Visual Studio's C++ tools, optional extras) is listed with versions and websites in DEPENDENCIES.txt.").small().color(DIM));
    }

    // ------------------------------------------------------------------ log --

    fn log_panel(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("log")
            .resizable(true)
            .default_height(190.0)
            .min_height(90.0)
            .show(ctx, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if self.job.running() {
                        ui.spinner();
                        ui.strong(self.job.title());
                        if ui.button("Cancel").clicked() {
                            // A native build can be silent for half an hour; make
                            // sure Cancel is meant (the work done so far is kept).
                            let sure = rfd::MessageDialog::new()
                                .set_title("Cancel?")
                                .set_description(format!(
                                    "Stop \"{}\"?\n\nLong steps (building a game takes 15-40 minutes) print nothing for a while; that is normal. \
                                     What is already built is kept: running it again continues from there.",
                                    self.job.title()
                                ))
                                .set_buttons(rfd::MessageButtons::YesNo)
                                .show();
                            if sure == rfd::MessageDialogResult::Yes {
                                self.job.request_cancel();
                            }
                        }
                    } else {
                        match self.job.result() {
                            Some(Ok(m)) => ui.label(RichText::new(format!("✔ {m}")).color(OK)),
                            Some(Err(e)) => ui.label(RichText::new(format!("✖ {e}")).color(BAD)),
                            None => ui.label(RichText::new("Ready").color(DIM)),
                        };
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Clear log").clicked() {
                            self.job.clear_log();
                        }
                        if ui.small_button("Copy log").clicked() {
                            let text = self.job.with_log(|l| l.join("\n"));
                            ui.ctx().copy_text(text);
                        }
                    });
                });
                if let Some((f, what)) = self.job.get_progress() {
                    ui.add(egui::ProgressBar::new(f).text(what).show_percentage());
                }
                egui::ScrollArea::vertical()
                    .stick_to_bottom(true)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        self.job.with_log(|lines| {
                            let start = lines.len().saturating_sub(3000);
                            for l in &lines[start..] {
                                let color = if l.starts_with("FAILED")
                                    || l.contains("error")
                                    || l.contains("ERROR")
                                {
                                    BAD
                                } else if l.starts_with("====") || l.starts_with("Done:") {
                                    ACCENT
                                } else {
                                    Color32::from_gray(200)
                                };
                                ui.label(RichText::new(l).monospace().size(11.5).color(color));
                            }
                        });
                    });
            });
    }
}

/// File dialogs block the window while open. Double-clicking a file closes
/// the dialog on the second press, and that click's release then lands on the
/// studio window: egui took it for a click on whatever button was under the
/// pointer (often the one that opened the dialog, so it opened again). After a
/// dialog closes, releases are ignored until a press happens in the studio.
static AFTER_DIALOG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

trait PickSafe {
    fn pick_file_safe(self) -> Option<PathBuf>;
    fn pick_folder_safe(self) -> Option<PathBuf>;
}

impl PickSafe for rfd::FileDialog {
    fn pick_file_safe(self) -> Option<PathBuf> {
        let r = self.pick_file();
        AFTER_DIALOG.store(true, std::sync::atomic::Ordering::Relaxed);
        r
    }
    fn pick_folder_safe(self) -> Option<PathBuf> {
        let r = self.pick_folder();
        AFTER_DIALOG.store(true, std::sync::atomic::Ordering::Relaxed);
        r
    }
}

/// Drop pointer releases that have no press in the studio (see AFTER_DIALOG).
fn drop_stray_releases(events: &mut Vec<egui::Event>) {
    use std::sync::atomic::Ordering;
    if !AFTER_DIALOG.load(Ordering::Relaxed) {
        return;
    }
    let mut waiting = true;
    events.retain(|e| match e {
        egui::Event::PointerButton { pressed: true, .. } => {
            waiting = false;
            true
        }
        egui::Event::PointerButton { pressed: false, .. } => !waiting,
        _ => true,
    });
    if !waiting {
        AFTER_DIALOG.store(false, Ordering::Relaxed);
    }
}

impl eframe::App for App {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        drop_stray_releases(&mut raw_input.events);
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.job.take_finished() {
            self.games = library::scan(&self.root);
            self.refresh_deps();
            let id = self.rec.game.clone();
            if !id.is_empty() {
                self.select_rec_game(&id);
            }
            if self.dbg.reload_after_job {
                self.dbg.reload_after_job = false;
                if let Some(a) = self.dbg.analysis.as_mut() {
                    a.reload_run();
                }
                self.fx.rows = None;
                if self.fx.retest_after_job {
                    self.fx.retest_after_job = false;
                    if let (Some(addr), Some(a)) = (self.fx.selected, &self.dbg.analysis) {
                        self.fx.report = Some(functions_ui::test_or_error(a, addr));
                    }
                } else {
                    self.dbg.view = DebugView::Issues;
                }
            }
            if self.dbg.tools.reload_after_job {
                self.dbg.tools.reload_after_job = false;
                self.dbg.tools.run = None;
                self.dbg.view = DebugView::Tools;
            }
            if self.fx.reload_symbols {
                self.fx.reload_symbols = false;
                if let Some(paths) = self.dbg.analysis.as_ref().map(|a| a.paths.clone()) {
                    self.dbg.analysis = Some(debug::Analysis::load(paths, &ops::runtime_hooks()));
                    self.fx.rows = None;
                }
            }
            if self.fx.reload_progress {
                self.fx.reload_progress = false;
                if let Some(a) = &self.dbg.analysis {
                    self.fx.progress = a.load_progress();
                }
            }
            if self.dec.game.is_empty() && self.dec.file.is_empty() {
                if let Some(g) = self.games.first() {
                    self.dec.game = g.id.clone();
                }
            }
        }
        egui::SidePanel::left("nav")
            .exact_width(170.0)
            .show(ctx, |ui| {
                ui.add_space(10.0);
                ui.label(RichText::new("GCRecomp").size(22.0).strong().color(ACCENT));
                ui.label(RichText::new("Studio").size(15.0).color(DIM));
                ui.add_space(14.0);
                for (p, name, hint) in [
                    (Page::Library, "Library", "Your games and their assets"),
                    (Page::Decompile, "Decompile", "DOL -> assembly / C"),
                    (Page::Recompile, "Recompile", "DOL -> Rust -> .exe"),
                    (Page::Functions, "Functions", "Found / unfound / unmatched, search, test"),
                    (Page::Modules, "Modules", "REL modules: name their functions from main.dol and each other"),
                    (Page::Debug, "Debug", "Functions, issues, test runs"),
                    (Page::Commands, "Commands", "Every command, and a prompt to run them"),
                    (Page::Dependencies, "Dependencies", "Tools and downloads"),
                ] {
                    let sel = self.page == p;
                    let b = ui.add_sized(
                        [150.0, 40.0],
                        egui::Button::selectable(sel, RichText::new(name).size(16.0)),
                    );
                    if b.on_hover_text(hint).clicked() {
                        self.page = p;
                        if p == Page::Dependencies {
                            self.refresh_deps();
                        }
                    }
                }
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(format!("{} game(s) in library", self.games.len()))
                            .small()
                            .color(DIM),
                    );
                });
            });
        self.log_panel(ctx);
        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add_space(4.0);
                    match self.page {
                        Page::Library => self.page_library(ui),
                        Page::Decompile => self.page_decompile(ui),
                        Page::Recompile => self.page_recompile(ui),
                        Page::Functions => self.page_functions(ui),
                        Page::Modules => self.page_modules(ui),
                        Page::Debug => self.page_debug(ui),
                        Page::Commands => self.page_commands(ui),
                        Page::Dependencies => self.page_deps(ui),
                    }
                });
        });
    }
}

/// Scripted use without the window (also what the tests drive):
///   --cli import <disc|dol>          --cli decompile <ID|dol> <out> [asm] [c]
///   --cli recompile <ID|dol> <out> [build]   --cli get <tool key>   --cli deps
fn cli(args: &[String]) -> i32 {
    let root = studio_root();
    let settings = Settings::load(&root);
    // --cli debug ...: JSON for scripts and AI agents (see AI-DEBUGGING.md).
    if args.first().map(String::as_str) == Some("debug") {
        return debug::cli(
            &root,
            Path::new(settings.rec_out.trim()),
            Path::new(settings.dec_out.trim()),
            &args[1..],
        );
    }
    let job = Ctx::default();
    job.echo();
    let arg = |i: usize| args.get(i).cloned().unwrap_or_default();
    let flag = |f: &str| args.iter().any(|a| a == f);
    let input = |s: &str| -> Result<ops::Input, String> {
        match library::scan(&root).into_iter().find(|g| g.id == s) {
            Some(g) => Ok(ops::Input::from_game(&g)),
            None if Path::new(s).is_file() => Ok(ops::Input::from_dol(Path::new(s))),
            None => Err(format!("{s}: not a library game or a file")),
        }
    };
    if args.first().map(String::as_str) == Some("help") {
        print!("{}", if flag("md") { commands::markdown() } else { commands::help_text() });
        return 0;
    }
    let r = match arg(0).as_str() {
        // --cli disc extract <image> <folder> | disc toiso <image> <out.iso>:
        // any disc format, built in (no Dolphin / decomp-toolkit).
        "disc" => {
            let (src, dst) = (PathBuf::from(arg(2)), PathBuf::from(arg(3)));
            match arg(1).as_str() {
                "extract" => disc::extract_any(&job, &src, &dst, !flag("nofiles"))
                    .map(|i| format!("{} - {} extracted to {}", i.id, i.title, dst.display())),
                "toiso" => disc::to_iso(&job, &src, &dst)
                    .map(|i| format!("{} - {} written to {}", i.id, i.title, dst.display())),
                o => Err(format!("disc {o}: extract <image> <folder> [nofiles] | toiso <image> <out.iso>")),
            }
        }
        "import" => library::import(
            &job,
            &root,
            Path::new(&arg(1)),
            &library::ImportOptions {
                copy_disc: !flag("nocopy"),
                extract_files: !flag("nofiles"),
            },
            &settings.search_paths(),
        ),
        "decompile" => input(&arg(1)).and_then(|i| {
            let o = ops::DecompileOptions {
                asm: flag("asm"),
                c: flag("c"),
                feed_library: true,
            };
            ops::decompile(&job, &root, &i, Path::new(&arg(2)), &o)
        }),
        "recompile" => input(&arg(1)).and_then(|i| {
            let g = i.game.clone();
            let o = ops::RecompileOptions {
                player: ops::PlayerConfig {
                    widescreen: flag("widescreen"),
                    ..Default::default()
                },
                symbols: i.symbols.clone(),
                switches: g.as_ref().and_then(|g| g.switches.clone()),
                switch_names: g
                    .as_ref()
                    .map(|g| g.switch_names.clone())
                    .unwrap_or_default(),
                build: flag("build"),
                source_dir: settings.source_dir.clone(),
                package_disc: g.and_then(|g| g.disc).filter(|_| flag("disc")),
            };
            ops::recompile(&job, &root, &i, Path::new(&arg(2)), &o)
        }),
        // --cli nwiirecomp <ID|dol> <out> [build] | --cli nwiirecomp setup
        "nwiirecomp" if arg(1) == "setup" => nwii::setup(&job, &root),
        "nwiirecomp" => input(&arg(1)).and_then(|i| {
            let sym = i.symbols.clone();
            nwii::recompile(&job, &root, &i, Path::new(&arg(2)), sym.as_deref(), flag("build"))
        }),
        // --cli report <ID|dol> <out>: SDK report of an existing recompile.
        "report" => input(&arg(1)).and_then(|i| {
            let lib = Path::new(&arg(2))
                .join(format!("{}-recompiled", i.id))
                .join("rust/src/lib.rs");
            let code = std::fs::read_to_string(&lib).map_err(|e| format!("{}: {e}", lib.display()))?;
            let r = ops::sdk_report(&i, &code);
            println!("{r}");
            Ok(String::new())
        }),
        // --cli mapsyms <ID>: take function names from linker maps on the disc.
        "mapsyms" => match library::scan(&root).into_iter().find(|g| g.id == arg(1)) {
            Some(mut g) => library::apply_disc_map(&job, &mut g)
                .map(|n| format!("{}: {n} names from disc maps", g.id)),
            None => Err(format!("{} is not in the library", arg(1))),
        },
        "symbols" => match library::scan(&root).into_iter().find(|g| g.id == arg(1)) {
            Some(g) => library::fetch_online_symbols(&job, &g),
            None => Err(format!("{} is not in the library", arg(1))),
        },
        "get" => match tools::DEPS.iter().find(|d| d.key == arg(1)) {
            Some(d) => tools::install(&job, &root, d),
            None => Err(format!("unknown tool {}", arg(1))),
        },
        // --cli port <disc|dol|ID> [out]: everything, ending in <studio>\game-builds\<Title> (<ID>).
        "port" => {
            let out = args
                .get(2)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(&settings.rec_out));
            ops::port(
                &job,
                &root,
                &arg(1),
                &out,
                &settings.search_paths(),
                ops::PlayerConfig {
                    widescreen: flag("widescreen"),
                    ..Default::default()
                },
                &settings.source_dir,
            )
        }
        // --cli index: list every game ID the shared data tree has symbols for.
        "index" => gcdata::write_index(&root),
        "deps" => {
            println!("gcdata   {}", gcdata::dir(&root).display());
            for d in tools::DEPS {
                let s = tools::find(&root, d.key).map(|p| p.display().to_string());
                println!("{:8} {}", d.key, s.unwrap_or("missing".into()));
            }
            Ok(String::new())
        }
        _ => Err("unknown command; --cli help lists them all".into()),
    };
    match r {
        Ok(m) => {
            println!("OK: {m}");
            0
        }
        Err(e) => {
            println!("FAILED: {e}");
            1
        }
    }
}

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().collect();
    if args.len() == 4 && args[1] == "--recompile" {
        std::process::exit(ops::recompile_child(&args[2], &args[3]));
    }
    if args.get(1).map(String::as_str) == Some("--cli") {
        std::process::exit(cli(&args[2..]));
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("GCRecomp Studio")
            .with_inner_size([1000.0, 660.0])
            .with_min_inner_size([760.0, 480.0]),
        centered: true,
        ..Default::default()
    };
    eframe::run_native(
        "GCRecomp Studio",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
}

#[cfg(test)]
mod dialog_tests {
    use super::*;
    use std::sync::atomic::Ordering;

    fn button(pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos: egui::pos2(10.0, 10.0),
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        }
    }

    #[test]
    fn release_after_a_dialog_is_not_a_click() {
        // The dialog's double-click release arrives on its own: dropped.
        AFTER_DIALOG.store(true, Ordering::Relaxed);
        let mut ev = vec![egui::Event::PointerMoved(egui::pos2(10.0, 10.0)), button(false)];
        drop_stray_releases(&mut ev);
        assert_eq!(ev.len(), 1);
        assert!(AFTER_DIALOG.load(Ordering::Relaxed), "still waiting for a real press");
        // A real click afterwards goes through and ends the guard.
        let mut ev = vec![button(true), button(false)];
        drop_stray_releases(&mut ev);
        assert_eq!(ev.len(), 2);
        assert!(!AFTER_DIALOG.load(Ordering::Relaxed));
        // Normal input is untouched.
        let mut ev = vec![button(false)];
        drop_stray_releases(&mut ev);
        assert_eq!(ev.len(), 1);
    }
}
