//! mcp-shell binary entry point. The MCP server, axum router, and the
//! DELETE-202→200 compatibility middleware live in lib.rs so integration
//! tests can spin up the same app.

use mcp_shell::build_app;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,rmcp=info")))
        .with(tracing_subscriber::fmt::layer())
        .init();

    let bind = std::env::var("MCP_BIND").unwrap_or_else(|_| "0.0.0.0:8000".to_string());
    let cancel = CancellationToken::new();
    let app = build_app(cancel.child_token());

    let listener = tokio::net::TcpListener::bind(&bind).await?;
    tracing::info!(%bind, "mcp-shell streamable HTTP listening on /mcp");

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            tracing::info!("ctrl-c received, shutting down");
            cancel.cancel();
        })
        .await?;
    Ok(())
}
