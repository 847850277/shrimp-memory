use std::str::FromStr;

use rusqlite::{types::Type, Row};
use uuid::Uuid;

use crate::domain::*;

// Explicit projections keep reads independent of retired columns in existing databases.
pub(super) const MEMORY_COLUMNS: &str = "id,topic_id,revision_no,scope_key,project,title,prompt,rationale,remark,status,invalid_at,superseded_by,metadata,created_at,updated_at";

pub(super) fn memory_columns(alias: &str) -> String {
    MEMORY_COLUMNS
        .split(',')
        .map(|column| format!("{alias}.{column}"))
        .collect::<Vec<_>>()
        .join(",")
}

pub(super) fn recall_memory_columns(alias: &str) -> String {
    memory_columns(alias).replace(
        &format!("{alias}.metadata"),
        &format!("json_remove({alias}.metadata, '$.history') AS metadata"),
    )
}

fn optional_parsed<T: FromStr>(row: &Row<'_>, column: &str) -> rusqlite::Result<Option<T>>
where
    T::Err: std::error::Error + Send + Sync + 'static,
{
    let i = row.as_ref().column_index(column)?;
    row.get::<_, Option<String>>(i)?
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.parse::<T>()
                .map_err(|e| rusqlite::Error::FromSqlConversionFailure(i, Type::Text, Box::new(e)))
        })
        .transpose()
}

pub(super) fn uuid(row: &Row<'_>, column: &str) -> rusqlite::Result<Uuid> {
    let i = row.as_ref().column_index(column)?;
    row.get::<_, String>(i)?
        .parse()
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(i, Type::Text, Box::new(e)))
}

pub(super) fn memory_topic(r: &Row<'_>) -> rusqlite::Result<MemoryTopic> {
    Ok(MemoryTopic {
        id: uuid(r, "id")?,
        project: r.get("project")?,
        topic_key: r.get("topic_key")?,
        title: r.get("title")?,
        description: r.get("description")?,
        status: r.get("status")?,
        metadata: r.get("metadata")?,
        created_at: r.get("created_at")?,
    })
}

pub(super) fn prompt_memory(r: &Row<'_>) -> rusqlite::Result<PromptMemory> {
    let id = uuid(r, "id")?;
    Ok(PromptMemory {
        id,
        topic_id: optional_parsed(r, "topic_id")?,
        revision_no: r.get::<_, u32>("revision_no")?.max(1),
        updated_at: r.get("updated_at")?,
        scope_key: r.get("scope_key")?,
        project: r.get("project")?,
        title: r.get("title")?,
        prompt: r.get("prompt")?,
        rationale: r.get("rationale")?,
        remark: r.get("remark")?,
        status: r.get("status")?,
        invalid_at: r.get("invalid_at")?,
        superseded_by: optional_parsed(r, "superseded_by")?,
        metadata: r.get("metadata")?,
        created_at: r.get("created_at")?,
    })
}

pub(super) fn prompt_run(r: &Row<'_>) -> rusqlite::Result<PromptRun> {
    Ok(PromptRun {
        id: uuid(r, "id")?,
        prompt_memory_id: optional_parsed(r, "prompt_memory_id")?,
        source: r.get("source")?,
        session_id: r.get("session_id")?,
        project: r.get("project")?,
        request_text: r.get("request_text")?,
        response_text: r.get("response_text")?,
        response_summary: r.get("response_summary")?,
        feedback: r.get("feedback")?,
        outcome: r.get("outcome")?,
        duration_seconds: optional_parsed(r, "duration_seconds")?,
        metadata: r.get("metadata")?,
        memory_extracted_at: r.get("memory_extracted_at")?,
        created_at: r.get("created_at")?,
    })
}

pub(super) fn prompt_run_pool_ref(
    r: &Row<'_>,
) -> rusqlite::Result<crate::storage::PromptRunPoolRef> {
    Ok(crate::storage::PromptRunPoolRef {
        id: uuid(r, "id")?,
        created_at: r.get("created_at")?,
    })
}

pub(super) fn prompt_run_tag(r: &Row<'_>) -> rusqlite::Result<PromptRunTag> {
    Ok(PromptRunTag {
        id: uuid(r, "id")?,
        prompt_run_id: uuid(r, "prompt_run_id")?,
        prompt_memory_id: optional_parsed(r, "prompt_memory_id")?,
        project: r.get("project")?,
        tag_type: r.get("tag_type")?,
        tag_value: r.get("tag_value")?,
        label: r.get("label")?,
        source: r.get("source")?,
        confidence: r.get("confidence")?,
        evidence: r.get("evidence")?,
        status: r.get("status")?,
        metadata: r.get("metadata")?,
        created_at: r.get("created_at")?,
    })
}

pub(super) fn prompt_memory_source(r: &Row<'_>) -> rusqlite::Result<PromptMemorySource> {
    Ok(PromptMemorySource {
        id: uuid(r, "id")?,
        prompt_memory_id: uuid(r, "prompt_memory_id")?,
        prompt_run_id: uuid(r, "prompt_run_id")?,
        project: r.get("project")?,
        relation_role: r.get("relation_role")?,
        created_at: r.get("created_at")?,
    })
}

pub(super) fn prompt_memory_extract_job(r: &Row<'_>) -> rusqlite::Result<PromptMemoryExtractJob> {
    let pool = r.as_ref().column_index("pool_run_ids")?;
    let pool_run_ids = serde_json::from_str(&r.get::<_, String>(pool)?)
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(pool, Type::Text, Box::new(e)))?;
    let selected = r.as_ref().column_index("selected_run_ids")?;
    let selected_run_ids = r
        .get::<_, Option<String>>(selected)?
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(selected, Type::Text, Box::new(e))
        })?;
    Ok(PromptMemoryExtractJob {
        id: uuid(r, "id")?,
        project: r.get("project")?,
        pool_fingerprint: r.get("pool_fingerprint")?,
        pool_run_ids,
        selected_run_ids,
        pool_start_created_at: r.get("pool_start_created_at")?,
        pool_end_created_at: r.get("pool_end_created_at")?,
        status: r.get("status")?,
        attempt_count: r.get("attempt_count")?,
        max_attempts: r.get("max_attempts")?,
        next_retry_at: r.get("next_retry_at")?,
        locked_at: r.get("locked_at")?,
        locked_by: r.get("locked_by")?,
        skip_reason: r.get("skip_reason")?,
        last_error: r.get("last_error")?,
        result_prompt_memory_id: optional_parsed(r, "result_prompt_memory_id")?,
        result_type: r.get("result_type")?,
        metadata: r.get("metadata")?,
        created_at: r.get("created_at")?,
    })
}

pub(super) fn prompt_run_digest_job(r: &Row<'_>) -> rusqlite::Result<PromptRunDigestJob> {
    Ok(PromptRunDigestJob {
        id: uuid(r, "id")?,
        prompt_run_id: uuid(r, "prompt_run_id")?,
        project: r.get("project")?,
        prompt_memory_id: optional_parsed(r, "prompt_memory_id")?,
        status: r.get("status")?,
        attempt_count: r.get("attempt_count")?,
        max_attempts: r.get("max_attempts")?,
        next_retry_at: r.get("next_retry_at")?,
        locked_at: r.get("locked_at")?,
        locked_by: r.get("locked_by")?,
        last_error: r.get("last_error")?,
        generated_by: r.get("generated_by")?,
        metadata: r.get("metadata")?,
        created_at: r.get("created_at")?,
    })
}
