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

The tests include a replay of two real captures (`tests/data/*.csv`) through the state machine.

## Layout

- `src/engine.rs`: pure state machine and gain curve (no Win32; unit and replay tests)
- `src/hid.rs`: device lookup and HID report parsing
- `src/inject.rs`: absolute `SendInput` over the virtual desktop
- `src/main.rs`: message-only window, raw input, logging, CLI
- `src/log.rs`: optional file log and panic hook
