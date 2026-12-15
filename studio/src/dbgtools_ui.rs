//! Debug > Tools: run the game with any of the runtime debug tools switched on
//! and read their results (CPU state + diff, call ring, backtraces, memory
//! watchpoints, bad memory, missing indirect targets, SDK calls, MMIO,
//! threads/interrupts, GX frames, snapshots with a memory viewer, overrides,
//! input recording, Dolphin comparison). Data and runs: toolsrun.rs.

use crate::toolsrun::{self, ToolOptions, ToolsRun};
use crate::{open_path, App, ACCENT, BAD, DIM, OK};
use eframe::egui::{self, Color32, RichText};
use serde_json::Value;
use std::path::PathBuf;

const WARN: Color32 = Color32::from_rgb(235, 185, 90);

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ToolTab {
    #[default]
    Summary,
    Cpu,
    Ring,
    Memory,
    BadMem,
    Missing,
    Sdk,
    Mmio,
    Threads,
    Gx,
    Snapshots,
    Dolphin,
}

const TABS: [(ToolTab, &str); 12] = [
    (ToolTab::Summary, "Summary"),
    (ToolTab::Cpu, "CPU state"),
    (ToolTab::Ring, "Call trace"),
    (ToolTab::Memory, "Watchpoints"),
    (ToolTab::BadMem, "Bad memory"),
    (ToolTab::Missing, "Missing targets"),
    (ToolTab::Sdk, "SDK calls"),
    (ToolTab::Mmio, "MMIO"),
    (ToolTab::Threads, "Threads & IRQs"),
    (ToolTab::Gx, "GX frames"),
    (ToolTab::Snapshots, "Snapshots / memory"),
    (ToolTab::Dolphin, "Dolphin compare"),
];

pub(crate) struct ToolsUi {
    pub opts: ToolOptions,
    pub tab: ToolTab,
    pub run: Option<ToolsRun>,
    /// Re-read the results when the running job finishes.
    pub reload_after_job: bool,
    pub state_sel: usize,
    pub filter: String,
    pub gx_sel: usize,
    pub snap_sel: usize,
    pub snap_b: usize,
    pub mem_addr: String,
    pub mem_aram: bool,
    pub mem_layout: String,
    pub diff: Option<Result<(usize, Vec<(u32, usize)>), String>>,
    pub dolphin_exe: String,
    pub dolphin_port: u16,
    pub dolphin_mem: String,
    pub message: Option<(bool, String)>,
}

impl Default for ToolsUi {
    fn default() -> Self {
        ToolsUi {
            opts: ToolOptions::default(),
            tab: ToolTab::Summary,
            run: None,
            reload_after_job: false,
            state_sel: 0,
            filter: String::new(),
            gx_sel: 0,
            snap_sel: 0,
            snap_b: 0,
            mem_addr: "80000000".into(),
            mem_aram: false,
            mem_layout: String::new(),
            diff: None,
            dolphin_exe: String::new(),
            dolphin_port: 2345,
            dolphin_mem: String::new(),
            message: None,
        }
    }
}

fn s(v: &Value) -> String {
    match v {
        Value::String(x) => x.clone(),
        Value::Null => String::new(),
        x => x.to_string(),
    }
}

fn mono(t: impl Into<String>) -> RichText {
    RichText::new(t.into()).monospace()
}

/// Text box that fills the area (read-only, selectable).
fn text_view(ui: &mut egui::Ui, id: &str, text: &str) {
    egui::ScrollArea::both().id_salt(id).auto_shrink([false, false]).show(ui, |ui| {
        let mut t = text;
        ui.add(egui::TextEdit::multiline(&mut t).font(egui::TextStyle::Monospace).desired_width(f32::INFINITY));
    });
}

fn json_rows(ui: &mut egui::Ui, id: &str, rows: &[Value], filter: &str, cols: &[&str]) {
    let f = filter.to_lowercase();
    let rows: Vec<&Value> = rows.iter().filter(|r| f.is_empty() || r.to_string().to_lowercase().contains(&f)).collect();
    ui.label(RichText::new(format!("{} entries", rows.len())).small().color(DIM));
    egui::ScrollArea::both().id_salt(id).auto_shrink([false, false]).show(ui, |ui| {
        egui::Grid::new(id).striped(true).num_columns(cols.len()).show(ui, |ui| {
            for c in cols {
                ui.strong(*c);
            }
            ui.end_row();
            for r in rows.iter().take(3000) {
                for c in cols {
                    let v = &r[*c];
                    let t = if let Value::Array(a) = v {
                        a.iter().map(s).collect::<Vec<_>>().join("\n")
                    } else {
                        s(v)
                    };
                    ui.label(mono(t));
                }
                ui.end_row();
            }
        });
    });
}

impl App {
    pub(crate) fn dbg_tools(&mut self, ui: &mut egui::Ui) {
        let Some(a) = &self.dbg.analysis else { return };
        if self.dbg.tools.run.is_none() && !self.dbg.tools.reload_after_job {
            self.dbg.tools.run = ToolsRun::latest(&a.paths);
            if self.dbg.tools.run.is_none() {
                // Nothing yet: don't look again every frame.
                self.dbg.tools.run = Some(ToolsRun::default());
            }
        }
        if self.dbg.tools.dolphin_exe.is_empty() {
            let t = crate::tools::tools_dir(&self.root);
            self.dbg.tools.dolphin_exe = crate::tools::find_file(&t, "Dolphin.exe", 3)
                .or_else(|| crate::tools::which("Dolphin.exe"))
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "Dolphin.exe".into());
        }
        let mut run_now = false;
        egui::SidePanel::left("tools_form").resizable(true).default_width(330.0).show_inside(ui, |ui| {
            egui::ScrollArea::vertical().id_salt("tools_form_s").show(ui, |ui| {
                run_now = self.tools_form(ui);
            });
        });
        ui.horizontal_wrapped(|ui| {
            for (t, name) in TABS {
                if ui.selectable_label(self.dbg.tools.tab == t, name).clicked() {
                    self.dbg.tools.tab = t;
                }
            }
        });
        ui.horizontal(|ui| {
            if let Some(r) = &self.dbg.tools.run {
                if r.dir.as_os_str().is_empty() {
                    ui.label(RichText::new("No tools run yet: pick tools on the left and press Run with tools.").color(DIM));
                } else {
                    ui.label(RichText::new(format!("Results: {}", r.dir.display())).small().color(DIM));
                    if ui.small_button("Open folder").clicked() {
                        open_path(&r.dir);
                    }
                    if ui.small_button("Open log").clicked() {
                        open_path(&r.log);
                    }
                    if ui.small_button("Copy summary JSON").on_hover_text("For an AI assistant").clicked() {
                        ui.ctx().copy_text(serde_json::to_string_pretty(&r.summary_json()).unwrap_or_default());
                    }
                }
            }
            if ui.small_button("Reload").clicked() {
                self.dbg.tools.run = None;
            }
            ui.add(egui::TextEdit::singleline(&mut self.dbg.tools.filter).hint_text("filter").desired_width(160.0));
        });
        if let Some((ok, m)) = &self.dbg.tools.message {
            ui.label(RichText::new(m).color(if *ok { OK } else { BAD }));
        }
        ui.separator();
        match self.dbg.tools.tab {
            ToolTab::Summary => self.tools_summary(ui),
            ToolTab::Cpu => self.tools_cpu(ui),
            ToolTab::Ring => {
                let r = self.dbg.tools.run.clone().unwrap_or_default();
                ui.label(RichText::new("Last calls before the end of the run (or the crash): time, thread, function, r3-r6, LR. With GCRECOMP_RING.").small().color(DIM));
                let t = if r.ring_crash.is_empty() { r.ring.clone() } else { format!("== at the crash ==\n{}\n\n== latest ==\n{}", r.ring_crash, r.ring) };
                text_view(ui, "ring", &filter_lines(&t, &self.dbg.tools.filter));
            }
            ToolTab::Memory => {
                let r = self.dbg.tools.run.clone().unwrap_or_default();
                ui.label(RichText::new("Reads/writes of the watched ranges, with the function and (first 50) a backtrace.").small().color(DIM));
                json_rows(ui, "mw", &r.memwatch, &self.dbg.tools.filter, &["t", "op", "addr", "size", "value", "old", "name", "backtrace"]);
            }
            ToolTab::BadMem => {
                let r = self.dbg.tools.run.clone().unwrap_or_default();
                ui.label(RichText::new("Out-of-bounds / unmapped accesses caught by the guard checks (STRICT_MEM). 'stop' mode crashes at the first one.").small().color(DIM));
                json_rows(ui, "bm", &r.badmem, &self.dbg.tools.filter, &["t", "op", "addr", "size", "what", "name", "backtrace"]);
            }
            ToolTab::Missing => self.tools_missing(ui),
            ToolTab::Sdk => {
                let r = self.dbg.tools.run.clone().unwrap_or_default();
                ui.columns(2, |c| {
                    c[0].strong("Calls per SDK function");
                    text_view(&mut c[0], "sdkc", &filter_lines(&r.sdk_counts, &self.dbg.tools.filter));
                    c[1].strong("First calls (arguments, caller)");
                    json_rows(&mut c[1], "sdk", &r.sdk, &self.dbg.tools.filter, &["t", "name", "n", "from", "r3", "r4", "r5", "r6", "f1"]);
                });
            }
            ToolTab::Mmio => {
                let r = self.dbg.tools.run.clone().unwrap_or_default();
                let polls: Vec<Value> = r.mmio.iter().filter(|m| m["op"] == "poll").cloned().collect();
                if !polls.is_empty() {
                    ui.label(RichText::new(format!("{} polling loop(s): a register read 200,000+ times in a second", polls.len())).color(WARN));
                }
                ui.columns(2, |c| {
                    c[0].strong("Registers (reads, writes, busiest second)");
                    text_view(&mut c[0], "mmt", &filter_lines(&r.mmio_table, &self.dbg.tools.filter));
                    c[1].strong("Accesses (first 5000) and polling loops");
                    json_rows(&mut c[1], "mm", &r.mmio, &self.dbg.tools.filter, &["t", "op", "reg", "value", "name"]);
                });
            }
            ToolTab::Threads => {
                let r = self.dbg.tools.run.clone().unwrap_or_default();
                let dl = r.threads.iter().filter(|t| t["ev"] == "deadlock").count();
                if dl > 0 {
                    ui.label(RichText::new("Deadlock: no thread was runnable for 3 s. See the 'deadlock' row for every thread's state.").color(BAD));
                }
                json_rows(ui, "th", &r.threads, &self.dbg.tools.filter, &["t", "ev", "thread", "from", "to", "queue", "irq", "handler", "func", "threads"]);
            }
            ToolTab::Gx => self.tools_gx(ui),
            ToolTab::Snapshots => self.tools_snapshots(ui),
            ToolTab::Dolphin => self.tools_dolphin(ui),
        }
        if run_now {
            self.tools_start_run(ui.ctx());
        }
    }

    fn tools_start_run(&mut self, ctx: &egui::Context) {
        let Some(a) = &self.dbg.analysis else { return };
        match self.dbg.tools.opts.to_run(a) {
            Ok(mut o) => {
                let paths = a.paths.clone();
                let record = self.dbg.tools.opts.record_input;
                self.dbg.tools.reload_after_job = true;
                self.dbg.tools.run = None;
                self.dbg.tools.message = None;
                let id = paths.id.clone();
                if record {
                    // Recorded beside the other results: input.gcin (set once the folder exists).
                    o.switches.push("GCRECOMP_INPUT_RECORD=1".into());
                }
                self.start(ctx, &format!("Debug tools run {id}"), move |c| {
                    crate::debug::run(c, &paths, &o).map(|p| format!("Log saved: {}  Results: {}", p.display(), p.with_extension("tools").display()))
                });
            }
            Err(e) => self.dbg.tools.message = Some((false, e)),
        }
    }

    /// The left form. Returns true for "Run with tools".
    fn tools_form(&mut self, ui: &mut egui::Ui) -> bool {
        let can = self.dbg.analysis.as_ref().is_some_and(|a| a.paths.game_exe.is_file());
        let o = &mut self.dbg.tools.opts;
        let mut run = false;
        ui.strong("Run the game with debug tools");
        ui.horizontal(|ui| {
            ui.label("Stop after");
            ui.add(egui::DragValue::new(&mut o.seconds).range(0..=3600).suffix(" s"));
        });
        ui.horizontal(|ui| {
            ui.label("Auto-press");
            ui.add(egui::TextEdit::singleline(&mut o.autopress).hint_text("600:START,900:A").desired_width(170.0));
        });
        ui.checkbox(&mut o.screenshots, "Screenshot every 300 frames");
        ui.separator();
        ui.strong("One function");
        ui.horizontal(|ui| {
            ui.label("Function");
            ui.add(egui::TextEdit::singleline(&mut o.function).hint_text("name or 8000ABCD").desired_width(150.0));
            ui.label("hit");
            ui.add(egui::DragValue::new(&mut o.hit).range(1..=1_000_000));
        });
        ui.checkbox(&mut o.state, "CPU state before/after (r, f, ps0/ps1, CR, LR, CTR, XER, FPSCR, GQR) + RAM it changed")
            .on_hover_text("GCRECOMP_STATE: records the registers at entry and exit of that hit, decodes paired singles and GQRs, and lists changed memory. Compare with Dolphin in the 'Dolphin compare' tab.");
        ui.checkbox(&mut o.dump_at, "Snapshot (RAM, ARAM, registers, GX, threads) at that hit")
            .on_hover_text("GCRECOMP_DUMP_AT. F5 in the game window takes one any time.");
        ui.checkbox(&mut o.watch, "Log every call (callers, r3-r8)").on_hover_text("GCRECOMP_WATCH");
        ui.separator();
        ui.strong("Whole game");
        ui.horizontal(|ui| {
            ui.label("Call trace ring");
            ui.add(egui::DragValue::new(&mut o.ring).range(0..=1_000_000)).on_hover_text("GCRECOMP_RING: last N calls (PC, time, thread, r3-r6, LR); dumped at a crash. 0 = off");
        });
        ui.horizontal(|ui| {
            ui.label("Watch memory");
            ui.add(egui::TextEdit::singleline(&mut o.memwatch).hint_text("80123450:16:w, gPlayer:4:rw").desired_width(170.0))
                .on_hover_text("GCRECOMP_MEMWATCH: address or symbol, length, r / w / rw");
        });
        ui.horizontal(|ui| {
            ui.label("Guard checks");
            egui::ComboBox::from_id_salt("strict")
                .selected_text(["off", "log bad accesses", "crash at the first"][o.strict as usize])
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut o.strict, 0, "off");
                    ui.selectable_value(&mut o.strict, 1, "log bad accesses");
                    ui.selectable_value(&mut o.strict, 2, "crash at the first");
                });
        });
        ui.checkbox(&mut o.sdk, "SDK call log (OS, DVD, VI, PAD, AI, AR, CARD, GX, EXI, SI, DSP)");
        ui.checkbox(&mut o.mmio, "MMIO register monitor (finds polling loops)");
        ui.checkbox(&mut o.threads, "Threads, interrupts and alarms (finds deadlocks)");
        ui.horizontal(|ui| {
            ui.label("GX dump: frame");
            ui.add(egui::DragValue::new(&mut o.gx_first).range(0..=1_000_000));
            ui.label("count");
            ui.add(egui::DragValue::new(&mut o.gx_count).range(0..=20)).on_hover_text("GCRECOMP_GX_DUMP: every FIFO command decoded + TEV/texture/blend state. 0 = off");
        });
        ui.checkbox(&mut o.gx_markers, "RenderDoc markers per draw");
        ui.horizontal(|ui| {
            ui.label("Override");
            ui.add(egui::TextEdit::singleline(&mut o.skip).hint_text("OSReport, 80123450=1").desired_width(170.0))
                .on_hover_text("GCRECOMP_SKIP: skip these functions (return r3 = value). Hot-swap test without a rebuild.");
        });
        ui.separator();
        ui.strong("Input");
        ui.checkbox(&mut o.record_input, "Record controller input (input.gcin)");
        ui.horizontal(|ui| {
            ui.label("Replay");
            ui.add(egui::TextEdit::singleline(&mut o.play_input).hint_text(".gcin or Dolphin .dtm path").desired_width(170.0));
        });
        if let Some(r) = &self.dbg.tools.run {
            if let Some(p) = &r.input_recording {
                if ui.small_button("Replay the last recording").clicked() {
                    o.play_input = p.display().to_string();
                }
            }
        }
        ui.add_space(6.0);
        if ui
            .add_enabled(can, egui::Button::new(RichText::new("Run with tools").strong().color(ACCENT)))
            .on_disabled_hover_text("Needs game.exe: Recompile with 'Build native executable'")
            .clicked()
        {
            run = true;
        }
        ui.label(RichText::new("F5 in the game window: snapshot now.").small().color(DIM));
        run
    }

    fn tools_summary(&mut self, ui: &mut egui::Ui) {
        let Some(r) = self.dbg.tools.run.clone() else { return };
        if r.dir.as_os_str().is_empty() {
            return;
        }
        let line = |ui: &mut egui::Ui, n: usize, what: &str, bad: bool| {
            ui.label(RichText::new(format!("{n} {what}")).color(if n == 0 { DIM } else if bad { BAD } else { OK }));
        };
        if !r.crash.is_empty() {
            for c in &r.crash {
                ui.label(RichText::new(format!("CRASH: {}", s(&c["message"]))).color(BAD).strong());
                for b in c["backtrace"].as_array().into_iter().flatten() {
                    ui.label(mono(format!("    {}", s(b))));
                }
            }
        }
        line(ui, r.state.len(), "CPU state records", false);
        line(ui, r.memwatch.len(), "watched memory accesses", false);
        line(ui, r.badmem.len(), "bad memory accesses (out of bounds / unmapped)", true);
        line(ui, r.missing.len(), "indirect calls to functions that weren't recompiled", true);
        line(ui, r.sdk.len(), "SDK calls logged", false);
        line(ui, r.mmio.iter().filter(|m| m["op"] == "poll").count(), "MMIO polling loops", true);
        line(ui, r.threads.iter().filter(|t| t["ev"] == "deadlock").count(), "deadlocks", true);
        line(ui, r.threads.len(), "thread / interrupt events", false);
        line(ui, r.gx_frames.len(), "GX frames dumped", false);
        line(ui, r.snapshots.len(), "snapshots", false);
        if !r.overrides.is_empty() {
            ui.separator();
            ui.strong("Overridden (skipped) functions");
            ui.label(mono(r.overrides.clone()));
        }
    }

    fn tools_cpu(&mut self, ui: &mut egui::Ui) {
        let Some(r) = self.dbg.tools.run.clone() else { return };
        if r.state.is_empty() {
            ui.label(RichText::new("No CPU state recorded. Tick 'CPU state before/after' with a function and run.").color(DIM));
            return;
        }
        let t = &mut self.dbg.tools;
        // Records come in before/after pairs (plus a 'changes' line).
        let befores: Vec<usize> = r.state.iter().enumerate().filter(|(_, v)| v["when"] == "before").map(|(i, _)| i).collect();
        ui.horizontal(|ui| {
            ui.label("Call");
            egui::ComboBox::from_id_salt("st_sel")
                .selected_text(format!("#{}", t.state_sel + 1))
                .show_ui(ui, |ui| {
                    for (k, i) in befores.iter().enumerate() {
                        ui.selectable_value(&mut t.state_sel, k, format!("#{} {} hit {}", k + 1, s(&r.state[*i]["name"]), s(&r.state[*i]["hit"])));
                    }
                });
            if ui.small_button("Copy JSON").clicked() {
                ui.ctx().copy_text(serde_json::to_string_pretty(&r.section_json("state")).unwrap_or_default());
            }
        });
        let Some(&bi) = befores.get(t.state_sel) else { return };
        let before = &r.state[bi];
        let after = r.state[bi + 1..].iter().find(|v| v["when"] == "after");

        let br = toolsrun::state_rows(before);
        let ar = after.map(toolsrun::state_rows).unwrap_or_default();
        if let Some(bt) = before["backtrace"].as_array() {
            ui.label(RichText::new(format!("Called from: {}", bt.iter().map(s).collect::<Vec<_>>().join("  <-  "))).small());
        }
        let only_changed = t.filter == "changed";
        ui.label(RichText::new("Changed registers are highlighted. Type 'changed' in the filter to show only those.").small().color(DIM));
        egui::ScrollArea::vertical().id_salt("cpu").auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("cpu_g").striped(true).num_columns(3).show(ui, |ui| {
                ui.strong("register");
                ui.strong("before");
                ui.strong("after");
                ui.end_row();
                for (i, (k, bv)) in br.iter().enumerate() {
                    let av = ar.get(i).map(|x| x.1.clone()).unwrap_or_default();
                    let changed = !av.is_empty() && av != *bv;
                    if only_changed && !changed {
                        continue;
                    }
                    if !only_changed && !t.filter.is_empty() && !k.to_lowercase().contains(&t.filter.to_lowercase()) {
                        continue;
                    }
                    ui.label(mono(k));
                    ui.label(mono(bv));
                    ui.label(if changed { mono(av).color(WARN) } else { mono(av).color(DIM) });
                    ui.end_row();
                }
            });
            if let Some(c) = after {
                ui.separator();
                ui.strong(format!("Memory the function changed: {} bytes, {} us", s(&c["changed_bytes"]), s(&c["us"])));
                for x in c["changed"].as_array().into_iter().flatten() {
                    ui.label(mono(format!("{}  {} bytes  was {}  now {}", s(&x["addr"]), s(&x["len"]), s(&x["was"]), s(&x["now"]))));
                }
            }
        });
    }

    fn tools_missing(&mut self, ui: &mut egui::Ui) {
        let Some(r) = self.dbg.tools.run.clone() else { return };
        ui.label(RichText::new("bctr / blrl / function-pointer calls to addresses with no recompiled function. Add them to symbols.txt and recompile.").small().color(DIM));
        if r.missing.is_empty() {
            ui.label(RichText::new("None.").color(OK));
            return;
        }
        let mut unique: Vec<u32> = r
            .missing
            .iter()
            .filter_map(|m| u32::from_str_radix(&s(&m["target"]), 16).ok())
            .collect();
        unique.sort();
        unique.dedup();
        ui.horizontal(|ui| {
            if ui.button(format!("Add all {} to symbols.txt", unique.len())).clicked() {
                if let Some(a) = &self.dbg.analysis {
                    let mut added = 0;
                    let mut last_err = None;
                    for x in &unique {
                        match toolsrun::add_symbol(a, *x, "") {
                            Ok(_) => added += 1,
                            Err(e) => last_err = Some(e),
                        }
                    }
                    self.dbg.tools.message = Some((
                        added > 0,
                        format!("Added {added} to symbols.txt. Recompile to include them.{}", last_err.map(|e| format!(" ({e})")).unwrap_or_default()),
                    ));
                }
            }
            if ui.small_button("Copy addresses").clicked() {
                ui.ctx().copy_text(unique.iter().map(|x| format!("{x:08X}")).collect::<Vec<_>>().join("\n"));
            }
        });
        json_rows(ui, "miss", &r.missing, &self.dbg.tools.filter, &["t", "target", "caller_name", "lr", "backtrace"]);
    }

    fn tools_gx(&mut self, ui: &mut egui::Ui) {
        let Some(r) = self.dbg.tools.run.clone() else { return };
        if r.gx_frames.is_empty() {
            ui.label(RichText::new("No frames dumped. Set 'GX dump: frame' and a count, then run. A snapshot also has gx-state.txt.").color(DIM));
            return;
        }
        let t = &mut self.dbg.tools;
        ui.horizontal(|ui| {
            egui::ComboBox::from_id_salt("gx_sel")
                .selected_text(r.gx_frames.get(t.gx_sel).and_then(|p| p.file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or_default())
                .show_ui(ui, |ui| {
                    for (i, p) in r.gx_frames.iter().enumerate() {
                        ui.selectable_value(&mut t.gx_sel, i, p.file_name().unwrap_or_default().to_string_lossy());
                    }
                });
            if let Some(p) = r.gx_frames.get(t.gx_sel) {
                if ui.small_button("Open").clicked() {
                    open_path(p);
                }
            }
        });
        let text = r.gx_frames.get(t.gx_sel).and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
        text_view(ui, "gx", &filter_lines(&text, &t.filter));
    }

    fn tools_snapshots(&mut self, ui: &mut egui::Ui) {
        let Some(r) = self.dbg.tools.run.clone() else { return };
        if r.snapshots.is_empty() {
            ui.label(RichText::new("No snapshots. Press F5 in the game window, tick 'Snapshot at that hit', or crash (a crash snapshot is automatic with a tools run).").color(DIM));
            return;
        }
        ui.label(RichText::new("Snapshots are for inspection and diffing: a recompiled game can't be restored to one (its threads live on the host stack).").small().color(DIM));
        let t = &mut self.dbg.tools;
        t.snap_sel = t.snap_sel.min(r.snapshots.len() - 1);
        let name = |p: &PathBuf| p.file_name().unwrap_or_default().to_string_lossy().to_string();
        ui.horizontal(|ui| {
            egui::ComboBox::from_id_salt("snap_a").selected_text(name(&r.snapshots[t.snap_sel])).show_ui(ui, |ui| {
                for (i, p) in r.snapshots.iter().enumerate() {
                    ui.selectable_value(&mut t.snap_sel, i, name(p));
                }
            });
            if ui.small_button("Open").clicked() {
                open_path(&r.snapshots[t.snap_sel]);
            }
            ui.separator();
            ui.label("Diff RAM with");
            t.snap_b = t.snap_b.min(r.snapshots.len() - 1);
            egui::ComboBox::from_id_salt("snap_b").selected_text(name(&r.snapshots[t.snap_b])).show_ui(ui, |ui| {
                for (i, p) in r.snapshots.iter().enumerate() {
                    ui.selectable_value(&mut t.snap_b, i, name(p));
                }
            });
            if ui.small_button("Diff").clicked() {
                t.diff = Some(toolsrun::snap_diff(&r.snapshots[t.snap_sel], &r.snapshots[t.snap_b], 2000));
            }
        });
        let snap = r.snapshots[t.snap_sel].clone();
        let mut jump: Option<u32> = None;
        if let Some(d) = &t.diff {
            match d {
                Ok((n, ranges)) => {
                    ui.label(format!("{n} bytes differ in {} range(s) (click one to view it)", ranges.len()));
                    egui::ScrollArea::vertical().id_salt("diff").max_height(110.0).show(ui, |ui| {
                        for (a, len) in ranges {
                            if ui.link(mono(format!("{a:08X}  {len} bytes"))).clicked() {
                                jump = Some(*a);
                            }
                        }
                    });
                }
                Err(e) => {
                    ui.label(RichText::new(e).color(BAD));
                }
            }
        }
        if let Some(a) = jump {
            t.mem_addr = format!("{:08X}", a & !0xF);
            t.mem_aram = false;
        }
        ui.separator();
        ui.horizontal(|ui| {
            ui.label("Memory at");
            ui.add(egui::TextEdit::singleline(&mut t.mem_addr).desired_width(90.0));
            ui.checkbox(&mut t.mem_aram, "ARAM");
            for (lbl, d) in [("-0x100", -0x100i64), ("+0x100", 0x100)] {
                if ui.small_button(lbl).clicked() {
                    if let Ok(a) = u32::from_str_radix(t.mem_addr.trim().trim_start_matches("0x"), 16) {
                        t.mem_addr = format!("{:08X}", (a as i64 + d).max(0) as u32);
                    }
                }
            }
        });
        let addr = u32::from_str_radix(t.mem_addr.trim().trim_start_matches("0x"), 16)
            .ok()
            .or_else(|| self.dbg.analysis.as_ref().and_then(|a| toolsrun::resolve(a, &t.mem_addr)));
        let Some(addr) = addr else {
            ui.label(RichText::new("Address: hex (80123450) or a symbol name").color(DIM));
            return;
        };
        let bytes = match toolsrun::snap_bytes(&snap, addr, 0x200, t.mem_aram) {
            Ok(b) => b,
            Err(e) => {
                ui.label(RichText::new(e).color(BAD));
                return;
            }
        };
        ui.columns(2, |c| {
            let mut hex = String::new();
            for (row, chunk) in bytes.chunks(16).enumerate() {
                hex += &format!("{:08X}  ", addr + row as u32 * 16);
                for (i, b) in chunk.iter().enumerate() {
                    hex += &format!("{b:02X}{}", if i % 4 == 3 { "  " } else { " " });
                }
                hex += " ";
                hex.extend(chunk.iter().map(|b| if b.is_ascii_graphic() || *b == b' ' { *b as char } else { '.' }));
                hex.push('\n');
            }
            text_view(&mut c[0], "hex", &hex);
            c[1].strong("At this address (big-endian)");
            for (k, v) in toolsrun::interpret(&bytes) {
                c[1].label(mono(format!("{k:<10} {v}")));
            }
            c[1].separator();
            c[1].label("Struct layout (e.g. u32 flags; f32 x; f32 y; ptr next; 8 pad)");
            c[1].add(egui::TextEdit::multiline(&mut t.mem_layout).desired_rows(3).desired_width(f32::INFINITY));
            for (k, v) in toolsrun::struct_view(&bytes, &t.mem_layout) {
                c[1].label(mono(format!("{k:<22} {v}")));
            }
        });
    }

    fn tools_dolphin(&mut self, ui: &mut egui::Ui) {
        let Some(r) = self.dbg.tools.run.clone() else { return };
        let t = &mut self.dbg.tools;
        ui.label(RichText::new(
            "Runs the original game in Dolphin, stops at the same function and hit through Dolphin's GDB stub, and compares the registers (and memory ranges) with this run's 'CPU state before' record. Needs a Dolphin build with the GDB stub.",
        ).small().color(DIM));
        egui::Grid::new("dol").num_columns(2).show(ui, |ui| {
            ui.label("Dolphin.exe");
            ui.add(egui::TextEdit::singleline(&mut t.dolphin_exe).desired_width(420.0));
            ui.end_row();
            ui.label("GDB port");
            ui.add(egui::DragValue::new(&mut t.dolphin_port).range(1024..=65535));
            ui.end_row();
            ui.label("Also compare memory");
            ui.add(egui::TextEdit::singleline(&mut t.dolphin_mem).hint_text("80123450:64, 80200000:32 (needs a snapshot at the same hit)").desired_width(420.0));
            ui.end_row();
        });
        let before = r.state.iter().find(|v| v["when"] == "before").cloned();
        let Some(before) = before else {
            ui.label(RichText::new("First do a tools run with 'CPU state before/after' on the function to compare (add 'Snapshot at that hit' to compare memory too).").color(WARN));
            return;
        };
        let addr = u32::from_str_radix(&s(&before["func"]), 16).unwrap_or(0);
        let hit = before["hit"].as_u64().unwrap_or(1) as u32;
        ui.label(format!("Compares {} (0x{addr:08X}) hit {hit}", s(&before["name"])));
        let disc = self.dbg.analysis.as_ref().map(|a| a.paths.game_dir.join("disc.iso")).unwrap_or_default();
        if ui.button(RichText::new("Compare with Dolphin").color(ACCENT)).clicked() {
            let ranges: Vec<(u32, u32)> = t
                .dolphin_mem
                .split(',')
                .filter_map(|e| {
                    let mut p = e.trim().split(':');
                    let a = u32::from_str_radix(p.next()?.trim().trim_start_matches("0x"), 16).ok()?;
                    let n = p.next().and_then(|x| x.trim().parse().ok()).unwrap_or(16u32);
                    Some((a, n.min(0x1000)))
                })
                .collect();
            let snap = r.snapshots.iter().find(|p| p.to_string_lossy().contains(&format!("at-{addr:08X}"))).cloned();
            let exe = PathBuf::from(&t.dolphin_exe);
            let port = t.dolphin_port;
            // Runs in the job thread; the result goes to a file the tab reads back.
            let out = r.dir.join("dolphin-compare.json");
            self.dbg.tools.reload_after_job = true;
            self.start(ui.ctx(), "Compare with Dolphin", move |c| {
                let d = toolsrun::dolphin_capture(&|m| c.log(m), &exe, &disc, port, addr, hit, &ranges)?;
                let diff = toolsrun::compare(&before, snap.as_deref(), &d);
                let v: Vec<Value> = diff.iter().map(|(k, a, b)| serde_json::json!({"what": k, "ours": a, "dolphin": b})).collect();
                std::fs::write(&out, serde_json::to_string_pretty(&v).unwrap_or_default()).map_err(|e| e.to_string())?;
                Ok(format!("{} difference(s); saved {}", diff.len(), out.display()))
            });
            return;
        }
        let saved = r.dir.join("dolphin-compare.json");
        if let Ok(text) = std::fs::read_to_string(&saved) {
            let v: Vec<Value> = serde_json::from_str(&text).unwrap_or_default();
            if v.is_empty() {
                ui.label(RichText::new("Last comparison: registers match Dolphin.").color(OK));
            } else {
                ui.label(RichText::new(format!("Last comparison: {} difference(s) from Dolphin", v.len())).color(BAD));
                json_rows(ui, "dolr", &v, "", &["what", "ours", "dolphin"]);
            }
        }
    }
}

fn filter_lines(text: &str, f: &str) -> String {
    if f.is_empty() || f == "changed" {
        return text.to_string();
    }
    let f = f.to_lowercase();
    text.lines().filter(|l| l.to_lowercase().contains(&f)).collect::<Vec<_>>().join("\n")
}
