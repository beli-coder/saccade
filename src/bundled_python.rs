//! Bundled Python + SymPy runtime.
//!
//! Saccade carries a small Python 3.12 distribution with SymPy and mpmath
//! inside the executable (`assets/python-bundle.zip`, built by
//! `scripts/make-python-bundle.py`). The first time the `sympy` tool runs (and
//! in the background at startup) the archive is unpacked to
//! `%APPDATA%\Saccade\tools\python`, so exact symbolic math works with no
//! Python installed and no setup by the user. The setting
//! `tools.python_path` remains as an optional override.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::config;

/// The embedded archive: `python/python.exe`, `python/sympy/...`, `python/mpmath/...`.
pub const ARCHIVE: &[u8] = include_bytes!("../assets/python-bundle.zip");

/// Marker written into the extracted directory. Bump it when the archive
/// changes (the scripts prints the new value) so older extractions are replaced.
pub const BUNDLE_ID: &str = "python-3.12.10-sympy-1.14.0-879bb569";

/// Directory the bundle is unpacked to.
pub fn bundle_dir() -> PathBuf {
    config::data_dir().join("tools").join("python")
}

fn marker_matches(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join(".saccade-bundle"))
        .map(|s| s.trim() == BUNDLE_ID)
        .unwrap_or(false)
        && dir.join("python.exe").is_file()
}

/// Ensure the interpreter in `target` is present and current, extracting the
/// embedded archive when needed. Serialized so the startup prewarm and a tool
/// call cannot extract at the same time.
pub fn ensure_bundle_at(target: &Path) -> Result<PathBuf, String> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _guard = LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if marker_matches(target) {
        return Ok(target.to_path_buf());
    }
    let parent = target
        .parent()
        .ok_or_else(|| "bundled Python target has no parent directory".to_string())?;
    std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    let tmp = parent.join(format!("python.extracting-{}", std::process::id()));
    if tmp.exists() {
        let _ = std::fs::remove_dir_all(&tmp);
    }
    std::fs::create_dir_all(&tmp).map_err(|e| format!("create {}: {e}", tmp.display()))?;
    let result = extract_into(&tmp).and_then(|()| {
        std::fs::write(tmp.join(".saccade-bundle"), BUNDLE_ID)
            .map_err(|e| format!("write bundle marker: {e}"))
    });
    if let Err(e) = result {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(e);
    }
    if target.exists() {
        std::fs::remove_dir_all(target)
            .map_err(|e| format!("replace {}: {e}", target.display()))?;
    }
    std::fs::rename(&tmp, target).map_err(|e| format!("move bundled Python into place: {e}"))?;
    Ok(target.to_path_buf())
}

/// Unpack the embedded Python + SymPy for the running app.
pub fn ensure_bundle() -> Result<PathBuf, String> {
    ensure_bundle_at(&bundle_dir())
}

fn extract_into(dir: &Path) -> Result<(), String> {
    let mut archive = zip::ZipArchive::new(Cursor::new(ARCHIVE))
        .map_err(|e| format!("open bundled Python archive: {e}"))?;
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("read bundled Python archive: {e}"))?;
        let raw_name = entry.name().map(|s| s.into_owned()).unwrap_or_default();
        let Some(name) = entry.enclosed_name() else {
            return Err(format!(
                "refusing unsafe path in bundled Python archive: {raw_name}"
            ));
        };
        // Archive entries live under `python/`; strip it so `python.exe` sits
        // directly in the target directory.
        let rel = match name.strip_prefix("python") {
            Ok(r) => r.to_path_buf(),
            Err(_) => continue,
        };
        if rel.as_os_str().is_empty() {
            continue;
        }
        let out_path = dir.join(&rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&out_path)
                .map_err(|e| format!("create {}: {e}", out_path.display()))?;
            continue;
        }
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        let mut out = std::fs::File::create(&out_path)
            .map_err(|e| format!("write {}: {e}", out_path.display()))?;
        std::io::copy(&mut entry, &mut out)
            .map_err(|e| format!("extract {}: {e}", out_path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_has_the_interpreter_and_sympy() {
        let mut archive = zip::ZipArchive::new(Cursor::new(ARCHIVE)).unwrap();
        let mut names = Vec::new();
        for i in 0..archive.len() {
            names.push(archive.by_index(i).unwrap().name().unwrap().into_owned());
        }
        for need in [
            "python/python.exe",
            "python/python312.zip",
            "python/python312._pth",
            "python/sympy/__init__.py",
            "python/mpmath/__init__.py",
        ] {
            assert!(names.iter().any(|n| n == need), "missing {need}");
        }
        assert!(names.iter().all(|n| !n.contains("..") && !n.starts_with('/')), "unsafe path in archive");
        // SymPy's own test suites are stripped from the bundle.
        assert!(!names.iter().any(|n| n.ends_with("/tests/__init__.py")), "test suites should be stripped");
    }

    #[test]
    fn extracts_once_and_replaces_stale_marker() {
        let dir = std::env::temp_dir().join(format!(
            "saccade-bundle-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let target = dir.join("python");
        ensure_bundle_at(&target).unwrap();
        assert!(target.join("python.exe").is_file());
        assert!(target.join("sympy").join("__init__.py").is_file());
        assert_eq!(
            std::fs::read_to_string(target.join(".saccade-bundle")).unwrap().trim(),
            BUNDLE_ID
        );
        // A stale marker forces a re-extraction.
        std::fs::write(target.join(".saccade-bundle"), "old-bundle").unwrap();
        ensure_bundle_at(&target).unwrap();
        assert_eq!(
            std::fs::read_to_string(target.join(".saccade-bundle")).unwrap().trim(),
            BUNDLE_ID
        );
        assert!(target.join("python.exe").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
