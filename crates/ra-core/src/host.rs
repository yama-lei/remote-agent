//! `ra host`: unified remote host daemon speaking both HTTP (`/mcp`, `/health`,
//! optional OAuth 2.1) and bidirectional WebSocket (`/ws`, `wire.rs` protocol)
//! on a single port, with optional Cloudflare tunnel exposure.

use std::io::{self, ErrorKind, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use serde_json::Value;
use tungstenite::handshake::server::{ErrorResponse, Request as WsRequest, Response as WsResponse};
use tungstenite::Message;

use crate::brain::BrainManager;
use crate::executor::LocalExecutor;
use crate::machines::format_ra_uri;
use crate::mcp::{Config, Server, Share};
use crate::serve::{self, Tunnel};
use crate::tenant::{self, User};
use crate::transport::Router;
use crate::wire;

pub struct Options {
    pub name: String,
    pub cwd: String,
    pub port: u16,
    pub tunnel: Tunnel,
    /// Bearer token protecting `/ws`, `/mcp`, and `/health`. `None` only with `--no-auth`.
    pub token: Option<String>,
    /// Also enable OAuth 2.1 passcode sign-in on `/mcp` for ChatGPT / Claude / Gemini.
    pub oauth: bool,
    pub passcode: String,
    pub allow_machines: Vec<String>,
    pub worker: bool,
    pub agent: String,
    pub reset: bool,
}

pub fn default_name() -> String {
    let raw = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .and_then(|o| o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string()))
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "host".into());
    let short = raw.split('.').next().unwrap_or(&raw);
    let clean: String = short.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c.to_ascii_lowercase() } else { '-' })
        .collect();
    let clean = clean.trim_matches('-').to_string();
    if clean.is_empty() { "host".into() } else { clean }
}

fn is_ws_upgrade(peeked: &[u8]) -> bool {
    let text = String::from_utf8_lossy(peeked);
    let first = text.lines().next().unwrap_or("");
    if first.starts_with("GET /ws ") || first.starts_with("GET /ws?") {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    lower.contains("\r\nupgrade: websocket") || lower.contains("\nupgrade: websocket")
}

fn extract_ws_token(req: &WsRequest) -> Option<String> {
    if let Some(auth) = req.headers().get("authorization").and_then(|v| v.to_str().ok()) {
        if let Some((scheme, tok)) = auth.trim().split_once(' ') {
            if scheme.eq_ignore_ascii_case("bearer") && !tok.trim().is_empty() {
                return Some(tok.trim().to_string());
            }
        }
    }
    if let Some(query) = req.uri().query() {
        let form = serve::parse_form(query);
        if let Some(tok) = form.get("token").filter(|t| !t.is_empty()) {
            return Some(tok.clone());
        }
    }
    None
}

fn reject_ws(status: u16, msg: &str) -> ErrorResponse {
    tungstenite::http::Response::builder()
        .status(status)
        .header("Content-Type", "text/plain")
        .body(Some(msg.to_string()))
        .unwrap()
}

fn handle_ws(
    stream: TcpStream,
    exec: Arc<LocalExecutor>,
    brain: Arc<BrainManager>,
    expected_token: Option<String>,
) {
    let _ = stream.set_read_timeout(None);
    let _ = stream.set_nodelay(true);
    let mut authed_user: Option<User> = None;
    let mut ws = match tungstenite::accept_hdr(stream, |req: &WsRequest, resp: WsResponse| {
        let path = req.uri().path();
        if path != "/ws" {
            return Err(reject_ws(404, "not found"));
        }
        let tok = extract_ws_token(req);
        match tenant::authenticate(tok.as_deref(), expected_token.as_deref()) {
            Some(user) => {
                authed_user = Some(user);
                Ok(resp)
            }
            None => Err(reject_ws(401, "unauthorized")),
        }
    }) {
        Ok(ws) => ws,
        Err(_) => return,
    };
    let user = authed_user.unwrap_or_else(|| User::owner(None));

    let _ = ws.get_mut().set_read_timeout(Some(Duration::from_millis(5)));
    let (tx, rx) = mpsc::channel::<String>();
    let mut attached: Vec<String> = Vec::new();

    loop {
        while let Ok(frame) = rx.try_recv() {
            if ws.send(Message::Text(frame)).is_err() {
                brain.detach_client(&attached);
                return;
            }
        }
        match ws.read() {
            Ok(Message::Text(text)) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else { continue };
                let kind = msg.get("type").and_then(Value::as_str).unwrap_or("");
                if kind == "req" {
                    let id = msg.get("id").and_then(Value::as_u64).unwrap_or(0);
                    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                    if !user.allow_host_exec && method != "ping" {
                        let _ = tx.send(wire::encode_err(
                            id,
                            "forbidden: member users cannot run direct host commands; use --brain mode",
                        ).to_string());
                        continue;
                    }
                    let (exec, tx) = (exec.clone(), tx.clone());
                    std::thread::spawn(move || {
                        if let Some(reply) = wire::handle_frame(&exec, &msg) {
                            let _ = tx.send(reply.to_string());
                        }
                    });
                } else if kind.starts_with("brain_") || kind == "rev_res" {
                    brain.handle_client_frame(&user, &msg, &tx, &mut attached);
                }
            }
            Ok(Message::Ping(payload)) => {
                if ws.send(Message::Pong(payload)).is_err() {
                    brain.detach_client(&attached);
                    return;
                }
            }
            Ok(Message::Close(_)) => {
                let _ = ws.close(None);
                brain.detach_client(&attached);
                return;
            }
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => {
                brain.detach_client(&attached);
                return;
            }
        }
    }
}

fn splice_http(mut client: TcpStream, internal_port: u16) {
    let _ = client.set_read_timeout(None);
    let Ok(mut upstream) = TcpStream::connect(("127.0.0.1", internal_port)) else {
        return;
    };
    let (Ok(mut c_read), Ok(mut u_write)) = (client.try_clone(), upstream.try_clone()) else {
        return;
    };
    let t = std::thread::spawn(move || {
        let _ = io::copy(&mut c_read, &mut u_write);
        let _ = u_write.shutdown(Shutdown::Write);
    });
    let _ = io::copy(&mut upstream, &mut client);
    let _ = client.shutdown(Shutdown::Write);
    let _ = t.join();
}

pub fn run(opts: Options) -> Result<(), String> {
    let exec = Arc::new(LocalExecutor::new());
    let brain = Arc::new(BrainManager::new());
    let router = Arc::new(Router::with_local(exec.clone()));
    let share = Share { also: opts.allow_machines.clone(), worker: opts.worker };
    let cfg = Config {
        machine: "local".into(),
        cwd: opts.cwd.clone(),
        agent: opts.agent.clone(),
        share: Some(share),
    };
    let server = Arc::new(Server::with_router(cfg.clone(), router));

    let serve_opts = serve::Options {
        cfg,
        port: 0,
        tunnel: Tunnel::None,
        auth: opts.oauth,
        passcode: opts.passcode.clone(),
        reset: opts.reset,
        bearer_token: opts.token.clone(),
    };
    let internal_port = serve::spawn_http(&serve_opts, &opts.name, server, Some(brain.clone()))?;

    let listener = TcpListener::bind(("127.0.0.1", opts.port))
        .map_err(|e| format!("cannot listen on 127.0.0.1:{}: {e}", opts.port))?;
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(opts.port);

    let origin = serve::start_tunnel(&opts.tunnel, port)?
        .unwrap_or_else(|| format!("http://127.0.0.1:{port}"));
    let ra_uri = format_ra_uri(
        &opts.name,
        &origin,
        opts.token.as_deref(),
        (!opts.cwd.is_empty()).then_some(opts.cwd.as_str()),
    );

    println!("ra host: serving {} ({})", opts.name, if opts.cwd.is_empty() { "~" } else { &opts.cwd });
    println!("  connect  {ra_uri}");
    println!("  add      ra add {} {:?}", opts.name, ra_uri);
    println!("  mcp URL  {origin}/mcp");
    println!("  admin UI {origin}/admin");
    let users = tenant::load_users().len();
    let accounts = tenant::load_accounts().len();
    if users > 0 || accounts > 0 {
        println!("  tenants  {users} users, {accounts} pool accounts");
    }
    if opts.oauth {
        println!("  passcode {}", opts.passcode.trim().to_lowercase());
    } else if opts.token.is_none() && users == 0 {
        println!("  auth     none: anyone with the URL can run commands here");
    }
    let _ = io::stdout().flush();

    for stream in listener.incoming().flatten() {
        let exec = exec.clone();
        let brain = brain.clone();
        let token = opts.token.clone();
        std::thread::spawn(move || {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut peek_buf = [0u8; 4096];
            let Ok(n) = stream.peek(&mut peek_buf) else { return };
            if n == 0 {
                return;
            }
            if is_ws_upgrade(&peek_buf[..n]) {
                handle_ws(stream, exec, brain, token);
            } else {
                splice_http(stream, internal_port);
            }
        });
    }
    Ok(())
}
