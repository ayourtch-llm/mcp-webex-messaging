//! MCP stdio server for Webex messaging.
//!
//! Reads newline-delimited JSON-RPC 2.0 requests from stdin,
//! writes responses to stdout.  Uses blocking I/O throughout.
//!
//! Auth: WEBEX_APCHAT_SECRET env var, fallback ~/.config/apchat/env

use std::io::{BufRead, BufWriter, Write};

use serde_json::{json, Value};

mod mercury;
mod tools;
mod webex;

// ---------------------------------------------------------------------------
// JSON-RPC types (minimal)
// ---------------------------------------------------------------------------

#[derive(serde::Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: String,
    /// None means this is a notification — no response should be sent.
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

// ---------------------------------------------------------------------------
// Request dispatcher
// ---------------------------------------------------------------------------

/// Returns `Some(response)` for requests, `None` for notifications.
fn handle(req: JsonRpcRequest) -> Option<Value> {
    // Notifications have no id — consume silently.
    let id = req.id.clone()?;

    let resp = match req.method.as_str() {
        "initialize" => {
            let version = req
                .params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("2024-11-05");
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": version,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "mcp-webex-messaging",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            })
        }

        "tools/list" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "tools": tools::tool_definitions() }
        }),

        "tools/call" => {
            let name = req
                .params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let args = req
                .params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));

            match tools::call_tool(name, &args) {
                Ok(text) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{ "type": "text", "text": text }]
                    }
                }),
                Err(e) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{ "type": "text", "text": format!("Error: {}", e) }],
                        "isError": true
                    }
                }),
            }
        }

        "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),

        other => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("Method not found: {}", other)
            }
        }),
    };

    Some(resp)
}

// ---------------------------------------------------------------------------
// main — blocking stdio loop
// ---------------------------------------------------------------------------

fn main() {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    let mut line = String::new();

    loop {
        line.clear();

        // Read one line.  0 bytes == EOF.
        match stdin.lock().read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => {
                eprintln!("stdin error: {}", e);
                break;
            }
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Parse JSON-RPC request.
        let req: JsonRpcRequest = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(e) => {
                // Parse error — send error response and continue (auto-restart).
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": format!("Parse error: {}", e) }
                });
                writeln!(out, "{}", serde_json::to_string(&resp).unwrap()).ok();
                out.flush().ok();
                continue;
            }
        };

        // Dispatch and write response (None == notification, skip).
        if let Some(resp) = handle(req) {
            writeln!(out, "{}", serde_json::to_string(&resp).unwrap()).ok();
            out.flush().ok();
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn make_req(json: Value) -> JsonRpcRequest {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn initialize_returns_capabilities() {
        let req = make_req(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2024-11-05" }
        }));
        let resp = handle(req).unwrap();
        assert_eq!(resp["result"]["protocolVersion"], "2024-11-05");
        assert!(resp["result"]["capabilities"]["tools"].is_object());
        assert_eq!(resp["result"]["serverInfo"]["name"], "mcp-webex-messaging");
    }

    #[test]
    fn tools_list_returns_tools() {
        let req = make_req(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }));
        let resp = handle(req).unwrap();
        let tools = resp["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 5);
    }

    #[test]
    fn ping_returns_empty_result() {
        let req = make_req(json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "ping"
        }));
        let resp = handle(req).unwrap();
        assert!(resp["result"].is_object());
        assert_eq!(resp["id"], 3);
    }

    #[test]
    fn notification_no_response() {
        // notifications/initialized has no "id"
        let req = make_req(json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        }));
        assert!(handle(req).is_none());
    }

    #[test]
    fn unknown_method_returns_error() {
        let req = make_req(json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "no_such_method"
        }));
        let resp = handle(req).unwrap();
        assert_eq!(resp["error"]["code"], -32601);
        assert!(resp["error"]["message"].as_str().unwrap().contains("no_such_method"));
    }

    #[test]
    fn tools_call_unknown_tool_returns_is_error() {
        unsafe { std::env::set_var("WEBEX_APCHAT_SECRET", "fake") };
        let req = make_req(json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "nonexistent",
                "arguments": {}
            }
        }));
        let resp = handle(req).unwrap();
        assert_eq!(resp["result"]["isError"], true);
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("Unknown tool"));
    }
}
