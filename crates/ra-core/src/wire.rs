//! Unified NDJSON frame protocol shared across transports (`local`, `ra://`,
//! `ssh://`, `hc://`, `--via`).
//!
//! Every message on the wire is one JSON object per line:
//! - Request:  `{"type":"req","id":1,"method":"file_read","params":{...}}`
//! - Response: `{"type":"res","id":1,"ok":true,"result":{...}}`
//!             `{"type":"res","id":1,"ok":false,"error":"..."}`

use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::executor::LocalExecutor;

pub const PROTOCOL: u32 = 1;

pub fn encode_req(id: u64, method: &str, params: Value) -> Value {
    json!({
        "type": "req",
        "id": id,
        "method": method,
        "params": params,
    })
}

pub fn encode_ok(id: u64, result: Value) -> Value {
    json!({
        "type": "res",
        "id": id,
        "ok": true,
        "result": result,
    })
}

pub fn encode_err(id: u64, error: impl Into<String>) -> Value {
    json!({
        "type": "res",
        "id": id,
        "ok": false,
        "error": error.into(),
    })
}

/// Handle a single decoded request frame against `exec`. Returns `None` for
/// frames that are not requests.
pub fn handle_frame(exec: &LocalExecutor, msg: &Value) -> Option<Value> {
    if msg.get("type").and_then(Value::as_str) != Some("req") {
        return None;
    }
    let id = msg.get("id").and_then(Value::as_u64)?;
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let reply = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| exec.dispatch(method, &params)))
        .unwrap_or_else(|_| Err("ra executor internal panic".into()));
    Some(match reply {
        Ok(result) => encode_ok(id, result),
        Err(err) => encode_err(id, err),
    })
}

/// Serve the NDJSON frame protocol over any reader/writer pair. Requests run
/// concurrently on worker threads so long commands do not block file reads.
pub fn serve_stream<R, W>(reader: R, writer: W, exec: Arc<LocalExecutor>)
where
    R: BufRead,
    W: Write + Send + 'static,
{
    let out = Arc::new(Mutex::new(writer));
    let mut workers = vec![];
    for line in reader.lines() {
        let Ok(line) = line else { break };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let (exec, out) = (exec.clone(), out.clone());
        workers.push(std::thread::spawn(move || {
            if let Some(reply) = handle_frame(&exec, &msg) {
                let mut w = out.lock().unwrap();
                let _ = writeln!(w, "{reply}");
                let _ = w.flush();
            }
        }));
        workers.retain(|w| !w.is_finished());
    }
    for w in workers {
        let _ = w.join();
    }
}

/// Serve the NDJSON frame protocol on stdin/stdout (`ra node --stdio`).
pub fn serve_stdio() {
    let exec = Arc::new(LocalExecutor::new());
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    serve_stream(stdin.lock(), stdout, exec);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ping_round_trip() {
        let exec = LocalExecutor::new();
        let req = encode_req(42, "ping", json!({}));
        let res = handle_frame(&exec, &req).unwrap();
        assert_eq!(res["type"], "res");
        assert_eq!(res["id"], 42);
        assert_eq!(res["ok"], true);
        assert_eq!(res["result"]["protocol"], PROTOCOL);
        assert_eq!(res["result"]["version"], crate::VERSION);
    }

    #[test]
    fn unknown_method_returns_error() {
        let exec = LocalExecutor::new();
        let req = encode_req(7, "nope", json!({}));
        let res = handle_frame(&exec, &req).unwrap();
        assert_eq!(res["id"], 7);
        assert_eq!(res["ok"], false);
        assert!(res["error"].as_str().unwrap().contains("unknown method"));
    }
}
