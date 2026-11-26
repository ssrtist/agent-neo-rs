use crate::drivers::{ChatDriver, DriverError, StatusCallback};
use crate::tasks::CancelToken;
use regex::Regex;
use std::time::{Duration, Instant};

pub const STUCK_PROMPT_WARNING: &str =
    "Prompt still in Copilot input box; please click Send or press Enter in M365 Copilot.";

pub const INPUT_NAMES: &[&str] = &[
    "Message Copilot",
    "Ask Copilot",
    "Talk to Copilot",
    "Ask anything",
];

pub const PLACEHOLDERS: &[&str] = &[
    "",
    "message copilot",
    "ask copilot",
    "talk to copilot",
    "ask anything",
];

pub const EXCLUDED_WINDOW_HINTS: &[&str] = &[
    "agent-neo",
    "agent neo",
    "visual studio code",
    "vscode",
    "powershell",
    "windows terminal",
    "command prompt",
    "cmd.exe",
    "cursor",
    "antigravity",
    "google chrome",
    "microsoft edge",
];

pub fn clean_copilot_text(raw: &str) -> String {
    let mut text = raw.trim().to_string();
    if let Some(rest) = text.strip_prefix("Copilot said:") {
        text = rest.trim().to_string();
    }
    let reasoned = Regex::new(r"(?is)^Reasoned for \d+s\s*").unwrap();
    text = reasoned.replace(&text, "").trim().to_string();

    let disclaimer = Regex::new(
        r"(?is)Sensitivity label not applied\. The generated file does not contain a label and may require (?:manual labeling before saving or sharing to protect the data\.|classification\.)\s*",
    )
    .unwrap();
    text = disclaimer.replace(&text, "").trim().to_string();
    text
}

pub struct DesktopCopilotDriver;

impl DesktopCopilotDriver {
    pub fn new() -> Result<Self, DriverError> {
        #[cfg(windows)]
        {
            win_impl::get_copilot_window()?;
            Ok(Self)
        }
        #[cfg(not(windows))]
        {
            Err(DriverError::Message(
                "Desktop Copilot UIA driver is only supported on Windows".into(),
            ))
        }
    }

    pub fn is_copilot_running() -> bool {
        #[cfg(windows)]
        {
            if let Ok((auto, win)) = win_impl::get_copilot_window() {
                return win_impl::find_message_input(&auto, &win).is_ok();
            }
            false
        }
        #[cfg(not(windows))]
        {
            false
        }
    }
}

impl ChatDriver for DesktopCopilotDriver {
    fn send_message(
        &mut self,
        prompt: &str,
        timeout_secs: f64,
        cancel: Option<&CancelToken>,
        status_callback: Option<&StatusCallback>,
    ) -> Result<String, DriverError> {
        #[cfg(windows)]
        {
            win_impl::send_message(prompt, timeout_secs, cancel, status_callback)
        }
        #[cfg(not(windows))]
        {
            let _ = (prompt, timeout_secs, cancel, status_callback);
            Err(DriverError::Message(
                "Desktop Copilot UIA driver is only supported on Windows".into(),
            ))
        }
    }

    fn new_conversation(&mut self) -> Result<(), DriverError> {
        #[cfg(windows)]
        {
            win_impl::new_conversation()
        }
        #[cfg(not(windows))]
        {
            Err(DriverError::Message(
                "Desktop Copilot UIA driver is only supported on Windows".into(),
            ))
        }
    }

    fn close(&mut self) {}

    fn engine_name(&self) -> &str {
        "desktop"
    }
}

#[cfg(windows)]
mod win_impl {
    use super::*;
    use arboard::Clipboard;
    use uiautomation::controls::ControlType;
    use uiautomation::patterns::UIValuePattern;
    use uiautomation::types::TreeScope;
    use uiautomation::{UIAutomation, UIElement};

    pub fn get_copilot_window() -> Result<(UIAutomation, UIElement), DriverError> {
        let auto = UIAutomation::new()
            .map_err(|e| DriverError::Message(format!("UIAutomation init failed: {e}")))?;
        let root = auto
            .get_root_element()
            .map_err(|e| DriverError::Message(format!("UIA root failed: {e}")))?;
        let children = auto
            .create_matcher()
            .from(root)
            .depth(1)
            .timeout(3000)
            .find_all()
            .map_err(|e| DriverError::Message(format!("UIA desktop scan failed: {e}")))?;

        let mut best: Option<UIElement> = None;
        for w in children {
            let title = w.get_name().unwrap_or_default();
            let low = title.to_lowercase();
            if !low.contains("copilot") {
                continue;
            }
            if EXCLUDED_WINDOW_HINTS.iter().any(|h| low.contains(h)) {
                continue;
            }
            if low.contains("microsoft 365 copilot") {
                return Ok((auto, w));
            }
            if best.is_none() {
                best = Some(w);
            }
        }
        best.map(|w| (auto, w)).ok_or_else(|| {
            DriverError::Message(
                "Could not find a running Microsoft 365 Copilot or Windows Copilot desktop window."
                    .to_string(),
            )
        })
    }

    pub fn find_message_input(auto: &UIAutomation, win: &UIElement) -> Result<UIElement, DriverError> {
        let cond = auto
            .create_property_condition(
                uiautomation::types::UIProperty::ControlType,
                uiautomation::variants::Variant::from(ControlType::Edit as i32),
                None,
            )
            .map_err(|e| DriverError::Message(format!("UIA condition failed: {e}")))?;
        let edits = win
            .find_all(TreeScope::Descendants, &cond)
            .unwrap_or_default();
        for e in &edits {
            let nm = e.get_name().unwrap_or_default();
            if INPUT_NAMES.iter().any(|&n| n == nm) {
                return Ok(e.clone());
            }
        }
        for e in &edits {
            let nm = e.get_name().unwrap_or_default();
            if nm.contains("Copilot") || nm.contains("Ask anything") {
                return Ok(e.clone());
            }
        }
        Err(DriverError::Message(
            "Could not find 'Message Copilot' / 'Ask Copilot' edit box in Copilot window.".into(),
        ))
    }

    fn read_edit_text(edit: &UIElement) -> Option<String> {
        if let Ok(pat) = edit.get_pattern::<UIValuePattern>() {
            if let Ok(v) = pat.get_value() {
                return Some(v);
            }
        }
        edit.get_name().ok()
    }

    fn input_cleared(edit: &UIElement) -> bool {
        match read_edit_text(edit) {
            None => true,
            Some(s) => PLACEHOLDERS.contains(&s.trim().to_lowercase().as_str()),
        }
    }

    fn click_send(auto: &UIAutomation, win: &UIElement) -> bool {
        let Ok(cond) = auto.create_property_condition(
            uiautomation::types::UIProperty::ControlType,
            uiautomation::variants::Variant::from(ControlType::Button as i32),
            None,
        ) else {
            return false;
        };
        let btns = win.find_all(TreeScope::Descendants, &cond).unwrap_or_default();
        for b in btns {
            if b.get_name().unwrap_or_default() == "Send" {
                if b.click().is_ok() {
                    return true;
                }
            }
        }
        false
    }

    fn is_copilot_message_element(el: &UIElement) -> bool {
        let cls = el.get_classname().unwrap_or_default();
        let nm = el.get_name().unwrap_or_default();
        if cls.contains("fai-CopilotMessage") && nm.len() > 40 {
            return true;
        }
        if cls.to_lowercase().contains("ai-message") && !nm.is_empty() {
            return true;
        }
        matches!(el.get_control_type(), Ok(ControlType::Group)) && nm.starts_with("Copilot said:")
    }

    fn get_message_elements(auto: &UIAutomation, win: &UIElement) -> Vec<UIElement> {
        let Ok(cond) = auto.create_true_condition() else {
            return Vec::new();
        };
        let all = win.find_all(TreeScope::Descendants, &cond).unwrap_or_default();
        all.into_iter()
            .filter(is_copilot_message_element)
            .collect()
    }

    fn extract_message_text(auto: &UIAutomation, msg: &UIElement) -> String {
        let raw_name = msg.get_name().unwrap_or_default();
        let cleaned = clean_copilot_text(&raw_name);
        if !cleaned.is_empty() {
            return cleaned;
        }
        let Ok(cond) = auto.create_property_condition(
            uiautomation::types::UIProperty::ControlType,
            uiautomation::variants::Variant::from(ControlType::Text as i32),
            None,
        ) else {
            return String::new();
        };
        let texts = msg.find_all(TreeScope::Descendants, &cond).unwrap_or_default();
        let mut parts = Vec::new();
        for t in texts {
            let nm = t.get_name().unwrap_or_default();
            if !nm.is_empty() && !nm.starts_with("Copilot said:") {
                parts.push(nm);
            }
        }
        clean_copilot_text(&parts.join("\n"))
    }

    fn has_completion_button(auto: &UIAutomation, msg: &UIElement) -> bool {
        let Ok(cond) = auto.create_property_condition(
            uiautomation::types::UIProperty::ControlType,
            uiautomation::variants::Variant::from(ControlType::Button as i32),
            None,
        ) else {
            return false;
        };
        let btns = msg.find_all(TreeScope::Descendants, &cond).unwrap_or_default();
        btns.iter().any(|b| {
            let nm = b.get_name().unwrap_or_default();
            nm == "Copy Response" || nm == "I like something"
        })
    }

    pub fn new_conversation() -> Result<(), DriverError> {
        let (auto, win) = get_copilot_window()?;
        let _ = win.set_focus();
        let Ok(cond) = auto.create_true_condition() else {
            return Ok(());
        };
        let all = win.find_all(TreeScope::Descendants, &cond).unwrap_or_default();
        for d in all {
            let nm = d.get_name().unwrap_or_default().to_lowercase();
            if nm.contains("new chat") || nm.contains("new topic") || nm.contains("start new chat") {
                if d.click().is_ok() {
                    std::thread::sleep(Duration::from_millis(1200));
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    pub fn send_message(
        prompt: &str,
        timeout_secs: f64,
        cancel: Option<&CancelToken>,
        status_callback: Option<&StatusCallback>,
    ) -> Result<String, DriverError> {
        let (auto, win) = get_copilot_window()?;
        let _ = win.set_focus();

        let prior_msgs = get_message_elements(&auto, &win);
        let prior_count = prior_msgs.len();
        let prior_last_name = prior_msgs
            .last()
            .and_then(|e| e.get_name().ok())
            .unwrap_or_default();

        let edit = find_message_input(&auto, &win)?;
        let _ = edit.set_focus();
        std::thread::sleep(Duration::from_millis(250));

        // Clear residual draft and paste prompt via Windows clipboard
        let _ = edit.send_keys("{ctrl}a{BACKSPACE}", 20);
        std::thread::sleep(Duration::from_millis(150));

        let mut clip = Clipboard::new()
            .map_err(|e| DriverError::Message(format!("clipboard open failed: {e}")))?;
        clip.set_text(prompt.to_string())
            .map_err(|e| DriverError::Message(format!("clipboard write failed: {e}")))?;
        let _ = edit.send_keys("{ctrl}v", 20);
        std::thread::sleep(Duration::from_millis(400));

        if !click_send(&auto, &win) {
            let _ = edit.send_keys("{ENTER}", 20);
        }
        std::thread::sleep(Duration::from_secs(1));
        if !input_cleared(&edit) {
            for attempt in 1..=3 {
                if let Some(cb) = status_callback {
                    cb(&format!(
                        "Prompt not sent yet (input box not empty); retry {attempt}/3 with focus..."
                    ));
                }
                let _ = win.set_focus();
                let _ = edit.set_focus();
                std::thread::sleep(Duration::from_millis(300));
                if input_cleared(&edit) {
                    break;
                }
                if !click_send(&auto, &win) {
                    let _ = edit.send_keys("{ENTER}", 20);
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            if !input_cleared(&edit) {
                if let Some(cb) = status_callback {
                    cb(STUCK_PROMPT_WARNING);
                }
            }
        }

        if let Some(cb) = status_callback {
            cb("Prompt submitted, waiting for Copilot generation...");
        }

        let start = Instant::now();
        let timeout = Duration::from_secs_f64(timeout_secs.max(30.0));
        let mut last_seen = String::new();
        let mut stable = 0;

        while start.elapsed() < timeout {
            std::thread::sleep(Duration::from_millis(800));
            if cancel.is_some_and(CancelToken::is_set) {
                return Err(DriverError::Cancelled(
                    "cancelled while waiting for the desktop Copilot reply".into(),
                ));
            }

            let cur = get_message_elements(&auto, &win);
            let latest = if cur.len() > prior_count {
                cur.last()
            } else if let Some(last) = cur.last() {
                if last.get_name().unwrap_or_default() != prior_last_name {
                    Some(last)
                } else {
                    None
                }
            } else {
                None
            };

            let Some(msg_el) = latest else {
                continue;
            };
            let current_text = extract_message_text(&auto, msg_el);
            if has_completion_button(&auto, msg_el) && !current_text.is_empty() {
                return Ok(current_text);
            }
            if !current_text.is_empty() && current_text == last_seen {
                stable += 1;
                if stable >= 3 {
                    return Ok(current_text);
                }
            } else {
                last_seen = current_text;
                stable = 0;
            }
        }

        if !last_seen.is_empty() {
            return Ok(last_seen);
        }
        Err(DriverError::Message(format!(
            "M365 Copilot desktop app did not respond within {:.0}s.",
            timeout_secs
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_desktop_text_strips_headers_and_disclaimer() {
        let raw = "Copilot said:\nReasoned for 8s\nSensitivity label not applied. The generated file does not contain a label and may require classification.\n{\"type\":\"final\",\"message\":\"ok\"}";
        assert_eq!(clean_copilot_text(raw), "{\"type\":\"final\",\"message\":\"ok\"}");
    }
}
