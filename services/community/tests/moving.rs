//! A community moved from one server to another over DIDComm
//! (community-move/1.0): two servers run here, the old one serving its HTTP
//! endpoint, the new one pulling everything from it. On SQLite always; into and
//! out of MySQL or MariaDB too where WYVRN_TEST_DATABASE_URL names a server
//! (`mysql://user:password@host:port`, or `mariadb://`).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};
use wyvrn_community::{
    config::Config,
    moving::{self, Standalone},
    moving_in::{self, Options, Outcome},
    serve::{self, Opening, Stores},
    server::AppState,
    store::Role,
};
use wyvrn_service::db::Location;
use wyvrn_service::now;

fn unique() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!("{}_{}_{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(), NEXT.fetch_add(1, Ordering::Relaxed))
}

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("wyvrn-move-{name}-{}", unique()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A single server's configuration at `root`, reached at `url`.
fn config(root: &Path, url: &str) -> Config {
    let path = root.join("default.toml");
    let at = |rest: &str| root.join(rest).display().to_string();
    std::fs::write(
        &path,
        format!(
            "[server]\nbind = \"127.0.0.1:0\"\npublic_url = {url:?}\n\n[identity]\npath = {:?}\n\n[store]\npath = {:?}\n\n[community]\nname = \"The Workshop\"\n\n[stickers]\npath = {:?}\n\n[files]\ndir = {:?}\n",
            at("data/identity.json"),
            at("data/community.sqlite"),
            at("data/stickers.sqlite"),
            at("data/files"),
        ),
    )
    .unwrap();
    Config::load(&path).unwrap()
}

/// Its stores as SQLite files, as its configuration names them.
fn files_of(root: &Path) -> Stores {
    Stores {
        community: Location::Sqlite(root.join("data/community.sqlite")),
        stickers: Some(Location::Sqlite(root.join("data/stickers.sqlite"))),
        files: Some(Location::Sqlite(root.join("data/files/files.sqlite"))),
    }
}

/// A database of its own on the test MySQL server, if there is one.
fn mysql_database(what: &str) -> Option<Location> {
    let server = std::env::var("WYVRN_TEST_DATABASE_URL").ok().filter(|url| !url.is_empty())?.replacen("mariadb://", "mysql://", 1);
    use mysql::prelude::Queryable;
    let database = format!("wyvrn_test_move_{what}_{}", unique());
    let mut admin = mysql::Conn::new(mysql::Opts::from_url(&server).unwrap()).unwrap();
    admin.query_drop(format!("CREATE DATABASE {database}")).unwrap();
    Some(Location::MySql(format!("{}/{database}", server.trim_end_matches('/'))))
}

/// The old server, serving at its address.
struct Old {
    state: Arc<AppState>,
    config: Config,
    stores: Stores,
    listener_at: std::net::SocketAddr,
    serving: tokio::task::JoinHandle<()>,
    posts: Arc<std::sync::atomic::AtomicUsize>,
}

/// The pieces a test's move is cut into: small, so a table and a file are several.
const PIECE: usize = 16 * 1024;

async fn open_old(config: &Config, stores: &Stores, listener: tokio::net::TcpListener) -> Old {
    open_old_cut(config, stores, listener, PIECE).await
}

async fn open_old_cut(config: &Config, stores: &Stores, listener: tokio::net::TcpListener, piece: usize) -> Old {
    let mut departure = Standalone::new(config.clone(), stores.clone());
    departure.piece_bytes = piece;
    if let Some(window) = std::env::var("WYVRN_MOVE_WINDOW").ok().and_then(|n| n.parse().ok()) {
        departure.window = window;
    }
    let opening = Opening { departure: Some(Arc::new(departure)), ..Default::default() };
    let opened = serve::open(config, stores, opening).await.unwrap();
    let state = opened.state;
    let listener_at = listener.local_addr().unwrap();
    // Every POST counted: what wasn't asked on the WebSocket.
    let posts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counting = posts.clone();
    let app = wyvrn_community::server::router(state.clone()).layer(axum::middleware::from_fn(move |request: axum::extract::Request, next: axum::middleware::Next| {
        let counting = counting.clone();
        async move {
            if request.method() == axum::http::Method::POST {
                counting.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            next.run(request).await
        }
    }));
    let serving = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Old { state, config: config.clone(), stores: stores.clone(), listener_at, serving, posts }
}

impl Old {
    /// Stopped and started again at the same address, from what it keeps.
    async fn restart(self) -> Old {
        self.serving.abort();
        let _ = self.serving.await;
        drop(self.state);
        let listener = loop {
            match tokio::net::TcpListener::bind(self.listener_at).await {
                Ok(listener) => break listener,
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        };
        open_old(&self.config, &self.stores, listener).await
    }

    fn code(&self, valid_for: i64) -> moving::Code {
        moving::make_code(&self.state.community.store, &self.state.agent.did(), &self.config.server.public_url, valid_for, now()).unwrap()
    }
}

/// A community with members, a channel and posts, packs, and files (one of
/// several pieces), kept at `stores`.
async fn old_server(root: &Path, stores: Stores) -> Old {
    // Peers here are on this machine: the agent POSTs to public addresses only, unless told (LIB-4).
    didcomm_agent::allow_private_hosts();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let config = config(root, &url);
    std::fs::create_dir_all(root.join("data/files")).unwrap();
    let old = open_old(&config, &stores, listener).await;
    let store = &old.state.community.store;
    store.set_member("did:peer:2.ana", Role::Admin, 1).unwrap();
    for n in 0..120 {
        store.set_member(&format!("did:peer:2.member{n}"), Role::Member, 2).unwrap();
    }
    store.add_channel("general", "general", "Everything", "did:peer:2.ana", 3).unwrap();
    let ana = store.member("did:peer:2.ana").unwrap().unwrap();
    for n in 0..300 {
        store.add_post("general", &format!("p{n}"), &format!("Post {n}: {}", "words ".repeat(n % 40)), &ana, None, None, 10 + n as i64).unwrap();
    }
    wyvrn_stickers::store::Store::open(stores.stickers.as_ref().unwrap()).unwrap().set_reserved_names(Some(&["workshop".to_string()])).unwrap();
    let files = old.state.community.files.as_ref().unwrap();
    files.keep_bytes("did:peer:2.ana", "small.txt", "text/plain", b"a small file", 20).unwrap();
    files.keep_bytes("did:peer:2.ana", "big.bin", "application/octet-stream", &big_file(), 21).unwrap();
    old
}

/// About 50 kB that doesn't repeat: four pieces of PIECE.
fn big_file() -> Vec<u8> {
    (0..50_000u32).map(|n| (n.wrapping_mul(2_654_435_761) >> 13) as u8).collect()
}

/// How many pieces of tables a receiver asks for: an empty table's one piece
/// isn't asked for.
fn table_pieces_asked(old: &Old) -> usize {
    let out = moving::outgoing(&old.state.community.store).unwrap().unwrap();
    let manifest: moving::Manifest = serde_json::from_slice(&std::fs::read(out.snapshot.join("manifest.json")).unwrap()).unwrap();
    manifest.tables.iter().filter(|table| table.rows > 0).map(|table| table.pieces as usize).sum()
}

/// The new server: a configuration and stores of its own, nothing in them.
fn new_server(root: &Path, stores: Option<Stores>) -> (Config, Stores) {
    let config = config(root, "http://127.0.0.1:9/");
    std::fs::create_dir_all(root.join("data/files")).unwrap();
    (config, stores.unwrap_or_else(|| files_of(root)))
}

fn quick() -> Options {
    Options { patience: Duration::from_secs(20), stop_after: None, socket_at: None }
}

/// Every file under `dir` but the records' database, with its hash.
fn hashes(dir: &Path) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if path.is_dir() {
            found.extend(hashes(&path).into_iter().map(|(inner, hash)| (format!("{name}/{inner}"), hash)));
        } else if !name.starts_with("files.sqlite") {
            found.push((name, format!("{:x}", Sha256::digest(std::fs::read(&path).unwrap()))));
        }
    }
    found.sort();
    found
}

/// The new server holds all of the old one's community, and the old one is
/// read-only, saying where it went.
async fn moved_whole(old: &Old, config: &Config, stores: &Stores, outcome: Outcome) {
    let Outcome::Done { handed_off, files, .. } = outcome else { panic!("not done: {outcome:?}") };
    assert!(handed_off);
    assert_eq!(files, 2);
    let new = serve::open(config, stores, Opening::default()).await.unwrap();
    let community = &new.state.community;
    // The same keys, members, posts, packs and files.
    assert_eq!(new.state.agent.identity().to_json().unwrap(), old.state.agent.identity().to_json().unwrap());
    assert_eq!(community.store.members().unwrap().len(), 121);
    assert_eq!(community.store.member("did:peer:2.ana").unwrap().unwrap().role, Role::Admin);
    assert_eq!(community.store.post_by_id("p299").unwrap().unwrap().content, old.state.community.store.post_by_id("p299").unwrap().unwrap().content);
    assert_eq!(community.store.channels().unwrap().len(), old.state.community.store.channels().unwrap().len());
    assert_eq!(wyvrn_stickers::store::Store::open(stores.stickers.as_ref().unwrap()).unwrap().reserved_names().unwrap(), Some(vec!["workshop".to_string()]));
    let (old_files, new_files) = (old.state.community.files.as_ref().unwrap(), community.files.as_ref().unwrap());
    assert_eq!(new_files.host.store.every_file().unwrap().len(), old_files.host.store.every_file().unwrap().len());
    assert_eq!(hashes(&config.files.as_ref().unwrap().dir), hashes(&old.config.files.as_ref().unwrap().dir));
    // Served there, not moving, and nothing of the move left.
    assert!(!community.moving().unwrap());
    for setting in [moving::CODE_SETTING, moving::OUT_SETTING, moving::MOVED_TO_SETTING] {
        assert_eq!(community.store.setting(setting).unwrap(), None, "{setting}");
    }
    assert!(!moving_in::in_progress(stores).unwrap());

    // The old one: read-only, naming where it went, its snapshot gone.
    let left = &old.state.community;
    assert!(left.moving().unwrap());
    let ana = left.store.member("did:peer:2.ana").unwrap().unwrap();
    assert_eq!(left.community(&ana).unwrap()["moved_to"]["url"], config.server.public_url);
    // A member heard from is told where it went, reading or not, once an hour.
    let said = |kind: &str| serde_json::json!({ "id": unique(), "type": format!("https://wyvrn.app/community/1.0/{kind}"), "body": { "channel": "general" } });
    let at = now();
    left.store.set_joined("did:peer:2.ana", true).unwrap();
    let told = left.handle("did:peer:2.ana", &said("history-request"), at).unwrap();
    let notice = told.notices.iter().find(|(did, _)| did == "did:peer:2.ana").expect("ana told where it went");
    assert_eq!(notice.1["type"], "https://wyvrn.app/community/1.0/community");
    assert_eq!(notice.1["body"]["moved_to"]["url"], config.server.public_url);
    assert!(left.handle("did:peer:2.ana", &said("post"), at + 60).unwrap().notices.iter().all(|(did, _)| did != "did:peer:2.ana"), "not again within the hour");
    assert!(left.handle("did:peer:2.ana", &said("post"), at + 3601).unwrap().notices.iter().any(|(did, _)| did == "did:peer:2.ana"), "again after it");
    assert!(left.handle("did:peer:2.nobody", &said("post"), at).unwrap().notices.is_empty(), "only members");
    assert!(moving::outgoing(&left.store).unwrap().is_none());
    assert!(std::fs::read_dir(moving::snapshots_beside(&old.config)).map(|dir| dir.count()).unwrap_or(0) == 0);
    // And no new code is made there.
    assert!(moving::make_code(&left.store, "did:x", "http://x/", 60, now()).is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_community_moves_to_another_server_with_everything_and_the_old_one_stays_read_only() {
    let root = folder("old");
    let old = old_server(&root, files_of(&root)).await;
    let code = old.code(600);
    let new_root = folder("new");
    let (config, stores) = new_server(&new_root, None);

    let outcome = moving_in::move_in(&config, &stores, Some(&code.text()), quick()).await.unwrap();
    moved_whole(&old, &config, &stores, outcome).await;

    // A member's form or file (refused by the server, not Community::handle) is
    // told where it went, as anything else refused is, and the member is told
    // again in a `community` (marked as told: not again within the hour).
    let old_did = old.state.agent.did();
    let moved_to: serde_json::Value = serde_json::from_str(&old.state.community.store.setting(moving::MOVED_TO_SETTING).unwrap().unwrap()).unwrap();
    let new_did = moved_to["did"].as_str().unwrap().to_string();
    assert!(!new_did.is_empty() && new_did != old_did);
    let member = didcomm_agent::Agent::with_endpoint(didcomm_agent::Identity::generate().unwrap(), "http://127.0.0.1:9/").unwrap();
    let left = &old.state.community;
    left.store.set_member(&member.did(), Role::Member, now()).unwrap();
    left.store.set_joined(&member.did(), true).unwrap();
    for kind in ["https://wyvrn.app/files/1.0/put", "https://didcomm.org/workflow/1.0/start"] {
        let asked = serde_json::json!({ "type": kind, "id": unique(), "body": {} });
        match member.request(&old_did, &asked).await {
            Err(didcomm_agent::AgentError::Problem { code, report, .. }) => {
                assert_eq!(code, "e.p.req.moving", "{kind}");
                assert_eq!(report["body"]["args"], serde_json::json!([new_did, config.server.public_url]), "{kind}");
                assert!(report["body"]["comment"].as_str().unwrap().contains("has moved"), "{kind}");
            }
            other => panic!("{kind} not refused: {other:?}"),
        }
    }
    let post = serde_json::json!({ "id": unique(), "type": "https://wyvrn.app/community/1.0/post", "body": { "channel": "general" } });
    assert!(left.handle(&member.did(), &post, now()).unwrap().notices.iter().all(|(did, _)| *did != member.did()), "already told by the refusal");

    // The code is spent: another server with it is refused, and keeps nothing.
    let other = folder("other");
    let (config, stores) = new_server(&other, None);
    let refused = moving_in::move_in(&config, &stores, Some(&code.text()), quick()).await.unwrap_err();
    assert!(format!("{refused:#}").contains("e.p.req.handed-off"), "{refused:#}");
    assert!(!moving_in::in_progress(&stores).unwrap());

    // What is left of it removed by its operator.
    old.serving.abort();
    let said = moving::remove_moved(&old.config, &old.stores).unwrap();
    assert!(said.contains("removed"), "{said}");
    assert!(!old.config.identity.path.exists());
    assert!(!root.join("data/community.sqlite").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_community_goes_back_only_at_the_word_of_the_server_it_moved_to() {
    let root = folder("old");
    let old = old_server(&root, files_of(&root)).await;
    let code = old.code(600);
    let new_root = folder("new");
    let (config, stores) = new_server(&new_root, None);
    let outcome = moving_in::move_in(&config, &stores, Some(&code.text()), quick()).await.unwrap();
    moved_whole(&old, &config, &stores, outcome).await;
    let old_did = old.state.agent.did();

    // Anyone else asking it back (an admin of it, say, with keys of their own) is
    // refused, and nothing changes.
    let someone = didcomm_agent::Agent::with_endpoint(didcomm_agent::Identity::generate().unwrap(), "http://127.0.0.1:9/").unwrap();
    for kind in ["return", "returned"] {
        let asked = serde_json::json!({ "type": format!("{}/{kind}", moving::PIURI), "id": format!("rogue-{kind}"), "body": {} });
        match someone.request(&old_did, &asked).await {
            Err(didcomm_agent::AgentError::Problem { code, .. }) => assert_eq!(code, "e.p.req.not-moved-there"),
            other => panic!("{kind} not refused: {other:?}"),
        }
    }
    assert!(old.state.community.moving().unwrap());
    assert!(old.state.community.store.setting(moving::MOVED_TO_SETTING).unwrap().is_some());

    // From the server it moved to, but with keys that aren't the community's there:
    // refused (keys are carried back, and only the community's).
    let there = wyvrn_service::identity::load(&stores.community, &config.identity.path, "community").unwrap().unwrap();
    let as_there = didcomm_agent::Agent::with_endpoint(there, &config.server.public_url).unwrap();
    let junk: serde_json::Value = serde_json::from_str(&didcomm_agent::Identity::generate().unwrap().to_json().unwrap()).unwrap();
    let asked = serde_json::json!({ "type": format!("{}/returned", moving::PIURI), "id": "junk-keys", "body": { "identity": junk } });
    match as_there.request(&old_did, &asked).await {
        Err(didcomm_agent::AgentError::Problem { code, .. }) => assert_eq!(code, "e.p.msg.keys-not-the-communitys"),
        other => panic!("not refused: {other:?}"),
    }
    let asked = serde_json::json!({ "type": format!("{}/returned", moving::PIURI), "id": "no-keys", "body": {} });
    match as_there.request(&old_did, &asked).await {
        Err(didcomm_agent::AgentError::Problem { code, .. }) => assert_eq!(code, "e.p.msg.keys-missing"),
        other => panic!("not refused: {other:?}"),
    }
    assert!(old.state.community.moving().unwrap());

    // The server it moved to takes it back there.
    let said = moving_in::move_back(&config, &stores, None).await.unwrap();
    assert!(said.contains(&old.config.server.public_url), "{said}");
    let left = &old.state.community;
    assert!(!left.moving().unwrap());
    for setting in [moving::OUT_SETTING, moving::MOVED_TO_SETTING, moving::CODE_SETTING] {
        assert_eq!(left.store.setting(setting).unwrap(), None, "{setting}");
    }
    let ana = left.store.member("did:peer:2.ana").unwrap().unwrap();
    assert!(left.community(&ana).unwrap().get("moved_to").is_none());
    // A new move may be started from there again.
    moving::make_code(&left.store, &old_did, &old.config.server.public_url, 60, now()).unwrap();

    // Read-only where it was, naming the old server, and asked again it says so.
    let back = serve::open(&config, &stores, Opening::default()).await.unwrap();
    assert!(back.state.community.moving().unwrap());
    let ana = back.state.community.store.member("did:peer:2.ana").unwrap().unwrap();
    assert_eq!(back.state.community.community(&ana).unwrap()["moved_to"]["did"], old_did);
    let again = moving_in::move_back(&config, &stores, None).await.unwrap_err();
    assert!(format!("{again:#}").contains("isn't kept here") || format!("{again:#}").contains("e.p.req.not-moved"), "{again:#}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_community_goes_back_from_its_owners_page_inside_the_running_server() {
    use wyvrn_community::moving_back::{MoveBack, Progress, MOVE_BACK};
    use wyvrn_service::admin::Pages;
    let root = folder("old");
    let old = old_server(&root, files_of(&root)).await;
    let code = old.code(600);
    let new_root = folder("new");
    let (config, stores) = new_server(&new_root, None);
    let outcome = moving_in::move_in(&config, &stores, Some(&code.text()), quick()).await.unwrap();
    moved_whole(&old, &config, &stores, outcome).await;
    let old_did = old.state.agent.did();

    // The old server, moved away, offers no move back.
    let there = MoveBack::new(Arc::new(Standalone::new(old.config.clone(), old.stores.clone())));
    let _ = there.state.set(Arc::downgrade(&old.state));
    assert!(there.pages().is_empty());

    // The server it moved to, running, with the owner's page; its hold on its
    // address (a stand-in) let go before anything is handed over.
    let departure = Arc::new(Standalone::new(config.clone(), stores.clone()));
    let page = Arc::new(MoveBack::new(departure.clone()));
    let opening = Opening { owner_pages: Some(page.clone()), departure: Some(departure.clone()), ..Default::default() };
    let new = serve::open(&config, &stores, opening).await.unwrap();
    let _ = page.state.set(Arc::downgrade(&new.state));
    let holding = tokio::spawn(std::future::pending::<()>());
    *departure.holding.lock().unwrap() = Some(holding.abort_handle());
    assert_eq!(page.pages().iter().map(|page| page.id).collect::<Vec<_>>(), vec![MOVE_BACK]);
    assert!(page.view(MOVE_BACK, "did:owner", now()).unwrap().iter().any(|item| item["type"] == "button" && item["event"] == "move_back"));
    assert!(!new.state.community.moving().unwrap());

    page.act(MOVE_BACK, "move_back", &serde_json::json!({}), "did:owner", now()).unwrap();
    let mut said = String::new();
    for _ in 0..200 {
        match page.progress() {
            Progress::Done(done) => {
                said = done;
                break;
            }
            Progress::Failed(why) => panic!("failed: {why}"),
            _ => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    assert!(said.contains(&old.config.server.public_url), "{said}");
    assert!(holding.await.unwrap_err().is_cancelled(), "its hold on the address let go");

    // Open again at the old server; read-only here at once (no restart), naming it.
    assert!(!old.state.community.moving().unwrap());
    assert!(new.state.community.moving().unwrap());
    let ana = new.state.community.store.member("did:peer:2.ana").unwrap().unwrap();
    assert_eq!(new.state.community.community(&ana).unwrap()["moved_to"]["did"], old_did);
    assert_eq!(new.state.community.store.setting(moving::MOVED_FROM_SETTING).unwrap(), None);
    // The page says how it went, and there is nowhere left to go back to.
    assert!(page.view(MOVE_BACK, "did:owner", now()).unwrap().iter().any(|item| item["text"].as_str() == Some(said.as_str())));
    assert!(page.start().is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_stopped_part_way_picks_up_where_it_left_off_after_either_side_restarts() {
    let root = folder("old");
    let old = old_server(&root, files_of(&root)).await;
    let code = old.code(600);
    let new_root = folder("new");
    let (config, stores) = new_server(&new_root, None);

    // Stopped after a few pieces, as if the new server had been stopped.
    let stopped = moving_in::move_in(&config, &stores, Some(&code.text()), Options { stop_after: Some(5), ..quick() }).await.unwrap();
    assert!(matches!(stopped, Outcome::Stopped { pieces: 5 }), "{stopped:?}");
    assert!(moving_in::in_progress(&stores).unwrap());
    assert!(old.state.community.moving().unwrap(), "read-only once the transfer began");
    // Further on, into the files: a file part-way in.
    let into_files = table_pieces_asked(&old) - 5 + 2;
    let stopped = moving_in::move_in(&config, &stores, None, Options { stop_after: Some(into_files), ..quick() }).await.unwrap();
    assert!(matches!(stopped, Outcome::Stopped { .. }), "{stopped:?}");

    // The old server restarted meanwhile: the transfer, its snapshot and its
    // manifest are what they were.
    let old = old.restart().await;
    // The rest, with no code: carried on from what is held.
    let outcome = moving_in::move_in(&config, &stores, None, quick()).await.unwrap();
    moved_whole(&old, &config, &stores, outcome).await;
    // Nothing twice.
    let new = wyvrn_community::store::Store::open(&stores.community).unwrap();
    assert_eq!(new.members().unwrap().len(), 121);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_expired_replaced_or_used_code_is_refused_and_nothing_is_kept() {
    let root = folder("old");
    let old = old_server(&root, files_of(&root)).await;
    let store = &old.state.community.store;
    let refused = |error: anyhow::Error| {
        let said = format!("{error:#}");
        assert!(said.contains("code-refused"), "{said}");
    };

    // A wrong secret.
    let mut wrong = old.code(600);
    wrong.secret = "AAAA".repeat(10) + "AAA";
    let (config, stores) = new_server(&folder("wrong"), None);
    refused(moving_in::move_in(&config, &stores, Some(&wrong.text()), quick()).await.unwrap_err());
    assert!(!moving_in::in_progress(&stores).unwrap());
    assert!(!old.state.community.moving().unwrap(), "nothing begun");
    // Five wrong secrets spend it: the right one is no good after.
    for _ in 0..4 {
        refused(moving_in::move_in(&config, &stores, Some(&wrong.text()), quick()).await.unwrap_err());
    }
    assert!(store.setting(moving::CODE_SETTING).unwrap().is_none(), "spent");

    // Run out, by the old server's clock.
    let mut expired = moving::make_code(store, &old.state.agent.did(), "http://x/", 60, now() - 120).unwrap();
    expired.exp = now() + 600;
    let error = moving_in::move_in(&config, &stores, Some(&expired.text()), quick()).await.unwrap_err();
    assert!(format!("{error:#}").contains("run out"), "{error:#}");
    // Run out by the new one's: not even asked.
    let mut late = old.code(600);
    late.exp = now() - 1;
    assert!(format!("{:#}", moving_in::move_in(&config, &stores, Some(&late.text()), quick()).await.unwrap_err()).contains("run out"));

    // Replaced by a newer one.
    let first = old.code(600);
    let second = old.code(600);
    refused(moving_in::move_in(&config, &stores, Some(&first.text()), quick()).await.unwrap_err());

    // Used by one server: refused to another while that one's transfer goes on.
    let (config_a, stores_a) = new_server(&folder("first"), None);
    let stopped = moving_in::move_in(&config_a, &stores_a, Some(&second.text()), Options { stop_after: Some(1), ..quick() }).await.unwrap();
    assert!(matches!(stopped, Outcome::Stopped { .. }));
    let (config_b, stores_b) = new_server(&folder("second"), None);
    refused(moving_in::move_in(&config_b, &stores_b, Some(&second.text()), quick()).await.unwrap_err());
    assert!(!moving_in::in_progress(&stores_b).unwrap());
    let empty = wyvrn_community::store::Store::open(&stores_b.community).unwrap();
    assert!(empty.members().unwrap().is_empty());
    assert!(wyvrn_service::identity::load(&stores_b.community, &config_b.identity.path, "community").unwrap().is_none());

    // Called off on the old server: open again, and the first server's carrying
    // on is refused; given up there, it is empty again.
    assert!(moving::cancel(&old.state).unwrap());
    assert!(!old.state.community.moving().unwrap());
    let error = moving_in::move_in(&config_a, &stores_a, None, quick()).await.unwrap_err();
    assert!(format!("{error:#}").contains("transfer-unknown"), "{error:#}");
    assert!(moving_in::abandon(&config_a, &stores_a).unwrap());
    assert!(!moving_in::in_progress(&stores_a).unwrap());
    assert!(wyvrn_community::store::Store::open(&stores_a.community).unwrap().members().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_comes_in_other_than_its_hash_says_is_not_kept() {
    let root = folder("old");
    let old = old_server(&root, files_of(&root)).await;
    let code = old.code(600);
    let (config, stores) = new_server(&folder("new"), None);
    // The tables in, and the snapshot made.
    moving_in::move_in(&config, &stores, Some(&code.text()), Options { stop_after: Some(0), ..quick() }).await.unwrap();
    let tables = table_pieces_asked(&old);
    moving_in::move_in(&config, &stores, None, Options { stop_after: Some(tables), ..quick() }).await.unwrap();
    let out = moving::outgoing(&old.state.community.store).unwrap().unwrap();
    // A file of the snapshot changed under it (as a sender sending what it never
    // described would): the same size, other bytes.
    let manifest: moving::Manifest = serde_json::from_slice(&std::fs::read(out.snapshot.join("manifest.json")).unwrap()).unwrap();
    let big = manifest.files.iter().find(|file| file.size > PIECE as u64).unwrap().clone();
    let at = out.snapshot.join("files").join(&big.path);
    let mut bytes = std::fs::read(&at).unwrap();
    bytes[PIECE + 7] ^= 0xff;
    std::fs::write(&at, &bytes).unwrap();
    let error = moving_in::move_in(&config, &stores, None, quick()).await.unwrap_err();
    assert!(format!("{error:#}").contains("hash doesn't match"), "{error:#}");
    let place = config.files.as_ref().unwrap().dir.join(&big.path);
    assert!(!place.exists(), "a file that doesn't check isn't kept");
    assert!(wyvrn_service::identity::load(&stores.community, &config.identity.path, "community").unwrap().is_none(), "nor the keys asked for");
    // Put right, it comes in whole.
    bytes[PIECE + 7] ^= 0xff;
    std::fs::write(&at, &bytes).unwrap();
    let outcome = moving_in::move_in(&config, &stores, None, quick()).await.unwrap();
    moved_whole(&old, &config, &stores, outcome).await;
    assert_eq!(std::fs::read(&place).unwrap(), big_file());
}

/// Out of MySQL (or MariaDB) and into it: the old server's three stores in one
/// database (`s_` and `f_`), the new one's each in a database of its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_community_moves_out_of_and_into_mysql() {
    let Some(one) = mysql_database("old") else { return };
    let root = folder("old");
    let old_stores = Stores::beside(one.clone(), Some(one.clone()), Some(one));
    let old = old_server(&root, old_stores).await;
    let code = old.code(600);
    let new_root = folder("new");
    let stores = Stores::beside(mysql_database("community").unwrap(), Some(mysql_database("stickers").unwrap()), Some(mysql_database("files").unwrap()));
    let (config, stores) = new_server(&new_root, Some(stores));
    let stopped = moving_in::move_in(&config, &stores, Some(&code.text()), Options { stop_after: Some(7), ..quick() }).await.unwrap();
    assert!(matches!(stopped, Outcome::Stopped { .. }));
    let outcome = moving_in::move_in(&config, &stores, None, quick()).await.unwrap();
    moved_whole(&old, &config, &stores, outcome).await;
    // The keys in the database, where the server finds them with no file.
    let held = wyvrn_service::identity::load_or_generate(&stores.community, &new_root.join("no-such-identity.json"), "community").unwrap();
    assert_eq!(held.to_json().unwrap(), old.state.agent.identity().to_json().unwrap());
}

/// On the old server's WebSocket: every message of the move on the one
/// connection, none posted, pieces raw beside their answers as over HTTPS.
#[tokio::test(flavor = "multi_thread")]
async fn a_community_moves_over_the_old_servers_websocket() {
    let root = folder("old");
    let old = old_server(&root, files_of(&root)).await;
    let code = old.code(600);
    let (config, stores) = new_server(&folder("new"), None);
    let socket_at = format!("ws://{}/", old.listener_at);
    let outcome = moving_in::move_in(&config, &stores, Some(&code.text()), Options { socket_at: Some(socket_at), ..quick() }).await.unwrap();
    assert_eq!(old.posts.load(std::sync::atomic::Ordering::Relaxed), 0, "nothing posted: all of it on the socket");
    moved_whole(&old, &config, &stores, outcome).await;
}

/// Where the socket can't be opened, the move is asked over HTTPS instead.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_whose_websocket_cant_be_opened_goes_over_https() {
    let root = folder("old");
    let old = old_server(&root, files_of(&root)).await;
    let code = old.code(600);
    let (config, stores) = new_server(&folder("new"), None);
    let nowhere = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
    let outcome = moving_in::move_in(&config, &stores, Some(&code.text()), Options { socket_at: Some(format!("ws://{nowhere}/")), ..quick() }).await.unwrap();
    assert!(old.posts.load(std::sync::atomic::Ordering::Relaxed) > 0);
    moved_whole(&old, &config, &stores, outcome).await;
}

/// Into one MySQL (or MariaDB) database holding all three stores, as a server
/// given a bare `DATABASE_URL` keeps them: the packs' and files' tables (their
/// marks of what was done on opening among them) aren't taken for a community
/// already there.
#[tokio::test(flavor = "multi_thread")]
async fn a_community_moves_into_one_mysql_database_holding_its_packs_and_files() {
    let Some(one) = mysql_database("one") else { return };
    let root = folder("old");
    let old = old_server(&root, files_of(&root)).await;
    let code = old.code(600);
    let new_root = folder("new");
    let (config, stores) = new_server(&new_root, Some(Stores::beside(one.clone(), Some(one.clone()), Some(one))));
    assert!(matches!(stores.files, Some(Location::Shared { .. })));
    let outcome = moving_in::move_in(&config, &stores, Some(&code.text()), quick()).await.unwrap();
    moved_whole(&old, &config, &stores, outcome).await;
}

/// How fast a move of some size goes, at the real piece size: not run by
/// default (`cargo test --release --test moving -- --ignored --nocapture
/// how_fast`). WYVRN_MOVE_MIB (256) of files in 16 MiB files, and
/// WYVRN_MOVE_POSTS (50000) posts.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn how_fast_a_move_goes() {
    let mib: usize = std::env::var("WYVRN_MOVE_MIB").ok().and_then(|n| n.parse().ok()).unwrap_or(256);
    let posts: usize = std::env::var("WYVRN_MOVE_POSTS").ok().and_then(|n| n.parse().ok()).unwrap_or(50_000);
    let piece: usize = std::env::var("WYVRN_MOVE_PIECE_MIB").ok().and_then(|n| n.parse::<usize>().ok()).map(|n| n * 1024 * 1024).unwrap_or(moving::PIECE_BYTES);
    let root = folder("speed-old");
    let stores = files_of(&root);
    // Peers here are on this machine: the agent POSTs to public addresses only, unless told (LIB-4).
    didcomm_agent::allow_private_hosts();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let config = config(&root, &url);
    std::fs::create_dir_all(root.join("data/files")).unwrap();
    let old = open_old_cut(&config, &stores, listener, piece).await;
    let store = &old.state.community.store;
    store.set_member("did:peer:2.ana", Role::Admin, 1).unwrap();
    store.add_channel("general", "general", "Everything", "did:peer:2.ana", 3).unwrap();
    let ana = store.member("did:peer:2.ana").unwrap().unwrap();
    for n in 0..posts {
        store.add_post("general", &format!("p{n}"), &format!("Post {n}: {}", "words ".repeat(n % 40)), &ana, None, None, 10 + n as i64).unwrap();
    }
    let files = old.state.community.files.as_ref().unwrap();
    let mut left = mib * 1024 * 1024;
    let mut n = 0u32;
    while left > 0 {
        let size = left.min(16 * 1024 * 1024);
        let bytes: Vec<u8> = (0..size as u32).map(|i| (i.wrapping_add(n).wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        files.keep_bytes("did:peer:2.ana", &format!("f{n}.bin"), "application/octet-stream", &bytes, 21).unwrap();
        left -= size;
        n += 1;
    }
    let code = old.code(3600);
    let new_root = folder("speed-new");
    let (new_config, new_stores) = new_server(&new_root, None);
    let started = std::time::Instant::now();
    let outcome = moving_in::move_in(&new_config, &new_stores, Some(&code.text()), Options { patience: Duration::from_secs(120), socket_at: None, stop_after: None }).await.unwrap();
    let took = started.elapsed();
    assert!(matches!(outcome, Outcome::Done { handed_off: true, .. }), "{outcome:?}");
    println!("moved {mib} MiB of files and {posts} posts in {:.2}s: {:.1} MiB/s", took.as_secs_f64(), mib as f64 / took.as_secs_f64());
    // Both servers are this process: the most memory it has held.
    let peak = std::fs::read_to_string("/proc/self/status").unwrap_or_default().lines().find(|l| l.starts_with("VmHWM")).unwrap_or("").to_string();
    println!("{peak}");
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&new_root);
}
