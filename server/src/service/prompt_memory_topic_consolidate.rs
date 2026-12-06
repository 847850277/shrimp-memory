use super::{
    llm_client::{build_llm_http_client, send_llm_request, ChatCompletionRequest, ChatMessage},
    worker_timeout::{
        llm_job_timeout, with_worker_timeout, DB_OPERATION_TIMEOUT, PROJECT_SCAN_TIMEOUT,
    },
    MemoryService,
};
use crate::{
    config::{PromptMemoryTopicConsolidateJobConfig, PromptRunDigestConfig},
    domain::{deterministic_memory_topic_id, normalize_topic_key, MemoryTopic},
    storage::{
        topic_consolidate::{normalized_description, valid_key},
        TopicConsolidation, TopicSnapshot,
    },
};
use anyhow::{ensure, Context, Result};
use chrono::Utc;
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};
use tracing::{info, warn};

#[async_trait::async_trait]
pub(super) trait MemoryTopicConsolidator: Sync {
    fn timeout(&self) -> Duration {
        Duration::ZERO
    }
    async fn consolidate(&self, snapshot: &TopicSnapshot, feedback: Option<&str>)
        -> Result<String>;
}

#[async_trait::async_trait]
impl MemoryTopicConsolidator for PromptRunDigestConfig {
    fn timeout(&self) -> Duration {
        Duration::from_secs(self.llm_config().map_or(0, |c| c.timeout_seconds))
    }
    async fn consolidate(
        &self,
        snapshot: &TopicSnapshot,
        feedback: Option<&str>,
    ) -> Result<String> {
        let config = self
            .llm_config()
            .context("topic consolidation requires an enabled LLM backend")?;
        #[cfg(not(test))]
        let prompt = std::fs::read_to_string("prompts/prompt_memory_topic_consolidate.md")
            .context("loading independent topic consolidation prompt")?;
        #[cfg(test)]
        let prompt = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../prompts/prompt_memory_topic_consolidate.md"
        ))
        .to_owned();
        let mut messages = vec![
            ChatMessage::system(prompt),
            ChatMessage::user(build_prompt(snapshot)),
        ];
        if let Some(feedback) = feedback {
            messages.push(ChatMessage::user(feedback.to_owned()));
        }
        let request = ChatCompletionRequest::with_max_tokens(config, messages, config.max_tokens);
        let client = build_llm_http_client(config.timeout_seconds)?;
        // Digest, extraction, classification and consolidation share this global gate.
        send_llm_request(
            &client,
            &config.chat_completions_url()?,
            &config.api_key,
            &request,
            config.timeout_seconds,
            config.log_mode,
            "topic_consolidate",
            Some(&snapshot.project),
        )
        .await
    }
}

pub(super) fn build_prompt(snapshot: &TopicSnapshot) -> String {
    let keys: HashMap<_, _> = snapshot
        .topics
        .iter()
        .map(|t| (t.id, &t.topic_key))
        .collect();
    json!({"task":"consolidate_project_topic_catalog", "project":snapshot.project,
        "existing_topics":snapshot.topics.iter().map(|t| json!({"topic_key":t.topic_key,"title":t.title,
            "description":t.description,"memory_count":snapshot.memories.iter().filter(|m| m.topic_id==Some(t.id)).count()})).collect::<Vec<_>>(),
        "memory_cards":snapshot.memories.iter().enumerate().map(|(i,m)| json!({"card_id":i+1,
            "current_topic_key":m.topic_id.and_then(|id|keys.get(&id)),"scope_key":m.scope_key,
            "title":m.title,"rationale":m.rationale,"preview":m.prompt.chars().take(350).collect::<String>()})).collect::<Vec<_>>()}).to_string()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Output {
    topics: Vec<OutputTopic>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OutputTopic {
    topic_key: String,
    title: String,
    description: Option<String>,
    memory_card_ids: Vec<usize>,
}

pub(super) fn parse_plan(content: &str, snapshot: &TopicSnapshot) -> Result<TopicConsolidation> {
    let output: Output =
        serde_json::from_str(content.trim()).context("return one valid JSON object with topics")?;
    ensure!(!output.topics.is_empty(), "topics must not be empty");
    let mut keys = HashSet::new();
    let mut seen = HashSet::new();
    let mut topics = Vec::new();
    let mut bindings = Vec::new();
    for row in output.topics {
        let key = row.topic_key.as_str();
        ensure!(valid_key(key) && keys.insert(key.to_owned()), "invalid or duplicate topic_key: {key}; use lowercase ASCII letters/digits/hyphens, <=96 characters");
        let title = row.title.trim();
        ensure!(
            !title.is_empty() && title.chars().count() <= 255,
            "title must contain 1..255 characters"
        );
        ensure!(!row.memory_card_ids.is_empty(), "topic {key} has no cards");
        let old = snapshot
            .topics
            .iter()
            .find(|t| normalize_topic_key(&t.topic_key) == key);
        let topic = MemoryTopic {
            id: deterministic_memory_topic_id(&snapshot.project, key),
            project: snapshot.project.clone(),
            topic_key: key.to_owned(),
            title: title.into(),
            description: normalized_description(&row.description),
            status: "active".into(),
            metadata: old
                .map(|t| t.metadata.clone())
                .filter(|v| v.is_object())
                .unwrap_or_else(|| json!({})),
            created_at: old.map_or_else(Utc::now, |t| t.created_at),
        };
        for card_id in row.memory_card_ids {
            ensure!(
                (1..=snapshot.memories.len()).contains(&card_id),
                "card_id {card_id} is out of range 1..{}",
                snapshot.memories.len()
            );
            ensure!(
                seen.insert(card_id),
                "card_id {card_id} appears more than once"
            );
            bindings.push((snapshot.memories[card_id - 1].id, topic.id));
        }
        topics.push(topic);
    }
    let missing: Vec<_> = (1..=snapshot.memories.len())
        .filter(|i| !seen.contains(i))
        .collect();
    ensure!(missing.is_empty(), "missing memory_card_ids: {missing:?}");
    let assignments: HashMap<_, _> = bindings.iter().copied().collect();
    let unchanged = topics.len() == snapshot.topics.len()
        && topics.iter().all(|t| {
            snapshot.topics.iter().any(|old| {
                old.topic_key == t.topic_key
                    && old.title == t.title
                    && old.description == t.description
            })
        })
        && snapshot.memories.iter().all(|m| {
            let old_key = snapshot
                .topics
                .iter()
                .find(|t| Some(t.id) == m.topic_id)
                .map(|t| normalize_topic_key(&t.topic_key));
            let new_key = topics
                .iter()
                .find(|t| assignments.get(&m.id) == Some(&t.id))
                .map(|t| t.topic_key.clone());
            old_key == new_key
        });
    if unchanged {
        // Do not rebuild even legacy non-deterministic IDs on a catalog no-op.
        topics = snapshot.topics.clone();
        bindings = snapshot
            .memories
            .iter()
            .map(|m| (m.id, m.topic_id.expect("classified snapshot")))
            .collect();
    }
    bindings.sort_unstable();
    let map: HashMap<_, _> = bindings.iter().copied().collect();
    let mut after_memories = snapshot.memories.clone();
    for m in &mut after_memories {
        m.topic_id = map.get(&m.id).copied();
    }
    let fingerprint =
        TopicSnapshot::new(&snapshot.project, topics.clone(), after_memories).fingerprint();
    let reviewed_at = Utc::now().to_rfc3339();
    for t in &mut topics {
        if !t.metadata.is_object() {
            t.metadata = json!({});
        }
        t.metadata["consolidation_fingerprint"] = json!(fingerprint);
        t.metadata["consolidated_at"] = json!(reviewed_at);
    }
    let plan = TopicConsolidation {
        snapshot: snapshot.clone(),
        topics,
        bindings,
        changed: !unchanged,
    };
    plan.validate()?;
    Ok(plan)
}

impl MemoryService {
    pub fn start_prompt_memory_topic_consolidate_job_worker(
        self: &Arc<Self>,
        config: PromptMemoryTopicConsolidateJobConfig,
        llm: PromptRunDigestConfig,
    ) {
        if !config.enabled || !llm.is_enabled() {
            info!(
                job_enabled = config.enabled,
                "memory topic consolidation worker disabled"
            );
            return;
        }
        let service = self.clone();
        tokio::spawn(async move {
            info!(
                interval_seconds = config.interval_seconds,
                min_topics = config.min_topics,
                "memory topic consolidation worker started"
            );
            let mut tick =
                tokio::time::interval(Duration::from_secs(config.interval_seconds.max(1)));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut cursor = None;
            loop {
                tick.tick().await;
                if let Err(error) = service
                    .consolidate_memory_topics_once(&config, &llm, &mut cursor)
                    .await
                {
                    warn!(error=%format!("{error:#}"), "memory topic consolidation sweep failed");
                }
            }
        });
    }

    pub(super) async fn consolidate_memory_topics_once(
        &self,
        config: &PromptMemoryTopicConsolidateJobConfig,
        consolidator: &dyn MemoryTopicConsolidator,
        cursor: &mut Option<String>,
    ) -> Result<usize> {
        let mut projects = with_worker_timeout(
            PROJECT_SCAN_TIMEOUT,
            "topic_consolidate scan projects",
            self.timeline_store.find_topic_consolidation_projects(),
        )
        .await?;
        projects.sort();
        // Rotate the starting point as well as processing one round per project. A large or
        // repeatedly failing project cannot consume every tick before its neighbours run.
        if let Some(last) = cursor.as_ref() {
            let split = projects.partition_point(|p| p <= last);
            projects.rotate_left(split);
        }
        let mut reviewed = 0;
        let first = projects.first().cloned();
        for project in projects {
            match with_worker_timeout(
                llm_job_timeout(consolidator.timeout()),
                &format!("topic_consolidate project={project}"),
                self.consolidate_memory_topic_project(&project, config.min_topics, consolidator),
            )
            .await
            {
                Ok(done) => reviewed += usize::from(done),
                Err(error) => {
                    warn!(project,error=%format!("{error:#}"),"memory topic consolidation failed; snapshot retained")
                }
            }
        }
        if first.is_some() {
            *cursor = first;
        }
        Ok(reviewed)
    }

    pub(super) async fn consolidate_memory_topic_project(
        &self,
        project: &str,
        min_topics: usize,
        consolidator: &dyn MemoryTopicConsolidator,
    ) -> Result<bool> {
        let lock = self.topic_project_lock(project);
        let _guard = lock.lock().await;
        let snapshot = with_worker_timeout(
            DB_OPERATION_TIMEOUT,
            "topic_consolidate snapshot",
            self.timeline_store.load_topic_snapshot(project),
        )
        .await?;
        if snapshot.topics.len() < min_topics || snapshot.memories.is_empty() || snapshot.reviewed()
        {
            return Ok(false);
        }
        info!(project, old_topic_count=snapshot.topics.len(), memory_count=snapshot.memories.len(), fingerprint=%snapshot.fingerprint(), "memory topic consolidation started");
        let mut feedback = None;
        for attempt in 0..2 {
            let content = consolidator
                .consolidate(&snapshot, feedback.as_deref())
                .await?;
            match parse_plan(&content, &snapshot) {
                Ok(plan) => {
                    with_worker_timeout(
                        DB_OPERATION_TIMEOUT,
                        "topic_consolidate atomic apply",
                        self.timeline_store.apply_topic_consolidation(&plan),
                    )
                    .await?;
                    info!(project,changed=plan.changed,old_topic_count=snapshot.topics.len(),new_topic_count=plan.topics.len(),memory_count=plan.bindings.len(),
                        old_keys=?snapshot.topics.iter().map(|t| &t.topic_key).collect::<Vec<_>>(),
                        new_keys=?plan.topics.iter().map(|t| &t.topic_key).collect::<Vec<_>>(),
                        "memory topic consolidation completed; card content and sources unchanged");
                    return Ok(true);
                }
                Err(error) => {
                    warn!(project,attempt=attempt+1,error=%format!("{error:#}"),"invalid topic consolidation output; no writes performed");
                    feedback = Some(json!({"validation_error":format!("{error:#}"),"instruction":format!("重新输出完整 JSON。memory_card_ids 必须恰好覆盖 1..{}，每张卡恰好一次，无重复、遗漏或越界；每个 Topic 至少一张卡。修正上述错误，不要只输出局部补丁。",snapshot.memories.len()),"previous_output":content}).to_string());
                }
            }
        }
        Ok(false)
    }
}
