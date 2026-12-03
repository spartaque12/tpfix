//! Two-finger scroll takeover. Pure (no Win32), replayable in tests.
//!
//! The firmware clears Confidence on one (or both) fingers of a two-finger scroll; Windows then
//! sees one finger (and moves the cursor) or none, and the scroll stops. Once a two-finger touch
//! is recognised as a scroll (both fingers moving the same way, separation stable) and a finger
//! gets flagged, we emit wheel deltas ourselves and ask the caller to hold the cursor still.

use crate::engine::{Contact, Frame, MAX_STEP, STALE_MS};

pub const SCROLL_ARM_DIST: f64 = 15.0; // centroid travel (pad units) before a scroll is recognised
pub const SCROLL_MIN_FINGER: f64 = 5.0; // each finger must move at least this on the scroll axis
pub const SCROLL_COHERENCE: f64 = 0.35; // slower finger moves at least this fraction of the faster
pub const SCROLL_SEP_TOL: f64 = 20.0; // allowed finger-separation change (absolute floor)
pub const SCROLL_SEP_FRAC: f64 = 0.75; // ... or this fraction of centroid travel
pub const PINCH_DIST: f64 = 40.0; // separation change that marks a pinch/zoom
pub const OPPOSE_DIST: f64 = 10.0; // fingers moving opposite ways by this much: not a scroll
pub const SCROLL_MAX_EVENT: i32 = 480; // clamp one wheel event (4 notches)
pub const DEFAULT_SCROLL_GAIN: f64 = 1.0; // wheel delta per pad unit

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
    /// Back to fewer than two fingers after a scroll; wait for lift.
    Tail,
}

#[derive(Clone, Copy, Debug)]
pub struct ScrollConfig {
    pub enabled: bool,
    pub gain: f64,
    /// +1: wheel = +pad dy (Windows' default "down motion scrolls up"); -1: reversed.
    pub sign: f64,
    pub hscroll: bool,
    pub typing_ms: f64,
}

impl Default for ScrollConfig {
    fn default() -> Self {
        ScrollConfig { enabled: true, gain: DEFAULT_SCROLL_GAIN, sign: 1.0, hscroll: true, typing_ms: 400.0 }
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
}

#[derive(Debug, Default)]
pub struct ScrollOut {
    /// (vertical, horizontal) wheel deltas, already signed for Windows.
    pub wheel: Option<(i32, i32)>,
    /// Keep the cursor still: exactly one finger is confident so Windows is moving the cursor.
    pub hold_cursor: bool,
    /// First report with two fingers down (caller records the cursor anchor).
    pub started: bool,
    /// Some(mid) on the report we take over; mid = flag appeared after the scroll was recognised.
    pub took_over: Option<bool>,
    /// Released ownership because a third finger arrived.
    pub released: bool,
    pub finished: Option<ScrollStats>,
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
}

fn dist(a: (i32, i32), b: (i32, i32)) -> f64 {
    (((a.0 - b.0) as f64).powi(2) + ((a.1 - b.1) as f64).powi(2)).sqrt()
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
        }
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
        if travel > 4.0 * SCROLL_ARM_DIST {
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
            out.took_over = Some(mid);
        }
    }

    pub fn on_frame(&mut self, f: &Frame, now: f64, last_key: Option<f64>) -> ScrollOut {
        let mut out = ScrollOut::default();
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
                out.finished = self.finish(now);
            }
            return out;
        }
        let tips = &f.tips[..n.min(f.tips.len())];
        if tips.iter().any(|c| c.conf) {
            self.vouched = true;
        }
        if self.phase == ScrollPhase::Idle {
            self.phase = ScrollPhase::OneFinger;
        }
        let typing = last_key.is_some_and(|k| now - k < self.cfg.typing_ms);

        // Three or more fingers: gestures are Windows' business.
        if n >= 3 || f.count >= 3 {
            if self.phase == ScrollPhase::Owned {
                out.released = true;
            }
            if self.had_two || n >= 3 {
                self.had_two = true;
                self.phase = ScrollPhase::Multi;
            }
            return out;
        }

        if n == 1 {
            if matches!(self.phase, ScrollPhase::Armed | ScrollPhase::Owned) {
                self.phase = ScrollPhase::Tail;
            }
            if self.phase == ScrollPhase::Tail {
                out.hold_cursor = self.holding;
            }
            return out;
        }

        // Exactly two fingers.
        let (a, b) = (&tips[0], &tips[1]);
        match self.phase {
            ScrollPhase::OneFinger => {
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
            _ => return out, // NotScroll, Multi, rejected, Tail: hands off until lift
        }
        self.stats.reports += 1;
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

        match self.phase {
            ScrollPhase::Watching => {
                if let Some(p) = self.gate(a, b) {
                    self.phase = p;
                    if p == ScrollPhase::Armed {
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
                let g = self.cfg.gain * self.cfg.sign;
                match self.axis {
                    // Pad Y grows downward; positive wheel scrolls the view up (natural default).
                    Axis::Vertical => self.acc.0 += dy * g,
                    // Positive HWHEEL scrolls right; natural: finger moving right shows content to the left.
                    Axis::Horizontal => self.acc.1 -= dx * g,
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
        Frame { count: 2, scan_time: None, lone: Some(a), n_tips: 2, tips }
    }
    fn one(a: Contact) -> Frame {
        let mut tips = [Contact::default(); MAX_CONTACTS];
        tips[0] = a;
        Frame { count: 1, scan_time: None, lone: Some(a), n_tips: 1, tips }
    }
    fn lift() -> Frame {
        Frame { count: 0, scan_time: None, lone: None, n_tips: 0, tips: [Contact::default(); MAX_CONTACTS] }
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
    fn tail_blocks_and_holds_until_lift() {
        let mut s = ScrollTracker::new(ScrollConfig::default());
        let (_, mut t) = stroke(&mut s, 30, 8, 1, 0.0);
        let o = s.on_frame(&one(c(0, 1000, 600, true)), t, None);
        assert!(o.hold_cursor && s.blocks_single());
        t += 7.1;
        assert!(s.on_frame(&lift(), t, None).finished.is_some());
        assert!(!s.blocks_single());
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

    /// Replay the real two-finger capture: `t_ms,HID,contacts,fingers, L1:id0:t1c1:x/y ...`.
    #[test]
    fn replay_scroll_capture() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/scroll_2f.csv");
        let text = std::fs::read_to_string(path).expect("scroll csv");
        let mut s = ScrollTracker::new(ScrollConfig::default());
        let mut sessions = Vec::new();
        let mut t = 0.0;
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
            let frame = Frame { count, scan_time: None, lone: (n > 0).then(|| tips[0]), n_tips: n as u8, tips };
            let o = s.on_frame(&frame, t, None);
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
        assert!((118..=124).contains(&strokes.len()), "strokes {}", strokes.len());
        assert!(armed >= 118, "armed {armed}");
        assert!(owned >= 96, "owned {owned}");
        for st in strokes.iter().filter(|s| s.ever_owned) {
            let expect = st.owned_travel * DEFAULT_SCROLL_GAIN;
            assert!((st.wheel_v.abs() as f64 - expect).abs() <= expect * 0.25 + 2.0, "wheel {} vs travel {}", st.wheel_v, st.owned_travel);
        }
    }
}
