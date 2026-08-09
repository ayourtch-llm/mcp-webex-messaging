// Webex REST API client (blocking)

use std::path::{Path, PathBuf};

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

/// Path to the Webex config file: `WEBEX_CONFIG_FILE` env override (a PATH, not a
/// secret) first, else the default `~/.config/apchat/env`. A leading `~` expands
/// to `$HOME`. This lets a second identity (e.g. aymini) point at its own env
/// file — the token stays in that file and never enters the process environment.
fn config_file_path() -> PathBuf {
    if let Ok(p) = std::env::var("WEBEX_CONFIG_FILE") {
        let p = p.trim();
        if !p.is_empty() {
            return expand_tilde(p);
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".config/apchat/env")
}

fn load_from_config_file() -> Result<String> {
    let path = config_file_path();

    if !path.exists() {
        anyhow::bail!(
            "WEBEX_APCHAT_SECRET not found. Set env var or add to {}",
            path.display()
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

    anyhow::bail!("WEBEX_APCHAT_SECRET not found in {}", path.display())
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

    let path = config_file_path();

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
// Attachment directory config
// ---------------------------------------------------------------------------

const DEFAULT_ATTACHMENT_DIR: &str = "webex-inbox";

/// Expand a leading `~` / `~/` to the user's home directory.
fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" || path.starts_with("~/") {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        let rest = path.strip_prefix("~").unwrap_or(path);
        let rest = rest.strip_prefix('/').unwrap_or(rest);
        if rest.is_empty() {
            PathBuf::from(home)
        } else {
            PathBuf::from(home).join(rest)
        }
    } else {
        PathBuf::from(path)
    }
}

/// Read a single `KEY=value` from ~/.config/apchat/env, if present.
fn load_key_from_config_file(key: &str) -> Option<String> {
    let path = config_file_path();
    let content = std::fs::read_to_string(&path).ok()?;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(val) = parse_env_line(trimmed, key) {
            return Some(val);
        }
    }
    None
}

/// Directory into which incoming Webex file attachments are downloaded.
///
/// `WEBEX_ATTACHMENT_DIR` env var first, then the same key in
/// ~/.config/apchat/env, then the default `~/webex-inbox`. A leading `~`
/// is expanded to `$HOME`.
pub fn load_attachment_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("WEBEX_ATTACHMENT_DIR") {
        let dir = dir.trim();
        if !dir.is_empty() {
            return expand_tilde(dir);
        }
    }
    if let Some(dir) = load_key_from_config_file("WEBEX_ATTACHMENT_DIR") {
        let dir = dir.trim();
        if !dir.is_empty() {
            return expand_tilde(dir);
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(DEFAULT_ATTACHMENT_DIR)
}

// ---------------------------------------------------------------------------
// Attachment filename helpers
// ---------------------------------------------------------------------------

/// Decode `%XX` percent-escapes in an RFC 5987 filename value; leaves other
/// bytes untouched. Best-effort — invalid escapes are passed through.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Extract the filename from a `Content-Disposition` header value. Handles both
/// `filename="foo.pdf"` and RFC 5987 `filename*=UTF-8''foo%20bar.pdf`.
pub(crate) fn parse_content_disposition_filename(cd: &str) -> Option<String> {
    // Prefer the extended `filename*=` form.
    for part in cd.split(';') {
        let part = part.trim();
        if let Some(rest) = part.strip_prefix("filename*=") {
            if let Some(idx) = rest.rfind("''") {
                let decoded = percent_decode(&rest[idx + 2..]);
                if !decoded.is_empty() {
                    return Some(decoded);
                }
            } else if !rest.is_empty() {
                return Some(percent_decode(rest));
            }
        }
    }
    for part in cd.split(';') {
        let part = part.trim();
        if let Some(rest) = part.strip_prefix("filename=") {
            let v = rest.trim().trim_matches('"').trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// Reduce an arbitrary server-supplied name to a safe single path component.
pub(crate) fn sanitize_filename(name: &str) -> String {
    // Keep only the final path component; drop any directory parts.
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let cleaned: String = base
        .chars()
        .map(|c| if c.is_control() { '_' } else { c })
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "attachment".to_string()
    } else {
        cleaned.to_string()
    }
}

/// A short, filesystem-safe token derived from the Webex message id, used to
/// disambiguate colliding attachment filenames (deterministic, no wall-clock).
fn short_msg_id(msg: &Message) -> String {
    let alnum: String = msg.id.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    let n = alnum.len();
    let tail = if n > 10 { &alnum[n - 10..] } else { &alnum[..] };
    if tail.is_empty() {
        "msg".to_string()
    } else {
        tail.to_string()
    }
}

/// Pick a non-colliding path in `dir` for `filename`. On collision, prefix the
/// short message id, then a numeric suffix as a last resort.
fn unique_path(dir: &Path, filename: &str, msg: &Message) -> PathBuf {
    let base = dir.join(filename);
    if !base.exists() {
        return base;
    }
    let short = short_msg_id(msg);
    let candidate = dir.join(format!("{}-{}", short, filename));
    if !candidate.exists() {
        return candidate;
    }
    for n in 1u32.. {
        let candidate = dir.join(format!("{}-{}-{}", short, n, filename));
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!("exhausted numeric suffixes")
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
    /// Content URLs of any file attachments (e.g.
    /// `https://webexapis.com/v1/contents/<id>`). Absent for text-only messages.
    #[serde(default)]
    pub files: Option<Vec<String>>,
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

    /// Download every file attachment on `msg` into `dir`, returning one
    /// reference line per file for surfacing to the agent:
    /// `[attachment saved: <abs>]` on success, or
    /// `[attachment download failed: <reason>]` on error.
    ///
    /// Never panics; text-only messages (no `files`) return an empty vec. The
    /// caller is responsible for only invoking this for permitted senders.
    pub fn download_attachments(&self, msg: &Message, dir: &Path) -> Vec<String> {
        let files = match msg.files.as_ref() {
            Some(f) if !f.is_empty() => f,
            _ => return Vec::new(),
        };

        if let Err(e) = std::fs::create_dir_all(dir) {
            return files
                .iter()
                .map(|_| {
                    format!(
                        "[attachment download failed: cannot create {}: {}]",
                        dir.display(),
                        e
                    )
                })
                .collect();
        }

        files
            .iter()
            .enumerate()
            .map(|(idx, url)| match self.download_one(url, msg, idx, dir) {
                Ok(path) => format!("[attachment saved: {}]", path.display()),
                Err(e) => format!("[attachment download failed: {:#}]", e),
            })
            .collect()
    }

    /// Download a single content URL to `dir`, returning the absolute saved path.
    fn download_one(&self, url: &str, msg: &Message, idx: usize, dir: &Path) -> Result<PathBuf> {
        let resp = self
            .client
            .get(url)
            .bearer_auth(&self.token)
            .send()
            .with_context(|| format!("request failed for {}", url))?;

        let status = resp.status();
        if !status.is_success() {
            anyhow::bail!("HTTP {} for {}", status, url);
        }

        let filename = resp
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_disposition_filename)
            .map(|f| sanitize_filename(&f))
            .unwrap_or_else(|| {
                // No/unusable Content-Disposition: derive from URL tail + index.
                let tail = url.rsplit('/').next().unwrap_or("attachment");
                sanitize_filename(&format!("{}-{}", sanitize_filename(tail), idx))
            });

        let bytes = resp
            .bytes()
            .with_context(|| format!("failed to read body for {}", url))?;

        let path = unique_path(dir, &filename, msg);
        std::fs::write(&path, &bytes)
            .with_context(|| format!("failed to write {}", path.display()))?;

        // Prefer a fully-resolved absolute path so the agent can open it directly.
        Ok(std::fs::canonicalize(&path).unwrap_or(path))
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

    // --- attachment helpers ---

    #[test]
    fn cd_plain_quoted_filename() {
        assert_eq!(
            parse_content_disposition_filename("attachment; filename=\"report.pdf\""),
            Some("report.pdf".to_string())
        );
    }

    #[test]
    fn cd_unquoted_filename() {
        assert_eq!(
            parse_content_disposition_filename("attachment; filename=report.pdf"),
            Some("report.pdf".to_string())
        );
    }

    #[test]
    fn cd_extended_filename_star() {
        assert_eq!(
            parse_content_disposition_filename(
                "attachment; filename*=UTF-8''my%20file%20%C3%A9.txt"
            ),
            Some("my file é.txt".to_string())
        );
    }

    #[test]
    fn cd_none_when_absent() {
        assert_eq!(parse_content_disposition_filename("inline"), None);
    }

    #[test]
    fn sanitize_strips_path_traversal() {
        assert_eq!(sanitize_filename("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_filename("a/b/c.txt"), "c.txt");
        assert_eq!(sanitize_filename(".."), "attachment");
        assert_eq!(sanitize_filename(""), "attachment");
    }

    #[test]
    fn attachment_dir_env_overrides() {
        unsafe { std::env::set_var("WEBEX_ATTACHMENT_DIR", "/tmp/webex-test-dir") };
        assert_eq!(load_attachment_dir(), PathBuf::from("/tmp/webex-test-dir"));
        unsafe { std::env::remove_var("WEBEX_ATTACHMENT_DIR") };
    }

    #[test]
    fn expand_tilde_basic() {
        unsafe { std::env::set_var("HOME", "/home/tester") };
        assert_eq!(expand_tilde("~/webex-inbox"), PathBuf::from("/home/tester/webex-inbox"));
        assert_eq!(expand_tilde("~"), PathBuf::from("/home/tester"));
        assert_eq!(expand_tilde("/abs/path"), PathBuf::from("/abs/path"));
    }

    #[test]
    fn download_attachments_empty_for_text_only() {
        let msg = Message {
            id: "id1".to_string(),
            person_email: Some("a@example.com".to_string()),
            text: Some("hi".to_string()),
            created: "2026-01-01T00:00:00.000Z".to_string(),
            files: None,
        };
        let client = WebexClient::new("fake".to_string());
        assert!(client
            .download_attachments(&msg, std::path::Path::new("/tmp"))
            .is_empty());
    }
}
