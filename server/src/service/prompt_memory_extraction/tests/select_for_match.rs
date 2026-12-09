use super::super::select_for_match as matching;
use super::size_guards::mock_llm;
use super::*;
use serde_json::Value;

const BODY: &str = "接口已实现，编译通过，尚未运行接口测试；仅启用开关后生效。";

pub(super) fn matched_response(body: &str, count: usize) -> Value {
    json!({"selected_card_ids":(1..=count).collect::<Vec<_>>(),
        "select_for_match":{"center":"接口实现与验证状态","matched_card_ids":(1..=count).collect::<Vec<_>>()},
        "title":"接口实现与验证状态","prompt":body})
}

fn pool() -> (Vec<PromptRun>, Vec<PromptRunTag>) {
    let (mut runs, tags) = tagged_pool(3);
    for run in &mut runs {
        run.response_text = Some(BODY.into());
    }
    (runs, tags)
}

fn checked(
    raw: Value,
    runs: &[PromptRun],
    tags: &[PromptRunTag],
    minimum: usize,
) -> Result<PromptMemoryPoolExtraction> {
    build_pool_extraction_from_llm_response(
        runs,
        tags,
        parse_prompt_memory_pool_response(&raw.to_string())?,
        "test",
        "model",
        minimum,
    )
}

async fn extract(
    responses: Vec<Value>,
    runs: &[PromptRun],
    tags: &[PromptRunTag],
    old: &[PromptMemory],
    attempts: u32,
) -> Result<(Result<Option<PromptMemoryPoolExtraction>>, Vec<Value>)> {
    let (config, server) = mock_llm(responses).await?;
    let result = extract_pool_with_llm_using_prompt(
        &config,
        &PromptMemoryExtractJobConfig {
            max_attempts: attempts,
            ..Default::default()
        },
        runs,
        tags,
        old,
        include_str!("../../../../../prompts/prompt_memory_extract.md").into(),
        Some(include_str!("../../../../../prompts/prompt_memory_dedup.md").into()),
    )
    .await;
    Ok((result, server.await??))
}

#[tokio::test]
async fn matched_records_are_summarized_in_one_call_without_quote_or_summary_checks() -> Result<()>
{
    let (runs, tags) = pool();
    let (result, requests) = extract(vec![matched_response(BODY, 3)], &runs, &tags, &[], 1).await?;
    let Some(PromptMemoryPoolExtraction::Create(c)) = result? else {
        panic!("create")
    };
    assert_eq!(c.prompt, BODY);
    assert_eq!(requests.len(), 1);
    c.validate_for_write("create", None)?;
    assert!(c.metadata.get("evidence").is_none());
    let input: Value =
        serde_json::from_str(requests[0]["messages"][1]["content"].as_str().unwrap())?;
    assert_eq!(
        input["workflow"],
        json!([
            "read_originals",
            "select_records",
            "select_for_match",
            "summarize_matched_records"
        ])
    );
    assert_eq!(input["source_documents"][0]["response_text"], BODY);
    assert!(serde_json::to_value(c)?.get("source_documents").is_none());
    Ok(())
}

#[tokio::test]
async fn no_match_ends_the_round_before_body_validation_or_governance() -> Result<()> {
    let (runs, tags) = pool();
    let old = build_test_memory(Uuid::new_v4(), "接口实现与验证状态", BODY);
    for raw in [
        json!({"skip_reason":"无法聚合"}),
        json!({"select_for_match":{"matched_card_ids":[],"reason":"没有共同中心点"}}),
        json!({"selected_card_ids":[1,2,3],"select_for_match":{"matched_card_ids":[]},"prompt":"长".repeat(10000)}),
    ] {
        let (result, requests) = extract(vec![raw], &runs, &tags, &[old.clone()], 3).await?;
        assert!(matches!(result?, Some(PromptMemoryPoolExtraction::Skip(_))));
        assert_eq!(
            requests.len(),
            1,
            "no retry or governance for a completed no-match decision"
        );
    }
    Ok(())
}

#[test]
fn insufficient_match_skips_before_requiring_a_summary() -> Result<()> {
    let (runs, tags) = pool();
    for (ids, minimum) in [(vec![1, 2], 3), (vec![1, 2, 3], 4)] {
        let raw = json!({"selected_card_ids":[1,2,3],"select_for_match":{"matched_card_ids":ids}});
        assert!(matches!(
            checked(raw, &runs, &tags, minimum)?,
            PromptMemoryPoolExtraction::Skip(_)
        ));
    }
    Ok(())
}

#[test]
fn malformed_selection_and_unknown_sources_never_become_a_memory() {
    let (runs, tags) = pool();
    for kind in [
        "missing_check",
        "missing_ids",
        "no_center",
        "unknown",
        "duplicate",
        "outside",
        "duplicate_initial",
    ] {
        let mut raw = matched_response(BODY, 3);
        match kind {
            "missing_check" => {
                raw.as_object_mut().unwrap().remove("select_for_match");
            }
            "missing_ids" => {
                raw["select_for_match"]
                    .as_object_mut()
                    .unwrap()
                    .remove("matched_card_ids");
            }
            "no_center" => raw["select_for_match"]["center"] = json!(" "),
            "unknown" => raw["select_for_match"]["matched_card_ids"] = json!([1, 2, 4]),
            "duplicate" => raw["select_for_match"]["matched_card_ids"] = json!([1, 2, 2]),
            "outside" => raw["selected_card_ids"] = json!([1, 2]),
            _ => raw["selected_card_ids"] = json!([1, 2, 3, 3]),
        }
        assert!(checked(raw, &runs, &tags, 3).is_err(), "{kind}");
    }
}

#[tokio::test]
async fn malformed_match_retries_with_selection_feedback_and_stops_at_first_success() -> Result<()>
{
    let (runs, tags) = pool();
    let mut invalid = matched_response(BODY, 3);
    invalid["select_for_match"]["matched_card_ids"] = json!([1, 2, 9]);
    let (result, requests) = extract(
        vec![invalid, matched_response(BODY, 3)],
        &runs,
        &tags,
        &[],
        3,
    )
    .await?;
    assert!(matches!(
        result?,
        Some(PromptMemoryPoolExtraction::Create(_))
    ));
    assert_eq!(requests.len(), 2);
    let feedback: Value =
        serde_json::from_str(requests[1]["messages"][2]["content"].as_str().unwrap())?;
    assert!(feedback["selection_feedback"]
        .as_str()
        .unwrap()
        .contains("matched_card_ids"));
    Ok(())
}

#[tokio::test]
async fn response_only_sources_preserve_paragraphs_and_indented_code() -> Result<()> {
    let body = format!("# 接口状态\n\n- {BODY}\n\n```text\nAPI\n    -> handler\n```");
    let (mut runs, tags) = pool();
    for run in &mut runs {
        run.request_text = "[missing captured user request]".into();
        run.response_text = Some(body.clone());
    }
    let (result, requests) =
        extract(vec![matched_response(&body, 3)], &runs, &tags, &[], 1).await?;
    let Some(PromptMemoryPoolExtraction::Create(c)) = result? else {
        panic!("create")
    };
    assert_eq!(c.prompt, body);
    let input: Value =
        serde_json::from_str(requests[0]["messages"][1]["content"].as_str().unwrap())?;
    assert_eq!(input["source_documents"][0]["request_text"], Value::Null);
    assert_eq!(input["source_documents"][0]["request_missing"], true);
    assert_eq!(input["source_documents"][0]["response_text"], body);
    Ok(())
}

#[test]
fn digest_and_missing_request_marker_cannot_replace_originals() {
    let (mut runs, tags) = pool();
    for run in &mut runs {
        run.request_text = "[missing captured user request]".into();
        run.response_text = None;
        run.feedback = Some("auto_recorded_by_codex_stop_hook".into());
        run.response_summary = Some(BODY.into());
    }
    assert!(checked(matched_response(BODY, 3), &runs, &tags, 3).is_err());
}

#[test]
fn matched_sources_require_real_tags_and_one_project() {
    let (mut runs, tags) = pool();
    assert!(checked(matched_response(BODY, 3), &runs, &tags[..2], 3).is_err());
    runs[2].project = Some("foreign".into());
    assert!(checked(matched_response(BODY, 3), &runs, &tags, 3).is_err());
}

#[test]
fn source_size_budget_still_rejects_without_truncating_originals() {
    let (mut runs, _) = pool();
    runs[0].response_text = Some("文".repeat(120001));
    assert!(matching::source_documents(&runs)
        .unwrap_err()
        .to_string()
        .contains("not truncated"));
}

#[tokio::test]
async fn governance_creates_updates_or_merges_without_requiring_fact_tables() -> Result<()> {
    let (runs, tags) = pool();
    let mut old = build_test_memory(Uuid::new_v4(), "接口实现与验证状态", &BODY.repeat(80));
    old.metadata = json!({"evidence":{"legacy":true},"grounding":{"legacy":true}});
    for action in ["create", "update_memory", "merge"] {
        let response = json!({"decision":action,"target_prompt_memory_id":old.id,"title":old.title,"prompt":BODY});
        let (result, requests) = extract(
            vec![matched_response(BODY, 3), response],
            &runs,
            &tags,
            &[old.clone()],
            1,
        )
        .await?;
        assert_eq!(requests.len(), 2);
        let input: Value =
            serde_json::from_str(requests[1]["messages"][1]["content"].as_str().unwrap())?;
        assert!(input.get("candidate_facts").is_none());
        assert_eq!(input["candidate_selection"]["center"], "接口实现与验证状态");
        let result = result?.unwrap();
        match result {
            PromptMemoryPoolExtraction::Create(c) => c.validate_for_write("create", None)?,
            PromptMemoryPoolExtraction::UpdateMemory(u) => {
                let saved = old.next_revision(Some(&u.candidate))?;
                assert_eq!(saved.prompt, BODY);
                assert!(saved.metadata.get("evidence").is_none());
                assert!(saved.metadata.get("grounding").is_none());
                assert_eq!(saved.metadata["history"][0]["metadata"], old.metadata);
                assert!(saved.metadata.get("selection").is_some());
            }
            PromptMemoryPoolExtraction::MergeIntoExisting(m) => {
                m.candidate
                    .validate_for_write("merge", Some((old.id, old.revision_no)))?;
                assert_eq!(old.next_revision(None)?.prompt, old.prompt);
            }
            _ => panic!("unexpected skip"),
        }
    }
    Ok(())
}

#[test]
fn write_receipt_binds_final_body_match_sources_action_and_target() -> Result<()> {
    let (runs, tags) = pool();
    let PromptMemoryPoolExtraction::Create(c) =
        checked(matched_response(BODY, 3), &runs, &tags, 3)?
    else {
        panic!("create")
    };
    c.validate_for_write("create", None)?;
    for kind in ["body", "center", "run", "tag"] {
        let mut bad = c.clone();
        match kind {
            "body" => bad.prompt = "changed".into(),
            "center" => bad.metadata["selection"]["center"] = json!("other"),
            "run" => {
                bad.source_prompt_run_ids.pop();
            }
            _ => {
                bad.source_prompt_run_tag_ids.pop();
            }
        }
        assert!(bad.validate_for_write("create", None).is_err());
    }
    assert!(c.validate_for_write("merge", None).is_err());
    assert!(c
        .validate_for_write("create", Some((Uuid::new_v4(), 1)))
        .is_err());
    Ok(())
}

#[test]
fn obsolete_quote_fields_do_not_block_a_matched_summary() -> Result<()> {
    let (runs, tags) = pool();
    let mut raw = matched_response(BODY, 3);
    raw["facts"] = json!([{"evidence":[{"quote":"不再解析旧引用格式"}]}]);
    raw["self_check"] = json!({"legacy":true});
    assert!(matches!(
        checked(raw, &runs, &tags, 3)?,
        PromptMemoryPoolExtraction::Create(_)
    ));
    Ok(())
}

#[test]
fn manual_revisions_clear_receipts_and_keep_the_old_snapshot() -> Result<()> {
    let (runs, tags) = pool();
    let PromptMemoryPoolExtraction::Create(mut c) =
        checked(matched_response(BODY, 3), &runs, &tags, 3)?
    else {
        panic!("create")
    };
    let mut old = build_test_memory(Uuid::new_v4(), "接口实现与验证状态", BODY);
    old.metadata = c.metadata.clone();
    c.metadata = json!({});
    let saved = old.next_revision(Some(&c))?;
    assert!(saved.metadata.get("selection").is_none());
    assert_eq!(saved.metadata["history"][0]["metadata"], old.metadata);
    Ok(())
}
