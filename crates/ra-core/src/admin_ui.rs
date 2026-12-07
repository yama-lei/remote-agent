//! Self-contained single-page Admin Web Console served at `GET /admin` by `ra host`.
//! Zero external assets, zero build step; talks directly to `/admin/api/*`.

pub const ADMIN_HTML: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>ra host — Admin Console</title>
<style>
  :root {
    --bg: #0d1117; --card: #161b22; --border: #30363d; --fg: #e6edf3;
    --muted: #8b949e; --accent: #58a6ff; --ok: #3fb950; --warn: #d29922; --err: #f85149;
  }
  @media (prefers-color-scheme: light) {
    :root {
      --bg: #f6f8fa; --card: #ffffff; --border: #d0d7de; --fg: #1f2328;
      --muted: #656d76; --accent: #0969da; --ok: #1a7f37; --warn: #9a6700; --err: #cf222e;
    }
  }
  * { box-sizing: border-box; }
  body { margin: 0; font: 14px/1.5 system-ui, -apple-system, sans-serif; background: var(--bg); color: var(--fg); }
  .wrap { max-width: 1040px; margin: 0 auto; padding: 24px 16px 64px; }
  header { display: flex; justify-content: space-between; align-items: center; margin-bottom: 20px; gap: 12px; flex-wrap: wrap; }
  h1 { margin: 0; font-size: 20px; }
  h2 { margin: 0 0 12px; font-size: 16px; }
  .muted { color: var(--muted); }
  .grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(170px, 1fr)); gap: 12px; margin-bottom: 20px; }
  .card { background: var(--card); border: 1px solid var(--border); border-radius: 8px; padding: 16px; margin-bottom: 16px; }
  .stat-val { font-size: 24px; font-weight: 700; }
  .tabs { display: flex; gap: 8px; margin-bottom: 16px; flex-wrap: wrap; }
  button, input, select {
    font: inherit; color: var(--fg); background: var(--bg);
    border: 1px solid var(--border); border-radius: 6px; padding: 6px 10px;
  }
  button { cursor: pointer; background: var(--card); }
  button.primary { background: var(--accent); color: #fff; border-color: var(--accent); }
  button.danger { color: var(--err); border-color: var(--err); }
  button.active { border-color: var(--accent); color: var(--accent); }
  table { width: 100%; border-collapse: collapse; font-size: 13px; }
  th, td { text-align: left; padding: 8px 6px; border-bottom: 1px solid var(--border); vertical-align: middle; }
  th { color: var(--muted); font-weight: 600; }
  .row { display: flex; gap: 8px; flex-wrap: wrap; align-items: center; margin-bottom: 12px; }
  .badge { display: inline-block; padding: 2px 7px; border-radius: 99px; font-size: 11px; border: 1px solid var(--border); }
  .badge.ok { color: var(--ok); border-color: var(--ok); }
  .badge.err { color: var(--err); border-color: var(--err); }
  .secret-box { background: var(--bg); border: 1px solid var(--ok); border-radius: 6px; padding: 12px; margin: 12px 0; font-family: ui-monospace, monospace; font-size: 12px; word-break: break-all; }
  .err-box { color: var(--err); margin: 8px 0; }
  .hidden { display: none; }
</style>
</head>
<body>
<div class="wrap">
  <header>
    <div>
      <h1>ra host — Admin Console</h1>
      <div class="muted" id="sub">Multi-user Brain, Credential Pool &amp; Usage Ledger</div>
    </div>
    <div class="row" style="margin:0">
      <button id="btn-refresh" class="hidden" onclick="loadAll()">Refresh</button>
      <button id="btn-logout" class="hidden" onclick="logout()">Sign out</button>
    </div>
  </header>

  <div id="login-card" class="card" style="max-width:440px;margin:48px auto">
    <h2>Admin Sign In</h2>
    <p class="muted">Enter the host bootstrap token or an admin user token.</p>
    <div class="row">
      <input id="tok-input" type="password" placeholder="Admin Bearer token" style="flex:1" onkeydown="if(event.key==='Enter')login()">
      <button class="primary" onclick="login()">Sign in</button>
    </div>
    <div id="login-err" class="err-box"></div>
  </div>

  <div id="app" class="hidden">
    <div class="grid" id="stats"></div>

    <div class="tabs">
      <button id="tab-users" class="active" onclick="showTab('users')">Users</button>
      <button id="tab-accounts" onclick="showTab('accounts')">Account Pool</button>
      <button id="tab-usage" onclick="showTab('usage')">Usage &amp; Quotas</button>
      <button id="tab-sessions" onclick="showTab('sessions')">Active Sessions</button>
    </div>

    <div id="global-err" class="err-box"></div>
    <div id="secret-banner" class="secret-box hidden"></div>

    <section id="sec-users" class="card">
      <h2>Users</h2>
      <div class="row">
        <input id="u-id" placeholder="user id (e.g. alice)">
        <select id="u-role"><option value="member">member</option><option value="admin">admin</option></select>
        <input id="u-daily" type="number" step="0.5" placeholder="daily USD (opt)" style="width:140px">
        <input id="u-conc" type="number" value="4" placeholder="max conc" style="width:90px">
        <label class="muted"><input id="u-exec" type="checkbox"> host exec</label>
        <button class="primary" onclick="createUser()">Create User</button>
      </div>
      <table><thead><tr><th>User</th><th>Role</th><th>Status</th><th>Host Exec</th><th>Limits</th><th>Actions</th></tr></thead>
      <tbody id="tb-users"></tbody></table>
    </section>

    <section id="sec-accounts" class="card hidden">
      <h2>Account Pool (OAuth Profiles &amp; API Keys)</h2>
      <div class="row">
        <input id="a-id" placeholder="account id (e.g. claude-1)">
        <select id="a-agent">
          <option value="claude">claude</option><option value="codex">codex</option>
          <option value="pi">pi</option><option value="opencode">opencode</option>
          <option value="agy">agy</option><option value="*">* (any)</option>
        </select>
        <select id="a-kind" onchange="document.getElementById('a-key').style.display=this.value==='api_key'?'':'none'">
          <option value="oauth">OAuth profile</option><option value="api_key">API key</option>
        </select>
        <input id="a-key" type="password" placeholder="API key" style="display:none;width:220px">
        <input id="a-weight" type="number" value="1" min="1" style="width:80px" title="Weight">
        <button class="primary" onclick="createAccount()">Add Account</button>
      </div>
      <p class="muted" style="margin-top:0">For OAuth accounts, sign in on the server with <code>ra host account login &lt;agent&gt; &lt;id&gt;</code>.</p>
      <table><thead><tr><th>ID</th><th>Agent</th><th>Kind</th><th>Credentials</th><th>Weight</th><th>Status</th><th>Actions</th></tr></thead>
      <tbody id="tb-accounts"></tbody></table>
    </section>

    <section id="sec-usage" class="card hidden">
      <div class="row" style="justify-content:space-between">
        <h2 style="margin:0">Usage &amp; Quotas</h2>
        <select id="usage-days" onchange="loadUsage()">
          <option value="1">Last 24h</option><option value="7">Last 7d</option>
          <option value="30" selected>Last 30d</option><option value="0">All time</option>
        </select>
      </div>
      <div id="usage-total" class="muted" style="margin-bottom:12px"></div>
      <h3>By User</h3>
      <table><thead><tr><th>User</th><th>Sessions</th><th>Turns</th><th>Tokens</th><th>Cost (USD)</th></tr></thead>
      <tbody id="tb-usage-user"></tbody></table>
      <h3 style="margin-top:16px">By Account</h3>
      <table><thead><tr><th>Account</th><th>Sessions</th><th>Turns</th><th>Tokens</th><th>Cost (USD)</th></tr></thead>
      <tbody id="tb-usage-acct"></tbody></table>
    </section>

    <section id="sec-sessions" class="card hidden">
      <h2>Active Brain Sessions</h2>
      <table><thead><tr><th>Session</th><th>User</th><th>Account</th><th>Agent</th><th>Hand</th><th>State</th><th>Actions</th></tr></thead>
      <tbody id="tb-sessions"></tbody></table>
    </section>
  </div>
</div>
<script>
const SKEY = "ra_admin_token";
let TOKEN = sessionStorage.getItem(SKEY) || "";
const $ = (id) => document.getElementById(id);
const esc = (s) => String(s ?? "").replace(/[&<>"]/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;'}[c]));

async function api(method, path, body) {
  const res = await fetch("/admin/api" + path, {
    method,
    headers: { "Authorization": "Bearer " + TOKEN, ...(body ? {"Content-Type":"application/json"} : {}) },
    body: body ? JSON.stringify(body) : undefined,
  });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) throw new Error(data.error || ("HTTP " + res.status));
  return data;
}

async function login() {
  TOKEN = $("tok-input").value.trim();
  $("login-err").textContent = "";
  try {
    await api("GET", "/status");
    sessionStorage.setItem(SKEY, TOKEN);
    enter();
  } catch (e) {
    $("login-err").textContent = e.message;
  }
}

function logout() {
  sessionStorage.removeItem(SKEY);
  TOKEN = "";
  $("app").classList.add("hidden");
  $("btn-refresh").classList.add("hidden");
  $("btn-logout").classList.add("hidden");
  $("login-card").classList.remove("hidden");
}

function enter() {
  $("login-card").classList.add("hidden");
  $("app").classList.remove("hidden");
  $("btn-refresh").classList.remove("hidden");
  $("btn-logout").classList.remove("hidden");
  loadAll();
}

function showTab(name) {
  for (const t of ["users", "accounts", "usage", "sessions"]) {
    $("sec-" + t).classList.toggle("hidden", t !== name);
    $("tab-" + t).classList.toggle("active", t === name);
  }
}

function showSecret(title, uri, tok) {
  const box = $("secret-banner");
  box.classList.remove("hidden");
  box.innerHTML = `<strong>${esc(title)} (shown once):</strong><br>` +
    `Connect URI: <code>${esc(uri)}</code><br>` +
    `CLI: <code>ra add "${esc(uri)}"</code><br>` +
    `Token: <code>${esc(tok)}</code> ` +
    `<button onclick="navigator.clipboard.writeText('${esc(uri)}')">Copy URI</button>`;
}

async function loadAll() {
  $("global-err").textContent = "";
  try {
    const [st, u, a, s] = await Promise.all([
      api("GET", "/status"), api("GET", "/users"), api("GET", "/accounts"), api("GET", "/sessions")
    ]);
    $("stats").innerHTML = [
      ["Version", st.version],
      ["Users", st.users],
      ["Pool Accounts", st.accounts],
      ["Active Sessions", st.active_sessions],
      ["Agents", (st.agents || []).join(", ") || "none"],
    ].map(([k, v]) => `<div class="card" style="margin:0"><div class="muted">${esc(k)}</div><div class="stat-val" style="font-size:${k==='Agents'?'14px':'24px'}">${esc(v)}</div></div>`).join("");

    $("tb-users").innerHTML = (u.users || []).map(x => `<tr>
      <td><strong>${esc(x.id)}</strong></td>
      <td>${esc(x.role)}</td>
      <td><span class="badge ${x.enabled?'ok':'err'}">${x.enabled?'enabled':'disabled'}</span></td>
      <td>${x.allow_host_exec ? 'yes' : 'no'}</td>
      <td>conc=${x.max_concurrent}${x.daily_limit_usd!=null?', $'+x.daily_limit_usd+'/d':''}${x.monthly_limit_usd!=null?', $'+x.monthly_limit_usd+'/m':''}</td>
      <td>
        <button onclick="rotateUser('${esc(x.id)}')">Rotate</button>
        <button onclick="toggleUser('${esc(x.id)}', ${!x.enabled})">${x.enabled?'Disable':'Enable'}</button>
        <button class="danger" onclick="delUser('${esc(x.id)}')">Delete</button>
      </td>
    </tr>`).join("") || '<tr><td colspan="6" class="muted">No users yet</td></tr>';

    $("tb-accounts").innerHTML = (a.accounts || []).map(x => `<tr>
      <td><strong>${esc(x.id)}</strong></td>
      <td>${esc(x.agent)}</td>
      <td>${esc(x.kind)}</td>
      <td><span class="badge ${x.has_credentials?'ok':'err'}">${x.has_credentials?'ready':'missing'}</span></td>
      <td>${x.weight}</td>
      <td><span class="badge ${x.enabled?'ok':'err'}">${x.enabled?'enabled':'disabled'}</span></td>
      <td>
        <button onclick="toggleAccount('${esc(x.id)}', ${!x.enabled})">${x.enabled?'Disable':'Enable'}</button>
        <button class="danger" onclick="delAccount('${esc(x.id)}')">Delete</button>
      </td>
    </tr>`).join("") || '<tr><td colspan="7" class="muted">No pool accounts configured (using host default)</td></tr>';

    $("tb-sessions").innerHTML = (s.sessions || []).map(x => `<tr>
      <td><code>${esc(x.session_id)}</code></td>
      <td>${esc(x.user_id)}</td>
      <td>${esc(x.account_id)}</td>
      <td>${esc(x.agent)}</td>
      <td>${esc(x.hand)}:${esc(x.hand_cwd)}</td>
      <td><span class="badge ${x.state==='running'?'ok':''}">${esc(x.state)}</span></td>
      <td><button class="danger" onclick="kickSession('${esc(x.session_id)}')">Kill</button></td>
    </tr>`).join("") || '<tr><td colspan="7" class="muted">No active sessions</td></tr>';

    await loadUsage();
  } catch (e) {
    $("global-err").textContent = e.message;
  }
}

async function loadUsage() {
  const days = $("usage-days").value;
  const u = await api("GET", "/usage?days=" + days);
  const t = u.total || {};
  $("usage-total").textContent = `Total: ${t.sessions||0} sessions · ${t.turns||0} turns · ${(t.total_tokens||0).toLocaleString()} tokens · $${(t.cost_usd||0).toFixed(4)}`;
  const renderMap = (m) => Object.entries(m || {}).map(([k, v]) => `<tr>
    <td><strong>${esc(k)}</strong></td><td>${v.sessions}</td><td>${v.turns}</td>
    <td>${(v.total_tokens||0).toLocaleString()}</td><td>$${(v.cost_usd||0).toFixed(4)}</td>
  </tr>`).join("") || '<tr><td colspan="5" class="muted">No usage recorded</td></tr>';
  $("tb-usage-user").innerHTML = renderMap(u.by_user);
  $("tb-usage-acct").innerHTML = renderMap(u.by_account);
}

async function createUser() {
  try {
    const daily = parseFloat($("u-daily").value);
    const r = await api("POST", "/users", {
      id: $("u-id").value.trim(),
      role: $("u-role").value,
      allow_host_exec: $("u-exec").checked,
      max_concurrent: parseInt($("u-conc").value || "4", 10),
      daily_limit_usd: isNaN(daily) ? null : daily,
    });
    $("u-id").value = "";
    showSecret("Created user " + r.user.id, r.connect_uri, r.token);
    loadAll();
  } catch (e) { $("global-err").textContent = e.message; }
}
async function rotateUser(id) {
  try { const r = await api("POST", "/users/" + encodeURIComponent(id) + "/rotate"); showSecret("Rotated " + id, r.connect_uri, r.token); }
  catch (e) { $("global-err").textContent = e.message; }
}
async function toggleUser(id, enabled) {
  try { await api("PATCH", "/users/" + encodeURIComponent(id), { enabled }); loadAll(); }
  catch (e) { $("global-err").textContent = e.message; }
}
async function delUser(id) {
  if (!confirm("Delete user " + id + "?")) return;
  try { await api("DELETE", "/users/" + encodeURIComponent(id)); loadAll(); }
  catch (e) { $("global-err").textContent = e.message; }
}

async function createAccount() {
  try {
    const kind = $("a-kind").value;
    await api("POST", "/accounts", {
      id: $("a-id").value.trim(),
      agent: $("a-agent").value,
      kind,
      api_key: kind === "api_key" ? $("a-key").value.trim() : "",
      weight: parseInt($("a-weight").value || "1", 10),
    });
    $("a-id").value = ""; $("a-key").value = "";
    loadAll();
  } catch (e) { $("global-err").textContent = e.message; }
}
async function toggleAccount(id, enabled) {
  try { await api("PATCH", "/accounts/" + encodeURIComponent(id), { enabled, cooldown_until: 0 }); loadAll(); }
  catch (e) { $("global-err").textContent = e.message; }
}
async function delAccount(id) {
  if (!confirm("Delete account " + id + "?")) return;
  try { await api("DELETE", "/accounts/" + encodeURIComponent(id)); loadAll(); }
  catch (e) { $("global-err").textContent = e.message; }
}
async function kickSession(sid) {
  try { await api("DELETE", "/sessions/" + encodeURIComponent(sid)); loadAll(); }
  catch (e) { $("global-err").textContent = e.message; }
}

if (TOKEN) enter();
</script>
</body>
</html>
"##;
