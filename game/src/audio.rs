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
use std::cell::RefCell;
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

thread_local! {
    static OUT: RefCell<Option<(sdl2::AudioSubsystem, sdl2::audio::AudioQueue<i16>)>> =
        RefCell::new(open_device());
}

fn open_device() -> Option<(sdl2::AudioSubsystem, sdl2::audio::AudioQueue<i16>)> {
    let sdl = sdl2::init().map_err(|e| log::warn!("SDL init: {e}")).ok()?;
    let audio = sdl.audio().map_err(|e| log::warn!("SDL audio: {e}")).ok()?;
    let spec = sdl2::audio::AudioSpecDesired {
        freq: Some(gcrecomp_ax::SAMPLE_RATE as i32),
        channels: Some(2),
        samples: Some(512),
    };
    let q = audio
        .open_queue::<i16, _>(None, &spec)
        .map_err(|e| log::warn!("SDL audio device: {e}"))
        .ok()?;
    q.resume();
    log::info!("Audio output: {} Hz stereo", gcrecomp_ax::SAMPLE_RATE);
    Some((audio, q))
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
    OUT.with(|o| {
        if let Some((_, q)) = o.borrow().as_ref() {
            // Don't let latency grow without bound if the game outruns real time.
            if q.size() < 32_000 * 4 / 4 {
                let _ = q.queue_audio(&pcm);
            }
        }
    });
}

/// Run as many AX frames as real time says are due (200 per second). Called
/// from the frame wait and the idle hook, so audio keeps flowing during loads.
pub fn pump(ctx: &mut CpuContext, mem: &mut MemoryManager) {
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
