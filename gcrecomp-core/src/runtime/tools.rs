//! Runtime debugging tools, driven by GCRecomp Studio's Debug > Tools page and
//! `--cli debug <ID> tools ...`.
//!
//! Everything is off unless its `GCRECOMP_*` switch is set, so a normal run
//! pays one relaxed atomic load per function entry and per memory access.
//! Results are text files (mostly one JSON object per line) in
//! `GCRECOMP_TOOLS_DIR` (default `debug-tools` beside the game), which the
//! studio reads:
//!
//! | switch | file | tool |
//! |---|---|---|
//! | `GCRECOMP_STATE=addr[:hit]` | state.jsonl | full Gekko state before/after one call, with the RAM it changed |
//! | `GCRECOMP_RING=N` | ring.txt | last N function entries (time, caller, r3-r6), per thread |
//! | `GCRECOMP_MEMWATCH=addr[:len][:r\|w\|rw],...` | memwatch.jsonl | every read/write of those bytes, by function, with a backtrace |
//! | `GCRECOMP_STRICT_MEM=1\|stop` | badmem.jsonl | accesses outside RAM/MMIO (out-of-bounds pointers); `stop` ends the run there |
//! | `GCRECOMP_SDK_LOG=1` | sdk.jsonl, sdk-counts.txt | calls into SDK libraries (OS, DVD, VI, PAD, AI, AR, CARD, GX, ...) with arguments |
//! | `GCRECOMP_SKIP=addr[=r3],...` | overrides.txt | skip a function (return at once, optional r3) |
//! | `GCRECOMP_DUMP_AT=addr[:hit]` | snap-*/ | snapshot when a function is entered |
//! | `GCRECOMP_WATCH=addr` | (log) | log every entry into one function |
//! | always, when a tools dir is set | missing.jsonl | indirect calls to addresses with no code, with caller and backtrace |
//!
//! The game runtime adds MMIO, thread, GX and input tools and snapshot parts
//! through [`out`] and [`add_snapshot_part`].

use super::context::CpuContext;
use super::memory::MemoryManager;
use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

/// Runs a recompiled function by address (the game's dispatcher).
pub type Dispatch = fn(u32, &mut CpuContext, &mut MemoryManager);
/// Writes one more part of a snapshot into its folder.
pub type SnapshotPart = fn(&Path, &MemoryManager);

struct Config {
    dir: Option<PathBuf>,
    watch: u32,
    watch_n: u32,
    state: Option<(u32, u32)>,
    ring: usize,
    sdk: bool,
    skip: HashMap<u32, Option<u32>>,
    dump_at: Option<(u32, u32)>,
    memwatch: Vec<(u32, u32, bool, bool)>,
    strict: u8,
}

/// 0 = not read yet, 1 = nothing to do on function entry, 2 = entry tools on.
static ENTER: AtomicU8 = AtomicU8::new(0);
/// Memory-access tools (watchpoints) on.
pub static MEM_HOOK: AtomicBool = AtomicBool::new(false);
static CONFIG: OnceLock<Config> = OnceLock::new();
static START: OnceLock<Instant> = OnceLock::new();
static SYMS: OnceLock<Vec<(u32, String)>> = OnceLock::new();
static SDK_FUNCS: OnceLock<HashMap<u32, String>> = OnceLock::new();
static DISPATCH: OnceLock<Dispatch> = OnceLock::new();
static PARTS: Mutex<Vec<SnapshotPart>> = Mutex::new(Vec::new());
static FILES: Mutex<Option<HashMap<String, File>>> = Mutex::new(None);
static RING: Mutex<VecDeque<RingEntry>> = Mutex::new(VecDeque::new());
static SNAP_REQUEST: AtomicBool = AtomicBool::new(false);
static SNAP_N: AtomicU32 = AtomicU32::new(0);

thread_local! {
    /// The CPU context and memory this host thread runs with (for backtraces
    /// from places that don't get them passed, like the panic hook).
    static CUR: Cell<(*mut CpuContext, *mut MemoryManager)> = const { Cell::new((std::ptr::null_mut(), std::ptr::null_mut())) };
    static IN_STATE: Cell<bool> = const { Cell::new(false) };
    static THREAD: Cell<u32> = const { Cell::new(0) };
}

#[derive(Clone, Copy)]
struct RingEntry {
    us: u64,
    thread: u32,
    addr: u32,
    lr: u32,
    args: [u32; 4],
    sp: u32,
}

fn hex(s: &str) -> Option<u32> {
    let s = s.trim();
    let s = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
    u32::from_str_radix(s, 16).ok()
}

fn addr_hit(v: &str) -> Option<(u32, u32)> {
    let mut p = v.split(':');
    let a = hex(p.next()?)?;
    let hit = p.next().and_then(|h| h.trim().parse().ok()).unwrap_or(1).max(1);
    Some((a, hit))
}

fn env(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.trim().is_empty())
}

fn config() -> &'static Config {
    CONFIG.get_or_init(|| {
        START.get_or_init(Instant::now);
        let dir = env("GCRECOMP_TOOLS_DIR").map(PathBuf::from);
        let skip = env("GCRECOMP_SKIP")
            .map(|v| {
                v.split(',')
                    .filter_map(|e| {
                        let mut p = e.split('=');
                        Some((hex(p.next()?)?, p.next().and_then(hex)))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let memwatch = env("GCRECOMP_MEMWATCH")
            .map(|v| {
                v.split(',')
                    .filter_map(|e| {
                        let mut p = e.split(':');
                        let a = hex(p.next()?)?;
                        let mut len = 4;
                        let (mut r, mut w) = (true, true);
                        for x in p {
                            match x.trim() {
                                "r" => (r, w) = (true, false),
                                "w" => (r, w) = (false, true),
                                "rw" | "wr" => (r, w) = (true, true),
                                n => len = n.parse().ok().or_else(|| hex(n)).unwrap_or(4),
                            }
                        }
                        Some((a, len.max(1), r, w))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let c = Config {
            watch: env("GCRECOMP_WATCH").and_then(|v| hex(&v)).unwrap_or(0),
            watch_n: env("GCRECOMP_WATCH_N").and_then(|v| v.parse().ok()).unwrap_or(100),
            state: env("GCRECOMP_STATE").and_then(|v| addr_hit(&v)),
            ring: env("GCRECOMP_RING").and_then(|v| v.parse().ok()).unwrap_or(0),
            sdk: env("GCRECOMP_SDK_LOG").is_some(),
            skip,
            dump_at: env("GCRECOMP_DUMP_AT").and_then(|v| addr_hit(&v)),
            memwatch,
            strict: match env("GCRECOMP_STRICT_MEM").as_deref() {
                None | Some("0") => 0,
                Some("stop") => 2,
                _ => 1,
            },
            dir,
        };
        let entry = c.dir.is_some()
            || c.watch != 0
            || c.state.is_some()
            || c.ring > 0
            || c.sdk
            || !c.skip.is_empty()
            || c.dump_at.is_some();
        ENTER.store(if entry { 2 } else { 1 }, Relaxed);
        MEM_HOOK.store(!c.memwatch.is_empty(), Relaxed);
        if let Some(d) = &c.dir {
            let _ = std::fs::create_dir_all(d);
            log::info!("Debug tools writing to {}", d.display());
        }
        if c.watch != 0 {
            log::info!("WATCH armed for 0x{:08X}", c.watch);
        }
        if c.ring > 0 || c.sdk {
            // Hangs end with the process being killed: keep the files current.
            std::thread::spawn(|| loop {
                std::thread::sleep(std::time::Duration::from_millis(1000));
                write_ring("ring.txt");
                write_sdk_counts();
            });
        }
        c
    })
}

/// Read the switches (also done on the first function entry).
pub fn init() {
    config();
}

/// Folder the tools write to, if the run asked for them.
pub fn dir() -> Option<&'static Path> {
    config().dir.as_deref()
}

/// Milliseconds since the tools started.
pub fn elapsed_ms() -> u64 {
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Append a line to a file in the tools folder (no-op without one).
pub fn out(file: &str, line: &str) {
    let Some(d) = dir() else { return };
    let mut g = FILES.lock().unwrap_or_else(|e| e.into_inner());
    let files = g.get_or_insert_with(HashMap::new);
    if !files.contains_key(file) {
        match File::create(d.join(file)) {
            Ok(f) => {
                files.insert(file.to_string(), f);
            }
            Err(_) => return,
        }
    }
    if let Some(f) = files.get_mut(file) {
        let _ = writeln!(f, "{line}");
    }
}

/// Replace a whole file in the tools folder.
pub fn write_file(file: &str, text: &str) {
    if let Some(d) = dir() {
        let _ = std::fs::write(d.join(file), text);
    }
}

/// The game's function names (from the generated symbol table).
pub fn set_symbols(symbols: &[(u32, &str)]) {
    let mut v: Vec<(u32, String)> = symbols.iter().map(|(a, n)| (*a, n.to_string())).collect();
    v.sort_by_key(|s| s.0);
    const SDK: &[&str] = &[
        "OS", "DVD", "VI", "PAD", "AI", "AR", "ARQ", "CARD", "GX", "EXI", "SI", "DSP", "AX", "DTK",
    ];
    let sdk: HashMap<u32, String> = v
        .iter()
        .filter(|(_, n)| {
            let t = n.trim_start_matches('_');
            SDK.iter().any(|p| {
                t.strip_prefix(p)
                    .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_uppercase() || c == '_'))
            })
        })
        .map(|(a, n)| (*a, n.clone()))
        .collect();
    let _ = SDK_FUNCS.set(sdk);
    let _ = SYMS.set(v);
}

/// How to run a recompiled function by address (needed by the CPU-state tool).
pub fn set_dispatch(f: Dispatch) {
    let _ = DISPATCH.set(f);
}

/// Another part every snapshot gets (ARAM, GX state, threads, ...).
pub fn add_snapshot_part(f: SnapshotPart) {
    PARTS.lock().unwrap_or_else(|e| e.into_inner()).push(f);
}

/// Name the OSThread this host thread runs (for the ring buffer).
pub fn set_thread(addr: u32) {
    THREAD.with(|t| t.set(addr));
}

/// `name+0xoff` for an address, or the bare address.
pub fn name(addr: u32) -> String {
    let Some(s) = SYMS.get() else { return format!("0x{addr:08X}") };
    let i = s.partition_point(|x| x.0 <= addr);
    match i.checked_sub(1).map(|i| &s[i]) {
        Some((a, n)) if addr - a < 0x10000 => {
            if addr == *a {
                n.clone()
            } else {
                format!("{n}+0x{:X}", addr - a)
            }
        }
        _ => format!("0x{addr:08X}"),
    }
}

fn r32(m: &MemoryManager, a: u32) -> Option<u32> {
    let o = a.wrapping_sub(0x8000_0000) as usize;
    let b = m.ram_slice().get(o..o + 4)?;
    Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

/// Return addresses up the PowerPC stack: LR first, then each frame's saved
/// LR along the back chain at r1 (EABI: [sp] = caller's sp, [sp+4] = LR).
pub fn backtrace(ctx: &CpuContext, mem: &MemoryManager) -> Vec<u32> {
    let mut v = vec![ctx.lr];
    let mut sp = ctx.gpr[1];
    for _ in 0..48 {
        let Some(next) = r32(mem, sp) else { break };
        if next == 0 || next <= sp || next.wrapping_sub(sp) > 0x10_0000 {
            break;
        }
        match r32(mem, next.wrapping_add(4)) {
            Some(lr) if (0x8000_0000..0x8180_0000).contains(&lr) => v.push(lr),
            _ => break,
        }
        sp = next;
    }
    v
}

/// Backtrace as names, innermost first: `fn_8012AB40 <- GameLoop+0x40 <- main+0x88`.
pub fn backtrace_text(func: u32, ctx: &CpuContext, mem: &MemoryManager) -> Vec<String> {
    let mut v = vec![name(func)];
    v.extend(backtrace(ctx, mem).into_iter().map(|a| name(a.wrapping_sub(4))));
    v
}

/// The current thread's backtrace from wherever we are (uses the context
/// saved on the last function entry; empty if the tools are off).
pub fn backtrace_here() -> Vec<String> {
    let (c, m) = CUR.with(|c| c.get());
    if c.is_null() || m.is_null() {
        return Vec::new();
    }
    // SAFETY: both live for the whole game thread; read-only diagnostics.
    let (c, m) = unsafe { (&*c, &*m) };
    backtrace_text(super::last_call(), c, m)
}

fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

fn list(v: &[String]) -> String {
    format!("[{}]", v.iter().map(|s| json_str(s)).collect::<Vec<_>>().join(","))
}

/// Every Gekko register as one JSON object (floats as numbers and raw bits).
pub fn state_json(ctx: &CpuContext) -> String {
    let gpr: Vec<String> = ctx.gpr.iter().map(|v| format!("\"{v:08X}\"")).collect();
    let fpr: Vec<String> = ctx.fpr.iter().map(|v| format!("\"{:016X}\"", v.to_bits())).collect();
    let ps1: Vec<String> = ctx.ps1.iter().map(|v| format!("\"{:016X}\"", v.to_bits())).collect();
    let gqr: Vec<String> = (0..8).map(|i| format!("\"{:08X}\"", ctx.spr.get(912 + i).copied().unwrap_or(0))).collect();
    format!(
        "\"pc\":\"{:08X}\",\"lr\":\"{:08X}\",\"ctr\":\"{:08X}\",\"cr\":\"{:08X}\",\"xer\":\"{:08X}\",\"fpscr\":\"{:08X}\",\"msr\":\"{:08X}\",\"hid2\":\"{:08X}\",\"gpr\":[{}],\"fpr\":[{}],\"ps1\":[{}],\"gqr\":[{}]",
        ctx.pc,
        ctx.lr,
        ctx.ctr,
        ctx.cr,
        ctx.xer,
        ctx.fpscr,
        ctx.msr,
        ctx.spr.get(920).copied().unwrap_or(0),
        gpr.join(","),
        fpr.join(","),
        ps1.join(","),
        gqr.join(",")
    )
}

/// Called on entry to every recompiled function (from the hook).
/// Returns true when a tool handled the call (the body is skipped).
#[inline(always)]
pub fn enter(addr: u32, ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    if ENTER.load(Relaxed) == 1 {
        return false;
    }
    enter_slow(addr, ctx, mem)
}

#[cold]
#[inline(never)]
fn enter_slow(addr: u32, ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let c = config();
    if ENTER.load(Relaxed) == 1 {
        return false;
    }
    CUR.with(|cur| cur.set((ctx as *mut _, mem as *mut _)));
    if c.ring > 0 {
        let e = RingEntry {
            us: START.get_or_init(Instant::now).elapsed().as_micros() as u64,
            thread: THREAD.with(|t| t.get()),
            addr,
            lr: ctx.lr,
            args: [ctx.gpr[3], ctx.gpr[4], ctx.gpr[5], ctx.gpr[6]],
            sp: ctx.gpr[1],
        };
        let mut r = RING.lock().unwrap_or_else(|e| e.into_inner());
        if r.len() >= c.ring {
            r.pop_front();
        }
        r.push_back(e);
    }
    if c.watch == addr {
        watch(addr, ctx, c.watch_n);
    }
    if c.sdk {
        sdk_call(addr, ctx);
    }
    if let Some(ret) = c.skip.get(&addr) {
        static SEEN: Mutex<Vec<u32>> = Mutex::new(Vec::new());
        let mut s = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if !s.contains(&addr) {
            s.push(addr);
            log::warn!("OVERRIDE: skipping {} (0x{addr:08X}){}", name(addr), ret.map(|r| format!(", r3=0x{r:08X}")).unwrap_or_default());
            out("overrides.txt", &format!("0x{addr:08X} {} skipped{}", name(addr), ret.map(|r| format!(" r3=0x{r:08X}")).unwrap_or_default()));
        }
        if let Some(r) = ret {
            ctx.gpr[3] = *r;
        }
        return true;
    }
    if let Some((a, hit)) = c.dump_at {
        if a == addr {
            static HITS: AtomicU32 = AtomicU32::new(0);
            if HITS.fetch_add(1, Relaxed) + 1 == hit {
                snapshot(&format!("at-{a:08X}"), addr, ctx, mem);
            }
        }
    }
    if let Some((a, hit)) = c.state {
        if a == addr && !IN_STATE.with(|s| s.get()) {
            static HITS: AtomicU32 = AtomicU32::new(0);
            let n = HITS.fetch_add(1, Relaxed) + 1;
            if n == hit {
                return state_call(addr, n, ctx, mem);
            }
        }
    }
    false
}

/// Run the function once between two full register dumps (CPU state tool).
fn state_call(addr: u32, hit: u32, ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    // Recompiled code doesn't keep PC; at entry it is the function.
    ctx.pc = addr;
    let bt = backtrace_text(addr, ctx, mem);
    out(
        "state.jsonl",
        &format!(
            "{{\"when\":\"before\",\"func\":\"{addr:08X}\",\"name\":{},\"hit\":{hit},\"t\":{},\"backtrace\":{},{}}}",
            json_str(&name(addr)),
            elapsed_ms(),
            list(&bt),
            state_json(ctx)
        ),
    );
    let Some(run) = DISPATCH.get() else {
        out("state.jsonl", "{\"when\":\"error\",\"message\":\"no dispatcher: only the state before the call is available\"}");
        return false;
    };
    let before = mem.ram_slice().to_vec();
    IN_STATE.with(|s| s.set(true));
    let t0 = Instant::now();
    run(addr, ctx, mem);
    let us = t0.elapsed().as_micros();
    IN_STATE.with(|s| s.set(false));
    // RAM the call changed, as ranges (first 256).
    let after = mem.ram_slice();
    let mut ranges: Vec<String> = Vec::new();
    let mut total = 0usize;
    let mut i = 0;
    while i < before.len().min(after.len()) {
        if before[i] != after[i] {
            let s = i;
            while i < before.len() && before[i] != after[i] {
                i += 1;
            }
            total += i - s;
            if ranges.len() < 256 {
                let a = 0x8000_0000u32 + s as u32;
                let bytes: String = after[s..i.min(s + 16)].iter().map(|b| format!("{b:02X}")).collect();
                let was: String = before[s..i.min(s + 16)].iter().map(|b| format!("{b:02X}")).collect();
                ranges.push(format!("{{\"addr\":\"{a:08X}\",\"len\":{},\"was\":\"{was}\",\"now\":\"{bytes}\"}}", i - s));
            }
        } else {
            i += 1;
        }
    }
    out(
        "state.jsonl",
        &format!(
            "{{\"when\":\"after\",\"func\":\"{addr:08X}\",\"name\":{},\"hit\":{hit},\"us\":{us},\"changed_bytes\":{total},\"changed\":[{}],{}}}",
            json_str(&name(addr)),
            ranges.join(","),
            state_json(ctx)
        ),
    );
    log::info!("STATE captured for {} (call #{hit}, {us} us)", name(addr));
    true
}

fn watch(addr: u32, ctx: &CpuContext, limit: u32) {
    static HITS: AtomicU32 = AtomicU32::new(0);
    let n = HITS.fetch_add(1, Relaxed) + 1;
    if n <= limit || n % 10_000 == 0 {
        log::info!(
            "WATCH 0x{addr:08X} #{n} from 0x{:08X} r3=0x{:08X} r4=0x{:08X} r5=0x{:08X} r6=0x{:08X} r7=0x{:08X} r8=0x{:08X} f1={} sp=0x{:08X}",
            ctx.lr,
            ctx.gpr[3],
            ctx.gpr[4],
            ctx.gpr[5],
            ctx.gpr[6],
            ctx.gpr[7],
            ctx.gpr[8],
            ctx.fpr[1],
            ctx.gpr[1]
        );
    }
}

static SDK_COUNTS: Mutex<Option<HashMap<u32, u64>>> = Mutex::new(None);

fn sdk_call(addr: u32, ctx: &CpuContext) {
    let Some(n) = SDK_FUNCS.get().and_then(|m| m.get(&addr)) else { return };
    let count = {
        let mut g = SDK_COUNTS.lock().unwrap_or_else(|e| e.into_inner());
        let c = g.get_or_insert_with(HashMap::new).entry(addr).or_insert(0);
        *c += 1;
        *c
    };
    if count <= 20 {
        out(
            "sdk.jsonl",
            &format!(
                "{{\"t\":{},\"func\":\"{addr:08X}\",\"name\":{},\"n\":{count},\"from\":{},\"r3\":\"{:08X}\",\"r4\":\"{:08X}\",\"r5\":\"{:08X}\",\"r6\":\"{:08X}\",\"f1\":{}}}",
                elapsed_ms(),
                json_str(n),
                json_str(&name(ctx.lr.wrapping_sub(4))),
                ctx.gpr[3],
                ctx.gpr[4],
                ctx.gpr[5],
                ctx.gpr[6],
                if ctx.fpr[1].is_finite() { ctx.fpr[1] } else { 0.0 }
            ),
        );
    }
}

fn write_sdk_counts() {
    let g = SDK_COUNTS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(m) = g.as_ref() else { return };
    let mut v: Vec<(&u32, &u64)> = m.iter().collect();
    v.sort_by(|a, b| b.1.cmp(a.1));
    let text: String = v.iter().map(|(a, n)| format!("{n}\t0x{a:08X}\t{}\n", name(**a))).collect();
    drop(g);
    write_file("sdk-counts.txt", &text);
}

fn write_ring(file: &str) {
    let r = RING.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if r.is_empty() {
        return;
    }
    let mut s = String::from("# time_us thread function caller r3 r4 r5 r6 sp (oldest first)\n");
    for e in r {
        s += &format!(
            "{} {:08X} {:08X} {} | from {} | r3={:08X} r4={:08X} r5={:08X} r6={:08X} sp={:08X}\n",
            e.us,
            e.thread,
            e.addr,
            name(e.addr),
            name(e.lr.wrapping_sub(4)),
            e.args[0],
            e.args[1],
            e.args[2],
            e.args[3],
            e.sp
        );
    }
    write_file(file, &s);
}

/// Memory-access hook (watchpoints). `value` is what was read, or for a write
/// the new value; `old` the value before a write.
#[cold]
#[inline(never)]
pub fn mem_access(a: u32, n: u32, write: bool, value: u64, old: u64) {
    let c = config();
    for &(s, len, r, w) in &c.memwatch {
        if a < s.wrapping_add(len) && a.wrapping_add(n) > s && ((write && w) || (!write && r)) {
            static HITS: AtomicU32 = AtomicU32::new(0);
            let k = HITS.fetch_add(1, Relaxed) + 1;
            if k > 20_000 {
                return;
            }
            let f = super::last_call();
            let bt = if k <= 50 { backtrace_here() } else { Vec::new() };
            out(
                "memwatch.jsonl",
                &format!(
                    "{{\"n\":{k},\"t\":{},\"op\":\"{}\",\"addr\":\"{a:08X}\",\"size\":{n},\"value\":\"{value:0w$X}\",\"old\":\"{old:0w$X}\",\"func\":\"{f:08X}\",\"name\":{},\"backtrace\":{}}}",
                    elapsed_ms(),
                    if write { "write" } else { "read" },
                    json_str(&name(f)),
                    list(&bt),
                    w = (n * 2) as usize
                ),
            );
            return;
        }
    }
}

/// An access outside RAM and the hardware registers (strict memory tool).
#[cold]
#[inline(never)]
pub fn bad_access(a: u32, n: u32, write: bool) {
    let c = config();
    if c.strict == 0 {
        return;
    }
    static SEEN: Mutex<Vec<(u32, u32)>> = Mutex::new(Vec::new());
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let total = COUNT.fetch_add(1, Relaxed) + 1;
    let f = super::last_call();
    let key = (f, a & !0xFFF);
    {
        let mut s = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if s.contains(&key) || s.len() > 500 {
            return;
        }
        s.push(key);
    }
    let what = match a {
        0 => "null pointer",
        0xE000_0000..=0xE000_3FFF => "locked L2 cache (0xE0000000), not emulated",
        0x0000_0001..=0x017F_FFFF => "physical address without 0x80000000 (missing cache bit?)",
        0x8180_0000..=0x81FF_FFFF => "past the end of the 24 MB of RAM",
        _ => "unmapped address",
    };
    let bt = backtrace_here();
    log::warn!("BAD MEMORY {} of {n} bytes at 0x{a:08X} ({what}) in {}", if write { "write" } else { "read" }, name(f));
    out(
        "badmem.jsonl",
        &format!(
            "{{\"n\":{total},\"t\":{},\"op\":\"{}\",\"addr\":\"{a:08X}\",\"size\":{n},\"what\":{},\"func\":\"{f:08X}\",\"name\":{},\"backtrace\":{}}}",
            elapsed_ms(),
            if write { "write" } else { "read" },
            json_str(what),
            json_str(&name(f)),
            list(&bt)
        ),
    );
    if c.strict == 2 {
        panic!("bad memory {} at 0x{a:08X} ({what}) in {}", if write { "write" } else { "read" }, name(f));
    }
}

/// An indirect call to an address with no recompiled function (from
/// `missing_call`): caller, LR and backtrace go to missing.jsonl.
pub fn on_missing(addr: u32, caller: u32) {
    if dir().is_none() {
        return;
    }
    let (c, _) = CUR.with(|c| c.get());
    let lr = if c.is_null() { 0 } else { unsafe { (*c).lr } };
    out(
        "missing.jsonl",
        &format!(
            "{{\"t\":{},\"target\":\"{addr:08X}\",\"caller\":\"{caller:08X}\",\"caller_name\":{},\"lr\":\"{lr:08X}\",\"backtrace\":{}}}",
            elapsed_ms(),
            json_str(&name(caller)),
            list(&backtrace_here())
        ),
    );
}

/// A crash (panic): save the call ring and the backtrace.
pub fn on_crash(msg: &str) {
    if dir().is_none() {
        return;
    }
    write_ring("ring-crash.txt");
    let bt = backtrace_here();
    out(
        "crash.jsonl",
        &format!(
            "{{\"t\":{},\"message\":{},\"func\":\"{:08X}\",\"name\":{},\"backtrace\":{}}}",
            elapsed_ms(),
            json_str(msg),
            super::last_call(),
            json_str(&name(super::last_call())),
            list(&bt)
        ),
    );
    let (c, m) = CUR.with(|c| c.get());
    if !c.is_null() && !m.is_null() {
        // SAFETY: see backtrace_here.
        let (c, m) = unsafe { (&*c, &*m) };
        snapshot("crash", super::last_call(), c, m);
    }
}

/// Ask for a snapshot at the next idle point (hotkey).
pub fn request_snapshot() {
    SNAP_REQUEST.store(true, Relaxed);
}

/// Take a requested snapshot (called by the runtime's idle tick).
pub fn poll_snapshot(ctx: &CpuContext, mem: &MemoryManager) {
    if SNAP_REQUEST.swap(false, Relaxed) {
        snapshot("hotkey", super::last_call(), ctx, mem);
    }
}

/// Save RAM, registers, the call ring and the runtime's parts (ARAM, GX,
/// threads, ...) to `snap-NNN-label/`. For inspection and diffing: a recompiled
/// game runs on host threads, so a snapshot can't be loaded back.
pub fn snapshot(label: &str, func: u32, ctx: &CpuContext, mem: &MemoryManager) {
    let Some(d) = dir() else {
        log::warn!("Snapshot asked for, but no tools folder (set GCRECOMP_TOOLS_DIR)");
        return;
    };
    let n = SNAP_N.fetch_add(1, Relaxed) + 1;
    let sd = d.join(format!("snap-{n:03}-{label}"));
    if std::fs::create_dir_all(&sd).is_err() {
        return;
    }
    let _ = std::fs::write(sd.join("ram.bin"), mem.ram_slice());
    let bt = backtrace_text(func, ctx, mem);
    let _ = std::fs::write(
        sd.join("cpu.json"),
        format!(
            "{{\"label\":{},\"t\":{},\"func\":\"{func:08X}\",\"name\":{},\"backtrace\":{},{}}}\n",
            json_str(label),
            elapsed_ms(),
            json_str(&name(func)),
            list(&bt),
            state_json(ctx)
        ),
    );
    let r = RING.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if !r.is_empty() {
        let s: String = r.iter().map(|e| format!("{} {:08X} {}\n", e.us, e.addr, name(e.addr))).collect();
        let _ = std::fs::write(sd.join("ring.txt"), s);
    }
    let parts = PARTS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    for p in parts {
        p(&sd, mem);
    }
    log::info!("SNAPSHOT {n} ({label}) saved to {}", sd.display());
}
