CREATE TABLE IF NOT EXISTS memory_topics (
    id TEXT COLLATE NOCASE NOT NULL PRIMARY KEY,
    project TEXT COLLATE NOCASE NOT NULL,
    topic_key TEXT COLLATE NOCASE NOT NULL,
    title TEXT COLLATE NOCASE NOT NULL,
    description TEXT,
    status TEXT COLLATE NOCASE NOT NULL DEFAULT 'active',
    metadata TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f', 'now') || '000')
);

CREATE TABLE IF NOT EXISTS prompt_memory_extract_cluster_freezes (
    id TEXT COLLATE NOCASE NOT NULL PRIMARY KEY,
    project TEXT COLLATE NOCASE NOT NULL,
    cluster_fingerprint TEXT COLLATE NOCASE NOT NULL,
    source_pool_fingerprint TEXT COLLATE NOCASE NOT NULL,
    frozen_run_ids TEXT NOT NULL,
    reason_type TEXT COLLATE NOCASE NOT NULL,
    reason TEXT,
    status TEXT COLLATE NOCASE NOT NULL DEFAULT 'active',
    next_retry_at TEXT NOT NULL,
    metadata TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f', 'now') || '000')
);

CREATE TABLE IF NOT EXISTS prompt_memory_extract_jobs (
    id TEXT COLLATE NOCASE NOT NULL PRIMARY KEY,
    project TEXT COLLATE NOCASE NOT NULL,
    pool_fingerprint TEXT COLLATE NOCASE NOT NULL,
    pool_run_ids TEXT NOT NULL,
    pool_start_created_at TEXT NOT NULL,
    pool_end_created_at TEXT NOT NULL,
    status TEXT COLLATE NOCASE NOT NULL DEFAULT 'pending',
    attempt_count INTEGER NOT NULL DEFAULT 0,
    max_attempts INTEGER NOT NULL DEFAULT 6,
    next_retry_at TEXT NOT NULL,
    locked_at TEXT,
    locked_by TEXT COLLATE NOCASE,
    skip_reason TEXT,
    last_error TEXT,
    result_prompt_memory_id TEXT COLLATE NOCASE,
    result_type TEXT COLLATE NOCASE,
    metadata TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f', 'now') || '000')
);

CREATE TABLE IF NOT EXISTS prompt_memories (
    id TEXT COLLATE NOCASE NOT NULL PRIMARY KEY,
    topic_id TEXT COLLATE NOCASE,
    knowledge_series_id TEXT COLLATE NOCASE,
    version_no INTEGER NOT NULL DEFAULT 1,
    previous_version_id TEXT COLLATE NOCASE,
    relation_type TEXT COLLATE NOCASE NOT NULL DEFAULT 'initial',
    related_memory_id TEXT COLLATE NOCASE,
    environment TEXT COLLATE NOCASE,
    fact_time TEXT,
    verification_status TEXT COLLATE NOCASE NOT NULL DEFAULT 'unknown',
    scope_key TEXT COLLATE NOCASE NOT NULL,
    project TEXT COLLATE NOCASE,
    title TEXT COLLATE NOCASE NOT NULL,
    prompt TEXT NOT NULL,
    rationale TEXT,
    remark TEXT,
    status TEXT COLLATE NOCASE NOT NULL DEFAULT 'active',
    invalid_at TEXT,
    superseded_by TEXT COLLATE NOCASE,
    metadata TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f', 'now') || '000')
);

CREATE TABLE IF NOT EXISTS prompt_memory_sources (
    id TEXT COLLATE NOCASE NOT NULL PRIMARY KEY,
    prompt_memory_id TEXT COLLATE NOCASE NOT NULL,
    prompt_run_id TEXT COLLATE NOCASE NOT NULL,
    project TEXT COLLATE NOCASE,
    relation_role TEXT COLLATE NOCASE NOT NULL DEFAULT 'evidence',
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS prompt_run_digest_jobs (
    id TEXT COLLATE NOCASE NOT NULL PRIMARY KEY,
    prompt_run_id TEXT COLLATE NOCASE NOT NULL,
    project TEXT COLLATE NOCASE,
    prompt_memory_id TEXT COLLATE NOCASE,
    status TEXT COLLATE NOCASE NOT NULL DEFAULT 'pending',
    attempt_count INTEGER NOT NULL DEFAULT 0,
    max_attempts INTEGER NOT NULL DEFAULT 6,
    next_retry_at TEXT NOT NULL,
    locked_at TEXT,
    locked_by TEXT COLLATE NOCASE,
    last_error TEXT,
    generated_by TEXT COLLATE NOCASE NOT NULL DEFAULT 'digest_backfill',
    metadata TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f', 'now') || '000')
);

CREATE TABLE IF NOT EXISTS prompt_runs (
    id TEXT COLLATE NOCASE NOT NULL PRIMARY KEY,
    prompt_memory_id TEXT COLLATE NOCASE,
    source TEXT COLLATE NOCASE NOT NULL,
    session_id TEXT COLLATE NOCASE,
    project TEXT COLLATE NOCASE,
    request_text TEXT NOT NULL,
    response_text TEXT,
    response_summary TEXT,
    feedback TEXT,
    outcome TEXT COLLATE NOCASE,
    duration_seconds TEXT,
    metadata TEXT NOT NULL,
    memory_extracted_at TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f', 'now') || '000')
);

CREATE TABLE IF NOT EXISTS prompt_run_tags (
    id TEXT COLLATE NOCASE NOT NULL PRIMARY KEY,
    prompt_run_id TEXT COLLATE NOCASE NOT NULL,
    prompt_memory_id TEXT COLLATE NOCASE,
    project TEXT COLLATE NOCASE,
    tag_type TEXT COLLATE NOCASE NOT NULL,
    tag_value TEXT COLLATE NOCASE NOT NULL,
    label TEXT COLLATE NOCASE,
    source TEXT COLLATE NOCASE NOT NULL,
    confidence REAL,
    evidence TEXT,
    status TEXT COLLATE NOCASE NOT NULL DEFAULT 'active',
    metadata TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f', 'now') || '000')
);

CREATE INDEX IF NOT EXISTS idx_memory_topics_project_updated ON memory_topics (project, updated_at);
CREATE INDEX IF NOT EXISTS idx_prompt_memories_project_status_created_at ON prompt_memories (project, status, created_at);
CREATE INDEX IF NOT EXISTS idx_prompt_memories_project_topic_created ON prompt_memories (project, topic_id, created_at);
CREATE INDEX IF NOT EXISTS idx_prompt_memories_series_version ON prompt_memories (knowledge_series_id, version_no);
CREATE INDEX IF NOT EXISTS idx_prompt_memory_extract_cluster_freezes_fingerprint ON prompt_memory_extract_cluster_freezes (cluster_fingerprint);
CREATE INDEX IF NOT EXISTS idx_prompt_memory_extract_cluster_freezes_project_retry ON prompt_memory_extract_cluster_freezes (project, status, next_retry_at, created_at);
CREATE INDEX IF NOT EXISTS idx_prompt_memory_extract_jobs_fingerprint ON prompt_memory_extract_jobs (pool_fingerprint);
CREATE INDEX IF NOT EXISTS idx_prompt_memory_extract_jobs_project_status ON prompt_memory_extract_jobs (project, status, created_at);
CREATE INDEX IF NOT EXISTS idx_prompt_memory_extract_jobs_status_retry ON prompt_memory_extract_jobs (status, next_retry_at, created_at);
CREATE INDEX IF NOT EXISTS idx_prompt_memory_sources_project_memory ON prompt_memory_sources (project, prompt_memory_id);
CREATE INDEX IF NOT EXISTS idx_prompt_memory_sources_run ON prompt_memory_sources (prompt_run_id);
CREATE INDEX IF NOT EXISTS idx_prompt_run_digest_jobs_project_status ON prompt_run_digest_jobs (project, status, next_retry_at);
CREATE INDEX IF NOT EXISTS idx_prompt_run_digest_jobs_prompt_run ON prompt_run_digest_jobs (prompt_run_id);
CREATE INDEX IF NOT EXISTS idx_prompt_run_digest_jobs_status_retry ON prompt_run_digest_jobs (status, next_retry_at, created_at);
CREATE INDEX IF NOT EXISTS idx_prompt_run_tags_memory_type_value ON prompt_run_tags (prompt_memory_id, tag_type, tag_value, created_at);
CREATE INDEX IF NOT EXISTS idx_prompt_run_tags_project_type_value ON prompt_run_tags (project, tag_type, tag_value, created_at);
CREATE INDEX IF NOT EXISTS idx_prompt_run_tags_run_type ON prompt_run_tags (prompt_run_id, tag_type);
CREATE INDEX IF NOT EXISTS idx_prompt_run_tags_type_value_created_at ON prompt_run_tags (tag_type, tag_value, created_at);
CREATE INDEX IF NOT EXISTS idx_prompt_runs_project_extracted_created_at ON prompt_runs (project, memory_extracted_at, created_at, id);
CREATE INDEX IF NOT EXISTS idx_prompt_runs_prompt_memory_created_at ON prompt_runs (prompt_memory_id, created_at);
CREATE INDEX IF NOT EXISTS idx_prompt_runs_prompt_memory_project_created_at ON prompt_runs (prompt_memory_id, project, created_at);
CREATE INDEX IF NOT EXISTS idx_prompt_runs_session_created_at ON prompt_runs (session_id, created_at);
CREATE UNIQUE INDEX IF NOT EXISTS uk_memory_topics_project_key ON memory_topics (project, topic_key);
CREATE UNIQUE INDEX IF NOT EXISTS uk_prompt_memory_sources_memory_run ON prompt_memory_sources (prompt_memory_id, prompt_run_id);
