use super::*;
use crate::service::{
    build_prompt_memory_extract_job, prompt_memory_from_candidate, tests::RecordingTimelineStore,
    MemoryService,
};
use crate::storage::TimelineWriteStore;
use std::sync::Arc;

fn fixture() -> (PromptMemory, PromptMemoryCandidate, serde_json::Value) {
    let time = DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let mut candidate = PromptMemoryCandidate {
        id: Uuid::new_v4(),
        topic_key: Some("memory-extraction-policy".into()),
        topic_title: Some("记忆提取策略".into()),
        topic_description: None,
        scope_key: "project/shrimp-memory-rs/memory-extraction-policy/interval".into(),
        project: Some("shrimp-memory-rs".into()),
        title: "提取间隔".into(),
        prompt: "线上提取间隔为 30 分钟。".into(),
        rationale: None,
        remark: None,
        environment: Some("production".into()),
        fact_time: Some(time),
        verification_status: "verified_production".into(),
        source_prompt_run_ids: vec![Uuid::new_v4()],
        source_prompt_run_tag_ids: vec![Uuid::new_v4()],
        confidence: Some(0.95),
        metadata: json!({"existing_metadata": true}),
        created_at: time,
    };
    let topic = deterministic_memory_topic_id("shrimp-memory-rs", "memory-extraction-policy");
    let target =
        prompt_memory_from_candidate(&candidate, Some(topic), None, 1, None, "initial", None);
    candidate.id = Uuid::new_v4();
    candidate.prompt = "线上提取间隔改为 10 分钟。".into();
    candidate.fact_time = Some(time + chrono::Duration::hours(1));
    candidate.created_at = time + chrono::Duration::days(1);
    let response = json!({
        "decision": "new_version",
        "target_prompt_memory_id": target.id,
        "reason": "线上提取间隔从 30 分钟改为 10 分钟",
        "version_change": {
            "subject": "提取间隔",
            "previous_fact": target.prompt,
            "current_fact": candidate.prompt
        }
    });
    (target, candidate, response)
}

fn govern(
    candidate: PromptMemoryCandidate,
    target: &PromptMemory,
    response: serde_json::Value,
) -> PromptMemoryPoolExtraction {
    let decision = parse_prompt_memory_dedup_response(&response.to_string()).unwrap();
    build_pool_extraction_from_dedup_response(candidate, std::slice::from_ref(target), decision)
        .unwrap()
        .unwrap()
}

#[test]
fn version_guard_preserves_unsupported_updates_without_losing_sources() {
    for case in [
        "missing_version_change",
        "incomplete_version_change",
        "ungrounded_version_change",
        "missing_shared_subject",
        "unchanged_fact",
        "different_environment",
        "older_fact_time",
    ] {
        let (target, mut candidate, mut response) = fixture();
        let expected = match case {
            "missing_version_change" => {
                response.as_object_mut().unwrap().remove("version_change");
                case
            }
            "incomplete_version_change" => {
                response["version_change"] = json!({"subject": "提取间隔"});
                case
            }
            "ungrounded_version_change" => {
                response["version_change"]["previous_fact"] = json!("提取间隔为 60 分钟。");
                case
            }
            "missing_shared_subject" => {
                candidate.prompt = "提取失败最多重试 3 次。".into();
                response["version_change"]["current_fact"] = json!(candidate.prompt);
                case
            }
            "unchanged_fact" => {
                candidate.prompt = target.prompt.clone();
                response["version_change"]["current_fact"] = json!(candidate.prompt);
                case
            }
            "different_environment" => {
                candidate.environment = Some("local".into());
                case
            }
            "older_fact_time" => {
                candidate.fact_time = target.fact_time.map(|t| t - chrono::Duration::hours(1));
                case
            }
            _ => unreachable!(),
        };
        let original = candidate.clone();
        let PromptMemoryPoolExtraction::CreateParallel(result) =
            govern(candidate, &target, response)
        else {
            panic!("{case}: unsupported update should remain parallel")
        };
        assert_eq!(result.related_prompt_memory_id, Some(target.id), "{case}");
        assert_eq!(result.candidate.prompt, original.prompt, "{case}");
        assert_eq!(
            result.candidate.source_prompt_run_ids, original.source_prompt_run_ids,
            "{case}"
        );
        assert_eq!(
            result.candidate.source_prompt_run_tag_ids, original.source_prompt_run_tag_ids,
            "{case}"
        );
        assert_eq!(result.candidate.metadata["existing_metadata"], true);
        assert_eq!(
            result.candidate.metadata["version_governance"]["rejection_reason"],
            expected
        );
    }
}

#[test]
fn version_guard_does_not_attach_other_topics_or_projects() {
    for case in [
        "different_topic",
        "unknown_topic",
        "different_project",
        "missing_project",
    ] {
        let (target, mut candidate, response) = fixture();
        match case {
            "different_topic" => candidate.topic_key = Some("deployment".into()),
            "unknown_topic" => candidate.topic_key = Some("general".into()),
            "different_project" => candidate.project = Some("other-project".into()),
            "missing_project" => candidate.project = None,
            _ => unreachable!(),
        }
        let PromptMemoryPoolExtraction::Create(result) = govern(candidate, &target, response)
        else {
            panic!("{case}: must not inherit the unrelated target")
        };
        assert_eq!(
            result.metadata["version_governance"]["applied_decision"],
            "create"
        );
        assert_eq!(
            result.metadata["version_governance"]["rejection_reason"],
            match case {
                "different_topic" | "unknown_topic" => "different_or_unknown_topic",
                _ => case,
            }
        );
    }
}

#[test]
fn version_guard_accepts_grounded_changes_with_normalized_environment_and_legacy_topic() {
    let (mut target, mut candidate, mut response) = fixture();
    target.topic_id = None;
    candidate.environment = Some("prod".into());
    // Scope slugs can evolve; topic identity and fact evidence determine version eligibility.
    candidate.scope_key = "project/shrimp-memory-rs/memory-extraction-policy/interval-10m".into();
    response["version_change"]["current_fact"] = json!("线上提取间隔改为\n10 分钟。");
    let PromptMemoryPoolExtraction::CreateVersion(result) = govern(candidate, &target, response)
    else {
        panic!("same configuration with grounded change should create a version")
    };
    assert_eq!(result.target_prompt_memory_id, target.id);
    assert_eq!(
        result.candidate.metadata["version_governance"]["applied_decision"],
        "new_version"
    );
    assert!(result.candidate.metadata["version_governance"]["rejection_reason"].is_null());
}

async fn assert_creates_version_two(
    target: &PromptMemory,
    candidate: PromptMemoryCandidate,
    response: serde_json::Value,
) {
    let original = candidate.clone();
    let extraction = govern(candidate, target, response);
    assert!(
        matches!(&extraction, PromptMemoryPoolExtraction::CreateVersion(v)
            if v.target_prompt_memory_id == target.id),
        "{:?} -> {:?}: expected CreateVersion, got {extraction:?}",
        target.environment,
        original.environment
    );
    let store = Arc::new(RecordingTimelineStore::default());
    let service = MemoryService::new(store.clone());
    let project = original.project.as_deref().unwrap();
    let job = build_prompt_memory_extract_job(
        project,
        &[],
        &PromptMemoryExtractJobConfig::default(),
        Utc::now(),
    );
    service
        .save_prompt_memory_record_only(target.clone())
        .await
        .unwrap();
    service
        .apply_prompt_memory_pool_extraction(
            "test",
            project,
            &job,
            std::slice::from_ref(target),
            extraction,
        )
        .await
        .unwrap();
    let memories = store
        .find_active_prompt_memories_by_project(project, 10)
        .await
        .unwrap();
    let saved = memories.iter().find(|m| m.id == original.id).unwrap();
    assert_eq!(saved.topic_id, target.topic_id);
    assert_eq!(saved.knowledge_series_id, target.knowledge_series_id);
    assert_eq!(saved.version_no, 2);
    assert_eq!(saved.previous_version_id, Some(target.id));
    assert_eq!(saved.relation_type, "version_update");
    assert_eq!(saved.prompt, original.prompt);
    assert_eq!(saved.environment, original.environment);
    assert_eq!(saved.metadata["existing_metadata"], true);
    assert_eq!(
        saved.metadata["version_governance"]["applied_decision"],
        "new_version"
    );
    assert!(saved.metadata["version_governance"]["rejection_reason"].is_null());
}

#[tokio::test]
async fn version_guard_accepts_descriptive_unparser_subject_as_version_two() {
    let (mut target, mut candidate, mut response) = fixture();
    target.environment = Some("unknown".into());
    candidate.environment = Some("unknown".into());
    target.prompt = "Unparser 列名错误最初归因于 qualifier 丢失。".into();
    candidate.prompt = "Unparser 列名错误现已定位为 qualifier 被重复添加。".into();
    response["version_change"] = json!({
        "subject": "#23138 的 Unparser 列名 qualifier 错误根因",
        "previous_fact": target.prompt,
        "current_fact": candidate.prompt
    });
    assert_creates_version_two(&target, candidate, response).await;
}

#[tokio::test]
async fn version_guard_allows_unspecified_environments_and_separates_concrete_deployments() {
    // Columns: None, unknown, general, local, staging, production, ci.
    let environments = [
        None,
        Some("unknown"),
        Some("general"),
        Some("local"),
        Some("staging"),
        Some("production"),
        Some("ci"),
    ];
    let allowed = [
        [true, true, true, true, true, true, true],
        [true, true, true, true, true, true, true],
        [true, true, true, true, true, true, true],
        [true, true, true, true, false, false, false],
        [true, true, true, false, true, false, false],
        [true, true, true, false, false, true, false],
        [true, true, true, false, false, false, true],
    ];
    for (previous, row) in environments.into_iter().zip(allowed) {
        for (current, accepts) in environments.into_iter().zip(row) {
            let (mut target, mut candidate, mut response) = fixture();
            target.environment = previous.map(str::to_owned);
            candidate.environment = current.map(str::to_owned);
            target.prompt = "LLM 后端采用串行请求。".into();
            candidate.prompt = "LLM 后端改为最多 4 个并发请求。".into();
            response["version_change"] = json!({
                "subject": "LLM 后端",
                "previous_fact": target.prompt,
                "current_fact": candidate.prompt
            });
            if accepts {
                assert_creates_version_two(&target, candidate, response).await;
            } else {
                let result = govern(candidate, &target, response);
                let PromptMemoryPoolExtraction::CreateParallel(result) = result else {
                    panic!("{previous:?} -> {current:?}: expected parallel, got {result:?}");
                };
                assert_eq!(result.related_prompt_memory_id, Some(target.id));
                assert_eq!(
                    result.candidate.metadata["version_governance"]["rejection_reason"],
                    "different_environment"
                );
            }
        }
    }
}

#[test]
fn version_guard_matches_core_terms_without_fragmenting_single_phrases() {
    for (subject, previous, current, accepts) in [
        (
            "根因 Unparser 修正",
            "Unparser 使用旧规则。",
            "unparser 使用新规则。",
            true,
        ),
        (
            "根因：Unparser（修正）",
            "Unparser 使用旧规则。",
            "Unparser 使用新规则。",
            true,
        ),
        (
            "根因Unparser修正",
            "Unparser 使用旧规则。",
            "Unparser 使用新规则。",
            true,
        ),
        (
            "根因的列名限定规则",
            "列名限定规则采用旧实现。",
            "列名限定规则采用新实现。",
            true,
        ),
        ("X", "X 为 1。", "X 为 2。", true),
        (
            "提取间隔",
            "提取间隔为 30 分钟。",
            "提取失败最多重试 3 次。",
            false,
        ),
        (
            "Unparser qualifier",
            "Unparser 使用旧规则。",
            "qualifier 使用新规则。",
            false,
        ),
        ("X 的值", "X 的旧值为 1。", "X 的新值为 2。", false),
        ("# /。", "旧规则。", "新规则。", false),
    ] {
        let (mut target, mut candidate, mut response) = fixture();
        target.prompt = previous.into();
        candidate.prompt = current.into();
        response["version_change"] = json!({
            "subject": subject,
            "previous_fact": previous,
            "current_fact": current
        });
        let result = govern(candidate, &target, response);
        if accepts {
            assert!(
                matches!(result, PromptMemoryPoolExtraction::CreateVersion(_)),
                "{subject}: {result:?}"
            );
        } else {
            let PromptMemoryPoolExtraction::CreateParallel(result) = result else {
                panic!("{subject}: expected parallel, got {result:?}");
            };
            assert_eq!(
                result.candidate.metadata["version_governance"]["rejection_reason"],
                "missing_shared_subject",
                "{subject}"
            );
        }
    }
}

#[test]
fn version_guard_normalizes_quotes_but_still_requires_changed_grounded_facts() {
    let (mut target, mut candidate, mut response) = fixture();
    target.prompt = "原结论：Unparser\t使用 OLD qualifier。".into();
    candidate.prompt = "新结论：UNPARSER 使用\nNEW qualifier。".into();
    response["version_change"] = json!({
        "subject": "unparser",
        "previous_fact": "UNPARSER 使用 old QUALIFIER。",
        "current_fact": "Unparser\t使用 new QUALIFIER。"
    });
    assert!(matches!(
        govern(candidate.clone(), &target, response.clone()),
        PromptMemoryPoolExtraction::CreateVersion(_)
    ));

    for field in ["subject", "previous_fact", "current_fact"] {
        let mut incomplete = response.clone();
        incomplete["version_change"][field] = json!(" \t\n");
        let PromptMemoryPoolExtraction::CreateParallel(result) =
            govern(candidate.clone(), &target, incomplete)
        else {
            panic!("empty {field} must be rejected");
        };
        assert_eq!(
            result.candidate.metadata["version_governance"]["rejection_reason"],
            "incomplete_version_change"
        );
    }
    for (field, invented) in [
        ("previous_fact", "Unparser 使用 invented qualifier。"),
        ("current_fact", "Unparser 使用 invented qualifier。"),
        ("previous_fact", "Unparser 使用 new qualifier。"),
        ("current_fact", "Unparser 使用 old qualifier。"),
    ] {
        let mut ungrounded = response.clone();
        ungrounded["version_change"][field] = json!(invented);
        let PromptMemoryPoolExtraction::CreateParallel(result) =
            govern(candidate.clone(), &target, ungrounded)
        else {
            panic!("{field} must be grounded in its own prompt");
        };
        assert_eq!(
            result.candidate.metadata["version_governance"]["rejection_reason"],
            "ungrounded_version_change"
        );
    }
    candidate.prompt = "UNPARSER 使用\nold QUALIFIER。".into();
    response["version_change"]["current_fact"] = json!(candidate.prompt);
    let PromptMemoryPoolExtraction::CreateParallel(result) = govern(candidate, &target, response)
    else {
        panic!("formatting differences alone must not create a version");
    };
    assert_eq!(
        result.candidate.metadata["version_governance"]["rejection_reason"],
        "unchanged_fact"
    );
}

#[tokio::test]
async fn version_guard_persists_architecture_and_indexes_as_separate_series() {
    let (mut target, mut candidate, mut response) = fixture();
    let project = "shrimp-memory-rs";
    let topic_key = "memory-system-architecture";
    target.topic_id = Some(deterministic_memory_topic_id(project, topic_key));
    target.prompt = "记忆系统采用话题、知识点、原始记录三层结构。".into();
    candidate.topic_key = Some(topic_key.into());
    candidate.prompt = "建表 SQL 去掉联合索引，只保留表结构与主键。".into();
    response["version_change"] = json!({
        "subject": "三层结构",
        "previous_fact": target.prompt,
        "current_fact": candidate.prompt
    });
    let id = candidate.id;
    let expected_prompt = candidate.prompt.clone();
    let extraction = govern(candidate, &target, response);
    let store = Arc::new(RecordingTimelineStore::default());
    let service = MemoryService::new(store.clone());
    let job = build_prompt_memory_extract_job(
        project,
        &[],
        &PromptMemoryExtractJobConfig::default(),
        Utc::now(),
    );
    service
        .save_prompt_memory_record_only(target.clone())
        .await
        .unwrap();
    service
        .apply_prompt_memory_pool_extraction(
            "test",
            project,
            &job,
            std::slice::from_ref(&target),
            extraction,
        )
        .await
        .unwrap();
    let memories = store
        .find_active_prompt_memories_by_project(project, 10)
        .await
        .unwrap();
    let saved = memories.iter().find(|m| m.id == id).unwrap();
    assert_eq!(saved.topic_id, target.topic_id);
    assert_eq!(saved.knowledge_series_id, Some(id));
    assert_eq!(saved.version_no, 1);
    assert_eq!(saved.previous_version_id, None);
    assert_eq!(saved.relation_type, "parallel");
    assert_eq!(saved.prompt, expected_prompt);
    assert_eq!(
        saved.metadata["version_governance"]["rejection_reason"],
        "missing_shared_subject"
    );
    let original = memories.iter().find(|m| m.id == target.id).unwrap();
    assert_eq!(original.prompt, target.prompt);
    assert_eq!(original.knowledge_series_id, target.knowledge_series_id);
    assert_eq!(original.version_no, 1);
}
