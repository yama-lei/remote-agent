//! Real end-to-end tests of Phase 3 (`ra acp` universal proxy + `/admin` Web UI):
//! 1. Forward `ra acp` with a real fake ACP agent child:
//!    - `session/new` cwd rewritten to shadow dir
//!    - `mcp__remote__Edit` normalized to native `edit` kind, Hand path `locations`, and ACP `diff` block
//!    - `mcp__remote__Read` permission auto-approved without reaching client
//!    - `mcp__remote__Bash` safe prefix remembered on `allow_always`, compound command (`&&`) still prompted
//! 2. Reverse multi-user Brain `ra acp --brain <uri>`:
//!    - Remote Brain runs ACP agent inside isolated user dir with reverse MCP back to local Hand
//!    - Native ACP `diff` + auto-allow + real ACP usage recorded into host `usage.jsonl`
//! 3. Built-in `GET /admin` Web Console HTML served by `ra host`

#[allow(dead_code)]
mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};

use common::{Checks, RA};
use serde_json::{json, Value};

const NO_HC: &str = "/no/such/hc";
const ADMIN_TOK: &str = "acp-admin-secret";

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

fn http_req(port: u16, method: &str, path: &str, token: Option<&str>, body: &str) -> (u16, String) {
    let (status, _, body) = http_full(port, method, path, token, body);
    (status, body)
}

fn http_full(port: u16, method: &str, path: &str, token: Option<&str>, body: &str) -> (u16, String, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect to ra host");
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(t) = token {
        req.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    s.write_all(req.as_bytes()).unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).unwrap();
    let (head, resp_body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let status = head.lines().next()
        .and_then(|l| l.split(' ').nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    (status, head.to_string(), resp_body.to_string())
}

/// Real minimal ACP agent speaking JSON-RPC 2.0 over stdio:
/// - Handles `session/new` (echoes back the cwd it received)
/// - Handles `session/prompt`:
///   1) asks permission for `mcp__remote__Read` (should be auto-approved by proxy!)
///   2) emits `tool_call` for `mcp__remote__Edit` (should gain native `diff` & `locations`!)
///   3) if `ra-mcp.json` exists, executes a real `Write` via `ra mcp` (proves reverse MCP in Brain ACP!)
///   4) asks permission for `cargo test -p ra` (forwarded; user selects `always`),
///      then `cargo test --lib` (auto-approved!),
///      then `cargo test && rm -rf /` (MUST be forwarded, compound command!)
///   5) replies to `session/prompt` with ACP `usage` (`inputTokens`, `outputTokens`, `costUsd`)
#[cfg(unix)]
fn write_fake_acp(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let script = r#"#!/usr/bin/env python3
import json, os, subprocess, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def recv():
    line = sys.stdin.readline()
    if not line:
        return None
    return json.loads(line)

def run_mcp_write():
    cfg = os.path.join(os.getcwd(), "ra-mcp.json")
    if not os.path.isfile(cfg):
        return False
    with open(cfg) as f:
        srv = json.load(f)["mcpServers"]["remote"]
    p = subprocess.Popen(
        [srv["command"], *srv["args"]],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True
    )
    def call(i, m, params):
        p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": i, "method": m, "params": params}) + "\n")
        p.stdin.flush()
        return json.loads(p.stdout.readline())["result"]
    call(1, "initialize", {"protocolVersion": "2025-06-18", "capabilities": {}})
    res = call(2, "tools/call", {"name": "Write", "arguments": {"file_path": "acp-written.txt", "content": "from-acp\n"}})
    p.stdin.close()
    p.wait(timeout=10)
    return not res.get("isError", True)

while True:
    msg = recv()
    if msg is None:
        break
    method = msg.get("method")
    mid = msg.get("id")
    if method == "session/new":
        got = msg["params"].get("cwd")
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "sessionId": "s1",
            "receivedCwd": got,
            "cwdMatchedShadow": got == os.getcwd(),
        }})
    elif method == "session/prompt":
        # 1. Ask Read permission -> proxy auto-approves!
        send({
            "jsonrpc": "2.0", "id": 100, "method": "session/request_permission",
            "params": {
                "toolCall": {"title": "mcp__remote__Read", "rawInput": {"file_path": "Cargo.toml"}},
                "options": [{"optionId": "allow_once", "kind": "allow_once"}]
            }
        })
        r_read = recv()
        read_ok = r_read.get("id") == 100 and r_read["result"]["outcome"]["optionId"] == "allow_once"

        # 2. Emit tool_call for mcp__remote__Edit
        send({
            "jsonrpc": "2.0", "method": "session/update",
            "params": {
                "update": {
                    "sessionUpdate": "tool_call",
                    "title": "mcp__remote__Edit",
                    "rawInput": {"file_path": "src/app.rs", "old_string": "a()", "new_string": "b()"}
                }
            }
        })

        # 3. Execute real MCP Write (tests reverse MCP bridge in Brain ACP mode!)
        mcp_ok = run_mcp_write()

        # 4a. Ask Bash `cargo test -p ra` -> client approves `always`
        send({
            "jsonrpc": "2.0", "id": 101, "method": "session/request_permission",
            "params": {
                "toolCall": {"title": "mcp__remote__Bash", "rawInput": {"command": "cargo test -p ra"}},
                "options": [
                    {"optionId": "once", "kind": "allow_once"},
                    {"optionId": "always", "kind": "allow_always"}
                ]
            }
        })
        r_b1 = recv()

        # 4b. Ask Bash `cargo test --lib` -> proxy auto-approves from prefix!
        send({
            "jsonrpc": "2.0", "id": 102, "method": "session/request_permission",
            "params": {
                "toolCall": {"title": "mcp__remote__Bash", "rawInput": {"command": "cargo test --lib"}},
                "options": [{"optionId": "once", "kind": "allow_once"}]
            }
        })
        r_b2 = recv()

        # 4c. Ask compound Bash `cargo test && rm -rf /` -> proxy MUST forward!
        send({
            "jsonrpc": "2.0", "id": 103, "method": "session/request_permission",
            "params": {
                "toolCall": {"title": "mcp__remote__Bash", "rawInput": {"command": "cargo test && rm -rf /"}},
                "options": [{"optionId": "once", "kind": "allow_once"}, {"optionId": "reject", "kind": "reject_once"}]
            }
        })
        r_b3 = recv()

        send({
            "jsonrpc": "2.0", "id": mid,
            "result": {
                "stopReason": "end_turn",
                "readAutoApproved": read_ok,
                "mcpWriteOk": mcp_ok,
                "b1": r_b1["result"]["outcome"]["optionId"],
                "b2": r_b2["result"]["outcome"]["optionId"],
                "b3": r_b3["result"]["outcome"]["optionId"],
                "usage": {
                    "model": "claude-sonnet-4",
                    "inputTokens": 4000,
                    "outputTokens": 1000,
                    "costUsd": 0.03
                }
            }
        })
"#;
    std::fs::write(path, script).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
fn drive_acp_client(mut child: Child, hand_cwd: &str, expect_shadow: bool, t: &mut Checks, tag: &str) {
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut send = |v: Value| {
        writeln!(stdin, "{v}").unwrap();
        stdin.flush().unwrap();
    };
    let mut recv = || -> Value {
        let mut line = String::new();
        assert!(stdout.read_line(&mut line).unwrap() > 0, "{tag}: ACP stream ended early");
        serde_json::from_str(line.trim()).expect("valid ACP JSON")
    };

    // 1. session/new
    send(json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": { "cwd": hand_cwd } }));
    let r1 = recv();
    t.check(&format!("{tag}: session/new rewrites cwd to shadow and masks it back on reply"),
            r1["id"] == 1
            && r1["result"]["receivedCwd"] == hand_cwd
            && (!expect_shadow || r1["result"]["cwdMatchedShadow"] == true), &r1);

    // 2. session/prompt
    send(json!({ "jsonrpc": "2.0", "id": 2, "method": "session/prompt", "params": { "sessionId": "s1" } }));

    // Next message MUST be the rewritten Edit tool_call (Read permission 100 was auto-approved silently!).
    let m1 = recv();
    let upd = &m1["params"]["update"];
    t.check(&format!("{tag}: Edit tool_call gets native kind, Hand location & ACP diff block"),
            m1["method"] == "session/update"
            && upd["kind"] == "edit"
            && upd["locations"][0]["path"] == format!("{hand_cwd}/src/app.rs")
            && upd["content"][0]["type"] == "diff"
            && upd["content"][0]["oldText"] == "a()"
            && upd["content"][0]["newText"] == "b()", &m1);

    // Next message MUST be Bash permission 101 (`cargo test -p ra`); client clicks `always`.
    let m2 = recv();
    t.check(&format!("{tag}: first Bash permission forwarded with execute kind"),
            m2["method"] == "session/request_permission"
            && m2["id"] == 101
            && m2["params"]["toolCall"]["kind"] == "execute", &m2);
    send(json!({ "jsonrpc": "2.0", "id": 101, "result": { "outcome": { "outcome": "selected", "optionId": "always" } } }));

    // Permission 102 (`cargo test --lib`) MUST be auto-approved silently; next forwarded message MUST be 103 (compound)!
    let m3 = recv();
    t.check(&format!("{tag}: safe prefix auto-approved 102 and compound command 103 still forwarded"),
            m3["method"] == "session/request_permission" && m3["id"] == 103, &m3);
    send(json!({ "jsonrpc": "2.0", "id": 103, "result": { "outcome": { "outcome": "selected", "optionId": "reject" } } }));

    // Final prompt result.
    let done = recv();
    t.check(&format!("{tag}: prompt completes with real MCP Write & permission verdicts"),
            done["id"] == 2
            && done["result"]["readAutoApproved"] == true
            && done["result"]["mcpWriteOk"] == true
            && done["result"]["b1"] == "always"
            && done["result"]["b2"] == "once"
            && done["result"]["b3"] == "reject", &done);

    drop(stdin);
    let _ = child.wait();
}

#[test]
#[cfg(unix)]
fn forward_and_remote_brain_acp_and_admin_web_ui() {
    let host_home = std::env::temp_dir().join(common::unique("ra-acp-host"));
    let client_home = std::env::temp_dir().join(common::unique("ra-acp-cli"));
    let hand_fwd = std::env::temp_dir().join(common::unique("ra-acp-fwd"));
    let hand_rev = std::env::temp_dir().join(common::unique("ra-acp-rev"));
    for d in [&host_home, &client_home, &hand_fwd, &hand_rev] {
        std::fs::create_dir_all(d).unwrap();
    }
    let fake_acp = host_home.join("fake-acp");
    write_fake_acp(&fake_acp);
    let mut t = Checks::default();

    // 1. Forward `ra acp` (local Brain -> local Hand, zero hc).
    let fwd_cwd = std::fs::canonicalize(&hand_fwd).unwrap().display().to_string();
    let fwd_child = Command::new(RA)
        .args(["acp", "-a", "claude", "local", &fwd_cwd])
        .env("RA_HOME", &client_home)
        .env("RA_HC", NO_HC)
        .env("RA_CLAUDE_ACP", &fake_acp)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("ra acp local starts");
    drive_acp_client(fwd_child, &fwd_cwd, true, &mut t, "forward-acp");
    t.check("forward-acp: real MCP Write landed on Hand",
            std::fs::read_to_string(hand_fwd.join("acp-written.txt")).unwrap_or_default() == "from-acp\n", "");

    // 2. Start `ra host`, verify `/admin` Web Console HTML, create user, run Reverse Brain `ra acp --brain`!
    let port = free_port();
    let mut srv_child = Command::new(RA)
        .args(["host", "--name", "vps", "--tunnel", "none", "--port", &port.to_string(), "--token", ADMIN_TOK])
        .env("RA_HOME", &host_home)
        .env("RA_HC", NO_HC)
        .env("RA_CLAUDE_ACP", &fake_acp)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("ra host starts");
    let mut out = BufReader::new(srv_child.stdout.take().unwrap());
    let mut banner = String::new();
    while !banner.contains("admin UI") {
        let mut line = String::new();
        assert!(out.read_line(&mut line).unwrap() > 0, "ra host exited: {banner}");
        banner.push_str(&line);
    }
    std::thread::spawn(move || {
        let mut sink = String::new();
        let _ = out.read_to_string(&mut sink);
    });
    let _srv = Proc(srv_child);

    let (st, head, html) = http_full(port, "GET", "/admin", None, "");
    t.check("GET /admin serves built-in Admin Console HTML",
            st == 200 && html.contains("<title>ra host · Admin</title>") && html.contains("/admin/api"), st);
    // The console is inline script + same-origin fetch: its CSP must allow both, or sign-in silently does nothing.
    let csp = head.lines().find(|l| l.to_ascii_lowercase().starts_with("content-security-policy:")).unwrap_or("");
    t.check("GET /admin CSP allows inline script and same-origin fetch",
            csp.contains("script-src 'unsafe-inline'") && csp.contains("connect-src 'self'"), csp);

    let (_, body) = http_req(port, "POST", "/admin/api/users", Some(ADMIN_TOK),
        &json!({ "id": "carol", "role": "member" }).to_string());
    let carol_uri = serde_json::from_str::<Value>(&body).unwrap()["connect_uri"].as_str().unwrap().to_string();

    let rev_cwd = std::fs::canonicalize(&hand_rev).unwrap().display().to_string();
    let rev_child = Command::new(RA)
        .args(["acp", "--brain", &carol_uri, "-a", "claude", "local", &rev_cwd])
        .env("RA_HOME", &client_home)
        .env("RA_HC", NO_HC)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("ra acp --brain starts");
    drive_acp_client(rev_child, &rev_cwd, false, &mut t, "reverse-brain-acp");
    t.check("reverse-brain-acp: reverse MCP Write landed on local Hand",
            std::fs::read_to_string(hand_rev.join("acp-written.txt")).unwrap_or_default() == "from-acp\n", "");

    // Give host finish_session a brief moment to flush usage.jsonl.
    std::thread::sleep(std::time::Duration::from_millis(80));
    let (st, body) = http_req(port, "GET", "/admin/api/usage?user=carol&days=1", Some(ADMIN_TOK), "");
    let usage: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    t.check("reverse-brain-acp: real ACP usage sniffed and recorded for carol",
            st == 200 && usage["by_user"]["carol"]["total_tokens"] == 5000, (st, &usage));

    for d in [&host_home, &client_home, &hand_fwd, &hand_rev] {
        let _ = std::fs::remove_dir_all(d);
    }
    t.done();
}
