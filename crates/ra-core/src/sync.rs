//! Making a remote project's local folder: the marker, every agent's MCP
//! settings, the generated instructions, and copies of the project's skills,
//! commands and agents.
//!
//! The local copies are generated: each sync replaces them, and nothing is
//! written back to the machine.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use base64::Engine;
use serde_json::{json, Value};

use crate::project::{self, write_file, Marker};
use crate::{agents, transport};

pub const INSTRUCTION_FILES: [&str; 4] = ["CLAUDE.md", ".claude/CLAUDE.md", "AGENTS.md", "GEMINI.md"];
const SKILL_ROOTS: [&str; 2] = [".claude/skills", ".agents/skills"];
const WHOLE_DIRS: [&str; 2] = [".claude/commands", ".claude/agents"];
/// Files named in a skill's note before the rest are counted.
pub const MAX_LISTED: usize = 30;
const MAX_FILE: u64 = 2_000_000;

/// One exec: the archive on stdout, each skill's file list on stderr.
pub(crate) const SYNC_SCRIPT: &str = r##"shopt -s nullglob
{
for s in .claude/skills/*/ .agents/skills/*/; do
  s=${s%/}
  [ -f "$s/SKILL.md" ] || continue
  echo "# $s"
  (cd "$s" && find -L . -name .git -prune -o -type f -print 2>/dev/null | head -n 2000)
done
} >&2
f=(.claude/skills/*/SKILL.md .agents/skills/*/SKILL.md)
for d in .claude/commands .claude/agents; do [ -d "$d" ] && f+=("$d"); done
[ ${#f[@]} -gt 0 ] && tar czhf - "${f[@]}" 2>/dev/null
true"##;

/// The instructions an agent reads in the local folder.
pub fn context_md(machine: &str, cwd: &str, texts: &[Option<String>]) -> String {
    let mut parts = vec![format!(
"# Remote project: {machine}:{cwd}

This session works on the machine `{machine}` in `{cwd}`, through the
`mcp__remote__*` tools (Bash, BashOutput, Read, Write, Edit, Grep, Glob, Worker).

- The project's files and commands are on `{machine}`. The local folder this
  session started in is only a launch point: the project is not in it.
- Any built-in shell, file or patch tool you have besides `mcp__remote__*` acts
  on the user's own computer, not on `{machine}`. Do the project's work with
  `mcp__remote__*` only.
- Paths are paths on `{machine}`; relative ones start at `{cwd}`.
- For a file or command on the user's own computer (for example a memory
  directory), pass `machine: \"local\"` to the same tools.
- Each Bash call starts in `{cwd}`; a `cd` does not carry over to the next call.
- Run anything slow with `run_in_background` and follow it with BashOutput. It
  keeps running if the connection drops.
- Undo and rewind do not restore remote files. Rely on git on `{machine}`.
- Web tools, skills and subagents run on the user's computer, with its network.
- Only each skill's SKILL.md is copied here; its other files stay on `{machine}`.
")];
    let mut seen: Vec<&str> = vec![];
    for (path, text) in INSTRUCTION_FILES.iter().zip(texts) {
        if let Some(text) = text.as_deref().filter(|t| !t.trim().is_empty()) {
            if !seen.contains(&text) {
                seen.push(text);
                parts.push(format!("# Project instructions from {machine}:{cwd}/{path}\n\n{text}"));
            }
        }
    }
    parts.join("\n")
}

/// The two lines put at the top of a copied SKILL.md: where the skill really
/// is, and what is in it.
pub fn skill_note(machine: &str, cwd: &str, skill_dir: &str, files: &[String]) -> String {
    let mut files: Vec<&str> = files.iter().map(String::as_str).collect();
    files.sort_by_key(|f| (*f != "SKILL.md", f.to_string()));
    if files.is_empty() {
        files.push("SKILL.md");
    }
    let mut list = files.iter().take(MAX_LISTED).copied().collect::<Vec<_>>().join("  ");
    if files.len() > MAX_LISTED {
        list.push_str(&format!("  … and {} more", files.len() - MAX_LISTED));
    }
    format!("> Remote skill at {machine}:{}/{skill_dir}/ (use mcp__remote__* tools):\n> {list}",
            cwd.trim_end_matches('/'))
}

/// Put a note on the first line of a skill's body, after its front matter.
pub fn insert_note(skill_md: &str, note: &str) -> String {
    let mut offset = 0;
    let mut lines = skill_md.split_inclusive('\n');
    if lines.next().map(str::trim_end) == Some("---") {
        let mut at = skill_md.find('\n').map(|i| i + 1).unwrap_or(skill_md.len());
        for line in lines {
            at += line.len();
            if line.trim_end() == "---" {
                offset = at;
                break;
            }
        }
    }
    let (head, body) = skill_md.split_at(offset);
    let head = if head.is_empty() || head.ends_with('\n') { head.to_string() } else { format!("{head}\n") };
    let gap = if head.is_empty() { "" } else { "\n" };
    format!("{head}{gap}{note}\n\n{}", body.trim_start_matches(['\r', '\n']))
}

/// `# <skill dir>` headers followed by `./file` lines, as the sync script prints them.
pub(crate) fn parse_listing(text: &str) -> HashMap<String, Vec<String>> {
    let mut all: HashMap<String, Vec<String>> = HashMap::new();
    let mut current = None;
    for line in text.lines() {
        if let Some(dir) = line.strip_prefix("# ") {
            current = Some(dir.to_string());
            all.entry(dir.to_string()).or_default();
        } else if let (Some(dir), Some(file)) = (&current, line.strip_prefix("./")) {
            all.get_mut(dir).unwrap().push(file.to_string());
        }
    }
    all
}

/// The skill folder a path is the SKILL.md of, if it is one.
fn skill_dir_of(path: &str) -> Option<&str> {
    let dir = path.strip_suffix("/SKILL.md")?;
    let root = SKILL_ROOTS.iter().find(|r| dir.starts_with(&format!("{r}/")))?;
    (!dir[root.len() + 1..].contains('/')).then_some(dir)
}

fn wanted(path: &str) -> bool {
    skill_dir_of(path).is_some() || WHOLE_DIRS.iter().any(|d| path.starts_with(&format!("{d}/")))
}

/// Unpack the archive into the local folder: only plain files, only under the
/// synced folders. Returns how many skills were copied.
fn unpack(archive: &[u8], shadow: &Path, machine: &str, cwd: &str,
          listing: &HashMap<String, Vec<String>>) -> Result<usize, String> {
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    let mut skills = 0;
    for entry in tar.entries().map_err(|e| e.to_string())? {
        let mut entry = entry.map_err(|e| e.to_string())?;
        if !entry.header().entry_type().is_file() || entry.size() > MAX_FILE {
            continue;
        }
        let path = entry.path().map_err(|e| e.to_string())?.into_owned();
        if !path.components().all(|c| matches!(c, Component::Normal(_))) {
            continue;
        }
        let Some(rel) = path.to_str().map(|p| p.replace('\\', "/")) else { continue };
        if !wanted(&rel) {
            continue;
        }
        let mut data = Vec::new();
        entry.read_to_end(&mut data).map_err(|e| e.to_string())?;
        if let Some(dir) = skill_dir_of(&rel) {
            let files = listing.get(dir).cloned().unwrap_or_default();
            let text = insert_note(&String::from_utf8_lossy(&data), &skill_note(machine, cwd, dir, &files));
            data = text.into_bytes();
            skills += 1;
        }
        let to = shadow.join(&path);
        if let Some(dir) = to.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        std::fs::write(&to, data).map_err(|e| format!("{}: {e}", to.display()))?;
    }
    Ok(skills)
}

fn listing_from_json(v: Option<&Value>) -> HashMap<String, Vec<String>> {
    let Some(obj) = v.and_then(Value::as_object) else { return HashMap::new() };
    obj.iter().map(|(k, val)| {
        let files = val.as_array().map(|arr| {
            arr.iter().filter_map(Value::as_str).map(str::to_string).collect()
        }).unwrap_or_default();
        (k.clone(), files)
    }).collect()
}

fn apply_pack(pack: &Value, machine: &str, cwd: &str, shadow: &Path) -> Result<usize, String> {
    let data = pack.get("archive").and_then(Value::as_str).unwrap_or("");
    for dir in SKILL_ROOTS.iter().chain(&WHOLE_DIRS) {
        let _ = std::fs::remove_dir_all(shadow.join(dir));
    }
    if data.is_empty() {
        return Ok(0);
    }
    let bytes = base64::engine::general_purpose::STANDARD.decode(data)
        .map_err(|e| format!("invalid sync archive: {e}"))?;
    let listing = listing_from_json(pack.get("listing"));
    unpack(&bytes, shadow, machine, cwd, &listing)
}

/// Replace the local copies of the project's skills, commands and agents.
/// When the machine cannot be asked, the copies from last time stay.
pub fn sync_agent_dirs(machine: &str, cwd: &str, shadow: &Path) -> Result<usize, String> {
    let t = transport::one_shot(machine)?;
    let pack = t.call("sync_pack", json!({ "cwd": cwd }), 90)?;
    apply_pack(&pack, machine, cwd, shadow)
}

/// Make (or refresh) the local folder for `machine:cwd` and return it. `cwd` is
/// absolute. Problems copying skills are returned as warnings: the agent can
/// still start without them.
pub fn prepare(machine: &str, cwd: &str, agent: &str) -> Result<(PathBuf, Vec<String>), String> {
    let shadow = project::shadow_dir(machine, cwd);
    let io = |e: std::io::Error| format!("{}: {e}", shadow.display());
    project::write_marker(&shadow, &Marker { machine: machine.into(), cwd: cwd.into(), agent: agent.into() })
        .map_err(io)?;
    agents::write_configs(&shadow, machine, cwd).map_err(io)?;
    let mut warnings = vec![];
    let mut texts: Vec<Option<String>> = vec![None; INSTRUCTION_FILES.len()];
    match transport::one_shot(machine).and_then(|t| t.call("sync_pack", json!({ "cwd": cwd }), 90)) {
        Ok(pack) => {
            if let Err(e) = apply_pack(&pack, machine, cwd, &shadow) {
                warnings.push(format!("could not copy the remote project's skills: {e}"));
            }
            if let Some(arr) = pack.get("instructions").and_then(Value::as_array) {
                texts = arr.iter().map(|v| v.as_str().map(str::to_string)).collect();
            }
        }
        Err(e) => {
            warnings.push(format!("could not copy the remote project's skills: {e}"));
        }
    }
    let text = context_md(machine, cwd, &texts);
    // Claude Code reads the first; Codex, pi, opencode and agy the second.
    for name in ["CLAUDE.md", "AGENTS.md"] {
        write_file(&shadow.join(name), &text).map_err(io)?;
    }
    Ok((shadow, warnings))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn note_lists_the_skill_folder() {
        let files = crate::sv!["scripts/run.sh", "SKILL.md", "references/api.md"];
        assert_eq!(skill_note("a100", "/srv/api/", ".claude/skills/deploy", &files),
                   "> Remote skill at a100:/srv/api/.claude/skills/deploy/ (use mcp__remote__* tools):\n\
                    > SKILL.md  references/api.md  scripts/run.sh");
        let many: Vec<String> = (0..45).map(|i| format!("f{i:02}")).collect();
        let note = skill_note("m", "/p", ".agents/skills/x", &many);
        assert!(note.ends_with("f29  … and 15 more"), "{note}");
        assert_eq!(note.lines().count(), 2);
    }

    #[test]
    fn note_goes_after_the_front_matter() {
        let md = "---\nname: deploy\ndescription: d\n---\n\n# Deploy\nrun it\n";
        assert_eq!(insert_note(md, "> N"), "---\nname: deploy\ndescription: d\n---\n\n> N\n\n# Deploy\nrun it\n");
        assert_eq!(insert_note("# Plain\n", "> N"), "> N\n\n# Plain\n");
        // An unclosed front matter is body text.
        assert_eq!(insert_note("---\nname: x\n", "> N"), "> N\n\n---\nname: x\n");
        assert_eq!(insert_note("---\r\na: b\r\n---\r\nbody", "> N"), "---\r\na: b\r\n---\r\n\n> N\n\nbody");
    }

    #[test]
    fn only_skill_md_and_whole_dirs_are_wanted() {
        assert_eq!(skill_dir_of(".claude/skills/a/SKILL.md"), Some(".claude/skills/a"));
        assert_eq!(skill_dir_of(".claude/skills/a/b/SKILL.md"), None);
        assert!(wanted(".agents/skills/x/SKILL.md") && wanted(".claude/commands/sub/c.md"));
        assert!(!wanted(".claude/skills/a/scripts/run.sh") && !wanted(".claude/settings.json"));
        let l = parse_listing("# .claude/skills/a\n./SKILL.md\n./s/run.sh\n# .agents/skills/b\n");
        assert_eq!(l[".claude/skills/a"], ["SKILL.md", "s/run.sh"]);
        assert!(l[".agents/skills/b"].is_empty());
    }

    #[test]
    fn unpack_keeps_to_the_synced_folders() {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        {
            let mut b = tar::Builder::new(&mut gz);
            for (path, body) in [(".claude/skills/a/SKILL.md", "---\nname: a\n---\nbody\n"),
                                 (".claude/commands/c.md", "cmd"),
                                 (".claude/settings.json", "{}"),
                                 (".claude/skills/a/run.sh", "x")] {
                let mut h = tar::Header::new_gnu();
                h.set_size(body.len() as u64);
                h.set_mode(0o644);
                h.set_cksum();
                b.append_data(&mut h, path, body.as_bytes()).unwrap();
            }
            b.finish().unwrap();
        }
        let archive = gz.finish().unwrap();
        let dir = std::env::temp_dir().join(format!("ra-unpack-{}", std::process::id()));
        let listing = parse_listing("# .claude/skills/a\n./SKILL.md\n./run.sh\n");
        assert_eq!(unpack(&archive, &dir, "m", "/p", &listing).unwrap(), 1);
        let skill = std::fs::read_to_string(dir.join(".claude/skills/a/SKILL.md")).unwrap();
        assert_eq!(skill, "---\nname: a\n---\n\n> Remote skill at m:/p/.claude/skills/a/ \
                           (use mcp__remote__* tools):\n> SKILL.md  run.sh\n\nbody\n");
        assert!(dir.join(".claude/commands/c.md").exists());
        assert!(!dir.join(".claude/settings.json").exists());
        assert!(!dir.join(".claude/skills/a/run.sh").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn context_names_the_machine_and_keeps_instructions_once() {
        let same = Some("be brief".to_string());
        let text = context_md("a100", "/srv/api", &[same.clone(), None, same]);
        assert!(text.starts_with("# Remote project: a100:/srv/api\n"));
        assert_eq!(text.matches("be brief").count(), 1);
        assert!(text.contains("# Project instructions from a100:/srv/api/CLAUDE.md"));
    }
}
