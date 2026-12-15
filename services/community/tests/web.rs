//! The web view (community/1.0's "On the web") served for real: its pages,
//! who sees what, its headers, its addresses behind a proxy, and the identity
//! provider (community-sign-in/1.0) from a website's side.
//!
//! Signing in itself (the Digital Credentials API, a phone answering) can't be
//! run here: a session is made in the store, as a sign-in ends by making one.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::{body::Bytes, extract::State, routing::post, Router};
use base64::Engine;
use didcomm_agent::{Agent, Identity};
use reqwest::header;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use wyvrn_community::{
    community::Community,
    server::{self, AppState},
    store::{Role, Store},
    web::{self, store::Client, Web},
};

const C: &str = "https://wyvrn.app/community/1.0/";
const W: &str = "https://didcomm.org/workflow/1.0/";

struct Peer {
    agent: Arc<Agent>,
    server: String,
}

impl Peer {
    async fn start(server: &Running) -> Self {
        // Peers here are on this machine: the agent POSTs to public addresses only, unless told (LIB-4).
        didcomm_agent::allow_private_hosts();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let agent = Arc::new(Agent::with_endpoint(Identity::generate().unwrap(), &url).unwrap());
        let app = Router::new()
            .route(
                "/",
                post(|State(agent): State<Arc<Agent>>, body: Bytes| async move {
                    let _ = agent.receive(&body).await;
                }),
            )
            .with_state(agent.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { agent, server: server.did.clone() }
    }

    fn did(&self) -> String {
        self.agent.did()
    }

    async fn ask(&self, message_type: &str, body: Value) -> Value {
        let message = json!({ "type": message_type, "body": body, "return_route": "all" });
        self.agent.send(&self.server, &message).await.expect("sent").expect("an answer").message
    }

    /// Says something the server doesn't answer (a profile).
    async fn tell(&self, message_type: &str, body: Value) {
        let message = json!({ "type": message_type, "body": body });
        let _ = self.agent.send(&self.server, &message).await.expect("sent");
    }

    async fn community(&self, kind: &str, body: Value) -> Value {
        self.ask(&format!("{C}{kind}"), body).await
    }
}

struct Running {
    did: String,
    /// The server's own address.
    url: String,
    state: Arc<AppState>,
    http: reqwest::Client,
}

impl Running {
    async fn get(&self, path: &str) -> reqwest::Response {
        self.http.get(format!("{}{path}", self.url)).send().await.unwrap()
    }

    async fn text(&self, path: &str) -> (u16, String) {
        let response = self.get(path).await;
        (response.status().as_u16(), response.text().await.unwrap())
    }

    /// A session for `did`, as signing in ends by making one: its cookie and form token.
    fn session(&self, did: &str) -> (String, String) {
        let store = &self.state.community.store;
        let token = web::store::secret();
        let csrf = web::store::secret();
        let mkey = store.member_key(did).unwrap();
        store.add_session(&token, &mkey, &csrf, wyvrn_service::now(), wyvrn_service::now() + 3600).unwrap();
        (format!("wyvrn_web={token}"), csrf)
    }

    fn channel_id(&self, name: &str) -> String {
        self.state.community.store.channel_named(name).unwrap().unwrap().id
    }
}

struct Options<'a> {
    name: &'a str,
    web_url: Option<&'a str>,
    fresh: bool,
    limit: u32,
    /// Which channels are public (`web.public`): these tests choose, but for one.
    public: &'a str,
    /// With voice channels (a relay named, never reached).
    voice: bool,
    /// This machine counted like any client, not as a proxy beside the server.
    counted: bool,
    /// Files kept by the community (in a directory of their own).
    files: bool,
    /// The community's own sticker and emoji packs (in memory).
    packs: bool,
}

impl Default for Options<'_> {
    fn default() -> Self {
        Self { name: "The Workshop", web_url: None, fresh: true, limit: 10_000, public: "chosen", voice: false, counted: false, files: false, packs: false }
    }
}

async fn start(options: Options<'_>) -> Running {
    // Peers here are on this machine: the agent POSTs to public addresses only, unless told (LIB-4).
    didcomm_agent::allow_private_hosts();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let web_line = options.web_url.map(|u| format!("public_url = \"{u}\"\n")).unwrap_or_default();
    let voice_lines = if options.voice { "[voice]\nrelay_url = \"https://voice.example/\"\nrelay_fingerprint = \"ab12\"\n" } else { "" };
    let config: wyvrn_community::config::Config = toml::from_str(&format!(
        "[server]\nbind = \"unused\"\npublic_url = \"{url}\"\n[identity]\npath = \"unused\"\n[store]\npath = \"unused\"\n[community]\nname = {}\nmembers_may_create_channels = true\n[web]\n{web_line}requests_per_minute = {}\n{voice_lines}",
        toml::Value::String(options.name.to_string()),
        options.limit
    ))
    .unwrap();
    let (agent, did_document) = server::build_agent(&config, Identity::generate().unwrap()).unwrap();
    let did = agent.did();
    let store = Store::in_memory().unwrap();
    if !options.fresh {
        store.add_channel("old", "older", "", "someone", 1).unwrap();
    }
    let web = Web::new(&config).unwrap().map(Arc::new);
    web::settle_new(&store).unwrap();
    if options.fresh {
        // (A new community shows every channel everyone may see: the tests that
        // choose say so.)
        assert_eq!(store.setting(web::PUBLIC).unwrap().as_deref(), Some("everyone"));
        store.set_setting(web::PUBLIC, options.public).unwrap();
    }
    let mut community = Community::new(store, config.community.clone(), Some(wyvrn_service::profile::Kept::scratch().unwrap())).unwrap().with_voice(config.voice.clone());
    community.web_url = web.as_ref().map(|w| w.url.to_string());
    if options.packs {
        community.expressions = Some(wyvrn_community::expressions::Expressions::scratch(&url, &config.community).unwrap());
    }
    if options.files {
        community.files = Some(wyvrn_community::files::Files::scratch(&Default::default(), &url).unwrap());
    }
    let mut state = AppState::new(agent, Default::default(), community, did_document, didcomm_quickstart::default_resolver());
    state.web = web;
    if options.counted {
        state.clients = wyvrn_community::clients::Clients::new(&["192.0.2.1"]).unwrap();
    }
    let state = Arc::new(state);
    let app = server::router(state.clone());
    tokio::spawn(async move { axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap() });
    let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
    Running { did, url, state, http }
}

/// A community with an admin and a member, a channel `general` and one `secret`.
async fn with_channels(server: &Running) -> (Peer, Peer) {
    let admin = Peer::start(server).await;
    let member = Peer::start(server).await;
    server.state.community.store.set_member(&admin.did(), Role::Admin, 1).unwrap();
    server.state.community.store.set_member(&member.did(), Role::Member, 1).unwrap();
    for name in ["general", "secret"] {
        let answer = admin.community("create-channel", json!({ "name": name })).await;
        assert_eq!(answer["type"], format!("{C}community"), "{answer}");
    }
    (admin, member)
}

async fn say(peer: &Peer, server: &Running, channel: &str, text: &str) -> Value {
    let answer = peer.community("post", json!({ "channel": server.channel_id(channel), "id": uuid::Uuid::new_v4().to_string(), "content": text })).await;
    assert_eq!(answer["type"], format!("{C}posted"), "{answer}");
    answer
}

#[tokio::test]
async fn the_page_is_on_for_a_new_community_and_off_for_one_from_before() {
    let new = start(Options::default()).await;
    let (status, html) = new.text("").await;
    assert_eq!(status, 200);
    assert!(html.contains("<h1>The Workshop</h1>"), "{html}");

    let old = start(Options { fresh: false, ..Options::default() }).await;
    let (status, text) = old.text("").await;
    assert_eq!(status, 200);
    assert!(text.starts_with("This is a Wyvrn Storm server"), "{text}");
    assert_eq!(old.text("sitemap.xml").await.0, 404);
}

#[tokio::test]
async fn pages_are_hardened_and_the_didcomm_endpoint_keeps_its_cors() {
    let server = start(Options::default()).await;
    let page = server.http.get(&server.url).header(header::ORIGIN, "https://evil.example").send().await.unwrap();
    let headers = page.headers();
    assert!(headers[header::CONTENT_SECURITY_POLICY].to_str().unwrap().contains("frame-ancestors 'none'"));
    assert!(headers[header::CONTENT_SECURITY_POLICY].to_str().unwrap().contains("script-src 'self'"));
    assert_eq!(headers[header::X_FRAME_OPTIONS], "DENY");
    assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert!(headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(), "a page sends no CORS");
    assert!(headers.get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS).is_none());

    for path in ["assets/web.css", "assets/web.js", "theme.css", "robots.txt", "sitemap.xml", "sign-in", "fonts/inter-latin.woff2", "ch/nope/x"] {
        let response = server.get(path).await;
        assert_eq!(response.headers()[header::X_FRAME_OPTIONS], "DENY", "{path}");
        assert!(response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(), "{path}");
    }

    // DIDComm's preflight still answers any origin.
    let preflight = server.http.request(reqwest::Method::OPTIONS, &server.url).header(header::ORIGIN, "https://app.example").header("access-control-request-method", "POST").send().await.unwrap();
    assert_eq!(preflight.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
}

#[tokio::test]
async fn only_public_channels_show_and_what_is_said_is_only_ever_text() {
    let server = start(Options { name: "The <b>\"Workshop\"</b>", ..Options::default() }).await;
    let (admin, member) = with_channels(&server).await;
    member.tell("https://didcomm.org/user-profile/1.0/profile", json!({ "profile": { "displayName": "<img src=x onerror=alert(1)>" } })).await;
    say(&member, &server, "general", "before it was public").await;
    say(&member, &server, "secret", "nobody outside sees this").await;
    let general = server.channel_id("general");
    let secret = server.channel_id("secret");

    // Nothing is public yet.
    let (_, home) = server.text("").await;
    assert!(home.contains("The &#60;b&#62;&#34;Workshop&#34;&#60;/b&#62;") || home.contains("The &lt;b&gt;&quot;Workshop&quot;&lt;/b&gt;"), "{home}");
    assert!(!home.contains("<b>\"Workshop\""));
    assert!(!home.contains(&general));
    assert_eq!(server.text(&format!("ch/{general}/general")).await.0, 404);

    // (Times are to the second: the post above is in an earlier one.)
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    // Public from now on: a member may not, an admin may.
    let refused = member.community("update-channel", json!({ "channel": general, "web": { "public": true } })).await;
    assert_eq!(refused["body"]["code"], "e.p.trust.not-authorized");
    let answer = admin.community("update-channel", json!({ "channel": general, "web": { "public": true } })).await;
    let listed = answer["body"]["channels"].as_array().unwrap().iter().find(|c| c["id"] == general.as_str()).unwrap().clone();
    assert_eq!(listed["web"]["public"], true);
    assert!(listed["url"].as_str().unwrap().ends_with(&format!("ch/{general}/general")));
    assert_eq!(answer["body"]["web"]["page"], true);
    assert_eq!(answer["body"]["web"]["voice"], "counts");

    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    say(&member, &server, "general", "**hello** <script>alert(1)</script> [x](javascript:alert(2))").await;
    say(&member, &server, "secret", "still private").await;

    let (status, page) = server.text(&format!("ch/{general}/general")).await;
    assert_eq!(status, 200);
    assert!(page.contains("<strong>hello</strong>"));
    assert!(!page.contains("<script>alert"));
    assert!(!page.contains("javascript:"));
    assert!(!page.contains("<img src=x"), "a name is text");
    assert!(page.contains("&lt;img src=x onerror=alert(1)&gt;") || page.contains("&#60;img"), "{page}");
    assert!(!page.contains("before it was public"), "posts from before it was public stay off it");
    assert!(!page.contains(&member.did()), "authors by name, never by DID");

    // The private channel: as if it weren't there, and never listed.
    assert_eq!(server.text(&format!("ch/{secret}/secret")).await.0, 404);
    let (_, home) = server.text("").await;
    assert!(home.contains(&format!("ch/{general}/general")));
    assert!(!home.contains(&secret));
    let (_, sitemap) = server.text("sitemap.xml").await;
    assert!(!sitemap.contains(&secret));

    // With its history, the earlier post shows too.
    admin.community("update-channel", json!({ "channel": general, "web": { "public": true, "history": true } })).await;
    assert!(server.text(&format!("ch/{general}/general")).await.1.contains("before it was public"));

    // A member signed in sees the private channel, and the page isn't cached for anyone.
    let (cookie, _) = server.session(&member.did());
    let response = server.http.get(format!("{}ch/{secret}/secret", server.url)).header(header::COOKIE, cookie).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.headers()[header::CACHE_CONTROL].to_str().unwrap().contains("private"));
    assert_eq!(response.headers()["x-robots-tag"], "noindex");
    assert!(response.text().await.unwrap().contains("nobody outside sees this"));
}

#[tokio::test]
async fn a_member_signed_in_posts_replies_and_reacts_from_the_web_as_from_the_app() {
    let server = start(Options::default()).await;
    let (admin, member) = with_channels(&server).await;
    member.tell("https://didcomm.org/user-profile/1.0/profile", json!({ "profile": { "displayName": "Bob" } })).await;
    let general = server.channel_id("general");
    admin.community("update-channel", json!({ "channel": general, "web": { "public": true } })).await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let page = format!("ch/{general}/general");
    let (cookie, csrf) = server.session(&member.did());
    // (A form is sent from the web view's own pages: its origin.)
    let origin = server.url.trim_end_matches('/').to_string();
    let as_member = |method: reqwest::Method, path: String| server.http.request(method, format!("{}{path}", server.url)).header("cookie", cookie.clone()).header("origin", origin.clone());

    // Nobody signed in has a form; Bob does.
    assert!(!server.text(&page).await.1.contains("id=\"compose\""));
    let html = as_member(reqwest::Method::GET, page.clone()).send().await.unwrap().text().await.unwrap();
    assert!(html.contains("id=\"compose\"") && html.contains("data-live="), "{html}");

    // A form that isn't from here is refused; his is posted, as his.
    let forged = as_member(reqwest::Method::POST, format!("ch/{general}/post")).form(&[("csrf", "nope"), ("content", "x")]).send().await.unwrap();
    assert_eq!(forged.status(), 403);
    let posted = as_member(reqwest::Method::POST, format!("ch/{general}/post")).form(&[("csrf", csrf.as_str()), ("content", "Hello from the web")]).send().await.unwrap();
    assert_eq!(posted.status(), 303, "{:?}", posted.text().await);
    let store = &server.state.community.store;
    let first = store.post_at(&general, 1).unwrap().unwrap();
    assert_eq!((first.content.as_str(), first.author_did.as_str()), ("Hello from the web", member.did().as_str()));

    // A reply names what it answers; a reaction goes on and comes off.
    let reply = as_member(reqwest::Method::POST, format!("ch/{general}/post")).form(&[("csrf", csrf.as_str()), ("content", "And again"), ("reply", "1")]).send().await.unwrap();
    assert_eq!(reply.status(), 303);
    assert_eq!(store.post_at(&general, 2).unwrap().unwrap().reply_to.as_deref(), Some(first.id.as_str()));
    for expected in [1, 0] {
        let reacted = as_member(reqwest::Method::POST, format!("ch/{general}/m/1/react")).form(&[("csrf", csrf.as_str()), ("emoji", "👍")]).send().await.unwrap();
        assert_eq!(reacted.status(), 303);
        let on = store.post_at(&general, 1).unwrap().unwrap().reactions.iter().find(|r| r.emoji == "👍").map_or(0, |r| r.count as usize);
        assert_eq!(on, expected);
    }

    // Refused as the app would be: timed out, it says so.
    store.set_timeout(&member.did(), Some(wyvrn_service::now() + 600), None).unwrap();
    let refused = as_member(reqwest::Method::POST, format!("ch/{general}/post")).form(&[("csrf", csrf.as_str()), ("content", "Let me in")]).send().await.unwrap();
    assert_eq!(refused.status(), 400);
    assert!(refused.text().await.unwrap().contains("timed out"));

    // The page hears the channel move on.
    let mut live = server.get(&format!("ch/{general}/live")).await;
    assert_eq!(live.headers()["content-type"], "text/event-stream");
    let first_event = tokio::time::timeout(std::time::Duration::from_secs(5), live.chunk()).await.unwrap().unwrap().unwrap();
    let said = String::from_utf8_lossy(&first_event);
    assert!(said.contains("event: channel") && said.contains("\"seq\":2"), "{said}");
}

/// The next server-sent event of `kind` on `live`, its data.
async fn next_event(live: &mut reqwest::Response, kind: &str) -> String {
    let wanted = format!("event: {kind}\n");
    loop {
        let chunk = tokio::time::timeout(std::time::Duration::from_secs(10), live.chunk()).await.unwrap_or_else(|_| panic!("a {kind} event within ten seconds")).unwrap().unwrap();
        let said = String::from_utf8_lossy(&chunk).to_string();
        for event in said.split("\n\n") {
            if let Some(rest) = event.trim_start().strip_prefix(&wanted) {
                return rest.trim_start_matches("data: ").trim().to_string();
            }
        }
    }
}

#[tokio::test]
async fn a_channels_live_page_hears_who_comes_into_voice_and_goes() {
    let server = start(Options { voice: true, ..Options::default() }).await;
    let (admin, member) = with_channels(&server).await;
    member.tell("https://didcomm.org/user-profile/1.0/profile", json!({ "profile": { "displayName": "Bob" } })).await;
    let general = server.channel_id("general");
    admin.community("update-channel", json!({ "channel": general, "web": { "public": true } })).await;
    let made = admin.community("create-channel", json!({ "name": "Lounge", "kind": "voice" })).await;
    let lounge = made["body"]["created"].as_str().expect("a voice channel").to_string();
    admin.community("create-channel", json!({ "name": "Backroom", "kind": "voice" })).await;

    // Not on the web until an admin puts it there, in the `web` workflow, where
    // it is ticked or not; one not named in what is saved stays as it was.
    let (_, page) = server.text(&format!("ch/{general}/general")).await;
    assert!(!page.contains("Lounge"), "{page}");
    let id = uuid::Uuid::new_v4().to_string();
    let started = admin.ask(&format!("{W}start"), json!({ "template_id": "web", "instance_id": id })).await;
    assert!(started.to_string().contains(&format!("\"voice:{lounge}\"")), "{started}");
    assert!(started.to_string().contains("Backroom"), "{started}");
    let saved = admin.ask(&format!("{W}advance"), json!({ "instance_id": id, "event": "save", "input": { format!("voice:{lounge}"): true, "css": "" } })).await;
    assert_eq!(saved["body"]["state"], "form", "{saved}");
    let (_, page) = server.text(&format!("ch/{general}/general")).await;
    assert!(page.contains("Lounge") && !page.contains("Backroom"), "{page}");
    let widget: Value = server.get("widget.json").await.json().await.unwrap();
    assert_eq!(widget["in_voice"], 0);
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;

    // Counts, to anyone (the default): nobody, then one.
    let mut live = server.get(&format!("ch/{general}/live")).await;
    assert_eq!(next_event(&mut live, "voice").await, r#"[["Lounge",0,[]]]"#);
    let joined = member.ask("https://wyvrn.app/community-voice/1.0/join", json!({ "channel": lounge })).await;
    assert!(joined["body"]["participant"].is_string(), "{joined}");
    assert_eq!(next_event(&mut live, "voice").await, r#"[["Lounge",1,[]]]"#);
    let widget: Value = server.get("widget.json").await.json().await.unwrap();
    assert_eq!(widget["in_voice"], 1);

    // Names, to a member signed in, who sees every voice channel; and gone again.
    admin.community("set-web", json!({ "voice": "names" })).await;
    let (cookie, _) = server.session(&admin.did());
    let mut theirs = server.http.get(format!("{}ch/{general}/live", server.url)).header(header::COOKIE, cookie).send().await.unwrap();
    // (Both; made in the same second, they may come in either order.)
    let rooms = |said: String| -> Vec<Value> {
        let mut rooms: Vec<Value> = serde_json::from_str(&said).unwrap();
        rooms.sort_by_key(|room| room[0].as_str().unwrap_or_default().to_string());
        rooms
    };
    assert_eq!(rooms(next_event(&mut theirs, "voice").await), [json!(["Backroom", 0, []]), json!(["Lounge", 1, ["Bob"]])]);
    member.tell("https://wyvrn.app/community-voice/1.0/leave", json!({ "channel": lounge })).await;
    assert_eq!(rooms(next_event(&mut theirs, "voice").await), [json!(["Backroom", 0, []]), json!(["Lounge", 0, []])]);

    // Taken off again: unticked.
    let saved = admin.ask(&format!("{W}advance"), json!({ "instance_id": id, "event": "save", "input": { format!("voice:{lounge}"): false, "css": "" } })).await;
    assert_eq!(saved["body"]["state"], "form", "{saved}");
    let (_, page) = server.text(&format!("ch/{general}/general")).await;
    assert!(!page.contains("Lounge"), "{page}");
}

#[tokio::test]
async fn a_webhooks_post_shows_as_from_an_app_with_its_embeds_its_pictures_through_here() {
    let server = start(Options::default()).await;
    let (admin, _member) = with_channels(&server).await;
    let general = server.channel_id("general");
    admin.community("update-channel", json!({ "channel": general, "web": { "public": true } })).await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let store = &server.state.community.store;
    let author = store.member(&admin.did()).unwrap().unwrap();
    let post = store.add_post(&general, "w1", "Build finished", &author, None, None, chrono::Utc::now().timestamp()).unwrap();
    store
        .set_post_extra(
            &post.id,
            &json!({
                "webhook": { "id": "h1", "name": "CI" },
                "embeds": [{ "title": "Build #42", "url": "https://ci.example/42", "description": "All **green**", "color": 3066993,
                             "fields": [{ "name": "Tests", "value": "1203 passed", "inline": true }],
                             "image": { "url": "https://ci.example/chart.png" }, "footer": { "text": "main <b>" } }]
            }),
        )
        .unwrap();
    let (status, html) = server.text(&format!("ch/{general}/general")).await;
    assert_eq!(status, 200);
    assert!(html.contains("class=\"app-badge\""), "{html}");
    assert!(html.contains("Build #42") && html.contains("href=\"https://ci.example/42\""));
    assert!(html.contains("<strong>green</strong>"));
    assert!(html.contains("border-left-color: #2ecc71"));
    assert!(html.contains("<dt>Tests</dt>") && html.contains("1203 passed"));
    // The footer is text; the picture comes through this server, never straight from elsewhere.
    assert!(html.contains("main &#60;b&#62;") || html.contains("main &lt;b&gt;"));
    assert!(!html.contains("src=\"https://ci.example/chart.png\""));
    assert!(html.contains("class=\"embed-image\" src=\"/i/") || html.contains("class=\"embed-image\" src=\""));
}

#[tokio::test]
async fn every_channel_everyone_may_see_is_public_while_they_may() {
    let server = start(Options { public: "everyone", ..Options::default() }).await;
    let (admin, member) = with_channels(&server).await;
    say(&member, &server, "general", "said before anything was chosen").await;
    let (general, secret) = (server.channel_id("general"), server.channel_id("secret"));

    // Both are public, with everything said in them, and the community says why.
    let told = member.community("join", json!({})).await["body"].clone();
    assert_eq!(told["web"]["public_channels"], "everyone");
    let (status, page) = server.text(&format!("ch/{general}/general")).await;
    assert_eq!(status, 200);
    assert!(page.contains("said before anything was chosen"));
    assert_eq!(server.text(&format!("ch/{secret}/secret")).await.0, 200);

    // Made private, it is off the web at once; open again, back on it.
    // (As "Make private" in its permissions does.)
    server.state.community.store.set_override(&secret, "everyone", &[], &["view_channel".to_string()]).unwrap();
    assert_eq!(server.text(&format!("ch/{secret}/secret")).await.0, 404);
    let (_, home) = server.text("").await;
    assert!(home.contains(&general) && !home.contains(&secret), "{home}");

    // Only those chosen, when an admin says so: none, then.
    let refused = member.community("set-web", json!({ "public_channels": "chosen" })).await;
    assert_eq!(refused["body"]["code"], "e.p.trust.not-authorized");
    admin.community("set-web", json!({ "public_channels": "chosen" })).await;
    assert_eq!(server.text(&format!("ch/{general}/general")).await.0, 404);
    assert_eq!(admin.community("set-web", json!({ "public_channels": "all" })).await["body"]["code"], "e.p.msg.invalid-web");
}

#[tokio::test]
async fn permalinks_follow_renames_and_a_post_taken_back_is_gone() {
    let server = start(Options::default()).await;
    let (admin, member) = with_channels(&server).await;
    let general = server.channel_id("general");
    admin.community("update-channel", json!({ "channel": general, "web": { "public": true, "history": true } })).await;
    let posted = say(&member, &server, "general", "the first").await;
    let seq = posted["body"]["seq"].as_i64().unwrap();

    let (status, page) = server.text(&format!("ch/{general}/m/{seq}")).await;
    assert_eq!(status, 200);
    assert!(page.contains("class=\"post focus\""));
    assert!(page.contains(&format!("<link rel=\"canonical\" href=\"{}ch/{general}/m/{seq}\">", server.url)));
    assert!(page.contains("DiscussionForumPosting"));
    assert!(page.contains(&format!("wyvrn://community?did={}&#38;channel={general}&#38;seq={seq}", url::form_urlencoded::byte_serialize(server.did.as_bytes()).collect::<String>())), "{page}");

    // The short link goes there.
    let short = server.get(&format!("m/{}", posted["body"]["id"].as_str().unwrap())).await;
    assert_eq!(short.status(), 303);
    assert!(short.headers()[header::LOCATION].to_str().unwrap().ends_with(&format!("ch/{general}/m/{seq}")));

    // Renamed: its old name's address is moved for good.
    admin.community("update-channel", json!({ "channel": general, "name": "lobby" })).await;
    let moved = server.get(&format!("ch/{general}/general")).await;
    assert_eq!(moved.status(), 308);
    assert!(moved.headers()[header::LOCATION].to_str().unwrap().ends_with(&format!("ch/{general}/lobby")));

    // Taken back: gone.
    member.ask("https://wyvrn.app/message-edits/1.0/delete", json!({ "to": { "id": posted["body"]["id"] } })).await;
    let (status, _) = server.text(&format!("ch/{general}/m/{seq}")).await;
    assert!(status == 410 || status == 404, "{status}");
}

#[tokio::test]
async fn absolute_addresses_come_from_the_settings_never_the_request() {
    let server = start(Options { web_url: Some("https://example.com/forum/"), ..Options::default() }).await;
    let (admin, _) = with_channels(&server).await;
    let general = server.channel_id("general");
    admin.community("update-channel", json!({ "channel": general, "web": { "public": true } })).await;

    // A proxy that takes the prefix off, and one that doesn't: the same page.
    for path in [format!("ch/{general}/general"), format!("forum/ch/{general}/general")] {
        let response = server.http.get(format!("{}{path}", server.url)).header(header::HOST, "evil.example").header("x-forwarded-host", "evil.example").header("x-forwarded-prefix", "/evil").send().await.unwrap();
        assert_eq!(response.status(), 200, "{path}");
        let page = response.text().await.unwrap();
        assert!(page.contains(&format!("<link rel=\"canonical\" href=\"https://example.com/forum/ch/{general}/general\">")), "{page}");
        assert!(!page.contains("evil.example"));
        assert!(page.contains("href=\"../../assets/web.css?v="), "links inside are relative");
    }
    let bare = server.get("forum").await;
    assert_eq!(bare.status(), 308);
    assert_eq!(bare.headers()[header::LOCATION], "forum/");
    assert_eq!(server.text("forum/").await.0, 200);
    let (_, sitemap) = server.text("forum/sitemap.xml").await;
    assert!(sitemap.contains(&format!("<loc>https://example.com/forum/ch/{general}/general</loc>")));
    assert!(sitemap.contains("<loc>https://example.com/forum/</loc>"));
    let (_, robots) = server.text("robots.txt").await;
    assert!(robots.contains("Sitemap: https://example.com/forum/sitemap.xml"));
    assert!(robots.contains("Disallow: /forum/oauth/"));

    // A form posted from another origin than the web view's is refused.
    let refused = server.http.post(format!("{}sign-out", server.url)).header(header::ORIGIN, server.url.trim_end_matches('/')).form(&[("csrf", "x")]).send().await.unwrap();
    assert_eq!(refused.status(), 403);
    let fine = server.http.post(format!("{}sign-out", server.url)).header(header::ORIGIN, "https://example.com").form(&[("csrf", "x")]).send().await.unwrap();
    assert_eq!(fine.status(), 303);

    // The identity provider's issuer is the web view's address.
    let discovery: Value = server.http.get(format!("{}.well-known/openid-configuration", server.url)).send().await.unwrap().json().await.unwrap();
    assert_eq!(discovery["issuer"], "https://example.com/forum");
    assert_eq!(discovery["authorization_endpoint"], "https://example.com/forum/oauth/authorize");
}

#[tokio::test]
async fn the_theme_is_variables_then_the_override_but_never_on_sign_in() {
    let server = start(Options::default()).await;
    let store = &server.state.community.store;
    let theme = web::flows::Theme { accent_light: "#ff8800".into(), ..Default::default() };
    store.set_setting(web::THEME, &serde_json::to_string(&theme).unwrap()).unwrap();
    store.set_setting(web::CSS, ".post { outline: 1px solid hotpink; }").unwrap();
    let (_, css) = server.text("theme.css").await;
    assert!(css.contains("--accent: #ff8800"));
    assert!(css.contains("hotpink"));
    let (_, plain) = server.text("theme.css?plain").await;
    assert!(plain.contains("--accent: #ff8800"));
    assert!(!plain.contains("hotpink"), "no override on the sign-in and consent pages");
    let (_, sign_in) = server.text("sign-in").await;
    assert!(sign_in.contains("theme.css?plain"));
    assert!(sign_in.contains("id=\"signin\""));
}

#[tokio::test]
async fn admins_turn_the_page_off_and_choose_who_sees_voice() {
    let server = start(Options::default()).await;
    let (admin, member) = with_channels(&server).await;
    let refused = member.community("set-web", json!({ "page": false })).await;
    assert_eq!(refused["body"]["code"], "e.p.trust.not-authorized");
    let bad = admin.community("set-web", json!({ "voice": "everyone" })).await;
    assert_eq!(bad["body"]["code"], "e.p.msg.invalid-web");
    let answer = admin.community("set-web", json!({ "page": false, "voice": "names" })).await;
    assert_eq!(answer["body"]["web"]["page"], false);
    assert_eq!(answer["body"]["web"]["voice"], "names");
    let (_, text) = server.text("").await;
    assert!(text.starts_with("This is a Wyvrn Storm server"));
    assert_eq!(server.text("sign-in").await.0, 404);
    assert_eq!(server.text(".well-known/openid-configuration").await.0, 404);
}

#[tokio::test]
async fn a_members_picture_is_kept_and_shown_beside_their_posts() {
    let server = start(Options::default()).await;
    let (admin, member) = with_channels(&server).await;
    let general = server.channel_id("general");
    admin.community("update-channel", json!({ "channel": general, "web": { "public": true, "history": true } })).await;
    // A 1x1 PNG.
    let png = base64::engine::general_purpose::STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==").unwrap();
    let message = json!({
        "type": "https://didcomm.org/user-profile/1.0/profile",
        "body": { "profile": { "displayName": "Ada", "displayPicture": "#pfp" } },
        "attachments": [{ "id": "pfp", "media_type": "image/png", "data": { "base64": base64::engine::general_purpose::STANDARD.encode(&png) } }],
        "return_route": "all"
    });
    let _ = member.agent.send(&member.server, &message).await;
    say(&member, &server, "general", "hello").await;
    let (_, page) = server.text(&format!("ch/{general}/general")).await;
    let at = page.find("src=\"../../p/").expect("a picture beside the post");
    let token: String = page[at + 13..].chars().take_while(|c| *c != '"').collect();
    let picture = server.get(&format!("p/{token}")).await;
    assert_eq!(picture.status(), 200);
    assert_eq!(picture.headers()[header::CONTENT_TYPE], "image/png");
    assert_eq!(picture.bytes().await.unwrap().to_vec(), png);
    assert_eq!(server.text("p/not-a-token").await.0, 404);
}

#[tokio::test]
async fn too_many_requests_from_one_address_are_slowed() {
    let server = start(Options { limit: 3, counted: true, ..Options::default() }).await;
    for _ in 0..3 {
        assert_eq!(server.text("robots.txt").await.0, 200);
    }
    assert_eq!(server.text("robots.txt").await.0, 429);
}

#[tokio::test]
async fn a_sign_in_request_is_signed_by_the_community_for_its_origin() {
    let server = start(Options::default()).await;
    let asked: Value = server.get("sign-in/request").await.json().await.unwrap();
    match &server.state.did_document {
        // A did:web community signs its request, for its origin alone.
        Some(published) => {
            assert_eq!(asked["request"]["protocol"], "openid4vp-v1-signed");
            let compact = asked["request"]["data"]["request"].as_str().unwrap();
            let jws = wyvrn_sign_in::jws::Jws::parse(compact).unwrap();
            assert_eq!(jws.payload["expected_origins"], json!([server.url.trim_end_matches('/')]));
            assert_eq!(jws.payload["client_id"], format!("decentralized_identifier:{}", published.did()));
        }
        // One without (plain HTTP, here) asks unsigned: the browser vouches for the origin.
        None => {
            assert_eq!(asked["request"]["protocol"], "openid4vp-v1-unsigned");
            assert!(asked["request"]["data"]["nonce"].as_str().is_some_and(|n| n.len() >= 16));
        }
    }
    let answer = server.http.post(format!("{}sign-in/response", server.url)).header(header::ORIGIN, server.url.trim_end_matches('/')).json(&json!({ "id": "nope", "data": {} })).send().await.unwrap();
    assert_eq!(answer.status(), 404);
}

/// A website's PKCE pair.
fn pkce() -> (String, String) {
    let verifier = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

fn query_of(url: &str) -> std::collections::HashMap<String, String> {
    url::Url::parse(url).unwrap().query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect()
}

#[tokio::test]
async fn a_website_signs_a_member_in_with_the_community() {
    let server = start(Options::default()).await;
    let (_admin, member) = with_channels(&server).await;
    member.tell("https://didcomm.org/user-profile/1.0/profile", json!({ "profile": { "displayName": "Ada" } })).await;
    let store = &server.state.community.store;
    let secret = "wiki-secret";
    store.add_client(&Client { id: "wiki".into(), kind: "registered".into(), name: "The Wiki".into(), secret: Some(web::store::hashed(secret)), redirect_uris: vec!["https://wiki.example/cb".into()], created: 1, created_by: None }).unwrap();
    let (verifier, challenge) = pkce();
    let authorize = format!("oauth/authorize?client_id=wiki&redirect_uri={}&response_type=code&scope=openid%20profile%20roles%20did&state=s1&nonce=n1&code_challenge={challenge}&code_challenge_method=S256", url::form_urlencoded::byte_serialize(b"https://wiki.example/cb").collect::<String>());

    // A redirect address it didn't register is stopped here, not followed.
    let wrong = server.get(&authorize.replace("wiki.example%2Fcb", "evil.example%2Fcb")).await;
    assert_eq!(wrong.status(), 400);
    // Not signed in: to the sign-in page, and back here after.
    let to_sign_in = server.get(&authorize).await;
    assert_eq!(to_sign_in.status(), 303);
    assert!(to_sign_in.headers()[header::LOCATION].to_str().unwrap().starts_with("../sign-in?return_to=oauth%2Fauthorize"));

    // Signed in: the consent page, saying who asks and what it is told.
    let (cookie, csrf) = server.session(&member.did());
    let consent = server.http.get(format!("{}{authorize}", server.url)).header(header::COOKIE, &cookie).send().await.unwrap();
    assert_eq!(consent.status(), 200);
    assert!(consent.headers()[header::CONTENT_SECURITY_POLICY].to_str().unwrap().contains("form-action 'self' https://wiki.example"));
    let page = consent.text().await.unwrap();
    assert!(page.contains("The Wiki"));
    assert!(page.contains("Verified"));
    assert!(page.contains("Your roles in this Storm"));

    // Allowed: back to the website with a code.
    let fields = [("client_id", "wiki"), ("redirect_uri", "https://wiki.example/cb"), ("response_type", "code"), ("scope", "openid profile roles did"), ("state", "s1"), ("nonce", "n1"), ("code_challenge", challenge.as_str()), ("code_challenge_method", "S256"), ("csrf", csrf.as_str()), ("decision", "allow")];
    let forged = server.http.post(format!("{}oauth/authorize", server.url)).header(header::COOKIE, &cookie).header(header::ORIGIN, server.url.trim_end_matches('/')).form(&[("csrf", "wrong"), ("decision", "allow")]).send().await.unwrap();
    assert_eq!(forged.status(), 403);
    // The consent form is held to the web view's origin, as every form is (STORM-17).
    let elsewhere = server.http.post(format!("{}oauth/authorize", server.url)).header(header::COOKIE, &cookie).header(header::ORIGIN, "https://evil.example").form(&fields).send().await.unwrap();
    assert_eq!(elsewhere.status(), 403);
    assert!(elsewhere.text().await.unwrap().contains("Not from here"));
    let allowed = server.http.post(format!("{}oauth/authorize", server.url)).header(header::COOKIE, &cookie).header(header::ORIGIN, server.url.trim_end_matches('/')).form(&fields).send().await.unwrap();
    assert_eq!(allowed.status(), 303);
    let back = query_of(allowed.headers()[header::LOCATION].to_str().unwrap());
    assert_eq!(back["state"], "s1");
    assert_eq!(back["iss"], server.url.trim_end_matches('/'));
    let code = back["code"].clone();

    // The website's server exchanges it: a wrong verifier is refused.
    let token_at = format!("{}oauth/token", server.url);
    let wrong_verifier = server.http.post(&token_at).basic_auth("wiki", Some(secret)).form(&[("grant_type", "authorization_code"), ("code", code.as_str()), ("redirect_uri", "https://wiki.example/cb"), ("code_verifier", "x".repeat(50).as_str())]).send().await.unwrap();
    assert_eq!(wrong_verifier.status(), 400);
    // (That used the code: a website that got it wrong starts again.)
    let (verifier2, challenge2) = pkce();
    let fields2: Vec<(&str, &str)> = fields.iter().map(|(k, v)| if *k == "code_challenge" { (*k, challenge2.as_str()) } else { (*k, *v) }).collect();
    let _ = verifier;
    let allowed = server.http.post(format!("{}oauth/authorize", server.url)).header(header::COOKIE, &cookie).header(header::ORIGIN, server.url.trim_end_matches('/')).form(&fields2).send().await.unwrap();
    let code = query_of(allowed.headers()[header::LOCATION].to_str().unwrap())["code"].clone();
    let tokens: Value = server.http.post(&token_at).basic_auth("wiki", Some(secret)).form(&[("grant_type", "authorization_code"), ("code", code.as_str()), ("redirect_uri", "https://wiki.example/cb"), ("code_verifier", verifier2.as_str())]).send().await.unwrap().json().await.unwrap();
    let id_token = tokens["id_token"].as_str().unwrap_or_else(|| panic!("{tokens}"));
    let access = tokens["access_token"].as_str().unwrap();

    // The id token checks against the published keys, and says what was allowed.
    let jwks: Value = server.get("oauth/jwks").await.json().await.unwrap();
    let jws = wyvrn_sign_in::jws::Jws::parse(id_token).unwrap();
    let key = jwks["keys"].as_array().unwrap().iter().find(|k| k["kid"].as_str() == jws.kid()).unwrap();
    jws.verify(&wyvrn_sign_in::keys::PublicKey::from_jwk(key).unwrap()).unwrap();
    assert_eq!(jws.payload["iss"], server.url.trim_end_matches('/'));
    assert_eq!(jws.payload["aud"], "wiki");
    assert_eq!(jws.payload["nonce"], "n1");
    assert_eq!(jws.payload["name"], "Ada");
    assert_eq!(jws.payload["did"], member.did());
    assert!(jws.payload["roles"].is_array());
    let sub = jws.payload["sub"].as_str().unwrap().to_string();
    assert_ne!(sub, member.did());

    // The code once only: used again, it gets nothing, and what it got is taken back.
    let again = server.http.post(&token_at).basic_auth("wiki", Some(secret)).form(&[("grant_type", "authorization_code"), ("code", code.as_str()), ("redirect_uri", "https://wiki.example/cb"), ("code_verifier", verifier2.as_str())]).send().await.unwrap();
    assert_eq!(again.status(), 400);
    let info = server.http.get(format!("{}oauth/userinfo", server.url)).bearer_auth(access).send().await.unwrap();
    assert_eq!(info.status(), 401);

    // Signing in again is a redirect and back: consent is remembered.
    let (verifier3, challenge3) = pkce();
    let again = server.http.get(format!("{}{}", server.url, authorize.replace(&challenge, &challenge3))).header(header::COOKIE, &cookie).send().await.unwrap();
    assert_eq!(again.status(), 303);
    let code = query_of(again.headers()[header::LOCATION].to_str().unwrap())["code"].clone();
    let tokens: Value = server.http.post(&token_at).form(&[("grant_type", "authorization_code"), ("code", code.as_str()), ("redirect_uri", "https://wiki.example/cb"), ("code_verifier", verifier3.as_str()), ("client_id", "wiki"), ("client_secret", secret)]).send().await.unwrap().json().await.unwrap();
    let access = tokens["access_token"].as_str().unwrap();
    let info: Value = server.http.get(format!("{}oauth/userinfo", server.url)).bearer_auth(access).send().await.unwrap().json().await.unwrap();
    assert_eq!(info["sub"], sub, "the same id at the same website");
    assert_eq!(info["name"], "Ada");

    // Taken back by the member: its token stops working.
    let mkey = store.member_key(&member.did()).unwrap();
    assert!(store.revoke_consent(&mkey, "wiki").unwrap());
    assert_eq!(server.http.get(format!("{}oauth/userinfo", server.url)).bearer_auth(access).send().await.unwrap().status(), 401);

    // A wrong secret is no website at all.
    let bad = server.http.post(&token_at).basic_auth("wiki", Some("nope")).form(&[("grant_type", "authorization_code"), ("code", "x")]).send().await.unwrap();
    assert_eq!(bad.status(), 401);
}

#[tokio::test]
async fn websites_register_themselves_only_where_an_admin_allows_and_are_unverified() {
    let server = start(Options::default()).await;
    let (admin, member) = with_channels(&server).await;
    let register = |body: Value| server.http.post(format!("{}oauth/register", server.url)).json(&body).send();
    assert_eq!(register(json!({ "redirect_uris": ["https://app.example/cb"], "client_name": "App" })).await.unwrap().status(), 403);

    // The admin turns it on, through the `web` workflow.
    let id = uuid::Uuid::new_v4().to_string();
    let started = admin.ask(&format!("{W}start"), json!({ "template_id": "web", "instance_id": id })).await;
    assert_eq!(started["body"]["state"], "form", "{started}");
    let saved = admin.ask(&format!("{W}advance"), json!({ "instance_id": id, "event": "save", "input": { "dynamic": true, "radius": "8", "font": "serif", "accent_light": "#123456", "css": "" } })).await;
    assert_eq!(saved["body"]["state"], "form", "{saved}");
    let blocked = admin.ask(&format!("{W}advance"), json!({ "instance_id": id, "event": "save", "input": { "css": "@import url(https://evil.example/x.css);" } })).await;
    assert!(blocked["type"].as_str().unwrap().ends_with("problem-report"), "{blocked}");
    let refused = member.ask(&format!("{W}start"), json!({ "template_id": "web", "instance_id": uuid::Uuid::new_v4().to_string() })).await;
    assert!(refused["type"].as_str().unwrap().ends_with("problem-report"));

    assert!(register(json!({ "redirect_uris": ["http://app.example/cb"], "client_name": "App" })).await.unwrap().status().is_client_error(), "only https, or localhost");
    let registered = register(json!({ "redirect_uris": ["https://app.example/cb"], "client_name": "App", "token_endpoint_auth_method": "none" })).await.unwrap();
    assert_eq!(registered.status(), 201);
    let registered: Value = registered.json().await.unwrap();
    assert!(registered.get("client_secret").is_none());
    let client_id = registered["client_id"].as_str().unwrap();

    let (cookie, _) = server.session(&member.did());
    let (_, challenge) = pkce();
    let consent = server.http.get(format!("{}oauth/authorize?client_id={client_id}&redirect_uri=https%3A%2F%2Fapp.example%2Fcb&response_type=code&scope=openid&code_challenge={challenge}&code_challenge_method=S256", server.url)).header(header::COOKIE, &cookie).send().await.unwrap();
    let page = consent.text().await.unwrap();
    assert!(page.contains("Unverified"), "{page}");
    assert!(page.contains("https://app.example"));

    // And the theme saved shows in its stylesheet.
    let (_, css) = server.text("theme.css").await;
    assert!(css.contains("--radius: 8px"));
    assert!(css.contains("Source Serif 4"));
    assert!(css.contains("--accent: #123456"));
}

#[tokio::test]
async fn custom_emoji_and_stickers_are_shown_through_the_community_and_gifs_from_klipy() {
    use sha2::{Digest, Sha256};
    wyvrn_community::web::outside::allow_private_hosts();
    // A pack host: one file that is what its name says, one that isn't.
    let picture = b"\x89PNG\r\n\x1a\na very small picture".to_vec();
    let stem: String = Sha256::digest(&picture).iter().map(|b| format!("{b:02x}")).collect::<String>()[..32].to_string();
    let liar = "0123456789abcdef0123456789abcdef";
    // Peers here are on this machine: the agent POSTs to public addresses only, unless told (LIB-4).
    didcomm_agent::allow_private_hosts();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pack = format!("http://{}/pack", listener.local_addr().unwrap());
    let fetched = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (served, counted) = (picture.clone(), fetched.clone());
    let app = Router::new().route(
        "/pack/{file}",
        axum::routing::get(move |axum::extract::Path(file): axum::extract::Path<String>| {
            let (served, counted) = (served.clone(), counted.clone());
            async move {
                counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if file.ends_with(".png") { served } else { Vec::new() }
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let server = start(Options::default()).await;
    let (admin, _member) = with_channels(&server).await;
    let general = server.channel_id("general");
    admin.community("update-channel", json!({ "channel": general, "web": { "public": true, "history": true } })).await;
    say(&admin, &server, "general", &format!("hello ![party]({pack}/{stem}.png) there")).await;
    say(&admin, &server, "general", &format!("![party]({pack}/{stem}.png)")).await;
    say(&admin, &server, "general", &format!("![fake]({pack}/{liar}.png)")).await;
    say(&admin, &server, "general", "https://static.klipy.com/ii/abc/7a/be/t0TOtOCr.webp").await;
    let sha256: String = Sha256::digest(&picture).iter().map(|b| format!("{b:02x}")).collect();
    let sticker = json!({ "pack": pack, "id": stem, "file": format!("{stem}.png"), "media_type": "image/png", "width": 512, "height": 512, "sha256": sha256, "emoji": "🎉" });
    let posted = admin
        .community(
            "post",
            json!({
                "channel": general,
                "id": uuid::Uuid::new_v4().to_string(),
                "content": "🎉",
                "media": [{ "attachment": "s", "kind": "sticker", "sticker": sticker }],
                "attachments": [{ "id": "s", "media_type": "image/png", "data": { "links": [format!("{pack}/{stem}.png")], "hash": "the multihash the app sends" } }],
            }),
        )
        .await;
    assert_eq!(posted["type"], format!("{C}posted"), "{posted}");

    let response = server.get(&format!("ch/{general}/general")).await;
    let policy = response.headers()["content-security-policy"].to_str().unwrap().to_string();
    assert!(policy.contains("img-src 'self' data: https://static.klipy.com"), "{policy}");
    let page = response.text().await.unwrap();
    // The GIF from KLIPY, as itself; emoji and the sticker at this server, never at the pack.
    assert!(page.contains("<img class=\"gif\" src=\"https://static.klipy.com/ii/abc/7a/be/t0TOtOCr.webp\""), "{page}");
    assert!(page.contains("class=\"emoji\""), "{page}");
    assert!(page.contains("class=\"content giant-emoji few\""), "a post of nothing but emoji is drawn large");
    assert!(page.contains("class=\"sticker\""), "{page}");
    assert!(!page.contains(&format!("src=\"{pack}")), "nothing is fetched from the pack by a visitor");
    // (Addresses on a page are relative to it: `../../x/...` from a channel's.)
    let hrefs: Vec<String> = page
        .split("src=\"")
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .filter_map(|src| src.find("x/").map(|at| format!("/{}", &src[at..])))
        .map(|src| src.replace("&amp;", "&"))
        .collect();
    let good = hrefs.iter().find(|h| h.contains(&stem)).expect("a picture at this server").clone();
    let bad = hrefs.iter().find(|h| h.contains(liar)).expect("the other one too").clone();

    // Served from here once fetched, and fetched once.
    let shown = server.get(good.trim_start_matches('/')).await;
    assert_eq!(shown.status(), 200);
    assert_eq!(shown.headers()["content-type"], "image/png");
    assert_eq!(shown.bytes().await.unwrap().to_vec(), picture);
    let before = fetched.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(server.get(good.trim_start_matches('/')).await.status(), 200);
    assert_eq!(fetched.load(std::sync::atomic::Ordering::Relaxed), before, "kept, not fetched again");
    // A file that isn't what its name says isn't shown.
    assert_eq!(server.get(bad.trim_start_matches('/')).await.status(), 404);
    // Only what this server signed is fetched: another address, or a made-up key, is nothing.
    let forged = good.replace(&pack.replace(':', "%3A").replace('/', "%2F"), "http%3A%2F%2F127.0.0.1%3A1%2Fpack");
    assert_ne!(forged, good);
    assert_eq!(server.get(forged.trim_start_matches('/')).await.status(), 404);
    let unsigned = format!("{}key=00000000000000000000000000000000", good.split("key=").next().unwrap());
    assert_eq!(server.get(unsigned.trim_start_matches('/')).await.status(), 404);
}

#[tokio::test]
async fn links_have_previews_runs_are_cozy_and_reactions_show_custom_emoji() {
    wyvrn_community::web::outside::allow_private_hosts();
    // A site with a page that says what it is, and its picture.
    let picture = b"\xFF\xD8\xFF\xE0 a small jpeg".to_vec();
    // Peers here are on this machine: the agent POSTs to public addresses only, unless told (LIB-4).
    didcomm_agent::allow_private_hosts();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let site = format!("http://{}", listener.local_addr().unwrap());
    let page = format!(
        "<html><head><title>Ignored</title><meta property=\"og:site_name\" content=\"The Site\"><meta property=\"og:title\" content=\"A &amp; story\"><meta property=\"og:description\" content=\"What happened.\"><meta property=\"og:image\" content=\"{site}/picture.jpg\"></head><body>…</body></html>"
    );
    let (page_body, picture_body) = (page.clone(), picture.clone());
    let app = Router::new()
        .route("/story", axum::routing::get(move || { let page = page_body.clone(); async move { ([(axum::http::header::CONTENT_TYPE, "text/html")], page) } }))
        .route("/picture.jpg", axum::routing::get(move || { let picture = picture_body.clone(); async move { picture } }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let server = start(Options::default()).await;
    let (admin, member) = with_channels(&server).await;
    let general = server.channel_id("general");
    admin.community("update-channel", json!({ "channel": general, "web": { "public": true, "history": true } })).await;
    // Three posts in a row by one person: one run. Then someone else.
    say(&member, &server, "general", &format!("look at this: {site}/story")).await;
    say(&member, &server, "general", "and another thing").await;
    let third = say(&member, &server, "general", "a third").await;
    say(&admin, &server, "general", "replying, as someone else").await;
    let custom = "![party](https://pack.example/0123456789abcdef0123456789abcdef.png)";
    let reacted = member.ask("https://wyvrn.app/message-reactions/1.0/reactions", json!({ "to": { "id": third["body"]["id"] }, "emoji": [custom, "🎉"] })).await;
    assert!(!reacted["type"].as_str().unwrap_or_default().ends_with("problem-report"), "{reacted}");

    let (_, html) = server.text(&format!("ch/{general}/general")).await;
    // The link is a link, with its preview under it.
    assert!(html.contains(&format!("<a href=\"{site}/story\"")), "{html}");
    assert!(html.contains("<div class=\"link-card-site\">The Site</div>"), "{html}");
    assert!(html.contains("A &amp; story") || html.contains("A &#38; story"), "{html}");
    assert!(html.contains("What happened."));
    assert!(!html.contains(&format!("src=\"{site}")), "the page's picture is shown from here, never from the site");
    let picture_src = html.split("src=\"").skip(1).filter_map(|rest| rest.split('"').next()).find(|src| src.contains("i/u")).expect("the preview's picture").replace("&amp;", "&").replace("&#38;", "&");
    let picture_path = picture_src.trim_start_matches("../").to_string();
    let shown = server.get(&picture_path).await;
    assert_eq!(shown.status(), 200);
    assert_eq!(shown.headers()["content-type"], "image/jpeg");
    assert_eq!(shown.bytes().await.unwrap().to_vec(), picture);
    // A changed address isn't fetched.
    assert_eq!(server.get(&picture_path.replace("picture.jpg", "story")).await.status(), 404);

    // The run: the second and third posts carry on the first.
    assert_eq!(html.matches("class=\"post continued\"").count(), 2, "{html}");
    // The custom emoji reaction is its picture, through this server.
    assert!(html.contains("<img class=\"emoji\" src=\"") && html.contains("alt=\":party:\""), "{html}");
    assert!(!html.contains("src=\"https://pack.example"), "{html}");
}

#[tokio::test]
async fn the_stylesheet_and_script_are_named_by_version_and_kept_for_good() {
    let server = start(Options::default()).await;
    let (_, home) = server.text("").await;
    let version = home.split("assets/web.css?v=").nth(1).and_then(|rest| rest.split('"').next()).expect("a versioned stylesheet").to_string();
    assert!(home.contains(&format!("assets/web.js?v={version}")));
    let kept = server.get(&format!("assets/web.css?v={version}")).await;
    assert_eq!(kept.headers()[header::CACHE_CONTROL], "public, max-age=31536000, immutable");
    // Asked for without it (a page from before the update), for an hour only.
    assert_eq!(server.get("assets/web.css").await.headers()[header::CACHE_CONTROL], "public, max-age=3600");
}

#[tokio::test]
async fn a_public_wiki_shows_its_pages_as_they_now_read() {
    use base64::Engine;
    use yrs::{Doc, ReadTxn, StateVector, Text, Transact, Xml, XmlTextPrelim};
    let server = start(Options::default()).await;
    let (admin, _) = with_channels(&server).await;
    let wiki = admin.community("create-channel", json!({ "name": "handbook", "kind": "wiki" })).await["body"]["created"].as_str().unwrap().to_string();
    let page = admin.community("wiki-create-page", json!({ "channel": wiki, "title": "Rules" })).await["body"]["created"].as_str().unwrap().to_string();
    let doc = Doc::with_client_id(77);
    let root = doc.get_or_insert_text("content");
    {
        let mut txn = doc.transact_mut();
        for (n, line) in ["# Be kind", "<script>alert(1)</script>"].iter().enumerate() {
            let p = root.insert_embed(&mut txn, n as u32, XmlTextPrelim::new(*line));
            p.insert_attribute(&mut txn, "type", "paragraph");
        }
    }
    let update = base64::engine::general_purpose::STANDARD.encode(doc.transact().encode_state_as_update_v1(&StateVector::default()));
    admin.community("wiki-update", json!({ "page": page, "update": update, "client": 77 })).await;
    assert_eq!(server.text(&format!("ch/{wiki}/handbook")).await.0, 404);
    admin.community("update-channel", json!({ "channel": wiki, "web": { "public": true, "history": true } })).await;
    let (status, html) = server.text(&format!("ch/{wiki}/handbook")).await;
    assert_eq!(status, 200, "{html}");
    assert!(html.contains(">Rules</a>") && html.contains("<h1>Be kind</h1>"), "{html}");
    assert!(!html.contains("<script>alert"), "{html}");
}

#[tokio::test]
async fn a_public_calendar_lists_the_events_and_a_gallery_is_a_grid() {
    let server = start(Options { voice: true, ..Options::default() }).await;
    let (admin, _) = with_channels(&server).await;
    let created = |reply: Value| reply["body"]["created"].as_str().unwrap().to_string();
    let calendar = created(admin.community("create-channel", json!({ "name": "events", "kind": "calendar" })).await);
    let hidden = created(admin.community("create-channel", json!({ "name": "Back room", "kind": "voice" })).await);
    let soon = chrono::Utc::now() + chrono::Duration::days(2);
    let iso = |t: chrono::DateTime<chrono::Utc>| t.format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let made = admin.community("create-event", json!({ "title": "Board games", "description": "Bring **snacks** <script>x</script>", "start": iso(soon), "location": "The pub" })).await;
    assert!(made["body"]["event"]["event_id"].is_string(), "{made}");
    admin.community("create-event", json!({ "title": "Secret call", "start": iso(soon), "channel": hidden })).await;
    admin.community("update-channel", json!({ "channel": calendar, "web": { "public": true, "history": true } })).await;
    let (status, html) = server.text(&format!("ch/{calendar}/events")).await;
    assert_eq!(status, 200, "{html}");
    assert!(html.contains("<h2>Board games</h2>") && html.contains("The pub") && html.contains("<strong>snacks</strong>"), "{html}");
    // Its time is a <time> the page writes in the reader's zone.
    assert!(html.contains(&format!("datetime=\"{}\"", iso(soon))), "{html}");
    // An event in a voice channel the web doesn't show isn't there; nor is what it says run.
    assert!(!html.contains("Secret call") && !html.contains("<script>x"), "{html}");

    let gallery = created(admin.community("create-channel", json!({ "name": "art", "kind": "gallery" })).await);
    let picture = json!({ "channel": gallery, "id": "g1", "title": "Sunset", "content": "My drawing", "media": [{ "attachment": "f1" }], "attachments": [{ "id": "f1", "media_type": "image/png", "data": { "links": ["https://files.example/f/x"], "hash": "Qm1" } }] });
    admin.community("post", picture).await;
    admin.community("update-channel", json!({ "channel": gallery, "web": { "public": true, "history": true } })).await;
    let (status, html) = server.text(&format!("ch/{gallery}/art")).await;
    assert_eq!(status, 200, "{html}");
    assert!(html.contains("class=\"gallery\"") && html.contains("<strong>Sunset</strong>") && html.contains("<img src="), "{html}");
}

#[tokio::test]
async fn a_public_forum_says_which_section_each_thread_is_in_and_the_sections_it_is_inside() {
    let server = start(Options::default()).await;
    let (admin, _) = with_channels(&server).await;
    let forum = admin.community("create-channel", json!({ "name": "board", "kind": "forum" })).await["body"]["created"].as_str().unwrap().to_string();
    admin.community("update-channel", json!({ "channel": forum, "sections": [{ "id": "help", "name": "Help" }, { "id": "android", "name": "Android", "parent": "help" }], "web": { "public": true, "history": true } })).await;
    admin.community("post", json!({ "channel": forum, "id": "t1", "title": "Mic too quiet", "content": "Help!", "section": "android" })).await;
    admin.community("post", json!({ "channel": forum, "content": "Turn it up", "thread": "t1" })).await;
    let (status, html) = server.text(&format!("ch/{forum}/board")).await;
    assert_eq!(status, 200, "{html}");
    assert!(html.contains("Help › Android ·"), "{html}");
    let (status, html) = server.text(&format!("ch/{forum}/t/t1")).await;
    assert_eq!(status, 200, "{html}");
    assert!(html.contains("<p class=\"topic\">Help › Android</p>"), "{html}");
}

#[tokio::test]
async fn a_public_channel_has_a_feed_its_posts_are_searched_and_the_widget_shows_any_site_what_is_public() {
    let server = start(Options { public: "everyone", ..Options::default() }).await;
    let (admin, member) = with_channels(&server).await;
    // `secret` is for admins only: nothing of it on the web.
    let secret = server.channel_id("secret");
    server.state.community.store.set_override(&secret, wyvrn_community::roles::EVERYONE_ROLE, &[], &["view_channel".to_string()]).unwrap();
    say(&member, &server, "general", "the <dragon> rises").await;
    say(&admin, &server, "secret", "the dragon is secret").await;
    let general = server.channel_id("general");

    // An Atom feed, with what was said as text.
    let response = server.http.get(format!("{}ch/{general}/feed.atom", server.url)).send().await.unwrap();
    assert_eq!(response.headers()["content-type"], "application/atom+xml; charset=utf-8");
    let feed = response.text().await.unwrap();
    assert!(feed.contains("<feed xmlns=\"http://www.w3.org/2005/Atom\">") && feed.contains("the &lt;dragon&gt; rises") || feed.contains("&amp;lt;dragon&amp;gt;"), "{feed}");
    assert!(!feed.contains("<dragon>"));
    assert_eq!(server.text(&format!("ch/{secret}/feed.atom")).await.0, 404);
    // The channel's page names it.
    let (_, page) = server.text(&format!("ch/{general}/general")).await;
    assert!(page.contains("application/atom+xml") && page.contains("feed.atom"), "{page}");

    // Search: what anyone may read, and nothing else.
    let (status, found) = server.text("search?q=dragon").await;
    assert_eq!(status, 200);
    assert!(found.contains("rises") && !found.contains("is secret"), "{found}");

    // No did:webvh log in its own place, said so to a browser app's DID reader
    // (with CORS: refused for want of it, the reader stopped there).
    let response = server.http.get(format!("{}.well-known/did.jsonl", server.url)).header("origin", "https://chat.example").send().await.unwrap();
    assert_eq!(response.status(), 404);
    assert_eq!(response.headers()["access-control-allow-origin"], "*");

    // The widget: its facts open to every site, and a page any site may frame.
    let response = server.http.get(format!("{}widget.json", server.url)).send().await.unwrap();
    assert_eq!(response.headers()["access-control-allow-origin"], "*");
    let widget: Value = response.json().await.unwrap();
    assert_eq!(widget["name"], "The Workshop");
    assert!(widget["channels"].as_array().unwrap().iter().all(|c| c["name"] != "secret"));
    assert!(widget["recent"]["posts"][0]["text"].as_str().unwrap().contains("rises"), "{widget}");
    let response = server.http.get(format!("{}widget", server.url)).send().await.unwrap();
    assert!(response.headers().get("x-frame-options").is_none());
    assert!(response.headers()["content-security-policy"].to_str().unwrap().contains("frame-ancestors *"));
    let html = response.text().await.unwrap();
    assert!(html.contains("Enter the Storm in Wyvrn") && html.contains("rises") && !html.contains("<dragon>"), "{html}");
}

#[tokio::test]
async fn a_private_threads_posts_are_never_on_the_web() {
    let server = start(Options { public: "everyone", ..Options::default() }).await;
    let (_admin, member) = with_channels(&server).await;
    let general = server.channel_id("general");
    member.community("post", json!({ "channel": general, "id": "root", "content": "root post" })).await;
    member.community("create-thread", json!({ "to": { "id": "root" }, "name": "hush", "private": true })).await;
    let inside = member.community("post", json!({ "channel": general, "id": "in", "content": "whispered words", "thread": "root" })).await;
    let seq = inside["body"]["seq"].as_i64().unwrap();
    // (Nor is a post inside it asked for as a thread's root: STORM-9.)
    for path in [format!("ch/{general}/m/{seq}"), "m/in".to_string(), format!("ch/{general}/t/root"), format!("ch/{general}/t/in"), "media/in/0".to_string()] {
        assert_eq!(server.text(&path).await.0, 404, "{path}");
    }
    let (_, found) = server.text("search?q=whispered").await;
    assert!(!found.contains("whispered words"));
}

#[tokio::test]
async fn a_thread_page_is_only_ever_a_live_roots() {
    // Security review 2026-12, STORM-9: a post in a public thread, or a root taken
    // back, was drawn as a thread's root when asked for by its own id.
    let server = start(Options { public: "everyone", ..Options::default() }).await;
    let (_admin, member) = with_channels(&server).await;
    let general = server.channel_id("general");
    member.community("post", json!({ "channel": general, "id": "open", "content": "open root" })).await;
    member.community("create-thread", json!({ "to": { "id": "open" }, "name": "chat" })).await;
    member.community("post", json!({ "channel": general, "id": "reply", "content": "a reply in it", "thread": "open" })).await;
    assert_eq!(server.text(&format!("ch/{general}/t/open")).await.0, 200);
    assert_eq!(server.text(&format!("ch/{general}/t/reply")).await.0, 404);
    server.state.community.store.delete_post("open", None, false).unwrap();
    assert_eq!(server.text(&format!("ch/{general}/t/open")).await.0, 404);
}

#[tokio::test]
async fn a_chosen_channel_everyone_may_no_longer_see_leaves_the_sitemap() {
    // Security review 2026-12, STORM-10.
    let server = start(Options::default()).await;
    let (admin, _member) = with_channels(&server).await;
    let secret = server.channel_id("secret");
    admin.community("update-channel", json!({ "channel": secret, "web": { "public": true } })).await;
    assert!(server.text("sitemap.xml").await.1.contains(&secret));
    server.state.community.store.set_override(&secret, "everyone", &[], &["view_channel".to_string()]).unwrap();
    assert!(!server.text("sitemap.xml").await.1.contains(&secret));
    assert_eq!(server.text(&format!("ch/{secret}/secret")).await.0, 404);
}

#[tokio::test]
async fn replying_on_the_web_never_quotes_a_private_thread_post_to_someone_not_in_it() {
    // Security review 2026-12, STORM-3: `?reply=<seq>` showed any post's author and
    // start, private thread or not.
    let server = start(Options::default()).await;
    let (_admin, member) = with_channels(&server).await;
    let other = Peer::start(&server).await;
    server.state.community.store.set_member(&other.did(), Role::Member, 1).unwrap();
    let general = server.channel_id("general");
    member.community("post", json!({ "channel": general, "id": "root", "content": "root post" })).await;
    member.community("create-thread", json!({ "to": { "id": "root" }, "name": "hush", "private": true })).await;
    let inside = member.community("post", json!({ "channel": general, "id": "in", "content": "whispered words", "thread": "root" })).await;
    let seq = inside["body"]["seq"].as_i64().unwrap();
    let page = |did: String| {
        let (cookie, _) = server.session(&did);
        let request = server.http.get(format!("{}ch/{general}/general?reply={seq}", server.url)).header(header::COOKIE, cookie);
        async move { request.send().await.unwrap().text().await.unwrap() }
    };
    let theirs = page(member.did()).await;
    assert!(theirs.contains("Replying to") && theirs.contains("whispered words"), "{theirs}");
    let not_theirs = page(other.did()).await;
    assert!(!not_theirs.contains("Replying to") && !not_theirs.contains("whispered words"), "{not_theirs}");
}

#[tokio::test]
async fn a_member_taken_out_is_signed_out_of_the_web_view() {
    let server = start(Options::default()).await;
    let (_admin, member) = with_channels(&server).await;
    let (cookie, _) = server.session(&member.did());
    let store = &server.state.community.store;
    assert!(store.session(cookie.trim_start_matches("wyvrn_web="), wyvrn_service::now()).unwrap().is_some());
    // Taken out (kicked, banned): signed out with it (WYV-51).
    store.remove_member(&member.did()).unwrap();
    assert!(store.session(cookie.trim_start_matches("wyvrn_web="), wyvrn_service::now()).unwrap().is_none());

}

/// The `seq`s of the posts a page shows, in order (`id="m<seq>"`).
fn seqs_on(page: &str) -> Vec<i64> {
    page.split("<li class=\"post").skip(1).filter_map(|li| li.split("id=\"m").nth(1)?.split('"').next()?.parse().ok()).collect()
}

#[tokio::test]
async fn a_channel_is_paged_both_ways_a_little_at_a_time_and_a_post_page_goes_on_into_it() {
    let server = start(Options { public: "everyone", ..Options::default() }).await;
    let (admin, _) = with_channels(&server).await;
    for n in 1..=60 {
        say(&admin, &server, "general", &format!("post number {n}")).await;
    }
    let general = server.channel_id("general");

    // The newest page: the newest 25, oldest first, older ones a link away, and
    // what the page's script needs to go to the newest and to search the channel.
    let (_, newest) = server.text(&format!("ch/{general}/general")).await;
    assert_eq!(seqs_on(&newest), (36..=60).collect::<Vec<_>>());
    assert!(newest.contains("href=\"?before=36\" rel=\"prev\""), "{newest}");
    assert!(!newest.contains("rel=\"next\""));
    assert!(newest.contains(&format!("data-newest=\"../../ch/{general}/general\"")), "{newest}");
    assert!(newest.contains(&format!("data-search=\"../../search?channel={general}\"")));

    // An older page leads on to the posts after it.
    let (_, older) = server.text(&format!("ch/{general}/general?before=36")).await;
    assert_eq!(seqs_on(&older), (11..=35).collect::<Vec<_>>());
    assert!(older.contains("href=\"?before=11\" rel=\"prev\"") && older.contains("href=\"?after=35\" rel=\"next\""), "{older}");
    // ...which are those after it, oldest first, with the newest the end.
    let (_, after) = server.text(&format!("ch/{general}/general?after=35")).await;
    assert_eq!(seqs_on(&after), (36..=60).collect::<Vec<_>>());
    assert!(after.contains("href=\"?before=36\" rel=\"prev\"") && !after.contains("rel=\"next\""), "{after}");
    let (_, middle) = server.text(&format!("ch/{general}/general?after=5")).await;
    assert_eq!(seqs_on(&middle), (6..=30).collect::<Vec<_>>());
    assert!(middle.contains("href=\"?after=30\" rel=\"next\""));

    // A post's page: it and those around it, and the channel's pages both ways.
    let (_, post) = server.text(&format!("ch/{general}/m/30")).await;
    let around = seqs_on(&post);
    assert!(around.contains(&30) && around.first() > Some(&1) && around.last() < Some(&60), "{around:?}");
    assert!(post.contains("class=\"post focus"), "{post}");
    assert!(post.contains(&format!("href=\"../../../ch/{general}/general?before={}\" rel=\"prev\"", around[0])), "{post}");
    assert!(post.contains(&format!("href=\"../../../ch/{general}/general?after={}\" rel=\"next\"", around.last().unwrap())));
    assert!(post.contains(&format!("data-newest=\"../../../ch/{general}/general\"")));
}

#[tokio::test]
async fn search_takes_one_channel() {
    let server = start(Options { public: "everyone", ..Options::default() }).await;
    let (admin, _) = with_channels(&server).await;
    let other = admin.community("create-channel", json!({ "name": "other" })).await;
    assert_eq!(other["type"], format!("{C}community"), "{other}");
    say(&admin, &server, "general", "a wyvern in general").await;
    say(&admin, &server, "other", "a wyvern elsewhere").await;
    let general = server.channel_id("general");
    let (_, both) = server.text("search?q=wyvern").await;
    assert!(both.contains("in general") && both.contains("elsewhere"), "{both}");
    let (_, one) = server.text(&format!("search?q=wyvern&channel={general}")).await;
    assert!(one.contains("in general") && !one.contains("elsewhere"), "{one}");
    // A channel the visitor may not read finds nothing, rather than its posts.
    let secret = server.channel_id("secret");
    server.state.community.store.set_override(&secret, wyvrn_community::roles::EVERYONE_ROLE, &[], &["view_channel".to_string()]).unwrap();
    say(&admin, &server, "secret", "a wyvern in secret").await;
    let (_, none) = server.text(&format!("search?q=wyvern&channel={secret}")).await;
    assert!(!none.contains("in secret") && !none.contains("in general"), "{none}");
}

#[tokio::test]
async fn pictures_from_other_sites_show_through_the_community_only_once_an_admin_says() {
    let server = start(Options { public: "everyone", ..Options::default() }).await;
    let (admin, member) = with_channels(&server).await;
    say(&member, &server, "general", "look https://pictures.example/cat.png and https://media.tenor.com/abc/dance").await;
    let general = server.channel_id("general");
    let shown = |page: &str| page.matches("src=\"../../i/u").count();
    let (_, before) = server.text(&format!("ch/{general}/general")).await;
    assert_eq!(shown(&before), 0, "{before}");
    assert!(before.contains("href=\"https://pictures.example/cat.png\""));

    // Off until an admin says, and only an admin; the setting goes with `community`.
    let refused = member.community("set-web", json!({ "outside_pictures": true })).await;
    assert_eq!(refused["body"]["code"], "e.p.trust.not-authorized");
    let bad = admin.community("set-web", json!({ "outside_pictures": "yes" })).await;
    assert_eq!(bad["body"]["code"], "e.p.msg.invalid-web");
    let answer = admin.community("set-web", json!({ "voice": "counts" })).await;
    assert_eq!(answer["body"]["web"]["outside_pictures"], false, "{answer}");
    let answer = admin.community("set-web", json!({ "outside_pictures": true })).await;
    assert_eq!(answer["body"]["web"]["outside_pictures"], true, "{answer}");

    // Both shown, from this server, signed; the visitor's browser is sent nowhere else.
    let (_, after) = server.text(&format!("ch/{general}/general")).await;
    assert_eq!(shown(&after), 2, "{after}");
    assert!(!after.contains("src=\"https://pictures.example"));
    // A picture's own address is never a link preview's page.
    let answer = admin.community("set-web", json!({ "outside_pictures": false })).await;
    assert_eq!(answer["body"]["web"]["outside_pictures"], false);
    assert_eq!(shown(&server.text(&format!("ch/{general}/general")).await.1), 0);
}

#[tokio::test]
async fn a_member_who_asks_is_a_member_on_the_web_and_a_copy_of_a_post_shows_only_where_that_post_is_public() {
    let server = start(Options { public: "everyone", ..Options::default() }).await;
    let (admin, member) = with_channels(&server).await;
    let (general, secret) = (server.channel_id("general"), server.channel_id("secret"));
    server.state.community.store.set_override(&secret, wyvrn_community::roles::EVERYONE_ROLE, &[], &["view_channel".to_string()]).unwrap();
    let png = base64::engine::general_purpose::STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==").unwrap();
    let profile = json!({
        "type": "https://didcomm.org/user-profile/1.0/profile",
        "body": { "profile": { "displayName": "Ada", "displayPicture": "#pfp" } },
        "attachments": [{ "id": "pfp", "media_type": "image/png", "data": { "base64": base64::engine::general_purpose::STANDARD.encode(&png) } }],
        "return_route": "all"
    });
    let _ = member.agent.send(&member.server, &profile).await;
    say(&member, &server, "general", "hello from the workshop").await;
    let (_, page) = server.text(&format!("ch/{general}/general")).await;
    assert!(page.contains(">Ada<"), "named as ever until they ask");
    let at = page.find("src=\"../../p/").expect("their picture");
    let token: String = page[at + 13..].chars().take_while(|c| *c != '"').collect();

    // Asked: "A member", no picture, everywhere the web shows the post.
    member.community("set-member-profile", json!({ "web_anonymous": true })).await;
    let (_, page) = server.text(&format!("ch/{general}/general")).await;
    assert!(!page.contains(">Ada<") && page.contains(">A member<"), "{page}");
    assert!(!page.contains("src=\"../../p/"));
    assert_eq!(server.text(&format!("p/{token}")).await.0, 404, "an address given out before shows nothing now");
    let (_, feed) = server.text(&format!("ch/{general}/feed.atom")).await;
    assert!(feed.contains("<name>A member</name>") && !feed.contains("Ada"), "{feed}");
    let widget: Value = server.http.get(format!("{}widget.json", server.url)).send().await.unwrap().json().await.unwrap();
    assert!(!widget.to_string().contains("Ada"), "{widget}");
    let (_, found) = server.text("search?q=workshop").await;
    assert!(found.contains("workshop") && !found.contains(">Ada<"), "{found}");

    // Copies of posts: one of a public post here is drawn, as the post now reads;
    // one of a post nobody outside may read, or of another community's, isn't.
    let news = say(&admin, &server, "general", "We ship on Friday").await;
    let hidden = say(&admin, &server, "secret", "The launch code is 1234").await;
    let link = |channel: &str, seq: &Value| format!("wyvrn://community?did={}&channel={channel}&seq={seq}", server.did);
    let copy = |channel: &str, seq: &Value, text: &str| json!({ "community": server.did, "channel": channel, "seq": seq, "author_name": "Admin", "content": text, "posted_at": 1, "as_of": 2 });
    let (public_link, secret_link) = (link(&general, &news["body"]["seq"]), link(&secret, &hidden["body"]["seq"]));
    let elsewhere = "wyvrn://community?did=did:web:elsewhere.example&channel=news&seq=3";
    let shared = admin
        .community("post", json!({ "channel": general, "content": format!("Look {public_link} and {secret_link} and {elsewhere}"), "previews": [
            { "url": public_link, "post": copy(&general, &news["body"]["seq"], "stale copy") },
            { "url": secret_link, "post": copy(&secret, &hidden["body"]["seq"], "The launch code is 1234") },
            { "url": elsewhere, "post": { "community": "did:web:elsewhere.example", "channel": "news", "seq": 3, "author_name": "Bea", "content": "Elsewhere's news", "posted_at": 1, "as_of": 2 } },
        ] }))
        .await;
    assert_eq!(shared["type"], format!("{C}posted"), "{shared}");
    let (_, page) = server.text(&format!("ch/{general}/general")).await;
    assert!(page.contains("in #general") && page.contains("We ship on Friday"), "{page}");
    assert!(!page.contains("stale copy") && !page.contains("1234") && !page.contains("Elsewhere's news"), "{page}");
}

#[tokio::test]
async fn a_post_brought_in_from_elsewhere_shows_its_authors_picture_from_here() {
    let server = start(Options { files: true, ..Options::default() }).await;
    let (admin, _) = with_channels(&server).await;
    let general = server.channel_id("general");
    admin.community("update-channel", json!({ "channel": general, "web": { "public": true, "history": true } })).await;
    let store = &server.state.community.store;
    // An author from a Discord import, not a member here: their picture is a file
    // the import kept, sealed, named in the post.
    let png = base64::engine::general_purpose::STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==").unwrap();
    let (sealed, ciphering) = wyvrn_community::discord_history::seal(&png);
    let files = server.state.community.files.as_ref().unwrap();
    let (_, link, hash) = files.keep_any("import:discord:1", "avatar.png", "image/png", &sealed, 1).unwrap();
    store.admit("did:wyvrn:tmp:discord:572", Role::Member, 1).unwrap();
    let author = store.member("did:wyvrn:tmp:discord:572").unwrap().unwrap();
    let post = store.add_post(&general, "discord-1", "did you crack the screen?", &author, None, None, 10).unwrap();
    let avatar = json!({ "links": [link], "hash": hash, "media_type": "image/png", "byte_count": sealed.len(), "ciphering": ciphering });
    store.set_post_extra(&post.id, &json!({ "imported": { "from": "discord", "id": "1", "author": { "id": "572", "name": "winger", "avatar": avatar } } })).unwrap();

    let (_, page) = server.text(&format!("ch/{general}/general")).await;
    assert!(page.contains("<img src=\"../../a/discord-1\""), "{page}");
    let picture = server.get("a/discord-1").await;
    assert_eq!(picture.status(), 200);
    assert_eq!(picture.headers()[header::CONTENT_TYPE], "image/png");
    assert_eq!(picture.bytes().await.unwrap().to_vec(), png);
    // Nothing for a post that carries none, nor one in a channel not shown.
    let plain = say(&admin, &server, "general", "no picture here").await;
    let id = plain["body"]["id"].as_str().unwrap_or_default().to_string();
    assert_eq!(server.text(&format!("a/{id}")).await.0, 404);
    let secret = server.channel_id("secret");
    let hidden = store.add_post(&secret, "discord-2", "elsewhere", &author, None, None, 11).unwrap();
    store.set_post_extra(&hidden.id, &json!({ "imported": { "author": { "avatar": avatar } } })).unwrap();
    assert_eq!(server.text("a/discord-2").await.0, 404);
}

#[tokio::test]
async fn a_channel_is_read_by_time_so_history_brought_in_after_its_posts_comes_before_them() {
    let server = start(Options { public: "everyone", ..Options::default() }).await;
    let (admin, _) = with_channels(&server).await;
    let general = server.channel_id("general");
    // A post made here (a followed one, say: number 1, today), then a Discord
    // channel's history brought in after it: numbers 2 to 31, years before.
    say(&admin, &server, "general", "the newest post").await;
    let store = &server.state.community.store;
    store.admit("did:wyvrn:tmp:discord:9", Role::Member, 1).unwrap();
    let author = store.member("did:wyvrn:tmp:discord:9").unwrap().unwrap();
    for n in 0..30 {
        store.add_post(&general, &format!("discord-{n}"), &format!("from before {n}"), &author, None, None, 1_500_000_000 + n).unwrap();
    }
    // The newest page ends with the newest post, after the history's newest 24.
    let (_, newest) = server.text(&format!("ch/{general}/general")).await;
    let mut expected: Vec<i64> = (8..=31).collect();
    expected.push(1);
    assert_eq!(seqs_on(&newest), expected);
    assert!(newest.contains("href=\"?before=8\" rel=\"prev\""), "{newest}");
    assert!(newest.contains("data-at=\""), "{newest}");
    let (_, older) = server.text(&format!("ch/{general}/general?before=8")).await;
    assert_eq!(seqs_on(&older), (2..=7).collect::<Vec<_>>());
    assert!(older.contains("href=\"?after=7\" rel=\"next\"") && !older.contains("rel=\"prev\""), "{older}");
    let (_, after) = server.text(&format!("ch/{general}/general?after=20")).await;
    let mut expected: Vec<i64> = (21..=31).collect();
    expected.push(1);
    assert_eq!(seqs_on(&after), expected);
    // A post's page has those around it in time.
    let (_, post) = server.text(&format!("ch/{general}/m/1")).await;
    assert_eq!(seqs_on(&post).last(), Some(&1), "{post}");
    assert!(seqs_on(&post).contains(&31));
}

#[tokio::test]
async fn the_storms_own_emoji_named_in_a_post_are_drawn() {
    use wyvrn_stickers::{images::Image, store::{pack_scope, Kind, Pack}};
    let server = start(Options { packs: true, ..Options::default() }).await;
    let (admin, _) = with_channels(&server).await;
    let general = server.channel_id("general");
    admin.community("update-channel", json!({ "channel": general, "web": { "public": true, "history": true } })).await;
    // The Storm's emoji pack: `hug`, and `frostyhi`, which a Discord server's own
    // emoji 555 became when it was imported.
    let packs = &server.state.community.expressions.as_ref().unwrap().processor.store;
    let pack = Pack { name: "storm-emoji".into(), kind: Kind::Emoji, title: "Ours".into(), owner: server.did.clone(), reuse: true, icon: None, version: 1, created: 1, updated: 1, removed: false };
    assert!(packs.publish(&pack, "nothing").unwrap());
    for (hash, code) in [("ab", "hug"), ("cd", "frostyhi")] {
        let image = Image { media_type: "image/png", extension: "png", width: 64, height: 64, animated: false, sha256: hash.repeat(32) };
        packs.add_sticker(&pack_scope("storm-emoji"), &image, b"a picture", "", Some(code), 0).unwrap();
    }
    let imported = json!({ "555": { "kind": "emoji", "discord_name": "FrostyHi", "pack": "storm-emoji", "file": format!("{}.png", "cd".repeat(16)) } });
    Community::keep_discord_expressions(&server.state.community.store, &imported).unwrap();
    // As a bridge writes one it couldn't find, and as Discord does.
    say(&admin, &server, "general", ":hug:").await;
    say(&admin, &server, "general", "hi <:FrostyHi:555> and <a:other:777>, `:hug:`").await;

    let (_, page) = server.text(&format!("ch/{general}/general")).await;
    assert!(page.contains("class=\"content giant-emoji few\"><p><img class=\"emoji\""), "{page}");
    assert!(page.contains(&format!("x/{}.png?from=", "ab".repeat(16))), "{page}");
    assert!(page.contains("alt=\":hug:\""), "{page}");
    assert!(page.contains(&format!("x/{}.png?from=", "cd".repeat(16))), "{page}");
    assert!(page.contains("alt=\":FrostyHi:\""), "{page}");
    // One the Storm doesn't have is its name; in code, as written.
    assert!(page.contains(" and :other:, <code>:hug:</code>"), "{page}");
}

#[tokio::test]
async fn the_widget_shows_every_public_channels_newest_posts_together_when_asked() {
    let server = start(Options { public: "everyone", ..Options::default() }).await;
    let (admin, member) = with_channels(&server).await;
    admin.community("create-channel", json!({ "name": "art", "kind": "text" })).await;
    let secret = server.channel_id("secret");
    server.state.community.store.set_override(&secret, wyvrn_community::roles::EVERYONE_ROLE, &[], &["view_channel".to_string()]).unwrap();
    say(&member, &server, "general", "first in general").await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    say(&admin, &server, "secret", "never shown").await;
    say(&member, &server, "art", "then in art").await;
    let general = server.channel_id("general");

    // Off unless asked: one channel, as before.
    let one: Value = server.get(&format!("widget.json?channel={general}")).await.json().await.unwrap();
    assert_eq!(one["recent"]["channel"], "general");
    assert_eq!(one["recent"]["feed"], false);
    assert_eq!(one["recent"]["posts"].as_array().unwrap().len(), 1);
    // Every public channel's, newest first, each with its channel.
    for asked in ["feed=1", "feed=on"] {
        let all: Value = server.get(&format!("widget.json?{asked}")).await.json().await.unwrap();
        assert_eq!(all["recent"]["feed"], true, "{all}");
        assert!(all["recent"]["channel"].is_null());
        let posts = all["recent"]["posts"].as_array().unwrap();
        let said: Vec<(&str, &str)> = posts.iter().map(|p| (p["channel"].as_str().unwrap(), p["text"].as_str().unwrap())).collect();
        assert_eq!(said, [("art", "then in art"), ("general", "first in general")], "{all}");
    }
    let (_, html) = server.text("widget?feed=1").await;
    assert!(html.contains("Lately here") && html.contains("<span class=\"s\">#art</span> <b>"), "{html}");
    assert!(!html.contains("never shown"));
    let (_, html) = server.text(&format!("widget?channel={general}")).await;
    assert!(html.contains("Lately in #general") && !html.contains("#art</span>"), "{html}");
}
