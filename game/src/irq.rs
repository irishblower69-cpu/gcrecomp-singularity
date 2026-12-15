//! Deferred "interrupts": completion callbacks for host-emulated hardware (DVD,
//! ARAM DMA, ...). Hardware finishes work while the CPU keeps running and the
//! callback arrives later, when interrupts are enabled. We do the work
//! immediately, queue the callback, and deliver it when the game re-enables
//! interrupts (OSRestoreInterrupts / OSEnableInterrupts) or waits for a frame.

use gcrecomp_core::runtime::context::CpuContext;
use gcrecomp_core::runtime::memory::MemoryManager;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// A pending callback: called as `callback(r3, r4)`. `before` runs on the host
/// right before the callback (e.g. to mark a command block finished).
pub struct Pending {
    pub callback: u32,
    pub r3: u32,
    pub r4: u32,
    pub before: Option<fn(&mut MemoryManager, u32, u32)>,
}

static QUEUE: Mutex<VecDeque<Pending>> = Mutex::new(VecDeque::new());
/// Interrupt handlers don't nest; neither do we.
static IN_IRQ: AtomicBool = AtomicBool::new(false);

pub fn raise(p: Pending) {
    QUEUE.lock().unwrap_or_else(|e| e.into_inner()).push_back(p);
}

/// Deliver all queued callbacks, preserving the interrupted code's registers.
pub fn deliver(ctx: &mut CpuContext, mem: &mut MemoryManager) {
    if IN_IRQ.swap(true, Ordering::Acquire) {
        return;
    }
    loop {
        let next = QUEUE.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
        let Some(p) = next else {
            break;
        };
        if let Some(f) = p.before {
            f(mem, p.r3, p.r4);
        }
        if p.callback != 0 {
            let (gpr, fpr, ps1, cr, xer, ctr, lr) =
                (ctx.gpr, ctx.fpr, ctx.ps1, ctx.cr, ctx.xer, ctx.ctr, ctx.lr);
            ctx.gpr[3] = p.r3;
            ctx.gpr[4] = p.r4;
            let _ = recompiled::call_function_by_address(p.callback, ctx, mem);
            (ctx.gpr, ctx.fpr, ctx.ps1, ctx.cr, ctx.xer, ctx.ctr, ctx.lr) =
                (gpr, fpr, ps1, cr, xer, ctr, lr);
        }
    }
    IN_IRQ.store(false, Ordering::Release);
}

/// OSRestoreInterrupts(level): interrupts come back on when `level` is TRUE.
/// Deliver first, then let the original update MSR and return the old state.
pub fn os_restore_interrupts(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    if ctx.gpr[3] != 0 {
        let level = ctx.gpr[3];
        deliver(ctx, mem);
        ctx.gpr[3] = level;
    }
    false
}

/// OSEnableInterrupts(): deliver, then run the original.
pub fn os_enable_interrupts(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    deliver(ctx, mem);
    false
}
