use crate::cdp::CdpPage;
use crate::drivers::web_base::{WebBase, WebEngineHooks, WebOptions};
use crate::drivers::{ChatDriver, DriverError, StatusCallback};
use crate::settings::CustomOptions;
use crate::tasks::CancelToken;
use std::time::{Duration, Instant};

pub const CANARY_PROMPT: &str = "neo canary test";

pub const INPUT_HEURISTICS: &[&str] = &[
    "textarea:visible",
    "[contenteditable='true']:visible",
    "[role='textbox']:visible",
    "input[type='text']:visible",
];

pub const SEND_HEURISTICS: &[&str] = &[
    "button[aria-label*='Send' i]",
    "button[title*='Send' i]",
    "button:has-text('Send')",
    "button[type='submit']",
    "[data-testid*='send' i]",
];

pub const BUBBLE_HEURISTICS: &[&str] = &[
    "[data-message-author-role='assistant']",
    "[data-role='assistant']",
    "[class*='assistant' i]",
    "[class*='bot' i][class*='message' i]",
    "[class*='message' i][class*='response' i]",
    "[role='article']",
    "[class*='message' i]",
];

pub const STOP_HEURISTICS: &[&str] = &[
    "button[aria-label*='Stop' i]",
    "button:has-text('Stop')",
];

const LOGIN_HINTS: &[&str] = &[
    "login.microsoftonline.com",
    "login.live.com",
    "login.microsoft.com",
    "accounts.google.com",
    "/oauth2/",
    "/saml",
    "/sso",
    "/signin",
    "/sign-in",
    "/sign_in",
    "/login",
    "okta.com",
    "pingone.com",
    "auth0.com",
];

pub fn same_page(url_str: &str, target_str: &str) -> bool {
    let Ok(a) = url::Url::parse(url_str) else {
        return false;
    };
    let Ok(b) = url::Url::parse(target_str) else {
        return false;
    };
    let Some(ah) = a.host_str() else {
        return false;
    };
    let Some(bh) = b.host_str() else {
        return false;
    };
    if !ah.eq_ignore_ascii_case(bh) {
        return false;
    }
    let tp = b.path().trim_end_matches('/');
    if tp.is_empty() {
        true
    } else {
        a.path().trim_end_matches('/').starts_with(tp)
    }
}

pub fn is_login_url(url_str: &str, target: &str) -> bool {
    if !target.is_empty() && same_page(url_str, target) {
        return false;
    }
    let low = url_str.to_lowercase();
    LOGIN_HINTS.iter().any(|h| low.contains(h))
}

struct CustomHooks {
    target_url: String,
}

impl WebEngineHooks for CustomHooks {
    fn ready_url(&self, url: &str) -> bool {
        same_page(url, &self.target_url) && !is_login_url(url, &self.target_url)
    }

    fn own_page_url(&self, url: &str) -> bool {
        let a = url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_lowercase));
        let b = url::Url::parse(&self.target_url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_lowercase));
        a.is_some() && a == b
    }

    fn is_thread_url(&self, _url: &str) -> bool {
        false
    }

    fn auth_domains(&self) -> &'static [&'static str] {
        &[]
    }
}

pub struct CustomWebDriver {
    base: WebBase,
    hooks: CustomHooks,
    custom: CustomOptions,
    preflight_done: bool,
}

impl CustomWebDriver {
    pub fn new(custom: CustomOptions, mut opts: WebOptions) -> Result<Self, DriverError> {
        let parsed = url::Url::parse(custom.url.trim()).map_err(|_| {
            DriverError::Message(
                "custom backend needs custom_url (an http(s) URL): neo.toml [custom_backend] url or --custom-url"
                    .to_string(),
            )
        })?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(DriverError::Message(
                "custom backend needs custom_url (an http(s) URL)".to_string(),
            ));
        }
        opts.url = custom.url.trim().to_string();
        let target_url = opts.url.clone();
        Ok(Self {
            base: WebBase::new(opts)?,
            hooks: CustomHooks { target_url },
            custom,
            preflight_done: false,
        })
    }

    fn input_selectors(&self) -> Vec<String> {
        if !self.custom.input_selector.trim().is_empty() {
            vec![self.custom.input_selector.trim().to_string()]
        } else {
            INPUT_HEURISTICS.iter().map(|s| (*s).to_string()).collect()
        }
    }

    fn send_selectors(&self) -> Vec<String> {
        if !self.custom.send_selector.trim().is_empty() {
            vec![self.custom.send_selector.trim().to_string()]
        } else {
            SEND_HEURISTICS.iter().map(|s| (*s).to_string()).collect()
        }
    }

    fn bubble_selectors(&self) -> Vec<String> {
        if !self.custom.bubble_selector.trim().is_empty() {
            vec![self.custom.bubble_selector.trim().to_string()]
        } else {
            BUBBLE_HEURISTICS.iter().map(|s| (*s).to_string()).collect()
        }
    }

    fn find_input(&self, page: &CdpPage, timeout_ms: u64, cancel: Option<&CancelToken>) -> Result<String, DriverError> {
        let owned = self.input_selectors();
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        while Instant::now() < deadline {
            if cancel.is_some_and(CancelToken::is_set) {
                return Err(DriverError::Cancelled("cancelled looking for custom chat input".into()));
            }
            if let Some(sel) = page.find_first_visible(&refs) {
                return Ok(sel);
            }
            std::thread::sleep(Duration::from_millis(400));
        }
        Err(DriverError::Message(
            "custom backend: no chat input found; set [custom_backend] input_selector in neo.toml".into(),
        ))
    }

    fn bubble_count(&self, page: &CdpPage) -> (usize, String) {
        let owned = self.bubble_selectors();
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        let (cnt, sel) = page.count_matches(&refs);
        (cnt, sel.unwrap_or_else(|| owned.first().cloned().unwrap_or_default()))
    }

    fn submit(&self, page: &CdpPage, input_sel: &str, prompt: &str) -> Result<(), DriverError> {
        page.focus_and_clear(input_sel);
        page.insert_text(prompt)?;
        std::thread::sleep(Duration::from_millis(300));
        let send_owned = self.send_selectors();
        let send_refs: Vec<&str> = send_owned.iter().map(String::as_str).collect();
        if !page.click_selector(&send_refs) {
            page.press_enter();
        }
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(400));
            if page.input_text_value(input_sel).is_empty() {
                return Ok(());
            }
            if !page.click_selector(&send_refs) {
                page.press_enter();
            }
        }
        Ok(())
    }

    fn wait_reply(
        &self,
        page: &CdpPage,
        prior: usize,
        timeout_secs: f64,
        cancel: Option<&CancelToken>,
        status: Option<&StatusCallback>,
        stable_needed: usize,
    ) -> Result<String, DriverError> {
        let start = Instant::now();
        let timeout = Duration::from_secs_f64(timeout_secs.max(10.0));
        let mut last = String::new();
        let mut stable = 0;

        while start.elapsed() < timeout {
            std::thread::sleep(Duration::from_millis(800));
            if cancel.is_some_and(CancelToken::is_set) {
                let _ = page.click_any_visible(STOP_HEURISTICS);
                return Err(DriverError::Cancelled("cancelled while custom chat was generating".into()));
            }
            let (n, sel) = self.bubble_count(page);
            if n <= prior || sel.is_empty() {
                continue;
            }
            let text = page.last_text(&sel);
            let busy = page.find_first_visible(STOP_HEURISTICS).is_some();
            if !text.is_empty() && text == last && !busy {
                stable += 1;
                if stable >= stable_needed {
                    if let Some(cb) = status {
                        cb("Generation complete (custom backend, text stabilized).");
                    }
                    return Ok(text);
                }
            } else {
                last = text;
                stable = 0;
            }
        }
        if !last.is_empty() {
            return Ok(last);
        }
        Err(DriverError::Message(format!(
            "the custom chat page did not produce a reply within {:.0}s",
            timeout_secs
        )))
    }

    fn run_preflight(
        &mut self,
        cancel: Option<&CancelToken>,
        status: Option<&StatusCallback>,
    ) -> Result<(), DriverError> {
        let notify_clone = self.base.opts.notify.clone();
        let report = |step: &str, ok: bool, detail: &str| {
            let line = if detail.is_empty() {
                format!("[pre-harness] {step}: {}", if ok { "OK" } else { "FAILED" })
            } else {
                format!("[pre-harness] {step}: {} ({detail})", if ok { "OK" } else { "FAILED" })
            };
            if let Some(cb) = status {
                cb(&line);
            } else if let Some(ref ncb) = notify_clone {
                ncb(&line);
            }
            line
        };

        if let Err(e) = self.base.connect(&self.hooks, 45.0, cancel, status) {
            let msg = report("Connected to URL", false, &e.to_string());
            return Err(DriverError::Message(msg));
        }
        report("Connected to URL", true, &self.base.opts.url);

        let cur_url = self.base.page()?.url();
        if is_login_url(&cur_url, &self.base.opts.url) {
            let msg = report("Signed in (not on a login page)", false, &cur_url);
            return Err(DriverError::Message(msg));
        }
        report("Signed in (not on a login page)", true, &cur_url);

        let input_sel = {
            let page = self.base.page()?;
            match self.find_input(page, 20_000, cancel) {
                Ok(s) => s,
                Err(e) => {
                    let msg = report("Input located", false, &e.to_string());
                    return Err(DriverError::Message(msg));
                }
            }
        };
        report("Input located", true, &input_sel);

        let send_owned = self.send_selectors();
        let send_refs: Vec<&str> = send_owned.iter().map(String::as_str).collect();
        let found_send = self.base.page()?.find_first_visible(&send_refs);
        report(
            "Send control located",
            true,
            if found_send.is_some() {
                "button"
            } else {
                "none found; Enter will be used"
            },
        );

        let reply = {
            let page = self.base.page()?;
            let (prior, _) = self.bubble_count(page);
            self.submit(page, &input_sel, CANARY_PROMPT)?;
            self.wait_reply(page, prior, 90.0, cancel, status, 2)
        };
        match reply {
            Ok(r) if !r.is_empty() => {
                report("Canary reply received", true, &r.chars().take(60).collect::<String>());
            }
            _ => {
                let msg = report(
                    "Canary reply received",
                    false,
                    "no new reply bubble; set [custom_backend] bubble_selector",
                );
                return Err(DriverError::Message(msg));
            }
        }

        let _ = self.new_conversation();
        self.preflight_done = true;
        if let Some(cb) = status {
            cb("[pre-harness] Ready for tasks.");
        }
        Ok(())
    }
}

impl ChatDriver for CustomWebDriver {
    fn send_message(
        &mut self,
        prompt: &str,
        timeout_secs: f64,
        cancel: Option<&CancelToken>,
        status_callback: Option<&StatusCallback>,
    ) -> Result<String, DriverError> {
        if !self.preflight_done {
            self.run_preflight(cancel, status_callback)?;
        }
        self.base.connect(&self.hooks, 45.0, cancel, status_callback)?;
        let input_sel = {
            let page = self.base.page()?;
            self.find_input(page, 45_000, cancel)?
        };
        let page = self.base.page()?;
        let (prior, _) = self.bubble_count(page);
        self.submit(page, &input_sel, prompt)?;
        if let Some(cb) = status_callback {
            cb("Prompt submitted to the custom chat page, waiting for the reply...");
        }
        self.wait_reply(page, prior, timeout_secs, cancel, status_callback, 3)
    }

    fn new_conversation(&mut self) -> Result<(), DriverError> {
        self.base.connect(&self.hooks, 45.0, None, None)?;
        let url = self.base.opts.url.clone();
        self.base.page()?.goto(&url)?;
        std::thread::sleep(Duration::from_secs(1));
        Ok(())
    }

    fn close(&mut self) {
        self.base.close();
    }

    fn switch_account(&mut self, cancel: Option<&CancelToken>) -> Result<(), DriverError> {
        self.base.switch_account(&self.hooks, cancel)
    }

    fn engine_name(&self) -> &str {
        "custom"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_same_page_and_login_rules() {
        let chat = "https://chat.example.corp/chat";
        assert!(same_page("https://chat.example.corp/chat/123", chat));
        assert!(!same_page("https://other.corp/chat", chat));
        assert!(!same_page("https://chat.example.corp/settings", chat));
        assert!(is_login_url("https://login.microsoftonline.com/x/oauth2", ""));
        assert!(is_login_url("https://sso.corp/login?next=/chat", ""));
        assert!(!is_login_url(chat, chat));
    }
}
