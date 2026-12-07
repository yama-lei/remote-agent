//! Folders on a machine: resolving one, and listing what is inside it.

use serde_json::{json, Value};

use crate::{sh_quote, transport};

/// A path quoted for the machine's shell, with a leading ~ left to expand.
pub fn shell_path(path: &str) -> String {
    let path = if path.is_empty() { "~" } else { path };
    if path == "~" || path.starts_with("~/") {
        format!("\"$HOME\"{}", if path.len() > 1 { sh_quote(&path[1..]) } else { String::new() })
    } else {
        sh_quote(path)
    }
}

/// The absolute form of a directory on the machine.
pub fn resolve_dir(machine: &str, path: &str) -> Result<String, String> {
    let t = transport::one_shot(machine)?;
    let r = t.call("resolve_dir", json!({ "path": path }), 30)?;
    r.get("path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("{machine}: no directory {}", if path.is_empty() { "~" } else { path }))
}

/// `{"path", "dirs": [{"name", "git"}]}` for a directory on the machine, or `{"error"}`.
pub fn list_dirs(machine: &str, path: &str) -> Value {
    match transport::one_shot(machine)
        .and_then(|t| t.call("list_dirs", json!({ "path": path }), 20))
    {
        Ok(v) => v,
        Err(e) => json!({ "error": e }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tilde_expands_on_the_machine() {
        assert_eq!(shell_path(""), "\"$HOME\"");
        assert_eq!(shell_path("~"), "\"$HOME\"");
        assert_eq!(shell_path("~/my proj"), "\"$HOME\"'/my proj'");
        assert_eq!(shell_path("/srv/api"), "/srv/api");
        assert_eq!(shell_path("~user"), "'~user'");
    }
}
