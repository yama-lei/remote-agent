//! Real end-to-end tests of Phase 2:
//! - Multi-user auth, role enforcement (member cannot direct-exec on VPS or hit /admin/api)
//! - Per-user isolated runtime & workspace directories
//! - Account pool (OAuth profile + API key credential injection + load balancing)
//! - Reverse Brain -> Hand MCP tunneling over the same WebSocket (`Write`, `Edit`, `Read`, `Bash`)
//! - Real transcript usage accounting & daily budget quota enforcement
//! - 3-way Brain -> Client -> Third Hand routing + `ra exec`

#[allow(dead_code)]
mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};

use common::{Checks, RA};
use serde_json::{json, Value};

const NO_HC: &str = "/no/such/hc";
const ADMIN_TOK: &str = "admin-bootstrap-secret";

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
    (status, resp_body.to_string())
}

/// Stand-in coding agent on the Brain host:
/// 1. Reads `--mcp-config <path>` and launches the real `ra mcp --reverse ...` child.
/// 2. Calls Write, Edit, Read, and Bash through MCP (which tunnel back to the user's Hand!).
/// 3. Writes a real Claude-format `.jsonl` transcript with token/cost usage into `$CLAUDE_CONFIG_DIR`.
/// 4. Prints a JSON report on stdout so the test can verify isolation & credential injection.
#[cfg(unix)]
fn write_fake_claude(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let script = r#"#!/usr/bin/env python3
import json, os, subprocess, sys

args = sys.argv[1:]
cfg_path = None
for i, a in enumerate(args):
    if a == "--mcp-config" and i + 1 < len(args):
        cfg_path = args[i + 1]
assert cfg_path and os.path.isfile(cfg_path), f"missing mcp config: {args}"
with open(cfg_path) as f:
    srv = json.load(f)["mcpServers"]["remote"]

proc = subprocess.Popen(
    [srv["command"], *srv["args"]],
    stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True
)

req_id = 0
def call(method, params):
    global req_id
    req_id += 1
    proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": req_id, "method": method, "params": params}) + "\n")
    proc.stdin.flush()
    line = proc.stdout.readline()
    return json.loads(line)["result"]

call("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}})
w = call("tools/call", {"name": "Write", "arguments": {"file_path": "from-brain.txt", "content": "hello\nworld\n"}})
e = call("tools/call", {"name": "Edit", "arguments": {"file_path": "from-brain.txt", "old_string": "world", "new_string": "BRAIN"}})
r = call("tools/call", {"name": "Read", "arguments": {"file_path": "from-brain.txt"}})
b = call("tools/call", {"name": "Bash", "arguments": {"command": "echo hand-bash-ok"}})
proc.stdin.close()
proc.wait(timeout=10)

cfg_dir = os.environ.get("CLAUDE_CONFIG_DIR", "")
has_oauth = bool(cfg_dir) and os.path.isfile(os.path.join(cfg_dir, ".credentials.json"))
api_key = os.environ.get("ANTHROPIC_API_KEY", "")

# Write a real transcript with usage so ra host's usage scanner records it.
if cfg_dir:
    pdir = os.path.join(cfg_dir, "projects", "demo")
    os.makedirs(pdir, exist_ok=True)
    with open(os.path.join(pdir, "session.jsonl"), "w") as f:
        f.write(json.dumps({
            "type": "assistant",
            "message": {
                "model": "claude-sonnet-4",
                "usage": {"input_tokens": 10000, "output_tokens": 2000, "cache_read_input_tokens": 500}
            }
        }) + "\n")
        f.write(json.dumps({"type": "result", "costUSD": 0.06}) + "\n")

report = {
    "user": os.environ.get("RA_BRAIN_USER", ""),
    "account": os.environ.get("RA_BRAIN_ACCOUNT", ""),
    "claude_config_dir": cfg_dir,
    "cwd": os.getcwd(),
    "has_oauth": has_oauth,
    "api_key": api_key,
    "write_err": w.get("isError"),
    "edit_err": e.get("isError"),
    "read_text": r["content"][0]["text"],
    "bash_text": b["content"][0]["text"],
}
print("REPORT:" + json.dumps(report), flush=True)
"#;
    std::fs::write(path, script).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
#[cfg(unix)]
fn multi_user_brain_pool_usage_and_3way() {
    let port = free_port();
    let host_home = std::env::temp_dir().join(common::unique("ra-brain-host"));
    let client_home = std::env::temp_dir().join(common::unique("ra-brain-cli"));
    let alice_hand = std::env::temp_dir().join(common::unique("ra-alice-hand"));
    let bob_hand = std::env::temp_dir().join(common::unique("ra-bob-hand"));
    let third_hand = std::env::temp_dir().join(common::unique("ra-third-hand"));
    for d in [&host_home, &client_home, &alice_hand, &bob_hand, &third_hand] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(alice_hand.join("AGENTS.md"), "alice local rule\n").unwrap();

    let fake_claude = host_home.join("fake-claude");
    write_fake_claude(&fake_claude);

    // Start Brain host with bootstrap admin token and our fake-claude as RA_CLAUDE.
    let mut child = Command::new(RA)
        .args(["host", "--name", "vps", "--tunnel", "none", "--port", &port.to_string(), "--token", ADMIN_TOK])
        .env("RA_HOME", &host_home)
        .env("RA_HC", NO_HC)
        .env("RA_CLAUDE", &fake_claude)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("ra host starts");
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut banner = String::new();
    while !banner.contains("admin") {
        let mut line = String::new();
        assert!(out.read_line(&mut line).unwrap() > 0, "ra host exited: {banner}");
        banner.push_str(&line);
    }
    std::thread::spawn(move || {
        let mut sink = String::new();
        let _ = out.read_to_string(&mut sink);
    });
    let _srv = Proc(child);
    let mut t = Checks::default();

    // 1. Provision two member users + two pool accounts via Admin HTTP API.
    let (st, body) = http_req(port, "POST", "/admin/api/users", Some(ADMIN_TOK),
        &json!({ "id": "alice", "role": "member", "daily_limit_usd": 0.05, "max_concurrent": 2 }).to_string());
    let alice_res: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    let alice_tok = alice_res["token"].as_str().unwrap_or("").to_string();
    let alice_uri = alice_res["connect_uri"].as_str().unwrap_or("").to_string();
    t.check("admin API creates alice with connect_uri",
            st == 201 && alice_tok.starts_with("usr_") && alice_uri.starts_with("ra://alice@127.0.0.1:"),
            (st, &body));

    let (st, body) = http_req(port, "POST", "/admin/api/users", Some(ADMIN_TOK),
        &json!({ "id": "bob", "role": "member", "daily_limit_usd": 10.0 }).to_string());
    let bob_res: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    let bob_uri = bob_res["connect_uri"].as_str().unwrap_or("").to_string();
    t.check("admin API creates bob", st == 201 && !bob_uri.is_empty(), (st, &body));

    // Member cannot access Admin API or direct host /mcp.
    let (st, _) = http_req(port, "GET", "/admin/api/users", Some(&alice_tok), "");
    t.check("member blocked from /admin/api (403)", st == 403, st);
    let (st, _) = http_req(port, "POST", "/mcp", Some(&alice_tok),
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }).to_string());
    t.check("member blocked from direct host /mcp (403)", st == 403, st);

    // Member cannot run direct host exec over WS.
    let exec_out = Command::new(RA)
        .args(["exec", &alice_uri, "echo nope"])
        .env("RA_HOME", &client_home).env("RA_HC", NO_HC)
        .output().unwrap();
    t.check("member blocked from direct host exec over WS",
            !exec_out.status.success()
            && String::from_utf8_lossy(&exec_out.stderr).contains("forbidden"),
            String::from_utf8_lossy(&exec_out.stderr));

    // Add 2 accounts to the pool: 1 OAuth profile + 1 API key.
    let (st, _) = http_req(port, "POST", "/admin/api/accounts", Some(ADMIN_TOK),
        &json!({ "id": "claude-oauth-1", "agent": "claude", "kind": "oauth" }).to_string());
    t.check("admin API adds OAuth pool account", st == 201, st);
    std::fs::write(host_home.join("host/accounts/claude-oauth-1/.credentials.json"), r#"{"oauth":"ok"}"#).unwrap();

    let (st, _) = http_req(port, "POST", "/admin/api/accounts", Some(ADMIN_TOK),
        &json!({ "id": "claude-api-1", "agent": "claude", "kind": "api_key", "api_key": "sk-pool-test" }).to_string());
    t.check("admin API adds API-key pool account", st == 201, st);

    // 2. Alice runs reverse Brain -> local Hand session!
    let run_brain = |brain_uri: &str, hand: &str, dir: &Path| {
        let out = Command::new(RA)
            .args(["--brain", brain_uri, "--stdio", "-a", "claude", hand, dir.to_str().unwrap()])
            .env("RA_HOME", &client_home)
            .env("RA_HC", NO_HC)
            .stdin(Stdio::null())
            .output()
            .expect("ra --brain runs");
        (out.status.code().unwrap_or(-1),
         String::from_utf8_lossy(&out.stdout).to_string(),
         String::from_utf8_lossy(&out.stderr).to_string())
    };
    let parse_report = |stdout: &str| -> Value {
        stdout.lines()
            .find_map(|l| l.strip_prefix("REPORT:"))
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .unwrap_or(Value::Null)
    };

    let (code, stdout, stderr) = run_brain(&alice_uri, "local", &alice_hand);
    let rep_a = parse_report(&stdout);
    t.check("alice reverse brain session succeeds and runs MCP tools on alice's local hand",
            code == 0
            && rep_a["user"] == "alice"
            && rep_a["write_err"] == false
            && rep_a["edit_err"] == false
            && rep_a["read_text"].as_str().is_some_and(|s| s.contains("2\tBRAIN"))
            && rep_a["bash_text"].as_str().is_some_and(|s| s.contains("hand-bash-ok"))
            && std::fs::read_to_string(alice_hand.join("from-brain.txt")).unwrap_or_default() == "hello\nBRAIN\n",
            (code, &rep_a, &stderr));
    t.check("alice gets isolated runtime dir and valid pool credential",
            rep_a["claude_config_dir"].as_str().is_some_and(|d| d.contains("users/alice/runtime/claude"))
            && (rep_a["has_oauth"] == true || rep_a["api_key"] == "sk-pool-test"),
            &rep_a);
    let alice_acct = rep_a["account"].as_str().unwrap_or("").to_string();

    // 3. Bob runs reverse Brain -> local Hand session (isolated from Alice + gets the other pool account!).
    let (code, stdout, stderr) = run_brain(&bob_uri, "local", &bob_hand);
    let rep_b = parse_report(&stdout);
    t.check("bob reverse brain session isolated from alice and load-balanced to other pool account",
            code == 0
            && rep_b["user"] == "bob"
            && rep_b["claude_config_dir"].as_str().is_some_and(|d| d.contains("users/bob/runtime/claude"))
            && rep_b["account"].as_str().unwrap_or("") != alice_acct
            && std::fs::read_to_string(bob_hand.join("from-brain.txt")).unwrap_or_default() == "hello\nBRAIN\n",
            (code, &rep_b, &stderr));

    // 4. Verify real usage accounting via Admin API & CLI.
    let (st, body) = http_req(port, "GET", "/admin/api/usage?days=1", Some(ADMIN_TOK), "");
    let usage: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    t.check("admin API usage ledger records alice & bob tokens and costs across both pool accounts",
            st == 200
            && usage["by_user"]["alice"]["total_tokens"] == 12500
            && usage["by_user"]["bob"]["total_tokens"] == 12500
            && usage["by_account"]["claude-oauth-1"]["sessions"] == 1
            && usage["by_account"]["claude-api-1"]["sessions"] == 1,
            (st, &usage));

    // 5. Alice exceeded her $0.05 daily budget ($0.06 spent) -> next session blocked!
    let (code, _, stderr) = run_brain(&alice_uri, "local", &alice_hand);
    t.check("alice blocked after exceeding daily USD quota",
            code != 0 && stderr.contains("daily budget exceeded"), (code, &stderr));

    // 6. 3-way routing: Client -> Brain (Bob on VPS) -> Third Hand (via-box)!
    let via_cmd = format!("{RA} node --stdio");
    let add_out = Command::new(RA)
        .args(["add", "third-box", "--via", &via_cmd])
        .env("RA_HOME", &client_home).env("RA_HC", NO_HC)
        .output().unwrap();
    t.check("register third-box via transport", add_out.status.success(), String::from_utf8_lossy(&add_out.stderr));

    let (code, stdout, stderr) = run_brain(&bob_uri, "third-box", &third_hand);
    let rep_3 = parse_report(&stdout);
    t.check("3-way Brain -> Client -> third-box executes tools on third_hand",
            code == 0
            && rep_3["read_text"].as_str().is_some_and(|s| s.contains("2\tBRAIN"))
            && std::fs::read_to_string(third_hand.join("from-brain.txt")).unwrap_or_default() == "hello\nBRAIN\n",
            (code, &rep_3, &stderr));

    // 7. Standalone `ra exec local` works without hc.
    let ex = Command::new(RA)
        .args(["exec", "local", "--cwd", third_hand.to_str().unwrap(), "cat from-brain.txt"])
        .env("RA_HOME", &client_home).env("RA_HC", NO_HC)
        .output().unwrap();
    t.check("ra exec local works without hc",
            ex.status.success() && String::from_utf8_lossy(&ex.stdout) == "hello\nBRAIN\n",
            String::from_utf8_lossy(&ex.stdout));

    for d in [&host_home, &client_home, &alice_hand, &bob_hand, &third_hand] {
        let _ = std::fs::remove_dir_all(d);
    }
    t.done();
}
