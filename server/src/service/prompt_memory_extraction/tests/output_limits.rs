use super::select_for_match::matched_response;
use super::size_guards::mock_llm_completions;
use super::*;
use serde_json::Value;

const BODY: &str = "来源关联保存 Memory 与 Run 的关系，Topic 通过记忆的 topic_id 关联。";

fn completion(content: Value, finish_reason: &str) -> Value {
    json!({"choices":[{"finish_reason":finish_reason,"message":{"content":content.to_string()}}],
        "usage":{"prompt_tokens":1000,"completion_tokens":32768,"total_tokens":33768}})
}

async fn extract(
    responses: Vec<Value>,
    pool_size: usize,
    eligible_count: usize,
    max_tokens: u32,
    attempts: u32,
    existing: &[PromptMemory],
) -> Result<(
    Result<Option<PromptMemoryPoolExtraction>>,
    Vec<Value>,
    Vec<PromptRun>,
)> {
    let (mut runs, tags) = tagged_pool(pool_size);
    for run in &mut runs {
        run.response_text = Some(BODY.into());
    }
    let (config, server) = mock_llm_completions(responses).await?;
    let job =
        crate::service::normalize_prompt_memory_extract_job_config(PromptMemoryExtractJobConfig {
            max_tokens,
            max_attempts: attempts,
            ..Default::default()
        });
    let result = extract_pool_with_llm_using_prompt(
        &config,
        &job,
        &runs,
        &tags[..eligible_count],
        existing,
        include_str!("../../../../../prompts/prompt_memory_extract.md").into(),
        Some(include_str!("../../../../../prompts/prompt_memory_dedup.md").into()),
    )
    .await;
    Ok((result, server.await??, runs))
}

#[tokio::test]
async fn selection_limit_tracks_actual_batch_and_requests_honor_configured_tokens() -> Result<()> {
    for (eligible, selected, budget) in [(16, 9, 32768), (16, 16, 65536), (5, 5, 2048)] {
        let (result, requests, runs) = extract(
            vec![completion(matched_response(BODY, selected), "stop")],
            16,
            eligible,
            budget,
            1,
            &[],
        )
        .await?;
        let Some(PromptMemoryPoolExtraction::Create(candidate)) = result? else {
            panic!("expected valid full candidate")
        };
        candidate.validate_for_write("create", None)?;
        assert_eq!(
            candidate.source_prompt_run_ids,
            runs[..selected].iter().map(|r| r.id).collect::<Vec<_>>()
        );
        assert_eq!(candidate.source_prompt_run_tag_ids.len(), selected);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["max_tokens"], budget);
        let input: Value =
            serde_json::from_str(requests[0]["messages"][1]["content"].as_str().unwrap())?;
        assert_eq!(input["constraints"]["max_selected_cards"], eligible);
        assert_eq!(
            input["source_documents"].as_array().unwrap().len(),
            eligible
        );
        assert_eq!(input["digest_cards"].as_array().unwrap().len(), eligible);
    }
    Ok(())
}

#[test]
fn full_batch_still_rejects_unknown_or_duplicate_sources() -> Result<()> {
    let (mut runs, tags) = tagged_pool(16);
    for run in &mut runs {
        run.response_text = Some(BODY.into());
    }
    for invalid in ["unknown", "duplicate"] {
        let mut response = matched_response(BODY, 16);
        match invalid {
            "unknown" => response["selected_card_ids"]
                .as_array_mut()
                .unwrap()
                .push(json!(17)),
            "duplicate" => response["selected_card_ids"]
                .as_array_mut()
                .unwrap()
                .push(json!(1)),
            _ => unreachable!(),
        }
        assert!(extract_test_selection(&runs, &tags, response).is_err());
    }
    Ok(())
}

#[tokio::test]
async fn truncated_extraction_retries_in_place_with_complete_originals_and_feedback() -> Result<()>
{
    // Valid JSON must still be discarded when the provider reports truncation.
    let (result, requests, _) = extract(
        vec![
            completion(json!({"skip_reason":"must not be accepted"}), "length"),
            completion(matched_response(BODY, 16), "stop"),
        ],
        16,
        16,
        32768,
        2,
        &[],
    )
    .await?;
    let Some(PromptMemoryPoolExtraction::Create(candidate)) = result? else {
        panic!("create")
    };
    assert_eq!(candidate.source_prompt_run_ids.len(), 16);
    assert_eq!(requests.len(), 2, "no additional review stage");
    assert_eq!(requests[0]["messages"][1], requests[1]["messages"][1]);
    let feedback: Value =
        serde_json::from_str(requests[1]["messages"][2]["content"].as_str().unwrap())?;
    assert!(feedback["output_truncation_feedback"].is_string());
    assert_eq!(feedback["max_output_tokens"], 32768);
    Ok(())
}

#[tokio::test]
async fn truncated_fusion_retries_and_respects_the_same_configured_budget() -> Result<()> {
    let old = build_test_memory(Uuid::new_v4(), "来源关联", BODY);
    let update = json!({"decision":"update_memory","target_prompt_memory_id":old.id,
        "title":old.title,"prompt":BODY});
    let (result, requests, _) = extract(
        vec![
            completion(matched_response(BODY, 3), "stop"),
            completion(update.clone(), "MAX_TOKENS"),
            completion(update, "stop"),
        ],
        3,
        3,
        4096,
        2,
        &[old.clone()],
    )
    .await?;
    let Some(PromptMemoryPoolExtraction::UpdateMemory(updated)) = result? else {
        panic!("update")
    };
    updated
        .candidate
        .validate_for_write("update_memory", Some((old.id, old.revision_no)))?;
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|r| r["max_tokens"] == 4096));
    assert_eq!(requests[1]["messages"][1], requests[2]["messages"][1]);
    let feedback: Value =
        serde_json::from_str(requests[2]["messages"][2]["content"].as_str().unwrap())?;
    assert!(feedback["output_truncation_feedback"].is_string());
    Ok(())
}

#[tokio::test]
async fn repeated_truncation_fails_without_returning_a_partial_create_or_update() -> Result<()> {
    for fusion in [false, true] {
        let old = build_test_memory(Uuid::new_v4(), "来源关联", BODY);
        let mut responses = Vec::new();
        if fusion {
            responses.push(completion(matched_response(BODY, 3), "stop"));
        }
        responses.extend(vec![completion(matched_response(BODY, 3), "length"); 2]);
        let existing = if fusion { vec![old] } else { vec![] };
        let (result, requests, _) = extract(responses, 3, 3, 32768, 2, &existing).await?;
        let error = result.unwrap_err();
        assert!(error.downcast_ref::<LlmOutputTruncatedError>().is_some());
        assert!(format!("{error:#}").contains("output truncated"));
        assert_eq!(requests.len(), if fusion { 3 } else { 2 });
    }
    Ok(())
}
