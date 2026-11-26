use super::{ChatDriver, DriverError, StatusCallback};
use crate::tasks::CancelToken;
use regex::Regex;
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const TURN_MARKERS: &[&str] = &[
    "USER REQUEST:\n",
    "CURRENT USER REQUEST / NEXT STEP:\n",
    "TASK:\n",
];

pub fn demo_script() -> Value {
    json!({
        "scenarios": [
            {
                "match": "demo|hello|hi",
                "replies": [
                    {"type": "tool", "name": "list_dir", "arguments": {"path": "."}},
                    {"type": "final", "message": "Hello from Agent Neo (fake backend)! Workspace checked."}
                ]
            }
        ],
        "fallback": {"type": "final", "message": "Done (fake backend)."}
    })
}

pub fn load_script(path: Option<&Path>) -> Result<Value, String> {
    match path {
        None => Ok(demo_script()),
        Some(p) => {
            let raw = fs::read_to_string(p)
                .map_err(|e| format!("failed to read fake script {}: {e}", p.display()))?;
            let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
            serde_json::from_str::<Value>(clean)
                .map_err(|e| format!("invalid JSON in fake script {}: {e}", p.display()))
        }
    }
}

#[derive(Debug, Default)]
pub struct FakeState {
    pub prompts: Vec<String>,
    pub new_conversations: usize,
    pub closed: bool,
    pub children: Vec<Arc<Mutex<FakeState>>>,
}

pub struct FakeChatDriver {
    script: Value,
    queue: Vec<Value>,
    index: usize,
    in_turn: bool,
    pub supports_child: bool,
    pub state: Arc<Mutex<FakeState>>,
    pub chat_url: String,
    pub engine: String,
}

impl FakeChatDriver {
    pub fn new(script: Value) -> Self {
        let initial_queue = script
            .get("replies")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Self {
            script,
            queue: initial_queue,
            index: 0,
            in_turn: false,
            supports_child: true,
            state: Arc::new(Mutex::new(FakeState::default())),
            chat_url: "https://copilot.microsoft.com/chats/fake-session".to_string(),
            engine: "fake".to_string(),
        }
    }

    pub fn from_replies(replies: Vec<Value>) -> Self {
        Self::new(json!({ "replies": replies }))
    }

    fn extract_turn_text(prompt: &str) -> Option<String> {
        let trimmed = prompt.trim();
        let is_system_or_sub = trimmed.starts_with("You are the reasoning component")
            || trimmed.starts_with("YOU ARE RUNNING AS A SUB-AGENT")
            || trimmed.contains("RESUMED FROM PREVIOUS COMPACTED")
            || trimmed.contains("Resumed Agent Neo session");
        if !is_system_or_sub {
            // Check direct TASK:\n for subagents or first prompt
            if let Some(pos) = prompt.rfind("TASK:\n") {
                return Some(prompt[pos + "TASK:\n".len()..].trim().to_string());
            }
            return None;
        }
        for marker in TURN_MARKERS {
            if let Some(pos) = prompt.rfind(marker) {
                return Some(prompt[pos + marker.len()..].trim().to_string());
            }
        }
        None
    }

    fn select_queue_for_prompt(&mut self, prompt: &str) {
        if let Some(turn_text) = Self::extract_turn_text(prompt) {
            if let Some(scenarios) = self.script.get("scenarios").and_then(|v| v.as_array()) {
                for sc in scenarios {
                    if let Some(pat) = sc.get("match").and_then(|v| v.as_str()) {
                        if let Ok(re) = Regex::new(&format!("(?i){pat}")) {
                            if re.is_match(&turn_text) {
                                self.queue = sc
                                    .get("replies")
                                    .and_then(|v| v.as_array())
                                    .cloned()
                                    .unwrap_or_default();
                                self.index = 0;
                                return;
                            }
                        }
                    }
                }
            }
        }
        if !self.in_turn {
            if let Some(r) = self.script.get("replies").and_then(|v| v.as_array()) {
                self.queue = r.clone();
                self.index = 0;
            }
        }
    }
}

impl ChatDriver for FakeChatDriver {
    fn send_message(
        &mut self,
        prompt: &str,
        _timeout_secs: f64,
        cancel: Option<&CancelToken>,
        _status_callback: Option<&StatusCallback>,
    ) -> Result<String, DriverError> {
        self.state.lock().unwrap().prompts.push(prompt.to_string());

        if Self::extract_turn_text(prompt).is_some() || !self.in_turn {
            self.select_queue_for_prompt(prompt);
            self.in_turn = true;
        }

        let item = if self.index < self.queue.len() {
            let v = self.queue[self.index].clone();
            self.index += 1;
            v
        } else {
            self.script
                .get("fallback")
                .cloned()
                .unwrap_or_else(|| json!({"type": "final", "message": "fallback"}))
        };

        if let Some(delay) = item.get("delay").and_then(|v| v.as_f64()) {
            if delay > 0.0 {
                if let Some(tok) = cancel {
                    if tok.wait(Duration::from_secs_f64(delay)) {
                        return Err(DriverError::Cancelled("cancelled while waiting for fake reply".into()));
                    }
                } else {
                    std::thread::sleep(Duration::from_secs_f64(delay));
                }
            }
        }

        if let Some(err) = item.get("error").and_then(|v| v.as_str()) {
            return Err(DriverError::Message(err.to_string()));
        }

        let payload = item.get("reply").unwrap_or(&item);
        match payload {
            Value::String(s) => Ok(s.clone()),
            other => Ok(other.to_string()),
        }
    }

    fn new_conversation(&mut self) -> Result<(), DriverError> {
        self.in_turn = false;
        self.state.lock().unwrap().new_conversations += 1;
        Ok(())
    }

    fn close(&mut self) {
        self.state.lock().unwrap().closed = true;
    }

    fn open_child(
        &mut self,
        _cancel: Option<&CancelToken>,
    ) -> Option<Result<Box<dyn ChatDriver>, DriverError>> {
        if !self.supports_child {
            return None;
        }
        let child = FakeChatDriver::new(self.script.clone());
        self.state
            .lock()
            .unwrap()
            .children
            .push(Arc::clone(&child.state));
        Some(Ok(Box::new(child)))
    }

    fn current_chat_url(&mut self) -> String {
        self.chat_url.clone()
    }

    fn open_chat_url(&mut self, url: &str) -> bool {
        self.chat_url = url.to_string();
        true
    }

    fn engine_name(&self) -> &str {
        &self.engine
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_selection_and_fallback() {
        let mut d = FakeChatDriver::new(json!({
            "scenarios": [{"match": "^hello", "replies": [{"type": "final", "message": "a"}]}],
            "fallback": {"type": "final", "message": "fallback"}
        }));
        let r1 = d
            .send_message("You are the reasoning component...\nUSER REQUEST:\nhello", 10.0, None, None)
            .unwrap();
        assert_eq!(serde_json::from_str::<Value>(&r1).unwrap()["message"], "a");

        let r2 = d.send_message("TOOL: x", 10.0, None, None).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&r2).unwrap()["message"], "fallback");

        // A tool result quoting "USER REQUEST:" does not restart the script
        let mut d2 = FakeChatDriver::from_replies(vec![
            json!({"type": "final", "message": "1"}),
            json!({"type": "final", "message": "2"}),
        ]);
        d2.send_message("You are the reasoning component\nUSER REQUEST:\nx", 10.0, None, None).unwrap();
        let r2b = d2.send_message("RESULT:\nUSER REQUEST:\nx", 10.0, None, None).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&r2b).unwrap()["message"], "2");
    }
}
