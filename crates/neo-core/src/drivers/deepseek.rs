use crate::cdp::CdpPage;
use crate::drivers::web_base::{WebBase, WebEngineHooks, WebOptions};
use crate::drivers::{ChatDriver, DriverError, StatusCallback};
use crate::tasks::CancelToken;
use regex::Regex;
use std::time::{Duration, Instant};

pub const DEEPSEEK_WEB_URL: &str = "https://chat.deepseek.com/";

pub const DEEPSEEK_INPUT_SELECTORS: &[&str] = &[
    "textarea#chat-input",
    "textarea[placeholder*='DeepSeek' i]",
    "textarea[placeholder*='Message' i]",
    "textarea",
    "div[role='textbox'][contenteditable='true']",
];

pub const DEEPSEEK_SUBMIT_SELECTORS: &[&str] = &[
    "div[role='button']:has(svg):not([aria-disabled='true'])",
    "button[aria-label*='Send' i]",
    "button[type='submit']",
];

pub const DEEPSEEK_STOP_SELECTORS: &[&str] = &[
    "button[aria-label*='Stop' i]",
    "div[role='button'][aria-label*='Stop' i]",
    "button:has-text('Stop')",
];

pub const DEEPSEEK_BUBBLE_SELECTORS: &[&str] = &[
    ".ds-markdown--block",
    ".ds-markdown",
    "[class*='assistant' i]",
];

pub const DEEPSEEK_NEW_CHAT_SELECTORS: &[&str] = &[
    "div[role='button']:has-text('New chat')",
    "button:has-text('New chat')",
    "a:has-text('New chat')",
];

pub fn is_deepseek_login_url(url: &str) -> bool {
    let low = url.trim().to_lowercase();
    low.contains("/sign_in")
        || low.contains("/signin")
        || low.contains("/login")
        || low.contains("accounts.google.com")
        || low.contains("oauth")
}

pub fn is_deepseek_chat_url(url: &str) -> bool {
    let low = url.trim().to_lowercase();
    low.contains("chat.deepseek.com") && !is_deepseek_login_url(url)
}

pub fn is_thread_url(url: &str) -> bool {
    let low = url.trim().to_lowercase();
    low.contains("chat.deepseek.com/a/chat/s/")
}

pub fn clean_deepseek_web_text(raw: &str) -> String {
    let mut text = raw.trim().to_string();

    // Extract optional <think>...</think> block and fold into JSON action if no thought exists
    let think_re = Regex::new(r"(?is)<think>\s*(.*?)\s*</think>\s*(.*)").unwrap();
    if let Some(caps) = think_re.captures(&text.clone()) {
        let thought_txt = caps.get(1).map(|m| m.as_str().trim()).unwrap_or("");
        let rest = caps.get(2).map(|m| m.as_str().trim()).unwrap_or("");
        text = clean_deepseek_headers_and_footers(rest);
        if !thought_txt.is_empty() {
            if let Ok(mut obj) = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&text) {
                if !obj.contains_key("thought") {
                    obj.insert(
                        "thought".into(),
                        serde_json::Value::String(thought_txt.to_string()),
                    );
                    if let Ok(serialized) = serde_json::to_string(&obj) {
                        return serialized;
                    }
                }
            }
        }
        return text;
    }

    clean_deepseek_headers_and_footers(&text)
}

fn clean_deepseek_headers_and_footers(raw: &str) -> String {
    let mut text = raw.trim().to_string();
    if let Some(rest) = text.strip_prefix("DeepSeek said") {
        text = rest.trim_start_matches(':').trim().to_string();
    }
    let thought_hdr = Regex::new(r"(?is)^Thought for \d+ seconds\s*").unwrap();
    text = thought_hdr.replace(&text, "").trim().to_string();

    let footers = Regex::new(r"(?is)(?:\r?\n)*(?:Copy|Regenerate|Read again|Sources)\s*$").unwrap();
    loop {
        let next = footers.replace(&text, "").trim().to_string();
        if next == text {
            break;
        }
        text = next;
    }
    text.trim().to_string()
}

#[derive(Clone, Copy)]
struct DeepSeekHooks;

impl WebEngineHooks for DeepSeekHooks {
    fn ready_url(&self, url: &str) -> bool {
        is_deepseek_chat_url(url)
    }

    fn own_page_url(&self, url: &str) -> bool {
        url.to_lowercase().contains("chat.deepseek.com")
    }

    fn is_thread_url(&self, url: &str) -> bool {
        is_thread_url(url)
    }

    fn auth_domains(&self) -> &'static [&'static str] {
        &["chat.deepseek.com", "deepseek.com", "accounts.google.com"]
    }
}

pub struct DeepSeekWebDriver {
    base: WebBase,
    hooks: DeepSeekHooks,
}

impl DeepSeekWebDriver {
    pub fn new(opts: WebOptions) -> Result<Self, DriverError> {
        let mut o = opts;
        if o.url.trim().is_empty() {
            o.url = DEEPSEEK_WEB_URL.to_string();
        }
        Ok(Self {
            base: WebBase::new(o)?,
            hooks: DeepSeekHooks,
        })
    }

    fn find_input(&self, page: &CdpPage, timeout_ms: u64, cancel: Option<&CancelToken>) -> Result<String, DriverError> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        while Instant::now() < deadline {
            if cancel.is_some_and(CancelToken::is_set) {
                return Err(DriverError::Cancelled("cancelled while finding DeepSeek input".into()));
            }
            if let Some(sel) = page.find_first_visible(DEEPSEEK_INPUT_SELECTORS) {
                return Ok(sel);
            }
            std::thread::sleep(Duration::from_millis(400));
        }
        Err(DriverError::Message("Timed out waiting for DeepSeek chat input".into()))
    }
}

impl ChatDriver for DeepSeekWebDriver {
    fn send_message(
        &mut self,
        prompt: &str,
        timeout_secs: f64,
        cancel: Option<&CancelToken>,
        status_callback: Option<&StatusCallback>,
    ) -> Result<String, DriverError> {
        self.base.connect(&self.hooks, 60.0, cancel, status_callback)?;
        let page = self.base.page()?;
        let input_sel = self.find_input(page, 45_000, cancel)?;

        if cancel.is_some_and(CancelToken::is_set) {
            return Err(DriverError::Cancelled("cancelled before DeepSeek send".into()));
        }

        let (prior_count, prior_sel_opt) = page.count_matches(DEEPSEEK_BUBBLE_SELECTORS);
        let bubble_sel = prior_sel_opt.unwrap_or_else(|| ".ds-markdown".to_string());
        let prior_last = if prior_count > 0 {
            page.last_text(&bubble_sel)
        } else {
            String::new()
        };

        page.focus_and_clear(&input_sel);
        page.insert_text(prompt)?;
        std::thread::sleep(Duration::from_millis(300));

        if cancel.is_some_and(CancelToken::is_set) {
            return Err(DriverError::Cancelled("cancelled before DeepSeek submit".into()));
        }

        if !page.click_selector(&DEEPSEEK_SUBMIT_SELECTORS[1..]) {
            page.press_enter();
        }
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(400));
            if page.input_text_value(&input_sel).is_empty() {
                break;
            }
            page.press_enter();
        }

        if let Some(cb) = status_callback {
            cb("Prompt submitted in browser, waiting for DeepSeek generation...");
        }

        let start = Instant::now();
        let timeout = Duration::from_secs_f64(timeout_secs.max(30.0));
        let mut saw_stop = false;
        let mut last_seen = String::new();
        let mut stable = 0;

        while start.elapsed() < timeout {
            std::thread::sleep(Duration::from_secs(1));
            if cancel.is_some_and(CancelToken::is_set) {
                let _ = page.click_any_visible(DEEPSEEK_STOP_SELECTORS);
                return Err(DriverError::Cancelled("cancelled while DeepSeek was generating".into()));
            }

            let generating = page.find_first_visible(DEEPSEEK_STOP_SELECTORS).is_some();
            if generating {
                saw_stop = true;
                if let Some(cb) = status_callback {
                    cb("agent-neo is working...");
                }
            }

            let (cur_count, cur_sel_opt) = page.count_matches(DEEPSEEK_BUBBLE_SELECTORS);
            let active_sel = cur_sel_opt.as_deref().unwrap_or(&bubble_sel);
            let raw = if cur_count > prior_count {
                page.last_text(active_sel)
            } else if cur_count > 0 {
                let t = page.last_text(active_sel);
                if t != prior_last { t } else { String::new() }
            } else {
                String::new()
            };

            let cleaned = clean_deepseek_web_text(&raw);
            if cleaned.is_empty() {
                continue;
            }

            if saw_stop && !generating {
                if !page.input_text_value(&input_sel).is_empty() {
                    let _ = page.focus_and_clear(&input_sel);
                }
                return Ok(cleaned);
            }

            if cleaned == last_seen && !generating {
                stable += 1;
                if stable >= 3 {
                    if !page.input_text_value(&input_sel).is_empty() {
                        let _ = page.focus_and_clear(&input_sel);
                    }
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
            "DeepSeek web app did not produce a response within {:.0}s.",
            timeout_secs
        )))
    }

    fn new_conversation(&mut self) -> Result<(), DriverError> {
        self.base.connect(&self.hooks, 45.0, None, None)?;
        let page = self.base.page()?;
        if !page.click_any_visible(DEEPSEEK_NEW_CHAT_SELECTORS) {
            page.goto(&self.base.opts.url)?;
        }
        std::thread::sleep(Duration::from_millis(1200));
        Ok(())
    }

    fn close(&mut self) {
        self.base.close();
    }

    fn open_child(
        &mut self,
        cancel: Option<&CancelToken>,
    ) -> Option<Result<Box<dyn ChatDriver>, DriverError>> {
        match self.base.open_child_tab(&self.hooks, cancel) {
            Ok((browser, child_page)) => {
                let mut opts = self.base.opts.clone();
                opts.force_fresh = false;
                Some(Ok(Box::new(Self {
                    base: WebBase::from_child(browser, child_page, opts),
                    hooks: DeepSeekHooks,
                })))
            }
            Err(e) => Some(Err(e)),
        }
    }

    fn current_chat_url(&mut self) -> String {
        self.base.current_chat_url(&self.hooks)
    }

    fn open_chat_url(&mut self, url: &str) -> bool {
        self.base.open_chat_url(&self.hooks, url, None)
    }

    fn switch_account(&mut self, cancel: Option<&CancelToken>) -> Result<(), DriverError> {
        self.base.switch_account(&self.hooks, cancel)
    }

    fn engine_name(&self) -> &str {
        "deepseek"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::parse_action;

    #[test]
    fn deepseek_urls_and_think_cleaning() {
        assert!(is_deepseek_chat_url("https://chat.deepseek.com/"));
        assert!(is_deepseek_chat_url("https://chat.deepseek.com/a/chat/s/123"));
        assert!(is_thread_url("https://chat.deepseek.com/a/chat/s/123"));
        assert!(!is_deepseek_chat_url("https://chat.deepseek.com/sign_in"));
        assert!(!is_deepseek_chat_url("https://accounts.google.com/v3/signin"));
        assert!(is_deepseek_login_url("https://chat.deepseek.com/sign_in"));
        assert!(is_deepseek_login_url("https://accounts.google.com/ServiceLogin"));
        assert!(!is_deepseek_chat_url("https://m365.cloud.microsoft/chat"));

        let raw = "DeepSeek said\nThought for 12 seconds\n{\"type\":\"final\",\"message\":\"hello\"}\nCopy\nRegenerate";
        assert_eq!(clean_deepseek_web_text(raw), "{\"type\":\"final\",\"message\":\"hello\"}");

        let raw_think = "<think>\nLet me check the directory first.\n</think>\n{\"type\":\"tool\",\"name\":\"read_file\",\"arguments\":{\"path\":\"a.txt\"}}";
        let cleaned = clean_deepseek_web_text(raw_think);
        let action = parse_action(&cleaned).unwrap();
        assert_eq!(action["name"], "read_file");
        assert_eq!(action["thought"], "Let me check the directory first.");
    }
}
