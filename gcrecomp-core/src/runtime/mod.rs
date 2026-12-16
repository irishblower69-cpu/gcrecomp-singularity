pub mod calling;
pub mod context;
pub mod hle;
pub mod jmp;
pub mod memory;
pub mod ppc;
pub mod rel;
pub mod sdk;
pub mod tools;

use std::sync::atomic::{AtomicBool, Ordering};

/// Wall-clock "stop" flag for recompiled code. The recompiled entry may spin on
/// hardware/SDK state we don't fully emulate; a watchdog thread sets this after a
/// deadline so a host call into recompiled code always returns in bounded time.
static STOP: AtomicBool = AtomicBool::new(false);

/// Checked (cheaply) by generated code at every function entry and inside loops.
/// Returns true once the deadline has passed, making all functions bail fast.
#[inline]
pub fn out_of_budget() -> bool {
    STOP.load(Ordering::Relaxed)
}

/// Arm the watchdog: allow recompiled code `secs` of wall-clock time, then stop it.
pub fn arm_watchdog(secs: u64) {
    STOP.store(false, Ordering::Relaxed);
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(secs));
        STOP.store(true, Ordering::Relaxed);
    });
}

// --- Optional function-call trace (for debugging where boot diverges) ---
use std::sync::atomic::{AtomicU32, AtomicU64};
static TRACE: AtomicBool = AtomicBool::new(false);
static TRACE_N: AtomicU64 = AtomicU64::new(0);

/// Enable the call trace (logs the first few thousand function entries).
pub fn enable_trace() {
    TRACE.store(true, Ordering::Relaxed);
}

/// Most recently entered recompiled function (always tracked; one relaxed store).
static LAST_CALL: AtomicU32 = AtomicU32::new(0);
static PROFILE: AtomicBool = AtomicBool::new(false);
static TRACE_LIMIT: AtomicU64 = AtomicU64::new(5000);
const PROF_BASE: u32 = 0x8000_0000;
const PROF_SPAN: usize = 0x0060_0000 / 4;
static PROF_COUNTS: std::sync::OnceLock<Vec<AtomicU32>> = std::sync::OnceLock::new();

/// Count calls per function (see [`profile_take`]).
pub fn enable_profile() {
    PROF_COUNTS.get_or_init(|| (0..PROF_SPAN).map(|_| AtomicU32::new(0)).collect());
    PROFILE.store(true, Ordering::Relaxed);
}

/// Number of call-trace lines to log once tracing is on (default 5000).
pub fn set_trace_limit(n: u64) {
    TRACE_LIMIT.store(n, Ordering::Relaxed);
}

/// Runtime-switchable game patches (e.g. Dolphin "60 FPS"): generated code
/// checks `patch_on(i)` at each patched instruction. Index = position in the
/// recompiled crate's `PATCHES` table.
static PATCH_ON: [AtomicBool; 32] = [const { AtomicBool::new(false) }; 32];

#[inline(always)]
pub fn patch_on(i: usize) -> bool {
    PATCH_ON[i].load(Ordering::Relaxed)
}

pub fn set_patch(i: usize, on: bool) {
    if let Some(p) = PATCH_ON.get(i) {
        p.store(on, Ordering::Relaxed);
    }
}

/// Generated code calls this after a call returns, so `last_call` names the
/// function currently executing (what the sampling profiler reads).
#[inline(always)]
pub fn note_return(addr: u32) {
    LAST_CALL.store(addr, Ordering::Relaxed);
}

/// Address of the most recently entered recompiled function.
pub fn last_call() -> u32 {
    LAST_CALL.load(Ordering::Relaxed)
}

/// The `n` most-called functions since the previous call, as (address, count);
/// resets the counters.
pub fn profile_take(n: usize) -> Vec<(u32, u32)> {
    let Some(counts) = PROF_COUNTS.get() else {
        return Vec::new();
    };
    let mut v: Vec<(u32, u32)> = counts
        .iter()
        .enumerate()
        .filter_map(|(i, c)| {
            let k = c.swap(0, Ordering::Relaxed);
            (k > 0).then(|| (PROF_BASE + 4 * i as u32, k))
        })
        .collect();
    v.sort_by(|a, b| b.1.cmp(&a.1));
    v.truncate(n);
    v
}

/// Called at the top of every generated function.
#[inline]
pub fn trace_call(addr: u32) {
    LAST_CALL.store(addr, Ordering::Relaxed);
    if PROFILE.load(Ordering::Relaxed) {
        if let Some(c) = PROF_COUNTS
            .get()
            .and_then(|c| c.get((addr.wrapping_sub(PROF_BASE) / 4) as usize))
        {
            c.fetch_add(1, Ordering::Relaxed);
        }
    }
    if !TRACE.load(Ordering::Relaxed) {
        return;
    }
    let n = TRACE_N.fetch_add(1, Ordering::Relaxed);
    if n < TRACE_LIMIT.load(Ordering::Relaxed) {
        log::info!("TRACE[{n}] enter 0x{addr:08X}");
    }
}

/// Host callback run from inside long-running loops (deliver interrupts, ...).
pub type IdleHook = fn(&mut context::CpuContext, &mut memory::MemoryManager);
static IDLE: std::sync::OnceLock<IdleHook> = std::sync::OnceLock::new();

/// Install the host idle hook (once).
pub fn set_idle_hook(f: IdleHook) {
    let _ = IDLE.set(f);
}

/// Called by generated code every 64K iterations of a loop in function `addr`.
/// Runs the idle hook; returns true only if the debug watchdog says stop.
#[inline(never)]
pub fn spin(_addr: u32, ctx: &mut context::CpuContext, mem: &mut memory::MemoryManager) -> bool {
    if let Some(f) = IDLE.get() {
        f(ctx, mem);
    }
    out_of_budget()
}

/// The generated dispatcher calls this for an address with no recompiled
/// function (an indirect call through a pointer we never saw, a null function
/// pointer, code loaded at run time...). Logged once per address with the
/// function that made the call, as `missing function 0x... called from 0x...`;
/// GCRecomp Studio's Debug page and `--cli debug` read these lines.
#[cold]
pub fn missing_call(addr: u32) {
    use std::collections::HashSet;
    use std::sync::Mutex;
    // A bctr loop can hit the same address millions of times: skip the lock
    // when it is the one we just reported.
    static LAST: AtomicU32 = AtomicU32::new(u32::MAX);
    if LAST.swap(addr, Ordering::Relaxed) == addr {
        return;
    }
    static SEEN: Mutex<Option<HashSet<u32>>> = Mutex::new(None);
    let mut g = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if g.get_or_insert_with(HashSet::new).insert(addr) {
        log::warn!(
            "missing function 0x{addr:08X} called from 0x{:08X} (not recompiled)",
            last_call()
        );
        drop(g);
        tools::on_missing(addr, last_call());
    }
}

/// Generated code calls this for a word that doesn't decode as a Gekko
/// instruction (usually data embedded in .text). Logged once per address.
pub fn illegal(addr: u32, raw: u32) {
    use std::collections::HashSet;
    use std::sync::Mutex;
    static SEEN: Mutex<Option<HashSet<u32>>> = Mutex::new(None);
    let mut g = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if g.get_or_insert_with(HashSet::new).insert(addr) {
        log::warn!("illegal instruction 0x{raw:08X} at 0x{addr:08X}");
    }
}
