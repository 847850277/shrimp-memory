mod api;
mod config;
mod domain;
mod logging;
mod mcp;
mod service;
mod storage;
mod web;

use std::sync::Arc;

use anyhow::{Context, Result};

use crate::{
    config::AppConfig,
    logging::init_logging,
    service::{build_prompt_run_digest_generator, MemoryService},
    storage::build_timeline_stores,
    web::{run_http, AppState},
};

#[tokio::main]
async fn main() -> Result<()> {
    init_logging();

    let config = AppConfig::from_dotenv().context("failed to load application config from .env")?;
    let timeline_stores = build_timeline_stores(&config.storage)
        .await
        .context("failed to initialize timeline stores")?;
    let prompt_run_digest_enabled = config.prompt_run_digest.is_enabled();
    let prompt_run_digest_generator = build_prompt_run_digest_generator(&config.prompt_run_digest)
        .context("failed to initialize prompt run digest generator")?;
    let memory_service = Arc::new(MemoryService::with_digest_generator_configured(
        timeline_stores.writer.clone(),
        prompt_run_digest_generator,
        prompt_run_digest_enabled,
    ));

    memory_service
        .bootstrap()
        .await
        .context("failed to bootstrap memory service")?;
    memory_service.start_prompt_run_digest_job_worker(config.prompt_run_digest_jobs.clone());
    memory_service.start_prompt_memory_extract_job_worker(
        config.prompt_memory_extract_jobs.clone(),
        config.prompt_run_digest.clone(),
    );
    memory_service.start_prompt_memory_topic_job_worker(
        config.prompt_memory_topic_jobs.clone(),
        config.prompt_run_digest.clone(),
    );
    memory_service.start_prompt_memory_topic_consolidate_job_worker(
        config.prompt_memory_topic_consolidate_jobs.clone(),
        config.prompt_run_digest.clone(),
    );
    memory_service.start_prompt_memory_lifecycle_job_worker(
        config.prompt_memory_lifecycle_jobs.clone(),
        config.prompt_run_digest.clone(),
    );
    run_http(Arc::new(AppState {
        config,
        memory_service,
        timeline_reader: timeline_stores.reader,
    }))
    .await
    .context("http server exited with an error")
}
