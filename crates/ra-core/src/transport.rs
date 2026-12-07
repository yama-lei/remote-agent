//! Pluggable transports connecting `ra` to a `LocalExecutor`:
//! - `LocalTransport`  in-process (`local`)
//! - `WsTransport`     WebSocket (`ra://`, `ws://`, `wss://`, `http://`, `https://`)
//! - `StdioTransport`  multiplexed NDJSON over any child stdio (`ssh://`, `--via`, `ra node --stdio`)
//! - `HcTransport`     optional compatibility layer for `hc` machines (`hc://` or legacy names)

use std::collections::HashMap;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tungstenite::client::IntoClientRequest;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

use crate::executor::LocalExecutor;
use crate::hc::{self, Machine};
use crate::machines::{self, Spec};
use crate::remote::shell_path;
use crate::sync::{parse_listing, INSTRUCTION_FILES, SYNC_SCRIPT};
use crate::{agents, sh_join, sh_quote, sv};

const HC_TIMEOUT: u64 = 660;
const MAX_ARG: usize = 100_000;
const MAX_IMAGE_B64: usize = 5_000_000;
const MAX_SYNC_ARCHIVE_B64: usize = 30_000_000;
const WS_PING_INTERVAL: Duration = Duration::from_secs(25);

/// Bidirectional RPC channel to an executor on a target machine.
pub trait Transport: Send + Sync {
    fn call(&self, method: &str, params: Value, timeout_secs: u64) -> Result<Value, String>;
    fn kind(&self) -> &'static str;
}

// ------------------------------------------------------------ LocalTransport

/// In-process transport backed directly by `LocalExecutor` (zero IPC, zero `hc`).
pub struct LocalTransport {
    exec: Arc<LocalExecutor>,
}

impl LocalTransport {
    pub fn new(exec: Arc<LocalExecutor>) -> Self {
        Self { exec }
    }
}

impl Transport for LocalTransport {
    fn call(&self, method: &str, params: Value, _timeout_secs: u64) -> Result<Value, String> {
        self.exec.dispatch(method, &params)
    }

    fn kind(&self) -> &'static str {
        "local"
    }
}

// ------------------------------------------------------------ StdioTransport

type PendingMap = Arc<Mutex<HashMap<u64, mpsc::Sender<Result<Value, String>>>>>;

/// Multiplexed NDJSON client over a child process's stdin/stdout (`wire.rs`).
pub struct StdioTransport {
    kind: &'static str,
    next_id: AtomicU64,
    stdin: Mutex<Option<ChildStdin>>,
    pending: PendingMap,
    child: Mutex<Child>,
}

impl StdioTransport {
    pub fn spawn(kind: &'static str, program: &str, args: &[String]) -> Result<Self, String> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot start {kind} transport `{program}`: {e}"))?;
        let stdin = child.stdin.take().ok_or("transport stdin unavailable")?;
        let stdout = child.stdout.take().ok_or("transport stdout unavailable")?;
        let stderr = child.stderr.take().ok_or("transport stderr unavailable")?;
        let stderr_tail = Arc::new(Mutex::new(String::new()));
        let err_buf = stderr_tail.clone();
        std::thread::spawn(move || {
            let mut r = stderr;
            let mut buf = [0u8; 2048];
            while let Ok(n) = r.read(&mut buf) {
                if n == 0 { break; }
                let s = String::from_utf8_lossy(&buf[..n]);
                let mut g = err_buf.lock().unwrap();
                g.push_str(&s);
                if g.len() > 4096 {
                    let cut = g.len() - 4096;
                    let start = g.ceil_char_boundary(cut);
                    g.drain(..start);
                }
            }
        });

        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let reader_pending = pending.clone();
        let reader_err = stderr_tail;

        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else { continue };
                if msg.get("type").and_then(Value::as_str) != Some("res") {
                    continue;
                }
                let Some(id) = msg.get("id").and_then(Value::as_u64) else { continue };
                let outcome = if msg.get("ok").and_then(Value::as_bool) == Some(true) {
                    Ok(msg.get("result").cloned().unwrap_or(Value::Null))
                } else {
                    Err(msg.get("error").and_then(Value::as_str).unwrap_or("remote error").to_string())
                };
                if let Some(tx) = reader_pending.lock().unwrap().remove(&id) {
                    let _ = tx.send(outcome);
                }
            }
            // Brief pause so stderr reader drains exit diagnostics if any.
            std::thread::sleep(Duration::from_millis(20));
            let err_note = reader_err.lock().unwrap().trim().to_string();
            let reason = if err_note.is_empty() {
                "transport closed".to_string()
            } else {
                format!("transport closed: {err_note}")
            };
            let mut map = reader_pending.lock().unwrap();
            for (_, tx) in map.drain() {
                let _ = tx.send(Err(reason.clone()));
            }
        });

        Ok(Self {
            kind,
            next_id: AtomicU64::new(1),
            stdin: Mutex::new(Some(stdin)),
            pending,
            child: Mutex::new(child),
        })
    }
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        *self.stdin.lock().unwrap() = None;
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Transport for StdioTransport {
    fn call(&self, method: &str, params: Value, timeout_secs: u64) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req = crate::wire::encode_req(id, method, params);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, tx);

        {
            let mut guard = self.stdin.lock().unwrap();
            let Some(stdin) = guard.as_mut() else {
                self.pending.lock().unwrap().remove(&id);
                return Err("transport stdin closed".into());
            };
            if let Err(e) = writeln!(stdin, "{req}").and_then(|_| stdin.flush()) {
                self.pending.lock().unwrap().remove(&id);
                return Err(format!("transport write failed: {e}"));
            }
        }

        let wait = Duration::from_secs(timeout_secs.max(1));
        match rx.recv_timeout(wait) {
            Ok(res) => res,
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                Err(format!("transport timed out after {}s", timeout_secs.max(1)))
            }
        }
    }

    fn kind(&self) -> &'static str {
        self.kind
    }
}

// --------------------------------------------------------------- WsTransport

struct WsCall {
    id: u64,
    frame: String,
    reply: mpsc::Sender<Result<Value, String>>,
}

fn set_ws_timeout(stream: &mut MaybeTlsStream<TcpStream>, dur: Option<Duration>) {
    match stream {
        MaybeTlsStream::Plain(tcp) => {
            let _ = tcp.set_read_timeout(dur);
            let _ = tcp.set_nodelay(true);
        }
        MaybeTlsStream::Rustls(tls) => {
            let _ = tls.get_ref().set_read_timeout(dur);
            let _ = tls.get_ref().set_nodelay(true);
        }
        _ => {}
    }
}

fn dial_ws(url: &str, token: Option<&str>) -> Result<WebSocket<MaybeTlsStream<TcpStream>>, String> {
    let mut req = url.into_client_request()
        .map_err(|e| format!("invalid websocket URL {url:?}: {e}"))?;
    if let Some(tok) = token.filter(|t| !t.is_empty()) {
        let val = format!("Bearer {tok}").parse()
            .map_err(|e| format!("invalid auth token header: {e}"))?;
        req.headers_mut().insert("Authorization", val);
    }
    let (mut ws, _resp) = tungstenite::connect(req).map_err(|e| match e {
        tungstenite::Error::Http(resp) if resp.status().as_u16() == 401 => {
            format!("unauthorized connecting to {url} (check token)")
        }
        tungstenite::Error::Http(resp) => {
            format!("host {url} rejected websocket upgrade: HTTP {}", resp.status())
        }
        other => format!("cannot connect to {url}: {other}"),
    })?;
    set_ws_timeout(ws.get_mut(), Some(Duration::from_millis(5)));
    Ok(ws)
}

/// Persistent multiplexed WebSocket client talking `wire.rs` to `ra host /ws`.
/// Transparently reconnects if the underlying socket drops between calls.
pub struct WsTransport {
    next_id: AtomicU64,
    tx: mpsc::Sender<WsCall>,
}

impl WsTransport {
    pub fn connect(url: &str, token: Option<&str>) -> Result<Self, String> {
        let initial = dial_ws(url, token)?;
        let (tx, rx) = mpsc::channel::<WsCall>();
        let url_owned = url.to_string();
        let tok_owned = token.map(str::to_string);

        std::thread::spawn(move || {
            let mut ws_opt = Some(initial);
            let mut pending: HashMap<u64, mpsc::Sender<Result<Value, String>>> = HashMap::new();
            let mut last_ping = Instant::now();

            let fail_all = |map: &mut HashMap<u64, mpsc::Sender<Result<Value, String>>>, msg: &str| {
                for (_, reply) in map.drain() {
                    let _ = reply.send(Err(msg.to_string()));
                }
            };

            loop {
                // If disconnected, block waiting for the next request before reconnecting.
                if ws_opt.is_none() {
                    let Ok(first) = rx.recv() else { break };
                    match dial_ws(&url_owned, tok_owned.as_deref()) {
                        Ok(mut ws) => {
                            last_ping = Instant::now();
                            if ws.send(Message::Text(first.frame)).is_err() {
                                let _ = first.reply.send(Err("websocket send failed after reconnect".into()));
                                continue;
                            }
                            pending.insert(first.id, first.reply);
                            ws_opt = Some(ws);
                        }
                        Err(e) => {
                            let _ = first.reply.send(Err(e));
                            continue;
                        }
                    }
                }

                // Drain outbound requests.
                loop {
                    match rx.try_recv() {
                        Ok(call) => {
                            if let Some(ws) = ws_opt.as_mut() {
                                if ws.send(Message::Text(call.frame)).is_err() {
                                    let _ = call.reply.send(Err("websocket send failed".into()));
                                    fail_all(&mut pending, "websocket connection lost");
                                    ws_opt = None;
                                    break;
                                }
                                pending.insert(call.id, call.reply);
                            }
                        }
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => {
                            if let Some(mut ws) = ws_opt.take() {
                                let _ = ws.close(None);
                            }
                            return;
                        }
                    }
                }

                let Some(ws) = ws_opt.as_mut() else { continue };

                if last_ping.elapsed() >= WS_PING_INTERVAL {
                    last_ping = Instant::now();
                    if ws.send(Message::Ping(Vec::new())).is_err() {
                        fail_all(&mut pending, "websocket connection lost");
                        ws_opt = None;
                        continue;
                    }
                }

                match ws.read() {
                    Ok(Message::Text(txt)) => {
                        let Ok(msg) = serde_json::from_str::<Value>(txt.trim()) else { continue };
                        if msg.get("type").and_then(Value::as_str) != Some("res") {
                            continue;
                        }
                        let Some(id) = msg.get("id").and_then(Value::as_u64) else { continue };
                        let outcome = if msg.get("ok").and_then(Value::as_bool) == Some(true) {
                            Ok(msg.get("result").cloned().unwrap_or(Value::Null))
                        } else {
                            Err(msg.get("error").and_then(Value::as_str).unwrap_or("remote error").to_string())
                        };
                        if let Some(reply) = pending.remove(&id) {
                            let _ = reply.send(outcome);
                        }
                    }
                    Ok(Message::Ping(p)) => {
                        let _ = ws.send(Message::Pong(p));
                    }
                    Ok(Message::Close(_)) => {
                        fail_all(&mut pending, "websocket closed by host");
                        ws_opt = None;
                    }
                    Ok(_) => {}
                    Err(tungstenite::Error::Io(e))
                        if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                    Err(e) => {
                        fail_all(&mut pending, &format!("websocket error: {e}"));
                        ws_opt = None;
                    }
                }
            }
        });

        Ok(Self { next_id: AtomicU64::new(1), tx })
    }
}

impl Transport for WsTransport {
    fn call(&self, method: &str, params: Value, timeout_secs: u64) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let frame = crate::wire::encode_req(id, method, params).to_string();
        let (tx, rx) = mpsc::channel();
        self.tx.send(WsCall { id, frame, reply: tx })
            .map_err(|_| "websocket transport stopped".to_string())?;
        rx.recv_timeout(Duration::from_secs(timeout_secs.max(1)))
            .map_err(|_| format!("websocket request timed out after {}s", timeout_secs.max(1)))?
    }

    fn kind(&self) -> &'static str {
        "host"
    }
}

// -------------------------------------------------------------- SshTransport

fn has_mux_flag(args: &[String]) -> bool {
    for a in args {
        if a == "--" { break; }
        if a == "-M" || a == "-S" || a.starts_with("-S") { return true; }
        let lower = a.to_ascii_lowercase();
        if lower.contains("controlmaster") || lower.contains("controlpath") { return true; }
    }
    false
}

/// Spawn `ssh -T <target> ... ra node --stdio` over `StdioTransport`.
pub fn spawn_ssh(target: &str, port: Option<u16>, ra_bin: Option<&str>) -> Result<StdioTransport, String> {
    let base = match std::env::var("RA_SSH").ok().filter(|s| !s.trim().is_empty()) {
        Some(custom) => machines::split_cmd(&custom),
        None => vec!["ssh".into()],
    };
    let (prog, extra) = base.split_first().ok_or("RA_SSH is empty")?;
    let mut args: Vec<String> = extra.to_vec();
    let is_ssh = prog.rsplit(['/', '\\']).next()
        .is_some_and(|b| b.eq_ignore_ascii_case("ssh") || b.eq_ignore_ascii_case("ssh.exe"));
    if is_ssh {
        #[cfg(unix)]
        if !has_mux_flag(&args) {
            let sock = std::env::temp_dir().join("ra-ssh-%C");
            args.extend(sv![
                "-o", "ControlMaster=auto",
                "-o", format!("ControlPath={}", sock.display()),
                "-o", "ControlPersist=10m",
            ]);
        }
        args.extend(sv!["-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=3", "-T"]);
    }
    if let Some(p) = port {
        args.extend(sv!["-p", p]);
    }
    args.push(target.to_string());
    let bin = ra_bin.unwrap_or("ra");
    args.push(format!("PATH=\"$PATH:$HOME/.local/bin:$HOME/.cargo/bin\" exec {} node --stdio", sh_quote(bin)));
    StdioTransport::spawn("ssh", prog, &args)
}

/// Spawn a custom `--via` stdio transport.
pub fn spawn_via(command: &[String]) -> Result<StdioTransport, String> {
    let (prog, rest) = command.split_first().ok_or("--via command is empty")?;
    StdioTransport::spawn("via", prog, rest)
}

// -------------------------------------------------------- ReverseTcpTransport

/// Loopback NDJSON transport used by `ra mcp --reverse <host:port>` inside a
/// remote Brain session to tunnel tool calls back to the user's Hand over WS.
pub struct ReverseTcpTransport {
    next_id: AtomicU64,
    writer: Mutex<TcpStream>,
    pending: PendingMap,
}

impl ReverseTcpTransport {
    pub fn connect(addr: &str, token: &str) -> Result<Self, String> {
        let mut stream = TcpStream::connect(addr)
            .map_err(|e| format!("cannot connect to reverse bridge {addr}: {e}"))?;
        let _ = stream.set_nodelay(true);
        let auth = json!({ "type": "auth", "token": token });
        writeln!(stream, "{auth}").and_then(|_| stream.flush())
            .map_err(|e| format!("reverse bridge auth failed: {e}"))?;
        let reader_stream = stream.try_clone()
            .map_err(|e| format!("reverse bridge clone failed: {e}"))?;
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let reader_pending = pending.clone();

        std::thread::spawn(move || {
            let reader = BufReader::new(reader_stream);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                let trimmed = line.trim();
                if trimmed.is_empty() { continue; }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else { continue };
                if msg.get("type").and_then(Value::as_str) != Some("res") { continue; }
                let Some(id) = msg.get("id").and_then(Value::as_u64) else { continue };
                let outcome = if msg.get("ok").and_then(Value::as_bool) == Some(true) {
                    Ok(msg.get("result").cloned().unwrap_or(Value::Null))
                } else {
                    Err(msg.get("error").and_then(Value::as_str).unwrap_or("reverse tool error").to_string())
                };
                if let Some(tx) = reader_pending.lock().unwrap().remove(&id) {
                    let _ = tx.send(outcome);
                }
            }
            let mut map = reader_pending.lock().unwrap();
            for (_, tx) in map.drain() {
                let _ = tx.send(Err("reverse bridge disconnected".into()));
            }
        });

        Ok(Self {
            next_id: AtomicU64::new(1),
            writer: Mutex::new(stream),
            pending,
        })
    }
}

impl Transport for ReverseTcpTransport {
    fn call(&self, method: &str, params: Value, timeout_secs: u64) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req = crate::wire::encode_req(id, method, params);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, tx);
        {
            let mut w = self.writer.lock().unwrap();
            if let Err(e) = writeln!(w, "{req}").and_then(|_| w.flush()) {
                self.pending.lock().unwrap().remove(&id);
                return Err(format!("reverse bridge write failed: {e}"));
            }
        }
        rx.recv_timeout(Duration::from_secs(timeout_secs.max(1)))
            .map_err(|_| format!("reverse tool call timed out after {}s", timeout_secs.max(1)))?
    }

    fn kind(&self) -> &'static str {
        "reverse"
    }
}

// --------------------------------------------------------------- HcTransport

/// Optional compatibility transport targeting a machine managed by `hc`.
pub struct HcTransport {
    machine: String,
    home: Mutex<Option<String>>,
}

impl HcTransport {
    pub fn new(machine: impl Into<String>) -> Self {
        Self { machine: machine.into(), home: Mutex::new(None) }
    }

    fn flags(&self, cwd: Option<&str>) -> Vec<String> {
        let mut out = hc::on(&self.machine);
        if let Some(cwd) = cwd.filter(|c| !c.is_empty()) {
            out.extend(sv!["--cwd", cwd]);
        }
        out
    }

    fn expand_tilde(&self, path: &str) -> Result<String, String> {
        if !(path == "~" || path.starts_with("~/")) {
            return Ok(path.to_string());
        }
        let known = self.home.lock().unwrap().clone();
        let home = match known {
            Some(h) => h,
            None => {
                let mut args = sv!["exec", "--json"];
                args.extend(hc::on(&self.machine));
                args.extend(sv!["--", "sh", "-c", "printf %s \"$HOME\""]);
                let h = hc::b64(&hc::json(&args, None, HC_TIMEOUT)?, "stdout");
                *self.home.lock().unwrap() = Some(h.clone());
                h
            }
        };
        Ok(format!("{home}{}", &path[1..]))
    }

    fn remote_sh(&self, script: &str, cwd: Option<&str>, timeout: u64, login: bool) -> Result<Value, String> {
        let mut args = sv!["exec", "--json"];
        args.extend(self.flags(cwd));
        args.extend(sv!["--timeout", timeout, "--", "bash", if login { "-lc" } else { "-c" }, script]);
        hc::json(&args, None, timeout + 30)
    }

    fn resolve_dir(&self, path: &str) -> Result<Value, String> {
        let script = format!("cd -- {} && pwd -P", shell_path(path));
        let r = self.remote_sh(&script, None, 30, true)
            .map_err(|e| format!("{}: {e}", self.machine))?;
        let out = hc::b64(&r, "stdout");
        let last = out.trim().lines().last().unwrap_or("").to_string();
        if hc::code(&r) != 0 || !last.starts_with('/') {
            return Err(format!("{}: no directory {}", self.machine, if path.is_empty() { "~" } else { path }));
        }
        Ok(json!({ "path": last }))
    }

    fn list_dirs(&self, path: &str) -> Result<Value, String> {
        let shown = if path.is_empty() { "~" } else { path };
        let script = format!(
            "cd -- {} 2>/dev/null || exit 3; pwd -P; shopt -s nullglob dotglob; n=0; \
             for d in */; do d=${{d%/}}; \
             if [ -e \"$d/.git\" ]; then echo \"g $d\"; else echo \"d $d\"; fi; \
             n=$((n+1)); [ $n -ge 3000 ] && break; done; true",
            shell_path(path));
        let r = self.remote_sh(&script, None, 20, false)?;
        if hc::code(&r) == 3 {
            return Err(format!("no directory {shown}"));
        }
        let out = hc::b64(&r, "stdout");
        let mut lines = out.split('\n');
        let root = lines.next().unwrap_or("");
        if hc::code(&r) != 0 || !root.starts_with('/') {
            return Err(format!("cannot list {shown}"));
        }
        let mut dirs: Vec<(String, bool)> = lines
            .filter(|l| l.starts_with("d ") || l.starts_with("g "))
            .map(|l| (l[2..].to_string(), l.starts_with('g')))
            .collect();
        dirs.sort_by_key(|(name, _)| (name.starts_with('.'), name.to_lowercase()));
        Ok(json!({
            "path": root,
            "dirs": dirs.iter().map(|(name, git)| json!({ "name": name, "git": git })).collect::<Vec<_>>(),
        }))
    }

    fn exec(&self, params: &Value) -> Result<Value, String> {
        let command = params.get("command").and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("command is required")?;
        let cwd = params.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty());
        let timeout = params.get("timeout").and_then(Value::as_u64).unwrap_or(120).clamp(1, 600);
        let login = params.get("login").and_then(Value::as_bool).unwrap_or(true);
        self.remote_sh(command, cwd, timeout, login)
    }

    fn bg_start(&self, params: &Value) -> Result<Value, String> {
        let command = params.get("command").and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("command is required")?;
        let cwd = params.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty());
        let name = params.get("name").and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("name is required")?;
        let mut args = sv!["run", "--json"];
        args.extend(self.flags(cwd));
        args.extend(sv!["--bg", "--name", name, "--outlive-parent", "--no-notify", "--label", "ra=bg",
                        "--", "bash", "-lc", command]);
        let r = hc::json(&args, None, HC_TIMEOUT)?;
        let addr = r.get("address").and_then(Value::as_str).unwrap_or(name);
        Ok(json!({ "id": addr, "name": name }))
    }

    fn bg_op(&self, params: &Value) -> Result<Value, String> {
        let mut tid = params.get("id").and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("id is required")?.to_string();
        if !tid.contains('/') && self.machine != "local" {
            tid = format!("{}/{tid}", self.machine);
        }
        let call_hc = |args: Vec<String>, timeout: u64| hc::json(&args, None, timeout);
        let mut notes = vec![];
        if let Some(input) = params.get("input").filter(|v| !v.is_null()) {
            let input = input.as_str().map(str::to_string).unwrap_or_else(|| input.to_string());
            call_hc(sv!["send", "--json", tid, input], HC_TIMEOUT)?;
            notes.push("input sent".to_string());
        }
        if params.get("kill").and_then(Value::as_bool).unwrap_or(false) {
            call_hc(sv!["kill", "--json", tid], HC_TIMEOUT)?;
            notes.push("killed".into());
        }
        let wait = params.get("wait").and_then(Value::as_u64).unwrap_or(0).min(600);
        if wait > 0 {
            let w = call_hc(sv!["wait", "--json", "--timeout", wait, tid], wait + 30)?;
            if w.get("reason").and_then(Value::as_str) == Some("timeout") {
                notes.push(format!("still running after waiting {wait}s"));
            }
        }
        let info = call_hc(sv!["get", "--json", tid], HC_TIMEOUT)?;
        let finished = info.get("state").and_then(Value::as_str) == Some("finished");
        let state = info.get("state").and_then(Value::as_str).unwrap_or("?");
        let exit_code = info.get("exit_code").cloned().unwrap_or(Value::Null);
        let signal = info.get("signal").filter(|s| !s.is_null())
            .map(|s| s.to_string().trim_matches('"').to_string());
        let lines = params.get("lines").and_then(Value::as_u64).unwrap_or(100).clamp(0, 5000);
        let r = call_hc(sv!["read", "--json", "--lines", lines, tid], HC_TIMEOUT)?;
        let text = r.get("text").and_then(Value::as_str).unwrap_or("").to_string();
        let mut removed = false;
        if params.get("remove").and_then(Value::as_bool).unwrap_or(false) && finished {
            call_hc(sv!["rm", "--json", tid], HC_TIMEOUT)?;
            removed = true;
            notes.push("removed".into());
        }
        Ok(json!({
            "id": tid,
            "state": state,
            "exit_code": exit_code,
            "signal": signal,
            "text": text,
            "removed": removed,
            "notes": notes,
        }))
    }

    fn file_read(&self, params: &Value) -> Result<Value, String> {
        let raw_path = params.get("path").and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("path is required")?;
        let cwd = params.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty());
        let path = self.expand_tilde(raw_path)?;
        if params.get("raw").and_then(Value::as_bool).unwrap_or(false) {
            let mut args = sv!["exec", "--json"];
            args.extend(self.flags(cwd));
            args.extend(sv!["--", "cat", path]);
            let r = hc::json(&args, None, HC_TIMEOUT)?;
            if hc::code(&r) != 0 {
                let err = hc::b64(&r, "stderr");
                return Err(if err.trim().is_empty() { format!("cannot read {path}") } else { err.trim().into() });
            }
            let data = r.get("stdout").and_then(Value::as_str).unwrap_or("");
            if r.get("truncated").and_then(Value::as_bool).unwrap_or(false) || data.len() > MAX_IMAGE_B64 {
                return Err(format!("{path} is too large to return as an image"));
            }
            return Ok(json!({ "path": path, "data": data }));
        }
        let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(1).max(1);
        let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(2000).max(1);
        let mut args = sv!["file", "read", "--json"];
        args.extend(self.flags(cwd));
        args.extend(sv!["--offset", offset, "--limit", limit, path]);
        hc::json(&args, None, HC_TIMEOUT)
    }

    fn file_write(&self, params: &Value) -> Result<Value, String> {
        let raw_path = params.get("path").and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("path is required")?;
        let content = params.get("content").and_then(Value::as_str)
            .ok_or("content is required")?;
        let cwd = params.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty());
        let path = self.expand_tilde(raw_path)?;
        let mut args = sv!["file", "write", "--json"];
        args.extend(self.flags(cwd));
        args.push(path);
        hc::json(&args, Some(content.as_bytes()), HC_TIMEOUT)
    }

    fn file_edit(&self, params: &Value) -> Result<Value, String> {
        let raw_path = params.get("path").and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("path is required")?;
        let old = params.get("old_string").and_then(Value::as_str)
            .ok_or("old_string is required")?;
        let new = params.get("new_string").and_then(Value::as_str)
            .ok_or("new_string is required")?;
        let replace_all = params.get("replace_all").and_then(Value::as_bool).unwrap_or(false);
        let cwd = params.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty());
        let path = self.expand_tilde(raw_path)?;

        let file = |verb: &str| {
            let mut args = sv!["file", verb, "--json"];
            args.extend(self.flags(cwd));
            args
        };
        let mut count = 1usize;
        if replace_all || old.len() > MAX_ARG || new.len() > MAX_ARG {
            let mut args = file("read");
            args.push(path.clone());
            let r = hc::json(&args, None, HC_TIMEOUT)?;
            let body = r.get("text").and_then(Value::as_str).unwrap_or("");
            count = body.matches(old).count();
            if count == 0 {
                return Err("the old text is not in the file (read it again: exact text)".into());
            }
            if count > 1 && !replace_all {
                return Err(format!("the old text is in the file {count} times (add lines around it)"));
            }
            let mut args = file("write");
            args.push(path.clone());
            hc::json(&args, Some(body.replace(old, new).as_bytes()), HC_TIMEOUT)?;
        } else {
            let mut args = file("edit");
            args.extend(sv![format!("--old={old}"), format!("--new={new}"), path]);
            hc::json(&args, None, HC_TIMEOUT)?;
        }
        Ok(json!({ "path": path, "count": count }))
    }

    fn grep(&self, params: &Value) -> Result<Value, String> {
        let pattern = params.get("pattern").and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("pattern is required")?;
        let raw_path = params.get("path").and_then(Value::as_str).unwrap_or(".");
        let path = self.expand_tilde(raw_path)?;
        let cwd = params.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty());
        let mode = params.get("output_mode").and_then(Value::as_str).unwrap_or("files_with_matches");
        let limit = params.get("head_limit").and_then(Value::as_u64).unwrap_or(200).clamp(1, 2000) as usize;

        let mut rg = sv!["rg", "--color", "never", "--no-messages"];
        let mut gr = sv!["grep", "-rIEs", "--exclude-dir=.git", "--exclude-dir=node_modules"];
        if params.get("ignore_case").and_then(Value::as_bool).unwrap_or(false) {
            rg.push("-i".into());
            gr.push("-i".into());
        }
        if params.get("multiline").and_then(Value::as_bool).unwrap_or(false) {
            rg.extend(sv!["-U", "--multiline-dotall"]);
        }
        if let Some(glob) = params.get("glob").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            rg.extend(sv!["--glob", glob]);
            gr.push(format!("--include={glob}"));
        }
        if let Some(kind) = params.get("type").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            rg.extend(sv!["--type", kind]);
        }
        match mode {
            "files_with_matches" => {
                rg.extend(sv!["-l", "--sortr", "modified"]);
                gr.push("-l".into());
            }
            "count" => {
                rg.push("-c".into());
                gr.push("-c".into());
            }
            _ => {
                rg.extend(sv!["--no-heading", "-n"]);
                gr.push("-n".into());
                if let Some(ctx) = params.get("context").and_then(Value::as_u64) {
                    rg.extend(sv!["-C", ctx]);
                    gr.extend(sv!["-C", ctx]);
                }
            }
        }
        rg.extend(sv!["-e", pattern, "--", path]);
        gr.extend(sv!["-e", pattern, "--", path]);
        let script = format!("if command -v rg >/dev/null 2>&1; then {}; else {}; fi 2>&1 | head -n {}",
                             sh_join(&rg), sh_join(&gr), limit + 1);
        let r = self.remote_sh(&script, cwd, 120, true)?;
        let out = hc::b64(&r, "stdout");
        let mut lines: Vec<String> = out.trim_end_matches('\n').split('\n').map(str::to_string).collect();
        if mode != "content" {
            lines.retain(|l| !l.is_empty());
        }
        if mode == "count" {
            lines.retain(|l| !l.ends_with(":0"));
        }
        let truncated = lines.len() > limit;
        if truncated {
            lines.truncate(limit);
        }
        if lines.len() == 1 && lines[0].is_empty() {
            lines.clear();
        }
        Ok(json!({ "lines": lines, "truncated": truncated }))
    }

    fn glob(&self, params: &Value) -> Result<Value, String> {
        let pattern = params.get("pattern").and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("pattern is required")?;
        let raw_path = params.get("path").and_then(Value::as_str).unwrap_or(".");
        let path = self.expand_tilde(raw_path)?;
        let cwd = params.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty());
        let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(200).clamp(1, 2000) as usize;

        let find_pat = format!("./{}", pattern.replace("**/", "").trim_start_matches('/'));
        let script = format!(
            "cd {} || exit 2; if command -v rg >/dev/null 2>&1; then \
             rg --files --hidden --glob '!.git' --glob {} --sortr modified; \
             else find . -name .git -prune -o -type f -path {} -print | sed 's|^\\./||'; fi \
             2>/dev/null | head -n {}",
            sh_quote(&path), sh_quote(pattern), sh_quote(&find_pat), limit + 1);
        let r = self.remote_sh(&script, cwd, 120, true)?;
        let out = hc::b64(&r, "stdout");
        if hc::code(&r) == 2 {
            return Err(if out.trim().is_empty() { format!("cannot enter {path}") } else { out.trim().into() });
        }
        let mut files: Vec<String> = out.split('\n').filter(|l| !l.is_empty()).map(str::to_string).collect();
        let truncated = files.len() > limit;
        if truncated {
            files.truncate(limit);
        }
        Ok(json!({ "files": files, "truncated": truncated }))
    }

    fn sync_pack(&self, params: &Value) -> Result<Value, String> {
        let cwd = params.get("cwd").and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("cwd is required")?;
        let (pack, instructions) = std::thread::scope(|s| {
            let p = s.spawn(|| self.remote_sh(SYNC_SCRIPT, Some(cwd), 60, false));
            let reads: Vec<_> = INSTRUCTION_FILES.iter().map(|rel| s.spawn(move || {
                let mut args = sv!["file", "read", "--json"];
                args.extend(self.flags(Some(cwd)));
                args.push((*rel).into());
                hc::json(&args, None, 90).ok()?.get("text")?.as_str().map(str::to_string)
            })).collect();
            let texts: Vec<Option<String>> = reads.into_iter().map(|h| h.join().unwrap_or(None)).collect();
            (p.join().unwrap_or_else(|_| Err("sync failed".into())), texts)
        });
        let r = pack?;
        let data = r.get("stdout").and_then(Value::as_str).unwrap_or("");
        if r.get("truncated").and_then(Value::as_bool).unwrap_or(false) || data.len() > MAX_SYNC_ARCHIVE_B64 {
            return Err("the project's skills, commands and agents are too large to copy".into());
        }
        let listing = parse_listing(&hc::b64(&r, "stderr"));
        Ok(json!({
            "archive": data,
            "listing": listing,
            "instructions": instructions,
        }))
    }
}

impl Transport for HcTransport {
    fn call(&self, method: &str, params: Value, _timeout_secs: u64) -> Result<Value, String> {
        match method {
            "ping" => Ok(json!({ "transport": "hc", "machine": self.machine })),
            "resolve_dir" => self.resolve_dir(params.get("path").and_then(Value::as_str).unwrap_or("~")),
            "list_dirs" => self.list_dirs(params.get("path").and_then(Value::as_str).unwrap_or("~")),
            "exec" => self.exec(&params),
            "bg_start" => self.bg_start(&params),
            "bg_op" => self.bg_op(&params),
            "file_read" => self.file_read(&params),
            "file_write" => self.file_write(&params),
            "file_edit" => self.file_edit(&params),
            "grep" => self.grep(&params),
            "glob" => self.glob(&params),
            "sync_pack" => self.sync_pack(&params),
            other => Err(format!("unknown method: {other}")),
        }
    }

    fn kind(&self) -> &'static str {
        "hc"
    }
}

// -------------------------------------------------------------------- Router

pub fn from_spec(spec: &Spec) -> Result<Arc<dyn Transport>, String> {
    match spec {
        Spec::Host { url, token, .. } => Ok(Arc::new(WsTransport::connect(url, token.as_deref())?)),
        Spec::Ssh { target, port, ra_bin } => Ok(Arc::new(spawn_ssh(target, *port, ra_bin.as_deref())?)),
        Spec::Hc { machine } => Ok(Arc::new(HcTransport::new(machine))),
        Spec::Via { command } => Ok(Arc::new(spawn_via(command)?)),
    }
}

/// Routes machine names (`"local"`, URIs, saved `machines.json` entries, or
/// legacy `hc` machine names) to a cached `Transport`.
pub struct Router {
    local: Arc<LocalTransport>,
    remotes: Mutex<HashMap<String, Arc<dyn Transport>>>,
}

impl Default for Router {
    fn default() -> Self {
        Self::new()
    }
}

impl Router {
    pub fn new() -> Self {
        Self {
            local: Arc::new(LocalTransport::new(Arc::new(LocalExecutor::new()))),
            remotes: Mutex::new(HashMap::new()),
        }
    }

    pub fn with_local(exec: Arc<LocalExecutor>) -> Self {
        Self {
            local: Arc::new(LocalTransport::new(exec)),
            remotes: Mutex::new(HashMap::new()),
        }
    }

    /// Register a custom transport under a machine name.
    pub fn register(&self, name: impl Into<String>, transport: Arc<dyn Transport>) {
        self.remotes.lock().unwrap().insert(name.into(), transport);
    }

    pub fn transport(&self, machine: &str) -> Result<Arc<dyn Transport>, String> {
        let key = if machine.is_empty() { "local" } else { machine };
        if let Some(existing) = self.remotes.lock().unwrap().get(key).cloned() {
            return Ok(existing);
        }
        if is_local(key) {
            return Ok(self.local.clone());
        }
        let created: Arc<dyn Transport> = if machines::is_uri(key) {
            let (_, spec) = machines::parse_uri(key)?;
            from_spec(&spec)?
        } else if let Some(entry) = machines::get(key) {
            from_spec(&entry.spec)?
        } else {
            Arc::new(HcTransport::new(key))
        };
        let mut map = self.remotes.lock().unwrap();
        Ok(map.entry(key.to_string()).or_insert(created).clone())
    }

    pub fn call(&self, machine: &str, method: &str, params: Value, timeout_secs: u64) -> Result<Value, String> {
        self.transport(machine)?.call(method, params, timeout_secs)
    }
}

/// Whether `hc` is available on this computer.
pub fn has_hc() -> bool {
    agents::which(&hc::bin()).is_some()
}

/// Whether a machine name refers to this computer (needs no remote transport).
pub fn is_local(machine: &str) -> bool {
    machine == "local" || machine.is_empty()
}

/// Whether reaching `machine` requires `hc`.
pub fn needs_hc(machine: &str) -> bool {
    if is_local(machine) {
        return false;
    }
    if machines::is_uri(machine) {
        return machine.starts_with("hc://");
    }
    if let Some(entry) = machines::get(machine) {
        return matches!(entry.spec, Spec::Hc { .. });
    }
    true
}

/// Unified list of known machines (`machines.json` + optional `hc::machines()`).
pub fn machines() -> Result<Vec<Machine>, String> {
    let saved = machines::load();
    let mut out: Vec<Machine> = saved.iter().map(|e| Machine {
        name: e.name.clone(),
        state: "connected".into(),
        why: e.spec.summary(),
    }).collect();
    if has_hc() {
        for m in hc::machines()? {
            if !out.iter().any(|existing| existing.name == m.name) {
                out.push(m);
            }
        }
    }
    Ok(out)
}

/// Convenience helper for one-shot calls (`remote::resolve_dir`, `sync::prepare`, etc.).
pub fn one_shot(machine: &str) -> Result<Arc<dyn Transport>, String> {
    if is_local(machine) {
        return Ok(Arc::new(LocalTransport::new(Arc::new(LocalExecutor::new()))));
    }
    if machines::is_uri(machine) {
        let (_, spec) = machines::parse_uri(machine)?;
        return from_spec(&spec);
    }
    if let Some(entry) = machines::get(machine) {
        return from_spec(&entry.spec);
    }
    Ok(Arc::new(HcTransport::new(machine)))
}
