use crate::cdp::CdpPage;
use crate::drivers::web_base::{WebBase, WebEngineHooks, WebOptions};
use crate::drivers::{ChatDriver, DriverError, StatusCallback};
use crate::tasks::CancelToken;
use regex::Regex;
use std::time::{Duration, Instant};

pub const M365_COPILOT_WEB_URL: &str = "https://m365.cloud.microsoft/chat";
pub const CONSUMER_COPILOT_WEB_URL: &str = "https://copilot.microsoft.com/";

pub const CANDIDATE_INPUT_SELECTORS: &[&str] = &[
    "[role='combobox'][contenteditable='true']",
    "div[role='textbox'][aria-label*='Copilot' i]",
    "div[role='textbox'][contenteditable='true']",
    "[data-testid='composer-input']",
    "textarea[placeholder*='Copilot' i]",
    "textarea[placeholder*='Ask' i]",
    "textarea#userInput",
    "[contenteditable='true']",
];

pub const CANDIDATE_SUBMIT_SELECTORS: &[&str] = &[
    "button.fai-SendButton",
    "button[aria-label='Send']",
    "button[aria-label='Submit']",
    "button[data-testid='submit-button']",
    "button[type='submit']",
];

pub const CANDIDATE_STOP_SELECTORS: &[&str] = &[
    "button[aria-label*='Stop' i]",
    "button[title*='Stop' i]",
    "button[data-testid='stop-button']",
];

pub const CANDIDATE_NEW_CHAT_SELECTORS: &[&str] = &[
    "button[aria-label*='New chat' i]",
    "button[aria-label*='New topic' i]",
    "a[aria-label*='New chat' i]",
    "button:has-text('New chat')",
    "button[data-testid='new-chat-button']",
];

pub const COPILOT_BUBBLE_SELECTORS: &[&str] = &[
    ".fai-CopilotMessage",
    "[role='article'][aria-labelledby*='copilot-message']",
    "[data-content='ai-message']",
    "[data-testid='ai-message']",
];

pub fn is_login_url(url: &str) -> bool {
    let low = url.trim().to_lowercase();
    low.contains("login.microsoftonline.com")
        || low.contains("login.live.com")
        || low.contains("login.microsoft.com")
        || low.contains("accounts.google.com")
}

pub fn is_chat_url(url: &str) -> bool {
    let low = url.trim().to_lowercase();
    if is_login_url(&low) {
        return false;
    }
    (low.contains("cloud.microsoft") && low.contains("chat"))
        || low.contains("copilot.microsoft.com")
}

pub fn is_thread_url(url: &str) -> bool {
    let low = url.trim().to_lowercase();
    if is_login_url(&low) {
        return false;
    }
    if low.contains("copilot.microsoft.com/chats/") {
        return true;
    }
    if low.contains("cloud.microsoft/chat") && (low.contains("id=") || low.contains("thread")) {
        return true;
    }
    false
}

pub fn clean_copilot_web_text(raw: &str) -> String {
    let mut text = raw.trim().to_string();
    if let Some(rest) = text.strip_prefix("Copilot said:") {
        text = rest.trim().to_string();
    } else if let Some(rest) = text.strip_prefix("Copilot said") {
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

struct CopilotHooks;

impl WebEngineHooks for CopilotHooks {
    fn ready_url(&self, url: &str) -> bool {
        is_chat_url(url)
    }

    fn own_page_url(&self, url: &str) -> bool {
        let u = url.to_lowercase();
        u.contains("cloud.microsoft") || u.contains("copilot.microsoft.com")
    }

    fn is_thread_url(&self, url: &str) -> bool {
        is_thread_url(url)
    }

    fn auth_domains(&self) -> &'static [&'static str] {
        &[
            "cloud.microsoft",
            "copilot.microsoft.com",
            "microsoftonline.com",
            "live.com",
            "microsoft.com",
        ]
    }
}

pub struct WebCopilotDriver {
    base: WebBase,
    hooks: CopilotHooks,
}

impl WebCopilotDriver {
    pub fn new(opts: WebOptions) -> Result<Self, DriverError> {
        let mut o = opts;
        if o.url.trim().is_empty() {
            o.url = M365_COPILOT_WEB_URL.to_string();
        }
        Ok(Self {
            base: WebBase::new(o)?,
            hooks: CopilotHooks,
        })
    }

    fn find_input(&self, page: &CdpPage, timeout_ms: u64, cancel: Option<&CancelToken>) -> Result<String, DriverError> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        while Instant::now() < deadline {
            if cancel.is_some_and(CancelToken::is_set) {
                return Err(DriverError::Cancelled("cancelled while finding Copilot input".into()));
            }
            if let Some(sel) = page.find_first_visible(CANDIDATE_INPUT_SELECTORS) {
                return Ok(sel);
            }
            std::thread::sleep(Duration::from_millis(400));
        }
        Err(DriverError::Message(
            "Timed out waiting for Copilot chat input box".to_string(),
        ))
    }

    fn clear_composer(&self, page: &CdpPage, input_sel: &str) {
        if !page.input_text_value(input_sel).is_empty() {
            let _ = page.focus_and_clear(input_sel);
        }
    }

    fn extract_fiber_or_text(page: &CdpPage, bubble_sel: &str) -> String {
        let fiber_fn = r#"(node) => {
            const target = node.querySelector('[data-testid="markdown-reply"]') || node;
            const reactKey = Object.keys(target).find(k => k.startsWith('__reactFiber') || k.startsWith('__reactProps'));
            if (!reactKey) return '';
            let cur = target[reactKey];
            for (let depth = 0; depth < 14 && cur; depth++) {
                const p = cur.memoizedProps || cur.pendingProps || {};
                if (typeof p.replyMessage === 'string' && p.replyMessage.trim()) return p.replyMessage;
                if (p.response && typeof p.response.text === 'string' && p.response.text.trim()) return p.response.text;
                if (typeof p.legacyReplyMessage === 'string' && p.legacyReplyMessage.trim()) return p.legacyReplyMessage;
                cur = cur.return;
            }
            return '';
        }"#;
        let val = page.eval_on_last_bubble(bubble_sel, fiber_fn);
        if let Some(s) = val.as_str() {
            let t = s.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
        let content_text = page.eval_on_last_bubble(
            bubble_sel,
            "(node) => { const c = node.querySelector('.fai-CopilotMessage__content'); return c ? (c.innerText || '') : (node.innerText || node.textContent || ''); }",
        );
        content_text
            .as_str()
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    }
}

impl ChatDriver for WebCopilotDriver {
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
            return Err(DriverError::Cancelled("cancelled before prompt send".into()));
        }

        let combined_bubbles = COPILOT_BUBBLE_SELECTORS.join(", ");
        let prior_count = page.combined_count(&combined_bubbles);
        let prior_last_text = if prior_count > 0 {
            page.last_text(&combined_bubbles)
        } else {
            String::new()
        };

        page.focus_and_clear(&input_sel);
        page.insert_text(prompt)?;
        std::thread::sleep(Duration::from_millis(350));

        if cancel.is_some_and(CancelToken::is_set) {
            return Err(DriverError::Cancelled("cancelled before clicking send".into()));
        }

        if !page.click_selector(CANDIDATE_SUBMIT_SELECTORS) {
            page.press_enter();
        }
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(350));
            if page.input_text_value(&input_sel).is_empty() {
                break;
            }
            if !page.click_selector(CANDIDATE_SUBMIT_SELECTORS) {
                page.press_enter();
            }
        }

        if let Some(cb) = status_callback {
            cb("Prompt submitted in browser, waiting for Copilot generation...");
        }

        let start = Instant::now();
        let timeout = Duration::from_secs_f64(timeout_secs.max(30.0));
        let mut saw_stop = false;
        let mut last_seen = String::new();
        let mut stable = 0;

        while start.elapsed() < timeout {
            std::thread::sleep(Duration::from_secs(1));
            if cancel.is_some_and(CancelToken::is_set) {
                let _ = page.click_any_visible(CANDIDATE_STOP_SELECTORS);
                return Err(DriverError::Cancelled("cancelled while Copilot was generating".into()));
            }

            let generating = page.find_first_visible(CANDIDATE_STOP_SELECTORS).is_some();
            if generating {
                saw_stop = true;
                if let Some(cb) = status_callback {
                    cb("agent-neo is working...");
                }
            }

            let cur_count = page.combined_count(&combined_bubbles);
            let cur_text = if cur_count > prior_count {
                Self::extract_fiber_or_text(page, &combined_bubbles)
            } else if cur_count > 0 {
                let t = page.last_text(&combined_bubbles);
                if t != prior_last_text {
                    Self::extract_fiber_or_text(page, &combined_bubbles)
                } else {
                    String::new()
                }
            } else {
                String::new()
            };

            if cur_text.is_empty() {
                continue;
            }
            let cleaned = clean_copilot_web_text(&cur_text);
            if cleaned.is_empty() {
                continue;
            }

            let has_copy = page.last_has_child(
                &combined_bubbles,
                &["button[aria-label='Copy Response']", "button[aria-label*='Copy']"],
            );

            if (has_copy || saw_stop) && !generating {
                self.clear_composer(page, &input_sel);
                return Ok(cleaned);
            }

            if cleaned == last_seen {
                stable += 1;
                if stable >= 4 {
                    self.clear_composer(page, &input_sel);
                    return Ok(cleaned);
                }
            } else {
                last_seen = cleaned;
                stable = 0;
            }
        }

        if !last_seen.is_empty() {
            self.clear_composer(page, &input_sel);
            return Ok(last_seen);
        }
        Err(DriverError::Message(format!(
            "Copilot web app did not respond within {:.0}s",
            timeout_secs
        )))
    }

    fn new_conversation(&mut self) -> Result<(), DriverError> {
        self.base.connect(&self.hooks, 45.0, None, None)?;
        let page = self.base.page()?;
        if !page.click_any_visible(CANDIDATE_NEW_CHAT_SELECTORS) {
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
                let mut child_opts = self.base.opts.clone();
                child_opts.force_fresh = false;
                let child = Self {
                    base: WebBase::from_child(browser, child_page, child_opts),
                    hooks: CopilotHooks,
                };
                Some(Ok(Box::new(child)))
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
        "copilot"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copilot_urls_and_cleaning() {
        assert!(is_chat_url("https://m365.cloud.microsoft/chat"));
        assert!(is_chat_url("https://copilot.cloud.microsoft/chat?redirfrom=mcmToCcm"));
        assert!(is_chat_url("https://copilot.microsoft.com/"));
        assert!(!is_chat_url("https://login.microsoftonline.com/common/oauth2?redirect=https://m365.cloud.microsoft/chat"));
        assert!(is_thread_url("https://copilot.microsoft.com/chats/c123"));
        assert!(!is_thread_url("https://copilot.microsoft.com/"));

        assert_eq!(
            clean_copilot_web_text("Copilot said:\nReasoned for 12s\n{\"type\":\"final\",\"message\":\"ok\"}"),
            "{\"type\":\"final\",\"message\":\"ok\"}"
        );
    }
}
