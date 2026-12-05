use super::*;
use crate::{domain::PromptRunTag, storage::PromptRunPoolRef};
use std::collections::HashSet;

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
    assert_eq!(serde_json::to_value(&loaded)?, serde_json::to_value(&full)?);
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
