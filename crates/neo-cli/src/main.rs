use clap::Parser;
use neo_core::agent::{Agent, ApprovalAnswer, Approver};
use neo_core::drivers::fake::{load_script, FakeChatDriver};
use neo_core::drivers::{get_driver, DriverConfig};
use neo_core::events::{dedupe_status, fanout, CancelledError, Event, SessionLog, Sink};
use neo_core::sessions::{
    build_fallback_summary, max_turn_number, normalize_backend, SessionRecord, SessionStore,
};
use neo_core::settings::{load_settings, neo_home, Settings};
use neo_core::tasks::WakeupPayload;
use neo_core::version::{version_string, APP_NAME};
use serde_json::{json, Map, Value};
use std::collections::VecDeque;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Parser, Debug)]
#[command(name = "neo-tui", about = "Agent Neo (Rust CLI / TUI) — Optional Local AI Coding Agent", disable_version_flag = true)]
struct CliArgs {
    /// Print version and exit
    #[arg(long)]
    version: bool,

    /// Backend engine: copilot | gemini | deepseek | whatsapp | desktop | auto | custom
    #[arg(long)]
    backend: Option<String>,

    /// Workspace directory
    #[arg(long, short = 'w')]
    workspace: Option<PathBuf>,

    /// Auto-approve tool calls
    #[arg(long)]
    yolo: bool,

    /// Show model thinking lines
    #[arg(long)]
    thinking: bool,

    /// Hide model thinking lines
    #[arg(long)]
    no_thinking: bool,

    /// Enable sub-agents
    #[arg(long)]
    subagents: bool,

    /// Disable sub-agents
    #[arg(long)]
    no_subagents: bool,

    /// Browser mode: offscreen | visible | headless
    #[arg(long)]
    browser_mode: Option<String>,

    /// Edge CDP port
    #[arg(long)]
    cdp_port: Option<u16>,

    /// Custom backend URL
    #[arg(long)]
    custom_url: Option<String>,

    /// Force fresh browser profile session
    #[arg(long)]
    fresh: bool,

    /// Resume saved session ID or "last"
    #[arg(long)]
    resume: Option<String>,

    /// Enable WhatsApp backend explicitly
    #[arg(long)]
    enable_whatsapp: bool,

    /// Use scripted fake backend (for offline testing / demo)
    #[arg(long)]
    fake_backend: bool,

    /// Path to JSON script for fake backend
    #[arg(long)]
    fake_script: Option<PathBuf>,

    /// Optional single-turn prompt
    prompt: Vec<String>,
}

struct CliRenderer {
    show_thinking: Arc<AtomicBool>,
    ceiling: Arc<std::sync::atomic::AtomicI64>,
    dots: AtomicUsize,
    spinning: AtomicBool,
}

impl CliRenderer {
    fn new(show_thinking: Arc<AtomicBool>, ceiling: Arc<std::sync::atomic::AtomicI64>) -> Self {
        Self {
            show_thinking,
            ceiling,
            dots: AtomicUsize::new(0),
            spinning: AtomicBool::new(false),
        }
    }

    fn end_spinner(&self) {
        if self.spinning.swap(false, Ordering::SeqCst) {
            println!();
        }
    }

    fn print_line(&self, line: &str) {
        self.end_spinner();
        println!("{line}");
        let _ = io::stdout().flush();
    }

    fn handle_event(&self, ev: &Event, prefix: &str) {
        let etype = ev.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match etype {
            "step_start" => {
                self.dots.store(0, Ordering::SeqCst);
                let step = ev.get("step").and_then(|v| v.as_i64()).unwrap_or(0);
                let limit = ev.get("limit").and_then(|v| v.as_i64()).unwrap_or(0);
                let ceil = self.ceiling.load(Ordering::SeqCst);
                self.print_line(&format!(
                    "\n{prefix}[Step {step}/{limit} (Ceiling: {ceil})] Waiting for model..."
                ));
            }
            "status" => {
                let text = ev.get("text").and_then(|v| v.as_str()).unwrap_or("");
                if text.to_lowercase().contains("is working") {
                    let n = (self.dots.fetch_add(1, Ordering::SeqCst) % 5) + 1;
                    let dots = ".".repeat(n);
                    print!("\r{prefix}  -> agent-neo is working{dots:<6}");
                    let _ = io::stdout().flush();
                    self.spinning.store(true, Ordering::SeqCst);
                } else {
                    self.print_line(&format!("{prefix}  -> {text}"));
                }
            }
            "thought" => {
                if self.show_thinking.load(Ordering::SeqCst) {
                    let text = ev.get("text").and_then(|v| v.as_str()).unwrap_or("");
                    self.print_line(&format!("{prefix}  (thinking) {text}"));
                }
            }
            "tool_call" => {
                let name = ev.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let sum = ev.get("summary").and_then(|v| v.as_str()).unwrap_or("");
                if sum.is_empty() {
                    self.print_line(&format!("{prefix}[Tool call: {name}]"));
                } else {
                    self.print_line(&format!("{prefix}[Tool call: {name}] {sum}"));
                }
            }
            "tool_result" => {
                let name = ev.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let preview = ev.get("preview").and_then(|v| v.as_str()).unwrap_or("");
                self.print_line(&format!("{prefix}[Tool result: {name}]\n{preview}\n"));
            }
            "approval_result" => {
                if ev.get("auto").and_then(|v| v.as_bool()) == Some(true) {
                    self.print_line(&format!("\n{prefix}[yolo] Auto-approving tool call"));
                }
            }
            "final" => {
                let msg = ev.get("message").and_then(|v| v.as_str()).unwrap_or("");
                let banner = if prefix.is_empty() {
                    "\n=== FINAL ANSWER ===".to_string()
                } else {
                    format!("\n{prefix}=== SUB-AGENT FINAL ===")
                };
                self.print_line(&banner);
                self.print_line(msg);
            }
            "error" => {
                let msg = ev.get("message").and_then(|v| v.as_str()).unwrap_or("");
                if ev.get("fatal").and_then(|v| v.as_bool()) == Some(true) {
                    self.print_line(&format!("\n{prefix}[error] {msg}"));
                } else {
                    self.print_line(&format!("{prefix}  -> {msg}"));
                }
            }
            "subagent_start" => {
                let task = ev.get("task").and_then(|v| v.as_str()).unwrap_or("");
                self.print_line(&format!("\n[Sub-agent] started: {task}"));
            }
            "subagent_event" => {
                if let Some(Value::Object(inner)) = ev.get("event") {
                    let itype = inner.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    if !matches!(itype, "turn_start" | "turn_end") {
                        self.handle_event(inner, "  [sub] ");
                    }
                }
            }
            "subagent_end" => {
                let out = ev.get("outcome").and_then(|v| v.as_str()).unwrap_or("");
                self.print_line(&format!("[Sub-agent] ended: {out}"));
            }
            "turn_end" => {
                self.end_spinner();
                if prefix.is_empty() && ev.get("outcome").and_then(|v| v.as_str()) == Some("cancelled") {
                    self.print_line("Turn stopped.");
                }
            }
            _ => {}
        }
    }
}

fn read_stdin_line(prompt: &str) -> Result<String, CancelledError> {
    print!("{prompt}");
    let _ = io::stdout().flush();
    let mut line = String::new();
    let n = io::stdin()
        .read_line(&mut line)
        .map_err(|e| CancelledError(format!("stdin error: {e}")))?;
    if n == 0 {
        return Err(CancelledError("EOF".into()));
    }
    Ok(line.trim().to_string())
}

fn cli_approver() -> Approver {
    Arc::new(|req: &Value| {
        let kind = req.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        match kind {
            "tool" => {
                let tool = req.get("tool").and_then(|v| v.as_str()).unwrap_or("");
                let sum = req.get("summary").and_then(|v| v.as_str()).unwrap_or("");
                let ans = read_stdin_line(&format!("\nApprove {tool}? {sum}\n[y/N] "))?;
                let low = ans.to_lowercase();
                Ok(ApprovalAnswer::Bool(low == "y" || low == "yes"))
            }
            "question" => {
                let q = req
                    .get("question")
                    .or_else(|| req.get("summary"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("Question:");
                println!("\n[?] {q}");
                if let Some(opts) = req.get("options").and_then(|v| v.as_array()) {
                    if !opts.is_empty() {
                        for (i, opt) in opts.iter().enumerate() {
                            println!("  {}. {}", i + 1, opt.as_str().unwrap_or(""));
                        }
                        let ans = read_stdin_line(&format!(
                            "Enter choice (1-{}) or type answer: ",
                            opts.len()
                        ))?;
                        if let Ok(idx) = ans.parse::<usize>() {
                            if idx >= 1 && idx <= opts.len() {
                                if let Some(s) = opts[idx - 1].as_str() {
                                    return Ok(ApprovalAnswer::Text(s.to_string()));
                                }
                            }
                        }
                        if ans.is_empty() {
                            return Ok(ApprovalAnswer::Text(
                                opts[0].as_str().unwrap_or("").to_string(),
                            ));
                        }
                        return Ok(ApprovalAnswer::Text(ans));
                    }
                }
                let ans = read_stdin_line("Your answer: ")?;
                Ok(ApprovalAnswer::Text(ans))
            }
            "steps" => {
                let step = req.get("step").and_then(|v| v.as_i64()).unwrap_or(0);
                let chunk = req.get("chunk").and_then(|v| v.as_i64()).unwrap_or(10);
                println!("\n[Safety Threshold] Completed {step} autonomous tool steps.");
                let ans = read_stdin_line(&format!(
                    "Continue execution? [Y (+{chunk} steps) / <number> / abort]: "
                ))?;
                let low = ans.to_lowercase();
                if low.is_empty() || low == "y" || low == "yes" {
                    return Ok(ApprovalAnswer::Steps(chunk));
                }
                if let Ok(n) = low.parse::<i64>() {
                    if n > 0 {
                        return Ok(ApprovalAnswer::Steps(n));
                    }
                }
                Ok(ApprovalAnswer::Steps(0))
            }
            "ceiling" => {
                let limit = req.get("limit").and_then(|v| v.as_i64()).unwrap_or(255);
                println!("\n[Hard Ceiling Reached] Task has reached the maximum allowable {limit} steps limit.");
                let ans = read_stdin_line(&format!(
                    "Hit hard ceiling ({limit} steps). Force continue another batch? [y/N]: "
                ))?;
                let low = ans.to_lowercase();
                Ok(ApprovalAnswer::Bool(low == "y" || low == "yes"))
            }
            _ => Ok(ApprovalAnswer::Bool(false)),
        }
    })
}

fn default_workspace() -> PathBuf {
    if let Ok(v) = std::env::var("NEO_ROOT").or_else(|_| std::env::var("AGENT_NEO_ROOT")) {
        if !v.trim().is_empty() {
            return PathBuf::from(v.trim());
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn make_cli_driver(
    settings: &Settings,
    args: &CliArgs,
) -> Result<Box<dyn neo_core::drivers::ChatDriver>, String> {
    if args.fake_backend || args.fake_script.is_some() {
        let sc = load_script(args.fake_script.as_deref())?;
        return Ok(Box::new(FakeChatDriver::new(sc)));
    }
    let cfg = DriverConfig {
        force_fresh: args.fresh,
        url_override: args.custom_url.clone(),
        fake_backend: false,
        fake_script: None,
        whatsapp_enabled: args.enable_whatsapp,
        notify: Some(Arc::new(|msg: &str| println!("  {msg}"))),
    };
    get_driver(settings, cfg).map_err(|e| e.to_string())
}

fn print_help() {
    println!("Commands:");
    println!("  /new                       Start a new conversation");
    println!("  /fresh                     Force fresh browser profile session");
    println!("  /compact [hint]            Summarize context and start fresh thread");
    println!("  /yolo                      Toggle auto-approve mode");
    println!("  /thinking                  Toggle displaying thinking lines");
    println!("  /workspace <dir>           Switch active workspace");
    println!("  /ceiling <n>               Set hard step ceiling");
    println!("  /switch-account            Clear browser auth cookies and re-login");
    println!("  /skills                    List discovered skills");
    println!("  /agents                    List discovered custom agents");
    println!("  /agent <name> <task>       Run single turn using an agent persona");
    println!("  /tasks                     List background tasks and active watches");
    println!("  /watch <task_id> <prompt>  Watch background task completion");
    println!("  /unwatch [watch_id]        Cancel reactive task/timer watch");
    println!("  /backend <engine>          Switch backend engine");
    println!("  /sessions [engine]         List saved sessions");
    println!("  /resume [id|idx|last]      Resume a saved session");
    println!("  /exit, /quit               Exit Agent Neo");
}

fn run_turn_recorded(
    agent: &Agent,
    store: &SessionStore,
    session_id: &Mutex<String>,
    backend: &str,
    user_text: &str,
    agent_persona: Option<&str>,
) {
    let sid = session_id.lock().unwrap().clone();
    let ws = agent.workspace().to_string_lossy().to_string();
    let chat_url = agent.current_chat_url();
    let next_turn = agent.current_turn().unwrap_or(0) + 1;

    store.record_turn_start(
        &sid,
        backend,
        &ws,
        user_text,
        next_turn,
        if chat_url.is_empty() { None } else { Some(&chat_url) },
    );

    let outcome = if let Some(pname) = agent_persona {
        agent.run_agent_turn(pname, user_text)
    } else {
        agent.run_turn(user_text)
    };

    let post_url = agent.current_chat_url();
    store.record_turn_end(
        &sid,
        &outcome,
        agent.current_turn(),
        if post_url.is_empty() { None } else { Some(&post_url) },
    );
}

fn main() {
    let args = CliArgs::parse();
    if args.version {
        println!("{}", version_string());
        return;
    }

    let workspace = args
        .workspace
        .clone()
        .unwrap_or_else(default_workspace);
    let workspace = std::fs::canonicalize(&workspace).unwrap_or(workspace);

    let mut cli_overrides = Map::new();
    if let Some(ref b) = args.backend {
        cli_overrides.insert("backend".into(), json!(b));
    }
    if args.yolo {
        cli_overrides.insert("auto_approve".into(), json!(true));
    }
    if args.thinking {
        cli_overrides.insert("show_thinking".into(), json!(true));
    } else if args.no_thinking {
        cli_overrides.insert("show_thinking".into(), json!(false));
    }
    if args.subagents {
        cli_overrides.insert("enable_subagents".into(), json!(true));
    } else if args.no_subagents {
        cli_overrides.insert("enable_subagents".into(), json!(false));
    }
    if let Some(ref bm) = args.browser_mode {
        cli_overrides.insert("browser_mode".into(), json!(bm));
    }
    if let Some(port) = args.cdp_port {
        cli_overrides.insert("cdp_port".into(), json!(port));
    }
    if let Some(ref u) = args.custom_url {
        cli_overrides.insert("custom_url".into(), json!(u));
    }

    let (mut settings, warnings) = match load_settings(&workspace, &cli_overrides, None) {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("Settings error: {e}");
            std::process::exit(1);
        }
    };
    for w in &warnings {
        eprintln!("[warning] {w}");
    }

    let home = neo_home();
    let store = Arc::new(SessionStore::new(&home));
    let session_id = Arc::new(Mutex::new(store.make_session_id()));
    let log_holder = Arc::new(Mutex::new(Arc::new(SessionLog::new(
        &home,
        Some(&session_id.lock().unwrap()),
    ))));

    let show_thinking_flag = Arc::new(AtomicBool::new(settings.show_thinking));
    let ceiling_flag = Arc::new(std::sync::atomic::AtomicI64::new(settings.hard_ceiling));
    let renderer = Arc::new(CliRenderer::new(
        Arc::clone(&show_thinking_flag),
        Arc::clone(&ceiling_flag),
    ));

    let ren_ref = Arc::clone(&renderer);
    let log_ref = Arc::clone(&log_holder);
    let sink: Sink = fanout(vec![
        dedupe_status(Arc::new(move |ev: &Event| {
            ren_ref.handle_event(ev, "");
        })),
        Arc::new(move |ev: &Event| {
            log_ref.lock().unwrap().write(ev);
        }),
    ]);

    let driver = match make_cli_driver(&settings, &args) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("Backend error: {e}");
            std::process::exit(1);
        }
    };

    let wakeup_queue: Arc<Mutex<VecDeque<WakeupPayload>>> = Arc::new(Mutex::new(VecDeque::new()));
    let wq_ref = Arc::clone(&wakeup_queue);
    let wakeup_cb = Arc::new(move |payload: WakeupPayload| {
        wq_ref.lock().unwrap().push_back(payload);
    });

    let agent = Arc::new(Agent::new(
        driver,
        &workspace,
        settings.clone(),
        sink,
        cli_approver(),
        None,
        None,
        Some(wakeup_cb),
    ));

    // Ctrl+C cooperative cancel during active turns
    let active_cancel = agent.cancel.clone();
    let in_turn = Arc::new(AtomicBool::new(false));
    let in_turn_ref = Arc::clone(&in_turn);
    let ctrlc_hits = Arc::new(AtomicUsize::new(0));
    let hits_ref = Arc::clone(&ctrlc_hits);
    let _ = ctrlc::set_handler(move || {
        if in_turn_ref.load(Ordering::SeqCst) {
            let n = hits_ref.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                active_cancel.set();
                println!("\nStopping the turn... (press Ctrl+C again to force exit)");
            } else {
                std::process::exit(130);
            }
        } else {
            std::process::exit(0);
        }
    });

    let apply_resume = |rec: &SessionRecord| {
        let events = store.load_events(&rec.id);
        let last_turn = rec.last_turn.max(max_turn_number(&events));
        let fallback = build_fallback_summary(&events);
        let remote_ok = !rec.chat_url.is_empty() && agent.open_chat_url(&rec.chat_url);
        if remote_ok {
            let _ = store.upsert(
                &rec.id,
                Some(&rec.backend),
                None,
                None,
                None,
                None,
                Some(&rec.chat_url),
                None,
                None,
            );
        }
        *session_id.lock().unwrap() = rec.id.clone();
        *log_holder.lock().unwrap() = Arc::new(SessionLog::new(&home, Some(&rec.id)));
        agent.restore_session(last_turn, remote_ok, &fallback);
        println!(
            "Resumed session {} [{}] (turn {last_turn}, {}).",
            rec.id,
            rec.backend,
            if remote_ok { "remote thread" } else { "local summary" }
        );
    };

    if let Some(ref res_arg) = args.resume {
        let rec = if res_arg.eq_ignore_ascii_case("last") {
            store.latest_for_backend(&settings.backend)
        } else {
            store.get_session(res_arg)
        };
        if let Some(r) = rec {
            apply_resume(&r);
        } else {
            eprintln!("Session not found: {res_arg:?}");
        }
    }

    // Single-shot prompt mode
    if !args.prompt.is_empty() {
        let line = args.prompt.join(" ");
        in_turn.store(true, Ordering::SeqCst);
        run_turn_recorded(&agent, &store, &session_id, &settings.backend, &line, None);
        in_turn.store(false, Ordering::SeqCst);
        agent.close();
        return;
    }

    // Non-TTY stdin batch mode (e.g. echoed lines in tests)
    if !io::stdin().is_terminal() {
        let stdin = io::stdin();
        for line_res in stdin.lock().lines() {
            let Ok(line) = line_res else { break };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if matches!(trimmed, "/exit" | "/quit") {
                break;
            }
            in_turn.store(true, Ordering::SeqCst);
            run_turn_recorded(&agent, &store, &session_id, &settings.backend, trimmed, None);
            in_turn.store(false, Ordering::SeqCst);
        }
        agent.close();
        return;
    }

    println!(
        "{APP_NAME} ({}) — backend: {} | workspace: {}",
        version_string(),
        settings.backend,
        agent.workspace().display()
    );
    println!("Type a request or /help for commands.\n");

    loop {
        // Process pending wakeup if watches triggered
        let maybe_wakeup = wakeup_queue.lock().unwrap().pop_front();
        if let Some(payload) = maybe_wakeup {
            println!(
                "\n[wakeup] {} — resuming turn...",
                payload.reason
            );
            ctrlc_hits.store(0, Ordering::SeqCst);
            in_turn.store(true, Ordering::SeqCst);
            run_turn_recorded(
                &agent,
                &store,
                &session_id,
                &settings.backend,
                &payload.prompt,
                None,
            );
            in_turn.store(false, Ordering::SeqCst);
            continue;
        }

        print!("you> ");
        let _ = io::stdout().flush();
        let mut line = String::new();
        let read_n = match io::stdin().read_line(&mut line) {
            Ok(n) => n,
            Err(_) => break,
        };
        if read_n == 0 {
            break;
        }
        let user_text = line.trim();
        if user_text.is_empty() {
            continue;
        }
        if matches!(user_text, "/exit" | "/quit") {
            break;
        }
        if user_text == "/help" {
            print_help();
            continue;
        }
        if user_text == "/new" {
            let _ = agent.reset_session();
            let new_sid = store.make_session_id();
            *session_id.lock().unwrap() = new_sid.clone();
            *log_holder.lock().unwrap() = Arc::new(SessionLog::new(&home, Some(&new_sid)));
            println!("Started new session: {new_sid}");
            continue;
        }
        if user_text == "/fresh" {
            let mut fresh_args = CliArgs {
                version: false,
                backend: args.backend.clone(),
                workspace: args.workspace.clone(),
                yolo: args.yolo,
                thinking: args.thinking,
                no_thinking: args.no_thinking,
                subagents: args.subagents,
                no_subagents: args.no_subagents,
                browser_mode: args.browser_mode.clone(),
                cdp_port: args.cdp_port,
                custom_url: args.custom_url.clone(),
                fresh: true,
                resume: None,
                enable_whatsapp: args.enable_whatsapp,
                fake_backend: args.fake_backend,
                fake_script: args.fake_script.clone(),
                prompt: vec![],
            };
            let _ = &mut fresh_args;
            match make_cli_driver(&settings, &fresh_args) {
                Ok(new_drv) => {
                    agent.replace_driver(new_drv);
                    println!("Started fresh browser profile session.");
                }
                Err(e) => eprintln!("Failed starting fresh session: {e}"),
            }
            continue;
        }
        if user_text == "/yolo" {
            let cur = agent.auto_approve.load(Ordering::SeqCst);
            agent.auto_approve.store(!cur, Ordering::SeqCst);
            println!("auto_approve = {}", !cur);
            continue;
        }
        if user_text == "/thinking" {
            let cur = show_thinking_flag.load(Ordering::SeqCst);
            show_thinking_flag.store(!cur, Ordering::SeqCst);
            agent.show_thinking.store(!cur, Ordering::SeqCst);
            println!("show_thinking = {}", !cur);
            continue;
        }
        if let Some(rest) = user_text.strip_prefix("/ceiling") {
            let arg = rest.trim();
            if let Ok(n) = arg.parse::<i64>() {
                if n >= 1 {
                    agent.hard_ceiling.store(n, Ordering::SeqCst);
                    ceiling_flag.store(n, Ordering::SeqCst);
                    println!("hard_ceiling = {n}");
                }
            } else {
                println!("Usage: /ceiling <number>");
            }
            continue;
        }
        if let Some(rest) = user_text.strip_prefix("/compact") {
            let hint = rest.trim();
            let ckpt = agent.compact(hint);
            println!("Compacted checkpoint ({} chars) and started fresh conversation.", ckpt.len());
            continue;
        }
        if let Some(rest) = user_text.strip_prefix("/workspace") {
            let dir = rest.trim();
            if dir.is_empty() {
                println!("Workspace: {}", agent.workspace().display());
            } else {
                let p = PathBuf::from(dir);
                if p.is_dir() {
                    agent.set_workspace(&p);
                    println!("Workspace switched to: {}", agent.workspace().display());
                } else {
                    eprintln!("Not a directory: {dir}");
                }
            }
            continue;
        }
        if user_text == "/switch-account" {
            match agent.switch_account() {
                Ok(()) => println!("Account switched."),
                Err(e) => eprintln!("Switch account failed: {e}"),
            }
            continue;
        }
        if user_text == "/skills" {
            let sk = agent.skills.lock().unwrap();
            if sk.is_empty() {
                println!("No skills discovered.");
            } else {
                let mut names: Vec<_> = sk.keys().collect();
                names.sort();
                println!("Skills ({}):", names.len());
                for n in names {
                    println!("  - {n}: {}", sk[n].description);
                }
            }
            continue;
        }
        if user_text == "/agents" {
            let ag = agent.agents.lock().unwrap();
            if ag.is_empty() {
                println!("No custom agents discovered.");
            } else {
                println!("Custom agents ({}):", ag.len());
                for (n, def) in ag.iter() {
                    println!("  - {n}: {} ({})", def.description, def.source);
                }
            }
            continue;
        }
        if let Some(rest) = user_text.strip_prefix("/agent") {
            let parts: Vec<&str> = rest.trim().splitn(2, char::is_whitespace).collect();
            if parts.len() < 2 || parts[0].is_empty() || parts[1].trim().is_empty() {
                println!("Usage: /agent <name> <prompt>");
            } else {
                ctrlc_hits.store(0, Ordering::SeqCst);
                in_turn.store(true, Ordering::SeqCst);
                run_turn_recorded(
                    &agent,
                    &store,
                    &session_id,
                    &settings.backend,
                    parts[1].trim(),
                    Some(parts[0]),
                );
                in_turn.store(false, Ordering::SeqCst);
            }
            continue;
        }
        if user_text == "/tasks" {
            let list = agent.task_manager.list_tasks();
            let watches = agent.task_manager.active_watches();
            println!(
                "{}\nActive watches: {:?}",
                serde_json::to_string_pretty(&list).unwrap_or_default(),
                watches
            );
            continue;
        }
        if let Some(rest) = user_text.strip_prefix("/watch") {
            let parts: Vec<&str> = rest.trim().splitn(2, char::is_whitespace).collect();
            if parts.len() < 2 {
                println!("Usage: /watch <task_id> <prompt>");
            } else {
                match agent.task_manager.watch_task(Some(parts[0]), parts[1], None, 2.0) {
                    Ok(v) => println!("{v}"),
                    Err(e) => eprintln!("Watch error: {e}"),
                }
            }
            continue;
        }
        if let Some(rest) = user_text.strip_prefix("/unwatch") {
            let arg = rest.trim();
            let res = agent
                .task_manager
                .unwatch_task(if arg.is_empty() { None } else { Some(arg) });
            println!("{res}");
            continue;
        }
        if let Some(rest) = user_text.strip_prefix("/backend") {
            let target = normalize_backend(rest.trim());
            if target == "unknown" {
                println!("Usage: /backend <copilot|gemini|deepseek|whatsapp|desktop|auto|custom>");
                continue;
            }
            let mut next_settings = settings.clone();
            next_settings.backend = target.clone();
            let mut new_args = CliArgs {
                version: false,
                backend: Some(target.clone()),
                workspace: args.workspace.clone(),
                yolo: args.yolo,
                thinking: args.thinking,
                no_thinking: args.no_thinking,
                subagents: args.subagents,
                no_subagents: args.no_subagents,
                browser_mode: args.browser_mode.clone(),
                cdp_port: args.cdp_port,
                custom_url: args.custom_url.clone(),
                fresh: false,
                resume: None,
                enable_whatsapp: args.enable_whatsapp,
                fake_backend: args.fake_backend,
                fake_script: args.fake_script.clone(),
                prompt: vec![],
            };
            let _ = &mut new_args;
            match make_cli_driver(&next_settings, &new_args) {
                Ok(new_drv) => {
                    settings = next_settings;
                    *agent.settings.lock().unwrap() = settings.clone();
                    agent.replace_driver(new_drv);
                    agent.reload_capabilities();
                    println!("Switched backend to {target}.");
                }
                Err(e) => eprintln!("Failed switching backend: {e}"),
            }
            continue;
        }
        if let Some(rest) = user_text.strip_prefix("/sessions") {
            let arg = rest.trim();
            let filt = if arg.is_empty() { None } else { Some(arg) };
            let items: Vec<_> = store.list_sessions(filt).into_iter().take(15).collect();
            if items.is_empty() {
                println!("No saved sessions found.");
            } else {
                println!("Saved sessions ({}):", items.len());
                for (i, s) in items.iter().enumerate() {
                    let ws_name = PathBuf::from(&s.workspace)
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    println!(
                        "  {}. {} [{}] ({} turns, {}): {}",
                        i + 1,
                        s.id,
                        s.backend,
                        s.turn_count,
                        ws_name,
                        s.title
                    );
                }
            }
            continue;
        }
        if let Some(rest) = user_text.strip_prefix("/resume") {
            let arg = rest.trim();
            let rec = if arg.is_empty() || arg.eq_ignore_ascii_case("last") {
                store.latest_for_backend(&settings.backend)
            } else if let Ok(idx) = arg.parse::<usize>() {
                store.list_sessions(None).into_iter().nth(idx.saturating_sub(1))
            } else {
                store.get_session(arg)
            };
            if let Some(r) = rec {
                apply_resume(&r);
            } else {
                println!("Session not found: {arg:?}");
            }
            continue;
        }

        ctrlc_hits.store(0, Ordering::SeqCst);
        in_turn.store(true, Ordering::SeqCst);
        run_turn_recorded(&agent, &store, &session_id, &settings.backend, user_text, None);
        in_turn.store(false, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(20));
    }

    agent.close();
}
