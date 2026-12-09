//! Merge bounded recent, historical keyword, and matched-memory source windows.
use super::*;
use crate::storage::{query::RecallRunSearchQuery, DB_OPERATION_TIMEOUT};
use anyhow::Context;
use futures_util::{stream, FutureExt, StreamExt};
use std::time::Instant;

#[derive(Serialize)]
pub(super) struct Coverage {
    recent_count: usize,
    history_keyword_count: usize,
    memory_source_count: usize,
    unique_count: usize,
    complete_history: bool,
    warnings: Vec<String>,
}

pub(super) async fn fetch(
    state: &AppState,
    runs: PromptRunReadQuery,
    search_terms: Vec<String>,
) -> Result<Vec<PromptRun>> {
    let started = Instant::now();
    let project = runs.project.clone();
    let term_count = search_terms.len();
    let result = tokio::time::timeout(
        DB_OPERATION_TIMEOUT,
        state
            .timeline_reader
            .fetch(RecallRunSearchQuery { runs, search_terms }),
    )
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result);
    result.with_context(|| format!(
        "run candidate lookup project={project:?} search_terms={term_count} elapsed_ms={} timeout_seconds={}",
        started.elapsed().as_millis(), DB_OPERATION_TIMEOUT.as_secs()
    ))
}

pub(super) async fn merge(
    state: &AppState,
    base: &PromptRunReadQuery,
    recent: Vec<PromptRun>,
    history: Result<Vec<PromptRun>>,
    memories: &[SimilarPromptMemoryMatch],
) -> (Vec<PromptRun>, Coverage) {
    let mut coverage = Coverage {
        recent_count: recent.len(),
        history_keyword_count: 0,
        memory_source_count: 0,
        unique_count: 0,
        complete_history: false,
        warnings: Vec::new(),
    };
    let mut rows = recent;
    match history {
        Ok(found) => {
            coverage.history_keyword_count = found.len();
            rows.extend(found);
        }
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "historical run candidate search failed");
            coverage.warnings.push(
                "历史关键词候选读取失败或超时，本次使用其他候选；未找到不代表历史不存在。".into(),
            );
        }
    }
    let tasks = memories
        .iter()
        .take(3)
        .map(|hit| {
            let mut q = base.clone();
            q.project = hit.prompt_memory.project.clone();
            q.prompt_memory_id = Some(hit.prompt_memory.id.to_string());
            q.limit = base.limit.clamp(6, 20);
            let id = hit.prompt_memory.id;
            let project = hit.prompt_memory.project.clone();
            async move { (id, project, fetch(state, q, vec![]).await) }.boxed()
        })
        .collect::<Vec<_>>();
    let batches = stream::iter(tasks).buffered(3).collect::<Vec<_>>().await;
    for (memory_id, project, batch) in batches {
        match batch {
            Ok(found) => {
                let found: Vec<_> = found.into_iter().filter(|r| r.project == project).collect();
                coverage.memory_source_count += found.len();
                rows.extend(found);
            }
            Err(error) => {
                tracing::warn!(%memory_id, error = %format!("{error:#}"), "memory source candidate lookup failed");
                coverage
                    .warnings
                    .push(format!("记忆 {memory_id} 的来源候选读取失败或超时。"));
            }
        }
    }
    let mut seen = HashSet::new();
    let memory_owner = base.prompt_memory_id.as_ref().and_then(|id| {
        memories
            .iter()
            .find(|m| m.prompt_memory.id.to_string() == *id)
            .map(|m| &m.prompt_memory.project)
    });
    rows.retain(|r| {
        base.project
            .as_ref()
            .is_none_or(|p| r.project.as_ref() == Some(p))
            && base
                .session_id
                .as_ref()
                .is_none_or(|s| r.session_id.as_ref() == Some(s))
            && memory_owner.is_none_or(|owner| &r.project == owner)
            && seen.insert(r.id)
    });
    rows.sort_by_key(|r| std::cmp::Reverse((r.created_at, r.id)));
    coverage.unique_count = rows.len();
    (rows, coverage)
}
