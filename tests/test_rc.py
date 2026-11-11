#!/usr/bin/env python3
"""Test of the rc launcher against a real hc machine, without starting an agent.

    python3 tests/test_rc.py [machine]

Uses its own RC_HOME, so the real recent list is not touched.
"""
import json
import os
import re
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
RC = os.path.join(HERE, "..", "rc")
MACHINE = sys.argv[1] if len(sys.argv) > 1 else "a100"
failures = []


def check(label, ok, detail=""):
    print(("ok   " if ok else "FAIL ") + label + ("" if ok else f"\n     {detail!r}"))
    if not ok:
        failures.append(label)


with tempfile.TemporaryDirectory() as home:
    env = {**os.environ, "RC_HOME": home}
    env.pop("RC_AGENT", None)

    def rc(*args, stdin=subprocess.DEVNULL):
        p = subprocess.run([sys.executable, RC, *args], capture_output=True, text=True,
                           env=env, stdin=stdin, timeout=120)
        return p.returncode, p.stdout.strip(), p.stderr.strip()

    code, out, err = rc("dirs", MACHINE, "/")
    got = json.loads(out)
    check("dirs: lists /", got.get("path") == "/" and any(d["name"] == "tmp" for d in got["dirs"]), out[:200])
    code, out, err = rc("dirs", MACHINE, "~")
    check("dirs: ~ expands", json.loads(out).get("path", "").startswith("/"), out[:200])
    code, out, err = rc("dirs", MACHINE, "/no/such/dir")
    check("dirs: missing folder is an error", "error" in json.loads(out), out)

    shadow = os.path.join(home, "projects", MACHINE, "tmp")
    code, out, err = rc("-n", MACHINE, "/tmp", "do x", "--", "--model", "m")
    check("dry run: claude by default, local tools off",
          out.startswith(f"cd {shadow} && claude 'do x' --model m --mcp-config")
          and "--disallowedTools Bash,Read" in out and "mcp__remote__Read" in out, out)
    code, out, err = rc("-n", "-a", "claude", MACHINE, "/tmp", "--", "--allowedTools", "mcp__remote__Bash")
    check("dry run: caller's allow list is merged",
          out.endswith("mcp__remote__BashOutput,mcp__remote__Bash") and out.count("--allowedTools") == 1, out)
    code, out, err = rc("-n", "-c", "-a", "codex", MACHINE, "/tmp", "task")
    check("dry run: codex", "codex resume --last -c 'mcp_servers.remote.command=" in out
          and 'RC_AGENT="codex"' in out and 'tools.Read.approval_mode="approve"' in out
          and "tools.Bash." not in out and out.endswith(" task"), out)
    code, out, err = rc("-n", "--agent=pi", "-c", MACHINE, "/tmp")
    check("dry run: pi", out.endswith("pi --approve --no-builtin-tools --continue"), out)
    check("dry run writes nothing", not os.path.exists(os.path.join(home, "projects")))

    code, out, err = rc("-n", "-a", "nope", MACHINE)
    check("unknown agent refused", code != 0 and "no agent" in err, err)
    code, out, err = rc("-n", "no-such-machine", "/tmp")
    check("unknown machine refused", code != 0 and "no machine" in err, err)
    code, out, err = rc("-n", MACHINE, "/no/such/dir")
    check("missing folder refused", code != 0 and "no directory" in err, err)
    code, out, err = rc()
    check("no terminal: asks for arguments instead of hanging", code != 0 and "rc <machine> <dir>" in err, err)
    code, out, err = rc("-n", MACHINE)
    check("no terminal: `rc <machine>` means its home", code == 0 and "claude" in out, err)

    # A stand-in agent shows what a real start writes and runs, without a model call.
    fake = os.path.join(home, "fake-agent")
    with open(fake, "w") as f:
        f.write("#!/bin/sh\npwd\n")
    os.chmod(fake, 0o755)
    for agent, made in (("claude", "rc-mcp.json"), ("pi", ".pi/mcp.json"), ("codex", "AGENTS.md")):
        env[f"RC_{agent.upper()}"] = fake
        code, out, err = rc("-a", agent, MACHINE, "/tmp")
        text = open(os.path.join(shadow, "AGENTS.md")).read() if os.path.exists(shadow) else ""
        check(f"start as {agent}: runs in the project's folder, files written",
              code == 0 and out == shadow and os.path.exists(os.path.join(shadow, made))
              and f"{MACHINE}:/tmp" in text
              and text == open(os.path.join(shadow, "CLAUDE.md")).read(), (code, out, err))
    code, out, err = rc("ls")
    check("ls: project remembered with its last agent", out.split("\t")[:3] == [MACHINE, "/tmp", "codex"], out)
    code, out, err = rc("-n", MACHINE, "/tmp")
    check("default agent is the project's last", " && " + fake in out and "mcp_servers" in out, out)
    code, out, err = rc("-n", "-")
    check("rc - is the most recent project", shadow in out, out)
    code, out, err = rc("ls", "--json")
    got = json.loads(out)
    check("ls --json: recent, machines, agents; no password",
          got["recent"][0]["cwd"] == "/tmp" and any(m["name"] == MACHINE for m in got["machines"])
          and "codex" in got["agents"] and not re.search(r"sshpass\s+-p\s*[^*\s]", out), out[:200])
    code, out, err = rc("--check", "-a", "claude", MACHINE, "/tmp")
    check("--check: an unseen folder is not trusted for claude", code == 1 and out == shadow, (code, out))
    code, out, err = rc("--check", "-a", "pi", MACHINE, "/tmp")
    check("--check: pi does not ask", code == 0, (code, out))
    code, out, err = rc("rm", MACHINE, "/tmp")
    check("rm: forgets the project and its folder",
          code == 0 and not os.path.exists(shadow) and rc("ls")[1] == "", (out, err))

print(f"\n{len(failures)} failed" if failures else "\nall passed")
sys.exit(1 if failures else 0)
