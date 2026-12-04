#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! tpfix: this touchpad's firmware wrongly flags real fingers as palms (HID confidence=0), and
//! Windows ignores flagged contacts. tpfix watches the raw reports and, only for touches the
//! firmware flagged, does what Windows would have done: moves the cursor for one-finger slides,
//! scrolls (with inertia) for two-finger scrolls, and clicks for gentle taps. Everything else is
//! left to Windows.

mod engine;
mod scroll;
mod hid;
mod inject;
mod log;

use engine::{Config, Engine, Phase, TouchStats};
use scroll::{ScrollConfig, ScrollStats};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ptr::{null, null_mut};
use std::time::Instant;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows_sys::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows_sys::Win32::System::Threading::{
    CreateMutexW, GetCurrentThread, OpenProcess, QueryFullProcessImageNameW, SetThreadPriority,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, THREAD_PRIORITY_ABOVE_NORMAL,
};
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE,
    RAWINPUTHEADER, RIDEV_DEVNOTIFY, RIDEV_INPUTSINK, RIDEV_REMOVE, RID_INPUT, RIM_TYPEHID,
    RIM_TYPEKEYBOARD,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowExW, GetAncestor,
    GetMessageW, GetWindowThreadProcessId, WindowFromPoint, GA_ROOT,
    KillTimer, PostMessageW, PostQuitMessage, RegisterClassW, SetTimer, HWND_MESSAGE, MSG, WM_CLOSE,
    WM_DESTROY, WM_INPUT, WM_INPUT_DEVICE_CHANGE, WM_TIMER, WNDCLASSW,
};

const CLASS: &str = "tpfix_msg";
const MUTEX: &str = "Local\\tpfix_single_instance";
const GIDC_REMOVAL: usize = 2;
const RI_KEY_BREAK: u16 = 1;
const TIMER_RUN_FOR: usize = 1;
const TIMER_WATCHDOG: usize = 2; // 100 ms while the cursor is clipped
const TIMER_INERTIA: usize = 3; // 10 ms while coasting (USER timers really tick at ~15.6 ms)
const WATCHDOG_MS: u32 = 100;
const INERTIA_TICK_MS: u32 = 10;
const COAST_CURSOR_SLACK_PX: i32 = 8; // cursor moved further than this during a coast: stop it
const VK_CTRL_ALT_WIN: [i32; 4] = [0x11, 0x12, 0x5B, 0x5C]; // Ctrl, Alt, LWin, RWin

const USAGE: &str = "usage: tpfix [options]
  (no options)                 run in the background (single instance, no window)
  --quit                       stop the running instance (waits up to 3 s)
  --log FILE [--verbose]       write a per-touch log (per-report with --verbose)
  --dry-run                    log what it would do without moving, scrolling or clicking
  --gain F                     cursor speed factor during takeovers (default 1)
  --px-scale F                 logical->physical px factor of the gain table (default 1.25 = 125%)
  --typing-ms N                ignore flagged touches this long after a key press (default 400)
  --any-device                 act on touchpads other than VID 0488 / PID 104B
  --no-scroll                  disable the two-finger scroll takeover
  --scroll-gain F              wheel delta per pad unit (default 1; 120 = one notch)
  --scroll-dir auto|natural|reverse   scroll direction (default auto = Windows setting)
  --scroll-hold clip|pin|off   how to keep the cursor still during a scroll (default clip)
  --no-hscroll                 vertical scroll only
  --no-inertia                 no coast after a taken-over scroll
  --inertia-ms N               coast time constant (default 300; 0 disables)
  --no-tap                     don't click (or right-click) for flagged taps
  --swipe-nav browsers|always|off   flagged horizontal 2-finger swipes send Back/Forward
                               over browsers (default), everywhere, or never (scroll instead)
  --run-for SECONDS            exit after N seconds (testing)
  --help, --version";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[derive(Clone, Debug)]
struct Args {
    log: Option<String>,
    verbose: bool,
    dry_run: bool,
    gain: f64,
    px_scale: f64,
    typing_ms: f64,
    any_device: bool,
    quit: bool,
    run_for_s: Option<u32>,
    scroll: bool,
    scroll_gain: f64,
    /// None = follow Windows' setting; Some(+1/-1) = natural/reverse.
    scroll_dir: Option<f64>,
    /// "clip" (default), "pin" (move back each report) or "off".
    scroll_hold: &'static str,
    hscroll: bool,
    inertia: bool,
    /// Inertia time constant in ms (0 disables).
    inertia_ms: f64,
    tap: bool,
    swipe_nav: SwipeNav,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SwipeNav {
    /// Flagged horizontal swipes over a browser send Back/Forward (default).
    Browsers,
    /// Everywhere (Explorer and other apps that understand the mouse Back/Forward buttons).
    Always,
    /// Always horizontal scrolling.
    Off,
}

/// Executables whose two-finger horizontal swipe means history Back/Forward.
const BROWSERS: &[&str] = &[
    "chrome.exe", "msedge.exe", "firefox.exe", "brave.exe", "opera.exe", "vivaldi.exe", "arc.exe",
    "librewolf.exe", "waterfox.exe", "floorp.exe", "zen.exe", "thorium.exe", "browser.exe",
];

/// File name (lower case) of the process that owns the top-level window under `pt`.
fn exe_at(pt: (i32, i32)) -> Option<String> {
    unsafe {
        let w = WindowFromPoint(POINT { x: pt.0, y: pt.1 });
        if w.is_null() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(GetAncestor(w, GA_ROOT), &mut pid);
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) != 0;
        CloseHandle(h);
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        ok.then(|| path.rsplit('\\').next().unwrap_or("").to_lowercase())
    }
}

enum Cli {
    Run(Args),
    Help,
    Version,
}

/// Parse a float flag value: finite, and > 0 (`positive`) or >= 0.
fn num(name: &str, v: String, positive: bool) -> Result<f64, String> {
    match v.parse::<f64>() {
        Ok(x) if x.is_finite() && (x > 0.0 || (!positive && x == 0.0)) => Ok(x),
        _ => Err(format!("{name} needs a {} number, got {v:?}", if positive { "positive" } else { "non-negative" })),
    }
}

fn parse_args() -> Result<Cli, String> {
    let mut a = Args {
        log: None,
        verbose: false,
        dry_run: false,
        gain: 1.0,
        px_scale: 1.25,
        typing_ms: 400.0,
        any_device: false,
        quit: false,
        run_for_s: None,
        scroll: true,
        scroll_gain: scroll::DEFAULT_SCROLL_GAIN,
        scroll_dir: None,
        scroll_hold: "clip",
        hscroll: true,
        inertia: true,
        inertia_ms: scroll::DEFAULT_INERTIA_TAU_MS,
        tap: true,
        swipe_nav: SwipeNav::Browsers,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut val = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--log" => a.log = Some(val("--log")?),
            "--verbose" => a.verbose = true,
            "--dry-run" => a.dry_run = true,
            "--gain" => a.gain = num("--gain", val("--gain")?, true)?,
            "--px-scale" => a.px_scale = num("--px-scale", val("--px-scale")?, true)?,
            "--typing-ms" => a.typing_ms = num("--typing-ms", val("--typing-ms")?, false)?,
            "--any-device" => a.any_device = true,
            "--quit" => a.quit = true,
            "--run-for" => a.run_for_s = Some(val("--run-for")?.parse().map_err(|_| "bad --run-for")?),
            "--no-scroll" => a.scroll = false,
            "--scroll-gain" => a.scroll_gain = num("--scroll-gain", val("--scroll-gain")?, true)?,
            "--scroll-dir" => {
                a.scroll_dir = match val("--scroll-dir")?.as_str() {
                    "auto" => None,
                    "natural" => Some(1.0),
                    "reverse" => Some(-1.0),
                    _ => return Err("--scroll-dir must be auto, natural or reverse".into()),
                }
            }
            "--scroll-hold" => {
                a.scroll_hold = match val("--scroll-hold")?.as_str() {
                    "clip" => "clip",
                    "pin" => "pin",
                    "off" => "off",
                    _ => return Err("--scroll-hold must be clip, pin or off".into()),
                }
            }
            "--no-hscroll" => a.hscroll = false,
            "--no-inertia" => a.inertia = false,
            "--no-tap" => a.tap = false,
            "--swipe-nav" => {
                a.swipe_nav = match val("--swipe-nav")?.as_str() {
                    "browsers" => SwipeNav::Browsers,
                    "always" => SwipeNav::Always,
                    "off" => SwipeNav::Off,
                    _ => return Err("--swipe-nav must be browsers, always or off".into()),
                }
            }
            "--inertia-ms" => a.inertia_ms = num("--inertia-ms", val("--inertia-ms")?, false)?,
            "--help" | "-h" | "/?" => return Ok(Cli::Help),
            "--version" | "-V" => return Ok(Cli::Version),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(Cli::Run(a))
}

/// Per-touch bookkeeping that needs Win32 (cursor reads, injection results).
#[derive(Default)]
struct TouchIo {
    send_fail: u32,
    readback_mismatch: u32,
    external_moves: u32,
    max_inject_us: u128,
    last_target: Option<(i32, i32)>,
    shadow_pred: f64,
    shadow_actual: f64,
}

/// One DWORD from Windows' precision-touchpad settings (`sub` is "" or "\\Status").
fn read_ptp_dword(sub: &str, name: &str) -> Option<u32> {
    let key = wide(&format!(r"Software\Microsoft\Windows\CurrentVersion\PrecisionTouchPad{sub}"));
    let name = wide(name);
    let mut v = 0u32;
    let mut size = 4u32;
    let st = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), RRF_RT_REG_DWORD, null_mut(), (&mut v as *mut u32).cast(), &mut size)
    };
    (st == 0).then_some(v)
}

/// The Windows touchpad settings tpfix follows. Re-read at every touch-down.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PtpSettings {
    /// Settings > Touchpad on/off.
    pad_enabled: bool,
    taps: bool,
    /// "Tap with two fingers to right-click".
    two_finger_taps: bool,
    pan: bool,
    /// +1: "down motion scrolls up" (ScrollDirection 0, the default); -1: reversed.
    scroll_sign: f64,
}

impl PtpSettings {
    fn read() -> Self {
        PtpSettings {
            pad_enabled: read_ptp_dword(r"\Status", "Enabled").unwrap_or(1) != 0,
            taps: read_ptp_dword("", "TapsEnabled").unwrap_or(1) != 0,
            two_finger_taps: read_ptp_dword("", "TwoFingerTapEnabled").unwrap_or(1) != 0,
            pan: read_ptp_dword("", "PanEnabled").unwrap_or(1) != 0,
            scroll_sign: if read_ptp_dword("", "ScrollDirection").unwrap_or(0) == 0 { 1.0 } else { -1.0 },
        }
    }
}

/// Per two-finger-session bookkeeping that needs Win32.
#[derive(Default)]
struct ScrollIo {
    anchor: Option<(i32, i32)>,
    stray_px: f64,
    pins: u32,
    send_fail: u32,
    max_us: u128,
}

#[derive(Default)]
struct Totals {
    scroll_sessions: u32,
    scroll_owned: u32,
    scroll_mid: u32,
    wheel_total: i64,
    coasts: u32,
    coast_wheel: i64,
    taps: u32,
    right_taps: u32,
    navs: u32,
    touches: u32,
    flagged: u32,
    owned: u32,
    rejected_typing: u32,
    rejected_not_vouched: u32,
    px_injected: f64,
    send_fail: u32,
    shadow_pred: f64,
    shadow_actual: f64,
}

struct App {
    args: Args,
    engine: Engine,
    devices: HashMap<isize, hid::Device>,
    last_key_ms: Option<f64>,
    t0: Instant,
    screen: inject::Screen,
    log: log::Log,
    io: TouchIo,
    prev_cursor: Option<(i32, i32)>,
    totals: Totals,
    seen_types: Vec<u32>,
    sio: ScrollIo,
    hold: Option<inject::Hold>,
    hwnd: HWND,
    last_report_ms: f64,
    coast_cursor: Option<(i32, i32)>,
    ptp: PtpSettings,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

impl App {
    fn now(&self) -> f64 {
        self.t0.elapsed().as_secs_f64() * 1000.0
    }

    fn on_raw(&mut self, hraw: HRAWINPUT) {
        let received = Instant::now();
        let hdr = std::mem::size_of::<RAWINPUTHEADER>() as u32;
        let mut size = 0u32;
        unsafe { GetRawInputData(hraw, RID_INPUT, null_mut(), &mut size, hdr) };
        if size == 0 {
            return;
        }
        // At least a whole RAWINPUT, so the reference below is valid even for short (keyboard) input.
        let mut buf = vec![0u64; (size as usize).max(std::mem::size_of::<RAWINPUT>()).div_ceil(8)];
        let got = unsafe { GetRawInputData(hraw, RID_INPUT, buf.as_mut_ptr().cast(), &mut size, hdr) };
        if got == u32::MAX || got < hdr {
            return;
        }
        // SAFETY: buf is u64-aligned, zero-initialised and at least size_of::<RAWINPUT>() bytes;
        // only the union member matching header.dwType is read below.
        let raw = unsafe { &*(buf.as_ptr() as *const RAWINPUT) };
        let now = self.now();
        let kind = raw.header.dwType;
        if !self.seen_types.contains(&kind) {
            self.seen_types.push(kind);
            self.log.line("RAW", format!("first input of type {kind} (0=mouse 1=keyboard 2=hid) size={size}"));
            self.log.flush();
        }

        if raw.header.dwType == RIM_TYPEKEYBOARD {
            let k = unsafe { raw.data.keyboard };
            if k.Flags & RI_KEY_BREAK == 0 {
                // Any key (modifiers too: Ctrl+wheel zooms) stops a coast.
                if let Some(st) = self.engine.scroll.cancel_inertia(scroll::CancelBy::Key, now) {
                    self.end_inertia(st);
                }
            }
            let is_modifier = matches!(k.VKey, 0x10..=0x12 | 0x5B | 0x5C | 0xA0..=0xA5 | 0xFF);
            if k.Flags & RI_KEY_BREAK == 0 && !is_modifier {
                self.last_key_ms = Some(now);
            }
            return;
        }
        if raw.header.dwType != RIM_TYPEHID {
            return;
        }

        let key = raw.header.hDevice as isize;
        if !self.devices.contains_key(&key) {
            match hid::Device::open(raw.header.hDevice, self.args.any_device) {
                Some(d) => {
                    self.log.line(
                        "DEV",
                        format!("handle={key:#x} vid={:04X} pid={:04X} accepted={}", d.vid, d.pid, d.accepted),
                    );
                    self.devices.insert(key, d);
                    self.log.flush();
                }
                None => {
                    self.log.line("DEV", format!("could not open handle={key:#x} err={}", unsafe { GetLastError() }));
                    self.log.flush();
                    return;
                }
            }
        }

        // RAWHID: dwSizeHid, dwCount, then dwCount reports of dwSizeHid bytes.
        // SAFETY: `got` bytes were written into buf, which is at least that long.
        let bytes: &mut [u8] =
            unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<u8>(), got as usize) };
        let base = hdr as usize;
        if bytes.len() < base + 8 {
            return;
        }
        let size_hid = u32::from_le_bytes(bytes[base..base + 4].try_into().unwrap()) as usize;
        let count = u32::from_le_bytes(bytes[base + 4..base + 8].try_into().unwrap()) as usize;
        let data_start = base + 8;
        let Some(total) = size_hid.checked_mul(count) else { return };
        if size_hid == 0 || bytes.len() < data_start + total {
            return;
        }

        for i in 0..count {
            let rep = &mut bytes[data_start + i * size_hid..data_start + (i + 1) * size_hid];
            let dev = self.devices.get_mut(&key).unwrap();
            if !dev.accepted {
                return;
            }
            if !dev.probed {
                dev.probe(rep);
                let msg = format!(
                    "probe links={} scan_time={} contact_id={} width_height={}",
                    dev.max_link, dev.has_scan, dev.has_id, dev.has_size
                );
                self.log.line("DEV", msg);
            }
            let frame = self.devices[&key].parse(rep);
            self.on_frame(&frame, now, received);
        }
    }

    /// Follow changes in Settings > Touchpad. Cheap (four registry reads), done at touch-down.
    fn refresh_settings(&mut self) {
        let p = PtpSettings::read();
        if p != self.ptp {
            self.log.line("SET", format!("{p:?}"));
        }
        self.ptp = p;
        let c = &mut self.engine.scroll.cfg;
        c.sign = self.args.scroll_dir.unwrap_or(p.scroll_sign);
        c.enabled = self.args.scroll && p.pan;
        c.tap2 = self.args.tap && p.taps && p.two_finger_taps;
        self.engine.set_tap(self.args.tap && p.taps);
    }

    fn on_frame(&mut self, f: &engine::Frame, now: f64, received: Instant) {
        if self.engine.phase == Phase::Idle && f.n_tips > 0 {
            self.refresh_settings();
        }
        if !self.ptp.pad_enabled {
            return; // touchpad switched off in Settings: do nothing at all
        }
        let cur = inject::cursor();
        let phase_before = self.engine.phase;
        self.last_report_ms = now;
        let mut out = self.engine.on_frame(f, now, self.last_key_ms);
        let so = std::mem::take(&mut out.scroll);
        self.on_scroll(&so, cur, received);

        if out.tap {
            let ok = inject::click(false, self.args.dry_run);
            self.totals.taps += 1;
            if !ok {
                self.totals.send_fail += 1;
            }
            self.log.line("TAP", format!("clicked for a flagged tap{}", if ok { "" } else { " (SendInput failed)" }));
        }
        if let Some(s) = out.finished {
            self.finish_touch(s);
        }

        // Shadow check on confident touches: our predicted px vs what Windows actually did.
        if let (Some(p), Some(c), Some(pc)) = (out.predicted_px, cur, self.prev_cursor) {
            self.io.shadow_pred += p;
            self.io.shadow_actual += engine::dist(c, pc);
        }
        self.prev_cursor = cur;

        if out.took_over {
            self.screen = inject::screen();
            self.io.last_target = None;
            if let Some(c) = f.lone {
                self.log.line("OWN", format!("took over at pad ({}, {})", c.x, c.y));
            }
        }

        if self.log.verbose {
            if let Some(c) = f.lone {
                self.log.line(
                    "RPT",
                    format!(
                        "n={} tips={} tip={} conf={} x={} y={} phase={:?}->{:?} mv={:?} second={} sphase={:?} wheel={:?} hold={}",
                        f.count,
                        f.n_tips,
                        c.tip as u8,
                        c.conf as u8,
                        c.x,
                        c.y,
                        phase_before,
                        self.engine.phase,
                        out.mv,
                        if f.n_tips >= 2 {
                            format!("{}/{}/{}", f.tips[1].conf as u8, f.tips[1].x, f.tips[1].y)
                        } else {
                            "-".into()
                        },
                        self.engine.scroll.phase,
                        so.wheel,
                        so.hold_cursor as u8
                    ),
                );
            }
        }

        let (Some((dx, dy)), Some(from)) = (out.mv, cur) else { return };
        if let Some(t) = self.io.last_target {
            if t != from {
                self.io.external_moves += 1;
            }
        }
        let moved = inject::move_by(&self.screen, from, dx, dy, self.args.dry_run);
        let us = received.elapsed().as_micros();
        self.io.max_inject_us = self.io.max_inject_us.max(us);
        if !moved.sent {
            self.io.send_fail += 1;
        }
        self.io.last_target = Some(moved.target);
        if self.log.enabled() && !self.args.dry_run {
            if let Some(after) = inject::cursor() {
                let edge = moved.target.0 <= self.screen.x
                    || moved.target.1 <= self.screen.y
                    || moved.target.0 >= self.screen.x + self.screen.w - 1
                    || moved.target.1 >= self.screen.y + self.screen.h - 1;
                if after != moved.target && !edge {
                    self.io.readback_mismatch += 1;
                }
            }
        }
        if self.args.dry_run && self.log.verbose {
            self.log.line("DRY", format!("would move ({dx}, {dy}) to {:?}", moved.target));
        }
    }

    fn on_scroll(&mut self, so: &scroll::ScrollOut, cur: Option<(i32, i32)>, received: Instant) {
        // A report can end one session and start the next: close the old one first, so its
        // cleanup doesn't wipe the new session's cursor anchor.
        if let Some(st) = &so.finished {
            self.release_hold();
            self.finish_scroll(st);
        }
        if so.started {
            self.sio = ScrollIo { anchor: cur, ..Default::default() };
            let nav = match self.args.swipe_nav {
                SwipeNav::Always => true,
                SwipeNav::Off => false,
                SwipeNav::Browsers => cur.and_then(exe_at).is_some_and(|e| BROWSERS.contains(&e.as_str())),
            };
            self.engine.scroll.cfg.nav_swipe = nav;
        }
        if so.right_click {
            let ok = inject::click(true, self.args.dry_run);
            self.totals.right_taps += 1;
            if !ok {
                self.totals.send_fail += 1;
            }
            self.log.line("TAP2", format!("right-clicked for a flagged two-finger tap{}", if ok { "" } else { " (SendInput failed)" }));
        }
        if let Some(nav) = so.nav {
            let ok = inject::xbutton(nav == scroll::Nav::Back, self.args.dry_run);
            self.totals.navs += 1;
            if !ok {
                self.totals.send_fail += 1;
            }
            self.log.line("NAV", format!("{nav:?}{}", if ok { "" } else { " (SendInput failed)" }));
        }
        if let Some(mid) = so.took_over {
            self.screen = inject::screen();
            self.log.line(
                "SCROLL",
                format!("took over handoff={} sign={}", if mid { "mid" } else { "arm" }, self.engine.scroll.cfg.sign),
            );
        }
        if so.released {
            self.log.line("SCROLL", "released to Windows");
        }
        // Windows is turning the one confident finger into cursor motion: keep the cursor still.
        if so.hold_cursor {
            if let (Some(a), Some(c)) = (self.sio.anchor, cur) {
                if a != c {
                    self.sio.stray_px += engine::dist(a, c).min(500.0);
                    self.sio.pins += 1;
                }
                match self.args.scroll_hold {
                    "clip" => match &self.hold {
                        Some(h) => {
                            if !self.args.dry_run {
                                h.reassert();
                            }
                        }
                        None => {
                            // Clipping to the anchor also undoes any stray motion before the takeover.
                            self.hold = Some(inject::Hold::new(a, self.args.dry_run));
                            unsafe { SetTimer(self.hwnd, TIMER_WATCHDOG, WATCHDOG_MS, None) };
                        }
                    },
                    "pin" if a != c => {
                        inject::move_by(&self.screen, a, 0, 0, self.args.dry_run);
                    }
                    _ => {}
                }
            }
        } else {
            self.release_hold();
        }
        if let Some((v, h)) = so.wheel {
            if !inject::wheel(v, h, self.args.dry_run) {
                self.sio.send_fail += 1;
            }
            self.sio.max_us = self.sio.max_us.max(received.elapsed().as_micros());
            if self.args.dry_run && self.log.verbose {
                self.log.line("DRY", format!("would wheel v={v} h={h}"));
            }
        }
        if let Some(st) = so.inertia_done.clone() {
            self.end_inertia(st);
        }
        if so.inertia_started.is_some() {
            let modifier = VK_CTRL_ALT_WIN.iter().any(|&vk| unsafe { GetAsyncKeyState(vk) } as u16 & 0x8000 != 0);
            if modifier {
                let now = self.now();
                if let Some(st) = self.engine.scroll.cancel_inertia(scroll::CancelBy::Modifier, now) {
                    self.end_inertia(st);
                }
            } else {
                self.coast_cursor = cur;
                unsafe { SetTimer(self.hwnd, TIMER_INERTIA, INERTIA_TICK_MS, None) };
            }
        }
    }

    fn inertia_tick(&mut self) {
        let now = self.now();
        if !self.engine.scroll.coasting() {
            unsafe { KillTimer(self.hwnd, TIMER_INERTIA) };
            return;
        }
        // Don't follow an external mouse into another window with our wheel events.
        if let (Some(a), Some(c)) = (self.coast_cursor, inject::cursor()) {
            if (a.0 - c.0).abs() > COAST_CURSOR_SLACK_PX || (a.1 - c.1).abs() > COAST_CURSOR_SLACK_PX {
                if let Some(st) = self.engine.scroll.cancel_inertia(scroll::CancelBy::CursorMoved, now) {
                    self.end_inertia(st);
                }
                return;
            }
        }
        let r = self.engine.scroll.tick(now);
        let sent = r.wheel.is_none_or(|(v, h)| inject::wheel(v, h, self.args.dry_run));
        if let Some(st) = r.done {
            self.end_inertia(st); // the last tick: done whether or not its event went out
        } else if !sent {
            if let Some(st) = self.engine.scroll.cancel_inertia(scroll::CancelBy::SendFail, now) {
                self.end_inertia(st);
            }
        }
    }

    fn end_inertia(&mut self, s: scroll::InertiaStats) {
        unsafe { KillTimer(self.hwnd, TIMER_INERTIA) };
        self.coast_cursor = None;
        self.totals.coasts += 1;
        self.totals.coast_wheel += s.wheel_v.abs() + s.wheel_h.abs();
        if !self.log.enabled() {
            return;
        }
        let ended = s.ended.map_or("decay".to_string(), |b| format!("{b:?}"));
        self.log.line(
            "INERTIA",
            format!(
                "v0={:.2} wheel_v={} wheel_h={} expected={:.0} events={} ticks={} max_gap_ms={:.1} dur={:.0}ms ended={ended}",
                s.v0, s.wheel_v, s.wheel_h, s.expected, s.events, s.ticks, s.max_gap_ms, s.duration_ms
            ),
        );
        self.log.flush();
    }

    fn release_hold(&mut self) {
        if let Some(h) = self.hold.take() {
            if !self.args.dry_run {
                h.release();
            }
            unsafe { KillTimer(self.hwnd, TIMER_WATCHDOG) };
        }
    }

    /// No touchpad report for a while with the cursor clipped: the lift was lost. Let go.
    fn watchdog(&mut self) {
        let now = self.now();
        if self.hold.is_some() && now - self.last_report_ms > engine::STALE_MS {
            self.release_hold();
            if let Some(s) = self.engine.scroll.finish(now) {
                self.finish_scroll(&s);
            }
            self.log.line("SCROLL", "watchdog released cursor hold");
        }
    }

    fn finish_scroll(&mut self, s: &ScrollStats) {
        let io = std::mem::take(&mut self.sio);
        let t = &mut self.totals;
        t.scroll_sessions += 1;
        if s.ever_owned {
            t.scroll_owned += 1;
            if s.handoff_mid {
                t.scroll_mid += 1;
            }
        }
        t.wheel_total += s.wheel_v.abs() + s.wheel_h.abs();
        t.send_fail += io.send_fail;
        if !self.log.enabled() {
            return;
        }
        self.log.line(
            "SCROLL2F",
            format!(
                "dur={:.0}ms reports={} flagged={} both_flagged={} armed={} arm_ms={:.0} axis={:?} handoff={} owned={} \
                 travel_before={:.0} owned_travel={:.0} wheel_v={} wheel_h={} events={} typing_muted={} stray_px={:.0} \
                 pins={} send_fail={} max_us={} final={:?} release_v={:.2} coast={} nav={:?}",
                s.duration_ms,
                s.reports,
                s.flagged_reports,
                s.both_flagged_reports,
                s.armed,
                s.arm_latency_ms,
                s.axis,
                if !s.ever_owned { "-" } else if s.handoff_mid { "mid" } else { "arm" },
                s.ever_owned,
                s.travel_before,
                s.owned_travel,
                s.wheel_v,
                s.wheel_h,
                s.wheel_events,
                s.typing_muted,
                io.stray_px,
                io.pins,
                io.send_fail,
                io.max_us,
                s.final_phase,
                s.release_v,
                match s.coast {
                    None if s.release_v != 0.0 => "yes".to_string(),
                    None => "-".to_string(),
                    Some(c) => format!("{c:?}"),
                },
                s.nav
            ),
        );
        self.log.flush();
    }

    fn finish_touch(&mut self, s: TouchStats) {
        let io = std::mem::take(&mut self.io);
        let t = &mut self.totals;
        t.touches += 1;
        if s.flagged {
            t.flagged += 1;
        }
        if s.ever_owned {
            t.owned += 1;
        }
        match s.final_phase {
            Some(Phase::Rejected(engine::Reason::Typing)) => t.rejected_typing += 1,
            Some(Phase::Rejected(engine::Reason::NotVouched)) => t.rejected_not_vouched += 1,
            _ => {}
        }
        t.px_injected += s.px_injected;
        t.send_fail += io.send_fail;
        if !s.flagged && io.shadow_pred > 0.0 {
            t.shadow_pred += io.shadow_pred;
            t.shadow_actual += io.shadow_actual;
        }
        if !self.log.enabled() {
            return;
        }
        let shadow = if !s.flagged && io.shadow_actual > 0.0 {
            format!(" shadow={:.2}", io.shadow_pred / io.shadow_actual)
        } else {
            String::new()
        };
        let tr = s.transition.map(|(x, y, v)| format!(" flag_at=({x},{y}) v={v:.2}")).unwrap_or_default();
        let size = match (s.w, s.h) {
            (Some(w), Some(h)) => format!(" wh={w}x{h}"),
            _ => String::new(),
        };
        self.log.line(
            "TOUCH",
            format!(
                "dur={:.0}ms reports={} conf1={} flagged={} final={:?} owned={} owned_reports={} \
                 total_travel={:.0} travel={:.0} px={:.0} injects={} typing_muted={} send_fail={} mismatch={} \
                 external={} max_us={} max_disp={:.0} tips={} button={} tapped={}{tr}{size}{shadow}",
                s.duration_ms,
                s.reports,
                s.conf1_reports,
                s.flagged,
                s.final_phase,
                s.ever_owned,
                s.owned_reports,
                s.total_travel,
                s.owned_travel,
                s.px_injected,
                s.inject_count,
                s.typing_suppressed,
                io.send_fail,
                io.readback_mismatch,
                io.external_moves,
                io.max_inject_us,
                s.max_disp,
                s.max_tips,
                s.button,
                s.tapped
            ),
        );
        self.log.flush();
    }

    fn summary(&mut self) {
        let t = &self.totals;
        let shadow = if t.shadow_actual > 0.0 { t.shadow_pred / t.shadow_actual } else { f64::NAN };
        let msg = format!(
            "touches={} flagged={} owned={} rejected_typing={} rejected_not_vouched={} px_injected={:.0} \
             send_fail={} shadow_ratio={:.3} scroll_sessions={} scroll_owned={} scroll_mid={} wheel_total={} coasts={} coast_wheel={} taps={} right_taps={} navs={}",
            t.touches,
            t.flagged,
            t.owned,
            t.rejected_typing,
            t.rejected_not_vouched,
            t.px_injected,
            t.send_fail,
            shadow,
            t.scroll_sessions,
            t.scroll_owned,
            t.scroll_mid,
            t.wheel_total,
            t.coasts,
            t.coast_wheel,
            t.taps,
            t.right_taps,
            t.navs
        );
        self.log.line("SUMMARY", msg);
        self.log.flush();
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_INPUT => {
            APP.with(|a| {
                if let Some(app) = a.borrow_mut().as_mut() {
                    app.on_raw(lp as HRAWINPUT);
                }
            });
        }
        WM_INPUT_DEVICE_CHANGE => {
            if wp == GIDC_REMOVAL {
                APP.with(|a| {
                    if let Some(app) = a.borrow_mut().as_mut() {
                        app.devices.remove(&lp);
                        let now = app.now();
                        if let Some(s) = app.engine.finish(now) {
                            app.finish_touch(s);
                        }
                        app.release_hold();
                        if let Some(st) = app.engine.scroll.cancel_inertia(scroll::CancelBy::Device, now) {
                            app.end_inertia(st);
                        }
                        if let Some(s) = app.engine.scroll.finish(now) {
                            app.finish_scroll(&s);
                        }
                        app.log.line("DEV", format!("removed handle={lp:#x}"));
                    }
                });
            }
        }
        WM_TIMER if wp == TIMER_WATCHDOG => {
            APP.with(|a| {
                if let Some(app) = a.borrow_mut().as_mut() {
                    app.watchdog();
                }
            });
            return 0;
        }
        WM_TIMER if wp == TIMER_INERTIA => {
            APP.with(|a| {
                if let Some(app) = a.borrow_mut().as_mut() {
                    app.inertia_tick();
                }
            });
            return 0;
        }
        WM_TIMER if wp == TIMER_RUN_FOR => {
            DestroyWindow(hwnd); // --run-for elapsed
            return 0;
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            return 0;
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            return 0;
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

fn register_raw(hwnd: HWND) -> bool {
    let devs = [
        RAWINPUTDEVICE { usUsagePage: 0x0D, usUsage: 0x05, dwFlags: RIDEV_INPUTSINK | RIDEV_DEVNOTIFY, hwndTarget: hwnd },
        RAWINPUTDEVICE { usUsagePage: 0x01, usUsage: 0x06, dwFlags: RIDEV_INPUTSINK, hwndTarget: hwnd },
    ];
    unsafe { RegisterRawInputDevices(devs.as_ptr(), devs.len() as u32, std::mem::size_of::<RAWINPUTDEVICE>() as u32) != 0 }
}

fn unregister_raw() {
    let devs = [
        RAWINPUTDEVICE { usUsagePage: 0x0D, usUsage: 0x05, dwFlags: RIDEV_REMOVE, hwndTarget: null_mut() },
        RAWINPUTDEVICE { usUsagePage: 0x01, usUsage: 0x06, dwFlags: RIDEV_REMOVE, hwndTarget: null_mut() },
    ];
    unsafe { RegisterRawInputDevices(devs.as_ptr(), devs.len() as u32, std::mem::size_of::<RAWINPUTDEVICE>() as u32) };
}

/// Ask the running instance to exit and wait for it (up to 3 s). Exit code 0 if none is left.
fn quit_running(class: &[u16], verbose: bool) -> i32 {
    let find = || unsafe { FindWindowExW(HWND_MESSAGE, null_mut(), class.as_ptr(), null()) };
    let h = find();
    if h.is_null() {
        if verbose {
            println!("tpfix is not running");
        }
        return 0;
    }
    unsafe { PostMessageW(h, WM_CLOSE, 0, 0) };
    for _ in 0..60 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        if find().is_null() {
            return 0;
        }
    }
    if verbose {
        eprintln!("tpfix: the running instance did not exit (is it elevated?)");
    }
    1
}

fn main() {
    log::install_panic_hook();
    // Never leave the cursor clipped, whatever happens.
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        inject::unclip();
        prev_hook(info);
    }));
    // The release build has no console of its own; borrow the parent's (if started from a
    // terminal) so --help, --version and argument errors are visible.
    let attached = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } != 0;
    let args = match parse_args() {
        Ok(Cli::Run(a)) => a,
        Ok(Cli::Help) => {
            println!("tpfix {}: {}\n\n{USAGE}", env!("CARGO_PKG_VERSION"), env!("CARGO_PKG_DESCRIPTION"));
            return;
        }
        Ok(Cli::Version) => {
            println!("tpfix {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        Err(e) => {
            eprintln!("tpfix: {e}\n\n{USAGE}");
            std::process::exit(2);
        }
    };
    let class = wide(CLASS);

    if args.quit {
        std::process::exit(quit_running(&class, attached));
    }

    let mutex_name = wide(MUTEX);
    let mutex: HANDLE = unsafe { CreateMutexW(null(), 0, mutex_name.as_ptr()) };
    // NULL means the mutex exists but isn't ours to open (e.g. an elevated instance): also running.
    if mutex.is_null() || unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return;
    }

    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }

    let ptp = PtpSettings::read();
    let t0 = Instant::now();
    let mut lg = log::Log::new(args.log.as_deref(), args.verbose, t0);
    lg.line(
        "START",
        format!(
            "tpfix {} dry_run={} gain={} px_scale={} typing_ms={} any_device={} scroll={} scroll_gain={} scroll_dir={:?} scroll_hold={} hscroll={} inertia={} inertia_ms={} tap={} swipe_nav={:?} settings={:?}",
            env!("CARGO_PKG_VERSION"),
            args.dry_run,
            args.gain,
            args.px_scale,
            args.typing_ms,
            args.any_device,
            args.scroll,
            args.scroll_gain,
            args.scroll_dir,
            args.scroll_hold,
            args.hscroll,
            args.inertia,
            args.inertia_ms,
            args.tap,
            args.swipe_nav,
            ptp
        ),
    );

    let hwnd = unsafe {
        let hinst = GetModuleHandleW(null());
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(wndproc);
        wc.hInstance = hinst;
        wc.lpszClassName = class.as_ptr();
        RegisterClassW(&wc);
        CreateWindowExW(0, class.as_ptr(), null(), 0, 0, 0, 0, 0, HWND_MESSAGE, null_mut(), hinst, null())
    };
    if hwnd.is_null() {
        lg.line("FATAL", "CreateWindowExW failed");
        lg.flush();
        std::process::exit(1);
    }
    if !register_raw(hwnd) {
        lg.line("FATAL", format!("RegisterRawInputDevices failed err={}", unsafe { GetLastError() }));
        lg.flush();
        std::process::exit(1);
    }
    if let Some(s) = args.run_for_s {
        unsafe { SetTimer(hwnd, TIMER_RUN_FOR, s.saturating_mul(1000), None) };
    }

    let scroll_cfg = ScrollConfig {
        enabled: args.scroll && ptp.pan,
        gain: args.scroll_gain,
        sign: args.scroll_dir.unwrap_or(ptp.scroll_sign),
        hscroll: args.hscroll,
        typing_ms: args.typing_ms,
        inertia: args.inertia,
        inertia_tau_ms: args.inertia_ms,
        nav_swipe: false, // decided per session from the window under the cursor
        tap2: args.tap && ptp.taps && ptp.two_finger_taps,
    };
    let cfg = Config {
        typing_ms: args.typing_ms,
        user_gain: args.gain,
        px_scale: args.px_scale,
        scroll: scroll_cfg,
        tap: args.tap && ptp.taps,
    };
    lg.line("START", format!("screen={:?}", inject::screen()));
    lg.flush();
    APP.with(|a| {
        *a.borrow_mut() = Some(App {
            args,
            engine: Engine::new(cfg),
            devices: HashMap::new(),
            last_key_ms: None,
            t0,
            screen: inject::screen(),
            log: lg,
            io: TouchIo::default(),
            prev_cursor: None,
            totals: Totals::default(),
            seen_types: Vec::new(),
            sio: ScrollIo::default(),
            hold: None,
            hwnd,
            last_report_ms: 0.0,
            coast_cursor: None,
            ptp,
        });
    });

    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            DispatchMessageW(&msg);
        }
    }

    unregister_raw();
    APP.with(|a| {
        if let Some(app) = a.borrow_mut().as_mut() {
            let now = app.now();
            if let Some(s) = app.engine.finish(now) {
                app.finish_touch(s);
            }
            app.release_hold();
            if let Some(st) = app.engine.scroll.cancel_inertia(scroll::CancelBy::Quit, now) {
                app.end_inertia(st);
            }
            if let Some(s) = app.engine.scroll.finish(now) {
                app.finish_scroll(&s);
            }
            app.summary();
        }
    });
    unsafe { CloseHandle(mutex) };
}
