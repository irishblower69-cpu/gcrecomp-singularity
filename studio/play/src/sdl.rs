//! The SDL thread: audio output and game controllers. SDL wants one owner
//! thread; everything else talks to it through `play_audio`, `pads` and
//! `rumble`.
//!
//! Controllers go through SDL's GameController layer: XInput / DirectInput
//! pads, PlayStation and Switch controllers, and official / Mayflash GameCube
//! controller adapters (HIDAPI), all with a common layout. Motion sensors
//! (gyro) are read where the controller has them.

use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// One SDL controller's raw state.
#[derive(Clone, Copy, Default, Debug)]
pub struct RawPad {
    /// Bit per `BUTTONS` entry.
    pub buttons: u32,
    /// Left X/Y, right X/Y in -1..1 (Y up positive).
    pub axes: [f32; 4],
    /// Triggers L/R in 0..1.
    pub triggers: [f32; 2],
    /// Gyro (rad/s, pitch/yaw/roll) when the controller has one.
    pub gyro: Option<[f32; 3]>,
}

/// Gamepad button names used in input.ini, in bit order.
pub const BUTTONS: &[&str] = &[
    "South", "East", "West", "North", "Back", "Guide", "Start", "LS", "RS", "LB", "RB", "DUp",
    "DDown", "DLeft", "DRight", "Misc", "LT", "RT",
];

enum Msg {
    Audio(Vec<i16>),
    Rumble(usize, bool),
}

static TX: OnceLock<Mutex<Sender<Msg>>> = OnceLock::new();
static PADS: Mutex<Vec<RawPad>> = Mutex::new(Vec::new());

fn tx() -> &'static Mutex<Sender<Msg>> {
    TX.get_or_init(|| {
        let (tx, rx) = channel();
        std::thread::Builder::new()
            .name("sdl".into())
            .spawn(move || run(rx))
            .expect("spawn sdl thread");
        Mutex::new(tx)
    })
}

/// Start SDL (controllers become visible before the game polls them).
pub fn start() {
    tx();
}

pub fn play_audio(pcm: Vec<i16>) {
    let _ = tx().lock().unwrap_or_else(|e| e.into_inner()).send(Msg::Audio(pcm));
}

pub fn rumble(pad: usize, on: bool) {
    let _ = tx().lock().unwrap_or_else(|e| e.into_inner()).send(Msg::Rumble(pad, on));
}

/// Connected controllers, in the order they were plugged in.
pub fn pads() -> Vec<RawPad> {
    PADS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn run(rx: Receiver<Msg>) {
    sdl2::hint::set("SDL_JOYSTICK_ALLOW_BACKGROUND_EVENTS", "1");
    sdl2::hint::set("SDL_JOYSTICK_HIDAPI_GAMECUBE", "1");
    sdl2::hint::set("SDL_JOYSTICK_HIDAPI_PS4_RUMBLE", "1");
    sdl2::hint::set("SDL_JOYSTICK_HIDAPI_PS5_RUMBLE", "1");
    sdl2::hint::set("SDL_GAMECONTROLLER_USE_BUTTON_LABELS", "0");
    let sdl = match sdl2::init() {
        Ok(s) => s,
        Err(e) => {
            log::warn!("SDL init: {e}");
            for _ in rx {}
            return;
        }
    };
    let audio = open_audio(&sdl);
    let gc = sdl.game_controller().map_err(|e| log::warn!("SDL controllers: {e}")).ok();
    let mut opened: Vec<sdl2::controller::GameController> = Vec::new();
    let mut last_scan = std::time::Instant::now() - Duration::from_secs(10);
    loop {
        match rx.recv_timeout(Duration::from_millis(2)) {
            Ok(Msg::Audio(pcm)) => {
                if let Some(q) = audio.as_ref() {
                    // Keep latency bounded if the game outruns real time.
                    if q.size() < 32_000 {
                        let _ = q.queue_audio(&pcm);
                    }
                }
                continue;
            }
            Ok(Msg::Rumble(i, on)) => {
                if let Some(c) = opened.get_mut(i) {
                    let s = if on { 0xC000 } else { 0 };
                    let _ = c.set_rumble(s, s, if on { 1000 } else { 0 });
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {}
        }
        let Some(gc) = gc.as_ref() else { continue };
        gc.update();
        // Hot-plug: look for new / removed controllers once a second.
        if last_scan.elapsed() > Duration::from_secs(1) {
            last_scan = std::time::Instant::now();
            opened.retain(|c| c.attached());
            let n = gc.num_joysticks().unwrap_or(0);
            for i in 0..n {
                if !gc.is_game_controller(i) {
                    continue;
                }
                let Ok(c) = gc.open(i) else { continue };
                if opened.iter().any(|o| o.instance_id() == c.instance_id()) {
                    continue;
                }
                log::info!("[input] controller {}: {}", opened.len() + 1, c.name());
                let _ = c.sensor_set_enabled(sdl2::sensor::SensorType::Gyroscope, true);
                opened.push(c);
            }
        }
        let state: Vec<RawPad> = opened.iter().map(read_pad).collect();
        *PADS.lock().unwrap_or_else(|e| e.into_inner()) = state;
    }
}

fn read_pad(c: &sdl2::controller::GameController) -> RawPad {
    use sdl2::controller::{Axis, Button};
    let order = [
        Button::A,
        Button::B,
        Button::X,
        Button::Y,
        Button::Back,
        Button::Guide,
        Button::Start,
        Button::LeftStick,
        Button::RightStick,
        Button::LeftShoulder,
        Button::RightShoulder,
        Button::DPadUp,
        Button::DPadDown,
        Button::DPadLeft,
        Button::DPadRight,
        Button::Misc1,
    ];
    let mut buttons = 0u32;
    for (i, b) in order.iter().enumerate() {
        if c.button(*b) {
            buttons |= 1 << i;
        }
    }
    let ax = |a: Axis| c.axis(a) as f32 / 32767.0;
    let triggers = [ax(Axis::TriggerLeft).max(0.0), ax(Axis::TriggerRight).max(0.0)];
    if triggers[0] > 0.5 {
        buttons |= 1 << 16;
    }
    if triggers[1] > 0.5 {
        buttons |= 1 << 17;
    }
    let gyro = if c.sensor_enabled(sdl2::sensor::SensorType::Gyroscope) {
        let mut g = [0f32; 3];
        c.sensor_get_data(sdl2::sensor::SensorType::Gyroscope, &mut g).ok().map(|_| g)
    } else {
        None
    };
    RawPad {
        buttons,
        axes: [ax(Axis::LeftX), -ax(Axis::LeftY), ax(Axis::RightX), -ax(Axis::RightY)],
        triggers,
        gyro,
    }
}

fn open_audio(sdl: &sdl2::Sdl) -> Option<sdl2::audio::AudioQueue<i16>> {
    let audio = sdl.audio().map_err(|e| log::warn!("SDL audio: {e}")).ok()?;
    let spec = sdl2::audio::AudioSpecDesired {
        freq: Some(gcrecomp_ax::SAMPLE_RATE as i32),
        channels: Some(2),
        samples: Some(512),
    };
    let q = audio
        .open_queue::<i16, _>(None, &spec)
        .map_err(|e| log::warn!("SDL audio device: {e}"))
        .ok()?;
    q.resume();
    log::info!("Audio output: {} Hz stereo", gcrecomp_ax::SAMPLE_RATE);
    Some(q)
}
