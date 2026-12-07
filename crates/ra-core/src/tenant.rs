//! Multi-tenant brain host state: per-user auth & quotas, isolated per-user
//! runtime directories, multi-credential account pool (OAuth profiles + API keys
//! across claude / codex / pi / opencode / agy), and append-only usage ledger.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::project::{data_home, now, write_file};
use crate::serve::{random_token, same};

pub fn host_dir() -> PathBuf {
    data_home().join("host")
}

pub fn hash_token(token: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()))
}

fn chmod_private(path: &Path, is_dir: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if is_dir { 0o700 } else { 0o600 };
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    let _ = (path, is_dir);
}

fn safe_id(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 64 || !s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) || s.starts_with('.') {
        return Err(format!("invalid id {raw:?} (use a-z, 0-9, -, _, .)"));
    }
    Ok(s.to_string())
}

// ---------------------------------------------------------------------- Users

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Admin,
    Member,
}

impl Role {
    pub fn as_str(&self) -> &'static str {
        match self {
            Role::Admin => "admin",
            Role::Member => "member",
        }
    }

    pub fn from_str(s: &str) -> Self {
        if s.eq_ignore_ascii_case("admin") { Role::Admin } else { Role::Member }
    }
}

#[derive(Clone, Debug)]
pub struct User {
    pub id: String,
    pub role: Role,
    pub token_hash: String,
    pub enabled: bool,
    /// Whether this user may invoke direct Host `exec`/`file_*` RPCs on the VPS.
    /// Defaults to `true` for admins and `false` for members (members only run
    /// Brain sessions whose tools execute back on their own Hand).
    pub allow_host_exec: bool,
    /// Empty means all installed agents are allowed.
    pub allowed_agents: Vec<String>,
    pub max_concurrent: u32,
    pub daily_limit_usd: Option<f64>,
    pub monthly_limit_usd: Option<f64>,
    pub daily_limit_tokens: Option<u64>,
    pub created_at: u64,
}

impl User {
    pub fn owner(token: Option<&str>) -> Self {
        Self {
            id: "owner".into(),
            role: Role::Admin,
            token_hash: token.map(hash_token).unwrap_or_default(),
            enabled: true,
            allow_host_exec: true,
            allowed_agents: vec![],
            max_concurrent: 32,
            daily_limit_usd: None,
            monthly_limit_usd: None,
            daily_limit_tokens: None,
            created_at: 0,
        }
    }

    pub fn is_admin(&self) -> bool {
        self.role == Role::Admin
    }

    /// Safe public representation (never includes token hash).
    pub fn to_public_json(&self) -> Value {
        json!({
            "id": self.id,
            "role": self.role.as_str(),
            "enabled": self.enabled,
            "allow_host_exec": self.allow_host_exec,
            "allowed_agents": self.allowed_agents,
            "max_concurrent": self.max_concurrent,
            "daily_limit_usd": self.daily_limit_usd,
            "monthly_limit_usd": self.monthly_limit_usd,
            "daily_limit_tokens": self.daily_limit_tokens,
            "created_at": self.created_at,
        })
    }

    fn to_store_json(&self) -> Value {
        let mut v = self.to_public_json();
        v["token_hash"] = json!(self.token_hash);
        v
    }

    fn from_json(v: &Value) -> Option<Self> {
        let id = v.get("id")?.as_str()?.to_string();
        let role = Role::from_str(v.get("role").and_then(Value::as_str).unwrap_or("member"));
        let token_hash = v.get("token_hash")?.as_str()?.to_string();
        let enabled = v.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let allow_host_exec = v.get("allow_host_exec").and_then(Value::as_bool)
            .unwrap_or(role == Role::Admin);
        let allowed_agents = v.get("allowed_agents").and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        let max_concurrent = v.get("max_concurrent").and_then(Value::as_u64).unwrap_or(4) as u32;
        let daily_limit_usd = v.get("daily_limit_usd").and_then(Value::as_f64);
        let monthly_limit_usd = v.get("monthly_limit_usd").and_then(Value::as_f64);
        let daily_limit_tokens = v.get("daily_limit_tokens").and_then(Value::as_u64);
        let created_at = v.get("created_at").and_then(Value::as_u64).unwrap_or(0);
        Some(Self {
            id, role, token_hash, enabled, allow_host_exec, allowed_agents,
            max_concurrent, daily_limit_usd, monthly_limit_usd, daily_limit_tokens, created_at,
        })
    }
}

pub fn users_path() -> PathBuf {
    host_dir().join("users.json")
}

pub fn load_users() -> Vec<User> {
    let Ok(text) = std::fs::read_to_string(users_path()) else { return vec![] };
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&text) else { return vec![] };
    items.iter().filter_map(User::from_json).collect()
}

pub fn save_users(users: &[User]) -> Result<(), String> {
    let list: Vec<Value> = users.iter().map(User::to_store_json).collect();
    let path = users_path();
    let tmp = path.with_extension("json.tmp");
    write_file(&tmp, &serde_json::to_string_pretty(&list).unwrap()).map_err(|e| e.to_string())?;
    chmod_private(&tmp, false);
    std::fs::rename(tmp, path).map_err(|e| e.to_string())
}

pub struct NewUserOpts {
    pub id: String,
    pub role: Role,
    pub allow_host_exec: Option<bool>,
    pub allowed_agents: Vec<String>,
    pub max_concurrent: u32,
    pub daily_limit_usd: Option<f64>,
    pub monthly_limit_usd: Option<f64>,
    pub daily_limit_tokens: Option<u64>,
}

/// Create a new user and return `(User, plaintext_token)`.
pub fn create_user(opts: NewUserOpts) -> Result<(User, String), String> {
    let id = safe_id(&opts.id)?;
    if id == "owner" {
        return Err("user id \"owner\" is reserved".into());
    }
    let mut users = load_users();
    if users.iter().any(|u| u.id == id) {
        return Err(format!("user {id:?} already exists"));
    }
    let prefix = if opts.role == Role::Admin { "adm_" } else { "usr_" };
    let token = format!("{prefix}{}", random_token(24));
    let user = User {
        id: id.clone(),
        role: opts.role,
        token_hash: hash_token(&token),
        enabled: true,
        allow_host_exec: opts.allow_host_exec.unwrap_or(opts.role == Role::Admin),
        allowed_agents: opts.allowed_agents,
        max_concurrent: opts.max_concurrent.max(1),
        daily_limit_usd: opts.daily_limit_usd,
        monthly_limit_usd: opts.monthly_limit_usd,
        daily_limit_tokens: opts.daily_limit_tokens,
        created_at: now(),
    };
    users.push(user.clone());
    users.sort_by(|a, b| a.id.cmp(&b.id));
    save_users(&users)?;
    // Prepare isolated directory immediately.
    let udir = user_root(&id);
    let _ = std::fs::create_dir_all(&udir);
    chmod_private(&udir, true);
    Ok((user, token))
}

pub fn rotate_user_token(id: &str) -> Result<String, String> {
    let mut users = load_users();
    let user = users.iter_mut().find(|u| u.id == id)
        .ok_or_else(|| format!("no user {id:?}"))?;
    let prefix = if user.role == Role::Admin { "adm_" } else { "usr_" };
    let token = format!("{prefix}{}", random_token(24));
    user.token_hash = hash_token(&token);
    save_users(&users)?;
    Ok(token)
}

pub fn update_user(id: &str, patch: &Value) -> Result<User, String> {
    let mut users = load_users();
    let user = users.iter_mut().find(|u| u.id == id)
        .ok_or_else(|| format!("no user {id:?}"))?;
    if let Some(v) = patch.get("enabled").and_then(Value::as_bool) { user.enabled = v; }
    if let Some(v) = patch.get("role").and_then(Value::as_str) { user.role = Role::from_str(v); }
    if let Some(v) = patch.get("allow_host_exec").and_then(Value::as_bool) { user.allow_host_exec = v; }
    if let Some(v) = patch.get("max_concurrent").and_then(Value::as_u64) { user.max_concurrent = (v as u32).max(1); }
    if let Some(v) = patch.get("daily_limit_usd") { user.daily_limit_usd = v.as_f64(); }
    if let Some(v) = patch.get("monthly_limit_usd") { user.monthly_limit_usd = v.as_f64(); }
    if let Some(v) = patch.get("daily_limit_tokens") { user.daily_limit_tokens = v.as_u64(); }
    if let Some(arr) = patch.get("allowed_agents").and_then(Value::as_array) {
        user.allowed_agents = arr.iter().filter_map(Value::as_str).map(str::to_string).collect();
    }
    let updated = user.clone();
    save_users(&users)?;
    Ok(updated)
}

pub fn delete_user(id: &str) -> Result<bool, String> {
    let users = load_users();
    let before = users.len();
    let keep: Vec<User> = users.into_iter().filter(|u| u.id != id).collect();
    if keep.len() == before {
        return Ok(false);
    }
    save_users(&keep)?;
    Ok(true)
}

/// Authenticate a Bearer token against `users.json` and an optional bootstrap host token.
pub fn authenticate(token: Option<&str>, bootstrap_token: Option<&str>) -> Option<User> {
    let users = load_users();
    if bootstrap_token.is_none() && users.is_empty() {
        // `--no-auth` single-user mode.
        return Some(User::owner(None));
    }
    let tok = token.filter(|t| !t.is_empty())?;
    if let Some(expected) = bootstrap_token {
        if same(tok, expected) {
            return Some(User::owner(Some(expected)));
        }
    }
    let h = hash_token(tok);
    users.into_iter().find(|u| u.enabled && same(&u.token_hash, &h))
}

/// Isolated root directory for a user on the Brain host.
pub fn user_root(user_id: &str) -> PathBuf {
    host_dir().join("users").join(user_id)
}

/// Isolated per-user workspace directory for a Hand project.
pub fn user_workspace(user_id: &str, hand: &str, hand_cwd: &str) -> PathBuf {
    let hash = fnv1a(&format!("{hand}:{hand_cwd}"));
    let leaf = hand_cwd.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\']).next().unwrap_or("ws");
    let safe_leaf: String = leaf.chars()
        .map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '-' })
        .collect();
    let safe_leaf = safe_leaf.trim_matches('-');
    let safe_leaf = if safe_leaf.is_empty() { "ws" } else { safe_leaf };
    user_root(user_id).join("ws").join(format!("{safe_leaf}-{:08x}", hash & 0xffff_ffff))
}

fn fnv1a(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
}

// --------------------------------------------------------------- Account Pool

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialKind {
    OAuthProfile,
    ApiKey,
}

impl CredentialKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            CredentialKind::OAuthProfile => "oauth",
            CredentialKind::ApiKey => "api_key",
        }
    }

    pub fn from_str(s: &str) -> Self {
        if s.eq_ignore_ascii_case("api_key") || s.eq_ignore_ascii_case("apikey") {
            CredentialKind::ApiKey
        } else {
            CredentialKind::OAuthProfile
        }
    }
}

#[derive(Clone, Debug)]
pub struct Account {
    pub id: String,
    /// `"claude"`, `"codex"`, `"pi"`, `"opencode"`, `"agy"`, or `"*"`
    pub agent: String,
    pub kind: CredentialKind,
    /// Environment variables injected for this account (API keys, base URLs, etc.).
    pub env: HashMap<String, String>,
    pub enabled: bool,
    pub cooldown_until: u64,
    pub weight: u32,
    pub created_at: u64,
}

impl Account {
    /// Safe public JSON (masks secret env values).
    pub fn to_public_json(&self) -> Value {
        let keys: Vec<&str> = self.env.keys().map(String::as_str).collect();
        let profile_dir = account_dir(&self.id);
        let has_creds = match self.kind {
            CredentialKind::ApiKey => !self.env.is_empty(),
            CredentialKind::OAuthProfile => cred_rel_paths(&self.agent)
                .iter().any(|rel| profile_dir.join(rel).is_file()),
        };
        json!({
            "id": self.id,
            "agent": self.agent,
            "kind": self.kind.as_str(),
            "env_keys": keys,
            "has_credentials": has_creds,
            "enabled": self.enabled,
            "cooldown_until": self.cooldown_until,
            "weight": self.weight,
            "created_at": self.created_at,
        })
    }

    fn to_store_json(&self) -> Value {
        json!({
            "id": self.id,
            "agent": self.agent,
            "kind": self.kind.as_str(),
            "env": self.env,
            "enabled": self.enabled,
            "cooldown_until": self.cooldown_until,
            "weight": self.weight,
            "created_at": self.created_at,
        })
    }

    fn from_json(v: &Value) -> Option<Self> {
        let id = v.get("id")?.as_str()?.to_string();
        let agent = v.get("agent")?.as_str()?.to_string();
        let kind = CredentialKind::from_str(v.get("kind").and_then(Value::as_str).unwrap_or("oauth"));
        let env = v.get("env").and_then(Value::as_object).map(|m| {
            m.iter().filter_map(|(k, val)| Some((k.clone(), val.as_str()?.to_string()))).collect()
        }).unwrap_or_default();
        let enabled = v.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let cooldown_until = v.get("cooldown_until").and_then(Value::as_u64).unwrap_or(0);
        let weight = v.get("weight").and_then(Value::as_u64).unwrap_or(1).max(1) as u32;
        let created_at = v.get("created_at").and_then(Value::as_u64).unwrap_or(0);
        Some(Self { id, agent, kind, env, enabled, cooldown_until, weight, created_at })
    }
}

pub fn accounts_path() -> PathBuf {
    host_dir().join("accounts.json")
}

pub fn account_dir(account_id: &str) -> PathBuf {
    host_dir().join("accounts").join(account_id)
}

pub fn load_accounts() -> Vec<Account> {
    let Ok(text) = std::fs::read_to_string(accounts_path()) else { return vec![] };
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&text) else { return vec![] };
    items.iter().filter_map(Account::from_json).collect()
}

pub fn save_accounts(accounts: &[Account]) -> Result<(), String> {
    let list: Vec<Value> = accounts.iter().map(Account::to_store_json).collect();
    let path = accounts_path();
    let tmp = path.with_extension("json.tmp");
    write_file(&tmp, &serde_json::to_string_pretty(&list).unwrap()).map_err(|e| e.to_string())?;
    chmod_private(&tmp, false);
    std::fs::rename(tmp, path).map_err(|e| e.to_string())
}

pub fn add_account(id: &str, agent: &str, kind: CredentialKind, env: HashMap<String, String>, weight: u32) -> Result<Account, String> {
    let id = safe_id(id)?;
    let mut accounts = load_accounts();
    accounts.retain(|a| a.id != id);
    let acct = Account {
        id: id.clone(),
        agent: agent.to_string(),
        kind,
        env,
        enabled: true,
        cooldown_until: 0,
        weight: weight.max(1),
        created_at: now(),
    };
    if kind == CredentialKind::OAuthProfile {
        let dir = account_dir(&id);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        chmod_private(&dir, true);
    }
    accounts.push(acct.clone());
    accounts.sort_by(|a, b| a.id.cmp(&b.id));
    save_accounts(&accounts)?;
    Ok(acct)
}

pub fn update_account(id: &str, patch: &Value) -> Result<Account, String> {
    let mut accounts = load_accounts();
    let acct = accounts.iter_mut().find(|a| a.id == id)
        .ok_or_else(|| format!("no account {id:?}"))?;
    if let Some(v) = patch.get("enabled").and_then(Value::as_bool) { acct.enabled = v; }
    if let Some(v) = patch.get("cooldown_until").and_then(Value::as_u64) { acct.cooldown_until = v; }
    if let Some(v) = patch.get("weight").and_then(Value::as_u64) { acct.weight = (v as u32).max(1); }
    if let Some(obj) = patch.get("env").and_then(Value::as_object) {
        for (k, val) in obj {
            match val.as_str() {
                Some(s) if !s.is_empty() => { acct.env.insert(k.clone(), s.to_string()); }
                _ => { acct.env.remove(k); }
            }
        }
    }
    let updated = acct.clone();
    save_accounts(&accounts)?;
    Ok(updated)
}

pub fn delete_account(id: &str) -> Result<bool, String> {
    let accounts = load_accounts();
    let before = accounts.len();
    let keep: Vec<Account> = accounts.into_iter().filter(|a| a.id != id).collect();
    if keep.len() == before {
        return Ok(false);
    }
    save_accounts(&keep)?;
    Ok(true)
}

/// Default API key env variable name for each agent.
pub fn default_api_key_var(agent: &str) -> &'static str {
    match agent {
        "claude" | "pi" => "ANTHROPIC_API_KEY",
        "codex" | "opencode" => "OPENAI_API_KEY",
        "agy" => "GEMINI_API_KEY",
        _ => "API_KEY",
    }
}

/// Relative credential file paths inside an OAuth profile directory for each agent.
fn cred_rel_paths(agent: &str) -> &'static [&'static str] {
    match agent {
        "claude" => &[".credentials.json"],
        "codex" => &["auth.json"],
        "pi" => &["auth.json"],
        "opencode" => &["data/opencode/auth.json"],
        "agy" => &[".gemini/oauth_creds.json", ".gemini/google_accounts.json"],
        _ => &["auth.json", ".credentials.json"],
    }
}

/// Environment variables pointing an agent at a profile directory (used both for
/// `ra host account login` and for per-user isolated runtime directories).
pub fn profile_env(agent: &str, dir: &Path, session_dir: Option<&Path>) -> HashMap<String, String> {
    let mut env = HashMap::new();
    let d = dir.to_string_lossy().into_owned();
    match agent {
        "claude" => {
            env.insert("CLAUDE_CONFIG_DIR".into(), d);
        }
        "codex" => {
            env.insert("CODEX_HOME".into(), d);
        }
        "pi" => {
            env.insert("PI_CODING_AGENT_DIR".into(), d);
            if let Some(sd) = session_dir {
                env.insert("PI_CODING_AGENT_SESSION_DIR".into(), sd.to_string_lossy().into_owned());
            }
        }
        "opencode" => {
            env.insert("XDG_CONFIG_HOME".into(), dir.join("config").to_string_lossy().into_owned());
            env.insert("XDG_DATA_HOME".into(), dir.join("data").to_string_lossy().into_owned());
            env.insert("XDG_STATE_HOME".into(), dir.join("state").to_string_lossy().into_owned());
        }
        "agy" => {
            env.insert("HOME".into(), d);
        }
        _ => {}
    }
    env
}

/// Command to run interactively for `ra host account login <agent> <id>`.
pub fn login_command(agent: &str, extra: &[String]) -> Result<Vec<String>, String> {
    let bin = crate::agents::binary(agent);
    let mut cmd = match agent {
        "claude" => vec![bin, "auth".into(), "login".into()],
        "codex" => vec![bin, "login".into()],
        "pi" => vec![bin, "auth".into(), "login".into()],
        "opencode" => vec![bin, "auth".into(), "login".into()],
        "agy" => vec![bin],
        other => return Err(format!("unknown agent {other:?}")),
    };
    cmd.extend_from_slice(extra);
    Ok(cmd)
}

/// Command to inspect login status for `ra host account status <id>`.
pub fn status_command(agent: &str) -> Option<Vec<String>> {
    let bin = crate::agents::binary(agent);
    Some(match agent {
        "claude" => vec![bin, "auth".into(), "status".into()],
        "codex" => vec![bin, "login".into(), "status".into()],
        "opencode" => vec![bin, "auth".into(), "list".into()],
        "agy" => vec![bin, "usage".into()],
        _ => return None,
    })
}

fn mtime_of(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).ok()?.modified().ok()
}

fn copy_cred_if_newer(src: &Path, dst: &Path) {
    if !src.is_file() {
        return;
    }
    let copy = match (mtime_of(src), mtime_of(dst)) {
        (Some(s), Some(d)) => s > d,
        (Some(_), None) => true,
        _ => !dst.exists(),
    };
    if !copy {
        return;
    }
    if let Some(parent) = dst.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if std::fs::copy(src, dst).is_ok() {
        chmod_private(dst, false);
    }
}

/// Prepare a user's isolated runtime directory and return the environment map
/// for launching `agent` with the assigned pool `account` (or host default when `None`).
pub struct PreparedRuntime {
    pub runtime_dir: PathBuf,
    pub session_dir: PathBuf,
    pub env: HashMap<String, String>,
    pub account_id: String,
    pub agent: String,
    pub sync_oauth_from: Option<PathBuf>,
}

impl PreparedRuntime {
    /// Sync back any refreshed OAuth credential files to the master account dir.
    pub fn sync_back(&self) {
        let Some(master) = &self.sync_oauth_from else { return };
        for rel in cred_rel_paths(&self.agent) {
            copy_cred_if_newer(&self.runtime_dir.join(rel), &master.join(rel));
        }
    }
}

pub fn prepare_runtime(user_id: &str, agent: &str, account: Option<&Account>) -> Result<PreparedRuntime, String> {
    let root = user_root(user_id);
    let runtime_dir = root.join("runtime").join(agent);
    let session_dir = root.join("sessions").join(agent);
    std::fs::create_dir_all(&runtime_dir).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&session_dir).map_err(|e| e.to_string())?;
    chmod_private(&root, true);
    chmod_private(&runtime_dir, true);

    if agent == "opencode" {
        for sub in ["config", "data/opencode", "state"] {
            let _ = std::fs::create_dir_all(runtime_dir.join(sub));
        }
    }

    let mut env = profile_env(agent, &runtime_dir, Some(&session_dir));
    let mut sync_oauth_from = None;
    let account_id = match account {
        Some(acct) => {
            if acct.kind == CredentialKind::OAuthProfile {
                let master = account_dir(&acct.id);
                for rel in cred_rel_paths(agent) {
                    copy_cred_if_newer(&master.join(rel), &runtime_dir.join(rel));
                }
                sync_oauth_from = Some(master);
            }
            for (k, v) in &acct.env {
                env.insert(k.clone(), v.clone());
            }
            acct.id.clone()
        }
        None => {
            // Single-user fallback: keep host's existing login environment untouched.
            env.clear();
            "host-default".into()
        }
    };

    Ok(PreparedRuntime {
        runtime_dir,
        session_dir,
        env,
        account_id,
        agent: agent.to_string(),
        sync_oauth_from,
    })
}

// ---------------------------------------------------------------- Usage Ledger

#[derive(Clone, Debug, Default)]
pub struct UsageRecord {
    pub ts: u64,
    pub session_id: String,
    pub user_id: String,
    pub account_id: String,
    pub agent: String,
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cost_usd: f64,
    pub duration_secs: u64,
    pub turns: u64,
}

impl UsageRecord {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens + self.output_tokens + self.cache_read_tokens + self.cache_write_tokens
    }

    pub fn to_json(&self) -> Value {
        json!({
            "ts": self.ts,
            "session_id": self.session_id,
            "user_id": self.user_id,
            "account_id": self.account_id,
            "agent": self.agent,
            "model": self.model,
            "input_tokens": self.input_tokens,
            "output_tokens": self.output_tokens,
            "cache_read_tokens": self.cache_read_tokens,
            "cache_write_tokens": self.cache_write_tokens,
            "cost_usd": self.cost_usd,
            "duration_secs": self.duration_secs,
            "turns": self.turns,
        })
    }

    pub fn from_json(v: &Value) -> Option<Self> {
        let u = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
        let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        Some(Self {
            ts: u("ts"),
            session_id: s("session_id"),
            user_id: s("user_id"),
            account_id: s("account_id"),
            agent: s("agent"),
            model: s("model"),
            input_tokens: u("input_tokens"),
            output_tokens: u("output_tokens"),
            cache_read_tokens: u("cache_read_tokens"),
            cache_write_tokens: u("cache_write_tokens"),
            cost_usd: v.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0),
            duration_secs: u("duration_secs"),
            turns: u("turns"),
        })
    }
}

pub fn usage_path() -> PathBuf {
    host_dir().join("usage.jsonl")
}

pub fn append_usage(rec: &UsageRecord) -> Result<(), String> {
    let path = usage_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut f = OpenOptions::new().create(true).append(true).open(&path).map_err(|e| e.to_string())?;
    chmod_private(&path, false);
    writeln!(f, "{}", rec.to_json()).map_err(|e| e.to_string())
}

pub fn load_usage(since_ts: u64) -> Vec<UsageRecord> {
    let Ok(text) = std::fs::read_to_string(usage_path()) else { return vec![] };
    text.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
        .filter_map(|v| UsageRecord::from_json(&v))
        .filter(|r| r.ts >= since_ts)
        .collect()
}

/// Rough fallback pricing ($ per 1M tokens) when a CLI transcript reports tokens without `costUSD`.
pub fn estimate_cost_usd(model: &str, input: u64, output: u64, cache_read: u64, cache_write: u64) -> f64 {
    let m = model.to_ascii_lowercase();
    let (in_p, out_p, cr_p, cw_p) = if m.contains("opus") {
        (15.0, 75.0, 1.5, 18.75)
    } else if m.contains("haiku") {
        (0.8, 4.0, 0.08, 1.0)
    } else if m.contains("sonnet") || m.contains("claude") {
        (3.0, 15.0, 0.3, 3.75)
    } else if m.contains("gpt-5") || m.contains("codex") || m.contains("o3") || m.contains("o4") {
        (2.5, 10.0, 0.625, 2.5)
    } else if m.contains("gemini") {
        (1.25, 10.0, 0.31, 1.25)
    } else {
        (3.0, 15.0, 0.3, 3.75)
    };
    (input as f64 * in_p + output as f64 * out_p + cache_read as f64 * cr_p + cache_write as f64 * cw_p) / 1_000_000.0
}

/// Scan JSONL session transcripts modified since `since` inside `dirs` to collect
/// real token & cost metrics written by Claude Code, Codex, or pi.
pub fn scan_transcript_usage(dirs: &[&Path], since: SystemTime) -> UsageRecord {
    let mut rec = UsageRecord::default();
    let mut files = Vec::new();
    for dir in dirs {
        collect_jsonl(dir, since, &mut files);
    }
    for file in files {
        let Ok(text) = std::fs::read_to_string(&file) else { continue };
        for line in text.lines() {
            let trimmed = line.trim();
            if !(trimmed.contains("input_tokens") || trimmed.contains("costUSD") || trimmed.contains("cost_usd")) {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(trimmed) else { continue };
            if let Some(m) = v.pointer("/message/model").or_else(|| v.get("model")).and_then(Value::as_str) {
                if !m.is_empty() {
                    rec.model = m.to_string();
                }
            }
            let usage = v.pointer("/message/usage")
                .or_else(|| v.pointer("/payload/info/last_token_usage"))
                .or_else(|| v.get("usage"));
            if let Some(u) = usage {
                let inp = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                let out = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                let cr = u.get("cache_read_input_tokens")
                    .or_else(|| u.get("cached_input_tokens"))
                    .and_then(Value::as_u64).unwrap_or(0);
                let cw = u.get("cache_creation_input_tokens").and_then(Value::as_u64).unwrap_or(0);
                if inp > 0 || out > 0 || cr > 0 || cw > 0 {
                    rec.input_tokens += inp;
                    rec.output_tokens += out;
                    rec.cache_read_tokens += cr;
                    rec.cache_write_tokens += cw;
                    rec.turns += 1;
                }
            }
            if let Some(c) = v.get("costUSD").or_else(|| v.get("cost_usd")).and_then(Value::as_f64) {
                rec.cost_usd += c;
            }
        }
    }
    if rec.cost_usd == 0.0 && rec.total_tokens() > 0 {
        rec.cost_usd = estimate_cost_usd(
            &rec.model, rec.input_tokens, rec.output_tokens, rec.cache_read_tokens, rec.cache_write_tokens,
        );
    }
    rec
}

fn collect_jsonl(dir: &Path, since: SystemTime, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_jsonl(&path, since, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            if mtime_of(&path).is_some_and(|m| m >= since) {
                out.push(path);
            }
        }
    }
}

/// Aggregate usage records by user, account, and agent.
pub fn summarize_usage(records: &[UsageRecord], filter_user: Option<&str>, filter_account: Option<&str>) -> Value {
    let filtered: Vec<&UsageRecord> = records.iter()
        .filter(|r| filter_user.is_none_or(|u| r.user_id == u))
        .filter(|r| filter_account.is_none_or(|a| r.account_id == a))
        .collect();

    #[derive(Default)]
    struct Bucket {
        sessions: u64,
        turns: u64,
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
        cost_usd: f64,
        duration_secs: u64,
    }
    impl Bucket {
        fn add(&mut self, r: &UsageRecord) {
            self.sessions += 1;
            self.turns += r.turns;
            self.input_tokens += r.input_tokens;
            self.output_tokens += r.output_tokens;
            self.cache_read_tokens += r.cache_read_tokens;
            self.cache_write_tokens += r.cache_write_tokens;
            self.cost_usd += r.cost_usd;
            self.duration_secs += r.duration_secs;
        }
        fn to_json(&self) -> Value {
            json!({
                "sessions": self.sessions,
                "turns": self.turns,
                "input_tokens": self.input_tokens,
                "output_tokens": self.output_tokens,
                "cache_read_tokens": self.cache_read_tokens,
                "cache_write_tokens": self.cache_write_tokens,
                "total_tokens": self.input_tokens + self.output_tokens + self.cache_read_tokens + self.cache_write_tokens,
                "cost_usd": (self.cost_usd * 10_000.0).round() / 10_000.0,
                "duration_secs": self.duration_secs,
            })
        }
    }

    let mut total = Bucket::default();
    let mut by_user: HashMap<String, Bucket> = HashMap::new();
    let mut by_account: HashMap<String, Bucket> = HashMap::new();
    let mut by_agent: HashMap<String, Bucket> = HashMap::new();

    for r in &filtered {
        total.add(r);
        by_user.entry(r.user_id.clone()).or_default().add(r);
        by_account.entry(r.account_id.clone()).or_default().add(r);
        by_agent.entry(r.agent.clone()).or_default().add(r);
    }

    let map_json = |m: HashMap<String, Bucket>| -> Value {
        let mut obj = serde_json::Map::new();
        let mut keys: Vec<String> = m.keys().cloned().collect();
        keys.sort();
        for k in keys {
            obj.insert(k.clone(), m[&k].to_json());
        }
        Value::Object(obj)
    };

    let recent: Vec<Value> = filtered.iter().rev().take(50).map(|r| r.to_json()).collect();
    json!({
        "total": total.to_json(),
        "by_user": map_json(by_user),
        "by_account": map_json(by_account),
        "by_agent": map_json(by_agent),
        "recent": recent,
    })
}

// --------------------------------------------------------------- Pool Tracker

/// Live scheduler & quota guard shared across all active sessions on `ra host`.
pub struct PoolTracker {
    active_by_user: Mutex<HashMap<String, u32>>,
    active_by_account: Mutex<HashMap<String, u32>>,
    rr: AtomicUsize,
}

impl Default for PoolTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl PoolTracker {
    pub fn new() -> Self {
        Self {
            active_by_user: Mutex::new(HashMap::new()),
            active_by_account: Mutex::new(HashMap::new()),
            rr: AtomicUsize::new(0),
        }
    }

    pub fn check_quota(&self, user: &User, agent: &str) -> Result<(), String> {
        if !user.enabled {
            return Err(format!("user {:?} is disabled", user.id));
        }
        if !user.allowed_agents.is_empty() && !user.allowed_agents.iter().any(|a| a == agent) {
            return Err(format!("user {:?} is not allowed to use agent {agent:?}", user.id));
        }
        let active = *self.active_by_user.lock().unwrap().get(&user.id).unwrap_or(&0);
        if active >= user.max_concurrent {
            return Err(format!(
                "concurrent session limit reached ({active}/{}) for user {:?}",
                user.max_concurrent, user.id
            ));
        }
        if user.daily_limit_usd.is_none() && user.monthly_limit_usd.is_none() && user.daily_limit_tokens.is_none() {
            return Ok(());
        }
        let now_s = now();
        let day_start = now_s - (now_s % 86_400);
        let month_start = now_s.saturating_sub(30 * 86_400);
        let records = load_usage(month_start);
        let mut day_usd = 0.0;
        let mut day_tokens = 0u64;
        let mut month_usd = 0.0;
        for r in records.iter().filter(|r| r.user_id == user.id) {
            month_usd += r.cost_usd;
            if r.ts >= day_start {
                day_usd += r.cost_usd;
                day_tokens += r.total_tokens();
            }
        }
        if let Some(lim) = user.daily_limit_usd {
            if day_usd >= lim {
                return Err(format!("daily budget exceeded (${day_usd:.4} / ${lim:.2}) for user {:?}", user.id));
            }
        }
        if let Some(lim) = user.monthly_limit_usd {
            if month_usd >= lim {
                return Err(format!("monthly budget exceeded (${month_usd:.4} / ${lim:.2}) for user {:?}", user.id));
            }
        }
        if let Some(lim) = user.daily_limit_tokens {
            if day_tokens >= lim {
                return Err(format!("daily token quota exceeded ({day_tokens} / {lim}) for user {:?}", user.id));
            }
        }
        Ok(())
    }

    /// Select an account from the pool for `agent`.
    /// Returns `Ok(None)` only when no accounts are configured in `accounts.json`
    /// for this agent (allowing single-user host fallback).
    pub fn select_account(&self, agent: &str, requested: Option<&str>) -> Result<Option<Account>, String> {
        let all = load_accounts();
        let matching: Vec<Account> = all.into_iter()
            .filter(|a| a.agent == agent || a.agent == "*")
            .collect();
        if matching.is_empty() {
            if let Some(req) = requested {
                return Err(format!("no account {req:?} configured for {agent}"));
            }
            return Ok(None);
        }
        let now_s = now();
        if let Some(req) = requested {
            let acct = matching.into_iter().find(|a| a.id == req)
                .ok_or_else(|| format!("no account {req:?} configured for {agent}"))?;
            if !acct.enabled {
                return Err(format!("account {req:?} is disabled"));
            }
            if acct.cooldown_until > now_s {
                return Err(format!("account {req:?} is in cooldown for {}s", acct.cooldown_until - now_s));
            }
            return Ok(Some(acct));
        }

        let healthy: Vec<Account> = matching.into_iter()
            .filter(|a| a.enabled && a.cooldown_until <= now_s)
            .collect();
        if healthy.is_empty() {
            return Err(format!("all accounts in pool for {agent:?} are disabled or in cooldown"));
        }

        // Load-balance by (active_sessions / weight, 24h tokens, round-robin).
        let active_map = self.active_by_account.lock().unwrap().clone();
        let recent = load_usage(now_s.saturating_sub(86_400));
        let mut day_tokens: HashMap<String, u64> = HashMap::new();
        for r in &recent {
            *day_tokens.entry(r.account_id.clone()).or_default() += r.total_tokens();
        }
        let offset = self.rr.fetch_add(1, Ordering::Relaxed) % healthy.len();
        let mut best_idx = offset;
        let score = |idx: usize| -> (u64, u64) {
            let a = &healthy[idx];
            let act = *active_map.get(&a.id).unwrap_or(&0) as u64;
            let weighted = (act * 100) / (a.weight.max(1) as u64);
            let used = *day_tokens.get(&a.id).unwrap_or(&0);
            (weighted, used)
        };
        let mut best = score(offset);
        for step in 1..healthy.len() {
            let idx = (offset + step) % healthy.len();
            let sc = score(idx);
            if sc < best {
                best = sc;
                best_idx = idx;
            }
        }
        Ok(Some(healthy.into_iter().nth(best_idx).unwrap()))
    }

    pub fn acquire(&self, user_id: &str, account_id: &str) {
        *self.active_by_user.lock().unwrap().entry(user_id.to_string()).or_default() += 1;
        *self.active_by_account.lock().unwrap().entry(account_id.to_string()).or_default() += 1;
    }

    pub fn release(&self, user_id: &str, account_id: &str) {
        let mut u = self.active_by_user.lock().unwrap();
        if let Some(n) = u.get_mut(user_id) {
            *n = n.saturating_sub(1);
            if *n == 0 { u.remove(user_id); }
        }
        let mut a = self.active_by_account.lock().unwrap();
        if let Some(n) = a.get_mut(account_id) {
            *n = n.saturating_sub(1);
            if *n == 0 { a.remove(account_id); }
        }
    }
}

/// Convert `SystemTime::now()` to Unix timestamp seconds.
pub fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hash::{BuildHasher, Hasher};

    fn with_temp_ra_home<F: FnOnce(&Path)>(f: F) {
        static LOCK: Mutex<()> = Mutex::new(());
        let _g = LOCK.lock().unwrap();
        let n = std::collections::hash_map::RandomState::new().build_hasher().finish();
        let dir = std::env::temp_dir().join(format!("ra-tenant-{}-{n:x}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let prev = std::env::var_os("RA_HOME");
        std::env::set_var("RA_HOME", &dir);
        f(&dir);
        match prev {
            Some(v) => std::env::set_var("RA_HOME", v),
            None => std::env::remove_var("RA_HOME"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn users_auth_accounts_isolation_and_quota() {
        with_temp_ra_home(|_| {
            // Create admin + member with tight quota.
            let (alice, alice_tok) = create_user(NewUserOpts {
                id: "alice".into(),
                role: Role::Member,
                allow_host_exec: None,
                allowed_agents: vec!["claude".into()],
                max_concurrent: 1,
                daily_limit_usd: Some(0.50),
                monthly_limit_usd: None,
                daily_limit_tokens: None,
            }).unwrap();
            assert!(!alice.allow_host_exec);
            assert!(alice_tok.starts_with("usr_"));
            assert_eq!(authenticate(Some(&alice_tok), Some("boot")).unwrap().id, "alice");
            assert!(authenticate(Some("wrong"), Some("boot")).is_none());

            // Add 2 accounts in pool (one OAuth, one API key).
            let mut api_env = HashMap::new();
            api_env.insert("ANTHROPIC_API_KEY".into(), "sk-test-123".into());
            let a1 = add_account("claude-oauth-1", "claude", CredentialKind::OAuthProfile, HashMap::new(), 1).unwrap();
            let _a2 = add_account("claude-api-1", "claude", CredentialKind::ApiKey, api_env, 1).unwrap();
            // Seed master OAuth cred file and verify it syncs into alice's isolated runtime dir.
            std::fs::write(account_dir(&a1.id).join(".credentials.json"), r#"{"token":"secret"}"#).unwrap();

            let rt_alice = prepare_runtime("alice", "claude", Some(&a1)).unwrap();
            let rt_bob = prepare_runtime("bob", "claude", Some(&a1)).unwrap();
            assert_ne!(rt_alice.runtime_dir, rt_bob.runtime_dir);
            assert!(rt_alice.runtime_dir.join(".credentials.json").is_file());
            assert_eq!(rt_alice.env["CLAUDE_CONFIG_DIR"], rt_alice.runtime_dir.to_string_lossy());

            // Pool scheduler load-balances across the two accounts.
            let pool = PoolTracker::new();
            let picked1 = pool.select_account("claude", None).unwrap().unwrap();
            pool.acquire("alice", &picked1.id);
            let picked2 = pool.select_account("claude", None).unwrap().unwrap();
            assert_ne!(picked1.id, picked2.id);
            // Concurrent limit = 1 blocks alice's second session.
            assert!(pool.check_quota(&alice, "claude").unwrap_err().contains("concurrent"));
            pool.release("alice", &picked1.id);

            // Disallowed agent refused.
            assert!(pool.check_quota(&alice, "codex").unwrap_err().contains("not allowed"));

            // Quota exceeded after recording usage >= $0.50.
            append_usage(&UsageRecord {
                ts: now(),
                session_id: "s1".into(),
                user_id: "alice".into(),
                account_id: picked1.id.clone(),
                agent: "claude".into(),
                model: "claude-sonnet-4".into(),
                input_tokens: 100_000,
                output_tokens: 20_000,
                cost_usd: 0.60,
                duration_secs: 12,
                turns: 3,
                ..Default::default()
            }).unwrap();
            assert!(pool.check_quota(&alice, "claude").unwrap_err().contains("daily budget"));

            let summary = summarize_usage(&load_usage(0), None, None);
            assert_eq!(summary["by_user"]["alice"]["turns"], 3);
            assert_eq!(summary["total"]["total_tokens"], 120_000);
        });
    }

    #[test]
    fn transcript_usage_scanner_reads_claude_and_codex_jsonl() {
        with_temp_ra_home(|dir| {
            let before = SystemTime::now() - std::time::Duration::from_secs(2);
            let proj = dir.join("projects/p1");
            std::fs::create_dir_all(&proj).unwrap();
            std::fs::write(proj.join("sess.jsonl"), concat!(
                r#"{"type":"assistant","message":{"model":"claude-sonnet-4","usage":{"input_tokens":1000,"output_tokens":500,"cache_read_input_tokens":200}}}"#, "\n",
                r#"{"type":"result","costUSD":0.0125}"#, "\n",
            )).unwrap();
            let rec = scan_transcript_usage(&[dir], before);
            assert_eq!(rec.model, "claude-sonnet-4");
            assert_eq!(rec.input_tokens, 1000);
            assert_eq!(rec.output_tokens, 500);
            assert_eq!(rec.cache_read_tokens, 200);
            assert_eq!(rec.turns, 1);
            assert!((rec.cost_usd - 0.0125).abs() < 1e-6);
        });
    }
}
