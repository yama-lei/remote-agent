# herdr-core-mcp

Run your coding agent (Claude Code, Codex, or pi) on your computer, with your
login and network, while its hands work on a remote machine managed by
[hc](https://herdr.dev). The remote machine only needs `hc`.

Two parts:

- **`hc_mcp.py`** — MCP server that maps file and shell tools to `hc`
  commands. Usable standalone.
- **`rc`** (`remote-claude-cli`) — launcher that starts an agent bound to
  `machine:dir`, writes its MCP config, and syncs skills / `AGENTS.md`. Also
  provides project history and machine/folder pickers.
- **`herdr-mod/remote-claude`** — optional herdr-app UI for the same picker.

## Requirements

- `hc` on PATH on this computer, with at least one connected machine
  (`hc machine add user@host`, `hc machine ls`)
- One or more agents: `claude`, `codex`, `pi`
- Remote machine: `rg` and `git` recommended (falls back to `grep`/`find`
  without `rg`; nothing to undo edits with without `git`)

## Install

```sh
./install.sh
rc doctor
```

`install.sh` links `rc` into `~/.local/bin` and, if `~/.config/herdr-app/mods`
exists, copies the `remote-claude` mod there. `rc doctor` checks `hc`, the
installed agents, and what each machine has (`rg`, `git`).

## Quick start

```sh
rc                          # pick a recent project, or a machine and a folder
rc a100                     # browse a100's folders
rc a100 ~/proj              # work in ~/proj on a100
rc a100 ~/proj "task"       # with a first message
rc -                        # the most recent project
rc -a codex a100 ~/proj     # with Codex; -a pi for pi
rc -c a100 ~/proj           # continue the project's last conversation
rc a100 ~/proj -- --model x # anything after -- goes to the agent
rc ls                       # recent projects
rc rm a100 ~/proj           # forget one
rc -n a100 ~/proj           # print the command instead of running it
```

A project remembers its last agent, so `rc -` and the picker reopen it with
the same one. `RC_AGENT=codex` changes the default for new projects.

Other subcommands:

```sh
rc ls [--json]              # recent projects (JSON form is for the pickers)
rc rm <machine> [dir]       # forget one project, or all of a machine's
rc doctor                   # check hc, agents, machines
rc dirs <machine> [dir]     # folders inside dir, as JSON (used by pickers)
rc --check [-a agent] <machine> <dir>  # would the agent start without asking to trust the folder?
```

## The picker

`rc` with no folder opens a list in the terminal:

| Key | Does |
|---|---|
| ↑ ↓ | move |
| Enter | open a recent project; enter a machine or a folder; "Open this folder" starts |
| → / ← | into the folder / up one folder (Backspace on an empty filter also goes up) |
| typing | filters; a word starting with `/` or `~` goes to that folder |
| Tab | next agent |
| Esc | clear the filter, then back, then quit |

Folders that hold a git repository are marked `git`. Hidden folders appear
when the filter starts with a dot.

## In herdr-app

Bind a key in `~/.config/herdr-app/keys.json`:

```json
"global": { "ctrl-shift-r": "mod.open:remote-claude" }
```

It lists recent projects and machines, walks a machine's folders, and has the
agents as buttons at the top right (Tab also switches). It opens a new space
running `rc`.

## MCP server standalone (`hc_mcp.py`)

A stdio MCP server with no third-party dependencies. Every tool call becomes
an `hc` invocation (`hc exec`, `hc file`, `hc run`), so SSH, credentials and
reconnects stay in `hc`.

```sh
RC_MACHINE=a100 RC_CWD=~/proj python3 hc_mcp.py
```

| Env | Default | Meaning |
|---|---|---|
| `RC_MACHINE` | `local` | session's machine (`local` = this computer) |
| `RC_CWD` | `""` | project directory on that machine |
| `RC_HC` | `hc` | `hc` binary |
| `RC_AGENT` | `claude` | agent kind, used by the Worker tool |
| `RC_BIN` | `rc` next to the server | `rc` launcher, used by the Worker tool |

Tools: `Bash`, `BashOutput`, `Read`, `Write`, `Edit`, `Grep`, `Glob`,
`Worker`. `Read` returns images for PNG/JPG/GIF/WebP. `Bash` takes one
machine, a list, or a comma-separated string to run on several machines at
once; `machine: "local"` reaches your own computer from any tool.

Minimal manual wiring (normally `rc` writes this for you):

- Claude Code: `--mcp-config` pointing at a `{"mcpServers": {"remote": {...}}}` file
- Codex: `-c mcp_servers.remote.command=... -c mcp_servers.remote.args=... -c mcp_servers.remote.env=...`
- pi: `.pi/mcp.json` in the project folder with `"exposure": "direct"`

## Agents

| | Claude Code | Codex | pi |
|---|---|---|---|
| Remote tools | `--mcp-config` | `-c mcp_servers.remote…` | `.pi/mcp.json` in the project's local folder |
| Local file and shell tools | off | **stay on** (Codex cannot turn them off) | off (`--no-builtin-tools`) |
| Read, Grep, Glob, BashOutput | no prompt | no prompt | no prompt |
| Bash, Write, Edit, Worker | your permission mode | asks | no prompt (pi never asks) |
| `-c` | `--continue` | `resume --last` | `--continue` |

With Codex, the generated `AGENTS.md` says its own shell and patch tools act
on your computer and the project's work goes through `mcp__remote__*`. That is
an instruction, not a lock: watch for a local `exec` where a remote one was meant.

## What a session gets

| Tool | Runs |
|---|---|
| `mcp__remote__Bash`, `BashOutput` | `hc exec` / `hc run --bg` on the machine |
| `mcp__remote__Read`, `Write`, `Edit` | `hc file` on the machine |
| `mcp__remote__Grep`, `Glob` | ripgrep on the machine (grep/find without it) |
| `mcp__remote__Worker` | another local session of the same agent, bound to a machine, in an hc terminal |
| subagents, skills, web tools, memory | on your computer, as usual |

Each remote project has a local folder under `~/.local/share/rc/projects/`.
It holds the generated `CLAUDE.md` and `AGENTS.md` (with the remote
project's own instructions appended), the agent's MCP config, and a copy of
its `.claude/skills`, `.claude/commands`, `.claude/agents` and
`.agents/skills`.

## Limits

- Undo and rewind do not restore remote files; use git on the machine.
- `@file` completion and IDE diffs refer to the local folder, not the machine.
- Foreground commands end after 600 seconds; use `run_in_background`.
- If your computer sleeps, the agent stops. Background commands keep running.
- A herdr-app space opened by the mod is local rather than showing the remote project.

## Test

```sh
python3 tests/test_real.py a100 tencent   # the MCP server's tools, on real machines
python3 tests/test_rc.py a100             # the launcher, without starting an agent
```

`test_real.py` works in a fresh directory under `/tmp` on the machine and
removes it afterwards. `test_rc.py` uses its own `RC_HOME`, so the real
recent list is untouched.
