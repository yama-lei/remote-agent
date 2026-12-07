// The + menu, with rows for remote-agent projects (a fork of Herdr's `new-menu`).
//
// In a space on another machine it adds "Local <agent> → <machine>": the agent runs
// on this computer, through `ra`, with its hands on the folder the focused pane is in.
// A space lives on one machine, so this opens a new space here.
//
// In a local space whose focused pane is in a project folder `ra` made (one with
// `.ra/project.json`) it adds, as new tabs of that space:
//   Terminal on <machine>        a shell there, in the project's folder
//   Local <agent> → <machine>    the agent here, through `ra`
//   <agent> on <machine>         the agent running there
// Everything else is Herdr's menu.

import { View, div, svg, image } from "gpui-kit";
import { h_flex, v_flex } from "gpui-base";
import { theme, spaces, panes, knownAgents, run, exec, home, readTextFile, openOverlay, closeOverlay, props, window, keys, shared, setShared } from "herdr";

const RA = "ra"; // on PATH; see the README's install step
// The last agents each machine reported, shown at once while knownAgents() checks again.
const KNOWN = "new-menu.agents";
const ROW = 31;

function shortcut(name) {
  const k = keys().find(b => b.section === "global" && b.action === name);
  if (!k?.keys.trim()) return "";
  const mac = window()?.platform === "macos";
  const names = mac ? { ctrl: "⌃", alt: "⌥", shift: "⇧", cmd: "⌘", fn: "fn" } : { ctrl: "Ctrl", alt: "Alt", shift: "Shift", cmd: "Super", fn: "Fn" };
  const alias = { secondary: mac ? "cmd" : "ctrl", super: "cmd", win: "cmd" };
  return k.keys.trim().split(/\s+/).map(stroke => {
    const parts = stroke.split("-");
    let key = parts.pop();
    if (key === "") { key = "-"; parts.pop(); }
    const held = new Set(parts.map(m => alias[m.toLowerCase()] ?? m.toLowerCase()));
    if (/^[A-Z]$/.test(key)) held.add("shift");
    const label = key.length === 1 ? key.toUpperCase() : key[0].toUpperCase() + key.slice(1).toLowerCase();
    return [...Object.keys(names).filter(m => held.has(m)).map(m => names[m]), label].join(mac ? "" : "+");
  }).join(" ");
}

// The project `ra` made that holds `folder`: { machine, cwd, agent }, or null.
async function projectOf(folder) {
  for (let dir = folder; dir; ) {
    try {
      const got = JSON.parse(await readTextFile(`${dir}/.ra/project.json`));
      if (got.machine && got.cwd) return got;
    } catch {}
    const cut = Math.max(dir.lastIndexOf("/"), dir.lastIndexOf("\\"));
    if (cut <= 0) return null;
    dir = dir.slice(0, cut);
  }
  return null;
}

const leaf = (path) => path.replace(/\/+$/, "").split("/").pop() || "/";

export default class RaNewMenu extends View {
  init(_props, cx) {
    const space = spaces().find(s => s.active);
    const machine = space?.machine ?? null;
    const cwd = panes().find(p => p.focused)?.cwd ?? null;
    const where = machine ?? "";
    this.agents = shared(KNOWN)?.[where] ?? [];
    this.ra = [];        // agents `ra` can start here
    this.there = [];     // agents installed on the project's machine
    this.targetKind = "hc";
    this.target = machine && cwd ? { machine, cwd, remoteSpace: true } : null;
    this.handle = cx.focus_handle();
    this.handle.focus();
    cx.spawn(async cx => {
      try {
        this.agents = await knownAgents({ on: machine });
        setShared(KNOWN, { ...shared(KNOWN), [where]: this.agents });
      }
      catch { this.failed = true; }
      cx.notify();
    });
    cx.spawn(async cx => {
      if (!machine && cwd) {
        const p = await projectOf(cwd);
        if (p) this.target = { machine: p.machine, cwd: p.cwd, agent: p.agent };
      }
      if (!this.target) return;
      cx.notify();
      try {
        const got = JSON.parse((await exec(RA, ["ls", "--json"])).stdout);
        const own = this.target.agent;
        this.ra = (got.agents ?? []).sort((a, b) => (b === own) - (a === own));
        const info = (got.machines ?? []).find((m) => m.name === this.target.machine);
        this.targetKind = info?.kind ?? "hc";
      } catch { this.noRa = true; }
      cx.notify();
      if (this.target.remoteSpace || this.targetKind !== "hc") return;
      try {
        this.there = (await knownAgents({ on: this.target.machine })).filter(a => a.installed);
      } catch {}
      cx.notify();
    });
  }
  row(id, icon, name, action, hint = "", enabled = true) {
    const t = theme();
    return h_flex().id(id).h(ROW).px(9).gap(10).rounded(7).items_center().flex_none()
      .text_color(enabled ? t.foreground : t.dim).when(enabled, el => el.hover(s => s.bg(t.selected)))
      .on_click(() => { if (enabled) { closeOverlay(props().overlay); action(); } })
      .child(icon).child(div().flex_1().truncate().child(name)).child(div().flex_none().text_size(11).text_color(t.dim).child(hint));
  }
  // The rows for the remote project this space belongs to.
  remote(space) {
    const g = this.target;
    if (!g) return [];
    const t = theme();
    const mark = (text, color = t.accent) => div().w(14).flex_none().text_color(color).child(text);
    const out = [];
    const local = (agent) => g.remoteSpace
      // A space is on one machine, so the local agent gets a space on this computer.
      ? run("space.new", { name: `${g.machine}:${leaf(g.cwd)}`, folder: home(), machine: "", argv: [RA, "-a", agent, g.machine, g.cwd] })
      : run("tab.new", { name: `${agent} → ${g.machine}`, space: space?.id, argv: [RA, "-a", agent, g.machine, g.cwd] });
    if (!g.remoteSpace && this.targetKind === "hc") {
      out.push(this.row("ra-shell", svg("icons/shell.svg").size(14), `Terminal on ${g.machine}`,
        () => run("tab.new", { name: g.machine, space: space?.id, argv: ["hc", "run", "--on", g.machine, "--cwd", g.cwd, "--rm"] }), leaf(g.cwd)));
    }
    for (const a of this.ra) {
      out.push(this.row(`ra-local-${a}`, mark("⇄"), `Local ${a} → ${g.machine}`, () => local(a), g.remoteSpace ? "new space" : ""));
    }
    if (this.noRa) out.push(this.row("ra-missing", mark("×", t.blocked), "`ra` is not installed", () => {}, "run install.sh", false));
    for (const a of this.there) {
      out.push(this.row(`ra-there-${a.key}`, a.tint ? svg(a.icon).size(14).text_color(t.foreground) : image(a.icon).size(14), `${a.name} on ${g.machine}`,
        () => run("tab.new", { name: `${a.name} @ ${g.machine}`, space: space?.id, argv: ["hc", "run", "--on", g.machine, "--cwd", g.cwd, "--rm", "--", ...a.run] })));
    }
    return out;
  }
  render() {
    const t = theme();
    const space = spaces().find(s => s.active);
    const installed = this.agents.filter(a => a.installed);
    const choices = [...installed, ...this.agents.filter(a => !a.installed).slice(0, 2)];
    const remote = this.remote(space);
    const head = (text) => div().px(9).pt(8).pb(4).flex_none().text_size(11).text_color(t.dim).truncate().child(text);
    const height = 167 + Math.max(1, choices.length) * ROW + (remote.length ? 30 + remote.length * ROW : 0);
    return v_flex().min_h(0).w_full().h(Math.min(540, height)).bg(t.popover).p(5).text_size(12.8)
      .id("ra-new-menu").track_focus(this.handle)
      .on_key_down((e) => {
        if (e.modifiers.control || e.modifiers.platform || e.modifiers.alt) return;
        const agent = /^[1-9]$/.test(e.key) ? installed[Number(e.key) - 1] : null;
        if (!agent) return;
        closeOverlay(props().overlay);
        run("tab.new", { name: agent.name, space: space?.id, argv: agent.run });
      })
      .child(this.row("terminal", svg("icons/shell.svg").size(14), "Terminal", () => run("tab.new", { space: space?.id }), shortcut("tab.new")))
      .child(v_flex().flex_1().min_h(0).overflow_y_scrollbar()
        .when(remote.length > 0, el => el.child(head(`Remote project  ${this.target.machine}:${this.target.cwd}`)).children(remote))
        .child(head("Start an agent"))
        .children(choices.map((a, i) => this.row(a.key, a.tint ? svg(a.icon).size(14).text_color(t.foreground) : image(a.icon).size(14), a.name,
          () => run("tab.new", { name: a.name, space: space?.id, argv: a.run }), a.installed ? (i < 9 ? String(i + 1) : "") : "not installed", a.installed)))
        .when(this.agents.length === 0, el => el.child(div().px(9).py(6).text_color(t.dim).child(this.failed ? "Could not load agents" : "Checking installed agents…"))))
      .child(div().h(1).mx(4).my(5).flex_none().bg(t.border))
      .child(this.row("space", div().w(14).child("+"), "New space", () => run("space.new"), shortcut("space.new")))
      .child(this.row("worktree", svg("mods/workspace-chrome/branch.svg").size(14), "New worktree…", () => openOverlay({ mod: "worktree", kind: "dialog", width: 460, height: 280, props: { space: space?.id, folder: panes().find(p => p.focused)?.cwd, action: "new" } }), "", Boolean(space)))
      .child(this.row("worktree-open", svg("mods/workspace-chrome/branch.svg").size(14), "Open worktree…", () => openOverlay({ mod: "worktree", kind: "dialog", width: 560, height: 480, props: { space: space?.id, folder: panes().find(p => p.focused)?.cwd, action: "open" } }), "", Boolean(space)));
  }
}
