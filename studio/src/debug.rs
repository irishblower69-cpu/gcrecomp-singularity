//! Debug page and `--cli debug`: everything known about one game's code in one
//! place, for people (the Debug page) and for AI agents / scripts (JSON).
//!
//! Static data, read from what the other pages produced:
//!   library\<ID>\symbols.txt                 names, sections, sizes
//!   <rec_out>\<ID>-recompiled\rust\src\lib.rs generated Rust (one fn per function)
//!   <rec_out>\<ID>-recompiled\sdk_report.txt  SDK functions the runtime doesn't replace
//!   <dec_out>\<ID>-decomp\build\<ID>\asm\    assembly (decomp-toolkit)
//!   <dec_out>\<ID>-decomp\c\functions\       C pseudocode (Ghidra)
//!   library\<ID>\sys\main.dol                 the original machine code
//!
//! Run data: game.exe started with debug switches; its log is saved under
//! <ID>-recompiled\debug\ and sorted into issues (missing functions, illegal
//! instructions, panics with the function they happened in, OSPanic, disc
//! files not found, ...), each pointing at a function where possible.

use crate::jobs::Ctx;
use crate::library::Game;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// ------------------------------------------------------------------ paths --

/// Where each piece of a game's data lives.
#[derive(Clone, Debug)]
pub struct Paths {
    pub id: String,
    pub title: String,
    pub game_dir: PathBuf,
    pub dol: PathBuf,
    pub symbols: Option<PathBuf>,
    pub rec_dir: PathBuf,
    pub lib_rs: PathBuf,
    pub sdk_report: PathBuf,
    pub pc_dir: PathBuf,
    pub game_exe: PathBuf,
    pub asm_dir: PathBuf,
    pub c_dir: PathBuf,
    pub logs_dir: PathBuf,
}

impl Paths {
    pub fn new(game: &Game, rec_out: &Path, dec_out: &Path) -> Self {
        // The Recompile folder may have been changed since this game was
        // recompiled: then use the studio's usual folders that have its code.
        let name = format!("{}-recompiled", game.id);
        let has_code = |d: &Path| d.join(&name).join("rust/src/lib.rs").is_file();
        let root = crate::studio_root();
        let rec_out = if has_code(rec_out) {
            rec_out.to_path_buf()
        } else {
            [root.join("projects"), root.join("game-builds")]
                .into_iter()
                .find(|d| has_code(d))
                .unwrap_or_else(|| rec_out.to_path_buf())
        };
        let rec_dir = rec_out.join(&name);
        let decomp = dec_out.join(format!("{}-decomp", game.id));
        Paths {
            id: game.id.clone(),
            title: game.title.clone(),
            game_dir: game.dir.clone(),
            dol: game.dol(),
            symbols: game.symbols.clone().filter(|p| p.is_file()),
            lib_rs: rec_dir.join("rust/src/lib.rs"),
            sdk_report: rec_dir.join("sdk_report.txt"),
            pc_dir: crate::ops::game_build_dir(&crate::studio_root(), &rec_dir, &game.id, &game.title),
            game_exe: crate::ops::game_build_dir(&crate::studio_root(), &rec_dir, &game.id, &game.title).join("game.exe"),
            logs_dir: rec_dir.join("debug"),
            asm_dir: decomp.join("build").join(&game.id).join("asm"),
            c_dir: decomp.join("c").join("functions"),
            rec_dir,
        }
    }

    pub fn to_json(&self) -> Value {
        let p = |p: &Path| json!({ "path": p.display().to_string(), "exists": p.exists() });
        json!({
            "game_dir": p(&self.game_dir),
            "dol": p(&self.dol),
            "symbols": self.symbols.as_ref().map(|s| p(s)),
            "lib_rs": p(&self.lib_rs),
            "sdk_report": p(&self.sdk_report),
            "game_exe": p(&self.game_exe),
            "asm_dir": p(&self.asm_dir),
            "c_dir": p(&self.c_dir),
            "logs_dir": p(&self.logs_dir),
            "recompile_dir": p(&self.rec_dir),
        })
    }
}

// -------------------------------------------------------------- functions --

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash, PartialOrd, Ord)]
pub enum Status {
    /// Translated to Rust.
    Recompiled,
    /// Replaced by the runtime's own implementation (HLE) when the game runs.
    Hle,
    /// The recompiler emitted an empty stub: translation failed.
    Stub,
    /// In symbols.txt but not in the generated code (the recompiler never found it).
    Missing,
    /// No generated code yet (the game hasn't been recompiled).
    NotBuilt,
}

impl Status {
    pub const ALL: [Status; 5] = [
        Status::Recompiled,
        Status::Hle,
        Status::Stub,
        Status::Missing,
        Status::NotBuilt,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Status::Recompiled => "recompiled",
            Status::Hle => "hle",
            Status::Stub => "stub",
            Status::Missing => "missing",
            Status::NotBuilt => "not-built",
        }
    }

    pub fn parse(s: &str) -> Option<Status> {
        Status::ALL.into_iter().find(|x| x.label() == s)
    }
}

#[derive(Clone, Debug)]
pub struct Func {
    pub addr: u32,
    pub name: String,
    /// Size in bytes (symbols.txt, else up to the next function).
    pub size: u32,
    pub section: String,
    pub status: Status,
    /// Rust identifier in lib.rs.
    pub ident: Option<String>,
    /// Byte range of its Rust code in lib.rs.
    pub span: Option<(usize, usize)>,
    pub callees: Vec<u32>,
    /// Calls through a register (bctrl / function pointers).
    pub indirect: u32,
    /// Words that didn't decode as instructions (data inside code).
    pub illegal: u32,
    pub rust_lines: u32,
}

impl Func {
    fn json_short(&self) -> Value {
        json!({
            "addr": hex(self.addr),
            "name": self.name,
            "size": self.size,
            "section": self.section,
            "status": self.status.label(),
            "callees": self.callees.len(),
            "indirect_calls": self.indirect,
            "illegal_words": self.illegal,
            "rust_lines": self.rust_lines,
        })
    }
}

// ----------------------------------------------------------------- issues --

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub enum Severity {
    Error,
    Warning,
    Info,
}

impl Severity {
    pub fn label(self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Info => "info",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Issue {
    pub severity: Severity,
    /// Short machine-readable kind, e.g. "missing-function", "crash".
    pub kind: &'static str,
    /// Address the issue is about (a function start or an address inside one).
    pub addr: Option<u32>,
    pub message: String,
    /// How often it was seen (identical issues are merged).
    pub count: u32,
    /// "static" (from the generated code) or "run" (from a game log).
    pub source: &'static str,
    /// What to try.
    pub hint: &'static str,
}

impl Issue {
    fn new(sev: Severity, kind: &'static str, addr: Option<u32>, msg: String, source: &'static str) -> Self {
        Issue {
            severity: sev,
            kind,
            addr,
            message: msg,
            count: 1,
            source,
            hint: hint(kind),
        }
    }
}

fn hint(kind: &str) -> &'static str {
    match kind {
        "not-recompiled-yet" => "Recompile the game (Rust only is enough for the code view; build game.exe to run it).",
        "no-symbols" => "Decompile with decomp-toolkit (or import a decomp project) so functions get real names and the runtime can replace SDK functions.",
        "no-game-exe" => "Recompile with 'Build native executable' to run the game from here.",
        "stub" => "The recompiler couldn't translate this function. Check its assembly for unsupported instructions; fix the decoder/codegen in gcrecomp-core and recompile.",
        "not-code" => "decomp-toolkit split a table of branch words into 4-byte functions. Nothing calls them (main.dol or the REL modules) and they branch into data, so they're left out of the counts.",
        "not-in-code" => "symbols.txt has this function but the recompiler never emitted it. Check that it lies in a code section and that splits.txt covers it.",
        "data-in-code" => "Words in this function don't decode as instructions. Usually data (jump tables, literal pools) inside .text; if the game runs into them, the function's bounds are wrong.",
        "sdk-gap" => "This SDK function runs as recompiled game code instead of a runtime replacement. Fine unless it touches hardware the runtime doesn't emulate.",
        "missing-function" => "The game called an address with no recompiled function. If it's a real function, add it to symbols.txt (or fix splits) and recompile; 0x00000000 means a null function pointer, usually from an earlier failure.",
        "illegal-instruction" => "Execution reached a word that isn't an instruction: wrong function bounds or a bad jump. Look at the caller and the last functions in the trace.",
        "crash" => "Rust panic inside this function. Open its Rust code and the panic message; often an out-of-range memory access from a bad pointer.",
        "os-panic" => "The game itself called OSPanic (an assert failed). Read the message; it names the game's source file and line.",
        "hle-symbol" => "The runtime wanted to call a game function by name that isn't in this build's symbols.",
        "dvd-file" => "The game opened a disc file that doesn't exist on the mounted disc image: wrong or modified disc, or a bad path.",
        "dvd" => "A disc read went past the end of the image: wrong disc image or truncated dump.",
        "boot" => "Boot problem: check the disc image and that the build matches it.",
        "game-message" => "The game's own debug output reported an error (OSReport). It names the game subsystem; look up the message in the game's code (Ghidra C / strings) to see which function prints it.",
        "hot-loop" => "Most-called functions in the last profiler sample. If the game hangs, it's usually spinning here waiting for hardware (an interrupt, DVD, GX) the runtime doesn't deliver.",
        _ => "",
    }
}

// --------------------------------------------------------------- analysis --

pub struct Analysis {
    pub paths: Paths,
    pub funcs: Vec<Func>,
    by_addr: HashMap<u32, usize>,
    /// Function starts, sorted, for "which function contains this address".
    starts: Vec<(u32, usize)>,
    pub callers: HashMap<u32, Vec<u32>>,
    lib: Arc<String>,
    pub static_issues: Vec<Issue>,
    pub run: Option<RunReport>,
    /// Section of each loaded symbol name, for HLE status.
    pub has_symbols: bool,
    /// symbols.txt "functions" left out because they aren't code: one `b`
    /// into a data section, never emitted by the recompiler.
    pub dead_stubs: Vec<u32>,
    /// Addresses the dispatcher (`0x800XXXXXu32 => ...`) handles, found once.
    dispatch: std::sync::OnceLock<HashSet<u32>>,
}

/// A one-instruction "function" whose only instruction is `b` into a
/// section that isn't code (decomp-toolkit splits tables of such words into
/// 4-byte functions; nothing calls them and they can't run).
fn dead_stub(dol: &crate::symmatch::Dol, f: &Func) -> bool {
    if f.status != Status::Missing || f.size > 4 {
        return false;
    }
    let Some(w) = dol.word(f.addr) else { return false };
    if w >> 26 != 18 || w & 3 != 0 {
        return false;
    }
    let off = ((w & 0x03FF_FFFC) as i32) << 6 >> 6;
    let t = f.addr.wrapping_add(off as u32);
    dol.word(t).is_none()
}

/// One game run's log, sorted.
#[derive(Clone, Debug, Default)]
pub struct RunReport {
    pub log: PathBuf,
    pub lines: usize,
    pub issues: Vec<Issue>,
    /// Last functions entered (GCRECOMP_TRACE).
    pub trace_tail: Vec<u32>,
    /// Last profiler sample: (function, calls).
    pub hot: Vec<(u32, u32)>,
    pub exit: Option<String>,
    pub screenshots: Vec<PathBuf>,
    /// Addresses the game called that have no recompiled function:
    /// (target, caller, times seen).
    pub missing_targets: Vec<(u32, u32, u32)>,
    /// GCRECOMP_WATCH entries: (function, hit number, caller, registers).
    pub watch: Vec<(u32, u32, u32, String)>,
    /// Function GCRECOMP_WATCH asked for, and whether game.exe armed it.
    pub watch_requested: Option<u32>,
    pub watch_armed: bool,
}

fn hex(a: u32) -> String {
    format!("0x{a:08X}")
}

/// "0x80003100", "80003100" or "0X80003100" -> address.
pub fn parse_addr(s: &str) -> Option<u32> {
    let t = s.trim();
    let t = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).unwrap_or(t);
    if t.len() == 8 {
        u32::from_str_radix(t, 16).ok()
    } else {
        None
    }
}

/// First "0x????????" in a string, from `from`.
fn hex_after(s: &str, from: usize) -> Option<(u32, usize)> {
    let b = s.as_bytes();
    let mut i = from;
    while let Some(p) = s.get(i..).and_then(|r| r.find("0x")) {
        let at = i + p + 2;
        if at + 8 <= b.len() && b[at..at + 8].iter().all(u8::is_ascii_hexdigit) {
            let v = u32::from_str_radix(&s[at..at + 8], 16).ok()?;
            return Some((v, at + 8));
        }
        i = at;
    }
    None
}

/// symbols.txt (decomp-toolkit): `name = .text:0x80003100; // type:function size:0x24 ...`
fn read_symbols(path: &Path) -> Vec<(u32, String, String, u32)> {
    let text = fs::read_to_string(path).unwrap_or_default();
    let mut out = Vec::new();
    for l in text.lines() {
        let Some((name, rest)) = l.split_once(" = ") else { continue };
        let Some((loc, comment)) = rest.split_once(';') else { continue };
        if !comment.contains("type:function") {
            continue;
        }
        let Some((section, addr)) = loc.split_once(':') else { continue };
        let Some(addr) = parse_addr(addr) else { continue };
        let size = comment
            .split_whitespace()
            .find_map(|w| w.strip_prefix("size:"))
            .and_then(|v| u32::from_str_radix(v.trim_start_matches("0x"), 16).ok())
            .unwrap_or(0);
        out.push((addr, name.trim().to_string(), section.trim().to_string(), size));
    }
    out
}

/// Address encoded at the end of a generated function name: `name_80003100`
/// or `name_0x80003100`.
fn ident_addr(ident: &str) -> Option<u32> {
    let tail = ident.get(ident.len().checked_sub(8)?..)?;
    let v = u32::from_str_radix(tail, 16).ok()?;
    (v >= 0x8000_0000).then_some(v)
}

struct LibFn {
    ident: String,
    addr: u32,
    span: (usize, usize),
    stub: bool,
}

/// Every `pub fn` in lib.rs with its address and byte range.
fn scan_lib(lib: &str) -> Vec<LibFn> {
    let mut starts: Vec<(usize, &str)> = Vec::new();
    let mut pos = 0;
    for line in lib.split_inclusive('\n') {
        if line.starts_with("pub fn ") || line.starts_with("pub static ") || line.starts_with("pub const ") {
            starts.push((pos, line));
        }
        pos += line.len();
    }
    let mut out = Vec::new();
    for (i, (at, line)) in starts.iter().enumerate() {
        let Some(rest) = line.strip_prefix("pub fn ") else { continue };
        let ident: String = rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
        let Some(addr) = ident_addr(&ident) else { continue };
        let end = starts.get(i + 1).map(|s| s.0).unwrap_or(lib.len());
        out.push(LibFn {
            stub: line.contains("_ctx: &mut CpuContext"),
            ident,
            addr,
            span: (*at, end),
        });
    }
    out
}

/// Direct callees (`ident(ctx, memory)`), indirect calls and illegal words of
/// one function's Rust code.
fn body_facts(body: &str, by_ident: &HashMap<&str, u32>) -> (Vec<u32>, u32, u32) {
    let mut callees = Vec::new();
    let mut seen = HashSet::new();
    for (i, _) in body.match_indices("(ctx, memory)") {
        let pre = &body[..i];
        let start = pre
            .rfind(|c: char| !(c.is_alphanumeric() || c == '_'))
            .map(|p| p + 1)
            .unwrap_or(0);
        let id = &pre[start..];
        if let Some(&a) = by_ident.get(id) {
            if seen.insert(a) {
                callees.push(a);
            }
        }
    }
    let indirect = body.matches("call_function_by_address(").count() as u32;
    let illegal = body.matches("runtime::illegal(").count() as u32;
    (callees, indirect, illegal)
}

impl Analysis {
    pub fn load(paths: Paths, hle_names: &std::collections::BTreeSet<String>) -> Analysis {
        let lib = Arc::new(fs::read_to_string(&paths.lib_rs).unwrap_or_default());
        let built = !lib.is_empty();
        let syms = paths.symbols.as_deref().map(read_symbols).unwrap_or_default();
        let libfns = scan_lib(&lib);
        let by_ident: HashMap<&str, u32> = libfns.iter().map(|f| (f.ident.as_str(), f.addr)).collect();

        let mut map: BTreeMap<u32, Func> = BTreeMap::new();
        for (addr, name, section, size) in &syms {
            map.entry(*addr).or_insert(Func {
                addr: *addr,
                name: name.clone(),
                size: *size,
                section: section.clone(),
                status: if built { Status::Missing } else { Status::NotBuilt },
                ident: None,
                span: None,
                callees: Vec::new(),
                indirect: 0,
                illegal: 0,
                rust_lines: 0,
            });
        }
        for lf in &libfns {
            let body = &lib[lf.span.0..lf.span.1];
            let (callees, indirect, illegal) = body_facts(body, &by_ident);
            let f = map.entry(lf.addr).or_insert_with(|| Func {
                addr: lf.addr,
                // fn_80003100_80003100 -> fn_80003100
                name: lf
                    .ident
                    .strip_suffix(&format!("_{:08X}", lf.addr))
                    .or_else(|| lf.ident.strip_suffix(&format!("_0x{:08X}", lf.addr)))
                    .unwrap_or(&lf.ident)
                    .to_string(),
                size: 0,
                section: String::new(),
                status: Status::Recompiled,
                ident: None,
                span: None,
                callees: Vec::new(),
                indirect: 0,
                illegal: 0,
                rust_lines: 0,
            });
            f.status = if lf.stub { Status::Stub } else { Status::Recompiled };
            f.ident = Some(lf.ident.clone());
            f.span = Some(lf.span);
            f.callees = callees;
            f.indirect = indirect;
            f.illegal = illegal;
            f.rust_lines = body.lines().count() as u32;
        }
        for f in map.values_mut() {
            if hle_names.contains(&f.name) && f.status != Status::NotBuilt {
                f.status = Status::Hle;
            }
        }
        let mut funcs: Vec<Func> = map.into_values().collect();
        let mut dead_stubs = Vec::new();
        if let Ok(dol) = crate::symmatch::Dol::load(&paths.dol) {
            funcs.retain(|f| {
                let dead = dead_stub(&dol, f);
                if dead {
                    dead_stubs.push(f.addr);
                }
                !dead
            });
        }
        // Sizes for functions symbols.txt didn't size: up to the next one.
        for i in 0..funcs.len() {
            if funcs[i].size == 0 {
                if let Some(n) = funcs.get(i + 1) {
                    funcs[i].size = (n.addr - funcs[i].addr).min(0x10000);
                }
            }
        }
        let by_addr: HashMap<u32, usize> = funcs.iter().enumerate().map(|(i, f)| (f.addr, i)).collect();
        let starts: Vec<(u32, usize)> = funcs.iter().enumerate().map(|(i, f)| (f.addr, i)).collect();
        let mut callers: HashMap<u32, Vec<u32>> = HashMap::new();
        for f in &funcs {
            for c in &f.callees {
                callers.entry(*c).or_default().push(f.addr);
            }
        }
        let mut a = Analysis {
            dead_stubs,
            dispatch: Default::default(),
            has_symbols: !syms.is_empty(),
            paths,
            funcs,
            by_addr,
            starts,
            callers,
            lib,
            static_issues: Vec::new(),
            run: None,
        };
        a.static_issues = a.find_static_issues();
        a.run = a.latest_log().map(|p| a.parse_log(&p));
        a
    }

    fn find_static_issues(&self) -> Vec<Issue> {
        let mut v = Vec::new();
        let s = |sev, kind, addr, msg: String| Issue::new(sev, kind, addr, msg, "static");
        if self.lib.is_empty() {
            v.push(s(
                Severity::Error,
                "not-recompiled-yet",
                None,
                format!("No generated code at {}", self.paths.lib_rs.display()),
            ));
        }
        if !self.has_symbols {
            v.push(s(
                Severity::Warning,
                "no-symbols",
                None,
                "No symbols.txt: function names are generic and SDK functions can't be replaced".into(),
            ));
        }
        if !self.lib.is_empty() && !self.paths.game_exe.is_file() {
            v.push(s(
                Severity::Info,
                "no-game-exe",
                None,
                format!("No native build at {}", self.paths.game_exe.display()),
            ));
        }
        if !self.dead_stubs.is_empty() {
            v.push(s(
                Severity::Info,
                "not-code",
                None,
                format!(
                    "{} symbols.txt functions left out: each is one branch into data, never called (e.g. 0x{:08X})",
                    self.dead_stubs.len(),
                    self.dead_stubs[0]
                ),
            ));
        }
        for f in &self.funcs {
            match f.status {
                Status::Stub => v.push(s(
                    Severity::Error,
                    "stub",
                    Some(f.addr),
                    format!("{} was not translated (empty stub)", f.name),
                )),
                Status::Missing if f.section.contains("text") || f.section.contains("init") => v.push(s(
                    Severity::Warning,
                    "not-in-code",
                    Some(f.addr),
                    format!("{} ({}) has no generated code", f.name, f.section),
                )),
                _ => {}
            }
            if f.illegal > 0 {
                v.push(s(
                    Severity::Info,
                    "data-in-code",
                    Some(f.addr),
                    format!("{}: {} word(s) that aren't instructions", f.name, f.illegal),
                ));
            }
        }
        if let Ok(rep) = fs::read_to_string(&self.paths.sdk_report) {
            for l in rep.lines().filter(|l| l.contains("runs as recompiled code")) {
                let name = l.split(": ").nth(1).and_then(|r| r.split_whitespace().next()).unwrap_or("");
                let addr = self.funcs.iter().find(|f| f.name == name).map(|f| f.addr);
                v.push(s(Severity::Info, "sdk-gap", addr, l.trim().to_string()));
            }
        }
        v
    }

    pub fn func(&self, addr: u32) -> Option<&Func> {
        self.by_addr.get(&addr).map(|&i| &self.funcs[i])
    }

    /// The function containing `addr`.
    pub fn func_at(&self, addr: u32) -> Option<&Func> {
        let i = self.starts.partition_point(|s| s.0 <= addr).checked_sub(1)?;
        let f = &self.funcs[self.starts[i].1];
        (addr < f.addr + f.size.max(4)).then_some(f)
    }

    /// Function by address ("0x80003100"), exact name, or address inside one.
    pub fn find(&self, key: &str) -> Option<&Func> {
        if let Some(a) = parse_addr(key) {
            return self.func(a).or_else(|| self.func_at(a));
        }
        self.funcs
            .iter()
            .find(|f| f.name == key)
            .or_else(|| self.funcs.iter().find(|f| f.name.eq_ignore_ascii_case(key)))
    }

    pub fn label(&self, addr: u32) -> String {
        match self.func_at(addr) {
            Some(f) if f.addr == addr => format!("{} ({})", f.name, hex(addr)),
            Some(f) => format!("{}+0x{:X} ({})", f.name, addr - f.addr, hex(addr)),
            None => hex(addr),
        }
    }

    pub fn rust_of(&self, f: &Func) -> Option<&str> {
        f.span.map(|(a, b)| &self.lib[a..b])
    }

    /// decomp-toolkit assembly of a function (`.fn name, ...` .. `.endfn name`).
    pub fn asm_of(&self, f: &Func) -> Option<String> {
        let dir = &self.paths.asm_dir;
        if !dir.is_dir() {
            return None;
        }
        let needle = format!(".fn {},", f.name);
        let end = format!(".endfn {}", f.name);
        let mut stack = vec![dir.clone()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).ok()?.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.extension().is_some_and(|x| x == "s") {
                    let Ok(text) = fs::read_to_string(&p) else { continue };
                    if let Some(a) = text.find(&needle) {
                        let b = text[a..].find(&end).map(|b| a + b + end.len()).unwrap_or(text.len());
                        return Some(format!("// {}\n{}", p.display(), &text[a..b]));
                    }
                }
            }
        }
        None
    }

    /// Ghidra C pseudocode (`c\functions\<ADDR>_<name>.c`).
    pub fn c_of(&self, f: &Func) -> Option<String> {
        let want = format!("{:08x}", f.addr);
        for e in fs::read_dir(&self.paths.c_dir).ok()?.flatten() {
            let n = e.file_name().to_string_lossy().to_lowercase();
            if n.starts_with(&want) || n.starts_with(&format!("0x{want}")) {
                return fs::read_to_string(e.path()).ok();
            }
        }
        None
    }

    /// The function's original machine code from main.dol, as hex words.
    pub fn words_of(&self, f: &Func) -> Option<String> {
        let dol = fs::read(&self.paths.dol).ok()?;
        let (base, img) = crate::ops::flat_image(&dol)?;
        let start = f.addr.checked_sub(base)? as usize;
        let size = f.size.clamp(4, 0x4000) as usize;
        let bytes = img.get(start..(start + size).min(img.len()))?;
        let mut s = String::new();
        for (i, w) in bytes.chunks(4).enumerate() {
            if w.len() < 4 {
                break;
            }
            s += &format!(
                "{:08X}: {:02X}{:02X}{:02X}{:02X}\n",
                f.addr + i as u32 * 4,
                w[0],
                w[1],
                w[2],
                w[3]
            );
        }
        Some(s)
    }

    pub fn issues(&self) -> Vec<&Issue> {
        let mut v: Vec<&Issue> = self
            .run
            .iter()
            .flat_map(|r| r.issues.iter())
            .chain(self.static_issues.iter())
            .collect();
        v.sort_by_key(|i| i.severity);
        v
    }

    pub fn issues_for(&self, f: &Func) -> Vec<&Issue> {
        self.issues()
            .into_iter()
            .filter(|i| i.addr.is_some_and(|a| a == f.addr || self.func_at(a).is_some_and(|g| g.addr == f.addr)))
            .collect()
    }

    pub fn count(&self, s: Status) -> usize {
        self.funcs.iter().filter(|f| f.status == s).count()
    }

    pub fn latest_log(&self) -> Option<PathBuf> {
        let mut v: Vec<PathBuf> = fs::read_dir(&self.paths.logs_dir)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "log"))
            .collect();
        v.sort();
        v.pop()
    }

    pub fn reload_run(&mut self) {
        self.run = self.latest_log().map(|p| self.parse_log(&p));
    }

    /// Sorts one game.exe log into issues.
    pub fn parse_log(&self, path: &Path) -> RunReport {
        let text = fs::read_to_string(path).unwrap_or_default();
        let mut rep = RunReport {
            log: path.to_path_buf(),
            lines: text.lines().count(),
            ..Default::default()
        };
        let mut merged: Vec<Issue> = Vec::new();
        let mut add = |sev, kind: &'static str, addr: Option<u32>, msg: String| {
            if let Some(i) = merged.iter_mut().find(|i| i.kind == kind && i.addr == addr && (addr.is_some() || i.message == msg)) {
                i.count += 1;
            } else {
                merged.push(Issue::new(sev, kind, addr, msg, "run"));
            }
        };
        let mut trace = std::collections::VecDeque::new();
        for raw in text.lines() {
            let line = crate::jobs::strip_ansi(raw);
            if let Some(h) = line.strip_prefix("[run]") {
                if let Some(p) = h.find("GCRECOMP_WATCH=") {
                    rep.watch_requested = u32::from_str_radix(h[p + 15..].split_whitespace().next().unwrap_or(""), 16).ok();
                }
                continue;
            }
            if line.contains("WATCH armed") {
                rep.watch_armed = true;
                continue;
            }
            if let Some(e) = line.strip_prefix("[exit]") {
                rep.exit = Some(e.trim().to_string());
                continue;
            }
            // env_logger: "[2026-12-14T18:00:00Z WARN  target] message"
            let (level, target, msg) = match line.strip_prefix('[').and_then(|r| r.split_once("] ")) {
                Some((head, msg)) => {
                    let mut w = head.split_whitespace();
                    let _ts = w.next();
                    (w.next().unwrap_or("").to_string(), w.next().unwrap_or("").to_string(), msg.to_string())
                }
                None => (String::new(), String::new(), line.clone()),
            };
            if let Some(p) = msg.find("TRACE[") {
                if let Some((a, _)) = hex_after(&msg, p) {
                    trace.push_back(a);
                    if trace.len() > 64 {
                        trace.pop_front();
                    }
                }
                continue;
            }
            if let Some(p) = msg.find("WATCH 0x") {
                if let Some((f, end)) = hex_after(&msg, p) {
                    let n = msg[end..].trim_start().strip_prefix('#').and_then(|r| r.split_whitespace().next()).and_then(|v| v.parse().ok()).unwrap_or(0);
                    let from = msg.find(" from ").and_then(|q| hex_after(&msg, q)).map(|x| x.0).unwrap_or(0);
                    let regs = msg.find(" r3=").map(|q| msg[q + 1..].to_string()).unwrap_or_default();
                    rep.watch.push((f, n, from, regs));
                }
                continue;
            }
            if msg.starts_with("[profile]") {
                rep.hot = msg
                    .split("top ")
                    .nth(1)
                    .unwrap_or("")
                    .split_whitespace()
                    .filter_map(|t| {
                        let (a, n) = t.split_once('x')?;
                        Some((u32::from_str_radix(a, 16).ok()?, n.parse().ok()?))
                    })
                    .collect();
                continue;
            }
            if let Some(p) = msg.find("missing function 0x") {
                let a = hex_after(&msg, p).map(|x| x.0);
                let from = a.and_then(|_| hex_after(&msg, p + 27)).map(|x| x.0);
                if let Some(t) = a {
                    match rep.missing_targets.iter_mut().find(|m| m.0 == t && m.1 == from.unwrap_or(0)) {
                        Some(m) => m.2 += 1,
                        None => rep.missing_targets.push((t, from.unwrap_or(0), 1)),
                    }
                }
                let m = match from {
                    Some(f) => format!("call to {} from {}", hex(a.unwrap_or(0)), self.label(f)),
                    None => msg.clone(),
                };
                add(Severity::Error, "missing-function", from.or(a), m);
            } else if let Some(p) = msg.find("illegal instruction") {
                let at = msg.find(" at ").and_then(|q| hex_after(&msg, q)).map(|x| x.0);
                let _ = p;
                add(Severity::Error, "illegal-instruction", at, format!("{} in {}", msg, at.map(|a| self.label(a)).unwrap_or_default()));
            } else if msg.contains("in function 0x") && (msg.contains("PANIC") || msg.contains("panicked")) {
                let a = msg.find("in function 0x").and_then(|q| hex_after(&msg, q)).map(|x| x.0);
                add(Severity::Error, "crash", a, format!("{} [{}]", msg, a.map(|a| self.label(a)).unwrap_or_default()));
            } else if target.contains("OSPanic") {
                add(Severity::Error, "os-panic", None, msg.clone());
            } else if msg.contains("HLE: no recompiled symbol") {
                add(Severity::Warning, "hle-symbol", None, msg.clone());
            } else if msg.starts_with("DVDOpen(") {
                add(Severity::Warning, "dvd-file", None, msg.clone());
            } else if msg.contains("DVD read past end") {
                add(Severity::Warning, "dvd", None, "DVD read past the end of the disc image".into());
            } else if msg.starts_with("[boot]") || msg.contains("disc image") && level == "ERROR" {
                add(Severity::Error, "boot", None, msg.clone());
            } else if target.ends_with("::console") && (msg.contains("ERROR") || msg.contains("error")) {
                add(Severity::Warning, "game-message", None, msg.trim().to_string());
            } else if level == "ERROR" || line.contains("panicked at") {
                add(Severity::Error, "error", None, msg.clone());
            } else if level == "WARN" {
                add(Severity::Warning, "warning", None, msg.clone());
            }
        }
        if !rep.hot.is_empty() {
            let top: Vec<String> = rep.hot.iter().take(5).map(|(a, n)| format!("{} x{n}", self.label(*a))).collect();
            add(Severity::Info, "hot-loop", rep.hot.first().map(|h| h.0), top.join(", "));
        }
        rep.trace_tail = trace.into_iter().collect();
        let shots = path.with_extension("shots");
        if let Ok(rd) = fs::read_dir(&shots) {
            rep.screenshots = rd.flatten().map(|e| e.path()).collect();
            rep.screenshots.sort();
        }
        merged.sort_by_key(|i| i.severity);
        rep.issues = merged;
        rep
    }

    // ----------------------------------------------------------- JSON --

    pub fn summary_json(&self) -> Value {
        let mut counts = serde_json::Map::new();
        for s in Status::ALL {
            counts.insert(s.label().into(), json!(self.count(s)));
        }
        let issues = self.issues();
        let mut kinds: BTreeMap<&str, usize> = BTreeMap::new();
        for i in &issues {
            *kinds.entry(i.kind).or_default() += 1;
        }
        json!({
            "game": { "id": self.paths.id, "title": self.paths.title },
            "paths": self.paths.to_json(),
            "functions": { "total": self.funcs.len(), "by_status": counts },
            "issues": {
                "errors": issues.iter().filter(|i| i.severity == Severity::Error).count(),
                "warnings": issues.iter().filter(|i| i.severity == Severity::Warning).count(),
                "info": issues.iter().filter(|i| i.severity == Severity::Info).count(),
                "by_kind": kinds,
            },
            "last_run": self.run.as_ref().map(|r| self.run_json(r)),
        })
    }

    pub fn issue_json(&self, i: &Issue) -> Value {
        json!({
            "severity": i.severity.label(),
            "kind": i.kind,
            "source": i.source,
            "addr": i.addr.map(hex),
            "function": i.addr.and_then(|a| self.func_at(a)).map(|f| f.name.clone()),
            "message": i.message,
            "count": i.count,
            "hint": i.hint,
        })
    }

    pub fn run_json(&self, r: &RunReport) -> Value {
        json!({
            "log": r.log.display().to_string(),
            "lines": r.lines,
            "exit": r.exit,
            "issues": r.issues.iter().map(|i| self.issue_json(i)).collect::<Vec<_>>(),
            "trace_tail": r.trace_tail.iter().map(|a| self.label(*a)).collect::<Vec<_>>(),
            "hot": r.hot.iter().map(|(a, n)| json!({ "function": self.label(*a), "calls": n })).collect::<Vec<_>>(),
            "screenshots": r.screenshots.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
        })
    }

    pub fn function_json(&self, f: &Func, with_code: bool) -> Value {
        let mut v = f.json_short();
        let names = |list: &[u32]| list.iter().map(|a| self.label(*a)).collect::<Vec<_>>();
        v["callees"] = json!(names(&f.callees));
        v["callers"] = json!(names(self.callers.get(&f.addr).map(Vec::as_slice).unwrap_or(&[])));
        v["issues"] = json!(self.issues_for(f).into_iter().map(|i| self.issue_json(i)).collect::<Vec<_>>());
        if with_code {
            v["rust"] = json!(self.rust_of(f));
            v["asm"] = json!(self.asm_of(f));
            v["c"] = json!(self.c_of(f));
            v["machine_code"] = json!(self.words_of(f));
        }
        v
    }
}

// -------------------------------------------------------------------- run --

/// Debug switches of the generic runtime (studio\play), for the Run panel and
/// `--cli debug run`. (env var, value when on, what it does)
pub const SWITCHES: &[(&str, &str, &str)] = &[
    ("GCRECOMP_TRACE", "5000", "Log the first N function entries (call trace; the Debug page shows the last 64)"),
    ("GCRECOMP_PROFILE", "1", "Every 2 s log the most-called functions (finds the loop a hang spins in)"),
    ("GCRECOMP_NO_HLE", "1", "Run SDK functions as recompiled game code instead of the runtime's replacements"),
    ("GCRECOMP_NO_THREADS", "1", "Run game threads without the scheduler"),
    ("GCRECOMP_FAST_DVD", "1", "Complete disc reads instantly"),
    ("GCRECOMP_NO_EFB_COPY", "1", "Skip EFB copies (render-to-texture)"),
    ("GCRECOMP_NODEPTH", "1", "Disable depth testing"),
    ("GCRECOMP_NO_CARD", "1", "No memory card inserted"),
];

#[derive(Clone, Debug, Default)]
pub struct RunOptions {
    /// Stop the game after this many seconds (0 = when it closes).
    pub seconds: u32,
    /// Env vars from SWITCHES to set (by name), or NAME=VALUE.
    pub switches: Vec<String>,
    /// GCRECOMP_AUTOPRESS script, e.g. "600:START,900:A" (PADRead poll:button).
    pub autopress: String,
    /// Save a screenshot every 300 frames.
    pub screenshots: bool,
    /// RUST_LOG filter, e.g. "debug" (default "info").
    pub log_level: String,
    /// Give the run a debug-tools folder (run-<t>.tools beside the log):
    /// GCRECOMP_TOOLS_DIR, read by Debug > Tools.
    pub tools: bool,
}

/// Runs game.exe with the options, saves its log, returns the log's path.
pub fn run(ctx: &Ctx, paths: &Paths, o: &RunOptions) -> Result<PathBuf, String> {
    if !paths.game_exe.is_file() {
        return Err(format!(
            "No game.exe at {}. Recompile with 'Build native executable' first.",
            paths.game_exe.display()
        ));
    }
    fs::create_dir_all(&paths.logs_dir).map_err(|e| e.to_string())?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let log_path = paths.logs_dir.join(format!("run-{stamp}.log"));
    let mut cmd = Command::new(&paths.game_exe);
    cmd.current_dir(&paths.pc_dir)
        .env("RUST_LOG", if o.log_level.is_empty() { "info" } else { &o.log_level })
        .env("RUST_BACKTRACE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut shown = Vec::new();
    for s in &o.switches {
        let (k, v) = match s.split_once('=') {
            Some((k, v)) => (k.to_string(), v.to_string()),
            None => {
                let v = SWITCHES.iter().find(|x| x.0 == s).map(|x| x.1).unwrap_or("1");
                (s.clone(), v.to_string())
            }
        };
        shown.push(format!("{k}={v}"));
        cmd.env(k, v);
    }
    if !o.autopress.trim().is_empty() {
        cmd.env("GCRECOMP_AUTOPRESS", o.autopress.trim());
        shown.push(format!("GCRECOMP_AUTOPRESS={}", o.autopress.trim()));
    }
    if o.tools {
        let td = log_path.with_extension("tools");
        fs::create_dir_all(&td).map_err(|e| e.to_string())?;
        cmd.env("GCRECOMP_TOOLS_DIR", &td);
        shown.push("tools".into());
    }
    if o.screenshots {
        let shots = log_path.with_extension("shots");
        fs::create_dir_all(&shots).map_err(|e| e.to_string())?;
        cmd.env("GCRECOMP_SHOT", &shots);
        shown.push("screenshots".into());
    }
    ctx.log(format!(
        "Running {} {}",
        paths.game_exe.display(),
        if shown.is_empty() { String::new() } else { format!("[{}]", shown.join(" ")) }
    ));
    if o.seconds > 0 {
        ctx.log(format!("Stops after {} s (Cancel stops it sooner)", o.seconds));
    }
    let mut child = cmd.spawn().map_err(|e| format!("{}: {e}", paths.game_exe.display()))?;
    let file = Arc::new(Mutex::new(fs::File::create(&log_path).map_err(|e| e.to_string())?));
    let _ = writeln!(file.lock().unwrap(), "[run] {} {}", paths.game_exe.display(), shown.join(" "));
    let shown_lines = Arc::new(Mutex::new(0usize));
    let mut readers = Vec::new();
    let pipes: Vec<Box<dyn std::io::Read + Send>> = vec![
        Box::new(child.stdout.take().ok_or("no stdout")?),
        Box::new(child.stderr.take().ok_or("no stderr")?),
    ];
    for pipe in pipes {
        let (file, ctx, shown_lines) = (file.clone(), ctx.clone(), shown_lines.clone());
        readers.push(std::thread::spawn(move || {
            for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                let _ = writeln!(file.lock().unwrap(), "{line}");
                // Show problems live (not the trace flood).
                if !line.contains("TRACE[") && (line.contains("ERROR") || line.contains("WARN") || line.contains("PANIC") || line.contains("panicked")) {
                    let mut n = shown_lines.lock().unwrap();
                    if *n < 400 {
                        *n += 1;
                        ctx.log(crate::jobs::strip_ansi(&line));
                    }
                }
            }
        }));
    }
    let t0 = Instant::now();
    let exit = loop {
        if let Ok(Some(st)) = child.try_wait() {
            break format!("exited with {st}");
        }
        if ctx.cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            break "stopped (cancelled)".to_string();
        }
        if o.seconds > 0 && t0.elapsed() >= Duration::from_secs(o.seconds as u64) {
            let _ = child.kill();
            let _ = child.wait();
            break format!("stopped after {} s", o.seconds);
        }
        ctx.progress(
            if o.seconds > 0 { t0.elapsed().as_secs_f32() / o.seconds as f32 } else { 0.0 },
            format!("Game running ({} s)", t0.elapsed().as_secs()),
        );
        std::thread::sleep(Duration::from_millis(200));
    };
    for r in readers {
        let _ = r.join();
    }
    let _ = writeln!(file.lock().unwrap(), "[exit] {exit}");
    ctx.log(format!("Game {exit}. Log: {}", log_path.display()));
    Ok(log_path)
}

// -------------------------------------------------------------------- CLI --

/// `--cli debug <ID> <command> [args] [rec=<dir>] [dec=<dir>]`, JSON on stdout.
pub fn cli(root: &Path, rec_out: &Path, dec_out: &Path, args: &[String]) -> i32 {
    let out = |v: Value| {
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
    };
    let fail = |msg: String| {
        println!("{}", json!({ "ok": false, "error": msg }));
        1
    };
    let mut rec = rec_out.to_path_buf();
    let mut dec = dec_out.to_path_buf();
    let mut pos: Vec<&str> = Vec::new();
    for a in args {
        if let Some(v) = a.strip_prefix("rec=") {
            rec = PathBuf::from(v);
        } else if let Some(v) = a.strip_prefix("dec=") {
            dec = PathBuf::from(v);
        } else {
            pos.push(a);
        }
    }
    let games = crate::library::scan(root);
    let id = pos.first().copied().unwrap_or("");
    if id.is_empty() || id == "help" {
        out(help_json(&games));
        return 0;
    }
    let Some(game) = games.iter().find(|g| g.id.eq_ignore_ascii_case(id)) else {
        return fail(format!("{id} is not in the library (have: {})", games.iter().map(|g| g.id.as_str()).collect::<Vec<_>>().join(", ")));
    };
    let paths = Paths::new(game, &rec, &dec);
    let cmd = pos.get(1).copied().unwrap_or("summary");
    let rest = &pos[pos.len().min(2)..];
    if cmd == "symbols" {
        return crate::symmatch::cli(root, &dec, &games, game, rest);
    }
    if cmd == "rels" {
        return crate::relmatch::cli(game, rest);
    }
    if cmd == "switches" {
        out(json!(SWITCHES.iter().map(|(k, v, d)| json!({ "name": k, "value": v, "what": d })).collect::<Vec<_>>()));
        return 0;
    }
    let mut a = Analysis::load(paths.clone(), &crate::ops::runtime_hooks());
    match cmd {
        "summary" => out(a.summary_json()),
        "functions" => {
            let mut status = None;
            let mut category = None;
            let mut filter = String::new();
            let mut limit = 500usize;
            for r in rest {
                if let Some(c) = r.strip_prefix("category=") {
                    category = Category::parse(c);
                    if category.is_none() {
                        return fail(format!("category must be found, unfound or unmatched, not {c}"));
                    }
                } else if let Some(s) = r.strip_prefix("status=") {
                    status = Status::parse(s);
                } else if let Some(n) = r.strip_prefix("limit=") {
                    limit = n.parse().unwrap_or(limit);
                } else {
                    filter = r.to_lowercase();
                }
            }
            let rows = a.rows();
            let mut counts = serde_json::Map::new();
            for c in Category::ALL {
                counts.insert(c.label().into(), json!(rows.iter().filter(|r| r.category == c).count()));
            }
            let list: Vec<&Row> = rows
                .iter()
                .filter(|r| category.is_none_or(|c| r.category == c))
                .filter(|r| status.is_none_or(|s| r.func.is_some_and(|i| a.funcs[i].status == s)))
                .filter(|r| filter.is_empty() || r.name.to_lowercase().contains(&filter) || hex(r.addr).to_lowercase().contains(&filter))
                .collect();
            out(json!({
                "by_category": counts,
                "total": list.len(),
                "shown": list.len().min(limit),
                "functions": list.iter().take(limit).map(|r| {
                    let mut v = match r.func {
                        Some(i) => a.funcs[i].json_short(),
                        None => json!({ "addr": hex(r.addr), "name": r.name }),
                    };
                    v["category"] = json!(r.category.label());
                    v["why"] = json!(r.why);
                    v
                }).collect::<Vec<_>>(),
            }));
        }
        "function" => {
            let key = rest.first().copied().unwrap_or("");
            match a.find(key) {
                Some(f) => out(a.function_json(f, true)),
                None => return fail(format!("no function {key:?} (use an address like 0x80003100 or a name)")),
            }
        }
        "issues" => {
            let only = rest.first().copied();
            out(json!(a
                .issues()
                .into_iter()
                .filter(|i| only.is_none_or(|k| i.kind == k || i.severity.label() == k))
                .map(|i| a.issue_json(i))
                .collect::<Vec<_>>()));
        }
        "progress" => {
            let p = if rest.contains(&"update") {
                match a.update_progress() {
                    Ok(p) => p,
                    Err(e) => return fail(e),
                }
            } else {
                match a.load_progress() {
                    Some(p) => p,
                    None => return fail("no progress saved yet: run 'progress update'".into()),
                }
            };
            out(p.to_json(!rest.contains(&"short")));
        }
        "test" => {
            let key = rest.first().copied().unwrap_or("");
            if key.is_empty() {
                return fail("usage: test <0xADDR|name> [ingame] [seconds=30] [autopress=...]".into());
            }
            if rest.contains(&"ingame") {
                let addr = match a.find(key).map(|f| f.addr).or_else(|| parse_addr(key)) {
                    Some(x) => x,
                    None => return fail(format!("no function {key:?}")),
                };
                let mut o = RunOptions { seconds: 30, ..Default::default() };
                for r in &rest[1..] {
                    if let Some(v) = r.strip_prefix("seconds=") {
                        o.seconds = v.parse().unwrap_or(30);
                    } else if let Some(v) = r.strip_prefix("autopress=") {
                        o.autopress = v.to_string();
                    } else if r.contains('=') {
                        o.switches.push(r.to_string());
                    }
                }
                o.switches.push(format!("GCRECOMP_WATCH={addr:08X}"));
                o.switches.push("GCRECOMP_PROFILE".into());
                let ctx = Ctx::default();
                ctx.echo_stderr();
                match run(&ctx, &paths, &o) {
                    Ok(log) => a.run = Some(a.parse_log(&log)),
                    Err(e) => return fail(e),
                }
            }
            match a.test_function(key) {
                Ok(r) => out(r.to_json()),
                Err(e) => return fail(e),
            }
        }
        "log" => match &a.run {
            Some(r) => out(a.run_json(r)),
            None => return fail(format!("no run logs in {}", paths.logs_dir.display())),
        },
        "run" => {
            let mut o = RunOptions { seconds: 30, ..Default::default() };
            for r in rest {
                if let Some(v) = r.strip_prefix("seconds=") {
                    o.seconds = v.parse().unwrap_or(30);
                } else if let Some(v) = r.strip_prefix("autopress=") {
                    o.autopress = v.to_string();
                } else if let Some(v) = r.strip_prefix("log=") {
                    o.log_level = v.to_string();
                } else if *r == "screenshots" {
                    o.screenshots = true;
                } else {
                    o.switches.push(r.to_string());
                }
            }
            let ctx = Ctx::default();
            ctx.echo_stderr();
            match run(&ctx, &paths, &o) {
                Ok(log) => {
                    let r = a.parse_log(&log);
                    out(json!({ "ok": true, "run": a.run_json(&r) }));
                    a.run = Some(r);
                }
                Err(e) => return fail(e),
            }
        }
        "tools" => return crate::toolsrun::cli(&a, rest),
        _ => {
            out(help_json(&games));
            return 1;
        }
    }
    0
}

fn help_json(games: &[Game]) -> Value {
    json!({
        "usage": "GCRecompStudio.exe --cli debug <GAMEID> <command> [args] [rec=<recompile out dir>] [dec=<decompile out dir>]",
        "games": games.iter().map(|g| json!({ "id": g.id, "title": g.title })).collect::<Vec<_>>(),
        "commands": {
            "summary": "paths, function counts by status, issue counts, last run",
            "functions [text] [category=found|unfound|unmatched] [status=recompiled|hle|stub|missing|not-built] [limit=N]": "list functions; unfound includes addresses the last run called that aren't recompiled",
            "progress [update] [short]": "progress of every piece of the game (splits.txt units, or libraries by name): found/unmatched/unfound and test PASS/WARN/FAIL counts; 'update' recounts and tests every function, saving progress.json with a history",
            "test <0xADDR|name> [ingame] [seconds=30] [autopress=...]": "check one function: machine code decodes, calls resolve, bounds, dispatcher, last-run problems; 'ingame' first runs the game watching it (entries, arguments, callers). Log saved under debug\\tests",
            "function <0xADDR|name>": "one function: status, callers, callees, issues, Rust, assembly, Ghidra C, machine code",
            "issues [kind|error|warning|info]": "all issues (static + last run), most severe first, each with a hint",
            "log": "issues, call trace and hot functions of the last run",
            "run [seconds=30] [SWITCH ...] [NAME=VALUE ...] [autopress=600:START,900:A] [screenshots] [log=debug]": "run game.exe, save the log, return its issues",
            "switches": "debug switches for run",
            "symbols [status]": "how many functions have real names, and the signature sets available",
            "symbols match [from=<ID>] [dry]": "name generic fn_ functions: by masked-instruction fingerprints against the built-in SDK signatures (+ <studio>\\signatures\\*.sig), or against another library game with names (other region/revision/same engine); names spread along the call graph. Writes symbols.txt (backup kept)",
            "symbols import <file.map|file.csv|symbols.txt> [dry]": "names from a CodeWarrior/Dolphin map, Ghidra/IDA CSV or decomp-toolkit symbols.txt for this DOL",
            "symbols generate": "symbols.txt the dtk-template way: decomp-toolkit's full analysis of main.dol (every function boundary, data objects, strings) in <dec>\\<ID>-decomp, code it missed added as functions so 100% of the code is covered, then SDK names (old symbols.txt backed up)",
            "symbols coverage": "how much of the code is covered by functions and how many have real names; lists gaps",
            "symbols learn": "save this game's named functions as <studio>\\signatures\\<ID>.sig for matching other games",
            "symbols undo": "restore symbols.txt from before the last match/import",
            "symbols dolphin scan [dry]": "Dolphin's function finder; adds functions symbols.txt lacks",
            "symbols dolphin get": "download Dolphin's signature database totaldb.dsy into <studio>\\signatures",
            "symbols dolphin match [dry]": "name functions from Dolphin .dsy/.csv/.mega files in <studio>\\signatures",
            "symbols dolphin recheck [dry]": "remove untrusted signature names (other games' C++ code on short functions, Wii names in a GameCube game) and clean names written whole",
            "rels [scan]": "the game's REL modules, placed as the recompiler places them, and how many of their functions have names",
            "rels match [dry] [nodol] [noshared]": "name REL functions from main.dol (masked code, agreeing calls into main.dol) and give identical functions in 2+ modules one shared name; writes <game>\\rels\\<module>.txt and matches.csv (backup kept)",
            "rels undo": "put the module names back as before the last match",
            "symbols dolphin export": "write <game>\\dolphin\\<ID>.map/.dsy/.csv for Dolphin's debugger",
            "tools run [seconds=30] [func=<name|addr>] [hit=1] [state] [dump] [watch] [ring=2000] [mem=addr:len:r|w|rw,...] [strict=0|1|stop] [sdk] [mmio] [threads] [gx=frame:count] [markers] [skip=name[=r3],...] [record] [play=<.gcin|.dtm>] [autopress=...] [NAME=VALUE ...]": "run with the runtime debug tools (CPU state before/after with paired singles and GQRs, call ring, stack backtraces, memory watchpoints, guard checks, missing indirect targets, SDK call log, MMIO monitor, thread/interrupt log with deadlock detection, GX FIFO dump + TEV/texture state, snapshots, overrides, input record/replay); returns a summary",
            "tools results [summary|state|ring|memwatch|badmem|missing|sdk|mmio|threads|gx|snapshots|crash] [dir=<run-*.tools>]": "read the latest tools run (or dir=)",
            "tools mem <addr|symbol> [len=256] [aram] [snap=N] [layout=\"u32 a; f32 b\"]": "hex + typed view of memory in a snapshot (default: the latest)",
            "tools diff <snapA> <snapB>": "RAM ranges that differ between two snapshots (numbers as listed)",
            "tools addmissing": "add every missing indirect target of the latest tools run to symbols.txt",
            "tools dolphin [dolphin=<Dolphin.exe>] [port=2345] [mem=addr:len,...]": "run the original in Dolphin (GDB stub), stop at the 'state' function/hit of the latest tools run and diff registers (and memory) against ours",
        },
    })
}

// ------------------------------------------------- found / unfound / test --

/// How a function stands against the game's symbols and the generated code.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Category {
    /// Has code (recompiled or replaced by the runtime) and a real name.
    Found,
    /// Known to exist but has no working code: not emitted, failed (stub), or
    /// called by the running game without being recompiled.
    Unfound,
    /// Has code but no matching symbol: only a generated name (fn_8000...).
    Unmatched,
}

impl Category {
    pub const ALL: [Category; 3] = [Category::Found, Category::Unfound, Category::Unmatched];

    pub fn label(self) -> &'static str {
        match self {
            Category::Found => "found",
            Category::Unfound => "unfound",
            Category::Unmatched => "unmatched",
        }
    }

    pub fn parse(s: &str) -> Option<Category> {
        Category::ALL.into_iter().find(|c| c.label() == s)
    }
}

/// A name the recompiler or decomp-toolkit made up from the address.
pub fn generic_name(name: &str) -> bool {
    let n = name.trim_start_matches('_');
    ["fn_", "func_", "sub_", "lbl_", "FUN_", "zz_"].iter().any(|p| {
        n.strip_prefix(p)
            .is_some_and(|r| r.len() >= 8 && r[..8].chars().all(|c| c.is_ascii_hexdigit()))
    })
}

/// One row of the Functions page: a function, or an address the game called
/// that isn't a known function at all.
#[derive(Clone, Debug)]
pub struct Row {
    pub addr: u32,
    pub name: String,
    pub category: Category,
    /// Why it's in this category.
    pub why: String,
    /// Index into Analysis::funcs, None for an unknown called address.
    pub func: Option<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Verdict {
    Pass,
    Warn,
    Fail,
}

impl Verdict {
    pub fn label(self) -> &'static str {
        match self {
            Verdict::Pass => "PASS",
            Verdict::Warn => "WARN",
            Verdict::Fail => "FAIL",
        }
    }
}

/// Result of testing one function.
#[derive(Clone, Debug)]
pub struct TestReport {
    pub addr: u32,
    pub name: String,
    pub verdict: Verdict,
    /// (level, text); level is PASS/WARN/FAIL/INFO.
    pub lines: Vec<(&'static str, String)>,
    pub log: Option<PathBuf>,
}

impl TestReport {
    pub fn text(&self) -> String {
        let mut s = format!("Test of {} (0x{:08X}): {}\n", self.name, self.addr, self.verdict.label());
        for (l, t) in &self.lines {
            s += &format!("[{l:4}] {t}\n");
        }
        s
    }

    pub fn to_json(&self) -> Value {
        json!({
            "addr": hex(self.addr),
            "name": self.name,
            "verdict": self.verdict.label(),
            "log": self.log.as_ref().map(|p| p.display().to_string()),
            "lines": self.lines.iter().map(|(l, t)| json!({ "level": l, "text": t })).collect::<Vec<_>>(),
        })
    }
}

fn sext(v: u32, bits: u32) -> i32 {
    ((v << (32 - bits)) as i32) >> (32 - bits)
}

impl Analysis {
    pub fn category(&self, f: &Func) -> (Category, String) {
        match f.status {
            Status::Missing => (Category::Unfound, format!("in symbols.txt ({}) but no generated code", f.section)),
            Status::Stub => (Category::Unfound, "recompiler failed: empty stub".into()),
            Status::NotBuilt => (Category::Unfound, "game not recompiled yet".into()),
            Status::Recompiled | Status::Hle if !self.has_symbols || generic_name(&f.name) => {
                (Category::Unmatched, "code found but no matching symbol name".into())
            }
            Status::Hle => (Category::Found, "replaced by the runtime".into()),
            Status::Recompiled => (Category::Found, "recompiled".into()),
        }
    }

    /// Every function plus every unknown address the last run called.
    pub fn rows(&self) -> Vec<Row> {
        let mut v: Vec<Row> = self
            .funcs
            .iter()
            .enumerate()
            .map(|(i, f)| {
                let (category, why) = self.category(f);
                Row { addr: f.addr, name: f.name.clone(), category, why, func: Some(i) }
            })
            .collect();
        if let Some(r) = &self.run {
            for (t, from, n) in &r.missing_targets {
                if let Some(row) = v.iter_mut().find(|row| row.addr == *t) {
                    row.category = Category::Unfound;
                    row.why = format!("called by the game {n}x (from {}) but not recompiled", self.label(*from));
                } else if !v.iter().any(|row| row.addr == *t && row.func.is_none()) {
                    v.push(Row {
                        addr: *t,
                        name: if *t == 0 { "(null function pointer)".into() } else { format!("unknown_{t:08X}") },
                        category: Category::Unfound,
                        why: format!("called by the game {n}x from {} but not a known function", self.label(*from)),
                        func: None,
                    });
                }
            }
        }
        v.sort_by_key(|r| r.addr);
        v
    }

    /// Checks one function's generated code against its original machine code
    /// and against what test runs saw. Writes the report to
    /// <ID>-recompiled\debug\tests\<ADDR>_<name>.log.
    pub fn test_function(&self, key: &str) -> Result<TestReport, String> {
        self.test_inner(key, true)
    }

    /// Same checks without writing a log file (Update progress tests every function).
    pub fn test_quiet(&self, key: &str) -> Result<TestReport, String> {
        self.test_inner(key, false)
    }

    fn test_inner(&self, key: &str, write: bool) -> Result<TestReport, String> {
        let row_unknown = parse_addr(key).filter(|a| self.func(*a).is_none() && self.func_at(*a).is_none());
        let mut lines: Vec<(&'static str, String)> = Vec::new();
        let mut push = |l: &'static str, t: String| lines.push((l, t));
        if let Some(a) = row_unknown {
            // An address the game called that isn't a function we know.
            push("FAIL", format!("0x{a:08X} is not a known function (not in symbols.txt, not in the generated code)"));
            if let Some(r) = &self.run {
                for (t, from, n) in r.missing_targets.iter().filter(|m| m.0 == a) {
                    push("INFO", format!("called {n}x from {} in the last run", self.label(*from)));
                    let _ = t;
                }
            }
            push("INFO", "If it's real code: add it to symbols.txt (name = .text:0xADDR; // type:function size:0x..) and recompile. 0x00000000 is a null function pointer: look at the caller.".into());
            return Ok(self.finish_test(a, &format!("unknown_{a:08X}"), lines, write));
        }
        let f = self.find(key).ok_or_else(|| format!("no function {key:?}"))?;
        let (cat, why) = self.category(f);
        push("INFO", format!("{} at 0x{:08X}, {} bytes, section {}, status {}, {} ({why})", f.name, f.addr, f.size, if f.section.is_empty() { "-" } else { &f.section }, f.status.label(), cat.label()));

        // 1. Generated code exists.
        match f.status {
            Status::Recompiled => push("PASS", format!("generated Rust: {} lines", f.rust_lines)),
            Status::Hle => push("PASS", format!("replaced by the runtime when the game runs (its recompiled code, {} lines, is the fallback)", f.rust_lines)),
            Status::Stub => push("FAIL", "the recompiler emitted an empty stub: the function does nothing".into()),
            Status::Missing => push("FAIL", "no generated code: the recompiler never emitted this function".into()),
            Status::NotBuilt => push("FAIL", "the game hasn't been recompiled yet".into()),
        }
        if f.span.is_some() {
            if self.dispatched(f.addr) {
                push("PASS", "reachable through the dispatcher (indirect calls work)".into());
            } else {
                push("WARN", "not in the dispatcher: calls through a function pointer will be reported as missing".into());
            }
        }

        // 2. The original machine code.
        let image = self.image()?;
        let (base, img) = (image.0, &image.1);
        let start = f.addr.checked_sub(base).map(|v| v as usize).filter(|v| *v < img.len());
        let Some(start) = start else {
            push("FAIL", format!("0x{:08X} is outside main.dol", f.addr));
            return Ok(self.finish_test(f.addr, &f.name, lines, write));
        };
        let size = f.size.clamp(4, 0x10000) as usize;
        let end_addr = f.addr + size as u32;
        let words: Vec<u32> = img[start..(start + size).min(img.len())]
            .chunks_exact(4)
            .map(|w| u32::from_be_bytes([w[0], w[1], w[2], w[3]]))
            .collect();
        let mut bad = Vec::new();
        let mut calls: Vec<(u32, u32)> = Vec::new();
        let mut jumps_out: Vec<(u32, u32)> = Vec::new();
        let mut listing = String::new();
        for (i, &w) in words.iter().enumerate() {
            let a = f.addr + i as u32 * 4;
            let decoded = gcrecomp_core::recompiler::decoder::Instruction::decode(w, a);
            listing += &format!(
                "  {a:08X}: {w:08X}  {}\n",
                match &decoded {
                    Ok(d) => format!("{:?}", d.instruction.instruction_type),
                    Err(_) => "??".into(),
                }
            );
            if decoded.is_err() {
                bad.push((a, w));
            }
            let op = w >> 26;
            let (aa, lk) = (w & 2 != 0, w & 1 != 0);
            let target = match op {
                18 => Some(if aa { sext(w & 0x03FF_FFFC, 26) as u32 } else { a.wrapping_add(sext(w & 0x03FF_FFFC, 26) as u32) }),
                16 => Some(if aa { sext(w & 0xFFFC, 16) as u32 } else { a.wrapping_add(sext(w & 0xFFFC, 16) as u32) }),
                _ => None,
            };
            if let Some(t) = target {
                if lk {
                    calls.push((a, t));
                } else if t < f.addr || t >= end_addr {
                    jumps_out.push((a, t));
                }
            }
        }
        if bad.is_empty() {
            push("PASS", format!("all {} instructions decode", words.len()));
        } else {
            for (a, w) in bad.iter().take(20) {
                push("FAIL", format!("0x{a:08X}: word 0x{w:08X} doesn't decode (unsupported instruction, or data inside the function)"));
            }
            if bad.len() > 20 {
                push("FAIL", format!("... {} undecodable words in all", bad.len()));
            }
        }
        if f.illegal > 0 {
            push("WARN", format!("the Rust marks {} word(s) as illegal instructions", f.illegal));
        }
        // 3. Bounds: the last instruction should leave the function. Zero and
        // nop words at the end are alignment padding (exception vectors are
        // padded to 0x100 bytes), not the last instruction.
        let pad = words.iter().rev().take_while(|w| **w == 0 || **w == 0x6000_0000).count();
        let body = &words[..words.len() - pad];
        let vector = f.name.contains("Vector") || (f.addr >= 0x8000_3500 && f.addr < 0x8000_5600 && f.section.contains("init"));
        if body.is_empty() && !words.is_empty() {
            push("WARN", format!("only padding (zero/nop words): {} bytes", f.size));
        }
        if let Some(&last) = body.last() {
            let ends = last == 0x4E80_0020 // blr
                || last == 0x4E80_0420 // bctr
                || last == 0x4C00_0064 // rfi
                || (last >> 26 == 18 && (last & 1 == 0 || last & 2 != 0)) // b, or bla into low memory
                || last >> 26 == 3 || last == 0x7FE0_0008; // trap
            let chained = ["__save", "__restore", "_save", "_rest"].iter().any(|p| f.name.starts_with(p));
            if ends {
                push("PASS", "ends with a return/branch (bounds look right)".into());
            } else if chained {
                push("INFO", "register save/restore helper: these fall through into each other on purpose".into());
            } else if vector {
                push("INFO", "exception vector code: the OS copies it to low memory and runs it there, so it may run into the next vector".into());
            } else {
                push("WARN", format!("last instruction 0x{last:08X} doesn't return or branch: the size ({} bytes) may be too small, or the function falls through into the next one", f.size));
            }
        }
        // 4. Direct calls (bl) resolve to code, and the Rust makes them.
        let mut call_fail = 0;
        let mut call_seen = HashSet::new();
        for (at, t) in &calls {
            if !call_seen.insert(*t) {
                continue;
            }
            if *t < 0x8000_0000 {
                push("INFO", format!("0x{at:08X}: absolute call to low memory 0x{t:08X} (exception vector / debugger handler, not game code)"));
                continue;
            }
            match self.func(*t) {
                Some(g) if matches!(g.status, Status::Recompiled | Status::Hle) => {
                    let in_rust = f.callees.contains(t) || self.rust_of(f).is_some_and(|r| r.contains(&format!("0x{t:08X}u32")));
                    if !in_rust && f.span.is_some() {
                        push("WARN", format!("0x{at:08X}: bl {} has no matching call in the Rust", self.label(*t)));
                    }
                }
                Some(g) => {
                    call_fail += 1;
                    push("FAIL", format!("0x{at:08X}: calls {} which has no working code ({})", self.label(*t), g.status.label()));
                }
                None => {
                    call_fail += 1;
                    push("FAIL", format!("0x{at:08X}: calls 0x{t:08X}, which isn't a known function (add it to symbols.txt)"));
                }
            }
        }
        if !calls.is_empty() && call_fail == 0 {
            push("PASS", format!("all {} direct call target(s) have code", call_seen.len()));
        }
        // 5. Branches that leave the function.
        for (at, t) in &jumps_out {
            match self.func(*t) {
                Some(g) => push("INFO", format!("0x{at:08X}: tail call to {}", g.name)),
                None => push("WARN", format!("0x{at:08X}: branches to 0x{t:08X} outside the function ({}); the function bounds may be wrong", self.label(*t))),
            }
        }
        // 6. What the running game saw.
        match &self.run {
            Some(r) => {
                let issues = self.issues_for(f);
                let run_issues: Vec<_> = issues.iter().filter(|i| i.source == "run").collect();
                if run_issues.is_empty() {
                    push("PASS", format!("no problems in the last run ({})", r.log.file_name().unwrap_or_default().to_string_lossy()));
                }
                for i in run_issues {
                    push(if i.severity == Severity::Error { "FAIL" } else { "WARN" }, format!("last run: {} x{}: {}", i.kind, i.count, i.message));
                }
                if let Some(h) = r.hot.iter().find(|h| h.0 == f.addr) {
                    push("INFO", format!("last run: one of the hottest functions ({} calls in 2 s)", h.1));
                }
                let hits: Vec<_> = r.watch.iter().filter(|w| w.0 == f.addr).collect();
                if !hits.is_empty() {
                    let total = hits.iter().map(|h| h.1).max().unwrap_or(0);
                    let mut callers: Vec<u32> = hits.iter().map(|h| h.2).collect();
                    callers.sort();
                    callers.dedup();
                    push("PASS", format!("in-game test: entered {total} time(s) without a crash in it"));
                    push("INFO", format!("called from: {}", callers.iter().take(8).map(|c| self.label(*c)).collect::<Vec<_>>().join(", ")));
                    for h in hits.iter().take(10) {
                        push("INFO", format!("  #{} from {}: {}", h.1, self.label(h.2), h.3));
                    }
                } else if r.watch_requested == Some(f.addr) && !r.watch_armed {
                    push("WARN", "in-game test: this game.exe was built before function watching existed, so it couldn't watch the function. Rebuild the game (Recompile with 'Build native executable') and test again".into());
                } else if r.watch_requested != Some(f.addr) {
                    push("INFO", "not watched in the last run: use 'Test in game' to see it called".into());
                } else {
                    push("WARN", "in-game test: the game never called it during the run (run longer, or use auto-press to reach the code)".into());
                }
            }
            None => push("INFO", "no test runs yet: use 'Test in game' (needs game.exe)".into()),
        }
        lines.push(("INFO", format!("machine code ({} words):\n{}", words.len(), listing.trim_end())));
        Ok(self.finish_test(f.addr, &f.name.clone(), lines, write))
    }

    fn finish_test(&self, addr: u32, name: &str, lines: Vec<(&'static str, String)>, write: bool) -> TestReport {
        let verdict = if lines.iter().any(|l| l.0 == "FAIL") {
            Verdict::Fail
        } else if lines.iter().any(|l| l.0 == "WARN") {
            Verdict::Warn
        } else {
            Verdict::Pass
        };
        let mut r = TestReport { addr, name: name.to_string(), verdict, lines, log: None };
        if !write {
            return r;
        }
        let dir = self.paths.logs_dir.join("tests");
        let safe: String = name.chars().map(|c| if c.is_alphanumeric() || c == '_' { c } else { '_' }).collect();
        let path = dir.join(format!("{addr:08X}_{safe}.log"));
        if fs::create_dir_all(&dir).is_ok() && fs::write(&path, r.text().replace('\n', "\r\n")).is_ok() {
            r.log = Some(path);
        }
        r
    }
}

// ---------------------------------------------------------------- progress --

/// main.dol as one flat image, read once per file.
static IMAGE: Mutex<Option<(PathBuf, Arc<(u32, Vec<u8>)>)>> = Mutex::new(None);

/// One piece of the game: a source unit from splits.txt, or (without splits)
/// a library guessed from the function names.
#[derive(Clone, Debug, Default)]
pub struct UnitProgress {
    pub name: String,
    pub total: usize,
    pub found: usize,
    pub unmatched: usize,
    pub unfound: usize,
    pub pass: usize,
    pub warn: usize,
    pub fail: usize,
    /// Translated to Rust (as on the Debug page).
    pub recompiled: usize,
    /// Replaced by the runtime (HLE).
    pub hle: usize,
}

impl UnitProgress {
    pub fn tested(&self) -> usize {
        self.pass + self.warn + self.fail
    }

    /// Functions without code: missing, stubs, or called but unknown.
    pub fn no_code(&self) -> usize {
        self.total.saturating_sub(self.recompiled + self.hle)
    }

    /// Whether this was saved by a studio that counts recompiled functions.
    pub fn has_code_counts(&self) -> bool {
        self.recompiled + self.hle > 0 || self.total == 0
    }

    fn to_json(&self) -> Value {
        json!({
            "name": self.name, "total": self.total, "found": self.found,
            "unmatched": self.unmatched, "unfound": self.unfound,
            "pass": self.pass, "warn": self.warn, "fail": self.fail,
            "recompiled": self.recompiled, "hle": self.hle,
        })
    }

    fn from_json(v: &Value) -> UnitProgress {
        let n = |k: &str| v[k].as_u64().unwrap_or(0) as usize;
        UnitProgress {
            name: v["name"].as_str().unwrap_or("").to_string(),
            total: n("total"),
            found: n("found"),
            unmatched: n("unmatched"),
            unfound: n("unfound"),
            pass: n("pass"),
            warn: n("warn"),
            fail: n("fail"),
            recompiled: n("recompiled"),
            hle: n("hle"),
        }
    }
}

/// The game's progress: totals, each piece, and per-function test verdicts,
/// saved to <ID>-recompiled\debug\progress.json with a history of updates.
#[derive(Clone, Debug, Default)]
pub struct Progress {
    pub time: u64,
    pub overall: UnitProgress,
    pub units: Vec<UnitProgress>,
    /// Function address -> verdict of its last test.
    pub verdicts: HashMap<u32, Verdict>,
    /// Earlier updates (oldest first): time and overall numbers.
    pub history: Vec<(u64, UnitProgress)>,
    /// splits.txt units, or library names guessed from function names.
    pub from_splits: bool,
    /// REL modules (relmatch): total = functions, found = with a real name,
    /// unmatched = without one.
    pub rels: Vec<UnitProgress>,
}

impl Progress {
    /// Every REL module together.
    pub fn rels_overall(&self) -> UnitProgress {
        let mut o = UnitProgress { name: "REL modules".into(), ..Default::default() };
        for r in &self.rels {
            o.total += r.total;
            o.found += r.found;
            o.unmatched += r.unmatched;
        }
        o
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Library a function belongs to, from its name: OSInit -> OS, GXSetFog -> GX.
fn name_group(name: &str) -> String {
    if generic_name(name) {
        return "(unnamed)".into();
    }
    let n = name.trim_start_matches('_');
    let caps: String = n.chars().take_while(|c| c.is_ascii_uppercase()).collect();
    if caps.len() >= 2 && caps.len() <= 6 {
        // "GXSetFog" -> "GXS" + lowercase: drop the first letter of the next word.
        let rest = &n[caps.len()..];
        let g = if rest.starts_with(|c: char| c.is_ascii_lowercase()) { &caps[..caps.len() - 1] } else { &caps[..] };
        if g.len() >= 2 {
            return g.to_string();
        }
    }
    if name.contains("::") || name.contains("__") {
        return "C++".into();
    }
    "game".into()
}

impl Analysis {
    /// Whether the dispatcher has an arm for `addr` (indirect calls reach it).
    pub fn dispatched(&self, addr: u32) -> bool {
        self.dispatch
            .get_or_init(|| {
                let mut set = HashSet::new();
                for (i, _) in self.lib.match_indices("u32 => ") {
                    let Some(h) = i.checked_sub(10).and_then(|s| self.lib.get(s..i)) else { continue };
                    if let Some(v) = h.strip_prefix("0x").and_then(|x| u32::from_str_radix(x, 16).ok()) {
                        set.insert(v);
                    }
                }
                set
            })
            .contains(&addr)
    }

    fn image(&self) -> Result<Arc<(u32, Vec<u8>)>, String> {
        let mut g = IMAGE.lock().unwrap();
        if let Some((p, img)) = g.as_ref() {
            if *p == self.paths.dol {
                return Ok(img.clone());
            }
        }
        let dol = fs::read(&self.paths.dol).map_err(|e| format!("{}: {e}", self.paths.dol.display()))?;
        let img = Arc::new(crate::ops::flat_image(&dol).ok_or("main.dol has no sections")?);
        *g = Some((self.paths.dol.clone(), img.clone()));
        Ok(img)
    }

    /// Code ranges of each source unit in splits.txt (next to symbols.txt).
    fn split_units(&self) -> Vec<(String, Vec<(u32, u32)>)> {
        let Some(dir) = self.paths.symbols.as_ref().and_then(|s| s.parent()) else { return Vec::new() };
        let Ok(text) = fs::read_to_string(dir.join("splits.txt")) else { return Vec::new() };
        let mut units: Vec<(String, Vec<(u32, u32)>)> = Vec::new();
        for line in text.lines() {
            if !line.starts_with(char::is_whitespace) {
                let l = line.trim();
                if let Some(u) = l.strip_suffix(':') {
                    if u != "Sections" {
                        units.push((u.to_string(), Vec::new()));
                    }
                }
                continue;
            }
            let t = line.trim();
            if !(t.starts_with(".text") || t.starts_with(".init")) {
                continue;
            }
            let get = |k: &str| t.find(k).and_then(|p| parse_addr(t[p + k.len()..].split_whitespace().next().unwrap_or("")));
            if let (Some(u), Some(a), Some(b)) = (units.last_mut(), get("start:"), get("end:")) {
                u.1.push((a, b));
            }
        }
        units.retain(|u| !u.1.is_empty());
        units
    }

    /// Addresses of the functions in one piece (as named in the progress).
    pub fn unit_functions(&self, name: &str) -> Option<HashSet<u32>> {
        let units = self.split_units();
        let rows = self.rows();
        let set: HashSet<u32> = if units.is_empty() {
            rows.iter().filter(|r| name_group(&r.name) == name).map(|r| r.addr).collect()
        } else {
            let ranges = &units.iter().find(|u| u.0 == name)?.1;
            rows.iter().filter(|r| ranges.iter().any(|(a, b)| r.addr >= *a && r.addr < *b)).map(|r| r.addr).collect()
        };
        Some(set)
    }

    fn progress_path(&self) -> PathBuf {
        self.paths.logs_dir.join("progress.json")
    }

    /// The last saved progress, if Update progress was ever run.
    pub fn load_progress(&self) -> Option<Progress> {
        let v: Value = serde_json::from_str(&fs::read_to_string(self.progress_path()).ok()?).ok()?;
        let mut p = Progress {
            time: v["time"].as_u64().unwrap_or(0),
            overall: UnitProgress::from_json(&v["overall"]),
            from_splits: v["from_splits"].as_bool().unwrap_or(false),
            ..Default::default()
        };
        p.units = v["units"].as_array().map(|a| a.iter().map(UnitProgress::from_json).collect()).unwrap_or_default();
        p.rels = v["rels"].as_array().map(|a| a.iter().map(UnitProgress::from_json).collect()).unwrap_or_default();
        if let Some(m) = v["verdicts"].as_object() {
            for (k, val) in m {
                let verdict = match val.as_str() {
                    Some("PASS") => Verdict::Pass,
                    Some("WARN") => Verdict::Warn,
                    _ => Verdict::Fail,
                };
                if let Some(a) = parse_addr(k) {
                    p.verdicts.insert(a, verdict);
                }
            }
        }
        if let Some(h) = v["history"].as_array() {
            p.history = h.iter().map(|e| (e["time"].as_u64().unwrap_or(0), UnitProgress::from_json(e))).collect();
        }
        Some(p)
    }

    /// Counts every piece of the game and tests every function, then saves it.
    pub fn update_progress(&self) -> Result<Progress, String> {
        let old = self.load_progress();
        let rows = self.rows();
        let units = self.split_units();
        let from_splits = !units.is_empty();
        let mut ranges: Vec<(u32, u32, usize)> =
            units.iter().enumerate().flat_map(|(i, u)| u.1.iter().map(move |r| (r.0, r.1, i))).collect();
        ranges.sort();
        let mut by_name: BTreeMap<String, UnitProgress> = BTreeMap::new();
        let mut overall = UnitProgress { name: "all".into(), ..Default::default() };
        let mut verdicts = HashMap::new();
        for r in &rows {
            let unit = if from_splits {
                let i = ranges.partition_point(|x| x.0 <= r.addr);
                match i.checked_sub(1).map(|i| ranges[i]) {
                    Some((a, b, u)) if r.addr >= a && r.addr < b => units[u].0.clone(),
                    _ => "(not in splits)".into(),
                }
            } else {
                name_group(&r.name)
            };
            let verdict = if r.func.is_some() {
                self.test_quiet(&format!("0x{:08X}", r.addr)).map(|t| t.verdict).unwrap_or(Verdict::Fail)
            } else {
                Verdict::Fail
            };
            verdicts.insert(r.addr, verdict);
            let status = r.func.map(|i| self.funcs[i].status);
            // A function the running game called without code counts as missing.
            let called_missing = r.category == Category::Unfound;
            let u = by_name.entry(unit.clone()).or_insert_with(|| UnitProgress { name: unit, ..Default::default() });
            for x in [&mut overall, u] {
                x.total += 1;
                match status {
                    Some(Status::Recompiled) if !called_missing => x.recompiled += 1,
                    Some(Status::Hle) if !called_missing => x.hle += 1,
                    _ => {}
                }
                match r.category {
                    Category::Found => x.found += 1,
                    Category::Unmatched => x.unmatched += 1,
                    Category::Unfound => x.unfound += 1,
                }
                match verdict {
                    Verdict::Pass => x.pass += 1,
                    Verdict::Warn => x.warn += 1,
                    Verdict::Fail => x.fail += 1,
                }
            }
        }
        let mut history = old.as_ref().map(|o| o.history.clone()).unwrap_or_default();
        let p = Progress {
            time: now_unix(),
            overall,
            units: by_name.into_values().collect(),
            verdicts,
            history: Vec::new(),
            from_splits,
            rels: crate::relmatch::module_counts(&self.paths.game_dir, &self.paths.id)
                .into_iter()
                .map(|(name, total, named)| UnitProgress { name, total, found: named, unmatched: total - named, ..Default::default() })
                .collect(),
        };
        history.push((p.time, p.overall.clone()));
        if history.len() > 200 {
            history.drain(..history.len() - 200);
        }
        let mut p = p;
        p.history = history;
        let json = json!({
            "game": self.paths.id,
            "time": p.time,
            "from_splits": p.from_splits,
            "overall": p.overall.to_json(),
            "units": p.units.iter().map(|u| u.to_json()).collect::<Vec<_>>(),
            "rels": p.rels.iter().map(|u| u.to_json()).collect::<Vec<_>>(),
            "verdicts": p.verdicts.iter().map(|(a, v)| (hex(*a), json!(v.label()))).collect::<serde_json::Map<_, _>>(),
            "history": p.history.iter().map(|(t, u)| { let mut v = u.to_json(); v["time"] = json!(t); v }).collect::<Vec<_>>(),
        });
        fs::create_dir_all(&self.paths.logs_dir).map_err(|e| e.to_string())?;
        fs::write(self.progress_path(), serde_json::to_string_pretty(&json).unwrap_or_default()).map_err(|e| e.to_string())?;
        Ok(p)
    }
}

impl Progress {
    pub fn to_json(&self, units: bool) -> Value {
        let mut v = json!({
            "time": self.time,
            "pieces_from": if self.from_splits { "splits.txt" } else { "function names" },
            "overall": self.overall.to_json(),
            "history": self.history.iter().map(|(t, u)| json!({"time": t, "found": u.found, "recompiled": u.recompiled, "hle": u.hle, "total": u.total, "pass": u.pass})).collect::<Vec<_>>(),
        });
        if !self.rels.is_empty() {
            let o = self.rels_overall();
            v["rels"] = json!({ "modules": self.rels.len(), "functions": o.total, "named": o.found });
            if units {
                v["rels"]["each"] = json!(self.rels.iter().map(|u| u.to_json()).collect::<Vec<_>>());
            }
        }
        if units {
            v["units"] = json!(self.units.iter().map(|u| u.to_json()).collect::<Vec<_>>());
        }
        v
    }
}
