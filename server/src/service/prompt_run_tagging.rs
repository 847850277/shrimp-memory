use std::{fs, sync::Arc, time::Duration};

use anyhow::{anyhow, ensure, Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::time::sleep;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::{
    config::{LlmDigestConfig, PromptRunDigestConfig},
    domain::{PromptRun, PromptRunTag},
};

use super::llm_client::{
    build_llm_http_client, is_non_retryable_llm_error, is_rate_limited_llm_error,
    llm_provider_attempts, llm_provider_retry_delay, send_llm_request, ChatCompletionRequest,
    ChatMessage,
};

const PROMPT_RUN_DIGEST_PROMPT_PATH: &str = "prompts/prompt_run_digest.md";
const PROMPT_RUN_DIGEST_MAX_TOKENS: u32 = 4_096;
const DIGEST_METADATA_MAX_CHARS: usize = 4_000;
const DIGEST_TOOL_CALL_PREVIEW_LIMIT: usize = 8;
const DIGEST_TOOL_CALL_FIELD_MAX_CHARS: usize = 120;

/// prompt_run digest 生成器。
///
/// 生产环境可以接 OpenAI-compatible LLM；测试或本地开发可以替换成 fake/noop。
#[async_trait]
pub(crate) trait PromptRunDigestGenerator: Send + Sync {
    fn llm_timeout(&self) -> Duration {
        Duration::ZERO
    }

    async fn generate(&self, prompt_run: &PromptRun, generated_by: &str)
        -> Result<PromptRunDigest>;
}

/// LLM 生成的一张轻量分类卡片。
#[derive(Clone, Debug)]
pub(crate) struct PromptRunDigest {
    pub one_line_summary: Option<String>,
    pub tags: Vec<PromptRunDigestTag>,
    pub source: String,
    pub metadata: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct PromptRunDigestTag {
    pub tag_type: String,
    pub tag_value: String,
    pub label: Option<String>,
    pub confidence: Option<f32>,
    pub evidence: Option<String>,
}

pub(crate) fn build_prompt_run_digest_generator(
    config: &PromptRunDigestConfig,
) -> Result<Arc<dyn PromptRunDigestGenerator>> {
    match config.llm_config() {
        None => Ok(Arc::new(DisabledPromptRunDigestGenerator)),
        Some(config) => Ok(Arc::new(LlmPromptRunDigestGenerator::new(config.clone())?)),
    }
}

/// 把 LLM digest 写回 prompt_run。
pub(crate) fn apply_prompt_run_digest(
    prompt_run: &mut PromptRun,
    digest: &PromptRunDigest,
    generated_by: &str,
) {
    if let Some(summary) = digest
        .one_line_summary
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        prompt_run.response_summary = Some(summary.to_string());
    }

    let digest_metadata = json!({
        "version": "llm_digest_v1",
        "generated_by": generated_by,
        "source": digest.source,
        "one_line_summary": digest.one_line_summary,
        "tags": digest.tags,
        "provider_metadata": digest.metadata,
    });

    match &mut prompt_run.metadata {
        Value::Object(metadata) => {
            metadata.insert("prompt_run_digest".to_string(), digest_metadata);
        }
        metadata => {
            let original_metadata = std::mem::replace(metadata, Value::Null);
            *metadata = json!({
                "original_metadata": original_metadata,
                "prompt_run_digest": digest_metadata,
            });
        }
    }
}

/// 把 LLM digest 标签转换成可落库的 prompt_run_tags。
pub(crate) fn build_prompt_run_tags_from_digest(
    prompt_run: &PromptRun,
    digest: &PromptRunDigest,
    status: &str,
    created_at: DateTime<Utc>,
    generated_by: &str,
) -> Result<Vec<PromptRunTag>> {
    let source = normalize_tag_source(&digest.source);
    let status = normalize_tag_status(status);
    let mut prompt_run_tags = Vec::with_capacity(digest.tags.len().min(5));

    for tag in digest.tags.iter().take(5) {
        prompt_run_tags.push(build_prompt_run_tag(
            None,
            prompt_run,
            &tag.tag_type,
            &tag.tag_value,
            tag.label.clone(),
            source.clone(),
            tag.confidence,
            tag.evidence.clone(),
            status.clone(),
            json!({
                "classifier": "llm_digest_v1",
                "generated_by": generated_by,
                "one_line_summary": digest.one_line_summary,
                "provider_metadata": digest.metadata,
            }),
            created_at,
        )?);
    }

    Ok(prompt_run_tags)
}

/// 构造一条 prompt_run 标签，并使用确定性 ID 支持幂等 upsert。
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_prompt_run_tag(
    id: Option<Uuid>,
    prompt_run: &PromptRun,
    tag_type: &str,
    tag_value: &str,
    label: Option<String>,
    source: String,
    confidence: Option<f32>,
    evidence: Option<String>,
    status: String,
    metadata: Value,
    created_at: DateTime<Utc>,
) -> Result<PromptRunTag> {
    let tag_type = normalize_tag_token(tag_type);
    let tag_value = normalize_tag_token(tag_value);
    let source = normalize_tag_source(&source);
    let status = normalize_tag_status(&status);
    ensure!(!tag_type.is_empty(), "tag_type must not be empty");
    ensure!(!tag_value.is_empty(), "tag_value must not be empty");

    Ok(PromptRunTag {
        id: id.unwrap_or_else(|| {
            deterministic_prompt_run_tag_id(prompt_run.id, &tag_type, &tag_value, &source)
        }),
        prompt_run_id: prompt_run.id,
        prompt_memory_id: prompt_run.prompt_memory_id,
        project: prompt_run.project.clone(),
        tag_type,
        tag_value,
        label,
        source,
        confidence: confidence.map(|value| value.clamp(0.0, 1.0)),
        evidence,
        status,
        metadata,
        created_at,
    })
}

/// 根据 run、标签和值生成稳定 ID，避免重复分类产生重复标签。
pub(crate) fn deterministic_prompt_run_tag_id(
    prompt_run_id: Uuid,
    tag_type: &str,
    tag_value: &str,
    source: &str,
) -> Uuid {
    let key = format!("prompt_run_tag:{prompt_run_id}:{tag_type}:{tag_value}:{source}");
    Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes())
}

pub(crate) fn normalize_tag_token(value: &str) -> String {
    value
        .trim()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("_")
}

pub(crate) fn normalize_tag_source(value: &str) -> String {
    let normalized = normalize_tag_token(value);
    if normalized.is_empty() {
        "system".to_string()
    } else {
        normalized
    }
}

pub(crate) fn normalize_tag_status(value: &str) -> String {
    let normalized = normalize_tag_token(value);
    if normalized.is_empty() {
        "active".to_string()
    } else {
        normalized
    }
}

struct DisabledPromptRunDigestGenerator;

#[async_trait]
impl PromptRunDigestGenerator for DisabledPromptRunDigestGenerator {
    async fn generate(
        &self,
        _prompt_run: &PromptRun,
        _generated_by: &str,
    ) -> Result<PromptRunDigest> {
        Ok(PromptRunDigest {
            one_line_summary: None,
            tags: Vec::new(),
            source: "disabled".to_string(),
            metadata: json!({"backend": "disabled"}),
        })
    }
}

struct LlmPromptRunDigestGenerator {
    client: reqwest::Client,
    config: LlmDigestConfig,
    system_prompt: String,
}

impl LlmPromptRunDigestGenerator {
    fn new(config: LlmDigestConfig) -> Result<Self> {
        let client = build_llm_http_client(config.timeout_seconds)?;
        let system_prompt = load_digest_system_prompt(PROMPT_RUN_DIGEST_PROMPT_PATH)?;
        info!(
            prompt_path = %PROMPT_RUN_DIGEST_PROMPT_PATH,
            prompt_chars = system_prompt.chars().count(),
            log_mode = config.log_mode.as_str(),
            "prompt run digest system prompt loaded"
        );

        Ok(Self {
            client,
            config,
            system_prompt,
        })
    }
}

#[async_trait]
impl PromptRunDigestGenerator for LlmPromptRunDigestGenerator {
    fn llm_timeout(&self) -> Duration {
        Duration::from_secs(self.config.timeout_seconds)
    }

    async fn generate(
        &self,
        prompt_run: &PromptRun,
        generated_by: &str,
    ) -> Result<PromptRunDigest> {
        let max_attempts = llm_provider_attempts(6);
        let mut last_error = None;
        // provider 内部只重试短暂网络/5xx；429 交给共享冷却和持久化 job 延后处理。
        for attempt in 1..=max_attempts {
            info!(
                prompt_run_id = %prompt_run.id,
                attempt,
                max_attempts,
                model = %self.config.model,
                base_url = self.config.provider.diagnostic_url(&self.config.base_url),
                provider = self.config.provider.as_str(),
                generated_by,
                "LLM provider digest attempt started"
            );
            match self.generate_once(prompt_run, generated_by).await {
                Ok(digest) => {
                    info!(
                        prompt_run_id = %prompt_run.id,
                        attempt,
                        digest_tag_count = digest.tags.len(),
                        has_summary = digest.one_line_summary.is_some(),
                        provider = self.config.provider.as_str(),
                        "LLM provider digest attempt succeeded"
                    );
                    return Ok(digest);
                }
                Err(error) => {
                    let non_retryable = is_non_retryable_llm_error(&error);
                    let rate_limited = is_rate_limited_llm_error(&error);
                    warn!(
                        prompt_run_id = %prompt_run.id,
                        attempt,
                        max_attempts,
                        error = %error,
                        non_retryable,
                        rate_limited,
                        provider = self.config.provider.as_str(),
                        "LLM provider digest attempt failed"
                    );
                    last_error = Some(error);

                    if non_retryable || rate_limited {
                        warn!(
                            prompt_run_id = %prompt_run.id,
                            attempt,
                            non_retryable,
                            rate_limited,
                            provider = self.config.provider.as_str(),
                            "LLM provider digest retry aborted"
                        );
                        break;
                    }

                    if attempt < max_attempts {
                        let retry_delay = llm_provider_retry_delay(attempt);
                        info!(
                            prompt_run_id = %prompt_run.id,
                            attempt,
                            retry_delay_ms = retry_delay.as_millis(),
                            provider = self.config.provider.as_str(),
                            "LLM provider digest retry scheduled"
                        );
                        sleep(retry_delay).await;
                    }
                }
            }
        }

        Err(last_error
            .unwrap_or_else(|| anyhow!("LLM provider digest failed without captured error"))
            .context("LLM provider digest failed after provider attempts"))
    }
}

impl LlmPromptRunDigestGenerator {
    async fn generate_once(
        &self,
        prompt_run: &PromptRun,
        generated_by: &str,
    ) -> Result<PromptRunDigest> {
        let request_body = ChatCompletionRequest::with_max_tokens(
            &self.config,
            vec![
                ChatMessage::system(self.system_prompt.clone()),
                ChatMessage::user(build_digest_user_prompt(prompt_run)),
            ],
            self.config.max_tokens.min(PROMPT_RUN_DIGEST_MAX_TOKENS),
        );
        let endpoint = self.config.chat_completions_url()?;
        let diagnostic_endpoint = self.config.provider.diagnostic_url(&endpoint);
        let user_prompt_chars = request_body.message_content_chars(1);
        let system_prompt_chars = request_body.message_content_chars(0);
        let message_char_counts = request_body.message_char_counts();
        let total_message_chars = message_char_counts.iter().sum::<usize>();
        let message_roles = request_body.message_roles();

        debug!(
            prompt_run_id = %prompt_run.id,
            generated_by,
            endpoint = diagnostic_endpoint,
            provider = self.config.provider.as_str(),
            model = %request_body.model(),
            max_tokens = request_body.max_tokens(),
            temperature = request_body.temperature(),
            timeout_seconds = self.config.timeout_seconds,
            stream = request_body.stream(),
            user_prompt_chars,
            "LLM provider digest HTTP request prepared"
        );
        info!(
            log_mode = self.config.log_mode.as_str(),
            prompt_run_id = %prompt_run.id,
            generated_by,
            endpoint = diagnostic_endpoint,
            provider = self.config.provider.as_str(),
            model = %request_body.model(),
            max_tokens = request_body.max_tokens(),
            temperature = request_body.temperature(),
            timeout_seconds = self.config.timeout_seconds,
            stream = request_body.stream(),
            message_count = request_body.message_count(),
            total_message_chars,
            message_char_counts = ?message_char_counts,
            message_roles = ?message_roles,
            system_prompt_chars,
            user_prompt_chars,
            "LLM provider digest request prepared"
        );

        let context = format!(
            "prompt_run_id={} generated_by={generated_by}",
            prompt_run.id
        );
        let content = send_llm_request(
            &self.client,
            &endpoint,
            &self.config.api_key,
            &request_body,
            self.config.timeout_seconds,
            self.config.log_mode,
            "digest",
            Some(&context),
        )
        .await?;
        let digest = parse_llm_digest_content(&content)?;
        info!(
            prompt_run_id = %prompt_run.id,
            generated_by,
            parsed_tag_count = digest.tags.len(),
            one_line_summary = %digest.one_line_summary,
            provider = self.config.provider.as_str(),
            "LLM provider digest JSON parsed"
        );

        Ok(PromptRunDigest {
            one_line_summary: Some(digest.one_line_summary),
            tags: digest.tags,
            source: "llm".to_string(),
            metadata: json!({
                "provider": self.config.provider.as_str(),
                "model": self.config.model,
                "base_url": self.config.provider.diagnostic_url(&self.config.base_url),
                "generated_by": generated_by,
            }),
        })
    }
}

#[derive(Deserialize)]
struct LlmDigestResponse {
    one_line_summary: String,
    tags: Vec<PromptRunDigestTag>,
}

fn parse_llm_digest_content(content: &str) -> Result<LlmDigestResponse> {
    let json_text = extract_json_object(content)
        .ok_or_else(|| anyhow!("LLM provider digest response did not contain a JSON object"))?;
    let mut digest: LlmDigestResponse = serde_json::from_str(json_text).with_context(|| {
        format!(
            "failed to parse LLM provider digest JSON: {}",
            compact_text(content, 500)
        )
    })?;

    digest.one_line_summary = collapse_whitespace(&digest.one_line_summary);
    ensure!(
        !digest.one_line_summary.is_empty(),
        "LLM digest one_line_summary must not be empty"
    );

    digest.tags = digest
        .tags
        .into_iter()
        .filter_map(normalize_llm_tag)
        .take(5)
        .collect();
    ensure!(!digest.tags.is_empty(), "LLM digest tags must not be empty");

    Ok(digest)
}

fn normalize_llm_tag(mut tag: PromptRunDigestTag) -> Option<PromptRunDigestTag> {
    tag.tag_type = normalize_tag_token(&tag.tag_type);
    tag.tag_value = normalize_tag_token(&tag.tag_value);
    if tag.tag_type.is_empty() || tag.tag_value.is_empty() {
        return None;
    }
    tag.label = tag
        .label
        .map(|value| collapse_whitespace(&value))
        .filter(|value| !value.is_empty());
    tag.evidence = tag
        .evidence
        .map(|value| compact_text(&value, 160))
        .filter(|value| !value.is_empty());
    tag.confidence = tag
        .confidence
        .filter(|value| value.is_finite())
        .map(|value| value.clamp(0.0, 1.0));
    Some(tag)
}

fn extract_json_object(content: &str) -> Option<&str> {
    let trimmed = content.trim();
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        return Some(trimmed);
    }

    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    if start <= end {
        Some(&trimmed[start..=end])
    } else {
        None
    }
}

fn load_digest_system_prompt(path: &str) -> Result<String> {
    let prompt = fs::read_to_string(path)
        .with_context(|| format!("failed to read prompt run digest prompt file: {path}"))?;
    let prompt = prompt.trim().to_string();
    ensure!(
        !prompt.is_empty(),
        "prompt run digest prompt file must not be empty: {path}"
    );
    Ok(prompt)
}

fn build_digest_user_prompt(prompt_run: &PromptRun) -> String {
    let metadata_summary = build_digest_metadata_summary(&prompt_run.metadata);
    json!({
        "task": "summarize_and_classify_prompt_run",
        "prompt_run": {
            "source": prompt_run.source,
            "session_id": prompt_run.session_id,
            "project": prompt_run.project,
            "outcome": prompt_run.outcome,
            "feedback": prompt_run.feedback,
            "request_text": compact_text(&prompt_run.request_text, 4000),
            "response_summary": prompt_run.response_summary.as_deref().map(|value| compact_text(value, 1500)),
            "response_text": prompt_run.response_text.as_deref().map(|value| compact_text(value, 6000)),
            "metadata": compact_json(&metadata_summary, DIGEST_METADATA_MAX_CHARS),
        }
    })
    .to_string()
}

fn build_digest_metadata_summary(metadata: &Value) -> Value {
    let Some(object) = metadata.as_object() else {
        return metadata.clone();
    };

    let mut summary = serde_json::Map::new();
    for (key, value) in object {
        if key == "tool_calls" || key == "prompt_run_digest" {
            continue;
        }
        summary.insert(key.clone(), value.clone());
    }

    if let Some(tool_calls) = object.get("tool_calls").and_then(Value::as_array) {
        if !summary.contains_key("tool_call_count") && !tool_calls.is_empty() {
            summary.insert("tool_call_count".to_string(), json!(tool_calls.len()));
        }

        let mut preview = tool_calls
            .iter()
            .take(DIGEST_TOOL_CALL_PREVIEW_LIMIT)
            .filter_map(compact_tool_call_preview)
            .collect::<Vec<_>>();

        while !preview.is_empty() {
            summary.insert(
                "tool_calls_preview".to_string(),
                Value::Array(preview.clone()),
            );
            let within_budget = serde_json::to_string(&Value::Object(summary.clone()))
                .map(|serialized| serialized.chars().count() <= DIGEST_METADATA_MAX_CHARS)
                .unwrap_or(true);
            if within_budget {
                break;
            }
            preview.pop();
            if preview.is_empty() {
                summary.remove("tool_calls_preview");
            }
        }
    }

    Value::Object(summary)
}

fn compact_tool_call_preview(item: &Value) -> Option<Value> {
    let object = item.as_object()?;
    let mut preview = serde_json::Map::new();

    if let Some(tool_name) = object
        .get("tool_name")
        .and_then(Value::as_str)
        .map(|value| truncate_preview_text(value, DIGEST_TOOL_CALL_FIELD_MAX_CHARS))
        .filter(|value| !value.is_empty())
    {
        preview.insert("tool_name".to_string(), Value::String(tool_name));
    }

    if let Some(command) = object.get("command").and_then(compact_tool_call_command) {
        preview.insert("command".to_string(), Value::String(command));
    } else if let Some(arguments_preview) = object
        .get("arguments_preview")
        .and_then(compact_tool_call_arguments_preview)
    {
        preview.insert(
            "arguments_preview".to_string(),
            Value::String(arguments_preview),
        );
    }

    if let Some(status) = object
        .get("status")
        .and_then(Value::as_str)
        .map(|value| truncate_preview_text(value, 64))
        .filter(|value| !value.is_empty())
    {
        preview.insert("status".to_string(), Value::String(status));
    }

    if let Some(exit_code) = object.get("exit_code").filter(|value| !value.is_null()) {
        preview.insert("exit_code".to_string(), exit_code.clone());
    }

    if preview.is_empty() {
        None
    } else {
        Some(Value::Object(preview))
    }
}

fn compact_tool_call_command(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let trimmed = truncate_preview_text(text, DIGEST_TOOL_CALL_FIELD_MAX_CHARS);
            (!trimmed.is_empty()).then_some(trimmed)
        }
        Value::Array(items) => {
            let parts = items
                .iter()
                .filter_map(Value::as_str)
                .map(collapse_whitespace)
                .filter(|item| !item.is_empty())
                .collect::<Vec<_>>();
            if parts.is_empty() {
                None
            } else {
                Some(truncate_preview_text(
                    &parts.join(" "),
                    DIGEST_TOOL_CALL_FIELD_MAX_CHARS,
                ))
            }
        }
        _ => None,
    }
}

fn compact_tool_call_arguments_preview(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let trimmed = truncate_preview_text(text, DIGEST_TOOL_CALL_FIELD_MAX_CHARS);
            (!trimmed.is_empty()).then_some(trimmed)
        }
        Value::Null => None,
        other => serde_json::to_string(other)
            .ok()
            .map(|serialized| truncate_preview_text(&serialized, DIGEST_TOOL_CALL_FIELD_MAX_CHARS))
            .filter(|trimmed| !trimmed.is_empty()),
    }
}

fn truncate_preview_text(value: &str, max_chars: usize) -> String {
    let collapsed = collapse_whitespace(value);
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    if max_chars <= 3 {
        return collapsed.chars().take(max_chars).collect();
    }

    let mut output = collapsed.chars().take(max_chars - 3).collect::<String>();
    output.push_str("...");
    output
}

fn compact_json(value: &Value, max_chars: usize) -> String {
    serde_json::to_string(value)
        .map(|value| compact_text(&value, max_chars))
        .unwrap_or_else(|_| "{}".to_string())
}

fn compact_text(value: &str, max_chars: usize) -> String {
    let collapsed = collapse_whitespace(value);
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }

    let mut output = collapsed.chars().take(max_chars).collect::<String>();
    output.push_str("...");
    output
}

fn collapse_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use serde_json::{json, Value};
    use uuid::Uuid;

    use crate::domain::PromptRun;

    use super::{
        build_digest_metadata_summary, build_digest_user_prompt, deterministic_prompt_run_tag_id,
        extract_json_object, parse_llm_digest_content, PromptRunDigestTag,
    };

    #[test]
    fn deterministic_tag_id_is_stable() {
        let prompt_run_id = Uuid::new_v4();

        let left =
            deterministic_prompt_run_tag_id(prompt_run_id, "topic", "tagging_strategy", "llm");
        let right =
            deterministic_prompt_run_tag_id(prompt_run_id, "topic", "tagging_strategy", "llm");

        assert_eq!(left, right);
    }

    #[test]
    fn extracts_json_object_from_markdown_response() {
        let content = r#"```json
{"one_line_summary":"改用 LLM 生成摘要和标签","tags":[]}
```"#;

        assert_eq!(
            extract_json_object(content),
            Some(r#"{"one_line_summary":"改用 LLM 生成摘要和标签","tags":[]}"#)
        );
    }

    #[test]
    fn parses_and_normalizes_llm_digest() {
        let content = json!({
            "one_line_summary": "决定用 LLM 做 prompt_run 的一句话总结和分类。",
            "tags": [
                {
                    "tag_type": "Topic",
                    "tag_value": "Tagging Strategy",
                    "label": "标签策略",
                    "confidence": 1.2,
                    "evidence": "用户决定不用 YAKE，改用 LLM。"
                },
                {
                    "tag_type": " ",
                    "tag_value": "ignored",
                    "label": "忽略",
                    "confidence": 0.1,
                    "evidence": "空 tag_type"
                }
            ]
        })
        .to_string();

        let digest = parse_llm_digest_content(&content).expect("parse digest");
        assert_eq!(
            digest.one_line_summary,
            "决定用 LLM 做 prompt_run 的一句话总结和分类。"
        );
        assert_eq!(digest.tags.len(), 1);

        let PromptRunDigestTag {
            tag_type,
            tag_value,
            confidence,
            ..
        } = &digest.tags[0];
        assert_eq!(tag_type, "topic");
        assert_eq!(tag_value, "tagging_strategy");
        assert_eq!(*confidence, Some(1.0));
    }

    #[test]
    fn build_digest_user_prompt_preserves_scalar_and_lineage_metadata_with_large_tool_calls() {
        let huge_output = "x".repeat(2_048);
        let long_command = format!("cargo test --offline --package shrimp-memory-rs {}", "a".repeat(200));
        let long_args = format!("{{\"path\":\"/workspace/{}\"}}", "b".repeat(200));
        let tool_calls = (0..64)
            .map(|idx| {
                if idx % 2 == 0 {
                    json!({
                        "call_id": format!("call-{idx}"),
                        "tool_name": "exec_command",
                        "command": ["bash", "-lc", format!("{long_command}-{idx}")],
                        "status": "completed",
                        "exit_code": 0,
                        "output_preview": huge_output
                    })
                } else {
                    json!({
                        "call_id": format!("call-{idx}"),
                        "tool_name": "read_file",
                        "arguments_preview": format!("{long_args}-{idx}"),
                        "status": "completed",
                        "exit_code": 0,
                        "output_preview": huge_output
                    })
                }
            })
            .collect::<Vec<_>>();

        let raw_tool_calls_json = serde_json::to_string(&tool_calls).expect("serialize tool calls");
        assert!(
            raw_tool_calls_json.len() > 100_000,
            "test fixture tool_calls should exceed 100KB, got {} bytes",
            raw_tool_calls_json.len()
        );

        let metadata = json!({
            "agent_name": "server-fixes",
            "caller_context": "antigravity_subagent_worktree",
            "parent_conversation_id": "parent-conv-001",
            "prompt_run_digest": {
                "one_line_summary": "stale previous digest that should be excluded"
            },
            "request_truncated": true,
            "root_conversation_id": "root-conv-999",
            "tool_call_count": 237,
            "tool_calls": tool_calls,
            "transcript_path": "/home/demo/.codex/sessions/2026/turn-transcript.jsonl",
            "turn_id": "turn-abc-12345",
            "worktree_dir": "/home/demo/.gemini/antigravity-cli/worktrees/root-conv-999/server-fixes"
        });

        let summary = build_digest_metadata_summary(&metadata);
        let summary_obj = summary.as_object().expect("summary should be object");
        assert!(!summary_obj.contains_key("tool_calls"));
        assert!(!summary_obj.contains_key("prompt_run_digest"));
        assert_eq!(summary_obj.get("tool_call_count"), Some(&json!(237)));
        assert_eq!(summary_obj.get("request_truncated"), Some(&json!(true)));
        assert_eq!(
            summary_obj.get("turn_id"),
            Some(&json!("turn-abc-12345"))
        );
        assert_eq!(
            summary_obj.get("transcript_path"),
            Some(&json!("/home/demo/.codex/sessions/2026/turn-transcript.jsonl"))
        );
        assert_eq!(
            summary_obj.get("root_conversation_id"),
            Some(&json!("root-conv-999"))
        );
        assert_eq!(
            summary_obj.get("worktree_dir"),
            Some(&json!(
                "/home/demo/.gemini/antigravity-cli/worktrees/root-conv-999/server-fixes"
            ))
        );

        let preview = summary_obj
            .get("tool_calls_preview")
            .and_then(Value::as_array)
            .expect("tool_calls_preview array");
        assert_eq!(preview.len(), 8);
        for item in preview {
            let item_obj = item.as_object().expect("preview item object");
            assert!(!item_obj.contains_key("output_preview"));
            assert!(!item_obj.contains_key("call_id"));
            assert!(item_obj.contains_key("tool_name"));
            if let Some(command) = item_obj.get("command").and_then(Value::as_str) {
                assert!(command.chars().count() <= 120);
                assert!(command.ends_with("..."));
            }
            if let Some(args) = item_obj.get("arguments_preview").and_then(Value::as_str) {
                assert!(args.chars().count() <= 120);
                assert!(args.ends_with("..."));
            }
            assert_eq!(item_obj.get("status"), Some(&json!("completed")));
            assert_eq!(item_obj.get("exit_code"), Some(&json!(0)));
        }

        let prompt_run = PromptRun {
            id: Uuid::new_v4(),
            prompt_memory_id: None,
            source: "codex".to_string(),
            session_id: Some("session-large-metadata".to_string()),
            project: Some("shrimp-memory-rs".to_string()),
            request_text: "请优化 digest metadata 摘要".to_string(),
            response_text: Some("已完成优化".to_string()),
            response_summary: None,
            feedback: None,
            outcome: Some("success".to_string()),
            duration_seconds: None,
            metadata,
            memory_extracted_at: None,
            created_at: Utc::now(),
        };

        let user_prompt = build_digest_user_prompt(&prompt_run);
        let parsed: Value = serde_json::from_str(&user_prompt).expect("valid digest prompt JSON");
        let metadata_str = parsed["prompt_run"]["metadata"]
            .as_str()
            .expect("metadata compact JSON string");

        assert!(metadata_str.chars().count() <= 4_000);
        assert!(metadata_str.contains("turn-abc-12345"));
        assert!(metadata_str.contains("/home/demo/.codex/sessions/2026/turn-transcript.jsonl"));
        assert!(metadata_str.contains("\"request_truncated\":true"));
        assert!(metadata_str.contains("root-conv-999"));
        assert!(metadata_str.contains(
            "/home/demo/.gemini/antigravity-cli/worktrees/root-conv-999/server-fixes"
        ));
        assert!(metadata_str.contains("\"tool_calls_preview\""));
        assert!(!metadata_str.contains("output_preview"));
        assert!(!metadata_str.contains("prompt_run_digest"));
    }
}
