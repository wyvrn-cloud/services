//! A community moved to another server, server to server, over DIDComm
//! (community-move/1.0): the old server's side, and what both sides share (the
//! code, the manifest, the hashes). The new server's side is [`crate::moving_in`].
//!
//! The owner (or the operator) asks for a **migration code** ([`make_code`]): it
//! names the community and holds a one-time secret, of which only the hash is
//! kept here. A server started with it writes `request`, and once the secret is
//! proved the code is spent, the transfer is bound to that server's DID, and the
//! community goes read-only. A snapshot is made of everything it keeps, as an
//! export's `data/` is (SQLite files, and its files brought down from a bucket),
//! with its sealed secrets unsealed; the manifest describes it. The new server
//! pulls it a piece at a time; once it says it has verified all of it, it is
//! given the keys, and when it says it is done the community here is handed off:
//! read-only for good, its `community` naming where it went.
//!
//! What differs between a single server and a community host (where the snapshot
//! is made, what read-only means to the host, what is kept afterwards) is a
//! [`Departure`].

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine;
use didcomm_agent::{Binaries, Identity, Received};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use wyvrn_service::db::{Db, Location, Schema, Value as Cell};
use wyvrn_service::now;

use crate::server::AppState;
use crate::store::Store;

pub const PIURI: &str = "https://wyvrn.app/community-move/1.0";
/// The code given out and not yet used: `Issued`, as JSON.
pub const CODE_SETTING: &str = "move-code";
/// The transfer going on, or done: `Outgoing`, as JSON.
pub const OUT_SETTING: &str = "move-out";
/// Where the community went, once it has (`{ url, did? }`): community/1.0's
/// `moved_to`.
pub const MOVED_TO_SETTING: &str = "moved-to";
/// Where a community moved here came from: the DID it was moved from, which it
/// goes back to with `move-back` (community-move/1.0's `return`).
pub const MOVED_FROM_SETTING: &str = "moved-from";
/// What a code starts with.
const CODE_PREFIX: &str = "wcm1.";
/// How many bytes of a file go in one piece, and about how many of a table's.
pub const PIECE_BYTES: usize = 4 * 1024 * 1024;
/// The most a piece may be, whatever a sender says (the spec's 16 MiB).
pub const MOST_PIECE_BYTES: usize = 16 * 1024 * 1024;
/// How many requests this server lets a receiver have outstanding at once: each
/// is answered on a task of its own, so the link stays full while one is read
/// and sealed.
pub const SEND_WINDOW: u32 = 8;
/// The most requests a receiver has outstanding at once, whatever a manifest says.
pub const MOST_WINDOW: u32 = 64;
/// The most rows in one piece, however small.
const MOST_ROWS: usize = 10_000;
/// Wrong secrets for one code before it is spent.
const WRONG_SECRETS: u32 = 5;
/// How long a code is good for unless said otherwise.
pub const CODE_FOR: i64 = 60 * 60;
/// The longest a code may be made good for.
pub const CODE_AT_MOST: i64 = 24 * 60 * 60;
/// The stores a community keeps, as the manifest names them, with the name each
/// is marked with in a database of its own.
pub const STORES: [(&str, &str); 3] = [("community", "community"), ("stickers", "stickers"), ("files", "files")];
/// The table of long `did:peer:4` forms every store has: sent like the others.
pub const LONG_FORMS: &str = "wyvrn_long_forms";

// --- The code --------------------------------------------------------------

/// A migration code, as given to the owner.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Code {
    pub v: u32,
    pub community: String,
    pub url: String,
    pub id: String,
    pub secret: String,
    pub exp: i64,
}

impl Code {
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let text = text.trim();
        let payload = text.strip_prefix(CODE_PREFIX).ok_or_else(|| anyhow::anyhow!("that isn't a migration code (one starts {CODE_PREFIX})"))?;
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).map_err(|_| anyhow::anyhow!("the migration code is cut short or changed"))?;
        let code: Self = serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("the migration code is cut short or changed"))?;
        anyhow::ensure!(code.v == 1, "a migration code of another version ({})", code.v);
        anyhow::ensure!(code.community.starts_with("did:"), "the migration code names no community");
        Ok(code)
    }

    pub fn text(&self) -> String {
        format!("{CODE_PREFIX}{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(serde_json::to_vec(self).unwrap_or_default()))
    }
}

/// A code given out, as it is kept: its secret's hash, never the secret.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Issued {
    id: String,
    sha256: String,
    expires: i64,
    made: i64,
    #[serde(default)]
    wrong: u32,
}

fn random(bytes: usize) -> String {
    use aes_gcm::aead::rand_core::RngCore;
    let mut buffer = vec![0u8; bytes];
    aes_gcm::aead::OsRng.fill_bytes(&mut buffer);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buffer)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// Whether `a` and `b` are the same, taking as long whichever byte differs.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |differ, (x, y)| differ | (x ^ y)) == 0
}

/// A new migration code for the community in `store`, known as `community` and
/// reached at `url`, good for `valid_for` seconds (at most a day). It replaces one
/// not yet used. Refused while a transfer is going, or once the community moved.
pub fn make_code(store: &Store, community: &str, url: &str, valid_for: i64, now: i64) -> anyhow::Result<Code> {
    anyhow::ensure!(valid_for > 0 && valid_for <= CODE_AT_MOST, "a migration code is good for a day at most");
    if store.setting(MOVED_TO_SETTING)?.is_some() {
        anyhow::bail!("this community has moved already: there is nothing here to move");
    }
    if let Some(out) = outgoing(store)? {
        anyhow::bail!("a move is going on (transfer {}, {}): call it off first", out.transfer, out.state);
    }
    let code = Code { v: 1, community: community.to_string(), url: url.to_string(), id: random(16), secret: random(32), exp: now + valid_for };
    let issued = Issued { id: code.id.clone(), sha256: sha256_hex(code.secret.as_bytes()), expires: code.exp, made: now, wrong: 0 };
    store.set_setting(CODE_SETTING, &serde_json::to_string(&issued)?)?;
    tracing::info!(code = %code.id, expires = code.exp, "a migration code made");
    Ok(code)
}

/// Forgets the code given out, if one is.
pub fn forget_code(store: &Store) -> anyhow::Result<bool> {
    let had = store.setting(CODE_SETTING)?.is_some();
    store.delete_setting(CODE_SETTING)?;
    Ok(had)
}

// --- The transfer, as the sender keeps it ------------------------------------

/// A transfer going on (or done), kept with the community.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Outgoing {
    pub transfer: String,
    /// The DID it is bound to: the one that spent the code.
    pub receiver: String,
    pub code: String,
    /// `preparing`, `sending`, `keys-sent`, `handed-off`.
    pub state: String,
    pub started: i64,
    /// Where its snapshot is.
    pub snapshot: PathBuf,
    /// What the receiver said of where it will be (`request`'s `to`).
    #[serde(default)]
    pub to: Value,
    #[serde(default)]
    pub read_only_until: Option<i64>,
}

/// The transfer kept in `store`, unless none is going on (one handed off isn't).
pub fn outgoing(store: &Store) -> anyhow::Result<Option<Outgoing>> {
    Ok(transfer_kept(store)?.filter(|out| out.state != "handed-off"))
}

fn transfer_kept(store: &Store) -> anyhow::Result<Option<Outgoing>> {
    Ok(store.setting(OUT_SETTING)?.and_then(|text| serde_json::from_str(&text).ok()))
}

fn keep_transfer(store: &Store, out: &Outgoing) -> anyhow::Result<()> {
    store.set_setting(OUT_SETTING, &serde_json::to_string(out)?)?;
    Ok(())
}

/// What a single server and a community host each do for a move.
pub trait Departure: Send + Sync {
    /// The folder snapshots are made in (one inside it per transfer).
    fn snapshots(&self) -> PathBuf;
    /// Everything the community keeps, into `into` as an export's `data/` is:
    /// `community.sqlite`, `stickers.sqlite`, `files/` (with `files.sqlite`), its
    /// files brought down from any bucket. Blocks.
    fn snapshot(&self, state: &Arc<AppState>, into: &Path) -> anyhow::Result<()>;
    /// Read-only from now on, every member told.
    fn freeze(&self, state: &Arc<AppState>) -> anyhow::Result<()>;
    /// Open again, as it was.
    fn thaw(&self, state: &Arc<AppState>) -> anyhow::Result<()>;
    /// Handed off to `moved_to`: read-only for good, no longer writing its address.
    /// Until when the copy here is kept, where it is removed by itself.
    fn handed_off(&self, state: &Arc<AppState>, moved_to: &Value) -> anyhow::Result<Option<i64>>;
    /// Its public address, if it holds one, and where its log is kept.
    fn address(&self) -> anyhow::Result<Option<(wyvrn_service::hosted_address::Address, Location)>>;
    /// Open again here, at the word of the server it moved to (`returned`), its
    /// address taken back already; with `keys`, the community's keys as they are
    /// now, where they changed while it was away, to be kept in place of these.
    /// Whether it is open at once (else once its server starts again, with them).
    /// The caller forgets the move and tells every member.
    fn returned(&self, state: &Arc<AppState>, keys: Option<&Identity>) -> anyhow::Result<bool>;
    /// How big a piece is (`PIECE_BYTES`, but in tests).
    fn piece_bytes(&self) -> usize {
        PIECE_BYTES
    }
    /// How many requests a receiver may have outstanding (`SEND_WINDOW`, but in tests).
    fn window(&self) -> u32 {
        SEND_WINDOW
    }
}

/// What is kept in memory of a move going on: its manifest and its snapshot's
/// stores, opened once.
#[derive(Default)]
pub struct Sending {
    preparing: AtomicBool,
    /// Told when a snapshot is made (or failed): a `get-manifest` waiting for it.
    prepared: tokio::sync::Notify,
    open: Mutex<Option<Open>>,
}

struct Open {
    transfer: String,
    manifest: Arc<Manifest>,
    stores: HashMap<String, Arc<Db>>,
}

impl Sending {
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Open>> {
        self.open.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn forget(&self) {
        *self.lock() = None;
    }

    /// The manifest and stores of `out`, opened from its snapshot if need be.
    fn opened(&self, out: &Outgoing) -> anyhow::Result<(Arc<Manifest>, HashMap<String, Arc<Db>>)> {
        let mut open = self.lock();
        if let Some(open) = open.as_ref().filter(|open| open.transfer == out.transfer) {
            return Ok((open.manifest.clone(), open.stores.clone()));
        }
        let manifest: Manifest = serde_json::from_slice(&std::fs::read(out.snapshot.join("manifest.json"))?)?;
        let mut stores = HashMap::new();
        for (name, service) in STORES {
            if let Some(location) = snapshot_store(&out.snapshot, name) {
                stores.insert(name.to_string(), Arc::new(Db::open(&location, &NOTHING, service)?));
            }
        }
        let manifest = Arc::new(manifest);
        *open = Some(Open { transfer: out.transfer.clone(), manifest: manifest.clone(), stores: stores.clone() });
        Ok((manifest, stores))
    }
}

const NOTHING: Schema = Schema { sqlite: "", mysql: "" };

/// Where a store is in a snapshot, if it has it.
pub fn snapshot_store(dir: &Path, store: &str) -> Option<Location> {
    let path = match store {
        "community" => dir.join("community.sqlite"),
        "stickers" => dir.join("stickers.sqlite"),
        "files" => dir.join("files").join("files.sqlite"),
        _ => return None,
    };
    path.exists().then_some(Location::Sqlite(path))
}

// --- The manifest and hashes -----------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TableEntry {
    pub store: String,
    pub name: String,
    pub rows: u64,
    pub rows_per_piece: u64,
    pub pieces: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FileEntry {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Manifest {
    pub community: String,
    pub piece_bytes: u64,
    #[serde(default = "default_window")]
    pub window: u32,
    pub tables: Vec<TableEntry>,
    pub files: Vec<FileEntry>,
    pub digest: String,
}

fn default_window() -> u32 {
    4
}

impl Manifest {
    /// The digest of what it lists (community-move/1.0's "Hashes").
    pub fn computed_digest(&self) -> String {
        let mut text = String::new();
        for table in &self.tables {
            text.push_str(&format!("table {} {} {} {}\n", table.store, table.name, table.rows, table.sha256));
        }
        for file in &self.files {
            text.push_str(&format!("file {} {} {}\n", file.path, file.size, file.sha256));
        }
        sha256_hex(text.as_bytes())
    }

    pub fn table(&self, store: &str, name: &str) -> Option<&TableEntry> {
        self.tables.iter().find(|table| table.store == store && table.name == name)
    }

    pub fn file(&self, path: &str) -> Option<&FileEntry> {
        self.files.iter().find(|file| file.path == path)
    }
}

/// A row as it travels: an array, one value per column.
pub fn row_json(row: &[Cell]) -> Value {
    Value::Array(
        row.iter()
            .map(|cell| match cell {
                Cell::Null => Value::Null,
                Cell::Int(n) => json!(n),
                Cell::Text(text) => Value::String(text.clone()),
                Cell::Blob(bytes) => json!({ "bytes": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes) }),
            })
            .collect(),
    )
}

/// A row read back from how it travels.
pub fn row_cells(row: &Value) -> anyhow::Result<Vec<Cell>> {
    row.as_array()
        .ok_or_else(|| anyhow::anyhow!("a row isn't an array"))?
        .iter()
        .map(|value| match value {
            Value::Null => Ok(Cell::Null),
            Value::Number(n) => n.as_i64().map(Cell::Int).ok_or_else(|| anyhow::anyhow!("a number in a row isn't a 64-bit integer")),
            Value::String(text) => Ok(Cell::Text(text.clone())),
            Value::Object(object) if object.len() == 1 => {
                let bytes = object.get("bytes").and_then(Value::as_str).ok_or_else(|| anyhow::anyhow!("a value in a row isn't one"))?;
                Ok(Cell::Blob(base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(bytes)?))
            }
            _ => anyhow::bail!("a value in a row isn't one"),
        })
        .collect()
}

/// The hash of a table's piece: of each row's JSON text and a line feed.
pub fn piece_hash(rows: &[Value]) -> [u8; 32] {
    let mut hash = Sha256::new();
    for row in rows {
        hash.update(serde_json::to_string(row).unwrap_or_default().as_bytes());
        hash.update(b"\n");
    }
    hash.finalize().into()
}

/// A table's hash: of its pieces' hashes, in order.
pub fn table_hash(pieces: &[[u8; 32]]) -> String {
    let mut hash = Sha256::new();
    for piece in pieces {
        hash.update(piece);
    }
    hex(&hash.finalize())
}

/// Whether `path` is one a file may be at: relative, and going nowhere above.
pub fn plain_path(path: &str) -> bool {
    !path.is_empty() && !path.starts_with('/') && !path.contains('\\') && path.split('/').all(|part| !part.is_empty() && part != "." && part != "..")
}

/// The manifest of the snapshot at `dir`, of the community `community`. Blocks.
pub fn describe(dir: &Path, community: &str, piece_bytes: usize, window: u32) -> anyhow::Result<Manifest> {
    let mut tables = Vec::new();
    for (store, service) in STORES {
        let Some(location) = snapshot_store(dir, store) else { continue };
        let db = Db::open(&location, &NOTHING, service)?;
        let mut session = db.lock();
        let mut names = session.tables()?;
        names.push(LONG_FORMS.to_string());
        for name in names {
            let rows: i64 = session.query_value(&format!("SELECT COUNT(*) FROM \"{name}\""), &[])?;
            let rows = rows.max(0) as usize;
            // How big its biggest row is, as it travels: how many go in a piece.
            let mut biggest = 1usize;
            let mut offset = 0;
            while offset < rows {
                let (_, page) = session.dump_page(&name, offset, 500)?;
                if page.is_empty() {
                    break;
                }
                for row in &page {
                    biggest = biggest.max(serde_json::to_string(&row_json(row))?.len() + 1);
                }
                offset += page.len();
            }
            anyhow::ensure!(biggest <= MOST_PIECE_BYTES, "a row of {store}'s {name} is {biggest} bytes, more than a piece can carry");
            let rows_per_piece = (piece_bytes / biggest).clamp(1, MOST_ROWS);
            let pieces = rows.div_ceil(rows_per_piece).max(1);
            let mut hashes = Vec::with_capacity(pieces);
            for piece in 0..pieces {
                let (_, page) = session.dump_page(&name, piece * rows_per_piece, rows_per_piece)?;
                let page: Vec<Value> = page.iter().map(|row| row_json(row)).collect();
                hashes.push(piece_hash(&page));
            }
            tables.push(TableEntry { store: store.to_string(), name, rows: rows as u64, rows_per_piece: rows_per_piece as u64, pieces: pieces as u64, sha256: table_hash(&hashes) });
        }
    }
    let mut files = Vec::new();
    let files_dir = dir.join("files");
    if files_dir.is_dir() {
        walk(&files_dir, &files_dir, &mut files)?;
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let mut manifest = Manifest { community: community.to_string(), piece_bytes: piece_bytes as u64, window, tables, files, digest: String::new() };
    manifest.digest = manifest.computed_digest();
    Ok(manifest)
}

/// Every file under `dir` but the files' records' own database.
fn walk(root: &Path, dir: &Path, files: &mut Vec<FileEntry>) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if entry.file_type()?.is_dir() {
            walk(root, &path, files)?;
        } else if !(dir == root && (name == "files.sqlite" || name.starts_with("files.sqlite-"))) {
            let relative = path.strip_prefix(root)?.components().map(|part| part.as_os_str().to_string_lossy().to_string()).collect::<Vec<_>>().join("/");
            anyhow::ensure!(plain_path(&relative), "a file at {} can't be sent", path.display());
            let mut hash = Sha256::new();
            let mut file = std::fs::File::open(&path)?;
            let size = std::io::copy(&mut file, &mut hash)?;
            files.push(FileEntry { path: relative, size, sha256: hex(&hash.finalize()) });
        }
    }
    Ok(())
}

/// A folder, made if need be, readable by the service's user alone: a snapshot
/// holds every secret the community keeps, unsealed.
pub fn owner_only_dir(dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Makes `out`'s snapshot and manifest. Blocks.
fn prepare(state: &Arc<AppState>, departure: &dyn Departure, out: &Outgoing) -> anyhow::Result<()> {
    if out.snapshot.exists() {
        std::fs::remove_dir_all(&out.snapshot)?;
    }
    owner_only_dir(&out.snapshot)?;
    departure.snapshot(state, &out.snapshot)?;
    // The keys don't wait on disk: they go on their own, last.
    let _ = std::fs::remove_file(out.snapshot.join("identity.json"));
    // Served where it goes, not moving, no move of its own; its secrets unsealed,
    // as the keys go, since the seal key here isn't there (WYV-124).
    let copy = Store::open(&Location::Sqlite(out.snapshot.join("community.sqlite")))?;
    copy.set_setting(crate::community::MOVING_SETTING, "0")?;
    for setting in [CODE_SETTING, OUT_SETTING, MOVED_TO_SETTING] {
        copy.delete_setting(setting)?;
    }
    crate::sealing::unseal_all(&copy, &state.community.sealing())?;
    drop(copy);
    let manifest = describe(&out.snapshot, &state.agent.did(), departure.piece_bytes().clamp(1024, MOST_PIECE_BYTES), departure.window().clamp(1, MOST_WINDOW))?;
    std::fs::write(out.snapshot.join("manifest.json"), serde_json::to_vec(&manifest)?)?;
    let rows: u64 = manifest.tables.iter().map(|table| table.rows).sum();
    let bytes: u64 = manifest.files.iter().map(|file| file.size).sum();
    tracing::info!(transfer = %out.transfer, tables = manifest.tables.len(), rows, files = manifest.files.len(), bytes, "a move's snapshot is ready");
    Ok(())
}

/// Starts making `out`'s snapshot, unless that is going on already.
fn start_preparing(state: &Arc<AppState>, out: Outgoing) {
    if state.moving_out.preparing.swap(true, Ordering::SeqCst) {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        let working = state.clone();
        let made = tokio::task::spawn_blocking(move || {
            let departure = working.departure.clone().ok_or_else(|| anyhow::anyhow!("this server can't move a community out"))?;
            prepare(&working, departure.as_ref(), &out)?;
            // Sending, unless it was called off meanwhile.
            let store = &working.community.store;
            match transfer_kept(store)? {
                Some(mut kept) if kept.transfer == out.transfer && kept.state == "preparing" => {
                    kept.state = "sending".into();
                    keep_transfer(store, &kept)
                }
                _ => {
                    let _ = std::fs::remove_dir_all(&out.snapshot);
                    Ok(())
                }
            }
        })
        .await;
        match made {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::error!(error = %format!("{error:#}"), "a move's snapshot couldn't be made: tried again when the receiver asks"),
            Err(error) => tracing::error!(%error, "making a move's snapshot stopped"),
        }
        state.moving_out.preparing.store(false, Ordering::SeqCst);
        state.moving_out.prepared.notify_waiters();
    });
}

/// Calls a move off: open again as it was, the snapshot removed. Whether one was
/// going on.
pub fn cancel(state: &Arc<AppState>) -> anyhow::Result<bool> {
    let store = &state.community.store;
    forget_code(store)?;
    let Some(out) = outgoing(store)? else { return Ok(false) };
    store.delete_setting(OUT_SETTING)?;
    state.moving_out.forget();
    if out.snapshot.exists() {
        std::fs::remove_dir_all(&out.snapshot)?;
    }
    if let Some(departure) = &state.departure {
        departure.thaw(state)?;
    }
    tracing::warn!(transfer = %out.transfer, state = %out.state, "a move was called off: open again here");
    Ok(true)
}

/// What a move stands at, in lines for the command line.
pub fn status(store: &Store, now: i64) -> anyhow::Result<Vec<String>> {
    let mut lines = Vec::new();
    if let Some(issued) = store.setting(CODE_SETTING)?.and_then(|text| serde_json::from_str::<Issued>(&text).ok()) {
        lines.push(if issued.expires > now { format!("a migration code is out, unused, good for {} more minutes", (issued.expires - now) / 60) } else { "a migration code ran out unused".to_string() });
    }
    if let Some(out) = transfer_kept(store)? {
        lines.push(format!("transfer {}: {} (to {}, from {}), started {}", out.transfer, out.state, out.to, out.receiver, out.started));
        if let Some(until) = out.read_only_until {
            lines.push(format!("read-only here until {until}, then removed"));
        }
    }
    if let Some(moved) = store.setting(MOVED_TO_SETTING)? {
        lines.push(format!("moved to {moved}: read-only here (`remove-moved` removes it)"));
    }
    if lines.is_empty() {
        lines.push("no move: no code out, nothing going on".into());
    }
    Ok(lines)
}

/// Calls the move off from the command line, the server running or not: the
/// code forgotten, the snapshot removed, open again. The running server tells
/// its members within a minute.
pub fn cancel_offline(config: &crate::config::Config, stores: &crate::serve::Stores) -> anyhow::Result<String> {
    let store = Store::open(&stores.community)?;
    let code = forget_code(&store)?;
    let Some(out) = outgoing(&store)? else {
        return Ok(if code { "the code is forgotten; no move was going on".into() } else { "no move was going on".into() });
    };
    store.delete_setting(OUT_SETTING)?;
    if out.snapshot.exists() {
        std::fs::remove_dir_all(&out.snapshot)?;
    }
    let _ = config;
    store.set_setting(crate::community::MOVING_SETTING, "0")?;
    store.ask_to_tell_members()?;
    Ok(format!("called off (transfer {}, {}): open again{}", out.transfer, out.state, if out.state == "keys-sent" { ". Its keys were sent already: the other server holds them too" } else { "" }))
}

/// A community that moved away coming back (community-move/1.0's `return` and
/// `returned`): asked only by the community where it went, its `moved_to` DID,
/// whose keys are the community's there (they may have changed since). Never at
/// a word from here alone: nobody but the server it moved to can bring it back.
async fn returning(state: &Arc<AppState>, departure: &dyn Departure, received: &Received, sender: &str, kind: &str, body: &Value) -> anyhow::Result<Option<Value>> {
    let store = &state.community.store;
    let refuse = |code: &str, comment: &str| -> anyhow::Result<Option<Value>> { Ok(Some(received.problem_report(code, comment, &[]))) };
    let Some(moved) = store.setting(MOVED_TO_SETTING)?.and_then(|text| serde_json::from_str::<Value>(&text).ok()) else {
        return refuse("e.p.req.not-moved", "The community hasn't moved away from here.");
    };
    if moved["did"].as_str() != Some(sender) {
        return refuse("e.p.req.not-moved-there", "Only the community, where it moved to, can bring it back.");
    }
    let reply = |kind: &str, body: Value| -> anyhow::Result<Option<Value>> { Ok(Some(received.reply(&format!("{PIURI}/{kind}"), body))) };
    match kind {
        // Where it would be, and what lets this server write its address again.
        "return" => {
            let mut ready = json!({ "did": state.agent.did(), "url": state.community.public_url });
            if let Some(published) = &state.did_document {
                ready["document"] = published.document.clone();
            }
            tracing::warn!(from = %sender, "the community, where it moved, asks to come back here");
            reply("return-ready", ready)
        }
        _ => {
            // The community's keys as they are now: those the DID it moved to lists
            // (they may have changed while it was away).
            let Some(keys) = body.get("identity").and_then(|identity| Identity::from_json(&identity.to_string()).ok()) else {
                return refuse("e.p.msg.keys-missing", "The community's keys didn't come with it.");
            };
            if !crate::moving_in::the_communitys(&keys, sender).await? {
                return refuse("e.p.msg.keys-not-the-communitys", "Those aren't the keys the community has where it moved.");
            }
            let log = match (body["address_did"].as_str(), body["address_log"].as_str()) {
                (Some(did), Some(log)) => Some(wyvrn_service::hosted_address::Log { did: did.to_string(), log: log.to_string() }),
                _ => None,
            };
            if let Err(error) = take_address_back(state, departure, log.as_ref(), &keys).await {
                tracing::warn!(error = %format!("{error:#}"), "the community's public address couldn't be taken back here");
                return refuse("e.p.req.address-not-given-back", "Its public address isn't given back to this server.");
            }
            let changed = keys.to_json()? != state.agent.identity().to_json()?;
            let open_now = departure.returned(state, changed.then_some(&keys))?;
            forget_code(store)?;
            store.delete_setting(OUT_SETTING)?;
            store.delete_setting(MOVED_TO_SETTING)?;
            if open_now {
                crate::server::set_moving(state, false)?;
            } else {
                store.set_setting(crate::community::MOVING_SETTING, "0")?;
            }
            store.ask_to_tell_members()?;
            tracing::warn!(from = %sender, "the community came back here: open again");
            reply("reopened", json!({ "did": state.agent.did() }))
        }
    }
}

// --- Answering ---------------------------------------------------------------

/// Answers a community-move/1.0 message to the community.
pub async fn answer(state: &Arc<AppState>, received: &Received) -> anyhow::Result<Option<Value>> {
    let mut binaries = Binaries::new();
    let answer = answering(state, received, &mut binaries).await?;
    Ok(answer.map(|mut answer| {
        inline(&mut answer, binaries);
        answer
    }))
}

/// [`answer`], a piece's bytes kept beside it rather than base64 in it: for an
/// answer on the connection, which goes as raw bytes on the CBOR profile.
pub async fn answer_with_binaries(state: &Arc<AppState>, received: &Received) -> anyhow::Result<Option<(Value, Binaries)>> {
    let mut binaries = Binaries::new();
    Ok(answering(state, received, &mut binaries).await?.map(|answer| (answer, binaries)))
}

/// Bytes kept beside an answer put in it, as `data.base64`: where it goes some
/// other way than on the connection (by a mediator, to the sender's address).
fn inline(answer: &mut Value, mut binaries: Binaries) {
    if binaries.is_empty() {
        return;
    }
    for attachment in answer["attachments"].as_array_mut().into_iter().flatten() {
        if let Some(bytes) = attachment["id"].as_str().and_then(|id| binaries.remove(id)) {
            attachment["data"] = json!({ "base64": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes) });
        }
    }
}

async fn answering(state: &Arc<AppState>, received: &Received, binaries: &mut Binaries) -> anyhow::Result<Option<Value>> {
    let Some(sender) = received.sender.clone() else { return Ok(None) };
    let kind = received.message_type().strip_prefix(PIURI).unwrap_or_default().trim_start_matches('/').to_string();
    let body = &received.message["body"];
    let refuse = |code: &str, comment: &str| -> anyhow::Result<Option<Value>> { Ok(Some(received.problem_report(code, comment, &[]))) };
    let Some(departure) = state.departure.clone() else {
        return refuse("e.p.req.not-supported", "This server can't move a community out.");
    };
    let store = &state.community.store;
    if kind == "request" {
        return request(state, departure.as_ref(), received, &sender, body);
    }
    if kind == "return" || kind == "returned" {
        return returning(state, departure.as_ref(), received, &sender, &kind, body).await;
    }
    let Some(out) = transfer_kept(store)? else { return refuse("e.p.req.transfer-unknown", "There is no such move.") };
    if body["transfer"].as_str() != Some(out.transfer.as_str()) || out.receiver != sender {
        return refuse("e.p.req.transfer-unknown", "There is no such move.");
    }
    let reply = |kind: &str, body: Value| -> anyhow::Result<Option<Value>> { Ok(Some(received.reply(&format!("{PIURI}/{kind}"), body))) };
    if out.state == "handed-off" {
        return match kind.as_str() {
            "complete" => reply("handed-off", handed_off_body(&out)),
            _ => refuse("e.p.req.handed-off", "The community has moved: there is nothing more to send."),
        };
    }
    match kind.as_str() {
        "get-manifest" => {
            // Held a while for the snapshot rather than answered "preparing" at
            // once: the receiver isn't left waiting its retry_after for nothing.
            let out = if out.state == "preparing" { ready_soon(state, out).await? } else { out };
            manifest_reply(state, received, &out)
        }
        "get-piece" => {
            if out.state == "preparing" {
                return refuse("e.p.req.not-ready", "The snapshot is still being made.");
            }
            let (manifest, stores) = state.moving_out.opened(&out)?;
            let snapshot = out.snapshot.clone();
            let body = body.clone();
            let piece = tokio::task::spawn_blocking(move || piece(&manifest, &stores, &snapshot, &body)).await?;
            match piece {
                Ok((body, attachment)) => {
                    let mut message = received.reply(&format!("{PIURI}/piece"), body);
                    if let Some(bytes) = attachment {
                        message["attachments"] = json!([{ "id": "piece", "media_type": "application/octet-stream" }]);
                        binaries.insert("piece", bytes);
                    }
                    Ok(Some(message))
                }
                Err(_) => refuse("e.p.msg.piece-unknown", "There is no such piece."),
            }
        }
        "verified" => {
            if out.state == "preparing" {
                return refuse("e.p.req.not-ready", "The snapshot is still being made.");
            }
            let (manifest, _) = state.moving_out.opened(&out)?;
            if body["digest"].as_str() != Some(manifest.digest.as_str()) {
                return refuse("e.p.msg.digest-mismatch", "That isn't what was sent.");
            }
            let identity: Value = serde_json::from_str(&state.agent.identity().to_json()?)?;
            if out.state != "keys-sent" {
                let mut kept = out.clone();
                kept.state = "keys-sent".into();
                keep_transfer(store, &kept)?;
                tracing::warn!(transfer = %out.transfer, receiver = %sender, "a move's receiver verified everything, and was given the community's keys");
            }
            reply("keys", json!({ "transfer": out.transfer, "identity": identity }))
        }
        "complete" => {
            if out.state != "keys-sent" {
                return refuse("e.p.req.not-ready", "Verify everything first.");
            }
            let mut moved_to = json!({});
            if let Some(url) = body["moved_to"]["url"].as_str().filter(|url| url.starts_with("https://") || url.starts_with("http://")) {
                moved_to["url"] = json!(url);
            }
            if let Some(did) = body["moved_to"]["did"].as_str().filter(|did| did.starts_with("did:")) {
                moved_to["did"] = json!(did);
            }
            store.set_setting(MOVED_TO_SETTING, &serde_json::to_string(&moved_to)?)?;
            let until = departure.handed_off(state, &moved_to)?;
            let mut kept = out.clone();
            kept.state = "handed-off".into();
            kept.read_only_until = until;
            keep_transfer(store, &kept)?;
            state.moving_out.forget();
            if out.snapshot.exists() {
                std::fs::remove_dir_all(&out.snapshot)?;
            }
            crate::server::tell_members_community(state)?;
            tracing::warn!(transfer = %out.transfer, moved_to = %moved_to, "the community moved: read-only here from now on");
            reply("handed-off", handed_off_body(&kept))
        }
        "cancel" => {
            cancel(state)?;
            reply("cancelled", json!({ "transfer": out.transfer }))
        }
        _ => refuse("e.p.msg.unknown", "That isn't a message of this protocol."),
    }
}

fn handed_off_body(out: &Outgoing) -> Value {
    let mut body = json!({ "transfer": out.transfer });
    if let Some(until) = out.read_only_until {
        body["read_only_until"] = json!(until);
    }
    body
}

fn request(state: &Arc<AppState>, departure: &dyn Departure, received: &Received, sender: &str, body: &Value) -> anyhow::Result<Option<Value>> {
    let store = &state.community.store;
    let refused = || -> anyhow::Result<Option<Value>> { Ok(Some(received.problem_report("e.p.req.code-refused", "That migration code isn't good here: it may have been used, run out, or been replaced.", &[]))) };
    let (Some(id), Some(secret)) = (body["code"].as_str(), body["secret"].as_str()) else { return refused() };
    // A transfer going on: the same request again, from the DID it is bound to, is
    // answered as before (its answer may have been lost); any other is refused.
    if let Some(out) = transfer_kept(store)? {
        if out.state == "handed-off" {
            return Ok(Some(received.problem_report("e.p.req.handed-off", "The community has moved: there is nothing more to send.", &[])));
        }
        if out.receiver == sender && out.code == id {
            return manifest_reply(state, received, &out);
        }
        return refused();
    }
    let Some(mut issued) = store.setting(CODE_SETTING)?.and_then(|text| serde_json::from_str::<Issued>(&text).ok()) else { return refused() };
    let at = now();
    if issued.id != id {
        return refused();
    }
    if issued.expires <= at {
        forget_code(store)?;
        return Ok(Some(received.problem_report("e.p.req.code-refused", "That migration code has run out: ask for a new one.", &[])));
    }
    if !same(&sha256_hex(secret.as_bytes()), &issued.sha256) {
        issued.wrong += 1;
        if issued.wrong >= WRONG_SECRETS {
            forget_code(store)?;
            tracing::warn!(code = %issued.id, "a migration code spent after too many wrong secrets");
        } else {
            store.set_setting(CODE_SETTING, &serde_json::to_string(&issued)?)?;
        }
        return refused();
    }
    // Spent: bound to the DID that proved it.
    forget_code(store)?;
    let transfer = uuid::Uuid::new_v4().to_string();
    let out = Outgoing {
        transfer: transfer.clone(),
        receiver: sender.to_string(),
        code: id.to_string(),
        state: "preparing".into(),
        started: at,
        snapshot: departure.snapshots().join(&transfer),
        to: body["to"].clone(),
        read_only_until: None,
    };
    keep_transfer(store, &out)?;
    departure.freeze(state)?;
    tracing::warn!(%transfer, receiver = %sender, to = %body["to"], "a migration code was used: the community is read-only, moving to another server");
    start_preparing(state, out.clone());
    manifest_reply(state, received, &out)
}

/// How long a `get-manifest` is held for a snapshot being made: well inside
/// the 30 s a sender waits for an answer on its connection.
const MANIFEST_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

/// `out` as it is once its snapshot is made, or after [`MANIFEST_WAIT`].
async fn ready_soon(state: &Arc<AppState>, out: Outgoing) -> anyhow::Result<Outgoing> {
    start_preparing(state, out.clone());
    let until = tokio::time::Instant::now() + MANIFEST_WAIT;
    loop {
        let prepared = state.moving_out.prepared.notified();
        tokio::pin!(prepared);
        prepared.as_mut().enable();
        match transfer_kept(&state.community.store)? {
            Some(kept) if kept.transfer == out.transfer && kept.state == "preparing" && !state.moving_out.preparing.load(Ordering::SeqCst) => {
                // Not being made (it failed): made again, waited for again.
                start_preparing(state, kept);
            }
            Some(kept) if kept.transfer == out.transfer && kept.state != "preparing" => return Ok(kept),
            Some(_) => {}
            None => return Ok(out),
        }
        if tokio::time::timeout_at(until, prepared).await.is_err() {
            return Ok(transfer_kept(&state.community.store)?.filter(|kept| kept.transfer == out.transfer).unwrap_or(out));
        }
    }
}

fn manifest_reply(state: &Arc<AppState>, received: &Received, out: &Outgoing) -> anyhow::Result<Option<Value>> {
    let kind = format!("{PIURI}/manifest");
    if out.state == "preparing" {
        start_preparing(state, out.clone());
        return Ok(Some(received.reply(&kind, json!({ "transfer": out.transfer, "state": "preparing", "retry_after": 0 }))));
    }
    let (manifest, _) = state.moving_out.opened(out)?;
    let mut body = serde_json::to_value(manifest.as_ref())?;
    body["transfer"] = json!(out.transfer);
    body["state"] = json!("ready");
    Ok(Some(received.reply(&kind, body)))
}

/// A piece of the snapshot: its body, and a file's bytes.
fn piece(manifest: &Manifest, stores: &HashMap<String, Arc<Db>>, snapshot: &Path, asked: &Value) -> anyhow::Result<(Value, Option<Vec<u8>>)> {
    let transfer = asked["transfer"].clone();
    if let Some(path) = asked["file"].as_str() {
        let file = manifest.file(path).ok_or_else(|| anyhow::anyhow!("no such file"))?;
        let offset = asked["offset"].as_u64().ok_or_else(|| anyhow::anyhow!("no offset"))?;
        anyhow::ensure!(offset <= file.size && (offset % manifest.piece_bytes == 0 || offset == file.size), "no such offset");
        let length = (file.size - offset).min(manifest.piece_bytes);
        let mut bytes = vec![0u8; length as usize];
        let mut opened = std::fs::File::open(snapshot.join("files").join(path))?;
        opened.seek(SeekFrom::Start(offset))?;
        opened.read_exact(&mut bytes)?;
        let body = json!({ "transfer": transfer, "file": path, "offset": offset, "length": length, "sha256": sha256_hex(&bytes) });
        return Ok((body, Some(bytes)));
    }
    let (Some(store), Some(name), Some(number)) = (asked["store"].as_str(), asked["table"].as_str(), asked["piece"].as_u64()) else { anyhow::bail!("no such piece") };
    let table = manifest.table(store, name).ok_or_else(|| anyhow::anyhow!("no such table"))?;
    anyhow::ensure!(number < table.pieces, "no such piece");
    let db = stores.get(store).ok_or_else(|| anyhow::anyhow!("no such store"))?;
    let (columns, rows) = db.lock().dump_page(name, (number * table.rows_per_piece) as usize, table.rows_per_piece as usize)?;
    let rows: Vec<Value> = rows.iter().map(|row| row_json(row)).collect();
    let hash = hex(&piece_hash(&rows));
    Ok((json!({ "transfer": transfer, "store": store, "table": name, "piece": number, "columns": columns, "rows": rows, "sha256": hash }), None))
}

// --- A single server's own ---------------------------------------------------

/// A single `wyvrn-community` moving its community out: the snapshot made from
/// the stores its configuration names, read-only as community/1.0 says, and the
/// copy here kept read-only afterwards, until its operator removes it
/// (`wyvrn-community remove-moved`).
pub struct Standalone {
    pub config: crate::config::Config,
    pub stores: crate::serve::Stores,
    /// Its hold on its public address, let go once handed off.
    pub holding: Mutex<Option<tokio::task::AbortHandle>>,
    /// How big a piece is: `PIECE_BYTES`, smaller in tests.
    pub piece_bytes: usize,
    /// The manifest's `window`: `SEND_WINDOW`, other in tests.
    pub window: u32,
}

impl Standalone {
    pub fn new(config: crate::config::Config, stores: crate::serve::Stores) -> Self {
        Self { config, stores, holding: Mutex::new(None), piece_bytes: PIECE_BYTES, window: SEND_WINDOW }
    }
}

/// Where a single server makes its move's snapshots: beside its store.
pub fn snapshots_beside(config: &crate::config::Config) -> PathBuf {
    let beside = config.store.path.parent().filter(|parent| !parent.as_os_str().is_empty()).map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    beside.join(".move-out")
}

impl Departure for Standalone {
    fn snapshots(&self) -> PathBuf {
        snapshots_beside(&self.config)
    }

    fn snapshot(&self, _state: &Arc<AppState>, into: &Path) -> anyhow::Result<()> {
        snapshot_stores(&self.stores, self.config.files.as_ref(), into)
    }

    fn freeze(&self, state: &Arc<AppState>) -> anyhow::Result<()> {
        crate::server::set_moving(state, true)
    }

    fn thaw(&self, state: &Arc<AppState>) -> anyhow::Result<()> {
        crate::server::set_moving(state, false)
    }

    fn piece_bytes(&self) -> usize {
        self.piece_bytes
    }

    fn window(&self) -> u32 {
        self.window
    }

    fn handed_off(&self, _state: &Arc<AppState>, _moved_to: &Value) -> anyhow::Result<Option<i64>> {
        if let Some(holding) = self.holding.lock().unwrap_or_else(|p| p.into_inner()).take() {
            holding.abort();
        }
        Ok(None)
    }

    fn address(&self) -> anyhow::Result<Option<(wyvrn_service::hosted_address::Address, Location)>> {
        Ok(wyvrn_service::hosted_address::Address::from_env("COMMUNITY")?.map(|address| (address, self.stores.community.clone())))
    }

    fn returned(&self, _state: &Arc<AppState>, keys: Option<&Identity>) -> anyhow::Result<bool> {
        if let Some(keys) = keys {
            wyvrn_service::identity::replace(&self.stores.community, &self.config.identity.path, "community", keys)?;
            tracing::warn!("the community's keys changed while it was away, and are kept here now: read-only until this server starts again with them");
            return Ok(false);
        }
        if self.address()?.is_some() {
            tracing::warn!("its public address is its own again: restart the server to speak as it");
        }
        Ok(true)
    }
}

/// The public address's log a returning community gave back (`log`, its last
/// entry written by the server it went to), taken back: published at its host and
/// kept. With none, the server it went to never wrote the address (it sends one
/// whenever it holds it), so the log kept here is still the address's own.
async fn take_address_back(state: &Arc<AppState>, departure: &dyn Departure, log: Option<&wyvrn_service::hosted_address::Log>, keys: &Identity) -> anyhow::Result<()> {
    let (Some((address, location)), Some(log)) = (departure.address()?, log) else { return Ok(()) };
    let kept = wyvrn_service::hosted_address::Kept::open(&location, "community")?;
    let published = state.did_document.clone().ok_or_else(|| anyhow::anyhow!("this server has no did:web to hold an address as"))?;
    let asking = state.clone();
    let ask: wyvrn_service::hosted_address::Ask = Box::new(move |host, message| {
        let state = asking.clone();
        Box::pin(async move { Ok(state.agent.request(&host, &message).await.map_err(|error| anyhow::anyhow!("{error}"))?.message) })
    });
    let signing_jwk = serde_json::from_str::<Value>(&keys.to_json()?)?["verification_key"].to_string();
    let service_did = published.did().to_string();
    wyvrn_service::hosted_address::Holding::new(address, kept, published, ask)?.take_back(log, &service_did, &signing_jwk).await
}

/// The community kept at `stores` (files at `files`), into `into` as an export's
/// `data/` is. Blocks.
pub fn snapshot_stores(stores: &crate::serve::Stores, files: Option<&crate::config::FilesConfig>, into: &Path) -> anyhow::Result<()> {
    let community = Location::Sqlite(into.join("community.sqlite"));
    let store = Store::open(&community)?;
    wyvrn_service::profile::Kept::open(&community, "community")?;
    wyvrn_service::hosted_address::Kept::open(&community, "community")?;
    // Only its own tables: its database may hold its packs' and files' too.
    wyvrn_service::db::copy_store_held(&stores.community, &community, "community", &["wyvrn_identity"])?;
    drop(store);
    if let Some(stickers) = &stores.stickers {
        let to = Location::Sqlite(into.join("stickers.sqlite"));
        wyvrn_stickers::store::Store::open(&to)?;
        wyvrn_service::db::copy_store_held(stickers, &to, "stickers", &[])?;
    }
    if let (Some(records), Some(files)) = (&stores.files, files) {
        let dir = into.join("files");
        std::fs::create_dir_all(&dir)?;
        let to = Location::Sqlite(dir.join("files.sqlite"));
        wyvrn_files::store::Store::open(&to, &dir)?;
        wyvrn_service::db::copy_store_held(records, &to, "files", &[])?;
        copy_dir(&files.dir, &dir)?;
        let buckets = files.bucket.iter().chain(files.former_buckets.iter()).map(wyvrn_files::bucket::Bucket::new).collect::<anyhow::Result<Vec<_>>>()?;
        if !buckets.is_empty() {
            let copy = wyvrn_files::store::Store::open(&to, &dir)?.with_buckets(None, buckets);
            let brought = std::thread::scope(|scope| {
                scope.spawn(|| tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(copy.bring_to_disk())).join().map_err(|_| anyhow::anyhow!("bringing files down panicked"))?
            })?;
            if brought > 0 {
                tracing::info!(brought, "files brought down from the bucket for a move");
            }
        }
    }
    Ok(())
}

/// A folder's files into another, folders inside included, but the files'
/// records' own database (copied apart).
fn copy_dir(from: &Path, to: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(to)?;
    if !from.exists() {
        return Ok(());
    }
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        let name = entry.file_name().to_string_lossy().to_string();
        if entry.file_type()?.is_dir() {
            // Never a move's own snapshots, should they be kept beside the files.
            if name != ".move-out" {
                copy_dir(&entry.path(), &target)?;
            }
        } else if name != "files.sqlite" && !name.starts_with("files.sqlite-") {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// The DID and address the community at `stores` is reached at, from its keys and
/// `config`: what a code made from the command line names. Its public address
/// where it holds one (COMMUNITY_PUBLIC_ADDRESS) isn't used: a code names the
/// community's own DID, which answers for it until the move is done.
pub fn community_did(config: &crate::config::Config, stores: &crate::serve::Stores) -> anyhow::Result<String> {
    let identity = wyvrn_service::identity::load(&stores.community, &config.identity.path, "community")?.ok_or_else(|| anyhow::anyhow!("this community has no keys yet: there is nothing to move"))?;
    let (agent, _) = wyvrn_service::address::build_agent(identity, &config.server.public_url, config.server.did_method)?;
    Ok(agent.did())
}

/// What is left of a community that moved away, removed for good (a single
/// server's `remove-moved`): every table of its stores, its files, its keys.
/// Refused unless it has handed off. Blocks.
pub fn remove_moved(config: &crate::config::Config, stores: &crate::serve::Stores) -> anyhow::Result<String> {
    let store = Store::open(&stores.community)?;
    let moved_to = store.setting(MOVED_TO_SETTING)?.ok_or_else(|| anyhow::anyhow!("this community hasn't moved away: nothing is removed"))?;
    drop(store);
    let mut removed = wyvrn_service::db::drop_store(&stores.community, "community")?;
    if let Some(stickers) = &stores.stickers {
        removed += wyvrn_service::db::drop_store(stickers, "stickers")?;
    }
    if let Some(files) = &stores.files {
        removed += wyvrn_service::db::drop_store(files, "files")?;
    }
    if let Some(files) = &config.files {
        if files.dir.exists() {
            std::fs::remove_dir_all(&files.dir)?;
        }
    }
    // A SQLite store's files too, now empty.
    for location in [Some(&stores.community), stores.stickers.as_ref(), stores.files.as_ref()].into_iter().flatten() {
        if let Location::Sqlite(path) = location {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
            }
        }
    }
    if config.identity.path.exists() {
        std::fs::remove_file(&config.identity.path)?;
    }
    let snapshots = snapshots_beside(config);
    if snapshots.exists() {
        std::fs::remove_dir_all(&snapshots)?;
    }
    Ok(format!("removed: {removed} tables, its files and its keys (it moved to {moved_to})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_reads_back_as_it_was_made_and_nothing_else_reads_as_one() {
        let code = Code { v: 1, community: "did:web:c.example:c:makers".into(), url: "https://c.example/c/makers/".into(), id: random(16), secret: random(32), exp: 99 };
        assert_eq!(Code::parse(&format!("  {}\n", code.text())).unwrap(), code);
        assert!(Code::parse("eyJ2IjoxfQ").is_err());
        assert!(Code::parse("wcm1.not-json").is_err());
        assert_eq!(code.secret.len(), 43);
    }

    #[test]
    fn rows_travel_as_they_are_and_hash_the_same_after() {
        let row = vec![Cell::Null, Cell::Int(1_234_567_890_123_456_789), Cell::Text("a \"quoted\"\nline é".into()), Cell::Blob(vec![0, 255, 7])];
        let json = row_json(&row);
        let travelled: Value = serde_json::from_str(&serde_json::to_string(&json).unwrap()).unwrap();
        assert_eq!(row_cells(&travelled).unwrap(), row);
        assert_eq!(piece_hash(&[json]), piece_hash(&[travelled]));
        // An empty piece hashes as no bytes do.
        assert_eq!(hex(&piece_hash(&[])), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    }

    #[test]
    fn a_path_going_anywhere_but_down_is_refused() {
        assert!(plain_path("ab/abcdef"));
        for path in ["", "/etc/passwd", "../x", "a/../b", "a//b", "./a", "a\\b"] {
            assert!(!plain_path(path), "{path}");
        }
    }
}
