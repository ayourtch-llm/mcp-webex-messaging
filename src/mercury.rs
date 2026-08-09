// Mercury websocket "doorbell" + message queue.
//
// A background thread registers a device with Webex WDM, connects to the
// Mercury websocket, and listens for conversation.activity events.  On each
// post/share event it drains the watched 1:1 conversations via the normal
// REST API (so no KMS/E2E crypto is ever needed) and queues the fresh
// messages.  `drain` then answers from the local queue — instant, and no
// polling traffic to Webex while nothing is happening.
//
// If the websocket is down (ws_healthy == false) `drain` falls back to the
// plain REST drain, i.e. behaves exactly like the pre-websocket version.

use std::collections::HashMap;
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde_json::{json, Value};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::Message as WsMessage;

use crate::webex::WebexClient;

const WDM_DEVICES_URL: &str = "https://wdm-a.wbx2.com/wdm/api/v1/devices";
const DEVICE_NAME: &str = "mcp-webex-messaging";

// ---------------------------------------------------------------------------
// Shared state
// ---------------------------------------------------------------------------

struct Inner {
    /// Formatted result lines ready to hand out, per watched email.
    queues: HashMap<String, Vec<String>>,
    /// Newest `created` timestamp already seen, per email ("" == none yet).
    cursors: HashMap<String, String>,
    /// Emails registered for doorbell-driven draining.
    watched: Vec<String>,
    thread_running: bool,
    ws_healthy: bool,
    // debug counters for webex_ws_status
    events_seen: u64,
    messages_queued: u64,
    reconnects: u64,
    last_event: Option<SystemTime>,
}

struct State {
    inner: Mutex<Inner>,
    cond: Condvar,
}

static STATE: OnceLock<State> = OnceLock::new();

fn state() -> &'static State {
    STATE.get_or_init(|| State {
        inner: Mutex::new(Inner {
            queues: HashMap::new(),
            cursors: HashMap::new(),
            watched: Vec::new(),
            thread_running: false,
            ws_healthy: false,
            events_seen: 0,
            messages_queued: 0,
            reconnects: 0,
            last_event: None,
        }),
        cond: Condvar::new(),
    })
}

// ---------------------------------------------------------------------------
// Public entry: drain with doorbell
// ---------------------------------------------------------------------------

/// Drain new messages from `email`. First call baselines (returns nothing),
/// registers the email for websocket-driven draining and starts the Mercury
/// thread. Later calls pop the local queue, blocking up to `wait_secs` for
/// the doorbell if the queue is empty. Falls back to direct REST drain when
/// the websocket is unhealthy.
pub fn drain(client: &WebexClient, token: &str, email: &str, max: usize, wait_secs: u64) -> Result<String> {
    let st = state();
    ensure_thread(token);

    let registered = {
        let g = st.inner.lock().unwrap();
        g.watched.iter().any(|e| e.eq_ignore_ascii_case(email))
    };

    if !registered {
        // Baseline: remember the newest existing message, replay nothing.
        let messages = client.get_messages(email, max)?;
        let newest = messages
            .iter()
            .map(|m| m.created.clone())
            .max()
            .unwrap_or_default();
        let mut g = st.inner.lock().unwrap();
        g.cursors.insert(email.to_lowercase(), newest);
        g.watched.push(email.to_lowercase());
        return Ok("(no new messages)".to_string());
    }

    let deadline = Instant::now() + Duration::from_secs(wait_secs.min(600));
    let mut g = st.inner.lock().unwrap();
    loop {
        if let Some(q) = g.queues.get_mut(&email.to_lowercase()) {
            if !q.is_empty() {
                let out = q.join("\n");
                q.clear();
                return Ok(out);
            }
        }
        if !g.ws_healthy {
            drop(g);
            return rest_drain(client, email, max);
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok("(no new messages)".to_string());
        }
        let (ng, _) = st.cond.wait_timeout(g, deadline - now).unwrap();
        g = ng;
    }
}

/// Human-readable state of the Mercury websocket, for debugging.
pub fn status() -> String {
    let st = state();
    let g = st.inner.lock().unwrap();
    let last = g
        .last_event
        .and_then(|t| t.elapsed().ok())
        .map(|d| format!("{}s ago", d.as_secs()))
        .unwrap_or_else(|| "never".to_string());
    format!(
        "thread_running={} ws_healthy={} watched={:?} events_seen={} messages_queued={} reconnects={} last_event={}",
        g.thread_running, g.ws_healthy, g.watched, g.events_seen, g.messages_queued, g.reconnects, last
    )
}

/// Format one message as `[created] email: text`, then append one
/// `[attachment saved: ...]` / `[attachment download failed: ...]` line per
/// downloaded file attachment. Text-only messages format exactly as before.
fn format_message_with_attachments(
    client: &WebexClient,
    msg: &crate::webex::Message,
    email: &str,
    dir: &std::path::Path,
) -> String {
    let mut line = format!(
        "[{}] {}: {}",
        msg.created,
        email,
        msg.text.as_deref().unwrap_or("(no text content)")
    );
    for att in client.download_attachments(msg, dir) {
        line.push('\n');
        line.push_str(&att);
    }
    line
}

/// Plain REST drain against the shared cursor (pre-websocket behavior).
fn rest_drain(client: &WebexClient, email: &str, max: usize) -> Result<String> {
    let messages = client.get_messages(email, max)?;
    let key = email.to_lowercase();
    let dir = crate::webex::load_attachment_dir();
    let st = state();
    // Snapshot the cursor, then download/format outside the lock (downloads may
    // be slow and must not block concurrent drain() callers).
    let cursor = st.inner.lock().unwrap().cursors.get(&key).cloned().unwrap_or_default();
    let mut fresh: Vec<String> = messages
        .iter()
        .filter(|m| {
            m.created > cursor
                && m.person_email
                    .as_deref()
                    .is_some_and(|p| p.eq_ignore_ascii_case(email))
        })
        .map(|m| format_message_with_attachments(client, m, email, &dir))
        .collect();
    let mut g = st.inner.lock().unwrap();
    if let Some(newest) = messages.iter().map(|m| m.created.as_str()).max() {
        if newest > cursor.as_str() {
            g.cursors.insert(key, newest.to_string());
        }
    }
    if fresh.is_empty() {
        return Ok("(no new messages)".to_string());
    }
    fresh.sort();
    Ok(fresh.join("\n"))
}

// ---------------------------------------------------------------------------
// Mercury thread
// ---------------------------------------------------------------------------

fn ensure_thread(token: &str) {
    let st = state();
    let mut g = st.inner.lock().unwrap();
    if g.thread_running {
        return;
    }
    g.thread_running = true;
    drop(g);
    let token = token.to_string();
    std::thread::spawn(move || mercury_loop(&token));
}

fn mercury_loop(token: &str) {
    let mut backoff = 2u64;
    loop {
        match run_connection(token) {
            Ok(()) => backoff = 2,
            Err(e) => eprintln!("mercury: connection error: {:#}", e),
        }
        {
            let st = state();
            let mut g = st.inner.lock().unwrap();
            g.ws_healthy = false;
            g.reconnects += 1;
            drop(g);
            st.cond.notify_all();
        }
        std::thread::sleep(Duration::from_secs(backoff));
        backoff = (backoff * 2).min(60);
    }
}

fn run_connection(token: &str) -> Result<()> {
    let ws_url = get_or_register_device(token)?;
    eprintln!("mercury: connecting to {}", ws_url);

    let mut req = tungstenite::client::IntoClientRequest::into_client_request(ws_url.as_str())
        .context("bad websocket url")?;
    req.headers_mut().insert(
        "Authorization",
        format!("Bearer {}", token).parse().unwrap(),
    );
    let (mut socket, _resp) =
        tungstenite::connect(req).context("websocket connect failed")?;

    // Read timeout so the loop can send keepalive pings while idle.
    match socket.get_mut() {
        MaybeTlsStream::Plain(s) => {
            s.set_read_timeout(Some(Duration::from_secs(20))).ok();
        }
        MaybeTlsStream::NativeTls(s) => {
            s.get_mut()
                .set_read_timeout(Some(Duration::from_secs(20)))
                .ok();
        }
        _ => {}
    }

    // Authorize the stream.
    let auth = json!({
        "id": pseudo_uuid(),
        "type": "authorization",
        "data": { "token": format!("Bearer {}", token) }
    });
    socket
        .send(WsMessage::Text(auth.to_string().into()))
        .context("failed to send authorization")?;

    {
        let st = state();
        st.inner.lock().unwrap().ws_healthy = true;
    }
    eprintln!("mercury: connected and authorized");

    let client = WebexClient::new(token.to_string());
    let mut silent = 0u32;
    loop {
        match socket.read() {
            Ok(WsMessage::Text(txt)) => {
                silent = 0;
                debug_frame("text", txt.as_str());
                handle_event(&client, txt.as_str(), &mut socket);
            }
            Ok(WsMessage::Binary(bin)) => {
                silent = 0;
                if let Ok(txt) = std::str::from_utf8(&bin) {
                    debug_frame("binary", txt);
                    handle_event(&client, txt, &mut socket);
                }
            }
            Ok(WsMessage::Ping(p)) => {
                silent = 0;
                socket.send(WsMessage::Pong(p)).ok();
            }
            Ok(WsMessage::Pong(_)) => {
                silent = 0;
            }
            Ok(WsMessage::Close(_)) => {
                anyhow::bail!("server closed websocket");
            }
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                // Idle: keepalive ping; give up after ~2 min of silence.
                silent += 1;
                if silent > 6 {
                    anyhow::bail!("no traffic for ~2 minutes, reconnecting");
                }
                socket.send(WsMessage::Ping(Vec::new().into())).ok();
            }
            Err(e) => return Err(e).context("websocket read failed"),
        }
    }
}

/// Log incoming frames to stderr when MERCURY_DEBUG is set.
fn debug_frame(kind: &str, txt: &str) {
    if std::env::var("MERCURY_DEBUG").is_ok() {
        let snippet: String = txt.chars().take(400).collect();
        eprintln!("mercury: {} frame: {}", kind, snippet);
    }
}

fn handle_event(
    client: &WebexClient,
    txt: &str,
    socket: &mut tungstenite::WebSocket<MaybeTlsStream<std::net::TcpStream>>,
) {
    let Ok(v) = serde_json::from_str::<Value>(txt) else {
        return;
    };
    // Ack so Mercury does not redeliver.
    if let Some(id) = v["id"].as_str() {
        let ack = json!({ "type": "ack", "messageId": id });
        socket.send(WsMessage::Text(ack.to_string().into())).ok();
    }
    let event_type = v["data"]["eventType"].as_str().unwrap_or("");
    if event_type != "conversation.activity" {
        return;
    }
    let verb = v["data"]["activity"]["verb"].as_str().unwrap_or("");
    if verb != "post" && verb != "share" {
        return;
    }
    {
        let st = state();
        let mut g = st.inner.lock().unwrap();
        g.events_seen += 1;
        g.last_event = Some(SystemTime::now());
    }
    drain_watched(client);
}

/// Doorbell rang: REST-drain every watched conversation into the queues.
fn drain_watched(client: &WebexClient) {
    let st = state();
    let watched: Vec<String> = st.inner.lock().unwrap().watched.clone();
    let dir = crate::webex::load_attachment_dir();
    for email in watched {
        let messages = match client.get_messages(&email, 20) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("mercury: drain for {} failed: {:#}", email, e);
                continue;
            }
        };
        // Snapshot the cursor, then download attachments and format outside the
        // lock so slow downloads don't block waiting drain() callers.
        let cursor = st.inner.lock().unwrap().cursors.get(&email).cloned().unwrap_or_default();
        let mut fresh: Vec<(String, String)> = messages
            .iter()
            .filter(|m| {
                m.created > cursor
                    && m.person_email
                        .as_deref()
                        .is_some_and(|p| p.eq_ignore_ascii_case(&email))
            })
            .map(|m| {
                (
                    m.created.clone(),
                    format_message_with_attachments(client, m, &email, &dir),
                )
            })
            .collect();
        let mut g = st.inner.lock().unwrap();
        if let Some(newest) = messages.iter().map(|m| m.created.as_str()).max() {
            if newest > cursor.as_str() {
                g.cursors.insert(email.clone(), newest.to_string());
            }
        }
        if !fresh.is_empty() {
            fresh.sort();
            g.messages_queued += fresh.len() as u64;
            g.queues
                .entry(email.clone())
                .or_default()
                .extend(fresh.into_iter().map(|(_, line)| line));
            st.cond.notify_all();
        }
    }
}

// ---------------------------------------------------------------------------
// WDM device registration
// ---------------------------------------------------------------------------

/// Return a Mercury websocket URL, reusing an existing device registration
/// with our name if one exists (avoids piling up device records).
fn get_or_register_device(token: &str) -> Result<String> {
    let http = reqwest::blocking::Client::new();

    let resp = http
        .get(WDM_DEVICES_URL)
        .bearer_auth(token)
        .send()
        .context("WDM device list request failed")?;
    if resp.status().is_success() {
        let v: Value = resp.json().context("bad WDM device list response")?;
        if let Some(devices) = v["devices"].as_array() {
            for d in devices {
                if d["name"].as_str() == Some(DEVICE_NAME) {
                    if let Some(url) = d["webSocketUrl"].as_str() {
                        return Ok(url.to_string());
                    }
                }
            }
        }
    }

    let body = json!({
        "deviceName": DEVICE_NAME,
        "deviceType": "DESKTOP",
        "localizedModel": "rust",
        "model": "rust",
        "name": DEVICE_NAME,
        "systemName": DEVICE_NAME,
        "systemVersion": env!("CARGO_PKG_VERSION"),
    });
    let resp = http
        .post(WDM_DEVICES_URL)
        .bearer_auth(token)
        .json(&body)
        .send()
        .context("WDM device registration failed")?;
    let status = resp.status();
    let text = resp.text().unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!("WDM device registration failed {}: {}", status, text);
    }
    let v: Value = serde_json::from_str(&text).context("bad WDM registration response")?;
    v["webSocketUrl"]
        .as_str()
        .map(|s| s.to_string())
        .context("WDM registration response missing webSocketUrl")
}

/// UUID-v4-shaped id without pulling in a uuid/rand dependency.
fn pseudo_uuid() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = std::process::id() as u128;
    let mut x = nanos ^ (pid << 64) ^ 0x9e37_79b9_7f4a_7c15_u128;
    // xorshift-ish mix
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    let b = x.to_be_bytes();
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-4{:01x}{:02x}-a{:01x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5],
        b[6] & 0x0f, b[7],
        b[8] & 0x0f, b[9],
        b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pseudo_uuid_shape() {
        let u = pseudo_uuid();
        assert_eq!(u.len(), 36);
        let parts: Vec<&str> = u.split('-').collect();
        assert_eq!(parts.len(), 5);
        assert_eq!(parts[0].len(), 8);
        assert_eq!(parts[1].len(), 4);
        assert_eq!(parts[2].len(), 4);
        assert_eq!(parts[3].len(), 4);
        assert_eq!(parts[4].len(), 12);
        assert!(parts[2].starts_with('4'));
    }

    #[test]
    fn pseudo_uuid_unique() {
        assert_ne!(pseudo_uuid(), pseudo_uuid());
    }
}
