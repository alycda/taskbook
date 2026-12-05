//! Phoenix channel connection loop for one Realtime channel: connect, join,
//! heartbeat, token rotation, reconnect with backoff.
//!
//! Timings follow realtime-js `RealtimeClient`: 25s heartbeat; a heartbeat
//! still unanswered at the next tick closes the socket ("heartbeat timeout")
//! and reconnects; reconnect delays step through 1s, 2s, 5s, 10s and then
//! stay at 10s. Unlike phoenix.js, a channel error or close is not
//! rejoined in place: with one channel per socket, the client reconnects the
//! socket, which costs the same and leaves one recovery path to get right.
//! The token is re-read on every heartbeat (realtime-js `setAuth` on
//! heartbeat) and pushed as `access_token` when it changed, so the server
//! never closes the channel for an expired JWT.

use std::future::Future;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::time::{interval_at, sleep, Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::Message as WsMessage;

use super::protocol::{self, event, Message, PostgresChange, PostgresChangesFilter, Reply};

pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(25);
pub const JOIN_TIMEOUT: Duration = Duration::from_secs(10);
const RECONNECT_INTERVALS: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
];
const RECONNECT_FALLBACK: Duration = Duration::from_secs(10);

/// realtime-js default `reconnectAfterMs`; `tries` starts at 1.
pub fn reconnect_after(tries: u32) -> Duration {
    RECONNECT_INTERVALS
        .get(tries.saturating_sub(1) as usize)
        .copied()
        .unwrap_or(RECONNECT_FALLBACK)
}

/// Supplies the current access token; called before every connect and on
/// every heartbeat, so it should be cheap when the token is still fresh.
pub trait TokenSource: Send + Sync + 'static {
    fn token(&self) -> impl Future<Output = Result<String, String>> + Send;
}

#[derive(Debug, Clone)]
pub struct ChannelConfig {
    /// Full websocket URL including `apikey` and `vsn` query params.
    pub url: String,
    /// `realtime:<name>`.
    pub topic: String,
    pub bindings: Vec<PostgresChangesFilter>,
    pub heartbeat_interval: Duration,
    pub join_timeout: Duration,
}

/// What the loop reports to its consumer.
#[derive(Debug, Clone)]
pub enum ChannelEvent {
    /// Joined (initially or after reconnect). Changes committed while
    /// disconnected were missed: consumers must resynchronize.
    Joined,
    Change(Box<PostgresChange>),
    /// Connection lost or join failed; a reconnect is scheduled after `retry_in`.
    Disconnected {
        reason: String,
        retry_in: Duration,
    },
}

/// Why a single connection ended.
enum End {
    /// Consumer went away; stop for good.
    Stop,
    /// Retry; `joined` says whether this attempt got as far as a join.
    Retry { reason: String, joined: bool },
}

/// Run until `events` is closed by the consumer. Never returns an error:
/// every failure becomes a `Disconnected` event plus a backoff.
pub async fn run<T: TokenSource>(
    cfg: ChannelConfig,
    tokens: T,
    events: mpsc::UnboundedSender<ChannelEvent>,
) {
    let mut tries: u32 = 0;
    loop {
        match connect_once(&cfg, &tokens, &events).await {
            End::Stop => return,
            End::Retry { reason, joined } => {
                // A connection that joined resets the backoff, like phoenix.js
                // resetting `reconnectTimer` on open.
                tries = if joined { 1 } else { tries + 1 };
                let retry_in = reconnect_after(tries);
                if events
                    .send(ChannelEvent::Disconnected { reason, retry_in })
                    .is_err()
                {
                    return;
                }
                tokio::select! {
                    _ = sleep(retry_in) => {}
                    _ = events.closed() => return,
                }
            }
        }
    }
}

struct Refs(u64);

impl Refs {
    /// phoenix.js `makeRef`: monotonically increasing decimal strings.
    fn next(&mut self) -> String {
        self.0 = self.0.wrapping_add(1);
        self.0.to_string()
    }
}

async fn connect_once<T: TokenSource>(
    cfg: &ChannelConfig,
    tokens: &T,
    events: &mpsc::UnboundedSender<ChannelEvent>,
) -> End {
    let retry = |reason: String, joined: bool| End::Retry { reason, joined };

    let mut token = match tokens.token().await {
        Ok(t) => t,
        Err(e) => return retry(format!("no access token: {e}"), false),
    };

    let (ws, _resp) = match tokio_tungstenite::connect_async(cfg.url.as_str()).await {
        Ok(ok) => ok,
        Err(e) => return retry(format!("connect failed: {e}"), false),
    };
    let (mut sink, mut stream) = ws.split();

    let mut refs = Refs(0);
    let join_ref = refs.next();
    let join = protocol::join(&cfg.topic, join_ref.clone(), &cfg.bindings, &token);
    if let Err(e) = sink.send(WsMessage::text(join.encode())).await {
        return retry(format!("send join failed: {e}"), false);
    }

    let mut heartbeat = interval_at(
        Instant::now() + cfg.heartbeat_interval,
        cfg.heartbeat_interval,
    );
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut pending_heartbeat: Option<String> = None;
    let join_deadline = sleep(cfg.join_timeout);
    tokio::pin!(join_deadline);
    let mut joined = false;

    let end = loop {
        tokio::select! {
            frame = stream.next() => {
                let text = match frame {
                    Some(Ok(WsMessage::Text(t))) => t,
                    // tungstenite answers pings itself while we keep reading.
                    Some(Ok(WsMessage::Ping(_) | WsMessage::Pong(_) | WsMessage::Frame(_))) => continue,
                    // vsn 2.0.0 binary frames are user broadcasts; not subscribed.
                    Some(Ok(WsMessage::Binary(_))) => continue,
                    Some(Ok(WsMessage::Close(c))) => {
                        break retry(format!("server closed socket: {c:?}"), joined)
                    }
                    Some(Err(e)) => break retry(format!("socket error: {e}"), joined),
                    None => break retry("socket closed".into(), joined),
                };
                let msg = match protocol::decode(text.as_str()) {
                    Ok(m) => m,
                    Err(_) => continue, // Unknown frame shape: ignore, like phoenix.js.
                };
                match handle(cfg, &join_ref, &mut joined, &mut pending_heartbeat, msg) {
                    Handled::Continue => {}
                    Handled::Emit(ev) => {
                        if events.send(ev).is_err() {
                            break End::Stop;
                        }
                    }
                    Handled::Fail(reason) => break retry(reason, joined),
                }
            }
            _ = heartbeat.tick() => {
                if pending_heartbeat.is_some() {
                    break retry("heartbeat timeout".into(), joined);
                }
                let r = refs.next();
                pending_heartbeat = Some(r.clone());
                if let Err(e) = sink.send(WsMessage::text(protocol::heartbeat(r).encode())).await {
                    break retry(format!("send heartbeat failed: {e}"), joined);
                }
                // Rotate the channel's token before the server expires it.
                match tokens.token().await {
                    Ok(t) if t != token => {
                        token = t;
                        if joined {
                            let m = protocol::access_token(&cfg.topic, join_ref.clone(), refs.next(), &token);
                            if let Err(e) = sink.send(WsMessage::text(m.encode())).await {
                                break retry(format!("send access_token failed: {e}"), joined);
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(e) => break retry(format!("token refresh failed: {e}"), joined),
                }
            }
            _ = &mut join_deadline, if !joined => {
                break retry("join timed out".into(), false);
            }
            _ = events.closed() => break End::Stop,
        }
    };

    // Best effort: leave the channel and close the socket cleanly.
    if joined {
        let leave = protocol::leave(&cfg.topic, join_ref.clone(), refs.next());
        let _ = sink.send(WsMessage::text(leave.encode())).await;
    }
    let _ = sink.close().await;
    end
}

enum Handled {
    Continue,
    Emit(ChannelEvent),
    Fail(String),
}

fn handle(
    cfg: &ChannelConfig,
    join_ref: &str,
    joined: &mut bool,
    pending_heartbeat: &mut Option<String>,
    msg: Message,
) -> Handled {
    if msg.topic == protocol::PHOENIX_TOPIC {
        if msg.event == event::REPLY && msg.r#ref.is_some() && msg.r#ref == *pending_heartbeat {
            *pending_heartbeat = None;
        }
        return Handled::Continue;
    }
    if msg.topic != cfg.topic {
        return Handled::Continue;
    }
    // phoenix.js `isMember`: drop frames addressed to an earlier join.
    if msg.join_ref.as_deref().is_some_and(|jr| jr != join_ref) {
        return Handled::Continue;
    }

    match msg.event.as_str() {
        event::REPLY if msg.r#ref.as_deref() == Some(join_ref) => {
            match protocol::parse_reply(&msg.payload) {
                Some(Reply::Ok(response)) => {
                    match protocol::match_bindings(&cfg.bindings, &response) {
                        Ok(_ids) => {
                            *joined = true;
                            Handled::Emit(ChannelEvent::Joined)
                        }
                        Err(e) => Handled::Fail(e),
                    }
                }
                Some(Reply::Error(response)) => Handled::Fail(format!("join rejected: {response}")),
                None => Handled::Fail(format!("malformed join reply: {}", msg.payload)),
            }
        }
        event::POSTGRES_CHANGES => match serde_json::from_value::<PostgresChange>(msg.payload) {
            Ok(change) => Handled::Emit(ChannelEvent::Change(Box::new(change))),
            Err(_) => Handled::Continue,
        },
        // `{"status":"error","extension":"postgres_changes"|"system","message":..}`
        // e.g. failed replication subscription or "Token has expired".
        event::SYSTEM if msg.payload.get("status").and_then(Value::as_str) == Some("error") => {
            let m = msg
                .payload
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("system error");
            Handled::Fail(format!("realtime: {m}"))
        }
        event::ERROR => Handled::Fail("channel error".into()),
        event::CLOSE => Handled::Fail("channel closed by server".into()),
        // Replies to access_token pushes, presence/broadcast, info `system`.
        _ => Handled::Continue,
    }
}

/// `https://<ref>.supabase.co` -> `wss://<ref>.supabase.co/realtime/v1/websocket?apikey=..&vsn=2.0.0`
pub fn websocket_url(project_url: &str, anon_key: &str) -> String {
    let base = project_url.trim_end_matches('/');
    let ws_base = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base.to_string()
    };
    format!(
        "{ws_base}/realtime/v1/websocket?apikey={}&vsn={}",
        urlencode(anon_key),
        protocol::VSN
    )
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_backoff_matches_realtime_js() {
        let ms: Vec<u128> = (1..=6).map(|t| reconnect_after(t).as_millis()).collect();
        assert_eq!(ms, vec![1000, 2000, 5000, 10000, 10000, 10000]);
        assert_eq!(reconnect_after(0).as_millis(), 1000);
    }

    #[test]
    fn websocket_url_from_project_url() {
        assert_eq!(
            websocket_url("https://abc.supabase.co/", "ey.J+k/="),
            "wss://abc.supabase.co/realtime/v1/websocket?apikey=ey.J%2Bk%2F%3D&vsn=2.0.0"
        );
        assert_eq!(
            websocket_url("http://127.0.0.1:54321", "k"),
            "ws://127.0.0.1:54321/realtime/v1/websocket?apikey=k&vsn=2.0.0"
        );
    }
}
