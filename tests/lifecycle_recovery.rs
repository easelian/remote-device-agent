//! Exercise crash recovery with the real CLI and isolated binding/state paths.
#![cfg(any(
    target_os = "linux",
    all(target_os = "macos", feature = "experimental-macos-install"),
    all(windows, feature = "experimental-windows-install")
))]
#[path = "support/initial_binary.rs"]
mod initial_binary;
#[cfg(windows)]
#[allow(dead_code)]
#[path = "support/windows.rs"]
mod windows;
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use rdh_agent::{
    config::{DEFAULT_SERVER, DeviceConfig, ProfilePaths, local_roots},
    storage,
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::process::{Child, Command};

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}
fn command(base: &Path) -> Command {
    let mut command = Command::new(initial_binary::path());
    command
        .env("XDG_CONFIG_HOME", base.join("config"))
        .env("XDG_STATE_HOME", base.join("state"))
        .env("XDG_CACHE_HOME", base.join("cache"))
        .env("NO_PROXY", "*")
        .env("no_proxy", "*")
        .env_remove("RDH_USE_ENV_PROXY")
        .env_remove("RDH_CA_BUNDLE")
        .env_remove("RDH_SERVER")
        .env_remove("RDH_INSTALL_DIR")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    command
}
async fn start(base: &Path, config: &Path, name: &str) -> Child {
    let path = base.join(format!("{name}.log"));
    let log = std::fs::File::create(&path).unwrap();
    let mut child = command(base)
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap();
    let pid = child.id().unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            assert!(
                child.try_wait().unwrap().is_none(),
                "{}",
                std::fs::read_to_string(&path).unwrap()
            );
            if let Ok(raw) = std::fs::read(sidecar(config, ".instance.json")) {
                let value: Value = serde_json::from_slice(&raw).unwrap();
                if value["pid"] == pid && value["status"]["state"] == "bound" {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Agent did not become bound");
    child
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crashed_binding_recovers_without_repair_and_unbind_keeps_its_intent() {
    let base = std::env::temp_dir().canonicalize().unwrap().join(format!(
        "rdh-lifecycle-{}",
        rdh_agent::random::hex_token::<12>().unwrap()
    ));
    #[cfg(unix)]
    storage::create_private_dir(&base).unwrap();
    #[cfg(windows)]
    windows::private_directory(&base);
    let fixture = Fixture(base.clone());
    let root = base.join("work");
    std::fs::create_dir(&root).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let allow = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let service = Router::new()
        .route(
            "/api/agent/unbind",
            post(
                |State(allow): State<std::sync::Arc<std::sync::atomic::AtomicBool>>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    assert_eq!(
                        headers["authorization"],
                        "Bearer isolated-lifecycle-token-for-native-tests-1234"
                    );
                    assert_eq!(body["device_id"], "lifecycle-device");
                    if !allow.load(std::sync::atomic::Ordering::Acquire) {
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({"error":"injected"})),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(json!({"device_id":"lifecycle-device","state":"unbound"})),
                    )
                },
            ),
        )
        .with_state(allow.clone());
    let server = tokio::spawn(async move { axum::serve(listener, service).await.unwrap() });
    let config = ProfilePaths::resolve(&base.join("config"), DEFAULT_SERVER, "default", None)
        .unwrap()
        .destination;
    storage::ensure_parent(&config).unwrap();
    DeviceConfig {
        gateway_url: origin,
        discovery_url: None,
        device_id: "lifecycle-device".into(),
        token: "isolated-lifecycle-token-for-native-tests-1234".into(),
        roots: local_roots(&[format!("work={}", root.display())]).unwrap(),
        allow_write: false,
        access_state: None,
        allow_shell: false,
        shell: if cfg!(windows) {
            "powershell.exe"
        } else {
            "/bin/sh"
        }
        .into(),
        max_processes: 1,
        max_process_seconds: 10,
    }
    .write_new(&config)
    .unwrap();
    let original = storage::read_private(&config).unwrap();
    #[cfg(target_os = "linux")]
    let browser_root = {
        let parent = config.parent().unwrap().join(".rdh-browser");
        let root = parent.join(
            &rdh_agent::config::sha256_hex(b"isolated-lifecycle-token-for-native-tests-1234")[..24],
        );
        for path in [
            &parent,
            &root,
            &root.join("profiles"),
            &root.join("artifacts"),
        ] {
            storage::create_private_dir(path).unwrap();
        }
        storage::write_private_replace(&root.join("profiles/test"), b"synthetic login state")
            .unwrap();
        storage::write_private_replace(&root.join("artifacts/test"), b"synthetic file").unwrap();
        root
    };
    let mut first = start(&base, &config, "first").await;
    first.kill().await.unwrap();
    first.wait().await.unwrap();
    assert!(sidecar(&config, ".rdh-lock").exists());
    let mut second = start(&base, &config, "restarted").await;
    let before = std::fs::read(sidecar(&config, ".rdh-lock").join("owner.json")).unwrap();
    let duplicate = tokio::time::timeout(Duration::from_secs(5), command(&base).output())
        .await
        .unwrap()
        .unwrap();
    assert!(duplicate.status.success());
    let summary = String::from_utf8_lossy(&duplicate.stdout);
    assert!(summary.contains("already running"));
    assert!(!summary.contains("instance_id"));
    assert_eq!(
        std::fs::read(sidecar(&config, ".rdh-lock").join("owner.json")).unwrap(),
        before
    );
    assert!(second.try_wait().unwrap().is_none());
    second.kill().await.unwrap();
    second.wait().await.unwrap();
    let mut record: Value =
        serde_json::from_slice(&std::fs::read(sidecar(&config, ".instance.json")).unwrap())
            .unwrap();
    record["pid"] = json!(std::process::id());
    record["started"] = json!("earlier-birth-of-reused-pid");
    storage::write_private_replace(
        &sidecar(&config, ".instance.json"),
        &serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    let mut third = start(&base, &config, "reused-pid").await;
    assert_eq!(storage::read_private(&config).unwrap(), original);
    let unbind = tokio::time::timeout(
        Duration::from_secs(8),
        command(&base).arg("unbind").output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!unbind.status.success());
    let stopped = tokio::time::timeout(Duration::from_secs(8), third.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(
        stopped.success(),
        "Agent exited with {stopped} after unbind:\n{}",
        std::fs::read_to_string(base.join("reused-pid.log")).unwrap()
    );
    let error = String::from_utf8_lossy(&unbind.stderr);
    assert!(error.contains("Hub revocation"), "{error}");
    assert!(!error.contains("shutdown is not confirmed"), "{error}");
    assert!(sidecar(&config, ".unbind.json").exists());
    assert_eq!(storage::read_private(&config).unwrap(), original);
    allow.store(true, std::sync::atomic::Ordering::Release);
    #[cfg(target_os = "linux")]
    {
        assert!(browser_root.join("profiles/test").exists());
        let mut live =
            rdh_agent::profile_lock::ProfileLocks::acquire(&[browser_root.with_extension("agent")])
                .unwrap();
        let blocked = tokio::time::timeout(
            Duration::from_secs(8),
            command(&base).arg("unbind").output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!blocked.status.success());
        assert!(String::from_utf8_lossy(&blocked.stderr).contains("browser data cleanup"));
        assert!(config.exists() && sidecar(&config, ".unbind.json").exists());
        assert!(browser_root.join("artifacts/test").exists());
        live.release().unwrap();
    }
    let completed = tokio::time::timeout(
        Duration::from_secs(8),
        command(&base).arg("unbind").output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        completed.status.success(),
        "{}",
        String::from_utf8_lossy(&completed.stderr)
    );
    assert!(
        !config.exists()
            && !sidecar(&config, ".unbind.json").exists()
            && !sidecar(&config, ".rdh-lock").exists()
    );
    #[cfg(target_os = "linux")]
    assert!(!browser_root.exists());
    server.abort();
    let _ = server.await;
    drop(fixture);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn live_activity_uses_terminal_defaults_and_never_echoes_payloads() {
    use futures_util::{SinkExt, StreamExt};
    use std::{fs::File, io::Read, os::fd::FromRawFd, process::Stdio};
    use tokio_tungstenite::{accept_async, tungstenite::Message};
    let base = std::env::temp_dir().canonicalize().unwrap().join(format!(
        "rdh-activity-{}",
        rdh_agent::random::hex_token::<12>().unwrap()
    ));
    storage::create_private_dir(&base).unwrap();
    let _fixture = Fixture(base.clone());
    let root = base.join("work");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("private-marker.txt"), "content-marker\x1b[2J").unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = ProfilePaths::resolve(&base.join("config"), DEFAULT_SERVER, "default", None)
        .unwrap()
        .destination;
    storage::ensure_parent(&config).unwrap();
    DeviceConfig::parse(json!({
        "gateway_url":format!("http://{}",listener.local_addr().unwrap()),"device_id":"activity-test",
        "token":"isolated-activity-test-token-123456789","roots":{"work":root},
        "allow_write":false,"allow_shell":false
    })).unwrap().write_new(&config).unwrap();
    for (tty, flag, visible, previews) in [
        (true, None, true, false),
        (true, None, true, true),
        (true, Some("--quiet"), false, false),
        (false, None, false, false),
        (false, Some("--debug"), true, false),
    ] {
        let mut cmd = command(&base);
        cmd.env("NO_COLOR", "1")
            .env("RDH_ACTIVITY_PREVIEWS", if previews { "1" } else { "0" })
            .env_remove("RDH_LOG_LEVEL")
            .env_remove("RDH_VERBOSE")
            .stdout(Stdio::null());
        if let Some(flag) = flag {
            cmd.arg(flag);
        }
        let trace = base.join("raw.jsonl");
        let tracing = flag == Some("--quiet");
        if tracing {
            cmd.arg("--trace").arg(&trace);
        }
        let mut expected = Vec::new();
        let mut master = None;
        if tty {
            let (mut a, mut b) = (-1, -1);
            // SAFETY: openpty initializes two independent owned fds on success.
            unsafe {
                assert_eq!(
                    libc::openpty(
                        &mut a,
                        &mut b,
                        std::ptr::null_mut(),
                        std::ptr::null(),
                        std::ptr::null()
                    ),
                    0
                );
                master = Some(File::from_raw_fd(a));
                cmd.stderr(File::from_raw_fd(b));
            }
        } else {
            cmd.stderr(Stdio::piped());
        }
        let child = cmd.spawn().unwrap();
        drop(cmd);
        tokio::time::timeout(Duration::from_secs(10),async{
            let mut ws=accept_async(listener.accept().await.unwrap().0).await.unwrap();
            let hello=ws.next().await.unwrap().unwrap();
            assert!(hello.to_text().unwrap().contains("hello"));
            ws.send(Message::Text(json!({"type":"ready","device_id":"activity-test"}).to_string().into())).await.unwrap();
            for (suffix,budget) in [("one",5000),("two",0)] {
                let req=json!({"type":"request","id":format!("private-marker-{suffix}"),"operation":"read_file","execution_budget_ms":budget,
                    "params":{"root":"work","path":"private-marker.txt"}});
                let raw=format!(" {}\n",serde_json::to_string_pretty(&req).unwrap());
                expected.push(("in",if budget==0 {"binary"} else {"text"},raw.clone()));
                let frame=if budget==0 {Message::Binary(raw.into_bytes().into())}else{Message::Text(raw.into())};
                ws.send(frame).await.unwrap();
                let reply=ws.next().await.unwrap().unwrap();
                expected.push(("out","text",reply.to_text().unwrap().to_owned()));
                let value:Value=serde_json::from_str(reply.to_text().unwrap()).unwrap();
                assert_eq!(value["id"],req["id"]);
                if budget==0 {assert_eq!(value["error_code"],"operation_timeout");}
                else {assert_eq!(value["result"]["content"],"content-marker\x1b[2J");}
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            // SAFETY: the spawned child is still owned and unreaped.
            assert_eq!(unsafe{libc::kill(child.id().unwrap() as i32,libc::SIGTERM)},0);
        }).await.unwrap();
        let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        if tracing {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&trace).unwrap().permissions().mode() & 0o777,
                0o600
            );
            let original = std::fs::read_to_string(&trace).unwrap();
            let events = original
                .lines()
                .map(|l| serde_json::from_str::<Value>(l).unwrap())
                .collect::<Vec<_>>();
            assert_eq!(events.len(), expected.len());
            for (event, (direction, frame, raw)) in events.iter().zip(expected) {
                assert_eq!(event["direction"], direction);
                assert_eq!(event["frame"], frame);
                assert_eq!(event["raw"], raw);
                assert!(event["ts_us"].is_u64());
            }
            let again = tokio::time::timeout(
                Duration::from_secs(5),
                command(&base).arg("--trace").arg(&trace).output(),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(!again.status.success());
            assert_eq!(std::fs::read_to_string(&trace).unwrap(), original);
        }
        let mut bytes = output.stderr;
        if let Some(mut master) = master {
            // The Linux PTY master returns EIO when the last slave closes.
            if let Err(e) = master.read_to_end(&mut bytes) {
                assert_eq!(e.raw_os_error(), Some(libc::EIO));
            }
        }
        let text = String::from_utf8(bytes).unwrap();
        assert!(output.status.success(), "{text}");
        assert!(!text.contains("content-marker") && !text.contains('\x1b'));
        assert!(!text.contains("private-marker-one") && !text.contains("private-marker-two"));
        assert_eq!(text.contains("private-marker.txt"), previews);
        assert_eq!(
            text.contains("     file  read       work:/private-marker.txt"),
            previews,
            "{text}"
        );
        assert_eq!(
            text.contains("#0001 response"),
            flag == Some("--debug"),
            "{text}"
        );
        assert_eq!(text.contains("operation_timeout"), visible, "{text}");
        assert_eq!(text.contains("execution_us="), flag == Some("--debug"));
        if visible {
            eprintln!("{text}");
        }
    }
}
