//! End-to-end test of `ra serve` over real HTTP: discovery, registration, the
//! passcode sign-in, PKCE, token refresh and MCP calls, as a connector does them.
//! No tunnel. The tool calls run on this computer and need `hc`.
//!
//!     cargo test -p ra --test serve -- --nocapture

#[allow(dead_code)]
mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};

use base64::Engine;
use common::{Checks, RA};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const PASSCODE: &str = "test-pass-code";
const CALLBACK: &str = "https://claude.ai/api/mcp/auth_callback";

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

fn dechunk(raw: &str) -> String {
    let mut out = String::new();
    let mut rest = raw;
    while let Some((size, after)) = rest.split_once("\r\n") {
        let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
        if n == 0 {
            break;
        }
        out.push_str(&after[..n]);
        rest = &after[n + 2..];
    }
    out
}

fn http(port: u16, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Reply {
    let mut s = TcpStream::connect(("127.0.0.1", port)).expect("ra serve listens");
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\
                           Content-Length: {}\r\n", body.len());
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    s.write_all(req.as_bytes()).unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let mut lines = head.lines();
    let status = lines.next().and_then(|l| l.split(' ').nth(1)).and_then(|c| c.parse().ok()).unwrap_or(0);
    let headers: Vec<(String, String)> = lines.filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).collect();
    let chunked = headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v.contains("chunked"));
    Reply { status, body: if chunked { dechunk(body) } else { body.to_string() }, headers }
}

fn form(fields: &[(&str, &str)]) -> String {
    let enc = |s: &str| s.bytes().map(|b| match b {
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
        _ => format!("%{b:02X}"),
    }).collect::<String>();
    fields.iter().map(|(k, v)| format!("{}={}", enc(k), enc(v))).collect::<Vec<_>>().join("&")
}

fn query_param(url: &str, key: &str) -> Option<String> {
    url.split_once('?')?.1.split('&').find_map(|p| {
        let (k, v) = p.split_once('=')?;
        (k == key).then(|| v.replace("%2F", "/").replace("%3A", ":"))
    })
}

fn challenge(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

struct Serve(Child);

impl Drop for Serve {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn has_hc() -> bool {
    Command::new("hc").args(["exec", "--", "true"]).stdout(Stdio::null()).stderr(Stdio::null())
        .status().is_ok_and(|s| s.success())
}

#[test]
fn a_connector_signs_in_and_calls_tools() {
    let port = free_port();
    let home = std::env::temp_dir().join(common::unique("ra-serve-home"));
    let work = std::env::temp_dir().join(common::unique("ra-serve-work"));
    std::fs::create_dir_all(&work).unwrap();
    let hc = has_hc();
    let mut cmd = Command::new(RA);
    cmd.args(["serve", "local"]);
    if hc {
        cmd.arg(work.to_str().unwrap());
    }
    cmd.args(["--tunnel", "none", "--port", &port.to_string(), "--allow-machine", "helper"])
        .env("RA_HOME", &home).env("RA_SERVE_PASSCODE", PASSCODE)
        .stdout(Stdio::piped()).stderr(Stdio::inherit());
    let mut child = cmd.spawn().expect("ra serve starts");
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let _serve = Serve(child);
    let mut banner = String::new();
    while !banner.contains("passcode") {
        let mut line = String::new();
        assert!(out.read_line(&mut line).unwrap() > 0, "ra serve exited: {banner}");
        banner.push_str(&line);
    }
    let mut t = Checks::default();
    let base = format!("http://127.0.0.1:{port}");
    t.check("banner shows the URL and passcode",
            banner.contains(&format!("{base}/mcp")) && banner.contains(PASSCODE), &banner);

    // Discovery, as a connector starts it.
    let init = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "t", "version": "1" } } })
        .to_string();
    let r = http(port, "POST", "/mcp", &[("Content-Type", "application/json")], &init);
    let www = r.header("WWW-Authenticate").unwrap_or("").to_string();
    t.check("401 without a token, pointing at the metadata",
            r.status == 401 && www.contains(&format!("resource_metadata=\"{base}/.well-known/oauth-protected-resource/mcp\"")),
            (r.status, &www));
    let prm = http(port, "GET", "/.well-known/oauth-protected-resource/mcp", &[], "").json();
    t.check("protected resource metadata", prm["resource"] == format!("{base}/mcp")
            && prm["authorization_servers"][0] == base, &prm);
    let asm = http(port, "GET", "/.well-known/oauth-authorization-server", &[], "").json();
    t.check("authorization server metadata", asm["issuer"] == base
            && asm["code_challenge_methods_supported"] == json!(["S256"])
            && asm["registration_endpoint"] == format!("{base}/register"), &asm);

    // Dynamic client registration.
    let bad = http(port, "POST", "/register", &[("Content-Type", "application/json")],
                   &json!({ "redirect_uris": ["http://evil.example/cb"] }).to_string());
    t.check("plain-http redirect refused", bad.status == 400, &bad.body);
    let reg = http(port, "POST", "/register", &[("Content-Type", "application/json")],
                   &json!({ "client_name": "Claude", "redirect_uris": [CALLBACK],
                            "token_endpoint_auth_method": "none" }).to_string());
    let client_id = reg.json()["client_id"].as_str().unwrap_or("").to_string();
    t.check("client registered", reg.status == 201 && !client_id.is_empty(), &reg.body);

    // Sign-in page and passcode.
    let verifier = "a-verifier-that-is-long-enough-for-pkce-0123456789";
    let auth_fields = |extra: &[(&str, &str)]| {
        let mut f = vec![("response_type", "code"), ("client_id", client_id.as_str()), ("redirect_uri", CALLBACK),
                         ("code_challenge_method", "S256"), ("state", "xyz"), ("scope", "mcp offline_access"),
                         ("resource", "")];
        f.extend_from_slice(extra);
        form(&f)
    };
    let ch = challenge(verifier);
    let page = http(port, "GET", &format!("/authorize?{}", auth_fields(&[("code_challenge", &ch)])), &[], "");
    t.check("sign-in page names the client and target",
            page.status == 200 && page.body.contains("Claude") && page.body.contains("claude.ai")
            && page.body.contains("name=passcode"), page.status);
    let post = |pass: &str| http(port, "POST", "/authorize",
        &[("Content-Type", "application/x-www-form-urlencoded")],
        &auth_fields(&[("code_challenge", &ch), ("passcode", pass), ("allow", "1")]));
    let wrong = post("nope");
    t.check("wrong passcode gives no code", wrong.status == 401 && wrong.header("Location").is_none(), wrong.status);
    let get_code = || {
        let r = post(PASSCODE);
        let loc = r.header("Location").unwrap_or("").to_string();
        (r.status, loc)
    };
    let (status, loc) = get_code();
    t.check("right passcode redirects with code, state and iss",
            status == 302 && loc.starts_with(CALLBACK) && query_param(&loc, "state").as_deref() == Some("xyz")
            && query_param(&loc, "iss").as_deref() == Some(base.as_str()), &loc);
    let code = query_param(&loc, "code").unwrap_or_default();

    // Token exchange.
    let token = |fields: &[(&str, &str)]| http(port, "POST", "/token",
        &[("Content-Type", "application/x-www-form-urlencoded")], &form(fields));
    let r = token(&[("grant_type", "authorization_code"), ("code", &code), ("client_id", &client_id),
                    ("redirect_uri", CALLBACK), ("code_verifier", "wrong-verifier")]);
    t.check("wrong PKCE verifier refused", r.status == 400 && r.json()["error"] == "invalid_grant", &r.body);
    let r = token(&[("grant_type", "authorization_code"), ("code", &code), ("client_id", &client_id),
                    ("redirect_uri", CALLBACK), ("code_verifier", verifier)]);
    t.check("a code is used at most once", r.json()["error"] == "invalid_grant", &r.body);
    let (_, loc) = get_code();
    let code = query_param(&loc, "code").unwrap_or_default();
    let r = token(&[("grant_type", "authorization_code"), ("code", &code), ("client_id", &client_id),
                    ("redirect_uri", CALLBACK), ("code_verifier", verifier)]);
    let tokens = r.json();
    let access = tokens["access_token"].as_str().unwrap_or("").to_string();
    let refresh = tokens["refresh_token"].as_str().unwrap_or("").to_string();
    t.check("tokens issued", r.status == 200 && !access.is_empty() && !refresh.is_empty()
            && tokens["token_type"] == "Bearer", &r.body);

    // MCP with the token.
    let bearer = format!("Bearer {access}");
    let mcp = |msg: &Value, accept: &str| http(port, "POST", "/mcp",
        &[("Content-Type", "application/json"), ("Accept", accept), ("Authorization", &bearer)], &msg.to_string());
    let both = "application/json, text/event-stream";
    let r = mcp(&serde_json::from_str(&init).unwrap(), both);
    t.check("initialize", r.status == 200 && r.json()["result"]["serverInfo"]["name"] == "ra"
            && r.json()["result"]["protocolVersion"] == "2025-06-18", &r.body);
    let r = mcp(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }), both);
    t.check("notification accepted", r.status == 202, r.status);
    let r = mcp(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }), both);
    let tools = r.json()["result"]["tools"].clone();
    let names: Vec<&str> = tools.as_array().map(|a| a.iter().filter_map(|t| t["name"].as_str()).collect()).unwrap_or_default();
    t.check("tools listed, Worker hidden", names.contains(&"Bash") && !names.contains(&"Worker"), &names);
    t.check("tools carry annotations", tools[0]["annotations"]["title"].is_string(), &tools[0]);
    let r = mcp(&json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                         "params": { "name": "Bash", "arguments": { "command": "true", "machine": "elsewhere" } } }), both);
    let text = r.body.clone();
    t.check("machines that are not shared are refused", text.contains("elsewhere is not shared")
            && text.contains("helper"), &text);
    let r = mcp(&json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                         "params": { "name": "Worker", "arguments": { "task": "x" } } }), "application/json");
    t.check("Worker refused", r.json()["result"]["isError"] == true, &r.body);

    if hc {
        let r = mcp(&json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/call",
                             "params": { "name": "Bash", "arguments": { "command": "echo hello-$((40+2)) && pwd" } } }), both);
        let event = r.body.lines().find_map(|l| l.strip_prefix("data: ")).unwrap_or("");
        let reply: Value = serde_json::from_str(event).unwrap_or(Value::Null);
        let out = reply["result"]["content"][0]["text"].as_str().unwrap_or("");
        t.check("Bash runs here, answered as SSE",
                r.header("Content-Type") == Some("text/event-stream") && reply["id"] == 5
                && out.contains("hello-42") && out.contains(work.file_name().unwrap().to_str().unwrap()), &r.body);
        std::fs::write(work.join("note.txt"), "first line\n").unwrap();
        let r = mcp(&json!({ "jsonrpc": "2.0", "id": 6, "method": "tools/call",
                             "params": { "name": "Read", "arguments": { "file_path": "note.txt" } } }), "application/json");
        t.check("Read answered as JSON", r.json()["result"]["content"][0]["text"].as_str()
                .is_some_and(|s| s.contains("first line")), &r.body);
    } else {
        println!("skipped tool calls: hc cannot run commands on this computer");
    }

    // Refresh rotates.
    let r = token(&[("grant_type", "refresh_token"), ("refresh_token", &refresh), ("client_id", &client_id)]);
    let new_refresh = r.json()["refresh_token"].as_str().unwrap_or("").to_string();
    t.check("refresh gives new tokens", r.status == 200 && !new_refresh.is_empty() && new_refresh != refresh, &r.body);
    let r = token(&[("grant_type", "refresh_token"), ("refresh_token", &refresh), ("client_id", &client_id)]);
    t.check("old refresh token is spent", r.status == 400 && r.json()["error"] == "invalid_grant", &r.body);
    let state = std::fs::read_to_string(home.join("serve/oauth.json")).unwrap_or_default();
    t.check("tokens are stored only as hashes", !state.is_empty() && !state.contains(&access)
            && !state.contains(&new_refresh), state.len());

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&work);
    t.done();
}
