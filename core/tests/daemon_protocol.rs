use std::{
    io::{BufRead, BufReader, Write},
    process::{Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};
#[test]
fn daemon_handshake_status_toggle_and_shutdown() {
    let root = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_syncclipd"))
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_DATA_HOME", root.path().join("data"))
        .env("XDG_STATE_HOME", root.path().join("state"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let input = child.stdin.as_mut().unwrap();
        for command in [
            r#"{"id":1,"method":"hello"}"#,
            r#"{"id":2,"method":"status"}"#,
            r#"{"id":3,"method":"toggle"}"#,
            r#"{"id":4,"method":"get_config"}"#,
            r#"{"id":5,"method":"test_filter","params":{"filter":{"mode":"blacklist","patterns":["secret"],"alsoBlockDownloads":false},"text":"secret-private-test"}}"#,
            r#"{"id":6,"method":"shutdown"}"#,
        ] {
            writeln!(input, "{command}").unwrap();
        }
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let messages: Vec<serde_json::Value> = output
        .stdout
        .split(|b| *b == b'\n')
        .filter(|v| !v.is_empty())
        .map(|v| serde_json::from_slice(v).unwrap())
        .collect();
    let reply = |id| messages.iter().find(|m| m["id"] == id).unwrap();
    assert_eq!(reply(1)["result"]["protocol"], 1);
    assert_eq!(reply(2)["result"]["state"], "needs_config");
    assert_eq!(reply(3)["ok"], true);
    assert_eq!(reply(4)["result"]["sync"]["enabled"], false);
    assert_eq!(reply(5)["result"]["matched"], true);
    assert_eq!(reply(5)["result"]["allowed"], false);
    assert_eq!(reply(6)["ok"], true);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("secret-private-test"));
    use std::os::unix::fs::PermissionsExt;
    let config = root.path().join("config/omaclipsync/config.json");
    assert_eq!(
        std::fs::metadata(config).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn hello_is_available_while_secret_service_is_blocked() {
    use omaclipsync_core::config::Config;
    use std::{fs, os::unix::fs::PermissionsExt, thread};

    let root = tempfile::tempdir().unwrap();
    let config_dir = root.path().join("config");
    let config_path = config_dir.join("omaclipsync/config.json");
    let mut config = Config::default();
    config.server.url = "https://127.0.0.1:1".into();
    config.server.user = "fixture".into();
    config.write(&config_path).unwrap();
    let tool = root.path().join("secret-tool");
    fs::write(
        &tool,
        "#!/bin/sh\n: > \"$TEST_FIXTURE_DIR/waiting\"\nwhile [ ! -e \"$TEST_FIXTURE_DIR/release\" ]; do /usr/bin/sleep 0.02; done\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o700)).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_syncclipd"))
        .env("PATH", root.path())
        .env("TEST_FIXTURE_DIR", root.path())
        .env("XDG_CONFIG_HOME", config_dir)
        .env("XDG_DATA_HOME", root.path().join("data"))
        .env("XDG_STATE_HOME", root.path().join("state"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let (tx, rx) = mpsc::channel();
    let stdout = child.stdout.take().unwrap();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let value: serde_json::Value = serde_json::from_str(&line).unwrap();
            if value["id"] == 1 {
                let _ = tx.send(value);
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    while !root.path().join("waiting").is_file() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let waiting = root.path().join("waiting").is_file();
    let stdin = child.stdin.as_mut().unwrap();
    writeln!(stdin, r#"{{"id":1,"method":"hello"}}"#).unwrap();
    let reply = rx.recv_timeout(Duration::from_secs(2));
    fs::write(root.path().join("release"), b"").unwrap();
    writeln!(stdin, r#"{{"id":2,"method":"shutdown"}}"#).unwrap();
    child.stdin.take();
    assert!(child.wait().unwrap().success());
    reader.join().unwrap();
    assert!(waiting, "the fixture did not block keyring startup");
    assert_eq!(reply.unwrap()["result"]["protocol"], 1);
}
