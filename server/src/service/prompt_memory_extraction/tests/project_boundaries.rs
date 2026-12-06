use super::*;

#[tokio::test]
async fn oversized_selection_is_corrected_with_feedback_and_a_regenerated_body() -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for count in [9, 3] {
            let (mut socket, _) =
                tokio::time::timeout(Duration::from_secs(60), listener.accept()).await??;
            let mut bytes = Vec::new();
            loop {
                let mut chunk = [0u8; 4096];
                let n = tokio::time::timeout(Duration::from_secs(60), socket.read(&mut chunk))
                    .await??;
                ensure!(n > 0, "incomplete HTTP request");
                bytes.extend_from_slice(&chunk[..n]);
                if let Some(split) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = std::str::from_utf8(&bytes[..split])?;
                    let length = headers
                        .lines()
                        .filter_map(|line| line.split_once(':'))
                        .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                        .context("request length")?
                        .1
                        .trim()
                        .parse::<usize>()?;
                    if bytes.len() >= split + 4 + length {
                        requests.push(serde_json::from_slice::<serde_json::Value>(
                            &bytes[split + 4..split + 4 + length],
                        )?);
                        break;
                    }
                }
            }
            let selection = json!({"selected_card_ids":(1..=count).collect::<Vec<_>>(),"title":"选卡纠偏","prompt":if count==9 {"错误的大簇正文不可沿用"} else {"重新生成的三张卡片完整正文"}});
            let response =
                json!({"choices":[{"message":{"content":selection.to_string()}}]}).to_string();
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",response.len(),response).as_bytes()).await?;
        }
        Ok::<_, anyhow::Error>(requests)
    });
    let config = LlmDigestConfig {
        provider: LlmProvider::OpenAi,
        api_key: String::new(),
        base_url: format!("http://{address}/v1"),
        model: "selection-retry-test".into(),
        max_tokens: 8192,
        temperature: 0.1,
        timeout_seconds: 5,
        log_mode: PromptRunLogMode::Compact,
        request_limits: Default::default(),
    };
    let job = PromptMemoryExtractJobConfig {
        max_attempts: 2,
        ..Default::default()
    };
    let (runs, tags) = tagged_pool(16);
    let Some(PromptMemoryPoolExtraction::Create(candidate)) = extract_pool_with_llm_using_prompt(
        &config,
        &job,
        &runs,
        &tags,
        &[],
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../prompts/prompt_memory_extract.md"
        ))
        .into(),
    )
    .await?
    else {
        panic!("corrected candidate")
    };
    assert_eq!(
        candidate.source_prompt_run_ids,
        runs[..3].iter().map(|r| r.id).collect::<Vec<_>>()
    );
    assert_eq!(candidate.source_prompt_run_tag_ids.len(), 3);
    assert_eq!(candidate.prompt, "重新生成的三张卡片完整正文");
    let requests = server.await??;
    assert_eq!(requests[0]["messages"].as_array().unwrap().len(), 2);
    let feedback: serde_json::Value =
        serde_json::from_str(requests[1]["messages"][2]["content"].as_str().unwrap())?;
    assert_eq!(feedback["max_selected_cards"], 8);
    assert!(feedback["selection_feedback"]
        .as_str()
        .unwrap()
        .contains("重新生成"));
    Ok(())
}

fn candidate(_scope: Option<&str>) -> PromptMemoryCandidate {
    let (runs, tags) = tagged_pool(3);
    let PromptMemoryPoolExtraction::Create(candidate) = extract_test_selection(
        &runs,
        &tags,
        json!({"selected_card_ids":[1,2,3],"title":"新的结论","prompt":"保留旧前提并补充实现细节"}),
    )
    .unwrap() else {
        panic!("candidate expected")
    };
    candidate
}

#[test]
fn stage_two_ignores_topic_assignments_but_enforces_the_project_boundary() {
    for topic_id in [None, Some(Uuid::new_v4())] {
        let mut target = build_test_memory(Uuid::new_v4(), "已有机制", "保留旧前提");
        target.topic_id = topic_id;
        for action in ["merge", "update_memory"] {
            let response = json!({"decision":action,"target_prompt_memory_id":target.id,"title":"完整标题","prompt":"保留旧前提；新增事实","topic_action":"new","topic_key":"ignored-legacy-output","environment":[],"verification_status":17,"fact_time":"not-a-date"});
            let decision = parse_prompt_memory_dedup_response(&response.to_string()).unwrap();
            let governed = build_pool_extraction_from_dedup_response(
                candidate(None),
                &[target.clone()],
                decision,
            )
            .unwrap()
            .unwrap();
            assert!(matches!(
                governed,
                PromptMemoryPoolExtraction::MergeIntoExisting(_)
                    | PromptMemoryPoolExtraction::UpdateMemory(_)
            ));
            let mut foreign = target.clone();
            foreign.project = Some("foreign".into());
            let decision = parse_prompt_memory_dedup_response(&response.to_string()).unwrap();
            assert!(build_pool_extraction_from_dedup_response(
                candidate(None),
                &[foreign],
                decision
            )
            .is_err());
        }
    }
}

#[test]
fn complete_bodies_are_provided_without_topic_or_history_inputs() {
    let mut old = build_test_memory(
        Uuid::new_v4(),
        "完整机制",
        &format!("{}尾部必须保留", "有效参数与路径。".repeat(3000)),
    );
    old.topic_id = Some(Uuid::new_v4());
    old.metadata = json!({"history":[{"prompt":"不应召回的旧快照"}]});
    let request: serde_json::Value =
        serde_json::from_str(&build_dedup_user_prompt(&candidate(None), &[old.clone()])).unwrap();
    assert_eq!(
        request["similar_existing_prompt_memories"][0]["prompt"],
        old.prompt
    );
    let text = request.to_string();
    for forbidden in [
        "topic_id",
        "topic_key",
        "topic_action",
        "history",
        "不应召回的旧快照",
        "environment",
        "fact_time",
        "verification_status",
    ] {
        assert!(!text.contains(forbidden));
    }
    assert!(!serde_json::to_string(&candidate(None))
        .unwrap()
        .contains("topic_"));
}

#[test]
fn semantic_ranking_preserves_old_active_cards_and_limits_to_twelve_same_project_cards() {
    let mut change = candidate(None);
    change.title = "Vertex 限流".into();
    change.prompt = "Vertex concurrency RPM 配置".into();
    let mut recent = build_test_memory(Uuid::new_v4(), &change.title, &change.prompt);
    recent.scope_key = change.scope_key.clone();
    recent.created_at = Utc::now() - chrono::Duration::days(500);
    recent.updated_at = Utc::now();
    recent.topic_id = Some(Uuid::new_v4());
    let mut older = recent.clone();
    older.id = Uuid::new_v4();
    older.created_at = Utc::now();
    older.updated_at -= chrono::Duration::days(5);
    older.topic_id = None;
    let mut foreign = recent.clone();
    foreign.project = Some("foreign".into());
    let mut rows = vec![foreign, older.clone(), recent.clone()];
    for _ in 0..20 {
        let mut m = older.clone();
        m.id = Uuid::new_v4();
        rows.push(m);
    }
    let ranked = similar_existing_prompt_memories(&change, &rows, 12);
    assert_eq!(ranked.len(), 12);
    assert_eq!(ranked[0].id, recent.id);
    assert!(ranked.iter().all(|m| m.project == change.project));
}

#[test]
fn missing_stage_two_decision_never_silently_creates_a_card() {
    let target = build_test_memory(Uuid::new_v4(), "现有配置", "有效旧前提");
    for response in [
        json!({}),
        json!({"decision":""}),
        json!({"decision":"unknown"}),
    ] {
        let decision = parse_prompt_memory_dedup_response(&response.to_string()).unwrap();
        assert!(build_pool_extraction_from_dedup_response(
            candidate(Some("llm-backend")),
            &[target.clone()],
            decision
        )
        .is_err());
    }
}

#[test]
fn unpersisted_candidate_id_is_never_a_model_input_or_a_valid_update_target() {
    let draft = candidate(None);
    let old = build_test_memory(Uuid::new_v4(), "已有机制", "保留旧前提");
    let input: serde_json::Value = serde_json::from_str(&build_dedup_user_prompt(
        &draft, &[old.clone()],
    )).unwrap();
    assert!(input["candidate_prompt_memory"].get("id").is_none());
    assert!(!input.to_string().contains(&draft.id.to_string()));
    assert_eq!(input["similar_existing_prompt_memories"][0]["id"], json!(old.id));
    let decision = parse_prompt_memory_dedup_response(&json!({
        "decision":"update_memory", "target_prompt_memory_id":draft.id,
        "title":"完整标题", "prompt":"保留旧前提，并补充新的参数配置。"
    }).to_string()).unwrap();
    let error = build_pool_extraction_from_dedup_response(draft, &[old], decision).unwrap_err();
    assert!(error.to_string().contains("unknown target_prompt_memory_id"));
}

#[test]
fn replacing_obsolete_steps_may_shorten_a_card_without_erasing_valid_facts() {
    let retained = "前提：仅生产环境；配置路径 /app/.env，端口 7879；失败时保留规则兜底和人工修正，发布后复测标签。";
    let old_body = format!(
        "{}{}",
        retained.repeat(2),
        "旧方案：依次匹配关键词并维护重复规则列表。".repeat(8)
    );
    let target = build_test_memory(Uuid::new_v4(), "标签生成机制", &old_body);
    let mut change = candidate(Some("llm-backend"));
    change.project = target.project.clone();
    change.prompt = format!(
        "{}由旧关键词方案演进为 LLM 主分类。并发为 4，RPM=14；临时错误重试后回到规则兜底。",
        retained.repeat(2)
    );
    let ratio = change.prompt.chars().count() * 100 / old_body.chars().count();
    assert!(
        (50..70).contains(&ratio),
        "exercise a legitimate replacement rejected by the old 70% guard"
    );
    let next = target.next_revision(Some(&change)).unwrap();
    assert!(next.prompt.contains(retained));
    assert!(next.prompt.contains("RPM=14"));
    assert_eq!(next.metadata["history"][0]["prompt"], old_body);
    assert_eq!(next.revision_no, target.revision_no + 1);
    for incomplete in ["", " ", "仅一行增量摘要"] {
        change.prompt = incomplete.into();
        assert!(target.next_revision(Some(&change)).is_err());
    }
}

#[tokio::test]
async fn governance_transport_failure_keeps_sources_retryable_in_incremental_mode() {
    let target = build_test_memory(Uuid::new_v4(), "LLM 配置", "LLM 配置有效旧前提");
    let mut change = candidate(Some("llm-backend"));
    change.title = target.title.clone();
    change.prompt = target.prompt.clone();
    // Close a newly assigned local port: connection refusal is deterministic and has no external side effects.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    drop(listener);
    let config = LlmDigestConfig {
        provider: LlmProvider::OpenAi,
        api_key: String::new(),
        base_url: url.clone(),
        model: "test".into(),
        max_tokens: 100,
        temperature: 0.1,
        timeout_seconds: 2,
        log_mode: PromptRunLogMode::Compact,
        request_limits: Default::default(),
    };
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    let job = PromptMemoryExtractJobConfig {
        full_sweep: false,
        max_attempts: 1,
        ..Default::default()
    };
    let result = dedupe_candidate_with_llm(&config, &client, &url, change, &[target], &job).await;
    assert!(
        result.is_err(),
        "a failed governance call must not create a new card or consume source runs"
    );
}

#[test]
fn stage_one_minimal_v1_fields_are_sufficient_and_have_no_qualifier_dependencies() {
    let (runs, tags) = tagged_pool(3);
    let response = json!({"selected_card_ids":[1,2,3],"title":"配置约定","prompt":"配置读取统一通过服务封装，调用方不自行拼装底层查询。","rationale":"后续新增配置读取入口时复用。","remark":"输入未提供参数名，不自行补全。","scope_key":"project/shrimp-memory-rs/config/access","confidence":0.9});
    let PromptMemoryPoolExtraction::Create(card) = extract_test_selection(&runs, &tags, response).unwrap() else { panic!("minimal candidate"); };
    assert_eq!(card.source_prompt_run_ids.len(), 3);
    assert_eq!(card.source_prompt_run_tag_ids.len(), 3);
    let value = serde_json::to_value(&card).unwrap();
    for field in ["environment", "fact_time", "verification_status", "topic_id"] {
        assert!(value.get(field).is_none());
    }
    let input: serde_json::Value = serde_json::from_str(&build_pool_user_prompt(&runs, &tags, 3, 8)).unwrap();
    assert!(input["digest_cards"].as_array().unwrap().iter().all(|c| c.as_object().unwrap().len() == 3));
    let prompt = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../prompts/prompt_memory_extract.md"));
    for field in ["freeze_clusters", "environment", "fact_time", "verification_status", "topic_key"] {
        assert!(!prompt.contains(field));
    }
}
