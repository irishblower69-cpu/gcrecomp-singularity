//! Hardware-register side effects the recompiled SDK polls for. Installed as
//! `MemoryManager::mmio_write`; runs after the value is stored.

use gcrecomp_core::runtime::memory::MemoryManager;

/// EXI channels (YAGCD ch.5): base 0xCC006800, 0x14 bytes each. CR at +0x0C has
/// TSTART in bit 0; CSR at +0x00 has TCINT (transfer complete) in bit 3.
const EXI_BASE: u32 = 0xCC00_6800;
const EXI_STRIDE: u32 = 0x14;

/// Store without re-entering the write hook.
fn poke_u32(mem: &mut MemoryManager, addr: u32, v: u32) {
    let hook = mem.mmio_write.take();
    let _ = mem.write_u32(addr, v);
    mem.mmio_write = hook;
}

pub fn write(mem: &mut MemoryManager, addr: u32, value: u32, size: u32) {
    if crate::dbgtools::mmio_on() {
        crate::dbgtools::mmio(addr, size, true, Some(value));
    }
    if (0xCC00_5000..0xCC00_5200).contains(&addr) {
        write_dsp(mem, addr, size);
        return;
    }
    if (crate::dtk::AICR..crate::dtk::AIIT + 4).contains(&addr) {
        crate::dtk::write(mem, addr & !3, value);
        return;
    }
    if (EXI_BASE..EXI_BASE + 3 * EXI_STRIDE).contains(&addr) {
        let chan_base = EXI_BASE + (addr - EXI_BASE) / EXI_STRIDE * EXI_STRIDE;
        if addr - chan_base == 0x0C && value & 1 != 0 {
            // No devices attached (RTC/SRAM/memcard/UART): the transfer completes
            // at once and immediate reads return zeros.
            poke_u32(mem, addr, value & !1);
            poke_u32(mem, chan_base + 0x10, 0);
            let csr = mem.read_u32(chan_base).unwrap_or(0);
            poke_u32(mem, chan_base, csr | 0x8);
        }
    }
}

/// DSP/ARAM block (SDK ar.c, 16-bit registers at 0xCC005000).
const DSP_CSR: u32 = 0xCC00_500A;
const AR_MODE: u32 = 0xCC00_5016;
const AR_MMADDR: u32 = 0xCC00_5020;
const AR_ARADDR: u32 = 0xCC00_5024;
const AR_CNT_HI: u32 = 0xCC00_5028;
const AR_CNT_LO: u32 = 0xCC00_502A;
const CSR_ARINT: u32 = 0x20;
/// Audio interface sample counter (YAGCD ch.5: AI block at 0xCC006C00).
const AI_SCNT: u32 = 0xCC00_6C08;

/// ARAM DMA kicked by writing the low half of the count register.
fn aram_dma(mem: &mut MemoryManager) {
    let rd = |m: &MemoryManager, a: u32| m.read_u32(a).unwrap_or(0);
    let mram = 0x8000_0000 | (rd(mem, AR_MMADDR) & 0x03FF_FFE0);
    let aram = rd(mem, AR_ARADDR) & 0x03FF_FFE0;
    let cnt = rd(mem, AR_CNT_HI);
    let dir = cnt >> 31; // 1 = ARAM -> MRAM
    let len = cnt & 0x03FF_FFE0;
    crate::aram::transfer(mem, dir, mram, aram, len);
    let csr = mem.read_u16(DSP_CSR).unwrap_or(0) as u32;
    let hook = mem.mmio_write.take();
    let _ = mem.write_u16(DSP_CSR, ((csr & !0x200) | CSR_ARINT) as u16);
    mem.mmio_write = hook;
}

/// Register reads that must reflect hardware state rather than the last write.
pub fn read(addr: u32, size: u32) -> Option<u32> {
    let v = read_hw(addr, size);
    if crate::dbgtools::mmio_on() {
        crate::dbgtools::mmio(addr, size, false, v);
    }
    v
}

fn read_hw(addr: u32, size: u32) -> Option<u32> {
    match addr {
        // ARAM controller always reports ready.
        AR_MODE => Some(1),
        // PI interrupt cause: bit 16 set = reset button NOT pressed.
        0xCC00_3000 => Some(0x0001_0000),
        // CP status: GP read and command processing idle (GXGetGPStatus).
        0xCC00_0000 => Some(0x000C),
        // VI vertical / horizontal beam position (VIGetCurrentLine).
        0xCC00_202C => Some(if size == 4 { crate::vi::beam_line() << 16 | 1 } else { crate::vi::beam_line() }),
        0xCC00_202E => Some(1),
        // AISCNT: audio interface sample counter, advancing at 48 kHz (the SDK
        // times it in __AI_SRC_INIT and waits for it to move).
        AI_SCNT if gcrecomp_core::runtime::ppc::virtual_timebase() => {
            // Online: reading advances the shared clock, so polling loops progress.
            let ns = gcrecomp_core::runtime::ppc::timebase() * 2000 / 81;
            Some((ns * 48_000 / 1_000_000_000) as u32)
        }
        // AI control / volume / sample counter / interrupt timing (streaming).
        crate::dtk::AICR..=0xCC00_6C0F if size == 4 => crate::dtk::read(addr & !3),
        _ => None,
    }
}

pub fn write_dsp(mem: &mut MemoryManager, addr: u32, size: u32) {
    if addr == AR_CNT_LO || (addr == AR_CNT_HI && size == 4) {
        aram_dma(mem);
    }
}
