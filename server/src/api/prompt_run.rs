use bigdecimal::BigDecimal;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::domain::PromptRun;

/// MCP / Web 层创建提示词执行记录的请求体。
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct CreatePromptRunRequest {
    pub id: Option<Uuid>,
    pub prompt_memory_id: Option<Uuid>,
    pub source: String,
    pub session_id: Option<String>,
    pub project: Option<String>,
    pub request_text: String,
    pub response_text: Option<String>,
    pub response_summary: Option<String>,
    pub feedback: Option<String>,
    pub outcome: Option<String>,
    #[serde(default, with = "bigdecimal::serde::json_num_option")]
    pub duration_seconds: Option<BigDecimal>,
    #[serde(default = "default_metadata")]
    pub metadata: Value,
    pub created_at: Option<DateTime<Utc>>,
}

impl CreatePromptRunRequest {
    /// 将请求体转换为领域层 `PromptRun`。
    pub(crate) fn into_domain(self) -> PromptRun {
        PromptRun {
            id: self.id.unwrap_or_else(Uuid::new_v4),
            prompt_memory_id: self.prompt_memory_id,
            source: self.source,
            session_id: self.session_id,
            project: self.project,
            request_text: self.request_text,
            response_text: self.response_text,
            response_summary: self.response_summary,
            feedback: self.feedback,
            outcome: self.outcome,
            duration_seconds: self.duration_seconds,
            metadata: self.metadata,
            memory_extracted_at: None,
            created_at: self.created_at.unwrap_or_else(Utc::now),
        }
    }
}

/// 提示词执行记录响应体。
#[derive(Serialize)]
pub(crate) struct PromptRunResponse {
    pub ok: bool,
    pub prompt_run: PromptRun,
}

fn default_metadata() -> Value {
    Value::Object(Default::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_keeps_decimal_precision_through_json_value_and_domain() {
        // MCP decodes JSON into Value before decoding the tool arguments.
        for number in ["1.23449999999999999999999999", "999999999.999", "1e-3", "0"] {
            let raw = format!(
                r#"{{"source":"test","request_text":"request","duration_seconds":{number}}}"#
            );
            let arguments: Value = serde_json::from_str(&raw).unwrap();
            let request: CreatePromptRunRequest = serde_json::from_value(arguments).unwrap();
            let expected: BigDecimal = number.parse().unwrap();
            assert_eq!(request.duration_seconds.as_ref(), Some(&expected));

            let response = PromptRunResponse {
                ok: true,
                prompt_run: request.into_domain(),
            };
            let encoded = serde_json::to_value(response).unwrap();
            let value = &encoded["prompt_run"]["duration_seconds"];
            assert!(value.is_number());
            assert_eq!(value.to_string().parse::<BigDecimal>().unwrap(), expected);
        }
    }

    #[test]
    fn duration_accepts_omitted_and_null_values() {
        for raw in [
            r#"{"source":"test","request_text":"request"}"#,
            r#"{"source":"test","request_text":"request","duration_seconds":null}"#,
        ] {
            let request: CreatePromptRunRequest = serde_json::from_str(raw).unwrap();
            assert!(request.duration_seconds.is_none());
            let encoded = serde_json::to_value(request.into_domain()).unwrap();
            assert!(encoded["duration_seconds"].is_null());
        }
    }

    #[test]
    fn duration_requires_a_json_number_or_null() {
        for value in [
            r#""12.345""#,
            r#""NaN""#,
            "NaN",
            "Infinity",
            "true",
            "{}",
            "[]",
        ] {
            let raw = format!(
                r#"{{"source":"test","request_text":"request","duration_seconds":{value}}}"#
            );
            assert!(serde_json::from_str::<CreatePromptRunRequest>(&raw).is_err());
        }
    }
}
