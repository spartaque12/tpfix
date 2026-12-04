//! Cursor injection: absolute SendInput over the virtual desktop, so "Enhance pointer
//! precision" and mouse speed settings don't distort the motion we compute.

use windows_sys::Win32::Foundation::{POINT, RECT};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    ClipCursor, GetClipCursor, GetCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN,
};

/// Tag on our injected events ("TPFX"), visible to low-level hooks as dwExtraInfo.
pub const EXTRA_INFO: usize = 0x5450_4658;

#[derive(Clone, Copy, Debug, Default)]
pub struct Screen {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

pub fn screen() -> Screen {
    unsafe {
        Screen {
            x: GetSystemMetrics(SM_XVIRTUALSCREEN),
            y: GetSystemMetrics(SM_YVIRTUALSCREEN),
            w: GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
            h: GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
        }
    }
}

pub fn cursor() -> Option<(i32, i32)> {
    let mut p = POINT { x: 0, y: 0 };
    (unsafe { GetCursorPos(&mut p) } != 0).then_some((p.x, p.y))
}

/// Pixel -> 0..=65535 so that Windows' truncating mapping lands exactly on `px`.
fn normalise(px: i32, origin: i32, extent: i32) -> i32 {
    let v = ((px - origin) as i64 * 65536 + extent as i64 - 1) / extent as i64;
    v.clamp(0, 65535) as i32
}

pub struct Moved {
    pub target: (i32, i32),
    pub sent: bool,
}

/// Move the cursor by (dx, dy) physical pixels from where it is now.
pub fn move_by(scr: &Screen, from: (i32, i32), dx: i32, dy: i32, dry_run: bool) -> Moved {
    let tx = (from.0 + dx).clamp(scr.x, scr.x + scr.w - 1);
    let ty = (from.1 + dy).clamp(scr.y, scr.y + scr.h - 1);
    if dry_run {
        return Moved { target: (tx, ty), sent: true };
    }
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: normalise(tx, scr.x, scr.w),
                dy: normalise(ty, scr.y, scr.h),
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: EXTRA_INFO,
            },
        },
    };
    let n = unsafe { SendInput(1, &input, std::mem::size_of::<INPUT>() as i32) };
    Moved { target: (tx, ty), sent: n == 1 }
}

/// Holds the cursor on one pixel with ClipCursor, so Windows' own motion from a stray confident
/// finger can't move it (no move-then-snap-back jitter). Restores the previous clip on release.
pub struct Hold {
    at: (i32, i32),
    prev: Option<RECT>,
}

impl Hold {
    pub fn new(at: (i32, i32), dry_run: bool) -> Hold {
        let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        let scr = screen();
        // GetClipCursor reports the whole virtual screen when nothing is clipped.
        let prev = (unsafe { GetClipCursor(&mut r) } != 0
            && (r.left, r.top, r.right, r.bottom) != (scr.x, scr.y, scr.x + scr.w, scr.y + scr.h))
            .then_some(r);
        let h = Hold { at, prev };
        if !dry_run {
            h.reassert();
        }
        h
    }

    /// Re-apply the clip (Windows drops it on some foreground/desktop changes).
    pub fn reassert(&self) {
        let r = RECT { left: self.at.0, top: self.at.1, right: self.at.0 + 1, bottom: self.at.1 + 1 };
        unsafe { ClipCursor(&r) };
    }

    pub fn release(self) {
        unsafe { ClipCursor(self.prev.as_ref().map_or(std::ptr::null(), |r| r as *const RECT)) };
    }
}

/// Emergency release for the panic hook, which can't reach the Hold.
pub fn unclip() {
    unsafe { ClipCursor(std::ptr::null()) };
}

/// Left or right click (down + up) at the current cursor position.
pub fn click(right: bool, dry_run: bool) -> bool {
    if dry_run {
        return true;
    }
    let mk = |flag| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx: 0, dy: 0, mouseData: 0, dwFlags: flag, time: 0, dwExtraInfo: EXTRA_INFO },
        },
    };
    let (down, up) = if right {
        (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP)
    } else {
        (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP)
    };
    let inputs = [mk(down), mk(up)];
    let n = unsafe { SendInput(2, inputs.as_ptr(), std::mem::size_of::<INPUT>() as i32) };
    n == 2
}

/// Mouse Back (XBUTTON1) or Forward (XBUTTON2) click: browser and Explorer history navigation.
pub fn xbutton(back: bool, dry_run: bool) -> bool {
    if dry_run {
        return true;
    }
    let data = if back { 1 } else { 2 }; // XBUTTON1 / XBUTTON2
    let mk = |flag| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx: 0, dy: 0, mouseData: data, dwFlags: flag, time: 0, dwExtraInfo: EXTRA_INFO },
        },
    };
    let inputs = [mk(MOUSEEVENTF_XDOWN), mk(MOUSEEVENTF_XUP)];
    let n = unsafe { SendInput(2, inputs.as_ptr(), std::mem::size_of::<INPUT>() as i32) };
    n == 2
}

/// Scroll by high-resolution wheel deltas (120 = one notch). Returns false if SendInput failed.
pub fn wheel(v: i32, h: i32, dry_run: bool) -> bool {
    if dry_run {
        return true;
    }
    let mk = |delta: i32, flag| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx: 0, dy: 0, mouseData: delta as u32, dwFlags: flag, time: 0, dwExtraInfo: EXTRA_INFO },
        },
    };
    let mut inputs = Vec::with_capacity(2);
    if v != 0 {
        inputs.push(mk(v, MOUSEEVENTF_WHEEL));
    }
    if h != 0 {
        inputs.push(mk(h, MOUSEEVENTF_HWHEEL));
    }
    if inputs.is_empty() {
        return true;
    }
    let n = unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), std::mem::size_of::<INPUT>() as i32) };
    n as usize == inputs.len()
}

#[cfg(test)]
mod tests {
    use super::normalise;

    #[test]
    fn normalise_round_trips_through_truncation() {
        for &(w, origin) in &[(1920, 0), (3840, -1920), (1366, 0)] {
            for px in origin..origin + w {
                let n = normalise(px, origin, w) as i64;
                let back = origin as i64 + n * w as i64 / 65536;
                assert_eq!(back, px as i64, "w={w} px={px}");
            }
        }
    }
}
