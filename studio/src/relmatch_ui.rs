//! The Modules page: a game's REL modules and the REL matcher (relmatch.rs).

use crate::relmatch::{self, Module, RelRename};
use crate::{open_path, App, ACCENT, DIM, OK};
use eframe::egui::{self, Color32, RichText};
use std::sync::{Arc, Mutex};

const WARN: Color32 = Color32::from_rgb(235, 185, 90);

/// Result of the last job: message, modules, renames, preview?
type Shown = (String, Vec<Module>, Vec<RelRename>, bool);

pub(crate) struct ModulesState {
    pub game: String,
    pub to_dol: bool,
    pub shared: bool,
    /// Names from a reference decomp (the known one for the game, or `ref_path`).
    pub use_ref: bool,
    pub ref_path: String,
    /// Also the reference's main.dol names, into symbols.txt.
    pub main: bool,
    pub derive: bool,
    pub filter: String,
    pub result: Arc<Mutex<Option<Shown>>>,
}

impl Default for ModulesState {
    fn default() -> Self {
        Self {
            game: String::new(),
            to_dol: true,
            shared: true,
            use_ref: true,
            ref_path: String::new(),
            main: true,
            derive: true,
            filter: String::new(),
            result: Default::default(),
        }
    }
}

impl App {
    pub(crate) fn page_modules(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.heading("REL Modules");
        ui.label(RichText::new(
            "Code a game loads from the disc while it runs (.rel modules: Mario Party's boards and minigames, \
             menus, ...). Modules are read and placed exactly as the recompiler places them, then their functions \
             are named: from main.dol's named functions (same code once linking differences are masked out, and \
             the same calls into main.dol), and identical unnamed functions found in two or more modules get one \
             shared name, so a helper copied into many modules is worked out once. With a reference decomp \
             (Mario Party 4-7 are known), its names are lined up with this game's code first, for main.dol and \
             every module, even from another region's release. What is still unnamed then gets a descriptive name \
             from how it is used. Names are kept per module in <game>\\rels\\<module>.txt with a report in \
             matches.csv; a backup is kept for Undo.",
        )
        .color(DIM));
        ui.add_space(6.0);
        let busy = self.job.running();
        if self.rm.game.is_empty() {
            if let Some(g) = self.games.iter().find(|g| !relmatch::rel_files(g).is_empty()) {
                self.rm.game = g.id.clone();
            }
        }
        let mut action: Option<(&'static str, bool)> = None;
        ui.horizontal(|ui| {
            ui.label("Game");
            egui::ComboBox::from_id_salt("rm_game")
                .selected_text(if self.rm.game.is_empty() { "pick a game".to_string() } else { self.rm.game.clone() })
                .show_ui(ui, |ui| {
                    for g in &self.games {
                        let n = relmatch::rel_files(g).len();
                        ui.selectable_value(&mut self.rm.game, g.id.clone(), format!("{} {} ({n} modules)", g.id, g.title));
                    }
                });
            let has = !self.rm.game.is_empty();
            if ui.add_enabled(!busy && has, egui::Button::new("Scan modules")).on_hover_text("List the modules and how many of their functions have names").clicked() {
                action = Some(("scan", true));
            }
            if ui.add_enabled(has, egui::Button::new("Open names folder")).clicked() {
                if let Some(g) = self.games.iter().find(|g| g.id == self.rm.game) {
                    let d = relmatch::names_dir(g);
                    let _ = std::fs::create_dir_all(&d);
                    open_path(&d);
                }
            }
        });
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.rm.to_dol, "Match to main.dol").on_hover_text(
                "Name a module function after a named main.dol (or module) function with the same masked code. \
                 A call into main.dol that goes elsewhere rules it out; functions under 16 instructions need a call that agrees.",
            );
            ui.checkbox(&mut self.rm.shared, "Group shared functions").on_hover_text(
                "Identical unnamed functions (same masked code and calls into main.dol) in two or more modules get one name: \
                 shared_XXXXXXXX, or the main.dol function's name when main.dol has the same code.",
            );
        });
        let known = crate::relrefs::known(&self.rm.game);
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.rm.use_ref, "Reference decomp").on_hover_text(
                "Names from a decompilation project (decomp-toolkit layout: config\\<version>\\symbols.txt and \
                 rels\\<module>\\symbols.txt), lined up with this game's code by function sizes (main.dol) and code \
                 shape (modules), so another region's decomp works too. Empty folder: the known decomp for this game, \
                 downloaded once with git into tools\\refs.",
            );
            ui.add_enabled(
                self.rm.use_ref,
                egui::TextEdit::singleline(&mut self.rm.ref_path)
                    .hint_text(match known {
                        Some(k) => format!("{k} (known for this game) or a folder"),
                        None => "a decomp folder (none known for this game)".to_string(),
                    })
                    .desired_width(300.0),
            );
            ui.add_enabled(self.rm.use_ref, egui::Checkbox::new(&mut self.rm.main, "Also main.dol")).on_hover_text(
                "Put the reference's main.dol names into symbols.txt too (a backup first): this game's generic \
                 functions get them, and a name that disagrees is replaced only where 8+ functions in a row line up. \
                 Module code matched to main.dol and callbacks get better names from it. Recompile to use them.",
            );
            ui.checkbox(&mut self.rm.derive, "Derive the rest").on_hover_text(
                "Descriptive names for what is still unnamed: <callee>_cb_XXXXXX when its address is handed to a named \
                 function (omAddObjEx, HuPrcChildCreate, ...), <root>_sub_XXXXXX when it is only called from that named \
                 function or its helpers. They show how code is reached, not its real name; real names replace them.",
            );
        });
        ui.horizontal(|ui| {
            let ok = !busy && !self.rm.game.is_empty() && (self.rm.to_dol || self.rm.shared || self.rm.use_ref || self.rm.derive);
            if ui.add_enabled(ok, egui::Button::new("Preview")).on_hover_text("Show what would be named, change nothing").clicked() {
                action = Some(("match", true));
            }
            if ui.add_enabled(ok, egui::Button::new(RichText::new("Name functions").strong().color(ACCENT))).clicked() {
                action = Some(("match", false));
            }
            if ui.add_enabled(!busy && !self.rm.game.is_empty(), egui::Button::new("Undo")).on_hover_text("Put the module names back as they were before the last Name functions").clicked() {
                action = Some(("undo", false));
            }
        });
        if let Some((what, dry)) = action {
            if let Some(g) = self.games.iter().find(|g| g.id == self.rm.game).cloned() {
                let out = self.rm.result.clone();
                let (to_dol, shared, derive) = (self.rm.to_dol, self.rm.shared, self.rm.derive);
                let (use_ref, main, ref_path) = (self.rm.use_ref, self.rm.main, self.rm.ref_path.clone());
                *out.lock().unwrap() = None;
                self.start(&ctx, &format!("REL modules {}", g.id), move |c| {
                    let shown: Shown = match what {
                        "scan" => {
                            let s = relmatch::scan(&g)?;
                            (format!("{}: {}", g.id, relmatch::summary(&s)), s.modules, Vec::new(), true)
                        }
                        "match" => {
                            let reference = if use_ref {
                                c.log("Loading the reference decomp");
                                let r = relmatch::reference_for(&g, Some(ref_path.as_str()).filter(|p| !p.trim().is_empty()), false)?;
                                if r.is_none() {
                                    c.log(&format!("No reference decomp known for {}: give a folder to use one", g.id));
                                }
                                r
                            } else {
                                None
                            };
                            let o = relmatch::Opts { reference, main, to_dol, shared, derive };
                            let (s, r, msg) = relmatch::run_with(&g, &o, dry)?;
                            (msg, s.modules, r, dry)
                        }
                        _ => (relmatch::undo(&g)?, Vec::new(), Vec::new(), false),
                    };
                    c.log(&shown.0);
                    let msg = shown.0.clone();
                    *out.lock().unwrap() = Some(shown);
                    Ok(msg)
                });
            }
        }

        let res = self.rm.result.lock().unwrap().clone();
        let Some((msg, mods, renames, dry)) = res else { return };
        ui.separator();
        ui.label(RichText::new(&msg).color(if dry && !renames.is_empty() { WARN } else { OK }));
        if dry && !renames.is_empty() {
            ui.label(RichText::new("Preview only: press Name functions to write these.").color(DIM));
        }
        if !mods.is_empty() {
            egui::CollapsingHeader::new(format!("Modules ({})", mods.len())).default_open(renames.is_empty()).show(ui, |ui| {
                egui::Grid::new("rm_mods").striped(true).num_columns(8).show(ui, |ui| {
                    for h in ["Module", "ID", "Address", "Functions", "Real names", "Shared", "Derived", "Code"] {
                        ui.label(RichText::new(h).strong());
                    }
                    ui.end_row();
                    for m in &mods {
                        ui.label(&m.file);
                        ui.monospace(m.id.to_string());
                        ui.monospace(if m.base == 0 { "-".to_string() } else { format!("{:08X}", m.base) });
                        ui.monospace(m.functions.to_string());
                        let pct = if m.functions > 0 { m.named * 100 / m.functions } else { 0 };
                        ui.monospace(format!("{} ({pct}%)", m.named));
                        ui.monospace(m.shared.to_string());
                        ui.monospace(m.derived.to_string());
                        ui.monospace(format!("{} KB", m.code_bytes >> 10));
                        ui.end_row();
                    }
                });
            });
        }
        if renames.is_empty() {
            return;
        }
        ui.horizontal(|ui| {
            ui.label("Filter");
            ui.add(egui::TextEdit::singleline(&mut self.rm.filter).hint_text("module or name").desired_width(220.0));
        });
        let f = self.rm.filter.to_lowercase();
        let rows: Vec<&RelRename> = renames
            .iter()
            .filter(|r| f.is_empty() || r.module.to_lowercase().contains(&f) || r.new.to_lowercase().contains(&f) || r.old.to_lowercase().contains(&f))
            .collect();
        egui::Grid::new("rm_rows").striped(true).num_columns(5).show(ui, |ui| {
            for h in ["Module", "Where", "Was", "Now", "How"] {
                ui.label(RichText::new(h).strong());
            }
            ui.end_row();
            for r in rows.iter().take(3000) {
                ui.label(&r.module);
                ui.monospace(&r.at);
                ui.label(RichText::new(&r.old).color(DIM));
                ui.label(RichText::new(&r.new).color(OK));
                ui.label(RichText::new(&r.how).color(DIM));
                ui.end_row();
            }
        });
        if rows.len() > 3000 {
            ui.label(RichText::new(format!("... and {} more (all in matches.csv after naming)", rows.len() - 3000)).color(DIM));
        }
    }
}
