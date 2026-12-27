//! Local rotating diagnostic log. Never logs secrets or conversation content.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

struct Logger {
    dir: PathBuf,
    enabled: bool,
    max_bytes: u64,
    lock: Mutex<()>,
}

static LOGGER: OnceLock<Logger> = OnceLock::new();

/// Initialise the process-wide logger. Safe to call more than once (first call wins).
pub fn init(dir: PathBuf, enabled: bool, max_bytes: u64) {
    let _ = LOGGER.set(Logger {
        dir,
        enabled,
        max_bytes,
        lock: Mutex::new(()),
    });
}

pub fn info(msg: &str) {
    write_line("INFO", msg);
}

pub fn warn(msg: &str) {
    write_line("WARN", msg);
}

pub fn error(msg: &str) {
    write_line("ERROR", msg);
}

pub fn log_dir() -> Option<PathBuf> {
    LOGGER.get().map(|l| l.dir.clone())
}

fn write_line(level: &str, msg: &str) {
    let Some(logger) = LOGGER.get() else {
        return;
    };
    if !logger.enabled {
        return;
    }
    let _g = logger.lock.lock().unwrap_or_else(|e| e.into_inner());
    let _ = std::fs::create_dir_all(&logger.dir);
    let path = logger.dir.join("saccade.log");
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > logger.max_bytes {
            let old = logger.dir.join("saccade.old.log");
            let _ = std::fs::remove_file(&old);
            let _ = std::fs::rename(&path, &old);
        }
    }
    let line = format!(
        "{} {level} {msg}\n",
        chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.3f")
    );
    if let Ok(mut f) = open_append(&path) {
        let _ = f.write_all(line.as_bytes());
        let _ = f.flush();
    }
}

fn open_append(path: &PathBuf) -> std::io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}
