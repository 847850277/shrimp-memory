use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 当前服务使用的 JSON-RPC 版本。
pub(crate) const JSON_RPC_VERSION: &str = "2.0";
/// 当前服务默认返回的 MCP 协议版本。
pub(crate) const MCP_PROTOCOL_VERSION: &str = "2025-06-18";

/// JSON-RPC 请求信封。
#[derive(Debug, Deserialize)]
pub(crate) struct JsonRpcRequest {
    pub jsonrpc: String,
    pub id: Option<Value>,
    pub method: String,
    pub params: Option<Value>,
}

/// JSON-RPC 响应信封。
#[derive(Debug, Serialize)]
pub(crate) struct JsonRpcResponse<T>
where
    T: Serialize,
{
    pub jsonrpc: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

impl<T> JsonRpcResponse<T>
where
    T: Serialize,
{
    /// 构造成功响应。
    pub(crate) fn success(id: Option<Value>, result: T) -> Self {
        Self {
            jsonrpc: JSON_RPC_VERSION,
            id,
            result: Some(result),
            error: None,
        }
    }

    /// 构造失败响应。
    pub(crate) fn error(id: Option<Value>, error: JsonRpcError) -> Self {
        Self {
            jsonrpc: JSON_RPC_VERSION,
            id,
            result: None,
            error: Some(error),
        }
    }
}

/// JSON-RPC 标准错误对象。
#[derive(Debug, Serialize)]
pub(crate) struct JsonRpcError {
    pub code: i32,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl JsonRpcError {
    /// 解析阶段错误。
    pub(crate) fn parse_error(message: impl Into<String>) -> Self {
        Self {
            code: -32700,
            message: message.into(),
            data: None,
        }
    }

    /// 请求信封非法。
    pub(crate) fn invalid_request(message: impl Into<String>) -> Self {
        Self {
            code: -32600,
            message: message.into(),
            data: None,
        }
    }

    /// 方法不存在。
    pub(crate) fn method_not_found(method: impl Into<String>) -> Self {
        let method = method.into();
        Self {
            code: -32601,
            message: format!("method not found: {method}"),
            data: None,
        }
    }

    /// 参数非法。
    pub(crate) fn invalid_params(message: impl Into<String>) -> Self {
        Self {
            code: -32602,
            message: message.into(),
            data: None,
        }
    }

    /// 服务内部错误。
    pub(crate) fn internal_error(message: impl Into<String>) -> Self {
        Self {
            code: -32603,
            message: message.into(),
            data: None,
        }
    }
}

/// `initialize` 请求参数。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InitializeParams {
    #[serde(default)]
    pub protocol_version: Option<String>,
}

/// `initialize` 响应结果。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InitializeResult {
    pub protocol_version: &'static str,
    pub capabilities: ServerCapabilities,
    pub server_info: ServerInfo,
    pub instructions: String,
}

/// MCP 服务能力声明。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ServerCapabilities {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<ToolCapabilities>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourceCapabilities>,
}

/// 工具能力声明。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ToolCapabilities {
    pub list_changed: bool,
}

/// 资源能力声明。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ResourceCapabilities {
    pub subscribe: bool,
    pub list_changed: bool,
}

/// 服务器基础信息。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ServerInfo {
    pub name: String,
    pub version: &'static str,
}

/// `tools/list` 响应结果。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ListToolsResult {
    pub tools: Vec<ToolDefinition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// `resources/list` 响应结果。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ListResourcesResult {
    pub resources: Vec<ResourceDefinition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// 单个 MCP 资源定义。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ResourceDefinition {
    pub uri: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

/// `resources/read` 请求参数。
#[derive(Debug, Deserialize)]
pub(crate) struct ReadResourceParams {
    pub uri: String,
}

/// `resources/read` 响应结果。
#[derive(Debug, Serialize)]
pub(crate) struct ReadResourceResult {
    pub contents: Vec<ResourceContent>,
}

/// MCP 文本资源内容。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ResourceContent {
    pub uri: String,
    pub mime_type: String,
    pub text: String,
}

/// 单个 MCP 工具定义。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ToolDefinition {
    pub name: String,
    pub title: String,
    pub description: String,
    pub input_schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotations: Option<ToolAnnotations>,
}

/// 工具注解信息。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ToolAnnotations {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

/// `tools/call` 请求参数。
#[derive(Debug, Deserialize)]
pub(crate) struct CallToolParams {
    pub name: String,
    #[serde(default)]
    pub arguments: Option<Value>,
}

/// `tools/call` 响应结果。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CallToolResult {
    pub content: Vec<ContentBlock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
}

/// MCP 文本内容块。
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ContentBlock {
    Text { text: String },
}

/// `ping` 方法响应体。
#[derive(Debug, Serialize)]
pub(crate) struct PingResult {}

/// 空结果占位对象。
#[derive(Debug, Serialize)]
pub(crate) struct EmptyResult {}

/// 校验客户端声明的协议版本是否在当前服务支持范围内。
pub(crate) fn supported_protocol_version(version: Option<&str>) -> bool {
    match version {
        None => true,
        Some("2024-11-05") | Some("2025-03-26") | Some("2025-06-18") | Some("2025-11-25") => true,
        Some(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::supported_protocol_version;

    #[test]
    fn accepts_known_protocol_versions() {
        assert!(supported_protocol_version(None));
        assert!(supported_protocol_version(Some("2024-11-05")));
        assert!(supported_protocol_version(Some("2025-03-26")));
        assert!(supported_protocol_version(Some("2025-06-18")));
        assert!(supported_protocol_version(Some("2025-11-25")));
        assert!(!supported_protocol_version(Some("2024-01-01")));
    }
}
