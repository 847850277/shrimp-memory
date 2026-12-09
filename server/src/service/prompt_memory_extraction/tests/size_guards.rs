use super::*;
use crate::domain::{PROMPT_MEMORY_MAX_CHARS, PROMPT_MEMORY_SOFT_MAX_CHARS};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn draft(target: &PromptMemory, chars: usize) -> PromptMemoryCandidate {
    let (runs, tags) = tagged_pool(3);
    let PromptMemoryPoolExtraction::Create(mut candidate) = extract_test_selection(
        &runs,
        &tags,
        json!({"selected_card_ids":[1,2,3],"title":target.title,"prompt":"新".repeat(chars)}),
    )
    .unwrap() else {
        panic!("candidate expected");
    };
    // This fixture isolates size policy; evidence validation has separate pipeline tests.
    candidate.metadata["source"] = json!("size_guard_fixture");
    candidate.metadata.as_object_mut().unwrap().remove("selection");
    candidate.project = target.project.clone();
    candidate.scope_key = target.scope_key.clone();
    candidate
}

#[test]
fn concise_revisions_are_not_rejected_by_the_old_body_length() {
    for old_chars in [1, 999, 2_000, PROMPT_MEMORY_SOFT_MAX_CHARS] {
        let old = build_test_memory(Uuid::new_v4(), "同一机制", &"旧".repeat(old_chars));
        let mut candidate = draft(&old, 1);
        let next = old.next_revision(Some(&candidate)).unwrap();
        assert_eq!(next.prompt.chars().count(), 1);
        candidate.prompt = " \n\t".into();
        assert!(old.next_revision(Some(&candidate)).is_err());
    }
}

#[test]
fn new_cards_accept_the_expanded_budget_in_unicode_chars() {
    for chars in [1, 500, 5_000, 7_000, 9_000] {
        assert!(validate_prompt_memory_size(&"新".repeat(chars), None).is_ok());
    }
    let error = validate_prompt_memory_size(&"新".repeat(9_001), None).unwrap_err();
    assert_eq!(error.prompt_chars, 9_001);
    assert_eq!(error.max_chars, 9_000);
    assert_eq!(error.old_chars, None);
}

#[test]
fn cards_below_the_soft_limit_can_grow_to_the_hard_limit() {
    let old = build_test_memory(Uuid::new_v4(), "同一机制", &"旧".repeat(6_999));
    let next = old.next_revision(Some(&draft(&old, 9_000))).unwrap();
    assert_eq!(next.prompt.chars().count(), 9_000);
}

#[test]
fn legacy_giant_cards_can_compress_without_losing_audit_or_curation() {
    for old_chars in [7_001, 9_000, 10_000, 13_031] {
        let mut old = build_test_memory(Uuid::new_v4(), "同一机制", &"旧".repeat(old_chars));
        old.topic_id = Some(Uuid::new_v4());
        old.rationale = Some("保留用途".into());
        old.remark = Some("保留边界".into());
        for new_chars in [1, 500, 3_499, 5_000, 7_000, 8_000, PROMPT_MEMORY_MAX_CHARS] {
            if new_chars > old_chars {
                continue;
            }
            let candidate = draft(&old, new_chars);
            let next = old.next_revision(Some(&candidate)).unwrap();
            assert_eq!(next.prompt.chars().count(), new_chars);
            assert_eq!(next.metadata["history"][0]["prompt"], old.prompt);
            assert_eq!(next.id, old.id);
            assert_eq!(next.topic_id, old.topic_id);
            assert_eq!(next.revision_no, old.revision_no + 1);
            assert_eq!(next.rationale, old.rationale);
            assert_eq!(next.remark, old.remark);
        }
        // Confirmations can still append evidence without rewriting a legacy body.
        let merged = old.next_revision(None).unwrap();
        assert_eq!(merged.prompt, old.prompt);
        assert_eq!(merged.metadata, old.metadata);
    }
}

#[test]
fn hard_limit_and_oversized_growth_are_rejected_before_revision() {
    for (old_chars, new_chars) in [
        (2_000, 9_001),
        (7_000, 7_001),
        (8_000, 8_001),
        (10_000, 10_001),
    ] {
        let old = build_test_memory(Uuid::new_v4(), "同一机制", &"旧".repeat(old_chars));
        let mut candidate = draft(&old, 5_000);
        candidate.prompt = "新".repeat(new_chars);
        let error = old.next_revision(Some(&candidate)).unwrap_err();
        let size = error.downcast_ref::<PromptMemorySizeError>().unwrap();
        assert_eq!(size.old_chars, Some(old_chars));
        assert_eq!(size.prompt_chars, new_chars);
        assert!(new_chars > size.max_chars);
    }
}

#[test]
fn prompt_budget_and_per_card_limits_match_validation_without_truncating_legacy_input() {
    let small = build_test_memory(Uuid::new_v4(), "小卡", "abc中文");
    let near = build_test_memory(Uuid::new_v4(), "软上限", &"旧".repeat(7_000));
    let giant = build_test_memory(Uuid::new_v4(), "历史巨卡", &"旧".repeat(10_000));
    let input: Value = serde_json::from_str(&build_dedup_user_prompt(
        &draft(&small, 500),
        &[small, near, giant.clone()],
    ))
    .unwrap();
    let budget = &input["card_size_budget"];
    assert_eq!(budget["target_min_chars"], 500);
    assert_eq!(budget["target_max_chars"], 5_000);
    assert_eq!(budget["soft_max_chars"], 7_000);
    assert_eq!(budget["hard_max_chars"], 9_000);
    let (runs, tags) = tagged_pool(3);
    let pool: Value = serde_json::from_str(&build_pool_user_prompt(&runs, &tags, 3).unwrap()).unwrap();
    assert_eq!(pool["card_size_budget"], *budget);
    let cards = &input["similar_existing_prompt_memories"];
    assert_eq!(cards[0]["prompt_chars"], 5);
    assert_eq!(cards[0]["oversized"], false);
    assert_eq!(cards[0]["update_min_chars"], 1);
    assert_eq!(cards[1]["oversized"], true);
    assert_eq!(cards[1]["update_max_chars"], 7_000);
    assert_eq!(cards[2]["prompt_chars"], 10_000);
    assert_eq!(cards[2]["oversized"], true);
    assert_eq!(cards[2]["update_min_chars"], 1);
    assert_eq!(cards[2]["update_max_chars"], 9_000);
    assert_eq!(cards[2]["prompt"], giant.prompt);
    assert_eq!(input["candidate_prompt_memory"]["prompt_chars"], 500);
}

fn dedup_rule_prompts() -> (String, Value) {
    let old = build_test_memory(Uuid::new_v4(), "执行流程", &"旧".repeat(2_000));
    let input = serde_json::from_str(&build_dedup_user_prompt(&draft(&old, 500), &[old])).unwrap();
    let system = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../prompts/prompt_memory_dedup.md"
    ));
    (system.to_owned(), input)
}

#[test]
fn dedup_rules_prefer_budgeted_updates_and_disallow_detail_or_replacement_splits() {
    let (system, input) = dedup_rule_prompts();
    for prompt in [system, input.to_string()] {
        for required in [
            "同一对象、接口、流程或脚本",
            "方案替换、状态推进、参数调整、版本适配及步骤/细节补充",
            "< 7,000 字或可精炼容纳）时优先 update_memory",
            "旧卡未覆盖新增细节 / 新字段 / 新章节”不能单独作为 create 理由",
            "版本升级 / 参数适配 / 融合工作较多”不构成 create 理由",
            "新方案整体替代旧方案 / 新旧结论相反”属于直接演进替换",
            "应 update_memory 用一句话交代旧方案并写出最新真相",
            "不属于长期并存的独立分支",
            "不得继续变长",
        ] {
            assert!(
                prompt.contains(required),
                "missing decision rule: {required}"
            );
        }
    }
    assert!(input["decision_rules"]["merge"]
        .as_str()
        .unwrap()
        .contains("已完整覆盖全部事实"));
}

#[test]
fn dedup_create_requires_nearest_card_and_a_concrete_independent_boundary() {
    let (system, input) = dedup_rule_prompts();
    for prompt in [
        system.as_str(),
        input["decision_rules"]["create"].as_str().unwrap(),
    ] {
        for required in [
            "存在相近旧卡时，reason 必须写明最接近旧卡的 ID",
            "为何无法在预算内精炼融合",
            "仅当真正属于不同子模块/独立故障域",
            "oversized=true",
            "且候选有独立复用边界",
            "不同环境方案长期并存互不替代时才 create",
            "同一具体机制的直接更新仍应精炼后 update_memory",
        ] {
            assert!(
                prompt.contains(required),
                "missing create requirement: {required}"
            );
        }
    }
}

#[test]
fn dedup_examples_are_shared_generic_scenarios_without_project_identifiers() {
    let (system, input) = dedup_rule_prompts();
    let examples = input["decision_examples"].as_array().unwrap();
    // An exact allowlist keeps production project names, URLs and paths out of
    // the published examples without embedding private identifiers in tests.
    let expected = [
        "同一执行链路新版本移除旧确认流程：update_memory，说明旧确认流程已被移除，保留当前执行步骤。",
        "同一导出脚本适配新版本模型参数：update_memory，融合最新参数与仍有效的导出步骤。",
        "同一检索架构拍板从方案 A 改为方案 B：update_memory，用一句话交代方案 A 已被替代并写清方案 B，不将演进误作并行 create。",
    ];
    assert_eq!(examples.len(), expected.len());
    for (actual, expected) in examples.iter().zip(expected) {
        assert_eq!(actual.as_str(), Some(expected));
        assert!(system.contains(expected));
    }
}

#[tokio::test]
async fn sqlite_rechecks_size_before_consuming_runs_and_preserves_legacy_history() -> Result<()> {
    use crate::{
        config::{SqliteConfig, StorageConfig},
        storage::{build_timeline_stores, PromptRunReadQuery, TimelineReadStoreExt},
    };
    let stores = build_timeline_stores(&StorageConfig::Sqlite(SqliteConfig {
        path: ":memory:".into(),
    }))
    .await?;
    stores.writer.bootstrap().await?;
    // Raw storage insertion simulates an existing legacy card, not a new API write.
    let old = build_test_memory(Uuid::new_v4(), "同一机制", &"旧".repeat(10_000));
    stores.writer.insert_prompt_memory(&old).await?;
    let (runs, _) = tagged_pool(3);
    stores.writer.insert_prompt_run(&runs[0]).await?;
    let mut candidate = draft(&old, 5_000);
    candidate.prompt = "新".repeat(9_001);
    assert!(stores
        .writer
        .update_prompt_memory_in_place(&old, Some(&candidate), &[runs[0].id], &[],)
        .await
        .is_err());
    let unchanged = stores.writer.get_prompt_memory(old.id).await?.unwrap();
    assert_eq!(unchanged.revision_no, old.revision_no);
    assert_eq!(unchanged.prompt, old.prompt);
    let run = stores
        .reader
        .fetch(PromptRunReadQuery::by_id(runs[0].id.to_string()))
        .await?
        .pop()
        .unwrap();
    assert!(run.memory_extracted_at.is_none());
    assert!(run.prompt_memory_id.is_none());

    candidate.prompt = "保留有效条件与当前结论，合并重复描述。".into();
    let saved = stores
        .writer
        .update_prompt_memory_in_place(&old, Some(&candidate), &[runs[0].id], &[])
        .await?;
    assert_eq!(saved.revision_no, old.revision_no + 1);
    assert_eq!(saved.prompt, candidate.prompt);
    assert_eq!(saved.metadata["history"][0]["prompt"], old.prompt);
    let run = stores
        .reader
        .fetch(PromptRunReadQuery::by_id(runs[0].id.to_string()))
        .await?
        .pop()
        .unwrap();
    assert!(run.memory_extracted_at.is_some());
    assert_eq!(run.prompt_memory_id, Some(old.id));
    Ok(())
}

// Real local HTTP responses exercise parsing, validation and request feedback
// together, including the original source IDs retained across failed attempts.
pub(super) async fn mock_llm(
    responses: Vec<Value>,
) -> Result<(LlmDigestConfig, tokio::task::JoinHandle<Result<Vec<Value>>>)> {
    mock_llm_completions(responses.into_iter().map(|response|
        json!({"choices":[{"message":{"content":response.to_string()}}]})
    ).collect()).await
}

pub(super) async fn mock_llm_completions(
    responses: Vec<Value>,
) -> Result<(LlmDigestConfig, tokio::task::JoinHandle<Result<Vec<Value>>>)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for response in responses {
            let (mut socket, _) =
                tokio::time::timeout(Duration::from_secs(120), listener.accept()).await??;
            let mut bytes = Vec::new();
            loop {
                let mut chunk = [0u8; 4096];
                let n = tokio::time::timeout(Duration::from_secs(120), socket.read(&mut chunk))
                    .await??;
                ensure!(n > 0, "incomplete HTTP request");
                bytes.extend_from_slice(&chunk[..n]);
                if let Some(split) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                    let length = std::str::from_utf8(&bytes[..split])?
                        .lines()
                        .filter_map(|line| line.split_once(':'))
                        .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                        .context("request length")?
                        .1
                        .trim()
                        .parse::<usize>()?;
                    if bytes.len() >= split + 4 + length {
                        requests.push(serde_json::from_slice(
                            &bytes[split + 4..split + 4 + length],
                        )?);
                        break;
                    }
                }
            }
            let body = response.to_string();
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).as_bytes()).await?;
        }
        Ok(requests)
    });
    Ok((
        LlmDigestConfig {
            provider: LlmProvider::OpenAi,
            api_key: String::new(),
            base_url: format!("http://{address}/v1"),
            model: "memory-size-retry-test".into(),
            max_tokens: 8192,
            temperature: 0.1,
            timeout_seconds: 5,
            log_mode: PromptRunLogMode::Compact,
            request_limits: Default::default(),
        },
        server,
    ))
}

async fn govern(
    responses: Vec<Value>,
    candidate: PromptMemoryCandidate,
    target: PromptMemory,
) -> Result<(Result<Option<PromptMemoryPoolExtraction>>, Vec<Value>)> {
    let (config, server) = mock_llm(responses).await?;
    let client = reqwest::Client::builder().no_proxy().build()?;
    let job = PromptMemoryExtractJobConfig {
        max_attempts: 2,
        ..Default::default()
    };
    let result = dedupe_candidate_with_llm(
        &config,
        &client,
        &config.chat_completions_url()?,
        candidate,
        &[],
        &[target],
        &job,
        Some(
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../prompts/prompt_memory_dedup.md"
            ))
            .into(),
        ),
    )
    .await;
    let requests = server.await??;
    for request in &requests {
        assert_eq!(request["max_tokens"], 32_768);
    }
    Ok((result, requests))
}

fn update(target: &PromptMemory, chars: usize) -> Value {
    json!({"decision":"update_memory","target_prompt_memory_id":target.id,"title":target.title,"prompt":"新".repeat(chars)})
}

fn feedback(requests: &[Value]) -> Value {
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["messages"].as_array().unwrap().len(), 2);
    assert_eq!(requests[1]["messages"].as_array().unwrap().len(), 3);
    assert_eq!(requests[0]["messages"][1], requests[1]["messages"][1]);
    let feedback: Value =
        serde_json::from_str(requests[1]["messages"][2]["content"].as_str().unwrap()).unwrap();
    assert_eq!(feedback["card_size_budget"]["hard_max_chars"], 9_000);
    feedback
}

#[tokio::test]
async fn oversized_update_retries_with_feedback_and_can_create_the_original_candidate() -> Result<()>
{
    let target = build_test_memory(Uuid::new_v4(), "同一机制", &"旧".repeat(10_000));
    let candidate = draft(&target, 800);
    let (result, requests) = govern(
        vec![
            update(&target, 10_001),
            json!({"decision":"create","reason":"独立排障主题"}),
        ],
        candidate.clone(),
        target,
    )
    .await?;
    let Some(PromptMemoryPoolExtraction::Create(created)) = result? else {
        panic!("create expected");
    };
    assert_eq!(created.id, candidate.id);
    assert_eq!(created.prompt, candidate.prompt);
    assert_eq!(
        created.source_prompt_run_ids,
        candidate.source_prompt_run_ids
    );
    assert_eq!(
        created.source_prompt_run_tag_ids,
        candidate.source_prompt_run_tag_ids
    );
    let feedback = feedback(&requests);
    assert_eq!(feedback["rejected_body"]["prompt_chars"], 10_001);
    assert_eq!(feedback["rejected_body"]["old_chars"], 10_000);
    for choice in ["create", "update_memory", "merge"] {
        assert!(feedback["memory_size_feedback"]
            .as_str()
            .unwrap()
            .contains(choice));
    }
    Ok(())
}

#[tokio::test]
async fn invalid_updates_retry_and_converge_to_a_complete_compressed_revision() -> Result<()> {
    // Hard limit, soft-limit growth and empty bodies still produce retry feedback.
    for (old_chars, rejected_chars, corrected_chars) in [
        (10_000, 9_001, 5_000),
        (13_031, 0, 500),
        (7_000, 7_001, 5_000),
        (7_200, 8_000, 5_000),
        (2_000, 0, 100),
    ] {
        let target = build_test_memory(Uuid::new_v4(), "同一机制", &"旧".repeat(old_chars));
        let candidate = draft(&target, 800);
        let (result, requests) = govern(
            vec![
                update(&target, rejected_chars),
                update(&target, corrected_chars),
            ],
            candidate.clone(),
            target.clone(),
        )
        .await?;
        let Some(PromptMemoryPoolExtraction::UpdateMemory(updated)) = result? else {
            panic!("update expected");
        };
        assert_eq!(updated.target_prompt_memory_id, target.id);
        assert_eq!(updated.expected_revision_no, target.revision_no);
        assert_eq!(updated.candidate.prompt.chars().count(), corrected_chars);
        assert_eq!(
            updated.candidate.source_prompt_run_ids,
            candidate.source_prompt_run_ids
        );
        assert_eq!(
            updated.candidate.source_prompt_run_tag_ids,
            candidate.source_prompt_run_tag_ids
        );
        assert!(target.next_revision(Some(&updated.candidate)).is_ok());
        let feedback = feedback(&requests);
        assert_eq!(feedback["rejected_body"]["prompt_chars"], rejected_chars);
    }
    Ok(())
}

#[tokio::test]
async fn repeated_oversized_updates_fail_without_consuming_sources_or_falling_back_to_create(
) -> Result<()> {
    let target = build_test_memory(Uuid::new_v4(), "同一机制", &"旧".repeat(10_000));
    let candidate = draft(&target, 800);
    let (result, requests) = govern(
        vec![update(&target, 9_001), update(&target, 9_001)],
        candidate,
        target,
    )
    .await?;
    let error = result.unwrap_err();
    assert!(error.to_string().contains("sources retained for retry"));
    assert!(error.downcast_ref::<PromptMemorySizeError>().is_some());
    feedback(&requests);
    Ok(())
}

#[tokio::test]
async fn oversized_stage_one_candidate_retries_before_any_create_bypass() -> Result<()> {
    let (config, server) = mock_llm(vec![
        super::select_for_match::matched_response(&"旧".repeat(9_001), 3),
        super::select_for_match::matched_response(&"新".repeat(5_000), 3),
    ])
    .await?;
    let (mut runs, tags) = tagged_pool(3);
    for run in &mut runs { run.response_text = Some("新".repeat(5_000)); }
    let result = extract_pool_with_llm_using_prompt(
        &config,
        &PromptMemoryExtractJobConfig {
            max_attempts: 2,
            max_tokens: 16_384,
            ..Default::default()
        },
        &runs,
        &tags,
        &[],
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../prompts/prompt_memory_extract.md"
        ))
        .into(),
        None,
    )
    .await?;
    let Some(PromptMemoryPoolExtraction::Create(candidate)) = result else {
        panic!("create expected");
    };
    assert_eq!(candidate.prompt.chars().count(), 5_000);
    assert_eq!(
        candidate.source_prompt_run_ids,
        runs.iter().map(|r| r.id).collect::<Vec<_>>()
    );
    let requests = server.await??;
    for request in &requests {
        assert_eq!(request["max_tokens"], 16_384);
    }
    let feedback = feedback(&requests);
    assert_eq!(feedback["rejected_body"]["prompt_chars"], 9_001);
    Ok(())
}
