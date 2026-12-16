//! The Functions page: every function sorted into found / unfound / unmatched,
//! search, and a per-function test with its log (analysis in debug.rs).

use crate::debug::{self, Category, Verdict};
use crate::{open_path, App, Page, PickSafe, ACCENT, BAD, DIM, OK};
use eframe::egui::{self, Color32, RichText};
use std::path::PathBuf;

const WARN: Color32 = Color32::from_rgb(235, 185, 90);

/// The Functions page's state.
pub(crate) struct FunctionsState {
    /// None = all categories.
    pub tab: Option<Category>,
    pub search: String,
    pub selected: Option<u32>,
    pub report: Option<debug::TestReport>,
    pub seconds: u32,
    pub autopress: String,
    /// Run the test again when the in-game run finishes.
    pub retest_after_job: bool,
    /// Cached rows of the loaded analysis (None = rebuild).
    pub rows: Option<Vec<debug::Row>>,
    /// Progress view instead of the list.
    pub show_progress: bool,
    pub progress: Option<debug::Progress>,
    /// Read progress.json again when the running job finishes.
    pub reload_progress: bool,
    pub unit_filter: String,
    /// Only pieces that aren't complete.
    pub unfinished_only: bool,
    /// List only this piece's functions (name, addresses).
    pub unit_only: Option<(String, std::collections::HashSet<u32>)>,
    /// Symbol matching view instead of the list.
    pub show_symbols: bool,
    /// Load the analysis again when the naming job finishes.
    pub reload_symbols: bool,
    /// Library game to take names from ("" = signature databases).
    pub sym_reference: String,
    /// Last match result (message, renames), filled by the job.
    pub sym_result: std::sync::Arc<std::sync::Mutex<Option<(String, Vec<crate::symmatch::Rename>, bool)>>>,
}

impl Default for FunctionsState {
    fn default() -> Self {
        FunctionsState {
            tab: None,
            search: String::new(),
            selected: None,
            report: None,
            seconds: 30,
            autopress: String::new(),
            retest_after_job: false,
            rows: None,
            show_progress: false,
            progress: None,
            reload_progress: false,
            unit_filter: String::new(),
            unfinished_only: false,
            unit_only: None,
            show_symbols: false,
            reload_symbols: false,
            sym_reference: String::new(),
            sym_result: Default::default(),
        }
    }
}

fn category_color(c: Category) -> Color32 {
    match c {
        Category::Found => OK,
        Category::Unfound => BAD,
        Category::Unmatched => WARN,
    }
}

fn verdict_color(v: Verdict) -> Color32 {
    match v {
        Verdict::Pass => OK,
        Verdict::Warn => WARN,
        Verdict::Fail => BAD,
    }
}

/// Test report, or a FAIL report carrying the error so the page shows it.
pub(crate) fn test_or_error(a: &debug::Analysis, addr: u32) -> debug::TestReport {
    a.test_function(&format!("0x{addr:08X}")).unwrap_or_else(|e| debug::TestReport {
        addr,
        name: format!("0x{addr:08X}"),
        verdict: Verdict::Fail,
        lines: vec![("FAIL", format!("test couldn't run: {e}"))],
        log: None,
    })
}

impl App {
    fn fx_test(&mut self, addr: u32) {
        let Some(a) = &self.dbg.analysis else { return };
        self.fx.report = Some(test_or_error(a, addr));
    }

    pub(crate) fn page_functions(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.heading("Functions");
        ui.label(RichText::new("Every function of a game: found (has code and a name), unfound (known but no working code, or called by the running game without being recompiled) and unmatched (has code but no matching symbol name). Search, then test a function to check its generated code against the original machine code, or test it in the running game. Each test writes a log.").color(DIM));
        ui.add_space(4.0);
        self.dbg_pick_game(ui, "fx_game");
        let Some(a) = &self.dbg.analysis else {
            ui.label(RichText::new("Add a game on the Library page, then recompile it.").color(DIM));
            return;
        };
        if self.fx.rows.is_none() {
            self.fx.rows = Some(a.rows());
        }
        ui.horizontal(|ui| {
            for (view, name) in [(0, "Function list"), (1, "Progress"), (2, "Symbols")] {
                let cur = if self.fx.show_symbols { 2 } else { self.fx.show_progress as i32 };
                if ui
                    .selectable_label(cur == view, RichText::new(name).size(16.0).strong())
                    .clicked()
                {
                    self.fx.show_progress = view == 1;
                    self.fx.show_symbols = view == 2;
                }
            }
        });
        ui.separator();
        if self.fx.show_symbols {
            egui::ScrollArea::vertical().id_salt("sym_page").show(ui, |ui| self.fx_symbols(ui, &ctx));
            return;
        }
        if self.fx.show_progress {
            self.fx_progress(ui, &ctx);
            return;
        }
        let Some(a) = &self.dbg.analysis else { return };
        let rows = self.fx.rows.as_ref().unwrap();

        // Category tabs with counts.
        ui.horizontal_wrapped(|ui| {
            let all = rows.len();
            if ui
                .selectable_label(self.fx.tab.is_none(), RichText::new(format!("All {all}")).size(15.0))
                .clicked()
            {
                self.fx.tab = None;
            }
            for c in Category::ALL {
                let n = rows.iter().filter(|r| r.category == c).count();
                let label = RichText::new(format!("{} {n}", match c {
                    Category::Found => "Found",
                    Category::Unfound => "Unfound",
                    Category::Unmatched => "Unmatched",
                }))
                .size(15.0)
                .color(category_color(c));
                if ui.selectable_label(self.fx.tab == Some(c), label).clicked() {
                    self.fx.tab = Some(c);
                }
            }
        });
        ui.horizontal(|ui| {
            ui.label("Search");
            ui.add(
                egui::TextEdit::singleline(&mut self.fx.search)
                    .hint_text("name, address or part of either")
                    .desired_width(260.0),
            );
            if !self.fx.search.is_empty() && ui.small_button("Clear").clicked() {
                self.fx.search.clear();
            }
            if let Some((name, _)) = &self.fx.unit_only {
                let name = name.clone();
                ui.label(RichText::new(format!("in {name}")).color(ACCENT));
                if ui.small_button("Show all").clicked() {
                    self.fx.unit_only = None;
                }
            }
        });
        let q = self.fx.search.trim().to_lowercase();
        let q_hex = q.trim_start_matches("0x").to_string();
        let list: Vec<&debug::Row> = rows
            .iter()
            .filter(|r| self.fx.tab.is_none_or(|c| r.category == c))
            .filter(|r| self.fx.unit_only.as_ref().is_none_or(|u| u.1.contains(&r.addr)))
            .filter(|r| q.is_empty() || r.name.to_lowercase().contains(&q) || (!q_hex.is_empty() && format!("{:08x}", r.addr).contains(&q_hex)))
            .collect();
        ui.label(RichText::new(format!("{} shown", list.len())).small().color(DIM));
        ui.separator();

        let mut select: Option<u32> = None;
        let mut action: Option<&str> = None;
        let have_exe = a.paths.game_exe.is_file();
        let verdicts = self.fx.progress.as_ref().map(|p| &p.verdicts);
        let pane_h = (ctx.content_rect().height() - 330.0).max(320.0);
        let list_w = (ui.available_width() * 0.45).clamp(280.0, 620.0);
        ui.horizontal_top(|ui| {
            // List.
            ui.allocate_ui_with_layout(egui::vec2(list_w, pane_h), egui::Layout::top_down(egui::Align::Min), |ui| {
            ui.set_width(list_w);
            egui::ScrollArea::vertical()
                .id_salt("fx_list")
                .max_height(pane_h)
                .auto_shrink([false, false])
                .show_rows(ui, 20.0, list.len(), |ui, range| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.spacing_mut().button_padding.y = 2.0;
                    for r in &list[range] {
                        let sel = self.fx.selected == Some(r.addr);
                        let mark = match verdicts.and_then(|v| v.get(&r.addr)) {
                            Some(Verdict::Pass) => "ok  ",
                            Some(Verdict::Warn) => "warn",
                            Some(Verdict::Fail) => "FAIL",
                            None => "    ",
                        };
                        let text = RichText::new(format!("{:08X}  {:<9} {mark} {}", r.addr, r.category.label(), r.name))
                            .monospace()
                            .size(11.5)
                            .color(category_color(r.category));
                        if ui
                            .add(egui::Button::selectable(sel, text).truncate())
                            .on_hover_text(&r.why)
                            .clicked()
                        {
                            select = Some(r.addr);
                        }
                    }
                });
            });
            ui.separator();

            // Selected function and its test.
            ui.vertical(|ui| {
            let Some(addr) = self.fx.selected else {
                ui.label(RichText::new("Pick a function to test it.").color(DIM));
                return;
            };
            let row = rows.iter().find(|r| r.addr == addr);
            let name = row.map(|r| r.name.clone()).unwrap_or_else(|| format!("0x{addr:08X}"));
            ui.label(RichText::new(&name).size(17.0).strong());
            if let Some(r) = row {
                ui.label(
                    RichText::new(format!("0x{:08X}  {}: {}", r.addr, r.category.label(), r.why))
                        .color(category_color(r.category)),
                );
                if let Some(f) = r.func.map(|i| &a.funcs[i]) {
                    ui.label(
                        RichText::new(format!(
                            "{} bytes  {}  status {}  {} Rust lines",
                            f.size,
                            if f.section.is_empty() { "-" } else { &f.section },
                            f.status.label(),
                            f.rust_lines
                        ))
                        .small()
                        .color(DIM),
                    );
                }
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui
                    .button(RichText::new("Test function").strong().color(ACCENT))
                    .on_hover_text("Checks the generated code against the original machine code: instructions decode, calls resolve to recompiled functions, branches stay in bounds, it's in the dispatcher, and what the last run saw. Instant.")
                    .clicked()
                {
                    action = Some("test");
                }
                if ui
                    .add_enabled(have_exe, egui::Button::new("Test in game"))
                    .on_hover_text("Runs game.exe watching this function: logs every call with its arguments and caller, and any crash inside it. Then tests it.")
                    .on_disabled_hover_text("Needs game.exe: Recompile with 'Build native executable'")
                    .clicked()
                {
                    action = Some("ingame");
                }
                if row.is_some_and(|r| r.func.is_some()) && ui.button("Open in Debug").clicked() {
                    action = Some("debug");
                }
            });
            ui.horizontal(|ui| {
                ui.label(RichText::new("In-game run:").small());
                ui.add(egui::DragValue::new(&mut self.fx.seconds).range(5..=3600).suffix(" s"));
                ui.add(
                    egui::TextEdit::singleline(&mut self.fx.autopress)
                        .hint_text("auto-press 600:START,900:A")
                        .desired_width(170.0),
                );
            });
            ui.separator();
            match &self.fx.report {
                Some(rep) if rep.addr == addr => {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(rep.verdict.label())
                                .size(20.0)
                                .strong()
                                .color(verdict_color(rep.verdict)),
                        );
                        let fails = rep.lines.iter().filter(|l| l.0 == "FAIL").count();
                        let warns = rep.lines.iter().filter(|l| l.0 == "WARN").count();
                        ui.label(format!("{fails} failed, {warns} warnings"));
                        if ui.small_button("Copy log").clicked() {
                            ui.ctx().copy_text(rep.text());
                        }
                        if let Some(p) = &rep.log {
                            if ui.small_button("Open log file").on_hover_text(p.display().to_string()).clicked() {
                                open_path(p);
                            }
                        }
                    });
                    egui::ScrollArea::both()
                        .id_salt("fx_log")
                        .max_height(pane_h - 150.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            for (level, text) in &rep.lines {
                                let color = match *level {
                                    "PASS" => OK,
                                    "WARN" => WARN,
                                    "FAIL" => BAD,
                                    _ => Color32::from_gray(200),
                                };
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!("[{level:4}] {text}")).monospace().size(11.5).color(color),
                                    )
                                    .extend(),
                                );
                            }
                        });
                }
                _ => {
                    ui.label(RichText::new("No test yet. Press Test function.").color(DIM));
                }
            }
            });
        });

        if let Some(s) = select {
            if self.fx.selected != Some(s) {
                self.fx.selected = Some(s);
                self.fx.report = None;
            }
        }
        match action {
            Some("test") => {
                if let Some(addr) = self.fx.selected {
                    self.fx_test(addr);
                }
            }
            Some("ingame") => {
                if let (Some(addr), Some(a)) = (self.fx.selected, &self.dbg.analysis) {
                    let paths = a.paths.clone();
                    let o = debug::RunOptions {
                        seconds: self.fx.seconds,
                        autopress: self.fx.autopress.clone(),
                        switches: vec![format!("GCRECOMP_WATCH={addr:08X}"), "GCRECOMP_PROFILE".into()],
                        ..Default::default()
                    };
                    self.dbg.reload_after_job = true;
                    self.fx.retest_after_job = true;
                    self.start(&ctx, &format!("Test 0x{addr:08X} in game"), move |c| {
                        debug::run(c, &paths, &o).map(|p| format!("Log saved: {}", p.display()))
                    });
                }
            }
            Some("debug") => {
                if let Some(addr) = self.fx.selected {
                    self.dbg.selected = Some(addr);
                    self.page = Page::Debug;
                }
            }
            _ => {}
        }
    }
}

/// A bar split into found (green), unmatched (amber) and unfound (red), with
/// a thin strip under it for tested functions: pass / warn / fail.
const HLE: Color32 = Color32::from_rgb(150, 130, 240);

/// Recompiled (green), replaced by the runtime (purple) and without code (red)
/// out of every function, like the Debug page; the thin strip under it is the
/// tests (pass / warn / fail).
fn code_bar(ui: &mut egui::Ui, u: &debug::UnitProgress, width: f32, height: f32) -> egui::Response {
    if !u.has_code_counts() {
        // Saved by an older studio: only names were counted.
        return progress_bar(ui, u, width, height);
    }
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, height + 5.0), egui::Sense::hover());
    let p = ui.painter();
    let top = egui::Rect::from_min_size(rect.min, egui::vec2(width, height));
    p.rect_filled(top, 3.0, Color32::from_gray(45));
    let total = u.total.max(1) as f32;
    let mut x = top.min.x;
    for (n, c) in [(u.recompiled, OK), (u.hle, HLE), (u.no_code(), BAD)] {
        let w = width * n as f32 / total;
        if w > 0.0 {
            p.rect_filled(egui::Rect::from_min_size(egui::pos2(x, top.min.y), egui::vec2(w, height)), 0.0, c);
        }
        x += w;
    }
    let pct = 100.0 * u.recompiled as f32 / total;
    p.text(
        top.center(),
        egui::Align2::CENTER_CENTER,
        format!("{pct:.1}% recompiled  ({}/{})", u.recompiled, u.total),
        egui::FontId::proportional((height - 3.0).clamp(10.0, 14.0)),
        Color32::BLACK,
    );
    test_strip(ui, u, rect, top, width);
    resp
}

fn test_strip(ui: &egui::Ui, u: &debug::UnitProgress, rect: egui::Rect, top: egui::Rect, width: f32) {
    let p = ui.painter();
    let total = u.total.max(1) as f32;
    let strip = egui::Rect::from_min_size(egui::pos2(rect.min.x, top.max.y + 2.0), egui::vec2(width, 3.0));
    p.rect_filled(strip, 0.0, Color32::from_gray(45));
    let mut x = strip.min.x;
    for (n, c) in [(u.pass, OK), (u.warn, WARN), (u.fail, BAD)] {
        let w = width * n as f32 / total;
        if w > 0.0 {
            p.rect_filled(egui::Rect::from_min_size(egui::pos2(x, strip.min.y), egui::vec2(w, 3.0)), 0.0, c);
        }
        x += w;
    }
}

/// Functions with real names (found) / code without a name / no code.
fn progress_bar(ui: &mut egui::Ui, u: &debug::UnitProgress, width: f32, height: f32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, height + 5.0), egui::Sense::hover());
    let p = ui.painter();
    let top = egui::Rect::from_min_size(rect.min, egui::vec2(width, height));
    p.rect_filled(top, 3.0, Color32::from_gray(45));
    let total = u.total.max(1) as f32;
    let mut x = top.min.x;
    for (n, c) in [(u.found, OK), (u.unmatched, WARN), (u.unfound, BAD)] {
        let w = width * n as f32 / total;
        if w > 0.0 {
            p.rect_filled(egui::Rect::from_min_size(egui::pos2(x, top.min.y), egui::vec2(w, height)), 0.0, c);
        }
        x += w;
    }
    let pct = 100.0 * u.found as f32 / total;
    p.text(
        top.center(),
        egui::Align2::CENTER_CENTER,
        format!("{pct:.1}%  ({}/{})", u.found, u.total),
        egui::FontId::proportional((height - 3.0).clamp(10.0, 14.0)),
        Color32::BLACK,
    );
    let strip = egui::Rect::from_min_size(egui::pos2(rect.min.x, top.max.y + 2.0), egui::vec2(width, 3.0));
    p.rect_filled(strip, 0.0, Color32::from_gray(45));
    let mut x = strip.min.x;
    for (n, c) in [(u.pass, OK), (u.warn, WARN), (u.fail, BAD)] {
        let w = width * n as f32 / total;
        if w > 0.0 {
            p.rect_filled(egui::Rect::from_min_size(egui::pos2(x, strip.min.y), egui::vec2(w, 3.0)), 0.0, c);
        }
        x += w;
    }
    resp
}

fn when(t: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(t);
    let d = now.saturating_sub(t);
    match d {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", d / 60),
        3600..=86_399 => format!("{} h ago", d / 3600),
        _ => format!("{} days ago", d / 86_400),
    }
}

impl App {
    /// Name the game's generic functions (crate::symmatch).
    fn fx_symbols(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        use crate::symmatch;
        let Some(paths) = self.dbg.analysis.as_ref().map(|a| a.paths.clone()) else { return };
        let Some(game) = self.games.iter().find(|g| g.id == paths.id).cloned() else {
            ui.label(RichText::new("This game is not in the library.").color(DIM));
            return;
        };
        ui.label(RichText::new("Give the recompiler real names for anonymous functions (fn_8001A4B0). Names are written into the game's symbols.txt (a backup is kept for Undo); recompile afterwards so the generated Rust, native debuggers and the runtime debug tools (call trace, crash handler, indirect-jump trap) all show them.").color(DIM));
        ui.add_space(4.0);
        let rows = self.fx.rows.as_ref();
        if let Some(rows) = rows {
            let unnamed = rows.iter().filter(|r| r.category == Category::Unmatched).count();
            ui.label(format!("{} functions, {unnamed} without a real name.", rows.len()));
        }
        let (sigs, sets) = symmatch::all_signatures(&self.root);
        let busy = self.job.running();
        let mut action: Option<(&'static str, bool)> = None;
        egui::Grid::new("sym_grid").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
            ui.label(RichText::new("Find every function").strong());
            ui.vertical(|ui| {
                ui.label(RichText::new("decomp-toolkit's full analysis of main.dol, as dtk-template does it: every function boundary, data objects and strings. Code it misses is added as functions so 100% of the code is covered, then the SDK signatures name what they can. The old symbols.txt is backed up.").color(DIM));
                ui.horizontal(|ui| {
                    if ui.add_enabled(!busy, egui::Button::new(RichText::new("Generate symbols.txt").strong().color(ACCENT))).clicked() {
                        action = Some(("generate", false));
                    }
                    if ui.add_enabled(!busy, egui::Button::new("Coverage")).on_hover_text("How much of the code belongs to a function, and how many functions have real names").clicked() {
                        action = Some(("coverage", true));
                    }
                });
            });
            ui.end_row();
            ui.label(RichText::new("Accurate match").strong());
            ui.vertical(|ui| {
                ui.label(RichText::new("Names only what the evidence supports, using every reference at once: the signatures below and every other game in your library that has names. A match is thrown out when the functions it calls disagree with names already known; short functions also need a caller or callee that agrees; look-alike candidates are told apart by their calls, or skipped. Names then spread through callers and callees, round after round. Each name is marked high or medium confidence.").color(DIM));
                ui.horizontal(|ui| {
                    if ui.add_enabled(!busy, egui::Button::new("Preview")).on_hover_text("Show what would be named, change nothing").clicked() {
                        action = Some(("acc", true));
                    }
                    if ui.add_enabled(!busy, egui::Button::new(RichText::new("Name functions").strong().color(ACCENT))).clicked() {
                        action = Some(("acc", false));
                    }
                });
            });
            ui.end_row();
            ui.label(RichText::new("SDK signatures").strong());
            ui.vertical(|ui| {
                ui.label(RichText::new(format!("{} functions: {}", sigs.len(), sets.join(", "))).color(DIM));
                ui.horizontal(|ui| {
                    if ui.add_enabled(!busy, egui::Button::new("Preview")).on_hover_text("Show what would be named, change nothing").clicked() {
                        action = Some(("sig", true));
                    }
                    if ui.add_enabled(!busy, egui::Button::new(RichText::new("Name functions").strong().color(ACCENT)))
                        .on_hover_text("Fingerprint every function (PowerPC instructions with call targets, SDA offsets and lis/addi addresses masked out), match against the Dolphin SDK / MSL / TRK / runtime / zlib signatures and every <studio>\\signatures\\*.sig, then spread names along the call graph")
                        .clicked()
                    {
                        action = Some(("sig", false));
                    }
                });
            });
            ui.end_row();
            ui.label(RichText::new("Dolphin").strong());
            ui.vertical(|ui| {
                let dbs = crate::dolphinsym::databases(&self.root);
                ui.label(RichText::new(if dbs.is_empty() {
                    "Dolphin's symbol tools, built in: its function finder, and its signature databases (.dsy / .csv / .mega in <studio>\\signatures; get Dolphin's own totaldb.dsy below). Export writes a .map and .dsy Dolphin's debugger loads.".to_string()
                } else {
                    format!("Signature files: {}", dbs.iter().map(|(p, _)| p.file_name().unwrap_or_default().to_string_lossy().to_string()).collect::<Vec<_>>().join(", "))
                }).color(DIM));
                ui.horizontal(|ui| {
                    if ui.add_enabled(!busy, egui::Button::new("Find functions")).on_hover_text("Dolphin's Generate Symbols From > Address: bl targets, exception vectors and functions after each return; adds what symbols.txt is missing").clicked() {
                        action = Some(("dscan", false));
                    }
                    if ui.add_enabled(!busy, egui::Button::new("Get Dolphin's database")).on_hover_text("Download totaldb.dsy from Dolphin's GitHub into <studio>\\signatures").clicked() {
                        action = Some(("dget", false));
                    }
                    if ui.add_enabled(!busy && !dbs.is_empty(), egui::Button::new("Preview")).clicked() {
                        action = Some(("dmatch", true));
                    }
                    if ui.add_enabled(!busy && !dbs.is_empty(), egui::Button::new(RichText::new("Name functions").strong().color(ACCENT))).clicked() {
                        action = Some(("dmatch", false));
                    }
                    if ui.add_enabled(!busy, egui::Button::new("Re-check names")).on_hover_text("Remove names a signature database gave functions too short or too common to trust (under 16 instructions), Wii names in a GameCube game, and clean names written whole (Foo::Bar(int))").clicked() {
                        action = Some(("drecheck", false));
                    }
                    if ui.add_enabled(!busy, egui::Button::new("Export for Dolphin")).on_hover_text("Write <game>\\dolphin\\<ID>.map / .dsy / .csv").clicked() {
                        action = Some(("dexport", true));
                    }
                });
            });
            ui.end_row();
            ui.label(RichText::new("From another game").strong());
            ui.vertical(|ui| {
                ui.label(RichText::new("Another region / revision / demo of this game, or a game on the same engine, that has names.").color(DIM));
                ui.horizontal(|ui| {
                    egui::ComboBox::from_id_salt("sym_ref")
                        .selected_text(if self.fx.sym_reference.is_empty() { "pick a game".to_string() } else { self.fx.sym_reference.clone() })
                        .show_ui(ui, |ui| {
                            for g in self.games.iter().filter(|g| g.id != game.id) {
                                ui.selectable_value(&mut self.fx.sym_reference, g.id.clone(), format!("{} {}", g.id, g.title));
                            }
                        });
                    let ok = !busy && !self.fx.sym_reference.is_empty();
                    if ui.add_enabled(ok, egui::Button::new("Preview")).clicked() {
                        action = Some(("ref", true));
                    }
                    if ui.add_enabled(ok, egui::Button::new(RichText::new("Name functions").strong().color(ACCENT))).clicked() {
                        action = Some(("ref", false));
                    }
                });
            });
            ui.end_row();
            ui.label(RichText::new("Import a symbol file").strong());
            ui.vertical(|ui| {
                ui.label(RichText::new("CodeWarrior or Dolphin .map, Ghidra / IDA function CSV, or a decomp-toolkit symbols.txt for this exact DOL (dtk map symbol / a decomp repo).").color(DIM));
                if ui.add_enabled(!busy, egui::Button::new("Choose file and import...")).clicked() {
                    action = Some(("import", false));
                }
            });
            ui.end_row();
            ui.label(RichText::new("Share").strong());
            ui.horizontal(|ui| {
                if ui.add_enabled(!busy, egui::Button::new("Learn this game's names"))
                    .on_hover_text("Save this game's named functions to <studio>\\signatures\\<ID>.sig, so other games are matched against them too")
                    .clicked()
                {
                    action = Some(("learn", false));
                }
                if ui.add_enabled(!busy, egui::Button::new("Undo last naming")).on_hover_text("Put symbols.txt back as it was before the last Name / Import").clicked() {
                    action = Some(("undo", false));
                }
            });
            ui.end_row();
        });
        if let Some((what, dry)) = action {
            let root = self.root.clone();
            let reference = self.games.iter().find(|g| g.id == self.fx.sym_reference).cloned();
            let file = if what == "import" {
                match rfd::FileDialog::new()
                    .add_filter("Symbols", &["map", "csv", "txt", "tsv"])
                    .pick_file_safe()
                {
                    Some(f) => Some(f),
                    None => return,
                }
            } else {
                None
            };
            let out = self.fx.sym_result.clone();
            *out.lock().unwrap() = None;
            if !dry {
                self.fx.reload_symbols = true;
            }
            let g = game.clone();
            let games = self.games.clone();
            let dec_out = PathBuf::from(self.settings.dec_out.trim());
            self.start(ctx, &format!("Symbols {}", g.id), move |c| {
                let r = match what {
                    "acc" => crate::symaccurate::run(&root, &g, &games, dry),
                    "sig" => symmatch::run_signatures(&root, &g, dry),
                    "ref" => symmatch::run_reference(&g, reference.as_ref().ok_or("pick a game")?, dry),
                    "import" => symmatch::run_import(&g, file.as_deref().unwrap(), dry),
                    "learn" => symmatch::run_learn(&root, &g).map(|m| (Vec::new(), m)),
                    "generate" => symmatch::generate(c, &root, &g, &dec_out).map(|m| (Vec::new(), m)),
                    "dscan" => crate::dolphinsym::run_scan(&g, false).map(|m| (Vec::new(), m)),
                    "dget" => crate::dolphinsym::get_totaldb(c, &root).map(|m| (Vec::new(), m)),
                    "dmatch" => crate::dolphinsym::run_match(&root, &g, dry),
                    "drecheck" => crate::dolphinsym::run_recheck(&root, &g, dry),
                    "dexport" => crate::dolphinsym::run_export(&g).map(|m| (Vec::new(), m)),
                    "coverage" => symmatch::coverage_text(&g).map(|m| (Vec::new(), m)),
                    _ => symmatch::undo(&g.dir.join("symbols.txt")).map(|b| (Vec::new(), format!("Restored symbols.txt from {}", b.display()))),
                }?;
                c.log(&r.1);
                let msg = r.1.clone();
                *out.lock().unwrap() = Some((r.1, r.0, dry));
                Ok(msg)
            });
        }
        let res = self.fx.sym_result.lock().unwrap().clone();
        if let Some((msg, renames, dry)) = res {
            ui.separator();
            ui.label(RichText::new(&msg).color(if dry { WARN } else { OK }));
            if dry && !renames.is_empty() {
                ui.label(RichText::new("Preview only: press Name functions to write these.").color(DIM));
            }
            egui::Grid::new("sym_rows").striped(true).num_columns(4).show(ui, |ui| {
                for h in ["Address", "Was", "Now", "How"] {
                    ui.label(RichText::new(h).strong());
                }
                ui.end_row();
                for r in renames.iter().take(3000) {
                    ui.monospace(format!("{:08X}", r.addr));
                    ui.label(RichText::new(&r.old).color(DIM));
                    ui.label(RichText::new(&r.new).color(OK));
                    let c = if r.how.starts_with("high") { OK } else if r.how.starts_with("medium") { WARN } else { DIM };
                    ui.label(RichText::new(&r.how).color(c));
                    ui.end_row();
                }
            });
            if renames.len() > 3000 {
                ui.label(RichText::new(format!("... and {} more (all in symbols-matched.json after naming)", renames.len() - 3000)).color(DIM));
            }
        }
    }

    fn fx_progress(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let Some(paths) = self.dbg.analysis.as_ref().map(|a| a.paths.clone()) else { return };
        let mut update = false;
        ui.horizontal(|ui| {
            let busy = self.job.running();
            if ui
                .add_enabled(!busy, egui::Button::new(RichText::new("Update progress").strong().color(ACCENT)))
                .on_hover_text("Reads the game's files again, sorts every function into found / unmatched / unfound, tests every function, and saves the result (with a history) to debug\\progress.json")
                .clicked()
            {
                update = true;
            }
            match &self.fx.progress {
                Some(p) => ui.label(RichText::new(format!("last updated {}", when(p.time))).color(DIM)),
                None => ui.label(RichText::new("Not updated yet: press Update progress.").color(DIM)),
            };
        });
        if update {
                let paths = paths.clone();
                self.fx.reload_progress = true;
                self.fx.rows = None;
                self.start(ctx, "Update progress", move |c| {
                    c.log("Reading the game's files");
                    let an = debug::Analysis::load(paths, &crate::ops::runtime_hooks());
                    c.log(format!("Testing {} functions", an.funcs.len()));
                    let p = an.update_progress()?;
                    let o = &p.overall;
                    c.log(format!(
                        "recompiled {}/{} ({:.1}%), hle {}, missing {}; named {}, unmatched {}, unfound {}; tests: {} pass, {} warn, {} fail",
                        o.recompiled,
                        o.total,
                        100.0 * o.recompiled as f32 / o.total.max(1) as f32,
                        o.hle,
                        o.no_code(),
                        o.found,
                        o.unmatched,
                        o.unfound,
                        o.pass,
                        o.warn,
                        o.fail
                    ));
                    Ok(format!("Progress saved: {}", an.paths.logs_dir.join("progress.json").display()))
                });
        }
        let Some(a) = &self.dbg.analysis else { return };
        let Some(p) = &self.fx.progress else { return };

        // Whole game.
        ui.add_space(6.0);
        let o = &p.overall;
        ui.label(RichText::new(format!("{}  {}", a.paths.id, a.paths.title)).size(16.0).strong());
        let full = ui.available_width().min(900.0);
        ui.label(RichText::new("Recompiled: functions with generated code").strong());
        code_bar(ui, o, full, 22.0);
        if !o.has_code_counts() {
            ui.label(RichText::new("Saved by an older studio (names only): press Update progress to count recompiled functions.").color(WARN));
        }
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(format!("recompiled {}", o.recompiled)).color(OK));
            ui.label(RichText::new(format!("hle {}", o.hle)).color(HLE)).on_hover_text("Replaced by the runtime's own code when the game runs");
            ui.label(RichText::new(format!("missing {}", o.no_code())).color(BAD)).on_hover_text("No generated code (never found, a failed translation, or called by the game but not recompiled)");
            ui.label(RichText::new("|").color(DIM));
            ui.label(RichText::new(format!(
                "tested {}: {} pass, {} warn, {} fail",
                o.tested(),
                o.pass,
                o.warn,
                o.fail
            )));
        });
        // Names.
        ui.add_space(6.0);
        ui.label(RichText::new("Named: functions with real symbol names").strong());
        progress_bar(ui, o, full, 18.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(format!("named {}", o.found)).color(OK));
            ui.label(RichText::new(format!("no name {}", o.unmatched)).color(WARN)).on_hover_text("Has code but only a generic fn_XXXXXXXX name: Symbols tab matchers can name them");
            ui.label(RichText::new(format!("no code {}", o.unfound)).color(BAD));
        });
        // Change since the update before.
        if p.history.len() >= 2 {
            let (t0, prev) = &p.history[p.history.len() - 2];
            let d = |a: usize, b: usize| {
                let x = a as i64 - b as i64;
                if x > 0 { format!("+{x}") } else { x.to_string() }
            };
            ui.label(
                RichText::new(format!(
                    "Since the update {}: recompiled {}, named {}, unmatched {}, unfound {}, passing tests {}, failing tests {}",
                    when(*t0),
                    d(o.recompiled, prev.recompiled),
                    d(o.found, prev.found),
                    d(o.unmatched, prev.unmatched),
                    d(o.unfound, prev.unfound),
                    d(o.pass, prev.pass),
                    d(o.fail, prev.fail)
                ))
                .color(DIM),
            );
            // Recompiled % over the updates (older updates only counted names).
            let pts: Vec<f32> = p
                .history
                .iter()
                .filter(|(_, u)| u.has_code_counts())
                .map(|(_, u)| u.recompiled as f32 / u.total.max(1) as f32)
                .collect();
            let pts = if pts.len() >= 2 { pts } else { vec![pts.first().copied().unwrap_or(0.0); 2] };
            let (rect, _) = ui.allocate_exact_size(egui::vec2(full.min(420.0), 40.0), egui::Sense::hover());
            let painter = ui.painter();
            painter.rect_filled(rect, 3.0, Color32::from_gray(30));
            let n = pts.len().max(2) - 1;
            let line: Vec<egui::Pos2> = pts
                .iter()
                .enumerate()
                .map(|(i, v)| egui::pos2(rect.min.x + rect.width() * i as f32 / n as f32, rect.max.y - 3.0 - (rect.height() - 6.0) * v))
                .collect();
            painter.add(egui::Shape::line(line, egui::Stroke::new(2.0_f32, OK)));
            painter.text(rect.left_bottom() + egui::vec2(4.0, -2.0), egui::Align2::LEFT_BOTTOM, format!("recompiled %, last {} updates", pts.len()), egui::FontId::proportional(10.0), DIM);
        }

        // REL modules: how many of their functions have real names (Modules page).
        if !p.rels.is_empty() {
            ui.add_space(8.0);
            let r = p.rels_overall();
            ui.label(RichText::new(format!("REL modules ({}): functions with real names", p.rels.len())).strong());
            progress_bar(ui, &r, full, 18.0);
            ui.label(RichText::new(format!("named {}", r.found)).color(OK)).on_hover_text("Name them on the Modules page (from main.dol and shared between modules)");
            egui::CollapsingHeader::new("Each module").id_salt("rel_each").show(ui, |ui| {
                let bar_w = (ui.available_width() - 200.0).clamp(160.0, 520.0);
                egui::Grid::new("rel_bars").num_columns(2).show(ui, |ui| {
                    for u in &p.rels {
                        ui.label(&u.name);
                        progress_bar(ui, u, bar_w, 14.0);
                        ui.end_row();
                    }
                });
            });
        }

        // Each piece.
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!(
                    "{} pieces ({})",
                    p.units.len(),
                    if p.from_splits { "source files from splits.txt" } else { "libraries by function name; decompile for real source files" }
                ))
                .strong(),
            );
            ui.add(egui::TextEdit::singleline(&mut self.fx.unit_filter).hint_text("filter pieces").desired_width(180.0));
            ui.checkbox(&mut self.fx.unfinished_only, "Not complete only");
        });
        let q = self.fx.unit_filter.trim().to_lowercase();
        let units: Vec<&debug::UnitProgress> = p
            .units
            .iter()
            .filter(|u| q.is_empty() || u.name.to_lowercase().contains(&q))
            .filter(|u| !self.fx.unfinished_only || u.no_code() > 0 || u.found < u.total || u.pass < u.total)
            .collect();
        let mut open: Option<String> = None;
        let name_w = 300.0;
        let bar_w = (ui.available_width() - name_w - 140.0).clamp(160.0, 520.0);
        egui::ScrollArea::vertical()
            .id_salt("fx_units")
            .max_height((ctx.content_rect().height() - 420.0).max(240.0))
            .auto_shrink([false, true])
            .show_rows(ui, 24.0, units.len(), |ui, range| {
                for u in &units[range] {
                    ui.horizontal(|ui| {
                        let r = ui
                            .add_sized([name_w, 18.0], egui::Button::new(RichText::new(&u.name).monospace().size(11.5)).frame(false).truncate())
                            .on_hover_text(format!("{}\nShow its functions in the list", u.name));
                        if r.clicked() {
                            open = Some(u.name.clone());
                        }
                        code_bar(ui, u, bar_w, 15.0).on_hover_text(format!(
                            "recompiled {} / hle {} / missing {} of {}\nnamed {}, no name {}\ntests: {} pass, {} warn, {} fail",
                            u.recompiled, u.hle, u.no_code(), u.total, u.found, u.unmatched, u.pass, u.warn, u.fail
                        ));
                        let left = if u.has_code_counts() { u.no_code() } else { u.total - u.found };
                        let status = if left == 0 && u.fail == 0 {
                            RichText::new("complete").color(OK)
                        } else if u.fail > 0 {
                            RichText::new(format!("{} failing", u.fail)).color(BAD)
                        } else {
                            RichText::new(format!("{left} left")).color(WARN)
                        };
                        ui.label(status.small());
                    });
                }
            });
        if let Some(name) = open {
            // Show that piece's functions in the list.
            if let Some(a) = &self.dbg.analysis {
                if let Some(addrs) = a.unit_functions(&name) {
                    self.fx.search.clear();
                    self.fx.tab = None;
                    self.fx.show_progress = false;
                    self.fx.unit_only = Some((name, addrs));
                }
            }
        }
    }
}

