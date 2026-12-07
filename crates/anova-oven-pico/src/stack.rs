//! Stack headroom: how close this run has come to overflowing the stack.
//!
//! cortex-m-rt's `paint-stack` feature fills the whole stack with
//! `STACK_PAINT_VALUE` before `main`. The stack grows down from
//! `_stack_start` towards `_stack_end`, and every word it uses loses its
//! paint, so the paint still intact at the bottom is the headroom no call
//! has reached yet. An overflow runs straight into the persist region and
//! the RTT buffer below `_stack_end`, with nothing to stop it; this is the
//! early warning.

use cortex_m_rt::STACK_PAINT_VALUE;

extern "C" {
    // Linker-script symbols; only their addresses mean anything.
    static _stack_end: u32;
    static _stack_start: u32;
}

/// Bytes of stack never used since boot. Scans up from the bottom, so it
/// costs one read per free word: well under a millisecond.
pub fn free_min_bytes() -> u32 {
    let bottom = core::ptr::addr_of!(_stack_end);
    let top = core::ptr::addr_of!(_stack_start);
    let mut word = bottom;
    // SAFETY: every word in [_stack_end, _stack_start) is RAM reserved for
    // the stack; reading it is harmless even while it is in use.
    while word < top && unsafe { word.read_volatile() } == STACK_PAINT_VALUE {
        word = unsafe { word.add(1) };
    }
    (word as usize - bottom as usize) as u32
}
