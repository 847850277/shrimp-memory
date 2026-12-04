use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::mcp::protocol::{CallToolResult, ContentBlock, ToolAnnotations, ToolDefinition};

/// 解码工具参数；缺省时使用空对象。
pub(crate) fn decode_arguments<T>(arguments: Option<Value>) -> Result<T>
where
    T: DeserializeOwned,
{
    let value = arguments.unwrap_or_else(empty_object);
    serde_json::from_value(value).context("failed to decode tool arguments")
}

/// 构造成功的工具返回结果，同时带上结构化内容。
pub(crate) fn success_result<T>(text: impl Into<String>, structured: T) -> Result<CallToolResult>
where
    T: Serialize,
{
    Ok(CallToolResult {
        content: vec![ContentBlock::Text { text: text.into() }],
        structured_content: Some(
            serde_json::to_value(structured).context("failed to encode tool result")?,
        ),
        is_error: None,
    })
}

/// 构造失败的工具返回结果。
pub(crate) fn error_result(message: impl Into<String>) -> CallToolResult {
    CallToolResult {
        content: vec![ContentBlock::Text {
            text: message.into(),
        }],
        structured_content: None,
        is_error: Some(true),
    }
}

/// 生成只读工具注解。
#[allow(dead_code)]
pub(crate) fn read_only_annotations() -> ToolAnnotations {
    ToolAnnotations {
        read_only_hint: Some(true),
        destructive_hint: Some(false),
        idempotent_hint: Some(true),
        open_world_hint: Some(false),
    }
}

/// 生成写入型工具注解。
pub(crate) fn write_annotations() -> ToolAnnotations {
    ToolAnnotations {
        read_only_hint: Some(false),
        destructive_hint: Some(false),
        idempotent_hint: Some(false),
        open_world_hint: Some(false),
    }
}

/// 构造统一格式的工具定义对象。
pub(crate) fn tool_definition(
    name: &str,
    title: &str,
    description: &str,
    input_schema: Value,
    output_schema: Value,
    annotations: ToolAnnotations,
) -> ToolDefinition {
    ToolDefinition {
        name: name.to_string(),
        title: title.to_string(),
        description: description.to_string(),
        input_schema,
        output_schema: Some(output_schema),
        annotations: Some(annotations),
    }
}

/// 返回一个空 JSON 对象。
pub(crate) fn empty_object() -> Value {
    Value::Object(Map::new())
}

/// 构造 object 类型的 JSON Schema。
pub(crate) fn object_schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

pub(crate) fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}
