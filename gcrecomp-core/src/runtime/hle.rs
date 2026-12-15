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
    super::tools::set_symbols(symbols);
    let _ = TABLE.set(table);
}

/// Kept for generated wrappers from before the debug tools; does nothing.
#[inline(always)]
pub fn watch_check(_addr: u32, _ctx: &CpuContext) {}

/// Called at the top of every generated function.
#[inline(always)]
pub fn hook(addr: u32, ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    if super::tools::enter(addr, ctx, mem) {
        return true;
    }
    match TABLE.get() {
        Some(t) => match t.get((addr.wrapping_sub(BASE) / 4) as usize) {
            Some(Some(f)) => f(ctx, mem),
            _ => false,
        },
        None => false,
    }
}
