use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use salvo::{
    http::{
        header::{HeaderName, HeaderValue, CONTENT_LENGTH, USER_AGENT},
        ParseError, StatusCode,
    },
    prelude::{handler, Json},
    Depot, Request, Response,
};
use serde::Serialize;
use serde_json::{json, Value};

use crate::{
    logging::mcp as mcp_log,
    web::{app_state, AppState},
};

use super::{
    protocol::{
        supported_protocol_version, CallToolParams, CallToolResult, ContentBlock, EmptyResult,
        InitializeParams, InitializeResult, JsonRpcError, JsonRpcRequest, JsonRpcResponse,
        ListResourcesResult, ListToolsResult, PingResult, ReadResourceParams, ReadResourceResult,
        ResourceCapabilities, ResourceContent, ResourceDefinition, ServerCapabilities, ServerInfo,
        ToolCapabilities, MCP_PROTOCOL_VERSION,
    },
    tools::McpToolRegistry,
};

const MCP_PROTOCOL_HEADER: &str = "MCP-Protocol-Version";
const MCP_INLINE_STRUCTURED_HEADER: &str = "X-MCP-Inline-Structured";
const MCP_JSON_BODY_MAX_BYTES: usize = 8 * 1024 * 1024;
const MEMORY_PROTOCOL_URI: &str = "memory://protocol";
const MEMORY_PROTOCOL_INSTRUCTIONS: &str = include_str!("../../../prompts/MEMORY_PROTOCOL.md");

/// MCP 主入口。
///
/// 负责协议头校验、JSON-RPC 请求解析、方法分发以及统一错误返回。
#[handler]
pub(crate) async fn handle_mcp(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    set_protocol_header(res);

    let state = match app_state(depot) {
        Ok(state) => state,
        Err(error) => {
            mcp_log::request_failed("bootstrap", "missing_app_state", &error);
            render_error(
                res,
                StatusCode::INTERNAL_SERVER_ERROR,
                Some(Value::Null),
                JsonRpcError::internal_error(error.to_string()),
            );
            return;
        }
    };

    let protocol_version = req
        .headers()
        .get(MCP_PROTOCOL_HEADER)
        .and_then(|value| value.to_str().ok());
    if !supported_protocol_version(protocol_version) {
        let error = anyhow!("unsupported MCP protocol version");
        mcp_log::request_rejected("initialize", "unsupported_protocol_version", &error);
        render_error(
            res,
            StatusCode::BAD_REQUEST,
            Some(Value::Null),
            JsonRpcError::invalid_request(format!(
                "unsupported {} header value: {}",
                MCP_PROTOCOL_HEADER,
                protocol_version.unwrap_or_default()
            )),
        );
        return;
    }

    let inline_structured = should_inline_structured_content(req);

    let payload = match parse_json(req).await {
        Ok(payload) => payload,
        Err(error) => {
            mcp_log::request_rejected("parse", "invalid_json", &error);
            render_error(
                res,
                parse_error_status(&error),
                Some(Value::Null),
                JsonRpcError::parse_error(error.to_string()),
            );
            return;
        }
    };

    if payload.is_array() {
        let error = anyhow!("batch JSON-RPC requests are not supported");
        mcp_log::request_rejected("parse", "unsupported_batch", &error);
        render_error(
            res,
            StatusCode::BAD_REQUEST,
            Some(Value::Null),
            JsonRpcError::invalid_request(error.to_string()),
        );
        return;
    }

    let request: JsonRpcRequest = match serde_json::from_value(payload) {
        Ok(request) => request,
        Err(error) => {
            let error = anyhow!(error).context("failed to decode MCP request envelope");
            mcp_log::request_rejected("parse", "invalid_request", &error);
            render_error(
                res,
                StatusCode::BAD_REQUEST,
                Some(Value::Null),
                JsonRpcError::invalid_request(error.to_string()),
            );
            return;
        }
    };

    if request.jsonrpc != super::protocol::JSON_RPC_VERSION {
        let error = anyhow!("jsonrpc must be 2.0");
        mcp_log::request_rejected(&request.method, "invalid_jsonrpc_version", &error);
        render_error(
            res,
            StatusCode::BAD_REQUEST,
            request.id.clone(),
            JsonRpcError::invalid_request(error.to_string()),
        );
        return;
    }

    if !state.config.mcp_read_only
        && request.method == "tools/call"
        && matches!(
            request
                .params
                .as_ref()
                .and_then(|p| p.get("name"))
                .and_then(Value::as_str),
            Some(super::tools::governance::CURATE | super::tools::governance::MERGE)
        )
        && !crate::web::admin_authorized(req, state.config.admin_token.as_deref())
    {
        render_error(
            res,
            StatusCode::UNAUTHORIZED,
            request.id,
            JsonRpcError::invalid_request("管理口令无效"),
        );
        return;
    }

    let registry = McpToolRegistry::default();
    let is_notification = request.id.is_none();
    let request_id = request.id.clone();
    let request_method = request.method.clone();

    match dispatch_request(state, &registry, request, inline_structured).await {
        Ok(None) => {
            res.status_code(StatusCode::ACCEPTED);
            mcp_log::request_succeeded(&request_method);
        }
        Ok(Some(result)) => {
            render_success(res, request_id, result);
            mcp_log::request_succeeded(&request_method);
        }
        Err(DispatchError::InvalidParams(method, error)) => {
            mcp_log::request_rejected(&method, "invalid_params", &error);
            render_error(
                res,
                StatusCode::BAD_REQUEST,
                request_id,
                JsonRpcError::invalid_params(error.to_string()),
            );
        }
        Err(DispatchError::MethodNotFound(method)) => {
            let error = anyhow!("unknown MCP method");
            mcp_log::request_rejected(&method, "method_not_found", &error);
            render_error(
                res,
                StatusCode::BAD_REQUEST,
                request_id,
                JsonRpcError::method_not_found(method),
            );
        }
        Err(DispatchError::Internal(method, error)) => {
            mcp_log::request_failed(&method, "internal_error", &error);
            if is_notification {
                res.status_code(StatusCode::ACCEPTED);
                return;
            }
            render_error(
                res,
                StatusCode::INTERNAL_SERVER_ERROR,
                request_id,
                JsonRpcError::internal_error(error.to_string()),
            );
        }
    }
}

/// 对不支持的 HTTP 方法返回提示信息。
#[handler]
pub(crate) async fn mcp_not_supported(res: &mut Response) {
    set_protocol_header(res);
    res.status_code(StatusCode::METHOD_NOT_ALLOWED);
    res.render(Json(json!({
        "ok": false,
        "error": "remote MCP expects POST /mcp"
    })));
}

/// 删除 MCP 会话的占位处理器。
#[handler]
pub(crate) async fn delete_mcp_session(res: &mut Response) {
    set_protocol_header(res);
    res.status_code(StatusCode::NO_CONTENT);
}

/// 将单个 JSON-RPC 请求分发到具体 MCP 方法。
async fn dispatch_request(
    state: Arc<AppState>,
    registry: &McpToolRegistry,
    request: JsonRpcRequest,
    inline_structured: bool,
) -> Result<Option<Value>, DispatchError> {
    let method = request.method.clone();

    match request.method.as_str() {
        "initialize" => {
            let params = decode_params::<InitializeParams>(request.params)
                .map_err(|error| DispatchError::InvalidParams(method.clone(), error))?;
            if !supported_protocol_version(params.protocol_version.as_deref()) {
                return Err(DispatchError::InvalidParams(
                    method,
                    anyhow!(
                        "unsupported initialize protocolVersion: {}",
                        params.protocol_version.unwrap_or_default()
                    ),
                ));
            }
            let result = InitializeResult {
                protocol_version: MCP_PROTOCOL_VERSION,
                capabilities: ServerCapabilities {
                    tools: Some(ToolCapabilities {
                        list_changed: false,
                    }),
                    resources: Some(ResourceCapabilities {
                        subscribe: false,
                        list_changed: false,
                    }),
                },
                server_info: ServerInfo {
                    name: state.config.app_name.clone(),
                    version: env!("CARGO_PKG_VERSION"),
                },
                instructions: MEMORY_PROTOCOL_INSTRUCTIONS.to_string(),
            };
            to_value(result)
                .map(Some)
                .map_err(|error| DispatchError::Internal(method, error))
        }
        "ping" => to_value(PingResult {})
            .map(Some)
            .map_err(|error| DispatchError::Internal(method, error)),
        "tools/list" => {
            let result = ListToolsResult {
                tools: registry
                    .definitions()
                    .into_iter()
                    .filter(|tool| {
                        !state.config.mcp_read_only || super::tools::is_read_only_tool(&tool.name)
                    })
                    .collect(),
                next_cursor: None,
            };
            to_value(result)
                .map(Some)
                .map_err(|error| DispatchError::Internal(method, error))
        }
        "resources/list" => {
            let result = ListResourcesResult {
                resources: vec![memory_protocol_resource_definition()],
                next_cursor: None,
            };
            to_value(result)
                .map(Some)
                .map_err(|error| DispatchError::Internal(method, error))
        }
        "resources/read" => {
            let params = decode_params::<ReadResourceParams>(request.params)
                .map_err(|error| DispatchError::InvalidParams(method.clone(), error))?;
            if params.uri != MEMORY_PROTOCOL_URI {
                return Err(DispatchError::InvalidParams(
                    method,
                    anyhow!("unknown MCP resource URI: {}", params.uri),
                ));
            }
            let result = ReadResourceResult {
                contents: vec![ResourceContent {
                    uri: MEMORY_PROTOCOL_URI.to_string(),
                    mime_type: "text/markdown".to_string(),
                    text: MEMORY_PROTOCOL_INSTRUCTIONS.to_string(),
                }],
            };
            to_value(result)
                .map(Some)
                .map_err(|error| DispatchError::Internal(method, error))
        }
        "tools/call" => {
            let params = decode_params::<CallToolParams>(request.params)
                .map_err(|error| DispatchError::InvalidParams(method.clone(), error))?;
            let mut result = registry.call(state, &params.name, params.arguments).await;
            if inline_structured {
                inline_structured_content(&mut result);
            }
            to_value(result)
                .map(Some)
                .map_err(|error| DispatchError::Internal(method, error))
        }
        "notifications/initialized" => {
            if request.id.is_some() {
                to_value(EmptyResult {})
                    .map(Some)
                    .map_err(|error| DispatchError::Internal(method, error))
            } else {
                Ok(None)
            }
        }
        other => Err(DispatchError::MethodNotFound(other.to_string())),
    }
}

/// 判断客户端是否显式请求将 structuredContent 内联到 content 文本块中。
///
/// Codex 等原生支持 structuredContent 的客户端默认保持紧凑文本摘要，避免双倍上下文开销；
/// 仅读取 content 文本块的客户端可通过 ?inline_structured=1 或 X-MCP-Inline-Structured: 1 开启。
fn should_inline_structured_content(req: &Request) -> bool {
    let query_enabled = req
        .query::<String>("inline_structured")
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
    if query_enabled {
        return true;
    }

    if req
        .headers()
        .get(MCP_INLINE_STRUCTURED_HEADER)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
    {
        return true;
    }

    req.headers()
        .get(USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|ua| ua.to_ascii_lowercase().contains("antigravity"))
}

fn inline_structured_content(result: &mut CallToolResult) {
    let Some(ref structured) = result.structured_content else {
        return;
    };
    if structured.is_null() {
        return;
    }
    let Ok(serialized) = serde_json::to_string(structured) else {
        return;
    };
    if serialized.is_empty() {
        return;
    }

    if let Some(ContentBlock::Text { text }) = result.content.first_mut() {
        if !text.contains(&serialized) {
            if text.trim().is_empty() {
                *text = serialized;
            } else {
                *text = format!("{}\n\n{}", text.trim(), serialized);
            }
        }
    } else {
        result.content.push(ContentBlock::Text { text: serialized });
    }
}

/// 返回 Agent 自描述记忆协议资源。
fn memory_protocol_resource_definition() -> ResourceDefinition {
    ResourceDefinition {
        uri: MEMORY_PROTOCOL_URI.to_string(),
        name: "memory_protocol".to_string(),
        title: Some("Shrimp Memory Protocol".to_string()),
        description: "Agent-facing protocol guide for using shrimp-memory-rs MCP memory tools."
            .to_string(),
        mime_type: Some("text/markdown".to_string()),
    }
}

/// 解析请求体中的 JSON。
async fn parse_json(req: &mut Request) -> Result<Value> {
    let content_length = req
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    req.parse_json_with_max_size::<Value>(MCP_JSON_BODY_MAX_BYTES)
        .await
        .with_context(|| {
            format!(
                "failed to parse MCP JSON body: max_body_bytes={}, content_length={}",
                MCP_JSON_BODY_MAX_BYTES,
                content_length.as_deref().unwrap_or("unknown")
            )
        })
}

fn parse_error_status(error: &anyhow::Error) -> StatusCode {
    if error.chain().any(|cause| {
        cause
            .downcast_ref::<ParseError>()
            .is_some_and(|error| matches!(error, ParseError::PayloadTooLarge))
    }) {
        StatusCode::PAYLOAD_TOO_LARGE
    } else {
        StatusCode::BAD_REQUEST
    }
}

/// 解码可选的 params 字段；缺省时按空对象处理。
fn decode_params<T>(params: Option<Value>) -> Result<T>
where
    T: serde::de::DeserializeOwned,
{
    let value = params.unwrap_or_else(|| Value::Object(Default::default()));
    serde_json::from_value(value).context("failed to decode MCP params")
}

/// 渲染 JSON-RPC 成功响应。
fn render_success(res: &mut Response, id: Option<Value>, result: Value) {
    res.status_code(StatusCode::OK);
    res.render(Json(JsonRpcResponse::success(id, result)));
}

/// 渲染 JSON-RPC 失败响应。
fn render_error(res: &mut Response, status: StatusCode, id: Option<Value>, error: JsonRpcError) {
    res.status_code(status);
    res.render(Json(JsonRpcResponse::<Value>::error(id, error)));
}

/// 将任意可序列化对象转换为 JSON 值。
fn to_value<T>(value: T) -> Result<Value>
where
    T: Serialize,
{
    serde_json::to_value(value).context("failed to encode MCP result")
}

/// 设置响应头里的 MCP 协议版本。
fn set_protocol_header(res: &mut Response) {
    res.headers_mut().insert(
        HeaderName::from_static("mcp-protocol-version"),
        HeaderValue::from_static(MCP_PROTOCOL_VERSION),
    );
}

/// MCP 请求分发阶段可能出现的错误。
enum DispatchError {
    InvalidParams(String, anyhow::Error),
    MethodNotFound(String),
    Internal(String, anyhow::Error),
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::mcp::protocol::{CallToolResult, ContentBlock};

    use super::inline_structured_content;
    use super::MEMORY_PROTOCOL_INSTRUCTIONS;

    #[test]
    fn memory_protocol_instructions_describe_agent_workflow() {
        assert!(MEMORY_PROTOCOL_INSTRUCTIONS.contains("MEMORY_PROTOCOL v2"));
        assert!(MEMORY_PROTOCOL_INSTRUCTIONS.contains("memory_get_current_project_context"));
        assert!(MEMORY_PROTOCOL_INSTRUCTIONS.contains("memory_find_similar_work"));
        assert!(MEMORY_PROTOCOL_INSTRUCTIONS.contains("memory_get_topic_knowledge"));
        assert!(MEMORY_PROTOCOL_INSTRUCTIONS.contains("memory_record_prompt_run"));
        assert!(!MEMORY_PROTOCOL_INSTRUCTIONS.contains("memory_record_prompt_turn"));
    }

    #[test]
    fn memory_protocol_resource_uses_stable_uri() {
        let resource = super::memory_protocol_resource_definition();
        assert_eq!(resource.uri, super::MEMORY_PROTOCOL_URI);
        assert_eq!(resource.mime_type.as_deref(), Some("text/markdown"));
    }

    #[test]
    fn inline_structured_content_appends_json_only_when_enabled() {
        let mut result = CallToolResult {
            content: vec![ContentBlock::Text {
                text: "Loaded context.".to_string(),
            }],
            structured_content: Some(json!({ "ok": true, "project": "demo-http-client" })),
            is_error: None,
        };

        inline_structured_content(&mut result);
        let ContentBlock::Text { ref text } = result.content[0];
        assert!(text.starts_with("Loaded context."));
        assert!(text.contains(r#""project":"demo-http-client""#));
    }
}
