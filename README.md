# tpfix

A tiny Windows user-mode daemon (Rust, no driver) for a precision touchpad whose firmware wrongly
flags a moving finger as a palm.

## The problem

On a Dell Latitude 5540 with a Cirque I2C touchpad (HID `VEN_0488` / `PID_104B`, firmware 0033,
BIOS 1.33.0), the cursor intermittently stops following a one-finger slide for 0.5–3.7 s.

A raw-input capture of the touchpad's HID reports showed:

- The touchpad never stops reporting (~141 Hz, no gaps), so it is not a bus, power or BIOS issue.
- Mid-slide, the touchpad itself clears the HID **Confidence** bit (digitizer usage `0x47`) on a
  real finger, i.e. it declares the contact a palm. This happened in 22–58% of finger-down time.
- Windows' precision-touchpad stack ignores contacts with Confidence=0, as intended, so the cursor
  freezes: it followed 0% of flagged moves versus ~92% of normal ones.
- The X/Y coordinates in the flagged reports are still clean (same step sizes as normal reports),
  and a flagged contact never becomes confident again before the finger lifts.

## What tpfix does

It registers for raw touchpad and keyboard input on a hidden message-only window and parses each
report with `HidP_GetUsageValue` / `HidP_GetUsages`. When a single-finger touch that started out
confident gets flagged, tpfix takes over that touch until lift and moves the cursor itself with
`SendInput` (absolute coordinates over the virtual desktop). It uses a gain curve measured from
Windows' own behaviour on this machine, so the motion feels the same.

Everything else is left to Windows: confident touches, multi-finger gestures and scrolling, taps
and clicks.

Guards against real palms:

- touches flagged from their first report are ignored
- a slow flagged touch must travel 12 pad units before tpfix moves the cursor
- flagged touches within 400 ms of a key-down (modifiers excluded) are ignored

### Two-finger scroll

The same firmware bug breaks two-finger scrolling. In a capture of 122 scroll strokes, only 23 kept
both fingers confident. In 99, the firmware flagged one finger, and in 18 it flagged both at some
point. With one finger flagged, Windows sees a one-finger slide and moves the cursor instead of
scrolling. With both flagged, it sees nothing.

tpfix watches every two-finger touch. When the touch looks like a scroll (both fingers move the
same way, about 15 pad units, with stable spacing) and a finger is flagged, tpfix takes over until
lift:

- It sends high-resolution `SendInput` wheel events (vertical, or horizontal if the stroke is mostly
  sideways), following Windows' scroll-direction setting.
- It locks the cursor in place with `ClipCursor` so the remaining confident finger can't move it.
  The clip is released at lift, after 150 ms with no reports, on exit, and on panic.

Clean scrolls, pinch/zoom, three-finger gestures and two-finger taps stay with Windows. Replaying
the capture, tpfix took over all 99 flagged strokes and left the 22 clean ones alone. Live, it took
over 109 of 123 strokes.

After a taken-over stroke lifts, tpfix adds inertia, as Windows does for its own touchpad
scrolls. It keeps scrolling at the release speed and decays it exponentially (time constant 300 ms,
so the coast is about `speed x 300 ms`). The release speed is measured over the last ~40 ms of
two-finger reports and clamped to the final ~20 ms, so a finger that brakes before lifting doesn't
fling. Slow or stopped strokes don't coast. A coast stops on any touch on the pad, any key, a
cursor move of more than 8 px, or after 2 s. Ctrl/Alt/Win held at lift disables it, so Ctrl+scroll
never turns into a zoom fling. SmoothScroll and similar wheel smoothers ignore injected events, so
they don't interfere.

### Gentle taps

Tap-to-click breaks the same way. A light tap stays on the pad long enough for the firmware to flag
it 1-8 reports (7-55 ms) after touch-down, and Windows then never clicks. In a capture of gentle
taps, Windows clicked 13 of 13 taps that stayed confident and 0 of 30 that were flagged mid-tap.

When a one-finger touch starts out confident, gets flagged, and lifts within 180 ms without moving
more than about 1 mm, tpfix sends the left click itself on lift. It never clicks for:

- touches flagged from their first report (real palms)
- a second finger at any point (two-finger tap is Windows' right click)
- a physical press of the clickpad during the touch
- a tap within 400 ms of typing
- tap-to-click turned off in Windows settings

Live: tpfix clicked 15 of 15 flagged taps, Windows clicked 6 of 6 confident ones, and there were
no double clicks. A replay of two slide recordings produced no clicks.

By default tpfix only acts on `VID 0488 / PID 104B`; pass `--any-device` to try it on another pad.

Measured with tpfix running: the cursor followed **98%** of flagged moves (from 0%), normal touches
were unchanged at 91%, and latency from report to `SendInput` stayed under 4 ms. It used about
1 MB of memory.

## Usage

```
tpfix.exe                       run (single instance, no window)
tpfix.exe --quit                stop the running instance
tpfix.exe --log FILE [--verbose]  per-touch log (and per-report with --verbose)
tpfix.exe --dry-run --log FILE  log what it would do without moving the cursor
tpfix.exe --gain 1.1            scale cursor speed during takeovers
tpfix.exe --px-scale 1.25       logical->physical pixel factor of the gain table (125% scaling)
tpfix.exe --typing-ms 400       typing guard window
tpfix.exe --run-for SECONDS     exit after N seconds (for testing)
tpfix.exe --no-scroll           disable the two-finger scroll takeover
tpfix.exe --scroll-gain 1.0     wheel delta per pad unit (120 = one notch)
tpfix.exe --scroll-dir auto     auto (Windows setting) | natural | reverse
tpfix.exe --scroll-hold clip    clip | pin (move back each report) | off
tpfix.exe --no-hscroll          vertical scroll only
tpfix.exe --no-inertia          no coast after a taken-over scroll
tpfix.exe --inertia-ms 300      coast time constant (longer = floatier)
tpfix.exe --no-tap              don't click for flagged taps
```

To start it at sign-in, add a value to
`HKCU\Software\Microsoft\Windows\CurrentVersion\Run` pointing at `tpfix.exe`.

The gain table in `src/engine.rs` was measured at the touchpad's default cursor speed and 125%
display scaling. If the touchpad speed or scaling differs, check the `shadow_ratio` in a `--log`
run: it compares tpfix's prediction with what Windows actually did on confident touches, and
should be close to 1.0. Adjust `--gain` until it is.

## Build

```
cargo build --release
cargo test --release
```

The tests replay four real captures (`tests/data/*.csv`) through the state machines: two of
one-finger slides, one of two-finger scrolls and one of gentle taps.

## Layout

- `src/engine.rs`: pure state machine and gain curve (no Win32; unit and replay tests)
- `src/scroll.rs`: pure two-finger scroll recogniser and wheel synthesis (no Win32; tests)
- `src/hid.rs`: device lookup and HID report parsing
- `src/inject.rs`: absolute `SendInput` over the virtual desktop, wheel events, cursor clip
- `src/main.rs`: message-only window, raw input, logging, CLI
- `src/log.rs`: optional file log and panic hook
