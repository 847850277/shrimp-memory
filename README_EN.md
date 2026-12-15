<div align="center">

# 🦐 Shrimp Memory v1.0.1

### **Own Your Memory. Distill Your Daily Work into a Compounding Engineering Asset.**

> **No manual note-taking required — every coding session silently compounds into complete, traceable memory cards that belongs 100% to you.**

[![Rust](https://img.shields.io/badge/Rust-1.89+-000000?logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![MCP](https://img.shields.io/badge/MCP-Streamable%20HTTP-2563EB)](https://modelcontextprotocol.io/)
[![Storage](https://img.shields.io/badge/Storage-SQLite%20%7C%20MySQL%208.4-059669)](#-quick-start)
[![License: MIT](https://img.shields.io/badge/License-MIT-F59E0B.svg)](LICENSE)

[简体中文](README.md) | **English**

[Why Shrimp Memory](#-why-shrimp-memory) ·
[Architecture](#memory-architecture) ·
[Quick Start](#-quick-start) ·
[Web Console](#-memory-console) ·
[MCP & Hooks](#-mcp-protocol--capture-hooks) ·
[LLM Backends](#-llm-backend-configuration)

</div>

---

## 💡 Why Shrimp Memory?

Most AI pair-programming sessions are **ephemeral**: thousands of turns of architectural trade-offs, debugging breakthroughs, and hard-won lessons vanish the moment you close the window. Switch models or start a fresh thread, and you are explaining your codebase from scratch again.

**Shrimp Memory** is a **local-first, self-hosted** temporal engineering memory server written in Rust:

- **Turn daily coding into compounding assets**: Stop hooks silently capture your Codex / Antigravity sessions, and background workers distill them into structured **Topics → Complete Memory Cards → Original Runs** without interrupting your flow.
- **Models are rented compute; your memory tree is the asset you keep**: Every transcript, structured tag, and complete memory lives **100% in your own single-file SQLite or self-hosted MySQL**. Whether you use Codex today, Claude or Gemini tomorrow, or a local model next month, pointing any MCP client at `/mcp` immediately inherits your engineering history.
- **Complete cards updated in place**: Each memory keeps its ID, integrates previous prerequisites with new facts, and uses revision_no for optimistic locking. The last 20 complete snapshots live in metadata.history and stay out of default recall.

---

<a id="memory-architecture"></a>

## 🌳 Architecture: Topic → Memory → Run

```mermaid
flowchart LR
    A[AI Agent] -->|Stop Hook / MCP| B[prompt_runs: raw evidence]
    B -->|Digest and tagging| C[prompt_run_tags]
    B --> D[Complete PromptMemory]
    C -->|Independent extraction: create / merge / update_memory| D
    D -->|Independent Topic Worker| T[High-level Topic catalog]
    T --> R[Topic → Complete cards → Original runs: recall and console]
    D --> R
    R -->|Full detail by run ID| B
    R --> A
```

Topic-to-Memory classification is one-to-many; Memory-to-Run evidence links are many-to-many through `prompt_memory_sources`. Unclassified memories and unbound runs remain independently retrievable. Run detail includes stored original text, metadata, and tool calls.

**v1.0.0 runs two independent pipelines.** The first extracts complete `PromptMemory` cards from runs and tags: `create` adds a card, `merge` attaches evidence, and `update_memory` integrates old prerequisites and new facts under the same ID. `revision_no` guards concurrent updates; `metadata.history` keeps at most 20 complete previous snapshots, excluded from default recall. The independent [Topic Worker](prompts/prompt_memory_topic_refine.md) organizes unclassified cards into a small set of stable business domains without changing their content, `updated_at`, or `revision_no`.

`PROMPT_MEMORY_EXTRACT_CONCURRENCY` controls concurrency across projects while each project remains mutually exclusive. Configure topic refinement with `PROMPT_MEMORY_TOPIC_JOB_ENABLED`, `PROMPT_MEMORY_TOPIC_JOB_INTERVAL_SECONDS`, and `PROMPT_MEMORY_TOPIC_JOB_BATCH_SIZE`. Optional `MCP_READ_ONLY=true` exposes only query tools and blocks management writes while workers continue; keep it `false` on production services receiving Hook uploads.

Two independent workers maintain the topic catalog. Worker 1 uses the [classification prompt](prompts/prompt_memory_topic_refine.md) every 30 seconds by default, processing only active cards with `topic_id IS NULL`. Worker 2 uses the [consolidation prompt](prompts/prompt_memory_topic_consolidate.md) every 120 seconds, reviewing projects in round-robin order with all their active topics and classified cards, including previously consolidated topics. Its output remains ordinary topics. Configure it independently with `PROMPT_MEMORY_TOPIC_CONSOLIDATE_JOB_ENABLED=true`, `PROMPT_MEMORY_TOPIC_CONSOLIDATE_JOB_INTERVAL_SECONDS=120`, and `PROMPT_MEMORY_TOPIC_CONSOLIDATE_JOB_MIN_TOPICS=2`. Fewer topics or an unchanged state fingerprint means zero LLM calls. Even a no-op persists its fingerprint in `memory_topics.metadata`, surviving restarts; new topics, cards, or bindings trigger another review.

Consolidation uses short card IDs `1..N` with exactly-once coverage validation and one corrective retry; repeated invalid output performs no writes. An identical catalog only updates the review marker. A changed catalog is rebuilt in one transaction using exact snapshot topic IDs and memory IDs, preserving deterministic IDs and creation times for reused keys as well as concurrent topics outside the snapshot. Both workers share a project mutex and the global LLM request gate. Card content, revisions, timestamps, metadata, and `prompt_memory_sources` remain untouched, with no new tables or schema changes.

| Layer | What It Stores | Problem It Solves |
| --- | --- | --- |
| **Topic** | Normalized module, subsystem, or long-running theme (`topic_key`) per project | Keeps knowledge organized; supports merging & archiving with audit reasons |
| **Memory Card** | Complete knowledge, qualifiers, revision_no and updated_at | Updates one stable ID and keeps a bounded audit trail |
| **Source Runs** | Original prompts, responses, one-line summaries, outcomes, and tags (many-to-many) | Lets you drill from any abstract memory straight back to the raw engineering turn |

> **Recall Ranking**: Candidates combine recent context and parameterized historical keyword hits; run candidates also include sources of matched memories and are deduplicated before ranking. Queries split Chinese conjunctions and question boundaries while preserving code identifiers. Titles/requests directly addressing the question and passages covering multiple clues outrank isolated mentions or a single generic word. Topics remain auxiliary except for exact whole-topic navigation. BM25 and local word vectors use rank fusion without extra LLM requests. Near-equal scores use activity time and weak tails are filtered. Run candidates load bounded requests/summaries; originals are fetched for leading results. `run_candidate_coverage` reports bounded coverage and lookup failures.

Database deadlines share `DB_OPERATION_TIMEOUT=120s`: worker database operations, project scans/job claims, MySQL pool acquisition and health checks, SQLite lock waits, and recall source/original lookups. Original-context enrichment also has a 120-second overall budget and reports incomplete coverage on timeout. Historical run search retains full-history request/summary matching and reuses computed scores; scoped queries skip cross-project window sorting while global queries retain project balancing. No new database tables or configuration settings are required.

---

## 🖥️ Memory Console

The single Rust binary embeds the memory console (`/` or `/ui`) with no frontend build step: browse topics and complete cards, inspect source runs, curate status and remarks, move cards, or merge topics. Unclassified cards remain available for recall and appear in the “Unclassified” group.

| JSON Endpoint | Purpose |
| --- | --- |
| `GET /api/v1/projects` | Active topics, active memories, total runs, and pending extraction counts per project |
| `GET /api/v1/projects/{project}/tree?include_inactive=true&q=...` | Project topics and complete cards; search matches current content |
| `GET /api/v1/runs/{run_id}` | Full request, response, summary, and structured tags for one source run |
| `POST /api/v1/memories/{memory_id}/curate` | Curate status, remark, or target topic |
| `POST /api/v1/topics/merge` | Merge multiple topics and all linked memories inside a project, archiving sources |

- **Write Protection**: Set `ADMIN_TOKEN` to require `Authorization: Bearer <token>` or `X-Admin-Token` on JSON write endpoints and the two MCP governance tools (stored in browser `sessionStorage` when entered in the console header).
- **Public Reverse Proxy Security**: `ADMIN_TOKEN` guards write endpoints only. If exposing `/ui` and `/api/v1/` over the internet, protect read routes with reverse-proxy authentication (e.g. Nginx Basic Auth) or access them through an `ssh -N -L` tunnel.

---

## ⚡ Quick Start

One binary supports both **zero-dependency local SQLite** and **multi-device MySQL 8.4** with identical MCP, background extraction, and Web Console behavior.

### Option 1: Zero-Dependency Local Mode (SQLite, 30 Seconds)

SQLite is statically bundled via `rusqlite (bundled)` — **no Docker, MySQL, or external SQLite runtime required** (building from source requires a Rust toolchain and C compiler):

```bash
cp .env.example .env
# Edit .env and set OPENAI_API_KEY and OPENAI_MODEL (leave OPENAI_API_KEY empty for local Ollama/vLLM)
cargo run -p shrimp-memory
```

- Evolution Tree Console: `http://127.0.0.1:7879/`
- MCP Endpoint: `http://127.0.0.1:7879/mcp`
- Database file defaults to `~/.shrimp-memory/memory.db` (WAL mode, auto-created on first boot; customize via `SQLITE_PATH` / `SQLITE_URL`, or use `:memory:` for ephemeral runs).
- **Backward-Compatible Auto-Detection**: When `STORAGE_BACKEND` is unset, an existing `MYSQL_URL` selects MySQL, `POSTGRES_URL` selects PostgreSQL (driver reserved), and leaving both unset selects local SQLite.

### Option 2: Docker Compose + MySQL 8.4 (Multi-Device Sync)

Share one evolving memory tree across multiple machines using the root [compose.yaml](compose.yaml) (requires Docker Compose v2.23.1+):

```bash
cp .env.example .env
# Edit .env with your LLM settings (optionally set QUICKSTART_MYSQL_PASSWORD before first start)
docker compose up -d
```

- Binds to `127.0.0.1:7879` by default; MySQL is reachable only inside the Compose network.
- Share securely from multiple dev machines over SSH port forwarding:
  ```bash
  ssh -N -L 7879:127.0.0.1:7879 user@cloud-host
  ```
  Then point each machine's MCP client to `http://127.0.0.1:7879/mcp`.

`prompt_memories` has 15 columns: the original card fields plus `topic_id` and `revision_no`. Memory titles support 500 characters and `scope_key` supports 200; SQLite and MySQL share write validation. Existing databases may retain retired columns or tables. Startup does not remove them, rewrite historical snapshots, or reset extraction progress.

### Option 3: External MySQL (Standalone Docker Deployment)

For an existing MySQL 8.x instance, deploy from `deploy/server/`:

```bash
cd deploy/server
cp server.env.example server.env
# Edit server.env with MYSQL_URL, ADMIN_TOKEN, and LLM settings
sh start.sh
```

When upgrading an existing deployment, stop its previous service/container to release the port before starting the renamed `shrimp-memory` service. Preserve the existing environment configuration and database.

- MySQL startup and manual setup use the same [docs/schema.mysql.sql](docs/schema.mysql.sql) embedded in the server. When all seven business tables exist, startup only reads the table names and runs no DDL. If any are missing, the server acquires a lock on a dedicated connection, checks again, and runs `CREATE TABLE IF NOT EXISTS` only for tables still missing. The service account needs `CREATE` only to create tables. Startup requires no `ALTER` privilege.
- For manual setup, select the database explicitly and run the same script (it does not create or switch databases):
  ```bash
  mysql --default-character-set=utf8mb4 -u your_mysql_user -p shrimp_memory < docs/schema.mysql.sql
  ```
- SQLite runs [schema.sql](server/src/storage/sqlite/schema.sql) at startup to create missing tables and indexes with `CREATE TABLE IF NOT EXISTS` and `CREATE [UNIQUE] INDEX IF NOT EXISTS`.
- Neither backend runs `ALTER TABLE` at startup. Before upgrading an existing database, back it up, compare its schema with the relevant definitions, and apply any required changes manually before starting the new version.
- Both definitions of `prompt_memory_extract_jobs` include the nullable `selected_run_ids` column (`JSON` in MySQL, `TEXT` in SQLite). Add it manually if an existing table lacks it. It records the final run UUIDs selected after matching and governance for a successful job. `pool_run_ids` holds the full candidate set. Unsuccessful jobs and historical jobs whose selections cannot be reconstructed retain `NULL`.
- Binds `127.0.0.1:7879` by default; set `SERVER_BIND_HOST=0.0.0.0` in `server.env` if external binding is required.

### Docker database health and recovery

Both Compose deployments inherit the image's `HEALTHCHECK`. After startup, the service runs `SELECT 1` every 30 seconds using its application database connection. MySQL pool checkout and the query share a 10-second deadline. Inside the container, `GET /health/db` reads the last result and returns 200 on success or 503 on failure, before the first sample, or when the sample is at least 60 seconds old.

Docker marks the container `unhealthy` after three failed checks, with a 120-second start period. The service independently counts consecutive failed samples and resets the count on success. After six failures it logs the error and exits. Compose restarts the application container via `restart: unless-stopped` and leaves MySQL running. For monitoring only, set the application container's `SHRIMP_DB_WATCHDOG` environment variable to `observe` instead of the image default of `restart`. Native binaries have monitoring disabled by default.

After updating the code, run `docker compose up -d --build shrimp-memory` in the appropriate Compose directory (use `docker compose --env-file server.env up -d --build shrimp-memory` for standalone deployment). Check `docker compose ps` for health and `docker compose logs --timestamps --tail 100 shrimp-memory` for failures and MySQL pool statistics.

---

## 🤖 LLM Backend Configuration

Digest generation, tagging, memory extraction, and independent topic refinement share one LLM backend and process-wide rate limiter (defaults: `LLM_MAX_RPM=20`, `LLM_MAX_CONCURRENCY=1`, automatic global cooldown on HTTP 429 with persistent job retry).

### Default: OpenAI-Compatible Chat Completions (Recommended)

Works with any OpenAI-compatible provider or local inference engine:

```dotenv
PROMPT_RUN_DIGEST_BACKEND=openai
OPENAI_BASE_URL=https://api.deepseek.com/chat/completions
OPENAI_MODEL=deepseek-flash
OPENAI_API_KEY=YOUR_API_KEY
```

| Provider / Runtime | `OPENAI_BASE_URL` | Example `OPENAI_MODEL` | Docs |
| --- | --- | --- | --- |
| **DeepSeek** | `https://api.deepseek.com/chat/completions` | `deepseek-flash` | [DeepSeek Docs](https://api-docs.deepseek.com/) |
| **OpenAI** | `https://api.openai.com/v1` (default) | `gpt-4o-mini` | [OpenAI Docs](https://developers.openai.com/api/docs/models/gpt-4o-mini) |
| **OpenRouter** | `https://openrouter.ai/api/v1` | `openai/gpt-4o-mini` | [OpenRouter Docs](https://openrouter.ai/openai/gpt-4o-mini/api) |
| **SiliconFlow** | `https://api.siliconflow.cn/v1` | Platform chat model ID | [SiliconFlow Docs](https://docs.siliconflow.cn/docs/userguide/quickstart) |
| **Local Ollama** | `http://127.0.0.1:11434/v1` | `llama3.2` (installed model) | `OPENAI_API_KEY=` can be empty; use `host.docker.internal` from Docker |
| **Local vLLM** | `http://127.0.0.1:8000/v1` | Served vLLM model name | `OPENAI_API_KEY=` can be empty |

> Optional settings: `OPENAI_MAX_TOKENS=8192`, `OPENAI_TEMPERATURE=0.1`, `OPENAI_TIMEOUT_SECONDS=120` (all accept `OPENAI_LLM_*` aliases). Set `PROMPT_RUN_DIGEST_BACKEND=disabled` to record raw runs without LLM extraction.

<details>
<summary><strong>Expand: Vertex AI (DeepSeek MaaS / Gemini) & AI Ping Configuration</strong></summary>

#### Vertex AI (Google Cloud Service-Account API Key)

Authenticates via `x-goog-api-key` — no `gcloud` CLI or mounted ADC file needed. Enable `aiplatform.googleapis.com`, grant `roles/aiplatform.user` to the service account, and create an authorization key restricted to `aiplatform.googleapis.com`:

```dotenv
PROMPT_RUN_DIGEST_BACKEND=vertex
VERTEX_API_KEY=YOUR_VERTEX_API_KEY
VERTEX_PROJECT_ID=YOUR_GCP_PROJECT_ID
VERTEX_LOCATION=global
VERTEX_LLM_MODEL=deepseek-ai/deepseek-v4.1-flash-maas
VERTEX_LLM_MAX_TOKENS=8192
VERTEX_LLM_TEMPERATURE=0.1
VERTEX_LLM_TIMEOUT_SECONDS=120
```

- For DeepSeek V4.1 Flash use `deepseek-ai/deepseek-v4.1-flash-maas` with `VERTEX_LOCATION=global`; for Gemini use `gemini-…` or `google/gemini-…`.

#### AI Ping

```dotenv
PROMPT_RUN_DIGEST_BACKEND=aiping
AIPING_API_KEY=YOUR_AIPING_API_KEY
AIPING_LLM_BASE_URL=https://aiping.cn/api
AIPING_LLM_MODEL=DeepSeek-V4-Flash
AIPING_LLM_MAX_TOKENS=8192
AIPING_LLM_TEMPERATURE=0.1
AIPING_LLM_TIMEOUT_SECONDS=360
```

</details>

---

## 🔌 MCP Protocol & Capture Hooks

### 1. Remote MCP Tool Surface (`POST /mcp`)

Implements Streamable HTTP MCP (`initialize` / `ping` / `resources/list` / `resources/read` for `memory://protocol` / `tools/list` / `tools/call`) and delivers the full [MEMORY_PROTOCOL.md](prompts/MEMORY_PROTOCOL.md) in `initialize.instructions`.

| Tool | Description |
| --- | --- |
| `memory_record_prompt_run` | Persist a real engineering turn synchronously; async worker fills summary & tags |
| `memory_get_current_project_context` | Aggregate active memories, recent runs, and top tags for a project |
| `memory_find_similar_work` | Search memories & historical runs by `query`; **omit `project` for cross-project full-history recall** |
| `memory_get_topic_knowledge` | Browse topics and complete memory cards, or drill down by `topic_id` / `topic_key` (**`project` optional**) |
| `memory_summarize_project_activity` | Compress recent project activity by theme clusters and run types |
| `memory_get_ingest_health` | Audit capture quality, summary/tag coverage, and memory linkage rates |
| `memory_list_project_prompt_runs` / `memory_get_prompt_run_detail` | Paginate runs; fetch full stored request/response, metadata, tool calls, and durations by exact run ID |
| `memory_tag_prompt_run` / `memory_list_prompt_run_tags` | Manually curate, override, or query structured tags |
| `memory_curate_prompt_memory` / `memory_merge_topics` | Curate memory lifecycle or merge topics (guarded by `ADMIN_TOKEN`) |

### 2. Build & Install the Capture CLI (`shrimp-memory-bin`)

```bash
cargo build --release -p shrimp-memory-bin
install -m 755 target/release/shrimp-memory-bin ~/.cargo/bin/shrimp-memory-bin
```

> Both Stop hooks safely default to local `http://127.0.0.1:7879/mcp`. For a remote server, explicitly set `SHRIMP_MEMORY_MCP_URL=https://your-shrimp-memory.example.com/mcp`.

### 3. Connect Antigravity / Codex

**Antigravity MCP** (`~/.gemini/config/mcp_config.json`, or run `agy mcp add shrimpMemory "http://127.0.0.1:7879/mcp?inline_structured=1"`):

```json
{
  "mcpServers": {
    "shrimpMemory": {
      "url": "http://127.0.0.1:7879/mcp?inline_structured=1"
    }
  }
}
```

**Antigravity Stop Hook** (`~/.gemini/config/hooks.json`):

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

**Codex**: configure `[mcp_servers.shrimpMemory]` in `~/.codex/config.toml` pointing to `http://127.0.0.1:7879/mcp`, and invoke `~/.cargo/bin/shrimp-memory-bin stop-record-prompt-run-hook` from your Stop hook.

<details>
<summary><strong>Expand: Hook Capture Details, Duration Precision & Background Workers</strong></summary>

- **Codex Stop Hook**: Matches transcripts by `turn_id` and skips internal non-interactive triggers without a transcript; logs to `~/.codex/log/stop_record_prompt_run.log`.
- **Antigravity Stop Hook**: Parses camelCase Stop payloads, prefers sibling `transcript_full.jsonl` for full tool traces, skips mid-turn `fullyIdle=false` pauses, skips internal subagents with `parentConversationId` by default (`SHRIMP_MEMORY_RECORD_SUBAGENTS=true` to opt in), and retries up to 4 times with backoff; logs to `~/.gemini/antigravity/log/stop_record_prompt_run.log`.
- **Millisecond Duration Precision**: `prompt_runs.duration_seconds` uses `DECIMAL(12,3)` (`BigDecimal` end-to-end in Rust, never through `f64`).
- **8 MiB Payload Limit**: MCP JSON requests allow up to 8 MiB to preserve full tool calls and responses (`413 Payload Too Large` above limit).
- **Prompt Customization**: Edit [prompts/prompt_run_digest.md](prompts/prompt_run_digest.md), [prompts/prompt_memory_extract.md](prompts/prompt_memory_extract.md), and [prompts/prompt_memory_dedup.md](prompts/prompt_memory_dedup.md) without recompiling Rust.
- **Background Workers**:
  - `PROMPT_RUN_DIGEST_JOB_*`: Backfills missing summaries/tags with lease recovery and bounded retries.
  - `PROMPT_MEMORY_EXTRACT_JOB_*`: Rotates across eligible projects (default ≥ 3 unextracted tagged runs) every 10 minutes; set `PROMPT_MEMORY_EXTRACT_JOB_FULL_SWEEP=true` to drain historical backlogs continuously with zero idle LLM calls once caught up.
  - `PROMPT_RUN_LOG_MODE`: `compact` (default production logging) or `full` (temporary payload debugging).

</details>

---

## 📁 Repository Layout

```text
shrimp-memory/
├── server/                 # Rust server (Salvo HTTP + MCP + Web Console + SQLite/MySQL storage & workers)
├── bin/                    # Capture hook CLI (Codex / Antigravity Stop Hooks)
├── prompts/                # MCP memory protocol and digest / extraction / dedup / topic refinement prompts
├── docs/
│   └── schema.mysql.sql    # Canonical seven-table MySQL DDL shared by startup and manual setup
├── deploy/server/          # Standalone external-MySQL Docker deployment & Dockerfile
├── compose.yaml            # Root quickstart Docker Compose (MySQL 8.4 + Server)
└── LICENSE                 # MIT License
```

## 📄 License

Licensed under the [MIT License](LICENSE).
