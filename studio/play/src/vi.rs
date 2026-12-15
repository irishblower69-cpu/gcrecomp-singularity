//! Video interface timing: a vertical-retrace interrupt every 60 Hz field
//! (50 Hz for PAL discs), in real time.
//!
//! The interrupt runs the game's own `__VIRetraceHandler`, which counts
//! retraces, calls the pre/post retrace callbacks (VISetPreRetraceCallback /
//! VISetPostRetraceCallback), applies pending VI register changes (the next
//! framebuffer) and wakes threads sleeping in VIWaitForRetrace. Frame pacing
//! therefore comes from the game's own waits on that interrupt.

use gcrecomp_core::runtime::memory::MemoryManager;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// VI display interrupt 0 (16-bit high half at 0xCC002030); bit 15 = fired.
const VI_DI0: u32 = 0xCC00_2030;

/// NTSC field period.
const FIELD_NTSC: Duration = Duration::from_nanos(16_683_350);
const FIELD_PAL: Duration = Duration::from_nanos(20_000_000);

static PAL: AtomicBool = AtomicBool::new(false);
static ORIGIN: OnceLock<Instant> = OnceLock::new();
/// Fields whose interrupt has been raised.
static RAISED: AtomicU64 = AtomicU64::new(0);

/// Set while the "Quit?" prompt is open: no retraces, so the game waits.
pub static PAUSED: AtomicBool = AtomicBool::new(false);

pub fn set_pal(pal: bool) {
    PAL.store(pal, Ordering::Relaxed);
}

pub fn field() -> Duration {
    if PAL.load(Ordering::Relaxed) {
        FIELD_PAL
    } else {
        FIELD_NTSC
    }
}

fn origin() -> Instant {
    *ORIGIN.get_or_init(Instant::now)
}

fn set_di0(mem: &mut MemoryManager) {
    let v = mem.read_u16(VI_DI0).unwrap_or(0);
    let hook = mem.mmio_write.take();
    let _ = mem.write_u16(VI_DI0, v | 0x8000);
    mem.mmio_write = hook;
}

/// Raise the retrace interrupt if a field boundary has passed. A frame that
/// overran several fields gets one interrupt, not a burst.
pub fn poll() -> bool {
    if PAUSED.load(Ordering::Relaxed) {
        return false;
    }
    let passed = (origin().elapsed().as_nanos() / field().as_nanos()) as u64;
    let prev = RAISED.load(Ordering::Relaxed);
    if passed <= prev
        || RAISED
            .compare_exchange(prev, passed, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return false;
    }
    crate::irq::raise_os(crate::irq::INT_VI, Some(set_di0));
    crate::input::on_retrace();
    true
}

/// Time until the next field boundary (how long an idle CPU can sleep).
pub fn until_next() -> Duration {
    let f = field().as_nanos();
    let since = origin().elapsed().as_nanos();
    Duration::from_nanos((f - since % f) as u64)
}

/// Vertical beam position (VIGetCurrentLine, 0xCC00202C) from real time, so
/// code that waits for a scanline makes progress.
pub fn beam_line() -> u32 {
    let f = field().as_nanos();
    let lines: u128 = if PAL.load(Ordering::Relaxed) { 313 } else { 263 };
    let since = origin().elapsed().as_nanos() % f;
    (since * lines / f) as u32 + 1
}
