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
        let rec_dir = rec_out.join(format!("{}-recompiled", game.id));
        let decomp = dec_out.join(format!("{}-decomp", game.id));
        Paths {
            id: game.id.clone(),
            title: game.title.clone(),
            game_dir: game.dir.clone(),
            dol: game.dol(),
            symbols: game.symbols.clone().filter(|p| p.is_file()),
            lib_rs: rec_dir.join("rust/src/lib.rs"),
            sdk_report: rec_dir.join("sdk_report.txt"),
            pc_dir: rec_dir.join("pc"),
            game_exe: rec_dir.join("pc/game.exe"),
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
    if cmd == "switches" {
        out(json!(SWITCHES.iter().map(|(k, v, d)| json!({ "name": k, "value": v, "what": d })).collect::<Vec<_>>()));
        return 0;
    }
    let mut a = Analysis::load(paths.clone(), &crate::ops::runtime_hooks());
    match cmd {
        "summary" => out(a.summary_json()),
        "functions" => {
            let mut status = None;
            let mut filter = String::new();
            let mut limit = 500usize;
            for r in rest {
                if let Some(s) = r.strip_prefix("status=") {
                    status = Status::parse(s);
                } else if let Some(n) = r.strip_prefix("limit=") {
                    limit = n.parse().unwrap_or(limit);
                } else {
                    filter = r.to_lowercase();
                }
            }
            let list: Vec<&Func> = a
                .funcs
                .iter()
                .filter(|f| status.is_none_or(|s| f.status == s))
                .filter(|f| filter.is_empty() || f.name.to_lowercase().contains(&filter) || hex(f.addr).to_lowercase().contains(&filter))
                .collect();
            out(json!({
                "total": list.len(),
                "shown": list.len().min(limit),
                "functions": list.iter().take(limit).map(|f| f.json_short()).collect::<Vec<_>>(),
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
            "functions [text] [status=recompiled|hle|stub|missing|not-built] [limit=N]": "list functions",
            "function <0xADDR|name>": "one function: status, callers, callees, issues, Rust, assembly, Ghidra C, machine code",
            "issues [kind|error|warning|info]": "all issues (static + last run), most severe first, each with a hint",
            "log": "issues, call trace and hot functions of the last run",
            "run [seconds=30] [SWITCH ...] [NAME=VALUE ...] [autopress=600:START,900:A] [screenshots] [log=debug]": "run game.exe, save the log, return its issues",
            "switches": "debug switches for run",
        },
    })
}
