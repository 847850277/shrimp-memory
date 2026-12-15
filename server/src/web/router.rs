use std::sync::Arc;

use anyhow::Result;
use salvo::{
    prelude::{Server, TcpListener},
    Listener, Router,
};

use crate::mcp::mcp_router;

use super::state::{AppState, StateInjector};

pub async fn run_http(state: Arc<AppState>) -> Result<()> {
    let router = build_router(state.clone());
    let acceptor = TcpListener::new(state.config.server_addr.clone())
        .bind()
        .await;
    let server = Server::new(acceptor);
    // Only the Docker image opts in. Native processes have no restart policy.
    let Ok(mode) = std::env::var("SHRIMP_DB_WATCHDOG") else {
        return Ok(server.try_serve(router).await?);
    };
    let restart = match mode.as_str() {
        "restart" => true,
        "observe" => false,
        _ => anyhow::bail!("SHRIMP_DB_WATCHDOG must be restart or observe"),
    };
    let (samples, health) = tokio::sync::watch::channel(None);
    let router =
        router.push(Router::with_path("health/db").get(super::health::DatabaseHealth(health)));
    tokio::select! {
        result = server.try_serve(router) => Ok(result?),
        result = super::health::monitor(state.timeline_reader.as_ref(), samples, restart) => result,
    }
}

pub(crate) fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .hoop(StateInjector { state })
        .get(super::console::index)
        .push(
            Router::with_path("ui")
                .get(super::console::index)
                .push(Router::with_path("style.css").get(super::console::css))
                .push(Router::with_path("app.js").get(super::console::js)),
        )
        .push(super::console::api_router())
        .push(mcp_router())
}
