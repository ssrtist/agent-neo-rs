use crate::settings::{expand_tilde, user_home_dir};
use regex::Regex;
use serde_json::Value;
use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub const DEFAULT_CDP_PORT: u16 = 9365;
pub const PROFILE_LEAF: &str = "agent-neo-edge";
pub const EDGE_PROCESS: &str = "msedge.exe";

pub const EXTENSION_SUPPRESSION_FLAGS: &[&str] = &[
    "--disable-extensions",
    "--disable-component-extensions-with-background-pages",
    "--disable-default-apps",
    "--no-first-run",
    "--no-default-browser-check",
    "--disable-popup-blocking",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proc {
    pub pid: u32,
    pub name: String,
    pub cmdline: String,
}

#[derive(Debug, Clone)]
pub enum EdgeError {
    InvalidProfile(String),
    ForeignBrowser(String),
    LaunchFailed(String),
}

impl std::fmt::Display for EdgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EdgeError::InvalidProfile(s)
            | EdgeError::ForeignBrowser(s)
            | EdgeError::LaunchFailed(s) => write!(f, "{s}"),
        }
    }
}

impl std::error::Error for EdgeError {}

pub fn localappdata() -> PathBuf {
    if let Ok(la) = env::var("LOCALAPPDATA") {
        let trimmed = la.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    user_home_dir().join("AppData").join("Local")
}

pub fn default_profile_dir() -> PathBuf {
    localappdata().join(PROFILE_LEAF)
}

pub fn norm(path: &str) -> String {
    let cleaned_raw = path.trim().trim_matches('"');
    let p = expand_tilde(cleaned_raw);
    let abs = if p.is_absolute() {
        p
    } else {
        env::current_dir()
            .map(|c| c.join(&p))
            .unwrap_or(p)
    };
    let mut lex = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::Prefix(pre) => lex.push(pre.as_os_str()),
            Component::RootDir => lex.push(c.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    lex.components().next_back(),
                    Some(Component::RootDir | Component::Prefix(_))
                ) {
                    lex.pop();
                }
            }
            Component::Normal(s) => lex.push(s),
        }
    }
    let mut s = lex.to_string_lossy().to_string();
    if cfg!(windows) {
        s = s.replace('/', "\\").to_lowercase();
        while s.len() > 3 && s.ends_with('\\') {
            s.pop();
        }
    } else {
        while s.len() > 1 && s.ends_with('/') {
            s.pop();
        }
    }
    s
}

pub fn same_path(a: &str, b: &str) -> bool {
    norm(a) == norm(b)
}

pub fn forbidden_profile_dirs() -> Vec<PathBuf> {
    let la = localappdata();
    vec![
        la.join("Microsoft").join("Edge").join("User Data"),
        la.join("Google").join("Chrome").join("User Data"),
    ]
}

pub fn check_profile_dir(path: &str) -> Option<String> {
    if path.trim().is_empty() {
        return Some("the browser profile folder is empty".to_string());
    }
    let p = norm(path);
    let sep = if cfg!(windows) { '\\' } else { '/' };
    for bad in forbidden_profile_dirs() {
        let bad_str = bad.to_string_lossy().to_string();
        let b = norm(&bad_str);
        if p == b
            || p.starts_with(&format!("{b}{sep}"))
            || b.starts_with(&format!("{p}{sep}"))
        {
            return Some(format!(
                "{path} is (or contains, or is inside) a profile agent-neo must not use: {}",
                bad.display()
            ));
        }
    }
    let la_norm = norm(&localappdata().to_string_lossy());
    if p == la_norm || Path::new(&p).parent() == Some(Path::new(&p)) || Path::new(&p).parent().is_none() {
        return Some(format!("{path} is not a dedicated profile folder"));
    }
    None
}

pub fn cmdline_user_data_dirs(cmdline: &str) -> Vec<String> {
    let re = Regex::new(
        r#"(?i)"--user-data-dir=([^"]*)"|--user-data-dir="([^"]*)"|--user-data-dir=([^"\s]+)|--user-data-dir\s+(?:"([^"]*)"|([^"\s]+))"#,
    )
    .unwrap();
    let mut out = Vec::new();
    for caps in re.captures_iter(cmdline) {
        for idx in 1..=5 {
            if let Some(m) = caps.get(idx) {
                out.push(m.as_str().to_string());
                break;
            }
        }
    }
    out
}

pub fn is_profile_process(proc: &Proc, profile_dir: &str) -> bool {
    if !proc.name.eq_ignore_ascii_case(EDGE_PROCESS) {
        return false;
    }
    let dirs = cmdline_user_data_dirs(&proc.cmdline);
    !dirs.is_empty() && dirs.iter().all(|d| same_path(d, profile_dir))
}

pub fn profile_pids(processes: &[Proc], profile_dir: &str) -> Vec<u32> {
    processes
        .iter()
        .filter(|p| is_profile_process(p, profile_dir))
        .map(|p| p.pid)
        .collect()
}

pub fn port_owned_by_profile(port: u16, profile_dir: &str, processes: &[Proc]) -> bool {
    let needle = format!("--remote-debugging-port={port}");
    processes.iter().any(|p| {
        if !is_profile_process(p, profile_dir) {
            return false;
        }
        // Check exact token boundary (not followed by ASCII digit)
        let mut idx = 0;
        while let Some(pos) = p.cmdline[idx..].find(&needle) {
            let after = idx + pos + needle.len();
            let next_is_digit = p.cmdline.as_bytes().get(after).is_some_and(|b| b.is_ascii_digit());
            if !next_is_digit {
                return true;
            }
            idx += pos + needle.len();
        }
        false
    })
}

pub fn list_edge_processes() -> Vec<Proc> {
    #[cfg(windows)]
    {
        let ps = "Get-CimInstance Win32_Process -Filter \"Name='msedge.exe'\" | Select-Object ProcessId,Name,CommandLine | ConvertTo-Json -Compress";
        let mut c = Command::new("powershell.exe");
        c.args(["-NoProfile", "-NonInteractive", "-Command", ps]);
        c.creation_flags(CREATE_NO_WINDOW);
        let Ok(out) = c.output() else {
            return Vec::new();
        };
        let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if raw.is_empty() {
            return Vec::new();
        }
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            return Vec::new();
        };
        let arr = match val {
            Value::Array(a) => a,
            Value::Object(_) => vec![val],
            _ => return Vec::new(),
        };
        arr.into_iter()
            .filter_map(|item| {
                let pid = item.get("ProcessId")?.as_u64()? as u32;
                let name = item.get("Name").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let cmdline = item
                    .get("CommandLine")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                Some(Proc { pid, name, cmdline })
            })
            .collect()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

fn stop_pids(pids: &[u32]) {
    if pids.is_empty() {
        return;
    }
    #[cfg(windows)]
    {
        let joined: Vec<String> = pids.iter().map(|p| p.to_string()).collect();
        let ps = format!(
            "Stop-Process -Id {} -Force -ErrorAction SilentlyContinue",
            joined.join(",")
        );
        let mut c = Command::new("powershell.exe");
        c.args(["-NoProfile", "-NonInteractive", "-Command", &ps]);
        c.creation_flags(CREATE_NO_WINDOW);
        let _ = c.output();
    }
    #[cfg(not(windows))]
    {
        for p in pids {
            let _ = Command::new("kill").args(["-9", &p.to_string()]).status();
        }
    }
}

pub fn cdp_version(port: u16, timeout_secs: f64) -> Option<Value> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs_f64(timeout_secs.max(0.2)))
        .no_proxy()
        .build()
        .ok()?;
    let url = format!("http://127.0.0.1:{port}/json/version");
    let resp = client.get(&url).send().ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<Value>().ok()
}

pub fn cdp_targets(port: u16, timeout_secs: f64) -> Vec<Value> {
    let Ok(client) = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs_f64(timeout_secs.max(0.2)))
        .no_proxy()
        .build()
    else {
        return Vec::new();
    };
    let url = format!("http://127.0.0.1:{port}/json/list");
    let Ok(resp) = client.get(&url).send() else {
        return Vec::new();
    };
    resp.json::<Vec<Value>>().unwrap_or_default()
}

pub fn kill_profile_edge(
    profile_dir: &str,
    port: Option<u16>,
    wait_seconds: f64,
) -> Result<Vec<u32>, EdgeError> {
    if let Some(reason) = check_profile_dir(profile_dir) {
        return Err(EdgeError::InvalidProfile(format!(
            "refusing to end Edge processes: {reason}"
        )));
    }
    let pids = profile_pids(&list_edge_processes(), profile_dir);
    stop_pids(&pids);
    if !pids.is_empty() && wait_seconds > 0.0 {
        let deadline = Instant::now() + Duration::from_secs_f64(wait_seconds);
        while Instant::now() < deadline {
            let left = profile_pids(&list_edge_processes(), profile_dir);
            let port_busy = port.map(|p| cdp_version(p, 0.5).is_some()).unwrap_or(false);
            if left.is_empty() && !port_busy {
                break;
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }
    Ok(pids)
}

pub fn resolve_edge_binary() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(pf86) = env::var("ProgramFiles(x86)") {
        candidates.push(
            PathBuf::from(pf86)
                .join("Microsoft")
                .join("Edge")
                .join("Application")
                .join("msedge.exe"),
        );
    }
    if let Ok(pf) = env::var("ProgramFiles") {
        candidates.push(
            PathBuf::from(pf)
                .join("Microsoft")
                .join("Edge")
                .join("Application")
                .join("msedge.exe"),
        );
    }
    candidates.push(
        localappdata()
            .join("Microsoft")
            .join("Edge")
            .join("Application")
            .join("msedge.exe"),
    );
    candidates.push(PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"));
    candidates.push(PathBuf::from(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"));

    candidates.into_iter().find(|p| p.is_file())
}

pub fn ensure_profile_edge(
    profile_dir: &str,
    port: u16,
    force_fresh: bool,
    start_url: Option<&str>,
    browser_mode: &str,
) -> Result<Value, EdgeError> {
    if let Some(reason) = check_profile_dir(profile_dir) {
        return Err(EdgeError::InvalidProfile(format!(
            "agent-neo browser profile refused: {reason}"
        )));
    }
    if force_fresh {
        kill_profile_edge(profile_dir, Some(port), 10.0)?;
    }

    if let Some(ver) = cdp_version(port, 0.8) {
        let procs = list_edge_processes();
        if !port_owned_by_profile(port, profile_dir, &procs) {
            return Err(EdgeError::ForeignBrowser(format!(
                "CDP port {port} is answered by another browser not using profile {profile_dir}"
            )));
        }
        return Ok(ver);
    }

    let edge_bin = resolve_edge_binary().ok_or_else(|| {
        EdgeError::LaunchFailed("Could not locate msedge.exe on this computer".to_string())
    })?;
    let _ = fs::create_dir_all(profile_dir);

    let mut cmd = Command::new(&edge_bin);
    cmd.arg(format!("--remote-debugging-port={port}"));
    cmd.arg(format!("--user-data-dir={profile_dir}"));
    for flag in EXTENSION_SUPPRESSION_FLAGS {
        cmd.arg(flag);
    }
    match browser_mode {
        "headless" => {
            cmd.arg("--headless=new");
            cmd.arg("--window-size=1280,900");
            cmd.arg("--disable-features=msHubApps,msEdgeSidebarV2");
        }
        "offscreen" => {
            cmd.arg("--window-position=-32000,-32000");
            cmd.arg("--window-size=1280,900");
            cmd.arg("--disable-features=msHubApps,msEdgeSidebarV2,CalculateNativeWinOcclusion");
            cmd.arg("--disable-backgrounding-occluded-windows");
            cmd.arg("--disable-renderer-backgrounding");
        }
        _ => {
            cmd.arg("--window-size=1280,900");
            cmd.arg("--disable-features=msHubApps,msEdgeSidebarV2");
        }
    }
    if let Some(u) = start_url.filter(|s| !s.is_empty()) {
        cmd.arg(u);
    } else {
        cmd.arg("about:blank");
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    cmd.spawn()
        .map_err(|e| EdgeError::LaunchFailed(format!("failed spawning msedge.exe: {e}")))?;

    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Some(ver) = cdp_version(port, 0.8) {
            return Ok(ver);
        }
        std::thread::sleep(Duration::from_millis(250));
    }

    Err(EdgeError::LaunchFailed(format!(
        "Microsoft Edge did not expose CDP on port {port} within 20s"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixtures() -> (String, String, String, String, Vec<Proc>) {
        let la = localappdata().to_string_lossy().to_string();
        let ours = PathBuf::from(&la).join("agent-neo-edge").to_string_lossy().to_string();
        let other = PathBuf::from(&la).join("other-edge-profile").to_string_lossy().to_string();
        let real = PathBuf::from(&la).join("Microsoft").join("Edge").join("User Data").to_string_lossy().to_string();
        let chrome_real = PathBuf::from(&la).join("Google").join("Chrome").join("User Data").to_string_lossy().to_string();
        let exe = r#""C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe""#;
        let nested = PathBuf::from(&ours).join("nested").to_string_lossy().to_string();
        let x_ours = PathBuf::from(&la).join("x-agent-neo-edge").to_string_lossy().to_string();

        let procs = vec![
            Proc { pid: 101, name: "msedge.exe".into(), cmdline: format!("{exe} --remote-debugging-port=9366 --user-data-dir={other} --no-first-run about:blank") },
            Proc { pid: 102, name: "msedge.exe".into(), cmdline: format!("{exe} --type=renderer --user-data-dir=\"{other}\" --lang=en-US") },
            Proc { pid: 201, name: "msedge.exe".into(), cmdline: format!("{exe} --remote-debugging-port=9365 \"--user-data-dir={ours}\" --no-startup-window") },
            Proc { pid: 202, name: "msedge.exe".into(), cmdline: format!("{exe} --type=gpu-process --user-data-dir=\"{}\\\" --x", ours.to_uppercase()) },
            Proc { pid: 301, name: "msedge.exe".into(), cmdline: format!("{exe} --user-data-dir={ours}-old --remote-debugging-port=9399") },
            Proc { pid: 302, name: "msedge.exe".into(), cmdline: format!("{exe} --user-data-dir={x_ours}") },
            Proc { pid: 303, name: "msedge.exe".into(), cmdline: format!("{exe} --user-data-dir={nested}") },
            Proc { pid: 401, name: "msedge.exe".into(), cmdline: format!("{exe} --profile-directory=Default") },
            Proc { pid: 402, name: "msedge.exe".into(), cmdline: format!("{exe} --type=utility \"--user-data-dir={real}\" /prefetch:4") },
            Proc { pid: 501, name: "chrome.exe".into(), cmdline: format!("chrome.exe --user-data-dir={ours}") },
            Proc { pid: 601, name: "msedge.exe".into(), cmdline: format!("{exe} --user-data-dir={ours} --user-data-dir={other}") },
        ];
        (ours, real, chrome_real, la, procs)
    }

    #[test]
    fn only_processes_on_our_exact_profile_match() {
        let (ours, _real, _cr, _la, procs) = fixtures();
        assert_eq!(profile_pids(&procs, &ours), vec![201, 202]);
        assert_eq!(profile_pids(&procs, &format!("{ours}\\")), vec![201, 202]);
    }

    #[test]
    fn refuses_real_profiles_and_port_ownership() {
        let (ours, real, chrome_real, la, procs) = fixtures();
        let real_def = PathBuf::from(&real).join("Default").to_string_lossy().to_string();
        for bad in [&real, &real_def, &chrome_real, &la] {
            assert!(check_profile_dir(bad).is_some(), "expected refusal for {bad}");
        }
        assert!(check_profile_dir(&ours).is_none());

        assert!(port_owned_by_profile(9365, &ours, &procs));
        assert!(!port_owned_by_profile(9399, &ours, &procs));
        assert!(!port_owned_by_profile(936, &ours, &procs));
    }
}
