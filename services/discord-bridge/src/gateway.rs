//! Discord's gateway: the WebSocket the bot is sent what happens over. It says
//! hello with how often to beat, the bot identifies (or resumes a session it had),
//! and from then on beats and is sent events, each passed on as `(name, data)` in
//! the order they came. A connection that drops is made again, resuming where it
//! can; one Discord refuses for good (a bad token, an intent not turned on) stops.

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use reqwest_websocket::{Message, Upgrade};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::discord::{Discord, INTENTS};

/// Close codes after which connecting again can't help.
const FATAL: &[u16] = &[4004, 4010, 4011, 4012, 4013, 4014];

/// A session to resume.
#[derive(Default)]
struct Session {
    id: Option<String>,
    resume_url: Option<String>,
    seq: Option<i64>,
}

/// `wss://` as reqwest takes it.
fn as_https(url: &str) -> String {
    if let Some(rest) = url.strip_prefix("wss://") {
        format!("https://{rest}")
    } else if let Some(rest) = url.strip_prefix("ws://") {
        format!("http://{rest}")
    } else {
        url.to_string()
    }
}

/// Runs the gateway for good, sending events to `events`. `fixed` is a gateway
/// to use rather than the one Discord names (a test's).
pub async fn run(discord: Discord, fixed: Option<String>, events: mpsc::Sender<(String, Value)>) {
    let mut session = Session::default();
    let mut wait = Duration::from_secs(1);
    loop {
        let url = match (&session.resume_url, &fixed) {
            (_, Some(fixed)) => fixed.clone(),
            (Some(resume), None) if session.id.is_some() => resume.clone(),
            _ => match discord.gateway_url().await {
                Ok(url) => url,
                Err(error) => {
                    tracing::warn!(%error, "couldn't find Discord's gateway");
                    tokio::time::sleep(wait).await;
                    wait = (wait * 2).min(Duration::from_secs(120));
                    continue;
                }
            },
        };
        match connect(&discord, &url, &mut session, &events).await {
            Ok(Some(code)) if FATAL.contains(&code) => {
                tracing::error!(code, "Discord closed the gateway for good: check the bot's token and that the Message Content intent is on for it");
                return;
            }
            Ok(_) => wait = Duration::from_secs(1),
            Err(error) => {
                tracing::info!(error = format!("{error:#}"), "the gateway dropped");
                wait = (wait * 2).min(Duration::from_secs(120));
            }
        }
        if events.is_closed() {
            return;
        }
        tokio::time::sleep(wait).await;
    }
}

/// One connection, until it closes: the close code, if Discord gave one.
async fn connect(discord: &Discord, url: &str, session: &mut Session, events: &mpsc::Sender<(String, Value)>) -> anyhow::Result<Option<u16>> {
    let address = format!("{}{}v=10&encoding=json", as_https(url.trim_end_matches('/')), if url.contains('?') { "&" } else { "/?" });
    // HTTP/1.1 only: over TLS reqwest would agree on HTTP/2 with Discord (ALPN), and
    // a websocket upgrade only works on HTTP/1.1 ("websocket upgrade failed").
    let client = reqwest::Client::builder().http1_only().build()?;
    let socket = client.get(&address).upgrade().send().await?.into_websocket().await?;
    let (mut sink, mut stream) = socket.split();
    let mut beat: Option<tokio::time::Interval> = None;
    let mut acked = true;
    loop {
        let next = async {
            match beat.as_mut() {
                Some(beat) => {
                    beat.tick().await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            () = next => {
                if !acked {
                    // No answer to the last beat: a zombie connection.
                    return Ok(None);
                }
                acked = false;
                sink.send(Message::Text(json!({ "op": 1, "d": session.seq }).to_string())).await?;
            }
            frame = stream.next() => {
                let Some(frame) = frame else { return Ok(None) };
                let text = match frame? {
                    Message::Text(text) => text,
                    Message::Close { code, .. } => return Ok(Some(u16::from(code))),
                    _ => continue,
                };
                let Ok(payload) = serde_json::from_str::<Value>(&text) else { continue };
                if let Some(seq) = payload["s"].as_i64() {
                    session.seq = Some(seq);
                }
                match payload["op"].as_i64() {
                    // Hello: beat, then say who this is (or resume).
                    Some(10) => {
                        let every = Duration::from_millis(payload["d"]["heartbeat_interval"].as_u64().unwrap_or(41_250));
                        let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + every.mul_f64(0.5), every);
                        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                        beat = Some(interval);
                        let hello = match (&session.id, session.seq) {
                            (Some(id), Some(seq)) => json!({ "op": 6, "d": { "token": discord.token(), "session_id": id, "seq": seq } }),
                            _ => json!({ "op": 2, "d": { "token": discord.token(), "intents": INTENTS, "properties": { "os": std::env::consts::OS, "browser": "wyvrn-discord-bridge", "device": "wyvrn-discord-bridge" } } }),
                        };
                        sink.send(Message::Text(hello.to_string())).await?;
                    }
                    Some(11) => acked = true,
                    // Asked to beat now.
                    Some(1) => sink.send(Message::Text(json!({ "op": 1, "d": session.seq }).to_string())).await?,
                    // Reconnect; an invalid session, resumable or not.
                    Some(7) => return Ok(None),
                    Some(9) => {
                        if payload["d"] != true {
                            *session = Session::default();
                        }
                        return Ok(None);
                    }
                    Some(0) => {
                        let name = payload["t"].as_str().unwrap_or_default().to_string();
                        if name == "READY" {
                            session.id = payload["d"]["session_id"].as_str().map(str::to_string);
                            session.resume_url = payload["d"]["resume_gateway_url"].as_str().map(str::to_string);
                        }
                        if events.send((name, payload["d"].clone())).await.is_err() {
                            return Ok(None);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}
