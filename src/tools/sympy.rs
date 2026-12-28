//! SymPy bridge: exact symbolic mathematics (integration, differentiation,
//! equation solving, matrices, limits, series) through a local Python
//! interpreter.
//!
//! * The helper script is embedded in the binary and written to the data
//!   directory on first use; nothing is downloaded.
//! * Expressions are validated here (character set, banned names, size) before
//!   SymPy ever sees them, and the helper only accepts a fixed set of
//!   operations and structured fields. No arbitrary code is passed through.
//! * Runs as a child process with a hard timeout and no network use.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::config;
use crate::tools::ToolContext;

pub const SCRIPT: &str = include_str!("sympy_tool.py");

const OPS: [&str; 11] = [
    "simplify",
    "expand",
    "factor",
    "apart",
    "differentiate",
    "integrate",
    "limit",
    "series",
    "solve",
    "substitute",
    "matrix",
];

const MATRIX_OPS: [&str; 18] = [
    "det",
    "inverse",
    "rref",
    "rank",
    "eigenvals",
    "eigenvects",
    "transpose",
    "trace",
    "nullspace",
    "rowspace",
    "columnspace",
    "charpoly",
    "adjugate",
    "multiply",
    "power",
    "linsolve",
    "determinant",
    "inv",
];

/// Identifiers that must never reach `sympify`, plus Python builtins that could
/// reach the filesystem or interpreter state.
const BANNED_WORDS: [&str; 30] = [
    "import",
    "eval",
    "exec",
    "open",
    "compile",
    "lambda",
    "globals",
    "locals",
    "getattr",
    "setattr",
    "delattr",
    "vars",
    "dir",
    "input",
    "exit",
    "quit",
    "breakpoint",
    "os",
    "sys",
    "subprocess",
    "sympify",
    "parse_expr",
    "pickle",
    "builtins",
    "shutil",
    "socket",
    "pathlib",
    "class",
    "def",
    "while",
];

fn clip(text: &str, max: usize) -> String {
    let t: String = text.chars().take(max).collect();
    if t.chars().count() < text.chars().count() {
        format!("{t}…")
    } else {
        t
    }
}

/// Reject anything that is not a plain mathematical expression.
pub fn validate_expression(input: &str) -> Result<(), String> {
    let s = input.trim();
    if s.is_empty() {
        return Err("empty expression".into());
    }
    if s.chars().count() > 2000 {
        return Err("expression too long (2000 characters max)".into());
    }
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_ascii_digit() || c == '.' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                i += 1;
            }
            let token: String = chars[start..i].iter().collect();
            if token.matches('.').count() > 1 || token == "." {
                return Err(format!("`{token}` is not a valid number"));
            }
            continue;
        }
        let ok = c.is_ascii_alphabetic()
            || c.is_whitespace()
            || matches!(
                c,
                '+' | '-' | '*' | '/' | '^' | '(' | ')' | '[' | ']' | ',' | '=' | '<' | '>' | '!' | '_' | '%'
            );
        if !ok {
            return Err(format!(
                "unsupported character `{c}` in expression — use plain math syntax like `sin(x)*exp(x)` or `x**2 + 3*x`"
            ));
        }
        i += 1;
    }
    if s.contains("__") {
        return Err("double underscores are not allowed in expressions".into());
    }
    // Word check on identifier-like tokens.
    let mut word = String::new();
    for c in s.chars().chain(std::iter::once(' ')) {
        if c.is_ascii_alphanumeric() || c == '_' {
            word.push(c.to_ascii_lowercase());
        } else if !word.is_empty() {
            if BANNED_WORDS.contains(&word.as_str()) {
                return Err(format!("`{word}` is not allowed in a math expression"));
            }
            word.clear();
        }
    }
    Ok(())
}

/// A single variable name (letter/underscore then alphanumerics).
pub fn validate_name(input: &str) -> Result<(), String> {
    let s = input.trim();
    if s.is_empty() || s.chars().count() > 32 {
        return Err("invalid variable name".into());
    }
    let mut chars = s.chars();
    let first = chars.next().unwrap();
    if !(first.is_ascii_alphabetic() || first == '_') {
        return Err(format!("invalid variable name `{s}`"));
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(format!("invalid variable name `{s}`"));
    }
    if s.contains("__") || BANNED_WORDS.contains(&s.to_ascii_lowercase().as_str()) {
        return Err(format!("variable name `{s}` is not allowed"));
    }
    Ok(())
}

/// Turn model-supplied tool arguments into the validated request object the
/// Python helper understands. Unknown keys are rejected so the contract stays
/// explicit; every string that ends up in SymPy is checked here.
pub fn build_request(args: &Value) -> Result<Value, String> {
    let obj = args.as_object().ok_or("sympy arguments must be an object")?;
    let op = obj
        .get("operation")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if op.is_empty() {
        return Err(format!(
            "`operation` is required; use one of: {}",
            OPS.join(", ")
        ));
    }
    let op = if op == "evaluate" { "substitute".to_string() } else { op };
    if !OPS.contains(&op.as_str()) {
        return Err(format!(
            "unknown sympy operation `{op}`; use one of: {}",
            OPS.join(", ")
        ));
    }
    let mut req = Map::new();
    req.insert("operation".into(), json!(op));

    for key in obj.keys() {
        let allowed = matches!(
            key.as_str(),
            "operation"
                | "expression"
                | "equations"
                | "variable"
                | "variables"
                | "order"
                | "lower"
                | "upper"
                | "point"
                | "direction"
                | "domain"
                | "substitutions"
                | "numeric"
                | "matrix"
                | "matrix_b"
                | "matrix_op"
                | "power"
        );
        if !allowed {
            return Err(format!("unknown sympy argument `{key}`"));
        }
    }

    if let Some(s) = obj.get("expression").and_then(|v| v.as_str()) {
        validate_expression(s)?;
        req.insert("expression".into(), json!(s.trim()));
    }
    if let Some(eqs) = obj.get("equations") {
        let list: Vec<String> = match eqs {
            Value::Array(a) => a
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(|s| s.trim().to_string())
                        .ok_or_else(|| "equations entries must be strings".to_string())
                })
                .collect::<Result<Vec<_>, _>>()?,
            Value::String(s) => vec![s.trim().to_string()],
            _ => return Err("`equations` must be a list of strings".into()),
        };
        if list.is_empty() {
            return Err("`equations` is empty".into());
        }
        if list.len() > 8 {
            return Err("too many equations (max 8)".into());
        }
        for e in &list {
            validate_expression(e)?;
        }
        req.insert("equations".into(), json!(list));
    }
    if let Some(v) = obj.get("variable").and_then(|v| v.as_str()) {
        validate_name(v)?;
        req.insert("variable".into(), json!(v.trim()));
    }
    if let Some(vs) = obj.get("variables") {
        let names: Vec<String> = match vs {
            Value::Array(a) => a
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(|s| s.trim().to_string())
                        .ok_or_else(|| "variables entries must be strings".to_string())
                })
                .collect::<Result<Vec<_>, _>>()?,
            Value::String(s) => s
                .split([',', ' '])
                .filter(|p| !p.trim().is_empty())
                .map(|p| p.trim().to_string())
                .collect(),
            _ => return Err("`variables` must be a list of names".into()),
        };
        if names.is_empty() || names.len() > 6 {
            return Err("`variables` needs 1 to 6 names".into());
        }
        for n in &names {
            validate_name(n)?;
        }
        req.insert("variables".into(), json!(names));
    }
    for key in ["lower", "upper", "point"] {
        if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
            validate_expression(s)?;
            req.insert(key.into(), json!(s.trim()));
        }
    }
    if let Some(o) = obj.get("order") {
        let n = o.as_i64().ok_or("`order` must be an integer")?;
        req.insert("order".into(), json!(n));
    }
    if let Some(d) = obj.get("direction").and_then(|v| v.as_str()) {
        if d != "+" && d != "-" {
            return Err("`direction` must be '+' or '-'".into());
        }
        req.insert("direction".into(), json!(d));
    }
    if let Some(d) = obj.get("domain").and_then(|v| v.as_str()) {
        let d = d.trim().to_ascii_lowercase();
        if d != "real" && d != "complex" {
            return Err("`domain` must be 'real' or 'complex'".into());
        }
        req.insert("domain".into(), json!(d));
    }
    if let Some(m) = obj.get("matrix").and_then(|v| v.as_str()) {
        validate_expression(m)?;
        req.insert("matrix".into(), json!(m.trim()));
    }
    if let Some(m) = obj.get("matrix_b").and_then(|v| v.as_str()) {
        validate_expression(m)?;
        req.insert("matrix_b".into(), json!(m.trim()));
    }
    if let Some(m) = obj.get("matrix_op").and_then(|v| v.as_str()) {
        let m = m.trim().to_ascii_lowercase();
        if !MATRIX_OPS.contains(&m.as_str()) {
            return Err(format!(
                "unknown matrix_op `{m}`; use one of: {}",
                MATRIX_OPS.join(", ")
            ));
        }
        req.insert("matrix_op".into(), json!(m));
    }
    if let Some(p) = obj.get("power") {
        let n = p.as_i64().ok_or("`power` must be an integer")?;
        req.insert("power".into(), json!(n));
    }
    if let Some(subs) = obj.get("substitutions") {
        let map = subs
            .as_object()
            .ok_or("`substitutions` must be an object like {\"x\": 2}")?;
        if map.len() > 12 {
            return Err("too many substitutions (max 12)".into());
        }
        let mut out = Map::new();
        for (k, v) in map {
            validate_name(k)?;
            let val = match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => return Err(format!("substitution value for `{k}` must be a string or number")),
            };
            validate_expression(&val)?;
            out.insert(k.clone(), json!(val));
        }
        req.insert("substitutions".into(), Value::Object(out));
    }
    if let Some(b) = obj.get("numeric").and_then(|v| v.as_bool()) {
        req.insert("numeric".into(), json!(b));
    }

    match op.as_str() {
        "solve" => {
            if !req.contains_key("equations") && !req.contains_key("expression") {
                return Err("solve needs `expression` or `equations`".into());
            }
        }
        "matrix" => {
            if !req.contains_key("matrix") {
                return Err("matrix operations need `matrix`, e.g. \"[[1,2],[3,4]]\"".into());
            }
        }
        "substitute" => {
            if !req.contains_key("expression") || !req.contains_key("substitutions") {
                return Err("substitute needs `expression` and `substitutions`".into());
            }
        }
        _ => {
            if !req.contains_key("expression") {
                return Err(format!("`{op}` needs `expression`"));
            }
        }
    }
    if op == "integrate" {
        let lo = req.get("lower").is_some();
        let hi = req.get("upper").is_some();
        if lo != hi {
            return Err("definite integration needs both `lower` and `upper`".into());
        }
    }
    if op == "limit" && !req.contains_key("point") {
        return Err("limit needs `point` (use \"oo\" for infinity)".into());
    }
    Ok(Value::Object(req))
}

// ---------------------------------------------------------------------------
// Python runtime discovery and process handling
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct PythonRuntime {
    pub program: String,
    pub leading_args: Vec<String>,
    pub sympy_version: String,
}

static RUNTIME_CACHE: OnceLock<Mutex<Option<(String, PythonRuntime)>>> = OnceLock::new();
static SCRIPT_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

struct CmdOutput {
    status_ok: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn run_child_collect(mut child: Child, stdin_data: Option<Vec<u8>>, timeout: Duration) -> Result<CmdOutput, String> {
    let stdin_thread = stdin_data.map(|data| {
        let mut stdin = child.stdin.take();
        std::thread::spawn(move || {
            if let Some(pipe) = stdin.as_mut() {
                let _ = pipe.write_all(&data);
                let _ = pipe.flush();
            }
            drop(stdin);
        })
    });
    let out_pipe = child.stdout.take();
    let err_pipe = child.stderr.take();
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = out_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = err_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if start.elapsed() > timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("no answer within {} s", timeout.as_secs()));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(format!("waiting for the process failed: {e}")),
        }
    };
    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    if let Some(t) = stdin_thread {
        let _ = t.join();
    }
    Ok(CmdOutput {
        status_ok: status.success(),
        stdout,
        stderr,
    })
}

fn command_for(program: &str, leading_args: &[String]) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(leading_args);
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn probe(program: &str, leading_args: &[String]) -> Option<String> {
    let mut cmd = command_for(program, leading_args);
    cmd.arg("-c").arg("import sympy; print(sympy.__version__)");
    let child = cmd.spawn().ok()?;
    let out = run_child_collect(child, None, Duration::from_secs(20)).ok()?;
    if !out.status_ok {
        return None;
    }
    let version = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if version.is_empty() { None } else { Some(version) }
}

/// Candidate interpreters, in order: an explicit `tools.python_path` override,
/// the bundled Python + SymPy that ships inside Saccade, then system Pythons.
/// Returns the candidates and any setup problem encountered while preparing
/// the bundled interpreter (so the final error can say why it was skipped).
fn candidates(preferred: &str) -> (Vec<(String, Vec<String>)>, Vec<String>) {
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    let mut problems: Vec<String> = Vec::new();
    let p = preferred.trim();
    if !p.is_empty() {
        out.push((p.to_string(), Vec::new()));
    }
    #[cfg(windows)]
    {
        match crate::bundled_python::ensure_bundle() {
            Ok(dir) => out.push((dir.join("python.exe").to_string_lossy().into_owned(), Vec::new())),
            Err(e) => problems.push(format!("bundled Python could not be prepared: {e}")),
        }
        out.push(("python".into(), Vec::new()));
        out.push(("py".into(), vec!["-3".into()]));
        out.push(("python3".into(), Vec::new()));
        out.push((r"C:\Windows\py.exe".into(), vec!["-3".into()]));
    }
    #[cfg(not(windows))]
    {
        let _ = &mut problems;
        out.push(("python3".into(), Vec::new()));
        out.push(("python".into(), Vec::new()));
    }
    (out, problems)
}

/// Find (and cache) a Python interpreter that can import SymPy.
pub fn runtime(preferred: &str) -> Result<PythonRuntime, String> {
    let key = preferred.trim().to_string();
    let cache = RUNTIME_CACHE.get_or_init(|| Mutex::new(None));
    if let Some((k, rt)) = cache.lock().unwrap().as_ref() {
        if *k == key {
            return Ok(rt.clone());
        }
    }
    let (cands, problems) = candidates(&key);
    let mut tried = Vec::new();
    for (program, args) in cands {
        tried.push(program.clone());
        if let Some(version) = probe(&program, &args) {
            let rt = PythonRuntime {
                program,
                leading_args: args,
                sympy_version: version,
            };
            *cache.lock().unwrap() = Some((key, rt.clone()));
            return Ok(rt);
        }
    }
    let mut msg = format!(
        "SymPy is unavailable: no Python 3 interpreter with the `sympy` package could be started (tried: {}).",
        tried.join(", ")
    );
    for p in &problems {
        msg.push_str(" ");
        msg.push_str(p);
        msg.push('.');
    }
    msg.push_str(
        " Saccade normally extracts its own bundled Python + SymPy to the data directory; \
         check that this folder is writable, or set a Python path in Saccade Settings -> Tools. \
         Use the `math` tool in the meantime.",
    );
    Err(msg)
}

fn ensure_script() -> Result<PathBuf, String> {
    let lock = SCRIPT_LOCK.get_or_init(|| Mutex::new(()));
    let _guard = lock.lock().unwrap();
    let dir = config::data_dir().join("tools");
    let path = dir.join("sympy_tool.py");
    std::fs::create_dir_all(&dir).map_err(|e| format!("create tools dir: {e}"))?;
    let up_to_date = std::fs::read_to_string(&path).map(|s| s == SCRIPT).unwrap_or(false);
    if !up_to_date {
        std::fs::write(&path, SCRIPT).map_err(|e| format!("write sympy helper: {e}"))?;
    }
    Ok(path)
}

// ---------------------------------------------------------------------------
// Warm SymPy worker
// ---------------------------------------------------------------------------
//
// Spawning Python + importing SymPy costs ~0.5 s every call. A persistent
// `sympy_tool.py --worker` child (one JSON request per stdin line, one JSON
// reply per stdout line) pays that cost once, so normal expressions answer in
// a few milliseconds. The worker is keyed by interpreter (python_path); a
// timeout or crash kills it and the next call respawns. One-shot spawning
// remains as a fallback if the worker cannot be started.

struct SympyWorker {
    key: String,
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<String>,
    stderr: Arc<Mutex<String>>,
}

impl SympyWorker {
    fn recycle(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

static WORKER: OnceLock<Mutex<Option<SympyWorker>>> = OnceLock::new();

fn worker_slot() -> &'static Mutex<Option<SympyWorker>> {
    WORKER.get_or_init(|| Mutex::new(None))
}

fn worker_key(rt: &PythonRuntime) -> String {
    format!("{}|{}", rt.program, rt.leading_args.join(" "))
}

fn spawn_worker(rt: &PythonRuntime, script: &Path) -> Result<SympyWorker, String> {
    let mut cmd = command_for(&rt.program, &rt.leading_args);
    cmd.arg(script).arg("--worker");
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("could not start Python (`{}`): {e}", rt.program))?;
    let stdin = child.stdin.take().ok_or("worker stdin unavailable")?;
    let stdout = child.stdout.take().ok_or("worker stdout unavailable")?;
    let stderr_pipe = child.stderr.take();
    let (tx, rx) = channel::<String>();
    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            match line {
                Ok(l) => {
                    if tx.send(l).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    let stderr = Arc::new(Mutex::new(String::new()));
    if let Some(pipe) = stderr_pipe {
        let buf = stderr.clone();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(pipe);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let mut b = buf.lock().unwrap_or_else(|e| e.into_inner());
                if b.len() < 1800 {
                    b.push_str(&line);
                }
                line.clear();
            }
        });
    }
    Ok(SympyWorker { key: worker_key(rt), child, stdin, rx, stderr })
}

fn take_stderr_tail(w: &SympyWorker) -> String {
    let b = w.stderr.lock().unwrap_or_else(|e| e.into_inner());
    clip(b.trim(), 300)
}

/// Send one request to the persistent worker and wait for one reply line.
/// Transport failures (timeout, dead worker, malformed output) return Err after
/// killing the worker so the caller can fall back to a one-shot run. A normal
/// tool error (`{"ok": false, ...}`) is returned as Ok(reply).
fn worker_request(
    rt: &PythonRuntime,
    script: &Path,
    req: &Value,
    timeout: Duration,
) -> Result<Value, String> {
    let key = worker_key(rt);
    let slot = worker_slot();
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    let needs_spawn = match guard.as_ref() {
        Some(w) => w.key != key,
        None => true,
    };
    if needs_spawn {
        if let Some(old) = guard.take() {
            old.recycle();
        }
        *guard = Some(spawn_worker(rt, script)?);
    }
    let worker = guard.as_mut().expect("worker spawned");
    let mut line = serde_json::to_string(req).map_err(|e| format!("encode request: {e}"))?;
    line.push('\n');
    if let Err(e) = worker.stdin.write_all(line.as_bytes()).and_then(|_| worker.stdin.flush()) {
        let old = guard.take().expect("worker present");
        old.recycle();
        return Err(format!("could not send request to the SymPy worker: {e}"));
    }
    match worker.rx.recv_timeout(timeout) {
        Ok(reply_line) => match serde_json::from_str::<Value>(&reply_line) {
            Ok(v) => Ok(v),
            Err(_) => {
                let tail = take_stderr_tail(worker);
                let old = guard.take().expect("worker present");
                old.recycle();
                Err(if tail.is_empty() {
                    "SymPy worker returned an unexpected response".to_string()
                } else {
                    format!("SymPy worker failed: {tail}")
                })
            }
        },
        Err(RecvTimeoutError::Timeout) => {
            let old = guard.take().expect("worker present");
            old.recycle();
            Err(format!("no answer within {} s", timeout.as_secs()))
        }
        Err(RecvTimeoutError::Disconnected) => {
            let tail = take_stderr_tail(worker);
            let old = guard.take().expect("worker present");
            old.recycle();
            Err(if tail.is_empty() {
                "SymPy worker exited unexpectedly".to_string()
            } else {
                format!("SymPy worker exited: {tail}")
            })
        }
    }
}

/// Stop and clear the persistent SymPy worker (tests, or shutdown).
pub fn shutdown_worker() {
    if let Some(slot) = WORKER.get() {
        if let Some(w) = slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
            w.recycle();
        }
    }
}

fn format_reply(reply: &Value, elapsed_ms: u128) -> Result<String, String> {
    if reply.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        let msg = reply
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("SymPy could not evaluate this request.");
        return Err(msg.to_string());
    }
    let result = reply.get("result").and_then(|v| v.as_str()).unwrap_or("").trim();
    let latex = reply.get("latex").and_then(|v| v.as_str()).unwrap_or("").trim();
    let mut answer = if result.is_empty() {
        "(empty result)".to_string()
    } else {
        result.to_string()
    };
    if !latex.is_empty() && latex != answer {
        answer.push_str("\nLaTeX: ");
        answer.push_str(latex);
    }
    if elapsed_ms > 1500 {
        answer.push_str(&format!("\n(SymPy took {:.1} s)", elapsed_ms as f64 / 1000.0));
    }
    Ok(answer)
}

/// Execute the `sympy` tool call. Returns text for the model's tool message.
///
/// Prefers the warm persistent worker (milliseconds for normal expressions);
/// falls back to a one-shot Python process if the worker cannot be started or
/// dies, so a bad interpreter still yields a clear error.
pub fn execute_tool(ctx: &ToolContext, args: &Value) -> Result<String, String> {
    let req = build_request(args)?;
    let rt = runtime(&ctx.python_path)?;
    let script = ensure_script()?;
    let timeout = Duration::from_secs(ctx.sympy_timeout_s.clamp(3, 120) as u64);
    let started = Instant::now();
    match worker_request(&rt, &script, &req, timeout) {
        Ok(reply) => return format_reply(&reply, started.elapsed().as_millis()),
        Err(_worker_err) => {
            // Fall through to a one-shot run for a detailed error or a fresh
            // interpreter when the persistent worker cannot start.
        }
    }
    let payload = serde_json::to_vec(&req).map_err(|e| format!("encode request: {e}"))?;
    let mut cmd = command_for(&rt.program, &rt.leading_args);
    cmd.arg(&script);
    let child = cmd
        .spawn()
        .map_err(|e| format!("could not start Python (`{}`): {e}", rt.program))?;
    let started = Instant::now();
    let out = run_child_collect(child, Some(payload), timeout)?;
    let elapsed_ms = started.elapsed().as_millis();
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let reply: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => {
            let err = String::from_utf8_lossy(&out.stderr);
            let detail = clip(err.trim(), 300);
            return Err(if detail.is_empty() {
                format!("SymPy returned an unexpected response (exit ok: {}).", out.status_ok)
            } else {
                format!("SymPy failed: {detail}")
            });
        }
    };
    format_reply(&reply, elapsed_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_python() -> Option<String> {
        let py = std::env::var("SACCADE_TEST_PYTHON").unwrap_or_default();
        if py.trim().is_empty() {
            return None;
        }
        runtime(&py).ok().map(|_| py)
    }

    fn ctx(py: &str) -> ToolContext {
        ToolContext::new(std::env::temp_dir().join("saccade-sympy-notes")).with_python(py, 30)
    }

    #[test]
    fn rejects_code_and_bad_characters() {
        assert!(validate_expression("os.system('ls')").is_err());
        assert!(validate_expression("__import__('os')").is_err());
        assert!(validate_expression("(1).__class__").is_err());
        assert!(validate_expression("x; y").is_err());
        assert!(validate_expression("lambda: 1").is_err());
        assert!(validate_expression("open('a.txt')").is_err());
        assert!(validate_expression("eval('1+1')").is_err());
        assert!(validate_expression("").is_err());
        assert!(validate_expression("1.2.3").is_err());
        assert!(validate_expression("x . y").is_err());
    }

    #[test]
    fn accepts_math_syntax() {
        for ok in [
            "sin(x)*exp(x)",
            "x**2 + 3*x - 1",
            "x^2",
            "[[1,2],[3,4]]",
            "x + y = 3",
            "sqrt(2)/2",
            "9.8*t**2/2",
            "oo",
            "pi",
            "alpha_1 + beta_2",
            "factorial(n)",
            "abs(x - 1/2)",
        ] {
            assert!(validate_expression(ok).is_ok(), "should accept {ok}");
        }
    }

    #[test]
    fn validates_variable_names() {
        assert!(validate_name("x").is_ok());
        assert!(validate_name("x_1").is_ok());
        assert!(validate_name("theta").is_ok());
        assert!(validate_name("1x").is_err());
        assert!(validate_name("x.y").is_err());
        assert!(validate_name("import").is_err());
        assert!(validate_name("x y").is_err());
    }

    #[test]
    fn builds_requests_and_rejects_unknown_keys() {
        let req = build_request(&json!({
            "operation": "integrate",
            "expression": "x^2",
            "variable": "x",
            "lower": "0",
            "upper": "1"
        }))
        .unwrap();
        assert_eq!(req["operation"], "integrate");
        assert_eq!(req["lower"], "0");

        assert!(build_request(&json!({"operation": "integrate", "expression": "x^2", "lower": "0"})).is_err());
        assert!(build_request(&json!({"operation": "integrate", "expression": "x^2", "code": "import os"})).is_err());
        assert!(build_request(&json!({"operation": "matrix", "matrix": "[[1,2]]", "matrix_op": "nope"})).is_err());
        assert!(build_request(&json!({"operation": "solve"})).is_err());
        assert!(build_request(&json!({"operation": "differentiate", "expression": "os.system(1)"})).is_err());
        assert!(build_request(&json!({"operation": "simplify", "expression": "x"})).is_ok());
        let eq = build_request(&json!({"operation": "solve", "equations": ["x + y = 3"], "variables": ["x", "y"]})).unwrap();
        assert_eq!(eq["variables"][1], "y");
    }

    #[test]
    fn runs_sympy_when_test_interpreter_is_available() {
        let Some(py) = test_python() else {
            eprintln!("skipping live SymPy tests: set SACCADE_TEST_PYTHON to a Python that has sympy");
            return;
        };
        let c = ctx(&py);

        let out = execute_tool(&c, &json!({"operation": "differentiate", "expression": "x^3 + sin(x)", "variable": "x"})).unwrap();
        assert!(out.starts_with("3*x**2 + cos(x)"), "got {out}");

        let out = execute_tool(&c, &json!({"operation": "integrate", "expression": "2*x", "variable": "x"})).unwrap();
        assert!(out.starts_with("x**2"), "got {out}");

        let out = execute_tool(&c, &json!({"operation": "integrate", "expression": "cos(x)", "variable": "x", "lower": "0", "upper": "pi/2"})).unwrap();
        assert!(out.starts_with('1'), "got {out}");

        let out = execute_tool(&c, &json!({"operation": "solve", "expression": "x**2 - 4 = 0", "variable": "x"})).unwrap();
        assert!(out.contains("x = 2") && out.contains("x = -2"), "got {out}");

        let out = execute_tool(&c, &json!({"operation": "solve", "equations": ["x + y = 4", "x - y = 2"], "variables": ["x", "y"]})).unwrap();
        assert!(out.contains("x = 3") && out.contains("y = 1"), "got {out}");

        let out = execute_tool(&c, &json!({"operation": "matrix", "matrix": "[[1,2],[3,4]]", "matrix_op": "det"})).unwrap();
        assert!(out.starts_with("-2"), "got {out}");

        let out = execute_tool(&c, &json!({"operation": "matrix", "matrix": "[[2,1],[1,3]]", "matrix_op": "inverse"})).unwrap();
        assert!(out.contains("2/5") && out.contains("-1/5"), "got {out}");

        let out = execute_tool(&c, &json!({"operation": "limit", "expression": "sin(x)/x", "variable": "x", "point": "0"})).unwrap();
        assert!(out.starts_with('1'), "got {out}");

        let out = execute_tool(&c, &json!({"operation": "series", "expression": "exp(x)", "variable": "x", "point": "0", "order": 3})).unwrap();
        assert!(out.contains("O(x**3)"), "got {out}");

        let err = execute_tool(&c, &json!({"operation": "differentiate", "expression": "not a known function(x)", "variable": "x"}));
        // SymPy turns unknown names into symbols/functions rather than failing; a real error case:
        let err2 = execute_tool(&c, &json!({"operation": "simplify", "expression": "((("})).unwrap_err();
        assert!(!err2.is_empty());
        let _ = err;
    }
}
