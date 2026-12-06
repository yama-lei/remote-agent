# remote agent (`ra`)

Remote Agent (ra) 是一个依赖herdr-core构建的工具，用于方便地赋予任何Agent更方便的远程编程能力。
- 所有的认证和网络都是依赖本机： 不需要在对应服务器上安装Coding Agent、不需要在对应服务器登录、不需要在对应服务器配置纯净的网络环境
- 减少封号风险： 只需要在本地登录一次Claude，不需要反代、不需要多机登录，网络环境统一、干净。
- 技术实现： 将本机封装为mcp，启动agent连接远程服务器的项目（disable local的部分工具 + 通过mcp加上一些远程的工具）
- 简单易用、依赖少 
![ra-cli-preview](image.png)

<!-- TODO： 加上中文注释 -->
Run your coding agent (Claude Code, Codex, pi, opencode or agy) on your computer,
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
- One or more agents: `claude`, `codex`, `pi`, `opencode`, `agy`
- Remote machine: `rg` and `git` recommended (falls back to `grep`/`find`
  without `rg`; nothing to undo edits with without `git`)

## Install

```sh
./install.sh          # Windows: .\install.ps1
ra doctor
```

The script builds `ra` with cargo and copies it to `~/.local/bin`
(`RA_BIN_DIR` changes that), or downloads `ra-<os>-<arch>` from
`RA_RELEASE_URL` when that is set. It then asks about each optional part it
finds a home for:

| Part | Asked when | Answer without a question |
|---|---|---|
| [pi extension](#in-pi) into `~/.pi/agent/extensions` | `pi` is installed | `RA_INSTALL_PI=yes` or `no` |
| herdr-app mods, copied and checked | `~/.config/herdr-app/mods` exists | `RA_INSTALL_MODS=yes` or `no` |

Without a terminal and without the variable, a part is skipped. These are
herdr-app mods; no `herdr` (terminal) plugin is installed.

Upgrading from `rc`: with the mods, the script moves the old `remote-claude` mod out of
`mods/`, points its `keys.json` binding at `remote-agent` (a copy is kept as
`keys.json.before-ra`), and `install.sh` removes a dead `rc` link to this
checkout. Old projects in `~/.local/share/rc` are not migrated.

`ra doctor` checks `hc`, the installed
agents, and what each machine has (`rg`, `git`).

## Quick start

```sh
ra                          # pick a recent project, or a machine and a folder
ra a100                     # browse a100's folders
ra a100 ~/proj              # work in ~/proj on a100
ra a100 ~/proj "task"       # with a first message
ra -                        # the most recent project
ra -a codex a100 ~/proj     # with Codex; also pi, opencode, agy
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
ra serve [<machine> [<dir>]]  # share a machine as a remote connector (see below)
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

## In pi

With the extension installed, a running pi can start a session on a machine:

```
/remote                    pick a recent project, or a machine and a folder
/remote a100               browse a100's folders
/remote a100 ~/proj        go straight there
```

It is a new session (the current conversation stays where it was), or one of
the project's earlier ones. Go back, or return later, with pi's `/resume`; press
Tab there to see sessions of all folders. The sessions are the same ones
`ra -a pi` uses.

A remote session has a `⇄ REMOTE` bar above the editor, its own footer with the
remote path and git branch, `⇄ <machine>:<folder>` as terminal title and session
name, and `!command` runs on the machine. pi's local file and shell tools are
off; **tools from your other extensions still run on this computer**. Details:
[docs/pi-remote-spec.md](docs/pi-remote-spec.md).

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

## Sharing a machine as a connector (`ra serve`)

`ra serve` puts the same tools on the internet as a remote MCP server, so
someone else can add it as a connector in Claude (claude.ai, Desktop, Claude
Code), ChatGPT (developer mode) or Gemini (Connected apps) and work on this
computer, or on another hc machine, from there.

```sh
ra serve                         # this computer, home folder, anonymous Cloudflare tunnel
ra serve local ~/proj            # a folder
ra serve a100 ~/proj             # an hc machine instead of this computer
ra serve local ~/proj --tunnel mytunnel --hostname mcp.example.com   # named tunnel
ra serve --tunnel none --port 8765                                   # your own proxy
```

It prints the connector URL (`https://…/mcp`) and a passcode. The person adds
the URL as a custom connector; the connector registers itself (OAuth dynamic
client registration) and opens a sign-in page that asks for the passcode.
Tokens last an hour and refresh for 30 days; `--reset` signs everyone out.

| | |
|---|---|
| Transport | Streamable HTTP at `/mcp`; tool calls answer as SSE with a keepalive, so long commands outlive Cloudflare's 100 s limit |
| Sign-in | built-in OAuth 2.1: RFC 9728/8414 discovery, DCR, PKCE S256, rotating refresh tokens, stored hashed in `$RA_HOME/serve/oauth.json` |
| Passcode | random each start, or `RA_SERVE_PASSCODE`; 10 wrong tries lock sign-in until restart |
| Machines | only the shared one; `--allow-machine <m>` adds more |
| Worker | hidden: it would start an agent with your login. `--worker` offers it |
| Tunnel | `quick` (default, needs `cloudflared`, new URL each start), `<name>` with `--hostname` (route its DNS first: `cloudflared tunnel route dns <name> <host>`), or `none` |
| `--no-auth` | no sign-in at all; only behind something that authenticates, such as Cloudflare Access on a named tunnel |

Whoever signs in can run any command as you on the shared machine. Share the
passcode only with people you would give a shell to, and stop `ra serve` when done.

## Agents

| | Claude Code | Codex | pi | opencode | agy |
|---|---|---|---|---|---|
| Remote tools | `--mcp-config ra-mcp.json` | `-c mcp_servers.remote…` | `.pi/mcp.json` | `opencode.json` | `.agents/mcp_config.json` |
| Local file and shell tools | off | **stay on** (Codex cannot turn them off) | off (`--no-builtin-tools`) | denied by permission rules | denied by `--settings` rules |
| Read, Grep, Glob, BashOutput | no prompt | no prompt | no prompt | no prompt | no prompt |
| Bash, Write, Edit, Worker | your permission mode | asks | no prompt (pi never asks) | asks | your permission mode |
| `-c` | `--continue` | `resume --last` | `--continue` | `--continue` | `--continue` |
| `-r` | `--resume` | `resume` | `--resume` | not available | not available |

Every start (and `ra init`) writes the settings of all five agents, so you can
switch agents in a project without preparing it again.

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
| `RA_CLOUDFLARED` | `cloudflared` | the `cloudflared` binary (`ra serve`) |
| `RA_SERVE_PASSCODE` | random | a fixed passcode for `ra serve` |
| `RA_CLAUDE`, `RA_CODEX`, `RA_PI`, `RA_OPENCODE`, `RA_AGY` | the agent's name | the program to run for that agent |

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
node --test pi/remote-agent/core.test.ts     # the pi extension's helpers
```

The machine tests work in a fresh directory under `/tmp` on the first machine
and remove it afterwards, use their own `RA_HOME`, and never start a real agent.
