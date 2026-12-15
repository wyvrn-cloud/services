//! Files members attach to posts, kept by the community itself (community/1.0's
//! "Files, stickers…"): files/1.0's host, at the community's own DID, for members
//! who may `attach_files` somewhere. The host is wyvrn-files' own; what is here is
//! who may use it, how much, and its HTTP side (`/u/<id>` to put, `/f/<id>` to fetch).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{json, Value};
use wyvrn_files::host::{Fetch, Host, Put, PIURI};
use wyvrn_files::policy::{Limits, Policy};

use crate::config::FilesConfig;
use crate::server::AppState;

/// "For as long as the post that carries it is": a hundred years.
const KEEP: i64 = 100 * 365 * 24 * 3600;

/// The community's files: the host, and a lock for each upload in progress.
pub struct Files {
    pub host: Host,
    config: FilesConfig,
    uploads: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

/// A file a post carries, as a member's app would open it.
pub enum Carried {
    Opened { bytes: Vec<u8>, media_type: String, name: String },
    /// There is no such file, it is kept somewhere else (a link elsewhere is never
    /// fetched), or it is bigger than was asked for.
    NotHere,
    /// Kept here, and not what the post says it is.
    Unreadable,
}

/// A file encrypted as wyvrn-chat encrypts what it puts at a host: AES-256-GCM,
/// the key, nonce and tag in the post's `ciphering` (hex), the tag not in the file.
pub fn open_sealed(ciphertext: &[u8], ciphering: &Value) -> Option<Vec<u8>> {
    use aes_gcm::aead::{Aead, KeyInit};
    if ciphering["algorithm"] != "aes-256-gcm" {
        return None;
    }
    let hex = |name: &str| -> Option<Vec<u8>> {
        let text = ciphering["parameters"][name].as_str()?;
        (0..text.len()).step_by(2).map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok()).collect()
    };
    let (key, iv, tag) = (hex("key")?, hex("iv")?, hex("tag")?);
    if key.len() != 32 || iv.len() != 12 || tag.len() != 16 {
        return None;
    }
    let cipher = aes_gcm::Aes256Gcm::new_from_slice(&key).ok()?;
    let mut sealed = ciphertext.to_vec();
    sealed.extend_from_slice(&tag);
    cipher.decrypt(aes_gcm::Nonce::from_slice(&iv), sealed.as_slice()).ok()
}

impl Files {
    /// The `n`th file a post carries: its media item, its attachment, and its id
    /// here, if it is kept here.
    fn kept<'a>(&self, extra: &'a Value, n: usize) -> Option<(&'a Value, &'a Value, &'a str)> {
        let item = extra["media"].as_array()?.get(n)?;
        let attachment = extra["attachments"].as_array()?.iter().find(|a| a["id"] == item["attachment"])?;
        let link = attachment["data"]["links"].as_array()?.first()?.as_str()?;
        let file_id = link.strip_prefix(&self.host.download_url("")).filter(|id| !id.is_empty() && !id.contains('/'))?;
        Some((item, attachment, file_id))
    }

    /// How big the `n`th file a post carries is, if it is kept here.
    pub fn carried_size(&self, extra: &Value, n: usize) -> Option<u64> {
        let (_, _, file_id) = self.kept(extra, n)?;
        Some(self.host.stored(file_id, wyvrn_service::now()).ok()?.byte_count)
    }

    /// The `n`th file a post carries (its `extra`: chat-message/1.0's `media` and
    /// `attachments`), opened with the key the post gives, if it is kept here and is
    /// at most `most` bytes. What the web view shows and an announcement sends on.
    pub async fn carried(&self, extra: &Value, n: usize, most: u64) -> Carried {
        let Some((item, attachment, file_id)) = self.kept(extra, n) else { return Carried::NotHere };
        let Ok(stored) = self.host.stored(file_id, wyvrn_service::now()) else { return Carried::NotHere };
        if stored.byte_count > most {
            return Carried::NotHere;
        }
        let Ok(bytes) = self.host.store.read(&stored).await else { return Carried::NotHere };
        Self::opened(item, attachment, bytes)
    }

    /// A file named on its own, as a post's imported or bridged author's picture
    /// is (`{ links, media_type, ciphering? }`: its first link here), opened with
    /// its own key, if it is kept here and is at most `most` bytes.
    pub async fn named(&self, file: &Value, most: u64) -> Carried {
        let link = file["links"].as_array().and_then(|links| links.first()).and_then(Value::as_str).unwrap_or_default();
        let Some(file_id) = link.strip_prefix(&self.host.download_url("")).filter(|id| !id.is_empty() && !id.contains('/')) else { return Carried::NotHere };
        let Ok(stored) = self.host.stored(file_id, wyvrn_service::now()) else { return Carried::NotHere };
        if stored.byte_count > most {
            return Carried::NotHere;
        }
        let Ok(bytes) = self.host.store.read(&stored).await else { return Carried::NotHere };
        Self::opened(file, file, bytes)
    }

    /// As [`Files::carried`], read here and now: for work that answers nobody (the
    /// pictures of posts kept before their sizes were, measured: [`crate::picture_sizes::fill`]).
    pub fn carried_now(&self, extra: &Value, n: usize, most: u64) -> Carried {
        let Some((item, attachment, file_id)) = self.kept(extra, n) else { return Carried::NotHere };
        let Ok(stored) = self.host.stored(file_id, wyvrn_service::now()) else { return Carried::NotHere };
        if stored.byte_count > most {
            return Carried::NotHere;
        }
        let Ok(bytes) = self.host.store.read_now(&stored) else { return Carried::NotHere };
        Self::opened(item, attachment, bytes)
    }

    /// `bytes`, the file of `item` and `attachment`, opened with the key `item` gives.
    fn opened(item: &Value, attachment: &Value, bytes: Vec<u8>) -> Carried {
        let bytes = match item.get("ciphering").filter(|c| !c.is_null()) {
            Some(ciphering) => match open_sealed(&bytes, ciphering) {
                Some(plain) => plain,
                None => return Carried::Unreadable,
            },
            None => bytes,
        };
        let media_type = attachment["media_type"].as_str().unwrap_or("application/octet-stream").to_string();
        let name: String = attachment["filename"].as_str().unwrap_or("file").chars().filter(|c| !c.is_control() && *c != '"' && *c != '\\').take(120).collect();
        Carried::Opened { bytes, media_type, name }
    }

    /// Files whose records are at `location` and bytes in `config.dir`.
    pub fn open(config: &FilesConfig, location: &wyvrn_service::db::Location, public_url: &str) -> anyhow::Result<Self> {
        let bucket = config.bucket.as_ref().map(wyvrn_files::bucket::Bucket::new).transpose()?;
        let former = config.former_buckets.iter().map(wyvrn_files::bucket::Bucket::new).collect::<anyhow::Result<Vec<_>>>()?;
        let store = wyvrn_files::store::Store::open(location, &config.dir)?.with_buckets(bucket, former);
        let service = wyvrn_files::config::ServiceConfig {
            max_file_bytes: config.max_file_bytes,
            quota_bytes: config.quota_bytes,
            total_bytes: config.total_bytes,
            default_keep_seconds: KEEP,
            max_keep_seconds: KEEP,
            ..Default::default()
        };
        Ok(Self { host: Host::new(store, service, public_url), config: config.clone(), uploads: Mutex::default() })
    }

    /// For tests: records in memory, bytes in a directory of their own.
    pub fn scratch(config: &FilesConfig, public_url: &str) -> anyhow::Result<Self> {
        let service = wyvrn_files::config::ServiceConfig {
            max_file_bytes: config.max_file_bytes,
            quota_bytes: config.quota_bytes,
            default_keep_seconds: KEEP,
            max_keep_seconds: KEEP,
            ..Default::default()
        };
        Ok(Self { host: Host::new(wyvrn_files::store::Store::scratch()?, service, public_url), config: config.clone(), uploads: Mutex::default() })
    }

    /// Keeps `bytes` here as a stored file of `owner`'s (a webhook's upload): its
    /// id, where it is fetched from, and its hash.
    pub fn keep_bytes(&self, owner: &str, name: &str, media_type: &str, bytes: &[u8], now: i64) -> anyhow::Result<(String, String, String)> {
        if bytes.len() as u64 > self.config.max_file_bytes {
            anyhow::bail!("a file here is at most {} bytes", self.config.max_file_bytes);
        }
        // Held to what a member may keep, and to the community's total, as a
        // member's upload is (security review WYV-20).
        let store = &self.host.store;
        if self.config.quota_bytes > 0 && store.used_by(owner)? + bytes.len() as u64 > self.config.quota_bytes {
            anyhow::bail!("{owner} keeps as much here as it may");
        }
        if self.config.total_bytes > 0 && store.used_total()? + bytes.len() as u64 > self.config.total_bytes {
            anyhow::bail!("this community keeps as much here as it may");
        }
        self.keep_any(owner, name, media_type, bytes, now)
    }

    /// As [`Files::keep_bytes`], whatever its size: what an owner brings in from
    /// elsewhere (a Discord server's history), the host's limits raised for it.
    pub fn keep_any(&self, owner: &str, name: &str, media_type: &str, bytes: &[u8], now: i64) -> anyhow::Result<(String, String, String)> {
        let hash = wyvrn_files::hash::of_bytes(bytes);
        let store = &self.host.store;
        let record = store.create(wyvrn_files::store::NewFile { owner, name, media_type, byte_count: bytes.len() as u64, hash: &hash, created: now, upload_expires: now + 3600, expires: now + KEEP })?;
        store.append(&record.id, bytes)?;
        store.mark_stored(&record.id)?;
        Ok((record.id.clone(), self.host.download_url(&record.id), hash))
    }

    pub fn max_file_bytes(&self) -> u64 {
        self.config.max_file_bytes
    }

    fn limits(&self) -> Limits {
        Limits { quota_bytes: self.config.quota_bytes, max_file_bytes: self.config.max_file_bytes, max_keep_seconds: KEEP, max_uploads_in_progress: 8 }
    }

    fn policy(&self) -> Policy {
        let limits = self.limits();
        Policy { open: true, locked: false, require_profile: false, total_bytes: self.config.total_bytes, default_keep_seconds: KEEP, everyone: limits, admins: limits }
    }

    /// Answers a files/1.0 message from a member who may attach files.
    pub fn handle(&self, sender: &str, message: &Value, now: i64) -> Option<(String, Value)> {
        let answer = self.host.handle(sender, &self.limits(), &self.policy(), message, now)?;
        Some(match answer {
            Ok((kind, body)) => (format!("{PIURI}/{kind}"), body),
            Err(refusal) => (format!("{PIURI}/problem-report"), json!({ "code": refusal.code, "comment": refusal.comment, "args": refusal.args })),
        })
    }

    fn upload_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut uploads = self.uploads.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        uploads.retain(|_, lock| Arc::strong_count(lock) > 1);
        uploads.entry(id.to_string()).or_default().clone()
    }
}

/// Whether `message` is files/1.0's.
pub fn is_files(message: &Value) -> bool {
    message["type"].as_str().is_some_and(|t| t.starts_with(PIURI))
}

fn with_offset(status: StatusCode, offset: u64) -> Response {
    let mut response = status.into_response();
    if let Ok(value) = HeaderValue::from_str(&offset.to_string()) {
        response.headers_mut().insert("upload-offset", value);
    }
    response
}

fn fetch_response(error: Fetch) -> Response {
    match error {
        Fetch::NotFound => StatusCode::NOT_FOUND.into_response(),
        Fetch::Gone => StatusCode::GONE.into_response(),
        Fetch::Failed(error) => {
            tracing::error!(%error, "a file couldn't be read");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// `HEAD /u/<id>`: where an upload stands.
pub async fn upload_standing(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let Some(files) = &state.community.files else { return StatusCode::NOT_FOUND.into_response() };
    match files.host.upload_in_progress(&id, wyvrn_service::now()) {
        Ok(file) => {
            let mut response = with_offset(StatusCode::OK, files.host.store.received(&id));
            if let Ok(value) = HeaderValue::from_str(&file.byte_count.to_string()) {
                response.headers_mut().insert("upload-length", value);
            }
            response
        }
        Err(error) => fetch_response(error),
    }
}

/// Chunks read at once, from every uploader: what they hold in memory is at most
/// this many of the host's `chunk_bytes`.
const CHUNKS_AT_ONCE: usize = 8;

fn chunks_at_once() -> &'static tokio::sync::Semaphore {
    static CHUNKS: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    CHUNKS.get_or_init(|| tokio::sync::Semaphore::new(CHUNKS_AT_ONCE))
}

/// `PUT /u/<id>` with `Upload-Offset`: one chunk, appended if it is the next.
///
/// Nothing of the body is read until it is known to be the next chunk of an
/// upload in progress, and then no more than that upload has room for, and only
/// [`CHUNKS_AT_ONCE`] at a time: a body read first let anyone hold up to 64 MB
/// of memory per request, for any id at all (security review 2026-12, STORM-8;
/// as wyvrn-files' own `/u/`, SVC-R2).
pub async fn put_chunk(State(state): State<Arc<AppState>>, Path(id): Path<String>, headers: HeaderMap, body: Body) -> Response {
    let Some(files) = &state.community.files else { return StatusCode::NOT_FOUND.into_response() };
    let Some(offset) = headers.get("upload-offset").and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<u64>().ok()) else {
        return (StatusCode::BAD_REQUEST, "Upload-Offset is missing or not a number").into_response();
    };
    let file = match files.host.upload_in_progress(&id, wyvrn_service::now()) {
        Ok(file) => file,
        Err(error) => return fetch_response(error),
    };
    let lock = files.upload_lock(&id);
    let _held = lock.lock().await;
    let held = files.host.store.received(&id);
    if offset != held {
        return with_offset(StatusCode::CONFLICT, held);
    }
    let room = files.host.config.chunk_bytes.min(file.byte_count.saturating_sub(offset));
    let length = headers.get(axum::http::header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<u64>().ok());
    if length.is_some_and(|length| length > room) {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    let Ok(_reading) = chunks_at_once().acquire().await else { return StatusCode::SERVICE_UNAVAILABLE.into_response() };
    // Longer than it said, or than there is room for, or broken off: nothing is taken.
    let Ok(body) = axum::body::to_bytes(body, room as usize).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let writer = state.clone();
    let outcome = tokio::task::spawn_blocking(move || writer.community.files.as_ref().expect("checked").host.put_chunk(&id, offset, &body, wyvrn_service::now())).await;
    match outcome {
        Ok(Ok(held)) => with_offset(StatusCode::NO_CONTENT, held),
        Ok(Err(Put::WrongOffset(held))) => with_offset(StatusCode::CONFLICT, held),
        Ok(Err(Put::TooLong)) => StatusCode::PAYLOAD_TOO_LARGE.into_response(),
        Ok(Err(Put::Fetch(error))) => fetch_response(error),
        Err(error) => {
            tracing::error!(%error, "a chunk couldn't be written");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// `GET`/`HEAD /f/<id>`: a stored file, whole or by `Range`, from disk or its
/// bucket (wyvrn-files' serve.rs).
pub async fn fetch(State(state): State<Arc<AppState>>, Path(id): Path<String>, request: Request) -> Response {
    let Some(files) = &state.community.files else { return StatusCode::NOT_FOUND.into_response() };
    let file = match files.host.stored(&id, wyvrn_service::now()) {
        Ok(file) => file,
        Err(error) => return fetch_response(error),
    };
    // Sandboxed, as the files service's own: these are served from the web view's
    // origin (a shared host's, for every Storm on it), so a file must never be
    // taken for one of its pages or scripts (security review 2026-12, STORM-16;
    // its media type is held to pictures, sounds and videos by `served_type`).
    wyvrn_files::serve::stored_file(&files.host.store, &file, request, wyvrn_files::serve::Answering { sandbox: true }).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A post's `extra` carrying `link` as its first file, unsealed.
    fn post_with(link: &str) -> Value {
        json!({
            "media": [{ "attachment": "a1" }],
            "attachments": [{ "id": "a1", "media_type": "text/plain", "filename": "note.txt", "data": { "links": [link] } }],
        })
    }

    /// Kept in a real bucket (WYVRN_TEST_BUCKET, as wyvrn-files' tests/bucket.rs):
    /// a file kept here goes to it, and is read from it for the web view and
    /// for Discord, now and later alike.
    #[tokio::test]
    async fn a_file_kept_here_goes_to_the_bucket_and_is_still_carried() {
        let Ok(endpoint) = std::env::var("WYVRN_TEST_BUCKET") else {
            eprintln!("skipped: set WYVRN_TEST_BUCKET (and _KEY, _SECRET) to a bucket service to run this");
            return;
        };
        let dir = std::env::temp_dir().join(format!("wyvrn-community-files-{}", uuid::Uuid::new_v4()));
        let bucket = wyvrn_files::bucket::BucketConfig {
            endpoint,
            name: "wyvrn-files-test".into(),
            region: "us-east-1".into(),
            prefix: format!("community-test-{}", uuid::Uuid::new_v4()),
            path_style: true,
            downloads: Default::default(),
            link_seconds: 120,
            key: std::env::var("WYVRN_TEST_BUCKET_KEY").unwrap(),
            secret: std::env::var("WYVRN_TEST_BUCKET_SECRET").unwrap(),
            key_env: None,
            secret_env: None,
            public_only: false,
        };
        let config = FilesConfig { dir: dir.clone(), bucket: Some(bucket), ..Default::default() };
        let files = Files::open(&config, &wyvrn_service::db::Location::Sqlite(dir.join("files.sqlite")), "https://community.example/").unwrap();
        let (id, url, _) = files.keep_bytes("did:example:webhook", "note.txt", "text/plain", b"kept in a bucket", 1).unwrap();
        assert_eq!(files.host.store.file(&id).unwrap().unwrap().place, "spool");
        wyvrn_files::serve::tend(&files.host.store).await;
        assert!(files.host.store.file(&id).unwrap().unwrap().place.starts_with("bucket:"));
        assert!(!files.host.store.path(&id).exists());
        let post = post_with(&url);
        assert!(matches!(files.carried(&post, 0, 1000).await, Carried::Opened { bytes, .. } if bytes == b"kept in a bucket"));
        assert!(matches!(files.carried_now(&post, 0, 1000), Carried::Opened { bytes, .. } if bytes == b"kept in a bucket"));
        files.host.store.bucket().unwrap().delete_all().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
