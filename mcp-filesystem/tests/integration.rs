//! Integration tests for mcp-filesystem.
//!
//! Spins up the same axum router that the binary serves with a tempdir
//! as the only allowed root, then exercises the wire protocol the way
//! Open WebUI's Python MCP client (`mcp.client.streamable_http`) does.

use std::path::PathBuf;

use futures_util::StreamExt;
use mcp_filesystem::build_app;
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

struct Fixture {
    pub base: String,
    pub root: PathBuf,
    pub _tmp: TempDir,
    pub cancel: CancellationToken,
}

async fn spawn_with_tmp_root() -> Fixture {
    let tmp = TempDir::new().unwrap();
    // canonicalize so it matches the resolution rmcp does internally.
    let root = tmp.path().canonicalize().unwrap();

    // Seed a few entries to exercise the tools.
    std::fs::write(root.join("hello.txt"), "hello world\n").unwrap();
    std::fs::create_dir(root.join("nested")).unwrap();
    std::fs::write(root.join("nested").join("inside.md"), "# inside\n").unwrap();

    let cancel = CancellationToken::new();
    let app = build_app(vec![root.clone()], cancel.child_token());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_cancel = cancel.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move { server_cancel.cancelled().await })
            .await;
    });
    tokio::task::yield_now().await;

    Fixture {
        base: format!("http://{addr}"),
        root,
        _tmp: tmp,
        cancel,
    }
}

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

fn extract_sse_data(buf: &[u8]) -> Option<String> {
    let s = std::str::from_utf8(buf).ok()?;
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

fn tool_payload(content: &Value) -> Value {
    match content["type"].as_str() {
        Some("json") => content["json"].clone(),
        Some("text") => serde_json::from_str(content["text"].as_str().unwrap()).unwrap(),
        other => panic!("unexpected content type: {other:?}; full content: {content}"),
    }
}

#[tokio::test]
async fn health_endpoint_returns_ok() {
    let f = spawn_with_tmp_root().await;
    let resp = reqwest::get(format!("{}/healthz", f.base)).await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), "ok");
    f.cancel.cancel();
}

#[tokio::test]
async fn initialize_returns_session_id() {
    let f = spawn_with_tmp_root().await;
    let client = reqwest::Client::new();
    let (status, sid, result) = post_jsonrpc(&client, &f.base, initialize_body(), None).await;
    assert!(status.is_success());
    let _sid = sid.expect("server must return Mcp-Session-Id");
    let inner = result.unwrap()["result"].clone();
    assert_eq!(inner["protocolVersion"], "2024-11-05");
    assert!(inner["capabilities"]["tools"].is_object());
    f.cancel.cancel();
}

#[tokio::test]
async fn delete_session_returns_200_not_202() {
    let f = spawn_with_tmp_root().await;
    let client = reqwest::Client::new();
    let (_, sid, _) = post_jsonrpc(&client, &f.base, initialize_body(), None).await;
    let sid = sid.unwrap();

    let resp = client
        .delete(format!("{}/mcp", f.base))
        .header("Mcp-Session-Id", &sid)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "DELETE /mcp must return 200 not 202");
    f.cancel.cancel();
}

#[tokio::test]
async fn lists_expected_read_tools_only() {
    let f = spawn_with_tmp_root().await;
    let client = reqwest::Client::new();
    let (_, sid, _) = post_jsonrpc(&client, &f.base, initialize_body(), None).await;
    let sid = sid.unwrap();

    let (_, _, result) = post_jsonrpc(
        &client,
        &f.base,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        Some(&sid),
    )
    .await;
    let tools = result.unwrap()["result"]["tools"]
        .as_array()
        .unwrap()
        .clone();
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort();
    let expected = vec![
        "get_file_info",
        "list_allowed_directories",
        "list_directory",
        "list_directory_with_sizes",
        "read_file",
        "search_files",
    ];
    assert_eq!(names, expected, "exposed tool surface must be exactly the read-only set");
    f.cancel.cancel();
}

#[tokio::test]
async fn list_directory_returns_seeded_entries() {
    let f = spawn_with_tmp_root().await;
    let client = reqwest::Client::new();
    let (_, sid, _) = post_jsonrpc(&client, &f.base, initialize_body(), None).await;
    let sid = sid.unwrap();

    let (_, _, result) = post_jsonrpc(
        &client,
        &f.base,
        json!({
            "jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{
                "name":"list_directory",
                "arguments":{"path": f.root.display().to_string()}
            }
        }),
        Some(&sid),
    )
    .await;
    let payload = tool_payload(&result.unwrap()["result"]["content"][0]);
    let entries = payload.as_array().unwrap();
    let mut names: Vec<&str> = entries.iter().map(|e| e["name"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!(names, vec!["hello.txt", "nested"]);
    f.cancel.cancel();
}

#[tokio::test]
async fn read_file_returns_content() {
    let f = spawn_with_tmp_root().await;
    let client = reqwest::Client::new();
    let (_, sid, _) = post_jsonrpc(&client, &f.base, initialize_body(), None).await;
    let sid = sid.unwrap();

    let path = f.root.join("hello.txt").display().to_string();
    let (_, _, result) = post_jsonrpc(
        &client,
        &f.base,
        json!({
            "jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":"read_file","arguments":{"path": path}}
        }),
        Some(&sid),
    )
    .await;
    let payload = tool_payload(&result.unwrap()["result"]["content"][0]);
    assert_eq!(payload["content"], "hello world\n");
    assert_eq!(payload["truncated"], false);
    f.cancel.cancel();
}

#[tokio::test]
async fn rejects_paths_outside_allowed_roots() {
    let f = spawn_with_tmp_root().await;
    let client = reqwest::Client::new();
    let (_, sid, _) = post_jsonrpc(&client, &f.base, initialize_body(), None).await;
    let sid = sid.unwrap();

    // /etc is well outside our tempdir.
    let (_, _, result) = post_jsonrpc(
        &client,
        &f.base,
        json!({
            "jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":"list_directory","arguments":{"path":"/etc"}}
        }),
        Some(&sid),
    )
    .await;
    let envelope = result.unwrap();
    let err = envelope["result"]["isError"].as_bool().unwrap_or(false)
        || envelope.get("error").is_some();
    assert!(
        err,
        "expected an error for path outside allowed roots, got {envelope}"
    );
    f.cancel.cancel();
}

#[tokio::test]
async fn search_files_finds_seeded_entry() {
    let f = spawn_with_tmp_root().await;
    let client = reqwest::Client::new();
    let (_, sid, _) = post_jsonrpc(&client, &f.base, initialize_body(), None).await;
    let sid = sid.unwrap();

    let (_, _, result) = post_jsonrpc(
        &client,
        &f.base,
        json!({
            "jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":"search_files","arguments":{"pattern":"inside"}}
        }),
        Some(&sid),
    )
    .await;
    let payload = tool_payload(&result.unwrap()["result"]["content"][0]);
    let hits: Vec<&str> = payload.as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    assert!(
        hits.iter().any(|p| p.ends_with("inside.md")),
        "search_files should locate inside.md, got: {hits:?}"
    );
    f.cancel.cancel();
}

#[tokio::test]
async fn list_allowed_directories_returns_configured_root() {
    let f = spawn_with_tmp_root().await;
    let client = reqwest::Client::new();
    let (_, sid, _) = post_jsonrpc(&client, &f.base, initialize_body(), None).await;
    let sid = sid.unwrap();

    let (_, _, result) = post_jsonrpc(
        &client,
        &f.base,
        json!({
            "jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":"list_allowed_directories","arguments":{}}
        }),
        Some(&sid),
    )
    .await;
    let payload = tool_payload(&result.unwrap()["result"]["content"][0]);
    let roots: Vec<&str> = payload.as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0], f.root.display().to_string());
    f.cancel.cancel();
}
