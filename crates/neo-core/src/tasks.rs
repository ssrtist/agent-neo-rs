use crate::events::CancelledError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const MAX_BUFFER_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WakeupPayload {
    pub watch_id: String,
    pub task_id: Option<String>,
    pub reason: String,
    pub prompt: String,
}

pub type WakeupCallback = Arc<dyn Fn(WakeupPayload) + Send + Sync>;

#[derive(Debug, Clone)]
pub struct CancelToken(pub Arc<AtomicBool>);

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    pub fn set(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn clear(&self) {
        self.0.store(false, Ordering::SeqCst);
    }

    pub fn is_set(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    pub fn wait(&self, dur: Duration) -> bool {
        let deadline = Instant::now() + dur;
        while !self.is_set() {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let slice = (deadline - now).min(Duration::from_millis(25));
            thread::sleep(slice);
        }
        true
    }
}

pub fn clean_powershell_env(env_map: &HashMap<String, String>) -> HashMap<String, String> {
    let mut out = env_map.clone();
    for (k, v) in env_map {
        if k.eq_ignore_ascii_case("PSModulePath") {
            let sep = if cfg!(windows) { ';' } else { ':' };
            let filtered: Vec<&str> = v
                .split(sep)
                .filter(|seg| {
                    let low = seg.to_lowercase().replace('/', "\\");
                    !low.contains("powershell\\7") && !low.contains("microsoft.powershell_7")
                })
                .collect();
            out.insert(k.clone(), filtered.join(&sep.to_string()));
        }
    }
    out
}

fn spawn_shell_child(command: &str, workspace: &Path) -> Result<Child, String> {
    let mut cmd = if cfg!(windows) {
        let mut c = Command::new("powershell.exe");
        c.args(["-NoProfile", "-NonInteractive", "-Command", command]);
        #[cfg(windows)]
        c.creation_flags(CREATE_NO_WINDOW);
        let current_env: HashMap<String, String> = std::env::vars().collect();
        let cleaned = clean_powershell_env(&current_env);
        c.env_clear();
        c.envs(cleaned);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", command]);
        c
    };

    cmd.current_dir(workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to start shell command: {e}"))
}

pub fn kill_tree(pid: u32) {
    #[cfg(windows)]
    {
        let mut c = Command::new("taskkill");
        c.args(["/PID", &pid.to_string(), "/T", "/F"]);
        c.creation_flags(CREATE_NO_WINDOW);
        c.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _ = c.status();
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status();
    }
}

fn append_capped(buf: &Arc<Mutex<Vec<u8>>>, chunk: &[u8]) {
    let mut g = buf.lock().unwrap();
    g.extend_from_slice(chunk);
    if g.len() > MAX_BUFFER_BYTES {
        let drop_n = g.len() - MAX_BUFFER_BYTES;
        g.drain(0..drop_n);
    }
}

fn spawn_pipe_drainer<R: Read + Send + 'static>(mut reader: R, buf: Arc<Mutex<Vec<u8>>>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut tmp = [0u8; 4096];
        loop {
            match reader.read(&mut tmp) {
                Ok(0) | Err(_) => break,
                Ok(n) => append_capped(&buf, &tmp[..n]),
            }
        }
    })
}

fn buf_to_string(buf: &Arc<Mutex<Vec<u8>>>) -> String {
    let g = buf.lock().unwrap();
    String::from_utf8_lossy(&g).to_string()
}

fn format_timeout_secs(secs: f64) -> String {
    if (secs - secs.round()).abs() < 1e-6 {
        format!("{}", secs.round() as i64)
    } else {
        let s = format!("{secs:.3}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

pub fn run_shell_command(
    command: &str,
    workspace: &Path,
    cancel: Option<&CancelToken>,
    timeout_secs: f64,
) -> Result<String, CancelledError> {
    let mut child = match spawn_shell_child(command, workspace) {
        Ok(c) => c,
        Err(e) => {
            return Ok(json!({"exit_code": -1, "stdout": "", "stderr": e}).to_string());
        }
    };
    let pid = child.id();
    let stdout_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::new()));

    let h_out = child
        .stdout
        .take()
        .map(|s| spawn_pipe_drainer(s, Arc::clone(&stdout_buf)));
    let h_err = child
        .stderr
        .take()
        .map(|s| spawn_pipe_drainer(s, Arc::clone(&stderr_buf)));

    let start = Instant::now();
    let deadline = start + Duration::from_secs_f64(timeout_secs.max(0.05));

    let exit_code: i32;
    loop {
        if let Some(tok) = cancel {
            if tok.is_set() {
                kill_tree(pid);
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = h_out {
                    let _ = h.join();
                }
                if let Some(h) = h_err {
                    let _ = h.join();
                }
                return Err(CancelledError("stopped while running shell command".to_string()));
            }
        }

        match child.try_wait() {
            Ok(Some(status)) => {
                exit_code = status.code().unwrap_or(-1);
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_tree(pid);
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(h) = h_out {
                        let _ = h.join();
                    }
                    if let Some(h) = h_err {
                        let _ = h.join();
                    }
                    let out = buf_to_string(&stdout_buf);
                    let mut err = buf_to_string(&stderr_buf);
                    let msg = format!(
                        "command timed out after {} seconds",
                        format_timeout_secs(timeout_secs)
                    );
                    if err.is_empty() {
                        err = msg;
                    } else {
                        err = format!("{err}\n{msg}");
                    }
                    return Ok(json!({
                        "exit_code": -1,
                        "stdout": out,
                        "stderr": err,
                    })
                    .to_string());
                }
                thread::sleep(Duration::from_millis(30));
            }
            Err(e) => {
                exit_code = -1;
                append_capped(&stderr_buf, format!("wait error: {e}").as_bytes());
                break;
            }
        }
    }

    if let Some(h) = h_out {
        let _ = h.join();
    }
    if let Some(h) = h_err {
        let _ = h.join();
    }

    Ok(json!({
        "exit_code": exit_code,
        "stdout": buf_to_string(&stdout_buf),
        "stderr": buf_to_string(&stderr_buf),
    })
    .to_string())
}

struct ManagedTask {
    id: String,
    command: String,
    pid: u32,
    started_at: f64,
    status: Mutex<String>,
    exit_code: Mutex<Option<i32>>,
    finished_at: Mutex<Option<f64>>,
    stdout: Arc<Mutex<Vec<u8>>>,
    stderr: Arc<Mutex<Vec<u8>>>,
    kill_requested: Arc<AtomicBool>,
}

impl ManagedTask {
    fn snapshot(&self, include_output: bool) -> Value {
        let st = self.status.lock().unwrap().clone();
        let code = *self.exit_code.lock().unwrap();
        let fin = *self.finished_at.lock().unwrap();
        let mut obj = json!({
            "task_id": self.id,
            "command": self.command,
            "pid": self.pid,
            "status": st,
            "exit_code": code,
            "started_at": self.started_at,
            "finished_at": fin,
        });
        if include_output {
            obj["stdout"] = Value::String(buf_to_string(&self.stdout));
            obj["stderr"] = Value::String(buf_to_string(&self.stderr));
        }
        obj
    }
}

struct WatchEntry {
    id: String,
    cancelled: Arc<AtomicBool>,
}

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub struct TaskManager {
    root: Mutex<PathBuf>,
    tasks: Mutex<HashMap<String, Arc<ManagedTask>>>,
    next_task_id: AtomicUsize,
    watches: Mutex<HashMap<String, Arc<WatchEntry>>>,
    next_watch_id: AtomicUsize,
    on_wakeup: Mutex<Option<WakeupCallback>>,
}

impl TaskManager {
    pub fn new(root: impl AsRef<Path>, on_wakeup: Option<WakeupCallback>) -> Self {
        let root_path = std::fs::canonicalize(root.as_ref())
            .unwrap_or_else(|_| root.as_ref().to_path_buf());
        Self {
            root: Mutex::new(root_path),
            tasks: Mutex::new(HashMap::new()),
            next_task_id: AtomicUsize::new(1),
            watches: Mutex::new(HashMap::new()),
            next_watch_id: AtomicUsize::new(1),
            on_wakeup: Mutex::new(on_wakeup),
        }
    }

    pub fn root(&self) -> PathBuf {
        self.root.lock().unwrap().clone()
    }

    pub fn set_root(&self, root: impl AsRef<Path>) {
        let p = std::fs::canonicalize(root.as_ref())
            .unwrap_or_else(|_| root.as_ref().to_path_buf());
        *self.root.lock().unwrap() = p;
    }

    pub fn set_on_wakeup(&self, cb: Option<WakeupCallback>) {
        *self.on_wakeup.lock().unwrap() = cb;
    }

    pub fn start_task(&self, command: &str) -> Result<Value, String> {
        let ws = self.root();
        let mut child = spawn_shell_child(command, &ws)?;
        let pid = child.id();
        let id = format!("task_{}", self.next_task_id.fetch_add(1, Ordering::SeqCst));

        let stdout = Arc::new(Mutex::new(Vec::new()));
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let h_out = child.stdout.take().map(|s| spawn_pipe_drainer(s, Arc::clone(&stdout)));
        let h_err = child.stderr.take().map(|s| spawn_pipe_drainer(s, Arc::clone(&stderr)));
        let kill_requested = Arc::new(AtomicBool::new(false));

        let task = Arc::new(ManagedTask {
            id: id.clone(),
            command: command.to_string(),
            pid,
            started_at: now_epoch(),
            status: Mutex::new("running".to_string()),
            exit_code: Mutex::new(None),
            finished_at: Mutex::new(None),
            stdout,
            stderr,
            kill_requested: Arc::clone(&kill_requested),
        });

        self.tasks.lock().unwrap().insert(id, Arc::clone(&task));

        let t_ref = Arc::clone(&task);
        thread::spawn(move || {
            let code = loop {
                if kill_requested.load(Ordering::SeqCst) {
                    let _ = child.kill();
                    let st = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
                    break st;
                }
                match child.try_wait() {
                    Ok(Some(st)) => break st.code().unwrap_or(-1),
                    Ok(None) => thread::sleep(Duration::from_millis(30)),
                    Err(_) => break -1,
                }
            };
            if let Some(h) = h_out {
                let _ = h.join();
            }
            if let Some(h) = h_err {
                let _ = h.join();
            }
            let was_killed = kill_requested.load(Ordering::SeqCst);
            *t_ref.exit_code.lock().unwrap() = Some(code);
            *t_ref.finished_at.lock().unwrap() = Some(now_epoch());
            let mut st = t_ref.status.lock().unwrap();
            if was_killed {
                *st = "killed".to_string();
            } else {
                *st = "exited".to_string();
            }
        });

        Ok(json!({
            "task_id": task.id,
            "pid": task.pid,
            "status": "running",
        }))
    }

    pub fn read_task(&self, task_id: &str) -> Result<Value, String> {
        let task = self
            .tasks
            .lock()
            .unwrap()
            .get(task_id)
            .cloned()
            .ok_or_else(|| format!("unknown task_id {task_id:?}"))?;
        Ok(task.snapshot(true))
    }

    pub fn wait_task(
        &self,
        task_id: &str,
        timeout_secs: f64,
        cancel: Option<&CancelToken>,
    ) -> Result<Value, CancelledError> {
        let task = match self.tasks.lock().unwrap().get(task_id).cloned() {
            Some(t) => t,
            None => {
                return Ok(json!({
                    "error": format!("unknown task_id {task_id:?}"),
                }));
            }
        };

        let deadline = Instant::now() + Duration::from_secs_f64(timeout_secs.max(0.05));
        let mut timed_out = false;
        loop {
            if let Some(tok) = cancel {
                if tok.is_set() {
                    return Err(CancelledError("stopped while waiting for task".to_string()));
                }
            }
            let st = task.status.lock().unwrap().clone();
            if st != "running" {
                break;
            }
            if Instant::now() >= deadline {
                timed_out = true;
                break;
            }
            thread::sleep(Duration::from_millis(30));
        }

        let mut snap = task.snapshot(true);
        snap["timed_out"] = Value::Bool(timed_out);
        Ok(snap)
    }

    pub fn list_tasks(&self) -> Value {
        let tasks_map = self.tasks.lock().unwrap();
        let mut list: Vec<Value> = tasks_map.values().map(|t| t.snapshot(false)).collect();
        list.sort_by(|a, b| {
            let sa = a.get("task_id").and_then(|v| v.as_str()).unwrap_or("");
            let sb = b.get("task_id").and_then(|v| v.as_str()).unwrap_or("");
            sa.cmp(sb)
        });
        json!({ "tasks": list })
    }

    pub fn kill_task(&self, task_id: &str) -> Result<Value, String> {
        let task = self
            .tasks
            .lock()
            .unwrap()
            .get(task_id)
            .cloned()
            .ok_or_else(|| format!("unknown task_id {task_id:?}"))?;

        task.kill_requested.store(true, Ordering::SeqCst);
        kill_tree(task.pid);
        *task.status.lock().unwrap() = "killed".to_string();
        if task.finished_at.lock().unwrap().is_none() {
            *task.finished_at.lock().unwrap() = Some(now_epoch());
        }
        Ok(json!({
            "task_id": task.id,
            "status": "killed",
        }))
    }

    pub fn kill_all(&self) {
        self.clear_watches();
        let all: Vec<Arc<ManagedTask>> = self.tasks.lock().unwrap().values().cloned().collect();
        for t in &all {
            let is_running = *t.status.lock().unwrap() == "running";
            if is_running {
                t.kill_requested.store(true, Ordering::SeqCst);
                kill_tree(t.pid);
                *t.status.lock().unwrap() = "killed".to_string();
                if t.finished_at.lock().unwrap().is_none() {
                    *t.finished_at.lock().unwrap() = Some(now_epoch());
                }
            }
        }
    }

    pub fn watch_task(
        &self,
        task_id: Option<&str>,
        prompt: &str,
        delay_seconds: Option<f64>,
        poll_interval: f64,
    ) -> Result<Value, String> {
        let cb = self.on_wakeup.lock().unwrap().clone();
        let watch_id = format!("watch_{}", self.next_watch_id.fetch_add(1, Ordering::SeqCst));
        let cancelled = Arc::new(AtomicBool::new(false));
        let entry = Arc::new(WatchEntry {
            id: watch_id.clone(),
            cancelled: Arc::clone(&cancelled),
        });
        self.watches.lock().unwrap().insert(watch_id.clone(), Arc::clone(&entry));

        if let Some(tid) = task_id.filter(|s| !s.trim().is_empty()) {
            let task = self
                .tasks
                .lock()
                .unwrap()
                .get(tid)
                .cloned()
                .ok_or_else(|| format!("unknown task_id {tid:?}"))?;
            let user_prompt = prompt.to_string();
            let wid = watch_id.clone();
            let tid_owned = tid.to_string();
            let poll_dur = Duration::from_secs_f64(poll_interval.clamp(0.05, 10.0));

            thread::spawn(move || {
                while !cancelled.load(Ordering::SeqCst) {
                    let st = task.status.lock().unwrap().clone();
                    if st != "running" {
                        let code = task.exit_code.lock().unwrap().unwrap_or(-1);
                        let stdout_tail = tail_str(&buf_to_string(&task.stdout), 1200);
                        let stderr_tail = tail_str(&buf_to_string(&task.stderr), 600);
                        let reason = format!("{tid_owned} exited ({code})");
                        let mut full_prompt = format!("[WAKEUP: {reason}]");
                        if !stdout_tail.is_empty() {
                            full_prompt.push_str(&format!("\nSTDOUT:\n{stdout_tail}"));
                        }
                        if !stderr_tail.is_empty() {
                            full_prompt.push_str(&format!("\nSTDERR:\n{stderr_tail}"));
                        }
                        if !user_prompt.trim().is_empty() {
                            full_prompt.push_str(&format!("\n\n{user_prompt}"));
                        }
                        if let Some(ref f) = cb {
                            f(WakeupPayload {
                                watch_id: wid,
                                task_id: Some(tid_owned),
                                reason,
                                prompt: full_prompt,
                            });
                        }
                        return;
                    }
                    thread::sleep(poll_dur);
                }
            });

            return Ok(json!({
                "watch_id": watch_id,
                "task_id": tid,
                "status": "watching",
            }));
        }

        let delay = delay_seconds.ok_or_else(|| {
            "watch_task requires either task_id or delay_seconds".to_string()
        })?;
        if delay <= 0.0 {
            return Err("delay_seconds must be > 0".to_string());
        }
        let wid = watch_id.clone();
        let user_prompt = prompt.to_string();
        thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs_f64(delay);
            while !cancelled.load(Ordering::SeqCst) {
                let now = Instant::now();
                if now >= deadline {
                    let reason = format!("timer elapsed ({}s)", format_timeout_secs(delay));
                    if let Some(ref f) = cb {
                        f(WakeupPayload {
                            watch_id: wid,
                            task_id: None,
                            reason,
                            prompt: user_prompt,
                        });
                    }
                    return;
                }
                let slice = (deadline - now).min(Duration::from_millis(50));
                thread::sleep(slice);
            }
        });

        Ok(json!({
            "watch_id": watch_id,
            "delay_seconds": delay,
            "status": "watching",
        }))
    }

    pub fn unwatch_task(&self, watch_id: Option<&str>) -> Value {
        let mut watches = self.watches.lock().unwrap();
        let mut cancelled_ids = Vec::new();
        if let Some(wid) = watch_id.filter(|s| !s.is_empty() && *s != "*") {
            if let Some(w) = watches.remove(wid) {
                w.cancelled.store(true, Ordering::SeqCst);
                cancelled_ids.push(w.id.clone());
            }
        } else {
            for (_, w) in watches.drain() {
                w.cancelled.store(true, Ordering::SeqCst);
                cancelled_ids.push(w.id.clone());
            }
            cancelled_ids.sort();
        }
        json!({ "cancelled": cancelled_ids })
    }

    pub fn clear_watches(&self) {
        let _ = self.unwatch_task(None);
    }

    pub fn active_watches(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.watches.lock().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    }
}

fn tail_str(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        return trimmed.to_string();
    }
    let skip = count - max_chars;
    let byte_idx = trimmed
        .char_indices()
        .nth(skip)
        .map(|(i, _)| i)
        .unwrap_or(0);
    trimmed[byte_idx..].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn clean_powershell_env_strips_ps7() {
        let mut dirty = HashMap::new();
        dirty.insert("PATH".into(), r"C:\Windows\System32".into());
        dirty.insert(
            "PSModulePath".into(),
            concat!(
                r"C:\Program Files\PowerShell\7\Modules;",
                r"C:\Program Files\WindowsApps\Microsoft.PowerShell_7.7.0.0_x64__8wekyb3d8bbwe\Modules;",
                r"C:\WINDOWS\system32\WindowsPowerShell\v1.0\Modules"
            )
            .into(),
        );
        let cleaned = clean_powershell_env(&dirty);
        assert_eq!(
            cleaned["PSModulePath"],
            r"C:\WINDOWS\system32\WindowsPowerShell\v1.0\Modules"
        );
    }

    #[test]
    fn shell_timeout_and_cancel() {
        let tmp = TempDir::new().unwrap();
        let res = run_shell_command("Start-Sleep -Seconds 5", tmp.path(), None, 0.5).unwrap();
        let v: Value = serde_json::from_str(&res).unwrap();
        assert_eq!(v["exit_code"], -1);
        assert!(v["stderr"].as_str().unwrap().contains("timed out after 0.5 seconds"));

        let tok = CancelToken::new();
        let tok2 = tok.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(500));
            tok2.set();
        });
        let err = run_shell_command("Start-Sleep -Seconds 30", tmp.path(), Some(&tok), 30.0).unwrap_err();
        assert!(err.0.contains("stopped"));
    }

    #[test]
    fn watch_task_and_timer_wakeup() {
        let tmp = TempDir::new().unwrap();
        let wakeups = Arc::new(Mutex::new(Vec::new()));
        let w2 = Arc::clone(&wakeups);
        let tm = TaskManager::new(
            tmp.path(),
            Some(Arc::new(move |payload| {
                w2.lock().unwrap().push(payload);
            })),
        );

        let started = tm.start_task("Write-Output 'build_ok'").unwrap();
        let tid = started["task_id"].as_str().unwrap();
        tm.watch_task(Some(tid), "Continue to M3", None, 0.1).unwrap();

        let t0 = Instant::now();
        while wakeups.lock().unwrap().is_empty() && t0.elapsed() < Duration::from_secs(10) {
            thread::sleep(Duration::from_millis(25));
        }
        {
            let list = wakeups.lock().unwrap();
            assert_eq!(list.len(), 1);
            assert!(list[0].prompt.contains("task_1 exited (0)"));
            assert!(list[0].prompt.contains("build_ok"));
            assert!(list[0].prompt.contains("Continue to M3"));
        }

        // Unwatch cancels timer
        let cw = tm.watch_task(None, "never fire", Some(5.0), 0.2).unwrap();
        let cwid = cw["watch_id"].as_str().unwrap().to_string();
        let ures = tm.unwatch_task(Some(&cwid));
        assert_eq!(ures["cancelled"], json!([cwid]));

        // Timer watch fires
        let _tw = tm.watch_task(None, "timer ping", Some(0.2), 0.1).unwrap();
        let t1 = Instant::now();
        while wakeups.lock().unwrap().len() < 2 && t1.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(25));
        }
        let list = wakeups.lock().unwrap();
        assert_eq!(list.len(), 2);
        assert!(list[1].reason.contains("timer elapsed"));
        assert!(list[1].prompt.contains("timer ping"));
        tm.kill_all();
    }
}
