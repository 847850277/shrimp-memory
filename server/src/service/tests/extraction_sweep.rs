use super::*;
use crate::service::prompt_memory_extraction::{extract_test_selection, PromptMemorySkipCandidate};
use std::sync::atomic::{AtomicUsize, Ordering};

pub(super) struct MockExtractor<F>(pub(super) F);

#[async_trait::async_trait]
impl<F> PromptMemoryPoolExtractor for MockExtractor<F>
where
    F: Fn(&[PromptRun], &[PromptRunTag]) -> Result<Option<PromptMemoryPoolExtraction>> + Sync,
{
    fn is_enabled(&self) -> bool {
        true
    }

    async fn extract(
        &self,
        _: &PromptMemoryExtractJobConfig,
        runs: &[PromptRun],
        tags: &[PromptRunTag],
        _: &[PromptMemory],
    ) -> Result<Option<PromptMemoryPoolExtraction>> {
        assert!(runs
            .iter()
            .all(|r| tags.iter().any(|t| t.prompt_run_id == r.id)));
        (self.0)(runs, tags)
    }
}

fn skip() -> PromptMemoryPoolExtraction {
    PromptMemoryPoolExtraction::Skip(PromptMemorySkipCandidate {
        reason: Some("routine conversation".into()),
    })
}

#[tokio::test]
async fn full_sweep_query_counts_are_linear_with_fresh_and_historical_skips() {
    for count in [513_usize, 1000] {
        for historical in [false, true] {
            let store = Arc::new(RecordingTimelineStore::default());
            let ids = seed_runs(&store, "project", count);
            let config = PromptMemoryExtractJobConfig {
                full_sweep: true,
                ..Default::default()
            };
            let size = config.pool_size as usize;
            let step = size / 2;
            let window_count = (count - size).div_ceil(step) + 1;
            let mut cached = 0;
            if historical {
                let mut state = store.state.lock().unwrap();
                let refs = state
                    .saved_prompt_runs
                    .iter()
                    .map(PromptRunPoolRef::from)
                    .collect::<Vec<_>>();
                for (index, start) in (0..count).step_by(step).take(window_count).enumerate() {
                    if index % 10 == 0 {
                        continue;
                    }
                    let mut job = build_prompt_memory_extract_job(
                        "project",
                        &refs[start..(start + size).min(count)],
                        &config,
                        Utc::now(),
                    );
                    job.status = "skipped".into();
                    job.result_type = Some("skip".into());
                    state.extract_jobs.push(job);
                    cached += 1;
                }
            }
            let extractor = MockExtractor(|_: &[PromptRun], _: &[PromptRunTag]| Ok(Some(skip())));
            MemoryService::new(store.clone())
                .run_prompt_memory_extract_job_sweep(&config, &extractor, "linear-test")
                .await
                .unwrap();
            let state = store.state.lock().unwrap();
            let calls = |name| state.store_calls.iter().filter(|op| **op == name).count();
            assert_eq!(
                calls("find_terminal_prompt_memory_extract_pool_fingerprints_by_project"),
                1
            );
            assert_eq!(calls("find_prompt_run_projects_without_prompt_memory"), 1);
            assert_eq!(
                calls("find_oldest_prompt_run_pool_refs_without_prompt_memory_by_project"),
                window_count
            );
            assert!(window_count <= 2 * count.div_ceil(size));
            assert_eq!(calls("get_prompt_runs_by_ids"), window_count - cached);
            assert_eq!(state.extract_jobs.len(), window_count);
            for start in (0..count).step_by(step).take(window_count) {
                let window = &ids[start..(start + size).min(count)];
                assert!(state
                    .extract_jobs
                    .iter()
                    .any(|j| j.status == "skipped" && j.pool_run_ids == window));
            }
            assert!(state.extracted_prompt_runs.is_empty());
        }
    }
}

#[tokio::test]
async fn a_success_near_the_tail_only_revisits_overlapping_windows() {
    let store = Arc::new(RecordingTimelineStore::default());
    let mut ids = seed_runs(&store, "project", 997);
    ids.extend(seed_messages(&store, "project", ["tail-fact"; 3]));
    let config = PromptMemoryExtractJobConfig {
        full_sweep: true,
        ..Default::default()
    };
    let extractor = MockExtractor(|runs: &[PromptRun], tags: &[PromptRunTag]| {
        select_theme(runs, tags, "tail-fact")
    });
    MemoryService::new(store.clone())
        .run_prompt_memory_extract_job_sweep(&config, &extractor, "linear-test")
        .await
        .unwrap();
    let state = store.state.lock().unwrap();
    let calls = |name| state.store_calls.iter().filter(|op| **op == name).count();
    let windows =
        (ids.len() - config.pool_size as usize).div_ceil(config.pool_size as usize / 2) + 1;
    assert!(
        calls("find_oldest_prompt_run_pool_refs_without_prompt_memory_by_project") <= windows + 2
    );
    assert_eq!(
        calls("find_terminal_prompt_memory_extract_pool_fingerprints_by_project"),
        1
    );
    assert_eq!(state.extracted_prompt_runs, ids[997..]);
    let succeeded = state
        .extract_jobs
        .iter()
        .find(|j| j.status == "succeeded")
        .unwrap();
    assert_eq!(succeeded.selected_run_ids.as_deref(), Some(&ids[997..]));
    assert!(succeeded.pool_run_ids.len() > succeeded.selected_run_ids.as_ref().unwrap().len());
    // The remaining tail is regrouped and visited in the same sweep.
    assert!(state
        .extract_jobs
        .iter()
        .any(|j| j.status == "skipped" && j.pool_run_ids.last() == Some(&ids[996])));
}

struct YieldingSkipExtractor;

#[async_trait::async_trait]
impl PromptMemoryPoolExtractor for YieldingSkipExtractor {
    fn is_enabled(&self) -> bool {
        true
    }

    async fn extract(
        &self,
        _: &PromptMemoryExtractJobConfig,
        _: &[PromptRun],
        _: &[PromptRunTag],
        _: &[PromptMemory],
    ) -> Result<Option<PromptMemoryPoolExtraction>> {
        // Allow the other worker to reach the running claim before this one completes.
        tokio::task::yield_now().await;
        Ok(Some(skip()))
    }
}

#[tokio::test]
async fn concurrent_full_sweeps_advance_past_lost_claims_without_duplicating_or_missing_windows() {
    let store = Arc::new(RecordingTimelineStore::default());
    let ids = seed_runs(&store, "project", 513);
    let service = MemoryService::new(store.clone());
    let config = PromptMemoryExtractJobConfig {
        full_sweep: true,
        ..Default::default()
    };
    let (left, right) = tokio::join!(
        service.run_prompt_memory_extract_job_sweep(&config, &YieldingSkipExtractor, "left"),
        service.run_prompt_memory_extract_job_sweep(&config, &YieldingSkipExtractor, "right"),
    );
    left.unwrap();
    right.unwrap();
    let state = store.state.lock().unwrap();
    let size = config.pool_size as usize;
    let windows = (ids.len() - size).div_ceil(size / 2) + 1;
    assert_eq!(state.extract_jobs.len(), windows);
    assert_eq!(state.loaded_run_batches.len(), windows);
    assert!(state
        .extract_jobs
        .iter()
        .all(|j| j.status == "skipped" && j.attempt_count == 1));
    for start in (0..ids.len()).step_by(size / 2).take(windows) {
        assert!(state
            .extract_jobs
            .iter()
            .any(|j| j.pool_run_ids == ids[start..(start + size).min(ids.len())]));
    }
    let calls = |name| state.store_calls.iter().filter(|op| **op == name).count();
    assert_eq!(
        calls("find_terminal_prompt_memory_extract_pool_fingerprints_by_project"),
        2
    );
    assert_eq!(
        calls("find_oldest_prompt_run_pool_refs_without_prompt_memory_by_project"),
        2 * windows
    );
}

pub(super) fn seed_runs(store: &RecordingTimelineStore, project: &str, n: usize) -> Vec<Uuid> {
    seed_messages(store, project, std::iter::repeat_n("request", n))
}

fn seed_messages<'a>(
    store: &RecordingTimelineStore,
    project: &str,
    messages: impl IntoIterator<Item = &'a str>,
) -> Vec<Uuid> {
    let mut state = store.state.lock().unwrap();
    let mut ids = Vec::new();
    // Give all runs the same timestamp so paging also exercises the ID tie-breaker.
    let created_at = Utc::now();
    for message in messages {
        let id = Uuid::from_u128(state.saved_prompt_runs.len() as u128 + 1);
        let run = serde_json::from_value::<crate::api::CreatePromptRunRequest>(
            json!({"id":id, "project":project, "source":"test", "request_text":message, "created_at":created_at})
        ).unwrap().into_domain();
        state.saved_tags.push(
            prompt_run_tagging::build_prompt_run_tag(
                None,
                &run,
                "topic",
                "test",
                None,
                "llm".into(),
                None,
                None,
                "active".into(),
                json!({}),
                created_at,
            )
            .unwrap(),
        );
        state.saved_prompt_runs.push(run);
        ids.push(id);
    }
    ids
}

pub(super) fn select_theme(
    runs: &[PromptRun],
    tags: &[PromptRunTag],
    theme: &str,
) -> Result<Option<PromptMemoryPoolExtraction>> {
    let cards: Vec<_> = runs
        .iter()
        .enumerate()
        .filter(|(_, run)| run.request_text == theme)
        .map(|(index, _)| index + 1)
        .collect();
    let response = if cards.is_empty() {
        json!({"skip_reason": "等待更多同主题记录"})
    } else {
        json!({"selected_card_ids": cards, "topic_key": theme, "title": theme, "prompt": "记录支持的结论"})
    };
    let mut extraction = extract_test_selection(runs, tags, response)?;
    if let PromptMemoryPoolExtraction::Create(candidate) = &mut extraction {
        // This deterministic fake exercises scheduling, not the production LLM path.
        candidate.metadata["source"] = json!("test_fixture");
        candidate.metadata.as_object_mut().unwrap().remove("selection");
    }
    Ok(Some(extraction))
}

#[tokio::test]
async fn explicit_and_sub_threshold_skips_preserve_every_run_without_freezing() {
    for response in [
        json!({"skip_reason": "等待更多记录", "freeze_clusters": [{"card_ids": [14,15]}]}),
        json!({"selected_card_ids": [14]}),
        json!({"selected_card_ids": [14,15]}),
    ] {
        let store = Arc::new(RecordingTimelineStore::default());
        let ids = seed_runs(&store, "project", 16);
        let calls = AtomicUsize::new(0);
        let extractor = MockExtractor(|runs: &[PromptRun], tags: &[PromptRunTag]| {
            assert_eq!(calls.fetch_add(1, Ordering::Relaxed), 0);
            extract_test_selection(runs, tags, response.clone()).map(Some)
        });
        let config = PromptMemoryExtractJobConfig {
            full_sweep: true,
            ..Default::default()
        };
        MemoryService::new(store.clone())
            .run_prompt_memory_extract_job_sweep(&config, &extractor, "test")
            .await
            .unwrap();
        let state = store.state.lock().unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(state.extract_jobs.len(), 1);
        let job = &state.extract_jobs[0];
        assert_eq!(job.status, "skipped");
        assert!(job.selected_run_ids.is_none());
        assert_eq!(job.result_type.as_deref(), Some("skip"));
        assert_eq!(job.pool_run_ids, ids);
        assert_eq!(job.attempt_count, 1);
        assert!(state
            .saved_prompt_runs
            .iter()
            .all(|r| r.memory_extracted_at.is_none() && r.prompt_memory_id.is_none()));
        assert!(state.extracted_prompt_runs.is_empty());
        assert!(state.prompt_memory_sources.is_empty());
        assert_eq!(state.bound_prompt_run_tags, 0);
    }
}

#[tokio::test]
async fn identical_model_skip_is_terminal_even_after_ttl() {
    let store = Arc::new(RecordingTimelineStore::default());
    seed_runs(&store, "project", 16);
    let service = MemoryService::new(store.clone());
    let calls = AtomicUsize::new(0);
    let extractor = MockExtractor(|_: &[PromptRun], _: &[PromptRunTag]| {
        calls.fetch_add(1, Ordering::Relaxed);
        Ok(None) // An enabled backend with no candidate is also a model skip.
    });
    let config = PromptMemoryExtractJobConfig {
        full_sweep: true,
        ..Default::default()
    };
    service
        .run_prompt_memory_extract_job_sweep(&config, &extractor, "test")
        .await
        .unwrap();
    assert_eq!(calls.swap(0, Ordering::Relaxed), 1);
    service
        .run_prompt_memory_extract_job_sweep(&config, &extractor, "test")
        .await
        .unwrap();
    store.state.lock().unwrap().extract_jobs[0].next_retry_at -= ChronoDuration::hours(48);
    service
        .run_prompt_memory_extract_job_sweep(&config, &extractor, "test")
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    let state = store.state.lock().unwrap();
    assert_eq!(state.extract_jobs.len(), 1);
    assert_eq!(state.extract_jobs[0].attempt_count, 1);
    assert_eq!(state.extract_jobs[0].result_type.as_deref(), Some("skip"));
}

#[tokio::test]
async fn terminal_windows_skip_all_writes_and_only_the_claimed_window_loads_bodies() {
    for (status, result_type) in [
        ("skipped", Some("skip")),
        ("skipped", None),
        ("succeeded", None),
        ("dead", None),
    ] {
        let store = Arc::new(RecordingTimelineStore::default());
        let ids = seed_runs(&store, "project", 33);
        let config = PromptMemoryExtractJobConfig::default();
        let expected;
        {
            let mut state = store.state.lock().unwrap();
            for run in &mut state.saved_prompt_runs {
                run.request_text = format!("{}:{}", run.id, "原始请求".repeat(1024));
                run.response_text = Some(format!("{}:{}", run.id, "完整响应".repeat(1024)));
                run.metadata = json!({"id":run.id,"details":"nested".repeat(1024)});
            }
            let refs = state
                .saved_prompt_runs
                .iter()
                .map(PromptRunPoolRef::from)
                .collect::<Vec<_>>();
            for start in [0, 8] {
                let mut job = build_prompt_memory_extract_job(
                    "project",
                    &refs[start..start + 16],
                    &config,
                    Utc::now(),
                );
                job.status = status.into();
                job.result_type = result_type.map(str::to_owned);
                state.extract_jobs.push(job);
            }
            expected = serde_json::to_value(&state.saved_prompt_runs[16..32]).unwrap();
            state.saved_prompt_runs.reverse();
        }
        let extractor = MockExtractor(|runs: &[PromptRun], _: &[PromptRunTag]| {
            assert_eq!(serde_json::to_value(runs).unwrap(), expected);
            Ok(Some(skip()))
        });
        MemoryService::new(store.clone())
            .run_prompt_memory_extract_job_sweep(&config, &extractor, "test")
            .await
            .unwrap();
        let state = store.state.lock().unwrap();
        assert_eq!(state.loaded_run_batches, [ids[16..32].to_vec()]);
        let relevant = state
            .store_calls
            .iter()
            .copied()
            .filter(|op| {
                matches!(
                    *op,
                    "find_terminal_prompt_memory_extract_pool_fingerprints_by_project"
                        | "find_oldest_prompt_run_pool_refs_without_prompt_memory_by_project"
                        | "find_oldest_prompt_runs_without_prompt_memory_by_project"
                        | "upsert_prompt_memory_extract_job"
                        | "claim_prompt_memory_extract_job"
                        | "get_prompt_runs_by_ids"
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            relevant,
            [
                "find_terminal_prompt_memory_extract_pool_fingerprints_by_project",
                "find_oldest_prompt_run_pool_refs_without_prompt_memory_by_project",
                "find_oldest_prompt_run_pool_refs_without_prompt_memory_by_project",
                "find_oldest_prompt_run_pool_refs_without_prompt_memory_by_project",
                "upsert_prompt_memory_extract_job",
                "claim_prompt_memory_extract_job",
                "get_prompt_runs_by_ids",
            ]
        );
        // The 33rd run is the has_more probe and never enters the claimed pool.
        assert_eq!(state.extract_jobs[2].pool_run_ids, ids[16..32]);
    }
}

#[tokio::test]
async fn unsuccessful_claims_and_terminal_tail_windows_never_load_full_runs() {
    for (count, status, result_type, expected_claims) in [
        (16, "skipped", Some("skip"), 0),
        (17, "skipped", None, 0),
        (24, "dead", None, 0),
        (25, "succeeded", None, 0),
        (16, "pending", None, 1),
        (16, "failed", None, 1),
        (16, "running", None, 1),
        (16, "skipped", Some("backend_disabled"), 1),
    ] {
        let store = Arc::new(RecordingTimelineStore::default());
        seed_runs(&store, "project", count);
        let config = PromptMemoryExtractJobConfig::default();
        let mut windows = 0;
        {
            let mut state = store.state.lock().unwrap();
            let refs = state
                .saved_prompt_runs
                .iter()
                .map(PromptRunPoolRef::from)
                .collect::<Vec<_>>();
            for start in (0..count).step_by(8) {
                let end = (start + 16).min(count);
                let mut job = build_prompt_memory_extract_job(
                    "project",
                    &refs[start..end],
                    &config,
                    Utc::now(),
                );
                job.status = status.into();
                job.result_type = result_type.map(str::to_owned);
                job.next_retry_at = Utc::now() + ChronoDuration::hours(1);
                state.extract_jobs.push(job);
                windows += 1;
                if end == count {
                    break;
                }
            }
        }
        let extractor = MockExtractor(|_: &[PromptRun], _: &[PromptRunTag]| {
            panic!("unclaimed pools must not reach the model")
        });
        MemoryService::new(store.clone())
            .run_prompt_memory_extract_job_sweep(&config, &extractor, "test")
            .await
            .unwrap();
        let state = store.state.lock().unwrap();
        let calls = |name| state.store_calls.iter().filter(|op| **op == name).count();
        assert_eq!(
            calls("find_terminal_prompt_memory_extract_pool_fingerprints_by_project"),
            1
        );
        assert_eq!(
            calls("find_oldest_prompt_run_pool_refs_without_prompt_memory_by_project"),
            windows
        );
        assert_eq!(calls("upsert_prompt_memory_extract_job"), expected_claims);
        assert_eq!(calls("claim_prompt_memory_extract_job"), expected_claims);
        assert_eq!(calls("get_prompt_runs_by_ids"), 0);
        assert_eq!(
            calls("find_oldest_prompt_runs_without_prompt_memory_by_project"),
            0
        );
        assert!(state.loaded_run_batches.is_empty());
    }
}

#[test]
fn lightweight_refs_preserve_existing_pool_fingerprints_and_job_boundaries() {
    let store = RecordingTimelineStore::default();
    let ids = seed_runs(&store, "project", 17);
    let state = store.state.lock().unwrap();
    let refs = state.saved_prompt_runs[..16]
        .iter()
        .map(PromptRunPoolRef::from)
        .collect::<Vec<_>>();
    let config = PromptMemoryExtractJobConfig::default();
    let job = build_prompt_memory_extract_job("project", &refs, &config, Utc::now());
    // Body and reference windows use the same current extraction prompt version.
    let key = format!(
        "prompt_memory_extract_pool:{PROMPT_MEMORY_EXTRACT_PROMPT_VERSION}:project:16:3:16:{}",
        ids[..16]
            .iter()
            .map(Uuid::to_string)
            .collect::<Vec<_>>()
            .join(",")
    );
    assert_eq!(
        job.pool_fingerprint,
        Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes()).to_string()
    );
    assert_eq!(job.pool_run_ids, ids[..16]);
    assert_eq!(job.pool_start_created_at, refs[0].created_at);
    assert_eq!(job.pool_end_created_at, refs[15].created_at);
}

#[tokio::test]
async fn disabled_backend_resumes_the_same_pool_after_ttl() {
    let store = Arc::new(RecordingTimelineStore::default());
    seed_runs(&store, "project", 3);
    let service = MemoryService::new(store.clone());
    let config = PromptMemoryExtractJobConfig {
        full_sweep: true,
        max_attempts: 1,
        ..Default::default()
    };
    let calls = AtomicUsize::new(0);
    let extractor = MockExtractor(|runs: &[PromptRun], tags: &[PromptRunTag]| {
        calls.fetch_add(1, Ordering::Relaxed);
        select_theme(runs, tags, "request")
    });
    service
        .run_prompt_memory_extract_job_sweep(&config, &PromptRunDigestConfig::Disabled, "test")
        .await
        .unwrap();
    {
        let state = store.state.lock().unwrap();
        let job = &state.extract_jobs[0];
        assert_eq!(job.status, "skipped");
        assert_eq!(job.result_type.as_deref(), Some("backend_disabled"));
        assert_eq!(job.attempt_count, 0);
        assert!(job.next_retry_at > Utc::now());
        assert!(state.extracted_prompt_runs.is_empty());
    }
    service
        .run_prompt_memory_extract_job_sweep(&config, &extractor, "test")
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    store.state.lock().unwrap().extract_jobs[0].next_retry_at -= ChronoDuration::hours(48);
    service
        .run_prompt_memory_extract_job_sweep(&config, &extractor, "test")
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    let state = store.state.lock().unwrap();
    assert_eq!(state.extract_jobs.len(), 1);
    assert_eq!(state.extract_jobs[0].status, "succeeded");
    assert_eq!(state.extract_jobs[0].attempt_count, 1);
    assert_eq!(state.prompt_memory_sources.len(), 3);
}

#[tokio::test]
async fn a_new_run_completes_a_previously_skipped_theme_immediately() {
    let store = Arc::new(RecordingTimelineStore::default());
    let ids = seed_messages(&store, "project", ["A", "B", "A", "B"]);
    let service = MemoryService::new(store.clone());
    let config = PromptMemoryExtractJobConfig {
        full_sweep: true,
        ..Default::default()
    };
    let calls = AtomicUsize::new(0);
    let extractor = MockExtractor(|runs: &[PromptRun], tags: &[PromptRunTag]| {
        calls.fetch_add(1, Ordering::Relaxed);
        select_theme(runs, tags, "A")
    });
    service
        .run_prompt_memory_extract_job_sweep(&config, &extractor, "test")
        .await
        .unwrap();
    assert_eq!(calls.swap(0, Ordering::Relaxed), 1);
    {
        let state = store.state.lock().unwrap();
        assert_eq!(state.extract_jobs[0].result_type.as_deref(), Some("skip"));
        assert_eq!(state.pending_tagged_runs().count(), 4);
    }
    let new = seed_messages(&store, "project", ["A"])[0];
    service
        .run_prompt_memory_extract_job_sweep(&config, &extractor, "test")
        .await
        .unwrap();
    let state = store.state.lock().unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(state.saved_prompt_memories.len(), 1);
    assert_eq!(state.extracted_prompt_runs, [ids[0], ids[2], new]);
    assert_eq!(
        state
            .pending_tagged_runs()
            .map(|r| r.id)
            .collect::<Vec<_>>(),
        [ids[1], ids[3]]
    );
    assert_ne!(
        state.extract_jobs[0].pool_fingerprint,
        state.extract_jobs[1].pool_fingerprint
    );
    assert_eq!(state.prompt_memory_sources.len(), 3);
    assert_eq!(state.bound_prompt_run_tags, 3);
}

#[tokio::test]
async fn half_window_joins_boundary_evidence_and_stops_at_the_tail() {
    let store = Arc::new(RecordingTimelineStore::default());
    let themes: Vec<_> = (1..=14).map(|i| format!("topic-{i}")).collect();
    let mut ids = seed_messages(&store, "project", themes.iter().map(String::as_str));
    ids.extend(seed_messages(&store, "project", ["X"; 4]));
    let windows = Mutex::new(Vec::new());
    let extractor = MockExtractor(|runs: &[PromptRun], tags: &[PromptRunTag]| {
        windows
            .lock()
            .unwrap()
            .push(runs.iter().map(|run| run.id).collect::<Vec<_>>());
        select_theme(runs, tags, "X")
    });
    let config = PromptMemoryExtractJobConfig {
        full_sweep: true,
        ..Default::default()
    };
    let service = MemoryService::new(store.clone());
    service
        .run_prompt_memory_extract_job_sweep(&config, &extractor, "test")
        .await
        .unwrap();
    assert_eq!(
        *windows.lock().unwrap(),
        [&ids[..16], &ids[8..18], &ids[..14]]
    );
    windows.lock().unwrap().clear();
    service
        .run_prompt_memory_extract_job_sweep(&config, &extractor, "test")
        .await
        .unwrap();
    assert!(windows.lock().unwrap().is_empty());
    let state = store.state.lock().unwrap();
    assert_eq!(state.extracted_prompt_runs, ids[14..18]);
    assert_eq!(state.pending_tagged_runs().count(), 14);
    assert_eq!(state.saved_prompt_memories.len(), 1);
    assert_eq!(state.prompt_memory_sources.len(), 4);
    assert_eq!(state.bound_prompt_run_tags, 4);
}

#[tokio::test]
async fn full_sweep_drains_multiple_projects_and_regroups_unselected_evidence_in_one_tick() {
    let store = Arc::new(RecordingTimelineStore::default());
    let a = seed_runs(&store, "a", 83);
    let b = seed_runs(&store, "b", 19);
    seed_runs(&store, "below-minimum", 2);
    let orphans = seed_runs(&store, "without-active-tags", 5);
    let memory = sample_prompt_memory(Uuid::new_v4(), "scope", "Fact", "Instruction");
    let memory_id = memory.id;
    {
        let mut state = store.state.lock().unwrap();
        state.saved_prompt_memories.push(PromptMemory {
            project: Some("a".into()),
            ..memory
        });
        for tag in &mut state.saved_tags {
            if orphans.contains(&tag.prompt_run_id) {
                tag.status = "rejected".into();
            }
        }
    }
    let extractor = MockExtractor(|runs: &[PromptRun], _: &[PromptRunTag]| {
        if runs[0].id == a[0] {
            return Ok(Some(PromptMemoryPoolExtraction::MergeIntoExisting(
                PromptMemoryMergeCandidate {
                    prompt_memory_id: memory_id,
                    candidate: PromptMemoryCandidate {
                        id: Uuid::new_v4(),
                        scope_key: "scope".into(),
                        project: Some("a".into()),
                        title: "Fact".into(),
                        prompt: "Instruction".into(),
                        rationale: None,
                        remark: None,
                        source_prompt_run_ids: a[..3].to_vec(),
                        source_prompt_run_tag_ids: vec![],
                        confidence: None,
                        metadata: json!({}),
                        source_documents: Vec::new(),
                        created_at: Utc::now(),
                    },
                    expected_revision_no: 1,
                    reason: None,
                    confidence: None,
                },
            )));
        }
        Ok(Some(skip()))
    });
    let config = PromptMemoryExtractJobConfig {
        full_sweep: true,
        ..Default::default()
    };
    MemoryService::new(store.clone())
        .run_prompt_memory_extract_job_sweep(&config, &extractor, "test")
        .await
        .unwrap();

    let state = store.state.lock().unwrap();
    let windows = |project: &str| {
        state
            .extract_jobs
            .iter()
            .filter(|job| job.project == project)
            .map(|job| job.pool_run_ids.as_slice())
            .collect::<Vec<_>>()
    };
    let mut expected = vec![&a[..16]];
    expected.extend(a[3..].windows(16).step_by(8));
    assert_eq!(windows("a"), expected);
    assert_eq!(windows("b"), [&b[..16], &b[8..]]);
    assert_eq!(
        state
            .extract_jobs
            .iter()
            .filter(|j| j.status == "succeeded")
            .count(),
        1
    );
    assert_eq!(
        state
            .extract_jobs
            .iter()
            .filter(|j| j.status == "skipped")
            .count(),
        11
    );
    assert_eq!(state.prompt_memory_sources.len(), 3);
    assert_eq!(state.extracted_prompt_runs, a[..3]);
    let succeeded = state
        .extract_jobs
        .iter()
        .find(|j| j.status == "succeeded")
        .unwrap();
    assert_eq!(succeeded.result_type.as_deref(), Some("merge"));
    assert_eq!(succeeded.selected_run_ids.as_deref(), Some(&a[..3]));
    assert_eq!(succeeded.result_prompt_memory_id, Some(memory_id));
    assert!(windows("below-minimum").is_empty());
    assert!(windows("without-active-tags").is_empty());
    for run in &state.saved_prompt_runs {
        assert_eq!(run.memory_extracted_at.is_some(), a[..3].contains(&run.id));
        assert_eq!(run.prompt_memory_id.is_some(), a[..3].contains(&run.id));
    }
}

#[tokio::test]
async fn incremental_tick_claims_one_pool_and_respects_project_filter() {
    let store = Arc::new(RecordingTimelineStore::default());
    seed_runs(&store, "a", 32);
    let b = seed_runs(&store, "b", 32);
    let config = PromptMemoryExtractJobConfig {
        project_filter: Some("b".into()),
        ..Default::default()
    };
    let extractor = MockExtractor(|_: &[PromptRun], _: &[PromptRunTag]| Ok(Some(skip())));
    MemoryService::new(store.clone())
        .run_prompt_memory_extract_job_sweep(&config, &extractor, "test")
        .await
        .unwrap();
    let state = store.state.lock().unwrap();
    assert_eq!(state.extract_jobs.len(), 1);
    assert_eq!(state.extract_jobs[0].pool_run_ids, b[..16]);
    assert!(state.extracted_prompt_runs.is_empty());
}

#[tokio::test]
async fn incremental_tick_reaches_new_work_after_a_page_of_unchanged_projects() {
    let store = Arc::new(RecordingTimelineStore::default());
    let config = PromptMemoryExtractJobConfig::default();
    for i in 0..64 {
        let project = format!("cached-{i:02}");
        seed_runs(&store, &project, 3);
        let mut state = store.state.lock().unwrap();
        let runs = &state.saved_prompt_runs[state.saved_prompt_runs.len() - 3..];
        let refs = runs.iter().map(PromptRunPoolRef::from).collect::<Vec<_>>();
        let mut job = build_prompt_memory_extract_job(&project, &refs, &config, Utc::now());
        job.status = "skipped".into();
        job.result_type = Some("skip".into());
        state.extract_jobs.push(job);
    }
    let fresh = seed_runs(&store, "new-project", 3);
    let extractor = MockExtractor(|runs: &[PromptRun], tags: &[PromptRunTag]| {
        assert_eq!(runs[0].project.as_deref(), Some("new-project"));
        select_theme(runs, tags, "request")
    });
    MemoryService::new(store.clone())
        .run_prompt_memory_extract_job_sweep(&config, &extractor, "test")
        .await
        .unwrap();
    assert_eq!(store.state.lock().unwrap().extracted_prompt_runs, fresh);
}

#[tokio::test(start_paused = true)]
async fn five_failures_pause_the_round_and_the_next_tick_reaches_past_blocked_windows() {
    let store = Arc::new(RecordingTimelineStore::default());
    let ids = seed_runs(&store, "project", 96);
    let config = PromptMemoryExtractJobConfig {
        full_sweep: true,
        ..Default::default()
    };
    let service = MemoryService::new(store.clone());
    let failing =
        MockExtractor(|_: &[PromptRun], _: &[PromptRunTag]| anyhow::bail!("quota exhausted"));
    service
        .run_prompt_memory_extract_job_sweep(&config, &failing, "test")
        .await
        .unwrap();
    {
        let state = store.state.lock().unwrap();
        assert_eq!(state.extract_jobs.len(), 5);
        for (job, expected) in state.extract_jobs.iter().zip(ids.windows(16).step_by(8)) {
            assert_eq!(job.status, "failed");
            assert_eq!(job.pool_run_ids, expected);
        }
        assert!(state.extracted_prompt_runs.is_empty());
    }
    let recovered = MockExtractor(|_: &[PromptRun], _: &[PromptRunTag]| Ok(Some(skip())));
    service
        .run_prompt_memory_extract_job_sweep(&config, &recovered, "test")
        .await
        .unwrap();
    let state = store.state.lock().unwrap();
    assert_eq!(state.extract_jobs.len(), 11);
    assert_eq!(state.extract_jobs.last().unwrap().pool_run_ids, ids[80..]);
    assert!(state.extracted_prompt_runs.is_empty());
}
