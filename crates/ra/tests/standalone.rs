//! Standalone end-to-end tests proving `ra` runs without `hc` (`RA_HC=/no/such/hc`):
//! 1. `ra mcp --machine local` across all local tools (including background jobs & images)
//! 2. `ra dirs / init / sync` on `local` using pure-Rust `LocalExecutor::sync_pack`
//! 3. `ra node --stdio` over `StdioTransport` (concurrent multiplexed RPC + MCP over Router)

#[allow(dead_code)]
mod common;

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;

use common::{Checks, RA};
use ra_core::mcp::{self, Config, Server};
use ra_core::transport::{Router, StdioTransport, Transport};
use serde_json::{json, Value};

const NO_HC: &str = "/no/such/hc";

struct McpClient {
    proc: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    id: u64,
}

impl McpClient {
    fn start(cwd: &str, home: &Path) -> Self {
        let mut proc = Command::new(RA)
            .args(["mcp", "--machine", "local", "--cwd", cwd, "--agent", "claude"])
            .env("RA_HOME", home)
            .env("RA_HC", NO_HC)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("ra mcp starts");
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
        serde_json::from_str::<Value>(&line).expect("a JSON line")["result"].take()
    }

    fn call(&mut self, tool: &str, args: Value) -> (String, Value, bool) {
        let r = self.rpc("tools/call", json!({ "name": tool, "arguments": args }));
        let item = r["content"][0].clone();
        (item["text"].as_str().unwrap_or("").to_string(), item, r["isError"].as_bool().unwrap_or(false))
    }
}

#[test]
fn local_mcp_works_without_hc() {
    let root = std::env::temp_dir().join(common::unique("ra-local-mcp"));
    let home = std::env::temp_dir().join(common::unique("ra-local-home"));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let root_s = root.to_str().unwrap();

    let mut c = McpClient::start(root_s, &home);
    let mut t = Checks::default();

    let init = c.rpc("initialize", json!({ "protocolVersion": "2025-06-18", "capabilities": {} }));
    t.check("initialize names local target",
            init["instructions"].as_str().unwrap_or("").contains(&format!("local:{root_s}")), &init);
    t.check("ping", c.rpc("ping", json!({})) == json!({}), "");

    let (out, _, e) = c.call("Bash", json!({ "command": "pwd; echo err >&2; exit 3" }));
    t.check("Bash: cwd, stderr, exit code",
            out.contains(root.file_name().unwrap().to_str().unwrap())
            && out.contains("err") && out.contains("[exit code 3]") && e, &out);
    let (out, _, e) = c.call("Bash", json!({ "command": "sleep 5", "timeout": 1 }));
    t.check("Bash: timeout kills process", out.contains("timed out") && e, &out);

    let body = "alpha\nbeta 'q' \"dq\" $HOME `x`\n-dash\n中文\n";
    let (out, _, e) = c.call("Write", json!({ "file_path": "sub/a.txt", "content": body }));
    t.check("Write: nested relative path", !e && out.contains("sub/a.txt"), &out);
    let (out, _, e) = c.call("Read", json!({ "file_path": "sub/a.txt" }));
    t.check("Read: numbered lines", !e && out.split('\n').nth(1) == Some("     2\tbeta 'q' \"dq\" $HOME `x`"), &out);
    let (out, _, _) = c.call("Read", json!({ "file_path": "sub/a.txt", "offset": 3, "limit": 1 }));
    t.check("Read: offset/limit", out.starts_with("     3\t-dash") && out.contains("of 4"), &out);
    let (out, _, e) = c.call("Read", json!({ "file_path": "nope.txt" }));
    t.check("Read: missing file reports no file", e && out.contains("no file"), &out);

    let (out, _, e) = c.call("Edit", json!({ "file_path": "sub/a.txt", "old_string": "-dash", "new_string": "--two\n$x" }));
    t.check("Edit: leading dash + diff", !e && out.contains("+--two") && out.contains("--dash"), &out);
    let (out, _, e) = c.call("Edit", json!({ "file_path": "sub/a.txt", "old_string": "a", "new_string": "A" }));
    t.check("Edit: ambiguous refused", e && out.contains("times"), &out);
    let (out, _, e) = c.call("Edit", json!({
        "file_path": "sub/a.txt", "old_string": "a", "new_string": "A", "replace_all": true
    }));
    t.check("Edit: replace_all", !e && out.contains("places"), &out);
    t.check("Edit: exact content on disk",
            std::fs::read_to_string(root.join("sub/a.txt")).unwrap()
            == "AlphA\nbetA 'q' \"dq\" $HOME `x`\n--two\n$x\n中文\n", "");

    c.call("Write", json!({ "file_path": "src/x.py", "content": "import os\nneedle = 1\n" }));
    c.call("Write", json!({ "file_path": "src/deep/y.py", "content": "needle = 2\n" }));
    c.call("Write", json!({ "file_path": "src/z.md", "content": "nothing\n" }));
    let sorted = |s: &str| {
        let mut v: Vec<String> = s.split('\n').map(|l| l.trim_start_matches("./").to_string()).collect();
        v.sort();
        v
    };
    let (out, _, e) = c.call("Grep", json!({ "pattern": "needle" }));
    t.check("Grep: files", !e && sorted(&out) == ["src/deep/y.py", "src/x.py"], &out);
    let (out, _, e) = c.call("Grep", json!({
        "pattern": "NEEDLE = \\d", "output_mode": "content", "ignore_case": true, "glob": "x.py"
    }));
    t.check("Grep: content, glob, -i", !e && out.contains("x.py:2:needle = 1") && !out.contains("y.py"), &out);
    let (out, _, e) = c.call("Glob", json!({ "pattern": "**/*.py" }));
    t.check("Glob: recursive", !e && sorted(&out) == ["src/deep/y.py", "src/x.py"], &out);

    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
    c.call("Bash", json!({ "command": format!("echo {png} | base64 -d > dot.png") }));
    let (_, item, e) = c.call("Read", json!({ "file_path": "dot.png" }));
    t.check("Read: image", !e && item["type"] == "image" && item["mimeType"] == "image/png" && item["data"] == png, &item);

    let (out, _, e) = c.call("Bash", json!({
        "command": "echo started; sleep 1; echo finished; exit 5", "run_in_background": true
    }));
    let id = out.split("id \"").nth(1).and_then(|s| s.split('"').next()).map(str::to_string);
    t.check("Bash: native background job starts", !e && id.is_some(), &out);
    if let Some(id) = id {
        let (out, _, e) = c.call("BashOutput", json!({ "id": id, "wait": 15, "remove": true }));
        t.check("BashOutput: wait, exit code, output, remove",
                !e && out.contains("exit code 5") && out.contains("finished") && out.contains("removed"), &out);
    }

    let (out, _, e) = c.call("Bash", json!({
        "command": "read x; echo got:$x", "run_in_background": true, "name": "bg-in"
    }));
    t.check("Bash: named background job", !e && out.contains("(name bg-in)"), &out);
    let (out, _, e) = c.call("BashOutput", json!({
        "id": "bg-in", "input": "hello", "wait": 10, "remove": true
    }));
    t.check("BashOutput: interactive stdin by name", !e && out.contains("got:hello"), &out);

    drop(c.stdin);
    let _ = c.proc.wait();
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&home);
    t.done();
}

#[test]
fn local_dirs_init_and_sync_work_without_hc() {
    let root = std::env::temp_dir().join(common::unique("ra-local-sync"));
    let home = std::env::temp_dir().join(common::unique("ra-local-sync-home"));
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::create_dir_all(root.join("repo/.git")).unwrap();
    std::fs::create_dir_all(root.join(".claude/skills/deploy/scripts")).unwrap();
    std::fs::create_dir_all(root.join(".claude/commands")).unwrap();
    std::fs::write(root.join(".claude/skills/deploy/SKILL.md"),
                   "---\nname: deploy\n---\n\n# Deploy\n").unwrap();
    std::fs::write(root.join(".claude/skills/deploy/scripts/run.sh"), "echo run\n").unwrap();
    std::fs::write(root.join(".claude/commands/hi.md"), "say hi\n").unwrap();
    std::fs::write(root.join("AGENTS.md"), "rule: stay lean\n").unwrap();
    std::fs::create_dir_all(&home).unwrap();

    let run_ra = |dir: &Path, args: &[&str]| {
        let out = Command::new(RA).args(args).current_dir(dir)
            .env("RA_HOME", &home).env("RA_HC", NO_HC)
            .stdin(Stdio::null()).output().expect("ra runs");
        (out.status.code().unwrap_or(-1),
         String::from_utf8_lossy(&out.stdout).trim().to_string(),
         String::from_utf8_lossy(&out.stderr).trim().to_string())
    };
    let mut t = Checks::default();
    let root_s = root.to_str().unwrap();

    let (code, out, err) = run_ra(&home, &["dirs", "local", root_s]);
    let v: Value = serde_json::from_str(&out).unwrap_or(Value::Null);
    t.check("dirs local: detects git subdir without hc",
            code == 0 && v["dirs"].as_array().is_some_and(|d| d.iter().any(|x| x["name"] == "repo" && x["git"] == true)),
            (&out, &err));

    let (code, out, err) = run_ra(&home, &["init", "-a", "pi", "local", root_s]);
    let shadow = PathBuf::from(&out);
    t.check("init local: creates shadow dir without hc",
            code == 0 && shadow.join(".ra/project.json").is_file(), (code, &out, &err));
    let skill = std::fs::read_to_string(shadow.join(".claude/skills/deploy/SKILL.md")).unwrap_or_default();
    t.check("sync local: SKILL.md gets note and excludes scripts/",
            skill.contains("> Remote skill at local:") && skill.contains("scripts/run.sh")
            && !shadow.join(".claude/skills/deploy/scripts").exists(), &skill);
    let agents_md = std::fs::read_to_string(shadow.join("AGENTS.md")).unwrap_or_default();
    t.check("sync local: instructions and commands copied",
            agents_md.contains("rule: stay lean")
            && std::fs::read_to_string(shadow.join(".claude/commands/hi.md")).unwrap_or_default() == "say hi\n",
            &agents_md);

    std::fs::write(root.join("AGENTS.md"), "rule: updated\n").unwrap();
    let (code, out, err) = run_ra(&shadow.join(".claude"), &["sync"]);
    t.check("sync without args refreshes local shadow project",
            code == 0 && Path::new(&out) == shadow
            && std::fs::read_to_string(shadow.join("AGENTS.md")).unwrap_or_default().contains("rule: updated"),
            (code, &out, &err));

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&home);
    t.done();
}

#[test]
fn stdio_node_transport_and_mcp_router() {
    let root = std::env::temp_dir().join(common::unique("ra-stdio-node"));
    std::fs::create_dir_all(&root).unwrap();
    let root_s = root.to_str().unwrap();

    let node = Arc::new(StdioTransport::spawn("stdio", RA, &["node".into(), "--stdio".into()]).unwrap());
    let mut t = Checks::default();

    let ping = node.call("ping", json!({}), 10).unwrap();
    t.check("node ping returns protocol v1", ping["protocol"] == 1 && ping["version"].is_string(), &ping);

    // Concurrent calls over the same multiplexed stdio pipe.
    let results: Vec<Result<Value, String>> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..6).map(|i| {
            let n = node.clone();
            s.spawn(move || n.call("file_write", json!({
                "path": format!("f{i}.txt"), "cwd": root_s, "content": format!("item-{i}\n")
            }), 10))
        }).collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    t.check("concurrent multiplexed writes succeed", results.iter().all(Result::is_ok), &results);

    // Mount StdioTransport into a Router and exercise MCP Server end-to-end.
    let router = Arc::new(Router::new());
    router.register("via-node", node);
    let server = Server::with_router(Config {
        machine: "via-node".into(),
        cwd: root_s.into(),
        agent: "claude".into(),
        share: None,
    }, router);

    let r = mcp::handle(&server, &json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "Edit", "arguments": { "file_path": "f0.txt", "old_string": "item-0", "new_string": "ZERO" } }
    })).unwrap();
    t.check("MCP Edit over StdioTransport succeeds",
            r["result"]["isError"] == false
            && std::fs::read_to_string(root.join("f0.txt")).unwrap() == "ZERO\n", &r);

    let r = mcp::handle(&server, &json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": { "name": "Grep", "arguments": { "pattern": "ZERO" } }
    })).unwrap();
    t.check("MCP Grep over StdioTransport finds edited file",
            r["result"]["content"][0]["text"].as_str().is_some_and(|s| s.contains("f0.txt")), &r);

    let _ = std::fs::remove_dir_all(&root);
    t.done();
}
