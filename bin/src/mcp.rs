use std::{env, time::Duration};

use anyhow::{Context, Result};
use reqwest::{
    header::{AUTHORIZATION, CONNECTION, CONTENT_TYPE},
    StatusCode,
};
use serde_json::{json, Value};

use crate::config::{max_retries, timeout_sec, MCP_PROTOCOL_VERSION};

const RETRY_BACKOFF_MS: [u64; 4] = [350, 800, 1_500, 2_500];

pub(crate) async fn initialize_and_call_tool(
    mcp_url: &str,
    tool_name: &str,
    arguments: &Value,
) -> Result<Value> {
    let client = build_http_client()?;

    let call_body = json!({
        "jsonrpc": "2.0",
        "id": "shrimp-memory-hook-call-tool",
        "method": "tools/call",
        "params": {
            "name": tool_name,
            "arguments": arguments
        }
    });

    match post_json_with_retry(&client, mcp_url, &call_body).await {
        Ok(response) => Ok(response),
        Err(error) if requires_initialize_handshake(&error) => {
            let init_body = json!({
                "jsonrpc": "2.0",
                "id": "shrimp-memory-hook-init",
                "method": "initialize",
                "params": {
                    "protocolVersion": MCP_PROTOCOL_VERSION
                }
            });
            let _ = post_json_with_retry(&client, mcp_url, &init_body).await?;
            post_json_with_retry(&client, mcp_url, &call_body).await
        }
        Err(error) => Err(error),
    }
}

fn build_http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout_sec()))
        .pool_max_idle_per_host(0)
        .build()
        .context("failed to build MCP HTTP client")
}

async fn post_json_with_retry(
    client: &reqwest::Client,
    mcp_url: &str,
    body: &Value,
) -> Result<Value> {
    let attempts = max_retries();
    let mut last_error: Option<anyhow::Error> = None;

    for attempt in 0..attempts {
        match post_json_once(client, mcp_url, body).await {
            Ok(value) => return Ok(value),
            Err((retryable, error)) => {
                last_error = Some(error);
                if !retryable || attempt + 1 >= attempts {
                    break;
                }
                let delay_ms = RETRY_BACKOFF_MS
                    .get(attempt)
                    .copied()
                    .unwrap_or(2_500);
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
        }
    }

    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("MCP request failed without error detail")))
}

async fn post_json_once(
    client: &reqwest::Client,
    mcp_url: &str,
    body: &Value,
) -> std::result::Result<Value, (bool, anyhow::Error)> {
    let mut request = client
        .post(mcp_url)
        .header(CONTENT_TYPE, "application/json")
        .header(CONNECTION, "close")
        .header("MCP-Protocol-Version", MCP_PROTOCOL_VERSION)
        .json(body);

    if let Ok(token) = env::var("SHRIMP_MEMORY_BEARER_TOKEN") {
        if !token.trim().is_empty() {
            request = request.header(AUTHORIZATION, format!("Bearer {}", token.trim()));
        }
    }

    let response = request
        .send()
        .await
        .context("failed to send MCP request")
        .map_err(|error| (true, error))?;
    let status = response.status();
    let text = response
        .text()
        .await
        .context("failed to read MCP response body")
        .map_err(|error| (true, error))?;

    if is_retryable_status(status) {
        let preview = compact_preview(&text, 240);
        return Err((
            true,
            anyhow::anyhow!("MCP HTTP {} response: {}", status.as_u16(), preview),
        ));
    }

    if text.trim().is_empty() {
        return Err((
            true,
            anyhow::anyhow!("empty MCP response body (HTTP {})", status.as_u16()),
        ));
    }

    let json: Value = serde_json::from_str(&text)
        .with_context(|| {
            format!(
                "failed to parse MCP JSON body (HTTP {}): {}",
                status.as_u16(),
                compact_preview(&text, 240)
            )
        })
        .map_err(|error| (!status.is_success(), error))?;
    if let Some(error) = json.get("error") {
        return Err((false, anyhow::anyhow!("tools_call_failed: {error}")));
    }
    Ok(json)
}

fn is_retryable_status(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS
        || status == StatusCode::REQUEST_TIMEOUT
        || status.is_server_error()
}

fn requires_initialize_handshake(error: &anyhow::Error) -> bool {
    let message = format!("{error:#}").to_ascii_lowercase();
    message.contains("not initialized") || message.contains("initialize")
}

fn compact_preview(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        collapsed
    } else {
        let mut out = collapsed.chars().take(max_chars).collect::<String>();
        out.push_str("...");
        out
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        thread,
    };

    use serde_json::json;

    use super::initialize_and_call_tool;

    #[tokio::test]
    async fn retries_transient_502_and_empty_replies_until_success() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);

        let handle = thread::spawn(move || {
            for step in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                hits_clone.fetch_add(1, Ordering::SeqCst);
                match step {
                    0 => {
                        drop(stream);
                    }
                    1 => {
                        let resp = "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 11\r\nConnection: close\r\n\r\nBad Gateway";
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    _ => {
                        let body = r#"{"jsonrpc":"2.0","id":"shrimp-memory-hook-call-tool","result":{"ok":true}}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                }
            }
        });

        let url = format!("http://{addr}/mcp");
        let res = initialize_and_call_tool(&url, "memory_record_prompt_run", &json!({"source": "antigravity"}))
            .await
            .unwrap();

        handle.join().unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        assert_eq!(res["result"]["ok"], json!(true));
    }
}
