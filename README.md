# tpfix

A tiny Windows user-mode daemon (Rust, no driver) for a precision touchpad whose firmware wrongly
flags real fingers as palms. It restores cursor movement, two-finger scrolling and tap-to-click
for exactly the touches the firmware broke, and leaves everything else to Windows.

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

Everything the firmware didn't flag stays with Windows: confident touches and scrolls, pinch and
three-finger gestures, firm taps and physical clicks.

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
same way, about 15 pad units, with stable spacing) and a finger is flagged, tpfix takes over:

- It sends high-resolution `SendInput` wheel events (vertical, or horizontal if the stroke is mostly
  sideways), following Windows' scroll-direction setting.
- It locks the cursor in place with `ClipCursor` so the remaining confident finger can't move it.
  The clip is released when the stroke ends: at lift, or 120 ms after the first finger lifts if the
  other stays down (it is a pointing finger again). It is also released when a third finger lands,
  if reports stop for ~150 ms, on exit, and on panic.
- If both fingers ever become confident again, it hands the scroll back to Windows.

Replaying the capture, tpfix took over all 99 flagged strokes and none of the 23 clean ones. Live,
it took over 109 of 123 strokes.

After a taken-over stroke lifts, tpfix adds inertia, as Windows does for its own touchpad
scrolls. It keeps scrolling at the release speed and decays it exponentially (time constant 300 ms,
so the coast is about `speed x 300 ms`). The release speed is measured over the last ~40 ms of
two-finger reports and clamped to the final ~20 ms, so a finger that brakes before lifting doesn't
fling. Slow or stopped strokes don't coast. A coast stops on any touch on the pad, any key, a
cursor move of more than 8 px, or after 2 s. Ctrl/Alt/Win held at lift disables it, so Ctrl+scroll
never turns into a zoom fling. SmoothScroll and similar wheel smoothers ignore injected events, so
they don't interfere.

### Back/Forward swipes in browsers

A two-finger horizontal swipe is Back/Forward in browsers only while it arrives as a native
touchpad gesture. In a capture of ~22 swipes in Chromium, the firmware flagged ~20 of them, so
Windows never delivered the gesture and the swipe did nothing.

When a flagged horizontal swipe is taken over and the window under the cursor belongs to a known
browser (Chrome, Edge, Firefox, Brave, Opera, Vivaldi and other Chromium/Firefox builds), tpfix
sends a mouse Back (fingers moving right) or Forward (left) button press once the taken-over part
of the swipe has travelled ~8 mm, instead of horizontal scroll events. One press per swipe, no
coast. Elsewhere, flagged horizontal swipes still scroll sideways. `--swipe-nav always` uses the
Back/Forward buttons in every app (Explorer understands them too); `--swipe-nav off` always scrolls.

Live: 33 of 33 flagged swipes over a browser navigated (17 Back, 16 Forward).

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

### Two-finger taps (right click)

Two-finger tap-to-right-click breaks the same way. In a capture, Windows right-clicked 10 of 10
two-finger taps that stayed confident and 0 of 14 where a finger was flagged.

When a two-finger touch stays still (each finger within ~1 mm), lifts within 180 ms, never gets a
third finger or turns into a scroll, and had a finger flagged, tpfix sends the right click itself
on lift. Same guards as single taps: no physical press, no typing within 400 ms, and Windows'
"tap with two fingers to right-click" setting must be on. Replaying the capture gives exactly the
14 missing right clicks, and none during 122 scroll strokes. In a short live test, every flagged two-finger tap
right-clicked once, and there were no double right clicks.

### Windows settings it follows

Settings > Bluetooth & devices > Touchpad is re-read at every touch-down: the touchpad on/off
switch (off: tpfix does nothing), tap-to-click, two-finger tap to right-click, two-finger
scrolling and scroll direction.

### Results

Measured with tpfix running: the cursor followed **98%** of flagged moves (from 0%), normal touches
were unchanged at 91%, and latency from report to `SendInput` stayed under 4 ms. Programs with a
low-level mouse hook (SmoothScroll, for example) make every injected event wait for that hook, which
can add occasional delays of tens of milliseconds. It uses about 1 MB of private memory.

## Usage

Run `tpfix.exe` to start it in the background (single instance, no window). From a terminal:

```
tpfix --help                   all options
tpfix --quit                   stop the running instance (waits up to 3 s; exit code 1 if it didn't stop)
tpfix --log tp.log [--verbose] write a per-touch log (per-report with --verbose)
tpfix --dry-run --log tp.log   log what it would do without moving, scrolling or clicking
tpfix --no-scroll / --no-inertia / --no-tap / --no-hscroll   turn individual features off
tpfix --inertia-ms 400         longer coast (default 300; 0 disables)
tpfix --scroll-gain 1.2        faster taken-over scrolls (default 1 wheel unit per pad unit)
tpfix --gain 1.1               faster taken-over cursor motion (default 1)
tpfix --swipe-nav always        Back/Forward swipes in every app, not only browsers
```

Every numeric option is checked: out-of-range or non-numeric values are rejected with a message.

To start it at sign-in, add a value to `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`
pointing at `tpfix.exe`.

The gain table in `src/engine.rs` was measured at the touchpad's default cursor speed and 125%
display scaling. If the touchpad speed or scaling differs, run with `--log` and look at
`shadow_ratio` in the `SUMMARY` line: it compares tpfix's prediction with what Windows actually did
on confident touches and should be close to 1.0. Set `--gain` to the current gain divided by that
ratio.

## Requirements and limits

- Windows 10 1703 or later, x64. The release exe is statically linked and needs no runtime.
- By default tpfix only acts on `VID 0488 / PID 104B`. `--any-device` tries another pad, but the
  thresholds, report interval and gain table are in this pad's units, and it expects all contacts
  in one report (not "hybrid" one-contact-per-report pads).
- Like any normal program, it can't move, scroll or click for windows running as administrator,
  the UAC prompt or the lock screen. Touches there behave as without tpfix.
- If tpfix is killed while it holds the cursor during a scroll (it never is in normal use), the
  cursor stays locked to one pixel. Press Ctrl+Alt+Del, then Esc, to release it.

## Privacy

The keyboard is read only to know *when* a key was pressed (for the typing guards). Key codes are
never stored or logged. Nothing is sent anywhere. With `--log`, the log holds touch statistics and
pad coordinates only. A crash writes `tpfix-panic.log` next to the exe.

## Build

```
cargo build --release
cargo test --release
```

The tests replay five real captures (`tests/data/*.csv`) through the state machines: two of
one-finger slides, one of two-finger scrolls, one of gentle taps and one of two-finger taps.

## Layout

- `src/engine.rs`: pure one-finger state machine, gain curve and tap detection (no Win32; tests)
- `src/scroll.rs`: pure two-finger scroll recogniser, wheel synthesis and inertia (no Win32; tests)
- `src/hid.rs`: device lookup and HID report parsing
- `src/inject.rs`: `SendInput` cursor moves, wheel events and clicks; cursor clip
- `src/main.rs`: message-only window, raw input, settings, logging, CLI
- `src/log.rs`: optional file log and panic hook
