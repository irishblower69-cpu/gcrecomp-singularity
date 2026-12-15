//! Disc access: stands in for the apploader (disc header, bi2 and FST in RAM)
//! and serves the SDK's DVD read functions straight from the ISO file.
//!
//! The recompiled DVD file-system code (DVDOpen, path lookup) runs as-is on the
//! FST we place in RAM; only the drive-level reads are replaced.

use gcrecomp_core::runtime::context::CpuContext;
use gcrecomp_core::runtime::memory::MemoryManager;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Mutex;

static ISO: Mutex<Option<File>> = Mutex::new(None);

// DVDCommandBlock field offsets (SDK dvd.h).
const CB_STATE: u32 = 0x0C;
const CB_OFFSET: u32 = 0x10;
const CB_LENGTH: u32 = 0x14;
const CB_ADDR: u32 = 0x18;
const CB_TRANSFERRED: u32 = 0x20;
const CB_CALLBACK: u32 = 0x28;
// DVDFileInfo extends the command block.
const FI_START: u32 = 0x30;
const FI_LENGTH: u32 = 0x34;
const FI_CALLBACK: u32 = 0x38;

const STATE_END: u32 = 0;
const STATE_BUSY: u32 = 1;

fn read_iso(offset: u64, len: usize) -> Option<Vec<u8>> {
    let mut g = ISO.lock().unwrap_or_else(|e| e.into_inner());
    let f = g.as_mut()?;
    let mut buf = vec![0u8; len];
    f.seek(SeekFrom::Start(offset)).ok()?;
    f.read_exact(&mut buf).ok()?;
    Some(buf)
}

fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

/// Open the ISO and do the apploader's memory setup. Returns false if no ISO.
pub fn mount(path: &str, mem: &mut MemoryManager) -> bool {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) => {
            log::error!("Can't open ISO {path}: {e}");
            return false;
        }
    };
    *ISO.lock().unwrap() = Some(file);
    let Some(header) = read_iso(0, 0x440) else {
        log::error!("ISO too small");
        return false;
    };
    let (fst_off, fst_size, fst_max) = (be32(&header, 0x424), be32(&header, 0x428), be32(&header, 0x42C));
    let Some(fst) = read_iso(fst_off as u64, fst_size as usize) else {
        log::error!("Can't read FST");
        return false;
    };
    let bi2 = read_iso(0x440, 0x2000).unwrap_or_default();

    // Disc ID / header at the start of low memory, boot magic, and the FST + bi2
    // at the top of MEM1 with the arena ending below them (as the apploader does).
    let _ = mem.write_bytes(0x8000_0000, &header[..0x20]);
    let _ = mem.write_u32(0x8000_0020, 0x0D15_EA5E);
    let _ = mem.write_u32(0x8000_0024, 1);
    let fst_addr = (0x8180_0000 - fst_max.max(fst_size)) & !0x1F;
    let bi2_addr = (fst_addr - bi2.len() as u32) & !0x1F;
    let _ = mem.write_bytes(fst_addr, &fst);
    let _ = mem.write_bytes(bi2_addr, &bi2);
    // Arena hi = FST start; Dolphin's real boot reports "Arena : ... - 0x817ee780".
    let _ = mem.write_u32(0x8000_0034, fst_addr);
    let _ = mem.write_u32(0x8000_0038, fst_addr);
    let _ = mem.write_u32(0x8000_003C, fst_max);
    let _ = mem.write_u32(0x8000_00F4, bi2_addr);
    log::info!(
        "Disc {} mounted: FST {} entries at 0x{fst_addr:08X}",
        String::from_utf8_lossy(&header[..6]),
        be32(&fst, 8)
    );
    true
}

/// Copy `len` bytes at absolute disc offset `off` into RAM. Returns bytes read.
fn dma(mem: &mut MemoryManager, addr: u32, len: u32, off: u32) -> u32 {
    match read_iso(off as u64, len as usize) {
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

/// Deliver pending completions (kept as the name the hooks call).
pub fn deliver_callbacks(ctx: &mut CpuContext, mem: &mut MemoryManager) {
    crate::irq::deliver(ctx, mem);
}

fn mark_done(mem: &mut MemoryManager, _result: u32, block: u32) {
    let _ = mem.write_u32(block + CB_STATE, STATE_END);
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
    let result = if n == len { n } else { u32::MAX }; // -1 = DVD_RESULT_FATAL_ERROR
    crate::irq::raise(crate::irq::Pending {
        callback: cb,
        r3: result,
        r4: block,
        before: Some(mark_done),
    });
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
    ctx.gpr[3] = if n == len { n } else { u32::MAX };
    true
}

/// s32 DVDGetCommandBlockStatus(const DVDCommandBlock*): deliver, then report.
pub fn dvd_get_command_block_status(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let block = ctx.gpr[3];
    deliver_callbacks(ctx, mem);
    ctx.gpr[3] = r32(mem, block + CB_STATE);
    true
}

/// s32 DVDGetDriveStatus(void): the drive is always idle.
pub fn dvd_get_drive_status(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    deliver_callbacks(ctx, mem);
    ctx.gpr[3] = 0;
    true
}

/// BOOL DVDCheckDisk(void): the disc is always present.
pub fn dvd_check_disk(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    ctx.gpr[3] = 1;
    true
}

/// DVDFileInfo length accessor is a macro; nothing else needs FI_LENGTH yet.
#[allow(dead_code)]
pub fn file_length(mem: &MemoryManager, fi: u32) -> u32 {
    r32(mem, fi + FI_LENGTH)
}
