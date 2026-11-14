//! Shared by the integration tests. They run against real hc machines, named
//! in `RA_TEST_MACHINES` (for example `a100,tencent`); without it they skip.

use std::process::{Command, Stdio};

pub const RA: &str = env!("CARGO_BIN_EXE_ra");

pub fn machines() -> Option<Vec<String>> {
    let names: Vec<String> = std::env::var("RA_TEST_MACHINES").ok()?
        .split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    (!names.is_empty()).then_some(names)
}

/// Run a bash script on a machine with hc; its stdout.
pub fn on(machine: &str, script: &str) -> String {
    let out = Command::new("hc").args(["exec", "--on", machine, "--", "bash", "-c", script])
        .stdin(Stdio::null()).output().expect("hc runs");
    assert!(out.status.success(), "hc exec on {machine} failed: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

pub fn unique(prefix: &str) -> String {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    format!("{prefix}-{:08x}", (t as u64 ^ std::process::id() as u64) & 0xffff_ffff)
}

#[derive(Default)]
pub struct Checks {
    failed: Vec<String>,
}

impl Checks {
    pub fn check(&mut self, label: &str, ok: bool, detail: impl std::fmt::Debug) {
        if ok {
            println!("ok   {label}");
        } else {
            println!("FAIL {label}\n     {detail:?}");
            self.failed.push(label.to_string());
        }
    }

    pub fn done(self) {
        assert!(self.failed.is_empty(), "{} failed: {:#?}", self.failed.len(), self.failed);
    }
}
