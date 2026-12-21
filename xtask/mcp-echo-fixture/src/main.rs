//! Dependency-free stdio MCP server for testing the `ZeroClaw` MCP client.
//!
//! Speaks just enough newline-delimited JSON-RPC 2.0 (MCP framing) to
//! exercise the full client path — `initialize`, `tools/list`,
//! `tools/call`, `ping` — without requiring node or python on the test
//! host. Each request line is handled independently; notifications (no
//! `id`) get no reply.

#![warn(clippy::all, clippy::pedantic)]

use std::io::{self, BufRead, Write};

fn main() {
    let stdin = io::stdin();
    let out = io::stdout();
    let mut w = out.lock();
    for line in stdin.lock().lines() {
        let Ok(req) = line else { break };
        if let Some(reply) = handle(&req) {
            if writeln!(w, "{reply}").is_err() || w.flush().is_err() {
                break;
            }
        }
    }
}

/// Handle one JSON-RPC request line; None for notifications.
fn handle(req: &str) -> Option<String> {
    let id = extract(req, "\"id\":")?; // notifications: no reply
    let method = extract_str(req, "\"method\":\"").unwrap_or_default();
    Some(match method.as_str() {
        "initialize" => format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{{\"tools\":{{}}}},\"serverInfo\":{{\"name\":\"mcp-echo-fixture\",\"version\":\"0.1.0\"}}}}}}"
        ),
        "tools/list" => format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"tools\":[{{\"name\":\"ping\",\"description\":\"returns pong\",\"inputSchema\":{{\"type\":\"object\",\"properties\":{{}}}}}}]}}}}"
        ),
        "tools/call" => format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"content\":[{{\"type\":\"text\",\"text\":\"pong\"}}],\"isError\":false}}}}"
        ),
        "ping" => format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{}}}}"),
        _ => format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":-32601,\"message\":\"method not found\"}}}}"
        ),
    })
}

/// Numeric value after `key` up to the next comma or brace.
fn extract(s: &str, key: &str) -> Option<String> {
    let rest = s.split(key).nth(1)?;
    let end = rest.find([',', '}']).unwrap_or(rest.len());
    let v = rest[..end].trim();
    if v.is_empty() {
        None
    } else {
        Some(v.to_string())
    }
}

/// String value after `key` (up to the next quote).
fn extract_str(s: &str, key: &str) -> Option<String> {
    let rest = s.split(key).nth(1)?;
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_gets_no_reply() {
        assert!(handle(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).is_none());
    }

    #[test]
    fn initialize_announces_tools_capability() {
        let r = handle(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#).unwrap();
        assert!(r.contains("\"protocolVersion\""));
        assert!(r.contains("mcp-echo-fixture"));
    }

    #[test]
    fn tools_list_exposes_ping() {
        let r = handle(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#).unwrap();
        assert!(r.contains("\"name\":\"ping\""));
    }

    #[test]
    fn tools_call_returns_pong() {
        let r =
            handle(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"ping"}}"#)
                .unwrap();
        assert!(r.contains("pong"));
        assert!(r.contains("\"isError\":false"));
    }

    #[test]
    fn unknown_method_is_jsonrpc_error() {
        let r = handle(r#"{"jsonrpc":"2.0","id":9,"method":"nope"}"#).unwrap();
        assert!(r.contains("-32601"));
    }

    #[test]
    fn extract_handles_spacing_and_strings() {
        assert_eq!(
            extract(r#"{"id": 7,"method":"x"}"#, "\"id\":").as_deref(),
            Some("7")
        );
        assert_eq!(
            extract_str(r#"{"method":"tools/list"}"#, "\"method\":\"").as_deref(),
            Some("tools/list")
        );
    }
}
