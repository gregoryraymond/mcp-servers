//! mcp-filesystem — read-only filesystem tools over MCP Streamable HTTP.
//!
//! Exposes a deliberately small surface to LLMs:
//!   list_directory, list_directory_with_sizes, read_file,
//!   get_file_info, search_files, list_allowed_directories.
//! No write tools — the host volume is also read-only at the kernel
//! level, so write tools would just always fail.
//!
//! Allowed roots are passed as positional CLI args. Every path argument
//! is canonicalized (resolves symlinks) and checked to live under one
//! of the roots; anything outside returns an error.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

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
use tokio_util::sync::CancellationToken;
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};
use walkdir::WalkDir;

const MAX_READ_BYTES: u64 = 5 * 1024 * 1024;
const MAX_LIST_ENTRIES: usize = 5000;
const MAX_SEARCH_RESULTS: usize = 1000;

#[derive(Clone)]
struct FsServer {
    tool_router: ToolRouter<FsServer>,
    roots: Arc<Vec<PathBuf>>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct PathArg {
    /// Absolute path inside one of the allowed roots.
    path: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ReadFileArgs {
    /// Absolute path inside one of the allowed roots.
    path: String,
    /// Optional max bytes to read. Capped server-side at ~5 MiB.
    #[serde(default)]
    max_bytes: Option<u64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct SearchArgs {
    /// Substring or glob-ish pattern matched against entry names. The
    /// match is case-insensitive substring; `*` and `?` are treated
    /// as substring (no full glob — keep it simple).
    pattern: String,
    /// Subtree to search. Defaults to the first allowed root.
    #[serde(default)]
    path: Option<String>,
    /// Optional cap on results. Server cap is 1000.
    #[serde(default)]
    max_results: Option<usize>,
}

#[derive(Debug, Serialize)]
struct DirEntry {
    name: String,
    path: String,
    kind: &'static str, // "file" | "dir" | "symlink" | "other"
}

#[derive(Debug, Serialize)]
struct DirEntryWithSize {
    name: String,
    path: String,
    kind: &'static str,
    size: Option<u64>,
}

#[derive(Debug, Serialize)]
struct FileInfo {
    path: String,
    kind: &'static str,
    size: Option<u64>,
    readonly: bool,
    modified_unix: Option<i64>,
}

#[derive(Debug, Serialize)]
struct ReadFileResult {
    path: String,
    bytes_read: u64,
    truncated: bool,
    content: String,
}

fn classify(meta: &std::fs::Metadata) -> &'static str {
    if meta.is_dir() {
        "dir"
    } else if meta.is_file() {
        "file"
    } else if meta.file_type().is_symlink() {
        "symlink"
    } else {
        "other"
    }
}

fn unix_secs(t: SystemTime) -> Option<i64> {
    t.duration_since(SystemTime::UNIX_EPOCH).ok().map(|d| d.as_secs() as i64)
}

#[tool_router]
impl FsServer {
    fn new(roots: Vec<PathBuf>) -> Self {
        Self { tool_router: Self::tool_router(), roots: Arc::new(roots) }
    }

    /// Resolve `p` to an absolute, canonical path that lives under one of the
    /// allowed roots. Refuses paths that escape via symlinks or `..`.
    fn resolve(&self, p: &str) -> Result<PathBuf, McpError> {
        let raw = Path::new(p);
        if !raw.is_absolute() {
            return Err(McpError::invalid_params(
                "path must be absolute",
                Some(serde_json::json!({"path": p})),
            ));
        }
        let canon = std::fs::canonicalize(raw).map_err(|e| {
            McpError::invalid_params(
                format!("cannot resolve path: {e}"),
                Some(serde_json::json!({"path": p})),
            )
        })?;
        for root in self.roots.iter() {
            if canon.starts_with(root) {
                return Ok(canon);
            }
        }
        Err(McpError::invalid_params(
            "path is outside allowed roots",
            Some(serde_json::json!({"path": p, "roots": self.roots.iter().map(|p| p.display().to_string()).collect::<Vec<_>>()})),
        ))
    }

    #[tool(description = "List entries in a directory. Returns name, full path, and kind \
        (file / dir / symlink / other). Results are capped at 5000 entries.")]
    async fn list_directory(
        &self,
        Parameters(args): Parameters<PathArg>,
    ) -> Result<CallToolResult, McpError> {
        let dir = self.resolve(&args.path)?;
        let mut out: Vec<DirEntry> = Vec::new();
        let mut rd = match tokio::fs::read_dir(&dir).await {
            Ok(rd) => rd,
            Err(e) => return Err(McpError::internal_error(format!("read_dir: {e}"), None)),
        };
        while let Ok(Some(entry)) = rd.next_entry().await {
            if out.len() >= MAX_LIST_ENTRIES {
                break;
            }
            let path = entry.path();
            let meta = match entry.metadata().await {
                Ok(m) => m,
                Err(_) => continue,
            };
            out.push(DirEntry {
                name: entry.file_name().to_string_lossy().into_owned(),
                path: path.display().to_string(),
                kind: classify(&meta),
            });
        }
        Ok(CallToolResult::success(vec![Content::json(out)?]))
    }

    #[tool(description = "List entries in a directory including byte size for files. \
        Same caps as list_directory.")]
    async fn list_directory_with_sizes(
        &self,
        Parameters(args): Parameters<PathArg>,
    ) -> Result<CallToolResult, McpError> {
        let dir = self.resolve(&args.path)?;
        let mut out: Vec<DirEntryWithSize> = Vec::new();
        let mut rd = match tokio::fs::read_dir(&dir).await {
            Ok(rd) => rd,
            Err(e) => return Err(McpError::internal_error(format!("read_dir: {e}"), None)),
        };
        while let Ok(Some(entry)) = rd.next_entry().await {
            if out.len() >= MAX_LIST_ENTRIES {
                break;
            }
            let path = entry.path();
            let meta = match entry.metadata().await {
                Ok(m) => m,
                Err(_) => continue,
            };
            let size = if meta.is_file() { Some(meta.len()) } else { None };
            out.push(DirEntryWithSize {
                name: entry.file_name().to_string_lossy().into_owned(),
                path: path.display().to_string(),
                kind: classify(&meta),
                size,
            });
        }
        Ok(CallToolResult::success(vec![Content::json(out)?]))
    }

    #[tool(description = "Read a UTF-8 text file. Caps at ~5 MiB; truncates above that. \
        Use list_directory first to find paths.")]
    async fn read_file(
        &self,
        Parameters(args): Parameters<ReadFileArgs>,
    ) -> Result<CallToolResult, McpError> {
        let path = self.resolve(&args.path)?;
        let meta = tokio::fs::metadata(&path).await.map_err(|e| {
            McpError::internal_error(format!("stat: {e}"), None)
        })?;
        if !meta.is_file() {
            return Err(McpError::invalid_params(
                "path is not a regular file",
                Some(serde_json::json!({"path": args.path})),
            ));
        }
        let cap = args.max_bytes.unwrap_or(MAX_READ_BYTES).min(MAX_READ_BYTES);
        let total = meta.len();
        let to_read = total.min(cap);
        let truncated = total > cap;

        use tokio::io::AsyncReadExt;
        let mut f = tokio::fs::File::open(&path)
            .await
            .map_err(|e| McpError::internal_error(format!("open: {e}"), None))?;
        let mut buf = vec![0u8; to_read as usize];
        f.read_exact(&mut buf)
            .await
            .map_err(|e| McpError::internal_error(format!("read: {e}"), None))?;

        let content = String::from_utf8_lossy(&buf).into_owned();
        let result = ReadFileResult {
            path: path.display().to_string(),
            bytes_read: to_read,
            truncated,
            content,
        };
        Ok(CallToolResult::success(vec![Content::json(result)?]))
    }

    #[tool(description = "Stat a path. Returns kind, size, readonly flag, and unix mtime.")]
    async fn get_file_info(
        &self,
        Parameters(args): Parameters<PathArg>,
    ) -> Result<CallToolResult, McpError> {
        let path = self.resolve(&args.path)?;
        let meta = tokio::fs::symlink_metadata(&path).await.map_err(|e| {
            McpError::internal_error(format!("stat: {e}"), None)
        })?;
        let info = FileInfo {
            path: path.display().to_string(),
            kind: classify(&meta),
            size: if meta.is_file() { Some(meta.len()) } else { None },
            readonly: meta.permissions().readonly(),
            modified_unix: meta.modified().ok().and_then(unix_secs),
        };
        Ok(CallToolResult::success(vec![Content::json(info)?]))
    }

    #[tool(description = "Recursively search for entries whose name matches `pattern` \
        (case-insensitive substring). Returns up to 1000 paths.")]
    async fn search_files(
        &self,
        Parameters(args): Parameters<SearchArgs>,
    ) -> Result<CallToolResult, McpError> {
        let root_path = match args.path.as_deref() {
            Some(p) => self.resolve(p)?,
            None => self.roots.first().cloned().ok_or_else(|| {
                McpError::internal_error("no allowed roots configured", None)
            })?,
        };
        let needle = args.pattern.replace(['*', '?'], "").to_ascii_lowercase();
        let cap = args.max_results.unwrap_or(MAX_SEARCH_RESULTS).min(MAX_SEARCH_RESULTS);

        let needle_clone = needle.clone();
        let root_clone = root_path.clone();
        let hits = tokio::task::spawn_blocking(move || -> Vec<String> {
            let mut hits: Vec<String> = Vec::new();
            for entry in WalkDir::new(&root_clone)
                .follow_links(false)
                .into_iter()
                .filter_map(|e| e.ok())
            {
                if hits.len() >= cap {
                    break;
                }
                let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                if name.contains(&needle_clone) {
                    hits.push(entry.path().display().to_string());
                }
            }
            hits
        })
        .await
        .map_err(|e| McpError::internal_error(format!("walk task: {e}"), None))?;

        Ok(CallToolResult::success(vec![Content::json(hits)?]))
    }

    #[tool(description = "Return the list of allowed root paths. All other tools refuse \
        paths outside these roots.")]
    async fn list_allowed_directories(&self) -> Result<CallToolResult, McpError> {
        let roots: Vec<String> = self.roots.iter().map(|p| p.display().to_string()).collect();
        Ok(CallToolResult::success(vec![Content::json(roots)?]))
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
impl ServerHandler for FsServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(
            ServerCapabilities::builder().enable_tools().build(),
        )
        .with_server_info(Implementation::from_build_env())
        .with_protocol_version(ProtocolVersion::V_2024_11_05)
        .with_instructions(
            "Read-only filesystem tools. Resolve paths under the allowed \
            roots only. Use list_directory before read_file to find paths.",
        )
    }
}

fn parse_roots() -> anyhow::Result<Vec<PathBuf>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let raw = if !args.is_empty() {
        args
    } else if let Ok(v) = std::env::var("MCP_FS_ROOTS") {
        v.split(':').map(|s| s.to_string()).collect()
    } else {
        vec!["/data".to_string()]
    };
    let mut out = Vec::with_capacity(raw.len());
    for r in raw {
        let p = PathBuf::from(&r);
        let canon = p.canonicalize().map_err(|e| {
            anyhow::anyhow!("cannot canonicalize allowed root {r}: {e}")
        })?;
        out.push(canon);
    }
    if out.is_empty() {
        anyhow::bail!("no allowed roots configured");
    }
    Ok(out)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,rmcp=info")))
        .with(tracing_subscriber::fmt::layer())
        .init();

    let roots = parse_roots()?;
    tracing::info!(?roots, "allowed roots");

    let bind = std::env::var("MCP_BIND").unwrap_or_else(|_| "0.0.0.0:8000".to_string());
    let cancel = CancellationToken::new();

    // allowed_hosts: vec![] disables rmcp's DNS-rebinding host-header
    // check (default rejects anything other than localhost/127.0.0.1/::1
    // and would block requests arriving with a k8s service FQDN as Host).
    // We're inside a private cluster behind NetworkPolicies — not
    // browser-reachable — so DNS rebinding isn't a meaningful threat.
    let roots_clone = roots.clone();
    let service = StreamableHttpService::new(
        move || Ok(FsServer::new(roots_clone.clone())),
        LocalSessionManager::default().into(),
        StreamableHttpServerConfig::default()
            .with_cancellation_token(cancel.child_token())
            .with_allowed_hosts(Vec::<String>::new()),
    );

    // See mcp-shell for the rationale: rmcp returns 202 to DELETE /mcp,
    // Python MCP client expects 200/204 and crashes its anyio runtime
    // on anything else. Rewrite the DELETE response only.
    let app = axum::Router::new()
        .route("/healthz", axum::routing::get(|| async { "ok" }))
        .nest_service("/mcp", service)
        .layer(axum::middleware::from_fn(rewrite_delete_202_to_200));

    let listener = tokio::net::TcpListener::bind(&bind).await?;
    tracing::info!(%bind, "mcp-filesystem streamable HTTP listening on /mcp");

    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        let _ = tokio::signal::ctrl_c().await;
        tracing::info!("ctrl-c received, shutting down");
        cancel.cancel();
    });
    server.await?;
    Ok(())
}
