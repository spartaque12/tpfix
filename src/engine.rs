//! Pure touch state machine: decides when the daemon owns a single-finger touch that the
//! touchpad firmware flagged as a palm (confidence=0), and converts pad motion to cursor pixels.
//! No Win32 here, so it can be replayed against captured CSVs in tests.

// Confident reports required before a flag is trusted as a misfire. Live data showed real slides
// flagged after only 1-2 confident reports; a touch born flagged (0) is still treated as a palm,
// and ARM_DIST + the typing guard keep resting palms from moving the cursor.
pub const MIN_CONF1: u32 = 1;
pub const ARM_DIST: f64 = 12.0; // pad units a slow flagged touch must travel before we take over
pub const MOVING_SPEED: f64 = 0.2; // pad units/ms: at or above this, take over immediately
pub const MAX_STEP: f64 = 150.0; // pad units between reports above which a step is a glitch
pub const NOMINAL_DT: f64 = 7.1; // ms between reports when scan time is unusable
pub const STALE_MS: f64 = 150.0; // report gap that ends a touch
// Tap-to-click for taps the firmware flags mid-tap (Windows then never clicks).
pub const TAP_MAX_MS: f64 = 180.0; // touch-down to lift; gentle taps measured 21-130 ms
pub const TAP_MAX_MOVE: f64 = 24.0; // pad units (~1 mm); measured taps moved 0
const RING: usize = 8;
pub const MAX_CONTACTS: usize = 5;

use crate::scroll::{ScrollConfig, ScrollOut, ScrollTracker};

/// Windows' measured touchpad gain on this machine: (speed in pad units/ms, logical px per pad unit at 125%).
const GAIN_TABLE: [(f64, f64); 10] = [
    (0.05, 0.316),
    (0.15, 0.379),
    (0.275, 0.429),
    (0.425, 0.452),
    (0.625, 0.485),
    (0.875, 0.523),
    (1.25, 0.629),
    (1.75, 0.691),
    (2.5, 0.750),
    (4.0, 0.981),
];

/// Euclidean distance in f64 (no i32 overflow for large pad ranges).
pub fn dist(a: (i32, i32), b: (i32, i32)) -> f64 {
    let (dx, dy) = (f64::from(a.0) - f64::from(b.0), f64::from(a.1) - f64::from(b.1));
    (dx * dx + dy * dy).sqrt()
}

/// Piecewise-linear gain, clamped at both ends.
pub fn gain(speed: f64) -> f64 {
    let (s0, g0) = GAIN_TABLE[0];
    if speed <= s0 {
        return g0;
    }
    for w in GAIN_TABLE.windows(2) {
        let ((sa, ga), (sb, gb)) = (w[0], w[1]);
        if speed <= sb {
            return ga + (gb - ga) * (speed - sa) / (sb - sa);
        }
    }
    GAIN_TABLE[GAIN_TABLE.len() - 1].1
}

/// A one-finger tap that Windows will not click because the firmware flagged it mid-tap:
/// vouched (confident at first), flagged before lift, short, still, never moved the cursor,
/// no second finger, no physical press, not while typing.
pub fn is_flagged_tap(s: &TouchStats, typing: bool) -> bool {
    s.flagged
        && s.conf1_reports >= MIN_CONF1
        && !matches!(s.final_phase, Some(Phase::Rejected(_)))
        && !s.ever_owned
        && !s.continued
        && !s.button
        && s.max_tips <= 1
        && s.duration_ms <= TAP_MAX_MS
        && s.max_disp <= TAP_MAX_MOVE
        && !typing
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Contact {
    pub id: Option<u32>,
    pub tip: bool,
    pub conf: bool,
    pub x: i32,
    pub y: i32,
    pub w: Option<u32>,
    pub h: Option<u32>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Frame {
    pub count: u32,
    pub scan_time: Option<u32>,
    /// First contact with tip=1 (lowest link), if any.
    pub lone: Option<Contact>,
    pub n_tips: u8,
    /// All contacts with tip=1, in link order (first `n_tips` are valid).
    pub tips: [Contact; MAX_CONTACTS],
    /// The pad's physical button is pressed (any button-page usage in the report).
    pub button: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    NotVouched,
    Typing,
    Glitch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Tracking,
    Armed,
    Owned,
    Suspended,
    Rejected(Reason),
}

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub typing_ms: f64,
    pub user_gain: f64,
    /// Converts the table's logical px to the pixels we inject in (physical, 1.25 at 125%).
    pub px_scale: f64,
    pub scroll: ScrollConfig,
    /// Synthesize the click for flagged taps (follows Windows' tap-to-click setting).
    pub tap: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config { typing_ms: 400.0, user_gain: 1.0, px_scale: 1.25, scroll: ScrollConfig::default(), tap: true }
    }
}

#[derive(Clone, Debug, Default)]
pub struct TouchStats {
    pub start_ms: f64,
    pub reports: u32,
    pub conf1_reports: u32,
    pub flagged: bool,
    pub transition: Option<(i32, i32, f64)>,
    pub ever_owned: bool,
    pub final_phase: Option<Phase>,
    pub owned_reports: u32,
    pub owned_travel: f64,
    pub total_travel: f64,
    pub px_injected: f64,
    pub inject_count: u32,
    pub typing_suppressed: u32,
    pub glitches: u32,
    pub w: Option<u32>,
    pub h: Option<u32>,
    pub duration_ms: f64,
    pub start_xy: (i32, i32),
    /// Largest distance from the touch-down point.
    pub max_disp: f64,
    pub max_tips: u8,
    pub button: bool,
    /// Started as the remaining finger of a multi-finger touch (contact id switch).
    pub continued: bool,
    /// tpfix sent a click for this touch.
    pub tapped: bool,
}

#[derive(Debug, Default)]
pub struct Output {
    /// Pixels to move the cursor by (already gained, integer, remainder carried).
    pub mv: Option<(i32, i32)>,
    /// For confident tracked reports: what we *would* have moved, for shadow validation.
    pub predicted_px: Option<f64>,
    /// Stats of a touch that ended before or at this report.
    pub finished: Option<TouchStats>,
    /// True on the report where the daemon took over a touch.
    pub took_over: bool,
    /// Two-finger scroll takeover output.
    pub scroll: ScrollOut,
    /// Send a left click now: a quick, still, vouched tap that the firmware flagged.
    pub tap: bool,
}

pub struct Engine {
    cfg: Config,
    pub phase: Phase,
    contact_id: Option<u32>,
    conf1_reports: u32,
    prev: Option<(i32, i32)>,
    arm_origin: (i32, i32),
    rem: (f64, f64),
    ring: [(f64, f64); RING],
    ring_len: usize,
    ring_pos: usize,
    prev_scan: Option<u32>,
    last_report_ms: Option<f64>,
    stats: TouchStats,
    pub scroll: ScrollTracker,
}

impl Engine {
    pub fn new(cfg: Config) -> Self {
        Engine {
            cfg,
            phase: Phase::Idle,
            contact_id: None,
            conf1_reports: 0,
            prev: None,
            arm_origin: (0, 0),
            rem: (0.0, 0.0),
            ring: [(0.0, 0.0); RING],
            ring_len: 0,
            ring_pos: 0,
            prev_scan: None,
            last_report_ms: None,
            stats: TouchStats::default(),
            scroll: ScrollTracker::new(cfg.scroll),
        }
    }

    fn typing(&self, now: f64, last_key: Option<f64>) -> bool {
        last_key.is_some_and(|k| now - k < self.cfg.typing_ms)
    }

    fn speed(&self) -> f64 {
        let (mut len, mut dt) = (0.0, 0.0);
        for &(l, t) in &self.ring[..self.ring_len] {
            len += l;
            dt += t;
        }
        if dt > 0.0 { len / dt } else { 0.0 }
    }

    fn push_ring(&mut self, len: f64, dt: f64) {
        self.ring[self.ring_pos] = (len, dt);
        self.ring_pos = (self.ring_pos + 1) % RING;
        self.ring_len = (self.ring_len + 1).min(RING);
    }

    /// End the current touch (if any) and return its stats.
    pub fn finish(&mut self, now: f64) -> Option<TouchStats> {
        if self.phase == Phase::Idle {
            return None;
        }
        let mut s = std::mem::take(&mut self.stats);
        s.final_phase = Some(self.phase);
        s.conf1_reports = self.conf1_reports;
        s.duration_ms = now - s.start_ms;
        self.phase = Phase::Idle;
        self.contact_id = None;
        self.conf1_reports = 0;
        self.prev = None;
        self.rem = (0.0, 0.0);
        self.ring_len = 0;
        self.ring_pos = 0;
        self.prev_scan = None;
        Some(s)
    }

    fn start(&mut self, c: &Contact, f: &Frame, now: f64, continued: bool) {
        self.phase = Phase::Tracking;
        self.contact_id = c.id;
        self.conf1_reports = 0;
        self.prev = Some((c.x, c.y));
        self.ring_len = 0;
        self.ring_pos = 0;
        self.rem = (0.0, 0.0);
        self.prev_scan = f.scan_time;
        self.stats = TouchStats {
            start_ms: now,
            reports: 1,
            w: c.w,
            h: c.h,
            start_xy: (c.x, c.y),
            max_tips: f.n_tips,
            button: f.button,
            continued,
            ..Default::default()
        };
        if c.conf {
            self.conf1_reports = 1;
        } else {
            // Born flagged: the firmware never vouched for it. Treat as a real palm.
            self.stats.flagged = true;
            self.phase = Phase::Rejected(Reason::NotVouched);
        }
    }

    pub fn on_frame(&mut self, f: &Frame, now: f64, last_key: Option<f64>) -> Output {
        let mut out = Output::default();

        if let Some(t) = self.last_report_ms {
            if now - t > STALE_MS && self.phase != Phase::Idle {
                out.finished = self.finish(now);
            }
        }
        self.last_report_ms = Some(now);

        // Two-finger scroll runs on its own lifecycle; while it owns the touch, the single-finger
        // logic must not move the cursor (e.g. on the one-finger tail as the fingers lift).
        out.scroll = self.scroll.on_frame(f, now, last_key);
        if self.scroll.blocks_single() && f.n_tips == 1 {
            self.prev = None;
            if self.phase == Phase::Owned {
                self.phase = Phase::Suspended;
            }
            if matches!(self.phase, Phase::Tracking | Phase::Armed | Phase::Suspended) {
                return out;
            }
        }

        // No finger down: the touch is over.
        let c = match f.lone {
            Some(c) if c.tip && f.n_tips > 0 => c,
            _ => {
                if out.finished.is_none() {
                    out.finished = self.finish(now);
                    if let Some(s) = out.finished.as_mut() {
                        let typing = self.typing(now, last_key);
                        if self.cfg.tap && is_flagged_tap(s, typing) {
                            s.tapped = true;
                            out.tap = true;
                        }
                    }
                }
                return out;
            }
        };

        // A different contact id means a new touch.
        let mut continued = false;
        if self.phase != Phase::Idle && c.id.is_some() && self.contact_id.is_some() && c.id != self.contact_id {
            continued = true;
            if out.finished.is_none() {
                out.finished = self.finish(now);
            }
        }

        if self.phase == Phase::Idle {
            self.start(&c, f, now, continued);
            return out;
        }
        self.stats.reports += 1;
        self.stats.max_tips = self.stats.max_tips.max(f.n_tips);
        self.stats.button |= f.button;
        let (sx, sy) = self.stats.start_xy;
        self.stats.max_disp = self.stats.max_disp.max(dist((c.x, c.y), (sx, sy)));
        if self.stats.w.is_none() {
            self.stats.w = c.w;
            self.stats.h = c.h;
        }

        // Multi-finger: Windows handles it (scroll, gestures). Re-anchor when back to one.
        if f.count != 1 || f.n_tips != 1 {
            self.prev = None;
            if self.phase == Phase::Owned {
                self.phase = Phase::Suspended;
            }
            return out;
        }

        let dt = match (f.scan_time, self.prev_scan) {
            (Some(s), Some(p)) => {
                let d = (s.wrapping_sub(p) & 0xFFFF) as f64 * 0.1;
                if (2.0..=50.0).contains(&d) { d } else { NOMINAL_DT }
            }
            _ => NOMINAL_DT,
        };
        self.prev_scan = f.scan_time;

        let Some((px, py)) = self.prev else {
            // Re-anchor after a multi-finger interlude: no delta this report.
            self.prev = Some((c.x, c.y));
            if self.phase == Phase::Suspended {
                self.phase = if c.conf { Phase::Tracking } else { Phase::Owned };
                self.rem = (0.0, 0.0);
            } else if self.phase == Phase::Armed {
                // Measure arm distance from here, not from before the multi-finger interlude.
                self.arm_origin = (c.x, c.y);
            } else if self.phase == Phase::Tracking && c.conf {
                self.conf1_reports += 1;
            }
            return out;
        };

        let (dx, dy) = (c.x - px, c.y - py);
        self.prev = Some((c.x, c.y));
        let len = dist((c.x, c.y), (px, py));
        if len > MAX_STEP {
            self.stats.glitches += 1;
            if self.stats.glitches >= 3 && !matches!(self.phase, Phase::Rejected(_)) {
                self.phase = Phase::Rejected(Reason::Glitch);
            }
            return out;
        }
        self.push_ring(len, dt);
        self.stats.total_travel += len;
        let speed = self.speed();
        let typing = self.typing(now, last_key);

        match self.phase {
            Phase::Tracking => {
                if c.conf {
                    self.conf1_reports += 1;
                    out.predicted_px = Some(len * gain(speed) * self.cfg.px_scale * self.cfg.user_gain);
                    return out;
                }
                self.stats.flagged = true;
                self.stats.transition = Some((c.x, c.y, speed));
                if self.conf1_reports < MIN_CONF1 {
                    self.phase = Phase::Rejected(Reason::NotVouched);
                } else if typing {
                    self.phase = Phase::Rejected(Reason::Typing);
                } else if speed >= MOVING_SPEED {
                    self.take_over(&mut out);
                } else {
                    self.phase = Phase::Armed;
                    self.arm_origin = (c.x, c.y);
                }
                out
            }
            Phase::Armed => {
                if c.conf {
                    self.phase = Phase::Tracking;
                    return out;
                }
                if typing {
                    self.phase = Phase::Rejected(Reason::Typing);
                    return out;
                }
                let (ox, oy) = self.arm_origin;
                let d = dist((c.x, c.y), (ox, oy));
                if d >= ARM_DIST {
                    self.take_over(&mut out);
                }
                out
            }
            Phase::Owned => {
                if c.conf {
                    // Never observed on this device, but if the firmware recovers, hand back to Windows.
                    self.phase = Phase::Tracking;
                    return out;
                }
                self.stats.owned_reports += 1;
                self.stats.owned_travel += len;
                if typing {
                    self.stats.typing_suppressed += 1;
                    return out;
                }
                let g = gain(speed) * self.cfg.px_scale * self.cfg.user_gain;
                self.rem.0 += dx as f64 * g;
                self.rem.1 += dy as f64 * g;
                let (ix, iy) = (self.rem.0.trunc() as i32, self.rem.1.trunc() as i32);
                self.rem.0 -= ix as f64;
                self.rem.1 -= iy as f64;
                if ix != 0 || iy != 0 {
                    self.stats.px_injected += dist((ix, iy), (0, 0));
                    self.stats.inject_count += 1;
                    out.mv = Some((ix, iy));
                }
                out
            }
            Phase::Suspended | Phase::Rejected(_) | Phase::Idle => out,
        }
    }

    pub fn set_tap(&mut self, on: bool) {
        self.cfg.tap = on;
    }

    fn take_over(&mut self, out: &mut Output) {
        // Only deltas after this report are injected: no catch-up jump.
        self.phase = Phase::Owned;
        self.rem = (0.0, 0.0);
        self.stats.ever_owned = true;
        out.took_over = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(x: i32, y: i32, conf: bool) -> Frame {
        Frame {
            count: 1,
            scan_time: None,
            lone: Some(Contact { id: Some(0), tip: true, conf, x, y, w: None, h: None }),
            n_tips: 1,
            tips: [Contact { id: Some(0), tip: true, conf, x, y, w: None, h: None }; MAX_CONTACTS],
            button: false,
        }
    }
    fn lift() -> Frame {
        // Real lift reports keep contact count 1 with no tip.
        Frame { count: 1, scan_time: None, lone: None, n_tips: 0, tips: [Contact::default(); MAX_CONTACTS], button: false }
    }

    #[test]
    fn gain_interpolates_and_clamps() {
        assert!((gain(0.0) - 0.316).abs() < 1e-9);
        assert!((gain(0.05) - 0.316).abs() < 1e-9);
        assert!((gain(4.0) - 0.981).abs() < 1e-9);
        assert!((gain(10.0) - 0.981).abs() < 1e-9);
        let mid = gain(0.1);
        assert!(mid > 0.316 && mid < 0.379);
    }

    #[test]
    fn remainder_accumulates() {
        let mut e = Engine::new(Config { typing_ms: 400.0, user_gain: 1.0, px_scale: 1.0, ..Default::default() });
        let mut t = 0.0;
        // 5 confident, then flagged, moving fast enough to take over immediately.
        for i in 0..5 {
            e.on_frame(&frame(i * 3, 0, true), t, None);
            t += 7.1;
        }
        let mut total = 0;
        for i in 5..1005 {
            let o = e.on_frame(&frame(i * 3, 0, false), t, None);
            if let Some((dx, _)) = o.mv {
                total += dx;
            }
            t += 7.1;
        }
        // 999 post-takeover steps of 3 units at constant speed 3/7.1 u/ms.
        let expect = 999.0 * 3.0 * gain(3.0 / 7.1);
        assert!((total as f64 - expect).abs() <= 1.0, "total {total} expect {expect}");
    }

    #[test]
    fn no_move_on_confident_or_transition_report() {
        let mut e = Engine::new(Config::default());
        let mut t = 0.0;
        for i in 0..10 {
            assert!(e.on_frame(&frame(i * 5, 0, true), t, None).mv.is_none());
            t += 7.1;
        }
        let o = e.on_frame(&frame(50, 0, false), t, None);
        assert!(o.took_over);
        assert!(o.mv.is_none());
        t += 7.1;
        assert!(e.on_frame(&frame(55, 0, false), t, None).mv.is_some());
    }

    #[test]
    fn born_flagged_and_typing_never_move() {
        let mut e = Engine::new(Config::default());
        let mut t = 0.0;
        for i in 0..50 {
            assert!(e.on_frame(&frame(i * 5, 0, false), t, None).mv.is_none());
            t += 7.1;
        }
        let s = e.on_frame(&lift(), t, None).finished.unwrap();
        assert_eq!(s.final_phase, Some(Phase::Rejected(Reason::NotVouched)));

        let mut e = Engine::new(Config::default());
        let key = Some(100.0);
        let mut t = 0.0;
        for i in 0..50 {
            let conf = i < 20;
            assert!(e.on_frame(&frame(i * 5, 0, conf), t, key).mv.is_none() || t - 100.0 >= 400.0);
            t += 7.1;
        }
    }

    /// Replays captured touchpad sessions (t_ms,contacts,tip,conf,x,y,cx,cy,link).
    fn replay(name: &str) -> (u32, u32, u32, f64, f64) {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data").join(name);
        let text = std::fs::read_to_string(&path).expect("test csv");
        // These one-finger captures only log the first contact, so the scroll tracker can't see them.
        let mut cfg = Config::default();
        cfg.scroll.enabled = false;
        let mut e = Engine::new(cfg);
        let (mut flagged, mut owned, mut vouched_flagged) = (0, 0, 0);
        let (mut px, mut travel) = (0.0, 0.0);
        let mut seen_conf0_in_touch = false;
        let mut taps = 0;
        let mut tally = |s: TouchStats| {
            if s.flagged {
                flagged += 1;
                if s.conf1_reports >= MIN_CONF1 {
                    vouched_flagged += 1;
                }
            }
            if s.ever_owned {
                owned += 1;
                px += s.px_injected;
                travel += s.owned_travel;
            }
        };
        for line in text.lines().skip(1) {
            let f: Vec<&str> = line.split(',').collect();
            if f.len() < 6 || line.starts_with('#') {
                continue;
            }
            let t: f64 = f[0].parse().unwrap();
            let contacts: u32 = f[1].parse().unwrap_or(0);
            let frame = if f[2] == "1" {
                let conf = f[3] == "1";
                let c = Contact { id: None, tip: true, conf, x: f[4].parse().unwrap(), y: f[5].parse().unwrap(), w: None, h: None };
                Frame { count: contacts, scan_time: None, lone: Some(c), n_tips: contacts.max(1) as u8, tips: [c; MAX_CONTACTS], button: false }
            } else {
                Frame { count: contacts, scan_time: None, lone: None, n_tips: 0, tips: [Contact::default(); MAX_CONTACTS], button: false }
            };
            let conf = frame.lone.map(|c| c.conf);
            let o = e.on_frame(&frame, t, None);
            if o.tap {
                taps += 1;
            }
            if let Some(s) = o.finished {
                tally(s);
                seen_conf0_in_touch = false;
            }
            match conf {
                Some(true) => assert!(o.mv.is_none(), "{name}: injected on a confident report at {t}"),
                Some(false) => {
                    if !seen_conf0_in_touch {
                        assert!(o.mv.is_none(), "{name}: injected on the first flagged report at {t}");
                    }
                    seen_conf0_in_touch = true;
                }
                None => seen_conf0_in_touch = false,
            }
        }
        if let Some(s) = e.finish(f64::MAX) {
            tally(s);
        }
        println!("{name}: synthesized taps={taps}");
        (flagged, vouched_flagged, owned, px, travel)
    }

    #[test]
    fn replay_captures() {
        let lo = GAIN_TABLE[0].1 * 1.25;
        let hi = GAIN_TABLE[GAIN_TABLE.len() - 1].1 * 1.25;
        for name in ["tp_baseline.csv", "tp_fingertip.csv"] {
            let (flagged, vouched, owned, px, travel) = replay(name);
            let ratio = px / travel;
            println!("{name}: flagged={flagged} vouched={vouched} owned={owned} px={px:.0} travel={travel:.0} px/unit={ratio:.3}");
            assert!(flagged > 0, "{name}: no flagged touches found");
            assert!(owned * 10 >= vouched * 8, "{name}: only {owned} of {vouched} vouched flagged touches were taken over");
            assert!(ratio >= lo * 0.98 && ratio <= hi * 1.02, "{name}: px/unit {ratio} outside gain table");
        }
    }

    /// A one-finger touch at a fixed point: `conf` gives the confidence of each report.
    fn touch(e: &mut Engine, t0: f64, conf: &[bool], moved: i32, key: Option<f64>) -> (Output, f64) {
        let mut t = t0;
        for (i, &c) in conf.iter().enumerate() {
            e.on_frame(&frame(500 + if i + 1 == conf.len() { moved } else { 0 }, 400, c), t, key);
            t += 7.1;
        }
        (e.on_frame(&lift(), t, key), t)
    }

    #[test]
    fn flagged_tap_clicks() {
        let mut e = Engine::new(Config::default());
        let (o, _) = touch(&mut e, 0.0, &[true, true, false, false, false, false, false, false], 0, None);
        assert!(o.tap, "flagged gentle tap should click");
        assert!(o.finished.unwrap().tapped);
    }

    #[test]
    fn taps_that_must_not_click() {
        // Confident the whole time: Windows clicks itself.
        let mut e = Engine::new(Config::default());
        assert!(!touch(&mut e, 0.0, &[true; 8], 0, None).0.tap);
        // Born flagged: palm.
        let mut e = Engine::new(Config::default());
        assert!(!touch(&mut e, 0.0, &[false; 8], 0, None).0.tap);
        // Held too long.
        let mut e = Engine::new(Config::default());
        let mut c = vec![true, true];
        c.extend([false; 40]);
        assert!(!touch(&mut e, 0.0, &c, 0, None).0.tap);
        // Moved.
        let mut e = Engine::new(Config::default());
        assert!(!touch(&mut e, 0.0, &[true, true, false, false, false, false], 60, None).0.tap);
        // Typing.
        let mut e = Engine::new(Config::default());
        assert!(!touch(&mut e, 1000.0, &[true, true, false, false, false, false], 0, Some(900.0)).0.tap);
        // Tap clicking disabled.
        let mut e = Engine::new(Config { tap: false, ..Default::default() });
        assert!(!touch(&mut e, 0.0, &[true, true, false, false, false, false], 0, None).0.tap);
        // Physical press during the touch.
        let mut e = Engine::new(Config::default());
        let mut t = 0.0;
        for i in 0..6 {
            let mut f = frame(500, 400, i < 2);
            f.button = i == 3;
            e.on_frame(&f, t, None);
            t += 7.1;
        }
        assert!(!e.on_frame(&lift(), t, None).tap);
        // Second finger during the touch (two-finger tap is a right click, not ours).
        let mut e = Engine::new(Config::default());
        let mut t = 0.0;
        for i in 0..6 {
            let mut f = frame(500, 400, i < 2);
            if i == 3 {
                f.count = 2;
                f.n_tips = 2;
            }
            e.on_frame(&f, t, None);
            t += 7.1;
        }
        assert!(!e.on_frame(&lift(), t, None).tap);
    }

    /// Replays the gentle-tap capture (`t_ms,HID,contacts,fingers, L1:id0:t1c1:x/y:w0h0 ...`).
    #[test]
    fn replay_taps_capture() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/taps.csv");
        let text = std::fs::read_to_string(path).expect("taps csv");
        let mut e = Engine::new(Config::default());
        let (mut taps, mut touches, mut confident_taps_clicked) = (0, 0, 0);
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
                n += 1;
            }
            let frame = Frame { count, scan_time: None, lone: (n > 0).then(|| tips[0]), n_tips: n as u8, tips, button: false };
            let o = e.on_frame(&frame, t, None);
            if let Some(s) = &o.finished {
                touches += 1;
                if o.tap {
                    taps += 1;
                    assert!(s.flagged && s.duration_ms <= TAP_MAX_MS && s.max_disp <= TAP_MAX_MOVE);
                }
                if !s.flagged && o.tap {
                    confident_taps_clicked += 1;
                }
            }
        }
        println!("taps capture: touches={touches} synthesized clicks={taps}");
        assert_eq!(confident_taps_clicked, 0);
        // 30 flagged taps in the capture; 2 were physical presses held ~200-250 ms, 1 more held 228 ms.
        assert!((24..=28).contains(&taps), "taps {taps}");
    }

    #[test]
    fn suspend_resume_no_jump() {
        let mut e = Engine::new(Config::default());
        let mut t = 0.0;
        for i in 0..5 {
            e.on_frame(&frame(i * 5, 0, true), t, None);
            t += 7.1;
        }
        e.on_frame(&frame(25, 0, false), t, None);
        t += 7.1;
        // second finger lands
        let mut two = frame(30, 0, false);
        two.count = 2;
        two.n_tips = 2;
        assert!(e.on_frame(&two, t, None).mv.is_none());
        t += 7.1;
        // back to one finger far away: anchor only
        assert!(e.on_frame(&frame(800, 0, false), t, None).mv.is_none());
        t += 7.1;
        let o = e.on_frame(&frame(805, 0, false), t, None);
        let (dx, _) = o.mv.unwrap_or((0, 0));
        assert!(dx.abs() < 20, "jumped {dx}");
    }
}
