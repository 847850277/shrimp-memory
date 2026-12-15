use super::*;
use crate::storage::model::format_mysql_datetime;
use serde_json::json;

fn compact(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[tokio::test]
async fn extract_selection_mapper_round_trips_nullable_uuid_arrays_and_completes_atomically() {
    let db = RecordingExecutor::new(Ok(1), None);
    let now = Utc::now();
    let pool = vec![Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
    let mut job = crate::domain::PromptMemoryExtractJob {
        id: Uuid::new_v4(),
        project: "local".into(),
        pool_fingerprint: "pool".into(),
        pool_run_ids: pool.clone(),
        selected_run_ids: None,
        pool_start_created_at: now,
        pool_end_created_at: now,
        status: "pending".into(),
        attempt_count: 0,
        max_attempts: 6,
        next_retry_at: now,
        locked_at: None,
        locked_by: None,
        skip_reason: None,
        last_error: None,
        result_prompt_memory_id: None,
        result_type: None,
        metadata: json!({}),
        created_at: now,
    };
    let claim = PromptMemoryExtractJobClaimModel::new("pool", now, now, "worker");
    for selected in [None, Some(vec![]), Some(vec![pool[2], pool[0]])] {
        job.selected_run_ids = selected.clone();
        let insert = PromptMemoryExtractJobInsertModel::from_domain(&job).unwrap();
        PromptMemoryExtractJobMapper::upsert(&db, &insert)
            .await
            .unwrap();
        let (sql, args) = db.statements.lock().unwrap().pop().unwrap();
        let sql = compact(&sql);
        assert!(sql.contains("pool_run_ids, selected_run_ids, pool_start_created_at"));
        assert!(!sql
            .split_once("ON DUPLICATE KEY UPDATE")
            .unwrap()
            .1
            .contains("selected_run_ids"));
        assert_eq!(
            args[4],
            selected
                .as_ref()
                .map(|ids| Value::from(serde_json::to_string(ids).unwrap()))
                .unwrap_or(Value::Null)
        );
        db.replies
            .lock()
            .unwrap()
            .push_back(Value::Array(vec![rbs::to_value(&insert).unwrap()]));
        let loaded = PromptMemoryExtractJobMapper::query_claimed(&db, &claim)
            .await
            .unwrap()
            .pop()
            .unwrap()
            .into_domain()
            .unwrap();
        assert_eq!(loaded.pool_run_ids, pool);
        assert_eq!(loaded.selected_run_ids, selected);
        let (sql, _) = db.statements.lock().unwrap().pop().unwrap();
        assert!(compact(&sql).contains("CAST(selected_run_ids AS CHAR) AS selected_run_ids"));
    }
    // Nullable text from the MySQL driver can also arrive as an empty string.
    let mut row =
        serde_json::to_value(PromptMemoryExtractJobInsertModel::from_domain(&job).unwrap())
            .unwrap();
    for (value, valid) in [(json!(""), true), (json!("[\"invalid-uuid\"]"), false)] {
        row["selected_run_ids"] = value;
        let parsed =
            serde_json::from_value::<crate::storage::model::PromptMemoryExtractJobRowModel>(
                row.clone(),
            )
            .unwrap()
            .into_domain();
        if valid {
            assert!(parsed.unwrap().selected_run_ids.is_none());
        } else {
            assert!(parsed.is_err());
        }
    }
    for action in ["create", "update_memory", "merge"] {
        let memory_id = Uuid::new_v4();
        let selected = [pool[2], pool[0]];
        let args =
            PromptMemoryExtractJobCompleteModel::new(job.id, action, Some(memory_id), &selected)
                .unwrap();
        PromptMemoryExtractJobMapper::mark_succeeded(&db, &args)
            .await
            .unwrap();
        let (sql, args) = db.statements.lock().unwrap().pop().unwrap();
        let sql = compact(&sql);
        assert!(sql.contains("status = 'succeeded'"));
        assert!(sql.contains("result_prompt_memory_id = ?, selected_run_ids = ?"));
        assert!(sql.ends_with("WHERE id = ? AND status = 'running'"));
        assert_eq!(
            args,
            vec![
                Value::from(action),
                Value::from(memory_id.to_string()),
                Value::from(serde_json::to_string(&selected).unwrap()),
                Value::from(job.id.to_string())
            ]
        );
    }
}

#[tokio::test]
async fn extraction_topic_catalog_keeps_aliases_and_does_not_use_the_display_limit() {
    let db = RecordingExecutor::new(Ok(0), None);
    let id = Uuid::new_v4();
    db.replies.lock().unwrap().push_back(rbs::to_value(json!([{
        "id": id, "project":"project's name", "topic_key":"old-topic", "title":"old", "status":"archived",
        "metadata":json!({"merged_into_topic_id":Uuid::new_v4()}).to_string(), "created_at":"2026-01-01 00:00:00.000000"
    }])).unwrap());
    let topics = MemoryTopicMapper::query(
        &db,
        &MemoryTopicReadQuery::for_project_catalog("project's name"),
    )
    .await
    .unwrap();
    let topic = topics.into_iter().next().unwrap().into_domain().unwrap();
    assert_eq!(topic.id, id);
    assert_eq!(topic.status, "archived");
    assert!(topic.metadata["merged_into_topic_id"].is_string());
    let (sql, args) = db.statements.lock().unwrap().pop().unwrap();
    let sql = compact(&sql);
    assert!(!sql.contains("status ="));
    assert!(sql.contains("project = ?"));
    assert!(sql.ends_with("ORDER BY updated_at DESC, created_at DESC LIMIT ?"));
    assert_eq!(
        args,
        [Value::from("project's name"), Value::from(i64::MAX as u64)]
    );
}

#[tokio::test]
async fn pool_refs_only_select_index_columns_and_preserve_full_scan_cursors_and_limits() {
    let db = RecordingExecutor::new(Ok(0), None);
    let at: DateTime<Utc> = "2025-02-10T23:59:59.987654Z".parse().unwrap();
    let id = Uuid::from_u128(9);
    for after in [None, Some((at, id))] {
        for (limit, expected) in [(0, 1), (17, 17), (201, 201), (u64::MAX, 201)] {
            let args = PromptRunUnboundPoolModel::for_project("project's name", after, limit);
            db.replies.lock().unwrap().push_back(
                rbs::to_value(json!([{"id":id,"created_at":format_mysql_datetime(at)}])).unwrap(),
            );
            let refs = PromptRunMapper::find_unbound_oldest_pool_refs_by_project(&db, &args)
                .await
                .unwrap();
            assert_eq!(
                refs.into_iter().next().unwrap().into_domain().unwrap(),
                PromptRunPoolRef { id, created_at: at }
            );
            PromptRunMapper::find_unbound_oldest_by_project(&db, &args)
                .await
                .unwrap();
            let mut statements = db.statements.lock().unwrap();
            let (full, full_args) = statements.pop().unwrap();
            let (light, light_args) = statements.pop().unwrap();
            let light = compact(&light);
            assert_eq!(
                light.split(" FROM ").next().unwrap(),
                "SELECT id, DATE_FORMAT(created_at, '%Y-%m-%d %H:%i:%s.%f') AS created_at"
            );
            assert!(light.contains("FORCE INDEX (idx_prompt_runs_project_extracted_created_at)"));
            for forbidden in ["request_text", "response_text", "metadata", "SELECT *"] {
                assert!(!light.contains(forbidden));
            }
            assert_eq!(
                light.split_once(" WHERE ").unwrap().1,
                compact(&full).split_once(" WHERE ").unwrap().1
            );
            assert_eq!(light_args, full_args);
            assert_eq!(light_args[0], Value::from("project's name"));
            assert_eq!(light_args.last().unwrap().as_u64(), Some(expected));
            assert_eq!(light_args.len(), if after.is_some() { 5 } else { 2 });
            if after.is_some() {
                assert_eq!(
                    &light_args[1..4],
                    &[
                        Value::from(format_mysql_datetime(at)),
                        Value::from(format_mysql_datetime(at)),
                        Value::from(id.to_string()),
                    ]
                );
            }
        }
    }
}

#[tokio::test]
async fn terminal_pool_scan_is_project_scoped_and_only_returns_fingerprints() {
    let db = RecordingExecutor::new(Ok(0), None);
    db.replies.lock().unwrap().push_back(
        rbs::to_value(json!([
            {"pool_fingerprint":"first"}, {"pool_fingerprint":"second"}
        ]))
        .unwrap(),
    );
    let rows = PromptMemoryExtractJobMapper::find_terminal_pool_fingerprints_by_project(
        &db,
        "project's name",
    )
    .await
    .unwrap();
    assert_eq!(
        rows.into_iter()
            .map(|row| row.pool_fingerprint)
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    let (sql, args) = db.statements.lock().unwrap().pop().unwrap();
    assert_eq!(compact(&sql), "SELECT pool_fingerprint FROM prompt_memory_extract_jobs WHERE project = ? AND (status IN ('succeeded', 'dead') OR (status = 'skipped' AND (result_type IS NULL OR result_type != 'backend_disabled')))");
    assert_eq!(args, [Value::from("project's name")]);
}

#[tokio::test]
async fn full_run_query_binds_only_ids_and_preserves_full_payload() {
    let mut run = prompt_run();
    run.created_at = "2025-02-10T23:59:59.987654Z".parse().unwrap();
    run.request_text = "request 原文".repeat(1024);
    run.response_text = Some("response 原文".repeat(1024));
    run.metadata = json!({"nested":["摘要",42],"payload":"details".repeat(1024)});
    let db = RecordingExecutor::new(Ok(0), Some(&run));
    let ids = [Uuid::from_u128(20), run.id];
    let rows = PromptRunMapper::query(&db, &PromptRunReadQuery::by_ids_oldest(&ids))
        .await
        .unwrap();
    let loaded = rows.into_iter().next().unwrap().into_domain().unwrap();
    assert_eq!(
        serde_json::to_value(loaded).unwrap(),
        serde_json::to_value(run).unwrap()
    );
    let (sql, args) = db.statements.lock().unwrap().pop().unwrap();
    assert!(compact(&sql).ends_with("ORDER BY created_at ASC, id ASC LIMIT ?"));
    assert!(sql.replace(' ', "").contains("idIN(?,?)"));
    let predicates = compact(&sql).to_ascii_lowercase();
    let predicates = predicates.split_once(" where ").unwrap().1;
    assert!(
        !predicates.contains("memory_extracted_at is null")
            && !predicates.contains("prompt_run_tags")
    );
    assert_eq!(
        args,
        [
            Value::from(ids[0].to_string()),
            Value::from(ids[1].to_string()),
            Value::from(2_u64)
        ]
    );
}

#[tokio::test]
async fn extraction_query_projects_only_summary_metadata_and_keeps_original_text_and_id_order() {
    let db = RecordingExecutor::new(Ok(0), None);
    let ids = [Uuid::from_u128(20), Uuid::from_u128(9)];
    let query = PromptRunReadQuery::by_ids_oldest(&ids);
    PromptRunMapper::query(&db, &query).await.unwrap();
    PromptRunMapper::extraction_query(&db, &query)
        .await
        .unwrap();
    let mut statements = db.statements.lock().unwrap();
    let (extraction, args) = statements.pop().unwrap();
    let (full, full_args) = statements.pop().unwrap();
    let extraction = compact(&extraction);
    assert_eq!(args, full_args);
    assert_eq!(
        extraction.split_once(" FROM prompt_runs").unwrap().1,
        compact(&full).split_once(" FROM prompt_runs").unwrap().1
    );
    assert!(
        extraction.contains("request_text, response_text, response_summary, feedback, outcome,")
    );
    assert!(extraction.contains("CAST(JSON_OBJECT("));
    for path in ["$.one_line_summary", "$.prompt_run_digest.one_line_summary"] {
        assert!(extraction.contains(&format!(
            "JSON_TYPE(JSON_EXTRACT(metadata, '{path}')) = 'STRING'"
        )));
        assert!(extraction.contains(&format!("JSON_UNQUOTE(JSON_EXTRACT(metadata, '{path}'))")));
    }
    assert!(!extraction.contains("CAST(metadata AS CHAR)"));
    assert!(!extraction.contains("tool_calls"));
    assert!(!extraction.contains("CASE WHEN response_summary IS NULL"));
}
