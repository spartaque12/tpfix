//! Optional file logger. Silent unless --log is given.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::time::Instant;

pub struct Log {
    out: Option<BufWriter<File>>,
    pub verbose: bool,
    t0: Instant,
}

impl Log {
    pub fn new(path: Option<&str>, verbose: bool, t0: Instant) -> Log {
        let out = path.and_then(|p| {
            OpenOptions::new().create(true).append(true).open(p).ok().map(BufWriter::new)
        });
        Log { out, verbose, t0 }
    }

    pub fn enabled(&self) -> bool {
        self.out.is_some()
    }

    pub fn line(&mut self, tag: &str, msg: impl AsRef<str>) {
        if let Some(w) = self.out.as_mut() {
            let ms = self.t0.elapsed().as_secs_f64() * 1000.0;
            let _ = writeln!(w, "{ms:10.1} [{tag}] {}", msg.as_ref());
        }
    }

    pub fn flush(&mut self) {
        if let Some(w) = self.out.as_mut() {
            let _ = w.flush();
        }
    }
}

/// Panics (release builds have no console) go next to the executable.
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let path = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("tpfix-panic.log")))
            .unwrap_or_else(|| "tpfix-panic.log".into());
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{info}");
        }
    }));
}
