use super::*;
use crate::{
    api::CreatePromptRunRequest,
    domain::{MemoryTopic, PromptMemory, PromptMemoryExtractJob, PromptRun, PromptRunDigestJob},
    storage::{
        model::format_mysql_datetime, query::RecallMemoryQuery, PromptMemoryReadQuery,
        PromptRunInsertOutcome, PromptRunReadQuery, TimelineReadStoreExt, TimelineWriteStore,
    },
};
use chrono::Duration as Delta;
use serde_json::json;
use uuid::Uuid;

mod extraction_pool;

fn at() -> DateTime<Utc> {
    "2025-02-10T23:59:59.987654Z".parse().unwrap()
}

fn run(id: u128) -> PromptRun {
    serde_json::from_value::<CreatePromptRunRequest>(
        json!({"id":Uuid::from_u128(id),"project":"local",
        "source":"test","request_text":"original","session_id":"same","duration_seconds":0.0005,
        "metadata":{"numbers":[99999999999999_i64,1.1]},"created_at":at()}),
    )
    .unwrap()
    .into_domain()
}

fn extract_job(key: &str) -> PromptMemoryExtractJob {
    PromptMemoryExtractJob {
        id: Uuid::new_v4(),
        project: "local".into(),
        pool_fingerprint: key.into(),
        pool_run_ids: vec![Uuid::from_u128(1), Uuid::from_u128(2)],
        selected_run_ids: None,
        pool_start_created_at: at(),
        pool_end_created_at: at(),
        status: "pending".into(),
        attempt_count: 0,
        max_attempts: 2,
        next_retry_at: at(),
        locked_at: None,
        locked_by: None,
        skip_reason: None,
        last_error: None,
        result_prompt_memory_id: None,
        result_type: None,
        metadata: json!({"nested":["标签",null]}),
        created_at: at(),
    }
}

#[tokio::test]
async fn bootstrap_pragmas_indexes_utc_decimal_and_persistence() -> Result<()> {
    let root = tempfile::tempdir()?;
    let file = root.path().join("db").join("nested.db");
    for (path, mode) in [(":memory:", "memory"), (file.to_str().unwrap(), "wal")] {
        let store = SqliteStore::open(path).await?;
        store.bootstrap().await?;
        store.bootstrap().await?;
        store.run(move |db| {
            assert_eq!(db.pragma_query_value(None, "journal_mode", |r| r.get::<_,String>(0))?, mode);
            assert_eq!(db.pragma_query_value(None, "synchronous", |r| r.get::<_,i64>(0))?, 1);
            assert_eq!(db.pragma_query_value(None, "busy_timeout", |r| r.get::<_,i64>(0))?, 120_000);
            let tables:i64=db.query_row("SELECT count(*) FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%'",[],|r|r.get(0))?;
            assert_eq!(tables,7);
            let constraints:i64=db.query_row("SELECT count(*) FROM sqlite_schema s,pragma_foreign_key_list(s.name)
                    WHERE s.type='table'",[],|r|r.get(0))?;
            assert_eq!(constraints,0);
            for name in ["uk_prompt_memory_sources_memory_run","uk_memory_topics_project_key","idx_prompt_memories_project_topic_updated",
                         "idx_prompt_runs_project_extracted_created_at","idx_prompt_run_digest_jobs_status_retry"] {
                assert!(db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='index' AND name=?)",[name],|r|r.get::<_,bool>(0))?);
            }
            Ok(())
        }).await?;
        let r = run(1);
        assert!(matches!(
            store.insert_prompt_run(&r).await?,
            PromptRunInsertOutcome::Inserted
        ));
        let mut changed = r.clone();
        changed.request_text = "modified".into();
        let PromptRunInsertOutcome::AlreadyExists(existing) =
            store.insert_prompt_run(&changed).await?
        else {
            panic!("duplicate inserted")
        };
        assert_eq!(existing.created_at, r.created_at);
        assert_eq!(existing.metadata, r.metadata);
        assert_eq!(existing.request_text, "original");
        store
            .run(|db| {
                let fields: (String, String, String) = db.query_row(
                    "SELECT created_at,duration_seconds,typeof(duration_seconds) FROM prompt_runs",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?;
                assert_eq!(
                    fields,
                    (
                        "2025-02-10 23:59:59.987654".into(),
                        "0.001".into(),
                        "text".into()
                    )
                );
                Ok(())
            })
            .await?;
    }
    let reopened = SqliteStore::open(file.to_str().unwrap()).await?;
    let mut boundary = run(2);
    boundary.duration_seconds = Some("999999999.999".parse()?);
    reopened.insert_prompt_run(&boundary).await?;
    assert_eq!(
        reopened
            .get_prompt_run(boundary.id)
            .await?
            .unwrap()
            .duration_seconds,
        boundary.duration_seconds
    );
    boundary.id = Uuid::new_v4();
    boundary.duration_seconds = Some("999999999.9995".parse()?);
    assert!(reopened.insert_prompt_run(&boundary).await.is_err());
    assert!(reopened.get_prompt_run(boundary.id).await?.is_none());
    assert_eq!(
        reopened
            .get_prompt_run(Uuid::from_u128(1))
            .await?
            .unwrap()
            .duration_seconds
            .unwrap()
            .to_string(),
        "0.001"
    );
    Ok(())
}

#[tokio::test]
async fn two_file_connections_serialize_claims_and_terminal_upserts_leave_timestamps_intact(
) -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("race.db");
    let path = path.to_str().unwrap();
    let (a, b) = tokio::join!(SqliteStore::open(path), SqliteStore::open(path));
    let (a, b) = (a?, b?);
    let (one, two) = tokio::join!(a.bootstrap(), b.bootstrap());
    one?;
    two?;
    let run = run(1);
    let (one, two) = tokio::join!(a.insert_prompt_run(&run), b.insert_prompt_run(&run));
    assert!(matches!(
        (one?, two?),
        (
            PromptRunInsertOutcome::Inserted,
            PromptRunInsertOutcome::AlreadyExists(_)
        ) | (
            PromptRunInsertOutcome::AlreadyExists(_),
            PromptRunInsertOutcome::Inserted
        )
    ));

    let j = extract_job("file-claim");
    let key = &j.pool_fingerprint;
    a.upsert_prompt_memory_extract_job(&j).await?;
    let now = at();
    let early = now - Delta::seconds(1);
    assert!(a
        .claim_prompt_memory_extract_job(key, early, early, "early")
        .await?
        .is_none());
    let (one, two) = tokio::join!(
        a.claim_prompt_memory_extract_job(key, now, early, "one"),
        b.claim_prompt_memory_extract_job(key, now, early, "two")
    );
    let claims: Vec<_> = [one?, two?].into_iter().flatten().collect();
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].pool_run_ids, j.pool_run_ids);
    assert!(claims[0].selected_run_ids.is_none());
    assert_eq!(claims[0].metadata, j.metadata);
    assert_eq!(claims[0].attempt_count, 1);
    let read_state = || {
        a.run(|db|Ok(db.query_row("SELECT status,updated_at,attempt_count,max_attempts FROM prompt_memory_extract_jobs",
        [],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,u32>(2)?,r.get::<_,u32>(3)?)))?))
    };
    let mut changed = j.clone();
    changed.max_attempts = 30;
    changed.metadata = json!(["new"]);
    let locked = read_state().await?;
    a.upsert_prompt_memory_extract_job(&changed).await?;
    assert_eq!(locked, read_state().await?);
    let later = now + Delta::days(2);
    // An expired lease can be claimed by a different connection.
    let reclaimed = b
        .claim_prompt_memory_extract_job(key, later, now, "replacement")
        .await?
        .unwrap();
    assert_eq!(reclaimed.attempt_count, 2);
    b.mark_prompt_memory_extract_job_failed(j.id, "exhausted", later)
        .await?;
    let dead = read_state().await?;
    assert_eq!(dead.0, "dead");
    a.upsert_prompt_memory_extract_job(&changed).await?;
    a.mark_prompt_memory_extract_job_skipped(j.id, "skip", "too late", now)
        .await?;
    a.mark_prompt_memory_extract_job_succeeded(j.id, "create", None, &[run.id])
        .await?;
    assert_eq!(dead, read_state().await?);
    assert!(a
        .claim_prompt_memory_extract_job(key, later, later, "late")
        .await?
        .is_none());

    for status in ["skip", "backend_disabled", "succeeded", "failed"] {
        let j = extract_job(status);
        a.upsert_prompt_memory_extract_job(&j).await?;
        assert!(a
            .claim_prompt_memory_extract_job(status, now, early, "worker")
            .await?
            .is_some());
        match status {
            "succeeded" => {
                a.mark_prompt_memory_extract_job_succeeded(j.id, "create", Some(run.id), &[run.id])
                    .await?
            }
            "failed" => {
                a.mark_prompt_memory_extract_job_failed(j.id, "retry", later)
                    .await?
            }
            _ => {
                a.mark_prompt_memory_extract_job_skipped(j.id, status, "暂缓", later)
                    .await?
            }
        }
        let id = j.id.to_string();
        let snapshot = || {
            let id = id.clone();
            a.run(move |db| Ok(db.query_row("SELECT status,updated_at,attempt_count,result_type FROM prompt_memory_extract_jobs WHERE id=?",
                [id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,u32>(2)?,r.get::<_,Option<String>>(3)?)))?))
        };
        let before = snapshot().await?;
        a.upsert_prompt_memory_extract_job(&j).await?;
        assert_eq!(before, snapshot().await?);
        let loaded = a
            .run(move |db| {
                Ok(db.query_row(
                    "SELECT * FROM prompt_memory_extract_jobs WHERE id = ?",
                    [j.id.to_string()],
                    rows::prompt_memory_extract_job,
                )?)
            })
            .await?;
        assert_eq!(
            loaded.selected_run_ids,
            (status == "succeeded").then_some(vec![run.id])
        );
        assert!(a
            .claim_prompt_memory_extract_job(status, now, early, "too soon")
            .await?
            .is_none());
        let claim = b
            .claim_prompt_memory_extract_job(status, later, now, "due")
            .await?;
        match status {
            "backend_disabled" => {
                assert_eq!(before.2, 0);
                assert_eq!(claim.unwrap().attempt_count, 1);
            }
            "failed" => assert_eq!(claim.unwrap().attempt_count, 2),
            _ => assert!(claim.is_none()),
        }
    }
    Ok(())
}

#[tokio::test]
async fn digest_backfill_claims_only_due_untagged_runs_and_retries_once() -> Result<()> {
    let db = SqliteStore::open(":memory:").await?;
    db.bootstrap().await?;
    let now = at();
    let make_job = |r: &PromptRun| PromptRunDigestJob {
        id: Uuid::new_v4(),
        prompt_run_id: r.id,
        project: r.project.clone(),
        prompt_memory_id: None,
        status: "pending".into(),
        attempt_count: 0,
        max_attempts: 2,
        next_retry_at: now,
        locked_at: None,
        locked_by: None,
        last_error: None,
        generated_by: "backfill".into(),
        metadata: json!(["job"]),
        created_at: now,
    };
    let first = run(1);
    let mut second = run(2);
    db.insert_prompt_run(&first).await?;
    db.insert_prompt_run(&second).await?;
    assert_eq!(
        db.find_prompt_runs_without_active_tags(now, 100)
            .await?
            .len(),
        2
    );
    let j = make_job(&first);
    let k = make_job(&second);
    db.upsert_prompt_run_digest_job(&j).await?;
    db.upsert_prompt_run_digest_job(&k).await?;
    assert!(db
        .find_prompt_runs_without_active_tags(now, 100)
        .await?
        .is_empty());
    db.start_prompt_run_digest_job(j.id, now, "inline").await?;
    let jobs = db
        .claim_prompt_run_digest_jobs(10, now, now - Delta::seconds(1), "worker")
        .await?;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].prompt_run_id, second.id);
    assert_eq!(jobs[0].metadata, k.metadata);
    db.mark_prompt_run_digest_job_failed(k.id, "retry", now + Delta::minutes(1))
        .await?;
    db.mark_prompt_run_digest_job_succeeded(j.id).await?;
    assert_eq!(
        db.find_prompt_runs_without_active_tags(now, 100).await?[0].id,
        first.id
    );
    db.upsert_prompt_run_digest_job(&j).await?;
    let jobs = db
        .claim_prompt_run_digest_jobs(1, now, now - Delta::seconds(1), "worker")
        .await?;
    assert_eq!(jobs[0].attempt_count, 1);
    assert_eq!(jobs[0].id, j.id);
    db.mark_prompt_run_digest_job_succeeded(j.id).await?;
    let later = now + Delta::minutes(2);
    let jobs = db
        .claim_prompt_run_digest_jobs(10, later, now, "worker")
        .await?;
    assert_eq!(jobs[0].attempt_count, 2);
    db.mark_prompt_run_digest_job_failed(k.id, "terminal", later)
        .await?;
    assert!(db
        .claim_prompt_run_digest_jobs(10, later, later, "worker")
        .await?
        .is_empty());
    second.response_summary = Some("补写摘要".into());
    second.metadata = json!({"card":{"topic":"topic"}});
    db.update_prompt_run_digest(&second).await?;
    let got = db.get_prompt_run(second.id).await?.unwrap();
    assert_eq!(got.request_text, "original");
    assert_eq!(got.response_summary, second.response_summary);
    assert_eq!(got.metadata, second.metadata);
    Ok(())
}

// Public run cursors encode UTC+8. Test a shared instant that falls on
// different calendar days in UTC and UTC+8.
#[tokio::test]
async fn run_cursor_round_trips_equal_microseconds_and_limits_source_filters() -> Result<()> {
    let db = SqliteStore::open(":memory:").await?;
    db.bootstrap().await?;
    for n in 1..=4 {
        let mut r = run(n);
        if n == 4 {
            r.created_at += Delta::microseconds(1);
        }
        db.insert_prompt_run(&r).await?;
    }
    let mut q = PromptRunReadQuery::by_session("same", 2);
    let first = db.fetch(q.clone()).await?;
    assert_eq!(
        first.iter().map(|r| r.id.as_u128()).collect::<Vec<_>>(),
        [4, 3]
    );
    q.before_created_at = Some(format_mysql_datetime(first[1].created_at));
    q.before_id = Some(first[1].id.to_string());
    let second = db.fetch(q.clone()).await?;
    assert_eq!(
        second.iter().map(|r| r.id.as_u128()).collect::<Vec<_>>(),
        [2, 1]
    );
    q.source = Some("different".into());
    assert!(db.fetch(q).await?.is_empty());
    Ok(())
}

fn memory(n: u128, project: &str, topic: Option<Uuid>) -> PromptMemory {
    let id = Uuid::from_u128(n);
    PromptMemory {
        id,
        project: Some(project.into()),
        scope_key: "project/local/raw".into(),
        title: "flush".into(),
        prompt: "flush".into(),
        topic_id: topic,
        revision_no: 1,
        rationale: None,
        remark: None,
        status: "active".into(),
        invalid_at: None,
        superseded_by: None,
        metadata: json!({}),
        created_at: at() + Delta::seconds(n as i64),
        updated_at: at() + Delta::seconds(n as i64),
    }
}

fn topic(project: &str, key: &str, title: &str) -> MemoryTopic {
    MemoryTopic {
        id: crate::domain::deterministic_memory_topic_id(project, key),
        project: project.into(),
        topic_key: key.into(),
        title: title.into(),
        description: None,
        status: "active".into(),
        metadata: json!({}),
        created_at: at(),
    }
}

#[tokio::test]
async fn history_budget_prioritizes_whole_phrases_and_treats_like_metacharacters_literally(
) -> Result<()> {
    let store = SqliteStore::open(":memory:").await?;
    store.bootstrap().await?;
    let t = topic("local", "relay", "aurora relay");
    store.upsert_memory_topic(&t).await?;
    let mut original = memory(1, "local", Some(t.id));
    original.remark = Some(r"rate 95%_\ ' available".into());
    store.insert_prompt_memory(&original).await?;
    let mut wrong_project = memory(2, "other", Some(t.id));
    wrong_project.title = "rate 95xxx ' available".into();
    store.insert_prompt_memory(&wrong_project).await?;
    for n in 10..135 {
        let mut m = memory(n, "local", None);
        if n < 134 {
            m.title = "aurora".into();
        }
        store.insert_prompt_memory(&m).await?;
    }
    let mut q = RecallMemoryQuery {
        memory_id: None,
        project: None,
        search_terms: vec!["aurora relay".into(), "aurora".into()],
        limit: 1,
        context_order: false,
    };
    let ranked = store.fetch(q.clone()).await?;
    assert_eq!(ranked.len(), 101); // 100 history matches and one distinct recent nonmatch.
    assert!(ranked.iter().any(|m| m.id == original.id));
    assert!(!ranked.iter().any(|m| m.id == wrong_project.id));
    q.search_terms = vec![r"95%_\ '".into()];
    let literal = store.fetch(q).await?;
    assert_eq!(
        literal.iter().map(|m| m.id.as_u128()).collect::<Vec<_>>(),
        [134, 1]
    );
    Ok(())
}

#[tokio::test]
async fn topic_key_filters_legacy_and_registered_memory_before_applying_limit() -> Result<()> {
    let db = SqliteStore::open(":memory:").await?;
    db.bootstrap().await?;
    let t = topic("local", "raw", "Editor");
    db.upsert_memory_topic(&t).await?;
    let mut registered = memory(1, "local", Some(t.id));
    registered.metadata = json!({"topic_key":"obsolete"});
    db.insert_prompt_memory(&registered).await?;
    let mut imported = memory(2, "local", None);
    imported.scope_key = "unrelated".into();
    imported.metadata = json!({"topic_key":" RAW "});
    db.insert_prompt_memory(&imported).await?;
    let mut inferred = memory(3, "local", None);
    inferred.metadata = json!({"topic_key":42});
    db.insert_prompt_memory(&inferred).await?;
    for n in 4..80 {
        let mut noise = memory(n, "local", None);
        noise.scope_key = "cache".into();
        db.insert_prompt_memory(&noise).await?;
    }
    let query = PromptMemoryReadQuery {
        id: None,
        topic_key: Some("raw".into()),
        topic_id: None,
        scope_key: None,
        project: Some("local".into()),
        status: None,
        include_inactive: false,
        limit: 3,
    };
    let found = db.fetch(query.clone()).await?;
    assert_eq!(
        found.iter().map(|m| m.id.as_u128()).collect::<Vec<_>>(),
        [3, 2, 1]
    );
    db.update_prompt_memory_lifecycle(imported.id, "deprecated", at(), Some(registered.id))
        .await?;
    assert_eq!(db.fetch(query.clone()).await?.len(), 2);
    assert_eq!(
        db.fetch(PromptMemoryReadQuery {
            include_inactive: true,
            ..query
        })
        .await?
        .len(),
        3
    );
    Ok(())
}

#[tokio::test]
async fn topic_merge_rolls_back_mid_transaction_and_late_writes_follow_archived_aliases(
) -> Result<()> {
    use crate::domain::governance::{CurateMemory, MergeTopics};
    let db = SqliteStore::open(":memory:").await?;
    db.bootstrap().await?;
    let t = topic("local", "old", "Old");
    db.upsert_memory_topic(&t).await?;
    let m = memory(1, "local", Some(t.id));
    db.insert_prompt_memory(&m).await?;
    let req = serde_json::from_value::<MergeTopics>(
        json!({"project":"local","source_topic_keys":["old"],"target_topic_key":"new",
        "target_topic_title":"Curated","target_description":"人工描述","reason":"rename"}),
    )?
    .validate()?;
    db.write(|db|Ok(db.execute_batch("CREATE TEMP TRIGGER reject_archive BEFORE UPDATE OF status ON memory_topics WHEN NEW.status='archived'
        BEGIN SELECT RAISE(ABORT,'simulated archive failure'); END")?)).await?;
    assert!(db.merge_topics(&req).await.is_err());
    assert_eq!(
        db.find_memory_topics_by_project("local", 10).await?.len(),
        1
    );
    assert_eq!(
        db.fetch(PromptMemoryReadQuery::by_id(m.id.to_string()))
            .await?[0]
            .topic_id,
        Some(t.id)
    );
    db.write(|db| Ok(db.execute_batch("DROP TRIGGER reject_archive")?))
        .await?;
    let result = db.merge_topics(&req).await?;
    assert_eq!(result.moved_memories, 1);
    assert_eq!(
        db.insert_prompt_memory(&memory(2, "local", Some(t.id)))
            .await?,
        Some(result.target_topic_id)
    );
    assert_eq!(
        db.insert_prompt_memory(&m).await?,
        Some(result.target_topic_id)
    );
    db.upsert_memory_topic(&topic("local", "new", "machine title"))
        .await?;
    db.upsert_memory_topic(&t).await?;
    let active = db.find_memory_topics_by_project("local", 10).await?;
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].title, "Curated");
    // A failed validation cannot create the requested destination or patch the memory.
    let patch = serde_json::from_value::<CurateMemory>(
        json!({"status":"superseded","superseded_by":Uuid::new_v4(),
        "topic_key":"never-created"}),
    )?
    .validate(m.id)?;
    assert!(db.curate_prompt_memory(m.id, &patch).await.is_err());
    assert_eq!(
        db.find_memory_topics_by_project("local", 10).await?.len(),
        1
    );
    assert_eq!(
        db.find_active_prompt_memories_by_project("local", 10)
            .await?
            .len(),
        2
    );
    Ok(())
}

#[tokio::test]
async fn eligible_project_rotation_requires_active_tags_and_obeys_minimum_offset_and_filter(
) -> Result<()> {
    let db = SqliteStore::open(":memory:").await?;
    db.bootstrap().await?;
    for (n, project) in [
        (1, "alpha"),
        (2, "alpha"),
        (3, "beta"),
        (4, "beta"),
        (5, "solo"),
        (6, "untagged"),
    ] {
        let mut r = run(n);
        r.project = Some(project.into());
        db.insert_prompt_run(&r).await?;
        let tag = crate::domain::PromptRunTag {
            id: Uuid::new_v4(),
            prompt_run_id: r.id,
            prompt_memory_id: None,
            project: r.project.clone(),
            tag_type: "topic".into(),
            tag_value: "test".into(),
            label: None,
            source: "test".into(),
            confidence: None,
            evidence: None,
            status: if n == 6 { "rejected" } else { "active" }.into(),
            metadata: json!({}),
            created_at: r.created_at,
        };
        db.upsert_prompt_run_tag(&tag).await?;
    }
    assert_eq!(
        db.find_prompt_run_projects_without_prompt_memory(2, None, 20, 0)
            .await?,
        ["alpha", "beta"]
    );
    let mut j = extract_job("active-project");
    j.project = "alpha".into();
    db.upsert_prompt_memory_extract_job(&j).await?;
    assert_eq!(
        db.find_prompt_run_projects_without_prompt_memory(2, None, 20, 0)
            .await?,
        ["beta", "alpha"]
    );
    assert_eq!(
        db.find_prompt_run_projects_without_prompt_memory(2, None, 1, 1)
            .await?,
        ["alpha"]
    );
    assert_eq!(
        db.find_prompt_run_projects_without_prompt_memory(1, Some(" solo "), 20, 0)
            .await?,
        ["solo"]
    );
    assert!(db
        .find_prompt_run_projects_without_prompt_memory(1, Some("untagged"), 20, 0)
        .await?
        .is_empty());
    assert_eq!(
        db.find_prompt_runs_without_active_tags(at(), 100).await?[0].id,
        Uuid::from_u128(6)
    );
    let r = db
        .find_oldest_prompt_runs_without_prompt_memory_by_project(
            "alpha",
            Some((at(), Uuid::from_u128(1))),
            201,
        )
        .await?;
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].id, Uuid::from_u128(2));
    db.mark_prompt_runs_memory_extracted(&[r[0].id], at())
        .await?;
    assert_eq!(
        db.find_prompt_run_projects_without_prompt_memory(2, None, 20, 0)
            .await?,
        ["beta"]
    );
    Ok(())
}

#[tokio::test]
async fn memory_schema_contains_only_the_two_layer_card_columns() -> Result<()> {
    let db = SqliteStore::open(":memory:").await?;
    db.bootstrap().await?;
    db.bootstrap().await?;
    let actual = db
        .run(|conn| {
            let mut stmt = conn.prepare("PRAGMA table_info(prompt_memories)")?;
            let names = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<rusqlite::Result<std::collections::BTreeSet<_>>>()?;
            Ok(names)
        })
        .await?;
    let expected = [
        "id",
        "project",
        "topic_id",
        "scope_key",
        "title",
        "prompt",
        "rationale",
        "remark",
        "status",
        "invalid_at",
        "superseded_by",
        "revision_no",
        "metadata",
        "created_at",
        "updated_at",
    ]
    .map(str::to_owned)
    .into_iter()
    .collect();
    assert_eq!(actual, expected);
    Ok(())
}
