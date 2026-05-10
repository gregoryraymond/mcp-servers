//! mcp-shell — exposes a single `run_command` tool to LLMs over MCP
//! Streamable HTTP transport. Designed to be consumed directly by
//! Open WebUI 0.8+ as a `type: mcp` tool server (no mcpo bridge).
//!
//! Each call spawns a fresh `/bin/bash -c` subprocess; there is no
//! shell state between calls — chain commands with `&&` for state.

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
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};

const DEFAULT_CWD: &str = "/workspace";
const DEFAULT_TIMEOUT_S: u64 = 300;
const MAX_TIMEOUT_S: u64 = 1800;
const MAX_OUTPUT_BYTES: usize = 200_000;

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct RunCommandArgs {
    /// Shell command to execute via `/bin/bash -c`. Supports pipes,
    /// redirects, heredocs, and `&&` / `||` chaining.
    command: String,
    /// Working directory. Defaults to `/workspace` (the persistent PVC).
    /// `/tmp` and `$HOME` are also writable; everything else is read-only.
    #[serde(default)]
    cwd: Option<String>,
    /// Seconds before SIGKILL. Default 300, hard cap 1800 (server enforced).
    #[serde(default)]
    timeout: Option<u64>,
}

#[derive(Debug, Serialize)]
struct RunCommandResult {
    exit_code: i32,
    stdout: String,
    stderr: String,
    stdout_truncated: bool,
    stderr_truncated: bool,
    duration_s: f64,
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
struct ShellServer {
    tool_router: ToolRouter<ShellServer>,
}

#[tool_router]
impl ShellServer {
    fn new() -> Self {
        Self { tool_router: Self::tool_router() }
    }

    #[tool(description = "Run a shell command via /bin/bash -c. \
        Each call is a fresh shell — chain with && / || when you need \
        state across operations. Default cwd is /workspace (persistent). \
        Returns exit_code, stdout, stderr, and timing.")]
    async fn run_command(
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

async fn rewrite_delete_202_to_200(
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

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,rmcp=info")))
        .with(tracing_subscriber::fmt::layer())
        .init();

    let bind = std::env::var("MCP_BIND").unwrap_or_else(|_| "0.0.0.0:8000".to_string());
    let cancel = CancellationToken::new();

    // allowed_hosts: vec![] disables rmcp's DNS-rebinding host-header
    // check. The default (localhost / 127.0.0.1 / ::1) rejects requests
    // arriving with a Kubernetes service FQDN as Host. Inside a cluster
    // behind NetworkPolicies + private ingress, DNS rebinding isn't a
    // meaningful threat — we are not browser-reachable directly.
    let service = StreamableHttpService::new(
        || Ok(ShellServer::new()),
        LocalSessionManager::default().into(),
        StreamableHttpServerConfig::default()
            .with_cancellation_token(cancel.child_token())
            .with_allowed_hosts(Vec::<String>::new()),
    );

    // The Python MCP client (used by Open WebUI 0.8.x) treats any DELETE
    // response other than 200/204 as a session-termination failure and
    // raises a BaseExceptionGroup that crosses the anyio task boundary,
    // poisoning the client's runtime so subsequent MCP connections fail.
    // rmcp's StreamableHttpService returns 202 Accepted for that DELETE.
    // Rewrite 202 → 200 just on the DELETE path so the client cleanup is
    // happy. No-op on success codes; doesn't touch other methods.
    let app = axum::Router::new()
        .route("/healthz", axum::routing::get(|| async { "ok" }))
        .nest_service("/mcp", service)
        .layer(axum::middleware::from_fn(rewrite_delete_202_to_200));

    let listener = tokio::net::TcpListener::bind(&bind).await?;
    tracing::info!(%bind, "mcp-shell streamable HTTP listening on /mcp");

    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        let _ = tokio::signal::ctrl_c().await;
        tracing::info!("ctrl-c received, shutting down");
        cancel.cancel();
    });
    server.await?;
    Ok(())
}
