//! The bridge's endpoint: communities send it what is posted (it is a member), and
//! its admin page's workflow messages; anyone may ask it, in a basic message, to
//! join a community (`join <community DID> [invite code]`).

use std::sync::Arc;

use axum::{body::Bytes, extract::State, routing::get, Router};
use didcomm_agent::{Agent, Features, Identity};
use serde_json::{json, Value};
use wyvrn_service::{address, http::receive, Incoming, Service};

use crate::bridge::{Bridge, C, PROFILE, REQUEST_PROFILE};
use crate::config::Config;
use crate::pages::{Pages, P};

const BASIC: &str = "https://didcomm.org/basicmessage/2.0/message";

pub struct AppState {
    pub bridge: Arc<Bridge>,
    pub pages: Pages,
    pub did_document: Option<address::Published>,
}

/// The agent for `config`: a bot, as discover-features says.
pub fn build_agent(config: &Config, identity: Identity) -> anyhow::Result<(Agent, Option<address::Published>)> {
    let (agent, document) = address::build_agent(identity, &config.server.public_url, config.server.did_method)?;
    let profile = config.profile.or("BRIDGE", "Discord bridge", "Bridges a community's channels with a Discord server's.");
    let document = document.map(|published| published.with_profile(&profile)).transpose()?;
    let features = Features::standard().with_protocol("https://wyvrn.app/bot-commands/1.0", &["bot"]).with_protocol("https://wyvrn.app/community/1.0", &["member"]);
    Ok((agent.with_features(features), document))
}

pub struct BridgeService(pub Arc<AppState>);

impl Service for BridgeService {
    fn agent(&self) -> &Agent {
        &self.0.bridge.agent
    }

    /// What a community says is taken only from the community, authenticated.
    fn requires_authcrypt(&self) -> bool {
        true
    }

    async fn answer(&self, incoming: &Incoming<'_>) -> anyhow::Result<Option<Value>> {
        let received = incoming.received;
        let Some(sender) = received.sender.clone() else { return Ok(None) };
        let state = &self.0;
        let bridge = &state.bridge;
        if let Some(reply) = bridge.agent.auto_reply(received) {
            return Ok(Some(reply));
        }
        let message_type = received.message_type().to_string();
        let body = received.message["body"].clone();
        if message_type == BASIC {
            return Ok(Some(received.reply(BASIC, json!({ "content": self.asked_to_join(&sender, body["content"].as_str().unwrap_or_default()) }))));
        }
        if !bridge.store.is_community(&sender)? {
            return Ok(None);
        }
        if let Some(kind) = message_type.strip_prefix(P) {
            let (answer_type, answer) = state.pages.handle(bridge, &sender, kind, &body).await;
            return Ok(Some(received.reply(&answer_type, answer)));
        }
        if message_type == REQUEST_PROFILE {
            let mut told = received.reply(PROFILE, bridge.profile());
            told["attachments"] = bridge.profile_attachments();
            return Ok(Some(told));
        }
        // What is posted, in the order it comes, apart from the answer to it.
        let bridge = bridge.clone();
        tokio::spawn(async move {
            let _one = bridge.busy.lock().await;
            let done = match message_type.strip_prefix(C) {
                Some("message") => bridge.wyvrn_post(&sender, &body).await,
                Some("changed") => bridge.wyvrn_changed(&sender, &body).await,
                Some("event") => bridge.wyvrn_event(&sender, &body["event"], false).await,
                Some("community") => {
                    bridge.took_community(&sender, &body);
                    Ok(())
                }
                _ => Ok(()),
            };
            if let Err(error) = done {
                tracing::warn!(community = %sender, kind = %message_type, %error, "couldn't bridge to Discord");
            }
        });
        Ok(None)
    }
}

impl BridgeService {
    /// `join <community DID> [invite code]`, from anyone: the bridge asks to join.
    fn asked_to_join(&self, sender: &str, said: &str) -> String {
        let words: Vec<&str> = said.split_whitespace().collect();
        let (Some(&"join"), Some(community)) = (words.first(), words.get(1)) else {
            return "I bridge Wyvrn communities with Discord servers. To have me in yours, send: join <your community's DID> [an invite code], then approve me as a bot and make me an admin there. Its Bridges page then links a Discord server.".into();
        };
        if !community.starts_with("did:") {
            return "That isn't a community's DID.".into();
        }
        let (bridge, community, invite) = (self.0.bridge.clone(), community.to_string(), words.get(2).map(|s| s.to_string()));
        tracing::info!(%sender, %community, "asked to join a community");
        tokio::spawn(async move {
            match bridge.join(&community, invite.as_deref()).await {
                Ok(let_in) => tracing::info!(%community, let_in, "joined"),
                Err(error) => tracing::warn!(%community, %error, "couldn't join"),
            }
        });
        "Asking to join. Once I'm in, approve me as a bot and make me an admin, and the community's Bridges page offers Discord.".into()
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(|| async { "wyvrn-discord-bridge" }).post(|State(state): State<Arc<AppState>>, body: Bytes| receive(Arc::new(BridgeService(state)), body)))
        .route("/healthz", get(|| async { "ok" }))
        .merge(address::routes(state.bridge.agent.did(), state.did_document.clone()))
        .with_state(state)
}
