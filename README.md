<div align="center">

# 🦐 Shrimp Memory v1.0.1

### **Own Your Memory. Distill Your Daily Work into a Compounding Engineering Asset.**

> **数据归己，经验成林 —— 不用刻意整理，在每一次敲代码中无形炼化出最懂你的数字工程分身。**

[![Rust](https://img.shields.io/badge/Rust-1.89+-000000?logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![MCP](https://img.shields.io/badge/MCP-Streamable%20HTTP-2563EB)](https://modelcontextprotocol.io/)
[![Storage](https://img.shields.io/badge/Storage-SQLite%20%7C%20MySQL%208.4-059669)](#快速开始)
[![License: MIT](https://img.shields.io/badge/License-MIT-F59E0B.svg)](LICENSE)

**简体中文** | [English](README_EN.md)

[为什么做 Shrimp Memory](#-为什么做-shrimp-memory) ·
[核心架构](#memory-architecture) ·
[30 秒启动](#-快速开始) ·
[记忆控制台](#-可视化记忆控制台) ·
[MCP 与自动采集](#-mcp-协议与自动采集-hook) ·
[模型后端](#-模型后端配置)

</div>

---

## 💡 为什么做 Shrimp Memory？

大多数人和 AI 结对编程时，对话都在**一次性消耗**——聊了上万轮架构权衡、排障现场和踩坑结论，关掉窗口就散在风里；换一个模型或新开一个会话，一切又得从零解释。

**Shrimp Memory** 是一个 **Local-first / Self-hosted** 的 Rust 工程时态记忆服务：

- **日常干活即攒资产**：通过 Stop Hook 无感采集每一次 Codex / Antigravity 工程交互，后台静默提纯成可演进的**话题 → 完整知识卡片 → 原始 Run 证据**，不需要你刻意写文档或记笔记。
- **大模型是租来的算力，记忆树才是你带得走的资产**：所有原始对话、标签与知识演进树 **100% 落在你自己的本地单文件 SQLite 或自建 MySQL 中**。今天用 Codex、明天换 Claude / Gemini / 本地模型，新模型连上你的 `/mcp`，第一秒就继承你过去沉淀下来的全部工程上下文。
- **完整卡片原地演进**：同一知识点保留 ID，融合旧前提与新变化。revision_no 防止并发覆盖，metadata.history 保留最近 20 次完整旧快照，默认召回只使用当前正文。

---

<a id="memory-architecture"></a>

## 🌳 核心架构：Topic → Memory → Run

```mermaid
flowchart LR
    A[AI Agent] -->|Stop Hook / MCP| B[prompt_runs 原始证据]
    B -->|摘要与分类| C[prompt_run_tags]
    B --> D[完整 PromptMemory]
    C -->|独立归纳：create / merge / update_memory| D
    D -->|独立 Topic Worker| T[高层 Topic 目录]
    T --> R[话题 → 完整卡片 → 原始 Run 召回与控制台]
    D --> R
    R -->|按 run ID 查看完整记录| B
    R --> A
```

Topic 与 Memory 是一对多归类关系，Memory 与 Run 通过 `prompt_memory_sources` 多对多关联。未归类的 Memory 和未绑定的 Run 仍可独立召回；Run 详情保留已存储的原文、metadata 和工具调用。

**v1.0.0 的两条独立流水线**：第一条只从 runs + tags 提炼完整 `PromptMemory`，通过 `create` 新建、`merge` 追加证据、`update_memory` 沿用 ID 原地融合更新。`revision_no` 用于乐观锁，`metadata.history` 最多保留 20 份完整旧快照，默认召回使用当前正文。第二条由独立 [Topic Worker 提示词](prompts/prompt_memory_topic_refine.md) 对未归类的完整卡片提炼少量稳定的高层业务域，不修改正文、`updated_at` 或 `revision_no`。

`PROMPT_MEMORY_EXTRACT_CONCURRENCY` 控制跨项目并发，同项目始终互斥；`PROMPT_MEMORY_TOPIC_JOB_ENABLED`、`PROMPT_MEMORY_TOPIC_JOB_INTERVAL_SECONDS`、`PROMPT_MEMORY_TOPIC_JOB_BATCH_SIZE` 分别控制话题任务开关、间隔与批次。可选 `MCP_READ_ONLY=true` 仅开放查询工具并拒绝管理写入，后台 Worker 继续运行；接收 Hook 实时上报的生产服务保持 `false`。

Topic 层由两个独立 Worker 持续维护：Worker 1 使用 [初始归类提示词](prompts/prompt_memory_topic_refine.md)，默认每 30 秒仅处理 `topic_id IS NULL` 的活跃卡片。Worker 2 使用 [二次提炼提示词](prompts/prompt_memory_topic_consolidate.md)，默认每 120 秒按项目公平轮询，将已有提炼 Topic 与新增 Topic 及其全部活跃卡片共同审视；产物仍是普通 Topic。`PROMPT_MEMORY_TOPIC_CONSOLIDATE_JOB_ENABLED=true`、`PROMPT_MEMORY_TOPIC_CONSOLIDATE_JOB_INTERVAL_SECONDS=120`、`PROMPT_MEMORY_TOPIC_CONSOLIDATE_JOB_MIN_TOPICS=2` 独立控制二次提炼。少于最小话题数或状态指纹未变时不调用 LLM；no-op 也把审视指纹存入 `memory_topics.metadata`，重启后仍可跳过。新增话题、卡片或归属变化会自动触发下一轮。

二次提炼使用短编号 `1..N`，要求每张卡恰好覆盖一次；无效结果仅纠错重试一次，仍失败则不写入。目录完全相同只更新审视标记，否则在单事务内按快照 Topic ID 精确删除、创建并按 Memory ID 回填；保留复用键的确定性 ID 与创建时间，保留快照外新 Topic。两个 Topic Worker 共享项目互斥锁和全局 LLM 请求限流器，不修改卡片正文、版本、更新时间、元数据或 `prompt_memory_sources`，不新增或修改数据库表结构。

| 资产层级 | 保存的内容 | 解决什么问题 |
| --- | --- | --- |
| **Topic 话题** | 项目内按 `topic_key` 标识的模块、架构或长期议题 | 避免零散记忆无处归档，支持跨话题合并与归档追溯 |
| **Memory 完整卡片** | 独立完整正文、rationale/remark/scope_key、revision_no 与 updated_at | 沿用 ID 原地更新，保存有限审计历史 |
| **Source Runs 证据链** | 支撑知识点的原始请求、响应、一句话摘要、结果与标签（多对多关联） | 每条抽象结论都能一键钻取回真实代码现场与完整对话 |

> **召回排序原则**：参数化 SQL 历史关键词候选与近期窗口结合，run 另补命中记忆的来源，去重后统一排序。中文拆分连接词和问句边界并保留代码标识符；优先标题/请求直接涉及的问题、完整正文匹配及同段落多线索覆盖，降低单一通用词和零散提及的影响。话题等信息辅助匹配，完整话题名精确查询保留导航优先。BM25 与本地词向量只融合排名，不请求额外 LLM；接近同分时按活动时间排序，过滤弱相关尾部。候选读取请求和摘要，前几条命中再补原文；覆盖范围与失败警告见 `run_candidate_coverage`。

数据库相关超时共用 `DB_OPERATION_TIMEOUT=120s`：包括后台数据库操作、项目扫描/任务认领、MySQL 连接池等待与健康检查、SQLite 锁等待、召回来源查询及原文补查。原文补查整体预算同为 120 秒，超时会明确报告覆盖不完整。历史 Run 查询保留完整历史范围和请求/摘要匹配，复用评分结果；单项目跳过跨项目窗口排序，跨项目仍按项目交替选取。不新增数据库表或配置项。

---

## 🖥️ 可视化记忆控制台

单个 Rust 二进制内置完整的 Web 知识卡片控制台（`/` 或 `/ui`），零前端构建依赖：按项目浏览高层话题与完整卡片，展开原始对话与标签，校准状态和备注，迁移卡片或合并话题。尚未归类的卡片在“待归类”中正常展示与召回。

| JSON 接口 | 用途 |
| --- | --- |
| `GET /api/v1/projects` | 各项目的激活话题数、激活记忆数、总运行数与待提取运行数 |
| `GET /api/v1/projects/{project}/tree?include_inactive=true&q=...` | 完整项目话题和记忆卡片，支持当前正文搜索 |
| `GET /api/v1/runs/{run_id}` | 查看单条原始请求、响应、摘要与标签 |
| `POST /api/v1/memories/{memory_id}/curate` | 校准单条记忆（状态、备注、迁移话题） |
| `POST /api/v1/topics/merge` | 合并同项目多个话题及其全部关联记忆，归档来源并保留原因 |

- **访问控制**：设置 `ADMIN_TOKEN` 后，JSON 写接口与两个 MCP 治理工具均要求 `Authorization: Bearer <token>` 或 `X-Admin-Token`（控制台右上角输入后保存在当前标签页 `sessionStorage`）。
- **公网部署安全**：`ADMIN_TOKEN` 仅保护写接口；若通过公网反代暴露 `/ui` 与 `/api/v1/`，建议在反代层启用认证（如 Nginx Basic Auth）或通过 `ssh -N -L` 隧道访问只读接口。

---

## ⚡ 快速开始

一份代码同时支持 **零依赖本机 SQLite** 和 **云端多端共享 MySQL 8.4**，所有上层 MCP、后台归纳与 Web 控制台行为完全一致。

### 方式一：零依赖本地单机模式（SQLite，30 秒启动）

SQLite 通过 `rusqlite (bundled)` 静态编入二进制，运行时**无需安装 Docker、MySQL 或任何数据库客户端**（源码首次编译需 Rust 工具链与 C 编译器）：

```bash
cp .env.example .env
# 编辑 .env，填写 OPENAI_API_KEY 和 OPENAI_MODEL（本机 Ollama / vLLM 可留空 API_KEY）
cargo run -p shrimp-memory
```

- 打开记忆控制台：`http://127.0.0.1:7879/`
- MCP 接入地址：`http://127.0.0.1:7879/mcp`
- 数据默认落盘到 `~/.shrimp-memory/memory.db`（WAL 模式，自动创建目录与表结构；支持 `SQLITE_PATH` / `SQLITE_URL` 自定义路径，或 `:memory:` 临时运行）。
- **向后兼容策略**：未显式设置 `STORAGE_BACKEND` 时，优先识别已有 `MYSQL_URL`，其次 `POSTGRES_URL`（驱动预留），两者均为空时自动启用本地 SQLite。

### 方式二：Docker Compose + MySQL 8.4 云端多端同步

需要多台设备共享同一份工程记忆树时，使用根目录 [compose.yaml](compose.yaml) 一键拉起 MySQL 8.4 + Rust 服务（需 Docker Compose v2.23.1+）：

```bash
cp .env.example .env
# 编辑 .env，填入模型配置（首次启动前可选设 QUICKSTART_MYSQL_PASSWORD）
docker compose up -d
```

- 端口默认仅绑定宿主机 `127.0.0.1:7879`，数据库仅在 Compose 内网可达。
- 多台开发机通过 SSH 隧道安全共享同一云端记忆库：
  ```bash
  ssh -N -L 7879:127.0.0.1:7879 user@cloud-host
  ```
  随后各设备的 MCP 客户端统一指向 `http://127.0.0.1:7879/mcp` 即可。

`prompt_memories` 仅保留 15 列：原生知识卡片字段加 `topic_id`、`revision_no`。记忆标题支持 500 个字符，`scope_key` 支持 200 个字符；SQLite 与 MySQL 共用写入校验。已有库可以保留停用的旧列或表，启动不会删除它们，也不清理历史快照或重置提炼进度。

### 方式三：连接已有外部 MySQL（独立 Docker 部署）

已有独立 MySQL 8.x 时，使用 `deploy/server/` 独立部署：

```bash
cd deploy/server
cp server.env.example server.env
# 编辑 server.env，填入 MYSQL_URL、ADMIN_TOKEN 与模型配置
sh start.sh
```

升级已有部署时，先停止旧服务/容器以释放端口，再启动统一命名的 `shrimp-memory` 服务；保留原有环境配置和数据库。

- MySQL 启动和手动建表共用编译进服务的 [docs/schema.mysql.sql](docs/schema.mysql.sql)。启动时先检查 7 张业务表。表已齐全时只读查询表名，不执行 DDL。缺表时，服务在独立连接上加锁并复查，只对仍缺失的表执行 `CREATE TABLE IF NOT EXISTS`。仅在需要建表时，服务账号才需要 `CREATE` 权限，无需 `ALTER` 权限。
- 手动初始化时先选定数据库，再执行同一份脚本（脚本不创建或切换数据库）：
  ```bash
  mysql --default-character-set=utf8mb4 -u your_mysql_user -p shrimp_memory < docs/schema.mysql.sql
  ```
- SQLite 启动时执行 [schema.sql](server/src/storage/sqlite/schema.sql)，用 `CREATE TABLE IF NOT EXISTS` 和 `CREATE [UNIQUE] INDEX IF NOT EXISTS` 创建缺失的表和索引。
- MySQL 和 SQLite 启动时都不会执行 `ALTER TABLE` 升级已有表。升级旧库前，请先备份，对照相应的建表定义检查差异，并在启动新版本前手动完成必要的结构变更。
- `prompt_memory_extract_jobs` 的建表定义已包含可空列 `selected_run_ids`（MySQL 为 `JSON`，SQLite 为 `TEXT`）。旧表缺少此列时需手动添加。该列保存任务成功时经匹配和治理后最终采用的 run UUID 集合，`pool_run_ids` 则保存全部候选。未成功任务和无法还原选择结果的历史任务保留 `NULL`。
- 服务默认仅绑定 `127.0.0.1:7879`；需对外暴露时在 `server.env` 显式设 `SERVER_BIND_HOST=0.0.0.0`。

### Docker 数据库探活与恢复

两种 Compose 部署都继承镜像的 `HEALTHCHECK`。服务启动完成后每 30 秒通过应用使用的数据库连接执行一次 `SELECT 1`。MySQL 从业务连接池取连接到查询完成共限时 10 秒。容器内的 `GET /health/db` 只读最近的结果，成功返回 200，失败、尚无结果或结果超过 60 秒返回 503。

Docker 连续 3 次检查失败会标记 `unhealthy`，启动宽限期为 120 秒。服务独立统计连续失败次数，成功一次就清零。连续 6 次失败时，服务记录错误并退出，由 Compose 的 `restart: unless-stopped` 重新启动应用容器。MySQL 容器不受影响。只需观察时，将应用容器的环境变量 `SHRIMP_DB_WATCHDOG` 从镜像默认的 `restart` 改成 `observe`。直接运行二进制时默认关闭探活。

更新代码后，在所用的 Compose 目录运行 `docker compose up -d --build shrimp-memory`（独立部署使用 `docker compose --env-file server.env up -d --build shrimp-memory`）。用 `docker compose ps` 查看健康状态，通过 `docker compose logs --timestamps --tail 100 shrimp-memory` 检查失败次数和 MySQL 连接池状态。

---

## 🤖 模型后端配置

摘要、打标签、记忆归纳与独立 Topic 提炼共用同一个 LLM 后端及进程级限流（默认 `LLM_MAX_RPM=20`、`LLM_MAX_CONCURRENCY=1`，遇 429 自动全局冷却并交回持久化 job 延后重试）。

### 默认：OpenAI 兼容 Chat Completions（推荐）

支持所有标准 OpenAI Chat Completions 供应商及本机推理引擎：

```dotenv
PROMPT_RUN_DIGEST_BACKEND=openai
OPENAI_BASE_URL=https://api.deepseek.com/chat/completions
OPENAI_MODEL=deepseek-flash
OPENAI_API_KEY=YOUR_API_KEY
```

| 供应商 / 引擎 | `OPENAI_BASE_URL` | `OPENAI_MODEL` 示例 | 说明 |
| --- | --- | --- | --- |
| **DeepSeek 官方** | `https://api.deepseek.com/chat/completions` | `deepseek-flash` | [DeepSeek Docs](https://api-docs.deepseek.com/) |
| **OpenAI** | `https://api.openai.com/v1`（默认） | `gpt-4o-mini` | [OpenAI Docs](https://developers.openai.com/api/docs/models/gpt-4o-mini) |
| **OpenRouter** | `https://openrouter.ai/api/v1` | `openai/gpt-4o-mini` | [OpenRouter Docs](https://openrouter.ai/openai/gpt-4o-mini/api) |
| **硅基流动** | `https://api.siliconflow.cn/v1` | 平台对话模型 ID | [SiliconFlow Docs](https://docs.siliconflow.cn/docs/userguide/quickstart) |
| **本地 Ollama** | `http://127.0.0.1:11434/v1` | `llama3.2` 等本地模型 | `OPENAI_API_KEY=` 可留空；Docker 内用 `host.docker.internal` |
| **本地 vLLM** | `http://127.0.0.1:8000/v1` | vLLM 服务模型名 | `OPENAI_API_KEY=` 可留空 |

> 可选参数：`OPENAI_MAX_TOKENS=32768`、`OPENAI_TEMPERATURE=0.1`、`OPENAI_TIMEOUT_SECONDS=120`（全部支持 `OPENAI_LLM_*` 别名）。仅记录原始对话不做自动归纳时，设置 `PROMPT_RUN_DIGEST_BACKEND=disabled`。

记忆提炼和融合共用所选 provider 的现有 `*_MAX_TOKENS` 配置，默认输出预算为 32768，不另设记忆专用配置。已有 `.env` 的显式值仍优先，升级时请同步调整原来的 8192。每轮最多可选择本批全部有效来源，先核对同一具体中心点再归纳；不要求逐句引文。来源编号、项目边界与正文预算由程序检查，完整流程见 [MEMORY_PROTOCOL](prompts/MEMORY_PROTOCOL.md#自动归纳)。输出截断会记录 `finish_reason` 和可用的 token 用量，在原有重试中处理，未完成结果不会入库。

<details>
<summary><strong>展开查看：Vertex AI（DeepSeek MaaS / Gemini）与 AI Ping 后端配置</strong></summary>

#### Vertex AI（绑定服务账号的 Google Cloud API Key）

通过 `x-goog-api-key` 请求头认证，无需安装 `gcloud` 或挂载 ADC 文件。先在 GCP 项目启用 `aiplatform.googleapis.com`、为服务账号授予 `roles/aiplatform.user` 并创建受限于 `aiplatform.googleapis.com` 的 authorization key：

```dotenv
PROMPT_RUN_DIGEST_BACKEND=vertex
VERTEX_API_KEY=YOUR_VERTEX_API_KEY
VERTEX_PROJECT_ID=YOUR_GCP_PROJECT_ID
VERTEX_LOCATION=global
VERTEX_LLM_MODEL=deepseek-ai/deepseek-v4.1-flash-maas
VERTEX_LLM_MAX_TOKENS=32768
VERTEX_LLM_TEMPERATURE=0.1
VERTEX_LLM_TIMEOUT_SECONDS=120
```

- DeepSeek V4.1 Flash 填 `deepseek-ai/deepseek-v4.1-flash-maas`（`VERTEX_LOCATION=global`）；Gemini 填 `gemini-…` 或 `google/gemini-…`。

#### AI Ping

```dotenv
PROMPT_RUN_DIGEST_BACKEND=aiping
AIPING_API_KEY=YOUR_AIPING_API_KEY
AIPING_LLM_BASE_URL=https://aiping.cn/api
AIPING_LLM_MODEL=DeepSeek-V4-Flash
AIPING_LLM_MAX_TOKENS=32768
AIPING_LLM_TEMPERATURE=0.1
AIPING_LLM_TIMEOUT_SECONDS=360
```

</details>

---

## 🔌 MCP 协议与自动采集 Hook

### 1. Remote MCP 工具面（`POST /mcp`）

服务实现标准 Streamable HTTP MCP，支持 `initialize` / `ping` / `resources/list` / `resources/read`（`memory://protocol`）/ `tools/list` / `tools/call`，并在握手 `initialize.instructions` 中自动下发完整 [MEMORY_PROTOCOL.md](prompts/MEMORY_PROTOCOL.md)。

| 工具名 | 作用 |
| --- | --- |
| `memory_record_prompt_run` | 记录一轮真实交互（同步落库，后台异步补写摘要与标签） |
| `memory_get_current_project_context` | 汇总当前项目活跃记忆、近期运行与高频标签 |
| `memory_find_similar_work` | 按 `query` 召回记忆与相似历史 run；**省略 `project` 即跨全部项目全历史检索** |
| `memory_get_topic_knowledge` | 浏览话题与完整知识卡片，支持按 `topic_id` / `topic_key` 下钻，**`project` 可选** |
| `memory_summarize_project_activity` | 按主题簇与类型压缩输出近期项目活动摘要 |
| `memory_get_ingest_health` | 检查近期 run 的摄入完整性、摘要/标签覆盖率与记忆绑定率 |
| `memory_list_project_prompt_runs` / `memory_get_prompt_run_detail` | 分页列出流水；按 run ID 查看完整已存储请求/回复、metadata、工具调用与耗时详情 |
| `memory_tag_prompt_run` / `memory_list_prompt_run_tags` | 人工校准、查询或覆写结构化标签 |
| `memory_curate_prompt_memory` / `memory_merge_topics` | 校准单条记忆生命周期与合并话题（受 `ADMIN_TOKEN` 保护） |

### 2. 编译并安装采集 CLI（`shrimp-memory-bin`）

```bash
cargo build --release -p shrimp-memory-bin
install -m 755 target/release/shrimp-memory-bin ~/.cargo/bin/shrimp-memory-bin
```

> 两个 Stop hook 默认安全上报到本机 `http://127.0.0.1:7879/mcp`。连接自建远端服务时，显式设置环境变量 `SHRIMP_MEMORY_MCP_URL=https://your-shrimp-memory.example.com/mcp`。

### 3. 接入 Antigravity / Codex

**Antigravity MCP 配置**（`~/.gemini/config/mcp_config.json`，或运行 `agy mcp add shrimpMemory "http://127.0.0.1:7879/mcp?inline_structured=1"`）：

```json
{
  "mcpServers": {
    "shrimpMemory": {
      "url": "http://127.0.0.1:7879/mcp?inline_structured=1"
    }
  }
}
```

**Antigravity Stop Hook**（`~/.gemini/config/hooks.json`）：

```json
{
  "shrimp-memory-recorder": {
    "Stop": [
      {
        "type": "command",
        "command": "~/.cargo/bin/shrimp-memory-bin antigravity-stop-hook",
        "timeout": 45
      }
    ]
  }
}
```

**Codex** 在 `~/.codex/config.toml` 配置 `[mcp_servers.shrimpMemory]` 指向 `http://127.0.0.1:7879/mcp`，并在 Stop hook 调用 `~/.cargo/bin/shrimp-memory-bin stop-record-prompt-run-hook`。

<details>
<summary><strong>展开查看：Hook 采集细节、耗时精度与后台任务机制</strong></summary>

- **Codex Stop Hook**：按 `turn_id` 精确匹配会话 transcript，跳过客户端生成输入建议等无 transcript 的内部临时触发；去重状态与诊断日志位于 `~/.codex/log/stop_record_prompt_run.log`。
- **Antigravity Stop Hook**：解析 camelCase Stop payload，优先读取同目录 `transcript_full.jsonl` 保留完整工具调用；自动跳过 `fullyIdle=false` 的中途暂停事件，默认忽略带 `parentConversationId` 的子智能体会话（`SHRIMP_MEMORY_RECORD_SUBAGENTS=true` 可开启）；内置 4 次退避重试与短连接隔离；日志位于 `~/.gemini/antigravity/log/stop_record_prompt_run.log`。
- **毫秒级耗时统计**：`prompt_runs.duration_seconds` 使用 `DECIMAL(12,3)`（Rust 侧全链路 `BigDecimal`，不经 `f64`），精确记录本轮请求开始到最终响应完成的总耗时。
- **8 MiB 请求体上限**：MCP JSON 请求体上限 8 MiB，超限返回 `413 Payload Too Large`。
- **提示词热定制**：摘要分类提示词位于 [prompts/prompt_run_digest.md](prompts/prompt_run_digest.md)，记忆提取与去重提示词位于 [prompts/prompt_memory_extract.md](prompts/prompt_memory_extract.md) 与 [prompts/prompt_memory_dedup.md](prompts/prompt_memory_dedup.md)，调整标准无需改 Rust 代码。
- **后台兜底与归纳调度**：
  - `PROMPT_RUN_DIGEST_JOB_*`：定期扫描漏打标的 `prompt_runs` 并通过租约与重试状态机补齐。
  - `PROMPT_MEMORY_EXTRACT_JOB_*`：默认每 10 分钟轮转扫描已达归纳门槛（默认 ≥ 3 条未绑定且已打标 run）的项目；开启 `PROMPT_MEMORY_EXTRACT_JOB_FULL_SWEEP=true` 可连续追平历史存量，扫空后零 LLM 调用。
  - `PROMPT_RUN_LOG_MODE`：`compact`（默认常态精简日志）或 `full`（临时排查打印完整 payload）。

</details>

---

## 📁 仓库结构

```text
shrimp-memory/
├── server/                 # Rust 服务端（Salvo HTTP + MCP + Web 控制台 + SQLite/MySQL 存储与后台 Worker）
├── bin/                    # 客户端采集 CLI（Codex / Antigravity Stop Hook）
├── prompts/                # MCP 协议说明书与摘要 / 提取 / 去重 / Topic 提炼系统提示词
├── docs/
│   └── schema.mysql.sql    # MySQL 7 表唯一建表定义，手动初始化与服务启动共用
├── deploy/server/          # 独立外部 MySQL 生产部署配置与 Dockerfile
├── compose.yaml            # 根目录一键 Docker Compose (MySQL 8.4 + Server)
└── LICENSE                 # MIT License
```

## 📄 License

本项目基于 [MIT License](LICENSE) 开源。
