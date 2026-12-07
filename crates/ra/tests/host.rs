//! End-to-end tests of Phase 1 transports without `hc` (`RA_HC=/no/such/hc`):
//! - `ra host` (single-port HTTP `/health`, `/mcp` with Bearer token, and WSS `/ws`)
//! - `ra add` / `ra hosts` / `ra rm-host` / `ra ls --json` / `ra doctor`
//! - `ra mcp --machine <host>` over WebSocket (all tools + background jobs + reconnect)
//! - `--via` custom stdio transport
//! - `ssh://` transport via a real `RA_SSH` wrapper running `ra node --stdio`

#[allow(dead_code)]
mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use common::{Checks, RA};
use serde_json::{json, Value};

const NO_HC: &str = "/no/such/hc";
const TOKEN: &str = "phase1-secret-token-xyz";

struct Proc(Child);
impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn start_host(port: u16, work: &Path, home: &Path) -> (Proc, String) {
    let mut child = Command::new(RA)
        .args([
            "host", work.to_str().unwrap(),
            "--name", "gpu01",
            "--tunnel", "none",
            "--port", &port.to_string(),
            "--token", TOKEN,
        ])
        .env("RA_HOME", home)
        .env("RA_HC", NO_HC)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("ra host starts");
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut banner = String::new();
    while !banner.contains("mcp URL") {
        let mut line = String::new();
        assert!(out.read_line(&mut line).unwrap() > 0, "ra host exited early: {banner}");
        banner.push_str(&line);
    }
    // Keep draining stdout in background so the child never blocks on a full pipe.
    std::thread::spawn(move || {
        let mut sink = String::new();
        let _ = out.read_to_string(&mut sink);
    });
    (Proc(child), banner)
}

fn http_req(port: u16, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect to ra host");
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\
                           Content-Length: {}\r\n", body.len());
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    s.write_all(req.as_bytes()).unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let status = head.lines().next()
        .and_then(|l| l.split(' ').nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    (status, body.to_string())
}

struct McpClient {
    proc: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    id: u64,
}

impl McpClient {
    fn start(machine: &str, cwd: &str, home: &Path, extra_env: &[(&str, String)]) -> Self {
        let mut cmd = Command::new(RA);
        cmd.args(["mcp", "--machine", machine, "--cwd", cwd, "--agent", "claude"])
            .env("RA_HOME", home)
            .env("RA_HC", NO_HC)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut proc = cmd.spawn().expect("ra mcp starts");
        let stdin = proc.stdin.take().unwrap();
        let stdout = BufReader::new(proc.stdout.take().unwrap());
        Self { proc, stdin, stdout, id: 0 }
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        let msg = json!({ "jsonrpc": "2.0", "id": self.id, "method": method, "params": params });
        writeln!(self.stdin, "{msg}").unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).expect("JSON line")["result"].take()
    }

    fn call(&mut self, tool: &str, args: Value) -> (String, bool) {
        let r = self.rpc("tools/call", json!({ "name": tool, "arguments": args }));
        (r["content"][0]["text"].as_str().unwrap_or("").to_string(),
         r["isError"].as_bool().unwrap_or(false))
    }
}

#[test]
fn host_ws_http_and_cli_work_without_hc() {
    let port = free_port();
    let host_home = std::env::temp_dir().join(common::unique("ra-host-srv"));
    let client_home = std::env::temp_dir().join(common::unique("ra-host-cli"));
    let work = std::env::temp_dir().join(common::unique("ra-host-work"));
    std::fs::create_dir_all(work.join("sub/.git")).unwrap();
    std::fs::create_dir_all(work.join(".claude/skills/ship")).unwrap();
    std::fs::write(work.join(".claude/skills/ship/SKILL.md"), "---\nname: ship\n---\n\n# Ship\n").unwrap();
    std::fs::write(work.join("AGENTS.md"), "host rule: be sharp\n").unwrap();
    std::fs::create_dir_all(&host_home).unwrap();
    std::fs::create_dir_all(&client_home).unwrap();

    let (srv, banner) = start_host(port, &work, &host_home);
    let mut t = Checks::default();

    let uri = banner.lines()
        .find_map(|l| l.trim().strip_prefix("connect"))
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    t.check("host banner prints ra:// connect URI", uri.starts_with("ra://gpu01@127.0.0.1:"), &banner);

    // HTTP /health & /mcp share the same port as /ws.
    let (status, _) = http_req(port, "GET", "/health", &[], "");
    t.check("GET /health without token -> 401", status == 401, status);
    let bearer = format!("Bearer {TOKEN}");
    let (status, body) = http_req(port, "GET", "/health", &[("Authorization", &bearer)], "");
    let health: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    t.check("GET /health with Bearer token -> 200", status == 200 && health["ok"] == true && health["protocol"] == 1, (status, &body));

    let init_body = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "protocolVersion": "2025-06-18", "capabilities": {} } }).to_string();
    let (status, body) = http_req(port, "POST", "/mcp",
        &[("Content-Type", "application/json"), ("Authorization", &bearer)], &init_body);
    let init: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    t.check("POST /mcp with Bearer token works on same port",
            status == 200 && init["result"]["serverInfo"]["name"] == "ra", (status, &body));

    let run_cli = |args: &[&str]| {
        let out = Command::new(RA).args(args)
            .env("RA_HOME", &client_home).env("RA_HC", NO_HC)
            .stdin(Stdio::null()).output().expect("ra runs");
        (out.status.code().unwrap_or(-1),
         String::from_utf8_lossy(&out.stdout).trim().to_string(),
         String::from_utf8_lossy(&out.stderr).trim().to_string())
    };

    // Wrong token rejected at WS upgrade.
    let bad_uri = format!("ra://bad@127.0.0.1:{port}?token=wrong");
    let (code, _, err) = run_cli(&["add", &bad_uri]);
    t.check("ra add rejects wrong token (401)", code != 0 && err.contains("unauthorized"), (code, &err));

    // Valid URI adds machine, infers name, verifies ping, hides token in output.
    let (code, out, err) = run_cli(&["add", &uri]);
    t.check("ra add succeeds and hides token",
            code == 0 && out.contains("added gpu01") && !out.contains(TOKEN), (code, &out, &err));

    let (code, out, _) = run_cli(&["hosts"]);
    t.check("ra hosts lists gpu01 without leaking token",
            code == 0 && out.contains("gpu01\thost\t") && !out.contains(TOKEN), &out);

    let (code, out, _) = run_cli(&["ls", "--json"]);
    let ls: Value = serde_json::from_str(&out).unwrap_or(Value::Null);
    t.check("ra ls --json includes saved host with kind=host and no token",
            code == 0 && !out.contains(TOKEN)
            && ls["machines"].as_array().is_some_and(|m| m.iter().any(|x| x["name"] == "gpu01" && x["kind"] == "host")),
            &out);

    // dirs + init + dry-run over WebSocket without hc!
    let work_s = work.to_str().unwrap();
    let (code, out, err) = run_cli(&["dirs", "gpu01", work_s]);
    let dirs: Value = serde_json::from_str(&out).unwrap_or(Value::Null);
    t.check("ra dirs over WS lists git subdir",
            code == 0 && dirs["dirs"].as_array().is_some_and(|d| d.iter().any(|x| x["name"] == "sub" && x["git"] == true)),
            (&out, &err));

    let (code, out, err) = run_cli(&["init", "-a", "pi", "gpu01", work_s]);
    let shadow = std::path::PathBuf::from(&out);
    t.check("ra init over WS syncs skills and AGENTS.md",
            code == 0
            && std::fs::read_to_string(shadow.join("AGENTS.md")).unwrap_or_default().contains("host rule: be sharp")
            && std::fs::read_to_string(shadow.join(".claude/skills/ship/SKILL.md")).unwrap_or_default().contains("Remote skill at gpu01:"),
            (code, &out, &err));

    let (code, out, err) = run_cli(&["-n", "-a", "claude", "gpu01", work_s]);
    t.check("ra -n dry-run works for saved host without hc",
            code == 0 && out.contains("claude") && out.contains("ra-mcp.json"), (code, &out, &err));

    // Full MCP tool session over WS.
    let mut mcp = McpClient::start("gpu01", work_s, &client_home, &[]);
    let (out, e) = mcp.call("Write", json!({ "file_path": "hello.txt", "content": "one\ntwo\n" }));
    t.check("WS MCP Write", !e && out.contains("hello.txt"), &out);
    let (out, e) = mcp.call("Edit", json!({ "file_path": "hello.txt", "old_string": "two", "new_string": "TWO" }));
    t.check("WS MCP Edit", !e && out.contains("+TWO"), &out);
    let (out, e) = mcp.call("Read", json!({ "file_path": "hello.txt" }));
    t.check("WS MCP Read", !e && out.contains("2\tTWO"), &out);
    let (out, e) = mcp.call("Bash", json!({ "command": "echo ws-ok && cat hello.txt" }));
    t.check("WS MCP Bash", !e && out.contains("ws-ok") && out.contains("TWO"), &out);
    let (out, e) = mcp.call("Grep", json!({ "pattern": "TWO" }));
    t.check("WS MCP Grep", !e && out.contains("hello.txt"), &out);
    let (out, e) = mcp.call("Glob", json!({ "pattern": "*.txt" }));
    t.check("WS MCP Glob", !e && out.contains("hello.txt"), &out);

    let (out, e) = mcp.call("Bash", json!({ "command": "echo bg-ws; exit 4", "run_in_background": true, "name": "wsjob" }));
    t.check("WS MCP background start", !e && out.contains("wsjob"), &out);
    let (out, e) = mcp.call("BashOutput", json!({ "id": "wsjob", "wait": 10, "remove": true }));
    t.check("WS MCP BashOutput", !e && out.contains("bg-ws") && out.contains("exit code 4") && out.contains("removed"), &out);

    // Transparent reconnect: restart host on the same port + token, reuse the SAME MCP session!
    drop(srv);
    std::thread::sleep(std::time::Duration::from_millis(50));
    let (_srv2, _) = start_host(port, &work, &host_home);
    // First call after restart may either reconnect immediately or fail the stale socket once;
    // the following call MUST succeed cleanly on the reconnected WS.
    let _ = mcp.call("Read", json!({ "file_path": "hello.txt" }));
    let (out, e) = mcp.call("Read", json!({ "file_path": "hello.txt" }));
    t.check("WS MCP transparently reconnects after host restart", !e && out.contains("2\tTWO"), &out);

    drop(mcp.stdin);
    let _ = mcp.proc.wait();

    let (code, out, err) = run_cli(&["rm-host", "gpu01"]);
    t.check("ra rm-host removes saved host", code == 0 && out.contains("removed host gpu01"), (code, &out, &err));

    let _ = std::fs::remove_dir_all(&host_home);
    let _ = std::fs::remove_dir_all(&client_home);
    let _ = std::fs::remove_dir_all(&work);
    t.done();
}

#[test]
fn via_and_ssh_transports_work_end_to_end() {
    let home = std::env::temp_dir().join(common::unique("ra-via-home"));
    let work = std::env::temp_dir().join(common::unique("ra-via-work"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let work_s = work.to_str().unwrap();

    // 1. --via transport pointing at our own `ra node --stdio`.
    let via_cmd = format!("{RA} node --stdio");
    let run_cli = |args: &[&str], extra_env: &[(&str, String)]| {
        let mut cmd = Command::new(RA);
        cmd.args(args).env("RA_HOME", &home).env("RA_HC", NO_HC).stdin(Stdio::null());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let out = cmd.output().expect("ra runs");
        (out.status.code().unwrap_or(-1),
         String::from_utf8_lossy(&out.stdout).trim().to_string(),
         String::from_utf8_lossy(&out.stderr).trim().to_string())
    };
    let mut t = Checks::default();

    let (code, out, err) = run_cli(&["add", "via-box", "--via", &via_cmd], &[]);
    t.check("ra add --via registers and pings", code == 0 && out.contains("added via-box (via:"), (code, &out, &err));

    let mut mcp = McpClient::start("via-box", work_s, &home, &[]);
    let (out, e) = mcp.call("Write", json!({ "file_path": "via.txt", "content": "via-ok\n" }));
    t.check("--via MCP Write", !e && out.contains("via.txt"), &out);
    let (out, e) = mcp.call("Read", json!({ "file_path": "via.txt" }));
    t.check("--via MCP Read", !e && out.contains("via-ok"), &out);
    drop(mcp.stdin);
    let _ = mcp.proc.wait();

    // 2. ssh:// transport tested with a real shell wrapper (`RA_SSH`) that executes the remote command locally.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let fake_ssh = home.join("fake-ssh");
        let ra_dir = Path::new(RA).parent().unwrap().display();
        let script = format!(
            "#!/bin/sh\n\
             # Execute the last argument (the remote command) with our compiled ra on PATH.\n\
             for last; do :; done\n\
             export PATH=\"{ra_dir}:$PATH\"\n\
             exec sh -c \"$last\"\n"
        );
        std::fs::write(&fake_ssh, script).unwrap();
        std::fs::set_permissions(&fake_ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = [("RA_SSH", fake_ssh.display().to_string())];

        let (code, out, err) = run_cli(&["add", "ssh-box", "ssh://tester@fakehost:2222"], &env);
        t.check("ra add ssh:// connects via RA_SSH and pings",
                code == 0 && out.contains("added ssh-box (ssh: ssh://tester@fakehost:2222)"), (code, &out, &err));

        let mut mcp = McpClient::start("ssh-box", work_s, &home, &env);
        let (out, e) = mcp.call("Bash", json!({ "command": "echo ssh-transport-ok" }));
        t.check("ssh:// MCP Bash", !e && out.contains("ssh-transport-ok"), &out);
        let (out, e) = mcp.call("Read", json!({ "file_path": "via.txt" }));
        t.check("ssh:// MCP Read", !e && out.contains("via-ok"), &out);
        drop(mcp.stdin);
        let _ = mcp.proc.wait();
    }

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&work);
    t.done();
}
