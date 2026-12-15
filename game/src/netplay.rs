//! Online play (netplay), Dolphin-style: every player runs the same game and
//! only controller inputs travel over the network, in lockstep.
//!
//! * The host (`--host PORT --players N`) is player 1 and waits for N-1
//!   players to join (`--join ADDRESS:PORT`); each joiner gets the next port.
//! * Each PADRead ("poll") every machine sends its own controller state for
//!   poll `n + delay` to the host; the host merges all players' inputs for a
//!   poll and sends the result to everyone. Nobody runs poll `n` until its
//!   merged inputs have arrived, so all games see identical input.
//! * For the games to stay identical, everything else that could differ
//!   between PCs is made deterministic while netplay is on: game time follows
//!   video fields instead of the PC clock (`runtime::ppc` virtual timebase),
//!   audio frames, load pacing and GPU status follow it too (see `hle`,
//!   `audio`, `mmio`, `gx_host`), the host's 60 FPS / widescreen choice and its
//!   memory card are sent to everyone, and the joiner checks that it runs the
//!   same game.exe and disc.
//! * Every 300 polls each machine hashes main RAM; the host compares and
//!   reports a desync if they ever differ.
//!
//! Messages are `[type u8][length u32 LE][payload]` over TCP.

use crate::input::Pad;
use gcrecomp_core::runtime::memory::MemoryManager;
use std::collections::{BTreeMap, HashMap};
use std::io::{BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PROTOCOL: u32 = 1;
const MAGIC: &[u8; 4] = b"GDLN";
/// Polls between RAM-hash comparisons.
const HASH_EVERY: u32 = 300;

const MSG_HELLO: u8 = 1;
const MSG_WELCOME: u8 = 2;
const MSG_REJECT: u8 = 3;
const MSG_START: u8 = 4;
const MSG_INPUT: u8 = 5;
const MSG_FRAME: u8 = 6;
const MSG_HASH: u8 = 7;
const MSG_DESYNC: u8 = 8;

#[derive(Clone, Debug)]
pub enum Role {
    Host { port: u16, players: usize },
    Join { addr: String },
}

/// Settings and data the host hands every player before the game starts.
#[derive(Clone, Debug, Default)]
pub struct Shared {
    pub fps60: bool,
    pub widescreen: bool,
    pub delay: u32,
    /// Wall-clock seconds (since 2000) at session start, for save timestamps.
    pub base_time: u32,
    /// The host's memory card: (file name, .gci bytes), in slot order.
    pub card: Vec<(String, Vec<u8>)>,
}

static ACTIVE: AtomicBool = AtomicBool::new(false);
static STATUS: Mutex<String> = Mutex::new(String::new());
static SESSION: Mutex<Option<Session>> = Mutex::new(None);
static SHARED: Mutex<Option<Shared>> = Mutex::new(None);

/// Netplay is running (deterministic mode on).
pub fn active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// This machine hosts the online session.
pub fn hosting() -> bool {
    active()
        && SESSION
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|s| s.host)
}

/// Text for the window title ("" offline).
pub fn status() -> String {
    STATUS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn set_status(s: String) {
    log::info!("[net] {s}");
    *STATUS.lock().unwrap_or_else(|e| e.into_inner()) = s;
}

/// The session's shared settings/data (after `start`).
pub fn shared() -> Option<Shared> {
    SHARED.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

// --- wire format -------------------------------------------------------

fn send(w: &Mutex<TcpStream>, ty: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(5 + payload.len());
    buf.push(ty);
    buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    buf.extend_from_slice(payload);
    w.lock().unwrap_or_else(|e| e.into_inner()).write_all(&buf)
}

fn recv(r: &mut impl Read) -> std::io::Result<(u8, Vec<u8>)> {
    let mut h = [0u8; 5];
    r.read_exact(&mut h)?;
    let len = u32::from_le_bytes([h[1], h[2], h[3], h[4]]) as usize;
    if len > 64 << 20 {
        return Err(std::io::Error::other("message too large"));
    }
    let mut p = vec![0u8; len];
    r.read_exact(&mut p)?;
    Ok((h[0], p))
}

/// Little cursor for decoding payloads.
struct Rd<'a>(&'a [u8]);
impl Rd<'_> {
    fn take(&mut self, n: usize) -> &[u8] {
        let n = n.min(self.0.len());
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        a
    }
    fn u8(&mut self) -> u8 {
        self.take(1).first().copied().unwrap_or(0)
    }
    fn u32(&mut self) -> u32 {
        let b = self.take(4);
        let mut a = [0u8; 4];
        a[..b.len()].copy_from_slice(b);
        u32::from_le_bytes(a)
    }
    fn u64(&mut self) -> u64 {
        let b = self.take(8);
        let mut a = [0u8; 8];
        a[..b.len()].copy_from_slice(b);
        u64::from_le_bytes(a)
    }
    fn bytes(&mut self) -> Vec<u8> {
        let n = self.u32() as usize;
        self.take(n).to_vec()
    }
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    out.extend_from_slice(&(b.len() as u32).to_le_bytes());
    out.extend_from_slice(b);
}

const PAD_BYTES: usize = 9;

fn encode_pad(p: &Pad, out: &mut Vec<u8>) {
    out.extend_from_slice(&p.buttons.to_be_bytes());
    out.extend_from_slice(&[
        p.stick[0] as u8,
        p.stick[1] as u8,
        p.cstick[0] as u8,
        p.cstick[1] as u8,
        p.triggers[0],
        p.triggers[1],
        p.connected as u8,
    ]);
}

fn decode_pad(b: &[u8]) -> Pad {
    let g = |i: usize| b.get(i).copied().unwrap_or(0);
    Pad {
        buttons: u16::from_be_bytes([g(0), g(1)]),
        stick: [g(2) as i8, g(3) as i8],
        cstick: [g(4) as i8, g(5) as i8],
        triggers: [g(6), g(7)],
        connected: g(8) != 0,
    }
}

fn encode_shared(s: &Shared, port: usize, players: usize) -> Vec<u8> {
    let mut out = vec![port as u8, players as u8, s.fps60 as u8, s.widescreen as u8];
    out.extend_from_slice(&s.delay.to_le_bytes());
    out.extend_from_slice(&s.base_time.to_le_bytes());
    out.extend_from_slice(&(s.card.len() as u32).to_le_bytes());
    for (name, data) in &s.card {
        put_bytes(&mut out, name.as_bytes());
        put_bytes(&mut out, data);
    }
    out
}

fn decode_shared(p: &[u8]) -> (Shared, usize, usize) {
    let mut r = Rd(p);
    let port = r.u8() as usize;
    let players = r.u8() as usize;
    let fps60 = r.u8() != 0;
    let widescreen = r.u8() != 0;
    let delay = r.u32();
    let base_time = r.u32();
    let n = r.u32();
    let card = (0..n)
        .map(|_| (String::from_utf8_lossy(&r.bytes()).into_owned(), r.bytes()))
        .collect();
    (
        Shared {
            fps60,
            widescreen,
            delay,
            base_time,
            card,
        },
        port,
        players,
    )
}

// --- identity checks -----------------------------------------------------

fn hash_bytes(mut h: u64, data: &[u8]) -> u64 {
    let mut chunks = data.chunks_exact(8);
    for c in &mut chunks {
        let w = u64::from_le_bytes(c.try_into().unwrap());
        h = (h ^ w).rotate_left(29).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
    for &b in chunks.remainder() {
        h = (h ^ b as u64).wrapping_mul(0x100_0000_01B3);
    }
    h
}

/// Hash of this game.exe (players must run the same build).
fn exe_hash() -> u64 {
    std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::read(p).ok())
        .map_or(0, |b| hash_bytes(0x1234, &b))
}

/// Hash identifying the disc image: its size plus the first 4 MB (header,
/// apploader, game executable and file table).
fn disc_hash(iso: &str) -> u64 {
    let Ok(mut f) = std::fs::File::open(iso) else {
        return 0;
    };
    let size = f.metadata().map_or(0, |m| m.len());
    let mut buf = vec![0u8; 4 << 20];
    let n = f.read(&mut buf).unwrap_or(0);
    hash_bytes(size, &buf[..n])
}

/// Hash of main RAM (desync check).
fn ram_hash(mem: &MemoryManager) -> u64 {
    hash_bytes(0x5EED, mem.ram_slice())
}

// --- session -------------------------------------------------------------

enum Event {
    Msg(usize, u8, Vec<u8>),
    Gone(usize),
}

struct Session {
    host: bool,
    /// This machine's controller port (0-3).
    me: usize,
    players: usize,
    delay: u32,
    /// Polls completed so far.
    poll: u32,
    /// Merged inputs per poll.
    frames: BTreeMap<u32, [Pad; 4]>,
    /// Host: inputs received per poll, per port.
    inputs: HashMap<u32, [Option<Pad>; 4]>,
    /// Host: hashes per poll, per port.
    hashes: HashMap<u32, [Option<u64>; 4]>,
    /// Peers (host: one per joined player, indexed by port; joiner: the host at 0).
    peers: HashMap<usize, Arc<Mutex<TcpStream>>>,
    events: Receiver<Event>,
    /// Ports still connected (host's view).
    alive: [bool; 4],
    /// Lost the connection: keep playing with local input only.
    offline: bool,
    desynced: bool,
}

fn spawn_reader(stream: TcpStream, id: usize, tx: Sender<Event>) {
    std::thread::Builder::new()
        .name(format!("net-rx-{id}"))
        .spawn(move || {
            let mut r = BufReader::new(stream);
            loop {
                match recv(&mut r) {
                    Ok((ty, p)) => {
                        if tx.send(Event::Msg(id, ty, p)).is_err() {
                            return;
                        }
                    }
                    Err(_) => {
                        let _ = tx.send(Event::Gone(id));
                        return;
                    }
                }
            }
        })
        .expect("spawn net reader");
}

fn hello(iso: &str) -> Vec<u8> {
    let mut p = MAGIC.to_vec();
    p.extend_from_slice(&PROTOCOL.to_le_bytes());
    p.extend_from_slice(&exe_hash().to_le_bytes());
    p.extend_from_slice(&disc_hash(iso).to_le_bytes());
    p
}

/// Connect (join) or wait for everyone (host), exchange settings, and switch
/// the runtime to deterministic mode. Called on the game thread before the
/// game starts. `local` is this player's own settings and memory card (used
/// as the session's when hosting). Errors are shown to the player.
pub fn start(role: &Role, iso: &str, local: Shared) -> Result<Shared, String> {
    let (tx, rx) = channel();
    let mut peers = HashMap::new();
    let (shared, me, players) = match role {
        Role::Host { port, players } => {
            let players = (*players).clamp(2, 4);
            let listener = TcpListener::bind(("0.0.0.0", *port))
                .map_err(|e| format!("Can't open port {port} for hosting: {e}"))?;
            let my_hello = hello(iso);
            let mut writers: Vec<(usize, Arc<Mutex<TcpStream>>)> = Vec::new();
            while writers.len() + 1 < players {
                set_status(format!(
                    "Online: hosting on port {port}, waiting for players ({}/{players})",
                    writers.len() + 1
                ));
                let (stream, addr) = listener.accept().map_err(|e| e.to_string())?;
                let _ = stream.set_nodelay(true);
                let w = Arc::new(Mutex::new(stream.try_clone().map_err(|e| e.to_string())?));
                let mut r = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
                let reject = |w: &Mutex<TcpStream>, why: &str| {
                    log::warn!("[net] rejected {addr}: {why}");
                    let _ = send(w, MSG_REJECT, why.as_bytes());
                };
                match recv(&mut r) {
                    Ok((MSG_HELLO, p)) if p.get(..4) == Some(&MAGIC[..]) => {
                        let mut rd = Rd(&p[4..]);
                        let (proto, exe, disc) = (rd.u32(), rd.u64(), rd.u64());
                        let mut mine = Rd(&my_hello[4..]);
                        let (_, my_exe, my_disc) = (mine.u32(), mine.u64(), mine.u64());
                        if proto != PROTOCOL || exe != my_exe {
                            reject(&w, "Different game version: copy the host's game.exe.");
                            continue;
                        }
                        if disc != my_disc {
                            reject(&w, "Different disc image: use the same Gauntlet: Dark Legacy (USA) .iso as the host.");
                            continue;
                        }
                    }
                    _ => {
                        reject(&w, "Not a Gauntlet netplay client.");
                        continue;
                    }
                }
                let port_no = writers.len() + 1;
                log::info!("[net] player {} joined from {addr}", port_no + 1);
                writers.push((port_no, w));
                spawn_reader(stream, port_no, tx.clone());
            }
            let shared = local;
            for (p, w) in &writers {
                send(w, MSG_WELCOME, &encode_shared(&shared, *p, players))
                    .map_err(|e| e.to_string())?;
            }
            for (_, w) in &writers {
                send(w, MSG_START, &[]).map_err(|e| e.to_string())?;
            }
            for (p, w) in writers {
                peers.insert(p, w);
            }
            (shared, 0, players)
        }
        Role::Join { addr } => {
            set_status(format!("Online: connecting to {addr}..."));
            let stream = connect(addr)?;
            let _ = stream.set_nodelay(true);
            let w = Arc::new(Mutex::new(stream.try_clone().map_err(|e| e.to_string())?));
            send(&w, MSG_HELLO, &hello(iso)).map_err(|e| e.to_string())?;
            set_status("Online: connected, waiting for the host to start".into());
            let mut r = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
            let (shared, me, players) = match recv(&mut r) {
                Ok((MSG_WELCOME, p)) => decode_shared(&p),
                Ok((MSG_REJECT, p)) => return Err(String::from_utf8_lossy(&p).into_owned()),
                Ok(_) | Err(_) => return Err("The host closed the connection.".into()),
            };
            match recv(&mut r) {
                Ok((MSG_START, _)) => {}
                _ => return Err("The host closed the connection.".into()),
            }
            spawn_reader(stream, 0, tx);
            peers.insert(0, w);
            (shared, me, players)
        }
    };
    let mut alive = [false; 4];
    alive.iter_mut().take(players).for_each(|a| *a = true);
    let host = matches!(role, Role::Host { .. });
    let delay = shared.delay.clamp(1, 30);
    let mut frames = BTreeMap::new();
    // The first `delay` polls have no inputs yet: everyone idle.
    for n in 0..delay {
        frames.insert(n, idle_pads(&alive));
    }
    *SESSION.lock().unwrap_or_else(|e| e.into_inner()) = Some(Session {
        host,
        me,
        players,
        delay,
        poll: 0,
        frames,
        inputs: HashMap::new(),
        hashes: HashMap::new(),
        peers,
        events: rx,
        alive,
        offline: false,
        desynced: false,
    });
    *SHARED.lock().unwrap_or_else(|e| e.into_inner()) = Some(shared.clone());
    ACTIVE.store(true, Ordering::Relaxed);
    gcrecomp_core::runtime::ppc::set_virtual_timebase(true);
    set_status(format!("Online: player {} of {players}", me + 1));
    Ok(shared)
}

fn connect(addr: &str) -> Result<TcpStream, String> {
    use std::net::ToSocketAddrs;
    let addrs: Vec<_> = addr
        .to_socket_addrs()
        .map_err(|e| format!("Can't find host {addr}: {e}"))?
        .collect();
    let mut last = String::new();
    for a in addrs {
        match TcpStream::connect_timeout(&a, Duration::from_secs(10)) {
            Ok(s) => return Ok(s),
            Err(e) => last = e.to_string(),
        }
    }
    Err(format!("Can't connect to {addr}: {last}"))
}

fn idle_pads(alive: &[bool; 4]) -> [Pad; 4] {
    let mut p = [Pad::default(); 4];
    for (i, a) in alive.iter().enumerate() {
        p[i].connected = *a;
    }
    p
}

/// PADRead in netplay: send this machine's controller (`local`) and return
/// everyone's input for this poll, waiting for it if needed. Also runs the
/// periodic RAM-hash desync check.
pub fn exchange(local: Pad, mem: &MemoryManager) -> [Pad; 4] {
    let mut guard = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let Some(s) = guard.as_mut() else {
        return [local, Pad::default(), Pad::default(), Pad::default()];
    };
    let n = s.poll;
    s.poll += 1;
    if s.offline {
        let mut p = [Pad::default(); 4];
        p[s.me] = local;
        p[s.me].connected = true;
        return p;
    }
    if n % HASH_EVERY == 0 && n > 0 {
        let h = ram_hash(mem);
        if s.host {
            s.record_hash(n, 0, h);
        } else if let Some(w) = s.peers.get(&0) {
            let mut p = n.to_le_bytes().to_vec();
            p.extend_from_slice(&h.to_le_bytes());
            let _ = send(w, MSG_HASH, &p);
        }
    }
    // Our input applies `delay` polls from now.
    let target = n + s.delay;
    let mut pad = local;
    pad.connected = true;
    if s.host {
        s.host_input(target, 0, pad);
    } else if let Some(w) = s.peers.get(&0) {
        let mut p = target.to_le_bytes().to_vec();
        p.push(s.me as u8);
        encode_pad(&pad, &mut p);
        if send(w, MSG_INPUT, &p).is_err() {
            s.lost(0);
        }
    }
    let started = Instant::now();
    let mut warned = false;
    loop {
        if let Some(f) = s.frames.remove(&n) {
            return f;
        }
        if s.offline {
            let mut p = [Pad::default(); 4];
            p[s.me] = local;
            p[s.me].connected = true;
            return p;
        }
        match s.events.recv_timeout(Duration::from_millis(250)) {
            Ok(ev) => s.handle(ev),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => s.lost(0),
        }
        if !warned && started.elapsed() > Duration::from_secs(3) {
            warned = true;
            set_status(format!("Online: waiting for other players... (player {})", s.me + 1));
        }
        if warned && s.frames.contains_key(&n) {
            set_status(format!("Online: player {} of {}", s.me + 1, s.players));
        }
    }
}

impl Session {
    fn handle(&mut self, ev: Event) {
        match ev {
            Event::Gone(id) => self.lost(id),
            Event::Msg(from, MSG_INPUT, p) if self.host => {
                let mut r = Rd(&p);
                let poll = r.u32();
                let _port = r.u8();
                // Trust the connection, not the claimed port.
                self.host_input(poll, from, decode_pad(r.take(PAD_BYTES)));
            }
            Event::Msg(_, MSG_FRAME, p) if !self.host => {
                let mut r = Rd(&p);
                let poll = r.u32();
                let mut pads = [Pad::default(); 4];
                for pad in &mut pads {
                    *pad = decode_pad(r.take(PAD_BYTES));
                }
                self.frames.insert(poll, pads);
            }
            Event::Msg(from, MSG_HASH, p) if self.host => {
                let mut r = Rd(&p);
                let (poll, h) = (r.u32(), r.u64());
                self.record_hash(poll, from, h);
            }
            Event::Msg(_, MSG_DESYNC, p) => {
                let poll = Rd(&p).u32();
                self.flag_desync(poll);
            }
            Event::Msg(..) => {}
        }
    }

    /// Host: store one player's input; broadcast the poll once complete.
    fn host_input(&mut self, poll: u32, port: usize, pad: Pad) {
        if port >= 4 {
            return;
        }
        let e = self.inputs.entry(poll).or_insert([None; 4]);
        e[port] = Some(pad);
        self.flush_ready();
    }

    fn flush_ready(&mut self) {
        let ready: Vec<u32> = self
            .inputs
            .iter()
            .filter(|(_, e)| (0..4).all(|i| !self.alive[i] || e[i].is_some()))
            .map(|(k, _)| *k)
            .collect();
        for poll in ready {
            let e = self.inputs.remove(&poll).unwrap_or([None; 4]);
            let mut pads = [Pad::default(); 4];
            for i in 0..4 {
                if self.alive[i] {
                    pads[i] = e[i].unwrap_or_default();
                    pads[i].connected = true;
                }
            }
            let mut p = poll.to_le_bytes().to_vec();
            for pad in &pads {
                encode_pad(pad, &mut p);
            }
            let mut dead = Vec::new();
            for (id, w) in &self.peers {
                if send(w, MSG_FRAME, &p).is_err() {
                    dead.push(*id);
                }
            }
            for id in dead {
                self.lost(id);
            }
            self.frames.insert(poll, pads);
        }
    }

    fn record_hash(&mut self, poll: u32, port: usize, h: u64) {
        let e = self.hashes.entry(poll).or_insert([None; 4]);
        e[port] = Some(h);
        let got: Vec<u64> = (0..4).filter(|&i| self.alive[i]).filter_map(|i| e[i]).collect();
        if got.len() == (0..4).filter(|&i| self.alive[i]).count() {
            self.hashes.remove(&poll);
            if got.iter().any(|&x| x != got[0]) {
                for w in self.peers.values() {
                    let _ = send(w, MSG_DESYNC, &poll.to_le_bytes());
                }
                self.flag_desync(poll);
            } else {
                log::debug!("[net] poll {poll}: in sync");
            }
        }
    }

    fn flag_desync(&mut self, poll: u32) {
        if !self.desynced {
            self.desynced = true;
            log::error!("[net] DESYNC detected at poll {poll}: the games no longer match");
            set_status(format!(
                "Online: player {} of {} - DESYNC (games differ, restart the session)",
                self.me + 1,
                self.players
            ));
        }
    }

    fn lost(&mut self, id: usize) {
        if self.host {
            if self.peers.remove(&id).is_some() {
                self.alive[id] = false;
                log::warn!("[net] player {} disconnected", id + 1);
                set_status(format!("Online: player {} left", id + 1));
                self.flush_ready();
            }
        } else if !self.offline {
            self.offline = true;
            self.peers.clear();
            log::warn!("[net] lost connection to the host; continuing offline");
            set_status("Online: disconnected from host (playing offline)".into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_round_trips() {
        let s = Shared {
            fps60: true,
            widescreen: false,
            delay: 4,
            base_time: 77,
            card: vec![("a.gci".into(), vec![1, 2, 3])],
        };
        let (d, port, players) = decode_shared(&encode_shared(&s, 2, 3));
        assert_eq!((port, players), (2, 3));
        assert!(d.fps60 && !d.widescreen);
        assert_eq!((d.delay, d.base_time), (4, 77));
        assert_eq!(d.card, s.card);
    }

    #[test]
    fn pad_round_trips() {
        let p = Pad {
            buttons: 0x1234,
            stick: [-100, 50],
            cstick: [1, -1],
            triggers: [255, 3],
            connected: true,
        };
        let mut b = Vec::new();
        encode_pad(&p, &mut b);
        let q = decode_pad(&b);
        assert_eq!((q.buttons, q.stick, q.cstick, q.triggers, q.connected), (p.buttons, p.stick, p.cstick, p.triggers, p.connected));
    }
}
