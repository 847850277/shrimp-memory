// `mcp/` 负责实现面向外部 Agent 的 MCP 接口。
// 这一层包含 JSON-RPC 协议对象、HTTP 路由、请求分发以及提示词执行记录工具定义。
mod handlers;
mod protocol;
mod router;
mod tools;

pub(crate) use router::mcp_router;
#[cfg(test)]
pub(crate) use tools::McpToolRegistry;
