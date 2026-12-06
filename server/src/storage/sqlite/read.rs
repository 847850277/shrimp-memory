use anyhow::Result;
use async_trait::async_trait;
use rusqlite::{params_from_iter, types::Value, Connection, Row};

use super::{console, limit, rows, timestamp, SqliteStore};
use crate::{
    domain::{MemoryTopic, PromptMemory, PromptMemorySource, PromptRun, PromptRunTag},
    storage::{model::parse_mysql_datetime_from_east8, query::*, TimelineReadStore},
};

#[async_trait]
impl TimelineReadStore for SqliteStore {
    async fn query(&self, query: TimelineReadQuery) -> Result<TimelineReadResult> {
        self.run(move |db| {
            use TimelineReadQuery as Q;
            use TimelineReadResult as R;
            Ok(match query {
                Q::MemoryTopics(q) => R::MemoryTopics(topics(db, &q)?),
                Q::PromptMemories(q) => R::PromptMemories(memories(db, &q)?),
                Q::RecallTopicMemories(q) => R::PromptMemories(read_memories(db, &q, true)?),
                Q::PromptMemorySources(q) => R::PromptMemorySources(sources(db, &q)?),
                Q::PromptRuns(q) => R::PromptRuns(runs(db, &q, false)?),
                Q::RecallRuns(q) => R::PromptRuns(runs(db, &q, true)?),
                Q::PromptRunTags(q) => R::PromptRunTags(tags(db, &q)?),
                Q::RecallMemories(q) => R::RecallMemories(recall(db, &q)?),
                Q::ProjectStats => R::ProjectStats(console::stats(db)?),
                Q::ProjectTree {
                    project,
                    include_inactive,
                    q,
                } => {
                    let tx = db.transaction()?;
                    let tree = console::tree(&tx, &project, include_inactive, &q)?;
                    tx.commit()?;
                    R::ProjectTree(tree)
                }
            })
        })
        .await
    }
}

/// Only SQL fragments from the store enter the statement. All caller values,
/// including lists (via json_each), remain bound parameters.
struct Select {
    sql: String,
    args: Vec<Value>,
}

impl Select {
    fn new(from: &str) -> Self {
        Self {
            sql: format!("{from} WHERE 1=1"),
            args: Vec::new(),
        }
    }

    fn bind(&mut self, value: impl Into<Value>) -> String {
        self.args.push(value.into());
        format!("?{}", self.args.len())
    }

    fn eq(&mut self, field: &str, value: &Option<String>) {
        if let Some(value) = value.as_ref().filter(|v| !v.is_empty()) {
            let p = self.bind(value.clone());
            self.sql.push_str(&format!(" AND {field} = {p}"));
        }
    }

    fn list(&mut self, field: &str, ids: &[String]) -> Result<()> {
        if !ids.is_empty() {
            let p = self.bind(serde_json::to_string(ids)?);
            self.sql.push_str(&format!(
                " AND {field} IN (SELECT value FROM json_each({p}))"
            ));
        }
        Ok(())
    }

    fn page<T>(
        mut self,
        db: &Connection,
        order: &str,
        count: u64,
        decode: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>> {
        let p = self.bind(limit(count));
        self.sql.push_str(&format!(" ORDER BY {order} LIMIT {p}"));
        rows(db, &self.sql, params_from_iter(self.args), decode)
    }
}

pub(super) fn topics(db: &Connection, q: &MemoryTopicReadQuery) -> Result<Vec<MemoryTopic>> {
    let mut s = Select::new("SELECT * FROM memory_topics");
    s.list("id", &q.ids)?;
    s.eq("id", &q.id);
    s.eq("project", &q.project);
    s.eq("topic_key", &q.topic_key);
    s.eq("status", &q.status);
    s.page(
        db,
        "updated_at DESC, created_at DESC, id DESC",
        q.limit,
        rows::memory_topic,
    )
}

pub(super) fn memories(db: &Connection, q: &PromptMemoryReadQuery) -> Result<Vec<PromptMemory>> {
    read_memories(db, q, false)
}

fn read_memories(
    db: &Connection,
    q: &PromptMemoryReadQuery,
    recall: bool,
) -> Result<Vec<PromptMemory>> {
    let columns = if recall {
        rows::recall_memory_columns("m")
    } else {
        rows::memory_columns("m")
    };
    let from = if q.topic_key.is_some() {
        format!("SELECT {columns} FROM prompt_memories m LEFT JOIN memory_topics t ON t.id=m.topic_id AND t.project=m.project AND t.status='active'")
    } else {
        format!("SELECT {columns} FROM prompt_memories m")
    };
    let mut s = Select::new(&from);
    s.eq("m.id", &q.id);
    s.eq("m.topic_id", &q.topic_id);
    s.eq("m.scope_key", &q.scope_key);
    s.eq("m.project", &q.project);
    s.eq("m.status", &q.status);
    if q.topic_key.as_deref() == Some(crate::domain::UNCLASSIFIED_TOPIC_KEY) {
        s.sql.push_str(" AND m.topic_id IS NULL");
    } else if let Some(key) = &q.topic_key {
        let p = s.bind(key.clone());
        s.sql.push_str(&format!(" AND coalesce(t.topic_key,legacy_topic_key(
            CASE WHEN json_type(m.metadata,'$.topic_key')='text' THEN json_extract(m.metadata,'$.topic_key') END,m.scope_key)) = {p}"));
    }
    if !q.include_inactive {
        s.sql
            .push_str(" AND m.status='active' AND m.invalid_at IS NULL");
    }
    s.page(
        db,
        "m.updated_at DESC, m.id DESC",
        q.limit,
        rows::prompt_memory,
    )
}

fn sources(db: &Connection, q: &PromptMemorySourceReadQuery) -> Result<Vec<PromptMemorySource>> {
    let mut s = Select::new("SELECT * FROM prompt_memory_sources");
    s.list("prompt_memory_id", &q.prompt_memory_ids)?;
    s.eq("prompt_memory_id", &q.prompt_memory_id);
    s.eq("prompt_run_id", &q.prompt_run_id);
    s.eq("project", &q.project);
    s.eq("relation_role", &q.relation_role);
    s.page(
        db,
        "created_at DESC, id DESC",
        q.limit,
        rows::prompt_memory_source,
    )
}

fn runs(db: &Connection, q: &PromptRunReadQuery, recall: bool) -> Result<Vec<PromptRun>> {
    let projection = if recall {
        "SELECT r.id,r.prompt_memory_id,r.source,r.session_id,r.project,r.request_text,
         CASE WHEN r.response_summary IS NULL THEN r.response_text ELSE NULL END AS response_text,
         r.response_summary,r.feedback,r.outcome,r.duration_seconds,r.memory_extracted_at,r.created_at,
         json_object('tool_call_count',max(
            CASE WHEN json_type(r.metadata,'$.tool_call_count')='integer'
                THEN max(json_extract(r.metadata,'$.tool_call_count'),0) ELSE 0 END,
            CASE WHEN json_type(r.metadata,'$.tool_calls')='array'
                THEN json_array_length(r.metadata,'$.tool_calls') ELSE 0 END)) AS metadata
         FROM prompt_runs r"
    } else {
        "SELECT r.* FROM prompt_runs r"
    };
    let mut s = Select::new(projection);
    s.list("r.id", &q.ids)?;
    s.eq("r.id", &q.id);
    if let Some(id) = q.prompt_memory_id.as_ref().filter(|v| !v.is_empty()) {
        let p = s.bind(id.clone());
        s.sql.push_str(&format!(
            " AND (r.prompt_memory_id={p} OR EXISTS (SELECT 1 FROM prompt_memory_sources s
            WHERE s.prompt_run_id=r.id AND s.prompt_memory_id={p}))"
        ));
    }
    s.eq("r.project", &q.project);
    s.eq("r.session_id", &q.session_id);
    s.eq("r.source", &q.source);
    s.eq("r.outcome", &q.outcome);
    if let (Some(at), Some(id)) = (&q.before_created_at, &q.before_id) {
        if !at.is_empty() && !id.is_empty() {
            // The public cursor has always used a UTC+8 wall clock.
            let at = s.bind(timestamp(parse_mysql_datetime_from_east8(at)?));
            let id = s.bind(id.clone());
            s.sql
                .push_str(&format!(" AND (r.created_at,r.id) < ({at},{id})"));
        }
    }
    let order = if q.order == "oldest" {
        "r.created_at, r.id"
    } else {
        "r.created_at DESC, r.id DESC"
    };
    s.page(db, order, q.limit, rows::prompt_run)
}

fn tags(db: &Connection, q: &PromptRunTagReadQuery) -> Result<Vec<PromptRunTag>> {
    let mut s = Select::new("SELECT * FROM prompt_run_tags");
    s.list("prompt_run_id", &q.prompt_run_ids)?;
    s.eq("id", &q.id);
    s.eq("prompt_run_id", &q.prompt_run_id);
    s.eq("prompt_memory_id", &q.prompt_memory_id);
    s.eq("project", &q.project);
    s.eq("tag_type", &q.tag_type);
    s.eq("tag_value", &q.tag_value);
    s.eq("source", &q.source);
    s.eq("status", &q.status);
    s.page(
        db,
        "created_at DESC, id DESC",
        q.limit,
        rows::prompt_run_tag,
    )
}

fn like_pattern(term: &str) -> String {
    let mut pattern = String::from("%");
    for c in term.chars() {
        if matches!(c, '%' | '_' | '\\') {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern.push('%');
    pattern
}

fn recall(db: &Connection, q: &RecallMemoryQuery) -> Result<Vec<PromptMemory>> {
    let columns = rows::recall_memory_columns("m");
    let mut active = Select::new("SELECT id, project, updated_at FROM prompt_memories");
    active
        .sql
        .push_str(" AND status='active' AND invalid_at IS NULL");
    active.eq("project", &q.project);
    let mut sql = format!("WITH active AS ({}) ", active.sql);
    let id_filter = q
        .memory_id
        .as_ref()
        .map(|id| format!(" WHERE a.id={}", active.bind(id.clone())))
        .unwrap_or_default();
    let count = active.bind(limit(q.limit));
    if q.context_order {
        sql.push_str(&format!(
            "SELECT {columns} FROM active a JOIN prompt_memories m ON m.id=a.id
            {id_filter} ORDER BY a.updated_at DESC, a.id DESC LIMIT {count}"
        ));
    } else {
        sql.push_str(&format!(", recent AS (SELECT a.id FROM active a {id_filter} ORDER BY a.updated_at DESC,a.id DESC LIMIT {count})"));
        let mut candidates = "SELECT id FROM recent".to_string();
        if q.memory_id.is_none() && !q.search_terms.is_empty() {
            let patterns: Vec<_> = q
                .search_terms
                .iter()
                .filter(|s| !s.is_empty())
                .take(16)
                .map(|s| like_pattern(s))
                .collect();
            let terms = active.bind(serde_json::to_string(&patterns)?);
            let budget = active.bind(limit(q.keyword_limit()));
            sql.push_str(&format!(r", keyword_scores AS (SELECT a.id,a.project,a.updated_at,
                sum(CASE WHEN k.key=0 THEN 32 ELSE 1 END) AS match_score
                FROM active a JOIN prompt_memories m ON m.id=a.id
                LEFT JOIN memory_topics t ON t.id=m.topic_id AND t.project=m.project AND t.status='active'
                CROSS JOIN json_each({terms}) k
                WHERE m.title LIKE k.value ESCAPE '\' OR m.prompt LIKE k.value ESCAPE '\'
                    OR m.scope_key LIKE k.value ESCAPE '\' OR m.rationale LIKE k.value ESCAPE '\'
                    OR m.remark LIKE k.value ESCAPE '\' OR t.title LIKE k.value ESCAPE '\'
                    OR t.topic_key LIKE k.value ESCAPE '\'
                GROUP BY a.id), ranked_keywords AS (
                    SELECT id,updated_at,match_score,ROW_NUMBER() OVER (PARTITION BY project
                        ORDER BY match_score DESC,updated_at DESC,id DESC) AS project_rank FROM keyword_scores
                ), hits AS (SELECT id FROM ranked_keywords
                    ORDER BY project_rank,match_score DESC,updated_at DESC,id DESC LIMIT {budget})"));
            candidates.push_str(" UNION SELECT id FROM hits");
        }
        sql.push_str(&format!(
            " SELECT {columns} FROM ({candidates}) c JOIN active a ON c.id=a.id
            JOIN prompt_memories m ON m.id=a.id ORDER BY a.updated_at DESC,a.id DESC"
        ));
    }
    rows(db, &sql, params_from_iter(active.args), rows::prompt_memory)
}
