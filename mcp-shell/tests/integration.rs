//! Integration tests for mcp-shell.
//!
//! These spin up the same axum router that the binary serves, on an
//! ephemeral port, and then exercise the wire protocol the way the
//! official Python MCP client (`mcp.client.streamable_http`) does —
//! since that is what Open WebUI uses to talk to us.
//!
//! Wire-level expectations being asserted:
//!
//!   1. POST /mcp with `initialize` returns 200 (or 202) with an
//!      `Mcp-Session-Id` response header and an SSE event whose body
//!      is the JSON-RPC `initialize` result.
//!   2. POST /mcp with `notifications/initialized` returns 202.
//!   3. POST /mcp with `tools/list` (using the session id) returns the
//!      tool catalog.
//!   4. POST /mcp with `tools/call` for `run_command` actually runs
//!      bash and returns stdout/stderr/exit_code.
//!   5. DELETE /mcp returns 200 (NOT 202). Python's mcp client crashes
//!      its anyio runtime if the DELETE returns anything else, which
//!      cascades into "Failed to connect to MCP server X" for every
//!      subsequent registration.
//!   6. GET /healthz returns 200 "ok".

use std::time::Duration;

use futures_util::StreamExt;
use mcp_shell::build_app;
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

/// Spin up the axum app on 127.0.0.1:0 and return its base URL.
async fn spawn() -> (String, CancellationToken) {
    let cancel = CancellationToken::new();
    let app = build_app(cancel.child_token());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_cancel = cancel.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move { server_cancel.cancelled().await })
            .await;
    });
    // Give the listener one tokio yield to start accepting.
    tokio::task::yield_now().await;
    (format!("http://{addr}"), cancel)
}

/// Read the first SSE `data:` JSON payload out of a response body. The
/// official Python client buffers full events too; we mirror that.
async fn first_sse_json(resp: reqwest::Response) -> Value {
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        buf.extend_from_slice(&chunk.unwrap());
        if let Some(payload) = extract_sse_data(&buf) {
            return serde_json::from_str(&payload).expect("SSE data is JSON");
        }
    }
    panic!("stream ended before any data event arrived; got: {:?}", String::from_utf8_lossy(&buf));
}

/// Pull the first non-empty `data:` line out of an SSE byte buffer, or
/// None if a complete event hasn't arrived yet.
fn extract_sse_data(buf: &[u8]) -> Option<String> {
    let s = std::str::from_utf8(buf).ok()?;
    // SSE events are separated by blank lines.
    for event in s.split("\n\n") {
        for line in event.lines() {
            if let Some(rest) = line.strip_prefix("data:") {
                let trimmed = rest.trim_start();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    None
}

/// One full JSON-RPC roundtrip: POST a request, return (status, session_id_if_any, parsed_result).
async fn post_jsonrpc(
    client: &reqwest::Client,
    base: &str,
    body: Value,
    session: Option<&str>,
) -> (reqwest::StatusCode, Option<String>, Option<Value>) {
    let mut req = client
        .post(format!("{base}/mcp"))
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/json, text/event-stream");
    if let Some(sid) = session {
        req = req.header("Mcp-Session-Id", sid);
    }
    let resp = req.json(&body).send().await.unwrap();
    let status = resp.status();
    let sid = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|h| h.to_str().ok())
        .map(|s| s.to_string());
    let ct = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("")
        .to_string();
    let result = if status.is_success() {
        if ct.starts_with("text/event-stream") {
            Some(first_sse_json(resp).await)
        } else if ct.starts_with("application/json") {
            Some(resp.json().await.unwrap())
        } else if status == reqwest::StatusCode::ACCEPTED {
            None
        } else {
            None
        }
    } else {
        None
    };
    (status, sid, result)
}

fn initialize_body() -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "integration-test", "version": "0"}
        }
    })
}

#[tokio::test]
async fn health_endpoint_returns_ok() {
    let (base, cancel) = spawn().await;
    let resp = reqwest::get(format!("{base}/healthz")).await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), "ok");
    cancel.cancel();
}

#[tokio::test]
async fn unknown_path_is_404() {
    let (base, cancel) = spawn().await;
    let resp = reqwest::get(format!("{base}/does-not-exist")).await.unwrap();
    assert_eq!(resp.status(), 404);
    cancel.cancel();
}

#[tokio::test]
async fn initialize_returns_session_id_and_negotiates_protocol() {
    let (base, cancel) = spawn().await;
    let client = reqwest::Client::new();
    let (status, sid, result) = post_jsonrpc(&client, &base, initialize_body(), None).await;
    assert!(status.is_success(), "initialize status was {status}");
    let sid = sid.expect("server must return Mcp-Session-Id header");
    assert!(!sid.is_empty(), "session id must be non-empty");

    let result = result.expect("initialize must return a JSON-RPC result");
    let inner = result.get("result").expect("envelope must contain `result`");
    assert_eq!(inner["protocolVersion"], "2024-11-05");
    assert_eq!(inner["serverInfo"]["name"], "rmcp");
    assert!(inner["capabilities"]["tools"].is_object());

    cancel.cancel();
}

#[tokio::test]
async fn delete_session_returns_200_not_202() {
    // This is the regression we shipped a middleware for: rmcp returns
    // 202, the Python MCP client refuses anything other than 200/204
    // and crashes its anyio runtime.
    let (base, cancel) = spawn().await;
    let client = reqwest::Client::new();
    let (_, sid, _) = post_jsonrpc(&client, &base, initialize_body(), None).await;
    let sid = sid.unwrap();

    let resp = client
        .delete(format!("{base}/mcp"))
        .header("Mcp-Session-Id", &sid)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "DELETE /mcp must return 200, not 202");

    cancel.cancel();
}

#[tokio::test]
async fn full_lifecycle_lists_and_calls_run_command() {
    let (base, cancel) = spawn().await;
    let client = reqwest::Client::new();

    // 1. initialize
    let (_, sid, _) = post_jsonrpc(&client, &base, initialize_body(), None).await;
    let sid = sid.unwrap();

    // 2. notifications/initialized — fire-and-forget, server returns 202.
    let resp = client
        .post(format!("{base}/mcp"))
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/json, text/event-stream")
        .header("Mcp-Session-Id", &sid)
        .json(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status() == 202 || resp.status() == 200,
        "notifications/initialized: unexpected status {}",
        resp.status()
    );

    // 3. tools/list
    let (status, _, result) = post_jsonrpc(
        &client,
        &base,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        Some(&sid),
    )
    .await;
    assert_eq!(status, 200, "tools/list status was {status}");
    let result = result.unwrap();
    let tools = result["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"run_command"), "run_command missing from {names:?}");

    // 4. tools/call run_command — `echo hello`
    let (status, _, result) = post_jsonrpc(
        &client,
        &base,
        json!({
            "jsonrpc":"2.0","id":3,"method":"tools/call",
            "params":{
                "name":"run_command",
                "arguments":{"command":"echo hello","cwd":"/tmp","timeout":5}
            }
        }),
        Some(&sid),
    )
    .await;
    assert_eq!(status, 200, "tools/call status was {status}");
    let result = result.unwrap();
    let content = &result["result"]["content"][0];
    // The tool returns a JSON content block (Content::json(RunCommandResult)).
    let payload: Value = match content["type"].as_str() {
        Some("json") => content["json"].clone(),
        Some("text") => serde_json::from_str(content["text"].as_str().unwrap()).unwrap(),
        other => panic!("unexpected content type: {other:?}; full content: {content}"),
    };
    assert_eq!(payload["exit_code"], 0);
    assert_eq!(payload["stdout"], "hello\n");
    assert_eq!(payload["stderr"], "");

    // 5. terminate — must come back 200, not 202.
    let resp = client
        .delete(format!("{base}/mcp"))
        .header("Mcp-Session-Id", &sid)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "DELETE response: {}", resp.status());

    cancel.cancel();
}

#[tokio::test]
async fn run_command_respects_timeout() {
    let (base, cancel) = spawn().await;
    let client = reqwest::Client::new();
    let (_, sid, _) = post_jsonrpc(&client, &base, initialize_body(), None).await;
    let sid = sid.unwrap();

    let started = std::time::Instant::now();
    let (status, _, result) = post_jsonrpc(
        &client,
        &base,
        json!({
            "jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{
                "name":"run_command",
                "arguments":{"command":"sleep 10","cwd":"/tmp","timeout":1}
            }
        }),
        Some(&sid),
    )
    .await;
    let elapsed = started.elapsed();
    assert_eq!(status, 200);
    assert!(
        elapsed < Duration::from_secs(5),
        "tool should kill the child at 1s, took {elapsed:?}"
    );

    let result = result.unwrap();
    let content = &result["result"]["content"][0];
    let payload: Value = match content["type"].as_str() {
        Some("json") => content["json"].clone(),
        Some("text") => serde_json::from_str(content["text"].as_str().unwrap()).unwrap(),
        other => panic!("unexpected content type: {other:?}"),
    };
    assert_eq!(payload["exit_code"], -1);
    let stderr = payload["stderr"].as_str().unwrap();
    assert!(
        stderr.contains("timeout") || stderr.contains("killed"),
        "stderr should mention the timeout, was: {stderr:?}"
    );

    cancel.cancel();
}
