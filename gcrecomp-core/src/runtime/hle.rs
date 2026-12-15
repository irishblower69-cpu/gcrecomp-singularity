//! High-level emulation hooks: replace a recompiled function with host code.
//!
//! Every generated function calls [`hook`] on entry. The host installs handlers
//! by symbol name (resolved through the generated `SYMBOLS` table) before running
//! any recompiled code. A handler returns `true` to skip the original body (its
//! result goes in r3/f1 as usual) or `false` to fall through to the recompiled code
//! (useful for observing a call without replacing it).

use super::context::CpuContext;
use super::memory::MemoryManager;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;

pub type HookFn = fn(&mut CpuContext, &mut MemoryManager) -> bool;

const BASE: u32 = 0x8000_0000;
const SPAN: usize = 0x0060_0000 / 4; // covers the DOL text range in MEM1

static TABLE: OnceLock<Vec<Option<HookFn>>> = OnceLock::new();

/// Install handlers. `symbols` is the generated (address, name) table; `handlers`
/// maps names to host functions. Unknown names are logged and ignored. Can only
/// be called once; later calls are ignored.
pub fn install(symbols: &[(u32, &str)], handlers: &HashMap<&str, HookFn>) {
    let mut table = vec![None; SPAN];
    let mut n = 0;
    let mut by_name: HashMap<&str, u32> = HashMap::new();
    for &(addr, name) in symbols {
        by_name.insert(name, addr);
    }
    for (name, f) in handlers {
        match by_name.get(name) {
            Some(&addr) if addr >= BASE && ((addr - BASE) / 4) < SPAN as u32 => {
                table[((addr - BASE) / 4) as usize] = Some(*f);
                n += 1;
            }
            _ => log::warn!("HLE: no recompiled symbol named {name}"),
        }
    }
    log::info!("HLE: installed {n} hooks");
    let _ = TABLE.set(table);
}

/// `GCRECOMP_WATCH=<hex address>`: log every entry into that one function
/// (arguments and caller) so a single function can be tested in the running
/// game. 1 = not read yet, 0 = off.
static WATCH: AtomicU32 = AtomicU32::new(1);
static WATCH_HITS: AtomicU32 = AtomicU32::new(0);

#[cold]
#[inline(never)]
fn watch(addr: u32, ctx: &CpuContext) {
    let mut w = WATCH.load(Ordering::Relaxed);
    if w == 1 {
        w = std::env::var("GCRECOMP_WATCH")
            .ok()
            .and_then(|v| u32::from_str_radix(v.trim().trim_start_matches("0x").trim_start_matches("0X"), 16).ok())
            .unwrap_or(0);
        WATCH.store(w, Ordering::Relaxed);
        if w != 0 {
            log::info!("WATCH armed for 0x{w:08X}");
        }
    }
    if w == 0 || w != addr {
        return;
    }
    let n = WATCH_HITS.fetch_add(1, Ordering::Relaxed) + 1;
    let limit: u32 = std::env::var("GCRECOMP_WATCH_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100);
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

/// GCRECOMP_WATCH check, for every hook entry point (this one and the
/// multi-program wrapper the studio generates).
#[inline(always)]
pub fn watch_check(addr: u32, ctx: &CpuContext) {
    let w = WATCH.load(Ordering::Relaxed);
    if w == addr || w == 1 {
        watch(addr, ctx);
    }
}

/// Called at the top of every generated function.
#[inline(always)]
pub fn hook(addr: u32, ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    watch_check(addr, ctx);
    match TABLE.get() {
        Some(t) => match t.get((addr.wrapping_sub(BASE) / 4) as usize) {
            Some(Some(f)) => f(ctx, mem),
            _ => false,
        },
        None => false,
    }
}
