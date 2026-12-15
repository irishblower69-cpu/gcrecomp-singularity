//! The SDK functions replaced by host code, installed by symbol name. Every
//! hook here is generic SDK behaviour (the same function exists in every
//! game built with the Dolphin SDK); game-specific hooks don't belong here.

use crate::gx_host::GxHost;
use gcrecomp_core::runtime::context::CpuContext;
use gcrecomp_core::runtime::hle::HookFn;
use gcrecomp_core::runtime::memory::MemoryManager;
use std::collections::HashMap;
use std::sync::Mutex;

pub static GX: Mutex<Option<GxHost>> = Mutex::new(None);

pub fn with_gx(f: impl FnOnce(&mut GxHost)) {
    if let Some(gx) = GX.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        f(gx);
    }
}

// --- GX -----------------------------------------------------------------------

/// GXDrawDone: wait for the GPU to finish everything queued, then let the PE
/// finish interrupt run (draw-done callback, waiting threads).
fn gx_draw_done(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    // The original writes the draw-done BP command first; keep the stream faithful.
    for b in [0x61u8, 0x45, 0x00, 0x00, 0x02] {
        mem.gx_fifo.push(b);
    }
    with_gx(|gx| gx.sync(mem));
    crate::irq::deliver(ctx, mem);
    true
}

/// GXWaitDrawDone: the draw-done command is already queued (GXSetDrawDone).
fn gx_wait_draw_done(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    with_gx(|gx| gx.sync(mem));
    crate::irq::deliver(ctx, mem);
    true
}

/// GXBegin observer: hand the GX thread work as soon as a chunk has built up.
fn gx_begin(_ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    if mem.gx_fifo.len() >= 16 * 1024 {
        with_gx(|gx| gx.pump(mem));
    }
    false
}

/// GXFlush: pad the gather pipe and kick the GPU. We just process what's queued.
fn gx_flush(_ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    with_gx(|gx| gx.pump(mem));
    true
}

// --- OS -----------------------------------------------------------------------

fn c_string(mem: &MemoryManager, mut a: u32) -> String {
    let mut out = Vec::new();
    while out.len() < 4096 {
        match mem.read_u8(a) {
            Ok(0) | Err(_) => break,
            Ok(b) => out.push(b),
        }
        a = a.wrapping_add(1);
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Minimal printf over the PowerPC varargs registers (ints r4-r10, floats f1-f8).
fn format_varargs(ctx: &CpuContext, mem: &MemoryManager, fmt: &str) -> String {
    let (mut gi, mut fi) = (4usize, 1usize);
    let mut out = String::new();
    let mut it = fmt.chars().peekable();
    while let Some(c) = it.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let mut spec = String::new();
        while let Some(&n) = it.peek() {
            it.next();
            if n.is_ascii_alphabetic() && !matches!(n, 'l' | 'h') {
                spec.push(n);
                break;
            }
            spec.push(n);
            if n == '%' {
                break;
            }
        }
        let mut int = || {
            let v = if gi <= 10 { ctx.gpr[gi] } else { 0 };
            gi += 1;
            v
        };
        match spec.chars().last() {
            Some('d') | Some('i') => out.push_str(&(int() as i32).to_string()),
            Some('u') => out.push_str(&int().to_string()),
            Some('x') => out.push_str(&format!("{:x}", int())),
            Some('X') | Some('p') => out.push_str(&format!("{:X}", int())),
            Some('c') => out.push(int() as u8 as char),
            Some('s') => out.push_str(&c_string(mem, int())),
            Some('f') | Some('g') | Some('e') => {
                out.push_str(&format!("{:.3}", if fi <= 8 { ctx.fpr[fi] } else { 0.0 }));
                fi += 1;
            }
            Some('%') => out.push('%'),
            _ => out.push_str(&spec),
        }
    }
    out
}

/// OSReport: print the game's debug output.
fn os_report(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let fmt = c_string(mem, ctx.gpr[3]);
    let msg = format_varargs(ctx, mem, &fmt);
    log::info!(target: "game::OSReport", "{}", msg.trim_end());
    true
}

/// OSPanic(file, line, fmt, ...): log it; the game would halt here.
fn os_panic(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let file = c_string(mem, ctx.gpr[3]);
    let fmt = c_string(mem, ctx.gpr[5]);
    log::error!(target: "game::OSPanic", "{file}:{} {fmt}", ctx.gpr[4] as i32);
    false
}

/// MSL `__write_console(handle, buffer, size_t* count, idle)`: printf output.
fn write_console(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    static LINE: Mutex<Vec<u8>> = Mutex::new(Vec::new());
    let (buf, count_ptr) = (ctx.gpr[4], ctx.gpr[5]);
    let n = mem.read_u32(count_ptr).unwrap_or(0).min(64 * 1024);
    let bytes = mem.read_bytes(buf, n as usize).unwrap_or_default();
    let mut line = LINE.lock().unwrap_or_else(|e| e.into_inner());
    for b in bytes {
        if b == b'\n' {
            log::info!(target: "game::console", "{}", String::from_utf8_lossy(&line));
            line.clear();
        } else if b != b'\r' {
            line.push(b);
        }
    }
    ctx.gpr[3] = 0;
    true
}

fn ret(ctx: &mut CpuContext, v: u32) -> bool {
    ctx.gpr[3] = v;
    true
}

/// Skip a function whose only job is driving hardware replaced on the host
/// (e.g. __OSInitAudioSystem polls the DSP for a boot handshake).
fn skip(_ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    true
}

/// OSGetResetButtonState / OSGetResetSwitchState: not pressed.
fn not_pressed(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    ret(ctx, 0)
}

/// OSGetSoundMode: stereo (the SRAM setting a console would hold).
fn sound_mode(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    ret(ctx, 1)
}

/// OSGetLanguage: English. OSGetProgressiveMode / OSGetEuRgb60Mode: off.
fn zero(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    ret(ctx, 0)
}

/// OSResetSystem(reset, code, forceMenu): a hot reset restarts the game, a
/// return to the menu quits.
fn os_reset_system(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    let (reset, force_menu) = (ctx.gpr[3], ctx.gpr[5]);
    log::info!("[os] OSResetSystem(reset={reset}, menu={force_menu})");
    if reset != 0 && force_menu == 0 {
        if let Ok(exe) = std::env::current_exe() {
            let _ = std::process::Command::new(exe).args(std::env::args().skip(1)).spawn();
        }
    }
    std::process::exit(0);
}

/// Offset into main RAM of `len` bytes at `addr` (cached or uncached mirror).
fn ram_range(addr: u32, len: u32) -> Option<std::ops::Range<usize>> {
    let off = (addr & 0x3FFF_FFFF) as usize;
    let mirror = addr & 0xBE00_0000 == 0x8000_0000;
    let end = off.checked_add(len as usize)?;
    (mirror && end <= 0x0180_0000).then_some(off..end)
}

/// memcpy(dst, src, n) natively; overlapping ranges keep the original.
fn memcpy(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let (dst, src, n) = (ctx.gpr[3], ctx.gpr[4], ctx.gpr[5]);
    let (Some(d), Some(s)) = (ram_range(dst, n), ram_range(src, n)) else {
        return false;
    };
    if d.start < s.end && s.start < d.end && d.start != s.start {
        return false;
    }
    mem.ram_mut().copy_within(s, d.start);
    true
}

/// memset(dst, c, n) / __fill_mem(dst, c, n) natively; both leave dst in r3.
fn memset(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let (dst, c, n) = (ctx.gpr[3], ctx.gpr[4], ctx.gpr[5]);
    let Some(d) = ram_range(dst, n) else {
        return false;
    };
    mem.ram_mut()[d].fill(c as u8);
    true
}

/// Every SDK replacement, by symbol name.
pub fn handlers() -> HashMap<&'static str, HookFn> {
    let mut h: HashMap<&'static str, HookFn> = HashMap::new();
    // OS
    h.insert("OSReport", os_report);
    h.insert("OSPanic", os_panic);
    h.insert("__write_console", write_console);
    h.insert("OSRestoreInterrupts", crate::irq::os_restore_interrupts);
    h.insert("OSEnableInterrupts", crate::irq::os_enable_interrupts);
    h.insert("OSGetResetButtonState", not_pressed);
    h.insert("OSGetResetSwitchState", not_pressed);
    h.insert("OSGetSoundMode", sound_mode);
    h.insert("OSGetLanguage", zero);
    h.insert("OSGetProgressiveMode", zero);
    h.insert("OSGetEuRgb60Mode", zero);
    h.insert("OSResetSystem", os_reset_system);
    h.insert("__OSInitAudioSystem", skip);
    h.insert("__OSStopAudioSystem", skip);
    h.insert("memcpy", memcpy);
    h.insert("memset", memset);
    h.insert("__fill_mem", memset);
    h.insert("PSMTXMultVec", crate::hle_math::psmtx_mult_vec);
    h.insert("PSMTXCopy", crate::hle_math::psmtx_copy);
    crate::sched::install(&mut h);
    crate::alarm::install(&mut h);
    // GX
    h.insert("GXDrawDone", gx_draw_done);
    h.insert("GXWaitDrawDone", gx_wait_draw_done);
    h.insert("GXFlush", gx_flush);
    h.insert("GXBegin", gx_begin);
    // PAD / SI
    crate::input::install(&mut h);
    // DVD
    crate::disc::install(&mut h);
    // Intro movies (skip_intro)
    crate::intro::install(&mut h);
    crate::boot::install(&mut h);
    // CARD
    crate::card::install(&mut h);
    // AI / DSP / AX / ARAM
    crate::audio::install(&mut h);
    h.insert("ARStartDMA", crate::aram::ar_start_dma);
    h.insert("ARRegisterDMACallback", crate::aram::ar_register_dma_callback);
    h.insert("ARQPostRequest", crate::aram::arq_post_request);
    h.insert("ARGetSize", crate::aram::ar_get_size);
    h
}
