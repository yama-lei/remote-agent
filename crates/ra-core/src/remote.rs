//! Folders on a machine: resolving one, and listing what is inside it.

use serde_json::{json, Value};

use crate::{hc, sh_quote};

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
    let script = format!("cd -- {} && pwd -P", shell_path(path));
    let r = hc::exec_sh(machine, None, &script, 30, true).map_err(|e| format!("{machine}: {e}"))?;
    let out = hc::b64(&r, "stdout");
    let last = out.trim().lines().last().unwrap_or("").to_string();
    if hc::code(&r) != 0 || !last.starts_with('/') {
        return Err(format!("{machine}: no directory {}", if path.is_empty() { "~" } else { path }));
    }
    Ok(last)
}

/// `{"path", "dirs": [{"name", "git"}]}` for a directory on the machine, or `{"error"}`.
pub fn list_dirs(machine: &str, path: &str) -> Value {
    let shown = if path.is_empty() { "~" } else { path };
    let script = format!(
        "cd -- {} 2>/dev/null || exit 3; pwd -P; shopt -s nullglob dotglob; n=0; \
         for d in */; do d=${{d%/}}; \
         if [ -e \"$d/.git\" ]; then echo \"g $d\"; else echo \"d $d\"; fi; \
         n=$((n+1)); [ $n -ge 3000 ] && break; done; true",
        shell_path(path));
    let r = match hc::exec_sh(machine, None, &script, 20, false) {
        Ok(r) => r,
        Err(e) => return json!({ "error": e }),
    };
    if hc::code(&r) == 3 {
        return json!({ "error": format!("no directory {shown}") });
    }
    let out = hc::b64(&r, "stdout");
    let mut lines = out.split('\n');
    let root = lines.next().unwrap_or("");
    if hc::code(&r) != 0 || !root.starts_with('/') {
        return json!({ "error": format!("cannot list {shown}") });
    }
    let mut dirs: Vec<(String, bool)> = lines
        .filter(|l| l.starts_with("d ") || l.starts_with("g "))
        .map(|l| (l[2..].to_string(), l.starts_with('g')))
        .collect();
    dirs.sort_by_key(|(name, _)| (name.starts_with('.'), name.to_lowercase()));
    json!({
        "path": root,
        "dirs": dirs.iter().map(|(name, git)| json!({ "name": name, "git": git })).collect::<Vec<_>>(),
    })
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
