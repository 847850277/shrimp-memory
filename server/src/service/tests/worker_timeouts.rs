use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::time::Instant;

use super::extraction_sweep::{seed_runs, select_theme, MockExtractor};

#[derive(Clone, Copy)]
pub(super) enum StoreStall {
    Forever,
    Delay(Duration),
}

struct ActiveCall<'a>(&'a AtomicUsize);

impl Drop for ActiveCall<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl RecordingTimelineStore {
    pub(super) async fn stall_if_requested(&self, operation: &'static str) {
        self.state.lock().unwrap().store_calls.push(operation);
        let stall = self.stalls.lock().unwrap().get(operation).copied();
        if let Some(stall) = stall {
            self.stalled_calls.fetch_add(1, Ordering::SeqCst);
            let _active = ActiveCall(&self.stalled_calls);
            match stall {
                StoreStall::Forever => std::future::pending::<()>().await,
                StoreStall::Delay(delay) => sleep(delay).await,
            }
        }
    }
}

struct SlowExtractor {
    llm_timeout: Duration,
    delay: Duration,
}

#[async_trait::async_trait]
impl PromptMemoryPoolExtractor for SlowExtractor {
    fn is_enabled(&self) -> bool {
        true
    }

    fn llm_timeout(&self) -> Duration {
        self.llm_timeout
    }

    async fn extract(
        &self,
        _: &PromptMemoryExtractJobConfig,
        runs: &[PromptRun],
        tags: &[PromptRunTag],
        _: &[PromptMemory],
    ) -> Result<Option<PromptMemoryPoolExtraction>> {
        sleep(self.delay).await;
        select_theme(runs, tags, "request")
    }
}

#[tokio::test(start_paused = true)]
async fn extract_job_budget_scales_with_llm_timeout_and_allows_long_healthy_reasoning() {
    let store = Arc::new(RecordingTimelineStore::default());
    seed_runs(&store, "project", 3);
    let service = MemoryService::new(store.clone());
    let config = PromptMemoryExtractJobConfig::default();
    let mut extractor = SlowExtractor {
        llm_timeout: Duration::from_secs(360),
        delay: Duration::from_secs(1_801),
    };
    let start = Instant::now();
    let error = service
        .run_prompt_memory_extract_job_sweep(&config, &extractor, "llm-budget-test")
        .await
        .unwrap_err();
    assert_timeout(
        &error,
        "process_claimed_prompt_memory_extract_job",
        start.elapsed(),
        1_800,
    );
    {
        let mut state = store.state.lock().unwrap();
        assert_eq!(state.extract_jobs[0].status, "failed");
        state.extract_jobs[0].next_retry_at = Utc::now() - ChronoDuration::seconds(1);
    }
    extractor.delay = Duration::from_secs(1_200);
    service
        .run_prompt_memory_extract_job_sweep(&config, &extractor, "llm-budget-test")
        .await
        .unwrap();
    assert_eq!(
        store.state.lock().unwrap().extract_jobs[0].status,
        "succeeded"
    );
}

#[tokio::test(start_paused = true)]
async fn digest_execution_and_failure_writeback_are_bounded_and_recover() {
    for stall_writeback in [false, true] {
        let store = Arc::new(RecordingTimelineStore::default());
        seed_runs(&store, "project", 3);
        let run = store.state.lock().unwrap().saved_prompt_runs[0].clone();
        let job = build_prompt_run_digest_job(&run, "digest-test", 3, Utc::now());
        let service = MemoryService::with_digest_generator(
            store.clone(),
            Arc::new(FakePromptRunDigestGenerator),
        );
        store
            .stalls
            .lock()
            .unwrap()
            .insert("update_prompt_run_digest", StoreStall::Forever);
        if stall_writeback {
            store
                .stalls
                .lock()
                .unwrap()
                .insert("mark_prompt_run_digest_job_failed", StoreStall::Forever);
        }
        let start = Instant::now();
        let error = service
            .process_claimed_prompt_run_digest_job(run.clone(), job.clone(), "digest-test")
            .await
            .unwrap_err();
        assert_timeout(
            &error,
            "process_claimed_prompt_run_digest_job",
            start.elapsed(),
            if stall_writeback { 720 } else { 600 },
        );
        if stall_writeback {
            assert!(format!("{error:#}").contains("mark_prompt_run_digest_job_failed"));
        } else {
            assert_eq!(
                store.state.lock().unwrap().prompt_run_digest_job_failures,
                1
            );
        }
        assert_eq!(store.stalled_calls.load(Ordering::SeqCst), 0);
        store.stalls.lock().unwrap().clear();
        service
            .process_claimed_prompt_run_digest_job(run, job, "digest-test")
            .await
            .unwrap();
        assert_eq!(
            store.state.lock().unwrap().prompt_run_digest_job_successes,
            1
        );
    }
}

fn assert_timeout(error: &anyhow::Error, operation: &str, elapsed: Duration, seconds: u64) {
    let message = format!("{error:#}");
    assert!(error.is::<tokio::time::error::Elapsed>(), "{message}");
    assert!(message.contains(operation), "{message}");
    assert!(message.contains("timed out"), "{message}");
    assert_eq!(elapsed, Duration::from_secs(seconds));
}

#[tokio::test(start_paused = true)]
async fn extract_scan_and_each_claim_db_call_timeout_then_next_sweep_succeeds() {
    for (operation, seconds) in [
        ("find_prompt_run_projects_without_prompt_memory", 120),
        (
            "find_oldest_prompt_run_pool_refs_without_prompt_memory_by_project",
            120,
        ),
        (
            "find_terminal_prompt_memory_extract_pool_fingerprints_by_project",
            120,
        ),
        ("upsert_prompt_memory_extract_job", 120),
        ("claim_prompt_memory_extract_job", 120),
        ("get_prompt_runs_by_ids", 120),
    ] {
        let store = Arc::new(RecordingTimelineStore::default());
        let ids = seed_runs(&store, "timeout-project", 3);
        store
            .stalls
            .lock()
            .unwrap()
            .insert(operation, StoreStall::Forever);
        let service = MemoryService::new(store.clone());
        let config = PromptMemoryExtractJobConfig {
            full_sweep: true,
            ..Default::default()
        };
        let extractor = MockExtractor(|runs: &[PromptRun], tags: &[PromptRunTag]| {
            select_theme(runs, tags, "request")
        });
        let start = Instant::now();
        let error = service
            .run_prompt_memory_extract_job_sweep(&config, &extractor, "recovery-test")
            .await
            .unwrap_err();
        let project_scan = operation == "find_prompt_run_projects_without_prompt_memory";
        let context = if project_scan {
            "pending_extract_projects"
        } else if operation != "get_prompt_runs_by_ids" {
            "claim_next_extract_pool"
        } else {
            operation
        };
        assert_timeout(&error, context, start.elapsed(), seconds);
        assert!(format!("{error:#}").contains("recovery-test"));
        if operation == "get_prompt_runs_by_ids" {
            assert!(format!("{error:#}").contains("timeout-project"));
        }
        assert_eq!(
            store.stalled_calls.load(Ordering::SeqCst),
            0,
            "future must be dropped"
        );
        store.stalls.lock().unwrap().clear();
        if operation == "get_prompt_runs_by_ids" {
            let mut state = store.state.lock().unwrap();
            assert_eq!(state.extract_jobs[0].status, "failed");
            state.extract_jobs[0].next_retry_at = Utc::now() - ChronoDuration::seconds(1);
        }
        service
            .run_prompt_memory_extract_job_sweep(&config, &extractor, "recovery-test")
            .await
            .unwrap();
        let state = store.state.lock().unwrap();
        assert_eq!(state.extracted_prompt_runs, ids);
        assert_eq!(state.extract_jobs[0].status, "succeeded");
    }
}

#[tokio::test(start_paused = true)]
async fn extraction_original_read_can_take_longer_than_the_old_thirty_second_budget() {
    let store = Arc::new(RecordingTimelineStore::default());
    let ids = seed_runs(&store, "large-originals", 3);
    store.stalls.lock().unwrap().insert(
        "get_prompt_runs_by_ids",
        StoreStall::Delay(Duration::from_secs(90)),
    );
    let service = MemoryService::new(store.clone());
    let extractor = MockExtractor(|runs: &[PromptRun], tags: &[PromptRunTag]| {
        select_theme(runs, tags, "request")
    });
    let start = Instant::now();
    service
        .run_prompt_memory_extract_job_sweep(&Default::default(), &extractor, "large-read-test")
        .await
        .unwrap();
    assert_eq!(start.elapsed(), Duration::from_secs(90));
    let state = store.state.lock().unwrap();
    assert_eq!(state.extracted_prompt_runs, ids);
    assert_eq!(state.extract_jobs[0].status, "succeeded");
    assert_eq!(state.extract_jobs[0].attempt_count, 1);
}

#[tokio::test(start_paused = true)]
async fn aggregate_claim_deadline_bounds_many_individually_healthy_db_calls() {
    let store = Arc::new(RecordingTimelineStore::default());
    store.stalls.lock().unwrap().insert(
        "find_oldest_prompt_run_pool_refs_without_prompt_memory_by_project",
        StoreStall::Delay(Duration::from_secs(25)),
    );
    let service = MemoryService::new(store.clone());
    let projects = (0..10).map(|n| format!("empty-{n}")).collect::<Vec<_>>();
    let start = Instant::now();
    let error = service
        .claim_next_extract_pool(
            &Default::default(),
            "claim-budget-test",
            &mut crate::service::extraction_sweep::ExtractSweep::new(projects),
            llm_job_timeout(Duration::ZERO),
        )
        .await
        .unwrap_err();
    assert_timeout(&error, "claim_next_extract_pool", start.elapsed(), 120);
    assert_eq!(store.stalled_calls.load(Ordering::SeqCst), 0);
    store.stalls.lock().unwrap().clear();
    let ids = seed_runs(&store, "recovered", 3);
    let job = service
        .claim_next_extract_pool(
            &Default::default(),
            "claim-budget-test",
            &mut crate::service::extraction_sweep::ExtractSweep::new(vec!["recovered".into()]),
            llm_job_timeout(Duration::ZERO),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(job.pool_run_ids, ids);
    assert!(store.state.lock().unwrap().loaded_run_batches.is_empty());
}

#[tokio::test(start_paused = true)]
async fn stalled_extract_job_is_failed_and_retries_successfully_next_sweep() {
    for full_sweep in [false, true] {
        let store = Arc::new(RecordingTimelineStore::default());
        let ids = seed_runs(&store, "project", 3);
        store
            .stalls
            .lock()
            .unwrap()
            .insert("find_active_prompt_run_tags_for_runs", StoreStall::Forever);
        let service = MemoryService::new(store.clone());
        let config = PromptMemoryExtractJobConfig {
            full_sweep,
            ..Default::default()
        };
        let extractor = MockExtractor(|runs: &[PromptRun], tags: &[PromptRunTag]| {
            select_theme(runs, tags, "request")
        });
        let start = Instant::now();
        let error = service
            .run_prompt_memory_extract_job_sweep(&config, &extractor, "job-test")
            .await
            .unwrap_err();
        assert_timeout(
            &error,
            "process_claimed_prompt_memory_extract_job",
            start.elapsed(),
            600,
        );
        assert_eq!(store.stalled_calls.load(Ordering::SeqCst), 0);
        {
            let mut state = store.state.lock().unwrap();
            let job = &mut state.extract_jobs[0];
            assert_eq!(job.status, "failed");
            assert!(job
                .last_error
                .as_deref()
                .unwrap()
                .contains("timed out after 600s"));
            assert!(format!("{error:#}").contains(&job.id.to_string()));
            // Retry timestamps use UTC, which Tokio's paused clock does not advance.
            job.next_retry_at = Utc::now() - ChronoDuration::seconds(1);
        }
        store.stalls.lock().unwrap().clear();
        service
            .run_prompt_memory_extract_job_sweep(&config, &extractor, "job-test")
            .await
            .unwrap();
        let state = store.state.lock().unwrap();
        assert_eq!(state.extracted_prompt_runs, ids);
        assert_eq!(state.extract_jobs[0].status, "succeeded");
        assert_eq!(state.extract_jobs[0].attempt_count, 2);
    }
}

#[tokio::test(start_paused = true)]
async fn extract_failure_writeback_is_bounded_and_preserves_original_timeout() {
    let store = Arc::new(RecordingTimelineStore::default());
    seed_runs(&store, "project", 3);
    for operation in [
        "find_active_prompt_run_tags_for_runs",
        "mark_prompt_memory_extract_job_failed",
    ] {
        store
            .stalls
            .lock()
            .unwrap()
            .insert(operation, StoreStall::Forever);
    }
    let service = MemoryService::new(store.clone());
    let extractor = MockExtractor(|_: &[PromptRun], _: &[PromptRunTag]| unreachable!());
    let start = Instant::now();
    let error = service
        .run_prompt_memory_extract_job_sweep(&Default::default(), &extractor, "writeback-test")
        .await
        .unwrap_err();
    assert_timeout(
        &error,
        "mark_prompt_memory_extract_job_failed",
        start.elapsed(),
        720,
    );
    let message = format!("{error:#}");
    assert!(message.contains("process_claimed_prompt_memory_extract_job"));
    assert!(message.contains("600s") && message.contains("120s"));
    assert_eq!(store.stalled_calls.load(Ordering::SeqCst), 0);
    store.stalls.lock().unwrap().clear();
    // The inaccessible job remains leased; unrelated work must still progress.
    seed_runs(&store, "other-project", 3);
    let recovered = MockExtractor(|runs: &[PromptRun], tags: &[PromptRunTag]| {
        select_theme(runs, tags, "request")
    });
    service
        .run_prompt_memory_extract_job_sweep(&Default::default(), &recovered, "writeback-test")
        .await
        .unwrap();
    assert_eq!(store.state.lock().unwrap().extracted_prompt_runs.len(), 3);
}

#[tokio::test(start_paused = true)]
async fn actual_extract_worker_continues_on_next_tick_after_scan_timeout() {
    let store = Arc::new(RecordingTimelineStore::default());
    seed_runs(&store, "project", 3);
    store.stalls.lock().unwrap().insert(
        "find_prompt_run_projects_without_prompt_memory",
        StoreStall::Forever,
    );
    let service = MemoryService::new(store.clone());
    let task = tokio::spawn(async move {
        service
            .run_prompt_memory_extract_job_worker(
                PromptMemoryExtractJobConfig {
                    interval_seconds: 5,
                    full_sweep: true,
                    ..Default::default()
                },
                PromptRunDigestConfig::Disabled,
            )
            .await;
    });
    tokio::task::yield_now().await;
    assert_eq!(store.stalled_calls.load(Ordering::SeqCst), 1);
    tokio::time::advance(Duration::from_secs(120)).await;
    tokio::task::yield_now().await;
    assert_eq!(store.stalled_calls.load(Ordering::SeqCst), 0);
    assert!(!task.is_finished());
    store.stalls.lock().unwrap().clear();
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::task::yield_now().await;
    {
        let state = store.state.lock().unwrap();
        assert_eq!(state.extract_jobs.len(), 1);
        assert_eq!(
            state.extract_jobs[0].result_type.as_deref(),
            Some("backend_disabled")
        );
    }
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

#[tokio::test(start_paused = true)]
async fn digest_and_lifecycle_sweeps_recover_after_stalled_store_calls() {
    let store = Arc::new(RecordingTimelineStore::default());
    let service = MemoryService::new(store.clone());
    let digest_config = test_config().prompt_run_digest_jobs;
    for (operation, seconds) in [
        ("find_prompt_runs_without_active_tags", 120),
        ("claim_prompt_run_digest_jobs", 120),
    ] {
        store
            .stalls
            .lock()
            .unwrap()
            .insert(operation, StoreStall::Forever);
        let start = Instant::now();
        let error = service
            .run_prompt_run_digest_job_sweep(&digest_config, "digest-test")
            .await
            .unwrap_err();
        assert_timeout(&error, operation, start.elapsed(), seconds);
        assert_eq!(store.stalled_calls.load(Ordering::SeqCst), 0);
        store.stalls.lock().unwrap().clear();
        service
            .run_prompt_run_digest_job_sweep(&digest_config, "digest-test")
            .await
            .unwrap();
    }
    store.stalls.lock().unwrap().insert(
        "find_prompt_memory_projects_with_active_memories",
        StoreStall::Forever,
    );
    let start = Instant::now();
    let error = service
        .run_prompt_memory_lifecycle_job_sweep(
            &Default::default(),
            &PromptRunDigestConfig::Disabled,
            "lifecycle-test",
        )
        .await
        .unwrap_err();
    assert_timeout(
        &error,
        "find_prompt_memory_projects_with_active_memories",
        start.elapsed(),
        120,
    );
    assert_eq!(store.stalled_calls.load(Ordering::SeqCst), 0);
    store.stalls.lock().unwrap().clear();
    service
        .run_prompt_memory_lifecycle_job_sweep(
            &Default::default(),
            &PromptRunDigestConfig::Disabled,
            "lifecycle-test",
        )
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn lifecycle_sweep_deadline_bounds_many_individually_healthy_db_calls() {
    let store = Arc::new(RecordingTimelineStore::default());
    store.state.lock().unwrap().lifecycle_projects =
        (0..40).map(|n| format!("project-{n}")).collect();
    store.stalls.lock().unwrap().insert(
        "find_active_prompt_memories_by_project",
        StoreStall::Delay(Duration::from_secs(25)),
    );
    let service = MemoryService::new(store.clone());
    let start = Instant::now();
    let error = service
        .run_prompt_memory_lifecycle_job_sweep(
            &Default::default(),
            &PromptRunDigestConfig::Disabled,
            "lifecycle-budget-test",
        )
        .await
        .unwrap_err();
    assert_timeout(
        &error,
        "run_prompt_memory_lifecycle_job_sweep",
        start.elapsed(),
        720,
    );
    assert_eq!(store.stalled_calls.load(Ordering::SeqCst), 0);
    store.stalls.lock().unwrap().clear();
    service
        .run_prompt_memory_lifecycle_job_sweep(
            &Default::default(),
            &PromptRunDigestConfig::Disabled,
            "lifecycle-budget-test",
        )
        .await
        .unwrap();
}

#[test]
fn production_extractors_expose_configured_llm_budget() {
    use crate::config::{LlmDigestConfig, LlmProvider, PromptRunLogMode};
    for seconds in [120, 360] {
        let llm = LlmDigestConfig {
            provider: LlmProvider::OpenAi,
            api_key: String::new(),
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "test".into(),
            max_tokens: 100,
            temperature: 0.0,
            timeout_seconds: seconds,
            log_mode: PromptRunLogMode::Compact,
            request_limits: Default::default(),
        };
        for config in [
            PromptRunDigestConfig::OpenAi(llm.clone()),
            PromptRunDigestConfig::Vertex(llm.clone()),
            PromptRunDigestConfig::Aiping(llm),
        ] {
            assert_eq!(config.llm_timeout(), Duration::from_secs(seconds));
            assert_eq!(
                llm_job_timeout(config.llm_timeout()).as_secs(),
                (seconds * 5).max(600)
            );
        }
    }
}
