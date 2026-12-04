mod antigravity_transcript;
mod commands;
mod config;
mod context;
mod mcp;
mod models;
mod runtime;
mod state;
mod transcript;
mod turn_timing;

use std::env;

use anyhow::{bail, Result};

#[tokio::main]
async fn main() -> Result<()> {
    let args = env::args().collect::<Vec<_>>();
    match args.get(1).map(String::as_str) {
        Some("stop-record-prompt-run-hook") => commands::stop_record_prompt_run_hook::run().await,
        Some("antigravity-stop-hook") | Some("stop-record-antigravity-hook") => {
            commands::antigravity_stop_hook::run().await
        }
        Some("prompt-run-context") => commands::prompt_run_context::run(&args[2..]),
        _ => {
            eprintln!(
                "Usage: shrimp-memory-bin <stop-record-prompt-run-hook|antigravity-stop-hook|prompt-run-context>"
            );
            bail!("unknown or missing shrimp-memory-bin subcommand")
        }
    }
}
