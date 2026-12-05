use super::{
    extraction_sweep::{seed_runs, select_theme},
    worker_timeouts::StoreStall,
    *,
};
use tokio::time::Instant;

#[derive(Default)]
struct Activity {
    active: usize,
    peak: usize,
    projects: HashMap<String, (usize, usize)>, // (active, peak)
    completed: HashMap<String, Instant>,
}

struct ActiveExtraction<'a> {
    activity: &'a Mutex<Activity>,
    project: String,
}

impl Drop for ActiveExtraction<'_> {
    fn drop(&mut self) {
        let mut activity = self.activity.lock().unwrap();
        activity.active -= 1;
        activity.projects.get_mut(&self.project).unwrap().0 -= 1;
    }
}

#[derive(Clone, Copy)]
enum Failure {
    Error,
    Timeout,
}

#[derive(Default)]
struct ObservedExtractor {
    activity: Mutex<Activity>,
    failure: Option<Failure>,
}

impl ObservedExtractor {
    fn assert_idle_and_serial(&self, expected_peak: usize) {
        let activity = self.activity.lock().unwrap();
        assert_eq!(
            activity.active, 0,
            "cancelled/failed calls must release their slot"
        );
        assert_eq!(activity.peak, expected_peak);
        assert!(activity
            .projects
            .values()
            .all(|&(active, peak)| active == 0 && peak == 1));
    }
}

#[async_trait::async_trait]
impl PromptMemoryPoolExtractor for ObservedExtractor {
    fn is_enabled(&self) -> bool {
        true
    }

    async fn extract(
        &self,
        _: &PromptMemoryExtractJobConfig,
        runs: &[PromptRun],
        tags: &[PromptRunTag],
        _: &[MemoryTopic],
        memories: &[PromptMemory],
    ) -> Result<Option<PromptMemoryPoolExtraction>> {
        let project = runs[0].project.as_deref().unwrap();
        {
            let mut activity = self.activity.lock().unwrap();
            activity.active += 1;
            activity.peak = activity.peak.max(activity.active);
            let (active, peak) = activity.projects.entry(project.into()).or_default();
            *active += 1;
            *peak = (*peak).max(*active);
        }
        let _active = ActiveExtraction {
            activity: &self.activity,
            project: project.into(),
        };
        // Yield while the project's snapshot is in use. A duplicate project task
        // would observe the same head here and create a duplicate version number.
        sleep(Duration::from_millis(10)).await;
        if project == "a-failing" {
            match self.failure {
                Some(Failure::Error) => anyhow::bail!("injected project error"),
                Some(Failure::Timeout) => std::future::pending::<()>().await,
                None => {}
            }
        }
        if project == "b-slow" && self.failure.is_some() {
            sleep(Duration::from_secs(500)).await;
        }
        let Some(PromptMemoryPoolExtraction::Create(mut candidate)) =
            select_theme(runs, tags, "request")?
        else {
            anyhow::bail!("expected a complete three-run theme");
        };
        let head = memories.iter().max_by_key(|memory| memory.version_no);
        let version = head.map_or(1, |memory| memory.version_no + 1);
        candidate.title = format!("提取间隔第 {version} 版");
        candidate.prompt = format!("项目提取间隔更新为 {version} 分钟。");
        self.activity
            .lock()
            .unwrap()
            .completed
            .insert(project.into(), Instant::now());
        Ok(Some(match head {
            Some(head) => PromptMemoryPoolExtraction::CreateVersion(PromptMemoryVersionCandidate {
                candidate,
                target_prompt_memory_id: head.id,
                reason: Some("同项目配置演进".into()),
                confidence: None,
            }),
            None => PromptMemoryPoolExtraction::Create(candidate),
        }))
    }
}

fn config(concurrency: usize, full_sweep: bool) -> PromptMemoryExtractJobConfig {
    PromptMemoryExtractJobConfig {
        concurrency,
        full_sweep,
        pool_size: 3,
        ..Default::default()
    }
}

fn assert_version_chain(memories: &[PromptMemory], project: &str, count: usize) {
    let mut chain: Vec<_> = memories
        .iter()
        .filter(|m| m.project.as_deref() == Some(project))
        .collect();
    chain.sort_by_key(|m| m.version_no);
    assert_eq!(chain.len(), count, "{project}");
    for (index, memory) in chain.iter().enumerate() {
        assert_eq!(memory.version_no, (index + 1) as u32);
        assert_eq!(memory.knowledge_series_id, Some(chain[0].id));
        assert_eq!(memory.topic_id, chain[0].topic_id);
        assert_eq!(
            memory.previous_version_id,
            index.checked_sub(1).map(|i| chain[i].id)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn worker_warns_once_only_when_the_shared_llm_limit_is_too_small() {
    use crate::config::{LlmDigestConfig, LlmProvider, LlmRequestLimits, PromptRunLogMode};

    #[derive(Clone)]
    struct LogBuffer(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for LogBuffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    for (concurrency, llm_concurrency, expected) in [
        (1, 1, false),
        (2, 1, true),
        (3, 2, true),
        (3, 3, false),
        (2, 4, false),
    ] {
        let buffer = LogBuffer(Arc::new(Mutex::new(Vec::new())));
        let writer = buffer.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let _subscriber = tracing::subscriber::set_default(subscriber);
        let llm = PromptRunDigestConfig::OpenAi(LlmDigestConfig {
            provider: LlmProvider::OpenAi,
            api_key: String::new(),
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "test".into(),
            max_tokens: 100,
            temperature: 0.0,
            timeout_seconds: 120,
            log_mode: PromptRunLogMode::Compact,
            request_limits: LlmRequestLimits {
                max_concurrency: llm_concurrency,
                ..Default::default()
            },
        });
        let service = MemoryService::new(Arc::new(RecordingTimelineStore::default()));
        // No pending projects: poll startup and one empty tick, then cancel the
        // periodic loop without issuing any network request.
        assert!(tokio::time::timeout(
            Duration::from_millis(1),
            service.run_prompt_memory_extract_job_worker(config(concurrency, true), llm),
        )
        .await
        .is_err());
        let logs = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        assert_eq!(
            logs.contains("PROMPT_MEMORY_EXTRACT_CONCURRENCY"),
            expected,
            "{logs}"
        );
        assert_eq!(logs.lines().count(), usize::from(expected), "{logs}");
        if expected {
            assert!(logs.contains("LLM_MAX_CONCURRENCY") && logs.contains("shared LLM semaphore"));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn full_sweep_really_runs_in_parallel_and_deduplicates_projects_with_serial_versions() {
    for concurrency in [1, 2, 3, 16] {
        let store = Arc::new(RecordingTimelineStore::default());
        store.state.lock().unwrap().duplicate_extract_projects = true;
        for project in 0..7 {
            seed_runs(&store, &format!("project-{project}"), 12);
        }
        let extractor = ObservedExtractor::default();
        MemoryService::new(store.clone())
            .run_prompt_memory_extract_job_sweep(
                &config(concurrency, true),
                &extractor,
                "parallel-test",
            )
            .await
            .unwrap();
        extractor.assert_idle_and_serial(concurrency.min(7));
        let state = store.state.lock().unwrap();
        assert_eq!(state.extracted_prompt_runs.len(), 7 * 12);
        assert_eq!(state.extract_jobs.len(), 7 * 4);
        assert!(state
            .extract_jobs
            .iter()
            .all(|j| j.status == "succeeded" && j.attempt_count == 1));
        let workers: HashSet<_> = state
            .extract_jobs
            .iter()
            .map(|j| j.locked_by.as_deref().unwrap())
            .collect();
        assert_eq!(workers.len(), concurrency.min(7));
        assert!(workers
            .iter()
            .all(|id| id.starts_with("parallel-test-slot-")));
        for project in 0..7 {
            assert_version_chain(
                &state.saved_prompt_memories,
                &format!("project-{project}"),
                4,
            );
        }
        // One terminal-cache load per unique project; rewinds stay local and
        // bounded even though other project cursors advance concurrently.
        assert_eq!(
            state
                .store_calls
                .iter()
                .filter(
                    |&&op| op == "find_terminal_prompt_memory_extract_pool_fingerprints_by_project"
                )
                .count(),
            7
        );
        assert!(
            state
                .store_calls
                .iter()
                .filter(|&&op| op
                    == "find_oldest_prompt_run_pool_refs_without_prompt_memory_by_project")
                .count()
                <= 7 * (4 + 1)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn high_concurrency_is_serial_for_a_single_project_with_or_without_filter() {
    for filtered in [false, true] {
        let store = Arc::new(RecordingTimelineStore::default());
        seed_runs(&store, "selected", 18);
        store.state.lock().unwrap().duplicate_extract_projects = true;
        let mut config = config(16, true);
        if filtered {
            seed_runs(&store, "a-unselected", 9);
            seed_runs(&store, "z-unselected", 9);
            config.project_filter = Some("selected".into());
        }
        let extractor = ObservedExtractor::default();
        MemoryService::new(store.clone())
            .run_prompt_memory_extract_job_sweep(&config, &extractor, "filter-test")
            .await
            .unwrap();
        extractor.assert_idle_and_serial(1);
        let state = store.state.lock().unwrap();
        assert_eq!(state.extracted_prompt_runs.len(), 18);
        assert_eq!(state.extract_jobs.len(), 6);
        assert!(state.extract_jobs.iter().all(
            |j| j.project == "selected" && j.locked_by.as_deref() == Some("filter-test-slot-1")
        ));
        assert_version_chain(&state.saved_prompt_memories, "selected", 6);
    }
}

#[tokio::test(start_paused = true)]
async fn incremental_sweep_budgets_one_pool_per_lane_and_filter_budgets_one_pool() {
    for concurrency in [1, 2, 3, 16] {
        for filtered in [false, true] {
            let store = Arc::new(RecordingTimelineStore::default());
            for project in 0..7 {
                seed_runs(&store, &format!("project-{project}"), 9);
            }
            let mut config = config(concurrency, false);
            if filtered {
                config.project_filter = Some("project-4".into());
            }
            let extractor = ObservedExtractor::default();
            let service = MemoryService::new(store.clone());
            let expected = if filtered { 1 } else { concurrency.min(7) };
            for tick in 1..=3 {
                service
                    .run_prompt_memory_extract_job_sweep(&config, &extractor, "incremental-test")
                    .await
                    .unwrap();
                extractor.assert_idle_and_serial(expected);
                let state = store.state.lock().unwrap();
                assert_eq!(state.extract_jobs.len(), tick * expected);
                assert_eq!(state.extracted_prompt_runs.len(), tick * expected * 3);
                for project in state
                    .saved_prompt_memories
                    .iter()
                    .map(|m| m.project.as_deref().unwrap())
                    .collect::<HashSet<_>>()
                {
                    assert_version_chain(&state.saved_prompt_memories, project, tick);
                }
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn incremental_lanes_scan_past_cached_projects_without_spending_their_pool_budget() {
    for concurrency in [2, 3] {
        let store = Arc::new(RecordingTimelineStore::default());
        let config = config(concurrency, false);
        for index in 0..64 {
            let project = format!("cached-{index:02}");
            seed_runs(&store, &project, 3);
            let mut state = store.state.lock().unwrap();
            let refs: Vec<_> = state
                .saved_prompt_runs
                .iter()
                .rev()
                .take(3)
                .rev()
                .map(PromptRunPoolRef::from)
                .collect();
            let mut job = build_prompt_memory_extract_job(&project, &refs, &config, Utc::now());
            job.status = "skipped".into();
            job.result_type = Some("skip".into());
            state.extract_jobs.push(job);
        }
        for index in 0..5 {
            seed_runs(&store, &format!("fresh-{index}"), 3);
        }
        let extractor = ObservedExtractor::default();
        MemoryService::new(store.clone())
            .run_prompt_memory_extract_job_sweep(&config, &extractor, "cached-test")
            .await
            .unwrap();
        extractor.assert_idle_and_serial(concurrency);
        let state = store.state.lock().unwrap();
        assert_eq!(state.extract_jobs.len(), 64 + concurrency);
        assert_eq!(state.extracted_prompt_runs.len(), 3 * concurrency);
        assert_eq!(state.loaded_run_batches.len(), concurrency);
    }
}

#[tokio::test(start_paused = true)]
async fn project_claim_timeout_releases_the_lane_before_its_sibling_finishes() {
    let store = Arc::new(RecordingTimelineStore::default());
    for project in ["a-failing", "b-slow", "c-next"] {
        seed_runs(&store, project, 3);
    }
    store
        .stalled_extract_projects
        .lock()
        .unwrap()
        .insert("a-failing".into());
    let config = config(2, true);
    let service = MemoryService::new(store.clone());
    let extractor = ObservedExtractor {
        failure: Some(Failure::Error),
        ..Default::default()
    };
    let error = service
        .run_prompt_memory_extract_job_sweep(&config, &extractor, "claim-timeout-test")
        .await
        .unwrap_err();
    assert!(error.is::<tokio::time::error::Elapsed>());
    let message = format!("{error:#}");
    assert!(message.contains("find_terminal_prompt_memory_extract_pool_fingerprints_by_project"));
    assert!(message.contains("project=a-failing") && message.contains("30s"));
    extractor.assert_idle_and_serial(2);
    {
        let activity = extractor.activity.lock().unwrap();
        assert!(activity.completed["c-next"] < activity.completed["b-slow"]);
        let state = store.state.lock().unwrap();
        assert_eq!(state.extract_jobs.len(), 2);
        assert!(state
            .extract_jobs
            .iter()
            .all(|job| job.status == "succeeded"));
        assert_eq!(
            state
                .extract_jobs
                .iter()
                .find(|job| job.project == "c-next")
                .unwrap()
                .locked_by
                .as_deref(),
            Some("claim-timeout-test-slot-1")
        );
    }
    store.stalled_extract_projects.lock().unwrap().clear();
    let recovered = ObservedExtractor::default();
    service
        .run_prompt_memory_extract_job_sweep(&config, &recovered, "claim-recovery-test")
        .await
        .unwrap();
    recovered.assert_idle_and_serial(1);
    assert_version_chain(
        &store.state.lock().unwrap().saved_prompt_memories,
        "a-failing",
        1,
    );
}

#[tokio::test(start_paused = true)]
async fn project_errors_timeouts_and_failed_writeback_release_slots_without_cancelling_siblings() {
    for (failure, stall_writeback) in [
        (Failure::Error, false),
        (Failure::Timeout, false),
        (Failure::Error, true),
    ] {
        let store = Arc::new(RecordingTimelineStore::default());
        seed_runs(&store, "a-failing", 12);
        seed_runs(&store, "b-slow", 6);
        seed_runs(&store, "c-next", 3);
        if stall_writeback {
            store
                .stalls
                .lock()
                .unwrap()
                .insert("mark_prompt_memory_extract_job_failed", StoreStall::Forever);
        }
        let service = MemoryService::new(store.clone());
        let config = config(2, true);
        let extractor = ObservedExtractor {
            failure: Some(failure),
            ..Default::default()
        };
        let result = service
            .run_prompt_memory_extract_job_sweep(&config, &extractor, "isolation-test")
            .await;
        if matches!(failure, Failure::Timeout) || stall_writeback {
            let error = result.unwrap_err();
            assert!(error.is::<tokio::time::error::Elapsed>(), "{error:#}");
        } else {
            result.unwrap(); // Existing full-sweep failure cap is project-local.
        }
        extractor.assert_idle_and_serial(2);
        assert_eq!(
            store
                .stalled_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        {
            let activity = extractor.activity.lock().unwrap();
            assert!(
                activity.completed["c-next"] < activity.completed["b-slow"],
                "the failing lane must take the next project while its sibling is still busy"
            );
            let state = store.state.lock().unwrap();
            assert_version_chain(&state.saved_prompt_memories, "b-slow", 2);
            assert_version_chain(&state.saved_prompt_memories, "c-next", 1);
            assert_eq!(state.extracted_prompt_runs.len(), 9);
            for job in &state.extract_jobs {
                if job.project == "b-slow" {
                    assert_eq!(job.locked_by.as_deref(), Some("isolation-test-slot-2"));
                } else {
                    assert_eq!(job.locked_by.as_deref(), Some("isolation-test-slot-1"));
                }
            }
        }
        // A new tick has all slots available, and retryable failed work recovers.
        store.stalls.lock().unwrap().clear();
        {
            let mut state = store.state.lock().unwrap();
            for job in &mut state.extract_jobs {
                if job.status == "failed" {
                    job.next_retry_at = Utc::now() - ChronoDuration::seconds(1);
                }
            }
        }
        seed_runs(&store, "d-fresh", 3);
        let recovered = ObservedExtractor::default();
        service
            .run_prompt_memory_extract_job_sweep(&config, &recovered, "recovery-test")
            .await
            .unwrap();
        recovered.assert_idle_and_serial(2);
        let state = store.state.lock().unwrap();
        assert_version_chain(&state.saved_prompt_memories, "d-fresh", 1);
        if !stall_writeback {
            assert_version_chain(&state.saved_prompt_memories, "a-failing", 4);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn incremental_error_or_timeout_waits_for_other_lanes_and_recovers_next_tick() {
    for failure in [Failure::Error, Failure::Timeout] {
        let store = Arc::new(RecordingTimelineStore::default());
        seed_runs(&store, "a-failing", 3);
        seed_runs(&store, "healthy", 6);
        let service = MemoryService::new(store.clone());
        let config = config(2, false);
        let extractor = ObservedExtractor {
            failure: Some(failure),
            ..Default::default()
        };
        assert!(service
            .run_prompt_memory_extract_job_sweep(&config, &extractor, "test")
            .await
            .is_err());
        extractor.assert_idle_and_serial(2);
        {
            let mut state = store.state.lock().unwrap();
            assert_version_chain(&state.saved_prompt_memories, "healthy", 1);
            let failed = state
                .extract_jobs
                .iter_mut()
                .find(|j| j.project == "a-failing")
                .unwrap();
            assert_eq!(failed.status, "failed");
            failed.next_retry_at = Utc::now() - ChronoDuration::seconds(1);
        }
        let recovered = ObservedExtractor::default();
        service
            .run_prompt_memory_extract_job_sweep(&config, &recovered, "test")
            .await
            .unwrap();
        recovered.assert_idle_and_serial(2);
        let state = store.state.lock().unwrap();
        assert_version_chain(&state.saved_prompt_memories, "a-failing", 1);
        assert_version_chain(&state.saved_prompt_memories, "healthy", 2);
    }
}

#[tokio::test]
async fn sqlite_concurrent_project_sweeps_preserve_version_chains_and_evidence() {
    use crate::storage::{sqlite::SqliteStore, PromptMemorySourceReadQuery, TimelineReadStoreExt};
    let db = Arc::new(SqliteStore::open(":memory:").await.unwrap());
    let service = MemoryService::new(db.clone());
    service.bootstrap().await.unwrap();
    let seed = RecordingTimelineStore::default();
    for project in ["sqlite-a", "sqlite-b", "sqlite-c"] {
        seed_runs(&seed, project, 12);
    }
    let (runs, tags) = {
        let state = seed.state.lock().unwrap();
        (state.saved_prompt_runs.clone(), state.saved_tags.clone())
    };
    for run in runs {
        service.save_prompt_run(run).await.unwrap();
    }
    for tag in tags {
        service.save_prompt_run_tag(tag).await.unwrap();
    }
    let extractor = ObservedExtractor::default();
    service
        .run_prompt_memory_extract_job_sweep(&config(3, true), &extractor, "sqlite-concurrency")
        .await
        .unwrap();
    let peak = extractor.activity.lock().unwrap().peak;
    assert!((1..=3).contains(&peak)); // SQLite I/O timing is not part of this assertion.
    extractor.assert_idle_and_serial(peak);
    for project in ["sqlite-a", "sqlite-b", "sqlite-c"] {
        let memories = db
            .find_active_prompt_memories_by_project(project, 100)
            .await
            .unwrap();
        assert_version_chain(&memories, project, 4);
        assert!(db
            .find_oldest_prompt_run_pool_refs_without_prompt_memory_by_project(project, None, 100)
            .await
            .unwrap()
            .is_empty());
        for memory in memories {
            let sources = db
                .fetch(PromptMemorySourceReadQuery {
                    prompt_memory_ids: vec![memory.id.to_string()],
                    prompt_memory_id: None,
                    prompt_run_id: None,
                    project: Some(project.into()),
                    relation_role: Some("evidence".into()),
                    limit: 100,
                })
                .await
                .unwrap();
            assert_eq!(sources.len(), 3);
        }
    }
}
