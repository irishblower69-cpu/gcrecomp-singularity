//! Controllers: the PAD and SI libraries, fed by keyboard, mouse and SDL
//! gamepads (including GameCube controller adapters), with bindings and port
//! routing from `input.ini` next to the executable.
//!
//! input.ini sections:
//!   [keyboard]  GC control = key name     (A = Space, StickUp = W, CUp = I, ...)
//!   [gamepad]   GC control = pad button   (A = South, Z = RB, L = LT, ...)
//!   [ports]     port1..4 = keyboard | gamepad1-4 | keyboard+gamepad1 | none
//!               mouse_cstick = yes/no, gyro = off | stick | cstick
//! Sticks and analog triggers of gamepads are always analog. Anything not in
//! the file keeps its default (see `DEFAULT_*`).

use gcrecomp_core::runtime::context::CpuContext;
use gcrecomp_core::runtime::memory::MemoryManager;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use winit::keyboard::{KeyCode, PhysicalKey};

// SDK pad.h button bits.
const LEFT: u16 = 0x0001;
const RIGHT: u16 = 0x0002;
const DOWN: u16 = 0x0004;
const UP: u16 = 0x0008;
const Z: u16 = 0x0010;
const R: u16 = 0x0020;
const L: u16 = 0x0040;
pub const A: u16 = 0x0100;
const B: u16 = 0x0200;
const X: u16 = 0x0400;
const Y: u16 = 0x0800;
const START: u16 = 0x1000;

/// GameCube controls a binding can drive. Buttons use their PAD bit; the
/// rest are stick directions and the walk modifier.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Ctl {
    Button(u16),
    StickUp,
    StickDown,
    StickLeft,
    StickRight,
    CUp,
    CDown,
    CLeft,
    CRight,
    Modifier,
}

fn ctl(name: &str) -> Option<Ctl> {
    Some(match name.to_ascii_lowercase().as_str() {
        "a" => Ctl::Button(A),
        "b" => Ctl::Button(B),
        "x" => Ctl::Button(X),
        "y" => Ctl::Button(Y),
        "z" => Ctl::Button(Z),
        "l" => Ctl::Button(L),
        "r" => Ctl::Button(R),
        "start" => Ctl::Button(START),
        "dup" => Ctl::Button(UP),
        "ddown" => Ctl::Button(DOWN),
        "dleft" => Ctl::Button(LEFT),
        "dright" => Ctl::Button(RIGHT),
        "stickup" => Ctl::StickUp,
        "stickdown" => Ctl::StickDown,
        "stickleft" => Ctl::StickLeft,
        "stickright" => Ctl::StickRight,
        "cup" => Ctl::CUp,
        "cdown" => Ctl::CDown,
        "cleft" => Ctl::CLeft,
        "cright" => Ctl::CRight,
        "modifier" => Ctl::Modifier,
        _ => return None,
    })
}

const DEFAULT_KEYBOARD: &[(&str, &str)] = &[
    ("A", "Space"),
    ("B", "X"),
    ("X", "C"),
    ("Y", "V"),
    ("Z", "Z"),
    ("L", "Q"),
    ("R", "E"),
    ("Start", "Enter"),
    ("DUp", "Up"),
    ("DDown", "Down"),
    ("DLeft", "Left"),
    ("DRight", "Right"),
    ("StickUp", "W"),
    ("StickDown", "S"),
    ("StickLeft", "A"),
    ("StickRight", "D"),
    ("CUp", "I"),
    ("CDown", "K"),
    ("CLeft", "J"),
    ("CRight", "L"),
    ("Modifier", "LShift"),
];

const DEFAULT_GAMEPAD: &[(&str, &str)] = &[
    ("A", "South"),
    ("B", "West"),
    ("X", "East"),
    ("Y", "North"),
    ("Z", "RB"),
    ("L", "LT"),
    ("R", "RT"),
    ("Start", "Start"),
    ("DUp", "DUp"),
    ("DDown", "DDown"),
    ("DLeft", "DLeft"),
    ("DRight", "DRight"),
];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Source {
    Keyboard,
    Gamepad(usize),
    Both(usize),
    None,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Gyro {
    Off,
    Stick,
    CStick,
}

struct Config {
    /// Key name (lowercase) -> controls.
    keys: HashMap<String, Vec<Ctl>>,
    /// Gamepad button bit -> controls.
    pad: Vec<(u32, Ctl)>,
    ports: [Source; 4],
    mouse_cstick: bool,
    gyro: Gyro,
}

fn load_config() -> Config {
    let text = crate::settings::exe_dir()
        .and_then(|d| std::fs::read_to_string(d.join("input.ini")).ok())
        .unwrap_or_default();
    let mut kb: HashMap<String, String> =
        DEFAULT_KEYBOARD.iter().map(|(c, k)| (c.to_ascii_lowercase(), k.to_string())).collect();
    let mut gp: HashMap<String, String> =
        DEFAULT_GAMEPAD.iter().map(|(c, k)| (c.to_ascii_lowercase(), k.to_string())).collect();
    let mut ports = [Source::Both(0), Source::Gamepad(1), Source::Gamepad(2), Source::Gamepad(3)];
    let mut mouse_cstick = false;
    let mut gyro = Gyro::Off;
    let mut section = String::new();
    for line in text.lines() {
        let line = line.split(';').next().unwrap_or("").trim();
        if line.starts_with('[') {
            section = line.trim_matches(|c| c == '[' || c == ']').to_ascii_lowercase();
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let (k, v) = (k.trim().to_ascii_lowercase(), v.trim().to_string());
        match section.as_str() {
            "keyboard" => {
                kb.insert(k, v);
            }
            "gamepad" => {
                gp.insert(k, v);
            }
            "ports" => match k.as_str() {
                "mouse_cstick" => mouse_cstick = matches!(v.to_ascii_lowercase().as_str(), "yes" | "1" | "true" | "on"),
                "gyro" => {
                    gyro = match v.to_ascii_lowercase().as_str() {
                        "stick" => Gyro::Stick,
                        "cstick" => Gyro::CStick,
                        _ => Gyro::Off,
                    }
                }
                p if p.starts_with("port") => {
                    if let Some(i) = p[4..].parse::<usize>().ok().filter(|i| (1..=4).contains(i)) {
                        ports[i - 1] = parse_source(&v);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    let mut keys: HashMap<String, Vec<Ctl>> = HashMap::new();
    for (c, k) in &kb {
        if let Some(c) = ctl(c) {
            for key in k.split(',').map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()) {
                keys.entry(key).or_default().push(c);
            }
        }
    }
    let mut pad = Vec::new();
    for (c, b) in &gp {
        if let (Some(c), Some(bit)) = (ctl(c), crate::sdl::BUTTONS.iter().position(|n| n.eq_ignore_ascii_case(b.trim()))) {
            pad.push((1u32 << bit, c));
        }
    }
    log::info!("[input] ports {ports:?}, mouse C-stick {mouse_cstick}, gyro {gyro:?}");
    Config {
        keys,
        pad,
        ports,
        mouse_cstick,
        gyro,
    }
}

fn parse_source(v: &str) -> Source {
    let v = v.to_ascii_lowercase().replace(' ', "");
    let pad_no = |s: &str| s.trim_start_matches("gamepad").parse::<usize>().ok().filter(|n| (1..=4).contains(n)).map(|n| n - 1);
    if v == "keyboard" {
        Source::Keyboard
    } else if let Some(rest) = v.strip_prefix("keyboard+") {
        pad_no(rest).map_or(Source::Keyboard, Source::Both)
    } else if v.starts_with("gamepad") {
        pad_no(&v).map_or(Source::None, Source::Gamepad)
    } else {
        Source::None
    }
}

fn config() -> &'static Config {
    static C: OnceLock<Config> = OnceLock::new();
    C.get_or_init(load_config)
}

/// input.ini name of a key.
fn key_name(code: KeyCode) -> Option<String> {
    let s = format!("{code:?}");
    let n = if let Some(l) = s.strip_prefix("Key") {
        l.to_string()
    } else if let Some(d) = s.strip_prefix("Digit") {
        d.to_string()
    } else if let Some(a) = s.strip_prefix("Arrow") {
        a.to_string()
    } else {
        match code {
            KeyCode::ShiftLeft => "LShift".into(),
            KeyCode::ShiftRight => "RShift".into(),
            KeyCode::ControlLeft => "LCtrl".into(),
            KeyCode::ControlRight => "RCtrl".into(),
            KeyCode::AltLeft => "LAlt".into(),
            KeyCode::AltRight => "RAlt".into(),
            _ => s,
        }
    };
    Some(n.to_ascii_lowercase())
}

/// Held keys / mouse buttons, by input.ini name.
static HELD: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Mouse movement since the last poll (C-stick), x and y in pixels.
static MOUSE: Mutex<(f32, f32)> = Mutex::new((0.0, 0.0));

fn set_held(name: String, pressed: bool) {
    let mut h = HELD.lock().unwrap_or_else(|e| e.into_inner());
    h.retain(|n| *n != name);
    if pressed {
        h.push(name);
    }
}

/// Called from the window thread for every key event.
pub fn on_key(key: PhysicalKey, pressed: bool) {
    if let PhysicalKey::Code(code) = key {
        if let Some(n) = key_name(code) {
            set_held(n, pressed);
        }
    }
}

/// Mouse button 1-3 (left, right, middle).
pub fn on_mouse_button(n: u32, pressed: bool) {
    set_held(format!("mouse{n}"), pressed);
}

pub fn on_mouse_motion(dx: f64, dy: f64) {
    if config().mouse_cstick {
        let mut m = MOUSE.lock().unwrap_or_else(|e| e.into_inner());
        m.0 += dx as f32;
        m.1 += dy as f32;
    }
}

/// Forget held keys (after a modal dialog swallowed their key-up events).
pub fn release_all() {
    HELD.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// One controller's state in GameCube units.
#[derive(Clone, Copy, Default, Debug)]
pub struct Pad {
    pub buttons: u16,
    pub stick: [i8; 2],
    pub cstick: [i8; 2],
    pub triggers: [u8; 2],
    pub connected: bool,
}

/// Full deflection in GameCube stick units (official controllers reach ~±100).
const FULL: f32 = 100.0;

fn keyboard_pad() -> Pad {
    let cfg = config();
    let held = HELD.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut p = Pad {
        connected: true,
        ..Default::default()
    };
    let (mut sx, mut sy, mut cx, mut cy) = (0f32, 0f32, 0f32, 0f32);
    let mut walk = false;
    for k in &held {
        for c in cfg.keys.get(k).into_iter().flatten() {
            match *c {
                Ctl::Button(b) => p.buttons |= b,
                Ctl::StickUp => sy += 1.0,
                Ctl::StickDown => sy -= 1.0,
                Ctl::StickLeft => sx -= 1.0,
                Ctl::StickRight => sx += 1.0,
                Ctl::CUp => cy += 1.0,
                Ctl::CDown => cy -= 1.0,
                Ctl::CLeft => cx -= 1.0,
                Ctl::CRight => cx += 1.0,
                Ctl::Modifier => walk = true,
            }
        }
    }
    let scale = if walk { FULL * 0.5 } else { FULL };
    p.stick = [(sx.clamp(-1.0, 1.0) * scale) as i8, (sy.clamp(-1.0, 1.0) * scale) as i8];
    p.cstick = [(cx.clamp(-1.0, 1.0) * FULL) as i8, (cy.clamp(-1.0, 1.0) * FULL) as i8];
    if cfg.mouse_cstick {
        let mut m = MOUSE.lock().unwrap_or_else(|e| e.into_inner());
        let (mx, my) = ((m.0 / 8.0).clamp(-1.0, 1.0), (m.1 / 8.0).clamp(-1.0, 1.0));
        *m = (m.0 * 0.5, m.1 * 0.5);
        if p.cstick == [0, 0] {
            p.cstick = [(mx * FULL) as i8, (-my * FULL) as i8];
        }
    }
    p.triggers = [
        if p.buttons & L != 0 { 255 } else { 0 },
        if p.buttons & R != 0 { 255 } else { 0 },
    ];
    p
}

fn to_stick(x: f32, y: f32) -> [i8; 2] {
    // Small dead zone, then the GameCube's octagon-ish full range.
    let dz = |v: f32| if v.abs() < 0.12 { 0.0 } else { v };
    [(dz(x) * FULL).clamp(-127.0, 127.0) as i8, (dz(y) * FULL).clamp(-127.0, 127.0) as i8]
}

fn gamepad_pad(raw: &crate::sdl::RawPad) -> Pad {
    let cfg = config();
    let mut p = Pad {
        connected: true,
        stick: to_stick(raw.axes[0], raw.axes[1]),
        cstick: to_stick(raw.axes[2], raw.axes[3]),
        triggers: [(raw.triggers[0] * 255.0) as u8, (raw.triggers[1] * 255.0) as u8],
        ..Default::default()
    };
    for &(bit, c) in &cfg.pad {
        if raw.buttons & bit != 0 {
            if let Ctl::Button(b) = c {
                p.buttons |= b;
            }
        }
    }
    if let Some(g) = raw.gyro {
        // Turning the controller tilts the chosen stick (yaw = x, pitch = y).
        let v = [(-g[1] / 3.0).clamp(-1.0, 1.0), (g[0] / 3.0).clamp(-1.0, 1.0)];
        let s = to_stick(v[0], v[1]);
        match cfg.gyro {
            Gyro::Stick if p.stick == [0, 0] => p.stick = s,
            Gyro::CStick if p.cstick == [0, 0] => p.cstick = s,
            _ => {}
        }
    }
    p
}

fn merge(a: Pad, b: Pad) -> Pad {
    let pick = |x: [i8; 2], y: [i8; 2]| if x != [0, 0] { x } else { y };
    Pad {
        buttons: a.buttons | b.buttons,
        stick: pick(a.stick, b.stick),
        cstick: pick(a.cstick, b.cstick),
        triggers: [a.triggers[0].max(b.triggers[0]), a.triggers[1].max(b.triggers[1])],
        connected: a.connected || b.connected,
    }
}

/// Test aid: `GCRECOMP_AUTOPRESS="600:START,900:A"` holds a button for 10 PADRead
/// polls starting at the given poll count (scripted runs without a human).
fn autopress() -> u16 {
    static SCRIPT: OnceLock<Vec<(u32, u16)>> = OnceLock::new();
    static POLLS: AtomicU32 = AtomicU32::new(0);
    let script = SCRIPT.get_or_init(|| {
        std::env::var("GCRECOMP_AUTOPRESS")
            .unwrap_or_default()
            .split(',')
            .filter_map(|e| {
                let (t, b) = e.split_once(':')?;
                Some((t.trim().parse().ok()?, button_bits(b)))
            })
            .collect()
    });
    let n = POLLS.fetch_add(1, Ordering::Relaxed);
    script
        .iter()
        .filter(|(t, _)| n >= *t && n < t + 10)
        .fold(0, |acc, (_, b)| acc | b)
}

fn button_bits(names: &str) -> u16 {
    names
        .split('+')
        .map(|b| match ctl(b.trim()) {
            Some(Ctl::Button(bit)) => bit,
            _ => match b.trim() {
                "UP" => UP,
                "DOWN" => DOWN,
                "LEFT" => LEFT,
                "RIGHT" => RIGHT,
                _ => 0,
            },
        })
        .fold(0, |a, b| a | b)
}

/// Remote control for automated play: `GCRECOMP_CONTROL=<file>`. Lines appended to
/// the file run in order, one PADRead poll at a time:
///   `[p2..p4] hold <BUTTONS|-> <stick x> <stick y> <polls>`, `wait <polls>`,
///   `shot <path.png>`. Each finished command logs `[ctl] done <line>`.
#[derive(Default)]
struct Control {
    offset: u64,
    line: u32,
    partial: String,
    queues: [std::collections::VecDeque<(u32, u16, [i8; 2], u32)>; 4],
    used: [bool; 4],
}

static SHOT_PATHS: Mutex<std::collections::VecDeque<String>> = Mutex::new(std::collections::VecDeque::new());

fn control() -> [Option<(u16, [i8; 2])>; 4] {
    use std::io::{Read, Seek};
    static PATH: OnceLock<Option<String>> = OnceLock::new();
    static STATE: Mutex<Option<Control>> = Mutex::new(None);
    let Some(path) = PATH.get_or_init(|| std::env::var("GCRECOMP_CONTROL").ok()).as_ref() else {
        return [None; 4];
    };
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = guard.get_or_insert_with(Control::default);
    if let Ok(mut f) = std::fs::File::open(path) {
        if f.seek(std::io::SeekFrom::Start(st.offset)).is_ok() {
            let mut buf = String::new();
            if let Ok(n) = f.read_to_string(&mut buf) {
                st.offset += n as u64;
                st.partial.push_str(&buf);
            }
        }
    }
    while let Some(nl) = st.partial.find('\n') {
        let line: String = st.partial.drain(..=nl).collect();
        st.line += 1;
        let mut w: Vec<&str> = line.split_whitespace().collect();
        let port = match w.first().copied() {
            Some(p @ ("p1" | "p2" | "p3" | "p4")) => {
                w.remove(0);
                (p.as_bytes()[1] - b'1') as usize
            }
            _ => 0,
        };
        st.used[port] = true;
        let queue = &mut st.queues[port];
        let num = |i: usize| w.get(i).and_then(|v| v.parse::<i32>().ok()).unwrap_or(0);
        match w.first().copied() {
            Some("hold") => {
                let stick = [num(2).clamp(-127, 127) as i8, num(3).clamp(-127, 127) as i8];
                queue.push_back((st.line, button_bits(w.get(1).unwrap_or(&"-")), stick, num(4).max(1) as u32));
            }
            Some("wait") => queue.push_back((st.line, 0, [0, 0], num(1).max(1) as u32)),
            Some("shot") => {
                if let Some(p) = w.get(1) {
                    queue.push_back((st.line | 1 << 31, 0, [0, 0], 0));
                    SHOT_PATHS.lock().unwrap_or_else(|e| e.into_inner()).push_back(p.to_string());
                }
            }
            _ => {}
        }
    }
    let mut out = [None; 4];
    for (port, queue) in st.queues.iter_mut().enumerate() {
        while let Some(&(line, _, _, 0)) = queue.front() {
            queue.pop_front();
            if let Some(p) = SHOT_PATHS.lock().unwrap_or_else(|e| e.into_inner()).pop_front() {
                *crate::gx_render::SHOT_REQUEST.lock().unwrap_or_else(|e| e.into_inner()) = Some(p);
            }
            log::info!("[ctl] done {}", line & 0x7FFF_FFFF);
        }
        if let Some((line, buttons, stick, left)) = queue.front_mut() {
            *left -= 1;
            out[port] = Some((*buttons, *stick));
            if *left == 0 {
                log::info!("[ctl] done {line}");
                queue.pop_front();
            }
        } else if st.used[port] {
            out[port] = Some((0, [0, 0]));
        }
    }
    out
}

/// The four ports' current state.
fn poll_ports() -> [Pad; 4] {
    let cfg = config();
    let raw = crate::sdl::pads();
    let gp = |i: usize| raw.get(i).map(gamepad_pad);
    let ctl = control();
    let auto = autopress();
    let mut pads = [Pad::default(); 4];
    for (i, src) in cfg.ports.iter().enumerate() {
        pads[i] = match *src {
            Source::Keyboard => keyboard_pad(),
            Source::Gamepad(n) => gp(n).unwrap_or_default(),
            Source::Both(n) => gp(n).map_or_else(keyboard_pad, |g| merge(keyboard_pad(), g)),
            Source::None => Pad::default(),
        };
        if let Some((buttons, stick)) = ctl[i] {
            pads[i].buttons |= buttons;
            if stick != [0, 0] {
                pads[i].stick = stick;
            }
            pads[i].connected = true;
        }
    }
    pads[0].buttons |= auto;
    pads[0].connected |= auto != 0;
    pads
}

/// u32 PADRead(PADStatus status[4]): 12-byte records (button u16, stick x/y,
/// substick x/y, trigger L/R, analog A/B, err). Returns the rumble mask (none).
pub fn pad_read(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let base = ctx.gpr[3];
    let mut pads = poll_ports();
    crate::intro::pad(&mut pads);
    crate::dbgtools::input(&mut pads);
    for (i, p) in pads.iter().enumerate() {
        CONNECTED[i].store(p.connected, Ordering::Relaxed);
        let a = base + 12 * i as u32;
        let mut rec = [0u8; 12];
        if p.connected {
            rec[0..2].copy_from_slice(&p.buttons.to_be_bytes());
            rec[2] = p.stick[0] as u8;
            rec[3] = p.stick[1] as u8;
            rec[4] = p.cstick[0] as u8;
            rec[5] = p.cstick[1] as u8;
            rec[6] = p.triggers[0];
            rec[7] = p.triggers[1];
            rec[8] = if p.buttons & A != 0 { 255 } else { 0 };
            rec[9] = if p.buttons & B != 0 { 255 } else { 0 };
            rec[10] = 0; // PAD_ERR_NONE
        } else {
            rec[10] = (-1i8) as u8; // PAD_ERR_NO_CONTROLLER
        }
        let _ = mem.write_bytes(a, &rec);
    }
    ctx.gpr[3] = 0;
    true
}

// --- The rest of the PAD / SI libraries ---------------------------------------

/// Ports that last read as connected.
static CONNECTED: [std::sync::atomic::AtomicBool; 4] = [
    std::sync::atomic::AtomicBool::new(true),
    std::sync::atomic::AtomicBool::new(false),
    std::sync::atomic::AtomicBool::new(false),
    std::sync::atomic::AtomicBool::new(false),
];

/// SI device type of a standard GameCube controller.
const SI_GC_CONTROLLER: u32 = 0x0900_0000;
/// SI_ERROR_NO_RESPONSE: nothing plugged in.
const SI_NO_RESPONSE: u32 = 0x08;

fn si_type(chan: u32) -> u32 {
    match CONNECTED.get(chan as usize) {
        Some(c) if c.load(Ordering::Relaxed) => SI_GC_CONTROLLER,
        _ => SI_NO_RESPONSE,
    }
}

/// Sampling callback registered with PADSetSamplingCallback; run once per retrace.
static SAMPLING_CB: AtomicU32 = AtomicU32::new(0);

fn pad_set_sampling_callback(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    SAMPLING_CB.store(ctx.gpr[3], Ordering::Relaxed);
    false
}

/// Once per retrace: the controllers were "polled", run the sampling callback.
pub fn on_retrace() {
    let cb = SAMPLING_CB.load(Ordering::Relaxed);
    if cb != 0 {
        crate::irq::raise(crate::irq::Pending {
            callback: cb,
            r3: 0,
            r4: 0,
            before: None,
        });
    }
}

fn ret(ctx: &mut CpuContext, v: u32) -> bool {
    ctx.gpr[3] = v;
    true
}

/// PADReset / PADRecalibrate(mask): our pads are always ready.
fn pad_reset(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    ret(ctx, 1)
}

/// PADSync(): no reset in progress.
fn pad_sync(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    ret(ctx, 1)
}

/// Gamepad (SDL index) driving a port, for rumble.
fn port_gamepad(port: usize) -> Option<usize> {
    match config().ports.get(port)? {
        Source::Gamepad(n) | Source::Both(n) => Some(*n),
        _ => None,
    }
}

/// PADControlMotor(chan, cmd): 1 = rumble, 0 / 2 = stop.
fn pad_control_motor(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    if let Some(n) = port_gamepad(ctx.gpr[3] as usize) {
        crate::sdl::rumble(n, ctx.gpr[4] == 1);
    }
    true
}

/// PADControlAllMotors(const u32 cmds[4])
fn pad_control_all_motors(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    for port in 0..4 {
        let cmd = mem.read_u32(ctx.gpr[3] + 4 * port as u32).unwrap_or(0);
        if let Some(n) = port_gamepad(port) {
            crate::sdl::rumble(n, cmd == 1);
        }
    }
    true
}

/// SIProbe(chan) / SIGetType(chan)
fn si_get_type(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    let t = si_type(ctx.gpr[3]);
    ret(ctx, t)
}

/// SIGetTypeAsync(chan, callback(chan, type)): answer at the next interrupt point.
fn si_get_type_async(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    let (chan, cb) = (ctx.gpr[3], ctx.gpr[4]);
    let t = si_type(chan);
    if cb != 0 {
        crate::irq::raise(crate::irq::Pending {
            callback: cb,
            r3: chan,
            r4: t,
            before: None,
        });
    }
    ret(ctx, t)
}

/// SIBusy / SIIsChanBusy: the serial interface is never busy.
fn si_idle(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    ret(ctx, 0)
}

pub fn install(h: &mut HashMap<&'static str, gcrecomp_core::runtime::hle::HookFn>) {
    crate::sdl::start();
    h.insert("PADRead", pad_read);
    h.insert("PADReset", pad_reset);
    h.insert("PADRecalibrate", pad_reset);
    h.insert("PADSync", pad_sync);
    h.insert("PADControlMotor", pad_control_motor);
    h.insert("PADControlAllMotors", pad_control_all_motors);
    h.insert("PADSetSamplingCallback", pad_set_sampling_callback);
    h.insert("SIProbe", si_get_type);
    h.insert("SIGetType", si_get_type);
    h.insert("SIGetTypeAsync", si_get_type_async);
    h.insert("SIBusy", si_idle);
    h.insert("SIIsChanBusy", si_idle);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources_parse() {
        assert_eq!(parse_source("keyboard+gamepad1"), Source::Both(0));
        assert_eq!(parse_source("gamepad3"), Source::Gamepad(2));
        assert_eq!(parse_source("keyboard"), Source::Keyboard);
        assert_eq!(parse_source("none"), Source::None);
    }

    #[test]
    fn key_names() {
        assert_eq!(key_name(KeyCode::KeyW).as_deref(), Some("w"));
        assert_eq!(key_name(KeyCode::ArrowUp).as_deref(), Some("up"));
        assert_eq!(key_name(KeyCode::ShiftLeft).as_deref(), Some("lshift"));
        assert_eq!(key_name(KeyCode::Enter).as_deref(), Some("enter"));
        assert_eq!(key_name(KeyCode::Digit1).as_deref(), Some("1"));
    }
}
