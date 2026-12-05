mod parser;
mod prompt_builder;
mod text;
mod types;

// prompt_memory 抽取拆成两段主流程：
// 1. 从 run 摘要卡片 + tags + 已有话题里生成带限定条件（环境、事实时间、验证状态）的知识点候选；
// 2. 与已有知识点比较，判断合并、版本演进、并列、独立新话题、冲突或拒绝。
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use anyhow::{anyhow, ensure, Context, Result};
use chrono::{DateTime, Utc};
use serde_json::json;
use tokio::time::sleep;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::{
    config::{LlmDigestConfig, PromptMemoryExtractJobConfig, PromptRunDigestConfig},
    domain::{
        derive_topic_key_from_scope_key, normalize_environment, normalize_topic_key,
        normalize_verification_status, MemoryTopic, PromptMemory, PromptMemoryCandidate, PromptRun,
        PromptRunTag,
    },
};

use super::llm_client::{
    build_llm_http_client, is_non_retryable_llm_error, is_rate_limited_llm_error,
    llm_provider_attempts, llm_provider_retry_delay, send_llm_request, ChatCompletionRequest,
    ChatMessage,
};
#[cfg(test)]
use crate::{
    config::{LlmProvider, PromptRunLogMode},
    domain::deterministic_memory_topic_id,
};
use parser::{
    parse_prompt_memory_dedup_response, parse_prompt_memory_lifecycle_response,
    parse_prompt_memory_pool_response,
};
use prompt_builder::{
    build_dedup_user_prompt, build_lifecycle_user_prompt, build_pool_user_prompt,
};
use text::{load_system_prompt, normalize_scope_key_segment};
#[cfg(test)]
use text::{normalize_scope_key, sanitize_card_references};
use types::{LlmPromptMemoryDedupResponse, LlmPromptMemoryPoolResponse};
pub(crate) use types::{
    PromptMemoryConflictCandidate, PromptMemoryLifecycleDecision, PromptMemoryMergeCandidate,
    PromptMemoryParallelCandidate, PromptMemoryPoolExtraction, PromptMemorySkipCandidate,
    PromptMemoryVersionCandidate,
};

const PROMPT_MEMORY_EXTRACT_PROMPT_PATH: &str = "prompts/prompt_memory_extract.md";
const PROMPT_MEMORY_DEDUP_PROMPT_PATH: &str = "prompts/prompt_memory_dedup.md";
const PROMPT_MEMORY_LIFECYCLE_PROMPT_PATH: &str = "prompts/prompt_memory_lifecycle.md";
const PROMPT_MEMORY_SCOPE_KEY_MAX_CHARS: usize = 128;
const PROMPT_MEMORY_DEDUP_EXISTING_LIMIT: usize = 12;
const PROMPT_MEMORY_EXTRACT_MAX_TOKENS: u32 = 8_192;
const PROMPT_MEMORY_DEDUP_MAX_TOKENS: u32 = 4_096;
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
        existing_topics: &[MemoryTopic],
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
        existing_topics: &[MemoryTopic],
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
                    existing_topics,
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
    existing_topics: &[MemoryTopic],
    existing_prompt_memories: &[PromptMemory],
) -> Result<Option<PromptMemoryPoolExtraction>> {
    let min_selected_runs = job_config.min_selected_runs;
    let max_selected_runs = job_config.max_selected_runs;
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
    let system_prompt = load_system_prompt(PROMPT_MEMORY_EXTRACT_PROMPT_PATH)?;
    let max_tokens = job_config.max_tokens.min(PROMPT_MEMORY_EXTRACT_MAX_TOKENS);
    // 归纳阶段喂摘要卡片 + 结构化 tags + 精简请求限定片段 + 已有话题清单。
    let request = ChatCompletionRequest::with_max_tokens(
        config,
        vec![
            ChatMessage::system(system_prompt),
            ChatMessage::user(build_pool_user_prompt(
                prompt_runs,
                prompt_run_tags,
                existing_topics,
                min_selected_runs,
                max_selected_runs,
            )),
        ],
        max_tokens,
    );
    let client = build_llm_http_client(config.timeout_seconds).context(
        "failed to build OpenAI-compatible LLM client for prompt memory pool extraction",
    )?;
    let url = config.chat_completions_url()?;
    let mut last_error = None;
    let max_attempts = llm_provider_attempts(job_config.max_attempts);

    // provider 网关偶发 504/空响应时重试；全部失败则不上写，防止坏结果污染 prompt_memories。
    for attempt in 1..=max_attempts {
        info!(
            attempt,
            max_attempts,
            provider = config.provider.as_str(),
            model = %config.model,
            prompt_run_count = prompt_runs.len(),
            prompt_run_tag_count = prompt_run_tags.len(),
            existing_topic_count = existing_topics.len(),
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
        .and_then(|content| parse_prompt_memory_pool_response(&content))
        .and_then(|selection| {
            build_pool_extraction_from_llm_response(
                prompt_runs,
                prompt_run_tags,
                selection,
                config.provider.as_str(),
                &config.model,
                min_selected_runs,
                max_selected_runs,
            )
        });

        match result {
            Ok(PromptMemoryPoolExtraction::Create(candidate)) => {
                return dedupe_candidate_with_llm(
                    config,
                    &client,
                    &url,
                    candidate,
                    existing_topics,
                    existing_prompt_memories,
                    job_config,
                )
                .await;
            }
            Ok(other) => return Ok(Some(other)),
            Err(error) => {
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
    existing_topics: &[MemoryTopic],
    existing_prompt_memories: &[PromptMemory],
    job_config: &PromptMemoryExtractJobConfig,
) -> Result<Option<PromptMemoryPoolExtraction>> {
    let topics_by_id = existing_topics
        .iter()
        .map(|topic| (topic.id, topic.clone()))
        .collect::<HashMap<_, _>>();
    let similar_prompt_memories = similar_existing_prompt_memories(
        &candidate,
        existing_prompt_memories,
        &topics_by_id,
        PROMPT_MEMORY_DEDUP_EXISTING_LIMIT,
    );
    if similar_prompt_memories.is_empty() {
        info!(
            prompt_memory_candidate_id = %candidate.id,
            title = %candidate.title,
            "prompt memory governance skipped because no related existing memories were found"
        );
        return Ok(Some(PromptMemoryPoolExtraction::Create(candidate)));
    }

    let system_prompt = load_system_prompt(PROMPT_MEMORY_DEDUP_PROMPT_PATH)?;
    let max_tokens = job_config.max_tokens.min(PROMPT_MEMORY_DEDUP_MAX_TOKENS);
    let request = ChatCompletionRequest::with_max_tokens(
        config,
        vec![
            ChatMessage::system(system_prompt),
            ChatMessage::user(build_dedup_user_prompt(
                &candidate,
                &similar_prompt_memories,
                &topics_by_id,
            )),
        ],
        max_tokens,
    );
    let mut last_error = None;
    let max_attempts = llm_provider_attempts(job_config.max_attempts);

    // 治理调用失败时不强行合并，保留候选作为新知识点创建，防止丢失新结论。
    for attempt in 1..=max_attempts {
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
        .and_then(|content| parse_prompt_memory_dedup_response(&content));

        match result {
            Ok(decision) => {
                return build_pool_extraction_from_dedup_response(
                    candidate,
                    &similar_prompt_memories,
                    &topics_by_id,
                    decision,
                );
            }
            Err(error) => {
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
                        non_retryable, rate_limited, "prompt memory governance provider retry aborted"
                    );
                    break;
                }
                if attempt < max_attempts {
                    sleep(llm_provider_retry_delay(attempt)).await;
                }
            }
        }
    }

    if job_config.full_sweep {
        return Err(last_error
            .unwrap_or_else(|| anyhow!("no governance response"))
            .context("prompt memory governance failed after max attempts"));
    }
    warn!(
        prompt_memory_candidate_id = %candidate.id,
        error = %last_error
            .as_ref()
            .map(|error| format!("{error:#}"))
            .unwrap_or_else(|| "unknown".to_string()),
        "prompt memory governance LLM failed after max attempts; falling back to creating candidate without forced merge"
    );
    Ok(Some(PromptMemoryPoolExtraction::Create(candidate)))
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
    max_selected_runs: usize,
) -> Result<PromptMemoryPoolExtraction> {
    if let Some(reason) = memory.skip_reason {
        return Ok(PromptMemoryPoolExtraction::Skip(
            PromptMemorySkipCandidate {
                reason: Some(reason),
            },
        ));
    }
    // 新协议优先使用 selected_card_ids：LLM 只选择卡片，真实 run/tag 绑定由服务端回查。
    // 旧的 source_prompt_run_ids/source_prompt_run_tag_ids 仍保留解析，兼容历史响应。
    let card_run_ids =
        run_ids_for_card_ids(memory.selected_card_ids.unwrap_or_default(), prompt_runs);
    let explicit_run_ids = unique_existing_run_ids(
        memory.source_prompt_run_ids.unwrap_or_default(),
        prompt_runs,
    );
    let selected_tag_ids_from_response = unique_existing_tag_ids(
        memory.source_prompt_run_tag_ids.unwrap_or_default(),
        prompt_run_tags,
    );
    let selected_run_ids = if !card_run_ids.is_empty() {
        card_run_ids
    } else if !explicit_run_ids.is_empty() {
        explicit_run_ids
    } else {
        run_ids_for_tag_ids(
            &selected_tag_ids_from_response,
            prompt_run_tags,
            prompt_runs,
        )
    };
    ensure!(
        !selected_run_ids.is_empty(),
        "prompt memory pool selected no valid runs"
    );
    if selected_run_ids.len() < min_selected_runs {
        return Ok(PromptMemoryPoolExtraction::Skip(
            PromptMemorySkipCandidate {
                reason: Some(format!(
                "selected {} runs, below minimum of {min_selected_runs}; waiting for more evidence",
                selected_run_ids.len()
            )),
            },
        ));
    }
    // 三种来源都已按当前池过滤、去重。max_selected_runs 只指导模型选卡。
    let title = memory
        .title
        .context("prompt memory pool title must not be empty")?;
    let prompt = memory
        .prompt
        .context("prompt memory pool content must not be empty")?;

    let selected_run_id_set = selected_run_ids.iter().copied().collect::<HashSet<_>>();
    // 如果 LLM 没返回 tag_id，就按选中的 run 自动绑定全部 active tags；
    // tag 归属由数据库事实决定，不交给 LLM 猜。
    let selected_tag_ids = if selected_tag_ids_from_response.is_empty() {
        prompt_run_tags
            .iter()
            .filter(|tag| selected_run_id_set.contains(&tag.prompt_run_id))
            .map(|tag| tag.id)
            .collect::<Vec<_>>()
    } else {
        selected_tag_ids_from_response
            .into_iter()
            .filter(|tag_id| {
                prompt_run_tags.iter().any(|tag| {
                    tag.id == *tag_id && selected_run_id_set.contains(&tag.prompt_run_id)
                })
            })
            .collect::<Vec<_>>()
    };
    ensure!(
        !selected_tag_ids.is_empty(),
        "prompt memory pool selected no active source tags"
    );

    let selected_project = prompt_runs
        .iter()
        .find(|run| selected_run_id_set.contains(&run.id))
        .and_then(|run| run.project.clone())
        .unwrap_or_else(|| "unknown".to_string());
    let scope_key = memory
        .scope_key
        .unwrap_or_else(|| default_scope_key(&selected_project));
    let topic_key = memory
        .topic_key
        .map(|value| normalize_topic_key(&value))
        .unwrap_or_else(|| derive_topic_key_from_scope_key(&scope_key));
    let topic_title = memory.topic_title.unwrap_or_else(|| topic_key.clone());
    let latest_selected_run_time = prompt_runs
        .iter()
        .filter(|run| selected_run_id_set.contains(&run.id))
        .map(|run| run.created_at)
        .max();
    let fact_time = memory
        .fact_time
        .as_deref()
        .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
        .map(|dt| dt.with_timezone(&Utc))
        .or(latest_selected_run_time);
    let environment = normalize_environment(memory.environment.as_deref());
    let verification_status = normalize_verification_status(memory.verification_status.as_deref());
    let now = Utc::now();

    Ok(PromptMemoryPoolExtraction::Create(PromptMemoryCandidate {
        id: deterministic_candidate_id(&selected_project, &scope_key, &selected_run_ids),
        topic_key: Some(topic_key.clone()),
        topic_title: Some(topic_title.clone()),
        topic_description: memory.topic_description,
        scope_key,
        project: Some(selected_project),
        title,
        prompt,
        rationale: memory.rationale,
        remark: memory.remark,
        environment,
        fact_time,
        verification_status,
        source_prompt_run_ids: selected_run_ids,
        source_prompt_run_tag_ids: selected_tag_ids,
        confidence: memory.confidence,
        metadata: json!({
            "version": "prompt_memory_extract_v4",
            "source": "llm_pool_worker",
            "provider": provider,
            "model": model,
            "input_shape": "topic_knowledge_cards_pool",
            "topic_key": topic_key,
            "topic_title": topic_title,
            "generated_at": now,
            "prompt_run_pool_count": prompt_runs.len(),
            "prompt_run_tag_pool_count": prompt_run_tags.len(),
            "min_selected_runs": min_selected_runs,
            "max_selected_runs": max_selected_runs
        }),
        created_at: now,
    }))
}

fn build_pool_extraction_from_dedup_response(
    candidate: PromptMemoryCandidate,
    existing_prompt_memories: &[PromptMemory],
    topics_by_id: &HashMap<Uuid, MemoryTopic>,
    decision: LlmPromptMemoryDedupResponse,
) -> Result<Option<PromptMemoryPoolExtraction>> {
    let target_id = decision
        .target_prompt_memory_id
        .or(decision.merge_prompt_memory_id);
    let reason = decision
        .reason
        .or(decision.merge_reason)
        .or(decision.reject_reason)
        .or(decision.skip_reason);

    let extraction = match decision.decision.as_deref().unwrap_or("parallel") {
        "merge" | "merge_into_existing" => {
            let prompt_memory_id =
                target_id.ok_or_else(|| anyhow!("prompt memory governance merge missed target id"))?;
            ensure!(
                existing_prompt_memories
                    .iter()
                    .any(|prompt_memory| prompt_memory.id == prompt_memory_id),
                "prompt memory governance selected unknown merge target_prompt_memory_id: {}",
                prompt_memory_id
            );
            Ok(Some(PromptMemoryPoolExtraction::MergeIntoExisting(
                PromptMemoryMergeCandidate {
                    prompt_memory_id,
                    source_prompt_run_ids: candidate.source_prompt_run_ids,
                    source_prompt_run_tag_ids: candidate.source_prompt_run_tag_ids,
                    reason,
                    confidence: decision.confidence,
                },
            )))
        }
        "new_version" | "version" | "version_update" => {
            let target_prompt_memory_id = target_id
                .ok_or_else(|| anyhow!("prompt memory governance new_version missed target id"))?;
            existing_prompt_memories
                .iter()
                .find(|prompt_memory| prompt_memory.id == target_prompt_memory_id)
                .ok_or_else(|| {
                    anyhow!(
                        "prompt memory governance selected unknown new_version target_prompt_memory_id: {}",
                        target_prompt_memory_id
                    )
                })?;
            Ok(Some(PromptMemoryPoolExtraction::CreateVersion(
                PromptMemoryVersionCandidate {
                    candidate,
                    target_prompt_memory_id,
                    reason,
                    confidence: decision.confidence,
                },
            )))
        }
        "conflict" => {
            let target_prompt_memory_id = target_id
                .ok_or_else(|| anyhow!("prompt memory governance conflict missed target id"))?;
            ensure!(
                existing_prompt_memories
                    .iter()
                    .any(|prompt_memory| prompt_memory.id == target_prompt_memory_id),
                "prompt memory governance selected unknown conflict target_prompt_memory_id: {}",
                target_prompt_memory_id
            );
            Ok(Some(PromptMemoryPoolExtraction::CreateConflict(
                PromptMemoryConflictCandidate {
                    candidate,
                    target_prompt_memory_id,
                    reason,
                    confidence: decision.confidence,
                },
            )))
        }
        "reject" | "skip" => {
            let reason = reason.unwrap_or_else(|| "governance LLM rejected candidate".to_string());
            info!(reason, "prompt memory governance rejected candidate");
            Ok(Some(PromptMemoryPoolExtraction::Skip(
                PromptMemorySkipCandidate {
                    reason: Some(reason),
                },
            )))
        }
        "new_topic" => Ok(Some(PromptMemoryPoolExtraction::Create(candidate))),
        "parallel" => {
            let related_prompt_memory_id = target_id;
            Ok(Some(PromptMemoryPoolExtraction::CreateParallel(
                PromptMemoryParallelCandidate {
                    candidate,
                    related_prompt_memory_id,
                    reason,
                    confidence: decision.confidence,
                },
            )))
        }
        other => Err(anyhow!(
            "unsupported prompt memory governance decision: {other}"
        )),
    }?;
    Ok(extraction.map(|extraction| {
        enforce_topic_boundary(extraction, existing_prompt_memories, topics_by_id)
    }))
}

/// Both LLM governance and the final write path must enforce the same boundary.
pub(super) fn enforce_topic_boundary(
    extraction: PromptMemoryPoolExtraction,
    existing_prompt_memories: &[PromptMemory],
    topics_by_id: &HashMap<Uuid, MemoryTopic>,
) -> PromptMemoryPoolExtraction {
    let (candidate, target_id, decision) = match &extraction {
        PromptMemoryPoolExtraction::CreateVersion(v) => {
            (&v.candidate, Some(v.target_prompt_memory_id), "new_version")
        }
        PromptMemoryPoolExtraction::CreateConflict(c) => {
            (&c.candidate, Some(c.target_prompt_memory_id), "conflict")
        }
        PromptMemoryPoolExtraction::CreateParallel(p) => {
            (&p.candidate, p.related_prompt_memory_id, "parallel")
        }
        _ => return extraction,
    };
    let target = target_id.and_then(|id| existing_prompt_memories.iter().find(|m| m.id == id));
    if target.is_some_and(|target| is_same_topic_for_version(candidate, target, topics_by_id)) {
        return extraction;
    }
    let reason = match target {
        None => "target_missing",
        Some(target)
            if candidate.project.as_deref().map(str::trim)
                != target.project.as_deref().map(str::trim) =>
        {
            "project_mismatch"
        }
        Some(_) => "topic_mismatch_or_unresolved",
    };
    warn!(decision, reason, ?target_id, candidate_topic_key = %candidate.normalized_topic_key(),
        "prompt memory relation crossed topic boundary; creating independent memory");
    let mut candidate = match extraction {
        PromptMemoryPoolExtraction::CreateVersion(v) => v.candidate,
        PromptMemoryPoolExtraction::CreateConflict(c) => c.candidate,
        PromptMemoryPoolExtraction::CreateParallel(p) => p.candidate,
        _ => unreachable!(),
    };
    if !candidate.metadata.is_object() {
        candidate.metadata = json!({"original_metadata": candidate.metadata});
    }
    candidate.metadata["topic_boundary_downgrade"] = json!({
        "decision": decision,
        "reason": reason,
        "target_prompt_memory_id": target_id,
    });
    PromptMemoryPoolExtraction::Create(candidate)
}

fn is_same_topic_for_version(
    candidate: &PromptMemoryCandidate,
    target: &PromptMemory,
    topics_by_id: &HashMap<Uuid, MemoryTopic>,
) -> bool {
    super::topic_identity::same_topic(candidate, target, topics_by_id)
}

fn similar_existing_prompt_memories(
    candidate: &PromptMemoryCandidate,
    existing_prompt_memories: &[PromptMemory],
    topics_by_id: &HashMap<Uuid, MemoryTopic>,
    limit: usize,
) -> Vec<PromptMemory> {
    let candidate_text = candidate_search_text(candidate);
    let mut scored = existing_prompt_memories
        .iter()
        .filter(|prompt_memory| {
            prompt_memory.status == "active" && prompt_memory.invalid_at.is_none()
        })
        .map(|prompt_memory| {
            let same_topic = is_same_topic_for_version(candidate, prompt_memory, topics_by_id);
            let scope_score: f32 = if prompt_memory.scope_key == candidate.scope_key {
                1.0
            } else if same_topic {
                0.85
            } else {
                0.0
            };
            let title_score = super::text_similarity(&candidate.title, &prompt_memory.title);
            let body_score = super::text_similarity(
                &candidate_text,
                &super::prompt_memory_search_text(prompt_memory),
            );
            let score = scope_score.max((title_score * 0.35) + (body_score * 0.65));
            (score, prompt_memory)
        })
        .filter(|(score, _)| *score > 0.05)
        .collect::<Vec<_>>();

    scored.sort_by(|left, right| {
        right
            .0
            .total_cmp(&left.0)
            .then_with(|| right.1.created_at.cmp(&left.1.created_at))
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

fn unique_existing_run_ids(values: Vec<Uuid>, prompt_runs: &[PromptRun]) -> Vec<Uuid> {
    let existing = prompt_runs.iter().map(|run| run.id).collect::<HashSet<_>>();
    let mut seen = HashSet::new();
    values
        .into_iter()
        .filter(|value| existing.contains(value) && seen.insert(*value))
        .collect()
}

fn run_ids_for_card_ids(card_ids: Vec<usize>, prompt_runs: &[PromptRun]) -> Vec<Uuid> {
    let mut seen = HashSet::new();
    card_ids
        .into_iter()
        .filter_map(|card_id| card_id.checked_sub(1))
        .filter_map(|index| prompt_runs.get(index))
        .map(|run| run.id)
        .filter(|run_id| seen.insert(*run_id))
        .collect()
}

fn unique_existing_tag_ids(values: Vec<Uuid>, prompt_run_tags: &[PromptRunTag]) -> Vec<Uuid> {
    let existing = prompt_run_tags
        .iter()
        .map(|tag| tag.id)
        .collect::<HashSet<_>>();
    let mut seen = HashSet::new();
    values
        .into_iter()
        .filter(|value| existing.contains(value) && seen.insert(*value))
        .collect()
}

fn run_ids_for_tag_ids(
    tag_ids: &[Uuid],
    prompt_run_tags: &[PromptRunTag],
    prompt_runs: &[PromptRun],
) -> Vec<Uuid> {
    let source_tag_ids = tag_ids.iter().copied().collect::<HashSet<_>>();
    let existing_run_ids = prompt_runs.iter().map(|run| run.id).collect::<HashSet<_>>();
    unique_uuids(
        prompt_run_tags
            .iter()
            .filter(|tag| source_tag_ids.contains(&tag.id))
            .filter(|tag| existing_run_ids.contains(&tag.prompt_run_id))
            .map(|tag| tag.prompt_run_id)
            .collect(),
    )
}

fn unique_uuids(values: Vec<Uuid>) -> Vec<Uuid> {
    let mut seen = HashSet::new();
    values
        .into_iter()
        .filter(|value| seen.insert(*value))
        .collect()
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
    response: serde_json::Value,
) -> Result<PromptMemoryPoolExtraction> {
    let parsed = parse_prompt_memory_pool_response(&response.to_string())?;
    build_pool_extraction_from_llm_response(runs, tags, parsed, "test", "model", 3, 8)
}

#[cfg(test)]
mod tests {
    mod topic_boundaries;
    use super::*;

    #[test]
    fn build_pool_user_prompt_includes_digest_cards_tags_and_existing_topics() {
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
            Some("完整回复正文不应该默认进入 prompt_memory 提取输入"),
            Some("一句话摘要来自 prompt_runs。"),
            json!({}),
        );
        let topic = MemoryTopic {
            id: deterministic_memory_topic_id("shrimp-memory-rs", "memory-extraction-policy"),
            project: "shrimp-memory-rs".to_string(),
            topic_key: "memory-extraction-policy".to_string(),
            title: "Memory 提取策略".to_string(),
            description: Some("自动提取频率、候选池与去重规则".to_string()),
            status: "active".to_string(),
            metadata: json!({}),
            created_at: Utc::now(),
        };

        let prompt = build_pool_user_prompt(&[run], &[tag], &[topic], 1, 3);

        assert!(prompt.contains("digest_cards"));
        assert!(prompt.contains("existing_topics"));
        assert!(prompt.contains("memory-extraction-policy"));
        assert!(prompt.contains("card_id"));
        assert!(prompt.contains("一句话摘要来自 prompt_runs"));
        assert!(prompt.contains("topic=记忆绑定"));
        assert!(prompt.contains("本地已改为 10 分钟"));
        assert!(prompt.contains("selected_card_ids_required"));
        assert!(!prompt.contains("多条 tag 指向 prompt_memory 绑定流程"));
        assert!(!prompt.contains("通过标签摘要沉淀长期记忆"));
        assert!(!prompt.contains("完整回复正文不应该默认进入"));
    }

    #[test]
    fn build_dedup_user_prompt_includes_existing_memories_and_new_topic_decision() {
        let memory_id = Uuid::new_v4();
        let candidate = PromptMemoryCandidate {
            id: Uuid::new_v4(),
            topic_key: Some("memory-extraction-policy".to_string()),
            topic_title: Some("Memory 提取策略".to_string()),
            topic_description: None,
            scope_key: "project/shrimp-memory-rs/memory/modeling".to_string(),
            project: Some("shrimp-memory-rs".to_string()),
            title: "提取频率改为 10 分钟".to_string(),
            prompt: "代码层面已将提取间隔从 30 分钟改为 10 分钟，本地单测通过。".to_string(),
            rationale: Some("多条 run 支持。".to_string()),
            remark: None,
            environment: Some("local".to_string()),
            fact_time: Some(Utc::now()),
            verification_status: "verified_local".to_string(),
            source_prompt_run_ids: vec![Uuid::new_v4()],
            source_prompt_run_tag_ids: vec![Uuid::new_v4()],
            confidence: Some(0.9),
            metadata: json!({}),
            created_at: Utc::now(),
        };
        let existing_memory = build_test_memory(
            memory_id,
            "提取频率为 30 分钟",
            "线上当前提取间隔为 30 分钟。",
        );

        let prompt = build_dedup_user_prompt(&candidate, &[existing_memory], &HashMap::new());

        assert!(prompt.contains("candidate_prompt_memory"));
        assert!(prompt.contains("similar_existing_prompt_memories"));
        assert!(prompt.contains(&memory_id.to_string()));
        assert!(prompt.contains("new_version"));
        assert!(prompt.contains("parallel"));
        let request: serde_json::Value = serde_json::from_str(&prompt).unwrap();
        assert!(request["allowed_decisions"]
            .as_array()
            .unwrap()
            .contains(&json!("new_topic")));
        assert!(request["decision_rules"]["new_topic"].is_string());
        assert!(prompt.contains("conflict"));
        assert!(prompt.contains("verification_status"));
        assert!(prompt.contains("线上当前提取间隔为 30 分钟"));
    }

    #[test]
    fn prompt_memory_extract_request_uses_supplied_max_tokens() {
        let config = LlmDigestConfig {
            provider: LlmProvider::Aiping,
            api_key: "test-key".to_string(),
            base_url: "https://aiping.cn/api".to_string(),
            model: "DeepSeek-V4-Flash".to_string(),
            max_tokens: 16_384,
            temperature: 0.1,
            timeout_seconds: 30,
            log_mode: PromptRunLogMode::Compact,
            request_limits: Default::default(),
        };
        let run = build_test_run(
            Uuid::new_v4(),
            "原始请求",
            None,
            Some("用摘要卡片自动提取长期记忆。"),
            json!({}),
        );

        let user_prompt = build_pool_user_prompt(&[run], &[], &[], 1, 3);
        let request = ChatCompletionRequest::with_max_tokens(
            &config,
            vec![
                ChatMessage::system("system prompt"),
                ChatMessage::user(user_prompt),
            ],
            8_192,
        );

        assert_eq!(request.max_tokens(), 8_192);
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

        let prompt = build_pool_user_prompt(&[run], &[tag], &[], 1, 3);

        assert!(!prompt.contains("tag metadata 里的一句话摘要"));
        assert!(!prompt.contains("[missing captured user request]"));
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

        let prompt = build_pool_user_prompt(&[run], &[], &[], 1, 3);

        assert!(prompt.contains("metadata digest 摘要优先"));
        assert!(!prompt.contains("列级 response_summary 不应优先"));
    }

    #[test]
    fn parses_prompt_memory_pool_response_with_topic_and_qualifiers() {
        let run_id = Uuid::new_v4();
        let tag_id = Uuid::new_v4();
        let content = format!(
            r#"{{
              "topic_key": "LLM Backend",
              "topic_title": "LLM 后端配置",
              "title": "切换到 Vertex AI DeepSeek",
              "prompt": "LLM 摘要与记忆提取后端已切到 Vertex AI DeepSeek，本地验证通过。",
              "rationale": "基于卡片 1、3 的观察，多条 run 支持，具有极高的复用价值。",
              "environment": "local",
              "verification_status": "verified_local",
              "fact_time": "2026-11-17T02:00:09Z",
              "confidence": 0.88,
              "selected_card_ids": [1, "3"],
              "source_prompt_run_ids": ["{run_id}"],
              "source_prompt_run_tag_ids": ["{tag_id}"]
            }}"#
        );

        let parsed = parse_prompt_memory_pool_response(&content).expect("parse pool response");

        assert_eq!(parsed.topic_key.as_deref(), Some("llm-backend"));
        assert_eq!(parsed.topic_title.as_deref(), Some("LLM 后端配置"));
        assert_eq!(parsed.environment.as_deref(), Some("local"));
        assert_eq!(
            parsed.verification_status.as_deref(),
            Some("verified_local")
        );
        assert_eq!(parsed.title.as_deref(), Some("切换到 Vertex AI DeepSeek"));
        assert_eq!(
            parsed.rationale.as_deref(),
            Some("基于的观察，多条 run 支持。")
        );
        assert_eq!(parsed.selected_card_ids, Some(vec![1, 3]));
        assert_eq!(parsed.source_prompt_run_ids, Some(vec![run_id]));
        assert_eq!(parsed.source_prompt_run_tag_ids, Some(vec![tag_id]));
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
    fn parses_prompt_memory_dedup_four_rules() {
        let memory_id = Uuid::new_v4();
        let merge_content = format!(
            r#"{{
              "decision": "merge",
              "merge_prompt_memory_id": "{memory_id}",
              "merge_reason": "Card 2 已被已有记忆覆盖这个主题，具有长期复用价值。",
              "confidence": 0.91
            }}"#
        );
        let parsed_merge =
            parse_prompt_memory_dedup_response(&merge_content).expect("parse merge");
        assert_eq!(parsed_merge.decision.as_deref(), Some("merge"));
        assert_eq!(parsed_merge.target_prompt_memory_id, Some(memory_id));
        assert_eq!(
            parsed_merge.merge_reason.as_deref(),
            Some("已被已有记忆覆盖这个主题。")
        );

        let version_content = format!(
            r#"{{
              "decision": "new_version",
              "target_prompt_memory_id": "{memory_id}",
              "reason": "提取间隔从 30 分钟调整为 10 分钟",
              "confidence": 0.95
            }}"#
        );
        let parsed_version =
            parse_prompt_memory_dedup_response(&version_content).expect("parse new_version");
        assert_eq!(parsed_version.decision.as_deref(), Some("new_version"));
        assert_eq!(parsed_version.target_prompt_memory_id, Some(memory_id));

        let conflict_content = format!(
            r#"{{
              "decision": "conflict",
              "target_prompt_memory_id": "{memory_id}",
              "reason": "两条证据对线上是否已切换存在矛盾",
              "confidence": 0.72
            }}"#
        );
        let parsed_conflict =
            parse_prompt_memory_dedup_response(&conflict_content).expect("parse conflict");
        assert_eq!(parsed_conflict.decision.as_deref(), Some("conflict"));
        assert_eq!(parsed_conflict.target_prompt_memory_id, Some(memory_id));
    }

    #[test]
    fn normalizes_scope_key_for_prompt_memories_storage() {
        let raw_scope_key = format!(
            "项目 / shrimp-memory-rs / {} / 自动归纳",
            "very-long-segment-".repeat(12)
        );

        let normalized = normalize_scope_key(&raw_scope_key);

        assert!(!normalized.is_empty());
        assert!(normalized.len() <= 128);
        assert!(normalized
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '-' | '_' | '.' | ':')));
    }

    #[test]
    fn default_scope_key_is_storage_safe() {
        let scope_key = default_scope_key("Shrimp Memory RS / 中文项目");

        assert_eq!(scope_key, "project/shrimp-memory-rs/memory/auto");
        assert!(scope_key.len() <= 128);
    }

    #[test]
    fn builds_pool_candidate_from_selected_source_ids() {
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
                topic_key: Some("memory-worker".to_string()),
                topic_title: Some("记忆 Worker".to_string()),
                topic_description: None,
                title: Some("Worker 自动归纳".to_string()),
                prompt: Some("自动归纳只绑定选中的证据。".to_string()),
                rationale: Some("选中的 run/tag 同主题。".to_string()),
                remark: None,
                environment: Some("general".to_string()),
                verification_status: Some("verified_local".to_string()),
                fact_time: None,
                scope_key: Some("project/shrimp-memory-rs/memory/worker".to_string()),
                confidence: Some(0.9),
                selected_card_ids: None,
                source_prompt_run_ids: Some(vec![selected_run_id]),
                source_prompt_run_tag_ids: Some(vec![selected_tag_id, ignored_tag_id]),
                merge_prompt_memory_id: None,
                merge_reason: None,
                skip_reason: None,
            },
            "aiping",
            "glm-test",
            1,
            3,
        )
        .expect("build candidate");
        let PromptMemoryPoolExtraction::Create(candidate) = result else {
            panic!("expected a candidate from source IDs")
        };

        assert_eq!(candidate.source_prompt_run_ids, vec![selected_run_id]);
        assert_eq!(candidate.source_prompt_run_tag_ids, vec![selected_tag_id]);
        assert_eq!(candidate.topic_key.as_deref(), Some("memory-worker"));
        assert_eq!(candidate.verification_status, "verified_local");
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
            Some("LLM 只输出 tag ID，服务端反推 run ID"),
            json!({}),
        );

        let result = build_pool_extraction_from_llm_response(
            &[selected_run],
            &[selected_tag],
            LlmPromptMemoryPoolResponse {
                topic_key: None,
                topic_title: None,
                topic_description: None,
                title: Some("最小摘要卡片".to_string()),
                prompt: Some("digest_cards 只暴露摘要卡片。".to_string()),
                rationale: Some("card ID 足够绑定来源。".to_string()),
                remark: None,
                environment: None,
                verification_status: None,
                fact_time: None,
                scope_key: Some("project/shrimp-memory-rs/memory/digest-cards".to_string()),
                confidence: Some(0.88),
                selected_card_ids: Some(vec![1]),
                source_prompt_run_ids: None,
                source_prompt_run_tag_ids: None,
                merge_prompt_memory_id: None,
                merge_reason: None,
                skip_reason: None,
            },
            "aiping",
            "glm-test",
            1,
            3,
        )
        .expect("build candidate from tag ids");
        let PromptMemoryPoolExtraction::Create(candidate) = result else {
            panic!("expected a candidate from card IDs")
        };

        assert_eq!(candidate.source_prompt_run_ids, vec![selected_run_id]);
        assert_eq!(candidate.source_prompt_run_tag_ids, vec![selected_tag_id]);
        assert_eq!(candidate.topic_key.as_deref(), Some("memory"));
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
            let ids: Vec<_> = runs[..count].iter().map(|r| r.id).collect();
            let mut cards: Vec<_> = (1..=count).collect();
            cards.extend([1, 0, 17]);
            for response in [
                json!({"selected_card_ids": cards}),
                json!({"source_prompt_run_ids": ids}),
                json!({"source_prompt_run_tag_ids": tags[..count].iter().map(|t| t.id).collect::<Vec<_>>()}),
            ] {
                let result = extract_test_selection(&runs, &tags, response).unwrap();
                let PromptMemoryPoolExtraction::Skip(skip) = result else {
                    panic!("expected skip")
                };
                assert!(skip
                    .reason
                    .unwrap()
                    .contains(&format!("selected {count} runs")));
            }
        }
        assert!(
            extract_test_selection(&runs, &tags, json!({"selected_card_ids": [0,17]})).is_err()
        );
    }

    #[test]
    fn large_same_topic_selections_bind_all_valid_runs_and_tags() {
        let (runs, tags) = tagged_pool(16);
        for count in 9..=16 {
            let mut cards: Vec<_> = (1..=count).collect();
            cards.extend([1, 17]);
            let response = json!({"selected_card_ids": cards, "title":"标题", "prompt":"正文"});
            let result = extract_test_selection(&runs, &tags, response).unwrap();
            let PromptMemoryPoolExtraction::Create(candidate) = result else {
                panic!("expected create")
            };
            assert_eq!(
                candidate.source_prompt_run_ids,
                runs[..count].iter().map(|r| r.id).collect::<Vec<_>>()
            );
            assert_eq!(
                candidate.source_prompt_run_tag_ids,
                tags[..count].iter().map(|t| t.id).collect::<Vec<_>>()
            );
        }
    }

    #[tokio::test]
    async fn persists_new_topic_and_guards_parallel_topic_inheritance() {
        use crate::service::{
            build_prompt_memory_extract_job, tests::RecordingTimelineStore, MemoryService,
        };
        use crate::storage::TimelineWriteStore;
        use std::sync::Arc;

        let (runs, tags) = tagged_pool(3);
        let project = "shrimp-memory-rs";
        let config = PromptMemoryExtractJobConfig::default();
        let refs = runs
            .iter()
            .map(crate::storage::PromptRunPoolRef::from)
            .collect::<Vec<_>>();
        let job = build_prompt_memory_extract_job(project, &refs, &config, Utc::now());
        let candidate_for = |key: Option<&str>, scope: &str, title: &str| {
            let response = json!({"selected_card_ids":[1,2,3], "topic_key":key,
                "scope_key":format!("project/{project}/{scope}"), "topic_title":title,
                "title":title, "prompt":"知识点正文"});
            let result = extract_test_selection(&runs, &tags, response).unwrap();
            let PromptMemoryPoolExtraction::Create(candidate) = result else {
                panic!("expected create")
            };
            candidate
        };
        for (decision, key, inherits) in [
            ("new_topic", Some("New Module"), false),
            ("parallel", Some("New Module"), false),
            ("parallel", None, false),
            ("parallel", Some("Old Module"), true),
            ("parallel", Some("general"), false),
            ("parallel", Some("纯中文话题"), false),
        ] {
            let scope = if key.is_none() {
                "new-module/feature"
            } else {
                "shared/feature"
            };
            let expected_key = if inherits {
                "old-module"
            } else if key.is_some_and(|key| normalize_topic_key(key) == "general") {
                "general"
            } else {
                "new-module"
            };
            let relation = if inherits { "parallel" } else { "initial" };
            let store = Arc::new(RecordingTimelineStore::default());
            let service = MemoryService::new(store.clone());
            let old = candidate_for(Some("old-module"), "old-module/first", "已有模块");
            let old_id = old.id;
            service
                .apply_prompt_memory_pool_extraction(
                    "test",
                    project,
                    &job,
                    &[],
                    PromptMemoryPoolExtraction::Create(old),
                )
                .await
                .unwrap();
            let existing = store
                .find_active_prompt_memories_by_project(project, 10)
                .await
                .unwrap();

            let mut candidate = candidate_for(key, scope, "候选模块");
            if key.is_none() {
                candidate.topic_key = None; // Legacy candidate with only a scope key.
            }
            let id = candidate.id;
            let response = json!({"decision": decision, "target_prompt_memory_id": old_id});
            let parsed = parse_prompt_memory_dedup_response(&response.to_string()).unwrap();
            let extraction = build_pool_extraction_from_dedup_response(
                candidate,
                &existing,
                &service.extraction_topics_by_id(project).await.unwrap(),
                parsed,
            )
            .unwrap()
            .unwrap();
            service
                .apply_prompt_memory_pool_extraction("test", project, &job, &existing, extraction)
                .await
                .unwrap();

            let memories = store
                .find_active_prompt_memories_by_project(project, 10)
                .await
                .unwrap();
            let saved = memories.iter().find(|m| m.id == id).unwrap();
            assert_eq!(
                saved.topic_id,
                Some(deterministic_memory_topic_id(project, expected_key))
            );
            assert_eq!(saved.knowledge_series_id, Some(id));
            assert_eq!(saved.version_no, 1);
            assert_eq!(saved.previous_version_id, None);
            assert_eq!(saved.relation_type, relation);
            assert_eq!(saved.related_memory_id, inherits.then_some(old_id));
            let topics = store
                .find_memory_topics_by_project(project, 10)
                .await
                .unwrap();
            assert_eq!(topics.len(), if inherits { 1 } else { 2 });
            let topic = topics
                .iter()
                .find(|t| Some(t.id) == saved.topic_id)
                .unwrap();
            assert_eq!(
                topic.title,
                if inherits {
                    "已有模块"
                } else {
                    "候选模块"
                }
            );
        }
    }

    #[tokio::test]
    async fn natural_versions_keep_the_series_and_reject_targets_outside_similar_memories() {
        use crate::service::{
            build_prompt_memory_extract_job, tests::RecordingTimelineStore, MemoryService,
        };
        use crate::storage::{PromptRunPoolRef, TimelineWriteStore};
        use std::sync::Arc;

        let store = Arc::new(RecordingTimelineStore::default());
        let service = MemoryService::new(store.clone());
        let project = "shrimp-memory-rs";
        let mut ids = Vec::new();
        let facts = [
            "采用话题与知识点两层模型。",
            "补充知识点版本链和来源追溯。",
            "完善跨项目召回与版本上下文。",
        ];
        for (index, fact) in facts.iter().enumerate() {
            let (runs, tags) = tagged_pool(3);
            let refs = runs.iter().map(PromptRunPoolRef::from).collect::<Vec<_>>();
            let job =
                build_prompt_memory_extract_job(project, &refs, &Default::default(), Utc::now());
            let extraction = extract_test_selection(&runs, &tags, json!({
                "selected_card_ids":[1,2,3], "topic_key":"memory-model", "topic_title":"记忆模型",
                "title":fact, "prompt":fact, "environment":"unknown"
            })).unwrap();
            let PromptMemoryPoolExtraction::Create(candidate) = extraction else {
                panic!("candidate expected")
            };
            ids.push(candidate.id);
            let existing = store
                .find_active_prompt_memories_by_project(project, 300)
                .await
                .unwrap();
            let extraction = if index == 0 {
                PromptMemoryPoolExtraction::Create(candidate)
            } else {
                for target in [None, Some(Uuid::new_v4())] {
                    let response = parse_prompt_memory_dedup_response(
                        &json!({"decision":"new_version", "target_prompt_memory_id":target})
                            .to_string(),
                    )
                    .unwrap();
                    assert!(build_pool_extraction_from_dedup_response(
                        candidate.clone(),
                        &existing,
                        &service.extraction_topics_by_id(project).await.unwrap(),
                        response
                    )
                    .is_err());
                }
                // A plain model decision can evolve the topic without evidence fields
                // or a known deployment environment, while preserving the target allowlist.
                let response = parse_prompt_memory_dedup_response(
                    &json!({
                        "decision":"new_version", "target_prompt_memory_id":ids[index - 1],
                        "reason":"同话题模型演进并补充关键细节", "confidence":0.95
                    })
                    .to_string(),
                )
                .unwrap();
                let extraction = build_pool_extraction_from_dedup_response(
                    candidate,
                    &existing,
                    &service.extraction_topics_by_id(project).await.unwrap(),
                    response,
                )
                .unwrap()
                .unwrap();
                assert!(matches!(
                    extraction,
                    PromptMemoryPoolExtraction::CreateVersion(_)
                ));
                extraction
            };
            service
                .apply_prompt_memory_pool_extraction("test", project, &job, &existing, extraction)
                .await
                .unwrap();
        }
        let memories = store
            .find_active_prompt_memories_by_project(project, 300)
            .await
            .unwrap();
        assert_eq!(memories.len(), 3);
        for (index, id) in ids.iter().enumerate() {
            let memory = memories.iter().find(|m| m.id == *id).unwrap();
            assert_eq!(memory.version_no, index as u32 + 1);
            assert_eq!(memory.knowledge_series_id, Some(ids[0]));
            assert_eq!(
                memory.previous_version_id,
                index.checked_sub(1).map(|i| ids[i])
            );
            assert_eq!(memory.prompt, facts[index]);
        }
    }

    #[test]
    fn builds_extractions_from_governance_decisions() {
        let existing_memory_id = Uuid::new_v4();
        let selected_run_id = Uuid::new_v4();
        let selected_tag_id = Uuid::new_v4();
        let mut existing_memory = build_test_memory(
            existing_memory_id,
            "提取频率为 30 分钟",
            "线上当前提取间隔为 30 分钟。",
        );
        existing_memory.topic_id = Some(deterministic_memory_topic_id(
            "shrimp-memory-rs",
            "memory-extraction-policy",
        ));
        existing_memory.scope_key =
            "project/shrimp-memory-rs/memory-extraction-policy/interval".to_string();
        let make_candidate = || PromptMemoryCandidate {
            id: Uuid::new_v4(),
            topic_key: Some("memory-extraction-policy".to_string()),
            topic_title: Some("Memory 提取策略".to_string()),
            topic_description: None,
            scope_key: "project/shrimp-memory-rs/memory-extraction-policy/interval".to_string(),
            project: Some("shrimp-memory-rs".to_string()),
            title: "提取频率改为 10 分钟".to_string(),
            prompt: "代码层面改为 10 分钟，本地单测通过，尚未部署。".to_string(),
            rationale: None,
            remark: None,
            environment: Some("local".to_string()),
            fact_time: Some(Utc::now()),
            verification_status: "verified_local".to_string(),
            source_prompt_run_ids: vec![selected_run_id],
            source_prompt_run_tag_ids: vec![selected_tag_id],
            confidence: Some(0.9),
            metadata: json!({}),
            created_at: Utc::now(),
        };

        // 1. merge
        let merged = build_pool_extraction_from_dedup_response(
            make_candidate(),
            std::slice::from_ref(&existing_memory),
            &test_topics(&["memory-extraction-policy"]),
            LlmPromptMemoryDedupResponse {
                decision: Some("merge".to_string()),
                target_prompt_memory_id: Some(existing_memory_id),
                merge_prompt_memory_id: None,
                reason: Some("同一事实重复确认".to_string()),
                merge_reason: None,
                reject_reason: None,
                skip_reason: None,
                confidence: Some(0.91),
            },
        )
        .expect("build merge");
        assert!(matches!(
            merged,
            Some(PromptMemoryPoolExtraction::MergeIntoExisting(_))
        ));

        // 2. new_version
        let versioned = build_pool_extraction_from_dedup_response(
            make_candidate(),
            std::slice::from_ref(&existing_memory),
            &test_topics(&["memory-extraction-policy"]),
            LlmPromptMemoryDedupResponse {
                decision: Some("new_version".to_string()),
                target_prompt_memory_id: Some(existing_memory_id),
                merge_prompt_memory_id: None,
                reason: Some("30m -> 10m".to_string()),
                merge_reason: None,
                reject_reason: None,
                skip_reason: None,
                confidence: Some(0.95),
            },
        )
        .expect("build version");
        assert!(matches!(
            versioned,
            Some(PromptMemoryPoolExtraction::CreateVersion(ref v)) if v.target_prompt_memory_id == existing_memory_id
        ));

        // 3. parallel
        let parallel = build_pool_extraction_from_dedup_response(
            make_candidate(),
            std::slice::from_ref(&existing_memory),
            &test_topics(&["memory-extraction-policy"]),
            LlmPromptMemoryDedupResponse {
                decision: Some("parallel".to_string()),
                target_prompt_memory_id: Some(existing_memory_id),
                merge_prompt_memory_id: None,
                reason: Some("本地与线上并列成立".to_string()),
                merge_reason: None,
                reject_reason: None,
                skip_reason: None,
                confidence: Some(0.89),
            },
        )
        .expect("build parallel");
        assert!(matches!(
            parallel,
            Some(PromptMemoryPoolExtraction::CreateParallel(_))
        ));

        for alias in [
            "new_topic",
            "independent",
            "different_topic",
            "create",
            "create_new",
        ] {
            let response =
                parse_prompt_memory_dedup_response(&json!({"decision": alias}).to_string())
                    .unwrap();
            assert_eq!(response.decision.as_deref(), Some("new_topic"));
            let created = build_pool_extraction_from_dedup_response(
                make_candidate(),
                std::slice::from_ref(&existing_memory),
                &test_topics(&["memory-extraction-policy"]),
                response,
            )
            .unwrap();
            assert!(matches!(
                created,
                Some(PromptMemoryPoolExtraction::Create(_))
            ));
        }

        // 4. conflict
        let conflict = build_pool_extraction_from_dedup_response(
            make_candidate(),
            std::slice::from_ref(&existing_memory),
            &test_topics(&["memory-extraction-policy"]),
            LlmPromptMemoryDedupResponse {
                decision: Some("conflict".to_string()),
                target_prompt_memory_id: Some(existing_memory_id),
                merge_prompt_memory_id: None,
                reason: Some("线上状态存在矛盾".to_string()),
                merge_reason: None,
                reject_reason: None,
                skip_reason: None,
                confidence: Some(0.75),
            },
        )
        .expect("build conflict");
        assert!(matches!(
            conflict,
            Some(PromptMemoryPoolExtraction::CreateConflict(ref c)) if c.target_prompt_memory_id == existing_memory_id
        ));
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
            project: Some("shrimp-memory-rs".to_string()),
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
            project: Some("shrimp-memory-rs".to_string()),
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

    fn test_topics(keys: &[&str]) -> HashMap<Uuid, MemoryTopic> {
        keys.iter()
            .map(|key| {
                let topic = MemoryTopic {
                    id: deterministic_memory_topic_id("shrimp-memory-rs", key),
                    project: "shrimp-memory-rs".into(),
                    topic_key: (*key).into(),
                    title: (*key).into(),
                    description: None,
                    status: "active".into(),
                    metadata: json!({}),
                    created_at: Utc::now(),
                };
                (topic.id, topic)
            })
            .collect()
    }

    fn build_test_memory(id: Uuid, title: &str, prompt: &str) -> PromptMemory {
        PromptMemory {
            id,
            topic_id: None,
            knowledge_series_id: Some(id),
            version_no: 1,
            previous_version_id: None,
            relation_type: "initial".to_string(),
            related_memory_id: None,
            environment: Some("production".to_string()),
            fact_time: Some(Utc::now()),
            verification_status: "verified_production".to_string(),
            scope_key: "project/shrimp-memory-rs/memory/test".to_string(),
            project: Some("shrimp-memory-rs".to_string()),
            title: title.to_string(),
            prompt: prompt.to_string(),
            rationale: None,
            remark: None,
            status: "active".to_string(),
            invalid_at: None,
            superseded_by: None,
            metadata: json!({}),
            created_at: Utc::now(),
        }
    }

    #[test]
    fn new_version_requires_same_topic_and_splits_distinct_topics() {
        let target_id = Uuid::new_v4();
        let mut target = build_test_memory(target_id, "LLM 后端 v1", "当前使用 NVIDIA 后端。");
        target.topic_id = Some(deterministic_memory_topic_id(
            "shrimp-memory-rs",
            "llm-backend",
        ));

        let make_candidate = |topic_key: &str| PromptMemoryCandidate {
            id: Uuid::new_v4(),
            topic_key: Some(topic_key.to_string()),
            topic_title: Some(topic_key.to_string()),
            topic_description: None,
            scope_key: format!("project/shrimp-memory-rs/{topic_key}/v2"),
            project: Some("shrimp-memory-rs".to_string()),
            title: "新进展".to_string(),
            prompt: "更新后的结论。".to_string(),
            rationale: None,
            remark: None,
            environment: Some("unknown".to_string()),
            fact_time: Some(Utc::now()),
            verification_status: "implemented_local".to_string(),
            source_prompt_run_ids: vec![Uuid::new_v4()],
            source_prompt_run_tag_ids: vec![Uuid::new_v4()],
            confidence: Some(0.9),
            metadata: json!({}),
            created_at: Utc::now(),
        };
        let decision = || LlmPromptMemoryDedupResponse {
            decision: Some("new_version".to_string()),
            target_prompt_memory_id: Some(target_id),
            merge_prompt_memory_id: None,
            reason: Some("版本演进".to_string()),
            merge_reason: None,
            reject_reason: None,
            skip_reason: None,
            confidence: Some(0.9),
        };

        // 1. 同话题允许自然演进为新版本（不受 environment=unknown 阻拦）
        let same = build_pool_extraction_from_dedup_response(
            make_candidate("llm-backend"),
            std::slice::from_ref(&target),
            &test_topics(&["llm-backend"]),
            decision(),
        )
        .unwrap()
        .unwrap();
        assert!(matches!(
            same,
            PromptMemoryPoolExtraction::CreateVersion(v) if v.target_prompt_memory_id == target_id
        ));

        // 2. 不同显式话题不允许挂到旧话题下演进，转为独立新话题
        let diff = build_pool_extraction_from_dedup_response(
            make_candidate("sql-schema"),
            std::slice::from_ref(&target),
            &test_topics(&["llm-backend"]),
            decision(),
        )
        .unwrap()
        .unwrap();
        assert!(matches!(
            diff,
            PromptMemoryPoolExtraction::Create(c) if c.normalized_topic_key() == "sql-schema"
        ));
    }
}
