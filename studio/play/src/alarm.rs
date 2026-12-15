//! OS alarms (OSSetAlarm, OSSetAbsAlarm, OSSetPeriodicAlarm, OSCancelAlarm).
//!
//! On hardware they run off the decrementer exception. Here the host keeps the
//! list and fires due alarms at interrupt points: `handler(alarm, context)`,
//! exactly as the SDK's DecrementerExceptionCallback would.

use gcrecomp_core::runtime::context::CpuContext;
use gcrecomp_core::runtime::memory::MemoryManager;
use gcrecomp_core::runtime::ppc::{timebase, w32};
use std::sync::Mutex;

// OSAlarm layout (SDK os/OSAlarm.h).
const AL_HANDLER: u32 = 0x00;
const AL_FIRE: u32 = 0x08;
const AL_PERIOD: u32 = 0x18;
const AL_START: u32 = 0x20;

#[derive(Clone, Copy)]
struct Alarm {
    addr: u32,
    handler: u32,
    fire: u64,
    period: u64,
}

static ALARMS: Mutex<Vec<Alarm>> = Mutex::new(Vec::new());

fn u64_arg(hi: u32, lo: u32) -> u64 {
    (hi as u64) << 32 | lo as u64
}

fn w64(mem: &mut MemoryManager, a: u32, v: u64) {
    w32(mem, a, (v >> 32) as u32);
    w32(mem, a + 4, v as u32);
}

fn set(mem: &mut MemoryManager, a: Alarm) {
    w32(mem, a.addr + AL_HANDLER, a.handler);
    w64(mem, a.addr + AL_FIRE, a.fire);
    w64(mem, a.addr + AL_PERIOD, a.period);
    let mut list = ALARMS.lock().unwrap_or_else(|e| e.into_inner());
    list.retain(|x| x.addr != a.addr);
    list.push(a);
}

/// Queue the alarms that are due as interrupts.
pub fn poll() {
    let now = timebase();
    let mut list = ALARMS.lock().unwrap_or_else(|e| e.into_inner());
    if list.iter().all(|a| a.fire > now) {
        return;
    }
    list.sort_by_key(|a| a.fire);
    let mut keep = Vec::with_capacity(list.len());
    for mut a in list.drain(..) {
        if a.fire > now {
            keep.push(a);
            continue;
        }
        crate::dbgtools::thread_event(&format!(
            "\"ev\":\"alarm\",\"alarm\":\"{:08X}\",\"handler\":{:?},\"periodic\":{}",
            a.addr,
            gcrecomp_core::runtime::tools::name(a.handler),
            a.period > 0
        ));
        crate::irq::raise(crate::irq::Pending {
            callback: a.handler,
            r3: a.addr,
            r4: 0,
            before: Some(clear_fire),
        });
        if a.period > 0 {
            // Next period boundary after now (skip missed ones, like the SDK).
            let behind = (now - a.fire) / a.period + 1;
            a.fire += behind * a.period;
            keep.push(a);
        }
    }
    *list = keep;
}

/// Right before a one-shot handler runs, the SDK marks the alarm idle.
fn clear_fire(mem: &mut MemoryManager, alarm: u32, _: u32) {
    let periodic = ALARMS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|a| a.addr == alarm);
    if !periodic {
        w32(mem, alarm + AL_HANDLER, 0);
    }
    // The handler gets the interrupted context in r4.
    let _ = mem;
}

/// Time until the earliest alarm, in timebase ticks (None = no alarms).
pub fn next_due() -> Option<u64> {
    let now = timebase();
    ALARMS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|a| a.fire.saturating_sub(now))
        .min()
}

/// OSCreateAlarm(alarm) / OSInitAlarm(): nothing pending.
fn os_create_alarm(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let a = ctx.gpr[3];
    ALARMS.lock().unwrap_or_else(|e| e.into_inner()).retain(|x| x.addr != a);
    for off in (0..0x28).step_by(4) {
        w32(mem, a + off, 0);
    }
    true
}

fn os_init_alarm(_ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    true
}

/// OSSetAlarm(alarm, OSTime tick (r5:r6), handler r7): fire `tick` from now.
fn os_set_alarm(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let tick = u64_arg(ctx.gpr[5], ctx.gpr[6]);
    let a = Alarm {
        addr: ctx.gpr[3],
        handler: ctx.gpr[7],
        fire: timebase() + tick,
        period: 0,
    };
    set(mem, a);
    true
}

/// OSSetAbsAlarm(alarm, OSTime time (r5:r6), handler r7)
fn os_set_abs_alarm(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let a = Alarm {
        addr: ctx.gpr[3],
        handler: ctx.gpr[7],
        fire: u64_arg(ctx.gpr[5], ctx.gpr[6]),
        period: 0,
    };
    set(mem, a);
    true
}

/// OSSetPeriodicAlarm(alarm, OSTime start (r5:r6), OSTime period (r7:r8), handler r9)
fn os_set_periodic_alarm(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let start = u64_arg(ctx.gpr[5], ctx.gpr[6]);
    let period = u64_arg(ctx.gpr[7], ctx.gpr[8]).max(1);
    let now = timebase();
    let fire = if start > now {
        start
    } else {
        start + ((now - start) / period + 1) * period
    };
    w64(mem, ctx.gpr[3] + AL_START, start);
    let a = Alarm {
        addr: ctx.gpr[3],
        handler: ctx.gpr[9],
        fire,
        period,
    };
    set(mem, a);
    true
}

/// OSCancelAlarm(alarm)
fn os_cancel_alarm(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let a = ctx.gpr[3];
    ALARMS.lock().unwrap_or_else(|e| e.into_inner()).retain(|x| x.addr != a);
    w32(mem, a + AL_HANDLER, 0);
    true
}

pub fn install(h: &mut std::collections::HashMap<&'static str, gcrecomp_core::runtime::hle::HookFn>) {
    h.insert("OSInitAlarm", os_init_alarm);
    h.insert("OSCreateAlarm", os_create_alarm);
    h.insert("OSSetAlarm", os_set_alarm);
    h.insert("OSSetAbsAlarm", os_set_abs_alarm);
    h.insert("OSSetPeriodicAlarm", os_set_periodic_alarm);
    h.insert("OSCancelAlarm", os_cancel_alarm);
}
