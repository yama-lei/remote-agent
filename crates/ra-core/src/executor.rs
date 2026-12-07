//! Pure-Rust standalone execution engine.
//!
//! Runs directly on the target machine without `hc` or any external runtime:
//! files, shell commands (foreground and persistent background jobs), search,
//! directory browsing, and project sync packing.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, ExitStatus, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{json, Value};

use crate::agents;
use crate::project::user_home;
use crate::sync::INSTRUCTION_FILES;

const MAX_STREAM_BYTES: usize = 4 * 1024 * 1024;
const MAX_BG_BYTES: usize = 2 * 1024 * 1024;
const MAX_IMAGE_RAW: usize = 3_750_000; // ~5_000_000 base64 chars
const MAX_SYNC_FILE: u64 = 2_000_000;
const MAX_SYNC_LIST_FILES: usize = 2000;
const MAX_DIRS: usize = 3000;

const SKILL_ROOTS: [&str; 2] = [".claude/skills", ".agents/skills"];
const WHOLE_DIRS: [&str; 2] = [".claude/commands", ".claude/agents"];

// ---------------------------------------------------------------------- paths

fn clean_canonical(path: PathBuf) -> String {
    let s = path.to_string_lossy();
    #[cfg(windows)]
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        return stripped.to_string();
    }
    s.into_owned()
}

pub fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        return user_home();
    }
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        return user_home().join(rest);
    }
    PathBuf::from(path)
}

pub fn resolve_path(path: &str, cwd: Option<&str>) -> PathBuf {
    let p = expand_tilde(path);
    if p.is_absolute() {
        return p;
    }
    match cwd.filter(|c| !c.is_empty()) {
        Some(base) => expand_tilde(base).join(p),
        None => p,
    }
}

fn gen_token() -> String {
    let n = std::collections::hash_map::RandomState::new().build_hasher().finish();
    format!("{:04x}", n & 0xffff)
}

fn shell_command(command: &str, login: bool) -> Command {
    #[cfg(unix)]
    {
        let mut cmd = Command::new("bash");
        cmd.arg(if login { "-lc" } else { "-c" }).arg(command);
        cmd
    }
    #[cfg(windows)]
    {
        let _ = login;
        let prog = if agents::which("pwsh").is_some() { "pwsh" } else { "powershell" };
        let mut cmd = Command::new(prog);
        cmd.args(["-NoProfile", "-Command", command]);
        cmd
    }
}

fn set_process_group(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(not(unix))]
    {
        let _ = cmd;
    }
}

fn kill_tree(pid: u32, force: bool) {
    #[cfg(unix)]
    {
        let sig = if force { "-9" } else { "-15" };
        let _ = Command::new("kill")
            .args([sig, &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = Command::new("kill")
            .args([sig, &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(windows)]
    {
        let mut args = vec!["/PID".to_string(), pid.to_string(), "/T".to_string()];
        if force {
            args.push("/F".to_string());
        }
        let _ = Command::new("taskkill")
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn exit_signal(status: &ExitStatus) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal().map(|s| s.to_string())
    }
    #[cfg(not(unix))]
    {
        let _ = status;
        None
    }
}

fn read_capped<R: Read>(mut reader: R, cap: usize) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if out.len() < cap {
                    let take = (cap - out.len()).min(n);
                    out.extend_from_slice(&buf[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
        }
    }
    (out, truncated)
}

// ------------------------------------------------------------ background jobs

struct BgState {
    finished: bool,
    exit_code: Option<i32>,
    signal: Option<String>,
    output: Vec<u8>,
}

struct BgJob {
    id: String,
    name: String,
    pid: u32,
    stdin: Mutex<Option<ChildStdin>>,
    state: Mutex<BgState>,
    done: Condvar,
}

impl BgJob {
    fn append(&self, chunk: &[u8]) {
        let mut st = self.state.lock().unwrap();
        st.output.extend_from_slice(chunk);
        if st.output.len() > MAX_BG_BYTES {
            let excess = st.output.len() - MAX_BG_BYTES;
            st.output.drain(..excess);
        }
    }

    fn finish(&self, status: Option<ExitStatus>) {
        let mut st = self.state.lock().unwrap();
        st.finished = true;
        if let Some(status) = status {
            st.exit_code = status.code();
            st.signal = exit_signal(&status);
        }
        self.done.notify_all();
    }
}

// ------------------------------------------------------------------- executor

pub struct LocalExecutor {
    jobs: Mutex<HashMap<String, Arc<BgJob>>>,
    next_job: Mutex<u64>,
}

impl Default for LocalExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalExecutor {
    pub fn new() -> Self {
        Self {
            jobs: Mutex::new(HashMap::new()),
            next_job: Mutex::new(1),
        }
    }

    /// Dispatch a `wire.rs` RPC method against this local machine.
    pub fn dispatch(&self, method: &str, params: &Value) -> Result<Value, String> {
        match method {
            "ping" => Ok(json!({
                "version": crate::VERSION,
                "protocol": crate::wire::PROTOCOL,
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "home": user_home().to_string_lossy(),
            })),
            "resolve_dir" => {
                let path = params.get("path").and_then(Value::as_str).unwrap_or("~");
                let resolved = self.resolve_dir(path)?;
                Ok(json!({ "path": resolved }))
            }
            "list_dirs" => {
                let path = params.get("path").and_then(Value::as_str).unwrap_or("~");
                self.list_dirs(path)
            }
            "exec" => self.exec(params),
            "bg_start" => self.bg_start(params),
            "bg_op" => self.bg_op(params),
            "file_read" => self.file_read(params),
            "file_write" => self.file_write(params),
            "file_edit" => self.file_edit(params),
            "grep" => self.grep(params),
            "glob" => self.glob(params),
            "sync_pack" => self.sync_pack(params),
            other => Err(format!("unknown method: {other}")),
        }
    }

    pub fn resolve_dir(&self, path: &str) -> Result<String, String> {
        let raw = if path.is_empty() { "~" } else { path };
        let expanded = expand_tilde(raw);
        let canon = std::fs::canonicalize(&expanded)
            .map_err(|_| format!("no directory {raw}"))?;
        if !canon.is_dir() {
            return Err(format!("no directory {raw}"));
        }
        Ok(clean_canonical(canon))
    }

    pub fn list_dirs(&self, path: &str) -> Result<Value, String> {
        let shown = if path.is_empty() { "~" } else { path };
        let root = self.resolve_dir(shown)?;
        let entries = std::fs::read_dir(&root)
            .map_err(|_| format!("cannot list {shown}"))?;
        let mut dirs: Vec<(String, bool)> = Vec::new();
        for entry in entries.flatten() {
            if dirs.len() >= MAX_DIRS {
                break;
            }
            let Ok(ft) = entry.file_type() else { continue };
            let is_dir = ft.is_dir() || (ft.is_symlink() && entry.path().is_dir());
            if !is_dir {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let git = entry.path().join(".git").exists();
            dirs.push((name, git));
        }
        dirs.sort_by_key(|(name, _)| (name.starts_with('.'), name.to_lowercase()));
        Ok(json!({
            "path": root,
            "dirs": dirs.iter().map(|(name, git)| json!({ "name": name, "git": git })).collect::<Vec<_>>(),
        }))
    }

    pub fn exec(&self, params: &Value) -> Result<Value, String> {
        let command = params.get("command").and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("command is required")?;
        let cwd = params.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty());
        let timeout = params.get("timeout").and_then(Value::as_u64).unwrap_or(120).clamp(1, 600);
        let login = params.get("login").and_then(Value::as_bool).unwrap_or(true);

        let mut cmd = shell_command(command, login);
        if let Some(dir) = cwd {
            cmd.current_dir(expand_tilde(dir));
        }
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        set_process_group(&mut cmd);

        let mut child = cmd.spawn().map_err(|e| format!("cannot start command: {e}"))?;
        let pid = child.id();
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");

        let out_handle = std::thread::spawn(move || read_capped(stdout, MAX_STREAM_BYTES));
        let err_handle = std::thread::spawn(move || read_capped(stderr, MAX_STREAM_BYTES));

        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let _ = tx.send(child.wait());
        });

        let mut timed_out = false;
        let status = match rx.recv_timeout(Duration::from_secs(timeout)) {
            Ok(Ok(status)) => Some(status),
            Ok(Err(e)) => {
                let _ = waiter.join();
                return Err(format!("wait failed: {e}"));
            }
            Err(_) => {
                timed_out = true;
                kill_tree(pid, false);
                if rx.recv_timeout(Duration::from_millis(200)).is_err() {
                    kill_tree(pid, true);
                }
                None
            }
        };
        let _ = waiter.join();

        let (out_bytes, out_trunc) = out_handle.join().unwrap_or_default();
        let (err_bytes, err_trunc) = err_handle.join().unwrap_or_default();
        let b64 = base64::engine::general_purpose::STANDARD;
        let code = status.as_ref().and_then(ExitStatus::code).unwrap_or(if timed_out { -1 } else { 0 });
        let signal = status.as_ref().and_then(exit_signal);

        Ok(json!({
            "stdout": b64.encode(out_bytes),
            "stderr": b64.encode(err_bytes),
            "code": code,
            "signal": signal,
            "timed_out": timed_out,
            "truncated": out_trunc || err_trunc,
        }))
    }

    pub fn bg_start(&self, params: &Value) -> Result<Value, String> {
        let command = params.get("command").and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("command is required")?;
        let cwd = params.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty());
        let name = params.get("name").and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("ra-{}", gen_token()));

        let mut cmd = shell_command(command, true);
        if let Some(dir) = cwd {
            cmd.current_dir(expand_tilde(dir));
        }
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        set_process_group(&mut cmd);

        let mut child = cmd.spawn().map_err(|e| format!("cannot start background command: {e}"))?;
        let pid = child.id();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");

        let seq = {
            let mut n = self.next_job.lock().unwrap();
            let cur = *n;
            *n += 1;
            cur
        };
        let id = format!("j{seq}");
        let job = Arc::new(BgJob {
            id: id.clone(),
            name: name.clone(),
            pid,
            stdin: Mutex::new(stdin),
            state: Mutex::new(BgState {
                finished: false,
                exit_code: None,
                signal: None,
                output: Vec::new(),
            }),
            done: Condvar::new(),
        });

        let j_out = job.clone();
        let out_t = std::thread::spawn(move || {
            let mut r = stdout;
            let mut buf = [0u8; 4096];
            while let Ok(n) = r.read(&mut buf) {
                if n == 0 { break; }
                j_out.append(&buf[..n]);
            }
        });
        let j_err = job.clone();
        let err_t = std::thread::spawn(move || {
            let mut r = stderr;
            let mut buf = [0u8; 4096];
            while let Ok(n) = r.read(&mut buf) {
                if n == 0 { break; }
                j_err.append(&buf[..n]);
            }
        });
        let j_wait = job.clone();
        std::thread::spawn(move || {
            let status = child.wait().ok();
            let _ = out_t.join();
            let _ = err_t.join();
            j_wait.finish(status);
        });

        self.jobs.lock().unwrap().insert(id.clone(), job);
        Ok(json!({ "id": id, "name": name }))
    }

    fn find_job(&self, key: &str) -> Result<Arc<BgJob>, String> {
        let jobs = self.jobs.lock().unwrap();
        if let Some(j) = jobs.get(key) {
            return Ok(j.clone());
        }
        jobs.values()
            .find(|j| j.name == key)
            .cloned()
            .ok_or_else(|| format!("no background job {key:?}"))
    }

    pub fn bg_op(&self, params: &Value) -> Result<Value, String> {
        let key = params.get("id").and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("id is required")?;
        let job = self.find_job(key)?;
        let mut notes = Vec::<String>::new();

        if let Some(input) = params.get("input").filter(|v| !v.is_null()) {
            let line = input.as_str().map(str::to_string).unwrap_or_else(|| input.to_string());
            let mut guard = job.stdin.lock().unwrap();
            let Some(pipe) = guard.as_mut() else {
                return Err(format!("background job {key} stdin is closed"));
            };
            writeln!(pipe, "{line}").map_err(|e| format!("failed to write input: {e}"))?;
            let _ = pipe.flush();
            notes.push("input sent".into());
        }
        if params.get("kill").and_then(Value::as_bool).unwrap_or(false) {
            *job.stdin.lock().unwrap() = None;
            kill_tree(job.pid, false);
            // Give the process a brief moment before escalating.
            let st = job.state.lock().unwrap();
            let (st, _) = job.done.wait_timeout_while(st, Duration::from_millis(300), |s| !s.finished).unwrap();
            if !st.finished {
                drop(st);
                kill_tree(job.pid, true);
            }
            notes.push("killed".into());
        }
        let wait = params.get("wait").and_then(Value::as_u64).unwrap_or(0).min(600);
        if wait > 0 {
            let deadline = Instant::now() + Duration::from_secs(wait);
            let mut st = job.state.lock().unwrap();
            while !st.finished {
                let now = Instant::now();
                if now >= deadline {
                    notes.push(format!("still running after waiting {wait}s"));
                    break;
                }
                let (next, res) = job.done.wait_timeout(st, deadline - now).unwrap();
                st = next;
                if res.timed_out() && !st.finished {
                    notes.push(format!("still running after waiting {wait}s"));
                    break;
                }
            }
        }

        let lines_limit = params.get("lines").and_then(Value::as_u64).unwrap_or(100).clamp(0, 5000) as usize;
        let (finished, exit_code, signal, text) = {
            let st = job.state.lock().unwrap();
            let raw = String::from_utf8_lossy(&st.output);
            let text = if lines_limit == 0 {
                String::new()
            } else {
                let all: Vec<&str> = raw.strip_suffix('\n').unwrap_or(&raw).split('\n').collect();
                if raw.is_empty() {
                    String::new()
                } else {
                    let start = all.len().saturating_sub(lines_limit);
                    all[start..].join("\n")
                }
            };
            (st.finished, st.exit_code, st.signal.clone(), text)
        };

        let remove = params.get("remove").and_then(Value::as_bool).unwrap_or(false);
        let mut removed = false;
        if remove && finished {
            self.jobs.lock().unwrap().remove(&job.id);
            removed = true;
            notes.push("removed".into());
        }

        Ok(json!({
            "id": job.id,
            "name": job.name,
            "state": if finished { "finished" } else { "running" },
            "exit_code": exit_code,
            "signal": signal,
            "text": text,
            "removed": removed,
            "notes": notes,
        }))
    }

    pub fn file_read(&self, params: &Value) -> Result<Value, String> {
        let raw_path = params.get("path").and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("path is required")?;
        let cwd = params.get("cwd").and_then(Value::as_str);
        let path = resolve_path(raw_path, cwd);
        let meta = std::fs::metadata(&path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                format!("no file: {}", path.display())
            } else {
                format!("cannot read {}: {e}", path.display())
            }
        })?;
        if meta.is_dir() {
            return Err(format!("{} is a directory", path.display()));
        }

        if params.get("raw").and_then(Value::as_bool).unwrap_or(false) {
            if meta.len() as usize > MAX_IMAGE_RAW {
                return Err(format!("{} is too large to return as an image", path.display()));
            }
            let bytes = std::fs::read(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
            return Ok(json!({
                "path": path.to_string_lossy(),
                "data": data,
                "bytes": bytes.len(),
            }));
        }

        let bytes = std::fs::read(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let content = String::from_utf8_lossy(&bytes);
        if content.is_empty() {
            return Ok(json!({
                "path": path.to_string_lossy(),
                "text": "",
                "first": 1,
                "last": 0,
                "lines": 0,
            }));
        }

        let all_lines: Vec<&str> = content.strip_suffix('\n').unwrap_or(&content).split('\n').collect();
        let total = all_lines.len();
        let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(1).max(1) as usize;
        let limit = params.get("limit").and_then(Value::as_u64).map(|n| n.max(1) as usize);

        if offset > total {
            return Ok(json!({
                "path": path.to_string_lossy(),
                "text": "",
                "first": offset,
                "last": total,
                "lines": total,
            }));
        }

        let start = offset - 1;
        let end = match limit {
            Some(lim) => (start + lim).min(total),
            None => total,
        };
        let slice = all_lines[start..end].join("\n");
        Ok(json!({
            "path": path.to_string_lossy(),
            "text": slice,
            "first": offset,
            "last": end,
            "lines": total,
        }))
    }

    pub fn file_write(&self, params: &Value) -> Result<Value, String> {
        let raw_path = params.get("path").and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("path is required")?;
        let content = params.get("content").and_then(Value::as_str)
            .ok_or("content is required")?;
        let cwd = params.get("cwd").and_then(Value::as_str);
        let path = resolve_path(raw_path, cwd);
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create folder {}: {e}", parent.display()))?;
        }
        std::fs::write(&path, content.as_bytes())
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        Ok(json!({
            "path": path.to_string_lossy(),
            "bytes": content.len(),
        }))
    }

    pub fn file_edit(&self, params: &Value) -> Result<Value, String> {
        let raw_path = params.get("path").and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("path is required")?;
        let old = params.get("old_string").and_then(Value::as_str)
            .ok_or("old_string is required")?;
        let new = params.get("new_string").and_then(Value::as_str)
            .ok_or("new_string is required")?;
        let replace_all = params.get("replace_all").and_then(Value::as_bool).unwrap_or(false);
        if old == new {
            return Err("old_string and new_string are the same".into());
        }
        if old.is_empty() {
            return Err("old_string is empty; use Write to create a file".into());
        }
        let cwd = params.get("cwd").and_then(Value::as_str);
        let path = resolve_path(raw_path, cwd);
        let body = std::fs::read_to_string(&path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                format!("no file: {}", path.display())
            } else {
                format!("cannot read {}: {e}", path.display())
            }
        })?;
        let count = body.matches(old).count();
        if count == 0 {
            return Err("the old text is not in the file (read it again: exact text)".into());
        }
        if count > 1 && !replace_all {
            return Err(format!("the old text is in the file {count} times (add lines around it)"));
        }
        let updated = if replace_all {
            body.replace(old, new)
        } else {
            body.replacen(old, new, 1)
        };
        std::fs::write(&path, updated.as_bytes())
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        Ok(json!({
            "path": path.to_string_lossy(),
            "count": count,
        }))
    }

    pub fn grep(&self, params: &Value) -> Result<Value, String> {
        let pattern = params.get("pattern").and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("pattern is required")?;
        let raw_path = params.get("path").and_then(Value::as_str).unwrap_or(".");
        let cwd = params.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty());
        let mode = params.get("output_mode").and_then(Value::as_str).unwrap_or("files_with_matches");
        let limit = params.get("head_limit").and_then(Value::as_u64).unwrap_or(200).clamp(1, 2000) as usize;
        let ignore_case = params.get("ignore_case").and_then(Value::as_bool).unwrap_or(false);
        let multiline = params.get("multiline").and_then(Value::as_bool).unwrap_or(false);
        let glob = params.get("glob").and_then(Value::as_str).filter(|s| !s.is_empty());
        let kind = params.get("type").and_then(Value::as_str).filter(|s| !s.is_empty());
        let context = params.get("context").and_then(Value::as_u64);

        let target = expand_tilde(raw_path);
        let work_dir = cwd.map(expand_tilde);

        let out = if let Some(rg) = agents::which("rg") {
            let mut cmd = Command::new(rg);
            if let Some(dir) = &work_dir {
                cmd.current_dir(dir);
            }
            cmd.args(["--color", "never", "--no-messages"]);
            if ignore_case { cmd.arg("-i"); }
            if multiline { cmd.args(["-U", "--multiline-dotall"]); }
            if let Some(g) = glob { cmd.args(["--glob", g]); }
            if let Some(k) = kind { cmd.args(["--type", k]); }
            match mode {
                "files_with_matches" => { cmd.args(["-l", "--sortr", "modified"]); }
                "count" => { cmd.arg("-c"); }
                _ => {
                    cmd.args(["--no-heading", "-n"]);
                    if let Some(c) = context { cmd.args(["-C", &c.to_string()]); }
                }
            }
            cmd.arg("-e").arg(pattern).arg("--").arg(&target);
            let output = cmd.stdin(Stdio::null()).output().map_err(|e| format!("rg failed: {e}"))?;
            let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
            if combined.is_empty() && output.status.code().unwrap_or(0) > 1 {
                combined = String::from_utf8_lossy(&output.stderr).into_owned();
            }
            combined
        } else if let Some(gr) = agents::which("grep") {
            let mut cmd = Command::new(gr);
            if let Some(dir) = &work_dir {
                cmd.current_dir(dir);
            }
            cmd.args(["-rIEs", "--exclude-dir=.git", "--exclude-dir=node_modules"]);
            if ignore_case { cmd.arg("-i"); }
            if let Some(g) = glob { cmd.arg(format!("--include={g}")); }
            match mode {
                "files_with_matches" => { cmd.arg("-l"); }
                "count" => { cmd.arg("-c"); }
                _ => {
                    cmd.arg("-n");
                    if let Some(c) = context { cmd.args(["-C", &c.to_string()]); }
                }
            }
            cmd.arg("-e").arg(pattern).arg("--").arg(&target);
            let output = cmd.stdin(Stdio::null()).output().map_err(|e| format!("grep failed: {e}"))?;
            String::from_utf8_lossy(&output.stdout).into_owned()
        } else {
            return Err("neither ripgrep (rg) nor grep is installed on this machine".into());
        };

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

    pub fn glob(&self, params: &Value) -> Result<Value, String> {
        let pattern = params.get("pattern").and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("pattern is required")?;
        let raw_path = params.get("path").and_then(Value::as_str).unwrap_or(".");
        let cwd = params.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty());
        let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(200).clamp(1, 2000) as usize;
        let base = resolve_path(raw_path, cwd);
        if !base.is_dir() {
            return Err(format!("cannot enter {}", base.display()));
        }

        let mut files: Vec<String> = if let Some(rg) = agents::which("rg") {
            let output = Command::new(rg)
                .current_dir(&base)
                .args(["--files", "--hidden", "--glob", "!.git", "--glob", pattern, "--sortr", "modified"])
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("rg failed: {e}"))?;
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter(|l| !l.is_empty())
                .map(|l| l.replace('\\', "/"))
                .collect()
        } else {
            walk_glob(&base, pattern)
        };

        let truncated = files.len() > limit;
        if truncated {
            files.truncate(limit);
        }
        Ok(json!({ "files": files, "truncated": truncated }))
    }

    pub fn sync_pack(&self, params: &Value) -> Result<Value, String> {
        let cwd_raw = params.get("cwd").and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("cwd is required")?;
        let root = expand_tilde(cwd_raw);

        let instructions: Vec<Option<String>> = INSTRUCTION_FILES.iter()
            .map(|rel| std::fs::read_to_string(root.join(rel)).ok())
            .collect();

        let mut listing: HashMap<String, Vec<String>> = HashMap::new();
        let mut to_pack: Vec<(String, PathBuf)> = Vec::new();

        for skill_root in SKILL_ROOTS {
            let base = root.join(skill_root);
            let Ok(entries) = std::fs::read_dir(&base) else { continue };
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let skill_md = path.join("SKILL.md");
                if !skill_md.is_file() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                let rel_dir = format!("{skill_root}/{name}");
                let mut files = Vec::new();
                collect_rel_files(&path, &path, &mut files, MAX_SYNC_LIST_FILES);
                listing.insert(rel_dir.clone(), files);
                to_pack.push((format!("{rel_dir}/SKILL.md"), skill_md));
            }
        }

        for whole in WHOLE_DIRS {
            let base = root.join(whole);
            if !base.is_dir() {
                continue;
            }
            let mut rels = Vec::new();
            collect_rel_files(&base, &base, &mut rels, MAX_SYNC_LIST_FILES);
            for rel in rels {
                to_pack.push((format!("{whole}/{rel}"), base.join(&rel)));
            }
        }

        let archive_b64 = if to_pack.is_empty() {
            String::new()
        } else {
            let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            {
                let mut builder = tar::Builder::new(&mut gz);
                for (tar_path, fs_path) in to_pack {
                    let Ok(meta) = std::fs::metadata(&fs_path) else { continue };
                    if !meta.is_file() || meta.len() > MAX_SYNC_FILE {
                        continue;
                    }
                    let Ok(data) = std::fs::read(&fs_path) else { continue };
                    let mut header = tar::Header::new_gnu();
                    header.set_size(data.len() as u64);
                    header.set_mode(0o644);
                    header.set_cksum();
                    let _ = builder.append_data(&mut header, tar_path, data.as_slice());
                }
                builder.finish().map_err(|e| format!("tar pack failed: {e}"))?;
            }
            let bytes = gz.finish().map_err(|e| format!("gzip pack failed: {e}"))?;
            base64::engine::general_purpose::STANDARD.encode(bytes)
        };

        Ok(json!({
            "archive": archive_b64,
            "listing": listing,
            "instructions": instructions,
        }))
    }
}

// --------------------------------------------------------------- glob helpers

fn collect_rel_files(root: &Path, dir: &Path, out: &mut Vec<String>, limit: usize) {
    if out.len() >= limit {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        if out.len() >= limit {
            break;
        }
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            collect_rel_files(root, &path, out, limit);
        } else if path.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
}

fn walk_glob(base: &Path, pattern: &str) -> Vec<String> {
    let mut all = Vec::new();
    collect_rel_files(base, base, &mut all, 50_000);
    let mut matched: Vec<(std::time::SystemTime, String)> = all.into_iter()
        .filter(|rel| glob_match(pattern, rel))
        .map(|rel| {
            let mtime = std::fs::metadata(base.join(&rel))
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            (mtime, rel)
        })
        .collect();
    matched.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    matched.into_iter().map(|(_, rel)| rel).collect()
}

/// Simple glob matcher supporting `*`, `?`, and `**` across `/`-separated paths.
fn glob_match(pattern: &str, text: &str) -> bool {
    let pat = pattern.trim_start_matches("./");
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    // If pattern has no '/', match against basename as well (matches rg --glob behavior).
    if !pat.contains('/') {
        if let Some(base) = text.rsplit('/').next() {
            let b: Vec<char> = base.chars().collect();
            if glob_dp(&p, &b) {
                return true;
            }
        }
    }
    glob_dp(&p, &t)
}

fn glob_dp(p: &[char], t: &[char]) -> bool {
    let (m, n) = (p.len(), t.len());
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[0][0] = true;
    for i in 1..=m {
        if p[i - 1] == '*' {
            dp[i][0] = dp[i - 1][0];
        } else if p[i - 1] == '/' && i >= 3 && p[i - 2] == '*' && p[i - 3] == '*' {
            dp[i][0] = dp[i - 3][0];
        }
    }
    for i in 1..=m {
        let is_doublestar = p[i - 1] == '*' && i >= 2 && p[i - 2] == '*';
        for j in 1..=n {
            if is_doublestar {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            } else if p[i - 1] == '*' {
                dp[i][j] = dp[i - 1][j] || (t[j - 1] != '/' && dp[i][j - 1]);
            } else if p[i - 1] == '?' {
                dp[i][j] = t[j - 1] != '/' && dp[i - 1][j - 1];
            } else if p[i - 1] == '/' && i >= 3 && p[i - 2] == '*' && p[i - 3] == '*' {
                dp[i][j] = dp[i - 3][j] || (t[j - 1] == '/' && dp[i - 1][j - 1]);
            } else {
                dp[i][j] = p[i - 1] == t[j - 1] && dp[i - 1][j - 1];
            }
        }
    }
    dp[m][n]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let n = std::collections::hash_map::RandomState::new().build_hasher().finish();
        let dir = std::env::temp_dir().join(format!("ra-exec-{tag}-{}-{n:x}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn glob_matcher_basics() {
        assert!(glob_match("**/*.py", "a.py"));
        assert!(glob_match("**/*.py", "src/deep/y.py"));
        assert!(!glob_match("**/*.py", "src/deep/y.rs"));
        assert!(glob_match("*.rs", "src/main.rs"));
        assert!(glob_match("src/*.rs", "src/main.rs"));
        assert!(!glob_match("src/*.rs", "src/sub/main.rs"));
    }

    #[test]
    fn files_read_write_edit_and_dirs() {
        let dir = temp_dir("files");
        let exec = LocalExecutor::new();
        let cwd = dir.to_str().unwrap();

        let w = exec.file_write(&json!({ "path": "sub/a.txt", "cwd": cwd, "content": "one\ntwo\nthree\n" })).unwrap();
        assert_eq!(w["bytes"], 14);

        let r = exec.file_read(&json!({ "path": "sub/a.txt", "cwd": cwd, "offset": 2, "limit": 1 })).unwrap();
        assert_eq!(r["text"], "two");
        assert_eq!(r["first"], 2);
        assert_eq!(r["last"], 2);
        assert_eq!(r["lines"], 3);

        let e = exec.file_edit(&json!({
            "path": "sub/a.txt", "cwd": cwd, "old_string": "two", "new_string": "TWO"
        })).unwrap();
        assert_eq!(e["count"], 1);
        assert_eq!(std::fs::read_to_string(dir.join("sub/a.txt")).unwrap(), "one\nTWO\nthree\n");

        let miss = exec.file_read(&json!({ "path": "nope.txt", "cwd": cwd }));
        assert!(miss.unwrap_err().contains("no file"));

        let dirs = exec.list_dirs(cwd).unwrap();
        assert_eq!(dirs["dirs"][0]["name"], "sub");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn exec_and_background_jobs() {
        let dir = temp_dir("exec");
        let exec = LocalExecutor::new();
        let cwd = dir.to_str().unwrap();

        let r = exec.exec(&json!({ "command": "echo hi; echo err >&2; exit 3", "cwd": cwd, "timeout": 10 })).unwrap();
        let b64 = base64::engine::general_purpose::STANDARD;
        assert_eq!(String::from_utf8(b64.decode(r["stdout"].as_str().unwrap()).unwrap()).unwrap(), "hi\n");
        assert_eq!(String::from_utf8(b64.decode(r["stderr"].as_str().unwrap()).unwrap()).unwrap(), "err\n");
        assert_eq!(r["code"], 3);

        let t = exec.exec(&json!({ "command": "sleep 5", "cwd": cwd, "timeout": 1 })).unwrap();
        assert_eq!(t["timed_out"], true);

        let bg = exec.bg_start(&json!({ "command": "read x; echo got:$x; exit 5", "cwd": cwd, "name": "reader" })).unwrap();
        let id = bg["id"].as_str().unwrap();
        let op = exec.bg_op(&json!({ "id": id, "input": "hello", "wait": 10, "remove": true })).unwrap();
        assert_eq!(op["state"], "finished");
        assert_eq!(op["exit_code"], 5);
        assert!(op["text"].as_str().unwrap().contains("got:hello"));
        assert_eq!(op["removed"], true);

        let _ = std::fs::remove_dir_all(dir);
    }
}
