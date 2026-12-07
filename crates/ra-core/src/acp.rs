//! Pure-Rust universal ACP (Agent Client Protocol) stream proxy (`ra acp`).
//!
//! Sits between any ACP client (Zed, `acpc`, paseo, ...) and any ACP-capable
//! coding agent (`claude-agent-acp`, `codex-acp`, `opencode acp`, `agy acp`,
//! `pi-acp`, running either locally or on a remote Brain host) and provides:
//! - Native tool kind & title normalization (`mcp__remote__Edit` -> `Edit`)
//! - Automatic ACP `diff` content block injection for `Edit` and `Write`
//! - Bidirectional path rewriting between shadow/brain workspace and Hand cwd
//! - Unified fine-grained permission policy: read-only auto-allow, in-project
//!   `acceptEdits`, and safe Bash prefix allow-listing (rejecting compound ops)

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};

use serde_json::{json, Value};

use crate::agents;
use crate::brain::{self, ClientInput, RemoteBrainLaunch};
use crate::transport::Router;

const TOOLS: [&str; 8] = ["Read", "Write", "Edit", "Bash", "BashOutput", "Grep", "Glob", "Worker"];
const READ_ONLY: [&str; 4] = ["Read", "Grep", "Glob", "BashOutput"];
const EDITS: [&str; 2] = ["Write", "Edit"];

// ------------------------------------------------------------- pure helpers

/// Extract the canonical `ra` tool name from any agent's MCP naming convention:
/// `mcp__remote__Edit`, `remote_Edit`, `remote/Edit`, `mcp(remote/Edit)`, or bare `Edit`.
pub fn canonical_tool(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim();
    for &t in &TOOLS {
        if trimmed == t
            || trimmed == format!("mcp__remote__{t}")
            || trimmed == format!("remote_{t}")
            || trimmed == format!("remote/{t}")
            || trimmed == format!("mcp(remote/{t})")
            || trimmed.ends_with(&format!("__{t}"))
        {
            return Some(t);
        }
    }
    None
}

pub fn tool_kind(tool: &str) -> &'static str {
    match tool {
        "Read" => "read",
        "Write" | "Edit" => "edit",
        "Bash" | "BashOutput" => "execute",
        "Grep" | "Glob" => "search",
        _ => "other",
    }
}

pub fn is_read_only(tool: &str) -> bool {
    READ_ONLY.contains(&tool)
}

pub fn is_edit(tool: &str) -> bool {
    EDITS.contains(&tool)
}

/// Whether a shell command contains metacharacters that chain or subshell commands.
pub fn is_compound_command(cmd: &str) -> bool {
    cmd.contains("$(")
        || cmd.chars().any(|c| matches!(c, ';' | '&' | '|' | '`' | '<' | '>' | '\n' | '\r'))
}

/// Safe command prefix for allow-listing (command + optional simple subcommand),
/// returning `None` for any compound or unsafe command.
pub fn command_prefix(cmd: &str) -> Option<String> {
    if is_compound_command(cmd) {
        return None;
    }
    let mut words = cmd.split_whitespace();
    let w0 = words.next()?;
    let valid_w0 = !w0.is_empty()
        && w0.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '@' | '/' | '-'));
    if !valid_w0 {
        return None;
    }
    if let Some(w1) = words.next() {
        let mut chars = w1.chars();
        let valid_w1 = chars.next().is_some_and(|c| c.is_ascii_lowercase())
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
        if valid_w1 {
            return Some(format!("{w0} {w1}"));
        }
    }
    Some(w0.to_string())
}

pub fn is_prefix_approved(approved: &HashSet<String>, cmd: &str) -> bool {
    if is_compound_command(cmd) {
        return false;
    }
    let trimmed = cmd.trim();
    approved.iter().any(|p| trimmed == p || trimmed.starts_with(&format!("{p} ")))
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(c);
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// Resolve `file_path` relative to `hand_cwd` without touching the local filesystem.
pub fn resolve_hand_path(hand_cwd: &str, file_path: &str) -> String {
    let p = Path::new(file_path);
    let combined = if p.is_absolute() || file_path.starts_with('~') {
        p.to_path_buf()
    } else if !hand_cwd.is_empty() {
        Path::new(hand_cwd).join(p)
    } else {
        p.to_path_buf()
    };
    normalize_lexical(&combined).to_string_lossy().replace('\\', "/")
}

/// Whether `target` is lexically contained inside `dir`.
pub fn is_inside_dir(dir: &str, target: &str) -> bool {
    if dir.is_empty() || target.is_empty() {
        return false;
    }
    let base = normalize_lexical(Path::new(dir));
    let full = normalize_lexical(Path::new(&resolve_hand_path(dir, target)));
    full.starts_with(&base)
}

fn rewrite_workspace_str(text: &str, workspace: &str, hand_cwd: &str) -> String {
    if workspace.is_empty() || hand_cwd.is_empty() || workspace == hand_cwd {
        return text.to_string();
    }
    text.replace(workspace, hand_cwd)
}

fn rewrite_paths_in_value(v: &mut Value, workspace: &str, hand_cwd: &str) {
    if workspace.is_empty() || hand_cwd.is_empty() || workspace == hand_cwd {
        return;
    }
    match v {
        Value::String(s) => {
            if s.contains(workspace) {
                *s = s.replace(workspace, hand_cwd);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                rewrite_paths_in_value(item, workspace, hand_cwd);
            }
        }
        Value::Object(map) => {
            for (_, val) in map.iter_mut() {
                rewrite_paths_in_value(val, workspace, hand_cwd);
            }
        }
        _ => {}
    }
}

// ------------------------------------------------------------------ AcpProxy

#[derive(Clone, Debug)]
pub struct AcpConfig {
    pub hand: String,
    pub hand_cwd: String,
    pub workspace_dir: String,
    pub initial_mode: String,
}

#[derive(Clone, Debug)]
struct PendingPerm {
    tool: String,
    command: Option<String>,
    in_workspace: bool,
    allow_always_ids: Vec<String>,
}

pub enum AgentAction {
    Forward(Value),
    AutoReply(Value),
}

pub struct AcpProxy {
    cfg: AcpConfig,
    mode: String,
    approved_prefixes: HashSet<String>,
    pending_perms: HashMap<String, PendingPerm>,
}

impl AcpProxy {
    pub fn new(cfg: AcpConfig) -> Self {
        let mode = if cfg.initial_mode.is_empty() { "default".into() } else { cfg.initial_mode.clone() };
        Self {
            cfg,
            mode,
            approved_prefixes: HashSet::new(),
            pending_perms: HashMap::new(),
        }
    }

    pub fn set_workspace_dir(&mut self, dir: String) {
        if !dir.is_empty() {
            self.cfg.workspace_dir = dir;
        }
    }

    pub fn mode(&self) -> &str {
        &self.mode
    }

    pub fn approved_prefixes(&self) -> &HashSet<String> {
        &self.approved_prefixes
    }

    /// Rewrite a JSON-RPC message traveling Client -> Agent.
    pub fn rewrite_client_to_agent(&mut self, mut msg: Value) -> Value {
        if let Some(method) = msg.get("method").and_then(Value::as_str) {
            match method {
                "session/new" | "session/load" => {
                    if !self.cfg.workspace_dir.is_empty() {
                        if let Some(params) = msg.get_mut("params").and_then(Value::as_object_mut) {
                            params.insert("cwd".into(), json!(self.cfg.workspace_dir));
                        }
                    }
                }
                "session/set_mode" => {
                    if let Some(m) = msg.pointer("/params/modeId")
                        .or_else(|| msg.pointer("/params/mode"))
                        .and_then(Value::as_str)
                    {
                        self.mode = m.to_string();
                    }
                }
                "session/set_config_option" => {
                    if msg.pointer("/params/configId").and_then(Value::as_str) == Some("mode") {
                        if let Some(m) = msg.pointer("/params/value").and_then(Value::as_str) {
                            self.mode = m.to_string();
                        }
                    }
                }
                _ => {}
            }
            return msg;
        }

        // Handle Client's JSON-RPC response to a forwarded `session/request_permission`.
        if let Some(id_val) = msg.get("id") {
            let key = id_val.to_string();
            if let Some(perm) = self.pending_perms.remove(&key) {
                let chosen = msg.pointer("/result/outcome/optionId")
                    .or_else(|| msg.pointer("/result/optionId"))
                    .and_then(Value::as_str);
                if let Some(opt_id) = chosen {
                    if perm.allow_always_ids.iter().any(|x| x == opt_id) {
                        if perm.tool == "Bash" {
                            if let Some(prefix) = perm.command.as_deref().and_then(command_prefix) {
                                self.approved_prefixes.insert(prefix);
                            }
                        } else if is_edit(&perm.tool) && perm.in_workspace {
                            self.mode = "acceptEdits".into();
                        }
                    }
                }
            }
        }
        msg
    }

    /// Rewrite a JSON-RPC message traveling Agent -> Client.
    pub fn rewrite_agent_to_client(&mut self, mut msg: Value) -> AgentAction {
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("").to_string();

        if method == "session/update" {
            let update_kind = msg.pointer("/params/update/sessionUpdate")
                .and_then(Value::as_str)
                .unwrap_or("");
            if matches!(update_kind, "tool_call" | "tool_call_update") {
                if let Some(update) = msg.pointer_mut("/params/update") {
                    self.normalize_tool_call(update);
                }
            } else {
                rewrite_paths_in_value(&mut msg, &self.cfg.workspace_dir, &self.cfg.hand_cwd);
            }
            return AgentAction::Forward(msg);
        }

        if method == "session/request_permission" {
            return self.handle_permission_request(msg);
        }

        rewrite_paths_in_value(&mut msg, &self.cfg.workspace_dir, &self.cfg.hand_cwd);
        AgentAction::Forward(msg)
    }

    fn detect_tool(tc: &Value) -> Option<&'static str> {
        for ptr in ["/toolName", "/_meta/claudeCode/toolName", "/name", "/title"] {
            if let Some(s) = tc.pointer(ptr).and_then(Value::as_str) {
                if let Some(t) = canonical_tool(s) {
                    return Some(t);
                }
                if let Some(first) = s.split_whitespace().next() {
                    if let Some(t) = canonical_tool(first) {
                        return Some(t);
                    }
                }
            }
        }
        None
    }

    fn normalize_tool_call(&self, tc: &mut Value) -> Option<&'static str> {
        rewrite_paths_in_value(tc, &self.cfg.workspace_dir, &self.cfg.hand_cwd);
        let tool = Self::detect_tool(tc)?;
        let raw_input = tc.get("rawInput").cloned().unwrap_or(Value::Null);
        let target_path = raw_input.get("file_path")
            .or_else(|| raw_input.get("path"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|p| resolve_hand_path(&self.cfg.hand_cwd, p));

        if let Some(obj) = tc.as_object_mut() {
            obj.insert("kind".into(), json!(tool_kind(tool)));

            // Clean up `mcp__remote__X` titles into native readable titles.
            let old_title = obj.get("title").and_then(Value::as_str).unwrap_or("");
            if old_title.is_empty() || old_title.contains("mcp__remote__") || old_title.contains("remote_") {
                let new_title = match tool {
                    "Bash" => match raw_input.get("command").and_then(Value::as_str) {
                        Some(c) => format!("Bash: {}", c.lines().next().unwrap_or(c).chars().take(80).collect::<String>()),
                        None => "Bash".into(),
                    },
                    _ => match &target_path {
                        Some(p) => format!("{tool} {p}"),
                        None => tool.to_string(),
                    },
                };
                obj.insert("title".into(), json!(rewrite_workspace_str(&new_title, &self.cfg.workspace_dir, &self.cfg.hand_cwd)));
            }

            // Ensure `locations` points at the resolved Hand path.
            if let Some(path) = &target_path {
                let needs_loc = obj.get("locations").and_then(Value::as_array).is_none_or(|a| a.is_empty());
                if needs_loc {
                    obj.insert("locations".into(), json!([{ "path": path }]));
                }
            }

            // Inject standard ACP `diff` content block for Edit / Write.
            let has_diff = obj.get("content").and_then(Value::as_array)
                .is_some_and(|arr| arr.iter().any(|c| c.get("type").and_then(Value::as_str) == Some("diff")));
            if !has_diff {
                let diff_block = match (tool, &target_path) {
                    ("Edit", Some(path)) => match (
                        raw_input.get("old_string").and_then(Value::as_str),
                        raw_input.get("new_string").and_then(Value::as_str),
                    ) {
                        (Some(old), Some(new)) => Some(json!({
                            "type": "diff",
                            "path": path,
                            "oldText": old,
                            "newText": new,
                        })),
                        _ => None,
                    },
                    ("Write", Some(path)) => raw_input.get("content").and_then(Value::as_str).map(|content| json!({
                        "type": "diff",
                        "path": path,
                        "oldText": Value::Null,
                        "newText": content,
                    })),
                    _ => None,
                };
                if let Some(block) = diff_block {
                    let content = obj.entry("content").or_insert_with(|| json!([]));
                    if let Some(arr) = content.as_array_mut() {
                        arr.insert(0, block);
                    }
                }
            }
        }
        Some(tool)
    }

    fn pick_allow_option(options: &[Value]) -> Option<String> {
        let find_kind = |k: &str| {
            options.iter().find_map(|o| {
                (o.get("kind").and_then(Value::as_str) == Some(k))
                    .then(|| o.get("optionId").and_then(Value::as_str).map(str::to_string))
                    .flatten()
            })
        };
        find_kind("allow_once")
            .or_else(|| find_kind("allow_always"))
            .or_else(|| options.first().and_then(|o| o.get("optionId").and_then(Value::as_str).map(str::to_string)))
    }

    fn handle_permission_request(&mut self, mut msg: Value) -> AgentAction {
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let tool = msg.pointer_mut("/params/toolCall")
            .and_then(|tc| self.normalize_tool_call(tc))
            .unwrap_or("other");
        let raw_input = msg.pointer("/params/toolCall/rawInput").cloned().unwrap_or(Value::Null);
        let options = msg.pointer("/params/options")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let target_path = raw_input.get("file_path")
            .or_else(|| raw_input.get("path"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let in_workspace = is_inside_dir(&self.cfg.hand_cwd, target_path);
        let command = raw_input.get("command").and_then(Value::as_str).map(str::to_string);

        let auto_allow = is_read_only(tool)
            || self.mode == "bypassPermissions"
            || (is_edit(tool) && in_workspace && self.mode == "acceptEdits")
            || (tool == "Bash" && command.as_deref().is_some_and(|c| is_prefix_approved(&self.approved_prefixes, c)));

        if auto_allow {
            if let Some(opt_id) = Self::pick_allow_option(&options) {
                return AgentAction::AutoReply(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "outcome": {
                            "outcome": "selected",
                            "optionId": opt_id,
                        }
                    }
                }));
            }
        }

        // Remember pending permission so if client clicks "allow always", we record the rule.
        let allow_always_ids: Vec<String> = options.iter()
            .filter(|o| o.get("kind").and_then(Value::as_str) == Some("allow_always"))
            .filter_map(|o| o.get("optionId").and_then(Value::as_str).map(str::to_string))
            .collect();
        if !id.is_null() {
            self.pending_perms.insert(id.to_string(), PendingPerm {
                tool: tool.to_string(),
                command,
                in_workspace,
                allow_always_ids,
            });
        }
        AgentAction::Forward(msg)
    }
}

// ------------------------------------------------------------- Stream Runners

/// Pump NDJSON ACP messages between Client streams and Agent streams through `AcpProxy`.
pub fn proxy_streams<CR, CW, AR, AW>(
    client_in: CR,
    client_out: CW,
    agent_in: AW,
    agent_out: AR,
    proxy: Arc<Mutex<AcpProxy>>,
) where
    CR: BufRead + Send + 'static,
    CW: Write + Send + 'static,
    AR: BufRead + Send + 'static,
    AW: Write + Send + 'static,
{
    let agent_writer = Arc::new(Mutex::new(Some(agent_in)));
    let client_writer = Arc::new(Mutex::new(client_out));

    let p1 = proxy.clone();
    let aw1 = agent_writer.clone();
    let t_c2a = std::thread::spawn(move || {
        for line in client_in.lines() {
            let Ok(line) = line else { break };
            let trimmed = line.trim();
            if trimmed.is_empty() { continue; }
            let out = match serde_json::from_str::<Value>(trimmed) {
                Ok(msg) => p1.lock().unwrap().rewrite_client_to_agent(msg).to_string(),
                Err(_) => trimmed.to_string(),
            };
            let mut guard = aw1.lock().unwrap();
            let Some(w) = guard.as_mut() else { break };
            if writeln!(w, "{out}").and_then(|_| w.flush()).is_err() {
                break;
            }
        }
        // Close agent stdin on client EOF so the ACP agent exits cleanly.
        *aw1.lock().unwrap() = None;
    });

    let p2 = proxy;
    let aw2 = agent_writer;
    let cw2 = client_writer;
    let t_a2c = std::thread::spawn(move || {
        for line in agent_out.lines() {
            let Ok(line) = line else { break };
            let trimmed = line.trim();
            if trimmed.is_empty() { continue; }
            match serde_json::from_str::<Value>(trimmed) {
                Ok(msg) => match p2.lock().unwrap().rewrite_agent_to_client(msg) {
                    AgentAction::Forward(out) => {
                        let mut w = cw2.lock().unwrap();
                        if writeln!(w, "{out}").and_then(|_| w.flush()).is_err() { break; }
                    }
                    AgentAction::AutoReply(reply) => {
                        let mut guard = aw2.lock().unwrap();
                        let Some(w) = guard.as_mut() else { break };
                        if writeln!(w, "{reply}").and_then(|_| w.flush()).is_err() { break; }
                    }
                },
                Err(_) => {
                    let mut w = cw2.lock().unwrap();
                    if writeln!(w, "{trimmed}").and_then(|_| w.flush()).is_err() { break; }
                }
            }
        }
    });

    let _ = t_a2c.join();
    let _ = t_c2a.join();
}

/// Forward ACP mode: spawn the local agent's ACP server inside `shadow` and proxy stdio.
pub fn serve_local(
    agent: &str,
    hand: &str,
    hand_cwd: &str,
    shadow: &Path,
    extra: &[String],
) -> Result<i32, String> {
    let argv = agents::acp_command(agent, shadow, extra)?;
    let prog = agents::which(&argv[0]).unwrap_or_else(|| PathBuf::from(&argv[0]));
    let mut child = Command::new(&prog)
        .args(&argv[1..])
        .current_dir(shadow)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("cannot start ACP server `{}`: {e}", argv[0]))?;

    let agent_in = child.stdin.take().ok_or("ACP stdin unavailable")?;
    let agent_out = BufReader::new(child.stdout.take().ok_or("ACP stdout unavailable")?);
    let proxy = Arc::new(Mutex::new(AcpProxy::new(AcpConfig {
        hand: hand.to_string(),
        hand_cwd: hand_cwd.to_string(),
        workspace_dir: shadow.to_string_lossy().into_owned(),
        initial_mode: "default".into(),
    })));

    proxy_streams(
        BufReader::new(std::io::stdin()),
        std::io::stdout(),
        agent_in,
        agent_out,
        proxy,
    );
    Ok(child.wait().ok().and_then(|s| s.code()).unwrap_or(0))
}

/// Reverse / 3-way ACP mode: run the agent's ACP server on a remote Brain host
/// over WebSocket (with reverse MCP back to `launch.hand`) and proxy local stdio.
pub fn serve_remote_brain(launch: RemoteBrainLaunch, router: Arc<Router>) -> Result<i32, String> {
    let proxy = Arc::new(Mutex::new(AcpProxy::new(AcpConfig {
        hand: launch.hand.clone(),
        hand_cwd: launch.hand_cwd.clone(),
        workspace_dir: String::new(),
        initial_mode: "default".into(),
    })));

    let (ws_in_tx, ws_in_rx) = mpsc::channel::<ClientInput>();
    let (started_tx, started_rx) = mpsc::channel::<String>();

    // Wait briefly in background to learn the remote Brain's workspace path.
    let p_ws = proxy.clone();
    std::thread::spawn(move || {
        if let Ok(ws_dir) = started_rx.recv() {
            p_ws.lock().unwrap().set_workspace_dir(ws_dir);
        }
    });

    // Bridge Agent -> Client line stream via an in-memory Write adapter.
    let p_out = proxy.clone();
    let tx_auto = ws_in_tx.clone();
    let client_out = Arc::new(Mutex::new(std::io::stdout()));
    let agent_sink = LineWriter::new(move |line: &str| {
        let trimmed = line.trim();
        if trimmed.is_empty() { return; }
        match serde_json::from_str::<Value>(trimmed) {
            Ok(msg) => match p_out.lock().unwrap().rewrite_agent_to_client(msg) {
                AgentAction::Forward(out) => {
                    let mut w = client_out.lock().unwrap();
                    let _ = writeln!(w, "{out}");
                    let _ = w.flush();
                }
                AgentAction::AutoReply(reply) => {
                    let _ = tx_auto.send(ClientInput::Data(format!("{reply}\n").into_bytes()));
                }
            },
            Err(_) => {
                let mut w = client_out.lock().unwrap();
                let _ = writeln!(w, "{trimmed}");
                let _ = w.flush();
            }
        }
    });

    // Bridge Client -> Agent stdin reader.
    let p_in = proxy;
    let tx_in = ws_in_tx;
    std::thread::spawn(move || {
        let stdin = BufReader::new(std::io::stdin());
        for line in stdin.lines() {
            let Ok(line) = line else { break };
            let trimmed = line.trim();
            if trimmed.is_empty() { continue; }
            let out = match serde_json::from_str::<Value>(trimmed) {
                Ok(msg) => p_in.lock().unwrap().rewrite_client_to_agent(msg).to_string(),
                Err(_) => trimmed.to_string(),
            };
            if tx_in.send(ClientInput::Data(format!("{out}\n").into_bytes())).is_err() {
                break;
            }
        }
        let _ = tx_in.send(ClientInput::Eof);
    });

    let (code, _usage) = brain::run_remote_session_with_meta(
        launch,
        router,
        ws_in_rx,
        agent_sink,
        Some(started_tx),
    )?;
    Ok(code)
}

struct LineWriter<F: FnMut(&str) + Send> {
    buf: Vec<u8>,
    on_line: F,
}

impl<F: FnMut(&str) + Send> LineWriter<F> {
    fn new(on_line: F) -> Self {
        Self { buf: Vec::new(), on_line }
    }
}

impl<F: FnMut(&str) + Send> Write for LineWriter<F> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let line = String::from_utf8_lossy(&self.buf[..pos]).into_owned();
            self.buf.drain(..=pos);
            (self.on_line)(&line);
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_prefix_blocks_compound_and_extracts_safe_prefix() {
        assert_eq!(command_prefix("cargo test --workspace").as_deref(), Some("cargo test"));
        assert_eq!(command_prefix("ls -la").as_deref(), Some("ls"));
        assert_eq!(command_prefix("git status").as_deref(), Some("git status"));
        assert_eq!(command_prefix("cargo test && rm -rf /"), None);
        assert_eq!(command_prefix("echo hi; id"), None);
        assert_eq!(command_prefix("echo $(whoami)"), None);
        assert_eq!(command_prefix("cat a | grep b"), None);
        assert_eq!(command_prefix("echo a > b"), None);
    }

    #[test]
    fn rewrites_tool_call_diff_and_permissions() {
        let mut p = AcpProxy::new(AcpConfig {
            hand: "gpu".into(),
            hand_cwd: "/srv/app".into(),
            workspace_dir: "/home/u/.local/share/ra/projects/gpu/app-1234".into(),
            initial_mode: "default".into(),
        });

        // 1. session/new rewrites cwd to shadow workspace dir.
        let new_req = p.rewrite_client_to_agent(json!({
            "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": { "cwd": "/srv/app" }
        }));
        assert_eq!(new_req["params"]["cwd"], "/home/u/.local/share/ra/projects/gpu/app-1234");

        // 2. tool_call for mcp__remote__Edit injects native kind, locations, and ACP diff block.
        let AgentAction::Forward(upd) = p.rewrite_agent_to_client(json!({
            "jsonrpc": "2.0", "method": "session/update",
            "params": {
                "update": {
                    "sessionUpdate": "tool_call",
                    "title": "mcp__remote__Edit",
                    "rawInput": { "file_path": "src/main.rs", "old_string": "old", "new_string": "new" }
                }
            }
        })) else { panic!("expected forward") };
        assert_eq!(upd["params"]["update"]["kind"], "edit");
        assert_eq!(upd["params"]["update"]["title"], "Edit /srv/app/src/main.rs");
        assert_eq!(upd["params"]["update"]["locations"][0]["path"], "/srv/app/src/main.rs");
        assert_eq!(upd["params"]["update"]["content"][0]["type"], "diff");
        assert_eq!(upd["params"]["update"]["content"][0]["oldText"], "old");
        assert_eq!(upd["params"]["update"]["content"][0]["newText"], "new");

        // 3. Read permission is auto-approved.
        let AgentAction::AutoReply(reply) = p.rewrite_agent_to_client(json!({
            "jsonrpc": "2.0", "id": 10, "method": "session/request_permission",
            "params": {
                "toolCall": { "title": "mcp__remote__Read", "rawInput": { "file_path": "Cargo.toml" } },
                "options": [{ "optionId": "allow_once", "kind": "allow_once" }]
            }
        })) else { panic!("expected auto-allow for Read") };
        assert_eq!(reply["id"], 10);
        assert_eq!(reply["result"]["outcome"]["optionId"], "allow_once");

        // 4. Bash permission forwarded; when user picks allow_always, safe prefix is remembered.
        let AgentAction::Forward(perm_msg) = p.rewrite_agent_to_client(json!({
            "jsonrpc": "2.0", "id": 11, "method": "session/request_permission",
            "params": {
                "toolCall": { "title": "mcp__remote__Bash", "rawInput": { "command": "cargo test -p ra" } },
                "options": [
                    { "optionId": "once", "kind": "allow_once" },
                    { "optionId": "always", "kind": "allow_always" }
                ]
            }
        })) else { panic!("expected forward for first Bash") };
        assert_eq!(perm_msg["params"]["toolCall"]["kind"], "execute");
        let _ = p.rewrite_client_to_agent(json!({
            "jsonrpc": "2.0", "id": 11,
            "result": { "outcome": { "outcome": "selected", "optionId": "always" } }
        }));
        assert!(p.approved_prefixes().contains("cargo test"));

        // 5. Next `cargo test` auto-approved; compound `cargo test && rm -rf /` STILL forwarded!
        assert!(matches!(p.rewrite_agent_to_client(json!({
            "jsonrpc": "2.0", "id": 12, "method": "session/request_permission",
            "params": {
                "toolCall": { "title": "mcp__remote__Bash", "rawInput": { "command": "cargo test --lib" } },
                "options": [{ "optionId": "once", "kind": "allow_once" }]
            }
        })), AgentAction::AutoReply(_)));
        assert!(matches!(p.rewrite_agent_to_client(json!({
            "jsonrpc": "2.0", "id": 13, "method": "session/request_permission",
            "params": {
                "toolCall": { "title": "mcp__remote__Bash", "rawInput": { "command": "cargo test && rm -rf /" } },
                "options": [{ "optionId": "once", "kind": "allow_once" }]
            }
        })), AgentAction::Forward(_)));

        // 6. Path escape `../outside.txt` is NOT inside `/srv/app`.
        assert!(is_inside_dir("/srv/app", "src/lib.rs"));
        assert!(!is_inside_dir("/srv/app", "../secret.txt"));
    }
}
