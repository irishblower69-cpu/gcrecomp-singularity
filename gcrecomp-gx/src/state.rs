//! Shared GX state and the data types passed between pipeline stages.
//! This file is the contract between modules: change it only deliberately.

use std::sync::Arc;

/// All GPU register state, written by the FIFO processor and read by every stage.
#[derive(Clone)]
pub struct GxState {
    /// Command Processor registers (LOAD_CP_REG, 8-bit address).
    /// 0x30/0x40 matrix index A/B, 0x50 VCD lo, 0x60 VCD hi,
    /// 0x70+n VAT A, 0x80+n VAT B, 0x90+n VAT C (n = 0..7),
    /// 0xA0+i array base, 0xB0+i array stride (i = 0..15; 0 = pos, 1 = nrm,
    /// 2-3 = clr0/1, 4-11 = tex0-7, 12-15 = indexed-load A-D).
    pub cp: [u32; 0x100],
    /// Transform unit memory + registers, indexed by XF address:
    /// 0x000-0x0FF pos/tex matrices, 0x400-0x45F normal matrices,
    /// 0x500-0x5FF post-transform (dual tex) matrices, 0x600-0x67F lights,
    /// 0x1000-0x1057 XF registers (viewport 0x101A, projection 0x1020, ...).
    pub xf: XfMem,
    /// Blitting Processor registers (LOAD_BP_REG, 8-bit address). Writes honour
    /// the BP mask register 0xFE (see `GxState::write_bp`).
    pub bp: [u32; 0x100],
    /// Texture memory (1 MB). Filled by BP preload/TLUT-load commands. Shared
    /// separately so per-draw state snapshots do not copy it.
    pub tmem: Arc<Tmem>,
    /// Konst colours. BP 0xE0-0xE7 hold TEV colour registers *or* konst colours
    /// (bit 23 set); the hardware keeps both banks, so konst writes land here.
    pub konst: [u32; 8],
}

pub const XF_SIZE: usize = 0x1058;

const XF_CHUNK: usize = 256;

/// XF memory split into copy-on-write chunks. Draws snapshot the whole GX state,
/// and most state changes between draws touch one matrix, so only that chunk is
/// copied instead of all 16 KB.
#[derive(Clone)]
pub struct XfMem {
    chunks: Vec<Arc<[u32; XF_CHUNK]>>,
}

impl XfMem {
    pub fn new() -> Self {
        Self {
            chunks: vec![Arc::new([0; XF_CHUNK]); XF_SIZE.div_ceil(XF_CHUNK)],
        }
    }

    pub fn len(&self) -> usize {
        XF_SIZE
    }

    pub fn is_empty(&self) -> bool {
        false
    }

    pub fn get(&self, i: usize) -> Option<&u32> {
        (i < XF_SIZE).then(|| &self.chunks[i / XF_CHUNK][i % XF_CHUNK])
    }

    pub fn get_mut(&mut self, i: usize) -> Option<&mut u32> {
        (i < XF_SIZE).then(|| &mut Arc::make_mut(&mut self.chunks[i / XF_CHUNK])[i % XF_CHUNK])
    }
}

impl Default for XfMem {
    fn default() -> Self {
        Self::new()
    }
}

impl std::ops::Index<usize> for XfMem {
    type Output = u32;
    fn index(&self, i: usize) -> &u32 {
        self.get(i).expect("XF address out of range")
    }
}

impl std::ops::IndexMut<usize> for XfMem {
    fn index_mut(&mut self, i: usize) -> &mut u32 {
        self.get_mut(i).expect("XF address out of range")
    }
}
pub const TMEM_SIZE: usize = 1 << 20;

const TMEM_CHUNK: usize = 4096;

/// TMEM split into copy-on-write chunks: a palette load between two draws then
/// copies 4 KB instead of the whole megabyte the previous draw's snapshot holds.
#[derive(Clone)]
pub struct Tmem {
    chunks: Vec<Arc<[u8; TMEM_CHUNK]>>,
}

impl Tmem {
    pub fn new() -> Self {
        Self {
            chunks: vec![Arc::new([0; TMEM_CHUNK]); TMEM_SIZE / TMEM_CHUNK],
        }
    }

    /// Copy `data` to `off`, clipped to the end of TMEM.
    pub fn write(&mut self, off: usize, data: &[u8]) {
        let mut off = off;
        let mut data = &data[..data.len().min(TMEM_SIZE.saturating_sub(off))];
        while !data.is_empty() {
            let (c, o) = (off / TMEM_CHUNK, off % TMEM_CHUNK);
            let n = data.len().min(TMEM_CHUNK - o);
            Arc::make_mut(&mut self.chunks[c])[o..o + n].copy_from_slice(&data[..n]);
            off += n;
            data = &data[n..];
        }
    }

    /// Bytes `off..off + len`, clipped to the end of TMEM. Borrowed when the range
    /// lies inside one chunk.
    pub fn read(&self, off: usize, len: usize) -> std::borrow::Cow<'_, [u8]> {
        let len = len.min(TMEM_SIZE.saturating_sub(off));
        let (c, o) = (off / TMEM_CHUNK, off % TMEM_CHUNK);
        if len == 0 {
            return std::borrow::Cow::Borrowed(&[]);
        }
        if o + len <= TMEM_CHUNK {
            return std::borrow::Cow::Borrowed(&self.chunks[c][o..o + len]);
        }
        let mut out = Vec::with_capacity(len);
        let mut off = off;
        while out.len() < len {
            let (c, o) = (off / TMEM_CHUNK, off % TMEM_CHUNK);
            let n = (len - out.len()).min(TMEM_CHUNK - o);
            out.extend_from_slice(&self.chunks[c][o..o + n]);
            off += n;
        }
        std::borrow::Cow::Owned(out)
    }
}

impl Default for Tmem {
    fn default() -> Self {
        Self::new()
    }
}

impl GxState {
    pub fn new() -> Self {
        let mut bp = [0u32; 0x100];
        bp[0xFE] = 0x00FF_FFFF;
        Self {
            cp: [0; 0x100],
            xf: XfMem::new(),
            bp,
            tmem: Arc::new(Tmem::new()),
            konst: [0; 8],
        }
    }

    /// XF memory read as f32 (matrices, viewport, projection are float words).
    #[inline]
    pub fn xf_f32(&self, addr: usize) -> f32 {
        f32::from_bits(self.xf.get(addr).copied().unwrap_or(0))
    }

    /// Apply a BP write: `value` is the 24-bit payload; the mask register 0xFE
    /// selects which bits change, then resets to 0xFFFFFF (except when 0xFE itself
    /// is written).
    pub fn write_bp(&mut self, reg: u8, value: u32) {
        let value = value & 0x00FF_FFFF;
        if reg == 0xFE {
            self.bp[0xFE] = value;
            return;
        }
        let mask = self.bp[0xFE];
        let r = reg as usize;
        if (0xE0..=0xE7).contains(&reg) && value & (1 << 23) != 0 {
            let k = &mut self.konst[r - 0xE0];
            *k = (*k & !mask) | (value & mask);
            self.bp[0xFE] = 0x00FF_FFFF;
            return;
        }
        self.bp[r] = (self.bp[r] & !mask) | (value & mask);
        self.bp[0xFE] = 0x00FF_FFFF;
    }
}

impl Default for GxState {
    fn default() -> Self {
        Self::new()
    }
}

/// GX primitive types (draw command byte & 0xF8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Primitive {
    Quads = 0x80,
    Quads2 = 0x88,
    Triangles = 0x90,
    TriangleStrip = 0x98,
    TriangleFan = 0xA0,
    Lines = 0xA8,
    LineStrip = 0xB0,
    Points = 0xB8,
}

impl Primitive {
    pub fn from_cmd(cmd: u8) -> Option<Self> {
        Some(match cmd & 0xF8 {
            0x80 => Self::Quads,
            0x88 => Self::Quads2,
            0x90 => Self::Triangles,
            0x98 => Self::TriangleStrip,
            0xA0 => Self::TriangleFan,
            0xA8 => Self::Lines,
            0xB0 => Self::LineStrip,
            0xB8 => Self::Points,
            _ => return None,
        })
    }
}

/// One draw command as found in the FIFO: raw vertex bytes plus the register
/// state in effect when it was issued.
#[derive(Clone)]
pub struct DrawBatch {
    pub prim: Primitive,
    /// Vertex attribute table index (draw command byte & 7).
    pub vat: u8,
    pub count: u16,
    /// `count * vertex::vertex_size(state, vat)` bytes, big-endian, as in the FIFO.
    pub data: Vec<u8>,
    /// Snapshot of register state for this draw (shared until the next change).
    pub state: Arc<GxState>,
}

/// Non-draw events the host must act on.
#[derive(Clone, Debug, PartialEq)]
pub enum GxEvent {
    /// EFB copy (BP 0x52 trigger). `to_xfb` = display copy (present a frame),
    /// otherwise a copy to texture at `dest`. Rect is in EFB pixels.
    EfbCopy {
        to_xfb: bool,
        dest: u32,
        src_x: u32,
        src_y: u32,
        width: u32,
        height: u32,
        clear: bool,
    },
    /// PE token written (BP 0x47/0x48): `GXSetDrawSync` / `GXReadDrawSync`.
    Token(u16),
    /// PE finish (BP 0x45): `GXSetDrawDone` / `GXDrawDone` waits on this.
    Finish,
}

/// Decoded vertex in model space (output of `vertex::decode`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Vertex {
    pub pos: [f32; 3],
    pub nrm: [f32; 3],
    /// Vertex colors as 0..1 RGBA; absent colors are left at 0.
    pub clr: [[f32; 4]; 2],
    pub tex: [[f32; 2]; 8],
    /// Position/normal matrix index (row index into XF memory, i.e. word / 4).
    /// From the PNMTXIDX attribute if present, else CP matrix index A bits 0-5.
    pub pnmtx: u8,
    /// Texture matrix indices, same rule (attribute or CP matrix index A/B).
    pub texmtx: [u8; 8],
}

/// Transformed vertex ready for rasterisation (output of `xf::transform`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ClipVertex {
    /// Clip-space position after the projection matrix (wgpu conventions:
    /// z in 0..1 after divide, y up).
    pub clip: [f32; 4],
    /// Lit channel colors (COLOR0A0, COLOR1A1), 0..1.
    pub color: [[f32; 4]; 2],
    /// Generated texture coordinates (s, t, q) per texgen; divide by q in shader.
    pub tex: [[f32; 3]; 8],
}
