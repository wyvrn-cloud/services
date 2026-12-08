//! The community's own sticker and custom-emoji packs (community/1.0's "Files,
//! stickers and the community's own emoji"): wyvrn-stickers' processor inside the
//! community service, made and changed through its workflows by members holding
//! `manage_expressions`, served at `/s/<name>`. The packs are the community's, not
//! whoever made them: the processor is told every maker is the community itself,
//! so any of them may change any pack -- and only one pack is being made at a time.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::Value;
use wyvrn_stickers::config::ServiceConfig;
use wyvrn_stickers::processor::Processor;
use wyvrn_stickers::store::{draft_scope, pack_scope, Store};
use wyvrn_stickers::templates::{EDIT_PACK, NEW_EMOJI_PACK, NEW_STICKER_PACK};

use crate::config::CommunityConfig;
use crate::server::AppState;

pub struct Expressions {
    pub processor: Processor,
}

impl Expressions {
    /// Packs kept at `location`, served under `public_url`'s `s/`, as many and as
    /// full as `community` says (`max_sticker_packs`, `max_stickers_per_pack`,
    /// `max_emoji_packs`, `max_emoji_per_pack`).
    pub fn open(location: &wyvrn_service::db::Location, public_url: &str, community: &CommunityConfig) -> anyhow::Result<Self> {
        Ok(Self::with(Store::open(location)?, public_url, community))
    }

    pub fn scratch(public_url: &str, community: &CommunityConfig) -> anyhow::Result<Self> {
        Ok(Self::with(Store::in_memory()?, public_url, community))
    }

    fn with(store: Store, public_url: &str, community: &CommunityConfig) -> Self {
        let base = format!("{}s/", if public_url.ends_with('/') { public_url.to_string() } else { format!("{public_url}/") });
        // Every pack's maker is the community, so "packs a maker" is the community's packs.
        let limits = ServiceConfig {
            max_packs_per_maker: community.max_sticker_packs,
            max_per_pack: community.max_stickers_per_pack.max(1),
            max_emoji_packs_per_maker: community.max_emoji_packs,
            max_per_emoji_pack: community.max_emoji_per_pack.max(1),
            ..Default::default()
        };
        Self { processor: Processor::new(store, limits, &base) }
    }

    /// Whether a workflow message is about the packs: a start of one of their
    /// templates, or an instance the processor holds.
    pub fn concerns(&self, message: &Value) -> bool {
        let body = &message["body"];
        if message["type"].as_str().is_some_and(|t| t.ends_with("/start") || t.ends_with("/fetch-template")) {
            return body["template_id"].as_str().is_some_and(|id| [NEW_STICKER_PACK, NEW_EMOJI_PACK, EDIT_PACK].contains(&id));
        }
        body["instance_id"].as_str().is_some_and(|id| self.processor.store.instance(id).ok().flatten().is_some())
    }

    /// The community's packs, as `community` lists them: their addresses.
    pub fn packs(&self, owner: &str) -> anyhow::Result<Vec<String>> {
        Ok(self.processor.store.packs(Some(owner))?.into_iter().filter(|pack| !pack.removed).map(|pack| self.processor.link(&pack.name)).collect())
    }

    /// Every pack kept here made `own`'s, the DID the community writes from now:
    /// each was made as the community, but as the DID it had then, so one that
    /// moved (to a server of its own, `did:web:c.example:c:x` to `did:web:x.example`)
    /// listed none of them in `community` and couldn't change them. How many
    /// former DIDs' packs were.
    pub fn adopt(&self, own: &str) -> anyhow::Result<usize> {
        let mut former: Vec<String> = self.processor.store.packs(None)?.into_iter().map(|pack| pack.owner).filter(|owner| owner != own).collect();
        former.sort();
        former.dedup();
        let mut adopted = 0;
        for prior in former {
            if self.processor.store.rotate(&prior, own)? {
                adopted += 1;
            }
        }
        Ok(adopted)
    }
}

fn internal(error: impl std::fmt::Display) -> Response {
    tracing::error!(%error, "a pack couldn't be served");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

fn picture(bytes: Vec<u8>, media_type: &str, cache: &'static str) -> Response {
    let mut response = bytes.into_response();
    let headers = response.headers_mut();
    if let Ok(media_type) = HeaderValue::from_str(media_type) {
        headers.insert(header::CONTENT_TYPE, media_type);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    response
}

/// `GET /s/<name>` or `/s/<name>/pack.json`: a pack, as anyone may fetch it.
pub async fn manifest(State(state): State<Arc<AppState>>, Path(name): Path<String>, request_headers: HeaderMap) -> Response {
    let Some(expressions) = &state.community.expressions else { return StatusCode::NOT_FOUND.into_response() };
    let pack = match expressions.processor.store.pack(&name) {
        Ok(Some(pack)) => pack,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) => return internal(error),
    };
    if pack.removed {
        return StatusCode::GONE.into_response();
    }
    let body = match expressions.processor.manifest(&pack) {
        Ok(manifest) => manifest.to_string(),
        Err(error) => return internal(error),
    };
    let tag = format!("\"{}-{}\"", pack.version, body.len());
    if request_headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()) == Some(tag.as_str()) {
        return StatusCode::NOT_MODIFIED.into_response();
    }
    let mut response = body.into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    if let Ok(tag) = HeaderValue::from_str(&tag) {
        headers.insert(header::ETAG, tag);
    }
    response
}

/// `GET /s/<name>/<file>`: one picture of a pack, kept for good (named for what is in it).
pub async fn pack_file(State(state): State<Arc<AppState>>, Path((name, file)): Path<(String, String)>) -> Response {
    let Some(expressions) = &state.community.expressions else { return StatusCode::NOT_FOUND.into_response() };
    if name == "drafts" {
        return StatusCode::NOT_FOUND.into_response();
    }
    match expressions.processor.store.pack(&name) {
        Ok(Some(pack)) if pack.removed => return StatusCode::GONE.into_response(),
        Ok(Some(_)) => {}
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) => return internal(error),
    }
    match expressions.processor.store.file(&pack_scope(&name), &file) {
        Ok(Some((bytes, media_type))) => picture(bytes, &media_type, "public, max-age=31536000, immutable"),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(error) => internal(error),
    }
}

/// `GET /s/drafts/<instance>/<file>`: a picture of a pack being made, for its maker's app.
pub async fn draft_file(State(state): State<Arc<AppState>>, Path((instance, file)): Path<(String, String)>) -> Response {
    let Some(expressions) = &state.community.expressions else { return StatusCode::NOT_FOUND.into_response() };
    match expressions.processor.store.file(&draft_scope(&instance), &file) {
        Ok(Some((bytes, media_type))) => picture(bytes, &media_type, "private, no-store"),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(error) => internal(error),
    }
}

#[cfg(test)]
mod tests {
    use wyvrn_stickers::store::{Kind, Pack};

    #[test]
    fn a_community_that_moved_keeps_its_packs_under_its_new_did() {
        let expressions = super::Expressions::scratch("https://x.example/", &Default::default()).unwrap();
        let pack = |name: &str, owner: &str| Pack { name: name.into(), kind: Kind::Emoji, title: name.into(), owner: owner.into(), reuse: true, icon: None, version: 1, created: 1, updated: 1, removed: false };
        for (name, owner) in [("emoji", "did:web:c.example:c:x"), ("more", "did:web:c.example:c:x"), ("ours", "did:web:x.example")] {
            assert!(expressions.processor.store.publish(&pack(name, owner), "nothing").unwrap());
        }
        assert_eq!(expressions.packs("did:web:x.example").unwrap(), ["https://x.example/s/ours"]);
        assert_eq!(expressions.adopt("did:web:x.example").unwrap(), 1);
        assert_eq!(expressions.packs("did:web:x.example").unwrap().len(), 3);
        assert_eq!(expressions.adopt("did:web:x.example").unwrap(), 0, "once");
    }
}
