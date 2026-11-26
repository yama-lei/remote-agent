# Remote Agent 重构 Spec

项目改名为 **remote agent**（基于 hc）。在本机跑 coding agent，它的文件和 shell 工具作用在 hc 管理的远程机器上。提供两个入口：CLI `ra` 和 herdr-app mod。

## 1. 已定的决策

| 决策 | 结论 |
|---|---|
| 传输层 | 只做 hc。不做 ssh 模式。 |
| 没有 hc | 询问后安装 herdr-core（见 §4.6） |
| `ra` 的定位 | 只是启动器，不镜像 hc 的命令，不是 coding agent |
| Core 语言 | Rust，单个静态二进制，无运行时依赖 |
| `@file` 提及远端文件 | 不做 |
| Skills | 只同步 `SKILL.md`，正文首行插入两行远端目录结构说明（见 §4.4） |
| 本机平台 | Linux、macOS、Windows |
| 远程机器 | 假定有 `bash`（Linux/macOS），和现在一致 |

## 2. 结构

```
Cargo.toml                 workspace
crates/ra-core/            lib：hc 调用、项目、agent 适配、同步、MCP server
crates/ra/                 bin：命令行解析、终端 picker
mod/remote-agent/          herdr-app mod（picker）
mod/ra-new-menu/           herdr-app mod（加号菜单，fork 自 new-menu）
install.sh  install.ps1
```

一个二进制 `ra` 承担三个角色：

- **CLI**：启动器和 picker。
- **MCP server**：`ra mcp`。agent 的 MCP 配置里写的就是 `ra` 自己的绝对路径，不再依赖 `python3`。
- **Mod 的后端**：mod 通过 `exec` 调 `ra … --json` 取数据，自己只做渲染和按键过滤。

`ra-core` 的模块：

| 模块 | 职责 |
|---|---|
| `hc` | 起 `hc … --json` 子进程，解析错误，抹掉 `sshpass -p` 密码；机器列表、exec、file、后台终端 |
| `project` | 影子目录、marker 文件、最近项目列表 |
| `agents` | agent 适配表（见 §4.2） |
| `sync` | 远端指令文件、skills、commands、agents 的同步 |
| `mcp` | stdio MCP server 和 8 个工具 |

和 hc 的对接走 `hc … --json` 子进程，行为和现在一致。`hc connect` 长连接留到延迟成为问题时再换。

依赖尽量少：`serde`、`serde_json`、`crossterm`、`base64`、`tar`、`flate2`、`similar`、`unicode-width`。不用 async，并发用线程。

## 3. 命令行

```
ra                              picker：最近项目，或机器 + 目录
ra <machine>                    浏览该机器的目录
ra <machine> <dir> ["task"]     在该目录工作，可带第一条消息
ra -                            最近的项目

选项（在 machine 之前）：
  -a, --agent <name>            claude | codex | pi | opencode
  -c, --continue                继续该项目上一次会话
  -r, --resume                  打开 agent 自带的会话选择器
  -n, --dry-run                 打印命令，不执行
  -- <args>                     之后的内容原样传给 agent

子命令：
  ra ls [--json]                最近项目（JSON 给 mod 用，含机器和已装 agent）
  ra rm <machine> [dir]         忘掉一个项目，或一台机器的全部
  ra dirs <machine> [dir]       目录列表 JSON（给 picker 用）
  ra init <machine> <dir>       只准备影子目录（写全部 agent 的配置），打印路径
  ra sync [<machine> <dir>]     重新同步 skills 和指令文件；省略参数时取当前影子目录
  ra check [-a agent] <machine> <dir>   agent 是否会停在 trust 询问上（退出码 0/1）
  ra doctor                     检查 hc、agent、各机器的 rg/git
  ra mcp --machine <m> --cwd <dir> --agent <a>   MCP server（stdio）
  ra serve [<machine> [<dir>]]  把机器作为远程 MCP connector 分享出去（见 docs/serve-spec.md）
```

环境变量：`RA_HOME`（数据目录）、`RA_HC`（hc 二进制）、`RA_AGENT`（新项目的默认 agent）、`RA_<AGENT>`（某个 agent 的二进制）。

## 4. Core

### 4.1 项目和影子目录

- 数据目录：`$RA_HOME`，默认 `$XDG_DATA_HOME/ra`（`~/.local/share/ra`），Windows 为 `%LOCALAPPDATA%\ra`。
- 影子目录：`projects/<machine>/<leaf>-<hash8>`。`leaf` 是远端目录的最后一段，`hash8` 是完整远端路径的哈希。现在的 slug 把 `/` 换成 `-`，`/a/b-c` 和 `/a/b/c` 会撞到一起，这里修掉。
- Marker：影子目录里写 `.ra/project.json`，内容为 `{ "machine", "cwd", "agent", "version" }`。Mod 和 `ra sync` 靠它识别影子目录，不从目录名反推。
- 最近项目：`recent.json`，最多 50 条，字段不变。

### 4.2 Agent 适配表

每个 agent 一条记录，字段：二进制名、MCP 配置的写法、关闭本地文件/shell 工具的方式、`--continue` 和 `--resume` 对应的参数、trust 检查、读哪个指令文件。

| | claude | codex | pi | opencode |
|---|---|---|---|---|
| MCP 配置 | `--mcp-config ra-mcp.json` | `-c mcp_servers.remote…` | `.pi/mcp.json` | 项目内 `opencode.json`（`mcp.servers.remote`，`codemode: false`） |
| 关本地工具 | `--disallowedTools` | 关不掉，靠指令说明 | `--no-builtin-tools` | `permissions` 规则 deny `shell/read/edit/glob/grep` |
| 远程工具权限 | 只读工具 `--allowedTools` | 只读工具 `approval_mode="approve"` | `--approve` | `remote_*` ask，只读工具 allow |
| continue | `--continue` | `resume --last` | `--continue` | `--continue` |
| resume | `--resume` | `resume` | `--resume` | 无（命令行打不开会话列表，`-r` 报错并提示用 `-c`） |

- opencode 的值按 v2.3.0 的官方文档和 `opencode mcp list` / `opencode debug agents` 核实过。
- **agy 本期不做**：agy 1.5.9 的 MCP 只有用户级的 `~/.gemini/antigravity-cli/mcp_config.json`（`agy mcp add` 也只写这里），没有工作区级或命令行级的配置方式；写用户级配置会让 `remote` 服务器出现在所有项目里，而且一次只能指向一台机器。等 agy 支持工作区级 MCP 再加。
- **初始化时写全部 agent 的配置**：`ra init` 和每次启动都为所有用文件配置的 agent 写好配置，不只写当前选中的那个。这样在影子目录里换 agent 不需要重新准备。
- MCP server 名字保持 `remote`，工具名保持 `mcp__remote__*`。

### 4.3 MCP 工具

8 个工具原样移植，行为不变：`Bash`、`BashOutput`、`Read`、`Write`、`Edit`、`Grep`、`Glob`、`Worker`。`Worker` 改为调 `ra` 自己。

### 4.4 同步

每次启动和 `ra sync` 时做：

- 指令文件：读远端的 `CLAUDE.md`、`.claude/CLAUDE.md`、`AGENTS.md`，拼在生成的说明后面，写成影子目录的 `CLAUDE.md` 和 `AGENTS.md`。
- `.claude/commands`、`.claude/agents`：整份同步（本身就是单个 md 文件）。
- Skills（`.claude/skills/*/SKILL.md`、`.agents/skills/*/SKILL.md`）：**只同步 `SKILL.md`**，不带脚本和参考文件。在 frontmatter 之后、正文第一行插入：

  ```markdown
  > Remote skill at <machine>:<cwd>/.claude/skills/<name>/ (use mcp__remote__* tools):
  > SKILL.md  scripts/run.sh  references/api.md
  ```

  插入的内容只有这两行：远端目录位置加文件清单，以及用 MCP 访问。文件清单在同步时用一次 `find` 取得，最多列 30 个，超出的写 `… and N more`。

- 本地副本是生成物，每次同步整体覆盖，不回写远端。

### 4.5 会话 Resume

- 每个项目有独立的影子目录，所以 agent 自带的会话选择器在里面天然只列这个项目的会话。`ra` 不自己维护会话列表，只透传 `-r`。
- Picker：选中一个**最近项目**后多一步，三行：`New session`（默认）、`Continue last`、`Resume…`。新项目没有历史，跳过这一步。

### 4.6 没有 hc 时

`ra` 找不到 `hc` 时：

- 在终端里：问一句 `hc not found. Install herdr-core now? [Y/n]`，同意后执行下面的命令，再继续。
- 不在终端里：打印命令，退出码 1。
- `ra doctor` 也打印这条命令。

```sh
curl -fsSL https://releases.herdr.dev/core/install.sh | sh
```

```powershell
powershell -c "irm https://releases.herdr.dev/core/install.ps1 | iex"
```

## 5. Mod

### 5.1 `remote-agent`（原 `remote-claude`）

- 界面和按键不变。数据来自 `ra ls --json` 和 `ra dirs`；按键过滤留在 JS 里（每次按键都起进程会卡）。
- 选中最近项目后同样多一步 New / Continue / Resume。
- 找不到 `ra` 时显示安装命令。Mod 目录里不放二进制，各平台的二进制由安装脚本从 release 下载。

### 5.2 `ra-new-menu`（加号菜单）

Fork 自带的 `new-menu`，按当前 space 的情况多出几行：

| 当前 space | 多出的行 | 做什么 |
|---|---|---|
| 在远程机器上 | `Local <agent> → <machine>` | 新 tab 跑 `ra -a <agent> <machine> <当前 pane 的 cwd>` |
| 是影子目录（有 `.ra/project.json`） | `Terminal on <machine>` | 新 tab，远端 shell，目录为项目的远端 cwd |
| 同上 | `Local <agent> → <machine>` | 新 tab 跑 `ra`，目标取自 marker |
| 同上 | `<agent> on <machine>` | 新 tab，在远端直接跑 agent |

其余行和原菜单一致。herdr-app 怎么指定加号菜单用哪个 mod、`tab.new` 能否指定机器，实现时查 `~/.config/herdr-app/AGENTS.md` 确定。

### 5.3 不在本期

「针对 Remote 的体验优化」目前没有具体条目，等用起来有了具体痛点再列。

## 6. 测试

按 AGENTS.md，不写只测 mock 的测试。

- 单元测试：纯函数（影子目录命名、TOML 拼接、SKILL.md 插入说明、agent 命令行拼装、输出截断）。
- 集成测试：把 `tests/test_real.py` 和 `tests/test_rc.py` 移植成 Rust 集成测试，在真实机器上跑。用 `RA_TEST_MACHINES=a100,tencent` 指定机器，没设就跳过。

## 7. 不兼容的变化

- `rc` → `ra`，`RC_*` → `RA_*`，`rc --check` → `ra check`。
- 数据目录从 `~/.local/share/rc` 换到 `~/.local/share/ra`，影子目录命名也变了。agent 的会话历史和 trust 记录按影子目录的绝对路径存，所以**旧项目的 continue/resume 会失效一次，Claude 会重新问一次 trust**。不做迁移。
- Mod 从 `remote-claude` 改名为 `remote-agent`，`keys.json` 里的绑定要跟着改。
- Python 实现（`rc`、`hc_mcp.py`）和 `__pycache__` 删除。

## 8. 阶段

1. **Core + CLI 对等**：workspace、`ra-core`（hc、project、sync、mcp，agent 先做 claude/codex/pi）、`ra` 命令行和 picker、hc 安装提示、新的影子目录和 marker、只同步 `SKILL.md`。移植测试并跑通，删除 Python。
2. **Agent 和 Resume**：适配表补 opencode（agy 本期不做，见 §4.2）；init 写全部 agent；`-r` 和 picker 的会话步骤；`ra init`、`ra sync`。
3. **Mod**：`remote-agent` 改用 `ra`；`ra-new-menu`；`install.sh`、`install.ps1`。

每个阶段一个分支，做完汇报，得到许可后再提交。

## 附：原始想法

我计划重构一下这个项目，改为叫做remote agent （Based on hc），提供Mod和CLI两个接口
0. 和Core抽出来单独作为一个包，分别集成到Mod和CLI里面；Core能否再额外实现一个不基于hc，直接通过ssh和ssh的config file来实现的功能呢？ 比如启动的时候可以设置mode
1. 把mcp直接内置到herdr-mod里面，下载这个mod就可以在herdr-app里面拥有remote-agent的底层能力
2. 再额外做一个CLI叫做`ra` short for remote agent. 然后ra提供尽可能和hc一样的功能，额外加上remote agent的能力，我在想这部分最好是要怎么设计。（https://github.com/herdrdev/herdr-core）

3. Mod端，针对herdr-app做进一步的功能优化：
- 针对“加号”添加Terminal/Agent Tab的时候：如果是remote machine，那就添加一个启动本地Agent+remote连接的形式的选项；如果项目本身就是影子目录，那么可以直接开启一个连接到对应远程服务器的ssh连接，也可以启动一个本地remote到云端、或者是云端的Agents。
- 针对Remote的特殊性，做一些针对的体验优化

4. 针对Core：在初始化项目的时候，需要同时init好多个Agent的mcp setting； 支持agy 和 opencode；针对Core，我现在在想，目前的SKILLs是依靠直接sync过来实现的，同步有些困难，此外项目的其他文件无法通过@file来mention，这个是否可以通过hook机制，在我mention了一个file之后，让Agent读到真的file？ 我不是很想做太复杂，太复杂就会引入sshfs很麻烦

5. 针对CLI：我觉得现在的CLI也可以做一下体验优化，加上一个Session Resume的功能（在选择好Project之后）允许Session Resume？ 另外一点，还得实现一个不基于hc的配置和方案。
CLI暂时来说，我们只做一个启动器，不是一个coding agent。
