# Agent Neo (`agent-neo-rs`)

Pure-Rust, zero-Python rewrite of [Agent Neo](https://github.com/ssrtist/agent-neo) with external TOML configuration (`neo.toml`) and full Tauri v2 visual parity.

- **Main Release**: `neo.exe` — Standalone Tauri v2 desktop GUI (Windows GUI subsystem, no console window).
- **Secondary / Optional Build**: `neo-tui.exe` — Standalone terminal CLI & interactive REPL (`neo-cli` crate).

## Workspace Layout

```
agent-neo-rs/
├── Cargo.toml                 # Cargo workspace root (default-members: neo-core, neo-gui)
├── neo.example.toml           # Full reference settings file (copy to ~/.agent-neo/neo.toml)
├── gui/                       # Embedded HTML/CSS/ES-module desktop frontend (Tauri v2)
└── crates/
    ├── neo-core/              # Core agent loop, settings, sessions, skills/agents, tasks, tools, CDP, UIA, drivers
    ├── neo-gui/               # Main Windows GUI release binary (Tauri v2 + WebView2) -> neo.exe
    └── neo-cli/               # Secondary/optional console CLI binary -> neo-tui.exe
```

## Build (Zero Python)

Requires Rust (`cargo` / `rustc`) and WebView2 Runtime (built into Windows 11).

```powershell
# Run all unit & integration tests across the workspace
cargo test --workspace

# Build the main GUI release executable (target\release\neo.exe)
cargo build --release

# Optional: build the secondary CLI/TUI executable (target\release\neo-tui.exe)
cargo build --release -p neo-cli

# Or build both executables together
cargo build --release --workspace
```

Output binaries in `target\release\`:
- `target\release\neo.exe` — **Main release**: Standalone Tauri v2 desktop GUI (Windows GUI subsystem, no console window).
- `target\release\neo-tui.exe` — **Optional build**: Standalone terminal CLI & interactive REPL.

## Separate Configuration (`neo.toml`)

Compiled executables contain zero embedded user secrets or per-project settings. Place configuration in:
1. User defaults: `%USERPROFILE%\.agent-neo\neo.toml` (overridden by `NEO_HOME` / `AGENT_NEO_HOME`)
2. Per-workspace: `<workspace>\.agent-neo\neo.toml`
3. Flags: `--backend`, `--workspace`, `--yolo`, `--thinking`, `--subagents`, `--browser-mode`, `--cdp-port`, `--custom-url`, `--fake-backend`

Copy [`neo.example.toml`](neo.example.toml) as a starting template.

## Supported Backends & Capabilities

- **Web Engines (Pure-Rust Edge CDP)**: `copilot` (M365 & Consumer Copilot), `gemini`, `deepseek`, `custom`, `whatsapp`
- **Desktop App (Windows UIA)**: `desktop`, `auto`
- **Offline Scripted Testing**: `--fake-backend [script.json]`
- **16 Built-in Tools + Sub-Agents**: file I/O with atomic multi-hunk rollback, `grep_search`, `list_dir`, foreground/background `run_shell`, `read_task`, `wait_task`, `list_tasks`, `watch_task` / `unwatch_task` (reactive wakeups), `kill_task`, `web_fetch`, `load_skill`, `ask_user`, and `run_subagent`.
- **Custom Agents & Skills**: Multi-tier discovery across `~/.copilot/agents/`, `~/.gemini/agents/`, `~/.deepseek/agents/`, `~/.agent-neo/agents/`, `~/.claude/agents/`, and workspace folders with Claude/Copilot frontmatter support (`tools`, `disallowedTools`, `maxTurns`).
- **Session History & Auto-Resume**: Per-engine session logs in `<NEO_HOME>\sessions\index.json` + `<id>.jsonl`, splash screen engine launcher, history drawer, and thread resume.
