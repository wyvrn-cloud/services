//! What a community asks its database while nothing happens, and what one
//! catch-up (`changes-request`, read a page at a time) costs it: c.wyvrn.app's
//! host read ~1.2 Mbit/s from MySQL all day with nobody posting (2026-11-29).
//! Runs only where WYVRN_TEST_DATABASE_URL names a MySQL server
//! (`mysql://user:password@host:port`); `IDLE_SECONDS` (default 130) is how long
//! it is left alone. Run with `--nocapture` to see the table: statements this
//! process said and bytes the server sent, idle and per page.
//!
//! A test binary of its own, so the process-wide statement count is its alone.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::{body::Bytes, extract::State, routing::post, Router};
use didcomm_agent::{Agent, Identity};
use futures_util::{SinkExt, StreamExt};
use mysql::prelude::Queryable;
use serde_json::{json, Value};
use wyvrn_community::{
    community::Community,
    server::{self, AppState},
    store::{Role, Store},
};
use wyvrn_service::db::{statement_tally, statements_said, tally_statements, Location};

const C: &str = "https://wyvrn.app/community/1.0/";
/// The size of c.wyvrn.app's largest community when it was measured.
const MEMBERS: usize = 7;
const WATCHING: usize = 3;
const POSTS: usize = 250;

struct Peer {
    agent: Arc<Agent>,
    server: String,
}

impl Peer {
    async fn start(server: &str) -> Self {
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
        Self { agent, server: server.to_string() }
    }

    async fn community(&self, kind: &str, body: Value) -> Value {
        let message = json!({ "type": format!("{C}{kind}"), "body": body, "return_route": "all" });
        self.agent.send(&self.server, &message).await.expect("sent").expect("an answer").message
    }

    /// A live connection that watches, read (and its pings answered) until the test ends.
    async fn watch(&self, url: &str) {
        let response = reqwest_websocket::Upgrade::upgrade(reqwest::Client::new().get(url.replacen("http://", "ws://", 1))).send().await.unwrap();
        let mut socket = response.into_websocket().await.unwrap();
        let message = json!({ "id": uuid::Uuid::new_v4().to_string(), "type": format!("{C}watch"), "body": {}, "return_route": "all" });
        let packed = self.agent.messaging().pack_as(&message, &self.server, Some(&self.agent.did()), didcomm_core::crypto::Encoding::Json).await.unwrap();
        socket.send(reqwest_websocket::Message::Text(String::from_utf8(packed.message).unwrap())).await.unwrap();
        tokio::spawn(async move { while let Some(Ok(_)) = socket.next().await {} });
    }
}

/// What the MySQL server has sent its clients so far, in bytes.
fn bytes_sent(conn: &mut mysql::Conn) -> u64 {
    let rows: Vec<(String, String)> = conn.query("SHOW GLOBAL STATUS WHERE Variable_name = 'Bytes_sent'").unwrap();
    rows[0].1.parse().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_an_idle_community_and_a_catch_up_ask_the_database() {
    let Some(url) = std::env::var("WYVRN_TEST_DATABASE_URL").ok().filter(|url| !url.is_empty()) else { return };
    let idle_for = Duration::from_secs(std::env::var("IDLE_SECONDS").ok().and_then(|s| s.parse().ok()).unwrap_or(130));
    let server_url = url.trim_end_matches('/').to_string();
    let database = format!("wyvrn_test_idle_{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
    let mut meter = mysql::Conn::new(mysql::Opts::from_url(&server_url).unwrap()).unwrap();

    // Peers here are on this machine: the agent POSTs to public addresses only, unless told (LIB-4).
    didcomm_agent::allow_private_hosts();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let config: wyvrn_community::config::Config = toml::from_str(&format!(
        "[server]\nbind = \"unused\"\npublic_url = \"{url}\"\n[identity]\npath = \"unused\"\n[store]\npath = \"unused\"\n[community]\nname = \"Idle\"\n"
    ))
    .unwrap();
    let (agent, did_document) = server::build_agent(&config, Identity::generate().unwrap()).unwrap();
    let did = agent.did();
    let store = Store::open(&Location::Shared { server: server_url.clone(), database: database.clone(), prefix: "c1_".into() }).unwrap();
    let community = Community::new(store, config.community.clone(), Some(wyvrn_service::profile::Kept::scratch().unwrap())).unwrap();
    let state = Arc::new(AppState::new(agent, Default::default(), community, did_document, didcomm_quickstart::default_resolver()));
    // What the host runs for every community it has open (tenants.rs).
    tokio::spawn(server::run_deliveries(state.clone()));
    tokio::spawn(server::run_pruning(state.clone()));
    tokio::spawn(server::run_voice_sweep(state.clone()));
    tokio::spawn(server::run_ban_watch(state.clone()));
    tokio::spawn(server::run_member_telling(state.clone()));
    tokio::spawn(server::run_polls(state.clone()));
    tokio::spawn(wyvrn_community::outgoing::run_outgoing(state.clone()));
    let app = server::router(state.clone());
    tokio::spawn(async move { axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap() });

    let mut peers = Vec::new();
    for n in 0..MEMBERS {
        let peer = Peer::start(&did).await;
        state.community.store.set_member(&peer.agent.did(), if n == 0 { Role::Admin } else { Role::Member }, 1).unwrap();
        peers.push(peer);
    }
    let made = peers[0].community("create-channel", json!({ "name": "general" })).await;
    let channel = made["body"]["created"].as_str().expect("a channel made").to_string();
    for peer in &peers {
        peer.community("join", json!({})).await;
        peer.community("set-profile", json!({ "profile": { "displayName": format!("Person {}", &peer.agent.did()[12..18]) } })).await;
    }
    let text = "A post of about the length people write, with a sentence or two in it. ".repeat(3);
    for n in 0..POSTS {
        peers[n % MEMBERS].community("post", json!({ "channel": channel, "id": uuid::Uuid::new_v4().to_string(), "content": format!("{n}: {text}") })).await;
    }
    for peer in peers.iter().take(WATCHING) {
        peer.watch(&url).await;
    }
    // Everything posted delivered, and what that set going done.
    tokio::time::sleep(Duration::from_secs(5)).await;

    let mut rows = Vec::new();
    tally_statements(true);
    let (said, sent) = (statements_said(), bytes_sent(&mut meter));
    tokio::time::sleep(idle_for).await;
    let (said, sent) = (statements_said() - said, bytes_sent(&mut meter) - sent);
    let tally = statement_tally();
    tally_statements(false);
    let minutes = idle_for.as_secs_f64() / 60.0;
    rows.push(format!("idle, a minute:          {:>7.0} statements {:>10.0} bytes from the database", said as f64 / minutes, sent as f64 / minutes));
    println!("\nidle for {}s, statements by text:", idle_for.as_secs());
    for (sql, n) in tally.iter().take(20) {
        println!("  {n:>5}  {}", sql.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(150).collect::<String>());
    }

    // A catch-up from the start, a page at a time, as an app asks after being away.
    tally_statements(true);
    let (said, sent) = (statements_said(), bytes_sent(&mut meter));
    let (mut after, mut pages) = (0, 0);
    loop {
        let changes = peers[1].community("changes-request", json!({ "after_rev": after })).await;
        pages += 1;
        after = changes["body"]["rev"].as_i64().unwrap();
        if changes["body"]["more"] != true {
            break;
        }
    }
    let (said, sent) = (statements_said() - said, bytes_sent(&mut meter) - sent);
    let tally = statement_tally();
    tally_statements(false);
    rows.push(format!("a catch-up, a page:      {:>7} statements {:>10} bytes from the database ({pages} pages)", said / pages, sent / pages));
    println!("\na catch-up of {pages} pages, statements by text:");
    for (sql, n) in tally.iter().take(20) {
        println!("  {n:>5}  {}", sql.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(150).collect::<String>());
    }

    println!("\n{MEMBERS} members, {WATCHING} watching, {POSTS} posts:");
    for row in &rows {
        println!("  {row}");
    }
    let _ = meter.query_drop(format!("DROP DATABASE {database}"));
}
