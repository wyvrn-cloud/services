//! A community moved here from another server, over DIDComm
//! (community-move/1.0): the new server's side. Started with the migration code
//! the old server gave the owner (`COMMUNITY_MOVE_CODE`, or `wyvrn-community
//! move-in <code>`), before the server has keys of its own.
//!
//! Each table's rows go into the store this server's configuration names, a piece
//! at a time, each piece in one transaction with the note that it is held; each
//! file into the files folder, beside its place until all of it is in and its hash
//! checks. What is held is kept where the community is (`wyvrn_moving_in`, in each
//! store), so a dropped connection or a restart picks up at the next piece. Once
//! everything checks against the manifest, the keys are asked for and kept, last,
//! as `import` keeps them: until they are in, a server started from what is here
//! isn't the community.

use std::collections::HashMap;
use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use didcomm_agent::{Agent, AgentError, Binaries, Identity, Received};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{mpsc, oneshot};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use wyvrn_service::db::{Db, Location, Schema, Value as Cell};

use crate::config::Config;
use crate::moving::{plain_path, piece_hash, row_cells, table_hash, Code, Manifest, LONG_FORMS, MOST_PIECE_BYTES, MOST_WINDOW, PIURI, STORES};
use crate::serve::Stores;

/// What is held of a move, in each store it fills.
const PROGRESS: Schema = Schema {
    sqlite: "CREATE TABLE IF NOT EXISTS wyvrn_moving_in (what TEXT NOT NULL PRIMARY KEY, value TEXT NOT NULL)",
    mysql: "CREATE TABLE IF NOT EXISTS wyvrn_moving_in (what VARCHAR(255) NOT NULL PRIMARY KEY, value LONGTEXT NOT NULL) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin",
};
const NOTHING: Schema = Schema { sqlite: "", mysql: "" };
const SESSION: &str = "session";
/// What a file is kept as while it comes in.
const PART: &str = ".move-part";

/// How a move in is run.
#[derive(Debug, Clone)]
pub struct Options {
    /// How long one step is tried again before the move stops (to be started
    /// again, where it picks up).
    pub patience: Duration,
    /// Stops once this many pieces have been taken, as if the process had been
    /// stopped: for tests of resuming.
    pub stop_after: Option<usize>,
    /// Where the old server's WebSocket is, rather than where its DID document
    /// says: for tests, whose servers are at `http://127.0.0.1`.
    pub socket_at: Option<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self { patience: Duration::from_secs(15 * 60), stop_after: None, socket_at: None }
    }
}

/// How a move in ended.
#[derive(Debug)]
pub enum Outcome {
    /// Everything is here, the keys too, and the old server has handed off (or
    /// didn't say so in time: `handed_off` false).
    Done { tables: usize, rows: u64, files: usize, bytes: u64, did: String, handed_off: bool },
    /// Stopped as `Options::stop_after` asked.
    Stopped { pieces: usize },
}

/// A move in, as it is kept between runs.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Session {
    community: String,
    code: String,
    /// Kept only until the old server has answered `request`.
    secret: Option<String>,
    /// This server's own keys for the move: the DID the transfer is bound to.
    identity: String,
    transfer: Option<String>,
    manifest: Option<Manifest>,
    /// `requested`, `receiving`, `keys-kept`.
    state: String,
}

/// Whether a move in is going on in `to` (the server isn't to start without
/// finishing it).
pub fn in_progress(to: &Stores) -> anyhow::Result<bool> {
    Ok(read_session(&Db::open(&to.community, &PROGRESS, "community")?)?.is_some())
}

fn read_session(db: &Db) -> anyhow::Result<Option<Session>> {
    let text: Option<String> = db.lock().as_they_are(|s| s.query_row("SELECT value FROM wyvrn_moving_in WHERE what = ?1", &[Cell::Text(SESSION.into())], |row| row.get(0)))?;
    Ok(text.map(|text| serde_json::from_str(&text)).transpose()?)
}

fn keep_session(db: &Db, session: &Session) -> anyhow::Result<()> {
    let text = serde_json::to_string(session)?;
    db.lock().as_they_are(|s| {
        s.transaction(|s| {
            s.execute("DELETE FROM wyvrn_moving_in WHERE what = ?1", &[Cell::Text(SESSION.into())])?;
            s.execute("INSERT INTO wyvrn_moving_in (what, value) VALUES (?1, ?2)", &[Cell::Text(SESSION.into()), Cell::Text(text)])?;
            Ok::<_, wyvrn_service::db::Error>(())
        })
    })?;
    Ok(())
}

/// The stores of `to` by the manifest's names.
fn targets(to: &Stores) -> Vec<(&'static str, &'static str, &Location)> {
    let mut targets = vec![("community", "community", &to.community)];
    if let Some(stickers) = &to.stickers {
        targets.push(("stickers", "stickers", stickers));
    }
    if let Some(files) = &to.files {
        targets.push(("files", "files", files));
    }
    targets
}

/// Every store's tables made, as its service makes them.
fn make_tables(config: &Config, to: &Stores) -> anyhow::Result<()> {
    crate::store::Store::open(&to.community)?;
    wyvrn_service::profile::Kept::open(&to.community, "community")?;
    wyvrn_service::hosted_address::Kept::open(&to.community, "community")?;
    if let Some(stickers) = &to.stickers {
        wyvrn_stickers::store::Store::open(stickers)?;
    }
    if let (Some(files), Some(records)) = (&config.files, &to.files) {
        wyvrn_files::store::Store::open(records, &files.dir)?;
    }
    Ok(())
}

/// Refuses a target that holds a community, or anything at all.
fn refuse_held(config: &Config, to: &Stores) -> anyhow::Result<()> {
    anyhow::ensure!(
        wyvrn_service::identity::load(&to.community, &config.identity.path, "community")?.is_none(),
        "this server holds a community's keys already: a community is moved only into an empty one"
    );
    // Packs' and files' tables kept in the community's own database, under their
    // prefixes: each store looks at its own, which leaves out what every store
    // writes on opening (`wyvrn_migrated`'s marks), as `make_tables` just did.
    let shared: Vec<String> = targets(to)
        .into_iter()
        .filter_map(|(_, _, location)| match location {
            Location::Shared { prefix, .. } => Some(prefix.clone()),
            _ => None,
        })
        .collect();
    for (name, service, location) in targets(to) {
        let own_database = !matches!(location, Location::Shared { .. });
        let db = Db::open(location, &NOTHING, service)?;
        let mut session = db.lock();
        for table in session.tables()? {
            if table == "wyvrn_moving_in" || (own_database && shared.iter().any(|prefix| table.starts_with(prefix.as_str()))) {
                continue;
            }
            let rows: i64 = session.query_value(&format!("SELECT COUNT(*) FROM \"{table}\""), &[])?;
            anyhow::ensure!(rows == 0, "{name}'s {table} at {location} isn't empty: a community is moved only into an empty one");
        }
    }
    Ok(())
}

/// Moves the community a migration code names into `to`, or carries on with the
/// move already going on there. `code` may be left out to carry on.
pub async fn move_in(config: &Config, to: &Stores, code: Option<&str>, options: Options) -> anyhow::Result<Outcome> {
    let blocking = |work: Box<dyn FnOnce() -> anyhow::Result<()> + Send>| tokio::task::spawn_blocking(work);
    {
        let (config, to) = (config.clone(), to.clone());
        blocking(Box::new(move || make_tables(&config, &to))).await??;
    }
    let own = Db::open(&to.community, &PROGRESS, "community")?;
    let mut session = match (read_session(&own)?, code) {
        (Some(session), Some(code)) => {
            let code = Code::parse(code)?;
            anyhow::ensure!(code.id == session.code, "a move with another migration code is going on here: finish it, or run `wyvrn-community move-in --abandon` first");
            session
        }
        (Some(session), None) => session,
        (None, Some(code)) => {
            let code = Code::parse(code)?;
            {
                let (config, to) = (config.clone(), to.clone());
                blocking(Box::new(move || refuse_held(&config, &to))).await??;
            }
            anyhow::ensure!(code.exp > wyvrn_service::now(), "that migration code has run out: ask the old server for a new one");
            let session = Session { community: code.community, code: code.id, secret: Some(code.secret), identity: Identity::generate()?.to_json()?, transfer: None, manifest: None, state: "requested".into() };
            keep_session(&own, &session)?;
            session
        }
        (None, None) => anyhow::bail!("no migration code given (COMMUNITY_MOVE_CODE), and no move is going on here"),
    };
    let agent = Agent::new(Identity::from_json(&session.identity)?)?;
    tracing::info!(community = %session.community, as_did = %agent.did(), "moving a community here");
    let agent = Arc::new(agent);
    let socket = Arc::new(MoveSocket::new(agent.clone(), session.community.clone(), options.socket_at.clone()));
    let mut asking = Asking { agent, to: session.community.clone(), patience: options.patience, socket };

    // The transfer, and its manifest once it is ready.
    if session.state == "requested" {
        if session.transfer.is_none() {
            let secret = session.secret.clone().ok_or_else(|| anyhow::anyhow!("the move's code is gone: start over with a new one (`move-in --abandon`)"))?;
            let mut body = json!({ "code": session.code, "secret": secret, "to": { "url": config.server.public_url } });
            if let Some(did) = would_be(config) {
                body["to"]["did"] = json!(did);
            }
            let answer = match asking.ask("request", body).await {
                Ok(answer) => answer,
                Err(error) => {
                    // Refused (or never answered): nothing was taken, and nothing is
                    // kept of it, so the next run starts again with whatever code
                    // it is given.
                    own.lock().execute("DROP TABLE IF EXISTS \"wyvrn_moving_in\"", &[])?;
                    return Err(error);
                }
            };
            session.transfer = Some(answer["body"]["transfer"].as_str().ok_or_else(|| anyhow::anyhow!("the old server named no transfer"))?.to_string());
            session.secret = None;
            keep_session(&own, &session)?;
            if answer["body"]["state"] == "ready" {
                session.manifest = Some(manifest_of(&answer["body"])?);
            }
        }
        let transfer = session.transfer.clone().unwrap_or_default();
        while session.manifest.is_none() {
            let answer = asking.ask("get-manifest", json!({ "transfer": transfer })).await?;
            if answer["body"]["state"] == "ready" {
                session.manifest = Some(manifest_of(&answer["body"])?);
            } else {
                // 0 is "ask again now": the next get-manifest is held until it is ready.
                let wait = answer["body"]["retry_after"].as_u64().unwrap_or(2).min(60);
                tokio::time::sleep(Duration::from_secs(wait)).await;
            }
        }
        let manifest = session.manifest.clone().unwrap_or_else(|| unreachable!());
        {
            let (config, to, manifest) = (config.clone(), to.clone(), manifest.clone());
            blocking(Box::new(move || fits(&config, &to, &manifest))).await??;
        }
        session.state = "receiving".into();
        keep_session(&own, &session)?;
        let rows: u64 = manifest.tables.iter().map(|table| table.rows).sum();
        let bytes: u64 = manifest.files.iter().map(|file| file.size).sum();
        tracing::info!(tables = manifest.tables.len(), rows, files = manifest.files.len(), bytes, "the old server's manifest is in: taking it");
    }
    let transfer = session.transfer.clone().ok_or_else(|| anyhow::anyhow!("the move has no transfer"))?;
    let manifest = session.manifest.clone().ok_or_else(|| anyhow::anyhow!("the move has no manifest"))?;

    let mut stores: HashMap<&str, Db> = HashMap::new();
    for (name, service, location) in targets(to) {
        stores.insert(name, Db::open(location, &PROGRESS, service)?);
    }
    let mut taken = 0usize;
    if session.state == "receiving" {
        // What is still to be asked for, in the order it is kept: the tables'
        // pieces not held, then the files from where each left off. Up to the
        // manifest's `window` are asked at once, each on its own task, and the
        // answers are taken in that order, so a file is still written from its
        // start and what is held is still where a run picks up.
        let files_dir = config.files.as_ref().map(|files| files.dir.clone());
        let mut asked: Vec<(Value, fn(&Value, &Binaries) -> anyhow::Result<()>)> = Vec::new();
        // An empty table's one piece is known from the manifest (no rows): not
        // asked for, but kept as taken, a store's all at once.
        for (name, db) in &stores {
            let empty: Vec<&str> = manifest.tables.iter().filter(|table| table.store == *name && table.rows == 0 && table.pieces == 1).map(|table| table.name.as_str()).collect();
            keep_empty(db, &empty)?;
        }
        let mut tables_held = Vec::new();
        for table in &manifest.tables {
            let db = stores.get(table.store.as_str()).ok_or_else(|| anyhow::anyhow!("this server keeps no {} store", table.store))?;
            let held = held_pieces(db, &table.name)?;
            for number in (0..table.pieces).filter(|number| !held.contains_key(number)) {
                asked.push((json!({ "transfer": transfer, "store": table.store, "table": table.name, "piece": number }), check_rows));
            }
            tables_held.push(held);
        }
        let mut files_from = Vec::new();
        for file in &manifest.files {
            let dir = files_dir.clone().ok_or_else(|| anyhow::anyhow!("this server keeps no files ([files])"))?;
            if progress(&own, &format!("f:{}", file.path))?.is_some() {
                files_from.push(None);
                continue;
            }
            let part = PathBuf::from(format!("{}{PART}", dir.join(&file.path).display()));
            let had = std::fs::metadata(&part).map(|meta| meta.len()).unwrap_or(0).min(file.size);
            let from = had - had % manifest.piece_bytes;
            let mut offset = from;
            while offset < file.size {
                asked.push((json!({ "transfer": transfer, "file": file.path, "offset": offset }), check_bytes));
                offset += manifest.piece_bytes;
            }
            files_from.push(Some(from));
        }
        let window = manifest.window.clamp(1, MOST_WINDOW) as usize;
        let mut answers = {
            let asking = asking.clone();
            futures_util::stream::iter(asked.into_iter().map(move |(body, check)| {
                let asking = asking.clone();
                tokio::spawn(async move { asking.ask_checked("get-piece", body, check).await })
            }))
            .buffered(window)
        };
        let mut next = async || -> anyhow::Result<(Value, Binaries)> { answers.next().await.ok_or_else(|| anyhow::anyhow!("an answer went missing"))?? };

        for (table, held) in manifest.tables.iter().zip(&tables_held) {
            let db = stores.get(table.store.as_str()).ok_or_else(|| anyhow::anyhow!("this server keeps no {} store", table.store))?;
            for number in (0..table.pieces).filter(|number| !held.contains_key(number)) {
                if options.stop_after.is_some_and(|most| taken >= most) {
                    return Ok(Outcome::Stopped { pieces: taken });
                }
                let (answer, _) = next().await?;
                anyhow::ensure!(answer["body"]["table"] == table.name.as_str() && answer["body"]["piece"] == number, "the old server sent another piece than {}'s {number}", table.name);
                keep_rows(db, &table.name, number, &answer["body"])?;
                taken += 1;
            }
        }
        // The files, each beside its place until all of it is in and it checks.
        for (file, from) in manifest.files.iter().zip(files_from) {
            let Some(mut offset) = from else { continue };
            let dir = files_dir.clone().ok_or_else(|| anyhow::anyhow!("this server keeps no files ([files])"))?;
            let place = dir.join(&file.path);
            let part = PathBuf::from(format!("{}{PART}", place.display()));
            if let Some(parent) = place.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut writing = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(&part)?;
            writing.set_len(offset)?;
            writing.seek(SeekFrom::Start(offset))?;
            // Hashed as it is written, when it is written from its start.
            let mut hashing = (offset == 0).then(Sha256::new);
            while offset < file.size {
                if options.stop_after.is_some_and(|most| taken >= most) {
                    return Ok(Outcome::Stopped { pieces: taken });
                }
                let (answer, mut binaries) = next().await?;
                anyhow::ensure!(answer["body"]["file"] == file.path.as_str() && answer["body"]["offset"].as_u64() == Some(offset), "the old server sent another piece of {}", file.path);
                let bytes = attachment_bytes(&answer, &mut binaries)?;
                anyhow::ensure!(!bytes.is_empty() && (bytes.len() as u64 == manifest.piece_bytes || offset + bytes.len() as u64 == file.size), "the old server sent a piece of {} of the wrong size", file.path);
                writing.write_all(&bytes)?;
                writing.sync_data()?;
                if let Some(hash) = hashing.as_mut() {
                    hash.update(&bytes);
                }
                offset += bytes.len() as u64;
                taken += 1;
            }
            drop(writing);
            let got = match hashing {
                Some(hash) => hex(&hash.finalize()),
                None => {
                    let mut hash = Sha256::new();
                    std::io::copy(&mut std::fs::File::open(&part)?, &mut hash)?;
                    hex(&hash.finalize())
                }
            };
            if got != file.sha256 {
                std::fs::remove_file(&part)?;
                anyhow::bail!("{} came in other than the manifest says (its hash doesn't match): run again to take it again", file.path);
            }
            anyhow::ensure!(!place.exists(), "{} is there already", place.display());
            std::fs::rename(&part, &place)?;
            note(&own, &format!("f:{}", file.path), &got)?;
        }
        drop(next);

        // Everything checked against the manifest before the keys are asked for.
        for table in &manifest.tables {
            let db = stores.get(table.store.as_str()).ok_or_else(|| anyhow::anyhow!("this server keeps no {} store", table.store))?;
            let held = held_pieces(db, &table.name)?;
            let hashes: Vec<[u8; 32]> = (0..table.pieces).map(|n| held.get(&n).copied().ok_or_else(|| anyhow::anyhow!("piece {n} of {} is missing", table.name))).collect::<anyhow::Result<_>>()?;
            anyhow::ensure!(table_hash(&hashes) == table.sha256, "{}'s {} came in other than the manifest says", table.store, table.name);
            if table.name != LONG_FORMS {
                let rows: i64 = db.lock().query_value(&format!("SELECT COUNT(*) FROM \"{}\"", table.name), &[])?;
                anyhow::ensure!(rows as u64 == table.rows, "{}'s {} holds {rows} rows, not the {} sent", table.store, table.name, table.rows);
            }
        }
        anyhow::ensure!(manifest.computed_digest() == manifest.digest, "the manifest doesn't hold together (its digest)");

        let answer = asking.ask("verified", json!({ "transfer": transfer, "digest": manifest.digest })).await?;
        let identity = Identity::from_json(&serde_json::to_string(&answer["body"]["identity"])?).map_err(|_| anyhow::anyhow!("the old server sent no keys"))?;
        anyhow::ensure!(the_communitys(&identity, &session.community).await?, "the keys sent aren't those of {}: nothing is kept", session.community);
        // The keys last, as import keeps them: until they are in, nothing here is
        // the community.
        let store = crate::store::Store::open(&to.community)?;
        store.set_setting(crate::community::MOVING_SETTING, "0")?;
        // Where it came from: what `move-back` returns it to.
        store.set_setting(crate::moving::MOVED_FROM_SETTING, &session.community)?;
        drop(store);
        wyvrn_service::identity::keep(&to.community, &config.identity.path, "community", &identity)?;
        session.state = "keys-kept".into();
        keep_session(&own, &session)?;
        tracing::warn!(community = %session.community, "the community's keys are kept here");
    }

    // Done: said to the old server, which hands off. Tried a while, but this server
    // holds everything now, whatever it answers.
    let identity = wyvrn_service::identity::load(&to.community, &config.identity.path, "community")?.ok_or_else(|| anyhow::anyhow!("the keys went missing"))?;
    let did = wyvrn_service::address::build_agent(identity, &config.server.public_url, config.server.did_method)?.0.did();
    asking.patience = asking.patience.min(Duration::from_secs(60));
    let handed_off = match asking.ask("complete", json!({ "transfer": transfer, "moved_to": { "url": config.server.public_url, "did": did } })).await {
        Ok(_) => true,
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "the old server didn't say it handed off: it may need its operator to stop it");
            false
        }
    };
    // What was kept of the move, gone.
    for db in stores.values() {
        db.lock().execute("DROP TABLE IF EXISTS \"wyvrn_moving_in\"", &[])?;
    }
    drop(own);
    let rows = manifest.tables.iter().map(|table| table.rows).sum();
    let bytes = manifest.files.iter().map(|file| file.size).sum();
    tracing::info!(%did, tables = manifest.tables.len(), rows, files = manifest.files.len(), "a community moved here");
    Ok(Outcome::Done { tables: manifest.tables.len(), rows, files: manifest.files.len(), bytes, did, handed_off })
}

/// The DID this server will be the community at, from its configuration, if
/// that says so without its keys (a `did:web`).
fn would_be(config: &Config) -> Option<String> {
    (config.server.did_method == wyvrn_service::address::DidMethod::Web).then(|| wyvrn_service::address::did_web_for(&config.server.public_url).ok()).flatten()
}

/// Whether `identity`'s key-agreement key is one the document of `community`
/// lists: the keys it says are the community's are.
pub(crate) async fn the_communitys(identity: &Identity, community: &str) -> anyhow::Result<bool> {
    let own = identity.did_document("did:example:x", "");
    let wanted: Vec<String> = own["verificationMethod"].as_array().into_iter().flatten().filter_map(|method| method["publicKeyMultibase"].as_str().map(str::to_string)).collect();
    let document = didcomm_quickstart::default_resolver().resolve(community).await.map_err(|error| anyhow::anyhow!("resolving {community}: {error}"))?;
    let listed: Vec<String> = document["verificationMethod"].as_array().into_iter().flatten().filter_map(|method| method["publicKeyMultibase"].as_str().map(str::to_string)).collect();
    // The key-agreement key at least (what every message here was encrypted with).
    Ok(wanted.get(1).is_some_and(|key| listed.contains(key)))
}

/// Refuses a manifest this server has no place for, before anything is taken.
fn fits(config: &Config, to: &Stores, manifest: &Manifest) -> anyhow::Result<()> {
    anyhow::ensure!(manifest.piece_bytes > 0 && manifest.piece_bytes as usize <= MOST_PIECE_BYTES, "the old server's pieces are too big ({} bytes)", manifest.piece_bytes);
    let mut held: HashMap<&str, Vec<String>> = HashMap::new();
    for (name, service, location) in targets(to) {
        held.insert(name, Db::open(location, &NOTHING, service)?.lock().tables()?);
    }
    for table in &manifest.tables {
        anyhow::ensure!(STORES.iter().any(|(name, _)| *name == table.store), "the old server sends a store this server doesn't know ({})", table.store);
        let tables = held.get(table.store.as_str()).ok_or_else(|| {
            anyhow::anyhow!("the community keeps {} (its {}), which this server isn't set up to keep: set [{}] in its configuration", if table.store == "files" { "files" } else { "packs" }, table.store, table.store)
        })?;
        anyhow::ensure!(
            table.name == LONG_FORMS || tables.contains(&table.name),
            "the old server keeps a table this one doesn't ({}'s {}): update this server first",
            table.store,
            table.name
        );
        anyhow::ensure!(table.rows_per_piece > 0 && table.pieces > 0, "the manifest's {} has no pieces", table.name);
    }
    if !manifest.files.is_empty() {
        anyhow::ensure!(config.files.is_some(), "the community keeps files, and this server isn't set up to keep them: set [files] in its configuration");
    }
    for file in &manifest.files {
        anyhow::ensure!(plain_path(&file.path), "the old server names a file at {:?}, which isn't one", file.path);
    }
    Ok(())
}

fn manifest_of(body: &Value) -> anyhow::Result<Manifest> {
    serde_json::from_value(body.clone()).map_err(|error| anyhow::anyhow!("the old server's manifest isn't one: {error}"))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Option<[u8; 32]> {
    let bytes: Vec<u8> = (0..text.len()).step_by(2).map(|at| text.get(at..at + 2).and_then(|pair| u8::from_str_radix(pair, 16).ok())).collect::<Option<_>>()?;
    bytes.try_into().ok()
}

fn progress(db: &Db, what: &str) -> anyhow::Result<Option<String>> {
    Ok(db.lock().query_row("SELECT value FROM wyvrn_moving_in WHERE what = ?1", &[Cell::Text(what.into())], |row| row.get(0))?)
}

fn note(db: &Db, what: &str, value: &str) -> anyhow::Result<()> {
    db.lock().execute("INSERT INTO wyvrn_moving_in (what, value) VALUES (?1, ?2)", &[Cell::Text(what.into()), Cell::Text(value.into())])?;
    Ok(())
}

/// The pieces of `table` held, with their hashes.
fn held_pieces(db: &Db, table: &str) -> anyhow::Result<HashMap<u64, [u8; 32]>> {
    let prefix = format!("t:{table}:");
    let rows: Vec<(String, String)> = db.lock().query("SELECT what, value FROM wyvrn_moving_in WHERE what LIKE ?1", &[Cell::Text(format!("{prefix}%"))], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.into_iter().filter_map(|(what, value)| Some((what.strip_prefix(&prefix)?.parse().ok()?, unhex(&value)?))).collect())
}

/// A table's piece checked as it came: its rows hash as it says.
fn check_rows(answer: &Value, _: &Binaries) -> anyhow::Result<()> {
    let rows = answer["body"]["rows"].as_array().ok_or_else(|| anyhow::anyhow!("a piece without rows"))?;
    anyhow::ensure!(hex(&piece_hash(rows)) == answer["body"]["sha256"].as_str().unwrap_or_default(), "a piece came in changed (its hash doesn't match)");
    Ok(())
}

/// A file's piece checked as it came.
fn check_bytes(answer: &Value, binaries: &Binaries) -> anyhow::Result<()> {
    let bytes = binaries.attachment_bytes(piece_attachment(answer)?).ok_or_else(|| anyhow::anyhow!("a piece without its bytes"))?;
    anyhow::ensure!(answer["body"]["length"].as_u64() == Some(bytes.len() as u64), "a piece came in cut short");
    anyhow::ensure!(hex(&Sha256::digest(&bytes)) == answer["body"]["sha256"].as_str().unwrap_or_default(), "a piece came in changed (its hash doesn't match)");
    Ok(())
}

fn piece_attachment(answer: &Value) -> anyhow::Result<&Value> {
    answer["attachments"].as_array().and_then(|attachments| attachments.iter().find(|a| a["id"] == "piece")).ok_or_else(|| anyhow::anyhow!("a piece without its bytes"))
}

/// A piece's bytes: moved out of `binaries` (CBOR), or from its `data.base64`.
fn attachment_bytes(answer: &Value, binaries: &mut Binaries) -> anyhow::Result<Vec<u8>> {
    binaries.take_attachment_bytes(piece_attachment(answer)?).ok_or_else(|| anyhow::anyhow!("a piece without its bytes"))
}

/// A table's piece kept, and noted as held, in one transaction.
fn keep_rows(db: &Db, table: &str, number: u64, body: &Value) -> anyhow::Result<()> {
    let columns: Vec<String> = body["columns"].as_array().ok_or_else(|| anyhow::anyhow!("a piece without columns"))?.iter().map(|c| c.as_str().map(str::to_string).ok_or_else(|| anyhow::anyhow!("a column without a name"))).collect::<anyhow::Result<_>>()?;
    anyhow::ensure!(columns.iter().all(|column| column.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')), "a column named as no column is");
    let rows = body["rows"].as_array().ok_or_else(|| anyhow::anyhow!("a piece without rows"))?;
    let cells: Vec<Vec<Cell>> = rows.iter().map(row_cells).collect::<anyhow::Result<_>>()?;
    anyhow::ensure!(cells.iter().all(|row| row.len() == columns.len()), "a row of {table} doesn't have its columns");
    let hash = hex(&piece_hash(rows));
    let names = columns.iter().map(|column| format!("\"{column}\"")).collect::<Vec<_>>().join(", ");
    let places = (1..=columns.len()).map(|n| format!("?{n}")).collect::<Vec<_>>().join(", ");
    // Long forms are one DID's whichever store has them: added to what is there.
    let insert = if table == LONG_FORMS { format!("INSERT OR IGNORE INTO \"{table}\" ({names}) VALUES ({places})") } else { format!("INSERT INTO \"{table}\" ({names}) VALUES ({places})") };
    let what = format!("t:{table}:{number}");
    db.lock().as_they_are(|s| {
        s.transaction(|s| {
            if s.query_row("SELECT 1 FROM wyvrn_moving_in WHERE what = ?1", &[Cell::Text(what.clone())], |_| Ok(()))?.is_some() {
                return Ok(());
            }
            if !columns.is_empty() {
                for row in &cells {
                    s.execute(&insert, row)?;
                }
            }
            s.execute("INSERT INTO wyvrn_moving_in (what, value) VALUES (?1, ?2)", &[Cell::Text(what.clone()), Cell::Text(hash.clone())])?;
            Ok::<_, wyvrn_service::db::Error>(())
        })
    })?;
    Ok(())
}

/// The empty tables `names` kept as taken: each one piece of no rows.
fn keep_empty(db: &Db, names: &[&str]) -> anyhow::Result<()> {
    if names.is_empty() {
        return Ok(());
    }
    let hash = hex(&piece_hash(&[]));
    db.lock().as_they_are(|s| {
        s.transaction(|s| {
            for name in names {
                s.execute("INSERT OR IGNORE INTO wyvrn_moving_in (what, value) VALUES (?1, ?2)", &[Cell::Text(format!("t:{name}:0")), Cell::Text(hash.clone())])?;
            }
            Ok::<_, wyvrn_service::db::Error>(())
        })
    })?;
    Ok(())
}

/// Asking the old server, again and again while it fails for a while.
#[derive(Clone)]
struct Asking {
    agent: Arc<Agent>,
    to: String,
    patience: Duration,
    /// The old server's WebSocket, where it has one: tried first.
    socket: Arc<MoveSocket>,
}

/// Takes a community moved here back to the server it came from
/// (community-move/1.0's `return`): the old server is asked first, and only once
/// it says it takes the community back (`return-ready`) is it read-only here,
/// its public address's next entry written to name the old server (with this
/// server's keys, which may update it now: they may have changed since it moved),
/// and the old server told (`returned`), which opens it again there. Run beside
/// the server running (the old server reads its `did:web` document from it), and
/// restart it after: it goes read-only as it starts. Run again to carry on where
/// it stopped. `to` is the old server's DID where this server wasn't told it (a
/// move from before it kept it). The owner's "Move back" page does the same inside
/// the running server ([`move_back_running`]).
pub async fn move_back(config: &Config, stores: &Stores, to: Option<&str>) -> anyhow::Result<String> {
    let handed = hand_back(config, stores, to, |store, url, did| {
        // Read-only here from now on (where it goes back to kept, for running
        // again to carry on).
        if store.setting(crate::moving::MOVED_TO_SETTING)?.is_none() {
            store.set_setting(crate::moving::MOVED_TO_SETTING, &json!({ "url": url, "did": did }).to_string())?;
            store.set_setting(crate::community::MOVING_SETTING, "1")?;
        }
        Ok(())
    })
    .await?;
    // Every member told where it went (by the server running, or once it starts
    // again), now that it is open there: none follows it before.
    crate::store::Store::open(&stores.community)?.ask_to_tell_members()?;
    Ok(format!(
        "back at {} ({}), with its keys as they are now: read-only here from now on. Anything written here since it moved in stays here, and isn't carried back. Restart this server so it goes read-only and its members are told, and remove it once they have moved{}",
        handed.url,
        handed.did,
        handed.address_note()
    ))
}

/// [`move_back`] inside the running server (the owner's "Move back" page,
/// moving_back.rs): its hold on its public address let go first (`stop_holding`),
/// so it writes no entry of its own in between, and read-only at once, before the
/// address is handed over; its members told where it went only once the old
/// server has taken it back, so that none follows it there before it is open. No
/// restart needed.
pub async fn move_back_running(state: &Arc<crate::server::AppState>, config: &Config, stores: &Stores, stop_holding: impl FnOnce()) -> anyhow::Result<String> {
    let handed = hand_back(config, stores, None, |_, _, _| {
        stop_holding();
        crate::server::set_moving(state, true)
    })
    .await?;
    state.community.store.set_setting(crate::moving::MOVED_TO_SETTING, &json!({ "url": handed.url, "did": handed.did }).to_string())?;
    crate::server::tell_members_community(state)?;
    Ok(format!(
        "Back at {} ({}), with its keys as they are now. It is read-only here from now on, and every member has been told where it went. Anything written here since it moved in stays here, and isn't carried back.{}",
        handed.url,
        handed.did,
        handed.address_note()
    ))
}

/// What a move back did.
struct HandedBack {
    url: String,
    did: String,
    /// Whether the community's public address was handed back with it.
    address: bool,
}

impl HandedBack {
    /// What is said of the address handed back: its DID host may hold the entry
    /// back for a day (community-move/1.0, "Going back"; did-hosting/1.0's
    /// witnessing), which is kept so, not worked around.
    fn address_note(&self) -> &'static str {
        match self.address {
            true => ". Its public address now names the old server. A DID host that witnesses its names (as id.wyvrn.app does) may hold that change back for up to a day, as it holds back any change of where mail goes: until it is published, the address still names this server, which answers read-only and says where the Storm went, and the old server's own next change to the address waits behind it",
            false => "",
        }
    }
}

/// The move back itself: asked of the old server, `freeze` (with where it goes
/// back to) once it says yes and before anything else changes here, its address
/// handed over and `returned` sent.
async fn hand_back(config: &Config, stores: &Stores, to: Option<&str>, freeze: impl FnOnce(&crate::store::Store, &str, &str) -> anyhow::Result<()>) -> anyhow::Result<HandedBack> {
    let store = crate::store::Store::open(&stores.community)?;
    let moved: Option<Value> = store.setting(crate::moving::MOVED_TO_SETTING)?.and_then(|text| serde_json::from_str(&text).ok());
    let came_from = store.setting(crate::moving::MOVED_FROM_SETTING)?;
    let to = to.map(str::to_string).or(came_from).ok_or_else(|| anyhow::anyhow!("where it came from isn't kept here: name the old server's DID (`move-back <did>`)"))?;
    anyhow::ensure!(to.starts_with("did:"), "{to} isn't a DID");
    if let Some(moved) = &moved {
        anyhow::ensure!(moved["did"].as_str() == Some(to.as_str()), "this community has moved away from here, to {}", moved["did"]);
    }
    let identity = wyvrn_service::identity::load(&stores.community, &config.identity.path, "community")?.ok_or_else(|| anyhow::anyhow!("no community is kept here"))?;
    let (agent, published) = wyvrn_service::address::build_agent(identity, &config.server.public_url, config.server.did_method)?;
    let agent = Arc::new(agent);
    let ask = |kind: &'static str, body: Value| {
        let (agent, to) = (agent.clone(), to.clone());
        async move {
            let message = json!({ "type": format!("{PIURI}/{kind}"), "id": uuid::Uuid::new_v4().to_string(), "body": body });
            match agent.request(&to, &message).await {
                Ok(answer) => Ok(answer.message),
                Err(AgentError::Problem { code, comment, .. }) => Err(anyhow::anyhow!("the old server refused {kind}: {} ({code})", comment.unwrap_or_default())),
                Err(error) => Err(anyhow::anyhow!("asking the old server for {kind}: {error}")),
            }
        }
    };

    // Asked first: nothing changes here unless the old server takes it back.
    let ready = ask("return", json!({})).await?;
    let ready = &ready["body"];
    let url = ready["url"].as_str().filter(|url| url.starts_with("https://") || url.starts_with("http://")).ok_or_else(|| anyhow::anyhow!("the old server said nowhere to go back to"))?;
    let did = ready["did"].as_str().filter(|did| did.starts_with("did:")).unwrap_or(to.as_str());

    // Read-only here from now on.
    freeze(&store, url, did)?;

    // Its public address, handed to the old server: written from here, by the
    // keys that may update it now; and the community's keys as they are now.
    let identity_now: Value = serde_json::from_str(&agent.identity().to_json()?)?;
    let mut returned = json!({ "identity": identity_now });
    let mut handed = None;
    let address = wyvrn_service::hosted_address::Address::from_env("COMMUNITY")?;
    let kept = wyvrn_service::hosted_address::Kept::open(&stores.community, "community")?;
    if let (Some(address), Some(published)) = (address, published) {
        if kept.load(&address)?.is_some() {
            let mut document = ready.get("document").filter(|document| document.is_object()).ok_or_else(|| anyhow::anyhow!("the old server sent no document to point {} at", address.did_web))?.clone();
            // With the community's keys as they are now, which it takes back with it.
            document["verificationMethod"] = agent.identity().did_document(did, url)["verificationMethod"].clone();
            let update_key = wyvrn_service::hosted_address::update_key(&published)?;
            let asking = agent.clone();
            let ask_host: wyvrn_service::hosted_address::Ask = Box::new(move |host, message| {
                let agent = asking.clone();
                Box::pin(async move { Ok(agent.request(&host, &message).await.map_err(|error| anyhow::anyhow!("{error}"))?.message) })
            });
            let holding = wyvrn_service::hosted_address::Holding::new(address.clone(), kept, published, ask_host)?;
            // What this server wrote to the address and its host still holds back
            // (moved in within the day) is withdrawn: the old server can only
            // publish after what is published.
            holding.withdraw_held_back().await?;
            let log = holding.hand_over(&document, did, &update_key).await?;
            returned["address_did"] = json!(log.did);
            returned["address_log"] = json!(log.log);
            handed = Some((address, log));
        }
    }

    ask("returned", returned).await?;
    // Its address's log as the old server published it, so nothing here writes
    // after it (this server's keys no longer may).
    let address = handed.is_some();
    if let Some((address, log)) = handed {
        wyvrn_service::hosted_address::Kept::open(&stores.community, "community")?.save(&address, &log)?;
    }
    store.delete_setting(crate::moving::MOVED_FROM_SETTING)?;
    tracing::warn!(to = %did, "the community went back to the server it came from: read-only here");
    Ok(HandedBack { url: url.to_string(), did: did.to_string(), address })
}

impl Asking {
    async fn ask(&self, kind: &str, body: Value) -> anyhow::Result<Value> {
        Ok(self.ask_checked(kind, body, |_, _| Ok(())).await?.0)
    }

    /// `kind` asked with `body`, and the answer once `check` takes it. A refusal
    /// is the end of it, but being told to wait; anything else (a dropped
    /// connection, a timeout, a piece that came in changed) is tried again, waiting
    /// longer each time, for up to `patience`.
    /// The answer comes with the bytes of its attachments beside it, where the
    /// old server sent them so (raw on the CBOR profile, no base64 anywhere).
    async fn ask_checked(&self, kind: &str, body: Value, check: impl Fn(&Value, &Binaries) -> anyhow::Result<()>) -> anyhow::Result<(Value, Binaries)> {
        let started = Instant::now();
        let mut wait = Duration::from_millis(500);
        loop {
            let message = json!({ "type": format!("{PIURI}/{kind}"), "id": uuid::Uuid::new_v4().to_string(), "body": body });
            let answered = match self.socket.request(&message).await {
                Some(answered) => answered,
                None => self.agent.request_keeping_binaries(&self.to, &message).await,
            };
            let failed = match answered {
                Ok((answer, binaries)) => match check(&answer.message, &binaries) {
                    Ok(()) => return Ok((answer.message, binaries)),
                    Err(error) => error,
                },
                Err(AgentError::Problem { code, comment, .. }) if code != "e.p.req.busy" && code != "e.p.req.not-ready" => {
                    anyhow::bail!("the old server refused {kind}: {} ({code})", comment.unwrap_or_default())
                }
                Err(error) => anyhow::anyhow!("{error}"),
            };
            if started.elapsed() >= self.patience {
                return Err(failed.context(format!("asking the old server for {kind}, tried for {}s: run again to carry on", self.patience.as_secs())));
            }
            tracing::info!(kind, error = %format!("{failed:#}"), wait_ms = wait.as_millis() as u64, "asking the old server again");
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(Duration::from_secs(30));
        }
    }
}

/// What the old server is asked on its WebSocket, and where its answer goes.
type Asked = (Value, String, Answering);
/// Where an answer on the socket goes: to whoever asked.
type Answering = oneshot::Sender<Result<(Received, Binaries), AgentError>>;

/// How long an answer on the old server's WebSocket is waited for before it is
/// asked again: past the minute a server slows a busy address by (its messages a
/// minute), with room to spare.
const SOCKET_ANSWER_WITHIN: Duration = Duration::from_secs(150);

/// The old server's WebSocket (DIDComm's WebSocket transport, the `ws://` or
/// `wss://` endpoint its DID document lists), the move's messages asked on it, as
/// many at once as the window: one connection, so neither a proxy's count of
/// requests a minute nor a host's of posts sees each piece, and a server over its
/// count of messages a minute slows the socket down rather than refusing. Answers
/// come back on it, a piece's bytes raw beside it, matched to their questions by
/// thread. Opened as first needed and again after it drops; given up for HTTPS
/// for the rest of the move where there is no such endpoint, it can't be opened,
/// or the server closes it on its limit (one from before it slowed sockets).
struct MoveSocket {
    agent: Arc<Agent>,
    to: String,
    /// Where the socket is, when not where `to`'s DID document says (tests).
    at: Option<String>,
    open: tokio::sync::Mutex<Option<mpsc::Sender<Asked>>>,
    given_up: Arc<AtomicBool>,
}

impl MoveSocket {
    fn new(agent: Arc<Agent>, to: String, at: Option<String>) -> Self {
        Self { agent, to, at, open: tokio::sync::Mutex::new(None), given_up: Arc::new(AtomicBool::new(false)) }
    }

    /// `message` asked on the socket, and its answer; `None` once the socket is
    /// given up, for the caller to ask over HTTPS.
    async fn request(&self, message: &Value) -> Option<Result<(Received, Binaries), AgentError>> {
        if self.given_up.load(Ordering::Relaxed) {
            return None;
        }
        let sending = {
            let mut open = self.open.lock().await;
            match open.as_ref().filter(|sending| !sending.is_closed()) {
                Some(sending) => sending.clone(),
                None => match self.connect().await {
                    Ok(sending) => {
                        *open = Some(sending.clone());
                        sending
                    }
                    Err(error) => {
                        tracing::info!(error = %format!("{error:#}"), "asking the old server over HTTPS: its WebSocket can't be used");
                        self.given_up.store(true, Ordering::Relaxed);
                        return None;
                    }
                },
            }
        };
        let mut message = message.clone();
        message["return_route"] = json!("all");
        let id = message["id"].as_str().unwrap_or_default().to_string();
        let (answer_tx, answer_rx) = oneshot::channel();
        if sending.send((message, id, answer_tx)).await.is_err() {
            return Some(Err(AgentError::WebSocket("the old server's WebSocket closed".into())));
        }
        Some(match tokio::time::timeout(SOCKET_ANSWER_WITHIN, answer_rx).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => Err(AgentError::WebSocket("the old server's WebSocket closed".into())),
            Err(_) => Err(AgentError::WebSocket(format!("no answer on the old server's WebSocket in {}s", SOCKET_ANSWER_WITHIN.as_secs()))),
        })
    }

    /// The first `ws://` or `wss://` DIDComm endpoint the old server's DID
    /// document lists.
    async fn listed_socket(&self) -> anyhow::Result<String> {
        let document = didcomm_quickstart::default_resolver().resolve(&self.to).await.map_err(|error| anyhow::anyhow!("resolving {}: {error}", self.to))?;
        Ok(document["service"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|service| service["type"] == "DIDCommMessaging")
            .filter_map(|service| service["serviceEndpoint"]["uri"].as_str().or_else(|| service["serviceEndpoint"].as_str()))
            .find(|uri| uri.starts_with("wss://") || uri.starts_with("ws://"))
            .ok_or_else(|| anyhow::anyhow!("its DID document lists no WebSocket endpoint"))?
            .to_string())
    }

    /// The socket opened, and a task keeping it: what is asked goes out, what comes
    /// back goes to whoever asked it.
    async fn connect(&self) -> anyhow::Result<mpsc::Sender<Asked>> {
        let uri = match &self.at {
            Some(at) => at.clone(),
            None => self.listed_socket().await?,
        };
        // HTTP/1.1: a WebSocket is its upgrade (over TLS, ALPN would pick HTTP/2).
        let http = reqwest::Client::builder().http1_only().connect_timeout(Duration::from_secs(30)).build()?;
        // A piece comes in one frame: room for the biggest, sealed, with its answer.
        let room = Some(MOST_PIECE_BYTES * 2);
        let config = tungstenite::protocol::WebSocketConfig::default().max_frame_size(room).max_message_size(room);
        let mut socket = reqwest_websocket::Upgrade::upgrade(http.get(&uri)).web_socket_config(config).send().await?.into_websocket().await?;
        let (sending, mut asked) = mpsc::channel::<Asked>(MOST_WINDOW as usize * 2);
        let (agent, to) = (self.agent.clone(), self.to.clone());
        let giving_up = self.given_up.clone();
        tokio::spawn(async move {
            let mut waiting: HashMap<String, Answering> = HashMap::new();
            loop {
                tokio::select! {
                    next = asked.recv() => {
                        let Some((message, id, answer)) = next else { break };
                        let packed = match agent.messaging().pack(&message, &to, Some(&agent.did_for(&to))).await {
                            Ok(packed) => packed.message,
                            Err(error) => {
                                let _ = answer.send(Err(AgentError::from(error)));
                                continue;
                            }
                        };
                        let frame = match String::from_utf8(packed) {
                            Ok(text) => reqwest_websocket::Message::Text(text),
                            Err(bytes) => reqwest_websocket::Message::Binary(bytes.into_bytes().into()),
                        };
                        waiting.retain(|_, answer| !answer.is_closed());
                        waiting.insert(id, answer);
                        if socket.send(frame).await.is_err() {
                            break;
                        }
                    }
                    frame = socket.next() => {
                        let bytes: Vec<u8> = match frame {
                            Some(Ok(reqwest_websocket::Message::Text(text))) => text.into_bytes(),
                            Some(Ok(reqwest_websocket::Message::Binary(bytes))) => bytes.to_vec(),
                            Some(Ok(reqwest_websocket::Message::Close { code, .. })) => {
                                // 1013, "try again later": a server that closes on its
                                // limit, rather than slowing the socket.
                                if u16::from(code) == 1013 {
                                    tracing::info!("asking the old server over HTTPS: it closed its WebSocket on its limit");
                                    giving_up.store(true, Ordering::Relaxed);
                                }
                                break;
                            }
                            Some(Ok(_)) => continue,
                            Some(Err(_)) | None => break,
                        };
                        let Ok((received, binaries)) = agent.receive_keeping_binaries(&bytes).await else { continue };
                        // Only the old server's answers, on the thread of a question.
                        if received.sender.as_deref() != Some(to.as_str()) {
                            continue;
                        }
                        // (A problem report may name the question's thread as its parent.)
                        let thread = received.message["thid"].as_str().or_else(|| received.message["pthid"].as_str()).map(str::to_string);
                        let Some(answer) = thread.and_then(|thread| waiting.remove(&thread)) else { continue };
                        let _ = answer.send(if received.is_problem_report() { Err(received.into_problem()) } else { Ok((received, binaries)) });
                    }
                }
            }
            // Whoever is still waiting asks again (the caller's retries).
            waiting.clear();
        });
        Ok(sending)
    }
}

/// A move in given up: everything it filled emptied, its files removed, so a
/// new one starts on an empty server. The old server isn't told (its operator
/// calls it off there). Blocks.
pub fn abandon(config: &Config, to: &Stores) -> anyhow::Result<bool> {
    let own = Db::open(&to.community, &PROGRESS, "community")?;
    let Some(session) = read_session(&own)? else { return Ok(false) };
    anyhow::ensure!(session.state != "keys-kept", "the community's keys are kept here already: the move is done, but for telling the old server (start the server to finish it)");
    if let Some(manifest) = &session.manifest {
        for (name, service, location) in targets(to) {
            let tables: Vec<String> = manifest.tables.iter().filter(|table| table.store == name).map(|table| table.name.clone()).collect();
            if !tables.is_empty() {
                wyvrn_service::db::empty_tables(location, service, &tables)?;
            }
        }
        if let Some(files) = &config.files {
            for file in &manifest.files {
                let place = files.dir.join(&file.path);
                if progress(&own, &format!("f:{}", file.path))?.is_some() {
                    let _ = std::fs::remove_file(&place);
                }
                let _ = std::fs::remove_file(format!("{}{PART}", place.display()));
            }
        }
    }
    for (_, service, location) in targets(to) {
        Db::open(location, &NOTHING, service)?.lock().execute("DROP TABLE IF EXISTS \"wyvrn_moving_in\"", &[])?;
    }
    tracing::warn!(community = %session.community, "a move here given up: what it brought is gone");
    Ok(true)
}

/// Files brought in sent on to the bucket, where this server keeps its files in
/// one (as `import` does).
pub async fn files_to_bucket(config: &Config) -> anyhow::Result<()> {
    if let Some(files) = crate::serve::open_files(config)? {
        if files.host.store.bucket().is_some() {
            tracing::info!("moving the files brought in to the bucket");
            wyvrn_files::commands::move_to_bucket(&files.host.store).await?;
        }
    }
    Ok(())
}
