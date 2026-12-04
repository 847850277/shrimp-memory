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
    Server::new(acceptor).serve(router).await;
    Ok(())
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
