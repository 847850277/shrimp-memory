use std::{collections::HashMap, env, fs, path::PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::{models::HookPayload, runtime::now_epoch_ms};

const PROMPT_MEMORY_ID_ENV: &str = "SHRIMP_MEMORY_PROMPT_MEMORY_ID";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PromptMemoryResolution {
    pub(crate) prompt_memory_id: Option<String>,
    pub(crate) source: &'static str,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PromptRunContextSelector {
    pub(crate) session_id: Option<String>,
    pub(crate) transcript_path: Option<String>,
    pub(crate) cwd: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct PromptRunContextState {
    #[serde(default)]
    by_session_id: HashMap<String, PromptRunContextBinding>,
    #[serde(default)]
    by_transcript_path: HashMap<String, PromptRunContextBinding>,
    #[serde(default)]
    by_cwd: HashMap<String, PromptRunContextBinding>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PromptRunContextBinding {
    prompt_memory_id: String,
    updated_at_epoch_ms: u64,
}

pub(crate) fn resolve_prompt_memory_id(payload: &HookPayload) -> PromptMemoryResolution {
    resolve_prompt_memory_id_with_selector(
        payload.prompt_memory_id.as_deref(),
        &PromptRunContextSelector {
            session_id: payload.session_id.clone(),
            transcript_path: payload.transcript_path.clone(),
            cwd: payload.cwd.clone(),
        },
    )
}

pub(crate) fn resolve_prompt_memory_id_with_selector(
    explicit_prompt_memory_id: Option<&str>,
    selector: &PromptRunContextSelector,
) -> PromptMemoryResolution {
    if let Some(prompt_memory_id) = normalize_prompt_memory_id(explicit_prompt_memory_id)
    {
        return PromptMemoryResolution {
            prompt_memory_id: Some(prompt_memory_id),
            source: "payload",
        };
    }

    let env_prompt_memory_id = env::var(PROMPT_MEMORY_ID_ENV).ok();
    if let Some(prompt_memory_id) = normalize_prompt_memory_id(env_prompt_memory_id.as_deref()) {
        return PromptMemoryResolution {
            prompt_memory_id: Some(prompt_memory_id),
            source: "env",
        };
    }

    let state = load_prompt_run_context_state();

    if let Some(prompt_memory_id) =
        lookup_binding(&state.by_session_id, selector.session_id.as_deref())
    {
        return PromptMemoryResolution {
            prompt_memory_id: Some(prompt_memory_id),
            source: "session_id_context",
        };
    }

    if let Some(prompt_memory_id) = lookup_binding(
        &state.by_transcript_path,
        selector.transcript_path.as_deref(),
    ) {
        return PromptMemoryResolution {
            prompt_memory_id: Some(prompt_memory_id),
            source: "transcript_path_context",
        };
    }

    if let Some(prompt_memory_id) = lookup_binding(&state.by_cwd, selector.cwd.as_deref()) {
        return PromptMemoryResolution {
            prompt_memory_id: Some(prompt_memory_id),
            source: "cwd_context",
        };
    }

    PromptMemoryResolution {
        prompt_memory_id: None,
        source: "none",
    }
}

pub(crate) fn set_prompt_run_context(
    selector: &PromptRunContextSelector,
    prompt_memory_id: &str,
) -> Result<usize> {
    let prompt_memory_id = normalize_prompt_memory_id(Some(prompt_memory_id))
        .context("prompt_memory_id must not be blank")?;
    ensure_selector(selector)?;

    let mut state = load_prompt_run_context_state();
    let binding = PromptRunContextBinding {
        prompt_memory_id,
        updated_at_epoch_ms: now_epoch_ms(),
    };

    let mut updated = 0usize;
    if let Some(session_id) = normalized_key(selector.session_id.as_deref()) {
        state.by_session_id.insert(session_id, binding.clone());
        updated += 1;
    }
    if let Some(transcript_path) = normalized_key(selector.transcript_path.as_deref()) {
        state
            .by_transcript_path
            .insert(transcript_path, binding.clone());
        updated += 1;
    }
    if let Some(cwd) = normalized_key(selector.cwd.as_deref()) {
        state.by_cwd.insert(cwd, binding);
        updated += 1;
    }

    save_prompt_run_context_state(&state)?;
    Ok(updated)
}

pub(crate) fn clear_prompt_run_context(selector: &PromptRunContextSelector) -> Result<usize> {
    ensure_selector(selector)?;

    let mut state = load_prompt_run_context_state();
    let mut removed = 0usize;

    if let Some(session_id) = normalized_key(selector.session_id.as_deref()) {
        removed += state
            .by_session_id
            .remove(&session_id)
            .map(|_| 1)
            .unwrap_or(0);
    }
    if let Some(transcript_path) = normalized_key(selector.transcript_path.as_deref()) {
        removed += state
            .by_transcript_path
            .remove(&transcript_path)
            .map(|_| 1)
            .unwrap_or(0);
    }
    if let Some(cwd) = normalized_key(selector.cwd.as_deref()) {
        removed += state.by_cwd.remove(&cwd).map(|_| 1).unwrap_or(0);
    }

    save_prompt_run_context_state(&state)?;
    Ok(removed)
}

pub(crate) fn inspect_prompt_run_context(
    selector: &PromptRunContextSelector,
) -> Result<PromptMemoryResolution> {
    ensure_selector(selector)?;
    let state = load_prompt_run_context_state();

    if let Some(prompt_memory_id) =
        lookup_binding(&state.by_session_id, selector.session_id.as_deref())
    {
        return Ok(PromptMemoryResolution {
            prompt_memory_id: Some(prompt_memory_id),
            source: "session_id_context",
        });
    }
    if let Some(prompt_memory_id) = lookup_binding(
        &state.by_transcript_path,
        selector.transcript_path.as_deref(),
    ) {
        return Ok(PromptMemoryResolution {
            prompt_memory_id: Some(prompt_memory_id),
            source: "transcript_path_context",
        });
    }
    if let Some(prompt_memory_id) = lookup_binding(&state.by_cwd, selector.cwd.as_deref()) {
        return Ok(PromptMemoryResolution {
            prompt_memory_id: Some(prompt_memory_id),
            source: "cwd_context",
        });
    }

    Ok(PromptMemoryResolution {
        prompt_memory_id: None,
        source: "none",
    })
}

fn lookup_binding(
    bindings: &HashMap<String, PromptRunContextBinding>,
    value: Option<&str>,
) -> Option<String> {
    let key = normalized_key(value)?;
    bindings
        .get(&key)
        .map(|binding| binding.prompt_memory_id.clone())
}

fn ensure_selector(selector: &PromptRunContextSelector) -> Result<()> {
    if selector.session_id.is_none() && selector.transcript_path.is_none() && selector.cwd.is_none()
    {
        bail!("at least one of session_id, transcript_path or cwd must be provided");
    }
    Ok(())
}

fn normalized_key(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_string())
}

fn normalize_prompt_memory_id(value: Option<&str>) -> Option<String> {
    normalized_key(value)
}

fn load_prompt_run_context_state() -> PromptRunContextState {
    let path = prompt_run_context_path();
    fs::read_to_string(path)
        .ok()
        .and_then(|content| serde_json::from_str(&content).ok())
        .unwrap_or_default()
}

fn save_prompt_run_context_state(state: &PromptRunContextState) -> Result<()> {
    let path = prompt_run_context_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create prompt run context directory: {}",
                parent.display()
            )
        })?;
    }
    let content = serde_json::to_string_pretty(state)
        .context("failed to serialize prompt run context state")?;
    fs::write(&path, content).with_context(|| {
        format!(
            "failed to write prompt run context file: {}",
            path.display()
        )
    })
}

fn prompt_run_context_path() -> PathBuf {
    let home_dir = env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home_dir).join(".codex/hook_state/prompt_run_context.json")
}

#[cfg(test)]
mod tests {
    use super::{normalized_key, PromptMemoryResolution};

    #[test]
    fn normalized_key_trims_blank_values() {
        assert_eq!(normalized_key(Some("  abc  ")).as_deref(), Some("abc"));
        assert_eq!(normalized_key(Some("   ")), None);
        assert_eq!(normalized_key(None), None);
    }

    #[test]
    fn prompt_memory_resolution_is_constructible() {
        let resolution = PromptMemoryResolution {
            prompt_memory_id: Some("pm-1".to_string()),
            source: "cwd_context",
        };
        assert_eq!(resolution.prompt_memory_id.as_deref(), Some("pm-1"));
        assert_eq!(resolution.source, "cwd_context");
    }
}
