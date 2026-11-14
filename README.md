# remote agent (`ra`)

Run your coding agent (Claude Code, Codex, pi or opencode) on your computer,
with your login and network, while its hands work on a remote machine managed
by [hc](https://herdr.dev) (herdr-core). The remote machine only needs `hc`.

Three parts:

- **`ra`** — one binary, written in Rust. It is the launcher (starts an agent
  bound to `machine:dir`, writes its MCP settings, copies skills and
  `AGENTS.md`, keeps a list of recent projects, has a picker) and, as
  `ra mcp`, the MCP server that maps file and shell tools to `hc` commands.
- **`mod/remote-agent`** — herdr-app UI for the same picker.
- **`mod/ra-new-menu`** — herdr-app's + menu with rows for remote projects.

`ra` is only a launcher: the agent itself is the one you already use.

## Requirements

- `hc` on this computer, with at least one connected machine
  (`hc machine add user@host`, `hc machine ls`). Without `hc`, `ra` offers to
  install herdr-core:
  - macOS / Linux: `curl -fsSL https://releases.herdr.dev/core/install.sh | sh`
  - Windows: `powershell -c "irm https://releases.herdr.dev/core/install.ps1 | iex"`
- One or more agents: `claude`, `codex`, `pi`, `opencode`
- Remote machine: `rg` and `git` recommended (falls back to `grep`/`find`
  without `rg`; nothing to undo edits with without `git`)

## Install

```sh
./install.sh          # Windows: .\install.ps1
ra doctor
```

The script builds `ra` with cargo and copies it to `~/.local/bin`
(`RA_BIN_DIR` changes that), or downloads `ra-<os>-<arch>` from
`RA_RELEASE_URL` when that is set. If `~/.config/herdr-app/mods` exists it
copies both mods there and checks them. `ra doctor` checks `hc`, the installed
agents, and what each machine has (`rg`, `git`).

## Quick start

```sh
ra                          # pick a recent project, or a machine and a folder
ra a100                     # browse a100's folders
ra a100 ~/proj              # work in ~/proj on a100
ra a100 ~/proj "task"       # with a first message
ra -                        # the most recent project
ra -a codex a100 ~/proj     # with Codex; also pi, opencode
ra -c a100 ~/proj           # continue the project's last conversation
ra -r a100 ~/proj           # choose from the agent's list of this project's conversations
ra a100 ~/proj -- --model x # anything after -- goes to the agent
ra -n a100 ~/proj           # print the command instead of running it
```

A project remembers its last agent, so `ra -` and the picker reopen it with
the same one. `RA_AGENT=codex` changes the default for new projects.

Other commands:

```sh
ra ls [--json]              # recent projects (JSON form is for the mods)
ra rm <machine> [dir]       # forget one project, or all of a machine's
ra init <machine> <dir>     # only make the project's local folder; prints its path
ra sync [<machine> <dir>]   # copy skills and instructions again (no arguments: the project of the current folder)
ra doctor                   # check hc, agents, machines
ra dirs <machine> [dir]     # folders inside dir, as JSON (used by pickers)
ra check [-a agent] <machine> <dir>   # would the agent start without asking to trust the folder?
ra mcp --machine <m> --cwd <dir> --agent <a>   # the MCP server (stdio)
```

## The picker

`ra` with no folder opens a list in the terminal:

| Key | Does |
|---|---|
| ↑ ↓ | move |
| Enter | choose a recent project; enter a machine or a folder; "Open this folder" starts |
| → / ← | into the folder / up one folder (Backspace on an empty filter also goes up) |
| typing | filters; a word starting with `/` or `~` goes to that folder |
| Tab | next agent |
| Esc | clear the filter, then back, then quit |

After choosing a recent project it asks which session: **New session**,
**Continue the last session**, or **Resume a session…** (the agent's own list;
Claude Code, Codex and pi have one). Folders that hold a git repository are
marked `git`. Hidden folders appear when the filter starts with a dot.

## In herdr-app

**`remote-agent`**: bind a key in `~/.config/herdr-app/keys.json`:

```json
"global": { "ctrl-shift-r": "mod.open:remote-agent" }
```

It lists recent projects and machines, walks a machine's folders, asks which
session for a recent project, and has the agents as buttons at the top right
(Tab also switches). It opens a new local space running `ra`.

**`ra-new-menu`**: Herdr's + menu, plus rows for the remote project the space
belongs to:

| The space | Extra rows | Does |
|---|---|---|
| is on another machine | `Local <agent> → <machine>` | a new space on this computer running `ra -a <agent> <machine> <the focused pane's folder>` |
| is a project's local folder (has `.ra/project.json`) | `Terminal on <machine>` | a new tab: a shell there, in the project's folder |
| same | `Local <agent> → <machine>` | a new tab running `ra` for that project |
| same | `<agent> on <machine>` | a new tab: the agent running there |

The tab bar's + opens the mod named `new-menu`, and shipped mods are Herdr's
to update, so `install.sh` does not replace it. Either bind a key:

```json
"global": { "ctrl-shift-n": "mod.open:ra-new-menu" }
```

or make the + button use it: `herdr-app do mod.clone --name tabs --as ra-tabs`,
change `mod: "new-menu"` to `mod: "ra-new-menu"` in
`~/.config/herdr-app/mods/ra-tabs/main.js`, and name `ra-tabs` in place of
`tabs` in your layout.

## The MCP server (`ra mcp`)

A stdio MCP server inside the same binary. Every tool call becomes an `hc`
invocation (`hc exec`, `hc file`, `hc run`), so SSH, credentials and
reconnects stay in `hc`.

```sh
ra mcp --machine a100 --cwd ~/proj --agent claude
```

Tools: `Bash`, `BashOutput`, `Read`, `Write`, `Edit`, `Grep`, `Glob`,
`Worker`. `Read` returns images for PNG/JPG/GIF/WebP. `Bash` takes one
machine, a list, or a comma-separated string to run on several machines at
once; `machine: "local"` reaches your own computer from any tool.

## Agents

| | Claude Code | Codex | pi | opencode |
|---|---|---|---|---|
| Remote tools | `--mcp-config ra-mcp.json` | `-c mcp_servers.remote…` | `.pi/mcp.json` | `opencode.json` |
| Local file and shell tools | off | **stay on** (Codex cannot turn them off) | off (`--no-builtin-tools`) | denied by permission rules |
| Read, Grep, Glob, BashOutput | no prompt | no prompt | no prompt | no prompt |
| Bash, Write, Edit, Worker | your permission mode | asks | no prompt (pi never asks) | asks |
| `-c` | `--continue` | `resume --last` | `--continue` | `--continue` |
| `-r` | `--resume` | `resume` | `--resume` | not available |

Every start (and `ra init`) writes the settings of all four agents, so you can
switch agents in a project without preparing it again.

With Codex, the generated `AGENTS.md` says its own shell and patch tools act
on your computer and the project's work goes through `mcp__remote__*`. That is
an instruction, not a lock: watch for a local `exec` where a remote one was meant.

agy (Antigravity CLI) is not supported: it only reads MCP servers from its
user-level settings, which cannot point at one machine per project.

## What a session gets

| Tool | Runs |
|---|---|
| `mcp__remote__Bash`, `BashOutput` | `hc exec` / `hc run --bg` on the machine |
| `mcp__remote__Read`, `Write`, `Edit` | `hc file` on the machine |
| `mcp__remote__Grep`, `Glob` | ripgrep on the machine (grep/find without it) |
| `mcp__remote__Worker` | another local session of the same agent, bound to a machine, in an hc terminal |
| subagents, skills, web tools, memory | on your computer, as usual |

Each remote project has a local folder,
`~/.local/share/ra/projects/<machine>/<folder>-<hash>` (`RA_HOME` moves
`~/.local/share/ra`). It holds:

- `.ra/project.json`: which machine and folder it stands for
- the generated `CLAUDE.md` and `AGENTS.md`, with the remote project's own
  instructions appended
- each agent's MCP settings
- the remote project's `.claude/commands` and `.claude/agents`
- of its skills (`.claude/skills`, `.agents/skills`), **only each `SKILL.md`**,
  with two lines added after the front matter that say where the skill's
  other files are on the machine and that they are read with `mcp__remote__*`

## Settings

| Env | Default | Meaning |
|---|---|---|
| `RA_AGENT` | `claude` | agent for new projects |
| `RA_HOME` | `~/.local/share/ra` | where projects and the recent list are kept |
| `RA_HC` | `hc` | the `hc` binary |
| `RA_CLAUDE`, `RA_CODEX`, `RA_PI`, `RA_OPENCODE` | the agent's name | the program to run for that agent |

## Limits

- Undo and rewind do not restore remote files; use git on the machine.
- `@file` completion and IDE diffs refer to the local folder, not the machine.
- Foreground commands end after 600 seconds; use `run_in_background`.
- If your computer sleeps, the agent stops. Background commands keep running.
- A herdr-app space opened by the mod is local rather than showing the remote project.

## Test

```sh
cargo test                                   # unit tests
RA_TEST_MACHINES=a100,tencent cargo test     # also the launcher and the MCP tools, on real machines
```

The machine tests work in a fresh directory under `/tmp` on the first machine
and remove it afterwards, use their own `RA_HOME`, and never start a real agent.
