CREATE DATABASE IF NOT EXISTS shrimp_memory DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci;
USE shrimp_memory;

CREATE TABLE IF NOT EXISTS memory_topics (
    id VARCHAR(36) PRIMARY KEY COMMENT '话题主键（按 project + topic_key 确定性生成）',
    project VARCHAR(128) NOT NULL COMMENT '所属项目标识',
    topic_key VARCHAR(128) NOT NULL COMMENT '归一化话题标识',
    title VARCHAR(255) NOT NULL COMMENT '人类可读话题名称',
    description TEXT NULL COMMENT '话题范围说明',
    status VARCHAR(32) NOT NULL DEFAULT 'active' COMMENT '状态：active / archived',
    metadata JSON NOT NULL COMMENT '扩展元数据',
    created_at DATETIME(6) NOT NULL COMMENT '创建时间',
    updated_at DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6) ON UPDATE CURRENT_TIMESTAMP(6) COMMENT '更新时间',
    UNIQUE KEY uk_memory_topics_project_key (project, topic_key),
    KEY idx_memory_topics_project_updated (project, updated_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci COMMENT='记忆话题表';

CREATE TABLE IF NOT EXISTS prompt_memories (
    id VARCHAR(36) PRIMARY KEY COMMENT '提示记忆主键',
    topic_id VARCHAR(36) NULL COMMENT '归属话题主键（memory_topics.id）',
    knowledge_series_id VARCHAR(36) NULL COMMENT '知识点系列标识，同系列版本共用',
    version_no INT UNSIGNED NOT NULL DEFAULT 1 COMMENT '版本号，从 1 递增',
    previous_version_id VARCHAR(36) NULL COMMENT '前一版本知识点主键',
    relation_type VARCHAR(32) NOT NULL DEFAULT 'initial' COMMENT '关系类型：initial/version_update/parallel/conflict',
    related_memory_id VARCHAR(36) NULL COMMENT '关联或冲突知识点主键',
    environment VARCHAR(64) NULL COMMENT '适用环境：local/staging/production/ci/general/unknown',
    fact_time DATETIME(6) NULL COMMENT '事实发生时间',
    verification_status VARCHAR(32) NOT NULL DEFAULT 'unknown' COMMENT '验证状态：planned/implemented_local/verified_local/deployed_unverified/verified_production/unknown',
    scope_key VARCHAR(128) NOT NULL COMMENT '记忆作用域标识',
    project VARCHAR(128) NULL COMMENT '所属项目',
    title VARCHAR(255) NOT NULL COMMENT '标题',
    prompt MEDIUMTEXT NOT NULL COMMENT '提示词内容',
    rationale TEXT NULL COMMENT '记录原因',
    remark TEXT NULL COMMENT '备注',
    status VARCHAR(32) NOT NULL DEFAULT 'active' COMMENT '生命周期状态：active/deprecated/superseded/rejected',
    invalid_at DATETIME(6) NULL COMMENT '失效时间；为空表示当前仍有效',
    superseded_by VARCHAR(36) NULL COMMENT '替代它的新提示记忆主键',
    metadata JSON NOT NULL COMMENT '扩展元数据',
    created_at DATETIME(6) NOT NULL COMMENT '创建时间',
    updated_at DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6) ON UPDATE CURRENT_TIMESTAMP(6) COMMENT '更新时间',
    KEY idx_prompt_memories_project_topic_created (project, topic_id, created_at),
    KEY idx_prompt_memories_series_version (knowledge_series_id, version_no),
    KEY idx_prompt_memories_project_status_created_at (project, status, created_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci COMMENT='提示词记忆表（知识点与版本）';

CREATE TABLE IF NOT EXISTS prompt_memory_sources (
    id VARCHAR(36) PRIMARY KEY COMMENT '关联主键（按 memory_id + run_id 确定性生成）',
    prompt_memory_id VARCHAR(36) NOT NULL COMMENT '知识点主键',
    prompt_run_id VARCHAR(36) NOT NULL COMMENT '来源执行记录主键',
    project VARCHAR(128) NULL COMMENT '所属项目快照',
    relation_role VARCHAR(32) NOT NULL DEFAULT 'evidence' COMMENT '来源角色：evidence / confirmation / conflict',
    created_at DATETIME(6) NOT NULL COMMENT '关联创建时间',
    UNIQUE KEY uk_prompt_memory_sources_memory_run (prompt_memory_id, prompt_run_id),
    KEY idx_prompt_memory_sources_run (prompt_run_id),
    KEY idx_prompt_memory_sources_project_memory (project, prompt_memory_id)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci COMMENT='知识点与 prompt_run 多对多来源关联表';

CREATE TABLE IF NOT EXISTS prompt_runs (
    id VARCHAR(36) PRIMARY KEY COMMENT '执行记录主键',
    prompt_memory_id VARCHAR(36) NULL COMMENT '兼容主归属提示记忆主键（完整多对多关系见 prompt_memory_sources）',
    source VARCHAR(64) NOT NULL COMMENT '执行来源，例如 codex、mcp、idea',
    session_id VARCHAR(128) NULL COMMENT '所属会话 ID',
    project VARCHAR(128) NULL COMMENT '所属项目',
    request_text MEDIUMTEXT NOT NULL COMMENT '实际请求内容',
    response_text MEDIUMTEXT NULL COMMENT '模型回复内容',
    response_summary TEXT NULL COMMENT '回复摘要；启用 LLM digest 时会写入一句话上下文摘要',
    feedback TEXT NULL COMMENT '人工或系统反馈',
    outcome VARCHAR(64) NULL COMMENT '执行结果，例如 success、failed、partial',
    duration_seconds DECIMAL(12,3) NULL COMMENT '本轮请求开始到最终响应完成的总耗时，单位秒，精确到毫秒，包含工具执行和等待',
    metadata JSON NOT NULL COMMENT '扩展元数据，可包含 llm_digest_v1 分类卡片',
    memory_extracted_at DATETIME(6) NULL COMMENT '首次绑定知识点证据的时间',
    created_at DATETIME(6) NOT NULL COMMENT '创建时间',
    updated_at DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6) ON UPDATE CURRENT_TIMESTAMP(6) COMMENT '更新时间',
    KEY idx_prompt_runs_prompt_memory_created_at (prompt_memory_id, created_at),
    KEY idx_prompt_runs_prompt_memory_project_created_at (prompt_memory_id, project, created_at),
    KEY idx_prompt_runs_project_extracted_created_at (project, memory_extracted_at, created_at),
    KEY idx_prompt_runs_session_created_at (session_id, created_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci COMMENT='提示词执行记录表';

CREATE TABLE IF NOT EXISTS prompt_run_tags (
    id VARCHAR(36) PRIMARY KEY COMMENT '标签记录主键',
    prompt_run_id VARCHAR(36) NOT NULL COMMENT '被标记的提示词执行记录主键',
    prompt_memory_id VARCHAR(36) NULL COMMENT '分类时归属的提示记忆主键快照',
    project VARCHAR(128) NULL COMMENT '所属项目快照',
    tag_type VARCHAR(64) NOT NULL COMMENT '标签类型，例如 intent、area、topic、stage、decision_state、importance',
    tag_value VARCHAR(128) NOT NULL COMMENT '归一化标签值，例如 debugging、mcp、tagging_strategy、implementation、direction_chosen',
    label VARCHAR(255) NULL COMMENT '面向展示的人类可读标签名',
    source VARCHAR(32) NOT NULL COMMENT '标签来源，例如 rule、llm、human、system',
    confidence DECIMAL(5,4) NULL COMMENT '标签置信度',
    evidence TEXT NULL COMMENT '生成标签的依据摘要',
    status VARCHAR(32) NOT NULL DEFAULT 'active' COMMENT '标签状态，例如 active、rejected、superseded',
    metadata JSON NOT NULL COMMENT '扩展元数据，自动标签会记录 digest 版本、生成策略和一句话摘要',
    created_at DATETIME(6) NOT NULL COMMENT '创建时间',
    updated_at DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6) ON UPDATE CURRENT_TIMESTAMP(6) COMMENT '更新时间',
    KEY idx_prompt_run_tags_run_type (prompt_run_id, tag_type),
    KEY idx_prompt_run_tags_project_type_value (project, tag_type, tag_value, created_at),
    KEY idx_prompt_run_tags_memory_type_value (prompt_memory_id, tag_type, tag_value, created_at),
    KEY idx_prompt_run_tags_type_value_created_at (tag_type, tag_value, created_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci COMMENT='提示词执行记录分类标签表';

CREATE TABLE IF NOT EXISTS prompt_memory_extract_cluster_freezes (
    id VARCHAR(36) PRIMARY KEY COMMENT '冻结记录主键，按 cluster_fingerprint 确定性生成',
    project VARCHAR(128) NOT NULL COMMENT '所属项目',
    cluster_fingerprint VARCHAR(64) NOT NULL COMMENT '冻结主题簇指纹',
    source_pool_fingerprint VARCHAR(64) NOT NULL COMMENT '触发冻结的候选池指纹',
    frozen_run_ids JSON NOT NULL COMMENT '被冻结的小主题簇 prompt_run_id 列表',
    reason_type VARCHAR(64) NOT NULL COMMENT '冻结原因类型，例如 below_min_selected_runs',
    reason TEXT NULL COMMENT '冻结原因说明',
    status VARCHAR(32) NOT NULL DEFAULT 'active' COMMENT '冻结状态：active',
    next_retry_at DATETIME(6) NOT NULL COMMENT '冻结到期时间，到期后不再过滤这组 run',
    metadata JSON NOT NULL COMMENT '扩展元数据',
    created_at DATETIME(6) NOT NULL COMMENT '业务创建时间',
    updated_at DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6) ON UPDATE CURRENT_TIMESTAMP(6) COMMENT '更新时间',
    KEY idx_prompt_memory_extract_cluster_freezes_fingerprint (cluster_fingerprint),
    KEY idx_prompt_memory_extract_cluster_freezes_project_retry (project, status, next_retry_at, created_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci COMMENT='prompt_memory 自动归纳小主题簇冻结表';

CREATE TABLE IF NOT EXISTS prompt_memory_extract_jobs (
    id VARCHAR(36) PRIMARY KEY COMMENT 'job 主键，按 pool_fingerprint 确定性生成',
    project VARCHAR(128) NOT NULL COMMENT '所属项目',
    pool_fingerprint VARCHAR(64) NOT NULL COMMENT '候选池指纹',
    pool_run_ids JSON NOT NULL COMMENT '本次候选池包含的 prompt_run_id 列表',
    pool_start_created_at DATETIME(6) NOT NULL COMMENT '候选池最早 run 时间',
    pool_end_created_at DATETIME(6) NOT NULL COMMENT '候选池最晚 run 时间',
    status VARCHAR(32) NOT NULL DEFAULT 'pending' COMMENT '任务状态：pending/running/succeeded/skipped/failed/dead',
    attempt_count INT UNSIGNED NOT NULL DEFAULT 0 COMMENT 'job 级尝试次数',
    max_attempts INT UNSIGNED NOT NULL DEFAULT 6 COMMENT 'job 级最大尝试次数',
    next_retry_at DATETIME(6) NOT NULL COMMENT '下次可认领时间，仅对 pending、failed 和 backend_disabled 有效',
    locked_at DATETIME(6) NULL COMMENT '当前租约开始时间',
    locked_by VARCHAR(128) NULL COMMENT '当前处理该任务的 worker 标识',
    skip_reason TEXT NULL COMMENT 'LLM 判断跳过的原因',
    last_error TEXT NULL COMMENT '最近一次失败原因',
    result_prompt_memory_id VARCHAR(36) NULL COMMENT '成功 create/merge 后关联的 prompt_memory_id',
    result_type VARCHAR(32) NULL COMMENT '处理结果类型：create/new_version/parallel/conflict/merge/skip/backend_disabled',
    metadata JSON NOT NULL COMMENT '扩展元数据',
    created_at DATETIME(6) NOT NULL COMMENT '业务创建时间',
    updated_at DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6) ON UPDATE CURRENT_TIMESTAMP(6) COMMENT '更新时间',
    KEY idx_prompt_memory_extract_jobs_fingerprint (pool_fingerprint),
    KEY idx_prompt_memory_extract_jobs_status_retry (status, next_retry_at, created_at),
    KEY idx_prompt_memory_extract_jobs_project_status (project, status, created_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci COMMENT='prompt_memory 自动归纳候选池任务表';

CREATE TABLE IF NOT EXISTS prompt_run_digest_jobs (
    id VARCHAR(36) PRIMARY KEY COMMENT 'job 主键，按 prompt_run_id 确定性生成',
    prompt_run_id VARCHAR(36) NOT NULL COMMENT '需要生成 digest/tag 的 prompt_run',
    project VARCHAR(128) NULL COMMENT '所属项目快照',
    prompt_memory_id VARCHAR(36) NULL COMMENT '归属提示记忆快照',
    status VARCHAR(32) NOT NULL DEFAULT 'pending' COMMENT '任务状态：pending/running/succeeded/failed/dead',
    attempt_count INT UNSIGNED NOT NULL DEFAULT 0 COMMENT 'job 级尝试次数',
    max_attempts INT UNSIGNED NOT NULL DEFAULT 6 COMMENT 'job 级最大尝试次数',
    next_retry_at DATETIME(6) NOT NULL COMMENT '下次允许兜底 worker 认领的时间',
    locked_at DATETIME(6) NULL COMMENT '当前租约开始时间',
    locked_by VARCHAR(128) NULL COMMENT '当前处理该任务的 worker 标识',
    last_error TEXT NULL COMMENT '最近一次失败原因',
    generated_by VARCHAR(64) NOT NULL DEFAULT 'digest_backfill' COMMENT '触发来源，例如 save_prompt_run 或 digest_backfill',
    metadata JSON NOT NULL COMMENT '扩展元数据',
    created_at DATETIME(6) NOT NULL COMMENT '业务创建时间',
    updated_at DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6) ON UPDATE CURRENT_TIMESTAMP(6) COMMENT '更新时间',
    KEY idx_prompt_run_digest_jobs_status_retry (status, next_retry_at, created_at),
    KEY idx_prompt_run_digest_jobs_prompt_run (prompt_run_id),
    KEY idx_prompt_run_digest_jobs_project_status (project, status, next_retry_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci COMMENT='prompt_run digest/tag 生成兜底任务表';
