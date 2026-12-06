#[cfg(target_os = "linux")]
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::fixture::{Fixture, pid_alive};

#[test]
fn daemon_registers_loopback_and_second_start_reuses_it() {
    let mut fixture = Fixture::new("tinybrowser-daemon");
    let first_id = fixture.spawn_daemon();
    let info = fixture.wait_json();
    let pid = u32::try_from(info["pid"].as_u64().expect("pid")).expect("pid u32");
    let port = u16::try_from(info["port"].as_u64().expect("port")).expect("port u16");
    assert_eq!(info["host"], "127.0.0.1");
    assert!(pid_alive(pid));
    assert_eq!(pid, first_id);

    let mut client = cdp::Client::connect(format!("127.0.0.1:{port}").parse().expect("addr"))
        .expect("cdp connect");
    let version = client
        .call("Browser.getVersion", &serde_json::json!({}), None)
        .expect("version");
    assert_eq!(
        version["product"],
        serde_json::json!(net::Identity::default().product)
    );

    {
        use std::io::{Read, Write};
        let mut stream =
            std::net::TcpStream::connect(("127.0.0.1", port)).expect("webdriver connect");
        stream
            .write_all(b"GET /status HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .expect("webdriver write");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .expect("webdriver read");
        let body = response.split("\r\n\r\n").nth(1).expect("http body");
        let status: serde_json::Value = serde_json::from_str(body).expect("status json");
        assert_eq!(status["value"]["ready"], serde_json::json!(true));
    }

    fixture.spawn_daemon();
    let status = fixture
        .children()
        .last_mut()
        .expect("second daemon")
        .wait()
        .expect("second wait");
    assert!(status.success(), "second daemon should exit after reuse");
    let again = fixture.wait_json();
    assert_eq!(again["pid"], info["pid"]);
    assert_eq!(again["port"], info["port"]);
}

#[test]
fn killed_daemon_is_replaced() {
    let mut fixture = Fixture::new("tinybrowser-daemon");
    let first_id = fixture.spawn_daemon();
    let info = fixture.wait_json();
    assert_eq!(info["pid"].as_u64().expect("pid"), u64::from(first_id));

    fixture.children()[0].kill().expect("kill daemon");
    let _status = fixture.children()[0].wait().expect("reap daemon");

    let second_id = fixture.spawn_daemon();
    let deadline = Instant::now() + Duration::from_secs(5);
    let info = loop {
        if let Ok(text) =
            std::fs::read_to_string(fixture.runtime().join("tinybrowser/default/daemon.json"))
            && let Ok(value) = serde_json::from_str::<serde_json::Value>(&text)
            && value["pid"].as_u64() == Some(u64::from(second_id))
        {
            break value;
        }
        assert!(
            pid_alive(second_id),
            "the second daemon exited instead of replacing the killed one"
        );
        assert!(
            Instant::now() < deadline,
            "killed daemon's registration stayed"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(info["port"].as_u64().expect("port") > 1);
}

#[test]
fn overlapping_daemons_share_one_endpoint() {
    let mut fixture = Fixture::new("tinybrowser-daemon");
    let first_id = fixture.spawn_daemon();
    let second_id = fixture.spawn_daemon();
    let deadline = Instant::now() + Duration::from_secs(5);
    let winner_pid = loop {
        let first_exited = fixture.children()[0]
            .try_wait()
            .expect("first wait")
            .is_some();
        let second_exited = fixture.children()[1]
            .try_wait()
            .expect("second wait")
            .is_some();
        match (first_exited, second_exited) {
            (true, false) => break second_id,
            (false, true) => break first_id,
            (true, true) => panic!("both overlapping daemons exited"),
            (false, false) => {
                assert!(
                    Instant::now() < deadline,
                    "one overlapping daemon must exit"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    };
    let info = fixture.wait_json();
    assert_eq!(info["pid"].as_u64().expect("pid"), u64::from(winner_pid));
    assert!(pid_alive(winner_pid));
}

#[cfg(target_os = "linux")]
fn spawn_cli(fixture: &Fixture, args: &[&str]) -> Child {
    Command::new(env!("CARGO_BIN_EXE_tinybrowser"))
        .args(args)
        .env("XDG_RUNTIME_DIR", fixture.runtime())
        .env("XDG_DATA_HOME", fixture.data())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn cli")
}

#[cfg(target_os = "linux")]
fn daemon_json(fixture: &Fixture) -> PathBuf {
    fixture.runtime().join("tinybrowser/default/daemon.json")
}

#[cfg(target_os = "linux")]
fn wait_for_pid_exit(pid: u32, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while pid_alive(pid) {
        assert!(
            Instant::now() < deadline,
            "process {pid} outlived its stop deadline"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(target_os = "linux")]
fn daemon_processes(runtime: &Path) -> Vec<u32> {
    let marker = format!("XDG_RUNTIME_DIR={}", runtime.display());
    let mut pids = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return pids;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(environ) = std::fs::read(entry.path().join("environ")) else {
            continue;
        };
        if !environ
            .split(|byte| *byte == 0)
            .any(|value| value == marker.as_bytes())
        {
            continue;
        }
        let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let args: Vec<&[u8]> = cmdline.split(|byte| *byte == 0).collect();
        if args.contains(&b"daemon".as_slice()) && args.contains(&b"serve".as_slice()) {
            pids.push(pid);
        }
    }
    pids
}

#[test]
fn second_start_reuses_the_daemon_and_stop_removes_the_endpoint() {
    let fixture = Fixture::new("tinybrowser-lifecycle");

    let initial_status = fixture.run_cli(&["daemon", "status"]);
    assert_eq!(initial_status.status.code(), Some(1));
    let initial_json: serde_json::Value =
        serde_json::from_slice(&initial_status.stdout).expect("stopped status json");
    assert_eq!(initial_json["running"], serde_json::json!(false));
    assert_eq!(initial_json["profile"], serde_json::json!("default"));

    let started = fixture.run_cli(&["daemon", "start"]);
    assert!(
        started.status.success(),
        "start failed: {}",
        String::from_utf8_lossy(&started.stderr)
    );
    let started_json: serde_json::Value =
        serde_json::from_slice(&started.stdout).expect("start json");
    let pid = u32::try_from(started_json["pid"].as_u64().expect("pid")).expect("pid u32");
    let port = u16::try_from(started_json["port"].as_u64().expect("port")).expect("port u16");
    assert_eq!(started_json["host"], "127.0.0.1");
    assert_eq!(started_json["url"], format!("http://127.0.0.1:{port}"));
    assert!(pid_alive(pid));

    let again = fixture.run_cli(&["daemon", "start"]);
    assert!(again.status.success());
    let again_json: serde_json::Value =
        serde_json::from_slice(&again.stdout).expect("second start json");
    assert_eq!(again_json["pid"], started_json["pid"]);
    assert_eq!(again_json["port"], started_json["port"]);

    let conflict = fixture.run_cli(&[
        "daemon",
        "start",
        "--port",
        &port.wrapping_add(1).to_string(),
    ]);
    assert_eq!(conflict.status.code(), Some(1));
    let conflict_err = String::from_utf8_lossy(&conflict.stderr);
    assert!(conflict_err.contains("already running"), "{conflict_err}");

    let live_status = fixture.run_cli(&["daemon", "status"]);
    assert!(live_status.status.success());
    let live_json: serde_json::Value =
        serde_json::from_slice(&live_status.stdout).expect("live status json");
    assert_eq!(live_json["running"], serde_json::json!(true));
    assert_eq!(live_json["ready"], serde_json::json!(true));
    assert_eq!(live_json["pid"], started_json["pid"]);
    assert_eq!(live_json["port"], started_json["port"]);

    let stopped = fixture.run_cli(&["daemon", "stop"]);
    assert!(
        stopped.status.success(),
        "stop failed: {}",
        String::from_utf8_lossy(&stopped.stderr)
    );
    let stopped_json: serde_json::Value =
        serde_json::from_slice(&stopped.stdout).expect("stop json");
    assert_eq!(stopped_json["stopped"], serde_json::json!(true));
    assert_eq!(stopped_json["pid"], started_json["pid"]);
    assert!(
        !fixture
            .runtime()
            .join("tinybrowser/default/daemon.json")
            .exists(),
        "daemon.json must be removed on clean stop"
    );

    let stopped_again = fixture.run_cli(&["daemon", "stop"]);
    assert!(stopped_again.status.success());
    let stopped_again_json: serde_json::Value =
        serde_json::from_slice(&stopped_again.stdout).expect("second stop json");
    assert_eq!(stopped_again_json["stopped"], serde_json::json!(false));

    let after_status = fixture.run_cli(&["daemon", "status"]);
    assert_eq!(after_status.status.code(), Some(1));
}

#[test]
fn bind_failure_is_reported_and_status_stays_ready_during_a_session() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    let fixture = Fixture::new("tinybrowser-control");

    let busy = TcpListener::bind(("127.0.0.1", 0)).expect("bind busy port");
    let busy_port = busy.local_addr().expect("busy addr").port();
    let failed = fixture.run_cli(&["daemon", "start", "--port", &busy_port.to_string()]);
    assert_eq!(failed.status.code(), Some(1));
    let failed_err = String::from_utf8_lossy(&failed.stderr);
    assert!(
        failed_err.contains("bind failed"),
        "expected structured bind error, got: {failed_err}"
    );
    drop(busy);

    let started = fixture.run_cli(&["daemon", "--profile", "start", "start"]);
    assert!(
        started.status.success(),
        "start with profile named 'start' failed: {}",
        String::from_utf8_lossy(&started.stderr)
    );
    let started_json: serde_json::Value =
        serde_json::from_slice(&started.stdout).expect("start json");
    assert_eq!(started_json["profile"], serde_json::json!("start"));
    let port = u16::try_from(started_json["port"].as_u64().expect("port")).expect("port u16");

    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect webdriver");
    stream
        .write_all(
            b"POST /session HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        )
        .expect("create session");
    let mut response = String::new();
    stream.read_to_string(&mut response).expect("read session");
    assert!(response.contains("sessionId"), "{response}");

    let status_out = fixture.run_cli(&["daemon", "status", "--profile", "start"]);
    assert!(
        status_out.status.success(),
        "daemon status must remain healthy while a WebDriver session is active: {}",
        String::from_utf8_lossy(&status_out.stdout)
    );
    let status_json: serde_json::Value =
        serde_json::from_slice(&status_out.stdout).expect("status json");
    assert_eq!(status_json["running"], serde_json::json!(true));
    assert_eq!(status_json["ready"], serde_json::json!(true));

    let stopped = fixture.run_cli(&["daemon", "stop", "--profile", "start"]);
    assert!(
        stopped.status.success(),
        "stop failed: {}",
        String::from_utf8_lossy(&stopped.stderr)
    );
}

#[test]
#[cfg(target_os = "linux")]
fn concurrent_starts_wait_for_the_profile_start_lock_and_spawn_one_daemon() {
    use std::fs::OpenOptions;

    let fixture = Fixture::new("tinybrowser-daemon-start-lock");
    let profile_dir = fixture.runtime().join("tinybrowser/default");
    std::fs::create_dir_all(&profile_dir).expect("profile runtime");
    let start_lock = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(profile_dir.join("start.lock"))
        .expect("start lock");
    start_lock.try_lock().expect("test holds the start lock");

    let mut first = spawn_cli(&fixture, &["daemon", "start"]);
    let mut second = spawn_cli(&fixture, &["daemon", "start"]);
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        first.try_wait().expect("first start").is_none(),
        "daemon start returned while another process held the startup lock"
    );
    assert!(
        second.try_wait().expect("second start").is_none(),
        "daemon start returned while another process held the startup lock"
    );
    assert!(
        daemon_processes(fixture.runtime()).is_empty(),
        "daemon start spawned a daemon before taking the startup lock"
    );
    assert!(!daemon_json(&fixture).exists());

    drop(start_lock);
    let first = first.wait_with_output().expect("first start output");
    let second = second.wait_with_output().expect("second start output");
    assert!(
        first.status.success(),
        "first start failed: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(
        second.status.success(),
        "second start failed: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    let first: serde_json::Value = serde_json::from_slice(&first.stdout).expect("first json");
    let second: serde_json::Value = serde_json::from_slice(&second.stdout).expect("second json");
    assert_eq!(first["pid"], second["pid"]);
    assert_eq!(daemon_processes(fixture.runtime()).len(), 1);
}

#[test]
#[cfg(target_os = "linux")]
fn stop_escalates_to_sigkill_when_the_daemon_ignores_shutdown() {
    let fixture = Fixture::new("tinybrowser-daemon-wedged");
    let started = fixture.run_cli(&["daemon", "start"]);
    assert!(
        started.status.success(),
        "start failed: {}",
        String::from_utf8_lossy(&started.stderr)
    );
    let started: serde_json::Value = serde_json::from_slice(&started.stdout).expect("start json");
    let pid = u32::try_from(started["pid"].as_u64().expect("pid")).expect("pid u32");

    let stopped = Command::new("kill")
        .args(["-STOP", &pid.to_string()])
        .status()
        .expect("SIGSTOP daemon");
    assert!(stopped.success(), "SIGSTOP {pid}");
    std::thread::sleep(Duration::from_millis(100));

    let stop = fixture.run_cli(&["daemon", "stop"]);
    assert!(
        stop.status.success(),
        "stop failed to escalate: {}",
        String::from_utf8_lossy(&stop.stderr)
    );
    wait_for_pid_exit(pid, Duration::from_secs(5));
    assert!(!daemon_json(&fixture).exists());
}

#[test]
#[cfg(target_os = "linux")]
fn crashed_daemon_status_is_distinct_and_start_recovers() {
    let fixture = Fixture::new("tinybrowser-daemon-crash");
    let started = fixture.run_cli(&["daemon", "start"]);
    assert!(
        started.status.success(),
        "start failed: {}",
        String::from_utf8_lossy(&started.stderr)
    );
    let started: serde_json::Value = serde_json::from_slice(&started.stdout).expect("start json");
    let crashed_pid = u32::try_from(started["pid"].as_u64().expect("pid")).expect("pid u32");

    let killed = Command::new("kill")
        .args(["-9", &crashed_pid.to_string()])
        .status()
        .expect("SIGKILL daemon");
    assert!(killed.success(), "SIGKILL {crashed_pid}");
    wait_for_pid_exit(crashed_pid, Duration::from_secs(5));

    let status = fixture.run_cli(&["daemon", "status"]);
    assert_eq!(status.status.code(), Some(1));
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).expect("status json");
    assert_eq!(status["running"], serde_json::json!(false));
    assert_eq!(status["state"], serde_json::json!("crashed"));
    assert_eq!(status["pid"].as_u64(), Some(u64::from(crashed_pid)));
    let crash_log = status["crash_log"].as_str().expect("crash log path");
    assert!(Path::new(crash_log).exists(), "{crash_log} must exist");
    assert!(
        daemon_json(&fixture).exists(),
        "status must keep crash evidence"
    );

    let recovered = fixture.run_cli(&["daemon", "start"]);
    assert!(
        recovered.status.success(),
        "start did not recover: {}",
        String::from_utf8_lossy(&recovered.stderr)
    );
    let recovered: serde_json::Value =
        serde_json::from_slice(&recovered.stdout).expect("recovered json");
    let recovered_pid = u32::try_from(recovered["pid"].as_u64().expect("pid")).expect("pid u32");
    assert_ne!(recovered_pid, crashed_pid);
    assert!(pid_alive(recovered_pid));

    let live = fixture.run_cli(&["daemon", "status"]);
    assert!(live.status.success());
    let live: serde_json::Value = serde_json::from_slice(&live.stdout).expect("live json");
    assert_eq!(live["state"], serde_json::json!("running"));
    assert_eq!(live["pid"].as_u64(), Some(u64::from(recovered_pid)));
}
