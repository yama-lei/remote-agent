# pi 扩展 `remote-agent` Spec：在 pi 里用 `/remote` 开远程会话

## 1. 意图

不退出 pi，就能开一个“手在远程机器上”的会话；之后用 pi 自带的 `/resume`
接着做。远程会话必须一眼能和本地会话区分开。

## 2. 决定

| 决定 | 结论 |
|---|---|
| `/remote` 做什么 | 切换到另一个会话，cwd 是 `ra` 的影子目录。当前对话不带过去 |
| 回到本地 | 用 pi 自带的 `/resume`，没有 `/remote off` |
| 和 `ra` 的关系 | 只调 `ra` 的命令（`ls --json`、`dirs`、`init`、`sync`），Rust 侧不改 |
| 历史会话 | 和 `ra -a pi` 是同一批 |

## 3. 命令

| 命令 | 行为 |
|---|---|
| `/remote` | 选最近项目，或选一台已连接的机器再选目录 |
| `/remote <machine>` | 从 `~` 开始浏览目录（机器名可补全） |
| `/remote <machine> <dir>` | 直接进入；`dir` 可含空格 |

- 目录列表：输入即过滤；以 `/` 或 `~` 开头的输入直接跳转；空过滤时退格返回上一级；
  过滤以 `.` 开头时才显示隐藏目录。
- 项目有历史时，列出 `New session`（默认）和各条历史；没有历史就直接新建。
- 进入前执行 `ra init -a pi`，同步指令文件和 skills。
- 新建后没说话也没跑 `!` 命令就离开的会话会删掉。

## 4. 远程会话的表现

判定：会话 cwd 是 `<ra 数据目录>/projects/<machine>/<name>`，且有
`.ra/project.json`。用 `ra -a pi` 启动的会话同样适用。

| 项 | 表现 |
|---|---|
| 输入框上方 | 警示色横条 `⇄ REMOTE <machine> <远端目录>` |
| 底栏 | 替换内置 footer：远端路径、远端 git 分支、用量、上下文占比、模型 |
| 终端标题 | `⇄ <machine>:<leaf> · pi` |
| 会话名 | 首条消息或首个 `!` 命令时命名为 `⇄ <machine>:<leaf> · <首行>`，在 `/resume` 列表里可辨认 |
| 工具 | 停用本地的 `read bash edit write grep find ls powershell`，调用也会被拦 |
| `!cmd` / `!!cmd` | 经 `hc exec` 在远端目录执行，最长 600 秒 |
| 项目信任 | 自动信任，**只限** ra 数据目录里的影子目录 |
| `/resume` 进入远程会话 | 切换前执行 `ra sync`；失败只警告 |

## 5. 限制

- `/resume` 默认只列当前目录的会话；在本地和远程之间切换要先切到 All 视图（Tab）。
- 其他扩展提供的工具（subagent、monitor 等）仍在本机运行。
- `@file` 补全指向本地影子目录。

## 6. 安装

`install.sh` / `install.ps1` 总是安装 `ra`；pi 扩展和 herdr-app mods 分别询问。
不在终端里时用 `RA_INSTALL_PI`、`RA_INSTALL_MODS`（`yes`/`no`）指定，未指定则跳过。
扩展装到 `${PI_CODING_AGENT_DIR:-~/.pi/agent}/extensions/remote-agent/`。

## 7. 测试

- 单元测试（`node --test pi/remote-agent/core.test.ts`）：影子目录判定、参数解析、
  会话命名、路径显示。
- 实机验证：在真实机器上跑 pi，检查切换、工具、横条和底栏、`!cmd`、`/resume`。
