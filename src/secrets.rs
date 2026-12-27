//! Locally encrypted secret storage. A small JSON map, encrypted with Windows
//! DPAPI (current-user scope) and written to `secrets.dat`. Never plaintext on
//! disk, never logged.

use std::collections::BTreeMap;

use crate::config::secrets_path;
use crate::platform::win;

fn load_map() -> BTreeMap<String, String> {
    let Ok(cipher) = std::fs::read(secrets_path()) else {
        return BTreeMap::new();
    };
    let Ok(plain) = win::dpapi_unprotect(&cipher) else {
        return BTreeMap::new();
    };
    serde_json::from_slice(&plain).unwrap_or_default()
}

fn save_map(map: &BTreeMap<String, String>) -> Result<(), String> {
    let path = secrets_path();
    if map.is_empty() {
        let _ = std::fs::remove_file(&path);
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create data dir: {e}"))?;
    }
    let plain = serde_json::to_vec(map).map_err(|e| format!("encode secrets: {e}"))?;
    let cipher = win::dpapi_protect(&plain)?;
    let tmp = path.with_extension("dat.tmp");
    std::fs::write(&tmp, &cipher).map_err(|e| format!("write secrets: {e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("replace secrets: {e}"))?;
    Ok(())
}

pub fn get(key: &str) -> Option<String> {
    load_map().remove(key)
}

/// Store (or clear, when `value` is `None`/blank) one secret.
pub fn set(key: &str, value: Option<&str>) -> Result<(), String> {
    let mut map = load_map();
    match value.map(str::trim).filter(|v| !v.is_empty()) {
        Some(v) => {
            map.insert(key.to_string(), v.to_string());
        }
        None => {
            map.remove(key);
        }
    }
    save_map(&map)
}
