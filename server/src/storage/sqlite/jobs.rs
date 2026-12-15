use super::{limit, rows, timestamp};
use crate::domain::{PromptMemoryExtractJob, PromptRunDigestJob};
use anyhow::Result;
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};

pub(super) fn upsert_extract(db: &Connection, j: PromptMemoryExtractJob) -> Result<()> {
    const SQL: &str = "INSERT INTO prompt_memory_extract_jobs (
        id, project, pool_fingerprint, pool_run_ids, selected_run_ids, pool_start_created_at, pool_end_created_at,
        status, attempt_count, max_attempts, next_retry_at, locked_at, locked_by, skip_reason,
        last_error, result_prompt_memory_id, result_type, metadata, created_at, updated_at)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, utc_now())
        ON CONFLICT(id) DO UPDATE SET max_attempts = excluded.max_attempts, metadata = excluded.metadata,
            updated_at = utc_now()
        WHERE status IN ('pending', 'failed') AND (max_attempts <> excluded.max_attempts OR metadata <> excluded.metadata)";
    db.execute(
        SQL,
        params![
            j.id.to_string(),
            j.project,
            j.pool_fingerprint,
            serde_json::to_string(&j.pool_run_ids)?,
            j.selected_run_ids
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?,
            timestamp(j.pool_start_created_at),
            timestamp(j.pool_end_created_at),
            j.status,
            j.attempt_count,
            j.max_attempts,
            timestamp(j.next_retry_at),
            j.locked_at.map(timestamp),
            j.locked_by,
            j.skip_reason,
            j.last_error,
            j.result_prompt_memory_id.map(|id| id.to_string()),
            j.result_type,
            j.metadata.to_string(),
            timestamp(j.created_at)
        ],
    )?;
    Ok(())
}

pub(super) fn claim_extract(
    db: &Connection,
    fingerprint: &str,
    now: DateTime<Utc>,
    stale: DateTime<Utc>,
    worker: &str,
) -> Result<Option<PromptMemoryExtractJob>> {
    const SQL: &str = "UPDATE prompt_memory_extract_jobs
        SET status = 'running', attempt_count = attempt_count + 1, locked_at = ?1, locked_by = ?2,
            last_error = NULL, updated_at = utc_now()
        WHERE pool_fingerprint = ?3 AND attempt_count < max_attempts AND (
            ((status IN ('pending', 'failed') OR (status = 'skipped' AND result_type = 'backend_disabled'))
                AND next_retry_at <= ?1)
            OR (status = 'running' AND (locked_at IS NULL OR locked_at <= ?4)))
        RETURNING *";
    Ok(db
        .query_row(
            SQL,
            params![timestamp(now), worker, fingerprint, timestamp(stale)],
            rows::prompt_memory_extract_job,
        )
        .optional()?)
}

pub(super) fn upsert_digest(db: &Connection, j: PromptRunDigestJob) -> Result<()> {
    const SQL: &str = "INSERT INTO prompt_run_digest_jobs (
        id, prompt_run_id, project, prompt_memory_id, status, attempt_count, max_attempts, next_retry_at,
        locked_at, locked_by, last_error, generated_by, metadata, created_at, updated_at)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, utc_now())
        ON CONFLICT(id) DO UPDATE SET
            prompt_run_id = excluded.prompt_run_id, project = excluded.project, prompt_memory_id = excluded.prompt_memory_id,
            status = CASE WHEN status = 'succeeded' THEN excluded.status ELSE status END,
            attempt_count = CASE WHEN status = 'succeeded' THEN excluded.attempt_count ELSE attempt_count END,
            max_attempts = excluded.max_attempts,
            next_retry_at = CASE WHEN status = 'succeeded' THEN excluded.next_retry_at ELSE next_retry_at END,
            locked_at = CASE WHEN status = 'running' THEN locked_at END,
            locked_by = CASE WHEN status = 'running' THEN locked_by END,
            last_error = CASE WHEN status IN ('dead', 'running', 'failed') THEN last_error END,
            generated_by = excluded.generated_by, metadata = excluded.metadata, updated_at = utc_now()";
    db.execute(
        SQL,
        params![
            j.id.to_string(),
            j.prompt_run_id.to_string(),
            j.project,
            j.prompt_memory_id.map(|id| id.to_string()),
            j.status,
            j.attempt_count,
            j.max_attempts,
            timestamp(j.next_retry_at),
            j.locked_at.map(timestamp),
            j.locked_by,
            j.last_error,
            j.generated_by,
            j.metadata.to_string(),
            timestamp(j.created_at)
        ],
    )?;
    Ok(())
}

pub(super) fn claim_digest(
    db: &Connection,
    count: u64,
    now: DateTime<Utc>,
    stale: DateTime<Utc>,
    worker: &str,
) -> Result<Vec<PromptRunDigestJob>> {
    const SQL: &str = "UPDATE prompt_run_digest_jobs SET status = 'running', attempt_count = attempt_count + 1,
        locked_at = ?1, locked_by = ?2, last_error = NULL, updated_at = utc_now()
        WHERE id IN (SELECT j.id FROM prompt_run_digest_jobs j
            WHERE j.attempt_count < j.max_attempts
              AND NOT EXISTS (SELECT 1 FROM prompt_run_tags t WHERE t.prompt_run_id = j.prompt_run_id AND t.status = 'active')
              AND ((j.status IN ('pending', 'failed') AND j.next_retry_at <= ?1)
                OR (j.status = 'running' AND (j.locked_at IS NULL OR j.locked_at <= ?3)))
            ORDER BY j.next_retry_at, j.created_at, j.id LIMIT ?4)
        RETURNING *";
    // RETURNING identifies exactly this claim even when a worker reuses a timestamp.
    let mut jobs = rows(
        db,
        SQL,
        params![timestamp(now), worker, timestamp(stale), limit(count)],
        rows::prompt_run_digest_job,
    )?;
    jobs.sort_by_key(|j| (j.next_retry_at, j.created_at, j.id));
    Ok(jobs)
}
