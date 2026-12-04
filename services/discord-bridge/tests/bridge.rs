//! The bridge run for real against a community server: it joins, is approved and
//! made an admin, its page is opened through the community, a Discord server is
//! linked and a channel paired, and posts cross both ways. Discord is a stand-in
//! answering as its API does, and its gateway's events are handed to the bridge.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    body::Bytes,
    extract::State,
    http::{Method, Uri},
    routing::{any, post},
    Json, Router,
};
use didcomm_agent::{Agent, Identity};
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex as AsyncMutex};
use wyvrn_discord_bridge::{bridge::Bridge, discord::Discord, pages::Pages, server as bridge_server, store::Store as BridgeStore};

const C: &str = "https://wyvrn.app/community/1.0/";
const W: &str = "https://didcomm.org/workflow/1.0/";

/// Discord's API, as far as the bridge uses it: every call kept, to look at.
#[derive(Default)]
struct FakeDiscord {
    calls: Mutex<Vec<(String, String, Value)>>,
    next: Mutex<u64>,
}

async fn fake_discord(State(fake): State<Arc<FakeDiscord>>, method: Method, uri: Uri, body: Bytes) -> Json<Value> {
    let path = uri.path().trim_start_matches("/api").to_string();
    let said: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    fake.calls.lock().unwrap().push((method.to_string(), uri.to_string(), said));
    let id = {
        let mut next = fake.next.lock().unwrap();
        *next += 1;
        format!("{}", 5000 + *next)
    };
    Json(match (method.as_str(), path.as_str()) {
        ("GET", p) if p.ends_with("/channels") => json!([{ "id": "900", "type": 0, "name": "general" }, { "id": "901", "type": 2, "name": "Voice" }]),
        ("GET", p) if p.starts_with("/guilds/") => json!({ "id": "g1", "name": "Pillow Fort" }),
        ("GET", p) if p.starts_with("/channels/") => json!({ "id": "x", "type": 0 }),
        ("POST", p) if p.ends_with("/webhooks") => json!({ "id": "wh1", "token": "tok" }),
        ("POST", p) if p.ends_with("/threads") => json!({ "id": id, "type": 11 }),
        ("POST", p) if p.starts_with("/webhooks/") => json!({ "id": id, "channel_id": "900" }),
        _ => Value::Null,
    })
}

struct Peer {
    agent: Arc<Agent>,
    server: String,
    inbox: AsyncMutex<mpsc::UnboundedReceiver<Value>>,
}

impl Peer {
    async fn start(server: &str) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let agent = Arc::new(Agent::with_endpoint(Identity::generate().unwrap(), &url).unwrap());
        let (sent, inbox) = mpsc::unbounded_channel();
        let app = Router::new()
            .route(
                "/",
                post(|State((agent, sent)): State<(Arc<Agent>, mpsc::UnboundedSender<Value>)>, body: Bytes| async move {
                    let received = agent.receive(&body).await.expect("a message this peer can read");
                    let _ = sent.send(received.message);
                }),
            )
            .with_state((agent.clone(), sent));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { agent, server: server.to_string(), inbox: AsyncMutex::new(inbox) }
    }

    async fn ask(&self, message_type: &str, body: Value) -> Value {
        let message = json!({ "type": message_type, "body": body, "return_route": "all" });
        self.agent.send(&self.server, &message).await.expect("sent").expect("an answer").message
    }

    async fn next_of(&self, message_type: &str) -> Value {
        loop {
            let message = tokio::time::timeout(Duration::from_secs(10), self.inbox.lock().await.recv()).await.unwrap_or_else(|_| panic!("a {message_type} within ten seconds")).unwrap();
            if message["type"] == message_type {
                return message;
            }
        }
    }

    /// Opens or goes on with the bridge's page, and returns what it shows next.
    async fn page(&self, kind: &str, body: Value) -> Value {
        let id = uuid::Uuid::new_v4().to_string();
        self.agent.send(&self.server, &json!({ "type": format!("{W}{kind}"), "id": id, "body": body })).await.unwrap();
        loop {
            let got = tokio::time::timeout(Duration::from_secs(10), self.inbox.lock().await.recv()).await.expect("the page within ten seconds").unwrap();
            if got["thid"] == id.as_str() {
                return got;
            }
        }
    }
}

fn texts(status: &Value) -> String {
    status.to_string()
}

#[tokio::test]
async fn posts_cross_both_ways_once_a_server_is_linked_and_a_channel_paired() {
    // The community.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let config: wyvrn_community::config::Config = toml::from_str(&format!(
        "[server]\nbind = \"unused\"\npublic_url = \"{url}\"\n[identity]\npath = \"unused\"\n[store]\npath = \"unused\"\n[community]\nname = \"The Workshop\"\n"
    ))
    .unwrap();
    let (agent, did_document) = wyvrn_community::server::build_agent(&config, Identity::generate().unwrap()).unwrap();
    let community_did = agent.did();
    let mut community = wyvrn_community::community::Community::new(wyvrn_community::store::Store::in_memory().unwrap(), config.community.clone(), Some(wyvrn_service::profile::Kept::scratch().unwrap())).unwrap();
    community.public_url = url.clone();
    let state = Arc::new(wyvrn_community::server::AppState::new(agent, Default::default(), community, did_document, didcomm_quickstart::default_resolver()));
    tokio::spawn(wyvrn_community::server::run_deliveries(state.clone()));
    let app = wyvrn_community::server::router(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    // Discord's stand-in.
    let fake = Arc::new(FakeDiscord::default());
    let discord_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}/api", discord_listener.local_addr().unwrap());
    let discord_app = Router::new().route("/{*path}", any(fake_discord)).with_state(fake.clone());
    tokio::spawn(async move { axum::serve(discord_listener, discord_app).await.unwrap() });
    let calls = |fake: &Arc<FakeDiscord>| fake.calls.lock().unwrap().clone();

    // The bridge.
    let bridge_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bridge_url = format!("http://{}/", bridge_listener.local_addr().unwrap());
    let bridge_agent = Agent::with_endpoint(Identity::generate().unwrap(), &bridge_url).unwrap();
    let bridge = Arc::new(Bridge::new(bridge_agent, BridgeStore::scratch().unwrap(), Some(Discord::new(&api, "a-token")), "Discord bridge", "Bridges channels"));
    let bridge_state = Arc::new(bridge_server::AppState { bridge: bridge.clone(), pages: Pages::default(), did_document: None });
    let bridge_app = bridge_server::router(bridge_state);
    tokio::spawn(async move { axum::serve(bridge_listener, bridge_app).await.unwrap() });
    let event = |name: &'static str, data: Value| {
        let bridge = bridge.clone();
        async move { bridge.discord_event(name, &data).await.unwrap() }
    };
    event("READY", json!({ "user": { "id": "777" }, "application": { "id": "888" }, "guilds": [] })).await;

    // An admin; the bridge, let in, joins, says it is a bot with a page, and is
    // approved and made an admin.
    let admin = Peer::start(&community_did).await;
    let store = &state.community.store;
    store.set_member(&admin.agent.did(), wyvrn_community::store::Role::Admin, 1).unwrap();
    store.set_member(&bridge.agent.did(), wyvrn_community::store::Role::Member, 1).unwrap();
    admin.agent.send(&community_did, &json!({ "type": "https://didcomm.org/user-profile/1.0/profile", "body": { "profile": { "displayName": "Frosty" } } })).await.unwrap();
    admin.ask(&format!("{C}join"), json!({})).await;
    let made = admin.ask(&format!("{C}create-channel"), json!({ "name": "general" })).await;
    let channel = made["body"]["created"].as_str().unwrap().to_string();
    assert!(bridge.join(&community_did, None).await.unwrap());
    for _ in 0..50 {
        if store.bot_asked(&bridge.agent.did()).unwrap().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let bot_id = store.member_id(&bridge.agent.did(), 1).unwrap();
    admin.ask(&format!("{C}approve-bot"), json!({ "member": bot_id, "approved": true })).await;
    admin.ask(&format!("{C}set-member"), json!({ "did": bridge.agent.did(), "role": "admin" })).await;
    // (Its channels, as the community tells it now it is an admin.)
    bridge.took_community(&community_did, &admin.ask(&format!("{C}join"), json!({})).await["body"]);

    // The page, opened through the community: link a Discord server with a code.
    let template = format!("bot:{bot_id}:discord");
    let opened = admin.page("start", json!({ "template_id": template, "template_version": "1.0" })).await;
    assert!(texts(&opened).contains("Make a code"), "{opened}");
    let instance = opened["body"]["instance_id"].as_str().unwrap().to_string();
    let coded = admin.page("advance", json!({ "instance_id": instance, "event": "link", "input": {} })).await;
    let code = bridge.store.code_of(&community_did, wyvrn_service::now()).unwrap().expect("a code");
    assert!(texts(&coded).contains(&code), "{coded}");
    assert!(texts(&coded).contains("client_id=888"), "the invitation: {coded}");
    // Someone without Manage Server can't link; someone with it can.
    let interaction = |permissions: &str| json!({ "id": "i1", "token": "it", "type": 2, "guild_id": "g1", "member": { "permissions": permissions }, "data": { "name": "wyvrn", "options": [{ "name": "link", "options": [{ "name": "code", "value": code.to_lowercase() }] }] } });
    event("INTERACTION_CREATE", interaction("0")).await;
    assert!(bridge.store.linked(&community_did).unwrap().is_none());
    event("INTERACTION_CREATE", interaction("32")).await;
    assert_eq!(bridge.store.linked(&community_did).unwrap(), Some(("g1".into(), Some("Pillow Fort".into()))));
    let answered = calls(&fake).into_iter().filter(|(_, uri, _)| uri.contains("/interactions/i1/it/callback")).map(|(_, _, body)| body["data"]["content"].as_str().unwrap_or_default().to_string()).collect::<Vec<_>>();
    assert!(answered[0].contains("Manage Server") && answered[1].contains("Linked to The Workshop"), "{answered:?}");

    // Pair the channel with Discord's #general: a webhook is made there.
    let linked = admin.page("advance", json!({ "instance_id": instance, "event": "refresh", "input": {} })).await;
    assert!(texts(&linked).contains("Linked to Pillow Fort"), "{linked}");
    let paired = admin.page("advance", json!({ "instance_id": instance, "event": "pair", "input": { "channel": channel, "discord_channel": "900" } })).await;
    assert!(texts(&paired).contains("is paired with #general"), "{paired}");
    assert!(calls(&fake).iter().any(|(m, uri, _)| m == "POST" && uri.ends_with("/channels/900/webhooks")));
    // Asked as an app asks, to be answered on the connection: the bot's answer is.
    let asked = admin.ask(&format!("{W}status"), json!({ "instance_id": instance })).await;
    assert_eq!(asked["type"], format!("{W}status"), "{asked}");
    assert!(texts(&asked).contains("Unpair"), "{asked}");

    // Said on Discord: posted here under its author, with the badge's details.
    let said = json!({ "id": "1001", "channel_id": "900", "type": 0, "content": "hello from <@42>", "author": { "id": "42", "username": "ann", "global_name": "Ann" }, "member": { "nick": "Annie" }, "mentions": [{ "id": "42", "username": "ann", "global_name": "Ann" }] });
    event("MESSAGE_CREATE", said).await;
    let message = admin.next_of(&format!("{C}message")).await["body"].clone();
    assert_eq!((message["content"].as_str(), message["author"]["name"].as_str()), (Some("hello from @Ann"), Some("Annie")), "{message}");
    assert_eq!((message["bridged"]["from"].as_str(), message["bridged"]["author"]["id"].as_str()), (Some("discord"), Some("42")));
    // Edited and reacted to there.
    event("MESSAGE_UPDATE", json!({ "id": "1001", "channel_id": "900", "content": "hello again" })).await;
    let changed = admin.next_of(&format!("{C}changed")).await["body"].clone();
    assert_eq!(changed["content"], "hello again", "{changed}");
    event("MESSAGE_REACTION_ADD", json!({ "user_id": "43", "channel_id": "900", "message_id": "1001", "emoji": { "id": null, "name": "🎉" }, "member": { "user": { "username": "bo" } } })).await;
    let reacted = admin.next_of(&format!("{C}changed")).await["body"].clone();
    assert_eq!(reacted["reactions"][0]["emoji"], "🎉", "{reacted}");

    // Posted here: sent to Discord through the webhook, as the member, nobody called on.
    let posted = admin.ask(&format!("{C}post"), json!({ "channel": channel, "id": "w1", "content": "hi Discord" })).await;
    assert_eq!(posted["body"]["id"], "w1", "{posted}");
    let mut sent = None;
    for _ in 0..50 {
        sent = calls(&fake).into_iter().find(|(m, uri, _)| m == "POST" && uri.starts_with("/api/webhooks/wh1/tok"));
        if sent.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (_, uri, body) = sent.expect("posted to Discord");
    assert!(uri.contains("wait=true"), "{uri}");
    assert_eq!((body["content"].as_str(), body["username"].as_str()), (Some("hi Discord"), Some("Frosty")), "{body}");
    assert_eq!(body["allowed_mentions"], json!({ "parse": [] }));
    let copy = bridge.store.copy_of_post(&community_did, "w1").unwrap().expect("its copy kept");
    // Its copy coming back from Discord's gateway isn't bridged again.
    event("MESSAGE_CREATE", json!({ "id": copy.discord_message, "channel_id": "900", "type": 0, "webhook_id": "wh1", "content": "hi Discord", "author": { "id": "wh1", "username": "Frosty", "bot": true } })).await;

    // Changed here, reacted to here: the copy follows, the reaction is the bot's.
    admin.ask("https://wyvrn.app/message-edits/1.0/edit", json!({ "to": { "id": "w1" }, "content": "hi Discord, edited" })).await;
    admin.ask("https://wyvrn.app/message-reactions/1.0/reactions", json!({ "to": { "id": "w1" }, "emoji": ["👍"] })).await;
    let mut seen = (false, false);
    for _ in 0..50 {
        let all = calls(&fake);
        seen = (
            all.iter().any(|(m, uri, body)| m == "PATCH" && uri.contains(&format!("/messages/{}", copy.discord_message)) && body["content"] == "hi Discord, edited"),
            all.iter().any(|(m, uri, _)| m == "PUT" && uri.contains(&format!("/messages/{}/reactions/%F0%9F%91%8D/@me", copy.discord_message))),
        );
        if seen == (true, true) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(seen, (true, true), "{:#?}", calls(&fake));

    // Deleted on Discord: taken back here, as its author would.
    event("MESSAGE_DELETE", json!({ "id": "1001", "channel_id": "900" })).await;
    let gone = loop {
        let changed = admin.next_of(&format!("{C}changed")).await["body"].clone();
        if changed["id"] == "discord-1001" && changed["deleted"] == true {
            break changed;
        }
    };
    assert!(gone.get("removed_by").is_none(), "{gone}");
    // Nothing but the one post went to Discord.
    let posts = calls(&fake).into_iter().filter(|(m, uri, _)| m == "POST" && uri.starts_with("/api/webhooks/")).count();
    assert_eq!(posts, 1);
}
