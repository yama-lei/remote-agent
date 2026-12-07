//! Saved machine registry (`$RA_HOME/machines.json`) and URI parser supporting
//! `ra://` (WSS `ra host`), `ssh://`, `hc://`, and `--via` custom transports.

use std::path::PathBuf;

use serde_json::{json, Value};

use crate::project::{data_home, write_file};

#[derive(Clone, Debug, PartialEq)]
pub enum Spec {
    /// Remote `ra host` reachable over WebSocket (`ra://`, `ws://`, `wss://`, `http://`, `https://`).
    Host {
        url: String,
        token: Option<String>,
        cwd: Option<String>,
    },
    /// Remote SSH host running `ra node --stdio` (`ssh://[user@]host[:port]`).
    Ssh {
        target: String,
        port: Option<u16>,
        ra_bin: Option<String>,
    },
    /// Legacy herdr-core `hc` machine (`hc://<name>`).
    Hc {
        machine: String,
    },
    /// Arbitrary stdio command speaking `wire.rs` (`--via "<cmd>"`).
    Via {
        command: Vec<String>,
    },
}

impl Spec {
    pub fn kind(&self) -> &'static str {
        match self {
            Spec::Host { .. } => "host",
            Spec::Ssh { .. } => "ssh",
            Spec::Hc { .. } => "hc",
            Spec::Via { .. } => "via",
        }
    }

    /// Safe human-readable target summary (never includes secret tokens).
    pub fn summary(&self) -> String {
        match self {
            Spec::Host { url, .. } => url.clone(),
            Spec::Ssh { target, port, .. } => match port {
                Some(p) => format!("ssh://{target}:{p}"),
                None => format!("ssh://{target}"),
            },
            Spec::Hc { machine } => format!("hc://{machine}"),
            Spec::Via { command } => format!("via: {}", command.join(" ")),
        }
    }

    fn to_json(&self) -> Value {
        match self {
            Spec::Host { url, token, cwd } => json!({
                "kind": "host",
                "url": url,
                "token": token,
                "cwd": cwd,
            }),
            Spec::Ssh { target, port, ra_bin } => json!({
                "kind": "ssh",
                "target": target,
                "port": port,
                "ra_bin": ra_bin,
            }),
            Spec::Hc { machine } => json!({
                "kind": "hc",
                "machine": machine,
            }),
            Spec::Via { command } => json!({
                "kind": "via",
                "command": command,
            }),
        }
    }

    fn from_json(v: &Value) -> Option<Self> {
        let get = |k: &str| v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
        match v.get("kind").and_then(Value::as_str)? {
            "host" => Some(Spec::Host {
                url: get("url")?,
                token: get("token"),
                cwd: get("cwd"),
            }),
            "ssh" => Some(Spec::Ssh {
                target: get("target")?,
                port: v.get("port").and_then(Value::as_u64).and_then(|p| u16::try_from(p).ok()),
                ra_bin: get("ra_bin"),
            }),
            "hc" => Some(Spec::Hc { machine: get("machine")? }),
            "via" => {
                let command: Vec<String> = v.get("command")?.as_array()?
                    .iter().filter_map(Value::as_str).map(str::to_string).collect();
                (!command.is_empty()).then_some(Spec::Via { command })
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub name: String,
    pub spec: Spec,
}

// ---------------------------------------------------------------- URI parsing

pub fn is_uri(s: &str) -> bool {
    ["ra://", "ws://", "wss://", "http://", "https://", "ssh://", "hc://"]
        .iter()
        .any(|p| s.starts_with(p))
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

fn parse_query(q: &str) -> Vec<(String, String)> {
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

fn is_loopback(authority: &str) -> bool {
    let host = if let Some(rest) = authority.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

fn ensure_ws_path(path: &str) -> String {
    let p = path.trim_end_matches('/');
    if p.is_empty() {
        "/ws".into()
    } else if p.ends_with("/ws") {
        p.to_string()
    } else if p.ends_with("/mcp") {
        format!("{}/ws", &p[..p.len() - 4])
    } else {
        format!("{p}/ws")
    }
}

/// Parse a machine URI (`ra://`, `ws://`, `wss://`, `http://`, `https://`, `ssh://`, `hc://`).
/// Returns `(suggested_name, Spec)`.
pub fn parse_uri(raw: &str) -> Result<(Option<String>, Spec), String> {
    let raw = raw.trim();
    if let Some(rest) = raw.strip_prefix("hc://") {
        let machine = rest.trim_matches('/').to_string();
        if machine.is_empty() {
            return Err("hc:// URI needs a machine name".into());
        }
        return Ok((Some(machine.clone()), Spec::Hc { machine }));
    }

    if let Some(rest) = raw.strip_prefix("ssh://") {
        let rest = rest.trim_end_matches('/');
        if rest.is_empty() {
            return Err("ssh:// URI needs a host".into());
        }
        let (user_host, port) = if let Some((left, right)) = rest.rsplit_once(':') {
            if !right.is_empty() && right.chars().all(|c| c.is_ascii_digit()) && !left.ends_with(']') {
                let p: u16 = right.parse().map_err(|_| format!("invalid ssh port {right:?}"))?;
                (left.to_string(), Some(p))
            } else {
                (rest.to_string(), None)
            }
        } else {
            (rest.to_string(), None)
        };
        let host_only = user_host.rsplit_once('@').map(|(_, h)| h).unwrap_or(&user_host);
        let suggested = host_only.split('.').next().filter(|s| !s.is_empty()).map(str::to_string);
        return Ok((suggested, Spec::Ssh { target: user_host, port, ra_bin: None }));
    }

    let (scheme, rest) = raw.split_once("://")
        .ok_or_else(|| format!("unsupported machine URI {raw:?}; expected ra://, ssh://, hc://, ws://, wss://, http://, or https://"))?;
    if !matches!(scheme, "ra" | "ws" | "wss" | "http" | "https") {
        return Err(format!("unsupported URI scheme {scheme:?}"));
    }

    let (before_q, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (auth_raw, path_raw) = match before_q.find('/') {
        Some(i) => (&before_q[..i], &before_q[i..]),
        None => (before_q, ""),
    };
    let (name, authority) = match auth_raw.split_once('@') {
        Some((n, a)) if !n.is_empty() => (Some(percent_decode(n)), a),
        _ => (None, auth_raw),
    };
    if authority.is_empty() {
        return Err(format!("URI {raw:?} is missing a host"));
    }

    let params = parse_query(query);
    let get_q = |k: &str| params.iter().find(|(pk, _)| pk == k).map(|(_, v)| v.clone()).filter(|v| !v.is_empty());
    let token = get_q("token");
    let cwd = get_q("cwd");
    let tls_param = get_q("tls");

    let ws_scheme = match scheme {
        "ws" | "http" => "ws",
        "wss" | "https" => "wss",
        "ra" => match tls_param.as_deref() {
            Some("0") | Some("false") => "ws",
            Some("1") | Some("true") => "wss",
            _ if is_loopback(authority) => "ws",
            _ => "wss",
        },
        _ => unreachable!(),
    };

    let ws_path = ensure_ws_path(path_raw);
    let url = format!("{ws_scheme}://{authority}{ws_path}");
    let suggested = name.or_else(|| {
        let h = authority.split(':').next().unwrap_or(authority);
        h.split('.').next().filter(|s| !s.is_empty()).map(str::to_string)
    });
    Ok((suggested, Spec::Host { url, token, cwd }))
}

/// Format a user-friendly `ra://` connection URI from an HTTP(S) origin.
pub fn format_ra_uri(name: &str, origin: &str, token: Option<&str>, cwd: Option<&str>) -> String {
    let (tls, host) = if let Some(h) = origin.strip_prefix("https://") {
        (true, h.trim_end_matches('/'))
    } else if let Some(h) = origin.strip_prefix("http://") {
        (false, h.trim_end_matches('/'))
    } else {
        (true, origin.trim_end_matches('/'))
    };
    let mut uri = format!("ra://{}@{host}", percent_encode(name));
    let mut qs = Vec::new();
    if let Some(t) = token.filter(|s| !s.is_empty()) {
        qs.push(format!("token={}", percent_encode(t)));
    }
    if !tls && !is_loopback(host) {
        qs.push("tls=0".into());
    }
    if let Some(c) = cwd.filter(|s| !s.is_empty()) {
        qs.push(format!("cwd={}", percent_encode(c)));
    }
    if !qs.is_empty() {
        uri.push('?');
        uri.push_str(&qs.join("&"));
    }
    uri
}

/// Split a shell-like command string into argv tokens (honoring quotes and escapes).
pub fn split_cmd(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let mut cur = String::new();
        let mut q = None;
        while i < chars.len() {
            let ch = chars[i];
            match q {
                Some(quote) if ch == quote => {
                    q = None;
                    i += 1;
                }
                None if ch.is_whitespace() => break,
                None if ch == '\'' || ch == '"' => {
                    q = Some(ch);
                    i += 1;
                }
                _ if q != Some('\'') && ch == '\\' && i + 1 < chars.len() => {
                    let next = chars[i + 1];
                    let esc = if q == Some('"') { matches!(next, '"' | '\\') } else { next.is_whitespace() || matches!(next, '\'' | '"' | '\\') };
                    if esc {
                        cur.push(next);
                        i += 2;
                    } else {
                        cur.push(ch);
                        i += 1;
                    }
                }
                _ => {
                    cur.push(ch);
                    i += 1;
                }
            }
        }
        args.push(cur);
    }
    args
}

// --------------------------------------------------------------- persistence

pub fn store_path() -> PathBuf {
    data_home().join("machines.json")
}

pub fn load() -> Vec<Entry> {
    let Ok(text) = std::fs::read_to_string(store_path()) else { return vec![] };
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&text) else { return vec![] };
    items.iter().filter_map(|v| {
        let name = v.get("name")?.as_str()?.trim();
        if name.is_empty() {
            return None;
        }
        Some(Entry { name: name.to_string(), spec: Spec::from_json(v)? })
    }).collect()
}

pub fn save(entries: &[Entry]) -> std::io::Result<()> {
    let list: Vec<Value> = entries.iter().map(|e| {
        let mut v = e.spec.to_json();
        v["name"] = json!(e.name);
        v
    }).collect();
    let path = store_path();
    let tmp = path.with_extension("json.tmp");
    write_file(&tmp, &serde_json::to_string_pretty(&list).unwrap())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(tmp, path)
}

pub fn get(name: &str) -> Option<Entry> {
    load().into_iter().find(|e| e.name == name)
}

pub fn upsert(entry: Entry) -> std::io::Result<()> {
    let mut all: Vec<Entry> = load().into_iter().filter(|e| e.name != entry.name).collect();
    all.push(entry);
    all.sort_by(|a, b| a.name.cmp(&b.name));
    save(&all)
}

pub fn remove(name: &str) -> std::io::Result<bool> {
    let all = load();
    let before = all.len();
    let keep: Vec<Entry> = all.into_iter().filter(|e| e.name != name).collect();
    if keep.len() == before {
        return Ok(false);
    }
    save(&keep)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format_uris() {
        let (n, s) = parse_uri("ra://gpu-01@brave-lion.trycloudflare.com?token=sec123").unwrap();
        assert_eq!(n.as_deref(), Some("gpu-01"));
        assert_eq!(s, Spec::Host {
            url: "wss://brave-lion.trycloudflare.com/ws".into(),
            token: Some("sec123".into()),
            cwd: None,
        });

        let (n, s) = parse_uri("ra://dev@127.0.0.1:8765?token=abc&cwd=%2Ftmp").unwrap();
        assert_eq!(n.as_deref(), Some("dev"));
        assert_eq!(s, Spec::Host {
            url: "ws://127.0.0.1:8765/ws".into(),
            token: Some("abc".into()),
            cwd: Some("/tmp".into()),
        });

        let (n, s) = parse_uri("ssh://root@10.0.0.7:2222").unwrap();
        assert_eq!(n.as_deref(), Some("10"));
        assert_eq!(s, Spec::Ssh { target: "root@10.0.0.7".into(), port: Some(2222), ra_bin: None });

        let (n, s) = parse_uri("hc://a100").unwrap();
        assert_eq!(n.as_deref(), Some("a100"));
        assert_eq!(s, Spec::Hc { machine: "a100".into() });

        let formatted = format_ra_uri("gpu-01", "https://x.trycloudflare.com", Some("t1"), None);
        assert_eq!(formatted, "ra://gpu-01@x.trycloudflare.com?token=t1");
        let (n2, s2) = parse_uri(&formatted).unwrap();
        assert_eq!(n2.as_deref(), Some("gpu-01"));
        assert_eq!(s2, Spec::Host { url: "wss://x.trycloudflare.com/ws".into(), token: Some("t1".into()), cwd: None });
    }

    #[test]
    fn split_cmd_handles_quotes() {
        assert_eq!(split_cmd("docker exec -i \"my box\" sh -c 'ra node --stdio'"),
                   vec!["docker", "exec", "-i", "my box", "sh", "-c", "ra node --stdio"]);
    }
}
