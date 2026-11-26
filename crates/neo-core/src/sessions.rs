use crate::events::{read_session, truncate, Event};
use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

pub const INDEX_VERSION: i64 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionRecord {
    pub id: String,
    pub backend: String,
    pub workspace: String,
    pub title: String,
    pub turn_count: i64,
    pub last_turn: i64,
    pub chat_url: String,
    pub created_at: f64,
    pub updated_at: f64,
    pub outcome: String,
}

impl SessionRecord {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "backend": self.backend,
            "workspace": self.workspace,
            "title": self.title,
            "turn_count": self.turn_count,
            "last_turn": self.last_turn,
            "chat_url": self.chat_url,
            "created_at": self.created_at,
            "updated_at": self.updated_at,
            "outcome": self.outcome,
        })
    }
}

pub fn normalize_backend(backend: &str) -> String {
    let b = backend.trim().to_lowercase();
    if b == "web" {
        "copilot".to_string()
    } else if b.is_empty() {
        "unknown".to_string()
    } else {
        b
    }
}

pub fn now_epoch_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn max_turn_number(events: &[Event]) -> i64 {
    let mut best = 0_i64;
    for ev in events {
        if let Some(t) = ev.get("turn").and_then(|v| v.as_i64()) {
            if t > best {
                best = t;
            }
        }
    }
    best
}

pub fn build_fallback_summary(events: &[Event]) -> String {
    let mut turns: Vec<(i64, String, String)> = Vec::new();
    let mut cur_turn = 0_i64;
    let mut cur_user = String::new();
    let mut cur_reply = String::new();

    let flush = |turns: &mut Vec<(i64, String, String)>, t: i64, u: &str, r: &str| {
        if !u.is_empty() || !r.is_empty() {
            turns.push((t, u.to_string(), r.to_string()));
        }
    };

    for ev in events {
        let etype = ev.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let turn = ev.get("turn").and_then(|v| v.as_i64()).unwrap_or(cur_turn);
        match etype {
            "turn_start" => {
                if !cur_user.is_empty() || !cur_reply.is_empty() {
                    flush(&mut turns, cur_turn, &cur_user, &cur_reply);
                }
                cur_turn = turn;
                cur_user = ev
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                cur_reply.clear();
            }
            "final" => {
                cur_reply = ev
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
            }
            "error" | "stopped" => {
                if cur_reply.is_empty() {
                    let msg = ev.get("message").and_then(|v| v.as_str()).unwrap_or("").trim();
                    if !msg.is_empty() {
                        cur_reply = format!("[{etype}] {msg}");
                    }
                }
            }
            _ => {}
        }
    }
    flush(&mut turns, cur_turn, &cur_user, &cur_reply);

    if turns.is_empty() {
        return "Previous session had no recorded user turns.".to_string();
    }

    let recent = if turns.len() > 8 {
        &turns[turns.len() - 8..]
    } else {
        &turns[..]
    };

    let mut lines = vec!["Previous conversation summary (reconstructed from local logs):".to_string()];
    for (idx, (t, user, reply)) in recent.iter().enumerate() {
        let label = if *t > 0 { *t } else { (idx + 1) as i64 };
        if !user.is_empty() {
            lines.push(format!("Turn {label} User: {}", truncate(user, 500)));
        }
        if !reply.is_empty() {
            lines.push(format!("Turn {label} Assistant: {}", truncate(reply, 600)));
        }
    }
    lines.join("\n")
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct IndexFile {
    version: i64,
    sessions: HashMap<String, SessionRecord>,
}

pub struct SessionStore {
    pub home: PathBuf,
    pub sessions_dir: PathBuf,
    pub index_path: PathBuf,
    lock: Mutex<()>,
}

impl SessionStore {
    pub fn new(home: impl AsRef<Path>) -> Self {
        let home = home.as_ref().to_path_buf();
        let sessions_dir = home.join("sessions");
        let index_path = sessions_dir.join("index.json");
        Self {
            home,
            sessions_dir,
            index_path,
            lock: Mutex::new(()),
        }
    }

    pub fn make_session_id(&self) -> String {
        let _guard = self.lock.lock().unwrap();
        let now = Local::now();
        let micros = now.timestamp_subsec_micros();
        let base = format!("{}-{:06}", now.format("%Y%m%d-%H%M%S"), micros);
        let mut candidate = base.clone();
        let mut n = 1;
        while self.sessions_dir.join(format!("{candidate}.jsonl")).exists() {
            candidate = format!("{base}-{n}");
            n += 1;
        }
        candidate
    }

    pub fn log_path(&self, session_id: &str) -> PathBuf {
        self.sessions_dir.join(format!("{session_id}.jsonl"))
    }

    fn load_index_unlocked(&self) -> HashMap<String, SessionRecord> {
        if !self.index_path.is_file() {
            return HashMap::new();
        }
        let Ok(raw) = fs::read_to_string(&self.index_path) else {
            return HashMap::new();
        };
        if let Ok(idx) = serde_json::from_str::<IndexFile>(&raw) {
            return idx.sessions;
        }
        // Fallback if stored as a raw map of records
        if let Ok(val) = serde_json::from_str::<Map<String, Value>>(&raw) {
            if let Some(sessions_val) = val.get("sessions") {
                if let Ok(map) = serde_json::from_value::<HashMap<String, SessionRecord>>(sessions_val.clone()) {
                    return map;
                }
            }
        }
        HashMap::new()
    }

    fn save_index_unlocked(&self, sessions: &HashMap<String, SessionRecord>) {
        let _ = fs::create_dir_all(&self.sessions_dir);
        let idx = IndexFile {
            version: INDEX_VERSION,
            sessions: sessions.clone(),
        };
        if let Ok(json_str) = serde_json::to_string_pretty(&idx) {
            let tmp = self.index_path.with_extension("json.tmp");
            if fs::write(&tmp, &json_str).is_ok() {
                if fs::rename(&tmp, &self.index_path).is_err() {
                    let _ = fs::write(&self.index_path, &json_str);
                    let _ = fs::remove_file(&tmp);
                }
            }
        }
    }

    fn derive_record_from_jsonl(path: &Path) -> Option<SessionRecord> {
        let sid = path.file_stem()?.to_string_lossy().to_string();
        let events = read_session(path).ok()?;
        let mut turn_count = 0_i64;
        let mut last_turn = 0_i64;
        let mut workspace = String::new();
        let mut title = String::new();
        let mut outcome = String::new();
        let mut backend = String::new();
        let mut chat_url = String::new();

        for ev in &events {
            let etype = ev.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if let Some(t) = ev.get("turn").and_then(|v| v.as_i64()) {
                if t > last_turn {
                    last_turn = t;
                }
            }
            if etype == "turn_start" {
                turn_count += 1;
                if title.is_empty() {
                    if let Some(txt) = ev.get("text").and_then(|v| v.as_str()) {
                        title = truncate(txt.trim(), 120);
                    }
                }
                if workspace.is_empty() {
                    if let Some(ws) = ev.get("workspace").and_then(|v| v.as_str()) {
                        workspace = ws.to_string();
                    }
                }
            } else if etype == "turn_end" {
                if let Some(o) = ev.get("outcome").and_then(|v| v.as_str()) {
                    outcome = o.to_string();
                }
            }
            if backend.is_empty() {
                if let Some(b) = ev.get("backend").and_then(|v| v.as_str()) {
                    backend = normalize_backend(b);
                }
            }
            if chat_url.is_empty() {
                if let Some(u) = ev.get("chat_url").and_then(|v| v.as_str()) {
                    chat_url = u.to_string();
                }
            }
        }

        let mtime = fs::metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64())
            .unwrap_or_else(now_epoch_f64);

        Some(SessionRecord {
            id: sid,
            backend: if backend.is_empty() { "unknown".to_string() } else { backend },
            workspace,
            title: if title.is_empty() { "(untitled session)".to_string() } else { title },
            turn_count,
            last_turn,
            chat_url,
            created_at: mtime,
            updated_at: mtime,
            outcome,
        })
    }

    pub fn upsert(
        &self,
        session_id: &str,
        backend: Option<&str>,
        workspace: Option<&str>,
        title: Option<&str>,
        turn_count: Option<i64>,
        last_turn: Option<i64>,
        chat_url: Option<&str>,
        updated_at: Option<f64>,
        outcome: Option<&str>,
    ) -> SessionRecord {
        let _guard = self.lock.lock().unwrap();
        let mut sessions = self.load_index_unlocked();
        let now = now_epoch_f64();
        let rec = sessions.entry(session_id.to_string()).or_insert_with(|| SessionRecord {
            id: session_id.to_string(),
            backend: "unknown".to_string(),
            workspace: String::new(),
            title: String::new(),
            turn_count: 0,
            last_turn: 0,
            chat_url: String::new(),
            created_at: now,
            updated_at: now,
            outcome: String::new(),
        });
        if let Some(b) = backend {
            rec.backend = normalize_backend(b);
        }
        if let Some(ws) = workspace {
            rec.workspace = ws.to_string();
        }
        if let Some(t) = title {
            if !t.is_empty() {
                rec.title = truncate(t.trim(), 120);
            }
        }
        if let Some(tc) = turn_count {
            rec.turn_count = tc;
        }
        if let Some(lt) = last_turn {
            rec.last_turn = lt;
        }
        if let Some(url) = chat_url {
            rec.chat_url = url.to_string();
        }
        if let Some(out) = outcome {
            rec.outcome = out.to_string();
        }
        rec.updated_at = updated_at.unwrap_or(now);
        let cloned = rec.clone();
        self.save_index_unlocked(&sessions);
        cloned
    }

    pub fn record_turn_start(
        &self,
        session_id: &str,
        backend: &str,
        workspace: &str,
        user_text: &str,
        turn: i64,
        chat_url: Option<&str>,
    ) -> SessionRecord {
        let _guard = self.lock.lock().unwrap();
        let mut sessions = self.load_index_unlocked();
        let now = now_epoch_f64();
        let rec = sessions.entry(session_id.to_string()).or_insert_with(|| SessionRecord {
            id: session_id.to_string(),
            backend: normalize_backend(backend),
            workspace: workspace.to_string(),
            title: String::new(),
            turn_count: 0,
            last_turn: 0,
            chat_url: String::new(),
            created_at: now,
            updated_at: now,
            outcome: String::new(),
        });
        rec.backend = normalize_backend(backend);
        rec.workspace = workspace.to_string();
        if rec.title.is_empty() && !user_text.trim().is_empty() {
            rec.title = truncate(user_text.trim(), 120);
        }
        rec.turn_count += 1;
        if turn > rec.last_turn {
            rec.last_turn = turn;
        }
        if let Some(u) = chat_url {
            if !u.is_empty() {
                rec.chat_url = u.to_string();
            }
        }
        rec.updated_at = now;
        let cloned = rec.clone();
        self.save_index_unlocked(&sessions);
        cloned
    }

    pub fn record_turn_end(
        &self,
        session_id: &str,
        outcome: &str,
        last_turn: Option<i64>,
        chat_url: Option<&str>,
    ) -> SessionRecord {
        let _guard = self.lock.lock().unwrap();
        let mut sessions = self.load_index_unlocked();
        let now = now_epoch_f64();
        let rec = sessions.entry(session_id.to_string()).or_insert_with(|| SessionRecord {
            id: session_id.to_string(),
            backend: "unknown".to_string(),
            workspace: String::new(),
            title: String::new(),
            turn_count: 0,
            last_turn: 0,
            chat_url: String::new(),
            created_at: now,
            updated_at: now,
            outcome: String::new(),
        });
        rec.outcome = outcome.to_string();
        if let Some(lt) = last_turn {
            if lt > rec.last_turn {
                rec.last_turn = lt;
            }
        }
        if let Some(u) = chat_url {
            if !u.is_empty() {
                rec.chat_url = u.to_string();
            }
        }
        rec.updated_at = now;
        let cloned = rec.clone();
        self.save_index_unlocked(&sessions);
        cloned
    }

    fn all_records_unlocked(&self) -> HashMap<String, SessionRecord> {
        let mut sessions = self.load_index_unlocked();
        if let Ok(entries) = fs::read_dir(&self.sessions_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                    if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                        if !sessions.contains_key(stem) {
                            if let Some(rec) = Self::derive_record_from_jsonl(&p) {
                                sessions.insert(stem.to_string(), rec);
                            }
                        }
                    }
                }
            }
        }
        sessions
    }

    pub fn list_sessions(&self, backend: Option<&str>) -> Vec<SessionRecord> {
        let _guard = self.lock.lock().unwrap();
        let sessions = self.all_records_unlocked();
        let filter_b = backend.map(normalize_backend);
        let mut out: Vec<SessionRecord> = sessions
            .into_values()
            .filter(|r| r.turn_count > 0)
            .filter(|r| {
                if let Some(ref fb) = filter_b {
                    if fb != "all" {
                        return r.backend == *fb;
                    }
                }
                true
            })
            .collect();
        out.sort_by(|a, b| {
            b.updated_at
                .partial_cmp(&a.updated_at)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        out
    }

    pub fn latest_for_backend(&self, backend: &str) -> Option<SessionRecord> {
        let norm = normalize_backend(backend);
        self.list_sessions(Some(&norm)).into_iter().next()
    }

    pub fn latest_by_backend(&self) -> HashMap<String, SessionRecord> {
        let all = self.list_sessions(None);
        let mut out: HashMap<String, SessionRecord> = HashMap::new();
        for rec in all {
            out.entry(rec.backend.clone()).or_insert(rec);
        }
        out
    }

    pub fn get_session(&self, session_id: &str) -> Option<SessionRecord> {
        let _guard = self.lock.lock().unwrap();
        let sessions = self.all_records_unlocked();
        sessions.get(session_id).cloned()
    }

    pub fn load_events(&self, session_id: &str) -> Vec<Event> {
        let path = self.log_path(session_id);
        if !path.is_file() {
            return Vec::new();
        }
        read_session(&path).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{EventFactory, SessionLog};
    use tempfile::TempDir;

    fn write_sample_log(home: &Path, sid: &str, user_text: &str, final_text: &str, turn: i64) {
        let log = SessionLog::new(home, Some(sid));
        let f = EventFactory::new();
        f.set_turn(Some(turn));
        let mut ts = Map::new();
        ts.insert("text".into(), json!(user_text));
        ts.insert("workspace".into(), json!("C:/ws"));
        log.write(&f.make("turn_start", ts));

        let mut fin = Map::new();
        fin.insert("message".into(), json!(final_text));
        fin.insert("step".into(), json!(1));
        log.write(&f.make("final", fin));

        let mut te = Map::new();
        te.insert("outcome".into(), json!("final"));
        log.write(&f.make("turn_end", te));
    }

    #[test]
    fn per_engine_latest_and_filtering() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path());

        write_sample_log(tmp.path(), "s-cop", "Copilot task", "Copilot done", 1);
        store.upsert("s-cop", Some("copilot"), Some("C:/ws1"), Some("Copilot task"), Some(1), Some(1), Some("https://copilot.microsoft.com/chats/c1"), Some(1000.0), None);

        write_sample_log(tmp.path(), "s-gem-1", "Gemini old", "Old done", 1);
        store.upsert("s-gem-1", Some("gemini"), Some("C:/ws1"), Some("Gemini old"), Some(1), Some(1), Some("https://gemini.google.com/app/old123"), Some(2000.0), None);

        write_sample_log(tmp.path(), "s-gem-2", "Gemini new", "New done", 2);
        store.upsert("s-gem-2", Some("gemini"), Some("C:/ws2"), Some("Gemini new"), Some(2), Some(2), Some("https://gemini.google.com/app/new456"), Some(3000.0), None);

        write_sample_log(tmp.path(), "s-ds", "DeepSeek task", "DS done", 1);
        store.upsert("s-ds", Some("deepseek"), Some("C:/ws3"), Some("DeepSeek task"), Some(1), Some(1), Some("https://chat.deepseek.com/a/chat/s/ds789"), Some(2500.0), None);

        // Empty 0-turn session must not shadow latest Copilot
        store.upsert("s-empty", Some("copilot"), Some("C:/ws1"), None, Some(0), None, None, Some(9999.0), None);

        assert_eq!(store.latest_for_backend("web").unwrap().id, "s-cop");
        assert_eq!(store.latest_for_backend("gemini").unwrap().id, "s-gem-2");
        assert_eq!(store.latest_for_backend("deepseek").unwrap().id, "s-ds");
        assert!(store.latest_for_backend("desktop").is_none());

        let all_ids: Vec<String> = store.list_sessions(None).into_iter().map(|r| r.id).collect();
        assert_eq!(all_ids, vec!["s-gem-2", "s-ds", "s-gem-1", "s-cop"]);

        let gem_ids: Vec<String> = store.list_sessions(Some("gemini")).into_iter().map(|r| r.id).collect();
        assert_eq!(gem_ids, vec!["s-gem-2", "s-gem-1"]);
        assert_eq!(store.get_session("s-ds").unwrap().chat_url, "https://chat.deepseek.com/a/chat/s/ds789");
    }

    #[test]
    fn unindexed_jsonl_discovered_and_summarized() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path());
        write_sample_log(tmp.path(), "20261115-100000-000001", "Inspect bug", "Fixed bug", 2);

        let items = store.list_sessions(None);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "20261115-100000-000001");
        assert_eq!(items[0].backend, "unknown");
        assert_eq!(items[0].turn_count, 1);

        let events = store.load_events("20261115-100000-000001");
        assert_eq!(max_turn_number(&events), 2);
        let summary = build_fallback_summary(&events);
        assert!(summary.contains("Inspect bug"));
        assert!(summary.contains("Fixed bug"));
    }
}
