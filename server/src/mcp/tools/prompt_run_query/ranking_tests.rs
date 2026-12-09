use super::*;
use chrono::Utc;

fn memory(title: &str, body: &str) -> PromptMemory {
    PromptMemory {
        id: Uuid::new_v4(),
        topic_id: None,
        revision_no: 1,
        scope_key: "postman-gpui/work".into(),
        project: Some("postman-gpui".into()),
        title: title.into(),
        prompt: body.into(),
        rationale: None,
        remark: None,
        status: "active".into(),
        invalid_at: None,
        superseded_by: None,
        metadata: json!({}),
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

fn ranked(query: &str, memories: &[PromptMemory]) -> Vec<SimilarPromptMemoryMatch> {
    let docs: Vec<_> = memories
        .iter()
        .map(|m| (m.id.to_string(), prompt_memory_hybrid_text(m, None)))
        .collect();
    let hybrid = hybrid_search_scores(query, &docs);
    let terms = search_terms(query);
    let phrases = search_phrases(query, &terms);
    let mut hits: Vec<_> = memories
        .iter()
        .filter_map(|m| {
            score_similar_prompt_memory(
                m,
                &HashMap::new(),
                &HashMap::new(),
                query,
                &terms,
                &phrases,
                &hybrid[&m.id.to_string()],
            )
        })
        .collect();
    hits.sort_by(|a, b| b.similarity_score.total_cmp(&a.similarity_score));
    hits
}

#[test]
fn natural_language_recall_distinguishes_dependency_upgrade_from_flow_compilation() {
    // Reduced from the live recall failure: "编译失败" referred to different compilers.
    let upgrade = memory("postman-gpui 工程推进：GPUI 升级修复、TDD MVP、CI 门禁与设计稿还原",
        "## 背景\n\n修复 GPUI 版本升级后的编译错误。\n在 Cargo.toml 固定 GPUI 依赖并加入 gpui_platform。\n固定 Rust 1.97.0；启动入口迁移到 gpui_platform::application()，更新菜单构造 API。\ncargo check 和 35 个测试通过。");
    let yaml = memory(
        "PR #187：YAML 必填字段缺失与步骤字段混用的校验修复",
        &format!(
            "## 背景\npostman-gpui 的 Flow 编译器应拒绝缺失的 items、until、request。\n{}",
            "编译失败，编译阶段报错，导致流程失败；修复编译错误。\n".repeat(40)
        ),
    );
    let query = "GPUI 升级导致编译失败时，依赖和启动入口是怎么处理的？";
    let hits = ranked(query, &[yaml.clone(), upgrade.clone()]);
    assert_eq!(hits[0].prompt_memory.id, upgrade.id, "{hits:?}");
    for term in ["升级", "依赖", "启动入口"] {
        assert!(hits[0].matched_terms.iter().any(|t| t == term), "{hits:?}");
    }
    // The opposite question must still select YAML; no project/card-specific boost.
    let hits = ranked(
        "Flow 编译时缺少 items 和 until 怎么校验？",
        &[upgrade, yaml.clone()],
    );
    assert_eq!(hits[0].prompt_memory.id, yaml.id, "{hits:?}");
}

#[test]
fn memory_recall_matches_chinese_facts_after_markdown_headings() {
    let target = memory(
        "教材详情",
        "# 背景\n\n## 基本功矩阵\n只统计启用的授新内容，实时计算且不落库。",
    );
    let terms = search_terms("授新内容 实时计算");
    let hit = score_similar_prompt_memory(
        &target,
        &HashMap::new(),
        &HashMap::new(),
        "授新内容 实时计算",
        &terms,
        &search_phrases("授新内容 实时计算", &terms),
        &HybridSearchScores::default(),
    )
    .expect("full body is searched without hybrid fallback");
    assert!(hit.matched_terms.contains(&"授新内容".into()));
    assert!(hit.matched_terms.contains(&"实时计算".into()));
}

#[test]
fn card_content_outweighs_stale_scope_and_remarks() {
    let target = memory(
        "数据库读取超时优化",
        "## 实现\n精简 metadata 读取；数据库超时统一 120 秒。",
    );
    let mut noise = memory("图标颜色", "修改侧栏图标。");
    noise.scope_key = "数据库读取超时优化".into();
    noise.rationale = Some("精简 metadata 读取；数据库超时统一 120 秒。".repeat(30));
    let hits = ranked("数据库读取超时优化", &[noise, target.clone()]);
    assert_eq!(hits[0].prompt_memory.id, target.id, "{hits:?}");
}

#[test]
fn mixed_query_keeps_code_identifiers_and_chinese_subjects() {
    let terms = search_terms("GPUI 升级导致编译失败时，依赖和启动入口是怎么处理的？");
    for term in ["gpui", "升级", "依赖", "启动入口"] {
        assert!(terms.contains(&term.to_owned()), "{terms:?}");
    }
    let terms =
        search_terms("DB_OPERATION_TIMEOUT 数据库超时和 gpui_platform::application() 怎么调整？");
    for term in [
        "db_operation_timeout",
        "数据库超时",
        "gpui_platform::application",
    ] {
        assert!(terms.contains(&term.to_owned()), "{terms:?}");
    }
}

#[test]
fn lexical_score_magnitude_does_not_overwhelm_rank_fusion() {
    let query = "升级 依赖";
    let terms = search_terms(query);
    let m = memory("升级", "依赖调整");
    let score = |bm25_score| {
        score_similar_prompt_memory(
            &m,
            &HashMap::new(),
            &HashMap::new(),
            query,
            &terms,
            &search_phrases(query, &terms),
            &HybridSearchScores {
                bm25_score,
                bm25_rank: Some(1),
                vector_rank: Some(2),
                vector_score: 0.2,
                rrf_score: 1.0 / 61.0 + 1.0 / 62.0,
                ..Default::default()
            },
        )
        .unwrap()
        .similarity_score
    };
    assert_eq!(score(1.0), score(1000.0));
}

#[test]
fn equal_hybrid_relevance_does_not_depend_on_candidate_order() {
    let docs: Vec<_> = (0..80)
        .map(|n| (n.to_string(), "quartzsocket latency".into()))
        .collect();
    let scores = hybrid_search_scores("quartzsocket latency", &docs);
    let first = scores["0"].rrf_score;
    assert!(scores.values().all(|s| s.rrf_score == first));
}

#[test]
fn hybrid_only_matches_do_not_claim_unmatched_query_words() {
    let m = memory("无关标题", "编译错误排障");
    let query = "编译失败问题";
    let docs = vec![(m.id.to_string(), prompt_memory_hybrid_text(&m, None))];
    let scores = hybrid_search_scores(query, &docs);
    let terms = search_terms(query);
    let hit = score_similar_prompt_memory(
        &m,
        &HashMap::new(),
        &HashMap::new(),
        query,
        &terms,
        &search_phrases(query, &terms),
        &scores[&m.id.to_string()],
    )
    .unwrap();
    assert!(hit.matched_terms.contains(&"编译".into()));
    assert!(!hit.matched_terms.contains(&query.into()));
}

#[test]
fn chinese_compound_matches_are_partial_and_report_only_original_spans() {
    let (coverage, spans) = memory_term_match("数据库超时", "数据库读取超时");
    assert!(coverage > 0.0 && coverage < 1.0);
    assert_eq!(spans, ["数据库", "超时"]);
    assert_eq!(memory_term_match("数据库超时", "数据库超时").0, 1.0);
    assert_eq!(memory_term_match("gpui_platform", "gpui toolkit").0, 0.0);
}

#[test]
fn chinese_business_question_prefers_detail_implementation_over_schedule() {
    let details = memory("教学材料工作台详情接口拆分、字段核对与实现重构",
        "## 背景\n教学材料工作台新增课堂启动、内容铺排和基本功矩阵三个详情接口。基本功矩阵只统计启用的授新内容，实时反算不落库。");
    let schedule = memory(
        "教材管理接口拆分与工时排期评估",
        "课堂启动、内容铺排和基本功矩阵待排期。教材管理接口按小时估算工作量。",
    );
    let hits = ranked(
        "教学材料工作台的课堂启动、内容铺排和基本功矩阵详情接口是怎么实现的？",
        &[schedule, details.clone()],
    );
    assert_eq!(hits[0].prompt_memory.id, details.id, "{hits:?}");
    for term in [
        "教学材料工作台",
        "课堂启动",
        "内容铺排",
        "基本功矩阵",
        "详情接口",
    ] {
        assert!(hits[0].matched_terms.iter().any(|t| t == term), "{hits:?}");
    }
}

#[test]
fn deployment_question_prefers_direct_status_to_incidental_field_documentation() {
    let docs=memory("prompt_memories.prompt 字段的来源、生成方式与语义",
        "prompt 是归纳正文，title 是标题。\n\n环境推断举例：数据库超时可能是 120 秒，metadata 可能被精简。\n\n部署需要核对原文，不能从字段说明推断状态。");
    let deployment = memory(
        "数据库读取优化的推送与部署状态",
        "数据库读取超时统一到 120 秒，metadata 仅取摘要；用户已确认改动推送并部署。",
    );
    let hits = ranked(
        "数据库超时 120 秒 metadata 已推送 部署",
        &[docs, deployment.clone()],
    );
    assert_eq!(hits[0].prompt_memory.id, deployment.id, "{hits:?}");
    assert!(hits[0].match_reasons.iter().any(|r| r.contains("问题所问")));
    let definitions = memory(
        "prompt 字段的来源、生成方式与语义",
        "prompt 字段由模型归纳生成，保存记忆正文。",
    );
    let hits = ranked(
        "prompt 字段的来源、生成方式与语义",
        &[deployment, definitions.clone()],
    );
    assert_eq!(hits[0].prompt_memory.id, definitions.id, "{hits:?}");
}

#[test]
fn complex_query_demotes_one_shared_word_without_using_recency_as_an_answer() {
    let unrelated = memory("GPUI 最近活动", "GPUI 界面配色整理完成。");
    let target = memory(
        "GPUI 依赖升级与启动入口",
        "升级 gpui_platform 依赖后迁移启动入口，修复编译失败。",
    );
    let hits = ranked(
        "GPUI 升级导致编译失败时，依赖和启动入口是怎么处理的？",
        &[unrelated.clone(), target.clone()],
    );
    assert_eq!(hits[0].prompt_memory.id, target.id);
    let weak = hits
        .iter()
        .find(|h| h.prompt_memory.id == unrelated.id)
        .unwrap();
    assert!(
        weak.similarity_score < hits[0].similarity_score * 0.2,
        "{hits:?}"
    );
}

#[test]
fn direct_negative_status_remains_relevant_and_is_not_rewritten_as_completed() {
    let pending = memory(
        "数据库超时调整的部署状态",
        "数据库超时调整到 120 秒，metadata 已精简；尚未部署。",
    );
    let docs = memory("字段说明", "数据库超时 120 秒 metadata 部署仅作为示例。");
    let hits = ranked(
        "数据库超时 120 秒 metadata 部署了吗",
        &[docs, pending.clone()],
    );
    assert_eq!(hits[0].prompt_memory.id, pending.id, "{hits:?}");
    assert_eq!(hits[0].prompt_memory.prompt, pending.prompt);
}
