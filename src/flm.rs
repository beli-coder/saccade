//! FastFlowLM (FLM) supervision: keep the local NPU backend running with the
//! configured model loaded, so the first hotkey request is already warm.
//!
//! FLM's server mode (`flm serve <model>`) loads the model at launch and serves
//! an OpenAI-compatible API (default port 52625). If Saccade starts and nothing
//! answers on the configured backend port, it launches `flm serve <model>` in
//! the background (hidden, logged to `logs/flm.log`) and waits for `/v1/models`
//! to answer. The FLM process outlives Saccade.
//!
//! Launch construction is strict on purpose. The executable and arguments in
//! the config are typically filled by pasting a whole `flm serve ...` command
//! into one field, so the template is normalized instead of concatenated:
//! a pasted program name is dropped, `serve` and the model must appear once
//! each (directly after `serve`), every other argument is an option with its
//! own value, duplicate or conflicting options are rejected before launch,
//! and `--port` always matches the configured backend URL port.

use crate::config::BackendConfig;

pub const DEFAULT_EXECUTABLE: &str = "flm";
/// Shipped through prealpha.17; kept so config migration can replace only an
/// unmodified copy.
pub const PRIOR_DEFAULT_ARGUMENTS: &str = "serve {model} -c 32768 --port 52625 --pmode turbo --prefix-cache-mb 4096 --prefix-slots 8 --prefix-min-gain 64 --prefix-min-boundary 128 -r 3";
/// `--img-pre-resize 0` = keep the original image size; the local runtime's
/// own `max_pixels` cap (16,777,216 px) then does the only downscale.
pub const DEFAULT_ARGUMENTS: &str = "serve {model} -c 32768 --port 52625 --pmode turbo --prefix-cache-mb 4096 --prefix-slots 8 --prefix-min-gain 64 --prefix-min-boundary 128 --img-pre-resize 0";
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

/// A validated FastFlowLM launch: program plus argv, ready for `Command`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    pub exe: String,
    pub args: Vec<String>,
    /// Normalizations applied to the configured template (logged, not shown
    /// as errors): dropped duplicate `serve`/model tokens or a pasted program.
    pub notes: Vec<String>,
}

impl Launch {
    /// The complete command line, quoted for display and logging.
    pub fn command_line(&self) -> String {
        let mut line = quote_arg(&self.exe);
        for a in &self.args {
            line.push(' ');
            line.push_str(&quote_arg(a));
        }
        line
    }
}

fn quote_arg(arg: &str) -> String {
    if arg.is_empty() || arg.chars().any(|c| c.is_whitespace() || c == '"') {
        format!("\"{}\"", arg.replace('"', "\\\""))
    } else {
        arg.to_string()
    }
}

fn basename_lower(p: &str) -> String {
    p.rsplit(['\\', '/']).next().unwrap_or(p).to_ascii_lowercase()
}

/// Does `token` refer to the FLM program itself (e.g. `flm`, `flm.exe`, or the
/// configured executable path)? Used to drop a whole pasted command's program
/// name from the argument list.
fn is_program_reference(token: &str, program: &str) -> bool {
    let strip = |s: String| s.strip_suffix(".exe").unwrap_or(&s).to_string();
    let pb = basename_lower(program);
    let tb = basename_lower(token);
    let p_stem = strip(pb.clone());
    let t_stem = strip(tb.clone());
    tb == pb || t_stem == p_stem || t_stem == DEFAULT_EXECUTABLE
}

/// Split the configured executable field into (program, extra arguments).
///
/// An unquoted Windows path with spaces (`C:\Program Files\FastFlowLM\flm.exe
/// serve ...`) is joined up to the first token ending in `.exe`; if there is no
/// `.exe`, the first token is the program and the rest are pasted arguments.
fn split_program(tokens: Vec<String>) -> (String, Vec<String>) {
    if tokens.is_empty() {
        return (DEFAULT_EXECUTABLE.to_string(), Vec::new());
    }
    let first_is_exe = tokens[0].to_ascii_lowercase().ends_with(".exe");
    if !first_is_exe {
        if let Some(pos) = tokens.iter().position(|t| t.to_ascii_lowercase().ends_with(".exe")) {
            let program = tokens[..=pos].join(" ");
            return (program, tokens[pos + 1..].to_vec());
        }
    }
    let program = tokens[0].clone();
    (program, tokens[1..].to_vec())
}

/// Build the exact FastFlowLM launch for a backend config, or return a clear
/// error explaining why the configured template cannot be launched safely.
///
/// Rules:
/// - The program comes from the first token of `backend.executable` (default
///   `flm`); anything after it is treated as pasted arguments.
/// - `backend.arguments` (default `serve {model}`) is tokenized individually,
///   `{model}` replaced with the configured model; a leading program token is
///   dropped.
/// - `serve` appears exactly once and is followed immediately by the model, which
///   also appears exactly once; repeated `serve`/model tokens from a pasted full
///   command are collapsed (recorded in `notes`).
/// - Every other token must be an option (`-x` / `--name` / `--name=value`,
///   with its value as the next token when it is not itself an option). An
///   unexpected positional token is an error (this is what FLM reports as "too
///   many positional options"), naming the configured model so a stale model in
///   the arguments can be fixed.
/// - Duplicate options, duplicate values, or an option given twice are errors.
/// - `--port` is always present and must agree with the configured base URL
///   port; a conflicting `--port` is an error.
pub fn build_launch(backend: &BackendConfig) -> Result<Launch, String> {
    let model = backend.model.trim();
    if model.is_empty() {
        return Err("No model is configured for FastFlowLM (Settings → Model backend → Model).".into());
    }
    let exe_tokens = split_args(&backend.executable);
    let (program, inline_args) = split_program(exe_tokens);
    if program.trim().is_empty() {
        return Err("FastFlowLM executable is empty.".into());
    }
    let template = if backend.arguments.trim().is_empty() {
        DEFAULT_ARGUMENTS.to_string()
    } else {
        backend.arguments.trim().to_string()
    };
    let mut tokens: Vec<String> = inline_args;
    for t in split_args(&template) {
        tokens.push(t.replace("{model}", model));
    }
    let mut notes: Vec<String> = Vec::new();
    while tokens.first().is_some_and(|t| is_program_reference(t, &program)) {
        let dropped = tokens.remove(0);
        notes.push(format!("dropped pasted program token `{dropped}`"));
    }

    let mut serve_seen = 0usize;
    let mut model_seen = 0usize;
    let mut options: Vec<(String, Option<String>)> = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let t = tokens[i].clone();
        if t.starts_with('-') && t.len() > 1 {
            let (name, value) = match t.split_once('=') {
                Some((n, v)) => (n.to_string(), Some(v.to_string())),
                None => {
                    let mut v = None;
                    if let Some(next) = tokens.get(i + 1) {
                        if !next.starts_with('-') && !next.eq_ignore_ascii_case("serve") && next != model {
                            v = Some(next.clone());
                            i += 1;
                        }
                    }
                    (t.clone(), v)
                }
            };
            options.push((name, value));
        } else if t.eq_ignore_ascii_case("serve") {
            serve_seen += 1;
            if serve_seen > 1 {
                notes.push("collapsed a duplicate `serve`".into());
            }
        } else if t == model {
            model_seen += 1;
            if model_seen > 1 {
                notes.push(format!("collapsed a duplicate model `{model}`"));
            }
        } else {
            return Err(format!(
                "FastFlowLM arguments contain an unexpected positional argument `{t}`: the only positional arguments may be `serve` and the configured model `{model}`. Remove `{t}` from the arguments or change the Model setting. (Configured arguments: `{}`.)",
                backend.arguments.trim()
            ));
        }
        i += 1;
    }

    // Duplicate option names are almost always a pasted command plus a template;
    // refuse before launching rather than letting FLM fail with a parse error.
    let mut seen: Vec<String> = Vec::new();
    for (name, _) in &options {
        if seen.iter().any(|s| s == name) {
            let values: Vec<String> = options
                .iter()
                .filter(|(n, _)| n == name)
                .map(|(_, v)| match v {
                    Some(v) => format!("`{v}`"),
                    None => "(no value)".to_string(),
                })
                .collect();
            return Err(format!(
                "FastFlowLM argument `{name}` is given more than once ({}); keep a single value.",
                values.join(" vs ")
            ));
        }
        seen.push(name.clone());
    }

    // The server must listen where Saccade looks for it.
    let url_port = port_from_base_url(&backend.base_url);
    if let Some((_, value)) = options.iter().find(|(n, _)| n == "--port") {
        let raw = value.as_deref().unwrap_or("");
        let port: u16 = raw.parse().map_err(|_| {
            format!("FastFlowLM argument `--port` needs a numeric value, got `{raw}`.")
        })?;
        if let Some(up) = url_port {
            if port != up {
                return Err(format!(
                    "FastFlowLM argument `--port {port}` conflicts with the backend URL port {up} ({}). Make them match.",
                    backend.base_url
                ));
            }
        }
    } else {
        let port = url_port.unwrap_or(DEFAULT_FLM_PORT);
        options.push(("--port".into(), Some(port.to_string())));
    }

    let mut args = vec!["serve".to_string(), model.to_string()];
    for (name, value) in options {
        args.push(name);
        if let Some(v) = value {
            args.push(v);
        }
    }
    Ok(Launch { exe: program, args, notes })
}

/// Lowercased executable file name configured for FastFlowLM (e.g. `flm.exe`),
/// used together with the `flm*` pattern to recognise its running processes
/// when the user restarts the backend.
pub fn exe_hint(backend: &BackendConfig) -> String {
    let tokens = split_args(&backend.executable);
    let (program, _) = split_program(tokens);
    let base = program
        .trim()
        .trim_matches('"')
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if base.is_empty() || base == DEFAULT_EXECUTABLE {
        "flm.exe".into()
    } else if base.ends_with(".exe") {
        base
    } else {
        format!("{base}.exe")
    }
}

/// Does a process executable name belong to FastFlowLM? `flm.exe`, any
/// `flm-*` / `flm_*` helper binary, or the configured executable's file name.
pub fn is_flm_process_name(name: &str, extra: &[String]) -> bool {
    let n = name.to_ascii_lowercase();
    n == "flm.exe"
        || n.starts_with("flm-")
        || n.starts_with("flm_")
        || extra.iter().any(|e| e.eq_ignore_ascii_case(&n))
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

/// Size of the FLM log before a launch, so the error tail can be read from the
/// point this launch started writing.
pub fn log_offset(path: &std::path::Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// Read the output a FLM launch wrote to the log since `from_offset`, condensed
/// into one line for the UI. `[saccade]` lines (our own command header) are
/// skipped so the actual FastFlowLM error is what the user sees.
pub fn read_launch_error(path: &std::path::Path, from_offset: u64) -> Option<String> {
    let data = std::fs::read(path).ok()?;
    let start = if (from_offset as usize) <= data.len() { from_offset as usize } else { 0 };
    let text = String::from_utf8_lossy(&data[start..]);
    let lines: Vec<&str> = text
        .lines()
        .map(|l| l.trim_end())
        .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with("[saccade]"))
        .collect();
    if lines.is_empty() {
        return None;
    }
    // FLM prints the error early and may repeat it; take the first few distinct
    // lines and cap the length.
    let mut distinct: Vec<&str> = Vec::new();
    for l in lines.iter() {
        let l = l.trim();
        if !distinct.iter().any(|d| *d == l) {
            distinct.push(l);
        }
        if distinct.len() >= 4 {
            break;
        }
    }
    let mut msg = distinct.join(" | ");
    if msg.chars().count() > 500 {
        msg = msg.chars().take(500).collect::<String>() + "…";
    }
    Some(msg)
}

/// Environment variables removed from the FLM child environment so an inherited
/// override cannot silently disable DFlash2 speculation.
pub const SCRUB_ENV: [&str; 1] = ["FLM_DISABLE_SPECULATION"];

/// Apply the launch environment policy to a prepared FLM command.
pub fn apply_launch_env(cmd: &mut std::process::Command) {
    for key in SCRUB_ENV {
        cmd.env_remove(key);
    }
}

#[cfg(windows)]
mod win_spawn {
    use super::Launch;
    use std::os::windows::process::CommandExt;
    use std::process::{Child, Command, Stdio};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;

    /// Launch a validated FastFlowLM command detached (no console window),
    /// writing the full command line and the process output to `log_path`.
    /// Returns the child handle so the caller can watch it.
    pub fn spawn(launch: &Launch, log_path: &std::path::Path) -> Result<Child, String> {
        if let Some(parent) = log_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .map_err(|e| format!("could not open {log_path:?}: {e}"))?;
        let mut header = log.try_clone().map_err(|e| format!("could not open log handle: {e}"))?;
        {
            use std::io::Write;
            let _ = writeln!(
                header,
                "[saccade] launching: {}",
                launch.command_line()
            );
            let _ = header.flush();
        }
        let log2 = log.try_clone().map_err(|e| format!("could not open log handle: {e}"))?;
        let mut cmd = Command::new(&launch.exe);
        // Speculation (DFlash2 draft) must stay enabled for the verified-fastest
        // launch; an inherited FLM_DISABLE_SPECULATION would silently turn it off.
        super::apply_launch_env(&mut cmd);
        cmd.args(&launch.args)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log2))
            .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
        cmd.spawn()
            .map_err(|e| format!("could not launch `{}`: {e}", launch.command_line()))
    }
}

#[cfg(windows)]
pub use win_spawn::spawn as spawn_flm;

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> BackendConfig {
        let mut b = BackendConfig::default();
        b.model = "fixture-model".into();
        b
    }

    fn args(launch: &Launch) -> Vec<&str> {
        launch.args.iter().map(|s| s.as_str()).collect()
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
    fn launch_env_removes_speculation_override() {
        #[cfg(unix)]
        let mut cmd = {
            let mut c = std::process::Command::new("sh");
            c.args(["-c", "printf %s \"$FLM_DISABLE_SPECULATION\""]);
            c
        };
        #[cfg(windows)]
        let mut cmd = {
            let mut c = std::process::Command::new("cmd");
            c.args(["/C", "echo", "%FLM_DISABLE_SPECULATION%"]);
            c
        };
        cmd.env("FLM_DISABLE_SPECULATION", "1");
        apply_launch_env(&mut cmd);
        let out = cmd.output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "");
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
        // No model id is baked into the defaults: an unconfigured backend fails
        // with a clear error instead of launching some arbitrary model.
        let err = build_launch(&BackendConfig::default()).unwrap_err();
        assert!(err.contains("No model is configured"), "{err}");

        let mut b = base();
        b.model = "fixture-model".into();
        let l = build_launch(&b).unwrap();
        assert_eq!(l.exe, "flm");
        assert_eq!(
            l.command_line(),
            "flm serve fixture-model -c 32768 --port 52625 --pmode turbo --prefix-cache-mb 4096 --prefix-slots 8 --prefix-min-gain 64 --prefix-min-boundary 128 --img-pre-resize 0"
        );
    }

    #[test]
    fn custom_model_port_and_arguments_are_used() {
        let mut b = base();
        b.model = "llama3.2:1b".into();
        b.base_url = "http://127.0.0.1:6000/v1".into();
        b.arguments = "serve {model}".into();
        let l = build_launch(&b).unwrap();
        assert_eq!(l.exe, "flm");
        assert_eq!(args(&l), vec!["serve", "llama3.2:1b", "--port", "6000"]);

        b.executable = r"C:\Tools\flm.exe".into();
        b.arguments = "serve {model} --ctx-len 8192".into();
        let l = build_launch(&b).unwrap();
        assert_eq!(l.exe, r"C:\Tools\flm.exe");
        assert_eq!(args(&l), vec!["serve", "llama3.2:1b", "--ctx-len", "8192", "--port", "6000"]);
    }

    /// The exact owner-reported case: a whole command pasted into the arguments
    /// field (or executable field) while the template still said `serve {model}`
    /// produced `serve <model> ... serve <model>` and FLM exited 1 with "too many
    /// positional options".
    #[test]
    fn full_command_pasted_into_arguments_is_normalized() {
        let mut b = base();
        b.model = "qwen3.5-dflash2:9b".into();
        b.executable = "flm".into();
        b.arguments = "flm serve qwen3.5-dflash2:9b -c 32768 --port 52625 --pmode performance --prefix-cache-mb 2048 --prefix-slots 2 -r 3 serve {model}".into();
        let l = build_launch(&b).unwrap();
        assert_eq!(l.exe, "flm");
        assert_eq!(
            args(&l),
            vec![
                "serve", "qwen3.5-dflash2:9b", "-c", "32768", "--port", "52625", "--pmode",
                "performance", "--prefix-cache-mb", "2048", "--prefix-slots", "2", "-r", "3"
            ]
        );
        assert_eq!(
            l.command_line(),
            "flm serve qwen3.5-dflash2:9b -c 32768 --port 52625 --pmode performance --prefix-cache-mb 2048 --prefix-slots 2 -r 3"
        );
        assert!(!l.notes.is_empty());
    }

    #[test]
    fn full_command_in_the_executable_field_is_normalized() {
        let mut b = base();
        b.model = "qwen3.5-dflash2:9b".into();
        b.executable = "flm serve qwen3.5-dflash2:9b -c 32768 --port 52625 --pmode performance --prefix-cache-mb 2048 --prefix-slots 2 -r 3".into();
        // bare template: the pasted command already carries all its own flags
        b.arguments = "serve {model}".into();
        let l = build_launch(&b).unwrap();
        assert_eq!(l.exe, "flm");
        assert_eq!(
            l.command_line(),
            "flm serve qwen3.5-dflash2:9b -c 32768 --port 52625 --pmode performance --prefix-cache-mb 2048 --prefix-slots 2 -r 3"
        );
    }

    #[test]
    fn quoted_windows_program_with_spaces_is_kept_whole() {
        let mut b = base();
        b.model = "qwen3.5-dflash2:9b".into();
        b.executable = r#""C:\Program Files\FastFlowLM\flm.exe" -c 32768"#.into();
        b.arguments = "serve {model}".into();
        let l = build_launch(&b).unwrap();
        assert_eq!(l.exe, r"C:\Program Files\FastFlowLM\flm.exe");
        assert_eq!(args(&l), vec!["serve", "qwen3.5-dflash2:9b", "-c", "32768", "--port", "52625"]);
    }

    #[test]
    fn unquoted_windows_program_with_spaces_is_kept_whole() {
        let mut b = base();
        b.executable = r"C:\Program Files\FastFlowLM\flm.exe -c 32768".into();
        b.arguments = "serve {model}".into();
        let l = build_launch(&b).unwrap();
        assert_eq!(l.exe, r"C:\Program Files\FastFlowLM\flm.exe");
        assert_eq!(l.args[0], "serve");
        assert_eq!(l.args[2], "-c");
    }

    #[test]
    fn missing_serve_and_model_are_inserted() {
        let mut b = base();
        b.model = "qwen3.5-dflash2:9b".into();
        b.arguments = "-c 32768 --pmode performance".into();
        let l = build_launch(&b).unwrap();
        assert_eq!(
            args(&l),
            vec!["serve", "qwen3.5-dflash2:9b", "-c", "32768", "--pmode", "performance", "--port", "52625"]
        );
    }

    #[test]
    fn stale_model_name_in_arguments_is_reported_as_conflict() {
        let mut b = base();
        b.model = "qwen3.5-dflash2:9b".into();
        b.arguments = "serve nemotron-3.5-bolt-e4b-dflash -c 32768".into();
        let e = build_launch(&b).unwrap_err();
        assert!(e.contains("nemotron-3.5-bolt-e4b-dflash"), "{e}");
        assert!(e.contains("qwen3.5-dflash2:9b"), "{e}");
    }

    #[test]
    fn duplicate_options_are_rejected_before_launch() {
        let mut b = base();
        b.model = "qwen3.5-dflash2:9b".into();
        b.arguments = "serve {model} -c 32768 -c 4096".into();
        let e = build_launch(&b).unwrap_err();
        assert!(e.contains("`-c`") && e.contains("more than once"), "{e}");
    }

    #[test]
    fn duplicate_long_option_is_rejected() {
        let mut b = base();
        b.arguments = "serve {model} --pmode performance --pmode balanced".into();
        let e = build_launch(&b).unwrap_err();
        assert!(e.contains("`--pmode`"), "{e}");
    }

    #[test]
    fn port_must_match_the_backend_url() {
        let mut b = base();
        b.arguments = "serve {model} --port 6000".into();
        let e = build_launch(&b).unwrap_err();
        assert!(e.contains("--port 6000") && e.contains("52625"), "{e}");

        b.base_url = "http://127.0.0.1:6000/v1".into();
        b.arguments = "serve {model}".into();
        let l = build_launch(&b).unwrap();
        assert_eq!(args(&l), vec!["serve", "fixture-model", "--port", "6000"]);
    }

    #[test]
    fn equals_style_option_is_parsed() {
        let mut b = base();
        b.model = "qwen3.5-dflash2:9b".into();
        b.arguments = "serve {model} --ctx-len=32768 --port=52625".into();
        let l = build_launch(&b).unwrap();
        // `--name=value` is split into its own argv entries on the way out.
        assert_eq!(
            args(&l),
            vec!["serve", "qwen3.5-dflash2:9b", "--ctx-len", "32768", "--port", "52625"]
        );
    }

    #[test]
    fn unexpected_positional_argument_is_rejected() {
        let mut b = base();
        b.arguments = "serve {model} extra-positional".into();
        let e = build_launch(&b).unwrap_err();
        assert!(e.contains("extra-positional"), "{e}");
    }

    #[test]
    fn empty_model_is_rejected() {
        let mut b = base();
        b.model = "  ".into();
        assert!(build_launch(&b).is_err());
    }

    #[test]
    fn error_tail_reads_actual_flm_output_since_launch() {
        let dir = std::env::temp_dir().join(format!("saccade-flm-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let log = dir.join("flm.log");
        std::fs::write(&log, "[saccade] old launch\nError: old error\n").unwrap();
        let off = log_offset(&log);
        let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        use std::io::Write;
        writeln!(f, "[saccade] launching: flm serve x --port 52625").unwrap();
        writeln!(f, "Error parsing arguments: too many positional options have been specified on the command line").unwrap();
        writeln!(f).unwrap();
        let tail = read_launch_error(&log, off).unwrap();
        assert!(tail.contains("too many positional options"), "{tail}");
        assert!(!tail.contains("old error"), "{tail}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backend_listening_is_false_for_a_dead_port() {
        // Port 9 (discard) is almost never listening locally.
        assert!(!backend_listening("http://127.0.0.1:9/v1", 200));
        assert!(!backend_listening("https://example.com/v1", 200));
    }

    #[test]
    fn exe_hint_and_process_names_identify_fastflowlm() {
        let mut b = base();
        assert_eq!(exe_hint(&b), "flm.exe");
        b.executable = r#""C:\Program Files\FastFlowLM\FLM.exe" serve {model}"#.into();
        assert_eq!(exe_hint(&b), "flm.exe");
        b.executable = r"C:\Tools\my-flm-server".into();
        assert_eq!(exe_hint(&b), "my-flm-server.exe");
        assert!(is_flm_process_name("flm.exe", &[]));
        assert!(is_flm_process_name("FLM-helper.exe", &[]));
        assert!(is_flm_process_name("flm_worker.exe", &[]));
        assert!(is_flm_process_name("my-flm-server.exe", &["my-flm-server.exe".into()]));
        assert!(!is_flm_process_name("notepad.exe", &["my-flm-server.exe".into()]));
        assert!(!is_flm_process_name("my-flm-server.exe", &[]));
    }
}
