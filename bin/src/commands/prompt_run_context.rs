use std::{env, path::PathBuf};

use anyhow::{bail, Context, Result};
use serde_json::json;

use crate::context::{
    clear_prompt_run_context, inspect_prompt_run_context, set_prompt_run_context,
    PromptRunContextSelector,
};

pub(crate) fn run(args: &[String]) -> Result<()> {
    let Some(action) = args.first().map(String::as_str) else {
        bail!("usage: shrimp-memory-bin prompt-run-context <set|clear|show> [options]");
    };

    match action {
        "set" => run_set(&args[1..]),
        "clear" => run_clear(&args[1..]),
        "show" => run_show(&args[1..]),
        _ => bail!("unknown prompt-run-context action: {action}"),
    }
}

fn run_set(args: &[String]) -> Result<()> {
    let mut prompt_memory_id = None;
    let mut selector = PromptRunContextSelector::default();
    let mut index = 0usize;

    while index < args.len() {
        match args[index].as_str() {
            "--prompt-memory-id" => {
                index += 1;
                prompt_memory_id = Some(required_value(args, index, "--prompt-memory-id")?);
            }
            "--session-id" => {
                index += 1;
                selector.session_id = Some(required_value(args, index, "--session-id")?);
            }
            "--transcript-path" => {
                index += 1;
                selector.transcript_path = Some(required_value(args, index, "--transcript-path")?);
            }
            "--cwd" => {
                index += 1;
                selector.cwd = Some(required_value(args, index, "--cwd")?);
            }
            other => bail!("unknown option for prompt-run-context set: {other}"),
        }
        index += 1;
    }

    let prompt_memory_id = prompt_memory_id.context("missing --prompt-memory-id")?;
    apply_default_cwd(&mut selector)?;
    let updated = set_prompt_run_context(&selector, &prompt_memory_id)?;
    println!(
        "{}",
        json!({
            "ok": true,
            "action": "set",
            "updated_bindings": updated,
            "prompt_memory_id": prompt_memory_id,
            "session_id": selector.session_id,
            "transcript_path": selector.transcript_path,
            "cwd": selector.cwd,
        })
    );
    Ok(())
}

fn run_clear(args: &[String]) -> Result<()> {
    let mut selector = PromptRunContextSelector::default();
    let mut index = 0usize;

    while index < args.len() {
        match args[index].as_str() {
            "--session-id" => {
                index += 1;
                selector.session_id = Some(required_value(args, index, "--session-id")?);
            }
            "--transcript-path" => {
                index += 1;
                selector.transcript_path = Some(required_value(args, index, "--transcript-path")?);
            }
            "--cwd" => {
                index += 1;
                selector.cwd = Some(required_value(args, index, "--cwd")?);
            }
            other => bail!("unknown option for prompt-run-context clear: {other}"),
        }
        index += 1;
    }

    apply_default_cwd(&mut selector)?;
    let removed = clear_prompt_run_context(&selector)?;
    println!(
        "{}",
        json!({
            "ok": true,
            "action": "clear",
            "removed_bindings": removed,
            "session_id": selector.session_id,
            "transcript_path": selector.transcript_path,
            "cwd": selector.cwd,
        })
    );
    Ok(())
}

fn run_show(args: &[String]) -> Result<()> {
    let mut selector = PromptRunContextSelector::default();
    let mut index = 0usize;

    while index < args.len() {
        match args[index].as_str() {
            "--session-id" => {
                index += 1;
                selector.session_id = Some(required_value(args, index, "--session-id")?);
            }
            "--transcript-path" => {
                index += 1;
                selector.transcript_path = Some(required_value(args, index, "--transcript-path")?);
            }
            "--cwd" => {
                index += 1;
                selector.cwd = Some(required_value(args, index, "--cwd")?);
            }
            other => bail!("unknown option for prompt-run-context show: {other}"),
        }
        index += 1;
    }

    apply_default_cwd(&mut selector)?;
    let resolution = inspect_prompt_run_context(&selector)?;
    println!(
        "{}",
        json!({
            "ok": true,
            "action": "show",
            "prompt_memory_id": resolution.prompt_memory_id,
            "source": resolution.source,
            "session_id": selector.session_id,
            "transcript_path": selector.transcript_path,
            "cwd": selector.cwd,
        })
    );
    Ok(())
}

fn required_value(args: &[String], index: usize, flag: &str) -> Result<String> {
    args.get(index)
        .cloned()
        .with_context(|| format!("missing value for {flag}"))
}

fn apply_default_cwd(selector: &mut PromptRunContextSelector) -> Result<()> {
    if selector.session_id.is_none() && selector.transcript_path.is_none() && selector.cwd.is_none()
    {
        selector.cwd = Some(current_cwd()?);
    }
    Ok(())
}

fn current_cwd() -> Result<String> {
    Ok(PathBuf::from(env::current_dir()?)
        .to_string_lossy()
        .into_owned())
}
