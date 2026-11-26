use crate::cdp::CdpPage;
use crate::drivers::web_base::{WebBase, WebEngineHooks, WebOptions};
use crate::drivers::{ChatDriver, DriverError, StatusCallback};
use crate::tasks::CancelToken;
use regex::Regex;
use serde_json::Value;
use std::time::{Duration, Instant};

pub const DEFAULT_WHATSAPP_PHONE: &str = "19175123390";
pub const WHATSAPP_WEB_BASE: &str = "https://web.whatsapp.com";

pub const WHATSAPP_INPUT_SELECTORS: &[&str] = &[
    "#main footer div[contenteditable='true'][role='textbox']",
    "#main div[data-testid='conversation-compose-box-input']",
    "#main footer div[contenteditable='true']",
    "#main footer p[contenteditable='true']",
    "#main div[title*='Type a message' i][contenteditable='true']",
    "#main div[data-tab='10'][contenteditable='true']",
    "footer div[contenteditable='true'][role='textbox']",
];

pub const WHATSAPP_SUBMIT_SELECTORS: &[&str] = &[
    "#main button[data-testid='send']",
    "#main span[data-testid='send']",
    "#main button[aria-label*='Send' i]",
    "#main span[data-icon='send']",
    "button[data-testid='send']",
    "button[aria-label*='Send' i]",
];

pub const WHATSAPP_INCOMING_SELECTORS: &[&str] = &[
    "#main div[data-testid='msg-container']:has([data-testid='tail-in'], [data-icon='tail-in'])",
    "#main div.message-in",
    "#main [class*='message-in']",
    "div.message-in",
    "[class*='message-in']",
];

pub const WHATSAPP_TYPING_SELECTORS: &[&str] = &[
    "#main header span[title*='typing' i]",
    "#main header span:has-text('typing...')",
    "span[title*='typing' i]",
];

pub fn is_whatsapp_url(url: &str) -> bool {
    let low = url.trim().to_lowercase();
    low.contains("web.whatsapp.com") || low.contains("wa.me")
}

pub fn is_dummy_template_example(obj: &Value) -> bool {
    let Some(map) = obj.as_object() else {
        return false;
    };
    if let Some(args) = map.get("arguments").and_then(|v| v.as_object()) {
        if args.get("name").and_then(|v| v.as_str()) == Some("skill-name") {
            return true;
        }
        if matches!(
            args.get("path").and_then(|v| v.as_str()),
            Some("relative/path.txt" | "relative/path")
        ) {
            return true;
        }
        if args.get("command").and_then(|v| v.as_str()) == Some("command text") {
            return true;
        }
    }
    map.get("type").and_then(|v| v.as_str()) == Some("final")
        && map.get("message").and_then(|v| v.as_str()) == Some("answer to the user")
}

pub fn clean_whatsapp_web_text(raw: &str) -> String {
    let mut text = raw.trim().to_string();
    let dir_marks = Regex::new(r"[\u200e\u200f\u200b\u202a-\u202e]").unwrap();
    text = dir_marks.replace_all(&text, "").to_string();

    let preamble = Regex::new(r"(?i)^WhatsApp said\s*:?\s*").unwrap();
    text = preamble.replace(&text, "").to_string();

    let ts = Regex::new(
        r"(?i)(?:\r?\n|\s)*(?:Edited\s+)?\b\d{1,2}:\d{2}(?:[\s\u202f]*(?:AM|PM))?\s*(?:✓|✔)?\s*$",
    )
    .unwrap();
    text = ts.replace(&text, "").trim().to_string();

    if !text.contains('{') {
        return text;
    }

    // Prefer last real action JSON object (skipping dummy template examples)
    let spans = crate::protocol::scan_objects(&text);
    let mut real_last: Option<&str> = None;
    let mut any_last: Option<&str> = None;
    for (s, e) in spans {
        let slice = &text[s..e];
        if let Ok(v) = serde_json::from_str::<Value>(slice) {
            if let Some(t) = v.get("type").and_then(|x| x.as_str()) {
                if matches!(t, "tool" | "tools" | "final" | "ask_user" | "step") {
                    any_last = Some(slice);
                    if !is_dummy_template_example(&v) {
                        real_last = Some(slice);
                    }
                }
            }
        }
    }
    if let Some(r) = real_last.or(any_last) {
        return r.trim().to_string();
    }
    text
}

struct WhatsAppHooks;

impl WebEngineHooks for WhatsAppHooks {
    fn ready_url(&self, url: &str) -> bool {
        is_whatsapp_url(url)
    }

    fn own_page_url(&self, url: &str) -> bool {
        is_whatsapp_url(url)
    }

    fn is_thread_url(&self, _url: &str) -> bool {
        false
    }

    fn auth_domains(&self) -> &'static [&'static str] {
        &["web.whatsapp.com", "whatsapp.com"]
    }
}

pub struct WhatsAppWebDriver {
    base: WebBase,
    hooks: WhatsAppHooks,
    pub phone: String,
    pub contact: String,
    pub enabled: bool,
}

impl WhatsAppWebDriver {
    pub fn new(phone: &str, contact: &str, mut opts: WebOptions, enabled: bool) -> Result<Self, DriverError> {
        let p = if phone.trim().is_empty() {
            DEFAULT_WHATSAPP_PHONE
        } else {
            phone.trim()
        };
        if opts.url.trim().is_empty() {
            opts.url = format!("{WHATSAPP_WEB_BASE}/send/?phone={p}");
        }
        Ok(Self {
            base: WebBase::new(opts)?,
            hooks: WhatsAppHooks,
            phone: p.to_string(),
            contact: contact.trim().to_string(),
            enabled,
        })
    }

    fn find_input(&self, page: &CdpPage, timeout_ms: u64, cancel: Option<&CancelToken>) -> Result<String, DriverError> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        while Instant::now() < deadline {
            if cancel.is_some_and(CancelToken::is_set) {
                return Err(DriverError::Cancelled("cancelled while finding WhatsApp input".into()));
            }
            if let Some(sel) = page.find_first_visible(WHATSAPP_INPUT_SELECTORS) {
                return Ok(sel);
            }
            std::thread::sleep(Duration::from_millis(400));
        }
        Err(DriverError::Message("Timed out waiting for WhatsApp compose input".into()))
    }
}

impl ChatDriver for WhatsAppWebDriver {
    fn send_message(
        &mut self,
        prompt: &str,
        timeout_secs: f64,
        cancel: Option<&CancelToken>,
        status_callback: Option<&StatusCallback>,
    ) -> Result<String, DriverError> {
        if !self.enabled {
            return Err(DriverError::Message(
                "WhatsAppWebDriver is currently disabled by default.".to_string(),
            ));
        }
        self.base.connect(&self.hooks, 60.0, cancel, status_callback)?;
        let page = self.base.page()?;
        let input_sel = self.find_input(page, 45_000, cancel)?;

        let (prior_count, prior_sel_opt) = page.count_matches(WHATSAPP_INCOMING_SELECTORS);
        let bubble_sel = prior_sel_opt.unwrap_or_else(|| "div.message-in".to_string());
        let prior_last = if prior_count > 0 {
            page.last_text(&bubble_sel)
        } else {
            String::new()
        };

        page.focus_and_clear(&input_sel);
        page.insert_text(prompt)?;
        std::thread::sleep(Duration::from_millis(300));
        if !page.click_selector(WHATSAPP_SUBMIT_SELECTORS) {
            page.press_enter();
        }

        if let Some(cb) = status_callback {
            cb("Prompt submitted to WhatsApp Web, waiting for reply...");
        }

        let start = Instant::now();
        let timeout = Duration::from_secs_f64(timeout_secs.max(30.0));
        let mut last_seen = String::new();
        let mut stable = 0;

        while start.elapsed() < timeout {
            std::thread::sleep(Duration::from_secs(1));
            if cancel.is_some_and(CancelToken::is_set) {
                return Err(DriverError::Cancelled("cancelled while waiting for WhatsApp reply".into()));
            }
            let typing = page.find_first_visible(WHATSAPP_TYPING_SELECTORS).is_some();
            if typing {
                continue;
            }
            let (cur_count, cur_sel_opt) = page.count_matches(WHATSAPP_INCOMING_SELECTORS);
            let active_sel = cur_sel_opt.as_deref().unwrap_or(&bubble_sel);
            let raw = if cur_count > prior_count {
                page.last_text(active_sel)
            } else if cur_count > 0 {
                let t = page.last_text(active_sel);
                if t != prior_last { t } else { String::new() }
            } else {
                String::new()
            };

            let cleaned = clean_whatsapp_web_text(&raw);
            if cleaned.is_empty() {
                continue;
            }
            if cleaned == last_seen {
                stable += 1;
                if stable >= 2 {
                    return Ok(cleaned);
                }
            } else {
                last_seen = cleaned;
                stable = 0;
            }
        }

        if !last_seen.is_empty() {
            return Ok(last_seen);
        }
        Err(DriverError::Message(format!(
            "WhatsApp Web did not receive a reply within {:.0}s.",
            timeout_secs
        )))
    }

    fn new_conversation(&mut self) -> Result<(), DriverError> {
        if !self.enabled {
            return Err(DriverError::Message("WhatsAppWebDriver is currently disabled.".into()));
        }
        self.base.connect(&self.hooks, 45.0, None, None)?;
        let url = self.base.opts.url.clone();
        self.base.page()?.goto(&url)?;
        Ok(())
    }

    fn close(&mut self) {
        self.base.close();
    }

    fn engine_name(&self) -> &str {
        "whatsapp"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whatsapp_url_and_cleaning() {
        assert!(is_whatsapp_url("https://web.whatsapp.com/send/?phone=19175123390"));
        assert!(is_whatsapp_url("https://wa.me/19175123390"));
        assert!(!is_whatsapp_url("https://m365.cloud.microsoft/chat"));

        let raw = "WhatsApp said: {\"type\":\"final\",\"message\":\"hello\"}\n10:15 AM";
        assert_eq!(clean_whatsapp_web_text(raw), "{\"type\":\"final\",\"message\":\"hello\"}");

        let raw_narrow = "{\"type\":\"final\",\"message\":\"hello\"}\n10:15\u{202f}PM ✓";
        assert_eq!(clean_whatsapp_web_text(raw_narrow), "{\"type\":\"final\",\"message\":\"hello\"}");

        let raw_edited = "{\"type\":\"final\",\"message\":\"hello\"}\nEdited 9:02 am";
        assert_eq!(clean_whatsapp_web_text(raw_edited), "{\"type\":\"final\",\"message\":\"hello\"}");
    }
}
