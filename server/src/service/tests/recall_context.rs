use super::*;
use crate::{
    api::CreatePromptRunRequest,
    mcp::McpToolRegistry,
    storage::{
        query::RecallRunContextQuery, sqlite::SqliteStore, PromptRunReadQuery, TimelineReadQuery,
        TimelineReadResult, TimelineReadStore, TimelineReadStoreExt,
    },
    web::AppState,
};
use serde_json::Value;

fn id(n: u128) -> Uuid {
    Uuid::from_u128(n)
}
fn at(day: i64) -> chrono::DateTime<Utc> {
    "2026-01-01T00:00:00Z"
        .parse::<chrono::DateTime<Utc>>()
        .unwrap()
        + ChronoDuration::days(day)
}

fn run(
    n: u128,
    project: &str,
    session: &str,
    day: i64,
    request: &str,
    response: &str,
) -> PromptRun {
    serde_json::from_value::<CreatePromptRunRequest>(json!({
        "id":id(n), "project":project, "source":"test", "session_id":session,
        "request_text":request, "response_text":response, "response_summary":"一句话摘要不含原文细节",
        "metadata":{"tool_calls":[{"payload":"large-tool-data".repeat(1000)}]},
        "created_at":at(day), "outcome":"success"
    })).unwrap().into_domain()
}

async fn fixture() -> Result<(Arc<AppState>, Arc<SqliteStore>, PromptMemory)> {
    let db = Arc::new(SqliteStore::open(":memory:").await?);
    db.bootstrap().await?;
    let mut memory = sample_prompt_memory(
        id(1),
        "project/demo/timeout",
        "quartzsocket timeout",
        "quartzsocket 超时已改为 120 秒，尚未部署。",
    );
    memory.project = Some("demo".into());
    memory.updated_at = at(300); // A rebuild today does not make old facts newer.
    db.insert_prompt_memory(&memory).await?;
    let source = run(
        10,
        "demo",
        "work",
        0,
        "quartzsocket timeout 改到 120 秒",
        "已改完，尚未部署。完整原文细节：保留请求和回复。",
    );
    db.insert_prompt_run(&source).await?;
    db.upsert_prompt_memory_sources(&[PromptMemorySource {
        id: id(2),
        prompt_memory_id: memory.id,
        prompt_run_id: source.id,
        project: memory.project.clone(),
        relation_role: "evidence".into(),
        created_at: at(300),
    }])
    .await?;
    let state = Arc::new(AppState {
        config: test_config(),
        memory_service: Arc::new(MemoryService::new(db.clone())),
        timeline_reader: db.clone(),
    });
    Ok((state, db, memory))
}

async fn recall(state: Arc<AppState>, args: Value) -> Value {
    let result = McpToolRegistry::new()
        .call(state, "memory_find_similar_work", Some(args))
        .await;
    assert_ne!(result.is_error, Some(true), "{:?}", result.content);
    result.structured_content.unwrap()
}

#[tokio::test]
async fn recall_context_preserves_background_and_finds_originals_and_buried_confirmation(
) -> Result<()> {
    let (state, db, memory) = fixture().await?;
    let records = [
        run(
            11,
            "demo",
            "work",
            1,
            "这些数据库改动需要再做什么？",
            "推送并部署后才会生效。",
        ),
        run(
            12,
            "demo",
            "work",
            2,
            "我都推送部署了",
            "收到，改动已由用户确认部署。",
        ),
        run(
            13,
            "demo",
            "different-session",
            3,
            "quartzsocket timeout 已上线",
            "保留请求正文，120 秒配置生效。",
        ),
        run(
            14,
            "foreign",
            "work",
            4,
            "quartzsocket timeout 已上线",
            "另一个项目的更新，不能混入。",
        ),
    ];
    for r in &records {
        db.insert_prompt_run(r).await?;
    }
    // The useful short confirmation lies beyond the old recent-20 window,
    // including the recent window of the source session itself.
    for n in 0..35 {
        db.insert_prompt_run(&run(
            100 + n,
            "demo",
            "work",
            10 + n as i64,
            "新的无关话题",
            "其他工作内容",
        ))
        .await?;
    }
    let value = recall(
        state,
        json!({"project":"demo","query":"quartzsocket timeout","result_limit":1}),
    )
    .await;
    assert_eq!(
        value["similar_prompt_memories"][0]["prompt_memory"]["prompt"],
        memory.prompt
    );
    assert!(value.get("similar_runs").is_some() && value.get("matched_topics").is_some());
    let context = &value["recall_context"];
    let background = &context["backgrounds"][0];
    assert_eq!(background["role"], "historical_background");
    assert_eq!(background["latest_source_created_at"], json!(at(0)));
    let refs = background["related_runs"].as_array().unwrap();
    assert!(refs
        .iter()
        .any(|r| r["run_id"] == json!(id(12)) && r["relation"] == "same_session_after_source"));
    assert!(refs
        .iter()
        .any(|r| r["run_id"] == json!(id(13)) && r["relation"] == "keyword_after_source"));
    assert!(!refs.iter().any(|r| r["run_id"] == json!(id(14))));
    let originals = context["runs"].as_array().unwrap();
    let source = originals.iter().find(|r| r["id"] == json!(id(10))).unwrap();
    assert!(source["response_text"]
        .as_str()
        .unwrap()
        .contains("完整原文细节"));
    let confirmation = originals.iter().find(|r| r["id"] == json!(id(12))).unwrap();
    assert_eq!(confirmation["request_text"], "我都推送部署了");
    assert_eq!(
        confirmation["response_text"],
        records[1].response_text.clone().unwrap()
    );
    assert!(originals
        .iter()
        .all(|r| r["project"] == "demo" && r.get("metadata").is_none()));
    assert_eq!(context["coverage"]["complete_history"], false);
    // Retrieval neither rewrites the old card nor consumes pending runs.
    assert_eq!(
        db.get_prompt_memory(memory.id).await?.unwrap().prompt,
        memory.prompt
    );
    assert!(db
        .get_prompt_run(id(12))
        .await?
        .unwrap()
        .memory_extracted_at
        .is_none());
    Ok(())
}

#[tokio::test]
async fn recall_context_respects_session_and_marks_missing_request_and_long_originals() -> Result<()>
{
    let (state, db, _) = fixture().await?;
    let long = "原文🚀\n".repeat(10_000);
    db.insert_prompt_run(&run(
        11,
        "demo",
        "work",
        1,
        "[missing captured user request]",
        &long,
    ))
    .await?;
    db.insert_prompt_run(&run(
        12,
        "demo",
        "elsewhere",
        2,
        "quartzsocket timeout",
        "别的会话",
    ))
    .await?;
    db.insert_prompt_run(&run(
        13,
        "demo",
        "work",
        3,
        "[missing captured user request]",
        r#"{"suggestion":"下一步部署吧"}"#,
    ))
    .await?;
    let value = recall(
        state.clone(),
        json!({"project":"demo","session_id":"work","query":"quartzsocket timeout"}),
    )
    .await;
    let originals = value["recall_context"]["runs"].as_array().unwrap();
    assert!(originals.iter().all(|r| r["session_id"] == "work"));
    let text = originals.iter().find(|r| r["id"] == json!(id(11))).unwrap();
    assert_eq!(text["request_missing"], true);
    assert!(text["request_text"].is_null());
    assert_eq!(text["response_text_truncated"], true);
    assert!(long.starts_with(text["response_text"].as_str().unwrap()));
    let suggestion = originals.iter().find(|r| r["id"] == json!(id(13))).unwrap();
    assert_eq!(suggestion["record_kind"], "suggestion_only");
    let detail = McpToolRegistry::new()
        .call(
            state,
            "memory_get_prompt_run_detail",
            Some(json!({"prompt_run_id":id(11),"include_prompt_memory":false})),
        )
        .await;
    assert_eq!(
        detail.structured_content.unwrap()["prompt_run_detail"]["prompt_run"]["response_text"],
        long
    );
    Ok(())
}

#[tokio::test]
async fn recall_context_literal_search_keeps_scope_time_and_original_projection() -> Result<()> {
    let (_, db, _) = fixture().await?;
    let literal = "literal_%'\\";
    for r in [
        run(20, "demo", "work", 1, "check", literal),
        run(21, "demo", "work", -1, literal, "too old"),
        run(22, "other", "work", 1, literal, "foreign"),
        run(
            23,
            "demo",
            "work",
            1,
            "literal whatever",
            "wildcards must not match",
        ),
        run(24, "demo", "elsewhere", 1, literal, "different session"),
    ] {
        db.insert_prompt_run(&r).await?;
    }
    let rows = db
        .fetch(RecallRunContextQuery {
            runs: PromptRunReadQuery {
                project: Some("demo".into()),
                ..PromptRunReadQuery::by_session("work", 10)
            },
            after_created_at: Some(crate::storage::model::format_mysql_datetime(at(0))),
            search_terms: vec![literal.into()],
            original_text: true,
        })
        .await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, id(20));
    assert_eq!(rows[0].response_text.as_deref(), Some(literal));
    assert_eq!(rows[0].metadata, json!({}));
    Ok(())
}

struct UnavailableContext(Arc<dyn TimelineReadStore>);
#[async_trait::async_trait]
impl TimelineReadStore for UnavailableContext {
    async fn query(&self, q: TimelineReadQuery) -> Result<TimelineReadResult> {
        if matches!(q, TimelineReadQuery::RecallRunContext(_)) {
            anyhow::bail!("context read unavailable")
        }
        self.0.query(q).await
    }
}

#[tokio::test]
async fn recall_context_read_failure_retains_memory_and_explicitly_reports_missing_evidence(
) -> Result<()> {
    let (state, db, memory) = fixture().await?;
    let failing = Arc::new(AppState {
        config: state.config.clone(),
        memory_service: state.memory_service.clone(),
        timeline_reader: Arc::new(UnavailableContext(db)),
    });
    let value = recall(
        failing,
        json!({"project":"demo","query":"quartzsocket timeout"}),
    )
    .await;
    assert_eq!(
        value["similar_prompt_memories"][0]["prompt_memory"]["id"],
        json!(memory.id)
    );
    assert!(!value["recall_context"]["backgrounds"][0]["warnings"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(value["recall_context"]["runs"]
        .as_array()
        .unwrap()
        .is_empty());
    Ok(())
}

#[tokio::test]
async fn recall_context_supplies_original_run_even_without_a_matching_memory() -> Result<()> {
    let (state, db, _) = fixture().await?;
    db.insert_prompt_run(&run(
        77,
        "demo",
        "unrelated",
        2,
        "helios-widget 配置",
        "原始回复明确端口是 2345",
    ))
    .await?;
    let value = recall(state, json!({"project":"demo","query":"helios-widget"})).await;
    assert!(value["similar_prompt_memories"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(value["recall_context"]["query_run_ids"][0], json!(id(77)));
    let originals = value["recall_context"]["runs"].as_array().unwrap();
    assert_eq!(
        originals.len(),
        1,
        "unrelated recent runs must not become query evidence"
    );
    assert_eq!(originals[0]["id"], json!(id(77)));
    assert_eq!(originals[0]["response_text"], "原始回复明确端口是 2345");
    Ok(())
}
