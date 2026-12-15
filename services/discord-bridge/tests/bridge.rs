//! The bridge run for real against a community server: it joins, is approved and
//! made an admin, its page is opened through the community, a Discord server is
//! linked and channels paired, and posts cross both ways. Discord is a stand-in
//! answering as its API and its CDN do, and its gateway's events are handed to the
//! bridge.

use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use axum::{
    body::Bytes,
    extract::State,
    http::{Method, Uri},
    response::{IntoResponse, Response},
    routing::{any, post},
    Json, Router,
};
use didcomm_agent::{Agent, Identity};
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex as AsyncMutex};
use wyvrn_discord_bridge::{bridge::Bridge, discord::Discord, pages::Pages, server as bridge_server, store::Store as BridgeStore};
use wyvrn_service::db::Location;

const C: &str = "https://wyvrn.app/community/1.0/";
const W: &str = "https://didcomm.org/workflow/1.0/";
/// What Discord's CDN serves: a picture of someone, and a file posted there.
const AVATAR: &[u8] = b"\x89PNG avatar bytes";
const PICTURE: &[u8] = b"\x89PNG a picture posted on Discord";

/// Discord's API, as far as the bridge uses it: every call kept, to look at. A
/// call with files is kept as its `payload_json`, with `_files` their names.
#[derive(Default)]
struct FakeDiscord {
    calls: Mutex<Vec<(String, String, Value)>>,
    next: Mutex<u64>,
}

/// A multipart body's `payload_json`, and its files' names.
fn multipart(body: &[u8]) -> Option<Value> {
    let text = String::from_utf8_lossy(body);
    let at = text.find("name=\"payload_json\"")?;
    let from = at + text[at..].find("\r\n\r\n")? + 4;
    let to = from + text[from..].find("\r\n--")?;
    let mut payload: Value = serde_json::from_str(&text[from..to]).ok()?;
    let names: Vec<String> = text.match_indices("filename=\"").map(|(i, m)| text[i + m.len()..].split('"').next().unwrap_or_default().to_string()).collect();
    payload["_files"] = json!(names);
    Some(payload)
}

async fn fake_discord(State(fake): State<Arc<FakeDiscord>>, method: Method, uri: Uri, body: Bytes) -> Response {
    let full = uri.path().to_string();
    if let Some(cdn) = full.strip_prefix("/cdn") {
        return match cdn {
            "/avatars/42/abc.png" => AVATAR.into_response(),
            "/attachments/900/1/photo.png" => PICTURE.into_response(),
            _ => axum::http::StatusCode::NOT_FOUND.into_response(),
        };
    }
    let path = full.trim_start_matches("/api").to_string();
    let said: Value = serde_json::from_slice(&body).ok().or_else(|| multipart(&body)).unwrap_or(Value::Null);
    fake.calls.lock().unwrap().push((method.to_string(), uri.to_string(), said.clone()));
    let id = {
        let mut next = fake.next.lock().unwrap();
        *next += 1;
        format!("{}", 5000 + *next)
    };
    let roles = json!([
        { "id": "g1", "name": "@everyone", "permissions": "0", "mentionable": false },
        { "id": "501", "name": "Moderators", "permissions": "0", "mentionable": false },
        { "id": "502", "name": "Boss", "permissions": (1u64 << 17).to_string(), "mentionable": false }
    ]);
    let forum = json!({ "id": "910", "type": 15, "name": "ideas", "available_tags": [{ "id": "t-bug", "name": "Bug" }, { "id": "t-other", "name": "Other" }] });
    Json(match (method.as_str(), path.as_str()) {
        ("GET", "/guilds/g1/channels") => json!([{ "id": "900", "type": 0, "name": "general" }, { "id": "901", "type": 2, "name": "Voice" }, forum]),
        ("GET", "/guilds/g1/roles") => roles,
        ("GET", "/guilds/g1/scheduled-events") => json!([]),
        // An event as Discord has it once made or changed: what it was told, the bot its maker.
        ("POST", "/guilds/g1/scheduled-events") => {
            let mut made = said.clone();
            made["id"] = json!(id);
            made["guild_id"] = json!("g1");
            made["creator_id"] = json!("777");
            made["status"] = json!(1);
            made
        }
        ("PATCH", p) if p.starts_with("/guilds/g1/scheduled-events/") => {
            let mut changed = said.clone();
            changed["id"] = json!(p.rsplit('/').next().unwrap_or_default());
            changed["guild_id"] = json!("g1");
            changed
        }
        ("GET", p) if p.starts_with("/guilds/") => json!({ "id": "g1", "name": "Pillow Fort", "premium_tier": 0 }),
        ("GET", "/channels/910") => forum,
        ("GET", p) if p.starts_with("/channels/") => json!({ "id": "x", "type": 0 }),
        ("POST", p) if p.ends_with("/webhooks") => {
            let channel = p.trim_start_matches("/channels/").trim_end_matches("/webhooks");
            json!({ "id": format!("wh-{channel}"), "token": "tok" })
        }
        ("POST", p) if p.ends_with("/threads") => json!({ "id": id, "type": 11 }),
        // A forum's new post is a thread of its own, its id the message's.
        ("POST", p) if p.starts_with("/webhooks/") && said["thread_name"].is_string() => json!({ "id": id, "channel_id": id }),
        ("POST", p) if p.starts_with("/webhooks/") => json!({ "id": id, "channel_id": "900" }),
        _ => Value::Null,
    })
    .into_response()
}

struct Peer {
    agent: Arc<Agent>,
    server: String,
    inbox: AsyncMutex<mpsc::UnboundedReceiver<Value>>,
}

impl Peer {
    async fn start(server: &str) -> Self {
        // Peers here are on this machine: the agent POSTs to public addresses only, unless told (LIB-4).
        didcomm_agent::allow_private_hosts();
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

/// A community, Discord's stand-in, the bridge in the community as an approved bot
/// holding Administrator, and an admin.
struct World {
    state: Arc<wyvrn_community::server::AppState>,
    community_did: String,
    fake: Arc<FakeDiscord>,
    cdn: String,
    bridge: Arc<Bridge>,
    admin: Peer,
    bot_id: String,
    /// The bridge's keys and endpoint, Discord's API, and the bridge its endpoint
    /// hands what comes to: to start it again as after a restart.
    bridge_keys: String,
    bridge_url: String,
    api: String,
    serving: Arc<RwLock<Arc<bridge_server::AppState>>>,
}

/// A bridge as `main` makes one: on Discord, with the stand-in's CDN.
fn new_bridge(keys: &str, url: &str, store: BridgeStore, api: &str, cdn: &str) -> Arc<Bridge> {
    let agent = Agent::with_endpoint(Identity::from_json(keys).unwrap(), url).unwrap();
    Arc::new(Bridge::new(agent, store, Some(Discord::new(api, "a-token")), "Discord bridge", "Bridges channels").with_cdn(cdn).with_private_hosts(&["127.0.0.1".to_string()]))
}

impl World {
    async fn start(files: bool, prepare: impl FnOnce(&wyvrn_community::store::Store)) -> Self {
        Self::start_with(files, prepare, BridgeStore::scratch().unwrap()).await
    }

    async fn start_with(files: bool, prepare: impl FnOnce(&wyvrn_community::store::Store), bridge_store: BridgeStore) -> Self {
        // Peers here are on this machine: the agent POSTs to public addresses only, unless told (LIB-4).
        didcomm_agent::allow_private_hosts();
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
        if files {
            community.files = Some(wyvrn_community::files::Files::scratch(&Default::default(), &url).unwrap());
        }
        let state = Arc::new(wyvrn_community::server::AppState::new(agent, Default::default(), community, did_document, didcomm_quickstart::default_resolver()));
        tokio::spawn(wyvrn_community::server::run_deliveries(state.clone()));
        let app = wyvrn_community::server::router(state.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let fake = Arc::new(FakeDiscord::default());
        // Peers here are on this machine: the agent POSTs to public addresses only, unless told (LIB-4).
        didcomm_agent::allow_private_hosts();
        let discord_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", discord_listener.local_addr().unwrap());
        let discord_app = Router::new().route("/{*path}", any(fake_discord)).with_state(fake.clone());
        tokio::spawn(async move { axum::serve(discord_listener, discord_app).await.unwrap() });

        // Peers here are on this machine: the agent POSTs to public addresses only, unless told (LIB-4).
        didcomm_agent::allow_private_hosts();
        let bridge_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bridge_url = format!("http://{}/", bridge_listener.local_addr().unwrap());
        let bridge_keys = Identity::generate().unwrap().to_json().unwrap();
        let (cdn, api) = (format!("{base}/cdn"), format!("{base}/api"));
        let bridge = new_bridge(&bridge_keys, &bridge_url, bridge_store, &api, &cdn);
        let serving = Arc::new(RwLock::new(Arc::new(bridge_server::AppState { bridge: bridge.clone(), pages: Pages::default(), did_document: None })));
        // What comes to its endpoint goes to whichever bridge runs now.
        let bridge_app = Router::new()
            .route(
                "/",
                post(|State(serving): State<Arc<RwLock<Arc<bridge_server::AppState>>>>, body: Bytes| async move {
                    let state = serving.read().unwrap().clone();
                    wyvrn_service::http::receive(Arc::new(bridge_server::BridgeService(state)), body).await
                }),
            )
            .with_state(serving.clone());
        tokio::spawn(async move { axum::serve(bridge_listener, bridge_app).await.unwrap() });
        bridge.discord_event("READY", &json!({ "user": { "id": "777" }, "application": { "id": "888" }, "guilds": [] })).await.unwrap();

        // An admin; the bridge, let in, joins, says it is a bot with a page, and is
        // approved and made an admin.
        let admin = Peer::start(&community_did).await;
        let store = &state.community.store;
        store.set_member(&admin.agent.did(), wyvrn_community::store::Role::Admin, 1).unwrap();
        store.set_member(&bridge.agent.did(), wyvrn_community::store::Role::Member, 1).unwrap();
        admin.agent.send(&community_did, &json!({ "type": "https://didcomm.org/user-profile/1.0/profile", "body": { "profile": { "displayName": "Frosty" } } })).await.unwrap();
        admin.ask(&format!("{C}join"), json!({})).await;
        prepare(store);
        assert!(bridge.join(&community_did, None).await.unwrap());
        for _ in 0..50 {
            if store.bot_asked(&bridge.agent.did()).unwrap().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // It said its name with its picture, and the community took them.
        for _ in 0..50 {
            if store.member(&bridge.agent.did()).unwrap().and_then(|m| m.name).is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(store.member(&bridge.agent.did()).unwrap().and_then(|m| m.name).as_deref(), Some("Discord bridge"));
        let bot_id = store.member_id(&bridge.agent.did(), 1).unwrap();
        admin.ask(&format!("{C}approve-bot"), json!({ "member": bot_id, "approved": true })).await;
        admin.ask(&format!("{C}set-member"), json!({ "did": bridge.agent.did(), "role": "admin" })).await;
        Self { state, community_did, fake, cdn, bridge, admin, bot_id, bridge_keys, bridge_url, api, serving }
    }

    /// The bridge stopped and a fresh one started on its keys and its store's
    /// file: it remembers what it kept, and nothing else.
    async fn restart_bridge(&mut self, store: &Path) {
        let bridge = new_bridge(&self.bridge_keys, &self.bridge_url, BridgeStore::open(&Location::Sqlite(store.to_path_buf())).unwrap(), &self.api, &self.cdn);
        *self.serving.write().unwrap() = Arc::new(bridge_server::AppState { bridge: bridge.clone(), pages: Pages::default(), did_document: None });
        bridge.discord_event("READY", &json!({ "user": { "id": "777" }, "application": { "id": "888" }, "guilds": [] })).await.unwrap();
        self.bridge = bridge;
    }

    /// The community as it tells the bridge now (an admin that bridges).
    async fn tell_bridge(&self) {
        let told = self.bridge.ask(&self.community_did, &format!("{C}join"), json!({})).await.unwrap();
        self.bridge.took_community(&self.community_did, &told);
    }

    async fn event(&self, name: &str, data: Value) {
        self.bridge.discord_event(name, &data).await.unwrap()
    }

    fn calls(&self) -> Vec<(String, String, Value)> {
        self.fake.calls.lock().unwrap().clone()
    }

    /// The first call to Discord `found` picks, waited for.
    async fn call_where(&self, found: impl Fn(&(String, String, Value)) -> bool) -> (String, String, Value) {
        for _ in 0..100 {
            if let Some(call) = self.calls().into_iter().find(|c| found(c)) {
                return call;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("no such call to Discord: {:#?}", self.calls())
    }

    /// The bridge's page opened, a Discord server linked to it: the page's instance.
    async fn linked(&self) -> String {
        let opened = self.admin.page("start", json!({ "template_id": format!("bot:{}:discord", self.bot_id), "template_version": "1.0" })).await;
        let instance = opened["body"]["instance_id"].as_str().unwrap().to_string();
        self.admin.page("advance", json!({ "instance_id": instance, "event": "link", "input": {} })).await;
        let code = self.bridge.store.code_of(&self.community_did, wyvrn_service::now()).unwrap().expect("a code");
        self.event("INTERACTION_CREATE", json!({ "id": "i1", "token": "it", "type": 2, "guild_id": "g1", "member": { "permissions": "32" }, "data": { "name": "wyvrn", "options": [{ "name": "link", "options": [{ "name": "code", "value": code }] }] } })).await;
        instance
    }
}

#[tokio::test]
async fn posts_cross_both_ways_once_a_server_is_linked_and_a_channel_paired() {
    let world = World::start(false, |_| {}).await;
    let World { community_did, bridge, admin, bot_id, .. } = &world;
    let calls = |_: &()| world.calls();
    let event = |name: &'static str, data: Value| world.event(name, data);
    let made = admin.ask(&format!("{C}create-channel"), json!({ "name": "general" })).await;
    let channel = made["body"]["created"].as_str().unwrap().to_string();
    world.tell_bridge().await;
    let community_did = community_did.clone();
    let fake = ();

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
        sent = calls(&fake).into_iter().find(|(m, uri, _)| m == "POST" && uri.starts_with("/api/webhooks/wh-900/tok"));
        if sent.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (_, uri, body) = sent.expect("posted to Discord");
    assert!(uri.contains("wait=true"), "{uri}");
    assert_eq!((body["content"].as_str(), body["username"].as_str()), (Some("hi Discord"), Some("Frosty")), "{body}");
    assert_eq!(body["allowed_mentions"], json!({ "parse": [], "roles": [], "users": [] }));
    let copy = bridge.store.copy_of_post(&community_did, "w1").unwrap().expect("its copy kept");
    // Its copy coming back from Discord's gateway isn't bridged again.
    event("MESSAGE_CREATE", json!({ "id": copy.discord_message, "channel_id": "900", "type": 0, "webhook_id": "wh-900", "content": "hi Discord", "author": { "id": "wh-900", "username": "Frosty", "bot": true } })).await;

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

#[tokio::test]
async fn a_restarted_bridge_keeps_its_open_page_and_asks_the_community_again() {
    let dir = std::env::temp_dir().join(format!("wyvrn-bridge-restart-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("bridge.sqlite");
    let mut world = World::start_with(false, |_| {}, BridgeStore::open(&Location::Sqlite(file.clone())).unwrap()).await;
    let admin = &world.admin;
    let general = admin.ask(&format!("{C}create-channel"), json!({ "name": "general" })).await["body"]["created"].as_str().unwrap().to_string();
    admin.ask(&format!("{C}create-channel"), json!({ "name": "ideas", "kind": "forum", "tags": [{ "name": "Bug" }] })).await;
    world.tell_bridge().await;
    let instance = world.linked().await;
    let paired = world.admin.page("advance", json!({ "instance_id": instance, "event": "pair", "input": { "channel": general, "discord_channel": "900" } })).await;
    assert!(texts(&paired).contains("is paired with #general"), "{paired}");

    // Stopped, and started again on the same file: it knows nothing of the
    // community but what it kept.
    world.restart_bridge(&file).await;
    assert!(world.bridge.channels_of(&world.community_did).is_empty());
    // The page opened before is still open, and drawn as it was: the pair named by
    // its channels' names (the community was asked), the rest offered.
    let page = world.admin.page("advance", json!({ "instance_id": instance, "event": "refresh", "input": {} })).await;
    assert_eq!(page["type"], format!("{W}status"), "{page}");
    assert!(!texts(&page).contains("Open it again"), "{page}");
    assert!(texts(&page).contains("#general  ↔  #general on Discord"), "{page}");
    assert!(!texts(&page).contains(&format!("#{general}")), "a channel named by its id: {page}");
    assert!(texts(&page).contains("This community's channel") && texts(&page).contains("\"label\":\"#ideas\""), "{page}");
    assert!(texts(&page).contains("Pair the 1 matching"), "{page}");
    // Done there: closed, and no longer kept.
    let done = world.admin.page("advance", json!({ "instance_id": instance, "event": "done", "input": {} })).await;
    assert_eq!(done["type"], format!("{W}complete"), "{done}");
    assert!(world.bridge.store.open_page(&instance, wyvrn_service::now()).unwrap().is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn files_pictures_replies_pings_polls_and_forums_cross_and_matching_channels_pair_at_once() {
    use wyvrn_community::discord_roles::Mapped;
    use wyvrn_community::store::RoleDef;
    let world = World::start(true, |store| {
        // A role the Discord role import matched with Discord's "Moderators".
        store.save_role(&RoleDef { id: "mods".into(), name: "Mods".into(), color: None, icon: None, position: 5, permissions: vec![], mentionable: false, hoist: false, self_assignable: false }).unwrap();
        store.set_discord_mapped("role", &Mapped { discord_id: "501".into(), local: Some("mods".into()), name: "Moderators".into(), bot: None }).unwrap();
    })
    .await;
    let (admin, bridge, did) = (&world.admin, &world.bridge, world.community_did.clone());
    // A channel Discord's #general was imported into (named otherwise here), and a forum.
    let lobby = admin.ask(&format!("{C}create-channel"), json!({ "name": "lobby" })).await["body"]["created"].as_str().unwrap().to_string();
    let forum = admin.ask(&format!("{C}create-channel"), json!({ "name": "ideas", "kind": "forum", "tags": [{ "name": "Bug" }, { "name": "Idea" }] })).await;
    let forum_id = forum["body"]["created"].as_str().unwrap().to_string();
    world.state.community.store.set_discord_mapped("channel", &Mapped { discord_id: "900".into(), local: Some(lobby.clone()), name: "general".into(), bot: None }).unwrap();
    world.tell_bridge().await;
    // Only the bridge is told where they came from.
    let told = bridge.ask(&did, &format!("{C}join"), json!({})).await.unwrap();
    let lobby_told = told["channels"].as_array().unwrap().iter().find(|c| c["id"] == lobby.as_str()).unwrap().clone();
    assert_eq!(lobby_told["discord"], "900", "{lobby_told}");
    assert_eq!(told["roles"].as_array().unwrap().iter().find(|r| r["id"] == "mods").unwrap()["discord"], "501");
    let admin_told = admin.ask(&format!("{C}join"), json!({})).await;
    assert!(!texts(&admin_told).contains("\"discord\":\"900\""), "{admin_told}");
    let tags: Vec<Value> = told["channels"].as_array().unwrap().iter().find(|c| c["id"] == forum_id.as_str()).unwrap()["tags"].as_array().unwrap().clone();
    let bug = tags.iter().find(|t| t["name"] == "Bug").unwrap()["id"].as_str().unwrap().to_string();

    // Linked, the page offers to pair both at once: #lobby by the import, #ideas by name.
    let instance = world.linked().await;
    let page = admin.page("advance", json!({ "instance_id": instance, "event": "refresh", "input": {} })).await;
    assert!(texts(&page).contains("Pair the 2 matching"), "{page}");
    // Paired in the background (a server's worth takes minutes): the answer says
    // so at once, and the page says how it ended once it has.
    let pairing = admin.page("advance", json!({ "instance_id": instance, "event": "pair_all", "input": {} })).await;
    assert!(texts(&pairing).contains("Pairing 2 channels"), "{pairing}");
    let mut paired = Value::Null;
    for _ in 0..50 {
        paired = admin.page("advance", json!({ "instance_id": instance, "event": "refresh", "input": {} })).await;
        if texts(&paired).contains("Paired 2") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(texts(&paired).contains("Paired 2: #lobby, #ideas"), "{paired}");
    // Said once: drawn again, the page offers nothing more to pair.
    let again = admin.page("advance", json!({ "instance_id": instance, "event": "refresh", "input": {} })).await;
    assert!(!texts(&again).contains("Paired 2") && !texts(&again).contains("Pair the"), "{again}");
    assert_eq!(bridge.store.pair_on_discord("900").unwrap().unwrap().channel, lobby);
    assert_eq!(bridge.store.pair_on_discord("910").unwrap().unwrap().channel, forum_id);

    // Said on Discord, with a picture, pinging everyone and the moderators (by
    // someone who may): the picture is put here sealed, the author's picture too,
    // and the pings are the community's.
    let said = json!({
        "id": "1001", "channel_id": "900", "guild_id": "g1", "type": 0,
        "content": "@everyone look <@&501>", "mention_everyone": true, "mention_roles": ["501"],
        "author": { "id": "42", "username": "ann", "avatar": "abc" }, "member": { "roles": ["502"] },
        "attachments": [{ "id": "1", "filename": "photo.png", "size": PICTURE.len(), "content_type": "image/png", "width": 4, "height": 3, "url": format!("{}/attachments/900/1/photo.png", world.cdn) }]
    });
    world.event("MESSAGE_CREATE", said).await;
    let message = admin.next_of(&format!("{C}message")).await["body"].clone();
    assert_eq!(message["content"], "@everyone look @Mods", "{message}");
    let called: Vec<&str> = message["mentions"].as_array().unwrap().iter().filter_map(|m| m["who"].as_str()).collect();
    assert!(called.contains(&"everyone") && called.contains(&"role:mods"), "{message}");
    let item = &message["media"][0];
    assert_eq!((item["width"].as_u64(), item["height"].as_u64()), (Some(4), Some(3)), "{message}");
    let link = message["attachments"][0]["data"]["links"][0].as_str().unwrap().to_string();
    let sealed = reqwest::get(&link).await.unwrap().bytes().await.unwrap().to_vec();
    assert_ne!(sealed, PICTURE);
    assert_eq!(wyvrn_discord_bridge::files::open(sealed, &item["ciphering"]).as_deref(), Some(PICTURE));
    let avatar = &message["bridged"]["author"]["avatar"];
    let sealed = reqwest::get(avatar["links"][0].as_str().unwrap()).await.unwrap().bytes().await.unwrap().to_vec();
    assert_eq!(wyvrn_discord_bridge::files::open(sealed, &avatar["ciphering"]).as_deref(), Some(AVATAR), "{avatar}");

    // Someone who may not ping a role that isn't mentionable doesn't call on it.
    world.event("MESSAGE_CREATE", json!({ "id": "1002", "channel_id": "900", "guild_id": "g1", "type": 0, "content": "hey <@&501> and @everyone", "mention_everyone": false, "mention_roles": ["501"], "author": { "id": "43", "username": "bo" }, "member": { "roles": [] } })).await;
    let quiet = admin.next_of(&format!("{C}message")).await["body"].clone();
    assert_eq!(quiet["content"], "hey @Mods and @everyone");
    assert!(quiet["mentions"].as_array().is_none_or(Vec::is_empty), "{quiet}");

    // Someone here who claimed a Discord account: pinged there, they are called
    // on here; called on here, they are pinged there.
    let admin_did = admin.agent.did();
    world.state.community.store.set_claim(&wyvrn_community::claims::Claim { discord_id: "47".into(), did: admin_did, state: "claimed".into(), at: 1, decided_by: None }).unwrap();
    world.tell_bridge().await;
    let told = bridge.ask(&did, &format!("{C}join"), json!({})).await.unwrap();
    let member = told["discord"]["members"].as_array().unwrap().iter().find(|m| m["account"] == "47").unwrap_or_else(|| panic!("{told}"))["member"].as_str().unwrap().to_string();
    world.event("MESSAGE_CREATE", json!({ "id": "1003", "channel_id": "900", "guild_id": "g1", "type": 0, "content": "hi <@47>", "mentions": [{ "id": "47", "username": "frosty" }], "author": { "id": "43", "username": "bo" }, "member": { "roles": [] } })).await;
    let pinged = admin.next_of(&format!("{C}message")).await["body"].clone();
    assert_eq!(pinged["content"], "hi @frosty", "{pinged}");
    assert_eq!(pinged["mentions"], json!([{ "who": member, "name": "frosty" }]), "{pinged}");
    admin.ask(&format!("{C}post"), json!({ "channel": lobby, "id": "w-ping", "content": "@frosty look", "mentions": [{ "who": member, "name": "frosty" }] })).await;
    let (_, _, body) = world.call_where(|(m, uri, body)| m == "POST" && uri.starts_with("/api/webhooks/wh-900/") && body["content"].as_str().is_some_and(|c| c.ends_with(" look"))).await;
    assert_eq!(body["content"], "<@47> look", "{body}");
    assert_eq!(body["allowed_mentions"]["users"], json!(["47"]), "{body}");

    // Posted here: an answer to it, with its picture, calling on everyone and the
    // moderators. On Discord: the picture attached, opened; the answer an embed
    // linking to the message; the pings Discord's.
    let posted = admin.ask(&format!("{C}post"), json!({
        "channel": lobby, "id": "w1", "content": "@everyone @Mods nice",
        "reply_to": { "id": "discord-1001" },
        "mentions": [{ "who": "everyone", "name": "everyone" }, { "who": "role:mods", "name": "Mods" }],
        "media": [item], "attachments": message["attachments"]
    })).await;
    assert_eq!(posted["body"]["id"], "w1", "{posted}");
    let (_, _, body) = world.call_where(|(m, uri, body)| m == "POST" && uri.starts_with("/api/webhooks/wh-900/") && body["content"].as_str().is_some_and(|c| c.contains("nice"))).await;
    assert_eq!(body["content"], "@everyone <@&501> nice", "{body}");
    assert_eq!(body["allowed_mentions"], json!({ "parse": ["everyone"], "roles": ["501"], "users": [] }));
    assert_eq!(body["_files"], json!(["photo.png"]), "{body}");
    let embed = body["embeds"][0]["description"].as_str().unwrap();
    assert!(embed.contains("↪ Replying") && embed.contains("https://discord.com/channels/g1/900/1001"), "{embed}");
    // A file whose bytes aren't the ones its hash names isn't attached (security
    // review 2026-12 (re-review), HOST-R1): the address could answer with anything.
    let mut misnamed = message["attachments"].clone();
    misnamed[0]["data"]["hash"] = json!(wyvrn_files::hash::of_bytes(b"something else"));
    admin.ask(&format!("{C}post"), json!({ "channel": lobby, "id": "w-misnamed", "content": "misnamed", "media": [item], "attachments": misnamed })).await;
    let (_, _, body) = world.call_where(|(m, uri, body)| m == "POST" && uri.starts_with("/api/webhooks/wh-900/") && body["content"].as_str().is_some_and(|c| c.contains("misnamed"))).await;
    assert!(body["_files"].as_array().is_none_or(Vec::is_empty), "{body}");

    // A poll asked here is asked there.
    let ends = wyvrn_service::now() + 2 * 3600;
    admin.ask(&format!("{C}post"), json!({ "channel": lobby, "id": "w-poll", "content": "Lunch?", "poll": { "question": "Lunch?", "answers": [{ "id": "a", "text": "Pizza" }, { "id": "b", "text": "Soup" }], "multiple": false, "ends_at": ends } })).await;
    let (_, _, body) = world.call_where(|(_, _, body)| body["poll"].is_object()).await;
    assert_eq!(body["poll"]["answers"][1]["poll_media"]["text"], "Soup", "{body}");
    assert_eq!(body["poll"]["duration"], 2);

    // A forum post here is a forum post there, its tag Discord's; an answer to it
    // goes in its thread.
    admin.ask(&format!("{C}post"), json!({ "channel": forum_id, "id": "f1", "content": "It crashes", "title": "Crash on start", "tags": [bug] })).await;
    let (_, _, body) = world.call_where(|(_, uri, body)| uri.starts_with("/api/webhooks/wh-910/") && body["thread_name"] == "Crash on start").await;
    assert_eq!(body["applied_tags"], json!(["t-bug"]), "{body}");
    let thread = bridge.store.discord_thread(&did, "f1").unwrap().expect("its thread there");
    admin.ask(&format!("{C}post"), json!({ "channel": forum_id, "id": "f2", "content": "Same here", "thread": "f1" })).await;
    world.call_where(|(_, uri, body)| uri.contains(&format!("thread_id={thread}")) && body["content"] == "Same here").await;

    // A forum post on Discord is one here, titled and tagged; its answers are in it.
    world.event("THREAD_CREATE", json!({ "id": "2001", "parent_id": "910", "type": 11, "name": "Dark mode", "applied_tags": ["t-bug"] })).await;
    world.event("MESSAGE_CREATE", json!({ "id": "2001", "channel_id": "2001", "guild_id": "g1", "type": 0, "content": "Please", "author": { "id": "44", "username": "cy" }, "member": { "roles": [] } })).await;
    let started = loop {
        let got = admin.next_of(&format!("{C}message")).await["body"].clone();
        if got["id"] == "discord-2001" {
            break got;
        }
    };
    assert_eq!((started["channel"].as_str(), started["title"].as_str()), (Some(forum_id.as_str()), Some("Dark mode")), "{started}");
    assert_eq!(started["tags"], json!([bug]));
    world.event("MESSAGE_CREATE", json!({ "id": "2002", "channel_id": "2001", "guild_id": "g1", "type": 0, "content": "+1", "author": { "id": "45", "username": "di" }, "member": { "roles": [] } })).await;
    let answer = loop {
        let got = admin.next_of(&format!("{C}message")).await["body"].clone();
        if got["id"] == "discord-2002" {
            break got;
        }
    };
    assert_eq!(answer["thread"], "discord-2001", "{answer}");
}

/// The community's events as the admin is shown them, waited for until `found`.
async fn events_where(world: &World, found: impl Fn(&[Value]) -> bool) -> Vec<Value> {
    for _ in 0..100 {
        let listed = world.admin.ask(&format!("{C}events-request"), json!({})).await;
        let events = listed["body"]["events"].as_array().cloned().unwrap_or_default();
        if found(&events) {
            return events;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the events never came to be as wanted")
}

#[tokio::test]
async fn events_cross_both_ways_and_the_bridge_s_own_do_not_come_back() {
    let world = World::start(false, |_| {}).await;
    world.tell_bridge().await;
    // Made before the server was linked: brought over when the bridge looks.
    world.admin.ask(&format!("{C}create-event"), json!({ "title": "Early bird", "start": "2030-01-02T03:00:00Z", "timezone": "UTC" })).await;
    world.linked().await;
    world.bridge.events_tick().await;
    let (_, _, early) = world.call_where(|(method, _, said)| method == "POST" && said["name"] == "Early bird").await;
    assert_eq!(early["entity_metadata"]["location"], "Wyvrn");
    assert_eq!(early["scheduled_end_time"], "2030-01-02T04:00:00Z");
    // Looked at again, it is made no second time.
    world.bridge.events_tick().await;
    assert_eq!(world.calls().iter().filter(|(method, _, said)| method == "POST" && said["name"] == "Early bird").count(), 1);

    // Monthly on the 5th, which Discord can't say: its next occurrence alone.
    world.admin.ask(&format!("{C}create-event"), json!({ "title": "Club meeting", "start": "2030-01-05T03:00:00Z", "timezone": "UTC", "recurrence": { "rrule": "FREQ=MONTHLY" } })).await;
    let (_, _, monthly) = world.call_where(|(method, _, said)| method == "POST" && said["name"] == "Club meeting").await;
    assert!(monthly.get("recurrence_rule").is_none());
    assert_eq!(monthly["scheduled_start_time"], "2030-01-05T03:00:00Z");

    // Made on Wyvrn, somewhere else: an external event on Discord.
    let made = world.admin.ask(&format!("{C}create-event"), json!({ "title": "Game night", "description": "Bring snacks", "start": "2030-01-04T03:00:00Z", "end": "2030-01-04T05:00:00Z", "timezone": "UTC", "location": "The park" })).await;
    let event_id = made["body"]["event"]["event_id"].as_str().unwrap().to_string();
    let (_, _, created) = world.call_where(|(method, uri, said)| method == "POST" && uri.ends_with("/guilds/g1/scheduled-events") && said["name"] == "Game night").await;
    assert_eq!(created["name"], "Game night");
    assert_eq!(created["entity_type"], 3);
    assert_eq!(created["entity_metadata"]["location"], "The park");
    assert_eq!(created["scheduled_start_time"], "2030-01-04T03:00:00Z");
    assert_eq!(created["description"], "Bring snacks");
    let discord_id = world.bridge.store.event_of(&world.community_did, &event_id).unwrap().expect("paired").discord_event;

    // Its own event coming back from the gateway makes nothing.
    world.event("GUILD_SCHEDULED_EVENT_CREATE", json!({ "id": discord_id, "guild_id": "g1", "creator_id": "777", "name": "Game night", "scheduled_start_time": "2030-01-04T03:00:00+00:00", "scheduled_end_time": "2030-01-04T05:00:00+00:00", "entity_type": 3, "entity_metadata": { "location": "The park" }, "status": 1 })).await;
    assert_eq!(events_where(&world, |e| e.len() >= 3).await.len(), 3);

    // Renamed on Wyvrn: changed on Discord.
    world.admin.ask(&format!("{C}update-event"), json!({ "event_id": event_id, "title": "Board game night" })).await;
    let (_, _, renamed) = world.call_where(|(method, uri, said)| method == "PATCH" && uri.ends_with(&discord_id) && said["name"] == "Board game night").await;
    assert_eq!(renamed["entity_metadata"]["location"], "The park");

    // Renamed on Discord: changed on Wyvrn; its echo of the bridge's own change isn't.
    world.event("GUILD_SCHEDULED_EVENT_UPDATE", json!({ "id": discord_id, "guild_id": "g1", "creator_id": "777", "name": "Board game night", "description": "Bring snacks", "scheduled_start_time": "2030-01-04T03:00:00+00:00", "scheduled_end_time": "2030-01-04T05:00:00+00:00", "entity_type": 3, "entity_metadata": { "location": "The park" }, "status": 1 })).await;
    world.event("GUILD_SCHEDULED_EVENT_UPDATE", json!({ "id": discord_id, "guild_id": "g1", "creator_id": "777", "name": "Chess night", "description": "Bring snacks", "scheduled_start_time": "2030-01-04T03:00:00+00:00", "scheduled_end_time": "2030-01-04T05:00:00+00:00", "entity_type": 3, "entity_metadata": { "location": "The park" }, "status": 1 })).await;
    let events = events_where(&world, |e| e.iter().any(|e| e["title"] == "Chess night")).await;
    let chess = events.iter().find(|e| e["title"] == "Chess night").unwrap();
    assert_eq!(chess["location"], "The park");
    assert_eq!(chess["description"], "Bring snacks");

    // Cancelled on Wyvrn: cancelled on Discord.
    world.admin.ask(&format!("{C}cancel-event"), json!({ "event_id": event_id })).await;
    world.call_where(|(method, uri, said)| method == "PATCH" && uri.ends_with(&discord_id) && said["status"] == 4).await;

    // Made on Discord, in its voice channel: made on Wyvrn, somewhere it names.
    world.event("GUILD_SCHEDULED_EVENT_CREATE", json!({ "id": "d-2", "guild_id": "g1", "creator_id": "42", "name": "Movie night", "scheduled_start_time": "2030-02-01T03:00:00+00:00", "entity_type": 2, "channel_id": "901", "status": 1, "recurrence_rule": { "start": "2030-02-01T03:00:00+00:00", "frequency": 2, "interval": 1, "by_weekday": [4] } })).await;
    let events = events_where(&world, |e| e.iter().any(|e| e["title"] == "Movie night")).await;
    let movie = events.iter().find(|e| e["title"] == "Movie night").unwrap();
    assert_eq!(movie["location"], "Voice on Discord");
    assert_eq!(movie["recurrence"]["rrule"], "FREQ=WEEKLY;BYDAY=FR");
    assert_eq!(movie["start"], "2030-02-01T03:00:00Z");
    assert_eq!(movie["organizer"], world.bot_id.as_str());

    // Cancelled there before it starts: cancelled here.
    world.event("GUILD_SCHEDULED_EVENT_UPDATE", json!({ "id": "d-2", "guild_id": "g1", "creator_id": "42", "name": "Movie night", "scheduled_start_time": "2030-02-01T03:00:00+00:00", "entity_type": 2, "channel_id": "901", "status": 4 })).await;
    events_where(&world, |e| e.iter().any(|e| e["title"] == "Movie night" && e["status"] == "cancelled")).await;
}
