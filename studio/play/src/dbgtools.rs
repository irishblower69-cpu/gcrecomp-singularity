//! Game-runtime debug tools (see gcrecomp_core::runtime::tools for the CPU and
//! memory ones). All write to the tools folder (`GCRECOMP_TOOLS_DIR`):
//!
//! | switch | file | tool |
//! |---|---|---|
//! | `GCRECOMP_MMIO_LOG=1` | mmio.jsonl, mmio.txt | hardware register reads/writes by block and function; polling loops |
//! | `GCRECOMP_THREAD_LOG=1` | threads.jsonl | OSThread switches, sleeps, wakes, interrupts, alarms; deadlocks |
//! | `GCRECOMP_GX_DUMP=frame[:count]` | gx-frame-NNNNN.txt | every FIFO command of those frames + GPU state at the end |
//! | `GCRECOMP_GX_MARKERS=1` | (RenderDoc) | a debug marker per draw in the render pass |
//! | `GCRECOMP_INPUT_RECORD=file` (`1`: input.gcin in the tools folder) | file | controller state per PADRead |
//! | `GCRECOMP_INPUT_PLAY=file` | | replay a recording, or a Dolphin .dtm movie |
//! | F5 in the game window | snap-NNN-hotkey/ | snapshot: RAM, ARAM, registers, GX state, threads, MMIO |

use gcrecomp_core::runtime::tools;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

fn env_on(k: &str) -> bool {
    std::env::var(k).is_ok_and(|v| !v.trim().is_empty() && v.trim() != "0")
}

/// Register the snapshot parts and start the background writers.
pub fn init() {
    tools::init();
    tools::add_snapshot_part(|dir, _| {
        crate::aram::with_aram(|a| {
            let _ = std::fs::write(dir.join("aram.bin"), a);
        });
    });
    tools::add_snapshot_part(|dir, _| {
        let _ = std::fs::write(dir.join("gx-state.txt"), gx_state_text());
    });
    tools::add_snapshot_part(|dir, _| {
        let _ = std::fs::write(dir.join("threads.txt"), crate::sched::describe());
    });
    tools::add_snapshot_part(|dir, _| {
        if mmio_on() {
            let _ = std::fs::write(dir.join("mmio.txt"), mmio_table());
        }
    });
    if mmio_on() {
        std::thread::spawn(|| loop {
            std::thread::sleep(std::time::Duration::from_secs(2));
            tools::write_file("mmio.txt", &mmio_table());
        });
    }
}

// ------------------------------------------------------------------ MMIO --

pub fn mmio_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| env_on("GCRECOMP_MMIO_LOG"))
}

/// Register block and name for a hardware address (YAGCD).
pub fn mmio_name(a: u32) -> String {
    let off = a & 0xFFF;
    let block = match a & 0xFFFF_F000 {
        0xCC00_0000 => "CP",
        0xCC00_1000 => "PE",
        0xCC00_2000 => "VI",
        0xCC00_3000 => "PI",
        0xCC00_4000 => "MI",
        0xCC00_5000 => "DSP/AR",
        0xCC00_6000 => match off {
            0x000..=0x3FF => "DI",
            0x400..=0x7FF => "SI",
            0x800..=0xBFF => "EXI",
            _ => "AI",
        },
        0xCC00_8000 => "GX FIFO",
        _ => "?",
    };
    let named = match a {
        0xCC00_0000 => "CP_STATUS",
        0xCC00_0002 => "CP_CONTROL",
        0xCC00_100A => "PE_INTERRUPT",
        0xCC00_100E => "PE_TOKEN",
        0xCC00_2002 => "VI_DCR",
        0xCC00_201C => "VI_TFBL",
        0xCC00_2024 => "VI_BFBL",
        0xCC00_202C | 0xCC00_202E => "VI_POS (beam)",
        0xCC00_2030 => "VI_DI0",
        0xCC00_3000 => "PI_INTSR (cause)",
        0xCC00_3004 => "PI_INTMR (mask)",
        0xCC00_300C => "PI_FIFO_BASE",
        0xCC00_3014 => "PI_FIFO_WPTR",
        0xCC00_3024 => "PI_RESET",
        0xCC00_500A => "DSP_CSR",
        0xCC00_5016 => "AR_MODE",
        0xCC00_5020 => "AR_MMADDR",
        0xCC00_5024 => "AR_ARADDR",
        0xCC00_5028 | 0xCC00_502A => "AR_CNT",
        0xCC00_5030 => "AI_DMA_START_HI",
        0xCC00_6000 => "DI_SR",
        0xCC00_6004 => "DI_CVR",
        0xCC00_6008 => "DI_CMDBUF0",
        0xCC00_601C => "DI_CR",
        0xCC00_6400 => "SI_C0OUTBUF",
        0xCC00_6430 => "SI_POLL",
        0xCC00_6434 => "SI_COMCSR",
        0xCC00_6438 => "SI_SR",
        0xCC00_6800 => "EXI0_CSR",
        0xCC00_680C => "EXI0_CR",
        0xCC00_6814 => "EXI1_CSR",
        0xCC00_6828 => "EXI2_CSR",
        0xCC00_6C00 => "AI_CR",
        0xCC00_6C04 => "AI_VR",
        0xCC00_6C08 => "AI_SCNT",
        0xCC00_6C0C => "AI_IT",
        _ => "",
    };
    if named.is_empty() {
        format!("{block}+0x{off:03X}")
    } else {
        format!("{block} {named}")
    }
}

#[derive(Default, Clone, Copy)]
struct Stat {
    reads: u64,
    writes: u64,
    last_write: u32,
    last_func: u32,
    /// Reads in the current 1 s window, and in the busiest window so far.
    window: u64,
    peak: u64,
}

static MMIO: Mutex<Option<HashMap<u32, Stat>>> = Mutex::new(None);
static MMIO_LINES: AtomicU32 = AtomicU32::new(0);
static WINDOW: AtomicU64 = AtomicU64::new(0);

/// A hardware-register access (from mmio::read / mmio::write).
pub fn mmio(addr: u32, size: u32, write: bool, value: Option<u32>) {
    let func = gcrecomp_core::runtime::last_call();
    let sec = tools::elapsed_ms() / 1000;
    let mut g = MMIO.lock().unwrap_or_else(|e| e.into_inner());
    let m = g.get_or_insert_with(HashMap::new);
    if WINDOW.swap(sec, Relaxed) != sec {
        for s in m.values_mut() {
            s.peak = s.peak.max(s.window);
            s.window = 0;
        }
    }
    let s = m.entry(addr).or_default();
    s.last_func = func;
    if write {
        s.writes += 1;
        s.last_write = value.unwrap_or(0);
    } else {
        s.reads += 1;
        s.window += 1;
        if s.window == 200_000 {
            // Same register read 200k times in a second: a polling loop.
            tools::out(
                "mmio.jsonl",
                &format!(
                    "{{\"t\":{},\"op\":\"poll\",\"addr\":\"{addr:08X}\",\"reg\":{:?},\"func\":\"{func:08X}\",\"name\":{:?},\"value\":\"{}\"}}",
                    tools::elapsed_ms(),
                    mmio_name(addr),
                    tools::name(func),
                    value.map(|v| format!("{v:08X}")).unwrap_or_default()
                ),
            );
            log::warn!(
                "[mmio] {} (0x{addr:08X}) polled 200000 times in a second by {}: waiting for a bit that never changes?",
                mmio_name(addr),
                tools::name(func)
            );
        }
    }
    drop(g);
    if MMIO_LINES.fetch_add(1, Relaxed) < 5000 {
        tools::out(
            "mmio.jsonl",
            &format!(
                "{{\"t\":{},\"op\":\"{}\",\"addr\":\"{addr:08X}\",\"size\":{size},\"reg\":{:?},\"value\":\"{}\",\"func\":\"{func:08X}\",\"name\":{:?}}}",
                tools::elapsed_ms(),
                if write { "write" } else { "read" },
                mmio_name(addr),
                value.map(|v| format!("{v:08X}")).unwrap_or_default(),
                tools::name(func)
            ),
        );
    }
}

fn mmio_table() -> String {
    let g = MMIO.lock().unwrap_or_else(|e| e.into_inner());
    let Some(m) = g.as_ref() else { return String::new() };
    let mut v: Vec<(&u32, &Stat)> = m.iter().collect();
    v.sort_by_key(|(a, _)| **a);
    let mut s = String::from("# address\tregister\treads\twrites\tpeak_reads_per_s\tlast_write\tlast_function\n");
    for (a, st) in v {
        s += &format!(
            "{a:08X}\t{}\t{}\t{}\t{}\t{:08X}\t{}\n",
            mmio_name(*a),
            st.reads,
            st.writes,
            st.peak.max(st.window),
            st.last_write,
            tools::name(st.last_func)
        );
    }
    s
}

// --------------------------------------------------------------- threads --

pub fn threads_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| env_on("GCRECOMP_THREAD_LOG"))
}

static THREAD_LINES: AtomicU32 = AtomicU32::new(0);

/// One scheduler/interrupt event (a JSON object body without braces).
pub fn thread_event(body: &str) {
    if !threads_on() {
        return;
    }
    if THREAD_LINES.fetch_add(1, Relaxed) < 50_000 {
        tools::out("threads.jsonl", &format!("{{\"t\":{},{body}}}", tools::elapsed_ms()));
    }
}

/// OS interrupt numbers (__OSInterrupt).
pub fn irq_name(n: u32) -> &'static str {
    const N: [&str; 27] = [
        "MEM_0", "MEM_1", "MEM_2", "MEM_3", "MEM_ADDRESS", "DSP_AI", "DSP_ARAM", "DSP_DSP", "AI_AI", "EXI_0_EXI",
        "EXI_0_TC", "EXI_0_EXT", "EXI_1_EXI", "EXI_1_TC", "EXI_1_EXT", "EXI_2_EXI", "EXI_2_TC", "PI_CP",
        "PI_PE_TOKEN", "PI_PE_FINISH", "PI_SI", "PI_DI", "PI_RSW", "PI_ERROR", "PI_VI", "PI_DEBUG", "PI_HSP",
    ];
    N.get(n as usize).copied().unwrap_or("?")
}

/// When the CPU last started idling with no runnable thread (0 = it isn't).
static IDLE_SINCE: AtomicU64 = AtomicU64::new(0);

/// Idle with nothing runnable: after 3 s of that, report a deadlock (once per stall).
pub fn idle_without_threads(describe: impl FnOnce() -> String) {
    static REPORTED: AtomicBool = AtomicBool::new(false);
    let now = tools::elapsed_ms().max(1);
    let since = IDLE_SINCE.load(Relaxed);
    if since == 0 {
        IDLE_SINCE.store(now, Relaxed);
        REPORTED.store(false, Relaxed);
        return;
    }
    if now.saturating_sub(since) > 3000 && !REPORTED.swap(true, Relaxed) {
        let d = describe();
        log::warn!("[sched] no thread has been runnable for 3 s (deadlock?):\n{d}");
        thread_event(&format!("\"ev\":\"deadlock\",\"threads\":{:?}", d));
    }
}

/// A thread got the CPU: not idle any more.
pub fn thread_ran() {
    IDLE_SINCE.store(0, Relaxed);
}

// --------------------------------------------------------------------- GX --

/// Frames to dump: (first, count).
pub fn gx_dump_range() -> Option<(u64, u64)> {
    static R: OnceLock<Option<(u64, u64)>> = OnceLock::new();
    *R.get_or_init(|| {
        let v = std::env::var("GCRECOMP_GX_DUMP").ok()?;
        let mut p = v.split(':');
        let first = p.next()?.trim().parse().ok()?;
        let count = p.next().and_then(|c| c.trim().parse().ok()).unwrap_or(1);
        Some((first, count))
    })
}

pub fn gx_markers() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| env_on("GCRECOMP_GX_MARKERS"))
}

/// Latest GX state description, kept by the GX thread for snapshots.
pub static GX_STATE: Mutex<String> = Mutex::new(String::new());

fn gx_state_text() -> String {
    GX_STATE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

// ------------------------------------------------------------------ input --

use crate::input::Pad;

enum Replay {
    Text(Vec<[Pad; 4]>),
}

static POLL: AtomicU64 = AtomicU64::new(0);

/// Record and/or replace this PADRead's controller state.
pub fn input(pads: &mut [Pad; 4]) {
    let n = POLL.fetch_add(1, Relaxed);
    static PLAY: OnceLock<Option<Replay>> = OnceLock::new();
    let play = PLAY.get_or_init(|| {
        let path = std::env::var("GCRECOMP_INPUT_PLAY").ok().filter(|p| !p.is_empty())?;
        let r = load_replay(Path::new(&path));
        match &r {
            Some(Replay::Text(v)) => log::info!("[input] replaying {} polls from {path}", v.len()),
            None => log::warn!("[input] can't read {path}"),
        }
        r
    });
    if let Some(Replay::Text(v)) = play {
        if let Some(p) = v.get(n as usize) {
            *pads = *p;
        } else if n as usize == v.len() {
            log::info!("[input] replay finished at poll {n}");
        }
    }
    static REC: OnceLock<Option<Mutex<std::fs::File>>> = OnceLock::new();
    let rec = REC.get_or_init(|| {
        let mut path = std::env::var("GCRECOMP_INPUT_RECORD").ok().filter(|p| !p.is_empty() && p != "0")?;
        if path == "1" {
            // input.gcin in the tools folder.
            path = tools::dir()?.join("input.gcin").display().to_string();
        }
        let mut f = std::fs::File::create(&path).ok()?;
        use std::io::Write;
        let _ = writeln!(f, "# GCRecomp input recording: one line per PADRead; per port: buttons stickX stickY cX cY L R connected");
        log::info!("[input] recording to {path}");
        Some(Mutex::new(f))
    });
    if let Some(f) = rec {
        use std::io::Write;
        let line: Vec<String> = pads
            .iter()
            .map(|p| {
                format!(
                    "{:04X} {} {} {} {} {} {} {}",
                    p.buttons, p.stick[0], p.stick[1], p.cstick[0], p.cstick[1], p.triggers[0], p.triggers[1], p.connected as u8
                )
            })
            .collect();
        let _ = writeln!(f.lock().unwrap_or_else(|e| e.into_inner()), "{}", line.join(" | "));
    }
}

fn load_replay(path: &Path) -> Option<Replay> {
    let data = std::fs::read(path).ok()?;
    if data.starts_with(b"DTM\x1A") {
        return load_dtm(&data);
    }
    let text = String::from_utf8_lossy(&data);
    let mut v = Vec::new();
    for line in text.lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty()) {
        let mut pads = [Pad::default(); 4];
        for (i, port) in line.split('|').take(4).enumerate() {
            let f: Vec<&str> = port.split_whitespace().collect();
            if f.len() < 8 {
                continue;
            }
            let num = |s: &str| s.parse::<i32>().unwrap_or(0);
            pads[i] = Pad {
                buttons: u16::from_str_radix(f[0], 16).unwrap_or(0),
                stick: [num(f[1]) as i8, num(f[2]) as i8],
                cstick: [num(f[3]) as i8, num(f[4]) as i8],
                triggers: [num(f[5]) as u8, num(f[6]) as u8],
                connected: f[7] == "1",
            };
        }
        v.push(pads);
    }
    Some(Replay::Text(v))
}

/// Dolphin movie: 256-byte header, then one 8-byte GCPadStatus per plugged-in
/// controller per input poll (byte 0x0B = controller bitmask).
fn load_dtm(d: &[u8]) -> Option<Replay> {
    if d.len() < 0x100 {
        return None;
    }
    let mask = d[0x0B] & 0x0F;
    let ports: Vec<usize> = (0..4).filter(|i| mask & (1 << i) != 0).collect();
    if ports.is_empty() {
        return None;
    }
    let mut v = Vec::new();
    let mut at = 0x100;
    while at + 8 * ports.len() <= d.len() {
        let mut pads = [Pad::default(); 4];
        for &p in &ports {
            let e = &d[at..at + 8];
            at += 8;
            let bit = |byte: u8, b: u8| byte & (1 << b) != 0;
            let mut buttons = 0u16;
            for (on, mask) in [
                (bit(e[0], 0), 0x1000), // Start
                (bit(e[0], 1), 0x0100), // A
                (bit(e[0], 2), 0x0200), // B
                (bit(e[0], 3), 0x0400), // X
                (bit(e[0], 4), 0x0800), // Y
                (bit(e[0], 5), 0x0010), // Z
                (bit(e[0], 6), 0x0008), // Up
                (bit(e[0], 7), 0x0004), // Down
                (bit(e[1], 0), 0x0001), // Left
                (bit(e[1], 1), 0x0002), // Right
                (bit(e[1], 2), 0x0040), // L
                (bit(e[1], 3), 0x0020), // R
            ] {
                if on {
                    buttons |= mask;
                }
            }
            pads[p] = Pad {
                buttons,
                triggers: [e[2], e[3]],
                stick: [(e[4] as i32 - 128) as i8, (e[5] as i32 - 128) as i8],
                cstick: [(e[6] as i32 - 128) as i8, (e[7] as i32 - 128) as i8],
                connected: true,
            };
        }
        v.push(pads);
    }
    log::info!("[input] Dolphin movie: {} polls, ports {:?}", v.len(), ports);
    Some(Replay::Text(v))
}

/// Snapshot hook used by the window (F5).
pub fn request_snapshot() {
    if tools::dir().is_none() {
        log::warn!("F5 snapshot: no tools folder (run from the studio's Debug > Tools, or set GCRECOMP_TOOLS_DIR)");
    }
    tools::request_snapshot();
}
