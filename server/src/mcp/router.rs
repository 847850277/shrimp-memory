use salvo::Router;

use super::handlers::{delete_mcp_session, handle_mcp, mcp_not_supported};

/// 构建 `/mcp` 路由。
///
/// 当前仅支持 `POST /mcp` 处理 JSON-RPC 请求，并提供简单的会话删除占位接口。
pub(crate) fn mcp_router() -> Router {
    Router::with_path("mcp")
        .get(mcp_not_supported)
        .post(handle_mcp)
        .delete(delete_mcp_session)
}
