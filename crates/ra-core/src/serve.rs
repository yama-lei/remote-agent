//! `ra serve`: share a machine as a remote MCP connector.
//!
//! An HTTP server on 127.0.0.1 speaks MCP's Streamable HTTP transport at `/mcp`
//! and is its own minimal OAuth 2.1 authorization server (discovery, dynamic
//! client registration, PKCE, rotating refresh tokens), which is what Claude,
//! ChatGPT and Gemini all accept. The person who adds the connector signs in
//! with a passcode the owner gives them. cloudflared puts it on the internet.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tiny_http::{Header, Method, Request, Response};

use crate::brain::BrainManager;
use crate::machines::format_ra_uri;
use crate::mcp::{self, Server};
use crate::project;
use crate::tenant::{self, CredentialKind, NewUserOpts, Role};

const ACCESS_TTL: u64 = 3600;
const REFRESH_TTL: u64 = 30 * 24 * 3600;
const CODE_TTL: u64 = 300;
const MAX_BODY: u64 = 8 << 20;
const MAX_FAILURES: u32 = 10;
const KEEPALIVE: Duration = Duration::from_secs(15);
const SCOPES: [&str; 2] = ["mcp", "offline_access"];

pub enum Tunnel {
    None,
    Quick,
    Named { name: String, hostname: String },
}

pub struct Options {
    pub cfg: mcp::Config,
    pub port: u16,
    pub tunnel: Tunnel,
    pub auth: bool,
    pub passcode: String,
    pub reset: bool,
    /// Optional static Bearer token accepted on `/mcp` and `/health` (used by `ra host`).
    pub bearer_token: Option<String>,
}

// ---------------------------------------------------------------- helpers

pub fn random_token(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::getrandom(&mut buf).expect("the system's random source works");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
}

/// A passcode that is easy to read out: three groups of four letters and digits.
pub fn new_passcode() -> String {
    const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    let mut buf = [0u8; 12];
    getrandom::getrandom(&mut buf).expect("the system's random source works");
    let chars: Vec<char> = buf.iter().map(|b| ALPHABET[*b as usize % ALPHABET.len()] as char).collect();
    chars.chunks(4).map(|c| c.iter().collect::<String>()).collect::<Vec<_>>().join("-")
}

fn sha256_b64(s: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(s.as_bytes()))
}

pub(crate) fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (bytes[i], hex) {
            (b'+', _) => out.push(b' '),
            (b'%', Some(b)) => { out.push(b); i += 2; }
            (b, _) => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn percent_encode(s: &str) -> String {
    s.bytes().map(|b| match b {
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
        _ => format!("%{b:02X}"),
    }).collect()
}

/// `a=1&b=2` into a map (later keys win).
pub fn parse_form(s: &str) -> HashMap<String, String> {
    s.split('&').filter(|p| !p.is_empty()).map(|p| {
        let (k, v) = p.split_once('=').unwrap_or((p, ""));
        (percent_decode(k), percent_decode(v))
    }).collect()
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

/// `https://a.b:8/x` → `a.b:8`
fn authority(uri: &str) -> &str {
    let rest = uri.split_once("://").map(|(_, r)| r).unwrap_or(uri);
    rest.split(['/', '?', '#']).next().unwrap_or("")
}

fn host_of(authority: &str) -> &str {
    if let Some(rest) = authority.strip_prefix('[') {
        return rest.split(']').next().unwrap_or("");
    }
    authority.rsplit_once(':').filter(|(_, p)| p.chars().all(|c| c.is_ascii_digit()))
        .map(|(h, _)| h).unwrap_or(authority)
}

fn is_loopback(uri: &str) -> bool {
    uri.starts_with("http://") && matches!(host_of(authority(uri)), "localhost" | "127.0.0.1" | "::1")
}

/// A redirect URI we accept at registration: https, or http on a loopback address.
pub fn redirect_allowed(uri: &str) -> bool {
    !uri.contains('#') && !authority(uri).is_empty() && (uri.starts_with("https://") || is_loopback(uri))
}

/// Whether `asked` matches a registered redirect URI. Loopback URIs match on any port (RFC 8252 7.3).
pub fn redirect_matches(registered: &str, asked: &str) -> bool {
    if registered == asked {
        return true;
    }
    if !(is_loopback(registered) && is_loopback(asked)) {
        return false;
    }
    let strip = |u: &str| {
        let auth = authority(u);
        format!("{}{}", host_of(auth), &u["http://".len() + auth.len()..])
    };
    strip(registered) == strip(asked)
}

/// The URL of a quick tunnel in a line of cloudflared's output.
pub fn quick_url(line: &str) -> Option<String> {
    let start = line.find("https://")?;
    let url: String = line[start..].chars().take_while(|c| !c.is_whitespace() && *c != '|').collect();
    url.ends_with(".trycloudflare.com").then_some(url)
}

// ------------------------------------------------------------------ state

#[derive(Clone)]
struct Client {
    name: String,
    redirect_uris: Vec<String>,
    secret: Option<String>, // SHA-256
}

#[derive(Clone)]
struct Grant {
    client_id: String,
    scope: String,
    expires: u64,
}

struct Code {
    client_id: String,
    redirect_uri: String,
    challenge: String,
    scope: String,
    expires: u64,
}

#[derive(Default)]
struct State {
    clients: HashMap<String, Client>,
    access: HashMap<String, Grant>,  // by SHA-256 of the token
    refresh: HashMap<String, Grant>, // same
    codes: HashMap<String, Code>,    // in memory only
    failures: u32,
}

impl State {
    fn path() -> PathBuf {
        project::data_home().join("serve").join("oauth.json")
    }

    fn load() -> State {
        let Ok(text) = std::fs::read_to_string(Self::path()) else { return State::default() };
        let Ok(v) = serde_json::from_str::<Value>(&text) else { return State::default() };
        let grants = |key: &str| -> HashMap<String, Grant> {
            v[key].as_object().map(|m| m.iter().filter_map(|(k, g)| Some((k.clone(), Grant {
                client_id: g["client_id"].as_str()?.to_string(),
                scope: g["scope"].as_str().unwrap_or("mcp").to_string(),
                expires: g["expires"].as_u64()?,
            }))).collect()).unwrap_or_default()
        };
        let clients = v["clients"].as_object().map(|m| m.iter().map(|(k, c)| (k.clone(), Client {
            name: c["name"].as_str().unwrap_or("").to_string(),
            redirect_uris: c["redirect_uris"].as_array().map(|a| a.iter()
                .filter_map(|u| u.as_str().map(str::to_string)).collect()).unwrap_or_default(),
            secret: c["secret"].as_str().map(str::to_string),
        })).collect()).unwrap_or_default();
        let mut s = State { clients, access: grants("access"), refresh: grants("refresh"), ..State::default() };
        s.expire();
        s
    }

    fn save(&self) {
        let grants = |m: &HashMap<String, Grant>| -> Value {
            m.iter().map(|(k, g)| (k.clone(), json!({
                "client_id": g.client_id, "scope": g.scope, "expires": g.expires }))).collect()
        };
        let v = json!({
            "clients": self.clients.iter().map(|(k, c)| (k.clone(), json!({
                "name": c.name, "redirect_uris": c.redirect_uris, "secret": c.secret })))
                .collect::<serde_json::Map<_, _>>(),
            "access": grants(&self.access),
            "refresh": grants(&self.refresh),
        });
        let path = Self::path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension("tmp");
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        if let Ok(mut f) = opts.open(&tmp) {
            if f.write_all(v.to_string().as_bytes()).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }

    fn expire(&mut self) {
        let now = project::now();
        self.access.retain(|_, g| g.expires > now);
        self.refresh.retain(|_, g| g.expires > now);
        self.codes.retain(|_, c| c.expires > now);
    }

    /// A new access and refresh token for a client.
    fn issue(&mut self, client_id: &str, scope: &str) -> Value {
        let (access, refresh) = (random_token(32), random_token(32));
        let now = project::now();
        let grant = |ttl| Grant { client_id: client_id.to_string(), scope: scope.to_string(), expires: now + ttl };
        self.access.insert(sha256_b64(&access), grant(ACCESS_TTL));
        self.refresh.insert(sha256_b64(&refresh), grant(REFRESH_TTL));
        self.save();
        json!({ "access_token": access, "token_type": "Bearer", "expires_in": ACCESS_TTL,
                "refresh_token": refresh, "scope": scope })
    }
}

// ------------------------------------------------------------------- http

struct Http {
    server: Arc<Server>,
    state: Mutex<State>,
    auth: bool,
    passcode: String,
    bearer_token: Option<String>,
    place: String,
    brain: Option<Arc<BrainManager>>,
}

type Reply = Response<std::io::Cursor<Vec<u8>>>;

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("a valid header")
}

fn with_cors(r: Reply) -> Reply {
    r.with_header(header("Access-Control-Allow-Origin", "*"))
        .with_header(header("Access-Control-Allow-Headers",
                            "Authorization, Content-Type, Accept, Mcp-Protocol-Version, Mcp-Session-Id"))
        .with_header(header("Access-Control-Allow-Methods", "GET, POST, OPTIONS"))
        .with_header(header("Access-Control-Expose-Headers", "WWW-Authenticate"))
}

fn json_reply(status: u16, v: &Value) -> Reply {
    Response::from_data(v.to_string().into_bytes()).with_status_code(status)
        .with_header(header("Content-Type", "application/json"))
        .with_header(header("Cache-Control", "no-store"))
}

fn html_reply(status: u16, body: &str) -> Reply {
    Response::from_data(body.as_bytes().to_vec()).with_status_code(status)
        .with_header(header("Content-Type", "text/html; charset=utf-8"))
        .with_header(header("Cache-Control", "no-store"))
        .with_header(header("X-Frame-Options", "DENY"))
        .with_header(header("Content-Security-Policy", "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; form-action *"))
}

fn empty(status: u16) -> Reply {
    Response::from_data(vec![]).with_status_code(status)
}

fn redirect(to: &str) -> Reply {
    empty(302).with_header(header("Location", to)).with_header(header("Cache-Control", "no-store"))
}

fn oauth_error(status: u16, error: &str, description: &str) -> Reply {
    json_reply(status, &json!({ "error": error, "error_description": description }))
}

fn get_header<'a>(req: &'a Request, name: &str) -> Option<&'a str> {
    req.headers().iter().find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name)).map(|h| h.value.as_str())
}

/// The public origin the request came to, e.g. `https://x.trycloudflare.com`.
fn base_url(req: &Request) -> String {
    let host = get_header(req, "X-Forwarded-Host").or_else(|| get_header(req, "Host")).unwrap_or("127.0.0.1");
    let host = host.split(',').next().unwrap_or(host).trim();
    let proto = get_header(req, "X-Forwarded-Proto").map(|p| p.split(',').next().unwrap_or(p).trim().to_string())
        .unwrap_or_else(|| if matches!(host_of(host), "localhost" | "127.0.0.1" | "::1") { "http".into() } else { "https".into() });
    format!("{proto}://{host}")
}

fn read_body(req: &mut Request) -> Result<String, Reply> {
    let mut body = String::new();
    req.as_reader().take(MAX_BODY + 1).read_to_string(&mut body)
        .map_err(|_| oauth_error(400, "invalid_request", "the body is not UTF-8"))?;
    if body.len() as u64 > MAX_BODY {
        return Err(empty(413));
    }
    Ok(body)
}

impl Http {
    fn resource_metadata(&self, base: &str) -> Value {
        json!({
            "resource": format!("{base}/mcp"),
            "authorization_servers": [base],
            "scopes_supported": SCOPES,
            "bearer_methods_supported": ["header"],
            "resource_name": format!("ra: {}", self.place),
        })
    }

    fn server_metadata(&self, base: &str) -> Value {
        json!({
            "issuer": base,
            "authorization_endpoint": format!("{base}/authorize"),
            "token_endpoint": format!("{base}/token"),
            "registration_endpoint": format!("{base}/register"),
            "response_types_supported": ["code"],
            "response_modes_supported": ["query"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none", "client_secret_post", "client_secret_basic"],
            "scopes_supported": SCOPES,
            "authorization_response_iss_parameter_supported": true,
        })
    }

    fn handle(self: &Arc<Self>, mut req: Request) {
        let base = base_url(&req);
        let url = req.url().to_string();
        let (path, query) = url.split_once('?').unwrap_or((&url, ""));
        let method = req.method().clone();
        let reply = match (&method, path) {
            (Method::Options, _) => empty(204),
            (Method::Get, "/") => html_reply(200, &self.page("ra serve", &format!(
                "<p>This is an MCP server sharing <b>{}</b>.</p><p>Add <code>{}/mcp</code> as a connector.</p>",
                html_escape(&self.place), html_escape(&base)))),
            (Method::Get, "/.well-known/oauth-protected-resource" | "/.well-known/oauth-protected-resource/mcp")
                if self.auth => json_reply(200, &self.resource_metadata(&base)),
            (Method::Get, "/.well-known/oauth-authorization-server" | "/.well-known/oauth-authorization-server/mcp"
                | "/.well-known/openid-configuration") if self.auth => json_reply(200, &self.server_metadata(&base)),
            (Method::Post, "/register") if self.auth => match read_body(&mut req) {
                Ok(body) => self.register(&body),
                Err(r) => r,
            },
            (Method::Get, "/authorize") if self.auth => self.authorize(&parse_form(query), None, &base),
            (Method::Post, "/authorize") if self.auth => match read_body(&mut req) {
                Ok(body) => { let form = parse_form(&body); self.authorize(&form, form.get("passcode").map(String::as_str), &base) }
                Err(r) => r,
            },
            (Method::Post, "/token") if self.auth => {
                let basic = get_header(&req, "Authorization").map(str::to_string);
                match read_body(&mut req) {
                    Ok(body) => self.token(&parse_form(&body), basic.as_deref()),
                    Err(r) => r,
                }
            }
            (Method::Get, "/health") => {
                if let Some(r) = self.unauthorized(&req, &base) {
                    r
                } else {
                    json_reply(200, &json!({
                        "ok": true,
                        "version": crate::VERSION,
                        "protocol": crate::wire::PROTOCOL,
                        "os": std::env::consts::OS,
                        "arch": std::env::consts::ARCH,
                        "agents": crate::agents::installed(),
                        "tools": {
                            "rg": crate::agents::which("rg").is_some(),
                            "git": crate::agents::which("git").is_some(),
                        },
                    }))
                }
            }
            (Method::Get, "/admin") | (Method::Get, "/admin/") => {
                html_reply(200, crate::admin_ui::ADMIN_HTML)
            }
            (method, p) if p.starts_with("/admin/api/") => {
                self.admin_api(method.clone(), p.to_string(), query.to_string(), &mut req, &base)
            }
            (Method::Post, "/mcp") => {
                if let Some(r) = self.unauthorized_for_mcp(&req, &base) {
                    r
                } else {
                    return self.mcp(req);
                }
            }
            (_, "/mcp") => empty(405).with_header(header("Allow", "POST")),
            _ => empty(404),
        };
        let _ = req.respond(with_cors(reply));
    }

    fn bearer_of(req: &Request) -> Option<String> {
        get_header(req, "Authorization").and_then(|h| {
            let (scheme, token) = h.trim().split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then(|| token.trim().to_string())
        })
    }

    fn challenge_401(&self, req: &Request, base: &str) -> Reply {
        let challenge = format!(
            "Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource/mcp\", scope=\"{}\"{}",
            SCOPES.join(" "), if get_header(req, "Authorization").is_some() { ", error=\"invalid_token\"" } else { "" });
        json_reply(401, &json!({ "error": "invalid_token", "error_description": "sign in to use this server" }))
            .with_header(header("WWW-Authenticate", &challenge))
    }

    /// A 401 for a request without a valid access token.
    fn unauthorized(&self, req: &Request, base: &str) -> Option<Reply> {
        let has_users = !tenant::load_users().is_empty();
        if !self.auth && self.bearer_token.is_none() && !has_users {
            return None;
        }
        let token = Self::bearer_of(req);
        let valid = token.as_deref().is_some_and(|t| {
            if tenant::authenticate(Some(t), self.bearer_token.as_deref()).is_some() {
                return true;
            }
            if !self.auth {
                return false;
            }
            let mut st = self.state.lock().unwrap();
            st.expire();
            st.access.contains_key(&sha256_b64(t))
        });
        if valid {
            return None;
        }
        Some(self.challenge_401(req, base))
    }

    /// Like `unauthorized`, additionally enforcing `allow_host_exec` for tenant users on `/mcp`.
    fn unauthorized_for_mcp(&self, req: &Request, base: &str) -> Option<Reply> {
        let has_users = !tenant::load_users().is_empty();
        if !self.auth && self.bearer_token.is_none() && !has_users {
            return None;
        }
        let token = Self::bearer_of(req);
        if let Some(t) = token.as_deref() {
            if let Some(user) = tenant::authenticate(Some(t), self.bearer_token.as_deref()) {
                return if user.allow_host_exec {
                    None
                } else {
                    Some(json_reply(403, &json!({ "error": "forbidden", "error_description": "user does not have direct host MCP access" })))
                };
            }
            if self.auth {
                let mut st = self.state.lock().unwrap();
                st.expire();
                if st.access.contains_key(&sha256_b64(t)) {
                    return None;
                }
            }
        }
        Some(self.challenge_401(req, base))
    }

    fn admin_api(&self, method: Method, path: String, query: String, req: &mut Request, base: &str) -> Reply {
        let token = Self::bearer_of(req);
        let Some(user) = tenant::authenticate(token.as_deref(), self.bearer_token.as_deref()) else {
            return self.challenge_401(req, base);
        };
        if !user.is_admin() {
            return json_reply(403, &json!({ "error": "admin role required" }));
        }
        let sub = path.strip_prefix("/admin/api").unwrap_or("");
        let parse_json = |req: &mut Request| -> Result<Value, Reply> {
            let body = read_body(req)?;
            serde_json::from_str::<Value>(&body)
                .map_err(|_| json_reply(400, &json!({ "error": "invalid JSON body" })))
        };
        match (method, sub) {
            (Method::Get, "/status") => {
                let sessions = self.brain.as_ref().map(|b| b.list_sessions()).unwrap_or_default();
                json_reply(200, &json!({
                    "ok": true,
                    "version": crate::VERSION,
                    "place": self.place,
                    "public_url": base,
                    "me": { "id": user.id, "role": user.role.as_str() },
                    "all_agents": crate::agents::ALL,
                    "brain": self.brain.is_some(),
                    "users": tenant::load_users().len(),
                    "accounts": tenant::load_accounts().len(),
                    "active_sessions": sessions.iter().filter(|s| s["state"] == "running").count(),
                    "agents": crate::agents::installed(),
                }))
            }
            (Method::Get, "/users") => {
                let list: Vec<Value> = tenant::load_users().iter().map(tenant::User::to_public_json).collect();
                json_reply(200, &json!({ "users": list }))
            }
            (Method::Post, "/users") => {
                let body = match parse_json(req) { Ok(v) => v, Err(r) => return r };
                let id = body.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                let role = Role::from_str(body.get("role").and_then(Value::as_str).unwrap_or("member"));
                let opts = NewUserOpts {
                    id,
                    role,
                    allow_host_exec: body.get("allow_host_exec").and_then(Value::as_bool),
                    allowed_agents: body.get("allowed_agents").and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                        .unwrap_or_default(),
                    max_concurrent: body.get("max_concurrent").and_then(Value::as_u64).unwrap_or(4) as u32,
                    daily_limit_usd: body.get("daily_limit_usd").and_then(Value::as_f64),
                    monthly_limit_usd: body.get("monthly_limit_usd").and_then(Value::as_f64),
                    daily_limit_tokens: body.get("daily_limit_tokens").and_then(Value::as_u64),
                };
                match tenant::create_user(opts) {
                    Ok((u, tok)) => {
                        let uri = format_ra_uri(&u.id, base, Some(&tok), None);
                        json_reply(201, &json!({ "user": u.to_public_json(), "token": tok, "connect_uri": uri }))
                    }
                    Err(e) => json_reply(400, &json!({ "error": e })),
                }
            }
            (Method::Patch, p) if p.starts_with("/users/") => {
                let id = &p["/users/".len()..];
                let body = match parse_json(req) { Ok(v) => v, Err(r) => return r };
                match tenant::update_user(id, &body) {
                    Ok(u) => json_reply(200, &json!({ "user": u.to_public_json() })),
                    Err(e) => json_reply(404, &json!({ "error": e })),
                }
            }
            (Method::Post, p) if p.starts_with("/users/") && p.ends_with("/rotate") => {
                let id = &p["/users/".len()..p.len() - "/rotate".len()];
                match tenant::rotate_user_token(id) {
                    Ok(tok) => {
                        let uri = format_ra_uri(id, base, Some(&tok), None);
                        json_reply(200, &json!({ "id": id, "token": tok, "connect_uri": uri }))
                    }
                    Err(e) => json_reply(404, &json!({ "error": e })),
                }
            }
            (Method::Delete, p) if p.starts_with("/users/") => {
                let id = &p["/users/".len()..];
                match tenant::delete_user(id) {
                    Ok(true) => json_reply(200, &json!({ "deleted": id })),
                    Ok(false) => json_reply(404, &json!({ "error": format!("no user {id:?}") })),
                    Err(e) => json_reply(500, &json!({ "error": e })),
                }
            }
            (Method::Get, "/accounts") => {
                let list: Vec<Value> = tenant::load_accounts().iter().map(tenant::Account::to_public_json).collect();
                json_reply(200, &json!({ "accounts": list }))
            }
            (Method::Post, "/accounts") => {
                let body = match parse_json(req) { Ok(v) => v, Err(r) => return r };
                let id = body.get("id").and_then(Value::as_str).unwrap_or("");
                let agent = body.get("agent").and_then(Value::as_str).unwrap_or("claude");
                let kind = CredentialKind::from_str(body.get("kind").and_then(Value::as_str).unwrap_or("oauth"));
                let weight = body.get("weight").and_then(Value::as_u64).unwrap_or(1) as u32;
                let mut env: HashMap<String, String> = body.get("env").and_then(Value::as_object)
                    .map(|m| m.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect())
                    .unwrap_or_default();
                if let Some(key) = body.get("api_key").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    env.insert(tenant::default_api_key_var(agent).into(), key.to_string());
                }
                match tenant::add_account(id, agent, kind, env, weight) {
                    Ok(a) => json_reply(201, &json!({ "account": a.to_public_json() })),
                    Err(e) => json_reply(400, &json!({ "error": e })),
                }
            }
            (Method::Patch, p) if p.starts_with("/accounts/") => {
                let id = &p["/accounts/".len()..];
                let body = match parse_json(req) { Ok(v) => v, Err(r) => return r };
                match tenant::update_account(id, &body) {
                    Ok(a) => json_reply(200, &json!({ "account": a.to_public_json() })),
                    Err(e) => json_reply(404, &json!({ "error": e })),
                }
            }
            (Method::Delete, p) if p.starts_with("/accounts/") => {
                let id = &p["/accounts/".len()..];
                match tenant::delete_account(id) {
                    Ok(true) => json_reply(200, &json!({ "deleted": id })),
                    Ok(false) => json_reply(404, &json!({ "error": format!("no account {id:?}") })),
                    Err(e) => json_reply(500, &json!({ "error": e })),
                }
            }
            (Method::Get, "/usage") => {
                let q = parse_form(&query);
                let days = q.get("days").and_then(|s| s.parse::<u64>().ok()).unwrap_or(30);
                let since = if days == 0 { 0 } else { project::now().saturating_sub(days * 86_400) };
                let recs = tenant::load_usage(since);
                let fu = q.get("user").map(String::as_str).filter(|s| !s.is_empty());
                let fa = q.get("account").map(String::as_str).filter(|s| !s.is_empty());
                json_reply(200, &tenant::summarize_usage(&recs, fu, fa))
            }
            (Method::Get, "/sessions") => {
                let list = self.brain.as_ref().map(|b| b.list_sessions()).unwrap_or_default();
                json_reply(200, &json!({ "sessions": list }))
            }
            (Method::Delete, p) if p.starts_with("/sessions/") => {
                let sid = &p["/sessions/".len()..];
                let killed = self.brain.as_ref().is_some_and(|b| b.admin_kill(sid));
                if killed {
                    json_reply(200, &json!({ "killed": sid }))
                } else {
                    json_reply(404, &json!({ "error": format!("no session {sid:?}") }))
                }
            }
            _ => json_reply(404, &json!({ "error": "unknown admin endpoint" })),
        }
    }

    fn register(&self, body: &str) -> Reply {
        let Ok(meta) = serde_json::from_str::<Value>(body) else {
            return oauth_error(400, "invalid_client_metadata", "the body is not JSON");
        };
        let uris: Vec<String> = meta["redirect_uris"].as_array().map(|a| a.iter()
            .filter_map(|u| u.as_str().map(str::to_string)).collect()).unwrap_or_default();
        if uris.is_empty() || !uris.iter().all(|u| redirect_allowed(u)) {
            return oauth_error(400, "invalid_redirect_uri",
                               "redirect_uris must be https, or http on a loopback address");
        }
        let method = meta["token_endpoint_auth_method"].as_str().unwrap_or("none").to_string();
        if !matches!(method.as_str(), "none" | "client_secret_post" | "client_secret_basic") {
            return oauth_error(400, "invalid_client_metadata", "unsupported token_endpoint_auth_method");
        }
        let id = random_token(16);
        let secret = (method != "none").then(|| random_token(32));
        let name = meta["client_name"].as_str().unwrap_or("").chars().take(100).collect::<String>();
        let mut st = self.state.lock().unwrap();
        st.clients.insert(id.clone(), Client {
            name: name.clone(), redirect_uris: uris.clone(), secret: secret.as_deref().map(sha256_b64) });
        st.save();
        let mut out = json!({
            "client_id": id, "client_id_issued_at": project::now(), "client_name": name,
            "redirect_uris": uris, "token_endpoint_auth_method": method,
            "grant_types": ["authorization_code", "refresh_token"], "response_types": ["code"],
        });
        if let Some(secret) = secret {
            out["client_secret"] = json!(secret);
            out["client_secret_expires_at"] = json!(0);
        }
        json_reply(201, &out)
    }

    fn page(&self, title: &str, body: &str) -> String {
        format!("<!doctype html><html><head><meta charset=utf-8>\
            <meta name=viewport content=\"width=device-width,initial-scale=1\"><title>{}</title>\
            <style>body{{font:16px/1.5 system-ui,sans-serif;max-width:32rem;margin:3rem auto;padding:0 1rem;\
            color:#222;background:#fafafa}}@media(prefers-color-scheme:dark){{body{{color:#ddd;background:#181818}}}}\
            input{{font:inherit;padding:.4rem;width:100%;box-sizing:border-box;margin:.5rem 0}}\
            button{{font:inherit;padding:.4rem 1rem;margin-right:.5rem}}.warn{{color:#b45309}}\
            code{{word-break:break-all}}</style></head><body><h2>{}</h2>{}</body></html>",
            html_escape(title), html_escape(title), body)
    }

    /// GET shows the sign-in page; POST checks the passcode and sends the code back.
    fn authorize(&self, p: &HashMap<String, String>, passcode: Option<&str>, base: &str) -> Reply {
        let get = |k: &str| p.get(k).map(String::as_str).unwrap_or("");
        let (client_id, redirect_uri) = (get("client_id"), get("redirect_uri"));
        let client = self.state.lock().unwrap().clients.get(client_id).cloned();
        let Some(client) = client else {
            return html_reply(400, &self.page("Unknown client", "<p>This connector is not registered here. \
                Remove it and add it again.</p>"));
        };
        // With a single registered URI the parameter may be left out (RFC 6749 4.1.1).
        let redirect_uri = if redirect_uri.is_empty() && client.redirect_uris.len() == 1 {
            client.redirect_uris[0].clone()
        } else {
            redirect_uri.to_string()
        };
        if !client.redirect_uris.iter().any(|r| redirect_matches(r, &redirect_uri)) {
            return html_reply(400, &self.page("Wrong redirect", "<p>The redirect URI does not match the \
                connector's registration.</p>"));
        }
        // From here on, errors go back to the client.
        let back = |params: &[(&str, &str)]| {
            let mut to = redirect_uri.clone();
            to.push(if to.contains('?') { '&' } else { '?' });
            let mut all: Vec<(&str, &str)> = params.to_vec();
            if !get("state").is_empty() {
                all.push(("state", get("state")));
            }
            all.push(("iss", base));
            to.push_str(&all.iter().map(|(k, v)| format!("{k}={}", percent_encode(v))).collect::<Vec<_>>().join("&"));
            redirect(&to)
        };
        if get("response_type") != "code" {
            return back(&[("error", "unsupported_response_type")]);
        }
        if get("code_challenge").is_empty() || get("code_challenge_method") != "S256" {
            return back(&[("error", "invalid_request"), ("error_description", "PKCE with S256 is required")]);
        }
        if p.contains_key("deny") {
            return back(&[("error", "access_denied")]);
        }
        let locked = self.state.lock().unwrap().failures >= MAX_FAILURES;
        if locked {
            return html_reply(403, &self.page("Locked", "<p>Too many wrong passcodes. Ask the owner to \
                restart <code>ra serve</code>.</p>"));
        }
        let mut wrong = false;
        if let Some(given) = passcode {
            let given: String = given.trim().to_lowercase();
            if same(&given, &self.passcode) {
                let code = random_token(32);
                let scope = if get("scope").is_empty() { "mcp".to_string() } else { get("scope").to_string() };
                let mut st = self.state.lock().unwrap();
                st.failures = 0;
                st.codes.insert(sha256_b64(&code), Code {
                    client_id: client_id.to_string(), redirect_uri: redirect_uri.clone(),
                    challenge: get("code_challenge").to_string(), scope, expires: project::now() + CODE_TTL });
                return back(&[("code", &code)]);
            }
            self.state.lock().unwrap().failures += 1;
            wrong = true;
        }
        let hidden: String = p.iter().filter(|(k, _)| !matches!(k.as_str(), "passcode" | "deny" | "allow"))
            .map(|(k, v)| format!("<input type=hidden name=\"{}\" value=\"{}\">", html_escape(k), html_escape(v)))
            .collect();
        let target = host_of(authority(&redirect_uri)).to_string();
        let loopback = if is_loopback(&redirect_uri) {
            "<p class=warn>It sends you back to a program on your own computer.</p>"
        } else { "" };
        let name = if client.name.is_empty() { "A connector".to_string() } else { html_escape(&client.name) };
        html_reply(if wrong { 401 } else { 200 }, &self.page("Connect to ra", &format!(
            "<p><b>{name}</b> wants to run commands and edit files on <b>{}</b>.</p>\
             <p>After you sign in it returns to <b>{}</b>.</p>{loopback}\
             <form method=post action=\"/authorize\">{hidden}\
             <label>Passcode from the owner<input name=passcode autocomplete=off autofocus required></label>\
             {}<button name=allow value=1>Allow</button>\
             <button name=deny value=1 formnovalidate>Deny</button></form>",
            html_escape(&self.place), html_escape(&target),
            if wrong { "<p class=warn>Wrong passcode.</p>" } else { "" })))
    }

    fn token(&self, p: &HashMap<String, String>, basic: Option<&str>) -> Reply {
        let get = |k: &str| p.get(k).map(String::as_str).unwrap_or("");
        // Client authentication: HTTP Basic or form fields.
        let (mut client_id, mut secret) = (get("client_id").to_string(), get("client_secret").to_string());
        if let Some(b) = basic.and_then(|h| h.trim().strip_prefix("Basic ").or_else(|| h.trim().strip_prefix("basic "))) {
            if let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b.trim()) {
                let raw = String::from_utf8_lossy(&raw).into_owned();
                if let Some((id, s)) = raw.split_once(':') {
                    client_id = percent_decode(id);
                    secret = percent_decode(s);
                }
            }
        }
        let mut st = self.state.lock().unwrap();
        st.expire();
        let Some(client) = st.clients.get(&client_id).cloned() else {
            return oauth_error(401, "invalid_client", "unknown client");
        };
        if let Some(hash) = &client.secret {
            if !same(&sha256_b64(&secret), hash) {
                return oauth_error(401, "invalid_client", "wrong client secret");
            }
        }
        match get("grant_type") {
            "authorization_code" => {
                let Some(code) = st.codes.remove(&sha256_b64(get("code"))) else {
                    return oauth_error(400, "invalid_grant", "the code is unknown, used or expired");
                };
                if code.client_id != client_id {
                    return oauth_error(400, "invalid_grant", "the code belongs to another client");
                }
                if !get("redirect_uri").is_empty() && get("redirect_uri") != code.redirect_uri {
                    return oauth_error(400, "invalid_grant", "redirect_uri does not match");
                }
                if !same(&sha256_b64(get("code_verifier")), &code.challenge) {
                    return oauth_error(400, "invalid_grant", "code_verifier does not match");
                }
                json_reply(200, &st.issue(&client_id, &code.scope))
            }
            "refresh_token" => {
                let key = sha256_b64(get("refresh_token"));
                match st.refresh.get(&key).cloned() {
                    Some(g) if g.client_id == client_id => {
                        st.refresh.remove(&key);
                        json_reply(200, &st.issue(&client_id, &g.scope))
                    }
                    _ => oauth_error(400, "invalid_grant", "the refresh token is unknown or expired"),
                }
            }
            _ => oauth_error(400, "unsupported_grant_type", "use authorization_code or refresh_token"),
        }
    }

    /// Streamable HTTP: one JSON-RPC message (or a batch) per POST.
    fn mcp(self: &Arc<Self>, mut req: Request) {
        let body = match read_body(&mut req) {
            Ok(b) => b,
            Err(r) => { let _ = req.respond(with_cors(r)); return; }
        };
        let Ok(msg) = serde_json::from_str::<Value>(&body) else {
            let _ = req.respond(with_cors(json_reply(400, &json!({ "jsonrpc": "2.0", "id": null,
                "error": { "code": -32700, "message": "parse error" } }))));
            return;
        };
        let wants_stream = get_header(&req, "Accept").is_some_and(|a| a.contains("text/event-stream"));
        let is_call = msg.get("method").and_then(Value::as_str) == Some("tools/call") && msg.get("id").is_some();
        if is_call && wants_stream {
            return self.stream(req, msg);
        }
        let reply = match &msg {
            Value::Array(list) => {
                let out: Vec<Value> = list.iter().filter_map(|m| mcp::handle(&self.server, m)).collect();
                if out.is_empty() { None } else { Some(Value::Array(out)) }
            }
            m => mcp::handle(&self.server, m),
        };
        let r = match reply {
            Some(v) => json_reply(200, &v),
            None => empty(202),
        };
        let _ = req.respond(with_cors(r));
    }

    /// Answer a tool call as server-sent events, with a comment every few seconds so
    /// proxies (Cloudflare gives up after 100 s of silence) keep the request open.
    fn stream(self: &Arc<Self>, req: Request, msg: Value) {
        let (tx, rx) = mpsc::channel();
        let me = self.clone();
        std::thread::spawn(move || { let _ = tx.send(mcp::handle(&me.server, &msg)); });
        let mut w = req.into_writer();
        let chunk = |w: &mut Box<dyn Write + Send>, data: &str| -> std::io::Result<()> {
            write!(w, "{:x}\r\n{data}\r\n", data.len())?;
            w.flush()
        };
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache, no-transform\r\n\
                    X-Accel-Buffering: no\r\nAccess-Control-Allow-Origin: *\r\nTransfer-Encoding: chunked\r\n\r\n";
        if w.write_all(head.as_bytes()).and_then(|_| w.flush()).is_err() {
            return;
        }
        if chunk(&mut w, ": started\n\n").is_err() {
            return;
        }
        loop {
            match rx.recv_timeout(KEEPALIVE) {
                Ok(reply) => {
                    if let Some(reply) = reply {
                        let _ = chunk(&mut w, &format!("event: message\ndata: {reply}\n\n"));
                    }
                    let _ = w.write_all(b"0\r\n\r\n").and_then(|_| w.flush());
                    return;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if chunk(&mut w, ": keepalive\n\n").is_err() {
                        return;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = w.write_all(b"0\r\n\r\n").and_then(|_| w.flush());
                    return;
                }
            }
        }
    }
}

// ----------------------------------------------------------------- tunnel

/// Start cloudflared; returns once the public origin is known.
pub(crate) fn start_tunnel(tunnel: &Tunnel, port: u16) -> Result<Option<String>, String> {
    let local = format!("http://127.0.0.1:{port}");
    let mut cmd = Command::new(std::env::var("RA_CLOUDFLARED").unwrap_or_else(|_| "cloudflared".into()));
    cmd.arg("tunnel").arg("--no-autoupdate");
    match tunnel {
        Tunnel::None => return Ok(None),
        Tunnel::Quick => { cmd.args(["--url", &local]); }
        Tunnel::Named { name, .. } => { cmd.args(["run", "--url", &local, name]); }
    }
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()
        .map_err(|e| format!("cannot start cloudflared ({e}). Install it: \
            https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/"))?;
    let stderr = child.stderr.take().expect("piped stderr");
    let (tx, rx) = mpsc::channel::<Result<String, String>>();
    let named = match tunnel { Tunnel::Named { hostname, .. } => Some(format!("https://{hostname}")), _ => None };
    std::thread::spawn(move || {
        let mut tx = Some(tx);
        let mut tail: Vec<String> = vec![];
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if let Some(t) = &tx {
                let found = match &named {
                    None => quick_url(&line),
                    Some(url) => line.contains("Registered tunnel connection").then(|| url.clone()),
                };
                if let Some(url) = found {
                    let _ = t.send(Ok(url));
                    tx = None;
                }
                tail.push(line);
                if tail.len() > 20 { tail.remove(0); }
            } else if line.contains(" ERR ") {
                eprintln!("cloudflared: {line}");
            }
        }
        let _ = child.wait();
        match tx {
            Some(t) => { let _ = t.send(Err(format!("cloudflared stopped:\n{}", tail.join("\n")))); }
            None => {
                eprintln!("ra serve: cloudflared stopped, so the server is no longer reachable");
                std::process::exit(1);
            }
        }
    });
    match rx.recv_timeout(Duration::from_secs(60)) {
        Ok(r) => r.map(Some),
        Err(_) => Err("cloudflared did not come up within 60 seconds".into()),
    }
}

// ------------------------------------------------------------------- main

/// Start the HTTP/OAuth/MCP/Admin server on an ephemeral loopback port in the background.
/// `name` is the host's public name (`ra host --name`), shown instead of the executor's `local`.
pub(crate) fn spawn_http(opts: &Options, name: &str, server: Arc<Server>, brain: Option<Arc<BrainManager>>) -> Result<u16, String> {
    let place = format!("{}:{}", name, if opts.cfg.cwd.is_empty() { "~" } else { &opts.cfg.cwd });
    let http = tiny_http::Server::http(("127.0.0.1", 0))
        .map_err(|e| format!("cannot start internal HTTP server: {e}"))?;
    let port = http.server_addr().to_ip().map(|a| a.port()).ok_or("no internal HTTP port")?;
    if opts.reset {
        let _ = std::fs::remove_file(State::path());
    }
    let app = Arc::new(Http {
        server,
        state: Mutex::new(State::load()),
        auth: opts.auth,
        passcode: opts.passcode.trim().to_lowercase(),
        bearer_token: opts.bearer_token.clone(),
        place,
        brain,
    });
    std::thread::spawn(move || {
        for req in http.incoming_requests() {
            let app = app.clone();
            std::thread::spawn(move || app.handle(req));
        }
    });
    Ok(port)
}

pub fn run(opts: Options) -> Result<(), String> {
    let place = format!("{}:{}", opts.cfg.machine, if opts.cfg.cwd.is_empty() { "~" } else { &opts.cfg.cwd });
    let http = tiny_http::Server::http(("127.0.0.1", opts.port))
        .map_err(|e| format!("cannot listen on 127.0.0.1:{}: {e}", opts.port))?;
    let port = http.server_addr().to_ip().map(|a| a.port()).unwrap_or(opts.port);
    if opts.reset {
        let _ = std::fs::remove_file(State::path());
    }
    let app = Arc::new(Http {
        server: Arc::new(Server::new(opts.cfg)),
        state: Mutex::new(State::load()),
        auth: opts.auth,
        passcode: opts.passcode.trim().to_lowercase(),
        bearer_token: opts.bearer_token,
        place: place.clone(),
        brain: None,
    });
    let origin = start_tunnel(&opts.tunnel, port)?.unwrap_or_else(|| format!("http://127.0.0.1:{port}"));
    println!("ra serve: sharing {place}");
    println!("  connector URL  {origin}/mcp");
    if opts.auth {
        println!("  passcode       {}", app.passcode);
        println!("Add the URL as a custom connector (Claude: Settings > Connectors; ChatGPT: developer mode;\n\
                  Gemini: Connected apps), then enter the passcode on the sign-in page.");
    } else {
        println!("  auth           none: anyone with the URL can run commands here");
    }
    let _ = std::io::stdout().flush();
    for req in http.incoming_requests() {
        let app = app.clone();
        std::thread::spawn(move || app.handle(req));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forms_and_escapes() {
        let f = parse_form("a=1&b=x%20y+z&c=%E4%BD%A0&d");
        assert_eq!(f["a"], "1");
        assert_eq!(f["b"], "x y z");
        assert_eq!(f["c"], "你");
        assert_eq!(f["d"], "");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_encode("a b/c"), "a%20b%2Fc");
        assert_eq!(html_escape("<a href=\"x\">"), "&lt;a href=&quot;x&quot;&gt;");
    }

    #[test]
    fn redirect_rules() {
        assert!(redirect_allowed("https://claude.ai/api/mcp/auth_callback"));
        assert!(redirect_allowed("http://localhost/callback"));
        assert!(redirect_allowed("http://127.0.0.1:3118/callback"));
        assert!(!redirect_allowed("http://evil.example/cb"));
        assert!(!redirect_allowed("https://x/cb#frag"));
        assert!(redirect_matches("http://localhost/callback", "http://localhost:3118/callback"));
        assert!(redirect_matches("http://127.0.0.1:1/callback", "http://127.0.0.1:9/callback"));
        assert!(!redirect_matches("http://localhost/callback", "http://localhost:3118/other"));
        assert!(!redirect_matches("https://a.com/cb", "https://a.com:444/cb"));
        assert!(!redirect_matches("http://localhost/cb", "http://127.0.0.1/cb"));
    }

    #[test]
    fn quick_tunnel_line() {
        let line = "2026-11-17T10:00:00Z INF |  https://brave-lion-ab12.trycloudflare.com                    |";
        assert_eq!(quick_url(line).as_deref(), Some("https://brave-lion-ab12.trycloudflare.com"));
        assert_eq!(quick_url("INF see https://www.cloudflare.com/website-terms/"), None);
    }

    #[test]
    fn passcodes_and_tokens() {
        let p = new_passcode();
        assert_eq!(p.len(), 14);
        assert_ne!(p, new_passcode());
        assert_eq!(random_token(32).len(), 43);
        // PKCE S256 example from RFC 7636 appendix B.
        assert_eq!(sha256_b64("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
                   "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }
}
