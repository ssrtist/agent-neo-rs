use crate::cdp::{CdpBrowser, CdpPage};
use crate::drivers::{DriverError, StatusCallback};
use crate::edge;
use crate::tasks::CancelToken;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct WebOptions {
    pub url: String,
    pub port: u16,
    pub profile_dir: String,
    pub force_fresh: bool,
    pub browser_mode: String,
    pub notify: Option<StatusCallback>,
}

impl Default for WebOptions {
    fn default() -> Self {
        Self {
            url: String::new(),
            port: edge::DEFAULT_CDP_PORT,
            profile_dir: edge::default_profile_dir().to_string_lossy().to_string(),
            force_fresh: false,
            browser_mode: "offscreen".to_string(),
            notify: None,
        }
    }
}

pub trait WebEngineHooks: Send + Sync {
    fn ready_url(&self, url: &str) -> bool;
    fn own_page_url(&self, url: &str) -> bool;
    fn is_thread_url(&self, url: &str) -> bool;
    fn auth_domains(&self) -> &'static [&'static str];
}

pub struct WebBase {
    pub opts: WebOptions,
    pub owner: bool,
    pub launched: bool,
    pub edge_up: bool,
    pub browser: Option<Arc<CdpBrowser>>,
    pub page: Option<CdpPage>,
}

impl WebBase {
    pub fn new(opts: WebOptions) -> Result<Self, DriverError> {
        let profile = if opts.profile_dir.trim().is_empty() {
            edge::default_profile_dir().to_string_lossy().to_string()
        } else {
            opts.profile_dir.clone()
        };
        if let Some(reason) = edge::check_profile_dir(&profile) {
            return Err(DriverError::Message(format!(
                "refusing browser profile {profile:?}: {reason}"
            )));
        }
        let mut fixed = opts;
        fixed.profile_dir = profile;
        Ok(Self {
            opts: fixed,
            owner: true,
            launched: false,
            edge_up: false,
            browser: None,
            page: None,
        })
    }

    pub fn from_child(browser: Arc<CdpBrowser>, page: CdpPage, opts: WebOptions) -> Self {
        Self {
            opts,
            owner: false,
            launched: false,
            edge_up: true,
            browser: Some(browser),
            page: Some(page),
        }
    }

    pub fn say(&self, text: &str) {
        if let Some(ref cb) = self.opts.notify {
            cb(text);
        }
    }

    pub fn connect(
        &mut self,
        hooks: &dyn WebEngineHooks,
        timeout_secs: f64,
        cancel: Option<&CancelToken>,
        status: Option<&StatusCallback>,
    ) -> Result<(), DriverError> {
        if let Some(tok) = cancel {
            if tok.is_set() {
                return Err(DriverError::Cancelled("cancelled before connecting to browser".into()));
            }
        }

        if let Some(ref p) = self.page {
            let cur = p.url();
            if !cur.is_empty() {
                return Ok(());
            }
            self.page = None;
        }

        let start_url = self.opts.url.clone();
        let force_now = self.opts.force_fresh && !self.launched;
        if force_now {
            self.say("Starting dedicated Agent Neo Edge session...");
        }

        edge::ensure_profile_edge(
            &self.opts.profile_dir,
            self.opts.port,
            force_now,
            Some(&start_url),
            &self.opts.browser_mode,
        )
        .map_err(|e| DriverError::Message(e.to_string()))?;

        self.launched = self.launched || force_now;
        self.edge_up = true;

        let browser = match &self.browser {
            Some(b) => Arc::clone(b),
            None => {
                let b = Arc::new(CdpBrowser::connect(self.opts.port)?);
                self.browser = Some(Arc::clone(&b));
                b
            }
        };

        // Locate an existing page belonging to this engine, or blank tab, or create a new target
        let targets = edge::cdp_targets(self.opts.port, 2.0);
        let mut chosen_id = None;
        for t in &targets {
            if t.get("type").and_then(|v| v.as_str()) == Some("page") {
                let u = t.get("url").and_then(|v| v.as_str()).unwrap_or("");
                if hooks.own_page_url(u) {
                    chosen_id = t.get("id").and_then(|v| v.as_str()).map(str::to_string);
                    break;
                }
            }
        }
        if chosen_id.is_none() {
            for t in &targets {
                if t.get("type").and_then(|v| v.as_str()) == Some("page") {
                    let u = t.get("url").and_then(|v| v.as_str()).unwrap_or("");
                    if u == "about:blank" || u.starts_with("edge://newtab") || u.starts_with("chrome://newtab") {
                        chosen_id = t.get("id").and_then(|v| v.as_str()).map(str::to_string);
                        break;
                    }
                }
            }
        }

        let target_id = if let Some(tid) = chosen_id {
            tid
        } else {
            browser.create_target(&start_url, false, self.opts.browser_mode == "offscreen")?
        };

        let page = CdpPage::connect_by_target_id(self.opts.port, &target_id)?;
        if self.opts.browser_mode == "offscreen" {
            let _ = browser.set_window_bounds(&target_id, false);
        }

        let cur = page.url();
        if !hooks.own_page_url(&cur) && !hooks.ready_url(&cur) {
            page.goto(&start_url)?;
        }

        // Give silent SSO / redirect chains up to 20s offscreen before prompting the user on-screen
        if !hooks.ready_url(&page.url()) {
            let sso_grace = Instant::now() + Duration::from_secs(20);
            while Instant::now() < sso_grace {
                if let Some(tok) = cancel {
                    if tok.is_set() {
                        return Err(DriverError::Cancelled("cancelled during browser redirect".into()));
                    }
                }
                if hooks.ready_url(&page.url()) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        }

        // Wait for sign-in if still not on a ready chat URL
        let live = page.url();
        if !hooks.ready_url(&live) {
            if self.opts.browser_mode == "offscreen" {
                let _ = browser.set_window_bounds(&target_id, true);
                page.bring_to_front();
            }
            let msg = format!("Sign-in required at {}. Complete sign-in in the Edge window...", self.opts.url);
            self.say(&msg);
            if let Some(st) = status {
                st(&msg);
            }
            let deadline = Instant::now() + Duration::from_secs_f64(timeout_secs.max(180.0));
            while Instant::now() < deadline {
                if let Some(tok) = cancel {
                    if tok.is_set() {
                        return Err(DriverError::Cancelled("cancelled during browser sign-in".into()));
                    }
                }
                let now_url = page.url();
                if hooks.ready_url(&now_url) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            if !hooks.ready_url(&page.url()) {
                return Err(DriverError::Message(format!(
                    "Timed out waiting for sign-in at {}",
                    self.opts.url
                )));
            }
            if self.opts.browser_mode == "offscreen" {
                let _ = browser.set_window_bounds(&target_id, false);
            }
        }

        self.page = Some(page);
        Ok(())
    }

    pub fn page(&self) -> Result<&CdpPage, DriverError> {
        self.page
            .as_ref()
            .ok_or_else(|| DriverError::Message("browser page not connected".to_string()))
    }

    pub fn current_chat_url(&self, hooks: &dyn WebEngineHooks) -> String {
        let Some(ref p) = self.page else {
            return String::new();
        };
        let u = p.url();
        if hooks.is_thread_url(&u) {
            u
        } else {
            String::new()
        }
    }

    pub fn open_chat_url(
        &mut self,
        hooks: &dyn WebEngineHooks,
        target: &str,
        cancel: Option<&CancelToken>,
    ) -> bool {
        let trimmed = target.trim();
        if trimmed.is_empty() || !hooks.own_page_url(trimmed) {
            return false;
        }
        let Ok(parsed) = url::Url::parse(trimmed) else {
            return false;
        };
        if !matches!(parsed.scheme(), "http" | "https") {
            return false;
        }
        if self.connect(hooks, 45.0, cancel, None).is_err() {
            return false;
        }
        let Some(ref p) = self.page else {
            return false;
        };
        if p.url().trim() != trimmed {
            if p.goto(trimmed).is_err() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1200));
        }
        hooks.is_thread_url(&p.url())
    }

    pub fn open_child_tab(
        &mut self,
        hooks: &dyn WebEngineHooks,
        cancel: Option<&CancelToken>,
    ) -> Result<(Arc<CdpBrowser>, CdpPage), DriverError> {
        self.connect(hooks, 45.0, cancel, None)?;
        let browser = Arc::clone(
            self.browser
                .as_ref()
                .ok_or_else(|| DriverError::Message("missing browser handle".to_string()))?,
        );
        let bg = self.opts.browser_mode == "offscreen";
        let target_id = browser.create_target(&self.opts.url, true, bg)?;
        let child_page = CdpPage::connect_by_target_id(self.opts.port, &target_id)?;
        if bg {
            let _ = browser.set_window_bounds(&target_id, false);
        }
        // Wait briefly for page readiness
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if cancel.is_some_and(CancelToken::is_set) {
                browser.close_target(&target_id);
                return Err(DriverError::Cancelled("cancelled opening child tab".into()));
            }
            if hooks.ready_url(&child_page.url()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        Ok((browser, child_page))
    }

    pub fn switch_account(
        &mut self,
        hooks: &dyn WebEngineHooks,
        cancel: Option<&CancelToken>,
    ) -> Result<(), DriverError> {
        self.connect(hooks, 45.0, cancel, None)?;
        if let Some(ref p) = self.page {
            p.clear_domain_cookies(hooks.auth_domains());
            if self.opts.browser_mode == "offscreen" {
                if let Some(ref b) = self.browser {
                    let _ = b.set_window_bounds(&p.target_id, true);
                    p.bring_to_front();
                }
            }
            let _ = p.goto(&self.opts.url);
            let deadline = Instant::now() + Duration::from_secs(180);
            while Instant::now() < deadline {
                if cancel.is_some_and(CancelToken::is_set) {
                    return Err(DriverError::Cancelled("cancelled during account switch".into()));
                }
                if hooks.ready_url(&p.url()) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            if self.opts.browser_mode == "offscreen" {
                if let Some(ref b) = self.browser {
                    let _ = b.set_window_bounds(&p.target_id, false);
                }
            }
        }
        Ok(())
    }

    pub fn close(&mut self) {
        if !self.owner {
            if let (Some(ref b), Some(ref p)) = (&self.browser, &self.page) {
                b.close_target(&p.target_id);
            }
            self.page = None;
            return;
        }
        if self.launched && matches!(self.opts.browser_mode.as_str(), "offscreen" | "headless") {
            if let Some(ref b) = self.browser {
                b.close_browser();
            } else {
                let _ = edge::kill_profile_edge(&self.opts.profile_dir, Some(self.opts.port), 3.0);
            }
        }
        self.page = None;
        self.browser = None;
    }
}
