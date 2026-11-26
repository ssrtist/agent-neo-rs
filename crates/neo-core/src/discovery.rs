use crate::settings::{neo_home, user_home_dir};
use serde::{Deserialize, Serialize};
use serde_yaml_ng::Value as YamlValue;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};

pub const ALL_AGENT_TOOLS: &[&str] = &[
    "read_file",
    "write_file",
    "edit_file",
    "delete_file",
    "list_dir",
    "grep_search",
    "run_shell",
    "read_task",
    "wait_task",
    "list_tasks",
    "watch_task",
    "unwatch_task",
    "kill_task",
    "web_fetch",
    "load_skill",
    "ask_user",
    "run_subagent",
];

pub fn map_tool_name(raw: &str) -> Option<&'static str> {
    let key = raw.trim().to_lowercase();
    match key.as_str() {
        "read" | "read_file" => Some("read_file"),
        "write" | "write_file" => Some("write_file"),
        "edit" | "multiedit" | "edit_file" => Some("edit_file"),
        "delete" | "delete_file" => Some("delete_file"),
        "glob" | "ls" | "list_dir" => Some("list_dir"),
        "grep" | "grep_search" => Some("grep_search"),
        "bash" | "shell" | "run_shell" => Some("run_shell"),
        "read_task" => Some("read_task"),
        "wait_task" => Some("wait_task"),
        "list_tasks" => Some("list_tasks"),
        "watch_task" => Some("watch_task"),
        "unwatch_task" => Some("unwatch_task"),
        "kill_task" => Some("kill_task"),
        "webfetch" | "web_fetch" => Some("web_fetch"),
        "skill" | "load_skill" => Some("load_skill"),
        "askuserquestion" | "ask_user" => Some("ask_user"),
        "agent" | "task" | "run_subagent" => Some("run_subagent"),
        _ => None,
    }
}

fn normalize_cmp(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    let stripped = s.strip_prefix("//?/").unwrap_or(&s);
    if cfg!(windows) {
        stripped.to_lowercase()
    } else {
        stripped.to_string()
    }
}

fn lexical_clean(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::Prefix(pre) => out.push(pre.as_os_str()),
            Component::RootDir => out.push(c.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    out.components().next_back(),
                    Some(Component::RootDir | Component::Prefix(_))
                ) {
                    out.pop();
                }
            }
            Component::Normal(n) => out.push(n),
        }
    }
    out
}

/// Resolve a relative path inside `workspace`, refusing any escape outside it.
pub fn safe_path(workspace: &Path, raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("path must not be empty".to_string());
    }
    if trimmed.starts_with("\\\\") || trimmed.starts_with("//") {
        return Err(format!("path {raw:?} escapes the agent-neo workspace"));
    }
    let rel = Path::new(trimmed);
    if rel.is_absolute() {
        return Err(format!("path {raw:?} escapes the agent-neo workspace"));
    }
    // Check Windows drive prefix like C:foo
    if trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':' && trimmed.as_bytes()[0].is_ascii_alphabetic() {
        return Err(format!("path {raw:?} escapes the agent-neo workspace"));
    }

    let ws_canon = fs::canonicalize(workspace).unwrap_or_else(|_| lexical_clean(workspace));
    let joined = ws_canon.join(rel);
    let cleaned = lexical_clean(&joined);

    let ws_str = normalize_cmp(&ws_canon);
    let cleaned_str = normalize_cmp(&cleaned);
    let ws_trim = ws_str.trim_end_matches('/');
    if !(cleaned_str == ws_trim || cleaned_str.starts_with(&format!("{ws_trim}/"))) {
        return Err(format!("path {raw:?} escapes the agent-neo workspace"));
    }

    // Walk up until an existing ancestor to validate symlink/junction containment
    let mut probe = cleaned.as_path();
    loop {
        if probe.exists() {
            if let Ok(resolved_probe) = fs::canonicalize(probe) {
                let rp_str = normalize_cmp(&resolved_probe);
                if !(rp_str == ws_trim || rp_str.starts_with(&format!("{ws_trim}/"))) {
                    return Err(format!("path {raw:?} escapes the agent-neo workspace"));
                }
            }
            break;
        }
        match probe.parent() {
            Some(p) => probe = p,
            None => break,
        }
    }

    Ok(cleaned)
}

pub fn is_protected_workspace_path(workspace: &Path, target: &Path) -> bool {
    let ws_canon = fs::canonicalize(workspace).unwrap_or_else(|_| lexical_clean(workspace));
    let rel = match target.strip_prefix(&ws_canon) {
        Ok(r) => r.to_path_buf(),
        Err(_) => {
            let ws_str = normalize_cmp(&ws_canon);
            let tgt_str = normalize_cmp(target);
            let prefix = format!("{}/", ws_str.trim_end_matches('/'));
            if let Some(rest) = tgt_str.strip_prefix(&prefix) {
                PathBuf::from(rest)
            } else {
                return false;
            }
        }
    };
    let mut parts = rel.components();
    let first = parts
        .next()
        .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if matches!(first.as_str(), ".agent-neo" | ".neo" | ".git") {
        return true;
    }
    let name = target
        .file_name()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    matches!(name.as_str(), "neo.toml" | "agent-neo.toml")
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkillDef {
    pub name: String,
    pub description: String,
    pub body: String,
    pub path: PathBuf,
    pub dir: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentDef {
    pub name: String,
    pub description: String,
    pub instructions: String,
    pub path: PathBuf,
    pub source: String,
    pub allowed_tools: Option<BTreeSet<String>>,
    pub max_turns: Option<i64>,
    pub model: Option<String>,
}

fn split_frontmatter(raw: &str) -> Option<(String, String)> {
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let normalized = clean.replace("\r\n", "\n");
    let rest = normalized.strip_prefix("---\n")?;
    if let Some(pos) = rest.find("\n---") {
        let fm = &rest[..pos];
        let after = &rest[pos + 4..];
        let body = after.strip_prefix('\n').unwrap_or(after);
        return Some((fm.to_string(), body.trim().to_string()));
    }
    None
}

fn yaml_tool_list(val: &YamlValue) -> Vec<String> {
    match val {
        YamlValue::String(s) => s
            .split(',')
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect(),
        YamlValue::Sequence(seq) => seq
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

pub fn parse_agent_markdown(path: &Path, source: &str) -> Option<AgentDef> {
    let raw = fs::read_to_string(path).ok()?;
    let (fm_str, body) = split_frontmatter(&raw)?;
    let yaml: YamlValue = serde_yaml_ng::from_str(&fm_str).ok()?;
    let mapping = yaml.as_mapping()?;

    let stem = path.file_stem()?.to_string_lossy().to_string();
    let default_name = stem.strip_suffix(".agent").unwrap_or(&stem).to_string();

    let name = mapping
        .get(&YamlValue::String("name".into()))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or(default_name);

    let description = mapping
        .get(&YamlValue::String("description".into()))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    let raw_tools = mapping
        .get(&YamlValue::String("tools".into()))
        .or_else(|| mapping.get(&YamlValue::String("allowed-tools".into())));

    let raw_disallowed = mapping.get(&YamlValue::String("disallowedTools".into()));

    let mut allowed: Option<BTreeSet<String>> = raw_tools.map(|v| {
        yaml_tool_list(v)
            .into_iter()
            .filter_map(|t| map_tool_name(&t).map(str::to_string))
            .collect()
    });

    if let Some(dv) = raw_disallowed {
        let disallowed: BTreeSet<String> = yaml_tool_list(dv)
            .into_iter()
            .filter_map(|t| map_tool_name(&t).map(str::to_string))
            .collect();
        if !disallowed.is_empty() {
            let base = allowed.get_or_insert_with(|| {
                ALL_AGENT_TOOLS
                    .iter()
                    .filter(|t| **t != "run_subagent")
                    .map(|t| (*t).to_string())
                    .collect()
            });
            for d in disallowed {
                base.remove(&d);
            }
        }
    }

    let max_turns = mapping
        .get(&YamlValue::String("maxTurns".into()))
        .or_else(|| mapping.get(&YamlValue::String("max_turns".into())))
        .and_then(|v| v.as_i64())
        .filter(|&n| n > 0);

    let model = mapping
        .get(&YamlValue::String("model".into()))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    Some(AgentDef {
        name,
        description,
        instructions: body,
        path: path.to_path_buf(),
        source: source.to_string(),
        allowed_tools: allowed,
        max_turns,
        model,
    })
}

fn active_engine_dir(backend: &str) -> Option<&'static str> {
    match backend.trim().to_lowercase().as_str() {
        "copilot" | "web" | "desktop" | "auto" => Some(".copilot"),
        "gemini" => Some(".gemini"),
        "deepseek" => Some(".deepseek"),
        "whatsapp" => Some(".whatsapp"),
        _ => None,
    }
}

pub fn user_tier_dirs(home: Option<&Path>, backend: &str, kind: &str) -> Vec<(PathBuf, String)> {
    let real_home = home.map(PathBuf::from).unwrap_or_else(user_home_dir);
    let active = active_engine_dir(backend);
    let engine_dirs = [".copilot", ".gemini", ".antigravity", ".deepseek", ".whatsapp"];

    let mut tiers = Vec::new();
    // 1. Inactive engine homes (lowest precedence)
    for ed in engine_dirs {
        if active != Some(ed) {
            tiers.push((real_home.join(ed).join(kind), format!("~/{ed}/{kind}")));
        }
    }
    // 2. Generic user dirs
    for gd in [".neo", ".claude", ".agents", ".agent-neo"] {
        tiers.push((real_home.join(gd).join(kind), format!("~/{gd}/{kind}")));
    }
    if home.is_none() {
        let nh = neo_home().join(kind);
        if !tiers.iter().any(|(p, _)| *p == nh) {
            tiers.push((nh, format!("$NEO_HOME/{kind}")));
        }
    }
    // 3. Active engine home overrides generic user dirs
    if let Some(act) = active {
        tiers.push((real_home.join(act).join(kind), format!("~/{act}/{kind}")));
    }
    tiers
}

pub fn discover_agents(
    workspace: &Path,
    backend: &str,
    home: Option<&Path>,
) -> BTreeMap<String, AgentDef> {
    let mut out = BTreeMap::new();
    let mut dirs = user_tier_dirs(home, backend, "agents");

    // Workspace tiers (highest precedence at end)
    dirs.push((workspace.join("agents"), "workspace/agents".to_string()));
    for wd in [".agents", ".claude", ".copilot", ".neo", ".agent-neo"] {
        dirs.push((
            workspace.join(wd).join("agents"),
            format!("workspace/{wd}/agents"),
        ));
    }

    for (dir, src) in dirs {
        if !dir.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.eq_ignore_ascii_case("md"))
                        .unwrap_or(false)
            })
            .collect();
        paths.sort();
        for p in paths {
            if let Some(def) = parse_agent_markdown(&p, &src) {
                out.insert(def.name.clone(), def);
            }
        }
    }
    out
}

pub fn discover_skills(
    workspace: &Path,
    backend: &str,
    home: Option<&Path>,
) -> HashMap<String, SkillDef> {
    let mut out = HashMap::new();
    let mut dirs = user_tier_dirs(home, backend, "skills");
    dirs.push((workspace.join("skills"), "workspace/skills".to_string()));
    for wd in [".agents", ".claude", ".copilot", ".neo", ".agent-neo"] {
        dirs.push((
            workspace.join(wd).join("skills"),
            format!("workspace/{wd}/skills"),
        ));
    }

    for (dir, _src) in dirs {
        if !dir.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut subdirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        subdirs.sort();
        for sub in subdirs {
            let skill_md = sub.join("SKILL.md");
            if !skill_md.is_file() {
                continue;
            }
            let Ok(raw) = fs::read_to_string(&skill_md) else {
                continue;
            };
            let folder_name = sub
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let (name, description, body) = if let Some((fm, b)) = split_frontmatter(&raw) {
                if let Ok(yaml) = serde_yaml_ng::from_str::<YamlValue>(&fm) {
                    let n = yaml
                        .get("name")
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| folder_name.clone());
                    let d = yaml
                        .get("description")
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().to_string())
                        .unwrap_or_default();
                    (n, d, b)
                } else {
                    (folder_name.clone(), String::new(), raw)
                }
            } else {
                (folder_name.clone(), String::new(), raw)
            };
            out.insert(
                name.clone(),
                SkillDef {
                    name,
                    description,
                    body,
                    path: skill_md,
                    dir: sub,
                },
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn safe_path_refuses_escapes() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path();
        assert!(safe_path(ws, "a.txt").is_ok());
        assert!(safe_path(ws, "sub/b.txt").is_ok());
        assert!(safe_path(ws, "..\\..\\Windows\\win.ini").unwrap_err().contains("escapes the agent-neo workspace"));
        assert!(safe_path(ws, "C:\\Windows\\win.ini").unwrap_err().contains("escapes the agent-neo workspace"));
        assert!(safe_path(ws, "//server/share/file").unwrap_err().contains("escapes the agent-neo workspace"));
    }

    #[test]
    fn discover_agents_precedence_and_claude_frontmatter() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("fake_home");
        let ws = tmp.path().join("ws");
        fs::create_dir_all(home.join(".agent-neo").join("agents")).unwrap();
        fs::write(
            home.join(".agent-neo").join("agents").join("shared.md"),
            "---\nname: shared\ndescription: from neo home\ntools: Read\n---\nNeo home.\n",
        ).unwrap();

        fs::create_dir_all(home.join(".copilot").join("agents")).unwrap();
        fs::write(
            home.join(".copilot").join("agents").join("shared.md"),
            "---\nname: shared\ndescription: from copilot home\ntools: Read, Grep\n---\nCopilot home.\n",
        ).unwrap();

        fs::create_dir_all(ws.join("agents")).unwrap();
        fs::write(
            ws.join("agents").join("reviewer.agent.md"),
            "---\nname: reviewer\ndescription: Strict reviewer\ntools:\n  - Read\n  - Grep\n  - Glob\n  - Bash\ndisallowedTools: Bash\nmaxTurns: 4\nmodel: sonnet\n---\nReview code carefully without editing.\n",
        ).unwrap();
        fs::write(ws.join("agents").join("README.md"), "# Agents folder\n").unwrap();

        fs::create_dir_all(ws.join(".agent-neo").join("agents")).unwrap();
        fs::write(
            ws.join(".agent-neo").join("agents").join("override.md"),
            "---\ndescription: WS override\ntools: Write, Edit\n---\nBody text.\n",
        ).unwrap();

        let agents = discover_agents(&ws, "copilot", Some(&home));
        assert_eq!(agents["shared"].description, "from copilot home");
        assert!(agents.contains_key("reviewer"));
        assert!(!agents.contains_key("README"));
        let rev = &agents["reviewer"];
        assert_eq!(rev.max_turns, Some(4));
        assert_eq!(rev.model.as_deref(), Some("sonnet"));
        let expected_rev: BTreeSet<String> = ["read_file", "grep_search", "list_dir"].into_iter().map(str::to_string).collect();
        assert_eq!(rev.allowed_tools.as_ref(), Some(&expected_rev));
        assert!(agents.contains_key("override"));
        let expected_ovr: BTreeSet<String> = ["write_file", "edit_file"].into_iter().map(str::to_string).collect();
        assert_eq!(agents["override"].allowed_tools.as_ref(), Some(&expected_ovr));

        // DeepSeek check
        fs::create_dir_all(home.join(".deepseek").join("skills").join("ds-skill")).unwrap();
        fs::write(
            home.join(".deepseek").join("skills").join("ds-skill").join("SKILL.md"),
            "---\nname: ds-skill\ndescription: DeepSeek skill\n---\nBody\n",
        ).unwrap();
        fs::create_dir_all(home.join(".deepseek").join("agents")).unwrap();
        fs::write(
            home.join(".deepseek").join("agents").join("shared.md"),
            "---\nname: shared\ndescription: from deepseek home\ntools: Read\n---\nDS home.\n",
        ).unwrap();

        let ds_skills = discover_skills(&ws, "deepseek", Some(&home));
        assert!(ds_skills.contains_key("ds-skill"));
        let ds_agents = discover_agents(&ws, "deepseek", Some(&home));
        assert_eq!(ds_agents["shared"].description, "from deepseek home");
    }
}
