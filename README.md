# remote agent (`ra`)

Remote Agent (`ra`) 是一个纯 Rust 单二进制工具，将 **AI Coding Agent 的“大脑（模型/账号/网络）”与“手脚（代码/Shell/工具环境）”彻底解耦**：

- **零 `hc` 强依赖，多传输协议统一**：支持无 SSH 的 `ra host`（WSS + Cloudflare Tunnel）、普通 `ssh://`、任意 `--via` 通道（Docker / K8s / WSL / tailcat），并向下兼容已有 `hc://` 机器。
- **多 Agent 通用**：原生支持 `claude`、`codex`、`pi`、`opencode`、`agy`。
- **正向 / 反向 / 三端任意路由**：
  - **正向（默认，模拟 Remote-SSH）**：本机跑 Agent，手脚在远端服务器；
  - **反向（等价 `cc-remote`）**：账号/网络在远端 VPS（`--brain`），本机零安装 Agent、零登录，但代码和工具全在本机执行；
  - **三端**：本机交互，大脑在 VPS，手脚在 GPU 机。
- **多用户 VPS Brain 端 + 账号池 + 额度统计 + 内置 `/admin` Web 管理台**：每用户独立鉴权与目录隔离、共享 OAuth/API Key 多凭证池、自动采集 token/费用并支持配额拦截。
- **纯 Rust 通用 ACP Proxy（`ra acp`）**：原生接入 Zed / `acpc` / paseo 等 ACP 客户端，统一还原原生 Diff、路径映射与细粒度权限审批（`acceptEdits` + 安全 Bash 前缀）。
![ra-cli-preview](assets/image.png)

Three parts:

- **`ra`** — one static binary, written in Rust (zero runtime dependencies). Acts as launcher/picker, standalone `LocalExecutor` + `ra mcp` server, `ra host` remote server (WSS + HTTP MCP + `/admin` Web UI), `ra acp` universal ACP proxy, and `ra serve` public Connector.
- **`thirdparty_plugin/herdr/mod/{remote-agent,ra-new-menu}`** — herdr-app UI for picking projects, adding `ra://`/`ssh://` hosts inline, and toggling remote `--brain`.
- **`thirdparty_plugin/pi/remote-agent`** — pi `/remote` extension (now uses `ra exec`, zero `hc` required).

## Requirements

- **No `hc` required** for `ra://` (`ra host`), `ssh://`, `--via`, or `local`. (`hc` remains optional for legacy herdr-core machines and `Worker` terminals.)
- `cloudflared` (only on the `ra host` / `ra serve` machine when using Cloudflare tunnels).
- One or more coding agents on whichever side runs as **Brain**: `claude`, `codex`, `pi`, `opencode`, `agy`.
- Target **Hand** machine: `rg` and `git` recommended (falls back cleanly without `rg`).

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
ra add [<name>] <uri>             # save a machine: ra://..., ssh://..., hc://..., ws://..., wss://...
ra add <name> --via "<cmd>"       # save a custom stdio transport (docker, kubectl, wsl, tailcat)
ra hosts [--json]                 # list saved machines
ra rm-host <name>                 # remove a saved machine
ra ls [--json]                    # recent projects + all machines (saved + optional hc)
ra rm <machine> [dir]             # forget one project, or all of a machine's
ra exec <machine> [--cwd d] <cmd> # run a command on any machine
ra init <machine> <dir>           # only make the project's local folder; prints its path
ra sync [<machine> <dir>]         # copy skills and instructions again
ra doctor                         # check ra, agents, saved hosts, and optional hc machines
ra dirs <machine> [dir]           # folders inside dir, as JSON (used by pickers)
ra check [-a agent] <machine> <dir>
ra mcp --machine <m> --cwd <dir> --agent <a>
ra node --stdio                   # speak the ra wire protocol over stdin/stdout
ra serve [<machine> [<dir>]]      # share a machine as an OAuth 2.1 MCP connector
```

## No-SSH Remote Host (`ra host`), Multi-User Brain & Account Pool

Expose any server without configuring SSH (single port for `/ws`, `/mcp`, `/health`, and `/admin`):

```sh
# On the remote server (or one-liner: ./install.sh host):
ra host ~/proj
# Prints:
#   connect  ra://gpu01@xxxx.trycloudflare.com?token=...
#   add      ra add gpu01 "ra://gpu01@xxxx.trycloudflare.com?token=..."
#   admin UI https://xxxx.trycloudflare.com/admin

# On your computer (no local Hub, no SSH, no hc needed):
ra add "ra://gpu01@xxxx.trycloudflare.com?token=..."
ra gpu01 ~/proj                            # forward: local agent -> remote gpu01
ra --brain vps local ~/proj                # reverse: remote VPS agent -> local files/shell
ra --brain vps gpu01 ~/proj                # 3-way: VPS brain -> gpu01 hand
```

### Multi-User Brain, OAuth/API-Key Credential Pool & Usage Quotas

On a shared VPS running `ra host`, manage isolated tenant users, a shared pool of OAuth profiles / API keys, and usage quotas via CLI or the built-in Web Console at `GET /admin`:

```sh
# Create isolated users (each gets a dedicated ra://user@host?token=... URI & isolated directory)
ra host user add alice --daily-usd 5.0 --max-concurrent 2 --origin https://vps.example.com
ra host user ls

# Add OAuth profile accounts and/or API-key accounts to the pool
ra host account add claude claude-pro-1 --oauth
ra host account login claude claude-pro-1
ra host account add claude claude-api-1 --api-key sk-ant-...
ra host account ls

# Inspect per-user and per-account token & USD usage
ra host usage --days 30
```

## Universal ACP Proxy (`ra acp`)

Point any ACP client (Zed, `acpc`, paseo) at `ra acp` for native diff rendering, path rewriting, and unified fine-grained permissions (auto-allow read-only tools, in-project `acceptEdits`, and safe Bash prefix allow-listing blocking compound commands):

```json
"agent_servers": {
  "Claude (gpu01)": { "command": "ra", "args": ["acp", "-a", "claude", "gpu01", "/srv/app"] },
  "Claude (VPS Brain -> Local)": { "command": "ra", "args": ["acp", "--brain", "vps", "-a", "claude", "local"] }
}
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
cargo test                                         # unit tests + standalone/host/serve/brain/acp E2E tests (no hc needed)
RA_TEST_MACHINES=a100,tencent cargo test           # also legacy hc launcher & MCP tests on real hc machines
node --test thirdparty_plugin/pi/remote-agent/core.test.ts
```

The machine tests work in a fresh directory under `/tmp` on the first machine
and remove it afterwards, use their own `RA_HOME`, and never start a real agent.
