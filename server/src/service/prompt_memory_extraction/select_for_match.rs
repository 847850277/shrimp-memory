//! Select one coherent group before accepting its summary. No separate LLM call.
use super::*;
use serde_json::Value;

const MAX_SOURCE_CHARS: usize = 120_000;

#[derive(Debug)]
pub(super) struct MatchError(pub String);
impl std::fmt::Display for MatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "memory selection rejected: {}", self.0)
    }
}
impl std::error::Error for MatchError {}

fn require(condition: bool, message: &str) -> Result<()> {
    if !condition {
        return Err(MatchError(message.into()).into());
    }
    Ok(())
}

pub(super) fn feedback(error: &MatchError) -> String {
    json!({"selection_feedback":error.to_string(),"instruction":
        "来源未消费。先阅读原文，围绕一个具体中心点重新核对 selected_card_ids 与 select_for_match.matched_card_ids，只使用合法且匹配的来源归纳；无法形成合格的一组则输出 skip_reason，结束本轮。无需返回 facts、quote 或 self_check。"}).to_string()
}

pub(super) fn source_documents(runs: &[PromptRun]) -> Result<Vec<Value>> {
    let chars: usize = runs
        .iter()
        .map(|r| {
            r.request_text.chars().count()
                + r.response_text.as_deref().unwrap_or("").chars().count()
                + r.feedback.as_deref().unwrap_or("").chars().count()
        })
        .sum();
    require(
        chars <= MAX_SOURCE_CHARS,
        "original source pool exceeds 120000 characters; sources were not truncated",
    )?;
    Ok(runs
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let request = r.request_text.trim();
            let missing = request.is_empty() || request.contains("[missing captured user request]");
            json!({"card_id":i+1,"prompt_run_id":r.id,"created_at":r.created_at,
            "request_text":if missing { None } else { Some(r.request_text.as_str()) },
            "request_missing":missing,"response_text":r.response_text,
            "feedback":r.feedback,"outcome":r.outcome})
        })
        .collect())
}

pub(super) struct MatchedSources {
    pub project: String,
    pub run_ids: Vec<Uuid>,
    pub tag_ids: Vec<Uuid>,
    pub documents: Vec<Value>,
    pub metadata: Value,
}

pub(super) enum Selection {
    Matched(MatchedSources),
    Skip(PromptMemorySkipCandidate),
}

fn skip(reason: impl Into<String>) -> Selection {
    Selection::Skip(PromptMemorySkipCandidate {
        reason: Some(reason.into()),
    })
}

fn valid_ids(ids: &[usize], available: &HashSet<usize>, label: &str) -> Result<()> {
    require(
        ids.iter().all(|id| available.contains(id))
            && ids.iter().collect::<HashSet<_>>().len() == ids.len(),
        &format!("{label} must contain unique card IDs from the provided sources"),
    )
}

fn bound_tags(run_ids: &[Uuid], tags: &[PromptRunTag]) -> Result<Vec<Uuid>> {
    let ids = tags
        .iter()
        .filter(|tag| run_ids.contains(&tag.prompt_run_id))
        .map(|tag| tag.id)
        .collect::<Vec<_>>();
    require(
        run_ids
            .iter()
            .all(|id| tags.iter().any(|tag| tag.prompt_run_id == *id)),
        "every matched source must have an active tag binding",
    )?;
    Ok(ids)
}

/// Missing/malformed match results retry. A valid empty or too-small group ends
/// this round before title/body validation or governance, without consuming runs.
pub(super) fn select_sources(
    response: &LlmPromptMemoryPoolResponse,
    runs: &[PromptRun],
    tags: &[PromptRunTag],
    minimum: usize,
) -> Result<Selection> {
    let check = response
        .select_for_match
        .as_ref()
        .ok_or_else(|| MatchError("select_for_match is required before summarizing".into()))?;
    let matched = check
        .matched_card_ids
        .as_deref()
        .ok_or_else(|| MatchError("select_for_match.matched_card_ids is required".into()))?;
    if matched.is_empty() {
        return Ok(skip(
            check
                .reason
                .as_deref()
                .filter(|v| !v.trim().is_empty())
                .unwrap_or("no records match a common center; sources retained"),
        ));
    }
    let selected = response.selected_card_ids.as_deref().unwrap_or_default();
    valid_ids(selected, &(1..=runs.len()).collect(), "selected_card_ids")?;
    valid_ids(
        matched,
        &selected.iter().copied().collect(),
        "matched_card_ids",
    )?;
    if matched.len() < minimum {
        return Ok(skip(format!(
            "matched {} runs, below minimum of {minimum}; sources retained",
            matched.len()
        )));
    }
    let center = check.center.as_deref().unwrap_or("").trim();
    require(
        !center.is_empty(),
        "matched records require one non-empty center",
    )?;
    let project = runs[matched[0] - 1].project.as_deref().unwrap_or("");
    require(
        !project.trim().is_empty()
            && matched
                .iter()
                .all(|id| runs[*id - 1].project.as_deref() == Some(project)),
        "matched source runs must belong to the same project",
    )?;
    let run_ids = matched
        .iter()
        .map(|id| runs[*id - 1].id)
        .collect::<Vec<_>>();
    let documents = source_documents(runs)?
        .into_iter()
        .filter(|doc| matched.iter().any(|id| doc["card_id"] == *id))
        .collect::<Vec<_>>();
    // A digest or missing-request marker alone cannot be used as source material.
    require(
        documents.iter().all(|doc| {
            ["request_text", "response_text", "feedback"]
                .iter()
                .any(|field| {
                    doc[*field].as_str().is_some_and(|s| {
                        !s.trim().is_empty() && !s.trim().starts_with("auto_recorded_by_")
                    })
                })
        }),
        "matched source has no captured original content",
    )?;
    let metadata = json!({"version":1,"center":center,"reason":check.reason,
        "selected_card_ids":selected,"matched_card_ids":matched,
        "excluded_card_ids":selected.iter().filter(|id| !matched.contains(id)).collect::<Vec<_>>(),
        "min_selected_runs":minimum,"check_kind":"in_call_theme_match"});
    Ok(Selection::Matched(MatchedSources {
        project: project.into(),
        tag_ids: bound_tags(&run_ids, tags)?,
        run_ids,
        documents,
        metadata,
    }))
}

/// Governance may use a subset of the already matched originals. It cannot add
/// another source or renumber sparse card IDs. Old memory sources are untouched.
pub(super) fn narrow_sources(
    candidate: &mut PromptMemoryCandidate,
    ids: &[usize],
    tags: &[PromptRunTag],
    minimum: usize,
) -> Result<Option<PromptMemorySkipCandidate>> {
    let available = candidate
        .source_documents
        .iter()
        .filter_map(|doc| doc["card_id"].as_u64().map(|v| v as usize))
        .collect();
    valid_ids(ids, &available, "governance selected_card_ids")?;
    if ids.len() < minimum {
        return Ok(Some(PromptMemorySkipCandidate {
            reason: Some(format!(
                "governance uses {} matched sources, below minimum of {minimum}; sources retained",
                ids.len()
            )),
        }));
    }
    candidate
        .source_documents
        .retain(|doc| ids.iter().any(|id| doc["card_id"] == *id));
    let retained = candidate
        .source_documents
        .iter()
        .map(|doc| serde_json::from_value::<Uuid>(doc["prompt_run_id"].clone()))
        .collect::<serde_json::Result<HashSet<_>>>()?;
    candidate
        .source_prompt_run_ids
        .retain(|id| retained.contains(id));
    candidate.source_prompt_run_tag_ids = bound_tags(&candidate.source_prompt_run_ids, tags)?;
    candidate.metadata["selection"]["governance_card_ids"] = json!(ids);
    candidate.id = deterministic_candidate_id(
        candidate
            .project
            .as_deref()
            .context("missing source project")?,
        &candidate.scope_key,
        &candidate.source_prompt_run_ids,
    );
    Ok(None)
}

pub(super) fn seal(
    candidate: &mut PromptMemoryCandidate,
    action: &str,
    target: Option<(Uuid, u32)>,
) {
    candidate.metadata["selection"]["validation"] = json!({
        "content_id":candidate.write_content_id(),"action":action,
        "target_id":target.map(|v|v.0),"target_revision_no":target.map(|v|v.1),
        "validated_at":Utc::now()});
}

pub(super) fn approve_governance(
    original: &PromptMemoryCandidate,
    existing: &[PromptMemory],
    extraction: &mut PromptMemoryPoolExtraction,
) -> Result<()> {
    original.validate_for_write("create", None)?;
    if original.metadata.get("selection").is_none() {
        return Ok(());
    }
    let (action, output, target_id) = match extraction {
        PromptMemoryPoolExtraction::Create(c) => ("create", c, None),
        PromptMemoryPoolExtraction::UpdateMemory(u) => (
            "update_memory",
            &mut u.candidate,
            Some(u.target_prompt_memory_id),
        ),
        PromptMemoryPoolExtraction::MergeIntoExisting(m) => {
            ("merge", &mut m.candidate, Some(m.prompt_memory_id))
        }
        PromptMemoryPoolExtraction::Skip(_) => return Ok(()),
    };
    let target = target_id
        .map(|id| {
            existing
                .iter()
                .find(|m| m.id == id)
                .map(|m| (m.id, m.revision_no))
                .context("missing governance target")
        })
        .transpose()?;
    output.id = deterministic_candidate_id(
        output
            .project
            .as_deref()
            .context("missing source project")?,
        &output.scope_key,
        &output.source_prompt_run_ids,
    );
    seal(output, action, target);
    Ok(())
}
