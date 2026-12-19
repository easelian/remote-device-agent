use super::*;
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::post,
};
use std::sync::atomic::{AtomicUsize, Ordering};

fn settings(server: Value) -> crate::error::Result<Option<Settings>> {
    Settings::parse(
        Some(&json!({"enabled":true,"mcpServers":{"svc":server}})),
        false,
    )
}

#[test]
fn private_policy_is_explicit_and_fail_closed() {
    assert!(Settings::parse(None, false).unwrap().is_none());
    assert!(
        Settings::parse(Some(&json!({"enabled":false})), false)
            .unwrap()
            .is_none()
    );
    for raw in [
        json!({"command":"relative","allow_tools":["sum"]}),
        json!({"url":"http://example.org/mcp","allow_tools":["sum"]}),
        json!({"url":"http://127.0.0.1/mcp?auth=foo","allow_tools":["sum"]}),
        json!({"url":"http://127.0.0.1/mcp","command":"/bin/sample","allow_tools":["sum"]}),
        json!({"url":"http://127.0.0.1/mcp","allow_tools":[]}),
        json!({"url":"http://127.0.0.1/mcp","allow_tools":["*"]}),
        json!({"url":"http://127.0.0.1/mcp","allow_tools":["sum"],"env":{}}),
    ] {
        assert!(settings(raw).is_err());
    }
    assert!(
        Settings::parse(
            Some(&json!({"enabled":true,"mcpServers":{"sample":{
        "command":"/bin/sample","allow_tools":["sum"]}}})),
            true
        )
        .is_err()
    );
}

#[tokio::test]
async fn export_check_releases_a_stalled_catalog_before_the_web_timeout() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/mcp",
        post(|Json(msg): Json<Value>| async move {
            if msg["method"] == "tools/list" {
                // Advance virtual time only after the real handshake.
                tokio::time::pause();
                return std::future::pending().await;
            }
            assert_eq!(msg["method"], "server/discover");
            Json(json!({"jsonrpc":"2.0","id":msg["id"],"result":{"capabilities":{"tools":{}}}}))
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let config = settings(json!({"url":url,"allow_tools":["test"]}))
        .unwrap()
        .unwrap();
    let manager = Manager::new(&config, None).unwrap();
    let check = json!({"server":"svc","revision":manager.settings(false)["revision"]});
    let start = tokio::time::Instant::now();
    let deadline = Instant::now() + Duration::from_secs(30);
    assert_eq!(
        manager.run("check_mcp_export", &check, deadline).await,
        Err(Fault::TIMEOUT)
    );
    assert!(start.elapsed() < Duration::from_secs(10));
    let state = manager.endpoints["svc"].state.try_lock().unwrap();
    assert!(state.session.is_none());
    task.abort();
}

#[tokio::test]
async fn legacy_http_session_sse_cache_allowlist_and_timeout() {
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let app=Router::new().route("/mcp",post(move |headers:HeaderMap,Json(msg):Json<Value>|{
        let counter=counter.clone();
        async move{
            counter.fetch_add(1,Ordering::SeqCst);
            let id=&msg["id"];
            let reply=|result:Value|json!({"jsonrpc":"2.0","id":id,"result":result});
            let method=msg["method"].as_str().unwrap();
            if method=="server/discover" {
                assert_eq!(headers["mcp-method"],"server/discover");
                return StatusCode::BAD_REQUEST.into_response();
            }
            if method=="initialize" {
                return ([("mcp-session-id","local-test")],Json(reply(json!({
                    "protocolVersion":"2025-06-18","capabilities":{"tools":{}}
                })))).into_response();
            }
            assert_eq!(headers["mcp-session-id"],"local-test");
            assert_eq!(headers["mcp-protocol-version"],"2025-06-18");
            match method{
                "notifications/initialized"=>StatusCode::ACCEPTED.into_response(),
                "tools/list"=>{
                    let schema=json!({"type":"object"});
                    let data=if msg["params"]["cursor"]=="next" {
                        json!({"tools":[{"name":"test","inputSchema":schema}]})
                    }else{
                        json!({"tools":[{"name":"deny","inputSchema":schema}],"nextCursor":"next"})
                    };
                    Json(reply(data)).into_response()
                }
                "tools/call"=>{
                    assert_eq!(msg["params"]["name"],"test");
                    if msg["params"]["arguments"]["wait"]==true {
                        // Expire the call only once it has reached the server.
                        // Cold discovery may itself exceed 250 ms on a busy runner.
                        tokio::time::pause();
                        tokio::time::advance(Duration::from_secs(11)).await;
                        std::future::pending::<()>().await;
                    }
                    let data=reply(json!({"content":[{"type":"text","text":"ok"}],"isError":false,"_meta":{"opaque":"local"}}));
                    ([("content-type","text/event-stream")],format!(": ping\r\n\r\nevent: message\r\ndata: {data}\r\n\r\n")).into_response()
                }
                _=>panic!("unexpected request")
            }
        }
    }));
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let manager = Manager::new(
        &settings(json!({"url":url,"allow_tools":["test"]}))
            .unwrap()
            .unwrap(),
        None,
    )
    .unwrap();
    let until = || Instant::now() + Duration::from_secs(3);
    let list = json!({"server":"svc"});
    manager
        .run("list_mcp_servers", &json!({}), until())
        .await
        .unwrap();
    assert_eq!(
        manager
            .run(
                "call_mcp_tool",
                &json!({"server":"svc","tool":"deny","arguments":{}}),
                until()
            )
            .await,
        Err(Fault::DENIED)
    );
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    let endpoint = &manager.endpoints["svc"];
    assert_eq!(endpoint.status(), "pending");
    assert!(endpoint.state.try_lock().unwrap().timer.is_none());

    let revision = manager.settings(false)["revision"].clone();
    let check = json!({"server":"svc","revision":revision});
    let report = manager
        .run("check_mcp_export", &check, until())
        .await
        .unwrap();
    assert_eq!(
        report,
        json!({"server":"svc","revision":revision,"available":["test"]})
    );
    // A deliberate cold check returns both pages and drops its session.
    assert_eq!(requests.load(Ordering::SeqCst), 5);
    assert!(endpoint.state.try_lock().unwrap().session.is_none());
    let cached = manager.run("list_mcp_tools", &list, until()).await.unwrap();
    assert_eq!(
        cached,
        json!({"catalog":"ready","tools":[{"name":"test","inputSchema":{"type":"object"}}],"next_offset":null})
    );
    assert_eq!(
        manager.run("check_mcp_export", &check, until()).await,
        Err(Fault::BUSY)
    );
    assert_eq!(requests.load(Ordering::SeqCst), 5);

    let mut params = json!({"server":"svc","tool":"test","arguments":{}});
    let result = manager
        .run("call_mcp_tool", &params, until())
        .await
        .unwrap();
    assert_eq!(result["result"]["content"][0]["text"], "ok");
    assert!(result["result"].get("_meta").is_none());
    assert_eq!(requests.load(Ordering::SeqCst), 11);
    let cached = manager.run("list_mcp_tools", &list, until()).await.unwrap();
    // Reads are independent of the session lock, even while an operation is busy.
    let held = endpoint.state.lock().await;
    assert_eq!(
        manager.run("list_mcp_tools", &list, until()).await.unwrap(),
        cached
    );
    assert_eq!(
        manager
            .run(
                "call_mcp_tool",
                &params,
                Instant::now() + Duration::from_millis(10)
            )
            .await,
        Err(Fault::TIMEOUT)
    );
    assert_eq!(requests.load(Ordering::SeqCst), 11);
    drop(held);

    tokio::time::pause();
    tokio::time::advance(IDLE - Duration::from_secs(1)).await;
    assert_eq!(
        manager.run("list_mcp_tools", &list, until()).await.unwrap(),
        cached
    );
    assert!(endpoint.state.lock().await.session.is_some());
    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::task::yield_now().await;
    assert!(endpoint.state.lock().await.session.is_none());
    tokio::time::resume();
    assert_eq!(
        manager.run("list_mcp_tools", &list, until()).await.unwrap(),
        cached
    );
    assert_eq!(requests.load(Ordering::SeqCst), 11);
    params["arguments"]["wait"] = true.into();
    let fail = manager
        .run(
            "call_mcp_tool",
            &params,
            Instant::now() + Duration::from_secs(10),
        )
        .await
        .unwrap_err();
    tokio::time::resume();
    assert_eq!(fail.code, Fault::TIMEOUT.code);
    assert_eq!(fail.state, "unknown");
    assert_eq!(
        manager.run("call_mcp_tool", &params, until()).await,
        Err(Fault::BUSY)
    );
    assert_eq!(endpoint.status(), "stale");
    assert_eq!(
        manager.run("list_mcp_tools", &list, until()).await,
        Err(Fault::BUSY)
    );
    assert_eq!(requests.load(Ordering::SeqCst), 17);
    manager.close();
    assert_eq!(
        manager.run("list_mcp_tools", &list, until()).await,
        Err(Fault::BUSY)
    );
    task.abort();
}

#[cfg(any(unix, all(windows, feature = "experimental-windows-private-storage")))]
#[tokio::test]
async fn owner_settings_survive_restart_and_only_narrow_local_access() {
    let dir = std::env::temp_dir().join(crate::random::hex_token::<16>().unwrap());
    crate::storage::create_private_dir(&dir).unwrap();
    let config = dir.join("agent.json");
    let policy = settings(json!({"url":"http://127.0.0.1:1/private","allow_tools":["a","b"]}))
        .unwrap()
        .unwrap();
    let open = || Manager::new(&policy, Some(&config)).unwrap();
    let manager = open();
    let until = || Instant::now() + Duration::from_secs(3);
    let before = manager.settings(true);
    assert!(!before.to_string().contains("private"));
    assert_eq!(before["services"][0]["grant_mode"], "allowlist");
    let mut edit =
        json!({"server":"svc","revision":before["revision"],"enabled":true,"allowed":["outside"]});
    assert_eq!(manager.change(&edit, until()), Err(Fault::DENIED));
    edit["allowed"] = json!(["a", "a"]);
    assert_eq!(manager.change(&edit, until()), Err(Fault::INVALID));
    // Saving all tools pins the selection even though nothing looks different.
    edit["allowed"] = json!(["a", "b"]);
    let pinned = manager.change(&edit, until()).unwrap();
    assert_eq!(pinned["services"][0]["grant_mode"], "selection");
    assert_eq!(pinned["services"][0]["allowed"], json!(["a", "b"]));
    assert_eq!(
        open().settings(true)["services"][0]["grant_mode"],
        "selection"
    );
    edit["revision"] = pinned["revision"].clone();
    edit["allowed"] = json!(["a"]);
    let held = manager.endpoints["svc"].state.lock().await;
    assert_eq!(manager.change(&edit, until()), Err(Fault::BUSY));
    drop(held);
    let view = catalog::Discovery {
        tools: Some(Arc::new(BTreeMap::from([
            ("a".to_string(), json!({"name":"a","inputSchema":{}})),
            ("b".to_string(), json!({"name":"b","inputSchema":{}})),
        ]))),
        expires: Some(Instant::now() + TTL),
        ..Default::default()
    };
    *manager.endpoints["svc"].catalog.write().unwrap() = view;
    let page = json!({"server":"svc","limit":1});
    let first = manager.run("list_mcp_tools", &page, until()).await.unwrap();
    assert_eq!(
        first,
        json!({"catalog":"ready","tools":[{"name":"a","inputSchema":{}}],"next_offset":1})
    );
    let second = manager
        .run(
            "list_mcp_tools",
            &json!({"server":"svc","offset":1}),
            until(),
        )
        .await
        .unwrap();
    assert_eq!(second["tools"], json!([{"name":"b","inputSchema":{}}]));
    let saved = manager.change(&edit, until()).unwrap();
    let filtered = manager.run("list_mcp_tools", &page, until()).await.unwrap();
    assert_eq!(
        filtered,
        json!({"catalog":"ready","tools":[{"name":"a","inputSchema":{}}],"next_offset":null})
    );
    assert_eq!(saved["services"][0]["allowed"], json!(["a"]));
    assert_eq!(saved["services"][0]["grant_mode"], "selection");
    assert_eq!(
        manager.change(&edit, until()).unwrap_err().code,
        "operation_conflict"
    );
    drop(manager);
    let manager = open();
    assert_eq!(manager.settings(true)["services"], saved["services"]);
    assert_eq!(manager.endpoints["svc"].status(), "pending");
    let changed = settings(json!({"url":"http://127.0.0.1:2/private","allow_tools":["a","b"]}))
        .unwrap()
        .unwrap();
    let replacement = Manager::new(&changed, Some(&config)).unwrap();
    let review = &replacement.settings(true)["services"][0];
    assert_eq!(review["enabled"], false);
    assert_eq!(review["grant_mode"], "review_required");
    assert_eq!(review["allowed"], json!([]));
    assert_eq!(
        replacement.run("list_mcp_tools", &page, until()).await,
        Err(Fault::DENIED)
    );
    let rebound = Manager::open(&policy, Some(&config), Events::new("new-device")).unwrap();
    assert_eq!(
        rebound.run("list_mcp_tools", &page, until()).await,
        Err(Fault::DENIED)
    );
    assert_eq!(
        manager.change(&edit, until()).unwrap_err().code,
        "operation_conflict"
    );
    let denied = json!({"server":"svc","tool":"b","arguments":{}});
    assert_eq!(
        manager.run("call_mcp_tool", &denied, until()).await,
        Err(Fault::DENIED)
    );
    edit["revision"] = manager.settings(true)["revision"].clone();
    edit["enabled"] = json!(false);
    manager.change(&edit, until()).unwrap();
    assert_eq!(
        manager
            .run("list_mcp_servers", &json!({}), until())
            .await
            .unwrap()["servers"],
        json!([])
    );
    assert_eq!(
        manager
            .run("list_mcp_tools", &json!({"server":"svc"}), until())
            .await,
        Err(Fault::DENIED)
    );
    drop(manager);
    assert!(
        !open().settings(true)["services"][0]["enabled"]
            .as_bool()
            .unwrap()
    );
    // Local policy changes must take precedence over saved web selections.
    let changed = settings(json!({"url":"http://127.0.0.1:1/private","allow_tools":["b","c"]}))
        .unwrap()
        .unwrap();
    let narrowed = Manager::new(&changed, Some(&config)).unwrap();
    let updated = narrowed.settings(false);
    assert_eq!(updated["services"][0]["allowed"], json!([]));
    assert_eq!(updated["writable"], false);
    let path = &dir.join("agent.json.mcp-access.json");
    // A pre-fingerprint grant cannot authorize an unknown command. Editing
    // another service must not silently erase that saved selection.
    let legacy = json!({"svc":{"enabled":true,"allowed":["a"]}});
    crate::storage::write_private_replace(path, &serde_json::to_vec(&legacy).unwrap()).unwrap();
    let mut both = policy.clone();
    both.servers
        .insert("other".into(), policy.servers["svc"].clone());
    let manager = Manager::new(&both, Some(&config)).unwrap();
    assert_eq!(
        manager.run("list_mcp_tools", &page, until()).await,
        Err(Fault::DENIED)
    );
    manager.change(&json!({"server":"other","allowed":[],"enabled":false,"revision":manager.settings(true)["revision"]}),until()).unwrap();
    let saved: Value =
        serde_json::from_slice(&crate::storage::read_private(path).unwrap()).unwrap();
    assert_eq!(saved["svc"], legacy["svc"]);
    assert!(!saved.to_string().contains("127.0.0.1"));
    crate::storage::write_private_replace(path, b"{").unwrap();
    assert!(Manager::new(&policy, Some(&config)).is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

// This fixture exits normally after each invocation. A new service process
// returns a different input schema for the same permitted tool name.
#[cfg(unix)]
#[tokio::test]
async fn stdio_exit_needs_a_live_schema_and_never_replays() {
    use std::fs;
    let dir = std::env::temp_dir().join(crate::random::hex_token::<16>().unwrap());
    crate::storage::create_private_dir(&dir).unwrap();
    let log = dir.join("methods");
    let script = r#"
        echo start >> "$1"
        read -r line || exit 1
        echo '{"jsonrpc":"2.0","id":1,"result":{"capabilities":{"tools":{}}}}'
        read -r line || exit 1
        kind=integer
        if test -e "$1.changed"; then kind=string; fi
        printf '{"jsonrpc":"2.0","id":2,"result":{"ttlMs":60000,"cacheScope":"private","tools":[{"name":"double","inputSchema":{"type":"object","properties":{"value":{"type":"%s"}}}}]}}\n' "$kind"
        read -r line || exit 1
        echo call >> "$1"
        echo '{"jsonrpc":"2.0","id":3,"result":{"content":[]}}'
    "#;
    let policy=settings(json!({"command":"/bin/sh","args":["-c",script,"fixture",log],"allow_tools":["double","missing"]})).unwrap().unwrap();
    let mut manager = Manager::new(&policy, None).unwrap();
    let until = || Instant::now() + Duration::from_secs(3);
    let list = json!({"server":"svc"});
    let mut invoke = json!({"server":"svc","tool":"double","arguments":{"value":3}});
    assert_eq!(
        manager
            .run("list_mcp_servers", &json!({}), until())
            .await
            .unwrap()["servers"][0]["catalog"],
        "pending"
    );
    assert!(!log.exists());
    manager
        .run("call_mcp_tool", &invoke, until())
        .await
        .unwrap();
    let snapshot = manager.run("list_mcp_tools", &list, until()).await.unwrap();
    assert_eq!(snapshot["tools"].as_array().unwrap().len(), 1);
    assert_eq!(
        snapshot["tools"][0]["inputSchema"]["properties"]["value"]["type"],
        "integer"
    );
    // Reap the finished child while leaving its old session in the manager.
    tokio::time::timeout(Duration::from_secs(2), async {
        while !manager.endpoints["svc"]
            .state
            .lock()
            .await
            .session
            .as_mut()
            .unwrap()
            .conn
            .exited()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    fs::write(log.with_extension("changed"), "").unwrap();
    assert_eq!(
        manager.run("list_mcp_tools", &list, until()).await.unwrap(),
        snapshot
    );
    assert_eq!(fs::read_to_string(&log).unwrap(), "start\ncall\n");
    let drift = manager
        .run("call_mcp_tool", &invoke, until())
        .await
        .unwrap_err();
    assert_eq!(drift.state, "not_sent");
    assert!(drift.message.contains("schema changed"));
    assert_eq!(fs::read_to_string(&log).unwrap(), "start\ncall\nstart\n");
    invoke["arguments"]["value"] = json!("3");
    manager
        .run("call_mcp_tool", &invoke, until())
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        "start\ncall\nstart\ncall\n"
    );
    let updated = settings(json!({"url":"http://127.0.0.1:1/mcp","allow_tools":["double"]}))
        .unwrap()
        .unwrap();
    assert!(manager.reconfigure(&updated).unwrap());
    assert_eq!(manager.endpoints["svc"].status(), "pending");
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn failed_refresh_never_publishes_a_partial_catalog() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let requests = count.clone();
    let app = Router::new().route(
        "/mcp",
        post(move |Json(msg): Json<Value>| {
            let n = requests.fetch_add(1, Ordering::SeqCst);
            async move {
                let data = match msg["method"].as_str().unwrap() {
                    "server/discover" => json!({"capabilities":{"tools":{}}}),
                    "tools/list" if n == 1 => {
                        json!({"tools":[{"name":"original","inputSchema":{}}]})
                    }
                    "tools/list" if !msg["params"]["cursor"].is_string() => {
                        json!({"tools":[{"name":"partial","inputSchema":{}}],"nextCursor":"page2"})
                    }
                    "tools/list" => json!({"tools":[{"name":"partial","inputSchema":{}}]}),
                    "tools/call" => json!({"content":[]}),
                    _ => panic!("unexpected method"),
                };
                Json(json!({"jsonrpc":"2.0","id":msg["id"],"result":data}))
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let policy = settings(json!({"url":url,"allow_tools":["original","partial"]}))
        .unwrap()
        .unwrap();
    let manager = Manager::new(&policy, None).unwrap();
    let until = || Instant::now() + Duration::from_secs(3);
    let args = json!({"server":"svc","tool":"original","arguments":{}});
    manager.run("call_mcp_tool", &args, until()).await.unwrap();
    let check = json!({"server":"svc","revision":manager.settings(false)["revision"]});
    assert_eq!(
        manager.run("check_mcp_export", &check, until()).await,
        Err(Fault::PROTOCOL)
    );
    let endpoint = &manager.endpoints["svc"];
    assert_eq!(endpoint.status(), "stale");
    assert_eq!(
        manager
            .run("list_mcp_tools", &json!({"server":"svc"}), until())
            .await,
        Err(Fault::BUSY)
    );
    let saved = endpoint.catalog.read().unwrap().tools.clone().unwrap();
    assert_eq!(saved.len(), 1);
    assert!(saved.contains_key("original"));
    assert_eq!(count.load(Ordering::SeqCst), 5);
    assert!(
        manager.endpoints["svc"]
            .state
            .try_lock()
            .unwrap()
            .session
            .is_none()
    );
    task.abort();
}

#[tokio::test]
async fn paged_hints_are_scoped_and_never_extend_an_earlier_expiry() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let lists = count.clone();
    let app=Router::new().route("/mcp",post(move |Json(msg):Json<Value>|{
        let seq=lists.clone();
        async move {
            let result=if msg["method"]=="server/discover" {
                json!({"capabilities":{"tools":{}}})
            }else{
                let n=seq.fetch_add(1,Ordering::SeqCst);
                if msg["params"]["cursor"]=="second"{
                    json!({"ttlMs":60000,"cacheScope":if n==3 {"public"} else {"private"},"tools":[]})
                }else{
                    json!({"ttlMs":0,"cacheScope":"private","nextCursor":"second","tools":[
                        {"name":"allowed","inputSchema":{},"_meta":{"token":"hidden"},
                         "annotations":{"readOnlyHint":true,"private":"hidden"}},
                        {"name":"excluded","inputSchema":{}}
                    ]})
                }
            };
            Json(json!({"jsonrpc":"2.0","id":msg["id"],"result":result}))
        }
    }));
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let policy = settings(json!({"url":url,"allow_tools":["allowed"]}))
        .unwrap()
        .unwrap();
    let manager = Manager::new(&policy, None).unwrap();
    let list = json!({"server":"svc"});
    let until = || Instant::now() + Duration::from_secs(2);
    let page = manager.run("list_mcp_tools", &list, until()).await.unwrap();
    assert_eq!(
        page["tools"],
        json!([{"name":"allowed","inputSchema":{},"annotations":{"readOnlyHint":true}}])
    );
    assert_eq!(manager.endpoints["svc"].status(), "stale");
    assert_eq!(
        manager.run("list_mcp_tools", &list, until()).await,
        Err(Fault::PROTOCOL)
    );
    assert_eq!(count.load(Ordering::SeqCst), 4);
    task.abort();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn stdio_cleanup_escalates_only_after_eof_and_reaps_children() {
    let dir = std::env::temp_dir().join(crate::random::hex_token::<16>().unwrap());
    crate::storage::create_private_dir(&dir).unwrap();
    let script = r#"
        echo $$ > "$1"
        trap 'echo term >> "$1"; exit 0' TERM
        read -r line || exit 1
        echo '{"jsonrpc":"2.0","id":1,"result":{"capabilities":{"tools":{}}}}'
        read -r line || exit 1
        echo '{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}'
        read -r line || echo eof >> "$1"
        case "$2" in
            graceful) exit 0 ;;
            terminate) while :; do sleep 0.05; done ;;
            kill) trap '' TERM; exec sleep 15 ;;
        esac
    "#;
    for mode in ["graceful", "terminate", "kill"] {
        let log = dir.join(mode);
        let policy=settings(json!({"command":"/bin/sh","args":["-c",script,"test",log,mode],"allow_tools":["test"]})).unwrap().unwrap();
        let manager = Manager::new(&policy, None).unwrap();
        manager
            .run(
                "list_mcp_tools",
                &json!({"server":"svc"}),
                Instant::now() + Duration::from_secs(2),
            )
            .await
            .unwrap();
        manager.close();
        tokio::time::timeout(Duration::from_secs(3), manager.events.children.closed())
            .await
            .unwrap();
        let events = std::fs::read_to_string(log).unwrap();
        let mut lines = events.lines();
        let pid = lines.next().unwrap();
        assert_eq!(lines.next(), Some("eof"));
        assert_eq!(lines.next(), (mode == "terminate").then_some("term"));
        assert!(!Path::new("/proc").join(pid).exists());
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(any(unix, all(windows, feature = "experimental-windows-private-storage")))]
#[test]
fn failed_permission_write_reconciles_pre_and_post_rename_state() {
    let dir = std::env::temp_dir().join(crate::random::hex_token::<16>().unwrap());
    crate::storage::create_private_dir(&dir).unwrap();
    let config = dir.join("agent.json");
    let policy = settings(json!({"url":"http://127.0.0.1:1/mcp","allow_tools":["test"]}))
        .unwrap()
        .unwrap();
    let open = || Manager::new(&policy, Some(&config)).unwrap();
    let m = open();
    let edit = |enabled| json!({"server":"svc","revision":m.settings(true)["revision"],"enabled":enabled,"allowed":["test"]});
    let until = || Instant::now() + Duration::from_secs(5);
    m.change(&edit(true), until()).unwrap();
    let unchanged = m.settings(true);
    assert_eq!(
        m.change_with(&edit(false), until(), |_, _| Err(
            crate::error::Error::message("before rename")
        )),
        Err(Fault::IO)
    );
    assert_eq!(m.settings(true), unchanged);
    let failed = m
        .change_with(&edit(false), until(), |path, data| {
            crate::storage::write_private_replace(path, data)?;
            Err(crate::error::Error::message("directory sync failed"))
        })
        .unwrap_err();
    assert_eq!(failed.state, "unknown");
    assert_eq!(m.settings(true)["services"][0]["enabled"], false);
    assert_eq!(
        open().settings(true)["services"],
        m.settings(true)["services"]
    );
    assert_ne!(unchanged["revision"], m.settings(true)["revision"]);
    m.change(&edit(true), until()).unwrap();
    let _ = m
        .change_with(&edit(false), until(), |path, _| {
            crate::storage::write_private_replace(path, b"{")?;
            Err(crate::error::Error::message("unreadable selection"))
        })
        .unwrap_err();
    assert_eq!(m.settings(true)["services"][0]["enabled"], false);
    std::fs::remove_dir_all(dir).unwrap();
}
