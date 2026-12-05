mod extraction_sweep;
mod governance;
mod llm_client;
mod prompt_memory_extraction;
mod prompt_run_tagging;
mod topic_identity;
mod worker_timeout;

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use bigdecimal::{BigDecimal, RoundingMode};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde_json::json;
use tokio::time::MissedTickBehavior;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use worker_timeout::{
    llm_job_timeout, with_worker_timeout, DB_OPERATION_TIMEOUT, EXTRACT_CLAIM_TIMEOUT,
    PROJECT_SCAN_TIMEOUT,
};

use crate::{
    config::{
        PromptMemoryExtractJobConfig, PromptMemoryLifecycleJobConfig, PromptRunDigestConfig,
        PromptRunDigestJobConfig,
    },
    domain::{
        deterministic_memory_topic_id, deterministic_prompt_memory_source_id,
        normalize_environment, normalize_relation_type, normalize_source_relation_role,
        normalize_verification_status, MemoryTopic, PromptMemory, PromptMemoryCandidate,
        PromptMemoryExtractJob, PromptMemorySource, PromptRun, PromptRunDigestJob, PromptRunTag,
    },
    logging::service as service_log,
    storage::{PromptRunInsertOutcome, PromptRunPoolRef, TimelineWriteStore},
};

use prompt_memory_extraction::PromptMemoryPoolExtractor;
pub(crate) use prompt_memory_extraction::{
    evaluate_prompt_memory_lifecycle, PromptMemoryLifecycleDecision, PromptMemoryMergeCandidate,
    PromptMemoryPoolExtraction,
};
#[cfg(test)]
use prompt_memory_extraction::{
    PromptMemoryConflictCandidate, PromptMemoryParallelCandidate, PromptMemoryVersionCandidate,
};
pub(crate) use prompt_run_tagging::{
    build_prompt_run_digest_generator, deterministic_prompt_run_tag_id, normalize_tag_source,
    normalize_tag_status, normalize_tag_token, PromptRunDigestGenerator,
};
#[cfg(test)]
use prompt_run_tagging::{PromptRunDigest, PromptRunDigestTag};

const PROMPT_MEMORY_EXTRACT_PROMPT_VERSION: &str = "prompt_memory_extract_v4";
const PROMPT_MEMORY_EXTRACT_JOB_LEASE_SECONDS: i64 = 900;
const FULL_SWEEP_MAX_CONSECUTIVE_FAILURES: u32 = 5;

enum ExtractPoolOutcome {
    Succeeded(Vec<Uuid>),
    Skipped,
}

#[derive(Clone)]
pub struct MemoryService {
    timeline_store: Arc<dyn TimelineWriteStore>,
    prompt_run_digest_generator: Arc<dyn PromptRunDigestGenerator>,
    prompt_run_digest_enabled: bool,
}

/// 创建正式提示记忆后，对来源 run/tag 的回填绑定结果。
#[derive(Clone, Debug, Default)]
pub(crate) struct PromptMemorySourceBindingResult {
    pub bind_sources: bool,
    pub source_prompt_run_count: usize,
    pub source_prompt_run_tag_count: usize,
}

impl MemoryService {
    pub fn new(timeline_store: Arc<dyn TimelineWriteStore>) -> Self {
        Self::with_digest_generator_configured(
            timeline_store,
            build_prompt_run_digest_generator(&crate::config::PromptRunDigestConfig::Disabled)
                .expect("disabled digest generator"),
            false,
        )
    }

    pub fn with_digest_generator(
        timeline_store: Arc<dyn TimelineWriteStore>,
        prompt_run_digest_generator: Arc<dyn PromptRunDigestGenerator>,
    ) -> Self {
        Self::with_digest_generator_configured(timeline_store, prompt_run_digest_generator, true)
    }

    pub fn with_digest_generator_configured(
        timeline_store: Arc<dyn TimelineWriteStore>,
        prompt_run_digest_generator: Arc<dyn PromptRunDigestGenerator>,
        prompt_run_digest_enabled: bool,
    ) -> Self {
        Self {
            timeline_store,
            prompt_run_digest_generator,
            prompt_run_digest_enabled,
        }
    }

    pub async fn bootstrap(&self) -> Result<()> {
        service_log::bootstrap_started();
        self.timeline_store.bootstrap().await?;
        service_log::bootstrap_completed();
        Ok(())
    }

    pub async fn save_prompt_memory(
        &self,
        mut prompt_memory: PromptMemory,
    ) -> Result<PromptMemory> {
        service_log::prompt_memory_save_started(prompt_memory.id, &prompt_memory.scope_key);
        validate_prompt_memory(&prompt_memory)?;
        prompt_memory.topic_id = self
            .timeline_store
            .insert_prompt_memory(&prompt_memory)
            .await?;
        service_log::prompt_memory_save_completed(prompt_memory.id);
        Ok(prompt_memory)
    }

    pub async fn save_prompt_memory_record_only(
        &self,
        prompt_memory: PromptMemory,
    ) -> Result<PromptMemory> {
        self.save_prompt_memory(prompt_memory).await
    }

    pub async fn save_prompt_memory_with_source_bindings(
        &self,
        prompt_memory: PromptMemory,
        source_prompt_run_ids: Vec<Uuid>,
        source_prompt_run_tag_ids: Vec<Uuid>,
        bind_sources: bool,
    ) -> Result<(PromptMemory, PromptMemorySourceBindingResult)> {
        let prompt_memory = self.save_prompt_memory_record_only(prompt_memory).await?;

        if !bind_sources {
            debug!(
                prompt_memory_id = %prompt_memory.id,
                "prompt memory source binding skipped by request"
            );
            return Ok((
                prompt_memory,
                PromptMemorySourceBindingResult {
                    bind_sources,
                    ..Default::default()
                },
            ));
        }

        let binding_result = self
            .bind_sources_to_prompt_memory(
                prompt_memory.id,
                prompt_memory.project.as_deref(),
                "evidence",
                source_prompt_run_ids,
                source_prompt_run_tag_ids,
            )
            .await?;
        Ok((prompt_memory, binding_result))
    }

    async fn bind_sources_to_prompt_memory(
        &self,
        prompt_memory_id: Uuid,
        project: Option<&str>,
        relation_role: &str,
        source_prompt_run_ids: Vec<Uuid>,
        source_prompt_run_tag_ids: Vec<Uuid>,
    ) -> Result<PromptMemorySourceBindingResult> {
        let mut binding_result = PromptMemorySourceBindingResult {
            bind_sources: true,
            ..Default::default()
        };
        let source_prompt_run_ids = unique_uuids(source_prompt_run_ids);
        let source_prompt_run_tag_ids = unique_uuids(source_prompt_run_tag_ids);
        if source_prompt_run_ids.is_empty() && source_prompt_run_tag_ids.is_empty() {
            debug!(
                prompt_memory_id = %prompt_memory_id,
                "prompt memory source binding had no source ids"
            );
            return Ok(binding_result);
        }

        let now = Utc::now();
        let role = normalize_source_relation_role(relation_role);
        if !source_prompt_run_ids.is_empty() {
            let sources = source_prompt_run_ids
                .iter()
                .map(|run_id| PromptMemorySource {
                    id: deterministic_prompt_memory_source_id(prompt_memory_id, *run_id),
                    prompt_memory_id,
                    prompt_run_id: *run_id,
                    project: project.map(str::to_string),
                    relation_role: role.to_string(),
                    created_at: now,
                })
                .collect::<Vec<_>>();
            self.timeline_store
                .upsert_prompt_memory_sources(&sources)
                .await?;
            binding_result.source_prompt_run_count = self
                .timeline_store
                .bind_prompt_runs_to_prompt_memory(prompt_memory_id, &source_prompt_run_ids)
                .await?;
            self.timeline_store
                .mark_prompt_runs_memory_extracted(&source_prompt_run_ids, now)
                .await?;
        }
        if !source_prompt_run_tag_ids.is_empty() {
            binding_result.source_prompt_run_tag_count = self
                .timeline_store
                .bind_prompt_run_tags_to_prompt_memory(prompt_memory_id, &source_prompt_run_tag_ids)
                .await?;
        }

        info!(
            prompt_memory_id = %prompt_memory_id,
            relation_role = role,
            source_prompt_run_count = binding_result.source_prompt_run_count,
            source_prompt_run_tag_count = binding_result.source_prompt_run_tag_count,
            "prompt memory source binding completed"
        );
        Ok(binding_result)
    }

    async fn bind_prompt_memory_merge_sources(
        &self,
        project: &str,
        merge: PromptMemoryMergeCandidate,
    ) -> Result<PromptMemorySourceBindingResult> {
        self.bind_sources_to_prompt_memory(
            merge.prompt_memory_id,
            Some(project),
            "confirmation",
            merge.source_prompt_run_ids,
            merge.source_prompt_run_tag_ids,
        )
        .await
    }

    async fn ensure_topic_for_candidate(
        &self,
        project: &str,
        candidate: &PromptMemoryCandidate,
        inherited_topic_id: Option<Uuid>,
    ) -> Result<Uuid> {
        ensure!(
            candidate.project.as_deref().map(str::trim) == Some(project.trim()),
            "candidate project does not match extraction project"
        );
        if let Some(topic_id) = inherited_topic_id {
            let topics = self.extraction_topics_by_id(project).await?;
            return topic_identity::canonical_topic(project, topic_id, &topics)
                .map(|topic| topic.id)
                .context("inherited topic is missing or has an invalid merge redirect");
        }
        let topic_key = candidate.normalized_topic_key();
        let topic_title = candidate
            .topic_title
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(topic_key.as_str())
            .to_string();
        let topic_id = deterministic_memory_topic_id(project, &topic_key);
        let topic = MemoryTopic {
            id: topic_id,
            project: project.to_string(),
            topic_key: topic_key.clone(),
            title: topic_title,
            description: candidate.topic_description.clone(),
            status: "active".to_string(),
            metadata: json!({"source": "prompt_memory_extract_worker"}),
            created_at: candidate.created_at,
        };
        self.timeline_store.upsert_memory_topic(&topic).await?;
        // A concurrent insert or an imported topic may own this key with another UUID.
        // Read back the winning row and follow any merge completed during the upsert.
        let topics = self.extraction_topics_by_id(project).await?;
        let saved = topic_identity::topic_for_key(project, &topic_key, &topics)
            .and_then(|topic| topic_identity::canonical_topic(project, topic.id, &topics))
            .context("upserted topic is missing or has an invalid merge redirect")?;
        ensure!(
            topic_key != "general" || saved.topic_key == "general",
            "general cannot inherit an explicit merged topic"
        );
        Ok(saved.id)
    }

    async fn extraction_topics_by_id(&self, project: &str) -> Result<HashMap<Uuid, MemoryTopic>> {
        Ok(self
            .timeline_store
            .find_memory_topics_for_extraction(project)
            .await?
            .into_iter()
            .map(|topic| (topic.id, topic))
            .collect())
    }

    pub async fn save_prompt_run(&self, mut prompt_run: PromptRun) -> Result<PromptRun> {
        validate_prompt_run(&prompt_run)?;
        if let Some(seconds) = &mut prompt_run.duration_seconds {
            // Normalize before saving so the write response and later reads
            // expose the same DECIMAL(12,3) value.
            *seconds = seconds.with_scale_round(3, RoundingMode::HalfUp);
        }
        match self.timeline_store.insert_prompt_run(&prompt_run).await? {
            PromptRunInsertOutcome::Inserted => {
                self.enqueue_prompt_run_digest_task(prompt_run.clone(), "save_prompt_run")
                    .await;
                Ok(prompt_run)
            }
            PromptRunInsertOutcome::AlreadyExists(existing) => {
                info!(
                    prompt_run_id = %existing.id,
                    source = %existing.source,
                    session_id = existing.session_id.as_deref(),
                    project = existing.project.as_deref(),
                    "save_prompt_run hit idempotent duplicate id; skipping duplicate digest enqueue"
                );
                Ok(*existing)
            }
        }
    }

    pub async fn save_prompt_run_tag(&self, tag: PromptRunTag) -> Result<PromptRunTag> {
        validate_prompt_run_tag(&tag)?;
        self.timeline_store.upsert_prompt_run_tag(&tag).await?;
        Ok(tag)
    }

    async fn enqueue_prompt_run_digest_task(
        &self,
        prompt_run: PromptRun,
        generated_by: &'static str,
    ) {
        if !self.prompt_run_digest_enabled {
            debug!(
                prompt_run_id = %prompt_run.id,
                generated_by,
                "prompt run digest background task skipped because digest backend is disabled"
            );
            return;
        }

        let service = self.clone();
        let prompt_run_id = prompt_run.id;
        let source = prompt_run.source.clone();
        let session_id = prompt_run.session_id.clone();
        let project = prompt_run.project.clone();
        let job = build_prompt_run_digest_job(&prompt_run, generated_by, 6, Utc::now());
        let has_response_summary = prompt_run
            .response_summary
            .as_deref()
            .map(str::trim)
            .is_some_and(|value| !value.is_empty());

        let job_persisted = match self.timeline_store.upsert_prompt_run_digest_job(&job).await {
            Ok(()) => true,
            Err(error) => {
                error!(
                    %prompt_run_id,
                    prompt_run_digest_job_id = %job.id,
                    generated_by,
                    error = %error,
                    "prompt run digest job upsert failed; falling back to legacy in-memory task"
                );
                false
            }
        };

        info!(
            %prompt_run_id,
            prompt_run_digest_job_id = %job.id,
            generated_by,
            source,
            session_id,
            project,
            has_response_summary,
            "prompt run digest background task enqueued"
        );

        tokio::spawn(async move {
            info!(
                %prompt_run_id,
                prompt_run_digest_job_id = %job.id,
                generated_by,
                "prompt run digest background task started"
            );
            let result = if job_persisted {
                service
                    .process_prompt_run_digest_job(prompt_run, job, generated_by)
                    .await
            } else {
                with_worker_timeout(
                    llm_job_timeout(service.prompt_run_digest_generator.llm_timeout()),
                    &format!("prompt_run_digest immediate task run={prompt_run_id}"),
                    service.generate_and_save_prompt_run_digest(prompt_run, generated_by),
                )
                .await
            };
            if let Err(error) = result {
                error!(
                    %prompt_run_id,
                    generated_by,
                    error = %error,
                    "prompt run digest background task failed"
                );
            } else {
                info!(%prompt_run_id, generated_by, "prompt run digest background task completed");
            }
        });
    }

    pub fn start_prompt_run_digest_job_worker(&self, config: PromptRunDigestJobConfig) {
        if !self.prompt_run_digest_enabled || !config.enabled {
            info!(
                digest_enabled = self.prompt_run_digest_enabled,
                job_enabled = config.enabled,
                "prompt run digest fallback worker disabled"
            );
            return;
        }

        let service = self.clone();
        tokio::spawn(async move {
            service.run_prompt_run_digest_job_worker(config).await;
        });
    }

    pub fn start_prompt_memory_extract_job_worker(
        &self,
        config: PromptMemoryExtractJobConfig,
        prompt_run_digest_config: PromptRunDigestConfig,
    ) {
        if !prompt_run_digest_config.is_enabled() || !config.enabled {
            info!(
                digest_enabled = prompt_run_digest_config.is_enabled(),
                job_enabled = config.enabled,
                "prompt memory extract worker disabled"
            );
            return;
        }

        let service = self.clone();
        tokio::spawn(async move {
            service
                .run_prompt_memory_extract_job_worker(config, prompt_run_digest_config)
                .await;
        });
    }

    pub fn start_prompt_memory_lifecycle_job_worker(
        &self,
        config: PromptMemoryLifecycleJobConfig,
        prompt_run_digest_config: PromptRunDigestConfig,
    ) {
        if !prompt_run_digest_config.is_enabled() || !config.enabled {
            info!(
                digest_enabled = prompt_run_digest_config.is_enabled(),
                job_enabled = config.enabled,
                "prompt memory lifecycle worker disabled"
            );
            return;
        }

        let service = self.clone();
        tokio::spawn(async move {
            service
                .run_prompt_memory_lifecycle_job_worker(config, prompt_run_digest_config)
                .await;
        });
    }

    async fn run_prompt_run_digest_job_worker(&self, config: PromptRunDigestJobConfig) {
        let worker_id = format!("digest-backfill-{}", Uuid::new_v4());
        info!(
            worker_id,
            interval_seconds = config.interval_seconds,
            batch_size = config.batch_size,
            grace_seconds = config.grace_seconds,
            lease_seconds = config.lease_seconds,
            max_attempts = config.max_attempts,
            "prompt run digest fallback worker started"
        );

        let mut interval =
            tokio::time::interval(Duration::from_secs(config.interval_seconds.max(1)));
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            interval.tick().await;
            if let Err(error) = self
                .run_prompt_run_digest_job_sweep(&config, &worker_id)
                .await
            {
                let error_chain = format!("{error:#}");
                error!(
                    worker_id,
                    error = %error_chain,
                    "prompt run digest fallback sweep failed"
                );
            }
        }
    }

    async fn run_prompt_memory_extract_job_worker(
        &self,
        config: PromptMemoryExtractJobConfig,
        prompt_run_digest_config: PromptRunDigestConfig,
    ) {
        let worker_id = format!("memory-extract-{}", Uuid::new_v4());
        let config = normalize_prompt_memory_extract_job_config(config);
        if let Some(llm) = prompt_run_digest_config.llm_config() {
            if config.concurrency > 1 && llm.request_limits.max_concurrency < config.concurrency {
                warn!(
                    worker_id,
                    extract_concurrency = config.concurrency,
                    llm_max_concurrency = llm.request_limits.max_concurrency,
                    "PROMPT_MEMORY_EXTRACT_CONCURRENCY exceeds LLM_MAX_CONCURRENCY; raise LLM_MAX_CONCURRENCY too, otherwise the shared LLM semaphore limits extraction concurrency (1 serializes LLM calls)"
                );
            }
        }
        info!(
            worker_id,
            interval_seconds = config.interval_seconds,
            full_sweep = config.full_sweep,
            concurrency = config.concurrency,
            pool_size = config.pool_size,
            min_selected_runs = config.min_selected_runs,
            max_selected_runs = config.max_selected_runs,
            max_attempts = config.max_attempts,
            skip_ttl_seconds = config.skip_ttl_seconds,
            max_tokens = config.max_tokens,
            "prompt memory extract worker started"
        );

        let mut interval =
            tokio::time::interval(Duration::from_secs(config.interval_seconds.max(1)));
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            interval.tick().await;
            if let Err(error) = self
                .run_prompt_memory_extract_job_sweep(&config, &prompt_run_digest_config, &worker_id)
                .await
            {
                let error_chain = format!("{error:#}");
                error!(
                    worker_id,
                    error = %error_chain,
                    "prompt memory extract sweep failed"
                );
            }
            if config.full_sweep {
                interval.reset();
            }
        }
    }

    async fn run_prompt_memory_lifecycle_job_worker(
        &self,
        config: PromptMemoryLifecycleJobConfig,
        prompt_run_digest_config: PromptRunDigestConfig,
    ) {
        let worker_id = format!("memory-lifecycle-{}", Uuid::new_v4());
        let config = normalize_prompt_memory_lifecycle_job_config(config);
        info!(
            worker_id,
            interval_seconds = config.interval_seconds,
            project_scan_limit = config.project_scan_limit,
            memory_scan_limit = config.memory_scan_limit,
            similar_memory_limit = config.similar_memory_limit,
            max_attempts = config.max_attempts,
            max_tokens = config.max_tokens,
            confidence_threshold = config.confidence_threshold,
            "prompt memory lifecycle worker started"
        );

        let mut interval =
            tokio::time::interval(Duration::from_secs(config.interval_seconds.max(1)));
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            interval.tick().await;
            if let Err(error) = self
                .run_prompt_memory_lifecycle_job_sweep(
                    &config,
                    &prompt_run_digest_config,
                    &worker_id,
                )
                .await
            {
                let error_chain = format!("{error:#}");
                error!(
                    worker_id,
                    error = %error_chain,
                    "prompt memory lifecycle sweep failed"
                );
            }
        }
    }

    async fn run_prompt_memory_extract_job_sweep(
        &self,
        config: &PromptMemoryExtractJobConfig,
        extractor: &dyn PromptMemoryPoolExtractor,
        worker_id: &str,
    ) -> Result<()> {
        let projects = self.pending_extract_projects(config, worker_id).await?;
        let queue = extraction_sweep::ExtractProjectQueue::new(projects);
        let concurrency = config.concurrency.clamp(1, 16).min(queue.len());
        let lanes = (0..concurrency).map(|slot| {
            let queue = &queue;
            async move {
                let worker_id = format!("{worker_id}-slot-{}", slot + 1);
                let mut first_error = None;
                while let Some(project) = queue.next() {
                    match self
                        .run_prompt_memory_extract_project(config, extractor, &worker_id, &project)
                        .await
                    {
                        Ok(processed) => {
                            // An incremental tick budgets one claimed pool per lane.
                            // Empty/cached projects do not consume that budget.
                            if processed && !config.full_sweep {
                                break;
                            }
                        }
                        Err(error) => {
                            error!(worker_id, project, error = %format!("{error:#}"),
                                "prompt memory extract project failed; releasing project slot");
                            first_error.get_or_insert(error);
                            if !config.full_sweep {
                                break;
                            }
                        }
                    }
                }
                first_error.map_or(Ok(()), Err)
            }
        });
        // Await every lane, including after an error. Dropping sibling futures on
        // the first failure would cancel healthy projects and leave leased jobs.
        for result in futures_util::future::join_all(lanes).await {
            result?;
        }
        Ok(())
    }

    /// Returns whether any pool was processed, so cached projects do not starve
    /// later projects in incremental mode. All mutable scan state is project-local.
    async fn run_prompt_memory_extract_project(
        &self,
        config: &PromptMemoryExtractJobConfig,
        extractor: &dyn PromptMemoryPoolExtractor,
        worker_id: &str,
        project: &str,
    ) -> Result<bool> {
        let job_timeout = llm_job_timeout(extractor.llm_timeout());
        let mut sweep = extraction_sweep::ExtractSweep::new(vec![project.to_owned()]);
        let mut succeeded = 0_u64;
        let mut skipped = 0_u64;
        let mut failed = 0_u64;
        let mut consecutive_failures = 0;

        while let Some(job) = self
            .claim_next_extract_pool(config, worker_id, &mut sweep, job_timeout)
            .await?
        {
            let context = format!(
                "prompt_memory_extract process_claimed_prompt_memory_extract_job worker={worker_id} project={} job={}",
                job.project, job.id
            );
            let result = with_worker_timeout(
                job_timeout,
                &context,
                async {
                    // Only the winning claimant reads MEDIUMTEXT/metadata. Keep this
                    // inside the job budget so read failures use bounded failure writeback.
                    let runs = with_worker_timeout(
                        DB_OPERATION_TIMEOUT,
                        &format!("prompt_memory_extract get_prompt_runs_by_ids worker={worker_id} project={} job={}", job.project, job.id),
                        self.timeline_store.get_prompt_runs_by_ids(&job.pool_run_ids),
                    ).await?;
                    ensure!(
                        runs.iter().map(|run| run.id).eq(job.pool_run_ids.iter().copied()),
                        "claimed extract pool has missing or reordered prompt runs; job={}", job.id
                    );
                    self.process_claimed_prompt_memory_extract_job(
                        config, extractor, worker_id, &runs, &job,
                    ).await
                },
            )
            .await;
            match result {
                Ok(outcome) => {
                    consecutive_failures = 0;
                    match outcome {
                        ExtractPoolOutcome::Succeeded(consumed) => {
                            sweep.complete(&job, &consumed, true);
                            succeeded += 1;
                        }
                        ExtractPoolOutcome::Skipped => {
                            sweep.complete(&job, &[], extractor.is_enabled());
                            skipped += 1;
                        }
                    }
                }
                Err(error) => {
                    let error_chain = format!("{error:#}");
                    error!(worker_id, project = %job.project, job_id = %job.id,
                        error = %error_chain, "prompt memory extract pool failed");
                    with_worker_timeout(
                        DB_OPERATION_TIMEOUT,
                        &format!("prompt_memory_extract mark_prompt_memory_extract_job_failed worker={worker_id} project={} job={}", job.project, job.id),
                        self.timeline_store.mark_prompt_memory_extract_job_failed(
                            job.id,
                            &error_chain,
                            next_prompt_memory_extract_retry_at(job.attempt_count),
                        ),
                    )
                    .await
                    .with_context(|| format!("failed to record extract failure; original error: {error_chain}"))?;
                    // A deadline ends only this project's sweep. Other projects
                    // keep running; this one can recover on the next tick.
                    if !config.full_sweep || error.is::<tokio::time::error::Elapsed>() {
                        return Err(error);
                    }
                    failed += 1;
                    consecutive_failures += 1;
                    warn!(
                        worker_id,
                        full_sweep = true,
                        project = %job.project,
                        job_id = %job.id,
                        consecutive_failures,
                        error = %error_chain,
                        "prompt memory extract pool failed"
                    );
                }
            }
            if !config.full_sweep {
                return Ok(true);
            }

            info!(
                worker_id,
                full_sweep = true,
                project = %job.project,
                processed_pools = succeeded + skipped + failed,
                remaining_projects = sweep.remaining_projects(),
                "prompt memory full sweep progress"
            );
            if consecutive_failures >= FULL_SWEEP_MAX_CONSECUTIVE_FAILURES {
                break;
            }
            if consecutive_failures > 0 {
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        }
        if config.full_sweep {
            info!(
                worker_id,
                full_sweep = true,
                project,
                processed_pools = succeeded + skipped + failed,
                succeeded,
                skipped,
                failed,
                remaining_projects = sweep.remaining_projects(),
                converged = consecutive_failures < FULL_SWEEP_MAX_CONSECUTIVE_FAILURES,
                "prompt memory full sweep finished"
            );
        }
        Ok(succeeded + skipped + failed > 0)
    }

    async fn pending_extract_projects(
        &self,
        config: &PromptMemoryExtractJobConfig,
        worker_id: &str,
    ) -> Result<Vec<String>> {
        with_worker_timeout(
            PROJECT_SCAN_TIMEOUT,
            &format!("prompt_memory_extract pending_extract_projects worker={worker_id}"),
            self.pending_extract_projects_inner(config),
        )
        .await
    }

    async fn pending_extract_projects_inner(
        &self,
        config: &PromptMemoryExtractJobConfig,
    ) -> Result<Vec<String>> {
        let limit = if config.full_sweep {
            500
        } else {
            config.pool_size.max(64)
        };
        let mut projects = Vec::new();
        loop {
            let page = self
                .timeline_store
                .find_prompt_run_projects_without_prompt_memory(
                    config.min_selected_runs,
                    config.project_filter.as_deref(),
                    limit,
                    projects.len() as u64,
                )
                .await?;
            let last_page = page.len() < limit as usize;
            projects.extend(page);
            // 已跳过的项目仍有待攒量的 run，后续项目页可能有可认领窗口。
            if last_page {
                return Ok(projects);
            }
        }
    }

    async fn claim_next_extract_pool(
        &self,
        config: &PromptMemoryExtractJobConfig,
        worker_id: &str,
        sweep: &mut extraction_sweep::ExtractSweep,
        job_timeout: Duration,
    ) -> Result<Option<PromptMemoryExtractJob>> {
        with_worker_timeout(
            EXTRACT_CLAIM_TIMEOUT,
            &format!("prompt_memory_extract claim_next_extract_pool worker={worker_id}"),
            self.claim_next_extract_pool_inner(config, worker_id, sweep, job_timeout),
        )
        .await
    }

    async fn claim_next_extract_pool_inner(
        &self,
        config: &PromptMemoryExtractJobConfig,
        worker_id: &str,
        sweep: &mut extraction_sweep::ExtractSweep,
        job_timeout: Duration,
    ) -> Result<Option<PromptMemoryExtractJob>> {
        let now = Utc::now();
        // Do not reclaim a healthy multi-step LLM job while its deadline (and
        // bounded failure writeback) still permits it to run.
        let lease_seconds = PROMPT_MEMORY_EXTRACT_JOB_LEASE_SECONDS.max(
            i64::try_from(job_timeout.saturating_add(DB_OPERATION_TIMEOUT).as_secs())
                .unwrap_or(i64::MAX),
        );
        let stale_before = now - ChronoDuration::seconds(lease_seconds);
        let window_size = config.pool_size.max(config.min_selected_runs as u64) as usize;
        let step = (window_size / 2).max(1);
        loop {
            if sweep
                .current
                .as_ref()
                .is_none_or(|project| project.finished)
            {
                let Some(project) = sweep.projects.next() else {
                    return Ok(None);
                };
                let terminal_fingerprints = with_worker_timeout(
                    DB_OPERATION_TIMEOUT,
                    &format!("prompt_memory_extract find_terminal_prompt_memory_extract_pool_fingerprints_by_project worker={worker_id} project={project}"),
                    self.timeline_store.find_terminal_prompt_memory_extract_pool_fingerprints_by_project(&project),
                ).await?;
                sweep.current = Some(extraction_sweep::ProjectSweep::new(
                    project,
                    terminal_fingerprints,
                ));
            }
            let progress = sweep.current.as_mut().expect("current extraction project");
            let project = progress.project.clone();
            // 多读一条判断是否已覆盖尾部；探测行不参与当前窗口的指纹或模型输入。
            let mut refs = with_worker_timeout(
                    DB_OPERATION_TIMEOUT,
                    &format!("prompt_memory_extract find_oldest_prompt_run_pool_refs_without_prompt_memory_by_project worker={worker_id} project={project}"),
                    self.timeline_store.find_oldest_prompt_run_pool_refs_without_prompt_memory_by_project(
                        &project,
                        progress.after,
                        (window_size + 1) as u64,
                    ),
                )
                .await?;
            let has_more = refs.len() > window_size;
            refs.truncate(window_size);
            if refs.len() < config.min_selected_runs {
                progress.finished = true;
                continue;
            }
            let job = build_prompt_memory_extract_job(&project, &refs, config, now);
            // Advance even when another worker wins the atomic claim. Completion
            // can rewind only the small neighborhood changed by consumed evidence.
            progress.advance(&refs, step, has_more);
            // Permanent outcomes need neither an upsert nor a claim round trip.
            // Do not cache pending/failed/running/backend_disabled eligibility.
            if !progress
                .terminal_fingerprints
                .contains(&job.pool_fingerprint)
            {
                with_worker_timeout(
                        DB_OPERATION_TIMEOUT,
                        &format!("prompt_memory_extract upsert_prompt_memory_extract_job worker={worker_id} project={project} job={}", job.id),
                        self.timeline_store.upsert_prompt_memory_extract_job(&job),
                    )
                    .await?;
                    if let Some(claimed) = with_worker_timeout(
                        DB_OPERATION_TIMEOUT,
                        &format!("prompt_memory_extract claim_prompt_memory_extract_job worker={worker_id} project={project} job={}", job.id),
                        self.timeline_store.claim_prompt_memory_extract_job(
                            &job.pool_fingerprint,
                            now,
                            stale_before,
                            worker_id,
                        ),
                    )
                    .await?
                    {
                        info!(
                            worker_id,
                            project,
                            prompt_memory_extract_job_id = %claimed.id,
                            pool_fingerprint = %claimed.pool_fingerprint,
                            prompt_run_count = refs.len(),
                            attempt_count = claimed.attempt_count,
                            "prompt memory extract pool job claimed"
                        );
                        return Ok(Some(claimed));
                    }
            }
        }
    }

    async fn process_claimed_prompt_memory_extract_job(
        &self,
        config: &PromptMemoryExtractJobConfig,
        extractor: &dyn PromptMemoryPoolExtractor,
        worker_id: &str,
        prompt_runs: &[PromptRun],
        job: &PromptMemoryExtractJob,
    ) -> Result<ExtractPoolOutcome> {
        let project = job.project.as_str();
        if !extractor.is_enabled() {
            self.timeline_store
                .mark_prompt_memory_extract_job_skipped(
                    job.id,
                    "backend_disabled",
                    "LLM backend disabled",
                    next_prompt_memory_extract_skip_retry_at(config.skip_ttl_seconds),
                )
                .await?;
            return Ok(ExtractPoolOutcome::Skipped);
        }
        let prompt_run_tags = self
            .timeline_store
            .find_active_prompt_run_tags_for_runs(&job.pool_run_ids, 20)
            .await?;
        let existing_topics = self
            .timeline_store
            .find_memory_topics_for_extraction(project)
            .await?;
        let existing_prompt_memories = self
            .timeline_store
            .find_active_prompt_memories_by_project(project, 300)
            .await?;
        info!(
            worker_id,
            project,
            prompt_memory_extract_job_id = %job.id,
            pool_fingerprint = %job.pool_fingerprint,
            prompt_run_count = prompt_runs.len(),
            prompt_run_tag_count = prompt_run_tags.len(),
            existing_topic_count = existing_topics.len(),
            existing_prompt_memory_count = existing_prompt_memories.len(),
            "prompt memory extract candidate pool loaded"
        );

        let extraction = extractor
            .extract(
                config,
                prompt_runs,
                &prompt_run_tags,
                &existing_topics,
                &existing_prompt_memories,
            )
            .await?
            .unwrap_or_else(|| {
                PromptMemoryPoolExtraction::Skip(
                    prompt_memory_extraction::PromptMemorySkipCandidate {
                        reason: Some(
                            "LLM produced no prompt_memory candidate for this pool".to_string(),
                        ),
                    },
                )
            });
        self.apply_prompt_memory_pool_extraction(
            worker_id,
            project,
            job,
            &existing_prompt_memories,
            extraction,
        )
        .await
    }

    async fn apply_prompt_memory_pool_extraction(
        &self,
        worker_id: &str,
        project: &str,
        job: &PromptMemoryExtractJob,
        existing_prompt_memories: &[PromptMemory],
        extraction: PromptMemoryPoolExtraction,
    ) -> Result<ExtractPoolOutcome> {
        let consumed = match &extraction {
            PromptMemoryPoolExtraction::Create(c) => c.source_prompt_run_ids.clone(),
            PromptMemoryPoolExtraction::CreateVersion(v) => {
                v.candidate.source_prompt_run_ids.clone()
            }
            PromptMemoryPoolExtraction::CreateParallel(p) => {
                p.candidate.source_prompt_run_ids.clone()
            }
            PromptMemoryPoolExtraction::CreateConflict(c) => {
                c.candidate.source_prompt_run_ids.clone()
            }
            PromptMemoryPoolExtraction::MergeIntoExisting(m) => m.source_prompt_run_ids.clone(),
            PromptMemoryPoolExtraction::Skip(_) => Vec::new(),
        };
        let target_id = match &extraction {
            PromptMemoryPoolExtraction::CreateVersion(v) => Some(v.target_prompt_memory_id),
            PromptMemoryPoolExtraction::CreateConflict(c) => Some(c.target_prompt_memory_id),
            PromptMemoryPoolExtraction::CreateParallel(p) => p.related_prompt_memory_id,
            _ => None,
        };
        // Re-read after the LLM call: the target may have been moved or merged meanwhile.
        let current_target = if let Some(id) = target_id {
            self.timeline_store.get_prompt_memory(id).await?
        } else {
            None
        };
        let topics = if current_target.is_some() {
            self.extraction_topics_by_id(project).await?
        } else {
            HashMap::new()
        };
        let extraction = prompt_memory_extraction::enforce_topic_boundary(
            extraction,
            current_target.as_slice(),
            &topics,
        );
        match extraction {
            PromptMemoryPoolExtraction::MergeIntoExisting(merge) => {
                let binding = self
                    .bind_prompt_memory_merge_sources(project, merge.clone())
                    .await?;
                self.timeline_store
                    .mark_prompt_memory_extract_job_succeeded(
                        job.id,
                        "merge",
                        Some(merge.prompt_memory_id),
                    )
                    .await?;
                info!(
                    worker_id,
                    project,
                    prompt_memory_extract_job_id = %job.id,
                    pool_fingerprint = %job.pool_fingerprint,
                    prompt_memory_id = %merge.prompt_memory_id,
                    merge_reason = merge.reason.as_deref(),
                    merge_confidence = merge.confidence,
                    source_prompt_run_count = binding.source_prompt_run_count,
                    source_prompt_run_tag_count = binding.source_prompt_run_tag_count,
                    "prompt memory extract sweep merged confirmation into existing knowledge point"
                );
            }
            PromptMemoryPoolExtraction::Skip(skip) => {
                let skip_reason = skip
                    .reason
                    .as_deref()
                    .unwrap_or("LLM judged this candidate pool has no long-term reusable memory");
                self.timeline_store
                    .mark_prompt_memory_extract_job_skipped(
                        job.id,
                        "skip",
                        skip_reason,
                        job.next_retry_at,
                    )
                    .await?;
                info!(
                    worker_id,
                    project,
                    prompt_memory_extract_job_id = %job.id,
                    pool_fingerprint = %job.pool_fingerprint,
                    skip_reason,
                    "prompt memory extract job skipped by LLM"
                );
                return Ok(ExtractPoolOutcome::Skipped);
            }
            PromptMemoryPoolExtraction::Create(candidate) => {
                // 不再按 scope_key 或文本相似度强行合并，防止配置/方案演进被吞掉。
                let topic_id = self
                    .ensure_topic_for_candidate(project, &candidate, None)
                    .await?;
                let prompt_memory = prompt_memory_from_candidate(
                    &candidate,
                    Some(topic_id),
                    None,
                    1,
                    None,
                    "initial",
                    None,
                );
                let (prompt_memory, binding) = self
                    .save_prompt_memory_with_source_bindings(
                        prompt_memory,
                        candidate.source_prompt_run_ids.clone(),
                        candidate.source_prompt_run_tag_ids.clone(),
                        true,
                    )
                    .await?;
                self.timeline_store
                    .mark_prompt_memory_extract_job_succeeded(
                        job.id,
                        "create",
                        Some(prompt_memory.id),
                    )
                    .await?;
                info!(
                    worker_id,
                    project,
                    prompt_memory_extract_job_id = %job.id,
                    pool_fingerprint = %job.pool_fingerprint,
                    prompt_memory_id = %prompt_memory.id,
                    topic_id = %topic_id,
                    title = %prompt_memory.title,
                    source_prompt_run_count = binding.source_prompt_run_count,
                    source_prompt_run_tag_count = binding.source_prompt_run_tag_count,
                    "prompt memory extract sweep created initial knowledge point"
                );
            }
            PromptMemoryPoolExtraction::CreateParallel(parallel) => {
                let inherited_topic_id = current_target.as_ref().and_then(|memory| memory.topic_id);
                let topic_id = self
                    .ensure_topic_for_candidate(project, &parallel.candidate, inherited_topic_id)
                    .await?;
                let (relation_type, related_id, result_type) =
                    ("parallel", parallel.related_prompt_memory_id, "parallel");
                let prompt_memory = prompt_memory_from_candidate(
                    &parallel.candidate,
                    Some(topic_id),
                    None,
                    1,
                    None,
                    relation_type,
                    related_id,
                );
                let (prompt_memory, binding) = self
                    .save_prompt_memory_with_source_bindings(
                        prompt_memory,
                        parallel.candidate.source_prompt_run_ids.clone(),
                        parallel.candidate.source_prompt_run_tag_ids.clone(),
                        true,
                    )
                    .await?;
                self.timeline_store
                    .mark_prompt_memory_extract_job_succeeded(
                        job.id,
                        result_type,
                        Some(prompt_memory.id),
                    )
                    .await?;
                info!(
                    worker_id,
                    project,
                    prompt_memory_extract_job_id = %job.id,
                    prompt_memory_id = %prompt_memory.id,
                    topic_id = %topic_id,
                    reason = parallel.reason.as_deref(),
                    relation_type,
                    confidence = parallel.confidence,
                    source_prompt_run_count = binding.source_prompt_run_count,
                    "prompt memory extract sweep persisted parallel decision"
                );
            }
            PromptMemoryPoolExtraction::CreateVersion(version) => {
                let target = current_target.as_ref();
                let topic_id = self
                    .ensure_topic_for_candidate(
                        project,
                        &version.candidate,
                        target.and_then(|memory| memory.topic_id),
                    )
                    .await?;
                let series_id = target
                    .map(|memory| memory.knowledge_series_id.unwrap_or(memory.id))
                    .unwrap_or(version.target_prompt_memory_id);
                let next_version_no = existing_prompt_memories
                    .iter()
                    .filter(|memory| Some(memory.id) != target_id)
                    .chain(current_target.iter())
                    .filter(|memory| {
                        memory.knowledge_series_id.unwrap_or(memory.id) == series_id
                            || memory.id == version.target_prompt_memory_id
                    })
                    .map(|memory| memory.version_no.max(1))
                    .max()
                    .unwrap_or(1)
                    .saturating_add(1);
                let prompt_memory = prompt_memory_from_candidate(
                    &version.candidate,
                    Some(topic_id),
                    Some(series_id),
                    next_version_no,
                    Some(version.target_prompt_memory_id),
                    "version_update",
                    Some(version.target_prompt_memory_id),
                );
                let (prompt_memory, binding) = self
                    .save_prompt_memory_with_source_bindings(
                        prompt_memory,
                        version.candidate.source_prompt_run_ids.clone(),
                        version.candidate.source_prompt_run_tag_ids.clone(),
                        true,
                    )
                    .await?;
                self.timeline_store
                    .mark_prompt_memory_extract_job_succeeded(
                        job.id,
                        "new_version",
                        Some(prompt_memory.id),
                    )
                    .await?;
                info!(
                    worker_id,
                    project,
                    prompt_memory_extract_job_id = %job.id,
                    prompt_memory_id = %prompt_memory.id,
                    topic_id = %topic_id,
                    knowledge_series_id = %series_id,
                    version_no = next_version_no,
                    previous_version_id = %version.target_prompt_memory_id,
                    reason = version.reason.as_deref(),
                    confidence = version.confidence,
                    source_prompt_run_count = binding.source_prompt_run_count,
                    "prompt memory extract sweep created new knowledge version"
                );
            }
            PromptMemoryPoolExtraction::CreateConflict(conflict) => {
                let target = current_target.as_ref();
                let topic_id = self
                    .ensure_topic_for_candidate(
                        project,
                        &conflict.candidate,
                        target.and_then(|memory| memory.topic_id),
                    )
                    .await?;
                let prompt_memory = prompt_memory_from_candidate(
                    &conflict.candidate,
                    Some(topic_id),
                    None,
                    1,
                    None,
                    "conflict",
                    Some(conflict.target_prompt_memory_id),
                );
                let prompt_memory = self.save_prompt_memory_record_only(prompt_memory).await?;
                let binding = self
                    .bind_sources_to_prompt_memory(
                        prompt_memory.id,
                        prompt_memory.project.as_deref(),
                        "conflict",
                        conflict.candidate.source_prompt_run_ids.clone(),
                        conflict.candidate.source_prompt_run_tag_ids.clone(),
                    )
                    .await?;
                self.timeline_store
                    .mark_prompt_memory_extract_job_succeeded(
                        job.id,
                        "conflict",
                        Some(prompt_memory.id),
                    )
                    .await?;
                info!(
                    worker_id,
                    project,
                    prompt_memory_extract_job_id = %job.id,
                    prompt_memory_id = %prompt_memory.id,
                    topic_id = %topic_id,
                    related_memory_id = %conflict.target_prompt_memory_id,
                    reason = conflict.reason.as_deref(),
                    confidence = conflict.confidence,
                    source_prompt_run_count = binding.source_prompt_run_count,
                    "prompt memory extract sweep recorded conflicting knowledge point"
                );
            }
        }
        Ok(ExtractPoolOutcome::Succeeded(consumed))
    }

    async fn run_prompt_memory_lifecycle_job_sweep(
        &self,
        config: &PromptMemoryLifecycleJobConfig,
        prompt_run_digest_config: &PromptRunDigestConfig,
        worker_id: &str,
    ) -> Result<()> {
        with_worker_timeout(
            llm_job_timeout(prompt_run_digest_config.llm_timeout())
                .saturating_add(EXTRACT_CLAIM_TIMEOUT),
            &format!(
                "prompt_memory_lifecycle run_prompt_memory_lifecycle_job_sweep worker={worker_id}"
            ),
            self.run_prompt_memory_lifecycle_job_sweep_inner(
                config,
                prompt_run_digest_config,
                worker_id,
            ),
        )
        .await
    }

    async fn run_prompt_memory_lifecycle_job_sweep_inner(
        &self,
        config: &PromptMemoryLifecycleJobConfig,
        prompt_run_digest_config: &PromptRunDigestConfig,
        worker_id: &str,
    ) -> Result<()> {
        // 生命周期 worker 只治理 prompt_memories 之间的新旧关系；prompt_run_tags 作为历史证据保留 active。
        let projects = with_worker_timeout(
            PROJECT_SCAN_TIMEOUT,
            &format!("prompt_memory_lifecycle find_prompt_memory_projects_with_active_memories worker={worker_id}"),
            self.timeline_store.find_prompt_memory_projects_with_active_memories(config.project_scan_limit),
        )
        .await?;
        debug!(
            worker_id,
            project_count = projects.len(),
            projects = ?projects,
            "prompt memory lifecycle sweep loaded active projects"
        );
        if projects.is_empty() {
            debug!(
                worker_id,
                "prompt memory lifecycle sweep skipped because no project has active memories"
            );
            return Ok(());
        }

        let project_count = projects.len();
        for project in projects {
            let mut prompt_memories = with_worker_timeout(
                DB_OPERATION_TIMEOUT,
                &format!("prompt_memory_lifecycle find_active_prompt_memories_by_project worker={worker_id} project={project}"),
                self.timeline_store.find_active_prompt_memories_by_project(&project, config.memory_scan_limit),
            )
            .await?;
            // 这里传完整 active 池，选择函数内部会强制“较新 memory 替代较旧 memory”的方向。
            prompt_memories.sort_by_key(|prompt_memory| prompt_memory.created_at);
            if prompt_memories.len() < 2 {
                debug!(
                    worker_id,
                    project,
                    prompt_memory_count = prompt_memories.len(),
                    "prompt memory lifecycle project skipped because active memory pool is too small"
                );
                continue;
            }

            let Some(selection) = select_prompt_memory_lifecycle_candidate(
                &prompt_memories,
                config.similar_memory_limit,
            ) else {
                debug!(
                    worker_id,
                    project,
                    prompt_memory_count = prompt_memories.len(),
                    "prompt memory lifecycle project skipped because no similar memories were found"
                );
                continue;
            };

            info!(
                worker_id,
                project,
                prompt_memory_id = %selection.candidate.id,
                title = %selection.candidate.title,
                similar_prompt_memory_count = selection.similar_prompt_memories.len(),
                service_similarity_score = selection.service_score,
                "prompt memory lifecycle candidate selected"
            );

            let Some(decision) = evaluate_prompt_memory_lifecycle(
                prompt_run_digest_config,
                &selection.candidate,
                &selection.similar_prompt_memories,
                config.max_attempts,
                config.max_tokens,
            )
            .await?
            else {
                debug!(
                    worker_id,
                    project,
                    prompt_memory_id = %selection.candidate.id,
                    "prompt memory lifecycle evaluation produced no decision"
                );
                return Ok(());
            };

            with_worker_timeout(
                DB_OPERATION_TIMEOUT,
                &format!("prompt_memory_lifecycle apply_prompt_memory_lifecycle_decision worker={worker_id} project={project}"),
                self.apply_prompt_memory_lifecycle_decision(
                    decision,
                    &selection,
                    config.confidence_threshold,
                    worker_id,
                    &project,
                ),
            )
            .await?;
            return Ok(());
        }

        debug!(
            worker_id,
            project_count,
            "prompt memory lifecycle sweep skipped because no project had similar active memories"
        );
        Ok(())
    }

    async fn apply_prompt_memory_lifecycle_decision(
        &self,
        decision: PromptMemoryLifecycleDecision,
        selection: &PromptMemoryLifecycleSelection,
        confidence_threshold: f32,
        worker_id: &str,
        project: &str,
    ) -> Result<()> {
        let confidence = decision.confidence.unwrap_or(0.0);
        let reason = decision.reason.as_deref().unwrap_or("");
        match decision.decision.as_str() {
            "keep" | "complementary" | "conflict" => {
                info!(
                    worker_id,
                    project,
                    prompt_memory_id = %selection.candidate.id,
                    decision = %decision.decision,
                    confidence,
                    reason,
                    "prompt memory lifecycle decision kept active memories unchanged"
                );
                return Ok(());
            }
            "supersede_existing" | "supersede_candidate" | "duplicate" | "deprecate_existing" => {}
            other => {
                warn!(
                    worker_id,
                    project,
                    prompt_memory_id = %selection.candidate.id,
                    decision = other,
                    reason,
                    "prompt memory lifecycle decision ignored because decision is unsupported"
                );
                return Ok(());
            }
        }

        if confidence < confidence_threshold {
            info!(
                worker_id,
                project,
                prompt_memory_id = %selection.candidate.id,
                decision = %decision.decision,
                confidence,
                confidence_threshold,
                reason,
                "prompt memory lifecycle decision skipped because confidence is below threshold"
            );
            return Ok(());
        }

        let Some(target_prompt_memory_id) = decision.target_prompt_memory_id else {
            warn!(
                worker_id,
                project,
                prompt_memory_id = %selection.candidate.id,
                decision = %decision.decision,
                confidence,
                reason,
                "prompt memory lifecycle decision skipped because target_prompt_memory_id is missing"
            );
            return Ok(());
        };
        if decision.decision == "deprecate_existing" {
            let known_old_ids: std::collections::HashSet<Uuid> = selection
                .similar_prompt_memories
                .iter()
                .map(|prompt_memory| prompt_memory.id)
                .collect();
            if !known_old_ids.contains(&target_prompt_memory_id) {
                warn!(
                    worker_id,
                    project,
                    prompt_memory_id = %selection.candidate.id,
                    decision = %decision.decision,
                    target_prompt_memory_id = %target_prompt_memory_id,
                    known_old_prompt_memory_ids = ?known_old_ids,
                    reason,
                    "prompt memory lifecycle deprecate decision skipped because target is not an older similar memory"
                );
                return Ok(());
            }

            self.timeline_store
                .update_prompt_memory_lifecycle(
                    target_prompt_memory_id,
                    "deprecated",
                    Utc::now(),
                    None,
                )
                .await?;
            info!(
                worker_id,
                project,
                decision = %decision.decision,
                target_prompt_memory_id = %target_prompt_memory_id,
                confidence,
                reason,
                "prompt memory lifecycle deprecate decision applied"
            );
            return Ok(());
        }
        let Some(superseded_by_prompt_memory_id) = decision.superseded_by_prompt_memory_id else {
            warn!(
                worker_id,
                project,
                prompt_memory_id = %selection.candidate.id,
                decision = %decision.decision,
                confidence,
                reason,
                "prompt memory lifecycle decision skipped because superseded_by_prompt_memory_id is missing"
            );
            return Ok(());
        };
        if target_prompt_memory_id == superseded_by_prompt_memory_id {
            warn!(
                worker_id,
                project,
                prompt_memory_id = %selection.candidate.id,
                decision = %decision.decision,
                target_prompt_memory_id = %target_prompt_memory_id,
                reason,
                "prompt memory lifecycle decision skipped because target and superseded_by are the same"
            );
            return Ok(());
        }

        let known_ids = selection.known_prompt_memory_ids();
        if !known_ids.contains(&target_prompt_memory_id)
            || !known_ids.contains(&superseded_by_prompt_memory_id)
        {
            warn!(
                worker_id,
                project,
                prompt_memory_id = %selection.candidate.id,
                decision = %decision.decision,
                target_prompt_memory_id = %target_prompt_memory_id,
                superseded_by_prompt_memory_id = %superseded_by_prompt_memory_id,
                known_prompt_memory_ids = ?known_ids,
                reason,
                "prompt memory lifecycle decision skipped because ids are outside candidate set"
            );
            return Ok(());
        }

        let Some(target_prompt_memory) = selection.prompt_memory_by_id(target_prompt_memory_id)
        else {
            warn!(
                worker_id,
                project,
                prompt_memory_id = %selection.candidate.id,
                decision = %decision.decision,
                target_prompt_memory_id = %target_prompt_memory_id,
                reason,
                "prompt memory lifecycle decision skipped because target memory is missing"
            );
            return Ok(());
        };
        let Some(superseded_by_prompt_memory) =
            selection.prompt_memory_by_id(superseded_by_prompt_memory_id)
        else {
            warn!(
                worker_id,
                project,
                prompt_memory_id = %selection.candidate.id,
                decision = %decision.decision,
                superseded_by_prompt_memory_id = %superseded_by_prompt_memory_id,
                reason,
                "prompt memory lifecycle decision skipped because replacement memory is missing"
            );
            return Ok(());
        };
        // 双保险：即使 LLM 选错方向，也只允许更新的记忆 supersede 更旧的记忆。
        if superseded_by_prompt_memory.created_at <= target_prompt_memory.created_at {
            warn!(
                worker_id,
                project,
                prompt_memory_id = %selection.candidate.id,
                decision = %decision.decision,
                target_prompt_memory_id = %target_prompt_memory_id,
                target_created_at = %target_prompt_memory.created_at,
                superseded_by_prompt_memory_id = %superseded_by_prompt_memory_id,
                superseded_by_created_at = %superseded_by_prompt_memory.created_at,
                reason,
                "prompt memory lifecycle decision skipped because replacement is not newer than target"
            );
            return Ok(());
        }

        self.timeline_store
            .update_prompt_memory_lifecycle(
                target_prompt_memory_id,
                "superseded",
                Utc::now(),
                Some(superseded_by_prompt_memory_id),
            )
            .await?;
        info!(
            worker_id,
            project,
            decision = %decision.decision,
            target_prompt_memory_id = %target_prompt_memory_id,
            superseded_by_prompt_memory_id = %superseded_by_prompt_memory_id,
            confidence,
            reason,
            "prompt memory lifecycle decision applied"
        );
        Ok(())
    }

    async fn run_prompt_run_digest_job_sweep(
        &self,
        config: &PromptRunDigestJobConfig,
        worker_id: &str,
    ) -> Result<()> {
        with_worker_timeout(
            self.prompt_run_digest_sweep_timeout(config),
            &format!("prompt_run_digest run_prompt_run_digest_job_sweep worker={worker_id}"),
            self.run_prompt_run_digest_job_sweep_inner(config, worker_id),
        )
        .await
    }

    fn prompt_run_digest_sweep_timeout(&self, config: &PromptRunDigestJobConfig) -> Duration {
        // Jobs run sequentially. Budget each job's LLM work plus upsert, load,
        // and failure writeback so a healthy batch is not cut short.
        llm_job_timeout(self.prompt_run_digest_generator.llm_timeout())
            .saturating_add(DB_OPERATION_TIMEOUT.saturating_mul(3))
            .saturating_mul(config.batch_size.clamp(1, 200) as u32)
            .saturating_add(PROJECT_SCAN_TIMEOUT)
            .saturating_add(DB_OPERATION_TIMEOUT)
    }

    async fn run_prompt_run_digest_job_sweep_inner(
        &self,
        config: &PromptRunDigestJobConfig,
        worker_id: &str,
    ) -> Result<()> {
        let now = Utc::now();
        let cutoff_created_at =
            now - ChronoDuration::seconds(i64::try_from(config.grace_seconds).unwrap_or(i64::MAX));
        let stale_before =
            now - ChronoDuration::seconds(i64::try_from(config.lease_seconds).unwrap_or(i64::MAX));
        let batch_size = config.batch_size.clamp(1, 200);

        let missing_prompt_runs = with_worker_timeout(
            PROJECT_SCAN_TIMEOUT,
            &format!("prompt_run_digest find_prompt_runs_without_active_tags worker={worker_id}"),
            self.timeline_store
                .find_prompt_runs_without_active_tags(cutoff_created_at, batch_size),
        )
        .await?;
        for prompt_run in &missing_prompt_runs {
            let job = build_prompt_run_digest_job(
                prompt_run,
                "digest_backfill",
                config.max_attempts.max(1),
                now,
            );
            with_worker_timeout(
                DB_OPERATION_TIMEOUT,
                &format!(
                    "prompt_run_digest upsert_prompt_run_digest_job worker={worker_id} job={}",
                    job.id
                ),
                self.timeline_store.upsert_prompt_run_digest_job(&job),
            )
            .await?;
        }
        if !missing_prompt_runs.is_empty() {
            info!(
                worker_id,
                missing_prompt_run_count = missing_prompt_runs.len(),
                "prompt run digest fallback jobs ensured"
            );
        }

        let jobs = with_worker_timeout(
            DB_OPERATION_TIMEOUT,
            &format!("prompt_run_digest claim_prompt_run_digest_jobs worker={worker_id}"),
            self.timeline_store.claim_prompt_run_digest_jobs(
                batch_size,
                now,
                stale_before,
                worker_id,
            ),
        )
        .await?;
        if jobs.is_empty() {
            debug!(
                worker_id,
                "prompt run digest fallback sweep found no due jobs"
            );
            return Ok(());
        }

        info!(
            worker_id,
            claimed_job_count = jobs.len(),
            "prompt run digest fallback jobs claimed"
        );

        for job in jobs {
            let prompt_run = match with_worker_timeout(
                DB_OPERATION_TIMEOUT,
                &format!(
                    "prompt_run_digest get_prompt_run worker={worker_id} job={} run={}",
                    job.id, job.prompt_run_id
                ),
                self.timeline_store.get_prompt_run(job.prompt_run_id),
            )
            .await?
            {
                Some(prompt_run) => prompt_run,
                None => {
                    let next_retry_at = next_prompt_run_digest_retry_at(job.attempt_count);
                    with_worker_timeout(
                        DB_OPERATION_TIMEOUT,
                        &format!("prompt_run_digest mark_prompt_run_digest_job_failed worker={worker_id} job={}", job.id),
                        self.timeline_store.mark_prompt_run_digest_job_failed(
                            job.id,
                            "prompt_run not found for digest job",
                            next_retry_at,
                        ),
                    )
                    .await?;
                    continue;
                }
            };
            let generated_by = job.generated_by.clone();
            if let Err(error) = self
                .process_claimed_prompt_run_digest_job(prompt_run, job, &generated_by)
                .await
            {
                error!(
                    generated_by,
                    error = %error,
                    "claimed prompt run digest job failed"
                );
                if error.is::<tokio::time::error::Elapsed>() {
                    return Err(error);
                }
            }
        }

        Ok(())
    }

    async fn process_prompt_run_digest_job(
        &self,
        prompt_run: PromptRun,
        job: PromptRunDigestJob,
        generated_by: &str,
    ) -> Result<Vec<PromptRunTag>> {
        let worker_id = format!("digest-immediate-{}", Uuid::new_v4());
        with_worker_timeout(
            DB_OPERATION_TIMEOUT,
            &format!(
                "prompt_run_digest start_prompt_run_digest_job worker={worker_id} job={}",
                job.id
            ),
            self.timeline_store
                .start_prompt_run_digest_job(job.id, Utc::now(), &worker_id),
        )
        .await?;
        self.process_claimed_prompt_run_digest_job(prompt_run, job, generated_by)
            .await
    }

    async fn process_claimed_prompt_run_digest_job(
        &self,
        prompt_run: PromptRun,
        job: PromptRunDigestJob,
        generated_by: &str,
    ) -> Result<Vec<PromptRunTag>> {
        match with_worker_timeout(
            llm_job_timeout(self.prompt_run_digest_generator.llm_timeout()),
            &format!(
                "prompt_run_digest process_claimed_prompt_run_digest_job job={} run={}",
                job.id, job.prompt_run_id
            ),
            async {
                let tags = self
                    .generate_and_save_prompt_run_digest(prompt_run, generated_by)
                    .await?;
                self.timeline_store
                    .mark_prompt_run_digest_job_succeeded(job.id)
                    .await?;
                Ok(tags)
            },
        )
        .await
        {
            Ok(tags) => Ok(tags),
            Err(error) => {
                let next_retry_at = next_prompt_run_digest_retry_at(job.attempt_count.max(1));
                // 保存完整 anyhow 错误链，确保数据库里能直接区分 429、410、网关和解析错误。
                let error_text = format!("{error:#}");
                with_worker_timeout(
                    DB_OPERATION_TIMEOUT,
                    &format!(
                        "prompt_run_digest mark_prompt_run_digest_job_failed job={} run={}",
                        job.id, job.prompt_run_id
                    ),
                    self.timeline_store.mark_prompt_run_digest_job_failed(
                        job.id,
                        &error_text,
                        next_retry_at,
                    ),
                )
                .await
                .with_context(|| {
                    format!("failed to record digest failure; original error: {error_text}")
                })?;
                Err(error)
            }
        }
    }

    async fn generate_and_save_prompt_run_digest(
        &self,
        mut prompt_run: PromptRun,
        generated_by: &str,
    ) -> Result<Vec<PromptRunTag>> {
        info!(
            prompt_run_id = %prompt_run.id,
            generated_by,
            "prompt run digest generation started"
        );
        let digest = self
            .prompt_run_digest_generator
            .generate(&prompt_run, generated_by)
            .await?;
        info!(
            prompt_run_id = %prompt_run.id,
            generated_by,
            digest_source = %digest.source,
            has_summary = digest.one_line_summary.is_some(),
            digest_tag_count = digest.tags.len(),
            "prompt run digest generation completed"
        );

        prompt_run_tagging::apply_prompt_run_digest(&mut prompt_run, &digest, generated_by);
        debug!(
            prompt_run_id = %prompt_run.id,
            generated_by,
            response_summary = prompt_run.response_summary.as_deref().unwrap_or(""),
            "prompt run digest applied to domain object"
        );

        self.timeline_store
            .update_prompt_run_digest(&prompt_run)
            .await?;
        info!(
            prompt_run_id = %prompt_run.id,
            generated_by,
            "prompt run digest persisted to prompt_runs"
        );

        let prompt_run_tags = prompt_run_tagging::build_prompt_run_tags_from_digest(
            &prompt_run,
            &digest,
            "active",
            Utc::now(),
            generated_by,
        )?;
        info!(
            prompt_run_id = %prompt_run.id,
            generated_by,
            prompt_run_tag_count = prompt_run_tags.len(),
            "prompt run digest tags built"
        );
        self.save_prompt_run_tags(prompt_run_tags).await
    }

    async fn save_prompt_run_tags(&self, tags: Vec<PromptRunTag>) -> Result<Vec<PromptRunTag>> {
        let mut saved_tags = Vec::with_capacity(tags.len());
        for tag in tags {
            debug!(
                prompt_run_id = %tag.prompt_run_id,
                prompt_run_tag_id = %tag.id,
                tag_type = %tag.tag_type,
                tag_value = %tag.tag_value,
                source = %tag.source,
                status = %tag.status,
                "prompt run digest tag save started"
            );
            saved_tags.push(self.save_prompt_run_tag(tag).await?);
        }
        if let Some(first) = saved_tags.first() {
            info!(
                prompt_run_id = %first.prompt_run_id,
                prompt_run_tag_count = saved_tags.len(),
                "prompt run digest tags saved"
            );
        } else {
            debug!("prompt run digest had no tags to save");
        }
        Ok(saved_tags)
    }
}

fn build_prompt_run_digest_job(
    prompt_run: &PromptRun,
    generated_by: &str,
    max_attempts: u32,
    now: chrono::DateTime<Utc>,
) -> PromptRunDigestJob {
    PromptRunDigestJob {
        id: deterministic_prompt_run_digest_job_id(prompt_run.id),
        prompt_run_id: prompt_run.id,
        project: prompt_run.project.clone(),
        prompt_memory_id: prompt_run.prompt_memory_id,
        status: "pending".to_string(),
        attempt_count: 0,
        max_attempts: max_attempts.max(1),
        next_retry_at: now,
        locked_at: None,
        locked_by: None,
        last_error: None,
        generated_by: generated_by.to_string(),
        metadata: json!({
            "created_by": generated_by,
            "reason": "prompt_run_digest_and_tag_generation"
        }),
        created_at: now,
    }
}

fn deterministic_prompt_run_digest_job_id(prompt_run_id: Uuid) -> Uuid {
    let key = format!("prompt_run_digest_job:{prompt_run_id}");
    Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes())
}

fn next_prompt_run_digest_retry_at(attempt_count: u32) -> chrono::DateTime<Utc> {
    let delay_seconds = exponential_job_retry_delay_seconds(60, attempt_count);
    Utc::now() + ChronoDuration::seconds(delay_seconds)
}

fn build_prompt_memory_extract_job(
    project: &str,
    prompt_runs: &[PromptRunPoolRef],
    config: &PromptMemoryExtractJobConfig,
    now: DateTime<Utc>,
) -> PromptMemoryExtractJob {
    let pool_run_ids = prompt_runs.iter().map(|run| run.id).collect::<Vec<_>>();
    let pool_fingerprint = prompt_memory_extract_pool_fingerprint(project, prompt_runs, config);
    let id = deterministic_prompt_memory_extract_job_id(&pool_fingerprint);
    let pool_start_created_at = prompt_runs.first().map(|run| run.created_at).unwrap_or(now);
    let pool_end_created_at = prompt_runs.last().map(|run| run.created_at).unwrap_or(now);

    PromptMemoryExtractJob {
        id,
        project: project.to_string(),
        pool_fingerprint,
        pool_run_ids,
        pool_start_created_at,
        pool_end_created_at,
        status: "pending".to_string(),
        attempt_count: 0,
        max_attempts: config.max_attempts.max(1),
        next_retry_at: now,
        locked_at: None,
        locked_by: None,
        skip_reason: None,
        last_error: None,
        result_prompt_memory_id: None,
        result_type: None,
        metadata: json!({
            "created_by": "prompt_memory_extract_worker",
            "prompt_version": PROMPT_MEMORY_EXTRACT_PROMPT_VERSION,
            "pool_size": config.pool_size,
            "min_selected_runs": config.min_selected_runs,
            "max_selected_runs": config.max_selected_runs,
            "skip_ttl_seconds": config.skip_ttl_seconds,
            "prompt_run_pool_count": prompt_runs.len()
        }),
        created_at: now,
    }
}

fn prompt_memory_extract_pool_fingerprint(
    project: &str,
    prompt_runs: &[PromptRunPoolRef],
    config: &PromptMemoryExtractJobConfig,
) -> String {
    let run_ids = prompt_runs
        .iter()
        .map(|run| run.id.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let key = format!(
        "prompt_memory_extract_pool:{PROMPT_MEMORY_EXTRACT_PROMPT_VERSION}:{}:{}:{}:{}:{run_ids}",
        project.trim(),
        config.pool_size,
        config.min_selected_runs,
        config.max_selected_runs
    );
    Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes()).to_string()
}

fn deterministic_prompt_memory_extract_job_id(pool_fingerprint: &str) -> Uuid {
    let key = format!("prompt_memory_extract_job:{pool_fingerprint}");
    Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes())
}

fn next_prompt_memory_extract_retry_at(attempt_count: u32) -> DateTime<Utc> {
    let delay_seconds = exponential_job_retry_delay_seconds(60, attempt_count);
    Utc::now() + ChronoDuration::seconds(delay_seconds)
}

fn exponential_job_retry_delay_seconds(base_seconds: i64, attempt_count: u32) -> i64 {
    let exponent = attempt_count.saturating_sub(1).min(6);
    base_seconds.saturating_mul(1_i64 << exponent).min(3_600)
}

fn next_prompt_memory_extract_skip_retry_at(skip_ttl_seconds: u64) -> DateTime<Utc> {
    let delay_seconds = i64::try_from(skip_ttl_seconds).unwrap_or(i64::MAX);
    Utc::now() + ChronoDuration::seconds(delay_seconds)
}

fn unique_uuids(values: Vec<Uuid>) -> Vec<Uuid> {
    let mut seen = HashSet::new();
    values
        .into_iter()
        .filter(|value| seen.insert(*value))
        .collect()
}

fn normalize_prompt_memory_extract_job_config(
    mut config: PromptMemoryExtractJobConfig,
) -> PromptMemoryExtractJobConfig {
    config.concurrency = config.concurrency.clamp(1, 16);
    config.pool_size = config.pool_size.clamp(3, 200);
    config.min_selected_runs = config.min_selected_runs.clamp(3, 8);
    config.max_selected_runs = config.max_selected_runs.clamp(config.min_selected_runs, 8);
    config.max_attempts = config.max_attempts.max(1);
    config.skip_ttl_seconds = config.skip_ttl_seconds.clamp(300, 2_592_000);
    config.max_tokens = config.max_tokens.clamp(1_024, 32_768);
    config
}

fn normalize_prompt_memory_lifecycle_job_config(
    mut config: PromptMemoryLifecycleJobConfig,
) -> PromptMemoryLifecycleJobConfig {
    config.project_scan_limit = config.project_scan_limit.clamp(1, 200);
    config.memory_scan_limit = config.memory_scan_limit.clamp(2, 200);
    config.similar_memory_limit = config.similar_memory_limit.clamp(1, 20);
    config.max_attempts = config.max_attempts.max(1);
    config.max_tokens = config.max_tokens.clamp(1_024, 32_768);
    config.confidence_threshold = config.confidence_threshold.clamp(0.5, 1.0);
    config
}

fn prompt_memory_from_candidate(
    candidate: &PromptMemoryCandidate,
    topic_id: Option<Uuid>,
    knowledge_series_id: Option<Uuid>,
    version_no: u32,
    previous_version_id: Option<Uuid>,
    relation_type: &str,
    related_memory_id: Option<Uuid>,
) -> PromptMemory {
    PromptMemory {
        id: candidate.id,
        topic_id,
        knowledge_series_id: knowledge_series_id.or(Some(candidate.id)),
        version_no: version_no.max(1),
        previous_version_id,
        relation_type: normalize_relation_type(Some(relation_type)),
        related_memory_id,
        environment: normalize_environment(candidate.environment.as_deref()),
        fact_time: candidate.fact_time,
        verification_status: normalize_verification_status(Some(&candidate.verification_status)),
        scope_key: candidate.scope_key.clone(),
        project: candidate.project.clone(),
        title: candidate.title.clone(),
        prompt: candidate.prompt.clone(),
        rationale: candidate.rationale.clone(),
        remark: candidate.remark.clone(),
        status: "active".to_string(),
        invalid_at: None,
        superseded_by: None,
        metadata: candidate.metadata.clone(),
        created_at: candidate.created_at,
    }
}

#[derive(Clone, Debug)]
struct PromptMemoryLifecycleSelection {
    candidate: PromptMemory,
    similar_prompt_memories: Vec<PromptMemory>,
    service_score: f32,
}

impl PromptMemoryLifecycleSelection {
    fn known_prompt_memory_ids(&self) -> HashSet<Uuid> {
        let mut ids = self
            .similar_prompt_memories
            .iter()
            .map(|prompt_memory| prompt_memory.id)
            .collect::<HashSet<_>>();
        ids.insert(self.candidate.id);
        ids
    }

    fn prompt_memory_by_id(&self, id: Uuid) -> Option<&PromptMemory> {
        if self.candidate.id == id {
            return Some(&self.candidate);
        }
        self.similar_prompt_memories
            .iter()
            .find(|prompt_memory| prompt_memory.id == id)
    }
}

fn select_prompt_memory_lifecycle_candidate(
    prompt_memories: &[PromptMemory],
    similar_memory_limit: usize,
) -> Option<PromptMemoryLifecycleSelection> {
    let similar_memory_limit = similar_memory_limit.max(1);
    let mut active_prompt_memories = prompt_memories
        .iter()
        .filter(is_active_prompt_memory)
        .collect::<Vec<_>>();
    // 从最新记忆往回找相似旧记忆，符合“新证据修正旧结论”的生命周期方向。
    active_prompt_memories.sort_by(|left, right| right.created_at.cmp(&left.created_at));

    for candidate in active_prompt_memories {
        let mut scored = prompt_memories
            .iter()
            .filter(is_active_prompt_memory)
            .filter(|prompt_memory| prompt_memory.id != candidate.id)
            // 生命周期治理按“新记忆 -> 旧记忆”方向处理，避免旧记忆反向替代新记忆。
            .filter(|prompt_memory| prompt_memory.created_at < candidate.created_at)
            .filter_map(|prompt_memory| {
                let score = score_prompt_memory_lifecycle_similarity(candidate, prompt_memory);
                (score >= 0.18).then(|| (score, prompt_memory.clone()))
            })
            .collect::<Vec<_>>();
        scored.sort_by(|left, right| right.0.total_cmp(&left.0));

        let Some((service_score, _)) = scored.first() else {
            continue;
        };
        let service_score = *service_score;
        return Some(PromptMemoryLifecycleSelection {
            candidate: candidate.clone(),
            similar_prompt_memories: scored
                .into_iter()
                .take(similar_memory_limit)
                .map(|(_, prompt_memory)| prompt_memory)
                .collect(),
            service_score,
        });
    }

    None
}

fn score_prompt_memory_lifecycle_similarity(left: &PromptMemory, right: &PromptMemory) -> f32 {
    if left.scope_key == right.scope_key {
        return 1.0;
    }

    let title_score = text_similarity(&left.title, &right.title);
    let body_score = text_similarity(
        &prompt_memory_search_text(left),
        &prompt_memory_search_text(right),
    );
    (title_score * 0.4) + (body_score * 0.6)
}

fn is_active_prompt_memory(prompt_memory: &&PromptMemory) -> bool {
    prompt_memory.status == "active" && prompt_memory.invalid_at.is_none()
}

fn prompt_memory_search_text(prompt_memory: &PromptMemory) -> String {
    [
        prompt_memory.scope_key.as_str(),
        prompt_memory.title.as_str(),
        prompt_memory.prompt.as_str(),
        prompt_memory.rationale.as_deref().unwrap_or_default(),
        prompt_memory.remark.as_deref().unwrap_or_default(),
    ]
    .join("\n")
}

fn text_similarity(left: &str, right: &str) -> f32 {
    let left_tokens = similarity_tokens(left);
    let right_tokens = similarity_tokens(right);
    if left_tokens.is_empty() || right_tokens.is_empty() {
        return 0.0;
    }

    let intersection = left_tokens.intersection(&right_tokens).count() as f32;
    let union = left_tokens.union(&right_tokens).count() as f32;
    if union == 0.0 {
        return 0.0;
    }

    let jaccard = intersection / union;
    let overlap = intersection / left_tokens.len().min(right_tokens.len()) as f32;
    let anchor_bonus = left_tokens
        .intersection(&right_tokens)
        .filter(|token| is_anchor_token(token))
        .count() as f32
        * 0.025;
    jaccard.max(overlap * 0.75) + anchor_bonus.min(0.18)
}

fn is_anchor_token(token: &str) -> bool {
    token.len() >= 4
        || matches!(
            token,
            "架构"
                | "建模"
                | "模型"
                | "定义"
                | "边界"
                | "绑定"
                | "归纳"
                | "召回"
                | "部署"
                | "排障"
                | "复用"
                | "执行"
                | "日志"
        )
}

fn similarity_tokens(value: &str) -> HashSet<String> {
    let mut tokens = HashSet::new();
    let mut ascii = String::new();
    let mut cjk_run = String::new();

    for ch in value.chars().flat_map(char::to_lowercase) {
        if ch.is_ascii_alphanumeric() {
            if !cjk_run.is_empty() {
                insert_cjk_bigrams(&mut tokens, &cjk_run);
                cjk_run.clear();
            }
            ascii.push(ch);
        } else if is_cjk(ch) {
            if ascii.len() >= 2 {
                tokens.insert(ascii.clone());
            }
            ascii.clear();
            cjk_run.push(ch);
        } else {
            if ascii.len() >= 2 {
                tokens.insert(ascii.clone());
            }
            ascii.clear();
            if !cjk_run.is_empty() {
                insert_cjk_bigrams(&mut tokens, &cjk_run);
                cjk_run.clear();
            }
        }
    }

    if ascii.len() >= 2 {
        tokens.insert(ascii);
    }
    if !cjk_run.is_empty() {
        insert_cjk_bigrams(&mut tokens, &cjk_run);
    }
    tokens
}

fn insert_cjk_bigrams(tokens: &mut HashSet<String>, value: &str) {
    let chars = value.chars().collect::<Vec<_>>();
    if chars.len() == 1 {
        tokens.insert(chars[0].to_string());
        return;
    }

    for window in chars.windows(2) {
        tokens.insert(window.iter().collect());
    }
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0xF900..=0xFAFF
    )
}

fn validate_prompt_memory(prompt_memory: &PromptMemory) -> Result<()> {
    ensure!(
        !prompt_memory.scope_key.trim().is_empty(),
        "scope_key must not be empty"
    );
    ensure!(
        !prompt_memory.title.trim().is_empty(),
        "title must not be empty"
    );
    ensure!(
        !prompt_memory.prompt.trim().is_empty(),
        "prompt must not be empty"
    );
    Ok(())
}

fn validate_prompt_run(prompt_run: &PromptRun) -> Result<()> {
    if let Some(seconds) = &prompt_run.duration_seconds {
        ensure!(
            (BigDecimal::from(0)..=PromptRun::max_duration_seconds()).contains(seconds),
            "duration_seconds must be between 0 and 999999999.999"
        );
    }
    ensure!(
        !prompt_run.source.trim().is_empty(),
        "source must not be empty"
    );
    ensure!(
        !prompt_run.request_text.trim().is_empty(),
        "request_text must not be empty"
    );
    Ok(())
}

fn validate_prompt_run_tag(tag: &PromptRunTag) -> Result<()> {
    ensure!(
        !tag.tag_type.trim().is_empty(),
        "tag_type must not be empty"
    );
    ensure!(
        !tag.tag_value.trim().is_empty(),
        "tag_value must not be empty"
    );
    ensure!(!tag.source.trim().is_empty(), "source must not be empty");
    ensure!(!tag.status.trim().is_empty(), "status must not be empty");
    if let Some(confidence) = tag.confidence {
        ensure!(
            (0.0..=1.0).contains(&confidence),
            "confidence must be between 0 and 1"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    mod console_routes;
    mod extraction_concurrency;
    mod extraction_sweep;
    mod global_recall;
    mod governance;
    mod sqlite;
    mod topic_boundaries;
    mod worker_timeouts;

    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };

    use anyhow::Result;
    use chrono::{Duration as ChronoDuration, Utc};
    use serde_json::json;
    use tokio::time::sleep;
    use uuid::Uuid;

    use super::*;

    #[test]
    fn job_retry_delay_is_exponential_and_capped() {
        assert_eq!(exponential_job_retry_delay_seconds(60, 1), 60);
        assert_eq!(exponential_job_retry_delay_seconds(60, 2), 120);
        assert_eq!(exponential_job_retry_delay_seconds(60, 3), 240);
        assert_eq!(exponential_job_retry_delay_seconds(60, 7), 3_600);
        assert_eq!(exponential_job_retry_delay_seconds(60, 99), 3_600);
    }

    #[derive(Default)]
    struct StoreState {
        store_calls: Vec<&'static str>,
        loaded_run_batches: Vec<Vec<Uuid>>,
        memory_topics: Vec<MemoryTopic>,
        extract_jobs: Vec<PromptMemoryExtractJob>,
        saved_tags: Vec<PromptRunTag>,
        saved_prompt_memories: Vec<PromptMemory>,
        prompt_memories: usize,
        prompt_memory_sources: Vec<PromptMemorySource>,
        saved_prompt_runs: Vec<PromptRun>,
        prompt_runs: usize,
        last_duration_seconds: Option<BigDecimal>,
        prompt_run_digest_jobs: usize,
        prompt_run_digest_job_starts: usize,
        prompt_run_digest_job_successes: usize,
        prompt_run_digest_job_failures: usize,
        prompt_run_digest_updates: usize,
        prompt_memory_lifecycle_updates: usize,
        lifecycle_projects: Vec<String>,
        last_lifecycle_status: Option<String>,
        last_lifecycle_superseded_by: Option<Uuid>,
        prompt_run_tags: usize,
        last_extract_project_scan: Option<(usize, Option<String>, u64)>,
        duplicate_extract_projects: bool,
        last_extract_job_result: Option<(String, Option<Uuid>)>,
        bound_prompt_runs: usize,
        extracted_prompt_runs: Vec<Uuid>,
        bound_prompt_run_tags: usize,
    }

    impl StoreState {
        fn pending_tagged_runs(&self) -> impl Iterator<Item = &PromptRun> {
            self.saved_prompt_runs.iter().filter(|run| {
                run.memory_extracted_at.is_none()
                    && self
                        .saved_tags
                        .iter()
                        .any(|tag| tag.prompt_run_id == run.id && tag.status == "active")
            })
        }
    }

    #[derive(Default)]
    pub(super) struct RecordingTimelineStore {
        state: Mutex<StoreState>,
        stalls: Mutex<std::collections::HashMap<&'static str, worker_timeouts::StoreStall>>,
        stalled_extract_projects: Mutex<HashSet<String>>,
        stalled_calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl TimelineWriteStore for RecordingTimelineStore {
        async fn curate_prompt_memory(
            &self,
            id: Uuid,
            patch: &crate::domain::governance::CurateMemory,
        ) -> Result<PromptMemory> {
            self.state.lock().unwrap().curate(id, patch)
        }

        async fn merge_topics(
            &self,
            request: &crate::domain::governance::MergeTopics,
        ) -> Result<crate::domain::governance::TopicMergeResult> {
            self.state.lock().unwrap().merge(request)
        }

        async fn bootstrap(&self) -> Result<()> {
            Ok(())
        }

        async fn upsert_memory_topic(&self, topic: &MemoryTopic) -> Result<()> {
            let mut state = self.state.lock().unwrap();
            if !state.memory_topics.iter().any(|item| {
                item.id == topic.id
                    || (item.project == topic.project && item.topic_key == topic.topic_key)
            }) {
                state.memory_topics.push(topic.clone());
            }
            Ok(())
        }

        async fn find_memory_topics_by_project(
            &self,
            project: &str,
            _limit: u64,
        ) -> Result<Vec<MemoryTopic>> {
            Ok(self
                .state
                .lock()
                .unwrap()
                .memory_topics
                .iter()
                .filter(|topic| topic.project == project && topic.status == "active")
                .cloned()
                .collect())
        }

        async fn find_memory_topics_for_extraction(
            &self,
            project: &str,
        ) -> Result<Vec<MemoryTopic>> {
            Ok(self
                .state
                .lock()
                .unwrap()
                .memory_topics
                .iter()
                .filter(|topic| topic.project == project)
                .cloned()
                .collect())
        }

        async fn get_prompt_memory(&self, id: Uuid) -> Result<Option<PromptMemory>> {
            Ok(self
                .state
                .lock()
                .unwrap()
                .saved_prompt_memories
                .iter()
                .find(|memory| memory.id == id)
                .cloned())
        }

        async fn insert_prompt_memory(&self, prompt_memory: &PromptMemory) -> Result<Option<Uuid>> {
            let mut state = self.state.lock().unwrap();
            if let Some(existing) = state
                .saved_prompt_memories
                .iter()
                .find(|m| m.id == prompt_memory.id)
            {
                return Ok(existing.topic_id);
            }
            let mut memory = prompt_memory.clone();
            let mut seen = HashSet::new();
            while let Some(id) = memory.topic_id {
                let Some(topic) = state
                    .memory_topics
                    .iter()
                    .find(|t| t.id == id && Some(&t.project) == memory.project.as_ref())
                else {
                    break;
                };
                if topic.status == "active" {
                    break;
                }
                ensure!(seen.insert(id), "cycle in merged topics");
                memory.topic_id = Some(serde_json::from_value(
                    topic.metadata["merged_into_topic_id"].clone(),
                )?);
            }
            let topic = memory.topic_id;
            state.saved_prompt_memories.push(memory);
            state.prompt_memories += 1;
            Ok(topic)
        }

        async fn update_prompt_memory_lifecycle(
            &self,
            _prompt_memory_id: Uuid,
            status: &str,
            _invalid_at: chrono::DateTime<Utc>,
            superseded_by: Option<Uuid>,
        ) -> Result<()> {
            let mut state = self.state.lock().unwrap();
            state.prompt_memory_lifecycle_updates += 1;
            state.last_lifecycle_status = Some(status.to_string());
            state.last_lifecycle_superseded_by = superseded_by;
            Ok(())
        }

        async fn upsert_prompt_memory_sources(
            &self,
            sources: &[PromptMemorySource],
        ) -> Result<usize> {
            let mut state = self.state.lock().unwrap();
            for source in sources {
                if !state.prompt_memory_sources.iter().any(|existing| {
                    existing.prompt_memory_id == source.prompt_memory_id
                        && existing.prompt_run_id == source.prompt_run_id
                }) {
                    state.prompt_memory_sources.push(source.clone());
                }
            }
            Ok(sources.len())
        }

        async fn insert_prompt_run(
            &self,
            prompt_run: &PromptRun,
        ) -> Result<PromptRunInsertOutcome> {
            let mut state = self.state.lock().unwrap();
            if let Some(existing) = state
                .saved_prompt_runs
                .iter()
                .find(|item| item.id == prompt_run.id)
                .cloned()
            {
                return Ok(PromptRunInsertOutcome::AlreadyExists(Box::new(existing)));
            }
            state.saved_prompt_runs.push(prompt_run.clone());
            state.prompt_runs += 1;
            state.last_duration_seconds = prompt_run.duration_seconds.clone();
            Ok(PromptRunInsertOutcome::Inserted)
        }

        async fn update_prompt_run_digest(&self, _prompt_run: &PromptRun) -> Result<()> {
            self.stall_if_requested("update_prompt_run_digest").await;
            self.state.lock().unwrap().prompt_run_digest_updates += 1;
            Ok(())
        }

        async fn bind_prompt_runs_to_prompt_memory(
            &self,
            prompt_memory_id: Uuid,
            prompt_run_ids: &[Uuid],
        ) -> Result<usize> {
            let mut state = self.state.lock().unwrap();
            state.bound_prompt_runs += prompt_run_ids.len();
            for run in &mut state.saved_prompt_runs {
                if prompt_run_ids.contains(&run.id) {
                    run.prompt_memory_id.get_or_insert(prompt_memory_id);
                }
            }
            Ok(prompt_run_ids.len())
        }

        async fn mark_prompt_runs_memory_extracted(
            &self,
            prompt_run_ids: &[Uuid],
            extracted_at: chrono::DateTime<Utc>,
        ) -> Result<usize> {
            let mut state = self.state.lock().unwrap();
            for run in &mut state.saved_prompt_runs {
                if prompt_run_ids.contains(&run.id) {
                    run.memory_extracted_at.get_or_insert(extracted_at);
                }
            }
            for run_id in prompt_run_ids {
                if !state.extracted_prompt_runs.contains(run_id) {
                    state.extracted_prompt_runs.push(*run_id);
                }
            }
            Ok(prompt_run_ids.len())
        }

        async fn upsert_prompt_run_tag(&self, tag: &PromptRunTag) -> Result<()> {
            let mut state = self.state.lock().unwrap();
            state.saved_tags.push(tag.clone());
            state.prompt_run_tags += 1;
            Ok(())
        }

        async fn bind_prompt_run_tags_to_prompt_memory(
            &self,
            _prompt_memory_id: Uuid,
            prompt_run_tag_ids: &[Uuid],
        ) -> Result<usize> {
            self.state.lock().unwrap().bound_prompt_run_tags += prompt_run_tag_ids.len();
            Ok(prompt_run_tag_ids.len())
        }

        async fn upsert_prompt_memory_extract_job(
            &self,
            job: &PromptMemoryExtractJob,
        ) -> Result<()> {
            self.stall_if_requested("upsert_prompt_memory_extract_job")
                .await;
            let mut state = self.state.lock().unwrap();
            if !state.extract_jobs.iter().any(|j| j.id == job.id) {
                state.extract_jobs.push(job.clone());
            }
            Ok(())
        }

        async fn find_terminal_prompt_memory_extract_pool_fingerprints_by_project(
            &self,
            project: &str,
        ) -> Result<HashSet<String>> {
            self.stall_if_requested(
                "find_terminal_prompt_memory_extract_pool_fingerprints_by_project",
            )
            .await;
            let stalled = self
                .stalled_extract_projects
                .lock()
                .unwrap()
                .contains(project);
            if stalled {
                std::future::pending::<()>().await;
            }
            Ok(self
                .state
                .lock()
                .unwrap()
                .extract_jobs
                .iter()
                .filter(|j| {
                    j.project == project
                        && (matches!(j.status.as_str(), "succeeded" | "dead")
                            || (j.status == "skipped"
                                && j.result_type.as_deref() != Some("backend_disabled")))
                })
                .map(|j| j.pool_fingerprint.clone())
                .collect())
        }

        async fn claim_prompt_memory_extract_job(
            &self,
            pool_fingerprint: &str,
            now: DateTime<Utc>,
            _stale_before: DateTime<Utc>,
            locked_by: &str,
        ) -> Result<Option<PromptMemoryExtractJob>> {
            self.stall_if_requested("claim_prompt_memory_extract_job")
                .await;
            let mut state = self.state.lock().unwrap();
            let job = state.extract_jobs.iter_mut().find(|j| {
                j.pool_fingerprint == pool_fingerprint
                    && j.attempt_count < j.max_attempts
                    && (matches!(j.status.as_str(), "pending" | "failed")
                        || (j.status == "skipped"
                            && j.result_type.as_deref() == Some("backend_disabled")))
                    && j.next_retry_at <= now
            });
            Ok(job.map(|j| {
                j.status = "running".into();
                j.locked_by = Some(locked_by.to_owned());
                j.locked_at = Some(now);
                j.attempt_count += 1;
                j.clone()
            }))
        }

        async fn mark_prompt_memory_extract_job_succeeded(
            &self,
            job_id: Uuid,
            result_type: &str,
            result_prompt_memory_id: Option<Uuid>,
        ) -> Result<()> {
            let mut state = self.state.lock().unwrap();
            if let Some(job) = state.extract_jobs.iter_mut().find(|j| j.id == job_id) {
                job.status = "succeeded".into();
                job.result_type = Some(result_type.into());
                job.result_prompt_memory_id = result_prompt_memory_id;
            }
            state.last_extract_job_result =
                Some((result_type.to_string(), result_prompt_memory_id));
            Ok(())
        }

        async fn mark_prompt_memory_extract_job_skipped(
            &self,
            job_id: Uuid,
            result_type: &str,
            skip_reason: &str,
            next_retry_at: DateTime<Utc>,
        ) -> Result<()> {
            let mut state = self.state.lock().unwrap();
            let job = state
                .extract_jobs
                .iter_mut()
                .find(|j| j.id == job_id)
                .unwrap();
            job.status = "skipped".into();
            job.result_type = Some(result_type.into());
            if result_type == "backend_disabled" {
                job.attempt_count = job.attempt_count.saturating_sub(1);
            }
            job.next_retry_at = next_retry_at;
            job.skip_reason = Some(skip_reason.into());
            Ok(())
        }

        async fn mark_prompt_memory_extract_job_failed(
            &self,
            job_id: Uuid,
            error: &str,
            next_retry_at: DateTime<Utc>,
        ) -> Result<()> {
            self.stall_if_requested("mark_prompt_memory_extract_job_failed")
                .await;
            let mut state = self.state.lock().unwrap();
            let job = state
                .extract_jobs
                .iter_mut()
                .find(|j| j.id == job_id)
                .unwrap();
            job.status = "failed".into();
            job.next_retry_at = next_retry_at;
            job.last_error = Some(error.into());
            Ok(())
        }

        async fn upsert_prompt_run_digest_job(&self, _job: &PromptRunDigestJob) -> Result<()> {
            self.state.lock().unwrap().prompt_run_digest_jobs += 1;
            Ok(())
        }

        async fn start_prompt_run_digest_job(
            &self,
            _job_id: Uuid,
            _locked_at: chrono::DateTime<Utc>,
            _locked_by: &str,
        ) -> Result<()> {
            self.state.lock().unwrap().prompt_run_digest_job_starts += 1;
            Ok(())
        }

        async fn claim_prompt_run_digest_jobs(
            &self,
            _limit: u64,
            _now: chrono::DateTime<Utc>,
            _stale_before: chrono::DateTime<Utc>,
            _locked_by: &str,
        ) -> Result<Vec<PromptRunDigestJob>> {
            self.stall_if_requested("claim_prompt_run_digest_jobs")
                .await;
            Ok(Vec::new())
        }

        async fn mark_prompt_run_digest_job_succeeded(&self, _job_id: Uuid) -> Result<()> {
            self.state.lock().unwrap().prompt_run_digest_job_successes += 1;
            Ok(())
        }

        async fn mark_prompt_run_digest_job_failed(
            &self,
            _job_id: Uuid,
            _error: &str,
            _next_retry_at: chrono::DateTime<Utc>,
        ) -> Result<()> {
            self.stall_if_requested("mark_prompt_run_digest_job_failed")
                .await;
            self.state.lock().unwrap().prompt_run_digest_job_failures += 1;
            Ok(())
        }

        async fn get_prompt_run(&self, prompt_run_id: Uuid) -> Result<Option<PromptRun>> {
            self.stall_if_requested("get_prompt_run").await;
            Ok(self
                .state
                .lock()
                .unwrap()
                .saved_prompt_runs
                .iter()
                .find(|item| item.id == prompt_run_id)
                .cloned())
        }

        async fn find_prompt_runs_without_active_tags(
            &self,
            _cutoff_created_at: chrono::DateTime<Utc>,
            _limit: u64,
        ) -> Result<Vec<PromptRun>> {
            self.stall_if_requested("find_prompt_runs_without_active_tags")
                .await;
            Ok(Vec::new())
        }

        async fn find_prompt_run_projects_without_prompt_memory(
            &self,
            min_selected_runs: usize,
            project_filter: Option<&str>,
            limit: u64,
            offset: u64,
        ) -> Result<Vec<String>> {
            self.stall_if_requested("find_prompt_run_projects_without_prompt_memory")
                .await;
            let mut state = self.state.lock().unwrap();
            state.last_extract_project_scan =
                Some((min_selected_runs, project_filter.map(str::to_string), limit));
            let mut counts = std::collections::BTreeMap::new();
            for run in state.pending_tagged_runs() {
                if let Some(project) = run
                    .project
                    .as_deref()
                    .filter(|p| !p.is_empty() && project_filter.is_none_or(|f| f == *p))
                {
                    *counts.entry(project).or_insert(0) += 1;
                }
            }
            let repetitions = if state.duplicate_extract_projects {
                2
            } else {
                1
            };
            Ok(counts
                .into_iter()
                .filter(|(_, count)| *count >= min_selected_runs)
                .flat_map(|(project, _)| std::iter::repeat_n(project, repetitions))
                .skip(offset as usize)
                .take(limit as usize)
                .map(str::to_owned)
                .collect())
        }

        async fn find_oldest_prompt_runs_without_prompt_memory_by_project(
            &self,
            project: &str,
            after: Option<(DateTime<Utc>, Uuid)>,
            limit: u64,
        ) -> Result<Vec<PromptRun>> {
            self.stall_if_requested("find_oldest_prompt_runs_without_prompt_memory_by_project")
                .await;
            let state = self.state.lock().unwrap();
            let mut runs: Vec<_> = state
                .pending_tagged_runs()
                .filter(|run| {
                    run.project.as_deref() == Some(project)
                        && after.is_none_or(|cursor| (run.created_at, run.id) > cursor)
                })
                .collect();
            runs.sort_by_key(|run| (run.created_at, run.id));
            Ok(runs.into_iter().take(limit as usize).cloned().collect())
        }

        async fn find_oldest_prompt_run_pool_refs_without_prompt_memory_by_project(
            &self,
            project: &str,
            after: Option<(DateTime<Utc>, Uuid)>,
            limit: u64,
        ) -> Result<Vec<PromptRunPoolRef>> {
            self.stall_if_requested(
                "find_oldest_prompt_run_pool_refs_without_prompt_memory_by_project",
            )
            .await;
            let state = self.state.lock().unwrap();
            let mut refs: Vec<_> = state
                .pending_tagged_runs()
                .filter(|run| {
                    run.project.as_deref() == Some(project)
                        && after.is_none_or(|cursor| (run.created_at, run.id) > cursor)
                })
                .map(PromptRunPoolRef::from)
                .collect();
            refs.sort_by_key(|run| (run.created_at, run.id));
            refs.truncate(limit.clamp(1, 201) as usize);
            Ok(refs)
        }

        async fn get_prompt_runs_by_ids(&self, prompt_run_ids: &[Uuid]) -> Result<Vec<PromptRun>> {
            self.stall_if_requested("get_prompt_runs_by_ids").await;
            let mut state = self.state.lock().unwrap();
            assert!(
                state
                    .extract_jobs
                    .iter()
                    .any(|job| job.status == "running" && job.pool_run_ids == prompt_run_ids),
                "full bodies must only be loaded for a successfully claimed pool"
            );
            state.loaded_run_batches.push(prompt_run_ids.to_vec());
            let mut runs: Vec<_> = state
                .saved_prompt_runs
                .iter()
                .filter(|run| prompt_run_ids.contains(&run.id))
                .cloned()
                .collect();
            runs.sort_by_key(|run| (run.created_at, run.id));
            Ok(runs)
        }

        async fn find_active_prompt_memories_by_project(
            &self,
            project: &str,
            limit: u64,
        ) -> Result<Vec<PromptMemory>> {
            self.stall_if_requested("find_active_prompt_memories_by_project")
                .await;
            Ok(self
                .state
                .lock()
                .unwrap()
                .saved_prompt_memories
                .iter()
                .filter(|m| m.project.as_deref() == Some(project) && m.status == "active")
                .take(limit as usize)
                .cloned()
                .collect())
        }

        async fn find_prompt_memory_projects_with_active_memories(
            &self,
            _limit: u64,
        ) -> Result<Vec<String>> {
            self.stall_if_requested("find_prompt_memory_projects_with_active_memories")
                .await;
            Ok(self.state.lock().unwrap().lifecycle_projects.clone())
        }

        async fn find_active_prompt_run_tags_for_runs(
            &self,
            prompt_run_ids: &[Uuid],
            _limit_per_run: u64,
        ) -> Result<Vec<PromptRunTag>> {
            self.stall_if_requested("find_active_prompt_run_tags_for_runs")
                .await;
            Ok(self
                .state
                .lock()
                .unwrap()
                .saved_tags
                .iter()
                .filter(|tag| tag.status == "active" && prompt_run_ids.contains(&tag.prompt_run_id))
                .cloned()
                .collect())
        }
    }

    struct FakePromptRunDigestGenerator;

    #[async_trait::async_trait]
    impl PromptRunDigestGenerator for FakePromptRunDigestGenerator {
        async fn generate(
            &self,
            _prompt_run: &PromptRun,
            _generated_by: &str,
        ) -> Result<PromptRunDigest> {
            Ok(PromptRunDigest {
                one_line_summary: Some("测试用 LLM digest 摘要".to_string()),
                tags: vec![
                    PromptRunDigestTag {
                        tag_type: "intent".to_string(),
                        tag_value: "implementation".to_string(),
                        label: Some("代码实现".to_string()),
                        confidence: Some(0.9),
                        evidence: Some("测试生成器固定返回".to_string()),
                    },
                    PromptRunDigestTag {
                        tag_type: "topic".to_string(),
                        tag_value: "prompt_run_digest".to_string(),
                        label: Some("Prompt Run Digest".to_string()),
                        confidence: Some(0.86),
                        evidence: Some("测试生成器固定返回".to_string()),
                    },
                    PromptRunDigestTag {
                        tag_type: "stage".to_string(),
                        tag_value: "testing".to_string(),
                        label: Some("验证测试".to_string()),
                        confidence: Some(0.8),
                        evidence: Some("测试生成器固定返回".to_string()),
                    },
                ],
                source: "llm".to_string(),
                metadata: json!({"provider": "fake"}),
            })
        }
    }

    fn memory_service_with_fake_digest(
        timeline_store: Arc<RecordingTimelineStore>,
    ) -> MemoryService {
        MemoryService::with_digest_generator(timeline_store, Arc::new(FakePromptRunDigestGenerator))
    }

    async fn wait_for_async_prompt_run_digest(timeline_store: &Arc<RecordingTimelineStore>) {
        for _ in 0..50 {
            {
                let state = timeline_store.state.lock().unwrap();
                if state.prompt_run_digest_updates > 0
                    && state.prompt_run_tags > 0
                    && state.prompt_run_digest_job_successes > 0
                {
                    return;
                }
            }
            sleep(Duration::from_millis(10)).await;
        }

        let state = timeline_store.state.lock().unwrap();
        panic!(
            "async digest did not complete, updates={}, tags={}",
            state.prompt_run_digest_updates, state.prompt_run_tags
        );
    }

    fn sample_prompt_memory(id: Uuid, scope_key: &str, title: &str, prompt: &str) -> PromptMemory {
        PromptMemory {
            id,
            topic_id: None,
            knowledge_series_id: Some(id),
            version_no: 1,
            previous_version_id: None,
            relation_type: "initial".to_string(),
            related_memory_id: None,
            environment: Some("general".to_string()),
            fact_time: Some(Utc::now()),
            verification_status: "unknown".to_string(),
            scope_key: scope_key.to_string(),
            project: Some("shrimp-memory-rs".to_string()),
            title: title.to_string(),
            prompt: prompt.to_string(),
            rationale: Some("Because".to_string()),
            remark: None,
            status: "active".to_string(),
            invalid_at: None,
            superseded_by: None,
            metadata: json!({}),
            created_at: Utc::now(),
        }
    }

    #[tokio::test]
    async fn extract_project_scan_uses_configured_minimum_and_project_filter() {
        let timeline_store = Arc::new(RecordingTimelineStore::default());
        let memory_service = MemoryService::new(timeline_store.clone());
        let config = PromptMemoryExtractJobConfig {
            min_selected_runs: 5,
            pool_size: 16,
            project_filter: Some("shrimp-memory-rs".to_string()),
            ..PromptMemoryExtractJobConfig::default()
        };

        memory_service
            .run_prompt_memory_extract_job_sweep(
                &config,
                &PromptRunDigestConfig::Disabled,
                "test-extract-scan",
            )
            .await
            .expect("scan eligible projects");

        let state = timeline_store.state.lock().unwrap();
        assert_eq!(
            state.last_extract_project_scan,
            Some((5, Some("shrimp-memory-rs".to_string()), 64))
        );
    }

    #[tokio::test]
    async fn save_prompt_memory_persists_record_only() {
        let timeline_store = Arc::new(RecordingTimelineStore::default());
        let memory_service = MemoryService::new(timeline_store.clone());

        let prompt_memory = sample_prompt_memory(Uuid::new_v4(), "scope-1", "Prompt", "Prompt content");

        memory_service
            .save_prompt_memory(prompt_memory)
            .await
            .expect("save prompt memory");

        let state = timeline_store.state.lock().unwrap();
        assert_eq!(state.prompt_memories, 1);
    }

    #[tokio::test]
    async fn save_prompt_memory_with_source_bindings_binds_unique_runs_and_tags() {
        let timeline_store = Arc::new(RecordingTimelineStore::default());
        let memory_service = MemoryService::new(timeline_store.clone());
        let source_prompt_run_id = Uuid::new_v4();
        let source_prompt_run_tag_id = Uuid::new_v4();

        let prompt_memory = sample_prompt_memory(Uuid::new_v4(), "scope-1", "Prompt", "Prompt content");

        let (_prompt_memory, binding_result) = memory_service
            .save_prompt_memory_with_source_bindings(
                prompt_memory,
                vec![source_prompt_run_id, source_prompt_run_id],
                vec![source_prompt_run_tag_id, source_prompt_run_tag_id],
                true,
            )
            .await
            .expect("save prompt memory with source bindings");

        assert!(binding_result.bind_sources);
        assert_eq!(binding_result.source_prompt_run_count, 1);
        assert_eq!(binding_result.source_prompt_run_tag_count, 1);

        let state = timeline_store.state.lock().unwrap();
        assert_eq!(state.prompt_memories, 1);
        assert_eq!(state.prompt_memory_sources.len(), 1);
        assert_eq!(state.bound_prompt_runs, 1);
        assert_eq!(state.extracted_prompt_runs, vec![source_prompt_run_id]);
        assert_eq!(state.bound_prompt_run_tags, 1);
    }

    #[tokio::test]
    async fn save_prompt_run_persists_prompt_run_and_auto_tags() {
        let timeline_store = Arc::new(RecordingTimelineStore::default());
        let memory_service = memory_service_with_fake_digest(timeline_store.clone());

        let prompt_run = PromptRun {
            id: Uuid::new_v4(),
            prompt_memory_id: None,
            source: "codex".to_string(),
            session_id: Some("session-1".to_string()),
            project: Some("shrimp-memory-rs".to_string()),
            request_text: "请帮我修复编译警告".to_string(),
            response_text: Some("我已经修复了编译警告".to_string()),
            response_summary: Some("修复了未使用导入和死代码 warning".to_string()),
            feedback: Some("效果良好".to_string()),
            outcome: Some("success".to_string()),
            duration_seconds: Some("12.345".parse().unwrap()),
            metadata: json!({ "tool": "codex" }),
            memory_extracted_at: None,
            created_at: Utc::now(),
        };

        memory_service
            .save_prompt_run(prompt_run)
            .await
            .expect("save prompt run");

        {
            let state = timeline_store.state.lock().unwrap();
            assert_eq!(state.prompt_runs, 1);
            assert_eq!(state.last_duration_seconds, Some("12.345".parse().unwrap()));
        }

        wait_for_async_prompt_run_digest(&timeline_store).await;

        let state = timeline_store.state.lock().unwrap();
        assert_eq!(state.prompt_runs, 1);
        assert_eq!(state.prompt_run_digest_jobs, 1);
        assert_eq!(state.prompt_run_digest_job_starts, 1);
        assert_eq!(state.prompt_run_digest_job_successes, 1);
        assert_eq!(state.prompt_run_digest_updates, 1);
        assert!(state.prompt_run_tags > 0);
    }

    async fn wait_for_async_prompt_run_digests(
        timeline_store: &Arc<RecordingTimelineStore>,
        expected_count: usize,
    ) {
        for _ in 0..50 {
            {
                let state = timeline_store.state.lock().unwrap();
                if state.prompt_run_digest_updates >= expected_count
                    && state.prompt_run_digest_job_successes >= expected_count
                {
                    return;
                }
            }
            sleep(Duration::from_millis(10)).await;
        }

        let state = timeline_store.state.lock().unwrap();
        panic!(
            "async digests did not reach {expected_count}, updates={}, successes={}",
            state.prompt_run_digest_updates, state.prompt_run_digest_job_successes
        );
    }

    #[tokio::test]
    async fn save_prompt_run_is_idempotent_for_duplicate_id() {
        let timeline_store = Arc::new(RecordingTimelineStore::default());
        let memory_service = memory_service_with_fake_digest(timeline_store.clone());
        let fixed_id = Uuid::new_v4();

        let original = PromptRun {
            id: fixed_id,
            prompt_memory_id: None,
            source: "codex".to_string(),
            session_id: Some("session-idem".to_string()),
            project: Some("shrimp-memory-rs".to_string()),
            request_text: "原始请求内容".to_string(),
            response_text: Some("原始回复内容".to_string()),
            response_summary: Some("原始摘要".to_string()),
            feedback: None,
            outcome: Some("success".to_string()),
            duration_seconds: Some("3.500".parse().unwrap()),
            metadata: json!({ "attempt": 1 }),
            memory_extracted_at: None,
            created_at: Utc::now(),
        };
        let mut retry_payload = original.clone();
        retry_payload.request_text = "重试请求内容".to_string();
        retry_payload.metadata = json!({ "attempt": 2 });

        let first = memory_service
            .save_prompt_run(original.clone())
            .await
            .expect("first save_prompt_run");
        wait_for_async_prompt_run_digests(&timeline_store, 1).await;

        let second = memory_service
            .save_prompt_run(retry_payload)
            .await
            .expect("second save_prompt_run should succeed idempotently");
        sleep(Duration::from_millis(30)).await;

        assert_eq!(first.id, fixed_id);
        assert_eq!(second.id, fixed_id);
        assert_eq!(second.request_text, "原始请求内容");
        assert_eq!(second.metadata, json!({ "attempt": 1 }));

        let state = timeline_store.state.lock().unwrap();
        assert_eq!(state.prompt_runs, 1);
        assert_eq!(state.saved_prompt_runs.len(), 1);
        assert_eq!(state.prompt_run_digest_jobs, 1);
        assert_eq!(state.prompt_run_digest_job_starts, 1);
        assert_eq!(state.prompt_run_digest_job_successes, 1);
        assert_eq!(state.prompt_run_digest_updates, 1);
    }

    #[tokio::test]
    async fn save_prompt_run_inserts_distinct_ids_independently() {
        let timeline_store = Arc::new(RecordingTimelineStore::default());
        let memory_service = memory_service_with_fake_digest(timeline_store.clone());

        let first = PromptRun {
            id: Uuid::new_v4(),
            prompt_memory_id: None,
            source: "codex".to_string(),
            session_id: Some("session-distinct".to_string()),
            project: Some("shrimp-memory-rs".to_string()),
            request_text: "第一条请求".to_string(),
            response_text: Some("第一条回复".to_string()),
            response_summary: None,
            feedback: None,
            outcome: Some("success".to_string()),
            duration_seconds: None,
            metadata: json!({ "seq": 1 }),
            memory_extracted_at: None,
            created_at: Utc::now(),
        };
        let second = PromptRun {
            id: Uuid::new_v4(),
            request_text: "第二条请求".to_string(),
            metadata: json!({ "seq": 2 }),
            ..first.clone()
        };

        let saved_first = memory_service
            .save_prompt_run(first.clone())
            .await
            .expect("first distinct save");
        let saved_second = memory_service
            .save_prompt_run(second.clone())
            .await
            .expect("second distinct save");

        wait_for_async_prompt_run_digests(&timeline_store, 2).await;

        assert_eq!(saved_first.id, first.id);
        assert_eq!(saved_second.id, second.id);
        let state = timeline_store.state.lock().unwrap();
        assert_eq!(state.prompt_runs, 2);
        assert_eq!(state.saved_prompt_runs.len(), 2);
        assert_eq!(state.prompt_run_digest_jobs, 2);
        assert_eq!(state.prompt_run_digest_job_successes, 2);
        assert_eq!(state.prompt_run_digest_updates, 2);
    }

    fn test_config() -> crate::config::AppConfig {
        crate::config::AppConfig {
            admin_token: None,
            app_name: "Shrimp Memory Test".to_string(),
            server_addr: "127.0.0.1:0".to_string(),
            storage: crate::config::StorageConfig::Mysql(crate::config::MysqlConfig {
                url: "mysql://user:pass@127.0.0.1:3306/test".to_string(),
            }),
            prompt_run_log_mode: crate::config::PromptRunLogMode::Compact,
            prompt_run_digest: crate::config::PromptRunDigestConfig::Disabled,
            prompt_run_digest_jobs: crate::config::PromptRunDigestJobConfig {
                enabled: false,
                interval_seconds: 60,
                batch_size: 20,
                grace_seconds: 120,
                lease_seconds: 600,
                max_attempts: 6,
            },
            prompt_memory_extract_jobs: crate::config::PromptMemoryExtractJobConfig::default(),
            prompt_memory_lifecycle_jobs: crate::config::PromptMemoryLifecycleJobConfig::default(),
        }
    }

    struct NoopTimelineReadStore;

    #[async_trait::async_trait]
    impl crate::storage::TimelineReadStore for NoopTimelineReadStore {
        async fn query(
            &self,
            _query: crate::storage::TimelineReadQuery,
        ) -> Result<crate::storage::TimelineReadResult> {
            Ok(crate::storage::TimelineReadResult::PromptRuns(Vec::new()))
        }
    }

    #[tokio::test]
    async fn mcp_memory_record_prompt_run_returns_ok_and_existing_record_on_retry() {
        let timeline_store = Arc::new(RecordingTimelineStore::default());
        let memory_service = Arc::new(memory_service_with_fake_digest(timeline_store.clone()));
        let state = Arc::new(crate::web::AppState {
            config: test_config(),
            memory_service,
            timeline_reader: Arc::new(NoopTimelineReadStore),
        });

        let registry = crate::mcp::McpToolRegistry::new();
        let fixed_id = Uuid::new_v4();

        let first_call = registry
            .call(
                state.clone(),
                "memory_record_prompt_run",
                Some(json!({
                    "id": fixed_id,
                    "source": "codex",
                    "session_id": "session-mcp-retry",
                    "project": "shrimp-memory-rs",
                    "request_text": "first payload",
                    "response_text": "first response",
                    "metadata": { "tool_call_count": 5 }
                })),
            )
            .await;
        assert_eq!(first_call.is_error, None);
        let first_structured = first_call.structured_content.expect("structured content");
        assert_eq!(first_structured["ok"], json!(true));
        assert_eq!(
            first_structured["prompt_run"]["request_text"],
            json!("first payload")
        );

        wait_for_async_prompt_run_digests(&timeline_store, 1).await;

        let retry_call = registry
            .call(
                state,
                "memory_record_prompt_run",
                Some(json!({
                    "id": fixed_id,
                    "source": "codex",
                    "session_id": "session-mcp-retry",
                    "project": "shrimp-memory-rs",
                    "request_text": "retried payload",
                    "response_text": "retried response",
                    "metadata": { "tool_call_count": 9 }
                })),
            )
            .await;
        sleep(Duration::from_millis(30)).await;

        assert_eq!(retry_call.is_error, None);
        let retry_structured = retry_call.structured_content.expect("structured content");
        assert_eq!(retry_structured["ok"], json!(true));
        assert_eq!(
            retry_structured["prompt_run"]["id"],
            json!(fixed_id.to_string())
        );
        assert_eq!(
            retry_structured["prompt_run"]["request_text"],
            json!("first payload")
        );

        let store_state = timeline_store.state.lock().unwrap();
        assert_eq!(store_state.prompt_runs, 1);
        assert_eq!(store_state.prompt_run_digest_jobs, 1);
        assert_eq!(store_state.prompt_run_digest_updates, 1);
    }

    #[tokio::test]
    async fn rejects_invalid_duration_before_persisting() {
        let timeline_store = Arc::new(RecordingTimelineStore::default());
        let service = MemoryService::new(timeline_store.clone());
        for duration in [
            "-1",
            "-0.000000000000000000001",
            "1000000000",
            "999999999.999000000000000001",
        ] {
            let request: crate::api::CreatePromptRunRequest = serde_json::from_value(json!({
                "source": "test", "request_text": "request"
            }))
            .unwrap();
            let mut run = request.into_domain();
            run.duration_seconds = Some(duration.parse().unwrap());
            assert!(service
                .save_prompt_run(run)
                .await
                .unwrap_err()
                .to_string()
                .contains("duration_seconds"));
        }
        assert_eq!(timeline_store.state.lock().unwrap().prompt_runs, 0);
    }

    #[tokio::test]
    async fn duration_is_normalized_before_persisting_and_returning() {
        let timeline_store = Arc::new(RecordingTimelineStore::default());
        let service = MemoryService::new(timeline_store.clone());
        for (input, expected) in [
            ("1.23449999999999999999999999", "1.234"),
            ("1.2345", "1.235"),
            ("999999999.999", "999999999.999"),
            ("0", "0.000"),
        ] {
            let arguments = format!(
                r#"{{"source":"test","request_text":"request","duration_seconds":{input}}}"#
            );
            let request: crate::api::CreatePromptRunRequest =
                serde_json::from_str(&arguments).unwrap();
            let result = service.save_prompt_run(request.into_domain()).await.unwrap();
            let expected: BigDecimal = expected.parse().unwrap();
            assert_eq!(result.duration_seconds.as_ref(), Some(&expected));
            assert_eq!(
                result.duration_seconds.as_ref().unwrap().fractional_digit_count(),
                3
            );
            assert_eq!(
                timeline_store
                    .state
                    .lock()
                    .unwrap()
                    .last_duration_seconds
                    .as_ref(),
                Some(&expected)
            );
        }
    }

    #[tokio::test]
    async fn save_prompt_run_tag_persists_only_tag() {
        let timeline_store = Arc::new(RecordingTimelineStore::default());
        let memory_service = MemoryService::new(timeline_store.clone());

        let tag = PromptRunTag {
            id: Uuid::new_v4(),
            prompt_run_id: Uuid::new_v4(),
            prompt_memory_id: Some(Uuid::new_v4()),
            project: Some("shrimp-memory-rs".to_string()),
            tag_type: "intent".to_string(),
            tag_value: "debugging".to_string(),
            label: Some("调试排错".to_string()),
            source: "rule".to_string(),
            confidence: Some(0.9),
            evidence: Some("request 提到报错".to_string()),
            status: "active".to_string(),
            metadata: json!({"source": "manual_test"}),
            created_at: Utc::now(),
        };

        memory_service
            .save_prompt_run_tag(tag)
            .await
            .expect("save prompt run tag");

        let state = timeline_store.state.lock().unwrap();
        assert_eq!(state.prompt_run_tags, 1);
        assert_eq!(state.prompt_runs, 0);
    }

    #[tokio::test]
    async fn four_rule_extraction_preserves_versions_parallel_conflict_and_many_to_many_sources() {
        let timeline_store = Arc::new(RecordingTimelineStore::default());
        let memory_service = MemoryService::new(timeline_store.clone());
        let now = Utc::now();
        let shared_run_id = Uuid::new_v4();
        let run_v2 = Uuid::new_v4();
        let run_conflict = Uuid::new_v4();

        let dummy_job = PromptMemoryExtractJob {
            id: Uuid::new_v4(),
            project: "shrimp-memory-rs".to_string(),
            pool_fingerprint: "fp-1".to_string(),
            pool_run_ids: vec![shared_run_id],
            pool_start_created_at: now,
            pool_end_created_at: now,
            status: "running".to_string(),
            attempt_count: 1,
            max_attempts: 6,
            next_retry_at: now,
            locked_at: Some(now),
            locked_by: Some("worker-1".to_string()),
            skip_reason: None,
            last_error: None,
            result_prompt_memory_id: None,
            result_type: None,
            metadata: json!({}),
            created_at: now,
        };

        // 1. Initial creation (30m production)
        let v1_id = Uuid::new_v4();
        let v1_candidate = PromptMemoryCandidate {
            id: v1_id,
            topic_key: Some("memory-extraction-policy".to_string()),
            topic_title: Some("Memory 提取策略".to_string()),
            topic_description: None,
            scope_key: "project/shrimp-memory-rs/memory-extraction-policy/interval".to_string(),
            project: Some("shrimp-memory-rs".to_string()),
            title: "提取频率为 30 分钟".to_string(),
            prompt: "线上当前提取间隔为 30 分钟。".to_string(),
            rationale: Some("用于核对线上配置。".to_string()),
            remark: None,
            environment: Some("production".to_string()),
            fact_time: Some(now),
            verification_status: "verified_production".to_string(),
            source_prompt_run_ids: vec![shared_run_id],
            source_prompt_run_tag_ids: vec![],
            confidence: Some(0.92),
            metadata: json!({}),
            created_at: now,
        };
        memory_service
            .apply_prompt_memory_pool_extraction(
                "worker-1",
                "shrimp-memory-rs",
                &dummy_job,
                &[],
                PromptMemoryPoolExtraction::Create(v1_candidate),
            )
            .await
            .expect("apply v1 create");

        let existing_after_v1 = timeline_store
            .state
            .lock()
            .unwrap()
            .saved_prompt_memories
            .clone();
        assert_eq!(existing_after_v1.len(), 1);
        assert_eq!(existing_after_v1[0].version_no, 1);
        assert_eq!(existing_after_v1[0].knowledge_series_id, Some(v1_id));

        // 2. Version update (30m -> 10m): MUST NOT be swallowed even with identical scope_key!
        let v2_id = Uuid::new_v4();
        let v2_candidate = PromptMemoryCandidate {
            id: v2_id,
            topic_key: Some("memory-extraction-policy".to_string()),
            topic_title: Some("Memory 提取策略".to_string()),
            topic_description: None,
            scope_key: "project/shrimp-memory-rs/memory-extraction-policy/interval".to_string(),
            project: Some("shrimp-memory-rs".to_string()),
            title: "提取频率调整为 10 分钟".to_string(),
            prompt: "线上提取间隔已从 30 分钟调整为 10 分钟。".to_string(),
            rationale: Some("配置演进。".to_string()),
            remark: None,
            environment: Some("production".to_string()),
            fact_time: Some(now + ChronoDuration::minutes(5)),
            verification_status: "verified_production".to_string(),
            source_prompt_run_ids: vec![run_v2],
            source_prompt_run_tag_ids: vec![],
            confidence: Some(0.95),
            metadata: json!({}),
            created_at: now + ChronoDuration::minutes(5),
        };
        memory_service
            .apply_prompt_memory_pool_extraction(
                "worker-1",
                "shrimp-memory-rs",
                &dummy_job,
                &existing_after_v1,
                PromptMemoryPoolExtraction::CreateVersion(PromptMemoryVersionCandidate {
                    candidate: v2_candidate.clone(),
                    target_prompt_memory_id: v1_id,
                    reason: Some("30m -> 10m".to_string()),
                    confidence: Some(0.95),
                }),
            )
            .await
            .expect("apply v2 version");

        // Retry same v2 idempotently -> should not duplicate memory or sources
        memory_service
            .apply_prompt_memory_pool_extraction(
                "worker-1",
                "shrimp-memory-rs",
                &dummy_job,
                &existing_after_v1,
                PromptMemoryPoolExtraction::CreateVersion(PromptMemoryVersionCandidate {
                    candidate: v2_candidate,
                    target_prompt_memory_id: v1_id,
                    reason: Some("30m -> 10m".to_string()),
                    confidence: Some(0.95),
                }),
            )
            .await
            .expect("retry v2 version idempotently");

        let existing_after_v2 = timeline_store
            .state
            .lock()
            .unwrap()
            .saved_prompt_memories
            .clone();
        assert_eq!(existing_after_v2.len(), 2);
        let v2 = existing_after_v2.iter().find(|m| m.id == v2_id).unwrap();
        assert_eq!(v2.version_no, 2);
        assert_eq!(v2.knowledge_series_id, Some(v1_id));
        assert_eq!(v2.previous_version_id, Some(v1_id));
        assert_eq!(v2.relation_type, "version_update");
        assert_eq!(v2.topic_id, existing_after_v1[0].topic_id);

        // 3. Parallel (local vs production) reusing shared_run_id -> many-to-many sources!
        let parallel_id = Uuid::new_v4();
        let parallel_candidate = PromptMemoryCandidate {
            id: parallel_id,
            topic_key: Some("memory-extraction-policy".to_string()),
            topic_title: Some("Memory 提取策略".to_string()),
            topic_description: None,
            scope_key: "project/shrimp-memory-rs/memory-extraction-policy/local-ab".to_string(),
            project: Some("shrimp-memory-rs".to_string()),
            title: "本地 A/B 回放频率设为 15 秒".to_string(),
            prompt: "本地 A/B 新库通过环境变量把扫描间隔调为 15 秒，不影响线上配置。".to_string(),
            rationale: None,
            remark: None,
            environment: Some("local".to_string()),
            fact_time: Some(now + ChronoDuration::minutes(10)),
            verification_status: "verified_local".to_string(),
            source_prompt_run_ids: vec![shared_run_id],
            source_prompt_run_tag_ids: vec![],
            confidence: Some(0.9),
            metadata: json!({}),
            created_at: now + ChronoDuration::minutes(10),
        };
        memory_service
            .apply_prompt_memory_pool_extraction(
                "worker-1",
                "shrimp-memory-rs",
                &dummy_job,
                &existing_after_v2,
                PromptMemoryPoolExtraction::CreateParallel(PromptMemoryParallelCandidate {
                    candidate: parallel_candidate,
                    related_prompt_memory_id: Some(v2_id),
                    reason: Some("本地与线上配置并列共存".to_string()),
                    confidence: Some(0.9),
                }),
            )
            .await
            .expect("apply parallel");

        // 4. Conflict
        let conflict_id = Uuid::new_v4();
        let conflict_candidate = PromptMemoryCandidate {
            id: conflict_id,
            topic_key: Some("memory-extraction-policy".to_string()),
            topic_title: Some("Memory 提取策略".to_string()),
            topic_description: None,
            scope_key: "project/shrimp-memory-rs/memory-extraction-policy/interval-conflict"
                .to_string(),
            project: Some("shrimp-memory-rs".to_string()),
            title: "线上实际仍是 30 分钟（待核对）".to_string(),
            prompt: "线上容器疑似未重建，实际仍按 30 分钟扫描。".to_string(),
            rationale: None,
            remark: None,
            environment: Some("production".to_string()),
            fact_time: Some(now + ChronoDuration::minutes(12)),
            verification_status: "deployed_unverified".to_string(),
            source_prompt_run_ids: vec![run_conflict],
            source_prompt_run_tag_ids: vec![],
            confidence: Some(0.74),
            metadata: json!({}),
            created_at: now + ChronoDuration::minutes(12),
        };
        memory_service
            .apply_prompt_memory_pool_extraction(
                "worker-1",
                "shrimp-memory-rs",
                &dummy_job,
                &existing_after_v2,
                PromptMemoryPoolExtraction::CreateConflict(PromptMemoryConflictCandidate {
                    candidate: conflict_candidate,
                    target_prompt_memory_id: v2_id,
                    reason: Some("与 v2 线上 10 分钟结论冲突，保留双方".to_string()),
                    confidence: Some(0.74),
                }),
            )
            .await
            .expect("apply conflict");

        let state = timeline_store.state.lock().unwrap();
        assert_eq!(state.saved_prompt_memories.len(), 4);
        assert_eq!(state.memory_topics.len(), 1);
        // shared_run_id supports BOTH v1 and parallel (many-to-many!)
        let shared_links = state
            .prompt_memory_sources
            .iter()
            .filter(|source| source.prompt_run_id == shared_run_id)
            .count();
        assert_eq!(shared_links, 2);
        let conflict_mem = state
            .saved_prompt_memories
            .iter()
            .find(|m| m.id == conflict_id)
            .unwrap();
        assert_eq!(conflict_mem.relation_type, "conflict");
        assert_eq!(conflict_mem.related_memory_id, Some(v2_id));
    }

    #[test]
    fn lifecycle_candidate_selection_finds_similar_active_memories() {
        let base_time = Utc::now();
        let first_id = Uuid::new_v4();
        let second_id = Uuid::new_v4();
        let mut first = sample_prompt_memory(
            first_id,
            "project/shrimp-memory-rs/architecture/prompt-memory-modeling",
            "Prompt Memory 与 Prompt Run 的概念区分",
            "prompt_memory 是长期开发上下文，prompt_run 是具体执行日志。",
        );
        first.created_at = base_time;
        let mut second = sample_prompt_memory(
            second_id,
            "project/shrimp-memory-rs/data-model/prompt-run-memory-relation",
            "Prompt Run 与 Prompt Memory 的关联模型",
            "prompt_memory 是可复用资产，prompt_run 是执行实例日志，两者通过绑定关系关联。",
        );
        second.created_at = base_time + ChronoDuration::seconds(1);

        let selection = select_prompt_memory_lifecycle_candidate(&[first, second], 3)
            .expect("similar prompt memories should be selected");

        assert_eq!(selection.candidate.id, second_id);
        assert_eq!(selection.similar_prompt_memories.len(), 1);
        assert_eq!(selection.similar_prompt_memories[0].id, first_id);
        assert!(selection.service_score >= 0.18);
    }

    #[tokio::test]
    async fn lifecycle_deprecate_existing_marks_old_memory_without_replacement() {
        let timeline_store = Arc::new(RecordingTimelineStore::default());
        let memory_service = MemoryService::new(timeline_store.clone());
        let base_time = Utc::now();
        let old_id = Uuid::new_v4();
        let new_id = Uuid::new_v4();
        let mut old_memory = sample_prompt_memory(
            old_id,
            "project/shrimp-memory-rs/integration/http-api",
            "HTTP API 集成方式",
            "外部客户端通过 REST API 写入和查询 prompt memories。",
        );
        old_memory.created_at = base_time;
        let mut candidate = sample_prompt_memory(
            new_id,
            "project/shrimp-memory-rs/architecture/mcp-only",
            "MCP-only 暴露面",
            "当前对外能力统一走 MCP，REST/Web 路由不再作为公开入口。",
        );
        candidate.created_at = base_time + ChronoDuration::seconds(1);
        let selection = PromptMemoryLifecycleSelection {
            candidate,
            similar_prompt_memories: vec![old_memory],
            service_score: 0.5,
        };
        let decision = PromptMemoryLifecycleDecision {
            decision: "deprecate_existing".to_string(),
            target_prompt_memory_id: Some(old_id),
            superseded_by_prompt_memory_id: None,
            reason: Some("旧记忆仍描述 REST API 入口，但当前项目已经切到 MCP-only。".to_string()),
            confidence: Some(0.91),
        };

        memory_service
            .apply_prompt_memory_lifecycle_decision(
                decision,
                &selection,
                0.8,
                "test-worker",
                "shrimp-memory-rs",
            )
            .await
            .expect("apply lifecycle decision");

        let state = timeline_store.state.lock().unwrap();
        assert_eq!(state.prompt_memory_lifecycle_updates, 1);
        assert_eq!(state.last_lifecycle_status.as_deref(), Some("deprecated"));
        assert_eq!(state.last_lifecycle_superseded_by, None);
    }
}
