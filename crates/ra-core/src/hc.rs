//! Running `hc`: every remote action is one `hc … --json` process, so SSH,
//! credentials and reconnects stay in herdr-core.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use base64::Engine;
use serde_json::Value;

pub const INSTALL_SH: &str = "curl -fsSL https://releases.herdr.dev/core/install.sh | sh";
pub const INSTALL_PS: &str =
    "powershell -c \"irm https://releases.herdr.dev/core/install.ps1 | iex\"";

/// The command that installs herdr-core on this kind of computer.
pub fn install_command() -> &'static str {
    if cfg!(windows) {
        INSTALL_PS
    } else {
        INSTALL_SH
    }
}

pub fn bin() -> String {
    std::env::var("RA_HC").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "hc".into())
}

/// hc echoes a machine's connect command in errors; it may hold a password.
pub fn scrub(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("sshpass") {
        let (head, tail) = rest.split_at(i + "sshpass".len());
        out.push_str(head);
        let ws = tail.len() - tail.trim_start().len();
        let after = &tail[ws..];
        if ws == 0 || !after.starts_with("-p") {
            rest = tail;
            continue;
        }
        let value = &after[2..];
        let gap = value.len() - value.trim_start().len();
        let word = value[gap..].find(char::is_whitespace).unwrap_or(value.len() - gap);
        out.push_str(&tail[..ws + 2 + gap]);
        out.push_str("***");
        rest = &value[gap + word..];
    }
    out.push_str(rest);
    out
}

pub struct Output {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Run hc and collect what it wrote. `Err` when it cannot start or does not answer in time.
pub fn run(args: &[String], stdin: Option<&[u8]>, timeout: u64) -> Result<Output, String> {
    let hc = bin();
    let mut child = Command::new(&hc)
        .args(args)
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                format!("`{hc}` not found on this computer; install herdr-core ({}) or set RA_HC",
                        install_command())
            } else {
                format!("cannot run `{hc}`: {e}")
            }
        })?;
    if let (Some(data), Some(mut pipe)) = (stdin, child.stdin.take()) {
        let data = data.to_vec();
        std::thread::spawn(move || {
            let _ = pipe.write_all(&data);
        });
    }
    let mut so = child.stdout.take().expect("piped stdout");
    let mut se = child.stderr.take().expect("piped stderr");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = so.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = se.read_to_end(&mut buf);
        buf
    });
    let stdout = match rx.recv_timeout(Duration::from_secs(timeout)) {
        Ok(buf) => buf,
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("hc did not answer within {timeout}s"));
        }
    };
    let status = child.wait().map_err(|e| format!("hc: {e}"))?;
    Ok(Output {
        code: status.code().unwrap_or(-1),
        stdout,
        stderr: err_reader.join().unwrap_or_default(),
    })
}

/// Run an hc command that prints JSON; an hc error object becomes `Err`.
pub fn json(args: &[String], stdin: Option<&[u8]>, timeout: u64) -> Result<Value, String> {
    let out = run(args, stdin, timeout)?;
    let text = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    let data: Value = if text.trim().is_empty() {
        Value::Object(Default::default())
    } else {
        serde_json::from_str(&text).map_err(|_| {
            let all = format!("{text}{err}");
            let all = all.trim();
            scrub(if all.is_empty() { "hc printed nothing" } else { all })
        })?
    };
    if let Some(e) = data.get("error") {
        let msg = e.get("message").and_then(Value::as_str).map(str::to_string)
            .unwrap_or_else(|| e.as_str().unwrap_or("hc error").to_string());
        let hint = e.get("hint").and_then(Value::as_str);
        return Err(scrub(&match hint {
            Some(h) => format!("{msg} ({h})"),
            None => msg,
        }));
    }
    if out.code != 0 && data.as_object().is_some_and(|o| o.is_empty()) {
        let err = err.trim();
        return Err(scrub(if err.is_empty() { "hc failed" } else { err }));
    }
    Ok(data)
}

/// `--on <machine>`, or nothing for this computer.
pub fn on(machine: &str) -> Vec<String> {
    if machine == "local" {
        vec![]
    } else {
        vec!["--on".into(), machine.into()]
    }
}

/// Run a bash script on a machine; returns hc's exec result (`stdout`, `stderr`, `code`, …).
pub fn exec_sh(machine: &str, cwd: Option<&str>, script: &str, timeout: u64, login: bool)
               -> Result<Value, String> {
    let mut args = crate::sv!["exec", "--json"];
    args.extend(on(machine));
    if let Some(cwd) = cwd.filter(|c| !c.is_empty()) {
        args.extend(crate::sv!["--cwd", cwd]);
    }
    args.extend(crate::sv!["--timeout", timeout, "--", "bash", if login { "-lc" } else { "-c" },
                           script]);
    json(&args, None, timeout + 30)
}

/// A base64 field of an hc result, as bytes.
pub fn b64_bytes(v: &Value, key: &str) -> Vec<u8> {
    let s = v.get(key).and_then(Value::as_str).unwrap_or("");
    base64::engine::general_purpose::STANDARD.decode(s).unwrap_or_default()
}

/// A base64 field of an hc result, as text.
pub fn b64(v: &Value, key: &str) -> String {
    String::from_utf8_lossy(&b64_bytes(v, key)).into_owned()
}

/// The exit code of an exec result (0 when absent).
pub fn code(v: &Value) -> i64 {
    v.get("code").and_then(Value::as_i64).unwrap_or(0)
}

#[derive(Clone, Debug)]
pub struct Machine {
    pub name: String,
    pub state: String,
    pub why: String,
}

impl Machine {
    pub fn connected(&self) -> bool {
        self.state == "connected"
    }
}

/// The machines hc knows, without an agent's temporary sandboxes. Passwords are scrubbed.
pub fn machines() -> Result<Vec<Machine>, String> {
    let data = json(&crate::sv!["machine", "ls", "--json"], None, 90)?;
    let text = |m: &Value, k: &str| m.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    Ok(data.get("machines").and_then(Value::as_array).map(|list| {
        list.iter()
            .filter(|m| !m.get("temporary").and_then(Value::as_bool).unwrap_or(false))
            .map(|m| Machine {
                name: text(m, "name"),
                state: text(m, "state"),
                why: scrub(&text(m, "why")),
            })
            .filter(|m| !m.name.is_empty())
            .collect()
    }).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_hides_passwords() {
        assert_eq!(scrub("cannot reach sshpass -p hunter2 ssh root@x"),
                   "cannot reach sshpass -p *** ssh root@x");
        assert_eq!(scrub("sshpass  -psecret  ssh a; sshpass -p two ssh b"),
                   "sshpass  -p***  ssh a; sshpass -p *** ssh b");
        assert_eq!(scrub("no secret here, sshpass alone"), "no secret here, sshpass alone");
    }
}
