//! Self-contained single-page Admin Console served at `GET /admin` by `ra host`.
//! Zero external assets, zero build step; talks only to `/admin/api/*` on the same origin
//! (the page's CSP allows inline script/style and `connect-src 'self'`, nothing else).

pub const ADMIN_HTML: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>ra host · Admin</title>
<style>
:root {
  --bg: #f7f7f8; --panel: #ffffff; --sunken: #f1f1f3; --line: #e4e4e7; --line-strong: #d4d4d8;
  --fg: #18181b; --fg-2: #52525b; --fg-3: #71717a;
  --accent: #4f46e5; --accent-fg: #ffffff; --accent-soft: #eef2ff;
  --ok: #15803d; --ok-soft: #dcfce7; --warn: #b45309; --warn-soft: #fef3c7; --err: #b91c1c; --err-soft: #fee2e2;
  --shadow: 0 1px 2px rgba(0,0,0,.05), 0 8px 24px rgba(0,0,0,.06);
  --radius: 10px; --mono: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
}
@media (prefers-color-scheme: dark) {
  :root {
    --bg: #0b0b0e; --panel: #141418; --sunken: #1b1b21; --line: #26262d; --line-strong: #34343c;
    --fg: #ededf0; --fg-2: #b4b4bc; --fg-3: #8a8a94;
    --accent: #818cf8; --accent-fg: #0b0b0e; --accent-soft: #1e1b4b;
    --ok: #4ade80; --ok-soft: #052e16; --warn: #fbbf24; --warn-soft: #3a2604; --err: #f87171; --err-soft: #3b0d0d;
    --shadow: 0 1px 2px rgba(0,0,0,.4), 0 8px 24px rgba(0,0,0,.35);
  }
}
* { box-sizing: border-box; }
html, body { height: 100%; }
body { margin: 0; font: 14px/1.5 system-ui, -apple-system, "Segoe UI", sans-serif; background: var(--bg); color: var(--fg); -webkit-font-smoothing: antialiased; }
code, .mono { font-family: var(--mono); font-size: 12.5px; }
a { color: var(--accent); }
:focus:not(:focus-visible) { outline: none; }
:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
.hidden { display: none !important; }
.muted { color: var(--fg-3); }
.small { font-size: 12px; }

/* controls */
button, input, select { font: inherit; color: inherit; }
input[type=text], input[type=password], input[type=number], input[type=search], select {
  width: 100%; height: 36px; padding: 0 10px; border: 1px solid var(--line-strong); border-radius: 8px;
  background: var(--panel); outline: none; transition: border-color .12s, box-shadow .12s;
}
input:focus, select:focus { border-color: var(--accent); box-shadow: 0 0 0 3px var(--accent-soft); }
input:disabled { background: var(--sunken); color: var(--fg-3); }
.btn { display: inline-flex; align-items: center; justify-content: center; gap: 6px; height: 34px; padding: 0 14px;
  border: 1px solid var(--line-strong); border-radius: 8px; background: var(--panel); cursor: pointer; white-space: nowrap;
  font-weight: 500; transition: background .12s, border-color .12s, opacity .12s; }
.btn:hover { background: var(--sunken); }
.btn:disabled { opacity: .55; cursor: default; }
.btn.primary { background: var(--accent); border-color: var(--accent); color: var(--accent-fg); }
.btn.primary:hover { filter: brightness(1.08); }
.btn.danger { color: var(--err); }
.btn.danger.solid { background: var(--err); border-color: var(--err); color: #fff; }
.btn.sm { height: 28px; padding: 0 10px; font-size: 13px; }
.btn.ghost { border-color: transparent; background: transparent; }
.btn.ghost:hover { background: var(--sunken); }
.btn.busy { position: relative; color: transparent !important; }
.btn.busy::after { content: ""; position: absolute; width: 14px; height: 14px; border-radius: 50%;
  border: 2px solid currentColor; border-color: var(--fg-3) transparent var(--fg-3) transparent; animation: spin .7s linear infinite; }
.btn.primary.busy::after { border-color: var(--accent-fg) transparent var(--accent-fg) transparent; }
@keyframes spin { to { transform: rotate(360deg); } }

.switch { position: relative; display: inline-block; width: 34px; height: 20px; flex: none; }
.switch input { opacity: 0; width: 0; height: 0; position: absolute; }
.switch span { position: absolute; inset: 0; border-radius: 99px; background: var(--line-strong); cursor: pointer; transition: background .15s; }
.switch span::before { content: ""; position: absolute; left: 2px; top: 2px; width: 16px; height: 16px; border-radius: 50%; background: #fff; transition: transform .15s; box-shadow: 0 1px 2px rgba(0,0,0,.25); }
.switch input:checked + span { background: var(--ok); }
.switch input:checked + span::before { transform: translateX(14px); }
.switch input:focus-visible + span { box-shadow: 0 0 0 3px var(--accent-soft); }
.switch input:disabled + span { opacity: .5; cursor: default; }

.badge { display: inline-flex; align-items: center; gap: 4px; height: 20px; padding: 0 8px; border-radius: 99px; font-size: 11.5px; font-weight: 600; background: var(--sunken); color: var(--fg-2); white-space: nowrap; }
.badge.ok { background: var(--ok-soft); color: var(--ok); }
.badge.warn { background: var(--warn-soft); color: var(--warn); }
.badge.err { background: var(--err-soft); color: var(--err); }
.badge.accent { background: var(--accent-soft); color: var(--accent); }
.dot { width: 7px; height: 7px; border-radius: 50%; background: currentColor; display: inline-block; }

/* login */
.login { min-height: 100%; display: grid; place-items: center; padding: 24px; }
.login-card { width: 100%; max-width: 400px; background: var(--panel); border: 1px solid var(--line); border-radius: 14px; padding: 32px; box-shadow: var(--shadow); }
.brand { display: flex; align-items: center; gap: 10px; font-weight: 700; font-size: 16px; }
.logo { width: 30px; height: 30px; border-radius: 8px; background: var(--accent); color: var(--accent-fg); display: grid; place-items: center; font-weight: 800; font-size: 14px; letter-spacing: -.5px; }
.login h1 { font-size: 20px; margin: 24px 0 4px; }
.field { display: grid; gap: 6px; margin-bottom: 14px; }
.field > label, .label { font-size: 12.5px; font-weight: 600; color: var(--fg-2); }
.field .hint { font-size: 12px; color: var(--fg-3); }
.input-wrap { position: relative; }
.input-wrap input { padding-right: 60px; }
.input-wrap .btn { position: absolute; right: 4px; top: 4px; height: 28px; }
.check { display: inline-flex; align-items: center; gap: 8px; cursor: pointer; user-select: none; }
.check input { width: 15px; height: 15px; accent-color: var(--accent); margin: 0; }
.form-err { color: var(--err); background: var(--err-soft); border-radius: 8px; padding: 8px 12px; font-size: 13px; margin-bottom: 14px; }

/* shell */
.shell { display: grid; grid-template-columns: 228px minmax(0, 1fr); min-height: 100%; }
.side { background: var(--panel); border-right: 1px solid var(--line); padding: 18px 12px; display: flex; flex-direction: column; gap: 18px; position: sticky; top: 0; height: 100vh; }
.side .brand { padding: 0 8px; }
.host-chip { margin: 0 8px; padding: 8px 10px; border-radius: 8px; background: var(--sunken); font-size: 12px; color: var(--fg-2); overflow: hidden; }
.host-chip b { display: block; color: var(--fg); font-size: 13px; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
.host-chip .mono { white-space: nowrap; overflow: hidden; text-overflow: ellipsis; display: block; font-size: 11.5px; }
nav { display: grid; gap: 2px; }
nav a { display: flex; align-items: center; justify-content: space-between; padding: 7px 10px; border-radius: 7px; color: var(--fg-2); text-decoration: none; font-weight: 500; }
nav a:hover { background: var(--sunken); color: var(--fg); }
nav a.active { background: var(--accent-soft); color: var(--accent); }
nav a .count { font-size: 11.5px; color: var(--fg-3); font-weight: 600; }
nav a.active .count { color: var(--accent); }
.side-foot { margin-top: auto; padding: 10px 8px 0; border-top: 1px solid var(--line); display: grid; gap: 8px; font-size: 12.5px; }
.side-foot .who { display: flex; align-items: center; gap: 8px; min-width: 0; }
.avatar { width: 26px; height: 26px; border-radius: 50%; background: var(--sunken); display: grid; place-items: center; font-weight: 700; font-size: 12px; flex: none; text-transform: uppercase; }

main { min-width: 0; padding: 28px 32px 64px; max-width: 1180px; width: 100%; }
.page-head { display: flex; align-items: flex-end; justify-content: space-between; gap: 16px; margin-bottom: 20px; flex-wrap: wrap; }
.page-head h2 { margin: 0; font-size: 22px; letter-spacing: -.2px; }
.page-head p { margin: 2px 0 0; color: var(--fg-3); }
.head-actions { display: flex; gap: 8px; align-items: center; }
.updated { font-size: 12px; color: var(--fg-3); }

.panel { background: var(--panel); border: 1px solid var(--line); border-radius: var(--radius); margin-bottom: 16px; }
.panel-head { display: flex; align-items: center; justify-content: space-between; gap: 12px; padding: 14px 16px; border-bottom: 1px solid var(--line); flex-wrap: wrap; }
.panel-head h3 { margin: 0; font-size: 14px; }
.panel-body { padding: 16px; }
.toolbar { display: flex; gap: 8px; align-items: center; flex-wrap: wrap; }
.toolbar input[type=search] { width: 220px; height: 32px; }

.stats { display: grid; grid-template-columns: repeat(auto-fit, minmax(190px, 1fr)); gap: 12px; margin-bottom: 16px; }
.stat { background: var(--panel); border: 1px solid var(--line); border-radius: var(--radius); padding: 14px 16px; text-decoration: none; color: inherit; display: block; transition: border-color .12s; }
a.stat:hover { border-color: var(--line-strong); }
.stat .k { font-size: 12.5px; color: var(--fg-3); font-weight: 500; }
.stat .v { font-size: 24px; font-weight: 700; letter-spacing: -.4px; margin-top: 2px; font-variant-numeric: tabular-nums; }
.stat .s { font-size: 12px; color: var(--fg-3); margin-top: 2px; }

.table-wrap { overflow-x: auto; }
table { width: 100%; border-collapse: collapse; font-size: 13.5px; }
th { text-align: left; font-size: 12px; font-weight: 600; color: var(--fg-3); padding: 9px 16px; border-bottom: 1px solid var(--line); background: var(--sunken); white-space: nowrap; }
td { padding: 11px 16px; border-bottom: 1px solid var(--line); vertical-align: middle; }
tr:last-child td { border-bottom: 0; }
tbody tr:hover td { background: color-mix(in srgb, var(--sunken) 50%, transparent); }
td.num, th.num { text-align: right; font-variant-numeric: tabular-nums; }
td.actions { text-align: right; white-space: nowrap; }
td.actions .btn + .btn { margin-left: 4px; }
.id-cell b { font-weight: 600; }
.id-cell .sub { font-size: 12px; color: var(--fg-3); }
.empty { padding: 40px 16px; text-align: center; color: var(--fg-3); }
.empty b { display: block; color: var(--fg-2); margin-bottom: 4px; font-size: 14px; }
.bar { height: 6px; border-radius: 99px; background: var(--sunken); overflow: hidden; min-width: 80px; }
.bar i { display: block; height: 100%; background: var(--accent); border-radius: 99px; }

.seg { display: inline-flex; padding: 2px; background: var(--sunken); border-radius: 8px; gap: 2px; }
.seg button { border: 0; background: transparent; height: 28px; padding: 0 12px; border-radius: 6px; cursor: pointer; color: var(--fg-2); font-weight: 500; }
.seg button.on { background: var(--panel); color: var(--fg); box-shadow: 0 1px 2px rgba(0,0,0,.08); }

.cmd { display: flex; align-items: center; gap: 8px; background: var(--sunken); border: 1px solid var(--line); border-radius: 8px; padding: 6px 6px 6px 12px; }
.cmd code { flex: 1; min-width: 0; overflow-x: auto; white-space: nowrap; padding: 4px 0; }
.steps { display: grid; gap: 14px; margin: 0; padding: 0; list-style: none; counter-reset: s; }
.steps li { display: grid; grid-template-columns: 24px 1fr; gap: 10px; counter-increment: s; }
.steps li::before { content: counter(s); width: 22px; height: 22px; border-radius: 50%; background: var(--accent-soft); color: var(--accent); font-size: 12px; font-weight: 700; display: grid; place-items: center; margin-top: 1px; }
.steps .t { font-weight: 600; margin-bottom: 6px; }
.chips { display: flex; gap: 6px; flex-wrap: wrap; }
.kv { display: grid; grid-template-columns: 120px 1fr; gap: 8px 12px; font-size: 13.5px; margin: 0; }
.kv dt { color: var(--fg-3); }
.kv dd { margin: 0; min-width: 0; overflow-wrap: anywhere; }
.grid-2 { display: grid; grid-template-columns: minmax(0, 3fr) minmax(260px, 2fr); gap: 16px; align-items: start; }
.grid-2 > *, .field, .steps li > div, .dlg-body { min-width: 0; }
.callout { display: flex; gap: 10px; padding: 12px 14px; border-radius: 8px; background: var(--warn-soft); color: var(--warn); font-size: 13px; margin-bottom: 14px; }
.callout.info { background: var(--accent-soft); color: var(--accent); }

/* dialog */
dialog { border: 0; padding: 0; border-radius: 14px; background: var(--panel); color: var(--fg); box-shadow: 0 24px 64px rgba(0,0,0,.3); width: min(520px, calc(100vw - 32px)); max-height: calc(100vh - 48px); }
dialog::backdrop { background: rgba(9,9,11,.45); }
dialog form { margin: 0; }
.dlg-head { padding: 20px 22px 0; }
.dlg-head h3 { margin: 0; font-size: 17px; }
.dlg-head p { margin: 4px 0 0; color: var(--fg-3); font-size: 13px; }
.dlg-body { padding: 18px 22px 4px; }
.dlg-foot { display: flex; justify-content: flex-end; gap: 8px; padding: 14px 22px 20px; }
.row-2 { display: grid; grid-template-columns: 1fr 1fr; gap: 12px; }
.row-3 { display: grid; grid-template-columns: 1fr 1fr 1fr; gap: 12px; }
.agent-picks { display: flex; flex-wrap: wrap; gap: 6px 14px; padding-top: 2px; }

/* toast */
.toasts { position: fixed; right: 20px; bottom: 20px; display: grid; gap: 8px; z-index: 100; }
.toast { min-width: 240px; max-width: 380px; padding: 10px 14px; border-radius: 9px; background: var(--fg); color: var(--bg); font-size: 13.5px; box-shadow: var(--shadow); animation: up .18s ease-out; }
.toast.err { background: var(--err); color: #fff; }
@keyframes up { from { transform: translateY(8px); opacity: 0; } }

.skeleton { height: 14px; border-radius: 6px; background: var(--sunken); animation: pulse 1.2s ease-in-out infinite; }
@keyframes pulse { 50% { opacity: .5; } }

@media (max-width: 860px) {
  .shell { grid-template-columns: minmax(0, 1fr); }
  .side { min-width: 0; }
  .side { position: static; height: auto; flex-direction: row; flex-wrap: wrap; align-items: center; padding: 12px; gap: 10px; border-right: 0; border-bottom: 1px solid var(--line); }
  .host-chip { display: none; }
  nav { display: flex; overflow-x: auto; flex: 1 1 100%; order: 3; min-width: 0; }
  nav a { white-space: nowrap; }
  .side-foot { margin: 0 0 0 auto; border: 0; padding: 0; display: flex; }
  .side-foot .who span { display: none; }
  main { padding: 20px 16px 48px; }
  .grid-2, .row-3 { grid-template-columns: 1fr; }
}
</style>
</head>
<body>

<div id="login" class="login hidden">
  <form class="login-card" id="login-form" autocomplete="off">
    <div class="brand"><div class="logo">ra</div>ra host</div>
    <h1>Sign in to the admin console</h1>
    <p class="muted" style="margin:0 0 22px">Host <span class="mono" id="login-host"></span></p>
    <div id="login-err" class="form-err hidden"></div>
    <div class="field">
      <label for="tok">Admin token</label>
      <div class="input-wrap">
        <input id="tok" type="password" autocomplete="current-password" spellcheck="false" autofocus placeholder="Paste your token">
        <button type="button" class="btn ghost sm" data-act="peek" data-target="tok">Show</button>
      </div>
      <div class="hint">The host token from <code>ra host</code> (its <code>--token</code> / <code>RA_HOST_TOKEN</code>), or an admin user's token.</div>
    </div>
    <label class="check" style="margin-bottom:20px"><input type="checkbox" id="remember" checked> Keep me signed in on this device</label>
    <button class="btn primary" type="submit" style="width:100%;height:38px" id="login-btn">Sign in</button>
  </form>
</div>

<div id="shell" class="shell hidden">
  <aside class="side">
    <div class="brand"><div class="logo">ra</div>ra host</div>
    <div class="host-chip"><b id="host-name">…</b><span class="mono" id="host-url"></span></div>
    <nav id="nav">
      <a href="#/overview" data-route="overview">Overview</a>
      <a href="#/users" data-route="users">Users <span class="count" id="n-users"></span></a>
      <a href="#/accounts" data-route="accounts">Account pool <span class="count" id="n-accounts"></span></a>
      <a href="#/usage" data-route="usage">Usage</a>
      <a href="#/sessions" data-route="sessions">Sessions <span class="count" id="n-sessions"></span></a>
    </nav>
    <div class="side-foot">
      <div class="who"><div class="avatar" id="me-avatar">?</div><span><b id="me-id">…</b> <span class="muted" id="me-role"></span></span></div>
      <button class="btn sm" data-act="logout">Sign out</button>
    </div>
  </aside>
  <main>
    <div class="page-head">
      <div><h2 id="page-title"></h2><p id="page-sub"></p></div>
      <div class="head-actions"><span class="updated" id="updated"></span><button class="btn sm" data-act="refresh" id="refresh-btn">Refresh</button></div>
    </div>
    <div id="page"></div>
  </main>
</div>

<dialog id="dlg"></dialog>
<div class="toasts" id="toasts"></div>

<script>
"use strict";
const KEY = "ra_admin_token";
const $ = (s, r = document) => r.querySelector(s);
const esc = (s) => String(s ?? "").replace(/[&<>"']/g, c => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
const ID_RE = /^[A-Za-z0-9_-][A-Za-z0-9._-]{0,63}$/;

const S = {
  token: "", status: null, users: [], accounts: [], sessions: [], usage: null, usagePeriod: null,
  usageDays: 7, route: "overview", q: "", loadedAt: 0, loading: false, revealConnect: false,
};

/* ---------- token storage ---------- */
const tokenStore = {
  get() { return sessionStorage.getItem(KEY) || localStorage.getItem(KEY) || ""; },
  set(t, remember) { this.clear(); (remember ? localStorage : sessionStorage).setItem(KEY, t); },
  clear() { sessionStorage.removeItem(KEY); localStorage.removeItem(KEY); },
};

/* ---------- api ---------- */
class ApiError extends Error { constructor(msg, status) { super(msg); this.status = status; } }
function humanError(status, data) {
  const e = data && (data.error_description && data.error === "invalid_token" ? "invalid_token" : data.error);
  if (status === 401 || e === "invalid_token") return "That token is not valid for this host.";
  if (status === 403) return "This token belongs to a member, not an admin.";
  if (status === 0) return "Cannot reach the host. Check your connection.";
  return (data && data.error) || ("Request failed (HTTP " + status + ")");
}
async function api(method, path, body) {
  let res;
  try {
    res = await fetch("/admin/api" + path, {
      method, cache: "no-store",
      headers: { "Authorization": "Bearer " + S.token, ...(body !== undefined ? { "Content-Type": "application/json" } : {}) },
      body: body !== undefined ? JSON.stringify(body) : undefined,
    });
  } catch (_) { throw new ApiError(humanError(0), 0); }
  const data = await res.json().catch(() => ({}));
  if (!res.ok) {
    if (res.status === 401 && S.status) { signOut("Your session has expired. Sign in again."); }
    throw new ApiError(humanError(res.status, data), res.status);
  }
  return data;
}

/* ---------- format ---------- */
const fmtInt = (n) => (n || 0).toLocaleString();
function fmtTok(n) {
  n = n || 0;
  if (n >= 1e9) return (n / 1e9).toFixed(n >= 1e10 ? 0 : 1) + "B";
  if (n >= 1e6) return (n / 1e6).toFixed(n >= 1e7 ? 0 : 1) + "M";
  if (n >= 1e3) return (n / 1e3).toFixed(n >= 1e4 ? 0 : 1) + "k";
  return String(n);
}
function fmtUsd(n) { n = n || 0; return "$" + (n === 0 ? "0.00" : n < 1 ? n.toFixed(4) : n.toFixed(2)); }
function ago(ts) {
  if (!ts) return "—";
  const d = Math.max(0, Date.now() / 1000 - ts);
  if (d < 45) return "just now";
  if (d < 3600) return Math.round(d / 60) + "m ago";
  if (d < 86400) return Math.round(d / 3600) + "h ago";
  if (d < 86400 * 30) return Math.round(d / 86400) + "d ago";
  return new Date(ts * 1000).toLocaleDateString();
}
function fmtDur(s) { s = s || 0; if (s < 60) return s + "s"; if (s < 3600) return Math.round(s / 60) + "m"; return (s / 3600).toFixed(1) + "h"; }
const absTime = (ts) => ts ? new Date(ts * 1000).toLocaleString() : "";
const periodLabel = (d) => ({ 1: "last 24 hours", 7: "last 7 days", 30: "last 30 days", 0: "all time" }[d]);

/* ---------- toasts ---------- */
function toast(msg, kind) {
  const el = document.createElement("div");
  el.className = "toast" + (kind === "err" ? " err" : "");
  el.textContent = msg;
  $("#toasts").appendChild(el);
  setTimeout(() => el.remove(), kind === "err" ? 6000 : 3000);
}

/* ---------- clipboard ---------- */
async function copyText(text) {
  try { await navigator.clipboard.writeText(text); }
  catch (_) {
    const ta = document.createElement("textarea");
    ta.value = text; ta.style.position = "fixed"; ta.style.opacity = "0";
    document.body.appendChild(ta); ta.select(); document.execCommand("copy"); ta.remove();
  }
  toast("Copied to clipboard");
}
const COPY = new Map(); let copySeq = 0;
function cmdBox(shown, actual) {
  const k = "c" + (++copySeq); COPY.set(k, actual ?? shown);
  return `<div class="cmd"><code>${esc(shown)}</code><button class="btn sm" type="button" data-act="copy" data-k="${k}">Copy</button></div>`;
}

/* ---------- busy buttons ---------- */
async function busy(btn, fn) {
  if (btn) { btn.disabled = true; btn.classList.add("busy"); }
  try { return await fn(); }
  finally { if (btn) { btn.disabled = false; btn.classList.remove("busy"); } }
}

/* ---------- dialogs ---------- */
const dlg = $("#dlg");
let dlgSubmit = null, dlgLocked = false;
function openDialog(html, onSubmit, opts = {}) {
  dlg.innerHTML = html; dlgSubmit = onSubmit; dlgLocked = !!opts.locked;
  dlg.style.width = opts.wide ? "min(640px, calc(100vw - 32px))" : "";
  if (!dlg.open) dlg.showModal();
  const f = dlg.querySelector("[autofocus], input:not([disabled]):not([type=checkbox]):not([type=radio])");
  if (f) setTimeout(() => f.focus(), 0);
}
function closeDialog() { dlgLocked = false; if (dlg.open) dlg.close(); dlg.innerHTML = ""; dlgSubmit = null; }
dlg.addEventListener("cancel", (e) => { if (dlgLocked) e.preventDefault(); });
dlg.addEventListener("click", (e) => { if (e.target === dlg && !dlgLocked) closeDialog(); });
dlg.addEventListener("submit", async (e) => {
  e.preventDefault();
  if (!dlgSubmit) return;
  const form = e.target, btn = form.querySelector("button[type=submit]");
  const err = form.querySelector(".form-err");
  if (err) err.classList.add("hidden");
  try { await busy(btn, () => dlgSubmit(form)); }
  catch (ex) { if (err) { err.textContent = ex.message; err.classList.remove("hidden"); } else toast(ex.message, "err"); }
});
function confirmDialog({ title, body, ok = "Confirm", danger = false }) {
  return new Promise((resolve) => {
    openDialog(`<form><div class="dlg-head"><h3>${esc(title)}</h3></div>
      <div class="dlg-body"><div class="form-err hidden"></div><p style="margin:0;color:var(--fg-2)">${body}</p></div>
      <div class="dlg-foot"><button type="button" class="btn" data-act="dlg-cancel">Cancel</button>
      <button type="submit" class="btn ${danger ? "danger solid" : "primary"}">${esc(ok)}</button></div></form>`,
      async () => { closeDialog(); resolve(true); });
    const onClose = () => { dlg.removeEventListener("close", onClose); resolve(false); };
    dlg.addEventListener("close", onClose);
  });
}

/* ---------- auth flow ---------- */
function showLogin(msg) {
  $("#shell").classList.add("hidden");
  $("#login").classList.remove("hidden");
  $("#login-host").textContent = location.host;
  const e = $("#login-err");
  if (msg) { e.textContent = msg; e.classList.remove("hidden"); } else e.classList.add("hidden");
  setTimeout(() => $("#tok").focus(), 0);
}
function signOut(msg) {
  tokenStore.clear(); S.token = ""; S.status = null; stopPolling();
  closeDialog(); showLogin(msg);
}
$("#login-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const tok = $("#tok").value.trim();
  const err = $("#login-err");
  err.classList.add("hidden");
  if (!tok) { err.textContent = "Paste a token first."; err.classList.remove("hidden"); return; }
  await busy($("#login-btn"), async () => {
    S.token = tok;
    try {
      S.status = await api("GET", "/status");
      tokenStore.set(tok, $("#remember").checked);
      $("#tok").value = "";
      enterApp();
    } catch (ex) {
      S.token = ""; S.status = null;
      err.textContent = ex.message; err.classList.remove("hidden");
      $("#tok").select();
    }
  });
});

async function enterApp() {
  $("#login").classList.add("hidden");
  $("#shell").classList.remove("hidden");
  route();
  await loadAll();
  startPolling();
}

/* ---------- data ---------- */
let reloadQueued = false;
async function loadAll(quiet) {
  if (S.loading) { reloadQueued = true; return; }
  S.loading = true;
  if (!quiet) $("#refresh-btn").classList.add("busy");
  try {
    const days = S.usageDays;
    const [st, u, a, s, us] = await Promise.all([
      api("GET", "/status"), api("GET", "/users"), api("GET", "/accounts"),
      api("GET", "/sessions"), api("GET", "/usage?days=" + days),
    ]);
    S.status = st; S.users = u.users || []; S.accounts = a.accounts || [];
    S.sessions = s.sessions || []; S.usage = us; S.usagePeriod = days; S.loadedAt = Date.now();
    renderChrome(); render();
  } catch (ex) {
    if (S.status) toast(ex.message, "err");
  } finally {
    S.loading = false; $("#refresh-btn").classList.remove("busy");
    if (reloadQueued) { reloadQueued = false; loadAll(true); }
  }
}
async function loadUsage() {
  const days = S.usageDays;
  S.usage = await api("GET", "/usage?days=" + days); S.usagePeriod = days; render();
}

let pollT = null, tickT = null;
function startPolling() {
  stopPolling();
  pollT = setInterval(() => { if (!document.hidden && !dlg.open) loadAll(true); }, S.route === "sessions" ? 5000 : 20000);
  tickT = setInterval(renderUpdated, 5000);
}
function stopPolling() { clearInterval(pollT); clearInterval(tickT); pollT = tickT = null; }
document.addEventListener("visibilitychange", () => { if (!document.hidden && S.status && Date.now() - S.loadedAt > 10000) loadAll(true); });

/* ---------- routing ---------- */
const ROUTES = {
  overview: ["Overview", "Health of this host and how to connect to it."],
  users: ["Users", "People who can use this host, with their limits and tokens."],
  accounts: ["Account pool", "Agent logins and API keys that brain sessions draw from."],
  usage: ["Usage", "Tokens and spend recorded by brain sessions."],
  sessions: ["Sessions", "Brain sessions running on this host right now."],
};
function route() {
  const r = (location.hash.match(/^#\/(\w+)/) || [])[1];
  S.route = ROUTES[r] ? r : "overview";
  S.q = "";
  document.querySelectorAll("#nav a").forEach(a => a.classList.toggle("active", a.dataset.route === S.route));
  $("#page-title").textContent = ROUTES[S.route][0];
  $("#page-sub").textContent = ROUTES[S.route][1];
  if (pollT) startPolling();
  render();
}
window.addEventListener("hashchange", () => { if (S.status) route(); });

/* ---------- chrome ---------- */
function hostInfo() {
  const st = S.status || {};
  const place = st.place || "";
  const i = place.indexOf(":");
  const name = i > 0 ? place.slice(0, i) : (place || "host");
  const cwd = i > 0 ? place.slice(i + 1) : "";
  const url = st.public_url || location.origin;
  return { name, cwd, url, hostport: url.replace(/^\w+:\/\//, "") };
}
function renderChrome() {
  const st = S.status || {}, h = hostInfo();
  $("#host-name").textContent = h.name;
  $("#host-url").textContent = h.hostport;
  $("#host-url").title = h.url;
  const me = st.me || {};
  $("#me-id").textContent = me.id || "admin";
  $("#me-role").textContent = me.id === "owner" ? "host owner" : (me.role || "");
  $("#me-avatar").textContent = (me.id || "a")[0];
  $("#n-users").textContent = S.users.length || "";
  $("#n-accounts").textContent = S.accounts.length || "";
  const running = S.sessions.filter(s => s.state === "running").length;
  $("#n-sessions").textContent = running || "";
  renderUpdated();
}
function renderUpdated() {
  if (!S.loadedAt) return;
  const d = Math.round((Date.now() - S.loadedAt) / 1000);
  $("#updated").textContent = "Updated " + (d < 5 ? "just now" : d < 60 ? d + "s ago" : Math.round(d / 60) + "m ago");
}

/* ---------- pages ---------- */
function render() {
  if (!S.status) return;
  COPY.clear();
  const fn = { overview: pageOverview, users: pageUsers, accounts: pageAccounts, usage: pageUsage, sessions: pageSessions }[S.route];
  const page = $("#page");
  const focused = document.activeElement && document.activeElement.id === "search" ? document.activeElement.selectionStart : null;
  page.innerHTML = fn();
  if (focused !== null) { const s = $("#search"); if (s) { s.focus(); s.setSelectionRange(focused, focused); } }
}
const emptyRow = (cols, title, body) => `<tr><td colspan="${cols}"><div class="empty"><b>${title}</b>${body || ""}</div></td></tr>`;

function pageOverview() {
  const st = S.status, h = hostInfo(), t = (S.usage && S.usage.total) || {};
  const disabled = S.users.filter(u => !u.enabled).length;
  const ready = S.accounts.filter(a => a.has_credentials && a.enabled).length;
  const running = S.sessions.filter(s => s.state === "running").length;
  const masked = S.token.length > 8 ? S.token.slice(0, 4) + "••••••" + S.token.slice(-2) : "••••••";
  const q = h.cwd ? "&cwd=" + encodeURIComponent(h.cwd) : "";
  const uri = (tok) => `ra://${h.name}@${h.hostport}?token=${tok}${q}`;
  const addReal = `ra add ${h.name} "${uri(encodeURIComponent(S.token))}"`;
  const addShown = S.revealConnect ? addReal : `ra add ${h.name} "${uri(masked)}"`;
  const agents = st.agents || [];
  return `
  <div class="stats">
    <a class="stat" href="#/users"><div class="k">Users</div><div class="v">${S.users.length}</div><div class="s">${disabled ? disabled + " disabled" : "all enabled"}</div></a>
    <a class="stat" href="#/accounts"><div class="k">Pool accounts</div><div class="v">${S.accounts.length}</div><div class="s">${S.accounts.length ? ready + " ready" : "using the host's own login"}</div></a>
    <a class="stat" href="#/sessions"><div class="k">Running sessions</div><div class="v">${running}</div><div class="s">${S.sessions.length - running} exited</div></a>
    <a class="stat" href="#/usage"><div class="k">Spend · ${periodLabel(S.usagePeriod)}</div><div class="v">${fmtUsd(t.cost_usd)}</div><div class="s">${fmtTok(t.total_tokens)} tokens · ${fmtInt(t.sessions)} sessions</div></a>
  </div>
  <div class="grid-2">
    <section class="panel">
      <div class="panel-head"><h3>Connect from your computer</h3>
        <button class="btn sm" data-act="reveal-connect">${S.revealConnect ? "Hide token" : "Show token"}</button></div>
      <div class="panel-body">
        <ol class="steps">
          <li><div><div class="t">Save this host</div>${cmdBox(addShown, addReal)}
            <div class="small muted" style="margin-top:6px">Uses the token you signed in with. To give someone else access, create a user for them instead.</div></div></li>
          <li><div><div class="t">Run an agent with its hands here</div>${cmdBox(`ra ${h.name} ${h.cwd || "~"}`)}</div></li>
          <li><div><div class="t">Or run the agent here against a local folder</div>${cmdBox(`ra --brain ${h.name} local .`)}</div></li>
          <li><div><div class="t">MCP connector URL</div>${cmdBox(h.url + "/mcp")}</div></li>
        </ol>
      </div>
    </section>
    <section class="panel">
      <div class="panel-head"><h3>Host</h3><span class="badge ok"><span class="dot"></span>online</span></div>
      <div class="panel-body">
        <dl class="kv">
          <dt>Name</dt><dd><b>${esc(h.name)}</b></dd>
          <dt>Workspace</dt><dd class="mono">${esc(h.cwd || "~")}</dd>
          <dt>Public URL</dt><dd class="mono">${esc(h.url)}</dd>
          <dt>Version</dt><dd>${esc(st.version)}</dd>
          <dt>Brain mode</dt><dd>${st.brain ? '<span class="badge ok">enabled</span>' : '<span class="badge">off</span>'}</dd>
          <dt>Agents</dt><dd><div class="chips">${agents.length ? agents.map(a => `<span class="badge accent">${esc(a)}</span>`).join("") : '<span class="muted">none installed</span>'}</div></dd>
        </dl>
      </div>
    </section>
  </div>`;
}

function limitsText(u) {
  const p = [];
  if (u.daily_limit_usd != null) p.push(fmtUsd(u.daily_limit_usd) + "/day");
  if (u.monthly_limit_usd != null) p.push(fmtUsd(u.monthly_limit_usd) + "/mo");
  if (u.daily_limit_tokens != null) p.push(fmtTok(u.daily_limit_tokens) + " tok/day");
  return p.length ? p.join(" · ") : '<span class="muted">no limit</span>';
}
function pageUsers() {
  const q = S.q.toLowerCase();
  const rows = S.users.filter(u => !q || u.id.toLowerCase().includes(q));
  const byUser = (S.usage && S.usage.by_user) || {};
  const body = rows.map(u => {
    const used = byUser[u.id] || {};
    return `<tr>
    <td class="id-cell"><b>${esc(u.id)}</b> ${u.role === "admin" ? '<span class="badge accent">admin</span>' : ""}<div class="sub" title="${esc(absTime(u.created_at))}">created ${ago(u.created_at)}</div></td>
    <td><label class="switch" title="${u.enabled ? "Enabled" : "Disabled"}"><input type="checkbox" data-act="user-enabled" data-id="${esc(u.id)}" ${u.enabled ? "checked" : ""}><span></span></label></td>
    <td>${u.allowed_agents && u.allowed_agents.length ? u.allowed_agents.map(esc).join(", ") : '<span class="muted">any</span>'}</td>
    <td>${u.allow_host_exec ? '<span class="badge warn">allowed</span>' : '<span class="muted">no</span>'}</td>
    <td class="num">${u.max_concurrent}</td>
    <td>${limitsText(u)}</td>
    <td class="num" title="${fmtInt(used.total_tokens)} tokens">${fmtUsd(used.cost_usd)}</td>
    <td class="actions">
      <button class="btn sm" data-act="user-edit" data-id="${esc(u.id)}">Edit</button>
      <button class="btn sm" data-act="user-rotate" data-id="${esc(u.id)}">New token</button>
      <button class="btn sm danger" data-act="user-delete" data-id="${esc(u.id)}">Delete</button>
    </td></tr>`;
  }).join("");
  return `<section class="panel">
    <div class="panel-head">
      <div class="toolbar"><input type="search" id="search" placeholder="Search users" value="${esc(S.q)}"></div>
      <button class="btn primary" data-act="user-new">New user</button>
    </div>
    <div class="table-wrap"><table>
      <thead><tr><th>User</th><th>Enabled</th><th>Agents</th><th>Host shell</th><th class="num">Max sessions</th><th>Limits</th><th class="num">Spend · ${periodLabel(S.usagePeriod)}</th><th></th></tr></thead>
      <tbody>${body || (S.users.length ? emptyRow(8, "No users match your search") : emptyRow(8, "No users yet", '<div>Create a user to give someone their own token, limits and isolated workspace.</div><div style="margin-top:12px"><button class="btn primary" data-act="user-new">New user</button></div>'))}</tbody>
    </table></div></section>`;
}

function pageAccounts() {
  const byAcct = (S.usage && S.usage.by_account) || {};
  const now = Date.now() / 1000;
  const body = S.accounts.map(a => {
    const used = byAcct[a.id] || {};
    const cooling = a.cooldown_until && a.cooldown_until > now;
    const cred = a.has_credentials
      ? '<span class="badge ok">ready</span>'
      : (a.kind === "oauth"
        ? `<span class="badge err">not signed in</span> <button class="btn sm ghost" data-act="acct-login-help" data-id="${esc(a.id)}">How?</button>`
        : '<span class="badge err">no key</span>');
    return `<tr>
    <td class="id-cell"><b>${esc(a.id)}</b><div class="sub" title="${esc(absTime(a.created_at))}">added ${ago(a.created_at)}</div></td>
    <td><span class="badge accent">${esc(a.agent === "*" ? "any agent" : a.agent)}</span></td>
    <td>${a.kind === "api_key" ? "API key" : "OAuth login"}</td>
    <td>${cred}</td>
    <td><div style="display:flex;align-items:center;gap:8px"><label class="switch"><input type="checkbox" data-act="acct-enabled" data-id="${esc(a.id)}" ${a.enabled ? "checked" : ""}><span></span></label>
      ${cooling ? `<span class="badge warn" title="Rate-limited until ${esc(absTime(a.cooldown_until))}">cooling down</span><button class="btn sm ghost" data-act="acct-clear-cooldown" data-id="${esc(a.id)}">Clear</button>` : ""}</div></td>
    <td class="num">${a.weight}</td>
    <td class="num" title="${fmtInt(used.total_tokens)} tokens">${fmtUsd(used.cost_usd)}</td>
    <td class="actions">
      <button class="btn sm" data-act="acct-edit" data-id="${esc(a.id)}">Edit</button>
      <button class="btn sm danger" data-act="acct-delete" data-id="${esc(a.id)}">Delete</button>
    </td></tr>`;
  }).join("");
  return `${S.accounts.length ? "" : '<div class="callout info">The pool is empty, so brain sessions use the agent login already on this host. Add accounts to spread load across several logins or API keys.</div>'}
  <section class="panel">
    <div class="panel-head"><h3>${S.accounts.length} account${S.accounts.length === 1 ? "" : "s"}</h3>
      <button class="btn primary" data-act="acct-new">Add account</button></div>
    <div class="table-wrap"><table>
      <thead><tr><th>Account</th><th>Agent</th><th>Type</th><th>Credentials</th><th>Enabled</th><th class="num">Weight</th><th class="num">Spend · ${periodLabel(S.usagePeriod)}</th><th></th></tr></thead>
      <tbody>${body || emptyRow(8, "No pool accounts", '<div style="margin-top:12px"><button class="btn primary" data-act="acct-new">Add account</button></div>')}</tbody>
    </table></div></section>`;
}

function breakdown(title, map, label) {
  const rows = Object.entries(map || {}).sort((a, b) => (b[1].cost_usd - a[1].cost_usd) || (b[1].total_tokens - a[1].total_tokens));
  const byCost = rows.some(([, v]) => v.cost_usd > 0);
  const max = Math.max(1e-9, ...rows.map(([, v]) => byCost ? v.cost_usd : v.total_tokens));
  const body = rows.map(([k, v]) => `<tr>
    <td><b>${esc(k || "(host default)")}</b></td>
    <td class="num">${fmtInt(v.sessions)}</td><td class="num">${fmtInt(v.turns)}</td>
    <td class="num" title="in ${fmtInt(v.input_tokens)} · out ${fmtInt(v.output_tokens)} · cache ${fmtInt(v.cache_read_tokens + v.cache_write_tokens)}">${fmtTok(v.total_tokens)}</td>
    <td class="num">${fmtUsd(v.cost_usd)}</td>
    <td style="width:22%"><div class="bar"><i style="width:${(100 * (byCost ? v.cost_usd : v.total_tokens) / max).toFixed(1)}%"></i></div></td></tr>`).join("");
  return `<section class="panel"><div class="panel-head"><h3>${title}</h3></div><div class="table-wrap"><table>
    <thead><tr><th>${label}</th><th class="num">Sessions</th><th class="num">Turns</th><th class="num">Tokens</th><th class="num">Cost</th><th>Share</th></tr></thead>
    <tbody>${body || emptyRow(6, "Nothing recorded in this period")}</tbody></table></div></section>`;
}
function pageUsage() {
  const u = S.usage || {}, t = u.total || {};
  const seg = [[1, "24h"], [7, "7 days"], [30, "30 days"], [0, "All time"]]
    .map(([d, l]) => `<button class="${S.usageDays === d ? "on" : ""}" data-act="usage-days" data-days="${d}">${l}</button>`).join("");
  const recent = (u.recent || []).map(r => `<tr>
    <td title="${esc(absTime(r.ts))}">${ago(r.ts)}</td><td>${esc(r.user_id)}</td><td>${esc(r.account_id || "—")}</td>
    <td>${esc(r.agent)}${r.model ? `<div class="small muted">${esc(r.model)}</div>` : ""}</td>
    <td class="num">${fmtInt(r.turns)}</td><td class="num">${fmtTok((r.input_tokens||0)+(r.output_tokens||0)+(r.cache_read_tokens||0)+(r.cache_write_tokens||0))}</td>
    <td class="num">${fmtUsd(r.cost_usd)}</td><td class="num">${fmtDur(r.duration_secs)}</td></tr>`).join("");
  return `<div class="toolbar" style="margin-bottom:16px"><div class="seg">${seg}</div></div>
  <div class="stats">
    <div class="stat"><div class="k">Cost</div><div class="v">${fmtUsd(t.cost_usd)}</div><div class="s">${periodLabel(S.usagePeriod)}</div></div>
    <div class="stat"><div class="k">Tokens</div><div class="v">${fmtTok(t.total_tokens)}</div><div class="s">in ${fmtTok(t.input_tokens)} · out ${fmtTok(t.output_tokens)} · cache ${fmtTok((t.cache_read_tokens||0)+(t.cache_write_tokens||0))}</div></div>
    <div class="stat"><div class="k">Sessions</div><div class="v">${fmtInt(t.sessions)}</div><div class="s">${fmtInt(t.turns)} turns</div></div>
    <div class="stat"><div class="k">Agent time</div><div class="v">${fmtDur(t.duration_secs)}</div><div class="s">summed across sessions</div></div>
  </div>
  ${breakdown("By user", u.by_user, "User")}
  ${breakdown("By account", u.by_account, "Account")}
  ${breakdown("By agent", u.by_agent, "Agent")}
  <section class="panel"><div class="panel-head"><h3>Recent sessions</h3><span class="small muted">latest 50</span></div><div class="table-wrap"><table>
    <thead><tr><th>When</th><th>User</th><th>Account</th><th>Agent</th><th class="num">Turns</th><th class="num">Tokens</th><th class="num">Cost</th><th class="num">Duration</th></tr></thead>
    <tbody>${recent || emptyRow(8, "No sessions recorded in this period")}</tbody></table></div></section>`;
}

function pageSessions() {
  const list = [...S.sessions].sort((a, b) => (a.state === b.state ? 0 : a.state === "running" ? -1 : 1) || b.started_at - a.started_at);
  const body = list.map(s => `<tr>
    <td class="mono" title="${esc(s.session_id)}">${esc(String(s.session_id).slice(0, 12))}${String(s.session_id).length > 12 ? "…" : ""}</td>
    <td><b>${esc(s.user_id)}</b></td><td>${esc(s.account_id || "host default")}</td><td><span class="badge accent">${esc(s.agent)}</span></td>
    <td class="mono small">${esc(s.hand)}:${esc(s.hand_cwd)}</td>
    <td title="${esc(absTime(s.started_at))}">${ago(s.started_at)}</td>
    <td>${s.state === "running" ? (s.attached ? '<span class="badge ok"><span class="dot"></span>running</span>' : '<span class="badge warn">detached</span>') : '<span class="badge">exited</span>'}</td>
    <td class="actions">${s.state === "running" ? `<button class="btn sm danger" data-act="session-kill" data-id="${esc(s.session_id)}">Stop</button>` : ""}</td></tr>`).join("");
  return `<section class="panel"><div class="panel-head"><h3>${list.filter(s => s.state === "running").length} running</h3><span class="small muted">Refreshes every 5 seconds</span></div>
    <div class="table-wrap"><table>
    <thead><tr><th>Session</th><th>User</th><th>Account</th><th>Agent</th><th>Working on</th><th>Started</th><th>State</th><th></th></tr></thead>
    <tbody>${body || emptyRow(8, "No brain sessions right now", `<div>They appear here when someone runs <code>ra --brain ${esc(hostInfo().name)} …</code></div>`)}</tbody></table></div></section>`;
}

/* ---------- user dialogs ---------- */
function userForm(u) {
  const edit = !!u; u = u || { role: "member", max_concurrent: 4, allowed_agents: [], allow_host_exec: false };
  const all = (S.status && S.status.all_agents) || ["claude", "codex", "pi", "opencode", "agy"];
  const n = (v) => v == null ? "" : v;
  openDialog(`<form novalidate>
    <div class="dlg-head"><h3>${edit ? "Edit " + esc(u.id) : "New user"}</h3><p>${edit ? "Changes apply to new sessions." : "They get their own token and an isolated workspace on this host."}</p></div>
    <div class="dlg-body"><div class="form-err hidden"></div>
      <div class="row-2">
        <div class="field"><label>User ID</label><input type="text" name="id" value="${esc(u.id || "")}" ${edit ? "disabled" : "autofocus"} placeholder="alice" spellcheck="false" autocomplete="off"></div>
        <div class="field"><label>Role</label><select name="role"><option value="member" ${u.role !== "admin" ? "selected" : ""}>Member</option><option value="admin" ${u.role === "admin" ? "selected" : ""}>Admin</option></select></div>
      </div>
      <div class="field"><span class="label">Agents allowed</span>
        <div class="agent-picks">${all.map(a => `<label class="check"><input type="checkbox" name="agent" value="${esc(a)}" ${(u.allowed_agents || []).includes(a) ? "checked" : ""}> ${esc(a)}</label>`).join("")}</div>
        <div class="hint">Leave all unchecked to allow every agent.</div></div>
      <div class="row-3">
        <div class="field"><label>Daily limit (USD)</label><input type="number" name="daily_usd" min="0" step="0.5" value="${n(u.daily_limit_usd)}" placeholder="none"></div>
        <div class="field"><label>Monthly limit (USD)</label><input type="number" name="monthly_usd" min="0" step="1" value="${n(u.monthly_limit_usd)}" placeholder="none"></div>
        <div class="field"><label>Daily tokens</label><input type="number" name="daily_tok" min="0" step="1000" value="${n(u.daily_limit_tokens)}" placeholder="none"></div>
      </div>
      <div class="row-2">
        <div class="field"><label>Max concurrent sessions</label><input type="number" name="conc" min="1" step="1" value="${n(u.max_concurrent)}"></div>
        <div class="field"><span class="label">Host shell</span><label class="check" style="height:36px"><input type="checkbox" name="exec" ${u.allow_host_exec ? "checked" : ""}> May run commands on this host</label></div>
      </div>
    </div>
    <div class="dlg-foot"><button type="button" class="btn" data-act="dlg-cancel">Cancel</button><button type="submit" class="btn primary">${edit ? "Save changes" : "Create user"}</button></div>
  </form>`, async (f) => {
    const num = (name, int) => { const v = f.elements[name].value.trim(); if (v === "") return null; const x = int ? parseInt(v, 10) : parseFloat(v); if (isNaN(x) || x < 0) throw new Error("Limits must be positive numbers."); return x; };
    const body = {
      role: f.elements.role.value,
      allowed_agents: [...f.querySelectorAll("input[name=agent]:checked")].map(i => i.value),
      allow_host_exec: f.elements.exec.checked,
      max_concurrent: Math.max(1, num("conc", true) || 1),
      daily_limit_usd: num("daily_usd"), monthly_limit_usd: num("monthly_usd"), daily_limit_tokens: num("daily_tok", true),
    };
    if (edit) {
      await api("PATCH", "/users/" + encodeURIComponent(u.id), body);
      closeDialog(); toast("Saved " + u.id); loadAll(true);
    } else {
      const id = f.elements.id.value.trim();
      if (!ID_RE.test(id)) throw new Error("User ID can use letters, digits, '-', '_' and '.', up to 64 characters.");
      if (S.users.some(x => x.id === id)) throw new Error("A user called " + id + " already exists.");
      const r = await api("POST", "/users", { id, ...body });
      showSecret("User " + r.user.id + " created", r.user.id, r.token, r.connect_uri);
      loadAll(true);
    }
  });
}
function showSecret(title, id, token, uri) {
  const name = hostInfo().name;
  openDialog(`<form>
    <div class="dlg-head"><h3>${esc(title)}</h3><p>Send these to ${esc(id)} over a private channel.</p></div>
    <div class="dlg-body">
      <div class="callout">This token is shown only once. Copy it now: if it is lost, issue a new one.</div>
      <div class="field"><span class="label">Token</span>${cmdBox(token)}</div>
      <div class="field"><span class="label">1. Save the host on their computer</span>${cmdBox(`ra add ${name} "${uri}"`)}</div>
      <div class="field"><span class="label">2. Run an agent on this host against a local folder</span>${cmdBox(`ra --brain ${name} local .`)}</div>
    </div>
    <div class="dlg-foot"><button type="submit" class="btn primary">I have saved it</button></div>
  </form>`, async () => closeDialog(), { locked: true, wide: true });
}

/* ---------- account dialogs ---------- */
function accountForm(a) {
  const edit = !!a;
  const all = (S.status && S.status.all_agents) || ["claude", "codex", "pi", "opencode", "agy"];
  a = a || { agent: "claude", kind: "api_key", weight: 1 };
  openDialog(`<form novalidate>
    <div class="dlg-head"><h3>${edit ? "Edit " + esc(a.id) : "Add pool account"}</h3><p>${edit ? "Leave the key empty to keep the current one." : "Brain sessions pick an enabled account for their agent, weighted by Weight."}</p></div>
    <div class="dlg-body"><div class="form-err hidden"></div>
      <div class="row-2">
        <div class="field"><label>Account ID</label><input type="text" name="id" value="${esc(a.id || "")}" ${edit ? "disabled" : "autofocus"} placeholder="claude-team-1" spellcheck="false" autocomplete="off"></div>
        <div class="field"><label>Agent</label><select name="agent" ${edit ? "disabled" : ""}>${[...all, "*"].map(x => `<option value="${esc(x)}" ${a.agent === x ? "selected" : ""}>${x === "*" ? "Any agent" : esc(x)}</option>`).join("")}</select></div>
      </div>
      ${edit ? "" : `<div class="field"><span class="label">Credential type</span>
        <div class="seg" id="kind-seg"><button type="button" class="${a.kind === "api_key" ? "on" : ""}" data-act="kind" data-kind="api_key">API key</button><button type="button" class="${a.kind === "oauth" ? "on" : ""}" data-act="kind" data-kind="oauth">OAuth login</button></div>
        <input type="hidden" name="kind" value="${esc(a.kind)}"></div>`}
      <div class="field" id="key-field" ${a.kind === "oauth" ? 'style="display:none"' : ""}><label>${edit ? "Replace API key" : "API key"}</label>
        <div class="input-wrap"><input type="password" name="key" id="acct-key" placeholder="${edit ? "unchanged" : "sk-…"}" spellcheck="false" autocomplete="off"><button type="button" class="btn ghost sm" data-act="peek" data-target="acct-key">Show</button></div></div>
      <div class="field" id="oauth-hint" ${a.kind === "oauth" && !edit ? "" : 'style="display:none"'}><div class="hint">After adding, sign in once on the server with <code>ra host account login &lt;agent&gt; &lt;id&gt;</code>.</div></div>
      <div class="field" style="max-width:160px"><label>Weight</label><input type="number" name="weight" min="1" step="1" value="${a.weight}"></div>
    </div>
    <div class="dlg-foot"><button type="button" class="btn" data-act="dlg-cancel">Cancel</button><button type="submit" class="btn primary">${edit ? "Save changes" : "Add account"}</button></div>
  </form>`, async (f) => {
    const weight = Math.max(1, parseInt(f.elements.weight.value || "1", 10) || 1);
    const key = f.elements.key.value.trim();
    if (edit) {
      const body = { weight };
      if (key) body.env = { [(a.env_keys && a.env_keys[0]) || "API_KEY"]: key };
      await api("PATCH", "/accounts/" + encodeURIComponent(a.id), body);
      closeDialog(); toast("Saved " + a.id); loadAll(true);
      return;
    }
    const id = f.elements.id.value.trim(), agent = f.elements.agent.value, kind = f.elements.kind.value;
    if (!ID_RE.test(id)) throw new Error("Account ID can use letters, digits, '-', '_' and '.', up to 64 characters.");
    if (S.accounts.some(x => x.id === id)) throw new Error("An account called " + id + " already exists. Delete it first or pick another ID.");
    if (kind === "api_key" && !key) throw new Error("Paste the API key.");
    await api("POST", "/accounts", { id, agent, kind, api_key: kind === "api_key" ? key : "", weight });
    await loadAll(true);
    if (kind === "oauth") loginHelp(id, agent);
    else { closeDialog(); toast("Added " + id); }
  });
}
function loginHelp(id, agent) {
  openDialog(`<form><div class="dlg-head"><h3>Sign ${esc(id)} in</h3><p>OAuth logins happen in the agent's own CLI, on the server.</p></div>
    <div class="dlg-body"><div class="field"><span class="label">On the host, run</span>${cmdBox(`ra host account login ${agent} ${id}`)}</div>
    <div class="hint">Follow the agent's sign-in prompts. The account shows <b>ready</b> here once credentials are saved.</div></div>
    <div class="dlg-foot"><button type="submit" class="btn primary">Done</button></div></form>`, async () => { closeDialog(); loadAll(true); });
}

/* ---------- actions ---------- */
const findUser = (id) => S.users.find(u => u.id === id);
const findAcct = (id) => S.accounts.find(a => a.id === id);
const ACTIONS = {
  "logout": () => signOut(),
  "refresh": () => loadAll(),
  "dlg-cancel": () => closeDialog(),
  "copy": (el) => copyText(COPY.get(el.dataset.k) || ""),
  "peek": (el) => { const i = document.getElementById(el.dataset.target); i.type = i.type === "password" ? "text" : "password"; el.textContent = i.type === "password" ? "Show" : "Hide"; },
  "reveal-connect": () => { S.revealConnect = !S.revealConnect; render(); },
  "usage-days": async (el) => { S.usageDays = +el.dataset.days; try { await loadUsage(); } catch (e) { toast(e.message, "err"); } },
  "user-new": () => userForm(),
  "user-edit": (el) => userForm(findUser(el.dataset.id)),
  "user-rotate": async (el) => {
    const id = el.dataset.id;
    if (!await confirmDialog({ title: "Issue a new token for " + id + "?", body: "Their current token stops working immediately. Running sessions are not affected.", ok: "Issue new token" })) return;
    try { const r = await api("POST", "/users/" + encodeURIComponent(id) + "/rotate"); showSecret("New token for " + id, id, r.token, r.connect_uri); }
    catch (e) { toast(e.message, "err"); }
  },
  "user-delete": async (el) => {
    const id = el.dataset.id;
    if (!await confirmDialog({ title: "Delete " + id + "?", body: "Their token stops working immediately. Usage history is kept.", ok: "Delete user", danger: true })) return;
    try { await api("DELETE", "/users/" + encodeURIComponent(id)); toast("Deleted " + id); loadAll(true); }
    catch (e) { toast(e.message, "err"); }
  },
  "acct-new": () => accountForm(),
  "acct-edit": (el) => accountForm(findAcct(el.dataset.id)),
  "acct-login-help": (el) => { const a = findAcct(el.dataset.id); if (a) loginHelp(a.id, a.agent); },
  "acct-clear-cooldown": async (el) => {
    try { await api("PATCH", "/accounts/" + encodeURIComponent(el.dataset.id), { cooldown_until: 0 }); toast("Cooldown cleared"); loadAll(true); }
    catch (e) { toast(e.message, "err"); }
  },
  "acct-delete": async (el) => {
    const id = el.dataset.id;
    if (!await confirmDialog({ title: "Delete " + id + "?", body: "New sessions stop using this account. Its saved login or key is removed from the pool.", ok: "Delete account", danger: true })) return;
    try { await api("DELETE", "/accounts/" + encodeURIComponent(id)); toast("Deleted " + id); loadAll(true); }
    catch (e) { toast(e.message, "err"); }
  },
  "kind": (el) => {
    const f = el.closest("form");
    f.querySelectorAll("#kind-seg button").forEach(b => b.classList.toggle("on", b === el));
    f.elements.kind.value = el.dataset.kind;
    f.querySelector("#key-field").style.display = el.dataset.kind === "api_key" ? "" : "none";
    f.querySelector("#oauth-hint").style.display = el.dataset.kind === "oauth" ? "" : "none";
  },
  "session-kill": async (el) => {
    const id = el.dataset.id;
    if (!await confirmDialog({ title: "Stop this session?", body: "The agent process is killed and the user's client is disconnected.", ok: "Stop session", danger: true })) return;
    try { await api("DELETE", "/sessions/" + encodeURIComponent(id)); toast("Session stopped"); loadAll(true); }
    catch (e) { toast(e.message, "err"); }
  },
};
const TOGGLES = {
  "user-enabled": async (el) => {
    const id = el.dataset.id, on = el.checked;
    el.disabled = true;
    try { await api("PATCH", "/users/" + encodeURIComponent(id), { enabled: on }); toast((on ? "Enabled " : "Disabled ") + id); loadAll(true); }
    catch (e) { el.checked = !on; toast(e.message, "err"); }
    finally { el.disabled = false; }
  },
  "acct-enabled": async (el) => {
    const id = el.dataset.id, on = el.checked;
    el.disabled = true;
    try { await api("PATCH", "/accounts/" + encodeURIComponent(id), on ? { enabled: true, cooldown_until: 0 } : { enabled: false }); toast((on ? "Enabled " : "Disabled ") + id); loadAll(true); }
    catch (e) { el.checked = !on; toast(e.message, "err"); }
    finally { el.disabled = false; }
  },
};
document.addEventListener("click", (e) => {
  const el = e.target.closest("[data-act]");
  if (!el || el.tagName === "INPUT" || !ACTIONS[el.dataset.act]) return;
  e.preventDefault();
  ACTIONS[el.dataset.act](el);
});
document.addEventListener("change", (e) => {
  const el = e.target.closest("input[data-act]");
  if (el && TOGGLES[el.dataset.act]) TOGGLES[el.dataset.act](el);
});
document.addEventListener("input", (e) => {
  if (e.target.id === "search") { S.q = e.target.value; render(); }
});
document.addEventListener("keydown", (e) => {
  if (e.key === "/" && S.status && !dlg.open && document.activeElement.tagName !== "INPUT") {
    const s = $("#search"); if (s) { e.preventDefault(); s.focus(); }
  }
});

/* ---------- boot ---------- */
(async function boot() {
  const m = location.hash.match(/(?:^#|&)token=([^&]+)/);
  if (m) {
    tokenStore.set(decodeURIComponent(m[1]), false);
    history.replaceState(null, "", location.pathname + "#/overview");
  }
  S.token = tokenStore.get();
  if (!S.token) return showLogin();
  try { S.status = await api("GET", "/status"); enterApp(); }
  catch (e) {
    const expired = e.status === 401 || e.status === 403;
    if (expired) tokenStore.clear();
    S.token = expired ? "" : S.token;
    showLogin(expired ? "Your saved sign-in is no longer valid." : e.message);
  }
})();
</script>
</body>
</html>
"##;
