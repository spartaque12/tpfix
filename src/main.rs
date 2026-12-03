#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! tpfix: when this touchpad's firmware wrongly flags a moving finger as a palm (HID
//! confidence=0), Windows stops moving the cursor. tpfix takes over such touches and moves
//! the cursor itself, using Windows' own measured gain curve. Everything else is left alone.

mod engine;
mod hid;
mod inject;
mod log;

use engine::{Config, Engine, Phase, TouchStats};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ptr::{null, null_mut};
use std::time::Instant;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{
    CreateMutexW, GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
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
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowExW, GetMessageW,
    PostMessageW, PostQuitMessage, RegisterClassW, SetTimer, HWND_MESSAGE, MSG, WM_CLOSE,
    WM_DESTROY, WM_INPUT, WM_INPUT_DEVICE_CHANGE, WM_TIMER, WNDCLASSW,
};

const CLASS: &str = "tpfix_msg";
const MUTEX: &str = "Local\\tpfix_single_instance";
const GIDC_REMOVAL: usize = 2;
const RI_KEY_BREAK: u16 = 1;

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
}

fn parse_args() -> Result<Args, String> {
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
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut val = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--log" => a.log = Some(val("--log")?),
            "--verbose" => a.verbose = true,
            "--dry-run" => a.dry_run = true,
            "--gain" => a.gain = val("--gain")?.parse().map_err(|_| "bad --gain")?,
            "--px-scale" => a.px_scale = val("--px-scale")?.parse().map_err(|_| "bad --px-scale")?,
            "--typing-ms" => a.typing_ms = val("--typing-ms")?.parse().map_err(|_| "bad --typing-ms")?,
            "--any-device" => a.any_device = true,
            "--quit" => a.quit = true,
            "--run-for" => a.run_for_s = Some(val("--run-for")?.parse().map_err(|_| "bad --run-for")?),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(a)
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

#[derive(Default)]
struct Totals {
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
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        let got = unsafe { GetRawInputData(hraw, RID_INPUT, buf.as_mut_ptr().cast(), &mut size, hdr) };
        if got == u32::MAX || got < hdr {
            return;
        }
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
        let bytes: &mut [u8] =
            unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<u8>(), size as usize) };
        let base = hdr as usize;
        if bytes.len() < base + 8 {
            return;
        }
        let size_hid = u32::from_le_bytes(bytes[base..base + 4].try_into().unwrap()) as usize;
        let count = u32::from_le_bytes(bytes[base + 4..base + 8].try_into().unwrap()) as usize;
        let data_start = base + 8;
        if size_hid == 0 || bytes.len() < data_start + size_hid * count {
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

    fn on_frame(&mut self, f: &engine::Frame, now: f64, received: Instant) {
        let cur = inject::cursor();
        let phase_before = self.engine.phase;
        let out = self.engine.on_frame(f, now, self.last_key_ms);

        if let Some(s) = out.finished {
            self.finish_touch(s);
        }

        // Shadow check on confident touches: our predicted px vs what Windows actually did.
        if let (Some(p), Some(c), Some(pc)) = (out.predicted_px, cur, self.prev_cursor) {
            self.io.shadow_pred += p;
            self.io.shadow_actual += (((c.0 - pc.0).pow(2) + (c.1 - pc.1).pow(2)) as f64).sqrt();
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
                        "n={} tip={} conf={} x={} y={} phase={:?}->{:?} mv={:?}",
                        f.count, c.tip as u8, c.conf as u8, c.x, c.y, phase_before, self.engine.phase, out.mv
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
                 external={} max_us={}{tr}{size}{shadow}",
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
                io.max_inject_us
            ),
        );
        self.log.flush();
    }

    fn summary(&mut self) {
        let t = &self.totals;
        let shadow = if t.shadow_actual > 0.0 { t.shadow_pred / t.shadow_actual } else { f64::NAN };
        let msg = format!(
            "touches={} flagged={} owned={} rejected_typing={} rejected_not_vouched={} px_injected={:.0} \
             send_fail={} shadow_ratio={:.3}",
            t.touches, t.flagged, t.owned, t.rejected_typing, t.rejected_not_vouched, t.px_injected, t.send_fail, shadow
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
                        app.log.line("DEV", format!("removed handle={lp:#x}"));
                    }
                });
            }
        }
        WM_TIMER => {
            DestroyWindow(hwnd);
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

fn main() {
    log::install_panic_hook();
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("tpfix: {e}\nusage: tpfix [--log FILE] [--verbose] [--dry-run] [--gain F] [--px-scale F] [--typing-ms N] [--any-device] [--run-for SECONDS] [--quit]");
            std::process::exit(2);
        }
    };
    let class = wide(CLASS);

    if args.quit {
        unsafe {
            let h = FindWindowExW(HWND_MESSAGE, null_mut(), class.as_ptr(), null());
            if !h.is_null() {
                PostMessageW(h, WM_CLOSE, 0, 0);
            }
        }
        return;
    }

    let mutex_name = wide(MUTEX);
    let mutex: HANDLE = unsafe { CreateMutexW(null(), 0, mutex_name.as_ptr()) };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return; // already running
    }

    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }

    let t0 = Instant::now();
    let mut lg = log::Log::new(args.log.as_deref(), args.verbose, t0);
    lg.line(
        "START",
        format!(
            "tpfix {} dry_run={} gain={} px_scale={} typing_ms={} any_device={}",
            env!("CARGO_PKG_VERSION"),
            args.dry_run,
            args.gain,
            args.px_scale,
            args.typing_ms,
            args.any_device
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
        unsafe { SetTimer(hwnd, 1, s.saturating_mul(1000), None) };
    }

    let cfg = Config { typing_ms: args.typing_ms, user_gain: args.gain, px_scale: args.px_scale };
    lg.line("START", format!("screen={:?}", inject::screen()));
    lg.flush();
    APP.with(|a| {
        *a.borrow_mut() = Some(App {
            args: args.clone(),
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
            app.summary();
        }
    });
    unsafe { CloseHandle(mutex) };
}
