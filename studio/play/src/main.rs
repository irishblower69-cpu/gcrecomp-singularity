//! Generic native runtime for a GameCube game recompiled by GCRecomp Studio.
//!
//! The recompiled code (the `recompiled` crate) runs on game threads; the SDK's
//! hardware-facing layers are replaced by host code (see `hle`):
//!
//! * OS: threads (`sched`), alarms (`alarm`), interrupts (`irq`), reset/SRAM
//! * VI: real-time retrace interrupts (`vi`)
//! * GX: command processor + wgpu renderer on its own thread (`gx_host`,
//!   `gx_render`), PE draw-done / token interrupts
//! * PAD / SI: keyboard + gamepads (`input`)
//! * DVD: any disc image format (`disc`, `image`)
//! * CARD: Dolphin-compatible .gci saves in a per-game folder (`card`)
//! * AI / DSP / AX / ARAM: audio (`audio`, `aram`)
#[allow(dead_code)]
mod alarm;
#[allow(dead_code)]
mod aram;
mod audio;
mod boot;
mod card;
mod dbgtools;
mod disc;
mod dtk;
mod gx_host;
mod gx_render;
mod hle;
#[allow(dead_code)]
mod hle_math;
mod image;
mod input;
mod intro;
mod irq;
mod jmp;
mod mmio;
mod sched;
mod sdl;
mod rawcard;
mod settings;
mod texpack;
mod vi;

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

fn is_disc(p: &std::path::Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| image::EXTENSIONS.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// A disc image next to the executable whose game ID matches this build
/// (any disc image if the build doesn't know its ID).
fn disc_beside_exe() -> Option<String> {
    let dir = settings::exe_dir()?;
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| is_disc(p))
        .collect();
    v.sort();
    let want = recompiled_game_id();
    v.iter()
        .find(|p| want.is_some() && disc::peek(&p.display().to_string()).map(|h| h.0) == want)
        .or(v.first())
        .map(|p| p.display().to_string())
}

/// Game ID this build was made for (`id` in game.ini).
fn recompiled_game_id() -> Option<String> {
    let ini = std::fs::read_to_string(settings::exe_dir()?.join("game.ini")).ok()?;
    ini.lines().find_map(|l| {
        let (k, v) = l.split_once('=')?;
        (k.trim() == "id").then(|| v.trim().to_string())
    })
}

/// Where the disc image is: --iso / game.ini, GCRECOMP_ISO, the last disc
/// picked, a disc next to the game, else ask the player once (remembered).
fn find_disc() -> Option<String> {
    let remembered = settings::exe_dir().map(|d| d.join("disc.txt"));
    let last = remembered
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|s| s.trim().to_string())
        .filter(|p| std::path::Path::new(p).is_file());
    if let Some(p) = settings::get()
        .iso
        .clone()
        .or_else(|| std::env::var("GCRECOMP_ISO").ok())
        .or(last)
        .or_else(disc_beside_exe)
    {
        return Some(p);
    }
    let title = if settings::get().title.is_empty() { "the game".to_string() } else { settings::get().title.clone() };
    let picked = rfd::FileDialog::new()
        .set_title(format!("Select the disc image of {title}"))
        .add_filter("GameCube disc image", image::EXTENSIONS)
        .pick_file()?;
    let p = picked.display().to_string();
    if let Some(r) = remembered {
        let _ = std::fs::write(r, &p);
    }
    Some(p)
}

fn spawn_game(tx: std::sync::mpsc::SyncSender<Frame>) {
    *hle::GX.lock().unwrap() = Some(GxHost::new(tx));
    if let Ok(v) = std::env::var("GCRECOMP_TRACE") {
        gcrecomp_core::runtime::enable_trace();
        if let Ok(n) = v.parse() {
            gcrecomp_core::runtime::set_trace_limit(n);
        }
    }
    // GCRECOMP_PROFILE=1: every 2 s, log the most-called recompiled
    // functions and the last one entered (finds the loop a game hangs in).
    if std::env::var_os("GCRECOMP_PROFILE").is_some() {
        gcrecomp_core::runtime::enable_profile();
        std::thread::spawn(|| loop {
            std::thread::sleep(std::time::Duration::from_secs(2));
            let top: Vec<String> = gcrecomp_core::runtime::profile_take(12)
                .into_iter()
                .map(|(a, n)| format!("{a:08X}x{n}"))
                .collect();
            info!(
                "[profile] last {:08X}; top {}",
                gcrecomp_core::runtime::last_call(),
                top.join(" ")
            );
        });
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
            let booted = boot::select_from_env();
            (recompiled::active().load_image)(&mut memory);
            // REL modules the game loads with OSLink (see gcrecomp_core::runtime::rel).
            gcrecomp_core::runtime::rel::init(recompiled::REL_SHARDS, recompiled::call_function_by_address);
            let Some(iso) = find_disc() else {
                log::error!("No disc image chosen; exiting");
                std::process::exit(1);
            };
            info!("Disc image: {iso}");
            if !disc::mount(&iso, &mut memory) {
                let _ = rfd::MessageDialog::new()
                    .set_level(rfd::MessageLevel::Error)
                    .set_title("Disc image")
                    .set_description(format!("Can't read the disc image\n{iso}"))
                    .show();
                if let Some(r) = settings::exe_dir().map(|d| d.join("disc.txt")) {
                    let _ = std::fs::remove_file(r);
                }
                std::process::exit(1);
            }
            if let (Some(want), Some(got)) = (recompiled_game_id(), disc::game_id()) {
                if want != got {
                    log::warn!("This build is for {want} but the disc is {got}");
                }
            }
            if let Some(name) = &booted {
                boot::prepare(&mut memory, name);
            }
            card::prepare();
            sched::set_memory(&mut memory);
            install_hooks(&memory);
            settings::apply_patches();
            audio::init(recompiled::active().symbols);
            gcrecomp_core::runtime::set_idle_hook(irq::interrupt_point);
            ctx.set_register(1, 0x817F_FF00);

            let entry = recompiled::active().entry;
            info!("Running recompiled entry point 0x{entry:08X}");
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                recompiled::call_function_by_address(entry, &mut ctx, &mut memory)
            }));
            match r {
                Ok(v) => info!("Recompiled entry returned {v:?}"),
                Err(_) => log::error!(
                    "Recompiled game panicked in function 0x{:08X}",
                    gcrecomp_core::runtime::last_call()
                ),
            }
            let frames = hle::GX.lock().unwrap().as_ref().map_or(0, |g| g.frames());
            info!("Game thread ended after {frames} frames; lr=0x{:08X}", ctx.lr);
        })
        .expect("spawn game thread");
}

/// Install every SDK replacement this game has a function for.
fn install_hooks(memory: &MemoryManager) {
    let names: std::collections::HashSet<&str> = recompiled::active().symbols.iter().map(|s| s.1).collect();
    let mut hooks = hle::handlers();
    jmp::install(memory, recompiled::active().symbols, &mut hooks);
    if std::env::var("GCRECOMP_NO_HLE").is_ok() {
        hooks.clear();
    }
    hooks.retain(|n, _| names.contains(n));
    let mut list: Vec<&str> = hooks.keys().copied().collect();
    list.sort();
    info!("SDK replacements for this game ({}): {}", list.len(), list.join(" "));
    let n = recompiled::install_hooks(&hooks);
    info!("HLE: installed {n} hooks");
    // Debug tools (Debug > Tools in the studio): names, a way to run one
    // function for the CPU-state tool, snapshot parts.
    gcrecomp_core::runtime::tools::set_symbols(recompiled::active().symbols);
    gcrecomp_core::runtime::tools::set_dispatch(|a, c, m| {
        let _ = recompiled::call_function_by_address(a, c, m);
    });
    dbgtools::init();
}

/// Work done whenever the CPU reaches an interrupt point or idles: hand GPU
/// work over, mix audio, raise due retrace/alarm interrupts.
/// `idle`: the CPU has nothing to run, so also flush small GPU batches.
pub fn idle_tick(ctx: &mut CpuContext, mem: &mut MemoryManager, idle: bool) {
    let retrace = vi::poll();
    if idle || retrace || mem.gx_fifo.len() >= 16 * 1024 {
        hle::with_gx(|gx| gx.pump(mem));
    }
    if retrace {
        settings::apply_patch_data(mem);
    }
    gcrecomp_core::runtime::tools::poll_snapshot(ctx, mem);
    alarm::poll();
    audio::pump(ctx, mem);
}

struct App {
    window: Option<Arc<Window>>,
    renderer: Option<gx_render::GxRenderer>,
    frames: Receiver<Frame>,
    last: Option<Frame>,
    dirty: bool,
    titled: bool,
}

fn window_title() -> String {
    let s = settings::get();
    if !s.title.is_empty() {
        return s.title.clone();
    }
    disc::title().unwrap_or_else(|| "GameCube game".into())
}

impl App {
    /// Esc: pause and ask "Quit the game?". Returns true for Yes.
    fn confirm_quit(&mut self) -> bool {
        use std::sync::atomic::Ordering;
        vi::PAUSED.store(true, Ordering::Relaxed);
        let mut dialog = rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Info)
            .set_title(window_title())
            .set_description("Quit the game?")
            .set_buttons(rfd::MessageButtons::YesNo);
        if let Some(w) = &self.window {
            dialog = dialog.set_parent(w.as_ref());
        }
        let quit = dialog.show() == rfd::MessageDialogResult::Yes;
        input::release_all();
        vi::PAUSED.store(false, Ordering::Relaxed);
        quit
    }

    fn toggle_fullscreen(&self) {
        if let Some(w) = &self.window {
            let full = w.fullscreen().is_some();
            w.set_fullscreen(if full { None } else { Some(winit::window::Fullscreen::Borderless(None)) });
        }
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &winit::event_loop::ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let s = settings::get();
        let mut attrs = Window::default_attributes()
            .with_title(window_title())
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
                let pressed = event.state.is_pressed() && !event.repeat;
                match event.physical_key {
                    PhysicalKey::Code(KeyCode::Escape) => {
                        if pressed && self.confirm_quit() {
                            event_loop.exit();
                        }
                        return;
                    }
                    PhysicalKey::Code(KeyCode::F11) => {
                        if pressed {
                            self.toggle_fullscreen();
                        }
                        return;
                    }
                    PhysicalKey::Code(KeyCode::F5) => {
                        if pressed {
                            dbgtools::request_snapshot();
                        }
                        return;
                    }
                    _ => {}
                }
                input::on_key(event.physical_key, event.state.is_pressed());
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let n = match button {
                    winit::event::MouseButton::Left => 1,
                    winit::event::MouseButton::Right => 2,
                    winit::event::MouseButton::Middle => 3,
                    _ => return,
                };
                input::on_mouse_button(n, state.is_pressed());
            }
            WindowEvent::Focused(false) => input::release_all(),
            WindowEvent::Resized(s) => {
                if let Some(r) = self.renderer.as_mut() {
                    r.resize(s.width, s.height);
                }
                self.dirty = true;
            }
            WindowEvent::RedrawRequested => {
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

    fn device_event(
        &mut self,
        _event_loop: &winit::event_loop::ActiveEventLoop,
        _id: winit::event::DeviceId,
        event: winit::event::DeviceEvent,
    ) {
        if let winit::event::DeviceEvent::MouseMotion { delta } = event {
            if self.window.as_ref().is_some_and(|w| w.has_focus()) {
                input::on_mouse_motion(delta.0, delta.1);
            }
        }
    }

    fn about_to_wait(&mut self, _event_loop: &winit::event_loop::ActiveEventLoop) {
        if let Ok(f) = self.frames.recv_timeout(std::time::Duration::from_millis(4)) {
            self.last = Some(f);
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
        if !self.titled && disc::title().is_some() {
            if let Some(w) = &self.window {
                w.set_title(&window_title());
                self.titled = true;
            }
        }
    }
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    // Every panic names the recompiled function it happened in, so the studio's
    // Debug page (and `--cli debug`) can point at the code.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log::error!(
            "PANIC in function 0x{:08X}: {info}",
            gcrecomp_core::runtime::last_call()
        );
        gcrecomp_core::runtime::tools::on_crash(&info.to_string());
        default_hook(info);
    }));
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
        titled: false,
    };
    event_loop.run_app(&mut app)?;
    Ok(())
}
