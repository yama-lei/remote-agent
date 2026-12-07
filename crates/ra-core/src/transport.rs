//! Pluggable transports connecting `ra` to a `LocalExecutor` (in-process,
//! over stdio pipes, or via `hc` for legacy herdr-core machines).
//!
//! Phase 1 will add `WsTransport` (`ra://`), `SshTransport` (`ssh://`), and
//! `ViaTransport` (`--via`) on top of `StdioTransport` without changing any
//! callers in `mcp`, `remote`, or `sync`.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use crate::executor::LocalExecutor;
use crate::hc::{self, Machine};
use crate::remote::shell_path;
use crate::sync::{parse_listing, INSTRUCTION_FILES, SYNC_SCRIPT};
use crate::{agents, sh_join, sh_quote, sv};

const HC_TIMEOUT: u64 = 660;
const MAX_ARG: usize = 100_000;
const MAX_IMAGE_B64: usize = 5_000_000;
const MAX_SYNC_ARCHIVE_B64: usize = 30_000_000;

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
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| format!("cannot start {kind} transport `{program}`: {e}"))?;
        let stdin = child.stdin.take().ok_or("transport stdin unavailable")?;
        let stdout = child.stdout.take().ok_or("transport stdout unavailable")?;
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let reader_pending = pending.clone();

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
            let mut map = reader_pending.lock().unwrap();
            for (_, tx) in map.drain() {
                let _ = tx.send(Err("transport closed".into()));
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

/// Routes machine names (`"local"`, `"hc://<m>"`, or an `hc` machine name) to
/// a cached `Transport`.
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

    /// Register a custom transport under a machine name (used by tests and future
    /// `ra://` / `ssh://` / `--via` transports).
    pub fn register(&self, name: impl Into<String>, transport: Arc<dyn Transport>) {
        self.remotes.lock().unwrap().insert(name.into(), transport);
    }

    pub fn transport(&self, machine: &str) -> Result<Arc<dyn Transport>, String> {
        if machine == "local" || machine.is_empty() {
            return Ok(self.local.clone());
        }
        let mut map = self.remotes.lock().unwrap();
        if let Some(existing) = map.get(machine) {
            return Ok(existing.clone());
        }
        let hc_name = machine.strip_prefix("hc://").unwrap_or(machine);
        let t: Arc<dyn Transport> = Arc::new(HcTransport::new(hc_name));
        map.insert(machine.to_string(), t.clone());
        Ok(t)
    }

    pub fn call(&self, machine: &str, method: &str, params: Value, timeout_secs: u64) -> Result<Value, String> {
        self.transport(machine)?.call(method, params, timeout_secs)
    }
}

/// Whether `hc` is available on this computer.
pub fn has_hc() -> bool {
    agents::which(&hc::bin()).is_some()
}

/// Whether a machine name refers to this computer (needs no `hc`).
pub fn is_local(machine: &str) -> bool {
    machine == "local" || machine.is_empty()
}

/// List known remote machines. Returns an empty list (without failing) when `hc`
/// is not installed.
pub fn machines() -> Result<Vec<Machine>, String> {
    if !has_hc() {
        return Ok(vec![]);
    }
    hc::machines()
}

/// Convenience helper for one-shot calls (`remote::resolve_dir`, `sync::prepare`, etc.).
pub fn one_shot(machine: &str) -> Result<Arc<dyn Transport>, String> {
    if is_local(machine) {
        return Ok(Arc::new(LocalTransport::new(Arc::new(LocalExecutor::new()))));
    }
    let hc_name = machine.strip_prefix("hc://").unwrap_or(machine);
    Ok(Arc::new(HcTransport::new(hc_name)))
}
