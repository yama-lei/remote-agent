//! The terminal picker: choose a recent project, or a machine and then one of
//! its folders; for a recent project, also how to start (new, continue, resume).
//! It draws a few lines in place below the prompt, on stderr.

use std::io::Write;

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal;
use ra_core::agents::{self, Session};
use ra_core::hc::Machine;
use ra_core::transport;
use ra_core::project::{self, Recent};
use ra_core::remote;
use serde_json::Value;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub struct Picked {
    pub machine: String,
    pub cwd: String,
    pub agent: String,
    /// Chosen in the picker; `None` when it did not ask.
    pub session: Option<Session>,
}

#[derive(Clone)]
enum Row {
    Recent(Recent),
    Machine { name: String, cwd: Option<String> },
    Down { name: String, state: String, why: String },
    Open,
    Parent,
    Dir { name: String, git: bool },
    Goto(String),
    Start(Session),
}

struct Listing {
    path: String,
    dirs: Vec<(String, bool)>,
}

#[derive(PartialEq)]
enum Key {
    Up, Down, Left, Right, PgUp, PgDn, Enter, Tab, Esc, Backspace, Clear, Quit,
    Text(char),
    Other,
}

fn fit(text: &str, cols: usize) -> String {
    if text.width() <= cols {
        return text.to_string();
    }
    let (mut out, mut used) = (String::new(), 0);
    for c in text.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > cols.saturating_sub(1) {
            break;
        }
        out.push(c);
        used += w;
    }
    out + "…"
}

/// A line from (text, SGR code) pieces, cut to the terminal's width.
fn paint(parts: &[(String, &str)], cols: usize) -> String {
    let (mut out, mut used) = (String::new(), 0);
    for (text, sgr) in parts {
        if used >= cols {
            break;
        }
        let text = fit(text, cols - used);
        used += text.width();
        if sgr.is_empty() {
            out.push_str(&text);
        } else {
            out.push_str(&format!("\x1b[{sgr}m{text}\x1b[0m"));
        }
    }
    out
}

fn p(text: impl Into<String>, sgr: &'static str) -> (String, &'static str) {
    (text.into(), sgr)
}

/// Lines redrawn in place; the terminal is put back when this is dropped.
struct Screen {
    lines: usize,
}

impl Screen {
    fn new() -> Result<Self, String> {
        #[cfg(windows)]
        let _ = crossterm::ansi_support::supports_ansi();
        terminal::enable_raw_mode().map_err(|e| format!("cannot use this terminal: {e}"))?;
        let s = Screen { lines: 0 };
        s.out("\x1b[?25l");
        Ok(s)
    }

    fn out(&self, text: &str) {
        let mut err = std::io::stderr().lock();
        let _ = err.write_all(text.as_bytes());
        let _ = err.flush();
    }

    fn size(&self) -> (usize, usize) {
        terminal::size().map(|(c, r)| (c as usize, r as usize)).unwrap_or((80, 24))
    }

    fn draw(&mut self, lines: &[String]) {
        let up = if self.lines > 0 { format!("\x1b[{}A", self.lines) } else { String::new() };
        let body: String = lines.iter().map(|l| format!("\x1b[2K{l}\r\n")).collect();
        self.out(&format!("\r{up}{body}\x1b[J"));
        self.lines = lines.len();
    }

    fn key(&self) -> Key {
        loop {
            let Ok(ev) = event::read() else { return Key::Quit };
            let Event::Key(k) = ev else { return Key::Other }; // a resize: draw again
            if k.kind == KeyEventKind::Release {
                continue;
            }
            let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
            return match k.code {
                KeyCode::Char('c') | KeyCode::Char('d') if ctrl => Key::Quit,
                KeyCode::Char('p') if ctrl => Key::Up,
                KeyCode::Char('n') if ctrl => Key::Down,
                KeyCode::Char('u') if ctrl => Key::Clear,
                KeyCode::Char('h') if ctrl => Key::Backspace,
                KeyCode::Char(c) if !ctrl && !c.is_control() => Key::Text(c),
                KeyCode::Up => Key::Up,
                KeyCode::Down => Key::Down,
                KeyCode::Left => Key::Left,
                KeyCode::Right => Key::Right,
                KeyCode::PageUp => Key::PgUp,
                KeyCode::PageDown => Key::PgDn,
                KeyCode::Enter => Key::Enter,
                KeyCode::Tab => Key::Tab,
                KeyCode::Esc => Key::Esc,
                KeyCode::Backspace => Key::Backspace,
                _ => Key::Other,
            };
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.draw(&[]);
        self.out("\x1b[?25h");
        let _ = terminal::disable_raw_mode();
    }
}

struct Picker {
    recent: Vec<Recent>,
    machines: Vec<Machine>,
    agents: Vec<String>,
    agent: String,
    /// A recent project keeps its own agent until Tab.
    agent_chosen: bool,
    /// Started as `ra <machine>`: no first list.
    only: bool,
    ask_session: bool,
    machine: Option<String>,
    listing: Option<Listing>,
    /// A recent project waiting for "new, continue or resume".
    starting: Option<(String, String)>,
    filter: String,
    at: usize,
    note: String,
}

fn parent_of(path: &str) -> (String, String) {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) | None => ("/".into(), trimmed.trim_start_matches('/').into()),
        Some(i) => (trimmed[..i].into(), trimmed[i + 1..].into()),
    }
}

impl Picker {
    fn up(&self, name: &str) -> bool {
        self.machines.iter().any(|m| m.name == name && m.connected())
    }

    // -- rows

    fn start_rows(&self) -> Vec<Row> {
        let words: Vec<&str> = self.filter.split_whitespace().collect();
        let folder = words.iter().find(|w| w.starts_with('/') || w.starts_with('~')).copied();
        let terms: Vec<String> = words.iter().filter(|w| Some(**w) != folder).map(|w| w.to_lowercase()).collect();
        let has = |text: &str| terms.iter().all(|t| text.to_lowercase().contains(t));
        let mut rows = vec![];
        for r in &self.recent {
            if self.up(&r.machine) && has(&format!("{}:{}", r.machine, r.cwd))
                && folder.is_none_or(|f| r.cwd.contains(f.trim_start_matches('~'))) {
                rows.push(Row::Recent(r.clone()));
            }
        }
        for m in &self.machines {
            if has(&m.name) {
                rows.push(if m.connected() {
                    Row::Machine { name: m.name.clone(), cwd: folder.map(str::to_string) }
                } else {
                    let state = if m.state.is_empty() { "down".to_string() } else { m.state.clone() };
                    Row::Down { name: m.name.clone(), why: if m.why.is_empty() { state.clone() } else { m.why.clone() }, state }
                });
            }
        }
        rows
    }

    fn browse_rows(&self, listing: &Listing) -> Vec<Row> {
        let f = self.filter.trim();
        if f.starts_with('/') || f.starts_with('~') {
            return vec![Row::Goto(f.to_string())];
        }
        let dir = |(name, git): &(String, bool)| Row::Dir { name: name.clone(), git: *git };
        if !f.is_empty() {
            let low = f.to_lowercase();
            let mut hit: Vec<&(String, bool)> = listing.dirs.iter()
                .filter(|(n, _)| n.to_lowercase().contains(&low) && (f.starts_with('.') || !n.starts_with('.')))
                .collect();
            hit.sort_by_key(|(n, _)| !n.to_lowercase().starts_with(&low));
            return hit.into_iter().map(dir).collect();
        }
        let mut rows = vec![Row::Open];
        if listing.path != "/" {
            rows.push(Row::Parent);
        }
        rows.extend(listing.dirs.iter().filter(|(n, _)| !n.starts_with('.')).map(dir));
        rows
    }

    fn rows(&self) -> Vec<Row> {
        if self.starting.is_some() {
            let mut rows = vec![Row::Start(Session::New), Row::Start(Session::Continue)];
            if agents::can_resume(&self.agent) {
                rows.push(Row::Start(Session::Resume));
            }
            return rows;
        }
        match &self.listing {
            Some(listing) => self.browse_rows(listing),
            None => self.start_rows(),
        }
    }

    // -- moves

    fn load(&mut self, screen: &mut Screen, path: &str, select: Option<&str>) -> bool {
        let machine = self.machine.clone().unwrap_or_default();
        self.note.clear();
        self.render(screen, Some(&format!("reading {machine}:{path} …")));
        let got = remote::list_dirs(&machine, path);
        if let Some(e) = got.get("error").and_then(Value::as_str) {
            self.note = e.to_string();
            return false;
        }
        let dirs = got["dirs"].as_array().map(|list| list.iter()
            .map(|d| (d["name"].as_str().unwrap_or("").to_string(), d["git"].as_bool().unwrap_or(false)))
            .collect()).unwrap_or_default();
        let listing = Listing { path: got["path"].as_str().unwrap_or("/").to_string(), dirs };
        self.filter.clear();
        self.at = select.and_then(|name| self.browse_rows(&listing).iter()
            .position(|r| matches!(r, Row::Dir { name: n, .. } if n == name))).unwrap_or(0);
        self.listing = Some(listing);
        true
    }

    fn parent(&mut self, screen: &mut Screen) {
        let Some(path) = self.listing.as_ref().map(|l| l.path.clone()) else { return };
        if path != "/" {
            let (dir, name) = parent_of(&path);
            self.load(screen, &dir, Some(&name));
        }
    }

    fn picked(&self, machine: &str, cwd: &str, session: Option<Session>) -> Picked {
        Picked { machine: machine.into(), cwd: cwd.into(), agent: self.agent.clone(), session }
    }

    /// Act on a row; returns the choice when it is complete.
    fn choose(&mut self, screen: &mut Screen, row: Row) -> Option<Picked> {
        match row {
            Row::Recent(r) => {
                if !self.agent_chosen && self.agents.contains(&r.agent) {
                    self.agent = r.agent.clone();
                }
                if !self.ask_session {
                    return Some(self.picked(&r.machine, &r.cwd, None));
                }
                self.starting = Some((r.machine, r.cwd));
                self.filter.clear();
                self.at = 0;
            }
            Row::Start(session) => {
                let (machine, cwd) = self.starting.clone()?;
                return Some(self.picked(&machine, &cwd, Some(session)));
            }
            Row::Down { name, why, .. } => self.note = format!("{name} is not connected: {why}"),
            Row::Machine { name, cwd } => {
                self.machine = Some(name);
                if !self.load(screen, cwd.as_deref().unwrap_or("~"), None) {
                    self.machine = None;
                }
            }
            Row::Open => {
                let path = self.listing.as_ref()?.path.clone();
                return Some(self.picked(&self.machine.clone()?, &path, None));
            }
            Row::Parent => self.parent(screen),
            Row::Dir { name, .. } => {
                let base = self.listing.as_ref()?.path.trim_end_matches('/').to_string();
                self.load(screen, &format!("{base}/{name}"), None);
            }
            Row::Goto(path) => {
                self.load(screen, &path, None);
            }
        }
        None
    }

    // -- drawing

    fn line(&self, row: &Row, selected: bool, cols: usize) -> String {
        let name = if selected { "1" } else { "" };
        let bold = "1";
        let mut parts = vec![if selected { p("❯ ", "1;36") } else { p("  ", "") }];
        match row {
            Row::Recent(r) => parts.extend([
                p("● ", "36"), p(&r.machine, bold), p(format!("  {}", r.cwd), ""),
                p(format!("   {} · {}", r.agent, project::ago(r.at)), "2")]),
            Row::Machine { name: m, cwd } => parts.extend([
                p("+ ", "2"), p(m, bold),
                p(format!("  {}", cwd.as_deref().unwrap_or("choose a folder")), "2")]),
            Row::Down { name: m, state, .. } => parts.extend([
                p("✗ ", "31"), p(m, "2"), p(format!("  {state}"), "2")]),
            Row::Open => parts.extend([
                p("✓ ", "32"), p("Open this folder", bold),
                p(format!("  {}", self.listing.as_ref().map(|l| l.path.as_str()).unwrap_or("")), "2")]),
            Row::Parent => parts.extend([p("← ", "2"), p("..", name), p("  up one folder", "2")]),
            Row::Goto(path) => parts.extend([p("→ ", "36"), p(format!("Go to {path}"), name)]),
            Row::Dir { name: d, git } => parts.extend([
                p("  ", ""), p(format!("{d}/"), name), p(if *git { "  git" } else { "" }, "33")]),
            Row::Start(s) => parts.extend(match s {
                Session::New => [p("+ ", "32"), p("New session", bold), p("", "")],
                Session::Continue => [p("↻ ", "36"), p("Continue last", bold),
                                      p("  the project's last conversation", "2")],
                Session::Resume => [p("≡ ", "36"), p("Resume…", bold),
                                    p(format!("  choose from {}'s list", self.agent), "2")],
            }),
        }
        paint(&parts, cols)
    }

    fn render(&mut self, screen: &mut Screen, busy: Option<&str>) {
        let (cols, lines) = screen.size();
        let cols = cols.saturating_sub(1).max(20);
        let room = lines.saturating_sub(6).clamp(3, 14);
        let rows = if busy.is_some() { vec![] } else { self.rows() };
        self.at = self.at.min(rows.len().saturating_sub(1));
        let top = if self.at >= room { (self.at + 1 - room).min(rows.len().saturating_sub(room)) } else { 0 };
        let title = match (&self.starting, &self.listing) {
            (Some((m, cwd)), _) => format!("{m}:{cwd}"),
            (_, Some(l)) => format!("{}:{}", self.machine.as_deref().unwrap_or(""), l.path),
            _ => "Remote project".to_string(),
        };
        let mut head = vec![p(title, "1"), p("   ", "")];
        head.extend(self.agents.iter().map(|a| p(format!(" {a} "), if *a == self.agent { "7;36" } else { "2" })));
        let hint = if !self.filter.is_empty() || self.starting.is_some() {
            ""
        } else if self.listing.is_some() {
            "type to filter, or a path like ~/src"
        } else {
            "type to filter; a word like ~/api is a folder"
        };
        let mut out = vec![paint(&head, cols)];
        if self.starting.is_none() {
            out.push(paint(&[p("> ", "36"), p(&self.filter, ""), p("▏", "36"), p(hint, "2")], cols));
        }
        if let Some(busy) = busy {
            out.push(paint(&[p(format!("  {busy}"), "2")], cols));
        } else if rows.is_empty() {
            out.push(paint(&[p(if !self.filter.is_empty() || self.listing.is_some() {
                "  Nothing matches."
            } else {
                "  No machines. Add one with: hc machine add user@host"
            }, "2")], cols));
        }
        for (i, row) in rows.iter().enumerate().skip(top).take(room) {
            out.push(self.line(row, i == self.at, cols));
        }
        if rows.len() > room {
            out.push(paint(&[p(format!("  {}/{}", self.at + 1, rows.len()), "2")], cols));
        }
        if !self.note.is_empty() {
            out.push(paint(&[p(format!("  {}", self.note), "31")], cols));
        }
        let mut keys = String::from("↑↓ move · Enter choose · ");
        if self.listing.is_some() && self.starting.is_none() {
            keys.push_str("← up · → into · ");
        }
        if self.agents.len() > 1 {
            keys.push_str("Tab agent · ");
        }
        let back = self.starting.is_some() || (self.listing.is_some() && !self.only);
        keys.push_str(if back { "Esc back" } else { "Esc quit" });
        out.push(paint(&[p(keys, "2")], cols));
        screen.draw(&out);
    }

    fn run(&mut self, screen: &mut Screen) -> Result<Option<Picked>, String> {
        if self.only && !self.load(screen, "~", None) {
            return Err(format!("{}: {}", self.machine.as_deref().unwrap_or(""), self.note));
        }
        loop {
            self.render(screen, None);
            let key = screen.key();
            let rows = self.rows();
            let row = rows.get(self.at).cloned();
            if key != Key::Other {
                self.note.clear();
            }
            match key {
                Key::Quit => return Ok(None),
                Key::Text(c) if self.starting.is_none() => {
                    self.filter.push(c);
                    self.at = 0;
                }
                Key::Backspace => {
                    if self.filter.pop().is_some() {
                        self.at = 0;
                    } else if self.starting.take().is_some() {
                        self.at = 0;
                    } else if self.listing.is_some() {
                        self.parent(screen);
                    }
                }
                Key::Clear => {
                    self.filter.clear();
                    self.at = 0;
                }
                Key::Up | Key::Down if !rows.is_empty() => {
                    let step = if key == Key::Down { 1 } else { rows.len() - 1 };
                    self.at = (self.at + step) % rows.len();
                }
                Key::PgUp => self.at = self.at.saturating_sub(10),
                Key::PgDn => self.at = (self.at + 10).min(rows.len().saturating_sub(1)),
                Key::Tab => {
                    let i = self.agents.iter().position(|a| *a == self.agent).unwrap_or(0);
                    self.agent = self.agents[(i + 1) % self.agents.len()].clone();
                    self.agent_chosen = true;
                }
                Key::Left if self.listing.is_some() && self.starting.is_none() => self.parent(screen),
                Key::Right => {
                    if let Some(row @ (Row::Dir { .. } | Row::Machine { .. } | Row::Goto(_))) = row {
                        self.choose(screen, row);
                    }
                }
                Key::Enter => {
                    if let Some(done) = row.and_then(|row| self.choose(screen, row)) {
                        return Ok(Some(done));
                    }
                }
                Key::Esc => {
                    if !self.filter.is_empty() {
                        self.filter.clear();
                        self.at = 0;
                    } else if self.starting.take().is_some() {
                        self.at = 0;
                    } else if self.listing.is_some() && !self.only {
                        self.listing = None;
                        self.machine = None;
                    } else {
                        return Ok(None);
                    }
                }
                _ => {}
            }
        }
    }
}

/// Run the picker. `Ok(None)` when the person backed out.
pub fn pick(agent: &str, agent_fixed: bool, machine: Option<&str>, ask_session: bool)
            -> Result<Option<Picked>, String> {
    let machines = transport::machines()?;
    let mut agents: Vec<String> = agents::installed().iter().map(|a| a.to_string()).collect();
    if agents.is_empty() {
        agents.push("claude".into());
    }
    let agent = if agents.iter().any(|a| a == agent) { agent.to_string() } else { agents[0].clone() };
    let mut picker = Picker {
        recent: project::load_recent(),
        machines,
        agents,
        agent,
        agent_chosen: agent_fixed,
        only: machine.is_some(),
        ask_session,
        machine: machine.map(str::to_string),
        listing: None,
        starting: None,
        filter: String::new(),
        at: 0,
        note: String::new(),
    };
    let mut screen = Screen::new()?;
    picker.run(&mut screen)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_fit_the_terminal() {
        assert_eq!(fit("abcdef", 4), "abc…");
        assert_eq!(fit("中文目录", 5), "中文…");
        assert_eq!(paint(&[p("ab", "1"), p("cdef", "")], 4), "\x1b[1mab\x1b[0mc…");
        assert_eq!(parent_of("/a/b"), ("/a".to_string(), "b".to_string()));
        assert_eq!(parent_of("/a"), ("/".to_string(), "a".to_string()));
    }
}
