//! Skip intro movies (setting `skip_intro`, on by default).
//!
//! Games play their boot logos / attract movies with a player that stops when
//! a controller button is newly pressed. While such a movie runs, and only when
//! it was started by the game's intro code, the runtime presses A for the
//! player: the same skip a person would do, so the game's own clean-up runs.
//! Story cutscenes (played from other code) are left alone.
//!
//! Gauntlet - Dark Legacy: `PlayVQMovie` from `init_movie` (the Midway logo,
//! ~8 s before the first load).

use gcrecomp_core::runtime::context::CpuContext;
use gcrecomp_core::runtime::memory::MemoryManager;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};

/// Movie players, and the callers (name prefixes) that play intro movies.
const PLAYERS: &[(&str, &[&str])] = &[("PlayVQMovie", &["init_movie"])];

/// An intro movie is playing.
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// PADRead polls since it started.
static POLLS: AtomicU32 = AtomicU32::new(0);

pub fn install(h: &mut std::collections::HashMap<&'static str, gcrecomp_core::runtime::hle::HookFn>) {
    h.insert("PlayVQMovie", play_vq_movie);
}

fn on() -> bool {
    crate::settings::get().skip_intro && std::env::var("GCRECOMP_NO_SKIP_INTRO").is_err()
}

fn play_vq_movie(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    wrap("PlayVQMovie", ctx, mem)
}

/// Run the original player; while it runs, `pad` presses A.
fn wrap(player: &str, ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    static INNER: AtomicBool = AtomicBool::new(false);
    if INNER.load(Relaxed) || !on() {
        return false;
    }
    let caller = gcrecomp_core::runtime::tools::name(ctx.lr.wrapping_sub(4));
    let intro = PLAYERS
        .iter()
        .filter(|(p, _)| *p == player)
        .any(|(_, callers)| callers.iter().any(|c| caller.starts_with(c)));
    if !intro {
        return false;
    }
    let Some(addr) = recompiled::active().symbols.iter().find(|s| s.1 == player).map(|s| s.0) else {
        return false;
    };
    log::info!("[intro] skipping the intro movie ({player} from {caller}); skip_intro = 0 in game.ini plays it");
    let lr = ctx.lr;
    INNER.store(true, Relaxed);
    POLLS.store(0, Relaxed);
    ACTIVE.store(true, Relaxed);
    let r = recompiled::call_function_by_address(addr, ctx, mem).ok().flatten();
    ACTIVE.store(false, Relaxed);
    INNER.store(false, Relaxed);
    ctx.lr = lr;
    if let Some(v) = r {
        ctx.gpr[3] = v;
    }
    true
}

/// Called by PADRead: press A on port 1 from the 3rd poll of an intro movie
/// (the player compares against the state when it started, so the first
/// polls stay released and the press is a new one).
pub fn pad(pads: &mut [crate::input::Pad; 4]) {
    if !ACTIVE.load(Relaxed) {
        return;
    }
    if POLLS.fetch_add(1, Relaxed) >= 2 {
        pads[0].buttons |= crate::input::A;
        pads[0].connected = true;
    }
}
