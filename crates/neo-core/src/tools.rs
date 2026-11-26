use crate::discovery::{is_protected_workspace_path, safe_path, SkillDef};
use crate::events::CancelledError;
use crate::tasks::{run_shell_command, CancelToken, TaskManager};
use regex::RegexBuilder;
use reqwest::blocking::Client;
use scraper::{Html, Node};
use serde_json::{Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::Path;
use std::time::Duration;
use walkdir::WalkDir;

const MAX_READ_CHARS: usize = 32_000;
const MAX_FETCH_CHARS: usize = 16_000;
const MAX_GREP_HITS: usize = 200;

pub fn is_read_only_tool(name: &str) -> bool {
    matches!(
        name,
        "read_file"
            | "list_dir"
            | "grep_search"
            | "load_skill"
            | "read_task"
            | "wait_task"
            | "list_tasks"
            | "watch_task"
            | "unwatch_task"
            | "web_fetch"
    )
}

pub fn targets_protected_path(name: &str, args: &Value, workspace: &Path) -> bool {
    if !matches!(name, "write_file" | "edit_file" | "delete_file") {
        return false;
    }
    let Some(raw) = args.get("path").and_then(|v| v.as_str()) else {
        return false;
    };
    if let Ok(resolved) = safe_path(workspace, raw) {
        return is_protected_workspace_path(workspace, &resolved);
    }
    false
}

pub fn extract_html_text(html_str: &str) -> String {
    let doc = Html::parse_document(html_str);
    let mut parts = Vec::new();
    for node in doc.tree.nodes() {
        if let Node::Text(t) = node.value() {
            let skip = node.ancestors().any(|anc| {
                matches!(
                    anc.value(),
                    Node::Element(el)
                        if matches!(
                            el.name().to_lowercase().as_str(),
                            "script" | "style" | "noscript" | "svg"
                        )
                )
            });
            if !skip {
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_string());
                }
            }
        }
    }
    let joined = parts.join("\n");
    truncate_chars(&joined, MAX_FETCH_CHARS)
}

pub fn fetch_url(url_str: &str) -> Result<String, String> {
    let parsed = url::Url::parse(url_str.trim())
        .map_err(|e| format!("invalid URL {url_str:?}: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!("unsupported URL scheme: {}", parsed.scheme()));
    }
    let client = Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent("agent-neo/0.11")
        .build()
        .map_err(|e| format!("http client error: {e}"))?;

    let resp = client
        .get(parsed)
        .send()
        .map_err(|e| format!("request failed: {e}"))?;
    let status = resp.status();
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_lowercase();
    let body = resp.text().map_err(|e| format!("failed reading response body: {e}"))?;
    if !status.is_success() {
        return Err(format!("HTTP {status}: {}", truncate_chars(&body, 500)));
    }
    if content_type.contains("application/json") {
        if let Ok(v) = serde_json::from_str::<Value>(&body) {
            if let Ok(pretty) = serde_json::to_string_pretty(&v) {
                return Ok(truncate_chars(&pretty, MAX_FETCH_CHARS));
            }
        }
    }
    if content_type.contains("html") || body.trim_start().starts_with('<') {
        return Ok(extract_html_text(&body));
    }
    Ok(truncate_chars(&body, MAX_FETCH_CHARS))
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let byte_idx = s
        .char_indices()
        .nth(max_chars)
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    format!("{}...\n[truncated at {} chars]", &s[..byte_idx], max_chars)
}

pub struct ToolResult {
    pub ok: bool,
    pub output: String,
}

impl ToolResult {
    pub fn ok(output: impl Into<String>) -> Self {
        Self {
            ok: true,
            output: output.into(),
        }
    }

    pub fn err(output: impl Into<String>) -> Self {
        Self {
            ok: false,
            output: output.into(),
        }
    }
}

pub fn execute_tool(
    name: &str,
    args: &Value,
    workspace: &Path,
    skills: &HashMap<String, SkillDef>,
    task_manager: &TaskManager,
    shell_timeout: f64,
    cancel: Option<&CancelToken>,
    allowed_tools: Option<&BTreeSet<String>>,
) -> Result<ToolResult, CancelledError> {
    if let Some(allowed) = allowed_tools {
        if !allowed.contains(name) {
            let mut sorted: Vec<&str> = allowed.iter().map(String::as_str).collect();
            sorted.sort();
            return Ok(ToolResult::err(format!(
                "tool {name:?} is not permitted for this agent persona (allowed: {})",
                sorted.join(", ")
            )));
        }
    }

    let empty_obj = Map::new();
    let map = args.as_object().unwrap_or(&empty_obj);
    let get_str = |k: &str| map.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();

    match name {
        "load_skill" => {
            let sname = get_str("name");
            match skills.get(&sname) {
                Some(sk) => Ok(ToolResult::ok(format!(
                    "SKILL: {}\nSKILL DIRECTORY: {}\n\n{}",
                    sk.name,
                    sk.dir.display(),
                    sk.body
                ))),
                None => {
                    let mut avail: Vec<&str> = skills.keys().map(String::as_str).collect();
                    avail.sort();
                    Ok(ToolResult::err(format!(
                        "unknown skill {sname:?}; available: {}",
                        avail.join(", ")
                    )))
                }
            }
        }
        "read_file" => {
            let raw_path = get_str("path");
            let path = match safe_path(workspace, &raw_path) {
                Ok(p) => p,
                Err(e) => return Ok(ToolResult::err(e)),
            };
            let content = match fs::read_to_string(&path) {
                Ok(c) => c,
                Err(e) => return Ok(ToolResult::err(format!("cannot read {raw_path:?}: {e}"))),
            };
            let start_line = map.get("start_line").and_then(|v| v.as_i64());
            let end_line = map.get("end_line").and_then(|v| v.as_i64());

            if start_line.is_some() || end_line.is_some() {
                let all_lines: Vec<&str> = content.lines().collect();
                let total = all_lines.len() as i64;
                let s = start_line.unwrap_or(1).max(1);
                let e = end_line.unwrap_or(total).min(total).max(s);
                let mut out_lines = Vec::new();
                out_lines.push(format!("FILE: {raw_path} (lines {s}-{e} of {total})"));
                for idx in s..=e {
                    if let Some(line) = all_lines.get((idx - 1) as usize) {
                        out_lines.push(format!("{idx} | {line}"));
                    }
                }
                return Ok(ToolResult::ok(truncate_chars(&out_lines.join("\n"), MAX_READ_CHARS)));
            }

            Ok(ToolResult::ok(truncate_chars(&content, MAX_READ_CHARS)))
        }
        "write_file" => {
            let raw_path = get_str("path");
            let content = map
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let path = match safe_path(workspace, &raw_path) {
                Ok(p) => p,
                Err(e) => return Ok(ToolResult::err(e)),
            };
            if let Some(parent) = path.parent() {
                if let Err(e) = fs::create_dir_all(parent) {
                    return Ok(ToolResult::err(format!("failed creating directories: {e}")));
                }
            }
            if let Err(e) = fs::write(&path, content.as_bytes()) {
                return Ok(ToolResult::err(format!("failed writing {raw_path:?}: {e}")));
            }
            Ok(ToolResult::ok(format!(
                "wrote {} bytes to {raw_path}",
                content.len()
            )))
        }
        "edit_file" => {
            let raw_path = get_str("path");
            let path = match safe_path(workspace, &raw_path) {
                Ok(p) => p,
                Err(e) => return Ok(ToolResult::err(e)),
            };
            let raw_bytes = match fs::read(&path) {
                Ok(b) => b,
                Err(e) => return Ok(ToolResult::err(format!("cannot read {raw_path:?}: {e}"))),
            };
            let raw_text = String::from_utf8_lossy(&raw_bytes).to_string();
            let had_crlf = raw_text.contains("\r\n");
            let mut work = raw_text.replace("\r\n", "\n");

            if let Some(edits_arr) = map.get("edits").and_then(|v| v.as_array()) {
                let total = edits_arr.len();
                if total == 0 {
                    return Ok(ToolResult::err("edits list cannot be empty"));
                }
                for (idx, item) in edits_arr.iter().enumerate() {
                    let old_s = item
                        .get("old")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .replace("\r\n", "\n");
                    let new_s = item
                        .get("new")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .replace("\r\n", "\n");
                    if old_s.is_empty() || !work.contains(&old_s) {
                        return Ok(ToolResult::err(format!(
                            "EDIT FAILED (hunk #{} of {total}): exact target text not found in {raw_path}",
                            idx + 1
                        )));
                    }
                    work = work.replacen(&old_s, &new_s, 1);
                }
                let final_text = if had_crlf {
                    work.replace('\n', "\r\n")
                } else {
                    work
                };
                if let Err(e) = fs::write(&path, final_text.as_bytes()) {
                    return Ok(ToolResult::err(format!("failed writing {raw_path:?}: {e}")));
                }
                return Ok(ToolResult::ok(format!(
                    "edited {raw_path}: {total} hunks applied"
                )));
            }

            let old_s = map
                .get("old")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .replace("\r\n", "\n");
            let new_s = map
                .get("new")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .replace("\r\n", "\n");
            if old_s.is_empty() || !work.contains(&old_s) {
                return Ok(ToolResult::err(format!(
                    "exact target text not found in {raw_path}"
                )));
            }
            let updated = work.replacen(&old_s, &new_s, 1);
            let final_text = if had_crlf {
                updated.replace('\n', "\r\n")
            } else {
                updated
            };
            if let Err(e) = fs::write(&path, final_text.as_bytes()) {
                return Ok(ToolResult::err(format!("failed writing {raw_path:?}: {e}")));
            }
            Ok(ToolResult::ok(format!("edited {raw_path}")))
        }
        "delete_file" => {
            let raw_path = get_str("path");
            let path = match safe_path(workspace, &raw_path) {
                Ok(p) => p,
                Err(e) => return Ok(ToolResult::err(e)),
            };
            match fs::remove_file(&path) {
                Ok(()) => Ok(ToolResult::ok(format!("deleted {raw_path}"))),
                Err(e) => Ok(ToolResult::err(format!("failed deleting {raw_path:?}: {e}"))),
            }
        }
        "list_dir" => {
            let raw_path = get_str("path");
            let rel = if raw_path.trim().is_empty() { "." } else { raw_path.trim() };
            let dir = if rel == "." {
                fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf())
            } else {
                match safe_path(workspace, rel) {
                    Ok(p) => p,
                    Err(e) => return Ok(ToolResult::err(e)),
                }
            };
            if !dir.is_dir() {
                return Ok(ToolResult::err(format!("{rel:?} is not a directory")));
            }
            let Ok(entries) = fs::read_dir(&dir) else {
                return Ok(ToolResult::err(format!("cannot read directory {rel:?}")));
            };
            let mut dirs = Vec::new();
            let mut files = Vec::new();
            for entry in entries.flatten() {
                let p = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                if p.is_dir() {
                    dirs.push(format!("[DIR]  {name}/"));
                } else {
                    files.push(format!("[FILE] {name}"));
                }
            }
            dirs.sort();
            files.sort();
            let mut lines = vec![format!("DIRECTORY: {rel}")];
            lines.extend(dirs);
            lines.extend(files);
            Ok(ToolResult::ok(lines.join("\n")))
        }
        "grep_search" => {
            let pattern = get_str("pattern");
            if pattern.is_empty() {
                return Ok(ToolResult::err("pattern must not be empty"));
            }
            let sub = get_str("path");
            let ws_canon = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
            let search_root = if sub.trim().is_empty() || sub.trim() == "." {
                ws_canon.clone()
            } else {
                match safe_path(workspace, sub.trim()) {
                    Ok(p) => p,
                    Err(e) => return Ok(ToolResult::err(e)),
                }
            };
            let re = RegexBuilder::new(&pattern)
                .case_insensitive(false)
                .build()
                .or_else(|_| RegexBuilder::new(&regex::escape(&pattern)).build())
                .map_err(|e| CancelledError(format!("regex error: {e}")))?;

            let mut hits = Vec::new();
            for entry in WalkDir::new(&search_root)
                .into_iter()
                .filter_entry(|e| {
                    let n = e.file_name().to_string_lossy();
                    !matches!(
                        n.as_ref(),
                        ".git" | "node_modules" | "target" | ".venv" | "__pycache__"
                    )
                })
                .flatten()
            {
                if !entry.file_type().is_file() {
                    continue;
                }
                let Ok(text) = fs::read_to_string(entry.path()) else {
                    continue;
                };
                let rel = entry
                    .path()
                    .strip_prefix(&ws_canon)
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| entry.path().to_string_lossy().to_string());
                for (idx, line) in text.lines().enumerate() {
                    if re.is_match(line) {
                        hits.push(format!("{rel}:{}: {line}", idx + 1));
                        if hits.len() >= MAX_GREP_HITS {
                            hits.push("... [truncated]".to_string());
                            return Ok(ToolResult::ok(hits.join("\n")));
                        }
                    }
                }
            }
            if hits.is_empty() {
                Ok(ToolResult::ok("No matches found."))
            } else {
                Ok(ToolResult::ok(hits.join("\n")))
            }
        }
        "run_shell" => {
            let command = get_str("command");
            if command.trim().is_empty() {
                return Ok(ToolResult::err("command must not be empty"));
            }
            let bg = map.get("background").and_then(|v| v.as_bool()).unwrap_or(false);
            if bg {
                return match task_manager.start_task(&command) {
                    Ok(v) => Ok(ToolResult::ok(v.to_string())),
                    Err(e) => Ok(ToolResult::err(e)),
                };
            }
            let timeout = map
                .get("timeout")
                .and_then(|v| v.as_f64())
                .filter(|&t| t > 0.0)
                .unwrap_or(shell_timeout);
            let ws_canon = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
            let out_json = run_shell_command(&command, &ws_canon, cancel, timeout)?;
            let ok = serde_json::from_str::<Value>(&out_json)
                .ok()
                .and_then(|v| v.get("exit_code").and_then(|c| c.as_i64()))
                .map(|code| code == 0)
                .unwrap_or(false);
            Ok(ToolResult { ok, output: out_json })
        }
        "read_task" => {
            let tid = get_str("task_id");
            match task_manager.read_task(&tid) {
                Ok(v) => Ok(ToolResult::ok(v.to_string())),
                Err(e) => Ok(ToolResult::err(e)),
            }
        }
        "wait_task" => {
            let tid = get_str("task_id");
            let timeout = map
                .get("timeout")
                .and_then(|v| v.as_f64())
                .filter(|&t| t > 0.0)
                .unwrap_or(60.0);
            let res = task_manager.wait_task(&tid, timeout, cancel)?;
            if let Some(err) = res.get("error").and_then(|v| v.as_str()) {
                Ok(ToolResult::err(err.to_string()))
            } else {
                Ok(ToolResult::ok(res.to_string()))
            }
        }
        "list_tasks" => Ok(ToolResult::ok(task_manager.list_tasks().to_string())),
        "watch_task" => {
            let tid = map.get("task_id").and_then(|v| v.as_str());
            let prompt = get_str("prompt");
            let delay = map.get("delay_seconds").and_then(|v| v.as_f64());
            let poll = map
                .get("poll_interval")
                .and_then(|v| v.as_f64())
                .unwrap_or(2.0);
            match task_manager.watch_task(tid, &prompt, delay, poll) {
                Ok(v) => Ok(ToolResult::ok(v.to_string())),
                Err(e) => Ok(ToolResult::err(e)),
            }
        }
        "unwatch_task" => {
            let wid = map.get("watch_id").and_then(|v| v.as_str());
            Ok(ToolResult::ok(task_manager.unwatch_task(wid).to_string()))
        }
        "kill_task" => {
            let tid = get_str("task_id");
            match task_manager.kill_task(&tid) {
                Ok(v) => Ok(ToolResult::ok(v.to_string())),
                Err(e) => Ok(ToolResult::err(e)),
            }
        }
        "web_fetch" => {
            let url = get_str("url");
            match fetch_url(&url) {
                Ok(text) => Ok(ToolResult::ok(text)),
                Err(e) => Ok(ToolResult::err(e)),
            }
        }
        other => Ok(ToolResult::err(format!("unknown tool {other:?}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    #[test]
    fn html_cleaning_and_file_tools() {
        let html = "<html><head><style>body {color:red}</style></head><body><h1>Title</h1><p>Paragraph text</p><script>alert(1)</script></body></html>";
        let cleaned = extract_html_text(html);
        assert!(cleaned.contains("Title"));
        assert!(cleaned.contains("Paragraph text"));
        assert!(!cleaned.contains("alert(1)"));
        assert!(!cleaned.contains("color:red"));

        let tmp = TempDir::new().unwrap();
        let tm = TaskManager::new(tmp.path(), None);
        let skills = HashMap::new();

        // CRLF preservation
        let crlf_path = tmp.path().join("crlf.txt");
        fs::write(&crlf_path, b"line1\r\nline2\r\nline3\r\n").unwrap();
        let res = execute_tool(
            "edit_file",
            &json!({"path": "crlf.txt", "old": "line2", "new": "line_two"}),
            tmp.path(),
            &skills,
            &tm,
            10.0,
            None,
            None,
        )
        .unwrap();
        assert!(res.ok);
        assert_eq!(fs::read(&crlf_path).unwrap(), b"line1\r\nline_two\r\nline3\r\n");

        // Multi-hunk rollback
        let multi = tmp.path().join("code2.py");
        let initial = "def a():\n    return 1\ndef b():\n    return 2\n";
        fs::write(&multi, initial).unwrap();
        let fail_res = execute_tool(
            "edit_file",
            &json!({"path": "code2.py", "edits": [{"old": "return 1", "new": "return 10"}, {"old": "NON_EXISTENT", "new": "broken"}]}),
            tmp.path(),
            &skills,
            &tm,
            10.0,
            None,
            None,
        )
        .unwrap();
        assert!(!fail_res.ok);
        assert!(fail_res.output.contains("EDIT FAILED (hunk #2 of 2)"));
        assert_eq!(fs::read_to_string(&multi).unwrap(), initial);

        // Read line range + grep
        let ml = tmp.path().join("multiline.txt");
        fs::write(&ml, "line1\nline2\nline3\nline4\nline5\n").unwrap();
        let rres = execute_tool(
            "read_file",
            &json!({"path": "multiline.txt", "start_line": 2, "end_line": 4}),
            tmp.path(),
            &skills,
            &tm,
            10.0,
            None,
            None,
        )
        .unwrap();
        assert!(rres.ok);
        assert!(rres.output.contains("lines 2-4 of 5"));
        assert!(rres.output.contains("2 | line2"));
        assert!(!rres.output.contains("1 | line1"));
    }
}
