use std::{
    error::Error as StdError,
    fmt,
    sync::{
        atomic::{AtomicUsize, Ordering},
        OnceLock,
    },
    time::Duration,
};

use anyhow::{anyhow, Context, Result};
use reqwest::{
    header::{HeaderMap, HeaderValue, RETRY_AFTER},
    StatusCode,
};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{Mutex, Semaphore, SemaphorePermit},
    time::{sleep, Instant},
};
use tracing::{debug, info, warn};

use crate::config::{LlmDigestConfig, LlmProvider, LlmRequestLimits, PromptRunLogMode};

const LLM_DEFAULT_RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(60);
const LLM_MAX_PROVIDER_ATTEMPTS: u32 = 3;

/// A transport-successful response can still be incomplete. Never pass its
/// partial content to a domain parser, even if that prefix happens to be JSON.
#[derive(Debug)]
pub(crate) struct LlmOutputTruncatedError {
    operation: &'static str,
    finish_reason: String,
    max_tokens: u32,
    completion_tokens: Option<u64>,
}

impl fmt::Display for LlmOutputTruncatedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LLM {} output truncated: finish_reason={}, max_tokens={}, completion_tokens={:?}; incomplete content discarded",
            self.operation, self.finish_reason, self.max_tokens, self.completion_tokens)
    }
}

impl StdError for LlmOutputTruncatedError {}

pub(super) fn build_llm_http_client(timeout_seconds: u64) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(timeout_seconds))
        .build()
        .context("failed to build OpenAI-compatible LLM HTTP client")
}

/// 全进程共享的 LLM provider 请求门控。
///
/// digest、memory extract、dedup 和 lifecycle 必须共享同一配额；如果各自限速，
/// 多个 worker 仍会在同一分钟内叠加突破 provider 限制。
struct LlmRequestGate {
    limits: LlmRequestLimits,
    request_interval: Duration,
    next_request_at: Mutex<Instant>,
    concurrency: Semaphore,
    digest_waiters: AtomicUsize,
}

impl LlmRequestGate {
    fn new(limits: LlmRequestLimits) -> Self {
        Self {
            limits,
            request_interval: Duration::from_nanos(
                60_000_000_000_u64.div_ceil(u64::from(limits.max_rpm)),
            ),
            next_request_at: Mutex::new(Instant::now()),
            concurrency: Semaphore::new(limits.max_concurrency),
            digest_waiters: AtomicUsize::new(0),
        }
    }

    async fn acquire(&self, operation: &str, context: &str) -> Result<SemaphorePermit<'_>> {
        let started_waiting_at = Instant::now();
        let digest_waiter = (operation == "digest").then(|| {
            self.digest_waiters.fetch_add(1, Ordering::SeqCst);
            DigestWaiterGuard {
                counter: &self.digest_waiters,
            }
        });
        let permit = loop {
            if operation != "digest" && self.digest_waiters.load(Ordering::SeqCst) > 0 {
                sleep(Duration::from_millis(100)).await;
                continue;
            }

            let permit = self
                .concurrency
                .acquire()
                .await
                .map_err(|_| anyhow!("LLM provider request concurrency gate is closed"))?;
            if operation != "digest" && self.digest_waiters.load(Ordering::SeqCst) > 0 {
                // 让路时必须先释放并发许可，否则两个低优先级请求可能把 digest 饿死。
                drop(permit);
                sleep(Duration::from_millis(100)).await;
                continue;
            }
            break permit;
        };

        loop {
            let delay = {
                let mut next_request_at = self.next_request_at.lock().await;
                let now = Instant::now();
                if *next_request_at <= now {
                    *next_request_at = now + self.request_interval;
                    None
                } else {
                    Some(*next_request_at - now)
                }
            };

            match delay {
                Some(delay) => sleep(delay).await,
                None => break,
            }
        }

        drop(digest_waiter);
        let waited = started_waiting_at.elapsed();
        if waited >= Duration::from_millis(100) {
            debug!(
                operation,
                context,
                waited_ms = waited.as_millis(),
                requests_per_minute = self.limits.max_rpm,
                max_in_flight = self.limits.max_concurrency,
                "LLM provider request waited for shared rate-limit slot"
            );
        }
        Ok(permit)
    }

    async fn apply_rate_limit_cooldown(
        &self,
        retry_after: Duration,
        operation: &str,
        context: &str,
    ) {
        let retry_after = retry_after.max(self.request_interval);
        let mut next_request_at = self.next_request_at.lock().await;
        let cooldown_until = Instant::now() + retry_after;
        if cooldown_until > *next_request_at {
            *next_request_at = cooldown_until;
        }
        warn!(
            operation,
            context,
            retry_after_seconds = retry_after.as_secs(),
            "LLM provider shared rate limiter entered cooldown"
        );
    }
}

struct DigestWaiterGuard<'a> {
    counter: &'a AtomicUsize,
}

impl Drop for DigestWaiterGuard<'_> {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

fn llm_request_gate(limits: LlmRequestLimits) -> &'static LlmRequestGate {
    static GATE: OnceLock<LlmRequestGate> = OnceLock::new();
    GATE.get_or_init(|| LlmRequestGate::new(limits))
}

#[derive(Debug)]
struct LlmHttpError {
    status: StatusCode,
    operation: &'static str,
    body: String,
    retry_after_seconds: Option<u64>,
}

impl fmt::Display for LlmHttpError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "LLM provider {} request failed with HTTP {}: {}",
            self.operation, self.status, self.body
        )?;
        if let Some(retry_after_seconds) = self.retry_after_seconds {
            write!(formatter, "; retry_after_seconds={retry_after_seconds}")?;
        }
        Ok(())
    }
}

impl StdError for LlmHttpError {}

#[derive(Debug, Default)]
struct LlmRateLimitHeaders {
    retry_after_seconds: Option<u64>,
    limit: Option<String>,
    remaining: Option<String>,
    reset: Option<String>,
}

impl LlmRateLimitHeaders {
    fn from_headers(headers: &HeaderMap) -> Self {
        Self {
            retry_after_seconds: header_text(headers, RETRY_AFTER.as_str())
                .and_then(|value| value.parse::<u64>().ok()),
            limit: header_text(headers, "x-ratelimit-limit")
                .or_else(|| header_text(headers, "ratelimit-limit")),
            remaining: header_text(headers, "x-ratelimit-remaining")
                .or_else(|| header_text(headers, "ratelimit-remaining")),
            reset: header_text(headers, "x-ratelimit-reset")
                .or_else(|| header_text(headers, "ratelimit-reset")),
        }
    }
}

fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

/// 共享的 OpenAI-compatible Chat Completion 请求封装。
///
/// 具体业务只负责构造 system/user messages；HTTP、日志、响应 content 抽取统一放这里。
#[derive(Serialize)]
pub(crate) struct ChatCompletionRequest {
    #[serde(skip)]
    request_limits: LlmRequestLimits,
    #[serde(skip)]
    provider: LlmProvider,
    model: String,
    messages: Vec<ChatMessage>,
    max_tokens: u32,
    temperature: f32,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    enable_thinking: Option<bool>,
}

impl ChatCompletionRequest {
    pub(crate) fn with_max_tokens(
        config: &LlmDigestConfig,
        messages: Vec<ChatMessage>,
        max_tokens: u32,
    ) -> Self {
        Self {
            request_limits: config.request_limits,
            provider: config.provider,
            model: config.model.clone(),
            messages,
            max_tokens,
            temperature: config.temperature,
            stream: false,
            enable_thinking: (config.provider == LlmProvider::Aiping).then_some(false),
        }
    }

    pub(crate) fn provider(&self) -> LlmProvider {
        self.provider
    }

    pub(crate) fn max_tokens(&self) -> u32 {
        self.max_tokens
    }

    pub(crate) fn temperature(&self) -> f32 {
        self.temperature
    }

    pub(crate) fn stream(&self) -> bool {
        self.stream
    }

    pub(crate) fn model(&self) -> &str {
        &self.model
    }

    pub(crate) fn message_count(&self) -> usize {
        self.messages.len()
    }

    pub(crate) fn message_char_counts(&self) -> Vec<usize> {
        self.messages
            .iter()
            .map(|message| message.content.chars().count())
            .collect()
    }

    pub(crate) fn message_roles(&self) -> Vec<&str> {
        self.messages
            .iter()
            .map(|message| message.role.as_str())
            .collect()
    }

    pub(crate) fn message_content_chars(&self, index: usize) -> usize {
        self.messages
            .get(index)
            .map(|message| message.content.chars().count())
            .unwrap_or(0)
    }
}

#[derive(Serialize)]
pub(crate) struct ChatMessage {
    role: String,
    content: String,
}

impl ChatMessage {
    pub(crate) fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".to_string(),
            content: content.into(),
        }
    }

    pub(crate) fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            content: content.into(),
        }
    }
}

fn authenticate_request(
    request: reqwest::RequestBuilder,
    provider: LlmProvider,
    api_key: &str,
) -> Result<reqwest::RequestBuilder> {
    match provider {
        LlmProvider::Vertex => {
            // Google Cloud authorization keys are not OAuth Bearer tokens.
            // Keep the key out of URLs and mark the header sensitive for diagnostics.
            let mut value =
                HeaderValue::from_str(api_key).context("invalid Vertex API key header")?;
            value.set_sensitive(true);
            Ok(request.header("x-goog-api-key", value))
        }
        LlmProvider::OpenAi if api_key.trim().is_empty() => Ok(request),
        LlmProvider::OpenAi | LlmProvider::Aiping => Ok(request.bearer_auth(api_key)),
    }
}

pub(crate) async fn send_llm_request(
    client: &reqwest::Client,
    url: &str,
    api_key: &str,
    request: &ChatCompletionRequest,
    timeout_seconds: u64,
    log_mode: PromptRunLogMode,
    operation: &'static str,
    context: Option<&str>,
) -> Result<String> {
    let provider = request.provider().as_str();
    let diagnostic_url = request.provider().diagnostic_url(url);
    let message_char_counts = request.message_char_counts();
    let total_message_chars = message_char_counts.iter().sum::<usize>();
    let message_roles = request.message_roles();
    let context = context.unwrap_or("");
    debug!(
        url = diagnostic_url,
        provider,
        model = %request.model,
        max_tokens = request.max_tokens,
        temperature = request.temperature,
        timeout_seconds,
        stream = request.stream,
        message_count = request.messages.len(),
        total_message_chars,
        message_char_counts = ?message_char_counts,
        message_roles = ?message_roles,
        operation,
        context,
        "OpenAI-compatible LLM request prepared"
    );
    let request_body_log = json_body_for_log(request);
    // compact 模式只记录尺寸和角色；full 模式才打印完整 JSON，避免线上日志过大或泄漏正文。
    if log_mode.is_full() {
        debug!(
            url = diagnostic_url,
            provider,
            model = %request.model,
            request_body_chars = request_body_log.chars().count(),
            operation,
            context,
            "OpenAI-compatible LLM request body JSON prepared"
        );
        debug!(
            "OpenAI-compatible LLM request body JSON\n{}",
            request_body_log
        );
        info!(
            log_mode = log_mode.as_str(),
            url = diagnostic_url,
            provider,
            model = %request.model,
            max_tokens = request.max_tokens,
            temperature = request.temperature,
            timeout_seconds,
            stream = request.stream,
            message_count = request.messages.len(),
            total_message_chars,
            message_char_counts = ?message_char_counts,
            message_roles = ?message_roles,
            request_body_chars = request_body_log.chars().count(),
            operation,
            context,
            "OpenAI-compatible LLM full request body JSON\n{}",
            request_body_log
        );
    } else {
        info!(
            log_mode = log_mode.as_str(),
            url = diagnostic_url,
            provider,
            model = %request.model,
            max_tokens = request.max_tokens,
            temperature = request.temperature,
            timeout_seconds,
            stream = request.stream,
            message_count = request.messages.len(),
            total_message_chars,
            message_char_counts = ?message_char_counts,
            message_roles = ?message_roles,
            operation,
            context,
            "OpenAI-compatible LLM compact request prepared"
        );
    }

    let request_gate = llm_request_gate(request.request_limits);
    let request_permit = request_gate.acquire(operation, context).await?;
    let transport_error = |mut error: reqwest::Error| {
        if request.provider() == LlmProvider::OpenAi {
            if let Some(url) = error.url_mut() {
                url.set_query(None);
                url.set_fragment(None);
            }
        }
        error
    };
    let response = authenticate_request(client.post(url), request.provider(), api_key)?
        .json(request)
        .send()
        .await
        .map_err(transport_error)
        .context("failed to send OpenAI-compatible LLM request")?;
    let status = response.status();
    let rate_limit_headers = LlmRateLimitHeaders::from_headers(response.headers());
    if status == StatusCode::TOO_MANY_REQUESTS {
        request_gate
            .apply_rate_limit_cooldown(
                rate_limit_headers
                    .retry_after_seconds
                    .map(Duration::from_secs)
                    .unwrap_or(LLM_DEFAULT_RATE_LIMIT_COOLDOWN),
                operation,
                context,
            )
            .await;
    }
    let body = response
        .text()
        .await
        .map_err(transport_error)
        .context("failed to read LLM response")?;
    drop(request_permit);
    let response_body_log = json_text_for_log(&body);
    debug!(
        http_status = %status,
        response_chars = body.chars().count(),
        retry_after_seconds = ?rate_limit_headers.retry_after_seconds,
        rate_limit = ?rate_limit_headers.limit,
        rate_limit_remaining = ?rate_limit_headers.remaining,
        rate_limit_reset = ?rate_limit_headers.reset,
        operation,
        context,
        provider,
        "OpenAI-compatible LLM raw response body preview received"
    );
    if log_mode.is_full() {
        debug!(
            "OpenAI-compatible LLM raw response body JSON preview\n{}",
            compact_text(&response_body_log, 6000)
        );
        info!(
            log_mode = log_mode.as_str(),
            http_status = %status,
            response_chars = body.chars().count(),
            retry_after_seconds = ?rate_limit_headers.retry_after_seconds,
            rate_limit = ?rate_limit_headers.limit,
            rate_limit_remaining = ?rate_limit_headers.remaining,
            rate_limit_reset = ?rate_limit_headers.reset,
            operation,
            context,
            provider,
            "OpenAI-compatible LLM full raw response body JSON\n{}",
            response_body_log
        );
    } else {
        info!(
            log_mode = log_mode.as_str(),
            http_status = %status,
            response_chars = body.chars().count(),
            retry_after_seconds = ?rate_limit_headers.retry_after_seconds,
            rate_limit = ?rate_limit_headers.limit,
            rate_limit_remaining = ?rate_limit_headers.remaining,
            rate_limit_reset = ?rate_limit_headers.reset,
            operation,
            context,
            provider,
            "OpenAI-compatible LLM compact raw response body received"
        );
    }
    ensure_success_status(
        status,
        &body,
        operation,
        rate_limit_headers.retry_after_seconds,
    )?;

    let completion: ChatCompletionResponse = serde_json::from_str(&body).with_context(|| {
        format!(
            "failed to parse OpenAI-compatible LLM response: {}",
            compact_text(&body, 500)
        )
    })?;
    let choice = completion.choices.first();
    info!(
        operation, context, provider,
        finish_reason = ?choice.and_then(|choice| choice.finish_reason.as_deref()),
        prompt_tokens = ?completion.usage.as_ref().and_then(|usage| usage.prompt_tokens),
        completion_tokens = ?completion.usage.as_ref().and_then(|usage| usage.completion_tokens),
        total_tokens = ?completion.usage.as_ref().and_then(|usage| usage.total_tokens),
        max_tokens = request.max_tokens,
        "OpenAI-compatible LLM completion metadata received"
    );
    completion_content(completion, operation, request.max_tokens).inspect(|content| {
        debug!(
            content_chars = content.chars().count(),
            operation, context, provider, "OpenAI-compatible LLM message content extracted"
        );
        if log_mode.is_full() {
            let content_log = json_text_for_log(content);
            debug!(
                "OpenAI-compatible LLM message content JSON preview\n{}",
                compact_text(&content_log, 6000)
            );
            info!(
                log_mode = log_mode.as_str(),
                content_chars = content.chars().count(),
                operation,
                context,
                provider,
                "OpenAI-compatible LLM full message content JSON\n{}",
                content_log
            );
        } else {
            info!(
                log_mode = log_mode.as_str(),
                content_chars = content.chars().count(),
                operation,
                context,
                provider,
                "OpenAI-compatible LLM compact message content extracted"
            );
        }
    })
}

fn completion_content(
    completion: ChatCompletionResponse,
    operation: &'static str,
    max_tokens: u32,
) -> Result<String> {
    let choice = completion
        .choices
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("LLM provider {operation} response content is empty"))?;
    if let Some(reason) = &choice.finish_reason {
        if matches!(
            reason.to_ascii_lowercase().as_str(),
            "length" | "max_tokens"
        ) {
            return Err(LlmOutputTruncatedError {
                operation,
                finish_reason: reason.clone(),
                max_tokens,
                completion_tokens: completion.usage.and_then(|usage| usage.completion_tokens),
            }
            .into());
        }
    }
    // Missing finish_reason is retained for compatible gateways that omit it.
    choice
        .message
        .content
        .filter(|content| !content.trim().is_empty())
        .ok_or_else(|| anyhow!("LLM provider {operation} response content is empty"))
}

pub(crate) fn is_non_retryable_llm_error(error: &anyhow::Error) -> bool {
    if let Some(status) = llm_http_status(error) {
        return matches!(
            status,
            StatusCode::BAD_REQUEST
                | StatusCode::UNAUTHORIZED
                | StatusCode::FORBIDDEN
                | StatusCode::NOT_FOUND
                | StatusCode::GONE
                | StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    let error_chain = format!("{error:#}");
    [
        "HTTP 400 Bad Request",
        "HTTP 401 Unauthorized",
        "HTTP 403 Forbidden",
        "HTTP 404 Not Found",
        "HTTP 410 Gone",
        "HTTP 422 Unprocessable Entity",
    ]
    .iter()
    .any(|needle| error_chain.contains(needle))
}

pub(crate) fn is_rate_limited_llm_error(error: &anyhow::Error) -> bool {
    llm_http_status(error) == Some(StatusCode::TOO_MANY_REQUESTS)
        || format!("{error:#}").contains("HTTP 429 Too Many Requests")
}

/// provider 内部只处理少量网络抖动；持久化 job 才负责长周期补偿。
pub(crate) fn llm_provider_attempts(requested_attempts: u32) -> u32 {
    requested_attempts.clamp(1, LLM_MAX_PROVIDER_ATTEMPTS)
}

pub(crate) fn llm_provider_retry_delay(attempt: u32) -> Duration {
    let exponent = attempt.saturating_sub(1).min(3);
    Duration::from_secs(1_u64 << exponent)
}

fn llm_http_status(error: &anyhow::Error) -> Option<StatusCode> {
    error.chain().find_map(|cause| {
        cause
            .downcast_ref::<LlmHttpError>()
            .map(|error| error.status)
    })
}

fn ensure_success_status(
    status: StatusCode,
    body: &str,
    operation: &'static str,
    retry_after_seconds: Option<u64>,
) -> Result<()> {
    if status.is_success() {
        return Ok(());
    }

    Err(LlmHttpError {
        status,
        operation,
        body: compact_text(body, 500),
        retry_after_seconds,
    }
    .into())
}

fn json_body_for_log<T: Serialize>(value: &T) -> String {
    serde_json::to_string_pretty(value)
        .unwrap_or_else(|error| format!("failed to serialize JSON body: {error}"))
}

fn json_text_for_log(value: &str) -> String {
    serde_json::from_str::<serde_json::Value>(value)
        .and_then(|json| serde_json::to_string_pretty(&json))
        .unwrap_or_else(|_| value.to_string())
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

#[derive(Deserialize)]
struct ChatCompletionResponse {
    choices: Vec<ChatChoice>,
    usage: Option<ChatUsage>,
}

#[derive(Deserialize)]
struct ChatChoice {
    message: ChatResponseMessage,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct ChatUsage {
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    total_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct ChatResponseMessage {
    content: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::AUTHORIZATION;

    #[test]
    fn finish_reason_distinguishes_truncation_from_missing_or_normal_completion() {
        for reason in [
            serde_json::Value::Null,
            serde_json::json!("stop"),
            serde_json::json!("length"),
            serde_json::json!("MAX_TOKENS"),
        ] {
            let raw = serde_json::json!({"choices":[{"finish_reason":reason,"message":{"content":"{\"ok\":true}"}}],
                "usage":{"prompt_tokens":10,"completion_tokens":32768,"total_tokens":32778}});
            let result = completion_content(serde_json::from_value(raw).unwrap(), "extract", 32768);
            if reason == "length" || reason == "MAX_TOKENS" {
                let error = result.unwrap_err();
                let truncated = error.downcast_ref::<LlmOutputTruncatedError>().unwrap();
                assert_eq!(truncated.completion_tokens, Some(32768));
                assert!(!is_non_retryable_llm_error(&error));
                assert!(!is_rate_limited_llm_error(&error));
            } else {
                assert_eq!(result.unwrap(), r#"{"ok":true}"#);
            }
        }
        let legacy: ChatCompletionResponse = serde_json::from_value(
            serde_json::json!({"choices":[{"message":{"content":"{\"ok\":true}"}}]}),
        )
        .unwrap();
        assert_eq!(
            completion_content(legacy, "extract", 32768).unwrap(),
            r#"{"ok":true}"#
        );
        let no_content: ChatCompletionResponse = serde_json::from_value(
            serde_json::json!({"choices":[{"finish_reason":"length","message":{"content":null}}]}),
        )
        .unwrap();
        let error = completion_content(no_content, "extract", 32768).unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<LlmOutputTruncatedError>()
                .unwrap()
                .completion_tokens,
            None
        );
    }

    #[test]
    fn api_keys_use_provider_specific_headers_without_url_secrets() {
        let client = reqwest::Client::new();
        for provider in [
            LlmProvider::Vertex,
            LlmProvider::Aiping,
            LlmProvider::OpenAi,
        ] {
            let request = authenticate_request(
                client.post("https://example.test/chat/completions"),
                provider,
                "test-secret",
            )
            .unwrap()
            .build()
            .unwrap();
            assert!(!request.url().as_str().contains("test-secret"));
            if provider == LlmProvider::Vertex {
                assert!(!request.headers().contains_key(AUTHORIZATION));
                assert_eq!(request.headers()["x-goog-api-key"], "test-secret");
                assert!(request.headers()["x-goog-api-key"].is_sensitive());
            } else {
                assert_eq!(request.headers()[AUTHORIZATION], "Bearer test-secret");
                assert!(!request.headers().contains_key("x-goog-api-key"));
            }
        }
    }

    #[tokio::test]
    async fn vertex_request_reaches_mock_server_and_parses_completion() {
        for model in ["google/gemini-test", "deepseek-ai/deepseek-v4.1-flash-maas"] {
            assert_chat_request_over_http(
                LlmProvider::Vertex,
                model,
                "test-key",
                "/v1/projects/test/locations/global/endpoints/openapi",
                "/v1/projects/test/locations/global/endpoints/openapi/chat/completions",
            )
            .await;
        }
    }

    #[tokio::test]
    async fn openai_requests_use_optional_bearer_and_standard_chat_json() {
        assert_chat_request_over_http(
            LlmProvider::OpenAi,
            "owner/Chat-Model",
            "Test-CaseSensitive-Token",
            "/gateway/v1/chat/completions?api-version=test",
            "/gateway/v1/chat/completions?api-version=test",
        )
        .await;
        assert_chat_request_over_http(
            LlmProvider::OpenAi,
            "local-model:latest",
            "",
            "",
            "/v1/chat/completions",
        )
        .await;
    }

    async fn assert_chat_request_over_http(
        provider: LlmProvider,
        model: &'static str,
        api_key: &'static str,
        base_path: &str,
        expected_path: &'static str,
    ) {
        use std::{
            io::{Read, Write},
            net::TcpListener,
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0u8; 4096];
            loop {
                let read = socket.read(&mut buffer).unwrap();
                assert!(read > 0, "request ended before body was received");
                bytes.extend_from_slice(&buffer[..read]);
                if let Some(split) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&bytes[..split]);
                    let header = |name: &str| {
                        headers
                            .lines()
                            .filter_map(|line| line.split_once(':'))
                            .find(|(key, _)| key.eq_ignore_ascii_case(name))
                            .map(|(_, value)| value.trim())
                    };
                    let length: usize = header("content-length").unwrap().parse().unwrap();
                    if bytes.len() >= split + 4 + length {
                        assert_eq!(
                            headers.lines().next().unwrap(),
                            format!("POST {expected_path} HTTP/1.1")
                        );
                        if provider == LlmProvider::Vertex {
                            assert_eq!(header("x-goog-api-key"), Some(api_key));
                            assert!(header("authorization").is_none());
                        } else {
                            let bearer = format!("Bearer {api_key}");
                            assert_eq!(
                                header("authorization"),
                                (!api_key.is_empty()).then_some(bearer.as_str())
                            );
                            assert!(header("x-goog-api-key").is_none());
                        }
                        let body: serde_json::Value =
                            serde_json::from_slice(&bytes[split + 4..]).unwrap();
                        assert_eq!(body["model"], model);
                        assert_eq!(body["max_tokens"], 4096);
                        assert_eq!(
                            body["messages"],
                            serde_json::json!([{"role":"user","content":"test"}])
                        );
                        assert_eq!(body["stream"], false);
                        assert_eq!(body.as_object().unwrap().len(), 5);
                        assert!(body.get("enable_thinking").is_none());
                        assert!(body.get("reasoning_effort").is_none());
                        assert!(body.get("api_key").is_none());
                        let response = r#"{"choices":[{"message":{"content":"{\"ok\":true}"}}]}"#;
                        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", response.len(), response).unwrap();
                        break;
                    }
                }
            }
        });
        let config = LlmDigestConfig {
            provider,
            api_key: api_key.to_owned(),
            base_url: format!("http://{address}{base_path}"),
            model: model.to_string(),
            max_tokens: 4096,
            temperature: 0.1,
            timeout_seconds: 5,
            log_mode: PromptRunLogMode::Compact,
            request_limits: LlmRequestLimits::default(),
        };
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let request =
            ChatCompletionRequest::with_max_tokens(&config, vec![ChatMessage::user("test")], 4096);
        let result = send_llm_request(
            &client,
            &config.chat_completions_url().unwrap(),
            &config.api_key,
            &request,
            5,
            PromptRunLogMode::Compact,
            "digest",
            None,
        )
        .await;
        server.join().unwrap();
        assert_eq!(result.unwrap(), r#"{"ok":true}"#);
    }

    #[test]
    fn aiping_request_uses_canonical_model_and_disables_thinking() {
        let config = LlmDigestConfig {
            provider: LlmProvider::Aiping,
            api_key: "test-key".to_string(),
            base_url: "https://aiping.cn/api".to_string(),
            model: "DeepSeek-V4-Flash".to_string(),
            max_tokens: 8_192,
            temperature: 0.1,
            timeout_seconds: 360,
            log_mode: PromptRunLogMode::Compact,
            request_limits: LlmRequestLimits::default(),
        };
        let request =
            ChatCompletionRequest::with_max_tokens(&config, vec![ChatMessage::user("test")], 4_096);

        let json = serde_json::to_value(&request).expect("serialize request");
        assert_eq!(json["model"], "DeepSeek-V4-Flash");
        assert_eq!(json["enable_thinking"], false);
        assert!(json.get("reasoning_effort").is_none());
        assert!(json.get("provider").is_none());
        assert!(json.get("request_limits").is_none());
    }

    #[test]
    fn parses_rate_limit_headers() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("60"));
        headers.insert("x-ratelimit-limit", HeaderValue::from_static("40"));
        headers.insert("x-ratelimit-remaining", HeaderValue::from_static("0"));

        let parsed = LlmRateLimitHeaders::from_headers(&headers);

        assert_eq!(parsed.retry_after_seconds, Some(60));
        assert_eq!(parsed.limit.as_deref(), Some("40"));
        assert_eq!(parsed.remaining.as_deref(), Some("0"));
    }

    #[tokio::test(start_paused = true)]
    async fn configured_gate_spaces_concurrent_requests_and_honors_cooldown() {
        let gate = LlmRequestGate::new(LlmRequestLimits {
            max_rpm: 60,
            max_concurrency: 2,
        });
        let first = gate.acquire("extract", "test").await.unwrap();
        let start = Instant::now();
        let second = gate.acquire("extract", "test").await.unwrap();
        assert_eq!(gate.concurrency.available_permits(), 0);
        assert_eq!(start.elapsed(), Duration::from_secs(1));
        gate.apply_rate_limit_cooldown(Duration::from_secs(7), "extract", "test")
            .await;
        drop(first);
        let retry = Instant::now();
        let _third = gate.acquire("digest", "test").await.unwrap();
        assert_eq!(retry.elapsed(), Duration::from_secs(7));
        drop(second);
    }

    #[test]
    fn classifies_rate_limit_and_terminal_http_errors() {
        let rate_limited = ensure_success_status(
            StatusCode::TOO_MANY_REQUESTS,
            r#"{"status":429}"#,
            "digest",
            Some(60),
        )
        .expect_err("429 must fail");
        let gone = ensure_success_status(StatusCode::GONE, "model retired", "digest", None)
            .expect_err("410 must fail");

        assert!(is_rate_limited_llm_error(&rate_limited));
        assert!(!is_non_retryable_llm_error(&rate_limited));
        assert!(is_non_retryable_llm_error(&gone));
    }

    #[test]
    fn caps_provider_attempts_and_uses_exponential_delay() {
        assert_eq!(llm_provider_attempts(0), 1);
        assert_eq!(llm_provider_attempts(2), 2);
        assert_eq!(llm_provider_attempts(6), 3);
        assert_eq!(llm_provider_retry_delay(1), Duration::from_secs(1));
        assert_eq!(llm_provider_retry_delay(2), Duration::from_secs(2));
        assert_eq!(llm_provider_retry_delay(3), Duration::from_secs(4));
    }
}
