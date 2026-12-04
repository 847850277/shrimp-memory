use std::env;

pub(crate) const MCP_PROTOCOL_VERSION: &str = "2025-06-18";

// Keep conversation data and Bearer tokens local unless an endpoint is explicitly configured.
const DEFAULT_MCP_URL: &str = "http://127.0.0.1:7879/mcp";
const DEFAULT_TIMEOUT_SEC: u64 = 15;
const DEFAULT_MAX_RETRIES: usize = 4;
const DEFAULT_MAX_REQUEST_CHARS: usize = 200_000;
const DEFAULT_MAX_RESPONSE_CHARS: usize = 100_000;
const DEFAULT_MAX_SUMMARY_CHARS: usize = 1_000;
const DEFAULT_MAX_TOOL_CALLS: usize = 64;
const DEFAULT_MAX_TOOL_COMMAND_CHARS: usize = 2_000;
const DEFAULT_MAX_TOOL_ARGUMENTS_CHARS: usize = 2_000;
const DEFAULT_MAX_TOOL_OUTPUT_CHARS: usize = 2_000;

pub(crate) fn mcp_url() -> String {
    resolve_mcp_url(env::var("SHRIMP_MEMORY_MCP_URL").ok().as_deref())
}

fn resolve_mcp_url(configured: Option<&str>) -> String {
    configured.unwrap_or(DEFAULT_MCP_URL).to_string()
}

pub(crate) fn timeout_sec() -> u64 {
    env::var("SHRIMP_MEMORY_TIMEOUT_SEC")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(DEFAULT_TIMEOUT_SEC)
}

pub(crate) fn max_retries() -> usize {
    env_usize("SHRIMP_MEMORY_MAX_RETRIES", DEFAULT_MAX_RETRIES).max(1)
}

pub(crate) fn max_request_chars() -> usize {
    env_usize("SHRIMP_MEMORY_MAX_REQUEST_CHARS", DEFAULT_MAX_REQUEST_CHARS)
}

pub(crate) fn max_response_chars() -> usize {
    env_usize(
        "SHRIMP_MEMORY_MAX_RESPONSE_CHARS",
        DEFAULT_MAX_RESPONSE_CHARS,
    )
}

pub(crate) fn max_summary_chars() -> usize {
    env_usize("SHRIMP_MEMORY_MAX_SUMMARY_CHARS", DEFAULT_MAX_SUMMARY_CHARS)
}

pub(crate) fn max_tool_calls() -> usize {
    env_usize("SHRIMP_MEMORY_MAX_TOOL_CALLS", DEFAULT_MAX_TOOL_CALLS)
}

pub(crate) fn max_tool_command_chars() -> usize {
    env_usize(
        "SHRIMP_MEMORY_MAX_TOOL_COMMAND_CHARS",
        DEFAULT_MAX_TOOL_COMMAND_CHARS,
    )
}

pub(crate) fn max_tool_arguments_chars() -> usize {
    env_usize(
        "SHRIMP_MEMORY_MAX_TOOL_ARGUMENTS_CHARS",
        DEFAULT_MAX_TOOL_ARGUMENTS_CHARS,
    )
}

pub(crate) fn max_tool_output_chars() -> usize {
    env_usize(
        "SHRIMP_MEMORY_MAX_TOOL_OUTPUT_CHARS",
        DEFAULT_MAX_TOOL_OUTPUT_CHARS,
    )
}

pub(crate) fn record_subagents() -> bool {
    env::var("SHRIMP_MEMORY_RECORD_SUBAGENTS")
        .ok()
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn env_usize(key: &str, default: usize) -> usize {
    parse_env_usize(env::var(key).ok().as_deref(), default)
}

fn parse_env_usize(raw: Option<&str>, default: usize) -> usize {
    raw.and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::{
        parse_env_usize, resolve_mcp_url, DEFAULT_MAX_REQUEST_CHARS, DEFAULT_MAX_RESPONSE_CHARS,
        DEFAULT_MAX_TOOL_COMMAND_CHARS,
    };

    #[test]
    fn mcp_endpoint_defaults_to_loopback_and_preserves_explicit_configuration() {
        assert_eq!(resolve_mcp_url(None), "http://127.0.0.1:7879/mcp");
        assert_eq!(
            resolve_mcp_url(Some("https://your-shrimp-memory.example.com/mcp")),
            "https://your-shrimp-memory.example.com/mcp"
        );
    }

    #[test]
    fn defaults_match_retention_limits() {
        assert_eq!(DEFAULT_MAX_REQUEST_CHARS, 200_000);
        assert_eq!(DEFAULT_MAX_RESPONSE_CHARS, 100_000);
        assert_eq!(DEFAULT_MAX_TOOL_COMMAND_CHARS, 2_000);
    }

    #[test]
    fn parse_env_usize_supports_zero_as_unlimited_and_falls_back_on_invalid() {
        assert_eq!(parse_env_usize(Some("0"), DEFAULT_MAX_REQUEST_CHARS), 0);
        assert_eq!(parse_env_usize(Some(" 0 "), DEFAULT_MAX_RESPONSE_CHARS), 0);
        assert_eq!(
            parse_env_usize(Some("50000"), DEFAULT_MAX_TOOL_COMMAND_CHARS),
            50_000
        );
        assert_eq!(
            parse_env_usize(Some("not-a-number"), DEFAULT_MAX_REQUEST_CHARS),
            DEFAULT_MAX_REQUEST_CHARS
        );
        assert_eq!(
            parse_env_usize(None, DEFAULT_MAX_RESPONSE_CHARS),
            DEFAULT_MAX_RESPONSE_CHARS
        );
    }
}
