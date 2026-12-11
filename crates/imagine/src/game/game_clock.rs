//! The game's clocks, and how long a status effect on the character has left. Used by Capture live (`Pipeline::
//! live_tick`) to place the effects' ends, and by the combat bots (auto-heal branch).
//!
//! Found on Rubito, 2026-12-08:
//!   * The client's frame clock: `Mi1stTask` (vtable 0x016CB138, one object: the client's first, root task) +0x5C,
//!     seconds as a float since the client started (9,425 s with the process up 9,426 s; it counted up with the wall
//!     clock). Hundreds of other objects (the other tasks +92, UI windows) hold a copy of it.
//!   * The status effects' expiry and the skills' "ready at" are NOT on that clock but on one behind it by a gap that
//!     changes per login (21.7 s on Rubito 2026-12-08, 14.6 s on 2026-12-10). No stored value runs on that clock (a
//!     search for values counting up 15-30 s behind found none), so [`BuffClock`] works it out from the effects
//!     themselves: an effect's start is its expiry minus its length, and it can't have started after it is seen, so
//!     frame clock - start is never below the gap, and it equals it (within one read) for an effect seen as it is put
//!     on. The game removes an effect from its map when its expiry passes on that clock (two Pulses watched on
//!     2026-12-10, each gone 30 s after it went on). CLEAR-B gets this clock from IMAGINATION's closed bundle
//!     (`Reads._clock_now`).

use crate::memory::{GameMemory, find_u32, u32_at};

const FIRST_TASK_VTABLE: u32 = 0x16CB138;
const CLOCK_AT: i64 = 0x5C;

/// Where `Mi1stTask` is (a pass over memory), for [`clock_now`]. None when it isn't found.
pub fn find_clock(mem: &GameMemory) -> Option<i64> {
    for (r, buf) in mem.scan() {
        if r.base < 0x02000000 {
            continue;
        }
        let buf: &[u8] = &buf;
        let mut p = 0usize;
        while let Some(pp) = find_u32(buf, FIRST_TASK_VTABLE, p) {
            p = pp + 4;
            let at = r.base + pp as i64;
            if clock_now(mem, at).is_some() {
                return Some(at);
            }
        }
    }
    None
}

/// The game's clock now (seconds), from the `Mi1stTask` found by [`find_clock`]; None when it isn't that object any
/// more.
pub fn clock_now(mem: &GameMemory, at: i64) -> Option<f64> {
    let b = mem.read(at, CLOCK_AT as usize + 4)?;
    if u32_at(&b, 0) != FIRST_TASK_VTABLE {
        return None;
    }
    let t = f32::from_le_bytes(b[CLOCK_AT as usize..CLOCK_AT as usize + 4].try_into().ok()?) as f64;
    (t.is_finite() && t > 0.0).then_some(t)
}

/// The effects' clock, worked out from the effects (see the module notes): frame clock - gap. Every "frame clock -
/// start" seen is the gap or more (an effect is seen after it starts), so the smallest one seen is the best: it is
/// exact, within one read, once an effect has been put on while watched. Until then it is too big (the clock looks
/// behind), and [`exact`](Self::exact) says so. A cast seen as it happens pins it too ([`cast_seen`](Self::cast_seen)).
/// Make a new one after a relog.
#[derive(Debug, Default)]
pub struct BuffClock {
    best: Option<f64>,
    /// an effect was put on or refreshed, or a cast was seen, while watched: `best` is the gap
    exact: bool,
    /// the effects' ends at the last read (None before the first read)
    seen: Option<std::collections::HashMap<i32, f32>>,
}

impl BuffClock {
    /// Take in the effects read at frame clock `frame`; the effects' clock now, None until an effect has been seen.
    pub fn update(&mut self, frame: f64, effects: &[Status]) -> Option<f64> {
        // effects with a timer and a real length (not a day-long item, whose "length" is a Unix time)
        let timed = || effects.iter().filter(|e| e.expiry > 0.0 && e.duration > 0 && e.duration < 100_000_000);
        // one put on or refreshed since the last read: its start was just now
        if let Some(seen) = &self.seen
            && timed().any(|e| seen.get(&e.id).is_none_or(|&old| e.expiry > old + 0.2))
        {
            self.exact = true;
        }
        self.seen = Some(timed().map(|e| (e.id, e.expiry)).collect());
        for e in timed() {
            let gap = frame - (e.expiry as f64 - e.duration as f64 / 1000.0);
            if gap >= 0.0 && self.best.is_none_or(|b| gap < b) {
                self.best = Some(gap);
            }
        }
        Some(frame - self.best?)
    }

    /// A cast step seen as it happened (the own last cast's time changed since the last read): its time is the effects'
    /// clock now.
    pub fn cast_seen(&mut self, frame: f64, step_time: f64) {
        let gap = frame - step_time;
        if gap >= 0.0 && self.best.is_none_or(|b| gap < b) {
            self.best = Some(gap);
        }
        self.exact = true;
    }

    /// Whether the gap is known exactly (an effect or a cast was seen as it happened).
    pub fn exact(&self) -> bool {
        self.exact
    }

    /// Start from a gap measured before (an earlier run on the same login).
    pub fn seed(&mut self, gap: f64) {
        if self.best.is_none_or(|b| gap < b) {
            self.best = Some(gap);
        }
    }

    /// The gap now (frame clock - effects' clock), if known.
    pub fn gap(&self) -> Option<f64> {
        self.best
    }
}

/// One status effect on the own character.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Status {
    pub id: i32,
    /// full length in ms (for a day-long item: the Unix time it ends)
    pub duration: u32,
    /// when it ends, on the game's clock (negative: no timer)
    pub expiry: f32,
}

impl Status {
    /// Seconds left at game time `now`; None when it has no timer (it stays until switched off or removed).
    pub fn left(&self, now: f64) -> Option<f64> {
        (self.expiry >= 0.0).then(|| (self.expiry as f64 - now).max(0.0))
    }
}

