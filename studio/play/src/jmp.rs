//! setjmp / longjmp, including jumps between stacks.
//!
//! Games use the C runtime's `setjmp`/`longjmp` two ways:
//! - to leave nested calls (back to a `setjmp` further up the same stack), and
//! - as coroutines: Mario Party's process system gives every process a stack of
//!   its own and switches between them with `longjmp` (a new process starts by
//!   jumping to a buffer filled with its entry point and stack top).
//!
//! Recompiled functions are native Rust frames, so here every stack the game
//! jumps to runs on a host thread of its own (a "fiber"), and exactly one runs
//! at a time. A `longjmp`:
//! - to a `setjmp` made on the same fiber: restores the registers and unwinds
//!   (see `gcrecomp_core::runtime::jmp`) to the function that called `setjmp`;
//! - to a `setjmp` made on another fiber: hands over to that fiber, which does
//!   the same there, and waits until something jumps back;
//! - to a buffer no live `setjmp` filled: starts a new fiber at its `lr` with
//!   its stack pointer.
//!
//! A fiber nothing can jump back to (no buffer still holds one of its `setjmp`s)
//! is finished: it unwinds and its host thread ends. All fibers of one game
//! thread share its OSThread for the scheduler.

use gcrecomp_core::runtime::context::CpuContext;
use gcrecomp_core::runtime::jmp;
use gcrecomp_core::runtime::memory::MemoryManager;
use gcrecomp_core::runtime::ppc::{lfd, mtcrf, mtfsf, r32};
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};

/// Host stack for each fiber (reserved, committed on use).
const FIBER_STACK: usize = 64 << 20;

enum Wake {
    /// Resume from the `setjmp` that filled `buf`; `ctx` is the jumper's.
    Land { ctx: Box<CpuContext>, buf: u32, val: u32, os: u32 },
    /// Nothing can resume this fiber any more: unwind and end.
    Die,
}

struct Fiber {
    /// Started here (true) or a host thread the game already ran on (false:
    /// the main thread or an OSThread, which must never be ended).
    ours: bool,
    wake: Option<Wake>,
}

/// A `setjmp` into `buf`: which fiber, and the lr / sp it saved there (the
/// buffer still belongs to that `setjmp` while they match).
#[derive(Clone, Copy)]
struct Saved {
    fiber: u64,
    lr: u32,
    sp: u32,
}

#[derive(Default)]
struct State {
    running: u64,
    next: u64,
    fibers: HashMap<u64, Fiber>,
    saved: HashMap<u32, Saved>,
    started: u64,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
static TURN: Condvar = Condvar::new();
static MEM: AtomicPtr<MemoryManager> = AtomicPtr::new(std::ptr::null_mut());

thread_local! {
    static ME: Cell<u64> = const { Cell::new(0) };
}

fn lock() -> MutexGuard<'static, Option<State>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// This host thread's fiber, registering a thread the game already runs on.
fn me(s: &mut State) -> u64 {
    let id = ME.with(|m| m.get());
    if id != 0 {
        return id;
    }
    s.next += 1;
    let id = s.next;
    s.fibers.insert(id, Fiber { ours: false, wake: None });
    s.running = id;
    ME.with(|m| m.set(id));
    id
}

fn still_saved(mem: &MemoryManager, buf: u32, sv: &Saved) -> bool {
    r32(mem, buf) == sv.lr && r32(mem, buf + 8) == sv.sp
}

/// What `longjmp` loads from `buf` (Metrowerks jmp_buf layout).
fn restore(ctx: &mut CpuContext, mem: &MemoryManager, buf: u32, val: u32) {
    ctx.lr = r32(mem, buf);
    mtcrf(ctx, 0xFF, r32(mem, buf + 4));
    ctx.gpr[1] = r32(mem, buf + 8);
    ctx.gpr[2] = r32(mem, buf + 12);
    for i in 13..32 {
        ctx.gpr[i] = r32(mem, buf + 20 + (i as u32 - 13) * 4);
    }
    for i in 14..32 {
        ctx.fpr[i] = lfd(mem, buf + 96 + (i as u32 - 14) * 8);
    }
    ctx.fpr[0] = lfd(mem, buf + 240);
    mtfsf(ctx, 0xFF, ctx.fpr[0]);
    ctx.gpr[3] = if val == 0 { 1 } else { val };
}

/// setjmp(buf): remember who filled `buf`; the original body saves the registers.
fn setjmp(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    let mut g = lock();
    let s = g.get_or_insert_with(State::default);
    let fiber = me(s);
    s.saved.insert(ctx.gpr[3], Saved { fiber, lr: ctx.lr, sp: ctx.gpr[1] });
    false
}

/// longjmp(buf, val).
fn longjmp(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    MEM.store(mem as *mut _, Ordering::Relaxed);
    let (buf, val) = (ctx.gpr[3], ctx.gpr[4]);
    let (lr, sp) = (r32(mem, buf), r32(mem, buf + 8));
    let mut g = lock();
    let s = g.get_or_insert_with(State::default);
    let my = me(s);
    let target = s.saved.get(&buf).copied().filter(|sv| sv.lr == lr && sv.sp == sp);
    match target {
        Some(sv) if sv.fiber == my => {
            drop(g);
            restore(ctx, mem, buf, val);
            jmp::unwind_to(lr);
            return true;
        }
        Some(sv) if s.fibers.contains_key(&sv.fiber) => {
            let to = sv.fiber;
            let os = crate::sched::os_thread();
            s.fibers.get_mut(&to).unwrap().wake =
                Some(Wake::Land { ctx: Box::new(ctx.clone()), buf, val, os });
            switch(g, ctx, mem, my, to)
        }
        _ => {
            // A fresh stack: start it.
            s.saved.remove(&buf);
            s.next += 1;
            s.started += 1;
            let id = s.next;
            s.fibers.insert(id, Fiber { ours: true, wake: None });
            if s.started <= 8 || s.started % 100 == 0 {
                log::info!(
                    "[jmp] new stack {} at {} (sp {sp:#010x}), {} live",
                    s.started,
                    gcrecomp_core::runtime::tools::name(lr),
                    s.fibers.len()
                );
            }
            let mut c = ctx.clone();
            restore(&mut c, mem, buf, val);
            spawn(id, c, crate::sched::os_thread());
            switch(g, ctx, mem, my, id)
        }
    }
}

/// Hand over from fiber `my` to `to`, then wait for this fiber's turn (or end).
fn switch(
    mut g: MutexGuard<'static, Option<State>>,
    ctx: &mut CpuContext,
    mem: &mut MemoryManager,
    my: u64,
    to: u64,
) -> bool {
    let s = g.as_mut().unwrap();
    // Fibers no buffer leads back to any more are finished.
    let mut live: std::collections::HashSet<u64> = std::collections::HashSet::new();
    s.saved.retain(|buf, sv| {
        let keep = still_saved(mem, *buf, sv);
        if keep {
            live.insert(sv.fiber);
        }
        keep
    });
    let dead: Vec<u64> = s
        .fibers
        .iter()
        .filter(|(id, f)| f.ours && **id != to && !live.contains(id) && f.wake.is_none())
        .map(|(id, _)| *id)
        .collect();
    let mut i_die = false;
    for id in dead {
        if id == my {
            i_die = true;
        } else {
            s.fibers.get_mut(&id).unwrap().wake = Some(Wake::Die);
        }
    }
    s.running = to;
    TURN.notify_all();
    if i_die {
        s.fibers.remove(&my);
        drop(g);
        jmp::unwind_to(jmp::TO_ROOT);
        return true;
    }
    loop {
        let s = g.as_mut().unwrap();
        let f = s.fibers.get_mut(&my).unwrap();
        match f.wake.take() {
            Some(Wake::Die) => {
                s.fibers.remove(&my);
                drop(g);
                jmp::unwind_to(jmp::TO_ROOT);
                return true;
            }
            Some(Wake::Land { ctx: c, buf, val, os }) if s.running == my => {
                drop(g);
                *ctx = *c;
                restore(ctx, mem, buf, val);
                crate::sched::join_os_thread(os);
                jmp::unwind_to(ctx.lr);
                return true;
            }
            w => f.wake = w,
        }
        g = TURN.wait(g).unwrap_or_else(|e| e.into_inner());
    }
}

/// Start the host thread for a new fiber; it runs once it gets the turn.
fn spawn(id: u64, mut ctx: CpuContext, os: u32) {
    let r = std::thread::Builder::new()
        .name(format!("game stack {id}"))
        .stack_size(FIBER_STACK)
        .spawn(move || {
            ME.with(|m| m.set(id));
            crate::sched::join_os_thread(os);
            {
                let mut g = lock();
                loop {
                    let s = g.as_mut().unwrap();
                    if matches!(s.fibers.get(&id).and_then(|f| f.wake.as_ref()), Some(Wake::Die)) {
                        s.fibers.remove(&id);
                        return;
                    }
                    if s.running == id {
                        break;
                    }
                    g = TURN.wait(g).unwrap_or_else(|e| e.into_inner());
                }
            }
            // SAFETY: one fiber runs at a time (the turn), so this is the only
            // live use of emulated memory.
            let mem = unsafe { &mut *MEM.load(Ordering::Relaxed) };
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| loop {
                let entry = ctx.lr;
                let _ = recompiled::call_function_by_address(entry, &mut ctx, mem);
                if jmp::unwinding() {
                    if jmp::target() != jmp::TO_ROOT {
                        log::warn!(
                            "[jmp] longjmp to {} found no setjmp caller on its stack",
                            gcrecomp_core::runtime::tools::name(jmp::target())
                        );
                    }
                    return;
                }
                // Returned from its entry: like the CPU, carry on at lr.
                if ctx.lr == 0 || ctx.lr == entry && ctx.gpr[1] == 0 {
                    log::error!("[jmp] stack {id} ran off its entry function");
                    loop {
                        std::thread::park();
                    }
                }
            }));
            if r.is_err() {
                log::error!(
                    "[jmp] stack {id} panicked in function 0x{:08X}",
                    gcrecomp_core::runtime::last_call()
                );
            }
            let mut g = lock();
            if let Some(s) = g.as_mut() {
                s.fibers.remove(&id);
                s.saved.retain(|_, sv| sv.fiber != id);
            }
        });
    if let Err(e) = r {
        log::error!("[jmp] can't start stack {id}: {e}");
    }
}

/// Hook every function whose code is the C runtime's setjmp or longjmp.
pub fn install(
    mem: &MemoryManager,
    symbols: &[(u32, &'static str)],
    h: &mut HashMap<&'static str, gcrecomp_core::runtime::hle::HookFn>,
) {
    for &(addr, name) in symbols {
        let words: Vec<u32> = (0..5).map(|i| r32(mem, addr + i * 4)).collect();
        match jmp::kind(&words) {
            Some(jmp::Kind::SetJmp) => {
                log::info!("[jmp] setjmp: {name}");
                h.insert(name, setjmp);
            }
            Some(jmp::Kind::LongJmp) => {
                log::info!("[jmp] longjmp: {name}");
                h.insert(name, longjmp);
            }
            None => {}
        }
    }
}
