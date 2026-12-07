//! The agents ra can start, and what each one needs: how it is told about the
//! MCP server, how its own file and shell tools are turned off, how a past
//! conversation is reopened, and whether it would stop to ask about the folder.
//!
//! | agent    | MCP server                  | own file/shell tools | continue        | resume     |
//! |----------|-----------------------------|----------------------|-----------------|------------|
//! | claude   | `--mcp-config ra-mcp.json`  | `--disallowedTools`  | `--continue`    | `--resume` |
//! | codex    | `-c mcp_servers.remote…`    | stay on              | `resume --last` | `resume`   |
//! | pi       | `.pi/mcp.json`              | `--no-builtin-tools` | `--continue`    | `--resume` |
//! | opencode | `opencode.json`             | denied by permission | `--continue`    | none       |
//! | agy      | `.agents/mcp_config.json`   | `--settings` deny    | `--continue`    | none       |

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::project::{user_home, write_file};

pub const ALL: [&str; 5] = ["claude", "codex", "pi", "opencode", "agy"];
/// Remote tools that only read need no prompt.
pub const READ_ONLY: [&str; 4] = ["Read", "Grep", "Glob", "BashOutput"];
const ALL_TOOLS: [&str; 8] = ["Bash", "BashOutput", "Read", "Write", "Edit", "Grep", "Glob", "Worker"];
const CLAUDE_LOCAL_TOOLS: &str = "Bash,Read,Edit,Write,Glob,Grep,NotebookEdit";
const AGY_MCP_TIMEOUT: u64 = 660;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Session {
    New,
    /// The project's last conversation.
    Continue,
    /// The agent's own list of this project's conversations.
    Resume,
}

pub fn known(agent: &str) -> bool {
    ALL.contains(&agent)
}

/// The program to run for an agent: `$RA_<AGENT>`, else its name.
pub fn binary(agent: &str) -> String {
    std::env::var(format!("RA_{}", agent.to_uppercase())).ok()
        .filter(|s| !s.is_empty()).unwrap_or_else(|| agent.to_string())
}

/// The ACP stdio server command for an agent (`$RA_<AGENT>_ACP` overrides).
pub fn acp_command(agent: &str, shadow: &Path, extra: &[String]) -> Result<Vec<String>, String> {
    if !known(agent) {
        return Err(format!("unknown agent {agent:?}; choose from {}", ALL.join(", ")));
    }
    let env_key = format!("RA_{}_ACP", agent.to_uppercase());
    let mut cmd = if let Some(custom) = std::env::var(&env_key).ok().filter(|s| !s.trim().is_empty()) {
        crate::machines::split_cmd(&custom)
    } else {
        match agent {
            "claude" => vec!["claude-agent-acp".into()],
            "codex" => vec!["codex-acp".into()],
            "opencode" => vec![binary("opencode"), "acp".into()],
            "agy" => vec![binary("agy"), "acp".into(), "--settings".into(), shadow.join(".agents/ra-settings.json").display().to_string()],
            "pi" => vec!["pi-acp".into()],
            _ => unreachable!(),
        }
    };
    cmd.extend_from_slice(extra);
    Ok(cmd)
}

/// Where a program is, the way a shell would find it.
pub fn which(program: &str) -> Option<PathBuf> {
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
            .split(';').map(str::to_string).collect()
    } else {
        vec![]
    };
    let hit = |base: PathBuf| -> Option<PathBuf> {
        if base.is_file() {
            return Some(base);
        }
        exts.iter().map(|e| PathBuf::from(format!("{}{e}", base.display()))).find(|p| p.is_file())
    };
    if Path::new(program).components().count() > 1 {
        return hit(PathBuf::from(program));
    }
    std::env::split_paths(&std::env::var_os("PATH")?).find_map(|dir| hit(dir.join(program)))
}

pub fn installed() -> Vec<&'static str> {
    ALL.into_iter().filter(|a| which(&binary(a)).is_some()).collect()
}

/// Whether the agent can open its list of past conversations from the command line.
pub fn can_resume(agent: &str) -> bool {
    matches!(agent, "claude" | "codex" | "pi")
}

fn ra_exe() -> String {
    std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "ra".into())
}

/// The command an agent runs to get the MCP server for `machine:cwd`.
pub fn server_command(machine: &str, cwd: &str, agent: &str) -> Vec<String> {
    crate::sv![ra_exe(), "mcp", "--machine", machine, "--cwd", cwd, "--agent", agent]
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap() + "\n"
}

/// Write every agent's MCP settings into the project's local folder, so any of
/// them can be started there. Codex has no file: it gets flags (see `command`).
pub fn write_configs(shadow: &Path, machine: &str, cwd: &str) -> std::io::Result<()> {
    write_configs_with(shadow, |agent| server_command(machine, cwd, agent))
}

/// Same as `write_configs`, using a custom MCP server command builder (e.g.
/// reverse-bridge MCP inside a remote Brain session).
pub fn write_configs_with<F: Fn(&str) -> Vec<String>>(shadow: &Path, make_cmd: F) -> std::io::Result<()> {
    let spec = |agent: &str| {
        let c = make_cmd(agent);
        json!({ "command": c[0], "args": c[1..] })
    };
    write_file(&shadow.join("ra-mcp.json"), &pretty(&json!({ "mcpServers": { "remote": spec("claude") } })))?;
    let mut pi = spec("pi");
    pi["exposure"] = json!("direct");
    write_file(&shadow.join(".pi").join("mcp.json"), &pretty(&json!({ "mcpServers": { "remote": pi } })))?;
    // opencode: later rules win, so these follow its own "allow everything" base.
    let mut rules: Vec<Value> = ["shell", "read", "edit", "glob", "grep"].iter()
        .map(|a| json!({ "action": a, "resource": "*", "effect": "deny" })).collect();
    // The last matching rule wins: remote tools ask, except the ones that only read.
    rules.push(json!({ "action": "remote_*", "resource": "*", "effect": "ask" }));
    rules.extend(READ_ONLY.iter()
        .map(|t| json!({ "action": format!("remote_{t}"), "resource": "*", "effect": "allow" })));
    write_file(&shadow.join("opencode.json"), &pretty(&json!({
        "$schema": "https://opencode.ai/config.json",
        "mcp": { "servers": { "remote": {
            "type": "local", "command": make_cmd("opencode"),
            "codemode": false } } },  // plain tools, so the rules below apply to each call
        "permissions": rules,
    })))?;
    // agy: workspace MCP config with eager tools (so denied local read_file does not
    // block reading lazy tool schemas) and session-only settings for trust and permissions.
    let mut agy = spec("agy");
    agy["timeoutSeconds"] = json!(AGY_MCP_TIMEOUT);
    let agy_tools: serde_json::Map<String, Value> = ALL_TOOLS.iter()
        .map(|t| ((*t).to_string(), json!({ "eager": true }))).collect();
    agy["tools"] = Value::Object(agy_tools);
    write_file(&shadow.join(".agents").join("mcp_config.json"),
               &pretty(&json!({ "mcpServers": { "remote": agy } })))?;
    let agy_allow: Vec<String> = READ_ONLY.iter().map(|t| format!("mcp(remote/{t})")).collect();
    write_file(&shadow.join(".agents").join("ra-settings.json"), &pretty(&json!({
        "trustedWorkspaces": [shadow.display().to_string()],
        "permissions": {
            "deny": ["command(*)", "read_file(*)", "write_file(*)"],
            "allow": agy_allow,
        },
    })))
}

/// A value as inline TOML, for Codex's `-c key=value`.
pub fn toml(v: &Value) -> String {
    match v {
        Value::Object(map) => format!("{{{}}}", map.iter()
            .map(|(k, v)| format!("{k}={}", toml(v))).collect::<Vec<_>>().join(",")),
        Value::Array(list) => format!("[{}]", list.iter().map(toml).collect::<Vec<_>>().join(",")),
        other => other.to_string(),
    }
}

/// The command line that starts `agent` in the project's local folder.
pub fn command(agent: &str, machine: &str, cwd: &str, shadow: &Path, task: Option<&str>,
               extra: &[String], session: Session) -> Result<Vec<String>, String> {
    command_with_server(agent, server_command(machine, cwd, agent), shadow, task, extra, session)
}

/// Same as `command`, with an explicit MCP server argv (used by remote Brain sessions).
pub fn command_with_server(agent: &str, server: Vec<String>, shadow: &Path, task: Option<&str>,
                           extra: &[String], session: Session) -> Result<Vec<String>, String> {
    if session == Session::Resume && !can_resume(agent) {
        return Err(format!("{agent} cannot open its list of conversations from the command line; \
                            use -c for the last one, or pick one inside {agent}"));
    }
    let bin = binary(agent);
    let mut extra = extra.to_vec();
    let task: Vec<String> = task.filter(|t| !t.is_empty()).map(|t| vec![t.to_string()]).unwrap_or_default();
    let mut cmd = vec![bin];
    match agent {
        "claude" => {
            let mut allowed: Vec<String> = READ_ONLY.iter().map(|t| format!("mcp__remote__{t}")).collect();
            for flag in ["--allowedTools", "--allowed-tools"] {  // merge with the caller's list
                if let Some(i) = extra.iter().position(|x| x == flag) {
                    let mut j = i + 1;
                    while j < extra.len() && !extra[j].starts_with('-') {
                        j += 1;
                    }
                    allowed.extend(extra.drain(i..j).skip(1));
                }
            }
            match session {
                Session::Continue => cmd.push("--continue".into()),
                Session::Resume => cmd.push("--resume".into()),
                Session::New => {}
            }
            cmd.extend(task);
            cmd.extend(extra);
            // The allow list is a flag: a project's own settings.json is ignored
            // until its folder is trusted.
            cmd.extend(crate::sv!["--mcp-config", shadow.join("ra-mcp.json").display(),
                                  "--disallowedTools", CLAUDE_LOCAL_TOOLS,
                                  "--allowedTools", allowed.join(",")]);
        }
        "codex" => {
            match session {
                Session::Continue => cmd.extend(crate::sv!["resume", "--last"]),
                Session::Resume => cmd.push("resume".into()),
                Session::New => {}
            }
            let mut cfg = vec![
                format!("mcp_servers.remote.command={}", toml(&json!(server[0]))),
                format!("mcp_servers.remote.args={}", toml(&json!(server[1..]))),
            ];
            cfg.extend(READ_ONLY.iter()
                .map(|t| format!("mcp_servers.remote.tools.{t}.approval_mode=\"approve\"")));
            for c in cfg {
                cmd.extend(["-c".to_string(), c]);
            }
            cmd.extend(extra);
            cmd.extend(task);
        }
        "pi" => {
            cmd.extend(crate::sv!["--approve", "--no-builtin-tools"]);
            match session {
                Session::Continue => cmd.push("--continue".into()),
                Session::Resume => cmd.push("--resume".into()),
                Session::New => {}
            }
            cmd.extend(extra);
            cmd.extend(task);
        }
        "opencode" => {
            if session == Session::Continue {
                cmd.push("--continue".into());
            }
            cmd.extend(extra);
            if let Some(t) = task.into_iter().next() {
                cmd.extend(["--prompt".to_string(), t]);
            }
        }
        "agy" => {
            cmd.extend(crate::sv!["--settings", shadow.join(".agents").join("ra-settings.json").display()]);
            if session == Session::Continue {
                cmd.push("--continue".into());
            }
            cmd.extend(extra);
            if let Some(t) = task.into_iter().next() {
                cmd.extend(["-i".to_string(), t]);
            }
        }
        other => return Err(format!("no agent {other:?}; choose from {}", ALL.join(", "))),
    }
    Ok(cmd)
}

/// Would this agent start in the folder without first asking the person to trust it?
pub fn trusted(agent: &str, shadow: &Path) -> bool {
    let read = |path: PathBuf| -> Option<Value> {
        serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
    };
    let shadow_text = shadow.display().to_string();
    match agent {
        "claude" => read(user_home().join(".claude.json"))
            .and_then(|v| v.get("projects")?.get(&shadow_text)?.get("hasTrustDialogAccepted")?.as_bool())
            .unwrap_or(false),
        // Codex and opencode start in these folders without asking; pi gets --approve,
        // and agy gets trustedWorkspaces via --settings.
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(agent: &str, task: Option<&str>, extra: &[&str], session: Session) -> Vec<String> {
        let extra: Vec<String> = extra.iter().map(|s| s.to_string()).collect();
        command(agent, "a100", "/srv/api", Path::new("/s"), task, &extra, session).unwrap()
    }

    #[test]
    fn claude_loses_local_tools_and_merges_the_allow_list() {
        let c = cmd("claude", Some("do x"), &["--model", "m"], Session::New);
        assert_eq!(&c[1..4], ["do x", "--model", "m"]);
        assert!(c.join(" ").contains("--disallowedTools Bash,Read,"));
        let c = cmd("claude", None, &["--allowedTools", "mcp__remote__Bash", "--verbose"], Session::Resume);
        assert_eq!(c[1], "--resume");
        assert_eq!(c.iter().filter(|x| *x == "--allowedTools").count(), 1);
        assert!(c.last().unwrap().ends_with("mcp__remote__BashOutput,mcp__remote__Bash"));
        assert!(c.contains(&"--verbose".to_string()));
    }

    #[test]
    fn codex_gets_the_server_as_flags() {
        let c = cmd("codex", Some("task"), &[], Session::Continue).join(" ");
        assert!(c.contains("codex resume --last -c mcp_servers.remote.command=\""), "{c}");
        assert!(c.contains("\"--agent\",\"codex\"]"), "{c}");
        assert!(c.contains("tools.Read.approval_mode=\"approve\"") && !c.contains("tools.Bash."));
        assert!(c.ends_with(" task"));
        assert_eq!(cmd("codex", None, &[], Session::Resume)[1], "resume");
    }

    #[test]
    fn the_others() {
        assert_eq!(cmd("pi", None, &[], Session::Continue)[1..], ["--approve", "--no-builtin-tools", "--continue"]);
        assert_eq!(cmd("opencode", Some("t"), &[], Session::Continue)[1..], ["--continue", "--prompt", "t"]);
        let no = command("opencode", "m", "/", Path::new("/s"), None, &[], Session::Resume);
        assert!(no.unwrap_err().contains("use -c"));
        let settings = Path::new("/s").join(".agents").join("ra-settings.json").display().to_string();
        assert_eq!(cmd("agy", Some("t"), &["--model", "m"], Session::Continue)[1..],
                   ["--settings", &settings, "--continue", "--model", "m", "-i", "t"]);
        assert_eq!(cmd("agy", None, &[], Session::New)[1..], ["--settings", &settings]);
        let no = command("agy", "m", "/", Path::new("/s"), None, &[], Session::Resume);
        assert!(no.unwrap_err().contains("use -c"));
    }

    #[test]
    fn inline_toml() {
        assert_eq!(toml(&json!({"a": ["x y", 1], "b": "q\"r"})), r#"{a=["x y",1],b="q\"r"}"#);
    }

    #[test]
    fn configs_for_every_agent() {
        let dir = std::env::temp_dir().join(format!("ra-configs-{}", std::process::id()));
        write_configs(&dir, "a100", "/srv/api").unwrap();
        let read = |p: &str| -> Value { serde_json::from_str(&std::fs::read_to_string(dir.join(p)).unwrap()).unwrap() };
        assert_eq!(read("ra-mcp.json")["mcpServers"]["remote"]["args"][6], "claude");
        assert_eq!(read(".pi/mcp.json")["mcpServers"]["remote"]["exposure"], "direct");
        let oc = read("opencode.json");
        assert_eq!(oc["mcp"]["servers"]["remote"]["command"][1], "mcp");
        assert_eq!(oc["permissions"][0], json!({"action": "shell", "resource": "*", "effect": "deny"}));
        assert_eq!(oc["permissions"][5], json!({"action": "remote_*", "resource": "*", "effect": "ask"}));
        assert_eq!(oc["permissions"][6]["action"], "remote_Read");
        let agy_mcp = read(".agents/mcp_config.json");
        assert_eq!(agy_mcp["mcpServers"]["remote"]["args"][6], "agy");
        assert_eq!(agy_mcp["mcpServers"]["remote"]["timeoutSeconds"], 660);
        assert_eq!(agy_mcp["mcpServers"]["remote"]["tools"]["Bash"]["eager"], true);
        assert_eq!(agy_mcp["mcpServers"]["remote"]["tools"]["Worker"]["eager"], true);
        let agy_cfg = read(".agents/ra-settings.json");
        assert_eq!(agy_cfg["trustedWorkspaces"], json!([dir.display().to_string()]));
        assert_eq!(agy_cfg["permissions"]["deny"], json!(["command(*)", "read_file(*)", "write_file(*)"]));
        assert_eq!(agy_cfg["permissions"]["allow"],
                   json!(["mcp(remote/Read)", "mcp(remote/Grep)", "mcp(remote/Glob)", "mcp(remote/BashOutput)"]));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
