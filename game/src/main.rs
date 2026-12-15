// Game entry point: runs the recompiled game on its own thread and draws the
// frames its GX command stream produces.
#[allow(dead_code)]
mod aram;
mod assets;
mod audio;
mod card;
mod disc;
mod gx_host;
mod gx_render;
mod hle;
mod hle_math;
mod input;
mod irq;
mod mmio;
mod netplay;
mod settings;

use anyhow::Result;
use gcrecomp_core::runtime::context::CpuContext;
use gcrecomp_core::runtime::memory::MemoryManager;
use gcrecomp_core::runtime::sdk::os::OsState;
use gx_host::{Frame, GxHost};
use log::info;
use std::sync::mpsc::{sync_channel, Receiver};
use std::sync::Arc;
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ControlFlow, EventLoop};
use winit::window::Window;

/// Recompiled PowerPC calls nest as host calls; give the game thread a deep stack.
const GAME_STACK: usize = 512 << 20;

/// Fallback disc image (relative to the working folder) when no setting, GCRECOMP_ISO
/// or .iso/.gcm beside game.exe is found. Kept relative so the build is portable.
const DEFAULT_ISO: &str = "game.iso";

/// An .iso / .gcm next to game.exe, if any (portable installs).
fn iso_beside_exe() -> Option<String> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("iso") || e.eq_ignore_ascii_case("gcm"))
        })
        .collect();
    v.sort();
    v.into_iter().next().map(|p| p.display().to_string())
}

fn spawn_game(tx: std::sync::mpsc::SyncSender<Frame>) {
    *hle::GX.lock().unwrap() = Some(GxHost::new(tx));
    if let Ok(v) = std::env::var("GCRECOMP_TRACE") {
        gcrecomp_core::runtime::enable_trace();
        if let Ok(n) = v.parse() {
            gcrecomp_core::runtime::set_trace_limit(n);
        }
    }
    if std::env::var("GCRECOMP_SAMPLE").is_ok() {
        spawn_sampler();
    }
    if std::env::var("GCRECOMP_PROFILE").is_ok() {
        gcrecomp_core::runtime::enable_profile();
        spawn_profiler();
    }

    std::thread::Builder::new()
        .name("game".into())
        .stack_size(GAME_STACK)
        .spawn(|| {
            let mut memory = MemoryManager::new();
            memory.mmio_write = Some(mmio::write);
            memory.mmio_read = Some(mmio::read);
            let mut os_state = OsState::new();
            let mut ctx = CpuContext::new();
            gcrecomp_core::runtime::sdk::os::os_init(&mut os_state, &mut memory);
            os_state.init_dvd(assets::ARCHIVE);
            recompiled::load_image(&mut memory);
            let iso = settings::get()
                .iso
                .clone()
                .or_else(|| std::env::var("GCRECOMP_ISO").ok())
                .or_else(iso_beside_exe)
                .unwrap_or_else(|| DEFAULT_ISO.to_string());
            info!("Disc image: {iso}");
            if !disc::mount(&iso, &mut memory) {
                log::error!("No disc mounted; pick the game's .iso in the launcher (or --iso PATH)");
            }
            // Online: connect / wait for players first; the session decides
            // settings (60 FPS, widescreen) that choose the hooks below.
            if let Some(role) = settings::get().online.clone() {
                let s = settings::get();
                let local = netplay::Shared {
                    fps60: settings::fps60(),
                    widescreen: settings::widescreen(),
                    delay: s.delay,
                    base_time: card::now_card_time(),
                    card: card::export(),
                };
                match netplay::start(&role, &iso, local) {
                    Ok(shared) => settings::set_synced(shared.fps60, shared.widescreen),
                    Err(e) => {
                        log::error!("[net] {e}");
                        let _ = rfd::MessageDialog::new()
                            .set_level(rfd::MessageLevel::Error)
                            .set_title("Gauntlet: Dark Legacy - online")
                            .set_description(e.as_str())
                            .show();
                        std::process::exit(1);
                    }
                }
            }
            let mut hooks = hle::handlers();
            if std::env::var("GCRECOMP_NO_HLE").is_ok() {
                hooks.clear();
            }
            gcrecomp_core::runtime::hle::install(recompiled::SYMBOLS, &hooks);
            settings::apply_patches();
            // Spinning loops (waiting on a DMA/DVD completion flag) get interrupts
            // delivered mid-loop, as on hardware.
            audio::init(recompiled::SYMBOLS);
            gcrecomp_core::runtime::set_idle_hook(idle);
            ctx.set_register(1, 0x817F_FF00);

            let entry = recompiled::ENTRY_POINT;
            info!("Running recompiled entry point 0x{entry:08X}");
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                recompiled::call_function_by_address(entry, &mut ctx, &mut memory)
            }));
            match r {
                Ok(v) => info!("Recompiled entry returned {v:?}"),
                Err(_) => log::error!("Recompiled game panicked"),
            }
            let frames = hle::GX.lock().unwrap().as_ref().map_or(0, |g| g.frames());
            info!("Game thread ended after {frames} frames; pc trail: lr=0x{:08X}", ctx.lr);
        })
        .expect("spawn game thread");
}

/// Every 2 s, log the hottest recompiled functions by name: shows at a glance
/// where the game is spending time (or spinning).
/// Debug: sample the most recently entered recompiled function every ~100 µs
/// and log the top entries every 5 s (a cheap stand-in for a real profiler).
fn spawn_sampler() {
    std::thread::spawn(|| {
        let names: std::collections::HashMap<u32, &str> =
            recompiled::SYMBOLS.iter().copied().collect();
        let mut counts: std::collections::HashMap<u32, u32> = Default::default();
        let mut start = std::time::Instant::now();
        let mut total = 0u32;
        loop {
            let t = std::time::Instant::now();
            while t.elapsed() < std::time::Duration::from_micros(100) {
                std::hint::spin_loop();
            }
            *counts.entry(gcrecomp_core::runtime::last_call()).or_default() += 1;
            total += 1;
            if start.elapsed().as_secs() >= 5 {
                let mut v: Vec<_> = counts.drain().collect();
                v.sort_by(|a, b| b.1.cmp(&a.1));
                let list: Vec<String> = v
                    .iter()
                    .take(25)
                    .map(|&(a, n)| {
                        format!("{}:{:.1}%", names.get(&a).copied().unwrap_or("?"), n as f32 * 100.0 / total as f32)
                    })
                    .collect();
                info!("[sample] {}", list.join(" "));
                total = 0;
                start = std::time::Instant::now();
            }
        }
    });
}

fn spawn_profiler() {
    std::thread::spawn(|| {
        let names: std::collections::HashMap<u32, &str> =
            recompiled::SYMBOLS.iter().copied().collect();
        let name = |a: u32| names.get(&a).copied().unwrap_or("?").to_string();
        loop {
            std::thread::sleep(std::time::Duration::from_secs(2));
            let top = gcrecomp_core::runtime::profile_take(8);
            let frames = hle::GX.lock().unwrap().as_ref().map_or(0, |g| g.frames());
            let list: Vec<String> = top.iter().map(|&(a, n)| format!("{}×{n}", name(a))).collect();
            info!(
                "[profile] frames={frames} last={} | {}",
                name(gcrecomp_core::runtime::last_call()),
                list.join(" ")
            );
        }
    });
}

/// Run from inside long loops: deliver interrupts and keep audio frames flowing.
fn idle(ctx: &mut CpuContext, mem: &mut MemoryManager) {
    // Online the clock only moves when read; a long loop that never reads it
    // (waiting on audio or a callback) moves it here, by the same amount on
    // every machine.
    if gcrecomp_core::runtime::ppc::virtual_timebase() {
        let t = gcrecomp_core::runtime::ppc::peek_timebase();
        gcrecomp_core::runtime::ppc::advance_timebase_to(t + 4_050); // 100 µs
    }
    irq::deliver(ctx, mem);
    audio::pump(ctx, mem);
}

struct App {
    window: Option<Arc<Window>>,
    renderer: Option<gx_render::GxRenderer>,
    frames: Receiver<Frame>,
    last: Option<Frame>,
    /// A frame (new, or the window changed) is waiting to be presented.
    dirty: bool,
    /// Online status last shown in the window title.
    title_status: String,
}

impl App {
    /// Esc: pause the game and ask "Quit the game?" (Yes / No). Returns true
    /// for Yes; No resumes the game.
    fn confirm_quit(&mut self) -> bool {
        use std::sync::atomic::Ordering;
        hle::PAUSED.store(true, Ordering::Relaxed);
        let mut dialog = rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Info)
            .set_title("Gauntlet: Dark Legacy")
            .set_description("Quit the game?")
            .set_buttons(rfd::MessageButtons::YesNo);
        if let Some(w) = &self.window {
            dialog = dialog.set_parent(w.as_ref());
        }
        let quit = dialog.show() == rfd::MessageDialogResult::Yes;
        log::info!("[quit] Esc prompt: {}", if quit { "yes" } else { "no" });
        // Keys released while the dialog had focus never reach the game.
        input::release_all();
        hle::PAUSED.store(false, Ordering::Relaxed);
        quit
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &winit::event_loop::ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let s = settings::get();
        let mut attrs = Window::default_attributes()
            .with_title("Gauntlet: Dark Legacy")
            .with_inner_size(winit::dpi::PhysicalSize::new(s.width, s.height));
        if s.fullscreen {
            attrs = attrs.with_fullscreen(Some(winit::window::Fullscreen::Borderless(None)));
        }
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                log::warn!("No window ({e})");
                event_loop.exit();
                return;
            }
        };
        match gx_render::GxRenderer::new(window.clone()) {
            Ok(r) => self.renderer = Some(r),
            Err(e) => log::warn!("Renderer init failed ({e}); frames won't be shown"),
        }
        self.window = Some(window);
    }

    fn window_event(
        &mut self,
        event_loop: &winit::event_loop::ActiveEventLoop,
        _id: winit::window::WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::KeyboardInput { event, .. } => {
                use winit::keyboard::{KeyCode, PhysicalKey};
                if event.physical_key == PhysicalKey::Code(KeyCode::Escape) {
                    if event.state.is_pressed() && !event.repeat && self.confirm_quit() {
                        event_loop.exit();
                    }
                    return;
                }
                input::on_key(event.physical_key, event.state.is_pressed());
            }
            WindowEvent::Resized(s) => {
                if let Some(r) = self.renderer.as_mut() {
                    r.resize(s.width, s.height);
                }
                self.dirty = true;
            }
            WindowEvent::RedrawRequested => {
                // Present each game frame once; vsync then holds it on screen until
                // the next one, which keeps 30 fps pacing even.
                if !std::mem::take(&mut self.dirty) {
                    return;
                }
                if let (Some(r), Some(f)) = (self.renderer.as_mut(), self.last.as_ref()) {
                    if let Err(e) = r.draw(f) {
                        log::warn!("draw: {e}");
                    }
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, _event_loop: &winit::event_loop::ActiveEventLoop) {
        // Wait briefly for the next game frame instead of spinning; window events
        // are still handled every few milliseconds.
        if let Ok(f) = self.frames.recv_timeout(std::time::Duration::from_millis(4)) {
            self.last = Some(f);
            // Show the newest frame if we fell behind.
            while let Ok(f) = self.frames.try_recv() {
                self.last = Some(f);
            }
            self.dirty = true;
        }
        if self.dirty {
            if let Some(w) = &self.window {
                w.request_redraw();
            }
        }
        // Online status (waiting for players, player number, desync) in the title.
        let status = netplay::status();
        if status != self.title_status {
            if let Some(w) = &self.window {
                w.set_title(&if status.is_empty() {
                    "Gauntlet: Dark Legacy".to_string()
                } else {
                    format!("Gauntlet: Dark Legacy - {status}")
                });
            }
            self.title_status = status;
        }
    }
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    settings::get();
    let (tx, rx) = sync_channel::<Frame>(2);
    spawn_game(tx);

    let event_loop = match EventLoop::new() {
        Ok(el) => el,
        Err(e) => {
            log::warn!("No display ({e}); running headless");
            loop {
                if rx.recv().is_err() {
                    return Ok(());
                }
            }
        }
    };
    event_loop.set_control_flow(ControlFlow::Poll);
    let mut app = App {
        window: None,
        renderer: None,
        frames: rx,
        last: None,
        dirty: false,
        title_status: String::new(),
    };
    event_loop.run_app(&mut app)?;
    Ok(())
}
