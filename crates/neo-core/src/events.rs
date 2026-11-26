use chrono::Local;
use serde_json::{json, Map, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub const SCHEMA_VERSION: i64 = 1;
pub const PREVIEW_CHARS: usize = 2000;
pub const ARG_CHARS: usize = 2000;
pub const REPLY_CHARS: usize = 4000;

pub const TURN_OUTCOMES: &[&str] = &["final", "cancelled", "ceiling", "error"];
pub const APPROVAL_KINDS: &[&str] = &["tool", "steps", "ceiling", "question"];

#[derive(Debug, Clone)]
pub struct CancelledError(pub String);

impl std::fmt::Display for CancelledError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for CancelledError {}

pub type Event = Map<String, Value>;
pub type Sink = Arc<dyn Fn(&Event) + Send + Sync>;

pub fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn truncate(text: &str, limit: usize) -> String {
    let char_count = text.chars().count();
    if char_count <= limit {
        return text.to_string();
    }
    let prefix: String = text.chars().take(limit).collect();
    format!("{prefix}\n... [truncated: {char_count} chars in total]")
}

pub fn truncate_args(args: &Value, limit: usize) -> Event {
    let mut out = Map::new();
    match args {
        Value::Object(map) => {
            for (k, v) in map {
                let next = match v {
                    Value::String(s) => Value::String(truncate(s, limit)),
                    Value::Number(_) | Value::Bool(_) | Value::Null => v.clone(),
                    other => Value::String(truncate(&other.to_string(), limit)),
                };
                out.insert(k.clone(), next);
            }
        }
        other => {
            out.insert(
                "value".to_string(),
                Value::String(truncate(&other.to_string(), limit)),
            );
        }
    }
    out
}

pub fn public_event(event: &Event) -> Event {
    let mut out = Map::new();
    for (k, v) in event {
        if k.starts_with('_') {
            continue;
        }
        if k == "event" && event.get("type").and_then(Value::as_str) == Some("subagent_event") {
            if let Value::Object(inner) = v {
                out.insert(k.clone(), Value::Object(public_event(inner)));
                continue;
            }
        }
        out.insert(k.clone(), v.clone());
    }
    out
}

pub fn validate_event(event: &Value) -> Result<(), String> {
    let obj = event
        .as_object()
        .ok_or_else(|| "event must be a JSON object".to_string())?;
    let etype = obj
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing or non-string 'type'".to_string())?;

    for key in ["v", "ts", "seq"] {
        match obj.get(key) {
            Some(Value::Number(n)) if n.as_i64().is_some() => {}
            _ => return Err(format!("{etype}: '{key}' must be int")),
        }
    }
    if let Some(turn_val) = obj.get("turn") {
        if !turn_val.is_null() && turn_val.as_i64().is_none() {
            return Err(format!("{etype}: 'turn' must be int or null"));
        }
    }

    let req_str = |k: &str| -> Result<(), String> {
        match obj.get(k) {
            Some(Value::String(_)) => Ok(()),
            _ => Err(format!("{etype}: missing or invalid string '{k}'")),
        }
    };
    let req_int = |k: &str| -> Result<(), String> {
        match obj.get(k) {
            Some(Value::Number(n)) if n.as_i64().is_some() => Ok(()),
            _ => Err(format!("{etype}: missing or invalid int '{k}'")),
        }
    };
    let req_bool = |k: &str| -> Result<(), String> {
        match obj.get(k) {
            Some(Value::Bool(_)) => Ok(()),
            _ => Err(format!("{etype}: missing or invalid bool '{k}'")),
        }
    };

    match etype {
        "turn_start" => req_str("text")?,
        "step_start" => {
            req_int("step")?;
            req_int("limit")?;
            req_int("ceiling")?;
        }
        "status" => req_str("text")?,
        "thought" => req_str("text")?,
        "reply" => {
            req_str("text")?;
            req_int("length")?;
        }
        "tool_call" => {
            req_str("name")?;
            if !obj.get("args").map(Value::is_object).unwrap_or(false) {
                return Err(format!("{etype}: 'args' must be object"));
            }
            req_str("summary")?;
        }
        "tool_result" => {
            req_str("name")?;
            req_bool("ok")?;
            req_str("preview")?;
            req_int("length")?;
        }
        "subagent_start" => {
            req_str("sub_id")?;
            req_str("task")?;
        }
        "subagent_event" => {
            req_str("sub_id")?;
            let inner = obj
                .get("event")
                .ok_or_else(|| format!("{etype}: missing 'event'"))?;
            validate_event(inner)?;
        }
        "subagent_end" => {
            req_str("sub_id")?;
            req_str("outcome")?;
            req_str("message")?;
            let out = obj.get("outcome").and_then(Value::as_str).unwrap_or("");
            if !TURN_OUTCOMES.contains(&out) {
                return Err(format!("{etype}: invalid outcome {out:?}"));
            }
        }
        "approval_request" => {
            req_str("id")?;
            req_str("kind")?;
            req_str("summary")?;
            let k = obj.get("kind").and_then(Value::as_str).unwrap_or("");
            if !APPROVAL_KINDS.contains(&k) {
                return Err(format!("{etype}: invalid kind {k:?}"));
            }
        }
        "approval_result" => {
            req_str("id")?;
            req_str("kind")?;
            match obj.get("answer") {
                Some(Value::String(_)) | Some(Value::Bool(_)) => {}
                Some(Value::Number(n)) if n.as_i64().is_some() => {}
                _ => return Err(format!("{etype}: invalid 'answer'")),
            }
            req_bool("auto")?;
            let k = obj.get("kind").and_then(Value::as_str).unwrap_or("");
            if !APPROVAL_KINDS.contains(&k) {
                return Err(format!("{etype}: invalid kind {k:?}"));
            }
        }
        "final" => req_str("message")?,
        "error" => {
            req_str("message")?;
            req_bool("fatal")?;
        }
        "turn_end" => {
            req_str("outcome")?;
            let out = obj.get("outcome").and_then(Value::as_str).unwrap_or("");
            if !TURN_OUTCOMES.contains(&out) {
                return Err(format!("{etype}: invalid outcome {out:?}"));
            }
        }
        other => return Err(format!("unknown event type {other:?}")),
    }

    Ok(())
}

pub struct EventFactory {
    seq: AtomicU64,
    turn: Mutex<Option<i64>>,
}

impl Default for EventFactory {
    fn default() -> Self {
        Self::new()
    }
}

impl EventFactory {
    pub fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            turn: Mutex::new(None),
        }
    }

    pub fn turn(&self) -> Option<i64> {
        *self.turn.lock().unwrap()
    }

    pub fn set_turn(&self, turn: Option<i64>) {
        *self.turn.lock().unwrap() = turn;
    }

    pub fn next_turn(&self) -> i64 {
        let mut g = self.turn.lock().unwrap();
        let next = g.unwrap_or(0) + 1;
        *g = Some(next);
        next
    }

    pub fn make(&self, etype: &str, extra: Event) -> Event {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let turn_val = match self.turn() {
            Some(t) => Value::from(t),
            None => Value::Null,
        };
        let mut ev = Map::new();
        ev.insert("v".to_string(), json!(SCHEMA_VERSION));
        ev.insert("type".to_string(), json!(etype));
        ev.insert("ts".to_string(), json!(now_epoch_ms()));
        ev.insert("seq".to_string(), json!(seq));
        ev.insert("turn".to_string(), turn_val);
        for (k, v) in extra {
            ev.insert(k, v);
        }
        ev
    }
}

pub struct SessionLog {
    pub dir: PathBuf,
    pub path: PathBuf,
    lock: Mutex<()>,
}

impl SessionLog {
    pub fn new(home: &Path, stamp: Option<&str>) -> Self {
        let dir = home.join("sessions");
        let name = stamp.map(str::to_string).unwrap_or_else(|| {
            Local::now().format("%Y%m%d-%H%M%S-%6f").to_string()
        });
        let path = dir.join(format!("{name}.jsonl"));
        Self {
            dir,
            path,
            lock: Mutex::new(()),
        }
    }

    pub fn write(&self, event: &Event) {
        let pub_ev = public_event(event);
        if let Ok(line) = serde_json::to_string(&Value::Object(pub_ev)) {
            let _g = self.lock.lock().unwrap();
            let _ = fs::create_dir_all(&self.dir);
            if let Ok(mut fh) = OpenOptions::new().create(true).append(true).open(&self.path) {
                let _ = writeln!(fh, "{line}");
            }
        }
    }
}

pub fn read_session(path: &Path) -> Result<Vec<Event>, String> {
    let raw = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: Value =
            serde_json::from_str(trimmed).map_err(|e| format!("{}: {e}", path.display()))?;
        if let Value::Object(obj) = val {
            out.push(obj);
        }
    }
    Ok(out)
}

pub fn dedupe_status(sink: Sink) -> Sink {
    let last_key: Mutex<Option<(Option<i64>, Option<String>, String)>> = Mutex::new(None);
    Arc::new(move |event: &Event| {
        let mut inner = event;
        let mut scope: Option<String> = None;
        if event.get("type").and_then(Value::as_str) == Some("subagent_event") {
            if let Some(Value::Object(ev_obj)) = event.get("event") {
                inner = ev_obj;
                scope = event
                    .get("sub_id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
        }
        if inner.get("type").and_then(Value::as_str) == Some("status") {
            let text = inner
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let turn = event.get("turn").and_then(Value::as_i64);
            let key = (turn, scope, text);
            let mut g = last_key.lock().unwrap();
            if g.as_ref() == Some(&key) {
                return;
            }
            *g = Some(key);
        } else {
            *last_key.lock().unwrap() = None;
        }
        sink(event);
    })
}

pub fn fanout(sinks: Vec<Sink>) -> Sink {
    Arc::new(move |event: &Event| {
        for s in &sinks {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| s(event)));
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_round_trip_and_validation() {
        let f = EventFactory::new();
        f.set_turn(Some(3));
        let ev = f.make(
            "step_start",
            Map::from_iter([
                ("step".into(), json!(1)),
                ("limit".into(), json!(10)),
                ("ceiling".into(), json!(255)),
            ]),
        );
        let val = Value::Object(ev.clone());
        assert!(validate_event(&val).is_ok());

        let bad = json!({"v": 1, "type": "turn_end", "ts": 1, "seq": 1, "turn": 1, "outcome": "finished"});
        assert!(validate_event(&bad).is_err());
    }

    #[test]
    fn public_strips_private_recursively() {
        let ev: Event = serde_json::from_value(json!({
            "type": "subagent_event",
            "_x": 1,
            "event": {"type": "reply", "_full": "secret", "text": "t"}
        }))
        .unwrap();
        let pub_ev = public_event(&ev);
        assert!(!pub_ev.contains_key("_x"));
        let inner = pub_ev.get("event").unwrap().as_object().unwrap();
        assert!(!inner.contains_key("_full"));
        assert_eq!(inner.get("text").and_then(Value::as_str), Some("t"));
    }

    #[test]
    fn session_log_and_dedupe() {
        let dir = tempfile::tempdir().unwrap();
        let log = SessionLog::new(dir.path(), Some("t1"));
        assert!(!log.path.exists());
        let f = EventFactory::new();
        f.set_turn(Some(1));
        log.write(&f.make("turn_start", Map::from_iter([("text".into(), json!("hi"))])));
        log.write(&f.make(
            "reply",
            Map::from_iter([
                ("text".into(), json!("r")),
                ("length".into(), json!(1)),
                ("_full".into(), json!("FULL")),
            ]),
        ));
        log.write(&f.make("turn_end", Map::from_iter([("outcome".into(), json!("final"))])));
        let back = read_session(&log.path).unwrap();
        assert_eq!(back.len(), 3);
        assert!(!back[1].contains_key("_full"));
    }
}
