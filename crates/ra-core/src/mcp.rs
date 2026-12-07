//! The MCP server (`ra mcp`): gives a coding agent hands on any machine reached
//! through `transport` (in-process `local`, `hc`, or Phase 1+ `ra://` / `ssh://`).

use std::hash::{BuildHasher, Hasher};
use std::io::{BufRead, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::transport::{self, Router};
use crate::{agents, hc, project, remote, sv};

pub const MAX_OUTPUT: usize = 30_000; // characters of command output returned to the model
const MAX_LINE: usize = 2000; // characters per line in Read
const RPC_TIMEOUT: u64 = 660;

/// What the server acts on when a call names no machine.
#[derive(Clone, Debug, Default)]
pub struct Config {
    pub machine: String,
    pub cwd: String,
    pub agent: String,
    /// Set when the server is shared with other people (`ra serve`).
    pub share: Option<Share>,
}

/// Limits for a server other people reach (`ra serve`).
#[derive(Clone, Debug, Default)]
pub struct Share {
    /// Machines besides the shared one that calls may name.
    pub also: Vec<String>,
    /// Offer Worker, which starts an agent with the owner's login.
    pub worker: bool,
}

/// A tool's answer: MCP content, and whether it counts as a failure.
type Answer = Result<(Vec<Value>, bool), String>;

fn text(s: impl Into<String>) -> Answer {
    Ok((vec![json!({ "type": "text", "text": s.into() })], false))
}

// ------------------------------------------------------------------ arguments

/// A string argument that is present and not empty.
fn arg<'a>(a: &'a Value, key: &str) -> Option<&'a str> {
    a.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// A number argument; 0 and missing are both "not given".
fn int(a: &Value, key: &str) -> Option<i64> {
    let v = a.get(key)?;
    let n = v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))?;
    (n != 0).then_some(n)
}

fn flag(a: &Value, key: &str) -> bool {
    match a.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s == "true",
        _ => false,
    }
}

// -------------------------------------------------------------------- helpers

/// Long output keeps its start and its end.
pub fn clip(text: &str, limit: usize) -> String {
    let total = text.chars().count();
    if total <= limit {
        return text.to_string();
    }
    let (head, tail) = (limit * 2 / 3, limit / 3);
    let at = |n: usize| text.char_indices().nth(n).map(|(i, _)| i).unwrap_or(text.len());
    format!("{}\n\n[... {} characters left out ...]\n\n{}",
            &text[..at(head)], total - head - tail, &text[at(total - tail)..])
}

fn cut_line(line: &str) -> &str {
    line.char_indices().nth(MAX_LINE).map(|(i, _)| &line[..i]).unwrap_or(line)
}

fn token() -> String {
    let n = std::collections::hash_map::RandomState::new().build_hasher().finish();
    format!("{:04x}", n & 0xffff)
}

/// The changed lines of an edit, as a unified diff without its file header.
pub fn edit_diff(old: &str, new: &str) -> Vec<String> {
    let diff = similar::TextDiff::from_lines(old, new);
    let mut out = diff.unified_diff();
    out.context_radius(2).missing_newline_hint(false);
    let mut lines: Vec<String> = out.to_string().lines().map(str::to_string).collect();
    if lines.len() > 60 {
        let more = lines.len() - 60;
        lines.truncate(60);
        lines.push(format!("[... {more} more diff lines]"));
    }
    lines
}

fn extension(path: &str) -> String {
    Path::new(path).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

fn image_type(path: &str) -> Option<&'static str> {
    match extension(path).as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

// --------------------------------------------------------------------- server

pub struct Server {
    cfg: Config,
    router: Arc<Router>,
}

impl Server {
    pub fn new(cfg: Config) -> Self {
        Self::with_router(cfg, Arc::new(Router::new()))
    }

    pub fn with_router(cfg: Config, router: Arc<Router>) -> Self {
        Server { cfg, router }
    }

    /// Default working directory for a call on `machine`.
    fn cwd_for<'a>(&'a self, machine: &str, explicit: Option<&'a str>) -> Option<&'a str> {
        explicit.filter(|c| !c.is_empty())
            .or((machine == self.cfg.machine).then_some(self.cfg.cwd.as_str()))
            .filter(|c| !c.is_empty())
    }

    /// The machine argument: a name, a list, or "a,b". Default: the session's.
    fn machines_of(&self, a: &Value) -> Vec<String> {
        let names: Vec<String> = match a.get("machine") {
            Some(Value::String(s)) => s.split(',').map(str::to_string).collect(),
            Some(Value::Array(list)) => list.iter().filter_map(Value::as_str).map(str::to_string).collect(),
            _ => vec![],
        };
        let names: Vec<String> = names.iter().map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).collect();
        if names.is_empty() { vec![self.cfg.machine.clone()] } else { names }
    }

    fn one_machine(&self, a: &Value) -> Result<String, String> {
        let mut names = self.machines_of(a);
        if names.len() != 1 {
            return Err("this tool takes exactly one machine".into());
        }
        Ok(names.remove(0))
    }

    // ------------------------------------------------------------------ tools

    fn bash(&self, a: &Value) -> Answer {
        let command = arg(a, "command").ok_or("command is required")?;
        let names = self.machines_of(a);
        if flag(a, "run_in_background") {
            let started: Result<Vec<String>, String> =
                names.iter().map(|m| self.start_background(m, command, a)).collect();
            return text(started?.join("\n"));
        }
        let timeout = int(a, "timeout").unwrap_or(120).clamp(1, 600) as u64;
        let run = |m: &str| -> (String, bool) {
            let cwd = self.cwd_for(m, arg(a, "cwd"));
            let r = match self.router.call(m, "exec", json!({
                "command": command,
                "cwd": cwd,
                "timeout": timeout,
                "login": true,
            }), timeout + 30) {
                Ok(r) => r,
                Err(e) => return (format!("[error: {e}]"), true),
            };
            let (out, err) = (hc::b64(&r, "stdout"), hc::b64(&r, "stderr"));
            let mut all = out.clone();
            if !err.is_empty() {
                if !out.is_empty() && !out.ends_with('\n') {
                    all.push('\n');
                }
                all.push_str(&err);
            }
            let mut all = clip(all.trim_end_matches('\n'), MAX_OUTPUT);
            let truthy = |k: &str| match r.get(k) {
                None | Some(Value::Null) | Some(Value::Bool(false)) => false,
                Some(Value::Number(n)) => n.as_i64() != Some(0),
                Some(Value::String(s)) => !s.is_empty(),
                _ => true,
            };
            let shown = |k: &str| r[k].as_str().map(str::to_string).unwrap_or_else(|| r[k].to_string());
            let mut notes = vec![];
            if truthy("timed_out") {
                notes.push(format!("timed out after {timeout}s and was ended; \
                                    for long commands use run_in_background"));
            } else if truthy("signal") {
                notes.push(format!("killed by signal {}", shown("signal")));
            } else if truthy("code") {
                notes.push(format!("exit code {}", shown("code")));
            }
            if truthy("truncated") {
                notes.push("output truncated".into());
            }
            if !notes.is_empty() {
                if !all.is_empty() {
                    all.push('\n');
                }
                all.push_str(&format!("[{}]", notes.join("; ")));
            }
            let failed = truthy("code") || truthy("timed_out") || truthy("signal");
            (if all.is_empty() { "(no output)".into() } else { all }, failed)
        };
        if names.len() == 1 {
            let (out, failed) = run(&names[0]);
            return Ok((vec![json!({ "type": "text", "text": out })], failed));
        }
        let results: Vec<(String, bool)> = std::thread::scope(|s| {
            let jobs: Vec<_> = names.iter().map(|m| s.spawn(|| run(m))).collect();
            jobs.into_iter().map(|j| j.join().unwrap_or(("[ra internal error]".into(), true))).collect()
        });
        let parts: Vec<String> = names.iter().zip(&results)
            .map(|(m, (out, _))| format!("=== {m} ===\n{}", clip(out, MAX_OUTPUT / names.len())))
            .collect();
        let failed = results.iter().all(|(_, failed)| *failed);
        Ok((vec![json!({ "type": "text", "text": parts.join("\n\n") })], failed))
    }

    fn start_background(&self, machine: &str, command: &str, a: &Value) -> Result<String, String> {
        let name = arg(a, "name").map(str::to_string).unwrap_or_else(|| format!("ra-{}", token()));
        let cwd = self.cwd_for(machine, arg(a, "cwd"));
        let r = self.router.call(machine, "bg_start", json!({
            "command": command,
            "cwd": cwd,
            "name": name,
        }), RPC_TIMEOUT)?;
        let addr = r.get("id").and_then(Value::as_str).unwrap_or(&name);
        Ok(format!("Started in the background as {addr} (name {name}). It keeps running if the \
                    connection drops. Use BashOutput with id \"{addr}\" to read, wait for, \
                    send input to, or kill it."))
    }

    fn bash_output(&self, a: &Value) -> Answer {
        let raw_id = arg(a, "id").ok_or("id is required")?.to_string();
        let (m, job_id) = match raw_id.split_once('/') {
            Some((prefix, rest)) => (prefix.to_string(), if prefix == "local" { rest.to_string() } else { raw_id.clone() }),
            None => (self.one_machine(a)?, raw_id.clone()),
        };
        let wait = int(a, "wait").unwrap_or(0).clamp(0, 600) as u64;
        let lines = int(a, "lines").unwrap_or(100).clamp(0, 5000) as u64;
        let r = self.router.call(&m, "bg_op", json!({
            "id": job_id,
            "input": a.get("input").filter(|v| !v.is_null()),
            "kill": flag(a, "kill"),
            "wait": wait,
            "lines": lines,
            "remove": flag(a, "remove"),
        }), wait + 30)?;

        let tid = r.get("id").and_then(Value::as_str).unwrap_or(&raw_id);
        let finished = r.get("state").and_then(Value::as_str) == Some("finished");
        let state = if !finished {
            r.get("state").and_then(Value::as_str).unwrap_or("?").to_string()
        } else if r.get("signal").is_some_and(|s| !s.is_null()) {
            format!("finished, signal {}", r["signal"].to_string().trim_matches('"'))
        } else {
            format!("finished, exit code {}", r.get("exit_code").unwrap_or(&Value::Null))
        };
        let out = clip(r.get("text").and_then(Value::as_str).unwrap_or("").trim_end_matches('\n'), MAX_OUTPUT);
        let notes: Vec<&str> = r.get("notes").and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let notes = if notes.is_empty() { String::new() } else { format!("; {}", notes.join("; ")) };
        text(format!("[{tid}: {state}{notes}]\n{}", if out.is_empty() { "(no output)" } else { &out }))
    }

    fn read(&self, a: &Value) -> Answer {
        let m = self.one_machine(a)?;
        let path = arg(a, "file_path").ok_or("file_path is required")?;
        let cwd = self.cwd_for(&m, None);
        if let Some(mime) = image_type(path) {
            let r = self.router.call(&m, "file_read", json!({
                "path": path,
                "cwd": cwd,
                "raw": true,
            }), RPC_TIMEOUT)?;
            let data = r.get("data").and_then(Value::as_str).unwrap_or("");
            return Ok((vec![json!({ "type": "image", "data": data, "mimeType": mime })], false));
        }
        let offset = int(a, "offset").unwrap_or(1).max(1);
        let limit = int(a, "limit").unwrap_or(2000).max(1);
        let r = self.router.call(&m, "file_read", json!({
            "path": path,
            "cwd": cwd,
            "offset": offset,
            "limit": limit,
            "raw": false,
        }), RPC_TIMEOUT)?;
        let shown_path = r.get("path").and_then(Value::as_str).unwrap_or(path);
        let body = r.get("text").and_then(Value::as_str).unwrap_or("");
        let total = r.get("lines").and_then(Value::as_i64).unwrap_or(0);
        if body.is_empty() {
            return text(if total == 0 {
                format!("[{shown_path}: empty file]")
            } else {
                format!("[{shown_path} has {total} lines; nothing at offset {offset}]")
            });
        }
        let first = r.get("first").and_then(Value::as_i64).unwrap_or(offset);
        let mut out: Vec<String> = body.strip_suffix('\n').unwrap_or(body).split('\n').enumerate()
            .map(|(i, line)| {
                let cut = cut_line(line);
                let note = if cut.len() < line.len() {
                    format!(" [... line cut at {MAX_LINE} characters]")
                } else {
                    String::new()
                };
                format!("{:6}\t{cut}{note}", first + i as i64)
            }).collect();
        let last = r.get("last").and_then(Value::as_i64).unwrap_or(first + out.len() as i64 - 1);
        if last < total {
            out.push(format!("[lines {first}-{last} of {total}; pass offset to read more]"));
        }
        text(clip(&out.join("\n"), 200_000))
    }

    fn write(&self, a: &Value) -> Answer {
        let m = self.one_machine(a)?;
        let path = arg(a, "file_path").ok_or("file_path is required")?;
        let content = a.get("content").and_then(Value::as_str).ok_or("content is required")?;
        let cwd = self.cwd_for(&m, None);
        let r = self.router.call(&m, "file_write", json!({
            "path": path,
            "cwd": cwd,
            "content": content,
        }), RPC_TIMEOUT)?;
        let bytes = r.get("bytes").and_then(Value::as_u64).unwrap_or(content.len() as u64);
        text(format!("Wrote {bytes} bytes to {m}:{}", r.get("path").and_then(Value::as_str).unwrap_or(path)))
    }

    fn edit(&self, a: &Value) -> Answer {
        let m = self.one_machine(a)?;
        let path = arg(a, "file_path").unwrap_or("");
        let (Some(old), Some(new)) = (a.get("old_string").and_then(Value::as_str),
                                      a.get("new_string").and_then(Value::as_str)) else {
            return Err("file_path, old_string and new_string are required".into());
        };
        if path.is_empty() {
            return Err("file_path, old_string and new_string are required".into());
        }
        if old == new {
            return Err("old_string and new_string are the same".into());
        }
        if old.is_empty() {
            return Err("old_string is empty; use Write to create a file".into());
        }
        let all = flag(a, "replace_all");
        let cwd = self.cwd_for(&m, None);
        let r = self.router.call(&m, "file_edit", json!({
            "path": path,
            "cwd": cwd,
            "old_string": old,
            "new_string": new,
            "replace_all": all,
        }), RPC_TIMEOUT)?;
        let shown = r.get("path").and_then(Value::as_str).unwrap_or(path);
        let count = r.get("count").and_then(Value::as_u64).unwrap_or(1);
        let times = if count > 1 { format!(" ({count} places)") } else { String::new() };
        text(format!("Edited {m}:{shown}{times}\n{}", edit_diff(old, new).join("\n")))
    }

    fn grep(&self, a: &Value) -> Answer {
        let m = self.one_machine(a)?;
        let pattern = arg(a, "pattern").ok_or("pattern is required")?;
        let path = arg(a, "path").unwrap_or(".");
        let mode = arg(a, "output_mode").unwrap_or("files_with_matches");
        let limit = int(a, "head_limit").unwrap_or(200).clamp(1, 2000) as usize;
        let cwd = self.cwd_for(&m, None);
        let r = self.router.call(&m, "grep", json!({
            "pattern": pattern,
            "path": path,
            "cwd": cwd,
            "output_mode": mode,
            "head_limit": limit,
            "ignore_case": flag(a, "ignore_case"),
            "multiline": flag(a, "multiline"),
            "glob": arg(a, "glob"),
            "type": arg(a, "type"),
            "context": int(a, "context"),
        }), 150)?;
        let lines: Vec<&str> = r.get("lines").and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if lines.is_empty() {
            return text("No matches found");
        }
        let mut shown = lines.iter().take(limit).map(|l| cut_line(l)).collect::<Vec<_>>().join("\n");
        if r.get("truncated").and_then(Value::as_bool).unwrap_or(false) || lines.len() > limit {
            shown.push_str(&format!("\n[more than {limit} lines; narrow the search or raise head_limit]"));
        }
        text(clip(&shown, MAX_OUTPUT))
    }

    fn glob(&self, a: &Value) -> Answer {
        let m = self.one_machine(a)?;
        let pattern = arg(a, "pattern").ok_or("pattern is required")?;
        let path = arg(a, "path").unwrap_or(".");
        let limit = 200usize;
        let cwd = self.cwd_for(&m, None);
        let r = self.router.call(&m, "glob", json!({
            "pattern": pattern,
            "path": path,
            "cwd": cwd,
            "limit": limit,
        }), 150)?;
        let files: Vec<&str> = r.get("files").and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if files.is_empty() {
            return text("No files found");
        }
        let mut shown = files.iter().take(limit).copied().collect::<Vec<_>>().join("\n");
        if r.get("truncated").and_then(Value::as_bool).unwrap_or(false) || files.len() > limit {
            shown.push_str(&format!("\n[more than {limit} files; narrow the pattern]"));
        }
        text(shown)
    }

    /// Start another local agent session bound to a machine, in an hc terminal.
    fn worker(&self, a: &Value) -> Answer {
        let mut task = arg(a, "task").ok_or("task is required")?.to_string();
        let m = self.one_machine(a)?;
        let agent = &self.cfg.agent;
        let cwd = arg(a, "cwd").or((m == self.cfg.machine).then_some(self.cfg.cwd.as_str()))
            .filter(|c| !c.is_empty())
            .ok_or("cwd is required for a machine other than this session's")?;
        // An interactive agent stops at its trust question in a folder it hasn't
        // seen. That dialog is the person's to answer, so refuse rather than
        // start a stuck worker.
        let cwd = remote::resolve_dir(&m, cwd)?;
        if !agents::trusted(agent, &project::shadow_dir(&m, &cwd)) {
            return Err(format!(
                "{m}:{cwd} has not been opened on this computer before, so a worker would stop \
                 at {agent}'s trust question. Ask the user to run `ra -a {agent} {m} {cwd}` once in a \
                 terminal and accept it; then start the worker again."));
        }
        if !transport::has_hc() {
            return Err(format!(
                "Worker needs `hc` (herdr-core) to open an interactive terminal on this computer; \
                 install it with: {}", hc::install_command()));
        }
        let name = arg(a, "name").map(str::to_string).unwrap_or_else(|| format!("w-{}", token()));
        let me = std::env::var("HC_TERMINAL_ID").ok().filter(|s| !s.is_empty());
        if let Some(me) = &me {
            task.push_str(&format!(
                "\n\nWhen done or stuck, report with a local shell command through the \
                 Bash tool with machine \"local\": hc send {me} \"<result or blocker>\". \
                 Do not start further workers."));
        }
        let ra = std::env::current_exe().map_err(|e| format!("cannot find ra: {e}"))?;
        let r = hc::json(&sv!["run", "--json", "--bg", "--name", name, "--label", "ra=worker",
                              "--label", format!("ra.machine={m}"), "--",
                              ra.display(), "-a", agent, m, cwd, task], None, RPC_TIMEOUT)?;
        let addr = r.get("address").and_then(Value::as_str).unwrap_or(&name);
        let mut out = format!(
            "Worker {name} started as local terminal {addr}, working on {m}:{cwd}. \
             It runs {agent} with this computer's login. Read it with BashOutput \
             (id \"{addr}\", machine \"local\"); wait with its wait argument.");
        if me.is_some() {
            out.push_str(" Its report will arrive as a message tagged <hc from=...>.");
        }
        if r.get("first_message").and_then(|f| f.get("sent")).and_then(Value::as_bool) == Some(false) {
            out.push_str(" Its first message was NOT sent: read its screen before resending.");
        }
        text(out)
    }

    /// Why a shared server refuses this call, if it does.
    fn refused(&self, name: &str, a: &Value) -> Option<String> {
        let share = self.cfg.share.as_ref()?;
        if name == "Worker" && !share.worker {
            return Some("Worker is not available on this shared server".into());
        }
        let bad: Vec<String> = self.machines_of(a).into_iter()
            .filter(|m| *m != self.cfg.machine && !share.also.contains(m)).collect();
        (!bad.is_empty()).then(|| format!(
            "machine {} is not shared; this server reaches {}", bad.join(", "),
            std::iter::once(&self.cfg.machine).chain(&share.also).cloned().collect::<Vec<_>>().join(", ")))
    }

    /// The tools this server offers.
    pub fn tools(&self) -> Value {
        let mut list = tools();
        if self.cfg.share.as_ref().is_some_and(|s| !s.worker) {
            if let Value::Array(items) = &mut list {
                items.retain(|t| t["name"] != "Worker");
            }
        }
        list
    }

    /// Run one tool; the MCP `tools/call` result.
    pub fn call(&self, name: &str, a: &Value) -> Value {
        let answer = if let Some(why) = self.refused(name, a) { Err(why) } else { match name {
            "Bash" => self.bash(a),
            "BashOutput" => self.bash_output(a),
            "Read" => self.read(a),
            "Write" => self.write(a),
            "Edit" => self.edit(a),
            "Grep" => self.grep(a),
            "Glob" => self.glob(a),
            "Worker" => self.worker(a),
            other => Err(format!("unknown tool {other}")),
        } };
        let (content, failed) = answer
            .unwrap_or_else(|e| (vec![json!({ "type": "text", "text": format!("Error: {e}") })], true));
        json!({ "content": content, "isError": failed })
    }

    pub fn instructions(&self) -> String {
        let place = format!("{}:{}", self.cfg.machine, if self.cfg.cwd.is_empty() { "~" } else { &self.cfg.cwd });
        if let Some(share) = &self.cfg.share {
            let mut s = format!("These tools act on {place}, a computer its owner shared with you \
                                 through ra. File paths and commands are on that machine. Use \
                                 Bash with run_in_background for anything slow and follow it with \
                                 BashOutput.");
            if !share.also.is_empty() {
                s.push_str(&format!(" Pass machine to reach one of: {}.", share.also.join(", ")));
            }
            return s;
        }
        format!("These tools act on {place}, reached through ra. File paths and commands are on \
                 that machine. Pass machine only to reach a different one; machine \"local\" is \
                 the user's own computer.")
    }
}

// -------------------------------------------------------------------- schemas

pub fn tools() -> Value {
    let machine = json!({ "type": "string",
        "description": "Machine name. Omit for this session's machine. \
                        \"local\" is the user's own computer." });
    let machines = json!({
        "description": "Machine name, or several (list or comma-separated) to run the \
                        same command on each in parallel. Omit for this session's machine.",
        "anyOf": [{ "type": "string" }, { "type": "array", "items": { "type": "string" } }] });
    json!([
        { "name": "Bash",
          "annotations": { "title": "Run a command", "readOnlyHint": false, "destructiveHint": true, "openWorldHint": true },
          "description": "Run a shell command on the target machine (login bash, or PowerShell on \
                          Windows). Each call starts in the project directory; the working directory \
                          does not carry over, so chain with && or pass cwd. Runs up to `timeout` \
                          seconds (default 120, max 600). For servers, builds, training or anything \
                          slow, set run_in_background and follow it with BashOutput.",
          "inputSchema": { "type": "object", "required": ["command"], "properties": {
              "command": { "type": "string" },
              "timeout": { "type": "integer", "description": "Seconds, default 120, max 600" },
              "run_in_background": { "type": "boolean" },
              "name": { "type": "string",
                        "description": "Name for a background job: a-z 0-9 - _, max 32" },
              "cwd": { "type": "string", "description": "Directory on the machine" },
              "machine": machines } } },
        { "name": "BashOutput",
          "annotations": { "title": "Follow a background command", "readOnlyHint": false, "destructiveHint": false, "openWorldHint": false },
          "description": "Follow a background command started by Bash or Worker: read its recent \
                          output and state. Optionally wait for it to finish first, send it a line \
                          of input, kill it, or remove it once finished. Use wait, never sleep.",
          "inputSchema": { "type": "object", "required": ["id"], "properties": {
              "id": { "type": "string", "description": "Address or name, e.g. a100/t7 or build" },
              "wait": { "type": "integer",
                        "description": "Wait up to this many seconds for it to finish (max 600)" },
              "lines": { "type": "integer", "description": "History lines, default 100" },
              "input": { "type": "string", "description": "Text to type, followed by enter" },
              "kill": { "type": "boolean" },
              "remove": { "type": "boolean", "description": "Remove it if it has finished" },
              "machine": machine } } },
        { "name": "Read",
          "annotations": { "title": "Read a file", "readOnlyHint": true, "openWorldHint": false },
          "description": "Read a file on the target machine, with line numbers. Paths are absolute \
                          or relative to the project directory. Reads 2000 lines by default; use \
                          offset and limit for more. PNG, JPG, GIF and WebP files come back as \
                          images.",
          "inputSchema": { "type": "object", "required": ["file_path"], "properties": {
              "file_path": { "type": "string" },
              "offset": { "type": "integer", "description": "First line, from 1" },
              "limit": { "type": "integer", "description": "Number of lines" },
              "machine": machine } } },
        { "name": "Write",
          "annotations": { "title": "Write a file", "readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false },
          "description": "Create or overwrite a file on the target machine, making missing folders. \
                          Prefer Edit for changes to an existing file.",
          "inputSchema": { "type": "object", "required": ["file_path", "content"], "properties": {
              "file_path": { "type": "string" },
              "content": { "type": "string" },
              "machine": machine } } },
        { "name": "Edit",
          "annotations": { "title": "Edit a file", "readOnlyHint": false, "destructiveHint": true, "openWorldHint": false },
          "description": "Replace exact text in a file on the target machine. old_string must match \
                          the file exactly and occur once, unless replace_all is set. Nothing is \
                          changed when it fails.",
          "inputSchema": { "type": "object", "required": ["file_path", "old_string", "new_string"],
                           "properties": {
              "file_path": { "type": "string" },
              "old_string": { "type": "string" },
              "new_string": { "type": "string" },
              "replace_all": { "type": "boolean" },
              "machine": machine } } },
        { "name": "Grep",
          "annotations": { "title": "Search file contents", "readOnlyHint": true, "openWorldHint": false },
          "description": "Search file contents on the target machine with a regular expression \
                          (ripgrep; grep -E where ripgrep is missing). output_mode: \
                          files_with_matches (default), content, or count.",
          "inputSchema": { "type": "object", "required": ["pattern"], "properties": {
              "pattern": { "type": "string" },
              "path": { "type": "string", "description": "File or directory, default the project" },
              "glob": { "type": "string", "description": "Only files matching, e.g. *.py" },
              "type": { "type": "string", "description": "ripgrep file type, e.g. py, rust" },
              "output_mode": { "type": "string", "enum": ["files_with_matches", "content", "count"] },
              "ignore_case": { "type": "boolean" },
              "multiline": { "type": "boolean" },
              "context": { "type": "integer", "description": "Lines around each match (content)" },
              "head_limit": { "type": "integer", "description": "Max lines, default 200" },
              "machine": machine } } },
        { "name": "Glob",
          "annotations": { "title": "Find files", "readOnlyHint": true, "openWorldHint": false },
          "description": "Find files by glob pattern on the target machine, newest first, e.g. \
                          **/*.py or src/**/*.ts.",
          "inputSchema": { "type": "object", "required": ["pattern"], "properties": {
              "pattern": { "type": "string" },
              "path": { "type": "string", "description": "Directory, default the project" },
              "machine": machine } } },
        { "name": "Worker",
          "annotations": { "title": "Start a worker agent", "readOnlyHint": false, "destructiveHint": false, "openWorldHint": true },
          "description": "Start another agent session (the same kind as this one) that works on a \
                          machine, for a task that can run in parallel with yours (for example the \
                          same change on another server). It runs on the user's computer with \
                          their login, in a terminal they can watch and take over. Give it one \
                          exact, self-contained task.",
          "inputSchema": { "type": "object", "required": ["task"], "properties": {
              "task": { "type": "string" },
              "machine": machine,
              "cwd": { "type": "string", "description": "Project directory on that machine" },
              "name": { "type": "string", "description": "a-z 0-9 - _, max 32" } } } }
    ])
}

// ------------------------------------------------------------------- protocol

/// Answer one JSON-RPC message; None for notifications and responses.
/// `tools/call` runs here too, so callers that must not block run it on a thread.
pub fn handle(server: &Server, msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned().filter(|id| !id.is_null())?;
    let method = msg.get("method").and_then(Value::as_str)?;
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let result = match method {
        "initialize" => {
            let version = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("2024-11-05");
            json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "ra", "version": crate::VERSION },
                "instructions": server.instructions() })
        }
        "tools/list" => json!({ "tools": server.tools() }),
        "ping" => json!({}),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(Value::Null);
            // A bug here must not take the session's tools down.
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| server.call(name, &args)))
                .unwrap_or_else(|_| json!({
                    "content": [{ "type": "text", "text": "ra mcp internal error" }],
                    "isError": true }))
        }
        other => return Some(json!({ "jsonrpc": "2.0", "id": id,
            "error": { "code": -32601, "message": format!("method not found: {other}") } })),
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

/// Serve MCP on stdin/stdout until stdin closes. Tool calls run side by side.
pub fn serve(cfg: Config) {
    serve_with_router(cfg, Arc::new(Router::new()));
}

/// Serve MCP on stdin/stdout using a custom `Router` (used by `--reverse` inside Brain sessions).
pub fn serve_with_router(cfg: Config, router: Arc<Router>) {
    let server = Arc::new(Server::with_router(cfg, router));
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let send = |out: &Mutex<std::io::Stdout>, msg: Value| {
        let mut out = out.lock().unwrap();
        let _ = writeln!(out, "{msg}");
        let _ = out.flush();
    };
    let mut calls = vec![];
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else { continue };
        if msg.get("method").and_then(Value::as_str) == Some("tools/call") {
            let (server, out) = (server.clone(), out.clone());
            calls.push(std::thread::spawn(move || {
                if let Some(reply) = handle(&server, &msg) {
                    send(&out, reply);
                }
            }));
            calls.retain(|c| !c.is_finished());
        } else if let Some(reply) = handle(&server, &msg) {
            send(&out, reply);
        }
    }
    for call in calls {
        let _ = call.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_keeps_both_ends() {
        assert_eq!(clip("short", 10), "short");
        let long: String = "a".repeat(40) + &"é".repeat(40) + &"z".repeat(40);
        let cut = clip(&long, 30);
        assert!(cut.starts_with(&"a".repeat(20)) && cut.ends_with(&"z".repeat(10)));
        assert!(cut.contains("[... 90 characters left out ...]"), "{cut}");
    }

    #[test]
    fn diff_of_an_edit() {
        assert_eq!(edit_diff("a\nb\nc", "a\nB\nc"), ["@@ -1,3 +1,3 @@", " a", "-b", "+B", " c"]);
        let old: String = (0..100).map(|i| format!("o{i}\n")).collect();
        let new: String = (0..100).map(|i| format!("n{i}\n")).collect();
        let d = edit_diff(&old, &new);
        assert_eq!(d.len(), 61);
        assert_eq!(d[60], "[... 141 more diff lines]");
    }

    #[test]
    fn arguments() {
        let a = json!({ "timeout": "30", "n": 0, "s": "", "b": true, "machine": "a, b,," });
        assert_eq!(int(&a, "timeout"), Some(30));
        assert_eq!(int(&a, "n"), None);
        assert_eq!(arg(&a, "s"), None);
        assert!(flag(&a, "b") && !flag(&a, "missing"));
        let s = Server::new(Config { machine: "m".into(), cwd: "/p".into(), agent: "claude".into(), share: None });
        assert_eq!(s.machines_of(&a), ["a", "b"]);
        assert_eq!(s.machines_of(&json!({})), ["m"]);
        assert_eq!(s.cwd_for("m", None), Some("/p"));
        assert_eq!(s.cwd_for("other", None), None);
        assert_eq!(s.cwd_for("local", Some("/x")), Some("/x"));
        assert_eq!(image_type("/a/B.PNG"), Some("image/png"));
        assert_eq!(tools().as_array().unwrap().len(), 8);
    }
}
