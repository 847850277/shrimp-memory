# MEMORY_PROTOCOL v2

这份协议是 `shrimp-memory-rs` 暴露给 Agent 的使用说明。Agent 第一次连接 MCP 时，应先理解这份协议，再决定调用哪些 `memory_*` 工具。

## 目标

`shrimp-memory-rs` 是面向项目持续演进的云端记忆服务。它不替代本地上下文窗口，而是把长期可复用的项目知识、知识更新、历史执行记录和分类证据沉淀到服务端，让 Codex、Antigravity、Copilot、IM 机器人或其他 Agent 都能通过同一组 MCP 工具召回。

当前对外只走 remote MCP：

- 入口：`POST /mcp`
- 优先使用 `initialize` 返回的 `instructions` 和 `resources/read memory://protocol`
- 不要默认访问 REST 管理接口；除非用户明确要求排查部署或后端接口

## 核心对象（Topic → 完整 Memory）

`memory_topics` 是按项目组织的话题目录。同一话题下可以有多张独立、完整的知识卡片；话题相同不代表内容重复。

每条 `prompt_memories` 是一张完整知识卡片，包含 title、prompt、rationale、remark、scope_key。同一知识点演进时沿用 ID 原地更新。`revision_no` 只用于并发控制；更新前的完整快照保留在 `metadata.history`，最多 20 条且默认不参与召回。卡片的活跃度按 `updated_at` 判断。

`active` 表示卡片可供召回；具体适用边界以正文和 remark 中明确记载的事实为准，有疑问时通过来源 run 核对。完整正文在召回结果的 `prompt` 字段中。

`prompt_memory_sources` 是卡片与原始 `prompt_runs` 的多对多证据关联，来源角色为 evidence、confirmation 或 update。`prompt_run_tags` 是分类索引，原始证据继续保留。

## 自动归纳

流水线一仅从 runs + tags 提炼记忆。Stage-1 从 digest 卡片按 16/8 滑窗选择 3~8 张同主题卡片，不读取话题目录、不生成话题归属。FULL_SWEEP 保持 O(N) 线性扫池与项目互斥并发。

Stage-2 按同项目的标题/正文相关度、scope_key、updated_at 选取 Top 12 完整卡片，不依赖 topic：

- create：没有可延续的卡片时新建独立完整卡片，初始 topic_id 为 NULL。
- merge：旧卡片已覆盖，只追加证据。
- update_memory：融合全部仍有效旧前提、细节和新变化，原地更新完整正文。事务内校验 revision_no、保存有限历史、追加来源并标记 runs/tags。
- reject / skip：证据不足或无长期用途。

同一机制演进优先 update_memory，重复事实走 merge。目标必须同项目；原地更新保留已有 topic_id。空正文与低于旧正文 50% 的异常缩水会被拒绝。

流水线二是独立的 Topic worker，只读取 active、未失效、topic_id 为 NULL 的完整记忆卡片，按项目每批最多 20 条（单条也及时处理）。模型查看该项目全部活跃话题及记忆数量，优先将相关卡片归入少量稳定的高层业务域。服务端安全绑定数据库真实 topic_id，不修改正文、updated_at 或 revision_no；异常与遗漏归属留待重试。重建话题目录只需重置 topic_id 并清空 memory_topics，无需重跑原始 runs。

尚未归类的记忆仍正常召回，统一显示在虚拟“待归类”组（topic_key=unclassified、topic_id=null），也可用此 key 下钻。

MCP_READ_ONLY=true 时仅公开和允许查询工具，所有 MCP 写调用及非 GET/HEAD 管理接口被拒绝。后台归纳不受此限制。生产接收 Hook 上报时应保留 MCP_READ_ONLY=false。

## MCP 工具使用

### 1. 开始项目工作：`memory_get_current_project_context`

获取当前项目的 `topics`（话题 → 完整 memories 卡片及来源 runs）、兼容字段 `active_prompt_memories`、最近 runs、热门 tags 和覆盖情况。

### 2. 查相似历史：`memory_find_similar_work`

按问题召回相关知识点和历史 runs。传入 `project` 可限定当前项目。省略或留空会跨全部项目召回，结果中的 `project` 表示每项的归属。

- `matched_topics`：按最佳命中相关度排序的话题与完整 memories 卡片
- `similar_prompt_memories`：单条知识点命中与评分解释
- `similar_runs`：原始历史证据命中

### 3. 查话题与完整知识卡片：`memory_get_topic_knowledge`

传入 `project` 可查看单项目话题，省略可浏览全部项目的近期活跃记忆。使用 `topic_key` 或 `topic_id` 下钻时可查看相应完整卡片，可用 `include_inactive` 切换。`limit` 限制返回的记忆条数。跨项目同名话题按项目分别展示。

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
- 优先查看 `matched_topics` / `topics` 中的完整记忆正文、备注与 `updated_at`；按语义相关度判断命中，结合更新时间了解知识演进。
- 区分“本地改完未部署”与“线上已验证生效”；遇到矛盾描述或不确定状态时，明确提示并下钻 `source_run_ids`。
- 如果召回失败，明确告诉用户“云端记忆召回失败”，再基于本地上下文继续。
- 输出关键结论时带上 topic / memory id 或 run id，方便审计。
