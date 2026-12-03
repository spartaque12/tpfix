//! Cursor injection: absolute SendInput over the virtual desktop, so "Enhance pointer
//! precision" and mouse speed settings don't distort the motion we compute.

use windows_sys::Win32::Foundation::POINT;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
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
