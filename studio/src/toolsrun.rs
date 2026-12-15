//! Debug > Tools: run a game with the runtime debug tools and read what they
//! wrote (see gcrecomp_core::runtime::tools and play/src/dbgtools.rs for the
//! switches and files). Also the Dolphin comparison (GDB remote protocol),
//! snapshot memory reading/diffing and adding missing functions to symbols.txt.

use crate::debug::{Analysis, Paths, RunOptions};
use serde_json::{json, Value};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// What to switch on for one run.
#[derive(Clone, Debug)]
pub struct ToolOptions {
    pub seconds: u32,
    pub autopress: String,
    pub screenshots: bool,
    /// Function (name or address) for state / dump / watch.
    pub function: String,
    pub hit: u32,
    pub state: bool,
    pub dump_at: bool,
    pub watch: bool,
    pub ring: u32,
    pub memwatch: String,
    /// 0 off, 1 log, 2 stop at the first one.
    pub strict: u8,
    pub sdk: bool,
    pub mmio: bool,
    pub threads: bool,
    pub gx_first: u32,
    pub gx_count: u32,
    pub gx_markers: bool,
    pub skip: String,
    pub record_input: bool,
    pub play_input: String,
    pub extra: Vec<String>,
}

impl Default for ToolOptions {
    fn default() -> Self {
        ToolOptions {
            seconds: 30,
            autopress: String::new(),
            screenshots: false,
            function: String::new(),
            hit: 1,
            state: false,
            dump_at: false,
            watch: false,
            ring: 2000,
            memwatch: String::new(),
            strict: 1,
            sdk: false,
            mmio: false,
            threads: true,
            gx_first: 0,
            gx_count: 0,
            gx_markers: false,
            skip: String::new(),
            record_input: false,
            play_input: String::new(),
            extra: Vec::new(),
        }
    }
}

/// Resolve "name", "0x8000ABCD" or "8000ABCD" to an address.
pub fn resolve(a: &Analysis, key: &str) -> Option<u32> {
    let k = key.trim();
    if k.is_empty() {
        return None;
    }
    a.find(k).map(|f| f.addr).or_else(|| {
        let h = k.trim_start_matches("0x").trim_start_matches("0X");
        u32::from_str_radix(h, 16).ok()
    })
}

impl ToolOptions {
    /// Run options (env switches) for these tools.
    pub fn to_run(&self, a: &Analysis) -> Result<RunOptions, String> {
        let mut sw: Vec<String> = Vec::new();
        let func = if self.state || self.dump_at || self.watch {
            Some(resolve(a, &self.function).ok_or_else(|| format!("no function {:?}", self.function))?)
        } else {
            None
        };
        if let Some(f) = func {
            if self.state {
                sw.push(format!("GCRECOMP_STATE={f:08X}:{}", self.hit.max(1)));
            }
            if self.dump_at {
                sw.push(format!("GCRECOMP_DUMP_AT={f:08X}:{}", self.hit.max(1)));
            }
            if self.watch {
                sw.push(format!("GCRECOMP_WATCH={f:08X}"));
            }
        }
        if self.ring > 0 {
            sw.push(format!("GCRECOMP_RING={}", self.ring));
        }
        if !self.memwatch.trim().is_empty() {
            // Allow names: "gPlayer:16:w" -> address of the symbol.
            let spec: Vec<String> = self
                .memwatch
                .split(',')
                .filter(|e| !e.trim().is_empty())
                .map(|e| {
                    let mut p = e.trim().splitn(2, ':');
                    let head = p.next().unwrap_or("");
                    let addr = resolve(a, head).map(|x| format!("{x:08X}")).unwrap_or_else(|| head.to_string());
                    match p.next() {
                        Some(rest) => format!("{addr}:{rest}"),
                        None => addr,
                    }
                })
                .collect();
            sw.push(format!("GCRECOMP_MEMWATCH={}", spec.join(",")));
        }
        match self.strict {
            1 => sw.push("GCRECOMP_STRICT_MEM=1".into()),
            2 => sw.push("GCRECOMP_STRICT_MEM=stop".into()),
            _ => {}
        }
        if self.sdk {
            sw.push("GCRECOMP_SDK_LOG=1".into());
        }
        if self.mmio {
            sw.push("GCRECOMP_MMIO_LOG=1".into());
        }
        if self.threads {
            sw.push("GCRECOMP_THREAD_LOG=1".into());
        }
        if self.gx_count > 0 {
            sw.push(format!("GCRECOMP_GX_DUMP={}:{}", self.gx_first, self.gx_count));
        }
        if self.gx_markers {
            sw.push("GCRECOMP_GX_MARKERS=1".into());
        }
        if !self.skip.trim().is_empty() {
            let spec: Vec<String> = self
                .skip
                .split(',')
                .filter(|e| !e.trim().is_empty())
                .map(|e| {
                    let mut p = e.trim().splitn(2, '=');
                    let head = p.next().unwrap_or("");
                    let addr = resolve(a, head).map(|x| format!("{x:08X}")).unwrap_or_else(|| head.to_string());
                    match p.next() {
                        Some(r) => format!("{addr}={}", r.trim().trim_start_matches("0x")),
                        None => addr,
                    }
                })
                .collect();
            sw.push(format!("GCRECOMP_SKIP={}", spec.join(",")));
        }
        if !self.play_input.trim().is_empty() {
            sw.push(format!("GCRECOMP_INPUT_PLAY={}", self.play_input.trim()));
        }
        sw.extend(self.extra.iter().cloned());
        Ok(RunOptions {
            seconds: self.seconds,
            switches: sw,
            autopress: self.autopress.clone(),
            screenshots: self.screenshots,
            log_level: String::new(),
            tools: true,
        })
    }
}

/// Everything one tools run wrote.
#[derive(Clone, Debug, Default)]
pub struct ToolsRun {
    pub dir: PathBuf,
    pub log: PathBuf,
    pub state: Vec<Value>,
    pub memwatch: Vec<Value>,
    pub badmem: Vec<Value>,
    pub sdk: Vec<Value>,
    pub sdk_counts: String,
    pub missing: Vec<Value>,
    pub crash: Vec<Value>,
    pub overrides: String,
    pub mmio: Vec<Value>,
    pub mmio_table: String,
    pub threads: Vec<Value>,
    pub ring: String,
    pub ring_crash: String,
    pub gx_frames: Vec<PathBuf>,
    pub snapshots: Vec<PathBuf>,
    pub input_recording: Option<PathBuf>,
}

fn jsonl(p: &Path) -> Vec<Value> {
    fs::read_to_string(p)
        .map(|t| t.lines().filter_map(|l| serde_json::from_str(l).ok()).collect())
        .unwrap_or_default()
}

fn text(p: &Path) -> String {
    fs::read_to_string(p).unwrap_or_default()
}

impl ToolsRun {
    pub fn load(dir: &Path) -> ToolsRun {
        let mut gx: Vec<PathBuf> = Vec::new();
        let mut snaps: Vec<PathBuf> = Vec::new();
        if let Ok(rd) = fs::read_dir(dir) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().to_string();
                if n.starts_with("gx-frame-") {
                    gx.push(e.path());
                } else if n.starts_with("snap-") && e.path().is_dir() {
                    snaps.push(e.path());
                }
            }
        }
        gx.sort();
        snaps.sort();
        let rec = dir.join("input.gcin");
        ToolsRun {
            dir: dir.to_path_buf(),
            log: dir.with_extension("log"),
            state: jsonl(&dir.join("state.jsonl")),
            memwatch: jsonl(&dir.join("memwatch.jsonl")),
            badmem: jsonl(&dir.join("badmem.jsonl")),
            sdk: jsonl(&dir.join("sdk.jsonl")),
            sdk_counts: text(&dir.join("sdk-counts.txt")),
            missing: jsonl(&dir.join("missing.jsonl")),
            crash: jsonl(&dir.join("crash.jsonl")),
            overrides: text(&dir.join("overrides.txt")),
            mmio: jsonl(&dir.join("mmio.jsonl")),
            mmio_table: text(&dir.join("mmio.txt")),
            threads: jsonl(&dir.join("threads.jsonl")),
            ring: text(&dir.join("ring.txt")),
            ring_crash: text(&dir.join("ring-crash.txt")),
            gx_frames: gx,
            snapshots: snaps,
            input_recording: rec.is_file().then_some(rec),
        }
    }

    /// Latest tools run of a game (newest run-*.tools folder).
    pub fn latest(paths: &Paths) -> Option<ToolsRun> {
        let mut v: Vec<PathBuf> = fs::read_dir(&paths.logs_dir)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir() && p.extension().is_some_and(|x| x == "tools"))
            .collect();
        v.sort();
        v.pop().map(|d| ToolsRun::load(&d))
    }

    pub fn summary_json(&self) -> Value {
        let polls: Vec<&Value> = self.mmio.iter().filter(|m| m["op"] == "poll").collect();
        let deadlocks: Vec<&Value> = self.threads.iter().filter(|t| t["ev"] == "deadlock").collect();
        json!({
            "dir": self.dir.display().to_string(),
            "log": self.log.display().to_string(),
            "crash": self.crash,
            "cpu_state_records": self.state.len(),
            "memwatch_hits": self.memwatch.len(),
            "bad_memory_accesses": self.badmem.len(),
            "missing_indirect_targets": self.missing.len(),
            "sdk_calls_logged": self.sdk.len(),
            "mmio_polling_loops": polls,
            "thread_events": self.threads.len(),
            "deadlocks": deadlocks,
            "gx_frames": self.gx_frames.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            "snapshots": self.snapshots.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            "overrides": self.overrides.lines().collect::<Vec<_>>(),
            "ring_entries": self.ring.lines().count().saturating_sub(1),
        })
    }

    pub fn section_json(&self, name: &str) -> Option<Value> {
        Some(match name {
            "state" => json!(self.state.iter().map(decorate_state).collect::<Vec<_>>()),
            "memwatch" => json!(self.memwatch),
            "badmem" => json!(self.badmem),
            "sdk" => json!({ "counts": self.sdk_counts, "calls": self.sdk }),
            "missing" => json!(self.missing),
            "crash" => json!({ "crash": self.crash, "ring": self.ring_crash }),
            "mmio" => json!({ "table": self.mmio_table, "accesses": self.mmio }),
            "threads" => json!(self.threads),
            "ring" => json!(self.ring),
            "gx" => json!(self
                .gx_frames
                .iter()
                .map(|p| json!({ "file": p.display().to_string(), "text": text(p) }))
                .collect::<Vec<_>>()),
            "snapshots" => json!(self.snapshots.iter().map(|p| snapshot_json(p)).collect::<Vec<_>>()),
            _ => return None,
        })
    }
}

// ------------------------------------------------- CPU state formatting --

fn hexv(v: &Value) -> u64 {
    v.as_str().and_then(|s| u64::from_str_radix(s, 16).ok()).unwrap_or(0)
}

/// GQR: load/store quantization type and scale (psq_l / psq_st).
pub fn gqr_text(g: u32) -> String {
    let ty = |t: u32| ["f32", "?1", "?2", "?3", "u8", "u16", "s8", "s16"][(t & 7) as usize];
    let sc = |s: u32| {
        let v = ((s & 0x3F) << 26) as i32 >> 26;
        v
    };
    format!(
        "load {} scale 2^{} | store {} scale 2^{}",
        ty(g >> 16),
        -sc(g >> 24),
        ty(g),
        sc(g >> 8)
    )
}

/// CR as eight LT/GT/EQ/SO fields.
pub fn cr_text(cr: u32) -> String {
    (0..8)
        .map(|f| {
            let n = (cr >> (28 - 4 * f)) & 0xF;
            let mut s = String::new();
            for (b, name) in [(8, "LT"), (4, "GT"), (2, "EQ"), (1, "SO")] {
                if n & b != 0 {
                    s += name;
                    s.push(' ');
                }
            }
            format!("cr{f}[{}]", s.trim())
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn xer_text(x: u32) -> String {
    format!(
        "SO={} OV={} CA={} count={}",
        x >> 31,
        (x >> 30) & 1,
        (x >> 29) & 1,
        x & 0x7F
    )
}

/// Rows (register, value text) of one state record, ordered for display.
pub fn state_rows(v: &Value) -> Vec<(String, String)> {
    let mut r = Vec::new();
    for (k, f) in [("pc", 0), ("lr", 0), ("ctr", 0), ("msr", 0), ("hid2", 0)] {
        let _ = f;
        r.push((k.to_uppercase(), format!("{:08X}", hexv(&v[k]))));
    }
    let cr = hexv(&v["cr"]) as u32;
    r.push(("CR".into(), format!("{cr:08X}  {}", cr_text(cr))));
    let xer = hexv(&v["xer"]) as u32;
    r.push(("XER".into(), format!("{xer:08X}  {}", xer_text(xer))));
    r.push(("FPSCR".into(), format!("{:08X}", hexv(&v["fpscr"]))));
    if let Some(g) = v["gpr"].as_array() {
        for (i, x) in g.iter().enumerate() {
            let n = hexv(x) as u32;
            r.push((format!("r{i}"), format!("{n:08X}  ({})", n as i32)));
        }
    }
    if let (Some(f), Some(p1)) = (v["fpr"].as_array(), v["ps1"].as_array()) {
        for i in 0..f.len().min(p1.len()) {
            let a = f64::from_bits(hexv(&f[i]));
            let b = f64::from_bits(hexv(&p1[i]));
            r.push((format!("f{i}"), format!("ps0 {a:<14} ps1 {b:<14} ({:016X})", hexv(&f[i]))));
        }
    }
    if let Some(g) = v["gqr"].as_array() {
        for (i, x) in g.iter().enumerate() {
            let n = hexv(x) as u32;
            r.push((format!("GQR{i}"), format!("{n:08X}  {}", gqr_text(n))));
        }
    }
    r
}

fn decorate_state(v: &Value) -> Value {
    let mut v = v.clone();
    if v.get("gpr").is_some() {
        v["readable"] = json!(state_rows(&v).into_iter().map(|(k, t)| format!("{k}: {t}")).collect::<Vec<_>>());
    }
    v
}

// --------------------------------------------------------------- memory --

/// Bytes of a snapshot: RAM (0x80000000.., 0xC0000000..) or ARAM (0x0..0x1000000 with `aram`).
pub fn snap_bytes(snap: &Path, addr: u32, len: usize, aram: bool) -> Result<Vec<u8>, String> {
    let (file, off) = if aram {
        ("aram.bin", addr as usize)
    } else {
        ("ram.bin", (addr & 0x01FF_FFFF) as usize)
    };
    let mut f = fs::File::open(snap.join(file)).map_err(|e| format!("{}: {e}", snap.join(file).display()))?;
    use std::io::Seek;
    f.seek(std::io::SeekFrom::Start(off as u64)).map_err(|e| e.to_string())?;
    let mut b = vec![0u8; len];
    let n = f.read(&mut b).map_err(|e| e.to_string())?;
    b.truncate(n);
    Ok(b)
}

/// Read `fields` like "u32 flags; f32 x; f32 y; u16 id; ptr next; s8 hp; 12 pad"
/// at `bytes` (big-endian).
pub fn struct_view(bytes: &[u8], layout: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut at = 0usize;
    for field in layout.split([';', ',', '\n']).map(str::trim).filter(|f| !f.is_empty()) {
        let mut p = field.split_whitespace();
        let ty = p.next().unwrap_or("");
        let name = p.next().unwrap_or("").to_string();
        let size = match ty {
            "u8" | "s8" | "bool" => 1,
            "u16" | "s16" => 2,
            "u32" | "s32" | "f32" | "ptr" => 4,
            "f64" | "u64" => 8,
            n => n.parse().unwrap_or(4),
        };
        let b = bytes.get(at..at + size);
        let val = match (ty, b) {
            (_, None) => "(past the end)".into(),
            ("u8", Some(b)) => format!("{}", b[0]),
            ("s8", Some(b)) => format!("{}", b[0] as i8),
            ("bool", Some(b)) => format!("{}", b[0] != 0),
            ("u16", Some(b)) => format!("{}", u16::from_be_bytes([b[0], b[1]])),
            ("s16", Some(b)) => format!("{}", i16::from_be_bytes([b[0], b[1]])),
            ("u32", Some(b)) => format!("{} (0x{:08X})", u32::from_be_bytes([b[0], b[1], b[2], b[3]]), u32::from_be_bytes([b[0], b[1], b[2], b[3]])),
            ("s32", Some(b)) => format!("{}", i32::from_be_bytes([b[0], b[1], b[2], b[3]])),
            ("f32", Some(b)) => fnum(f32::from_be_bytes([b[0], b[1], b[2], b[3]]) as f64),
            ("ptr", Some(b)) => format!("0x{:08X}", u32::from_be_bytes([b[0], b[1], b[2], b[3]])),
            ("f64", Some(b)) => format!("{}", f64::from_be_bytes(b.try_into().unwrap_or([0; 8]))),
            ("u64", Some(b)) => format!("0x{:016X}", u64::from_be_bytes(b.try_into().unwrap_or([0; 8]))),
            (_, Some(b)) => b.iter().map(|x| format!("{x:02X}")).collect::<Vec<_>>().join(" "),
        };
        out.push((format!("+0x{at:X} {ty} {name}"), val));
        at += size;
    }
    out
}

/// A float readably: plain for everyday magnitudes, scientific otherwise.
fn fnum(x: f64) -> String {
    let a = x.abs();
    if a == 0.0 || (1e-5..1e9).contains(&a) || !x.is_finite() {
        format!("{x}")
    } else {
        format!("{x:e}")
    }
}

/// All big-endian readings of the bytes at one address.
pub fn interpret(b: &[u8]) -> Vec<(&'static str, String)> {
    let mut v = Vec::new();
    if let Some(x) = b.first() {
        v.push(("u8 / s8", format!("{x} / {}", *x as i8)));
    }
    if b.len() >= 2 {
        let x = u16::from_be_bytes([b[0], b[1]]);
        v.push(("u16 / s16", format!("{x} / {}", x as i16)));
    }
    if b.len() >= 4 {
        let x = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        v.push(("u32 / s32", format!("{x} / {} (0x{x:08X})", x as i32)));
        v.push(("f32", fnum(f32::from_bits(x) as f64)));
    }
    if b.len() >= 8 {
        v.push(("f64", fnum(f64::from_be_bytes(b[..8].try_into().unwrap_or([0; 8])))));
    }
    v
}

/// Changed byte ranges between two snapshots' RAM (first `max`).
pub fn snap_diff(a: &Path, b: &Path, max: usize) -> Result<(usize, Vec<(u32, usize)>), String> {
    let x = fs::read(a.join("ram.bin")).map_err(|e| e.to_string())?;
    let y = fs::read(b.join("ram.bin")).map_err(|e| e.to_string())?;
    let mut ranges = Vec::new();
    let mut total = 0;
    let mut i = 0;
    let n = x.len().min(y.len());
    while i < n {
        if x[i] != y[i] {
            let s = i;
            // Merge gaps under 16 bytes.
            let mut end = i;
            while i < n && (x[i] != y[i] || i - end < 16) {
                if x[i] != y[i] {
                    end = i + 1;
                    total += 1;
                }
                i += 1;
            }
            if ranges.len() < max {
                ranges.push((0x8000_0000 + s as u32, end - s));
            }
        } else {
            i += 1;
        }
    }
    Ok((total, ranges))
}

pub fn snapshot_json(p: &Path) -> Value {
    let cpu: Value = fs::read_to_string(p.join("cpu.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null);
    json!({
        "dir": p.display().to_string(),
        "label": cpu["label"],
        "function": cpu["name"],
        "backtrace": cpu["backtrace"],
        "files": fs::read_dir(p).map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect::<Vec<_>>()).unwrap_or_default(),
    })
}

// ----------------------------------------------------------- symbols.txt --

/// Add a function the game called through a pointer to symbols.txt (so the
/// next recompile emits it). Returns the line added.
pub fn add_symbol(a: &Analysis, addr: u32, name: &str) -> Result<String, String> {
    let path = a.paths.symbols.clone().ok_or("this game has no symbols.txt yet (Decompile first)")?;
    let text = fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let needle = format!(".text:0x{addr:08X};");
    if text.contains(&needle) {
        return Err(format!("0x{addr:08X} is already in symbols.txt"));
    }
    let name = if name.trim().is_empty() { format!("fn_{addr:08X}") } else { name.trim().to_string() };
    let line = format!("{name} = .text:0x{addr:08X}; // type:function scope:global");
    let mut f = fs::OpenOptions::new().append(true).open(&path).map_err(|e| e.to_string())?;
    let nl = if text.ends_with('\n') { "" } else { "\n" };
    write!(f, "{nl}{line}\n").map_err(|e| e.to_string())?;
    Ok(line)
}

// --------------------------------------------------------------- Dolphin --

/// Registers read from Dolphin's GDB stub.
#[derive(Clone, Debug, Default)]
pub struct DolphinState {
    pub gpr: Vec<u32>,
    pub fpr: Vec<u64>,
    pub pc: u32,
    pub msr: u32,
    pub cr: u32,
    pub lr: u32,
    pub ctr: u32,
    pub xer: u32,
    pub memory: Vec<(u32, Vec<u8>)>,
}

struct Gdb {
    s: TcpStream,
}

impl Gdb {
    fn connect(port: u16, wait: Duration) -> Result<Gdb, String> {
        let t0 = Instant::now();
        loop {
            match TcpStream::connect(("127.0.0.1", port)) {
                Ok(s) => {
                    s.set_read_timeout(Some(Duration::from_secs(120))).ok();
                    return Ok(Gdb { s });
                }
                Err(e) if t0.elapsed() > wait => {
                    return Err(format!(
                        "can't connect to Dolphin's GDB stub on port {port} ({e}). Dolphin needs a build with the GDB stub and GDBPort set (the studio passes -C Dolphin.General.GDBPort={port})."
                    ))
                }
                Err(_) => std::thread::sleep(Duration::from_millis(300)),
            }
        }
    }

    fn send(&mut self, cmd: &str) -> Result<String, String> {
        let sum: u8 = cmd.bytes().fold(0u8, |a, b| a.wrapping_add(b));
        let pkt = format!("${cmd}#{sum:02x}");
        self.s.write_all(pkt.as_bytes()).map_err(|e| e.to_string())?;
        self.read_packet()
    }

    fn read_packet(&mut self) -> Result<String, String> {
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        // Skip acks until '$', read to '#', then the 2 checksum digits.
        loop {
            self.s.read_exact(&mut byte).map_err(|e| format!("Dolphin: {e}"))?;
            if byte[0] == b'$' {
                break;
            }
        }
        loop {
            self.s.read_exact(&mut byte).map_err(|e| format!("Dolphin: {e}"))?;
            if byte[0] == b'#' {
                break;
            }
            buf.push(byte[0]);
        }
        let mut cs = [0u8; 2];
        self.s.read_exact(&mut cs).map_err(|e| e.to_string())?;
        let _ = self.s.write_all(b"+");
        Ok(String::from_utf8_lossy(&buf).to_string())
    }
}

fn hex_bytes(s: &str) -> Vec<u8> {
    (0..s.len() / 2).filter_map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()).collect()
}

/// Start Dolphin on the disc with its GDB stub, stop at `addr` on hit `hit`,
/// read the registers and the memory ranges, then close Dolphin.
pub fn dolphin_capture(
    log: &dyn Fn(String),
    dolphin: &Path,
    disc: &Path,
    port: u16,
    addr: u32,
    hit: u32,
    ranges: &[(u32, u32)],
) -> Result<DolphinState, String> {
    log(format!("Starting {} with the GDB stub on port {port}", dolphin.display()));
    let mut child = std::process::Command::new(dolphin)
        .arg("-b")
        .arg("-C")
        .arg(format!("Dolphin.General.GDBPort={port}"))
        .arg("-e")
        .arg(disc)
        .spawn()
        .map_err(|e| format!("can't start Dolphin: {e}"))?;
    let result = (|| {
        let mut g = Gdb::connect(port, Duration::from_secs(60))?;
        let _ = g.send("?");
        let r = g.send(&format!("Z0,{addr:x},4"))?;
        if r != "OK" {
            return Err(format!("Dolphin refused the breakpoint at 0x{addr:08X} ({r:?})"));
        }
        for n in 1..=hit.max(1) {
            log(format!("Continuing to hit {n} of 0x{addr:08X}"));
            let r = g.send("c")?;
            if !(r.starts_with('S') || r.starts_with('T')) {
                return Err(format!("Dolphin stopped unexpectedly: {r}"));
            }
        }
        let regs = g.send("g")?;
        let b = hex_bytes(&regs);
        let w = |i: usize| b.get(i..i + 4).map_or(0, |x| u32::from_be_bytes([x[0], x[1], x[2], x[3]]));
        let mut st = DolphinState {
            gpr: (0..32).map(|i| w(i * 4)).collect(),
            ..Default::default()
        };
        let fbase = 128;
        st.fpr = (0..32)
            .map(|i| b.get(fbase + i * 8..fbase + i * 8 + 8).map_or(0, |x| u64::from_be_bytes(x.try_into().unwrap_or([0; 8]))))
            .collect();
        let sbase = fbase + 256;
        st.pc = w(sbase);
        st.msr = w(sbase + 4);
        st.cr = w(sbase + 8);
        st.lr = w(sbase + 12);
        st.ctr = w(sbase + 16);
        st.xer = w(sbase + 20);
        for &(a, len) in ranges {
            let m = g.send(&format!("m{a:x},{len:x}"))?;
            st.memory.push((a, hex_bytes(&m)));
        }
        let _ = g.send(&format!("z0,{addr:x},4"));
        Ok(st)
    })();
    let _ = child.kill();
    result
}

/// Compare our state record ("before" at the same function/hit) and snapshot
/// with Dolphin's. Returns (register, ours, dolphin) for every difference.
pub fn compare(ours: &Value, snap: Option<&Path>, d: &DolphinState) -> Vec<(String, String, String)> {
    let mut diff = Vec::new();
    let mut cmp = |name: String, a: u64, b: u64, w: usize| {
        if a != b {
            diff.push((name, format!("{a:0w$X}"), format!("{b:0w$X}")));
        }
    };
    if let Some(g) = ours["gpr"].as_array() {
        for (i, x) in g.iter().enumerate() {
            cmp(format!("r{i}"), hexv(x), d.gpr.get(i).copied().unwrap_or(0) as u64, 8);
        }
    }
    if let Some(f) = ours["fpr"].as_array() {
        for (i, x) in f.iter().enumerate() {
            cmp(format!("f{i}"), hexv(x), d.fpr.get(i).copied().unwrap_or(0), 16);
        }
    }
    cmp("LR".into(), hexv(&ours["lr"]), d.lr as u64, 8);
    cmp("CTR".into(), hexv(&ours["ctr"]), d.ctr as u64, 8);
    cmp("CR".into(), hexv(&ours["cr"]), d.cr as u64, 8);
    cmp("XER".into(), hexv(&ours["xer"]), d.xer as u64, 8);
    if let Some(s) = snap {
        for (a, bytes) in &d.memory {
            if let Ok(mine) = snap_bytes(s, *a, bytes.len(), false) {
                for (i, (x, y)) in mine.iter().zip(bytes).enumerate() {
                    if x != y {
                        // Report the word that differs.
                        let wa = (a + i as u32) & !3;
                        let wo = (wa - a) as usize;
                        let word = |v: &[u8]| v.get(wo..wo + 4).map_or(0, |b| u32::from_be_bytes([b[0], b[1], b[2], b[3]])) as u64;
                        cmp(format!("mem 0x{wa:08X}"), word(&mine), word(bytes), 8);
                        break;
                    }
                }
            }
        }
    }
    diff
}

// ------------------------------------------------------------------- CLI --

/// `debug <ID> tools ...` (JSON out, for scripts and AI assistants).
pub fn cli(a: &Analysis, rest: &[&str]) -> i32 {
    let out = |v: Value| println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
    let fail = |m: String| {
        println!("{}", json!({ "ok": false, "error": m }));
        1
    };
    let sub = rest.first().copied().unwrap_or("results");
    let args = &rest[rest.len().min(1)..];
    let kv = |k: &str| args.iter().find_map(|r| r.strip_prefix(&format!("{k}=")[..]).map(str::to_string));
    let flag = |k: &str| args.iter().any(|r| *r == k);
    let load = || -> Option<ToolsRun> {
        match kv("dir") {
            Some(d) => Some(ToolsRun::load(Path::new(&d))),
            None => ToolsRun::latest(&a.paths),
        }
    };
    match sub {
        "run" => {
            let mut o = ToolOptions::default();
            for r in args {
                let (k, v) = r.split_once('=').unwrap_or((r, ""));
                match k {
                    "seconds" => o.seconds = v.parse().unwrap_or(30),
                    "func" => o.function = v.to_string(),
                    "hit" => o.hit = v.parse().unwrap_or(1),
                    "state" => o.state = true,
                    "dump" => o.dump_at = true,
                    "watch" => o.watch = true,
                    "ring" => o.ring = v.parse().unwrap_or(2000),
                    "mem" => o.memwatch = v.to_string(),
                    "strict" => o.strict = match v { "0" => 0, "stop" => 2, _ => 1 },
                    "sdk" => o.sdk = true,
                    "mmio" => o.mmio = true,
                    "threads" => o.threads = true,
                    "gx" => {
                        let mut p = v.split(':');
                        o.gx_first = p.next().and_then(|x| x.parse().ok()).unwrap_or(0);
                        o.gx_count = p.next().and_then(|x| x.parse().ok()).unwrap_or(1);
                    }
                    "markers" => o.gx_markers = true,
                    "skip" => o.skip = v.to_string(),
                    "record" => o.extra.push("GCRECOMP_INPUT_RECORD=1".into()),
                    "play" => o.play_input = v.to_string(),
                    "autopress" => o.autopress = v.to_string(),
                    "screenshots" => o.screenshots = true,
                    _ => o.extra.push(r.to_string()),
                }
            }
            let ro = match o.to_run(a) {
                Ok(x) => x,
                Err(e) => return fail(e),
            };
            let ctx = crate::jobs::Ctx::default();
            ctx.echo_stderr();
            match crate::debug::run(&ctx, &a.paths, &ro) {
                Ok(log) => {
                    let r = ToolsRun::load(&log.with_extension("tools"));
                    out(json!({ "ok": true, "switches": ro.switches, "summary": r.summary_json() }));
                }
                Err(e) => return fail(e),
            }
        }
        "results" => {
            let Some(r) = load() else { return fail("no tools run yet (debug <ID> tools run ...)".into()) };
            let what = args.iter().find(|x| !x.contains('=')).copied().unwrap_or("summary");
            if what == "summary" {
                out(r.summary_json());
            } else {
                match r.section_json(what) {
                    Some(v) => out(v),
                    None => return fail(format!("unknown section {what}")),
                }
            }
        }
        "mem" => {
            let Some(r) = load() else { return fail("no tools run yet".into()) };
            if r.snapshots.is_empty() {
                return fail("that run has no snapshots (run with func=... dump, or press F5 in the game)".into());
            }
            let n: usize = kv("snap").and_then(|x| x.parse().ok()).unwrap_or(r.snapshots.len());
            let Some(snap) = r.snapshots.get(n.saturating_sub(1)) else { return fail(format!("no snapshot {n}")) };
            let Some(key) = args.iter().find(|x| !x.contains('=') && **x != "aram") else { return fail("give an address or symbol".into()) };
            let Some(addr) = resolve(a, key) else { return fail(format!("can't resolve {key}")) };
            let len = kv("len").and_then(|x| x.parse().ok()).unwrap_or(256usize).min(0x10000);
            match snap_bytes(snap, addr, len, flag("aram")) {
                Ok(b) => {
                    let rows: Vec<String> = b
                        .chunks(16)
                        .enumerate()
                        .map(|(i, c)| format!("{:08X}  {}", addr + 16 * i as u32, c.iter().map(|x| format!("{x:02X}")).collect::<Vec<_>>().join(" ")))
                        .collect();
                    out(json!({
                        "snapshot": snap.display().to_string(),
                        "addr": format!("{addr:08X}"),
                        "hex": rows,
                        "as": interpret(&b).into_iter().map(|(k, v)| json!({ "type": k, "value": v })).collect::<Vec<_>>(),
                        "struct": kv("layout").map(|l| struct_view(&b, &l).into_iter().map(|(k, v)| format!("{k} = {v}")).collect::<Vec<_>>()),
                    }));
                }
                Err(e) => return fail(e),
            }
        }
        "diff" => {
            let Some(r) = load() else { return fail("no tools run yet".into()) };
            let pick = |i: usize| args.get(i).and_then(|x| x.parse::<usize>().ok()).and_then(|n| r.snapshots.get(n.saturating_sub(1)));
            let (Some(x), Some(y)) = (pick(0), pick(1)) else {
                return fail(format!("give two snapshot numbers 1..{}", r.snapshots.len()));
            };
            match snap_diff(x, y, 500) {
                Ok((n, ranges)) => out(json!({
                    "bytes_changed": n,
                    "ranges": ranges.iter().map(|(a, l)| json!({ "addr": format!("{a:08X}"), "len": l })).collect::<Vec<_>>(),
                })),
                Err(e) => return fail(e),
            }
        }
        "addmissing" => {
            let Some(r) = load() else { return fail("no tools run yet".into()) };
            let mut v: Vec<u32> = r.missing.iter().filter_map(|m| m["target"].as_str().and_then(|s| u32::from_str_radix(s, 16).ok())).collect();
            v.sort();
            v.dedup();
            let res: Vec<Value> = v
                .iter()
                .map(|x| match add_symbol(a, *x, "") {
                    Ok(l) => json!({ "addr": format!("{x:08X}"), "added": l }),
                    Err(e) => json!({ "addr": format!("{x:08X}"), "error": e }),
                })
                .collect();
            out(json!({ "ok": true, "results": res, "next": "recompile the game to include them" }));
        }
        "dolphin" => {
            let Some(r) = load() else { return fail("no tools run yet".into()) };
            let Some(before) = r.state.iter().find(|v| v["when"] == "before").cloned() else {
                return fail("the latest tools run has no CPU state: run 'tools run func=<f> state dump' first".into());
            };
            let addr = before["func"].as_str().and_then(|s| u32::from_str_radix(s, 16).ok()).unwrap_or(0);
            let hit = before["hit"].as_u64().unwrap_or(1) as u32;
            let exe = kv("dolphin").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("Dolphin.exe"));
            let port = kv("port").and_then(|p| p.parse().ok()).unwrap_or(2345);
            let ranges: Vec<(u32, u32)> = kv("mem")
                .unwrap_or_default()
                .split(',')
                .filter_map(|e| {
                    let mut p = e.trim().split(':');
                    let x = u32::from_str_radix(p.next()?.trim().trim_start_matches("0x"), 16).ok()?;
                    Some((x, p.next().and_then(|n| n.parse().ok()).unwrap_or(16u32).min(0x1000)))
                })
                .collect();
            let snap = r.snapshots.iter().find(|p| p.to_string_lossy().contains(&format!("at-{addr:08X}"))).cloned();
            let disc = a.paths.game_dir.join("disc.iso");
            match dolphin_capture(&|m| eprintln!("{m}"), &exe, &disc, port, addr, hit, &ranges) {
                Ok(d) => {
                    let diff = compare(&before, snap.as_deref(), &d);
                    let v: Vec<Value> = diff.iter().map(|(k, x, y)| json!({ "what": k, "ours": x, "dolphin": y })).collect();
                    let _ = fs::write(r.dir.join("dolphin-compare.json"), serde_json::to_string_pretty(&v).unwrap_or_default());
                    out(json!({ "ok": true, "function": before["name"], "hit": hit, "differences": v }));
                }
                Err(e) => return fail(e),
            }
        }
        _ => return fail(format!("unknown tools command {sub}: run, results, mem, diff, addmissing, dolphin")),
    }
    0
}
