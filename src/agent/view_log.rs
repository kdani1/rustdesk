// Process logger of `rustdesk-agent view` (modelled on the lane simulator's SimLogger): every
// record at Info or above goes to `<out>\<tag>.log`; `UDPVIDEO viewer`, `LATENCY client` and
// `VFB viewer` lines also go to the Tap. View mode never calls `hbb_common::init_log`, so the
// user's own RustDesk log folder is not written by this process.

use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use hbb_common::log;

use super::view_metrics::Tap;

pub struct ViewLogger {
    t0: Instant,
    file: Mutex<std::io::BufWriter<std::fs::File>>,
    tap: OnceLock<Arc<Tap>>,
}

static LOGGER: OnceLock<&'static ViewLogger> = OnceLock::new();

/// Whether a line is one the Tap reads.
pub fn tapped(line: &str) -> bool {
    line.contains("UDPVIDEO viewer") || line.contains("LATENCY client") || line.contains("VFB viewer")
}

impl log::Log for ViewLogger {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::Level::Info
    }

    fn log(&self, r: &log::Record) {
        if !self.enabled(r.metadata()) {
            return;
        }
        let line = format!("{}", r.args());
        if let Ok(mut f) = self.file.lock() {
            let wall = hbb_common::chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.6f");
            let _ = writeln!(
                f,
                "[{wall}] [{:>9.3}] {:<5} [{}] {}",
                self.t0.elapsed().as_secs_f64(),
                r.level(),
                r.module_path().unwrap_or(""),
                line
            );
        }
        if tapped(&line) {
            if let Some(t) = self.tap.get() {
                t.on_line(&line);
            }
        }
    }

    fn flush(&self) {
        if let Ok(mut f) = self.file.lock() {
            let _ = f.flush();
        }
    }
}

/// Installs the process logger writing to `path` (once per process).
pub fn install(path: &Path) -> Result<(), String> {
    let file = std::fs::File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let l: &'static ViewLogger = Box::leak(Box::new(ViewLogger {
        t0: Instant::now(),
        file: Mutex::new(std::io::BufWriter::new(file)),
        tap: OnceLock::new(),
    }));
    log::set_logger(l).map_err(|e| format!("logger: {e}"))?;
    log::set_max_level(log::LevelFilter::Info);
    let _ = LOGGER.set(l);
    Ok(())
}

/// Points the logger's line tap at `tap` (once).
pub fn set_tap(tap: Arc<Tap>) {
    if let Some(l) = LOGGER.get() {
        let _ = l.tap.set(tap);
    }
}

pub fn flush() {
    if let Some(l) = LOGGER.get() {
        log::Log::flush(*l);
    }
}
