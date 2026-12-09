use super::governance::{app, fixture, uid, PROJECT};
use super::*;

// Both projects use the same topic key and series ID, as can happen with an import.
fn global_fixture() -> Arc<RecordingTimelineStore> {
    let store = fixture();
    let mut state = store.state.lock().unwrap();
    let other = state
        .saved_prompt_memories
        .iter_mut()
        .find(|m| m.id == uid(5))
        .unwrap();
    other.prompt = "quartzsocket".into();
    other.revision_no = 7;
    state.saved_prompt_runs[0].request_text = "quartzsocket latency".into();
    let mut run = state.saved_prompt_runs[0].clone();
    run.id = uid(30);
    run.project = Some("other".into());
    run.prompt_memory_id = Some(uid(5));
    state.saved_prompt_runs.push(run);
    let mut source = state.prompt_memory_sources[0].clone();
    source.id = uid(31);
    source.prompt_run_id = uid(30);
    source.prompt_memory_id = uid(5);
    source.project = Some("other".into());
    state.prompt_memory_sources.push(source);
    // A legacy memory can have neither a project nor a catalog topic/series.
    let mut legacy = sample_prompt_memory(uid(40), "old/notes", "quartzsocket", "个人记录");
    legacy.project = None;
    legacy.metadata = json!({"topic_key": "Transport"});
    state.saved_prompt_memories.push(legacy);
    drop(state);
    store
}

async fn call(
    store: &Arc<RecordingTimelineStore>,
    tool: &str,
    args: serde_json::Value,
) -> serde_json::Value {
    let result = crate::mcp::McpToolRegistry::new()
        .call(app(store, None), tool, Some(args))
        .await;
    assert_ne!(result.is_error, Some(true), "{:?}", result.content);
    result.structured_content.unwrap()
}

#[tokio::test]
async fn natural_language_recall_prioritizes_full_card_content_over_compiler_word_overlap() {
    let store = fixture();
    {
        let mut s = store.state.lock().unwrap();
        let mut target = sample_prompt_memory(uid(100), "gpui/dependencies", "GPUI 升级修复",
            "## 背景\n\n依赖版本升级后编译失败；固定 GPUI 版本并引入 gpui_platform。\n启动入口改为 gpui_platform::application()，适配新版菜单 API。");
        target.updated_at = Utc::now() - ChronoDuration::days(100);
        let mut noise = sample_prompt_memory(
            uid(101),
            "gpui/yaml",
            "YAML 校验修复",
            &"GPUI 项目的 Flow 编译器：编译失败时报告 items/until 字段缺失。\n".repeat(40),
        );
        noise.updated_at = Utc::now();
        s.saved_prompt_memories.extend([target, noise]);
        s.saved_prompt_runs[0].request_text =
            "# 修复记录\n\nGPUI 升级后编译失败，依赖和启动入口怎么调整？".into();
    }
    let result = call(
        &store,
        "memory_find_similar_work",
        json!({
            "project": PROJECT, "query": "GPUI 升级导致编译失败时，依赖和启动入口是怎么处理的？",
            "result_limit": 1,
        }),
    )
    .await;
    assert_eq!(
        result["similar_prompt_memories"][0]["prompt_memory"]["id"],
        json!(uid(100)),
        "{result}"
    );
    assert_eq!(
        result["matched_topics"][0]["memories"][0]["id"],
        json!(uid(100))
    );
    assert_eq!(
        result["recall_context"]["backgrounds"][0]["memory_id"],
        json!(uid(100))
    );
    assert!(result["similar_runs"][0]["matched_terms"]
        .as_array()
        .unwrap()
        .contains(&json!("启动入口")));
}

#[tokio::test]
async fn topic_groups_keep_the_best_memory_first_and_drop_unrelated_tail_cards() {
    let store = fixture();
    {
        let mut s = store.state.lock().unwrap();
        for m in &mut s.saved_prompt_memories {
            if m.id == uid(1) {
                m.updated_at = Utc::now() - ChronoDuration::days(300);
            } else if m.id == uid(3) {
                m.prompt = "quartzsocket".into();
                m.updated_at = Utc::now();
            } else if m.id == uid(4) {
                m.status = "active".into();
                m.invalid_at = None;
                m.prompt = "bananas orchard harvest".into();
                m.updated_at = Utc::now();
            }
        }
    }
    let result = call(
        &store,
        "memory_find_similar_work",
        json!({"project":PROJECT,"query":"quartzsocket latency","result_limit":10}),
    )
    .await;
    let topics = result["matched_topics"].as_array().unwrap();
    assert_eq!(topics[0]["topic_key"], "transport");
    assert_eq!(topics[0]["memories"][0]["id"], json!(uid(1)));
    assert_eq!(
        result["similar_prompt_memories"][0]["prompt_memory"]["id"],
        json!(uid(1))
    );
    assert!(!result["similar_prompt_memories"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["prompt_memory"]["id"] == json!(uid(4))));
    assert_eq!(topics[1]["topic_key"], "client");
}

#[tokio::test]
async fn history_budget_keeps_exact_topic_matches_ahead_of_newer_partial_matches() {
    use crate::storage::{query::RecallMemoryQuery, TimelineReadStoreExt};

    let store = fixture();
    {
        let mut s = store.state.lock().unwrap();
        let topic = s
            .memory_topics
            .iter_mut()
            .find(|t| t.id == deterministic_memory_topic_id(PROJECT, "transport"))
            .unwrap();
        topic.title = "aurora relay".into();
        let old_topic = topic.id;
        let mut foreign = sample_prompt_memory(uid(60), "cache", "Buffer size", "flush");
        foreign.topic_id = Some(old_topic);
        foreign.project = Some("other".into());
        s.saved_prompt_memories.push(foreign);
        for n in 0..125 {
            let title = if n == 124 { "standalone" } else { "aurora" };
            let mut m = sample_prompt_memory(uid(100 + n), "cache", title, "flush");
            m.created_at = Utc::now() + ChronoDuration::days(1) + ChronoDuration::seconds(n as i64);
            s.saved_prompt_memories.push(m);
        }
    }
    let rows = store
        .as_ref()
        .fetch(RecallMemoryQuery {
            memory_id: None,
            project: None,
            search_terms: vec!["aurora relay".into(), "aurora".into(), "relay".into()],
            limit: 20,
            context_order: false,
        })
        .await
        .unwrap();
    let ids: HashSet<_> = rows.iter().map(|m| m.id).collect();
    assert_eq!(rows.len(), 101); // 100 history hits and one recent nonmatch.
    assert_eq!(ids.len(), rows.len());
    assert!(ids.contains(&uid(1)) && ids.contains(&uid(2)) && ids.contains(&uid(224)));
    assert!(!ids.contains(&uid(60)));
    let response = call(
        &store,
        "memory_find_similar_work",
        json!({"query":"aurora relay"}),
    )
    .await;
    let latest = &response["similar_prompt_memories"][0];
    assert_eq!(latest["prompt_memory"]["id"], json!(uid(2)));
    assert!(latest["hybrid_scores"]["bm25_score"].as_f64().unwrap() > 0.0);
}

#[tokio::test]
async fn similarity_search_honors_scope_and_ranks_each_projects_active_versions() {
    let store = global_fixture();
    let tool = "memory_find_similar_work";
    for args in [
        json!({"query":"quartzsocket latency"}),
        json!({"query":"quartzsocket latency", "project":""}),
        json!({"query":"quartzsocket latency", "project":" \t "}),
        json!({"query":"quartzsocket latency", "project":null}),
    ] {
        let result = call(&store, tool, args).await;
        assert_eq!(result["project"], json!(null));
        let hits = result["similar_prompt_memories"].as_array().unwrap();
        let pos = |n| {
            hits.iter()
                .position(|h| h["prompt_memory"]["id"] == json!(uid(n)))
                .unwrap()
        };
        assert_eq!(hits.len(), 4); // The unrelated, highly verified memory is excluded.
        assert!(pos(1) < pos(2)); // Full literal relevance outranks a weaker partial match.
        assert!(!hits[pos(2)]["match_reasons"].to_string().contains("版本"));
        assert!(!hits[pos(2)]["match_reasons"]
            .to_string()
            .contains("线上验证"));
        assert!(!hits[pos(5)]["match_reasons"].to_string().contains("版本"));
        for (n, owner, sources) in [
            (1, json!(PROJECT), json!([uid(10)])),
            (2, json!(PROJECT), json!([uid(10)])),
            (5, json!("other"), json!([uid(30)])),
            (40, json!(null), json!([])),
        ] {
            let memory = &hits[pos(n)]["prompt_memory"];
            assert_eq!(memory.get("project"), Some(&owner));
            assert_eq!(memory["source_run_ids"], sources);
        }
        let runs = result["similar_runs"].as_array().unwrap();
        assert_eq!(runs.len(), 2);
        for (n, owner) in [(10, PROJECT), (30, "other")] {
            assert!(runs
                .iter()
                .any(|r| r["prompt_run"]["id"] == json!(uid(n))
                    && r["prompt_run"]["project"] == owner));
        }
        let topics = result["matched_topics"].as_array().unwrap();
        assert_eq!(
            topics
                .iter()
                .filter(|t| t["topic_key"] == "transport")
                .count(),
            2
        );
    }
    for (owner, count) in [(PROJECT, 2), ("other", 1)] {
        let scoped = call(
            &store,
            tool,
            json!({"project":format!(" {owner} "), "query":"quartzsocket latency"}),
        )
        .await;
        assert_eq!(scoped["project"], owner);
        let memories = scoped["similar_prompt_memories"].as_array().unwrap();
        assert_eq!(memories.len(), count);
        assert!(memories
            .iter()
            .all(|m| m["prompt_memory"]["project"] == owner));
        let runs = scoped["similar_runs"].as_array().unwrap();
        assert!(!runs.is_empty() && runs.iter().all(|r| r["prompt_run"]["project"] == owner));
        assert!(scoped["matched_topics"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["project"] == owner));
    }
}

#[tokio::test]
async fn topic_drilldown_resolves_keys_ids_legacy_roots_and_sources_across_projects() {
    let store = global_fixture();
    let tool = "memory_get_topic_knowledge";
    let by_key = call(&store, tool, json!({"topic_key":"Transport"})).await;
    assert_eq!(by_key["topic_count"], 3);
    assert_eq!(by_key["project"], json!(null));
    for topic in by_key["topics"].as_array().unwrap() {
        assert_eq!(
            topic["topic_key"],
            if topic["project"].is_null() {
                "unclassified"
            } else {
                "transport"
            }
        );
        let versions = topic["memories"].as_array().unwrap();
        assert!(versions
            .iter()
            .all(|m| m.get("project") == topic.get("project")));
        if topic["project"] == PROJECT {
            assert_eq!(topic["topic_title"], "传输层");
            assert_eq!(versions[0]["id"], json!(uid(2)));
        }
    }
    let runs = by_key["source_runs"].as_array().unwrap();
    assert_eq!(runs.len(), 2);
    assert!(runs
        .iter()
        .any(|r| r["id"] == json!(uid(30)) && r["project"] == "other"));

    let other_id = deterministic_memory_topic_id("other", "transport");
    let by_id = call(&store, tool, json!({"topic_id":other_id})).await;
    assert_eq!(by_id["topics"][0]["project"], "other");
    assert_eq!(by_id["topics"][0]["topic_id"], json!(other_id));
    assert_eq!(by_id["knowledge_count"], 1);
    assert_eq!(by_id["source_runs"][0]["id"], json!(uid(30)));
    let wrong_project = call(&store, tool, json!({"project":PROJECT,"topic_id":other_id})).await;
    assert_eq!(wrong_project["topic_count"], 0);
    assert_eq!(wrong_project["source_runs"], json!([]));

    let history = call(
        &store,
        tool,
        json!({"project":PROJECT,"topic_key":"client","include_inactive":true}),
    )
    .await;
    assert!(history["topics"][0]["memories"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["id"] == json!(uid(4))));
}

#[tokio::test]
async fn global_lookup_keeps_targeted_metadata_and_does_not_expand_another_projects_series() {
    let store = global_fixture();
    {
        let mut state = store.state.lock().unwrap();
        state
            .saved_prompt_memories
            .iter_mut()
            .find(|m| m.id == uid(2))
            .unwrap()
            .created_at = Utc::now() - ChronoDuration::days(30);
        let mut tag = state.saved_tags[0].clone();
        tag.id = uid(50);
        tag.project = Some("other".into());
        tag.prompt_run_id = uid(30);
        tag.tag_value = "wiretracing".into();
        tag.label = Some("wiretracing".into());
        state.saved_tags.push(tag);
        let mut noisy_tag = state.saved_tags[0].clone();
        let mut noisy_source = state.prompt_memory_sources[0].clone();
        let tomorrow = Utc::now() + ChronoDuration::days(1);
        for n in 0..1001 {
            noisy_source.id = uid(10000 + n);
            noisy_source.prompt_memory_id = uid(20000 + n);
            noisy_source.created_at = tomorrow;
            state.prompt_memory_sources.push(noisy_source.clone());
            if n < 201 {
                noisy_tag.id = uid(30000 + n);
                noisy_tag.prompt_run_id = uid(40000 + n);
                noisy_tag.created_at = tomorrow;
                state.saved_tags.push(noisy_tag.clone());
            }
        }
    }
    let tool = "memory_find_similar_work";
    let exact = call(
        &store,
        tool,
        json!({"query":"quartzsocket","prompt_memory_id":uid(2),"limit":1}),
    )
    .await;
    assert_eq!(
        exact["similar_prompt_memories"][0]["prompt_memory"]["id"],
        json!(uid(2))
    );
    assert_eq!(
        exact["similar_prompt_memories"][0]["prompt_memory"]["source_run_ids"],
        json!([uid(10)])
    );
    let tags = call(&store, tool, json!({"query":"wiretracing"})).await;
    assert_eq!(tags["similar_runs"].as_array().unwrap().len(), 1);
    assert_eq!(tags["similar_runs"][0]["prompt_run"]["project"], "other");
    assert!(tags["similar_runs"][0]["matched_tags"]
        .to_string()
        .contains("wiretracing"));
    let one_project = call(&store, tool, json!({"query":"latency"})).await;
    let groups = one_project["matched_topics"].as_array().unwrap();
    assert!(!groups.is_empty() && groups.iter().all(|t| t["project"] == PROJECT));
}
