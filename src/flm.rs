//! FastFlowLM (FLM) supervision: keep the local NPU backend running with the
//! configured model loaded, so the first hotkey request is already warm.
//!
//! FLM's server mode (`flm serve <model>`) loads the model at launch and serves
//! an OpenAI-compatible API (default port 52625). If Saccade starts and nothing
//! answers on the configured backend port, it launches `flm serve <model>` in
//! the background (hidden, logged to `logs/flm.log`) and waits for `/v1/models`
//! to answer. The FLM process outlives Saccade.

use crate::config::BackendConfig;

pub const DEFAULT_EXECUTABLE: &str = "flm";
pub const DEFAULT_ARGUMENTS: &str = "serve {model}";
pub const DEFAULT_FLM_PORT: u16 = 52625;

/// Split an argument template into argv, honouring double quotes.
pub fn split_args(template: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut has_token = false;
    for ch in template.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                has_token = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if has_token {
                    out.push(std::mem::take(&mut cur));
                    has_token = false;
                }
            }
            c => {
                cur.push(c);
                has_token = true;
            }
        }
    }
    if has_token {
        out.push(cur);
    }
    out
}

/// Port from the configured backend base URL (`http://127.0.0.1:52625/v1`).
pub fn port_from_base_url(base_url: &str) -> Option<u16> {
    let rest = base_url.trim().split_once("://").map(|(_, r)| r)?;
    let host_port = rest.split('/').next()?;
    if let Some(bracket) = host_port.strip_prefix('[') {
        let after = bracket.split_once(']')?.1;
        return after.strip_prefix(':').and_then(|p| p.parse().ok());
    }
    host_port.rsplit_once(':').and_then(|(_, p)| p.parse().ok())
}

/// Effective FLM command and arguments for a backend config.
///
/// `{model}` in the argument template is replaced with the configured model.
/// When the configured backend port differs from FLM's default, `--port <port>`
/// is appended so the server listens where Saccade expects it.
pub fn build_command(backend: &BackendConfig) -> (String, Vec<String>) {
    let exe = if backend.executable.trim().is_empty() {
        DEFAULT_EXECUTABLE.to_string()
    } else {
        backend.executable.trim().to_string()
    };
    let template = if backend.arguments.trim().is_empty() {
        DEFAULT_ARGUMENTS
    } else {
        backend.arguments.trim()
    };
    let model = backend.model.trim();
    let expanded = template.replace("{model}", model);
    let mut args = split_args(&expanded);
    if let Some(port) = port_from_base_url(&backend.base_url) {
        if port != DEFAULT_FLM_PORT && !args.iter().any(|a| a == "--port") {
            args.push("--port".into());
            args.push(port.to_string());
        }
    }
    (exe, args)
}

/// TCP-level check that something is listening on the backend port.
pub fn backend_listening(base_url: &str, timeout_ms: u64) -> bool {
    if !crate::config::is_local_endpoint(base_url) {
        return false;
    }
    let Some(port) = port_from_base_url(base_url) else {
        return false;
    };
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(timeout_ms)).is_ok()
}

#[cfg(windows)]
mod win_spawn {
    use std::os::windows::process::CommandExt;
    use std::process::{Child, Command, Stdio};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;

    /// Launch `flm serve <model>` detached (no console window), logging its
    /// output to `log_path`. Returns the child handle so the caller can watch it.
    pub fn spawn(exe: &str, args: &[String], log_path: &std::path::Path) -> Result<Child, String> {
        if let Some(parent) = log_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .map_err(|e| format!("could not open {log_path:?}: {e}"))?;
        let log2 = log.try_clone().map_err(|e| format!("could not open log handle: {e}"))?;
        let mut cmd = Command::new(exe);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log2))
            .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
        cmd.spawn().map_err(|e| format!("could not launch `{exe}`: {e}"))
    }
}

#[cfg(windows)]
pub use win_spawn::spawn as spawn_flm;

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> BackendConfig {
        BackendConfig::default()
    }

    #[test]
    fn quoted_arguments_are_split() {
        assert_eq!(
            split_args(r#"serve {model} --ctx-len 8192"#),
            vec!["serve", "{model}", "--ctx-len", "8192"]
        );
        assert_eq!(
            split_args(r#""C:\Program Files\flm\flm.exe" serve x"#),
            vec![r"C:\Program Files\flm\flm.exe", "serve", "x"]
        );
        assert_eq!(split_args("  "), Vec::<String>::new());
    }

    #[test]
    fn ports_are_read_from_the_base_url() {
        assert_eq!(port_from_base_url("http://127.0.0.1:52625/v1"), Some(52625));
        assert_eq!(port_from_base_url("http://localhost:8080/v1"), Some(8080));
        assert_eq!(port_from_base_url("http://[::1]:52625/v1"), Some(52625));
        assert_eq!(port_from_base_url("http://127.0.0.1/v1"), None);
    }

    #[test]
    fn default_command_is_flm_serve_model_on_the_default_port() {
        let (exe, args) = build_command(&base());
        assert_eq!(exe, "flm");
        assert_eq!(args, vec!["serve", "nemotron-3.5-bolt-e4b-dflash"]);
    }

    #[test]
    fn custom_model_port_and_arguments_are_used() {
        let mut b = base();
        b.model = "llama3.2:1b".into();
        b.base_url = "http://127.0.0.1:6000/v1".into();
        let (exe, args) = build_command(&b);
        assert_eq!(exe, "flm");
        assert_eq!(args, vec!["serve", "llama3.2:1b", "--port", "6000"]);

        b.executable = r"C:\Tools\flm.exe".into();
        b.arguments = "serve {model} --ctx-len 8192".into();
        let (exe, args) = build_command(&b);
        assert_eq!(exe, r"C:\Tools\flm.exe");
        assert_eq!(args, vec!["serve", "llama3.2:1b", "--ctx-len", "8192", "--port", "6000"]);
    }

    #[test]
    fn backend_listening_is_false_for_a_dead_port() {
        // Port 9 (discard) is almost never listening locally.
        assert!(!backend_listening("http://127.0.0.1:9/v1", 200));
        assert!(!backend_listening("https://example.com/v1", 200));
    }
}
