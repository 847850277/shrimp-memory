use anyhow::Error;
use tracing::{debug, error, warn};

use super::common::error_chain;

/// 记录 MCP 请求成功完成。
pub(crate) fn request_succeeded(method: &str) {
    debug!(method, "mcp request completed");
}

/// 记录 MCP 请求因参数或协议问题被拒绝。
pub(crate) fn request_rejected(method: &str, code: &str, error: &Error) {
    warn!(method, code, error = %error_chain(error), "mcp request rejected");
}

/// 记录 MCP 请求在服务端执行过程中失败。
pub(crate) fn request_failed(method: &str, code: &str, error: &Error) {
    error!(method, code, error = %error_chain(error), "mcp request failed");
}

/// 记录 MCP 工具成功执行。
pub(crate) fn tool_succeeded(tool_name: &str) {
    debug!(tool_name, "mcp tool completed");
}

/// 记录 MCP 工具执行失败。
pub(crate) fn tool_failed(tool_name: &str, error: &Error) {
    error!(tool_name, error = %error_chain(error), "mcp tool failed");
}
