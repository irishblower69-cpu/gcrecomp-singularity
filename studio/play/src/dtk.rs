//! DTK disc audio streaming: music played by the disc drive straight into the
//! audio interface (YAGCD ch.5 "AI", Dolphin DVDInterface/AudioInterface).
//!
//! Drive side (SDK `DVDPrepareStream*`, `DVDCancelStream*`, `DVDStopStreamAtEnd*`,
//! `DVDGetStream*`): the drive reads an ADPCM track from the disc; when it
//! reaches the end it continues with the next prepared track (by default the
//! same one, so music loops) or stops if asked to.
//!
//! AI side (registers at 0xCC006C00): AICR bit 0 PSTAT starts/stops playback,
//! bit 1 AISFR picks 48/32 kHz, AIVR holds the left/right volume, AISCNT counts
//! streamed samples and raises the AI interrupt (OS interrupt 8) when it reaches
//! AIIT. Decoded audio is resampled to the mixer rate and mixed into the output.

use gcrecomp_core::runtime::memory::MemoryManager;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Instant;

pub const AICR: u32 = 0xCC00_6C00;
pub const AIVR: u32 = 0xCC00_6C04;
pub const AISCNT: u32 = 0xCC00_6C08;
pub const AIIT: u32 = 0xCC00_6C0C;

const CR_PSTAT: u32 = 1 << 0;
const CR_AISFR: u32 = 1 << 1;
const CR_AIINTMSK: u32 = 1 << 2;
const CR_AIINT: u32 = 1 << 3;
const CR_AIINTVLD: u32 = 1 << 4;
const CR_SCRESET: u32 = 1 << 5;

/// OS interrupt number of the AI sample-counter interrupt (__OS_INTERRUPT_AI_AI).
const INT_AI: u32 = 8;
/// ADPCM block: 4 header bytes + 28 bytes = 28 stereo samples.
const BLOCK: u64 = 32;

#[derive(Default)]
struct Stream {
    // Drive.
    streaming: bool,
    cur_start: u64,
    cur_end: u64,
    pos: u64,
    next_start: u64,
    next_end: u64,
    stop_at_end: bool,
    hist: [i32; 4],
    decoded: VecDeque<(i16, i16)>,
    phase: f64,
    // AI.
    cr: u32,
    vr: u32,
    it: u32,
    /// Sample count when the clock below started.
    scnt_base: u32,
    clock: Option<Instant>,
    irq_sent: bool,
    /// Stream-only output (no AX / AI DMA running): samples already sent.
    solo: Option<(Instant, u64)>,
}

static S: Mutex<Option<Stream>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut Stream) -> R) -> R {
    let mut g = S.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(Stream::default))
}

impl Stream {
    fn rate(&self) -> u32 {
        if self.cr & CR_AISFR != 0 {
            48_000
        } else {
            32_000
        }
    }

    fn scnt(&self) -> u32 {
        match self.clock {
            Some(t) => self
                .scnt_base
                .wrapping_add((t.elapsed().as_nanos() as u64 * self.rate() as u64 / 1_000_000_000) as u32),
            None => self.scnt_base,
        }
    }

    /// Freeze the counter (on a rate/play change) and restart the clock if playing.
    fn rebase(&mut self) {
        self.scnt_base = self.scnt();
        self.clock = (self.cr & CR_PSTAT != 0).then(Instant::now);
    }

    fn playing(&self) -> bool {
        self.streaming && self.cr & CR_PSTAT != 0
    }

    /// Decode the next ADPCM block (advancing the drive), or None at the end.
    fn decode_block(&mut self) -> bool {
        if !self.streaming {
            return false;
        }
        if self.pos >= self.cur_end {
            if self.stop_at_end || self.next_end <= self.next_start {
                self.streaming = false;
                return false;
            }
            self.cur_start = self.next_start;
            self.cur_end = self.next_end;
            self.pos = self.cur_start;
        }
        let Some(b) = crate::disc::read_raw(self.pos, BLOCK as usize) else {
            self.streaming = false;
            return false;
        };
        self.pos += BLOCK;
        let [hl1, hl2, hr1, hr2] = &mut self.hist;
        for i in 0..28 {
            let d = b[4 + i];
            let l = adp_sample(d & 0xF, b[0], hl1, hl2);
            let r = adp_sample(d >> 4, b[1], hr1, hr2);
            self.decoded.push_back((l, r));
        }
        true
    }

    /// Next `frames` stereo frames at `out_rate`, resampled and scaled by AIVR.
    fn take(&mut self, frames: usize, out_rate: u32) -> Vec<(i32, i32)> {
        let step = self.rate() as f64 / out_rate as f64;
        let vl = (self.vr & 0xFF) as i32;
        let vr = ((self.vr >> 8) & 0xFF) as i32;
        let mut out = Vec::with_capacity(frames);
        for _ in 0..frames {
            while self.decoded.len() < 2 {
                if !self.decode_block() {
                    break;
                }
            }
            let (Some(&a), Some(&b)) = (self.decoded.front(), self.decoded.get(1)) else {
                out.push((0, 0));
                continue;
            };
            let t = self.phase;
            let lerp = |x: i16, y: i16| (x as f64 + (y as f64 - x as f64) * t) as i32;
            out.push((lerp(a.0, b.0) * vl / 255, lerp(a.1, b.1) * vr / 255));
            self.phase += step;
            while self.phase >= 1.0 {
                self.phase -= 1.0;
                self.decoded.pop_front();
            }
        }
        out
    }
}

/// One DTK ADPCM sample (Dolphin StreamADPCM).
fn adp_sample(bits: u8, q: u8, h1: &mut i32, h2: &mut i32) -> i16 {
    let hist = match q >> 4 {
        1 => *h1 * 0x3C,
        2 => *h1 * 0x73 - *h2 * 0x34,
        3 => *h1 * 0x62 - *h2 * 0x37,
        _ => 0,
    };
    let hist = ((hist + 0x20) >> 6).clamp(-0x20_0000, 0x1F_FFFF);
    let cur = ((((bits as u16) << 12) as i16 as i32 >> (q & 0xF)) << 6) + hist;
    *h2 = *h1;
    *h1 = cur;
    (cur >> 6).clamp(-32768, 32767) as i16
}

// --- Drive commands -----------------------------------------------------------

/// Prepare a track at absolute disc offset `start`, `len` bytes. Starts the
/// stream if none is running, else becomes the track that follows.
pub fn prepare(start: u64, len: u64) {
    with(|s| {
        s.next_start = start;
        s.next_end = start + len;
        s.stop_at_end = false;
        if !s.streaming {
            s.cur_start = start;
            s.cur_end = start + len;
            s.pos = start;
            s.hist = [0; 4];
            s.decoded.clear();
            s.phase = 0.0;
            s.streaming = true;
        }
        log::info!(
            "[dtk] stream 0x{start:08X} len 0x{len:X} (pos 0x{:X}, cr 0x{:X})",
            s.pos,
            s.cr
        );
    });
}

pub fn cancel() {
    log::debug!("[dtk] cancel");
    with(|s| {
        s.streaming = false;
        s.decoded.clear();
    });
}

pub fn stop_at_end() {
    with(|s| s.stop_at_end = true);
}

/// DVD "request audio status" values: play address and start (in 4-byte
/// units, as the drive reports them), length, and whether a stream is active.
pub fn play_addr() -> u32 {
    with(|s| {
        let a = if s.streaming { (s.pos >> 2) as u32 } else { 0 };
        log::debug!(
            "[dtk] play addr 0x{a:08X} (streaming {}, cr 0x{:X}, vr 0x{:X}, buffered {})",
            s.streaming,
            s.cr,
            s.vr,
            s.decoded.len()
        );
        a
    })
}
pub fn start_addr() -> u32 {
    with(|s| (s.cur_start >> 2) as u32)
}
pub fn length() -> u32 {
    with(|s| (s.cur_end - s.cur_start) as u32)
}

// --- AI registers -------------------------------------------------------------

pub fn read(addr: u32) -> Option<u32> {
    with(|s| match addr {
        AICR => Some(s.cr),
        AIVR => Some(s.vr),
        AISCNT => Some(s.scnt()),
        AIIT => Some(s.it),
        _ => None,
    })
}

pub fn write(mem: &mut MemoryManager, addr: u32, value: u32) {
    let stored = with(|s| match addr {
        AICR => {
            let old = s.cr;
            // AIINT is write-1-to-clear; SCRESET resets the counter and self-clears.
            let mut cr = (value & !(CR_AIINT | CR_SCRESET)) | (old & CR_AIINT);
            if value & CR_AIINT != 0 {
                cr &= !CR_AIINT;
                s.irq_sent = false;
            }
            if (old ^ cr) & (CR_PSTAT | CR_AISFR) != 0 {
                s.scnt_base = s.scnt();
                s.cr = cr;
                s.clock = (cr & CR_PSTAT != 0).then(Instant::now);
            }
            s.cr = cr;
            if value & CR_SCRESET != 0 {
                s.scnt_base = 0;
                s.irq_sent = false;
                s.rebase();
            }
            Some(s.cr)
        }
        AIVR => {
            s.vr = value;
            None
        }
        AIIT => {
            s.it = value;
            s.irq_sent = false;
            None
        }
        _ => None,
    });
    if let Some(v) = stored {
        let hook = mem.mmio_write.take();
        let _ = mem.write_u32(addr, v);
        mem.mmio_write = hook;
    }
}

/// Per retrace: raise the sample-counter interrupt when due; with no other
/// audio source running, play the stream on its own clock.
pub fn pump(mem: &mut MemoryManager, other_audio: bool) {
    let fire = with(|s| {
        let armed = s.cr & CR_AIINTVLD == 0 && s.cr & CR_PSTAT != 0 && !s.irq_sent;
        if armed && s.scnt() >= s.it {
            s.irq_sent = true;
            s.cr |= CR_AIINT;
            s.cr & CR_AIINTMSK != 0
        } else {
            false
        }
    });
    if fire {
        let cr = with(|s| s.cr);
        let hook = mem.mmio_write.take();
        let _ = mem.write_u32(AICR, cr);
        mem.mmio_write = hook;
        crate::irq::raise_os(INT_AI, None);
    }
    if other_audio {
        with(|s| s.solo = None);
        return;
    }
    let out_rate = gcrecomp_ax::SAMPLE_RATE;
    let pcm = with(|s| {
        if !s.playing() {
            s.solo = None;
            return None;
        }
        let (t0, sent) = s.solo.get_or_insert((Instant::now(), 0));
        let due = (t0.elapsed().as_secs_f64() * out_rate as f64) as u64;
        let n = due.saturating_sub(*sent).min(out_rate as u64 / 5);
        *sent += n;
        (n > 0).then(|| s.take(n as usize, out_rate))
    });
    let Some(pcm) = pcm else { return };
    let mut v = Vec::with_capacity(pcm.len() * 2);
    for (l, r) in pcm {
        v.push(l.clamp(-32768, 32767) as i16);
        v.push(r.clamp(-32768, 32767) as i16);
    }
    crate::sdl::play_audio(v);
}

/// Mix the stream into interleaved stereo PCM from AX / AI DMA.
pub fn mix_into(pcm: &mut [i16]) {
    let add = with(|s| s.playing().then(|| s.take(pcm.len() / 2, gcrecomp_ax::SAMPLE_RATE)));
    let Some(add) = add else { return };
    for (f, (l, r)) in pcm.chunks_exact_mut(2).zip(add) {
        f[0] = (f[0] as i32 + l).clamp(-32768, 32767) as i16;
        f[1] = (f[1] as i32 + r).clamp(-32768, 32767) as i16;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adpcm_predictor_zero_is_plain_scaled_nibble() {
        let (mut a, mut b) = (0, 0);
        // q = 0x00: no prediction, shift 0 -> nibble 1 = 0x1000.
        assert_eq!(adp_sample(1, 0x00, &mut a, &mut b), 0x1000);
        // Negative nibble (0xF = -1) with shift 4.
        let (mut a, mut b) = (0, 0);
        assert_eq!(adp_sample(0xF, 0x04, &mut a, &mut b), -0x100);
    }

    #[test]
    fn counter_interrupt_bits() {
        let mut s = Stream::default();
        s.cr = CR_PSTAT | CR_AISFR;
        s.scnt_base = 100;
        assert_eq!(s.rate(), 48_000);
        assert!(s.scnt() >= 100);
    }
}
