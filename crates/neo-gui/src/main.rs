#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use clap::Parser;
use neo_core::agent::{Agent, ApprovalAnswer, Approver};
use neo_core::drivers::{get_driver, DriverConfig};
use neo_core::events::{dedupe_status, fanout, CancelledError, Event, SessionLog, Sink};
use neo_core::sessions::{
    build_fallback_summary, max_turn_number, normalize_backend, SessionRecord, SessionStore,
};
use neo_core::settings::{load_settings, neo_home, Settings};
use neo_core::tasks::WakeupPayload;
use neo_core::version::VERSION;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use tauri::{AppHandle, Emitter, State};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Parser, Debug, Clone)]
#[command(name = "neo", about = "Agent Neo Desktop GUI (Tauri v2)")]
struct GuiArgs {
    #[arg(long, short = 'w')]
    workspace: Option<PathBuf>,

    #[arg(long)]
    backend: Option<String>,

    #[arg(long)]
    yolo: bool,

    #[arg(long)]
    thinking: bool,

    #[arg(long)]
    subagents: bool,

    #[arg(long)]
    browser_mode: Option<String>,

    #[arg(long)]
    cdp_port: Option<u16>,

    #[arg(long)]
    custom_url: Option<String>,

    #[arg(long)]
    fresh: bool,

    #[arg(long)]
    resume: Option<String>,

    #[arg(long)]
    enable_whatsapp: bool,

    /// Optional script path (either `--fake-backend` or `--fake-backend path/to/script.json`)
    #[arg(long, num_args = 0..=1, default_missing_value = "")]
    fake_backend: Option<String>,

    #[arg(long)]
    fake_script: Option<PathBuf>,
}

const GUI_BACKENDS: &[&str] = &["copilot", "gemini", "deepseek", "desktop", "auto", "custom"];
const BROWSER_MODES: &[&str] = &["offscreen", "visible", "headless"];

struct PendingApproval {
    kind: String,
    pair: Arc<(Mutex<Option<ApprovalAnswer>>, Condvar)>,
}

enum WorkerJob {
    Turn(String),
    AgentTurn(String, String),
    SwitchBackend(String, bool, Option<String>),
    SwitchAccount,
    NewChat,
    Fresh,
    Resume(SessionRecord, bool),
    Shutdown,
}

type EventEmitter = Arc<dyn Fn(&Value) + Send + Sync>;

struct InnerState {
    workspace: PathBuf,
    settings: Settings,
    settings_error: String,
    settings_warnings: Vec<String>,
    cli_overrides: Map<String, Value>,
    show_splash: bool,
    busy: String,
    running: bool,
    force_fresh_next: bool,
    fake_backend: bool,
    fake_script: Option<PathBuf>,
    whatsapp_enabled: bool,
    active_session_id: String,
    log: Arc<SessionLog>,
    agent: Option<Arc<Agent>>,
    pending: HashMap<String, Arc<PendingApproval>>,
    test_opened: Vec<Value>,
}

pub struct GuiSession {
    home: PathBuf,
    store: Arc<SessionStore>,
    emitter: Mutex<EventEmitter>,
    jobs_tx: Mutex<Option<Sender<WorkerJob>>>,
    worker_handle: Mutex<Option<JoinHandle<()>>>,
    inner: Mutex<InnerState>,
    shutting_down: AtomicBool,
}

fn trace_line(line: &str) {
    if let Ok(path) = std::env::var("NEO_GUI_TRACE") {
        let p = path.trim();
        if !p.is_empty() {
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
                let _ = writeln!(f, "{line}");
            }
        }
    }
}

fn format_record_ms(rec: &SessionRecord) -> Value {
    let mut v = rec.to_json();
    if let Some(obj) = v.as_object_mut() {
        let ts = if rec.updated_at > 0.0 && rec.updated_at < 1e11 {
            rec.updated_at * 1000.0
        } else {
            rec.updated_at
        };
        obj.insert("updated_at".into(), json!(ts));
        let cts = if rec.created_at > 0.0 && rec.created_at < 1e11 {
            rec.created_at * 1000.0
        } else {
            rec.created_at
        };
        obj.insert("created_at".into(), json!(cts));
    }
    v
}

impl GuiSession {
    pub fn new(
        workspace: PathBuf,
        cli_overrides: Map<String, Value>,
        fake_script: Option<PathBuf>,
        fake_backend: bool,
        force_fresh: bool,
        whatsapp_enabled: bool,
        emitter: EventEmitter,
    ) -> Arc<Self> {
        let home = neo_home();
        fs::create_dir_all(&home).ok();
        let ws = fs::canonicalize(&workspace).unwrap_or(workspace);
        let store = Arc::new(SessionStore::new(&home));
        let sid = store.make_session_id();
        let log = Arc::new(SessionLog::new(&home, Some(&sid)));

        let (settings, warnings, err_msg) = match load_settings(&ws, &cli_overrides, Some(&home)) {
            Ok((s, w)) => (s, w, String::new()),
            Err(e) => (Settings::default(), Vec::new(), e.0),
        };

        let sess = Arc::new(Self {
            home,
            store,
            emitter: Mutex::new(emitter),
            jobs_tx: Mutex::new(None),
            worker_handle: Mutex::new(None),
            shutting_down: AtomicBool::new(false),
            inner: Mutex::new(InnerState {
                workspace: ws,
                settings,
                settings_error: err_msg,
                settings_warnings: warnings,
                cli_overrides,
                show_splash: true,
                busy: String::new(),
                running: false,
                force_fresh_next: force_fresh,
                fake_backend,
                fake_script,
                whatsapp_enabled,
                active_session_id: sid,
                log,
                agent: None,
                pending: HashMap::new(),
                test_opened: Vec::new(),
            }),
        });

        Self::start_worker(&sess);
        sess
    }

    pub fn set_emitter(&self, emitter: EventEmitter) {
        *self.emitter.lock().unwrap() = emitter;
    }

    fn emit_json(&self, val: Value) {
        let em = self.emitter.lock().unwrap().clone();
        em(&val);
    }

    fn emit_state(&self) {
        let mut st = self.state_json();
        if let Some(obj) = st.as_object_mut() {
            obj.insert("type".into(), json!("gui_state"));
        }
        self.emit_json(st);
    }

    fn emit_notice(&self, text: &str, level: &str) {
        self.emit_json(json!({
            "type": "notice",
            "text": text,
            "level": level,
        }));
    }

    pub fn state_json(&self) -> Value {
        let g = self.inner.lock().unwrap();
        let mut latest_map = Map::new();
        for (b, rec) in self.store.latest_by_backend() {
            latest_map.insert(b, format_record_ms(&rec));
        }

        let yolo = g
            .agent
            .as_ref()
            .map(|a| a.auto_approve.load(Ordering::SeqCst))
            .unwrap_or(g.settings.auto_approve);
        let show_thinking = g
            .agent
            .as_ref()
            .map(|a| a.show_thinking.load(Ordering::SeqCst))
            .unwrap_or(g.settings.show_thinking);

        json!({
            "version": VERSION,
            "backends": GUI_BACKENDS,
            "backend": g.settings.backend,
            "browser_modes": BROWSER_MODES,
            "browser_mode": g.settings.browser_mode,
            "workspace": g.workspace.to_string_lossy().to_string(),
            "show_thinking": show_thinking,
            "yolo": yolo,
            "enable_subagents": g.settings.enable_subagents,
            "settings_error": g.settings_error,
            "settings_warnings": g.settings_warnings,
            "show_splash": g.show_splash,
            "busy": g.busy,
            "running": g.running,
            "fake": g.fake_backend,
            "active_session_id": g.active_session_id,
            "latest_by_backend": Value::Object(latest_map),
        })
    }

    fn build_agent(sess: &Arc<Self>, force_fresh: bool) -> Result<Arc<Agent>, String> {
        let (ws, settings, fake_backend, fake_script, whatsapp_enabled) = {
            let g = sess.inner.lock().unwrap();
            (
                g.workspace.clone(),
                g.settings.clone(),
                g.fake_backend,
                g.fake_script.clone(),
                g.whatsapp_enabled,
            )
        };

        let s_for_notify = Arc::clone(sess);
        let cfg = DriverConfig {
            force_fresh,
            url_override: None,
            fake_backend,
            fake_script,
            whatsapp_enabled,
            notify: Some(Arc::new(move |msg: &str| {
                s_for_notify.emit_json(json!({ "type": "status", "text": msg }));
            })),
        };
        let drv = get_driver(&settings, cfg).map_err(|e| e.to_string())?;

        let s_ev = Arc::clone(sess);
        let sink: Sink = fanout(vec![
            dedupe_status(Arc::new(move |ev: &Event| {
                let g = s_ev.inner.lock().unwrap();
                g.log.write(ev);
                drop(g);
                s_ev.emit_json(Value::Object(ev.clone()));
            })),
        ]);

        let s_appr = Arc::clone(sess);
        let approver: Approver = Arc::new(move |req: &Value| {
            let id = req
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("appr")
                .to_string();
            let kind = req
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("tool")
                .to_string();
            let pending = Arc::new(PendingApproval {
                kind,
                pair: Arc::new((Mutex::new(None), Condvar::new())),
            });
            {
                let mut g = s_appr.inner.lock().unwrap();
                g.pending.insert(id.clone(), Arc::clone(&pending));
            }

            let (lock, cv) = &*pending.pair;
            let mut ans_guard = lock.lock().unwrap();
            while ans_guard.is_none() {
                if s_appr.shutting_down.load(Ordering::SeqCst) {
                    return Err(CancelledError("window closed".into()));
                }
                if let Some(ref ag) = s_appr.inner.lock().unwrap().agent {
                    if ag.cancel.is_set() {
                        return Err(CancelledError("cancelled at approval".into()));
                    }
                }
                let (next, _) = cv.wait_timeout(ans_guard, std::time::Duration::from_millis(200)).unwrap();
                ans_guard = next;
            }
            let answer = ans_guard.take().unwrap();
            let _ = s_appr.inner.lock().unwrap().pending.remove(&id);
            Ok(answer)
        });

        let s_wake = Arc::clone(sess);
        let on_wakeup = Arc::new(move |payload: WakeupPayload| {
            s_wake.on_wakeup(payload);
        });

        Ok(Arc::new(Agent::new(
            drv,
            &ws,
            settings,
            sink,
            approver,
            None,
            None,
            Some(on_wakeup),
        )))
    }

    fn ensure_agent(sess: &Arc<Self>) -> Result<Arc<Agent>, String> {
        {
            let g = sess.inner.lock().unwrap();
            if let Some(ref ag) = g.agent {
                return Ok(Arc::clone(ag));
            }
        }
        let fresh = sess.inner.lock().unwrap().force_fresh_next;
        let ag = Self::build_agent(sess, fresh)?;
        let mut g = sess.inner.lock().unwrap();
        g.force_fresh_next = false;
        g.agent = Some(Arc::clone(&ag));
        Ok(ag)
    }

    fn on_wakeup(&self, payload: WakeupPayload) {
        if self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        self.emit_notice(&format!("Watch triggered: {}", payload.reason), "info");
        let mut g = self.inner.lock().unwrap();
        if !g.running {
            g.running = true;
            drop(g);
            self.emit_state();
            self.enqueue(WorkerJob::Turn(payload.prompt));
        } else if let Some(ref ag) = g.agent {
            ag.steer(&payload.prompt);
        }
    }

    fn enqueue(&self, job: WorkerJob) {
        if let Some(ref tx) = *self.jobs_tx.lock().unwrap() {
            let _ = tx.send(job);
        }
    }

    fn start_worker(sess: &Arc<Self>) {
        let (tx, rx) = mpsc::channel::<WorkerJob>();
        *sess.jobs_tx.lock().unwrap() = Some(tx);
        let s = Arc::clone(sess);
        let handle = thread::spawn(move || {
            while let Ok(job) = rx.recv() {
                match job {
                    WorkerJob::Shutdown => break,
                    WorkerJob::Turn(text) => Self::exec_turn(&s, &text, None),
                    WorkerJob::AgentTurn(agent_name, text) => {
                        Self::exec_turn(&s, &text, Some(&agent_name))
                    }
                    WorkerJob::SwitchBackend(backend, force_fresh, custom_url) => {
                        Self::exec_switch_backend(&s, &backend, force_fresh, custom_url);
                    }
                    WorkerJob::SwitchAccount => Self::exec_switch_account(&s),
                    WorkerJob::NewChat => Self::exec_new_chat(&s),
                    WorkerJob::Fresh => Self::exec_fresh(&s),
                    WorkerJob::Resume(rec, open_remote) => {
                        Self::exec_resume(&s, rec, open_remote);
                    }
                }
            }
            if let Some(ag) = s.inner.lock().unwrap().agent.take() {
                ag.close();
            }
        });
        *sess.worker_handle.lock().unwrap() = Some(handle);
    }

    fn exec_turn(sess: &Arc<Self>, text: &str, persona: Option<&str>) {
        let ag = match Self::ensure_agent(sess) {
            Ok(a) => a,
            Err(e) => {
                sess.emit_json(json!({ "type": "error", "fatal": true, "message": e }));
                let mut g = sess.inner.lock().unwrap();
                g.running = false;
                g.busy.clear();
                drop(g);
                sess.emit_state();
                return;
            }
        };

        let (sid, backend, ws) = {
            let g = sess.inner.lock().unwrap();
            (
                g.active_session_id.clone(),
                g.settings.backend.clone(),
                g.workspace.to_string_lossy().to_string(),
            )
        };
        let chat_url = ag.current_chat_url();
        let next_turn = ag.current_turn().unwrap_or(0) + 1;
        sess.store.record_turn_start(
            &sid,
            &backend,
            &ws,
            text,
            next_turn,
            if chat_url.is_empty() { None } else { Some(&chat_url) },
        );

        let outcome = if let Some(p) = persona {
            ag.run_agent_turn(p, text)
        } else {
            ag.run_turn(text)
        };

        let post_url = ag.current_chat_url();
        sess.store.record_turn_end(
            &sid,
            &outcome,
            ag.current_turn(),
            if post_url.is_empty() { None } else { Some(&post_url) },
        );

        {
            let mut g = sess.inner.lock().unwrap();
            g.running = false;
            g.busy.clear();
        }
        sess.emit_state();
    }

    fn exec_switch_backend(
        sess: &Arc<Self>,
        backend: &str,
        force_fresh: bool,
        custom_url: Option<String>,
    ) {
        if let Some(ag) = sess.inner.lock().unwrap().agent.take() {
            ag.close();
        }
        {
            let mut g = sess.inner.lock().unwrap();
            g.settings.backend = normalize_backend(backend);
            if let Some(cu) = custom_url {
                g.settings.custom_url = cu;
            }
            let new_sid = sess.store.make_session_id();
            g.active_session_id = new_sid.clone();
            g.log = Arc::new(SessionLog::new(&sess.home, Some(&new_sid)));
            g.force_fresh_next = force_fresh;
            g.busy.clear();
        }
        sess.emit_json(json!({ "type": "gui_session_loaded", "events": [] }));
        sess.emit_state();
    }

    fn exec_switch_account(sess: &Arc<Self>) {
        if let Ok(ag) = Self::ensure_agent(sess) {
            if let Err(e) = ag.switch_account() {
                sess.emit_notice(&format!("Switch account failed: {e}"), "error");
            } else {
                sess.emit_notice("Account switched.", "info");
            }
        }
        sess.inner.lock().unwrap().busy.clear();
        sess.emit_state();
    }

    fn exec_new_chat(sess: &Arc<Self>) {
        let maybe_ag = sess.inner.lock().unwrap().agent.clone();
        if let Some(ag) = maybe_ag {
            let _ = ag.reset_session();
        }
        {
            let mut g = sess.inner.lock().unwrap();
            let new_sid = sess.store.make_session_id();
            g.active_session_id = new_sid.clone();
            g.log = Arc::new(SessionLog::new(&sess.home, Some(&new_sid)));
            g.busy.clear();
        }
        sess.emit_json(json!({ "type": "gui_session_loaded", "events": [] }));
        sess.emit_state();
    }

    fn exec_fresh(sess: &Arc<Self>) {
        if let Some(ag) = sess.inner.lock().unwrap().agent.take() {
            ag.close();
        }
        {
            let mut g = sess.inner.lock().unwrap();
            let new_sid = sess.store.make_session_id();
            g.active_session_id = new_sid.clone();
            g.log = Arc::new(SessionLog::new(&sess.home, Some(&new_sid)));
            g.force_fresh_next = true;
            g.busy.clear();
        }
        sess.emit_json(json!({ "type": "gui_session_loaded", "events": [] }));
        sess.emit_state();
    }

    fn exec_resume(sess: &Arc<Self>, rec: SessionRecord, open_remote: bool) {
        if let Some(ag) = sess.inner.lock().unwrap().agent.take() {
            ag.close();
        }

        let target_ws = if !rec.workspace.is_empty() && Path::new(&rec.workspace).is_dir() {
            Some(PathBuf::from(&rec.workspace))
        } else {
            None
        };

        {
            let mut g = sess.inner.lock().unwrap();
            if let Some(ws) = target_ws {
                g.workspace = ws.clone();
                if let Ok((s, w)) = load_settings(&ws, &g.cli_overrides, Some(&sess.home)) {
                    g.settings = s;
                    g.settings_warnings = w;
                    g.settings_error.clear();
                }
            }
            if !rec.backend.is_empty() && rec.backend != "unknown" {
                g.settings.backend = normalize_backend(&rec.backend);
            }
            g.active_session_id = rec.id.clone();
            g.log = Arc::new(SessionLog::new(&sess.home, Some(&rec.id)));
            g.show_splash = false;
        }

        let events = sess.store.load_events(&rec.id);
        let last_turn = rec.last_turn.max(max_turn_number(&events));
        let fallback = build_fallback_summary(&events);

        if let Ok(ag) = Self::ensure_agent(sess) {
            let remote_ok =
                open_remote && !rec.chat_url.is_empty() && ag.open_chat_url(&rec.chat_url);
            ag.restore_session(last_turn, remote_ok, &fallback);
        }

        let json_events: Vec<Value> = events.into_iter().map(Value::Object).collect();
        sess.emit_json(json!({ "type": "gui_session_loaded", "events": json_events }));
        sess.inner.lock().unwrap().busy.clear();
        sess.emit_state();
    }

    pub fn send(&self, text: &str) -> Result<Value, String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(json!({ "ok": true }));
        }
        if trimmed.starts_with('/') {
            return self.slash(trimmed);
        }
        let mut g = self.inner.lock().unwrap();
        if g.running {
            return Err("a turn is already running; use steer or Stop".to_string());
        }
        g.running = true;
        g.show_splash = false;
        drop(g);
        self.emit_state();
        self.enqueue(WorkerJob::Turn(trimmed.to_string()));
        Ok(json!({ "ok": true }))
    }

    pub fn steer(&self, text: &str) -> Result<Value, String> {
        let g = self.inner.lock().unwrap();
        if let Some(ref ag) = g.agent {
            ag.steer(text);
        }
        Ok(json!({ "ok": true }))
    }

    pub fn cancel(&self) -> Result<Value, String> {
        let g = self.inner.lock().unwrap();
        if let Some(ref ag) = g.agent {
            ag.cancel.set();
        }
        for (_, p) in &g.pending {
            let (_, cv) = &*p.pair;
            cv.notify_all();
        }
        Ok(json!({ "ok": true }))
    }

    pub fn approve(&self, id: &str, answer: &Value) -> bool {
        let pending = self.inner.lock().unwrap().pending.get(id).cloned();
        let Some(p) = pending else {
            return false;
        };
        let converted = match answer {
            Value::Bool(b) => ApprovalAnswer::Bool(*b),
            Value::Number(n) => {
                let i = n.as_i64().unwrap_or(0);
                if p.kind == "question" {
                    ApprovalAnswer::Text(i.to_string())
                } else {
                    ApprovalAnswer::Steps(i)
                }
            }
            Value::String(s) => ApprovalAnswer::Text(s.clone()),
            _ => ApprovalAnswer::Bool(false),
        };
        let (lock, cv) = &*p.pair;
        *lock.lock().unwrap() = Some(converted);
        cv.notify_all();
        true
    }

    pub fn slash(&self, cmd_line: &str) -> Result<Value, String> {
        let parts: Vec<&str> = cmd_line.trim().splitn(2, char::is_whitespace).collect();
        let cmd = parts[0].to_lowercase();
        let arg = parts.get(1).map(|s| s.trim()).unwrap_or("");

        match cmd.as_str() {
            "/help" => {
                self.emit_notice(
                    "Commands: /new /fresh /compact /yolo /thinking /workspace /skills /agents /agent /tasks /watch /unwatch /switch-account /backend /sessions /resume",
                    "info",
                );
                Ok(json!({ "ok": true }))
            }
            "/new" => {
                self.new_chat();
                Ok(json!({ "ok": true }))
            }
            "/fresh" => {
                self.fresh();
                Ok(json!({ "ok": true }))
            }
            "/yolo" => {
                let next = {
                    let mut g = self.inner.lock().unwrap();
                    let cur = g
                        .agent
                        .as_ref()
                        .map(|a| a.auto_approve.load(Ordering::SeqCst))
                        .unwrap_or(g.settings.auto_approve);
                    let nxt = !cur;
                    g.settings.auto_approve = nxt;
                    if let Some(ref ag) = g.agent {
                        ag.auto_approve.store(nxt, Ordering::SeqCst);
                    }
                    nxt
                };
                self.emit_notice(&format!("auto_approve = {next}"), "info");
                self.emit_state();
                Ok(json!({ "ok": true }))
            }
            "/thinking" => {
                let next = {
                    let mut g = self.inner.lock().unwrap();
                    let cur = g
                        .agent
                        .as_ref()
                        .map(|a| a.show_thinking.load(Ordering::SeqCst))
                        .unwrap_or(g.settings.show_thinking);
                    let nxt = !cur;
                    g.settings.show_thinking = nxt;
                    if let Some(ref ag) = g.agent {
                        ag.show_thinking.store(nxt, Ordering::SeqCst);
                    }
                    nxt
                };
                self.emit_notice(&format!("show_thinking = {next}"), "info");
                self.emit_state();
                Ok(json!({ "ok": true }))
            }
            "/switch-account" => {
                self.switch_account();
                Ok(json!({ "ok": true }))
            }
            "/tasks" => {
                let g = self.inner.lock().unwrap();
                if let Some(ref ag) = g.agent {
                    let list = ag.task_manager.list_tasks();
                    let watches = ag.task_manager.active_watches();
                    self.emit_notice(
                        &format!("Tasks: {list} | Watches: {watches:?}"),
                        "info",
                    );
                } else {
                    self.emit_notice("No active session yet.", "info");
                }
                Ok(json!({ "ok": true }))
            }
            "/watch" => {
                let args_vec: Vec<&str> = arg.splitn(2, char::is_whitespace).collect();
                if args_vec.len() < 2 {
                    return Ok(json!({ "ok": false, "error": "Usage: /watch <task_id|5s|2m> <prompt>" }));
                }
                let target = args_vec[0].trim();
                let w_prompt = args_vec[1].trim();
                let g = self.inner.lock().unwrap();
                let Some(ref ag) = g.agent else {
                    return Ok(json!({ "ok": false, "error": "Start a session first." }));
                };
                let res = if let Some(secs) = parse_duration_shorthand(target) {
                    ag.task_manager.watch_task(None, w_prompt, Some(secs), 2.0)
                } else {
                    ag.task_manager.watch_task(Some(target), w_prompt, None, 2.0)
                };
                match res {
                    Ok(v) => {
                        self.emit_notice(&format!("Watching: {v}"), "info");
                        Ok(json!({ "ok": true, "watch": v }))
                    }
                    Err(e) => Ok(json!({ "ok": false, "error": e })),
                }
            }
            "/unwatch" => {
                let g = self.inner.lock().unwrap();
                if let Some(ref ag) = g.agent {
                    let res = ag
                        .task_manager
                        .unwatch_task(if arg.is_empty() { None } else { Some(arg) });
                    self.emit_notice(&format!("Unwatched: {res}"), "info");
                }
                Ok(json!({ "ok": true }))
            }
            "/agents" => {
                let g = self.inner.lock().unwrap();
                let agents = neo_core::discovery::discover_agents(&g.workspace, &g.settings.backend, Some(&self.home));
                let names: Vec<String> = agents.keys().cloned().collect();
                drop(g);
                self.emit_notice(&format!("Agents ({}): {}", names.len(), names.join(", ")), "info");
                Ok(json!({ "ok": true, "agents": names }))
            }
            "/agent" => {
                let args_vec: Vec<&str> = arg.splitn(2, char::is_whitespace).collect();
                if args_vec.len() < 2 || args_vec[0].is_empty() || args_vec[1].trim().is_empty() {
                    return Ok(json!({ "ok": false, "error": "Usage: /agent <name> <prompt>" }));
                }
                let aname = args_vec[0].trim();
                let task_text = args_vec[1].trim();
                let resolved_exists = {
                    let g = self.inner.lock().unwrap();
                    if let Some(ref ag) = g.agent {
                        ag.resolve_agent(aname).is_some()
                    } else {
                        let discovered = neo_core::discovery::discover_agents(&g.workspace, &g.settings.backend, Some(&self.home));
                        discovered.contains_key(aname)
                    }
                };
                if !resolved_exists {
                    self.emit_notice(&format!("Unknown agent: {aname}"), "error");
                    return Ok(json!({ "ok": false, "error": format!("Unknown agent {aname:?}") }));
                }
                {
                    let mut g = self.inner.lock().unwrap();
                    g.running = true;
                    g.show_splash = false;
                }
                self.emit_state();
                self.enqueue(WorkerJob::AgentTurn(aname.to_string(), task_text.to_string()));
                Ok(json!({ "ok": true }))
            }
            "/workspace" => {
                if arg.is_empty() {
                    let ws = self.inner.lock().unwrap().workspace.to_string_lossy().to_string();
                    self.emit_notice(&format!("Workspace: {ws}"), "info");
                    Ok(json!({ "ok": true }))
                } else {
                    self.set_workspace(arg)
                }
            }
            _ => {
                self.emit_notice(&format!("Unknown command: {cmd}"), "warn");
                Ok(json!({ "ok": false, "error": format!("Unknown command: {cmd}") }))
            }
        }
    }

    pub fn new_chat(&self) {
        self.inner.lock().unwrap().busy = "starting new chat".to_string();
        self.emit_state();
        self.enqueue(WorkerJob::NewChat);
    }

    pub fn fresh(&self) {
        self.inner.lock().unwrap().busy = "restarting browser".to_string();
        self.emit_state();
        self.enqueue(WorkerJob::Fresh);
    }

    pub fn switch_account(&self) {
        self.inner.lock().unwrap().busy = "switching account".to_string();
        self.emit_state();
        self.enqueue(WorkerJob::SwitchAccount);
    }

    pub fn set_workspace(&self, path_str: &str) -> Result<Value, String> {
        let p = PathBuf::from(path_str.trim());
        if !p.is_dir() {
            return Err(format!("Not a directory: {path_str}"));
        }
        let canon = fs::canonicalize(&p).unwrap_or(p);
        let (ws_warnings, ws_err) = {
            let mut g = self.inner.lock().unwrap();
            let preserved_yolo = g
                .agent
                .as_ref()
                .map(|a| a.auto_approve.load(Ordering::SeqCst))
                .unwrap_or(g.settings.auto_approve);
            g.workspace = canon.clone();
            let mut err = String::new();
            let mut warns = Vec::new();
            match load_settings(&canon, &g.cli_overrides, Some(&self.home)) {
                Ok((mut s, w)) => {
                    // Switching workspace preserves active runtime YOLO instead of silently enabling workspace auto_approve
                    s.auto_approve = preserved_yolo;
                    g.settings = s;
                    g.settings_warnings = w.clone();
                    warns = w;
                }
                Err(e) => {
                    err = e.0;
                }
            }
            g.settings_error = err.clone();
            if let Some(ref ag) = g.agent {
                ag.set_workspace(&canon);
            }
            (warns, err)
        };
        for w in ws_warnings {
            self.emit_notice(&w, "warn");
        }
        if !ws_err.is_empty() {
            self.emit_notice(&ws_err, "error");
        }
        self.emit_state();
        Ok(json!({ "ok": true }))
    }

    pub fn set_backend(&self, backend: &str) -> Result<Value, String> {
        let b = normalize_backend(backend);
        if b == "unknown" {
            return Err("invalid backend".into());
        }
        self.inner.lock().unwrap().busy = format!("switching to {b}");
        self.emit_state();
        self.enqueue(WorkerJob::SwitchBackend(b, false, None));
        Ok(json!({ "ok": true }))
    }

    pub fn enter_engine(&self, backend: &str, mode: &str) -> Result<Value, String> {
        let b = normalize_backend(backend);
        if b == "unknown" {
            return Err("invalid backend".into());
        }
        if mode == "resume_last" {
            if let Some(rec) = self.store.latest_for_backend(&b) {
                return self.resume_session(&rec.id);
            }
        }
        {
            let mut g = self.inner.lock().unwrap();
            g.show_splash = false;
            g.busy = format!("starting {b}");
        }
        self.emit_state();
        self.enqueue(WorkerJob::SwitchBackend(b, false, None));
        Ok(json!({ "ok": true }))
    }

    pub fn resume_session(&self, sid: &str) -> Result<Value, String> {
        let rec = self
            .store
            .get_session(sid)
            .ok_or_else(|| format!("Session {sid:?} not found"))?;
        self.inner.lock().unwrap().busy = "resuming session".to_string();
        self.emit_state();
        self.enqueue(WorkerJob::Resume(rec, true));
        Ok(json!({ "ok": true }))
    }

    pub fn return_to_splash(&self) -> Result<Value, String> {
        let mut g = self.inner.lock().unwrap();
        if g.running {
            return Err("cannot return to home while a turn is running".into());
        }
        g.show_splash = true;
        drop(g);
        self.emit_state();
        Ok(json!({ "ok": true }))
    }

    pub fn set_option(&self, body: &Value) -> Result<Value, String> {
        let mut g = self.inner.lock().unwrap();
        if let Some(b) = body.get("show_thinking").and_then(|v| v.as_bool()) {
            g.settings.show_thinking = b;
            if let Some(ref ag) = g.agent {
                ag.show_thinking.store(b, Ordering::SeqCst);
            }
        }
        if let Some(y) = body.get("yolo").and_then(|v| v.as_bool()) {
            g.settings.auto_approve = y;
            if let Some(ref ag) = g.agent {
                ag.auto_approve.store(y, Ordering::SeqCst);
            }
        }
        if let Some(bm) = body.get("browser_mode").and_then(|v| v.as_str()) {
            if BROWSER_MODES.contains(&bm) {
                g.settings.browser_mode = bm.to_string();
            }
        }
        drop(g);
        self.emit_state();
        Ok(json!({ "ok": true }))
    }

    pub fn reload_settings(&self) -> Result<Value, String> {
        let (ws, ov) = {
            let g = self.inner.lock().unwrap();
            (g.workspace.clone(), g.cli_overrides.clone())
        };
        match load_settings(&ws, &ov, Some(&self.home)) {
            Ok((s, w)) => {
                let mut g = self.inner.lock().unwrap();
                g.settings = s.clone();
                g.settings_warnings = w.clone();
                g.settings_error.clear();
                if let Some(ref ag) = g.agent {
                    ag.show_thinking.store(s.show_thinking, Ordering::SeqCst);
                    ag.auto_approve.store(s.auto_approve, Ordering::SeqCst);
                    ag.reload_capabilities();
                }
                drop(g);
                for warn in w {
                    self.emit_notice(&warn, "warn");
                }
                self.emit_notice("Settings reloaded.", "info");
                self.emit_state();
                Ok(json!({ "ok": true }))
            }
            Err(e) => {
                let mut g = self.inner.lock().unwrap();
                g.settings_error = e.0.clone();
                drop(g);
                self.emit_state();
                Err(e.0)
            }
        }
    }

    pub fn open_external(
        &self,
        target: &str,
        kind: &str,
        reveal: bool,
        confirmed: bool,
    ) -> Result<Value, String> {
        let trimmed = target.trim();
        let no_open = std::env::var("NEO_TEST_NO_OPEN").as_deref() == Ok("1");

        if kind == "url" {
            let parsed = url::Url::parse(trimmed).map_err(|e| format!("invalid URL: {e}"))?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(format!("refusing URL scheme: {}", parsed.scheme()));
            }
            if no_open {
                self.inner
                    .lock()
                    .unwrap()
                    .test_opened
                    .push(json!({ "kind": "url", "target": trimmed }));
                return Ok(json!({ "ok": true }));
            }
            spawn_shell_open(trimmed, false)?;
            return Ok(json!({ "ok": true }));
        }

        let ws = self.inner.lock().unwrap().workspace.clone();
        let ws_canon = fs::canonicalize(&ws).unwrap_or_else(|_| ws.clone());
        let cand = Path::new(trimmed);
        let full = if cand.is_absolute() {
            cand.to_path_buf()
        } else {
            ws_canon.join(cand)
        };
        let resolved = fs::canonicalize(&full).unwrap_or_else(|_| lexical_abs(&full));

        if !resolved.starts_with(&ws_canon) {
            return Err(format!(
                "refusing to open path outside the workspace: {}",
                resolved.display()
            ));
        }

        let ext = resolved
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_lowercase())
            .unwrap_or_default();
        let is_dangerous = matches!(
            ext.as_str(),
            "exe" | "bat" | "cmd" | "ps1" | "vbs" | "msi" | "chm" | "scr" | "com" | "hta" | "js"
        );
        if is_dangerous && !confirmed {
            return Ok(json!({
                "confirm": true,
                "path": resolved.to_string_lossy().to_string(),
                "reveal": reveal,
                "message": format!("Open potentially executable file {}?", resolved.display()),
            }));
        }

        if no_open {
            self.inner.lock().unwrap().test_opened.push(json!({
                "kind": "file",
                "target": resolved.to_string_lossy().to_string(),
                "reveal": reveal,
            }));
            return Ok(json!({ "ok": true }));
        }
        spawn_shell_open(&resolved.to_string_lossy(), reveal)?;
        Ok(json!({ "ok": true }))
    }

    pub fn shutdown(&self) {
        if self.shutting_down.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Some(ref ag) = self.inner.lock().unwrap().agent {
            ag.cancel.set();
        }
        for (_, p) in &self.inner.lock().unwrap().pending {
            let (_, cv) = &*p.pair;
            cv.notify_all();
        }
        self.enqueue(WorkerJob::Shutdown);
        if let Some(h) = self.worker_handle.lock().unwrap().take() {
            let _ = h.join();
        }
        trace_line("shutdown complete (worker alive: false)");
    }
}

fn parse_duration_shorthand(s: &str) -> Option<f64> {
    let low = s.trim().to_lowercase();
    if let Some(num) = low.strip_suffix('s') {
        return num.parse::<f64>().ok().filter(|&n| n > 0.0);
    }
    if let Some(num) = low.strip_suffix('m') {
        return num.parse::<f64>().ok().map(|n| n * 60.0).filter(|&n| n > 0.0);
    }
    if let Some(num) = low.strip_suffix('h') {
        return num.parse::<f64>().ok().map(|n| n * 3600.0).filter(|&n| n > 0.0);
    }
    None
}

fn lexical_abs(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::Prefix(x) => out.push(x.as_os_str()),
            Component::RootDir => out.push(c.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

fn spawn_shell_open(target: &str, reveal: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        if reveal {
            let mut c = Command::new("explorer.exe");
            c.arg(format!("/select,{target}"));
            c.creation_flags(CREATE_NO_WINDOW);
            c.spawn().map_err(|e| e.to_string())?;
        } else {
            let mut c = Command::new("cmd.exe");
            c.args(["/C", "start", "", target]);
            c.creation_flags(CREATE_NO_WINDOW);
            c.spawn().map_err(|e| e.to_string())?;
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (target, reveal);
        Ok(())
    }
}

// ------------------------------------------------------------------ Tauri v2 Commands

#[tauri::command]
fn get_state(state: State<'_, Arc<GuiSession>>, _body: Option<Value>) -> Value {
    state.state_json()
}

#[tauri::command]
fn send(state: State<'_, Arc<GuiSession>>, body: Value) -> Result<Value, String> {
    let text = body.get("text").and_then(|v| v.as_str()).unwrap_or("");
    state.send(text)
}

#[tauri::command]
fn steer(state: State<'_, Arc<GuiSession>>, body: Value) -> Result<Value, String> {
    let text = body.get("text").and_then(|v| v.as_str()).unwrap_or("");
    state.steer(text)
}

#[tauri::command]
fn browse_workspace(state: State<'_, Arc<GuiSession>>, _body: Option<Value>) -> Result<Value, String> {
    let cur = state.inner.lock().unwrap().workspace.clone();
    let picked = rfd::FileDialog::new().set_directory(&cur).pick_folder();
    if let Some(dir) = picked {
        state.set_workspace(&dir.to_string_lossy())?;
    }
    Ok(json!({ "ok": true }))
}

#[tauri::command]
fn cancel(state: State<'_, Arc<GuiSession>>, _body: Option<Value>) -> Result<Value, String> {
    state.cancel()
}

#[tauri::command]
fn approve(state: State<'_, Arc<GuiSession>>, body: Value) -> Result<Value, String> {
    let id = body.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let answer = body.get("answer").cloned().unwrap_or(Value::Bool(false));
    Ok(json!({ "ok": state.approve(id, &answer) }))
}

#[tauri::command]
fn new_chat(state: State<'_, Arc<GuiSession>>, _body: Option<Value>) -> Result<Value, String> {
    state.new_chat();
    Ok(json!({ "ok": true }))
}

#[tauri::command]
fn fresh(state: State<'_, Arc<GuiSession>>, _body: Option<Value>) -> Result<Value, String> {
    state.fresh();
    Ok(json!({ "ok": true }))
}

#[tauri::command]
fn switch_account(state: State<'_, Arc<GuiSession>>, _body: Option<Value>) -> Result<Value, String> {
    state.switch_account();
    Ok(json!({ "ok": true }))
}

#[tauri::command]
fn set_workspace(state: State<'_, Arc<GuiSession>>, body: Value) -> Result<Value, String> {
    let p = body.get("path").and_then(|v| v.as_str()).unwrap_or("");
    state.set_workspace(p)
}

#[tauri::command]
fn set_backend(state: State<'_, Arc<GuiSession>>, body: Value) -> Result<Value, String> {
    let b = body.get("backend").and_then(|v| v.as_str()).unwrap_or("");
    state.set_backend(b)
}

#[tauri::command]
fn set_option(state: State<'_, Arc<GuiSession>>, body: Value) -> Result<Value, String> {
    state.set_option(&body)
}

#[tauri::command]
fn open_external(state: State<'_, Arc<GuiSession>>, body: Value) -> Result<Value, String> {
    let target = body.get("target").and_then(|v| v.as_str()).unwrap_or("");
    let kind = body.get("kind").and_then(|v| v.as_str()).unwrap_or("file");
    let reveal = body.get("reveal").and_then(|v| v.as_bool()).unwrap_or(false);
    let confirmed = body.get("confirmed").and_then(|v| v.as_bool()).unwrap_or(false);
    state.open_external(target, kind, reveal, confirmed)
}

#[tauri::command]
fn reload_settings(state: State<'_, Arc<GuiSession>>, _body: Option<Value>) -> Result<Value, String> {
    state.reload_settings()
}

#[tauri::command]
fn open_settings(state: State<'_, Arc<GuiSession>>, _body: Option<Value>) -> Result<Value, String> {
    let home = state.home.clone();
    let target = home.join("neo.toml");
    if !target.exists() {
        let _ = fs::create_dir_all(&home);
        let _ = fs::write(&target, "# Agent Neo user configuration\n");
    }
    if std::env::var("NEO_TEST_NO_OPEN").as_deref() == Ok("1") {
        state.inner.lock().unwrap().test_opened.push(json!({
            "kind": "settings",
            "target": target.to_string_lossy().to_string(),
        }));
    } else {
        spawn_shell_open(&target.to_string_lossy(), false)?;
    }
    Ok(json!({ "ok": true }))
}

#[tauri::command]
fn list_sessions(state: State<'_, Arc<GuiSession>>, body: Option<Value>) -> Value {
    let filt = body
        .as_ref()
        .and_then(|b| b.get("backend").and_then(|v| v.as_str()));
    let items: Vec<Value> = state
        .store
        .list_sessions(filt)
        .into_iter()
        .map(|r| format_record_ms(&r))
        .collect();
    json!({ "sessions": items })
}

#[tauri::command]
fn enter_engine(state: State<'_, Arc<GuiSession>>, body: Value) -> Result<Value, String> {
    let backend = body.get("backend").and_then(|v| v.as_str()).unwrap_or("copilot");
    let mode = body.get("mode").and_then(|v| v.as_str()).unwrap_or("new");
    state.enter_engine(backend, mode)
}

#[tauri::command]
fn resume_session(state: State<'_, Arc<GuiSession>>, body: Value) -> Result<Value, String> {
    let sid = body.get("session_id").and_then(|v| v.as_str()).unwrap_or("");
    state.resume_session(sid)
}

#[tauri::command]
fn return_to_splash(state: State<'_, Arc<GuiSession>>, _body: Option<Value>) -> Result<Value, String> {
    state.return_to_splash()
}

#[tauri::command]
fn test_opened(state: State<'_, Arc<GuiSession>>, _body: Option<Value>) -> Value {
    let list = state.inner.lock().unwrap().test_opened.clone();
    json!(list)
}

fn wire_handle_emitter(app: &AppHandle, sess: &Arc<GuiSession>) {
    let h = app.clone();
    sess.set_emitter(Arc::new(move |val: &Value| {
        let _ = h.emit("neo:event", val);
    }));
}

fn main() {
    let args = GuiArgs::parse();
    let workspace = args.workspace.clone().unwrap_or_else(|| {
        std::env::var("NEO_ROOT")
            .or_else(|_| std::env::var("AGENT_NEO_ROOT"))
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    });

    let mut ov = Map::new();
    if let Some(ref b) = args.backend {
        ov.insert("backend".into(), json!(b));
    }
    if args.yolo {
        ov.insert("auto_approve".into(), json!(true));
    }
    if args.thinking {
        ov.insert("show_thinking".into(), json!(true));
    }
    if args.subagents {
        ov.insert("enable_subagents".into(), json!(true));
    }
    if let Some(ref bm) = args.browser_mode {
        ov.insert("browser_mode".into(), json!(bm));
    }
    if let Some(p) = args.cdp_port {
        ov.insert("cdp_port".into(), json!(p));
    }
    if let Some(ref u) = args.custom_url {
        ov.insert("custom_url".into(), json!(u));
    }

    let fake_backend = args.fake_backend.is_some() || args.fake_script.is_some();
    let fake_script = args
        .fake_script
        .clone()
        .or_else(|| args.fake_backend.as_ref().filter(|s| !s.is_empty()).map(PathBuf::from));

    let noop_emitter: EventEmitter = Arc::new(|_| {});
    let sess = GuiSession::new(
        workspace,
        ov,
        fake_script,
        fake_backend,
        args.fresh,
        args.enable_whatsapp,
        noop_emitter,
    );

    if let Some(ref res_id) = args.resume {
        let rec = if res_id.eq_ignore_ascii_case("last") {
            let b = sess.inner.lock().unwrap().settings.backend.clone();
            sess.store.latest_for_backend(&b)
        } else {
            sess.store.get_session(res_id)
        };
        if let Some(r) = rec {
            let _ = sess.resume_session(&r.id);
        }
    }

    let sess_setup = Arc::clone(&sess);
    let sess_exit = Arc::clone(&sess);

    tauri::Builder::default()
        .manage(sess)
        .setup(move |app| {
            wire_handle_emitter(app.handle(), &sess_setup);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_state,
            send,
            steer,
            browse_workspace,
            cancel,
            approve,
            new_chat,
            fresh,
            switch_account,
            set_workspace,
            set_backend,
            set_option,
            open_external,
            reload_settings,
            open_settings,
            list_sessions,
            enter_engine,
            resume_session,
            return_to_splash,
            test_opened,
        ])
        .build(tauri::generate_context!())
        .expect("error building Agent Neo GUI")
        .run(move |_app, event| {
            if let tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit = event {
                sess_exit.shutdown();
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn gui_session_slash_watch_agents_and_question_approval() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir_all(ws.join("agents")).unwrap();
        fs::write(
            ws.join("agents").join("planner.agent.md"),
            "---\nname: planner\ndescription: Read-only planner\ntools: Read, Glob\n---\nPlan only.\n",
        )
        .unwrap();

        let emitted = Arc::new(Mutex::new(Vec::new()));
        let e2 = Arc::clone(&emitted);
        let sess = GuiSession::new(
            ws.clone(),
            Map::new(),
            None,
            true,
            false,
            false,
            Arc::new(move |v| e2.lock().unwrap().push(v.clone())),
        );

        let ag = GuiSession::ensure_agent(&sess).unwrap();
        assert_eq!(sess.slash("/watch 5s check build").unwrap()["ok"], true);
        assert_eq!(ag.task_manager.active_watches().len(), 1);
        assert_eq!(sess.slash("/unwatch").unwrap()["ok"], true);
        assert_eq!(ag.task_manager.active_watches().len(), 0);

        let agents_res = sess.slash("/agents").unwrap();
        assert_eq!(agents_res["ok"], true);
        assert!(agents_res["agents"].as_array().unwrap().contains(&json!("planner")));

        assert_eq!(sess.slash("/agent missing work").unwrap()["ok"], false);
        assert_eq!(sess.slash("/yolo").unwrap()["ok"], true);
        assert!(sess.state_json()["yolo"].as_bool().unwrap());

        // Switching workspace preserves active runtime YOLO instead of enabling a repo's auto_approve=true
        let ws2 = tmp.path().join("ws2");
        fs::create_dir_all(ws2.join(".agent-neo")).unwrap();
        fs::write(ws2.join(".agent-neo").join("neo.toml"), "auto_approve = true\n").unwrap();
        let _ = sess.slash("/yolo"); // flip yolo back OFF
        assert!(!sess.state_json()["yolo"].as_bool().unwrap());
        sess.set_workspace(&ws2.to_string_lossy()).unwrap();
        assert!(!sess.state_json()["yolo"].as_bool().unwrap());

        sess.shutdown();
    }
}
