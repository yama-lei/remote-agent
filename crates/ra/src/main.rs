//! ra: run a coding agent on this computer with its hands on an hc machine.

mod picker;

use std::collections::HashMap;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{exit, Command};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use ra_core::acp;
use ra_core::agents::{self, Session};
use ra_core::brain::{self, ClientInput, RemoteBrainLaunch};
use ra_core::tenant::{self, CredentialKind, NewUserOpts, Role};
use ra_core::transport::{ReverseTcpTransport, Router};
use ra_core::{hc, host, machines, mcp, project, remote, serve, sh_join, sh_quote, sync, transport, wire, VERSION};
use serde_json::{json, Value};

const HELP: &str = "\
ra: run a coding agent on this computer with its hands on an hc machine.

    ra                          pick a recent project, or a machine and a folder
    ra <machine>                browse that machine's folders and pick one
    ra <machine> <dir>          work in dir on that machine
    ra <machine> <dir> \"task\"   same, with a first message
    ra -                        the most recent project

Options, before the machine:
    -a, --agent <name>          claude | codex | pi | opencode | agy
                                (default: the project's last, else $RA_AGENT, else claude)
    --brain <machine|uri>       run the agent on a remote Brain host (reverse / 3-way mode)
    --account <id>              select a specific pool account (admin only, with --brain)
    --stdio                     use raw stdio instead of a PTY (with --brain)
    -c, --continue              continue the project's last conversation
    -r, --resume                choose from the agent's list of this project's conversations
    -n, --dry-run               print the command instead of running it
    -- <args>                   everything after -- goes to the agent as written

Commands:
    ra ls [--json]              recent projects
    ra add [<name>] <uri>       save a machine (ra://, ssh://, hc://, ws://, wss://)
    ra add <name> --via \"<cmd>\" save a custom stdio transport (docker, kubectl, wsl, ...)
    ra hosts [--json]           list saved machines
    ra rm-host <name>           remove a saved machine
    ra rm <machine> [dir]       forget a recent project (or all of a machine's)
    ra dirs <machine> [dir]     the folders inside dir, as JSON (used by pickers)
    ra exec <machine> [--cwd d] <cmd>   run a shell command on any machine
    ra init <machine> <dir>     only make the project's local folder; prints its path
    ra sync [<machine> <dir>]   copy the project's skills and instructions again
                                (without arguments: the project of the current folder)
    ra check [-a agent] <machine> <dir>
                                would the agent start without asking to trust the folder? (exit 0/1)
    ra doctor                   check ra, agents, saved hosts, and optional hc machines
    ra host [<dir>]             expose this machine over WSS + HTTP MCP + Admin API
    ra host user <add|ls|rm|rotate>         manage multi-tenant Brain users & quotas
    ra host account <add|login|status|ls|rm|enable|disable>
                                            manage OAuth / API-key credential pool
    ra host usage [--user u] [--account a] [--days n] [--json]
                                            inspect per-user & per-account usage
    ra acp [-a agent] [--brain b] [<hand> [<dir>]] [-- <args>]
                                ACP proxy over stdio (Zed / acpc / paseo) with native
                                diff rendering, path rewriting & unified permissions
    ra mcp --machine <m> --cwd <dir> --agent <a>
                                the MCP server the agents talk to (stdio)
    ra node --stdio             speak the ra wire protocol over stdin/stdout
    ra serve [<machine> [<dir>]] share a machine (default: this computer) as a remote
                                MCP connector for Claude, ChatGPT or Gemini, through a
                                Cloudflare tunnel, with OAuth sign-in by passcode
                                (--tunnel quick|none|<name> --hostname <host>, --port,
                                --no-auth, --allow-machine <m>, --worker, --reset)

The agent runs here, with this computer's login, network, skills and subagents.
Its file and shell tools are replaced by mcp__remote__* tools that act on the
machine. Claude Code, pi, opencode and agy lose their local file and shell tools;
Codex keeps its own, which cannot be turned off, and is told its tools act on
this computer. Machines come from `hc machine ls`; add them with `hc machine add`.

Each remote project gets a local folder under the data folder ($RA_HOME, default
~/.local/share/ra), so history, memory and settings are kept per remote project.";

const USAGE: &str = "usage: ra [-a agent] [-c | -r] [-n] [<machine> [<dir> [\"task\"]]] [-- agent args]";

fn die(msg: impl AsRef<str>) -> ! {
    eprintln!("ra: {}", msg.as_ref());
    exit(1)
}

fn or_die<T>(r: Result<T, String>) -> T {
    r.unwrap_or_else(|e| die(e))
}

fn terminal() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

fn hc_path() -> Option<PathBuf> {
    agents::which(&hc::bin())
}

/// Make sure hc is there; offer to install herdr-core when it is not.
fn ensure_hc() {
    if hc_path().is_some() {
        return;
    }
    let install = hc::install_command();
    if !terminal() {
        die(format!("hc not found. Install herdr-core:\n    {install}"));
    }
    eprint!("ra: hc not found. Install herdr-core now? [Y/n] ");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    let _ = std::io::stdin().read_line(&mut answer);
    if !matches!(answer.trim().to_lowercase().as_str(), "" | "y" | "yes") {
        die(format!("install it yourself with:\n    {install}"));
    }
    let status = if cfg!(windows) {
        Command::new("powershell").args(["-c", "irm https://releases.herdr.dev/core/install.ps1 | iex"]).status()
    } else {
        Command::new("sh").args(["-c", install]).status()
    };
    if !status.map(|s| s.success()).unwrap_or(false) {
        die(format!("the installer failed; run it yourself:\n    {install}"));
    }
    if hc_path().is_none() {
        // A fresh install may not be on this shell's PATH yet.
        let name = if cfg!(windows) { "hc.exe" } else { "hc" };
        let found = [".local/bin", ".herdr/bin", ".cargo/bin"].iter()
            .map(|d| project::user_home().join(d).join(name)).find(|p| p.is_file());
        match found {
            Some(path) => std::env::set_var("RA_HC", path),
            None => die("herdr-core is installed, but `hc` is not on PATH yet; open a new terminal, or set RA_HC"),
        }
    }
}

// ------------------------------------------------------------------- commands

fn cmd_ls(as_json: bool) {
    let recent = project::load_recent();
    if !as_json {
        for r in &recent {
            println!("{}\t{}\t{}\t{}", r.machine, r.cwd, r.agent, project::ago(r.at));
        }
        return;
    }
    let has_hc = hc_path().is_some();
    let saved = machines::load();
    let (hc_list, error) = match has_hc.then(hc::machines) {
        Some(Ok(list)) => (list, None),
        Some(Err(e)) => (vec![], Some(e)),
        None => (vec![], None),
    };
    let mut machine_json: Vec<Value> = saved.iter().map(|e| json!({
        "name": e.name,
        "kind": e.spec.kind(),
        "state": "connected",
        "why": e.spec.summary(),
    })).collect();
    for m in &hc_list {
        if !saved.iter().any(|e| e.name == m.name) {
            machine_json.push(json!({
                "name": m.name,
                "kind": "hc",
                "state": m.state,
                "why": m.why,
            }));
        }
    }
    let recent: Vec<Value> = recent.iter().map(|r| {
        let mut v = r.to_json();
        v["shadow"] = json!(project::shadow_dir(&r.machine, &r.cwd));
        v
    }).collect();
    println!("{}", json!({
        "version": VERSION,
        "recent": recent,
        "machines": machine_json,
        "agents": agents::installed(),
        "resumable": agents::ALL.iter().filter(|a| agents::can_resume(a)).collect::<Vec<_>>(),
        "hc": has_hc,
        "install": hc::install_command(),
        "error": error,
    }));
}

fn cmd_rm(args: &[String]) {
    if args.is_empty() || args.len() > 2 {
        die("usage: ra rm <machine> [dir]");
    }
    let (machine, cwd) = (&args[0], args.get(1));
    let (gone, keep): (Vec<_>, Vec<_>) = project::load_recent().into_iter()
        .partition(|r| r.machine == *machine && cwd.is_none_or(|c| *c == r.cwd));
    if gone.is_empty() {
        die("no such recent project; see `ra ls`");
    }
    or_die(project::write_recent(&keep).map_err(|e| e.to_string()));
    for r in gone {
        // Only files ra wrote live here; the agents keep their histories elsewhere.
        let _ = std::fs::remove_dir_all(project::shadow_dir(&r.machine, &r.cwd));
        println!("forgot {}:{}", r.machine, r.cwd);
    }
}

/// The first line a program prints for `--version`, or nothing within 20 s.
fn version_of(program: &str) -> String {
    let (tx, rx) = std::sync::mpsc::channel();
    let program = program.to_string();
    std::thread::spawn(move || {
        let _ = tx.send(Command::new(program).arg("--version").stdin(std::process::Stdio::null()).output());
    });
    let Ok(Ok(out)) = rx.recv_timeout(Duration::from_secs(20)) else { return String::new() };
    let text = if out.stdout.is_empty() { out.stderr } else { out.stdout };
    String::from_utf8_lossy(&text).trim().lines().next().unwrap_or("").to_string()
}

fn cmd_doctor() -> ! {
    let mut bad = 0;
    let mut say = |ok: Option<bool>, label: &str, detail: &str| {
        let mark = match ok {
            Some(true) => "\x1b[32m✓\x1b[0m",
            Some(false) => {
                bad += 1;
                "\x1b[31m✗\x1b[0m"
            }
            None => "\x1b[33m·\x1b[0m",
        };
        let detail = if detail.is_empty() { String::new() } else { format!("  \x1b[2m{detail}\x1b[0m") };
        println!(" {mark} {label}{detail}");
    };
    println!("This computer");
    let ra = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
    say(Some(true), "ra", &format!("{VERSION}  {ra}"));
    match hc_path() {
        Some(_) => say(Some(true), "hc", &version_of(&hc::bin())),
        None => say(None, "hc", "not installed (optional; needed only for hc machines)"),
    }
    for tool in ["rg", "git"] {
        match agents::which(tool) {
            Some(_) => say(Some(true), tool, &version_of(tool)),
            None => say(None, tool, "not installed"),
        }
    }
    let found = agents::installed();
    for a in agents::ALL {
        if found.contains(&a) {
            say(Some(true), a, &version_of(&agents::binary(a)));
        } else {
            say(None, a, "not installed");
        }
    }
    if found.is_empty() {
        say(Some(false), "no agent is installed", "");
    }
    let saved = machines::load();
    if !saved.is_empty() {
        println!("Saved hosts");
        let results: Vec<(Result<Value, String>, Duration)> = std::thread::scope(|s| {
            let jobs: Vec<_> = saved.iter().map(|e| s.spawn(move || {
                let t = Instant::now();
                let res = transport::from_spec(&e.spec).and_then(|tr| tr.call("ping", json!({}), 10));
                (res, t.elapsed())
            })).collect();
            jobs.into_iter().map(|j| j.join().unwrap_or((Err("internal error".into()), Duration::ZERO))).collect()
        });
        for (e, (res, took)) in saved.iter().zip(results) {
            match res {
                Ok(_) => say(Some(true), &e.name, &format!("{} ({}) · {} ms", e.spec.kind(), e.spec.summary(), took.as_millis())),
                Err(err) => say(Some(false), &e.name, &format!("{}: {}", e.spec.kind(), err.chars().take(120).collect::<String>())),
            }
        }
    }
    if hc_path().is_none() {
        exit(if bad > 0 { 1 } else { 0 });
    }

    let probe = "for t in rg git; do command -v $t >/dev/null 2>&1 && echo \"+$t\" || echo \"-$t\"; done";
    println!("Machines");
    let machines = match hc::machines() {
        Ok(list) => list,
        Err(e) => {
            say(Some(false), "hc machine ls", &e);
            exit(1);
        }
    };
    if machines.is_empty() {
        say(Some(false), "none", "add one with: hc machine add user@host");
    }
    let checks: Vec<Option<(Result<Value, String>, Duration)>> = std::thread::scope(|s| {
        let jobs: Vec<_> = machines.iter().map(|m| s.spawn(move || {
            m.connected().then(|| {
                let t = Instant::now();
                (hc::exec_sh(&m.name, None, probe, 20, true), t.elapsed())
            })
        })).collect();
        jobs.into_iter().map(|j| j.join().unwrap_or(None)).collect()
    });
    let short = |s: &str| s.chars().take(100).collect::<String>();
    for (m, got) in machines.iter().zip(checks) {
        match got {
            None => say(None, &m.name, &short(&format!("{}: {}", m.state, m.why))),
            Some((Err(e), _)) => say(Some(false), &m.name, &short(&e)),
            Some((Ok(r), took)) => {
                let out = hc::b64(&r, "stdout");
                let missing = |tool: &str| out.lines().any(|l| l == format!("-{tool}"));
                let mut notes = vec![format!("{} ms", took.as_millis())];
                if missing("rg") {
                    notes.push("no ripgrep: Grep and Glob fall back to grep and find (slower)".into());
                }
                if missing("git") {
                    notes.push("no git: nothing to undo edits with".into());
                }
                say(if notes.len() > 1 { None } else { Some(true) }, &m.name, &notes.join("; "));
            }
        }
    }
    exit(if bad > 0 { 1 } else { 0 })
}

fn cmd_mcp(args: &[String]) {
    let mut cfg = mcp::Config { machine: "local".into(), agent: "claude".into(), ..Default::default() };
    let mut reverse_addr: Option<String> = None;
    let mut reverse_token: Option<String> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let (key, inline) = match a.split_once('=') {
            Some((k, v)) => (k, Some(v.to_string())),
            None => (a.as_str(), None),
        };
        let mut value = || inline.clone().or_else(|| it.next().cloned())
            .unwrap_or_else(|| die("usage: ra mcp --machine <m> --cwd <dir> --agent <a>"));
        match key {
            "--machine" => cfg.machine = value(),
            "--cwd" => cfg.cwd = value(),
            "--agent" => cfg.agent = value(),
            "--reverse" => reverse_addr = Some(value()),
            "--reverse-token" => reverse_token = Some(value()),
            other => die(format!("ra mcp: unknown option {other}")),
        }
    }
    if let Some(addr) = reverse_addr {
        let tok = reverse_token.unwrap_or_default();
        let tr = Arc::new(or_die(ReverseTcpTransport::connect(&addr, &tok)));
        let router = Arc::new(Router::new());
        // Bind BOTH the target hand name AND "local" to the reverse bridge so
        // remote Brain sessions can never escape onto the VPS host filesystem.
        router.register("local", tr.clone());
        router.register(cfg.machine.clone(), tr);
        mcp::serve_with_router(cfg, router);
    } else {
        mcp::serve(cfg);
    }
}

fn cmd_exec(args: &[String]) -> ! {
    let usage = "usage: ra exec <machine> [--cwd <dir>] [--timeout <sec>] [--] <command...>";
    if args.is_empty() {
        die(usage);
    }
    let machine = &args[0];
    let (mut cwd, mut timeout) = (None::<String>, 120u64);
    let mut cmd_parts: Vec<String> = vec![];
    let mut rest = false;
    let mut it = args[1..].iter();
    while let Some(a) = it.next() {
        if rest {
            cmd_parts.push(a.clone());
            continue;
        }
        match a.as_str() {
            "--" => rest = true,
            "--cwd" => cwd = Some(it.next().cloned().unwrap_or_else(|| die(usage))),
            "--timeout" => timeout = it.next().and_then(|v| v.parse().ok()).unwrap_or_else(|| die(usage)),
            _ if cmd_parts.is_empty() && a.starts_with("--cwd=") => cwd = Some(a["--cwd=".len()..].into()),
            _ if cmd_parts.is_empty() && a.starts_with("--timeout=") => {
                timeout = a["--timeout=".len()..].parse().unwrap_or_else(|_| die(usage));
            }
            _ => {
                rest = true;
                cmd_parts.push(a.clone());
            }
        }
    }
    if cmd_parts.is_empty() {
        die(usage);
    }
    ensure_hc_for(machine);
    let command = if cmd_parts.len() == 1 { cmd_parts[0].clone() } else { sh_join(&cmd_parts) };
    let tr = or_die(transport::one_shot(machine));
    let r = or_die(tr.call("exec", json!({
        "command": command,
        "cwd": cwd,
        "timeout": timeout,
        "login": true,
    }), timeout + 30));
    let _ = std::io::stdout().write_all(&hc::b64_bytes(&r, "stdout"));
    let _ = std::io::stderr().write_all(&hc::b64_bytes(&r, "stderr"));
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    exit(r.get("code").and_then(Value::as_i64).unwrap_or(0) as i32);
}

const SERVE_USAGE: &str = "usage: ra serve [<machine> [<dir>]] [--tunnel quick|none|<name>] [--hostname <host>] \
[--port <n>] [--no-auth] [--allow-machine <m>]... [--worker [-a agent]] [--reset]";

fn cmd_serve(args: &[String]) {
    use ra_core::serve::{self, Tunnel};
    let (mut tunnel, mut hostname, mut port, mut auth, mut reset) = ("quick".to_string(), None, 8765u16, true, false);
    let mut share = mcp::Share::default();
    let mut agent = "claude".to_string();
    let mut words = vec![];
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let (key, inline) = match a.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v.to_string())),
            _ => (a.as_str(), None),
        };
        let mut value = || inline.clone().or_else(|| it.next().cloned()).unwrap_or_else(|| die(SERVE_USAGE));
        match key {
            "-h" | "--help" => return println!("{SERVE_USAGE}"),
            "--tunnel" => tunnel = value(),
            "--hostname" => hostname = Some(value()),
            "--port" => port = value().parse().unwrap_or_else(|_| die("--port takes a number")),
            "--no-auth" => auth = false,
            "--allow-machine" => share.also.push(value()),
            "--worker" => share.worker = true,
            "-a" | "--agent" => agent = value(),
            "--reset" => reset = true,
            o if o.starts_with('-') => die(format!("ra serve: unknown option {o}\n{SERVE_USAGE}")),
            _ => words.push(a.clone()),
        }
    }
    if words.len() > 2 {
        die(SERVE_USAGE);
    }
    let machine = words.first().cloned().unwrap_or_else(|| "local".into());
    let cwd = match words.get(1) {
        Some(dir) => or_die(remote::resolve_dir(&machine, dir)),
        None => String::new(),
    };
    let tunnel = match tunnel.as_str() {
        "quick" => Tunnel::Quick,
        "none" => Tunnel::None,
        name => Tunnel::Named {
            name: name.to_string(),
            hostname: hostname.unwrap_or_else(|| die(format!(
                "a named tunnel needs --hostname, the name its DNS points at \
                 (cloudflared tunnel route dns {name} <hostname>)"))),
        },
    };
    if !auth {
        eprintln!("ra serve: --no-auth: anyone who has the URL can run commands on {machine}. \
                   Put Cloudflare Access (or similar) in front of it.");
    }
    let passcode = std::env::var("RA_SERVE_PASSCODE").ok().filter(|p| !p.trim().is_empty())
        .unwrap_or_else(serve::new_passcode);
    let cfg = mcp::Config { machine, cwd, agent, share: Some(share) };
    or_die(serve::run(serve::Options { cfg, port, tunnel, auth, passcode, reset, bearer_token: None }));
}

const HOST_USAGE: &str = "usage: ra host [<dir>] [--name <name>] [--tunnel quick|none|<name>] \
[--hostname <host>] [--port <n>] [--token <token>] [--no-auth] [--oauth] [--allow-machine <m>]... \
[--worker [-a agent]] [--reset]";

fn cmd_host_user(args: &[String]) {
    let usage = "usage: ra host user <add <id> [--admin] [--allow-host-exec] [--agent <a>]... \
                 [--max-concurrent <n>] [--daily-usd <n>] [--monthly-usd <n>] [--daily-tokens <n>] \
                 [--origin <url>] | ls [--json] | rm <id> | rotate <id> [--origin <url>]>";
    match args.first().map(String::as_str) {
        Some("ls") => {
            let as_json = args.iter().any(|a| a == "--json");
            let users = tenant::load_users();
            if as_json {
                let list: Vec<Value> = users.iter().map(tenant::User::to_public_json).collect();
                return println!("{}", Value::Array(list));
            }
            for u in users {
                let lim = u.daily_limit_usd.map(|d| format!("${d:.2}/d")).unwrap_or_else(|| "-".into());
                println!("{}\t{}\tenabled={}\thost_exec={}\tlimit={lim}",
                         u.id, u.role.as_str(), u.enabled, u.allow_host_exec);
            }
        }
        Some("add") => {
            if args.len() < 2 { die(usage); }
            let id = args[1].clone();
            let (mut role, mut allow_host_exec, mut max_concurrent) = (Role::Member, None, 4u32);
            let (mut daily_usd, mut monthly_usd, mut daily_tokens) = (None, None, None);
            let mut allowed_agents = vec![];
            let mut origin: Option<String> = None;
            let mut it = args[2..].iter();
            while let Some(a) = it.next() {
                let mut val = || it.next().cloned().unwrap_or_else(|| die(usage));
                match a.as_str() {
                    "--admin" => role = Role::Admin,
                    "--allow-host-exec" => allow_host_exec = Some(true),
                    "--no-host-exec" => allow_host_exec = Some(false),
                    "--agent" => allowed_agents.push(val()),
                    "--max-concurrent" => max_concurrent = val().parse().unwrap_or_else(|_| die("--max-concurrent takes a number")),
                    "--daily-usd" => daily_usd = Some(val().parse().unwrap_or_else(|_| die("--daily-usd takes a number"))),
                    "--monthly-usd" => monthly_usd = Some(val().parse().unwrap_or_else(|_| die("--monthly-usd takes a number"))),
                    "--daily-tokens" => daily_tokens = Some(val().parse().unwrap_or_else(|_| die("--daily-tokens takes a number"))),
                    "--origin" => origin = Some(val()),
                    other => die(format!("ra host user add: unknown option {other}\n{usage}")),
                }
            }
            let (user, tok) = or_die(tenant::create_user(NewUserOpts {
                id, role, allow_host_exec, allowed_agents, max_concurrent,
                daily_limit_usd: daily_usd, monthly_limit_usd: monthly_usd, daily_limit_tokens: daily_tokens,
            }));
            println!("created user {} ({})", user.id, user.role.as_str());
            println!("  token    {tok}");
            if let Some(orig) = origin {
                let uri = machines::format_ra_uri(&user.id, &orig, Some(&tok), None);
                println!("  connect  {uri}");
                println!("  add      ra add {} {:?}", user.id, uri);
            }
        }
        Some("rotate") => {
            if args.len() < 2 { die(usage); }
            let id = &args[1];
            let origin = args.windows(2).find(|w| w[0] == "--origin").map(|w| w[1].clone());
            let tok = or_die(tenant::rotate_user_token(id));
            println!("rotated token for {id}");
            println!("  token    {tok}");
            if let Some(orig) = origin {
                println!("  connect  {}", machines::format_ra_uri(id, &orig, Some(&tok), None));
            }
        }
        Some("rm") => {
            if args.len() != 2 { die(usage); }
            if !or_die(tenant::delete_user(&args[1])) {
                die(format!("no user {:?}", args[1]));
            }
            println!("removed user {}", args[1]);
        }
        _ => die(usage),
    }
}

fn cmd_host_account(args: &[String]) {
    let usage = "usage: ra host account <add <agent> <id> [--oauth | --api-key <key>] [--env K=V]... [--weight <n>] \
                 | login <agent> <id> [-- <args>] | status <id> | ls [--json] | rm <id> | enable <id> | disable <id>>";
    match args.first().map(String::as_str) {
        Some("ls") => {
            let as_json = args.iter().any(|a| a == "--json");
            let list = tenant::load_accounts();
            if as_json {
                let out: Vec<Value> = list.iter().map(tenant::Account::to_public_json).collect();
                return println!("{}", Value::Array(out));
            }
            for a in list {
                let p = a.to_public_json();
                println!("{}\t{}\t{}\tcreds={}\tenabled={}\tweight={}",
                         a.id, a.agent, a.kind.as_str(), p["has_credentials"], a.enabled, a.weight);
            }
        }
        Some("add") => {
            if args.len() < 3 { die(usage); }
            let (agent, id) = (args[1].as_str(), args[2].as_str());
            if agent != "*" && !agents::known(agent) {
                die(format!("unknown agent {agent:?}; choose from {} or *", agents::ALL.join(", ")));
            }
            let mut kind = CredentialKind::OAuthProfile;
            let mut env: HashMap<String, String> = HashMap::new();
            let mut weight = 1u32;
            let mut it = args[3..].iter();
            while let Some(a) = it.next() {
                let mut val = || it.next().cloned().unwrap_or_else(|| die(usage));
                match a.as_str() {
                    "--oauth" => kind = CredentialKind::OAuthProfile,
                    "--api-key" => {
                        kind = CredentialKind::ApiKey;
                        env.insert(tenant::default_api_key_var(agent).into(), val());
                    }
                    "--env" => {
                        let kv = val();
                        let (k, v) = kv.split_once('=').unwrap_or_else(|| die("--env expects KEY=VALUE"));
                        env.insert(k.to_string(), v.to_string());
                        if k.ends_with("_API_KEY") || k.ends_with("_TOKEN") {
                            kind = CredentialKind::ApiKey;
                        }
                    }
                    "--weight" => weight = val().parse().unwrap_or_else(|_| die("--weight takes a number")),
                    other => die(format!("ra host account add: unknown option {other}\n{usage}")),
                }
            }
            let acct = or_die(tenant::add_account(id, agent, kind, env, weight));
            println!("added account {} ({}, {})", acct.id, acct.agent, acct.kind.as_str());
            if acct.kind == CredentialKind::OAuthProfile {
                println!("  run `ra host account login {} {}` to sign in", acct.agent, acct.id);
            }
        }
        Some("login") => {
            if args.len() < 3 { die(usage); }
            let (agent, id) = (args[1].as_str(), args[2].as_str());
            let extra: Vec<String> = args[3..].iter().skip_while(|a| *a == "--").cloned().collect();
            let accounts = tenant::load_accounts();
            if !accounts.iter().any(|a| a.id == id) {
                let _ = or_die(tenant::add_account(id, agent, CredentialKind::OAuthProfile, HashMap::new(), 1));
            }
            let dir = tenant::account_dir(id);
            let _ = std::fs::create_dir_all(&dir);
            let env = tenant::profile_env(agent, &dir, None);
            let argv = or_die(tenant::login_command(agent, &extra));
            let prog = agents::which(&argv[0]).unwrap_or_else(|| PathBuf::from(&argv[0]));
            let status = Command::new(prog).args(&argv[1..]).envs(&env).status()
                .unwrap_or_else(|e| die(format!("cannot run {}: {e}", argv[0])));
            exit(status.code().unwrap_or(1));
        }
        Some("status") => {
            if args.len() != 2 { die(usage); }
            let acct = tenant::load_accounts().into_iter().find(|a| a.id == args[1])
                .unwrap_or_else(|| die(format!("no account {:?}", args[1])));
            if acct.kind == CredentialKind::ApiKey {
                return println!("{}", acct.to_public_json());
            }
            let Some(argv) = tenant::status_command(&acct.agent) else {
                return println!("{}", acct.to_public_json());
            };
            let env = tenant::profile_env(&acct.agent, &tenant::account_dir(&acct.id), None);
            let prog = agents::which(&argv[0]).unwrap_or_else(|| PathBuf::from(&argv[0]));
            let status = Command::new(prog).args(&argv[1..]).envs(&env).status()
                .unwrap_or_else(|e| die(format!("cannot run {}: {e}", argv[0])));
            exit(status.code().unwrap_or(1));
        }
        Some("enable") | Some("disable") => {
            if args.len() != 2 { die(usage); }
            let enable = args[0] == "enable";
            let acct = or_die(tenant::update_account(&args[1], &json!({ "enabled": enable, "cooldown_until": 0 })));
            println!("{} account {}", if enable { "enabled" } else { "disabled" }, acct.id);
        }
        Some("rm") => {
            if args.len() != 2 { die(usage); }
            if !or_die(tenant::delete_account(&args[1])) {
                die(format!("no account {:?}", args[1]));
            }
            println!("removed account {}", args[1]);
        }
        _ => die(usage),
    }
}

fn cmd_host_usage(args: &[String]) {
    let (mut user, mut account, mut days, mut as_json) = (None, None, 30u64, false);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--user" => user = it.next().cloned(),
            "--account" => account = it.next().cloned(),
            "--days" => days = it.next().and_then(|s| s.parse().ok()).unwrap_or(30),
            "--json" => as_json = true,
            other => die(format!("ra host usage: unknown option {other}")),
        }
    }
    let since = if days == 0 { 0 } else { project::now().saturating_sub(days * 86_400) };
    let summary = tenant::summarize_usage(&tenant::load_usage(since), user.as_deref(), account.as_deref());
    if as_json {
        return println!("{}", serde_json::to_string_pretty(&summary).unwrap());
    }
    let tot = &summary["total"];
    println!("Usage (last {days}d): {} sessions, {} turns, {} tokens, ${:.4}",
             tot["sessions"], tot["turns"], tot["total_tokens"], tot["cost_usd"].as_f64().unwrap_or(0.0));
    if let Some(map) = summary["by_user"].as_object() {
        if !map.is_empty() {
            println!("\nBy user:");
            for (u, b) in map {
                println!("  {u:<16} sessions={:<4} tokens={:<10} cost=${:.4}",
                         b["sessions"], b["total_tokens"], b["cost_usd"].as_f64().unwrap_or(0.0));
            }
        }
    }
    if let Some(map) = summary["by_account"].as_object() {
        if !map.is_empty() {
            println!("\nBy account:");
            for (a, b) in map {
                println!("  {a:<16} sessions={:<4} tokens={:<10} cost=${:.4}",
                         b["sessions"], b["total_tokens"], b["cost_usd"].as_f64().unwrap_or(0.0));
            }
        }
    }
}

fn cmd_host(args: &[String]) {
    match args.first().map(String::as_str) {
        Some("user") => return cmd_host_user(&args[1..]),
        Some("account") => return cmd_host_account(&args[1..]),
        Some("usage") => return cmd_host_usage(&args[1..]),
        _ => {}
    }
    use ra_core::serve::Tunnel;
    let (mut tunnel, mut hostname, mut port) = ("quick".to_string(), None, 8765u16);
    let (mut name, mut token, mut no_auth, mut oauth, mut reset) = (host::default_name(), None, false, false, false);
    let mut allow_machines = vec![];
    let mut worker = false;
    let mut agent = "claude".to_string();
    let mut words = vec![];
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let (key, inline) = match a.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v.to_string())),
            _ => (a.as_str(), None),
        };
        let mut value = || inline.clone().or_else(|| it.next().cloned()).unwrap_or_else(|| die(HOST_USAGE));
        match key {
            "-h" | "--help" => return println!("{HOST_USAGE}"),
            "--name" => name = value(),
            "--tunnel" => tunnel = value(),
            "--hostname" => hostname = Some(value()),
            "--port" => port = value().parse().unwrap_or_else(|_| die("--port takes a number")),
            "--token" => token = Some(value()),
            "--no-auth" => no_auth = true,
            "--oauth" => oauth = true,
            "--allow-machine" => allow_machines.push(value()),
            "--worker" => worker = true,
            "-a" | "--agent" => agent = value(),
            "--reset" => reset = true,
            o if o.starts_with('-') => die(format!("ra host: unknown option {o}\n{HOST_USAGE}")),
            _ => words.push(a.clone()),
        }
    }
    if words.len() > 1 {
        die(HOST_USAGE);
    }
    let cwd = match words.first() {
        Some(dir) => or_die(remote::resolve_dir("local", dir)),
        None => String::new(),
    };
    let tunnel = match tunnel.as_str() {
        "quick" => Tunnel::Quick,
        "none" => Tunnel::None,
        tname => Tunnel::Named {
            name: tname.to_string(),
            hostname: hostname.unwrap_or_else(|| die(format!(
                "a named tunnel needs --hostname (cloudflared tunnel route dns {tname} <hostname>)"))),
        },
    };
    let token = if no_auth {
        eprintln!("ra host: --no-auth: anyone who has the URL can run commands here.");
        None
    } else {
        Some(token
            .or_else(|| std::env::var("RA_HOST_TOKEN").ok().filter(|s| !s.trim().is_empty()))
            .unwrap_or_else(|| serve::random_token(24)))
    };
    let passcode = std::env::var("RA_SERVE_PASSCODE").ok().filter(|p| !p.trim().is_empty())
        .unwrap_or_else(serve::new_passcode);
    or_die(host::run(host::Options {
        name, cwd, port, tunnel, token, oauth, passcode, allow_machines, worker, agent, reset,
    }));
}

const ADD_USAGE: &str = "usage: ra add [<name>] <uri> [--no-check]\n       ra add <name> --via \"<command>\" [--no-check]";

fn cmd_add(args: &[String]) {
    let mut via: Option<String> = None;
    let mut check = true;
    let mut words: Vec<String> = vec![];
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let (key, inline) = match a.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v.to_string())),
            _ => (a.as_str(), None),
        };
        let mut value = || inline.clone().or_else(|| it.next().cloned()).unwrap_or_else(|| die(ADD_USAGE));
        match key {
            "-h" | "--help" => return println!("{ADD_USAGE}"),
            "--via" => via = Some(value()),
            "--no-check" => check = false,
            o if o.starts_with('-') => die(format!("ra add: unknown option {o}\n{ADD_USAGE}")),
            _ => words.push(a.clone()),
        }
    }
    let (name, spec) = if let Some(cmd_str) = via {
        if words.len() != 1 {
            die(ADD_USAGE);
        }
        let command = machines::split_cmd(&cmd_str);
        if command.is_empty() {
            die("--via command is empty");
        }
        (words[0].clone(), machines::Spec::Via { command })
    } else {
        match words.as_slice() {
            [uri] => {
                let (suggested, spec) = or_die(machines::parse_uri(uri));
                let name = suggested.unwrap_or_else(|| die("could not infer a machine name; pass: ra add <name> <uri>"));
                (name, spec)
            }
            [name, uri] => {
                let (_, spec) = or_die(machines::parse_uri(uri));
                (name.clone(), spec)
            }
            _ => die(ADD_USAGE),
        }
    };
    if name == "local" || name == "-" || name.is_empty() {
        die(format!("invalid machine name {name:?}"));
    }
    if check && !matches!(spec, machines::Spec::Hc { .. }) {
        let tr = or_die(transport::from_spec(&spec));
        or_die(tr.call("ping", json!({}), 10).map(|_| ()));
    }
    or_die(machines::upsert(machines::Entry { name: name.clone(), spec: spec.clone() }).map_err(|e| e.to_string()));
    println!("added {name} ({}: {})", spec.kind(), spec.summary());
}

fn cmd_hosts(as_json: bool) {
    let entries = machines::load();
    if as_json {
        let list: Vec<Value> = entries.iter().map(|e| json!({
            "name": e.name,
            "kind": e.spec.kind(),
            "target": e.spec.summary(),
        })).collect();
        return println!("{}", Value::Array(list));
    }
    for e in entries {
        println!("{}\t{}\t{}", e.name, e.spec.kind(), e.spec.summary());
    }
}

fn cmd_rm_host(args: &[String]) {
    if args.len() != 1 {
        die("usage: ra rm-host <name>");
    }
    let removed = or_die(machines::remove(&args[0]).map_err(|e| e.to_string()));
    if !removed {
        die(format!("no saved host {:?}; see `ra hosts`", args[0]));
    }
    println!("removed host {}", args[0]);
}

/// The project whose local folder holds `dir`, from its marker.
fn project_of(dir: &Path) -> Option<project::Marker> {
    dir.ancestors().find_map(project::read_marker)
}

fn ensure_hc_for(machine: &str) {
    if transport::needs_hc(machine) {
        ensure_hc();
    }
}

fn check_machine(machine: &str) {
    if !transport::needs_hc(machine) {
        return;
    }
    ensure_hc();
    let hc_name = machine.strip_prefix("hc://").unwrap_or(machine);
    let found = or_die(hc::machines());
    match found.iter().find(|m| m.name == hc_name) {
        None => {
            let names: Vec<&str> = found.iter().map(|m| m.name.as_str()).collect();
            die(format!("no machine {machine:?}; hc knows: {}",
                        if names.is_empty() { "none".into() } else { names.join(", ") }))
        }
        Some(m) if !m.connected() => die(format!("{machine} is {}: {}", m.state, m.why)),
        Some(_) => {}
    }
}

/// Make the local folder, and say what could not be copied.
fn prepare(machine: &str, cwd: &str, agent: &str) -> PathBuf {
    let (shadow, warnings) = or_die(sync::prepare(machine, cwd, agent));
    for w in warnings {
        eprintln!("ra: {w}");
    }
    shadow
}

/// The agent a project was last started with.
fn last_agent(machine: &str, cwd: &str) -> Option<String> {
    project::load_recent().into_iter().find(|r| r.machine == machine && r.cwd == cwd).map(|r| r.agent)
}

fn default_agent() -> Option<String> {
    std::env::var("RA_AGENT").ok().filter(|a| agents::known(a))
}

/// Replace this process with the agent (on Windows: run it and pass its exit code on).
fn run_agent(cmd: &[String], dir: &Path) -> ! {
    let program = agents::which(&cmd[0]).unwrap_or_else(|| PathBuf::from(&cmd[0]));
    let mut command = Command::new(program);
    command.args(&cmd[1..]).current_dir(dir);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        die(format!("cannot run {}: {}", cmd[0], command.exec()));
    }
    #[cfg(not(unix))]
    match command.status() {
        Ok(status) => exit(status.code().unwrap_or(1)),
        Err(e) => die(format!("cannot run {}: {e}", cmd[0])),
    }
}

const ACP_USAGE: &str = "usage: ra acp [-a agent] [--brain <machine|uri>] [--account <id>] [<hand> [<dir>]] [-- <extra>]";

fn cmd_acp(args: &[String]) -> ! {
    let mut args = args.to_vec();
    let extra = match args.iter().position(|a| a == "--") {
        Some(i) => {
            let ex = args.split_off(i + 1);
            args.pop();
            ex
        }
        None => vec![],
    };
    let (mut agent, mut brain, mut account_id) = (None, None, None);
    let mut words: Vec<String> = vec![];
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => { println!("{ACP_USAGE}"); exit(0); }
            "-a" | "--agent" => agent = Some(it.next().unwrap_or_else(|| die(ACP_USAGE))),
            "--brain" => brain = Some(it.next().unwrap_or_else(|| die(ACP_USAGE))),
            "--account" => account_id = Some(it.next().unwrap_or_else(|| die(ACP_USAGE))),
            _ if a.starts_with("--agent=") => agent = Some(a["--agent=".len()..].into()),
            _ if a.starts_with("--brain=") => brain = Some(a["--brain=".len()..].into()),
            _ if a.starts_with("--account=") => account_id = Some(a["--account=".len()..].into()),
            _ if a.starts_with('-') => die(format!("ra acp: unknown option {a}\n{ACP_USAGE}")),
            _ => words.push(a),
        }
    }
    if words.len() > 2 {
        die(ACP_USAGE);
    }
    let chosen_agent = agent.or_else(default_agent).unwrap_or_else(|| "claude".into());
    if !agents::known(&chosen_agent) {
        die(format!("no agent {chosen_agent:?}; choose from {}", agents::ALL.join(", ")));
    }
    let hand = words.first().cloned().unwrap_or_else(|| "local".into());
    let dir = words.get(1).cloned().unwrap_or_else(|| {
        if hand == "local" {
            std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_else(|_| "~".into())
        } else {
            "~".into()
        }
    });
    check_machine(&hand);
    let hand_cwd = or_die(remote::resolve_dir(&hand, &dir));

    if let Some(brain_target) = brain {
        let texts: Vec<Option<String>> = transport::one_shot(&hand)
            .and_then(|t| t.call("sync_pack", json!({ "cwd": hand_cwd }), 30))
            .ok()
            .and_then(|p| p.get("instructions").and_then(Value::as_array).cloned())
            .map(|arr| arr.into_iter().map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        let context_md = sync::context_md(&hand, &hand_cwd, &texts);
        let launch = RemoteBrainLaunch {
            brain: brain_target,
            hand,
            hand_cwd,
            agent: chosen_agent,
            mode: "acp".into(),
            session: "new".into(),
            task: None,
            extra,
            account_id,
            cols: 120,
            rows: 40,
            context_md,
        };
        let code = or_die(acp::serve_remote_brain(launch, Arc::new(Router::new())));
        exit(code);
    }

    let shadow = prepare(&hand, &hand_cwd, &chosen_agent);
    let code = or_die(acp::serve_local(&chosen_agent, &hand, &hand_cwd, &shadow, &extra));
    exit(code);
}

fn main() {
    let mut argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.first().map(String::as_str) == Some("mcp") {
        return cmd_mcp(&argv[1..]);
    }
    if argv.first().map(String::as_str) == Some("acp") {
        cmd_acp(&argv[1..]);
    }
    if argv.first().map(String::as_str) == Some("exec") {
        cmd_exec(&argv[1..]);
    }
    if argv.first().map(String::as_str) == Some("node") {
        if argv.len() == 1 || argv.get(1).map(String::as_str) == Some("--stdio") {
            return wire::serve_stdio();
        }
        die("usage: ra node [--stdio]");
    }
    if argv.first().map(String::as_str) == Some("serve") {
        return cmd_serve(&argv[1..]);
    }
    if argv.first().map(String::as_str) == Some("host") {
        return cmd_host(&argv[1..]);
    }
    if argv.first().map(String::as_str) == Some("add") {
        return cmd_add(&argv[1..]);
    }
    let extra = match argv.iter().position(|a| a == "--") {
        Some(i) => {
            let extra = argv.split_off(i + 1);
            argv.pop();
            extra
        }
        None => vec![],
    };
    let (mut agent, mut brain, mut account_id, mut stdio_mode) = (None, None, None, false);
    let (mut cont, mut resume, mut dry, mut as_json) = (false, false, false, false);
    let mut args: Vec<String> = vec![];
    let mut it = argv.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => return println!("{HELP}"),
            "-V" | "--version" => return println!("ra {VERSION}"),
            "-a" | "--agent" => agent = Some(it.next().unwrap_or_else(|| die(USAGE))),
            "--brain" => brain = Some(it.next().unwrap_or_else(|| die(USAGE))),
            "--account" => account_id = Some(it.next().unwrap_or_else(|| die(USAGE))),
            "--stdio" => stdio_mode = true,
            "-c" | "--continue" => cont = true,
            "-r" | "--resume" => resume = true,
            "-n" | "--dry-run" => dry = true,
            "--json" => as_json = true,
            _ if a.starts_with("--agent=") => agent = Some(a["--agent=".len()..].to_string()),
            _ if a.starts_with("--brain=") => brain = Some(a["--brain=".len()..].to_string()),
            _ if a.starts_with("--account=") => account_id = Some(a["--account=".len()..].to_string()),
            _ if a.starts_with('-') && a != "-" => die(format!("unknown option {a}\n{USAGE}")),
            _ => args.push(a),
        }
    }
    if let Some(a) = &agent {
        if !agents::known(a) {
            die(format!("no agent {a:?}; choose from {}", agents::ALL.join(", ")));
        }
    }
    if cont && resume {
        die("-c and -r do not go together");
    }
    let flag_session = if resume { Some(Session::Resume) } else if cont { Some(Session::Continue) } else { None };

    match args.first().map(String::as_str) {
        Some("ls") => return cmd_ls(as_json),
        Some("hosts") => return cmd_hosts(as_json),
        Some("rm-host") => return cmd_rm_host(&args[1..]),
        Some("rm") => return cmd_rm(&args[1..]),
        Some("doctor") => cmd_doctor(),
        Some("dirs") => {
            if args.len() < 2 || args.len() > 3 {
                die("usage: ra dirs <machine> [dir]");
            }
            ensure_hc_for(&args[1]);
            return println!("{}", remote::list_dirs(&args[1], args.get(2).map(String::as_str).unwrap_or("~")));
        }
        Some("check") => {
            if args.len() != 3 {
                die("usage: ra check [-a agent] <machine> <dir>");
            }
            ensure_hc_for(&args[1]);
            let shadow = project::shadow_dir(&args[1], &or_die(remote::resolve_dir(&args[1], &args[2])));
            println!("{}", shadow.display());
            let agent = agent.or_else(default_agent).unwrap_or_else(|| "claude".into());
            exit(if agents::trusted(&agent, &shadow) { 0 } else { 1 });
        }
        Some("init") => {
            if args.len() != 3 {
                die("usage: ra init [-a agent] <machine> <dir>");
            }
            check_machine(&args[1]);
            let cwd = or_die(remote::resolve_dir(&args[1], &args[2]));
            let agent = agent.or_else(|| last_agent(&args[1], &cwd)).or_else(default_agent)
                .unwrap_or_else(|| "claude".into());
            let shadow = prepare(&args[1], &cwd, &agent);
            or_die(project::save_recent(&args[1], &cwd, &agent).map_err(|e| e.to_string()));
            return println!("{}", shadow.display());
        }
        Some("sync") => {
            let (machine, cwd, known) = match args.len() {
                1 => {
                    let here = std::env::current_dir().unwrap_or_default();
                    let m = project_of(&here).unwrap_or_else(|| die(
                        "this folder is not a remote project's local folder; give: ra sync <machine> <dir>"));
                    ensure_hc_for(&m.machine);
                    (m.machine, m.cwd, Some(m.agent).filter(|a| !a.is_empty()))
                }
                3 => {
                    ensure_hc_for(&args[1]);
                    (args[1].clone(), or_die(remote::resolve_dir(&args[1], &args[2])), None)
                }
                _ => die("usage: ra sync [<machine> <dir>]"),
            };
            let agent = agent.or(known).or_else(|| last_agent(&machine, &cwd)).or_else(default_agent)
                .unwrap_or_else(|| "claude".into());
            let shadow = prepare(&machine, &cwd, &agent);
            return println!("{}", shadow.display());
        }
        _ => {}
    }

    if let Some(brain_target) = brain {
        let hand = args.first().cloned().unwrap_or_else(|| "local".into());
        let dir = args.get(1).cloned().unwrap_or_else(|| {
            if hand == "local" {
                std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_else(|_| "~".into())
            } else {
                "~".into()
            }
        });
        let task = args.get(2).cloned();
        check_machine(&hand);
        let hand_cwd = or_die(remote::resolve_dir(&hand, &dir));
        let chosen_agent = agent.or_else(default_agent).unwrap_or_else(|| "claude".into());
        let session_str = match flag_session.unwrap_or(Session::New) {
            Session::New => "new",
            Session::Continue => "continue",
            Session::Resume => "resume",
        };
        let is_tty = !stdio_mode && terminal();
        let mode = if is_tty { "tui" } else { "stdio" };
        let (cols, rows) = if is_tty { crossterm::terminal::size().unwrap_or((120, 40)) } else { (120, 40) };

        // Read project instructions from Hand to inject into Brain's isolated workspace.
        let texts: Vec<Option<String>> = transport::one_shot(&hand)
            .and_then(|t| t.call("sync_pack", json!({ "cwd": hand_cwd }), 30))
            .ok()
            .and_then(|p| p.get("instructions").and_then(Value::as_array).cloned())
            .map(|arr| arr.into_iter().map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        let context_md = sync::context_md(&hand, &hand_cwd, &texts);

        let (in_tx, in_rx) = mpsc::channel::<ClientInput>();
        let tx_read = in_tx.clone();
        std::thread::spawn(move || {
            let mut stdin = std::io::stdin();
            let mut buf = [0u8; 4096];
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) => {
                        let _ = tx_read.send(ClientInput::Eof);
                        break;
                    }
                    Ok(n) => {
                        if tx_read.send(ClientInput::Data(buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        if is_tty {
            let tx_sz = in_tx.clone();
            std::thread::spawn(move || {
                let mut last = (cols, rows);
                loop {
                    std::thread::sleep(Duration::from_millis(250));
                    if let Ok(cur) = crossterm::terminal::size() {
                        if cur != last {
                            last = cur;
                            if tx_sz.send(ClientInput::Resize(cur.0, cur.1)).is_err() {
                                break;
                            }
                        }
                    }
                }
            });
            let _ = crossterm::terminal::enable_raw_mode();
        }
        let launch = RemoteBrainLaunch {
            brain: brain_target,
            hand,
            hand_cwd,
            agent: chosen_agent,
            mode: mode.into(),
            session: session_str.into(),
            task,
            extra,
            account_id,
            cols,
            rows,
            context_md,
        };
        let res = brain::run_remote_session(launch, Arc::new(Router::new()), in_rx, std::io::stdout());
        if is_tty {
            let _ = crossterm::terminal::disable_raw_mode();
        }
        match res {
            Ok((code, _usage)) => exit(code),
            Err(e) => die(e),
        }
    }

    let default = default_agent();
    let first = agent.clone().or_else(|| default.clone()).unwrap_or_else(|| "claude".into());
    let fixed = agent.is_some(); // otherwise a recent project keeps its own agent
    let no_terminal = "no terminal to choose in; give a machine and a folder: ra <machine> <dir>";
    let pick = |machine: Option<&str>| -> picker::Picked {
        match or_die(picker::pick(&first, fixed, machine, flag_session.is_none())) {
            Some(picked) => picked,
            None => exit(130),
        }
    };
    let (machine, dir, task, picked) = match args.first().map(String::as_str) {
        None => {
            if !terminal() {
                die(no_terminal);
            }
            let p = pick(None);
            (p.machine.clone(), Some(p.cwd.clone()), None, Some(p))
        }
        Some("-") => {
            let recent = project::load_recent();
            let Some(r) = recent.first() else { die("no recent project") };
            (r.machine.clone(), Some(r.cwd.clone()), args.get(1).cloned(), None)
        }
        Some(machine) => {
            if args.len() > 3 {
                die("too many arguments; quote the task, and put the agent's options after --");
            }
            (machine.to_string(), args.get(1).cloned(), args.get(2).cloned(), None)
        }
    };
    check_machine(&machine);
    let default_dir = machines::get(&machine).and_then(|e| match e.spec {
        machines::Spec::Host { cwd, .. } => cwd,
        _ => None,
    }).unwrap_or_else(|| "~".to_string());
    // `ra <machine>`: browse, or its default dir / home when there is no terminal.
    let (machine, dir, picked) = match dir {
        Some(dir) => (machine, dir, picked),
        None if terminal() => {
            let p = pick(Some(&machine));
            (p.machine.clone(), p.cwd.clone(), Some(p))
        }
        None => (machine, default_dir, None),
    };
    let cwd = or_die(remote::resolve_dir(&machine, &dir));
    let agent = agent.or_else(|| picked.as_ref().map(|p| p.agent.clone()))
        .or_else(|| last_agent(&machine, &cwd)).or(default).unwrap_or_else(|| "claude".into());
    let session = flag_session.or(picked.and_then(|p| p.session)).unwrap_or(Session::New);
    if agents::which(&agents::binary(&agent)).is_none() {
        let found = agents::installed();
        die(format!("`{}` is not installed; installed agents: {}", agents::binary(&agent),
                    if found.is_empty() { "none".into() } else { found.join(", ") }));
    }
    let shadow = project::shadow_dir(&machine, &cwd);
    let cmd = or_die(agents::command(&agent, &machine, &cwd, &shadow, task.as_deref(), &extra, session));
    if dry {
        return println!("cd {} && {}", sh_quote(&shadow.display().to_string()), sh_join(&cmd));
    }
    prepare(&machine, &cwd, &agent);
    or_die(project::save_recent(&machine, &cwd, &agent).map_err(|e| e.to_string()));
    eprintln!("ra: {agent} on {machine}:{cwd}");
    run_agent(&cmd, &shadow)
}
