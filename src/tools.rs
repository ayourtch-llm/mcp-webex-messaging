// MCP tool definitions and dispatch

use anyhow::Result;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use crate::webex::{load_attachment_dir, load_permitted_users, load_token, WebexClient};

static PERMITTED_USERS: OnceLock<Vec<String>> = OnceLock::new();

/// Per-person drain cursor: email -> newest `created` timestamp already seen.
/// ISO-8601 timestamps compare correctly as strings.
static DRAIN_CURSORS: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

fn drain_cursors() -> &'static Mutex<HashMap<String, String>> {
    DRAIN_CURSORS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn get_permitted_users() -> &'static Vec<String> {
    PERMITTED_USERS.get_or_init(|| load_permitted_users().unwrap_or_default())
}

/// Return the JSON array of tool definitions for tools/list.
pub fn tool_definitions() -> Value {
    json!([
        {
            "name": "send_webex_message",
            "description": "Send a Webex message to a person by their email address.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "recipient_email": {
                        "type": "string",
                        "description": "Email address of the recipient"
                    },
                    "message_text": {
                        "type": "string",
                        "description": "The message text to send"
                    },
                    "use_markdown": {
                        "type": "boolean",
                        "description": "Send as Markdown (default: false)"
                    }
                },
                "required": ["recipient_email", "message_text"]
            }
        },
        {
            "name": "get_webex_messages",
            "description": "Get recent messages from a 1:1 Webex conversation with a person.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "recipient_email": {
                        "type": "string",
                        "description": "Email address of the person"
                    },
                    "max": {
                        "type": "integer",
                        "description": "Maximum number of messages to retrieve (default: 10)"
                    }
                },
                "required": ["recipient_email"]
            }
        },
        {
            "name": "drain_webex_messages",
            "description": "Return only messages from this person that arrived since the last drain call (poll-friendly: first call baselines and returns nothing; own sent messages are excluded). Returns '(no new messages)' when there is nothing new.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "recipient_email": {
                        "type": "string",
                        "description": "Email address of the person"
                    },
                    "max": {
                        "type": "integer",
                        "description": "Maximum number of messages to fetch per poll (default: 20)"
                    }
                },
                "required": ["recipient_email"]
            }
        },
        {
            "name": "drain_webex_messages_live",
            "description": "EXPERIMENTAL websocket-backed drain: a Mercury websocket doorbell triggers REST drains in the background and queues results locally, so this returns new messages near-instantly without polling Webex. Same cursor semantics as drain_webex_messages (first call baselines). Optionally blocks up to wait_secs for the next message. Falls back to plain REST drain if the websocket is down.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "recipient_email": {
                        "type": "string",
                        "description": "Email address of the person"
                    },
                    "max": {
                        "type": "integer",
                        "description": "Maximum number of messages to fetch per drain (default: 20)"
                    },
                    "wait_secs": {
                        "type": "integer",
                        "description": "Seconds to block waiting for the doorbell if nothing is queued (default 0, max 600)"
                    }
                },
                "required": ["recipient_email"]
            }
        },
        {
            "name": "webex_ws_status",
            "description": "Debug: show Mercury websocket state (connected, watched emails, event/queue/reconnect counters).",
            "inputSchema": { "type": "object", "properties": {} }
        }
    ])
}

fn is_email_permitted(email: &str, permitted: &[String]) -> bool {
    permitted.is_empty() || permitted.iter().any(|e| e.eq_ignore_ascii_case(email))
}

fn check_permitted(email: &str) -> Result<()> {
    if !is_email_permitted(email, get_permitted_users()) {
        anyhow::bail!("Recipient not in permitted users list");
    }
    Ok(())
}

/// Dispatch a tools/call request. Returns text to embed in the MCP content array.
pub fn call_tool(name: &str, args: &Value) -> Result<String> {
    let token = load_token()?;
    let client = WebexClient::new(token);

    match name {
        "send_webex_message" => {
            let email = args["recipient_email"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("Missing required argument: recipient_email"))?;
            let text = args["message_text"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("Missing required argument: message_text"))?;
            check_permitted(email)?;
            let use_markdown = args["use_markdown"].as_bool().unwrap_or(false);

            let msg_id = client.send_message(email, text, use_markdown)?;
            Ok(format!("Message sent successfully. Message ID: {}", msg_id))
        }

        "get_webex_messages" => {
            let email = args["recipient_email"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("Missing required argument: recipient_email"))?;
            check_permitted(email)?;
            let max = args["max"].as_u64().unwrap_or(10) as usize;

            let messages = client.get_messages(email, max)?;
            if messages.is_empty() {
                return Ok("No messages found.".to_string());
            }

            let dir = load_attachment_dir();
            let permitted = get_permitted_users();
            let mut result = format!("Found {} message(s):\n\n", messages.len());
            for msg in &messages {
                let sender = msg.person_email.as_deref().unwrap_or("unknown");
                let text = msg.text.as_deref().unwrap_or("(no text content)");
                result.push_str(&format!("[{}] {}: {}\n", msg.created, sender, text));
                // Download attachments only from permitted senders.
                if msg
                    .person_email
                    .as_deref()
                    .is_some_and(|p| is_email_permitted(p, permitted))
                {
                    for line in client.download_attachments(msg, &dir) {
                        result.push_str(&line);
                        result.push('\n');
                    }
                }
            }
            Ok(result)
        }

        "drain_webex_messages" => {
            let email = args["recipient_email"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("Missing required argument: recipient_email"))?;
            check_permitted(email)?;
            let max = args["max"].as_u64().unwrap_or(20) as usize;

            let messages = client.get_messages(email, max)?;
            let newest_created = messages.iter().map(|m| m.created.as_str()).max();

            let mut cursors = drain_cursors().lock().unwrap();
            let cursor = cursors.get(email).cloned();
            if let Some(newest) = newest_created {
                let advance = cursor.as_deref().map_or(true, |c| newest > c);
                if advance {
                    cursors.insert(email.to_string(), newest.to_string());
                }
            }
            drop(cursors);

            let Some(cursor) = cursor else {
                // First poll: baseline only, do not replay history.
                return Ok("(no new messages)".to_string());
            };

            let mut fresh: Vec<&crate::webex::Message> = messages
                .iter()
                .filter(|m| {
                    m.created > cursor
                        && m.person_email
                            .as_deref()
                            .is_some_and(|p| p.eq_ignore_ascii_case(email))
                })
                .collect();
            if fresh.is_empty() {
                return Ok("(no new messages)".to_string());
            }
            fresh.sort_by(|a, b| a.created.cmp(&b.created));

            // These are already filtered to messages from `email` (permitted).
            let dir = load_attachment_dir();
            let mut result = String::new();
            for msg in fresh {
                let text = msg.text.as_deref().unwrap_or("(no text content)");
                result.push_str(&format!("[{}] {}: {}\n", msg.created, email, text));
                for line in client.download_attachments(msg, &dir) {
                    result.push_str(&line);
                    result.push('\n');
                }
            }
            Ok(result.trim_end().to_string())
        }

        "drain_webex_messages_live" => {
            let email = args["recipient_email"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("Missing required argument: recipient_email"))?;
            check_permitted(email)?;
            let max = args["max"].as_u64().unwrap_or(20) as usize;
            let wait_secs = args["wait_secs"].as_u64().unwrap_or(0);

            let token = load_token()?;
            crate::mercury::drain(&client, &token, email, max, wait_secs)
        }

        "webex_ws_status" => Ok(crate::mercury::status()),

        _ => anyhow::bail!("Unknown tool: {}", name),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_definitions_has_five_tools() {
        let defs = tool_definitions();
        let arr = defs.as_array().expect("should be array");
        assert_eq!(arr.len(), 5);
        let names: Vec<&str> = arr
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(names.contains(&"send_webex_message"));
        assert!(names.contains(&"get_webex_messages"));
        assert!(names.contains(&"drain_webex_messages"));
        assert!(names.contains(&"drain_webex_messages_live"));
        assert!(names.contains(&"webex_ws_status"));
    }

    #[test]
    fn tool_definitions_have_input_schema() {
        let defs = tool_definitions();
        for tool in defs.as_array().unwrap() {
            assert!(
                tool.get("inputSchema").is_some(),
                "tool {} missing inputSchema",
                tool["name"]
            );
            assert!(
                tool["inputSchema"]["properties"].is_object(),
                "tool {} inputSchema missing properties",
                tool["name"]
            );
        }
    }

    #[test]
    fn call_tool_unknown_returns_error() {
        // No token needed — should fail before HTTP with "Unknown tool"
        let result = call_tool("nonexistent_tool", &json!({}));
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("Unknown tool"));
    }

    #[test]
    fn call_send_missing_email_returns_error() {
        // Will fail at argument validation before touching network
        unsafe { std::env::set_var("WEBEX_APCHAT_SECRET", "fake_token_for_test") };
        let result = call_tool("send_webex_message", &json!({"message_text": "hi"}));
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("recipient_email"));
    }

    #[test]
    fn call_send_missing_text_returns_error() {
        unsafe { std::env::set_var("WEBEX_APCHAT_SECRET", "fake_token_for_test") };
        let result = call_tool(
            "send_webex_message",
            &json!({"recipient_email": "test@example.com"}),
        );
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("message_text"));
    }

    #[test]
    fn call_get_missing_email_returns_error() {
        unsafe { std::env::set_var("WEBEX_APCHAT_SECRET", "fake_token_for_test") };
        let result = call_tool("get_webex_messages", &json!({}));
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("recipient_email"));
    }

    // --- permitted users logic ---

    fn emails(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn empty_permitted_list_allows_all() {
        assert!(is_email_permitted("anyone@example.com", &[]));
    }

    #[test]
    fn permitted_list_allows_matching_email() {
        let permitted = emails(&["allowed@example.com", "other@example.com"]);
        assert!(is_email_permitted("allowed@example.com", &permitted));
    }

    #[test]
    fn permitted_list_blocks_non_matching_email() {
        let permitted = emails(&["allowed@example.com"]);
        assert!(!is_email_permitted("blocked@example.com", &permitted));
    }

    #[test]
    fn permitted_list_is_case_insensitive() {
        let permitted = emails(&["User@Example.COM"]);
        assert!(is_email_permitted("user@example.com", &permitted));
    }

    #[test]
    fn send_blocked_for_non_permitted_email() {
        unsafe { std::env::set_var("WEBEX_APCHAT_SECRET", "fake_token_for_test") };
        // Override the OnceLock indirectly by checking check_permitted directly
        // (OnceLock cannot be reset, so we test the inner logic)
        let permitted = emails(&["allowed@example.com"]);
        assert!(!is_email_permitted("blocked@example.com", &permitted));
        let result: Result<()> = {
            if !is_email_permitted("blocked@example.com", &permitted) {
                Err(anyhow::anyhow!("Recipient not in permitted users list"))
            } else {
                Ok(())
            }
        };
        assert!(result.unwrap_err().to_string().contains("permitted users"));
    }
}
