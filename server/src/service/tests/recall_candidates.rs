use super::*;
use crate::{
    api::CreatePromptRunRequest,
    mcp::McpToolRegistry,
    storage::{
        query::RecallRunSearchQuery, sqlite::SqliteStore, PromptRunReadQuery, TimelineReadQuery,
        TimelineReadResult, TimelineReadStore, TimelineReadStoreExt,
    },
    web::AppState,
};

fn run(id: u128, project: &str, request: &str, summary: Option<&str>) -> PromptRun {
    serde_json::from_value::<CreatePromptRunRequest>(json!({
        "id":Uuid::from_u128(id),"project":project,"session_id":"work","source":"test",
        "request_text":request,"response_summary":summary,"response_text":"原始回复保持不变",
        "metadata":{"tool_calls":[{"payload":"巨型工具信息".repeat(2000)}]},
        "created_at":Utc::now()-ChronoDuration::days(300)+ChronoDuration::seconds(id as i64),
    }))
    .unwrap()
    .into_domain()
}

fn app(db: Arc<SqliteStore>) -> Arc<AppState> {
    Arc::new(AppState {
        config: test_config(),
        memory_service: Arc::new(MemoryService::new(db.clone())),
        timeline_reader: db,
    })
}

async fn recall(state: Arc<AppState>, args: serde_json::Value) -> serde_json::Value {
    let response = McpToolRegistry::new()
        .call(state, "memory_find_similar_work", Some(args))
        .await;
    assert_ne!(response.is_error, Some(true), "{:?}", response.content);
    response.structured_content.unwrap()
}

#[tokio::test]
async fn recall_finds_old_unbound_run_and_unions_sources_without_recent_noise_or_duplicates(
) -> Result<()> {
    let db = Arc::new(SqliteStore::open(":memory:").await?);
    db.bootstrap().await?;
    let mut m = sample_prompt_memory(
        Uuid::from_u128(500),
        "demo/timeout",
        "数据库超时与 metadata 部署",
        "数据库超时调整到 120 秒，精简 metadata 后已部署。",
    );
    m.project = Some("demo".into());
    db.insert_prompt_memory(&m).await?;
    let old = run(
        1,
        "demo",
        "数据库超时 120 秒 metadata 调整已经推送部署",
        Some("数据库超时与 metadata 优化已经部署"),
    );
    let linked = run(
        2,
        "demo",
        "数据库超时与 metadata 读取改动",
        Some("120 秒超时调整已完成"),
    );
    for r in [&old, &linked] {
        db.insert_prompt_run(r).await?;
    }
    db.upsert_prompt_memory_sources(&[PromptMemorySource {
        id: Uuid::from_u128(501),
        prompt_memory_id: m.id,
        prompt_run_id: linked.id,
        project: Some("demo".into()),
        relation_role: "evidence".into(),
        created_at: Utc::now(),
    }])
    .await?;
    for n in 100..145 {
        db.insert_prompt_run(&run(n, "demo", "例行部署", Some("其他事项")))
            .await?;
    }
    let result = recall(
        app(db.clone()),
        json!({"project":"demo","query":"数据库超时 120 秒 metadata 已推送 部署"}),
    )
    .await;
    let hits = result["similar_runs"].as_array().unwrap();
    assert_eq!(hits[0]["prompt_run"]["id"], json!(old.id), "{result}");
    assert!(hits
        .iter()
        .any(|hit| hit["prompt_run"]["id"] == json!(linked.id)));
    assert_eq!(
        hits.iter()
            .filter(|hit| hit["prompt_run"]["id"] == json!(linked.id))
            .count(),
        1
    );
    assert!(!hits
        .iter()
        .any(|hit| hit["matched_terms"] == json!(["部署"])));
    let coverage = &result["run_candidate_coverage"];
    assert_eq!(coverage["recent_count"], 20);
    assert!(coverage["history_keyword_count"].as_u64().unwrap() > 0);
    assert!(coverage["memory_source_count"].as_u64().unwrap() > 0);
    assert!(coverage["unique_count"].as_u64().unwrap() <= 80);
    let original = result["recall_context"]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == json!(old.id))
        .unwrap();
    assert_eq!(original["response_text"], "原始回复保持不变");
    Ok(())
}

#[tokio::test]
async fn run_history_candidates_are_literal_scoped_balanced_and_do_not_load_original_payloads(
) -> Result<()> {
    let db = SqliteStore::open(":memory:").await?;
    db.bootstrap().await?;
    let literal = "needle_%'\\路径";
    let mut old = run(1, "quiet", "[missing captured user request]", Some(literal));
    old.response_text = Some("response-only-secret".repeat(10000));
    db.insert_prompt_run(&old).await?;
    for n in 10..60 {
        db.insert_prompt_run(&run(n, "busy", literal, Some("匹配")))
            .await?;
    }
    db.insert_prompt_run(&run(60, "quiet", "needle_aa路径", None))
        .await?;
    let q = RecallRunSearchQuery {
        runs: PromptRunReadQuery {
            id: None,
            limit: 4,
            ..PromptRunReadQuery::by_id("")
        },
        search_terms: vec![literal.into()],
    };
    let hits = db.fetch(q.clone()).await?;
    assert_eq!(hits.len(), 4);
    assert!(hits.iter().any(|r| r.id == old.id));
    assert!(hits
        .iter()
        .all(|r| r.response_text.is_none() && r.metadata == json!({})));
    let mut scoped = q.clone();
    scoped.runs.project = Some("quiet".into());
    scoped.runs.session_id = Some("work".into());
    assert_eq!(
        db.fetch(scoped.clone())
            .await?
            .iter()
            .map(|r| r.id)
            .collect::<Vec<_>>(),
        [old.id]
    );
    scoped.runs.session_id = Some("wrong-session".into());
    assert!(db.fetch(scoped).await?.is_empty());
    let mut body = q.clone();
    body.search_terms = vec!["response-only-secret".into()];
    assert!(db.fetch(body).await?.is_empty());
    let full = db
        .fetch(PromptRunReadQuery::by_id(old.id.to_string()))
        .await?;
    assert_eq!(full[0].response_text, old.response_text);
    assert_eq!(full[0].metadata, old.metadata);
    Ok(())
}

struct FailedHistory(Arc<SqliteStore>);

struct DelayedRecall {
    inner: Arc<RecordingTimelineStore>,
    history_seconds: u64,
    context_seconds: u64,
}

#[async_trait::async_trait]
impl TimelineReadStore for DelayedRecall {
    async fn query(&self, q: TimelineReadQuery) -> Result<TimelineReadResult> {
        let seconds = match &q {
            TimelineReadQuery::RecallRunSearch(s) if !s.search_terms.is_empty() => {
                self.history_seconds
            }
            TimelineReadQuery::RecallRunContext(_) => self.context_seconds,
            _ => 0,
        };
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        self.inner.query(q).await
    }
}

#[tokio::test(start_paused = true)]
async fn recall_database_reads_allow_ninety_seconds_and_degrade_at_120_seconds() {
    for (history, context, elapsed, warning) in [
        (90, 0, 90, false),
        (121, 0, 120, true),
        (0, 90, 90, false),
        (0, 121, 120, true),
    ] {
        let store = Arc::new(RecordingTimelineStore::default());
        let r = run(
            1,
            "demo",
            "quartzsocket timeout",
            Some("quartzsocket timeout 修复"),
        );
        store
            .state
            .lock()
            .unwrap()
            .saved_prompt_runs
            .push(r.clone());
        let state = Arc::new(AppState {
            config: test_config(),
            memory_service: Arc::new(MemoryService::new(store.clone())),
            timeline_reader: Arc::new(DelayedRecall {
                inner: store,
                history_seconds: history,
                context_seconds: context,
            }),
        });
        let start = tokio::time::Instant::now();
        let result = recall(
            state,
            json!({"project":"demo","query":"quartzsocket timeout"}),
        )
        .await;
        assert_eq!(start.elapsed(), Duration::from_secs(elapsed));
        assert_eq!(result["similar_runs"][0]["prompt_run"]["id"], json!(r.id));
        let warnings = if history > 0 {
            &result["run_candidate_coverage"]["warnings"]
        } else {
            &result["recall_context"]["coverage"]["warnings"]
        };
        assert_eq!(
            !warnings.as_array().unwrap().is_empty(),
            warning,
            "{result}"
        );
        if !warning && context > 0 {
            assert_eq!(
                result["recall_context"]["runs"][0]["response_text"],
                "原始回复保持不变"
            );
        }
    }
}

#[async_trait::async_trait]
impl TimelineReadStore for FailedHistory {
    async fn query(&self, q: TimelineReadQuery) -> Result<TimelineReadResult> {
        if matches!(&q,TimelineReadQuery::RecallRunSearch(s) if !s.search_terms.is_empty()) {
            anyhow::bail!("history unavailable");
        }
        self.0.query(q).await
    }
}

#[tokio::test]
async fn failed_run_history_search_keeps_recent_results_and_reports_incomplete_coverage(
) -> Result<()> {
    let db = Arc::new(SqliteStore::open(":memory:").await?);
    db.bootstrap().await?;
    let r = run(
        1,
        "demo",
        "quartzsocket timeout",
        Some("quartzsocket timeout 修复"),
    );
    db.insert_prompt_run(&r).await?;
    let state = Arc::new(AppState {
        config: test_config(),
        memory_service: Arc::new(MemoryService::new(db.clone())),
        timeline_reader: Arc::new(FailedHistory(db)),
    });
    let result = recall(
        state,
        json!({"project":"demo","query":"quartzsocket timeout"}),
    )
    .await;
    assert_eq!(result["similar_runs"][0]["prompt_run"]["id"], json!(r.id));
    assert!(!result["run_candidate_coverage"]["warnings"]
        .as_array()
        .unwrap()
        .is_empty());
    Ok(())
}

#[tokio::test]
async fn matched_memory_sources_recall_old_tagged_runs_and_reject_foreign_links() -> Result<()> {
    let db = Arc::new(SqliteStore::open(":memory:").await?);
    db.bootstrap().await?;
    let mut m = sample_prompt_memory(
        Uuid::from_u128(500),
        "demo/retry",
        "quartzsocket retry",
        "quartzsocket retry 策略已实现",
    );
    m.project = Some("demo".into());
    db.insert_prompt_memory(&m).await?;
    let old = run(1, "demo", "继续", Some("完成"));
    db.insert_prompt_run(&old).await?;
    let foreign = run(2, "other", "quartzsocket retry", Some("quartzsocket retry"));
    db.insert_prompt_run(&foreign).await?;
    for (i, r) in [&old, &foreign].into_iter().enumerate() {
        db.upsert_prompt_memory_sources(&[PromptMemorySource {
            id: Uuid::from_u128(510 + i as u128),
            prompt_memory_id: m.id,
            prompt_run_id: r.id,
            project: Some("demo".into()),
            relation_role: "evidence".into(),
            created_at: Utc::now(),
        }])
        .await?;
    }
    for term in ["quartzsocket", "retry"] {
        let tag = prompt_run_tagging::build_prompt_run_tag(
            None,
            &old,
            "component",
            term,
            None,
            "human".into(),
            None,
            None,
            "active".into(),
            json!({}),
            old.created_at,
        )?;
        db.upsert_prompt_run_tag(&tag).await?;
    }
    for n in 100..135 {
        let recent = run(n, "demo", "新话题", Some("其他内容"));
        db.insert_prompt_run(&recent).await?;
        for k in 0..6 {
            let tag = prompt_run_tagging::build_prompt_run_tag(
                None,
                &recent,
                "component",
                &format!("noise-{k}"),
                None,
                "human".into(),
                None,
                None,
                "active".into(),
                json!({}),
                recent.created_at,
            )?;
            db.upsert_prompt_run_tag(&tag).await?;
        }
    }
    for args in [
        json!({"project":"demo","query":"quartzsocket retry"}),
        json!({"prompt_memory_id":m.id,"query":"quartzsocket retry"}),
    ] {
        let result = recall(app(db.clone()), args).await;
        assert_eq!(
            result["similar_runs"][0]["prompt_run"]["id"],
            json!(old.id),
            "{result}"
        );
        assert!(result["similar_runs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|h| h["prompt_run"]["project"] == "demo"));
        assert!(!result["similar_runs"][0]["matched_tags"]
            .as_array()
            .unwrap()
            .is_empty());
    }
    let result = recall(
        app(db),
        json!({"project":"demo","session_id":"different","query":"quartzsocket retry"}),
    )
    .await;
    assert!(result["similar_runs"].as_array().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn run_candidate_projection_bounds_unicode_text_and_preserves_full_detail() -> Result<()> {
    let db = SqliteStore::open(":memory:").await?;
    db.bootstrap().await?;
    let summary = "摘要".repeat(3000);
    let r = run(1, "demo", &"正文".repeat(10000), Some(&summary));
    db.insert_prompt_run(&r).await?;
    let rows = db
        .fetch(RecallRunSearchQuery {
            runs: PromptRunReadQuery::by_id(r.id.to_string()),
            search_terms: vec![],
        })
        .await?;
    assert_eq!(rows[0].request_text.chars().count(), 16000);
    assert_eq!(
        rows[0].response_summary.as_ref().unwrap().chars().count(),
        4000
    );
    assert!(rows[0].response_text.is_none() && rows[0].metadata == json!({}));
    let full = db
        .fetch(PromptRunReadQuery::by_id(r.id.to_string()))
        .await?;
    assert_eq!(full[0].request_text, r.request_text);
    assert_eq!(full[0].response_text, r.response_text);
    Ok(())
}

#[tokio::test]
async fn run_history_search_preserves_exact_phrase_weight_case_and_matches_past_projection_limit(
) -> Result<()> {
    let db = SqliteStore::open(":memory:").await?;
    db.bootstrap().await?;
    let mut old = run(
        1,
        "demo",
        &format!("{} quartzSocket RETRY", "原始记录".repeat(5000)),
        None,
    );
    old.response_text = Some("原始正文".into());
    db.insert_prompt_run(&old).await?;
    for n in 2..55 {
        db.insert_prompt_run(&run(n, "demo", "quartzsocket note retry", Some("LATENCY")))
            .await?;
    }
    let scope = PromptRunReadQuery {
        id: None,
        project: Some("demo".into()),
        limit: 2,
        ..PromptRunReadQuery::by_id("")
    };
    let hits = db
        .fetch(RecallRunSearchQuery {
            runs: scope.clone(),
            search_terms: vec![
                "QUARTZSOCKET retry".into(),
                "quartzsocket".into(),
                "retry".into(),
                "latency".into(),
            ],
        })
        .await?;
    assert_eq!(
        hits[0].id, old.id,
        "full phrase weight must beat many newer partial matches"
    );
    assert_eq!(hits[1].id, Uuid::from_u128(54));
    assert!(
        !hits[0].request_text.contains("quartzSocket"),
        "matching uses full stored text even beyond the candidate projection"
    );
    // Re-registering the per-query scorer must not reuse the previous query's terms.
    assert!(db
        .fetch(RecallRunSearchQuery {
            runs: scope,
            search_terms: vec!["absent-token".into()]
        })
        .await?
        .is_empty());
    Ok(())
}
