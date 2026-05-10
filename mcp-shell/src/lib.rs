//! Library half of mcp-shell: the MCP server, the axum app, and the
//! DELETE-202→200 compatibility middleware. The binary entry point in
//! `main.rs` only handles tracing/env setup before calling `build_app`.

#![allow(dead_code)]

use std::process::Stdio;
use std::time::Duration;

use rmcp::{
    ErrorData as McpError, ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::*,
    schemars, tool, tool_handler, tool_router,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService,
        session::local::LocalSessionManager,
    },
};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

pub const DEFAULT_CWD: &str = "/workspace";
pub const DEFAULT_TIMEOUT_S: u64 = 300;
pub const MAX_TIMEOUT_S: u64 = 1800;
pub const MAX_OUTPUT_BYTES: usize = 200_000;

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RunCommandArgs {
    /// Shell command to execute via `/bin/bash -c`. Supports pipes,
    /// redirects, heredocs, and `&&` / `||` chaining.
    pub command: String,
    /// Working directory. Defaults to `/workspace` (the persistent PVC).
    /// `/tmp` and `$HOME` are also writable; everything else is read-only.
    #[serde(default)]
    pub cwd: Option<String>,
    /// Seconds before SIGKILL. Default 300, hard cap 1800 (server enforced).
    #[serde(default)]
    pub timeout: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct RunCommandResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub duration_s: f64,
}

fn truncate(mut s: String) -> (String, bool) {
    if s.len() <= MAX_OUTPUT_BYTES {
        (s, false)
    } else {
        s.truncate(MAX_OUTPUT_BYTES);
        (s, true)
    }
}

#[derive(Clone)]
pub struct ShellServer {
    tool_router: ToolRouter<ShellServer>,
}

#[tool_router]
impl ShellServer {
    pub fn new() -> Self {
        Self { tool_router: Self::tool_router() }
    }

    #[tool(description = "Run a shell command via /bin/bash -c. \
        Each call is a fresh shell — chain with && / || when you need \
        state across operations. Default cwd is /workspace (persistent). \
        Returns exit_code, stdout, stderr, and timing.")]
    pub async fn run_command(
        &self,
        Parameters(args): Parameters<RunCommandArgs>,
    ) -> Result<CallToolResult, McpError> {
        let cwd = args.cwd.unwrap_or_else(|| DEFAULT_CWD.to_string());
        let timeout = args
            .timeout
            .unwrap_or(DEFAULT_TIMEOUT_S)
            .min(MAX_TIMEOUT_S)
            .max(1);

        let started = std::time::Instant::now();
        let mut cmd = Command::new("/bin/bash");
        cmd.arg("-c")
            .arg(&args.command)
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let result = RunCommandResult {
                    exit_code: -1,
                    stdout: String::new(),
                    stderr: format!("spawn failed: {e}"),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    duration_s: 0.0,
                };
                return Ok(CallToolResult::success(vec![Content::json(result)?]));
            }
        };

        let mut stdout_buf = Vec::with_capacity(8 * 1024);
        let mut stderr_buf = Vec::with_capacity(2 * 1024);
        let mut child_stdout = child.stdout.take().expect("stdout piped");
        let mut child_stderr = child.stderr.take().expect("stderr piped");

        let read_streams = async {
            tokio::try_join!(
                child_stdout.read_to_end(&mut stdout_buf),
                child_stderr.read_to_end(&mut stderr_buf),
            )
        };

        let wait = async {
            tokio::select! {
                status = child.wait() => Ok::<_, std::io::Error>(Some(status?)),
                _ = tokio::time::sleep(Duration::from_secs(timeout)) => {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    Ok(None)
                }
            }
        };

        let (status, stream_res) = tokio::join!(wait, read_streams);
        let _ = stream_res;

        let stdout_s = String::from_utf8_lossy(&stdout_buf).into_owned();
        let stderr_s = String::from_utf8_lossy(&stderr_buf).into_owned();
        let (stdout, stdout_trunc) = truncate(stdout_s);
        let (mut stderr, stderr_trunc) = truncate(stderr_s);

        let duration_s = started.elapsed().as_secs_f64();
        let exit_code = match status {
            Ok(Some(s)) => s.code().unwrap_or(-1),
            Ok(None) => {
                if !stderr.is_empty() {
                    stderr.push('\n');
                }
                stderr.push_str(&format!("[killed: timeout after {timeout}s]"));
                -1
            }
            Err(e) => {
                if !stderr.is_empty() {
                    stderr.push('\n');
                }
                stderr.push_str(&format!("[wait failed: {e}]"));
                -1
            }
        };

        let result = RunCommandResult {
            exit_code,
            stdout,
            stderr,
            stdout_truncated: stdout_trunc,
            stderr_truncated: stderr_trunc,
            duration_s,
        };
        Ok(CallToolResult::success(vec![Content::json(result)?]))
    }
}

#[tool_handler]
impl ServerHandler for ShellServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(
            ServerCapabilities::builder().enable_tools().build(),
        )
        .with_server_info(Implementation::from_build_env())
        .with_protocol_version(ProtocolVersion::V_2024_11_05)
        .with_instructions(
            "Run shell commands inside a sandboxed container. /workspace \
            persists across pod restarts; /tmp and $HOME are ephemeral; \
            everything else is read-only.",
        )
    }
}

/// Rewrite DELETE responses with status 202 → 200 so the Python MCP
/// client's session-termination cleanup doesn't crash. See main.rs / the
/// commit message for the full context.
pub async fn rewrite_delete_202_to_200(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let is_delete = req.method() == axum::http::Method::DELETE;
    let mut response = next.run(req).await;
    if is_delete && response.status() == axum::http::StatusCode::ACCEPTED {
        *response.status_mut() = axum::http::StatusCode::OK;
    }
    response
}

/// Build the axum router that the binary serves. Extracted so integration
/// tests can spin up the same app on an ephemeral port.
pub fn build_app(cancel: CancellationToken) -> axum::Router {
    let service = StreamableHttpService::new(
        || Ok(ShellServer::new()),
        LocalSessionManager::default().into(),
        StreamableHttpServerConfig::default()
            .with_cancellation_token(cancel)
            .with_allowed_hosts(Vec::<String>::new()),
    );

    axum::Router::new()
        .route("/healthz", axum::routing::get(|| async { "ok" }))
        .nest_service("/mcp", service)
        .layer(axum::middleware::from_fn(rewrite_delete_202_to_200))
}
