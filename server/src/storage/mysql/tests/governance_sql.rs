use serde_json::json;

use super::*;
use crate::{domain::deterministic_memory_topic_id, storage::query::RecallMemoryQuery};

fn row(id: Uuid, status: &str) -> serde_json::Value {
    json!({"id":id, "project":"demo","scope_key":"demo/a","title":"标题","prompt":"正文","status":status,
           "metadata":"{}", "created_at":"2026-06-15 12:00:00.000000"})
}

fn rows(data: serde_json::Value) -> Value {
    rbs::to_value(data).unwrap()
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
    assert_eq!(tree.topics.iter().flat_map(|t| &t.series).count(), 250);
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
async fn recall_mapper_returns_series_max_before_limit_and_orders_context() {
    let id = Uuid::new_v4();
    let db = RecordingExecutor::new(Ok(1), None);
    let mut record = rows(row(id, "active"));
    record["latest_version_no"] = Value::U32(7);
    for (project, context_order) in [(Some("demo"), true), (Some("demo"), false), (None, false)] {
        db.replies
            .lock()
            .unwrap()
            .push_back(Value::Array(vec![record.clone()]));
        let out = PromptMemoryMapper::recall_candidates(
            &db,
            &RecallMemoryQuery {
                memory_id: None,
                project: project.map(String::from),
                search_terms: Vec::new(),
                limit: 1,
                context_order,
            },
        )
        .await
        .unwrap();
        assert_eq!(out[0].latest_version_no, Some(7));
        assert_eq!(
            out.into_iter().next().unwrap().into_domain().unwrap().id,
            id
        );
        let statements = db.statements.lock().unwrap();
        let (sql, args) = statements.last().unwrap();
        if context_order {
            assert!(sql.contains("MAX(version_no)") && sql.contains("GROUP BY project, series_id"));
            assert!(sql.contains("heads.series_project <=> prompt_memories.project"));
            assert!(sql.contains("FIELD(verification_status"));
        } else {
            assert!(
                sql.contains("MAX(v.version_no)")
                    && sql.contains("v.project <=> prompt_memories.project")
            );
            assert!(sql.contains("root.id = candidates.series_id"));
            assert!(sql.contains("LIMIT ?") && sql.contains(") AS candidates"));
        }
        let predicates = if project.is_none() {
            0
        } else if context_order {
            2
        } else {
            1
        };
        assert_eq!(sql.matches("AND project = ?").count(), predicates);
        assert_eq!(args.len(), predicates + 1);
        assert_eq!(args.last().unwrap().as_u64(), Some(1));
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
        assert!(sql.contains("UNION DISTINCT SELECT candidate_id, series_id FROM keyword_matches"));
        assert!(sql.contains("WHERE m.status = 'active' AND m.invalid_at IS NULL"));
        assert!(sql.contains("t.project = m.project AND t.status = 'active'"));
        assert_eq!(sql.contains("AND m.project = ?"), project.is_some());
        assert_eq!(sql.contains("AND project = ?"), project.is_some());
        assert!(sql.contains("ORDER BY match_priority, m.created_at DESC, m.id DESC LIMIT ?"));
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
            let offset = first + i * 8;
            assert!(args[offset..offset + 7]
                .iter()
                .all(|v| v == &Value::from(*pattern)));
            assert_eq!(args[offset + 7].as_u64(), Some(i as u64));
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
        memories.knowledge_series_id = Some(first.clone());
        read_prompt_memories(&db, &memories).await.unwrap();

        let sql = db.statements.lock().unwrap().drain(..).collect::<Vec<_>>();
        for ((sql, args), (predicate, limit)) in sql.iter().zip([
            ("id IN", 2),
            ("prompt_memory_id IN", 1000),
            ("prompt_run_id IN", 200),
            ("id IN", 100),
            ("knowledge_series_id = ?", 1),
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
    let matches = read_prompt_memories(&db, &query).await.unwrap();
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
    assert!(first.contains("ORDER BY created_at DESC, id DESC LIMIT ?"));
    assert_eq!(params.last().unwrap().as_u64(), Some(32));
    let (next, args) = &statements[1];
    assert!(next.contains("created_at < ?") && next.contains("id < ?"));
    assert!(args.contains(&Value::from(Uuid::from_u128(100).to_string())));
}

#[tokio::test]
async fn curation_sql_locks_memory_and_only_changes_requested_fields() {
    let id = Uuid::new_v4();
    let db = RecordingExecutor::new(Ok(1), None);
    let mut edited = row(id, "active");
    edited["verification_status"] = json!("verified_local");
    db.replies.lock().unwrap().extend([
        rows(json!([{"id":id}])),
        rows(json!([row(id, "active")])),
        rows(json!([edited])),
    ]);
    let patch: CurateMemory =
        serde_json::from_value(json!({"verification_status":"verified_local"})).unwrap();
    let result = governance::curate_in_transaction(&db, id, &patch)
        .await
        .unwrap();
    assert_eq!(result.verification_status, "verified_local");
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
    assert_eq!(args[5], Value::from("verified_local"));
    assert_eq!(args[7], Value::Bool(false));
    assert_eq!(args[9], Value::Null);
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
    assert!(sql[4]
        .0
        .contains("SET topic_id = ? WHERE project = ? AND topic_id = ?"));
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
