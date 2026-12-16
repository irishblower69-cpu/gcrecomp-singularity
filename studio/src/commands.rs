//! Every command GCRecomp Studio understands, in one table: the Commands page
//! (list + a command prompt that runs them), `--cli help` and COMMANDS.md are
//! all made from it.
//!
//! Commands run as `GCRecompStudio.exe --cli <command>`; on the Commands page
//! type only `<command>` (a leading `GCRecompStudio.exe` / `--cli` is fine).

use crate::{App, ACCENT, DIM};
use eframe::egui::{self, RichText};
use std::process::Command;

/// One command: group, syntax (after `--cli`), what it does.
pub struct Cmd {
    pub group: &'static str,
    pub syntax: &'static str,
    pub what: &'static str,
}

const fn c(group: &'static str, syntax: &'static str, what: &'static str) -> Cmd {
    Cmd { group, syntax, what }
}

pub const COMMANDS: &[Cmd] = &[
    // ------------------------------------------------------------- studio --
    c("Studio", "help", "This list."),
    c("Studio", "deps", "Where every tool and dependency is (or missing)."),
    c("Studio", "get <tool>", "Download one dependency (keys as in `deps`: rust, msvc, dtk, ghidra, jdk, python, ninja, ...)."),
    c("Studio", "index", "List every game ID the shared data tree has symbols for."),
    // -------------------------------------------------------------- discs --
    c("Discs", "disc extract <image> <folder> [nofiles]", "Extract any disc image (ISO/GCM, NKit, RVZ, WIA, GCZ, CISO, WBFS, NFS, TGC) into sys\\ + files\\, built in (no Dolphin or decomp-toolkit). nofiles: sys\\ only."),
    c("Discs", "disc toiso <image> <out.iso>", "Rebuild any disc image into a plain GameCube ISO."),
    // ------------------------------------------------------------ library --
    c("Library", "import <disc|archive|dol> [nocopy] [nofiles]", "Add a game to the library: extract it, find symbols, splits and patches. nocopy: don't copy the disc in; nofiles: skip files\\."),
    c("Library", "symbols <ID>", "Download symbols.txt (+ splits.txt) from the game's public decomp project."),
    c("Library", "mapsyms <ID>", "Take function names from linker maps left on the disc."),
    // ------------------------------------------------------------- build --
    c("Build", "port <disc|dol|ID> [out] [widescreen]", "Everything in one go: import, symbols, recompile, build -> game-builds\\<Title> (<ID>)."),
    c("Build", "decompile <ID|dol> <out> [asm] [c]", "asm: decomp-toolkit assembly + symbols.txt/splits.txt; c: Ghidra C for every function (GameCube Loader, symbol maps found on disk loaded automatically, extra functions in c\\new_functions.txt, quality in c\\quality.txt). Writes <out>\\<ID>-decomp."),
    c("Build", "recompile <ID|dol> <out> [build] [widescreen] [disc]", "PowerPC -> Rust in <out>\\<ID>-recompiled\\rust; build: also compile game.exe into game-builds\\<Title> (<ID>); disc: put the disc next to it."),
    c("Build", "nwiirecomp <ID|dol> <out> [build]", "Recompile with NWiiRecomp instead (PowerPC -> C++ + its HLE runtime) into <out>\\<ID>-nwiirecomp: config.toml, export\\ (CMake project), run.bat; build: compile it with CMake + MSVC."),
    c("Build", "nwiirecomp setup", "Download (git clone) and build NWiiRecomp into tools\\nwiirecomp (~200 MB with SDL2, tomlplusplus, glad). Its license: personal/non-commercial use only."),
    c("Build", "report <ID|dol> <out>", "SDK report of an existing recompile (which Dolphin SDK libraries the game uses and how they're handled)."),
    // -------------------------------------------------------------- debug --
    c("Debug", "debug help", "The debugger's own command list and library games (JSON). All debug commands print JSON and take [rec=<dir>] [dec=<dir>]."),
    c("Debug", "debug <ID> summary", "Paths, function counts by status, issue counts, last run."),
    c("Debug", "debug <ID> functions [text] [category=found|unfound|unmatched] [status=recompiled|hle|stub|missing|not-built] [limit=N]", "List functions; unfound includes addresses the last run called that aren't recompiled."),
    c("Debug", "debug <ID> function <0xADDR|name>", "One function: status, callers, callees, issues, Rust, assembly, Ghidra C, machine code."),
    c("Debug", "debug <ID> test <0xADDR|name> [ingame] [seconds=30] [autopress=...]", "Check one function (decode, calls, bounds, dispatcher, last-run problems); ingame: run the game watching it. Log in debug\\tests."),
    c("Debug", "debug <ID> progress [update] [short]", "Progress of every piece of the game; update: recount and test every function, save progress.json."),
    c("Debug", "debug <ID> issues [kind|error|warning|info]", "All issues (static + last run), most severe first, each with a hint."),
    c("Debug", "debug <ID> log", "Issues, call trace and hot functions of the last run."),
    c("Debug", "debug <ID> run [seconds=30] [SWITCH ...] [NAME=VALUE ...] [autopress=600:START,900:A] [screenshots] [log=debug]", "Run game.exe, save the log, return its issues."),
    c("Debug", "debug <ID> switches", "Debug switches for run."),
    // -------------------------------------------------------- debug tools --
    c("Debug tools", "debug <ID> tools run [seconds=30] [func=<name|addr>] [hit=1] [state] [dump] [watch] [ring=2000] [mem=addr:len:r|w|rw,...] [strict=0|1|stop] [sdk] [mmio] [threads] [gx=frame:count] [markers] [skip=name[=r3],...] [record] [play=<.gcin|.dtm>] [autopress=...]", "Run with the runtime debug tools: CPU state, call ring, backtraces, watchpoints, guards, SDK/MMIO/thread logs, GX dump, snapshots, input record/replay."),
    c("Debug tools", "debug <ID> tools results [summary|state|ring|memwatch|badmem|missing|sdk|mmio|threads|gx|snapshots|crash] [dir=<run-*.tools>]", "Read the latest tools run."),
    c("Debug tools", "debug <ID> tools mem <addr|symbol> [len=256] [aram] [snap=N] [layout=\"u32 a; f32 b\"]", "Hex + typed view of memory in a snapshot."),
    c("Debug tools", "debug <ID> tools diff <snapA> <snapB>", "RAM ranges that differ between two snapshots."),
    c("Debug tools", "debug <ID> tools addmissing", "Add every missing indirect target of the latest tools run to symbols.txt."),
    c("Debug tools", "debug <ID> tools dolphin [dolphin=<Dolphin.exe>] [port=2345] [mem=addr:len,...]", "Run the original in Dolphin (GDB stub) and diff registers/memory against ours at the state function."),
    // ------------------------------------------------------------ symbols --
    c("Symbols", "debug <ID> symbols", "How many functions have real names, and the signature sets available."),
    c("Symbols", "debug <ID> symbols coverage", "Share of code covered by functions and of functions with real names; lists gaps."),
    c("Symbols", "debug <ID> symbols generate", "symbols.txt the dtk-template way: decomp-toolkit's full analysis, gaps filled so 100% of the code is covered, then SDK + Dolphin names (old file backed up)."),
    c("Symbols", "debug <ID> symbols match [from=<ID2>] [dry]", "Name fn_ functions by masked-instruction fingerprints (built-in SDK + signatures\\*.sig, or another library game) and the call graph. dry: preview."),
    c("Symbols", "debug <ID> symbols import <file.map|file.csv|symbols.txt> [dry]", "Names by address from a CodeWarrior/Dolphin map, Ghidra/IDA CSV or decomp-toolkit symbols.txt."),
    c("Symbols", "debug <ID> symbols learn", "Save this game's named functions as signatures\\<ID>.sig for matching other games."),
    c("Symbols", "debug <ID> symbols undo", "Put symbols.txt back as before the last match/import/generate."),
    c("Symbols", "debug <ID> symbols dolphin scan [dry]", "Dolphin's function finder; adds functions symbols.txt lacks."),
    c("Symbols", "debug <ID> symbols dolphin get", "Download Dolphin's signature database totaldb.dsy into signatures\\."),
    c("Symbols", "debug <ID> symbols dolphin match [dry]", "Name functions from Dolphin .dsy/.csv/.mega files in signatures\\."),
    c("Symbols", "debug <ID> symbols dolphin recheck [dry]", "Remove untrusted signature names (other games' C++ code on short or common functions, Wii names in a GameCube game) and clean names written whole. Also runs before `dolphin match`."),
    c("Symbols", "debug <ID> symbols dolphin export", "Write <game>\\dolphin\\<ID>.map/.dsy/.csv for Dolphin's debugger."),
    c("Symbols", "debug <ID> rels scan", "List the game's REL modules (placed as the recompiler places them) and how many functions have names."),
    c("Symbols", "debug <ID> rels match [dry] [nodol] [noshared]", "Name REL functions from main.dol (masked code + agreeing calls) and give identical functions in 2+ modules one shared name; writes <game>\\rels\\<module>.txt and matches.csv."),
    c("Symbols", "debug <ID> rels auto [dry] [noref|ref=<folder>] [update] [nomain] [noderive]", "Name everything: the reference decomp's names (known: Mario Party 4-7, downloaded once into tools\\refs; or ref=<folder>) lined up with this game's main.dol (into symbols.txt, wrong names fixed) and modules, then match, then derived names (<callee>_cb_..., <root>_sub_...) for the rest."),
    c("Symbols", "debug <ID> rels undo", "Put the module names back as before the last match."),
];

/// `--cli help`: the list as text.
pub fn help_text() -> String {
    let mut s = String::from("GCRecompStudio.exe --cli <command>\n");
    let mut group = "";
    for c in COMMANDS {
        if c.group != group {
            group = c.group;
            s += &format!("\n{group}\n");
        }
        s += &format!("  {}\n      {}\n", c.syntax, c.what);
    }
    s
}

/// COMMANDS.md (kept in the repo; a test checks it's current).
pub fn markdown() -> String {
    let mut s = String::from(
        "# GCRecomp Studio commands\n\n\
         Every command runs as `GCRecompStudio.exe --cli <command>`, or from the studio's\n\
         **Commands** tab (type only `<command>`). `debug` commands print JSON.\n\
         This file is generated from `studio/src/commands.rs` (`--cli help md`).\n",
    );
    let mut group = "";
    for c in COMMANDS {
        if c.group != group {
            group = c.group;
            s += &format!("\n## {group}\n\n| Command | What it does |\n|---|---|\n");
        }
        s += &format!("| `{}` | {} |\n", c.syntax.replace('|', "\\|"), c.what.replace('|', "\\|"));
    }
    s
}

/// Split a command line like a shell: spaces separate, quotes group.
pub fn split(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut q, mut any) = (None::<char>, false);
    for ch in line.chars() {
        match (q, ch) {
            (None, '"' | '\'') => {
                q = Some(ch);
                any = true;
            }
            (Some(x), _) if ch == x => q = None,
            (None, c) if c.is_whitespace() => {
                if any {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            (_, c) => {
                cur.push(c);
                any = true;
            }
        }
    }
    if any {
        out.push(cur);
    }
    // Accept a pasted "GCRecompStudio.exe --cli ..." too.
    while out.first().is_some_and(|a| {
        let l = a.to_lowercase();
        l.ends_with("gcrecompstudio.exe") || l.ends_with("gcrecompstudio") || l == "--cli" || l == ".\\gcrecompstudio.exe"
    }) {
        out.remove(0);
    }
    out
}

/// The Commands page's state.
#[derive(Default)]
pub(crate) struct CommandsState {
    pub line: String,
    pub filter: String,
    pub history: Vec<String>,
    /// Position while browsing history with the arrow keys.
    pub hist_pos: Option<usize>,
    /// Log line where the last command's output starts.
    pub out_from: usize,
    pub focus: bool,
}

impl App {
    pub(crate) fn page_commands(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.heading("Commands");
        ui.label(RichText::new("Every command the studio has. Type one below and press Enter (or Run); click a command to put it in the prompt, with <ID> filled in from the game picked here. The same commands work from a terminal as GCRecompStudio.exe --cli <command>.").color(DIM));
        ui.add_space(6.0);

        // Game for <ID>.
        let id = self.cmd_game_id();
        ui.horizontal(|ui| {
            ui.label("Game for <ID>:");
            egui::ComboBox::from_id_salt("cmd_game")
                .selected_text(if id.is_empty() { "none".to_string() } else { id.clone() })
                .show_ui(ui, |ui| {
                    for g in &self.games {
                        ui.selectable_value(&mut self.cmds_game, g.id.clone(), format!("{} {}", g.id, g.title));
                    }
                });
        });

        // The prompt.
        let busy = self.job.running();
        let mut run = false;
        ui.horizontal(|ui| {
            ui.label(RichText::new("GCRecompStudio.exe --cli").monospace().color(DIM));
            let w = ui.available_width() - 150.0;
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.cmds.line)
                    .font(egui::TextStyle::Monospace)
                    .hint_text("e.g. debug GUNE5D summary   (Up/Down: history)")
                    .desired_width(w.max(200.0)),
            );
            if self.cmds.focus {
                edit.request_focus();
                self.cmds.focus = false;
            }
            if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                run = true;
                self.cmds.focus = true;
            }
            if edit.has_focus() && !self.cmds.history.is_empty() {
                let (up, down) = ui.input(|i| (i.key_pressed(egui::Key::ArrowUp), i.key_pressed(egui::Key::ArrowDown)));
                let n = self.cmds.history.len();
                if up {
                    let p = self.cmds.hist_pos.map_or(n - 1, |p| p.saturating_sub(1));
                    self.cmds.hist_pos = Some(p);
                    self.cmds.line = self.cmds.history[p].clone();
                } else if down {
                    match self.cmds.hist_pos {
                        Some(p) if p + 1 < n => {
                            self.cmds.hist_pos = Some(p + 1);
                            self.cmds.line = self.cmds.history[p + 1].clone();
                        }
                        _ => {
                            self.cmds.hist_pos = None;
                            self.cmds.line.clear();
                        }
                    }
                }
            }
            if ui.add_enabled(!busy, egui::Button::new(RichText::new("Run").strong().color(ACCENT))).clicked() {
                run = true;
            }
            if busy && ui.button("Stop").clicked() {
                self.job.request_cancel();
            }
        });
        if run && !busy {
            self.run_command(&ctx);
        }

        // Output of the last command.
        let lines: Vec<String> = self.job.with_log(|l| l.get(self.cmds.out_from.min(l.len())..).unwrap_or(&[]).to_vec());
        if !lines.is_empty() {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Output").strong());
                if ui.small_button("Copy").clicked() {
                    ui.ctx().copy_text(lines.join("\n"));
                }
                if ui.small_button("Clear").clicked() {
                    self.cmds.out_from = self.job.with_log(|l| l.len());
                }
            });
            egui::Frame::group(ui.style()).show(ui, |ui| {
                egui::ScrollArea::both()
                    .id_salt("cmd_out")
                    .max_height(260.0)
                    .stick_to_bottom(true)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for l in &lines {
                            ui.label(RichText::new(l).monospace().size(12.0));
                        }
                    });
            });
        }

        // The list.
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("All commands ({})", COMMANDS.len())).strong());
            ui.add(egui::TextEdit::singleline(&mut self.cmds.filter).hint_text("filter").desired_width(220.0));
            if ui.small_button("Copy list").on_hover_text("The whole list as Markdown (COMMANDS.md)").clicked() {
                ui.ctx().copy_text(markdown());
            }
        });
        let f = self.cmds.filter.to_lowercase();
        let mut group = "";
        let mut pick: Option<String> = None;
        for c in COMMANDS.iter().filter(|c| {
            f.is_empty() || c.syntax.to_lowercase().contains(&f) || c.what.to_lowercase().contains(&f) || c.group.to_lowercase().contains(&f)
        }) {
            if c.group != group {
                group = c.group;
                ui.add_space(6.0);
                ui.label(RichText::new(group).size(16.0).strong().color(ACCENT));
                ui.separator();
            }
            let r = ui.add(egui::Label::new(RichText::new(c.syntax).monospace().strong()).sense(egui::Sense::click()));
            if r.on_hover_text("Click: put it in the prompt").clicked() {
                pick = Some(c.syntax.to_string());
            }
            ui.horizontal(|ui| {
                ui.add_space(18.0);
                ui.label(RichText::new(c.what).color(DIM));
            });
            ui.add_space(3.0);
        }
        if let Some(s) = pick {
            // Fill <ID>; keep only the required words (drop [optional] parts).
            let mut out = Vec::new();
            for w in s.split_whitespace() {
                if w.starts_with('[') || w.ends_with(']') || out.last().is_some_and(|l: &String| l.starts_with('[') && !l.ends_with(']')) {
                    continue;
                }
                out.push(w.to_string());
            }
            let mut line = out.join(" ");
            if !id.is_empty() {
                line = line.replace("<ID|dol>", &id).replace("<disc|dol|ID>", &id).replace("<ID>", &id);
            }
            self.cmds.line = line;
            self.cmds.focus = true;
        }
    }

    /// The game `<ID>` stands for: the one picked here, else the one open on the
    /// Debug/Functions page, else the first in the library.
    fn cmd_game_id(&self) -> String {
        if !self.cmds_game.is_empty() {
            return self.cmds_game.clone();
        }
        if let Some(a) = &self.dbg.analysis {
            return a.paths.id.clone();
        }
        self.games.first().map(|g| g.id.clone()).unwrap_or_default()
    }

    fn run_command(&mut self, ctx: &egui::Context) {
        let line = self.cmds.line.trim().to_string();
        let args = split(&line);
        if args.is_empty() {
            return;
        }
        if self.cmds.history.last() != Some(&line) {
            self.cmds.history.push(line.clone());
        }
        self.cmds.hist_pos = None;
        let exe = std::env::current_exe().unwrap_or_else(|_| "GCRecompStudio.exe".into());
        let root = self.root.clone();
        self.cmds.out_from = self.job.with_log(|l| l.len());
        self.start(ctx, &format!("> {line}"), move |c| {
            let mut cmd = Command::new(&exe);
            cmd.arg("--cli").args(&args).env("GCSTUDIO_HOME", &root).current_dir(&root);
            c.run(&mut cmd).map(|_| "finished".to_string())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_and_prefix() {
        assert_eq!(split(r#"GCRecompStudio.exe --cli debug GUNE5D tools mem 0x80000000 layout="u32 a; f32 b""#), vec![
            "debug", "GUNE5D", "tools", "mem", "0x80000000", "layout=u32 a; f32 b"
        ]);
        assert_eq!(split("  recompile  GP7P01 'C:\\out dir' build "), vec!["recompile", "GP7P01", "C:\\out dir", "build"]);
    }

    #[test]
    fn commands_md_is_current() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../COMMANDS.md");
        let have = std::fs::read_to_string(path).unwrap_or_default().replace("\r\n", "\n");
        assert_eq!(have, markdown(), "COMMANDS.md is out of date: run GCRecompStudio.exe --cli help md > COMMANDS.md");
    }

    #[test]
    fn every_cli_command_is_listed() {
        for k in ["help", "deps", "get", "index", "disc", "import", "symbols", "mapsyms", "port", "decompile", "recompile", "nwiirecomp", "report", "debug"] {
            assert!(COMMANDS.iter().any(|c| c.syntax.split_whitespace().next() == Some(k)), "{k} missing");
        }
    }
}
