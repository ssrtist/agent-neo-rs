use crate::cdp::CdpPage;
use crate::drivers::web_base::{WebBase, WebEngineHooks, WebOptions};
use crate::drivers::{ChatDriver, DriverError, StatusCallback};
use crate::protocol::parse_action;
use crate::tasks::CancelToken;
use regex::Regex;
use std::time::{Duration, Instant};

pub const GEMINI_WEB_URL: &str = "https://gemini.google.com/app";

pub const GEMINI_INPUT_SELECTORS: &[&str] = &[
    "rich-textarea .ql-editor[contenteditable='true']",
    "div.ql-editor[contenteditable='true']",
    "div[role='textbox'][aria-label*='prompt' i]",
    "div[role='textbox'][contenteditable='true']",
    "textarea[aria-label*='prompt' i]",
    "[contenteditable='true']",
];

pub const GEMINI_SUBMIT_SELECTORS: &[&str] = &[
    "button.send-button",
    "button[aria-label='Send message']",
    "button[aria-label*='Send' i]",
    "button[data-test-id='send-button']",
    "mat-icon[fonticon='send']",
];

pub const GEMINI_STOP_SELECTORS: &[&str] = &[
    "button.stop-button",
    "button[aria-label*='Stop' i]",
    "button[aria-label*='Stop generating' i]",
    "button[aria-label*='Stop response' i]",
    "mat-icon[fonticon='stop']",
];

pub const GEMINI_BUBBLE_SELECTORS: &[&str] = &[
    "message-content",
    "model-response .model-response-text",
    "model-response .markdown",
    "model-response",
];

pub const GEMINI_ACTION_SELECTORS: &[&str] = &[
    "message-actions",
    "button[aria-label*='Copy' i]",
    "button[aria-label*='Good response' i]",
];

pub const GEMINI_NEW_CHAT_SELECTORS: &[&str] = &[
    "button[aria-label*='New chat' i]",
    "a[aria-label*='New chat' i]",
    "button:has-text('New chat')",
    "[data-test-id='new-chat-button']",
];

const GEMINI_DISMISS_SELECTORS: &[&str] = &[
    "button:has-text('Got it')",
    "button:has-text('No thanks')",
    "button:has-text('Dismiss')",
    "button[aria-label='Close']",
];

pub fn is_google_login_url(url: &str) -> bool {
    let low = url.trim().to_lowercase();
    low.contains("accounts.google.com")
        || low.contains("signin")
        || low.contains("servicelogin")
        || low.contains("oauth")
}

pub fn is_gemini_chat_url(url: &str) -> bool {
    let low = url.trim().to_lowercase();
    low.contains("gemini.google.com") && !is_google_login_url(url)
}

pub fn is_thread_url(url: &str) -> bool {
    let low = url.trim().to_lowercase();
    if let Some(rest) = low.split("gemini.google.com/app/").nth(1) {
        let slug = rest.split(['?', '#']).next().unwrap_or("").trim_matches('/');
        return !slug.is_empty();
    }
    false
}

pub fn clean_gemini_web_text(raw: &str) -> String {
    let mut text = raw.trim().to_string();
    for prefix in ["Gemini said:", "Gemini said", "Model said:", "Model said"] {
        if let Some(rest) = text.strip_prefix(prefix) {
            text = rest.trim().to_string();
        }
    }
    for line_prefix in ["Show thinking", "Thinking Process:", "Hide thinking"] {
        if let Some(rest) = text.strip_prefix(line_prefix) {
            text = rest.trim().to_string();
        }
    }
    let footers = Regex::new(
        r"(?is)(?:\r?\n)*(?:Show drafts|Thumb up|Thumb down|Modify response|Share & export|Listen|Double-check response|Regenerate drafts)\s*$",
    )
    .unwrap();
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
struct GeminiHooks;

impl WebEngineHooks for GeminiHooks {
    fn ready_url(&self, url: &str) -> bool {
        is_gemini_chat_url(url)
    }

    fn own_page_url(&self, url: &str) -> bool {
        url.to_lowercase().contains("gemini.google.com")
    }

    fn is_thread_url(&self, url: &str) -> bool {
        is_thread_url(url)
    }

    fn auth_domains(&self) -> &'static [&'static str] {
        &["gemini.google.com", "accounts.google.com", "google.com"]
    }
}

pub struct GeminiWebDriver {
    base: WebBase,
    hooks: GeminiHooks,
}

impl GeminiWebDriver {
    pub fn new(opts: WebOptions) -> Result<Self, DriverError> {
        let mut o = opts;
        if o.url.trim().is_empty() {
            o.url = GEMINI_WEB_URL.to_string();
        }
        Ok(Self {
            base: WebBase::new(o)?,
            hooks: GeminiHooks,
        })
    }

    fn find_input(&self, page: &CdpPage, timeout_ms: u64, cancel: Option<&CancelToken>) -> Result<String, DriverError> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        while Instant::now() < deadline {
            if cancel.is_some_and(CancelToken::is_set) {
                return Err(DriverError::Cancelled("cancelled while finding Gemini input".into()));
            }
            if let Some(sel) = page.find_first_visible(GEMINI_INPUT_SELECTORS) {
                return Ok(sel);
            }
            std::thread::sleep(Duration::from_millis(400));
        }
        Err(DriverError::Message("Timed out waiting for Gemini prompt input".into()))
    }
}

impl ChatDriver for GeminiWebDriver {
    fn send_message(
        &mut self,
        prompt: &str,
        timeout_secs: f64,
        cancel: Option<&CancelToken>,
        status_callback: Option<&StatusCallback>,
    ) -> Result<String, DriverError> {
        self.base.connect(&self.hooks, 60.0, cancel, status_callback)?;
        let page = self.base.page()?;
        let _ = page.click_any_visible(GEMINI_DISMISS_SELECTORS);
        let input_sel = self.find_input(page, 45_000, cancel)?;

        if cancel.is_some_and(CancelToken::is_set) {
            return Err(DriverError::Cancelled("cancelled before Gemini prompt send".into()));
        }

        let (prior_count, prior_sel_opt) = page.count_matches(GEMINI_BUBBLE_SELECTORS);
        let bubble_sel = prior_sel_opt.unwrap_or_else(|| "message-content".to_string());
        let prior_last_text = if prior_count > 0 {
            page.last_text(&bubble_sel)
        } else {
            String::new()
        };

        page.focus_and_clear(&input_sel);
        page.insert_text(prompt)?;
        std::thread::sleep(Duration::from_millis(400));

        if cancel.is_some_and(CancelToken::is_set) {
            return Err(DriverError::Cancelled("cancelled before Gemini click submit".into()));
        }

        if !page.click_selector(GEMINI_SUBMIT_SELECTORS) {
            page.press_enter();
        }
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(400));
            if page.input_text_value(&input_sel).is_empty() {
                break;
            }
            if !page.click_selector(GEMINI_SUBMIT_SELECTORS) {
                page.press_enter();
            }
        }

        if let Some(cb) = status_callback {
            cb("Prompt submitted in browser, waiting for Gemini generation...");
        }

        let start = Instant::now();
        let timeout = Duration::from_secs_f64(timeout_secs.max(30.0));
        let mut last_seen = String::new();
        let mut stable = 0;

        while start.elapsed() < timeout {
            std::thread::sleep(Duration::from_secs(1));
            if cancel.is_some_and(CancelToken::is_set) {
                let _ = page.click_any_visible(GEMINI_STOP_SELECTORS);
                return Err(DriverError::Cancelled("cancelled while Gemini was generating".into()));
            }

            let generating = page.find_first_visible(GEMINI_STOP_SELECTORS).is_some();
            if generating {
                if let Some(cb) = status_callback {
                    cb("agent-neo is working...");
                }
            }

            let (cur_count, cur_sel_opt) = page.count_matches(GEMINI_BUBBLE_SELECTORS);
            let active_sel = cur_sel_opt.as_deref().unwrap_or(&bubble_sel);
            let raw = if cur_count > prior_count {
                page.last_text(active_sel)
            } else if cur_count > 0 {
                let t = page.last_text(active_sel);
                if t != prior_last_text { t } else { String::new() }
            } else {
                String::new()
            };

            let cleaned = clean_gemini_web_text(&raw);
            if cleaned.is_empty() {
                continue;
            }

            let has_action = page.last_has_child(active_sel, GEMINI_ACTION_SELECTORS)
                || page.find_first_visible(GEMINI_ACTION_SELECTORS).is_some();
            let valid_json = parse_action(&cleaned).is_ok();

            if !generating {
                if has_action && valid_json {
                    if !page.input_text_value(&input_sel).is_empty() {
                        let _ = page.focus_and_clear(&input_sel);
                    }
                    return Ok(cleaned);
                }
                if cleaned == last_seen {
                    stable += 1;
                    let req_stable = if has_action { 1 } else if valid_json { 2 } else { 3 };
                    if stable >= req_stable {
                        if !page.input_text_value(&input_sel).is_empty() {
                            let _ = page.focus_and_clear(&input_sel);
                        }
                        return Ok(cleaned);
                    }
                } else {
                    last_seen = cleaned;
                    stable = 0;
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
            "Gemini web app did not produce a response within {:.0}s.",
            timeout_secs
        )))
    }

    fn new_conversation(&mut self) -> Result<(), DriverError> {
        self.base.connect(&self.hooks, 45.0, None, None)?;
        let page = self.base.page()?;
        if !page.click_any_visible(GEMINI_NEW_CHAT_SELECTORS) {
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
                    hooks: GeminiHooks,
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
        "gemini"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemini_urls_and_cleaning() {
        assert!(is_gemini_chat_url("https://gemini.google.com/app"));
        assert!(is_gemini_chat_url("https://gemini.google.com/app/abc123"));
        assert!(!is_gemini_chat_url("https://accounts.google.com/v3/signin"));
        assert!(is_google_login_url("https://accounts.google.com/ServiceLogin"));
        assert!(!is_gemini_chat_url("https://m365.cloud.microsoft/chat"));
        assert!(is_thread_url("https://gemini.google.com/app/abc123"));
        assert!(!is_thread_url("https://gemini.google.com/app"));

        let raw = "Gemini said\nShow thinking\n{\"type\":\"final\",\"message\":\"hello\"}\nShow drafts";
        assert_eq!(clean_gemini_web_text(raw), "{\"type\":\"final\",\"message\":\"hello\"}");

        let raw2 = "Model said: {\"type\":\"tool\",\"name\":\"read_file\",\"arguments\":{\"path\":\"a.txt\"}}\nThumb up";
        assert_eq!(
            clean_gemini_web_text(raw2),
            "{\"type\":\"tool\",\"name\":\"read_file\",\"arguments\":{\"path\":\"a.txt\"}}"
        );
    }
}
