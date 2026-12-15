//! The Debug page (data and runs come from debug.rs).

use crate::debug::{self, Severity, Status};
use crate::{open_path, App, DebugView, ACCENT, BAD, DIM, OK};
use eframe::egui::{self, Color32, RichText};

const WARN: Color32 = Color32::from_rgb(235, 185, 90);

fn status_color(s: Status) -> Color32 {
    match s {
        Status::Recompiled => OK,
        Status::Hle => ACCENT,
        Status::Stub => BAD,
        Status::Missing => WARN,
        Status::NotBuilt => DIM,
    }
}

fn severity_color(s: Severity) -> Color32 {
    match s {
        Severity::Error => BAD,
        Severity::Warning => WARN,
        Severity::Info => DIM,
    }
}

fn code_box(ui: &mut egui::Ui, id: &str, text: &str, height: f32) {
    egui::ScrollArea::both()
        .id_salt(id)
        .max_height(height)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            // No wrapping: code scrolls sideways; text stays selectable.
            ui.add(egui::Label::new(RichText::new(text).monospace().size(11.5)).extend());
        });
}

impl App {
    pub(crate) fn dbg_load(&mut self) {
        let Some(g) = self.game(&self.dbg.game).cloned() else {
            self.dbg.analysis = None;
            return;
        };
        let paths = debug::Paths::new(
            &g,
            std::path::Path::new(self.settings.rec_out.trim()),
            std::path::Path::new(self.settings.dec_out.trim()),
        );
        self.dbg.analysis = Some(debug::Analysis::load(paths, &crate::ops::runtime_hooks()));
        self.fx.rows = None;
        self.dbg.tools.run = None;
        self.fx.progress = self.dbg.analysis.as_ref().and_then(|a| a.load_progress());
        self.dbg.code = None;
        if let Some(sel) = self.dbg.selected {
            if self.dbg.analysis.as_ref().and_then(|a| a.func(sel)).is_none() {
                self.dbg.selected = None;
            }
        }
    }

    fn dbg_select(&mut self, addr: u32) {
        let Some(a) = &self.dbg.analysis else { return };
        let Some(f) = a.func(addr).or_else(|| a.func_at(addr)) else { return };
        let addr = f.addr;
        if let Some(cur) = self.dbg.selected {
            if cur != addr {
                self.dbg.history.push(cur);
            }
        }
        self.dbg.selected = Some(addr);
    }

    /// Game picker + Refresh shared by the Debug and Functions pages; loads
    /// the analysis when the game changes.
    pub(crate) fn dbg_pick_game(&mut self, ui: &mut egui::Ui, id: &str) {
        if self.dbg.game.is_empty() {
            if let Some(g) = self.games.first() {
                self.dbg.game = g.id.clone();
            }
        }
        let mut reload = self.dbg.analysis.is_none() && !self.dbg.game.is_empty();
        ui.horizontal(|ui| {
            let current = self
                .game(&self.dbg.game)
                .map(|g| g.label())
                .unwrap_or_else(|| "Choose a game".into());
            egui::ComboBox::from_id_salt(id)
                .width(360.0)
                .selected_text(current)
                .show_ui(ui, |ui| {
                    for g in &self.games {
                        if ui.selectable_value(&mut self.dbg.game, g.id.clone(), g.label()).changed() {
                            reload = true;
                            self.dbg.selected = None;
                            self.dbg.history.clear();
                            self.fx.selected = None;
                            self.fx.report = None;
                        }
                    }
                });
            if ui.button("Refresh").on_hover_text("Read the game's files again").clicked() {
                reload = true;
            }
        });
        if reload {
            self.dbg_load();
        }
    }

    pub(crate) fn page_debug(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.heading("Debug");
        ui.label(RichText::new("Every function of a game with its status, generated Rust, assembly, Ghidra C and machine code; problems found in the generated code and in test runs, each pointing at the function it's about. AI agents can use the same data with GCRecompStudio.exe --cli debug (see AI-DEBUGGING.md).").color(DIM));
        ui.add_space(4.0);

        self.dbg_pick_game(ui, "dbg_game");
        let Some(a) = &self.dbg.analysis else {
            ui.label(RichText::new("Add a game on the Library page, then recompile it.").color(DIM));
            return;
        };

        // What's there.
        ui.horizontal_wrapped(|ui| {
            let p = &a.paths;
            for (name, path, tip) in [
                ("symbols", p.symbols.clone().unwrap_or_default(), "symbols.txt (names)"),
                ("Rust", p.lib_rs.clone(), "Generated Rust (Recompile)"),
                ("game.exe", p.game_exe.clone(), "Native build (Recompile + Build)"),
                ("assembly", p.asm_dir.clone(), "decomp-toolkit assembly (Decompile)"),
                ("Ghidra C", p.c_dir.clone(), "C pseudocode (Decompile with Ghidra)"),
            ] {
                let have = path.exists() && !path.as_os_str().is_empty();
                let r = ui.label(
                    RichText::new(format!("{} {name}", if have { "✔" } else { "✖" }))
                        .color(if have { OK } else { DIM }),
                );
                r.on_hover_text(format!("{tip}\n{}", path.display()));
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(format!("{} functions:", a.funcs.len())).strong());
            for s in Status::ALL {
                let n = a.count(s);
                if n > 0 {
                    ui.label(RichText::new(format!("{n} {}", s.label())).color(status_color(s)));
                }
            }
            let issues = a.issues();
            let e = issues.iter().filter(|i| i.severity == Severity::Error).count();
            let w = issues.iter().filter(|i| i.severity == Severity::Warning).count();
            ui.separator();
            ui.label(RichText::new(format!("{e} errors")).color(if e > 0 { BAD } else { OK }));
            ui.label(RichText::new(format!("{w} warnings")).color(if w > 0 { WARN } else { OK }));
        });
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            for (v, name) in [
                (DebugView::Issues, "Issues"),
                (DebugView::Functions, "Functions"),
                (DebugView::Run, "Run & log"),
                (DebugView::Tools, "Tools"),
            ] {
                if ui.selectable_label(self.dbg.view == v, RichText::new(name).size(15.0)).clicked() {
                    self.dbg.view = v;
                }
            }
        });
        ui.separator();

        if self.dbg.view == DebugView::Tools {
            self.dbg_tools(ui);
            return;
        }
        let mut goto: Option<u32> = None;
        let mut run_now = false;
        ui.columns(2, |c| {
            match self.dbg.view {
                DebugView::Issues => self.dbg_issues(&mut c[0], &mut goto),
                DebugView::Functions => self.dbg_functions(&mut c[0], &mut goto),
                DebugView::Run => run_now = self.dbg_run_panel(&mut c[0], &mut goto),
                DebugView::Tools => {}
            }
            self.dbg_detail(&mut c[1], &mut goto);
        });
        if let Some(a) = goto {
            self.dbg_select(a);
        }
        if run_now {
            if let Some(a) = &self.dbg.analysis {
                let paths = a.paths.clone();
                let mut o = self.dbg.run.clone();
                o.switches = debug::SWITCHES
                    .iter()
                    .zip(&self.dbg.switches)
                    .filter(|(_, on)| **on)
                    .map(|(s, _)| s.0.to_string())
                    .collect();
                self.dbg.reload_after_job = true;
                let id = paths.id.clone();
                self.start(&ctx, &format!("Debug run {id}"), move |c| {
                    debug::run(c, &paths, &o).map(|p| format!("Log saved: {}", p.display()))
                });
            }
        }
    }

    fn dbg_issues(&mut self, ui: &mut egui::Ui, goto: &mut Option<u32>) {
        let Some(a) = &self.dbg.analysis else { return };
        ui.horizontal(|ui| {
            ui.label("Show");
            egui::ComboBox::from_id_salt("dbg_sev")
                .selected_text(self.dbg.severity.map(|s| s.label()).unwrap_or("all"))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.dbg.severity, None, "all");
                    for s in [Severity::Error, Severity::Warning, Severity::Info] {
                        ui.selectable_value(&mut self.dbg.severity, Some(s), s.label());
                    }
                });
            if ui.small_button("Copy as JSON").on_hover_text("For an AI assistant or a bug report").clicked() {
                let v: Vec<_> = a.issues().into_iter().map(|i| a.issue_json(i)).collect();
                ui.ctx().copy_text(serde_json::to_string_pretty(&v).unwrap_or_default());
            }
        });
        let issues: Vec<_> = a
            .issues()
            .into_iter()
            .filter(|i| self.dbg.severity.is_none_or(|s| i.severity == s))
            .collect();
        if issues.is_empty() {
            ui.label(RichText::new("No issues.").color(OK));
            return;
        }
        if let Some(r) = &a.run {
            ui.label(RichText::new(format!("Includes the last run: {}", r.log.display())).small().color(DIM));
        }
        let row = 34.0;
        egui::ScrollArea::vertical()
            .id_salt("dbg_issue_list")
            .max_height(520.0)
            .auto_shrink([false, false])
            .show_rows(ui, row, issues.len(), |ui, range| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for i in &issues[range] {
                    let head = format!(
                        "{} {}{}",
                        i.kind,
                        if i.count > 1 { format!("x{} ", i.count) } else { String::new() },
                        i.addr.map(|x| a.label(x)).unwrap_or_default()
                    );
                    // Two fixed-height lines per issue (show_rows needs equal rows).
                    let r = ui
                        .vertical(|ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(head).color(severity_color(i.severity)).monospace().size(11.5).strong(),
                                )
                                .truncate(),
                            );
                            ui.add(
                                egui::Label::new(RichText::new(&i.message).monospace().size(11.0).color(Color32::from_gray(200)))
                                    .truncate(),
                            );
                            ui.add_space(4.0);
                        })
                        .response
                        .interact(egui::Sense::click());
                    let tip = format!("{}\n\n{}", i.message, i.hint);
                    let r = r.on_hover_text(tip);
                    if r.clicked() {
                        if let Some(x) = i.addr {
                            *goto = Some(x);
                        }
                    }
                }
            });
    }

    fn dbg_functions(&mut self, ui: &mut egui::Ui, goto: &mut Option<u32>) {
        let Some(a) = &self.dbg.analysis else { return };
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.dbg.filter)
                    .hint_text("name or address")
                    .desired_width(180.0),
            );
            egui::ComboBox::from_id_salt("dbg_status")
                .selected_text(self.dbg.status.map(|s| s.label()).unwrap_or("any status"))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.dbg.status, None, "any status");
                    for s in Status::ALL {
                        ui.selectable_value(&mut self.dbg.status, Some(s), s.label());
                    }
                });
        });
        let f = self.dbg.filter.trim().to_lowercase();
        let list: Vec<&debug::Func> = a
            .funcs
            .iter()
            .filter(|x| self.dbg.status.is_none_or(|s| x.status == s))
            .filter(|x| f.is_empty() || x.name.to_lowercase().contains(&f) || format!("{:08x}", x.addr).contains(f.trim_start_matches("0x")))
            .collect();
        ui.label(RichText::new(format!("{} shown", list.len())).small().color(DIM));
        egui::ScrollArea::vertical()
            .id_salt("dbg_func_list")
            .max_height(520.0)
            .auto_shrink([false, false])
            .show_rows(ui, 20.0, list.len(), |ui, range| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.spacing_mut().button_padding.y = 2.0;
                for x in &list[range] {
                    let sel = self.dbg.selected == Some(x.addr);
                    let text = RichText::new(format!("{:08X}  {:<10} {}", x.addr, x.status.label(), x.name))
                        .monospace()
                        .size(11.5)
                        .color(status_color(x.status));
                    if ui.add(egui::Button::selectable(sel, text).truncate()).clicked() {
                        *goto = Some(x.addr);
                    }
                }
            });
    }

    /// Returns true when Run was pressed.
    fn dbg_run_panel(&mut self, ui: &mut egui::Ui, goto: &mut Option<u32>) -> bool {
        let Some(a) = &self.dbg.analysis else { return false };
        let mut run = false;
        ui.strong("Run the game with debug switches");
        for (i, (name, _, what)) in debug::SWITCHES.iter().enumerate() {
            ui.checkbox(&mut self.dbg.switches[i], RichText::new(name.trim_start_matches("GCRECOMP_")).monospace())
                .on_hover_text(*what);
        }
        egui::Grid::new("dbg_run").num_columns(2).show(ui, |ui| {
            ui.label("Stop after");
            ui.horizontal(|ui| {
                ui.add(egui::DragValue::new(&mut self.dbg.run.seconds).range(0..=3600).suffix(" s"));
                ui.label(RichText::new("0 = when you close it").small().color(DIM));
            });
            ui.end_row();
            ui.label("Auto-press");
            ui.add(
                egui::TextEdit::singleline(&mut self.dbg.run.autopress)
                    .hint_text("600:START,900:A  (pad poll:button)")
                    .desired_width(200.0),
            );
            ui.end_row();
            ui.label("Log level");
            egui::ComboBox::from_id_salt("dbg_level")
                .selected_text(if self.dbg.run.log_level.is_empty() { "info" } else { &self.dbg.run.log_level })
                .show_ui(ui, |ui| {
                    for l in ["info", "debug", "trace", "warn"] {
                        ui.selectable_value(&mut self.dbg.run.log_level, l.to_string(), l);
                    }
                });
            ui.end_row();
            ui.label("");
            ui.checkbox(&mut self.dbg.run.screenshots, "Save a screenshot every 300 frames");
            ui.end_row();
        });
        let can = a.paths.game_exe.is_file();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(can, egui::Button::new(RichText::new("Run game").strong().color(ACCENT)))
                .on_disabled_hover_text("Needs game.exe: Recompile with 'Build native executable'")
                .clicked()
            {
                run = true;
            }
            if ui.button("Open logs folder").clicked() {
                let _ = std::fs::create_dir_all(&a.paths.logs_dir);
                open_path(&a.paths.logs_dir);
            }
        });
        ui.separator();
        let Some(r) = &a.run else {
            ui.label(RichText::new("No runs yet.").color(DIM));
            return run;
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new("Last run").strong());
            if ui.link(r.log.file_name().unwrap_or_default().to_string_lossy()).clicked() {
                open_path(&r.log);
            }
            ui.label(RichText::new(format!("{} lines", r.lines)).small().color(DIM));
        });
        if let Some(e) = &r.exit {
            ui.label(RichText::new(format!("Game {e}")).small());
        }
        if !r.hot.is_empty() {
            ui.label(RichText::new("Hottest functions (last profile sample)").small().strong());
            for (addr, n) in r.hot.iter().take(8) {
                if ui.link(RichText::new(format!("{} x{n}", a.label(*addr))).monospace().size(11.0)).clicked() {
                    *goto = Some(*addr);
                }
            }
        }
        if !r.trace_tail.is_empty() {
            ui.label(RichText::new("Last functions entered (newest last)").small().strong());
            egui::ScrollArea::vertical().id_salt("dbg_trace").max_height(160.0).show(ui, |ui| {
                for addr in &r.trace_tail {
                    if ui.link(RichText::new(a.label(*addr)).monospace().size(11.0)).clicked() {
                        *goto = Some(*addr);
                    }
                }
            });
        }
        if !r.screenshots.is_empty() {
            ui.horizontal(|ui| {
                ui.label(format!("{} screenshot(s)", r.screenshots.len()));
                if let Some(dir) = r.screenshots[0].parent() {
                    if ui.small_button("Open").clicked() {
                        open_path(dir);
                    }
                }
            });
        }
        run
    }

    fn dbg_detail(&mut self, ui: &mut egui::Ui, goto: &mut Option<u32>) {
        let Some(addr) = self.dbg.selected else {
            ui.label(RichText::new("Click a function or an issue to see its code here.").color(DIM));
            return;
        };
        let Some(a) = &self.dbg.analysis else { return };
        let Some(f) = a.func(addr) else { return };
        if self.dbg.code.as_ref().map(|c| c.0) != Some(addr) {
            self.dbg.code = Some((
                addr,
                a.rust_of(f).unwrap_or("").to_string(),
                a.asm_of(f),
                a.c_of(f),
                a.words_of(f),
            ));
        }
        ui.horizontal(|ui| {
            if !self.dbg.history.is_empty() && ui.small_button("◀ Back").clicked() {
                if let Some(prev) = self.dbg.history.pop() {
                    self.dbg.selected = Some(prev);
                    self.dbg.code = None;
                }
            }
            ui.label(RichText::new(&f.name).size(17.0).strong());
        });
        ui.label(
            RichText::new(format!(
                "0x{:08X}  {} bytes  {}  {}",
                f.addr,
                f.size,
                if f.section.is_empty() { "-" } else { &f.section },
                f.status.label()
            ))
            .monospace()
            .color(status_color(f.status)),
        );
        ui.label(
            RichText::new(format!(
                "{} Rust lines, {} direct calls, {} indirect, {} non-instruction words",
                f.rust_lines,
                f.callees.len(),
                f.indirect,
                f.illegal
            ))
            .small()
            .color(DIM),
        );
        if ui
            .small_button("Copy for AI")
            .on_hover_text("Everything about this function as JSON (status, callers, callees, issues, Rust, assembly, C, machine code), to paste into an AI assistant")
            .clicked()
        {
            let v = a.function_json(f, true);
            ui.ctx().copy_text(serde_json::to_string_pretty(&v).unwrap_or_default());
        }
        for i in a.issues_for(f) {
            ui.label(RichText::new(format!("{}: {}", i.kind, i.message)).color(severity_color(i.severity)).small())
                .on_hover_text(i.hint);
        }
        let links = |ui: &mut egui::Ui, title: &str, list: &[u32], goto: &mut Option<u32>| {
            if list.is_empty() {
                return;
            }
            egui::CollapsingHeader::new(format!("{title} ({})", list.len()))
                .id_salt(title)
                .show(ui, |ui| {
                    egui::ScrollArea::vertical().id_salt(format!("{title}_s")).max_height(140.0).show(ui, |ui| {
                        for c in list {
                            if ui.link(RichText::new(a.label(*c)).monospace().size(11.0)).clicked() {
                                *goto = Some(*c);
                            }
                        }
                    });
                });
        };
        let callers = a.callers.get(&f.addr).cloned().unwrap_or_default();
        links(ui, "Called by", &callers, goto);
        links(ui, "Calls", &f.callees, goto);
        let Some((_, rust, asm, c, words)) = &self.dbg.code else { return };
        let section = |ui: &mut egui::Ui, title: &str, open: bool, text: Option<&str>, missing: &str| {
            egui::CollapsingHeader::new(title).default_open(open).show(ui, |ui| match text {
                Some(t) if !t.is_empty() => code_box(ui, title, t, 320.0),
                _ => {
                    ui.label(RichText::new(missing).small().color(DIM));
                }
            });
        };
        section(ui, "Generated Rust", true, Some(rust.as_str()), "No Rust for this function (not recompiled).");
        section(ui, "Assembly (decomp-toolkit)", false, asm.as_deref(), "No assembly: Decompile with 'Assembly + symbols'.");
        section(ui, "C pseudocode (Ghidra)", false, c.as_deref(), "No C: Decompile with 'C code for every function'.");
        section(ui, "Machine code (main.dol)", false, words.as_deref(), "Not in main.dol.");
    }
}
