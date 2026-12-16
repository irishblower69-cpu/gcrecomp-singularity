//! `longjmp` support for recompiled code.
//!
//! On the GameCube, `longjmp` reloads the stack pointer and link register that
//! `setjmp` saved and returns from `setjmp` a second time, dropping every frame
//! in between. Recompiled functions are native Rust frames, so the host does it
//! by unwinding: the `longjmp` replacement restores the registers, sets the
//! target here and returns; generated code checks [`unwinding`] after every call
//! and returns at once, until it reaches the function that called `setjmp`
//! (identified by the address after that call, the `lr` setjmp saved). That
//! function calls [`landed`] and carries on after its `setjmp` call, with r3 set
//! to the value passed to `longjmp`.
//!
//! Jumps into another stack (coroutines, like Mario Party's process system) are
//! handled by the game runtime, which runs each such stack on a host thread of
//! its own and resumes it the same way.

use std::cell::Cell;

thread_local! {
    /// Per host thread: each stack the game jumps between runs on its own.
    static UNWINDING: Cell<bool> = const { Cell::new(false) };
    static TARGET: Cell<u32> = const { Cell::new(0) };
}

/// Target that no `setjmp` call has: unwinds the whole host thread.
pub const TO_ROOT: u32 = 0xFFFF_FFFF;

/// Checked by generated code after every call.
#[inline(always)]
pub fn unwinding() -> bool {
    UNWINDING.with(|u| u.get())
}

/// Address just after the `setjmp` call being returned to.
#[inline(always)]
pub fn target() -> u32 {
    TARGET.with(|t| t.get())
}

/// Start unwinding to the `setjmp` call that returns to `ret`.
pub fn unwind_to(ret: u32) {
    TARGET.with(|t| t.set(ret));
    UNWINDING.with(|u| u.set(true));
}

/// The function that called `setjmp` was reached: stop unwinding.
#[inline(always)]
pub fn landed() {
    UNWINDING.with(|u| u.set(false));
}

// --- Recognising setjmp / longjmp --------------------------------------------

/// First instructions of the Metrowerks runtime's `__setjmp`:
/// mflr r5; mfcr r6; stw r5,0(r3); stw r6,4(r3); stw r1,8(r3).
const SETJMP: [u32; 5] = [0x7CA8_02A6, 0x7CC0_0026, 0x90A3_0000, 0x90C3_0004, 0x9023_0008];
/// ... and of `longjmp`:
/// lwz r5,0(r3); lwz r6,4(r3); mtlr r5; mtcrf 0xFF,r6; lwz r1,8(r3).
const LONGJMP: [u32; 5] = [0x80A3_0000, 0x80C3_0004, 0x7CA8_03A6, 0x7CCF_F120, 0x8023_0008];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    SetJmp,
    LongJmp,
}

/// Is the code starting with these instruction words `setjmp` or `longjmp`?
pub fn kind(words: &[u32]) -> Option<Kind> {
    if words.starts_with(&SETJMP) {
        Some(Kind::SetJmp)
    } else if words.starts_with(&LONGJMP) {
        Some(Kind::LongJmp)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_setjmp_and_longjmp() {
        assert_eq!(kind(&[0x7CA802A6, 0x7CC00026, 0x90A30000, 0x90C30004, 0x90230008, 0]), Some(Kind::SetJmp));
        assert_eq!(kind(&[0x80A30000, 0x80C30004, 0x7CA803A6, 0x7CCFF120, 0x80230008]), Some(Kind::LongJmp));
        assert_eq!(kind(&[0x7CA802A6, 0x7CC00026]), None);
    }
}
