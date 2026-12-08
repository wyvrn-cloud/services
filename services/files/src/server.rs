//! The HTTP side: the endpoint `files/1.0` messages come to, where chunks are
//! put, and where stored files are fetched from.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, put},
    Router,
};
use didcomm_agent::{Agent, Features, Identity, Received};
use didcomm_core::resolver::DIDResolver;
use didcomm_crypto_askar::AskarCryptoService;
use serde_json::{json, Value};
use tower_http::cors::CorsLayer;
use wyvrn_service::{
    address,
    http::{internal, receive},
    named, now, Incoming, Service,
};

use crate::config::Config;
use crate::host::{Fetch, Host, Put, Refusal, PIURI};
use crate::policy::{Limits, Policy, Uploader};

const PROFILE: &str = "https://didcomm.org/user-profile/1.0/profile";
const REQUEST_PROFILE: &str = "https://didcomm.org/user-profile/1.0/request-profile";

/// How often what is past its time is removed.
const PRUNE_EVERY: Duration = Duration::from_secs(10 * 60);
/// How often what waits for the bucket is seen to.
const TEND_EVERY: Duration = Duration::from_secs(15);

pub struct AppState {
    pub agent: Agent,
    /// Which DID it speaks as: its address's, once it holds one (wyvrn_service::voice).
    pub voice: wyvrn_service::Voice,
    pub host: Host,
    /// Published at `/.well-known/did.json` when the service itself is a `did:web`.
    pub did_document: Option<address::Published>,
    /// Resolves the DIDs the settings name, and the one a `from_prior` names.
    pub resolver: Box<dyn DIDResolver>,
    /// One chunk at a time per upload: two at once would both see the same
    /// offset and both append.
    uploads: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// The admin pages open now (crate::admin).
    pub admin: wyvrn_service::admin::Admin,
}

impl AppState {
    pub fn new(agent: Agent, host: Host, did_document: Option<address::Published>) -> Self {
        Self { agent, voice: Default::default(), host, did_document, resolver: didcomm_quickstart::default_resolver(), uploads: Default::default(), admin: Default::default() }
    }

    fn upload_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut uploads = self.uploads.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        uploads.retain(|_, lock| Arc::strong_count(lock) > 1);
        uploads.entry(id.to_string()).or_default().clone()
    }
}

/// The agent for `config`: the service's own DID, which uploaders write to.
pub fn build_agent(config: &Config, identity: Identity) -> anyhow::Result<(Agent, Option<address::Published>)> {
    let (agent, document) = address::build_agent(identity, &config.server.public_url, config.server.did_method)?;
    let profile = config.profile.or("FILES", "Files", "Keeps files too big for a message, for the agents it allows, and serves them to anyone with the link.");
    let document = document.map(|document| document.with_profile(&profile)).transpose()?;
    // Its admin pages are workflows, listed to its admins alone (crate::admin).
    let features = Features::standard().with_protocol(PIURI, &["host"]).with_protocol(wyvrn_service::admin::PIURI, &["processor"]);
    Ok((agent.with_features(features), document))
}

/// An uploader's DID change, if `received` announces one that checks out.
async fn rotation(state: &AppState, received: &Received, sender: &str) -> Option<(String, String)> {
    let jwt = received.message["from_prior"].as_str()?;
    match didcomm_core::rotation::verify_from_prior(&AskarCryptoService, state.resolver.as_ref(), jwt).await {
        Ok((prior, new)) if new == sender && prior != new => Some((prior, new)),
        Ok(_) => None,
        Err(error) => {
            tracing::warn!(%sender, %error, "ignoring a from_prior that doesn't check out");
            None
        }
    }
}

/// Whether `sender` (writing with `key`, the one its message was decrypted with)
/// is among `named`: by DID, or by the key of a public address's holder.
async fn among(state: &AppState, named: &[String], sender: &str, key: Option<&str>) -> bool {
    named.iter().any(|did| did == sender) || named::holder_among(state.resolver.as_ref(), named, sender, key).await.is_some()
}

impl AppState {
    /// The rules as they stand: an admin's, or the settings' until one has changed them.
    pub fn policy(&self) -> anyhow::Result<Policy> {
        Ok(self.host.store.policy()?.unwrap_or_else(|| Policy::from_config(&self.host.config)))
    }

    pub async fn is_admin(&self, sender: &str, key: Option<&str>) -> bool {
        among(self, &self.host.config.admins, sender, key).await
    }
}

/// What may come of a message from someone, before what it asks is looked at.
enum Access {
    /// An uploader, with what they may do.
    Uploader(Limits),
    Refused(Refusal),
    /// Would be let in, but the service has no profile for them and wants one.
    Anonymous,
}

/// Whether `sender` may put files here, as the rules stand at `now`: an admin; an
/// uploader the settings name or the service knows and hasn't blocked; or, with
/// sign-up open and not locked down, anyone, who becomes an uploader by asking.
async fn access(state: &AppState, sender: &str, key: Option<&str>, now: i64) -> anyhow::Result<Access> {
    let policy = state.policy()?;
    let admin = state.is_admin(sender, key).await;
    let known = state.host.store.uploader(sender)?;
    if known.as_ref().is_some_and(|uploader| uploader.blocked) && !admin {
        return Ok(Access::Refused(Refusal::not_allowed()));
    }
    let in_settings = among(state, &state.host.config.uploaders, sender, key).await;
    if !admin && known.is_none() && !in_settings {
        if policy.locked && policy.open {
            return Ok(Access::Refused(Refusal::closed()));
        }
        if !policy.open || policy.locked {
            return Ok(Access::Refused(Refusal::not_allowed()));
        }
    }
    if policy.require_profile && !admin && known.as_ref().and_then(|uploader| uploader.name.as_ref()).is_none() {
        return Ok(Access::Anonymous);
    }
    if known.is_none() {
        let source = if admin { "admin" } else if in_settings { "settings" } else { "signup" };
        state.host.store.put_uploader(&Uploader { did: sender.to_string(), source: source.to_string(), name: None, limits: None, blocked: false, added: now })?;
        tracing::info!(uploader = %sender, source, "a new uploader");
    }
    Ok(Access::Uploader(policy.limits_for(admin, known.and_then(|uploader| uploader.limits))))
}

/// Keeps the name a profile gives, for an uploader, or for someone who could
/// become one: what tells an anonymous uploader from one with a name.
async fn take_profile(state: &AppState, received: &Received, sender: &str, key: Option<&str>, now: i64) -> anyhow::Result<()> {
    let profile = &received.message["body"]["profile"];
    let Some(name) = profile["displayName"].as_str().map(str::trim).filter(|name| !name.is_empty()) else {
        return Ok(());
    };
    let name: String = name.chars().take(wyvrn_service::profile::MAX_NAME_CHARS).collect();
    let store = &state.host.store;
    let uploader = match store.uploader(sender)? {
        Some(known) => Uploader { name: Some(name), ..known },
        None => {
            let policy = state.policy()?;
            let admin = state.is_admin(sender, key).await;
            let in_settings = among(state, &state.host.config.uploaders, sender, key).await;
            if !admin && !in_settings && (!policy.open || policy.locked) {
                return Ok(());
            }
            let source = if admin { "admin" } else if in_settings { "settings" } else { "signup" };
            Uploader { did: sender.to_string(), source: source.to_string(), name: Some(name), limits: None, blocked: false, added: now }
        }
    };
    store.put_uploader(&uploader)
}

/// The service as the shared plumbing sees it: its agent, and what it answers.
pub struct FilesService(pub Arc<AppState>);

impl Service for FilesService {
    fn agent(&self) -> &Agent {
        &self.0.agent
    }

    /// A file is its uploader's, and an uploader is whoever a message can be shown to be from.
    fn requires_authcrypt(&self) -> bool {
        true
    }

    async fn answer(&self, incoming: &Incoming<'_>) -> anyhow::Result<Option<Value>> {
        let received = incoming.received;
        let Some(sender) = received.sender.as_deref() else {
            return Ok(None);
        };
        if let Some((prior, new)) = rotation(&self.0, received, sender).await {
            if self.0.host.store.rotate(&prior, &new)? {
                tracing::info!(%prior, %new, "an uploader changed DID");
            }
        }
        if let Some(reply) = self.0.agent.auto_reply(received) {
            return Ok(Some(reply));
        }
        let key = incoming.sender_key.as_deref();
        if received.message_type() == PROFILE {
            take_profile(&self.0, received, sender, key, now()).await?;
            return Ok(None);
        }
        if received.message_type().starts_with(wyvrn_service::admin::PIURI) {
            let is_admin = self.0.is_admin(sender, key).await;
            return Ok(self.0.admin.handle(self.0.as_ref(), is_admin, sender, &received.message, now()).map(|answer| match answer {
                Ok((kind, body)) => received.reply(&kind, body),
                Err(refusal) => received.reply(&format!("{}/problem-report", wyvrn_service::admin::PIURI), refusal.body()),
            }));
        }
        if !received.message_type().starts_with(PIURI) {
            return Ok(None);
        }
        let answer = match access(&self.0, sender, key, now()).await? {
            Access::Uploader(limits) => self.0.host.handle(sender, &limits, &self.0.policy()?, &received.message, now()),
            Access::Refused(refusal) => Some(Err(refusal)),
            Access::Anonymous => {
                // Asked for, apart from this answer: an app that has user-profile/1.0
                // sends one, and its next try goes through. One that hasn't is refused.
                let ask = json!({ "type": REQUEST_PROFILE, "body": { "query": ["displayName"] } });
                if let Err(error) = self.0.voice.send(&self.0.agent, sender, &ask).await {
                    tracing::debug!(%sender, %error, "couldn't ask an uploader for their profile");
                }
                Some(Err(Refusal::anonymous()))
            }
        };
        Ok(match answer {
            Some(Ok((kind, body))) => Some(received.reply(&format!("{PIURI}/{kind}"), body)),
            Some(Err(refusal)) => {
                tracing::debug!(code = refusal.code, comment = %refusal.comment, "refused");
                Some(received.reply(&format!("{PIURI}/problem-report"), json!({ "code": refusal.code, "comment": refusal.comment, "args": refusal.args })))
            }
            None => None,
        })
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    let chunk_bytes = state.host.config.chunk_bytes as usize;
    Router::new()
        .route("/", get(index).post(|State(state): State<Arc<AppState>>, body: Bytes| receive(Arc::new(FilesService(state)), body)))
        .route("/healthz", get(|| async { "ok" }))
        .merge(address::routes(state.agent.did(), state.did_document.clone()))
        // A chunk is at most chunk_bytes; anything longer is refused before it is read.
        .route("/u/{id}", put(put_chunk).head(upload_standing).layer(DefaultBodyLimit::max(chunk_bytes)))
        .route("/f/{id}", get(fetch).head(fetch))
        // A browser app fetches files, and sends its messages, from another origin.
        .layer(CorsLayer::permissive().expose_headers([header::ETAG, header::CONTENT_DISPOSITION, HeaderName::from_static("upload-offset"), HeaderName::from_static("upload-length")]))
        .with_state(state)
}

async fn index(State(state): State<Arc<AppState>>) -> String {
    format!(
        "This is a Wyvrn files service.\nIts DID: {}\nFiles are put here by talking to it ({PIURI}), and fetched from /f/<id>.\n",
        state.agent.did()
    )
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
        Fetch::Failed(error) => internal(error),
    }
}

/// `HEAD /u/<id>`: where an upload stands.
async fn upload_standing(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match state.host.upload_in_progress(&id, now()) {
        Ok(file) => {
            let mut response = with_offset(StatusCode::OK, state.host.store.received(&id));
            if let Ok(value) = HeaderValue::from_str(&file.byte_count.to_string()) {
                response.headers_mut().insert("upload-length", value);
            }
            response
        }
        Err(error) => fetch_response(error),
    }
}

/// `PUT /u/<id>` with `Upload-Offset`: one chunk, appended if it is the next.
///
/// Nothing of the body is read until it is known to be the next chunk of an
/// upload in progress, and then no more than that upload has room for: a body
/// read first would let anyone hold up to a chunk's worth of memory per request,
/// for any id at all (security review 2026-12 (re-review), SVC-R2).
async fn put_chunk(State(state): State<Arc<AppState>>, Path(id): Path<String>, headers: HeaderMap, body: Body) -> Response {
    let Some(offset) = headers.get("upload-offset").and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<u64>().ok()) else {
        return (StatusCode::BAD_REQUEST, "Upload-Offset is missing or not a number").into_response();
    };
    let file = match state.host.upload_in_progress(&id, now()) {
        Ok(file) => file,
        Err(error) => return fetch_response(error),
    };
    let lock = state.upload_lock(&id);
    let _held = lock.lock().await;
    let held = state.host.store.received(&id);
    if offset != held {
        return with_offset(StatusCode::CONFLICT, held);
    }
    let room = state.host.config.chunk_bytes.min(file.byte_count.saturating_sub(offset));
    let length = headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<u64>().ok());
    if length.is_some_and(|length| length > room) {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    // Longer than it said, or than there is room for, or broken off: nothing is taken.
    let Ok(body) = axum::body::to_bytes(body, room as usize).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    // The append is a write of up to chunk_bytes: off the async threads.
    let outcome = tokio::task::spawn_blocking(move || state.host.put_chunk(&id, offset, &body, now())).await;
    match outcome {
        Ok(Ok(held)) => with_offset(StatusCode::NO_CONTENT, held),
        Ok(Err(Put::WrongOffset(held))) => with_offset(StatusCode::CONFLICT, held),
        Ok(Err(Put::TooLong)) => StatusCode::PAYLOAD_TOO_LARGE.into_response(),
        Ok(Err(Put::Fetch(error))) => fetch_response(error),
        Err(error) => internal(error),
    }
}

/// `GET`/`HEAD /f/<id>`: a stored file, whole or by `Range`, from disk or its
/// bucket (serve.rs).
async fn fetch(State(state): State<Arc<AppState>>, Path(id): Path<String>, request: Request) -> Response {
    let file = match state.host.stored(&id, now()) {
        Ok(file) => file,
        Err(error) => return fetch_response(error),
    };
    crate::serve::stored_file(&state.host.store, &file, request, crate::serve::Answering { sandbox: true }).await
}

/// Removes what is past its time, now and then.
pub async fn run_pruning(state: Arc<AppState>) {
    loop {
        match state.host.store.prune(now()) {
            Ok(0) => {}
            Ok(gone) => tracing::info!(gone, "removed files past their time"),
            Err(error) => tracing::warn!(%error, "pruning failed"),
        }
        tokio::time::sleep(PRUNE_EVERY).await;
    }
}

/// With a bucket: moves what waits on disk to it, and has it remove what was
/// deleted, every `TEND_EVERY`.
pub async fn run_tending(state: Arc<AppState>) {
    loop {
        crate::serve::tend(&state.host.store).await;
        tokio::time::sleep(TEND_EVERY).await;
    }
}
