//! Bidirectional Brain ↔ Hand session runtime:
//! - Host side (`BrainManager`): spawns multi-user isolated coding agent
//!   sessions (TUI via `portable-pty`, or `stdio`), tunnels MCP tool calls back
//!   to the user's Hand over the same WebSocket, buffers output for reconnect,
//!   and records per-user / per-account usage on exit.
//! - Client side (`run_remote_session`): connects to a Brain host over WS,
//!   forwards terminal/stdio I/O, answers reverse MCP tool requests against the
//!   chosen Hand (`local` or a third machine), and reconnects transparently.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use base64::Engine;
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use serde_json::{json, Value};
use tungstenite::client::IntoClientRequest;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

use crate::agents::{self, Session as AgentSession};
use crate::machines::{self, Spec};
use crate::project::{now, write_file};
use crate::serve::{random_token, same};
use crate::sync;
use crate::tenant::{
    self, append_usage, prepare_runtime, scan_transcript_usage, unix_secs, user_workspace,
    PoolTracker, User,
};
use crate::transport::Router;

const MAX_REPLAY_BYTES: usize = 1024 * 1024;
const WS_PING_INTERVAL: Duration = Duration::from_secs(25);

// --------------------------------------------------------- Host: BrainManager

enum SessionIo {
    Pty {
        master: Box<dyn MasterPty + Send>,
        writer: Box<dyn Write + Send>,
        killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
    },
    Stdio {
        stdin: Option<ChildStdin>,
        pid: u32,
    },
}

struct ReplayBuf {
    chunks: VecDeque<(u64, String)>,
    bytes: usize,
    last_seq: u64,
}

impl ReplayBuf {
    fn new() -> Self {
        Self { chunks: VecDeque::new(), bytes: 0, last_seq: 0 }
    }

    fn push(&mut self, data_b64: String) -> u64 {
        self.last_seq += 1;
        let seq = self.last_seq;
        self.bytes += data_b64.len();
        self.chunks.push_back((seq, data_b64));
        while self.bytes > MAX_REPLAY_BYTES {
            if let Some((_, old)) = self.chunks.pop_front() {
                self.bytes = self.bytes.saturating_sub(old.len());
            } else {
                break;
            }
        }
        seq
    }

    fn since(&self, seq: u64) -> Vec<(u64, String)> {
        self.chunks.iter().filter(|(s, _)| *s > seq).cloned().collect()
    }
}

struct ExitInfo {
    code: i32,
    usage: Value,
}

pub struct BrainSession {
    pub id: String,
    pub user_id: String,
    pub account_id: String,
    pub agent: String,
    pub hand: String,
    pub hand_cwd: String,
    pub workspace: PathBuf,
    pub started_at: u64,
    is_acp: bool,
    acp_usage: Mutex<tenant::UsageRecord>,
    io: Mutex<Option<SessionIo>>,
    client_tx: Mutex<Option<mpsc::Sender<String>>>,
    replay: Mutex<ReplayBuf>,
    exited: Mutex<Option<ExitInfo>>,
    rev_seq: AtomicU64,
    rev_pending: Mutex<HashMap<u64, mpsc::Sender<Value>>>,
    closed: AtomicBool,
}

impl BrainSession {
    fn send_client(&self, frame: &Value) {
        if let Some(tx) = self.client_tx.lock().unwrap().as_ref() {
            let _ = tx.send(frame.to_string());
        }
    }

    fn push_output(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if self.is_acp {
            self.sniff_acp_usage(bytes);
        }
        let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
        let seq = self.replay.lock().unwrap().push(b64.clone());
        self.send_client(&json!({
            "type": "brain_out",
            "session_id": self.id,
            "seq": seq,
            "data": b64,
        }));
    }

    fn sniff_acp_usage(&self, bytes: &[u8]) {
        let text = String::from_utf8_lossy(bytes);
        for line in text.lines() {
            if !(line.contains("inputTokens") || line.contains("input_tokens") || line.contains("costUsd") || line.contains("costUSD")) {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(line.trim()) else { continue };
            let usage = v.pointer("/result/usage")
                .or_else(|| v.pointer("/params/update/usage"))
                .or_else(|| v.pointer("/params/usage"));
            let Some(u) = usage else { continue };
            let inp = u.get("inputTokens").or_else(|| u.get("input_tokens")).and_then(Value::as_u64).unwrap_or(0);
            let out = u.get("outputTokens").or_else(|| u.get("output_tokens")).and_then(Value::as_u64).unwrap_or(0);
            let cr = u.get("cachedReadTokens").or_else(|| u.get("cache_read_input_tokens")).and_then(Value::as_u64).unwrap_or(0);
            let cw = u.get("cachedWriteTokens").or_else(|| u.get("cache_creation_input_tokens")).and_then(Value::as_u64).unwrap_or(0);
            let cost = u.get("costUsd").or_else(|| u.get("costUSD")).or_else(|| u.get("cost_usd")).and_then(Value::as_f64).unwrap_or(0.0);
            if inp > 0 || out > 0 || cost > 0.0 {
                let mut acc = self.acp_usage.lock().unwrap();
                acc.input_tokens += inp;
                acc.output_tokens += out;
                acc.cache_read_tokens += cr;
                acc.cache_write_tokens += cw;
                acc.cost_usd += cost;
                acc.turns += 1;
                if let Some(m) = u.get("model").or_else(|| v.pointer("/result/model")).and_then(Value::as_str) {
                    if !m.is_empty() { acc.model = m.to_string(); }
                }
            }
        }
    }

    fn write_in(&self, bytes: &[u8]) -> Result<(), String> {
        let mut guard = self.io.lock().unwrap();
        match guard.as_mut() {
            Some(SessionIo::Pty { writer, .. }) => {
                writer.write_all(bytes).and_then(|_| writer.flush()).map_err(|e| e.to_string())
            }
            Some(SessionIo::Stdio { stdin: Some(w), .. }) => {
                w.write_all(bytes).and_then(|_| w.flush()).map_err(|e| e.to_string())
            }
            _ => Err("session stdin is closed".into()),
        }
    }

    fn close_stdin(&self) {
        let mut guard = self.io.lock().unwrap();
        if let Some(SessionIo::Stdio { stdin, .. }) = guard.as_mut() {
            *stdin = None;
        }
    }

    fn resize(&self, cols: u16, rows: u16) {
        if let Some(SessionIo::Pty { master, .. }) = self.io.lock().unwrap().as_mut() {
            let _ = master.resize(PtySize {
                rows: rows.max(1),
                cols: cols.max(1),
                pixel_width: 0,
                pixel_height: 0,
            });
        }
    }

    pub fn kill(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let mut guard = self.io.lock().unwrap();
        match guard.as_mut() {
            Some(SessionIo::Pty { killer, .. }) => {
                let _ = killer.kill();
            }
            Some(SessionIo::Stdio { pid, stdin }) => {
                *stdin = None;
                let p = *pid;
                #[cfg(unix)]
                let _ = Command::new("kill").args(["-9", &p.to_string()])
                    .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
                #[cfg(windows)]
                let _ = Command::new("taskkill").args(["/PID", &p.to_string(), "/T", "/F"])
                    .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
            }
            None => {}
        }
        let mut pend = self.rev_pending.lock().unwrap();
        for (id, tx) in pend.drain() {
            let _ = tx.send(json!({ "type": "res", "id": id, "ok": false, "error": "session killed" }));
        }
    }

    fn forward_reverse(&self, method: &str, params: Value, timeout_secs: u64) -> Value {
        let id = self.rev_seq.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.rev_pending.lock().unwrap().insert(id, tx);

        // Wait briefly if client is mid-reconnect.
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut sent = false;
        while Instant::now() < deadline && !self.closed.load(Ordering::Relaxed) {
            if let Some(client) = self.client_tx.lock().unwrap().as_ref() {
                let frame = json!({
                    "type": "rev_req",
                    "session_id": self.id,
                    "id": id,
                    "method": method,
                    "params": params,
                });
                if client.send(frame.to_string()).is_ok() {
                    sent = true;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if !sent {
            self.rev_pending.lock().unwrap().remove(&id);
            return json!({ "type": "res", "id": id, "ok": false, "error": "client hand is disconnected" });
        }
        match rx.recv_timeout(Duration::from_secs(timeout_secs.max(10))) {
            Ok(res) => res,
            Err(_) => {
                self.rev_pending.lock().unwrap().remove(&id);
                json!({ "type": "res", "id": id, "ok": false, "error": "reverse tool call timed out" })
            }
        }
    }

    fn deliver_reverse_res(&self, id: u64, res: Value) {
        if let Some(tx) = self.rev_pending.lock().unwrap().remove(&id) {
            let _ = tx.send(res);
        }
    }

    pub fn info_json(&self) -> Value {
        let exited = self.exited.lock().unwrap();
        json!({
            "session_id": self.id,
            "user_id": self.user_id,
            "account_id": self.account_id,
            "agent": self.agent,
            "hand": self.hand,
            "hand_cwd": self.hand_cwd,
            "started_at": self.started_at,
            "state": if exited.is_some() { "exited" } else { "running" },
            "attached": self.client_tx.lock().unwrap().is_some(),
        })
    }
}

pub struct BrainManager {
    pub pool: Arc<PoolTracker>,
    sessions: Mutex<HashMap<String, Arc<BrainSession>>>,
}

impl Default for BrainManager {
    fn default() -> Self {
        Self::new()
    }
}

impl BrainManager {
    pub fn new() -> Self {
        Self {
            pool: Arc::new(PoolTracker::new()),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    pub fn list_sessions(&self) -> Vec<Value> {
        self.sessions.lock().unwrap().values().map(|s| s.info_json()).collect()
    }

    pub fn admin_kill(&self, session_id: &str) -> bool {
        let found = self.sessions.lock().unwrap().get(session_id).cloned();
        if let Some(s) = found {
            s.kill();
            true
        } else {
            false
        }
    }

    pub fn detach_client(&self, session_ids: &[String]) {
        let map = self.sessions.lock().unwrap();
        for sid in session_ids {
            if let Some(s) = map.get(sid) {
                *s.client_tx.lock().unwrap() = None;
            }
        }
    }

    pub fn start_session(
        self: &Arc<Self>,
        user: &User,
        req: &Value,
        client_tx: mpsc::Sender<String>,
    ) -> Result<Arc<BrainSession>, String> {
        let session_id = req.get("session_id").and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("b-{}", random_token(9)));
        let agent = req.get("agent").and_then(Value::as_str).unwrap_or("claude");
        if !agents::known(agent) {
            return Err(format!("unknown agent {agent:?}; choose from {}", agents::ALL.join(", ")));
        }
        let mode = req.get("mode").and_then(Value::as_str).unwrap_or("tui");
        let hand = req.get("hand").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("local");
        let hand_cwd = req.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("~");
        let task = req.get("task").and_then(Value::as_str).filter(|s| !s.is_empty());
        let extra: Vec<String> = req.get("extra").and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        let session_mode = match req.get("session").and_then(Value::as_str).unwrap_or("new") {
            "continue" => AgentSession::Continue,
            "resume" => AgentSession::Resume,
            _ => AgentSession::New,
        };
        let requested_acct = req.get("account_id").and_then(Value::as_str).filter(|s| !s.is_empty());
        if requested_acct.is_some() && !user.is_admin() {
            return Err("only admins may select a specific pool account".into());
        }
        let cols = req.get("cols").and_then(Value::as_u64).unwrap_or(120).clamp(20, 500) as u16;
        let rows = req.get("rows").and_then(Value::as_u64).unwrap_or(40).clamp(5, 200) as u16;

        // 1. Quota & pool allocation.
        self.pool.check_quota(user, agent)?;
        let account = self.pool.select_account(agent, requested_acct)?;
        let runtime = prepare_runtime(&user.id, agent, account.as_ref())?;
        let workspace = user_workspace(&user.id, hand, hand_cwd);
        std::fs::create_dir_all(&workspace).map_err(|e| e.to_string())?;

        // 2. Per-session reverse MCP loopback bridge.
        let bridge_listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("cannot bind reverse MCP bridge: {e}"))?;
        let bridge_port = bridge_listener.local_addr().map_err(|e| e.to_string())?.port();
        let bridge_addr = format!("127.0.0.1:{bridge_port}");
        let bridge_secret = random_token(24);
        let ra_bin = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "ra".into());

        let make_mcp_cmd = |ag: &str| -> Vec<String> {
            crate::sv![
                ra_bin, "mcp",
                "--reverse", bridge_addr,
                "--reverse-token", bridge_secret,
                "--machine", hand,
                "--cwd", hand_cwd,
                "--agent", ag,
            ]
        };
        agents::write_configs_with(&workspace, make_mcp_cmd).map_err(|e| e.to_string())?;

        let ctx = req.get("context_md").and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| sync::context_md(hand, hand_cwd, &[]));
        for fname in ["CLAUDE.md", "AGENTS.md"] {
            write_file(&workspace.join(fname), &ctx).map_err(|e| e.to_string())?;
        }

        // 3. Build agent command (`mode == "acp"` launches the agent's ACP server over stdio).
        let argv = if mode == "acp" {
            agents::acp_command(agent, &workspace, &extra)?
        } else {
            agents::command_with_server(agent, make_mcp_cmd(agent), &workspace, task, &extra, session_mode)?
        };
        let program = agents::which(&argv[0]).unwrap_or_else(|| PathBuf::from(&argv[0]));

        let started_sys = SystemTime::now();
        let started_at = unix_secs(started_sys);
        let session = Arc::new(BrainSession {
            id: session_id.clone(),
            user_id: user.id.clone(),
            account_id: runtime.account_id.clone(),
            agent: agent.to_string(),
            hand: hand.to_string(),
            hand_cwd: hand_cwd.to_string(),
            workspace: workspace.clone(),
            started_at,
            is_acp: mode == "acp",
            acp_usage: Mutex::new(tenant::UsageRecord::default()),
            io: Mutex::new(None),
            client_tx: Mutex::new(Some(client_tx)),
            replay: Mutex::new(ReplayBuf::new()),
            exited: Mutex::new(None),
            rev_seq: AtomicU64::new(1),
            rev_pending: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
        });

        // 4. Start reverse MCP bridge listener thread.
        let bridge_sess = session.clone();
        let expected_secret = bridge_secret.clone();
        std::thread::spawn(move || {
            let _ = bridge_listener.set_nonblocking(false);
            for stream in bridge_listener.incoming().flatten() {
                if bridge_sess.closed.load(Ordering::Relaxed) {
                    break;
                }
                let s = bridge_sess.clone();
                let secret = expected_secret.clone();
                std::thread::spawn(move || handle_reverse_bridge_conn(stream, s, &secret));
            }
        });

        // 5. Spawn Agent in PTY or stdio mode.
        self.pool.acquire(&user.id, &runtime.account_id);
        let runtime = Arc::new(runtime);
        let mgr = self.clone();

        if mode == "stdio" || mode == "acp" {
            let mut cmd = Command::new(&program);
            cmd.args(&argv[1..])
                .current_dir(&workspace)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(if mode == "acp" { Stdio::inherit() } else { Stdio::piped() })
                .env("RA_BRAIN_USER", &user.id)
                .env("RA_BRAIN_ACCOUNT", &runtime.account_id);
            for (k, v) in &runtime.env {
                cmd.env(k, v);
            }
            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    self.pool.release(&user.id, &runtime.account_id);
                    return Err(format!("cannot start {agent} on brain: {e}"));
                }
            };
            let pid = child.id();
            let stdin = child.stdin.take();
            let stdout = child.stdout.take().expect("piped stdout");
            let stderr = child.stderr.take();
            *session.io.lock().unwrap() = Some(SessionIo::Stdio { stdin, pid });

            let s_out = session.clone();
            let t_out = std::thread::spawn(move || {
                let mut r = stdout;
                let mut buf = [0u8; 4096];
                while let Ok(n) = r.read(&mut buf) {
                    if n == 0 { break; }
                    s_out.push_output(&buf[..n]);
                }
            });
            let t_err = stderr.map(|err| {
                let s_err = session.clone();
                std::thread::spawn(move || {
                    let mut r = err;
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = r.read(&mut buf) {
                        if n == 0 { break; }
                        s_err.push_output(&buf[..n]);
                    }
                })
            });
            let s_wait = session.clone();
            let rt = runtime.clone();
            std::thread::spawn(move || {
                let code = child.wait().ok().and_then(|st| st.code()).unwrap_or(-1);
                let _ = t_out.join();
                if let Some(t) = t_err {
                    let _ = t.join();
                }
                mgr.finish_session(&s_wait, &rt, started_sys, code);
            });
        } else {
            let pty_sys = native_pty_system();
            let pair = pty_sys.openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
                .map_err(|e| {
                    self.pool.release(&user.id, &runtime.account_id);
                    format!("cannot open PTY on brain: {e}")
                })?;
            let mut cmd = CommandBuilder::new(&program);
            cmd.args(&argv[1..]);
            cmd.cwd(&workspace);
            cmd.env("TERM", "xterm-256color");
            cmd.env("RA_BRAIN_USER", &user.id);
            cmd.env("RA_BRAIN_ACCOUNT", &runtime.account_id);
            for (k, v) in &runtime.env {
                cmd.env(k, v);
            }
            let mut child = match pair.slave.spawn_command(cmd) {
                Ok(c) => c,
                Err(e) => {
                    self.pool.release(&user.id, &runtime.account_id);
                    return Err(format!("cannot start {agent} in PTY on brain: {e}"));
                }
            };
            drop(pair.slave);
            let mut reader = pair.master.try_clone_reader().map_err(|e| {
                self.pool.release(&user.id, &runtime.account_id);
                format!("cannot read PTY: {e}")
            })?;
            let writer = pair.master.take_writer().map_err(|e| {
                self.pool.release(&user.id, &runtime.account_id);
                format!("cannot write PTY: {e}")
            })?;
            let killer = child.clone_killer();
            *session.io.lock().unwrap() = Some(SessionIo::Pty { master: pair.master, writer, killer });

            let s_out = session.clone();
            let t_out = std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = reader.read(&mut buf) {
                    if n == 0 { break; }
                    s_out.push_output(&buf[..n]);
                }
            });
            let s_wait = session.clone();
            let rt = runtime.clone();
            std::thread::spawn(move || {
                let code = child.wait().map(|st| st.exit_code() as i32).unwrap_or(-1);
                let _ = t_out.join();
                mgr.finish_session(&s_wait, &rt, started_sys, code);
            });
        }

        self.sessions.lock().unwrap().insert(session_id, session.clone());
        Ok(session)
    }

    fn finish_session(
        self: &Arc<Self>,
        session: &Arc<BrainSession>,
        runtime: &tenant::PreparedRuntime,
        started_sys: SystemTime,
        code: i32,
    ) {
        session.closed.store(true, Ordering::SeqCst);
        runtime.sync_back();
        let mut usage = scan_transcript_usage(&[&runtime.runtime_dir, &runtime.session_dir], started_sys);
        if usage.total_tokens() == 0 && usage.cost_usd == 0.0 {
            let acp_u = session.acp_usage.lock().unwrap().clone();
            if acp_u.total_tokens() > 0 || acp_u.cost_usd > 0.0 {
                usage = acp_u;
                if usage.cost_usd == 0.0 && usage.total_tokens() > 0 {
                    usage.cost_usd = tenant::estimate_cost_usd(
                        &usage.model, usage.input_tokens, usage.output_tokens,
                        usage.cache_read_tokens, usage.cache_write_tokens,
                    );
                }
            }
        }
        usage.ts = now();
        usage.session_id = session.id.clone();
        usage.user_id = session.user_id.clone();
        usage.account_id = session.account_id.clone();
        usage.agent = session.agent.clone();
        usage.duration_secs = usage.ts.saturating_sub(session.started_at);
        let _ = append_usage(&usage);
        self.pool.release(&session.user_id, &session.account_id);

        let usage_json = usage.to_json();
        *session.exited.lock().unwrap() = Some(ExitInfo { code, usage: usage_json.clone() });
        session.send_client(&json!({
            "type": "brain_exit",
            "session_id": session.id,
            "code": code,
            "usage": usage_json,
        }));

        // Linger briefly so reconnecting clients can read the exit frame, then clean up.
        let mgr = self.clone();
        let sid = session.id.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(60));
            mgr.sessions.lock().unwrap().remove(&sid);
        });
    }

    pub fn attach_session(
        &self,
        user: &User,
        session_id: &str,
        since_seq: u64,
        client_tx: mpsc::Sender<String>,
    ) -> Result<Arc<BrainSession>, String> {
        let session = self.sessions.lock().unwrap().get(session_id).cloned()
            .ok_or_else(|| format!("brain session {session_id:?} not found"))?;
        if session.user_id != user.id && !user.is_admin() {
            return Err("forbidden: session belongs to another user".into());
        }
        *session.client_tx.lock().unwrap() = Some(client_tx);
        for (seq, data) in session.replay.lock().unwrap().since(since_seq) {
            session.send_client(&json!({
                "type": "brain_out",
                "session_id": session.id,
                "seq": seq,
                "data": data,
            }));
        }
        if let Some(ex) = session.exited.lock().unwrap().as_ref() {
            session.send_client(&json!({
                "type": "brain_exit",
                "session_id": session.id,
                "code": ex.code,
                "usage": ex.usage,
            }));
        }
        Ok(session)
    }

    pub fn handle_client_frame(
        self: &Arc<Self>,
        user: &User,
        msg: &Value,
        client_tx: &mpsc::Sender<String>,
        attached: &mut Vec<String>,
    ) {
        let kind = msg.get("type").and_then(Value::as_str).unwrap_or("");
        let sid = msg.get("session_id").and_then(Value::as_str).unwrap_or("");
        match kind {
            "brain_start" => match self.start_session(user, msg, client_tx.clone()) {
                Ok(sess) => {
                    attached.push(sess.id.clone());
                    let _ = client_tx.send(json!({
                        "type": "brain_started",
                        "session_id": sess.id,
                        "user_id": sess.user_id,
                        "account_id": sess.account_id,
                        "workspace": sess.workspace.to_string_lossy(),
                    }).to_string());
                }
                Err(e) => {
                    let _ = client_tx.send(json!({
                        "type": "brain_error",
                        "session_id": sid,
                        "error": e,
                    }).to_string());
                }
            },
            "brain_attach" => {
                let since = msg.get("since_seq").and_then(Value::as_u64).unwrap_or(0);
                match self.attach_session(user, sid, since, client_tx.clone()) {
                    Ok(sess) => {
                        if !attached.contains(&sess.id) {
                            attached.push(sess.id.clone());
                        }
                        let _ = client_tx.send(json!({
                            "type": "brain_attached",
                            "session_id": sess.id,
                        }).to_string());
                    }
                    Err(e) => {
                        let _ = client_tx.send(json!({
                            "type": "brain_error",
                            "session_id": sid,
                            "error": e,
                        }).to_string());
                    }
                }
            }
            "brain_in" => {
                if let Some(sess) = self.get_owned(user, sid) {
                    if let Some(b64) = msg.get("data").and_then(Value::as_str) {
                        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                            let _ = sess.write_in(&bytes);
                        }
                    }
                }
            }
            "brain_eof" => {
                if let Some(sess) = self.get_owned(user, sid) {
                    sess.close_stdin();
                }
            }
            "brain_resize" => {
                if let Some(sess) = self.get_owned(user, sid) {
                    let cols = msg.get("cols").and_then(Value::as_u64).unwrap_or(120) as u16;
                    let rows = msg.get("rows").and_then(Value::as_u64).unwrap_or(40) as u16;
                    sess.resize(cols, rows);
                }
            }
            "brain_kill" => {
                if let Some(sess) = self.get_owned(user, sid) {
                    sess.kill();
                }
            }
            "rev_res" => {
                if let Some(sess) = self.get_owned(user, sid) {
                    if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                        let res = json!({
                            "type": "res",
                            "id": id,
                            "ok": msg.get("ok").and_then(Value::as_bool).unwrap_or(false),
                            "result": msg.get("result").cloned().unwrap_or(Value::Null),
                            "error": msg.get("error").cloned().unwrap_or(Value::Null),
                        });
                        sess.deliver_reverse_res(id, res);
                    }
                }
            }
            _ => {}
        }
    }

    fn get_owned(&self, user: &User, sid: &str) -> Option<Arc<BrainSession>> {
        let sess = self.sessions.lock().unwrap().get(sid).cloned()?;
        (sess.user_id == user.id || user.is_admin()).then_some(sess)
    }
}

fn handle_reverse_bridge_conn(stream: TcpStream, session: Arc<BrainSession>, expected_secret: &str) {
    let Ok(writer_stream) = stream.try_clone() else { return };
    let mut reader = BufReader::new(stream);
    let mut first = String::new();
    if reader.read_line(&mut first).unwrap_or(0) == 0 {
        return;
    }
    let Ok(auth) = serde_json::from_str::<Value>(first.trim()) else { return };
    let ok = auth.get("type").and_then(Value::as_str) == Some("auth")
        && auth.get("token").and_then(Value::as_str).is_some_and(|t| same(t, expected_secret));
    if !ok {
        return;
    }

    let writer = Arc::new(Mutex::new(writer_stream));
    for line in reader.lines() {
        let Ok(line) = line else { break };
        let trimmed = line.trim();
        if trimmed.is_empty() { continue; }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else { continue };
        if msg.get("type").and_then(Value::as_str) != Some("req") { continue; }
        let Some(local_id) = msg.get("id").and_then(Value::as_u64) else { continue };
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("").to_string();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let (s, w) = (session.clone(), writer.clone());
        std::thread::spawn(move || {
            let mut reply = s.forward_reverse(&method, params, 660);
            reply["id"] = json!(local_id);
            let mut g = w.lock().unwrap();
            let _ = writeln!(g, "{reply}");
            let _ = g.flush();
        });
    }
}

// ------------------------------------------------------------ Client Runner

pub struct RemoteBrainLaunch {
    pub brain: String,
    pub hand: String,
    pub hand_cwd: String,
    pub agent: String,
    pub mode: String, // "tui" | "stdio"
    pub session: String, // "new" | "continue" | "resume"
    pub task: Option<String>,
    pub extra: Vec<String>,
    pub account_id: Option<String>,
    pub cols: u16,
    pub rows: u16,
    pub context_md: String,
}

fn resolve_brain_ws(brain: &str) -> Result<(String, Option<String>), String> {
    let spec = if machines::is_uri(brain) {
        machines::parse_uri(brain)?.1
    } else if let Some(entry) = machines::get(brain) {
        entry.spec
    } else {
        return Err(format!("unknown brain host {brain:?}; add it with `ra add {brain} ra://...`"));
    };
    match spec {
        Spec::Host { url, token, .. } => Ok((url, token)),
        other => Err(format!("brain {brain:?} uses `{}` transport; remote brain currently requires an `ra host` (`ra://`) endpoint", other.kind())),
    }
}

fn dial_brain_ws(url: &str, token: Option<&str>) -> Result<WebSocket<MaybeTlsStream<TcpStream>>, String> {
    let mut req = url.into_client_request()
        .map_err(|e| format!("invalid brain URL {url:?}: {e}"))?;
    if let Some(tok) = token.filter(|t| !t.is_empty()) {
        let val = format!("Bearer {tok}").parse().map_err(|e| format!("invalid token header: {e}"))?;
        req.headers_mut().insert("Authorization", val);
    }
    let (mut ws, _) = tungstenite::connect(req).map_err(|e| match e {
        tungstenite::Error::Http(resp) if resp.status().as_u16() == 401 => {
            format!("unauthorized connecting to brain {url} (check user token)")
        }
        other => format!("cannot connect to brain {url}: {other}"),
    })?;
    match ws.get_mut() {
        MaybeTlsStream::Plain(tcp) => {
            let _ = tcp.set_read_timeout(Some(Duration::from_millis(5)));
            let _ = tcp.set_nodelay(true);
        }
        MaybeTlsStream::Rustls(tls) => {
            let _ = tls.get_ref().set_read_timeout(Some(Duration::from_millis(5)));
            let _ = tls.get_ref().set_nodelay(true);
        }
        _ => {}
    }
    Ok(ws)
}

/// Run a remote Brain session with reverse tool routing to `launch.hand`,
/// reading stdin bytes from `in_rx` and writing output bytes to `out_writer`.
/// Returns `(exit_code, usage_json)`.
pub fn run_remote_session<W: Write + Send>(
    launch: RemoteBrainLaunch,
    router: Arc<Router>,
    in_rx: mpsc::Receiver<ClientInput>,
    out_writer: W,
) -> Result<(i32, Value), String> {
    run_remote_session_with_meta(launch, router, in_rx, out_writer, None)
}

/// Same as `run_remote_session`, optionally notifying `on_started` with the
/// remote Brain's `workspace` directory once the session has started.
pub fn run_remote_session_with_meta<W: Write + Send>(
    launch: RemoteBrainLaunch,
    router: Arc<Router>,
    in_rx: mpsc::Receiver<ClientInput>,
    mut out_writer: W,
    on_started: Option<mpsc::Sender<String>>,
) -> Result<(i32, Value), String> {
    let (url, token) = resolve_brain_ws(&launch.brain)?;
    let session_id = format!("b-{}", random_token(9));
    let mut ws = dial_brain_ws(&url, token.as_deref())?;

    let start_frame = json!({
        "type": "brain_start",
        "session_id": session_id,
        "agent": launch.agent,
        "mode": launch.mode,
        "hand": launch.hand,
        "cwd": launch.hand_cwd,
        "session": launch.session,
        "task": launch.task,
        "extra": launch.extra,
        "account_id": launch.account_id,
        "cols": launch.cols,
        "rows": launch.rows,
        "context_md": launch.context_md,
    });
    ws.send(Message::Text(start_frame.to_string()))
        .map_err(|e| format!("failed to send brain_start: {e}"))?;

    let (rev_tx, rev_rx) = mpsc::channel::<String>();
    let mut started = false;
    let mut last_seq = 0u64;
    let mut last_ping = Instant::now();
    let b64 = base64::engine::general_purpose::STANDARD;

    loop {
        // 1. Drain reverse MCP tool responses back to Brain.
        while let Ok(frame) = rev_rx.try_recv() {
            let _ = ws.send(Message::Text(frame));
        }
        // 2. Drain local keyboard/stdin/resize events.
        while let Ok(ev) = in_rx.try_recv() {
            let frame = match ev {
                ClientInput::Data(bytes) => json!({
                    "type": "brain_in",
                    "session_id": session_id,
                    "data": b64.encode(bytes),
                }),
                ClientInput::Resize(c, r) => json!({
                    "type": "brain_resize",
                    "session_id": session_id,
                    "cols": c,
                    "rows": r,
                }),
                ClientInput::Eof => json!({
                    "type": "brain_eof",
                    "session_id": session_id,
                }),
                ClientInput::Kill => json!({
                    "type": "brain_kill",
                    "session_id": session_id,
                }),
            };
            let _ = ws.send(Message::Text(frame.to_string()));
        }

        if last_ping.elapsed() >= WS_PING_INTERVAL {
            last_ping = Instant::now();
            let _ = ws.send(Message::Ping(Vec::new()));
        }

        match ws.read() {
            Ok(Message::Text(txt)) => {
                let Ok(msg) = serde_json::from_str::<Value>(txt.trim()) else { continue };
                match msg.get("type").and_then(Value::as_str).unwrap_or("") {
                    "brain_started" => {
                        started = true;
                        let acct = msg.get("account_id").and_then(Value::as_str).unwrap_or("default");
                        let uid = msg.get("user_id").and_then(Value::as_str).unwrap_or("owner");
                        let ws_dir = msg.get("workspace").and_then(Value::as_str).unwrap_or("").to_string();
                        if let Some(ref tx) = on_started {
                            let _ = tx.send(ws_dir);
                        }
                        let shown_brain = launch.brain.split('?').next().unwrap_or(&launch.brain);
                        eprintln!("ra: {} on brain:{shown_brain} (user:{uid}, account:{acct}) -> {}:{}",
                                  launch.agent, launch.hand, launch.hand_cwd);
                    }
                    "brain_error" => {
                        let err = msg.get("error").and_then(Value::as_str).unwrap_or("brain error");
                        return Err(err.to_string());
                    }
                    "brain_out" => {
                        let seq = msg.get("seq").and_then(Value::as_u64).unwrap_or(0);
                        if seq > last_seq {
                            last_seq = seq;
                            if let Some(d) = msg.get("data").and_then(Value::as_str) {
                                if let Ok(bytes) = b64.decode(d) {
                                    let _ = out_writer.write_all(&bytes);
                                    let _ = out_writer.flush();
                                }
                            }
                        }
                    }
                    "brain_exit" => {
                        let code = msg.get("code").and_then(Value::as_i64).unwrap_or(0) as i32;
                        let usage = msg.get("usage").cloned().unwrap_or(Value::Null);
                        let _ = ws.close(None);
                        return Ok((code, usage));
                    }
                    "rev_req" => {
                        let Some(id) = msg.get("id").and_then(Value::as_u64) else { continue };
                        let method = msg.get("method").and_then(Value::as_str).unwrap_or("").to_string();
                        let params = msg.get("params").cloned().unwrap_or(Value::Null);
                        let sid = session_id.clone();
                        let hand = launch.hand.clone();
                        let r = router.clone();
                        let tx = rev_tx.clone();
                        std::thread::spawn(move || {
                            let res = match r.call(&hand, &method, params, 660) {
                                Ok(val) => json!({ "type": "rev_res", "session_id": sid, "id": id, "ok": true, "result": val }),
                                Err(err) => json!({ "type": "rev_res", "session_id": sid, "id": id, "ok": false, "error": err }),
                            };
                            let _ = tx.send(res.to_string());
                        });
                    }
                    _ => {}
                }
            }
            Ok(Message::Ping(p)) => {
                let _ = ws.send(Message::Pong(p));
            }
            Ok(Message::Close(_)) => {
                if !started {
                    return Err("brain closed connection before session started".into());
                }
                ws = reconnect_brain(&url, token.as_deref(), &session_id, last_seq)?;
                last_ping = Instant::now();
            }
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) => {
                if !started {
                    return Err(format!("brain websocket error: {e}"));
                }
                ws = reconnect_brain(&url, token.as_deref(), &session_id, last_seq)?;
                last_ping = Instant::now();
            }
        }
    }
}

fn reconnect_brain(
    url: &str,
    token: Option<&str>,
    session_id: &str,
    since_seq: u64,
) -> Result<WebSocket<MaybeTlsStream<TcpStream>>, String> {
    let mut last_err = String::new();
    for attempt in 0..8 {
        let delay = Duration::from_millis((250u64 << attempt.min(4)).min(3000));
        std::thread::sleep(delay);
        match dial_brain_ws(url, token) {
            Ok(mut ws) => {
                let attach = json!({
                    "type": "brain_attach",
                    "session_id": session_id,
                    "since_seq": since_seq,
                });
                if ws.send(Message::Text(attach.to_string())).is_ok() {
                    return Ok(ws);
                }
            }
            Err(e) => last_err = e,
        }
    }
    Err(format!("lost connection to brain and reconnect failed: {last_err}"))
}

pub enum ClientInput {
    Data(Vec<u8>),
    Resize(u16, u16),
    Eof,
    Kill,
}
