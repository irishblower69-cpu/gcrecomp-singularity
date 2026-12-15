//! Interrupts.
//!
//! Host-emulated hardware (DVD, ARAM DMA, memory card, GPU, video) finishes its
//! work at once and queues the completion here. Queued entries run at the next
//! "interrupt point" (the game re-enabling interrupts, sleeping, waiting for a
//! frame, or spinning in a loop), like a real interrupt arriving between
//! instructions.
//!
//! Two kinds of entry:
//! * a plain callback (`callback(r3, r4)`), for SDK functions we replaced
//!   (DVDReadAsync's callback, ARQ request callbacks, CARD*Async callbacks);
//! * an OS interrupt (`raise_os`): the handler the SDK installed with
//!   `__OSSetInterruptHandler` is looked up in its table (physical 0x3040) and
//!   called as `handler(interrupt, context)`. This is how the game's own
//!   `__VIRetraceHandler`, `__GXPEFinishInterruptHandler`, ... run, so their
//!   bookkeeping (retrace counts, pre/post retrace callbacks, draw-done
//!   callbacks, waking waiting threads) is the original code.

use gcrecomp_core::runtime::context::CpuContext;
use gcrecomp_core::runtime::memory::MemoryManager;
use gcrecomp_core::runtime::ppc::r32;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

// __OSInterrupt numbers (SDK os.h).
pub const INT_PE_TOKEN: u32 = 18;
pub const INT_PE_FINISH: u32 = 19;
pub const INT_VI: u32 = 24;

/// SDK InterruptHandlerTable = OSPhysicalToCached(0x3040).
const HANDLER_TABLE: u32 = 0x8000_3040;
/// OS_CURRENT_CONTEXT: the interrupted context the handlers get as argument.
const CURRENT_CONTEXT: u32 = 0x8000_00D4;

/// A pending callback: called as `callback(r3, r4)`. `before` runs on the host
/// right before the callback (e.g. to mark a command block finished).
pub struct Pending {
    pub callback: u32,
    pub r3: u32,
    pub r4: u32,
    pub before: Option<fn(&mut MemoryManager, u32, u32)>,
}

enum Entry {
    /// A callback, not before the given time.
    Call(Pending, Option<std::time::Instant>),
    Os(u32, Option<fn(&mut MemoryManager)>),
}

static QUEUE: Mutex<VecDeque<Entry>> = Mutex::new(VecDeque::new());
/// Interrupt handlers don't nest; neither do we.
static IN_IRQ: AtomicBool = AtomicBool::new(false);

pub fn raise(p: Pending) {
    QUEUE.lock().unwrap_or_else(|e| e.into_inner()).push_back(Entry::Call(p, None));
}

/// Queue a callback that completes `after` from now (hardware latency).
pub fn raise_after(p: Pending, after: std::time::Duration) {
    let due = std::time::Instant::now() + after;
    QUEUE.lock().unwrap_or_else(|e| e.into_inner()).push_back(Entry::Call(p, Some(due)));
}

/// Earliest pending timed completion, so an idle CPU can wake for it.
pub fn next_due() -> Option<std::time::Instant> {
    QUEUE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter_map(|e| match e {
            Entry::Call(_, d) => *d,
            _ => None,
        })
        .min()
}

/// Raise OS interrupt `n`; `before` sets the device's status register so the
/// handler sees why it was called.
pub fn raise_os(n: u32, before: Option<fn(&mut MemoryManager)>) {
    QUEUE.lock().unwrap_or_else(|e| e.into_inner()).push_back(Entry::Os(n, before));
}

/// True while interrupt handlers run (threads woken now switch afterwards).
pub fn in_irq() -> bool {
    IN_IRQ.load(Ordering::Relaxed)
}

fn call(ctx: &mut CpuContext, mem: &mut MemoryManager, f: u32, r3: u32, r4: u32) {
    let saved = (ctx.gpr, ctx.fpr, ctx.ps1, ctx.cr, ctx.xer, ctx.ctr, ctx.lr, ctx.fpscr);
    ctx.gpr[3] = r3;
    ctx.gpr[4] = r4;
    let _ = recompiled::call_function_by_address(f, ctx, mem);
    (ctx.gpr, ctx.fpr, ctx.ps1, ctx.cr, ctx.xer, ctx.ctr, ctx.lr, ctx.fpscr) = saved;
}

/// Deliver all queued interrupts, preserving the interrupted code's registers.
/// Returns true if anything ran.
pub fn deliver(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    if IN_IRQ.swap(true, Ordering::Acquire) {
        return false;
    }
    let mut any = false;
    loop {
        // The first entry that is due (timed completions wait their turn;
        // later entries don't overtake an earlier one of the same kind).
        let next = {
            let now = std::time::Instant::now();
            let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            let i = q.iter().position(|e| match e {
                Entry::Call(_, Some(due)) => *due <= now,
                _ => true,
            });
            i.and_then(|i| q.remove(i))
        };
        let Some(e) = next else {
            break;
        };
        any = true;
        match e {
            Entry::Call(p, _) => {
                if p.callback != 0 {
                    crate::dbgtools::thread_event(&format!(
                        "\"ev\":\"callback\",\"func\":{:?},\"r3\":\"{:08X}\"",
                        gcrecomp_core::runtime::tools::name(p.callback),
                        p.r3
                    ));
                }
                if let Some(f) = p.before {
                    f(mem, p.r3, p.r4);
                }
                if p.callback != 0 {
                    call(ctx, mem, p.callback, p.r3, p.r4);
                }
            }
            Entry::Os(n, before) => {
                let handler = r32(mem, HANDLER_TABLE + 4 * n);
                crate::dbgtools::thread_event(&format!(
                    "\"ev\":\"irq\",\"n\":{n},\"irq\":{:?},\"handler\":{:?}",
                    crate::dbgtools::irq_name(n),
                    if handler == 0 { "(none)".to_string() } else { gcrecomp_core::runtime::tools::name(handler) }
                ));
                if handler != 0 {
                    if let Some(f) = before {
                        f(mem);
                    }
                    let context = r32(mem, CURRENT_CONTEXT);
                    call(ctx, mem, handler, n, context);
                }
            }
        }
    }
    IN_IRQ.store(false, Ordering::Release);
    any
}

/// Interrupt point in running code: deliver, then let a thread woken by an
/// interrupt with a higher priority take over (as the OS does on return from
/// an interrupt).
pub fn interrupt_point(ctx: &mut CpuContext, mem: &mut MemoryManager) {
    crate::idle_tick(ctx, mem, false);
    deliver(ctx, mem);
    crate::sched::preempt_point(ctx, mem);
}

/// OSRestoreInterrupts(level): interrupts come back on when `level` is TRUE.
/// Deliver first, then let the original update MSR and return the old state.
pub fn os_restore_interrupts(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    if ctx.gpr[3] != 0 {
        let level = ctx.gpr[3];
        interrupt_point(ctx, mem);
        ctx.gpr[3] = level;
    }
    false
}

/// OSEnableInterrupts(): deliver, then run the original.
pub fn os_enable_interrupts(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    interrupt_point(ctx, mem);
    false
}
