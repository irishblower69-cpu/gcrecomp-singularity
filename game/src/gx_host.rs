//! Game-thread side of graphics: drains the GX write-gather pipe, runs the GX
//! command processor, and turns each displayed EFB copy into a self-contained
//! [`Frame`] the render thread can draw without touching emulated RAM.
//!
//! Like the real GPU (and Dolphin's dual-core mode), the command processor runs
//! on its own thread: the game thread only hands over gather-pipe bytes and
//! waits at `GXDrawDone`, the one point where the game synchronises with the
//! GPU. Transform/triangulation then runs on a further worker thread.

use gcrecomp_core::runtime::memory::MemoryManager;
use gcrecomp_gx::fifo::FifoProcessor;
use gcrecomp_gx::{
    tev, texture, vertex, xf, ClipVertex, DrawBatch, GxEvent, GxState, Primitive, Vertex,
};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender};
use std::sync::Arc;

/// A decoded texture (RGBA8), shared by hash so the render thread uploads it once.
pub struct Texture {
    pub hash: u64,
    pub width: u32,
    pub height: u32,
    pub desc: texture::TexDesc,
    pub rgba: Arc<Vec<u8>>,
}

/// One draw, already transformed and triangulated.
pub struct DrawCmd {
    pub shader_key: u64,
    /// The full register snapshot, so the render thread can build the shader
    /// and pixel-op state for a key it hasn't seen.
    pub state: Arc<GxState>,
    pub uniforms: Vec<u8>,
    /// Viewport (x, y, w, h, min_depth, max_depth) in EFB pixels.
    pub viewport: [f32; 6],
    pub textures: [Option<Arc<Texture>>; 8],
    /// Triangle list.
    pub vertices: Vec<ClipVertex>,
}

/// A draw with its vertices fetched and textures decoded, waiting for the
/// worker thread to transform it.
struct PendingDraw {
    state: Arc<GxState>,
    prim: Primitive,
    verts: Vec<Vertex>,
    textures: [Option<Arc<Texture>>; 8],
}

/// Everything in a [`Frame`] except finished draws.
struct PendingFrame {
    draws: Vec<PendingDraw>,
    clear: bool,
    clear_color: [f32; 4],
    clear_depth: f32,
    xfb_rect: [u32; 4],
}

pub struct Frame {
    pub draws: Vec<DrawCmd>,
    /// Clear color/depth before drawing (from the previous copy's clear flag).
    pub clear: bool,
    pub clear_color: [f32; 4],
    /// EFB depth clear value (BP 0x51, 24-bit), normalised to 0..1.
    pub clear_depth: f32,
    /// EFB region copied to the XFB (x, y, width, height in EFB pixels): the part
    /// of the frame the TV shows, scaled to fill the window.
    pub xfb_rect: [u32; 4],
}

/// Main RAM as seen from the GX thread.
///
/// The GPU reads vertex arrays, display lists and textures from RAM while the
/// CPU keeps running; games only rewrite that data after `GXDrawDone`, which
/// we honour by draining the GX thread there. The pointer stays valid for the
/// whole run (RAM is allocated once and never resized).
#[derive(Clone, Copy)]
struct RamView(*const u8, usize);
// SAFETY: see the type docs; the view is only read while the game is between
// GXDrawDone points, as on hardware.
unsafe impl Send for RamView {}

enum GxMsg {
    Data(Vec<u8>, RamView),
    /// Reply once everything sent before has been processed.
    Sync(SyncSender<()>),
}

/// Game-thread handle to the GX thread.
pub struct GxHost {
    tx: SyncSender<GxMsg>,
    /// PE events (finish/token) coming back, applied to the MMIO registers.
    pe: Receiver<GxEvent>,
    frames: Arc<AtomicU64>,
}

impl GxHost {
    pub fn new(tx: SyncSender<Frame>) -> Self {
        let (mtx, mrx) = std::sync::mpsc::sync_channel::<GxMsg>(1024);
        let (pe_tx, pe) = std::sync::mpsc::channel();
        let frames = Arc::new(AtomicU64::new(0));
        let f = frames.clone();
        std::thread::Builder::new()
            .name("gx".into())
            .spawn(move || {
                let mut core = GxCore::new(tx, f);
                for msg in mrx {
                    match msg {
                        GxMsg::Data(bytes, RamView(ptr, len)) => {
                            // SAFETY: see `RamView`.
                            let ram = unsafe { std::slice::from_raw_parts(ptr, len) };
                            core.pump(&bytes, ram, &pe_tx);
                        }
                        GxMsg::Sync(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            })
            .expect("spawn gx thread");
        Self {
            tx: mtx,
            pe,
            frames,
        }
    }

    /// Frames presented so far.
    pub fn frames(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }

    /// Hand everything written to the gather pipe to the GX thread.
    pub fn pump(&mut self, mem: &mut MemoryManager) {
        // Online, GPU status changes are only made visible at GXDrawDone, where
        // the GX thread has provably caught up: the same point on every machine.
        if !crate::netplay::active() {
            self.apply_pe(mem);
        }
        if mem.gx_fifo.is_empty() {
            return;
        }
        let bytes = std::mem::replace(&mut mem.gx_fifo, Vec::with_capacity(16 * 1024));
        let ram = mem.ram_slice();
        let _ = self.tx.send(GxMsg::Data(bytes, RamView(ram.as_ptr(), ram.len())));
    }

    /// Pump, then wait until the GX thread has processed everything (GXDrawDone).
    pub fn sync(&mut self, mem: &mut MemoryManager) {
        self.pump(mem);
        let (done, wait) = std::sync::mpsc::sync_channel(1);
        if self.tx.send(GxMsg::Sync(done)).is_ok() {
            let _ = wait.recv();
        }
        self.apply_pe(mem);
    }

    /// Mirror PE state into its MMIO registers (YAGCD ch.5): token at 0xCC00100E,
    /// interrupt status at 0xCC00100A (bit 3 finish, bit 2 token), so status
    /// polls see the GPU progress.
    fn apply_pe(&mut self, mem: &mut MemoryManager) {
        while let Ok(ev) = self.pe.try_recv() {
            let isr = mem.read_u16(0xCC00_100A).unwrap_or(0);
            match ev {
                GxEvent::Finish => {
                    let _ = mem.write_u16(0xCC00_100A, isr | 0x8);
                }
                GxEvent::Token(t) => {
                    let _ = mem.write_u16(0xCC00_100E, t);
                    let _ = mem.write_u16(0xCC00_100A, isr | 0x4);
                }
                GxEvent::EfbCopy { .. } => {}
            }
        }
    }
}

/// The GX command processor and draw conversion, run on the GX thread.
struct GxCore {
    fifo: FifoProcessor,
    batches: Vec<DrawBatch>,
    events: Vec<GxEvent>,
    draws: Vec<PendingDraw>,
    clear_next: bool,
    tex_cache: std::collections::HashMap<u64, Arc<Texture>>,
    /// Texel-data hashes already computed this frame, keyed by (addr, w, h, format):
    /// a frame binds the same texture thousands of times, rehashing it each time is slow.
    frame_hashes: std::collections::HashMap<(u32, u32, u32, u32), u64>,
    /// Time spent parsing the FIFO / converting draws since the last stats line.
    fifo_time: std::time::Duration,
    convert_time: std::time::Duration,
    decodes: usize,
    wall: std::time::Instant,
    /// Shortest / longest gap between displayed frames since the last stats line.
    last_frame: std::time::Instant,
    gap: (std::time::Duration, std::time::Duration),
    worker: SyncSender<PendingFrame>,
    frames: u64,
    frame_count: Arc<AtomicU64>,
}

impl GxCore {
    fn new(tx: SyncSender<Frame>, frame_count: Arc<AtomicU64>) -> Self {
        Self {
            fifo: FifoProcessor::new(),
            batches: Vec::new(),
            events: Vec::new(),
            draws: Vec::new(),
            clear_next: true,
            tex_cache: Default::default(),
            frame_hashes: Default::default(),
            fifo_time: Default::default(),
            convert_time: Default::default(),
            decodes: 0,
            wall: std::time::Instant::now(),
            last_frame: std::time::Instant::now(),
            gap: (std::time::Duration::MAX, std::time::Duration::ZERO),
            worker: spawn_worker(tx),
            frames: 0,
            frame_count,
        }
    }

    /// Process a chunk of gather-pipe bytes.
    fn pump(&mut self, bytes: &[u8], ram: &[u8], pe: &Sender<GxEvent>) {
        let t0 = std::time::Instant::now();
        self.fifo.feed(bytes, ram, &mut self.batches, &mut self.events);

        // Events are ordered relative to draws only at batch granularity: convert
        // all draws issued so far, then act on the events.
        let batches = std::mem::take(&mut self.batches);
        let t1 = std::time::Instant::now();
        for b in &batches {
            self.convert(b, ram);
        }
        self.fifo_time += t1 - t0;
        self.convert_time += t1.elapsed();
        for ev in std::mem::take(&mut self.events) {
            match ev {
                GxEvent::EfbCopy {
                    to_xfb: true,
                    clear,
                    src_x,
                    src_y,
                    width,
                    height,
                    ..
                } => self.end_frame(clear, [src_x, src_y, width, height]),
                GxEvent::EfbCopy { clear, .. } => {
                    // Render-to-texture copies aren't emulated yet; honour the clear.
                    if clear {
                        self.clear_next = true;
                    }
                }
                ev @ (GxEvent::Finish | GxEvent::Token(_)) => {
                    let _ = pe.send(ev);
                }
            }
        }
    }

    fn end_frame(&mut self, clear_after: bool, xfb_rect: [u32; 4]) {
        let gap = self.last_frame.elapsed();
        self.last_frame = std::time::Instant::now();
        self.gap = (self.gap.0.min(gap), self.gap.1.max(gap));
        if self.frames % 120 == 0 {
            let verts: usize = self.draws.iter().map(|d| d.verts.len()).sum();
            let tex: usize = self
                .draws
                .iter()
                .map(|d| d.textures.iter().flatten().count())
                .sum();
            log::info!(
                "[gx] frame {}: {} draws, {} vertices, {} texture binds; per frame: fifo {:?}, convert {:?}, wall {:?} (gap {:.1?}..{:.1?}), decodes {}",
                self.frames,
                self.draws.len(),
                verts,
                tex,
                self.fifo_time / 120,
                self.convert_time / 120,
                self.wall.elapsed() / 120,
                self.gap.0,
                self.gap.1,
                self.decodes / 120,
            );
            self.decodes = 0;
            self.gap = (std::time::Duration::MAX, std::time::Duration::ZERO);
            self.fifo_time = Default::default();
            self.convert_time = Default::default();
            self.wall = std::time::Instant::now();
            if let Ok(dir) = std::env::var("GCRECOMP_DUMP") {
                self.dump(&dir);
            }
        }
        let frame = PendingFrame {
            draws: std::mem::take(&mut self.draws),
            clear: self.clear_next,
            clear_color: clear_color(&self.fifo.state),
            clear_depth: (self.fifo.state.bp[0x51] & 0x00FF_FFFF) as f32 / 16_777_215.0,
            xfb_rect,
        };
        self.clear_next = clear_after;
        self.frames += 1;
        self.frame_count.store(self.frames, Ordering::Relaxed);
        // Drop the frame if the worker is behind rather than stall the game.
        let _ = self.worker.try_send(frame);
        self.frame_hashes.clear();
        if self.tex_cache.len() > 4096 {
            self.tex_cache.clear();
        }
    }

    /// Debug aid: write this frame's textures as PNGs and log each draw's geometry.
    fn dump(&self, dir: &str) {
        let _ = std::fs::create_dir_all(dir);
        for (i, d) in self.draws.iter().enumerate() {
            let clip = xf::transform(&d.state, &d.verts);
            let viewport = xf::viewport(&d.state);
            let ndc: Vec<String> = clip
                .iter()
                .take(6)
                .map(|v| format!("({:.2},{:.2})", v.clip[0] / v.clip[3], v.clip[1] / v.clip[3]))
                .collect();
            log::info!("[gx]   draw {i}: vp={:?} ndc={}", viewport, ndc.join(" "));
            for t in d.textures.iter().flatten() {
                let path = format!("{dir}/f{}_d{i}_{:016x}.png", self.frames, t.hash);
                log::info!(
                    "[gx]   tex {}x{} fmt={} -> {path}",
                    t.width,
                    t.height,
                    t.desc.format
                );
                if let Ok(f) = std::fs::File::create(&path) {
                    let mut enc = png::Encoder::new(std::io::BufWriter::new(f), t.width, t.height);
                    enc.set_color(png::ColorType::Rgba);
                    enc.set_depth(png::BitDepth::Eight);
                    if let Ok(mut w) = enc.write_header() {
                        let _ = w.write_image_data(&t.rgba);
                    }
                }
            }
        }
    }

    fn convert(&mut self, b: &DrawBatch, ram: &[u8]) {
        let verts = vertex::decode(b, ram);
        if verts.is_empty() {
            return;
        }
        // Debug: describe the first few draws of every 120th frame.
        if self.frames % 120 == 0 && (3..8).contains(&self.draws.len()) && std::env::var("GCRECOMP_DUMP").is_ok() {
            let cp = &b.state.cp;
            let v = b.vat as usize;
            log::info!(
                "[gx]   batch vat={} vcd={:08X}/{:08X} vatA={:08X} vatB={:08X} vatC={:08X} mtxA={:08X} size={} raw={:02X?}",
                b.vat,
                cp[0x50],
                cp[0x60],
                cp[0x70 + v],
                cp[0x80 + v],
                cp[0x90 + v],
                cp[0x30],
                vertex::vertex_size(&b.state, b.vat),
                &b.data[..b.data.len().min(48)]
            );
            for vx in verts.iter().take(2) {
                log::info!(
                    "[gx]     pos={:?} tex0={:?} clr0={:?} pnmtx={}",
                    vx.pos,
                    vx.tex[0],
                    vx.clr[0],
                    vx.pnmtx
                );
            }
            let m: Vec<f32> = (0..12).map(|i| b.state.xf_f32(verts[0].pnmtx as usize * 4 + i)).collect();
            log::info!("[gx]     posmtx={m:?} proj={:?}", (0x1020..0x1027).map(|a| b.state.xf_f32(a)).collect::<Vec<_>>());
            let tg = b.state.xf[0x1040];
            let tm = (b.state.cp[0x30] >> 6) & 0x3F;
            let t: Vec<f32> = (0..8).map(|i| b.state.xf_f32(tm as usize * 4 + i)).collect();
            log::info!(
                "[gx]     ntexgen={} texgen0={tg:08X} dualtex={} texmtx0={tm} rows={t:?} clip0={:?}",
                b.state.xf[0x103F],
                b.state.xf[0x1012],
                xf::transform(&b.state, &verts[..1])[0].clip
            );
        }
        let state = &b.state;
        let mut textures: [Option<Arc<Texture>>; 8] = Default::default();
        for unit in used_texmaps(state) {
            let desc = texture::texture_desc(state, unit);
            if desc.width == 0 || desc.height == 0 {
                continue;
            }
            let ram_hash = *self
                .frame_hashes
                .entry((desc.addr, desc.width, desc.height, desc.format))
                .or_insert_with(|| texture::ram_hash(&desc, ram));
            let (tdesc, tlut) = texture::tlut_window(&desc, &state.tmem);
            let hash = texture::tlut_hash(&tdesc, &tlut, ram_hash)
                ^ (desc.width as u64) << 40
                ^ (desc.format as u64) << 56;
            let tex = self
                .tex_cache
                .entry(hash)
                .or_insert_with(|| {
                    self.decodes += 1;
                    Arc::new(Texture {
                        hash,
                        width: desc.width,
                        height: desc.height,
                        desc,
                        rgba: Arc::new(texture::decode(&tdesc, ram, &tlut)),
                    })
                })
                .clone();
            textures[unit] = Some(tex);
        }
        self.draws.push(PendingDraw {
            state: state.clone(),
            prim: b.prim,
            verts,
            textures,
        });
    }
}

/// Start the GX worker: finishes pending frames and hands them to the renderer.
fn spawn_worker(tx: SyncSender<Frame>) -> SyncSender<PendingFrame> {
    let (wtx, rx) = std::sync::mpsc::sync_channel::<PendingFrame>(1);
    std::thread::Builder::new()
        .name("gx worker".into())
        .spawn(move || {
            for p in rx {
                let frame = Frame {
                    draws: p.draws.into_iter().filter_map(finish).collect(),
                    clear: p.clear,
                    clear_color: p.clear_color,
                    clear_depth: p.clear_depth,
                    xfb_rect: p.xfb_rect,
                };
                // Drop the frame if the renderer is behind rather than stall.
                let _ = tx.try_send(frame);
            }
        })
        .expect("spawn gx worker");
    wtx
}

/// Transform and triangulate a pending draw and derive its shader state.
fn finish(d: PendingDraw) -> Option<DrawCmd> {
    let clip = xf::transform(&d.state, &d.verts);
    let vertices = triangulate(d.prim, &clip);
    if vertices.is_empty() {
        return None;
    }
    Some(DrawCmd {
        shader_key: tev::shader_key(&d.state),
        uniforms: tev::TevUniforms::from_state(&d.state).as_bytes().to_vec(),
        viewport: xf::viewport(&d.state),
        state: d.state,
        textures: d.textures,
        vertices,
    })
}

/// Texmaps referenced by enabled TEV stages (TREF 0x28-0x2F, two stages per reg).
fn used_texmaps(state: &GxState) -> HashSet<usize> {
    let stages = ((state.bp[0x00] >> 10) & 0xF) + 1;
    let mut out = HashSet::new();
    for s in 0..stages {
        let reg = state.bp[0x28 + (s / 2) as usize];
        let f = if s % 2 == 0 { reg } else { reg >> 12 };
        if f & 0x40 != 0 {
            out.insert((f & 7) as usize);
        }
    }
    out
}

/// EFB clear color from BP 0x4F (AR) / 0x50 (GB).
fn clear_color(state: &GxState) -> [f32; 4] {
    let ar = state.bp[0x4F];
    let gb = state.bp[0x50];
    let c = |v: u32| (v & 0xFF) as f32 / 255.0;
    [c(ar), c(gb >> 8), c(gb), c(ar >> 8)]
}

/// Expand a GX primitive into a triangle list. Lines/points are dropped for now.
fn triangulate(prim: Primitive, v: &[ClipVertex]) -> Vec<ClipVertex> {
    let mut out = Vec::with_capacity(v.len() * 3);
    match prim {
        Primitive::Triangles => out.extend_from_slice(&v[..v.len() / 3 * 3]),
        Primitive::Quads | Primitive::Quads2 => {
            for q in v.chunks_exact(4) {
                out.extend_from_slice(&[q[0], q[1], q[2], q[0], q[2], q[3]]);
            }
        }
        Primitive::TriangleStrip => {
            for i in 2..v.len() {
                if i % 2 == 0 {
                    out.extend_from_slice(&[v[i - 2], v[i - 1], v[i]]);
                } else {
                    out.extend_from_slice(&[v[i - 1], v[i - 2], v[i]]);
                }
            }
        }
        Primitive::TriangleFan => {
            for i in 2..v.len() {
                out.extend_from_slice(&[v[0], v[i - 1], v[i]]);
            }
        }
        Primitive::Lines | Primitive::LineStrip | Primitive::Points => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_and_fans_triangulate() {
        let v = vec![ClipVertex::default(); 5];
        assert_eq!(triangulate(Primitive::TriangleStrip, &v).len(), 9);
        assert_eq!(triangulate(Primitive::TriangleFan, &v).len(), 9);
        assert_eq!(triangulate(Primitive::Quads, &v[..4]).len(), 6);
    }
}
