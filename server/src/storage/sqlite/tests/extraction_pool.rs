use super::*;
use crate::{domain::PromptRunTag, storage::PromptRunPoolRef};
use std::collections::HashSet;

#[tokio::test]
async fn bootstrap_leaves_an_existing_extraction_table_unchanged() -> Result<()> {
    // Only the columns needed by the standalone indexes are present.
    const EXISTING: &str = "CREATE TABLE prompt_memory_extract_jobs (
        pool_fingerprint TEXT, project TEXT, status TEXT, next_retry_at TEXT, created_at TEXT)";
    let store = SqliteStore::open(":memory:").await?;
    store
        .run(|db| {
            db.execute_batch(EXISTING)?;
            Ok(())
        })
        .await?;
    store.bootstrap().await?;
    let definition: String = store
        .run(|db| {
            Ok(db.query_row(
                "SELECT sql FROM sqlite_schema WHERE type='table' AND name='prompt_memory_extract_jobs'",
                [],
                |row| row.get(0),
            )?)
        })
        .await?;
    assert_eq!(definition, EXISTING);
    Ok(())
}

#[tokio::test]
async fn extract_selection_is_nullable_and_survives_completion_and_reopen() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("selection.db");
    let path = path.to_str().unwrap();
    let a = SqliteStore::open(path).await?;
    a.bootstrap().await?;
    let b = SqliteStore::open(path).await?;
    a.upsert_prompt_memory_extract_job(&extract_job("pending"))
        .await?;

    let memory_id = Uuid::new_v4();
    for action in ["create", "update_memory", "merge"] {
        let job = extract_job(action);
        a.upsert_prompt_memory_extract_job(&job).await?;
        let claimed = a
            .claim_prompt_memory_extract_job(action, at(), at(), "worker")
            .await?
            .unwrap();
        assert!(claimed.selected_run_ids.is_none());
        let selected = vec![job.pool_run_ids[1]];
        a.mark_prompt_memory_extract_job_succeeded(job.id, action, Some(memory_id), &selected)
            .await?;
        // Repeated scans and late completion attempts cannot overwrite the snapshot.
        b.upsert_prompt_memory_extract_job(&job).await?;
        b.mark_prompt_memory_extract_job_succeeded(job.id, "create", None, &job.pool_run_ids)
            .await?;
        let saved = b
            .run(move |db| {
                Ok(db.query_row(
                    "SELECT * FROM prompt_memory_extract_jobs WHERE id = ?",
                    [job.id.to_string()],
                    rows::prompt_memory_extract_job,
                )?)
            })
            .await?;
        assert_eq!(saved.status, "succeeded");
        assert_eq!(saved.result_type.as_deref(), Some(action));
        assert_eq!(saved.result_prompt_memory_id, Some(memory_id));
        assert_eq!(saved.selected_run_ids, Some(selected));
    }
    drop(a);
    drop(b);
    let reopened = SqliteStore::open(path).await?;
    reopened.bootstrap().await?;
    let saved = reopened
        .run(|db| {
            rows(
                db,
                "SELECT * FROM prompt_memory_extract_jobs ORDER BY pool_fingerprint",
                [],
                rows::prompt_memory_extract_job,
            )
        })
        .await?;
    assert_eq!(saved.len(), 4);
    for job in saved {
        assert_eq!(
            job.selected_run_ids,
            (job.pool_fingerprint != "pending").then_some(vec![Uuid::from_u128(2)])
        );
    }
    Ok(())
}

#[tokio::test]
async fn pool_refs_match_full_windows_and_load_claimed_bodies_in_chronological_order() -> Result<()>
{
    let db = SqliteStore::open(":memory:").await?;
    db.bootstrap().await?;
    // Reverse insertion and tied timestamps exercise both cursor columns.
    for n in (1..=210).rev() {
        let mut r = run(n);
        r.created_at += Delta::microseconds((n / 3) as i64);
        r.request_text = format!("{n}:{}", "原始请求".repeat(1024));
        r.response_text = Some(format!("{n}:{}", "完整响应".repeat(1024)));
        r.metadata = json!({"n":n,"details":"nested".repeat(1024)});
        if n == 206 {
            r.project = Some("other".into());
        }
        if n == 207 {
            r.memory_extracted_at = Some(at());
        }
        // A legacy binding alone must not disqualify a still-unextracted run.
        if n == 1 {
            r.prompt_memory_id = Some(Uuid::from_u128(999));
        }
        db.insert_prompt_run(&r).await?;
        if n == 208 {
            continue;
        }
        for tag_n in 0..2 {
            db.upsert_prompt_run_tag(&PromptRunTag {
                id: Uuid::new_v4(),
                prompt_run_id: r.id,
                prompt_memory_id: None,
                project: r.project.clone(),
                tag_type: "topic".into(),
                tag_value: format!("tag-{tag_n}"),
                label: None,
                source: "test".into(),
                confidence: None,
                evidence: None,
                status: if n >= 209 { "rejected" } else { "active" }.into(),
                metadata: json!({}),
                created_at: r.created_at,
            })
            .await?;
        }
    }
    let mut cursor = None;
    let mut seen = Vec::new();
    loop {
        let refs = db
            .find_oldest_prompt_run_pool_refs_without_prompt_memory_by_project("local", cursor, 17)
            .await?;
        let full = db
            .find_oldest_prompt_runs_without_prompt_memory_by_project("local", cursor, 17)
            .await?;
        assert_eq!(
            refs,
            full.iter().map(PromptRunPoolRef::from).collect::<Vec<_>>()
        );
        seen.extend(refs.iter().map(|r| r.id.as_u128()));
        if refs.len() < 17 {
            break;
        }
        let last = refs.last().unwrap();
        cursor = Some((last.created_at, last.id));
    }
    assert_eq!(seen, (1..=205).collect::<Vec<_>>());
    for (limit, count) in [(0, 1), (201, 201), (u64::MAX, 201)] {
        assert_eq!(
            db.find_oldest_prompt_run_pool_refs_without_prompt_memory_by_project(
                "local", None, limit
            )
            .await?
            .len(),
            count
        );
    }
    let full = db
        .find_oldest_prompt_runs_without_prompt_memory_by_project("local", None, 16)
        .await?;
    let mut job = extract_job("claimed-window");
    job.pool_run_ids = full.iter().map(|run| run.id).collect();
    db.upsert_prompt_memory_extract_job(&job).await?;
    assert!(db
        .claim_prompt_memory_extract_job(&job.pool_fingerprint, at(), at(), "test")
        .await?
        .is_some());
    let mut ids = job.pool_run_ids.clone();
    ids.reverse();
    let loaded = db.get_prompt_runs_by_ids(&ids).await?;
    let mut expected = full.clone();
    for run in &mut expected {
        run.metadata = json!({"one_line_summary":null,"prompt_run_digest":{"one_line_summary":null}});
    }
    assert_eq!(serde_json::to_value(&loaded)?, serde_json::to_value(&expected)?);
    assert!(db.get_prompt_runs_by_ids(&[]).await?.is_empty());
    // Hydration is by the claimed IDs, even if eligibility changed meanwhile.
    db.mark_prompt_runs_memory_extracted(&ids, at()).await?;
    assert_eq!(db.get_prompt_runs_by_ids(&ids).await?.len(), 16);
    db.run(|db| {
        db.execute(
            "UPDATE prompt_runs SET metadata = 'invalid-json' WHERE id = ?",
            [Uuid::from_u128(17).to_string()],
        )?;
        Ok(())
    })
    .await?;
    let refs = db
        .find_oldest_prompt_run_pool_refs_without_prompt_memory_by_project("local", None, 17)
        .await?;
    assert_eq!(refs[0].id, Uuid::from_u128(17));
    assert!(
        db.get_prompt_runs_by_ids(&[refs[0].id]).await.is_err(),
        "light scans must never decode metadata"
    );
    Ok(())
}

#[tokio::test]
async fn extraction_reads_keep_originals_and_summary_fallback_fields_without_large_metadata(
) -> Result<()> {
    let db = SqliteStore::open(":memory:").await?;
    db.bootstrap().await?;
    let cases = [
        (
            json!({"one_line_summary":" 顶层摘要\n保留 ","prompt_run_digest":{"one_line_summary":"digest 摘要","tags":["tag"]}}),
            json!(" 顶层摘要\n保留 "),
            json!("digest 摘要"),
        ),
        (
            json!({"one_line_summary":"  ","prompt_run_digest":{"one_line_summary":"回退 digest"}}),
            json!("  "),
            json!("回退 digest"),
        ),
        (
            json!({"one_line_summary":{"invalid":"huge".repeat(1000)},"prompt_run_digest":{"one_line_summary":"有效 digest"}}),
            json!(null),
            json!("有效 digest"),
        ),
        (
            json!({"prompt_run_digest":{"one_line_summary":["not text"]}}),
            json!(null),
            json!(null),
        ),
        (json!({}), json!(null), json!(null)),
        (json!(null), json!(null), json!(null)),
        (json!(["legacy"]), json!(null), json!(null)),
    ];
    for (i, (mut metadata, top, digest)) in cases.into_iter().enumerate() {
        if let Some(object) = metadata.as_object_mut() {
            object.insert(
                "tool_calls".into(),
                json!([{"output":"大段工具输出".repeat(20_000)}]),
            );
        }
        let mut original = run(i as u128 + 1);
        original.request_text = "完整请求\n".repeat(1500);
        original.response_text = Some("完整回复\n".repeat(1500));
        original.response_summary = Some("response_summary 回退摘要".into());
        original.feedback = Some("用户反馈".into());
        original.outcome = Some("success".into());
        original.metadata = metadata;
        db.insert_prompt_run(&original).await?;
        let full = db.get_prompt_run(original.id).await?.unwrap();
        assert_eq!(full.metadata, original.metadata);
        let loaded = db
            .get_prompt_runs_by_ids(&[original.id])
            .await?
            .pop()
            .unwrap();
        assert!(loaded.metadata.to_string().len() < 256);
        let mut expected = full.clone();
        expected.metadata =
            json!({"one_line_summary":top,"prompt_run_digest":{"one_line_summary":digest}});
        assert_eq!(
            serde_json::to_value(loaded)?,
            serde_json::to_value(expected)?
        );
        // The extraction projection must neither rewrite persisted metadata nor affect detail reads.
        assert_eq!(
            db.get_prompt_run(original.id).await?.unwrap().metadata,
            original.metadata
        );
        assert_eq!(
            db.fetch(PromptRunReadQuery::by_id(original.id.to_string()))
                .await?[0]
                .metadata,
            original.metadata
        );
    }
    Ok(())
}

#[tokio::test]
async fn terminal_fingerprints_exclude_retryable_jobs_and_other_projects() -> Result<()> {
    let db = SqliteStore::open(":memory:").await?;
    db.bootstrap().await?;
    let mut expected = HashSet::new();
    for project in ["local", "other"] {
        for status in [
            "pending",
            "failed",
            "running",
            "skipped",
            "succeeded",
            "dead",
        ] {
            for kind in [None, Some("skip"), Some("backend_disabled")] {
                let mut job =
                    extract_job(&format!("{project}-{status}-{}", kind.unwrap_or("null")));
                job.project = project.into();
                job.status = status.into();
                job.result_type = kind.map(str::to_owned);
                job.attempt_count = job.max_attempts;
                job.next_retry_at = at() - Delta::days(2);
                db.upsert_prompt_memory_extract_job(&job).await?;
                if project == "local"
                    && (matches!(status, "succeeded" | "dead")
                        || (status == "skipped" && kind != Some("backend_disabled")))
                {
                    expected.insert(job.pool_fingerprint);
                }
            }
        }
    }
    assert_eq!(
        db.find_terminal_prompt_memory_extract_pool_fingerprints_by_project("local")
            .await?,
        expected
    );
    assert!(db
        .find_terminal_prompt_memory_extract_pool_fingerprints_by_project("missing")
        .await?
        .is_empty());
    Ok(())
}

#[tokio::test]
async fn pool_reference_scan_uses_covering_index_without_a_sort() -> Result<()> {
    let db = SqliteStore::open(":memory:").await?;
    db.bootstrap().await?;
    db.run(|db| {
        for after in [false, true] {
            let cursor = if after {
                " AND (r.created_at,r.id)>(?3,?4)"
            } else {
                ""
            };
            let sql = format!(
                "EXPLAIN QUERY PLAN {}{cursor} ORDER BY r.created_at,r.id LIMIT ?2",
                super::super::write::PROMPT_RUN_POOL_REFS_SQL
            );
            let mut args = vec!["local".to_owned(), "17".to_owned()];
            if after {
                args.extend([timestamp(at()), Uuid::nil().to_string()]);
            }
            let plan = rows(db, &sql, rusqlite::params_from_iter(args), |r| {
                r.get::<_, String>(3)
            })?
            .join("\n");
            assert!(
                plan.contains("USING COVERING INDEX idx_prompt_runs_project_extracted_created_at"),
                "{plan}"
            );
            assert!(!plan.contains("USE TEMP B-TREE"), "{plan}");
        }
        Ok(())
    })
    .await
}
