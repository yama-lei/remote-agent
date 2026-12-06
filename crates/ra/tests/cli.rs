//! Test of the `ra` launcher against a real hc machine, without starting a real agent.
//!
//!     RA_TEST_MACHINES=a100 cargo test -p ra --test cli -- --nocapture
//!
//! Uses its own RA_HOME, so the real recent list is not touched.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::{on, Checks, RA};
use serde_json::Value;

struct Ra {
    home: PathBuf,
    env: Vec<(String, String)>,
}

impl Ra {
    /// (exit code, stdout, stderr), run from `dir` with no terminal.
    fn at(&self, dir: &Path, args: &[&str]) -> (i32, String, String) {
        let out = Command::new(RA).args(args).current_dir(dir)
            .env("RA_HOME", &self.home).env_remove("RA_AGENT").envs(self.env.iter().cloned())
            .stdin(Stdio::null()).output().expect("ra runs");
        (out.status.code().unwrap_or(-1),
         String::from_utf8_lossy(&out.stdout).trim().to_string(),
         String::from_utf8_lossy(&out.stderr).trim().to_string())
    }

    fn run(&self, args: &[&str]) -> (i32, String, String) {
        self.at(&self.home, args)
    }
}

#[test]
fn launcher_on_a_real_machine() {
    let Some(machines) = common::machines() else {
        return println!("skipped: set RA_TEST_MACHINES=<machine>");
    };
    let m = machines[0].as_str();
    let home = std::env::temp_dir().join(common::unique("ra-home"));
    std::fs::create_dir_all(&home).unwrap();
    let mut ra = Ra { home: home.clone(), env: vec![] };
    let mut t = Checks::default();
    let json = |s: &str| serde_json::from_str::<Value>(s).unwrap_or(Value::Null);

    let (_, out, _) = ra.run(&["dirs", m, "/"]);
    let got = json(&out);
    t.check("dirs: lists /", got["path"] == "/"
            && got["dirs"].as_array().is_some_and(|d| d.iter().any(|d| d["name"] == "tmp")), &out);
    let (_, out, _) = ra.run(&["dirs", m, "~"]);
    t.check("dirs: ~ expands", json(&out)["path"].as_str().is_some_and(|p| p.starts_with('/')), &out);
    let (_, out, _) = ra.run(&["dirs", m, "/no/such/dir"]);
    t.check("dirs: missing folder is an error", json(&out).get("error").is_some(), &out);

    let (_, out, _) = ra.run(&["-n", m, "/tmp", "do x", "--", "--model", "m"]);
    let shadow = out.strip_prefix("cd ").and_then(|s| s.split(" && ").next()).unwrap_or("").to_string();
    let projects = home.join("projects");
    t.check("dry run: the local folder is named after the remote one, plus a hash",
            Path::new(&shadow).parent() == Some(&projects.join(m))
            && Path::new(&shadow).file_name().is_some_and(|n| {
                let n = n.to_string_lossy();
                n.starts_with("tmp-") && n.len() == 12
            }), &out);
    t.check("dry run: claude by default, local tools off",
            out.starts_with(&format!("cd {shadow} && claude 'do x' --model m --mcp-config {shadow}/ra-mcp.json"))
            && out.contains("--disallowedTools Bash,Read") && out.contains("mcp__remote__Read"), &out);
    let (_, out, _) = ra.run(&["-n", "-a", "claude", m, "/tmp", "--", "--allowedTools", "mcp__remote__Bash"]);
    t.check("dry run: caller's allow list is merged",
            out.ends_with("mcp__remote__BashOutput,mcp__remote__Bash") && out.matches("--allowedTools").count() == 1, &out);
    let (_, out, _) = ra.run(&["-n", "-c", "-a", "codex", m, "/tmp", "task"]);
    t.check("dry run: codex", out.contains("codex resume --last -c 'mcp_servers.remote.command=")
            && out.contains(r#""--agent","codex"]"#) && out.contains(r#"tools.Read.approval_mode="approve""#)
            && !out.contains("tools.Bash.") && out.ends_with(" task"), &out);
    let (_, out, _) = ra.run(&["-n", "--agent=pi", "-c", m, "/tmp"]);
    t.check("dry run: pi", out.ends_with("pi --approve --no-builtin-tools --continue"), &out);
    let (_, out, _) = ra.run(&["-n", "-a", "opencode", "-c", m, "/tmp", "do x"]);
    t.check("dry run: opencode", out.ends_with("opencode --continue --prompt 'do x'"), &out);
    let (_, out, _) = ra.run(&["-n", "-a", "agy", "-c", m, "/tmp", "do x"]);
    t.check("dry run: agy",
            out.ends_with(&format!("agy --settings {shadow}/.agents/ra-settings.json --continue -i 'do x'")), &out);
    let (_, out, _) = ra.run(&["-n", "-r", m, "/tmp"]);
    t.check("dry run: -r opens claude's list", out.contains("&& claude --resume --mcp-config"), &out);
    let (_, out, _) = ra.run(&["-n", "-r", "-a", "codex", m, "/tmp"]);
    t.check("dry run: -r opens codex's list", out.contains("&& codex resume -c "), &out);
    let (code, _, err) = ra.run(&["-n", "-r", "-a", "opencode", m, "/tmp"]);
    t.check("-r is refused for opencode", code != 0 && err.contains("use -c"), &err);
    let (code, _, err) = ra.run(&["-n", "-r", "-a", "agy", m, "/tmp"]);
    t.check("-r is refused for agy", code != 0 && err.contains("use -c"), &err);
    let (code, _, err) = ra.run(&["-n", "-r", "-c", m, "/tmp"]);
    t.check("-c with -r is refused", code != 0 && err.contains("do not go together"), &err);
    t.check("dry run writes nothing", !projects.exists(), "");

    let (code, _, err) = ra.run(&["-n", "-a", "nope", m]);
    t.check("unknown agent refused", code != 0 && err.contains("no agent"), &err);
    let (code, _, err) = ra.run(&["-n", "no-such-machine", "/tmp"]);
    t.check("unknown machine refused", code != 0 && err.contains("no machine"), &err);
    let (code, _, err) = ra.run(&["-n", m, "/no/such/dir"]);
    t.check("missing folder refused", code != 0 && err.contains("no directory"), &err);
    let (code, _, err) = ra.run(&[]);
    t.check("no terminal: asks for arguments instead of hanging", code != 0 && err.contains("ra <machine> <dir>"), &err);
    let (code, out, err) = ra.run(&["-n", m]);
    t.check("no terminal: `ra <machine>` means its home", code == 0 && out.contains("claude"), &err);

    // A stand-in agent shows what a real start writes and runs, without a model call.
    let fake = home.join("fake-agent");
    std::fs::write(&fake, "#!/bin/sh\npwd\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let fake = fake.display().to_string();
    let made = ["ra-mcp.json", ".pi/mcp.json", "opencode.json",
                ".agents/mcp_config.json", ".agents/ra-settings.json",
                ".ra/project.json", "AGENTS.md", "CLAUDE.md"];
    let read = |rel: &str| std::fs::read_to_string(Path::new(&shadow).join(rel)).unwrap_or_default();
    for agent in ["claude", "pi", "opencode", "agy", "codex"] {
        ra.env.push((format!("RA_{}", agent.to_uppercase()), fake.clone()));
        let (code, out, err) = ra.run(&["-a", agent, m, "/tmp"]);
        t.check(&format!("start as {agent}: runs in the project's folder, every agent's files written"),
                code == 0 && out == shadow && made.iter().all(|f| Path::new(&shadow).join(f).is_file())
                && read("AGENTS.md").contains(&format!("{m}:/tmp")) && read("AGENTS.md") == read("CLAUDE.md")
                && json(&read(".ra/project.json"))["agent"] == agent, (code, &out, &err));
    }
    let server = json(&read("ra-mcp.json"))["mcpServers"]["remote"].clone();
    t.check("the MCP settings start this ra", server["command"] == RA
            && server["args"] == serde_json::json!(["mcp", "--machine", m, "--cwd", "/tmp", "--agent", "claude"]), &server);
    let (_, out, _) = ra.run(&["ls"]);
    t.check("ls: project remembered with its last agent",
            out.split('\t').take(3).collect::<Vec<_>>() == [m, "/tmp", "codex"], &out);
    let (_, out, _) = ra.run(&["-n", m, "/tmp"]);
    t.check("default agent is the project's last", out.contains(&format!(" && {fake}")) && out.contains("mcp_servers"), &out);
    let (_, out, _) = ra.run(&["-n", "-"]);
    t.check("ra - is the most recent project", out.contains(&shadow), &out);
    let (_, out, _) = ra.run(&["ls", "--json"]);
    let got = json(&out);
    let leak = out.split("sshpass").skip(1).any(|rest| {
        let rest = rest.trim_start();
        rest.starts_with("-p") && !rest[2..].trim_start().starts_with("***")
    });
    t.check("ls --json: recent, machines, agents; no password",
            got["recent"][0]["cwd"] == "/tmp" && got["recent"][0]["shadow"] == shadow.as_str()
            && got["machines"].as_array().is_some_and(|l| l.iter().any(|x| x["name"] == m))
            && got["agents"].as_array().is_some_and(|l| l.iter().any(|a| a == "codex"))
            && got["hc"] == true && !leak, out.chars().take(200).collect::<String>());
    let (code, out, _) = ra.run(&["check", "-a", "claude", m, "/tmp"]);
    t.check("check: an unseen folder is not trusted for claude", code == 1 && out == shadow, (code, &out));
    let (code, out, _) = ra.run(&["check", "-a", "pi", m, "/tmp"]);
    t.check("check: pi does not ask", code == 0, (code, &out));
    let (code, out, _) = ra.run(&["check", "-a", "agy", m, "/tmp"]);
    t.check("check: agy does not ask", code == 0, (code, &out));
    let (code, out, err) = ra.run(&["rm", m, "/tmp"]);
    t.check("rm: forgets the project and its folder",
            code == 0 && !Path::new(&shadow).exists() && ra.run(&["ls"]).1.is_empty(), (&out, &err));

    // init and sync, on a project with a skill, a command and instructions.
    let root = format!("/tmp/{}", common::unique("ra-test"));
    on(m, &format!(
        "mkdir -p {root}/.claude/skills/deploy/scripts {root}/.claude/commands {root}/.agents/skills/lint && cd {root} && \
         printf -- '---\\nname: deploy\\ndescription: ship it\\n---\\n\\n# Deploy\\nRun scripts/run.sh\\n' > .claude/skills/deploy/SKILL.md && \
         echo 'echo run' > .claude/skills/deploy/scripts/run.sh && echo '# Lint' > .agents/skills/lint/SKILL.md && \
         echo 'say hi' > .claude/commands/hi.md && echo 'project rule: be brief' > AGENTS.md"));
    let (code, out, err) = ra.run(&["init", "-a", "pi", m, &root]);
    let local = PathBuf::from(&out);
    let text = |rel: &str| std::fs::read_to_string(local.join(rel)).unwrap_or_default();
    t.check("init: prints the local folder and remembers the project",
            code == 0 && local.starts_with(projects.join(m)) && local.join(".ra/project.json").is_file()
            && ra.run(&["ls"]).1.starts_with(&format!("{m}\t{root}\tpi")), (code, &out, &err));
    let skill = text(".claude/skills/deploy/SKILL.md");
    t.check("sync: SKILL.md gets a two-line note after its front matter",
            skill == format!("---\nname: deploy\ndescription: ship it\n---\n\n\
                              > Remote skill at {m}:{root}/.claude/skills/deploy/ (use mcp__remote__* tools):\n\
                              > SKILL.md  scripts/run.sh\n\n# Deploy\nRun scripts/run.sh\n"), &skill);
    t.check("sync: a skill without front matter gets the note first",
            text(".agents/skills/lint/SKILL.md")
            == format!("> Remote skill at {m}:{root}/.agents/skills/lint/ (use mcp__remote__* tools):\n> SKILL.md\n\n# Lint\n"),
            text(".agents/skills/lint/SKILL.md"));
    t.check("sync: only SKILL.md is copied from a skill; commands come whole",
            !local.join(".claude/skills/deploy/scripts").exists() && text(".claude/commands/hi.md") == "say hi\n", "");
    t.check("sync: the project's instructions follow the generated ones",
            text("AGENTS.md").contains(&format!("# Project instructions from {m}:{root}/AGENTS.md\n\nproject rule: be brief"))
            && text("CLAUDE.md") == text("AGENTS.md"), text("AGENTS.md"));
    on(m, &format!("cd {root} && rm -rf .claude/skills && echo 'project rule: be thorough' > AGENTS.md"));
    let (code, out, err) = ra.at(&local.join(".claude"), &["sync"]);
    t.check("sync: without arguments it refreshes the project of the current folder",
            code == 0 && Path::new(&out) == local && text("AGENTS.md").contains("be thorough")
            && !local.join(".claude/skills").exists() && local.join(".agents/skills/lint/SKILL.md").is_file()
            && json(&text(".ra/project.json"))["agent"] == "pi", (code, &out, &err));
    let (code, _, err) = ra.run(&["sync"]);
    t.check("sync: outside a project it asks for one", code != 0 && err.contains("ra sync <machine> <dir>"), &err);
    on(m, &format!("rm -rf {root}"));

    // Without hc: say how to get it, and do not hang on a question nobody can answer.
    ra.env.push(("RA_HC".into(), "/no/such/hc".into()));
    let (code, _, err) = ra.run(&["-n", m, "/tmp"]);
    t.check("no hc: the install command is shown",
            code == 1 && err.contains("hc not found") && err.contains("releases.herdr.dev/core/install"), &err);
    let (code, out, _) = ra.run(&["ls", "--json"]);
    t.check("no hc: ls --json still answers", code == 0 && json(&out)["hc"] == false
            && json(&out)["install"].as_str().is_some_and(|c| c.contains("releases.herdr.dev")), &out);

    let _ = std::fs::remove_dir_all(home);
    t.done();
}
