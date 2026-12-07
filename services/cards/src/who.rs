//! Who a link is to.

use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::time::Duration;

use base64::Engine;
use serde_json::Value;
use wyvrn_hosted_did::read::{self, Files, Step};
use wyvrn_hosted_did::urls::Location;
use wyvrn_hosted_did::{Image, Standing};

use crate::config::Config;

/// Something said of an address beside its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    Official,
    /// Its history verified: a `did:webvh`.
    Verified,
    /// A bare `did:web`: whatever its host says today.
    HostsWord,
    Ended,
}

/// What a card shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Who {
    /// The DID the link names.
    pub did: String,
    /// What it is, in words that can't be made up: `alice via id.example` for an
    /// address, `Contact invite` for an invite.
    pub label: String,
    /// The rest is its own word.
    pub name: Option<String>,
    pub description: Option<String>,
    /// Pictures, each a `data:` URL of a bitmap.
    pub picture: Option<String>,
    pub banner: Option<String>,
    pub background: Option<String>,
    pub marks: Vec<Mark>,
}

impl Who {
    /// What to call it: its name, or failing that what it is.
    pub fn title(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.label)
    }

    /// A short mark of everything its card shows: the same while the card would be
    /// drawn the same, and another once anything on it changes.
    pub fn version(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        for part in [Some(&self.did), Some(&self.label), self.name.as_ref(), self.description.as_ref(), self.picture.as_ref(), self.banner.as_ref(), self.background.as_ref()] {
            // Each part's length first, so that no two lists of parts run together the same.
            let part = part.map(String::as_str).unwrap_or_default();
            hash.update((part.len() as u64).to_be_bytes());
            hash.update(part.as_bytes());
        }
        hash.update(format!("{:?}", self.marks).as_bytes());
        hash.finalize().iter().take(6).map(|byte| format!("{byte:02x}")).collect()
    }
}

/// A `data:` URL that is a bitmap and nothing else: what may be put in a card.
/// Never SVG, which is a document that can carry more than a picture.
pub fn bitmap(url: &str) -> Option<String> {
    let rest = url.strip_prefix("data:")?;
    let (media_type, data) = rest.split_once(";base64,")?;
    let media_type = media_type.to_ascii_lowercase();
    if !matches!(media_type.as_str(), "image/png" | "image/jpeg" | "image/webp" | "image/gif") {
        return None;
    }
    // Re-encoded: what goes into the card is known to be base64 and nothing more.
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data.trim_end_matches('='))
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(data.trim_end_matches('=')))
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(data.trim_end_matches('=')))
        .ok()?;
    (!bytes.is_empty() && bytes.len() <= MAX_PICTURE_BYTES && small_enough(&bytes))
        .then(|| format!("data:{media_type};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes)))
}

/// The most a picture in a card may be: a Storm's own picture may be up to 1 MB.
pub const MAX_PICTURE_BYTES: usize = 1024 * 1024;

/// The widest or tallest picture put in a card. A few kilobytes can declare a
/// picture of 16384 x 16384, which the renderer would decode into a gigabyte or
/// more (security review 2026-12, SVC-2); a card draws none bigger than 1200 px.
pub const MAX_PICTURE_SIDE: u32 = 2048;

/// Whether a picture's header gives a size, and it is no more than
/// [`MAX_PICTURE_SIDE`] either way. Read from the bytes, whatever the sender said
/// they were: PNG, JPEG, WebP or GIF. A picture whose size can't be read isn't used.
pub fn small_enough(bytes: &[u8]) -> bool {
    dimensions(bytes).is_some_and(|(width, height)| width > 0 && height > 0 && width <= MAX_PICTURE_SIDE && height <= MAX_PICTURE_SIDE)
}

/// A picture's width and height, from its header.
fn dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let be16 = |at: usize| Some(u16::from_be_bytes(bytes.get(at..at + 2)?.try_into().ok()?) as u32);
    let le16 = |at: usize| Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?) as u32);
    let le24 = |at: usize| Some(u32::from_le_bytes([*bytes.get(at)?, *bytes.get(at + 1)?, *bytes.get(at + 2)?, 0]));
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") && bytes.get(12..16) == Some(b"IHDR") {
        let be32 = |at: usize| Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
        return Some((be32(16)?, be32(20)?));
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some((le16(6)?, le16(8)?));
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        return match bytes.get(12..16)? {
            b"VP8 " => Some((le16(26)? & 0x3fff, le16(28)? & 0x3fff)),
            b"VP8L" => {
                let bits = u32::from_le_bytes(bytes.get(21..25)?.try_into().ok()?);
                Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
            }
            b"VP8X" => Some((le24(24)? + 1, le24(27)? + 1)),
            _ => None,
        };
    }
    if bytes.starts_with(&[0xff, 0xd8]) {
        // The first start-of-frame marker gives the size; every marker before it says
        // how long it is.
        let mut at = 2;
        while at + 4 <= bytes.len() {
            if bytes[at] != 0xff {
                return None;
            }
            let marker = bytes[at + 1];
            if marker == 0xff {
                at += 1;
                continue;
            }
            let length = be16(at + 2)? as usize;
            if (0xc0..=0xcf).contains(&marker) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
                return Some((be16(at + 7)?, be16(at + 5)?));
            }
            at += 2 + length;
        }
    }
    None
}

/// A profile's picture, for a card: one that is right there, or one at an
/// `https:` address whose bytes are the SHA-256 the profile names (a Storm's
/// whois names its picture by link since its pictures grew to 1 MB, and its card
/// showed a pattern instead, 2026-12-05). Fetched as a DID's files are: public
/// hosts only, no redirects, a few seconds at most.
async fn picture(image: &Option<Image>, fetch: &dyn Fetch) -> Option<String> {
    let image = image.as_ref()?;
    if image.is_inline() {
        return bitmap(&image.url);
    }
    let wanted = image.sha256.as_deref()?;
    if !image.url.starts_with("https://") {
        return None;
    }
    let bytes = fetch.picture(&image.url).await.ok()??;
    if !matches_sha256(&bytes, wanted) {
        return None;
    }
    bitmap(&format!("data:{};base64,{}", sniffed(&bytes)?, base64::engine::general_purpose::STANDARD.encode(&bytes)))
}

fn matches_sha256(bytes: &[u8], wanted: &str) -> bool {
    use sha2::{Digest, Sha256};
    let got: String = Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect();
    got.eq_ignore_ascii_case(wanted)
}

/// What kind of bitmap `bytes` are, by their first bytes rather than by anyone's word.
fn sniffed(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [0xFF, 0xD8, 0xFF, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("image/webp"),
        _ => None,
    }
}

/// Whether `did` is a `did:web` or `did:webvh` as an app would take one: nothing in
/// it but what such a DID is made of.
pub fn is_address(did: &str) -> bool {
    let ok = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '%');
    did.len() <= 300 && did.chars().all(ok) && Location::of(did).is_some_and(|place| !place.host.contains('%'))
}

/// `alice via id.example`: an address as it is written for a person.
pub fn written(did: &str) -> String {
    match Location::of(did) {
        Some(place) if !place.path.is_empty() => format!("{} via {}", place.path.join(" / "), place.host),
        Some(place) => place.host,
        None => did.to_string(),
    }
}

/// What a [`Fetch`] gives in time: what is there, `None` if nothing is (404).
pub type Fetching<'a, T> = Pin<Box<dyn Future<Output = Result<Option<T>, String>> + Send + 'a>>;

/// Getting a DID's files: the only part that touches a network.
pub trait Fetch: Send + Sync {
    /// The text at `url`, or `None` if there is nothing there (404).
    fn get<'a>(&'a self, url: &'a str) -> Pin<Box<dyn Future<Output = Result<Option<String>, String>> + Send + 'a>>;

    /// The bytes of the picture at `url`, at most [`MAX_PICTURE_BYTES`], or `None`
    /// if there is nothing there. Fetches nothing unless the fetcher says how.
    fn picture<'a>(&'a self, url: &'a str) -> Fetching<'a, Vec<u8>> {
        let _ = url;
        Box::pin(async { Ok(None) })
    }
}

/// A DID's document, its log and its whois, and room to spare. More asks than
/// this is a reader going round in circles.
const MAX_FILES: usize = 8;

/// Looks an address up, as an app does before adding it: resolved, its history
/// verified where it has one, and its profile checked against it.
pub async fn of_address(did: &str, fetch: &dyn Fetch, config: &Config) -> Result<Who, String> {
    if !is_address(did) {
        return Err(format!("{did} is not a public address"));
    }
    let mut files = Files::new();
    let found = loop {
        match read::read(did, &files).await {
            Step::Done(found) => break found,
            Step::Failed(why) => return Err(why),
            // Only ever a file of the DID's own, at its own host, over HTTPS.
            Step::Need(url) if url.starts_with("https://") && !files.contains_key(&url) && files.len() < MAX_FILES => {
                let file = fetch.get(&url).await?;
                files.insert(url, file);
            }
            Step::Need(_) => return Err("the address could not be read".to_string()),
        }
    };
    let resolved = &found.resolved;
    let place = Location::of(&resolved.did);
    let verified = resolved.standing == Standing::Verified;
    let official = place.as_ref().is_some_and(|place| {
        let host = place.host.to_lowercase();
        if place.path.is_empty() {
            config.official_domains.contains(&host)
        } else {
            verified && host == config.did_host && place.path.first().is_some_and(|first| first == "official") && place.path.len() > 1
        }
    });
    let mut marks = Vec::new();
    if official {
        marks.push(Mark::Official);
    }
    marks.push(if verified { Mark::Verified } else { Mark::HostsWord });
    if resolved.deactivated {
        marks.push(Mark::Ended);
    }
    let profile = found.profile.as_ref();
    Ok(Who {
        did: did.to_string(),
        label: written(&resolved.did),
        name: profile.and_then(|profile| profile.name.clone()),
        description: profile.and_then(|profile| profile.description.clone()),
        picture: match profile {
            Some(profile) => picture(&profile.image, fetch).await,
            None => None,
        },
        banner: match profile {
            Some(profile) => picture(&profile.banner, fetch).await,
            None => None,
        },
        background: match profile {
            Some(profile) => picture(&profile.background, fetch).await,
            None => None,
        },
        marks,
    })
}

const INVITATION: &str = "https://didcomm.org/out-of-band/2.0/invitation";
const PROFILE: &str = "https://didcomm.org/user-profile/1.0/profile";
const CONTACT_GOAL: &str = "app.wyvrn.contact";
/** A contact invite from one of the account's devices (multi-device/1.0). */
const CONTACT_VIA_DEVICE_GOAL: &str = "app.wyvrn.contact.device";

fn text(value: &Value, limit: usize) -> Option<String> {
    value.as_str().map(|s| s.trim().chars().take(limit).collect::<String>()).filter(|s| !s.is_empty())
}

/// Reads a contact invite (an out-of-band/2.0 invitation, as a link carries it in
/// `_oob`) for what it shows: who it is from, and the profile riding along.
/// Nothing in an invite is signed, so none of it is marked as anything.
pub fn of_invite(oob: &str) -> Option<Who> {
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let bytes = b64.decode(oob.trim_end_matches('=')).or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(oob.trim_end_matches('='))).ok()?;
    let invitation: Value = serde_json::from_slice(&bytes).ok()?;
    if invitation["type"] != INVITATION || (invitation["body"]["goal_code"] != CONTACT_GOAL && invitation["body"]["goal_code"] != CONTACT_VIA_DEVICE_GOAL) {
        return None;
    }
    let did = invitation["from"].as_str().filter(|did| did.len() <= 4000 && did.starts_with("did:") && !did.contains(char::is_whitespace))?;
    let attached = invitation["attachments"].as_array().into_iter().flatten().map(|attachment| &attachment["data"]["json"]).find(|message| message["type"] == PROFILE);
    let profile = attached.map(|message| &message["body"]["profile"]);
    let picture = attached.and_then(|message| {
        let reference = message["body"]["profile"]["displayPicture"].as_str()?.rsplit('#').next()?;
        let attachment = message["attachments"].as_array()?.iter().find(|attachment| attachment["id"] == reference)?;
        bitmap(&format!("data:{};base64,{}", attachment["media_type"].as_str()?, attachment["data"]["base64"].as_str()?.replace('-', "+").replace('_', "/")))
    });
    Some(Who {
        did: did.to_string(),
        label: "Contact invite".to_string(),
        name: profile.and_then(|profile| text(&profile["displayName"], 80)),
        description: profile.and_then(|profile| text(&profile["description"], 300)),
        picture,
        banner: None,
        background: None,
        marks: Vec::new(),
    })
}

/// Whether an address is one out on the internet: not this machine, not the
/// network it is on, nothing set aside for anything else (the shared guard's rule).
pub use wyvrn_service::guard::is_public;

/// Names looked up, less every address that isn't out on the internet: a DID names
/// any host it likes, and this service is not a way to reach what is beside it.
struct PublicOnly;

impl reqwest::dns::Resolve for PublicOnly {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let found = tokio::net::lookup_host((name.as_str(), 0)).await?;
            let public: Vec<std::net::SocketAddr> = found.filter(|address| is_public(address.ip())).collect();
            if public.is_empty() {
                return Err(format!("{} is not a public host", name.as_str()).into());
            }
            Ok(Box::new(public.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// A DID's file is small. Anything past this isn't one.
const MAX_FILE_BYTES: usize = 512 * 1024;

/// Fetching over HTTPS, from public hosts only.
pub struct Https(reqwest::Client);

impl Https {
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self(
            reqwest::Client::builder()
                .user_agent("wyvrn-cards/1.0 (+https://wyvrn.app)")
                .https_only(true)
                // A DID's files are where its DID says, not where that place points.
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(6))
                .dns_resolver(std::sync::Arc::new(PublicOnly))
                .build()?,
        ))
    }

    /// What is at `url`, at most `most` bytes; `None` for a 404.
    async fn bytes(&self, url: &str, most: usize) -> Result<Option<Vec<u8>>, String> {
        let parsed = reqwest::Url::parse(url).map_err(|e| e.to_string())?;
        // A host written as an address never goes through the lookup above.
        let host = parsed.host_str().unwrap_or_default().trim_matches(['[', ']']);
        if host.parse::<IpAddr>().is_ok() || host.eq_ignore_ascii_case("localhost") {
            return Err(format!("{host} is not a public host"));
        }
        let mut response = self.0.get(parsed.clone()).send().await.map_err(|e| format!("couldn't reach {host}: {e}"))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(format!("couldn't reach {host} ({})", response.status()));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
            bytes.extend_from_slice(&chunk);
            if bytes.len() > most {
                return Err(format!("{host} answered with more than was asked for"));
            }
        }
        Ok(Some(bytes))
    }
}

impl Fetch for Https {
    fn get<'a>(&'a self, url: &'a str) -> Pin<Box<dyn Future<Output = Result<Option<String>, String>> + Send + 'a>> {
        Box::pin(async move {
            match self.bytes(url, MAX_FILE_BYTES).await? {
                Some(bytes) => String::from_utf8(bytes).map(Some).map_err(|_| format!("{url} is not text")),
                None => Ok(None),
            }
        })
    }

    fn picture<'a>(&'a self, url: &'a str) -> Fetching<'a, Vec<u8>> {
        Box::pin(self.bytes(url, MAX_PICTURE_BYTES))
    }
}

#[cfg(test)]
mod tests {

    /// A PNG of this size, as far as its header says.
    fn png_of(width: u32, height: u32) -> String {
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        bytes.extend(width.to_be_bytes());
        bytes.extend(height.to_be_bytes());
        bytes.extend([8, 6, 0, 0, 0]);
        format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes))
    }

    #[test]
    fn a_picture_bigger_than_a_card_could_use_is_left_out_unread() {
        use base64::Engine;
        let data = |bytes: &[u8], kind: &str| format!("data:image/{kind};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes));
        assert!(bitmap(&png_of(2048, 2048)).is_some());
        assert_eq!(bitmap(&png_of(2049, 100)), None);
        assert_eq!(bitmap(&png_of(16383, 16383)), None);
        assert_eq!(bitmap(&png_of(64, 40000)), None);
        // A lossless WebP declaring 16383 x 16383 in a few bytes.
        let mut webp = b"RIFF\0\0\0\0WEBPVP8L\0\0\0\0\x2f".to_vec();
        webp.extend((16382u32 | (16382u32 << 14)).to_le_bytes());
        assert_eq!(bitmap(&data(&webp, "webp")), None);
        let mut small = b"RIFF\0\0\0\0WEBPVP8L\0\0\0\0\x2f".to_vec();
        small.extend((99u32 | (99u32 << 14)).to_le_bytes());
        assert!(bitmap(&data(&small, "webp")).is_some());
        // A JPEG's size is in its start-of-frame, after whatever comes first.
        let jpeg = |height: u16, width: u16| {
            let mut bytes = vec![0xff, 0xd8, 0xff, 0xe0, 0, 4, 0, 0, 0xff, 0xc0, 0, 11, 8];
            bytes.extend(height.to_be_bytes());
            bytes.extend(width.to_be_bytes());
            bytes
        };
        assert!(bitmap(&data(&jpeg(600, 800), "jpeg")).is_some());
        assert_eq!(bitmap(&data(&jpeg(16384, 16384), "jpeg")), None);
        // Bytes with no size to read aren't put in a card.
        assert_eq!(bitmap("data:image/png;base64,iVBORw0KGgo="), None);
    }

    #[test]
    fn a_card_s_version_follows_what_it_shows() {
        let who = Who { did: "did:web:id.example:alice".into(), label: "alice via id.example".into(), name: Some("Alice".into()), description: None, picture: None, banner: None, background: None, marks: vec![] };
        assert_eq!(who.version(), who.clone().version());
        assert_eq!(who.version().len(), 12);
        let with_banner = Who { banner: Some("data:image/png;base64,AAAA".into()), ..who.clone() };
        assert_ne!(who.version(), with_banner.version());
        // Parts don't run into one another: a name moved into the description is a change.
        let moved = Who { name: None, description: Some("Alice".into()), ..who.clone() };
        assert_ne!(who.version(), moved.version());
    }
    use super::*;
    use serde_json::json;

    /// Pictures by address, and how many were asked for.
    struct Pictures(std::collections::HashMap<String, Vec<u8>>, std::sync::atomic::AtomicUsize);

    impl Fetch for Pictures {
        fn get<'a>(&'a self, _url: &'a str) -> Pin<Box<dyn Future<Output = Result<Option<String>, String>> + Send + 'a>> {
            Box::pin(async { Ok(None) })
        }
        fn picture<'a>(&'a self, url: &'a str) -> Fetching<'a, Vec<u8>> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move { Ok(self.0.get(url).cloned()) })
        }
    }

    fn linked(url: &str, sha256: Option<&str>) -> Option<Image> {
        Some(Image { url: url.into(), media_type: Some("image/png".into()), width: None, height: None, sha256: sha256.map(str::to_string) })
    }

    #[tokio::test]
    async fn a_linked_picture_is_shown_only_as_its_profile_hashed_it() {
        use sha2::{Digest, Sha256};
        let gif = b"GIF89a\x01\x00\x01\x00\x00\x00\x00;".to_vec();
        let hash: String = Sha256::digest(&gif).iter().map(|b| format!("{b:02x}")).collect();
        let at = "https://storm.example/profile-picture/x";
        let fetch = Pictures(std::collections::HashMap::from([(at.to_string(), gif.clone())]), Default::default());
        let shown = picture(&linked(at, Some(&hash)), &fetch).await.expect("the picture");
        // Its kind from its bytes, not from the profile's word (it said PNG).
        assert_eq!(shown, format!("data:image/gif;base64,{}", base64::engine::general_purpose::STANDARD.encode(&gif)));
        assert_eq!(picture(&linked(at, Some(&"0".repeat(64))), &fetch).await, None, "other bytes than were hashed");
        assert_eq!(picture(&linked("https://storm.example/gone", Some(&hash)), &fetch).await, None);
        let asked = fetch.1.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(picture(&linked(at, None), &fetch).await, None, "no hash, nothing to check");
        assert_eq!(picture(&linked("http://storm.example/profile-picture/x", Some(&hash)), &fetch).await, None);
        assert_eq!(fetch.1.load(std::sync::atomic::Ordering::SeqCst), asked, "neither was fetched");
        // An inline one is never fetched.
        let inline = Some(Image { url: "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==".into(), media_type: None, width: None, height: None, sha256: None });
        assert!(picture(&inline, &fetch).await.is_some());
        assert_eq!(fetch.1.load(std::sync::atomic::Ordering::SeqCst), asked);
    }

    #[test]
    fn a_picture_s_kind_is_read_from_its_bytes() {
        assert_eq!(sniffed(b"\x89PNG\r\n"), Some("image/png"));
        assert_eq!(sniffed(b"\xFF\xD8\xFF\xE0"), Some("image/jpeg"));
        assert_eq!(sniffed(b"GIF89a"), Some("image/gif"));
        assert_eq!(sniffed(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniffed(b"<svg/>"), None);
    }

    #[test]
    fn an_address_is_only_what_one_is_made_of() {
        assert!(is_address("did:web:id.wyvrn.app:frostyfrog"));
        assert!(is_address("did:webvh:QmRa6b5q:id.wyvrn.app:official:news"));
        assert!(is_address("did:web:localhost%3A8081:alice"));
        assert!(!is_address("did:peer:4zQm"));
        assert!(!is_address("did:web:id.wyvrn.app:<script>"));
        assert!(!is_address("did:web:id.wyvrn.app/..%2f"));
    }

    #[test]
    fn an_address_is_written_as_a_name_via_a_host() {
        assert_eq!(written("did:web:id.wyvrn.app:frostyfrog"), "frostyfrog via id.wyvrn.app");
        assert_eq!(written("did:webvh:Qm:id.wyvrn.app:official:news"), "official / news via id.wyvrn.app");
        assert_eq!(written("did:web:announce.wyvrn.app"), "announce.wyvrn.app");
    }

    #[test]
    fn only_a_bitmap_goes_into_a_card() {
        assert!(bitmap(&png_of(64, 64)).is_some());
        assert_eq!(bitmap("data:image/svg+xml;base64,PHN2Zy8+"), None);
        assert_eq!(bitmap("https://example.com/a.png"), None);
        assert_eq!(bitmap("data:image/png;base64,\"/><script>"), None);
    }

    #[test]
    fn an_invite_is_read_for_who_it_is_from() {
        let invitation = json!({
            "type": INVITATION, "id": "1", "from": "did:peer:4zQmExample",
            "body": { "goal_code": CONTACT_GOAL },
            "attachments": [{ "id": "profile", "data": { "json": {
                "type": PROFILE,
                "body": { "profile": { "displayName": " Alice ", "description": "Hello", "displayPicture": "#pfp" } },
                "attachments": [{ "id": "pfp", "media_type": "image/png", "data": { "base64": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==" } }],
            }}}],
        });
        let oob = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(invitation.to_string());
        let who = of_invite(&oob).unwrap();
        assert_eq!((who.did.as_str(), who.label.as_str(), who.name.as_deref(), who.description.as_deref()), ("did:peer:4zQmExample", "Contact invite", Some("Alice"), Some("Hello")));
        assert!(who.picture.unwrap().starts_with("data:image/png;base64,"));
        assert!(who.marks.is_empty());

        let other = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json!({ "type": INVITATION, "from": "did:peer:4zQm", "body": { "goal_code": "something.else" } }).to_string());
        assert_eq!(of_invite(&other), None);
        assert_eq!(of_invite("not an invite"), None);
    }

    #[test]
    fn nothing_beside_this_service_is_public() {
        for private in ["127.0.0.1", "10.1.2.3", "192.168.1.1", "172.16.0.9", "169.254.169.254", "100.64.0.1", "0.0.0.0", "::1", "fd00::1", "fe80::1", "::ffff:10.0.0.1"] {
            assert!(!is_public(private.parse().unwrap()), "{private}");
        }
        for public in ["1.1.1.1", "8.8.8.8", "2606:4700:4700::1111"] {
            assert!(is_public(public.parse().unwrap()), "{public}");
        }
    }
}
