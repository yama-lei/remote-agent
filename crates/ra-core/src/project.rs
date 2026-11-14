//! Where ra keeps things on this computer: each remote project's local folder,
//! the marker that names what it stands for, and the list of recent projects.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

/// The person's home folder.
pub fn user_home() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    PathBuf::from(std::env::var_os(var).unwrap_or_default())
}

/// ra's data folder: `$RA_HOME`, else `$XDG_DATA_HOME/ra` (`%LOCALAPPDATA%\ra` on Windows).
pub fn data_home() -> PathBuf {
    let set = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(home) = set("RA_HOME") {
        return home;
    }
    if cfg!(windows) {
        if let Some(local) = set("LOCALAPPDATA") {
            return local.join("ra");
        }
    }
    set("XDG_DATA_HOME").unwrap_or_else(|| user_home().join(".local").join("share")).join("ra")
}

fn safe(text: &str) -> String {
    let s: String = text.chars()
        .map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '-' })
        .collect();
    let s = s.trim_matches('-').to_string();
    if s.is_empty() || s == "." || s == ".." { "root".into() } else { s }
}

fn fnv1a(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
}

/// The local folder that stands for `machine:cwd`. The last part of the remote
/// path keeps it readable; a hash of the whole path keeps two projects apart.
pub fn shadow_dir(machine: &str, cwd: &str) -> PathBuf {
    let leaf = cwd.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    let hash = format!("{:016x}", fnv1a(cwd));
    data_home().join("projects").join(safe(machine)).join(format!("{}-{}", safe(leaf), &hash[..8]))
}

/// What a shadow folder stands for, from its `.ra/project.json`.
#[derive(Clone, Debug, PartialEq)]
pub struct Marker {
    pub machine: String,
    pub cwd: String,
    pub agent: String,
}

pub fn marker_path(shadow: &Path) -> PathBuf {
    shadow.join(".ra").join("project.json")
}

pub fn read_marker(shadow: &Path) -> Option<Marker> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(marker_path(shadow)).ok()?).ok()?;
    let get = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    Some(Marker { machine: get("machine")?, cwd: get("cwd")?, agent: get("agent").unwrap_or_default() })
}

pub fn write_marker(shadow: &Path, marker: &Marker) -> std::io::Result<()> {
    write_file(&marker_path(shadow), &serde_json::to_string_pretty(&json!({
        "machine": marker.machine, "cwd": marker.cwd, "agent": marker.agent,
        "version": crate::VERSION,
    })).unwrap())
}

/// Write a file, making its folders.
pub fn write_file(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, text)
}

#[derive(Clone, Debug)]
pub struct Recent {
    pub machine: String,
    pub cwd: String,
    pub agent: String,
    pub at: u64,
}

impl Recent {
    pub fn to_json(&self) -> Value {
        json!({ "machine": self.machine, "cwd": self.cwd, "agent": self.agent, "at": self.at })
    }
}

fn recent_path() -> PathBuf {
    data_home().join("recent.json")
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn load_recent() -> Vec<Recent> {
    let Ok(text) = std::fs::read_to_string(recent_path()) else { return vec![] };
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&text) else { return vec![] };
    items.iter().filter_map(|r| {
        let get = |k: &str| r.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
        Some(Recent {
            machine: get("machine")?,
            cwd: get("cwd")?,
            agent: get("agent").unwrap_or_else(|| "claude".into()),
            at: r.get("at").and_then(Value::as_u64).unwrap_or(0),
        })
    }).collect()
}

pub fn write_recent(items: &[Recent]) -> std::io::Result<()> {
    let list: Vec<Value> = items.iter().take(50).map(Recent::to_json).collect();
    let path = recent_path();
    let tmp = path.with_extension("json.tmp");
    write_file(&tmp, &serde_json::to_string_pretty(&list).unwrap())?;
    std::fs::rename(tmp, path)
}

pub fn save_recent(machine: &str, cwd: &str, agent: &str) -> std::io::Result<()> {
    let mut items: Vec<Recent> = load_recent().into_iter()
        .filter(|r| !(r.machine == machine && r.cwd == cwd)).collect();
    items.insert(0, Recent { machine: machine.into(), cwd: cwd.into(), agent: agent.into(), at: now() });
    write_recent(&items)
}

/// "3h ago" for a time in seconds since the epoch.
pub fn ago(at: u64) -> String {
    let s = now().saturating_sub(at);
    for (unit, n) in [("d", 86400), ("h", 3600), ("m", 60)] {
        if s >= n {
            return format!("{}{unit} ago", s / n);
        }
    }
    "just now".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shadow_names_do_not_collide() {
        let name = |cwd: &str| shadow_dir("a100", cwd).file_name().unwrap().to_string_lossy().into_owned();
        // The old scheme turned both of these into "a-b-c".
        assert_ne!(shadow_dir("a100", "/a/b-c"), shadow_dir("a100", "/a/b/c"));
        assert!(name("/home/u/my proj").starts_with("my-proj-"), "{}", name("/home/u/my proj"));
        assert!(name("/").starts_with("root-"));
        assert_eq!(name("/tmp"), name("/tmp"));
        assert_eq!(name("/tmp").len(), "tmp-".len() + 8);
    }

    #[test]
    fn marker_round_trip() {
        let dir = std::env::temp_dir().join(format!("ra-marker-{}", std::process::id()));
        let m = Marker { machine: "a100".into(), cwd: "/srv/api".into(), agent: "codex".into() };
        write_marker(&dir, &m).unwrap();
        assert_eq!(read_marker(&dir), Some(m));
        assert_eq!(read_marker(&dir.join("nope")), None);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
