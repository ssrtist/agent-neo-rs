use std::fs;
use std::process::Command;
use tempfile::TempDir;

#[test]
fn cli_version_and_fake_backend_tool_turn() {
    let neo_exe = env!("CARGO_BIN_EXE_neo-tui");

    let out_v = Command::new(neo_exe).arg("--version").output().unwrap();
    assert!(out_v.status.success());
    let ver = String::from_utf8_lossy(&out_v.stdout);
    assert!(ver.contains("Agent Neo") && ver.contains("0.11.0"), "{ver}");

    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("ws");
    let home = tmp.path().join("home");
    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::write(ws.join("hello.txt"), "world\n").unwrap();

    let script = tmp.path().join("script.json");
    fs::write(
        &script,
        r#"{"scenarios":[{"match":".","replies":[
            {"type":"tool","name":"read_file","arguments":{"path":"hello.txt"}},
            {"type":"final","message":"Read hello successfully"}
        ]}]}"#,
    )
    .unwrap();

    let out = Command::new(neo_exe)
        .env("NEO_HOME", &home)
        .args([
            "--workspace",
            &ws.to_string_lossy(),
            "--fake-backend",
            "--fake-script",
            &script.to_string_lossy(),
            "--yolo",
            "read hello.txt",
        ])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}\nstdout: {stdout}");
    assert!(stdout.contains("FINAL ANSWER"), "{stdout}");
    assert!(stdout.contains("Read hello successfully"), "{stdout}");

    // Verify session was persisted in NEO_HOME/sessions
    let sessions_dir = home.join("sessions");
    assert!(sessions_dir.join("index.json").is_file(), "index.json missing");
}
