//! OS threads.
//!
//! The SDK's scheduler switches threads by saving and loading register
//! contexts (`OSLoadContext` + `rfi`), which recompiled code can't do. Here
//! every OSThread runs on a host thread of its own, and exactly one of them
//! runs at a time: the scheduler hands a baton to the highest-priority ready
//! thread, with the same rules as the SDK (lower number = higher priority,
//! round-robin among equals, a woken thread with a higher priority takes over
//! at once, but never in the middle of an interrupt handler).
//!
//! Everything the SDK builds on threads — OSSleepThread / OSWakeupThread, and
//! through them mutexes, condition variables, message queues, VIWaitForRetrace,
//! GXWaitDrawDone, DVD/CARD sync calls — keeps running as recompiled code; only
//! the switching primitives below are replaced. The OSThread fields that code
//! reads (state, suspend count, priority, wait queue, __OSCurrentThread) are
//! kept up to date in emulated RAM.
//!
//! When no thread is ready the CPU is idle: interrupts (video retrace, alarms,
//! GPU, audio, completions) are delivered until one becomes ready.

use gcrecomp_core::runtime::context::CpuContext;
use gcrecomp_core::runtime::memory::MemoryManager;
use gcrecomp_core::runtime::ppc::{r32, w16, w32};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// OS_CURRENTTHREAD (__OSCurrentThread).
const CURRENT_THREAD: u32 = 0x8000_00E4;

// OSThread layout (SDK os/OSThread.h).
const T_STATE: u32 = 0x2C8;
const T_SUSPEND: u32 = 0x2CC;
const T_PRIORITY: u32 = 0x2D0;
const T_BASE: u32 = 0x2D4;
const T_VAL: u32 = 0x2D8;
const T_QUEUE: u32 = 0x2DC;
const T_QUEUE_JOIN: u32 = 0x2E8;

// OSThread states.
const ST_READY: u32 = 1;
const ST_RUNNING: u32 = 2;
const ST_WAITING: u32 = 4;
const ST_MORIBUND: u32 = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Ready,
    Running,
    /// Sleeping on an OSThreadQueue (its address).
    Waiting(u32),
    Dead,
}

struct Thread {
    addr: u32,
    prio: i32,
    state: State,
    suspend: i32,
    /// Ready-queue order (smaller runs first among equal priorities).
    seq: i64,
    /// Not started yet: (entry, parameter, stack top).
    start: Option<(u32, u32, u32)>,
}

struct Sched {
    threads: Vec<Thread>,
    /// Thread holding the baton.
    current: u32,
    seq: i64,
    /// OSDisableScheduler nesting.
    disabled: i32,
}

impl Sched {
    fn find(&mut self, addr: u32) -> Option<&mut Thread> {
        self.threads.iter_mut().find(|t| t.addr == addr)
    }

    fn next_seq(&mut self) -> i64 {
        self.seq += 1;
        self.seq
    }

    /// Highest-priority runnable thread.
    fn pick(&self) -> Option<u32> {
        self.threads
            .iter()
            .filter(|t| matches!(t.state, State::Ready | State::Running) && t.suspend <= 0)
            .min_by_key(|t| (t.prio, t.seq))
            .map(|t| t.addr)
    }
}

/// Every thread, one per line (debug tools: thread log, snapshots, deadlocks).
fn describe_sched(s: &Sched) -> String {
    let mut out = String::new();
    for t in &s.threads {
        let state = match t.state {
            State::Ready => "ready".to_string(),
            State::Running => "running".to_string(),
            State::Waiting(q) => format!("waiting on queue {q:08X}"),
            State::Dead => "dead".to_string(),
        };
        out += &format!(
            "{:08X} prio {} {}{}{}\n",
            t.addr,
            t.prio,
            state,
            if t.suspend > 0 { format!(", suspended x{}", t.suspend) } else { String::new() },
            if t.addr == s.current { "  <- current" } else { "" }
        );
    }
    out
}

/// Thread list for snapshots.
pub fn describe() -> String {
    let g = lock();
    match g.as_ref() {
        Some(s) => describe_sched(s),
        None => "scheduler not started (one thread)\n".into(),
    }
}

static SCHED: Mutex<Option<Sched>> = Mutex::new(None);
static BATON: Condvar = Condvar::new();
/// Emulated memory, shared by all game threads (only the baton holder uses it).
static MEM: AtomicPtr<MemoryManager> = AtomicPtr::new(std::ptr::null_mut());
/// A thread woken during an interrupt may need to take over afterwards.
static NEED_RESCHED: AtomicBool = AtomicBool::new(false);
/// Threads created so far (for names / stats).
static SPAWNED: AtomicU32 = AtomicU32::new(0);

thread_local! {
    /// OSThread this host thread runs (0 = not a game thread).
    static ME: Cell<u32> = const { Cell::new(0) };
}

/// Stack for each extra game thread (reserved, committed on use).
const THREAD_STACK: usize = 256 << 20;

/// Called once by the main game thread before running game code.
pub fn set_memory(mem: &mut MemoryManager) {
    MEM.store(mem as *mut _, Ordering::Relaxed);
}

fn lock() -> MutexGuard<'static, Option<Sched>> {
    SCHED.lock().unwrap_or_else(|e| e.into_inner())
}

/// Adopt the running thread (the SDK's default thread after OSInit) on first use.
fn ensure<'a>(g: &'a mut MutexGuard<'static, Option<Sched>>, mem: &MemoryManager) -> &'a mut Sched {
    if g.is_none() {
        let main = r32(mem, CURRENT_THREAD);
        log::info!("[sched] main thread {main:#010x}");
        ME.with(|m| m.set(main));
        **g = Some(Sched {
            threads: vec![Thread {
                addr: main,
                prio: r32(mem, main + T_PRIORITY) as i32,
                state: State::Running,
                suspend: 0,
                seq: 0,
                start: None,
            }],
            current: main,
            seq: 0,
            disabled: 0,
        });
    }
    g.as_mut().unwrap()
}

fn me() -> u32 {
    ME.with(|m| m.get())
}

/// OSThread the calling host thread runs (0 = not known yet).
pub fn os_thread() -> u32 {
    me()
}

/// Run the calling host thread as part of OSThread `addr` (the stacks a game
/// switches between with longjmp all belong to the thread that runs them).
pub fn join_os_thread(addr: u32) {
    if addr != 0 {
        ME.with(|m| m.set(addr));
        gcrecomp_core::runtime::tools::set_thread(addr);
    }
}

fn write_state(mem: &mut MemoryManager, t: &Thread) {
    let (st, queue) = match t.state {
        State::Ready => (ST_READY, 0),
        State::Running => (ST_RUNNING, 0),
        State::Waiting(q) => (ST_WAITING, q),
        State::Dead => (ST_MORIBUND, 0),
    };
    w16(mem, t.addr + T_STATE, st);
    w32(mem, t.addr + T_QUEUE, queue);
    w32(mem, t.addr + T_SUSPEND, t.suspend as u32);
}

/// Give the baton to `to` and block until it comes back to this thread.
fn hand_over(mut g: MutexGuard<'static, Option<Sched>>, mem: &mut MemoryManager, to: u32) {
    let my = me();
    crate::dbgtools::thread_ran();
    if my != to && crate::dbgtools::threads_on() {
        let s = g.as_ref().unwrap();
        crate::dbgtools::thread_event(&format!(
            "\"ev\":\"switch\",\"from\":\"{my:08X}\",\"to\":\"{to:08X}\",\"func\":{:?},\"threads\":{:?}",
            gcrecomp_core::runtime::tools::name(gcrecomp_core::runtime::last_call()),
            describe_sched(s)
        ));
    }
    {
        let s = g.as_mut().unwrap();
        if let Some(t) = s.find(to) {
            t.state = State::Running;
            let t = &*t;
            write_state(mem, t);
        }
        s.current = to;
    }
    w32(mem, CURRENT_THREAD, to);
    if to == my {
        return;
    }
    BATON.notify_all();
    while g.as_ref().unwrap().current != my {
        g = BATON.wait(g).unwrap_or_else(|e| e.into_inner());
    }
    w32(mem, CURRENT_THREAD, my);
}

/// The current thread stopped running (its state is already updated): run the
/// next ready thread, idling (delivering interrupts) while there is none.
/// Returns when this thread runs again.
fn reschedule(ctx: &mut CpuContext, mem: &mut MemoryManager) {
    loop {
        let mut g = lock();
        let s = ensure(&mut g, mem);
        if let Some(next) = s.pick() {
            hand_over(g, mem, next);
            return;
        }
        let d = describe_sched(s);
        drop(g);
        crate::dbgtools::idle_without_threads(|| d);
        idle(ctx, mem);
    }
}

/// Nothing to run: what the CPU does in the SDK's idle loop — wait for
/// interrupts. Sleeps until the next retrace or alarm unless something fired.
fn idle(ctx: &mut CpuContext, mem: &mut MemoryManager) {
    crate::idle_tick(ctx, mem, true);
    let any = crate::irq::deliver(ctx, mem);
    if !any {
        let mut wait = crate::vi::until_next().min(Duration::from_millis(2));
        if let Some(t) = crate::alarm::next_due() {
            wait = wait.min(Duration::from_nanos(t * 2000 / 81));
        }
        if let Some(due) = crate::irq::next_due() {
            wait = wait.min(due.saturating_duration_since(std::time::Instant::now()));
        }
        std::thread::sleep(wait.max(Duration::from_micros(100)));
    }
}

/// After interrupts: switch to a higher-priority thread they woke.
///
/// The request is kept until a switch is allowed: a handler that turns
/// interrupts back on (a retrace callback calling OSRestoreInterrupts) reaches
/// here inside the interrupt, and dropping the request then left the woken
/// thread ready but never run (nothing wakes it again: it no longer waits).
pub fn preempt_point(ctx: &mut CpuContext, mem: &mut MemoryManager) {
    if crate::irq::in_irq() || !NEED_RESCHED.load(Ordering::Relaxed) {
        return;
    }
    NEED_RESCHED.store(false, Ordering::Relaxed);
    if !maybe_preempt(ctx, mem) {
        // Scheduler disabled, or not the running thread: ask again later.
        NEED_RESCHED.store(true, Ordering::Relaxed);
    }
}

/// Let a ready thread with a higher priority than the running one take over.
/// False when switching isn't allowed now (OSDisableScheduler, or the caller
/// isn't the running thread); true when it was decided (switched or not).
fn maybe_preempt(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let mut g = lock();
    let s = ensure(&mut g, mem);
    let my = me();
    if s.disabled > 0 || s.current != my {
        return false;
    }
    let Some(next) = s.pick() else { return true };
    if next == my {
        return true;
    }
    let my_prio = s.find(my).map_or(i32::MAX, |t| t.prio);
    let next_prio = s.find(next).map_or(i32::MAX, |t| t.prio);
    if next_prio >= my_prio {
        return true;
    }
    // Preempted: back to the front of its priority's ready queue.
    if let Some(t) = s.find(my) {
        t.state = State::Ready;
        t.seq = i64::MIN / 2 + t.seq;
        let t = &*t;
        write_state(mem, t);
    }
    drop(g);
    reschedule(ctx, mem);
    true
}

/// Wake every thread sleeping on `queue`. Returns true if any woke.
fn wake(mem: &mut MemoryManager, queue: u32) -> bool {
    let mut g = lock();
    let s = ensure(&mut g, mem);
    let mut woke = Vec::new();
    for t in s.threads.iter_mut() {
        if t.state == State::Waiting(queue) {
            t.state = State::Ready;
            woke.push(t.addr);
        }
    }
    for a in &woke {
        let seq = s.next_seq();
        let t = s.find(*a).unwrap();
        t.seq = seq;
        let t = &*t;
        write_state(mem, t);
    }
    if !woke.is_empty() {
        crate::dbgtools::thread_event(&format!(
            "\"ev\":\"wake\",\"queue\":\"{queue:08X}\",\"threads\":{:?}",
            woke.iter().map(|a| format!("{a:08X}")).collect::<Vec<_>>()
        ));
    }
    // The SDK's queue head/tail are empty again.
    w32(mem, queue, 0);
    w32(mem, queue + 4, 0);
    !woke.is_empty()
}

/// Start the host thread for a game thread created with OSCreateThread.
fn spawn(addr: u32, entry: u32, param: u32, stack: u32, parent: &CpuContext) {
    let mut ctx = parent.clone();
    ctx.gpr[1] = (stack & !7).wrapping_sub(8);
    ctx.gpr[3] = param;
    ctx.lr = 0;
    let n = SPAWNED.fetch_add(1, Ordering::Relaxed) + 1;
    log::info!("[sched] thread {addr:#010x} starts at {entry:#010x} (stack {stack:#010x})");
    crate::dbgtools::thread_event(&format!(
        "\"ev\":\"create\",\"thread\":\"{addr:08X}\",\"entry\":\"{entry:08X}\",\"name\":{:?},\"stack\":\"{stack:08X}\"",
        gcrecomp_core::runtime::tools::name(entry)
    ));
    let r = std::thread::Builder::new()
        .name(format!("game thread {n}"))
        .stack_size(THREAD_STACK)
        .spawn(move || {
            ME.with(|m| m.set(addr));
            gcrecomp_core::runtime::tools::set_thread(addr);
            // Wait for the baton.
            {
                let mut g = lock();
                while g.as_ref().map_or(true, |s| s.current != addr) {
                    g = BATON.wait(g).unwrap_or_else(|e| e.into_inner());
                }
            }
            // SAFETY: one game thread runs at a time (the baton), so this is
            // the only live use of emulated memory.
            let mem = unsafe { &mut *MEM.load(Ordering::Relaxed) };
            w32(mem, CURRENT_THREAD, addr);
            w32(mem, ctx.gpr[1], 0); // stack back chain ends here
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                recompiled::call_function_by_address(entry, &mut ctx, mem)
            }));
            let val = match r {
                Ok(Ok(Some(v))) => v,
                Ok(_) => ctx.gpr[3],
                Err(_) => {
                    log::error!(
                        "[sched] thread {addr:#010x} panicked in function 0x{:08X}",
                        gcrecomp_core::runtime::last_call()
                    );
                    0
                }
            };
            exit_current(&mut ctx, mem, val);
        });
    if let Err(e) = r {
        log::error!("[sched] can't start thread {addr:#010x}: {e}");
    }
}

/// The running thread ends with `val`; never returns to it.
fn exit_current(ctx: &mut CpuContext, mem: &mut MemoryManager, val: u32) -> ! {
    let my = me();
    crate::dbgtools::thread_event(&format!("\"ev\":\"exit\",\"thread\":\"{my:08X}\",\"value\":\"{val:08X}\""));
    {
        let mut g = lock();
        let s = ensure(&mut g, mem);
        if let Some(t) = s.find(my) {
            t.state = State::Dead;
            let t = &*t;
            write_state(mem, t);
        }
    }
    w32(mem, my + T_VAL, val);
    log::info!("[sched] thread {my:#010x} exited ({val:#x})");
    wake(mem, my + T_QUEUE_JOIN);
    reschedule(ctx, mem);
    // A dead thread is never picked again.
    loop {
        std::thread::park();
    }
}

// --- Hooks ----------------------------------------------------------------------

/// OSCreateThread(thread, func, param, stack, stackSize, priority, attr): the
/// original initialises the OSThread (context, stack sentinel, active list);
/// then the host remembers how to start it.
fn os_create_thread(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    static INNER: AtomicBool = AtomicBool::new(false);
    if INNER.load(Ordering::Relaxed) {
        return false;
    }
    let (t, entry, param, stack, prio) = (ctx.gpr[3], ctx.gpr[4], ctx.gpr[5], ctx.gpr[6], ctx.gpr[8]);
    let lr = ctx.lr;
    INNER.store(true, Ordering::Relaxed);
    static ADDR: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    let addr = *ADDR.get_or_init(|| {
        recompiled::active().symbols.iter().find(|s| s.1 == "OSCreateThread").map_or(0, |s| s.0)
    });
    let r = recompiled::call_function_by_address(addr, ctx, mem)
        .ok()
        .flatten()
        .unwrap_or(ctx.gpr[3]);
    INNER.store(false, Ordering::Relaxed);
    ctx.lr = lr;
    if r != 0 {
        let mut g = lock();
        let s = ensure(&mut g, mem);
        s.threads.retain(|x| x.addr != t || x.state != State::Dead);
        if s.find(t).is_none() {
            s.threads.push(Thread {
                addr: t,
                prio: prio as i32,
                state: State::Ready,
                suspend: 1,
                seq: 0,
                start: Some((entry, param, stack)),
            });
        }
    }
    ctx.gpr[3] = r;
    true
}

/// OSResumeThread(thread): returns the previous suspend count.
fn os_resume_thread(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let t = ctx.gpr[3];
    let mut start = None;
    let prev;
    {
        let mut g = lock();
        let s = ensure(&mut g, mem);
        let seq = s.next_seq();
        let Some(th) = s.find(t) else {
            ctx.gpr[3] = 0;
            return true;
        };
        prev = th.suspend;
        if th.suspend > 0 {
            th.suspend -= 1;
        }
        if th.suspend == 0 {
            if let Some(st) = th.start.take() {
                start = Some(st);
            }
            if th.state == State::Ready {
                th.seq = seq;
            }
        }
        let th = &*th;
        write_state(mem, th);
    }
    if let Some((entry, param, stack)) = start {
        spawn(t, entry, param, stack, ctx);
    }
    ctx.gpr[3] = prev as u32;
    if crate::irq::in_irq() {
        NEED_RESCHED.store(true, Ordering::Relaxed);
    } else if !maybe_preempt(ctx, mem) {
        NEED_RESCHED.store(true, Ordering::Relaxed);
    }
    true
}

/// OSSuspendThread(thread): returns the previous suspend count.
fn os_suspend_thread(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let t = ctx.gpr[3];
    let prev;
    let self_suspended;
    {
        let mut g = lock();
        let s = ensure(&mut g, mem);
        let my = me();
        let Some(th) = s.find(t) else {
            ctx.gpr[3] = 0;
            return true;
        };
        prev = th.suspend;
        th.suspend += 1;
        self_suspended = t == my;
        if self_suspended {
            th.state = State::Ready;
        }
        let th = &*th;
        write_state(mem, th);
    }
    ctx.gpr[3] = prev as u32;
    if self_suspended && !crate::irq::in_irq() {
        reschedule(ctx, mem);
        ctx.gpr[3] = prev as u32;
    }
    true
}

/// OSSleepThread(queue): wait until someone calls OSWakeupThread(queue).
fn os_sleep_thread(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let queue = ctx.gpr[3];
    {
        let mut g = lock();
        let s = ensure(&mut g, mem);
        let my = me();
        crate::dbgtools::thread_event(&format!(
            "\"ev\":\"sleep\",\"thread\":\"{my:08X}\",\"queue\":\"{queue:08X}\",\"func\":{:?}",
            gcrecomp_core::runtime::tools::name(ctx.lr.wrapping_sub(4))
        ));
        if let Some(t) = s.find(my) {
            t.state = State::Waiting(queue);
            let t = &*t;
            write_state(mem, t);
        }
    }
    reschedule(ctx, mem);
    true
}

/// OSWakeupThread(queue)
fn os_wakeup_thread(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    if wake(mem, ctx.gpr[3]) {
        if crate::irq::in_irq() {
            NEED_RESCHED.store(true, Ordering::Relaxed);
        } else if !maybe_preempt(ctx, mem) {
            NEED_RESCHED.store(true, Ordering::Relaxed);
        }
    }
    true
}

/// OSYieldThread(): let other ready threads of the same priority run.
fn os_yield_thread(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    {
        let mut g = lock();
        let s = ensure(&mut g, mem);
        let seq = s.next_seq();
        let my = me();
        if let Some(t) = s.find(my) {
            t.state = State::Ready;
            t.seq = seq;
            let t = &*t;
            write_state(mem, t);
        }
    }
    reschedule(ctx, mem);
    true
}

/// OSExitThread(val)
fn os_exit_thread(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let val = ctx.gpr[3];
    exit_current(ctx, mem, val)
}

/// OSCancelThread(thread)
fn os_cancel_thread(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let t = ctx.gpr[3];
    if t == me() {
        exit_current(ctx, mem, 0);
    }
    {
        let mut g = lock();
        let s = ensure(&mut g, mem);
        if let Some(th) = s.find(t) {
            th.state = State::Dead;
            th.start = None;
            let th = &*th;
            write_state(mem, th);
        }
    }
    wake(mem, t + T_QUEUE_JOIN);
    true
}

/// OSJoinThread(thread, void** val): wait for it to end.
fn os_join_thread(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let (t, val) = (ctx.gpr[3], ctx.gpr[4]);
    loop {
        let dead = {
            let mut g = lock();
            let s = ensure(&mut g, mem);
            match s.find(t) {
                Some(th) => th.state == State::Dead,
                None => true,
            }
        };
        if dead {
            break;
        }
        ctx.gpr[3] = t + T_QUEUE_JOIN;
        os_sleep_thread(ctx, mem);
    }
    if val != 0 {
        let v = r32(mem, t + T_VAL);
        w32(mem, val, v);
    }
    ctx.gpr[3] = 1;
    true
}

/// OSDetachThread(thread): nothing to free on the host.
fn os_detach_thread(_ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    true
}

/// OSSetThreadPriority(thread, prio)
fn os_set_thread_priority(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let (t, p) = (ctx.gpr[3], ctx.gpr[4] as i32);
    if !(0..=31).contains(&p) {
        ctx.gpr[3] = 0;
        return true;
    }
    {
        let mut g = lock();
        let s = ensure(&mut g, mem);
        if let Some(th) = s.find(t) {
            th.prio = p;
        }
    }
    w32(mem, t + T_PRIORITY, p as u32);
    w32(mem, t + T_BASE, p as u32);
    ctx.gpr[3] = 1;
    // Lowering our own priority may hand over to another thread.
    if !crate::irq::in_irq() {
        let my = me();
        let mut g = lock();
        let s = ensure(&mut g, mem);
        let others = s.pick().is_some_and(|n| n != my);
        drop(g);
        if others {
            let mut g = lock();
            let s = ensure(&mut g, mem);
            let seq = s.next_seq();
            if let Some(th) = s.find(my) {
                th.state = State::Ready;
                th.seq = seq;
                let th = &*th;
                write_state(mem, th);
            }
            drop(g);
            reschedule(ctx, mem);
            ctx.gpr[3] = 1;
        }
    }
    true
}

/// OSDisableScheduler / OSEnableScheduler: return the previous nesting count.
fn os_disable_scheduler(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let mut g = lock();
    let s = ensure(&mut g, mem);
    ctx.gpr[3] = s.disabled as u32;
    s.disabled += 1;
    true
}

fn os_enable_scheduler(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let mut g = lock();
    let s = ensure(&mut g, mem);
    let prev = s.disabled;
    s.disabled -= 1;
    let enabled = s.disabled <= 0;
    drop(g);
    // A switch held back while the scheduler was off happens now.
    if enabled && !crate::irq::in_irq() {
        preempt_point(ctx, mem);
    }
    ctx.gpr[3] = prev as u32;
    true
}

/// Context switching / run-queue internals of the SDK: replaced by the above.
fn nop(_ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    true
}

pub fn install(h: &mut std::collections::HashMap<&'static str, gcrecomp_core::runtime::hle::HookFn>) {
    if std::env::var("GCRECOMP_NO_THREADS").is_ok() {
        return;
    }
    h.insert("OSCreateThread", os_create_thread);
    h.insert("OSResumeThread", os_resume_thread);
    h.insert("OSSuspendThread", os_suspend_thread);
    h.insert("OSSleepThread", os_sleep_thread);
    h.insert("OSWakeupThread", os_wakeup_thread);
    h.insert("OSYieldThread", os_yield_thread);
    h.insert("OSExitThread", os_exit_thread);
    h.insert("OSCancelThread", os_cancel_thread);
    h.insert("OSJoinThread", os_join_thread);
    h.insert("OSDetachThread", os_detach_thread);
    h.insert("OSSetThreadPriority", os_set_thread_priority);
    h.insert("OSDisableScheduler", os_disable_scheduler);
    h.insert("OSEnableScheduler", os_enable_scheduler);
    h.insert("__OSReschedule", nop);
    h.insert("OSReschedule", nop);
    h.insert("__OSPromoteThread", nop);
    h.insert("SelectThread", nop);
}
