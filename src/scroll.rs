//! Two-finger scroll takeover. Pure (no Win32), replayable in tests.
//!
//! The firmware clears Confidence on one (or both) fingers of a two-finger scroll; Windows then
//! sees one finger (and moves the cursor) or none, and the scroll stops. Once a two-finger touch
//! is recognised as a scroll (both fingers moving the same way, separation stable) and a finger
//! gets flagged, we emit wheel deltas ourselves and ask the caller to hold the cursor still.

use crate::engine::{dist, Contact, Frame, MAX_STEP, NOMINAL_DT, STALE_MS};

pub const SCROLL_ARM_DIST: f64 = 15.0; // centroid travel (pad units) before a scroll is recognised
pub const SCROLL_MIN_FINGER: f64 = 5.0; // each finger must move at least this on the scroll axis
pub const SCROLL_COHERENCE: f64 = 0.35; // slower finger moves at least this fraction of the faster
pub const SCROLL_SEP_TOL: f64 = 20.0; // allowed finger-separation change (absolute floor)
pub const SCROLL_SEP_FRAC: f64 = 0.75; // ... or this fraction of centroid travel
pub const PINCH_DIST: f64 = 40.0; // separation change that marks a pinch/zoom
pub const OPPOSE_DIST: f64 = 10.0; // fingers moving opposite ways by this much: not a scroll
pub const SCROLL_MAX_EVENT: i32 = 480; // clamp one wheel event (4 notches)
pub const DEFAULT_SCROLL_GAIN: f64 = 1.0; // wheel delta per pad unit
pub const SCROLL_TAIL_MS: f64 = 120.0; // one finger left after a scroll: real lifts take <= 28 ms
// Horizontal swipe over a browser: Back/Forward once the taken-over part of the swipe has
// travelled this far (pad units, ~8 mm). Measured flagged swipes: 250-1160 units.
pub const NAV_SWIPE_DIST: f64 = 200.0;
pub const MOVED_ON_FACTOR: f64 = 4.0;
// Two-finger tap (right click) that the firmware flagged: Windows then never right-clicks.
pub const TAP2_MAX_MS: f64 = 180.0; // touch-down to lift; measured 49-86 ms
pub const TAP2_MAX_MOVE: f64 = 24.0; // per finger, pad units (~1 mm); measured 0-1 // Watching gives up after this x SCROLL_ARM_DIST without arming

// Inertia after an owned stroke lifts: p(t) = v0 * tau * (1 - e^(-t/tau)).
pub const DEFAULT_INERTIA_TAU_MS: f64 = 300.0; // coast distance ~ v0 * tau
pub const INERTIA_MIN_V: f64 = 0.5; // wheel units/ms below which there is no coast
pub const INERTIA_STOP_V: f64 = 0.05; // coast ends when speed decays to this
pub const INERTIA_MAX_V: f64 = 5.0; // cap on release speed
pub const INERTIA_MAX_MS: f64 = 2000.0; // hard duration cap
pub const INERTIA_MAX_TAIL_MS: f64 = 60.0; // last two-finger sample older than this at lift: no coast
const VEL_RING: usize = 8;
const VEL_WIN: usize = 6; // intervals in the release window (~43 ms)
const VEL_LAST: usize = 3; // intervals in the "final" estimate (~21 ms)

/// Why an owned stroke did not coast.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoastNone {
    NotOwned,
    Slow,
    Reversed,
    Stale,
    Typing,
    Off,
    FewSamples,
    /// The stroke was a Back/Forward swipe, not a scroll.
    NavSwipe,
}

/// Browser history navigation from a horizontal two-finger swipe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nav {
    /// Fingers moved right.
    Back,
    /// Fingers moved left.
    Forward,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelBy {
    Touch,
    Key,
    Modifier,
    CursorMoved,
    Device,
    Quit,
    SendFail,
    MaxTime,
}

#[derive(Clone, Debug, Default)]
pub struct InertiaStats {
    pub v0: f64,
    pub wheel_v: i64,
    pub wheel_h: i64,
    pub events: u32,
    pub ticks: u32,
    pub max_gap_ms: f64,
    pub duration_ms: f64,
    /// Full natural coast distance, for comparison with what was emitted.
    pub expected: f64,
    /// None: decayed naturally.
    pub ended: Option<CancelBy>,
}

#[derive(Debug, Default)]
pub struct InertiaTick {
    pub wheel: Option<(i32, i32)>,
    pub done: Option<InertiaStats>,
}

struct Inertia {
    t0: f64,
    /// Signed, wheel units per ms along `axis`.
    v0: f64,
    tau: f64,
    axis: Axis,
    emitted: f64,
    last_tick: f64,
    stats: InertiaStats,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    Vertical,
    Horizontal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollPhase {
    /// No finger down.
    Idle,
    /// Fingers down, never two at once yet.
    OneFinger,
    /// Two fingers down, deciding whether it's a scroll.
    Watching,
    /// Recognised as a scroll; Windows still has it (both confident).
    Armed,
    /// We own it: wheel deltas are ours.
    Owned,
    NotScroll,
    /// Three or more fingers seen: hands off until lift.
    Multi,
    RejectedTyping,
    RejectedNotVouched,
    /// One finger left after a scroll: still ours (hold, coast) for up to `SCROLL_TAIL_MS`.
    Tail,
    /// The tail ran out with a finger still down: it's a pointing finger again, so the cursor
    /// logic gets it back. A second finger landing starts a new scroll session.
    Released,
}

#[derive(Clone, Copy, Debug)]
pub struct ScrollConfig {
    pub enabled: bool,
    pub gain: f64,
    /// +1: wheel = +pad dy (Windows' default "down motion scrolls up"); -1: reversed.
    pub sign: f64,
    pub hscroll: bool,
    pub typing_ms: f64,
    pub inertia: bool,
    pub inertia_tau_ms: f64,
    /// Turn flagged horizontal swipes into Back/Forward instead of horizontal scrolling (the
    /// caller sets this per session, when the window under the cursor is a browser).
    pub nav_swipe: bool,
    /// Right-click for flagged two-finger taps (follows Windows' two-finger-tap setting).
    pub tap2: bool,
}

impl Default for ScrollConfig {
    fn default() -> Self {
        ScrollConfig {
            enabled: true,
            gain: DEFAULT_SCROLL_GAIN,
            sign: 1.0,
            hscroll: true,
            typing_ms: 400.0,
            inertia: true,
            inertia_tau_ms: DEFAULT_INERTIA_TAU_MS,
            nav_swipe: false,
            tap2: true,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ScrollStats {
    pub start_ms: f64,
    pub duration_ms: f64,
    pub reports: u32,
    pub flagged_reports: u32,
    pub both_flagged_reports: u32,
    pub armed: bool,
    pub arm_latency_ms: f64,
    pub axis: Option<Axis>,
    pub handoff_mid: bool,
    pub ever_owned: bool,
    pub travel_before: f64,
    pub owned_travel: f64,
    pub wheel_v: i64,
    pub wheel_h: i64,
    pub wheel_events: u32,
    pub typing_muted: u32,
    pub final_phase: Option<ScrollPhase>,
    /// Release speed estimate (wheel units/ms, signed) for owned strokes.
    pub release_v: f64,
    /// Why there was no coast (None: inertia started, or stroke not considered).
    pub coast: Option<CoastNone>,
    pub nav: Option<Nav>,
    /// tpfix sent a right click for this touch (a flagged two-finger tap).
    pub right_clicked: bool,
}

#[derive(Debug, Default)]
pub struct ScrollOut {
    /// (vertical, horizontal) wheel deltas, already signed for Windows.
    pub wheel: Option<(i32, i32)>,
    /// Keep the cursor still. Set once exactly one finger is confident (Windows moves the cursor
    /// with it) and kept until the stroke's tail ends.
    pub hold_cursor: bool,
    /// First report with two fingers down (caller records the cursor anchor).
    pub started: bool,
    /// Some(mid) on the report we take over; mid = flag appeared after the scroll was recognised.
    pub took_over: Option<bool>,
    /// Gave ownership back: a third finger arrived, the contacts swapped, or both fingers are
    /// confident again (Windows scrolls them itself).
    pub released: bool,
    pub finished: Option<ScrollStats>,
    /// Inertia started at this release speed (wheel units/ms); caller starts its timer.
    pub inertia_started: Option<f64>,
    /// A running coast was cancelled by this report (a new touch).
    pub inertia_done: Option<InertiaStats>,
    /// Send browser Back/Forward now (once per swipe).
    pub nav: Option<Nav>,
    /// Send a right click now: a quick, still two-finger tap that the firmware flagged.
    pub right_click: bool,
}

pub struct ScrollTracker {
    pub cfg: ScrollConfig,
    pub phase: ScrollPhase,
    ids: [Option<u32>; 2],
    origin: [(i32, i32); 2],
    prev: [(i32, i32); 2],
    sep0: f64,
    axis: Axis,
    acc: (f64, f64),
    /// Some finger was reported confident at least once during this touch.
    vouched: bool,
    had_two: bool,
    holding: bool,
    last_ms: Option<f64>,
    stats: ScrollStats,
    /// (time, wheel-space delta along the axis) of recent two-finger reports.
    vel: [(f64, f64); VEL_RING],
    vel_len: usize,
    vel_pos: usize,
    inertia: Option<Inertia>,
    tail_until: f64,
    /// Signed horizontal centroid travel since the takeover (nav swipes).
    nav_x: f64,
    // Per touch (finger down to all lifted), for two-finger tap detection.
    touch_start: f64,
    touch_flagged: bool,
    touch_button: bool,
    /// Largest distance either finger moved from where the two-finger session began.
    max_disp2: f64,
}

impl ScrollTracker {
    pub fn new(cfg: ScrollConfig) -> Self {
        ScrollTracker {
            cfg,
            phase: ScrollPhase::Idle,
            ids: [None; 2],
            origin: [(0, 0); 2],
            prev: [(0, 0); 2],
            sep0: 0.0,
            axis: Axis::Vertical,
            acc: (0.0, 0.0),
            vouched: false,
            had_two: false,
            holding: false,
            last_ms: None,
            stats: ScrollStats::default(),
            vel: [(0.0, 0.0); VEL_RING],
            vel_len: 0,
            vel_pos: 0,
            inertia: None,
            tail_until: 0.0,
            nav_x: 0.0,
            touch_start: 0.0,
            touch_flagged: false,
            touch_button: false,
            max_disp2: 0.0,
        }
    }

    pub fn coasting(&self) -> bool {
        self.inertia.is_some()
    }

    fn push_vel(&mut self, t: f64, d: f64) {
        self.vel[self.vel_pos] = (t, d);
        self.vel_pos = (self.vel_pos + 1) % VEL_RING;
        self.vel_len = (self.vel_len + 1).min(VEL_RING);
    }

    /// Sum of the last `k` samples (newest first).
    fn vel_sum(&self, k: usize) -> f64 {
        (0..k).map(|i| self.vel[(self.vel_pos + VEL_RING - 1 - i) % VEL_RING].1).sum()
    }

    /// Release speed in wheel units/ms. Uses a nominal report interval, never per-sample wall
    /// time (batched reports share a timestamp), and clamps to the final ~21 ms so a braking
    /// finger doesn't speed up at lift.
    fn release_velocity(&self, now: f64, typing: bool) -> Result<f64, CoastNone> {
        if !self.cfg.inertia || self.cfg.inertia_tau_ms <= 0.0 {
            return Err(CoastNone::Off);
        }
        if self.nav_mode() {
            return Err(CoastNone::NavSwipe);
        }
        if !self.stats.ever_owned || !matches!(self.phase, ScrollPhase::Owned | ScrollPhase::Tail) {
            return Err(CoastNone::NotOwned);
        }
        if typing {
            return Err(CoastNone::Typing);
        }
        if self.vel_len == 0 || now - self.vel[(self.vel_pos + VEL_RING - 1) % VEL_RING].0 > INERTIA_MAX_TAIL_MS {
            return Err(CoastNone::Stale);
        }
        if self.vel_len < VEL_LAST + 1 {
            return Err(CoastNone::FewSamples);
        }
        let kw = VEL_WIN.min(self.vel_len);
        let vw = self.vel_sum(kw) / (kw as f64 * NOMINAL_DT);
        let v3 = self.vel_sum(VEL_LAST) / (VEL_LAST as f64 * NOMINAL_DT);
        if vw * v3 <= 0.0 {
            return Err(CoastNone::Reversed);
        }
        let v0 = vw.signum() * vw.abs().min(1.25 * v3.abs()).min(INERTIA_MAX_V);
        if v0.abs() < INERTIA_MIN_V {
            return Err(CoastNone::Slow);
        }
        Ok(v0)
    }

    /// Advance a running coast to `now`. Closed-form, so totals don't depend on timer jitter.
    pub fn tick(&mut self, now: f64) -> InertiaTick {
        let mut out = InertiaTick::default();
        let Some(i) = self.inertia.as_mut() else { return out };
        let t = (now - i.t0).max(0.0);
        i.stats.ticks += 1;
        i.stats.max_gap_ms = i.stats.max_gap_ms.max(now - i.last_tick);
        i.last_tick = now;
        let p = i.v0 * i.tau * (1.0 - (-t / i.tau).exp());
        let raw = (p - i.emitted).trunc();
        let d = raw.clamp(-SCROLL_MAX_EVENT as f64, SCROLL_MAX_EVENT as f64);
        // After a timer stall, emit one capped event and drop the rest of the backlog.
        i.emitted = if d != raw { p.trunc() } else { i.emitted + d };
        if d != 0.0 {
            let d = d as i32;
            let w = match i.axis {
                Axis::Vertical => (d, 0),
                Axis::Horizontal => (0, d),
            };
            i.stats.wheel_v += w.0 as i64;
            i.stats.wheel_h += w.1 as i64;
            i.stats.events += 1;
            out.wheel = Some(w);
        }
        let ended = if i.v0.abs() * (-t / i.tau).exp() < INERTIA_STOP_V {
            Some(None)
        } else if t > INERTIA_MAX_MS {
            Some(Some(CancelBy::MaxTime))
        } else {
            None
        };
        if let Some(by) = ended {
            let mut i = self.inertia.take().unwrap();
            i.stats.ended = by;
            i.stats.duration_ms = t;
            out.done = Some(i.stats);
        }
        out
    }

    pub fn cancel_inertia(&mut self, by: CancelBy, now: f64) -> Option<InertiaStats> {
        let mut i = self.inertia.take()?;
        i.stats.ended = Some(by);
        i.stats.duration_ms = now - i.t0;
        Some(i.stats)
    }

    /// A two-finger tap Windows won't right-click because a finger was flagged: exactly two
    /// fingers (never three), never recognised as a scroll, quick, still, vouched for, no
    /// physical press, not while typing. Checked at lift, before `finish`.
    fn is_flagged_two_finger_tap(&self, now: f64, typing: bool) -> bool {
        self.cfg.tap2
            && self.had_two
            && matches!(self.phase, ScrollPhase::Watching | ScrollPhase::OneFinger)
            && !self.stats.armed
            && self.touch_flagged
            && self.vouched
            && !self.touch_button
            && !typing
            && now - self.touch_start <= TAP2_MAX_MS
            && self.max_disp2 <= TAP2_MAX_MOVE
    }

    /// Horizontal stroke with browser navigation turned on for this session.
    fn nav_mode(&self) -> bool {
        self.cfg.nav_swipe && self.axis == Axis::Horizontal
    }

    /// True while the single-finger cursor logic must stay out (the rest of a touch that was a scroll).
    pub fn blocks_single(&self) -> bool {
        matches!(self.phase, ScrollPhase::Armed | ScrollPhase::Owned | ScrollPhase::Tail)
    }

    pub fn finish(&mut self, now: f64) -> Option<ScrollStats> {
        let had_two = self.had_two;
        let phase = self.phase;
        self.phase = ScrollPhase::Idle;
        self.vouched = false;
        self.had_two = false;
        self.holding = false;
        self.acc = (0.0, 0.0);
        let mut s = std::mem::take(&mut self.stats);
        if !had_two {
            return None;
        }
        s.final_phase = Some(phase);
        s.duration_ms = now - s.start_ms;
        Some(s)
    }

    fn begin_two(&mut self, a: &Contact, b: &Contact, now: f64, out: &mut ScrollOut) {
        self.phase = ScrollPhase::Watching;
        self.had_two = true;
        self.ids = [a.id, b.id];
        self.origin = [(a.x, a.y), (b.x, b.y)];
        self.prev = self.origin;
        self.sep0 = dist(self.origin[0], self.origin[1]);
        self.acc = (0.0, 0.0);
        self.vel_len = 0;
        self.stats = ScrollStats { start_ms: now, ..Default::default() };
        out.started = true;
    }

    /// Decide Watching -> Armed / NotScroll from displacement since the session origin.
    fn gate(&mut self, a: &Contact, b: &Contact) -> Option<ScrollPhase> {
        let d = [(a.x - self.origin[0].0, a.y - self.origin[0].1), (b.x - self.origin[1].0, b.y - self.origin[1].1)];
        let cx = (d[0].0 + d[1].0) as f64 / 2.0;
        let cy = (d[0].1 + d[1].1) as f64 / 2.0;
        let travel = (cx * cx + cy * cy).sqrt();
        let sep_change = (dist((a.x, a.y), (b.x, b.y)) - self.sep0).abs();

        if sep_change >= PINCH_DIST && sep_change > travel {
            return Some(ScrollPhase::NotScroll);
        }
        for axis in [0, 1] {
            let (p, q) = if axis == 0 { (d[0].0, d[1].0) } else { (d[0].1, d[1].1) };
            if (p as f64) * (q as f64) < 0.0 && (p.abs() as f64) >= OPPOSE_DIST && (q.abs() as f64) >= OPPOSE_DIST {
                return Some(ScrollPhase::NotScroll);
            }
        }
        if travel < SCROLL_ARM_DIST {
            return None;
        }
        let axis = if cy.abs() >= cx.abs() || !self.cfg.hscroll { Axis::Vertical } else { Axis::Horizontal };
        let (p, q) = match axis {
            Axis::Vertical => (d[0].1 as f64, d[1].1 as f64),
            Axis::Horizontal => (d[0].0 as f64, d[1].0 as f64),
        };
        let (lo, hi) = (p.abs().min(q.abs()), p.abs().max(q.abs()));
        let coherent = p * q > 0.0 && lo >= SCROLL_MIN_FINGER && lo >= SCROLL_COHERENCE * hi;
        let sep_ok = sep_change <= SCROLL_SEP_TOL.max(SCROLL_SEP_FRAC * travel);
        if coherent && sep_ok {
            self.axis = axis;
            self.stats.axis = Some(axis);
            return Some(ScrollPhase::Armed);
        }
        if travel > MOVED_ON_FACTOR * SCROLL_ARM_DIST {
            return Some(ScrollPhase::NotScroll); // moved a lot without looking like a scroll
        }
        None
    }

    fn take_over(&mut self, mid: bool, typing: bool, out: &mut ScrollOut) {
        if !self.vouched {
            self.phase = ScrollPhase::RejectedNotVouched;
        } else if typing {
            self.phase = ScrollPhase::RejectedTyping;
        } else {
            self.phase = ScrollPhase::Owned;
            self.acc = (0.0, 0.0);
            self.stats.ever_owned = true;
            self.stats.handoff_mid = mid;
            self.nav_x = 0.0;
            out.took_over = Some(mid);
        }
    }

    pub fn on_frame(&mut self, f: &Frame, now: f64, last_key: Option<f64>) -> ScrollOut {
        let mut out = ScrollOut::default();
        // Any finger on the pad stops a coast, as with native touchpad inertia.
        if f.n_tips > 0 {
            out.inertia_done = self.cancel_inertia(CancelBy::Touch, now);
        }
        if !self.cfg.enabled {
            return out;
        }
        if let Some(t) = self.last_ms {
            if now - t > STALE_MS && self.phase != ScrollPhase::Idle {
                out.finished = self.finish(now);
            }
        }
        self.last_ms = Some(now);

        let n = f.n_tips as usize;
        if n == 0 {
            if self.phase != ScrollPhase::Idle && out.finished.is_none() {
                let typing = last_key.is_some_and(|k| now - k < self.cfg.typing_ms);
                let coast = if self.stats.ever_owned { Some(self.release_velocity(now, typing)) } else { None };
                let right_click = self.is_flagged_two_finger_tap(now, typing);
                let axis = self.axis;
                let tau = self.cfg.inertia_tau_ms;
                out.finished = self.finish(now);
                if right_click {
                    out.right_click = true;
                    if let Some(st) = out.finished.as_mut() {
                        st.right_clicked = true;
                    }
                }
                if let (Some(st), Some(c)) = (out.finished.as_mut(), coast) {
                    match c {
                        Ok(v0) => {
                            st.release_v = v0;
                            self.inertia = Some(Inertia {
                                t0: now,
                                v0,
                                tau,
                                axis,
                                emitted: 0.0,
                                last_tick: now,
                                stats: InertiaStats { v0, expected: v0 * tau, ..Default::default() },
                            });
                            out.inertia_started = Some(v0);
                        }
                        Err(why) => st.coast = Some(why),
                    }
                }
            }
            return out;
        }
        let tips = &f.tips[..n.min(f.tips.len())];
        if tips.iter().any(|c| c.conf) {
            self.vouched = true;
        }
        if self.phase == ScrollPhase::Idle {
            self.phase = ScrollPhase::OneFinger;
            self.touch_start = now;
            self.touch_flagged = false;
            self.touch_button = false;
            self.max_disp2 = 0.0;
        }
        self.touch_flagged |= tips.iter().any(|c| !c.conf);
        self.touch_button |= f.button;
        let typing = last_key.is_some_and(|k| now - k < self.cfg.typing_ms);

        // Three or more fingers: gestures are Windows' business.
        if n >= 3 || f.count >= 3 {
            if self.phase == ScrollPhase::Owned {
                out.released = true;
            }
            if self.had_two || n >= 3 {
                if !self.had_two {
                    // Three fingers straight away: open a session so its stats have a start time.
                    self.stats = ScrollStats { start_ms: now, ..Default::default() };
                }
                self.had_two = true;
                self.holding = false;
                self.phase = ScrollPhase::Multi;
            }
            return out;
        }

        if n == 1 {
            match self.phase {
                ScrollPhase::Armed | ScrollPhase::Owned => {
                    self.phase = ScrollPhase::Tail;
                    self.tail_until = now + SCROLL_TAIL_MS;
                }
                // Second finger left before a scroll was recognised: start over if it lands again.
                ScrollPhase::Watching => self.phase = ScrollPhase::OneFinger,
                _ => {}
            }
            if self.phase == ScrollPhase::Tail {
                if now > self.tail_until {
                    self.phase = ScrollPhase::Released;
                    self.holding = false;
                } else {
                    out.hold_cursor = self.holding;
                }
            }
            return out;
        }

        // Exactly two fingers.
        let (a, b) = (&tips[0], &tips[1]);
        match self.phase {
            ScrollPhase::OneFinger => {
                self.begin_two(a, b, now, &mut out);
            }
            ScrollPhase::Tail | ScrollPhase::Released => {
                // A second finger landed again after a scroll: close that session, start a new one.
                let vouched = self.vouched;
                out.finished = self.finish(now);
                self.vouched = vouched;
                self.begin_two(a, b, now, &mut out);
            }
            ScrollPhase::Watching | ScrollPhase::Armed | ScrollPhase::Owned => {
                if [a.id, b.id] != self.ids {
                    // Contacts swapped mid-touch: give up on this touch.
                    if self.phase == ScrollPhase::Owned {
                        out.released = true;
                    }
                    self.phase = ScrollPhase::NotScroll;
                    return out;
                }
            }
            _ => return out, // NotScroll, Multi, rejected: hands off until lift
        }
        self.stats.reports += 1;
        self.max_disp2 = self.max_disp2.max(dist((a.x, a.y), self.origin[0])).max(dist((b.x, b.y), self.origin[1]));
        let flagged = !(a.conf && b.conf);
        if flagged {
            self.stats.flagged_reports += 1;
        }
        if !a.conf && !b.conf {
            self.stats.both_flagged_reports += 1;
        }

        let step = [dist((a.x, a.y), self.prev[0]), dist((b.x, b.y), self.prev[1])];
        let (dx, dy) = (
            ((a.x - self.prev[0].0) + (b.x - self.prev[1].0)) as f64 / 2.0,
            ((a.y - self.prev[0].1) + (b.y - self.prev[1].1)) as f64 / 2.0,
        );
        self.prev = [(a.x, a.y), (b.x, b.y)];
        let glitch = step[0] > MAX_STEP || step[1] > MAX_STEP;
        let along = match self.axis {
            Axis::Vertical => dy,
            Axis::Horizontal => dx,
        };
        // Wheel-space delta for the velocity ring (same mapping as the Owned arm below).
        let g = self.cfg.gain * self.cfg.sign;
        let wheel_along = match self.axis {
            Axis::Vertical => dy * g,
            Axis::Horizontal => -dx * g,
        };
        if matches!(self.phase, ScrollPhase::Armed | ScrollPhase::Owned) && !glitch {
            self.push_vel(now, wheel_along);
        }

        match self.phase {
            ScrollPhase::Watching => {
                if let Some(p) = self.gate(a, b) {
                    self.phase = p;
                    if p == ScrollPhase::Armed {
                        self.vel_len = 0; // the axis is only known from here
                        self.stats.armed = true;
                        self.stats.arm_latency_ms = now - self.stats.start_ms;
                        if flagged {
                            self.take_over(false, typing, &mut out);
                        }
                    }
                }
            }
            ScrollPhase::Armed => {
                if !glitch {
                    self.stats.travel_before += along.abs();
                }
                if flagged {
                    self.take_over(true, typing, &mut out);
                }
            }
            ScrollPhase::Owned if a.conf && b.conf => {
                // Never seen on this pad, but if both fingers recover, Windows scrolls them
                // itself: hand back so we don't scroll twice. A new flag takes over again.
                self.phase = ScrollPhase::Armed;
                self.holding = false;
                out.released = true;
            }
            ScrollPhase::Owned => {
                // Exactly one confident finger: Windows sees a one-finger slide and moves the cursor.
                // Sticky: once Windows has a lone confident finger to move the cursor with, keep holding.
                self.holding |= a.conf != b.conf;
                out.hold_cursor = self.holding;
                if glitch {
                    return out;
                }
                self.stats.owned_travel += along.abs();
                if typing {
                    self.stats.typing_muted += 1;
                    return out;
                }
                if self.nav_mode() {
                    // A browser swipe: no wheel, one Back/Forward when it has gone far enough.
                    self.nav_x += dx;
                    if self.stats.nav.is_none() && self.nav_x.abs() >= NAV_SWIPE_DIST {
                        let nav = if self.nav_x > 0.0 { Nav::Back } else { Nav::Forward };
                        self.stats.nav = Some(nav);
                        out.nav = Some(nav);
                    }
                    return out;
                }
                // Pad Y grows downward; positive wheel scrolls the view up (natural default).
                // Positive HWHEEL scrolls right; natural: finger moving right shows content to the left.
                match self.axis {
                    Axis::Vertical => self.acc.0 += wheel_along,
                    Axis::Horizontal => self.acc.1 += wheel_along,
                }
                let v = (self.acc.0.trunc() as i32).clamp(-SCROLL_MAX_EVENT, SCROLL_MAX_EVENT);
                let h = (self.acc.1.trunc() as i32).clamp(-SCROLL_MAX_EVENT, SCROLL_MAX_EVENT);
                self.acc.0 -= self.acc.0.trunc();
                self.acc.1 -= self.acc.1.trunc();
                if v != 0 || h != 0 {
                    self.stats.wheel_v += v as i64;
                    self.stats.wheel_h += h as i64;
                    self.stats.wheel_events += 1;
                    out.wheel = Some((v, h));
                }
            }
            _ => {}
        }
        if out.took_over.is_some() {
            self.holding |= a.conf != b.conf;
            out.hold_cursor = self.holding;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::MAX_CONTACTS;

    fn c(id: u32, x: i32, y: i32, conf: bool) -> Contact {
        Contact { id: Some(id), tip: true, conf, x, y, w: None, h: None }
    }
    fn two(a: Contact, b: Contact) -> Frame {
        let mut tips = [Contact::default(); MAX_CONTACTS];
        tips[0] = a;
        tips[1] = b;
        Frame { count: 2, scan_time: None, lone: Some(a), n_tips: 2, tips, button: false }
    }
    fn one(a: Contact) -> Frame {
        let mut tips = [Contact::default(); MAX_CONTACTS];
        tips[0] = a;
        Frame { count: 1, scan_time: None, lone: Some(a), n_tips: 1, tips, button: false }
    }
    /// A real lift report: no tip, but the contact count still says 1 (seen in every capture).
    fn lift() -> Frame {
        Frame { count: 1, scan_time: None, lone: None, n_tips: 0, tips: [Contact::default(); MAX_CONTACTS], button: false }
    }

    /// Vertical two-finger stroke: `n` reports of `step` units; finger b flagged from report `flag_at`.
    fn stroke(s: &mut ScrollTracker, n: i32, step: i32, flag_at: i32, t0: f64) -> (Vec<ScrollOut>, f64) {
        let mut outs = Vec::new();
        let mut t = t0;
        for i in 0..n {
            let y = 300 + i * step;
            outs.push(s.on_frame(&two(c(0, 1000, y, true), c(1, 1300, y, i < flag_at)), t, None));
            t += 7.1;
        }
        (outs, t)
    }

    #[test]
    fn clean_scroll_never_injects() {
        let mut s = ScrollTracker::new(ScrollConfig::default());
        let (outs, t) = stroke(&mut s, 60, 8, i32::MAX, 0.0);
        assert!(outs.iter().all(|o| o.wheel.is_none() && !o.hold_cursor));
        let st = s.on_frame(&lift(), t, None).finished.unwrap();
        assert!(st.armed && !st.ever_owned);
    }

    #[test]
    fn flag_mid_stroke_takes_over_and_accumulates() {
        let mut s = ScrollTracker::new(ScrollConfig { gain: 0.3, ..Default::default() });
        let (outs, t) = stroke(&mut s, 400, 3, 20, 0.0);
        let k = outs.iter().position(|o| o.took_over.is_some()).expect("took over");
        assert_eq!(outs[k].took_over, Some(true));
        assert!(outs[k].wheel.is_none(), "no wheel on the takeover report");
        assert!(outs[..k].iter().all(|o| o.wheel.is_none()));
        assert!(outs[k].hold_cursor);
        let total: i32 = outs.iter().filter_map(|o| o.wheel).map(|w| w.0).sum();
        let expect = (400 - 1 - k) as f64 * 3.0 * 0.3;
        assert!((total as f64 - expect).abs() <= 1.0, "total {total} expect {expect}");
        assert!(outs.iter().filter_map(|o| o.wheel).all(|w| w.1 == 0));
        let st = s.on_frame(&lift(), t, None).finished.unwrap();
        assert!(st.ever_owned && st.handoff_mid);
    }

    #[test]
    fn flag_before_arm_takes_over_at_arm() {
        let mut s = ScrollTracker::new(ScrollConfig::default());
        let (outs, _) = stroke(&mut s, 30, 8, 1, 0.0);
        let k = outs.iter().position(|o| o.took_over.is_some()).unwrap();
        assert_eq!(outs[k].took_over, Some(false));
    }

    #[test]
    fn reverse_direction_flips_sign() {
        let mut s = ScrollTracker::new(ScrollConfig { sign: -1.0, ..Default::default() });
        let (outs, _) = stroke(&mut s, 40, 8, 1, 0.0);
        let total: i32 = outs.iter().filter_map(|o| o.wheel).map(|w| w.0).sum();
        assert!(total < 0, "down stroke reversed should be negative, got {total}");
    }

    #[test]
    fn pinch_and_anchor_finger_never_scroll() {
        // Pinch: fingers move apart vertically.
        let mut s = ScrollTracker::new(ScrollConfig::default());
        let mut t = 0.0;
        for i in 0..40 {
            let o = s.on_frame(&two(c(0, 1000, 600 - i * 4, false), c(1, 1000, 700 + i * 4, true)), t, None);
            assert!(o.wheel.is_none() && !o.hold_cursor);
            t += 7.1;
        }
        assert_eq!(s.phase, ScrollPhase::NotScroll);
        // One finger rests (flagged palm), the other points around.
        let mut s = ScrollTracker::new(ScrollConfig::default());
        for i in 0..60 {
            let o = s.on_frame(&two(c(0, 1000, 600, false), c(1, 1300 + i * 5, 400, true)), t, None);
            assert!(o.wheel.is_none() && !o.hold_cursor);
            t += 7.1;
        }
        assert_ne!(s.phase, ScrollPhase::Owned);
    }

    #[test]
    fn third_finger_releases() {
        let mut s = ScrollTracker::new(ScrollConfig::default());
        let (_, mut t) = stroke(&mut s, 30, 8, 1, 0.0);
        assert_eq!(s.phase, ScrollPhase::Owned);
        let mut f = two(c(0, 1000, 600, true), c(1, 1300, 600, false));
        f.tips[2] = c(2, 1500, 600, true);
        f.n_tips = 3;
        f.count = 3;
        assert!(s.on_frame(&f, t, None).released);
        t += 7.1;
        for i in 0..10 {
            let o = s.on_frame(&two(c(0, 1000, 600 + i * 8, true), c(1, 1300, 600 + i * 8, false)), t, None);
            assert!(o.wheel.is_none());
            t += 7.1;
        }
    }

    #[test]
    fn typing_rejects_and_unvouched_rejects() {
        let mut s = ScrollTracker::new(ScrollConfig::default());
        let mut t = 0.0;
        for i in 0..30 {
            let o = s.on_frame(&two(c(0, 1000, 300 + i * 8, true), c(1, 1300, 300 + i * 8, false)), t, Some(0.0));
            assert!(o.wheel.is_none());
            t += 7.1;
        }
        assert_eq!(s.phase, ScrollPhase::RejectedTyping);

        let mut s = ScrollTracker::new(ScrollConfig::default());
        let mut t = 0.0;
        for i in 0..30 {
            let o = s.on_frame(&two(c(0, 1000, 300 + i * 8, false), c(1, 1300, 300 + i * 8, false)), t, None);
            assert!(o.wheel.is_none());
            t += 7.1;
        }
        assert_eq!(s.phase, ScrollPhase::RejectedNotVouched);
    }

    #[test]
    fn horizontal_stroke_and_drift() {
        let mut s = ScrollTracker::new(ScrollConfig::default());
        let mut t = 0.0;
        let mut h = 0;
        let mut v = 0;
        for i in 0..40 {
            let x = 900 + i * 8;
            if let Some(w) = s.on_frame(&two(c(0, x, 500 + i, true), c(1, x, 800 + i, i < 1)), t, None).wheel {
                v += w.0;
                h += w.1;
            }
            t += 7.1;
        }
        assert!(h < 0 && v == 0, "h={h} v={v}");
        // Vertical with 20% sideways drift: no horizontal output.
        let mut s = ScrollTracker::new(ScrollConfig::default());
        let mut hh = 0;
        for i in 0..40 {
            if let Some(w) = s.on_frame(&two(c(0, 1000 + i * 2, 300 + i * 10, true), c(1, 1300 + i * 2, 300 + i * 10, false)), t, None).wheel {
                hh += w.1;
            }
            t += 7.1;
        }
        assert_eq!(hh, 0);
    }

    #[test]
    fn tail_holds_briefly_then_gives_the_finger_back() {
        let mut s = ScrollTracker::new(ScrollConfig::default());
        let (_, mut t) = stroke(&mut s, 30, 8, 1, 0.0);
        let o = s.on_frame(&one(c(0, 1000, 600, true)), t, None);
        assert!(o.hold_cursor && s.blocks_single());
        t += 7.1;
        assert!(s.on_frame(&one(c(0, 1000, 600, true)), t, None).hold_cursor);
        // Still down after the tail window: it's a pointing finger now.
        t += SCROLL_TAIL_MS;
        let o = s.on_frame(&one(c(0, 1000, 600, true)), t, None);
        assert!(!o.hold_cursor && !s.blocks_single());
        assert_eq!(s.phase, ScrollPhase::Released);
        t += 7.1;
        let o = s.on_frame(&lift(), t, None);
        assert!(o.finished.is_some() && o.inertia_started.is_none());
    }

    #[test]
    fn second_finger_landing_again_starts_a_new_session() {
        let mut s = ScrollTracker::new(ScrollConfig::default());
        let (_, mut t) = stroke(&mut s, 30, 8, 1, 0.0);
        s.on_frame(&one(c(0, 1000, 600, true)), t, None);
        t += 7.1;
        let o = s.on_frame(&two(c(0, 1000, 600, true), c(1, 1300, 600, false)), t, None);
        assert!(o.finished.unwrap().ever_owned);
        assert!(o.started && !o.hold_cursor);
        assert_eq!(s.phase, ScrollPhase::Watching);
        // ...and it can take over again.
        let (outs, _) = stroke(&mut s, 30, 8, 1, t + 7.1);
        assert!(outs.iter().any(|o| o.took_over.is_some()));
    }

    #[test]
    fn hands_back_when_both_fingers_recover() {
        let mut s = ScrollTracker::new(ScrollConfig::default());
        let (_, mut t) = stroke(&mut s, 30, 8, 1, 0.0);
        assert_eq!(s.phase, ScrollPhase::Owned);
        let o = s.on_frame(&two(c(0, 1000, 600, true), c(1, 1300, 600, true)), t, None);
        assert!(o.released && !o.hold_cursor && o.wheel.is_none());
        for i in 1..10 {
            t += 7.1;
            let o = s.on_frame(&two(c(0, 1000, 600 + i * 8, true), c(1, 1300, 600 + i * 8, true)), t, None);
            assert!(o.wheel.is_none(), "scrolled while Windows has it");
        }
        t += 7.1;
        let o = s.on_frame(&two(c(0, 1000, 700, true), c(1, 1300, 700, false)), t, None);
        assert_eq!(o.took_over, Some(true));
    }

    #[test]
    fn second_finger_lifting_before_arm_resets_the_origin() {
        let mut s = ScrollTracker::new(ScrollConfig::default());
        let mut t = 0.0;
        s.on_frame(&two(c(0, 1000, 300, true), c(1, 1300, 300, true)), t, None);
        t += 7.1;
        s.on_frame(&one(c(0, 1000, 300, true)), t, None);
        assert_eq!(s.phase, ScrollPhase::OneFinger);
        t += 7.1;
        // Lands somewhere else: a fresh origin, not a 400-unit jump that reads as "moved on".
        let o = s.on_frame(&two(c(0, 1000, 300, true), c(2, 1300, 700, true)), t, None);
        assert!(o.started);
        assert_eq!(s.phase, ScrollPhase::Watching);
    }

    #[test]
    fn both_flagged_does_not_hold() {
        let mut s = ScrollTracker::new(ScrollConfig::default());
        let mut t = 0.0;
        s.on_frame(&two(c(0, 1000, 300, true), c(1, 1300, 300, true)), t, None);
        for i in 1..30 {
            t += 7.1;
            let o = s.on_frame(&two(c(0, 1000, 300 + i * 8, false), c(1, 1300, 300 + i * 8, false)), t, None);
            assert!(!o.hold_cursor);
        }
        assert_eq!(s.phase, ScrollPhase::Owned);
    }

    /// Owned vertical stroke with per-report steps (finger b flagged from the start), then lift.
    fn owned_steps(s: &mut ScrollTracker, steps: &[i32]) -> (f64, ScrollOut) {
        let mut t = 0.0;
        let mut y = 300;
        s.on_frame(&two(c(0, 1000, y, true), c(1, 1300, y, false)), t, None);
        for &d in steps {
            t += 7.1;
            y += d;
            s.on_frame(&two(c(0, 1000, y, true), c(1, 1300, y, false)), t, None);
        }
        t += 7.1;
        let o = s.on_frame(&lift(), t, None);
        (t, o)
    }

    fn run_coast(s: &mut ScrollTracker, mut t: f64, dt: &[f64]) -> (i64, i64, InertiaStats) {
        let (mut v, mut h) = (0i64, 0i64);
        let mut k = 0;
        loop {
            t += dt[k % dt.len()];
            k += 1;
            let r = s.tick(t);
            if let Some(w) = r.wheel {
                v += w.0 as i64;
                h += w.1 as i64;
            }
            if let Some(d) = r.done {
                return (v, h, d);
            }
            assert!(k < 10_000, "coast never ended");
        }
    }

    #[test]
    fn inertia_total_matches_closed_form() {
        for dt in [&[10.0][..], &[15.6, 15.6, 31.0][..]] {
            let mut s = ScrollTracker::new(ScrollConfig::default());
            let (t, o) = owned_steps(&mut s, &[10; 40]);
            let v0 = o.inertia_started.expect("coast");
            assert!((v0 - 10.0 / 7.1).abs() < 1e-6, "v0 {v0}");
            let (v, h, st) = run_coast(&mut s, t, dt);
            let expect = (v0 - INERTIA_STOP_V) * DEFAULT_INERTIA_TAU_MS;
            assert!((v as f64 - expect).abs() <= 2.0 + v0 * dt[0], "v {v} expect {expect} dt {dt:?}");
            assert_eq!(h, 0);
            assert_eq!(st.ended, None);
            assert!(!s.coasting());
        }
    }

    #[test]
    fn slow_stroke_does_not_coast() {
        let mut s = ScrollTracker::new(ScrollConfig::default());
        let (t, o) = owned_steps(&mut s, &[3; 60]);
        assert!(o.inertia_started.is_none());
        assert_eq!(o.finished.unwrap().coast, Some(CoastNone::Slow));
        assert!(s.tick(t + 10.0).wheel.is_none());
    }

    #[test]
    fn braking_stroke_is_clamped_and_stopped_or_reversed_does_not_coast() {
        let mut s = ScrollTracker::new(ScrollConfig::default());
        let mut steps = vec![14; 20];
        steps.extend([12, 10, 8, 6, 4, 2]);
        let (_, o) = owned_steps(&mut s, &steps);
        let v0 = o.inertia_started.unwrap();
        assert!(v0 <= 1.25 * (6.0 + 4.0 + 2.0) / (3.0 * 7.1) + 1e-9, "v0 {v0}");

        let mut s = ScrollTracker::new(ScrollConfig::default());
        let mut steps = vec![14; 20];
        steps.extend([0, 0, 0, 0]);
        let (_, o) = owned_steps(&mut s, &steps);
        assert!(o.inertia_started.is_none());

        let mut s = ScrollTracker::new(ScrollConfig::default());
        let mut steps = vec![14; 20];
        steps.extend([-10, -10, -10]);
        let (_, o) = owned_steps(&mut s, &steps);
        assert_eq!(o.finished.unwrap().coast, Some(CoastNone::Reversed));
    }

    #[test]
    fn clean_scroll_never_coasts() {
        let mut s = ScrollTracker::new(ScrollConfig::default());
        let (_, t) = stroke(&mut s, 40, 12, i32::MAX, 0.0);
        let o = s.on_frame(&lift(), t, None);
        assert!(o.inertia_started.is_none() && !s.coasting());
    }

    #[test]
    fn touch_cancels_but_zero_tip_report_does_not() {
        let mut s = ScrollTracker::new(ScrollConfig::default());
        let (mut t, _) = owned_steps(&mut s, &[10; 30]);
        t += 10.0;
        assert!(s.tick(t).wheel.is_some());
        t += 7.0;
        assert!(s.on_frame(&lift(), t, None).inertia_done.is_none());
        assert!(s.coasting());
        t += 7.0;
        let o = s.on_frame(&one(c(0, 1000, 500, true)), t, None);
        assert_eq!(o.inertia_done.unwrap().ended, Some(CancelBy::Touch));
        assert!(s.tick(t + 10.0).wheel.is_none());
    }

    #[test]
    fn coast_sign_and_axis_follow_the_stroke() {
        for (step, sign) in [(10, 1.0), (-10, 1.0), (10, -1.0)] {
            let mut s = ScrollTracker::new(ScrollConfig { sign, ..Default::default() });
            let (t, o) = owned_steps(&mut s, &[step; 30]);
            let wv = o.finished.unwrap().wheel_v;
            let (v, h, _) = run_coast(&mut s, t, &[10.0]);
            assert!(v.signum() == wv.signum() && v != 0 && h == 0, "step {step} sign {sign}: v {v} stroke {wv}");
        }
        // Horizontal.
        let mut s = ScrollTracker::new(ScrollConfig::default());
        let mut t = 0.0;
        for i in 0..30 {
            s.on_frame(&two(c(0, 900 + i * 10, 500, true), c(1, 900 + i * 10, 800, false)), t, None);
            t += 7.1;
        }
        let o = s.on_frame(&lift(), t, None);
        let wh = o.finished.unwrap().wheel_h;
        let (v, h, _) = run_coast(&mut s, t, &[10.0]);
        assert!(v == 0 && h.signum() == wh.signum() && h != 0, "v {v} h {h} stroke {wh}");
    }

    #[test]
    fn late_takeover_still_estimates_from_armed_reports() {
        let mut s = ScrollTracker::new(ScrollConfig::default());
        let (outs, t) = stroke(&mut s, 30, 10, 27, 0.0);
        assert!(outs.iter().any(|o| o.took_over == Some(true)));
        let o = s.on_frame(&lift(), t, None);
        assert!((o.inertia_started.unwrap() - 10.0 / 7.1).abs() < 1e-6);
    }

    #[test]
    fn stale_tail_and_multi_do_not_coast() {
        let mut s = ScrollTracker::new(ScrollConfig::default());
        let (_, mut t) = stroke(&mut s, 30, 10, 1, 0.0);
        for _ in 0..12 {
            s.on_frame(&one(c(0, 1000, 600, true)), t, None);
            t += 7.1;
        }
        let o = s.on_frame(&lift(), t, None);
        assert_eq!(o.finished.unwrap().coast, Some(CoastNone::Stale));

        let mut s = ScrollTracker::new(ScrollConfig::default());
        let (_, t) = stroke(&mut s, 30, 10, 1, 0.0);
        let mut f = two(c(0, 1000, 600, true), c(1, 1300, 600, false));
        f.tips[2] = c(2, 1500, 600, true);
        f.n_tips = 3;
        f.count = 3;
        s.on_frame(&f, t, None);
        assert!(s.on_frame(&lift(), t + 7.1, None).inertia_started.is_none());
    }

    #[test]
    fn inertia_off_and_typing() {
        let mut s = ScrollTracker::new(ScrollConfig { inertia: false, ..Default::default() });
        let (_, o) = owned_steps(&mut s, &[10; 30]);
        assert_eq!(o.finished.unwrap().coast, Some(CoastNone::Off));
    }

    /// Horizontal stroke, finger b flagged from the start; `step` units per report along x.
    fn hstroke(s: &mut ScrollTracker, n: i32, step: i32) -> (Vec<ScrollOut>, f64) {
        let mut outs = Vec::new();
        let mut t = 0.0;
        for i in 0..n {
            let x = 900 + i * step;
            outs.push(s.on_frame(&two(c(0, x, 500, true), c(1, x, 800, false)), t, None));
            t += 7.1;
        }
        (outs, t)
    }

    #[test]
    fn browser_swipe_sends_one_nav_and_no_wheel() {
        for (step, want) in [(15, Nav::Back), (-15, Nav::Forward)] {
            let mut s = ScrollTracker::new(ScrollConfig { nav_swipe: true, ..Default::default() });
            let (outs, t) = hstroke(&mut s, 60, step);
            let navs: Vec<Nav> = outs.iter().filter_map(|o| o.nav).collect();
            assert_eq!(navs, vec![want], "step {step}");
            assert!(outs.iter().all(|o| o.wheel.is_none()));
            let o = s.on_frame(&lift(), t, None);
            assert!(o.inertia_started.is_none());
            assert_eq!(o.finished.unwrap().coast, Some(CoastNone::NavSwipe));
        }
    }

    #[test]
    fn short_browser_swipe_does_nothing_and_vertical_still_scrolls() {
        let mut s = ScrollTracker::new(ScrollConfig { nav_swipe: true, ..Default::default() });
        let (outs, _) = hstroke(&mut s, 12, 10); // ~110 units after takeover
        assert!(outs.iter().all(|o| o.nav.is_none() && o.wheel.is_none()));
        let mut s = ScrollTracker::new(ScrollConfig { nav_swipe: true, ..Default::default() });
        let (outs, _) = stroke(&mut s, 40, 8, 1, 0.0);
        assert!(outs.iter().any(|o| o.wheel.is_some()) && outs.iter().all(|o| o.nav.is_none()));
    }

    #[test]
    fn without_nav_swipe_horizontal_scrolls() {
        let mut s = ScrollTracker::new(ScrollConfig::default());
        let (outs, _) = hstroke(&mut s, 60, 15);
        assert!(outs.iter().all(|o| o.nav.is_none()));
        assert!(outs.iter().filter_map(|o| o.wheel).any(|w| w.1 != 0));
    }

    /// A still two-finger tap: `ca`/`cb` give each finger's confidence per report.
    fn tap2(s: &mut ScrollTracker, t0: f64, ca: &[bool], cb: &[bool], key: Option<f64>) -> ScrollOut {
        let mut t = t0;
        s.on_frame(&one(c(0, 1000, 500, ca[0])), t, key);
        for i in 0..ca.len() {
            t += 7.1;
            s.on_frame(&two(c(0, 1000, 500, ca[i]), c(1, 1300, 500, cb[i])), t, key);
        }
        t += 7.1;
        s.on_frame(&lift(), t, key)
    }

    #[test]
    fn flagged_two_finger_tap_right_clicks() {
        let mut s = ScrollTracker::new(ScrollConfig::default());
        let o = tap2(&mut s, 0.0, &[true; 7], &[true, true, true, false, false, false, false], None);
        assert!(o.right_click);
        assert!(o.finished.unwrap().right_clicked);
    }

    #[test]
    fn two_finger_taps_that_must_not_right_click() {
        let all = [true; 7];
        let flag = [true, true, false, false, false, false, false];
        // Both confident: Windows right-clicks itself.
        assert!(!tap2(&mut ScrollTracker::new(ScrollConfig::default()), 0.0, &all, &all, None).right_click);
        // Setting off.
        let mut s = ScrollTracker::new(ScrollConfig { tap2: false, ..Default::default() });
        assert!(!tap2(&mut s, 0.0, &all, &flag, None).right_click);
        // Typing.
        assert!(!tap2(&mut ScrollTracker::new(ScrollConfig::default()), 1000.0, &all, &flag, Some(950.0)).right_click);
        // Never vouched (both fingers flagged throughout).
        let none = [false; 7];
        assert!(!tap2(&mut ScrollTracker::new(ScrollConfig::default()), 0.0, &none, &none, None).right_click);
        // Held too long.
        let mut long_a = vec![true; 40];
        let mut long_b = vec![true, true];
        long_b.extend([false; 38]);
        long_a.truncate(40);
        assert!(!tap2(&mut ScrollTracker::new(ScrollConfig::default()), 0.0, &long_a, &long_b, None).right_click);
        // A scroll, not a tap.
        let mut s = ScrollTracker::new(ScrollConfig::default());
        let (_, t) = stroke(&mut s, 12, 8, 1, 0.0);
        assert!(!s.on_frame(&lift(), t, None).right_click);
    }

    #[test]
    fn replay_two_finger_taps_capture() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/taps2f.csv");
        let text = std::fs::read_to_string(path).expect("taps2f csv");
        let mut s = ScrollTracker::new(ScrollConfig::default());
        let (mut rights, mut confident_two_finger_clicked) = (0, 0);
        let mut both_conf_all_along = true;
        for line in text.lines().skip(1) {
            let f: Vec<&str> = line.splitn(5, ',').collect();
            if f.len() < 5 || f[1] != "HID" {
                continue;
            }
            let t: f64 = f[0].parse().unwrap();
            let count: u32 = f[2].parse().unwrap_or(0);
            let mut tips = [Contact::default(); MAX_CONTACTS];
            let mut n = 0;
            for tok in f[4].split_whitespace() {
                let p: Vec<&str> = tok.split(':').collect();
                if p.len() < 4 || &p[2][..2] != "t1" {
                    continue;
                }
                let (x, y) = p[3].split_once('/').unwrap();
                tips[n] = Contact { id: p[1][2..].parse().ok(), tip: true, conf: &p[2][3..4] == "1", x: x.parse().unwrap(), y: y.parse().unwrap(), w: None, h: None };
                both_conf_all_along &= tips[n].conf;
                n += 1;
            }
            let frame = Frame { count, scan_time: None, lone: (n > 0).then(|| tips[0]), n_tips: n as u8, tips, button: false };
            let o = s.on_frame(&frame, t, None);
            if o.right_click {
                rights += 1;
                if both_conf_all_along {
                    confident_two_finger_clicked += 1;
                }
            }
            if n == 0 {
                both_conf_all_along = true;
            }
        }
        println!("two-finger taps capture: synthesized right clicks={rights}");
        assert_eq!(confident_two_finger_clicked, 0);
        // 14 flagged two-finger taps in the capture (Windows right-clicked none of them).
        assert_eq!(rights, 14);
    }

    /// Replay the real two-finger capture: `t_ms,HID,contacts,fingers, L1:id0:t1c1:x/y ...`.
    #[test]
    fn replay_scroll_capture() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/scroll_2f.csv");
        let text = std::fs::read_to_string(path).expect("scroll csv");
        let mut s = ScrollTracker::new(ScrollConfig::default());
        let mut sessions = Vec::new();
        let mut t = 0.0;
        let (mut tick_at, mut coast_sum) = (0.0, 0i64);
        let mut v0s: Vec<f64> = Vec::new();
        let mut coast_done: Vec<InertiaStats> = Vec::new();
        for line in text.lines().skip(1) {
            let f: Vec<&str> = line.splitn(5, ',').collect();
            if f.len() < 5 || f[1] != "HID" {
                continue;
            }
            t = f[0].parse().unwrap();
            let count: u32 = f[2].parse().unwrap_or(0);
            let mut tips = [Contact::default(); MAX_CONTACTS];
            let mut n = 0;
            let mut both_conf = true;
            for tok in f[4].split_whitespace() {
                // L1:id0:t1c1:1651/537
                let p: Vec<&str> = tok.split(':').collect();
                if p.len() != 4 || &p[2][..2] != "t1" {
                    continue;
                }
                let conf = &p[2][3..4] == "1";
                let (x, y) = p[3].split_once('/').unwrap();
                tips[n] = Contact { id: p[1][2..].parse().ok(), tip: true, conf, x: x.parse().unwrap(), y: y.parse().unwrap(), w: None, h: None };
                both_conf &= conf;
                n += 1;
            }
            let frame = Frame { count, scan_time: None, lone: (n > 0).then(|| tips[0]), n_tips: n as u8, tips, button: false };
            // Drive the coast timer across gaps, like main's 10 ms WM_TIMER.
            while s.coasting() && tick_at + 10.0 < t {
                tick_at += 10.0;
                let r = s.tick(tick_at);
                if let Some(w) = r.wheel {
                    coast_sum += w.0 as i64;
                    assert_eq!(w.1, 0, "horizontal coast at {tick_at}");
                }
                if let Some(d) = r.done {
                    coast_done.push(d);
                }
            }
            let o = s.on_frame(&frame, t, None);
            assert!(!o.right_click, "right click during the scroll capture at {t}");
            if let Some(v0) = o.inertia_started {
                tick_at = t;
                v0s.push(v0.abs());
                let st = o.finished.as_ref().unwrap();
                assert!(st.ever_owned, "non-owned stroke coasted at {t}");
                assert!(v0.signum() == (st.wheel_v.signum() as f64) || st.wheel_v == 0, "coast against stroke at {t}");
            }
            if let Some(d) = o.inertia_done {
                coast_done.push(d);
            }
            if o.wheel.is_some() {
                assert_eq!(n, 2, "wheel with {n} fingers at {t}");
                assert!(!both_conf, "wheel while both fingers confident at {t}");
                assert_eq!(o.wheel.unwrap().1, 0, "horizontal wheel at {t}");
            }
            if let Some(st) = o.finished {
                sessions.push(st);
            }
        }
        if let Some(st) = s.finish(t + 1.0) {
            sessions.push(st);
        }
        let strokes: Vec<_> = sessions.iter().filter(|s| s.reports >= 5).collect();
        let armed = strokes.iter().filter(|s| s.armed).count();
        let owned = strokes.iter().filter(|s| s.ever_owned).count();
        let mid = strokes.iter().filter(|s| s.handoff_mid).count();
        let clean = strokes.iter().filter(|s| s.armed && !s.ever_owned).count();
        println!("strokes={} armed={armed} owned={owned} mid={mid} clean={clean}", strokes.len());
        v0s.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let by_touch = coast_done.iter().filter(|d| d.ended == Some(CancelBy::Touch)).count();
        let mut real: Vec<i64> = coast_done.iter().map(|d| d.wheel_v.abs()).collect();
        real.sort();
        println!(
            "coasts={} median_v0={:.2} max_v0={:.2} cancelled_by_touch={by_touch} median_realised={} coast_total={coast_sum}",
            v0s.len(),
            v0s.get(v0s.len() / 2).copied().unwrap_or(0.0),
            v0s.last().copied().unwrap_or(0.0),
            real.get(real.len() / 2).copied().unwrap_or(0)
        );
        assert!((60..=95).contains(&v0s.len()), "coasts {}", v0s.len());
        assert!(v0s.iter().all(|v| *v <= INERTIA_MAX_V));
        assert!((118..=124).contains(&strokes.len()), "strokes {}", strokes.len());
        assert!(armed >= 118, "armed {armed}");
        assert!(owned >= 96, "owned {owned}");
        for st in strokes.iter().filter(|s| s.ever_owned) {
            let expect = st.owned_travel * DEFAULT_SCROLL_GAIN;
            assert!((st.wheel_v.abs() as f64 - expect).abs() <= expect * 0.25 + 2.0, "wheel {} vs travel {}", st.wheel_v, st.owned_travel);
        }
    }
}
