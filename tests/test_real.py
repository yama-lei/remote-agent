#!/usr/bin/env python3
"""End-to-end test of hc_mcp.py against a real hc machine.

    python3 tests/test_real.py [machine] [second-machine]

Works in a fresh directory under /tmp on that machine and removes it afterwards.
"""
import json
import os
import re
import subprocess
import sys
import uuid

HERE = os.path.dirname(os.path.abspath(__file__))
SERVER = os.path.join(HERE, "..", "hc_mcp.py")
MACHINE = sys.argv[1] if len(sys.argv) > 1 else "a100"
SECOND = sys.argv[2] if len(sys.argv) > 2 else None
ROOT = f"/tmp/rc-test-{uuid.uuid4().hex[:8]}"

subprocess.run(["hc", "exec", "--on", MACHINE, "--", "mkdir", "-p", ROOT], check=True)
proc = subprocess.Popen([sys.executable, SERVER], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                        text=True, env={**os.environ, "RC_MACHINE": MACHINE, "RC_CWD": ROOT})
_id = 0
failures = []


def rpc(method, params=None):
    global _id
    _id += 1
    proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": _id, "method": method,
                                 "params": params or {}}) + "\n")
    proc.stdin.flush()
    return json.loads(proc.stdout.readline())["result"]


def call(tool, **args):
    r = rpc("tools/call", {"name": tool, "arguments": args})
    c = r["content"][0]
    return (c.get("text") if c["type"] == "text" else c), r["isError"]


def check(label, ok, detail=""):
    print(("ok   " if ok else "FAIL ") + label + ("" if ok else f"\n     {detail!r}"))
    if not ok:
        failures.append(label)


try:
    init = rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}})
    check("initialize names the target", f"{MACHINE}:{ROOT}" in init["instructions"], init)
    tools = rpc("tools/list")["tools"]
    size = len(json.dumps(tools))
    check(f"tools/list: {len(tools)} tools, {size} schema characters", len(tools) == 8)

    t, e = call("Bash", command="pwd; echo err >&2; exit 3")
    check("Bash: cwd, stderr, exit code", t == f"{ROOT}\nerr\n[exit code 3]" and e, t)
    t, e = call("Bash", command="sleep 5", timeout=1)
    check("Bash: timeout reported", "timed out" in t and e, t)
    t, e = call("Bash", command="seq 1 20000")
    check("Bash: long output clipped", "left out" in t and len(t) < 31000, len(t))

    body = "alpha\nbeta 'q' \"dq\" $HOME `x`\n-dash\n中文\n"
    t, e = call("Write", file_path="sub/a.txt", content=body)
    check("Write: relative path, new folder", not e and f"{ROOT}/sub/a.txt" in t, t)
    t, e = call("Bash", command="cat sub/a.txt")
    check("Write: content exact", t + "\n" == body, t)
    t, e = call("Read", file_path="sub/a.txt")
    check("Read: numbered lines", t.split("\n")[1] == "     2\tbeta 'q' \"dq\" $HOME `x`", t)
    t, e = call("Read", file_path="sub/a.txt", offset=3, limit=1)
    check("Read: offset/limit", t.startswith("     3\t-dash") and "of 4" in t, t)
    t, e = call("Read", file_path="nope.txt")
    check("Read: missing file is an error", e and "no file" in t, t)

    t, e = call("Edit", file_path="sub/a.txt", old_string="-dash", new_string="--two\n$x")
    check("Edit: leading dash, returns diff", not e and "+--two" in t, t)
    t, e = call("Edit", file_path="sub/a.txt", old_string="a", new_string="A")
    check("Edit: ambiguous match refused", e and "times" in t, t)
    t, e = call("Edit", file_path="sub/a.txt", old_string="a", new_string="A", replace_all=True)
    check("Edit: replace_all", not e and "places" in t, t)
    t, e = call("Bash", command="cat sub/a.txt")
    check("Edit: result exact", t == "AlphA\nbetA 'q' \"dq\" $HOME `x`\n--two\n$x\n中文", t)

    call("Write", file_path="src/x.py", content="import os\nneedle = 1\n")
    call("Write", file_path="src/deep/y.py", content="needle = 2\n")
    call("Write", file_path="src/z.md", content="nothing\n")
    t, e = call("Grep", pattern="needle")
    check("Grep: files", sorted(t.split("\n")) == ["src/deep/y.py", "src/x.py"]
          or sorted(t.split("\n")) == ["./src/deep/y.py", "./src/x.py"], t)
    t, e = call("Grep", pattern="NEEDLE = \\d", output_mode="content", ignore_case=True,
                glob="x.py")
    check("Grep: content, glob, -i", "x.py:2:needle = 1" in t and "y.py" not in t, t)
    t, e = call("Grep", pattern="zzz-not-here")
    check("Grep: no matches", t == "No matches found", t)
    t, e = call("Glob", pattern="**/*.py")
    check("Glob: recursive", sorted(t.split("\n")) == ["src/deep/y.py", "src/x.py"], t)
    t, e = call("Glob", pattern="*.none")
    check("Glob: nothing", t == "No files found", t)

    png = ("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA"
           "60e6kgAAAABJRU5ErkJggg==")
    call("Bash", command=f"echo {png} | base64 -d > dot.png")
    c, e = call("Read", file_path="dot.png")
    check("Read: image", isinstance(c, dict) and c["mimeType"] == "image/png"
          and c["data"] == png, c)

    t, e = call("Bash", command="echo started; sleep 2; echo finished; exit 5",
                run_in_background=True)
    m = re.search(r'id "([^"]+)"', t)
    check("Bash: background start", bool(m), t)
    if m:
        t, e = call("BashOutput", id=m.group(1), wait=30, remove=True)
        check("BashOutput: wait, exit code, output",
              "exit code 5" in t and "finished" in t and "removed" in t, t)
    t, e = call("Bash", command="read x; echo got:$x", run_in_background=True, name="rc-in")
    t, e = call("BashOutput", id="rc-in", input="hello", wait=20, remove=True)
    check("BashOutput: input by bare name", "got:hello" in t, t)

    t, e = call("Bash", command="hostname", machine="local")
    check("machine=local runs here", t == os.uname().nodename and not e, t)
    t, e = call("Read", file_path="~/.bashrc", limit=1, machine="local")
    check("~ expands per machine", not e or "no file" in t, t)
    if SECOND:
        t, e = call("Bash", command="hostname", machine=[MACHINE, SECOND])
        check("Bash: several machines", f"=== {MACHINE} ===" in t
              and f"=== {SECOND} ===" in t and not e, t)
        t, e = call("Grep", pattern="root", path="/etc/passwd", output_mode="count",
                    machine=SECOND)
        check("Grep on second machine", not e, t)
    t, e = call("Bash", command="true", machine="no-such-machine")
    check("unknown machine is an error", e, t)
finally:
    proc.stdin.close()
    proc.wait(timeout=10)
    subprocess.run(["hc", "exec", "--on", MACHINE, "--", "rm", "-rf", ROOT])

print(f"\n{len(failures)} failed" if failures else "\nall passed")
sys.exit(1 if failures else 0)
