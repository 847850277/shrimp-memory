use serde_json::json;

use super::*;
use crate::{domain::deterministic_memory_topic_id, storage::query::RecallMemoryQuery};

#[tokio::test]
async fn run_history_search_binds_scope_and_literals_and_only_loads_lightweight_candidates() {
    use crate::storage::query::RecallRunSearchQuery;
    let db = RecordingExecutor::new(Ok(0), None);
    let literal = "case_%'\\路径";
    let mut q = RecallRunSearchQuery {
        runs: PromptRunReadQuery {
            project: Some("demo".into()),
            session_id: Some("session".into()),
            ..PromptRunReadQuery::by_prompt_memory("memory-id", 40)
        },
        search_terms: vec![literal.into(), "部署".into()],
    };
    PromptRunMapper::search_query(&db, &q).await.unwrap();
    let (sql, args) = db.statements.lock().unwrap().pop().unwrap();
    assert!(
        !sql.contains("PARTITION BY") && sql.contains("match_score > 0"),
        "{sql}"
    );
    assert!(sql.contains("LOCATE(?,") && !sql.contains("LOWER(") && !sql.contains(literal));
    assert!(
        sql.contains("NO_MERGE(scored)") && sql.contains("NO_DERIVED_CONDITION_PUSHDOWN(scored)")
    );
    assert!(sql.contains("AND project = ?") && sql.contains("AND session_id = ?"));
    assert!(sql.contains("prompt_memory_sources") && args.contains(&Value::from("memory-id")));
    assert!(args.contains(&Value::from(literal)) && args.contains(&Value::from("部署")));
    assert!(
        sql.contains("CONCAT_WS(CHAR(10), request_text, response_summary)")
            && sql.contains("NULL AS response_text"),
        "{sql}"
    );
    assert!(!sql.contains("JSON_EXTRACT(metadata") && !sql.contains("CAST(metadata"));
    assert!(
        sql.contains("LEFT(request_text, 16000)") && sql.contains("LEFT(response_summary, 4000)")
    );
    assert!(sql.contains("'{}' AS metadata") && sql.contains("1 AS recall_response_text_is_null"));
    assert_eq!(args.last().unwrap().as_u64(), Some(40));
    q.runs.project = None;
    PromptRunMapper::search_query(&db, &q).await.unwrap();
    let (sql, _) = db.statements.lock().unwrap().pop().unwrap();
    let normalized = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        normalized.contains("PARTITION BY owner_project")
            && normalized.contains("ORDER BY best.project_rank"),
        "{sql}"
    );
    assert!(sql.contains("NO_MERGE(scored)"));
    q.search_terms.clear();
    PromptRunMapper::search_query(&db, &q).await.unwrap();
    let (sql, _) = db.statements.lock().unwrap().pop().unwrap();
    assert!(!sql.contains("WITH scored") && sql.contains("LEFT(request_text, 16000)"));
    assert!(sql.contains("ORDER BY created_at DESC, id DESC"));
}

#[tokio::test]
async fn recall_context_sql_binds_literal_terms_and_loads_originals_without_tool_metadata() {
    use crate::storage::query::RecallRunContextQuery;
    let db = RecordingExecutor::new(Ok(0), None);
    let literal = "literal_%'\\";
    let query = RecallRunContextQuery {
        runs: crate::storage::PromptRunReadQuery {
            project: Some("project's name".into()),
            ..crate::storage::PromptRunReadQuery::by_session("same-session", 8)
        },
        after_created_at: Some("2026-01-01 08:00:00.000000".into()),
        search_terms: vec![literal.into()],
        original_text: true,
    };
    PromptRunMapper::context_query(&db, &query).await.unwrap();
    let (sql, args) = db.statements.lock().unwrap().pop().unwrap();
    assert!(sql.contains("LOCATE(LOWER(?)"), "{sql}");
    assert!(sql.contains("created_at > ?"));
    assert!(sql.contains("project = ?") && sql.contains("session_id = ?"));
    assert!(sql.contains("'{}' AS metadata"));
    assert!(!sql.contains("CASE WHEN response_summary IS NULL THEN response_text"));
    assert!(!sql.contains("CAST(metadata AS CHAR)"));
    assert!(!sql.contains(literal) && args.contains(&Value::from(literal)));
    assert_eq!(args.last(), Some(&Value::from(8_u64)));
}

fn row(id: Uuid, status: &str) -> serde_json::Value {
    json!({"id":id, "project":"demo","scope_key":"demo/a","title":"标题","prompt":"正文","status":status,
           "metadata":"{}", "revision_no":1, "updated_at":"2026-06-15 12:00:00.000000", "created_at":"2026-06-15 12:00:00.000000"})
}

fn rows(data: serde_json::Value) -> Value {
    if let serde_json::Value::Array(items) = data {
        return Value::Array(items.into_iter().map(rows).collect());
    }
    let revision = data.get("revision_no").and_then(serde_json::Value::as_u64);
    let mut value = rbs::to_value(data).unwrap();
    if let Some(revision) = revision {
        value["revision_no"] = Value::U32(revision as u32);
    }
    value
}

#[tokio::test]
async fn full_tree_and_run_tags_use_limits_within_mysql_signed_range() {
    let db = RecordingExecutor::new(Ok(0), None);
    let memories = (1..=250)
        .map(|n| row(Uuid::from_u128(n), "active"))
        .collect::<Vec<_>>();
    db.replies.lock().unwrap().extend([
        Value::Array(vec![]),
        rows(json!(memories)),
        Value::Array(vec![]),
    ]);
    let tree = console::project_tree_in_transaction(&db, "demo", false, "")
        .await
        .unwrap();
    assert_eq!(tree.topics.iter().flat_map(|t| &t.memories).count(), 250);
    PromptRunTagMapper::query(
        &db,
        &crate::storage::PromptRunTagReadQuery::all_by_prompt_run("run"),
    )
    .await
    .unwrap();
    let statements = db.statements.lock().unwrap();
    let limited = statements
        .iter()
        .filter(|(sql, _)| sql.contains("LIMIT ?"))
        .collect::<Vec<_>>();
    assert_eq!(limited.len(), 3);
    for (sql, args) in limited {
        // Full reads must keep their unbounded intent without binding u64::MAX.
        assert_eq!(
            args.last().unwrap().as_u64(),
            Some(i64::MAX as u64),
            "{sql}"
        );
    }
}

#[tokio::test]
async fn memory_keywords_bind_literal_patterns_and_limit_only_active_history_in_scope() {
    let db = RecordingExecutor::new(Ok(0), None);
    let literal = r"50%_off!\path's";
    let mut q = RecallMemoryQuery {
        memory_id: None,
        project: None,
        search_terms: vec![literal.into(), "路径".into()],
        limit: 20,
        context_order: false,
    };
    for (project, limit, history_limit) in [
        (None, 20, 100),
        (Some("demo"), 150, 150),
        (Some("demo"), 200, 200),
    ] {
        q.project = project.map(str::to_owned);
        q.limit = limit;
        PromptMemoryMapper::recall_candidates(&db, &q)
            .await
            .unwrap();
        let (sql, args) = db.statements.lock().unwrap().pop().unwrap();
        assert!(sql.contains("UNION DISTINCT SELECT candidate_id FROM keyword_matches"));
        assert!(sql.contains("WHERE m.status = 'active' AND m.invalid_at IS NULL"));
        assert!(sql.contains("t.project = m.project AND t.status = 'active'"));
        assert_eq!(sql.contains("AND m.project = ?"), project.is_some());
        assert_eq!(sql.contains("AND project = ?"), project.is_some());
        assert!(sql.contains("PARTITION BY project"));
        assert!(sql.contains(
            "ORDER BY project_rank, match_score DESC, updated_at DESC, candidate_id DESC"
        ));
        assert!(sql.contains("JSON_REMOVE(metadata, '$.history')"));
        assert!(!sql.contains("CAST(metadata AS CHAR)"));
        assert_eq!(sql.matches("LIMIT ?").count(), 2);
        assert!(!sql.contains(literal) && !sql.contains("路径") && !sql.contains("prompt_runs"));
        for column in [
            "m.title",
            "m.prompt",
            "m.scope_key",
            "m.rationale",
            "m.remark",
            "t.title",
            "t.topic_key",
        ] {
            assert_eq!(
                sql.matches(&format!("{column} LIKE ? ESCAPE '!'")).count(),
                2
            );
        }
        let first = args
            .iter()
            .position(|v| v == &Value::from(r"%50!%!_off!!!\path's%"))
            .unwrap();
        assert_eq!(args[first - 1].as_u64(), Some(limit));
        for (i, pattern) in [r"%50!%!_off!!!\path's%", "%路径%"].iter().enumerate() {
            let offset = first + i * 7;
            assert!(args[offset..offset + 7]
                .iter()
                .all(|v| v == &Value::from(*pattern)));
        }
        assert_eq!(args.last().unwrap().as_u64(), Some(history_limit));
    }
    for (context_order, memory_id) in [(true, None), (false, Some(Uuid::new_v4().to_string()))] {
        q.memory_id = memory_id;
        q.context_order = context_order;
        PromptMemoryMapper::recall_candidates(&db, &q)
            .await
            .unwrap();
        let (sql, _) = db.statements.lock().unwrap().pop().unwrap();
        assert!(!sql.contains(" LIKE ") && !sql.contains("keyword_matches"));
    }
}

#[tokio::test]
async fn recall_reads_bind_candidate_ids_scope_and_limits() {
    use crate::storage::{PromptMemorySourceReadQuery, PromptRunTagReadQuery};
    let db = RecordingExecutor::new(Ok(0), None);
    let first = Uuid::new_v4().to_string();
    let second = Uuid::new_v4().to_string();
    let ids = vec![first.clone(), second.clone()];
    for project in [None, Some("demo".to_owned())] {
        MemoryTopicMapper::query(
            &db,
            &MemoryTopicReadQuery {
                ids: ids.clone(),
                id: None,
                project: project.clone(),
                topic_key: None,
                status: Some("active".into()),
                limit: 2,
            },
        )
        .await
        .unwrap();
        PromptMemorySourceMapper::query(
            &db,
            &PromptMemorySourceReadQuery {
                prompt_memory_ids: ids.clone(),
                prompt_memory_id: None,
                prompt_run_id: None,
                project: project.clone(),
                relation_role: None,
                limit: 1000,
            },
        )
        .await
        .unwrap();
        let mut tags = PromptRunTagReadQuery::by_prompt_run(&first, 200);
        tags.prompt_run_id = None;
        tags.prompt_run_ids = ids.clone();
        tags.project = project.clone();
        PromptRunTagMapper::query(&db, &tags).await.unwrap();
        let mut runs = PromptRunReadQuery::by_session("session", 100);
        runs.ids = ids.clone();
        runs.project = project.clone();
        PromptRunMapper::query(&db, &runs).await.unwrap();
        let mut memories = PromptMemoryReadQuery::by_id(&first);
        memories.project = project.clone();
        read_prompt_memories(&db, &memories, false).await.unwrap();

        let sql = db.statements.lock().unwrap().drain(..).collect::<Vec<_>>();
        for ((sql, args), (predicate, limit)) in sql.iter().zip([
            ("id IN", 2),
            ("prompt_memory_id IN", 1000),
            ("prompt_run_id IN", 200),
            ("id IN", 100),
            ("id = ?", 1),
        ]) {
            assert!(sql.contains(predicate) && sql.contains("LIMIT ?"), "{sql}");
            assert_eq!(sql.contains("AND project = ?"), project.is_some(), "{sql}");
            assert_eq!(args.last().unwrap().as_u64(), Some(limit));
            if predicate.ends_with(" IN") {
                assert!(
                    args.contains(&Value::from(first.clone()))
                        && args.contains(&Value::from(second.clone()))
                );
            }
            assert_eq!(args.contains(&Value::from("demo")), project.is_some());
        }
    }
}

#[tokio::test]
async fn key_drilldown_pages_past_unrelated_legacy_rows_before_applying_result_limit() {
    let db = RecordingExecutor::new(Ok(0), None);
    let mut query = PromptMemoryReadQuery::by_id("");
    query.id = None;
    query.topic_key = Some("transport".into());
    query.limit = 2;
    let newer: Vec<_> = (100..132)
        .rev()
        .map(|n| rows(row(Uuid::from_u128(n), "active")))
        .collect();
    let mut legacy = row(Uuid::from_u128(2), "active");
    legacy["scope_key"] = json!("project/demo/Transport/policy");
    let mut registered = row(Uuid::from_u128(1), "active");
    registered["catalog_key"] = json!("transport");
    registered["project"] = json!("other");
    db.replies
        .lock()
        .unwrap()
        .extend([Value::Array(newer), rows(json!([legacy, registered]))]);
    let matches = read_prompt_memories(&db, &query, false).await.unwrap();
    assert_eq!(
        matches.iter().map(|m| m.id).collect::<Vec<_>>(),
        [Uuid::from_u128(2), Uuid::from_u128(1)]
    );
    let statements = db.statements.lock().unwrap();
    assert_eq!(statements.len(), 2);
    let (first, params) = &statements[0];
    assert!(
        first.contains("t.catalog_project = prompt_memories.project")
            && first.contains("t.catalog_key = ?")
    );
    assert!(first.contains("ORDER BY updated_at DESC, id DESC LIMIT ?"));
    assert_eq!(params.last().unwrap().as_u64(), Some(32));
    let (next, args) = &statements[1];
    assert!(next.contains("updated_at < ?") && next.contains("id < ?"));
    assert!(args.contains(&Value::from(Uuid::from_u128(100).to_string())));
}

#[tokio::test]
async fn curation_sql_locks_memory_and_only_changes_requested_fields() {
    let id = Uuid::new_v4();
    let db = RecordingExecutor::new(Ok(1), None);
    let mut edited = row(id, "active");
    edited["remark"] = json!("curated");
    db.replies.lock().unwrap().extend([
        rows(json!([{"id":id}])),
        rows(json!([row(id, "active")])),
        rows(json!([edited])),
    ]);
    let patch: CurateMemory = serde_json::from_value(json!({"remark":"curated"})).unwrap();
    let result = governance::curate_in_transaction(&db, id, &patch)
        .await
        .unwrap();
    assert_eq!(result.remark.as_deref(), Some("curated"));
    let sql = db.statements.lock().unwrap();
    assert!(sql[0].0.ends_with("FOR UPDATE"));
    let writes: Vec<_> = sql
        .iter()
        .filter(|(s, _)| s.starts_with("UPDATE"))
        .collect();
    assert_eq!(writes.len(), 1);
    let (statement, args) = writes[0];
    assert!(statement.contains("WHERE id = ?"));
    assert!(!statement.contains("version_no"));
    assert!(!statement.contains("prompt ="));
    assert!(!statement.contains("metadata"));
    assert_eq!(args[0], Value::Null);
    assert_eq!(args[1], Value::Bool(false));
    assert_eq!(args[3], Value::Bool(false));
    assert_eq!(args[5], Value::Bool(true));
    assert_eq!(args[6], Value::from("curated"));
    assert_eq!(args[7], Value::Null);
}

#[tokio::test]
async fn merge_sql_validates_before_writing_and_scopes_moves_and_archive() {
    let source = deterministic_memory_topic_id("demo", "old");
    let target = deterministic_memory_topic_id("demo", "new");
    let request: MergeTopics =
        serde_json::from_value(json!({"project":"demo","source_topic_keys":["old","new"],
        "source_topic_ids":[target],"target_topic_key":"new","reason":"相同模块"}))
        .unwrap();
    let invalid = RecordingExecutor::new(Ok(0), None);
    assert!(governance::merge_in_transaction(&invalid, &request)
        .await
        .is_err());
    assert!(invalid
        .statements
        .lock()
        .unwrap()
        .iter()
        .all(|(sql, _)| sql.starts_with("SELECT")));
    let db = RecordingExecutor::new(Ok(3), None);
    db.replies.lock().unwrap().extend([
        rows(json!([{"id":source,"topic_key":"old"}])),
        rows(json!([])),
        rows(json!([{"id":target}])),
    ]);
    let result = governance::merge_in_transaction(&db, &request)
        .await
        .unwrap();
    assert_eq!(result.moved_memories, 3);
    assert_eq!(result.source_topic_ids.len(), 1);
    let sql = db.statements.lock().unwrap();
    assert!(sql[0].0.ends_with("FOR UPDATE"));
    assert!(sql[2].0.contains("ON DUPLICATE KEY UPDATE"));
    assert!(sql[4].0.contains(
        "SET revision_no = revision_no + 1, topic_id = ? WHERE project = ? AND topic_id = ?"
    ));
    assert_eq!(
        sql[4].1,
        vec![
            target.to_string().into(),
            "demo".into(),
            source.to_string().into()
        ]
    );
    assert!(sql[5].0.contains("JSON_SET(metadata"));
    assert!(sql[5].0.contains("WHERE project = ? AND id = ?"));
    assert!(sql
        .iter()
        .all(|(s, _)| !s.contains("prompt_runs") && !s.contains("prompt_memory_sources")));
}

#[tokio::test]
async fn inferred_topic_merge_binds_only_locked_project_rows_and_keeps_an_archive() {
    let source = deterministic_memory_topic_id("demo", "old");
    let target = deterministic_memory_topic_id("demo", "new");
    let memory = Uuid::new_v4();
    let request: MergeTopics = serde_json::from_value(
        json!({"project":"demo","source_topic_ids":[source],"target_topic_key":"new"}),
    )
    .unwrap();
    let db = RecordingExecutor::new(Ok(1), None);
    db.replies.lock().unwrap().extend([
        rows(json!([])),
        rows(json!([{"id":memory,"scope_key":"project/demo/old","metadata_key":null,"metadata_title":"旧模块"}])),
        rows(json!([{"id":target}])),
        rows(json!([{"id":source}])),
    ]);
    governance::merge_in_transaction(&db, &request)
        .await
        .unwrap();
    let calls = db.statements.lock().unwrap();
    let (sql, args) = calls
        .iter()
        .find(|(sql, _)| sql.contains("AND id IN ("))
        .unwrap();
    assert!(sql.contains("project = ? AND (topic_id IS NULL OR topic_id = '')"));
    assert_eq!(
        args,
        &vec![
            target.to_string().into(),
            "demo".into(),
            memory.to_string().into()
        ]
    );
    assert!(calls.last().unwrap().0.contains("status = 'archived'"));
}

#[tokio::test]
async fn recall_projections_skip_large_payloads_but_detail_reads_keep_them() {
    let db = RecordingExecutor::new(Ok(0), None);
    let memory = crate::storage::PromptMemoryReadQuery::by_id("memory");
    for recall in [false, true] {
        read_prompt_memories(&db, &memory, recall).await.unwrap();
        let (sql, _) = db.statements.lock().unwrap().pop().unwrap();
        assert_eq!(sql.contains("JSON_REMOVE(metadata, '$.history')"), recall);
        assert_eq!(sql.contains("CAST(metadata AS CHAR)"), !recall);
        assert!(sql.contains("prompt,"));
        for field in ["environment", "fact_time", "verification_status"] {
            assert!(!sql.contains(field));
        }
    }
    let run = crate::storage::PromptRunReadQuery::by_id("run");
    PromptRunMapper::recall_query(&db, &run).await.unwrap();
    let (sql, _) = db.statements.lock().unwrap().pop().unwrap();
    assert!(sql.contains("CASE WHEN response_summary IS NULL THEN response_text ELSE NULL END"));
    assert!(sql.contains("JSON_OBJECT('tool_call_count'"));
    assert!(!sql.contains("CAST(metadata AS CHAR)"));
    assert!(sql.contains("request_text,"));
    PromptRunMapper::query(&db, &run).await.unwrap();
    let (sql, _) = db.statements.lock().unwrap().pop().unwrap();
    assert!(sql.contains("CAST(metadata AS CHAR)"));
    assert!(!sql.contains("JSON_OBJECT"));
}
