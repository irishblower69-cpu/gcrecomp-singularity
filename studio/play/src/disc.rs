//! Disc access: stands in for the apploader (disc header, bi2 and FST in RAM)
//! and serves the SDK's DVD functions straight from the disc image.
//!
//! The recompiled DVD file-system code (DVDOpen, path lookup, DVDReadDir...)
//! runs as-is on the FST we place in RAM; only drive-level operations are
//! replaced. Reads complete at once; async callbacks run at the next interrupt
//! point. Disc images are read through `image` (ISO/GCM directly, compressed
//! formats such as RVZ/WIA/CISO/GCZ through nod).

use gcrecomp_core::runtime::context::CpuContext;
use gcrecomp_core::runtime::memory::MemoryManager;
use std::sync::Mutex;

static DISC: Mutex<Option<crate::image::DiscImage>> = Mutex::new(None);
/// (game ID "GALE01", title) from the disc header.
static HEADER: Mutex<Option<(String, String)>> = Mutex::new(None);

// DVDCommandBlock field offsets (SDK dvd.h).
const CB_STATE: u32 = 0x0C;
const CB_OFFSET: u32 = 0x10;
const CB_LENGTH: u32 = 0x14;
const CB_ADDR: u32 = 0x18;
const CB_TRANSFERRED: u32 = 0x20;
const CB_CALLBACK: u32 = 0x28;
// DVDFileInfo extends the command block.
const FI_START: u32 = 0x30;
const FI_CALLBACK: u32 = 0x38;

const STATE_END: u32 = 0;
const STATE_BUSY: u32 = 1;
const STATE_CANCELED: u32 = 10;

fn read_disc(offset: u64, len: usize) -> Option<Vec<u8>> {
    let mut g = DISC.lock().unwrap_or_else(|e| e.into_inner());
    g.as_mut()?.read(offset, len)
}

fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

/// Six-character game ID of the mounted disc (e.g. "GALE01").
pub fn game_id() -> Option<String> {
    HEADER.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|h| h.0.clone())
}

/// Game title from the disc header.
pub fn title() -> Option<String> {
    HEADER.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|h| h.1.clone())
}

/// Read just the header of a disc image: (game ID, title).
pub fn peek(path: &str) -> Option<(String, String)> {
    let mut img = crate::image::DiscImage::open(path).ok()?;
    let h = img.read(0, 0x400)?;
    Some(parse_header(&h))
}

fn parse_header(h: &[u8]) -> (String, String) {
    let id: String = h[..6].iter().map(|&b| if b.is_ascii_graphic() { b as char } else { '_' }).collect();
    let t = &h[0x20..0x400];
    let n = t.iter().position(|&b| b == 0).unwrap_or(t.len());
    // Titles are ASCII or Shift-JIS; keep what reads as text.
    let title = String::from_utf8_lossy(&t[..n]).trim().to_string();
    (id, title)
}

/// PAL discs (region letter in the game ID) run their video at 50 Hz.
fn is_pal(id: &str) -> bool {
    matches!(id.as_bytes().get(3), Some(b'P' | b'D' | b'F' | b'S' | b'I' | b'X' | b'Y' | b'U' | b'H' | b'R'))
}

/// Open the disc image and do the apploader's memory setup. Returns false if
/// there is no usable disc.
/// Path of the mounted disc image.
pub fn path() -> Option<String> {
    PATH.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

static PATH: Mutex<Option<String>> = Mutex::new(None);

pub fn mount(path: &str, mem: &mut MemoryManager) -> bool {
    *PATH.lock().unwrap_or_else(|e| e.into_inner()) = Some(path.to_string());
    match crate::image::DiscImage::open(path) {
        Ok(img) => *DISC.lock().unwrap_or_else(|e| e.into_inner()) = Some(img),
        Err(e) => {
            log::error!("Can't open disc image {path}: {e}");
            return false;
        }
    }
    let Some(header) = read_disc(0, 0x440) else {
        log::error!("Disc image too small");
        return false;
    };
    let (id, title) = parse_header(&header);
    crate::vi::set_pal(is_pal(&id));
    *HEADER.lock().unwrap_or_else(|e| e.into_inner()) = Some((id.clone(), title.clone()));
    let (fst_off, fst_size, fst_max) = (be32(&header, 0x424), be32(&header, 0x428), be32(&header, 0x42C));
    let Some(fst) = read_disc(fst_off as u64, fst_size as usize) else {
        log::error!("Can't read FST");
        return false;
    };
    let bi2 = read_disc(0x440, 0x2000).unwrap_or_default();

    // Disc ID / header at the start of low memory, boot magic, and the FST + bi2
    // at the top of MEM1 with the arena ending below them (as the apploader does).
    let _ = mem.write_bytes(0x8000_0000, &header[..0x20]);
    let _ = mem.write_u32(0x8000_0020, 0x0D15_EA5E);
    let _ = mem.write_u32(0x8000_0024, 1);
    let fst_addr = (0x8180_0000 - fst_max.max(fst_size)) & !0x1F;
    let bi2_addr = (fst_addr - bi2.len() as u32) & !0x1F;
    let _ = mem.write_bytes(fst_addr, &fst);
    let _ = mem.write_bytes(bi2_addr, &bi2);
    let _ = mem.write_u32(0x8000_0034, fst_addr);
    let _ = mem.write_u32(0x8000_0038, fst_addr);
    let _ = mem.write_u32(0x8000_003C, fst_max);
    let _ = mem.write_u32(0x8000_00F4, bi2_addr);
    // Video mode the IPL leaves for the game: NTSC = 0, PAL = 1.
    let _ = mem.write_u32(0x8000_00CC, if is_pal(&id) { 1 } else { 0 });
    // The IPL also leaves the video interface running in that format: display
    // config (VI DCR) enabled, format in bits 8-9. VIInit only resets VI to
    // NTSC when it finds VI off, and that NTSC overwrites 0x800000CC, so a PAL
    // game then panics in VIConfigure ("Tried to change mode ... forbidden").
    let _ = mem.write_u16(0xCC00_2002, if is_pal(&id) { 0x0101 } else { 0x0001 });
    // Console type in the boot info: retail.
    let _ = mem.write_u32(0x8000_002C, 0x0000_0003);
    log::info!(
        "Disc {id} \"{title}\" mounted: FST {} entries at 0x{fst_addr:08X}",
        be32(&fst, 8)
    );
    true
}

/// Copy `len` bytes at absolute disc offset `off` into RAM. Returns bytes read.
fn dma(mem: &mut MemoryManager, addr: u32, len: u32, off: u32) -> u32 {
    match read_disc(off as u64, len as usize) {
        Some(data) => {
            let _ = mem.write_bytes(addr, &data);
            len
        }
        None => {
            log::warn!("DVD read past end: off=0x{off:08X} len=0x{len:X}");
            0
        }
    }
}

fn r32(mem: &MemoryManager, a: u32) -> u32 {
    mem.read_u32(a).unwrap_or(0)
}

fn mark_done(mem: &mut MemoryManager, _result: u32, block: u32) {
    let _ = mem.write_u32(block + CB_STATE, STATE_END);
}

fn complete(cb: u32, result: u32, block: u32) {
    crate::irq::raise(crate::irq::Pending {
        callback: cb,
        r3: result,
        r4: block,
        before: Some(mark_done),
    });
}

/// Shared tail of the async reads: do the transfer now, report later.
fn read_async(mem: &mut MemoryManager, block: u32, addr: u32, len: u32, abs: u32, cb: u32) {
    log::debug!("DVD async read disc 0x{abs:08X} len 0x{len:X} -> 0x{addr:08X} cb 0x{cb:08X}");
    let _ = mem.write_u32(block + CB_STATE, STATE_BUSY);
    let _ = mem.write_u32(block + CB_ADDR, addr);
    let _ = mem.write_u32(block + CB_LENGTH, len);
    let _ = mem.write_u32(block + CB_OFFSET, abs);
    let n = dma(mem, addr, len, abs);
    let _ = mem.write_u32(block + CB_TRANSFERRED, n);
    // A read that continues where the last one ended needs no seek.
    let sequential = LAST_END.swap(abs.wrapping_add(len), std::sync::atomic::Ordering::Relaxed) == abs;
    let result = if n == len { n } else { u32::MAX }; // -1 = DVD_RESULT_FATAL_ERROR
    // Report completion after a drive-like delay (seek + transfer). Audio
    // engines stream from disc and set up loops between a read's start and
    // its end; an instant completion lands both in one audio frame, and
    // streamed music stops after its first buffer.
    crate::irq::raise_after(
        crate::irq::Pending {
            callback: cb,
            r3: result,
            r4: block,
            before: Some(mark_done),
        },
        read_delay(len, sequential),
    );
}

/// Disc offset just past the last read (for the seek time).
static LAST_END: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);

/// Seek ~5.5 ms (not for a sequential read) plus transfer at ~16 MB/s
/// (`GCRECOMP_FAST_DVD=1`: none).
fn read_delay(len: u32, sequential: bool) -> std::time::Duration {
    static FAST: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *FAST.get_or_init(|| std::env::var("GCRECOMP_FAST_DVD").is_ok()) {
        return std::time::Duration::ZERO;
    }
    let seek = if sequential { 0 } else { 5_500 };
    std::time::Duration::from_micros(seek + 250 + len as u64 / 16)
}

/// BOOL DVDReadAsyncPrio(DVDFileInfo*, void* addr, s32 len, s32 offset, DVDCallback, s32 prio)
pub fn dvd_read_async_prio(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let (fi, addr, len, off, cb) = (ctx.gpr[3], ctx.gpr[4], ctx.gpr[5], ctx.gpr[6], ctx.gpr[7]);
    let start = r32(mem, fi + FI_START);
    let _ = mem.write_u32(fi + FI_CALLBACK, cb);
    read_async(mem, fi, addr, len, start.wrapping_add(off), cb);
    ctx.gpr[3] = 1;
    true
}

/// BOOL DVDReadAbsAsyncPrio(DVDCommandBlock*, void* addr, s32 len, s32 offset, DVDCBCallback, s32)
/// (also DVDReadAbsAsyncForBS, same arguments without the priority).
pub fn dvd_read_abs_async_prio(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let (block, addr, len, off, cb) = (ctx.gpr[3], ctx.gpr[4], ctx.gpr[5], ctx.gpr[6], ctx.gpr[7]);
    let _ = mem.write_u32(block + CB_CALLBACK, cb);
    read_async(mem, block, addr, len, off, cb);
    ctx.gpr[3] = 1;
    true
}

/// s32 DVDReadPrio(DVDFileInfo*, void* addr, s32 len, s32 offset, s32 prio): synchronous.
pub fn dvd_read_prio(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let (fi, addr, len, off) = (ctx.gpr[3], ctx.gpr[4], ctx.gpr[5], ctx.gpr[6]);
    let start = r32(mem, fi + FI_START);
    let n = dma(mem, addr, len, start.wrapping_add(off));
    let _ = mem.write_u32(fi + CB_STATE, STATE_END);
    let _ = mem.write_u32(fi + CB_TRANSFERRED, n);
    ctx.gpr[3] = if n == len { n } else { u32::MAX };
    true
}

/// BOOL DVDSeekAsyncPrio(DVDFileInfo*, s32 offset, DVDCallback, s32 prio)
fn dvd_seek_async_prio(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let (fi, cb) = (ctx.gpr[3], ctx.gpr[5]);
    let _ = mem.write_u32(fi + CB_STATE, STATE_BUSY);
    complete(cb, 0, fi);
    ctx.gpr[3] = 1;
    true
}

/// s32 DVDSeekPrio(DVDFileInfo*, s32 offset, s32 prio)
fn dvd_seek_prio(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    ctx.gpr[3] = 0;
    true
}

/// BOOL DVDReadDiskID(DVDCommandBlock*, DVDDiskID* id, DVDCBCallback)
fn dvd_read_disk_id(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let (block, id, cb) = (ctx.gpr[3], ctx.gpr[4], ctx.gpr[5]);
    let n = dma(mem, id, 0x20, 0);
    complete(cb, n, block);
    ctx.gpr[3] = 1;
    true
}

/// BOOL DVDInquiryAsync(DVDCommandBlock*, DVDDriveInfo* info, DVDCBCallback)
fn dvd_inquiry_async(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let (block, info, cb) = (ctx.gpr[3], ctx.gpr[4], ctx.gpr[5]);
    for o in (0..0x20).step_by(4) {
        let _ = mem.write_u32(info + o, 0);
    }
    let _ = mem.write_u16(info + 2, 0x0003); // device code: retail drive
    complete(cb, 0x20, block);
    ctx.gpr[3] = 1;
    true
}

/// Raw disc bytes (audio streaming reads the disc directly).
pub fn read_raw(offset: u64, len: usize) -> Option<Vec<u8>> {
    read_disc(offset, len)
}

/// Finish a drive command after a short drive latency. Callers that re-issue
/// a command from its own callback (DTK polls the play address) would spin
/// forever if completions were instant.
fn complete_stream(mem: &mut MemoryManager, block: u32, cb: u32, result: u32) {
    let _ = mem.write_u32(block + CB_STATE, STATE_BUSY);
    let _ = mem.write_u32(block + CB_TRANSFERRED, result);
    crate::irq::raise_after(
        crate::irq::Pending {
            callback: cb,
            r3: result,
            r4: block,
            before: Some(mark_done),
        },
        std::time::Duration::from_millis(1),
    );
}

/// BOOL DVDPrepareStreamAsync(DVDFileInfo*, u32 length, u32 offset, DVDCallback)
/// (length 0 = to the end of the file).
fn dvd_prepare_stream_async(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let (fi, len, off, cb) = (ctx.gpr[3], ctx.gpr[4], ctx.gpr[5], ctx.gpr[6]);
    let start = r32(mem, fi + FI_START).wrapping_add(off);
    let len = if len == 0 { r32(mem, fi + FI_START + 4).saturating_sub(off) } else { len };
    crate::dtk::prepare(start as u64, len as u64);
    let _ = mem.write_u32(fi + FI_CALLBACK, cb);
    complete_stream(mem, fi, cb, 0);
    ctx.gpr[3] = 1;
    true
}

/// BOOL DVDPrepareStreamAbsAsync(DVDCommandBlock*, u32 length, u32 offset, DVDCBCallback)
fn dvd_prepare_stream_abs_async(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let (block, len, off, cb) = (ctx.gpr[3], ctx.gpr[4], ctx.gpr[5], ctx.gpr[6]);
    crate::dtk::prepare(off as u64, len as u64);
    complete_stream(mem, block, cb, 0);
    ctx.gpr[3] = 1;
    true
}

/// The (block, callback) stream commands; `run` does the work and gives the result.
fn stream_cmd(ctx: &mut CpuContext, mem: &mut MemoryManager, run: fn() -> u32) -> bool {
    let (block, cb) = (ctx.gpr[3], ctx.gpr[4]);
    let r = run();
    complete_stream(mem, block, cb, r);
    ctx.gpr[3] = 1;
    true
}

fn cancel_now() -> u32 {
    crate::dtk::cancel();
    0
}
fn stop_end() -> u32 {
    crate::dtk::stop_at_end();
    0
}
fn zero() -> u32 {
    0
}

fn dvd_cancel_stream_async(c: &mut CpuContext, m: &mut MemoryManager) -> bool {
    stream_cmd(c, m, cancel_now)
}
fn dvd_stop_stream_at_end_async(c: &mut CpuContext, m: &mut MemoryManager) -> bool {
    stream_cmd(c, m, stop_end)
}
fn dvd_get_stream_error_status_async(c: &mut CpuContext, m: &mut MemoryManager) -> bool {
    stream_cmd(c, m, zero)
}
fn dvd_get_stream_play_addr_async(c: &mut CpuContext, m: &mut MemoryManager) -> bool {
    stream_cmd(c, m, crate::dtk::play_addr)
}
fn dvd_get_stream_start_addr_async(c: &mut CpuContext, m: &mut MemoryManager) -> bool {
    stream_cmd(c, m, crate::dtk::start_addr)
}
fn dvd_get_stream_length_async(c: &mut CpuContext, m: &mut MemoryManager) -> bool {
    stream_cmd(c, m, crate::dtk::length)
}

/// BOOL DVDChangeDiskAsync(DVDCommandBlock*, DVDDiskID*, DVDCBCallback): one disc.
fn dvd_change_disk_async(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let (block, cb) = (ctx.gpr[3], ctx.gpr[5]);
    complete_stream(mem, block, cb, 0);
    ctx.gpr[3] = 1;
    true
}

// Synchronous forms: s32 F(DVDCommandBlock*).
fn dvd_cancel_stream(ctx: &mut CpuContext, _m: &mut MemoryManager) -> bool {
    ctx.gpr[3] = cancel_now();
    true
}
fn dvd_stop_stream_at_end(ctx: &mut CpuContext, _m: &mut MemoryManager) -> bool {
    ctx.gpr[3] = stop_end();
    true
}
fn dvd_get_stream_error_status(ctx: &mut CpuContext, _m: &mut MemoryManager) -> bool {
    ctx.gpr[3] = 0;
    true
}
fn dvd_get_stream_play_addr(ctx: &mut CpuContext, _m: &mut MemoryManager) -> bool {
    ctx.gpr[3] = crate::dtk::play_addr();
    true
}
fn dvd_get_stream_start_addr(ctx: &mut CpuContext, _m: &mut MemoryManager) -> bool {
    ctx.gpr[3] = crate::dtk::start_addr();
    true
}
fn dvd_get_stream_length(ctx: &mut CpuContext, _m: &mut MemoryManager) -> bool {
    ctx.gpr[3] = crate::dtk::length();
    true
}

/// s32 DVDCancel(DVDCommandBlock*): everything is already finished.
fn dvd_cancel(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    deliver_callbacks(ctx, mem);
    ctx.gpr[3] = 0;
    true
}

/// BOOL DVDCancelAsync(DVDCommandBlock*, DVDCBCallback)
fn dvd_cancel_async(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let (block, cb) = (ctx.gpr[3], ctx.gpr[4]);
    if r32(mem, block + CB_STATE) == STATE_BUSY {
        let _ = mem.write_u32(block + CB_STATE, STATE_CANCELED);
    }
    if cb != 0 {
        crate::irq::raise(crate::irq::Pending {
            callback: cb,
            r3: 0,
            r4: block,
            before: None,
        });
    }
    ctx.gpr[3] = 1;
    true
}

/// Deliver pending completions.
pub fn deliver_callbacks(ctx: &mut CpuContext, mem: &mut MemoryManager) {
    crate::irq::deliver(ctx, mem);
}

/// s32 DVDGetCommandBlockStatus(const DVDCommandBlock*): report the state.
///
/// Games wait for a read by calling this in a loop (Gauntlet's sDvdReadSync).
/// Each call is an interrupt point: timers, VI, audio and GX are serviced and
/// a higher-priority thread an interrupt woke (the audio thread) runs, as on
/// hardware where interrupts preempt the spinning thread. Without that the
/// spinning thread starved everything else for the whole load. A long spin
/// on a busy block sleeps until the read is due instead of burning a core.
pub fn dvd_get_command_block_status(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
    static SPIN: AtomicU32 = AtomicU32::new(0);
    static SPIN_BLOCK: AtomicU32 = AtomicU32::new(0);
    let block = ctx.gpr[3];
    let lr = ctx.lr;
    crate::irq::interrupt_point(ctx, mem);
    // The thread may have been switched out and back: reload our arguments.
    ctx.lr = lr;
    let state = r32(mem, block + CB_STATE);
    if state == STATE_BUSY {
        let n = if SPIN_BLOCK.swap(block, Relaxed) == block { SPIN.fetch_add(1, Relaxed) + 1 } else {
            SPIN.store(0, Relaxed);
            0
        };
        if n >= 200 {
            if let Some(due) = crate::irq::next_due() {
                let wait = due.saturating_duration_since(std::time::Instant::now());
                std::thread::sleep(wait.min(std::time::Duration::from_millis(1)));
            }
        }
    } else {
        SPIN.store(0, Relaxed);
    }
    ctx.gpr[3] = state;
    true
}

/// s32 DVDGetDriveStatus(void): the drive is always idle.
pub fn dvd_get_drive_status(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let lr = ctx.lr;
    crate::irq::interrupt_point(ctx, mem);
    ctx.lr = lr;
    ctx.gpr[3] = 0;
    true
}

/// BOOL DVDCheckDisk(void): the disc is always present.
pub fn dvd_check_disk(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    ctx.gpr[3] = 1;
    true
}

fn nop_true(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    ctx.gpr[3] = 1;
    true
}

pub fn install(h: &mut std::collections::HashMap<&'static str, gcrecomp_core::runtime::hle::HookFn>) {
    h.insert("DVDReadAsyncPrio", dvd_read_async_prio);
    h.insert("DVDReadAbsAsyncPrio", dvd_read_abs_async_prio);
    h.insert("DVDReadAbsAsyncForBS", dvd_read_abs_async_prio);
    h.insert("DVDReadPrio", dvd_read_prio);
    h.insert("DVDSeekAsyncPrio", dvd_seek_async_prio);
    h.insert("DVDSeekPrio", dvd_seek_prio);
    h.insert("DVDReadDiskID", dvd_read_disk_id);
    h.insert("DVDInquiryAsync", dvd_inquiry_async);
    h.insert("DVDCancel", dvd_cancel);
    h.insert("DVDCancelAsync", dvd_cancel_async);
    h.insert("DVDGetCommandBlockStatus", dvd_get_command_block_status);
    h.insert("DVDGetDriveStatus", dvd_get_drive_status);
    h.insert("DVDCheckDisk", dvd_check_disk);
    h.insert("DVDResume", nop_true);
    h.insert("DVDPrepareStreamAsync", dvd_prepare_stream_async);
    h.insert("DVDPrepareStreamAbsAsync", dvd_prepare_stream_abs_async);
    h.insert("DVDCancelStreamAsync", dvd_cancel_stream_async);
    h.insert("DVDStopStreamAtEndAsync", dvd_stop_stream_at_end_async);
    h.insert("DVDGetStreamErrorStatusAsync", dvd_get_stream_error_status_async);
    h.insert("DVDGetStreamPlayAddrAsync", dvd_get_stream_play_addr_async);
    h.insert("DVDGetStreamStartAddrAsync", dvd_get_stream_start_addr_async);
    h.insert("DVDGetStreamLengthAsync", dvd_get_stream_length_async);
    h.insert("DVDChangeDiskAsync", dvd_change_disk_async);
    h.insert("DVDCancelStream", dvd_cancel_stream);
    h.insert("DVDStopStreamAtEnd", dvd_stop_stream_at_end);
    h.insert("DVDGetStreamErrorStatus", dvd_get_stream_error_status);
    h.insert("DVDGetStreamPlayAddr", dvd_get_stream_play_addr);
    h.insert("DVDGetStreamStartAddr", dvd_get_stream_start_addr);
    h.insert("DVDGetStreamLength", dvd_get_stream_length);
}
