//! Host replacements for SDK functions that wait on hardware the recompiled code
//! can't see (GPU completion, vertical retrace). Installed by symbol name.

use crate::gx_host::GxHost;
use gcrecomp_core::runtime::context::CpuContext;
use gcrecomp_core::runtime::hle::HookFn;
use gcrecomp_core::runtime::memory::MemoryManager;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub static GX: Mutex<Option<GxHost>> = Mutex::new(None);

fn with_gx(f: impl FnOnce(&mut GxHost)) {
    if let Some(gx) = GX.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        f(gx);
    }
}

/// GXDrawDone: wait for the GPU to finish, i.e. for the GX thread to process
/// everything queued so far.
fn gx_draw_done(_ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    // The original writes the draw-done BP command first; emit it so the FIFO
    // stream stays faithful, then process everything.
    for b in [0x61u8, 0x45, 0x00, 0x00, 0x02] {
        mem.gx_fifo.push(b);
    }
    with_gx(|gx| gx.sync(mem));
    true
}

/// GXBegin observer: hand the GX thread work as soon as a chunk has built up,
/// so it runs alongside the game instead of all at the end-of-frame flush.
fn gx_begin(_ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    if mem.gx_fifo.len() >= 16 * 1024 {
        with_gx(|gx| gx.pump(mem));
    }
    false
}

/// GXFlush: pad the gather pipe and kick the GPU. We just process what's queued.
fn gx_flush(_ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    with_gx(|gx| gx.pump(mem));
    true
}

/// Set while the "Quit the game?" prompt is open: the game waits at its next
/// retrace until it is cleared.
pub static PAUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// NTSC field period.
const FIELD: Duration = Duration::from_nanos(16_683_350);
/// The same in timebase ticks (40.5 MHz).
const FIELD_TICKS: u64 = 675_676;

/// Index of the last 60 Hz field boundary a VIWaitForRetrace returned on:
/// the game's real elapsed time in fields.
static SERVED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// VIWaitForRetrace: block until the next 60 Hz field boundary, as the hardware
/// does. Boundaries are phase-locked to a fixed origin so frames land on a
/// steady vsync phase. A call that arrives just after a boundary (a frame that
/// ran a little long) counts as on time rather than waiting a whole extra field,
/// which would show as a 50 ms hitch.
fn vi_wait_for_retrace(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    static ORIGIN: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    while PAUSED.load(std::sync::atomic::Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(10));
    }
    with_gx(|gx| gx.pump(mem));
    crate::disc::deliver_callbacks(ctx, mem);
    crate::audio::pump(ctx, mem);
    crate::settings::apply_patch_data(mem);
    watch(mem);
    let origin = *ORIGIN.get_or_init(Instant::now);
    let now = Instant::now();
    if crate::netplay::active() {
        // Online: the game's clock is the virtual timebase, advanced here by
        // whole video fields (1 per frame at 60 fps, 2 at 30), identical on
        // every machine. Real time only decides how long to sleep.
        let per = if crate::settings::fps60() { 1 } else { 2 };
        let served = SERVED.load(std::sync::atomic::Ordering::Relaxed);
        let virt = gcrecomp_core::runtime::ppc::peek_timebase();
        let mut field = served + per;
        if virt >= field * FIELD_TICKS {
            field = virt / FIELD_TICKS + 1; // the frame's work overran
        }
        gcrecomp_core::runtime::ppc::advance_timebase_to(field * FIELD_TICKS);
        SERVED.store(field, std::sync::atomic::Ordering::Relaxed);
        let prev = PERIOD.swap(field / 2, std::sync::atomic::Ordering::Relaxed);
        PREV_PERIOD.store(prev, std::sync::atomic::Ordering::Relaxed);
        // Real-time pacing is relative to the previous frame (virtual time may
        // have jumped during a load): one frame's worth of fields later, and
        // no catch-up burst after a stall.
        static REAL_DUE: Mutex<Option<Instant>> = Mutex::new(None);
        let mut rd = REAL_DUE.lock().unwrap_or_else(|e| e.into_inner());
        let mut due = rd.map_or(now, |d| d + FIELD * per as u32);
        if due + FIELD * 4 < now {
            due = now;
        }
        *rd = Some(due);
        drop(rd);
        if due > now {
            std::thread::sleep(due - now);
        }
        return true;
    }
    // Each boundary satisfies one wait: remember the last one handed out.
    let since = (now - origin).as_nanos();
    let passed = (since / FIELD.as_nanos()) as u64;
    let late = Duration::from_nanos((since % FIELD.as_nanos()) as u64);
    let field = if late < Duration::from_millis(4)
        && passed > SERVED.load(std::sync::atomic::Ordering::Relaxed)
    {
        passed
    } else {
        passed + 1
    };
    SERVED.store(field, std::sync::atomic::Ordering::Relaxed);
    // 30 Hz period the coming frame starts in (see `texmod_gate`).
    let prev = PERIOD.swap(field / 2, std::sync::atomic::Ordering::Relaxed);
    PREV_PERIOD.store(prev, std::sync::atomic::Ordering::Relaxed);
    let due = (origin + FIELD * field as u32).max(now);
    // Stats: how much of each field the game spends idle (headroom).
    static IDLE: Mutex<(Duration, u32, Option<Instant>)> = Mutex::new((Duration::ZERO, 0, None));
    let mut st = IDLE.lock().unwrap_or_else(|e| e.into_inner());
    st.0 += due - now;
    st.1 += 1;
    if st.1 == 600 {
        if let Some(t) = st.2 {
            let total = t.elapsed();
            log::info!(
                "[vi] 600 retraces in {:?} ({:.1} Hz), waiting {:.0}%",
                total,
                600.0 / total.as_secs_f64(),
                st.0.as_secs_f64() * 100.0 / total.as_secs_f64()
            );
        }
        *st = (Duration::ZERO, 0, Some(Instant::now()));
    }
    drop(st);
    std::thread::sleep(due - now);
    true
}

/// 30 Hz period (two 60 Hz fields) the current / previous game frame started in.
static PERIOD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PREV_PERIOD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Texture animations (DoTexModSub, DoSpecialTexmods in auxanim.c) step once
/// every `rate` game frames, counted by InfFrame: at 60 fps they would run at
/// double speed. In 60 fps mode they run only on frames that start a new 30 Hz
/// period, with InfFrame reading as a 30 Hz frame count, so they animate exactly
/// as in 30 fps mode. (InfFrame itself is left alone: the camera relies on it
/// changing every frame.)
fn texmod_gate(ctx: &mut CpuContext, mem: &mut MemoryManager, addr: u32) -> bool {
    use gcrecomp_core::runtime::ppc::{r32, w32};
    use std::sync::atomic::{AtomicBool, Ordering};
    static INNER: AtomicBool = AtomicBool::new(false);
    const INF_FRAME: u32 = 0x8034_4580;
    if INNER.load(Ordering::Relaxed) {
        return false; // run the original
    }
    let period = PERIOD.load(Ordering::Relaxed);
    if period == PREV_PERIOD.load(Ordering::Relaxed) {
        return true; // second 60 Hz frame of this 30 Hz period: no step
    }
    count_texmod_step();
    let saved = r32(mem, INF_FRAME);
    w32(mem, INF_FRAME, period as u32);
    let lr = ctx.lr;
    INNER.store(true, Ordering::Relaxed);
    let _ = recompiled::call_function_by_address(addr, ctx, mem);
    INNER.store(false, Ordering::Relaxed);
    ctx.lr = lr;
    w32(mem, INF_FRAME, saved);
    true
}

/// Debug (GCRECOMP_PROBE): texture-animation steps per 2 s.
fn count_texmod_step() {
    use std::sync::atomic::{AtomicU32, Ordering};
    static RUNS: AtomicU32 = AtomicU32::new(0);
    static SINCE: Mutex<Option<Instant>> = Mutex::new(None);
    if std::env::var("GCRECOMP_PROBE").is_err() {
        return;
    }
    RUNS.fetch_add(1, Ordering::Relaxed);
    let mut t = SINCE.lock().unwrap_or_else(|e| e.into_inner());
    match *t {
        Some(s) if s.elapsed() >= Duration::from_secs(2) => {
            log::info!("[texmod] {} steps in 2 s", RUNS.swap(0, Ordering::Relaxed));
            *t = Some(Instant::now());
        }
        None => *t = Some(Instant::now()),
        _ => {}
    }
}

fn texmod_probe(_ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    count_texmod_step();
    false
}

fn do_tex_mod_sub(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    texmod_gate(ctx, mem, 0x8001_87D4)
}

fn do_special_texmods(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    texmod_gate(ctx, mem, 0x8001_83FC)
}

/// serve_busy (online only): the game's "keep things running while waiting"
/// step inside load and audio wait loops. Online the clock only moves when
/// read, so each pass advances it 1 ms (audio frames and timeouts the loop waits
/// on then arrive at the same rate on every machine), then runs the original.
fn serve_busy(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let t = gcrecomp_core::runtime::ppc::peek_timebase();
    gcrecomp_core::runtime::ppc::advance_timebase_to(t + 40_500);
    // Load/audio waits need audio frames to arrive while they loop (offline,
    // real time delivers them): one is due every 5 passes.
    crate::audio::pump(ctx, mem);
    false
}

/// pbPulseTime (60 fps mode). The game's frame clock (ClockOncePerFrame) takes
/// its per-frame tick count from `pbLoad`, normally real time in 1/60 s units
/// (derived from milliseconds). At 60 fps that rounds to 0, 1 or 2 ticks per
/// frame, and 0 makes the game fall back to a 1/30 s step: uneven speed. Here
/// the ticks are the 60 Hz fields that actually passed: 1 per frame at 60 fps,
/// 2 when a frame takes two fields, so the game always runs at real-time speed.
/// The other outputs are computed exactly as the original (pbutils.c).
fn pb_pulse_time(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    use gcrecomp_core::runtime::ppc::{r8, w32};
    const S_SECONDS: u32 = 0x8034_5150;
    const S_TIME: u32 = 0x8034_5140;
    const S_CPU_TIME: u32 = 0x8034_5144;
    const PB_MEASURE_LOAD: u32 = 0x8034_5138;
    const PB_LOAD: u32 = 0x8034_4F30;
    // OSGetTime() / (bus clock / 4 / 1000): milliseconds.
    let ms = (gcrecomp_core::runtime::ppc::timebase() / 40_500) as u32;
    w32(mem, S_SECONDS, ms);
    w32(mem, S_TIME, ms.wrapping_mul(300_000));
    w32(mem, S_CPU_TIME, ((ms as u64 * 15_720 + 500) / 1000) as u32);
    // Online the shared clock also moves inside wait loops (serve_busy), and
    // timers there (sound fades) count these ticks: follow it continuously.
    let fields = if gcrecomp_core::runtime::ppc::virtual_timebase() {
        (gcrecomp_core::runtime::ppc::peek_timebase() / FIELD_TICKS) as u32
    } else {
        SERVED.load(std::sync::atomic::Ordering::Relaxed) as u32
    };
    if r8(mem, PB_MEASURE_LOAD) != 0 {
        w32(mem, PB_LOAD, fields);
    }
    ctx.gpr[3] = fields;
    true
}

/// serve_io(): the game's file layer streams one 32 KB chunk per call, once a
/// frame from the main loop, pacing loads to the real DVD drive. Disc reads here
/// complete at once, so keep serving chunks (through the original code) for up
/// to 8 ms per frame while a file is being read: loads finish many times faster
/// and loading screens keep animating. `GCRECOMP_SLOW_LOAD=1` keeps the original.
fn serve_io(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    use std::sync::atomic::{AtomicBool, Ordering};
    static INNER: AtomicBool = AtomicBool::new(false);
    if INNER.load(Ordering::Relaxed) {
        return false; // run the original
    }
    const SERVE_IO: u32 = 0x800B_E968;
    const FILE_SYSTEM_READING: u32 = 0x800B_F168;
    let budget = Instant::now() + Duration::from_millis(8);
    // Online the amount of work per call must not depend on PC speed.
    let mut chunks_left = 64;
    let lr = ctx.lr;
    loop {
        INNER.store(true, Ordering::Relaxed);
        let _ = recompiled::call_function_by_address(SERVE_IO, ctx, mem);
        INNER.store(false, Ordering::Relaxed);
        // Let the read's completion reach the file layer before the next chunk.
        crate::irq::deliver(ctx, mem);
        let reading = recompiled::call_function_by_address(FILE_SYSTEM_READING, ctx, mem)
            .ok()
            .flatten()
            .unwrap_or(0);
        chunks_left -= 1;
        let out_of_time = if crate::netplay::active() {
            chunks_left == 0
        } else {
            Instant::now() >= budget
        };
        if reading == 0 || out_of_time {
            break;
        }
    }
    ctx.lr = lr;
    true
}

/// MBOX_BGLoadModelDone(): the background model loader advances one state per
/// call (start object read, wait, set up, start texture read, wait, finish), and
/// its callers render a frame between calls. With instant reads every state can
/// complete at once, so keep stepping (and serving file reads) for up to 12 ms
/// per call while it makes progress.
fn bg_load_model_done(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    use gcrecomp_core::runtime::ppc::r32;
    use std::sync::atomic::{AtomicBool, Ordering};
    static INNER: AtomicBool = AtomicBool::new(false);
    if INNER.load(Ordering::Relaxed) {
        return false; // run the original
    }
    const BG_LOAD_MODEL_DONE: u32 = 0x800B_7758;
    const LOAD_SLOT: u32 = 0x8034_4E88; // current background-load slot, -1 = none
    const LOADS: u32 = 0x802A_5CF0 + 0x2CC; // MboxBackgroundLoad[slot] (0x18 bytes)
    let state = |mem: &MemoryManager| {
        let slot = r32(mem, LOAD_SLOT);
        (slot, r32(mem, LOADS + slot.wrapping_mul(0x18) + 12))
    };
    let budget = Instant::now() + Duration::from_millis(12);
    let mut steps_left = 32;
    let lr = ctx.lr;
    let mut idle = 0;
    let done = loop {
        let before = state(mem);
        INNER.store(true, Ordering::Relaxed);
        let r = recompiled::call_function_by_address(BG_LOAD_MODEL_DONE, ctx, mem)
            .ok()
            .flatten()
            .unwrap_or(0);
        INNER.store(false, Ordering::Relaxed);
        if r != 0 {
            break r;
        }
        // Waiting on a file read: serve it now rather than next frame.
        serve_io(ctx, mem);
        // A wait state needs one more call after its read completes; stop once
        // two calls in a row change nothing (waiting on something else).
        idle = if state(mem) == before { idle + 1 } else { 0 };
        steps_left -= 1;
        let out_of_time = if crate::netplay::active() {
            steps_left == 0
        } else {
            Instant::now() >= budget
        };
        if idle >= 2 || out_of_time {
            break 0;
        }
    };
    ctx.lr = lr;
    ctx.gpr[3] = done;
    true
}

/// ProcessSkinFX(SkinFx* fx, node, geo) for 60 fps mode (sfx.c). The original
/// advances `fx->frame += rate * (gFrameTicks >> 1)`: 1 per 30 Hz frame, but
/// at 60 fps a frame is 1 tick and `1 >> 1 == 0`, so skin effects (hit flashes,
/// death dissolves) never finish and dead enemies stay on screen. Here the
/// advance is `rate * ticks / 2`, identical at 2 ticks per frame.
fn process_skin_fx(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    use gcrecomp_core::runtime::ppc::{lfs, r32, rs, stfs, w32};
    const G_FRAME_TICKS: u32 = 0x8034_457C;
    let fx = ctx.gpr[3];
    let end = lfs(mem, fx);
    if std::env::var("GCRECOMP_PROBE").is_ok() && end > 0.0 {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if n % 200 == 0 {
            log::info!("[skinfx] active call #{n}: fx {fx:#010x} frame {} / {}", lfs(mem, fx + 4), end);
        }
    }
    if !(end > 0.0) {
        ctx.gpr[3] = 0;
        return true;
    }
    let half = r32(mem, G_FRAME_TICKS) as f64 * 0.5;
    let frame = rs(lfs(mem, fx + 8) * half + lfs(mem, fx + 4));
    stfs(mem, fx + 4, frame);
    if lfs(mem, fx + 4) >= lfs(mem, fx) {
        let loops = r32(mem, fx + 16);
        if loops != 0 {
            stfs(mem, fx + 4, 0.0);
            w32(mem, fx + 16, loops.wrapping_sub(1));
        } else {
            stfs(mem, fx, 0.0);
            if std::env::var("GCRECOMP_PROBE").is_ok() {
                log::info!("[skinfx] effect at {fx:#010x} finished");
            }
        }
    }
    // DoProcessSkinFX(fx, node, geo): same arguments, still in r3-r5.
    let lr = ctx.lr;
    let _ = recompiled::call_function_by_address(DO_PROCESS_SKIN_FX, ctx, mem);
    ctx.lr = lr;
    ctx.gpr[3] = 1;
    true
}
const DO_PROCESS_SKIN_FX: u32 = 0x8009_12B4;

/// Debug: `GCRECOMP_WATCH="80275B24:f3,8034457C:i"` logs those RAM values
/// (f = float, i = int, optional count) every 250 ms of real time.
fn watch(mem: &MemoryManager) {
    use std::sync::OnceLock;
    static SPEC: OnceLock<Vec<(u32, char, u32)>> = OnceLock::new();
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let spec = SPEC.get_or_init(|| {
        std::env::var("GCRECOMP_WATCH")
            .unwrap_or_default()
            .split(',')
            .filter_map(|e| {
                let (a, t) = e.split_once(':')?;
                let kind = t.chars().next()?;
                let n = t[1..].parse().unwrap_or(1);
                Some((u32::from_str_radix(a, 16).ok()?, kind, n))
            })
            .collect()
    });
    if spec.is_empty() {
        return;
    }
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.is_some_and(|t| t.elapsed() < Duration::from_millis(250)) {
        return;
    }
    *last = Some(Instant::now());
    let mut out = Vec::new();
    for &(a, kind, n) in spec {
        for i in 0..n {
            let w = gcrecomp_core::runtime::ppc::r32(mem, a + 4 * i);
            out.push(match kind {
                'f' => format!("{:.3}", f32::from_bits(w)),
                _ => format!("{}", w as i32),
            });
        }
    }
    log::info!("[watch] {}", out.join(" "));
}

/// OSGetTime, slightly sped up. The game paces itself to 34 ms per frame
/// (MBEndFrame), which is a little longer than two 60 Hz fields (33.37 ms): on a
/// PC display that shows up as a skipped vsync every ~1.7 s. Running the game
/// clock 1.9% fast makes its 34 ms exactly two fields, so every frame is shown
/// for exactly two vsyncs. `GCRECOMP_EXACT_TIMING=1` keeps the original clock.
fn os_get_time(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    let tb = gcrecomp_core::runtime::ppc::timebase() as u128;
    let t = (tb * 34_000_000 / (2 * FIELD.as_nanos())) as u64;
    ctx.gpr[3] = (t >> 32) as u32;
    ctx.gpr[4] = t as u32;
    true
}

fn c_string(mem: &MemoryManager, mut a: u32) -> String {
    let mut out = Vec::new();
    while out.len() < 4096 {
        match mem.read_u8(a) {
            Ok(0) | Err(_) => break,
            Ok(b) => out.push(b),
        }
        a = a.wrapping_add(1);
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Minimal printf over the PowerPC varargs registers (ints r4-r10, floats f1-f8).
fn format_varargs(ctx: &CpuContext, mem: &MemoryManager, fmt: &str) -> String {
    let (mut gi, mut fi) = (4usize, 1usize);
    let mut out = String::new();
    let mut it = fmt.chars().peekable();
    while let Some(c) = it.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let mut spec = String::new();
        while let Some(&n) = it.peek() {
            it.next();
            if n.is_ascii_alphabetic() && !matches!(n, 'l' | 'h') {
                spec.push(n);
                break;
            }
            spec.push(n);
        }
        let mut int = || {
            let v = if gi <= 10 { ctx.gpr[gi] } else { 0 };
            gi += 1;
            v
        };
        match spec.chars().last() {
            Some('d') | Some('i') => out.push_str(&(int() as i32).to_string()),
            Some('u') => out.push_str(&int().to_string()),
            Some('x') => out.push_str(&format!("{:x}", int())),
            Some('X') | Some('p') => out.push_str(&format!("{:X}", int())),
            Some('c') => out.push(int() as u8 as char),
            Some('s') => out.push_str(&c_string(mem, int())),
            Some('f') | Some('g') | Some('e') => {
                out.push_str(&format!("{:.3}", if fi <= 8 { ctx.fpr[fi] } else { 0.0 }));
                fi += 1;
            }
            Some('%') => out.push('%'),
            _ => out.push_str(&spec),
        }
    }
    out
}

/// OSReport / OSPanic: print the game's own debug output.
fn os_report(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let fmt = c_string(mem, ctx.gpr[3]);
    let msg = format_varargs(ctx, mem, &fmt);
    if msg.trim().is_empty() || msg.contains('\u{FFFD}') {
        // Diagnose unreadable format strings: where does r3 point?
        log::debug!(
            target: "game::OSReport",
            "<fmt @0x{:08X} r4=0x{:08X} bytes={:02X?}>",
            ctx.gpr[3],
            ctx.gpr[4],
            mem.read_bytes(ctx.gpr[3], 16).unwrap_or_default()
        );
    }
    log::info!(target: "game::OSReport", "{}", msg.trim_end());
    true
}

/// Skip a function whose only job is driving hardware we replace on the host
/// (e.g. __OSInitAudioSystem polls the DSP for a boot handshake that never comes).
fn skip(_ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    true
}


/// MSL `__write_console(handle, buffer, size_t* count, idle)`: everything the game
/// prints with printf/OSReport ends here. Line-buffered into the log.
fn write_console(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    static LINE: Mutex<Vec<u8>> = Mutex::new(Vec::new());
    let (buf, count_ptr) = (ctx.gpr[4], ctx.gpr[5]);
    let n = mem.read_u32(count_ptr).unwrap_or(0).min(64 * 1024);
    let bytes = mem.read_bytes(buf, n as usize).unwrap_or_default();
    let mut line = LINE.lock().unwrap_or_else(|e| e.into_inner());
    for b in bytes {
        if b == b'\n' {
            log::info!(target: "game::console", "{}", String::from_utf8_lossy(&line));
            line.clear();
        } else if b != b'\r' {
            line.push(b);
        }
    }
    ctx.gpr[3] = 0; // __no_io_error
    true
}

/// Observer (doesn't replace): sample-table state on entry to dcsReadVags, to
/// find why the second sound bank finds no free sample slot.
fn dcs_read_vags_probe(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    const SAMPLES: u32 = 0x802C_9EE0 + 0x80;
    let used = (0..2048)
        .filter(|i| mem.read_u32(SAMPLES + i * 0x4C + 0x20).unwrap_or(0) != 0)
        .count();
    let first: Vec<u32> = (0..6)
        .map(|i| mem.read_u32(SAMPLES + i * 0x4C + 0x20).unwrap_or(0))
        .collect();
    log::info!(
        target: "game::probe",
        "dcsReadVags count={} cursor={} highwater={} used_slots={used} rates[0..6]={first:?}",
        mem.read_u32(ctx.gpr[4] + 16).unwrap_or(0),
        mem.read_u32(0x8034_5218).unwrap_or(0) as i32,
        mem.read_u32(0x8034_51FC).unwrap_or(0) as i32,
    );
    false
}

fn probe_budget() -> bool {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    N.fetch_add(1, Ordering::Relaxed) < 24
}

fn dcs_rates(mem: &MemoryManager) -> Vec<u32> {
    (0..6)
        .map(|i| mem.read_u32(0x802C_9EE0 + 0x80 + i * 0x4C + 0x20).unwrap_or(0))
        .collect()
}

/// Observer: MBRemoveBlit(blit) — are font template blits released?
fn mb_remove_blit_probe(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    if N.fetch_add(1, Ordering::Relaxed) < 20 {
        let b = ctx.gpr[3];
        log::info!(
            target: "game::probe",
            "MBRemoveBlit b=0x{b:08X} flags=0x{:X} tex=0x{:X} lr=0x{:08X}",
            mem.read_u32(b).unwrap_or(0),
            mem.read_u32(b + 4).unwrap_or(0),
            ctx.lr
        );
    }
    false
}

/// Observer: MBNewFont(def, space, nglyphs, perRow) — the glyph table it builds from.
fn mb_new_font_probe(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let def = ctx.gpr[3];
    let r = |a: u32| mem.read_u32(a).unwrap_or(0);
    let glyphs = r(def + 8);
    let first: Vec<[i32; 4]> = (0..3)
        .map(|i| {
            let g = glyphs + i * 16;
            [r(g) as i32, r(g + 4) as i32, r(g + 8) as i32, r(g + 12) as i32]
        })
        .collect();
    log::info!(
        target: "game::probe",
        "MBNewFont def=0x{def:08X} flags=0x{:X} glyphs=0x{glyphs:08X} space={} n={} perRow={} first={first:?}",
        r(def + 4),
        ctx.gpr[4] as i32,
        ctx.gpr[5] as i32,
        ctx.gpr[6] as i32
    );
    false
}

/// Observer: mbBlitProject(entry, width, height).
fn mb_blit_project_probe(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    if N.fetch_add(1, Ordering::Relaxed) < 12 {
        log::info!(
            target: "game::probe",
            "mbBlitProject entry=0x{:08X} w={} h={} lr=0x{:08X}",
            ctx.gpr[3],
            ctx.gpr[4] as i32,
            ctx.gpr[5] as i32,
            ctx.lr
        );
    }
    false
}

/// Observer: DrawBlit(MBBLIT* b) — the blit record as the renderer sees it.
fn draw_blit_probe(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    if n % 2000 == 0 {
        let win = mem.read_u32(ctx.gpr[13].wrapping_sub(27456)).unwrap_or(0);
        let bs = mem.read_u32(win + 0x38).unwrap_or(0);
        let f = |o: u32| f32::from_bits(mem.read_u32(bs + o).unwrap_or(0));
        let i = |o: u32| mem.read_u32(bs + o).unwrap_or(0) as i32;
        log::info!(
            target: "game::probe",
            "BLITSTATE @0x{bs:08X} scale=({}, {}) left={} top={} w={} h={}",
            f(0), f(4), i(8), i(12), i(16), i(20)
        );
    }
    if mem.read_u32(ctx.gpr[3] + 4).unwrap_or(0) == 0x21 && n % 500 < 3 {
        log::info!(target: "game::probe", "DrawBlit(tex 0x21) from lr=0x{:08X}", ctx.lr);
    }
    if n % 2000 < 12 {
        let b = ctx.gpr[3];
        let h16 = |o: u32| mem.read_u16(b + o).unwrap_or(0);
        log::info!(
            target: "game::probe",
            "DrawBlit#{n} flags=0x{:08X} tex=0x{:08X} x={} y={} w={} h={} u={}..{} v={}..{}",
            mem.read_u32(b).unwrap_or(0),
            mem.read_u32(b + 4).unwrap_or(0),
            h16(8) as i16,
            h16(10) as i16,
            h16(0x10),
            h16(0x12),
            h16(0x14),
            h16(0x16),
            h16(0x18),
            h16(0x1A)
        );
    }
    false
}

/// Observer: MBCreateBlit(node, tex, x, y, w, h) — are layout positions sane?
fn mb_create_blit_probe(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    if ctx.gpr[4] == 0x21 && N.fetch_add(1, Ordering::Relaxed) < 40 {
        log::info!(
            target: "game::probe",
            "MBCreateBlit node=0x{:08X} tex=0x{:08X} x={} y={} w={} h={} lr=0x{:08X}",
            ctx.gpr[3],
            ctx.gpr[4],
            ctx.gpr[5] as i32,
            ctx.gpr[6] as i32,
            ctx.gpr[7] as i32,
            ctx.gpr[8] as i32,
            ctx.lr
        );
    }
    false
}

fn dcs_check_probe(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    if probe_budget() {
        log::info!(
            target: "game::probe",
            "dcsBankCheckSamples(start={}, shift={}) cursor={} rates={:?}",
            ctx.gpr[3] as i32,
            ctx.gpr[4] as i32,
            mem.read_u32(0x8034_5218).unwrap_or(0) as i32,
            dcs_rates(mem)
        );
    }
    false
}

fn dcs_upload_probe(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    if probe_budget() {
        let node = ctx.gpr[3];
        log::info!(
            target: "game::probe",
            "dcsSampleUpload node=0x{node:08X} staging=0x{:08X} size=0x{:X} cursor={} rates={:?}",
            mem.read_u32(node).unwrap_or(0),
            mem.read_u32(node + 4).unwrap_or(0),
            mem.read_u32(0x8034_5218).unwrap_or(0) as i32,
            dcs_rates(mem)
        );
    }
    false
}

/// Offset into main RAM of `len` bytes at `addr` (cached or uncached mirror),
/// if the whole range is RAM.
fn ram_range(addr: u32, len: u32) -> Option<std::ops::Range<usize>> {
    let off = (addr & 0x3FFF_FFFF) as usize;
    let mirror = addr & 0xBE00_0000 == 0x8000_0000;
    let end = off.checked_add(len as usize)?;
    (mirror && end <= 0x0180_0000).then_some(off..end)
}

/// memcpy(dst, src, n) natively. The game calls it tens of thousands of times a
/// frame; the recompiled byte loop is slow. Overlapping ranges fall back to the
/// original code, whose forward copy semantics they depend on.
fn memcpy(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let (dst, src, n) = (ctx.gpr[3], ctx.gpr[4], ctx.gpr[5]);
    let (Some(d), Some(s)) = (ram_range(dst, n), ram_range(src, n)) else {
        return false;
    };
    if d.start < s.end && s.start < d.end && d.start != s.start {
        return false;
    }
    mem.ram_mut().copy_within(s, d.start);
    true
}

/// memset(dst, c, n) / __fill_mem(dst, c, n) natively; both leave dst in r3.
fn memset(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let (dst, c, n) = (ctx.gpr[3], ctx.gpr[4], ctx.gpr[5]);
    let Some(d) = ram_range(dst, n) else {
        return false;
    };
    mem.ram_mut()[d].fill(c as u8);
    true
}

pub fn handlers() -> HashMap<&'static str, HookFn> {
    let mut h: HashMap<&'static str, HookFn> = HashMap::new();
    if std::env::var("GCRECOMP_PROBE").is_ok() {
        h.insert("dcsReadVags", dcs_read_vags_probe);
        h.insert("dcsBankCheckSamples", dcs_check_probe);
        h.insert("dcsSampleUpload", dcs_upload_probe);
        h.insert("MBCreateBlit", mb_create_blit_probe);
        h.insert("DrawBlit", draw_blit_probe);
        h.insert("MBNewFont", mb_new_font_probe);
        h.insert("MBRemoveBlit", mb_remove_blit_probe);
        h.insert("mbBlitProject", mb_blit_project_probe);
    }
    h.insert("OSReport", os_report);
    h.insert("memcpy", memcpy);
    h.insert("memset", memset);
    h.insert("__fill_mem", memset);
    h.insert("PADRead", crate::input::pad_read);
    h.insert("__write_console", write_console);
    h.insert("__AXOutInitDSP", crate::audio::ax_out_init_dsp);
    h.insert("DSPCheckMailToDSP", crate::audio::dsp_check_mail_to_dsp);
    h.insert("DSPSendMailToDSP", crate::audio::dsp_send_mail_to_dsp);
    h.insert("__OSInitAudioSystem", skip);
    h.insert("__OSStopAudioSystem", skip);
    h.insert("OSRestoreInterrupts", crate::irq::os_restore_interrupts);
    h.insert("OSEnableInterrupts", crate::irq::os_enable_interrupts);
    h.insert("ARStartDMA", crate::aram::ar_start_dma);
    h.insert("ARRegisterDMACallback", crate::aram::ar_register_dma_callback);
    h.insert("ARQPostRequest", crate::aram::arq_post_request);
    h.insert("DVDReadAsyncPrio", crate::disc::dvd_read_async_prio);
    h.insert("DVDReadAbsAsyncPrio", crate::disc::dvd_read_abs_async_prio);
    h.insert("DVDReadPrio", crate::disc::dvd_read_prio);
    h.insert("DVDGetCommandBlockStatus", crate::disc::dvd_get_command_block_status);
    h.insert("DVDGetDriveStatus", crate::disc::dvd_get_drive_status);
    h.insert("DVDCheckDisk", crate::disc::dvd_check_disk);
    h.insert("GXDrawDone", gx_draw_done);
    h.insert("GXFlush", gx_flush);
    h.insert("GXBegin", gx_begin);
    crate::card::install(&mut h);
    h.insert("PSMTXMultVec", crate::hle_math::psmtx_mult_vec);
    h.insert("PSMTXCopy", crate::hle_math::psmtx_copy);
    h.insert("mat44Mult__FR5mat44R5mat44R5mat44", crate::hle_math::mat44_mult);
    h.insert("vec4FTOI__FPlR4vec4", crate::hle_math::vec4_ftoi);
    h.insert("vec3Clamp__FR4vec4R4vec4ff", crate::hle_math::vec3_clamp);
    if std::env::var("GCRECOMP_SLOW_LOAD").is_err() {
        h.insert("serve_io", serve_io);
        h.insert("MBOX_BGLoadModelDone", bg_load_model_done);
    }
    if crate::netplay::active() {
        h.insert("serve_busy", serve_busy);
    }
    // Online play paces frames by video fields at 30 fps too, so it uses the
    // field-tick clock and the hooks that keep it correct.
    if crate::settings::fps60() || crate::netplay::active() {
        h.insert("pbPulseTime", pb_pulse_time);
        h.insert("ProcessSkinFX", process_skin_fx);
        h.insert("DoTexModSub", do_tex_mod_sub);
        h.insert("DoSpecialTexmods", do_special_texmods);
    } else if std::env::var("GCRECOMP_PROBE").is_ok() {
        h.insert("DoTexModSub", texmod_probe);
        h.insert("DoSpecialTexmods", texmod_probe);
    }
    // At 60 fps the game no longer paces itself to 34 ms, so its clock stays exact.
    if std::env::var("GCRECOMP_EXACT_TIMING").is_err()
        && !crate::settings::fps60()
        && !crate::netplay::active()
    {
        h.insert("OSGetTime", os_get_time);
    }
    h.insert("VIWaitForRetrace", vi_wait_for_retrace);
    h
}
