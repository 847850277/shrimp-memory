use std::collections::HashSet;

use anyhow::Result;
use async_trait::async_trait;
use bigdecimal::RoundingMode;
use chrono::{DateTime, Utc};
use rusqlite::{params, OptionalExtension};
use uuid::Uuid;

use super::{governance, jobs, limit, rows, timestamp, topic_refine, topic_consolidate, SqliteStore};
use crate::{
    domain::{
        governance::{CurateMemory, MergeTopics, TopicMergeResult},
        *,
    },
    storage::{
        query::*, PromptRunInsertOutcome, PromptRunPoolRef, TimelineReadStoreExt,
        TimelineWriteStore,
    },
};

pub(super) const PROMPT_RUN_POOL_REFS_SQL: &str = "SELECT r.id, r.created_at FROM prompt_runs r WHERE r.project = ?1 AND r.memory_extracted_at IS NULL
    AND EXISTS (SELECT 1 FROM prompt_run_tags t WHERE t.prompt_run_id = r.id AND t.status='active')";

#[async_trait]
impl TimelineWriteStore for SqliteStore {
    async fn bootstrap(&self) -> Result<()> {
        self.write(|db| {
            db.execute_batch(crate::storage::schema::SQLITE)?;
            Ok(())
        })
        .await
    }

    async fn curate_prompt_memory(&self, id: Uuid, patch: &CurateMemory) -> Result<PromptMemory> {
        let patch = patch.clone();
        self.write(move |db| governance::curate(db, id, patch))
            .await
    }

    async fn merge_topics(&self, request: &MergeTopics) -> Result<TopicMergeResult> {
        let request = request.clone();
        self.write(move |db| governance::merge(db, request)).await
    }

    async fn upsert_memory_topic(&self, topic: &MemoryTopic) -> Result<()> {
        const SQL: &str = "INSERT INTO memory_topics (id, project, topic_key, title, description, status, metadata, created_at, updated_at)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, utc_now()) ON CONFLICT DO UPDATE SET
            title = CASE WHEN json_type(metadata, '$.curated_title') IS NULL AND excluded.title<>'' THEN excluded.title ELSE title END,
            description = CASE WHEN json_type(metadata, '$.curated_description') IS NULL THEN coalesce(excluded.description, description) ELSE description END,
            updated_at = utc_now()
            WHERE status='active' AND ((json_type(metadata, '$.curated_title') IS NULL AND excluded.title<>'' AND title COLLATE BINARY <> excluded.title)
                OR (json_type(metadata, '$.curated_description') IS NULL AND excluded.description IS NOT NULL AND description IS NOT excluded.description))";
        let topic = topic.clone();
        self.write(move |db| {
            db.execute(
                SQL,
                params![
                    topic.id.to_string(),
                    topic.project,
                    topic.topic_key,
                    topic.title,
                    topic.description,
                    topic.status,
                    topic.metadata.to_string(),
                    timestamp(topic.created_at)
                ],
            )?;
            Ok(())
        })
        .await
    }

    #[cfg(test)]
    async fn find_memory_topics_by_project(
        &self,
        project: &str,
        count: u64,
    ) -> Result<Vec<MemoryTopic>> {
        self.fetch(MemoryTopicReadQuery {
            ids: vec![],
            id: None,
            project: Some(project.into()),
            topic_key: None,
            status: Some("active".into()),
            limit: count.clamp(1, 300),
        })
        .await
    }

    async fn find_memory_topics_for_project(&self, project: &str) -> Result<Vec<MemoryTopic>> {
        self.fetch(MemoryTopicReadQuery::for_project_catalog(project))
            .await
    }

    async fn find_topic_consolidation_projects(&self) -> Result<Vec<String>> {
        self.run(|db| topic_consolidate::projects(db)).await
    }
    async fn load_topic_snapshot(&self, project: &str) -> Result<crate::storage::TopicSnapshot> {
        let project = project.to_owned();
        self.run(move |db| {
            let tx = db.transaction()?;
            let (snapshot, _) = topic_consolidate::load(&tx, &project)?;
            tx.commit()?;
            Ok(snapshot)
        }).await
    }
    async fn apply_topic_consolidation(&self, plan: &crate::storage::TopicConsolidation) -> Result<()> {
        let plan = plan.clone();
        self.write(move |db| topic_consolidate::apply(db, &plan)).await
    }

    async fn find_unclassified_memory_projects(&self) -> Result<Vec<String>> {
        self.run(topic_refine::projects).await
    }
    async fn find_unclassified_prompt_memories(
        &self,
        project: &str,
        limit: u64,
    ) -> Result<Vec<PromptMemory>> {
        let project = project.to_owned();
        self.run(move |db| topic_refine::memories(db, &project, limit.clamp(1, 100)))
            .await
    }
    async fn find_memory_topic_counts(
        &self,
        project: &str,
    ) -> Result<std::collections::HashMap<Uuid, u64>> {
        let project = project.to_owned();
        self.run(move |db| topic_refine::counts(db, &project)).await
    }
    async fn bind_prompt_memory_topics(
        &self,
        project: &str,
        assignments: &[crate::storage::PromptMemoryTopicAssignment],
    ) -> Result<Vec<(Uuid, Uuid)>> {
        let project = project.to_owned();
        let assignments = assignments.to_vec();
        self.write(move |db| topic_refine::bind(db, &project, &assignments))
            .await
    }

    async fn get_prompt_memory(&self, id: Uuid) -> Result<Option<PromptMemory>> {
        Ok(self
            .fetch(PromptMemoryReadQuery::by_id(id.to_string()))
            .await?
            .pop())
    }

    async fn insert_prompt_memory(&self, memory: &PromptMemory) -> Result<Option<Uuid>> {
        validate_prompt_memory_field_lengths(&memory.title, &memory.scope_key)?;
        const SQL: &str = "INSERT INTO prompt_memories (
            id, topic_id, revision_no, scope_key, project, title, prompt, rationale, remark, status, invalid_at, superseded_by, metadata, created_at, updated_at)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(id) DO UPDATE SET id = id
            RETURNING topic_id";
        let memory = memory.clone();
        self.write(move |db| {
            let topic = governance::resolve_topic(db, &memory)?;
            let saved: Option<String> = db.query_row(
                SQL,
                params![
                    memory.id.to_string(),
                    topic.map(|v| v.to_string()),
                    memory.revision_no,
                    memory.scope_key,
                    memory.project,
                    memory.title,
                    memory.prompt,
                    memory.rationale,
                    memory.remark,
                    memory.status,
                    memory.invalid_at.map(timestamp),
                    memory.superseded_by.map(|v| v.to_string()),
                    memory.metadata.to_string(),
                    timestamp(memory.created_at),
                    timestamp(memory.updated_at)
                ],
                |r| r.get(0),
            )?;
            Ok(saved
                .filter(|id| !id.is_empty())
                .map(|id| Uuid::parse_str(&id))
                .transpose()?)
        })
        .await
    }

    async fn update_prompt_memory_in_place(
        &self,
        expected: &PromptMemory,
        candidate: Option<&PromptMemoryCandidate>,
        run_ids: &[Uuid],
        tag_ids: &[Uuid],
    ) -> Result<PromptMemory> {
        let candidate = candidate.cloned();
        let expected = expected.clone();
        let run_ids = run_ids.to_vec();
        let tag_ids = tag_ids.to_vec();
        let role = if candidate.is_some() {
            "update"
        } else {
            "confirmation"
        };
        self.write(move |db| {
            let current = db.query_row(&format!("SELECT {} FROM prompt_memories WHERE id=?", rows::MEMORY_COLUMNS),
                [expected.id.to_string()], rows::prompt_memory).optional()?.ok_or_else(|| anyhow::anyhow!("target memory missing"))?;
            anyhow::ensure!(current.revision_no == expected.revision_no && current.project == expected.project,
                "revision conflict or project changed");
            let next = current.next_revision(candidate.as_ref())?;
            let changed = db.execute("UPDATE prompt_memories SET title=?, prompt=?, rationale=?, remark=?,
                metadata=?, revision_no=?, updated_at=?
                WHERE id=? AND revision_no=? AND project IS ? AND status='active' AND invalid_at IS NULL",
                params![next.title, next.prompt, next.rationale, next.remark,
                    next.metadata.to_string(), next.revision_no,
                    timestamp(next.updated_at), expected.id.to_string(), expected.revision_no, expected.project])?;
            anyhow::ensure!(changed == 1, "revision conflict or target moved/inactive");
            for id in &run_ids {
                let project: Option<Option<String>> = db.query_row("SELECT project FROM prompt_runs WHERE id=?",
                    [id.to_string()], |r| r.get(0)).optional()?;
                anyhow::ensure!(project.as_ref() == Some(&next.project), "source run missing or project mismatch");
                let source_id = deterministic_prompt_memory_source_id(next.id, *id);
                db.execute("INSERT INTO prompt_memory_sources (id,prompt_memory_id,prompt_run_id,project,relation_role,created_at)
                    VALUES (?,?,?,?,?,?) ON CONFLICT(prompt_memory_id,prompt_run_id) DO NOTHING",
                    params![source_id.to_string(), next.id.to_string(), id.to_string(), next.project, role, timestamp(next.updated_at)])?;
                db.execute("UPDATE prompt_runs SET prompt_memory_id=coalesce(prompt_memory_id,?), memory_extracted_at=? WHERE id=?",
                    params![next.id.to_string(), timestamp(next.updated_at), id.to_string()])?;
            }
            for id in &tag_ids {
                let tag: Option<(Option<String>, String)> = db.query_row("SELECT project,prompt_run_id FROM prompt_run_tags WHERE id=?",
                    [id.to_string()], |r| Ok((r.get(0)?,r.get(1)?))).optional()?;
                anyhow::ensure!(tag.as_ref().is_some_and(|(project,run)| project == &next.project && run_ids.iter().any(|id| id.to_string() == *run)),
                    "source tag missing or outside selected project/runs");
                db.execute("UPDATE prompt_run_tags SET prompt_memory_id=coalesce(prompt_memory_id,?) WHERE id=?",
                    params![next.id.to_string(), id.to_string()])?;
            }
            Ok(next)
        }).await
    }

    async fn update_prompt_memory_lifecycle(
        &self,
        id: Uuid,
        status: &str,
        invalid_at: DateTime<Utc>,
        superseded_by: Option<Uuid>,
    ) -> Result<()> {
        const SQL: &str = "UPDATE prompt_memories SET status = ?, invalid_at = ?, superseded_by = ?, revision_no = revision_no + 1, updated_at = utc_now() WHERE id = ?";
        let status = status.to_owned();
        self.write(move |db| {
            db.execute(
                SQL,
                params![
                    status,
                    timestamp(invalid_at),
                    superseded_by.map(|v| v.to_string()),
                    id.to_string()
                ],
            )?;
            Ok(())
        })
        .await
    }

    async fn upsert_prompt_memory_sources(&self, sources: &[PromptMemorySource]) -> Result<usize> {
        const SQL: &str = "INSERT INTO prompt_memory_sources (id, prompt_memory_id, prompt_run_id, project, relation_role, created_at)
            VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT DO UPDATE SET relation_role = excluded.relation_role WHERE relation_role<>'evidence'";
        let sources = sources.to_vec();
        self.write(move |db| {
            let mut stmt = db.prepare_cached(SQL)?;
            for source in &sources {
                stmt.execute(params![
                    source.id.to_string(),
                    source.prompt_memory_id.to_string(),
                    source.prompt_run_id.to_string(),
                    source.project,
                    source.relation_role,
                    timestamp(source.created_at)
                ])?;
            }
            Ok(sources.len())
        })
        .await
    }

    async fn insert_prompt_run(&self, run: &PromptRun) -> Result<PromptRunInsertOutcome> {
        const SQL: &str = "INSERT INTO prompt_runs (id, prompt_memory_id, source, session_id, project, request_text,
            response_text, response_summary, feedback, outcome, duration_seconds, metadata, memory_extracted_at, created_at)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(id) DO NOTHING";
        let run = run.clone();
        self.write(move |db| {
            let duration = run
                .duration_seconds
                .as_ref()
                .map(|seconds| -> Result<String> {
                    let rounded = seconds.with_scale_round(3, RoundingMode::HalfUp);
                    anyhow::ensure!(
                        rounded.abs() <= PromptRun::max_duration_seconds(),
                        "duration_seconds exceeds DECIMAL(12,3)"
                    );
                    Ok(rounded.to_plain_string())
                })
                .transpose()?;
            let changed = db.execute(
                SQL,
                params![
                    run.id.to_string(),
                    run.prompt_memory_id.map(|v| v.to_string()),
                    run.source,
                    run.session_id,
                    run.project,
                    run.request_text,
                    run.response_text,
                    run.response_summary,
                    run.feedback,
                    run.outcome,
                    duration,
                    run.metadata.to_string(),
                    run.memory_extracted_at.map(timestamp),
                    timestamp(run.created_at)
                ],
            )?;
            if changed == 1 {
                return Ok(PromptRunInsertOutcome::Inserted);
            }
            let saved = db.query_row(
                "SELECT * FROM prompt_runs WHERE id=?",
                [run.id.to_string()],
                rows::prompt_run,
            )?;
            Ok(PromptRunInsertOutcome::AlreadyExists(Box::new(saved)))
        })
        .await
    }

    async fn update_prompt_run_digest(&self, run: &PromptRun) -> Result<()> {
        let (id, summary, metadata) = (
            run.id.to_string(),
            run.response_summary.clone(),
            run.metadata.clone(),
        );
        self.write(move |db| {
            db.execute("UPDATE prompt_runs SET response_summary=?,metadata=?,updated_at=utc_now() WHERE id=?",params![summary,metadata.to_string(),id])?;
            Ok(())
        }).await
    }

    async fn bind_prompt_runs_to_prompt_memory(&self, id: Uuid, runs: &[Uuid]) -> Result<usize> {
        const SQL: &str = "UPDATE prompt_runs SET prompt_memory_id = ?1, updated_at = utc_now() WHERE nullif(prompt_memory_id, '') IS NULL AND id IN (SELECT value FROM json_each(?2))";
        self.update_ids(SQL, id.to_string(), runs).await
    }

    async fn mark_prompt_runs_memory_extracted(
        &self,
        runs: &[Uuid],
        at: DateTime<Utc>,
    ) -> Result<usize> {
        const SQL: &str = "UPDATE prompt_runs SET memory_extracted_at = ?1, updated_at = utc_now() WHERE memory_extracted_at IS NULL AND id IN (SELECT value FROM json_each(?2))";
        self.update_ids(SQL, timestamp(at), runs).await
    }

    async fn upsert_prompt_run_tag(&self, tag: &PromptRunTag) -> Result<()> {
        const SQL: &str = "INSERT INTO prompt_run_tags (id, prompt_run_id, prompt_memory_id, project, tag_type, tag_value, label, source, confidence,
            evidence, status, metadata, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, round(?, 4), ?, ?, ?, ?)
            ON CONFLICT(id) DO UPDATE SET prompt_memory_id = excluded.prompt_memory_id, project = excluded.project, label = excluded.label,
            confidence = excluded.confidence, evidence = excluded.evidence, status = excluded.status, metadata = excluded.metadata, updated_at = utc_now()";
        let tag = tag.clone();
        self.write(move |db| {
            db.execute(
                SQL,
                params![
                    tag.id.to_string(),
                    tag.prompt_run_id.to_string(),
                    tag.prompt_memory_id.map(|v| v.to_string()),
                    tag.project,
                    tag.tag_type,
                    tag.tag_value,
                    tag.label,
                    tag.source,
                    tag.confidence,
                    tag.evidence,
                    tag.status,
                    tag.metadata.to_string(),
                    timestamp(tag.created_at)
                ],
            )?;
            Ok(())
        })
        .await
    }

    async fn bind_prompt_run_tags_to_prompt_memory(
        &self,
        id: Uuid,
        tags: &[Uuid],
    ) -> Result<usize> {
        const SQL: &str = "UPDATE prompt_run_tags SET prompt_memory_id = ?1, updated_at = utc_now() WHERE id IN (SELECT value FROM json_each(?2))";
        self.update_ids(SQL, id.to_string(), tags).await
    }

    async fn upsert_prompt_memory_extract_job(&self, job: &PromptMemoryExtractJob) -> Result<()> {
        let job = job.clone();
        self.write(move |db| jobs::upsert_extract(db, job)).await
    }

    async fn find_terminal_prompt_memory_extract_pool_fingerprints_by_project(
        &self,
        project: &str,
    ) -> Result<HashSet<String>> {
        const SQL: &str = "SELECT pool_fingerprint FROM prompt_memory_extract_jobs
            WHERE project = ?
              AND (status IN ('succeeded', 'dead')
                   OR (status = 'skipped' AND (result_type IS NULL OR result_type != 'backend_disabled')))";
        let project = project.to_owned();
        self.run(move |db| {
            Ok(rows(db, SQL, [project], |r| r.get::<_, String>(0))?
                .into_iter()
                .collect())
        })
        .await
    }

    async fn claim_prompt_memory_extract_job(
        &self,
        fingerprint: &str,
        now: DateTime<Utc>,
        stale: DateTime<Utc>,
        worker: &str,
    ) -> Result<Option<PromptMemoryExtractJob>> {
        let (fingerprint, worker) = (fingerprint.to_owned(), worker.to_owned());
        self.write(move |db| jobs::claim_extract(db, &fingerprint, now, stale, &worker))
            .await
    }

    async fn mark_prompt_memory_extract_job_succeeded(
        &self,
        id: Uuid,
        result_type: &str,
        memory: Option<Uuid>,
        selected_run_ids: &[Uuid],
    ) -> Result<()> {
        const SQL: &str = "UPDATE prompt_memory_extract_jobs SET status='succeeded', result_type = ?, result_prompt_memory_id = ?,
            selected_run_ids = ?, locked_at = NULL, locked_by = NULL, skip_reason = NULL, last_error = NULL, updated_at = utc_now() WHERE id = ? AND status='running'";
        let result_type = result_type.to_owned();
        let selected_run_ids = serde_json::to_string(selected_run_ids)?;
        self.write(move |db| {
            db.execute(
                SQL,
                params![
                    result_type,
                    memory.map(|v| v.to_string()),
                    selected_run_ids,
                    id.to_string()
                ],
            )?;
            Ok(())
        })
        .await
    }

    async fn mark_prompt_memory_extract_job_skipped(
        &self,
        id: Uuid,
        result_type: &str,
        reason: &str,
        retry: DateTime<Utc>,
    ) -> Result<()> {
        const SQL: &str = "UPDATE prompt_memory_extract_jobs SET status='skipped', result_type = ?1, attempt_count = CASE
            WHEN ?1='backend_disabled' AND attempt_count > 0 THEN attempt_count-1 ELSE attempt_count END, skip_reason = ?2,
            next_retry_at = ?3, locked_at = NULL, locked_by = NULL, last_error = NULL, updated_at = utc_now() WHERE id = ?4 AND status='running'";
        let (result_type, reason) = (
            result_type.to_owned(),
            reason.chars().take(4000).collect::<String>(),
        );
        self.write(move |db| {
            db.execute(
                SQL,
                params![result_type, reason, timestamp(retry), id.to_string()],
            )?;
            Ok(())
        })
        .await
    }

    async fn mark_prompt_memory_extract_job_failed(
        &self,
        id: Uuid,
        error: &str,
        retry: DateTime<Utc>,
    ) -> Result<()> {
        const SQL: &str = "UPDATE prompt_memory_extract_jobs SET status = CASE WHEN attempt_count >= max_attempts THEN 'dead' ELSE 'failed' END,
            next_retry_at = ?, last_error = ?, locked_at = NULL, locked_by = NULL, updated_at = utc_now() WHERE id = ? AND status='running'";
        let error = error.chars().take(4000).collect::<String>();
        self.write(move |db| {
            db.execute(SQL, params![timestamp(retry), error, id.to_string()])?;
            Ok(())
        })
        .await
    }

    async fn upsert_prompt_run_digest_job(&self, job: &PromptRunDigestJob) -> Result<()> {
        let job = job.clone();
        self.write(move |db| jobs::upsert_digest(db, job)).await
    }

    async fn start_prompt_run_digest_job(
        &self,
        id: Uuid,
        at: DateTime<Utc>,
        worker: &str,
    ) -> Result<()> {
        const SQL: &str = "UPDATE prompt_run_digest_jobs SET status='running', attempt_count = attempt_count+1, locked_at = ?, locked_by = ?,
            last_error = NULL, updated_at = utc_now() WHERE id = ? AND status NOT IN ('succeeded', 'dead') AND attempt_count < max_attempts";
        let worker = worker.to_owned();
        self.write(move |db| {
            db.execute(SQL, params![timestamp(at), worker, id.to_string()])?;
            Ok(())
        })
        .await
    }

    async fn claim_prompt_run_digest_jobs(
        &self,
        count: u64,
        now: DateTime<Utc>,
        stale: DateTime<Utc>,
        worker: &str,
    ) -> Result<Vec<PromptRunDigestJob>> {
        let worker = worker.to_owned();
        self.write(move |db| jobs::claim_digest(db, count, now, stale, &worker))
            .await
    }

    async fn mark_prompt_run_digest_job_succeeded(&self, id: Uuid) -> Result<()> {
        const SQL: &str = "UPDATE prompt_run_digest_jobs SET status='succeeded', locked_at = NULL, locked_by = NULL, last_error = NULL, updated_at = utc_now() WHERE id = ?";
        self.write(move |db| {
            db.execute(SQL, [id.to_string()])?;
            Ok(())
        })
        .await
    }

    async fn mark_prompt_run_digest_job_failed(
        &self,
        id: Uuid,
        error: &str,
        retry: DateTime<Utc>,
    ) -> Result<()> {
        const SQL: &str = "UPDATE prompt_run_digest_jobs SET status = CASE WHEN attempt_count >= max_attempts THEN 'dead' ELSE 'failed' END,
            next_retry_at = ?, last_error = ?, locked_at = NULL, locked_by = NULL, updated_at = utc_now() WHERE id = ?";
        let error = error.chars().take(4000).collect::<String>();
        self.write(move |db| {
            db.execute(SQL, params![timestamp(retry), error, id.to_string()])?;
            Ok(())
        })
        .await
    }

    async fn get_prompt_runs_by_ids(&self, prompt_run_ids: &[Uuid]) -> Result<Vec<PromptRun>> {
        if prompt_run_ids.is_empty() {
            return Ok(Vec::new());
        }
        let query = PromptRunReadQuery::by_ids_oldest(prompt_run_ids);
        self.run(move |db| super::read::runs(db, &query, PromptRunProjection::Extraction))
            .await
    }

    async fn get_prompt_run(&self, id: Uuid) -> Result<Option<PromptRun>> {
        self.run(move |db| {
            Ok(db
                .query_row(
                    "SELECT * FROM prompt_runs WHERE id=?",
                    [id.to_string()],
                    rows::prompt_run,
                )
                .optional()?)
        })
        .await
    }

    async fn find_prompt_runs_without_active_tags(
        &self,
        cutoff: DateTime<Utc>,
        count: u64,
    ) -> Result<Vec<PromptRun>> {
        const SQL: &str = "SELECT r.* FROM prompt_runs r WHERE r.created_at <= ?
            AND NOT EXISTS (SELECT 1 FROM prompt_run_tags t WHERE t.prompt_run_id = r.id AND t.status='active')
            AND NOT EXISTS (SELECT 1 FROM prompt_run_digest_jobs j WHERE j.prompt_run_id = r.id AND j.status<>'succeeded')
            ORDER BY r.created_at, r.id LIMIT ?";
        self.run(move |db| {
            rows(
                db,
                SQL,
                params![timestamp(cutoff), limit(count)],
                rows::prompt_run,
            )
        })
        .await
    }

    async fn find_prompt_run_projects_without_prompt_memory(
        &self,
        min: usize,
        project: Option<&str>,
        count: u64,
        offset: u64,
    ) -> Result<Vec<String>> {
        const SQL: &str = "SELECT trim(r.project) FROM prompt_runs r LEFT JOIN (
            SELECT project, max(updated_at) AS last_activity FROM prompt_memory_extract_jobs GROUP BY project
            ) j ON j.project = r.project WHERE r.memory_extracted_at IS NULL AND trim(r.project) <> '' AND (?1 IS NULL OR r.project = ?1)
            AND EXISTS (SELECT 1 FROM prompt_run_tags t WHERE t.prompt_run_id = r.id AND t.status='active')
            GROUP BY r.project, j.last_activity HAVING count(*) >= ?2 ORDER BY j.last_activity, min(r.created_at), r.project LIMIT ?3 OFFSET ?4";
        let project = project
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        self.run(move |db| {
            rows(
                db,
                SQL,
                params![
                    project,
                    limit(min.max(1) as u64),
                    count.clamp(1, 500),
                    limit(offset)
                ],
                |r| r.get(0),
            )
        })
        .await
    }

    async fn find_oldest_prompt_runs_without_prompt_memory_by_project(
        &self,
        project: &str,
        after: Option<(DateTime<Utc>, Uuid)>,
        count: u64,
    ) -> Result<Vec<PromptRun>> {
        const SQL: &str = "SELECT r.* FROM prompt_runs r WHERE r.project = ?1 AND r.memory_extracted_at IS NULL
            AND EXISTS (SELECT 1 FROM prompt_run_tags t WHERE t.prompt_run_id = r.id AND t.status='active')";
        let project = project.to_owned();
        self.run(move |db| {
            let order = " ORDER BY r.created_at,r.id LIMIT ?2";
            let count = count.clamp(1, 201);
            match after {
                Some((at, id)) => rows(
                    db,
                    &format!("{SQL} AND (r.created_at,r.id)>(?3,?4){order}"),
                    params![project, count, timestamp(at), id.to_string()],
                    rows::prompt_run,
                ),
                None => rows(
                    db,
                    &format!("{SQL}{order}"),
                    params![project, count],
                    rows::prompt_run,
                ),
            }
        })
        .await
    }

    async fn find_oldest_prompt_run_pool_refs_without_prompt_memory_by_project(
        &self,
        project: &str,
        after: Option<(DateTime<Utc>, Uuid)>,
        count: u64,
    ) -> Result<Vec<PromptRunPoolRef>> {
        let project = project.to_owned();
        self.run(move |db| {
            let order = " ORDER BY r.created_at,r.id LIMIT ?2";
            let count = count.clamp(1, 201);
            match after {
                Some((at, id)) => rows(
                    db,
                    &format!("{PROMPT_RUN_POOL_REFS_SQL} AND (r.created_at,r.id)>(?3,?4){order}"),
                    params![project, count, timestamp(at), id.to_string()],
                    rows::prompt_run_pool_ref,
                ),
                None => rows(
                    db,
                    &format!("{PROMPT_RUN_POOL_REFS_SQL}{order}"),
                    params![project, count],
                    rows::prompt_run_pool_ref,
                ),
            }
        })
        .await
    }

    async fn find_active_prompt_memories_by_project(
        &self,
        project: &str,
        count: u64,
    ) -> Result<Vec<PromptMemory>> {
        self.fetch(PromptMemoryReadQuery {
            topic_key: None,
            id: None,
            topic_id: None,
            scope_key: None,
            project: Some(project.into()),
            status: Some("active".into()),
            include_inactive: false,
            limit: count.max(1),
        })
        .await
    }

    async fn find_prompt_memory_projects_with_active_memories(
        &self,
        count: u64,
    ) -> Result<Vec<String>> {
        const SQL: &str = "SELECT trim(project) FROM prompt_memories WHERE status = 'active' AND invalid_at IS NULL AND trim(project) <> ''
            GROUP BY project ORDER BY min(created_at), project LIMIT ?";
        self.run(move |db| rows(db, SQL, [count.clamp(1, 200)], |r| r.get(0)))
            .await
    }

    async fn find_active_prompt_run_tags_for_runs(
        &self,
        ids: &[Uuid],
        per_run: u64,
    ) -> Result<Vec<PromptRunTag>> {
        const SQL: &str = "SELECT * FROM (SELECT t.*, keys.key AS run_order,
            row_number() OVER (PARTITION BY keys.key ORDER BY t.created_at DESC, t.id DESC) AS n
            FROM json_each(?) keys JOIN prompt_run_tags t ON t.prompt_run_id = keys.value WHERE t.status='active')
            WHERE n <= ? ORDER BY run_order, n";
        let ids = serde_json::to_string(ids)?;
        self.run(move |db| {
            rows(
                db,
                SQL,
                params![ids, per_run.clamp(1, 100)],
                rows::prompt_run_tag,
            )
        })
        .await
    }
}

impl SqliteStore {
    async fn update_ids(&self, sql: &'static str, value: String, ids: &[Uuid]) -> Result<usize> {
        let count = ids.len();
        let ids = serde_json::to_string(ids)?;
        self.write(move |db| {
            db.execute(sql, params![value, ids])?;
            Ok(count)
        })
        .await
    }
}
