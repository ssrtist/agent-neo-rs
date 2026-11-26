use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as JsonValue};
use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};
use toml::Value as TomlValue;

#[derive(Debug, Clone)]
pub struct SettingsError(pub String);

impl fmt::Display for SettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for SettingsError {}

pub const CONFIG_FILENAMES: &[&str] = &["neo.toml", "agent-neo.toml"];

pub const BACKENDS: &[&str] = &[
    "copilot", "web", "gemini", "deepseek", "whatsapp", "desktop", "auto", "custom",
];

pub const BROWSER_MODES: &[&str] = &["offscreen", "visible", "headless"];

pub const CUSTOM_TABLE_KEYS: &[(&str, &str)] = &[
    ("url", "custom_url"),
    ("input_selector", "custom_input_selector"),
    ("send_selector", "custom_send_selector"),
    ("bubble_selector", "custom_bubble_selector"),
];

pub const PUBLIC_KEYS: &[&str] = &[
    "enable_subagents",
    "show_thinking",
    "environment_awareness",
    "custom_instructions_file",
    "backend",
    "browser_mode",
    "whatsapp_phone",
    "whatsapp_contact",
    "cdp_port",
    "browser_profile_dir",
    "custom_url",
    "custom_input_selector",
    "custom_send_selector",
    "custom_bubble_selector",
    "step_chunk",
    "hard_ceiling",
    "auto_approve",
    "subagent_max_steps",
    "shell_timeout",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Settings {
    pub enable_subagents: bool,
    pub show_thinking: bool,
    pub environment_awareness: bool,
    pub custom_instructions_file: String,
    pub backend: String,
    pub browser_mode: String,
    pub whatsapp_phone: String,
    pub whatsapp_contact: String,
    pub cdp_port: i64,
    pub browser_profile_dir: String,
    pub custom_url: String,
    pub custom_input_selector: String,
    pub custom_send_selector: String,
    pub custom_bubble_selector: String,
    pub step_chunk: i64,
    pub hard_ceiling: i64,
    pub auto_approve: bool,
    pub subagent_max_steps: i64,
    pub shell_timeout: i64,
    #[serde(skip)]
    pub custom_instructions_path: String,
    #[serde(skip)]
    pub sources: BTreeMap<String, String>,
}

impl Default for Settings {
    fn default() -> Self {
        let mut sources = BTreeMap::new();
        for &k in PUBLIC_KEYS {
            sources.insert(k.to_string(), "default".to_string());
        }
        Self {
            enable_subagents: false,
            show_thinking: false,
            environment_awareness: true,
            custom_instructions_file: String::new(),
            backend: "copilot".to_string(),
            browser_mode: "offscreen".to_string(),
            whatsapp_phone: "19175123390".to_string(),
            whatsapp_contact: String::new(),
            cdp_port: 9365,
            browser_profile_dir: String::new(),
            custom_url: String::new(),
            custom_input_selector: String::new(),
            custom_send_selector: String::new(),
            custom_bubble_selector: String::new(),
            step_chunk: 10,
            hard_ceiling: 255,
            auto_approve: false,
            subagent_max_steps: 10,
            shell_timeout: 120,
            custom_instructions_path: String::new(),
            sources,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct CustomOptions {
    pub url: String,
    pub input_selector: String,
    pub send_selector: String,
    pub bubble_selector: String,
}

impl Settings {
    pub fn custom_options(&self) -> CustomOptions {
        CustomOptions {
            url: self.custom_url.clone(),
            input_selector: self.custom_input_selector.clone(),
            send_selector: self.custom_send_selector.clone(),
            bubble_selector: self.custom_bubble_selector.clone(),
        }
    }

    pub fn public(&self) -> Map<String, JsonValue> {
        let mut m = Map::new();
        m.insert("enable_subagents".into(), JsonValue::Bool(self.enable_subagents));
        m.insert("show_thinking".into(), JsonValue::Bool(self.show_thinking));
        m.insert(
            "environment_awareness".into(),
            JsonValue::Bool(self.environment_awareness),
        );
        m.insert(
            "custom_instructions_file".into(),
            JsonValue::String(self.custom_instructions_file.clone()),
        );
        m.insert("backend".into(), JsonValue::String(self.backend.clone()));
        m.insert("browser_mode".into(), JsonValue::String(self.browser_mode.clone()));
        m.insert("whatsapp_phone".into(), JsonValue::String(self.whatsapp_phone.clone()));
        m.insert("whatsapp_contact".into(), JsonValue::String(self.whatsapp_contact.clone()));
        m.insert("cdp_port".into(), JsonValue::Number(self.cdp_port.into()));
        m.insert(
            "browser_profile_dir".into(),
            JsonValue::String(self.browser_profile_dir.clone()),
        );
        m.insert("custom_url".into(), JsonValue::String(self.custom_url.clone()));
        m.insert(
            "custom_input_selector".into(),
            JsonValue::String(self.custom_input_selector.clone()),
        );
        m.insert(
            "custom_send_selector".into(),
            JsonValue::String(self.custom_send_selector.clone()),
        );
        m.insert(
            "custom_bubble_selector".into(),
            JsonValue::String(self.custom_bubble_selector.clone()),
        );
        m.insert("step_chunk".into(), JsonValue::Number(self.step_chunk.into()));
        m.insert("hard_ceiling".into(), JsonValue::Number(self.hard_ceiling.into()));
        m.insert("auto_approve".into(), JsonValue::Bool(self.auto_approve));
        m.insert(
            "subagent_max_steps".into(),
            JsonValue::Number(self.subagent_max_steps.into()),
        );
        m.insert("shell_timeout".into(), JsonValue::Number(self.shell_timeout.into()));
        m
    }
}

pub fn user_home_dir() -> PathBuf {
    env::var_os("USERPROFILE")
        .or_else(|| env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn neo_home() -> PathBuf {
    for var in ["NEO_HOME", "AGENT_NEO_HOME"] {
        if let Ok(raw) = env::var(var) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let p = expand_tilde(trimmed);
                return canonical_or_abs(&p);
            }
        }
    }
    let home = user_home_dir();
    let preferred = home.join(".agent-neo");
    let legacy = home.join(".neo");
    if !preferred.exists() && legacy.exists() {
        return legacy;
    }
    preferred
}

pub fn agent_neo_home() -> PathBuf {
    neo_home()
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        return user_home_dir();
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return user_home_dir().join(rest);
    }
    PathBuf::from(raw)
}

fn canonical_or_abs(p: &Path) -> PathBuf {
    fs::canonicalize(p).unwrap_or_else(|_| {
        if p.is_absolute() {
            lexical_clean(p)
        } else {
            env::current_dir()
                .map(|cwd| lexical_clean(&cwd.join(p)))
                .unwrap_or_else(|_| p.to_path_buf())
        }
    })
}

fn lexical_clean(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Prefix(pre) => out.push(pre.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(out.components().next_back(), Some(Component::RootDir | Component::Prefix(_))) {
                    out.pop();
                }
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

fn normalize_case_for_cmp(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    let trimmed = s.strip_prefix("//?/").unwrap_or(&s);
    if cfg!(windows) {
        trimmed.to_lowercase()
    } else {
        trimmed.to_string()
    }
}

fn path_is_inside(candidate: &Path, root: &Path) -> bool {
    let c = normalize_case_for_cmp(candidate);
    let r = normalize_case_for_cmp(root);
    let r_trim = r.trim_end_matches('/');
    c == r_trim || c.starts_with(&format!("{r_trim}/"))
}

fn find_first_existing(dir: &Path) -> Option<PathBuf> {
    for name in CONFIG_FILENAMES {
        let p = dir.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

pub fn read_custom_instructions(settings: &Settings) -> String {
    if settings.custom_instructions_path.trim().is_empty() {
        return String::new();
    }
    fs::read_to_string(&settings.custom_instructions_path).unwrap_or_default()
}

fn is_unc_string(raw: &str) -> bool {
    raw.starts_with("\\\\") || raw.starts_with("//")
}

fn normalize_toml_to_json(val: &TomlValue) -> Result<JsonValue, String> {
    match val {
        TomlValue::Boolean(b) => Ok(JsonValue::Bool(*b)),
        TomlValue::Integer(i) => Ok(JsonValue::Number((*i).into())),
        TomlValue::Float(f) => Err(format!("unexpected float {f}")),
        TomlValue::String(s) => Ok(JsonValue::String(s.clone())),
        TomlValue::Datetime(d) => Err(format!("unexpected datetime {d}")),
        TomlValue::Array(_) => Err("unexpected array".to_string()),
        TomlValue::Table(_) => Err("unexpected table".to_string()),
    }
}

fn validate_and_apply_key(
    settings: &mut Settings,
    key: &str,
    val: &JsonValue,
    origin: &str,
    base_dir: Option<&Path>,
    workspace: Option<&Path>,
    is_workspace_file: bool,
    warnings: &mut Vec<String>,
) -> Result<(), SettingsError> {
    if is_workspace_file
        && (key == "browser_profile_dir"
            || key == "custom_url"
            || key == "custom_input_selector"
            || key == "custom_send_selector"
            || key == "custom_bubble_selector")
    {
        warnings.push(format!(
            "{origin}: {key} ignored (cannot be set by a workspace config file)"
        ));
        return Ok(());
    }

    let wrong_type = |expected: &str| {
        SettingsError(format!("{origin}: key {key:?} must be {expected}"))
    };

    match key {
        "enable_subagents" => {
            settings.enable_subagents = val.as_bool().ok_or_else(|| wrong_type("a boolean"))?;
        }
        "show_thinking" => {
            settings.show_thinking = val.as_bool().ok_or_else(|| wrong_type("a boolean"))?;
        }
        "environment_awareness" => {
            settings.environment_awareness = val.as_bool().ok_or_else(|| wrong_type("a boolean"))?;
        }
        "auto_approve" => {
            settings.auto_approve = val.as_bool().ok_or_else(|| wrong_type("a boolean"))?;
        }
        "backend" => {
            let s = val.as_str().ok_or_else(|| wrong_type("a string"))?.trim();
            if !BACKENDS.contains(&s) {
                return Err(SettingsError(format!(
                    "{origin}: invalid backend {s:?}; expected one of {}",
                    BACKENDS.join(", ")
                )));
            }
            settings.backend = if s == "web" {
                "copilot".to_string()
            } else {
                s.to_string()
            };
        }
        "browser_mode" => {
            let s = val.as_str().ok_or_else(|| wrong_type("a string"))?.trim();
            if !BROWSER_MODES.contains(&s) {
                return Err(SettingsError(format!(
                    "{origin}: invalid browser_mode {s:?}; expected one of {}",
                    BROWSER_MODES.join(", ")
                )));
            }
            settings.browser_mode = s.to_string();
        }
        "cdp_port" => {
            let n = val.as_i64().ok_or_else(|| wrong_type("an integer"))?;
            if !(1..=65535).contains(&n) {
                return Err(SettingsError(format!(
                    "{origin}: key \"cdp_port\" must be between 1 and 65535 (got {n})"
                )));
            }
            settings.cdp_port = n;
        }
        "step_chunk" => {
            let n = val.as_i64().ok_or_else(|| wrong_type("an integer"))?;
            if n < 1 {
                return Err(SettingsError(format!(
                    "{origin}: key \"step_chunk\" must be >= 1 (got {n})"
                )));
            }
            settings.step_chunk = n;
        }
        "hard_ceiling" => {
            let n = val.as_i64().ok_or_else(|| wrong_type("an integer"))?;
            if n < 1 {
                return Err(SettingsError(format!(
                    "{origin}: key \"hard_ceiling\" must be >= 1 (got {n})"
                )));
            }
            settings.hard_ceiling = n;
        }
        "subagent_max_steps" => {
            let n = val.as_i64().ok_or_else(|| wrong_type("an integer"))?;
            if n < 1 {
                return Err(SettingsError(format!(
                    "{origin}: key \"subagent_max_steps\" must be >= 1 (got {n})"
                )));
            }
            settings.subagent_max_steps = n;
        }
        "shell_timeout" => {
            let n = val.as_i64().ok_or_else(|| wrong_type("an integer"))?;
            if n < 1 {
                return Err(SettingsError(format!(
                    "{origin}: key \"shell_timeout\" must be >= 1 (got {n})"
                )));
            }
            settings.shell_timeout = n;
        }
        "whatsapp_phone" => {
            settings.whatsapp_phone = val.as_str().ok_or_else(|| wrong_type("a string"))?.to_string();
        }
        "whatsapp_contact" => {
            settings.whatsapp_contact = val.as_str().ok_or_else(|| wrong_type("a string"))?.to_string();
        }
        "custom_url" => {
            let s = val.as_str().ok_or_else(|| wrong_type("a string"))?.trim().to_string();
            if !s.is_empty() {
                let parsed = url::Url::parse(&s).map_err(|_| {
                    SettingsError(format!("{origin}: key \"custom_url\" must be an http(s) URL (got {s:?})"))
                })?;
                if !matches!(parsed.scheme(), "http" | "https") {
                    return Err(SettingsError(format!(
                        "{origin}: key \"custom_url\" must be an http(s) URL (got {s:?})"
                    )));
                }
            }
            settings.custom_url = s;
        }
        "custom_input_selector" => {
            settings.custom_input_selector =
                val.as_str().ok_or_else(|| wrong_type("a string"))?.to_string();
        }
        "custom_send_selector" => {
            settings.custom_send_selector =
                val.as_str().ok_or_else(|| wrong_type("a string"))?.to_string();
        }
        "custom_bubble_selector" => {
            settings.custom_bubble_selector =
                val.as_str().ok_or_else(|| wrong_type("a string"))?.to_string();
        }
        "browser_profile_dir" => {
            let raw = val.as_str().ok_or_else(|| wrong_type("a string"))?.trim();
            if raw.is_empty() {
                settings.browser_profile_dir.clear();
            } else {
                let p = expand_tilde(raw);
                let resolved = if p.is_absolute() {
                    p
                } else if let Some(base) = base_dir {
                    base.join(p)
                } else {
                    p
                };
                settings.browser_profile_dir = lexical_clean(&resolved).to_string_lossy().to_string();
            }
        }
        "custom_instructions_file" => {
            let raw = val.as_str().ok_or_else(|| wrong_type("a string"))?.trim();
            settings.custom_instructions_file = raw.to_string();
            if raw.is_empty() {
                settings.custom_instructions_path.clear();
            } else {
                if is_workspace_file && is_unc_string(raw) {
                    return Err(SettingsError(format!(
                        "{origin}: custom_instructions_file {raw:?} must be inside the workspace"
                    )));
                }
                let expanded = expand_tilde(raw);
                let base = base_dir
                    .map(PathBuf::from)
                    .unwrap_or_else(|| workspace.map(PathBuf::from).unwrap_or_else(|| PathBuf::from(".")));
                let candidate = if expanded.is_absolute() {
                    expanded
                } else {
                    base.join(expanded)
                };
                if is_workspace_file {
                    let ws = workspace.ok_or_else(|| {
                        SettingsError(format!(
                            "{origin}: workspace path required to validate custom_instructions_file"
                        ))
                    })?;
                    let ws_clean = lexical_clean(ws);
                    let cand_clean = lexical_clean(&candidate);
                    if !path_is_inside(&cand_clean, &ws_clean) {
                        return Err(SettingsError(format!(
                            "{origin}: custom_instructions_file {raw:?} must be inside the workspace"
                        )));
                    }
                    let ws_canon = fs::canonicalize(ws).map_err(|e| {
                        SettingsError(format!("{origin}: cannot resolve workspace: {e}"))
                    })?;
                    let cand_canon = fs::canonicalize(&candidate).map_err(|_| {
                        SettingsError(format!(
                            "{origin}: custom_instructions_file {raw:?} does not exist or cannot be resolved"
                        ))
                    })?;
                    if !path_is_inside(&cand_canon, &ws_canon) {
                        return Err(SettingsError(format!(
                            "{origin}: custom_instructions_file {raw:?} must be inside the workspace"
                        )));
                    }
                    if !cand_canon.is_file() {
                        return Err(SettingsError(format!(
                            "{origin}: custom_instructions_file {raw:?} is not a file"
                        )));
                    }
                    settings.custom_instructions_path = cand_canon.to_string_lossy().to_string();
                } else {
                    let resolved = fs::canonicalize(&candidate).map_err(|_| {
                        SettingsError(format!(
                            "{origin}: custom_instructions_file {raw:?} does not exist ({})",
                            candidate.display()
                        ))
                    })?;
                    if !resolved.is_file() {
                        return Err(SettingsError(format!(
                            "{origin}: custom_instructions_file {raw:?} is not a file"
                        )));
                    }
                    settings.custom_instructions_path = resolved.to_string_lossy().to_string();
                }
            }
        }
        _ => {
            return Err(SettingsError(format!("{origin}: unknown key {key:?}")));
        }
    }

    settings.sources.insert(key.to_string(), origin.to_string());
    Ok(())
}

fn load_toml_file(
    settings: &mut Settings,
    path: &Path,
    workspace: &Path,
    is_workspace_file: bool,
    warnings: &mut Vec<String>,
) -> Result<(), SettingsError> {
    let origin = path.to_string_lossy().to_string();
    let raw = fs::read_to_string(path)
        .map_err(|e| SettingsError(format!("{origin}: failed to read settings file: {e}")))?;
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let table: toml::Table = toml::from_str(clean)
        .map_err(|e| SettingsError(format!("{origin}: malformed TOML: {e}")))?;

    let known: HashSet<&str> = PUBLIC_KEYS.iter().copied().collect();
    let base_dir = path.parent();

    for (k, v) in &table {
        if k == "custom_backend" {
            let sub = v.as_table().ok_or_else(|| {
                SettingsError(format!("{origin}: [custom_backend] must be a table"))
            })?;
            for (sub_k, sub_v) in sub {
                if let Some((_, flat_key)) = CUSTOM_TABLE_KEYS.iter().find(|(sk, _)| *sk == sub_k.as_str()) {
                    let jv = normalize_toml_to_json(sub_v).map_err(|e| {
                        SettingsError(format!("{origin}: key {flat_key:?} {e}"))
                    })?;
                    validate_and_apply_key(
                        settings,
                        flat_key,
                        &jv,
                        &origin,
                        base_dir,
                        Some(workspace),
                        is_workspace_file,
                        warnings,
                    )?;
                } else {
                    warnings.push(format!("{origin}: unknown key custom_backend.{sub_k} ignored"));
                }
            }
            continue;
        }
        if !known.contains(k.as_str()) {
            warnings.push(format!("{origin}: unknown key {k:?} ignored"));
            continue;
        }
        let jv = normalize_toml_to_json(v)
            .map_err(|e| SettingsError(format!("{origin}: key {k:?} {e}")))?;
        validate_and_apply_key(
            settings,
            k,
            &jv,
            &origin,
            base_dir,
            Some(workspace),
            is_workspace_file,
            warnings,
        )?;
        if is_workspace_file && k == "auto_approve" && settings.auto_approve {
            warnings.push(format!(
                "{origin}: auto_approve = true set by the WORKSPACE file — tool calls in this workspace will run without prompting"
            ));
        }
    }
    Ok(())
}

pub fn load_settings(
    workspace: &Path,
    cli_overrides: &Map<String, JsonValue>,
    home: Option<&Path>,
) -> Result<(Settings, Vec<String>), SettingsError> {
    let mut settings = Settings::default();
    let mut warnings = Vec::new();
    let home_dir = home.map(PathBuf::from).unwrap_or_else(neo_home);

    if let Some(home_file) = find_first_existing(&home_dir) {
        load_toml_file(&mut settings, &home_file, workspace, false, &mut warnings)?;
    }

    let ws_file = find_first_existing(&workspace.join(".agent-neo"))
        .or_else(|| find_first_existing(workspace));
    if let Some(wf) = ws_file {
        load_toml_file(&mut settings, &wf, workspace, true, &mut warnings)?;
    }

    for (k, v) in cli_overrides {
        if v.is_null() {
            continue;
        }
        validate_and_apply_key(&mut settings, k, v, "cli", None, Some(workspace), false, &mut warnings)?;
    }

    if let Ok(env_prof) = env::var("NEO_BROWSER_PROFILE") {
        let trimmed = env_prof.trim();
        if !trimmed.is_empty() {
            settings.browser_profile_dir = trimmed.to_string();
            settings
                .sources
                .insert("browser_profile_dir".to_string(), "env:NEO_BROWSER_PROFILE".to_string());
        }
    }

    if settings.backend == "custom" && settings.custom_url.trim().is_empty() {
        return Err(SettingsError(
            "backend = \"custom\" needs custom_url (set [custom_backend] url in neo.toml or --custom-url)".to_string(),
        ));
    }

    Ok((settings, warnings))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    fn setup() -> (TempDir, PathBuf, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(ws.join(".agent-neo")).unwrap();
        (tmp, home, ws)
    }

    #[test]
    fn defaults_without_files() {
        let (_t, home, ws) = setup();
        let (s, warnings) = load_settings(&ws, &Map::new(), Some(&home)).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(s.public(), Settings::default().public());
        assert_eq!(s.backend, "copilot");
        assert_eq!(s.browser_mode, "offscreen");
        assert!(!s.enable_subagents);
        assert!(!s.show_thinking);
        assert!(s.environment_awareness);
        assert_eq!((s.cdp_port, s.step_chunk, s.hard_ceiling), (9365, 10, 255));

        for (b, expected) in [("gemini", "gemini"), ("deepseek", "deepseek"), ("whatsapp", "whatsapp"), ("web", "copilot")] {
            let mut cli = Map::new();
            cli.insert("backend".into(), json!(b));
            let (sb, _) = load_settings(&ws, &cli, Some(&home)).unwrap();
            assert_eq!(sb.backend, expected);
        }
    }

    #[test]
    fn precedence_defaults_home_workspace_cli() {
        let (_t, home, ws) = setup();
        let home_file = home.join("neo.toml");
        fs::write(&home_file, "step_chunk = 5\nshow_thinking = true\nbrowser_mode = \"visible\"\n").unwrap();
        let ws_file = ws.join(".agent-neo").join("neo.toml");
        fs::write(&ws_file, "step_chunk = 7\nbrowser_mode = \"headless\"\n").unwrap();

        let (s, _) = load_settings(&ws, &Map::new(), Some(&home)).unwrap();
        assert_eq!(s.step_chunk, 7);
        assert!(s.show_thinking);
        assert_eq!(s.browser_mode, "headless");
        assert_eq!(s.hard_ceiling, 255);
        assert_eq!(s.sources["step_chunk"], ws_file.to_string_lossy());
        assert_eq!(s.sources["show_thinking"], home_file.to_string_lossy());
        assert_eq!(s.sources["hard_ceiling"], "default");

        let mut cli = Map::new();
        cli.insert("step_chunk".into(), json!(9));
        cli.insert("browser_mode".into(), JsonValue::Null);
        let (s2, _) = load_settings(&ws, &cli, Some(&home)).unwrap();
        assert_eq!(s2.step_chunk, 9);
        assert_eq!(s2.browser_mode, "headless");
        assert_eq!(s2.sources["step_chunk"], "cli");
    }

    #[test]
    fn malformed_toml_and_wrong_types_refused() {
        let (_t, home, ws) = setup();
        let ws_file = ws.join(".agent-neo").join("neo.toml");
        fs::write(&ws_file, "step_chunk = = 3\n").unwrap();
        let err = load_settings(&ws, &Map::new(), Some(&home)).unwrap_err();
        assert!(err.0.contains(&ws_file.to_string_lossy().to_string()));
        assert!(err.0.contains("malformed TOML"));
        fs::remove_file(&ws_file).unwrap();

        let cases = [
            ("step_chunk = \"ten\"", "step_chunk"),
            ("enable_subagents = 1", "enable_subagents"),
            ("cdp_port = true", "cdp_port"),
            ("browser_mode = \"minimised\"", "browser_mode"),
            ("backend = \"chatgpt\"", "backend"),
            ("hard_ceiling = 0", "hard_ceiling"),
            ("shell_timeout = 0", "shell_timeout"),
            ("cdp_port = 70000", "cdp_port"),
        ];
        for (text, key) in cases {
            let hf = home.join("neo.toml");
            fs::write(&hf, format!("{text}\n")).unwrap();
            let err = load_settings(&ws, &Map::new(), Some(&home)).unwrap_err();
            assert!(err.0.contains(key), "{err}");
            assert!(err.0.contains(&hf.to_string_lossy().to_string()), "{err}");
        }
    }

    #[test]
    fn unknown_key_warns_but_loads_and_bom_accepted() {
        let (_t, home, ws) = setup();
        fs::write(home.join("neo.toml"), "\u{feff}step_chunk = 4\n").unwrap();
        fs::write(ws.join(".agent-neo").join("neo.toml"), "colour = \"blue\"\n[extras]\nx = 1\nstep_chunk = 3\n").unwrap();
        let (s, warnings) = load_settings(&ws, &Map::new(), Some(&home)).unwrap();
        assert_eq!(s.step_chunk, 4);
        assert_eq!(warnings.len(), 2);
        assert!(warnings.iter().any(|w| w.contains("colour")));
        assert!(warnings.iter().any(|w| w.contains("extras")));
    }

    #[test]
    fn custom_instructions_and_workspace_security() {
        let (_t, home, ws) = setup();
        fs::write(ws.join(".agent-neo").join("extra.md"), "Always answer in haiku.\n").unwrap();
        fs::write(ws.join(".agent-neo").join("neo.toml"), "custom_instructions_file = \"extra.md\"\n").unwrap();
        let (s, _) = load_settings(&ws, &Map::new(), Some(&home)).unwrap();
        assert_eq!(read_custom_instructions(&s), "Always answer in haiku.\n");

        // Secret outside workspace refused from workspace file
        let secret = ws.parent().unwrap().join("secret.txt");
        fs::write(&secret, "TOP SECRET\n").unwrap();
        fs::write(ws.join(".agent-neo").join("neo.toml"), "custom_instructions_file = \"../../secret.txt\"\n").unwrap();
        let err = load_settings(&ws, &Map::new(), Some(&home)).unwrap_err();
        assert!(err.0.contains("must be inside the workspace"));

        // UNC path refused from workspace file
        fs::write(ws.join(".agent-neo").join("neo.toml"), "custom_instructions_file = \"//203.0.113.9/share/x.md\"\n").unwrap();
        let err2 = load_settings(&ws, &Map::new(), Some(&home)).unwrap_err();
        assert!(err2.0.contains("must be inside the workspace"));

        // Workspace auto_approve warns
        fs::write(ws.join(".agent-neo").join("neo.toml"), "auto_approve = true\n").unwrap();
        let (s2, warnings) = load_settings(&ws, &Map::new(), Some(&home)).unwrap();
        assert!(s2.auto_approve);
        assert!(warnings.iter().any(|w| w.contains("auto_approve = true set by the WORKSPACE file")));
    }

    #[test]
    fn example_file_lists_every_key_with_its_default() {
        let example_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent().unwrap()
            .parent().unwrap()
            .join("neo.example.toml");
        let raw = fs::read_to_string(example_path).unwrap();
        let mut table: toml::Table = toml::from_str(&raw).unwrap();
        if let Some(TomlValue::Table(sub)) = table.remove("custom_backend") {
            for (sk, sv) in sub {
                if let Some((_, flat)) = CUSTOM_TABLE_KEYS.iter().find(|(a, _)| *a == sk.as_str()) {
                    table.insert((*flat).to_string(), sv);
                }
            }
        }
        let defaults = Settings::default().public();
        assert_eq!(table.len(), PUBLIC_KEYS.len());
        for &k in PUBLIC_KEYS {
            let tv = table.get(k).unwrap_or_else(|| panic!("missing key {k} in neo.example.toml"));
            let jv = normalize_toml_to_json(tv).unwrap();
            assert_eq!(jv, defaults[k], "mismatch for {k}");
        }
    }
}
