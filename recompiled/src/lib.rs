//! Placeholder for the generated `recompiled` crate.
//!
//! The real file is produced by `gcrecomp recompile` (or the Studio's Recompile
//! step) from a game's DOL. It is game-derived code (tens of MB), so it is not
//! committed. This stub keeps the workspace building on a fresh machine.
#![allow(warnings)]

use anyhow::Result;
use gcrecomp_core::runtime::context::CpuContext;
use gcrecomp_core::runtime::memory::MemoryManager;

/// Original DOL entry-point address (0 = no game recompiled yet).
pub const ENTRY_POINT: u32 = 0;

pub static PATCHES: &[(&str, &[(u32, u32)])] = &[];
pub static SYMBOLS: &[(u32, &str)] = &[];
pub static GAME_IMAGE: &[u8] = &[];

pub fn call_function_by_address(
    _address: u32,
    _ctx: &mut CpuContext,
    _memory: &mut MemoryManager,
) -> Result<Option<u32>> {
    Ok(None)
}

pub fn load_image(_memory: &mut MemoryManager) {}
