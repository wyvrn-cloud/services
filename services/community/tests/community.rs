//! The server run for real: its HTTP endpoint, and members' agents that talk to it
//! over DIDComm from endpoints of their own.

use std::sync::Arc;
use std::time::Duration;

use axum::{body::Bytes, extract::State, routing::post, Router};
use didcomm_agent::{Agent, Identity};
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex};
use wyvrn_community::{
    community::Community,
    server::{self, AppState},
    store::Store,
};

const C: &str = "https://wyvrn.app/community/1.0/";
const W: &str = "https://didcomm.org/workflow/1.0/";
const PROBLEM: &str = "https://didcomm.org/report-problem/2.0/problem-report";

/// Someone with an app: an agent reachable at an address of its own, and everything
/// it has been sent there.
struct Peer {
    agent: Arc<Agent>,
    server: String,
    inbox: Mutex<mpsc::UnboundedReceiver<Value>>,
}

impl Peer {
    async fn start(server: &Running) -> Self {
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
        Self { agent, server: server.did.clone(), inbox: Mutex::new(inbox) }
    }

    /// Someone whose `did:peer:4` is at least `length` characters long, as an
    /// account with many devices has (its document says much more than one key and
    /// an endpoint: here, an endpoint with a long query).
    async fn start_long(server: &Running, identity: Identity, length: usize) -> Self {
        // Peers here are on this machine: the agent POSTs to public addresses only, unless told (LIB-4).
        didcomm_agent::allow_private_hosts();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/?{}", listener.local_addr().unwrap(), "p".repeat(length * 3 / 4));
        let did = identity.did(&url).unwrap();
        assert!(did.len() >= length, "{}", did.len());
        let agent = Arc::new(Agent::with_did(identity, &did));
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
        Self { agent, server: server.did.clone(), inbox: Mutex::new(inbox) }
    }

    fn did(&self) -> String {
        self.agent.did()
    }

    /// Says something to the server and returns what it answers.
    async fn ask(&self, message_type: &str, body: Value) -> Value {
        let message = json!({ "type": message_type, "body": body, "return_route": "all" });
        self.agent.send(&self.server, &message).await.expect("sent").expect("an answer").message
    }

    async fn community(&self, kind: &str, body: Value) -> Value {
        self.ask(&format!("{C}{kind}"), body).await
    }

    async fn workflow(&self, kind: &str, body: Value) -> Value {
        self.ask(&format!("{W}{kind}"), body).await
    }

    /// The next message of `message_type` the server sent this peer unasked.
    async fn next_of(&self, message_type: &str) -> Value {
        loop {
            let message = tokio::time::timeout(Duration::from_secs(10), self.inbox.lock().await.recv())
                .await
                .unwrap_or_else(|_| panic!("a {message_type} within ten seconds"))
                .expect("the inbox to be open");
            if message["type"] == message_type {
                return message;
            }
        }
    }

    async fn next_message(&self) -> Value {
        self.next_of(&format!("{C}message")).await["body"].clone()
    }

    /// Nothing more arrives (but the server asking once for a profile it doesn't hold).
    async fn nothing_more(&self) {
        while let Ok(got) = tokio::time::timeout(Duration::from_millis(400), self.inbox.lock().await.recv()).await {
            if got.as_ref().is_some_and(|message| message["type"] == "https://didcomm.org/user-profile/1.0/request-profile") {
                continue;
            }
            panic!("expected nothing more, got {got:?}");
        }
    }
}

struct Running {
    did: String,
    url: String,
    state: Arc<AppState>,
}

impl Running {
    /// `peer`'s member id: how the server names them to everyone else.
    fn id(&self, peer: &Peer) -> String {
        self.state.community.store.member_id(&peer.did(), 1).unwrap()
    }

    /// Lets `peers` in: the first as an admin, the rest as members.
    fn admit(&self, peers: &[&Peer]) {
        for (n, peer) in peers.iter().enumerate() {
            let role = if n == 0 { wyvrn_community::store::Role::Admin } else { wyvrn_community::store::Role::Member };
            self.state.community.store.set_member(&peer.did(), role, 1).unwrap();
        }
    }
}

async fn start_server(settings: &str) -> Running {
    start_server_with(settings, false).await
}

/// A server, keeping the files members attach where `files` says so.
async fn start_server_with(settings: &str, files: bool) -> Running {
    // Peers here are on this machine: the agent POSTs to public addresses only, unless told (LIB-4).
    didcomm_agent::allow_private_hosts();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let config: wyvrn_community::config::Config = toml::from_str(&format!(
        "[server]\nbind = \"unused\"\npublic_url = \"{url}\"\n[identity]\npath = \"unused\"\n[store]\npath = \"unused\"\n[community]\nname = \"The Workshop\"\n{settings}\n"
    ))
    .unwrap();
    let (agent, did_document) = server::build_agent(&config, Identity::generate().unwrap()).unwrap();
    let did = agent.did();
    let mut community = Community::new(Store::in_memory().unwrap(), config.community.clone(), Some(wyvrn_service::profile::Kept::scratch().unwrap())).unwrap().with_voice(config.voice.clone());
    community.public_url = url.clone();
    community.signing_seed = Some([9u8; 32]);
    let assistant = config.assistant.clone().map(wyvrn_community::assistant::Assistant::new);
    community.assistant = assistant.as_ref().map(wyvrn_community::assistant::Assistant::listing);
    if files {
        community.files = Some(wyvrn_community::files::Files::scratch(&Default::default(), &url).unwrap());
        community.expressions = Some(wyvrn_community::expressions::Expressions::scratch(&url, &config.community).unwrap());
    }
    let state = AppState::new(agent, Default::default(), community, did_document, didcomm_quickstart::default_resolver());
    let state = Arc::new(match assistant {
        Some(assistant) => state.with_assistant(assistant),
        None => state,
    });
    tokio::spawn(server::run_deliveries(state.clone()));
    let app = server::router(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Running { did, url, state }
}

fn kind(message: &Value) -> &str {
    message["type"].as_str().unwrap_or_default().rsplit('/').next().unwrap_or_default()
}

/// Opens a channel as `admin` and returns its id.
async fn open_channel(admin: &Peer, name: &str) -> String {
    let made = admin.community("create-channel", json!({ "name": name })).await;
    assert_eq!(kind(&made), "community", "{made}");
    made["body"]["created"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn someone_not_let_in_is_told_so_and_nothing_else() {
    let server = start_server("").await;
    let admin = Peer::start(&server).await;
    let stranger = Peer::start(&server).await;
    server.admit(&[&admin]);
    let channel = open_channel(&admin, "general").await;

    // Asking to join puts them on the waiting list, and says nothing of the community.
    let waiting = stranger.community("join", json!({})).await;
    assert_eq!(kind(&waiting), "waiting", "{waiting}");
    assert_eq!(waiting["body"], json!({}));

    for (message_type, body) in [
        (format!("{C}post"), json!({ "channel": channel, "content": "let me in" })),
        (format!("{C}history-request"), json!({ "channel": channel })),
        (format!("{C}members-request"), json!({})),
        (format!("{W}start"), json!({ "template_id": "answer-question", "instance_id": "i1", "context": { "question": "x" } })),
    ] {
        let answer = stranger.ask(&message_type, body).await;
        assert_eq!(answer["type"], PROBLEM, "{message_type}: {answer}");
        assert_eq!(answer["body"]["code"], "e.p.trust.not-authorized");
        // Nothing of the community in the refusal.
        assert!(!answer.to_string().contains("general") && !answer.to_string().contains("Workshop"));
    }
    assert_eq!(server.state.community.store.channel(&channel).unwrap().unwrap().latest_seq, 0);
}

#[tokio::test]
async fn an_admin_changes_what_the_community_is_called_and_everyone_who_joined_is_told() {
    let server = start_server("").await;
    let (admin, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member]);
    member.community("join", json!({})).await;

    // Not a member's to change.
    let refused = member.community("set-profile", json!({ "profile": { "displayName": "Mine now" } })).await;
    assert_eq!(refused["body"]["code"], "e.p.trust.not-authorized");

    let changed = admin.community("set-profile", json!({ "profile": { "displayName": "The Workshop, Reopened", "description": "Tools and talk." } })).await;
    assert_eq!(kind(&changed), "community");
    assert_eq!((changed["body"]["name"].as_str(), changed["body"]["description"].as_str()), (Some("The Workshop, Reopened"), Some("Tools and talk.")));
    // Told what it is called now, and who it is as a contact says it, picture and
    // all (none here): the `community` message carries no picture. In either order.
    let (mut told, mut profile) = (Value::Null, Value::Null);
    while told.is_null() || profile.is_null() {
        let got = tokio::time::timeout(Duration::from_secs(10), member.inbox.lock().await.recv()).await.expect("both within ten seconds").expect("open");
        if got["type"] == format!("{C}community") {
            told = got;
        } else if got["type"] == "https://didcomm.org/user-profile/1.0/profile" {
            profile = got;
        }
    }
    assert_eq!(told["body"]["name"], "The Workshop, Reopened");
    assert_eq!(profile["body"]["profile"], json!({ "displayName": "The Workshop, Reopened", "description": "Tools and talk.", "displayPicture": null }));
    // Asked, it says the same.
    let asked = member.ask("https://didcomm.org/user-profile/1.0/request-profile", json!({})).await;
    assert_eq!(asked["body"]["profile"]["displayName"], "The Workshop, Reopened");

    // The community itself, kept as a member so that what it posts has an author
    // (a welcome, AutoMod's alerts), isn't in its member list.
    server.state.community.store.admit(&server.did, wyvrn_community::store::Role::Member, 1).unwrap();
    let listed = admin.community("members-request", json!({})).await;
    assert!(!listed["body"]["members"].to_string().contains(&server.did), "{listed}");
    assert_eq!(listed["body"]["members"].as_array().unwrap().len(), 2, "{listed}");

    // A picture: sent to members with the profile, and served at an address that
    // names it (a Discord webhook's avatar_url).
    let pictured = json!({
        "type": format!("{C}set-profile"),
        "body": { "profile": { "displayPicture": "#pic" } },
        "attachments": [{ "id": "pic", "media_type": "image/png", "data": { "base64": PIXEL } }],
        "return_route": "all",
    });
    admin.agent.send(&admin.server, &pictured).await.expect("sent").expect("an answer");
    let profile = member.next_of("https://didcomm.org/user-profile/1.0/profile").await;
    assert_eq!(profile["body"]["profile"]["displayPicture"], "#picture");
    assert_eq!(profile["attachments"][0]["data"]["base64"].as_str().unwrap().trim_end_matches('='), PIXEL.trim_end_matches('='));
    let at = server.state.community.own_picture_url().expect("a picture's address");
    let served = reqwest::get(&at).await.unwrap();
    assert_eq!(served.headers()["content-type"], "image/png");
    assert!(!served.bytes().await.unwrap().is_empty());
    assert_eq!(reqwest::get(format!("{}x", at)).await.unwrap().status(), 404);

    // A banner and a background, as attachments the profile names: kept (for the
    // whois, which names them by link and hash), not in the log's words.
    let bannered = json!({
        "type": format!("{C}set-profile"),
        "body": { "profile": { "banner": "#b", "background": "#g" } },
        "attachments": [
            { "id": "b", "media_type": "image/png", "data": { "base64": PIXEL } },
            { "id": "g", "media_type": "image/png", "data": { "base64": PIXEL } },
        ],
        "return_route": "all",
    });
    let answered = admin.agent.send(&admin.server, &bannered).await.expect("sent").expect("an answer").message;
    assert_eq!(kind(&answered), "community", "{answered}");
    let kept = server.state.community.changed();
    assert!(kept.banner.is_some() && kept.background.is_some() && kept.picture.is_some());
    let unnamed = admin.community("set-profile", json!({ "profile": { "banner": "#nothing" } })).await;
    assert_eq!(unnamed["body"]["code"], "e.p.msg.invalid-picture");
    admin.community("set-profile", json!({ "profile": { "background": null } })).await;
    assert!(server.state.community.changed().background.is_none() && server.state.community.changed().banner.is_some());

    // A name emptied is what the settings say again; the description is as it was.
    let back = admin.community("set-profile", json!({ "profile": { "displayName": null } })).await;
    assert_eq!((back["body"]["name"].as_str(), back["body"]["description"].as_str()), (Some("The Workshop"), Some("Tools and talk.")));
    assert_eq!(admin.community("set-profile", json!({ "profile": {} })).await["body"]["code"], "e.p.msg.invalid-profile");
}

#[tokio::test]
async fn an_admin_opens_channels_and_everyone_who_joined_is_told() {
    let server = start_server("").await;
    let (admin, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member]);

    let joined = member.community("join", json!({})).await;
    assert_eq!(kind(&joined), "community");
    assert_eq!(joined["body"]["name"], "The Workshop");
    assert_eq!(joined["body"]["role"], "member");
    assert_eq!(joined["body"]["joined"], true);
    assert_eq!(joined["body"]["channels"], json!([]));

    // A member can't open one here; an admin can, and the member's app hears of it.
    let refused = member.community("create-channel", json!({ "name": "mine" })).await;
    assert_eq!(refused["body"]["code"], "e.p.trust.not-authorized");
    // A text channel's name is one word in lowercase, as on IRC (any script).
    for bad in ["design review", "Design", "design!", "#design"] {
        let refused = admin.community("create-channel", json!({ "name": bad })).await;
        assert_eq!(refused["body"]["code"], "e.p.msg.invalid-name", "{bad}");
    }
    let channel = open_channel(&admin, " design-review ").await;
    let told = member.next_of(&format!("{C}community")).await;
    assert_eq!(told["body"]["channels"][0]["name"], "design-review");
    assert_eq!(told["body"]["channels"][0]["id"], channel);
    assert_eq!(told["body"]["role"], "member");
    // Who opened it is told to them alone (yours), and to nobody else.
    assert_eq!(told["body"]["channels"][0].get("yours"), None);

    // No two open channels share a name.
    let twice = admin.community("create-channel", json!({ "name": "design-review" })).await;
    assert_eq!(twice["body"]["code"], "e.p.msg.name-taken");
    open_channel(&admin, "にほんご").await;
    open_channel(&admin, "v1.2_notes").await;

    // Renamed, given a topic, and closed: a closed channel takes no more posts.
    let changed = admin.community("update-channel", json!({ "channel": channel, "name": "design", "topic": "What we are building", "closed": true })).await;
    let mut held = changed["body"]["channels"].as_array().unwrap().iter().find(|c| c["id"] == channel.as_str()).unwrap().clone();
    // An admin may do everything a channel gives.
    assert_eq!(held["permissions"].as_array().unwrap().len(), 17);
    held.as_object_mut().unwrap().remove("permissions");
    assert_eq!(held, json!({ "id": channel, "name": "design", "topic": "What we are building", "closed": true, "latest_seq": 0, "yours": true }));
    let late = admin.community("post", json!({ "channel": channel, "content": "too late" })).await;
    assert_eq!(late["body"]["code"], "e.p.msg.closed");
    let renamed = admin.community("update-channel", json!({ "channel": channel, "name": "Design" })).await;
    assert_eq!(renamed["body"]["code"], "e.p.msg.invalid-name");
    // Its name taken while it was closed, it isn't opened again over the new one.
    open_channel(&admin, "design").await;
    let reopened = admin.community("update-channel", json!({ "channel": channel, "closed": false })).await;
    assert_eq!(reopened["body"]["code"], "e.p.msg.name-taken");
    // ...and only an admin, or whoever opened it, changes a channel.
    let meddling = member.community("update-channel", json!({ "channel": channel, "closed": false })).await;
    assert_eq!(meddling["body"]["code"], "e.p.trust.not-authorized");
}

#[tokio::test]
async fn a_post_is_answered_reacted_to_changed_pinned_and_taken_back_and_everyone_is_told() {
    let server = start_server("").await;
    let (admin, member, away) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member, &away]);
    let channel = open_channel(&admin, "general").await;
    admin.community("join", json!({})).await;
    member.community("join", json!({})).await;
    let changed = format!("{C}changed");

    admin.community("post", json!({ "channel": channel, "id": "p1", "content": "Shall we ship?" })).await;
    // An answer names what it answers, and calls on whom it likes among the members.
    let answer = member.community("post", json!({ "channel": channel, "id": "p2", "content": "Yes @admin", "reply_to": { "id": "p1", "author": server.id(&admin), "snippet": "Shall we ship?" }, "mentions": [{ "who": server.id(&admin), "name": " admin " }, { "who": "did:example:nobody", "name": "x" }, { "who": "everyone" }] })).await;
    assert_eq!(kind(&answer), "posted", "{answer}");
    admin.next_message().await;
    let got = admin.next_message().await;
    assert_eq!(got["id"], "p2");
    // Its author is told when it was posted, by the server's clock, as everyone is.
    assert!(got["posted_at"].is_i64(), "{got}");
    assert_eq!(answer["body"]["posted_at"], got["posted_at"], "{answer}");
    assert_eq!(got["reply_to"], json!({ "id": "p1", "author": server.id(&admin), "snippet": "Shall we ship?" }));
    // Someone who isn't a member is left out, and only an admin calls on everyone.
    assert_eq!(got["mentions"], json!([{ "who": server.id(&admin), "name": "admin" }]));
    member.next_message().await;
    member.next_message().await;
    assert_eq!(member.community("post", json!({ "channel": channel, "content": "to nothing", "reply_to": { "id": "nope", "author": admin.did() } })).await["body"]["code"], "e.p.msg.unknown-post");
    // ...nor to a post said to be someone else's.
    assert_eq!(member.community("post", json!({ "channel": channel, "content": "to nothing", "reply_to": { "id": "p1", "author": member.did() } })).await["body"]["code"], "e.p.msg.unknown-post");

    // A reaction is all of one member's emoji on a post; everyone is told who put what.
    let reacted = member.ask("https://wyvrn.app/message-reactions/1.0/reactions", json!({ "to": { "id": "p1" }, "emoji": ["👍", "🎉"] })).await;
    assert_eq!(kind(&reacted), "changed", "{reacted}");
    assert_eq!(reacted["body"]["reactions"], json!([{ "emoji": "🎉", "count": 1, "by": [server.id(&member)] }, { "emoji": "👍", "count": 1, "by": [server.id(&member)] }]));
    assert_eq!(admin.next_of(&changed).await["body"]["reactions"].as_array().unwrap().len(), 2);
    member.next_of(&changed).await;
    admin.ask("https://wyvrn.app/message-reactions/1.0/reactions", json!({ "to": { "id": "p1" }, "emoji": ["👍"] })).await;
    let now = member.ask("https://wyvrn.app/message-reactions/1.0/reactions", json!({ "to": { "id": "p1" }, "emoji": ["👍"] })).await;
    // (Two who reacted in the same second are in no particular order.)
    let by = |post: &Value| {
        let mut by: Vec<String> = post["reactions"][0]["by"].as_array().unwrap().iter().map(|did| did.as_str().unwrap().to_string()).collect();
        by.sort();
        by
    };
    let mut both = vec![server.id(&member), server.id(&admin)];
    both.sort();
    assert_eq!((now["body"]["reactions"][0]["emoji"].as_str(), by(&now["body"])), (Some("👍"), both.clone()));
    assert_eq!(member.ask("https://wyvrn.app/message-reactions/1.0/reactions", json!({ "to": { "id": "p1" }, "emoji": ["thumbs up"] })).await["body"]["code"], "e.p.msg.invalid-reaction");
    assert_eq!(member.ask("https://wyvrn.app/message-reactions/1.0/reactions", json!({ "to": { "id": "nope" }, "emoji": ["👍"] })).await["body"]["code"], "e.p.msg.unknown-post");

    // A post is changed by whoever wrote it, and nobody else.
    assert_eq!(admin.ask("https://wyvrn.app/message-edits/1.0/edit", json!({ "to": { "id": "p2" }, "content": "No" })).await["body"]["code"], "e.p.trust.not-authorized");
    let edited = member.ask("https://wyvrn.app/message-edits/1.0/edit", json!({ "to": { "id": "p2" }, "content": "Yes, on Friday" })).await;
    assert_eq!(edited["body"]["content"], "Yes, on Friday");
    assert!(edited["body"]["edited_at"].is_i64());
    // (Who it calls on is as it was, said again or not.)
    assert_eq!(edited["body"]["mentions"], json!([{ "who": server.id(&admin), "name": "admin" }]));

    // Pinned by an admin, or by whoever opened the channel.
    assert_eq!(member.ask("https://wyvrn.app/message-pins/1.0/pin", json!({ "to": { "id": "p1" } })).await["body"]["code"], "e.p.trust.not-authorized");
    assert_eq!(admin.ask("https://wyvrn.app/message-pins/1.0/pin", json!({ "to": { "id": "p1" } })).await["body"]["pinned"], true);
    assert_eq!(admin.ask("https://wyvrn.app/message-pins/1.0/unpin", json!({ "to": { "id": "p1" } })).await["body"].get("pinned"), None);

    // Taken back, its place is kept and what it said is gone.
    let gone = member.ask("https://wyvrn.app/message-edits/1.0/delete", json!({ "to": { "id": "p2" } })).await;
    assert_eq!((gone["body"]["deleted"].as_bool(), gone["body"]["content"].as_str(), gone["body"]["seq"].as_i64()), (Some(true), Some(""), Some(2)));
    assert_eq!(gone["body"].get("removed_by"), None);
    assert_eq!(member.ask("https://wyvrn.app/message-edits/1.0/edit", json!({ "to": { "id": "p2" }, "content": "again" })).await["body"]["code"], "e.p.msg.deleted");

    // Someone else's is removed by an admin, or whoever opened the channel, and
    // says who by; by nobody else.
    member.community("post", json!({ "channel": channel, "id": "p3", "content": "Buy my thing" })).await;
    assert_eq!(member.ask("https://wyvrn.app/message-edits/1.0/delete", json!({ "to": { "id": "p1" } })).await["body"]["code"], "e.p.trust.not-authorized");
    let removed = admin.ask("https://wyvrn.app/message-edits/1.0/delete", json!({ "to": { "id": "p3" } })).await;
    assert_eq!((removed["body"]["deleted"].as_bool(), removed["body"]["content"].as_str()), (Some(true), Some("")));
    assert_eq!(removed["body"]["removed_by"], server.id(&admin));
    // ...and an edit is still its author's alone.
    assert_eq!(admin.ask("https://wyvrn.app/message-edits/1.0/edit", json!({ "to": { "id": "p1" }, "content": "Mine" })).await["body"]["content"], "Mine");

    // Someone who was away asks what changed since what they hold, and is given
    // each post once, as it now stands.
    let community = away.community("join", json!({})).await;
    let latest = community["body"]["latest_rev"].as_i64().unwrap();
    assert!(latest > 0);
    let missed = away.community("changes-request", json!({ "after_rev": 0 })).await;
    assert_eq!(kind(&missed), "changes");
    let posts = missed["body"]["messages"].as_array().unwrap();
    assert_eq!(posts.iter().map(|post| post["id"].as_str().unwrap()).collect::<Vec<_>>(), ["p2", "p3", "p1"]);
    assert_eq!(by(&posts[2]), both);
    assert_eq!(posts[0]["deleted"], true);
    assert_eq!(posts[1]["removed_by"], server.id(&admin));
    assert_eq!((missed["body"]["rev"].as_i64(), missed["body"]["more"].as_bool()), (Some(latest), Some(false)));
    assert_eq!(away.community("changes-request", json!({ "after_rev": latest })).await["body"]["messages"], json!([]));
}

#[tokio::test]
async fn a_thread_grows_from_a_post_and_what_is_said_in_it_is_read_there() {
    let server = start_server("").await;
    let (admin, member, bystander) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member, &bystander]);
    let channel = open_channel(&admin, "general").await;
    admin.community("post", json!({ "channel": channel, "id": "root", "content": "Where shall we meet?" })).await;
    member.community("post", json!({ "channel": channel, "id": "a1", "content": "The usual place", "reply_to": { "id": "root" } })).await;

    // Only someone who wrote in the replies it grows from starts one.
    assert_eq!(bystander.community("create-thread", json!({ "to": { "id": "root" } })).await["body"]["code"], "e.p.trust.not-authorized");
    let grown = member.community("create-thread", json!({ "to": { "id": "root" }, "name": "  Meeting   place " })).await;
    assert_eq!(kind(&grown), "changed", "{grown}");
    assert_eq!(grown["body"]["grew"]["name"], "Meeting place");
    assert_eq!(grown["body"]["grew"]["count"], 0);
    assert_eq!(grown["body"]["grew"]["created_by"], server.id(&member));

    // Said in the thread, a post is the thread's, and the post it grew from counts it.
    let said = admin.community("post", json!({ "channel": channel, "id": "t1", "content": "By the fountain", "thread": "root" })).await;
    assert_eq!(kind(&said), "posted", "{said}");
    // ...as is an answer to it, with nothing said of the thread.
    member.community("post", json!({ "channel": channel, "id": "t2", "content": "Fine", "reply_to": { "id": "t1" } })).await;
    assert_eq!(admin.community("post", json!({ "channel": channel, "content": "x", "thread": "a1" })).await["body"]["code"], "e.p.msg.unknown-thread");
    assert_eq!(admin.community("create-thread", json!({ "to": { "id": "t1" } })).await["body"]["code"], "e.p.msg.in-thread");

    let ids = |page: &Value| page["body"]["messages"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    // The channel reads as it did before the thread, with the count on what it grew from.
    let main = bystander.community("history-request", json!({ "channel": channel })).await;
    assert_eq!(ids(&main), ["root", "a1"]);
    assert_eq!(main["body"]["messages"][0]["grew"]["count"], 2);
    let thread = bystander.community("history-request", json!({ "channel": channel, "thread": "root" })).await;
    assert_eq!(ids(&thread), ["t1", "t2"]);
    assert_eq!(thread["body"]["messages"][1]["thread"], "root");
}

#[tokio::test]
async fn members_may_open_channels_where_the_community_says_so() {
    let server = start_server("members_may_create_channels = true").await;
    let (admin, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member]);
    let channel = open_channel(&member, "a-session").await;
    // Whoever opened it may close it.
    let closed = member.community("update-channel", json!({ "channel": channel, "closed": true })).await;
    assert_eq!(closed["body"]["channels"][0]["closed"], true);
}

#[tokio::test]
async fn a_post_reaches_everyone_who_joined_its_author_included_and_can_be_read_back() {
    let server = start_server("").await;
    let (admin, member, away) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member, &away]);
    let channel = open_channel(&admin, "general").await;
    admin.community("join", json!({})).await;
    member.community("join", json!({})).await;

    let posted = member.community("post", json!({ "channel": channel, "id": "p1", "content": "  hello everyone  " })).await;
    assert_eq!(kind(&posted), "posted", "{posted}");
    // Placed, and when by the server's clock (posted_at).
    let mut placed = posted["body"].clone();
    assert!(placed.as_object_mut().unwrap().remove("posted_at").is_some_and(|at| at.is_i64()), "{posted}");
    assert_eq!(placed, json!({ "channel": channel, "seq": 1, "id": "p1" }));
    for peer in [&admin, &member] {
        let got = peer.next_message().await;
        assert_eq!(got["content"], "hello everyone");
        assert_eq!(got["seq"], 1);
        assert_eq!(got["id"], "p1");
        assert_eq!(got["channel"], channel);
        assert_eq!(got["author"]["member"], server.id(&member));
    }
    // Someone let in who hasn't joined is sent nothing.
    away.nothing_more().await;

    // Sent again (a retry), it is the same post, not a second.
    let again = member.community("post", json!({ "channel": channel, "id": "p1", "content": "hello everyone" })).await;
    assert_eq!(again["body"]["seq"], 1);
    // ...and nobody else can use its id.
    assert_eq!(admin.community("post", json!({ "channel": channel, "id": "p1", "content": "mine now" })).await["body"]["code"], "e.p.msg.id-taken");

    for n in 2..=5 {
        admin.community("post", json!({ "channel": channel, "content": format!("post {n}") })).await;
    }
    // Read back by someone who wasn't there, newest page first, each page oldest first.
    let page = away.community("history-request", json!({ "channel": channel, "limit": 2 })).await;
    assert_eq!(kind(&page), "history");
    let seqs = |page: &Value| page["body"]["messages"].as_array().unwrap().iter().map(|m| m["seq"].as_i64().unwrap()).collect::<Vec<_>>();
    assert_eq!(seqs(&page), [4, 5]);
    assert_eq!(page["body"]["more"], true);
    let earlier = away.community("history-request", json!({ "channel": channel, "before": 4, "limit": 10 })).await;
    assert_eq!(seqs(&earlier), [1, 2, 3]);
    assert_eq!(earlier["body"]["more"], false);

    // Nothing empty, and nothing for a channel that isn't there.
    assert_eq!(member.community("post", json!({ "channel": channel, "content": "   " })).await["body"]["code"], "e.p.msg.empty");
    assert_eq!(member.community("post", json!({ "channel": "nope", "content": "hi" })).await["body"]["code"], "e.p.msg.unknown-channel");
}

#[tokio::test]
async fn an_admin_decides_who_is_let_in() {
    let server = start_server("").await;
    let (admin, member, newcomer) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member]);

    // Asking puts them on the waiting list; only an admin lets them in.
    assert_eq!(kind(&newcomer.community("join", json!({})).await), "waiting");
    assert_eq!(member.community("set-member", json!({ "member": server.id(&newcomer), "role": "member" })).await["body"]["code"], "e.p.trust.not-authorized");
    let listed = admin.community("set-member", json!({ "did": newcomer.did(), "role": "member" })).await;
    assert_eq!(kind(&listed), "members");
    assert_eq!(listed["body"]["members"].as_array().unwrap().len(), 3);
    assert_eq!(kind(&newcomer.community("join", json!({})).await), "community");

    // Taken out again, they are refused again, and asking to join puts them back
    // on the waiting list.
    admin.community("set-member", json!({ "did": newcomer.did(), "role": null })).await;
    assert_eq!(newcomer.community("members-request", json!({})).await["type"], PROBLEM);
    assert_eq!(kind(&newcomer.community("join", json!({})).await), "waiting");

    // A community keeps its owner, the first admin: nobody steps them down or takes them out.
    assert_eq!(admin.community("set-member", json!({ "did": admin.did(), "role": "member" })).await["body"]["code"], "e.p.msg.owner");
    assert_eq!(admin.community("set-member", json!({ "did": admin.did(), "role": null })).await["body"]["code"], "e.p.msg.owner");
    admin.community("set-member", json!({ "did": member.did(), "role": "admin" })).await;
    assert_eq!(member.community("set-member", json!({ "did": admin.did(), "role": null })).await["body"]["code"], "e.p.msg.owner");
    // An admin who isn't the owner ranks no higher than another admin.
    let listed = admin.community("set-member", json!({ "did": newcomer.did(), "role": "admin" })).await;
    assert_eq!(kind(&listed), "members");
    assert_eq!(member.community("set-member", json!({ "did": newcomer.did(), "role": null })).await["body"]["code"], "e.p.trust.not-authorized");
    assert_eq!(kind(&admin.community("set-member", json!({ "did": member.did(), "role": "member" })).await), "members");
}

#[tokio::test]
async fn a_question_is_answered_as_a_form_by_whoever_gets_there_first() {
    let server = start_server("").await;
    let (admin, bot, other) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &bot, &other]);
    let channel = open_channel(&admin, "session").await;
    for peer in [&admin, &bot, &other] {
        peer.community("join", json!({})).await;
    }

    let question = json!({ "questions": [
        { "header": "Library", "text": "Which library should we use?", "options": [
            { "label": "Zod", "description": "Schemas with inference" }, { "label": "Valibot" } ] },
        { "text": "Which checks should run?", "multiple": true, "options": [ { "label": "Lint" }, { "label": "Tests" }, { "label": "Build" } ] },
    ] });
    let asked = bot.community("post", json!({ "channel": channel, "id": "q1", "content": "I need two decisions.", "question": question })).await;
    assert_eq!(kind(&asked), "posted", "{asked}");
    let seen = admin.next_message().await;
    assert_eq!(seen["question"]["questions"][0]["options"][0], json!({ "label": "Zod", "description": "Schemas with inference" }));
    assert!(seen["question"].get("answered_by").is_none());

    // The admin's app opens the form: the first question, a button for each answer.
    let first = admin.workflow("start", json!({ "template_id": "answer-question", "instance_id": "a1", "context": { "question": "q1" } })).await;
    assert_eq!(kind(&first), "status", "{first}");
    assert_eq!(first["body"]["allowed_events"], json!(["answer"]));
    let ui = first["body"]["ui"].to_string();
    assert!(ui.contains("Library (1 of 2)") && ui.contains("Which library should we use?") && ui.contains("Schemas with inference"), "{ui}");
    assert!(first["body"]["ui"].as_array().unwrap().iter().any(|item| item["type"] == "submit-button" && item["input"]["choice"] == "Valibot"));
    // Starting again finds the one under way; an answer that isn't offered is refused.
    let again = admin.workflow("start", json!({ "template_id": "answer-question", "instance_id": "a2", "context": { "question": "q1" } })).await;
    assert_eq!(again["body"]["code"], "multiplicity_violation");
    assert_eq!(again["body"]["args"]["instance_id"], "a1");
    let wrong = admin.workflow("advance", json!({ "instance_id": "a1", "event": "answer", "input": { "choice": "Joi" } })).await;
    assert_eq!(wrong["body"]["code"], "action_failed");

    // Someone else starts on it too, and is part-way through.
    let theirs = other.workflow("start", json!({ "template_id": "answer-question", "instance_id": "b1", "context": { "question": "q1" } })).await;
    assert_eq!(kind(&theirs), "status");

    // The second question takes several answers, and one of the answerer's own.
    let second = admin.workflow("advance", json!({ "instance_id": "a1", "event": "answer", "input": { "choice": "Zod" } })).await;
    assert_eq!(kind(&second), "status", "{second}");
    assert!(second["body"]["ui"].to_string().contains("check-box"));
    let nothing = admin.workflow("advance", json!({ "instance_id": "a1", "event": "answer", "input": {} })).await;
    assert_eq!(nothing["body"]["code"], "action_failed");
    let done = admin.workflow("advance", json!({ "instance_id": "a1", "event": "answer", "input": { "option-0": true, "option-2": "true", "other": "and format" } })).await;
    assert_eq!(kind(&done), "complete", "{done}");

    // The answer is a post in the channel, in the admin's name: text anyone can
    // read, and the answers as data for whoever asked.
    let answer = bot.next_of(&format!("{C}message")).await["body"].clone();
    let answer = if answer["id"] == "q1" { bot.next_message().await } else { answer };
    assert_eq!(answer["author"]["member"], server.id(&admin));
    assert_eq!(answer["content"], "**Library** Zod\n**Which checks should run?** Lint, Build, and format");
    assert_eq!(answer["answer"], json!({ "to": "q1", "answers": [ { "chosen": ["Zod"] }, { "chosen": ["Lint", "Build"], "other": "and format" } ] }));

    // Whoever was part-way through is told it has been answered, and can't answer it.
    let beaten = other.workflow("advance", json!({ "instance_id": "b1", "event": "answer", "input": { "choice": "Valibot" } })).await;
    assert!(beaten["body"]["ui"].to_string().contains("This was answered by"), "{beaten}");
    assert_eq!(beaten["body"]["allowed_events"], json!([]));
    // Read back later, the question says who answered it.
    let history = other.community("history-request", json!({ "channel": channel })).await;
    assert_eq!(history["body"]["messages"][0]["question"]["answered_by"], server.id(&admin));
    assert_eq!(history["body"]["messages"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn a_question_that_makes_no_sense_is_not_posted() {
    let server = start_server("").await;
    let admin = Peer::start(&server).await;
    server.admit(&[&admin]);
    let channel = open_channel(&admin, "general").await;
    for question in [
        json!({ "questions": [] }),
        json!({ "questions": [{ "text": "Pick", "options": [{ "label": "only one" }] }] }),
        json!({ "questions": [{ "text": "", "options": [{ "label": "a" }, { "label": "b" }] }] }),
        json!({ "questions": [{ "text": "Pick", "options": [{ "label": "Same" }, { "label": "same" }] }] }),
    ] {
        let refused = admin.community("post", json!({ "channel": channel, "content": "a question", "question": question })).await;
        assert_eq!(refused["body"]["code"], "e.p.msg.invalid-question", "{refused}");
    }
    assert_eq!(server.state.community.store.channel(&channel).unwrap().unwrap().latest_seq, 0);
}


#[tokio::test]
async fn whoever_asks_waits_for_an_admin_who_lets_them_in_or_turns_them_away() {
    let server = start_server("").await;
    let (admin, member) = (Peer::start(&server).await, Peer::start(&server).await);
    let (alice, bob) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member]);
    // The admin is sent things unasked; the member, joined too, isn't told who waits.
    server.state.community.store.set_joined(&admin.did(), true).unwrap();
    server.state.community.store.set_joined(&member.did(), true).unwrap();

    assert_eq!(kind(&alice.community("join", json!({})).await), "waiting");
    // The admin hears of it at once, and how many wait now.
    let asked = admin.next_of(&format!("{C}asked-to-join")).await;
    assert_eq!(asked["body"]["did"], alice.did());
    assert_eq!(admin.next_of(&format!("{C}community")).await["body"]["waiting"], 1);
    // What they call themselves, for the admins who decide.
    alice.agent.send(&alice.server, &json!({ "type": "https://didcomm.org/user-profile/1.0/profile", "body": { "profile": { "displayName": "Alice" } } })).await.unwrap();
    assert_eq!(kind(&bob.community("join", json!({})).await), "waiting");
    assert_eq!(admin.next_of(&format!("{C}asked-to-join")).await["body"]["did"], bob.did());
    assert_eq!(admin.next_of(&format!("{C}community")).await["body"]["waiting"], 2);
    // Asking again is no news.
    assert_eq!(kind(&bob.community("join", json!({})).await), "waiting");
    admin.nothing_more().await;
    member.nothing_more().await;

    // An admin is told who is waiting, oldest first; a member isn't.
    let listed = admin.community("members-request", json!({})).await;
    let waiting = listed["body"]["waiting"].as_array().unwrap();
    // (Both asked in the same second here, so which is first is by DID.)
    let mut dids: Vec<String> = waiting.iter().map(|w| w["did"].as_str().unwrap().to_string()).collect();
    dids.sort();
    let mut expected = vec![alice.did(), bob.did()];
    expected.sort();
    assert_eq!(dids, expected);
    assert!(waiting.windows(2).all(|pair| pair[0]["asked_at"].as_i64() <= pair[1]["asked_at"].as_i64()));
    let alice_listed = waiting.iter().find(|w| w["did"] == alice.did()).unwrap();
    assert_eq!(alice_listed["name"], "Alice");
    assert!(member.community("members-request", json!({})).await["body"].get("waiting").is_none());

    // Let in from the list: joined, and told what the community is.
    let answer = admin.community("set-member", json!({ "did": alice.did(), "role": "member" })).await;
    assert_eq!(answer["body"]["waiting"].as_array().unwrap().len(), 1);
    let told = alice.next_of(&format!("{C}community")).await;
    assert_eq!((told["body"]["name"].as_str(), told["body"]["joined"].as_bool()), (Some("The Workshop"), Some(true)));
    assert!(told["body"].get("waiting").is_none(), "a member isn't told how many wait");
    assert_eq!(admin.next_of(&format!("{C}community")).await["body"]["waiting"], 1);
    let let_in = server.state.community.store.member(&alice.did()).unwrap().unwrap();
    // ...under the name she gave while waiting.
    assert!(let_in.joined);
    assert_eq!(let_in.name.as_deref(), Some("Alice"));

    // Turned away: off the list, not let in, and told so, with nothing of the community.
    let answer = admin.community("set-member", json!({ "did": bob.did(), "role": null })).await;
    assert_eq!(answer["body"]["waiting"], json!([]));
    assert!(server.state.community.store.member(&bob.did()).unwrap().is_none());
    assert_eq!(bob.next_of(&format!("{C}removed")).await["body"], json!({ "was": "waiting" }));
    bob.nothing_more().await;
    assert_eq!(admin.next_of(&format!("{C}community")).await["body"]["waiting"], 0);

    // Taken out once in: told so too.
    admin.community("set-member", json!({ "did": alice.did(), "role": null })).await;
    assert_eq!(alice.next_of(&format!("{C}removed")).await["body"], json!({ "was": "member" }));

    // Asking and taking it back.
    assert_eq!(kind(&bob.community("join", json!({})).await), "waiting");
    bob.agent.send(&bob.server, &json!({ "type": format!("{C}leave"), "body": {} })).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(server.state.community.store.waiting().unwrap().len(), 0);
    assert_eq!(admin.next_of(&format!("{C}asked-to-join")).await["body"]["did"], bob.did());
    // (The count went to 1 and back to 0.)
    assert_eq!(admin.next_of(&format!("{C}community")).await["body"]["waiting"], 1);
    assert_eq!(admin.next_of(&format!("{C}community")).await["body"]["waiting"], 0);
}

#[test]
fn a_community_from_before_goes_on_letting_an_admin_decide_who_gets_in() {
    let config = wyvrn_community::config::CommunityConfig::default();
    let fresh = Community::new(Store::in_memory().unwrap(), config.clone(), None).unwrap();
    assert_eq!(fresh.admission().unwrap().as_str(), "invite");
    let store = Store::in_memory().unwrap();
    store.set_member("did:example:someone", wyvrn_community::store::Role::Member, 1).unwrap();
    let old = Community::new(store, config, None).unwrap();
    assert_eq!(old.admission().unwrap().as_str(), "admin");
}

#[tokio::test]
async fn an_invite_lets_in_while_it_lasts_when_admission_is_by_invite() {
    let server = start_server("").await;
    let admin = Peer::start(&server).await;
    let (alice, bob, carol) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin]);

    // A new community lets in whoever brings an invite; this one is set so that an
    // admin lets people in, and then a code is noted beside them, not used.
    assert_eq!(admin.community("join", json!({})).await["body"]["admission"], "invite");
    admin.community("set-admission", json!({ "admission": "admin" })).await;
    let made = admin.community("create-invite", json!({ "uses": 1, "note": "for Alice" })).await;
    assert_eq!(kind(&made), "invites", "{made}");
    let code = made["body"]["created"].as_str().unwrap().to_string();
    assert_eq!(made["body"]["invites"][0]["note"], "for Alice");
    // Short enough for a link that fits a small QR code.
    assert_eq!(code.len(), 14, "{code}");
    assert!(code.chars().all(|c| c.is_ascii_alphanumeric()), "{code}");

    // Its short link: the community says where they are, and the link gives an
    // app the invitation itself, made now, its id the code.
    let base = admin.community("join", json!({})).await["body"]["invite_url"].as_str().unwrap().to_string();
    assert_eq!(base, format!("{}/invite/", server.url.trim_end_matches('/')));
    let http = reqwest::Client::new();
    let fetched = http.get(format!("{base}{code}")).header("accept", "application/json").send().await.unwrap();
    assert_eq!(fetched.headers()["access-control-allow-origin"], "*");
    let invitation: Value = fetched.json().await.unwrap();
    assert_eq!(invitation["type"], "https://didcomm.org/out-of-band/2.0/invitation");
    assert_eq!((invitation["id"].as_str(), invitation["from"].as_str()), (Some(code.as_str()), Some(server.did.as_str())));
    assert_eq!(invitation["body"]["goal_code"], "wyvrn.community.join");
    assert_eq!(invitation["attachments"][0]["data"]["json"]["body"]["profile"]["displayName"], "The Workshop");
    // (A community at a did:peer has no page to send a browser to: it is given the same.)
    let browsing = http.get(format!("{base}{code}")).header("accept", "text/html").send().await.unwrap();
    assert_eq!(browsing.json::<Value>().await.unwrap()["id"], code.as_str());
    // A code nobody made: nothing.
    assert_eq!(http.get(format!("{base}NotACode12345")).send().await.unwrap().status(), 404);
    assert_eq!(kind(&alice.community("join", json!({ "invite": code })).await), "waiting");
    let waiting = admin.community("members-request", json!({})).await["body"]["waiting"][0].clone();
    assert_eq!((waiting["invite"]["code"].as_str(), waiting["invite"]["created_by"]["member"].as_str()), (Some(code.as_str()), Some(server.id(&admin).as_str())));
    assert_eq!(server.state.community.store.invite(&code).unwrap().unwrap().uses_left, Some(1));

    // By invite: the code lets in once, and everyone is told how admission stands.
    let set = admin.community("set-admission", json!({ "admission": "invite" })).await;
    assert_eq!(set["body"]["admission"], "invite");
    let joined = alice.community("join", json!({ "invite": code })).await;
    assert_eq!((kind(&joined), joined["body"]["joined"].as_bool()), ("community", Some(true)));
    assert!(server.state.community.store.waiting().unwrap().is_empty());
    assert_eq!(kind(&bob.community("join", json!({ "invite": code })).await), "waiting");
    assert_eq!(kind(&carol.community("join", json!({})).await), "waiting");
    // Used up, it is no longer listed, and its link gives nothing.
    assert_eq!(admin.community("invites-request", json!({})).await["body"]["invites"], json!([]));
    assert_eq!(http.get(format!("{base}{code}")).send().await.unwrap().status(), 404);

    // One that has expired lets nobody in, and can't be made.
    let past = admin.community("create-invite", json!({ "expires_at": 1 })).await;
    assert_eq!(past["body"]["code"], "e.p.msg.invalid-invite");
    assert_eq!(admin.community("create-invite", json!({ "uses": 0 })).await["body"]["code"], "e.p.msg.invalid-invite");

    // Open: everyone, invite or not.
    admin.community("set-admission", json!({ "admission": "open" })).await;
    assert_eq!(kind(&carol.community("join", json!({})).await), "community");
    assert_eq!(admin.community("set-admission", json!({ "admission": "everyone" })).await["body"]["code"], "e.p.msg.invalid-admission");
    assert_eq!(admin.community("set-admission", json!({})).await["body"]["code"], "e.p.msg.invalid-admission");
}

#[tokio::test]
async fn a_full_community_lets_nobody_more_in_and_waiting_goes_on() {
    let server = start_server("admission = \"open\"\nmax_members = 2").await;
    let admin = Peer::start(&server).await;
    let (alice, bob, carol) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin]);
    assert_eq!(kind(&alice.community("join", json!({})).await), "community");
    let refused = bob.community("join", json!({})).await;
    assert_eq!(refused["body"]["code"], "e.p.req.community-full", "{refused}");
    assert!(!refused.to_string().contains("Workshop"));
    // Someone who left is still a member: back, whatever the limit.
    alice.community("leave", json!({})).await;
    assert_eq!(alice.community("join", json!({})).await["body"]["joined"], true);

    // Waiting for an admin still goes on, and letting someone in is refused at the limit.
    admin.community("set-admission", json!({ "admission": "admin" })).await;
    assert_eq!(kind(&bob.community("join", json!({})).await), "waiting");
    let set = admin.community("set-member", json!({ "did": bob.did(), "role": "member" })).await;
    assert_eq!(set["body"]["code"], "e.p.req.community-full", "{set}");
    // Room again, they are let in.
    assert!(server.state.community.store.remove_member(&alice.did()).unwrap());
    assert_eq!(kind(&admin.community("set-member", json!({ "did": bob.did(), "role": "member" })).await), "members");
    assert_eq!(kind(&carol.community("join", json!({})).await), "waiting");
}

#[tokio::test]
async fn a_community_that_is_moving_is_read_and_left_and_nothing_else() {
    let server = start_server("").await;
    let (admin, member) = (Peer::start(&server).await, Peer::start(&server).await);
    let stranger = Peer::start(&server).await;
    server.admit(&[&admin, &member]);
    member.community("join", json!({})).await;
    let channel = open_channel(&admin, "general").await;
    member.next_of(&format!("{C}community")).await;
    admin.community("post", json!({ "channel": channel, "id": "p1", "content": "before" })).await;
    member.next_message().await;

    server::set_moving(&server.state, true).unwrap();
    // Every joined member is told, and the community says so from then on.
    let told = member.next_of(&format!("{C}community")).await;
    assert_eq!(told["body"]["moving"], true, "{told}");
    for (message_type, body) in [
        (format!("{C}post"), json!({ "channel": channel, "id": "p2", "content": "during" })),
        (format!("{C}create-channel"), json!({ "name": "more" })),
        (format!("{C}set-profile"), json!({ "profile": { "displayName": "Elsewhere" } })),
        (format!("{W}start"), json!({ "template_id": "roles", "instance_id": "r1" })),
    ] {
        let answer = admin.ask(&message_type, body).await;
        assert_eq!(answer["body"]["code"], "e.p.req.moving", "{message_type}: {answer}");
    }
    assert_eq!(stranger.community("join", json!({})).await["body"]["code"], "e.p.req.moving");
    // Reading goes on (forms listed too), and leaving.
    assert_eq!(kind(&admin.ask(&format!("{W}discover"), json!({})).await), "workflows");
    let history = member.community("history-request", json!({ "channel": channel })).await;
    assert_eq!(history["body"]["messages"][0]["content"], "before", "{history}");
    assert_eq!(kind(&member.community("members-request", json!({})).await), "members");
    assert_eq!(member.community("leave", json!({})).await["body"]["moving"], true);

    // Called off, it is as it was.
    server::set_moving(&server.state, false).unwrap();
    let posted = admin.community("post", json!({ "channel": channel, "id": "p2", "content": "after" })).await;
    assert_eq!(kind(&posted), "posted", "{posted}");
}

#[tokio::test]
async fn members_make_invites_only_when_an_admin_allows_and_revoke_only_their_own() {
    let server = start_server("").await;
    let (admin, member, other) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member, &other]);

    assert_eq!(member.community("create-invite", json!({})).await["body"]["code"], "e.p.trust.not-authorized");
    assert_eq!(member.community("set-admission", json!({ "members_may_invite": true })).await["body"]["code"], "e.p.trust.not-authorized");
    let set = admin.community("set-admission", json!({ "members_may_invite": true })).await;
    assert_eq!(set["body"]["members_may_invite"], true);

    let admins = admin.community("create-invite", json!({})).await["body"]["created"].as_str().unwrap().to_string();
    let theirs = member.community("create-invite", json!({ "uses": 3 })).await;
    let code = theirs["body"]["created"].as_str().unwrap().to_string();
    // A member is told of their own invites; an admin of everyone's.
    assert_eq!(theirs["body"]["invites"].as_array().unwrap().len(), 1);
    assert_eq!(admin.community("invites-request", json!({})).await["body"]["invites"].as_array().unwrap().len(), 2);
    assert_eq!(other.community("invites-request", json!({})).await["body"]["invites"], json!([]));

    assert_eq!(member.community("revoke-invite", json!({ "code": admins })).await["body"]["code"], "e.p.trust.not-authorized");
    assert_eq!(other.community("revoke-invite", json!({ "code": code })).await["body"]["code"], "e.p.trust.not-authorized");
    assert_eq!(admin.community("revoke-invite", json!({ "code": code })).await["body"]["invites"].as_array().unwrap().len(), 1);
    assert_eq!(member.community("revoke-invite", json!({ "code": code })).await["body"]["code"], "e.p.msg.unknown-invite");
}

#[tokio::test]
async fn a_member_who_leaves_is_sent_nothing_and_listed_as_left_until_they_come_back() {
    let server = start_server("").await;
    let (admin, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member]);
    member.community("join", json!({})).await;
    let channel = open_channel(&admin, "general").await;
    member.next_of(&format!("{C}community")).await;

    let left = member.community("leave", json!({})).await;
    assert_eq!((kind(&left), left["body"]["joined"].as_bool()), ("community", Some(false)));
    admin.community("post", json!({ "channel": channel, "content": "while you were out" })).await;
    member.nothing_more().await;
    let listed = admin.community("members-request", json!({})).await;
    let entry = listed["body"]["members"].as_array().unwrap().iter().find(|m| m["did"] == member.did()).unwrap().clone();
    assert!(entry["left_at"].as_i64().is_some(), "{entry}");

    // Back at once, under any admission, and no longer listed as left.
    admin.community("set-admission", json!({ "admission": "admin" })).await;
    let back = member.community("join", json!({})).await;
    assert_eq!(back["body"]["joined"], true);
    let listed = admin.community("members-request", json!({})).await;
    let entry = listed["body"]["members"].as_array().unwrap().iter().find(|m| m["did"] == member.did()).unwrap().clone();
    assert!(entry.get("left_at").is_none(), "{entry}");
}


#[tokio::test]
async fn rules_that_are_required_are_accepted_before_joining_and_before_posting() {
    let server = start_server("").await;
    let (admin, member, stranger) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member]);
    member.community("join", json!({})).await;
    let channel = open_channel(&admin, "general").await;
    member.next_of(&format!("{C}community")).await;

    assert_eq!(member.community("set-rules", json!({ "rules": "Be kind." })).await["body"]["code"], "e.p.trust.not-authorized");
    assert_eq!(admin.community("set-rules", json!({ "required": true })).await["body"]["code"], "e.p.msg.invalid-rules");
    let set = admin.community("set-rules", json!({ "rules": "Be kind.", "required": true })).await;
    assert_eq!((set["body"]["rules"].as_str(), set["body"]["rules_version"].as_i64(), set["body"]["rules_required"].as_bool()), (Some("Be kind."), Some(1), Some(true)));
    // Whoever set them has accepted them; everyone joined is told.
    assert_eq!(set["body"]["rules_accepted"], 1);
    let told = member.next_of(&format!("{C}community")).await;
    assert_eq!((told["body"]["rules_version"].as_i64(), told["body"].get("rules_accepted")), (Some(1), None));

    // A member who hasn't accepted them can't post until they do.
    let refused = member.community("post", json!({ "channel": channel, "content": "hello" })).await;
    assert_eq!(refused["body"]["code"], "e.p.msg.rules-not-accepted");
    assert_eq!(member.community("accept-rules", json!({ "rules_version": 7 })).await["body"]["code"], "e.p.msg.invalid-rules");
    let accepted = member.community("accept-rules", json!({ "rules_version": 1 })).await;
    assert_eq!(accepted["body"]["rules_accepted"], 1);
    assert_eq!(kind(&member.community("post", json!({ "channel": channel, "content": "hello" })).await), "posted");

    // Someone outside is shown them, not put on the waiting list, until they agree.
    admin.community("set-admission", json!({ "admission": "open" })).await;
    let rules = stranger.community("join", json!({})).await;
    assert_eq!(kind(&rules), "rules", "{rules}");
    assert_eq!((rules["body"]["rules"].as_str(), rules["body"]["rules_version"].as_i64(), rules["body"]["name"].as_str()), (Some("Be kind."), Some(1), Some("The Workshop")));
    assert!(server.state.community.store.waiting().unwrap().is_empty());
    assert_eq!(kind(&stranger.community("join", json!({ "accept_rules": 0 })).await), "rules");
    let joined = stranger.community("join", json!({ "accept_rules": 1 })).await;
    assert_eq!((kind(&joined), joined["body"]["rules_accepted"].as_i64()), ("community", Some(1)));

    // A new text is a new version, owed again; taking a requirement off is not.
    let changed = admin.community("set-rules", json!({ "rules": "Be kind. No spam." })).await;
    assert_eq!(changed["body"]["rules_version"], 2);
    assert_eq!(member.community("post", json!({ "channel": channel, "content": "again" })).await["body"]["code"], "e.p.msg.rules-not-accepted");
    admin.community("set-rules", json!({ "required": false })).await;
    assert_eq!(kind(&member.community("post", json!({ "channel": channel, "content": "again" })).await), "posted");
    // Taken away entirely, nothing is said of them.
    let gone = admin.community("set-rules", json!({ "rules": "" })).await;
    assert!(gone["body"].get("rules").is_none(), "{gone}");
}

#[tokio::test]
async fn a_member_reports_a_post_or_a_member_and_only_admins_are_told() {
    let server = start_server("").await;
    let (admin, alice, bob) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &alice, &bob]);
    admin.community("join", json!({})).await;
    let channel = open_channel(&admin, "general").await;
    let posted = bob.community("post", json!({ "channel": channel, "id": "spam-1", "content": "buy now" })).await;
    assert_eq!(kind(&posted), "posted");
    admin.next_message().await;

    assert_eq!(alice.community("report", json!({ "post": "spam-1", "reason": "rude" })).await["body"]["code"], "e.p.msg.invalid-report");
    assert_eq!(bob.community("report", json!({ "post": "spam-1", "reason": "spam" })).await["body"]["code"], "e.p.msg.invalid-report");
    assert_eq!(alice.community("report", json!({ "post": "nope", "reason": "spam" })).await["body"]["code"], "e.p.msg.unknown-post");
    assert_eq!(alice.community("report", json!({ "post": "spam-1", "member": server.id(&bob), "reason": "spam" })).await["body"]["code"], "e.p.msg.invalid-report");

    let received = alice.community("report", json!({ "channel": channel, "post": "spam-1", "reason": "spam", "note": "third time today" })).await;
    assert_eq!(kind(&received), "report-received", "{received}");
    // The admin is sent the open reports, with who made each and the post as it stood.
    let told = admin.next_of(&format!("{C}reports")).await;
    let report = told["body"]["reports"][0].clone();
    assert_eq!((report["reason"].as_str(), report["note"].as_str(), report["by"]["member"].as_str()), (Some("spam"), Some("third time today"), Some(server.id(&alice).as_str())));
    assert_eq!((report["post"]["content"].as_str(), report["post"]["author"]["member"].as_str(), report["post"]["removed"].as_bool()), (Some("buy now"), Some(server.id(&bob).as_str()), Some(false)));

    // Reporting it again replaces the first; a member is reported apart.
    alice.community("report", json!({ "post": "spam-1", "reason": "other" })).await;
    alice.community("report", json!({ "member": server.id(&bob), "reason": "harassment" })).await;
    let open = admin.community("reports-request", json!({})).await;
    assert_eq!(open["body"]["reports"].as_array().unwrap().len(), 2, "{open}");

    // Only admins may see them. Removed since, the copy stays and says so.
    assert_eq!(alice.community("reports-request", json!({})).await["body"]["code"], "e.p.trust.not-authorized");
    admin.ask("https://wyvrn.app/message-edits/1.0/delete", json!({ "to": { "id": "spam-1", "author": bob.did() } })).await;
    let after = admin.community("reports-request", json!({})).await;
    let post_report = after["body"]["reports"].as_array().unwrap().iter().find(|r| r.get("post").is_some()).unwrap().clone();
    assert_eq!((post_report["post"]["content"].as_str(), post_report["post"]["removed"].as_bool()), (Some("buy now"), Some(true)));

    // Dealt with, it is off the open list and on the full one.
    let id = post_report["id"].as_str().unwrap();
    let resolved = admin.community("resolve-report", json!({ "id": id })).await;
    assert_eq!(resolved["body"]["reports"].as_array().unwrap().len(), 1);
    let all = admin.community("reports-request", json!({ "resolved": true })).await;
    let done = all["body"]["reports"].as_array().unwrap().iter().find(|r| r["id"] == id).unwrap().clone();
    assert_eq!(done["resolved_by"], server.id(&admin));
    assert_eq!(admin.community("resolve-report", json!({ "id": "nope" })).await["body"]["code"], "e.p.msg.unknown-report");
}

#[tokio::test]
async fn kinds_of_channel_the_host_turned_off_are_not_opened_and_those_there_are_read_only() {
    let server = start_server("disabled_channel_kinds = [\"wiki\", \"announcement\"]").await;
    let (owner, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &member]);
    member.community("join", json!({})).await;

    // Not opened, even by its owner; what may be is said.
    for asked in [json!({ "name": "handbook", "kind": "wiki" }), json!({ "name": "news", "announcement": true })] {
        assert_eq!(owner.community("create-channel", asked).await["body"]["code"], "e.p.msg.kind-off");
    }
    let general = open_channel(&owner, "general").await;
    assert_eq!(owner.community("update-channel", json!({ "channel": general, "announcement": true })).await["body"]["code"], "e.p.msg.kind-off");
    let joined = owner.community("join", json!({})).await;
    assert_eq!(joined["body"]["channel_kinds"], json!(["text", "voice", "stage", "forum", "gallery", "calendar", "form"]), "{joined}");

    // One there from before (the host turned wikis off after) is read-only.
    let store = &server.state.community.store;
    store.add_channel("old-wiki", "handbook", "", &owner.did(), 1).unwrap();
    store.set_wiki_channel("old-wiki").unwrap();
    store.add_channel("old-news", "news", "", &owner.did(), 1).unwrap();
    store.set_announcement("old-news", true).unwrap();
    let joined = member.community("join", json!({})).await;
    for id in ["old-wiki", "old-news"] {
        let listed = joined["body"]["channels"].as_array().unwrap().iter().find(|c| c["id"] == id).unwrap().clone();
        assert_eq!((listed["read_only"].as_bool(), listed["kind_off"].as_bool()), (Some(true), Some(true)), "{listed}");
        assert_eq!(listed["permissions"], json!(["view_channel"]), "{listed}");
    }
    for peer in [&owner, &member] {
        assert_eq!(peer.community("post", json!({ "channel": "old-news", "content": "hi" })).await["body"]["code"], "e.p.trust.not-authorized");
        assert_eq!(peer.community("wiki-create-page", json!({ "channel": "old-wiki", "title": "Rules" })).await["body"]["code"], "e.p.trust.not-authorized");
    }
    // The owner still keeps order there.
    let owners = owner.community("join", json!({})).await;
    let listed = owners["body"]["channels"].as_array().unwrap().iter().find(|c| c["id"] == "old-news").unwrap().clone();
    assert_eq!(listed["permissions"], json!(["manage_messages", "manage_threads", "moderate_voice", "view_channel"]), "{listed}");
    // And a text channel takes posts as ever.
    assert_eq!(kind(&member.community("post", json!({ "channel": general, "content": "hi" })).await), "posted");

    // Made an ordinary channel, the turned-off announcement channel stays read-only,
    // now by its permissions, and its admin can open it up there.
    let made = owner.community("update-channel", json!({ "channel": "old-news", "announcement": false })).await;
    let listed = made["body"]["channels"].as_array().unwrap().iter().find(|c| c["id"] == "old-news").unwrap().clone();
    assert_eq!((listed["read_only"].as_bool(), listed.get("kind_off")), (Some(true), None), "{listed}");
    assert_eq!(member.community("post", json!({ "channel": "old-news", "content": "hi" })).await["body"]["code"], "e.p.trust.not-authorized");
    let everyone = store.overrides("old-news").unwrap().into_iter().find(|o| o.role == "everyone").unwrap();
    assert_eq!(everyone.deny, vec!["post".to_string()]);
    store.set_override("old-news", "everyone", &[], &[]).unwrap();
    assert_eq!(kind(&member.community("post", json!({ "channel": "old-news", "content": "hi" })).await), "posted");
}

#[tokio::test]
async fn an_admin_opens_voice_channels_with_a_text_chat_of_their_own() {
    let server = start_server("[voice]\nrelay_url = \"https://voice.example/\"").await;
    let (admin, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member]);
    member.community("join", json!({})).await;

    // Only an admin, and only valid settings.
    let refused = member.community("create-channel", json!({ "name": "lounge", "kind": "voice" })).await;
    assert_eq!(refused["body"]["code"], "e.p.trust.not-authorized");
    let bad = admin.community("create-channel", json!({ "name": "lounge", "kind": "voice", "voice": { "speak": "nobody" } })).await;
    assert_eq!(bad["body"]["code"], "e.p.msg.invalid-voice");
    let made = admin.community("create-channel", json!({ "name": "lounge", "kind": "voice", "voice": { "screen": "admins", "limit": 25 } })).await;
    assert_eq!(kind(&made), "community", "{made}");
    let id = made["body"]["created"].as_str().unwrap().to_string();
    let listed = made["body"]["channels"].as_array().unwrap().iter().find(|c| c["id"] == id).unwrap().clone();
    assert_eq!((listed["kind"].as_str(), listed["voice"]["screen"].as_str(), listed["voice"]["limit"].as_i64()), (Some("voice"), Some("admins"), Some(25)));
    assert_eq!(made["body"]["voice"]["transport"], "moq");
    member.next_of(&format!("{C}community")).await;

    // A text chat of its own, as Discord's voice channels have, once the community
    // turns it on: off at first.
    assert_eq!(made["body"]["voice"]["text_chat"], false);
    let refused = member.community("post", json!({ "channel": id, "content": "hi" })).await;
    assert_eq!(refused["body"]["code"], "e.p.msg.voice-channel", "{refused}");
    assert_eq!(member.community("set-voice", json!({ "text_chat": true })).await["body"]["code"], "e.p.trust.not-authorized");
    let on = admin.community("set-voice", json!({ "text_chat": true })).await;
    assert_eq!(on["body"]["voice"]["text_chat"], true, "{on}");
    member.next_of(&format!("{C}community")).await;
    let posted = member.community("post", json!({ "channel": id, "content": "hi" })).await;
    assert_eq!(kind(&posted), "posted", "{posted}");
    let history = member.community("history-request", json!({ "channel": id })).await;
    assert_eq!(history["body"]["messages"][0]["content"], "hi");

    // Its settings change a field at a time; the community's defaults by set-voice.
    let changed = admin.community("update-channel", json!({ "channel": id, "voice": { "transport": "webrtc", "limit": null } })).await;
    let listed = changed["body"]["channels"].as_array().unwrap().iter().find(|c| c["id"] == id).unwrap().clone();
    assert_eq!((listed["voice"]["transport"].as_str(), listed["voice"]["screen"].as_str(), listed["voice"].get("limit")), (Some("webrtc"), Some("admins"), None));
    // Its sound quality: kbit/s within Opus's range, the bitrate no higher than the most.
    let quality = admin.community("update-channel", json!({ "channel": id, "voice": { "bitrate": 64, "max_bitrate": 96, "stereo": false } })).await;
    let listed = quality["body"]["channels"].as_array().unwrap().iter().find(|c| c["id"] == id).unwrap().clone();
    assert_eq!((listed["voice"]["bitrate"].as_i64(), listed["voice"]["max_bitrate"].as_i64(), listed["voice"]["stereo"].as_bool()), (Some(64), Some(96), Some(false)));
    assert_eq!(admin.community("update-channel", json!({ "channel": id, "voice": { "bitrate": 128 } })).await["body"]["code"], "e.p.msg.invalid-voice");
    assert_eq!(admin.community("update-channel", json!({ "channel": id, "voice": { "max_bitrate": 600 } })).await["body"]["code"], "e.p.msg.invalid-voice");
    assert_eq!(admin.community("update-channel", json!({ "channel": id, "voice": { "stereo": "yes" } })).await["body"]["code"], "e.p.msg.invalid-voice");
    // Taken away, each is its default again (32, and 256 at most): 64 now fits under no most at all.
    let back = admin.community("update-channel", json!({ "channel": id, "voice": { "max_bitrate": null, "stereo": null } })).await;
    let listed = back["body"]["channels"].as_array().unwrap().iter().find(|c| c["id"] == id).unwrap().clone();
    assert_eq!((listed["voice"]["bitrate"].as_i64(), listed["voice"].get("max_bitrate"), listed["voice"].get("stereo")), (Some(64), None, None));
    let text = open_channel(&admin, "general").await;
    let set = admin.community("set-voice", json!({ "transport": "webrtc", "invites_to": text })).await;
    assert_eq!((set["body"]["voice"]["transport"].as_str(), set["body"]["voice"]["invites_to"].as_str()), (Some("webrtc"), Some(text.as_str())));
    assert_eq!(admin.community("set-voice", json!({ "invites_to": id })).await["body"]["code"], "e.p.msg.unknown-channel");
    assert_eq!(member.community("set-voice", json!({ "transport": "moq" })).await["body"]["code"], "e.p.trust.not-authorized");
}

#[tokio::test]
async fn a_server_without_voice_has_no_voice_channels() {
    let server = start_server("").await;
    let admin = Peer::start(&server).await;
    server.admit(&[&admin]);
    assert_eq!(admin.community("create-channel", json!({ "name": "lounge", "kind": "voice" })).await["body"]["code"], "e.p.msg.unsupported");
    let community = admin.community("join", json!({})).await;
    assert!(community["body"].get("voice").is_none(), "{community}");
}

// --- Voice channels (community-voice/1.0) ------------------------------------

const V: &str = "https://wyvrn.app/community-voice/1.0/";

/// A member's live connection to the server: DIDComm over a WebSocket at the
/// server's address, packed by the member's own agent.
struct Live {
    socket: reqwest_websocket::WebSocket,
}

impl Live {
    async fn open(peer: &Peer, server: &Running) -> Self {
        let url = server.url.replacen("http://", "ws://", 1);
        let response = reqwest_websocket::Upgrade::upgrade(reqwest::Client::new().get(&url)).send().await.unwrap();
        let socket = response.into_websocket().await.unwrap();
        let _ = peer;
        Self { socket }
    }

    async fn send(&mut self, peer: &Peer, kind: &str, body: Value) {
        self.send_as(peer, &format!("{V}{kind}"), body).await
    }

    async fn send_as(&mut self, peer: &Peer, message_type: &str, body: Value) {
        let encoding = peer.agent.messaging().negotiate_encoding(&peer.server).await;
        self.send_encoded(peer, message_type, body, encoding).await
    }

    /// [`send_as`](Self::send_as) in `encoding`: a COSE authcrypt carries its sender
    /// only in `apu`, never a `skid`.
    async fn send_encoded(&mut self, peer: &Peer, message_type: &str, body: Value, encoding: didcomm_core::crypto::Encoding) {
        use futures_util::SinkExt;
        let message = json!({ "id": uuid::Uuid::new_v4().to_string(), "type": message_type, "body": body, "return_route": "all" });
        let packed = peer.agent.messaging().pack_as(&message, &peer.server, Some(&peer.did()), encoding).await.unwrap();
        let frame = match String::from_utf8(packed.message) {
            Ok(text) => reqwest_websocket::Message::Text(text),
            Err(bytes) => reqwest_websocket::Message::Binary(bytes.into_bytes().into()),
        };
        self.socket.send(frame).await.unwrap();
    }

    /// The next message of `kind` on the connection.
    async fn next_of(&mut self, peer: &Peer, kind: &str) -> Value {
        self.next_typed(peer, &format!("{V}{kind}")).await
    }

    async fn next_typed(&mut self, peer: &Peer, message_type: &str) -> Value {
        use futures_util::StreamExt;
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(10), self.socket.next()).await.unwrap_or_else(|_| panic!("a {message_type} within ten seconds")).unwrap().unwrap();
            let bytes = match frame {
                reqwest_websocket::Message::Text(text) => text.into_bytes(),
                reqwest_websocket::Message::Binary(bytes) => bytes.to_vec(),
                _ => continue,
            };
            let received = peer.agent.receive(&bytes).await.unwrap();
            if received.message["type"] == message_type {
                return received.message;
            }
        }
    }

    /// Whether no message of `message_type` comes within `wait`.
    async fn none_typed(&mut self, peer: &Peer, message_type: &str, wait: Duration) -> bool {
        use futures_util::StreamExt;
        let until = tokio::time::Instant::now() + wait;
        loop {
            let Ok(frame) = tokio::time::timeout_at(until, self.socket.next()).await else { return true };
            let bytes = match frame {
                Some(Ok(reqwest_websocket::Message::Text(text))) => text.into_bytes(),
                Some(Ok(reqwest_websocket::Message::Binary(bytes))) => bytes.to_vec(),
                Some(Ok(_)) => continue,
                _ => return true,
            };
            if peer.agent.receive(&bytes).await.is_ok_and(|received| received.message["type"] == message_type) {
                return false;
            }
        }
    }
}

async fn voice_server() -> Running {
    start_server("[voice]\nrelay_url = \"https://voice.example/\"\nrelay_fingerprint = \"ab12\"").await
}

async fn voice_channel(admin: &Peer, name: &str, voice: Value) -> String {
    let made = admin.community("create-channel", json!({ "name": name, "kind": "voice", "voice": voice })).await;
    assert_eq!(kind(&made), "community", "{made}");
    made["body"]["created"].as_str().unwrap().to_string()
}

async fn voice(peer: &Peer, kind: &str, body: Value) -> Value {
    peer.ask(&format!("{V}{kind}"), body).await
}

/// Says something the server answers with nothing (state, leave, keys, invite,
/// moderate), or with a refusal, which is returned.
async fn tell(peer: &Peer, kind: &str, body: Value) -> Option<Value> {
    let message = json!({ "type": format!("{V}{kind}"), "body": body, "return_route": "all" });
    peer.agent.send(&peer.server, &message).await.expect("sent").map(|answer| answer.message)
}

#[tokio::test]
async fn whoever_keeps_a_live_connection_is_told_who_comes_and_goes_by_member_id_never_by_did() {
    let server = voice_server().await;
    let (alice, bob) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&alice, &bob]);
    let mut watching = Live::open(&alice, &server).await;
    watching.send(&alice, "watch-presence", json!({})).await;
    watching.next_of(&alice, "presence").await;
    // Bob's member id, as the owner is told it beside his DID.
    let members = alice.community("members-request", json!({})).await;
    let member = members["body"]["members"].as_array().unwrap().iter().find(|m| m["did"] == bob.did()).map(|m| m["member"].clone()).unwrap_or_else(|| panic!("{members}"));
    let mut coming = Live::open(&bob, &server).await;
    coming.send(&bob, "watch-presence", json!({})).await;
    // (Alice's own coming online may be said first.)
    let told = loop {
        let told = watching.next_typed(&alice, "https://wyvrn.app/community/1.0/member-presence").await;
        assert!(told["body"].get("did").is_none(), "{told}");
        if told["body"]["member"] == member {
            break told;
        }
    };
    assert_eq!(told["body"]["presence"], "online", "{told}");
    // Gone: said again, with no presence.
    drop(coming);
    let gone = watching.next_typed(&alice, "https://wyvrn.app/community/1.0/member-presence").await;
    assert_eq!(gone["body"]["member"], member);
    assert!(gone["body"].get("presence").is_none(), "{gone}");
}

#[tokio::test]
async fn a_stranger_or_a_banned_person_on_a_live_connection_is_told_nobodys_presence() {
    let server = voice_server().await;
    let (alice, bob, stranger, banned) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&alice, &bob, &banned]);
    let mut watching = Live::open(&alice, &server).await;
    watching.send(&alice, "watch-presence", json!({})).await;
    watching.next_of(&alice, "presence").await;
    // Anyone with a DID may hold a live connection: its first message makes it theirs.
    let mut outside = Live::open(&stranger, &server).await;
    outside.send(&stranger, "watch-presence", json!({})).await;
    let mut gone = Live::open(&banned, &server).await;
    gone.send(&banned, "watch-presence", json!({})).await;
    gone.next_of(&banned, "presence").await;
    assert!(alice.community("ban", json!({ "did": banned.did() })).await["body"].get("code").is_none());
    // (What either was sent before, while the banned one was a member, read and set aside.)
    outside.none_typed(&stranger, "", Duration::from_millis(800)).await;
    gone.none_typed(&banned, "", Duration::from_millis(800)).await;
    let member = server.id(&bob);
    let mut coming = Live::open(&bob, &server).await;
    coming.send(&bob, "watch-presence", json!({})).await;
    loop {
        let told = watching.next_typed(&alice, "https://wyvrn.app/community/1.0/member-presence").await;
        if told["body"]["member"] == member {
            break;
        }
    }
    let presence = "https://wyvrn.app/community/1.0/member-presence";
    assert!(outside.none_typed(&stranger, presence, Duration::from_secs(1)).await, "a stranger was told who is online");
    assert!(gone.none_typed(&banned, presence, Duration::from_secs(1)).await, "someone banned was told who is online");
}

#[tokio::test]
async fn joining_a_voice_channel_gives_a_room_a_token_and_who_else_is_there_and_watchers_are_told() {
    let server = voice_server().await;
    let (alice, bob, carol) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&alice, &bob, &carol]);
    let lounge = voice_channel(&alice, "lounge", json!({})).await;

    // Carol watches over a live connection; asking anywhere else is refused.
    assert_eq!(voice(&carol, "watch-presence", json!({})).await["body"]["code"], "e.p.req.live-only");
    let mut live = Live::open(&carol, &server).await;
    live.send(&carol, "watch-presence", json!({})).await;
    let first = live.next_of(&carol, "presence").await;
    assert_eq!(first["body"]["channels"], json!([{ "channel": lounge, "participants": [] }]));

    // Alice joins the empty room.
    // (With a room key: what the others seal their keys to, since they aren't told her DID.)
    let joined = voice(&alice, "join", json!({ "channel": lounge, "room_key": "did:key:z6LSalice" })).await;
    assert_eq!(kind(&joined), "joined", "{joined}");
    let transport = &joined["body"]["transport"];
    assert_eq!((transport["kind"].as_str(), transport["url"].as_str(), transport["fingerprint"].as_str()), (Some("moq"), Some("https://voice.example/"), Some("ab12")));
    let path = transport["path"].as_str().unwrap().to_string();
    assert!(path.starts_with("c/") && path.ends_with(&lounge) && !path.contains("did:"), "{path}");
    assert_eq!(joined["body"]["participants"], json!([]));
    assert_eq!(joined["body"]["may"], json!({ "speak": true, "video": true, "screen": true }));
    let alice_id = joined["body"]["participant"].as_str().unwrap().to_string();
    let told = live.next_of(&carol, "presence").await;
    assert_eq!(told["body"]["channels"][0]["participants"][0]["member"], server.id(&alice));

    // Bob joins and is told Alice is there; Alice's sharing reaches the watcher.
    let bobs = voice(&bob, "join", json!({ "channel": lounge })).await;
    assert_eq!(bobs["body"]["participants"][0]["participant"], alice_id);
    assert_eq!(bobs["body"]["participants"][0]["room_key"], "did:key:z6LSalice");
    assert!(bobs["body"]["participants"][0]["did"].is_null(), "{bobs}");
    live.next_of(&carol, "presence").await;
    tell(&alice, "state", json!({ "channel": lounge, "muted": true, "deafened": false, "sharing": { "screen": true } })).await;
    let sharing = live.next_of(&carol, "presence").await;
    let entry = sharing["body"]["channels"][0]["participants"].as_array().unwrap().iter().find(|p| p["member"] == server.id(&alice)).unwrap().clone();
    assert_eq!((entry["muted"].as_bool(), entry["sharing"]["screen"].as_bool()), (Some(true), Some(true)));

    // Leaving tells the watcher too.
    tell(&bob, "leave", json!({ "channel": lounge })).await;
    let after = live.next_of(&carol, "presence").await;
    assert_eq!(after["body"]["channels"][0]["participants"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn the_relay_is_told_what_each_token_may_publish_from_who_is_in_the_room_now() {
    let server = voice_server().await;
    let (admin, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member]);
    let stage = voice_channel(&admin, "stage", json!({ "screen": "admins" })).await;
    let joined = voice(&member, "join", json!({ "channel": stage })).await;
    assert_eq!(joined["body"]["may"]["screen"], false);
    let token = joined["body"]["transport"]["token"].as_str().unwrap().to_string();
    let path = joined["body"]["transport"]["path"].as_str().unwrap().to_string();
    let id = joined["body"]["participant"].as_str().unwrap().to_string();

    let ask = |token: String| {
        let url = format!("{}voice/auth", server.url);
        async move {
            let response = reqwest::Client::new()
                .post(url)
                .json(&json!({ "id": "s1", "event": "connect", "node": "n", "transport": "quic", "path": "/", "query": format!("jwt={token}") }))
                .send()
                .await
                .unwrap();
            (response.status().as_u16(), response.json::<Value>().await.unwrap_or(Value::Null))
        }
    };
    let (status, grant) = ask(token.clone()).await;
    assert_eq!(status, 200, "{grant}");
    let publish: Vec<String> = grant["publish"].as_array().unwrap().iter().map(|p| p.as_str().unwrap().to_string()).collect();
    assert!(publish.contains(&format!("{path}/{id}/mic")) && publish.contains(&format!("{path}/{id}/camera")));
    assert!(!publish.iter().any(|p| p.ends_with("/screen")), "{publish:?}");
    assert_eq!(grant["subscribe"], json!([format!("{path}/**")]));
    assert_eq!(grant["revalidate"], 15);
    assert!(grant["expires"].as_i64().unwrap() > wyvrn_service::now() + 15, "{grant}");

    // Muted by an admin, the microphone isn't granted; removed, nothing is.
    let admins = voice(&admin, "join", json!({ "channel": stage })).await;
    assert_eq!(admins["body"]["may"]["screen"], true);
    tell(&admin, "moderate", json!({ "channel": stage, "participant": id, "mute": true })).await;
    let (_, muted) = ask(token.clone()).await;
    assert!(!muted["publish"].as_array().unwrap().iter().any(|p| p.as_str().unwrap().ends_with("/mic")), "{muted}");
    assert_eq!(tell(&member, "moderate", json!({ "channel": stage, "participant": id, "mute": false })).await.unwrap()["body"]["code"], "e.p.trust.not-authorized");
    tell(&admin, "moderate", json!({ "channel": stage, "participant": id, "remove": true })).await;
    assert_eq!(ask(token).await.0, 403);
    assert_eq!(ask("nonsense".into()).await.0, 403);
}

#[tokio::test]
async fn who_watches_a_share_is_said_in_presence_so_its_sharer_can_count_them() {
    let server = voice_server().await;
    let (admin, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member]);
    let made = admin.community("create-channel", json!({ "name": "lounge", "kind": "voice", "voice": {} })).await;
    let lounge = made["body"]["created"].as_str().unwrap().to_string();
    let sharer = voice(&admin, "join", json!({ "channel": lounge })).await["body"]["participant"].as_str().unwrap().to_string();
    voice(&member, "join", json!({ "channel": lounge })).await;
    let mut live = Live::open(&admin, &server).await;
    live.send(&admin, "watch-presence", json!({})).await;
    live.next_of(&admin, "presence").await;
    // The member watches the admin's screen: said, each once, ill-formed entries left out.
    let watching = json!([format!("{sharer}/screen"), format!("{sharer}/screen"), "nobody", format!("{sharer}/microwave")]);
    assert!(tell(&member, "state", json!({ "channel": lounge, "muted": false, "deafened": false, "sharing": {}, "watching": watching })).await.is_none());
    let told = live.next_of(&admin, "presence").await;
    let entry = told["body"]["channels"][0]["participants"].as_array().unwrap().iter().find(|p| p["participant"] != sharer.as_str()).unwrap().clone();
    assert_eq!(entry["watching"], json!([format!("{sharer}/screen")]), "{entry}");
    // A state that doesn't say leaves it as it was; an empty list stops it.
    assert!(tell(&member, "state", json!({ "channel": lounge, "muted": true, "deafened": false, "sharing": {} })).await.is_none());
    let still = live.next_of(&admin, "presence").await;
    assert!(still["body"]["channels"][0]["participants"].as_array().unwrap().iter().any(|p| p["watching"] == json!([format!("{sharer}/screen")])), "{still}");
    assert!(tell(&member, "state", json!({ "channel": lounge, "muted": true, "deafened": false, "sharing": {}, "watching": [] })).await.is_none());
    let stopped = live.next_of(&admin, "presence").await;
    assert!(stopped["body"]["channels"][0]["participants"].as_array().unwrap().iter().all(|p| p.get("watching").is_none()), "{stopped}");
}

#[tokio::test]
async fn who_isnt_fully_there_is_said_in_presence_and_one_whose_connection_went_is_away() {
    let server = voice_server().await;
    let (admin, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member]);
    let made = admin.community("create-channel", json!({ "name": "lounge", "kind": "voice", "voice": {} })).await;
    let lounge = made["body"]["created"].as_str().unwrap().to_string();
    let admins = voice(&admin, "join", json!({ "channel": lounge })).await["body"]["participant"].as_str().unwrap().to_string();
    let mut watcher = Live::open(&admin, &server).await;
    watcher.send(&admin, "watch-presence", json!({})).await;
    watcher.next_of(&admin, "presence").await;
    // The member joins over a live connection of its own.
    let mut theirs = Live::open(&member, &server).await;
    theirs.send(&member, "join", json!({ "channel": lounge })).await;
    let joined = watcher.next_of(&admin, "presence").await;
    let id = joined["body"]["channels"][0]["participants"].as_array().unwrap().iter().find(|p| p["participant"] != admins.as_str()).unwrap()["participant"].as_str().unwrap().to_string();
    let entry = |presence: &Value| presence["body"]["channels"][0]["participants"].as_array().unwrap().iter().find(|p| p["participant"] == id.as_str()).cloned().unwrap();
    // Reconnecting, unable to hear the admin, on a poor connection: said, ill-formed values left out.
    let body = json!({ "channel": lounge, "muted": false, "deafened": false, "sharing": {}, "link": "reconnecting", "unheard": [admins, admins, ""], "network": "poor" });
    assert!(tell(&member, "state", body).await.is_none());
    let told = entry(&watcher.next_of(&admin, "presence").await);
    assert_eq!((told["link"].clone(), told["unheard"].clone(), told["network"].clone()), (json!("reconnecting"), json!([admins]), json!("poor")), "{told}");
    // Unknown values and absent fields leave them as they were.
    assert!(tell(&member, "state", json!({ "channel": lounge, "muted": true, "deafened": false, "sharing": {}, "link": "sideways" })).await.is_none());
    let kept = entry(&watcher.next_of(&admin, "presence").await);
    assert_eq!((kept["link"].clone(), kept["network"].clone()), (json!("reconnecting"), json!("poor")), "{kept}");
    // Its live connection gone, it is kept a moment, and away meanwhile.
    drop(theirs);
    let away = entry(&watcher.next_of(&admin, "presence").await);
    assert_eq!(away["away"], true, "{away}");
}

#[tokio::test]
async fn on_a_stage_the_audience_listens_raises_hands_and_moderators_choose_who_speaks() {
    let server = voice_server().await;
    let (admin, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member]);
    let made = admin.community("create-channel", json!({ "name": "town-hall", "kind": "voice", "voice": { "stage": true, "topic": "  Q&A with the team  " } })).await;
    let stage = made["body"]["created"].as_str().unwrap().to_string();
    let listed = made["body"]["channels"].as_array().unwrap().iter().find(|c| c["id"] == stage.as_str()).unwrap().clone();
    assert_eq!((listed["voice"]["stage"].as_bool(), listed["voice"]["topic"].as_str()), (Some(true), Some("Q&A with the team")), "{listed}");

    let ask = |token: String| {
        let url = format!("{}voice/auth", server.url);
        async move {
            let response = reqwest::Client::new()
                .post(url)
                .json(&json!({ "id": "s1", "event": "connect", "node": "n", "transport": "quic", "path": "/", "query": format!("jwt={token}") }))
                .send()
                .await
                .unwrap();
            let grant = response.json::<Value>().await.unwrap_or(Value::Null);
            grant["publish"].as_array().into_iter().flatten().filter_map(|p| p.as_str()).map(|p| p.rsplit('/').next().unwrap().to_string()).collect::<Vec<_>>()
        }
    };
    // In the audience: heard by nobody, showing nothing. Its voice may go through the
    // relay all the same (`stage_mic`), so that asked up to speak it is heard at once:
    // listeners take no voice from the audience.
    let joined = voice(&member, "join", json!({ "channel": stage })).await;
    assert_eq!(joined["body"]["may"], json!({ "speak": false, "video": false, "screen": false }));
    assert_eq!(joined["body"]["stage_mic"], "held");
    let token = joined["body"]["transport"]["token"].as_str().unwrap().to_string();
    let id = joined["body"]["participant"].as_str().unwrap().to_string();
    let mut audience = ask(token.clone()).await;
    audience.sort();
    assert_eq!(audience, ["mic", "position"]);
    assert_eq!(tell(&member, "state", json!({ "channel": stage, "sharing": { "camera": true } })).await.unwrap()["body"]["code"], "e.p.trust.not-authorized");

    // A hand raised, seen by whoever watches; only a moderator brings them up to speak.
    let mut live = Live::open(&admin, &server).await;
    live.send(&admin, "watch-presence", json!({})).await;
    live.next_of(&admin, "presence").await;
    assert!(tell(&member, "state", json!({ "channel": stage, "hand": true })).await.is_none());
    let raised = live.next_of(&admin, "presence").await;
    let entry = raised["body"]["channels"][0]["participants"][0].clone();
    assert_eq!(entry["speaker"], false);
    assert!(entry["hand"].as_i64().is_some(), "{entry}");
    assert_eq!(tell(&member, "moderate", json!({ "channel": stage, "participant": id, "speak": true })).await.unwrap()["body"]["code"], "e.p.trust.not-authorized");
    voice(&admin, "join", json!({ "channel": stage })).await;
    live.next_of(&admin, "presence").await;
    assert!(tell(&admin, "moderate", json!({ "channel": stage, "participant": id, "speak": true })).await.is_none());
    let up = live.next_of(&admin, "presence").await;
    let entry = up["body"]["channels"][0]["participants"].as_array().unwrap().iter().find(|p| p["participant"] == id.as_str()).unwrap().clone();
    assert_eq!((entry["speaker"].as_bool(), entry.get("hand").is_none()), (Some(true), true), "{entry}");
    let mut granted = ask(token.clone()).await;
    granted.sort();
    assert_eq!(granted, ["avatar", "camera", "mic", "position", "screen"]);

    // A speaker goes back to the audience by themselves.
    assert!(tell(&member, "moderate", json!({ "channel": stage, "participant": id, "speak": false })).await.is_none());
    let mut back = ask(token).await;
    back.sort();
    assert_eq!(back, ["mic", "position"]);
    // An ordinary voice channel has no speakers, and says nothing of a stage's voice.
    let lounge = voice_channel(&admin, "lounge", json!({})).await;
    let joined = voice(&member, "join", json!({ "channel": lounge })).await;
    assert!(joined["body"].get("stage_mic").is_none());
    assert_eq!(tell(&admin, "moderate", json!({ "channel": lounge, "participant": id, "speak": true })).await.unwrap()["body"]["code"], "e.p.msg.not-a-stage");
}

#[tokio::test]
async fn keys_are_passed_on_as_they_are_to_those_in_the_room_and_invitations_ring_or_are_posted() {
    let server = voice_server().await;
    let (alice, bob, carol, dave) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&alice, &bob, &carol, &dave]);
    for peer in [&carol, &dave] {
        peer.community("join", json!({})).await;
    }
    let general = open_channel(&alice, "general").await;
    let lounge = voice_channel(&alice, "lounge", json!({})).await;
    let a = voice(&alice, "join", json!({ "channel": lounge })).await;
    let b = voice(&bob, "join", json!({ "channel": lounge })).await;
    let (a_id, b_id) = (a["body"]["participant"].as_str().unwrap().to_string(), b["body"]["participant"].as_str().unwrap().to_string());

    // Alice's key for Bob, opaque to the server, reaches Bob as it was; one for
    // someone not in the room goes nowhere.
    let jwe = json!({ "protected": "e30", "ciphertext": "opaque" });
    tell(&alice, "keys", json!({ "channel": lounge, "keys": [{ "to": b_id, "kid": "a1", "jwe": jwe }, { "to": "p-nobody", "kid": "a1", "jwe": jwe }] })).await;
    let key = bob.next_of(&format!("{V}keys")).await;
    assert_eq!((key["body"]["from"].as_str(), key["body"]["kid"].as_str(), &key["body"]["jwe"]), (Some(a_id.as_str()), Some("a1"), &jwe));

    // Bob can't open Alice's frames: he asks for her key, and she is asked, once
    // however often he asks within a few seconds; nobody is asked for someone
    // not in the room, or for the asker himself.
    tell(&bob, "key-request", json!({ "channel": lounge, "of": [a_id, b_id, "p-nobody"] })).await;
    let asked = alice.next_of(&format!("{V}key-request")).await;
    assert_eq!((asked["body"]["from"].as_str(), asked["body"]["to"].as_str()), (Some(b_id.as_str()), Some(a_id.as_str())), "{asked}");
    tell(&bob, "key-request", json!({ "channel": lounge, "of": [a_id] })).await;
    while let Ok(Some(got)) = tokio::time::timeout(Duration::from_millis(400), alice.inbox.lock().await.recv()).await {
        assert_ne!(got["type"], format!("{V}key-request"), "asked twice within a few seconds");
    }
    let refused = tell(&carol, "key-request", json!({ "channel": lounge, "of": [a_id] })).await.unwrap();
    assert_eq!(refused["body"]["code"], "e.p.msg.not-in-room", "{refused}");

    // A still of a screen: only from someone sharing one, and passed on to the
    // others in the room as it was (sealed with the sharer's own key).
    let refused = tell(&alice, "still", json!({ "channel": lounge, "picture": "c2VhbGVk" })).await.unwrap();
    assert_eq!(refused["body"]["code"], "e.p.msg.not-sharing", "{refused}");
    tell(&alice, "state", json!({ "channel": lounge, "sharing": { "screen": true } })).await;
    assert!(tell(&alice, "still", json!({ "channel": lounge, "picture": "c2VhbGVk" })).await.is_none());
    let still = bob.next_of(&format!("{V}still")).await;
    assert_eq!((still["body"]["from"].as_str(), still["body"]["picture"].as_str()), (Some(a_id.as_str()), Some("c2VhbGVk")), "{still}");

    // Carol lets the community ring her; Dave doesn't, and is named in a post.
    let set = voice(&dave, "set-preferences", json!({ "ring": false })).await;
    assert_eq!(set["body"]["ring"], false);
    assert_eq!(tell(&carol, "invite", json!({ "channel": lounge, "to": [dave.did()] })).await.unwrap()["body"]["code"], "e.p.trust.not-authorized");
    tell(&alice, "invite", json!({ "channel": lounge, "to": [carol.did(), dave.did()] })).await;
    let ring = carol.next_of(&format!("{V}ring")).await;
    assert_eq!((ring["body"]["channel"].as_str(), ring["body"]["from"]["member"].as_str(), ring["body"]["participants"].as_i64()), (Some(lounge.as_str()), Some(server.id(&alice).as_str()), Some(2)));
    let posted = dave.next_message().await;
    assert_eq!((posted["channel"].as_str(), posted["voice_invite"]["channel"].as_str()), (Some(general.as_str()), Some(lounge.as_str())));
    assert_eq!(posted["mentions"][0]["who"], server.id(&dave));
}

#[tokio::test(flavor = "multi_thread")]
async fn voice_turned_off_ends_the_rooms_saying_why_and_none_is_joined_after() {
    let server = voice_server().await;
    let (alice, carol) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&alice, &carol]);
    let lounge = voice_channel(&alice, "lounge", json!({})).await;
    let mut live = Live::open(&carol, &server).await;
    live.send(&carol, "watch-presence", json!({})).await;
    live.next_of(&carol, "presence").await;
    let joined = voice(&alice, "join", json!({ "channel": lounge })).await;
    let token = joined["body"]["transport"]["token"].as_str().unwrap().to_string();
    live.next_of(&carol, "presence").await;

    // The host turns voice off: the room ends, and whoever watches is told why.
    wyvrn_community::server::end_voice_of_kinds(&server.state, &["voice".to_string()]);
    let ended = live.next_of(&carol, "presence").await;
    assert_eq!(ended["body"]["channels"], json!([{ "channel": lounge, "participants": [], "ended": "kind-off" }]), "{ended}");
    // Nothing more for the forwarding service to let through.
    assert!(server.state.rooms.grant(&server.state.community, &server.did, &token, wyvrn_service::now()) == wyvrn_community::voice::Grant::Refused);
    // A stage is another kind: not ended by voice alone.
    wyvrn_community::server::end_voice_of_kinds(&server.state, &["stage".to_string()]);

    // Opened again with voice off, the channel can't be joined, and says why.
    let off = start_server("disabled_channel_kinds = [\"voice\"]\n[voice]\nrelay_url = \"https://voice.example/\"").await;
    let dave = Peer::start(&off).await;
    off.admit(&[&dave]);
    let store = &off.state.community.store;
    store.add_channel("old-lounge", "lounge", "", &dave.did(), 1).unwrap();
    store.set_channel_voice("old-lounge", &json!({})).unwrap();
    let refused = voice(&dave, "join", json!({ "channel": "old-lounge" })).await;
    assert_eq!((refused["body"]["code"].as_str(), refused["body"]["comment"].as_str()), (Some("e.p.msg.kind-off"), Some("Voice was turned off for this Storm.")), "{refused}");
}

/// Waits for the server to have noticed that `n` live connections are open.
async fn live_open(server: &Running, n: usize) {
    for _ in 0..200 {
        if server.state.live.lock().unwrap().len() == n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{n} live connections open");
}

fn granted(server: &Running, token: &str, at: i64) -> wyvrn_community::voice::Grant {
    server.state.rooms.grant(&server.state.community, &server.did, token, at)
}

fn in_room(server: &Running, token: &str, at: i64) -> bool {
    matches!(granted(server, token, at), wyvrn_community::voice::Grant::May(_))
}

#[tokio::test]
async fn a_participant_whose_live_connection_closes_stays_a_while_for_its_device_to_come_back() {
    use wyvrn_community::voice::LIVE_GRACE;
    let server = voice_server().await;
    let (alice, bob) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&alice, &bob]);
    let lounge = voice_channel(&alice, "lounge", json!({})).await;

    // Gone with no other connection: still in for the grace, out after it.
    let mut first = Live::open(&bob, &server).await;
    first.send(&bob, "join", json!({ "channel": lounge, "device": "b" })).await;
    let joined = first.next_of(&bob, "joined").await;
    let token = joined["body"]["transport"]["token"].as_str().unwrap().to_string();
    let _first_id = joined["body"]["participant"].as_str().unwrap().to_string();
    live_open(&server, 1).await;
    drop(first);
    live_open(&server, 0).await;
    let now = wyvrn_service::now();
    server.state.rooms.sweep(&server.state.community, now + 5);
    assert!(in_room(&server, &token, now), "in the room for the grace");
    server.state.rooms.sweep(&server.state.community, now + LIVE_GRACE + 5);
    assert!(!in_room(&server, &token, now), "out after it");

    // Back within it, on a new connection, naming the participant it was: the same
    // participant, with the same token, and kept.
    let mut again = Live::open(&bob, &server).await;
    again.send(&bob, "join", json!({ "channel": lounge, "device": "b" })).await;
    let fresh = again.next_of(&bob, "joined").await;
    let (id, token) = (fresh["body"]["participant"].as_str().unwrap().to_string(), fresh["body"]["transport"]["token"].as_str().unwrap().to_string());
    assert_ne!(id, joined["body"]["participant"].as_str().unwrap(), "a new time in the room, unnamed, is a new participant");
    live_open(&server, 1).await;
    drop(again);
    live_open(&server, 0).await;
    let mut back = Live::open(&bob, &server).await;
    back.send(&bob, "join", json!({ "channel": lounge, "device": "b", "participant": id })).await;
    let rejoined = back.next_of(&bob, "joined").await;
    assert_eq!(rejoined["body"]["participant"], id.as_str());
    assert_eq!(rejoined["body"]["transport"]["token"], token.as_str());
    let now = wyvrn_service::now();
    server.state.rooms.sweep(&server.state.community, now + LIVE_GRACE + 5);
    assert!(in_room(&server, &token, now), "the new connection holds it");

    // Gone after the grace, and joining again naming it: the same participant all
    // the same (a phone that took a minute to find a network).
    drop(back);
    live_open(&server, 0).await;
    let now = wyvrn_service::now();
    server.state.rooms.sweep(&server.state.community, now + LIVE_GRACE + 5);
    assert!(!in_room(&server, &token, now));
    let late = voice(&bob, "join", json!({ "channel": lounge, "device": "b", "participant": id })).await;
    assert_eq!((late["body"]["participant"].as_str(), late["body"]["transport"]["token"].as_str()), (Some(id.as_str()), Some(token.as_str())));
    // Someone else, or another device, naming it is given one of its own.
    let theirs = voice(&alice, "join", json!({ "channel": lounge, "device": "b", "participant": id })).await;
    assert_ne!(theirs["body"]["participant"], id.as_str());
    let other_device = voice(&bob, "join", json!({ "channel": lounge, "device": "b2", "participant": id })).await;
    assert_ne!(other_device["body"]["participant"], id.as_str());
}

#[tokio::test]
async fn a_participant_whose_connection_closes_is_moved_to_another_its_device_speaks_over() {
    use wyvrn_community::voice::LIVE_GRACE;
    let server = voice_server().await;
    let (alice, bob) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&alice, &bob]);
    let lounge = voice_channel(&alice, "lounge", json!({})).await;
    let mut first = Live::open(&bob, &server).await;
    first.send(&bob, "join", json!({ "channel": lounge, "device": "b" })).await;
    let joined = first.next_of(&bob, "joined").await;
    let token = joined["body"]["transport"]["token"].as_str().unwrap().to_string();
    let id = joined["body"]["participant"].as_str().unwrap().to_string();
    // Its device opens another (a network that changed) and speaks over it before
    // the first is seen to close.
    let mut second = Live::open(&bob, &server).await;
    second.send(&bob, "state", json!({ "channel": lounge, "participant": id, "muted": false, "deafened": false, "sharing": {} })).await;
    second.send(&bob, "watch-presence", json!({})).await;
    second.next_of(&bob, "presence").await;
    live_open(&server, 2).await;
    drop(first);
    live_open(&server, 1).await;
    let now = wyvrn_service::now();
    server.state.rooms.sweep(&server.state.community, now + LIVE_GRACE + 5);
    assert!(in_room(&server, &token, now), "moved to the connection still open");
    // That one closing too, with no other: out after the grace.
    drop(second);
    live_open(&server, 0).await;
    let now = wyvrn_service::now();
    server.state.rooms.sweep(&server.state.community, now + LIVE_GRACE + 5);
    assert!(!in_room(&server, &token, now));

    // Another device's connection is not its own: not moved there.
    let mut phone = Live::open(&bob, &server).await;
    phone.send(&bob, "join", json!({ "channel": lounge, "device": "b" })).await;
    let token = phone.next_of(&bob, "joined").await["body"]["transport"]["token"].as_str().unwrap().to_string();
    let mut laptop = Live::open(&bob, &server).await;
    laptop.send(&bob, "join", json!({ "channel": lounge, "device": "l" })).await;
    laptop.next_of(&bob, "joined").await;
    live_open(&server, 2).await;
    drop(phone);
    live_open(&server, 1).await;
    let now = wyvrn_service::now();
    server.state.rooms.sweep(&server.state.community, now + LIVE_GRACE + 5);
    assert!(!in_room(&server, &token, now), "the phone's participant is out, though the laptop's connection is open");
}

#[tokio::test]
async fn after_a_restart_a_device_joining_again_is_the_participant_it_was_with_the_same_token() {
    use wyvrn_community::voice::{Grant, Rooms, RESTART_GRACE};
    let server = voice_server().await;
    let (alice, bob) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&alice, &bob]);
    let lounge = voice_channel(&alice, "lounge", json!({})).await;
    let community = &server.state.community;
    let member = community.store.member(&bob.did()).unwrap().unwrap();
    let join = |body: Value| json!({ "id": uuid::Uuid::new_v4().to_string(), "type": format!("{V}join"), "body": body });
    let now = wyvrn_service::now();
    let secret = wyvrn_community::voice::secret_from(&[7; 32]);

    let before = Rooms::with_token_prefix("x.").with_secret(secret);
    let joined = before.handle(community, &server.did, &member, &join(json!({ "channel": lounge, "device": "b" })), None, now).unwrap().reply.unwrap();
    let id = joined["body"]["participant"].as_str().unwrap().to_string();
    let token = joined["body"]["transport"]["token"].as_str().unwrap().to_string();

    // Started again with the same key: the token is asked about again before its
    // app has joined again, and isn't refused, only not yet known.
    let after = Rooms::with_token_prefix("x.").with_secret(secret);
    assert_eq!(after.grant(community, &server.did, &token, now), Grant::NotYet);
    assert_eq!(after.grant(community, &server.did, "x.p-0000000000000000.00", now), Grant::Refused, "not one of its tokens");
    assert_eq!(Rooms::with_token_prefix("x.").grant(community, &server.did, &token, now), Grant::Refused, "made with another key");
    let again = after.handle(community, &server.did, &member, &join(json!({ "channel": lounge, "device": "b", "participant": id })), None, now).unwrap().reply.unwrap();
    assert_eq!((again["body"]["participant"].as_str(), again["body"]["transport"]["token"].as_str()), (Some(id.as_str()), Some(token.as_str())));
    assert!(matches!(after.grant(community, &server.did, &token, now), Grant::May(_)));
    // Left since: refused at once, grace or none.
    after.handle(community, &server.did, &member, &json!({ "type": format!("{V}leave"), "body": { "channel": lounge } }), None, now).unwrap();
    assert_eq!(after.grant(community, &server.did, &token, now), Grant::Refused);
    // Long after starting, a token nobody holds is refused.
    let long_after = Rooms::with_token_prefix("x.").with_secret(secret).started_at(now - RESTART_GRACE - 5);
    assert_eq!(long_after.grant(community, &server.did, &token, now), Grant::Refused);
}

#[tokio::test]
async fn a_moderator_taking_someone_out_says_so_in_presence() {
    let server = voice_server().await;
    let (admin, bob) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &bob]);
    let lounge = voice_channel(&admin, "lounge", json!({})).await;
    let mut live = Live::open(&bob, &server).await;
    live.send(&bob, "watch-presence", json!({})).await;
    live.next_of(&bob, "presence").await;
    live.send(&bob, "join", json!({ "channel": lounge, "device": "b" })).await;
    let id = live.next_of(&bob, "joined").await["body"]["participant"].as_str().unwrap().to_string();
    live.next_of(&bob, "presence").await;
    tell(&admin, "moderate", json!({ "channel": lounge, "participant": id, "remove": true })).await;
    let told = live.next_of(&bob, "presence").await;
    assert_eq!(told["body"]["channels"][0]["removed"], json!([id]), "{told}");
    assert_eq!(told["body"]["channels"][0]["participants"], json!([]));
}

#[tokio::test]
async fn a_voice_channel_has_a_limit_and_one_room_at_a_time() {
    let server = voice_server().await;
    let (alice, bob, carol) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&alice, &bob, &carol]);
    let small = voice_channel(&alice, "small", json!({ "limit": 2 })).await;
    let other = voice_channel(&alice, "other", json!({})).await;
    voice(&alice, "join", json!({ "channel": small })).await;
    voice(&bob, "join", json!({ "channel": small })).await;
    assert_eq!(voice(&carol, "join", json!({ "channel": small })).await["body"]["code"], "e.p.req.room-full");
    // Bob moving to another room makes space.
    let moved = voice(&bob, "join", json!({ "channel": other })).await;
    assert_eq!(kind(&moved), "joined");
    assert_eq!(kind(&voice(&carol, "join", json!({ "channel": small })).await), "joined");
    let stranger = Peer::start(&server).await;
    assert_eq!(voice(&stranger, "join", json!({ "channel": small })).await["body"]["code"], "e.p.trust.not-authorized");
}

#[tokio::test]
async fn a_member_in_a_room_from_two_devices_is_two_participants_and_can_move_to_one() {
    let server = voice_server().await;
    let (alice, bob) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&alice, &bob]);
    let lounge = voice_channel(&alice, "lounge", json!({})).await;
    let mut live = Live::open(&bob, &server).await;
    live.send(&bob, "watch-presence", json!({})).await;
    live.next_of(&bob, "presence").await;

    // Alice's desktop, then her phone: two participants, each told of the other.
    let desk = voice(&alice, "join", json!({ "channel": lounge, "device": "desk" })).await;
    let phone = voice(&alice, "join", json!({ "channel": lounge, "device": "phone" })).await;
    let (desk_id, phone_id) = (desk["body"]["participant"].as_str().unwrap().to_string(), phone["body"]["participant"].as_str().unwrap().to_string());
    assert_ne!(desk_id, phone_id);
    assert_ne!(desk["body"]["transport"]["token"], phone["body"]["transport"]["token"]);
    assert_eq!(phone["body"]["participants"][0]["participant"], desk_id);
    // The desktop asking again is the same participant, with its token.
    let again = voice(&alice, "join", json!({ "channel": lounge, "device": "desk" })).await;
    assert_eq!((again["body"]["participant"].as_str(), &again["body"]["transport"]["token"]), (Some(desk_id.as_str()), &desk["body"]["transport"]["token"]));

    // A key from one device to the other reaches the member, saying which it is for.
    let jwe = json!({ "protected": "e30", "ciphertext": "opaque" });
    tell(&alice, "keys", json!({ "channel": lounge, "participant": desk_id, "keys": [{ "to": phone_id, "kid": "d1", "jwe": jwe }] })).await;
    let key = alice.next_of(&format!("{V}keys")).await;
    assert_eq!((key["body"]["from"].as_str(), key["body"]["to"].as_str()), (Some(desk_id.as_str()), Some(phone_id.as_str())));

    // State names its participant; the other device's is left as it was.
    tell(&alice, "state", json!({ "channel": lounge, "participant": phone_id, "muted": true, "deafened": false, "sharing": {} })).await;
    let mut presence = live.next_of(&bob, "presence").await;
    while presence["body"]["channels"][0]["participants"].as_array().unwrap().iter().all(|p| p["muted"] != true) {
        presence = live.next_of(&bob, "presence").await;
    }
    let muted: Vec<&str> = presence["body"]["channels"][0]["participants"].as_array().unwrap().iter().filter(|p| p["muted"] == true).map(|p| p["participant"].as_str().unwrap()).collect();
    assert_eq!(muted, vec![phone_id.as_str()]);

    // Her laptop joins with replace ("move here"): the other two are out.
    let laptop = voice(&alice, "join", json!({ "channel": lounge, "device": "laptop", "replace": true })).await;
    assert_eq!(laptop["body"]["participants"], json!([]));
    let mut after = live.next_of(&bob, "presence").await;
    while after["body"]["channels"][0]["participants"].as_array().unwrap().len() != 1 {
        after = live.next_of(&bob, "presence").await;
    }
    assert_eq!(after["body"]["channels"][0]["participants"][0]["participant"], laptop["body"]["participant"]);

    // Leaving names the participant; one that sent none leaves with all of its.
    voice(&alice, "join", json!({ "channel": lounge, "device": "desk" })).await;
    tell(&alice, "leave", json!({ "channel": lounge })).await;
    let mut empty = live.next_of(&bob, "presence").await;
    while !empty["body"]["channels"][0]["participants"].as_array().unwrap().is_empty() {
        empty = live.next_of(&bob, "presence").await;
    }
}

/// A stand-in for Anthropic's Messages API: answers every request with `answer`,
/// and keeps what it was asked.
async fn stand_in_model(answer: &'static str) -> (String, Arc<tokio::sync::Mutex<Vec<Value>>>) {
    let asked = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let kept = asked.clone();
    let app = axum::Router::new().route(
        "/v1/messages",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let kept = kept.clone();
            async move {
                kept.lock().await.push(body);
                axum::Json(json!({ "content": [{ "type": "text", "text": answer }], "usage": { "input_tokens": 10, "output_tokens": 5 } }))
            }
        }),
    );
    // Peers here are on this machine: the agent POSTs to public addresses only, unless told (LIB-4).
    didcomm_agent::allow_private_hosts();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/messages", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, asked)
}

#[tokio::test]
async fn claude_answers_in_a_room_from_what_was_said_there_within_its_limits() {
    let (api, asked) = stand_in_model("A wyvern has two legs.").await;
    let server = start_server(&format!("[assistant]\napi_url = \"{api}\"\napi_key = \"test-key\"\ndaily_requests_per_member = 1\n")).await;
    let (admin, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member]);
    let joined = member.community("join", json!({})).await;
    // Whoever is let in is told what their posts are sent to.
    assert_eq!(joined["body"]["assistant"]["name"], "Claude");
    assert_eq!(joined["body"]["assistant"]["provider"], "Anthropic");
    let room = open_channel(&admin, "wyverns").await;
    member.next_of(&format!("{C}community")).await;

    let posted = member.community("post", json!({ "channel": room, "content": "what is a wyvern?" })).await;
    assert_eq!(kind(&posted), "posted");
    let mine = member.next_message().await;
    assert_eq!(mine["content"], "what is a wyvern?");
    // Claude answers in the room, as the server, answering that post.
    let answer = member.next_message().await;
    assert_eq!(answer["content"], "A wyvern has two legs.");
    assert_eq!(answer["author"]["did"], server.did);
    assert_eq!(answer["author"]["name"], "Claude");
    assert_eq!(answer["reply_to"]["id"], mine["id"]);
    // It was asked with the room's conversation, the asker under their name.
    let request = asked.lock().await.last().cloned().unwrap();
    assert_eq!(request["messages"][0]["role"], "user");
    assert!(request["messages"][0]["content"].as_str().unwrap().ends_with("what is a wyvern?"));
    assert!(request["system"].as_str().unwrap().contains("\"wyverns\""));

    // Over the day's limit, the member is told so in the room, and the model isn't asked.
    member.community("post", json!({ "channel": room, "content": "and a dragon?" })).await;
    member.next_message().await;
    let refused = member.next_message().await;
    assert!(refused["content"].as_str().unwrap().contains("in a day"), "{refused}");
    assert_eq!(asked.lock().await.len(), 1);
}

/// Advances `instance` with `event` and `input`, and returns the answer.
async fn advance(peer: &Peer, instance: &str, event: &str, input: Value) -> Value {
    peer.workflow("advance", json!({ "instance_id": instance, "event": event, "input": input })).await
}

#[tokio::test]
async fn roles_are_made_given_and_ranked_through_workflows() {
    let server = start_server("").await;
    let (owner, artist, other) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &artist, &other]);
    let channel = open_channel(&owner, "gallery").await;
    for peer in [&owner, &artist, &other] {
        peer.community("join", json!({})).await;
    }

    // A new community has Admin, Moderator and everyone; the first admin owns it.
    let told = owner.community("join", json!({})).await["body"].clone();
    assert_eq!(told["owner"], server.id(&owner));
    let names: Vec<&str> = told["roles"].as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["Admin", "Moderator", "everyone"]);
    assert_eq!(told["my_roles"], json!(["admin"]));
    assert_eq!(told["role"], "admin");

    // Only those who manage roles see the workflows, or may start them.
    let listed = artist.workflow("discover", json!({})).await;
    assert!(!listed["body"].to_string().contains("\"roles\""), "{listed}");
    let refused = artist.workflow("start", json!({ "template_id": "roles", "instance_id": "r0" })).await;
    assert_eq!(refused["body"]["code"], "not_authorized");
    assert!(owner.workflow("discover", json!({})).await["body"].to_string().contains("member-roles"));

    // The owner makes a role, Artist, that keeps order in channels.
    let list = owner.workflow("start", json!({ "template_id": "roles", "instance_id": "r1" })).await;
    assert_eq!(list["body"]["state"], "list", "{list}");
    let editing = advance(&owner, "r1", "create", json!({ "name": "Artist" })).await;
    assert_eq!(editing["body"]["state"], "edit", "{editing}");
    assert!(editing["body"]["ui"].to_string().contains("perm-manage_messages"));
    let taken = advance(&owner, "r1", "back", json!({})).await;
    assert_eq!(taken["body"]["state"], "list");
    assert_eq!(advance(&owner, "r1", "create", json!({ "name": "artist" })).await["body"]["code"], "guard_failed");
    let roles = owner.community("join", json!({})).await["body"]["roles"].clone();
    let artist_role = roles.as_array().unwrap().iter().find(|r| r["name"] == "Artist").unwrap()["id"].as_str().unwrap().to_string();
    // Only a role that grants everything says so, and no other permission is listed.
    let admin = roles.as_array().unwrap().iter().find(|r| r["name"] == "Admin").unwrap();
    assert_eq!(admin["administrator"], true, "{admin}");
    assert!(admin.get("permissions").is_none());
    assert!(roles.as_array().unwrap().iter().find(|r| r["name"] == "Artist").unwrap().get("administrator").is_none());
    advance(&owner, "r1", "edit", json!({ "role": artist_role })).await;
    let bad = advance(&owner, "r1", "save", json!({ "name": "Artist", "color": "blue" })).await;
    assert_eq!(bad["body"]["code"], "guard_failed");
    let saved = advance(&owner, "r1", "save", json!({ "name": "Artist", "color": "#9B59B6", "icon": "🎨", "mentionable": true, "perm-manage_messages": true, "perm-post": true })).await;
    assert_eq!(saved["body"]["state"], "list", "{saved}");
    assert!(saved["body"]["ui"].to_string().contains("Saved Artist."));
    // Everyone is told each change; the last says it as saved.
    let shown = loop {
        let told = other.next_of(&format!("{C}community")).await["body"].clone();
        let role = told["roles"].as_array().unwrap().iter().find(|r| r["id"] == artist_role.as_str()).cloned();
        if let Some(role) = role.filter(|role| role.get("color").is_some()) {
            break role;
        }
    };
    assert_eq!(shown, json!({ "id": artist_role, "name": "Artist", "color": "#9b59b6", "icon": "🎨", "mentionable": true, "hoist": false, "self_assignable": false }));
    assert_eq!(advance(&owner, "r1", "done", json!({})).await["type"], format!("{W}complete"));

    // Given the role, a member removes someone else's post, as they couldn't before.
    other.community("post", json!({ "channel": channel, "id": "p1", "content": "spam" })).await;
    let before = artist.ask("https://wyvrn.app/message-edits/1.0/delete", json!({ "to": { "id": "p1", "author": server.id(&other) } })).await;
    assert_eq!(before["body"]["code"], "e.p.trust.not-authorized");
    owner.workflow("start", json!({ "template_id": "member-roles", "instance_id": "m1", "context": { "member": artist.did() } })).await;
    let given = advance(&owner, "m1", "save", json!({ format!("role-{artist_role}"): true })).await;
    assert_eq!(kind(&given), "complete", "{given}");
    let now_told = loop {
        let told = artist.next_of(&format!("{C}community")).await["body"].clone();
        if told["my_roles"] != json!([]) {
            break told;
        }
    };
    assert_eq!(now_told["my_roles"], json!([artist_role]));
    assert_eq!(now_told["role"], "moderator");
    assert!(now_told["channels"][0]["permissions"].as_array().unwrap().contains(&json!("manage_messages")));
    let removed = artist.ask("https://wyvrn.app/message-edits/1.0/delete", json!({ "to": { "id": "p1", "author": other.did() } })).await;
    assert_eq!(removed["body"]["removed_by"], server.id(&artist), "{removed}");
    // A mentionable role may be mentioned by anyone.
    other.community("post", json!({ "channel": channel, "id": "p2", "content": "@Artist look", "mentions": [{ "who": format!("role:{artist_role}"), "name": "Artist" }, { "who": "everyone", "name": "everyone" }] })).await;
    let mentioned = other.community("history-request", json!({ "channel": channel })).await["body"]["messages"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(mentioned["mentions"], json!([{ "who": format!("role:{artist_role}"), "name": "Artist" }]));

    // Members list who holds what.
    let members = owner.community("members-request", json!({})).await;
    let entry = members["body"]["members"].as_array().unwrap().iter().find(|m| m["did"] == artist.did()).unwrap().clone();
    assert_eq!(entry["roles"], json!([artist_role]));
}

#[tokio::test]
async fn a_channel_can_be_made_read_only_and_rank_limits_moderators() {
    let server = start_server("").await;
    let (owner, moderator, member) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &moderator, &member]);
    let channel = open_channel(&owner, "news").await;
    for peer in [&owner, &moderator, &member] {
        peer.community("join", json!({})).await;
    }
    owner.community("set-member", json!({ "did": moderator.did(), "role": "moderator" })).await;

    // Read-only: members can't post; a role the channel allows still can.
    let opened = owner.workflow("start", json!({ "template_id": "channel-permissions", "instance_id": "c1", "context": { "channel": channel } })).await;
    assert_eq!(opened["body"]["state"], "roles", "{opened}");
    // Listed: everyone, and only roles something is set for; the rest are offered to add.
    let ui = opened["body"]["ui"].to_string();
    assert!(ui.contains("everyone: as everywhere") && !ui.contains("Moderator: as everywhere"), "{opened}");
    let adding = opened["body"]["ui"].as_array().unwrap().iter().find_map(|item| item["children"].as_array()?.iter().find(|c| c["format"] == "member-or-role").cloned()).expect("a field to add a role or member");
    assert!(adding["roles"].as_array().unwrap().iter().any(|r| r["id"] == "moderator"), "{adding}");
    let locked = advance(&owner, "c1", "read_only", json!({})).await;
    assert!(locked["body"]["ui"].to_string().contains("Let everyone post"), "{locked}");
    assert_eq!(member.community("post", json!({ "channel": channel, "content": "hi" })).await["body"]["code"], "e.p.trust.not-authorized");
    let told = member.community("join", json!({})).await["body"].clone();
    assert_eq!(told["channels"][0]["read_only"], true);
    assert!(!told["channels"][0]["permissions"].as_array().unwrap().contains(&json!("post")));
    advance(&owner, "c1", "edit", json!({ "who": "role:moderator" })).await;
    assert_eq!(advance(&owner, "c1", "save", json!({ "allow-post": true, "deny-post": true })).await["body"]["code"], "guard_failed");
    let saved = advance(&owner, "c1", "save", json!({ "allow-post": true })).await;
    assert!(saved["body"]["ui"].to_string().contains("Moderator: allows Post"), "{saved}");
    assert_eq!(kind(&moderator.community("post", json!({ "channel": channel, "content": "news" })).await), "posted");
    // Someone who doesn't manage channels can't open it.
    let refused = member.workflow("start", json!({ "template_id": "channel-permissions", "instance_id": "c2", "context": { "channel": channel } })).await;
    assert_eq!(refused["body"]["code"], "not_authorized");

    // A moderator lets in, and takes out a member, but not an admin; and can't
    // manage roles at all.
    assert_eq!(kind(&moderator.community("set-member", json!({ "did": member.did(), "role": null })).await), "members");
    assert_eq!(moderator.community("set-member", json!({ "did": owner.did(), "role": null })).await["body"]["code"], "e.p.msg.owner");
    assert_eq!(moderator.community("set-member", json!({ "did": member.did(), "role": "moderator" })).await["body"]["code"], "e.p.trust.not-authorized");
    assert_eq!(moderator.workflow("start", json!({ "template_id": "roles", "instance_id": "r9" })).await["body"]["code"], "not_authorized");
}

#[tokio::test]
async fn bans_timeouts_slow_mode_and_bulk_removal_are_kept_in_the_audit_log() {
    let server = start_server("max_posts_per_minute = 5").await;
    let (owner, moderator, member, stranger) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &moderator, &member]);
    let channel = open_channel(&owner, "general").await;
    for peer in [&owner, &moderator, &member] {
        peer.community("join", json!({})).await;
    }
    owner.community("set-member", json!({ "did": moderator.did(), "role": "moderator" })).await;

    // Slow mode: one post a minute, but not for whoever may ignore it.
    let set = owner.community("update-channel", json!({ "channel": channel, "slow_mode": 60 })).await;
    assert_eq!(set["body"]["channels"][0]["slow_mode"], 60, "{set}");
    assert_eq!(member.community("update-channel", json!({ "channel": channel, "slow_mode": 0 })).await["body"]["code"], "e.p.trust.not-authorized");
    assert_eq!(kind(&member.community("post", json!({ "channel": channel, "id": "m1", "content": "one" })).await), "posted");
    let slow = member.community("post", json!({ "channel": channel, "content": "two" })).await;
    assert_eq!(slow["body"]["code"], "e.p.msg.slow-mode", "{slow}");
    assert!(slow["body"]["args"]["retry_after"].as_i64().unwrap() > 0);
    // Sent again after a lost answer, a post is the same post.
    assert_eq!(kind(&member.community("post", json!({ "channel": channel, "id": "m1", "content": "one" })).await), "posted");
    assert_eq!(kind(&moderator.community("post", json!({ "channel": channel, "content": "mods may" })).await), "posted");
    owner.community("update-channel", json!({ "channel": channel, "slow_mode": 0 })).await;

    // A server's own limit: so many a minute, anywhere.
    for n in 0..4 {
        member.community("post", json!({ "channel": channel, "id": format!("r{n}"), "content": "fast" })).await;
    }
    assert_eq!(member.community("post", json!({ "channel": channel, "content": "too fast" })).await["body"]["code"], "e.p.req.rate-limited");

    // A timeout: still in, but quiet. Told until when.
    let timed = moderator.community("timeout", json!({ "did": member.did(), "seconds": 600, "reason": "cool off" })).await;
    let listed = timed["body"]["members"].as_array().unwrap().iter().find(|m| m["did"] == member.did()).unwrap().clone();
    assert!(listed["timed_out_until"].as_i64().is_some(), "{timed}");
    let told = member.community("join", json!({})).await["body"].clone();
    assert!(told["timed_out_until"].as_i64().is_some());
    assert_eq!(member.ask("https://wyvrn.app/message-reactions/1.0/reactions", json!({ "to": { "id": "m1" }, "emoji": ["👍"] })).await["body"]["code"], "e.p.msg.timed-out");
    assert_eq!(moderator.community("timeout", json!({ "did": owner.did(), "seconds": 600 })).await["body"]["code"], "e.p.msg.owner");
    assert_eq!(member.community("timeout", json!({ "did": moderator.did(), "seconds": 600 })).await["body"]["code"], "e.p.trust.not-authorized");
    moderator.community("timeout", json!({ "did": member.did(), "seconds": 0 })).await;
    assert!(member.community("join", json!({})).await["body"].get("timed_out_until").is_none());

    // Bulk removal: the member's posts in the last hour.
    let bulk = moderator.community("bulk-delete", json!({ "channel": channel, "author": member.did(), "seconds": 3600 })).await;
    assert_eq!(bulk["body"]["removed"], 5, "{bulk}");
    let history = owner.community("history-request", json!({ "channel": channel })).await;
    assert!(history["body"]["messages"].as_array().unwrap().iter().filter(|m| m["author"]["member"] == server.id(&member)).all(|m| m["deleted"] == true));

    // Moderators don't ban by default; the owner bans, and the banned stay out.
    assert_eq!(moderator.community("ban", json!({ "did": member.did() })).await["body"]["code"], "e.p.trust.not-authorized");
    let banned = owner.community("ban", json!({ "did": member.did(), "reason": "spam" })).await;
    assert_eq!(banned["body"]["bans"][0]["did"], member.did(), "{banned}");
    assert_eq!(member.next_of(&format!("{C}removed")).await["body"]["was"], "banned");
    assert_eq!(member.community("join", json!({})).await["body"]["code"], "e.p.trust.not-authorized");
    // Someone who never was a member can be banned before they ask.
    owner.community("ban", json!({ "did": stranger.did(), "seconds": 3600 })).await;
    assert_eq!(stranger.community("join", json!({})).await["body"]["code"], "e.p.trust.not-authorized");
    owner.community("unban", json!({ "did": member.did() })).await;
    assert_eq!(kind(&member.community("join", json!({})).await), "waiting");

    // The audit log says who did all that; the member's history gathers what was done to them.
    let audit = owner.community("audit-request", json!({})).await;
    let actions: Vec<&str> = audit["body"]["entries"].as_array().unwrap().iter().map(|e| e["action"].as_str().unwrap()).collect();
    for expected in ["member.unban", "member.ban", "post.bulk-remove", "member.timeout", "channel.update", "member.roles", "channel.create"] {
        assert!(actions.contains(&expected), "{expected} in {actions:?}");
    }
    let only = owner.community("audit-request", json!({ "action": "member.timeout", "limit": 1 })).await;
    assert_eq!(only["body"]["entries"].as_array().unwrap().len(), 1);
    assert_eq!(only["body"]["more"], true);
    assert_eq!(member.community("audit-request", json!({})).await["type"], PROBLEM);
    let history = moderator.community("member-history-request", json!({ "did": member.did() })).await;
    let done: Vec<&str> = history["body"]["actions"].as_array().unwrap().iter().map(|e| e["action"].as_str().unwrap()).collect();
    assert_eq!(done, ["member.unban", "member.ban", "member.timeout", "member.timeout"], "{history}");
}

#[tokio::test]
async fn the_banned_are_told_why_and_may_appeal_once_at_a_time_and_closing_appeals_bans_for_good() {
    let server = start_server("").await;
    let (owner, member, other) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &member, &other]);
    for peer in [&owner, &member, &other] {
        peer.community("join", json!({})).await;
    }

    // Banned with the reason shared: told it, and when they may first appeal (a day on).
    owner.community("ban", json!({ "did": member.did(), "reason": "spam", "share_reason": true, "seconds": 7 * 86400 })).await;
    let removed = member.next_of(&format!("{C}removed")).await;
    let ban = &removed["body"]["ban"];
    assert_eq!(ban["banned"], true, "{removed}");
    assert_eq!(ban["reason"], "spam");
    assert!(ban["until"].as_i64().is_some());
    assert_eq!(ban["appeals"]["state"], "wait");
    assert_eq!(ban["appeals"]["from"].as_i64().unwrap(), ban["at"].as_i64().unwrap() + 86400);
    assert_eq!(member.community("ban-status-request", json!({})).await["body"]["appeals"]["state"], "wait");
    let early = member.community("appeal", json!({ "text": "sorry" })).await;
    assert_eq!(early["body"]["code"], "e.p.msg.appeal-wait", "{early}");
    assert!(early["body"]["args"]["from"].as_i64().is_some());
    // Nothing else is theirs to ask.
    assert_eq!(member.community("post", json!({ "channel": "x", "content": "hi" })).await["body"]["code"], "e.p.trust.not-authorized");

    // The community takes appeals at once, with an hour between refused ones.
    let set = owner.community("set-appeals", json!({ "wait": 0, "cooldown": 3600 })).await;
    assert_eq!(set["body"]["appeals"]["wait"], 0, "{set}");
    assert_eq!(member.community("set-appeals", json!({ "wait": 0 })).await["body"]["code"], "e.p.trust.not-authorized");
    let sent = member.community("appeal", json!({ "text": "I was hacked,\nit wasn't me" })).await;
    assert_eq!(sent["body"]["appeals"]["state"], "pending", "{sent}");
    assert_eq!(sent["body"]["appeal"]["text"], "I was hacked,\nit wasn't me");
    assert_eq!(member.community("appeal", json!({ "text": "again" })).await["body"]["code"], "e.p.msg.appeal-pending");
    assert_eq!(owner.community("join", json!({})).await["body"]["appeals"]["waiting"], 1);

    // The moderator sees it with the ban, and refuses it, saying why.
    let appeals = owner.community("appeals-request", json!({})).await;
    let appeal = appeals["body"]["appeals"][0].clone();
    assert_eq!(appeal["member"], server.id(&member), "{appeals}");
    assert_eq!(appeal["ban"]["reason"], "spam");
    assert_eq!(other.community("appeals-request", json!({})).await["body"]["code"], "e.p.trust.not-authorized");
    let refused = owner.community("decide-appeal", json!({ "id": appeal["id"], "decision": "refuse", "reply": "The logs say otherwise." })).await;
    assert_eq!(refused["body"]["appeals"].as_array().unwrap().len(), 0, "{refused}");
    let told = member.next_of(&format!("{C}ban-status")).await;
    assert_eq!(told["body"]["appeal"]["state"], "refused", "{told}");
    assert_eq!(told["body"]["appeal"]["reply"], "The logs say otherwise.");
    assert_eq!(told["body"]["appeals"]["state"], "wait");
    assert!(told["body"]["appeals"]["from"].as_i64().unwrap() >= told["body"]["appeal"]["decided_at"].as_i64().unwrap() + 3600);

    // Refused and closed: banned for good, nothing more to ask.
    owner.community("set-appeals", json!({ "cooldown": 0 })).await;
    member.community("appeal", json!({ "text": "please" })).await;
    let id = owner.community("appeals-request", json!({})).await["body"]["appeals"][0]["id"].clone();
    owner.community("decide-appeal", json!({ "id": id, "decision": "close" })).await;
    let closed = member.next_of(&format!("{C}ban-status")).await;
    assert_eq!(closed["body"]["appeals"]["state"], "closed", "{closed}");
    assert!(closed["body"].get("until").is_none(), "permanent: {closed}");
    assert_eq!(member.community("appeal", json!({ "text": "pretty please" })).await["body"]["code"], "e.p.msg.appeal-closed");
    let bans = owner.community("bans-request", json!({})).await;
    assert_eq!(bans["body"]["bans"][0]["appeals_closed"], true, "{bans}");

    // A reason not shared isn't told; an appeal accepted lifts the ban, and they may ask in again.
    owner.community("ban", json!({ "did": other.did(), "reason": "between us" })).await;
    let removed = other.next_of(&format!("{C}removed")).await;
    assert!(removed["body"]["ban"].get("reason").is_none(), "{removed}");
    other.community("appeal", json!({ "text": "what did I do?" })).await;
    let id = owner.community("appeals-request", json!({})).await["body"]["appeals"][0]["id"].clone();
    owner.community("decide-appeal", json!({ "id": id, "decision": "accept", "reply": "Fair enough." })).await;
    let lifted = other.next_of(&format!("{C}ban-status")).await;
    assert_eq!(lifted["body"]["banned"], false, "{lifted}");
    assert_eq!(lifted["body"]["reply"], "Fair enough.");
    assert_eq!(other.community("ban-status-request", json!({})).await["body"]["banned"], false);
    assert_ne!(other.community("join", json!({})).await["body"]["code"], "e.p.trust.not-authorized");

    // Banned with no appeals at all, and lifted by hand: told so.
    owner.community("ban", json!({ "did": other.did(), "appeals": false, "seconds": 3600 })).await;
    let removed = other.next_of(&format!("{C}removed")).await;
    assert_eq!(removed["body"]["ban"]["appeals"]["state"], "closed", "{removed}");
    assert!(removed["body"]["ban"].get("until").is_none());
    owner.community("unban", json!({ "did": other.did() })).await;
    assert_eq!(other.next_of(&format!("{C}ban-status")).await["body"]["lifted"], true);

    let audit = owner.community("audit-request", json!({})).await;
    let actions: Vec<&str> = audit["body"]["entries"].as_array().unwrap().iter().map(|e| e["action"].as_str().unwrap()).collect();
    for expected in ["appeal.send", "appeal.refuse", "appeal.close", "appeal.accept", "community.appeals"] {
        assert!(actions.contains(&expected), "{expected} in {actions:?}");
    }
}

#[tokio::test]
async fn automod_refuses_holds_and_alerts_and_join_gates_ask_before_letting_in() {
    let server = start_server("").await;
    let (owner, member, newcomer) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &member]);
    let channel = open_channel(&owner, "general").await;
    let log = open_channel(&owner, "mod-log").await;
    for peer in [&owner, &member] {
        peer.community("join", json!({})).await;
    }

    // Two rules: one refuses a word and times out; one holds links.
    owner.workflow("start", json!({ "template_id": "automod", "instance_id": "a1" })).await;
    advance(&owner, "a1", "create", json!({ "name": "No scams" })).await;
    let bad = advance(&owner, "a1", "save", json!({ "name": "No scams", "patterns": "(unclosed" })).await;
    assert_eq!(bad["body"]["code"], "guard_failed", "{bad}");
    let saved = advance(&owner, "a1", "save", json!({ "name": "No scams", "enabled": true, "words": "scam*", "block": true, "alert_channel": "mod-log", "timeout_minutes": "5" })).await;
    assert!(saved["body"]["ui"].to_string().contains("Saved No scams."), "{saved}");
    advance(&owner, "a1", "create", json!({ "name": "Links" })).await;
    advance(&owner, "a1", "save", json!({ "name": "Links", "enabled": true, "links": true, "allowed_domains": "wyvrn.app", "hold": true })).await;
    assert_eq!(kind(&advance(&owner, "a1", "done", json!({})).await), "complete");

    // Refused, said in the log channel, and timed out.
    let refused = member.community("post", json!({ "channel": channel, "content": "this is a SCAMMER" })).await;
    assert_eq!(refused["body"]["code"], "e.p.msg.automod", "{refused}");
    assert_eq!(refused["body"]["args"]["rule"], "No scams");
    let alerted = owner.community("history-request", json!({ "channel": log })).await["body"]["messages"][0].clone();
    assert!(alerted["content"].as_str().unwrap().contains("refused a post"), "{alerted}");
    assert_eq!(alerted["author"]["name"], "AutoMod");
    assert_eq!(member.community("post", json!({ "channel": channel, "content": "sorry" })).await["body"]["code"], "e.p.msg.timed-out");
    owner.community("timeout", json!({ "did": member.did(), "seconds": 0 })).await;

    // Held: answered posted-but-held, sent to nobody; a moderator lets it through.
    assert_eq!(kind(&member.community("post", json!({ "channel": channel, "content": "docs at https://wyvrn.app/x" })).await), "posted");
    let held = member.community("post", json!({ "channel": channel, "id": "h1", "content": "look https://evil.example" })).await;
    assert_eq!(held["body"]["held"], true, "{held}");
    assert!(held["body"].get("seq").is_none());
    let told = owner.next_of(&format!("{C}held")).await;
    assert_eq!(told["body"]["posts"][0]["id"], "h1");
    let seen = owner.community("history-request", json!({ "channel": channel })).await;
    assert!(!seen["body"].to_string().contains("evil.example"));
    let released = owner.community("release-held", json!({ "id": "h1" })).await;
    assert_eq!(released["body"]["posts"], json!([]), "{released}");
    let placed = owner.community("history-request", json!({ "channel": channel })).await;
    assert!(placed["body"].to_string().contains("evil.example"));
    let audit = owner.community("audit-request", json!({})).await.to_string();
    assert!(audit.contains("automod.release") && audit.contains("automod.hold") && audit.contains("automod.block"));

    // Join gates: questions first, then the waiting list shows the answers.
    owner.community("set-admission", json!({ "admission": "admin" })).await;
    owner.workflow("start", json!({ "template_id": "join-gates", "instance_id": "g1" })).await;
    let gated = advance(&owner, "g1", "save", json!({ "post_wait": "10", "q0": "How did you find us?", "q0-required": true, "q1": "Pick one", "q1-options": "Art | Code" })).await;
    assert_eq!(kind(&gated), "complete", "{gated}");
    let asked = newcomer.community("join", json!({})).await;
    assert_eq!(kind(&asked), "join-questions", "{asked}");
    assert_eq!(asked["body"]["questions"][1]["options"], json!(["Art", "Code"]));
    assert_eq!(newcomer.community("join", json!({ "answers": { "q2": "Art" } })).await["body"]["code"], "e.p.msg.invalid-answers");
    assert_eq!(newcomer.community("join", json!({ "answers": { "q1": "A friend", "q2": "Music" } })).await["body"]["code"], "e.p.msg.invalid-answers");
    assert_eq!(kind(&newcomer.community("join", json!({ "answers": { "q1": "A friend", "q2": "Code" } })).await), "waiting");
    let members = owner.community("members-request", json!({})).await;
    assert_eq!(members["body"]["waiting"][0]["answers"], json!([{ "question": "How did you find us?", "answer": "A friend" }, { "question": "Pick one", "answer": "Code" }]));
    // Let in, they wait ten minutes to post; someone with a role doesn't.
    owner.community("set-member", json!({ "did": newcomer.did(), "role": "member" })).await;
    let told = newcomer.next_of(&format!("{C}community")).await;
    assert_eq!(told["body"]["gates"]["post_wait"], 10);
    let early = newcomer.community("post", json!({ "channel": channel, "content": "hi" })).await;
    assert_eq!(early["body"]["code"], "e.p.msg.too-new", "{early}");
    owner.community("set-member", json!({ "did": newcomer.did(), "role": "moderator" })).await;
    assert_eq!(kind(&newcomer.community("post", json!({ "channel": channel, "content": "hi" })).await), "posted");
}

#[tokio::test]
async fn automod_censors_disguised_words_and_unsafe_links_and_moderators_see_the_original() {
    let server = start_server("").await;
    let (owner, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &member]);
    let channel = open_channel(&owner, "general").await;
    for peer in [&owner, &member] {
        peer.community("join", json!({})).await;
    }
    // The ready-made "Family friendly" rule, and one of our own after it that refuses a word.
    owner.workflow("start", json!({ "template_id": "automod", "instance_id": "a1" })).await;
    let preset = advance(&owner, "a1", "preset", json!({ "preset": "family" })).await;
    let ui = preset["body"]["ui"].to_string();
    assert!(ui.contains("filter-profanity") && ui.contains("Censor the post"), "{preset}");
    // It refuses to begin with; set to censor instead, as an admin may.
    assert!(ui.contains(r#""form-id":"action""#) && ui.contains(r#""value":"block""#), "{preset}");
    advance(
        &owner,
        "a1",
        "save",
        json!({ "name": "Family friendly", "enabled": true, "filter-profanity": "mild", "filter-sexual": "mild", "filter-slurs": "mild", "filter-insults": "moderate", "allowed_words": "shiitake", "list-adult": true, "action": "censor" }),
    )
    .await;
    advance(&owner, "a1", "create", json!({ "name": "Pineapple" })).await;
    advance(&owner, "a1", "save", json!({ "name": "Pineapple", "enabled": true, "words": "pineapple", "action": "block" })).await;
    advance(&owner, "a1", "done", json!({})).await;

    // Censored: the disguised swear as dots, the adult link blocked, "ship" left be.
    let posted = member.community("post", json!({ "channel": channel, "id": "c1", "content": "Ship it, sh#t, see pornhub[.]com" })).await;
    assert_eq!(kind(&posted), "posted", "{posted}");
    assert_eq!(posted["body"]["content"], "Ship it, ••••, see <UNSAFE URL BLOCKED>");
    assert_eq!(posted["body"]["censored"]["by"], json!(["Family friendly"]));
    let seen = member.community("history-request", json!({ "channel": channel })).await["body"]["messages"][0].clone();
    assert_eq!(seen["content"], "Ship it, ••••, see <UNSAFE URL BLOCKED>");
    assert_eq!(seen["censored"]["by"], json!(["Family friendly"]));
    // What it said is for whoever manages posts, and nobody else.
    let original = owner.community("original-request", json!({ "to": { "id": "c1" } })).await;
    assert_eq!(original["body"]["content"], "Ship it, sh#t, see pornhub[.]com", "{original}");
    assert_eq!(member.community("original-request", json!({ "to": { "id": "c1" } })).await["body"]["code"], "e.p.trust.not-authorized");

    // A later rule still checks what is left: refused, though the first censored.
    let refused = member.community("post", json!({ "channel": channel, "content": "shit, pineapple" })).await;
    assert_eq!(refused["body"]["code"], "e.p.msg.automod", "{refused}");

    // An edit is checked too: written back, it is censored again; made clean, it isn't.
    let edited = member.ask("https://wyvrn.app/message-edits/1.0/edit", json!({ "to": { "id": "c1" }, "content": "what the f#ck" })).await;
    assert_eq!(edited["body"]["content"], "what the ••••", "{edited}");
    assert_eq!(owner.community("original-request", json!({ "to": { "id": "c1" } })).await["body"]["content"], "what the f#ck");
    let clean = member.ask("https://wyvrn.app/message-edits/1.0/edit", json!({ "to": { "id": "c1" }, "content": "all good" })).await;
    assert_eq!(clean["body"]["content"], "all good");
    assert!(clean["body"].get("censored").is_none(), "{clean}");
    assert_eq!(owner.community("original-request", json!({ "to": { "id": "c1" } })).await["body"]["code"], "e.p.msg.not-censored");
    let refused_edit = member.ask("https://wyvrn.app/message-edits/1.0/edit", json!({ "to": { "id": "c1" }, "content": "pineapple" })).await;
    assert_eq!(refused_edit["body"]["code"], "e.p.msg.automod");

    // Taken back: gone for everyone, but what it said is kept a while for whoever
    // manages posts ("see what was deleted"), and still for nobody else.
    let deleted = member.ask("https://wyvrn.app/message-edits/1.0/delete", json!({ "to": { "id": "c1" } })).await;
    assert_ne!(deleted["body"]["code"], json!("e.p.msg.unknown-post"), "{deleted}");
    let seen = member.community("history-request", json!({ "channel": channel })).await.to_string();
    assert!(!seen.contains("all good"), "{seen}");
    let kept = owner.community("original-request", json!({ "to": { "id": "c1" } })).await;
    assert_eq!(kept["body"]["content"], "all good", "{kept}");
    assert_eq!(kept["body"]["deleted"], true);
    assert_eq!(member.community("original-request", json!({ "to": { "id": "c1" } })).await["body"]["code"], "e.p.trust.not-authorized");

    // Whoever manages posts isn't checked.
    assert_eq!(owner.community("post", json!({ "channel": channel, "content": "sh#t" })).await["body"].get("censored"), None);
    let audit = owner.community("audit-request", json!({})).await.to_string();
    assert!(audit.contains("automod.censor"));
}

#[tokio::test]
async fn channels_are_ordered_in_categories_newcomers_are_onboarded_and_insights_count_totals() {
    let server = start_server("").await;
    let (owner, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &member]);
    let general = open_channel(&owner, "general").await;
    let art = open_channel(&owner, "art").await;
    let code = open_channel(&owner, "code").await;
    member.community("join", json!({})).await;

    // Projects, a category, takes art and code; code goes up within it.
    owner.workflow("start", json!({ "template_id": "channels", "instance_id": "c1" })).await;
    advance(&owner, "c1", "create_category", json!({ "name": "Projects" })).await;
    let projects = owner.community("join", json!({})).await["body"]["categories"][0]["id"].as_str().unwrap().to_string();
    for channel in [&art, &code] {
        advance(&owner, "c1", "move", json!({ "channel": channel })).await;
        let moved = advance(&owner, "c1", "to", json!({ "category": projects })).await;
        assert_eq!(moved["body"]["state"], "list", "{moved}");
    }
    advance(&owner, "c1", "up", json!({ "channel": code })).await;
    assert_eq!(advance(&owner, "c1", "up", json!({ "channel": code })).await["body"]["code"], "guard_failed");
    advance(&owner, "c1", "done", json!({})).await;
    let told = member.community("join", json!({})).await["body"].clone();
    assert_eq!(told["categories"], json!([{ "id": projects, "name": "Projects" }]));
    let order: Vec<(&str, Option<&str>)> = told["channels"].as_array().unwrap().iter().map(|c| (c["name"].as_str().unwrap(), c["category"].as_str())).collect();
    assert_eq!(order, [("general", None), ("code", Some(projects.as_str())), ("art", Some(projects.as_str()))]);

    // Onboarding: a welcome, a role to pick, and a channel suggested.
    owner.workflow("start", json!({ "template_id": "roles", "instance_id": "r1" })).await;
    advance(&owner, "r1", "create", json!({ "name": "Artist" })).await;
    advance(&owner, "r1", "save", json!({ "name": "Artist", "self_assignable": true })).await;
    owner.workflow("start", json!({ "template_id": "onboarding-setup", "instance_id": "o1" })).await;
    let set = advance(&owner, "o1", "save", json!({ "welcome": "Hello, and welcome.", format!("suggest-{art}"): true })).await;
    assert_eq!(kind(&set), "complete", "{set}");
    assert_eq!(member.community("join", json!({})).await["body"]["onboarding"], json!({ "done": false }));
    let welcome = member.workflow("start", json!({ "template_id": "onboarding", "instance_id": "w1" })).await;
    assert!(welcome["body"]["ui"].to_string().contains("Hello, and welcome."), "{welcome}");
    assert_eq!(welcome["body"]["artifacts"]["suggested"], json!([art]));
    let roles = advance(&member, "w1", "next", json!({})).await;
    let artist = roles["body"]["ui"].to_string();
    let artist_id = artist.split("role-").nth(1).unwrap().split('"').next().unwrap().to_string();
    advance(&member, "w1", "pick", json!({ format!("role-{artist_id}"): true })).await;
    assert_eq!(kind(&advance(&member, "w1", "done", json!({})).await), "complete");
    let after = member.community("join", json!({})).await["body"].clone();
    assert_eq!(after["onboarding"], json!({ "done": true }));
    assert_eq!(after["my_roles"], json!([artist_id]));

    // Insights: totals for the owner, refused to a member.
    member.community("post", json!({ "channel": general, "content": "one" })).await;
    owner.community("post", json!({ "channel": general, "content": "two" })).await;
    let insights = owner.community("insights-request", json!({})).await;
    let days = insights["body"]["days"].as_array().unwrap();
    assert_eq!(days.len(), 90, "{insights}");
    let today = days.last().unwrap();
    assert_eq!(today["posts"], 2);
    assert_eq!(today["active"], 2);
    assert_eq!(today["by_channel"][general.as_str()], 2);
    assert_eq!(insights["body"]["members"], 2);
    assert_eq!(member.community("insights-request", json!({})).await["type"], PROBLEM);
    // By the hour they were posted in, and time in voice (counted as rooms are swept).
    assert_eq!(insights["body"]["hours"].as_array().unwrap().iter().filter_map(|h| h.as_i64()).sum::<i64>(), 2, "{insights}");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    let store = &server.state.community.store;
    store.add_voice_time("lounge", &[owner.did(), member.did()], now, 90).unwrap();
    store.add_voice_time("lounge", &[owner.did()], now, 30).unwrap();
    store.add_voice_time("hall", &[member.did()], now, 60).unwrap();
    let insights = owner.community("insights-request", json!({})).await;
    let today = insights["body"]["days"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(today["voice_by_channel"]["lounge"], json!({ "minutes": 4, "people": 2 }), "{today}");
    assert_eq!(today["voice_by_channel"]["hall"], json!({ "minutes": 1, "people": 1 }));
    assert_eq!(today["voice_minutes"], 5);
    assert_eq!(today["voice_people"], 2);
    assert_eq!(today["reactions"], 0);
}

#[tokio::test]
async fn a_post_carries_its_authors_previews_and_copies_of_posts_kept_and_changed_by_an_edit() {
    let server = start_server("").await;
    let (owner, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &member]);
    let general = open_channel(&owner, "general").await;
    for peer in [&owner, &member] {
        peer.community("join", json!({})).await;
    }
    let link = "wyvrn://community?did=did:web:elsewhere.example&channel=news&seq=7";
    let copy = json!({ "community": "did:web:elsewhere.example", "community_name": "Elsewhere", "channel": "news", "channel_name": "news", "seq": 7, "author_name": "Bea", "content": "We ship on Friday", "posted_at": 1_700_000_000, "as_of": 1_700_000_100,
        "media": [{ "attachment": "c1", "width": 640, "height": 480 }], "who_knows": "dropped" });
    let picture = json!({ "id": "c1", "media_type": "image/png", "data": { "links": ["https://elsewhere.example/f/x"], "hash": "Qm1" } });
    let posted = member.community("post", json!({ "channel": general, "id": "p1", "content": format!("Look: {link}"),
        "previews": [{ "url": link, "title": "Bea in #news", "description": "We ship on Friday", "post": copy }], "attachments": [picture.clone(), { "id": "unused", "data": { "links": ["https://elsewhere.example/f/y"], "hash": "Qm2" } }] })).await;
    assert_eq!(kind(&posted), "posted", "{posted}");
    let history = owner.community("history-request", json!({ "channel": general })).await;
    let held = history["body"]["messages"].as_array().unwrap().iter().find(|m| m["id"] == "p1").unwrap().clone();
    assert_eq!(held["previews"][0]["post"]["content"], "We ship on Friday", "{held}");
    assert_eq!(held["previews"][0]["post"]["media"][0]["attachment"], "c1");
    // Only what the spec names, and only the attachments the previews name.
    assert!(held["previews"][0]["post"].get("who_knows").is_none());
    assert_eq!(held["attachments"], json!([picture]));
    assert!(held.get("media").is_none());

    // A preview of a link the post hasn't, a copy without its author, a picture
    // that isn't among the attachments: refused.
    for previews in [
        json!([{ "url": "https://other.example/" }]),
        json!([{ "url": link, "post": { "community": "did:web:elsewhere.example", "channel": "news", "seq": 7, "content": "x", "posted_at": 1, "as_of": 2 } }]),
        json!([{ "url": link, "image": "nope" }]),
    ] {
        let refused = member.community("post", json!({ "channel": general, "content": format!("Look: {link}"), "previews": previews })).await;
        assert_eq!(refused["body"]["code"], "e.p.msg.invalid-preview", "{refused}");
    }

    // An edit says them again: replaced, or gone with `null`; left out, kept.
    let edited = member.ask("https://wyvrn.app/message-edits/1.0/edit", json!({ "to": { "id": "p1" }, "content": format!("Look: {link}"), "previews": [{ "url": link, "title": "Bea in #news" }] })).await;
    assert!(edited["body"]["previews"][0].get("post").is_none(), "{edited}");
    assert!(edited["body"].get("attachments").is_none());
    let kept = member.ask("https://wyvrn.app/message-edits/1.0/edit", json!({ "to": { "id": "p1" }, "content": format!("Look again: {link}") })).await;
    assert_eq!(kept["body"]["previews"][0]["title"], "Bea in #news", "{kept}");
    let gone = member.ask("https://wyvrn.app/message-edits/1.0/edit", json!({ "to": { "id": "p1" }, "content": format!("Look again: {link}"), "previews": null })).await;
    assert!(gone["body"].get("previews").is_none(), "{gone}");

    // A copy's picture is a file posted: it takes attach_files.
    owner.workflow("start", json!({ "template_id": "channel-permissions", "instance_id": "cp", "context": { "channel": general } })).await;
    advance(&owner, "cp", "edit", json!({ "role": "everyone" })).await;
    advance(&owner, "cp", "save", json!({ "deny-attach_files": true })).await;
    let denied = member.community("post", json!({ "channel": general, "content": format!("Look: {link}"), "previews": [{ "url": link, "post": copy }], "attachments": [picture] })).await;
    assert_eq!(denied["body"]["code"], "e.p.trust.not-authorized");
    let text_only = member.community("post", json!({ "channel": general, "content": format!("Look: {link}"), "previews": [{ "url": link, "title": "Bea in #news" }] })).await;
    assert_eq!(kind(&text_only), "posted");
}

#[tokio::test]
async fn polls_forums_media_search_and_the_member_list() {
    let server = start_server("").await;
    let (owner, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &member]);
    let general = open_channel(&owner, "general").await;
    for peer in [&owner, &member] {
        peer.community("join", json!({})).await;
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;

    // A poll: votes replace votes, everyone sees who chose what.
    let bad = owner.community("post", json!({ "channel": general, "content": "", "poll": { "question": "Lunch?", "answers": [{ "text": "Soup" }], "ends_at": now + 7200 } })).await;
    assert_eq!(bad["body"]["code"], "e.p.msg.invalid-poll");
    let asked = owner.community("post", json!({ "channel": general, "id": "poll1", "content": "", "poll": { "question": "Lunch?", "answers": [{ "id": "a", "text": "Soup" }, { "id": "b", "text": "Salad", "emoji": "🥗" }], "ends_at": now + 7200 } })).await;
    assert_eq!(kind(&asked), "posted", "{asked}");
    let voted = member.community("vote", json!({ "to": { "id": "poll1" }, "answers": ["a"] })).await;
    assert_eq!(voted["body"]["poll"]["results"], json!([{ "id": "a", "voters": [server.id(&member)] }, { "id": "b", "voters": [] }]), "{voted}");
    let changed = member.community("vote", json!({ "to": { "id": "poll1" }, "answers": ["b"] })).await;
    assert_eq!(changed["body"]["poll"]["results"][1]["voters"], json!([server.id(&member)]));
    assert_eq!(member.community("vote", json!({ "to": { "id": "poll1" }, "answers": ["a", "b"] })).await["body"]["code"], "e.p.msg.invalid-vote");
    assert!(changed["body"]["poll"].get("closed").is_none());

    // Media: by reference only, and only where files may be posted.
    let attached = json!({ "channel": general, "content": "", "media": [{ "attachment": "f1" }], "attachments": [{ "id": "f1", "media_type": "image/png", "data": { "links": ["https://files.example/f/x"], "hash": "Qm1" } }] });
    assert_eq!(kind(&member.community("post", attached.clone()).await), "posted");
    let inline = json!({ "channel": general, "content": "", "media": [{ "attachment": "f1" }], "attachments": [{ "id": "f1", "data": { "base64": "AAAA" } }] });
    assert_eq!(member.community("post", inline).await["body"]["code"], "e.p.msg.invalid-media");
    owner.workflow("start", json!({ "template_id": "channel-permissions", "instance_id": "cp", "context": { "channel": general } })).await;
    advance(&owner, "cp", "edit", json!({ "role": "everyone" })).await;
    advance(&owner, "cp", "save", json!({ "deny-attach_files": true })).await;
    assert_eq!(member.community("post", attached).await["body"]["code"], "e.p.trust.not-authorized");
    let history = owner.community("history-request", json!({ "channel": general })).await;
    let posted = history["body"]["messages"].as_array().unwrap().iter().find(|m| m.get("media").is_some()).unwrap().clone();
    assert_eq!(posted["attachments"][0]["data"]["links"][0], "https://files.example/f/x");

    // A forum: each post begins a titled, tagged thread; an answer is in it.
    assert_eq!(member.community("create-channel", json!({ "name": "help", "kind": "forum" })).await["body"]["code"], "e.p.trust.not-authorized");
    let made = owner.community("create-channel", json!({ "name": "help", "kind": "forum", "tags": [{ "name": "Bug", "emoji": "🐛" }, { "name": "Idea" }] })).await;
    let forum = made["body"]["created"].as_str().unwrap().to_string();
    let listed = made["body"]["channels"].as_array().unwrap().iter().find(|c| c["id"] == forum.as_str()).unwrap().clone();
    assert_eq!(listed["kind"], "forum");
    let bug = listed["tags"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(member.community("post", json!({ "channel": forum, "content": "It crashes" })).await["body"]["code"], "e.p.msg.title-needed");
    member.community("post", json!({ "channel": forum, "id": "t1", "title": "Crash on start", "tags": [bug, "nope"], "content": "It crashes" })).await;
    member.community("post", json!({ "channel": forum, "content": "Which version?", "reply_to": { "id": "t1", "author": member.did() } })).await;
    let threads = owner.community("history-request", json!({ "channel": forum })).await;
    let first = threads["body"]["messages"][0].clone();
    assert_eq!(first["title"], "Crash on start", "{threads}");
    assert_eq!(first["tags"], json!([bug]));
    assert_eq!(first["grew"]["name"], "Crash on start");
    assert_eq!(first["grew"]["count"], 1);
    assert!(first["grew"]["last_at"].as_i64().is_some());
    assert_eq!(threads["body"]["messages"].as_array().unwrap().len(), 1);

    // Search, by every word, whatever the case; and history from a time.
    owner.community("post", json!({ "channel": general, "content": "The Blue whale is big" })).await;
    owner.community("post", json!({ "channel": general, "content": "a blue bird" })).await;
    let found = member.community("search-request", json!({ "query": "BLUE whale" })).await;
    assert_eq!(found["body"]["messages"].as_array().unwrap().len(), 1, "{found}");
    let both = member.community("search-request", json!({ "query": "blue", "limit": 1 })).await;
    assert_eq!(both["body"]["more"], true);
    let rest = member.community("search-request", json!({ "query": "blue", "before": both["body"]["next"] })).await;
    assert_eq!(rest["body"]["messages"][0]["content"], "The Blue whale is big");
    assert_eq!(member.community("search-request", json!({ "query": "a" })).await["body"]["code"], "e.p.msg.invalid-query");
    // A member searches at most SEARCHES_A_MINUTE times a minute (a search reads posts one by one).
    let limit = wyvrn_community::posting::SEARCHES_A_MINUTE as usize;
    let mut refused = None;
    for n in 0..=2 * limit {
        let answer = owner.community("search-request", json!({ "query": "blue" })).await;
        if answer["body"]["code"] == "e.p.req.rate-limited" {
            refused = Some(n);
            break;
        }
    }
    assert!(refused.is_some_and(|n| n >= limit), "{refused:?}");
    assert!(member.community("search-request", json!({ "query": "blue" })).await["body"].get("code").is_none(), "another member's searches are their own");
    let around = member.community("history-request", json!({ "channel": general, "at": now - 3600, "limit": 4 })).await;
    assert_eq!(around["body"]["more"], false, "{around}");
    assert_eq!(around["body"]["newer"], true);

    // The member list: since when, and who chose to be seen online (none connected here).
    let members = owner.community("members-request", json!({})).await;
    assert!(members["body"]["members"][0]["since"].as_i64().is_some());
    let shared = member.community("set-presence", json!({ "share": true, "status": "dnd" })).await;
    assert_eq!(shared["body"]["presence"], json!({ "share": true, "status": "dnd" }));
    assert_eq!(member.community("set-presence", json!({ "status": "away" })).await["body"]["code"], "e.p.msg.invalid-presence");
    let members = owner.community("members-request", json!({})).await;
    assert!(members["body"]["members"].as_array().unwrap().iter().all(|m| m.get("presence").is_none()));
}

#[tokio::test]
async fn members_put_the_files_they_attach_at_the_community() {
    let server = start_server_with("", true).await;
    let (owner, member, stranger) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &member]);
    let told = member.community("join", json!({})).await;
    assert_eq!(told["body"]["files"]["max_file_bytes"], 25 * 1024 * 1024, "{told}");

    let bytes = b"a picture, as far as anyone knows".to_vec();
    let hash = wyvrn_files::hash::of_bytes(&bytes);
    let ask = json!({ "name": "pic.png", "media_type": "image/png", "byte_count": bytes.len(), "hash": hash });
    let granted = member.ask("https://wyvrn.app/files/1.0/upload", ask.clone()).await;
    assert_eq!(kind(&granted), "upload-granted", "{granted}");
    let http = reqwest::Client::new();
    let upload_url = granted["body"]["upload_url"].as_str().unwrap();
    // Nothing is taken for an upload that isn't there, nor more than one has room
    // for (security review 2026-12, STORM-8).
    let nowhere = format!("{}u/{}", server.url, "0".repeat(27));
    assert_eq!(http.put(&nowhere).header("upload-offset", "0").body(vec![0u8; 1024]).send().await.unwrap().status(), 404);
    let mut longer = bytes.clone();
    longer.push(b'!');
    assert_eq!(http.put(upload_url).header("upload-offset", "0").body(longer).send().await.unwrap().status(), 413);
    let put = http.put(upload_url).header("upload-offset", "0").body(bytes.clone()).send().await.unwrap();
    assert_eq!(put.status(), 204);
    let done = member.ask("https://wyvrn.app/files/1.0/complete", json!({ "file": granted["body"]["file"] })).await;
    assert_eq!(kind(&done), "completed", "{done}");
    let url = done["body"]["url"].as_str().unwrap();
    assert!(url.starts_with(&server.url), "{url}");
    let answer = http.get(url).send().await.unwrap();
    // Never run as a page of the web view's, whatever it says it is (STORM-16).
    assert!(answer.headers()["content-security-policy"].to_str().unwrap().starts_with("sandbox"));
    assert_eq!(answer.headers()["x-content-type-options"], "nosniff");
    assert_eq!(answer.headers()["content-type"], "image/png");
    let fetched = answer.bytes().await.unwrap();
    assert_eq!(fetched.to_vec(), bytes);

    // Someone who isn't in is answered as they are for anything else.
    let refused = stranger.ask("https://wyvrn.app/files/1.0/upload", ask).await;
    assert_eq!(refused["type"], PROBLEM, "{refused}");
}

/// A PNG that says it is `side` by `side`: enough for a pack to take it.
fn png_data_url(side: u32, salt: u8) -> String {
    use base64::Engine;
    let mut bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
    bytes.extend(side.to_be_bytes());
    bytes.extend(side.to_be_bytes());
    bytes.extend([8, 6, 0, 0, 0, 0, 0, 0, 0]);
    bytes.extend(b"\x00\x00\x00\x01IDAT");
    bytes.push(salt);
    format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes))
}

#[tokio::test]
async fn the_community_has_emoji_packs_of_its_own_made_by_whoever_may_manage_them() {
    let server = start_server_with("", true).await;
    let (owner, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &member]);
    member.community("join", json!({})).await;

    // A member without Manage expressions neither sees nor starts the workflow.
    assert!(!member.workflow("discover", json!({})).await.to_string().contains("new-emoji-pack"));
    assert_eq!(member.workflow("start", json!({ "template_id": "new-emoji-pack", "instance_id": "m1" })).await["body"]["code"], "not_authorized");

    // The owner makes one, as the community.
    assert!(owner.workflow("discover", json!({})).await.to_string().contains("new-emoji-pack"));
    let started = owner.workflow("start", json!({ "template_id": "new-emoji-pack", "instance_id": "e1" })).await;
    assert_eq!(kind(&started), "status", "{started}");
    advance(&owner, "e1", "set_title", json!({ "title": "Workshop" })).await;
    let added = advance(&owner, "e1", "add_emoji", json!({ "image": png_data_url(64, 1), "shortcode": "hammer_time" })).await;
    assert_eq!(kind(&added), "status", "{added}");
    advance(&owner, "e1", "publish", json!({})).await;
    advance(&owner, "e1", "skip_icon", json!({})).await;
    let done = advance(&owner, "e1", "set_name", json!({ "name": "workshop" })).await;
    assert_eq!(kind(&done), "complete", "{done}");

    // Every member is told of it, and anyone fetches it by its address.
    let told = member.community("join", json!({})).await;
    let link = told["body"]["expressions"]["packs"][0].as_str().unwrap().to_string();
    assert!(link.starts_with(&format!("{}s/", server.url)), "{link}");
    let pack: Value = reqwest::get(&link).await.unwrap().json().await.unwrap();
    assert_eq!(pack["title"], "Workshop", "{pack}");
}

#[tokio::test]
async fn a_community_holds_as_many_packs_and_as_full_as_its_host_allows() {
    let server = start_server_with("max_emoji_packs = 1\nmax_emoji_per_pack = 1", true).await;
    let owner = Peer::start(&server).await;
    server.admit(&[&owner]);
    owner.workflow("start", json!({ "template_id": "new-emoji-pack", "instance_id": "e1" })).await;
    advance(&owner, "e1", "set_title", json!({ "title": "Workshop" })).await;
    let added = advance(&owner, "e1", "add_emoji", json!({ "image": png_data_url(64, 1), "shortcode": "hammer_time" })).await;
    assert_eq!(kind(&added), "status", "{added}");
    // One in a pack: the second is refused.
    let second = advance(&owner, "e1", "add_emoji", json!({ "image": png_data_url(64, 2), "shortcode": "saw_time" })).await;
    assert!(second.to_string().contains("A pack holds 1 at most."), "{second}");
    advance(&owner, "e1", "publish", json!({})).await;
    advance(&owner, "e1", "skip_icon", json!({})).await;
    assert_eq!(kind(&advance(&owner, "e1", "set_name", json!({ "name": "workshop" })).await), "complete");

    // One pack: a second can't be named.
    owner.workflow("start", json!({ "template_id": "new-emoji-pack", "instance_id": "e2" })).await;
    advance(&owner, "e2", "set_title", json!({ "title": "More" })).await;
    advance(&owner, "e2", "add_emoji", json!({ "image": png_data_url(64, 3), "shortcode": "drill" })).await;
    advance(&owner, "e2", "publish", json!({})).await;
    advance(&owner, "e2", "skip_icon", json!({})).await;
    let refused = advance(&owner, "e2", "set_name", json!({ "name": "more" })).await;
    assert!(refused.to_string().contains("There is 1 emoji pack already"), "{refused}");
}

#[tokio::test]
async fn a_member_not_watching_is_sent_through_the_mediator_only_what_they_chose() {
    let server = start_server("").await;
    let (admin, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member]);
    let channel = open_channel(&admin, "general").await;
    member.community("join", json!({})).await;
    let post = |id: &str, extra: Value| {
        let mut body = json!({ "channel": channel, "id": id, "content": id });
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        body
    };

    // An app that has never said is sent everything, as before.
    admin.community("post", post("before", json!({}))).await;
    assert_eq!(member.next_message().await["id"], "before");

    // Having said (with no level: the default), mentions.
    let chose = member.community("set-notifications", json!({})).await;
    assert_eq!(chose["body"]["notifications"], json!({ "level": "mentions", "following": [] }));
    // Each post that isn't theirs to hear of is passed over: the next to arrive
    // is the next that concerns them.
    admin.community("post", post("plain", json!({}))).await;
    admin.community("post", post("named", json!({ "mentions": [{ "who": member.did(), "name": "m" }] }))).await;
    assert_eq!(member.next_message().await["id"], "named");
    admin.community("post", post("plain2", json!({}))).await;
    admin.community("post", post("all-of-you", json!({ "mentions": [{ "who": "everyone", "name": "everyone" }] }))).await;
    assert_eq!(member.next_message().await["id"], "all-of-you");
    // Their own post isn't sent back through the mediator; an answer to it is.
    member.community("post", post("mine", json!({}))).await;
    admin.community("post", post("answer", json!({ "reply_to": { "id": "mine", "author": member.did() } }))).await;
    assert_eq!(member.next_message().await["id"], "answer");

    // A thread they follow: in it, they hear of everything.
    admin.community("post", post("root", json!({}))).await;
    assert_eq!(kind(&admin.community("create-thread", json!({ "to": { "id": "root" } })).await), "changed");
    admin.community("post", post("unfollowed", json!({ "thread": "root" }))).await;
    let following = member.community("set-notifications", json!({ "follow": ["root", "no-such-thread"] })).await;
    assert_eq!(following["body"]["notifications"]["following"], json!(["root"]));
    admin.community("post", post("followed", json!({ "thread": "root" }))).await;
    assert_eq!(member.next_message().await["id"], "followed");

    // Nothing: not even a mention.
    member.community("set-notifications", json!({ "level": "nothing" })).await;
    admin.community("post", post("named2", json!({ "mentions": [{ "who": member.did(), "name": "m" }] }))).await;
    member.nothing_more().await;
    assert_eq!(member.community("set-notifications", json!({ "level": "loud" })).await["body"]["code"], "e.p.msg.invalid-level");
    // ...and all: everything.
    member.community("set-notifications", json!({ "level": "all" })).await;
    admin.community("post", post("everything", json!({}))).await;
    assert_eq!(member.next_message().await["id"], "everything");
}

/// DIDComm v2.1: "authcrypt implementations MUST be able to resolve the sender kid
/// from the apu header if skid is not set". A live connection takes its holder, and
/// tells the holder's later frames from anyone else's, by `skid` or else `apu`
/// (WYV-120): a COSE authcrypt carries only `apu`.
#[tokio::test]
async fn a_live_connection_knows_its_holder_by_apu_when_a_frame_has_no_skid() {
    use didcomm_core::crypto::Encoding;
    let server = start_server("").await;
    let (admin, member, stranger) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member, &stranger]);
    open_channel(&admin, "general").await;
    member.community("join", json!({})).await;
    stranger.community("join", json!({})).await;
    let watch = format!("{C}watch");
    let watching = format!("{C}community");

    // An apu-only hello, and an apu-only frame after it, are the holder's.
    let mut live = Live::open(&member, &server).await;
    live.send_encoded(&member, &watch, json!({}), Encoding::Cbor).await;
    live.next_typed(&member, &watching).await;
    // Someone else's frame on it, named by skid or by apu alone, is dropped
    // unanswered (an answer to them would fail to open as the member's, below).
    live.send_encoded(&stranger, &watch, json!({}), Encoding::Cbor).await;
    live.send_encoded(&stranger, &watch, json!({}), Encoding::Json).await;
    live.send_encoded(&member, &watch, json!({}), Encoding::Cbor).await;
    live.next_typed(&member, &watching).await;
    drop(live);

    // A connection that began with skid still takes the holder's apu-only frames.
    let mut live = Live::open(&member, &server).await;
    live.send_encoded(&member, &watch, json!({}), Encoding::Json).await;
    live.next_typed(&member, &watching).await;
    live.send_encoded(&stranger, &watch, json!({}), Encoding::Cbor).await;
    live.send_encoded(&member, &watch, json!({}), Encoding::Cbor).await;
    live.next_typed(&member, &watching).await;
}

#[tokio::test]
async fn a_watching_connection_is_sent_everything_and_the_mediator_only_what_concerns_them() {
    let server = start_server("").await;
    let (admin, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member]);
    let channel = open_channel(&admin, "general").await;
    member.community("join", json!({})).await;

    // Only on a live connection.
    assert_eq!(member.community("watch", json!({})).await["body"]["code"], "e.p.req.live-only");
    let mut live = Live::open(&member, &server).await;
    live.send_as(&member, &format!("{C}watch"), json!({})).await;
    let watching = live.next_typed(&member, &format!("{C}community")).await;
    let rev = watching["body"]["latest_rev"].as_i64().unwrap();
    // Speaking of it settled what reaches them otherwise.
    assert_eq!(watching["body"]["notifications"]["level"], "mentions");

    // Watching: every post, and every change to one, there and not through the mediator.
    admin.community("post", json!({ "channel": channel, "id": "w1", "content": "hello" })).await;
    assert_eq!(live.next_typed(&member, &format!("{C}message")).await["body"]["id"], "w1");
    let pinned = admin.ask("https://wyvrn.app/message-pins/1.0/pin", json!({ "to": { "id": "w1" } })).await;
    assert_eq!(kind(&pinned), "changed", "{pinned}");
    assert_eq!(live.next_typed(&member, &format!("{C}changed")).await["body"]["pinned"], true);
    member.nothing_more().await;

    // A mention comes through the mediator as well, watching or not: every other
    // device of theirs hears of it.
    admin.community("post", json!({ "channel": channel, "id": "w-named", "content": "@m", "mentions": [{ "who": member.did(), "name": "m" }] })).await;
    assert_eq!(live.next_typed(&member, &format!("{C}message")).await["body"]["id"], "w-named");
    assert_eq!(member.next_message().await["id"], "w-named");
    // Everything, chosen, is everything through the mediator only while nobody
    // watches: here, it is there and not through the mediator.
    member.community("set-notifications", json!({ "level": "all" })).await;
    admin.community("post", json!({ "channel": channel, "id": "w-all", "content": "busy" })).await;
    assert_eq!(live.next_typed(&member, &format!("{C}message")).await["body"]["id"], "w-all");
    member.nothing_more().await;
    member.community("set-notifications", json!({ "level": "mentions" })).await;

    // Stopped, it is as for anyone not watching: a mention comes through the mediator.
    live.send_as(&member, &format!("{C}watch"), json!({ "stop": true })).await;
    live.next_typed(&member, &format!("{C}community")).await;
    admin.community("post", json!({ "channel": channel, "id": "w2", "content": "quiet" })).await;
    admin.community("post", json!({ "channel": channel, "id": "w3", "content": "@m", "mentions": [{ "who": member.did(), "name": "m" }] })).await;
    assert_eq!(member.next_message().await["id"], "w3");
    // What wasn't sent is caught up on from the rev held.
    let caught = member.community("changes-request", json!({ "after_rev": rev })).await;
    let ids: Vec<&str> = caught["body"]["messages"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["w1", "w-named", "w-all", "w2", "w3"]);
}


/// A tiny PNG, in base64: one transparent pixel.
const PIXEL: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=";

/// Says `profile` to the server as user-profile/1.0 does, a picture and a banner
/// (where named) going as attachments.
async fn send_profile(peer: &Peer, profile: Value) {
    let attachment = |id: &str| json!({ "id": id, "media_type": "image/png", "data": { "base64": PIXEL } });
    let message = json!({
        "type": "https://didcomm.org/user-profile/1.0/profile",
        "body": { "profile": profile },
        "attachments": [attachment("pfp"), attachment("banner")],
    });
    peer.agent.send(&peer.server, &message).await.expect("sent");
}

#[tokio::test]
async fn members_know_each_other_by_member_id_and_only_moderators_are_told_dids() {
    let server = start_server("").await;
    let (admin, alice, bob) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &alice, &bob]);
    let channel = open_channel(&admin, "general").await;
    alice.community("join", json!({})).await;
    bob.community("join", json!({})).await;

    // A post reaches Bob naming Alice by her member id, and nowhere by her DID.
    alice.community("post", json!({ "channel": channel, "id": "p1", "content": "hello" })).await;
    let got = bob.next_of(&format!("{C}message")).await;
    assert_eq!(got["body"]["author"]["member"], server.id(&alice), "{got}");
    assert!(!got["body"].to_string().contains(&alice.did()), "{got}");

    // The member list: member ids to Bob, and DIDs as well to the admin.
    let to_bob = bob.community("members-request", json!({})).await;
    assert!(!to_bob["body"].to_string().contains("did:"), "{to_bob}");
    let listed: Vec<&str> = to_bob["body"]["members"].as_array().unwrap().iter().filter_map(|m| m["member"].as_str()).collect();
    assert!(listed.contains(&server.id(&alice).as_str()));
    let to_admin = admin.community("members-request", json!({})).await;
    let alice_there = to_admin["body"]["members"].as_array().unwrap().iter().find(|m| m["member"] == server.id(&alice)).unwrap().clone();
    assert_eq!(alice_there["did"], alice.did());

    // Who owns it, and who the receiver is, by member id.
    let community = bob.community("join", json!({})).await;
    assert!(community["body"]["owner"].as_str().is_some_and(|owner| !owner.starts_with("did:")), "{community}");
    assert_eq!(community["body"]["you"].as_str(), Some(server.id(&bob).as_str()));

    // A moderator names someone by member id, and it is them.
    let made = admin.community("set-member", json!({ "member": server.id(&bob), "role": "moderator" })).await;
    assert_eq!(kind(&made), "members", "{made}");
    assert_eq!(server.state.community.powers(&bob.did()).unwrap().older_role(), "moderator");
}

#[tokio::test]
async fn a_members_profile_is_kept_and_told_to_everyone_with_pictures_at_addresses() {
    let server = start_server("").await;
    let (admin, alice, bob) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &alice, &bob]);
    send_profile(&alice, json!({ "displayName": "Alice", "description": "Makes things.", "displayPicture": "#pfp", "banner": "#banner", "publicAddress": "did:webvh:Qm1:id.example:alice" })).await;

    let listed = bob.community("members-request", json!({})).await;
    let entry = listed["body"]["members"].as_array().unwrap().iter().find(|m| m["member"] == server.id(&alice)).unwrap().clone();
    assert_eq!((entry["name"].as_str(), entry["profile"]["description"].as_str()), (Some("Alice"), Some("Makes things.")), "{entry}");
    // A public address she isn't shown to hold isn't kept: anyone could name anyone's.
    assert!(entry["profile"]["publicAddress"].is_null(), "{entry}");
    let picture = entry["profile"]["picture"].as_str().unwrap().to_string();
    assert!(picture.starts_with(&server.url) && picture.contains(&server.id(&alice)), "{picture}");
    assert!(entry["profile"]["banner"].as_str().is_some());

    // The address gives the picture, kept for good; a made-up one gives nothing.
    let fetched = reqwest::get(&picture).await.unwrap();
    assert_eq!(fetched.status(), 200);
    assert_eq!(fetched.headers()["content-type"], "image/png");
    assert!(fetched.headers()["cache-control"].to_str().unwrap().contains("immutable"));
    assert_eq!(reqwest::get(format!("{}m/{}/picture/0000", server.url, server.id(&alice))).await.unwrap().status(), 404);

    // A nickname here is what she is shown as, her profile's name still told apart.
    let answered = alice.community("set-member-profile", json!({ "nickname": "Al" })).await;
    assert_eq!(kind(&answered), "members", "{answered}");
    let listed = bob.community("members-request", json!({})).await;
    let entry = listed["body"]["members"].as_array().unwrap().iter().find(|m| m["member"] == server.id(&alice)).unwrap().clone();
    assert_eq!((entry["name"].as_str(), entry["here"]["nickname"].as_str(), entry["profile"]["displayName"].as_str()), (Some("Al"), Some("Al"), Some("Alice")));
    assert_eq!(alice.community("set-member-profile", json!({ "nickname": "x".repeat(33) })).await["body"]["code"], "e.p.msg.too-long");
}

#[tokio::test]
async fn a_message_request_carries_the_askers_did_to_that_one_member_once_a_day() {
    let server = start_server("").await;
    let (admin, alice, bob) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &alice, &bob]);

    let sent = alice.community("message-request", json!({ "id": "r1", "to": server.id(&bob), "note": "about the meetup" })).await;
    assert_eq!((kind(&sent), sent["body"]["id"].as_str()), ("message-request-sent", Some("r1")));
    let passed = bob.next_of(&format!("{C}message-request")).await;
    assert_eq!((passed["body"]["id"].as_str(), passed["body"]["from"]["did"].as_str(), passed["body"]["from"]["member"].as_str()), (Some("r1"), Some(alice.did().as_str()), Some(server.id(&alice).as_str())));
    assert_eq!(passed["body"]["note"], "about the meetup");

    // A second the same day is answered the same, and passed on to nobody.
    let again = alice.community("message-request", json!({ "id": "r2", "to": server.id(&bob) })).await;
    assert_eq!(kind(&again), "message-request-sent");
    assert!(tokio::time::timeout(Duration::from_millis(500), bob.next_of(&format!("{C}message-request"))).await.is_err());

    // Nor to someone who takes none, which they are told they don't.
    assert_eq!(admin.community("join", json!({})).await["body"]["message_requests"], true);
    admin.community("set-member-profile", json!({ "requests": false })).await;
    assert_eq!(admin.community("join", json!({})).await["body"]["message_requests"], false);
    // "A member" on the web: their own to say, and told back to them.
    assert_eq!(admin.community("join", json!({})).await["body"]["web_anonymous"], false);
    assert_eq!(admin.community("set-member-profile", json!({ "web_anonymous": "yes" })).await["body"]["code"], "e.p.msg.invalid-profile");
    admin.community("set-member-profile", json!({ "web_anonymous": true })).await;
    let told = admin.community("join", json!({})).await;
    assert_eq!((told["body"]["web_anonymous"].as_bool(), told["body"]["message_requests"].as_bool()), (Some(true), Some(false)), "the rest as it was");
    let to_admin = bob.community("message-request", json!({ "id": "r3", "to": server.id(&admin) })).await;
    assert_eq!(kind(&to_admin), "message-request-sent");
    assert!(tokio::time::timeout(Duration::from_millis(500), admin.next_of(&format!("{C}message-request"))).await.is_err());
}

#[test]
fn a_member_who_changes_did_keeps_their_member_id_and_is_one_member() {
    let store = Store::in_memory().unwrap();
    let (old, middle, new) = ("did:peer:2.old", "did:peer:2.middle", "did:peer:2.new");
    store.set_member(old, wyvrn_community::store::Role::Member, 1).unwrap();
    let id = store.member_id(old, 1).unwrap();

    // Through a DID in the middle the server never saw, to one that wrote first.
    let written_first = store.member_id(new, 5).unwrap();
    store.rotate(middle, new, 6).unwrap();
    store.rotate(old, middle, 7).unwrap();
    assert_eq!(store.member_id(new, 8).unwrap(), id, "the older id stands");
    assert_eq!(store.did_of_member(&written_first).unwrap().as_deref(), Some(new), "the other still finds them");
    assert_eq!(store.did_of_member(&id).unwrap().as_deref(), Some(new));
    assert_eq!(store.current_did(old).unwrap(), new);
}

#[tokio::test]
async fn a_member_the_server_holds_no_profile_for_is_asked_for_it() {
    let server = start_server("").await;
    let (admin, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member]);
    let channel = open_channel(&admin, "general").await;
    member.community("join", json!({})).await;
    // Joined before the server kept pictures: nothing held for them.
    let posted = member.community("post", json!({ "channel": channel, "content": "hello" })).await;
    assert_eq!(kind(&posted), "posted", "{posted}");
    let asked = member.next_of("https://didcomm.org/user-profile/1.0/request-profile").await;
    assert_eq!(asked["body"], json!({}));
}

#[test]
fn owners_named_where_it_runs_are_all_owners_and_none_can_be_acted_on() {
    let config = wyvrn_community::config::CommunityConfig {
        owners: vec!["did:example:ana".into(), "did:example:ben".into()],
        ..Default::default()
    };
    let community = Community::new(Store::in_memory().unwrap(), config, None).unwrap();
    for did in ["did:example:ana", "did:example:ben", "did:example:cy"] {
        community.store.set_member(did, wyvrn_community::store::Role::Admin, 1).unwrap();
    }
    assert_eq!(community.owners().unwrap(), ["did:example:ana", "did:example:ben"]);
    assert_eq!(community.owner().unwrap().as_deref(), Some("did:example:ana"));
    assert!(community.is_owner("did:example:ben").unwrap());
    assert!(!community.is_owner("did:example:cy").unwrap());
    let ana = community.powers("did:example:ana").unwrap();
    let cy = community.powers("did:example:cy").unwrap();
    assert!(ana.owner);
    // An owner can't act on another owner, and an admin on neither.
    assert!(!community.outranks(&ana, "did:example:ben").unwrap());
    assert!(!community.outranks(&cy, "did:example:ana").unwrap());
    assert!(community.outranks(&ana, "did:example:cy").unwrap());
}

#[test]
fn an_owner_named_where_it_runs_stays_one_when_they_move() {
    let config = wyvrn_community::config::CommunityConfig { owners: vec!["did:peer:2.ana-old".into(), "did:peer:2.ben".into()], ..Default::default() };
    let community = Community::new(Store::in_memory().unwrap(), config, None).unwrap();
    community.store.set_member("did:peer:2.ana-old", wyvrn_community::store::Role::Admin, 1).unwrap();
    community.store.rotate("did:peer:2.ana-old", "did:peer:2.ana-mid", 2).unwrap();
    community.store.rotate("did:peer:2.ana-mid", "did:peer:2.ana-new", 3).unwrap();
    assert!(community.is_owner("did:peer:2.ana-new").unwrap());
    assert!(!community.is_owner("did:peer:2.ana-old").unwrap(), "a DID left behind is nobody's");
    assert_eq!(community.owners().unwrap(), ["did:peer:2.ana-new", "did:peer:2.ben"]);
    assert_eq!(community.owner().unwrap().as_deref(), Some("did:peer:2.ana-new"));
    assert!(community.powers("did:peer:2.ana-new").unwrap().owner);
}

#[test]
fn an_owner_named_by_a_public_address_is_one_under_the_did_they_write_from() {
    let named = "did:web:id.example:ana";
    let config = wyvrn_community::config::CommunityConfig { owners: vec!["did:peer:2.first".into(), named.into()], ..Default::default() };
    let community = Community::new(Store::in_memory().unwrap(), config, None).unwrap();
    // Before they have written, the address is listed as named, and nobody is it.
    assert_eq!(community.owners().unwrap(), ["did:peer:2.first", named]);
    assert!(!community.is_owner("did:peer:2.ana").unwrap());
    assert_eq!(community.owners_named_by_address_besides("did:peer:2.ana").unwrap(), [named]);

    community.note_owner_holder(named, "did:peer:2.ana").unwrap();
    assert!(community.is_owner("did:peer:2.ana").unwrap());
    assert!(!community.is_owner(named).unwrap());
    assert_eq!(community.owners().unwrap(), ["did:peer:2.first", "did:peer:2.ana"]);
    assert!(community.owners_named_by_address_besides("did:peer:2.ana").unwrap().is_empty(), "not looked up again");

    // It follows them when they move, and someone else shown to hold it takes it over.
    community.store.set_member("did:peer:2.ana", wyvrn_community::store::Role::Admin, 1).unwrap();
    community.store.rotate("did:peer:2.ana", "did:peer:2.ana-new", 2).unwrap();
    assert!(community.is_owner("did:peer:2.ana-new").unwrap());
    assert_eq!(community.owners_named_by_address_besides("did:peer:2.other").unwrap(), [named]);
    community.note_owner_holder(named, "did:peer:2.other").unwrap();
    assert!(community.is_owner("did:peer:2.other").unwrap());
    assert!(!community.is_owner("did:peer:2.ana-new").unwrap());
}

#[test]
fn every_owner_is_an_admin_too() {
    let mut config = wyvrn_community::config::CommunityConfig { admins: vec!["did:example:ana".into()], owners: vec!["did:example:ana".into(), "did:example:ben".into()], ..Default::default() };
    config.owners_are_admins();
    assert_eq!(config.admins, ["did:example:ana", "did:example:ben"]);
}

#[tokio::test]
async fn a_deleted_channel_waits_in_the_trash_and_comes_back_or_goes_for_good() {
    let server = start_server("").await;
    let (admin, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member]);
    let general = open_channel(&admin, "general").await;
    admin.community("post", json!({ "channel": general, "id": "g1", "content": "kept in the trash" })).await;

    // Only whoever may change it deletes it; then nobody is shown it, nor can post in it.
    assert_eq!(member.community("delete-channel", json!({ "channel": general })).await["body"]["code"], "e.p.trust.not-authorized");
    let deleted = admin.community("delete-channel", json!({ "channel": general })).await;
    assert_eq!(kind(&deleted), "community", "{deleted}");
    assert_eq!(deleted["body"]["channels"], json!([]));
    assert_eq!(member.community("post", json!({ "channel": general, "content": "hello?" })).await["body"]["code"], "e.p.msg.unknown-channel");
    // Its name is free while it waits.
    let again = open_channel(&admin, "general").await;

    // The trash is for those who manage channels: who put it there, and until when.
    assert_eq!(member.community("trash-request", json!({})).await["body"]["code"], "e.p.trust.not-authorized");
    let trash = admin.community("trash-request", json!({})).await;
    assert_eq!(kind(&trash), "trash");
    let listed = &trash["body"]["channels"][0];
    assert_eq!((listed["id"].as_str(), listed["name"].as_str(), listed["kind"].as_str()), (Some(general.as_str()), Some("general"), Some("text")));
    assert_eq!(listed["purge_at"].as_i64().unwrap() - listed["deleted_at"].as_i64().unwrap(), 30 * 86_400);
    assert_eq!(listed["by"], trash["body"]["channels"][0]["by"]);
    assert!(listed["by"].as_str().unwrap().starts_with('m'), "a member id: {listed}");

    // Brought back only once its name is free again; then it is as it was.
    assert_eq!(admin.community("restore-channel", json!({ "channel": general })).await["body"]["code"], "e.p.msg.name-taken");
    admin.community("update-channel", json!({ "channel": again, "name": "general-2" })).await;
    let restored = admin.community("restore-channel", json!({ "channel": general })).await;
    assert_eq!((kind(&restored), restored["body"]["channels"].as_array().unwrap().len()), ("trash", 0), "{restored}");
    assert_eq!(server.state.community.store.post_by_id("g1").unwrap().unwrap().content, "kept in the trash");

    // Deleted again and past its 30 days, it goes for good, posts and all.
    admin.community("delete-channel", json!({ "channel": general })).await;
    assert!(server.state.community.store.purge_trashed(0).unwrap().is_empty());
    let gone = server.state.community.store.purge_trashed(wyvrn_service::now() + 1).unwrap();
    assert_eq!(gone, [general.clone()]);
    assert!(server.state.community.store.post_by_id("g1").unwrap().is_none());
    assert_eq!(admin.community("trash-request", json!({})).await["body"]["channels"], json!([]));
}

#[tokio::test]
async fn channels_are_arranged_into_categories_all_at_once() {
    let server = start_server("").await;
    let (admin, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member]);
    let (a, b, c) = (open_channel(&admin, "alpha").await, open_channel(&admin, "beta").await, open_channel(&admin, "gamma").await);
    let order = |answer: &Value| answer["body"]["channels"].as_array().unwrap().iter().map(|c| (c["name"].as_str().unwrap().to_string(), c["category"].as_str().map(str::to_string))).collect::<Vec<_>>();

    assert_eq!(member.community("arrange", json!({ "categories": [], "channels": [] })).await["body"]["code"], "e.p.trust.not-authorized");
    // A new category, made by naming it with an id of the sender's; gamma first, in no category.
    let arranged = admin
        .community("arrange", json!({ "categories": [{ "id": "games", "name": "Games" }], "channels": [{ "id": c }, { "id": b, "category": "games" }, { "id": a, "category": "games" }] }))
        .await;
    assert_eq!(arranged["body"]["categories"], json!([{ "id": "games", "name": "Games" }]), "{arranged}");
    assert_eq!(order(&arranged), [("gamma".into(), None), ("beta".into(), Some("games".into())), ("alpha".into(), Some("games".into()))]);

    // Renamed, and a channel left out keeps its place; a category left out is gone, its channels with none.
    let renamed = admin.community("arrange", json!({ "categories": [{ "id": "games", "name": "Play" }], "channels": [{ "id": a, "category": "games" }] })).await;
    assert_eq!(renamed["body"]["categories"][0]["name"], "Play");
    let emptied = admin.community("arrange", json!({ "categories": [], "channels": [] })).await;
    assert!(order(&emptied).iter().all(|(_, category)| category.is_none()), "{emptied}");

    // Nonsense is refused.
    assert_eq!(admin.community("arrange", json!({ "categories": [], "channels": [{ "id": a, "category": "nowhere" }] })).await["body"]["code"], "e.p.msg.invalid-category");
    assert_eq!(admin.community("arrange", json!({ "categories": [], "channels": [{ "id": "nope" }] })).await["body"]["code"], "e.p.msg.unknown-channel");
    assert_eq!(admin.community("arrange", json!({ "categories": [{ "id": "bad id!", "name": "x" }], "channels": [] })).await["body"]["code"], "e.p.msg.invalid-category");
}

#[tokio::test]
async fn a_voice_channel_and_a_text_channel_may_share_a_name_but_two_of_a_kind_may_not() {
    let server = voice_server().await;
    let admin = Peer::start(&server).await;
    server.admit(&[&admin]);
    open_channel(&admin, "lounge").await;
    voice_channel(&admin, "lounge", json!({})).await;
    assert_eq!(admin.community("create-channel", json!({ "name": "Lounge", "kind": "voice", "voice": {} })).await["body"]["code"], "e.p.msg.name-taken");
    assert_eq!(admin.community("create-channel", json!({ "name": "lounge" })).await["body"]["code"], "e.p.msg.name-taken");
}

#[test]
fn the_trash_is_kept_and_emptied_in_mysql_too() {
    let Some(url) = std::env::var("WYVRN_TEST_DATABASE_URL").ok().filter(|url| !url.is_empty()) else { return };
    let server = url.trim_end_matches('/');
    let database = format!("wyvrn_test_trash_{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
    {
        let mut admin = mysql::Conn::new(mysql::Opts::from_url(server).unwrap()).unwrap();
        mysql::prelude::Queryable::query_drop(&mut admin, format!("CREATE DATABASE {database}")).unwrap();
    }
    let store = Store::open(&wyvrn_service::db::Location::MySql(format!("{server}/{database}"))).unwrap();
    store.add_channel("c1", "general", "", "did:example:admin", 1).unwrap();
    store.trash_channel("c1", "did:example:admin", 10).unwrap();
    assert!(store.channel("c1").unwrap().is_none());
    assert!(store.channel_named_among("general", false).unwrap().is_none());
    assert_eq!(store.trashed_channels().unwrap().len(), 1);
    assert!(store.restore_channel("c1").unwrap());
    assert!(store.channel("c1").unwrap().is_some());
    store.trash_channel("c1", "did:example:admin", 10).unwrap();
    assert_eq!(store.purge_trashed(11).unwrap(), ["c1"]);
    assert!(store.trashed_channels().unwrap().is_empty());
}

#[test]
fn where_events_go_and_what_waits_to_go_are_kept_in_mysql_too() {
    let Some(url) = std::env::var("WYVRN_TEST_DATABASE_URL").ok().filter(|url| !url.is_empty()) else { return };
    let server = url.trim_end_matches('/');
    let database = format!("wyvrn_test_events_{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
    {
        let mut admin = mysql::Conn::new(mysql::Opts::from_url(server).unwrap()).unwrap();
        mysql::prelude::Queryable::query_drop(&mut admin, format!("CREATE DATABASE {database}")).unwrap();
    }
    let store = Store::open(&wyvrn_service::db::Location::MySql(format!("{server}/{database}"))).unwrap();
    let mut hook = wyvrn_community::store::EventHook {
        id: "h1".into(),
        url: "https://example.com/events".into(),
        secret: "whsec_x".into(),
        events: vec!["post.created".into(), "member.joined".into()],
        channel: None,
        created_by: format!("did:example:{}", "a".repeat(2000)),
        created_at: 1,
        failures: 0,
        off_at: None,
    };
    store.save_event_hook(&hook).unwrap();
    hook.failures = 3;
    hook.off_at = Some(9);
    store.save_event_hook(&hook).unwrap();
    let kept = store.event_hook("h1").unwrap().unwrap();
    assert_eq!((kept.events.len(), kept.failures, kept.off_at), (2, 3, Some(9)));
    store.queue_event("e1", "h1", &"x".repeat(100_000), 5).unwrap();
    store.queue_event("e2", "h1", "{}", 7).unwrap();
    assert_eq!(store.due_events(6, 10).unwrap().len(), 1);
    store.event_later("e1", 1, 100).unwrap();
    assert_eq!(store.due_events(8, 10).unwrap().iter().map(|e| e.0.clone()).collect::<Vec<_>>(), ["e2"]);
    store.event_done("e2").unwrap();
    store.delete_event_hook("h1").unwrap();
    assert!(store.event_hook("h1").unwrap().is_none());
    // What it takes up, as a host measures it for its limit.
    assert!(store.bytes_used().unwrap() > 0);
    assert!(store.due_events(1000, 10).unwrap().is_empty());
}

#[test]
fn what_automod_censored_is_kept_in_mysql_too() {
    let Some(url) = std::env::var("WYVRN_TEST_DATABASE_URL").ok().filter(|url| !url.is_empty()) else { return };
    let server = url.trim_end_matches('/');
    let database = format!("wyvrn_test_censored_{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
    {
        let mut admin = mysql::Conn::new(mysql::Opts::from_url(server).unwrap()).unwrap();
        mysql::prelude::Queryable::query_drop(&mut admin, format!("CREATE DATABASE {database}")).unwrap();
    }
    let store = Store::open(&wyvrn_service::db::Location::MySql(format!("{server}/{database}"))).unwrap();
    store.add_channel("c1", "general", "", "did:example:admin", 1).unwrap();
    store.admit("did:example:member", wyvrn_community::store::Role::Member, 1).unwrap();
    let member = store.member("did:example:member").unwrap().unwrap();
    store.add_post("c1", "p1", "oh ••••", &member, None, None, 2).unwrap();
    store.set_censored("p1", Some(("oh sh#t", &["Family friendly".to_string()]))).unwrap();
    assert_eq!(store.post_by_id("p1").unwrap().unwrap().censored, Some(vec!["Family friendly".to_string()]));
    assert_eq!(store.censored_original("p1").unwrap().as_deref(), Some("oh sh#t"));
    store.set_censored("p1", Some(("oh sh!t", &["Again".to_string()]))).unwrap();
    assert_eq!(store.censored_original("p1").unwrap().as_deref(), Some("oh sh!t"));
    store.delete_post("p1", None, true).unwrap();
    assert_eq!(store.censored_original("p1").unwrap(), None);
    assert_eq!(store.post_by_id("p1").unwrap().unwrap().censored, None);
}

#[tokio::test]
async fn a_private_channel_is_not_there_for_whoever_may_not_see_it() {
    let server = start_server("").await;
    let (owner, moderator, member) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &moderator, &member]);
    let general = open_channel(&owner, "general").await;
    let staff = open_channel(&owner, "staff").await;
    for peer in [&owner, &moderator, &member] {
        peer.community("join", json!({})).await;
    }
    owner.community("set-member", json!({ "did": moderator.did(), "role": "moderator" })).await;
    owner.community("post", json!({ "channel": staff, "id": "s0", "content": "before it was private: the plan" })).await;

    // Made private, and the moderators let see it.
    owner.workflow("start", json!({ "template_id": "channel-permissions", "instance_id": "cp", "context": { "channel": staff } })).await;
    let made = advance(&owner, "cp", "private", json!({})).await;
    assert!(made["body"]["ui"].to_string().contains("Let everyone see it"), "{made}");
    advance(&owner, "cp", "edit", json!({ "role": "moderator" })).await;
    advance(&owner, "cp", "save", json!({ "allow-view_channel": true })).await;

    let listed = |body: &Value| body["channels"].as_array().unwrap().iter().map(|c| c["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(listed(&member.community("join", json!({})).await["body"]), std::slice::from_ref(&general));
    assert!(listed(&moderator.community("join", json!({})).await["body"]).contains(&staff));
    assert!(listed(&owner.community("join", json!({})).await["body"]).contains(&staff));

    // Nothing of it reaches the member: not as it is posted...
    owner.community("post", json!({ "channel": staff, "id": "s1", "content": "staff only plan" })).await;
    owner.community("post", json!({ "channel": general, "id": "g1", "content": "hello all plan" })).await;
    let mut got = Vec::new();
    while got.last().is_none_or(|id: &String| id != "g1") {
        got.push(member.next_message().await["id"].as_str().unwrap().to_string());
    }
    assert!(!got.contains(&"s1".to_string()), "{got:?}");
    while moderator.next_message().await["id"] != "s1" {}
    // ...nor asked for by channel, by id, in a search or a sync.
    for (kind, body) in [
        ("history-request", json!({ "channel": staff })),
        ("history-request", json!({ "channel": staff, "at": 1 })),
        ("post", json!({ "channel": staff, "content": "let me in" })),
        ("search-request", json!({ "query": "plan", "channel": staff })),
        ("bulk-delete", json!({ "channel": staff, "posts": ["s1"] })),
    ] {
        assert_eq!(member.community(kind, body.clone()).await["body"]["code"], "e.p.msg.unknown-channel", "{kind} {body}");
    }
    for (kind, body) in [
        ("https://wyvrn.app/message-reactions/1.0/reactions", json!({ "to": { "id": "s1" }, "emoji": ["👍"] })),
        ("https://wyvrn.app/community/1.0/create-thread", json!({ "to": { "id": "s1" }, "name": "Ideas" })),
        ("https://wyvrn.app/community/1.0/report", json!({ "post": "s1", "reason": "spam" })),
        ("https://wyvrn.app/community/1.0/original-request", json!({ "to": { "id": "s1" } })),
    ] {
        assert_eq!(member.ask(kind, body.clone()).await["body"]["code"], "e.p.msg.unknown-post", "{kind} {body}");
    }
    let found = member.community("search-request", json!({ "query": "plan" })).await;
    let ids: Vec<&str> = found["body"]["messages"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["g1"], "{found}");
    let synced = member.community("changes-request", json!({ "after_rev": 0 })).await;
    assert!(synced["body"]["messages"].as_array().unwrap().iter().all(|m| m["channel"] == general.as_str()), "{synced}");
    assert!(synced["body"]["rev"].as_i64().unwrap() > 0);
    // The moderator finds it all.
    assert_eq!(moderator.community("history-request", json!({ "channel": staff })).await["body"]["messages"].as_array().unwrap().len(), 2);

    // Who can see it, for its member list and who can be called on there: the
    // owner and the moderator, not the member; every one of them in `general`.
    let seeing = moderator.community("members-request", json!({ "channel": staff })).await;
    assert_eq!(seeing["body"]["channel"], staff.as_str(), "{seeing}");
    let dids: Vec<&str> = seeing["body"]["members"].as_array().unwrap().iter().filter_map(|m| m["did"].as_str()).collect();
    assert_eq!(dids.len(), 2, "{seeing}");
    assert!(dids.contains(&owner.did().as_str()) && dids.contains(&moderator.did().as_str()) && !dids.contains(&member.did().as_str()), "{seeing}");
    assert_eq!(moderator.community("members-request", json!({ "channel": general })).await["body"]["members"].as_array().unwrap().len(), 3);
    // Asked of a channel one can't see, it is as unknown as any other way.
    assert_eq!(member.community("members-request", json!({ "channel": staff })).await["body"]["code"], "e.p.msg.unknown-channel");
    assert_eq!(member.community("members-request", json!({})).await["body"]["members"].as_array().unwrap().len(), 3);

    // Let everyone see it again, and it is there for the member, all of it.
    advance(&owner, "cp", "done", json!({})).await;
    owner.workflow("start", json!({ "template_id": "channel-permissions", "instance_id": "cp2", "context": { "channel": staff } })).await;
    advance(&owner, "cp2", "public", json!({})).await;
    assert!(listed(&member.community("join", json!({})).await["body"]).contains(&staff));
    assert_eq!(member.community("history-request", json!({ "channel": staff })).await["body"]["messages"].as_array().unwrap().len(), 2);
}

/// A Discord server template, as Discord's API has one: made up, but shaped as a
/// real one is (placeholder ids, permission bits as strings).
fn discord_template(general_topic: &str, announcements: &str, with_old: bool) -> Value {
    let (view, send, react, embed, manage_messages, kick) = (1u64 << 10, 1u64 << 11, 1u64 << 6, 1u64 << 14, 1u64 << 13, 1u64 << 1);
    let mut channels = vec![
        json!({ "id": 1, "type": 4, "name": "Info", "position": 0, "parent_id": null, "permission_overwrites": [] }),
        json!({ "id": 2, "type": 0, "name": "📜rules", "position": 0, "parent_id": 1, "topic": "Read me", "nsfw": false, "rate_limit_per_user": 0,
                "permission_overwrites": [{ "id": 0, "type": 0, "allow": "0", "deny": send.to_string() }] }),
        json!({ "id": 3, "type": 5, "name": announcements, "position": 1, "parent_id": 1, "topic": "", "nsfw": false, "rate_limit_per_user": 0, "permission_overwrites": [] }),
        json!({ "id": 4, "type": 0, "name": "general", "position": 2, "parent_id": 1, "topic": general_topic, "nsfw": false, "rate_limit_per_user": 30, "permission_overwrites": [] }),
        json!({ "id": 5, "type": 4, "name": "Hideout", "position": 1, "parent_id": null, "permission_overwrites": [] }),
        json!({ "id": 6, "type": 0, "name": "staff-chat", "position": 3, "parent_id": 5, "topic": "x".repeat(1500), "nsfw": true, "rate_limit_per_user": 0,
                "permission_overwrites": [{ "id": 0, "type": 0, "allow": "0", "deny": view.to_string() }, { "id": 11, "type": 0, "allow": view.to_string(), "deny": "0" }] }),
        json!({ "id": 7, "type": 2, "name": "Private Bunker", "position": 0, "parent_id": 5, "user_limit": 5, "bitrate": 64000, "nsfw": false, "rate_limit_per_user": 0,
                "permission_overwrites": [{ "id": 0, "type": 0, "allow": "0", "deny": view.to_string() }, { "id": 11, "type": 0, "allow": view.to_string(), "deny": "0" }] }),
        json!({ "id": 8, "type": 13, "name": "Town Hall", "position": 1, "parent_id": null, "user_limit": 0, "bitrate": 64000, "nsfw": false, "rate_limit_per_user": 0, "permission_overwrites": [] }),
        json!({ "id": 9, "type": 15, "name": "help", "position": 4, "parent_id": null, "topic": "", "nsfw": false, "rate_limit_per_user": 0, "permission_overwrites": [],
                "available_tags": [{ "id": 1, "name": "Bug", "moderated": false, "emoji_id": null, "emoji_name": "🐛" }, { "id": 2, "name": "Idea", "moderated": false, "emoji_id": null, "emoji_name": null }] }),
        json!({ "id": 12, "type": 16, "name": "art", "position": 6, "parent_id": null, "topic": "", "nsfw": false, "rate_limit_per_user": 0, "permission_overwrites": [], "available_tags": [] }),
    ];
    if with_old {
        channels.push(json!({ "id": 10, "type": 0, "name": "old-stuff", "position": 5, "parent_id": null, "topic": "", "nsfw": false, "rate_limit_per_user": 0, "permission_overwrites": [] }));
    }
    json!({
        "code": "TESTCODE1234", "name": "Test Fort", "description": "",
        "serialized_source_guild": {
            "name": "Test Fort", "description": "Pillows, mostly", "verification_level": 2, "explicit_content_filter": 0, "default_message_notifications": 1, "afk_channel_id": null, "system_channel_id": 4,
            "roles": [
                { "id": 0, "name": "@everyone", "permissions": (view | send | react | embed).to_string(), "color": 0, "hoist": false, "mentionable": false },
                { "id": 11, "name": "Mods", "permissions": (manage_messages | kick).to_string(), "color": 3447003, "hoist": true, "mentionable": true },
                { "id": 12, "name": "Twitter", "permissions": "0", "color": 2308985, "hoist": false, "mentionable": false }
            ],
            "channels": channels
        }
    })
}

/// Discord's API, for templates: `/guilds/templates/TESTCODE1234` is `template`.
async fn fake_discord(template: Arc<std::sync::Mutex<Value>>) -> String {
    use axum::{extract::Path, response::IntoResponse, routing::get};
    // Peers here are on this machine: the agent POSTs to public addresses only, unless told (LIB-4).
    didcomm_agent::allow_private_hosts();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/guilds/templates/{code}",
        get(move |Path(code): Path<String>| {
            let template = template.clone();
            async move {
                if code == "TESTCODE1234" {
                    axum::Json(template.lock().unwrap().clone()).into_response()
                } else {
                    (axum::http::StatusCode::NOT_FOUND, "{}").into_response()
                }
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

#[tokio::test]
async fn an_owner_imports_a_discord_template_and_again_once_it_has_changed() {
    let template = Arc::new(std::sync::Mutex::new(discord_template("Say hi", "announcements", true)));
    let discord = fake_discord(template.clone()).await;
    let server = start_server(&format!("discord_api = \"{discord}\"\n[voice]\nrelay_url = \"https://voice.example/\"")).await;
    let (owner, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &member]);
    // Something already here of the same name is taken over, not made again.
    let general = open_channel(&owner, "general").await;
    for peer in [&owner, &member] {
        peer.community("join", json!({})).await;
    }
    // Only an owner imports.
    assert_eq!(member.workflow("start", json!({ "template_id": "discord-import", "instance_id": "m1" })).await["body"]["code"], "not_authorized");

    let started = owner.workflow("start", json!({ "template_id": "discord-import", "instance_id": "d1" })).await;
    assert_eq!(started["body"]["state"], "link", "{started}");
    let wrong = advance(&owner, "d1", "read", json!({ "link": "https://discord.new/NOTACODE99" })).await;
    assert!(wrong["body"]["ui"].to_string().contains("no template by that link"), "{wrong}");
    let read = advance(&owner, "d1", "read", json!({ "link": "https://discord.new/TESTCODE1234" })).await;
    assert_eq!(read["body"]["state"], "review", "{read}");
    let review = read["body"]["ui"].to_string();
    for said in ["Import “Test Fort”", "To be made: 2 roles, 2 categories, 8 channels", "which stays", "#general", "age-restricted", "Embed Links", "Verification level"] {
        assert!(review.contains(said), "{said} in {review}");
    }
    // Asked, the first time, of what was here already: the community's name, what
    // everyone may do, and #general's topic.
    assert_eq!(asked_about(&review), ["choose-community-guild", "choose-role-0", "choose-channel-4"]);
    // Asked about #general (its topic here is none, the template's “Say hi”): chosen for, or refused.
    assert_eq!(advance(&owner, "d1", "import", json!({})).await["body"]["code"], "guard_failed");
    let done = advance(&owner, "d1", "import", json!({ "choose-community-guild": "template", "choose-role-0": "template", "choose-channel-4": "template" })).await;
    assert_eq!(done["body"]["state"], "done", "{done}");
    assert!(done["body"]["ui"].to_string().contains("12 made, 3 changed"), "{done}");
    // Its media channel is a gallery here.
    assert!(server.state.community.store.channels().unwrap().iter().any(|c| c.name == "art" && c.gallery));
    // Its announcement channel is one here.
    assert_eq!(server.state.community.store.channels().unwrap().iter().filter(|c| c.announcement).count(), 1);

    // As the template has it: the member sees what everyone may, and not the Hideout's.
    let told = member.community("join", json!({})).await["body"].clone();
    assert_eq!(told["name"], "Test Fort");
    let names: Vec<&str> = told["channels"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect();
    // In Discord's order: those in no category first, text before voice; then by category.
    assert_eq!(names, ["help", "old-stuff", "art", "Town Hall", "📜rules", "announcements", "general"], "{told}");
    let channel = |body: &Value, name: &str| body["channels"].as_array().unwrap().iter().find(|c| c["name"] == name).unwrap().clone();
    assert_eq!(channel(&told, "general")["id"], general.as_str());
    assert_eq!(channel(&told, "general")["topic"], "Say hi");
    assert_eq!(channel(&told, "general")["slow_mode"], 30);
    assert_eq!(channel(&told, "📜rules")["read_only"], true);
    // A template never names its rules channel, so the one called "rules" is it.
    assert_eq!(told["rules_channel"], channel(&told, "📜rules")["id"], "{told}");
    assert_eq!(channel(&told, "Town Hall")["kind"], "voice");
    // A stage on Discord is a stage here.
    assert_eq!(channel(&told, "Town Hall")["voice"]["stage"], true);
    assert!(!review.contains("stage on Discord"));
    assert_eq!(channel(&told, "help")["tags"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect::<Vec<_>>(), ["Bug", "Idea"]);
    assert_eq!(told["categories"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect::<Vec<_>>(), ["Info"]);
    let roles: Vec<&str> = told["roles"].as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap()).collect();
    assert!(roles.contains(&"Mods") && roles.contains(&"Twitter"), "{roles:?}");
    let mods = told["roles"].as_array().unwrap().iter().find(|r| r["name"] == "Mods").unwrap()["id"].as_str().unwrap().to_string();
    // Given Mods, the Hideout is there for them, its voice channel as Discord limits it.
    owner.workflow("start", json!({ "template_id": "member-roles", "instance_id": "mr", "context": { "member": member.did() } })).await;
    advance(&owner, "mr", "save", json!({ format!("role-{mods}"): true })).await;
    let told = member.community("join", json!({})).await["body"].clone();
    assert_eq!(channel(&told, "staff-chat")["topic"].as_str().unwrap().chars().count(), 1024);
    assert_eq!((channel(&told, "Private Bunker")["voice"]["limit"].as_i64(), channel(&told, "Private Bunker")["voice"]["bitrate"].as_i64()), (Some(5), Some(64)));
    assert!(channel(&told, "staff-chat")["permissions"].as_array().unwrap().contains(&json!("view_channel")));

    // Changed here since: #general's topic. Changed in the template: #general's
    // topic too, #announcements called #news, #old-stuff gone.
    owner.community("update-channel", json!({ "channel": general, "topic": "Ours now" })).await;
    *template.lock().unwrap() = discord_template("Say hello", "news", false);
    owner.workflow("start", json!({ "template_id": "discord-import", "instance_id": "d2" })).await;
    let read = advance(&owner, "d2", "read", json!({ "link": "discord.new/TESTCODE1234" })).await;
    let review = read["body"]["ui"].to_string();
    for said in ["To be made: 0 roles, 0 categories, 0 channels", "#general", "What's here: topic “Ours now”", "The template's: topic “Say hello”", "Remove #old-stuff", "name to “news”"] {
        assert!(review.contains(said), "{said} in {review}");
    }
    let old = channel(&told, "old-stuff")["id"].as_str().unwrap().to_string();
    let done = advance(&owner, "d2", "import", json!({ "choose-channel-4": "here", format!("remove-channel-{old}"): true })).await;
    assert_eq!(done["body"]["state"], "done", "{done}");
    let told = member.community("join", json!({})).await["body"].clone();
    assert_eq!(channel(&told, "general")["topic"], "Ours now");
    assert!(told["channels"].as_array().unwrap().iter().any(|c| c["name"] == "news"));
    assert!(!told["channels"].as_array().unwrap().iter().any(|c| c["name"] == "old-stuff" || c["name"] == "announcements"));

    // The owner arranges the channels their own way: #art before #help.
    let here = owner.community("join", json!({})).await["body"].clone();
    let mut arranged: Vec<Value> = here["channels"].as_array().unwrap().iter().filter(|c| c["kind"] != "voice").map(|c| json!({ "id": c["id"], "category": c["category"] })).collect();
    let (art, help) = (arranged.iter().position(|c| c["id"] == channel(&here, "art")["id"]).unwrap(), arranged.iter().position(|c| c["id"] == channel(&here, "help")["id"]).unwrap());
    arranged.swap(art, help);
    let categories: Vec<Value> = here["categories"].as_array().unwrap().iter().map(|c| json!({ "id": c["id"], "name": c["name"] })).collect();
    owner.community("arrange", json!({ "categories": categories, "channels": arranged })).await;
    let names = |body: &Value| body["channels"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    let ours = names(&owner.community("join", json!({})).await["body"]);
    assert!(ours.iter().position(|n| n == "art") < ours.iter().position(|n| n == "help"), "{ours:?}");

    // Again, with nothing changed in the template: nothing to ask, what's here
    // kept, the owner's order too.
    owner.workflow("start", json!({ "template_id": "discord-import", "instance_id": "d3" })).await;
    let read = advance(&owner, "d3", "read", json!({ "link": "TESTCODE1234" })).await;
    assert!(!read["body"]["ui"].to_string().contains("which stays"), "{read}");
    assert!(read["body"]["ui"].to_string().contains("stays in the order it has here"), "{read}");
    assert_eq!(advance(&owner, "d3", "import", json!({})).await["body"]["state"], "done");
    assert_eq!(channel(&member.community("join", json!({})).await["body"], "general")["topic"], "Ours now");
    assert_eq!(names(&owner.community("join", json!({})).await["body"]), ours);
}

#[tokio::test]
async fn an_import_past_the_channel_limit_says_what_it_left_out_and_brings_it_next_time() {
    let template = Arc::new(std::sync::Mutex::new(discord_template("Say hi", "announcements", true)));
    let discord = fake_discord(template.clone()).await;
    let server = start_server(&format!("discord_api = \"{discord}\"\nmax_channels = 4")).await;
    let owner = Peer::start(&server).await;
    server.admit(&[&owner]);
    owner.community("join", json!({})).await;

    owner.workflow("start", json!({ "template_id": "discord-import", "instance_id": "l1" })).await;
    let read = advance(&owner, "l1", "read", json!({ "link": "TESTCODE1234" })).await;
    let review = read["body"]["ui"].to_string();
    assert!(review.contains("may have 4 channels and has 0, so only 4 of the template's 7 new channels can be made"), "{review}");
    let done = advance(&owner, "l1", "import", json!({ "choose-community-guild": "template", "choose-role-0": "template" })).await;
    assert_eq!(done["body"]["state"], "done", "{done}");
    let said = done["body"]["ui"].to_string();
    assert!(said.contains("3 channels weren't made: this Storm may have only 4 channels"), "{said}");
    assert_eq!(owner.community("join", json!({})).await["body"]["channels"].as_array().unwrap().len(), 4);

    // Those left out are still to be made, next time.
    owner.workflow("start", json!({ "template_id": "discord-import", "instance_id": "l2" })).await;
    let review = advance(&owner, "l2", "read", json!({ "link": "TESTCODE1234" })).await["body"]["ui"].to_string();
    assert!(review.contains("To be made: 0 roles, 0 categories, 3 channels"), "{review}");
    assert!(review.contains("has 4, so only 0 of the template's 3 new channels"), "{review}");
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // held on purpose: another import going on
async fn importing_again_exactly_puts_back_what_differs_and_clears_out_copies_and_what_isnt_in_the_template() {
    let template = Arc::new(std::sync::Mutex::new(discord_template("Say hi", "announcements", false)));
    let discord = fake_discord(template.clone()).await;
    let server = start_server(&format!("discord_api = \"{discord}\"\n[voice]\nrelay_url = \"https://voice.example/\"")).await;
    let owner = Peer::start(&server).await;
    server.admit(&[&owner]);
    owner.community("join", json!({})).await;
    owner.workflow("start", json!({ "template_id": "discord-import", "instance_id": "e1" })).await;
    advance(&owner, "e1", "read", json!({ "link": "TESTCODE1234" })).await;
    advance(&owner, "e1", "import", json!({ "choose-community-guild": "template", "choose-role-0": "template" })).await;
    let store = &server.state.community.store;
    let shape = || {
        let mut channels: Vec<(String, Option<String>, String)> = store.channels().unwrap().into_iter().map(|c| (c.name, c.category, c.topic)).collect();
        channels.sort();
        (channels, store.categories().unwrap().len(), store.roles().unwrap().len())
    };
    let first = shape();

    // A mess, as two imports at once left one: a copy of #announcements, recorded
    // as imported from the same channel; #general out of its category and its
    // topic changed here; and a channel, category and role made here.
    let original = store.imported("channel").unwrap().into_iter().find(|r| r.source["name"] == "announcements").unwrap();
    let copy = open_channel(&owner, "announcements-2").await;
    store.set_imported("channel", &copy, &original.source_id, &original.source, &original.applied).unwrap();
    let general = store.channels().unwrap().into_iter().find(|c| c.name == "general").unwrap();
    store.set_channel_category(&general.id, None).unwrap();
    owner.community("update-channel", json!({ "channel": general.id, "topic": "Ours now" })).await;
    let made_here = open_channel(&owner, "made-here").await;
    store.save_category(&wyvrn_community::store::Category { id: "mine".into(), name: "Mine".into(), position: 9 }).unwrap();
    store.save_role(&wyvrn_community::store::RoleDef { id: "ours".into(), name: "Ours".into(), color: None, icon: None, position: 99, permissions: vec![], mentionable: false, hoist: false, self_assignable: false }).unwrap();
    assert_ne!(shape(), first);

    owner.workflow("start", json!({ "template_id": "discord-import", "instance_id": "e2" })).await;
    let review = advance(&owner, "e2", "read", json!({ "link": "TESTCODE1234" })).await["body"]["ui"].to_string();
    assert!(review.contains("Make it match exactly..."), "{review}");
    let exact = advance(&owner, "e2", "exact", json!({})).await;
    assert_eq!(exact["body"]["state"], "exact", "{exact}");
    let page = exact["body"]["ui"].to_string();
    for said in ["Make it match “Test Fort”", "Remove #announcements-2", "Remove #made-here", "Remove The category Mine", "Remove The role Ours", "topic to “Say hi”"] {
        assert!(page.contains(said), "{said} in {page}");
    }
    // Nothing asked: everything is the template's.
    assert!(asked_about(&page).is_empty(), "{page}");
    assert!(!page.contains("Remove #announcements\""), "the one still called so stays: {page}");
    // Ticked to begin with; the app sends them as they are.
    let ticks: serde_json::Map<String, Value> = page.split("\"form-id\":\"").skip(1).map(|rest| rest.split('"').next().unwrap().to_string()).filter(|id| id.starts_with("remove-")).map(|id| (id, json!(true))).collect();
    // Wyvrn's own roles aren't in the template, so they go too: Admin, which the
    // owner holds, says so (the owner keeps everything regardless).
    assert!(page.contains("Remove The role Admin (1 member has it)\",\"value\":true"), "{page}");
    assert!(page.contains("Remove The role Moderator\",\"value\":true"), "{page}");
    assert_eq!(ticks.len(), 6, "{ticks:?}");
    assert!(ticks.contains_key(&format!("remove-channel-{copy}")) && ticks.contains_key(&format!("remove-channel-{made_here}")));

    // While another import is going on, refused.
    {
        let _held = server.state.community.importing.lock().unwrap();
        assert_eq!(advance(&owner, "e2", "import", Value::Object(ticks.clone())).await["body"]["code"], "guard_failed");
    }
    let done = advance(&owner, "e2", "import", Value::Object(ticks)).await;
    assert_eq!(done["body"]["state"], "done", "{done}");
    assert!(done["body"]["ui"].to_string().contains("6 removed"), "{done}");
    // As first imported, but for Wyvrn's own two roles, removed; and the owner
    // may still do everything.
    let (channels, categories, roles) = first.clone();
    assert_eq!(shape(), (channels, categories, roles - 2));
    assert!(owner.community("join", json!({})).await["body"]["permissions"].as_array().unwrap().contains(&json!("administrator")));

    // And again, exactly, with nothing changed: nothing to do.
    owner.workflow("start", json!({ "template_id": "discord-import", "instance_id": "e3" })).await;
    advance(&owner, "e3", "read", json!({ "link": "TESTCODE1234" })).await;
    let page = advance(&owner, "e3", "exact", json!({})).await["body"]["ui"].to_string();
    assert!(!page.contains("Changed to the template's"), "{page}");
    assert!(!page.contains("Remove "), "{page}");
}

/// The things a review asks which stays of, by form id.
fn asked_about(text: &str) -> Vec<String> {
    text.split("\"form-id\":\"").skip(1).map(|rest| rest.split('"').next().unwrap().to_string()).filter(|id| id.starts_with("choose-")).collect()
}

#[test]
fn what_came_from_a_discord_template_is_kept_in_mysql_too() {
    let Some(url) = std::env::var("WYVRN_TEST_DATABASE_URL").ok().filter(|url| !url.is_empty()) else { return };
    let server = url.trim_end_matches('/');
    let database = format!("wyvrn_test_imported_{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
    {
        let mut admin = mysql::Conn::new(mysql::Opts::from_url(server).unwrap()).unwrap();
        mysql::prelude::Queryable::query_drop(&mut admin, format!("CREATE DATABASE {database}")).unwrap();
    }
    let store = Store::open(&wyvrn_service::db::Location::MySql(format!("{server}/{database}"))).unwrap();
    let source = json!({ "id": 4, "name": "general", "topic": "x".repeat(5000) });
    store.set_imported("channel", "c1", "4", &source, &json!({ "name": "general" })).unwrap();
    store.set_imported("channel", "c1", "4", &source, &json!({ "name": "general", "topic": "again" })).unwrap();
    store.set_imported("role", "c1", "4", &json!({}), &json!({})).unwrap();
    let held = store.imported("channel").unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].applied["topic"], "again");
    assert_eq!(held[0].source["topic"].as_str().unwrap().len(), 5000);
    store.forget_imported("channel", "c1").unwrap();
    assert!(store.imported("channel").unwrap().is_empty());
    assert_eq!(store.imported("role").unwrap().len(), 1);
    // Searching only some channels.
    store.add_channel("c2", "staff", "", "did:example:admin", 1).unwrap();
    store.admit("did:example:member", wyvrn_community::store::Role::Member, 1).unwrap();
    let member = store.member("did:example:member").unwrap().unwrap();
    store.add_post("c2", "p1", "the plan", &member, None, None, 2).unwrap();
    assert_eq!(store.search(&["plan".into()], None, None, Some(&["c3".to_string()]), None, 10).unwrap().len(), 0);
    assert_eq!(store.search(&["plan".into()], None, None, Some(&["c2".to_string(), "c3".to_string()]), None, 10).unwrap().len(), 1);
    // Webhooks.
    let hook = wyvrn_community::store::Webhook { id: "h1".into(), channel: "c2".into(), name: "CI".into(), avatar: None, token: "t".repeat(64), created_by: "did:example:admin".into(), created_at: 5 };
    store.save_webhook(&hook).unwrap();
    store.save_webhook(&wyvrn_community::store::Webhook { name: "CI bot".into(), ..hook.clone() }).unwrap();
    assert_eq!(store.webhook("h1").unwrap().unwrap().name, "CI bot");
    assert_eq!(store.webhooks().unwrap().len(), 1);
    store.delete_webhook("h1").unwrap();
    assert!(store.webhook("h1").unwrap().is_none());
}

#[tokio::test]
async fn a_moderator_moves_someone_to_another_voice_channel_full_or_not() {
    let server = voice_server().await;
    let (admin, member, other) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member, &other]);
    let lounge = voice_channel(&admin, "lounge", json!({})).await;
    let small = voice_channel(&admin, "small", json!({ "limit": 1 })).await;
    voice(&other, "join", json!({ "channel": small, "device": "o" })).await;
    let joined = voice(&member, "join", json!({ "channel": lounge, "device": "m" })).await;
    let id = joined["body"]["participant"].as_str().unwrap().to_string();
    let mut live = Live::open(&admin, &server).await;
    live.send(&admin, "watch-presence", json!({})).await;
    live.next_of(&admin, "presence").await;

    // Only a moderator moves, and only to another open voice channel.
    assert_eq!(tell(&member, "moderate", json!({ "channel": lounge, "participant": id, "move_to": small })).await.unwrap()["body"]["code"], "e.p.trust.not-authorized");
    assert_eq!(tell(&admin, "moderate", json!({ "channel": lounge, "participant": id, "move_to": "nowhere" })).await.unwrap()["body"]["code"], "e.p.msg.unknown-channel");
    assert!(tell(&admin, "moderate", json!({ "channel": lounge, "participant": id, "move_to": small })).await.is_none());
    // Everyone watching is told where they are going: their app goes.
    let told = loop {
        let presence = live.next_of(&admin, "presence").await;
        if let Some(entry) = presence["body"]["channels"].as_array().unwrap().iter().find(|c| c["channel"] == lounge.as_str()) {
            break entry["participants"].clone();
        }
    };
    assert_eq!(told[0]["moving_to"], small.as_str(), "{told}");
    // Full as it is, they get in, and are out of the lounge.
    let moved = voice(&member, "join", json!({ "channel": small, "device": "m" })).await;
    assert_eq!(kind(&moved), "joined", "{moved}");
    let rooms = &server.state.rooms;
    // Someone else not moved still finds it full.
    let third = Peer::start(&server).await;
    server.admit(&[&admin, &third]);
    assert_eq!(voice(&third, "join", json!({ "channel": small })).await["body"]["code"], "e.p.req.room-full");

    // Moved, and not gone there in time: taken out where they were.
    let back = voice(&member, "join", json!({ "channel": lounge, "device": "m" })).await;
    let id = back["body"]["participant"].as_str().unwrap().to_string();
    tell(&admin, "moderate", json!({ "channel": lounge, "participant": id, "move_to": small })).await;
    rooms.sweep(&server.state.community, wyvrn_service::now() + wyvrn_community::voice::MOVE_GRACE + 5);
    assert_eq!(tell(&admin, "moderate", json!({ "channel": lounge, "participant": id, "mute": true })).await.unwrap()["body"]["code"], "e.p.msg.not-in-room");
}

#[tokio::test]
async fn roles_are_dragged_into_order_where_the_app_draws_a_sortable_list() {
    let server = start_server("").await;
    let (owner, moderator) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &moderator]);
    for peer in [&owner, &moderator] {
        peer.community("join", json!({})).await;
    }
    let names = |body: &Value| body["roles"].as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    let id_of = |body: &Value, name: &str| body["roles"].as_array().unwrap().iter().find(|r| r["name"] == name).unwrap()["id"].as_str().unwrap().to_string();

    // An app that says nothing of sortable lists gets the arrows.
    let plain = owner.workflow("start", json!({ "template_id": "roles", "instance_id": "r0" })).await;
    assert!(!plain["body"]["ui"].to_string().contains("sortable-list"), "{plain}");
    assert!(plain["body"]["ui"].to_string().contains("\"↑\""));
    advance(&owner, "r0", "create", json!({ "name": "Artist" })).await;
    advance(&owner, "r0", "back", json!({})).await;
    advance(&owner, "r0", "done", json!({})).await;

    // One that says it can draw them gets one, highest first, and sends the order back.
    let sorting = owner.workflow("start", json!({ "template_id": "roles", "instance_id": "r1", "capabilities": ["ui:sortable-list"] })).await;
    let ui = sorting["body"]["ui"].to_string();
    assert!(ui.contains("\"sortable-list\"") && !ui.contains("\"↑\""), "{ui}");
    let told = owner.community("join", json!({})).await["body"].clone();
    assert_eq!(names(&told), ["Admin", "Moderator", "Artist", "everyone"]);
    let (artist, admin, moderator_role) = (id_of(&told, "Artist"), id_of(&told, "Admin"), id_of(&told, "Moderator"));
    let saved = advance(&owner, "r1", "reorder", json!({ "order": [artist, admin, moderator_role] })).await;
    assert!(saved["body"]["ui"].to_string().contains("Saved the order."), "{saved}");
    assert_eq!(names(&owner.community("join", json!({})).await["body"]), ["Artist", "Admin", "Moderator", "everyone"]);
    advance(&owner, "r1", "reorder", json!({ "order": [admin, moderator_role, artist] })).await;
    assert_eq!(names(&owner.community("join", json!({})).await["body"]), ["Admin", "Moderator", "Artist", "everyone"]);
    assert_eq!(advance(&owner, "r1", "reorder", json!({ "order": [admin, artist] })).await["body"]["code"], "guard_failed");

    // Someone who manages roles moves only those below their own; theirs and above stay.
    owner.workflow("start", json!({ "template_id": "member-roles", "instance_id": "m1", "context": { "member": moderator.did() } })).await;
    advance(&owner, "m1", "save", json!({ format!("role-{moderator_role}"): true })).await;
    advance(&owner, "r1", "edit", json!({ "role": moderator_role })).await;
    advance(&owner, "r1", "save", json!({ "name": "Moderator", "perm-manage_roles": true, "perm-kick_members": true, "perm-manage_messages": true })).await;
    let theirs = moderator.workflow("start", json!({ "template_id": "roles", "instance_id": "r2", "capabilities": ["ui:sortable-list"] })).await;
    assert!(theirs["body"]["ui"].to_string().contains("\"locked\":true"), "{theirs}");
    assert_eq!(advance(&moderator, "r2", "reorder", json!({ "order": [moderator_role, admin, artist] })).await["body"]["code"], "not_authorized");
}

#[tokio::test]
async fn a_webhook_is_held_to_the_room_its_community_has_and_to_a_members_file_quota() {
    let server = start_server_with("max_store_bytes = 1000000", true).await;
    let owner = Peer::start(&server).await;
    server.admit(&[&owner]);
    let general = open_channel(&owner, "general").await;
    owner.community("join", json!({})).await;
    let url = make_webhook(&owner, "w1", "CI", &general).await;
    let http = reqwest::Client::new();
    assert!(http.post(&url).json(&json!({ "content": "fine" })).send().await.unwrap().status().is_success());
    // Its room used up: nothing more, text or files (WYV-20).
    server.state.community.used_bytes.store(2_000_000, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(http.post(&url).json(&json!({ "content": "more" })).send().await.unwrap().status(), 403);
    let form = reqwest::multipart::Form::new()
        .text("payload_json", json!({ "content": "x" }).to_string())
        .part("files[0]", reqwest::multipart::Part::bytes(vec![0u8; 10]).file_name("a.png").mime_str("image/png").unwrap());
    assert!(!http.post(&url).multipart(form).send().await.unwrap().status().is_success());
}

/// A webhook's URL, made through the `webhooks` workflow by `owner` for `channel`.
async fn make_webhook(owner: &Peer, instance: &str, name: &str, channel: &str) -> String {
    owner.workflow("start", json!({ "template_id": "webhooks", "instance_id": instance })).await;
    let made = advance(owner, instance, "create", json!({ "name": name, "channel": channel })).await;
    let ui = made["body"]["ui"].to_string();
    assert!(ui.contains(&format!("Made {name}.")), "{ui}");
    let start = ui.find("/api/webhooks/").expect("its URL");
    let tail = &ui[start..];
    let url_end = tail.find('"').unwrap();
    // (The URL as given, with the server's address before it.)
    let before = &ui[..start];
    let from = before.rfind("http").unwrap();
    format!("{}{}", &ui[from..start], &tail[..url_end])
}

#[tokio::test]
async fn a_webhook_takes_slacks_messages_and_githubs_events_as_discords_do() {
    let server = start_server_with("", true).await;
    let (owner, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &member]);
    let general = open_channel(&owner, "general").await;
    for peer in [&owner, &member] {
        peer.community("join", json!({})).await;
    }
    let url = make_webhook(&owner, "w1", "Feeds", &general).await;
    let http = reqwest::Client::new();

    // Slack's JSON: its mrkdwn as Markdown, an attachment as an embed, answered "ok".
    let slack = json!({ "text": "Deploy <https://ci.example/9|#9> *done*", "username": "Deployer", "attachments": [{ "color": "good", "title": "production", "text": "3 services" }] });
    let answer = http.post(format!("{url}/slack")).json(&slack).send().await.unwrap();
    assert_eq!(answer.status(), 200);
    assert_eq!(answer.text().await.unwrap(), "ok");
    let got = member.next_message().await;
    assert_eq!(got["content"], "Deploy [#9](https://ci.example/9) **done**", "{got}");
    assert_eq!(got["webhook"]["name"], "Deployer", "{got}");
    assert_eq!(got["embeds"][0]["title"], "production");
    // And as a form with a `payload`, as older Slack clients send it.
    let form = http.post(format!("{url}/slack")).form(&[("payload", json!({ "text": "From a form" }).to_string())]).send().await.unwrap();
    assert_eq!(form.status(), 200);
    assert_eq!(member.next_message().await["content"], "From a form");

    // GitHub's ping posts nothing; an issue opened is an embed, as from GitHub.
    let ping = http.post(format!("{url}/github")).header("x-github-event", "ping").json(&json!({ "zen": "Speak like a human." })).send().await.unwrap();
    assert_eq!(ping.status(), 204);
    let issue = json!({ "action": "opened", "repository": { "full_name": "wyvrn/chat" }, "sender": { "login": "ada" }, "issue": { "number": 7, "title": "Stages", "body": "Like Discord's.", "html_url": "https://github.com/wyvrn/chat/issues/7" } });
    let opened = http.post(format!("{url}/github")).header("x-github-event", "issues").json(&issue).send().await.unwrap();
    assert_eq!(opened.status(), 204);
    let got = member.next_message().await;
    assert_eq!(got["webhook"]["name"], "GitHub", "{got}");
    assert_eq!(got["embeds"][0]["title"], "[wyvrn/chat] Issue opened: #7 Stages");
    assert_eq!(got["embeds"][0]["url"], "https://github.com/wyvrn/chat/issues/7");

    // A wrong token is refused before anything is read.
    let wrong = url.rsplit_once('/').unwrap().0.to_string() + "/nottheone";
    assert_eq!(http.post(format!("{wrong}/slack")).json(&slack).send().await.unwrap().status(), 401);
    assert_eq!(http.post(format!("{wrong}/github")).header("x-github-event", "issues").json(&issue).send().await.unwrap().status(), 401);
}

#[tokio::test]
async fn events_go_out_signed_to_a_receiver_an_admin_names_naming_members_by_member_id() {
    // A receiver beside the server: what it is sent, with the headers that matter.
    let (heard, mut hearing) = tokio::sync::mpsc::unbounded_channel::<(String, String, String)>();
    let receiver = axum::Router::new().route(
        "/events",
        axum::routing::post(move |headers: axum::http::HeaderMap, body: String| {
            let heard = heard.clone();
            async move {
                let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
                let _ = heard.send((header("wyvrn-event"), header("wyvrn-signature"), body));
                axum::http::StatusCode::NO_CONTENT
            }
        }),
    );
    // Peers here are on this machine: the agent POSTs to public addresses only, unless told (LIB-4).
    didcomm_agent::allow_private_hosts();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = format!("http://{}/events", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, receiver).await.unwrap() });
    let mut next = async move || tokio::time::timeout(Duration::from_secs(10), hearing.recv()).await.expect("an event within ten seconds").unwrap();

    let server = start_server_with("outgoing_private = true", false).await;
    tokio::spawn(wyvrn_community::outgoing::run_outgoing(server.state.clone()));
    let (owner, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &member]);
    let general = open_channel(&owner, "general").await;
    owner.community("join", json!({})).await;

    owner.workflow("start", json!({ "template_id": "webhooks", "instance_id": "w1" })).await;
    let refused = advance(&owner, "w1", "create_out", json!({ "url": "ftp://x", "event-post.created": true, "channel": "" })).await;
    assert_eq!(refused["body"]["code"], "guard_failed", "{refused}");
    let made = advance(&owner, "w1", "create_out", json!({ "url": at, "event-post.created": true, "event-member.joined": true, "channel": "" })).await;
    let ui = made["body"]["ui"].to_string();
    let secret = ui.split("shown this once: ").nth(1).and_then(|rest| rest.split('"').next()).expect("the secret, shown once").to_string();

    // Someone joins: by member id, never their DID.
    member.community("join", json!({})).await;
    let (event, signature, body) = next().await;
    assert_eq!(event, "member.joined");
    assert!(!body.contains(&member.did()), "{body}");
    let said: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(said["type"], "member.joined");
    assert_eq!(said["data"]["member"]["member"], server.id(&member));
    assert_eq!(said["community"], server.did);
    // Signed: HMAC-SHA256 of "<t>.<body>" with the secret.
    let t: i64 = signature.split(',').next().unwrap().trim_start_matches("t=").parse().unwrap();
    assert_eq!(signature, wyvrn_community::outgoing::signature(&secret, t, &body));

    // A post, as it is made.
    owner.community("post", json!({ "channel": general, "content": "Release tonight" })).await;
    let (event, _, body) = next().await;
    assert_eq!(event, "post.created");
    let said: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(said["data"]["post"]["content"], "Release tonight");
    assert_eq!(said["data"]["channel"]["name"], "general");
    assert_eq!(said["data"]["post"]["author"]["member"], server.id(&owner));

    // A test event, when asked for.
    advance(&owner, "w1", "ping_out", json!({})).await;
    assert_eq!(next().await.0, "ping");
}

#[tokio::test]
async fn a_webhook_calls_on_members_and_roles_as_allowed_mentions_says_and_automod_checks_it() {
    let server = start_server_with("", true).await;
    let (owner, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &member]);
    let general = open_channel(&owner, "general").await;
    for peer in [&owner, &member] {
        peer.community("join", json!({})).await;
    }
    member.agent.send(&member.server, &json!({ "type": "https://didcomm.org/user-profile/1.0/profile", "body": { "profile": { "displayName": "Bob" } } })).await.unwrap();
    let url = make_webhook(&owner, "w1", "Alerts", &general).await;
    let http = reqwest::Client::new();
    let bob = server.id(&member);

    // Said as Discord says it, by this community's member ids: shown by name, and calling on him.
    assert_eq!(http.post(&url).json(&json!({ "content": format!("<@{bob}> the build broke") })).send().await.unwrap().status(), 204);
    let got = member.next_message().await;
    assert_eq!(got["content"], "@Bob the build broke", "{got}");
    assert_eq!(got["mentions"], json!([{ "who": bob, "name": "Bob" }]));
    // Not let through by allowed_mentions: shown, calling on nobody.
    let quiet = json!({ "content": format!("<@{bob}> and @everyone, FYI"), "allowed_mentions": { "parse": [] } });
    assert_eq!(http.post(&url).json(&quiet).send().await.unwrap().status(), 204);
    let got = member.next_message().await;
    assert_eq!(got["content"], "@Bob and @everyone, FYI");
    assert!(got.get("mentions").is_none_or(|m| m.as_array().is_some_and(|m| m.is_empty())), "{got}");
    // Only whom it names.
    let named = json!({ "content": format!("<@{bob}> @everyone"), "allowed_mentions": { "parse": [], "users": [bob] } });
    assert_eq!(http.post(&url).json(&named).send().await.unwrap().status(), 204);
    assert_eq!(member.next_message().await["mentions"], json!([{ "who": bob, "name": "Bob" }]));

    // AutoMod: a webhook is no owner, and a word it refuses is refused as Discord says.
    owner.workflow("start", json!({ "template_id": "automod", "instance_id": "a1" })).await;
    advance(&owner, "a1", "create", json!({ "name": "No scams" })).await;
    advance(&owner, "a1", "save", json!({ "name": "No scams", "enabled": true, "words": "scam*", "block": true })).await;
    advance(&owner, "a1", "done", json!({})).await;
    tokio::time::sleep(Duration::from_millis(2100)).await;
    let refused = http.post(&url).json(&json!({ "content": "free scam coins" })).send().await.unwrap();
    assert_eq!(refused.status(), 400);
    assert_eq!(refused.json::<Value>().await.unwrap()["code"], 200000);
}

#[tokio::test]
async fn a_webhook_calls_on_everyone_and_posts_only_as_its_maker_may_in_its_channel_now() {
    let server = start_server_with("", true).await;
    let (owner, maker, member) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &maker, &member]);
    let general = open_channel(&owner, "general").await;
    for peer in [&owner, &maker, &member] {
        peer.community("join", json!({})).await;
    }
    let store = &server.state.community.store;
    let hooks = wyvrn_community::store::RoleDef { id: "hooks".into(), name: "Hooks".into(), color: None, icon: None, position: 5, permissions: vec!["manage_webhooks".into(), "mention_everyone".into()], mentionable: false, hoist: false, self_assignable: false };
    store.save_role(&hooks).unwrap();
    store.give_role(&maker.did(), "hooks").unwrap();
    let url = make_webhook(&maker, "w1", "Alerts", &general).await;
    let http = reqwest::Client::new();
    let calls_everyone = |got: &Value| got["mentions"].as_array().is_some_and(|m| m.iter().any(|m| m["who"] == "everyone"));
    assert_eq!(http.post(&url).json(&json!({ "content": "@everyone up" })).send().await.unwrap().status(), 204);
    let got = member.next_message().await;
    assert!(calls_everyone(&got), "{got}");
    // (STORM-12) Mention everyone denied its maker in this channel: shown, calling on nobody.
    store.set_override(&general, "hooks", &[], &["mention_everyone".to_string()]).unwrap();
    assert_eq!(http.post(&url).json(&json!({ "content": "@everyone again" })).send().await.unwrap().status(), 204);
    let got = member.next_message().await;
    assert_eq!(got["content"], "@everyone again");
    assert!(!calls_everyone(&got), "{got}");
    // Manage webhooks there taken from them: paused, as one whose maker left is.
    store.set_override(&general, "hooks", &[], &["mention_everyone".to_string(), "manage_webhooks".to_string()]).unwrap();
    assert_eq!(http.post(&url).json(&json!({ "content": "still here?" })).send().await.unwrap().status(), 403);
    store.set_override(&general, "hooks", &[], &[]).unwrap();
    // (Five posts in two seconds a webhook.)
    tokio::time::sleep(Duration::from_millis(2100)).await;
    assert_eq!(http.post(&url).json(&json!({ "content": "back" })).send().await.unwrap().status(), 204);
    // And the channel hidden from them: the same.
    store.set_override(&general, wyvrn_community::roles::EVERYONE_ROLE, &[], &["view_channel".to_string()]).unwrap();
    assert_eq!(http.post(&url).json(&json!({ "content": "hidden" })).send().await.unwrap().status(), 403);
}

#[tokio::test]
async fn a_webhook_posts_as_discords_do_and_changes_and_takes_back_its_own_posts() {
    let server = start_server_with("", true).await;
    let (owner, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &member]);
    let general = open_channel(&owner, "general").await;
    for peer in [&owner, &member] {
        peer.community("join", json!({})).await;
    }
    // Only whoever manages webhooks makes them.
    assert_eq!(member.workflow("start", json!({ "template_id": "webhooks", "instance_id": "w0" })).await["body"]["code"], "not_authorized");
    let url = make_webhook(&owner, "w1", "CI", &general).await;
    let http = reqwest::Client::new();

    // JSON, as a CI posts it: content, a name of its own, and an embed.
    let sent = http
        .post(&url)
        .json(&json!({ "content": "Build finished", "username": "Build bot", "embeds": [{ "title": "Build #42", "color": 3066993, "fields": [{ "name": "Tests", "value": "1203 passed", "inline": true }] }] }))
        .send()
        .await
        .unwrap();
    assert_eq!(sent.status(), 204);
    let got = member.next_message().await;
    assert_eq!(got["content"], "Build finished");
    assert_eq!(got["webhook"]["name"], "Build bot");
    assert_eq!(got["author"]["name"], "Build bot");
    assert_eq!(got["embeds"][0]["fields"][0]["value"], "1203 passed");

    // Waited for, it is answered as Discord's message; changed and taken back by id.
    let waited: Value = http.post(format!("{url}?wait=true")).json(&json!({ "content": "Deploying…" })).send().await.unwrap().json().await.unwrap();
    let id = waited["id"].as_str().unwrap().to_string();
    assert_eq!((waited["content"].as_str(), waited["channel_id"].as_str(), waited["author"]["bot"].as_bool()), (Some("Deploying…"), Some(general.as_str()), Some(true)));
    member.next_message().await;
    let patched: Value = http.patch(format!("{url}/messages/{id}")).json(&json!({ "content": "Deployed" })).send().await.unwrap().json().await.unwrap();
    assert_eq!(patched["content"], "Deployed");
    assert!(patched["edited_timestamp"].is_string(), "{patched}");
    let changed = member.next_of(&format!("{C}changed")).await;
    assert_eq!(changed["body"]["content"], "Deployed");
    assert_eq!(http.get(format!("{url}/messages/{id}")).send().await.unwrap().status(), 200);
    assert_eq!(http.delete(format!("{url}/messages/{id}")).send().await.unwrap().status(), 204);
    assert_eq!(http.get(format!("{url}/messages/{id}")).send().await.unwrap().status(), 404);
    // A member's post is no webhook's to change.
    owner.community("post", json!({ "channel": general, "id": "mine", "content": "hi" })).await;
    assert_eq!(http.patch(format!("{url}/messages/mine")).json(&json!({ "content": "x" })).send().await.unwrap().status(), 404);

    // Refused as Discord refuses: an empty message, a wrong token, no such webhook.
    let empty = http.post(&url).json(&json!({ "content": "  " })).send().await.unwrap();
    assert_eq!(empty.status(), 400);
    assert_eq!(empty.json::<Value>().await.unwrap()["code"], 50006);
    let wrong = url.rsplit_once('/').unwrap().0.to_string() + "/nottheone";
    assert_eq!(http.post(&wrong).json(&json!({ "content": "x" })).send().await.unwrap().status(), 401);
    assert_eq!(http.post(url.replace("/api/webhooks/", "/api/webhooks/x")).json(&json!({ "content": "x" })).send().await.unwrap().status(), 404);

    // Files, as a form: kept here, posted as attachments, an embed's image naming one.
    let form = reqwest::multipart::Form::new()
        .text("payload_json", json!({ "content": "Chart", "embeds": [{ "image": { "url": "attachment://chart.png" } }], "attachments": [{ "id": 0, "description": "This week" }] }).to_string())
        .part("files[0]", reqwest::multipart::Part::bytes(b"PNGDATA".to_vec()).file_name("chart.png").mime_str("image/png").unwrap())
        .part("files[1]", reqwest::multipart::Part::bytes(b"the whole log".to_vec()).file_name("build.log").mime_str("text/plain").unwrap());
    // (Spaced past the rate limit: five a webhook in two seconds.)
    tokio::time::sleep(Duration::from_millis(2100)).await;
    let posted: Value = http.post(format!("{url}?wait=true")).multipart(form).send().await.unwrap().json().await.unwrap();
    let link = posted["attachments"][0]["url"].as_str().unwrap().to_string();
    assert_eq!(posted["embeds"][0]["image"]["url"], link.as_str());
    let fetched = http.get(&link).send().await.unwrap().bytes().await.unwrap();
    assert_eq!(&fetched[..], b"PNGDATA");
    let got = loop {
        let got = member.next_message().await;
        if got["content"] == "Chart" {
            break got;
        }
    };
    assert_eq!(got["attachments"][0]["description"], "This week");
    assert_eq!(got["media"][0]["attachment"], got["attachments"][0]["id"]);
    // (The embed shows the chart by its address, so it is kept as it is.)
    assert!(got["media"][0].get("ciphering").is_none(), "{got}");
    // A file no embed shows is sealed as a member's app seals one: the host keeps
    // ciphertext, and the key is in the post.
    assert_eq!(got["media"][1]["attachment"], got["attachments"][1]["id"]);
    let ciphering = got["media"][1]["ciphering"].clone();
    assert_eq!(ciphering["algorithm"], "aes-256-gcm", "{got}");
    let sealed = http.get(posted["attachments"][1]["url"].as_str().unwrap()).send().await.unwrap().bytes().await.unwrap();
    assert_ne!(&sealed[..], b"the whole log");
    assert_eq!(wyvrn_community::files::open_sealed(&sealed, &ciphering).as_deref(), Some(b"the whole log".as_slice()));
    // Changed, keeping both: each keeps its media item, the seal's key with it.
    let edited: Value = http.patch(format!("{url}/messages/{}", posted["id"].as_str().unwrap())).json(&json!({ "content": "Chart, again" })).send().await.unwrap().json().await.unwrap();
    assert_eq!(edited["attachments"].as_array().map(Vec::len), Some(2), "{edited}");
    let changed = server.state.community.store.post_by_id(posted["id"].as_str().unwrap()).unwrap().unwrap();
    assert_eq!(changed.extra.unwrap()["media"][1]["ciphering"], ciphering);

    // Five in two seconds, then told to wait.
    let mut statuses = Vec::new();
    for n in 0..6 {
        statuses.push(http.post(&url).json(&json!({ "content": format!("ping {n}") })).send().await.unwrap().status().as_u16());
    }
    assert_eq!(statuses.last(), Some(&429), "{statuses:?}");

    // A new URL, and the old one no longer posts.
    let old = url.clone();
    advance(&owner, "w1", "new_url", json!({})).await;
    tokio::time::sleep(Duration::from_millis(2100)).await;
    assert_eq!(http.post(&old).json(&json!({ "content": "x" })).send().await.unwrap().status(), 401);
}


#[tokio::test]
async fn an_admin_chooses_the_rules_channel_and_members_are_told_which_it_is() {
    let server = start_server("").await;
    let (owner, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &member]);
    let rules = open_channel(&owner, "rules").await;
    let general = open_channel(&owner, "general").await;
    member.community("join", json!({})).await;
    assert!(member.community("join", json!({})).await["body"].get("rules_channel").is_none());

    // Only someone who manages channels chooses it.
    let refused = member.community("update-channel", json!({ "channel": rules, "rules": true })).await;
    assert_eq!(refused["body"]["code"], "e.p.trust.not-authorized", "{refused}");
    owner.community("update-channel", json!({ "channel": rules, "rules": true })).await;
    assert_eq!(member.community("join", json!({})).await["body"]["rules_channel"], rules.as_str());

    // One at a time: another moves it; taking it off another changes nothing.
    owner.community("update-channel", json!({ "channel": general, "rules": true })).await;
    owner.community("update-channel", json!({ "channel": rules, "rules": false })).await;
    assert_eq!(member.community("join", json!({})).await["body"]["rules_channel"], general.as_str());
    owner.community("update-channel", json!({ "channel": general, "rules": false })).await;
    assert!(member.community("join", json!({})).await["body"].get("rules_channel").is_none());
}

#[tokio::test]
async fn a_newcomer_is_welcomed_in_the_channel_an_admin_chose_in_lines_of_their_own() {
    let server = start_server("").await;
    let (owner, ana, ben) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner]);
    let lobby = open_channel(&owner, "lobby").await;
    owner.community("join", json!({})).await;

    // Off to begin with: nothing is said.
    let made = owner.community("create-invite", json!({ "uses": 5 })).await;
    let code = made["body"]["created"].as_str().unwrap().to_string();
    let told = owner.community("join", json!({})).await["body"].clone();
    assert!(told["welcome"]["channel"].is_null(), "{told}");
    assert_eq!(told["welcome"]["built_in"].as_array().unwrap().len(), 12);
    assert_eq!(kind(&ana.community("join", json!({ "invite": code })).await), "community");
    assert_eq!(owner.community("history-request", json!({ "channel": lobby })).await["body"]["messages"].as_array().unwrap().len(), 0);

    // In #lobby, in a line of the admin's own; a member may not set it, and a line says {name}.
    assert_eq!(ana.community("set-welcome", json!({ "channel": lobby })).await["body"]["code"], "e.p.trust.not-authorized");
    assert_eq!(owner.community("set-welcome", json!({ "lines": ["Hi!"] })).await["body"]["code"], "e.p.msg.invalid-welcome");
    let set = owner.community("set-welcome", json!({ "channel": lobby, "lines": ["Pillows out for {name}!"] })).await;
    assert_eq!(set["body"]["welcome"]["channel"], lobby.as_str(), "{set}");
    ben.community("join", json!({ "invite": code })).await;
    let said = owner.community("history-request", json!({ "channel": lobby })).await["body"]["messages"][0].clone();
    // (Its name isn't known yet as it comes in: an app shows it by its member id.)
    assert_eq!(said["content"], "Pillows out for A new member!", "{said}");
    assert_eq!(said["welcome"]["member"], server.id(&ben).as_str(), "{said}");
    assert_eq!(said["welcome"]["line"], "Pillows out for {name}!");

    // Back to the built-in lines, then off.
    owner.community("set-welcome", json!({ "lines": null })).await;
    assert!(owner.community("join", json!({})).await["body"]["welcome"]["lines"].is_null());
    owner.community("set-welcome", json!({ "channel": null })).await;
    assert!(owner.community("join", json!({})).await["body"]["welcome"]["channel"].is_null());
}

#[tokio::test]
async fn a_categorys_permissions_are_followed_by_its_synced_channels_and_not_by_one_changed_on_its_own() {
    let server = start_server("").await;
    let (owner, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &member]);
    let (art, sketches) = (open_channel(&owner, "art").await, open_channel(&owner, "sketches").await);
    member.community("join", json!({})).await;
    owner.workflow("start", json!({ "template_id": "channels", "instance_id": "c1" })).await;
    advance(&owner, "c1", "create_category", json!({ "name": "Studio" })).await;
    let studio = owner.community("join", json!({})).await["body"]["categories"][0]["id"].as_str().unwrap().to_string();
    let arranged = json!({ "categories": [{ "id": studio, "name": "Studio" }], "channels": [{ "id": art, "category": studio }, { "id": sketches, "category": studio }] });
    assert_eq!(kind(&owner.community("arrange", arranged).await), "community");
    let listed = |body: &Value| body["channels"].as_array().unwrap().iter().map(|c| c["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();

    // Only someone who manages channels sets a category's.
    assert_eq!(member.workflow("start", json!({ "template_id": "channel-permissions", "instance_id": "m", "context": { "category": studio } })).await["body"]["code"], "not_authorized");
    // Both channels are synced with Studio (neither has anything of its own yet).
    let page = owner.workflow("start", json!({ "template_id": "channel-permissions", "instance_id": "p1", "context": { "channel": art } })).await;
    assert!(page["body"]["ui"].to_string().contains("Synced with Studio"), "{page}");

    // #sketches is changed on its own: no longer synced, and keeps it.
    owner.workflow("start", json!({ "template_id": "channel-permissions", "instance_id": "p2", "context": { "channel": sketches } })).await;
    let page = advance(&owner, "p2", "read_only", json!({})).await;
    assert!(page["body"]["ui"].to_string().contains("Not synced with Studio"), "{page}");

    // Studio made private: #art (synced) follows; #sketches doesn't.
    let category = owner.workflow("start", json!({ "template_id": "channel-permissions", "instance_id": "k1", "context": { "category": studio } })).await;
    assert!(category["body"]["ui"].to_string().contains("Permissions in the category Studio"), "{category}");
    advance(&owner, "k1", "private", json!({})).await;
    let seen = listed(&member.community("join", json!({})).await["body"]);
    assert!(!seen.contains(&art) && seen.contains(&sketches), "{seen:?}");

    // A new channel arranged into Studio follows it: private too.
    let late = open_channel(&owner, "late").await;
    let arranged = json!({ "categories": [{ "id": studio, "name": "Studio" }], "channels": [{ "id": art, "category": studio }, { "id": sketches, "category": studio }, { "id": late, "category": studio }] });
    owner.community("arrange", arranged).await;
    assert!(!listed(&member.community("join", json!({})).await["body"]).contains(&late));

    // Synced again, #sketches is Studio's: private, and no longer read-only.
    advance(&owner, "p2", "sync", json!({})).await;
    let seen = listed(&member.community("join", json!({})).await["body"]);
    assert!(!seen.contains(&sketches), "{seen:?}");
    let overrides = server.state.community.store.overrides(&sketches).unwrap();
    assert!(overrides.iter().all(|o| !o.deny.iter().any(|p| p == "post")), "{overrides:?}");
}

#[tokio::test]
async fn an_app_that_draws_a_list_beside_its_editor_is_given_the_roles_so() {
    let server = start_server("").await;
    let owner = Peer::start(&server).await;
    server.admit(&[&owner]);
    owner.community("join", json!({})).await;
    let caps = json!(["ui:sortable-list", "ui:list-detail", "ui:save-bar"]);
    let page = owner.workflow("start", json!({ "template_id": "roles", "instance_id": "l1", "capabilities": caps })).await;
    let ui = page["body"]["ui"].clone();
    let beside = ui.as_array().unwrap().iter().find(|i| i["type"] == "list-detail").cloned().unwrap_or_else(|| panic!("{ui}"));
    let values: Vec<&str> = beside["list"]["items"].as_array().unwrap().iter().map(|i| i["value"].as_str().unwrap()).collect();
    assert_eq!(values, ["admin", "moderator", "everyone"], "highest first, everyone last: {beside}");
    assert_eq!(beside["list"]["items"][2]["locked"], true);
    assert_eq!(beside["list"]["sortable"]["event"], "reorder");
    assert!(beside["list"].get("selected").is_none());

    // Chosen, Moderator's editor is beside the list, its form with a save bar.
    let chosen = advance(&owner, "l1", "edit", json!({ "role": "moderator" })).await;
    let beside = chosen["body"]["ui"].as_array().unwrap().iter().find(|i| i["type"] == "list-detail").cloned().unwrap();
    assert_eq!(beside["list"]["selected"], "moderator");
    let form = beside["detail"].as_array().unwrap().iter().find(|i| i["type"] == "form").cloned().unwrap();
    assert_eq!(form["save-bar"]["event"], "save");
    assert!(!beside["detail"].to_string().contains(r#""event":"back""#));

    // Saved from beside the list, it stays chosen; the order, everyone and all, is taken.
    let saved = advance(&owner, "l1", "save", json!({ "name": "Mods", "perm-manage_messages": true })).await;
    assert!(saved["body"]["ui"].to_string().contains("Saved Mods."), "{saved}");
    let reordered = advance(&owner, "l1", "reorder", json!({ "order": ["moderator", "admin", "everyone"] })).await;
    assert!(reordered["body"]["ui"].to_string().contains("Saved the order."), "{reordered}");
}

#[tokio::test]
async fn a_post_keeps_when_its_sender_sent_it_beside_its_own_time_and_sends_only_its_own() {
    let server = start_server("").await;
    let (owner, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &member]);
    let general = open_channel(&owner, "general").await;
    member.community("join", json!({})).await;
    // Sent from a device whose clock says 1970.
    let message = json!({ "type": format!("{C}post"), "body": { "channel": general, "content": "hello" }, "created_time": 1000, "return_route": "all" });
    let answer = member.agent.send(&server.did, &message).await.expect("sent").expect("an answer").message;
    let id = answer["body"]["id"].as_str().map(str::to_string).unwrap_or_else(|| panic!("{answer}"));
    assert_eq!(server.state.community.store.post_sent(&id).unwrap(), Some(1000));
    let history = owner.community("history-request", json!({ "channel": general })).await;
    let post = history["body"]["messages"].as_array().unwrap().iter().find(|p| p["id"] == id.as_str()).cloned().unwrap_or_else(|| panic!("{history}"));
    assert!(post["posted_at"].as_i64().unwrap() > 1_700_000_000, "{post}");
    assert!(!post.to_string().contains("sent_at") && !post.to_string().contains(":1000"), "{post}");
}

/// What `peer` is sent next, of `message_type`, in the thread of `thid`.
async fn next_in(peer: &Peer, message_type: &str, thid: &str) -> Value {
    loop {
        let message = peer.next_of(message_type).await;
        if message["thid"] == thid || message["pthid"] == thid {
            return message;
        }
    }
}

#[tokio::test]
async fn an_announcement_channel_is_followed_by_another_community_and_a_service_and_its_posts_go_to_both_as_published_edited_and_taken_back() {
    use base64::Engine;
    // A service beside the servers: the Standard Webhooks events it is sent.
    let (heard, mut hearing) = tokio::sync::mpsc::unbounded_channel::<(String, String, String, String)>();
    let receiver = axum::Router::new().route(
        "/hook",
        axum::routing::post(move |headers: axum::http::HeaderMap, body: String| {
            let heard = heard.clone();
            async move {
                let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
                let _ = heard.send((header("webhook-id"), header("webhook-timestamp"), header("webhook-signature"), body));
                axum::http::StatusCode::NO_CONTENT
            }
        }),
    );
    // Peers here are on this machine: the agent POSTs to public addresses only, unless told (LIB-4).
    didcomm_agent::allow_private_hosts();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hook = format!("http://{}/hook", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, receiver).await.unwrap() });
    let mut next_event = async move || tokio::time::timeout(Duration::from_secs(15), hearing.recv()).await.expect("an event within fifteen seconds").unwrap();

    // The Workshop posts announcements; the Annex follows them.
    let source = start_server("outgoing_private = true").await;
    let annex = start_server("outgoing_private = true").await;
    tokio::spawn(wyvrn_community::outgoing::run_outgoing(source.state.clone()));
    tokio::spawn(wyvrn_community::outgoing::run_outgoing(annex.state.clone()));
    let (owner, fan_there) = (Peer::start(&source).await, Peer::start(&source).await);
    source.admit(&[&owner, &fan_there]);
    let (fan, reader) = (Peer::start(&annex).await, Peer::start(&annex).await);
    annex.admit(&[&fan, &reader]);

    let news = open_channel(&owner, "news").await;
    let chat = open_channel(&owner, "chat").await;
    // Only someone who manages channels makes one an announcement channel.
    assert_eq!(fan_there.community("update-channel", json!({ "channel": news, "announcement": true })).await["body"]["code"], "e.p.trust.not-authorized");
    let made = owner.community("update-channel", json!({ "channel": news, "announcement": true })).await;
    let listed = made["body"]["channels"].as_array().unwrap().iter().find(|c| c["id"] == news).unwrap().clone();
    assert_eq!(listed["announcement"], true, "{made}");
    owner.community("join", json!({})).await;
    let lobby = open_channel(&fan, "lobby").await;
    reader.community("join", json!({})).await;

    // A code to follow it with, from a member of the Workshop; none for an ordinary channel.
    assert_eq!(fan_there.community("follow-code-request", json!({ "channel": chat })).await["body"]["code"], "e.p.msg.not-announcement");
    let code = fan_there.community("follow-code-request", json!({ "channel": news })).await["body"]["code"].as_str().unwrap().to_string();
    // Given to the Annex by someone who manages a channel there; a member who doesn't may not.
    assert_eq!(reader.community("follow", json!({ "channel": lobby, "source": { "community": source.did, "code": code } })).await["body"]["code"], "e.p.trust.not-authorized");
    // Answered at once, the follow pending until the Workshop answers.
    let asked = fan.community("follow", json!({ "channel": lobby, "source": { "community": source.did, "code": code } })).await;
    let following = asked["body"]["following"].as_str().expect("the follow's id").to_string();
    let lobby_then = asked["body"]["channels"].as_array().unwrap().iter().find(|c| c["id"] == lobby).unwrap().clone();
    assert_eq!(lobby_then["follows"][0], json!({ "id": following, "community": source.did, "pending": true }), "{asked}");
    let lobby_now = loop {
        let told = fan.next_of(&format!("{C}community")).await;
        let lobby_now = told["body"]["channels"].as_array().unwrap().iter().find(|c| c["id"] == lobby).unwrap().clone();
        if lobby_now["follows"][0].get("pending").is_none() {
            break lobby_now;
        }
    };
    assert_eq!(lobby_now["follows"][0]["name"], "The Workshop", "{lobby_now}");
    assert_eq!(lobby_now["follows"][0]["channel_name"], "news");
    // A code is good once: refused, the follow is taken off and whoever asked is told why.
    let again = json!({ "type": format!("{C}follow"), "id": "follow-2", "return_route": "all", "body": { "channel": lobby, "source": { "community": source.did, "code": code } } });
    fan.agent.send(&annex.did, &again).await.expect("sent");
    assert_eq!(next_in(&fan, PROBLEM, "follow-2").await["body"]["code"], "e.p.msg.invalid-code");
    for _ in 0..50 {
        if annex.state.community.store.follows().unwrap().len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(annex.state.community.store.follows().unwrap().len(), 1);

    // And a service, through the workflow; Discord takes only Discord's webhook URLs.
    owner.workflow("start", json!({ "template_id": "announcements", "instance_id": "a1" })).await;
    let refused = advance(&owner, "a1", "add", json!({ "channel": news, "kind": "discord", "url": "https://example.com/hooks/1" })).await;
    assert_eq!(refused["body"]["code"], "guard_failed", "{refused}");
    let added = advance(&owner, "a1", "add", json!({ "channel": news, "kind": "webhook", "url": hook })).await;
    let ui = added["body"]["ui"].to_string();
    let secret = ui.split("shown this once: ").nth(1).and_then(|rest| rest.split('"').next()).expect("the secret, shown once").to_string();
    let key = wyvrn_community::announcements::public_key(&[9u8; 32]);
    assert!(ui.contains(&key), "{ui}");

    // A post stays put until it is published, by its author or a moderator.
    let posted = owner.community("post", json!({ "channel": news, "id": "n1", "content": "Meetup at 11:30 @everyone", "mentions": [{ "who": "everyone", "name": "everyone" }] })).await;
    assert_eq!(kind(&posted), "posted", "{posted}");
    assert_eq!(fan_there.community("publish", json!({ "channel": news, "post": "n1" })).await["body"]["code"], "e.p.trust.not-authorized");
    let published = owner.community("publish", json!({ "channel": news, "post": "n1" })).await;
    assert!(published["body"]["published_at"].is_i64(), "{published}");
    assert_eq!(owner.community("publish", json!({ "channel": news, "post": "n1" })).await["body"]["code"], "e.p.msg.published");

    // The Annex's channel has it, as from the Workshop, calling on nobody.
    let copied = reader.next_message().await;
    assert_eq!((copied["channel"].as_str(), copied["content"].as_str()), (Some(lobby.as_str()), Some("Meetup at 11:30 @everyone")), "{copied}");
    assert_eq!(copied["author"]["name"], "The Workshop #news");
    assert_eq!(copied["followed"]["name"], "The Workshop");
    assert_eq!(copied["followed"]["post"], "n1");
    assert_eq!(copied.get("mentions"), None);
    // The service has it, signed both ways.
    let (id, timestamp, signature, body) = next_event().await;
    let said: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(said["type"], "announcement.published", "{body}");
    assert_eq!(said["data"]["post"]["content"], "Meetup at 11:30 @everyone");
    assert_eq!(said["data"]["channel"]["name"], "news");
    let timestamp: i64 = timestamp.parse().unwrap();
    assert_eq!(signature, wyvrn_community::announcements::standard_signatures(Some(&secret), Some(&[9u8; 32]), &id, timestamp, &body));
    let v1a = signature.split(' ').find_map(|s| s.strip_prefix("v1a,")).unwrap();
    let raw: [u8; 64] = base64::engine::general_purpose::STANDARD.decode(v1a).unwrap().try_into().unwrap();
    let public: [u8; 32] = base64::engine::general_purpose::STANDARD.decode(key.trim_start_matches("whpk_")).unwrap().try_into().unwrap();
    use ed25519_dalek::Verifier;
    assert!(ed25519_dalek::VerifyingKey::from_bytes(&public).unwrap().verify(format!("{id}.{timestamp}.{body}").as_bytes(), &ed25519_dalek::Signature::from_bytes(&raw)).is_ok());

    // Edited: changed everywhere. A reaction changes nothing a follower sees.
    owner.ask("https://wyvrn.app/message-reactions/1.0/reactions", json!({ "to": { "id": "n1" }, "emoji": ["🎉"] })).await;
    owner.ask("https://wyvrn.app/message-edits/1.0/edit", json!({ "to": { "id": "n1" }, "content": "Meetup at 11:45" })).await;
    let changed = reader.next_of(&format!("{C}changed")).await;
    assert_eq!(changed["body"]["content"], "Meetup at 11:45", "{changed}");
    assert_eq!(changed["body"]["id"], copied["id"]);
    let (_, _, _, body) = next_event().await;
    let said: Value = serde_json::from_str(&body).unwrap();
    assert_eq!((said["type"].as_str(), said["data"]["post"]["content"].as_str()), (Some("announcement.changed"), Some("Meetup at 11:45")), "{body}");
    // Taken back: taken back everywhere.
    owner.ask("https://wyvrn.app/message-edits/1.0/delete", json!({ "to": { "id": "n1" } })).await;
    let gone = reader.next_of(&format!("{C}changed")).await;
    assert_eq!(gone["body"]["deleted"], true, "{gone}");
    let (_, _, _, body) = next_event().await;
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["type"], "announcement.deleted");

    // A post never published goes nowhere.
    owner.community("post", json!({ "channel": news, "id": "n2", "content": "Just chatting" })).await;

    // The Annex stops following: the Workshop is told, and lets it go.
    let follow_id = lobby_now["follows"][0]["id"].clone();
    let stopped = fan.community("unfollow", json!({ "channel": lobby, "follow": follow_id })).await;
    let lobby_after = stopped["body"]["channels"].as_array().unwrap().iter().find(|c| c["id"] == lobby).unwrap().clone();
    assert_eq!(lobby_after.get("follows"), None, "{stopped}");
    for _ in 0..50 {
        if source.state.community.store.followers().unwrap().iter().all(|f| f.kind != "community") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(source.state.community.store.followers().unwrap().iter().all(|f| f.kind != "community"));
    // Made an ordinary channel again, the service is let go too.
    owner.community("update-channel", json!({ "channel": news, "announcement": false })).await;
    assert!(source.state.community.store.followers().unwrap().is_empty());
}

#[tokio::test]
async fn an_announcement_channels_posts_go_to_a_discord_webhook_as_discord_takes_them_calling_on_nobody() {
    // A stand-in for Discord: what each request was, and the message id it gives.
    let (heard, mut hearing) = tokio::sync::mpsc::unbounded_channel::<(String, String, Value)>();
    let discord = axum::Router::new()
        .route(
            "/api/webhooks/{id}/{token}",
            axum::routing::post({
                let heard = heard.clone();
                move |query: axum::extract::RawQuery, body: String| {
                    let heard = heard.clone();
                    async move {
                        let _ = heard.send(("POST".into(), query.0.unwrap_or_default(), serde_json::from_str(&body).unwrap()));
                        axum::Json(json!({ "id": "9001", "content": "" }))
                    }
                }
            })
            .patch({
                let heard = heard.clone();
                move |body: String| {
                    let heard = heard.clone();
                    async move {
                        let _ = heard.send(("AVATAR".into(), String::new(), serde_json::from_str(&body).unwrap()));
                        axum::Json(json!({ "id": "123" }))
                    }
                }
            }),
        )
        .route(
            "/api/webhooks/{id}/{token}/messages/{message}",
            axum::routing::patch({
                let heard = heard.clone();
                move |axum::extract::Path((_, _, message)): axum::extract::Path<(String, String, String)>, body: String| {
                    let heard = heard.clone();
                    async move {
                        let _ = heard.send(("PATCH".into(), message, serde_json::from_str(&body).unwrap()));
                        axum::Json(json!({ "id": "9001" }))
                    }
                }
            })
            .delete({
                let heard = heard.clone();
                move |axum::extract::Path((_, _, message)): axum::extract::Path<(String, String, String)>| {
                    let heard = heard.clone();
                    async move {
                        let _ = heard.send(("DELETE".into(), message, Value::Null));
                        axum::http::StatusCode::NO_CONTENT
                    }
                }
            }),
        );
    // Peers here are on this machine: the agent POSTs to public addresses only, unless told (LIB-4).
    didcomm_agent::allow_private_hosts();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let webhook = format!("http://{}/api/webhooks/123/secret-token", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, discord).await.unwrap() });
    let mut next = async move || tokio::time::timeout(Duration::from_secs(15), hearing.recv()).await.expect("Discord asked within fifteen seconds").unwrap();

    let server = start_server("outgoing_private = true").await;
    tokio::spawn(wyvrn_community::outgoing::run_outgoing(server.state.clone()));
    let owner = Peer::start(&server).await;
    server.admit(&[&owner]);
    let news = owner.community("create-channel", json!({ "name": "news", "announcement": true })).await["body"]["created"].as_str().unwrap().to_string();
    owner.workflow("start", json!({ "template_id": "announcements", "instance_id": "d1" })).await;
    let added = advance(&owner, "d1", "add", json!({ "channel": news, "kind": "discord", "url": webhook })).await;
    assert!(added["body"]["ui"].to_string().contains("A Discord webhook"), "{added}");

    // The community has a picture: the webhook is given it, as a data URI (no
    // address Discord could reach is needed), before the first post.
    let pictured = json!({
        "type": format!("{C}set-profile"),
        "body": { "profile": { "displayPicture": "#pic" } },
        "attachments": [{ "id": "pic", "media_type": "image/png", "data": { "base64": PIXEL } }],
        "return_route": "all",
    });
    owner.agent.send(&owner.server, &pictured).await.expect("sent").expect("an answer");

    owner.community("post", json!({ "channel": news, "id": "n1", "content": "We're live @everyone" })).await;
    owner.community("publish", json!({ "channel": news, "post": "n1" })).await;
    let (method, _, body) = next().await;
    assert_eq!(method, "AVATAR");
    assert_eq!(body["avatar"], format!("data:image/png;base64,{PIXEL}"));
    let (method, query, body) = next().await;
    // (Its address isn't https here, so no avatar_url beside it.)
    assert!(body.get("avatar_url").is_none(), "{body}");
    assert_eq!((method.as_str(), query.as_str()), ("POST", "wait=true"));
    assert_eq!(body["content"], "We're live @everyone");
    assert_eq!(body["username"], "The Workshop #news");
    assert_eq!(body["allowed_mentions"], json!({ "parse": [] }));
    owner.ask("https://wyvrn.app/message-edits/1.0/edit", json!({ "to": { "id": "n1" }, "content": "We're live now" })).await;
    let (method, message, body) = next().await;
    assert_eq!((method.as_str(), message.as_str(), body["content"].as_str()), ("PATCH", "9001", Some("We're live now")));
    owner.ask("https://wyvrn.app/message-edits/1.0/delete", json!({ "to": { "id": "n1" } })).await;
    let (method, message, _) = next().await;
    assert_eq!((method.as_str(), message.as_str()), ("DELETE", "9001"));
    // The picture unchanged, the next post goes without giving it again.
    owner.community("post", json!({ "channel": news, "id": "n2", "content": "Again" })).await;
    owner.community("publish", json!({ "channel": news, "post": "n2" })).await;
    let (method, _, body) = next().await;
    assert_eq!((method.as_str(), body["content"].as_str()), ("POST", Some("Again")));
}

#[tokio::test]
async fn a_gallery_is_a_forum_of_pictures_each_post_with_one_and_its_title_optional() {
    let server = start_server("").await;
    let (owner, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &member]);
    assert_eq!(member.community("create-channel", json!({ "name": "art", "kind": "gallery" })).await["body"]["code"], "e.p.trust.not-authorized");
    let made = owner.community("create-channel", json!({ "name": "art", "kind": "gallery", "tags": [{ "name": "Fan art" }] })).await;
    let gallery = made["body"]["created"].as_str().unwrap().to_string();
    let listed = made["body"]["channels"].as_array().unwrap().iter().find(|c| c["id"] == gallery.as_str()).unwrap().clone();
    assert_eq!((listed["kind"].as_str(), listed["tags"][0]["name"].as_str()), (Some("gallery"), Some("Fan art")), "{listed}");
    // Words alone aren't a gallery post; a picture is, with or without a title.
    assert_eq!(member.community("post", json!({ "channel": gallery, "content": "Look!" })).await["body"]["code"], "e.p.msg.media-needed");
    let picture = |id: &str| json!({ "channel": gallery, "id": id, "content": "My drawing", "media": [{ "attachment": "f1" }], "attachments": [{ "id": "f1", "media_type": "image/png", "data": { "links": ["https://files.example/f/x"], "hash": "Qm1" } }] });
    assert_eq!(kind(&member.community("post", picture("g1")).await), "posted");
    let mut titled = picture("g2");
    titled["title"] = json!("Sunset");
    assert_eq!(kind(&member.community("post", titled).await), "posted");
    // Each begins a thread, which is answered in words.
    member.community("post", json!({ "channel": gallery, "content": "Lovely", "thread": "g1" })).await;
    let history = member.community("history-request", json!({ "channel": gallery })).await;
    let posts = history["body"]["messages"].as_array().unwrap();
    let first = posts.iter().find(|p| p["id"] == "g1").unwrap();
    assert!(first.get("title").is_none() && first["grew"]["count"] == 1, "{first}");
    assert_eq!(posts.iter().find(|p| p["id"] == "g2").unwrap()["title"], "Sunset");
}

#[tokio::test]
async fn events_are_made_answered_reminded_changed_cancelled_and_fed_to_other_calendars() {
    const CAL: &str = "https://didcomm.org/calendar/1.0/";
    let server = start_server("[voice]\nrelay_url = \"https://voice.example/\"").await;
    tokio::spawn(wyvrn_community::outgoing::run_outgoing(server.state.clone()));
    let (owner, member, other) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &member, &other]);
    for peer in [&owner, &member, &other] {
        peer.community("join", json!({})).await;
    }
    let stage = owner.community("create-channel", json!({ "name": "Town Hall", "kind": "voice", "voice": { "stage": true } })).await["body"]["created"].as_str().unwrap().to_string();

    // Making one takes Create events.
    let soon = chrono::Utc::now() + chrono::Duration::minutes(10);
    let iso = |t: chrono::DateTime<chrono::Utc>| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let party = json!({ "title": "New Year stream", "description": "Ball drop!", "start": iso(soon), "timezone": "America/Chicago", "channel": stage, "reminders": [{ "offset_minutes": -15 }] });
    assert_eq!(member.community("create-event", party.clone()).await["body"]["code"], "e.p.trust.not-authorized");
    assert_eq!(owner.community("create-event", json!({ "title": "x", "start": "soon" })).await["body"]["code"], "e.p.msg.invalid-event");
    let made = owner.community("create-event", party).await;
    let event = made["body"]["event"].clone();
    let id = event["event_id"].as_str().unwrap().to_string();
    assert!(id.starts_with("evt-"), "{made}");
    assert_eq!((event["type"].as_str(), event["status"].as_str(), event["sequence"].as_i64()), (Some("call"), Some("scheduled"), Some(0)));
    assert_eq!(event["end"], iso(soon + chrono::Duration::hours(1)));
    assert_eq!(event["going"], json!({ "accepted": 0, "tentative": 0, "declined": 0 }));
    // Everyone joined is told.
    assert_eq!(member.next_of(&format!("{C}event")).await["body"]["event"]["event_id"], id.as_str());

    // Answered as calendar/1.0 answers: going, maybe, can't go.
    let going = member.ask(&format!("{CAL}accept"), json!({ "event_id": id, "sequence": 0 })).await;
    assert_eq!((going["body"]["event"]["mine"].as_str(), going["body"]["event"]["going"]["accepted"].as_i64()), (Some("accepted"), Some(1)), "{going}");
    other.ask(&format!("{CAL}decline"), json!({ "event_id": id })).await;
    let rsvps = owner.community("event-rsvps-request", json!({ "event_id": id })).await;
    assert_eq!(rsvps["body"]["accepted"], json!([server.id(&member)]));
    assert_eq!(rsvps["body"]["declined"], json!([server.id(&other)]));

    // Its reminder (15 minutes before, so now) reaches whoever is going, not whoever isn't.
    let reminded = member.next_of(&format!("{CAL}reminder")).await;
    assert_eq!((reminded["body"]["event_id"].as_str(), reminded["body"]["action"].as_str()), (Some(id.as_str()), Some("join_call")), "{reminded}");

    // Moved: calendar/1.0's update to whoever answered, and the old sequence is stale.
    let moved = owner.community("update-event", json!({ "event_id": id, "start": iso(soon + chrono::Duration::days(1)), "recurrence": { "rrule": "FREQ=WEEKLY;COUNT=3" } })).await;
    assert_eq!(moved["body"]["event"]["sequence"], 1, "{moved}");
    assert_eq!(moved["body"]["event"]["end"], iso(soon + chrono::Duration::days(1) + chrono::Duration::hours(1)));
    assert!(moved["body"]["event"]["next"]["start"].is_string());
    assert_eq!(member.next_of(&format!("{CAL}update")).await["body"]["sequence"], 1);
    assert_eq!(member.ask(&format!("{CAL}tentative"), json!({ "event_id": id, "sequence": 0 })).await["body"]["code"], "sequence_stale");
    // Only its maker, or whoever manages events, changes it.
    assert_eq!(member.community("update-event", json!({ "event_id": id, "title": "Mine now" })).await["body"]["code"], "e.p.trust.not-authorized");

    // One occurrence cancelled; then all of it.
    let second = iso(soon + chrono::Duration::days(8));
    let skipped = owner.community("cancel-event", json!({ "event_id": id, "recurrence_id": second })).await;
    assert_eq!(skipped["body"]["event"]["recurrence"]["exdates"], json!([second]), "{skipped}");
    let listed = member.community("events-request", json!({})).await;
    assert_eq!(listed["body"]["events"].as_array().unwrap().len(), 1);

    // A feed for other calendars, at an address of this member's alone.
    let feed = member.community("calendar-feed-request", json!({})).await["body"]["url"].as_str().unwrap().to_string();
    let ics = reqwest::get(&feed).await.unwrap().text().await.unwrap();
    assert!(ics.contains("BEGIN:VEVENT") && ics.contains("SUMMARY:New Year stream") && ics.contains("RRULE:FREQ=WEEKLY;COUNT=3") && ics.contains(&format!("UID:{id}@")), "{ics}");
    let renewed = member.community("calendar-feed-request", json!({ "new": true })).await["body"]["url"].as_str().unwrap().to_string();
    assert_ne!(renewed, feed);
    assert_eq!(reqwest::get(&feed).await.unwrap().status(), 404);

    let cancelled = owner.community("cancel-event", json!({ "event_id": id })).await;
    assert_eq!(cancelled["body"]["event"]["status"], "cancelled");
    assert_eq!(member.next_of(&format!("{CAL}cancel")).await["body"]["event_id"], id.as_str());
    assert!(reqwest::get(&renewed).await.unwrap().text().await.unwrap().contains("STATUS:CANCELLED"));

    // A calendar channel takes no posts.
    let calendar = owner.community("create-channel", json!({ "name": "events", "kind": "calendar" })).await;
    let calendar_id = calendar["body"]["created"].as_str().unwrap().to_string();
    assert_eq!(calendar["body"]["channels"].as_array().unwrap().iter().find(|c| c["id"] == calendar_id.as_str()).unwrap()["kind"], "calendar");
    assert_eq!(owner.community("post", json!({ "channel": calendar_id, "content": "hi" })).await["body"]["code"], "e.p.msg.calendar-channel");
}

#[tokio::test]
async fn a_form_channel_is_filled_in_with_survey_1_0_reviewed_and_an_accepted_application_gives_its_role() {
    const SURVEY: &str = "https://didcomm.org/survey/1.0/";
    let server = start_server("").await;
    let (owner, member, other) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &member, &other]);
    for peer in [&owner, &member] {
        peer.community("join", json!({})).await;
    }
    let staff = open_channel(&owner, "staff").await;
    let form = json!({ "type": "application", "title": "Join the mods", "role": "moderator", "post_to": staff, "fields": [
        { "label": "Why?", "kind": "paragraph", "required": true },
        { "label": "Time zone", "kind": "choice", "options": ["Americas", "Europe", "Asia"] }
    ] });
    assert_eq!(owner.community("create-channel", json!({ "name": "apply", "kind": "form", "form": { "type": "poll" } })).await["body"]["code"], "e.p.msg.invalid-form");
    let made = owner.community("create-channel", json!({ "name": "apply", "kind": "form", "form": form })).await;
    let apply = made["body"]["created"].as_str().unwrap().to_string();
    let listed = made["body"]["channels"].as_array().unwrap().iter().find(|c| c["id"] == apply.as_str()).unwrap().clone();
    assert_eq!((listed["kind"].as_str(), listed["form"]["title"].as_str(), listed["answered"].as_i64()), (Some("form"), Some("Join the mods"), Some(0)), "{listed}");
    assert_eq!(member.community("post", json!({ "channel": apply, "content": "hi" })).await["body"]["code"], "e.p.msg.form-channel");

    // Asked for, the form comes as survey/1.0's request.
    let request = member.community("form-request", json!({ "channel": apply })).await;
    assert_eq!(request["type"], format!("{SURVEY}request"), "{request}");
    assert_eq!(request["body"]["request"]["survey_schema"]["properties"]["q2"]["enum"], json!(["Americas", "Europe", "Asia"]));
    let thid = request["id"].as_str().unwrap().to_string();
    let answer = |data: Value| json!({ "type": format!("{SURVEY}response"), "thid": thid, "return_route": "all", "body": { "response": { "response_type": "data", "data": data } } });
    let wrong = member.agent.send(&server.did, &answer(json!({ "q2": "Mars" }))).await.unwrap().unwrap().message;
    assert_eq!(wrong["body"]["code"], "e.p.msg.invalid-answer", "{wrong}");
    let done = member.agent.send(&server.did, &answer(json!({ "q1": "I like helping", "q2": "Europe" }))).await.unwrap().unwrap().message;
    assert_eq!((done["type"].as_str(), done["body"]["answer"]["status"].as_str()), (Some(format!("{C}form-answered").as_str()), Some("open")), "{done}");
    let id = done["body"]["answer"]["id"].as_str().unwrap().to_string();
    // One each.
    let again = member.agent.send(&server.did, &answer(json!({ "q1": "Again" }))).await.unwrap().unwrap().message;
    assert_eq!(again["body"]["code"], "e.p.msg.already-answered");
    // Posted where it said, and the reviewers told.
    assert_eq!(owner.next_of(&format!("{C}form-answered")).await["body"]["answer"]["id"], id.as_str());
    let posted = owner.next_message().await;
    assert!(posted["content"].as_str().unwrap().contains("I like helping"), "{posted}");

    // Only reviewers read the answers; a member reads their own.
    assert_eq!(other.community("form-answers-request", json!({ "channel": apply })).await["body"]["code"], "e.p.trust.not-authorized");
    let answers = owner.community("form-answers-request", json!({ "channel": apply })).await;
    assert_eq!(answers["body"]["answers"][0]["data"], json!({ "q1": "I like helping", "q2": "Europe" }));
    assert_eq!(answers["body"]["answers"][0]["member"], server.id(&member));
    // Accepted, with a note: the member is told, and holds the role.
    let reviewed = owner.community("review-answer", json!({ "answer": id, "status": "accepted", "note": "Welcome aboard" })).await;
    assert_eq!(reviewed["body"]["answer"]["status"], "accepted", "{reviewed}");
    let told = member.next_of(&format!("{C}form-answered")).await;
    assert_eq!((told["body"]["answer"]["status"].as_str(), told["body"]["answer"]["notes"][0]["text"].as_str()), (Some("accepted"), Some("Welcome aboard")));
    assert!(server.state.community.store.member_roles(&member.did()).unwrap().contains(&"moderator".to_string()));
    let mine = member.community("my-answers-request", json!({ "channel": apply })).await;
    assert_eq!(mine["body"]["answers"].as_array().unwrap().len(), 1);
    // Nobody else reviews (the member, a moderator now, may).
    assert_eq!(other.community("review-answer", json!({ "answer": id, "status": "rejected" })).await["body"]["code"], "e.p.trust.not-authorized");

    // A sign-up fills up; a survey is summed up, anonymously.
    let signup = owner.community("create-channel", json!({ "name": "raid", "kind": "form", "form": { "type": "signup", "title": "Raid night", "places": 1, "fields": [{ "label": "Class", "kind": "text" }] } })).await["body"]["created"].as_str().unwrap().to_string();
    assert_eq!(fill(&member, &signup, json!({ "q1": "Healer" })).await["body"]["answer"]["status"], "open");
    assert_eq!(fill(&other, &signup, json!({ "q1": "Tank" })).await["body"]["code"], "e.p.msg.form-full");
    let survey = owner.community("create-channel", json!({ "name": "feedback", "kind": "form", "form": { "type": "survey", "title": "How are we doing?", "anonymous": true, "fields": [{ "label": "Score", "kind": "number" }, { "label": "Again?", "kind": "yes_no" }] } })).await["body"]["created"].as_str().unwrap().to_string();
    fill(&member, &survey, json!({ "q1": 4, "q2": true })).await;
    fill(&other, &survey, json!({ "q1": 8, "q2": false })).await;
    let read = owner.community("form-answers-request", json!({ "channel": survey })).await;
    assert_eq!(read["body"]["summary"]["q1"]["mean"], 6.0, "{read}");
    assert!(read["body"]["answers"][0].get("member").is_none());

    // A ticket: as many as a member likes, each a conversation with its reviewers.
    let tickets = owner.community("create-channel", json!({ "name": "support", "kind": "form", "form": { "type": "ticket", "title": "Get help", "fields": [{ "label": "What's wrong?", "kind": "paragraph", "required": true }] } })).await["body"]["created"].as_str().unwrap().to_string();
    let first = fill(&other, &tickets, json!({ "q1": "I can't hear anyone" })).await;
    assert_eq!(fill(&other, &tickets, json!({ "q1": "And my mic" })).await["body"]["answer"]["status"], "open");
    let ticket = first["body"]["answer"]["id"].as_str().unwrap().to_string();
    let noted = other.community("review-answer", json!({ "answer": ticket, "note": "It's on Windows" })).await;
    assert_eq!(noted["body"]["answer"]["notes"][0]["text"], "It's on Windows", "{noted}");
    // ...but its member doesn't close it.
    assert_eq!(other.community("review-answer", json!({ "answer": ticket, "status": "accepted" })).await["body"]["code"], "e.p.trust.not-authorized");
}

#[tokio::test]
async fn a_form_gives_only_a_role_its_editor_and_reviewer_outrank_and_nobody_accepts_their_own() {
    let server = start_server("").await;
    let (owner, mod_a, mod_b) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &mod_a, &mod_b]);
    for peer in [&owner, &mod_a, &mod_b] {
        peer.community("join", json!({})).await;
    }
    for peer in [&mod_a, &mod_b] {
        owner.community("set-member", json!({ "did": peer.did(), "role": "moderator" })).await;
    }
    // Moderators here may manage channels: still not make a form that gives Admin.
    let store = &server.state.community.store;
    let mut moderator = store.role("moderator").unwrap().unwrap();
    moderator.permissions.push("manage_channels".into());
    store.save_role(&moderator).unwrap();
    let to_admin = json!({ "type": "application", "title": "Be an admin", "role": "admin", "fields": [{ "label": "Why?", "kind": "text" }] });
    let refused = mod_a.community("create-channel", json!({ "name": "apply", "kind": "form", "form": to_admin })).await;
    assert_eq!(refused["body"]["code"], "e.p.msg.invalid-form", "{refused}");
    // The owner makes it; a moderator applies, and can't accept their own...
    let apply = owner.community("create-channel", json!({ "name": "apply", "kind": "form", "form": to_admin })).await["body"]["created"].as_str().unwrap().to_string();
    let changed = mod_a.community("update-channel", json!({ "channel": apply, "form": to_admin })).await;
    assert_eq!(changed["body"]["code"], "e.p.msg.invalid-form", "{changed}");
    let answer = fill(&mod_a, &apply, json!({ "q1": "please" })).await["body"]["answer"]["id"].as_str().unwrap().to_string();
    let own = mod_a.community("review-answer", json!({ "answer": answer, "status": "accepted" })).await;
    assert_eq!(own["body"]["code"], "e.p.trust.not-authorized", "{own}");
    // ...nor another moderator, who doesn't outrank Admin; the owner can.
    let other = mod_b.community("review-answer", json!({ "answer": answer, "status": "accepted" })).await;
    assert_eq!(other["body"]["code"], "e.p.trust.not-authorized", "{other}");
    assert!(!store.member_roles(&mod_a.did()).unwrap().contains(&"admin".to_string()));
    assert_eq!(owner.community("review-answer", json!({ "answer": answer, "status": "accepted" })).await["body"]["answer"]["status"], "accepted");
    assert!(store.member_roles(&mod_a.did()).unwrap().contains(&"admin".to_string()));
}

/// Fills in the form of `channel` as `peer`, with survey/1.0: what the server answers.
async fn fill(peer: &Peer, channel: &str, data: Value) -> Value {
    let request = peer.community("form-request", json!({ "channel": channel })).await;
    let response = json!({ "type": "https://didcomm.org/survey/1.0/response", "thid": request["id"], "return_route": "all", "body": { "response": { "response_type": "data", "data": data } } });
    peer.agent.send(&peer.server, &response).await.unwrap().unwrap().message
}

#[tokio::test]
async fn a_wiki_page_is_edited_together_each_change_kept_with_who_made_it_restored_and_commented_on() {
    use base64::Engine;
    use yrs::updates::decoder::Decode;
    use yrs::{Doc, ReadTxn, StateVector, Text, Transact, Update, Xml, XmlTextPrelim};
    let b64 = base64::engine::general_purpose::STANDARD;
    let server = start_server("").await;
    let (owner, writer, reader) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &writer, &reader]);
    for peer in [&owner, &writer, &reader] {
        peer.community("join", json!({})).await;
    }
    let wiki = owner.community("create-channel", json!({ "name": "handbook", "kind": "wiki" })).await["body"]["created"].as_str().unwrap().to_string();
    assert_eq!(writer.community("post", json!({ "channel": wiki, "content": "hi" })).await["body"]["code"], "e.p.msg.wiki-channel");
    let made = writer.community("wiki-create-page", json!({ "channel": wiki, "title": "Rules" })).await;
    let page = made["body"]["created"].as_str().unwrap().to_string();
    assert_eq!(made["body"]["pages"][0]["title"], "Rules", "{made}");
    // Everyone who sees it is told of the new page.
    assert_eq!(reader.next_of(&format!("{C}wiki-pages")).await["body"]["pages"][0]["id"], page.as_str());

    // The reader has the page open, on a live connection.
    let mut live = Live::open(&reader, &server).await;
    live.send_as(&reader, &format!("{C}watch"), json!({})).await;
    live.send_as(&reader, &format!("{C}wiki-awareness"), json!({ "page": page, "state": "AA==" })).await;
    // And the writer, on another device of theirs (the same DID): their own changes
    // reach it too.
    let mut elsewhere = Live::open(&writer, &server).await;
    elsewhere.send_as(&writer, &format!("{C}watch"), json!({})).await;
    elsewhere.send_as(&writer, &format!("{C}wiki-awareness"), json!({ "page": page, "state": "AA==" })).await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    // The writer types, as slate-yjs does: a paragraph embedded in `content`.
    let doc = Doc::with_client_id(1111);
    let root = doc.get_or_insert_text("content");
    let first = {
        let mut txn = doc.transact_mut();
        let p = root.insert_embed(&mut txn, 0, XmlTextPrelim::new("Be kind"));
        p.insert_attribute(&mut txn, "type", "paragraph");
        drop(txn);
        doc.transact().encode_state_as_update_v1(&StateVector::default())
    };
    let sent = writer.community("wiki-update", json!({ "page": page, "update": b64.encode(&first), "client": 1111 })).await;
    assert_eq!(sent["body"]["seq"], 1, "{sent}");
    let arrived = live.next_typed(&reader, &format!("{C}wiki-update")).await;
    assert_eq!((arrived["body"]["by"].as_str(), arrived["body"]["seq"].as_i64()), (Some(server.id(&writer).as_str()), Some(1)));
    assert_eq!(elsewhere.next_typed(&writer, &format!("{C}wiki-update")).await["body"]["seq"], 1);
    assert_eq!(server.state.community.wiki_text(&page).unwrap(), "Be kind");
    // Another can't write as that client: who wrote what stays true.
    assert_eq!(reader.community("wiki-update", json!({ "page": page, "update": b64.encode(&first), "client": 1111 })).await["body"]["code"], "e.p.msg.not-your-client");
    assert_eq!(writer.community("wiki-update", json!({ "page": page, "update": "not yjs", "client": 1 })).await["body"]["code"], "e.p.msg.invalid-update");

    // A second change, then the page as it reads, with its clients.
    let before = doc.transact().state_vector();
    {
        let mut txn = doc.transact_mut();
        let p = root.insert_embed(&mut txn, 1, XmlTextPrelim::new("No spam"));
        p.insert_attribute(&mut txn, "type", "paragraph");
    }
    let second = doc.transact().encode_state_as_update_v1(&before);
    writer.community("wiki-update", json!({ "page": page, "update": b64.encode(&second), "client": 1111 })).await;
    let read = reader.community("wiki-page-request", json!({ "page": page })).await;
    assert_eq!(read["body"]["seq"], 2);
    assert_eq!(read["body"]["clients"], json!([{ "client": 1111, "member": server.id(&writer) }]));
    let copy = Doc::new();
    copy.transact_mut().apply_update(Update::decode_v1(&b64.decode(read["body"]["state"].as_str().unwrap()).unwrap()).unwrap()).unwrap();
    assert_eq!(wyvrn_community::wiki::text_of(&copy), "Be kind\nNo spam");

    // History, an old version, and restoring it (a moderator's to do).
    let history = reader.community("wiki-history-request", json!({ "page": page })).await;
    assert_eq!(history["body"]["versions"].as_array().unwrap().len(), 1, "{history}");
    assert_eq!(reader.community("wiki-version-request", json!({ "page": page, "seq": 1 })).await["body"]["text"], "Be kind");
    assert_eq!(reader.community("wiki-restore", json!({ "page": page, "seq": 1 })).await["body"]["code"], "e.p.trust.not-authorized");
    let restored = owner.community("wiki-restore", json!({ "page": page, "seq": 1 })).await;
    assert_eq!(restored["body"]["seq"], 3, "{restored}");
    assert_eq!(server.state.community.wiki_text(&page).unwrap(), "Be kind");
    live.next_typed(&reader, &format!("{C}wiki-update")).await;

    // A restore is a version of its own: the owner's edit just before it, undone by
    // it, stays in the history to go back to, and so does what follows it.
    let held = owner.community("wiki-page-request", json!({ "page": page })).await;
    let mine = Doc::with_client_id(2222);
    mine.transact_mut().apply_update(Update::decode_v1(&b64.decode(held["body"]["state"].as_str().unwrap()).unwrap()).unwrap()).unwrap();
    let before = mine.transact().state_vector();
    {
        let content = mine.get_or_insert_text("content");
        let mut txn = mine.transact_mut();
        let p = content.insert_embed(&mut txn, 1, XmlTextPrelim::new("Be brief"));
        p.insert_attribute(&mut txn, "type", "paragraph");
    }
    let edit = mine.transact().encode_state_as_update_v1(&before);
    assert_eq!(owner.community("wiki-update", json!({ "page": page, "update": b64.encode(&edit), "client": 2222 })).await["body"]["seq"], 4);
    live.next_typed(&reader, &format!("{C}wiki-update")).await;
    assert_eq!(owner.community("wiki-restore", json!({ "page": page, "seq": 2 })).await["body"]["seq"], 5);
    live.next_typed(&reader, &format!("{C}wiki-update")).await;
    let history = reader.community("wiki-history-request", json!({ "page": page })).await;
    let seqs: Vec<i64> = history["body"]["versions"].as_array().unwrap().iter().map(|v| v["seq"].as_i64().unwrap()).collect();
    assert_eq!(seqs, vec![5, 4, 3, 2], "{history}");
    // A page of it at a time (STORM-R8): asked for two, the two newest, and more
    // to come; then the rest from before the second.
    assert_eq!(history["body"]["more"], false);
    let newest = reader.community("wiki-history-request", json!({ "page": page, "limit": 2 })).await;
    assert_eq!((newest["body"]["versions"].as_array().unwrap().len(), newest["body"]["more"].clone()), (2, json!(true)), "{newest}");
    let older = reader.community("wiki-history-request", json!({ "page": page, "limit": 2, "before": 4 })).await;
    let older: Vec<i64> = older["body"]["versions"].as_array().unwrap().iter().map(|v| v["seq"].as_i64().unwrap()).collect();
    assert_eq!(older, vec![3, 2]);
    assert_eq!(reader.community("wiki-version-request", json!({ "page": page, "seq": 4 })).await["body"]["text"], "Be kind\nBe brief");
    assert_eq!(server.state.community.wiki_text(&page).unwrap(), "Be kind\nNo spam");

    // Comments on a stretch of text, answered and resolved.
    let commented = reader.community("wiki-comment", json!({ "page": page, "start": "AQID", "end": "BAUG", "quote": "kind", "text": "Kinder?" })).await;
    let comment = commented["body"]["comments"][0]["id"].as_str().unwrap().to_string();
    let answered = writer.community("wiki-comment", json!({ "page": page, "reply_to": comment, "text": "Fine as it is" })).await;
    assert_eq!(answered["body"]["comments"].as_array().unwrap().len(), 2);
    assert_eq!(writer.community("wiki-comment", json!({ "page": page, "text": "Where?" })).await["body"]["code"], "e.p.msg.unknown-comment");
    let resolved = writer.community("wiki-resolve", json!({ "comment": comment, "resolved": true })).await;
    assert_eq!(resolved["body"]["comments"].as_array().unwrap().iter().find(|c| c["id"] == comment.as_str()).unwrap()["resolved"], true);
    assert_eq!(writer.community("wiki-delete-comment", json!({ "comment": comment })).await["body"]["code"], "e.p.trust.not-authorized");
    assert_eq!(reader.community("wiki-delete-comment", json!({ "comment": comment })).await["body"]["comments"], json!([]));

    // Pages nest, but never under themselves; deleted, they are gone.
    let child = owner.community("wiki-create-page", json!({ "channel": wiki, "title": "Moderation", "parent": page })).await["body"]["created"].as_str().unwrap().to_string();
    owner.community("wiki-update-page", json!({ "page": child, "parent": page })).await;
    assert_eq!(owner.community("wiki-update-page", json!({ "page": page, "parent": child })).await["body"]["code"], "e.p.msg.unknown-page");
    // (STORM-14) A loop already in the store, as a race once could leave one: putting
    // a page under it is refused, not walked round for ever.
    let store = &server.state.community.store;
    let (a, b) = (owner.community("wiki-create-page", json!({ "channel": wiki, "title": "A" })).await["body"]["created"].as_str().unwrap().to_string(), owner.community("wiki-create-page", json!({ "channel": wiki, "title": "B" })).await["body"]["created"].as_str().unwrap().to_string());
    for (one, other) in [(&a, &b), (&b, &a)] {
        let mut looped = store.wiki_page(one).unwrap().unwrap();
        looped.parent = Some(other.clone());
        store.save_wiki_page(&looped).unwrap();
    }
    let under = tokio::time::timeout(Duration::from_secs(10), owner.community("wiki-update-page", json!({ "page": child, "parent": a }))).await.expect("an answer, not a walk round the loop");
    assert_eq!(under["body"]["code"], "e.p.msg.unknown-page", "{under}");
    for gone in [&a, &b] {
        owner.community("wiki-delete-page", json!({ "page": gone })).await;
    }
    let left = owner.community("wiki-delete-page", json!({ "page": child })).await;
    assert_eq!(left["body"]["pages"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_forum_is_a_board_with_sections_sticky_and_locked_threads_signatures_and_post_counts() {
    let server = start_server("").await;
    let (owner, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &member]);
    for peer in [&owner, &member] {
        peer.community("join", json!({})).await;
    }
    let forum = owner.community("create-channel", json!({ "name": "board", "kind": "forum" })).await["body"]["created"].as_str().unwrap().to_string();
    let set = owner.community("update-channel", json!({ "channel": forum, "sections": [{ "name": "Help", "description": "Ask here" }, { "id": "news", "name": "News" }] })).await;
    let listed = set["body"]["channels"].as_array().unwrap().iter().find(|c| c["id"] == forum.as_str()).unwrap().clone();
    let help = listed["sections"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(listed["sections"][1], json!({ "id": "news", "name": "News" }), "{listed}");
    assert_eq!(member.community("update-channel", json!({ "channel": forum, "sections": [] })).await["body"]["code"], "e.p.trust.not-authorized");

    // A thread begun in a section; another section that isn't there, refused.
    assert_eq!(member.community("post", json!({ "channel": forum, "title": "x", "content": "x", "section": "nope" })).await["body"]["code"], "e.p.msg.unknown-section");
    member.community("post", json!({ "channel": forum, "id": "t1", "title": "My mic is quiet", "content": "Help!", "section": help })).await;
    owner.community("post", json!({ "channel": forum, "content": "Turn it up", "thread": "t1" })).await;
    let read = member.community("history-request", json!({ "channel": forum })).await;
    let root = read["body"]["messages"].as_array().unwrap().iter().find(|p| p["id"] == "t1").unwrap().clone();
    assert_eq!((root["grew"]["section"].as_str(), root["grew"]["last_by"].as_str()), (Some(help.as_str()), Some(server.id(&owner).as_str())), "{root}");

    // Made sticky, locked and moved, by a moderator: then only they post in it.
    assert_eq!(member.community("set-thread", json!({ "thread": "t1", "locked": true })).await["body"]["code"], "e.p.trust.not-authorized");
    let changed = owner.community("set-thread", json!({ "thread": "t1", "sticky": true, "locked": true, "section": "news" })).await;
    assert_eq!((changed["body"]["grew"]["sticky"].as_bool(), changed["body"]["grew"]["locked"].as_bool(), changed["body"]["grew"]["section"].as_str()), (Some(true), Some(true), Some("news")), "{changed}");
    assert_eq!(member.community("post", json!({ "channel": forum, "content": "Still quiet", "thread": "t1" })).await["body"]["code"], "e.p.msg.locked");
    assert_eq!(kind(&owner.community("post", json!({ "channel": forum, "content": "Locked now", "thread": "t1" })).await), "posted");

    // A signature, in the member list; and how much each has posted.
    member.community("set-member-profile", json!({ "signature": "— Bea, *mic enjoyer*" })).await;
    let members = owner.community("members-request", json!({})).await;
    let entry = members["body"]["members"].as_array().unwrap().iter().find(|m| m["signature"].is_string()).unwrap().clone();
    assert_eq!(entry["signature"], "— Bea, *mic enjoyer*");
    let stats = member.community("forum-stats-request", json!({ "channel": forum })).await;
    let of = |peer: &Peer| stats["body"]["stats"].as_array().unwrap().iter().find(|s| s["member"] == server.id(peer).as_str()).unwrap()["posts"].as_i64().unwrap();
    assert_eq!((of(&member), of(&owner)), (1, 2), "{stats}");
}

#[tokio::test]
async fn a_long_thread_is_read_a_page_at_a_time_and_counts_are_kept_and_rebuilt() {
    let server = start_server("").await;
    let (owner, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &member]);
    for peer in [&owner, &member] {
        peer.community("join", json!({})).await;
    }
    let forum = owner.community("create-channel", json!({ "name": "board", "kind": "forum" })).await["body"]["created"].as_str().unwrap().to_string();
    owner.community("update-channel", json!({ "channel": forum, "sections": [{ "id": "help", "name": "Help" }] })).await;
    member.community("post", json!({ "channel": forum, "id": "t1", "title": "Long", "content": "Go", "section": "help" })).await;
    let (mut seqs, mut ids) = (Vec::new(), Vec::new());
    for n in 0..45 {
        let posted = owner.community("post", json!({ "channel": forum, "content": format!("reply {n}"), "thread": "t1" })).await;
        seqs.push(posted["body"]["seq"].as_i64().unwrap());
        ids.push(posted["body"]["id"].as_str().unwrap().to_string());
    }

    // Twenty at a time, from the start; the last page has what is left.
    let first = member.community("history-request", json!({ "channel": forum, "thread": "t1", "offset": 0, "limit": 20 })).await;
    let contents = |page: &Value| page["body"]["messages"].as_array().unwrap().iter().map(|m| m["content"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!((first["body"]["offset"].as_i64(), first["body"]["total"].as_i64(), first["body"]["more"].as_bool()), (Some(0), Some(45), Some(true)), "{first}");
    assert_eq!(contents(&first).first().map(String::as_str), Some("reply 0"));
    assert_eq!(contents(&first).len(), 20);
    let last = member.community("history-request", json!({ "channel": forum, "thread": "t1", "offset": 40, "limit": 20 })).await;
    assert_eq!((contents(&last).len(), last["body"]["more"].as_bool()), (5, Some(false)));
    // The page with the first post after one read: having read reply 24, reply 25's.
    let unread = member.community("history-request", json!({ "channel": forum, "thread": "t1", "page_after": seqs[24], "limit": 20 })).await;
    assert_eq!((unread["body"]["offset"].as_i64(), contents(&unread).first().map(String::as_str)), (Some(20), Some("reply 20")), "{unread}");
    // Everything read: the last page.
    let all_read = member.community("history-request", json!({ "channel": forum, "thread": "t1", "page_after": seqs[44], "limit": 20 })).await;
    assert_eq!(all_read["body"]["offset"].as_i64(), Some(40));
    // Named by the post's id, as a read mark from another device names it.
    let by_id = member.community("history-request", json!({ "channel": forum, "thread": "t1", "page_after_post": ids[24], "limit": 20 })).await;
    assert_eq!(by_id["body"]["offset"].as_i64(), Some(20), "{by_id}");
    // A post that isn't in the thread: its start.
    let elsewhere = member.community("history-request", json!({ "channel": forum, "thread": "t1", "page_after_post": "t1", "limit": 20 })).await;
    assert_eq!(elsewhere["body"]["offset"].as_i64(), Some(0), "{elsewhere}");

    // The sections' counts, and each member's posts.
    let stats = member.community("forum-stats-request", json!({ "channel": forum })).await;
    let help = stats["body"]["sections"].as_array().unwrap().iter().find(|s| s["section"] == "help").unwrap().clone();
    assert_eq!((help["threads"].as_i64(), help["posts"].as_i64(), help["last_thread"].as_str()), (Some(1), Some(46), Some("t1")), "{stats}");
    let of = |peer: &Peer| stats["body"]["stats"].as_array().unwrap().iter().find(|s| s["member"] == server.id(peer).as_str()).unwrap()["posts"].as_i64().unwrap();
    assert_eq!((of(&member), of(&owner)), (1, 45));

    // Recounting is the admins'; it changes nothing that was right.
    assert_eq!(member.community("rebuild-counts", json!({})).await["body"]["code"], "e.p.trust.not-authorized");
    let rebuilt = owner.community("rebuild-counts", json!({})).await;
    assert_eq!(kind(&rebuilt), "counts-rebuilt");
    assert_eq!((rebuilt["body"]["threads"].as_i64(), rebuilt["body"]["members"].as_i64()), (Some(1), Some(2)), "{rebuilt}");
    let again = member.community("forum-stats-request", json!({ "channel": forum })).await;
    assert_eq!(again["body"]["sections"], stats["body"]["sections"]);
}

#[tokio::test]
async fn a_forum_section_sits_inside_another_and_its_counts_include_those_inside_it() {
    let server = start_server("").await;
    let (owner, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &member]);
    for peer in [&owner, &member] {
        peer.community("join", json!({})).await;
    }
    let forum = owner.community("create-channel", json!({ "name": "board", "kind": "forum" })).await["body"]["created"].as_str().unwrap().to_string();
    let sections = json!([{ "id": "help", "name": "Help" }, { "id": "android", "name": "Android", "parent": "help" }, { "id": "pixel", "name": "Pixel", "parent": "android" }, { "id": "news", "name": "News" }]);
    let set = owner.community("update-channel", json!({ "channel": forum, "sections": sections })).await;
    let listed = set["body"]["channels"].as_array().unwrap().iter().find(|c| c["id"] == forum.as_str()).unwrap().clone();
    assert_eq!(listed["sections"][2], json!({ "id": "pixel", "name": "Pixel", "parent": "android" }), "{listed}");
    // A fourth level, a loop, or a parent that isn't there: refused, and nothing changed.
    for bad in [
        json!([{ "id": "a", "name": "A" }, { "id": "b", "name": "B", "parent": "a" }, { "id": "c", "name": "C", "parent": "b" }, { "id": "d", "name": "D", "parent": "c" }]),
        json!([{ "id": "a", "name": "A", "parent": "b" }, { "id": "b", "name": "B", "parent": "a" }]),
        json!([{ "id": "a", "name": "A", "parent": "gone" }]),
    ] {
        assert_eq!(owner.community("update-channel", json!({ "channel": forum, "sections": bad })).await["body"]["code"], "e.p.msg.invalid-sections");
    }

    // Threads at each level; Help's counts are its own and those inside it.
    member.community("post", json!({ "channel": forum, "id": "t1", "title": "General", "content": "Hi", "section": "help" })).await;
    member.community("post", json!({ "channel": forum, "id": "t2", "title": "Android", "content": "Hi", "section": "android" })).await;
    member.community("post", json!({ "channel": forum, "id": "t3", "title": "Pixel", "content": "Hi", "section": "pixel" })).await;
    owner.community("post", json!({ "channel": forum, "content": "Answer", "thread": "t3" })).await;
    let stats = member.community("forum-stats-request", json!({ "channel": forum })).await;
    let of = |id: &str| {
        let s = stats["body"]["sections"].as_array().unwrap().iter().find(|s| s["section"] == id).unwrap().clone();
        (s["threads"].as_i64().unwrap(), s["posts"].as_i64().unwrap(), s["last_thread"].as_str().map(str::to_string))
    };
    assert_eq!(of("help"), (3, 4, Some("t3".into())), "{stats}");
    assert_eq!(of("android"), (2, 3, Some("t3".into())));
    assert_eq!(of("pixel"), (1, 2, Some("t3".into())));
    assert_eq!(of("news"), (0, 0, None));

    // Moved up a level, a thread counts in the section it is now in.
    owner.community("set-thread", json!({ "thread": "t3", "section": "help" })).await;
    let moved = member.community("forum-stats-request", json!({ "channel": forum })).await;
    let pixel = moved["body"]["sections"].as_array().unwrap().iter().find(|s| s["section"] == "pixel").unwrap().clone();
    assert_eq!(pixel["threads"].as_i64(), Some(0), "{moved}");
    let help = moved["body"]["sections"].as_array().unwrap().iter().find(|s| s["section"] == "help").unwrap().clone();
    assert_eq!(help["threads"].as_i64(), Some(3));
}

#[tokio::test]
async fn a_discord_follower_is_sent_the_files_kept_here_opened_is_renamed_and_an_unanswered_follow_is_given_up() {
    use aes_gcm::aead::{Aead, KeyInit};
    // A stand-in for Discord that takes a message with files.
    let (heard, mut hearing) = tokio::sync::mpsc::unbounded_channel::<(Value, Vec<(String, String, Vec<u8>)>)>();
    let discord = axum::Router::new().route(
        "/api/webhooks/{id}/{token}",
        axum::routing::post(move |mut form: axum::extract::Multipart| {
            let heard = heard.clone();
            async move {
                let (mut payload, mut files) = (Value::Null, Vec::new());
                while let Some(field) = form.next_field().await.unwrap() {
                    let name = field.name().unwrap_or_default().to_string();
                    let file = field.file_name().map(str::to_string);
                    let kind = field.content_type().unwrap_or_default().to_string();
                    let bytes = field.bytes().await.unwrap().to_vec();
                    match file {
                        Some(file) => files.push((format!("{name} {file}"), kind, bytes)),
                        None => payload = serde_json::from_slice(&bytes).unwrap(),
                    }
                }
                let _ = heard.send((payload, files));
                axum::Json(json!({ "id": "9002" }))
            }
        }),
    );
    // Peers here are on this machine: the agent POSTs to public addresses only, unless told (LIB-4).
    didcomm_agent::allow_private_hosts();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let webhook = format!("http://{}/api/webhooks/123/secret-token", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, discord).await.unwrap() });

    let server = start_server_with("outgoing_private = true", true).await;
    tokio::spawn(wyvrn_community::outgoing::run_outgoing(server.state.clone()));
    let owner = Peer::start(&server).await;
    server.admit(&[&owner]);
    owner.community("join", json!({})).await;
    let news = owner.community("create-channel", json!({ "name": "news", "announcement": true })).await["body"]["created"].as_str().unwrap().to_string();
    owner.workflow("start", json!({ "template_id": "announcements", "instance_id": "d1" })).await;
    let added = advance(&owner, "d1", "add", json!({ "channel": news, "kind": "discord", "url": webhook, "name": "Our Discord's #news" })).await;
    assert!(added["body"]["ui"].to_string().contains("Our Discord's #news"), "{added}");
    let follower = server.state.community.store.followers().unwrap()[0].id.clone();
    let renamed = advance(&owner, "d1", "rename", json!({ "follower": follower, "name": "The fan server" })).await;
    assert!(renamed["body"]["ui"].to_string().contains("The fan server"), "{renamed}");

    // A picture put here, sealed as the app seals one.
    let picture = b"\x89PNG a picture".to_vec();
    let (key, iv) = ([7u8; 32], [3u8; 12]);
    let mut sealed = aes_gcm::Aes256Gcm::new_from_slice(&key).unwrap().encrypt(aes_gcm::Nonce::from_slice(&iv), picture.as_slice()).unwrap();
    let tag = sealed.split_off(sealed.len() - 16);
    let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    let granted = owner.ask("https://wyvrn.app/files/1.0/upload", json!({ "name": "file.bin", "media_type": "application/octet-stream", "byte_count": sealed.len(), "hash": wyvrn_files::hash::of_bytes(&sealed) })).await;
    reqwest::Client::new().put(granted["body"]["upload_url"].as_str().unwrap()).header("upload-offset", "0").body(sealed).send().await.unwrap();
    let link = owner.ask("https://wyvrn.app/files/1.0/complete", json!({ "file": granted["body"]["file"] })).await["body"]["url"].as_str().unwrap().to_string();
    let ciphering = json!({ "algorithm": "aes-256-gcm", "parameters": { "key": hex(&key), "iv": hex(&iv), "tag": hex(&tag) } });
    owner.community("post", json!({ "channel": news, "id": "n1", "content": "Look", "media": [{ "attachment": "a1", "ciphering": ciphering }, { "attachment": "a2" }], "attachments": [
        { "id": "a1", "media_type": "image/png", "filename": "chart.png", "data": { "links": [link], "hash": "Qm1" } },
        { "id": "a2", "media_type": "image/png", "filename": "far.png", "data": { "links": ["https://files.example/f/x"], "hash": "Qm2" } }
    ] })).await;
    owner.community("publish", json!({ "channel": news, "post": "n1" })).await;
    let (payload, files) = tokio::time::timeout(Duration::from_secs(15), hearing.recv()).await.expect("Discord asked").unwrap();
    // The one kept here goes with it, opened; the one elsewhere is said.
    assert_eq!(files, vec![("files[0] chart.png".to_string(), "image/png".to_string(), picture)]);
    assert_eq!(payload["content"], "Look\n📎 1 more file, in Wyvrn", "{payload}");
    assert_eq!(payload["attachments"], json!([{ "id": 0, "filename": "chart.png" }]));

    // A follow of a community that never answers is given up a week on, and whoever asked is told.
    let here = owner.community("create-channel", json!({ "name": "elsewhere" })).await["body"]["created"].as_str().unwrap().to_string();
    let asked = owner.community("follow", json!({ "channel": here, "source": { "community": "did:example:nobody", "code": "abc" } })).await;
    assert!(asked["body"]["following"].is_string(), "{asked}");
    let now = wyvrn_service::now();
    assert!(server.state.community.give_up_unanswered(now).unwrap().is_empty());
    let told = server.state.community.give_up_unanswered(now + wyvrn_community::announcements::UNANSWERED_FOLLOW + 1).unwrap();
    assert!(told.iter().any(|(_, m)| m["body"]["code"] == "e.p.msg.follow-unanswered"), "{told:?}");
    assert!(server.state.community.store.follows().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wiki_changes_sent_at_once_are_each_kept() {
    use base64::Engine;
    use yrs::{Doc, ReadTxn, StateVector, Text, Transact, Xml, XmlTextPrelim};
    let b64 = base64::engine::general_purpose::STANDARD;
    let server = start_server("").await;
    let owner = Peer::start(&server).await;
    server.admit(&[&owner]);
    owner.community("join", json!({})).await;
    let wiki = owner.community("create-channel", json!({ "name": "handbook", "kind": "wiki" })).await["body"]["created"].as_str().unwrap().to_string();
    let page = owner.community("wiki-create-page", json!({ "channel": wiki, "title": "Busy" })).await["body"]["created"].as_str().unwrap().to_string();
    // Twenty changes at once, as a fast typist's sends can overlap: each from a
    // client of its own, so none waits on another to apply.
    let updates: Vec<(u64, String)> = (1..=20u64)
        .map(|n| {
            let doc = Doc::with_client_id(1000 + n);
            let root = doc.get_or_insert_text("content");
            let mut txn = doc.transact_mut();
            let p = root.insert_embed(&mut txn, 0, XmlTextPrelim::new(format!("line {n}")));
            p.insert_attribute(&mut txn, "type", "paragraph");
            drop(txn);
            let update = doc.transact().encode_state_as_update_v1(&StateVector::default());
            (1000 + n, b64.encode(update))
        })
        .collect();
    let answers = futures_util::future::join_all(
        updates.iter().map(|(client, update)| owner.community("wiki-update", json!({ "page": page, "update": update, "client": client }))),
    )
    .await;
    let mut seqs: Vec<i64> = answers.iter().map(|a| a["body"]["seq"].as_i64().unwrap_or_else(|| panic!("{a}"))).collect();
    seqs.sort();
    assert_eq!(seqs, (1..=20).collect::<Vec<_>>());
    let text = server.state.community.wiki_text(&page).unwrap();
    for n in 1..=20 {
        assert!(text.lines().any(|l| l == format!("line {n}")), "line {n} lost: {text}");
    }
}

#[tokio::test]
async fn a_member_asks_for_the_posts_imported_under_their_discord_account_and_a_moderator_decides() {
    use wyvrn_community::discord_history as history;
    let server = start_server("").await;
    let (admin, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member]);
    member.community("join", json!({})).await;
    let channel = open_channel(&admin, "fanart").await;
    let store = &server.state.community.store;
    let export = history::Export {
        guild: history::Named { id: "1".into(), name: "G".into() },
        channel: history::ExportChannel { id: "900".into(), kind: "GuildTextChat".into(), name: "fanart".into(), ..Default::default() },
        messages: vec![history::Message {
            id: "10".into(),
            kind: "Default".into(),
            timestamp: "2020-01-01T00:00:00+00:00".into(),
            content: "old art".into(),
            author: history::User { id: "111".into(), name: "ann".into(), ..Default::default() },
            ..Default::default()
        }],
    };
    let folder = std::env::temp_dir();
    let setting = history::Context { folder: &folder, files: None, channel_names: Default::default(), roles: Default::default(), expressions: Default::default(), users: Default::default(), now: 1 };
    history::write(store, &export, &store.channel(&channel).unwrap().unwrap(), &setting, |_, _| {}).unwrap();

    // Not checked yet: nothing to claim.
    let refused = member.community("claim-imported", json!({})).await;
    assert_eq!(refused["body"]["code"], "e.p.msg.no-claim", "{refused}");
    // Their profile proved the Discord account while someone else had a hand in it
    // (as consider_profile records it then), and nothing proves it now: asked for.
    store.set_claim(&wyvrn_community::claims::Claim { discord_id: "111".into(), did: member.did(), state: "verified".into(), at: 1, decided_by: None }).unwrap();
    let standing = member.community("join", json!({})).await;
    assert_eq!(standing["body"]["imported_claim"], json!({ "from": "discord", "state": "verified", "posts": 1 }), "{standing}");

    let asked = member.community("claim-imported", json!({})).await;
    assert_eq!(asked["body"]["imported_claim"]["state"], "asked", "{asked}");
    let seen = admin.community("join", json!({})).await;
    let listed = seen["body"]["claims"][0].clone();
    assert_eq!((listed["discord_id"].as_str(), listed["posts"].as_i64()), (Some("111"), Some(1)), "{seen}");
    let who = listed["member"].as_str().unwrap().to_string();
    assert!(!who.starts_with("did:"), "named by member id: {who}");

    // Only someone who lets members in decides.
    let not_theirs = member.community("decide-claim", json!({ "member": who, "approve": true })).await;
    assert_eq!(not_theirs["body"]["code"], "e.p.trust.not-authorized");
    let decided = admin.community("decide-claim", json!({ "member": who, "approve": true })).await;
    assert_eq!(kind(&decided), "community", "{decided}");
    assert!(decided["body"].get("claims").is_none());
    let post = store.post_by_id("discord-10").unwrap().unwrap();
    assert_eq!(post.author_did, member.did());
    assert_eq!(post.extra.unwrap()["imported"]["claimed"], true);
    let after = member.community("join", json!({})).await;
    assert_eq!(after["body"]["imported_claim"]["state"], "claimed");
}

/// The issuer of linked-account credentials in the claims tests, and its key.
const ISSUER: &str = "did:web:verify.example";
const ISSUER_JWK: &str = r#"{"kty":"OKP","crv":"Ed25519","x":"11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo","d":"nWGxne_9WmC6hEr0kuwsxERJxWl7MmkZcDusAxyuf2A"}"#;

/// A server trusting [`ISSUER`], whose DID document it fetches as if over HTTPS,
/// with one post imported in #fanart under the Discord account 111.
async fn server_with_imported_post() -> (Running, Peer) {
    use wyvrn_community::discord_history as history;
    let server = start_server(&format!("linked_account_issuers = [\"{ISSUER}\"]")).await;
    let document = json!({ "id": ISSUER, "verificationMethod": [{ "id": format!("{ISSUER}#key-1"), "type": "Multikey", "controller": ISSUER, "publicKeyMultibase": wyvrn_hosted_did::write::public_multikey(ISSUER_JWK).unwrap() }], "assertionMethod": [format!("{ISSUER}#key-1")] });
    let fetch: wyvrn_community::server::JsonFetch = Arc::new(move |url: String| {
        let document = document.clone();
        Box::pin(async move { (url == "https://verify.example/.well-known/did.json").then_some(document) })
    });
    *server.state.fetch_json.write().unwrap() = Some(fetch);
    let admin = Peer::start(&server).await;
    server.admit(&[&admin]);
    server.state.community.store.set_joined(&admin.did(), true).unwrap();
    let channel = open_channel(&admin, "fanart").await;
    let store = &server.state.community.store;
    let export = history::Export {
        guild: history::Named { id: "1".into(), name: "G".into() },
        channel: history::ExportChannel { id: "900".into(), kind: "GuildTextChat".into(), name: "fanart".into(), ..Default::default() },
        messages: vec![history::Message {
            id: "10".into(),
            kind: "Default".into(),
            timestamp: "2020-01-01T00:00:00+00:00".into(),
            content: "old art".into(),
            author: history::User { id: "111".into(), name: "ann".into(), ..Default::default() },
            ..Default::default()
        }],
    };
    let folder = std::env::temp_dir();
    let setting = history::Context { folder: &folder, files: None, channel_names: Default::default(), roles: Default::default(), expressions: Default::default(), users: Default::default(), now: 1 };
    history::write(store, &export, &store.channel(&channel).unwrap().unwrap(), &setting, |_, _| {}).unwrap();
    (server, admin)
}

/// A linked-account credential for the Discord account 111, about `address`, signed by [`ISSUER`].
async fn discord_credential(address: &str) -> Value {
    use affinidi_data_integrity::{DataIntegrityProof, SignOptions};
    let mut value = json!({
        "@context": ["https://www.w3.org/ns/credentials/v2", "https://wyvrn.app/ns/linked-account/v1"],
        "type": ["VerifiableCredential", "LinkedAccountCredential"],
        "issuer": ISSUER,
        "validFrom": "2026-01-01T00:00:00Z",
        "credentialSubject": { "id": address, "account": { "type": "OnlineAccount", "accountServiceHomepage": "https://discord.com", "accountName": "111" } },
    });
    let signer = wyvrn_hosted_did::write::signing_secret(ISSUER_JWK, Some(&format!("{ISSUER}#key-1"))).unwrap();
    let contexts = value["@context"].as_array().unwrap().iter().map(|c| c.as_str().unwrap().to_string()).collect();
    let proof = DataIntegrityProof::sign(&value, &signer, SignOptions::new().with_proof_purpose("assertionMethod").with_context(contexts)).await.unwrap();
    value["proof"] = serde_json::to_value(proof).unwrap();
    value
}

/// `did`'s profile as the server keeps it: `address` shown to be theirs, and `linked`.
fn keep_profile(server: &Running, did: &str, address: &str, linked: &[Value]) {
    let profile = wyvrn_community::member_ids::MemberProfile { public_address: Some(address.to_string()), linked: Some(json!(linked)), at: 1, ..Default::default() };
    server.state.community.store.set_member_profile(did, &profile).unwrap();
}

fn imported_author(server: &Running) -> String {
    server.state.community.store.post_by_id("discord-10").unwrap().unwrap().author_did
}

#[tokio::test]
async fn a_member_of_long_standing_proving_their_discord_account_has_its_posts_at_once_where_nobody_else_has_a_hand_in_them() {
    let (server, _admin) = server_with_imported_post().await;
    let member = Peer::start(&server).await;
    // Let in long ago.
    server.state.community.store.admit(&member.did(), wyvrn_community::store::Role::Member, 1).unwrap();
    member.community("join", json!({})).await;
    let address = "did:webvh:abc:ann.example";
    // About another address: not theirs.
    wyvrn_community::server::consider_profile(server.state.clone(), member.did(), address.into(), vec![discord_credential("did:webvh:abc:bob.example").await]).await;
    assert!(imported_author(&server).starts_with("did:wyvrn:tmp:discord:"));
    wyvrn_community::server::consider_profile(server.state.clone(), member.did(), address.into(), vec![discord_credential(address).await]).await;
    assert_eq!(imported_author(&server), member.did());
    let claim = server.state.community.store.claim("111").unwrap().unwrap();
    assert_eq!((claim.did.as_str(), claim.state.as_str(), claim.decided_by), (member.did().as_str(), "claimed", None));
    let told = member.next_of(&format!("{C}community")).await;
    assert_eq!(told["body"]["imported_claim"]["state"], "claimed", "{told}");
}

#[tokio::test]
async fn a_discord_account_someone_else_holds_or_asked_for_is_left_to_a_moderator() {
    let (server, admin) = server_with_imported_post().await;
    let (member, other) = (Peer::start(&server).await, Peer::start(&server).await);
    let store = &server.state.community.store;
    for peer in [&member, &other] {
        store.admit(&peer.did(), wyvrn_community::store::Role::Member, 1).unwrap();
        peer.community("join", json!({})).await;
    }
    let address = "did:webvh:abc:ann.example";
    let credential = discord_credential(address).await;
    // Another member's profile proved the same Discord account.
    store.set_member_accounts(&other.did(), &[("https://discord.com".to_string(), "111".to_string())], 1).unwrap();
    wyvrn_community::server::consider_profile(server.state.clone(), member.did(), address.into(), vec![credential.clone()]).await;
    assert!(imported_author(&server).starts_with("did:wyvrn:tmp:discord:"), "not made theirs");
    assert_eq!(store.claim("111").unwrap().unwrap().state, "verified");
    // Asked for, proven again: still someone else's hand in it, so a moderator decides.
    keep_profile(&server, &member.did(), address, std::slice::from_ref(&credential));
    let asked = member.community("claim-imported", json!({})).await;
    assert_eq!(asked["body"]["imported_claim"]["state"], "asked", "{asked}");
    assert!(imported_author(&server).starts_with("did:wyvrn:tmp:discord:"));
    // The other one, proving it after, doesn't undo the ask; nor is it theirs at once.
    store.set_member_accounts(&other.did(), &[], 1).unwrap();
    wyvrn_community::server::consider_profile(server.state.clone(), other.did(), "did:webvh:abc:other.example".into(), vec![discord_credential("did:webvh:abc:other.example").await]).await;
    let claim = store.claim("111").unwrap().unwrap();
    assert_eq!((claim.did.as_str(), claim.state.as_str()), (member.did().as_str(), "asked"));
    let decided = admin.community("decide-claim", json!({ "member": server.id(&member), "approve": true })).await;
    assert_eq!(kind(&decided), "community", "{decided}");
    assert_eq!(imported_author(&server), member.did());
}

#[tokio::test]
async fn asking_for_imported_posts_proves_the_account_again_and_has_them_at_once_where_nobody_else_has_a_hand_in_them() {
    let (server, _admin) = server_with_imported_post().await;
    let member = Peer::start(&server).await;
    server.state.community.store.admit(&member.did(), wyvrn_community::store::Role::Member, 1).unwrap();
    member.community("join", json!({})).await;
    let address = "did:webvh:abc:ann.example";
    // Kept, but no longer checking out (changed since it was signed): asked for.
    let mut changed = discord_credential(address).await;
    changed["validFrom"] = json!("2026-02-01T00:00:00Z");
    keep_profile(&server, &member.did(), address, &[changed]);
    let store = &server.state.community.store;
    store.set_claim(&wyvrn_community::claims::Claim { discord_id: "111".into(), did: member.did(), state: "verified".into(), at: 1, decided_by: None }).unwrap();
    let asked = member.community("claim-imported", json!({})).await;
    assert_eq!(asked["body"]["imported_claim"]["state"], "asked", "{asked}");
    // Proven now: theirs at once, the ask with it.
    keep_profile(&server, &member.did(), address, &[discord_credential(address).await]);
    let claimed = member.community("claim-imported", json!({})).await;
    assert_eq!(claimed["body"]["imported_claim"]["state"], "claimed", "{claimed}");
    assert_eq!(imported_author(&server), member.did());
    assert!(store.claims_asked().unwrap().is_empty());
}

#[tokio::test]
async fn someone_let_in_from_the_waiting_list_has_their_profile_looked_at_again() {
    let (server, admin) = server_with_imported_post().await;
    let newcomer = Peer::start(&server).await;
    assert_eq!(kind(&newcomer.community("join", json!({})).await), "waiting");
    let address = "did:webvh:abc:ann.example";
    // Proven while waiting: noted, nothing made theirs.
    wyvrn_community::server::consider_profile(server.state.clone(), newcomer.did(), address.into(), vec![discord_credential(address).await]).await;
    assert!(imported_author(&server).starts_with("did:wyvrn:tmp:discord:"));
    keep_profile(&server, &newcomer.did(), address, &[discord_credential(address).await]);
    admin.community("set-member", json!({ "did": newcomer.did(), "role": "member" })).await;
    for _ in 0..100 {
        if imported_author(&server) == newcomer.did() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(imported_author(&server), newcomer.did());
}

#[tokio::test]
async fn someone_let_in_whose_profile_isnt_kept_is_asked_for_it() {
    let (server, admin) = server_with_imported_post().await;
    let newcomer = Peer::start(&server).await;
    assert_eq!(kind(&newcomer.community("join", json!({})).await), "waiting");
    admin.community("set-member", json!({ "did": newcomer.did(), "role": "member" })).await;
    newcomer.next_of("https://didcomm.org/user-profile/1.0/request-profile").await;
}

#[tokio::test]
async fn a_private_thread_is_read_only_by_those_in_it_and_whoever_manages_threads() {
    let server = start_server("").await;
    let (admin, ann, bob, cat) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &ann, &bob, &cat]);
    for peer in [&ann, &bob, &cat] {
        peer.community("join", json!({})).await;
    }
    let channel = open_channel(&admin, "general").await;
    ann.community("post", json!({ "channel": channel, "id": "root", "content": "Planning a surprise" })).await;
    let grown = ann.community("create-thread", json!({ "to": { "id": "root" }, "name": "Bob's birthday", "private": true })).await;
    assert_eq!(kind(&grown), "changed", "{grown}");
    // Said of it in the channel: that there is one, not what it is called nor how much is in it.
    assert_eq!(grown["body"]["grew"]["private"], true);
    assert!(grown["body"]["grew"].get("name").is_none() && grown["body"]["grew"].get("count").is_none(), "{grown}");
    assert_eq!(kind(&ann.community("post", json!({ "channel": channel, "id": "p1", "content": "cake secret", "thread": "root" })).await), "posted");

    // Bob isn't in it: it isn't there for him, however he asks.
    let unknown = |answer: Value| answer["body"]["code"] == "e.p.msg.unknown-thread";
    assert!(unknown(bob.community("history-request", json!({ "channel": channel, "thread": "root" })).await));
    assert!(unknown(bob.community("history-request", json!({ "channel": channel, "thread": "root", "at": 1 })).await));
    assert!(unknown(bob.community("post", json!({ "channel": channel, "content": "hi", "thread": "root" })).await));
    assert!(unknown(bob.community("thread-members-request", json!({ "thread": "root" })).await));
    let found = bob.community("search-request", json!({ "query": "cake secret" })).await;
    assert_eq!(found["body"]["messages"], json!([]), "{found}");
    let changes = bob.community("changes-request", json!({ "after_rev": 0 })).await;
    assert!(!changes.to_string().contains("cake secret"), "{changes}");
    assert_eq!(bob.ask("https://wyvrn.app/message-reactions/1.0/reactions", json!({ "to": { "id": "p1" }, "emoji": ["👍"] })).await["body"]["code"], "e.p.msg.unknown-post");
    // Answering a post in it: that post is unknown to him, as any other he can't read.
    let answered = bob.community("post", json!({ "channel": channel, "content": "what secret?", "reply_to": { "id": "p1" } })).await;
    assert_eq!(answered["body"]["code"], "e.p.msg.unknown-post", "{answered}");
    // (STORM-15) Nor does voting on a poll in it give him the post.
    let poll = json!({ "question": "Chocolate?", "answers": [{ "id": "a", "text": "Yes" }, { "id": "b", "text": "No" }], "ends_at": wyvrn_service::now() + 7200 });
    assert_eq!(kind(&ann.community("post", json!({ "channel": channel, "id": "poll-secret", "content": "", "poll": poll, "thread": "root" })).await), "posted");
    let voted = bob.community("vote", json!({ "to": { "id": "poll-secret" }, "answers": ["a"] })).await;
    assert_eq!(voted["body"]["code"], "e.p.msg.unknown-post", "{voted}");
    assert!(!voted.to_string().contains("Chocolate"), "{voted}");
    assert_eq!(kind(&ann.community("vote", json!({ "to": { "id": "poll-secret" }, "answers": ["a"] })).await), "changed");

    // The admin manages threads: reads it.
    let read = admin.community("history-request", json!({ "channel": channel, "thread": "root" })).await;
    assert_eq!(read["body"]["messages"][0]["content"], "cake secret", "{read}");

    // Ann adds Cat; Cat reads it, and may add others but not take them out.
    let cat_id = server.id(&cat);
    let members = ann.community("thread-members-request", json!({ "thread": "root", "add": [{ "member": cat_id }] })).await;
    assert_eq!(members["body"]["name"], "Bob's birthday", "{members}");
    assert_eq!(members["body"]["members"].as_array().unwrap().len(), 2);
    let read = cat.community("history-request", json!({ "channel": channel, "thread": "root" })).await;
    assert_eq!(read["body"]["messages"][0]["content"], "cake secret", "{read}");
    let ann_id = server.id(&ann);
    assert_eq!(cat.community("thread-members-request", json!({ "thread": "root", "remove": [{ "member": ann_id }] })).await["body"]["code"], "e.p.trust.not-authorized");
    // Cat leaves.
    cat.community("thread-members-request", json!({ "thread": "root", "remove": [{ "member": cat_id }] })).await;
    assert!(unknown(cat.community("history-request", json!({ "channel": channel, "thread": "root" })).await));
}

#[tokio::test]
async fn a_public_thread_is_never_made_private_after_it_grew() {
    // Security review 2026-12, STORM-1: asking for a private thread from a post a
    // public thread grew from took that thread from everyone else in it.
    let server = start_server("").await;
    let (admin, ann, bob) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &ann, &bob]);
    for peer in [&ann, &bob] {
        peer.community("join", json!({})).await;
    }
    let channel = open_channel(&admin, "general").await;
    ann.community("post", json!({ "channel": channel, "id": "root", "content": "Open to all" })).await;
    assert_eq!(kind(&ann.community("create-thread", json!({ "to": { "id": "root" } })).await), "changed");
    assert_eq!(kind(&ann.community("post", json!({ "channel": channel, "id": "t1", "content": "in the thread", "thread": "root" })).await), "posted");
    // Bob answers the post, so he is in the conversation it grew from.
    bob.community("post", json!({ "channel": channel, "content": "me too", "reply_to": { "id": "root", "author": server.id(&ann) } })).await;
    let taken = bob.community("create-thread", json!({ "to": { "id": "root" }, "private": true })).await;
    assert_eq!(taken["body"]["code"], "e.p.trust.not-authorized", "{taken}");
    assert!(!server.state.community.store.is_private_thread("root").unwrap());
    // Ann still reads her thread; asking again for the public one changes nothing.
    let read = ann.community("history-request", json!({ "channel": channel, "thread": "root" })).await;
    assert_eq!(read["body"]["messages"][0]["content"], "in the thread", "{read}");
    let again = bob.community("create-thread", json!({ "to": { "id": "root" } })).await;
    assert_eq!(kind(&again), "changed", "{again}");
    assert_ne!(again["body"]["grew"]["private"], true, "{again}");
}

#[tokio::test]
async fn posting_in_threads_and_making_polls_are_permissions_of_their_own() {
    let server = start_server("").await;
    let (admin, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member]);
    member.community("join", json!({})).await;
    let channel = open_channel(&admin, "general").await;
    member.community("post", json!({ "channel": channel, "id": "root", "content": "Start" })).await;
    member.community("create-thread", json!({ "to": { "id": "root" } })).await;
    // Everyone may by default, as before.
    assert_eq!(kind(&member.community("post", json!({ "channel": channel, "content": "in it", "thread": "root" })).await), "posted");
    let poll = json!({ "question": "Pizza?", "answers": [{ "id": "a", "text": "Yes" }, { "id": "b", "text": "No" }], "ends_at": wyvrn_service::now() + 7200 });
    let polled = member.community("post", json!({ "channel": channel, "content": "", "poll": poll.clone() })).await;
    assert_eq!(kind(&polled), "posted", "{polled}");

    // Each taken away on its own: posting in the channel goes on.
    let store = &server.state.community.store;
    store.set_override(&channel, wyvrn_community::roles::EVERYONE_ROLE, &[], &["send_in_threads".to_string(), "create_polls".to_string()]).unwrap();
    assert_eq!(member.community("post", json!({ "channel": channel, "content": "in it", "thread": "root" })).await["body"]["code"], "e.p.trust.not-authorized");
    assert_eq!(member.community("post", json!({ "channel": channel, "content": "", "poll": poll })).await["body"]["code"], "e.p.trust.not-authorized");
    assert_eq!(kind(&member.community("post", json!({ "channel": channel, "content": "still here" })).await), "posted");
    // And the other way: a read-only channel's threads may still be posted in, where allowed.
    store.set_override(&channel, wyvrn_community::roles::EVERYONE_ROLE, &["send_in_threads".to_string()], &["post".to_string()]).unwrap();
    assert_eq!(member.community("post", json!({ "channel": channel, "content": "no" })).await["body"]["code"], "e.p.trust.not-authorized");
    assert_eq!(kind(&member.community("post", json!({ "channel": channel, "content": "in it", "thread": "root" })).await), "posted");
}

#[tokio::test]
async fn raid_mode_lets_nobody_new_in_slows_everyone_without_a_role_and_is_suggested_at_a_burst() {
    let server = start_server("").await;
    let (admin, member, stranger) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member]);
    member.community("join", json!({})).await;
    let channel = open_channel(&admin, "general").await;
    let store = &server.state.community.store;
    // Burst: a dozen let in within minutes.
    for n in 0..12 {
        store.admit(&format!("did:example:raider{n}"), wyvrn_community::store::Role::Member, wyvrn_service::now()).unwrap();
    }
    let seen = admin.community("join", json!({})).await;
    assert!(seen["body"]["raid_suggested"]["joins"].as_i64().unwrap() >= 12, "{seen}");
    assert!(member.community("join", json!({})).await["body"].get("raid_suggested").is_none(), "only to whoever may stop it");
    assert_eq!(member.community("set-raid", json!({ "minutes": 60 })).await["body"]["code"], "e.p.trust.not-authorized");

    let on = admin.community("set-raid", json!({ "minutes": 60 })).await;
    assert!(on["body"]["raid"]["until"].as_i64().is_some(), "{on}");
    assert!(on["body"].get("raid_suggested").is_none());
    assert_eq!(stranger.community("join", json!({})).await["body"]["code"], "e.p.req.raid");
    assert_eq!(kind(&member.community("post", json!({ "channel": channel, "content": "one" })).await), "posted");
    assert_eq!(member.community("post", json!({ "channel": channel, "content": "two" })).await["body"]["code"], "e.p.msg.slow-mode");
    // An admin isn't held to it.
    admin.community("post", json!({ "channel": channel, "content": "a" })).await;
    assert_eq!(kind(&admin.community("post", json!({ "channel": channel, "content": "b" })).await), "posted");

    admin.community("set-raid", json!({ "minutes": 0 })).await;
    assert_eq!(kind(&stranger.community("join", json!({})).await), "waiting");
}

#[tokio::test]
async fn new_accounts_are_held_back_where_the_gates_say_and_a_ban_follows_its_linked_accounts() {
    let server = start_server("").await;
    let (admin, member, again) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member, &again]);
    member.community("join", json!({})).await;
    again.community("join", json!({})).await;
    let channel = open_channel(&admin, "general").await;
    let state = &server.state;
    state.community.store.set_setting("gates", &json!({ "new_member_hours": 24, "linked_account": true }).to_string()).unwrap();
    // No verified linked account: not yet.
    assert_eq!(member.community("post", json!({ "channel": channel, "content": "hi" })).await["body"]["code"], "e.p.msg.needs-linked-account");
    let twitch = ("https://twitch.tv".to_string(), "4242".to_string());
    state.community.store.set_member_accounts(&member.did(), std::slice::from_ref(&twitch), 1).unwrap();
    assert_eq!(kind(&member.community("post", json!({ "channel": channel, "content": "hi" })).await), "posted");
    // New (let in just now): no links yet.
    let newbie = Peer::start(&server).await;
    state.community.store.admit(&newbie.did(), wyvrn_community::store::Role::Member, wyvrn_service::now()).unwrap();
    newbie.community("join", json!({})).await;
    state.community.store.set_member_accounts(&newbie.did(), &[("https://bsky.app".to_string(), "new.bsky.social".to_string())], 1).unwrap();
    assert_eq!(newbie.community("post", json!({ "channel": channel, "content": "see https://example.com" })).await["body"]["code"], "e.p.msg.too-new");
    assert_eq!(kind(&newbie.community("post", json!({ "channel": channel, "content": "hello, I'm new" })).await), "posted");

    // Banned, and back with another DID holding the same Twitch account: the
    // moderators are told, in a report, and decide (WYV-89).
    admin.community("ban", json!({ "did": member.did(), "reason": "spam" })).await;
    state.community.store.set_member_accounts(&again.did(), std::slice::from_ref(&twitch), 2).unwrap();
    let (banned, _, _) = state.community.store.banned_holding(&[twitch], wyvrn_service::now()).unwrap().unwrap();
    assert_eq!(banned, member.did());
    state.community.ban_holders(&banned, wyvrn_service::now()).unwrap();
    assert!(state.community.store.member(&again.did()).unwrap().is_some(), "not removed");
    assert!(state.community.store.banned(&again.did(), wyvrn_service::now()).unwrap().is_none(), "not banned on a match alone");
    let reports = state.community.store.reports(false).unwrap();
    assert!(reports.iter().any(|r| r.member.as_deref() == Some(again.did().as_str()) && r.reason == "ban-evasion"));
}

#[tokio::test]
async fn a_ban_tells_the_moderators_of_another_did_already_in_and_of_accounts_linked_after_it() {
    let server = start_server("").await;
    let (admin, troll, alt, later) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &troll, &alt, &later]);
    for peer in [&troll, &alt, &later] {
        peer.community("join", json!({})).await;
    }
    let store = &server.state.community.store;
    let twitch = ("https://twitch.tv".to_string(), "4242".to_string());
    let bsky = ("https://bsky.app".to_string(), "troll.bsky.social".to_string());
    store.set_member_accounts(&troll.did(), std::slice::from_ref(&twitch), 1).unwrap();
    // In before the ban, with the same account: banned with it.
    store.set_member_accounts(&alt.did(), std::slice::from_ref(&twitch), 1).unwrap();
    store.set_member_accounts(&later.did(), std::slice::from_ref(&bsky), 1).unwrap();
    admin.community("ban", json!({ "did": troll.did(), "reason": "spam" })).await;
    let now = wyvrn_service::now();
    let reported = |did: String| store.reports(false).unwrap().iter().filter(|r| r.member.as_deref() == Some(did.as_str()) && r.reason == "ban-evasion").count();
    // The alt already in, with the same account: reported to the moderators, not banned (WYV-89).
    assert!(store.banned(&alt.did(), now).unwrap().is_none());
    assert!(store.member(&alt.did()).unwrap().is_some());
    assert_eq!(reported(alt.did()), 1, "the alt already in");
    assert_eq!(reported(later.did()), 0, "not an account the ban knew of");
    // The banned person's address proves another account since: the ban knows it,
    // and whoever here holds it is reported.
    assert!(server.state.community.banned_now_hold(&troll.did(), std::slice::from_ref(&bsky), now).unwrap().is_some());
    assert!(store.banned(&later.did(), now).unwrap().is_none());
    assert_eq!(reported(later.did()), 1);
    assert!(server.state.community.banned_now_hold(&troll.did(), &[bsky], now).unwrap().is_none(), "nothing new the second time");
    // Looked at again, an open report isn't made twice.
    server.state.community.ban_holders(&troll.did(), now).unwrap();
    assert_eq!(reported(alt.did()), 1);
}

#[tokio::test]
async fn a_bot_says_its_commands_takes_them_through_the_community_and_answers_with_buttons() {
    let server = start_server("").await;
    let (admin, member, bot) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member, &bot]);
    member.community("join", json!({})).await;
    bot.community("join", json!({})).await;
    let channel = open_channel(&admin, "general").await;
    let commands = json!([{ "name": "roll", "description": "Roll a die", "options": [{ "name": "sides", "type": "number", "required": true }] }]);
    bot.agent
        .send(&bot.server, &json!({ "type": "https://didcomm.org/user-profile/1.0/profile", "body": { "profile": { "displayName": "Dicebot", "bot": true, "commands": commands } } }))
        .await
        .unwrap();
    let bot_id = server.id(&bot);
    let listed_as = |key: &'static str| {
        let (member, bot_id) = (&member, bot_id.clone());
        async move {
            let mut listed = Value::Null;
            for _ in 0..50 {
                let members = member.community("members-request", json!({})).await;
                listed = members["body"]["members"].as_array().unwrap().iter().find(|m| m["member"] == bot_id.as_str()).cloned().unwrap_or_default();
                if listed["profile"][key] == true {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            listed
        }
    };
    // Saying it is a bot isn't being one: it waits for someone who may manage roles (WYV-89).
    let pending = listed_as("bot_pending").await;
    assert_eq!(pending["profile"]["bot_pending"], true, "{pending}");
    assert!(pending["profile"].get("commands").is_none());
    assert_eq!(member.community("bot-invoke", json!({ "member": bot_id, "channel": channel, "command": "roll" })).await["body"]["code"], "e.p.msg.unknown-bot");
    assert_eq!(member.community("approve-bot", json!({ "member": bot_id, "approved": true })).await["body"]["code"], "e.p.trust.not-authorized");
    let approved = admin.community("approve-bot", json!({ "member": bot_id, "approved": true })).await;
    assert_eq!(kind(&approved), "members", "{approved}");
    let listed = listed_as("bot").await;
    assert_eq!(listed["profile"]["commands"][0]["name"], "roll", "{listed}");

    // A command the bot has, where the member may post: passed on, with who and where.
    assert_eq!(member.community("bot-invoke", json!({ "member": bot_id, "channel": channel, "command": "fly" })).await["body"]["code"], "e.p.msg.unknown-command");
    assert_eq!(member.community("bot-invoke", json!({ "member": bot_id, "channel": channel, "command": "roll" })).await["body"]["code"], "e.p.msg.invalid-command");
    let sent = member.community("bot-invoke", json!({ "member": bot_id, "channel": channel, "command": "roll", "options": { "sides": 20, "extra": "dropped" } })).await;
    assert_eq!(kind(&sent), "bot-sent", "{sent}");
    let invoked = bot.next_of("https://wyvrn.app/bot-commands/1.0/invoke").await;
    assert_eq!(invoked["body"]["options"], json!({ "sides": 20 }));
    assert_eq!(invoked["body"]["invoker"], server.id(&member), "named by member id, never by DID");
    assert!(!invoked.to_string().contains(&member.did()));

    // It answers by posting, with buttons; a member's post can't have them.
    let posted = bot.community("post", json!({ "channel": channel, "id": "r1", "content": "You rolled 17", "buttons": [{ "id": "again", "label": "Roll again" }] })).await;
    assert_eq!(kind(&posted), "posted");
    member.community("post", json!({ "channel": channel, "id": "m1", "content": "nice", "buttons": [{ "id": "x", "label": "Press me" }] })).await;
    let history = member.community("history-request", json!({ "channel": channel })).await;
    let by_id = |id: &str| history["body"]["messages"].as_array().unwrap().iter().find(|m| m["id"] == id).cloned().unwrap();
    assert_eq!(by_id("r1")["buttons"][0]["label"], "Roll again");
    assert!(by_id("m1").get("buttons").is_none());
    assert_eq!(member.community("bot-press", json!({ "to": { "id": "r1" }, "button": "nope" })).await["body"]["code"], "e.p.msg.unknown-button");
    assert_eq!(kind(&member.community("bot-press", json!({ "to": { "id": "r1" }, "button": "again" })).await), "bot-sent");
    let pressed = bot.next_of("https://wyvrn.app/bot-commands/1.0/press").await;
    assert_eq!((pressed["body"]["post"].as_str(), pressed["body"]["button"].as_str()), (Some("r1"), Some("again")));
}

#[tokio::test]
async fn a_ban_is_lifted_by_any_who_may_ban_a_banned_did_isnt_let_back_in_sideways_and_reports_are_kept_few() {
    let server = start_server("").await;
    let (owner, admin, other_admin, member, bob) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &admin, &other_admin, &member, &bob]);
    let channel = open_channel(&owner, "general").await;
    for peer in [&owner, &admin, &other_admin, &member, &bob] {
        peer.community("join", json!({})).await;
    }
    owner.community("set-member", json!({ "did": admin.did(), "role": "admin" })).await;
    owner.community("set-member", json!({ "did": other_admin.did(), "role": "admin" })).await;

    // Banned by an admin: not let back in as a member sideways (WYV-50).
    assert_eq!(kind(&admin.community("ban", json!({ "did": member.did(), "reason": "spam" })).await), "bans");
    assert_eq!(owner.community("set-member", json!({ "did": member.did(), "role": "member" })).await["body"]["code"], "e.p.msg.banned");
    // Lifted by anyone who may ban, whoever banned: a ban is often handed on to
    // another moderator to settle (the owner's decision, 2026-11-23).
    assert_eq!(kind(&other_admin.community("unban", json!({ "did": member.did() })).await), "bans");
    assert_eq!(kind(&admin.community("ban", json!({ "did": member.did() })).await), "bans");
    assert_eq!(kind(&owner.community("unban", json!({ "did": member.did() })).await), "bans");
    // Not by a member who may not ban.
    assert_eq!(kind(&admin.community("ban", json!({ "did": member.did() })).await), "bans");
    assert_eq!(bob.community("unban", json!({ "did": member.did() })).await["body"]["code"], "e.p.trust.not-authorized");
    assert_eq!(kind(&owner.community("unban", json!({ "did": member.did() })).await), "bans");

    // Five reports in ten minutes, then a wait. Each moderator is sent the new one alone.
    for n in 0..6 {
        bob.community("post", json!({ "channel": channel, "id": format!("p{n}"), "content": format!("post {n}") })).await;
    }
    for n in 0..5 {
        assert_eq!(kind(&owner.community("report", json!({ "post": format!("p{n}"), "reason": "spam" })).await), "report-received");
    }
    assert_eq!(owner.community("report", json!({ "post": "p5", "reason": "spam" })).await["body"]["code"], "e.p.msg.too-many-reports");
    for n in 1..=5 {
        let told = admin.next_of(&format!("{C}reports")).await;
        assert_eq!(told["body"]["reports"].as_array().map(Vec::len), Some(1), "{told}");
        assert_eq!(told["body"]["open"], n);
    }
}

#[tokio::test]
async fn a_community_may_let_in_only_someone_with_a_verified_public_address() {
    let server = start_server("admission = \"open\"").await;
    let (owner, newcomer) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner]);
    owner.community("join", json!({})).await;
    // Off: anyone is let in, as admission says.
    let set = owner.community("set-admission", json!({ "requires_address": true })).await;
    assert_eq!(set["body"]["requires_address"], true, "{set}");
    // On: a did:peer that names no address isn't (WYV-62).
    let refused = newcomer.community("join", json!({})).await;
    assert_eq!(refused["body"]["code"], "e.p.msg.address-required", "{refused}");
    // address_hosts (community/1.0): up to 20 host names, said while set, [] clears it.
    let hosts = owner.community("set-admission", json!({ "address_hosts": ["ID.wyvrn.app", "example.com%3A8443"] })).await;
    assert_eq!(hosts["body"]["address_hosts"], json!(["id.wyvrn.app", "example.com%3a8443"]), "{hosts}");
    let too_many: Vec<String> = (0..21).map(|n| format!("h{n}.example.org")).collect();
    assert_eq!(owner.community("set-admission", json!({ "address_hosts": too_many })).await["body"]["code"], "e.p.msg.invalid-admission");
    assert_eq!(owner.community("set-admission", json!({ "address_hosts": ["not a host"] })).await["body"]["code"], "e.p.msg.invalid-admission");
    let cleared = owner.community("set-admission", json!({ "address_hosts": [] })).await;
    assert!(cleared["body"].get("address_hosts").is_none(), "{cleared}");
    owner.community("set-admission", json!({ "requires_address": false })).await;
    assert_eq!(kind(&newcomer.community("join", json!({})).await), "community");
}

#[test]
fn an_address_counts_at_a_listed_host_only_as_a_did_webvh_there_exactly() {
    use wyvrn_community::community::Community;
    let hosts = vec!["id.wyvrn.app".to_string(), "example.com%3A8443".to_string()];
    assert!(Community::address_at_listed_host("did:webvh:QmScid:id.wyvrn.app:frosty", &hosts));
    assert!(Community::address_at_listed_host("did:webvh:QmScid:ID.WYVRN.APP", &hosts), "without case");
    assert!(Community::address_at_listed_host("did:webvh:QmScid:example.com%3A8443:u:a", &hosts), "a port, as %3A");
    assert!(!Community::address_at_listed_host("did:web:id.wyvrn.app:frosty", &hosts), "a did:web doesn't count");
    assert!(!Community::address_at_listed_host("did:webvh:QmScid:evil.id.wyvrn.app", &hosts), "a subdomain isn't the host");
    assert!(!Community::address_at_listed_host("did:webvh:QmScid:example.com", &hosts), "another port isn't");
    assert!(Community::address_at_listed_host("did:web:anything.example", &[]), "none listed: any");
}

#[test]
fn a_did_moves_once_and_a_second_different_move_from_it_is_not_taken() {
    let store = Store::in_memory().unwrap();
    let (old, new, thief) = ("did:peer:2.old", "did:peer:2.new", "did:peer:2.thief");
    store.set_member(old, wyvrn_community::store::Role::Member, 1).unwrap();
    store.rotate(old, new, 2).unwrap();
    // Whoever still holds the old keys says it moved elsewhere too (WYV-27).
    store.rotate(old, thief, 3).unwrap();
    assert_eq!(store.current_did(old).unwrap(), new);
    assert!(store.member(thief).unwrap().is_none());
    // The same move again changes nothing.
    store.rotate(old, new, 4).unwrap();
    assert_eq!(store.current_did(old).unwrap(), new);
}

#[tokio::test]
async fn member_ids_that_became_one_are_told_in_community_as_merged() {
    let server = start_server("").await;
    let admin = Peer::start(&server).await;
    server.admit(&[&admin]);
    let store = &server.state.community.store;
    let did = admin.agent.did().to_string();
    let before = admin.community("join", json!({})).await;
    assert!(before["body"].get("merged").is_none(), "{before}");
    let own_id = before["body"]["you"].as_str().unwrap().to_string();
    // Someone known here before them (an imported author, shown already) turns
    // out to be them: the older member id is theirs from now on.
    let earlier = store.member_id("did:example:earlier", 1).unwrap();
    store.rotate("did:example:earlier", &did, 2_000_000_000).unwrap();
    let after = admin.community("join", json!({})).await;
    assert_eq!(after["body"]["you"], earlier.as_str());
    assert_eq!(after["body"]["merged"], json!([{ "was": own_id, "member": earlier, "at": 2_000_000_000 }]));
}

#[tokio::test]
async fn imported_history_is_passed_over_once_not_looked_through_at_every_delivery() {
    use wyvrn_community::discord_history::{self as history, Context, Source};
    let server = start_server("").await;
    let admin = Peer::start(&server).await;
    server.admit(&[&admin]);
    let channel = open_channel(&admin, "general").await;
    let store = &server.state.community.store;
    let did = admin.agent.did().to_string();
    store.set_joined(&did, true).unwrap();
    admin.community("post", json!({ "channel": channel, "id": "p1", "content": "one" })).await;
    server::deliver_pending(&server.state).await.unwrap();
    assert_eq!(store.member(&did).unwrap().unwrap().delivered, store.latest_serial().unwrap());

    // A Discord channel's history brought in after: posts with nothing in them to send.
    let dir = std::env::temp_dir().join(format!("imported-pass-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let messages: Vec<Value> = (1..=5)
        .map(|n| {
            json!({
                "id": (100 + n).to_string(), "type": "Default", "timestamp": format!("2021-01-01T00:00:0{n}+00:00"), "isPinned": false,
                "content": format!("old {n}"), "author": { "id": "111", "name": "ann", "isBot": false, "roles": [] },
                "attachments": [], "embeds": [], "stickers": [], "mentions": [], "inlineEmojis": [], "reactions": []
            })
        })
        .collect();
    let path = dir.join("G - general [9].json");
    let text = json!({ "guild": { "id": "1", "name": "G" }, "channel": { "id": "9", "type": "GuildTextChat", "name": "general" }, "messages": messages, "messageCount": 5 });
    std::fs::write(&path, text.to_string()).unwrap();
    let ctx = Context { folder: &dir, files: None, channel_names: Default::default(), roles: Default::default(), expressions: Default::default(), users: Default::default(), now: 2_000_000_000 };
    let target = store.channel(&channel).unwrap().unwrap();
    history::write(store, &Source::open(&path).unwrap(), &target, &ctx, |_, _| {}).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let latest = store.latest_serial().unwrap();
    assert!(store.member(&did).unwrap().unwrap().delivered < latest);
    assert!(store.posts_after(store.member(&did).unwrap().unwrap().delivered, latest, 100).unwrap().is_empty());

    // One pass takes them past it, so nothing is owed and it isn't looked for again.
    server::deliver_pending(&server.state).await.unwrap();
    assert_eq!(store.member(&did).unwrap().unwrap().delivered, latest);
    assert!(!server::deliveries_owed(&server.state).unwrap());
    // And what is posted after still reaches them.
    admin.community("post", json!({ "channel": channel, "id": "p2", "content": "two" })).await;
    server::deliver_pending(&server.state).await.unwrap();
    assert_eq!(store.member(&did).unwrap().unwrap().delivered, store.latest_serial().unwrap());
}

#[tokio::test]
async fn a_member_nobody_takes_mail_for_is_passed_over_until_they_write() {
    let server = start_server("").await;
    let admin = Peer::start(&server).await;
    server.admit(&[&admin]);
    let channel = open_channel(&admin, "general").await;
    // A member whose mediator holds no mailbox for them (coordinate-mediation 3.1).
    // Peers here are on this machine: the agent POSTs to public addresses only, unless told (LIB-4).
    didcomm_agent::allow_private_hosts();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let holds = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let app = Router::new()
        .route(
            "/",
            post(|State((asked, holds)): State<(Arc<std::sync::atomic::AtomicUsize>, Arc<std::sync::atomic::AtomicBool>)>| async move {
                asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if holds.load(std::sync::atomic::Ordering::SeqCst) {
                    return (axum::http::StatusCode::ACCEPTED, "");
                }
                (axum::http::StatusCode::NOT_FOUND, "This mediator holds no mailbox for the recipient.")
            }),
        )
        .with_state((asked.clone(), holds.clone()));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let gone = Identity::generate().unwrap();
    let gone_did = gone.did(&url).unwrap();
    let store = &server.state.community.store;
    store.set_member(&gone_did, wyvrn_community::store::Role::Member, 1).unwrap();
    store.set_joined(&gone_did, true).unwrap();

    admin.community("post", json!({ "channel": channel, "id": "p1", "content": "one" })).await;
    server::deliver_pending(&server.state).await.unwrap();
    let held = store.undelivered().unwrap()[&gone_did].clone();
    assert!(held.gone, "{held:?}");
    // (The server's own pass, woken by the post, may still be on its way.)
    tokio::time::sleep(Duration::from_millis(300)).await;
    let tried = asked.load(std::sync::atomic::Ordering::SeqCst);
    assert!(tried >= 1);
    // Passed over from then on, and no reason for a host to open the community.
    admin.community("post", json!({ "channel": channel, "id": "p2", "content": "two" })).await;
    for _ in 0..3 {
        server::deliver_pending(&server.state).await.unwrap();
    }
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), tried);
    assert!(!server::deliveries_owed(&server.state).unwrap());

    // They write, from an app that has its mail somewhere again: they are there,
    // and sent what they missed.
    holds.store(true, std::sync::atomic::Ordering::SeqCst);
    let agent = Agent::with_did(gone, &gone_did);
    let _ = agent.send(&server.did, &json!({ "type": format!("{C}members-request"), "body": {} })).await;
    let latest = store.latest_serial().unwrap();
    for _ in 0..50 {
        if store.member(&gone_did).unwrap().unwrap().delivered == latest {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(store.member(&gone_did).unwrap().unwrap().delivered, latest);
    assert!(!store.undelivered().unwrap().contains_key(&gone_did));
}

#[test]
fn an_account_back_at_a_did_it_left_is_listened_to_there_again() {
    let store = Store::in_memory().unwrap();
    let (first, second) = ("did:peer:2.first", "did:peer:2.second");
    store.set_member(first, wyvrn_community::store::Role::Member, 1).unwrap();
    store.rotate(first, second, 2).unwrap();
    assert!(store.is_superseded(first).unwrap());
    // The DID it is at signs the move back (wyvrn-chat: "An account can come back to
    // a DID it left").
    assert!(store.rotate(second, first, 3).unwrap());
    assert_eq!(store.current_did(first).unwrap(), first);
    assert_eq!(store.current_did(second).unwrap(), first);
    assert!(!store.is_superseded(first).unwrap());
    assert!(store.is_superseded(second).unwrap());
    assert!(store.member(first).unwrap().is_some());
    assert!(store.member(second).unwrap().is_none());
    // And may leave it again, for somewhere new.
    store.rotate(first, "did:peer:2.third", 4).unwrap();
    assert_eq!(store.current_did(second).unwrap(), "did:peer:2.third");
}

#[tokio::test]
async fn a_member_whose_did_changed_twice_is_followed_by_moves_signed_straight_to_where_they_are() {
    use didcomm_crypto_askar::{AskarCryptoService, AskarSigningKey};
    let server = start_server("admission = \"open\"").await;
    let admin = Peer::start(&server).await;
    server.admit(&[&admin]);
    // One account, three DIDs one after another: the same device key in each.
    let me = Identity::generate().unwrap();
    let again = || Identity::from_json(&me.to_json().unwrap()).unwrap();
    let (a, b, c) = (Peer::start_long(&server, again(), 0).await, Peer::start_long(&server, again(), 0).await, Peer::start_long(&server, again(), 0).await);
    assert_eq!(kind(&a.community("join", json!({})).await), "community");
    let id = server.id(&a);
    let move_from = |prior: String, new: String| {
        let key = AskarSigningKey::new(format!("{prior}#key-1"), me.verification_key().clone());
        async move { didcomm_core::rotation::build_from_prior(&AskarCryptoService, &prior, &new, &key, wyvrn_service::now()).await.unwrap() }
    };
    let carrying = |from_prior: String| json!({ "type": format!("{C}join"), "from_prior": from_prior, "body": {}, "return_route": "all" });
    // The server hears of the first change.
    b.agent.send(&server.did, &carrying(move_from(a.did(), b.did()).await)).await.unwrap();
    assert_eq!(server.state.community.store.current_did(&a.did()).unwrap(), b.did());

    // After the second, the app signs a move from every DID it has been straight to
    // the one it is at, oldest first: A → C (the server has A as B, which it has not
    // heard move yet), then B → C. Both are taken; the first, as B's move.
    let told = c.agent.send(&server.did, &carrying(move_from(a.did(), c.did()).await)).await.unwrap().unwrap().message;
    assert_eq!(kind(&told), "community", "{told}");
    assert_eq!(server.state.community.store.current_did(&a.did()).unwrap(), c.did());
    assert_eq!(server.state.community.store.current_did(&b.did()).unwrap(), c.did());
    c.agent.send(&server.did, &carrying(move_from(b.did(), c.did()).await)).await.unwrap();
    assert_eq!(server.state.community.store.current_did(&b.did()).unwrap(), c.did());
    assert_eq!(server.id(&c), id);
    assert!(server.state.community.store.member(&b.did()).unwrap().is_none());
    assert!(server.state.community.store.member(&c.did()).unwrap().is_some());

    // (Someone holding only an old DID's keys, not the current one's -- a device
    // removed at the first change -- is not: wyvrn_service::from_prior's tests.)
}

#[test]
fn an_event_receiver_pauses_while_its_maker_is_banned_or_gone_and_follows_them_when_they_move() {
    receiver_pauses_and_moves(Store::in_memory().unwrap());
}

#[test]
fn an_event_receiver_pauses_and_moves_in_mysql_too() {
    let Some(url) = std::env::var("WYVRN_TEST_DATABASE_URL").ok().filter(|url| !url.is_empty()) else { return };
    let server = url.trim_end_matches('/');
    let database = format!("wyvrn_test_receivers_{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
    {
        let mut admin = mysql::Conn::new(mysql::Opts::from_url(server).unwrap()).unwrap();
        mysql::prelude::Queryable::query_drop(&mut admin, format!("CREATE DATABASE {database}")).unwrap();
    }
    receiver_pauses_and_moves(Store::open(&wyvrn_service::db::Location::MySql(format!("{server}/{database}"))).unwrap());
}

fn receiver_pauses_and_moves(store: Store) {
    let community = Community::new(store, Default::default(), None).unwrap();
    let store = &community.store;
    let maker = "did:peer:2.maker";
    store.set_member(maker, wyvrn_community::store::Role::Member, 1).unwrap();
    store.add_channel("c1", "theirs", "", maker, 1).unwrap();
    let channel = store.channel("c1").unwrap().unwrap();
    let hook = wyvrn_community::store::EventHook {
        id: "h1".into(),
        url: "https://example.com/events".into(),
        secret: "whsec_x".into(),
        events: vec!["post.created".into(), "member.joined".into()],
        channel: None,
        created_by: maker.into(),
        created_at: 1,
        failures: 0,
        off_at: None,
    };
    store.save_event_hook(&hook).unwrap();
    let queued = || store.due_events(i64::MAX, 100).unwrap().len();
    community.emit_event("member.joined", None, json!({}), 2);
    community.emit_event("post.created", Some(&channel), json!({}), 2);
    assert_eq!(queued(), 2);

    // Banned (WYV-99): nothing more, not even from the channel they opened.
    store.ban(&wyvrn_community::store::Ban { did: maker.into(), name: None, by: "did:peer:2.mod".into(), at: 3, until: None, reason: None }).unwrap();
    community.emit_event("member.joined", None, json!({}), 4);
    community.emit_event("post.created", Some(&channel), json!({}), 4);
    assert_eq!(queued(), 2);
    store.unban(maker).unwrap();

    // Gone: the same.
    store.remove_member(maker).unwrap();
    community.emit_event("member.joined", None, json!({}), 5);
    assert_eq!(queued(), 2);
    store.set_member(maker, wyvrn_community::store::Role::Member, 6).unwrap();

    // Moved to a new DID (WYV-115): the receiver and the channel go with them, and
    // a bot's standing (every UPDATE OR IGNORE held to MySQL's lengths, WYV-60).
    store.set_bot(maker, Some(&json!([])), 6).unwrap();
    store.set_bot_approved(maker, Some("did:peer:2.mod"), 6).unwrap();
    store.rotate(maker, "did:peer:2.maker-new", 7).unwrap();
    assert!(store.bot_approved("did:peer:2.maker-new").unwrap());
    assert!(store.bot_asked("did:peer:2.maker-new").unwrap().is_some());
    assert_eq!(store.event_hook("h1").unwrap().unwrap().created_by, "did:peer:2.maker-new");
    assert_eq!(store.channel("c1").unwrap().unwrap().created_by, "did:peer:2.maker-new");
    community.emit_event("member.joined", None, json!({}), 8);
    assert_eq!(queued(), 3);
}

#[test]
fn an_announcement_follower_pauses_while_its_maker_is_banned_or_gone_and_follows_them_when_they_move() {
    follower_pauses_and_moves(Store::in_memory().unwrap());
}

#[test]
fn an_announcement_follower_pauses_and_moves_in_mysql_too() {
    let Some(url) = std::env::var("WYVRN_TEST_DATABASE_URL").ok().filter(|url| !url.is_empty()) else { return };
    let server = url.trim_end_matches('/');
    let database = format!("wyvrn_test_followers_{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
    {
        let mut admin = mysql::Conn::new(mysql::Opts::from_url(server).unwrap()).unwrap();
        mysql::prelude::Queryable::query_drop(&mut admin, format!("CREATE DATABASE {database}")).unwrap();
    }
    follower_pauses_and_moves(Store::open(&wyvrn_service::db::Location::MySql(format!("{server}/{database}"))).unwrap());
}

/// As an event receiver does (WYV-99), an announcement follower pauses while
/// whoever added it is banned or gone, and moves with them (WYV-125).
fn follower_pauses_and_moves(store: Store) {
    use wyvrn_community::store::{Follower, Role};
    let community = Community::new(store, Default::default(), None).unwrap();
    let store = &community.store;
    let (admin, maker) = ("did:peer:2.admin", "did:peer:2.maker");
    store.set_member(admin, Role::Admin, 1).unwrap();
    store.set_member(maker, Role::Member, 1).unwrap();
    store.add_channel("news", "news", "", admin, 1).unwrap();
    store.set_announcement("news", true).unwrap();
    store
        .save_follower(&Follower {
            id: "f1".into(),
            channel: "news".into(),
            kind: "service".into(),
            target: "https://example.com/announcements".into(),
            name: "Theirs".into(),
            secret: None,
            created_by: maker.into(),
            created_at: 1,
            failures: 0,
            off_at: None,
        })
        .unwrap();
    let author = store.member(admin).unwrap().unwrap();
    let publish = |id: &str, now: i64| {
        store.add_post("news", id, "news!", &author, None, None, now).unwrap();
        let message = json!({ "type": "https://wyvrn.app/community/1.0/publish", "id": format!("m-{id}"), "body": { "channel": "news", "post": id } });
        community.publish(&author, &message, now).unwrap();
    };
    let queued = || store.due_announcements(i64::MAX, 100).unwrap().len();
    publish("p1", 2);
    assert_eq!(queued(), 1);

    // Banned: nothing more is queued for it.
    store.ban(&wyvrn_community::store::Ban { did: maker.into(), name: None, by: admin.into(), at: 3, until: None, reason: None }).unwrap();
    publish("p2", 4);
    assert_eq!(queued(), 1);
    store.unban(maker).unwrap();

    // Gone: the same.
    store.remove_member(maker).unwrap();
    publish("p3", 5);
    assert_eq!(queued(), 1);
    store.set_member(maker, Role::Member, 6).unwrap();

    // Moved to a new DID: it goes with them, and works again.
    store.rotate(maker, "did:peer:2.maker-new", 7).unwrap();
    assert_eq!(store.follower("f1").unwrap().unwrap().created_by, "did:peer:2.maker-new");
    publish("p4", 8);
    assert_eq!(queued(), 2);
}

/// A linked-account credential for the Bluesky account `did:plc:<n>`, about
/// `address`, referring to the picture `picture` (as wyvrn-verify issues them),
/// signed by [`ISSUER`].
async fn bluesky_credential(address: &str, n: usize, picture: &[u8]) -> Value {
    use affinidi_data_integrity::{DataIntegrityProof, SignOptions};
    use wyvrn_hosted_did::linked::{digest_name, digest_sri, sha384};
    let url = format!("https://verify.example/pictures/{}.webp", digest_name(&sha384(picture)));
    let mut value = json!({
        "@context": ["https://www.w3.org/ns/credentials/v2", "https://wyvrn.app/ns/linked-account/v1"],
        "id": format!("urn:uuid:00000000-0000-4000-8000-{n:012}"),
        "type": ["VerifiableCredential", "LinkedAccountCredential"],
        "issuer": ISSUER,
        "validFrom": "2026-01-01T00:00:00Z",
        "credentialSubject": { "id": address, "account": { "type": "OnlineAccount", "accountServiceHomepage": "https://bsky.app", "accountName": format!("did:plc:{n}"),
            "wyvrn": { "handle": format!("ann{n}.bsky.social"), "displayName": "Ann", "image": url, "followers": 40 + n } } },
        "relatedResource": [{ "id": url, "mediaType": "image/webp", "digestSRI": digest_sri(picture) }],
    });
    let signer = wyvrn_hosted_did::write::signing_secret(ISSUER_JWK, Some(&format!("{ISSUER}#key-1"))).unwrap();
    let contexts = value["@context"].as_array().unwrap().iter().map(|c| c.as_str().unwrap().to_string()).collect();
    let proof = DataIntegrityProof::sign(&value, &signer, SignOptions::new().with_proof_purpose("assertionMethod").with_context(contexts)).await.unwrap();
    value["proof"] = serde_json::to_value(proof).unwrap();
    value
}

/// The member list carries a summary of each linked account the server checked,
/// with its picture served here by its digest; the credentials themselves come
/// only with one member's whole entry. Twelve of the largest fit what is kept.
#[tokio::test]
async fn the_member_list_carries_summaries_of_checked_linked_accounts_and_a_card_the_credentials() {
    use wyvrn_hosted_did::linked::{digest_name, sha384};
    let (server, admin) = server_with_imported_post().await;
    let member = Peer::start(&server).await;
    server.state.community.store.admit(&member.did(), wyvrn_community::store::Role::Member, 1).unwrap();
    member.community("join", json!({})).await;
    let address = "did:webvh:abc:ann.example";
    let webp = |fill: u8| {
        let mut bytes = b"RIFF\0\0\0\0WEBPVP8 ".to_vec();
        bytes.extend(std::iter::repeat_n(fill, 2000));
        bytes
    };
    let mut credentials = Vec::new();
    for n in 0..12 {
        credentials.push(bluesky_credential(address, n, &webp(n as u8)).await);
    }
    // One changed since it was signed: kept with the rest, but no summary.
    credentials[11]["credentialSubject"]["account"]["wyvrn"]["followers"] = json!(1_000_000);
    assert!(json!(credentials).to_string().len() <= wyvrn_community::member_ids::MAX_LINKED_BYTES);
    keep_profile(&server, &member.did(), address, &credentials);
    // Its picture as the profile brought it (linked_summary.rs), and the second's.
    server.state.community.store.set_member_linked_pictures(&member.did(), &[(digest_name(&sha384(&webp(0))), "image/webp".into(), webp(0))]).unwrap();
    wyvrn_community::server::consider_profile(server.state.clone(), member.did(), address.into(), credentials.clone()).await;

    let id = server.id(&member);
    let whole = admin.community("members-request", json!({})).await;
    let entry = whole["body"]["members"].as_array().unwrap().iter().find(|m| m["member"] == id.as_str()).unwrap().clone();
    let summaries = entry["profile"]["linkedAccountSummaries"].as_array().unwrap();
    assert_eq!(summaries.len(), 11, "the changed one isn't checked: {entry}");
    assert!(entry["profile"].get("linkedAccounts").is_none(), "no credentials in the list");
    assert_eq!(summaries[0]["platform"], "bluesky");
    assert_eq!(summaries[0]["handle"], "ann0.bsky.social");
    assert_eq!(summaries[0]["displayName"], "Ann");
    assert_eq!(summaries[0]["followers"], 40);
    assert_eq!(summaries[0]["credential"], "urn:uuid:00000000-0000-4000-8000-000000000000");
    assert!(summaries[0]["checkedAt"].as_i64().unwrap() > 1_700_000_000);
    let picture = summaries[0]["picture"].as_str().unwrap();
    assert!(picture.ends_with(&format!("/m/{id}/linked/{}", digest_name(&sha384(&webp(0))))), "{picture}");
    assert!(summaries[1].get("picture").is_none(), "its picture never came");
    // Served, as the member's other pictures are.
    let path = picture.split_once("/m/").unwrap().1;
    let served = reqwest::get(format!("{}m/{path}", server.url)).await.unwrap();
    assert_eq!(served.headers()["content-type"], "image/webp");
    assert_eq!(served.bytes().await.unwrap().as_ref(), webp(0).as_slice());
    // Brief entries have none of it; the card's entry has the credentials too.
    let brief = admin.community("members-request", json!({ "brief": true, "ids": [id] })).await;
    assert!(brief["body"]["members"][0]["profile"].get("linkedAccountSummaries").is_none());
    let card = admin.community("member-request", json!({ "member": id })).await;
    assert_eq!(card["body"]["member"]["profile"]["linkedAccounts"].as_array().unwrap().len(), 12);
    assert_eq!(card["body"]["member"]["profile"]["linkedAccountSummaries"].as_array().unwrap().len(), 11);
}

#[tokio::test]
async fn a_member_whose_did_peer_4_is_longer_than_any_key_joins_posts_is_given_a_role_moves_and_is_sent_to_by_it() {
    use didcomm_crypto_askar::{AskarCryptoService, AskarSigningKey};
    let server = start_server("").await;
    let admin = Peer::start(&server).await;
    let first = Identity::generate().unwrap();
    let signer = Identity::from_json(&first.to_json().unwrap()).unwrap();
    let long = Peer::start_long(&server, first, 5_000).await;
    server.admit(&[&admin, &long]);
    let channel = open_channel(&admin, "general").await;
    admin.community("join", json!({})).await;
    let joined = long.community("join", json!({})).await;
    assert_eq!(kind(&joined), "community", "{joined}");
    let id = server.id(&long);

    // It posts, and what is posted reaches it, sent to its DID as it is.
    let posted = long.community("post", json!({ "channel": channel, "id": "p1", "content": "hello" })).await;
    assert_eq!(kind(&posted), "posted", "{posted}");
    for peer in [&admin, &long] {
        assert_eq!(peer.next_message().await["author"]["member"], id);
    }
    admin.community("post", json!({ "channel": channel, "id": "p2", "content": "welcome" })).await;
    let sent = long.next_of(&format!("{C}message")).await;
    assert_eq!(sent["to"], json!([long.did()]), "{}", &sent.to_string()[..200]);

    // Given a role by member id, and by its DID in a workflow; moderators see the DID whole.
    let made = admin.community("set-member", json!({ "member": id, "role": "moderator" })).await;
    assert_eq!(kind(&made), "members", "{made}");
    assert_eq!(server.state.community.powers(&long.did()).unwrap().older_role(), "moderator");
    admin.workflow("start", json!({ "template_id": "member-roles", "instance_id": "m1", "context": { "member": long.did() } })).await;
    let given = advance(&admin, "m1", "save", json!({ "role-admin": true })).await;
    assert_eq!(kind(&given), "complete", "{given}");
    let members = admin.community("members-request", json!({})).await;
    let entry = members["body"]["members"].as_array().unwrap().iter().find(|m| m["member"] == id.as_str()).unwrap().clone();
    assert_eq!(entry["did"], long.did());
    assert_eq!(entry["roles"], json!(["admin"]));

    // It moves to another long DID: everything goes with it, under the same member id.
    let moved = Peer::start_long(&server, Identity::generate().unwrap(), 5_500).await;
    let key = AskarSigningKey::new(format!("{}#key-1", long.did()), signer.verification_key().clone());
    let from_prior = didcomm_core::rotation::build_from_prior(&AskarCryptoService, &long.did(), &moved.did(), &key, wyvrn_service::now()).await.unwrap();
    let message = json!({ "type": format!("{C}join"), "from_prior": from_prior, "body": {}, "return_route": "all" });
    let told = moved.agent.send(&server.did, &message).await.unwrap().unwrap().message;
    assert_eq!(kind(&told), "community", "{told}");
    assert_eq!(told["body"]["my_roles"], json!(["admin"]), "{}", &told.to_string()[..300]);
    assert_eq!(server.id(&moved), id);
    assert!(server.state.community.store.member(&long.did()).unwrap().is_none());
    assert_eq!(server.state.community.store.member(&moved.did()).unwrap().unwrap().did, moved.did());
    // The DID it left is nobody's now.
    assert_eq!(long.community("post", json!({ "channel": channel, "content": "still me?" })).await["type"], PROBLEM);
    // What it posts now, and what it is sent, is under the new DID.
    assert_eq!(kind(&moved.community("post", json!({ "channel": channel, "id": "p3", "content": "moved" })).await), "posted");
    admin.community("post", json!({ "channel": channel, "id": "p4", "content": "seen you moved" })).await;
    let sent = loop {
        let got = moved.next_of(&format!("{C}message")).await;
        if got["body"]["id"] == "p4" {
            break got;
        }
    };
    assert_eq!(sent["to"], json!([moved.did()]));
}

#[tokio::test]
async fn discords_roles_and_overrides_come_with_a_claim_member_overrides_work_out_last_and_a_bot_has_a_role_of_its_own() {
    use wyvrn_community::discord_history as history;
    use wyvrn_community::store::RoleDef;
    let server = start_server("").await;
    let (owner, moderator, ann, bot) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &moderator, &ann, &bot]);
    for peer in [&moderator, &ann, &bot] {
        peer.community("join", json!({})).await;
    }
    let channel = open_channel(&owner, "fanart").await;
    let store = &server.state.community.store;
    // Artists below Moderator, Elders above it.
    let role = |id: &str, name: &str| RoleDef { id: id.into(), name: name.into(), color: None, icon: None, position: 1, permissions: Vec::new(), mentionable: false, hoist: false, self_assignable: false };
    store.save_role(&role("art", "Artists")).unwrap();
    store.save_role(&role("eld", "Elders")).unwrap();
    store.rank_roles(&["art".into(), "moderator".into(), "eld".into(), "admin".into()]).unwrap();
    store.give_role(&moderator.did(), "moderator").unwrap();
    // Ann's posts on Discord, brought in.
    let export = history::Export {
        guild: history::Named { id: "1".into(), name: "G".into() },
        channel: history::ExportChannel { id: "900".into(), kind: "GuildTextChat".into(), name: "fanart".into(), ..Default::default() },
        messages: vec![history::Message {
            id: "10".into(),
            kind: "Default".into(),
            timestamp: "2020-01-01T00:00:00+00:00".into(),
            content: "old art".into(),
            author: history::User { id: "111".into(), name: "ann".into(), ..Default::default() },
            ..Default::default()
        }],
    };
    let folder = std::env::temp_dir();
    let setting = history::Context { folder: &folder, files: None, channel_names: Default::default(), roles: Default::default(), expressions: Default::default(), users: Default::default(), now: 1 };
    history::write(store, &export, &store.channel(&channel).unwrap().unwrap(), &setting, |_, _| {}).unwrap();
    // Discord's member list, roles and channels (synthetic): Ann holds Artists and
    // Elders there, and #fanart denies her Send Messages.
    let roles = vec![
        json!({ "id": "1", "name": "@everyone", "position": 0, "permissions": "0" }),
        json!({ "id": "71", "name": "Artists", "position": 1, "permissions": "0" }),
        json!({ "id": "72", "name": "Elders", "position": 2, "permissions": "0" }),
    ];
    let channels = vec![json!({ "id": "900", "guild_id": "1", "type": 0, "name": "fanart", "position": 0, "permission_overwrites": [{ "id": "111", "type": 1, "allow": "0", "deny": "2048" }] })];
    let members = vec![json!({ "user": { "id": "111", "username": "ann" }, "roles": ["71", "72"] })];
    let report = wyvrn_community::discord_roles::import(store, &members, &roles, &channels, false, 2).unwrap();
    assert_eq!((report.roles_by_name, report.channels_matched, report.channels_by_history, report.overrides_kept), (2, 1, 1, 1), "{report:?}");
    // Kept naming the imported author: nothing yet for Ann.
    let permissions = |told: &Value| told["channels"].as_array().unwrap().iter().find(|c| c["id"] == channel.as_str()).unwrap()["permissions"].clone();
    let before = ann.community("join", json!({})).await["body"].clone();
    assert!(permissions(&before).as_array().unwrap().contains(&json!("post")), "{before}");

    // Ann asks; the moderator sees what it would give, and decides.
    store.set_claim(&wyvrn_community::claims::Claim { discord_id: "111".into(), did: ann.did(), state: "verified".into(), at: 1, decided_by: None }).unwrap();
    ann.community("claim-imported", json!({})).await;
    let seen = moderator.community("join", json!({})).await;
    assert_eq!(seen["body"]["claims"][0]["roles"], json!(["art", "eld"]), "{seen}");
    let decided = moderator.community("decide-claim", json!({ "member": server.id(&ann), "approve": true })).await;
    assert_eq!(kind(&decided), "community", "{decided}");
    let after = ann.community("join", json!({})).await["body"].clone();
    // Only the role ranked below the moderator's own; the override is hers now and
    // denies her posting there, over what her roles give.
    assert_eq!(after["my_roles"], json!(["art"]), "{after}");
    assert_eq!(after["imported_claim"]["given"], json!({ "roles": ["art"], "overrides": 1 }), "{after}");
    assert!(!permissions(&after).as_array().unwrap().contains(&json!("post")), "{after}");
    assert!(store.member_overrides_of("did:wyvrn:tmp:discord:111").unwrap().is_empty());
    let audit = store.audit_entries(None, 50, None, Some(&ann.did()), Some("member.roles")).unwrap();
    assert_eq!(audit[0].details.as_ref().unwrap()["claim"], "111");

    // The owner allows her by member id: worked out last, it allows.
    let started = owner.workflow("start", json!({ "template_id": "channel-permissions", "instance_id": "cp1", "context": { "channel": channel } })).await;
    assert!(started["body"]["ui"].to_string().contains("denies Post"), "{started}");
    let editing = advance(&owner, "cp1", "edit", json!({ "member": server.id(&ann) })).await;
    assert_eq!(editing["body"]["state"], "role", "{editing}");
    let saved = advance(&owner, "cp1", "save", json!({ "allow-post": true })).await;
    assert_eq!(saved["body"]["state"], "roles", "{saved}");
    let allowed = ann.community("join", json!({})).await["body"].clone();
    assert!(permissions(&allowed).as_array().unwrap().contains(&json!("post")), "{allowed}");
    let unknown = advance(&owner, "cp1", "edit", json!({ "member": "m-nobody" })).await;
    assert_eq!(unknown["body"]["code"], "guard_failed", "{unknown}");

    // A bot approved has a role of its own, managed, that nobody gives or deletes.
    bot.agent.send(&bot.server, &json!({ "type": "https://didcomm.org/user-profile/1.0/profile", "body": { "profile": { "displayName": "Dicebot", "bot": true, "commands": [] } } })).await.unwrap();
    for _ in 0..50 {
        if store.bot_asked(&bot.did()).unwrap().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let approved = owner.community("approve-bot", json!({ "member": server.id(&bot), "approved": true })).await;
    assert_eq!(kind(&approved), "members", "{approved}");
    let told = owner.community("join", json!({})).await["body"].clone();
    let own = told["roles"].as_array().unwrap().iter().find(|r| r.get("managed").is_some()).cloned().expect("a managed role");
    assert_eq!(own["managed"], json!({ "bot": server.id(&bot) }));
    let own_id = own["id"].as_str().unwrap().to_string();
    let picking = owner.workflow("start", json!({ "template_id": "member-roles", "instance_id": "mr1", "context": { "member": ann.did() } })).await;
    assert!(!picking["body"]["ui"].to_string().contains(&format!("role-{own_id}")), "{picking}");
    owner.workflow("start", json!({ "template_id": "roles", "instance_id": "r1" })).await;
    advance(&owner, "r1", "edit", json!({ "role": own_id })).await;
    let refused = advance(&owner, "r1", "delete", json!({})).await;
    assert_eq!(refused["body"]["code"], "guard_failed", "{refused}");
    // Named the Discord bot it was, by someone who manages roles.
    let naming = owner.workflow("start", json!({ "template_id": "member-roles", "instance_id": "mr2", "context": { "member": bot.did() } })).await;
    assert!(naming["body"]["allowed_events"].to_string().contains("discord_bot"), "{naming}");
    let named = advance(&owner, "mr2", "discord_bot", json!({ "discord_id": "4242" })).await;
    assert!(named["body"]["ui"].to_string().contains("It is that Discord bot now"), "{named}");
    assert_eq!(store.discord_account_of(&bot.did()).unwrap().as_deref(), Some("4242"));
    // Gone, its role goes with it.
    store.remove_member(&bot.did()).unwrap();
    assert!(store.role(&own_id).unwrap().is_none());
}

#[tokio::test]
async fn a_role_members_take_themselves_grants_nothing_that_moderates() {
    use wyvrn_community::store::RoleDef;
    let server = start_server("").await;
    let (owner, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &member]);
    member.community("join", json!({})).await;
    let store = &server.state.community.store;
    // Ticking it on a role that grants Administrator, or that moderates, is refused.
    owner.workflow("start", json!({ "template_id": "roles", "instance_id": "r1" })).await;
    advance(&owner, "r1", "create", json!({ "name": "Glass" })).await;
    let refused = advance(&owner, "r1", "save", json!({ "name": "Glass", "self_assignable": true, "perm-administrator": true })).await;
    assert_eq!(refused["body"]["code"], "guard_failed", "{refused}");
    let refused = advance(&owner, "r1", "save", json!({ "name": "Glass", "self_assignable": true, "perm-ban_members": true })).await;
    assert_eq!(refused["body"]["code"], "guard_failed", "{refused}");
    // Taking one on is fine; giving one so marked such a permission is not.
    let saved = advance(&owner, "r1", "save", json!({ "name": "Glass", "self_assignable": true, "perm-post": true })).await;
    assert_eq!(saved["body"]["state"], "list", "{saved}");
    let glass = store.roles().unwrap().into_iter().find(|r| r.name == "Glass").unwrap();
    assert!(glass.self_assignable);
    advance(&owner, "r1", "edit", json!({ "role": glass.id })).await;
    let refused = advance(&owner, "r1", "save", json!({ "name": "Glass", "self_assignable": true, "perm-post": true, "perm-administrator": true })).await;
    assert_eq!(refused["body"]["code"], "guard_failed", "{refused}");
    // One marked before the rule (or by hand) is neither offered nor taken.
    store.save_role(&RoleDef { permissions: vec!["administrator".into()], ..glass.clone() }).unwrap();
    member.workflow("start", json!({ "template_id": "onboarding", "instance_id": "w1" })).await;
    let picking = advance(&member, "w1", "next", json!({})).await;
    assert!(!picking["body"]["ui"].to_string().contains(&format!("role-{}", glass.id)), "{picking}");
    advance(&member, "w1", "pick", json!({ format!("role-{}", glass.id): true })).await;
    assert!(store.member_roles(&member.did()).unwrap().is_empty(), "Administrator isn't taken from the picker");
    // Without what moderates, it is taken.
    store.save_role(&RoleDef { permissions: vec!["post".into()], ..glass.clone() }).unwrap();
    advance(&member, "w1", "done", json!({})).await;
    let started = member.workflow("start", json!({ "template_id": "onboarding", "instance_id": "w2" })).await;
    let next = advance(&member, "w2", "next", json!({})).await;
    let picked = advance(&member, "w2", "pick", json!({ format!("role-{}", glass.id): true })).await;
    assert_eq!(picked["body"]["state"], "channels", "{started} {next} {picked}");
    assert_eq!(store.member_roles(&member.did()).unwrap(), vec![glass.id.clone()]);
}

/// Someone speaking as their public address: a `did:webvh` at `localhost` of the
/// keys of `identity`, its log served from where its messages arrive, naming
/// `peer` (the `did:peer:4` it was) where it was one.
async fn start_at_address(server: &Running, identity: Identity, peer: Option<&str>) -> Peer {
    didcomm_resolver_webvh::allow_private_hosts();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let url = format!("http://127.0.0.1:{port}/");
    let domain = format!("localhost%3A{port}");
    let keys: Value = serde_json::from_str(&identity.to_json().unwrap()).unwrap();
    let jwk = keys["verification_key"].to_string();
    let mut document = identity.did_document(&format!("did:webvh:{{SCID}}:{domain}:alice"), &url);
    document["alsoKnownAs"] = json!([format!("did:web:{domain}:alice")].into_iter().chain(peer.map(str::to_string)).collect::<Vec<_>>());
    let update_key = wyvrn_hosted_did::write::public_multikey(&jwk).unwrap();
    let written = wyvrn_hosted_did::write::create(&document, &jwk, &[update_key]).await.unwrap();
    let agent = Arc::new(Agent::with_did(identity, &written.did));
    let (sent, inbox) = mpsc::unbounded_channel();
    let log = format!("{}\n", written.log);
    let app = Router::new()
        .route(
            "/",
            post(|State((agent, sent)): State<(Arc<Agent>, mpsc::UnboundedSender<Value>)>, body: Bytes| async move {
                let received = agent.receive(&body).await.expect("a message this address can read");
                let _ = sent.send(received.message);
            }),
        )
        .route("/alice/did.jsonl", axum::routing::get(move || async move { log }))
        .with_state((agent.clone(), sent));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Peer { agent, server: server.did.clone(), inbox: Mutex::new(inbox) }
}

#[tokio::test]
async fn a_member_speaking_as_its_public_address_joins_posts_and_has_an_address_where_one_is_required() {
    let server = start_server("admission = \"open\"").await;
    let owner = Peer::start(&server).await;
    server.admit(&[&owner]);
    owner.community("join", json!({})).await;
    let channel = open_channel(&owner, "general").await;

    // The server says it follows a member to its address (did-hosting/1.0's correspondent).
    let queries = json!({ "type": "https://didcomm.org/discover-features/2.0/queries", "body": { "queries": [{ "feature-type": "protocol", "match": "https://wyvrn.app/did-hosting/1.0" }] } });
    let disclosed = owner.agent.request(&server.did, &queries).await.unwrap().message;
    assert_eq!(disclosed["body"]["disclosures"][0]["roles"], json!(["correspondent"]), "{disclosed}");

    // Only someone with an address is let in: a member writing as theirs has one.
    owner.community("set-admission", json!({ "requires_address": true })).await;
    let alice = start_at_address(&server, Identity::generate().unwrap(), None).await;
    assert!(alice.did().starts_with("did:webvh:"));
    let joined = alice.community("join", json!({})).await;
    assert_eq!(kind(&joined), "community", "{joined}");
    let posted = alice.community("post", json!({ "channel": channel, "id": "p1", "content": "hello from my address" })).await;
    assert_eq!(kind(&posted), "posted", "{posted}");
    let id = server.id(&alice);
    assert_eq!(owner.next_message().await["author"]["member"], id);
    // What is posted reaches it, at its address.
    owner.community("post", json!({ "channel": channel, "id": "p2", "content": "welcome" })).await;
    let sent = loop {
        let got = alice.next_of(&format!("{C}message")).await;
        if got["body"]["id"] == "p2" {
            break got;
        }
    };
    assert_eq!(sent["to"], json!([alice.did()]));

    // An address at a host the community doesn't list doesn't count.
    owner.community("set-admission", json!({ "address_hosts": ["id.wyvrn.app"] })).await;
    let bob = start_at_address(&server, Identity::generate().unwrap(), None).await;
    assert_eq!(bob.community("join", json!({})).await["body"]["code"], "e.p.msg.address-required");
}

#[tokio::test]
async fn a_member_moving_from_a_long_did_peer_4_to_its_public_address_keeps_its_roles_and_is_left_only_by_the_address() {
    use didcomm_crypto_askar::{AskarCryptoService, AskarSigningKey};
    let server = start_server("").await;
    let admin = Peer::start(&server).await;
    let first = Identity::generate().unwrap();
    let same_keys = || Identity::from_json(&first.to_json().unwrap()).unwrap();
    let signer = same_keys();
    // A multi-device account's DID: past what a DID column holds, kept by its short form.
    let long = Peer::start_long(&server, same_keys(), 5_000).await;
    server.admit(&[&admin, &long]);
    let channel = open_channel(&admin, "general").await;
    admin.community("join", json!({})).await;
    assert_eq!(kind(&long.community("join", json!({})).await), "community");
    let id = server.id(&long);
    let made = admin.community("set-member", json!({ "member": id, "role": "moderator" })).await;
    assert_eq!(kind(&made), "members", "{made}");

    // It moves to its address, which holds the same keys, as any change of DID.
    let address = start_at_address(&server, same_keys(), Some(&long.did())).await;
    let key = AskarSigningKey::new(format!("{}#key-1", long.did()), signer.verification_key().clone());
    let from_prior = didcomm_core::rotation::build_from_prior(&AskarCryptoService, &long.did(), &address.did(), &key, wyvrn_service::now()).await.unwrap();
    let message = json!({ "type": format!("{C}post"), "from_prior": from_prior, "body": { "channel": channel, "id": "p1", "content": "at my address now" }, "return_route": "all" });
    let posted = address.agent.send(&server.did, &message).await.unwrap().unwrap().message;
    assert_eq!(kind(&posted), "posted", "{posted}");
    assert_eq!(server.id(&address), id);
    assert_eq!(server.state.community.powers(&address.did()).unwrap().older_role(), "moderator");
    assert!(server.state.community.store.member(&long.did()).unwrap().is_none());
    assert_eq!(server.state.community.store.current_did(&long.did()).unwrap(), address.did());

    // The DID it left can't move it again: whoever still holds its keys is not it.
    let elsewhere = Peer::start(&server).await;
    let thief_key = AskarSigningKey::new(format!("{}#key-1", long.did()), signer.verification_key().clone());
    let away = didcomm_core::rotation::build_from_prior(&AskarCryptoService, &long.did(), &elsewhere.did(), &thief_key, wyvrn_service::now()).await.unwrap();
    let message = json!({ "type": format!("{C}join"), "from_prior": away, "body": {}, "return_route": "all" });
    elsewhere.agent.send(&server.did, &message).await.unwrap();
    assert_eq!(server.state.community.store.current_did(&long.did()).unwrap(), address.did());
    assert_eq!(server.state.community.powers(&address.did()).unwrap().older_role(), "moderator");
    assert_ne!(server.state.community.store.member(&elsewhere.did()).unwrap().map(|m| m.role), Some(wyvrn_community::store::Role::Admin));
}

/// A channel brought in from Discord whose few posts carry ~1,400 reactions by
/// ~600 imported authors (as #roles' "react for a role" posts do), some of them
/// with nothing to say but their reactions.
fn imported_reaction_heavy_channel(server: &Running, channel: &str) {
    use wyvrn_community::discord_history as history;
    let store = &server.state.community.store;
    let user = |n: usize| history::User { id: format!("{}", 500_000 + n), name: format!("user{n}"), ..Default::default() };
    let reaction = |emoji: &str, users: std::ops::Range<usize>| history::Reaction {
        emoji: history::Emoji { name: emoji.into(), ..Default::default() },
        count: users.len() as u64,
        users: users.map(user).collect(),
    };
    let post = |id: &str, content: &str, reactions: Vec<history::Reaction>| history::Message {
        id: id.into(),
        kind: "Default".into(),
        timestamp: format!("2020-11-22T20:{:02}:00+00:00", id.len()),
        content: content.into(),
        author: history::User { id: "111".into(), name: "ann".into(), ..Default::default() },
        reactions,
        ..Default::default()
    };
    let export = history::Export {
        guild: history::Named { id: "1".into(), name: "G".into() },
        channel: history::ExportChannel { id: "901".into(), kind: "GuildTextChat".into(), name: "roles".into(), ..Default::default() },
        messages: vec![
            post("1", "react for a role", vec![reaction("👍", 0..26)]),
            post("22", "", vec![reaction("🎨", 0..100), reaction("🎮", 100..200), reaction("🎵", 150..190)]),
            post("333", "", vec![reaction("🔴", 0..300), reaction("🟢", 200..400), reaction("🔵", 300..359)]),
            post("4444", "", vec![reaction("🐱", 300..610), reaction("🐶", 0..150), reaction("🦊", 500..548)]),
        ],
    };
    let folder = std::env::temp_dir();
    let setting = history::Context { folder: &folder, files: None, channel_names: Default::default(), roles: Default::default(), expressions: Default::default(), users: Default::default(), now: 1 };
    let written = history::write(store, &export, &store.channel(channel).unwrap().unwrap(), &setting, |_, _| {}).unwrap();
    assert_eq!(written.posts, 4);
    assert!(written.reactions > 1_300, "{}", written.reactions);
}

#[tokio::test]
async fn an_imported_channel_heavy_with_reactions_is_read_back_whole() {
    let server = start_server("").await;
    let (admin, member) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member]);
    member.community("join", json!({})).await;
    let channel = open_channel(&admin, "roles").await;
    imported_reaction_heavy_channel(&server, &channel);
    // The member's own, put late: not among the first anyone is sent.
    let reacted = member.ask("https://wyvrn.app/message-reactions/1.0/reactions", json!({ "to": { "id": "discord-4444" }, "emoji": ["🐱"] })).await;
    assert_eq!(kind(&reacted), "changed", "{reacted}");
    let history = member.community("history-request", json!({ "channel": channel, "limit": 50 })).await;
    assert_eq!(kind(&history), "history", "{history}");
    let messages = history["body"]["messages"].as_array().unwrap();
    // Those with nothing to say but their reactions too.
    let ids: Vec<&str> = messages.iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["discord-1", "discord-22", "discord-333", "discord-4444"], "{history}");
    assert!(history.to_string().len() < 20_000, "{} bytes", history.to_string().len());
    let me = server.id(&member);
    let cats = messages[3]["reactions"].as_array().unwrap().iter().find(|r| r["emoji"] == "🐱").unwrap().clone();
    assert_eq!(cats["count"], 311, "{cats}");
    let by = cats["by"].as_array().unwrap();
    assert_eq!(by.len(), wyvrn_community::store::REACTORS_SHOWN + 1, "the first, and theirs: {cats}");
    assert!(by.iter().any(|id| *id == json!(me)), "{cats}");
    assert!(by.iter().all(|id| !id.as_str().unwrap().starts_with("did:")), "{cats}");
    // Those brought in from Discord named beside `by` (nothing names them here: by
    // where they were), the member added after them not.
    let names = cats["names"].as_array().unwrap();
    assert_eq!(names.len(), wyvrn_community::store::REACTORS_SHOWN, "{cats}");
    assert!(names.iter().all(|name| name == "Discord"), "{cats}");
    // Not cut short: as before.
    let likes = &messages[0]["reactions"][0];
    assert_eq!((likes["count"].as_u64(), likes["by"].as_array().map(Vec::len)), (Some(20 + 6), Some(20)), "{likes}");
    // Everyone, when asked.
    let all = member.community("reactions-request", json!({ "to": { "id": "discord-4444" }, "emoji": "🐱" })).await;
    assert_eq!(kind(&all), "reactions", "{all}");
    let listed = all["body"]["reactions"].as_array().unwrap();
    assert_eq!(listed.len(), 1);
    let everyone = listed[0]["by"].as_array().unwrap();
    assert_eq!((listed[0]["count"].as_u64(), everyone.len()), (Some(311), 311));
    assert!(everyone.iter().all(|id| !id.as_str().unwrap().starts_with("did:")));
    let distinct: std::collections::HashSet<&str> = everyone.iter().map(|id| id.as_str().unwrap()).collect();
    assert_eq!(distinct.len(), 311);
    let nothing = member.community("reactions-request", json!({ "to": { "id": "no-such-post" } })).await;
    assert_eq!(nothing["body"]["code"], "e.p.msg.unknown-post", "{nothing}");
}

#[tokio::test]
async fn a_member_kept_by_their_short_form_alone_is_passed_over_quietly_until_they_write_and_then_sent_to() {
    let server = start_server("").await;
    let admin = Peer::start(&server).await;
    let member = Peer::start_long(&server, Identity::generate().unwrap(), 1_500).await;
    server.admit(&[&admin]);
    admin.community("join", json!({})).await;
    let channel = open_channel(&admin, "general").await;
    // Kept by the short form of their did:peer:4, whose long form this store never
    // saw (as a store another's shortening went through was left).
    let short = wyvrn_service::db::did_key(&member.did()).into_owned();
    assert!(wyvrn_service::db::is_short_form(&short));
    let store = &server.state.community.store;
    store.set_member(&short, wyvrn_community::store::Role::Member, 1).unwrap();
    store.set_joined(&short, true).unwrap();
    assert_eq!(store.member(&short).unwrap().unwrap().did, short, "no long form known");
    // Nothing reaches them, and nothing breaks.
    admin.community("post", json!({ "channel": channel, "id": "p1", "content": "anyone?" })).await;
    member.nothing_more().await;
    // They write: their message names them by their long form, which the store keeps.
    let joined = member.community("join", json!({})).await;
    assert_eq!(kind(&joined), "community", "{joined}");
    assert_eq!(store.member(&short).unwrap().unwrap().did, member.did());
    admin.community("post", json!({ "channel": channel, "id": "p2", "content": "there you are" })).await;
    let sent = loop {
        let got = member.next_of(&format!("{C}message")).await;
        if got["body"]["id"] == "p2" {
            break got;
        }
    };
    assert_eq!(sent["to"], json!([member.did()]));
}

#[tokio::test]
async fn a_kept_profile_proving_discord_through_the_issuers_public_address_claims_its_posts_once_the_server_is_up() {
    use affinidi_data_integrity::{DataIntegrityProof, SignOptions};
    // The issuer as it issues now: a did:webvh, and the did:web the community trusts
    // naming it, and it them (alsoKnownAs).
    const WEBVH: &str = "did:webvh:QmScid:id.example:official:verify";
    let server = start_server(&format!("linked_account_issuers = [\"{ISSUER}\"]")).await;
    let key = wyvrn_hosted_did::write::public_multikey(ISSUER_JWK).unwrap();
    let document = |id: &str, aka: &str| json!({ "id": id, "alsoKnownAs": [aka], "verificationMethod": [{ "id": format!("{id}#key-1"), "type": "Multikey", "controller": id, "publicKeyMultibase": key }], "assertionMethod": [format!("{id}#key-1")] });
    let (web, webvh) = (document(ISSUER, WEBVH), document(WEBVH, ISSUER));
    let fetch: wyvrn_community::server::JsonFetch = Arc::new(move |url: String| {
        let found = match url.as_str() {
            "https://verify.example/.well-known/did.json" => Some(web.clone()),
            WEBVH => Some(webvh.clone()),
            _ => None,
        };
        Box::pin(async move { found })
    });
    *server.state.fetch_json.write().unwrap() = Some(fetch);
    let (admin, owner) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &owner]);
    owner.community("join", json!({})).await;
    let channel = open_channel(&admin, "fanart").await;
    {
        use wyvrn_community::discord_history as history;
        let store = &server.state.community.store;
        let export = history::Export {
            channel: history::ExportChannel { id: "900".into(), kind: "GuildTextChat".into(), name: "fanart".into(), ..Default::default() },
            messages: vec![history::Message {
                id: "10".into(),
                kind: "Default".into(),
                timestamp: "2020-01-01T00:00:00+00:00".into(),
                content: "old art".into(),
                author: history::User { id: "111".into(), name: "ann".into(), ..Default::default() },
                ..Default::default()
            }],
            ..Default::default()
        };
        let folder = std::env::temp_dir();
        let setting = history::Context { folder: &folder, files: None, channel_names: Default::default(), roles: Default::default(), expressions: Default::default(), users: Default::default(), now: 1 };
        history::write(store, &export, &store.channel(&channel).unwrap().unwrap(), &setting, |_, _| {}).unwrap();
    }
    let address = "did:webvh:QmAnn:id.example:ann";
    let mut credential = json!({
        "@context": ["https://www.w3.org/ns/credentials/v2", "https://wyvrn.app/ns/linked-account/v1"],
        "type": ["VerifiableCredential", "LinkedAccountCredential"],
        "issuer": WEBVH,
        "validFrom": "2026-01-01T00:00:00Z",
        "credentialSubject": { "id": address, "account": { "type": "OnlineAccount", "accountServiceHomepage": "https://discord.com", "accountName": "111" } },
    });
    let signer = wyvrn_hosted_did::write::signing_secret(ISSUER_JWK, Some(&format!("{WEBVH}#key-1"))).unwrap();
    let contexts = credential["@context"].as_array().unwrap().iter().map(|c| c.as_str().unwrap().to_string()).collect();
    let proof = DataIntegrityProof::sign(&credential, &signer, SignOptions::new().with_proof_purpose("assertionMethod").with_context(contexts)).await.unwrap();
    credential["proof"] = serde_json::to_value(proof).unwrap();
    // Kept while it wasn't trusted: no claim, and the post the import's.
    keep_profile(&server, &owner.did(), address, &[credential]);
    assert!(server.state.community.store.claim("111").unwrap().is_none());
    assert!(imported_author(&server).starts_with("did:wyvrn:tmp:discord:"));
    wyvrn_community::server::claim_from_kept_profiles(server.state.clone()).await;
    assert_eq!(imported_author(&server), owner.did());
    assert_eq!(server.state.community.store.claim("111").unwrap().unwrap().state, "claimed");
}

#[tokio::test]
async fn someone_new_is_asked_for_their_name_as_they_are_let_in_even_with_a_picture_held_and_everyone_is_told_it() {
    let server = start_server("").await;
    let admin = Peer::start(&server).await;
    server.admit(&[&admin]);
    admin.community("set-admission", json!({ "admission": "open" })).await;
    admin.community("join", json!({})).await;
    // The admin is looking: told of members as they change, over a live connection.
    let mut live = Live::open(&admin, &server).await;
    live.send_as(&admin, &format!("{C}watch"), json!({})).await;
    live.next_typed(&admin, &format!("{C}community")).await;
    let newcomer = Peer::start(&server).await;
    // An app sends its profile as it meets the community, before it is a member,
    // and it isn't kept. A picture held from before (they were here once) is.
    send_profile(&newcomer, json!({ "displayName": "Nia", "displayPicture": "#pfp" })).await;
    server.state.community.store.set_member_picture(&newcomer.did(), Some(("image/png", PIXEL)), 1).unwrap();
    assert_eq!(kind(&newcomer.community("join", json!({})).await), "community");
    assert_eq!(server.state.community.store.member(&newcomer.did()).unwrap().unwrap().name, None);
    // Asked at once, picture or not; answered, the name is everyone's.
    newcomer.next_of("https://didcomm.org/user-profile/1.0/request-profile").await;
    newcomer.agent.send(&newcomer.server, &json!({ "type": "https://didcomm.org/user-profile/1.0/profile", "body": { "profile": { "displayName": "Nia" } } })).await.unwrap();
    loop {
        let changed = live.next_typed(&admin, &format!("{C}member-changed")).await;
        if changed["body"]["member"]["name"] == "Nia" {
            break;
        }
    }
    for _ in 0..100 {
        if server.state.community.store.member(&newcomer.did()).unwrap().unwrap().name.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let listed = admin.community("members-request", json!({})).await;
    let entry = listed["body"]["members"].as_array().unwrap().iter().find(|m| m["did"] == newcomer.did()).cloned().unwrap_or_else(|| panic!("{listed}"));
    assert_eq!(entry["name"], "Nia", "{entry}");
}

/// A bot member saying it is one, with `more` in its profile, approved by `admin`.
async fn approved_bot(server: &Running, admin: &Peer, bot: &Peer, more: Value) {
    let mut profile = json!({ "displayName": "Bridge", "bot": true });
    for (key, value) in more.as_object().unwrap() {
        profile[key] = value.clone();
    }
    bot.agent.send(&bot.server, &json!({ "type": "https://didcomm.org/user-profile/1.0/profile", "body": { "profile": profile } })).await.unwrap();
    for _ in 0..50 {
        if server.state.community.store.bot_asked(&bot.did()).unwrap().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let approved = admin.community("approve-bot", json!({ "member": server.id(bot), "approved": true })).await;
    assert_eq!(kind(&approved), "members", "{approved}");
}

#[tokio::test]
async fn a_bot_holding_administrator_bridges_posts_under_their_authors_elsewhere() {
    let server = start_server("").await;
    let (admin, member, bot) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member, &bot]);
    member.community("join", json!({})).await;
    bot.community("join", json!({})).await;
    let channel = open_channel(&admin, "general").await;
    approved_bot(&server, &admin, &bot, json!({})).await;
    let said = |id: &str, author: &str, content: &str| json!({ "channel": channel, "content": content, "bridged": { "from": "discord", "id": id, "channel": "222", "author": { "id": author, "name": "ann" } } });

    // Approved isn't enough: bridging writes under others' names.
    assert_eq!(bot.community("post", said("111", "333", "hi")).await["body"]["code"], "e.p.trust.not-authorized");
    admin.community("set-member", json!({ "did": bot.did(), "role": "admin" })).await;
    assert_eq!(member.community("post", said("111", "333", "hi")).await["body"]["code"], "e.p.trust.not-authorized");
    assert_eq!(bot.community("post", json!({ "channel": channel, "content": "x", "bridged": { "from": "slack", "id": "1", "channel": "2", "author": { "id": "3", "name": "a" } } })).await["body"]["code"], "e.p.msg.invalid-bridged");

    // Posted as the outside author, its id made from theirs, and sent to everyone.
    let posted = bot.community("post", said("111", "333", "hi from Discord")).await;
    assert_eq!((kind(&posted), posted["body"]["id"].as_str()), ("posted", Some("discord-111")), "{posted}");
    let outside = "did:wyvrn:tmp:discord:333";
    let message = member.next_message().await;
    assert_eq!(message["author"]["member"], server.state.community.store.member_id(outside, 1).unwrap(), "{message}");
    assert_eq!(message["author"]["name"], "ann");
    assert_eq!(message["bridged"]["author"]["name"], "ann");
    assert_eq!(message["bridged"]["by"], server.id(&bot), "the bot by member id");
    assert!(!message.to_string().contains(&bot.did()));
    // Sent again (a lost answer), it is the same post; nobody else's id is taken.
    assert_eq!(bot.community("post", said("111", "333", "hi from Discord")).await["body"]["seq"], posted["body"]["seq"]);
    assert_eq!(bot.community("post", json!({ "channel": channel, "id": "discord-111", "content": "mine" })).await["body"]["code"], "e.p.msg.id-taken");

    // Reacted to there, by someone there; changed and taken back there, by the bot alone.
    let to = json!({ "id": "discord-111", "author": outside });
    let reacted = bot.ask("https://wyvrn.app/message-reactions/1.0/reactions", json!({ "to": to, "emoji": ["👍"], "as": { "id": "444", "name": "bo" } })).await;
    assert_eq!(kind(&reacted), "changed", "{reacted}");
    let by = reacted["body"]["reactions"][0]["by"].clone();
    assert_eq!(by, json!([server.state.community.store.member_id("did:wyvrn:tmp:discord:444", 1).unwrap()]), "{reacted}");
    // (A member not told DIDs names the post's author by member id.)
    let to_member = json!({ "id": "discord-111", "author": server.state.community.store.member_id(&outside, 1).unwrap() });
    assert_eq!(member.ask("https://wyvrn.app/message-reactions/1.0/reactions", json!({ "to": to_member, "emoji": ["👍"], "as": { "id": "444", "name": "bo" } })).await["body"]["code"], "e.p.trust.not-authorized");
    assert_eq!(member.ask("https://wyvrn.app/message-edits/1.0/edit", json!({ "to": to_member, "content": "not mine" })).await["body"]["code"], "e.p.trust.not-authorized");
    let edited = bot.ask("https://wyvrn.app/message-edits/1.0/edit", json!({ "to": to, "content": "hi, edited on Discord" })).await;
    assert_eq!(edited["body"]["content"], "hi, edited on Discord", "{edited}");
    let deleted = bot.ask("https://wyvrn.app/message-edits/1.0/delete", json!({ "to": to })).await;
    assert_eq!(deleted["body"]["deleted"], true, "{deleted}");
    assert!(deleted["body"].get("removed_by").is_none(), "taken back as its author would: {deleted}");

    // Someone who claimed their Discord account is its author here, as themselves.
    let claim = wyvrn_community::claims::Claim { discord_id: "555".into(), did: member.did(), state: "claimed".into(), at: 1, decided_by: None };
    server.state.community.store.set_claim(&claim).unwrap();
    let posted = bot.community("post", said("112", "555", "it's me")).await;
    assert_eq!(kind(&posted), "posted", "{posted}");
    let history = member.community("history-request", json!({ "channel": channel })).await;
    let mine = history["body"]["messages"].as_array().unwrap().iter().find(|m| m["id"] == "discord-112").cloned().unwrap();
    assert_eq!(mine["author"]["member"], server.id(&member), "{mine}");
    assert_eq!(mine["bridged"]["claimed"], true);
}

#[tokio::test]
async fn a_bots_admin_pages_are_offered_to_admins_and_passed_on_both_ways() {
    let server = start_server("").await;
    let (admin, member, bot) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &member, &bot]);
    member.community("join", json!({})).await;
    bot.community("join", json!({})).await;
    let pages = json!([{ "id": "discord", "name": "Discord", "section": "bridges", "description": "Pair channels with a Discord server's" }]);
    approved_bot(&server, &admin, &bot, json!({ "admin_pages": pages })).await;
    let bot_id = server.id(&bot);
    let template = format!("bot:{bot_id}:discord");

    // Offered only while the bot holds administrator, and to whoever holds the page's permission.
    assert!(admin.community("join", json!({})).await["body"].get("bot_pages").is_none());
    admin.community("set-member", json!({ "did": bot.did(), "role": "admin" })).await;
    let offered = admin.community("join", json!({})).await["body"]["bot_pages"].clone();
    assert_eq!(offered, json!([{ "template": template, "bot": bot_id, "id": "discord", "name": "Discord", "section": "bridges", "description": "Pair channels with a Discord server's" }]));
    assert!(member.community("join", json!({})).await["body"].get("bot_pages").is_none());
    let discovered = admin.workflow("discover", json!({})).await;
    assert!(discovered["body"]["workflows"].as_array().unwrap().iter().any(|w| w["template_id"] == template.as_str()), "{discovered}");
    assert_eq!(member.workflow("start", json!({ "template_id": template, "template_version": "1.0" })).await["body"]["code"], "template_not_found");

    // Opened: passed on to the bot, with who opened it by member id.
    admin.agent.send(&admin.server, &json!({ "type": format!("{W}start"), "id": "open-1", "body": { "template_id": template, "template_version": "1.0" } })).await.unwrap();
    let start = bot.next_of(&format!("{W}start")).await;
    assert_eq!(start["body"]["template_id"], "discord");
    assert_eq!(start["body"]["opener"]["member"], server.id(&admin), "{start}");
    assert!(start["body"]["opener"]["permissions"].as_array().unwrap().iter().any(|p| p == "administrator"));
    assert!(!start.to_string().contains(&admin.did()), "never the opener's DID: {start}");
    let instance = start["body"]["instance_id"].as_str().unwrap().to_string();

    // The bot's answer goes back on the opener's thread; so does a status it sends unasked.
    let status = json!({ "instance_id": instance, "state": "list", "status": "active", "allowed_events": ["pair"], "ui": [{ "type": "text", "text": "No channels paired yet." }] });
    bot.agent.send(&bot.server, &json!({ "type": format!("{W}status"), "id": "s1", "thid": start["id"], "body": status })).await.unwrap();
    let back = admin.next_of(&format!("{W}status")).await;
    assert_eq!((back["thid"].as_str(), back["body"]["instance_id"].as_str()), (Some("open-1"), Some(instance.as_str())), "{back}");
    assert_eq!(back["body"]["ui"][0]["text"], "No channels paired yet.");

    // Going on with it: only its opener, passed on again.
    admin.agent.send(&admin.server, &json!({ "type": format!("{W}advance"), "id": "adv-1", "body": { "instance_id": instance, "event": "pair", "input": { "channel": "x" } } })).await.unwrap();
    let advance = bot.next_of(&format!("{W}advance")).await;
    assert_eq!((advance["body"]["event"].as_str(), advance["body"]["opener"]["member"].as_str()), (Some("pair"), Some(server.id(&admin).as_str())));
    bot.agent.send(&bot.server, &json!({ "type": format!("{W}complete"), "id": "c1", "thid": advance["id"], "body": { "instance_id": instance, "state": "done", "status": "completed" } })).await.unwrap();
    let done = admin.next_of(&format!("{W}complete")).await;
    assert_eq!(done["thid"], "adv-1", "{done}");
    // Finished, it is no longer passed on.
    let after = member.workflow("advance", json!({ "instance_id": instance, "event": "pair" })).await;
    assert_eq!(kind(&after), "problem-report", "{after}");
}

#[tokio::test]
async fn a_member_not_told_dids_learns_nothing_by_naming_someone_by_their_did() {
    // security review 2026-12 (re-review), STORM-R1: a mention, a report or a
    // reference naming a DID answered whether it was a member's, and whose.
    let server = start_server("").await;
    let (admin, alice, bob) = (Peer::start(&server).await, Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&admin, &alice, &bob]);
    let channel = open_channel(&admin, "general").await;
    for peer in [&admin, &alice, &bob] {
        peer.community("join", json!({})).await;
    }

    // Alice knows Bob's DID from elsewhere: mentioning it calls on nobody.
    let posted = alice.community("post", json!({ "channel": channel, "id": "p1", "content": "hi", "mentions": [{ "who": bob.did(), "name": "x" }, { "who": "did:example:nobody", "name": "y" }] })).await;
    assert_eq!(kind(&posted), "posted", "{posted}");
    let got = bob.next_of(&format!("{C}message")).await;
    assert!(got["body"]["mentions"].as_array().is_none_or(Vec::is_empty), "{got}");
    // A report naming his DID is answered as one naming nobody's.
    let (him, nobody) = (
        alice.community("report", json!({ "member": bob.did(), "reason": "spam" })).await,
        alice.community("report", json!({ "member": "did:example:nobody", "reason": "spam" })).await,
    );
    assert_eq!((kind(&him), &him["body"]["code"]), (kind(&nobody), &nobody["body"]["code"]), "{him} {nobody}");
    // By member id, as the protocol has it, she calls on him.
    alice.community("post", json!({ "channel": channel, "id": "p2", "content": "hi", "mentions": [{ "who": server.id(&bob), "name": "bob" }] })).await;
    assert_eq!(bob.next_of(&format!("{C}message")).await["body"]["mentions"], json!([{ "who": server.id(&bob), "name": "bob" }]));
    // One told DIDs may still give one.
    admin.community("post", json!({ "channel": channel, "id": "p3", "content": "hi", "mentions": [{ "who": bob.did(), "name": "bob" }] })).await;
    assert_eq!(bob.next_of(&format!("{C}message")).await["body"]["mentions"], json!([{ "who": server.id(&bob), "name": "bob" }]));
}

#[tokio::test]
async fn a_ban_follows_the_address_a_member_was_let_in_with_not_only_the_one_their_profile_shows() {
    // security review 2026-12 (re-review), STORM-R2.
    let server = start_server("admission = \"open\"").await;
    let owner = Peer::start(&server).await;
    server.admit(&[&owner]);
    owner.community("join", json!({})).await;
    owner.community("set-admission", json!({ "requires_address": true })).await;
    let alice = start_at_address(&server, Identity::generate().unwrap(), None).await;
    assert_eq!(kind(&alice.community("join", json!({})).await), "community");
    let store = &server.state.community.store;
    // Her profile says no address: nothing of hers names it but how she was let in.
    assert!(store.member_profile(&alice.did()).unwrap().and_then(|p| p.public_address).is_none());
    let now = chrono::Utc::now().timestamp();
    assert_eq!(store.banned_address(&alice.did(), now).unwrap(), None);
    let banned = owner.community("ban", json!({ "member": server.id(&alice), "reason": "spam" })).await;
    assert_ne!(kind(&banned), "problem-report", "{banned}");
    assert_eq!(store.banned_address(&alice.did(), now).unwrap(), Some(alice.did()));
    owner.community("unban", json!({ "did": alice.did() })).await;
    assert_eq!(store.banned_address(&alice.did(), now).unwrap(), None);
}

#[test]
fn a_followed_post_is_held_to_the_hosts_limits_and_carries_files_only_as_a_members_post_may() {
    // (Each its own follow id: a follow's rate is kept for the whole process.)
    followed_posts_held_to_the_hosts_limits(Store::in_memory().unwrap(), "f-sqlite");
}

#[test]
fn followed_posts_are_held_for_later_in_mysql_too() {
    let Some(url) = std::env::var("WYVRN_TEST_DATABASE_URL").ok().filter(|url| !url.is_empty()) else { return };
    let server = url.trim_end_matches('/');
    let database = format!("wyvrn_test_followed_{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
    {
        let mut admin = mysql::Conn::new(mysql::Opts::from_url(server).unwrap()).unwrap();
        mysql::prelude::Queryable::query_drop(&mut admin, format!("CREATE DATABASE {database}")).unwrap();
    }
    followed_posts_held_to_the_hosts_limits(Store::open(&wyvrn_service::db::Location::MySql(format!("{server}/{database}"))).unwrap(), "f-mysql");
}

/// security review 2026-12 (re-review), STORM-R3: a followed post is held to the
/// host's limits, carries files only as a member's post may, and one that can't be
/// taken now is held and taken later, in order.
fn followed_posts_held_to_the_hosts_limits(store: Store, follow_id: &str) {
    use wyvrn_community::store::Follow;
    let config = wyvrn_community::config::CommunityConfig { max_community_posts_per_minute: 2, ..Default::default() };
    let mut community = Community::new(store, config, None).unwrap();
    community.own = Some("did:example:annex".into());
    let now = chrono::Utc::now().timestamp();
    community.store.add_channel("lobby", "lobby", "", "did:example:owner", now).unwrap();
    let follow = Follow {
        id: follow_id.into(),
        channel: "lobby".into(),
        source: "did:example:workshop".into(),
        name: "The Workshop".into(),
        channel_name: "news".into(),
        remote: Some("r1".into()),
        asked_by: "did:example:owner".into(),
        asked_thid: None,
        pending: false,
        created_at: now,
    };
    community.store.save_follow(&follow).unwrap();
    let announce = |post: Value| json!({ "type": wyvrn_community::announcements::ANNOUNCEMENT, "id": uuid::Uuid::new_v4().to_string(), "body": { "follow": "r1", "post": post } });
    let copied = |source: &str| community.store.followed_post(follow_id, source).unwrap().and_then(|id| community.store.post_by_id(&id).unwrap());
    let attachment = |extra: &str| json!({ "id": "a", "data": { "links": ["https://example.com/a.png"], "hash": "abc" }, "description": extra });

    // Files past what any post carries: the post comes, without them.
    community.handle("did:example:workshop", &announce(json!({ "id": "s1", "content": "one", "media": [{ "attachment": "a" }], "attachments": [attachment(&"x".repeat(100_000))] })), now).unwrap();
    let one = copied("s1").expect("copied");
    assert!(one.extra.as_ref().is_none_or(|extra| extra.get("attachments").is_none()), "{:?}", one.extra);
    // Files by reference, as a member's: kept.
    community.handle("did:example:workshop", &announce(json!({ "id": "s2", "content": "two", "media": [{ "attachment": "a" }], "attachments": [attachment("a picture")] })), now).unwrap();
    assert_eq!(copied("s2").expect("copied").extra.unwrap()["attachments"][0]["id"], "a");
    // Past the posts a minute the host allows the whole Storm: not written.
    community.handle("did:example:workshop", &announce(json!({ "id": "s3", "content": "three" })), now).unwrap();
    assert!(copied("s3").is_none());
    // Moving: nothing changes.
    community.set_moving(true).unwrap();
    community.handle("did:example:workshop", &announce(json!({ "id": "s1", "content": "one, changed" })), now).unwrap();
    assert_eq!(copied("s1").unwrap().content, "one");
    // Neither is lost: each is held, and taken once it can be, in the order it came.
    assert_eq!(community.store.followed_held_count(follow_id).unwrap(), 2);
    assert!(community.take_held_followed(now).unwrap().is_empty(), "still moving");
    community.set_moving(false).unwrap();
    // (A new one comes behind those held.)
    community.handle("did:example:workshop", &announce(json!({ "id": "s4", "content": "four" })), now).unwrap();
    assert!(copied("s4").is_none());
    let later = now + 120;
    let taken = community.take_held_followed(later).unwrap();
    assert!(taken.len() >= 2, "s3 and s1's change at least (s4 may wait on the five in two seconds)");
    assert!(taken.iter().all(|(source, _)| source == "did:example:workshop"));
    assert_eq!(copied("s3").expect("taken").content, "three");
    assert_eq!(copied("s1").unwrap().content, "one, changed");
    std::thread::sleep(std::time::Duration::from_millis(2100));
    community.take_held_followed(later + 60).unwrap();
    assert_eq!(copied("s4").expect("taken").content, "four");
    assert_eq!(community.store.followed_held_count(follow_id).unwrap(), 0);
    // One held past a week is let go.
    community.set_moving(true).unwrap();
    community.handle("did:example:workshop", &announce(json!({ "id": "s5", "content": "five" })), later).unwrap();
    community.set_moving(false).unwrap();
    assert!(community.take_held_followed(later + wyvrn_community::announcements::HELD_FOR).unwrap().is_empty());
    assert_eq!(community.store.followed_held_count(follow_id).unwrap(), 0);
    assert!(copied("s5").is_none());
}

/// A Storm that is moving keeps no follow rows, either side: a `subscribe` is
/// refused and its code left for later, and a `subscribed` keeps nothing, the
/// source told to drop its side.
#[test]
fn a_storm_moving_keeps_no_follows_either_side() {
    use wyvrn_community::announcements::{SUBSCRIBE, SUBSCRIBED, UNSUBSCRIBE};
    use wyvrn_community::store::Follow;
    let now = chrono::Utc::now().timestamp();

    // The source, moving: refused, nobody's follower kept, the code still good.
    let source = Community::new(Store::in_memory().unwrap(), Default::default(), None).unwrap();
    source.store.set_member("did:example:fan", wyvrn_community::store::Role::Member, now).unwrap();
    source.store.add_channel("news", "news", "", "did:example:fan", now).unwrap();
    source.store.set_announcement("news", true).unwrap();
    source.store.add_follow_code("code1", "news", "did:example:fan", now + 600).unwrap();
    source.set_moving(true).unwrap();
    let asked = json!({ "type": SUBSCRIBE, "id": "s1", "body": { "code": "code1", "name": "The Annex", "channel": { "name": "lobby" } } });
    let refused = source.handle("did:example:annex", &asked, now).unwrap().reply.expect("refused");
    assert_eq!(refused["body"]["code"], "e.p.req.moving", "{refused}");
    assert!(source.store.followers().unwrap().is_empty());
    source.set_moving(false).unwrap();
    let taken = source.handle("did:example:annex", &asked, now).unwrap().reply.expect("answered");
    assert_eq!(taken["type"], SUBSCRIBED, "{taken}");
    assert_eq!(source.store.followers().unwrap().len(), 1);

    // The follower, moving when the source's answer comes: nothing kept, the
    // follow still pending, and the source told to drop its side.
    let annex = Community::new(Store::in_memory().unwrap(), Default::default(), None).unwrap();
    annex.store.add_channel("lobby", "lobby", "", "did:example:owner", now).unwrap();
    let pending = Follow {
        id: "f1".into(),
        channel: "lobby".into(),
        source: "did:example:workshop".into(),
        name: String::new(),
        channel_name: String::new(),
        remote: None,
        asked_by: "did:example:owner".into(),
        asked_thid: None,
        pending: true,
        created_at: now,
    };
    annex.store.save_follow(&pending).unwrap();
    annex.set_moving(true).unwrap();
    let answered = json!({ "type": SUBSCRIBED, "id": "a1", "thid": "f1", "body": { "follow": "r1", "name": "The Workshop", "channel": { "name": "news" } } });
    // From anyone but the source asked: nothing at all.
    assert!(annex.handle("did:example:other", &answered, now).unwrap().reply.is_none());
    let told = annex.handle("did:example:workshop", &answered, now).unwrap();
    let dropped = told.reply.expect("the source told to drop it");
    assert_eq!((dropped["type"].as_str(), dropped["body"]["follow"].as_str()), (Some(UNSUBSCRIBE), Some("r1")), "{dropped}");
    let kept = annex.store.follow("f1").unwrap().unwrap();
    assert!(kept.pending && kept.remote.is_none(), "{kept:?}");
    assert!(!told.channels_changed);
}

#[tokio::test]
async fn a_pages_blame_is_worked_out_once_for_each_change_and_a_few_at_once() {
    // security review 2026-12 (re-review), STORM-R8.
    use base64::Engine;
    use yrs::{Doc, ReadTxn, StateVector, Text, Transact, Xml, XmlTextPrelim};
    let server = start_server("").await;
    let (owner, writer) = (Peer::start(&server).await, Peer::start(&server).await);
    server.admit(&[&owner, &writer]);
    for peer in [&owner, &writer] {
        peer.community("join", json!({})).await;
    }
    let wiki = owner.community("create-channel", json!({ "name": "handbook", "kind": "wiki" })).await["body"]["created"].as_str().unwrap().to_string();
    let page = writer.community("wiki-create-page", json!({ "channel": wiki, "title": "Rules" })).await["body"]["created"].as_str().unwrap().to_string();
    let doc = Doc::with_client_id(3333);
    {
        let root = doc.get_or_insert_text("content");
        let mut txn = doc.transact_mut();
        let p = root.insert_embed(&mut txn, 0, XmlTextPrelim::new("Be kind"));
        p.insert_attribute(&mut txn, "type", "paragraph");
    }
    let update = base64::engine::general_purpose::STANDARD.encode(doc.transact().encode_state_as_update_v1(&StateVector::default()));
    writer.community("wiki-update", json!({ "page": page, "update": update, "client": 3333 })).await;

    // Every slot taken: asked to wait, not queued on a runtime thread.
    let held = wyvrn_community::wiki::BLAMES.try_acquire_many(2).expect("the slots");
    let busy = writer.community("wiki-blame-request", json!({ "page": page })).await;
    assert_eq!(busy["body"]["code"], "e.p.req.rate-limited", "{busy}");
    drop(held);
    let blamed = writer.community("wiki-blame-request", json!({ "page": page })).await;
    assert_eq!(blamed["body"]["lines"], json!([{ "text": "Be kind", "seq": 1, "at": blamed["body"]["lines"][0]["at"], "by": server.id(&writer) }]), "{blamed}");
    // Kept for that change: asking again doesn't replay the history.
    assert_eq!(server.state.community.wiki_blames.lock().unwrap().get(&page).map(|(seq, lines)| (*seq, lines.len())), Some((1, 1)));
    assert_eq!(writer.community("wiki-blame-request", json!({ "page": page })).await["body"], blamed["body"]);
}

#[tokio::test]
async fn a_post_held_for_later_is_listed_changed_and_posted_when_its_time_comes() {
    let server = start_server("").await;
    let admin = Peer::start(&server).await;
    let member = Peer::start(&server).await;
    server.admit(&[&admin, &member]);
    let channel = open_channel(&admin, "general").await;
    for peer in [&admin, &member] {
        peer.community("join", json!({})).await;
    }
    let now = wyvrn_service::now();
    // Held: answered with what the member holds, nothing posted yet.
    let held = member.community("post", json!({ "channel": channel, "content": "later!", "send_at": now + 3600 })).await;
    assert_eq!(kind(&held), "scheduled", "{held}");
    let id = held["body"]["id"].as_str().unwrap().to_string();
    assert_eq!(held["body"]["posts"][0]["content"], "later!");
    assert_eq!(server.state.community.store.channel(&channel).unwrap().unwrap().latest_seq, 0);
    // Too soon, a file, or nothing: refused.
    for (body, code) in [
        (json!({ "channel": channel, "content": "x", "send_at": now + 5 }), "e.p.msg.invalid-time"),
        (json!({ "channel": channel, "content": "x", "send_at": now + 3600, "poll": { "question": "q" } }), "e.p.req.not-schedulable"),
        (json!({ "channel": channel, "content": " ", "send_at": now + 3600 }), "e.p.msg.empty"),
    ] {
        assert_eq!(member.community("post", body).await["body"]["code"], code);
    }
    // Only its author sees it, and changes it.
    assert_eq!(admin.community("scheduled-request", json!({})).await["body"]["posts"], json!([]));
    assert_eq!(admin.community("edit-scheduled", json!({ "id": id, "content": "mine now" })).await["body"]["code"], "e.p.msg.unknown-post");
    let edited = member.community("edit-scheduled", json!({ "id": id, "content": "later, edited", "send_at": now + 120 })).await;
    assert_eq!((edited["body"]["posts"][0]["content"].clone(), edited["body"]["posts"][0]["send_at"].clone()), (json!("later, edited"), json!(now + 120)));
    // Another, cancelled.
    let other = member.community("post", json!({ "channel": channel, "content": "never", "send_at": now + 7200 })).await;
    let other_id = other["body"]["id"].as_str().unwrap().to_string();
    let cancelled = member.community("cancel-scheduled", json!({ "id": other_id })).await;
    assert_eq!(cancelled["body"]["posts"].as_array().unwrap().len(), 1, "{cancelled}");
    // Its time comes: posted as the member's, under its id, and they are told what they still hold.
    wyvrn_community::server::post_due_scheduled(&server.state, now + 121);
    let posted = server.state.community.store.post_by_id(&id).unwrap().expect("posted");
    assert_eq!((posted.content.as_str(), posted.author_did.as_str()), ("later, edited", member.did().as_str()));
    assert!(server.state.community.store.scheduled_of(&member.did(), None).unwrap().is_empty());
    let told = member.next_of(&format!("{C}scheduled")).await;
    assert_eq!(told["body"]["posts"], json!([]), "{told}");
}

#[tokio::test]
async fn a_post_held_for_later_may_carry_files_kept_at_a_host() {
    let server = start_server("").await;
    let admin = Peer::start(&server).await;
    let member = Peer::start(&server).await;
    server.admit(&[&admin, &member]);
    let channel = open_channel(&admin, "general").await;
    for peer in [&admin, &member] {
        peer.community("join", json!({})).await;
    }
    let now = wyvrn_service::now();
    let file = json!({ "id": "f1", "media_type": "image/png", "data": { "links": ["https://files.example/f/x"], "hash": "Qm1" } });
    // A file by reference, with no words: held, and listed with it.
    let held = member.community("post", json!({ "channel": channel, "content": "", "send_at": now + 3600, "media": [{ "attachment": "f1" }], "attachments": [file] })).await;
    assert_eq!(kind(&held), "scheduled", "{held}");
    let id = held["body"]["id"].as_str().unwrap().to_string();
    assert_eq!(held["body"]["posts"][0]["media"], json!([{ "attachment": "f1" }]), "{held}");
    assert_eq!(held["body"]["posts"][0]["attachments"][0]["id"], "f1");
    // Its words can still be changed, and emptied, since it has a file.
    let edited = member.community("edit-scheduled", json!({ "id": id, "content": " " })).await;
    assert_eq!(kind(&edited), "scheduled", "{edited}");
    // A file carried in the message itself, or media naming nothing: refused.
    let inline = json!({ "channel": channel, "content": "", "send_at": now + 3600, "media": [{ "attachment": "f1" }], "attachments": [{ "id": "f1", "data": { "base64": "AAAA" } }] });
    assert_eq!(member.community("post", inline).await["body"]["code"], "e.p.msg.invalid-media");
    let unnamed = json!({ "channel": channel, "content": "x", "send_at": now + 3600, "media": [{ "attachment": "nope" }], "attachments": [file] });
    assert_eq!(member.community("post", unnamed).await["body"]["code"], "e.p.msg.invalid-media");
    // Posted when its time comes, with its file.
    wyvrn_community::server::post_due_scheduled(&server.state, now + 3601);
    let posted = server.state.community.store.post_by_id(&id).unwrap().expect("posted");
    assert_eq!(posted.author_did, member.did());
    let with_media = server.state.community.store.post_extras_with_media_after("", 10).unwrap();
    let (_, extra) = with_media.iter().find(|(post, _)| *post == id).expect("its file");
    let extra: serde_json::Value = serde_json::from_str(extra).unwrap();
    assert_eq!(extra["media"], json!([{ "attachment": "f1" }]), "{extra}");
}
