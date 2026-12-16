//! REL modules (relocatable code the game loads from the disc with `OSLink`).
//!
//! Each module is recompiled at a fixed recompile-time ("static") address, but
//! the game loads it wherever its heap has room and its own `OSLink` relocates
//! it there, exactly as on hardware. The recompiled code copes with that:
//! - address halves the linker filled in (`lis`/`addi` of a module address)
//!   are read from the instruction words `OSLink` patched in RAM;
//! - indirect calls and jump tables hold run-time addresses, which are mapped
//!   back to static ones here before dispatch.
//!
//! Which module sits where is read from the game's own module list
//! (`__OSModuleInfoList`, at 0x800030C8), so no SDK function has to be hooked.
//! A module is recognised by header fields `OSLink` doesn't change (section
//! count, bss size and section sizes; `fixSize`, which it makes absolute).

use super::context::CpuContext;
use super::memory::MemoryManager;
use super::ppc::{r16, r32};
use anyhow::Result;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;

/// `__OSModuleInfoList`: head and tail of the loaded-module queue.
const MODULE_LIST: u32 = 0x8000_30C8;
/// Recompile-time addresses of REL modules start here (outside RAM, so a
/// static address that leaks into a memory access shows up as an error).
pub const STATIC_START: u32 = 0x9000_0000;

/// Called for an address no module has: the main program's dispatcher.
pub type CallFn = fn(u32, &mut CpuContext, &mut MemoryManager) -> Result<Option<u32>>;
/// A module's own dispatcher: `None` when the address isn't one of its functions.
pub type LocalFn = fn(u32, &mut CpuContext, &mut MemoryManager) -> Option<Result<Option<u32>>>;

/// One recompiled REL module (generated).
#[derive(Clone, Copy)]
pub struct Module {
    /// File name on the disc.
    pub name: &'static str,
    /// Recompile-time address of the module header (sections follow at their
    /// file offsets, as `OSLink` lays them out).
    pub static_base: u32,
    /// Bytes from the header to the end of the last loaded section.
    pub image_size: u32,
    pub num_sections: u32,
    pub bss_size: u32,
    pub imp_size: u32,
    /// `fixSize` (version 3 headers; 0 before).
    pub fix_size: u32,
    /// Size of every section, in order.
    pub section_sizes: &'static [u32],
    /// The module's dispatcher.
    pub call: LocalFn,
}

struct Registry {
    /// Sorted by `static_base`.
    modules: Vec<&'static Module>,
    main: CallFn,
}

static REGISTRY: OnceLock<Registry> = OnceLock::new();
/// Last header address seen for each module (index into the registry).
static CACHE: [AtomicU32; 1024] = [const { AtomicU32::new(0) }; 1024];

/// Register the recompiled modules (`shards`: one slice per generated crate)
/// and the main program's dispatcher. Call once at startup.
pub fn init(shards: &[&'static [Module]], main: CallFn) {
    let mut modules: Vec<&'static Module> = shards.iter().flat_map(|s| s.iter()).collect();
    modules.sort_by_key(|m| m.static_base);
    if !modules.is_empty() {
        log::info!("REL: {} recompiled modules", modules.len());
    }
    let _ = REGISTRY.set(Registry { modules, main });
}

fn registry() -> Option<&'static Registry> {
    REGISTRY.get().filter(|r| !r.modules.is_empty())
}

/// Index of the module whose static range holds `addr`.
fn by_static(r: &Registry, addr: u32) -> Option<usize> {
    let i = r.modules.partition_point(|m| m.static_base <= addr).checked_sub(1)?;
    let m = r.modules[i];
    (addr - m.static_base < m.image_size.max(4)).then_some(i)
}

/// Does the loaded module header at `hdr` belong to `m`?
fn is(mem: &MemoryManager, hdr: u32, m: &Module) -> bool {
    // OSLink makes fixSize absolute (header + size), and OSLinkFixed trims
    // the import table, so impSize isn't compared.
    let fix = r32(mem, hdr + 0x48);
    if r32(mem, hdr + 0x0C) != m.num_sections
        || r32(mem, hdr + 0x20) != m.bss_size
        || (m.fix_size != 0 && fix != m.fix_size && fix != hdr.wrapping_add(m.fix_size))
    {
        return false;
    }
    // Section table: relative to the header before linking, absolute after.
    let si = r32(mem, hdr + 0x10);
    let table = if si >= 0x8000_0000 { si } else { hdr.wrapping_add(si) };
    m.section_sizes
        .iter()
        .enumerate()
        .all(|(i, &s)| r32(mem, table.wrapping_add(i as u32 * 8 + 4)) == s)
}

/// Is `hdr` still in the loaded-module list? (`OSUnlink` takes it out but
/// leaves the module's own link fields as they were.)
fn linked(mem: &MemoryManager, hdr: u32) -> bool {
    let prev = r32(mem, hdr + 8);
    if prev == 0 {
        r32(mem, MODULE_LIST) == hdr
    } else {
        r32(mem, prev + 4) == hdr
    }
}

/// Walk the module list for the header of module `i`.
fn find(mem: &MemoryManager, r: &Registry, i: usize) -> u32 {
    let mut hdr = r32(mem, MODULE_LIST);
    let mut n = 0;
    while hdr != 0 && n < 4096 {
        if is(mem, hdr, r.modules[i]) {
            if let Some(c) = CACHE.get(i) {
                c.store(hdr, Ordering::Relaxed);
            }
            return hdr;
        }
        hdr = r32(mem, hdr + 4);
        n += 1;
    }
    0
}

fn header(mem: &MemoryManager, r: &Registry, i: usize) -> u32 {
    if let Some(c) = CACHE.get(i) {
        let h = c.load(Ordering::Relaxed);
        if h != 0 && linked(mem, h) && same(mem, h, r.modules[i]) {
            return h;
        }
    }
    find(mem, r, i)
}

/// Quick re-check of a header [`is`] matched before: the linked `fixSize`
/// (header + size) already pins both the module and where it is.
fn same(mem: &MemoryManager, hdr: u32, m: &Module) -> bool {
    if m.fix_size == 0 {
        return is(mem, hdr, m);
    }
    r32(mem, hdr + 0x48) == hdr.wrapping_add(m.fix_size)
        && r32(mem, hdr + 0x0C) == m.num_sections
        && r32(mem, hdr + 0x20) == m.bss_size
}

/// Where the module recompiled at `static_base` is loaded now (its header).
/// Every recompiled function of a module that uses a relocated value calls
/// this once on entry.
pub fn base(mem: &MemoryManager, static_base: u32) -> u32 {
    let Some(r) = registry() else { return 0 };
    let Some(i) = by_static(r, static_base) else { return 0 };
    let h = header(mem, r, i);
    if h == 0 {
        super::missing_call(static_base);
    }
    h
}

/// Map a run-time address inside a loaded module to its recompile-time
/// address; any other address is returned unchanged.
pub fn to_static(mem: &MemoryManager, addr: u32) -> u32 {
    let Some(r) = registry() else { return addr };
    if !(0x8000_0000..0x8180_0000).contains(&addr) {
        return addr;
    }
    // Modules seen before first, then the whole list.
    for (i, m) in r.modules.iter().enumerate() {
        let Some(c) = CACHE.get(i) else { break };
        let h = c.load(Ordering::Relaxed);
        if h != 0 && addr >= h && addr - h < m.image_size && linked(mem, h) && same(mem, h, m) {
            return m.static_base + (addr - h);
        }
    }
    let mut hdr = r32(mem, MODULE_LIST);
    let mut n = 0;
    while hdr != 0 && n < 4096 {
        if addr >= hdr {
            for (i, m) in r.modules.iter().enumerate() {
                if addr - hdr < m.image_size && is(mem, hdr, m) {
                    if let Some(c) = CACHE.get(i) {
                        c.store(hdr, Ordering::Relaxed);
                    }
                    return m.static_base + (addr - hdr);
                }
            }
        }
        hdr = r32(mem, hdr + 4);
        n += 1;
    }
    addr
}

/// Target of the relative branch at run-time address `at` (as relocated by
/// `OSLink`): a call from one REL into another.
pub fn branch(mem: &MemoryManager, at: u32) -> u32 {
    let w = r32(mem, at);
    let disp = if w >> 26 == 18 {
        ((w & 0x03FF_FFFC) as i32) << 6 >> 6
    } else {
        ((w & 0xFFFC) as i32) << 16 >> 16
    };
    if (w >> 1) & 1 != 0 {
        disp as u32
    } else {
        at.wrapping_add(disp as u32)
    }
}

/// Run the recompiled function at `addr` if it belongs to a REL module
/// (a static address, or a run-time address inside a loaded module).
pub fn dispatch(addr: u32, ctx: &mut CpuContext, mem: &mut MemoryManager) -> Option<Result<Option<u32>>> {
    let r = registry()?;
    let s = if addr >= STATIC_START { addr } else { to_static(mem, addr) };
    let i = by_static(r, s)?;
    (r.modules[i].call)(s, ctx, mem)
}

/// Call any address from REL code: another module's function, or the main
/// program's.
pub fn call(addr: u32, ctx: &mut CpuContext, mem: &mut MemoryManager) -> Result<Option<u32>> {
    if let Some(res) = dispatch(addr, ctx, mem) {
        return res;
    }
    match REGISTRY.get() {
        Some(r) => (r.main)(addr, ctx, mem),
        None => {
            super::missing_call(addr);
            Ok(None)
        }
    }
}

/// The 16-bit field at run-time address `at` (kept for generated code that
/// wants it without the `ppc` glob import).
#[inline]
pub fn half(mem: &MemoryManager, at: u32) -> u32 {
    r16(mem, at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(addr: u32, ctx: &mut CpuContext, _m: &mut MemoryManager) -> Option<Result<Option<u32>>> {
        (addr == 0x9000_0080).then(|| {
            ctx.gpr[3] = 0x1234;
            Ok(Some(0x1234))
        })
    }

    static MODS: [Module; 1] = [Module {
        name: "t.rel",
        static_base: 0x9000_0000,
        image_size: 0xB0,
        num_sections: 3,
        bss_size: 0x20,
        imp_size: 16,
        fix_size: 0x100,
        section_sizes: &[0, 0x20, 0x10],
        call: local,
    }];

    fn main_call(_a: u32, _c: &mut CpuContext, _m: &mut MemoryManager) -> Result<Option<u32>> {
        Ok(None)
    }

    #[test]
    fn finds_loaded_modules_through_the_games_module_list() {
        init(&[&MODS], main_call);
        let mut mem = MemoryManager::new();
        let hdr = 0x8040_0000u32;
        let w = |m: &mut MemoryManager, a: u32, v: u32| m.write_u32(a, v).unwrap();
        // A linked module, as OSLink leaves it: list head/tail, absolute
        // section table and fixSize.
        w(&mut mem, MODULE_LIST, hdr);
        w(&mut mem, MODULE_LIST + 4, hdr);
        w(&mut mem, hdr + 0x0C, 3);
        w(&mut mem, hdr + 0x10, hdr + 0x40);
        w(&mut mem, hdr + 0x20, 0x20);
        w(&mut mem, hdr + 0x48, hdr + 0x100);
        w(&mut mem, hdr + 0x40 + 12, 0x20);
        w(&mut mem, hdr + 0x40 + 20, 0x10);
        assert_eq!(base(&mem, 0x9000_0000), hdr);
        assert_eq!(base(&mem, 0x9000_0084), hdr, "any static address of the module");
        assert_eq!(to_static(&mem, hdr + 0x80), 0x9000_0080);
        assert_eq!(to_static(&mem, hdr + 0x200), hdr + 0x200, "past the module");
        assert_eq!(to_static(&mem, 0x8000_3100), 0x8000_3100);
        let mut ctx = CpuContext::new();
        assert!(matches!(dispatch(hdr + 0x80, &mut ctx, &mut mem), Some(Ok(Some(0x1234)))));
        assert!(dispatch(hdr + 0x84, &mut ctx, &mut mem).is_none(), "not a function start");
        // Unlinked (OSUnlink empties the list): no longer found, even though
        // the header is still in memory.
        w(&mut mem, MODULE_LIST, 0);
        w(&mut mem, MODULE_LIST + 4, 0);
        assert_eq!(to_static(&mem, hdr + 0x80), hdr + 0x80);
        // Loaded again somewhere else.
        let h2 = 0x8050_0000u32;
        for off in (0..0x100).step_by(4) {
            let v = mem.read_u32(hdr + off).unwrap();
            w(&mut mem, h2 + off, v);
        }
        w(&mut mem, h2 + 0x10, h2 + 0x40);
        w(&mut mem, h2 + 0x48, h2 + 0x100);
        w(&mut mem, MODULE_LIST, h2);
        w(&mut mem, MODULE_LIST + 4, h2);
        assert_eq!(base(&mem, 0x9000_0000), h2);
        assert_eq!(to_static(&mem, h2 + 0x80), 0x9000_0080);
        // A branch relocated by OSLink: bl from h2+0x88 to 0x80001234.
        let disp = 0x8000_1234u32.wrapping_sub(h2 + 0x88) & 0x03FF_FFFC;
        w(&mut mem, h2 + 0x88, 0x4800_0001 | disp);
        assert_eq!(branch(&mem, h2 + 0x88), 0x8000_1234);
    }
}
