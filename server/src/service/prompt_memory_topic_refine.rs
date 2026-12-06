use super::{
    llm_client::{build_llm_http_client, send_llm_request, ChatCompletionRequest, ChatMessage},
    worker_timeout::{
        llm_job_timeout, with_worker_timeout, DB_OPERATION_TIMEOUT, PROJECT_SCAN_TIMEOUT,
    },
    MemoryService,
};
use crate::{
    config::{PromptMemoryTopicJobConfig, PromptRunDigestConfig},
    domain::{deterministic_memory_topic_id, normalize_topic_key, MemoryTopic, PromptMemory},
    storage::PromptMemoryTopicAssignment,
};
use anyhow::{ensure, Context, Result};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};
use tracing::{info, warn};
use uuid::Uuid;

#[async_trait::async_trait]
pub(super) trait MemoryTopicRefiner: Sync {
    fn timeout(&self) -> Duration {
        Duration::ZERO
    }
    async fn refine(
        &self,
        project: &str,
        topics: &[MemoryTopic],
        counts: &HashMap<Uuid, u64>,
        memories: &[PromptMemory],
    ) -> Result<String>;
}

#[async_trait::async_trait]
impl MemoryTopicRefiner for PromptRunDigestConfig {
    fn timeout(&self) -> Duration {
        Duration::from_secs(self.llm_config().map_or(0, |c| c.timeout_seconds))
    }
    async fn refine(
        &self,
        project: &str,
        topics: &[MemoryTopic],
        counts: &HashMap<Uuid, u64>,
        memories: &[PromptMemory],
    ) -> Result<String> {
        let config = self
            .llm_config()
            .context("topic refinement requires an enabled LLM backend")?;
        #[cfg(not(test))]
        let prompt = std::fs::read_to_string("prompts/prompt_memory_topic_refine.md")
            .context("loading independent topic refinement prompt")?;
        #[cfg(test)]
        let prompt = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../prompts/prompt_memory_topic_refine.md"
        ))
        .to_owned();
        let request = ChatCompletionRequest::with_max_tokens(
            config,
            vec![
                ChatMessage::system(prompt),
                ChatMessage::user(build_prompt(project, topics, counts, memories)),
            ],
            8192,
        );
        let client = build_llm_http_client(config.timeout_seconds)?;
        // The same request gate as digest/extraction: no independent concurrency/RPM budget.
        send_llm_request(
            &client,
            &config.chat_completions_url()?,
            &config.api_key,
            &request,
            config.timeout_seconds,
            config.log_mode,
            "topic_refine",
            Some(project),
        )
        .await
    }
}

pub(super) fn build_prompt(
    project: &str,
    topics: &[MemoryTopic],
    counts: &HashMap<Uuid, u64>,
    memories: &[PromptMemory],
) -> String {
    json!({
        "task":"refine_high_level_topics_from_complete_memories",
        "project":project,
        "existing_topics":topics.iter().filter(|t|t.project==project && t.status=="active").map(|t|json!({"topic_key":t.topic_key,"title":t.title,"description":t.description,"memory_count":counts.get(&t.id).copied().unwrap_or(0)})).collect::<Vec<_>>(),
        "unclassified_memories":memories.iter().filter(|m|m.project.as_deref()==Some(project) && m.status=="active" && m.invalid_at.is_none() && m.topic_id.is_none()).map(|m|json!({"id":m.id,"scope_key":m.scope_key,"title":m.title,"prompt":m.prompt.chars().take(6000).collect::<String>()})).collect::<Vec<_>>()
    }).to_string()
}

#[derive(Deserialize)]
struct Assignment {
    memory_id: Uuid,
    topic_key: String,
    topic_title: Option<String>,
    topic_description: Option<String>,
}

/// Decode each row independently. Bad, missing, duplicate and foreign IDs remain unclassified.
pub(super) fn parse_assignments(
    content: &str,
    project: &str,
    topics: &[MemoryTopic],
    memories: &[PromptMemory],
) -> Result<Vec<PromptMemoryTopicAssignment>> {
    let start = content
        .find('{')
        .context("topic refinement response has no JSON object")?;
    let end = content
        .rfind('}')
        .context("topic refinement response has no JSON object")?;
    ensure!(end >= start, "invalid topic JSON range");
    let root: Value = serde_json::from_str(&content[start..=end])?;
    let rows = root
        .get("assignments")
        .and_then(Value::as_array)
        .context("topic refinement requires assignments array")?;
    let mut frequencies = HashMap::new();
    for row in rows {
        if let Some(id) = row
            .get("memory_id")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<Uuid>().ok())
        {
            *frequencies.entry(id).or_insert(0usize) += 1;
        }
    }
    let mut result = Vec::new();
    for row in rows {
        let Ok(a) = serde_json::from_value::<Assignment>(row.clone()) else {
            continue;
        };
        if frequencies.get(&a.memory_id) != Some(&1) {
            continue;
        }
        let Some(memory) = memories.iter().find(|m| {
            m.id == a.memory_id
                && m.project.as_deref() == Some(project)
                && m.topic_id.is_none()
                && m.status == "active"
                && m.invalid_at.is_none()
        }) else {
            continue;
        };
        let raw = a.topic_key.trim();
        if raw.is_empty()
            || raw.len() > 96
            || !raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            continue;
        }
        let key = normalize_topic_key(raw);
        let topic = if let Some(existing) = topics
            .iter()
            .find(|t| t.project == project && t.topic_key == key)
        {
            if existing.status != "active" {
                continue;
            }
            existing.clone()
        } else {
            if matches!(key.as_str(), "general" | "other" | "misc" | "unclassified") {
                continue;
            }
            let Some(title) = a
                .topic_title
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty() && s.chars().count() <= 255)
            else {
                continue;
            };
            MemoryTopic {
                id: deterministic_memory_topic_id(project, &key),
                project: project.into(),
                topic_key: key,
                title,
                description: a
                    .topic_description
                    .map(|s| s.trim().chars().take(2000).collect()),
                status: "active".into(),
                metadata: json!({"source":"prompt_memory_topic_worker"}),
                created_at: Utc::now(),
            }
        };
        result.push(PromptMemoryTopicAssignment {
            memory_id: memory.id,
            expected_revision_no: memory.revision_no,
            topic,
        });
    }
    Ok(result)
}

impl MemoryService {
    pub fn start_prompt_memory_topic_job_worker(
        self: &Arc<Self>,
        config: PromptMemoryTopicJobConfig,
        llm: PromptRunDigestConfig,
    ) {
        if !config.enabled || !llm.is_enabled() {
            info!(
                job_enabled = config.enabled,
                "independent memory topic worker disabled"
            );
            return;
        }
        let service = self.clone();
        tokio::spawn(async move {
            info!(
                interval_seconds = config.interval_seconds,
                batch_size = config.batch_size,
                "independent memory topic worker started"
            );
            let mut tick =
                tokio::time::interval(Duration::from_secs(config.interval_seconds.max(1)));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                if let Err(error) = service.refine_memory_topics_once(&config, &llm).await {
                    warn!(error=%format!("{error:#}"),"memory topic sweep failed; unclassified cards remain retryable");
                }
            }
        });
    }

    pub(super) async fn refine_memory_topics_once(
        &self,
        config: &PromptMemoryTopicJobConfig,
        refiner: &dyn MemoryTopicRefiner,
    ) -> Result<usize> {
        let projects = with_worker_timeout(
            PROJECT_SCAN_TIMEOUT,
            "topic_refine scan memory projects",
            self.timeline_store.find_unclassified_memory_projects(),
        )
        .await?;
        let mut bound = 0;
        // One bounded batch per project prevents a large project's backlog from starving others.
        for project in projects {
            match with_worker_timeout(
                llm_job_timeout(refiner.timeout()),
                &format!("topic_refine project={project}"),
                self.refine_memory_topic_project(&project, config.batch_size, refiner),
            )
            .await
            {
                Ok(n) => bound += n,
                Err(error) => {
                    warn!(project,error=%format!("{error:#}"),"memory topic project failed; continuing other projects")
                }
            }
        }
        Ok(bound)
    }

    pub(super) async fn refine_memory_topic_project(
        &self,
        project: &str,
        batch_size: u64,
        refiner: &dyn MemoryTopicRefiner,
    ) -> Result<usize> {
        let lock = self.topic_project_lock(project);
        let _guard = lock.lock().await;
        let memories = with_worker_timeout(
            DB_OPERATION_TIMEOUT,
            "topic_refine load unclassified cards",
            self.timeline_store
                .find_unclassified_prompt_memories(project, batch_size),
        )
        .await?;
        if memories.is_empty() {
            return Ok(0);
        }
        let topics = with_worker_timeout(
            DB_OPERATION_TIMEOUT,
            "topic_refine load full project catalog",
            self.timeline_store.find_memory_topics_for_project(project),
        )
        .await?;
        let counts = with_worker_timeout(
            DB_OPERATION_TIMEOUT,
            "topic_refine count classified cards",
            self.timeline_store.find_memory_topic_counts(project),
        )
        .await?;
        info!(
            project,
            memory_count = memories.len(),
            active_topic_count = topics.iter().filter(|t| t.status == "active").count(),
            "memory topic refinement batch started"
        );
        let response = refiner.refine(project, &topics, &counts, &memories).await?;
        let mut assignments = parse_assignments(&response, project, &topics, &memories)?;
        assignments.sort_by_key(|a| a.memory_id);
        let bound = with_worker_timeout(
            DB_OPERATION_TIMEOUT,
            "topic_refine bind topics only",
            self.timeline_store
                .bind_prompt_memory_topics(project, &assignments),
        )
        .await?;
        let bound_ids = bound.iter().map(|(m, _)| *m).collect::<HashSet<_>>();
        for (memory_id, topic_id) in &bound {
            let card = memories
                .iter()
                .find(|m| m.id == *memory_id)
                .expect("validated assignment");
            info!(project,%memory_id,%topic_id,revision_no=card.revision_no,"memory topic classification persisted; content and revision unchanged");
        }
        info!(
            project,
            bound_count = bound.len(),
            retry_count = memories
                .iter()
                .filter(|m| !bound_ids.contains(&m.id))
                .count(),
            "memory topic refinement batch completed"
        );
        Ok(bound.len())
    }
}
