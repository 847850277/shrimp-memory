use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rbatis::rbdc::decimal::{Decimal, RoundingMode};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::PromptRun;
use crate::storage::PromptRunPoolRef;

use super::common::{
    format_mysql_datetime, parse_mysql_datetime_from_east8,
    parse_optional_mysql_datetime_from_east8, parse_optional_uuid,
};

/// `prompt_runs` 表的入库模型。
///
/// 用于把 `PromptRun` 展开成适合 SQL 写入的列值。
#[allow(dead_code)]
#[derive(Debug, Serialize)]
pub(crate) struct PromptRunInsertModel {
    id: String,
    prompt_memory_id: Option<String>,
    source: String,
    session_id: Option<String>,
    project: Option<String>,
    request_text: String,
    response_text: Option<String>,
    response_summary: Option<String>,
    feedback: Option<String>,
    outcome: Option<String>,
    duration_seconds: Option<Decimal>,
    metadata: String,
    memory_extracted_at: Option<String>,
    created_at: String,
}

/// `prompt_runs` 表的 digest 更新模型。
///
/// LLM digest 后台任务只补写摘要和 metadata，不改原始 request / response。
#[derive(Debug, Serialize)]
pub(crate) struct PromptRunDigestUpdateModel {
    id: String,
    response_summary: Option<String>,
    metadata: String,
}

/// `prompt_runs` 表的提示记忆绑定更新模型。
#[derive(Debug, Serialize)]
pub(crate) struct PromptRunMemoryBindingModel {
    id: String,
    prompt_memory_id: String,
}

/// `prompt_runs` 表的记忆提取完成标记模型。
#[derive(Debug, Serialize)]
pub(crate) struct PromptRunMemoryExtractedModel {
    ids: Vec<String>,
    memory_extracted_at: String,
}

/// prompt_memory 自动归纳 worker 的未绑定 run 候选池查询模型。
#[derive(Debug, Serialize)]
pub(crate) struct PromptRunUnboundPoolModel {
    project: String,
    after_created_at: Option<String>,
    after_id: Option<String>,
    limit: u64,
}

/// prompt_memory 自动归纳 worker 的待扫描项目查询模型。
#[derive(Debug, Serialize)]
pub(crate) struct PromptRunUnboundProjectScanModel {
    min_selected_runs: usize,
    project_filter: Option<String>,
    limit: u64,
    offset: u64,
}

impl PromptRunDigestUpdateModel {
    pub(crate) fn from_domain(prompt_run: &PromptRun) -> Result<Self> {
        Ok(Self {
            id: prompt_run.id.to_string(),
            response_summary: prompt_run.response_summary.clone(),
            metadata: serde_json::to_string(&prompt_run.metadata)?,
        })
    }
}

impl PromptRunMemoryBindingModel {
    pub(crate) fn new(prompt_run_id: Uuid, prompt_memory_id: Uuid) -> Self {
        Self {
            id: prompt_run_id.to_string(),
            prompt_memory_id: prompt_memory_id.to_string(),
        }
    }
}

impl PromptRunMemoryExtractedModel {
    pub(crate) fn new(prompt_run_ids: &[Uuid], extracted_at: DateTime<Utc>) -> Self {
        Self {
            ids: prompt_run_ids.iter().map(Uuid::to_string).collect(),
            memory_extracted_at: format_mysql_datetime(extracted_at),
        }
    }
}

impl PromptRunUnboundPoolModel {
    pub(crate) fn for_project(
        project: &str,
        after: Option<(DateTime<Utc>, Uuid)>,
        limit: u64,
    ) -> Self {
        Self {
            project: project.to_string(),
            after_created_at: after.map(|(time, _)| format_mysql_datetime(time)),
            after_id: after.map(|(_, id)| id.to_string()),
            // 最大窗口 200 条，另取 1 条确认能否继续滑动。
            limit: limit.clamp(1, 201),
        }
    }
}

impl PromptRunUnboundProjectScanModel {
    pub(crate) fn new(
        min_selected_runs: usize,
        project_filter: Option<&str>,
        limit: u64,
        offset: u64,
    ) -> Self {
        Self {
            min_selected_runs: min_selected_runs.max(1),
            project_filter: project_filter
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            limit: limit.clamp(1, 500),
            offset,
        }
    }
}

impl PromptRunInsertModel {
    /// 从领域层提示词执行记录对象构造入库模型。
    #[allow(dead_code)]
    pub(crate) fn from_domain(prompt_run: &PromptRun) -> Result<Self> {
        Ok(Self {
            id: prompt_run.id.to_string(),
            prompt_memory_id: prompt_run.prompt_memory_id.map(|value| value.to_string()),
            source: prompt_run.source.clone(),
            session_id: prompt_run.session_id.clone(),
            project: prompt_run.project.clone(),
            request_text: prompt_run.request_text.clone(),
            response_text: prompt_run.response_text.clone(),
            response_summary: prompt_run.response_summary.clone(),
            feedback: prompt_run.feedback.clone(),
            outcome: prompt_run.outcome.clone(),
            duration_seconds: prompt_run
                .duration_seconds
                .as_ref()
                .map(|seconds| Decimal(seconds.with_scale_round(3, RoundingMode::HalfUp))),
            metadata: serde_json::to_string(&prompt_run.metadata)?,
            memory_extracted_at: prompt_run.memory_extracted_at.map(format_mysql_datetime),
            created_at: format_mysql_datetime(prompt_run.created_at),
        })
    }
}

/// `prompt_runs` 表的回读模型。
///
/// 用于承接 SQL 查询结果，并在上层恢复成领域对象。
#[derive(Debug, Deserialize)]
pub(crate) struct PromptRunRowModel {
    id: String,
    prompt_memory_id: Option<String>,
    source: String,
    session_id: Option<String>,
    project: Option<String>,
    request_text: String,
    response_text: Option<String>,
    response_summary: Option<String>,
    // Preserve SQL NULL separately from an actual empty string: the MySQL
    // driver decodes nullable text as empty bytes. Only recall selects these.
    #[serde(default)]
    recall_response_text_is_null: u64,
    #[serde(default)]
    recall_response_summary_is_null: u64,
    feedback: Option<String>,
    outcome: Option<String>,
    duration_seconds: Option<Decimal>,
    metadata: String,
    #[serde(default)]
    memory_extracted_at: Option<String>,
    created_at: String,
}

/// prompt_memory 自动归纳 worker 的待扫描项目回读模型。
#[derive(Debug, Deserialize)]
pub(crate) struct PromptRunProjectRowModel {
    project: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct PromptRunPoolRefRowModel {
    id: String,
    created_at: String,
}

impl PromptRunPoolRefRowModel {
    pub(crate) fn into_domain(self) -> Result<PromptRunPoolRef> {
        Ok(PromptRunPoolRef {
            id: Uuid::parse_str(&self.id).context("invalid prompt run pool reference id")?,
            created_at: parse_mysql_datetime_from_east8(&self.created_at)?,
        })
    }
}

impl PromptRunProjectRowModel {
    pub(crate) fn into_project(self) -> Option<String> {
        self.project
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    }
}

impl PromptRunRowModel {
    /// 将查询结果恢复为领域层 `PromptRun`。
    pub(crate) fn into_domain(self) -> Result<PromptRun> {
        Ok(PromptRun {
            id: Uuid::parse_str(&self.id)
                .with_context(|| format!("failed to parse prompt run id: {}", self.id))?,
            prompt_memory_id: parse_optional_uuid(
                self.prompt_memory_id.as_deref(),
                "prompt memory id on prompt run",
            )?,
            source: self.source,
            session_id: self.session_id,
            project: self.project,
            request_text: self.request_text,
            response_text: if self.recall_response_text_is_null != 0 {
                None
            } else {
                self.response_text
            },
            response_summary: if self.recall_response_summary_is_null != 0 {
                None
            } else {
                self.response_summary
            },
            feedback: self.feedback,
            outcome: self.outcome,
            duration_seconds: self.duration_seconds.map(|value| value.0),
            metadata: serde_json::from_str(&self.metadata).with_context(|| {
                format!("failed to parse prompt run metadata: {}", self.metadata)
            })?,
            memory_extracted_at: parse_optional_mysql_datetime_from_east8(
                self.memory_extracted_at.as_deref(),
                "prompt run memory_extracted_at",
            )?,
            created_at: parse_mysql_datetime_from_east8(&self.created_at)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn duration_survives_api_storage_and_response_conversion() {
        for value in [
            None,
            Some("null"),
            Some("0"),
            Some("0.1"),
            Some("12.345"),
            Some("999999999.999"),
        ] {
            let mut input = json!({"source": "test", "request_text": "request"});
            if let Some(value) = value {
                input["duration_seconds"] = serde_json::from_str(value).unwrap();
            }
            let request: crate::api::CreatePromptRunRequest =
                serde_json::from_value(input).unwrap();
            let expected = request.duration_seconds.clone();
            let insert = PromptRunInsertModel::from_domain(&request.into_domain()).unwrap();
            // Exercise the same rbs representation used by the SQL mapper.
            let row: PromptRunRowModel = rbs::from_value(rbs::to_value(&insert).unwrap()).unwrap();
            let result = row.into_domain().unwrap();
            assert_eq!(result.duration_seconds, expected);
            let output = serde_json::to_value(result).unwrap();
            match expected {
                Some(expected) => {
                    assert!(output["duration_seconds"].is_number());
                    let actual: bigdecimal::BigDecimal =
                        output["duration_seconds"].to_string().parse().unwrap();
                    assert_eq!(actual, expected);
                }
                None => assert!(output["duration_seconds"].is_null()),
            }
        }
    }

    #[test]
    fn duration_encoding_uses_three_decimal_places_and_decimal_rounding() {
        for (seconds, expected) in [
            ("0.1", "0.100"),
            ("1.2344", "1.234"),
            ("1.2345", "1.235"),
            ("1.23449999999999999999999999", "1.234"),
        ] {
            let seconds: serde_json::Number = seconds.parse().unwrap();
            let request: crate::api::CreatePromptRunRequest = serde_json::from_value(json!({
                "source": "test", "request_text": "request", "duration_seconds": seconds
            }))
            .unwrap();
            let insert = PromptRunInsertModel::from_domain(&request.into_domain()).unwrap();
            let encoded = rbs::to_value(&insert).unwrap();
            assert_eq!(
                encoded["duration_seconds"],
                rbs::Value::Ext(
                    "Decimal",
                    Box::new(rbs::Value::String(expected.to_string()))
                )
            );
        }
    }

    #[test]
    fn duration_reads_both_existing_double_and_mysql_decimal_values() {
        let request: crate::api::CreatePromptRunRequest = serde_json::from_value(json!({
            "source": "test", "request_text": "request"
        }))
        .unwrap();
        let insert = PromptRunInsertModel::from_domain(&request.into_domain()).unwrap();
        for value in [
            rbs::Value::F64(12.345),
            rbs::Value::Ext(
                "Decimal",
                Box::new(rbs::Value::String("12.345".to_string())),
            ),
        ] {
            let mut encoded = rbs::to_value(&insert).unwrap();
            encoded["duration_seconds"] = value;
            let row: PromptRunRowModel = rbs::from_value(encoded).unwrap();
            assert_eq!(
                row.into_domain().unwrap().duration_seconds,
                Some("12.345".parse().unwrap())
            );
        }
    }
}
