#![cfg(target_os = "linux")]

#[path = "support/binding.rs"]
mod binding;
#[path = "support/initial_binary.rs"]
mod initial_binary;

use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn waiting_for_pairing_does_not_create_one_scheduler_thread_per_cpu() {
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "rdh-thread-bound-{}",
        rdh_agent::random::hex_token::<8>().unwrap()
    )));
    fs::create_dir(&fixture.0).unwrap();
    fs::set_permissions(&fixture.0, fs::Permissions::from_mode(0o700)).unwrap();
    for name in ["home", "work", "empty"] {
        fs::create_dir(fixture.0.join(name)).unwrap();
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    let config = binding::seed(
        &fixture.0.join("config"),
        &server,
        serde_json::json!({"work":fixture.0.join("work")}),
        "fixture-token-012345678901234567890123456789",
        serde_json::json!({"device_id":"fixture-device","device_code":"fixture-code","user_code":"TEST","verification_uri_complete":format!("{server}/auth/pair?code=TEST"),"interval":3,"expires_in":600}),
    );
    let mut child = ChildGuard(
        Command::new(initial_binary::path())
            .env_clear()
            .env("PATH", fixture.0.join("empty"))
            .env("HOME", fixture.0.join("home"))
            .env("XDG_CONFIG_HOME", fixture.0.join("config"))
            .env("XDG_STATE_HOME", fixture.0.join("state"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    let _connection = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => panic!("local pairing listener failed: {error}"),
        }
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "Agent exited before pairing"
        );
        assert!(
            Instant::now() < deadline,
            "Agent did not reach the local listener"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        let status = fs::read_to_string(format!("/proc/{}/status", child.0.id())).unwrap();
        let caught = status
            .lines()
            .find_map(|line| line.strip_prefix("SigCgt:"))
            .and_then(|value| u64::from_str_radix(value.trim(), 16).ok())
            .unwrap_or(0);
        if caught & (1u64 << (libc::SIGTERM - 1)) != 0 {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "Agent did not install its shutdown handler"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let threads: usize = status
        .lines()
        .find_map(|line| line.strip_prefix("Threads:"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // Scheduler workers are capped at four; allow extra runtime helper threads.
    assert!(threads <= 8, "idle pairing spawned {threads} threads");
    // Exercise the live worker's command loop, then ensure a restored
    // command path still accepts the launcher's normal stop request.
    let mut updates = config.into_os_string();
    updates.push(".updates");
    let command = fs::read_dir(updates)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.join("parent").is_file())
        .unwrap()
        .join("command");
    rdh_agent::storage::write_private_replace(&command, b"{").unwrap();
    std::thread::sleep(Duration::from_millis(650));
    assert!(child.0.try_wait().unwrap().is_none());
    fs::remove_file(&command).unwrap();
    fs::create_dir(&command).unwrap();
    std::thread::sleep(Duration::from_millis(650));
    assert!(child.0.try_wait().unwrap().is_none());
    fs::remove_dir(&command).unwrap();
    assert_eq!(unsafe { libc::kill(child.0.id() as i32, libc::SIGTERM) }, 0);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            assert!(status.success(), "Agent did not stop cleanly");
            break;
        }
        assert!(Instant::now() < deadline, "Agent did not stop");
        std::thread::sleep(Duration::from_millis(10));
    }
}
