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
    /// Set when the texture is the result of an EFB copy to this (physical)
    /// address: the renderer binds its GPU copy instead of `rgba`.
    pub efb: Option<u32>,
}

/// EFB clear done right after a copy (copy "clear" bit), with the PE masks.
#[derive(Clone, Copy, Debug)]
pub struct ClearCmd {
    pub color: [f32; 4],
    pub depth: f32,
    pub color_write: bool,
    pub alpha_write: bool,
    pub depth_write: bool,
}

/// An EFB copy to texture (render-to-texture / offscreen rendering), run
/// between draws `at - 1` and `at` of its frame.
#[derive(Clone, Copy, Debug)]
pub struct EfbCopy {
    pub at: usize,
    /// Physical destination address (key for later texture binds).
    pub dest: u32,
    /// Source rectangle in EFB pixels (x, y, w, h).
    pub rect: [u32; 4],
    /// Box-filter to half size (GXSetCopyFilter / mipmap copies).
    pub half: bool,
    /// Copy format (Dolphin EFBCopyFormat numbering: 0 R4 .. 12 GB8).
    pub format: u32,
    /// RGB -> intensity (YUV) conversion for the I/IA formats.
    pub intensity: bool,
    /// EFB pixel format has alpha (RGBA6_Z24); otherwise alpha reads as 1.
    pub efb_alpha: bool,
    /// Copy from the depth buffer (EFB format Z24).
    pub depth: bool,
    pub clear: Option<ClearCmd>,
}

/// Fingerprint of the first bytes at a copy destination. The host never
/// writes copies back to RAM, so if these bytes change the game has put
/// something else (a real texture) there and the copy no longer applies.
fn probe(ram: &[u8], addr: u32) -> u64 {
    let a = addr as usize;
    let bytes = ram.get(a..(a + 256).min(ram.len())).unwrap_or(&[]);
    xxhash_rust::xxh64::xxh64(bytes, 0)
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
    /// Scissor rectangle (x, y, w, h) in EFB pixels.
    pub scissor: [u32; 4],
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
    copies: Vec<EfbCopy>,
}

pub struct Frame {
    pub draws: Vec<DrawCmd>,
    /// EFB copies to texture, in order; `at` indexes `draws`.
    pub copies: Vec<EfbCopy>,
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
        self.apply_pe(mem);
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
    /// polls see the GPU progress, and raise the PE interrupts so the SDK's
    /// handlers run the game's GXSetDrawDoneCallback / GXSetDrawSyncCallback
    /// callbacks and wake threads waiting in GXWaitDrawDone.
    fn apply_pe(&mut self, mem: &mut MemoryManager) {
        while let Ok(ev) = self.pe.try_recv() {
            let isr = mem.read_u16(0xCC00_100A).unwrap_or(0);
            match ev {
                GxEvent::Finish => {
                    let _ = mem.write_u16(0xCC00_100A, isr | 0x8);
                    crate::irq::raise_os(crate::irq::INT_PE_FINISH, None);
                }
                GxEvent::Token(t) => {
                    let _ = mem.write_u16(0xCC00_100E, t);
                    let _ = mem.write_u16(0xCC00_100A, isr | 0x4);
                    crate::irq::raise_os(crate::irq::INT_PE_TOKEN, None);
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
    /// This frame's EFB copies to texture.
    copies: Vec<EfbCopy>,
    /// Live copy destinations (physical address -> RAM probe at copy time).
    copy_dests: std::collections::HashMap<u32, u64>,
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
            copies: Vec::new(),
            copy_dests: Default::default(),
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
    ///
    /// The FIFO processor reports draws and events in separate lists, so their
    /// relative order is only known per `feed` call. A chunk often holds the end
    /// of one frame, its EFB copy and the start of the next frame; fed whole, the
    /// next frame's first draws (e.g. the background) would land on top of this
    /// frame. So the chunk is cut right after every EFB-copy trigger (BP 0x52
    /// write: bytes 61 52 xx xx xx). A false match inside vertex data only adds
    /// a harmless extra cut: `feed` carries incomplete commands over.
    fn pump(&mut self, bytes: &[u8], ram: &[u8], pe: &Sender<GxEvent>) {
        let mut start = 0;
        let mut i = 0;
        while i + 5 <= bytes.len() {
            if bytes[i] == 0x61 && bytes[i + 1] == 0x52 {
                self.pump_part(&bytes[start..i + 5], ram, pe);
                start = i + 5;
                i += 5;
            } else {
                i += 1;
            }
        }
        if start < bytes.len() {
            self.pump_part(&bytes[start..], ram, pe);
        }
    }

    fn pump_part(&mut self, bytes: &[u8], ram: &[u8], pe: &Sender<GxEvent>) {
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
                GxEvent::EfbCopy {
                    dest,
                    src_x,
                    src_y,
                    width,
                    height,
                    clear,
                    ..
                } => self.copy_to_texture(dest, [src_x, src_y, width, height], clear, ram),
                ev @ (GxEvent::Finish | GxEvent::Token(_)) => {
                    let _ = pe.send(ev);
                }
            }
        }
    }

    /// EFB copy to texture (GXCopyTex): queue it at this point of the frame and
    /// remember the destination so later binds of that address use the copy.
    /// Pumps are cut right after each copy trigger, so `fifo.state` is the
    /// register state the copy ran with (YAGCD BP 0x52, Dolphin UPE_Copy).
    fn copy_to_texture(&mut self, dest: u32, rect: [u32; 4], clear: bool, ram: &[u8]) {
        let st = &self.fifo.state;
        let v = st.bp[0x52];
        let fmt = (v >> 3) & 0xF;
        let efb_format = st.bp[0x43] & 7;
        let ops = tev::pixel_ops(st);
        let dest = dest & 0x01FF_FFFF;
        // Debug switch: GCRECOMP_NO_EFB_COPY leaves copies unbound (RAM contents used).
        static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*OFF.get_or_init(|| std::env::var_os("GCRECOMP_NO_EFB_COPY").is_some()) {
            self.copy_dests.insert(dest, probe(ram, dest));
        }
        self.copies.push(EfbCopy {
            at: self.draws.len(),
            dest,
            rect,
            half: v & (1 << 9) != 0,
            format: fmt / 2 + (fmt & 1) * 8,
            intensity: v & (1 << 15) != 0,
            efb_alpha: efb_format == 1,
            depth: efb_format == 3,
            clear: clear.then(|| ClearCmd {
                color: clear_color(st),
                depth: (st.bp[0x51] & 0x00FF_FFFF) as f32 / 16_777_215.0,
                color_write: ops.color_write,
                alpha_write: ops.alpha_write,
                // Dolphin ClearScreen: z is cleared when z updates are on.
                depth_write: st.bp[0x40] & 0x10 != 0,
            }),
        });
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
            copies: std::mem::take(&mut self.copies),
        };
        self.clear_next = clear_after;
        self.gx_debug_frame_end();
        self.frames += 1;
        self.frame_count.store(self.frames, Ordering::Relaxed);
        // Drop the frame if the worker is behind rather than stall the game,
        // unless it makes texture copies: later frames may reuse those.
        if frame.copies.is_empty() {
            let _ = self.worker.try_send(frame);
        } else {
            let _ = self.worker.send(frame);
        }
        self.frame_hashes.clear();
        if self.tex_cache.len() > 4096 {
            self.tex_cache.clear();
        }
    }

    /// Debug tools: finish this frame's GX dump, arm the next one, and keep the
    /// GPU-state text current for snapshots.
    fn gx_debug_frame_end(&mut self) {
        if gcrecomp_core::runtime::tools::dir().is_none() {
            return;
        }
        if let Some(lines) = self.fifo.trace.take() {
            let text = format!(
                "GX frame {}: {} commands, {} draws\n\n== FIFO commands ==\n{}\n\n== GPU state at the end of the frame ==\n{}",
                self.frames,
                lines.len(),
                lines.iter().filter(|l| l.trim_start().starts_with("DRAW")).count(),
                lines.join("\n"),
                gcrecomp_gx::inspect::describe_state(&self.fifo.state)
            );
            gcrecomp_core::runtime::tools::write_file(&format!("gx-frame-{:05}.txt", self.frames), &text);
            log::info!("[gx] dumped frame {}", self.frames);
        }
        if let Some((first, count)) = crate::dbgtools::gx_dump_range() {
            let next = self.frames + 1;
            if next >= first && next < first + count {
                self.fifo.trace = Some(Vec::new());
            }
        }
        if self.frames % 30 == 0 {
            *crate::dbgtools::GX_STATE.lock().unwrap_or_else(|e| e.into_inner()) =
                gcrecomp_gx::inspect::describe_state(&self.fifo.state);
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
            log::info!(
                "[gx]   draw {i}: vp={:?} ndc={} ops={:?} cmode1={:08X} pe={:08X} n={}",
                viewport,
                ndc.join(" "),
                tev::pixel_ops(&d.state),
                d.state.bp[0x42],
                d.state.bp[0x43],
                d.verts.len()
            );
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
            // The result of an earlier EFB copy (unless the game has since
            // loaded something else there).
            let phys = desc.addr & 0x01FF_FFFF;
            if let Some(&p) = self.copy_dests.get(&phys) {
                if probe(ram, phys) == p {
                    textures[unit] = Some(Arc::new(Texture {
                        hash: 0xEFB0_0000_0000_0000 | phys as u64,
                        width: desc.width,
                        height: desc.height,
                        desc,
                        rgba: Arc::new(Vec::new()),
                        efb: Some(phys),
                    }));
                    continue;
                }
                self.copy_dests.remove(&phys);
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
                    // Texture packs (Dolphin names): replace, or dump the original.
                    if crate::texpack::active() {
                        let start = (desc.addr & 0x01FF_FFFF) as usize;
                        let data = ram.get(start..).unwrap_or(&[]);
                        let (exact, wild) =
                            crate::texpack::names(desc.width, desc.height, desc.format, desc.mipmaps, data, &tlut);
                        if let Some((w, h, rgba)) = crate::texpack::replacement(&exact, wild.as_deref()) {
                            return Arc::new(Texture {
                                hash,
                                width: w,
                                height: h,
                                desc,
                                rgba: Arc::new(rgba),
                                efb: None,
                            });
                        }
                        let rgba = texture::decode(&tdesc, ram, &tlut);
                        crate::texpack::dump(&exact, desc.width, desc.height, &rgba);
                        return Arc::new(Texture {
                            hash,
                            width: desc.width,
                            height: desc.height,
                            desc,
                            rgba: Arc::new(rgba),
                            efb: None,
                        });
                    }
                    Arc::new(Texture {
                        hash,
                        width: desc.width,
                        height: desc.height,
                        desc,
                        rgba: Arc::new(texture::decode(&tdesc, ram, &tlut)),
                        efb: None,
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
                // Draws with nothing left to rasterise are dropped; keep each
                // copy's position by mapping pending indices to kept ones.
                let mut kept = Vec::with_capacity(p.draws.len() + 1);
                let mut draws = Vec::with_capacity(p.draws.len());
                for d in p.draws {
                    kept.push(draws.len());
                    if let Some(c) = finish(d) {
                        draws.push(c);
                    }
                }
                kept.push(draws.len());
                let copies: Vec<EfbCopy> = p
                    .copies
                    .into_iter()
                    .map(|mut c| {
                        c.at = kept[c.at.min(kept.len() - 1)];
                        c
                    })
                    .collect();
                let has_copies = !copies.is_empty();
                let frame = Frame {
                    draws,
                    copies,
                    clear: p.clear,
                    clear_color: p.clear_color,
                    clear_depth: p.clear_depth,
                    xfb_rect: p.xfb_rect,
                };
                // Drop the frame if the renderer is behind rather than stall,
                // unless it makes texture copies later frames may reuse.
                if has_copies {
                    let _ = tx.send(frame);
                } else {
                    let _ = tx.try_send(frame);
                }
            }
        })
        .expect("spawn gx worker");
    wtx
}

/// Transform and triangulate a pending draw and derive its shader state.
fn finish(d: PendingDraw) -> Option<DrawCmd> {
    let mut clip = xf::transform(&d.state, &d.verts);
    // Widescreen hack (when the game has no 16:9 patch of its own): 3D scenes
    // (perspective projection, XF 0x1026 = 0) see a wider field of view
    // instead of being stretched; 2D (orthographic) stays as the game drew it.
    if crate::settings::widescreen_hack() && d.state.xf[0x1026] == 0 {
        for v in clip.iter_mut() {
            v.clip[0] *= 0.75;
        }
    }
    let vertices = triangulate(d.prim, &clip);
    if vertices.is_empty() {
        return None;
    }
    Some(DrawCmd {
        shader_key: tev::shader_key(&d.state),
        uniforms: tev::TevUniforms::from_state(&d.state).as_bytes().to_vec(),
        viewport: xf::viewport(&d.state),
        scissor: scissor(&d.state),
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

/// Scissor box (x, y, w, h) in EFB pixels, as Dolphin computes it: BP 0x20/0x21
/// hold top-left / bottom-right (inclusive) with a +342 bias (y bits 0-10,
/// x bits 12-22), BP 0x59 the box offset in 2-pixel units (x bits 0-9, y 10-19)
/// carrying the same bias. Clamped to the EFB.
fn scissor(state: &GxState) -> [u32; 4] {
    let (tl, br, off) = (state.bp[0x20], state.bp[0x21], state.bp[0x59]);
    if tl == 0 && br == 0 {
        return [0, 0, 640, 528]; // never set (GXInit always sets it)
    }
    let (ox, oy) = (((off & 0x3FF) * 2) as i32, (((off >> 10) & 0x3FF) * 2) as i32);
    let x0 = ((tl >> 12) & 0x7FF) as i32 - ox;
    let y0 = (tl & 0x7FF) as i32 - oy;
    let x1 = ((br >> 12) & 0x7FF) as i32 - ox + 1;
    let y1 = (br & 0x7FF) as i32 - oy + 1;
    let x0 = x0.clamp(0, 640) as u32;
    let y0 = y0.clamp(0, 528) as u32;
    let x1 = (x1.clamp(0, 640) as u32).max(x0);
    let y1 = (y1.clamp(0, 528) as u32).max(y0);
    [x0, y0, x1 - x0, y1 - y0]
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

    #[test]
    fn scissor_matches_gx_set_scissor() {
        // GXSetScissor(0, 0, 256, 256) with the default box offset (0, 0).
        let mut s = GxState::new();
        s.bp[0x20] = (342 << 12) | 342;
        s.bp[0x21] = ((342 + 255) << 12) | (342 + 255);
        s.bp[0x59] = (171 << 10) | 171;
        assert_eq!(scissor(&s), [0, 0, 256, 256]);
        // GXSetScissor(2, 2, 252, 252)
        s.bp[0x20] = (344 << 12) | 344;
        s.bp[0x21] = ((344 + 251) << 12) | (344 + 251);
        assert_eq!(scissor(&s), [2, 2, 252, 252]);
    }
}
