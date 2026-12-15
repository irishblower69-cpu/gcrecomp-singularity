//! GX (GameCube GPU) command-stream processor.
//!
//! The recompiled game runs the real GX library; every GX call ends up as bytes
//! written to the write-gather pipe (`MemoryManager::gx_fifo`). This crate turns
//! that byte stream into host-renderable draws:
//!
//! ```text
//! fifo bytes --fifo::process--> register loads (GxState) + DrawBatch(raw vertices)
//!   DrawBatch --vertex::decode--> [Vertex]           (VCD/VAT, indexed arrays)
//!   [Vertex]  --xf::transform--> [ClipVertex]        (matrices, lighting, texgen)
//!   GxState   --tev::generate_wgsl--> fragment shader (TEV stages, alpha test)
//!   texture regs + RAM/TMEM --texture::decode--> RGBA8
//! ```
//!
//! Addresses inside GX state (arrays, textures, display lists, XFB) are physical;
//! use [`phys`] to index the 24 MB MEM1 slice (`MemoryManager::ram_slice`).

pub mod fifo;
pub mod inspect;
pub mod state;
pub mod tev;
pub mod texture;
pub mod vertex;
pub mod xf;

pub use state::*;

/// Physical address -> offset into the MEM1 slice (handles 0x80/0xC0 mirrors).
#[inline]
pub fn phys(addr: u32) -> usize {
    (addr & 0x01FF_FFFF) as usize
}
