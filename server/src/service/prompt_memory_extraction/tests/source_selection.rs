use super::super::select_for_match as guards;
use super::size_guards::mock_llm;
use super::*;
use serde_json::Value;

const BODY: &str = "来源关联保存 Memory 与 Run 的关系，Topic 通过记忆的 topic_id 关联。";
const EIGHT: &[usize] = &[1, 2, 4, 5, 7, 8, 9, 10];
const THREE: &[usize] = &[2, 5, 10];

fn pool() -> (Vec<PromptRun>, Vec<PromptRunTag>) {
    let (mut runs, mut tags) = tagged_pool(10);
    for run in &mut runs {
        run.response_text = Some(BODY.into());
        tags.push(build_test_tag(
            run.id,
            "stage",
            "confirmed",
            None,
            None,
            json!({}),
        ));
    }
    (runs, tags)
}

fn selection(matched: &[usize]) -> Value {
    json!({"selected_card_ids":(1..=10).collect::<Vec<_>>(),"title":"来源关联","prompt":BODY,
        "select_for_match":{"center":"来源关联","matched_card_ids":matched}})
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

fn candidate(runs: &[PromptRun], tags: &[PromptRunTag]) -> Result<PromptMemoryCandidate> {
    let PromptMemoryPoolExtraction::Create(candidate) = checked(selection(EIGHT), runs, tags, 3)?
    else {
        panic!("create")
    };
    Ok(candidate)
}

fn decision(action: &str, old: &PromptMemory, used: &[usize]) -> Value {
    json!({"decision":action,"target_prompt_memory_id":old.id,"title":old.title,"prompt":BODY,"selected_card_ids":used})
}

fn govern(
    raw: &Value,
    candidate: &PromptMemoryCandidate,
    old: &PromptMemory,
    tags: &[PromptRunTag],
) -> Result<PromptMemoryPoolExtraction> {
    let parsed = parse_prompt_memory_dedup_response(&raw.to_string())?;
    let mut final_candidate = candidate.clone();
    if let Some(ids) = &parsed.selected_card_ids {
        if let Some(skip) = guards::narrow_sources(&mut final_candidate, ids, tags, 3)? {
            return Ok(PromptMemoryPoolExtraction::Skip(skip));
        }
    }
    let mut extraction =
        build_pool_extraction_from_dedup_response(final_candidate, &[old.clone()], parsed)?
            .unwrap();
    guards::approve_governance(candidate, &[old.clone()], &mut extraction)?;
    Ok(extraction)
}

fn assert_sources(
    candidate: &PromptMemoryCandidate,
    runs: &[PromptRun],
    tags: &[PromptRunTag],
    kept: &[usize],
) {
    let ids = kept.iter().map(|n| runs[n - 1].id).collect::<Vec<_>>();
    assert_eq!(candidate.source_prompt_run_ids, ids);
    assert_eq!(
        candidate.source_prompt_run_tag_ids,
        tags.iter()
            .filter(|t| ids.contains(&t.prompt_run_id))
            .map(|t| t.id)
            .collect::<Vec<_>>()
    );
    assert_eq!(
        candidate
            .source_documents
            .iter()
            .map(|d| d["card_id"].as_u64().unwrap() as usize)
            .collect::<Vec<_>>(),
        kept
    );
    assert_eq!(
        candidate.id,
        deterministic_candidate_id(
            candidate.project.as_deref().unwrap(),
            &candidate.scope_key,
            &ids
        )
    );
    assert_eq!(candidate.prompt, BODY);
}

#[test]
fn unmatched_records_are_removed_before_summary_binding_and_keep_original_ids() -> Result<()> {
    let (runs, tags) = pool();
    let candidate = candidate(&runs, &tags)?;
    assert_sources(&candidate, &runs, &tags, EIGHT);
    candidate.validate_for_write("create", None)?;
    assert_eq!(
        candidate.metadata["selection"]["excluded_card_ids"],
        json!([3, 6])
    );
    assert_eq!(
        candidate.metadata["selection"]["matched_card_ids"],
        json!(EIGHT)
    );
    Ok(())
}

#[test]
fn all_governance_actions_use_only_the_matched_subset_and_reseal() -> Result<()> {
    let (runs, tags) = pool();
    let candidate = candidate(&runs, &tags)?;
    let old = build_test_memory(Uuid::new_v4(), "来源关联", BODY);
    for action in ["create", "update_memory", "merge"] {
        let extraction = govern(&decision(action, &old, THREE), &candidate, &old, &tags)?;
        let output = match extraction {
            PromptMemoryPoolExtraction::Create(c) => c,
            PromptMemoryPoolExtraction::UpdateMemory(u) => u.candidate,
            PromptMemoryPoolExtraction::MergeIntoExisting(m) => m.candidate,
            _ => panic!("candidate"),
        };
        assert_sources(&output, &runs, &tags, THREE);
        assert_eq!(
            output.metadata["selection"]["governance_card_ids"],
            json!(THREE)
        );
        output.validate_for_write(
            action,
            (action != "create").then_some((old.id, old.revision_no)),
        )?;
        assert!(matches!(
            govern(&decision(action, &old, &[2, 5]), &candidate, &old, &tags)?,
            PromptMemoryPoolExtraction::Skip(_)
        ));
        for ids in [&[2, 3, 5][..], &[2, 2, 5][..], &[2, 5, 11][..]] {
            assert!(govern(&decision(action, &old, ids), &candidate, &old, &tags).is_err());
        }
        let mut inherited = decision(action, &old, EIGHT);
        inherited
            .as_object_mut()
            .unwrap()
            .remove("selected_card_ids");
        assert!(govern(&inherited, &candidate, &old, &tags).is_ok());
    }
    Ok(())
}

#[tokio::test]
async fn only_the_existing_extraction_and_governance_calls_are_used() -> Result<()> {
    for fusion in [false, true] {
        let (runs, tags) = pool();
        let old = build_test_memory(Uuid::new_v4(), "来源关联", BODY);
        let mut responses = vec![selection(EIGHT)];
        if fusion {
            responses.push(decision("update_memory", &old, THREE));
        }
        let (config, server) = mock_llm(responses).await?;
        let existing = if fusion { vec![old] } else { vec![] };
        let result = extract_pool_with_llm_using_prompt(
            &config,
            &PromptMemoryExtractJobConfig {
                max_attempts: 1,
                ..Default::default()
            },
            &runs,
            &tags,
            &existing,
            include_str!("../../../../../prompts/prompt_memory_extract.md").into(),
            Some(include_str!("../../../../../prompts/prompt_memory_dedup.md").into()),
        )
        .await?;
        let requests = server.await??;
        assert_eq!(requests.len(), if fusion { 2 } else { 1 });
        match result.unwrap() {
            PromptMemoryPoolExtraction::Create(c) => assert_sources(&c, &runs, &tags, EIGHT),
            PromptMemoryPoolExtraction::UpdateMemory(u) => {
                assert_sources(&u.candidate, &runs, &tags, THREE)
            }
            _ => panic!("candidate"),
        }
        if fusion {
            let input: Value =
                serde_json::from_str(requests[1]["messages"][1]["content"].as_str().unwrap())?;
            assert_eq!(input["source_documents"].as_array().unwrap().len(), 8);
            assert_eq!(input["source_documents"][2]["card_id"], 4);
        }
    }
    Ok(())
}

#[tokio::test]
async fn sqlite_consumes_only_final_sources_and_keeps_old_evidence_for_update_and_merge(
) -> Result<()> {
    use crate::{
        service::MemoryService,
        storage::{
            sqlite::SqliteStore, PromptMemorySourceReadQuery, PromptRunPoolRef,
            TimelineReadStoreExt, TimelineWriteStore,
        },
    };
    use std::sync::Arc;
    for action in ["create", "update_memory", "merge", "insufficient"] {
        let db = Arc::new(SqliteStore::open(":memory:").await?);
        let service = MemoryService::new(db.clone());
        service.bootstrap().await?;
        let (runs, tags) = pool();
        for run in &runs {
            db.insert_prompt_run(run).await?;
        }
        for tag in &tags {
            db.upsert_prompt_run_tag(tag).await?;
        }
        let historic = build_test_run(Uuid::new_v4(), "历史来源", Some(BODY), None, json!({}));
        db.insert_prompt_run(&historic).await?;
        let old = build_test_memory(Uuid::new_v4(), "来源关联", BODY);
        service
            .save_prompt_memory_with_source_bindings(old.clone(), vec![historic.id], vec![], true)
            .await?;
        let candidate = candidate(&runs, &tags)?;
        let extraction = if action == "insufficient" {
            checked(selection(&[1, 2]), &runs, &tags, 3)?
        } else {
            govern(&decision(action, &old, THREE), &candidate, &old, &tags)?
        };
        let final_id = match &extraction {
            PromptMemoryPoolExtraction::Create(c) => c.id,
            _ => old.id,
        };
        let refs = runs.iter().map(PromptRunPoolRef::from).collect::<Vec<_>>();
        let job = crate::service::build_prompt_memory_extract_job(
            "shrimp-memory",
            &refs,
            &Default::default(),
            Utc::now(),
        );
        db.upsert_prompt_memory_extract_job(&job).await?;
        let job = db
            .claim_prompt_memory_extract_job(
                &job.pool_fingerprint,
                Utc::now(),
                Utc::now(),
                "source-test",
            )
            .await?
            .unwrap();
        service
            .apply_prompt_memory_pool_extraction(
                "source-test",
                "shrimp-memory",
                &job,
                &[old.clone()],
                extraction,
            )
            .await?;
        let kept = if action == "insufficient" {
            vec![]
        } else {
            THREE.iter().map(|n| runs[n - 1].id).collect::<Vec<_>>()
        };
        for run in &runs {
            let saved = db.get_prompt_run(run.id).await?.unwrap();
            assert_eq!(saved.memory_extracted_at.is_some(), kept.contains(&run.id));
            assert_eq!(
                saved.prompt_memory_id,
                kept.contains(&run.id).then_some(final_id)
            );
        }
        let stored_tags = db
            .find_active_prompt_run_tags_for_runs(
                &runs.iter().map(|r| r.id).collect::<Vec<_>>(),
                20,
            )
            .await?;
        assert_eq!(stored_tags.len(), 20);
        for tag in stored_tags {
            assert_eq!(
                tag.prompt_memory_id,
                kept.contains(&tag.prompt_run_id).then_some(final_id)
            );
        }
        let sources = db
            .fetch(PromptMemorySourceReadQuery {
                prompt_memory_ids: vec![],
                prompt_memory_id: Some(final_id.to_string()),
                prompt_run_id: None,
                project: None,
                relation_role: None,
                limit: 100,
            })
            .await?;
        assert_eq!(sources.len(), kept.len() + usize::from(action != "create"));
        if action != "create" {
            assert!(sources.iter().any(|s| s.prompt_run_id == historic.id));
        }
        let saved = db.get_prompt_memory(old.id).await?.unwrap();
        if action == "update_memory" {
            assert_eq!(saved.revision_no, old.revision_no + 1);
            assert_eq!(saved.metadata["history"][0]["prompt"], BODY);
        }
        let pending = db
            .find_oldest_prompt_runs_without_prompt_memory_by_project("shrimp-memory", None, 100)
            .await?;
        assert_eq!(pending.len(), 10 - kept.len());
    }
    Ok(())
}
