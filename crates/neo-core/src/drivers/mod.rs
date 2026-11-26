pub mod copilot;
pub mod custom;
pub mod deepseek;
pub mod desktop;
pub mod fake;
pub mod gemini;
pub mod web_base;
pub mod whatsapp;

use crate::edge;
use crate::events::CancelledError;
use crate::settings::Settings;
use crate::tasks::CancelToken;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

pub type StatusCallback = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Debug, Clone)]
pub enum DriverError {
    Cancelled(String),
    Message(String),
}

impl fmt::Display for DriverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DriverError::Cancelled(s) | DriverError::Message(s) => write!(f, "{s}"),
        }
    }
}

impl std::error::Error for DriverError {}

impl From<CancelledError> for DriverError {
    fn from(e: CancelledError) -> Self {
        DriverError::Cancelled(e.0)
    }
}

pub trait ChatDriver: Send {
    fn send_message(
        &mut self,
        prompt: &str,
        timeout_secs: f64,
        cancel: Option<&CancelToken>,
        status_callback: Option<&StatusCallback>,
    ) -> Result<String, DriverError>;

    fn new_conversation(&mut self) -> Result<(), DriverError>;

    fn close(&mut self);

    fn open_child(
        &mut self,
        _cancel: Option<&CancelToken>,
    ) -> Option<Result<Box<dyn ChatDriver>, DriverError>> {
        None
    }

    fn current_chat_url(&mut self) -> String {
        String::new()
    }

    fn open_chat_url(&mut self, _url: &str) -> bool {
        false
    }

    fn switch_account(&mut self, _cancel: Option<&CancelToken>) -> Result<(), DriverError> {
        self.new_conversation()
    }

    fn engine_name(&self) -> &str {
        "unknown"
    }
}

#[derive(Clone, Default)]
pub struct DriverConfig {
    pub force_fresh: bool,
    pub url_override: Option<String>,
    pub fake_backend: bool,
    pub fake_script: Option<PathBuf>,
    pub whatsapp_enabled: bool,
    pub notify: Option<StatusCallback>,
}

pub fn get_driver(
    settings: &Settings,
    cfg: DriverConfig,
) -> Result<Box<dyn ChatDriver>, DriverError> {
    if cfg.fake_backend {
        let script = fake::load_script(cfg.fake_script.as_deref())
            .map_err(DriverError::Message)?;
        return Ok(Box::new(fake::FakeChatDriver::new(script)));
    }

    let profile_dir = if settings.browser_profile_dir.trim().is_empty() {
        edge::default_profile_dir().to_string_lossy().to_string()
    } else {
        settings.browser_profile_dir.clone()
    };

    let make_web_opts = |default_url: &str| web_base::WebOptions {
        url: cfg
            .url_override
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| default_url.to_string()),
        port: settings.cdp_port as u16,
        profile_dir: profile_dir.clone(),
        force_fresh: cfg.force_fresh,
        browser_mode: settings.browser_mode.clone(),
        notify: cfg.notify.clone(),
    };

    let backend = settings.backend.trim().to_lowercase();
    match backend.as_str() {
        "copilot" | "web" => Ok(Box::new(copilot::WebCopilotDriver::new(make_web_opts(
            copilot::M365_COPILOT_WEB_URL,
        ))?)),
        "gemini" => Ok(Box::new(gemini::GeminiWebDriver::new(make_web_opts(
            gemini::GEMINI_WEB_URL,
        ))?)),
        "deepseek" => Ok(Box::new(deepseek::DeepSeekWebDriver::new(make_web_opts(
            deepseek::DEEPSEEK_WEB_URL,
        ))?)),
        "custom" => {
            let mut cust = settings.custom_options();
            if let Some(ref u) = cfg.url_override {
                if !u.trim().is_empty() {
                    cust.url = u.trim().to_string();
                }
            }
            let opts = make_web_opts(&cust.url);
            Ok(Box::new(custom::CustomWebDriver::new(cust, opts)?))
        }
        "whatsapp" => {
            if !cfg.whatsapp_enabled {
                return Err(DriverError::Message(
                    "WhatsAppWebDriver is currently disabled by default.".to_string(),
                ));
            }
            let opts = make_web_opts("");
            Ok(Box::new(whatsapp::WhatsAppWebDriver::new(
                &settings.whatsapp_phone,
                &settings.whatsapp_contact,
                opts,
                true,
            )?))
        }
        "desktop" => Ok(Box::new(desktop::DesktopCopilotDriver::new()?)),
        "auto" => {
            if desktop::DesktopCopilotDriver::is_copilot_running() {
                if let Ok(drv) = desktop::DesktopCopilotDriver::new() {
                    return Ok(Box::new(drv));
                }
            }
            Ok(Box::new(copilot::WebCopilotDriver::new(make_web_opts(
                copilot::M365_COPILOT_WEB_URL,
            ))?))
        }
        other => Err(DriverError::Message(format!("unknown backend: {other}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factory_builds_backends_and_enforces_whatsapp_disabled() {
        let mut s = Settings::default();
        s.backend = "gemini".into();
        let drv = get_driver(&s, DriverConfig::default()).unwrap();
        assert_eq!(drv.engine_name(), "gemini");

        s.backend = "deepseek".into();
        let ds = get_driver(&s, DriverConfig::default()).unwrap();
        assert_eq!(ds.engine_name(), "deepseek");

        s.backend = "whatsapp".into();
        let err = get_driver(&s, DriverConfig::default()).err().unwrap().to_string();
        assert!(err.to_lowercase().contains("disabled"));

        let wa = get_driver(
            &s,
            DriverConfig {
                whatsapp_enabled: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(wa.engine_name(), "whatsapp");

        // Refuses real Edge profile
        let mut bad_s = Settings::default();
        bad_s.browser_profile_dir = edge::forbidden_profile_dirs()[0].to_string_lossy().to_string();
        let err2 = get_driver(&bad_s, DriverConfig::default()).err().unwrap().to_string();
        assert!(err2.contains("refusing") || err2.contains("must not use"));
    }
}
