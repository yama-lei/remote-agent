#!/usr/bin/env python3
"""hc-mcp: an MCP server that gives a coding agent (Claude Code, Codex, pi) hands on machines managed by hc.

Runs locally over stdio. Every tool call is translated into an `hc` command
(`hc exec`, `hc file`, `hc run`), so SSH, credentials and reconnects stay in hc.
No third-party dependencies.

Environment:
  RC_MACHINE  default machine name from `hc machine ls` ("local" = this computer)
  RC_CWD      default working directory on that machine (absolute)
  RC_HC       hc binary (default: hc)
  RC_BIN      the `rc` launcher, used by the Worker tool (default: rc beside this file)
"""
import base64
import concurrent.futures
import difflib
import json
import os
import re
import secrets
import shlex
import subprocess
import sys
import threading

HC = os.environ.get("RC_HC", "hc")
DEFAULT_MACHINE = os.environ.get("RC_MACHINE", "local") or "local"
DEFAULT_CWD = os.environ.get("RC_CWD", "")
AGENT = os.environ.get("RC_AGENT") or "claude"
RC_BIN = os.environ.get("RC_BIN") or os.path.join(os.path.dirname(os.path.abspath(__file__)), "rc")

MAX_OUTPUT = 30000          # characters of command output returned to the model
MAX_LINE = 2000             # characters per line in Read
MAX_ARG = 100_000           # bytes; above this an edit goes through read+write
IMAGE_TYPES = {".png": "image/png", ".jpg": "image/jpeg", ".jpeg": "image/jpeg",
               ".gif": "image/gif", ".webp": "image/webp"}
MAX_IMAGE = 5_000_000       # base64 characters

_SECRET = re.compile(r"(sshpass\s+-p\s*)\S+")


class ToolError(Exception):
    pass


def scrub(text):
    """hc echoes a machine's connect command in errors; it may hold a password."""
    return _SECRET.sub(r"\1***", text)


# ---------------------------------------------------------------- hc plumbing

def hc(args, stdin=None, timeout=660):
    """Run hc, return (exit code, stdout, stderr) as text."""
    try:
        p = subprocess.run([HC, *args], input=stdin, capture_output=True, timeout=timeout,
                           stdin=subprocess.DEVNULL if stdin is None else None)
    except FileNotFoundError:
        raise ToolError(f"`{HC}` not found on this computer; install hc or set RC_HC")
    except subprocess.TimeoutExpired:
        raise ToolError(f"hc did not answer within {timeout}s")
    return p.returncode, p.stdout.decode("utf-8", "replace"), p.stderr.decode("utf-8", "replace")


def hc_json(args, stdin=None, timeout=660):
    """Run an hc command with --json; raise ToolError on an hc error."""
    code, out, err = hc(args, stdin=stdin, timeout=timeout)
    try:
        data = json.loads(out) if out.strip() else {}
    except ValueError:
        raise ToolError(scrub((out + err).strip() or f"hc exited with {code}"))
    if isinstance(data, dict) and "error" in data:
        e = data["error"]
        msg = e.get("message", "hc error") if isinstance(e, dict) else str(e)
        hint = e.get("hint") if isinstance(e, dict) else None
        raise ToolError(scrub(msg + (f" ({hint})" if hint else "")))
    if code != 0 and not data:
        raise ToolError(scrub(err.strip() or f"hc exited with {code}"))
    return data


def where(machine, cwd=None):
    """--on/--cwd flags for a machine ("local" = no --on)."""
    flags = []
    if machine != "local":
        flags += ["--on", machine]
    cwd = cwd or (DEFAULT_CWD if machine == DEFAULT_MACHINE else "")
    if cwd:
        flags += ["--cwd", cwd]
    return flags


def machines_of(args):
    """The machine argument: a name, a list, or 'a,b'. Default: the session's."""
    m = args.get("machine")
    if not m:
        return [DEFAULT_MACHINE]
    names = m if isinstance(m, list) else str(m).split(",")
    names = [n.strip() for n in names if n and n.strip()]
    return names or [DEFAULT_MACHINE]


def one_machine(args):
    names = machines_of(args)
    if len(names) != 1:
        raise ToolError("this tool takes exactly one machine")
    return names[0]


_homes = {}


def expand(machine, path):
    """Expand a leading ~ against the machine's home."""
    if path == "~" or path.startswith("~/"):
        if machine not in _homes:
            r = hc_json(["exec", "--json", *(["--on", machine] if machine != "local" else []),
                         "--", "sh", "-c", 'printf %s "$HOME"'])
            _homes[machine] = b64(r.get("stdout"))
        return _homes[machine] + path[1:]
    return path


def b64(s):
    return base64.b64decode(s or "").decode("utf-8", "replace")


def clip(text, limit=MAX_OUTPUT):
    if len(text) <= limit:
        return text
    head, tail = limit * 2 // 3, limit // 3
    cut = len(text) - head - tail
    return f"{text[:head]}\n\n[... {cut} characters left out ...]\n\n{text[-tail:]}"


def remote_sh(machine, script, cwd=None, timeout=60, stdin=None):
    """Run a shell script on a machine through a login bash; return hc's exec result."""
    args = ["exec", "--json", *where(machine, cwd), "--timeout", str(timeout)]
    if stdin is not None:
        args.append("-i")
    args += ["--", "bash", "-lc", script]
    return hc_json(args, stdin=stdin, timeout=timeout + 30)


# ---------------------------------------------------------------------- tools

def tool_bash(a):
    command = a.get("command")
    if not command:
        raise ToolError("command is required")
    names = machines_of(a)
    if a.get("run_in_background"):
        return "\n".join(start_background(m, command, a) for m in names)
    timeout = max(1, min(int(a.get("timeout") or 120), 600))

    def run(m):
        try:
            r = remote_sh(m, command, cwd=a.get("cwd"), timeout=timeout)
        except ToolError as e:
            return f"[hc error: {e}]", True
        out = b64(r.get("stdout"))
        err = b64(r.get("stderr"))
        text = out + (("\n" if out and not out.endswith("\n") else "") + err if err else "")
        text = clip(text.rstrip("\n"))
        notes = []
        if r.get("timed_out"):
            notes.append(f"timed out after {timeout}s and was ended; "
                         "for long commands use run_in_background")
        elif r.get("signal"):
            notes.append(f"killed by signal {r['signal']}")
        elif r.get("code"):
            notes.append(f"exit code {r['code']}")
        if r.get("truncated"):
            notes.append("output truncated by hc")
        if notes:
            text += ("\n" if text else "") + "[" + "; ".join(notes) + "]"
        return text or "(no output)", bool(r.get("code") or r.get("timed_out") or r.get("signal"))

    if len(names) == 1:
        text, failed = run(names[0])
        return text, failed
    with concurrent.futures.ThreadPoolExecutor(max_workers=min(len(names), 16)) as pool:
        results = list(pool.map(run, names))
    parts = [f"=== {m} ===\n{clip(text, MAX_OUTPUT // len(names))}"
             for m, (text, _) in zip(names, results)]
    return "\n\n".join(parts), all(failed for _, failed in results)


def start_background(machine, command, a):
    name = a.get("name") or "rc-" + secrets.token_hex(2)
    r = hc_json(["run", "--json", *where(machine, a.get("cwd")), "--bg", "--name", name,
                 "--outlive-parent", "--no-notify", "--label", "rc=bg",
                 "--", "bash", "-lc", command])
    addr = r.get("address", name)
    return (f"Started in the background as {addr} (name {name}). It keeps running if the "
            f"connection drops. Use BashOutput with id \"{addr}\" to read, wait for, "
            "send input to, or kill it.")


def terminal_id(a):
    tid = a.get("id")
    if not tid:
        raise ToolError("id is required")
    if "/" not in tid:
        m = one_machine(a)
        if m != "local":
            tid = f"{m}/{tid}"
    return tid


def tool_bash_output(a):
    tid = terminal_id(a)
    notes = []
    if a.get("input") is not None:
        hc_json(["send", "--json", tid, str(a["input"])])
        notes.append("input sent")
    if a.get("kill"):
        hc_json(["kill", "--json", tid])
        notes.append("killed")
    wait = int(a.get("wait") or 0)
    if wait > 0:
        wait = min(wait, 600)
        w = hc_json(["wait", "--json", "--timeout", str(wait), tid], timeout=wait + 30)
        if w.get("reason") == "timeout":
            notes.append(f"still running after waiting {wait}s")
    info = hc_json(["get", "--json", tid])
    state = info.get("state", "?")
    if state == "finished":
        code = info.get("exit_code")
        state = f"finished, exit code {code}" if info.get("signal") is None \
            else f"finished, signal {info.get('signal')}"
    lines = max(0, min(int(a.get("lines") or 100), 5000))
    r = hc_json(["read", "--json", "--lines", str(lines), tid])
    text = clip((r.get("text") or "").rstrip("\n"))
    if a.get("remove") and info.get("state") == "finished":
        hc_json(["rm", "--json", tid])
        notes.append("removed")
    head = f"[{tid}: {state}" + ("; " + "; ".join(notes) if notes else "") + "]"
    return head + "\n" + (text or "(no output)")


def tool_read(a):
    m = one_machine(a)
    path = expand(m, a.get("file_path") or "")
    if not path:
        raise ToolError("file_path is required")
    ext = os.path.splitext(path)[1].lower()
    if ext in IMAGE_TYPES:
        r = hc_json(["exec", "--json", *where(m), "--", "cat", path])
        if r.get("code"):
            raise ToolError(b64(r.get("stderr")).strip() or f"cannot read {path}")
        data = r.get("stdout") or ""
        if r.get("truncated") or len(data) > MAX_IMAGE:
            raise ToolError(f"{path} is too large to return as an image")
        return [{"type": "image", "data": data, "mimeType": IMAGE_TYPES[ext]}]
    offset = int(a.get("offset") or 1)
    limit = int(a.get("limit") or 2000)
    r = hc_json(["file", "read", "--json", *where(m), "--offset", str(max(offset, 1)),
                 "--limit", str(max(limit, 1)), path])
    text = r.get("text") or ""
    total = r.get("lines", 0)
    if not text:
        return f"[{path}: empty file]" if not total else \
            f"[{path} has {total} lines; nothing at offset {offset}]"
    first = r.get("first", offset)
    out = []
    for i, line in enumerate(text.split("\n")[:-1] if text.endswith("\n") else text.split("\n")):
        if len(line) > MAX_LINE:
            line = line[:MAX_LINE] + f" [... line cut at {MAX_LINE} characters]"
        out.append(f"{first + i:6d}\t{line}")
    last = r.get("last", first + len(out) - 1)
    if last < total:
        out.append(f"[lines {first}-{last} of {total}; pass offset to read more]")
    return clip("\n".join(out), 200_000)


def tool_write(a):
    m = one_machine(a)
    path = expand(m, a.get("file_path") or "")
    if not path:
        raise ToolError("file_path is required")
    content = a.get("content")
    if content is None:
        raise ToolError("content is required")
    r = hc_json(["file", "write", "--json", *where(m), path], stdin=content.encode())
    return f"Wrote {r.get('bytes', len(content.encode()))} bytes to {m}:{r.get('path', path)}"


def tool_edit(a):
    m = one_machine(a)
    path = expand(m, a.get("file_path") or "")
    old, new = a.get("old_string"), a.get("new_string")
    if not path or old is None or new is None:
        raise ToolError("file_path, old_string and new_string are required")
    if old == new:
        raise ToolError("old_string and new_string are the same")
    if old == "":
        raise ToolError("old_string is empty; use Write to create a file")
    big = len(old.encode()) > MAX_ARG or len(new.encode()) > MAX_ARG
    if a.get("replace_all") or big:
        r = hc_json(["file", "read", "--json", *where(m), path])
        text = r.get("text") or ""
        count = text.count(old)
        if count == 0:
            raise ToolError("the old text is not in the file (read it again: exact text)")
        if count > 1 and not a.get("replace_all"):
            raise ToolError(f"the old text is in the file {count} times (add lines around it)")
        hc_json(["file", "write", "--json", *where(m), path],
                stdin=text.replace(old, new).encode())
    else:
        count = 1
        hc_json(["file", "edit", "--json", *where(m), f"--old={old}", f"--new={new}", path])
    diff = list(difflib.unified_diff(old.splitlines(), new.splitlines(), lineterm="", n=2))[2:]
    if len(diff) > 60:
        diff = diff[:60] + [f"[... {len(diff) - 60} more diff lines]"]
    times = f" ({count} places)" if count > 1 else ""
    return f"Edited {m}:{path}{times}\n" + "\n".join(diff)


def q(s):
    return shlex.quote(str(s))


def tool_grep(a):
    m = one_machine(a)
    pattern = a.get("pattern")
    if not pattern:
        raise ToolError("pattern is required")
    path = expand(m, a.get("path") or ".")
    mode = a.get("output_mode") or "files_with_matches"
    limit = max(1, min(int(a.get("head_limit") or 200), 2000))
    ctx = a.get("context")
    rg = ["rg", "--color", "never", "--no-messages"]  # unreadable files are not news
    gr = ["grep", "-rIEs", "--exclude-dir=.git", "--exclude-dir=node_modules"]
    if a.get("ignore_case"):
        rg.append("-i"); gr.append("-i")
    if a.get("multiline"):
        rg += ["-U", "--multiline-dotall"]
    if a.get("glob"):
        rg += ["--glob", a["glob"]]; gr.append(f"--include={a['glob']}")
    if a.get("type"):
        rg += ["--type", a["type"]]
    if mode == "files_with_matches":
        rg += ["-l", "--sortr", "modified"]; gr.append("-l")
    elif mode == "count":
        rg.append("-c"); gr.append("-c")
    else:
        rg += ["--no-heading", "-n"]; gr.append("-n")
        if ctx:
            rg += ["-C", str(int(ctx))]; gr += ["-C", str(int(ctx))]
    rg += ["-e", pattern, "--", path]
    gr += ["-e", pattern, "--", path]
    script = (f"if command -v rg >/dev/null 2>&1; then {' '.join(map(q, rg))}; "
              f"else {' '.join(map(q, gr))}; fi 2>&1 | head -n {limit + 1}")
    r = remote_sh(m, script, timeout=120)
    lines = b64(r.get("stdout")).rstrip("\n").split("\n")
    lines = [l for l in lines if l] if mode != "content" else lines
    if not lines or lines == [""]:
        return "No matches found"
    if mode == "count":
        lines = [l for l in lines if not l.endswith(":0")] or ["No matches found"]
    more = len(lines) > limit
    text = "\n".join(l[:MAX_LINE] for l in lines[:limit])
    if more:
        text += f"\n[more than {limit} lines; narrow the search or raise head_limit]"
    return clip(text)


def tool_glob(a):
    m = one_machine(a)
    pattern = a.get("pattern")
    if not pattern:
        raise ToolError("pattern is required")
    path = expand(m, a.get("path") or ".")
    limit = 200
    # Fallback without rg: find's -path lets * cross directories, so it can over-match.
    find_pat = "./" + pattern.replace("**/", "").lstrip("/")
    script = (
        f"cd {q(path)} || exit 2; "
        f"if command -v rg >/dev/null 2>&1; then "
        f"rg --files --hidden --glob '!.git' --glob {q(pattern)} --sortr modified; "
        f"else find . -name .git -prune -o -type f -path {q(find_pat)} -print | sed 's|^\\./||'; fi "
        f"2>/dev/null | head -n {limit + 1}")
    r = remote_sh(m, script, timeout=120)
    if r.get("code") == 2:
        raise ToolError(b64(r.get("stdout")).strip() or f"cannot enter {path}")
    lines = [l for l in b64(r.get("stdout")).split("\n") if l]
    if not lines:
        return "No files found"
    text = "\n".join(lines[:limit])
    if len(lines) > limit:
        text += f"\n[more than {limit} files; narrow the pattern]"
    return text


def tool_worker(a):
    """Start another local agent session bound to a machine, in an hc terminal."""
    task = a.get("task")
    if not task:
        raise ToolError("task is required")
    m = one_machine(a)
    cwd = a.get("cwd") or (DEFAULT_CWD if m == DEFAULT_MACHINE else "")
    if not cwd:
        raise ToolError("cwd is required for a machine other than this session's")
    # An interactive agent stops at its trust question in a folder it hasn't seen.
    # That dialog is the person's to answer, so refuse rather than start a stuck worker.
    try:
        chk = subprocess.run([RC_BIN, "--check", "-a", AGENT, m, cwd], capture_output=True, text=True,
                             timeout=60)
    except (OSError, subprocess.TimeoutExpired) as e:
        raise ToolError(f"cannot run {RC_BIN}: {e}")
    if chk.returncode != 0:
        if not chk.stdout.strip():
            raise ToolError(scrub(chk.stderr.strip() or "rc --check failed"))
        raise ToolError(
            f"{m}:{cwd} has not been opened on this computer before, so a worker would stop "
            f"at {AGENT}'s trust question. Ask the user to run `rc -a {AGENT} {m} {cwd}` once in a "
            "terminal and accept it; then start the worker again.")
    name = a.get("name") or "w-" + secrets.token_hex(2)
    me = os.environ.get("HC_TERMINAL_ID")
    if me:
        task += (f"\n\nWhen done or stuck, report with a local shell command through the "
                 f"Bash tool with machine \"local\": hc send {me} \"<result or blocker>\". "
                 "Do not start further workers.")
    r = hc_json(["run", "--json", "--bg", "--name", name, "--label", "rc=worker",
                 "--label", f"rc.machine={m}", "--", RC_BIN, "-a", AGENT, m, cwd, task])
    addr = r.get("address", name)
    sent = (r.get("first_message") or {}).get("sent")
    text = (f"Worker {name} started as local terminal {addr}, working on {m}:{cwd}. "
            f"It runs {AGENT} with this computer's login. Read it with BashOutput "
            f"(id \"{addr}\", machine \"local\"); wait with its wait argument.")
    if me:
        text += " Its report will arrive as a message tagged <hc from=...>."
    if sent is False:
        text += " Its first message was NOT sent: read its screen before resending."
    return text


# -------------------------------------------------------------------- schemas

MACHINE = {"type": "string",
           "description": "Machine name from hc. Omit for this session's machine. "
                          "\"local\" is the user's own computer."}
MACHINES = {"description": "Machine name, or several (list or comma-separated) to run the "
                           "same command on each in parallel. Omit for this session's machine.",
            "anyOf": [{"type": "string"}, {"type": "array", "items": {"type": "string"}}]}

TOOLS = [
    {"name": "Bash", "fn": tool_bash,
     "description": "Run a shell command on the remote machine (login bash). Each call starts "
                    "in the project directory; the working directory does not carry over, so "
                    "chain with && or pass cwd. Runs up to `timeout` seconds (default 120, "
                    "max 600). For servers, builds, training or anything slow, set "
                    "run_in_background: it runs in a persistent terminal that survives "
                    "disconnects, and you follow it with BashOutput.",
     "inputSchema": {"type": "object", "required": ["command"], "properties": {
         "command": {"type": "string"},
         "timeout": {"type": "integer", "description": "Seconds, default 120, max 600"},
         "run_in_background": {"type": "boolean"},
         "name": {"type": "string",
                  "description": "Name for a background terminal: a-z 0-9 - _, max 32"},
         "cwd": {"type": "string", "description": "Directory on the machine"},
         "machine": MACHINES}}},
    {"name": "BashOutput", "fn": tool_bash_output,
     "description": "Follow a background terminal started by Bash or Worker: read its recent "
                    "output and state. Optionally wait for it to finish first, send it a line "
                    "of input, kill it, or remove it once finished. Use wait, never sleep.",
     "inputSchema": {"type": "object", "required": ["id"], "properties": {
         "id": {"type": "string", "description": "Address or name, e.g. a100/t7 or build"},
         "wait": {"type": "integer",
                  "description": "Wait up to this many seconds for it to finish (max 600)"},
         "lines": {"type": "integer", "description": "History lines, default 100"},
         "input": {"type": "string", "description": "Text to type, followed by enter"},
         "kill": {"type": "boolean"},
         "remove": {"type": "boolean", "description": "Remove it if it has finished"},
         "machine": MACHINE}}},
    {"name": "Read", "fn": tool_read,
     "description": "Read a file on the remote machine, with line numbers. Paths are absolute "
                    "or relative to the project directory. Reads 2000 lines by default; use "
                    "offset and limit for more. PNG, JPG, GIF and WebP files come back as "
                    "images.",
     "inputSchema": {"type": "object", "required": ["file_path"], "properties": {
         "file_path": {"type": "string"},
         "offset": {"type": "integer", "description": "First line, from 1"},
         "limit": {"type": "integer", "description": "Number of lines"},
         "machine": MACHINE}}},
    {"name": "Write", "fn": tool_write,
     "description": "Create or overwrite a file on the remote machine, making missing folders. "
                    "Prefer Edit for changes to an existing file.",
     "inputSchema": {"type": "object", "required": ["file_path", "content"], "properties": {
         "file_path": {"type": "string"},
         "content": {"type": "string"},
         "machine": MACHINE}}},
    {"name": "Edit", "fn": tool_edit,
     "description": "Replace exact text in a file on the remote machine. old_string must match "
                    "the file exactly and occur once, unless replace_all is set. Nothing is "
                    "changed when it fails.",
     "inputSchema": {"type": "object", "required": ["file_path", "old_string", "new_string"],
                     "properties": {
                         "file_path": {"type": "string"},
                         "old_string": {"type": "string"},
                         "new_string": {"type": "string"},
                         "replace_all": {"type": "boolean"},
                         "machine": MACHINE}}},
    {"name": "Grep", "fn": tool_grep,
     "description": "Search file contents on the remote machine with a regular expression "
                    "(ripgrep; grep -E where ripgrep is missing). output_mode: "
                    "files_with_matches (default), content, or count.",
     "inputSchema": {"type": "object", "required": ["pattern"], "properties": {
         "pattern": {"type": "string"},
         "path": {"type": "string", "description": "File or directory, default the project"},
         "glob": {"type": "string", "description": "Only files matching, e.g. *.py"},
         "type": {"type": "string", "description": "ripgrep file type, e.g. py, rust"},
         "output_mode": {"type": "string",
                         "enum": ["files_with_matches", "content", "count"]},
         "ignore_case": {"type": "boolean"},
         "multiline": {"type": "boolean"},
         "context": {"type": "integer", "description": "Lines around each match (content)"},
         "head_limit": {"type": "integer", "description": "Max lines, default 200"},
         "machine": MACHINE}}},
    {"name": "Glob", "fn": tool_glob,
     "description": "Find files by glob pattern on the remote machine, newest first, e.g. "
                    "**/*.py or src/**/*.ts.",
     "inputSchema": {"type": "object", "required": ["pattern"], "properties": {
         "pattern": {"type": "string"},
         "path": {"type": "string", "description": "Directory, default the project"},
         "machine": MACHINE}}},
    {"name": "Worker", "fn": tool_worker,
     "description": "Start another agent session (the same kind as this one) that works on a machine, for a task that "
                    "can run in parallel with yours (for example the same change on another "
                    "server). It runs on the user's computer with their login, in a terminal "
                    "they can watch and take over. Give it one exact, self-contained task.",
     "inputSchema": {"type": "object", "required": ["task"], "properties": {
         "task": {"type": "string"},
         "machine": MACHINE,
         "cwd": {"type": "string", "description": "Project directory on that machine"},
         "name": {"type": "string", "description": "a-z 0-9 - _, max 32"}}}},
]
BY_NAME = {t["name"]: t for t in TOOLS}


def instructions():
    target = f"{DEFAULT_MACHINE}:{DEFAULT_CWD or '~'}"
    return (f"These tools act on {target}, a machine reached through hc, not on the user's "
            "computer. File paths and commands are on that machine. Pass machine only to "
            "reach a different one; machine \"local\" is the user's own computer.")


# ------------------------------------------------------------------- protocol

_out_lock = threading.Lock()


def send(msg):
    with _out_lock:
        sys.stdout.write(json.dumps(msg, ensure_ascii=False) + "\n")
        sys.stdout.flush()


def call_tool(req_id, params):
    name = params.get("name")
    tool = BY_NAME.get(name)
    failed = False
    try:
        if not tool:
            raise ToolError(f"unknown tool {name}")
        result = tool["fn"](params.get("arguments") or {})
        if isinstance(result, tuple):
            result, failed = result
        content = result if isinstance(result, list) else [{"type": "text", "text": result}]
    except ToolError as e:
        content, failed = [{"type": "text", "text": f"Error: {e}"}], True
    except Exception as e:  # a bug here must not take the session's tools down
        content, failed = [{"type": "text", "text": f"hc-mcp internal error: {e!r}"}], True
    send({"jsonrpc": "2.0", "id": req_id, "result": {"content": content, "isError": failed}})


def main():
    pool = concurrent.futures.ThreadPoolExecutor(max_workers=16)
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except ValueError:
            continue
        method, req_id = msg.get("method"), msg.get("id")
        if method == "initialize":
            version = (msg.get("params") or {}).get("protocolVersion", "2024-11-05")
            send({"jsonrpc": "2.0", "id": req_id, "result": {
                "protocolVersion": version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "hc-mcp", "version": "0.1.0"},
                "instructions": instructions()}})
        elif method == "tools/list":
            send({"jsonrpc": "2.0", "id": req_id, "result": {"tools": [
                {k: t[k] for k in ("name", "description", "inputSchema")} for t in TOOLS]}})
        elif method == "tools/call":
            pool.submit(call_tool, req_id, msg.get("params") or {})
        elif method == "ping":
            send({"jsonrpc": "2.0", "id": req_id, "result": {}})
        elif req_id is not None:
            send({"jsonrpc": "2.0", "id": req_id,
                  "error": {"code": -32601, "message": f"method not found: {method}"}})
    pool.shutdown(wait=True)


if __name__ == "__main__":
    main()
