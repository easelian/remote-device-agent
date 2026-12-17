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
                    if msg["params"]["arguments"]["wait"]==true {tokio::time::sleep(Duration::from_secs(10)).await;}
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
    );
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
    for _ in 0..2 {
        let result = manager.run("list_mcp_tools", &list, until()).await.unwrap();
        assert_eq!(result["tools"].as_array().unwrap().len(), 1);
        assert_eq!(result["tools"][0]["name"], "test");
    }
    assert_eq!(requests.load(Ordering::SeqCst), 5);
    let mut params = json!({"server":"svc","tool":"test","arguments":{}});
    let result = manager
        .run("call_mcp_tool", &params, until())
        .await
        .unwrap();
    assert_eq!(result["result"]["content"][0]["text"], "ok");
    assert!(result["result"].get("_meta").is_none());
    // A contended service refuses work without consuming another socket.
    let endpoint = &manager.endpoints["svc"];
    let held = endpoint.state.lock().await;
    assert_eq!(
        manager.run("list_mcp_tools", &list, until()).await,
        Err(Fault::BUSY)
    );
    drop(held);
    tokio::time::pause();
    tokio::time::advance(IDLE + Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    assert!(endpoint.state.lock().await.session.is_none());
    tokio::time::resume();
    manager.run("list_mcp_tools", &list, until()).await.unwrap();
    assert_eq!(requests.load(Ordering::SeqCst), 11);
    params["arguments"]["wait"] = true.into();
    let fail = manager
        .run(
            "call_mcp_tool",
            &params,
            Instant::now() + Duration::from_millis(200),
        )
        .await
        .unwrap_err();
    assert_eq!(fail.state, "unknown");
    assert_eq!(
        manager.run("list_mcp_tools", &list, until()).await,
        Err(Fault::BUSY)
    );
    assert_eq!(requests.load(Ordering::SeqCst), 12);
    manager.close();
    task.abort();
}
