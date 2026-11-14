//! End-to-end test of `ra mcp` against a real hc machine.
//!
//!     RA_TEST_MACHINES=a100,tencent cargo test -p ra --test mcp -- --nocapture
//!
//! Works in a fresh directory under /tmp on the first machine and removes it afterwards.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use common::{on, Checks, RA};
use serde_json::{json, Value};

struct Client {
    proc: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    id: u64,
}

impl Client {
    fn start(machine: &str, cwd: &str, home: &std::path::Path) -> Self {
        let mut proc = Command::new(RA).args(["mcp", "--machine", machine, "--cwd", cwd, "--agent", "claude"])
            .env("RA_HOME", home).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().expect("ra mcp starts");
        let stdin = proc.stdin.take().unwrap();
        let stdout = BufReader::new(proc.stdout.take().unwrap());
        Client { proc, stdin, stdout, id: 0 }
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        let msg = json!({ "jsonrpc": "2.0", "id": self.id, "method": method, "params": params });
        writeln!(self.stdin, "{msg}").unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).expect("a JSON line")["result"].take()
    }

    /// (text, or the content item for an image; isError)
    fn call(&mut self, tool: &str, args: Value) -> (String, Value, bool) {
        let r = self.rpc("tools/call", json!({ "name": tool, "arguments": args }));
        let item = r["content"][0].clone();
        (item["text"].as_str().unwrap_or("").to_string(), item, r["isError"].as_bool().unwrap_or(false))
    }
}

#[test]
fn tools_on_a_real_machine() {
    let Some(machines) = common::machines() else {
        return println!("skipped: set RA_TEST_MACHINES=<machine>[,<second>]");
    };
    let machine = machines[0].as_str();
    let second = machines.get(1).map(String::as_str);
    let root = format!("/tmp/{}", common::unique("ra-test"));
    on(machine, &format!("mkdir -p {root}"));
    let home = std::env::temp_dir().join(common::unique("ra-home"));
    let mut c = Client::start(machine, &root, &home);
    let mut t = Checks::default();

    let init = c.rpc("initialize", json!({ "protocolVersion": "2025-06-18", "capabilities": {} }));
    t.check("initialize names the target",
            init["instructions"].as_str().unwrap_or("").contains(&format!("{machine}:{root}"))
            && init["protocolVersion"] == "2025-06-18", &init);
    let tools = c.rpc("tools/list", json!({}));
    let names: Vec<&str> = tools["tools"].as_array().unwrap().iter().filter_map(|x| x["name"].as_str()).collect();
    t.check("tools/list: 8 tools",
            names == ["Bash", "BashOutput", "Read", "Write", "Edit", "Grep", "Glob", "Worker"], &names);
    t.check("ping", c.rpc("ping", json!({})) == json!({}), "");

    let (out, _, e) = c.call("Bash", json!({ "command": "pwd; echo err >&2; exit 3" }));
    t.check("Bash: cwd, stderr, exit code", out == format!("{root}\nerr\n[exit code 3]") && e, &out);
    let (out, _, e) = c.call("Bash", json!({ "command": "sleep 5", "timeout": 1 }));
    t.check("Bash: timeout reported", out.contains("timed out") && e, &out);
    let (out, _, _) = c.call("Bash", json!({ "command": "seq 1 20000" }));
    t.check("Bash: long output clipped", out.contains("left out") && out.len() < 31000, out.len());

    let body = "alpha\nbeta 'q' \"dq\" $HOME `x`\n-dash\n中文\n";
    let (out, _, e) = c.call("Write", json!({ "file_path": "sub/a.txt", "content": body }));
    t.check("Write: relative path, new folder", !e && out.contains(&format!("{root}/sub/a.txt")), &out);
    let (out, _, _) = c.call("Bash", json!({ "command": "cat sub/a.txt" }));
    t.check("Write: content exact", format!("{out}\n") == body, &out);
    let (out, _, _) = c.call("Read", json!({ "file_path": "sub/a.txt" }));
    t.check("Read: numbered lines", out.split('\n').nth(1) == Some("     2\tbeta 'q' \"dq\" $HOME `x`"), &out);
    let (out, _, _) = c.call("Read", json!({ "file_path": "sub/a.txt", "offset": 3, "limit": 1 }));
    t.check("Read: offset/limit", out.starts_with("     3\t-dash") && out.contains("of 4"), &out);
    let (out, _, e) = c.call("Read", json!({ "file_path": "nope.txt" }));
    t.check("Read: missing file is an error", e && out.contains("no file"), &out);

    let (out, _, e) = c.call("Edit", json!({ "file_path": "sub/a.txt", "old_string": "-dash", "new_string": "--two\n$x" }));
    t.check("Edit: leading dash, returns diff", !e && out.contains("+--two") && out.contains("--dash"), &out);
    let (out, _, e) = c.call("Edit", json!({ "file_path": "sub/a.txt", "old_string": "a", "new_string": "A" }));
    t.check("Edit: ambiguous match refused", e && out.contains("times"), &out);
    let (out, _, e) = c.call("Edit", json!({ "file_path": "sub/a.txt", "old_string": "a", "new_string": "A",
                                             "replace_all": true }));
    t.check("Edit: replace_all", !e && out.contains("places"), &out);
    let (out, _, _) = c.call("Bash", json!({ "command": "cat sub/a.txt" }));
    t.check("Edit: result exact", out == "AlphA\nbetA 'q' \"dq\" $HOME `x`\n--two\n$x\n中文", &out);

    c.call("Write", json!({ "file_path": "src/x.py", "content": "import os\nneedle = 1\n" }));
    c.call("Write", json!({ "file_path": "src/deep/y.py", "content": "needle = 2\n" }));
    c.call("Write", json!({ "file_path": "src/z.md", "content": "nothing\n" }));
    let sorted = |s: &str| {
        let mut v: Vec<String> = s.split('\n').map(|l| l.trim_start_matches("./").to_string()).collect();
        v.sort();
        v
    };
    let (out, _, _) = c.call("Grep", json!({ "pattern": "needle" }));
    t.check("Grep: files", sorted(&out) == ["src/deep/y.py", "src/x.py"], &out);
    let (out, _, _) = c.call("Grep", json!({ "pattern": "NEEDLE = \\d", "output_mode": "content",
                                             "ignore_case": true, "glob": "x.py" }));
    t.check("Grep: content, glob, -i", out.contains("x.py:2:needle = 1") && !out.contains("y.py"), &out);
    let (out, _, _) = c.call("Grep", json!({ "pattern": "zzz-not-here" }));
    t.check("Grep: no matches", out == "No matches found", &out);
    let (out, _, _) = c.call("Glob", json!({ "pattern": "**/*.py" }));
    t.check("Glob: recursive", sorted(&out) == ["src/deep/y.py", "src/x.py"], &out);
    let (out, _, _) = c.call("Glob", json!({ "pattern": "*.none" }));
    t.check("Glob: nothing", out == "No files found", &out);

    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
    c.call("Bash", json!({ "command": format!("echo {png} | base64 -d > dot.png") }));
    let (_, item, _) = c.call("Read", json!({ "file_path": "dot.png" }));
    t.check("Read: image", item["type"] == "image" && item["mimeType"] == "image/png" && item["data"] == png, &item);

    let (out, _, _) = c.call("Bash", json!({ "command": "echo started; sleep 2; echo finished; exit 5",
                                             "run_in_background": true }));
    let id = out.split("id \"").nth(1).and_then(|s| s.split('"').next()).map(str::to_string);
    t.check("Bash: background start", id.is_some() && out.contains("(name ra-"), &out);
    if let Some(id) = id {
        let (out, _, _) = c.call("BashOutput", json!({ "id": id, "wait": 30, "remove": true }));
        t.check("BashOutput: wait, exit code, output",
                out.contains("exit code 5") && out.contains("finished") && out.contains("removed"), &out);
    }
    let name = common::unique("ra-in");
    c.call("Bash", json!({ "command": "read x; echo got:$x", "run_in_background": true, "name": name }));
    let (out, _, _) = c.call("BashOutput", json!({ "id": name, "input": "hello", "wait": 20, "remove": true }));
    t.check("BashOutput: input by bare name", out.contains("got:hello"), &out);

    let here = String::from_utf8(Command::new("hostname").output().unwrap().stdout).unwrap();
    let (out, _, e) = c.call("Bash", json!({ "command": "hostname", "machine": "local" }));
    t.check("machine=local runs here", out == here.trim() && !e, &out);
    let (out, _, e) = c.call("Read", json!({ "file_path": "~/.bashrc", "limit": 1, "machine": "local" }));
    t.check("~ expands per machine", !e || out.contains("no file"), &out);
    if let Some(second) = second {
        let (out, _, e) = c.call("Bash", json!({ "command": "hostname", "machine": [machine, second] }));
        t.check("Bash: several machines",
                out.contains(&format!("=== {machine} ===")) && out.contains(&format!("=== {second} ===")) && !e, &out);
        let (out, _, e) = c.call("Grep", json!({ "pattern": "root", "path": "/etc/passwd",
                                                 "output_mode": "count", "machine": second }));
        t.check("Grep on second machine", !e, &out);
    }
    let (out, _, e) = c.call("Bash", json!({ "command": "true", "machine": "no-such-machine" }));
    t.check("unknown machine is an error", e, &out);
    let (out, _, e) = c.call("Worker", json!({ "task": "say hi" }));
    t.check("Worker: refuses a folder the agent would ask to trust",
            e && out.contains("trust question") && out.contains(&format!("ra -a claude {machine} {root}")), &out);
    let (out, _, e) = c.call("Nope", json!({}));
    t.check("unknown tool is an error", e && out.contains("unknown tool"), &out);

    drop(c.stdin);
    let _ = c.proc.wait();
    on(machine, &format!("rm -rf {root}"));
    let _ = std::fs::remove_dir_all(home);
    t.done();
}
