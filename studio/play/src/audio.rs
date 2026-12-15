//! Audio: stands in for the AX DSP microcode and the audio interface.
//!
//! Per 5 ms AX frame (as the AX library drives it on hardware):
//! 1. call the game's `__AXOutNewFrame(0)` — syncs voice PBs, runs the game's
//!    sound callbacks, builds a command list and mails it to the DSP;
//! 2. the mail after `0xBABE0180` is the command-list address: parse it, mix all
//!    voices with `gcrecomp_ax`, write the PB updates back into RAM;
//! 3. queue the PCM to the host audio device.

use crate::irq::{self, Pending};
use gcrecomp_core::runtime::context::CpuContext;
use gcrecomp_core::runtime::memory::MemoryManager;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

/// AX mail header announcing that the next mail is a command-list address.
const MAIL_CMDLIST: u32 = 0xBABE_0180;

static READY: AtomicBool = AtomicBool::new(false);
static LAST_MAIL: AtomicU32 = AtomicU32::new(0);
static NEW_FRAME: AtomicU32 = AtomicU32::new(0);
static MIXER: Mutex<Option<gcrecomp_ax::Mixer>> = Mutex::new(None);
static CLOCK: OnceLock<Mutex<(Instant, u64)>> = OnceLock::new();


/// Queue stereo PCM (at the mixer rate) for playback on the SDL thread.
pub fn play(mut pcm: Vec<i16>) {
    crate::dtk::mix_into(&mut pcm);
    crate::sdl::play_audio(pcm);
}

/// Resolve the AX frame entry point by name (call once after HLE install).
pub fn init(symbols: &[(u32, &str)]) {
    if let Some(&(addr, _)) = symbols.iter().find(|(_, n)| *n == "__AXOutNewFrame") {
        NEW_FRAME.store(addr, Ordering::Relaxed);
    }
    *MIXER.lock().unwrap() = Some(gcrecomp_ax::Mixer::new());
}

/// __AXOutInitDSP: no DSP to boot; mark AX ready so frames start ticking.
pub fn ax_out_init_dsp(_ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    READY.store(true, Ordering::Relaxed);
    log::info!("AX ready (host mixer)");
    true
}

/// DSPCheckMailToDSP: our "DSP" always has an empty inbox.
pub fn dsp_check_mail_to_dsp(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    ctx.gpr[3] = 0;
    true
}

/// DSPSendMailToDSP(u32 mail): the mail after MAIL_CMDLIST carries the command list.
pub fn dsp_send_mail_to_dsp(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let mail = ctx.gpr[3];
    if LAST_MAIL.swap(mail, Ordering::Relaxed) == MAIL_CMDLIST {
        run_command_list(mem, mail);
    }
    true
}

fn run_command_list(mem: &mut MemoryManager, cl: u32) {
    let (pcm, writes) = {
        let ram = mem.ram_slice();
        let frame = gcrecomp_ax::parse_command_list(ram, cl);
        let mut mixer = MIXER.lock().unwrap_or_else(|e| e.into_inner());
        let Some(m) = mixer.as_mut() else {
            return;
        };
        crate::aram::with_aram(|aram| m.mix_frame(ram, aram, &frame))
    };
    // Once a second, log the loudest sample so silent output is easy to spot.
    static FRAMES: AtomicU32 = AtomicU32::new(0);
    static PEAK: AtomicU32 = AtomicU32::new(0);
    let peak = pcm.iter().map(|s| s.unsigned_abs() as u32).max().unwrap_or(0);
    PEAK.fetch_max(peak, Ordering::Relaxed);
    if FRAMES.fetch_add(1, Ordering::Relaxed) % 200 == 199 {
        log::info!("[audio] peak level over last second: {}", PEAK.swap(0, Ordering::Relaxed));
    }
    for (addr, bytes) in writes {
        let _ = mem.write_bytes(0x8000_0000 | (addr & 0x01FF_FFFF), &bytes);
    }
    play(pcm);
}

/// Run as many AX frames as real time says are due (200 per second). Called
/// from the frame wait and the idle hook, so audio keeps flowing during loads.
pub fn pump(ctx: &mut CpuContext, mem: &mut MemoryManager) {
    pump_ai(mem);
    crate::dtk::pump(mem, READY.load(Ordering::Relaxed) || AI_ON.load(Ordering::Relaxed));
    let f = NEW_FRAME.load(Ordering::Relaxed);
    if !READY.load(Ordering::Relaxed) || f == 0 {
        return;
    }
    let clock = CLOCK.get_or_init(|| Mutex::new((Instant::now(), 0)));
    let due = {
        let mut c = clock.lock().unwrap_or_else(|e| e.into_inner());
        // Online, audio frames follow the shared virtual clock (5 ms = 202,500
        // ticks) so their callbacks run at the same points on every machine.
        let target = if gcrecomp_core::runtime::ppc::virtual_timebase() {
            gcrecomp_core::runtime::ppc::peek_timebase() / 202_500
        } else {
            c.0.elapsed().as_micros() as u64 / 5_000
        };
        let behind = target.saturating_sub(c.1);
        // After a long stall (loading), resync instead of bursting audio.
        c.1 = target;
        behind.min(8)
    };
    for _ in 0..due {
        irq::raise(Pending {
            callback: f,
            r3: 0,
            r4: 0,
            before: None,
        });
    }
    irq::deliver(ctx, mem);
}

// --- Non-AX audio: AI DMA and DSP tasks --------------------------------------
//
// Games that don't use AX (their own DSP microcode or CPU mixing) still drive
// the audio interface: AIInitDMA(buffer, length) + AIStartDMA, with the DMA
// callback (AIRegisterDMACallback) asking for the next buffer every time one
// has played. That loop is emulated in real time and the buffers (big-endian
// 16-bit stereo) are played. DSP tasks (DSPAddTask) get their init callback so
// boot handshakes complete; microcode itself isn't emulated (silence).

static AI_CB: AtomicU32 = AtomicU32::new(0);
static AI_BUF: Mutex<(u32, u32)> = Mutex::new((0, 0));
static AI_ON: AtomicBool = AtomicBool::new(false);
static AI_CLOCK: Mutex<Option<(Instant, f64)>> = Mutex::new(None);

/// AIRegisterDMACallback(cb): remember it; the original returns the old one.
pub fn ai_register_dma_callback(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    AI_CB.store(ctx.gpr[3], Ordering::Relaxed);
    false
}

/// AIInitDMA(start, length)
pub fn ai_init_dma(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    *AI_BUF.lock().unwrap_or_else(|e| e.into_inner()) = (ctx.gpr[3], ctx.gpr[4]);
    false
}

/// AIStartDMA / AIStopDMA
pub fn ai_start_dma(_ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    if !AI_ON.swap(true, Ordering::Relaxed) {
        *AI_CLOCK.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), 0.0));
    }
    false
}

pub fn ai_stop_dma(_ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    AI_ON.store(false, Ordering::Relaxed);
    false
}

/// Play the AI buffers that real time says are due and raise their callbacks.
fn pump_ai(mem: &mut MemoryManager) {
    if READY.load(Ordering::Relaxed) || !AI_ON.load(Ordering::Relaxed) {
        return; // AX drives audio itself
    }
    let (addr, len) = *AI_BUF.lock().unwrap_or_else(|e| e.into_inner());
    if len == 0 {
        return;
    }
    // Buffer duration at 32 kHz stereo 16-bit.
    let secs = len as f64 / 4.0 / 32_000.0;
    let mut clock = AI_CLOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some((start, played)) = clock.as_mut() else { return };
    let now = start.elapsed().as_secs_f64();
    if now - *played > 0.5 {
        *played = now - secs; // resync after a stall
    }
    let mut n = 0;
    while *played + secs <= now && n < 8 {
        *played += secs;
        n += 1;
        let pcm: Vec<i16> = mem
            .read_bytes(addr, len as usize)
            .unwrap_or_default()
            .chunks_exact(2)
            .map(|b| i16::from_be_bytes([b[0], b[1]]))
            .collect();
        play(pcm);
        let cb = AI_CB.load(Ordering::Relaxed);
        if cb != 0 {
            irq::raise(Pending {
                callback: cb,
                r3: 0,
                r4: 0,
                before: None,
            });
        }
    }
}

/// DSPAddTask(task): "boot" it at once — run its init callback, mark it running.
pub fn dsp_add_task(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let task = ctx.gpr[3];
    let _ = mem.write_u32(task, 1); // DSP_TASK_STATE_RUN
    let init_cb = mem.read_u32(task + 0x28).unwrap_or(0);
    if init_cb != 0 {
        irq::raise(Pending {
            callback: init_cb,
            r3: task,
            r4: 0,
            before: None,
        });
    }
    ctx.gpr[3] = task;
    true
}

/// DSPCheckMailFromDSP / DSPReadMailFromDSP: no mail.
pub fn dsp_no_mail(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    ctx.gpr[3] = 0;
    true
}

pub fn install(h: &mut std::collections::HashMap<&'static str, gcrecomp_core::runtime::hle::HookFn>) {
    h.insert("__AXOutInitDSP", ax_out_init_dsp);
    h.insert("DSPCheckMailToDSP", dsp_check_mail_to_dsp);
    h.insert("DSPSendMailToDSP", dsp_send_mail_to_dsp);
    h.insert("DSPCheckMailFromDSP", dsp_no_mail);
    h.insert("DSPReadMailFromDSP", dsp_no_mail);
    h.insert("DSPAddTask", dsp_add_task);
    h.insert("AIRegisterDMACallback", ai_register_dma_callback);
    h.insert("AIInitDMA", ai_init_dma);
    h.insert("AIStartDMA", ai_start_dma);
    h.insert("AIStopDMA", ai_stop_dma);
}
