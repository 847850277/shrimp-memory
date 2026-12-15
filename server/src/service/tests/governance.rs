use super::*;
use crate::domain::{
    governance::{
        curated_topic_fields, missing, unassigned_topics, CurateMemory, MergeTopics,
        TopicMergeResult, UnassignedMemory,
    },
    project_tree::{ProjectStats, ProjectTree, SourceRun},
};
use crate::storage::{TimelineReadQuery, TimelineReadResult, TimelineReadStore};
use std::collections::{BTreeMap, HashMap};

impl StoreState {
    fn memory_keyword_priority(&self, memory: &PromptMemory, terms: &[String]) -> Option<usize> {
        let topic = self.memory_topics.iter().find(|t| {
            Some(t.id) == memory.topic_id
                && Some(&t.project) == memory.project.as_ref()
                && t.status == "active"
        });
        let fields: Vec<_> = [
            Some(memory.title.as_str()),
            Some(memory.prompt.as_str()),
            Some(memory.scope_key.as_str()),
            memory.rationale.as_deref(),
            memory.remark.as_deref(),
            topic.map(|t| t.title.as_str()),
            topic.map(|t| t.topic_key.as_str()),
        ]
        .into_iter()
        .flatten()
        .map(str::to_lowercase)
        .collect();
        terms.iter().position(|term| {
            let literal = term.to_lowercase();
            fields.iter().any(|field| field.contains(&literal))
        })
    }

    fn activate_topic(
        &mut self,
        project: &str,
        key: &str,
        title: Option<&str>,
        desc: Option<&str>,
    ) -> Uuid {
        let id = deterministic_memory_topic_id(project, key);
        let fields = curated_topic_fields(title, desc);
        if let Some(t) = self.memory_topics.iter_mut().find(|t| t.id == id) {
            t.status = "active".into();
            if let Some(v) = title {
                t.title = v.into();
            }
            if let Some(v) = desc {
                t.description = Some(v.into());
            }
            if let Some(obj) = t
                .metadata
                .as_object_mut()
                .filter(|o| o.contains_key("merged_into_topic_id"))
            {
                obj.remove("merged_into_topic_id");
                obj.remove("reason");
            }
            t.metadata.as_object_mut().unwrap().extend(fields);
        } else {
            self.memory_topics.push(MemoryTopic {
                id,
                project: project.into(),
                topic_key: key.into(),
                title: title.unwrap_or(key).into(),
                description: desc.map(String::from),
                status: "active".into(),
                metadata: serde_json::Value::Object(fields),
                created_at: Utc::now(),
            });
        }
        id
    }

    pub(super) fn curate(&mut self, id: Uuid, patch: &CurateMemory) -> Result<PromptMemory> {
        let i = self
            .saved_prompt_memories
            .iter()
            .position(|m| m.id == id)
            .ok_or_else(|| missing("记忆", id))?;
        let mut m = self.saved_prompt_memories[i].clone();
        patch.check_replacement(
            &m,
            self.saved_prompt_memories
                .iter()
                .find(|r| Some(r.id) == patch.superseded_by),
        )?;
        let topic = match &patch.topic_key {
            Some(key) => Some(self.activate_topic(
                patch.project_for_move(&m)?,
                key,
                patch.topic_title.as_deref(),
                None,
            )),
            None => None,
        };
        patch.apply(&mut m, topic, Utc::now());
        self.saved_prompt_memories[i] = m.clone();
        Ok(m)
    }

    pub(super) fn merge(&mut self, request: &MergeTopics) -> Result<TopicMergeResult> {
        let target = deterministic_memory_topic_id(&request.project, &request.target_topic_key);
        let topics = self
            .memory_topics
            .iter()
            .filter(|t| t.project == request.project)
            .map(|t| (t.id, t.topic_key.as_str()));
        let inferred = unassigned_topics(
            &request.project,
            self.saved_prompt_memories
                .iter()
                .filter(|m| m.topic_id.is_none() && m.project.as_ref() == Some(&request.project))
                .map(|m| UnassignedMemory {
                    id: m.id,
                    scope_key: m.scope_key.clone(),
                    metadata_key: m.metadata["topic_key"].as_str().map(str::to_owned),
                    metadata_title: m.metadata["topic_title"].as_str().map(str::to_owned),
                }),
        );
        let catalog = inferred
            .iter()
            .map(|(id, t)| (*id, t.key.as_str()))
            .chain(topics);
        let source_ids = request.source_ids(catalog, target)?;
        let mut legacy_members = HashSet::new();
        for id in &source_ids {
            if let Some(legacy) = inferred.get(id) {
                if !self.memory_topics.iter().any(|t| t.id == *id) {
                    self.activate_topic(
                        &request.project,
                        &legacy.key,
                        legacy.title.as_deref(),
                        None,
                    );
                }
                legacy_members.extend(legacy.memories.iter().copied());
            }
        }
        self.activate_topic(
            &request.project,
            &request.target_topic_key,
            request.target_topic_title.as_deref(),
            request.target_description.as_deref(),
        );
        let mut moved = 0;
        for m in &mut self.saved_prompt_memories {
            if m.project.as_ref() == Some(&request.project)
                && (m.topic_id.is_some_and(|id| source_ids.contains(&id))
                    || legacy_members.contains(&m.id))
            {
                m.topic_id = Some(target);
                moved += 1;
            }
        }
        for t in &mut self.memory_topics {
            if source_ids.contains(&t.id) {
                t.status = "archived".into();
                t.metadata["merged_into_topic_id"] = json!(target);
                t.metadata["reason"] = json!(request.reason);
            }
        }
        Ok(TopicMergeResult {
            target_topic_id: target,
            source_topic_ids: source_ids,
            moved_memories: moved,
        })
    }

    fn tree(&self, project: &str, history: bool, q: &str) -> ProjectTree {
        let topics = self
            .memory_topics
            .iter()
            .filter(|t| t.project == project)
            .cloned()
            .collect();
        let memories: Vec<_> = self
            .saved_prompt_memories
            .iter()
            .filter(|m| {
                m.project.as_deref() == Some(project)
                    && (history || (m.status == "active" && m.invalid_at.is_none()))
            })
            .cloned()
            .collect();
        let mut sources = HashMap::new();
        for m in &memories {
            let evidence: Vec<_> = self
                .saved_prompt_runs
                .iter()
                .filter(|r| {
                    r.prompt_memory_id == Some(m.id)
                        || self
                            .prompt_memory_sources
                            .iter()
                            .any(|s| s.prompt_memory_id == m.id && s.prompt_run_id == r.id)
                })
                .map(|r| SourceRun {
                    id: r.id,
                    source: r.source.clone(),
                    summary: r
                        .response_summary
                        .clone()
                        .unwrap_or_else(|| r.request_text.chars().take(240).collect()),
                    outcome: r.outcome.clone(),
                    created_at: r.created_at,
                })
                .collect();
            sources.insert(m.id, evidence);
        }
        ProjectTree::build(project, topics, memories, sources, history, q)
    }

    fn project_stats(&self) -> Vec<ProjectStats> {
        let mut stats = BTreeMap::<String, ProjectStats>::new();
        for t in &self.memory_topics {
            stats.entry(t.project.clone()).or_default().topic_count +=
                u64::from(t.status == "active");
        }
        for m in &self.saved_prompt_memories {
            if let Some(project) = &m.project {
                stats
                    .entry(project.clone())
                    .or_default()
                    .active_memory_count +=
                    u64::from(m.status == "active" && m.invalid_at.is_none());
            }
        }
        for r in &self.saved_prompt_runs {
            if let Some(project) = &r.project {
                let row = stats.entry(project.clone()).or_default();
                row.total_runs += 1;
                row.pending_runs += u64::from(r.memory_extracted_at.is_none());
            }
        }
        stats
            .into_iter()
            .filter(|(p, _)| !p.is_empty())
            .map(|(project, row)| ProjectStats { project, ..row })
            .collect()
    }
}

#[async_trait::async_trait]
impl TimelineReadStore for RecordingTimelineStore {
    async fn query(&self, query: TimelineReadQuery) -> Result<TimelineReadResult> {
        let s = self.state.lock().unwrap();
        Ok(match query {
            TimelineReadQuery::DatabaseProbe => TimelineReadResult::DatabaseReady,
            TimelineReadQuery::RecallMemories(q) => {
                let active: Vec<_> = s
                    .saved_prompt_memories
                    .iter()
                    .filter(|m| {
                        q.project
                            .as_ref()
                            .is_none_or(|p| m.project.as_ref() == Some(p))
                            && m.status == "active"
                            && m.invalid_at.is_none()
                    })
                    .collect();
                let mut rows: Vec<_> = active
                    .into_iter()
                    .filter(|m| {
                        q.memory_id
                            .as_ref()
                            .is_none_or(|id| *id == m.id.to_string())
                    })
                    .collect();
                rows.sort_by_key(|m| std::cmp::Reverse((m.updated_at, m.id)));
                if q.context_order || q.memory_id.is_some() || q.search_terms.is_empty() {
                    rows.truncate(q.limit as usize);
                } else {
                    let mut hits: Vec<_> = rows
                        .iter()
                        .filter_map(|m| {
                            s.memory_keyword_priority(m, &q.search_terms)
                                .map(|priority| (priority, m.id))
                        })
                        .collect();
                    // Stable ordering preserves recency within each keyword priority.
                    hits.sort_by_key(|(priority, _)| *priority);
                    let ids: HashSet<_> = hits
                        .into_iter()
                        .take(q.keyword_limit() as usize)
                        .map(|(_, id)| id)
                        .chain(rows.iter().take(q.limit as usize).map(|m| m.id))
                        .collect();
                    rows.retain(|m| ids.contains(&m.id));
                }
                TimelineReadResult::RecallMemories(rows.into_iter().cloned().collect())
            }
            TimelineReadQuery::ProjectStats => TimelineReadResult::ProjectStats(s.project_stats()),
            TimelineReadQuery::ProjectTree {
                project,
                include_inactive,
                q,
            } => TimelineReadResult::ProjectTree(s.tree(&project, include_inactive, &q)),
            TimelineReadQuery::MemoryTopics(q) => {
                let mut topics: Vec<_> = s
                    .memory_topics
                    .iter()
                    .filter(|t| {
                        q.project.as_ref().is_none_or(|p| p == &t.project)
                            && q.id.as_ref().is_none_or(|id| *id == t.id.to_string())
                            && (q.ids.is_empty() || q.ids.contains(&t.id.to_string()))
                            && q.topic_key.as_ref().is_none_or(|key| key == &t.topic_key)
                            && q.status.as_ref().is_none_or(|v| v == &t.status)
                    })
                    .collect();
                topics.sort_by_key(|t| std::cmp::Reverse((t.created_at, t.id)));
                TimelineReadResult::MemoryTopics(
                    topics.into_iter().take(q.limit as usize).cloned().collect(),
                )
            }
            TimelineReadQuery::PromptMemories(q) | TimelineReadQuery::RecallTopicMemories(q) => {
                let mut memories: Vec<_> = s
                    .saved_prompt_memories
                    .iter()
                    .filter(|m| {
                        q.project
                            .as_ref()
                            .is_none_or(|p| Some(p) == m.project.as_ref())
                            && q.id.as_ref().is_none_or(|id| *id == m.id.to_string())
                            && q.scope_key.as_ref().is_none_or(|key| key == &m.scope_key)
                            && q.status.as_ref().is_none_or(|status| status == &m.status)
                            && q.topic_id
                                .as_ref()
                                .is_none_or(|id| m.topic_id.is_some_and(|t| *id == t.to_string()))
                            && (q.include_inactive
                                || (m.status == "active" && m.invalid_at.is_none()))
                            && q.topic_key.as_ref().is_none_or(|key| {
                                let topic = s.memory_topics.iter().find(|t| {
                                    Some(t.id) == m.topic_id
                                        && Some(&t.project) == m.project.as_ref()
                                        && t.status == "active"
                                });
                                topic.map_or_else(
                                    || {
                                        crate::domain::fallback_topic_key(
                                            m.metadata["topic_key"].as_str(),
                                            &m.scope_key,
                                        ) == *key
                                    },
                                    |t| &t.topic_key == key,
                                )
                            })
                    })
                    .collect();
                memories.sort_by_key(|m| std::cmp::Reverse((m.updated_at, m.id)));
                TimelineReadResult::PromptMemories(
                    memories
                        .into_iter()
                        .take(q.limit as usize)
                        .cloned()
                        .collect(),
                )
            }
            query @ (TimelineReadQuery::PromptRuns(_)
            | TimelineReadQuery::RecallRuns(_)
            | TimelineReadQuery::RecallRunContext(_)
            | TimelineReadQuery::RecallRunSearch(_)) => {
                let (q, context, search) = match query {
                    TimelineReadQuery::PromptRuns(q) | TimelineReadQuery::RecallRuns(q) => {
                        (q, None, None)
                    }
                    TimelineReadQuery::RecallRunContext(c) => (c.runs.clone(), Some(c), None),
                    TimelineReadQuery::RecallRunSearch(c) => (c.runs, None, Some(c.search_terms)),
                    _ => unreachable!(),
                };
                let mut runs: Vec<_> = s
                    .saved_prompt_runs
                    .iter()
                    .filter(|r| {
                        let context_matches = context.as_ref().is_none_or(|c| {
                            c.after_created_at.as_ref().is_none_or(|at| {
                                crate::storage::model::format_mysql_datetime(r.created_at) > *at
                            }) && (c.search_terms.is_empty()
                                || c.search_terms.iter().any(|term| {
                                    format!(
                                        "{}\n{}\n{}",
                                        r.request_text,
                                        r.response_text.as_deref().unwrap_or(""),
                                        r.response_summary.as_deref().unwrap_or("")
                                    )
                                    .to_lowercase()
                                    .contains(&term.to_lowercase())
                                }))
                        });
                        context_matches
                            && search.as_ref().is_none_or(|terms| {
                                terms.is_empty()
                                    || terms.iter().any(|term| {
                                        format!(
                                            "{}\n{}",
                                            r.request_text,
                                            r.response_summary.as_deref().unwrap_or("")
                                        )
                                        .to_lowercase()
                                        .contains(&term.to_lowercase())
                                    })
                            })
                            && q.project
                                .as_ref()
                                .is_none_or(|p| Some(p) == r.project.as_ref())
                            && q.id.as_ref().is_none_or(|id| *id == r.id.to_string())
                            && (q.ids.is_empty() || q.ids.contains(&r.id.to_string()))
                            && q.session_id
                                .as_ref()
                                .is_none_or(|session| r.session_id.as_ref() == Some(session))
                            && q.source.as_ref().is_none_or(|source| source == &r.source)
                            && q.outcome
                                .as_ref()
                                .is_none_or(|outcome| r.outcome.as_ref() == Some(outcome))
                            && q.prompt_memory_id.as_ref().is_none_or(|id| {
                                r.prompt_memory_id.is_some_and(|m| m.to_string() == *id)
                                    || s.prompt_memory_sources.iter().any(|link| {
                                        link.prompt_run_id == r.id
                                            && link.prompt_memory_id.to_string() == *id
                                    })
                            })
                            && q.before_created_at
                                .as_ref()
                                .zip(q.before_id.as_ref())
                                .is_none_or(|(time, id)| {
                                    (
                                        crate::storage::model::format_mysql_datetime(r.created_at),
                                        r.id.to_string(),
                                    ) < (time.clone(), id.clone())
                                })
                    })
                    .collect();
                runs.sort_by_key(|r| (r.created_at, r.id));
                if q.order != "oldest" {
                    runs.reverse();
                }
                if let Some(terms) = search.as_ref().filter(|terms| !terms.is_empty()) {
                    let score = |r: &PromptRun| {
                        let text = format!(
                            "{}\n{}",
                            r.request_text,
                            r.response_summary.as_deref().unwrap_or("")
                        )
                        .to_lowercase();
                        terms
                            .iter()
                            .enumerate()
                            .filter(|(_, term)| text.contains(&term.to_lowercase()))
                            .map(|(i, _)| if i == 0 { 32 } else { 1 })
                            .sum::<usize>()
                    };
                    runs.sort_by_key(|r| std::cmp::Reverse((score(r), r.created_at, r.id)));
                    let mut counts = HashMap::new();
                    let mut ranks = HashMap::new();
                    for r in &runs {
                        let count = counts.entry(r.project.as_deref()).or_insert(0);
                        *count += 1;
                        ranks.insert(r.id, *count);
                    }
                    runs.sort_by_key(|r| {
                        (
                            ranks[&r.id],
                            std::cmp::Reverse((score(r), r.created_at, r.id)),
                        )
                    });
                }
                TimelineReadResult::PromptRuns(
                    runs.into_iter()
                        .take(q.limit as usize)
                        .cloned()
                        .map(|mut r| {
                            if search.is_some() {
                                r.request_text = r.request_text.chars().take(16000).collect();
                                r.response_summary =
                                    r.response_summary.map(|s| s.chars().take(4000).collect());
                                r.response_text = None;
                                r.feedback = None;
                                r.metadata = json!({});
                            }
                            r
                        })
                        .collect(),
                )
            }
            TimelineReadQuery::PromptMemorySources(q) => {
                let mut sources: Vec<_> = s
                    .prompt_memory_sources
                    .iter()
                    .filter(|src| {
                        q.project
                            .as_ref()
                            .is_none_or(|p| Some(p) == src.project.as_ref())
                            && (q.prompt_memory_ids.is_empty()
                                || q.prompt_memory_ids
                                    .contains(&src.prompt_memory_id.to_string()))
                            && q.prompt_memory_id
                                .as_ref()
                                .is_none_or(|id| *id == src.prompt_memory_id.to_string())
                            && q.prompt_run_id
                                .as_ref()
                                .is_none_or(|id| *id == src.prompt_run_id.to_string())
                            && q.relation_role
                                .as_ref()
                                .is_none_or(|role| role == &src.relation_role)
                    })
                    .collect();
                sources.sort_by_key(|src| std::cmp::Reverse((src.created_at, src.id)));
                TimelineReadResult::PromptMemorySources(
                    sources
                        .into_iter()
                        .take(q.limit as usize)
                        .cloned()
                        .collect(),
                )
            }
            TimelineReadQuery::PromptRunTags(q) => {
                let mut tags: Vec<_> = s
                    .saved_tags
                    .iter()
                    .filter(|t| {
                        q.project
                            .as_ref()
                            .is_none_or(|p| Some(p) == t.project.as_ref())
                            && (q.prompt_run_ids.is_empty()
                                || q.prompt_run_ids.contains(&t.prompt_run_id.to_string()))
                            && q.prompt_run_id
                                .as_ref()
                                .is_none_or(|id| *id == t.prompt_run_id.to_string())
                            && q.status.as_ref().is_none_or(|v| v == &t.status)
                    })
                    .collect();
                tags.sort_by_key(|t| std::cmp::Reverse((t.created_at, t.id)));
                TimelineReadResult::PromptRunTags(
                    tags.into_iter().take(q.limit as usize).cloned().collect(),
                )
            }
        })
    }
}

pub(super) const PROJECT: &str = "shrimp-memory";
pub(super) fn uid(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

pub(super) fn app(
    store: &Arc<RecordingTimelineStore>,
    token: Option<&str>,
) -> Arc<crate::web::AppState> {
    let mut config = test_config();
    config.admin_token = token.map(String::from);
    Arc::new(crate::web::AppState {
        config,
        memory_service: Arc::new(MemoryService::new(store.clone())),
        timeline_reader: store.clone(),
    })
}

pub(super) fn fixture() -> Arc<RecordingTimelineStore> {
    let store = Arc::new(RecordingTimelineStore::default());
    let mut s = store.state.lock().unwrap();
    let topic = s.activate_topic(PROJECT, "transport", Some("传输层"), None);
    let alternate = s.activate_topic(PROJECT, "client", Some("客户端"), None);
    let other_project = s.activate_topic("other", "transport", None, None);
    for (n, title, body, topic_id) in [
        (1, "传输规范", "quartzsocket latency", topic),
        (2, "传输修订", "quartzsocket", topic),
        (3, "客户端策略", "bananas orchard", alternate),
        (4, "历史记录", "obsolete", alternate),
        (5, "其他项目", "other", other_project),
    ] {
        let mut m = sample_prompt_memory(uid(n), "project/demo/transport", title, body);
        m.topic_id = Some(topic_id);
        if n == 2 {
            m.revision_no = 2;
        } else if n == 3 {
            m.revision_no = 19;
        } else if n == 4 {
            m.status = "deprecated".into();
            m.invalid_at = Some(Utc::now());
        } else if n == 5 {
            m.project = Some("other".into());
        }
        s.saved_prompt_memories.push(m);
    }
    let mut run = serde_json::from_value::<crate::api::CreatePromptRunRequest>(
        json!({"id":uid(10),"project":PROJECT,"source":"test","request_text":"完整请求",
            "response_text":"完整响应","response_summary":"证据摘要","outcome":"success"}),
    )
    .unwrap()
    .into_domain();
    run.prompt_memory_id = Some(uid(1));
    run.memory_extracted_at = Some(Utc::now());
    for n in [1, 2] {
        s.prompt_memory_sources.push(PromptMemorySource {
            id: uid(20 + n),
            prompt_memory_id: uid(n),
            prompt_run_id: run.id,
            project: Some(PROJECT.into()),
            relation_role: "evidence".into(),
            created_at: Utc::now(),
        });
    }
    s.saved_tags.push(
        prompt_run_tagging::build_prompt_run_tag(
            None,
            &run,
            "topic",
            "transport",
            None,
            "human".into(),
            None,
            None,
            "active".into(),
            json!({}),
            Utc::now(),
        )
        .unwrap(),
    );
    s.saved_prompt_runs.push(run);
    let pending = serde_json::from_value::<crate::api::CreatePromptRunRequest>(json!({
        "id":uid(11),"project":PROJECT,"source":"test","request_text":"待归纳"
    }))
    .unwrap()
    .into_domain();
    s.saved_prompt_runs.push(pending);
    drop(s);
    store
}

#[tokio::test]
async fn manual_curation_is_partial_idempotent_and_validates_replacements() {
    let store = fixture();
    let svc = MemoryService::new(store.clone());
    let patch = |v| serde_json::from_value::<CurateMemory>(v).unwrap();
    for v in [
        json!({}),
        json!({"status":"expired"}),
        json!({"topic_title":"缺少话题键"}),
        json!({"topic_key":"---"}),
        json!({"status":"active","superseded_by":uid(2)}),
        json!({"status":"superseded","superseded_by":uid(1)}),
        json!({"status":"superseded","superseded_by":uid(4)}),
        json!({"status":"superseded","superseded_by":uid(5),"topic_key":"rollback"}),
        json!({"status":"superseded","superseded_by":uid(500)}),
    ] {
        assert!(svc.curate_prompt_memory(uid(1), patch(v)).await.is_err());
    }
    let edit = patch(
        json!({"status":"superseded","superseded_by":uid(2),"remark":"人工核验",
        "topic_key":"Edge API","topic_title":"接口层"}),
    );
    let first = svc
        .curate_prompt_memory(uid(1), edit.clone())
        .await
        .unwrap();
    let again = svc.curate_prompt_memory(uid(1), edit).await.unwrap();
    assert_eq!(first.invalid_at, again.invalid_at);
    assert!(first.invalid_at.is_some());
    assert_eq!(again.superseded_by, Some(uid(2)));
    assert_eq!(
        again.topic_id,
        Some(deterministic_memory_topic_id(PROJECT, "edge-api"))
    );
    for status in ["deprecated", "rejected", "active"] {
        let changed = svc
            .curate_prompt_memory(uid(1), patch(json!({"status":status})))
            .await
            .unwrap();
        assert_eq!(changed.invalid_at.is_none(), status == "active");
        assert_eq!(changed.superseded_by, None);
        assert_eq!(changed.status, status);
        assert_eq!(changed.remark.as_deref(), Some("人工核验"));
        assert_eq!(changed.prompt, "quartzsocket latency");
    }
    assert!(svc
        .curate_prompt_memory(uid(1), patch(json!({"remark":""})))
        .await
        .unwrap()
        .remark
        .is_none());
    let s = store.state.lock().unwrap();
    assert_eq!(
        s.memory_topics
            .iter()
            .filter(|t| t.topic_key == "edge-api")
            .count(),
        1
    );
    assert_eq!(s.prompt_memory_sources.len(), 2);
}

#[tokio::test]
async fn merge_validates_all_sources_moves_history_and_archives_only_same_project() {
    let store = fixture();
    let svc = MemoryService::new(store.clone());
    let merge = |v| serde_json::from_value::<MergeTopics>(v).unwrap();
    let other = deterministic_memory_topic_id("other", "transport");
    let transport = deterministic_memory_topic_id(PROJECT, "transport");
    assert!(svc
        .merge_topics(merge(
            json!({"project":PROJECT,"source_topic_ids":[other,transport],
        "target_topic_key":"unused"})
        ))
        .await
        .is_err());
    {
        let mut s = store.state.lock().unwrap();
        assert!(!s.memory_topics.iter().any(|t| t.topic_key == "unused"));
        let target = s.activate_topic(PROJECT, "network", Some("网络栈"), None);
        let t = s.memory_topics.iter_mut().find(|t| t.id == target).unwrap();
        t.metadata = json!({"custom":7, "merged_into_topic_id":transport});
        t.status = "archived".into();
    }
    let request = merge(
        json!({"project":PROJECT,"source_topic_keys":["client","network","Transport"],
        "source_topic_ids":[transport],"target_topic_key":"Network","target_description":"网络知识","reason":"同一模块"}),
    );
    let once = svc.merge_topics(request.clone()).await.unwrap();
    let twice = svc.merge_topics(request).await.unwrap();
    assert_eq!(once.moved_memories, 4);
    assert_eq!(twice.moved_memories, 0);
    assert_eq!(
        store
            .find_memory_topics_by_project(PROJECT, 100)
            .await
            .unwrap()
            .len(),
        1
    );
    let s = store.state.lock().unwrap();
    assert_eq!(s.saved_prompt_memories[4].topic_id, Some(other));
    assert!(s.saved_prompt_memories[..4]
        .iter()
        .all(|m| m.topic_id == Some(once.target_topic_id)));
    assert_eq!(s.saved_prompt_memories[3].status, "deprecated");
    let target = s
        .memory_topics
        .iter()
        .find(|t| t.id == once.target_topic_id)
        .unwrap();
    assert_eq!(target.title, "网络栈");
    assert_eq!(
        target.metadata,
        json!({"custom":7,"curated_description":true})
    );
    assert_eq!(target.description.as_deref(), Some("网络知识"));
    for src in s
        .memory_topics
        .iter()
        .filter(|t| once.source_topic_ids.contains(&t.id))
    {
        assert_eq!(src.status, "archived");
        assert_eq!(src.metadata["merged_into_topic_id"], json!(target.id));
        assert_eq!(src.metadata["reason"], "同一模块");
    }
    assert_eq!(s.prompt_memory_sources.len(), 2);
    assert_eq!(s.saved_prompt_runs[0].prompt_memory_id, Some(uid(1)));
}

#[tokio::test]
async fn recall_ranks_semantic_relevance_and_activity_without_legacy_qualifiers() {
    let store = fixture();
    let registry = crate::mcp::McpToolRegistry::new();
    let state = app(&store, None);
    let result = registry
        .call(
            state.clone(),
            "memory_find_similar_work",
            Some(json!({"project":PROJECT,"query":"quartzsocket latency"})),
        )
        .await
        .structured_content
        .unwrap();
    let hits = result["similar_prompt_memories"].as_array().unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["prompt_memory"]["id"], json!(uid(1)));
    assert!(hits[0]["similarity_score"].as_f64() > hits[1]["similarity_score"].as_f64());
    let why = hits[1]["match_reasons"].to_string();
    assert!(!why.contains("版本") && !why.contains("线上验证"));
    {
        let mut s = store.state.lock().unwrap();
        for i in 0..5 {
            let mut m = sample_prompt_memory(
                uid(100 + i as u128),
                "project/demo/ledger",
                "crystalledger",
                "crystalledger",
            );
            m.updated_at = Utc::now() - ChronoDuration::days(i as i64);
            s.saved_prompt_memories.push(m);
        }
    }
    let result = registry
        .call(
            state.clone(),
            "memory_find_similar_work",
            Some(json!({"project":PROJECT,"query":"crystalledger","result_limit":10})),
        )
        .await
        .structured_content
        .unwrap();
    let hits = result["similar_prompt_memories"].as_array().unwrap();
    let order: Vec<_> = hits
        .iter()
        .map(|h| h["prompt_memory"]["id"].clone())
        .collect();
    assert_eq!(
        order,
        (100..105).map(|id| json!(uid(id))).collect::<Vec<_>>()
    );
    for h in hits {
        for field in ["environment", "fact_time", "verification_status"] {
            assert!(h["prompt_memory"].get(field).is_none());
        }
        assert!(!h["match_reasons"].to_string().contains("验证"));
    }
    let context = registry
        .call(
            state,
            "memory_get_current_project_context",
            Some(json!({"project":PROJECT})),
        )
        .await
        .structured_content
        .unwrap();
    let items = context["project_context"]["active_prompt_memories"]
        .as_array()
        .unwrap();
    let position = |n| items.iter().position(|m| m["id"] == json!(uid(n))).unwrap();
    assert!(position(2) < position(1));
    assert!(position(100) < position(104));
    assert!(items.iter().all(|m| m.get("verification_status").is_none()));
}

#[tokio::test]
async fn extraction_finishing_after_two_merges_writes_the_current_topic() {
    let store = fixture();
    let svc = MemoryService::new(store.clone());
    let stale = deterministic_memory_topic_id(PROJECT, "transport");
    for (from, to) in [("transport", "network"), ("network", "services")] {
        svc.merge_topics(
            serde_json::from_value(
                json!({"project":PROJECT,"source_topic_keys":[from],"target_topic_key":to}),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    }
    let mut memory =
        sample_prompt_memory(uid(200), "project/demo/transport", "延迟返回的归纳", "正文");
    memory.topic_id = Some(stale);
    let target = Some(deterministic_memory_topic_id(PROJECT, "services"));
    assert_eq!(
        svc.save_prompt_memory(memory.clone())
            .await
            .unwrap()
            .topic_id,
        target
    );
    assert_eq!(
        svc.save_prompt_memory(memory).await.unwrap().topic_id,
        target
    );
    let s = store.state.lock().unwrap();
    assert_eq!(
        s.saved_prompt_memories
            .iter()
            .filter(|m| m.id == uid(200))
            .count(),
        1
    );
    assert_eq!(
        s.memory_topics
            .iter()
            .find(|t| t.id == stale)
            .unwrap()
            .status,
        "archived"
    );
}

#[tokio::test]
async fn topics_inferred_from_legacy_rows_merge_and_can_be_replayed() {
    let store = fixture();
    {
        let mut s = store.state.lock().unwrap();
        for n in [80, 81, 82] {
            let scope = if n == 80 {
                "project/demo/unused"
            } else {
                "project/demo/legacy"
            };
            let mut m = sample_prompt_memory(uid(n), scope, "历史记忆", "保留正文");
            if n == 80 {
                m.metadata = json!({"topic_key":"Legacy","topic_title":"旧版话题"});
            }
            if n == 82 {
                m.project = Some("other".into());
            }
            s.saved_prompt_memories.push(m);
        }
    }
    let svc = MemoryService::new(store.clone());
    let request: MergeTopics = serde_json::from_value(
        json!({"project":PROJECT,"source_topic_keys":["legacy"],"target_topic_key":"transport"}),
    )
    .unwrap();
    assert_eq!(
        svc.merge_topics(request.clone())
            .await
            .unwrap()
            .moved_memories,
        2
    );
    assert_eq!(svc.merge_topics(request).await.unwrap().moved_memories, 0);
    let s = store.state.lock().unwrap();
    assert_eq!(
        s.memory_topics
            .iter()
            .find(|t| t.topic_key == "legacy")
            .unwrap()
            .status,
        "archived"
    );
    for n in [80, 81, 82] {
        let m = s
            .saved_prompt_memories
            .iter()
            .find(|m| m.id == uid(n))
            .unwrap();
        assert_eq!(
            m.topic_id,
            (n != 82).then(|| deterministic_memory_topic_id(PROJECT, "transport"))
        );
        assert_eq!(m.prompt, "保留正文");
    }
}
