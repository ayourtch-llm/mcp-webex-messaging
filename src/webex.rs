// Webex REST API client (blocking)

use anyhow::{Context, Result};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};

const WEBEX_API_BASE: &str = "https://webexapis.com/v1";

/// Load Webex access token: env var first, then ~/.config/apchat/env file.
pub fn load_token() -> Result<String> {
    if let Ok(token) = std::env::var("WEBEX_APCHAT_SECRET") {
        let token = token.trim().to_string();
        if !token.is_empty() {
            return Ok(token);
        }
    }
    load_from_config_file()
}

fn load_from_config_file() -> Result<String> {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    let path = std::path::PathBuf::from(home).join(".config/apchat/env");

    if !path.exists() {
        anyhow::bail!(
            "WEBEX_APCHAT_SECRET not found. Set env var or add to ~/.config/apchat/env"
        );
    }

    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("Failed to read {}", path.display()))?;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(val) = parse_env_line(trimmed, "WEBEX_APCHAT_SECRET") {
            return Ok(val);
        }
    }

    anyhow::bail!("WEBEX_APCHAT_SECRET not found in ~/.config/apchat/env")
}

/// Parse `KEY=value` (or `KEY="value"`) from a config file line.
pub(crate) fn parse_env_line(line: &str, key: &str) -> Option<String> {
    let mut parts = line.splitn(2, '=');
    let k = parts.next()?.trim();
    let v = parts.next()?.trim();
    if k != key {
        return None;
    }
    let v = if (v.starts_with('"') && v.ends_with('"'))
        || (v.starts_with('\'') && v.ends_with('\''))
    {
        &v[1..v.len() - 1]
    } else {
        v
    };
    Some(v.to_string())
}

/// Parse a `WEBEX_PERMITTED_USERS` value into a list of trimmed email strings.
/// Empty input returns an empty vec.
pub fn parse_permitted_users(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Load permitted users from env var first, then ~/.config/apchat/env.
/// Returns an empty vec if the key is absent (no restrictions).
pub fn load_permitted_users() -> Result<Vec<String>> {
    if let Ok(val) = std::env::var("WEBEX_PERMITTED_USERS") {
        return Ok(parse_permitted_users(&val));
    }

    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    let path = std::path::PathBuf::from(home).join(".config/apchat/env");

    if !path.exists() {
        return Ok(vec![]);
    }

    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("Failed to read {}", path.display()))?;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(val) = parse_env_line(trimmed, "WEBEX_PERMITTED_USERS") {
            return Ok(parse_permitted_users(&val));
        }
    }

    Ok(vec![])
}

// ---------------------------------------------------------------------------
// Request / response types
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct SendMessageBody<'a> {
    #[serde(rename = "toPersonEmail")]
    to_person_email: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    markdown: Option<&'a str>,
}

#[derive(Deserialize)]
pub struct Message {
    pub id: String,
    #[serde(rename = "personEmail")]
    pub person_email: Option<String>,
    pub text: Option<String>,
    pub created: String,
}

#[derive(Deserialize)]
struct MessagesResponse {
    items: Vec<Message>,
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

pub struct WebexClient {
    client: Client,
    token: String,
}

impl WebexClient {
    pub fn new(token: String) -> Self {
        Self {
            client: Client::new(),
            token,
        }
    }

    /// Send a direct message to `email`. Returns the message ID.
    pub fn send_message(&self, email: &str, text: &str, use_markdown: bool) -> Result<String> {
        let body = if use_markdown {
            SendMessageBody {
                to_person_email: email,
                text: None,
                markdown: Some(text),
            }
        } else {
            SendMessageBody {
                to_person_email: email,
                text: Some(text),
                markdown: None,
            }
        };

        let resp = self
            .client
            .post(format!("{}/messages", WEBEX_API_BASE))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .context("Failed to send Webex message")?;

        let status = resp.status();
        let body_text = resp.text().unwrap_or_default();
        if !status.is_success() {
            anyhow::bail!("Send message failed {}: {}", status, body_text);
        }

        let msg: Message =
            serde_json::from_str(&body_text).context("Failed to parse send-message response")?;
        Ok(msg.id)
    }

    /// Get up to `max` recent messages from the 1:1 direct conversation with `email`.
    ///
    /// Uses `GET /messages/direct?personEmail=X` — no room lookup or creation needed.
    pub fn get_messages(&self, email: &str, max: usize) -> Result<Vec<Message>> {
        let url = format!(
            "{}/messages/direct?personEmail={}&max={}",
            WEBEX_API_BASE, email, max
        );
        let resp = self
            .client
            .get(&url)
            .bearer_auth(&self.token)
            .send()
            .context("Failed to get Webex direct messages")?;

        let status = resp.status();
        let body_text = resp.text().unwrap_or_default();
        if !status.is_success() {
            anyhow::bail!("Get messages failed {}: {}", status, body_text);
        }

        let msgs: MessagesResponse =
            serde_json::from_str(&body_text).context("Failed to parse messages response")?;
        Ok(msgs.items)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_simple() {
        assert_eq!(
            parse_env_line("WEBEX_APCHAT_SECRET=abc123", "WEBEX_APCHAT_SECRET"),
            Some("abc123".to_string())
        );
    }

    #[test]
    fn parse_double_quotes() {
        assert_eq!(
            parse_env_line("WEBEX_APCHAT_SECRET=\"abc123\"", "WEBEX_APCHAT_SECRET"),
            Some("abc123".to_string())
        );
    }

    #[test]
    fn parse_single_quotes() {
        assert_eq!(
            parse_env_line("WEBEX_APCHAT_SECRET='abc123'", "WEBEX_APCHAT_SECRET"),
            Some("abc123".to_string())
        );
    }

    #[test]
    fn parse_wrong_key() {
        assert_eq!(
            parse_env_line("OTHER_KEY=abc123", "WEBEX_APCHAT_SECRET"),
            None
        );
    }

    #[test]
    fn parse_no_equals() {
        assert_eq!(parse_env_line("WEBEX_APCHAT_SECRET", "WEBEX_APCHAT_SECRET"), None);
    }

    #[test]
    fn parse_spaces_around_equals() {
        assert_eq!(
            parse_env_line("WEBEX_APCHAT_SECRET = abc123", "WEBEX_APCHAT_SECRET"),
            Some("abc123".to_string())
        );
    }

    #[test]
    fn permitted_users_simple() {
        assert_eq!(
            parse_permitted_users("a@example.com,b@example.com"),
            vec!["a@example.com", "b@example.com"]
        );
    }

    #[test]
    fn permitted_users_with_spaces() {
        assert_eq!(
            parse_permitted_users("a@example.com , b@example.com"),
            vec!["a@example.com", "b@example.com"]
        );
    }

    #[test]
    fn permitted_users_single() {
        assert_eq!(
            parse_permitted_users("only@example.com"),
            vec!["only@example.com"]
        );
    }

    #[test]
    fn permitted_users_empty_string() {
        let result: Vec<String> = parse_permitted_users("");
        assert!(result.is_empty());
    }

    #[test]
    fn permitted_users_trailing_comma() {
        assert_eq!(
            parse_permitted_users("a@example.com,"),
            vec!["a@example.com"]
        );
    }
}
