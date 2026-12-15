//! Controller input: keyboard (window thread) and gamepads (gilrs, game thread)
//! feeding the game's PADRead. Player 1 = keyboard merged with the first gamepad;
//! further gamepads are players 2-4.
//!
//! Keyboard: WASD / arrows = stick (arrows also the D-pad), Enter = START,
//! Space = A, X = B, C = X, V = Y, Q = L, E = R, Z = Z.

use gcrecomp_core::runtime::context::CpuContext;
use gcrecomp_core::runtime::memory::MemoryManager;
use std::cell::RefCell;
use std::sync::atomic::{AtomicU32, Ordering};
use winit::keyboard::{KeyCode, PhysicalKey};

// SDK pad.h button bits.
const LEFT: u16 = 0x0001;
const RIGHT: u16 = 0x0002;
const DOWN: u16 = 0x0004;
const UP: u16 = 0x0008;
const Z: u16 = 0x0010;
const R: u16 = 0x0020;
const L: u16 = 0x0040;
const A: u16 = 0x0100;
const B: u16 = 0x0200;
const X: u16 = 0x0400;
const Y: u16 = 0x0800;
const START: u16 = 0x1000;

// Keyboard state: low 16 bits = buttons, then 4 bits of stick directions.
const STICK_L: u32 = 1 << 16;
const STICK_R: u32 = 1 << 17;
const STICK_D: u32 = 1 << 18;
const STICK_U: u32 = 1 << 19;
static KEYS: AtomicU32 = AtomicU32::new(0);

fn key_bits(code: KeyCode) -> u32 {
    match code {
        KeyCode::KeyA => STICK_L,
        KeyCode::KeyD => STICK_R,
        KeyCode::KeyS => STICK_D,
        KeyCode::KeyW => STICK_U,
        KeyCode::ArrowLeft => STICK_L | LEFT as u32,
        KeyCode::ArrowRight => STICK_R | RIGHT as u32,
        KeyCode::ArrowDown => STICK_D | DOWN as u32,
        KeyCode::ArrowUp => STICK_U | UP as u32,
        KeyCode::Enter => START as u32,
        KeyCode::Space => A as u32,
        KeyCode::KeyX => B as u32,
        KeyCode::KeyC => X as u32,
        KeyCode::KeyV => Y as u32,
        KeyCode::KeyQ => L as u32,
        KeyCode::KeyE => R as u32,
        KeyCode::KeyZ => Z as u32,
        _ => 0,
    }
}

/// Called from the window thread for every key event.
pub fn on_key(key: PhysicalKey, pressed: bool) {
    if let PhysicalKey::Code(code) = key {
        let bits = key_bits(code);
        if pressed {
            KEYS.fetch_or(bits, Ordering::Relaxed);
        } else {
            KEYS.fetch_and(!bits, Ordering::Relaxed);
        }
    }
}

/// Forget held keys (after a modal dialog swallowed their key-up events).
pub fn release_all() {
    KEYS.store(0, Ordering::Relaxed);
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

/// Test aid: `GCRECOMP_AUTOPRESS="600:START,900:A"` holds a button for 10 PADRead
/// polls starting at the given poll count (scripted runs without a human).
fn autopress() -> u16 {
    use std::sync::OnceLock;
    static SCRIPT: OnceLock<Vec<(u32, u16)>> = OnceLock::new();
    static POLLS: AtomicU32 = AtomicU32::new(0);
    let script = SCRIPT.get_or_init(|| {
        std::env::var("GCRECOMP_AUTOPRESS")
            .unwrap_or_default()
            .split(',')
            .filter_map(|e| {
                let (t, b) = e.split_once(':')?;
                let bit = match b.trim() {
                    "START" => START,
                    "A" => A,
                    "B" => B,
                    "X" => X,
                    "Y" => Y,
                    "UP" => UP,
                    "DOWN" => DOWN,
                    "LEFT" => LEFT,
                    "RIGHT" => RIGHT,
                    _ => return None,
                };
                Some((t.trim().parse().ok()?, bit))
            })
            .collect()
    });
    let n = POLLS.fetch_add(1, Ordering::Relaxed);
    if script.iter().any(|(t, _)| *t == n) {
        log::info!("[input] autopress at poll {n}");
    }
    script
        .iter()
        .filter(|(t, _)| n >= *t && n < t + 10)
        .fold(0, |acc, (_, b)| acc | b)
}

/// Remote control for automated play: `GCRECOMP_CONTROL=<file>`. Lines appended to
/// the file run in order, one PADRead poll (= one game frame) at a time:
///   `hold <BUTTONS|-> <stick x> <stick y> <polls>`  e.g. `hold A 0 100 30`
///   `wait <polls>`                                  neutral input
///   `shot <path.png>`                               save the next frame
/// BUTTONS is `+`-joined (A+B). Each finished command logs `[ctl] done <line>`.
/// A leading `p2`..`p4` sends `hold`/`wait` to that controller port instead of
/// port 1; each port runs its own queue, so ports act at the same time.
#[derive(Default)]
struct Control {
    offset: u64,
    line: u32,
    partial: String,
    queues: [std::collections::VecDeque<(u32, u16, [i8; 2], u32)>; 4],
    /// Ports that have received any command: they read as connected pads.
    used: [bool; 4],
}

fn button_bits(names: &str) -> u16 {
    names
        .split('+')
        .map(|b| match b.trim() {
            "START" => START,
            "A" => A,
            "B" => B,
            "X" => X,
            "Y" => Y,
            "Z" => Z,
            "L" => L,
            "R" => R,
            "UP" => UP,
            "DOWN" => DOWN,
            "LEFT" => LEFT,
            "RIGHT" => RIGHT,
            _ => 0,
        })
        .fold(0, |a, b| a | b)
}

fn control() -> [Option<(u16, [i8; 2])>; 4] {
    use std::io::{Read, Seek};
    use std::sync::{Mutex, OnceLock};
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
                    // Zero-length entry: taken as soon as it reaches the front.
                    queue.push_back((st.line | 1 << 31, 0, [0, 0], 0));
                    SHOT_PATHS.lock().unwrap_or_else(|e| e.into_inner()).push_back(p.to_string());
                }
            }
            _ => {}
        }
    }
    let mut out = [None; 4];
    for (port, queue) in st.queues.iter_mut().enumerate() {
        // Screenshot entries at the front fire immediately.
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

static SHOT_PATHS: std::sync::Mutex<std::collections::VecDeque<String>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());

fn keyboard_pad(ctl: Option<(u16, [i8; 2])>) -> Pad {
    let (ctl_buttons, ctl_stick) = ctl.unwrap_or((0, [0, 0]));
    let k = KEYS.load(Ordering::Relaxed) | autopress() as u32 | ctl_buttons as u32;
    let axis = |neg: u32, pos: u32| -> i8 {
        match (k & neg != 0, k & pos != 0) {
            (true, false) => -100,
            (false, true) => 100,
            _ => 0,
        }
    };
    let buttons = k as u16;
    Pad {
        buttons,
        stick: if ctl_stick != [0, 0] {
            ctl_stick
        } else {
            [axis(STICK_L, STICK_R), axis(STICK_D, STICK_U)]
        },
        cstick: [0, 0],
        triggers: [
            if buttons & L != 0 { 255 } else { 0 },
            if buttons & R != 0 { 255 } else { 0 },
        ],
        connected: true,
    }
}

thread_local! {
    static GILRS: RefCell<Option<gilrs::Gilrs>> = RefCell::new(gilrs::Gilrs::new().ok());
}

fn gamepads() -> Vec<Pad> {
    use gilrs::{Axis, Button};
    GILRS.with(|g| {
        let mut g = g.borrow_mut();
        let Some(g) = g.as_mut() else {
            return Vec::new();
        };
        while g.next_event().is_some() {}
        let to_i8 = |v: f32| (v.clamp(-1.0, 1.0) * 100.0) as i8;
        g.gamepads()
            .map(|(_, gp)| {
                let map = [
                    (Button::South, A),
                    (Button::East, B),
                    (Button::West, X),
                    (Button::North, Y),
                    (Button::Start, START),
                    (Button::RightTrigger, Z),
                    (Button::LeftTrigger2, L),
                    (Button::RightTrigger2, R),
                    (Button::DPadLeft, LEFT),
                    (Button::DPadRight, RIGHT),
                    (Button::DPadUp, UP),
                    (Button::DPadDown, DOWN),
                ];
                let buttons = map
                    .iter()
                    .filter(|(b, _)| gp.is_pressed(*b))
                    .fold(0, |acc, (_, bit)| acc | bit);
                let trig = |b: Button| {
                    gp.button_data(b).map_or(0, |d| (d.value() * 255.0) as u8)
                };
                Pad {
                    buttons,
                    stick: [to_i8(gp.value(Axis::LeftStickX)), to_i8(gp.value(Axis::LeftStickY))],
                    cstick: [to_i8(gp.value(Axis::RightStickX)), to_i8(gp.value(Axis::RightStickY))],
                    triggers: [trig(Button::LeftTrigger2), trig(Button::RightTrigger2)],
                    connected: true,
                }
            })
            .collect()
    })
}

/// u32 PADRead(PADStatus status[4]): 12-byte records (button u16, stick x/y,
/// substick x/y, trigger L/R, analog A/B, err). Returns the rumble mask (none).
pub fn pad_read(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let base = ctx.gpr[3];
    let mut pads = [Pad::default(); 4];
    let ctl = control();
    let mut gp = gamepads().into_iter();
    let kb = keyboard_pad(ctl[0]);
    let first = gp.next().unwrap_or_default();
    pads[0] = Pad {
        buttons: kb.buttons | first.buttons,
        stick: if kb.stick != [0, 0] { kb.stick } else { first.stick },
        cstick: first.cstick,
        triggers: [kb.triggers[0].max(first.triggers[0]), kb.triggers[1].max(first.triggers[1])],
        connected: true,
    };
    if crate::netplay::active() {
        // Online: this PC's keyboard + first gamepad play this PC's player; the
        // other ports come from the other players over the network.
        pads = crate::netplay::exchange(pads[0], mem);
    } else {
        for (slot, p) in pads.iter_mut().skip(1).zip(gp) {
            *slot = p;
        }
    }
    // Scripted players 2-4 (GCRECOMP_CONTROL `p2 ...`), merged like a gamepad.
    for (slot, c) in pads.iter_mut().zip(ctl).skip(1).filter(|_| !crate::netplay::active()) {
        if let Some((buttons, stick)) = c {
            slot.buttons |= buttons;
            if stick != [0, 0] {
                slot.stick = stick;
            }
            slot.connected = true;
        }
    }
    for (i, p) in pads.iter().enumerate() {
        let a = base + 12 * i as u32;
        let mut rec = [0u8; 12];
        rec[0..2].copy_from_slice(&p.buttons.to_be_bytes());
        rec[2] = p.stick[0] as u8;
        rec[3] = p.stick[1] as u8;
        rec[4] = p.cstick[0] as u8;
        rec[5] = p.cstick[1] as u8;
        rec[6] = p.triggers[0];
        rec[7] = p.triggers[1];
        rec[8] = if p.buttons & A != 0 { 255 } else { 0 };
        rec[9] = if p.buttons & B != 0 { 255 } else { 0 };
        rec[10] = if p.connected { 0 } else { (-1i8) as u8 }; // PAD_ERR_NONE / NO_CONTROLLER
        let _ = mem.write_bytes(a, &rec);
    }
    ctx.gpr[3] = 0;
    true
}
