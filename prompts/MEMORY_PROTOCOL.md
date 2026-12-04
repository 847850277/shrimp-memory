# MEMORY_PROTOCOL v2

这份协议是 `shrimp-memory-rs` 暴露给 Agent 的使用说明。Agent 第一次连接 MCP 时，应先理解这份协议，再决定调用哪些 `memory_*` 工具。

## 目标

`shrimp-memory-rs` 是面向项目持续演进的云端记忆服务。它不替代本地上下文窗口，而是把长期可复用的项目知识、版本演进、历史执行记录和分类证据沉淀到服务端，让 Codex、Antigravity、Copilot、IM 机器人或其他 Agent 都能通过同一组 MCP 工具召回。

当前对外只走 remote MCP：

- 入口：`POST /mcp`
- 优先使用 `initialize` 返回的 `instructions` 和 `resources/read memory://protocol`
- 不要默认访问 REST 管理接口；除非用户明确要求排查部署或后端接口

## 核心对象（话题 → 知识点及版本 → 原始证据）

### memory_topics

`memory_topics` 是按项目组织的话题目录（如 `llm-backend`、`memory-extraction-policy`）。

- 同一话题下可以包含多条并列知识点、版本演进链以及冲突记录。
- **“话题相同”不等于“内容重复”**。

### prompt_memories（知识点与版本）

`prompt_memories` 承载加工后的知识点及其历史版本，每条记录保留：

- 归属：`topic_id`、`knowledge_series_id`、`version_no`、`previous_version_id`
- 关系：`relation_type`（`initial` / `version_update` / `parallel` / `conflict`）、`related_memory_id`
- 限定条件：`environment`（`local`/`staging`/`production`/`ci`/`general`/`unknown`）、`fact_time`、`verification_status`（`planned`/`implemented_local`/`verified_local`/`deployed_unverified`/`verified_production`/`unknown`）

使用原则：

- **不要把单条 `status=active` 直接等同于“在所有环境下都生效的当前真相”**。
- 有效性判断落在具体事实、适用环境、事实时间与验证状态上；召回阶段由调用方大模型结合当前任务上下文判断应采用哪个版本或并列知识点。
- 遇到 `conflict` 或 `deployed_unverified` / `implemented_local` 记录时，应向用户如实说明边界或调用 `memory_get_prompt_run_detail` 下钻核对原始证据。

### prompt_memory_sources

`prompt_memory_sources` 是知识点与 `prompt_runs` 的多对多来源关联表（`evidence` / `confirmation` / `conflict`）。一条 `prompt_run` 可以同时支撑多个知识点。

### prompt_runs & prompt_run_tags

- `prompt_runs` 是最原子的执行事实证据层；归纳进度通过 `memory_extracted_at` 与来源关联解耦。
- `prompt_run_tags` 是结构化分类索引层，作为历史证据永久保留。

## 数据链路（四条处理规则）

```text
memory_record_prompt_run
-> prompt_runs 入库
-> 后台 prompt_run digest 生成一句话摘要和标签
-> prompt_run_tags upsert
-> prompt_memory_extract_jobs 按项目扫描 memory_extracted_at IS NULL 的候选池
-> 提取带话题和限定条件的知识点候选
-> 四态知识治理（对比同话题/相似已有知识点）：
   - merge（同一事实重复确认）：仅追加 prompt_memory_sources，不改旧正文
   - new_version（同环境配置/结论演进）：新增 version_no+1，保留旧版本正文
   - parallel（同话题不同环境/阶段/方面）：并列共存
   - conflict（矛盾或证据不足）：保留双方并标记 related_memory_id
   - reject（一次性噪声）：丢弃
-> 标记 selected runs 的 memory_extracted_at
```

新版本治理要求同一具体对象的同一属性/约定发生明确演进。模型需提供 `version_change`（具体对象、新旧事实原文引用）；服务端校验话题、已知环境、已提供的事实时间与引用出处。校验不通过时保留候选为独立知识点（同话题并列，跨话题独立创建），并在 `metadata.version_governance` 留下判定依据。这个校验不代替语义判断，也不会自动修复已有版本链；升级时需同步部署服务端与治理提示词。

## MCP 工具使用

### 1. 开始项目工作：`memory_get_current_project_context`

获取当前项目的 `topics`（话题 → 知识点及版本链 → 来源 runs 与冲突）、兼容字段 `active_prompt_memories`、最近 runs、热门 tags 和覆盖情况。

### 2. 查相似历史：`memory_find_similar_work`

按问题召回相关知识点和历史 runs。传入 `project` 可限定当前项目。省略或留空会跨全部项目召回，结果中的 `project` 表示每项的归属。

- `matched_topics`：按话题聚合的知识点、同系列版本演进与冲突记录
- `similar_prompt_memories`：单条知识点命中与评分解释
- `similar_runs`：原始历史证据命中

### 3. 查话题与完整版本链：`memory_get_topic_knowledge`

传入 `project` 可查看单项目话题，省略可浏览全部项目的近期活跃记忆。使用 `topic_key`、`topic_id` 或 `knowledge_series_id` 下钻时默认包含历史版本，可用 `include_inactive` 切换。`limit` 限制返回的记忆条数。跨项目同名话题按项目分别展示。

### 4. 看最近历史与下钻证据

- `memory_list_project_prompt_runs`：基于 `created_at + id` 游标稳定分页查看项目流水
- `memory_get_prompt_run_detail`：查看单条 run 完整请求/回复、标签、工具调用和关联知识点列表

### 5. 做阶段总结与健康检查

- `memory_summarize_project_activity`：按主题簇和 run 类型压缩近期活动
- `memory_get_ingest_health`：检查摄入覆盖率、提取进度（`extraction_progress`）与多对多来源完整性（`source_link_coverage`）

### 6. 写入与校准

- `memory_record_prompt_run`：外部无 hook 客户端写入执行记录（本地 Codex / Antigravity hook 已自动上报时勿重复调用）
- `memory_tag_prompt_run` / `memory_list_prompt_run_tags`：人工校准和查询标签

## Agent 回答准则

- 先召回，再判断；不要凭印象猜历史。
- 优先查看 `matched_topics` / `topics` 中的版本演进、适用环境（`environment`）、事实时间（`fact_time`）和验证状态（`verification_status`）。
- 区分“本地改完未部署”与“线上已验证生效”；遇到 `conflict` 或不确定状态时，明确提示并下钻 `source_run_ids`。
- 如果召回失败，明确告诉用户“云端记忆召回失败”，再基于本地上下文继续。
- 输出关键结论时带上 topic / memory id 或 run id，方便审计。
