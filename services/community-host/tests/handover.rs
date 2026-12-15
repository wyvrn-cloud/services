//! A hosted community handed to its owner's own server, every service as it is
//! deployed: over HTTPS, at its own name, each the `did:web` there, and the
//! community's public address at a real DID host. Names are under
//! `wyvrn.localhost`, and a development CA is the only one trusted (test_tls).
//!
//! In a file of its own: the CA is the process's.

use std::sync::Arc;
use std::time::Duration;

use axum::{body::Bytes, extract::State, routing::post, Router};
use didcomm_agent::{Agent, Identity};
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex};
use wyvrn_community_host::{
    config::Config,
    registry::{Registry, State as Standing, Storage},
    server::{self, AppState},
    tenants::Host,
};
use wyvrn_service::test_tls;

const C: &str = "https://wyvrn.app/community/1.0/";

/// Someone with an app (reached at a plain address of its own: nothing has to
/// resolve it over HTTPS).
struct Peer {
    agent: Arc<Agent>,
    inbox: Mutex<mpsc::UnboundedReceiver<Value>>,
}

impl Peer {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let agent = Arc::new(Agent::with_endpoint(Identity::generate().unwrap(), &url).unwrap());
        let (sent, inbox) = mpsc::unbounded_channel();
        let app = Router::new()
            .route(
                "/",
                post(|State((agent, sent)): State<(Arc<Agent>, mpsc::UnboundedSender<Value>)>, body: Bytes| async move {
                    if let Ok(received) = agent.receive(&body).await {
                        let _ = sent.send(received.message);
                    }
                }),
            )
            .with_state((agent.clone(), sent));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { agent, inbox: Mutex::new(inbox) }
    }

    async fn community(&self, to: &str, kind: &str, body: Value) -> Value {
        let message = json!({ "type": format!("{C}{kind}"), "body": body, "return_route": "all" });
        self.agent.send(to, &message).await.expect("sent").expect("an answer").message
    }
}

fn kind(message: &Value) -> &str {
    message["type"].as_str().unwrap_or_default().rsplit('/').next().unwrap_or_default()
}

/// A DID host at `id.wyvrn.localhost`, whose `community:` names are for community
/// servers.
async fn did_host() -> test_tls::Place {
    let (listener, place) = test_tls::bind("id").await.unwrap();
    let config: wyvrn_did_host::config::Config = toml::from_str(&format!(
        "[server]\nbind = \"unused\"\npublic_url = \"{url}\"\ndid_method = \"web\"\n[identity]\npath = \"unused\"\n[store]\npath = \"unused\"\n\
         [host]\ndomain = \"{domain}\"\nopen_namespaces = [\"user\", \"community\"]\n",
        url = place.url(),
        domain = place.did_web_host(),
    ))
    .unwrap();
    let (agent, did_document) = wyvrn_did_host::server::build_agent(&config, Identity::generate().unwrap()).unwrap();
    let host = wyvrn_did_host::host::Host::new(wyvrn_did_host::store::Store::in_memory().unwrap(), config.host.clone(), didcomm_quickstart::default_resolver());
    let state = Arc::new(wyvrn_did_host::server::AppState { agent, host, did_document, admin: Default::default() });
    test_tls::serve(listener, wyvrn_did_host::server::router(state));
    place
}

/// Resolves `did` afresh (no cache) until `ok` says what it resolved to will do.
async fn resolved_until(did: &str, ok: impl Fn(&Value) -> bool) -> Value {
    let mut last = Value::Null;
    for _ in 0..60 {
        if let Ok(document) = didcomm_quickstart::default_resolver().resolve(did).await {
            if ok(&document) {
                return document;
            }
            last = document;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("{did} never came to what was wanted; last: {last}");
}

/// Where a DID document says DIDComm messages go.
fn endpoints(document: &Value) -> Vec<String> {
    document["service"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|service| service["type"] == "DIDCommMessaging")
        .filter_map(|service| service["serviceEndpoint"]["uri"].as_str().map(str::to_string))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hosted_community_moves_to_its_owners_server_and_its_address_and_members_follow() {
    test_tls::dev_ca();
    let id = did_host().await;

    // The community host, at communities.wyvrn.localhost, holding addresses at the DID host.
    let (listener, communities) = test_tls::bind("communities").await.unwrap();
    let dir = std::env::temp_dir().join(format!("wyvrn-handover-{}", std::process::id()));
    let mut config: Config = toml::from_str(&format!(
        "[server]\nbind = \"unused\"\npublic_url = \"{url}\"\n[identity]\npath = \"{dir}/identity.json\"\n[store]\npath = \"unused\"\n[host]\ndid_host = \"{did_host}\"\n[storage]\ndir = \"{dir}/communities\"\n",
        url = communities.url(),
        did_host = id.did_web_host(),
        dir = dir.display(),
    ))
    .unwrap();
    config.settle();
    let (agent, did_document) = server::build_agent(&config, Identity::generate().unwrap()).unwrap();
    let host = Host::new(config, Registry::scratch().unwrap());
    let state = Arc::new(AppState { agent, host: host.clone(), did_document, resolver: didcomm_quickstart::default_resolver(), admin: Default::default(), open: wyvrn_community_host::creating::open_pages(), made: Default::default() });
    test_tls::serve(listener, server::router(state));

    // A community made for its owner: the did:web at its path, and its address taken up.
    let owner = Peer::start().await;
    host.registry.create("workshop", "The Workshop", Storage::Sqlite, &owner.agent.did(), "test", 1).unwrap();
    let tenant = host.tenant("workshop").await.unwrap().unwrap();
    let path_did = tenant.state.agent.did();
    assert_eq!(path_did, format!("did:web:{}:c:workshop", communities.did_web_host()));
    drop(tenant);
    let address = format!("did:web:{}:community:workshop", id.did_web_host());
    let here = format!("{}c/workshop/", communities.url());
    resolved_until(&address, |document| endpoints(document).iter().any(|uri| uri.starts_with(&here))).await;

    // Its owner joins and posts, at its path.
    // (People are named by member id to each other: `owner` is `you`.)
    let joined = owner.community(&path_did, "join", json!({})).await;
    assert_eq!(joined["body"]["joined"], true, "{joined}");
    assert!(joined["body"]["you"].as_str().is_some_and(|you| you.starts_with('m')), "{joined}");
    assert_eq!(joined["body"]["owner"], joined["body"]["you"], "{joined}");
    let channel = owner.community(&path_did, "create-channel", json!({ "name": "general" })).await["body"]["created"].as_str().unwrap().to_string();
    assert_eq!(kind(&owner.community(&path_did, "post", json!({ "channel": channel, "id": "h1", "content": "on the host" })).await), "posted");

    // Moving: read-only, and the owner told -- from the address (its did:webvh).
    host.set_state("workshop", Standing::Moving, None).unwrap();
    let told = loop {
        let message = tokio::time::timeout(Duration::from_secs(10), owner.inbox.lock().await.recv()).await.expect("told it is moving").unwrap();
        if kind(&message) == "community" && message["body"]["moving"] == true {
            break message;
        }
    };
    assert!(told["from"].as_str().is_some_and(|from| from.starts_with("did:webvh:")), "{told}");

    // The export, unpacked where the owner's server will run.
    let token = tokio::task::spawn_blocking({
        let host = host.clone();
        move || host.export("workshop", wyvrn_service::now())
    })
    .await
    .unwrap()
    .unwrap();
    let export = host.exports.take(&token, wyvrn_service::now()).unwrap();
    let unpacked = dir.join("unpacked");
    let packed = std::fs::File::open(&export.file).unwrap();
    tar::Archive::new(flate2::read::GzDecoder::new(packed)).unpack(&unpacked).unwrap();
    let root = unpacked.join("workshop");

    // The owner's server, at mine.wyvrn.localhost, set to hold the same address.
    let (listener, mine) = test_tls::bind("mine").await.unwrap();
    let mut single = wyvrn_community::config::Config::load(root.join("config/default.toml")).unwrap();
    single.server.public_url = mine.url();
    single.identity.path = root.join("data/identity.json");
    single.files.as_mut().unwrap().dir = root.join("data/files");
    let stores = wyvrn_community::serve::Stores {
        community: wyvrn_service::db::Location::Sqlite(root.join("data/community.sqlite")),
        stickers: Some(wyvrn_service::db::Location::Sqlite(root.join("data/stickers.sqlite"))),
        files: Some(wyvrn_service::db::Location::Sqlite(root.join("data/files/files.sqlite"))),
    };
    let opening = wyvrn_community::serve::Opening { address: Some(wyvrn_service::hosted_address::Address::parse(&address).unwrap()), ..Default::default() };
    let opened = wyvrn_community::serve::open(&single, &stores, opening).await.unwrap();
    let own_did = opened.state.agent.did();
    assert_eq!(own_did, format!("did:web:{}", mine.did_web_host()));
    test_tls::serve(listener, wyvrn_community::server::router(opened.state.clone()));
    tokio::spawn(wyvrn_community::server::run_deliveries(opened.state.clone()));

    // Holding the address writes its next entry, from the new did:web with the same keys.
    let held = opened.holding.expect("it holds the address").hold(wyvrn_service::now()).await.unwrap();
    assert!(held.starts_with("did:webvh:"), "{held}");
    let document = resolved_until(&address, |document| endpoints(document).iter().any(|uri| uri.starts_with(&mine.url()))).await;
    assert!(!endpoints(&document).iter().any(|uri| uri.starts_with(&here)), "{document}");

    // The host sees it: its copy is handed over, stopped and kept.
    assert!(host.handed_over("workshop", didcomm_quickstart::default_resolver().as_ref()).await.unwrap());
    host.set_state("workshop", Standing::Moved, Some(wyvrn_service::now() + 30 * 86_400)).unwrap();
    assert_eq!(host.loaded_count(), 0);

    // And a member writing to the address now reaches the owner's server: the same
    // community, posts and all, and no longer read-only.
    let posted = owner.community(&address, "post", json!({ "channel": channel, "id": "h2", "content": "on my own server" })).await;
    assert_eq!(kind(&posted), "posted", "{posted}");
    let store = &opened.state.community.store;
    assert_eq!(store.post_by_id("h1").unwrap().unwrap().content, "on the host");
    assert_eq!(store.post_by_id("h2").unwrap().unwrap().content, "on my own server");
    let _ = std::fs::remove_dir_all(&dir);
}
