use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Default, Deserialize)]
pub(crate) struct HookPayload {
    pub(crate) prompt_memory_id: Option<String>,
    pub(crate) session_id: Option<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) turn_id: Option<String>,
    pub(crate) transcript_path: Option<String>,
    pub(crate) last_assistant_message: Option<String>,
    pub(crate) hook_event_name: Option<String>,
    pub(crate) hook_event: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) stop_hook_active: Option<bool>,
    #[serde(alias = "parentConversationId")]
    pub(crate) parent_conversation_id: Option<String>,
    #[serde(alias = "rootConversationId")]
    pub(crate) root_conversation_id: Option<String>,
    #[serde(alias = "agentName")]
    pub(crate) agent_name: Option<String>,
    #[serde(alias = "callerContext")]
    pub(crate) caller_context: Option<String>,
    #[serde(alias = "codexMcpJobId")]
    pub(crate) codex_mcp_job_id: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct AntigravityCommonPayload {
    #[serde(alias = "promptMemoryId", alias = "prompt_memory_id")]
    pub(crate) prompt_memory_id: Option<String>,
    #[serde(alias = "conversationId", alias = "conversation_id")]
    pub(crate) conversation_id: Option<String>,
    #[serde(default, alias = "workspacePaths", alias = "workspace_paths")]
    pub(crate) workspace_paths: Vec<String>,
    #[serde(alias = "transcriptPath", alias = "transcript_path")]
    pub(crate) transcript_path: Option<String>,
    #[serde(alias = "artifactDirectoryPath", alias = "artifact_directory_path")]
    pub(crate) artifact_directory_path: Option<String>,
    #[serde(alias = "executionId", alias = "execution_id")]
    pub(crate) execution_id: Option<String>,
    #[serde(alias = "modelName", alias = "model_name")]
    pub(crate) model_name: Option<String>,
    #[serde(alias = "isBattleMode", alias = "is_battle_mode")]
    pub(crate) is_battle_mode: Option<bool>,
    #[serde(alias = "lastUserInput", alias = "last_user_input")]
    pub(crate) last_user_input: Option<String>,
    #[serde(alias = "agentName", alias = "agent_name")]
    pub(crate) agent_name: Option<String>,
    #[serde(alias = "parentConversationId", alias = "parent_conversation_id")]
    pub(crate) parent_conversation_id: Option<String>,
    #[serde(alias = "callerContext", alias = "caller_context")]
    pub(crate) caller_context: Option<String>,
    #[serde(alias = "rootConversationId", alias = "root_conversation_id")]
    pub(crate) root_conversation_id: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct AntigravityStopArgsPayload {
    #[serde(alias = "executionNum", alias = "execution_num")]
    pub(crate) execution_num: Option<i64>,
    #[serde(alias = "terminationReason", alias = "termination_reason")]
    pub(crate) termination_reason: Option<String>,
    pub(crate) error: Option<String>,
    #[serde(alias = "fullyIdle", alias = "fully_idle")]
    pub(crate) fully_idle: Option<bool>,
    #[serde(alias = "finalModelOutput", alias = "final_model_output")]
    pub(crate) final_model_output: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct AntigravityHookPayload {
    #[serde(flatten)]
    pub(crate) flat_common: AntigravityCommonPayload,
    #[serde(flatten)]
    pub(crate) flat_stop: AntigravityStopArgsPayload,
    pub(crate) common: Option<AntigravityCommonPayload>,
    #[serde(alias = "stopHookArgs", alias = "stop_hook_args")]
    pub(crate) stop_hook_args: Option<AntigravityStopArgsPayload>,
}

impl AntigravityHookPayload {
    pub(crate) fn prompt_memory_id(&self) -> Option<&str> {
        non_empty_str(self.flat_common.prompt_memory_id.as_deref()).or_else(|| {
            self.common
                .as_ref()
                .and_then(|c| non_empty_str(c.prompt_memory_id.as_deref()))
        })
    }

    pub(crate) fn conversation_id(&self) -> Option<&str> {
        non_empty_str(self.flat_common.conversation_id.as_deref()).or_else(|| {
            self.common
                .as_ref()
                .and_then(|c| non_empty_str(c.conversation_id.as_deref()))
        })
    }

    pub(crate) fn workspace_paths(&self) -> &[String] {
        if !self.flat_common.workspace_paths.is_empty() {
            &self.flat_common.workspace_paths
        } else if let Some(common) = &self.common {
            &common.workspace_paths
        } else {
            &[]
        }
    }

    pub(crate) fn transcript_path(&self) -> Option<&str> {
        non_empty_str(self.flat_common.transcript_path.as_deref()).or_else(|| {
            self.common
                .as_ref()
                .and_then(|c| non_empty_str(c.transcript_path.as_deref()))
        })
    }

    pub(crate) fn artifact_directory_path(&self) -> Option<&str> {
        non_empty_str(self.flat_common.artifact_directory_path.as_deref()).or_else(|| {
            self.common
                .as_ref()
                .and_then(|c| non_empty_str(c.artifact_directory_path.as_deref()))
        })
    }

    pub(crate) fn execution_id(&self) -> Option<&str> {
        non_empty_str(self.flat_common.execution_id.as_deref()).or_else(|| {
            self.common
                .as_ref()
                .and_then(|c| non_empty_str(c.execution_id.as_deref()))
        })
    }

    pub(crate) fn model_name(&self) -> Option<&str> {
        non_empty_str(self.flat_common.model_name.as_deref()).or_else(|| {
            self.common
                .as_ref()
                .and_then(|c| non_empty_str(c.model_name.as_deref()))
        })
    }

    pub(crate) fn is_battle_mode(&self) -> Option<bool> {
        self.flat_common
            .is_battle_mode
            .or_else(|| self.common.as_ref().and_then(|c| c.is_battle_mode))
    }

    pub(crate) fn last_user_input(&self) -> Option<&str> {
        non_empty_str(self.flat_common.last_user_input.as_deref()).or_else(|| {
            self.common
                .as_ref()
                .and_then(|c| non_empty_str(c.last_user_input.as_deref()))
        })
    }

    pub(crate) fn agent_name(&self) -> Option<&str> {
        non_empty_str(self.flat_common.agent_name.as_deref()).or_else(|| {
            self.common
                .as_ref()
                .and_then(|c| non_empty_str(c.agent_name.as_deref()))
        })
    }

    pub(crate) fn parent_conversation_id(&self) -> Option<&str> {
        non_empty_str(self.flat_common.parent_conversation_id.as_deref()).or_else(|| {
            self.common
                .as_ref()
                .and_then(|c| non_empty_str(c.parent_conversation_id.as_deref()))
        })
    }

    pub(crate) fn caller_context(&self) -> Option<&str> {
        non_empty_str(self.flat_common.caller_context.as_deref()).or_else(|| {
            self.common
                .as_ref()
                .and_then(|c| non_empty_str(c.caller_context.as_deref()))
        })
    }

    pub(crate) fn root_conversation_id(&self) -> Option<&str> {
        non_empty_str(self.flat_common.root_conversation_id.as_deref()).or_else(|| {
            self.common
                .as_ref()
                .and_then(|c| non_empty_str(c.root_conversation_id.as_deref()))
        })
    }

    pub(crate) fn execution_num(&self) -> Option<i64> {
        self.flat_stop
            .execution_num
            .or_else(|| self.stop_hook_args.as_ref().and_then(|s| s.execution_num))
    }

    pub(crate) fn termination_reason(&self) -> Option<&str> {
        non_empty_str(self.flat_stop.termination_reason.as_deref()).or_else(|| {
            self.stop_hook_args
                .as_ref()
                .and_then(|s| non_empty_str(s.termination_reason.as_deref()))
        })
    }

    pub(crate) fn error(&self) -> Option<&str> {
        non_empty_str(self.flat_stop.error.as_deref()).or_else(|| {
            self.stop_hook_args
                .as_ref()
                .and_then(|s| non_empty_str(s.error.as_deref()))
        })
    }

    pub(crate) fn fully_idle(&self) -> Option<bool> {
        self.flat_stop
            .fully_idle
            .or_else(|| self.stop_hook_args.as_ref().and_then(|s| s.fully_idle))
    }

    pub(crate) fn final_model_output(&self) -> Option<&str> {
        non_empty_str(self.flat_stop.final_model_output.as_deref()).or_else(|| {
            self.stop_hook_args
                .as_ref()
                .and_then(|s| non_empty_str(s.final_model_output.as_deref()))
        })
    }
}

fn non_empty_str(value: Option<&str>) -> Option<&str> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub(crate) struct RecordState {
    #[serde(flatten)]
    pub(crate) sessions: HashMap<String, SessionRecordState>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct SessionRecordState {
    pub(crate) last_pair_hash: String,
    pub(crate) updated_at_epoch_ms: u64,
    pub(crate) metadata: Value,
}

#[derive(Debug, Clone)]
pub(crate) struct ToolCallSnapshot {
    pub(crate) tool_calls: Vec<Value>,
    pub(crate) tool_call_count: usize,
    pub(crate) tool_call_capture_status: &'static str,
}

#[derive(Debug, Clone)]
pub(crate) struct AntigravityTurnSnapshot {
    pub(crate) request_started_at: Option<chrono::DateTime<chrono::Utc>>,
    pub(crate) latest_user_message: Option<String>,
    pub(crate) latest_response_text: Option<String>,
    pub(crate) tool_call_snapshot: ToolCallSnapshot,
}
