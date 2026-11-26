# `ra serve` Spec：把一台机器作为远程 MCP connector 分享出去

## 1. 意图

在本机启动 `ra serve`，得到一个 HTTPS 地址。别人把它作为 connector 加到
Claude（claude.ai / Desktop / Claude Code）、ChatGPT（开发者模式）或 Gemini
（Connected Apps），授权之后就能用 `Bash`、`Read`、`Edit` 等工具操作这台机器。

## 2. 三家 connector 的共同要求（2026-11 查证）

| 要求 | Claude | ChatGPT | Gemini |
|---|---|---|---|
| 公网 HTTPS | ✓ | ✓ | ✓ |
| Streamable HTTP | ✓ | 必须 | ✓ |
| 无认证 | ✓ | ✓（开发者模式） | 未写明 |
| 自定义请求头 / API key | beta，仅部分组织 | ✗ | ✗ |
| OAuth：PKCE S256 | 必须 | ✓ | ✓ |
| OAuth：RFC 9728 + 8414 发现 | 必须（401 + `resource_metadata`） | ✓ | ✓ |
| OAuth：DCR (RFC 7591) | ✓（CIMD 优先，没有就回落到 DCR） | ✓ | ✓ |
| refresh token | 要轮换；`offline_access` | 要 `offline_access` | — |

结论：**Streamable HTTP + OAuth 2.1（PKCE、发现、DCR、refresh 轮换）** 是三家都能用的
唯一方案。不做 CIMD（要去抓取 client 的 HTTPS 文档，需要引入 TLS 客户端），三家都能回落到 DCR。

## 3. 命令行

```
ra serve [<machine>] [<dir>]       默认 local 和 ~
  --tunnel quick|none|<name>       quick（默认）= 匿名 trycloudflare.com；
                                   <name> = 已经建好的 named tunnel，必须配 --hostname；
                                   none = 只监听本地
  --hostname <host>                named tunnel 对应的域名（DNS 由用户自己 route）
  --port <n>                       本地端口，默认 8765，只绑 127.0.0.1
  --no-auth                        关闭内置 OAuth（例如 named tunnel 前面已经有 Cloudflare Access）
  --allow-machine <m>              还允许调用方用 machine 参数访问的机器，可以重复
  --worker                         开放 Worker 工具（默认关闭）
  --reset                          清空已注册的 client 和 token
```

`RA_SERVE_PASSCODE` 可以固定口令，否则每次启动随机生成并打印出来。

## 4. 设计

```
connector ──HTTPS──► cloudflared ──HTTP──► ra serve (127.0.0.1:port)
                                            ├─ /.well-known/*  发现
                                            ├─ /register /authorize /token  OAuth
                                            └─ /mcp            Streamable HTTP → mcp::Server
```

- **MCP**：`POST /mcp` 接收一条 JSON-RPC 消息。通知和响应回 202；请求回
  `application/json`。`tools/call` 在客户端接受 `text/event-stream` 时用 SSE 回复，
  每 15 秒发一行注释作为心跳，避免 Cloudflare 的 100 秒首字节超时（524）。`GET`/`DELETE` 回 405。
  不维护会话（不发 `Mcp-Session-Id`）。
- **工具复用**：stdio 和 HTTP 共用同一个 `mcp::Server` 和同一个消息处理函数。
- **基础 URL**：由每个请求的 `Host` 和 `X-Forwarded-Proto` 推出来（cloudflared 会转发这两个头），
  所以 quick tunnel 的随机域名不需要提前知道。
- **OAuth（内置的最小授权服务器）**
  - `GET /.well-known/oauth-protected-resource[/mcp]`：`resource = <base>/mcp`，
    `authorization_servers = [<base>]`
  - `GET /.well-known/oauth-authorization-server`（以及 `openid-configuration`）
  - `POST /register`：DCR。`redirect_uris` 只接受 https 或者 http 回环地址；
    请求 `client_secret_*` 的 client 会拿到 secret，之后换 token 时必须带上
  - `GET /authorize`：授权页，显示 client 名称、回跳域名、被分享的 `machine:dir`，要求输入口令；
    `POST /authorize` 校验口令后发 code（5 分钟，一次性，绑定 PKCE challenge）。
    回环 redirect 比对时不看端口。口令累计错 10 次后拒绝一切授权，直到重启
  - `POST /token`（form）：`authorization_code`（校验 PKCE）和 `refresh_token`（轮换，旧的立即失效）。
    access token 1 小时，refresh token 30 天，错误一律用 `invalid_grant` 之类的标准码
  - 未带或带了无效 token 访问 `/mcp`：返回 401，带
    `WWW-Authenticate: Bearer resource_metadata="<base>/.well-known/oauth-protected-resource/mcp"`
  - 状态存在 `$RA_HOME/serve/oauth.json`（0600），只存 token 的 SHA-256。
    重启后已经连上的 connector 还能继续用（named tunnel 域名不变时有意义）
- **权限收窄**（serve 模式下）
  - `machine` 参数只能是被分享的机器，以及 `--allow-machine` 列出的机器
  - `Worker` 默认不出现在 `tools/list` 里：它会用主人的登录在主人电脑上启动 agent
  - 工具加上 `annotations`（`readOnlyHint` 等），ChatGPT 和 Gemini 会据此决定是否二次确认
  - `instructions` 说明这是别人分享出来的机器

## 5. 测试

`crates/ra/tests/serve.rs`：启动 `ra serve local <tmp> --tunnel none`，用真实 HTTP 走完
发现 → DCR → authorize（错误口令和正确口令）→ token → refresh 轮换 → `initialize` /
`tools/list`；本机装了 `hc` 时，再用 `Bash` 和 `Read` 走一次 SSE 回复。
不测 cloudflared（要联网），只单元测试它输出里 URL 的解析。

## 6. 不在本期

CIMD、多用户 / 多口令、撤销单个 client 的命令、Cloudflare Access 的自动配置
（只写文档：named tunnel 加 `--no-auth`，前面放 Access 应用）。
