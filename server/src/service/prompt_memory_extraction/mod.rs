mod select_for_match;
mod parser;
mod prompt_builder;
mod text;
mod types;

// prompt_memory 抽取拆成两段主流程：
// 1. 读原文、选择并核对同一中心点，匹配通过后接受简洁记忆；
// 2. 对照同项目旧卡创建/融合，保存实际采用来源。不增加审核调用。
use std::{collections::HashSet, time::Duration};

use anyhow::{anyhow, ensure, Context, Result};
use chrono::Utc;
use serde_json::json;
use tokio::time::sleep;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::{
    config::{LlmDigestConfig, PromptMemoryExtractJobConfig, PromptRunDigestConfig},
    domain::{
        validate_prompt_memory_size, PromptMemory, PromptMemoryCandidate, PromptMemorySizeError,
        PromptRun, PromptRunTag,
        PROMPT_MEMORY_SCOPE_KEY_MAX_CHARS, PROMPT_MEMORY_TITLE_MAX_CHARS,
    },
};

use super::llm_client::{
    build_llm_http_client, is_non_retryable_llm_error, is_rate_limited_llm_error,
    llm_provider_attempts, llm_provider_retry_delay, send_llm_request, ChatCompletionRequest,
    ChatMessage, LlmOutputTruncatedError,
};
#[cfg(test)]
use crate::config::{LlmProvider, PromptRunLogMode};
use parser::{
    parse_prompt_memory_dedup_response, parse_prompt_memory_lifecycle_response,
    parse_prompt_memory_pool_response,
};
use prompt_builder::{
    build_dedup_user_prompt, build_lifecycle_user_prompt, build_pool_user_prompt,
    build_size_feedback, build_truncation_feedback,
};
use text::{load_system_prompt, normalize_scope_key_segment};
#[cfg(test)]
use text::{normalize_scope_key, sanitize_card_references};
use types::{LlmPromptMemoryDedupResponse, LlmPromptMemoryPoolResponse};
pub(crate) use types::{
    PromptMemoryLifecycleDecision, PromptMemoryMergeCandidate, PromptMemoryPoolExtraction,
    PromptMemorySkipCandidate, PromptMemoryUpdateCandidate,
};

const PROMPT_MEMORY_EXTRACT_PROMPT_PATH: &str = "prompts/prompt_memory_extract.md";
const PROMPT_MEMORY_DEDUP_PROMPT_PATH: &str = "prompts/prompt_memory_dedup.md";
const PROMPT_MEMORY_LIFECYCLE_PROMPT_PATH: &str = "prompts/prompt_memory_lifecycle.md";
const PROMPT_MEMORY_DEDUP_EXISTING_LIMIT: usize = 12;
const PROMPT_MEMORY_LIFECYCLE_MAX_TOKENS: u32 = 4_096;

/// 从未提取 run 候选池中选择一个主题簇，生成知识点候选并判断与已有知识点的关系。
#[async_trait::async_trait]
pub(super) trait PromptMemoryPoolExtractor: Sync {
    fn is_enabled(&self) -> bool;

    fn llm_timeout(&self) -> Duration {
        Duration::ZERO
    }

    async fn extract(
        &self,
        job_config: &PromptMemoryExtractJobConfig,
        prompt_runs: &[PromptRun],
        prompt_run_tags: &[PromptRunTag],

        existing_prompt_memories: &[PromptMemory],
    ) -> Result<Option<PromptMemoryPoolExtraction>>;
}

#[async_trait::async_trait]
impl PromptMemoryPoolExtractor for PromptRunDigestConfig {
    fn is_enabled(&self) -> bool {
        PromptRunDigestConfig::is_enabled(self)
    }

    fn llm_timeout(&self) -> Duration {
        Duration::from_secs(self.llm_config().map_or(0, |config| config.timeout_seconds))
    }

    async fn extract(
        &self,
        job_config: &PromptMemoryExtractJobConfig,
        prompt_runs: &[PromptRun],
        prompt_run_tags: &[PromptRunTag],

        existing_prompt_memories: &[PromptMemory],
    ) -> Result<Option<PromptMemoryPoolExtraction>> {
        ensure!(
            !prompt_runs.is_empty(),
            "at least one prompt_run is required to extract prompt memory from pool"
        );
        match self.llm_config() {
            None => Ok(None),
            Some(llm) => {
                extract_pool_with_llm(
                    llm,
                    job_config,
                    prompt_runs,
                    prompt_run_tags,
                    existing_prompt_memories,
                )
                .await
            }
        }
    }
}

/// 判断一条 active prompt_memory 是否应被其他 active prompt_memory 替代。
pub(crate) async fn evaluate_prompt_memory_lifecycle(
    config: &PromptRunDigestConfig,
    candidate: &PromptMemory,
    similar_prompt_memories: &[PromptMemory],
    max_attempts: u32,
    max_tokens: u32,
) -> Result<Option<PromptMemoryLifecycleDecision>> {
    ensure!(
        !similar_prompt_memories.is_empty(),
        "at least one similar prompt_memory is required for lifecycle evaluation"
    );

    match config.llm_config() {
        None => {
            debug!("prompt memory lifecycle evaluation skipped because digest backend is disabled");
            Ok(None)
        }
        Some(config) => evaluate_lifecycle_with_llm(
            config,
            candidate,
            similar_prompt_memories,
            max_attempts,
            max_tokens,
        )
        .await
        .map(Some),
    }
}

async fn extract_pool_with_llm(
    config: &LlmDigestConfig,
    job_config: &PromptMemoryExtractJobConfig,
    prompt_runs: &[PromptRun],
    prompt_run_tags: &[PromptRunTag],

    existing_prompt_memories: &[PromptMemory],
) -> Result<Option<PromptMemoryPoolExtraction>> {
    extract_pool_with_llm_using_prompt(
        config,
        job_config,
        prompt_runs,
        prompt_run_tags,
        existing_prompt_memories,
        load_system_prompt(PROMPT_MEMORY_EXTRACT_PROMPT_PATH)?,
        None,
    )
    .await
}

async fn extract_pool_with_llm_using_prompt(
    config: &LlmDigestConfig,
    job_config: &PromptMemoryExtractJobConfig,
    prompt_runs: &[PromptRun],
    prompt_run_tags: &[PromptRunTag],
    existing_prompt_memories: &[PromptMemory],
    system_prompt: String,
    dedup_system_prompt_override: Option<String>,
) -> Result<Option<PromptMemoryPoolExtraction>> {
    let min_selected_runs = job_config.min_selected_runs;
    let tagged_run_ids = prompt_run_tags
        .iter()
        .map(|tag| tag.prompt_run_id)
        .collect::<HashSet<_>>();
    let eligible_prompt_runs = prompt_runs
        .iter()
        .filter(|run| tagged_run_ids.contains(&run.id))
        .cloned()
        .collect::<Vec<_>>();
    ensure!(
        eligible_prompt_runs.len() >= min_selected_runs,
        "prompt memory pool is waiting for active source tags: tagged_runs={}, min={}",
        eligible_prompt_runs.len(),
        min_selected_runs
    );
    let prompt_runs = eligible_prompt_runs.as_slice();
    let max_selected_runs = prompt_runs.len();
    let max_tokens = job_config.max_tokens;
    // 摘要只作选题索引；原文与提炼在同一次调用内提供。
    let user_prompt = build_pool_user_prompt(
        prompt_runs,
        prompt_run_tags,
        min_selected_runs,
    )?;
    let client = build_llm_http_client(config.timeout_seconds).context(
        "failed to build OpenAI-compatible LLM client for prompt memory pool extraction",
    )?;
    let url = config.chat_completions_url()?;
    let mut last_error = None;
    let max_attempts = llm_provider_attempts(job_config.max_attempts);
    let mut size_feedback = None;
    let mut selection_feedback = None;
    let mut truncation_feedback = None;

    // provider 网关偶发 504/空响应时重试；全部失败则不上写，防止坏结果污染 prompt_memories。
    for attempt in 1..=max_attempts {
        let mut messages = vec![
            ChatMessage::system(system_prompt.clone()),
            ChatMessage::user(user_prompt.clone()),
        ];
        if let Some(feedback) = &size_feedback {
            messages.push(ChatMessage::user(feedback));
        }
        if let Some(feedback) = &selection_feedback {
            messages.push(ChatMessage::user(feedback));
        }
        if let Some(feedback) = &truncation_feedback {
            messages.push(ChatMessage::user(feedback));
        }
        let request = ChatCompletionRequest::with_max_tokens(config, messages, max_tokens);
        info!(
            attempt,
            max_attempts,
            provider = config.provider.as_str(),
            model = %config.model,
            prompt_run_count = prompt_runs.len(),
            prompt_run_tag_count = prompt_run_tags.len(),

            min_selected_runs,
            max_selected_runs,
            max_tokens,
            "prompt memory pool extraction LLM attempt started"
        );

        let result = send_llm_request(
            &client,
            &url,
            &config.api_key,
            &request,
            config.timeout_seconds,
            config.log_mode,
            "extract",
            None,
        )
        .await
        .and_then(|content| {
            let selection = parse_prompt_memory_pool_response(&content)?;
            build_pool_extraction_from_llm_response(
                prompt_runs,
                prompt_run_tags,
                selection,
                config.provider.as_str(),
                &config.model,
                min_selected_runs,
            )
        });

        match result {
            Ok(PromptMemoryPoolExtraction::Create(candidate)) => {
                return dedupe_candidate_with_llm(
                    config,
                    &client,
                    &url,
                    candidate,
                    prompt_run_tags,
                    existing_prompt_memories,
                    job_config,
                    dedup_system_prompt_override,
                )
                .await;
            }
            Ok(other) => return Ok(Some(other)),
            Err(error) => {
                if error.downcast_ref::<LlmOutputTruncatedError>().is_some() {
                    truncation_feedback = Some(build_truncation_feedback(max_tokens, false));
                }
                if let Some(error) = error.downcast_ref::<select_for_match::MatchError>() {
                    selection_feedback = Some(select_for_match::feedback(error));
                }
                if let Some(size_error) = error.downcast_ref::<PromptMemorySizeError>() {
                    size_feedback = Some(build_size_feedback(size_error, false));
                }
                let non_retryable = is_non_retryable_llm_error(&error);
                let rate_limited = is_rate_limited_llm_error(&error);
                warn!(
                    attempt,
                    max_attempts,
                    error = %error,
                    non_retryable,
                    rate_limited,
                    "prompt memory pool extraction LLM attempt failed"
                );
                last_error = Some(error);
                if non_retryable || rate_limited {
                    warn!(
                        attempt,
                        non_retryable,
                        rate_limited,
                        "prompt memory pool extraction provider retry aborted"
                    );
                    break;
                }
                if attempt < max_attempts {
                    sleep(llm_provider_retry_delay(attempt)).await;
                }
            }
        }
    }

    Err(last_error
        .unwrap_or_else(|| anyhow!("prompt memory pool extraction failed without captured error"))
        .context("prompt memory pool extraction failed after max attempts"))
}

async fn dedupe_candidate_with_llm(
    config: &LlmDigestConfig,
    client: &reqwest::Client,
    url: &str,
    candidate: PromptMemoryCandidate,
    prompt_run_tags: &[PromptRunTag],
    existing_prompt_memories: &[PromptMemory],
    job_config: &PromptMemoryExtractJobConfig,
    system_prompt_override: Option<String>,
) -> Result<Option<PromptMemoryPoolExtraction>> {
    candidate.validate_for_write("create", None)?;
    let similar_prompt_memories = similar_existing_prompt_memories(
        &candidate,
        existing_prompt_memories,
        PROMPT_MEMORY_DEDUP_EXISTING_LIMIT,
    );
    if similar_prompt_memories.is_empty() {
        validate_prompt_memory_size(&candidate.prompt, None)?;
        info!(
            prompt_memory_candidate_id = %candidate.id,
            title = %candidate.title,
            "prompt memory governance skipped because no related existing memories were found"
        );
        return Ok(Some(PromptMemoryPoolExtraction::Create(candidate)));
    }

    let system_prompt = match system_prompt_override {
        Some(prompt) => prompt,
        None => load_system_prompt(PROMPT_MEMORY_DEDUP_PROMPT_PATH)?,
    };
    let max_tokens = job_config.max_tokens;
    let user_prompt = build_dedup_user_prompt(&candidate, &similar_prompt_memories);
    let mut last_error = None;
    let mut size_feedback = None;
    let mut selection_feedback = None;
    let mut truncation_feedback = None;
    let max_attempts = llm_provider_attempts(job_config.max_attempts);

    // 治理失败保留未消费的来源供任务重试，不把失败变成额外的新卡片。
    for attempt in 1..=max_attempts {
        let mut messages = vec![
            ChatMessage::system(system_prompt.clone()),
            ChatMessage::user(user_prompt.clone()),
        ];
        if let Some(feedback) = &size_feedback {
            messages.push(ChatMessage::user(feedback));
        }
        if let Some(feedback) = &selection_feedback {
            messages.push(ChatMessage::user(feedback));
        }
        if let Some(feedback) = &truncation_feedback {
            messages.push(ChatMessage::user(feedback));
        }
        let request = ChatCompletionRequest::with_max_tokens(config, messages, max_tokens);
        info!(
            attempt,
            max_attempts,
            provider = config.provider.as_str(),
            model = %config.model,
            prompt_memory_candidate_id = %candidate.id,
            similar_prompt_memory_count = similar_prompt_memories.len(),
            max_tokens,
            "prompt memory governance LLM attempt started"
        );

        let result = send_llm_request(
            client,
            url,
            &config.api_key,
            &request,
            config.timeout_seconds,
            config.log_mode,
            "dedup",
            None,
        )
        .await
        // Validation belongs inside the retry loop, before any result is persisted.
        // Each attempt starts from the original candidate, never a rejected body.
        .and_then(|content| {
            let decision = parse_prompt_memory_dedup_response(&content)?;
            let mut final_candidate = candidate.clone();
            if let Some(ids) = &decision.selected_card_ids {
                if let Some(skip) = select_for_match::narrow_sources(
                    &mut final_candidate, ids, prompt_run_tags, job_config.min_selected_runs,
                )? {
                    return Ok(Some(PromptMemoryPoolExtraction::Skip(skip)));
                }
            }
            let mut extraction = build_pool_extraction_from_dedup_response(
                final_candidate,
                &similar_prompt_memories,
                decision,
            )?;
            if let Some(extraction) = &mut extraction {
                select_for_match::approve_governance(&candidate, &similar_prompt_memories, extraction)?;
            }
            Ok(extraction)
        });

        match result {
            Ok(extraction) => return Ok(extraction),
            Err(error) => {
                if error.downcast_ref::<LlmOutputTruncatedError>().is_some() {
                    truncation_feedback = Some(build_truncation_feedback(max_tokens, true));
                }
                if let Some(size_error) = error.downcast_ref::<PromptMemorySizeError>() {
                    size_feedback = Some(build_size_feedback(size_error, true));
                }
                if let Some(error) = error.downcast_ref::<select_for_match::MatchError>() {
                    selection_feedback = Some(select_for_match::feedback(error));
                }
                let non_retryable = is_non_retryable_llm_error(&error);
                let rate_limited = is_rate_limited_llm_error(&error);
                warn!(
                    attempt,
                    max_attempts,
                    error = %error,
                    non_retryable,
                    rate_limited,
                    "prompt memory governance LLM attempt failed"
                );
                last_error = Some(error);
                if non_retryable || rate_limited {
                    warn!(
                        attempt,
                        non_retryable,
                        rate_limited,
                        "prompt memory governance provider retry aborted"
                    );
                    break;
                }
                if attempt < max_attempts {
                    sleep(llm_provider_retry_delay(attempt)).await;
                }
            }
        }
    }

    Err(last_error
        .unwrap_or_else(|| anyhow!("no governance response"))
        .context("prompt memory governance failed after max attempts; sources retained for retry"))
}

async fn evaluate_lifecycle_with_llm(
    config: &LlmDigestConfig,
    candidate: &PromptMemory,
    similar_prompt_memories: &[PromptMemory],
    max_attempts: u32,
    max_tokens: u32,
) -> Result<PromptMemoryLifecycleDecision> {
    let system_prompt = load_system_prompt(PROMPT_MEMORY_LIFECYCLE_PROMPT_PATH)?;
    let max_tokens = max_tokens.min(PROMPT_MEMORY_LIFECYCLE_MAX_TOKENS);
    let request = ChatCompletionRequest::with_max_tokens(
        config,
        vec![
            ChatMessage::system(system_prompt),
            ChatMessage::user(build_lifecycle_user_prompt(
                candidate,
                similar_prompt_memories,
            )),
        ],
        max_tokens,
    );
    let client = build_llm_http_client(config.timeout_seconds).context(
        "failed to build OpenAI-compatible LLM client for prompt memory lifecycle evaluation",
    )?;
    let url = config.chat_completions_url()?;
    let mut last_error = None;
    let max_attempts = llm_provider_attempts(max_attempts);

    for attempt in 1..=max_attempts {
        info!(
            attempt,
            max_attempts,
            provider = config.provider.as_str(),
            model = %config.model,
            prompt_memory_id = %candidate.id,
            similar_prompt_memory_count = similar_prompt_memories.len(),
            max_tokens,
            "prompt memory lifecycle LLM attempt started"
        );

        let result = send_llm_request(
            &client,
            &url,
            &config.api_key,
            &request,
            config.timeout_seconds,
            config.log_mode,
            "lifecycle",
            None,
        )
        .await
        .and_then(|content| parse_prompt_memory_lifecycle_response(&content));

        match result {
            Ok(decision) => return Ok(decision),
            Err(error) => {
                let non_retryable = is_non_retryable_llm_error(&error);
                let rate_limited = is_rate_limited_llm_error(&error);
                warn!(
                    attempt,
                    max_attempts,
                    error = %error,
                    non_retryable,
                    rate_limited,
                    "prompt memory lifecycle LLM attempt failed"
                );
                last_error = Some(error);
                if non_retryable || rate_limited {
                    warn!(
                        attempt,
                        non_retryable,
                        rate_limited,
                        "prompt memory lifecycle provider retry aborted"
                    );
                    break;
                }
                if attempt < max_attempts {
                    sleep(llm_provider_retry_delay(attempt)).await;
                }
            }
        }
    }

    Err(last_error
        .unwrap_or_else(|| {
            anyhow!("prompt memory lifecycle evaluation failed without captured error")
        })
        .context("prompt memory lifecycle evaluation failed after max attempts"))
}

fn build_pool_extraction_from_llm_response(
    prompt_runs: &[PromptRun],
    prompt_run_tags: &[PromptRunTag],
    memory: LlmPromptMemoryPoolResponse,
    provider: &str,
    model: &str,
    min_selected_runs: usize,
) -> Result<PromptMemoryPoolExtraction> {
    if let Some(reason) = memory.skip_reason {
        return Ok(PromptMemoryPoolExtraction::Skip(
            PromptMemorySkipCandidate {
                reason: Some(reason),
            },
        ));
    }
    // Match the selected records before accepting or validating the summary body.
    let sources = match select_for_match::select_sources(&memory, prompt_runs, prompt_run_tags, min_selected_runs)? {
        select_for_match::Selection::Matched(sources) => sources,
        select_for_match::Selection::Skip(skip) => return Ok(PromptMemoryPoolExtraction::Skip(skip)),
    };
    let title = memory
        .title
        .context("prompt memory pool title must not be empty")?;
    let prompt = memory
        .prompt
        .context("prompt memory pool content must not be empty")?;
    validate_prompt_memory_size(&prompt, None)?;

    let selected_project = sources.project;
    let selected_run_ids = sources.run_ids;
    let selected_tag_ids = sources.tag_ids;
    let scope_key = memory
        .scope_key
        .unwrap_or_else(|| default_scope_key(&selected_project));
    let now = Utc::now();

    let mut candidate = PromptMemoryCandidate {
        id: deterministic_candidate_id(&selected_project, &scope_key, &selected_run_ids),
        scope_key,
        project: Some(selected_project),
        title,
        prompt,
        rationale: memory.rationale,
        remark: memory.remark,
        source_prompt_run_ids: selected_run_ids,
        source_prompt_run_tag_ids: selected_tag_ids,
        confidence: memory.confidence,
        metadata: json!({
            "version": super::PROMPT_MEMORY_EXTRACT_PROMPT_VERSION,
            "source": "llm_pool_worker",
            "provider": provider,
            "model": model,
            "input_shape": "original_sources_with_digest_index",
            "generated_at": now,
            "prompt_run_pool_count": prompt_runs.len(),
            "prompt_run_tag_pool_count": prompt_run_tags.len(),
            "min_selected_runs": min_selected_runs,
            "max_selected_runs": prompt_runs.len(),
            "selection": sources.metadata,
        }),
        source_documents: sources.documents,
        created_at: now,
    };
    select_for_match::seal(&mut candidate, "create", None);
    Ok(PromptMemoryPoolExtraction::Create(candidate))
}

fn build_pool_extraction_from_dedup_response(
    mut candidate: PromptMemoryCandidate,
    existing_prompt_memories: &[PromptMemory],
    decision: LlmPromptMemoryDedupResponse,
) -> Result<Option<PromptMemoryPoolExtraction>> {
    let reason = decision
        .reason
        .or(decision.merge_reason)
        .or(decision.reject_reason)
        .or(decision.skip_reason);
    let action = decision
        .decision
        .as_deref()
        .context("Stage-2 requires an explicit decision")?;
    info!(prompt_memory_candidate_id=%candidate.id, project=?candidate.project,
        action, target=?decision.target_prompt_memory_id.or(decision.merge_prompt_memory_id),
        reason=?reason, "prompt memory governance decision selected");
    let extraction = match action {
        "create" => {
            // Governance normally reuses the already checked summary. If its
            // in-call source review corrects it, persist that final version.
            if let Some(title) = decision.title {
                ensure!(!title.trim().is_empty(), "create requires a non-empty title");
                candidate.title = title;
            }
            if let Some(prompt) = decision.prompt {
                candidate.prompt = prompt;
            }
            candidate.rationale = decision.rationale.or(candidate.rationale);
            candidate.remark = decision.remark.or(candidate.remark);
            validate_prompt_memory_size(&candidate.prompt, None)?;
            PromptMemoryPoolExtraction::Create(candidate)
        }
        "reject" | "skip" => PromptMemoryPoolExtraction::Skip(PromptMemorySkipCandidate { reason }),
        action @ ("merge" | "update_memory") => {
            let id = decision
                .target_prompt_memory_id
                .or(decision.merge_prompt_memory_id)
                .context("missing target_prompt_memory_id")?;
            let target = existing_prompt_memories
                .iter()
                .find(|m| m.id == id)
                .context("unknown target_prompt_memory_id")?;
            ensure!(
                candidate
                    .project
                    .as_deref()
                    .is_some_and(|p| !p.trim().is_empty())
                    && candidate.project == target.project,
                "target project mismatch"
            );
            if action == "merge" {
                PromptMemoryPoolExtraction::MergeIntoExisting(PromptMemoryMergeCandidate {
                    candidate,
                    prompt_memory_id: id,
                    expected_revision_no: target.revision_no,
                    reason,
                    confidence: decision.confidence,
                })
            } else {
                candidate.title = decision
                    .title
                    .context("update_memory requires complete title")?;
                candidate.prompt = decision
                    .prompt
                    .context("update_memory requires complete prompt")?;
                candidate.rationale = decision.rationale.or(target.rationale.clone());
                candidate.remark = decision.remark.or(target.remark.clone());
                candidate.scope_key = target.scope_key.clone();
                ensure!(
                    !candidate.title.trim().is_empty(),
                    "update_memory requires complete title"
                );
                validate_prompt_memory_size(
                    &candidate.prompt, Some(target.prompt.chars().count()),
                )?;
                PromptMemoryPoolExtraction::UpdateMemory(PromptMemoryUpdateCandidate {
                    candidate,
                    target_prompt_memory_id: id,
                    expected_revision_no: target.revision_no,
                    reason,
                    confidence: decision.confidence,
                })
            }
        }
        other => {
            return Err(anyhow!(
                "unsupported prompt memory governance decision: {other}"
            ))
        }
    };
    Ok(Some(extraction))
}

fn similar_existing_prompt_memories(
    candidate: &PromptMemoryCandidate,
    existing_prompt_memories: &[PromptMemory],
    limit: usize,
) -> Vec<PromptMemory> {
    let candidate_text = candidate_search_text(candidate);
    let mut scored = existing_prompt_memories
        .iter()
        .filter(|prompt_memory| {
            prompt_memory.project == candidate.project
                && prompt_memory.status == "active"
                && prompt_memory.invalid_at.is_none()
        })
        .map(|prompt_memory| {
            let scope_score = if prompt_memory.scope_key == candidate.scope_key {
                1.0
            } else {
                super::text_similarity(&candidate.scope_key, &prompt_memory.scope_key)
            };
            let title_score = super::text_similarity(&candidate.title, &prompt_memory.title);
            let body_score = super::text_similarity(
                &candidate_text,
                &super::prompt_memory_search_text(prompt_memory),
            );
            let score = scope_score * 0.15 + title_score * 0.35 + body_score * 0.65;
            (score, prompt_memory)
        })
        .filter(|(score, _)| *score > 0.05)
        .collect::<Vec<_>>();

    scored.sort_by(|left, right| {
        right
            .0
            .total_cmp(&left.0)
            .then_with(|| right.1.updated_at.cmp(&left.1.updated_at))
    });
    scored
        .into_iter()
        .take(limit)
        .map(|(_, prompt_memory)| prompt_memory.clone())
        .collect()
}

fn candidate_search_text(candidate: &PromptMemoryCandidate) -> String {
    [
        candidate.scope_key.as_str(),
        candidate.title.as_str(),
        candidate.prompt.as_str(),
        candidate.rationale.as_deref().unwrap_or_default(),
        candidate.remark.as_deref().unwrap_or_default(),
    ]
    .join("\n")
}

fn deterministic_candidate_id(
    project: &str,
    scope_key: &str,
    source_prompt_run_ids: &[Uuid],
) -> Uuid {
    let run_ids = source_prompt_run_ids
        .iter()
        .map(Uuid::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let key = format!("prompt_memory_candidate:{project}:{scope_key}:{run_ids}");
    Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes())
}

fn default_scope_key(project: &str) -> String {
    format!(
        "project/{}/memory/auto",
        normalize_scope_key_segment(project, 80)
    )
}

#[cfg(test)]
pub(super) fn extract_test_selection(
    runs: &[PromptRun],
    tags: &[PromptRunTag],
    mut response: serde_json::Value,
) -> Result<PromptMemoryPoolExtraction> {
    // Source-binding fixtures use an explicit match; protocol tests parse raw responses directly.
    if response.get("select_for_match").is_none() && response.get("selected_card_ids").is_some() {
        response["select_for_match"] = json!({"center":"测试主题","matched_card_ids":response["selected_card_ids"]});
    }
    let parsed = parse_prompt_memory_pool_response(&response.to_string())?;
    build_pool_extraction_from_llm_response(runs, tags, parsed, "test", "model", 3)
}

#[cfg(test)]
mod tests {
    mod select_for_match;
    mod project_boundaries;
    mod size_guards;
    mod output_limits;
    mod source_selection;
    use super::*;

    #[test]
    fn build_pool_user_prompt_includes_originals_and_digest_index_without_catalog() {
        let run_id = Uuid::new_v4();
        let tag = build_test_tag(
            run_id,
            "topic",
            "memory_binding",
            Some("记忆绑定"),
            Some("多条 tag 指向 prompt_memory 绑定流程。"),
            json!({"one_line_summary": "通过标签摘要沉淀长期记忆。"}),
        );
        let run = build_test_run(
            run_id,
            "本地已改为 10 分钟，尚未重建容器",
            Some("完整回复正文直接进入 prompt_memory 提取输入"),
            Some("一句话摘要来自 prompt_runs。"),
            json!({}),
        );
        let prompt = build_pool_user_prompt(&[run], &[tag], 1).unwrap();

        assert!(prompt.contains("digest_cards"));
        assert!(!prompt.contains("existing_topics"));
        assert!(prompt.contains("card_id"));
        assert!(prompt.contains("一句话摘要来自 prompt_runs"));
        assert!(!prompt.contains("topic=记忆绑定"));
        assert!(prompt.contains("本地已改为 10 分钟"));
        assert!(prompt.contains("selected_card_ids_required"));
        assert!(!prompt.contains("多条 tag 指向 prompt_memory 绑定流程"));
        assert!(!prompt.contains("通过标签摘要沉淀长期记忆"));
        assert!(prompt.contains("完整回复正文直接进入"));
    }

    #[test]
    fn build_dedup_user_prompt_includes_complete_minimal_memory_cards() {
        let memory_id = Uuid::new_v4();
        let candidate = PromptMemoryCandidate {
            id: Uuid::new_v4(),
            scope_key: "project/shrimp-memory/memory/modeling".to_string(),
            project: Some("shrimp-memory".to_string()),
            title: "提取频率改为 10 分钟".to_string(),
            prompt: "代码层面已将提取间隔从 30 分钟改为 10 分钟，本地单测通过。".to_string(),
            rationale: Some("多条 run 支持。".to_string()),
            remark: None,
            source_prompt_run_ids: vec![Uuid::new_v4()],
            source_prompt_run_tag_ids: vec![Uuid::new_v4()],
            confidence: Some(0.9),
            metadata: json!({}),
            source_documents: Vec::new(),
            created_at: Utc::now(),
        };
        let existing_memory = build_test_memory(
            memory_id,
            "提取频率为 30 分钟",
            "线上当前提取间隔为 30 分钟。",
        );

        let prompt = build_dedup_user_prompt(&candidate, &[existing_memory]);

        assert!(prompt.contains("candidate_prompt_memory"));
        assert!(prompt.contains("similar_existing_prompt_memories"));
        assert!(prompt.contains(&memory_id.to_string()));
        assert!(prompt.contains("update_memory"));
        assert!(prompt.contains("create"));
        let request: serde_json::Value = serde_json::from_str(&prompt).unwrap();
        assert!(request["allowed_decisions"]
            .as_array()
            .unwrap()
            .contains(&json!("create")));
        assert!(request["decision_rules"]["create"].is_string());
        assert!(prompt.contains("reject"));
        assert!(!prompt.contains("verification_status"));
        assert!(!prompt.contains("environment"));
        assert!(!prompt.contains("fact_time"));
        assert!(prompt.contains("线上当前提取间隔为 30 分钟"));
    }

    #[test]
    fn build_pool_user_prompt_does_not_fall_back_to_tag_summary() {
        let run_id = Uuid::new_v4();
        let tag = build_test_tag(
            run_id,
            "decision_state",
            "confirmed",
            Some("已确认"),
            None,
            json!({"one_line_summary": "tag metadata 里的一句话摘要。"}),
        );
        let run = build_test_run(
            run_id,
            "[missing captured user request]",
            None,
            None,
            json!({}),
        );

        let prompt = build_pool_user_prompt(&[run], &[tag], 1).unwrap();

        assert!(!prompt.contains("tag metadata 里的一句话摘要"));
        let input: serde_json::Value = serde_json::from_str(&prompt).unwrap();
        assert_eq!(input["source_documents"][0]["request_text"], serde_json::Value::Null);
        assert_eq!(input["source_documents"][0]["request_missing"], true);
    }

    #[test]
    fn build_pool_user_prompt_prefers_digest_metadata_summary_over_response_summary() {
        let run_id = Uuid::new_v4();
        let run = build_test_run(
            run_id,
            "原始请求",
            None,
            Some("列级 response_summary 不应优先"),
            json!({
                "prompt_run_digest": {
                    "one_line_summary": "metadata digest 摘要优先"
                }
            }),
        );

        let prompt = build_pool_user_prompt(&[run], &[], 1).unwrap();

        assert!(prompt.contains("metadata digest 摘要优先"));
        assert!(!prompt.contains("列级 response_summary 不应优先"));
    }

    #[test]
    fn parses_prompt_memory_pool_response_ignoring_legacy_qualifier_values() {
        let content = r#"{
              "topic_key": "LLM Backend",
              "topic_title": "LLM 后端配置",
              "title": "切换到 Vertex AI DeepSeek",
              "prompt": "LLM 摘要与记忆提取后端已切到 Vertex AI DeepSeek，本地验证通过。",
              "rationale": "基于卡片 1、3 的观察，多条 run 支持，具有极高的复用价值。",
              "environment": {"ignored": true},
              "verification_status": 123,
              "fact_time": "not-a-date",
              "confidence": 0.88,
              "selected_card_ids": [1, "3"]
            }"#;

        let parsed = parse_prompt_memory_pool_response(&content).expect("parse pool response");

        assert_eq!(parsed.title.as_deref(), Some("切换到 Vertex AI DeepSeek"));
        assert_eq!(
            parsed.rationale.as_deref(),
            Some("基于的观察，多条 run 支持。")
        );
        assert_eq!(parsed.selected_card_ids, Some(vec![1, 3]));
    }

    #[test]
    fn accepts_skip_responses_with_legacy_freeze_clusters() {
        let response = json!({
            "skip_reason": "需要更多同主题记录",
            "freeze_clusters": [{"reason_type": "below_min_selected_runs", "card_ids": [1, 2]}]
        });
        let result = extract_test_selection(&[], &[], response).unwrap();
        assert!(matches!(result, PromptMemoryPoolExtraction::Skip(skip)
            if skip.reason.as_deref() == Some("需要更多同主题记录")));
    }

    #[test]
    fn sanitize_card_references_removes_empty_parentheses_left_by_card_ids() {
        let cleaned =
            sanitize_card_references("该主题在多次讨论（卡片 1、3）中被确认，具有长期复用价值。");

        assert_eq!(cleaned, "该主题在多次讨论中被确认。");
    }

    #[test]
    fn normalizes_scope_key_for_prompt_memories_storage() {
        let raw_scope_key = format!(
            "项目 / shrimp-memory / {} / 自动归纳",
            "very-long-segment-".repeat(12)
        );

        let normalized = normalize_scope_key(&raw_scope_key);

        assert!(!normalized.is_empty());
        assert!(normalized.len() <= PROMPT_MEMORY_SCOPE_KEY_MAX_CHARS);
        assert!(normalized
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '-' | '_' | '.' | ':')));
    }

    #[test]
    fn default_scope_key_is_storage_safe() {
        let scope_key = default_scope_key("Shrimp Memory / 中文项目");

        assert_eq!(scope_key, "project/shrimp-memory/memory/auto");
        assert!(scope_key.len() <= PROMPT_MEMORY_SCOPE_KEY_MAX_CHARS);
    }

    #[test]
    fn field_limits_preserve_long_titles_and_scope_keys_in_both_stages() {
        for count in [120, 255, 256, 500, 501] {
            let title = "记".repeat(count);
            let scope = "a".repeat(200);
            let first = parse_prompt_memory_pool_response(&json!({
                "title":title,"prompt":"完整正文", "scope_key":scope,
            }).to_string()).unwrap();
            let normalized = first.title.unwrap();
            assert_eq!(normalized.chars().count(), count.min(500));
            assert_eq!(first.scope_key.as_deref(), Some(scope.as_str()));
            if count <= 500 {
                assert_eq!(normalized, title);
            } else {
                assert!(normalized.ends_with("..."));
            }
            for decision in ["create", "update_memory"] {
                let governed = parse_prompt_memory_dedup_response(&json!({
                    "decision":decision,"title":title,"prompt":"完整正文",
                }).to_string()).unwrap();
                assert_eq!(governed.title.as_deref(), Some(normalized.as_str()));
            }
        }
        assert_eq!(normalize_scope_key(&"a".repeat(201)), "a".repeat(200));
    }

    #[test]
    fn both_model_inputs_advertise_the_shared_field_limits() {
        let (runs, tags) = tagged_pool(3);
        let pool: serde_json::Value = serde_json::from_str(&build_pool_user_prompt(&runs, &tags, 3).unwrap()).unwrap();
        let PromptMemoryPoolExtraction::Create(candidate) = extract_test_selection(&runs, &tags,
            json!({"selected_card_ids":[1,2,3],"title":"标题","prompt":"完整正文"})).unwrap() else { panic!("create"); };
        let governance: serde_json::Value = serde_json::from_str(&build_dedup_user_prompt(&candidate, &[])).unwrap();
        assert_eq!(pool["field_limits"], governance["field_limits"]);
        assert_eq!(pool["field_limits"]["title_max_chars"], 500);
        assert_eq!(pool["field_limits"]["scope_key_max_chars"], 200);
        assert_eq!(pool["constraints"]["scope_key_max_chars"], 200);
    }

    #[test]
    fn builds_pool_candidate_binds_tags_only_for_selected_cards() {
        let selected_run_id = Uuid::new_v4();
        let ignored_run_id = Uuid::new_v4();
        let selected_tag_id = Uuid::new_v4();
        let ignored_tag_id = Uuid::new_v4();
        let selected_run = build_test_run(
            selected_run_id,
            "选中的 run",
            None,
            Some("选中的摘要"),
            json!({}),
        );
        let ignored_run = build_test_run(
            ignored_run_id,
            "未选中的 run",
            None,
            Some("未选中的摘要"),
            json!({}),
        );
        let selected_tag = build_test_tag_with_id(
            selected_tag_id,
            selected_run_id,
            "topic",
            "memory_worker",
            Some("记忆 Worker"),
            Some("被选中的证据"),
            json!({}),
        );
        let ignored_tag = build_test_tag_with_id(
            ignored_tag_id,
            ignored_run_id,
            "topic",
            "other",
            Some("其他主题"),
            Some("不应绑定"),
            json!({}),
        );

        let result = build_pool_extraction_from_llm_response(
            &[selected_run, ignored_run],
            &[selected_tag, ignored_tag],
            LlmPromptMemoryPoolResponse {
                title: Some("Worker 自动归纳".to_string()),
                prompt: Some("自动归纳只绑定选中的证据。".to_string()),
                rationale: Some("选中的 run/tag 同主题。".to_string()),
                remark: None,
                scope_key: Some("project/shrimp-memory/memory/worker".to_string()),
                confidence: Some(0.9),
                selected_card_ids: Some(vec![1]),
                select_for_match: Some(types::SelectForMatch { center:Some("来源绑定".into()), matched_card_ids:Some(vec![1]), reason:None }),
                merge_prompt_memory_id: None,
                skip_reason: None,
            },
            "aiping",
            "glm-test",
            1,
        )
        .expect("build candidate");
        let PromptMemoryPoolExtraction::Create(candidate) = result else {
            panic!("expected a candidate from card IDs")
        };

        assert_eq!(candidate.source_prompt_run_ids, vec![selected_run_id]);
        assert_eq!(candidate.source_prompt_run_tag_ids, vec![selected_tag_id]);

        assert_eq!(candidate.title, "Worker 自动归纳");
    }

    #[test]
    fn builds_pool_candidate_derives_run_and_tag_ids_from_selected_card_ids() {
        let selected_run_id = Uuid::new_v4();
        let selected_tag_id = Uuid::new_v4();
        let selected_run = build_test_run(
            selected_run_id,
            "选中的 run",
            None,
            Some("选中的摘要"),
            json!({}),
        );
        let selected_tag = build_test_tag_with_id(
            selected_tag_id,
            selected_run_id,
            "topic",
            "digest_cards_minimal",
            Some("最小摘要卡片"),
            Some("LLM 只输出 card ID，服务端绑定 run/tag"),
            json!({}),
        );

        let result = build_pool_extraction_from_llm_response(
            &[selected_run],
            &[selected_tag],
            LlmPromptMemoryPoolResponse {
                title: Some("最小摘要卡片".to_string()),
                prompt: Some("digest_cards 只暴露摘要卡片。".to_string()),
                rationale: Some("card ID 足够绑定来源。".to_string()),
                remark: None,
                scope_key: Some("project/shrimp-memory/memory/digest-cards".to_string()),
                confidence: Some(0.88),
                selected_card_ids: Some(vec![1]),
                select_for_match: Some(types::SelectForMatch { center:Some("来源绑定".into()), matched_card_ids:Some(vec![1]), reason:None }),
                merge_prompt_memory_id: None,
                skip_reason: None,
            },
            "aiping",
            "glm-test",
            1,
        )
        .expect("build candidate from card ids");
        let PromptMemoryPoolExtraction::Create(candidate) = result else {
            panic!("expected a candidate from card IDs")
        };

        assert_eq!(candidate.source_prompt_run_ids, vec![selected_run_id]);
        assert_eq!(candidate.source_prompt_run_tag_ids, vec![selected_tag_id]);
    }

    fn tagged_pool(size: usize) -> (Vec<PromptRun>, Vec<PromptRunTag>) {
        (0..size)
            .map(|_| {
                let run = build_test_run(Uuid::new_v4(), "request", None, None, json!({}));
                let tag = build_test_tag(run.id, "topic", "memory", None, None, json!({}));
                (run, tag)
            })
            .unzip()
    }

    #[test]
    fn sub_threshold_selections_return_skip_for_distinct_valid_runs() {
        let (runs, tags) = tagged_pool(16);
        for count in 1..=2 {
            let result = extract_test_selection(&runs, &tags,
                json!({"selected_card_ids": (1..=count).collect::<Vec<_>>()})).unwrap();
            let PromptMemoryPoolExtraction::Skip(skip) = result else {
                panic!("expected skip")
            };
            assert!(skip.reason.unwrap().contains(&format!("matched {count} runs")));
        }
        for response in [
            json!({"selected_card_ids": [0,17]}),
            json!({"selected_card_ids": [1,1]}),
            json!({"selected_card_ids": [1,17]}),
            json!({"source_prompt_run_ids": [runs[0].id]}),
            json!({"source_prompt_run_tag_ids": [tags[0].id]}),
        ] {
            assert!(extract_test_selection(&runs, &tags, response).is_err());
        }
    }

    #[test]
    fn build_lifecycle_user_prompt_includes_candidate_and_similar_memories() {
        let candidate_id = Uuid::new_v4();
        let similar_id = Uuid::new_v4();
        let candidate = build_test_memory(
            candidate_id,
            "旧的 Prompt Memory 建模规则",
            "prompt_memory 与 prompt_run 的边界需要按长期记忆和运行日志区分。",
        );
        let similar = build_test_memory(
            similar_id,
            "Prompt Memory 与 Prompt Run 的概念区分及建模策略",
            "prompt_memory 是长期开发上下文，prompt_run 是具体执行日志。",
        );

        let prompt = build_lifecycle_user_prompt(&candidate, &[similar]);

        assert!(prompt.contains("govern_prompt_memory_lifecycle"));
        assert!(prompt.contains(&candidate_id.to_string()));
        assert!(prompt.contains(&similar_id.to_string()));
        assert!(prompt.contains("target_prompt_memory_id"));
        assert!(prompt.contains("superseded_by_prompt_memory_id"));
        assert!(prompt.contains("similar_active_prompt_memories"));
        assert!(prompt.contains("deprecate_existing"));
    }

    #[test]
    fn parses_prompt_memory_lifecycle_response_with_supersede_target() {
        let old_id = Uuid::new_v4();
        let new_id = Uuid::new_v4();
        let content = format!(
            r#"{{
              "decision": "supersede_existing",
              "target_prompt_memory_id": "{old_id}",
              "superseded_by_prompt_memory_id": "{new_id}",
              "reason": "Card 2 的旧规则已被新记忆覆盖，具有长期复用价值。",
              "confidence": 0.93
            }}"#
        );

        let parsed = parse_prompt_memory_lifecycle_response(&content).expect("parse lifecycle");

        assert_eq!(parsed.decision, "supersede_existing");
        assert_eq!(parsed.target_prompt_memory_id, Some(old_id));
        assert_eq!(parsed.superseded_by_prompt_memory_id, Some(new_id));
        assert_eq!(parsed.reason.as_deref(), Some("的旧规则已被新记忆覆盖。"));
        assert_eq!(parsed.confidence, Some(0.93));
    }

    #[test]
    fn parses_prompt_memory_lifecycle_response_with_deprecate_target() {
        let old_id = Uuid::new_v4();
        let content = format!(
            r#"{{
              "decision": "deprecated",
              "target_prompt_memory_id": "{old_id}",
              "reason": "旧记忆仍描述 HTTP API 入口，但当前实现已经切到 MCP-only。",
              "confidence": 0.91
            }}"#
        );

        let parsed = parse_prompt_memory_lifecycle_response(&content).expect("parse lifecycle");

        assert_eq!(parsed.decision, "deprecate_existing");
        assert_eq!(parsed.target_prompt_memory_id, Some(old_id));
        assert_eq!(parsed.superseded_by_prompt_memory_id, None);
        assert_eq!(
            parsed.reason.as_deref(),
            Some("旧记忆仍描述 HTTP API 入口，但当前实现已经切到 MCP-only。")
        );
        assert_eq!(parsed.confidence, Some(0.91));
    }

    fn build_test_run(
        id: Uuid,
        request_text: &str,
        response_text: Option<&str>,
        response_summary: Option<&str>,
        metadata: serde_json::Value,
    ) -> PromptRun {
        PromptRun {
            id,
            prompt_memory_id: None,
            source: "test".to_string(),
            session_id: Some("session-1".to_string()),
            project: Some("shrimp-memory".to_string()),
            request_text: request_text.to_string(),
            response_text: response_text.map(ToString::to_string),
            response_summary: response_summary.map(ToString::to_string),
            feedback: None,
            outcome: Some("success".to_string()),
            duration_seconds: None,
            metadata,
            memory_extracted_at: None,
            created_at: Utc::now(),
        }
    }

    fn build_test_tag(
        prompt_run_id: Uuid,
        tag_type: &str,
        tag_value: &str,
        label: Option<&str>,
        evidence: Option<&str>,
        metadata: serde_json::Value,
    ) -> PromptRunTag {
        build_test_tag_with_id(
            Uuid::new_v4(),
            prompt_run_id,
            tag_type,
            tag_value,
            label,
            evidence,
            metadata,
        )
    }

    fn build_test_tag_with_id(
        id: Uuid,
        prompt_run_id: Uuid,
        tag_type: &str,
        tag_value: &str,
        label: Option<&str>,
        evidence: Option<&str>,
        metadata: serde_json::Value,
    ) -> PromptRunTag {
        PromptRunTag {
            id,
            prompt_run_id,
            prompt_memory_id: None,
            project: Some("shrimp-memory".to_string()),
            tag_type: tag_type.to_string(),
            tag_value: tag_value.to_string(),
            label: label.map(ToString::to_string),
            source: "llm".to_string(),
            confidence: Some(0.9),
            evidence: evidence.map(ToString::to_string),
            status: "active".to_string(),
            metadata,
            created_at: Utc::now(),
        }
    }

    fn build_test_memory(id: Uuid, title: &str, prompt: &str) -> PromptMemory {
        PromptMemory {
            id,
            topic_id: None,
            revision_no: 1,
            scope_key: "project/shrimp-memory/memory/test".to_string(),
            project: Some("shrimp-memory".to_string()),
            title: title.to_string(),
            prompt: prompt.to_string(),
            rationale: None,
            remark: None,
            status: "active".to_string(),
            invalid_at: None,
            superseded_by: None,
            metadata: json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }
}
