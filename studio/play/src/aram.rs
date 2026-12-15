//! ARAM (16 MB audio RAM) and its DMA engine. Transfers complete instantly on the
//! host; completion callbacks go through the deferred-interrupt queue.

use crate::irq::{self, Pending};
use gcrecomp_core::runtime::context::CpuContext;
use gcrecomp_core::runtime::memory::MemoryManager;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

const ARAM_SIZE: usize = 16 << 20;
static ARAM: Mutex<Vec<u8>> = Mutex::new(Vec::new());
/// Callback registered with ARRegisterDMACallback (the ARQ ISR, usually).
static AR_CALLBACK: AtomicU32 = AtomicU32::new(0);

// SDK ar.h: ARAM_DIR_MRAM_TO_ARAM = 0, ARAM_DIR_ARAM_TO_MRAM = 1.
const MRAM_TO_ARAM: u32 = 0;

pub fn transfer(mem: &mut MemoryManager, dir: u32, mram: u32, aram_addr: u32, len: u32) {
    let mut aram = ARAM.lock().unwrap_or_else(|e| e.into_inner());
    if aram.is_empty() {
        aram.resize(ARAM_SIZE, 0);
    }
    let a = (aram_addr as usize) & (ARAM_SIZE - 1);
    let n = (len as usize).min(ARAM_SIZE - a);
    if dir == MRAM_TO_ARAM {
        if let Ok(src) = mem.read_bytes(mram, n) {
            aram[a..a + n].copy_from_slice(&src);
        }
    } else {
        let _ = mem.write_bytes(mram, &aram[a..a + n]);
    }
}

/// void ARStartDMA(u32 type, u32 mainmem, u32 aram, u32 length)
pub fn ar_start_dma(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let (dir, mram, aram_addr, len) = (ctx.gpr[3], ctx.gpr[4], ctx.gpr[5], ctx.gpr[6]);
    transfer(mem, dir, mram, aram_addr, len);
    let cb = AR_CALLBACK.load(Ordering::Relaxed);
    if cb != 0 {
        irq::raise(Pending {
            callback: cb,
            r3: 0,
            r4: 0,
            before: None,
        });
    }
    true
}

/// ARCallback ARRegisterDMACallback(ARCallback): remember it, let the SDK store it too.
pub fn ar_register_dma_callback(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    AR_CALLBACK.store(ctx.gpr[3], Ordering::Relaxed);
    false
}

/// void ARQPostRequest(ARQRequest*, u32 owner, u32 type, u32 prio, u32 src, u32 dst,
///                     u32 length, ARQCallback). Done immediately; callback(request) later.
pub fn arq_post_request(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let (req, dir, src, dst, len, cb) =
        (ctx.gpr[3], ctx.gpr[5], ctx.gpr[7], ctx.gpr[8], ctx.gpr[9], ctx.gpr[10]);
    // Fill the request block the way the SDK does, for code that inspects it.
    for (off, v) in [(0x04, ctx.gpr[4]), (0x08, dir), (0x0C, ctx.gpr[6]), (0x10, src)] {
        let _ = mem.write_u32(req + off, v);
    }
    for (off, v) in [(0x14, dst), (0x18, len), (0x1C, cb)] {
        let _ = mem.write_u32(req + off, v);
    }
    if dir == MRAM_TO_ARAM {
        transfer(mem, dir, src, dst, len);
    } else {
        transfer(mem, dir, dst, src, len);
    }
    if cb != 0 {
        irq::raise(Pending {
            callback: cb,
            r3: req,
            r4: 0,
            before: None,
        });
    }
    true
}

/// u32 ARGetSize(): 16 MB (the SDK's size probe can't tell on emulated ARAM).
pub fn ar_get_size(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    ctx.gpr[3] = ARAM_SIZE as u32;
    true
}

/// Run `f` with read access to ARAM (e.g. for the audio mixer).
pub fn with_aram<R>(f: impl FnOnce(&[u8]) -> R) -> R {
    let mut aram = ARAM.lock().unwrap_or_else(|e| e.into_inner());
    if aram.is_empty() {
        aram.resize(ARAM_SIZE, 0);
    }
    f(&aram)
}
