use super::*;

fn candidate(key: Option<&str>) -> PromptMemoryCandidate {
    let (runs, tags) = tagged_pool(3);
    let PromptMemoryPoolExtraction::Create(mut candidate) = extract_test_selection(
        &runs, &tags,
        json!({"selected_card_ids":[1,2,3], "title":"新的结论", "prompt":"补充实现细节", "environment":"unknown"}),
    ).unwrap() else { panic!("candidate expected") };
    candidate.topic_key = key.map(str::to_owned);
    candidate.scope_key = "project/shrimp-memory-rs/中文话题/detail".into();
    candidate
}

fn govern(
    candidate: PromptMemoryCandidate,
    target: &PromptMemory,
    topics: &HashMap<Uuid, MemoryTopic>,
    decision: &str,
) -> PromptMemoryPoolExtraction {
    build_pool_extraction_from_dedup_response(
        candidate,
        std::slice::from_ref(target),
        topics,
        parse_prompt_memory_dedup_response(
            &json!({"decision":decision, "target_prompt_memory_id":target.id}).to_string(),
        )
        .unwrap(),
    )
    .unwrap()
    .unwrap()
}

fn assert_downgrade(
    extraction: PromptMemoryPoolExtraction,
    target: Uuid,
    decision: &str,
    reason: &str,
) {
    let PromptMemoryPoolExtraction::Create(candidate) = extraction else {
        panic!("independent create expected")
    };
    let downgrade = &candidate.metadata["topic_boundary_downgrade"];
    assert_eq!(downgrade["target_prompt_memory_id"], json!(target));
    assert_eq!(downgrade["decision"], decision);
    assert_eq!(downgrade["reason"], reason);
    assert_eq!(candidate.environment.as_deref(), Some("unknown"));
    assert_eq!(candidate.metadata["version"], "prompt_memory_extract_v4");
}

fn assert_relation(extraction: PromptMemoryPoolExtraction, decision: &str) {
    assert!(matches!(
        (extraction, decision),
        (PromptMemoryPoolExtraction::CreateVersion(_), "new_version")
            | (PromptMemoryPoolExtraction::CreateParallel(_), "parallel")
            | (PromptMemoryPoolExtraction::CreateConflict(_), "conflict")
    ));
}

#[test]
fn general_and_lossy_keys_never_cross_explicit_topics_in_either_direction() {
    let topics = test_topics(&["llm-backend", "general"]);
    for decision in ["new_version", "parallel", "conflict"] {
        for key in [Some("general"), Some("纯中文"), Some(""), Some("  "), None] {
            let candidate = candidate(key);
            assert_eq!(candidate.normalized_topic_key(), "general");
            for target_id in [
                None,
                Some(deterministic_memory_topic_id(
                    "shrimp-memory-rs",
                    "llm-backend",
                )),
            ] {
                let mut target = build_test_memory(Uuid::new_v4(), "旧结论", "正文");
                target.topic_id = target_id;
                target.metadata = json!({"topic_key":"LLM Backend"});
                assert_downgrade(
                    govern(candidate.clone(), &target, &topics, decision),
                    target.id,
                    decision,
                    "topic_mismatch_or_unresolved",
                );
            }
        }
        for scope in [
            "",
            "general",
            "纯中文",
            "project/shrimp-memory-rs/general/detail",
        ] {
            let mut target = build_test_memory(Uuid::new_v4(), "旧结论", "正文");
            target.scope_key = scope.into();
            assert_downgrade(
                govern(candidate(Some("llm-backend")), &target, &topics, decision),
                target.id,
                decision,
                "topic_mismatch_or_unresolved",
            );
        }
        let mut target = build_test_memory(Uuid::new_v4(), "通用结论", "正文");
        target.metadata = json!({"topic_key":"general"});
        assert_relation(
            govern(candidate(Some("general")), &target, &topics, decision),
            decision,
        );
    }
}

#[test]
fn all_related_decisions_require_the_same_nonempty_project() {
    let topics = test_topics(&["llm-backend"]);
    let mut target = build_test_memory(Uuid::new_v4(), "旧结论", "正文");
    target.topic_id = Some(deterministic_memory_topic_id(
        "shrimp-memory-rs",
        "llm-backend",
    ));
    for project in [None, Some(""), Some("other-project")] {
        for decision in ["new_version", "parallel", "conflict"] {
            let mut candidate = candidate(Some("llm-backend"));
            candidate.project = project.map(str::to_owned);
            assert_downgrade(
                govern(candidate, &target, &topics, decision),
                target.id,
                decision,
                "project_mismatch",
            );
        }
    }
}

#[test]
fn merged_keys_ids_and_metadata_resolve_to_the_same_canonical_topic() {
    let mut topics = test_topics(&["old-backend", "intermediate", "llm-backend"]);
    let canonical = deterministic_memory_topic_id("shrimp-memory-rs", "llm-backend");
    let middle = deterministic_memory_topic_id("shrimp-memory-rs", "intermediate");
    let old = deterministic_memory_topic_id("shrimp-memory-rs", "old-backend");
    // Imported topics need not use deterministic UUIDs.
    let actual = Uuid::new_v4();
    let mut topic = topics.remove(&canonical).unwrap();
    topic.id = actual;
    topics.insert(actual, topic);
    for (from, to) in [(old, middle), (middle, actual)] {
        let topic = topics.get_mut(&from).unwrap();
        topic.status = "archived".into();
        topic.metadata = json!({"merged_into_topic_id":to});
    }
    for key in ["Old Backend", "intermediate", "LLM Backend"] {
        for target_topic in [Some(old), Some(middle), Some(actual), None] {
            for decision in ["new_version", "parallel", "conflict"] {
                let mut target = build_test_memory(Uuid::new_v4(), "旧结论", "正文");
                target.topic_id = target_topic;
                target.metadata = json!({"topic_key":"old-backend"});
                // Metadata, not this deliberately different legacy scope, wins.
                target.scope_key = "project/shrimp-memory-rs/unrelated/detail".into();
                assert_relation(
                    govern(candidate(Some(key)), &target, &topics, decision),
                    decision,
                );
                let card = prompt_builder::existing_prompt_memory_cards(&[target], &topics);
                assert_eq!(card[0]["topic_key"], "llm-backend");
            }
        }
    }
}

#[test]
fn legacy_metadata_precedes_scope_and_scope_still_works_without_metadata() {
    for topics in [HashMap::new(), test_topics(&["llm-backend"])] {
        for decision in ["new_version", "parallel", "conflict"] {
            let mut target = build_test_memory(Uuid::new_v4(), "旧结论", "正文");
            target.metadata = json!({"topic_key":"LLM Backend"});
            assert_relation(
                govern(candidate(Some("llm-backend")), &target, &topics, decision),
                decision,
            );
            target.scope_key = "project/shrimp-memory-rs/llm-backend/detail".into();
            for metadata in [
                json!({}),
                json!({"topic_key":""}),
                json!({"topic_key":null}),
            ] {
                target.metadata = metadata;
                assert_relation(
                    govern(candidate(Some("llm-backend")), &target, &topics, decision),
                    decision,
                );
            }
        }
    }
}

#[test]
fn broken_redirects_and_general_aliases_fail_closed() {
    for failure in ["cycle", "missing", "foreign", "archived", "general"] {
        let mut topics = test_topics(&["old-backend", "llm-backend", "general"]);
        let old = deterministic_memory_topic_id(
            "shrimp-memory-rs",
            if failure == "general" {
                "general"
            } else {
                "old-backend"
            },
        );
        let canonical = deterministic_memory_topic_id("shrimp-memory-rs", "llm-backend");
        let topic = topics.get_mut(&old).unwrap();
        topic.status = "archived".into();
        topic.metadata = match failure {
            "cycle" => json!({"merged_into_topic_id":old}),
            "missing" => json!({"merged_into_topic_id":Uuid::new_v4()}),
            "archived" => json!({}),
            _ => json!({"merged_into_topic_id":canonical}),
        };
        if failure == "foreign" {
            topics.get_mut(&canonical).unwrap().project = "other".into();
        }
        let mut target = build_test_memory(Uuid::new_v4(), "旧结论", "正文");
        target.topic_id = Some(canonical);
        for decision in ["new_version", "parallel", "conflict"] {
            let key = if failure == "general" {
                "纯中文"
            } else {
                "old-backend"
            };
            assert_downgrade(
                govern(candidate(Some(key)), &target, &topics, decision),
                target.id,
                decision,
                "topic_mismatch_or_unresolved",
            );
            if failure != "general" {
                target.topic_id = Some(old);
                assert_downgrade(
                    govern(candidate(Some("llm-backend")), &target, &topics, decision),
                    target.id,
                    decision,
                    "topic_mismatch_or_unresolved",
                );
                target.topic_id = Some(canonical);
            }
        }
    }
}

#[test]
fn stage_one_keeps_more_than_forty_topics_and_ranks_relevant_topics_before_the_budget() {
    for count in [150, 230] {
        let run = build_test_run(
            Uuid::new_v4(),
            "调整存储策略",
            None,
            Some("核对 SQLite WAL 配置"),
            json!({}),
        );
        let tag = build_test_tag(
            run.id,
            "topic",
            "database-journal",
            Some("日志模式"),
            None,
            json!({}),
        );
        let mut topics = (0..count)
            .map(|i| {
                let mut topic = test_topics(&[&format!("unrelated-{i}")])
                    .into_values()
                    .next()
                    .unwrap();
                topic.title = format!("无关条目 {i}");
                topic
            })
            .collect::<Vec<_>>();
        topics[count - 1].topic_key = "database-journal".into();
        topics[count - 1].title = "SQLite WAL".into();
        topics[count - 1].description = Some("日志模式".repeat(100));
        let mut archived = topics[count - 1].clone();
        archived.topic_key = "archived".into();
        archived.status = "archived".into();
        topics.push(archived);
        let mut foreign = topics[count - 1].clone();
        foreign.project = "other".into();
        foreign.topic_key = "foreign".into();
        topics.push(foreign);
        let prompt: serde_json::Value =
            serde_json::from_str(&build_pool_user_prompt(&[run], &[tag], &topics, 3, 8)).unwrap();
        let cards = prompt["existing_topics"].as_array().unwrap();
        assert_eq!(cards.len(), count.min(200));
        assert_eq!(cards[0]["topic_key"], "database-journal");
        assert!(cards
            .iter()
            .all(|c| c["topic_key"] != "foreign" && c["topic_key"] != "archived"));
        assert!(cards[0]["description"].as_str().unwrap().chars().count() <= 83);
        // Equally relevant topics preserve the input's recent-activity ordering.
        assert_eq!(cards[1]["topic_key"], "unrelated-0");
        assert_eq!(cards[2]["topic_key"], "unrelated-1");
    }
}
