//! The bridge itself: what is said in a paired Discord channel is posted in its
//! Wyvrn channel by the bridge, as a bot member that bridges (community/1.0's
//! "Posts bridged from elsewhere"), under the name and picture of whoever said it;
//! what is posted in the Wyvrn channel is posted in the Discord channel through a
//! webhook of the bridge's, as the member who posted it. Files, edits, deletions,
//! reactions, replies, threads, pings and forum posts follow, as far as each side
//! can show them.
//!
//! Neither side's copies are bridged back: a Wyvrn post the bridge made says so
//! (`bridged`), and a Discord message the bridge made came from one of its
//! webhooks (or is its bot's own).
//!
//! One thing is done at a time ([`Bridge::busy`]), so that a post and its copy
//! are recorded before anything about either comes in.

use std::collections::HashMap;
use std::sync::{Mutex, RwLock};

use didcomm_agent::Agent;
use serde_json::{json, Value};
use wyvrn_service::now;

use crate::discord::{Discord, Outgoing, ADMINISTRATOR, FILES_BOOSTED, FILES_UNBOOSTED, FORUMS, MANAGE_GUILD, MAX_CONTENT, MENTION_EVERYONE, THREADS};
use crate::store::{Copy, Pair, Store};

pub const C: &str = "https://wyvrn.app/community/1.0/";
pub const EDIT: &str = "https://wyvrn.app/message-edits/1.0/edit";
pub const DELETE: &str = "https://wyvrn.app/message-edits/1.0/delete";
pub const REACT: &str = "https://wyvrn.app/message-reactions/1.0/reactions";
pub const PROFILE: &str = "https://didcomm.org/user-profile/1.0/profile";
pub const REQUEST_PROFILE: &str = "https://didcomm.org/user-profile/1.0/request-profile";
/// The most files one post carries, on Wyvrn.
const MAX_FILES: usize = 10;
/// The biggest picture of someone on Discord the bridge brings over.
const MAX_AVATAR: u64 = 2 * 1024 * 1024;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A Discord thread: its parent channel, name, and (in a forum) its tags' ids.
#[derive(Debug, Clone, Default)]
struct Thread {
    parent: String,
    name: String,
    tags: Vec<String>,
}

/// Where a Discord message goes here: the pair, and the thread's first post if it
/// is in one; or, for the first message of a forum post, the post's title and tags.
struct Place {
    pair: Pair,
    root: Option<String>,
    forum_post: Option<(String, Vec<String>)>,
}

pub struct Bridge {
    pub agent: Agent,
    pub store: Store,
    /// Discord, where the bot has a token.
    pub discord: Option<Discord>,
    /// Where Discord serves people's pictures, and its stickers' GIFs (which aren't
    /// at the CDN).
    pub cdn: String,
    pub media: String,
    /// For files, both ways.
    pub http: reqwest::Client,
    /// What the bridge says it is, in a community.
    pub name: String,
    pub description: String,
    /// Its picture there: Discord's logo unless the settings name another.
    pub picture: Option<wyvrn_service::profile::Picture>,
    /// The bot's own user id and application id, once the gateway said.
    pub me: RwLock<Option<String>>,
    pub application: RwLock<Option<String>>,
    /// Each community as it last said it is: its `channels`, `categories`, `roles`
    /// and `files`.
    communities: Mutex<HashMap<String, Value>>,
    /// Members, by community and member id: their name and picture, as asked,
    /// and when (seconds), so a changed one is asked again ([`MEMBER_FRESH`]).
    members: Mutex<HashMap<(String, String), (i64, Value)>>,
    /// Discord threads.
    threads: Mutex<HashMap<String, Thread>>,
    /// Discord servers' roles, and the most a message's files may come to there.
    roles: Mutex<HashMap<String, Vec<Value>>>,
    file_limits: Mutex<HashMap<String, u64>>,
    /// Discord channels as last read (a forum's tags).
    discord_channels: Mutex<HashMap<String, Value>>,
    /// Discord servers' own emoji, as the gateway said them, else asked.
    guild_emoji: Mutex<HashMap<String, Vec<Value>>>,
    /// Members' Discord accounts, by community and member id: the one their linked
    /// accounts name that is in the linked Discord server, if any, and when asked.
    discord_accounts: Mutex<HashMap<MemberKey, Asked<Option<String>>>>,
    /// Each community's custom emoji (from its packs), by shortcode, and when read.
    storm_expressions: Mutex<HashMap<String, Asked<Expressions>>>,
    /// What reaches an address a community or a post names (HOST-4, HOST-R1).
    pub(crate) guarded: crate::files::Guarded,
    pub busy: tokio::sync::Mutex<()>,
}

/// A community's own emoji and stickers, as the bridge writes from them.
#[derive(Clone, Default)]
pub struct Expressions {
    /// Custom emoji as written in a post (`![code](picture)`), by `id:<Discord
    /// id>` (what the import made of the server's own) and `name:<shortcode>`.
    pub emoji: HashMap<String, String>,
    /// Its stickers' entries (with their `pack`), by picture.
    pub stickers: HashMap<String, Value>,
    /// What the server's own stickers became here, by Discord id.
    pub from_discord: HashMap<String, Value>,
}

/// Something asked, and when (seconds).
type Asked<T> = (i64, T);
/// A member, by community and member id.
type MemberKey = (String, String);

/// Someone on Discord as they are shown there: their nickname in the server, else
/// their display name, else their account name.
pub fn shown_name(author: &Value, member: &Value) -> String {
    [&member["nick"], &author["global_name"], &author["username"]]
        .into_iter()
        .find_map(|name| name.as_str().filter(|n| !n.trim().is_empty()))
        .unwrap_or("someone")
        .to_string()
}

/// What a Discord message says, as Wyvrn shows it: people, roles (by `roles`,
/// their names by id), channels and the server's own emoji called by name (`@Ann`,
/// `:wave:`). An emoji the Storm has as one of its own is written as that one
/// (stickers/1.0's custom emoji in text): `emoji` by `id:<Discord id>`, what the
/// import made of the server's own, else by `name:<lower case name>`. Its files
/// and stickers are the caller's.
pub fn render_discord(message: &Value, roles: &HashMap<String, String>, emoji: &HashMap<String, String>) -> String {
    let mentioned: HashMap<&str, String> = message["mentions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|user| Some((user["id"].as_str()?, shown_name(user, &user["member"]))))
        .collect();
    let text = message["content"].as_str().unwrap_or_default();
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        let Some(end) = after.find('>') else {
            out.push_str(after);
            rest = "";
            break;
        };
        let inner = &after[1..end];
        let replaced = if let Some(id) = inner.strip_prefix("@&") {
            id.chars().all(|c| c.is_ascii_digit()).then(|| format!("@{}", roles.get(id).map(String::as_str).unwrap_or("role")))
        } else if let Some(id) = inner.strip_prefix('@') {
            let id = id.trim_start_matches('!');
            id.chars().all(|c| c.is_ascii_digit()).then(|| format!("@{}", mentioned.get(id).cloned().unwrap_or_else(|| "someone".into())))
        } else if let Some(id) = inner.strip_prefix('#') {
            id.chars().all(|c| c.is_ascii_digit()).then(|| "#channel".to_string())
        } else if inner.starts_with(':') || inner.starts_with("a:") {
            let parts: Vec<&str> = inner.trim_start_matches("a:").trim_start_matches(':').splitn(2, ':').collect();
            (parts.len() == 2 && parts[1].chars().all(|c| c.is_ascii_digit())).then(|| {
                match emoji.get(&format!("id:{}", parts[1])).or_else(|| emoji.get(&format!("name:{}", parts[0].to_ascii_lowercase()))) {
                    Some(written) => written.clone(),
                    None => format!(":{}:", parts[0]),
                }
            })
        } else {
            None
        };
        match replaced {
            Some(replaced) => out.push_str(&replaced),
            None => out.push_str(&after[..=end]),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    let out = out.trim();
    match gif_of(message, out) {
        Some(picture) => picture,
        None => out.to_string(),
    }
}

/// Where a Discord message that is only a link to a GIF's page (Discord's GIF
/// picker sends one, at KLIPY) has the GIF itself: the picture Discord's preview
/// of the page found (its `thumbnail` or `image`), where it is at KLIPY's own
/// picture hosts. A message that is only such a picture's address is what Wyvrn's
/// own GIF picker sends, and shown as the GIF. The preview often comes a moment
/// after the message, as a change to it.
pub fn gif_of(message: &Value, text: &str) -> Option<String> {
    if !text.starts_with("https://") || text.contains(char::is_whitespace) {
        return None;
    }
    let embed = message["embeds"].as_array()?.iter().find(|e| matches!(e["type"].as_str(), Some("gifv" | "image")) && e["url"] == text)?;
    [&embed["thumbnail"]["url"], &embed["image"]["url"]].into_iter().filter_map(Value::as_str).find(|picture| is_gif_picture(picture)).map(str::to_string)
}

/// A picture at one of KLIPY's hosts (as wyvrn-chat's GIFs know them).
fn is_gif_picture(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else { return false };
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let path = path.split(['?', '#']).next().unwrap_or_default();
    matches!(host, "static.klipy.com" | "static1.klipy.com" | "static2.klipy.com") && (path.ends_with(".gif") || path.ends_with(".webp")) && !url.contains(char::is_whitespace)
}

/// Where Discord serves a sticker's picture (its `format_type`: PNG and APNG as
/// PNG, GIF at `media`), and what as. None for Lottie, which is no picture.
pub fn sticker_picture(sticker: &Value, cdn: &str, media: &str) -> Option<(String, &'static str, &'static str)> {
    let id = sticker["id"].as_str().filter(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()))?;
    match sticker["format_type"].as_i64()? {
        1 | 2 => Some((format!("{cdn}/stickers/{id}.png"), "image/png", "png")),
        4 => Some((format!("{media}/stickers/{id}.gif"), "image/gif", "gif")),
        _ => None,
    }
}

/// A custom emoji as stickers/1.0 writes one in text: `![shortcode](picture)`,
/// the picture at a pack and named for its hash. Its length in `text`, shortcode
/// and picture.
fn written_emoji(text: &str) -> Option<(usize, &str, &str)> {
    let inner = text.strip_prefix("![")?;
    let close = inner.find("](")?;
    let code = inner[..close].trim_start_matches(':').trim_end_matches(':');
    if !(2..=32).contains(&code.len()) || !code.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    let after = &inner[close + 2..];
    let end = after.find(')')?;
    let picture = &after[..end];
    if !picture.starts_with("https://") || picture.chars().any(|c| c.is_whitespace() || c == '(') {
        return None;
    }
    let file = &picture[picture.rfind('/')? + 1..];
    let (hash, kind) = file.split_once('.')?;
    if hash.len() != 32 || !hash.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()) || !matches!(kind, "png" | "gif" | "webp") {
        return None;
    }
    Some((2 + close + 2 + end + 1, code, picture))
}

/// A Wyvrn post's custom emoji as Discord writes them: the server's own emoji of
/// the same name (`guild_emoji`, Discord's emoji objects), else a link named
/// `:shortcode:` to the picture. On its own the link is left to show the picture
/// under it; among words it isn't, so that a line of them isn't a pile of pictures.
/// Code is left as it is.
pub fn emoji_for_discord(text: &str, guild_emoji: &[Value]) -> String {
    let alone = written_emoji(text.trim()).is_some_and(|(length, _, _)| length == text.trim().len());
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(fence) = rest.strip_prefix("```") {
            let end = fence.find("```").map_or(rest.len(), |at| at + 6);
            out.push_str(&rest[..end]);
            rest = &rest[end..];
        } else if let Some(span) = rest.strip_prefix('`') {
            let end = span.find(['`', '\n']).map_or(rest.len(), |at| at + 2);
            out.push_str(&rest[..end.min(rest.len())]);
            rest = &rest[end.min(rest.len())..];
        } else if let Some((length, code, picture)) = written_emoji(rest) {
            let theirs = guild_emoji.iter().find(|e| e["available"] != false && e["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(code)));
            match theirs.and_then(|e| Some((e["name"].as_str()?, e["id"].as_str()?, e["animated"] == true))) {
                Some((name, id, animated)) => out.push_str(&format!("<{}:{name}:{id}>", if animated { "a" } else { "" })),
                None if alone => out.push_str(&format!("[:{code}:]({picture})")),
                None => out.push_str(&format!("[:{code}:](<{picture}>)")),
            }
            rest = &rest[length..];
        } else {
            let next = rest.char_indices().skip(1).find(|(_, c)| matches!(c, '`' | '!')).map_or(rest.len(), |(at, _)| at);
            out.push_str(&rest[..next]);
            rest = &rest[next..];
        }
    }
    out
}

/// What a Wyvrn post's file is called on Discord, which shows a picture only by
/// its name's ending: its own name, else a sticker's (its file at its pack), else
/// "file"; with an ending for its type where it has none.
pub fn name_on_discord(attachment: &Value, item: &Value) -> String {
    let media_type = attachment["media_type"].as_str().unwrap_or_default();
    let mut name = attachment["filename"]
        .as_str()
        .filter(|n| !n.trim().is_empty())
        .map(str::to_string)
        .or_else(|| item["sticker"]["file"].as_str().filter(|_| item["kind"] == "sticker").map(|_| "sticker".to_string()))
        .unwrap_or_else(|| "file".to_string());
    let ending = match media_type {
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/jpeg" => "jpg",
        "image/avif" => "avif",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "audio/mpeg" => "mp3",
        "audio/ogg" => "ogg",
        _ => "",
    };
    if !ending.is_empty() && !name.rsplit_once('.').is_some_and(|(stem, _)| !stem.is_empty()) {
        name = format!("{name}.{ending}");
    }
    name
}

/// What [`read_pack`] finds: `(shortcode, picture)` per emoji, and
/// `(picture, entry)` per picture.
pub type PackRead = (Vec<(String, String)>, Vec<(String, Value)>);

/// A Storm's pack (stickers/1.0's `pack.json`, from `pack`), as the bridge
/// writes from it: its custom emoji (`(shortcode, picture)`), and each picture's
/// entry as a sticker is sent (with its `pack`).
pub fn read_pack(pack: &str, said: &Value) -> PackRead {
    let (mut emoji, mut entries) = (Vec::new(), Vec::new());
    for entry in said["stickers"].as_array().into_iter().flatten().take(500) {
        let Some(file) = entry["file"].as_str() else { continue };
        let picture = format!("{pack}/{file}");
        // A picture named as a pack's are, at this pack (the same check as an emoji's).
        let written = format!("![ok]({picture})");
        if written_emoji(&written).is_none_or(|(length, _, _)| length != written.len()) {
            continue;
        }
        if said["kind"] == "emoji" {
            if let Some(code) = entry["shortcode"].as_str() {
                let written = format!("![{code}]({picture})");
                if written_emoji(&written).is_some_and(|(length, _, _)| length == written.len()) {
                    emoji.push((code.to_string(), picture.clone()));
                }
            }
        } else {
            let mut sticker = entry.clone();
            sticker["pack"] = json!(pack);
            entries.push((picture, sticker));
        }
    }
    (emoji, entries)
}

/// A Storm's sticker (a pack's entry, with its `pack`) as a post carries one
/// (community/1.0, as wyvrn-chat sends one): a media item of kind `sticker`, and
/// its attachment, the picture by reference at its pack.
pub fn wyvrn_sticker(entry: &Value) -> Option<(Value, Value)> {
    let (pack, file, media_type) = (entry["pack"].as_str()?, entry["file"].as_str()?, entry["media_type"].as_str()?);
    let sha256 = entry["sha256"].as_str().filter(|h| h.len() == 64)?;
    let digest: Vec<u8> = (0..32).map(|i| u8::from_str_radix(&sha256[i * 2..i * 2 + 2], 16).ok()).collect::<Option<_>>()?;
    let mut multihash = vec![0x12, 0x20];
    multihash.extend(digest);
    let id = file.split('.').next()?;
    let mut sticker = json!({ "pack": pack, "id": id, "file": file, "media_type": media_type, "width": entry["width"], "height": entry["height"], "sha256": sha256 });
    if entry["animated"] == true {
        sticker["animated"] = json!(true);
    }
    if let Some(emoji) = entry["emoji"].as_str().filter(|e| !e.is_empty()) {
        sticker["emoji"] = json!(emoji);
    }
    let item = json!({ "attachment": "s", "kind": "sticker", "sticker": sticker });
    let attachment = json!({ "id": "s", "media_type": media_type, "data": { "links": [format!("{pack}/{file}")], "hash": bs58::encode(multihash).into_string() } });
    Some((item, attachment))
}

fn push_line(text: &mut String, line: &str) {
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(line);
}

/// The lines of a copy of a Discord message that the bridge added under what was
/// said (links to its files, its stickers), to keep when it is edited. Only those:
/// a link or an emoji the person wrote, edited away, goes. Discord sends an edit
/// with the message's files and stickers; where it leaves them out, the lines that
/// look like the bridge's are kept, as before.
fn added_lines<'a>(old: &'a str, message: &Value, sticker_lines: &[String], content: &str) -> Vec<&'a str> {
    let said = message["content"].as_str().unwrap_or_default();
    let path = |url: &str| url.split('?').next().unwrap_or_default().to_string();
    let files: Option<Vec<String>> = message["attachments"].as_array().map(|files| files.iter().filter_map(|f| f["url"].as_str()).map(path).collect());
    old.lines()
        .filter(|line| !content.contains(*line) && !said.contains(*line))
        .filter(|line| match (&files, message.get("sticker_items")) {
            (Some(files), _) if line.starts_with("https://") => files.contains(&path(line)),
            (_, Some(_)) if line.starts_with("[sticker: ") || line.starts_with("![") => sticker_lines.iter().any(|s| s == line),
            (None, _) if line.starts_with("https://") => true,
            (_, None) => line.starts_with("[sticker: ") || line.starts_with("!["),
            _ => false,
        })
        .collect()
}

/// The lines the bridge adds under a post's text on Discord: what of it isn't there.
fn footer(unsent_files: usize) -> String {
    match unsent_files {
        0 => String::new(),
        1 => "-# 📎 1 more file on Wyvrn".into(),
        n => format!("-# 📎 {n} more files on Wyvrn"),
    }
}

/// The footer a copy was sent with (kept when its text changes).
fn footer_of(sent: &str) -> String {
    sent.lines().filter(|line| line.starts_with("-# 📎")).collect::<Vec<_>>().join("\n")
}

/// A Wyvrn post's text and `footer` as Discord shows them, cut to its length.
pub fn render_wyvrn(text: &str, footer: &str) -> String {
    let mut text = text.to_string();
    if !footer.is_empty() {
        push_line(&mut text, footer);
    }
    if text.chars().count() > MAX_CONTENT {
        let keep = MAX_CONTENT - 1 - if footer.is_empty() { 0 } else { footer.chars().count() + 1 };
        let mut cut: String = text.chars().take(keep).collect::<String>() + "…";
        if !footer.is_empty() {
            push_line(&mut cut, footer);
        }
        text = cut;
    }
    text
}

/// A Wyvrn poll as a Discord one (Execute Webhook's `poll`). Their votes are
/// counted apart.
pub fn discord_poll(poll: &Value, now: i64) -> Option<Value> {
    let question = poll["question"].as_str()?;
    let answers: Vec<Value> = poll["answers"]
        .as_array()?
        .iter()
        .take(10)
        .filter_map(|answer| {
            let text: String = answer["text"].as_str()?.chars().take(55).collect();
            let mut media = json!({ "text": text });
            if let Some(emoji) = answer["emoji"].as_str().filter(|e| is_unicode_emoji(e)) {
                media["emoji"] = json!({ "name": emoji });
            }
            Some(json!({ "poll_media": media }))
        })
        .collect();
    if answers.len() < 2 {
        return None;
    }
    let hours = ((poll["ends_at"].as_i64().unwrap_or(now + 86_400) - now) as f64 / 3600.0).ceil().clamp(1.0, 768.0) as i64;
    Some(json!({ "question": { "text": question.chars().take(300).collect::<String>() }, "answers": answers, "duration": hours, "allow_multiselect": poll["multiple"] == true }))
}

/// A Discord poll (a message's `poll`) as a Wyvrn post's: its question, its
/// answers (a server's own emoji left off), whether more than one may be chosen,
/// and when it ends, kept within what a community takes (an hour to 32 days from
/// now, with a minute to spare). Votes are counted apart, as the other way.
pub fn wyvrn_poll(poll: &Value, now: i64) -> Option<Value> {
    let question: String = poll["question"]["text"].as_str().map(str::trim).filter(|q| !q.is_empty())?.chars().take(300).collect();
    let answers: Vec<Value> = poll["answers"]
        .as_array()?
        .iter()
        .take(10)
        .enumerate()
        .filter_map(|(n, answer)| {
            let media = &answer["poll_media"];
            let emoji = media["emoji"]["name"].as_str().filter(|e| media["emoji"]["id"].is_null() && is_unicode_emoji(e));
            // An answer may be only an emoji on Discord; here it needs words.
            let text: String = media["text"].as_str().map(str::trim).filter(|t| !t.is_empty()).or(emoji)?.chars().take(55).collect();
            let id = answer["answer_id"].as_i64().map_or_else(|| (n + 1).to_string(), |id| id.to_string());
            let mut entry = json!({ "id": id, "text": text });
            if let Some(emoji) = emoji {
                entry["emoji"] = json!(emoji);
            }
            Some(entry)
        })
        .collect();
    if answers.len() < 2 {
        return None;
    }
    let ends_at = poll["expiry"].as_str().and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok()).map_or(now + 86_400, |at| at.timestamp());
    Some(json!({ "question": question, "answers": answers, "multiple": poll["allow_multiselect"] == true, "ends_at": ends_at.clamp(now + 3600 + 60, now + 32 * 86_400 - 60) }))
}

/// A Unicode emoji, as both sides take it (a server's own emoji, `<:name:id>` on
/// Discord or a pack's on Wyvrn, isn't).
fn is_unicode_emoji(emoji: &str) -> bool {
    !emoji.is_empty() && emoji.chars().count() <= 16 && !emoji.chars().any(|c| c.is_ascii_alphanumeric() || c == ':' || c == '<')
}

/// A name as both sides may write it: Discord's channel names are lower case,
/// with hyphens for spaces.
pub fn same_name(a: &str, b: &str) -> bool {
    let plain = |name: &str| name.trim().to_lowercase().split_whitespace().collect::<Vec<_>>().join("-");
    plain(a) == plain(b)
}

/// Whether a Wyvrn channel and a Discord one may be paired: text with text (or
/// announcement), forum with forum (or media).
pub fn fits(wyvrn: &Value, discord: &Value) -> bool {
    let kind = wyvrn["kind"].as_str().unwrap_or("text");
    let Some(discord_kind) = discord["type"].as_i64() else { return false };
    if wyvrn["closed"] == true || !wyvrn["voice"].is_null() {
        return false;
    }
    match kind {
        "text" => matches!(discord_kind, 0 | 5),
        "forum" | "gallery" => FORUMS.contains(&discord_kind),
        _ => false,
    }
}

/// What someone on Discord may do anywhere in the server, from their roles.
fn server_permissions(guild: &str, member_roles: &[&str], roles: &[Value]) -> u64 {
    roles
        .iter()
        .filter(|role| role["id"].as_str().is_some_and(|id| id == guild || member_roles.contains(&id)))
        .filter_map(|role| role["permissions"].as_str().and_then(|p| p.parse::<u64>().ok()))
        .fold(0, |all, p| all | p)
}

/// The bridge's own picture: Discord's logo (simple-icons, CC0), white on
/// Discord's blurple, so that it stands out among a community's members.
pub fn default_picture() -> wyvrn_service::profile::Picture {
    use base64::Engine;
    wyvrn_service::profile::Picture { media_type: "image/png".into(), base64: base64::engine::general_purpose::STANDARD.encode(include_bytes!("../assets/discord-bridge.png")) }
}

impl Bridge {
    pub fn new(agent: Agent, store: Store, discord: Option<Discord>, name: &str, description: &str) -> Self {
        Self {
            agent,
            store,
            discord,
            cdn: "https://cdn.discordapp.com".into(),
            media: "https://media.discordapp.net".into(),
            http: crate::files::client(),
            name: name.to_string(),
            description: description.to_string(),
            picture: Some(default_picture()),
            me: RwLock::new(None),
            application: RwLock::new(None),
            communities: Mutex::new(HashMap::new()),
            members: Mutex::new(HashMap::new()),
            threads: Mutex::new(HashMap::new()),
            roles: Mutex::new(HashMap::new()),
            file_limits: Mutex::new(HashMap::new()),
            discord_channels: Mutex::new(HashMap::new()),
            guild_emoji: Mutex::new(HashMap::new()),
            storm_expressions: Mutex::new(HashMap::new()),
            discord_accounts: Mutex::new(HashMap::new()),
            guarded: crate::files::Guarded::default(),
            busy: tokio::sync::Mutex::new(()),
        }
    }

    /// Where Discord serves pictures, where it isn't Discord's own (a test's).
    /// Lets the bridge reach `hosts` although they are private, and over plain
    /// http: where a community's files are on the same LAN, or in a test.
    pub fn with_private_hosts(mut self, hosts: &[String]) -> Self {
        self.guarded = crate::files::Guarded::new(hosts);
        self
    }

    pub fn with_cdn(mut self, cdn: &str) -> Self {
        self.cdn = cdn.trim_end_matches('/').to_string();
        self.media = self.cdn.clone();
        self
    }

    pub(crate) fn discord(&self) -> anyhow::Result<&Discord> {
        self.discord.as_ref().ok_or_else(|| anyhow::anyhow!("this bridge has no Discord bot token"))
    }

    pub(crate) fn me(&self) -> Option<String> {
        self.me.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    /// Asks a community something and returns its answer's body; a problem report
    /// as an error.
    pub async fn ask(&self, community: &str, message_type: &str, body: Value) -> anyhow::Result<Value> {
        let message = json!({ "type": message_type, "id": uuid::Uuid::new_v4().to_string(), "body": body });
        let answer = self.agent.request(community, &message).await?;
        if answer.message["type"].as_str().is_some_and(|t| t.ends_with("/problem-report")) {
            let body = &answer.message["body"];
            anyhow::bail!("{}: {}", body["code"].as_str().unwrap_or_default(), body["comment"].as_str().unwrap_or_default());
        }
        Ok(answer.message["body"].clone())
    }

    /// Another picture than Discord's logo, or none.
    pub fn with_picture(mut self, picture: Option<wyvrn_service::profile::Picture>) -> Self {
        self.picture = picture;
        self
    }

    /// The bridge's profile in a community: a bot, with its admin page. Its
    /// picture, if it has one, is the attachment [`Self::profile_attachments`]
    /// gives (user-profile/1.0's `displayPicture`).
    pub fn profile(&self) -> Value {
        json!({ "profile": {
            "displayName": self.name,
            "description": self.description,
            "displayPicture": if self.picture.is_some() { json!("#picture") } else { Value::Null },
            "bot": true,
            "admin_pages": [{ "id": crate::pages::PAGE, "name": "Discord", "section": "bridges", "description": "Pair this community's channels with a Discord server's." }]
        } })
    }

    /// The attachments [`Self::profile`] names: its picture.
    pub fn profile_attachments(&self) -> Value {
        match &self.picture {
            Some(picture) => json!([{ "id": "picture", "media_type": picture.media_type, "data": { "base64": picture.base64 } }]),
            None => json!([]),
        }
    }

    /// The whole user-profile/1.0 `profile` message, picture and all.
    pub fn profile_message(&self) -> Value {
        json!({ "type": PROFILE, "id": uuid::Uuid::new_v4().to_string(), "body": self.profile(), "attachments": self.profile_attachments() })
    }

    /// Tells every community it is in who it is now: at start, so that a changed
    /// name, description or picture reaches the communities it joined before.
    pub async fn tell_profile(&self) {
        let communities = match self.store.communities() {
            Ok(communities) => communities,
            Err(error) => {
                tracing::warn!(%error, "couldn't read the communities to tell them the profile");
                return;
            }
        };
        for (community, _) in communities {
            if let Err(error) = self.agent.send(&community, &self.profile_message()).await {
                tracing::info!(%community, error = format!("{error:#}"), "couldn't tell a community the profile");
            }
            self.knows(&community).await;
        }
    }

    /// Joins a community (with an invite's code, if one), agreeing to its rules as
    /// it is asked to. Whether it was let in (else it waits for someone to).
    pub async fn join(&self, community: &str, invite: Option<&str>) -> anyhow::Result<bool> {
        let mut body = json!({});
        if let Some(invite) = invite {
            body["invite"] = json!(invite);
        }
        for _ in 0..3 {
            let message = json!({ "type": format!("{C}join"), "id": uuid::Uuid::new_v4().to_string(), "body": body });
            let answer = self.agent.request(community, &message).await?;
            let said = &answer.message;
            match said["type"].as_str().unwrap_or_default().rsplit('/').next().unwrap_or_default() {
                "community" => {
                    self.store.joined(community, said["body"]["name"].as_str(), now())?;
                    self.took_community(community, &said["body"]);
                    self.agent.send(community, &self.profile_message()).await?;
                    return Ok(true);
                }
                "waiting" => {
                    self.store.joined(community, None, now())?;
                    return Ok(false);
                }
                "rules" => body["accept_rules"] = said["body"]["rules_version"].clone(),
                other => anyhow::bail!("the community answered {other}: {}", said["body"]["comment"].as_str().unwrap_or_default()),
            }
        }
        anyhow::bail!("the community kept asking for its rules to be accepted")
    }

    /// A community, as it says it is now: what the bridge goes by kept.
    pub fn took_community(&self, community: &str, body: &Value) {
        if body["channels"].is_array() {
            let mut kept = json!({});
            for key in ["channels", "categories", "roles", "files", "expressions", "discord"] {
                kept[key] = body[key].clone();
            }
            lock(&self.communities).insert(community.to_string(), kept);
        }
        if let Some(name) = body["name"].as_str() {
            let _ = self.store.joined(community, Some(name), now());
        }
    }

    fn community_part(&self, community: &str, key: &str) -> Vec<Value> {
        lock(&self.communities).get(community).and_then(|c| c[key].as_array().cloned()).unwrap_or_default()
    }

    /// What `community` is (its channels, categories, roles, files), asked of it
    /// if the bridge doesn't know: it is kept in memory only, and told when the
    /// community changes, so after a restart the bridge knew no channel until the
    /// community next changed (found 2026-12-05: its page named pairs by channel
    /// id, and offered nothing to pair).
    pub async fn knows(&self, community: &str) {
        if lock(&self.communities).contains_key(community) {
            return;
        }
        match self.ask(community, &format!("{C}join"), json!({})).await {
            Ok(told) => self.took_community(community, &told),
            Err(error) => tracing::info!(%community, error = format!("{error:#}"), "couldn't ask a community what it is"),
        }
    }

    pub fn channels_of(&self, community: &str) -> Vec<Value> {
        self.community_part(community, "channels")
    }

    pub fn categories_of(&self, community: &str) -> Vec<Value> {
        self.community_part(community, "categories")
    }

    fn channel_here(&self, community: &str, channel: &str) -> Value {
        self.channels_of(community).into_iter().find(|c| c["id"] == channel).unwrap_or(Value::Null)
    }

    fn is_forum(&self, community: &str, channel: &str) -> bool {
        matches!(self.channel_here(community, channel)["kind"].as_str(), Some("forum" | "gallery"))
    }

    /// The biggest file the community keeps; none where it keeps none.
    pub(crate) fn max_file(&self, community: &str) -> Option<u64> {
        lock(&self.communities).get(community).and_then(|c| c["files"]["max_file_bytes"].as_u64())
    }

    /// A member's name and picture, asked again once [`MEMBER_FRESH`] has gone by:
    /// a picture's address names the picture, and the community stops serving it
    /// once the member changes it (2026-12-05: kept from the bridge's start, the
    /// old one was sent to Discord for 21 hours, which showed no picture).
    async fn member(&self, community: &str, member: &str) -> Value {
        let key = (community.to_string(), member.to_string());
        let at = now();
        if let Some((asked, known)) = lock(&self.members).get(&key) {
            if still_fresh(*asked, at) {
                return known.clone();
            }
        }
        let listed = self.ask(community, &format!("{C}members-request"), json!({ "ids": [member], "brief": true })).await.ok();
        let found = listed.as_ref().and_then(|l| l["members"].as_array()?.iter().find(|m| m["member"] == member).cloned()).unwrap_or(Value::Null);
        let name = found["here"]["name"].as_str().or(found["profile"]["displayName"].as_str()).or(found["name"].as_str());
        // A picture is an address on the community's server, a capability served to
        // whoever has it: Discord fetches it as it is, where it is https.
        let picture = found["here"]["picture"].as_str().or(found["profile"]["picture"].as_str()).filter(|p| p.starts_with("https://"));
        let said = json!({ "name": name, "picture": picture });
        lock(&self.members).insert(key, (at, said.clone()));
        said
    }

    /// A member's Discord account, to ping: the one the community says is theirs
    /// (claimed, or a linked account it checked: its `discord.members`), where
    /// that account is in `guild`. Asked of Discord again after a while.
    async fn discord_account(&self, community: &str, guild: &str, member: &str) -> Option<String> {
        self.knows(community).await;
        let accounts: Vec<String> = lock(&self.communities)
            .get(community)
            .and_then(|c| c["discord"]["members"].as_array().cloned())
            .unwrap_or_default()
            .iter()
            .filter(|m| m["member"] == member)
            .filter_map(|m| m["account"].as_str().map(str::to_string))
            .collect();
        let key = (community.to_string(), member.to_string());
        let at = now();
        if let Some((asked, known)) = lock(&self.discord_accounts).get(&key) {
            if still_fresh(*asked, at) && known.as_ref().is_none_or(|known| accounts.contains(known)) {
                return known.clone();
            }
        }
        let mut account = None;
        for id in accounts.into_iter().take(3) {
            match &self.discord {
                Some(discord) if discord.guild_member(guild, &id).await.is_ok() => {
                    account = Some(id);
                    break;
                }
                _ => {}
            }
        }
        lock(&self.discord_accounts).insert(key, (at, account.clone()));
        account
    }

    /// The members the community says Discord accounts are: account -> member.
    async fn discord_members(&self, community: &str) -> HashMap<String, String> {
        self.knows(community).await;
        lock(&self.communities)
            .get(community)
            .and_then(|c| c["discord"]["members"].as_array().cloned())
            .unwrap_or_default()
            .iter()
            .filter_map(|m| Some((m["account"].as_str()?.to_string(), m["member"].as_str()?.to_string())))
            .collect()
    }

    // Discord servers.

    /// A server's roles: as the gateway said them, else asked.
    async fn guild_roles(&self, guild: &str) -> Vec<Value> {
        if let Some(roles) = lock(&self.roles).get(guild) {
            return roles.clone();
        }
        let roles = match &self.discord {
            Some(discord) => discord.guild_roles(guild).await.unwrap_or_default(),
            None => Vec::new(),
        };
        lock(&self.roles).insert(guild.to_string(), roles.clone());
        roles
    }

    /// A server's own emoji: as the gateway said them, else asked.
    async fn guild_emoji(&self, guild: &str) -> Vec<Value> {
        if let Some(emoji) = lock(&self.guild_emoji).get(guild) {
            return emoji.clone();
        }
        let emoji = match &self.discord {
            Some(discord) => discord.guild_emoji(guild).await.unwrap_or_default(),
            None => Vec::new(),
        };
        lock(&self.guild_emoji).insert(guild.to_string(), emoji.clone());
        emoji
    }

    /// A community's own emoji and stickers: read from its packs (its
    /// `expressions`), again after a while, with what the Discord server's own
    /// became here (its `discord.expressions`). The first pack to have a shortcode
    /// is the one it means, as in the app.
    async fn storm_expressions(&self, community: &str) -> Expressions {
        // After a restart the bridge knows nothing of it until it asks.
        self.knows(community).await;
        let at = now();
        if let Some((read, known)) = lock(&self.storm_expressions).get(community) {
            if (*read..*read + EMOJI_FRESH).contains(&at) {
                return known.clone();
            }
        }
        let told = lock(&self.communities).get(community).cloned().unwrap_or_default();
        let packs: Vec<String> = told["expressions"]["packs"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(|p| p.as_str().map(|p| p.trim_end_matches('/').to_string()))
            .filter(|p| p.starts_with("https://") && !p.contains(['?', '#']))
            .take(10)
            .collect();
        let mut known = Expressions::default();
        let mut shortcodes: HashMap<String, String> = HashMap::new();
        for pack in packs {
            let said = match crate::files::fetch_public(&self.guarded, &format!("{pack}/pack.json"), MAX_PACK).await {
                Ok(Some((bytes, _))) => serde_json::from_slice::<Value>(&bytes).unwrap_or_default(),
                other => {
                    tracing::info!(%pack, error = ?other.err(), "couldn't read a pack");
                    continue;
                }
            };
            let (emoji, stickers) = read_pack(&pack, &said);
            for (code, picture) in emoji {
                shortcodes.entry(picture.clone()).or_insert(code.clone());
                known.emoji.entry(format!("name:{code}")).or_insert(format!("![{code}]({picture})"));
            }
            known.stickers.extend(stickers);
        }
        for made in told["discord"]["expressions"].as_array().into_iter().flatten() {
            let (Some(id), Some(pack), Some(file)) = (made["id"].as_str(), made["pack"].as_str(), made["file"].as_str()) else { continue };
            let picture = format!("{}/{file}", pack.trim_end_matches('/'));
            match made["kind"].as_str() {
                Some("sticker") => {
                    if let Some(entry) = known.stickers.get(&picture).cloned() {
                        known.from_discord.insert(id.to_string(), entry);
                    }
                }
                _ => {
                    if let Some(code) = shortcodes.get(&picture) {
                        known.emoji.insert(format!("id:{id}"), format!("![{code}]({picture})"));
                    }
                }
            }
        }
        lock(&self.storm_expressions).insert(community.to_string(), (at, known.clone()));
        known
    }

    /// A Discord message's stickers as Wyvrn shows them: one the import made a
    /// sticker of here sent as that sticker (`(item, attachment)`, where the post
    /// carries no other media), else lines of its text: Discord's picture, linked
    /// (nothing is put at the community), or a Lottie one's name.
    fn stickers_from_discord(&self, message: &Value, known: &Expressions, alone: bool) -> (Option<(Value, Value)>, Vec<String>) {
        let (mut sent, mut lines) = (None, Vec::new());
        for sticker in message["sticker_items"].as_array().into_iter().flatten() {
            let name = sticker["name"].as_str().unwrap_or("sticker");
            if alone && sent.is_none() {
                if let Some(ours) = sticker["id"].as_str().and_then(|id| known.from_discord.get(id)).and_then(wyvrn_sticker) {
                    sent = Some(ours);
                    continue;
                }
            }
            let shown: String = name.chars().filter(|c| !matches!(c, '[' | ']' | '(' | ')' | '\n')).collect();
            lines.push(match sticker_picture(sticker, &self.cdn, &self.media) {
                Some((url, _, _)) => format!("![{shown}]({url})"),
                None => format!("[sticker: {shown}]"),
            });
        }
        (sent, lines)
    }

    /// The most a message's files may come to on a server.
    async fn file_limit(&self, guild: &str) -> u64 {
        if let Some(limit) = lock(&self.file_limits).get(guild) {
            return *limit;
        }
        let tier = match &self.discord {
            Some(discord) => discord.guild(guild).await.ok().and_then(|g| g["premium_tier"].as_i64()).unwrap_or(0),
            None => 0,
        };
        let limit = if tier >= 2 { FILES_BOOSTED } else { FILES_UNBOOSTED };
        lock(&self.file_limits).insert(guild.to_string(), limit);
        limit
    }

    fn took_guild(&self, guild: &Value) {
        let Some(id) = guild["id"].as_str() else { return };
        if let Some(roles) = guild["roles"].as_array() {
            lock(&self.roles).insert(id.to_string(), roles.clone());
        }
        if let Some(emoji) = guild["emojis"].as_array() {
            lock(&self.guild_emoji).insert(id.to_string(), emoji.clone());
        }
        if let Some(tier) = guild["premium_tier"].as_i64() {
            lock(&self.file_limits).insert(id.to_string(), if tier >= 2 { FILES_BOOSTED } else { FILES_UNBOOSTED });
        }
    }

    /// A Discord channel (a forum's tags), read once.
    async fn discord_channel(&self, channel: &str) -> Value {
        if let Some(known) = lock(&self.discord_channels).get(channel) {
            return known.clone();
        }
        let found = match &self.discord {
            Some(discord) => discord.channel(channel).await.unwrap_or(Value::Null),
            None => Value::Null,
        };
        if !found.is_null() {
            lock(&self.discord_channels).insert(channel.to_string(), found.clone());
        }
        found
    }

    /// A role here, on Discord: as an import matched it, else by name.
    fn role_there(&self, community: &str, roles_there: &[Value], role: &str) -> Option<String> {
        let here = self.community_part(community, "roles").into_iter().find(|r| r["id"] == role)?;
        if let Some(discord) = here["discord"].as_str().filter(|id| roles_there.iter().any(|r| r["id"] == *id)) {
            return Some(discord.to_string());
        }
        let name = here["name"].as_str()?;
        roles_there.iter().find(|r| r["name"].as_str().is_some_and(|n| same_name(n, name))).and_then(|r| r["id"].as_str().map(str::to_string))
    }

    /// A role on Discord, here: `(id, name)`, as an import matched it, else by name.
    fn role_here(&self, community: &str, role_there: &Value) -> Option<(String, String)> {
        let here = self.community_part(community, "roles");
        let found = here.iter().find(|r| r["discord"] == role_there["id"]).or_else(|| {
            let name = role_there["name"].as_str()?;
            here.iter().find(|r| r["name"].as_str().is_some_and(|n| same_name(n, name)))
        })?;
        Some((found["id"].as_str()?.to_string(), found["name"].as_str().unwrap_or_default().to_string()))
    }

    // From Wyvrn.

    /// A post's files to attach on Discord, up to `most` bytes in all; and how many
    /// of its files weren't.
    pub(crate) async fn files_for_discord(&self, _community: &str, post: &Value, most: u64) -> (Vec<Outgoing>, usize) {
        let items = post["media"].as_array().cloned().unwrap_or_default();
        let attachments = post["attachments"].as_array().cloned().unwrap_or_default();
        let (mut sent, mut left, mut total) = (Vec::new(), 0, 0u64);
        for item in &items {
            let Some(attachment) = attachments.iter().find(|a| a["id"] == item["attachment"]) else {
                left += 1;
                continue;
            };
            let room = most.saturating_sub(total);
            let link = attachment["data"]["links"][0].as_str().unwrap_or_default();
            // Out on the internet only, the community's own files too: anyone can
            // be a community to the bridge, and say where its files are (security
            // review 2026-12, HOST-4; re-review, HOST-R1). And only the bytes the
            // post names by their hash: whatever else an address answers with is
            // not the post's to show on Discord.
            let hash = attachment["data"]["hash"].as_str().unwrap_or_default();
            let fetched = crate::files::fetch_public(&self.guarded, link, room + 16).await;
            let opened = match fetched {
                Ok(Some((sealed, _))) if !hash.is_empty() && wyvrn_files::hash::of_bytes(&sealed) == hash => crate::files::open(sealed, &item["ciphering"]),
                _ => None,
            };
            match opened.filter(|plain| total + plain.len() as u64 <= most) {
                Some(plain) => {
                    total += plain.len() as u64;
                    let name = name_on_discord(attachment, item);
                    let media_type = attachment["media_type"].as_str().unwrap_or("application/octet-stream").to_string();
                    sent.push(Outgoing { name, media_type, bytes: plain });
                }
                None => left += 1,
            }
        }
        (sent, left)
    }

    /// A post's text as Discord writes it, and who it may call on there: roles it
    /// calls on written as Discord's, `@everyone` and `@here` where it called on
    /// everyone. The community let its author call on no more than they may.
    async fn discord_mentions(&self, community: &str, guild: Option<&str>, post: &Value, text: &str) -> (String, Value) {
        let mut text = text.to_string();
        let mut parse: Vec<&str> = Vec::new();
        let mut roles: Vec<String> = Vec::new();
        let mut users: Vec<String> = Vec::new();
        let roles_there = match guild {
            Some(guild) => self.guild_roles(guild).await,
            None => Vec::new(),
        };
        for mention in post["mentions"].as_array().into_iter().flatten() {
            let who = mention["who"].as_str().unwrap_or_default();
            if who == "everyone" {
                if !parse.contains(&"everyone") {
                    parse.push("everyone");
                }
            } else if let Some(role) = who.strip_prefix("role:") {
                let Some(there) = self.role_there(community, &roles_there, role) else { continue };
                let name = mention["name"].as_str().unwrap_or_default();
                let written = format!("@{name}");
                if !name.is_empty() && text.contains(&written) {
                    text = text.replacen(&written, &format!("<@&{there}>"), 1);
                }
                roles.push(there);
            } else if !who.is_empty() {
                // A member whose linked Discord account is in the server: pinged there.
                let Some(guild) = guild else { continue };
                let Some(account) = self.discord_account(community, guild, who).await else { continue };
                let name = mention["name"].as_str().unwrap_or_default();
                let written = format!("@{name}");
                if !name.is_empty() && text.contains(&written) {
                    text = text.replacen(&written, &format!("<@{account}>"), 1);
                }
                if !users.contains(&account) && users.len() < 100 {
                    users.push(account);
                }
            }
        }
        (text, json!({ "parse": parse, "roles": roles, "users": users }))
    }

    /// The embed a reply is shown with on Discord: whose post, a line of it, and a
    /// link to its copy there.
    async fn reply_embed(&self, community: &str, guild: Option<&str>, reply: &Value) -> Option<Value> {
        let id = reply["id"].as_str()?;
        let name = match reply["author"].as_str() {
            Some(member) if !member.starts_with("did:wyvrn:tmp:") => self.member(community, member).await["name"].as_str().map(str::to_string),
            _ => None,
        };
        let snippet: String = reply["snippet"].as_str().unwrap_or_default().chars().take(100).collect();
        let link = match (self.store.copy_of_post(community, id).ok().flatten(), guild) {
            (Some(copy), Some(guild)) => Some(format!("https://discord.com/channels/{guild}/{}/{}", copy.discord_channel, copy.discord_message)),
            _ => None,
        };
        let mut said = match &name {
            Some(name) => format!("↪ Replying to **{name}**"),
            None => "↪ Replying".to_string(),
        };
        if !snippet.is_empty() {
            said.push_str(&format!(": {snippet}"));
        }
        if let Some(link) = link {
            said.push_str(&format!("\n[Jump to the message]({link})"));
        }
        Some(json!({ "description": said, "color": 0x5865F2 }))
    }

    /// A post a community sent: copied to Discord where its channel is paired.
    pub async fn wyvrn_post(&self, community: &str, post: &Value) -> anyhow::Result<()> {
        if post.get("bridged").is_some_and(|b| !b.is_null()) || post["deleted"] == true || post.get("imported").is_some_and(|i| !i.is_null()) {
            return Ok(());
        }
        let (Some(channel), Some(id)) = (post["channel"].as_str(), post["id"].as_str()) else { return Ok(()) };
        let Some(pair) = self.store.pair_of(community, channel)? else { return Ok(()) };
        if self.store.copy_of_post(community, id)?.is_some() {
            return Ok(());
        }
        let discord = self.discord()?;
        let guild = self.store.linked(community)?.map(|(guild, _)| guild);
        let forum = self.is_forum(community, channel);
        let thread = match post["thread"].as_str() {
            Some(root) => self.discord_thread_for(community, root).await?,
            None => None,
        };
        // In a forum, a post is a thread's first or in one: one in a thread Discord
        // hasn't is nowhere there.
        if forum && post["thread"].is_string() && thread.is_none() {
            return Ok(());
        }
        let most = match &guild {
            Some(guild) => self.file_limit(guild).await,
            None => FILES_UNBOOSTED,
        };
        let (files, unsent) = self.files_for_discord(community, post, most).await;
        let (text, allowed) = self.discord_mentions(community, guild.as_deref(), post, post["content"].as_str().unwrap_or_default()).await;
        let text = self.emoji_there(guild.as_deref(), &text).await;
        let content = render_wyvrn(&text, &footer(unsent));
        let poll = discord_poll(&post["poll"], now());
        if content.is_empty() && files.is_empty() && poll.is_none() {
            return Ok(());
        }
        let author = match post["author"]["member"].as_str() {
            Some(member) => self.member(community, member).await,
            None => Value::Null,
        };
        let name = post["author"]["name"].as_str().or(author["name"].as_str()).filter(|n| !n.trim().is_empty()).unwrap_or("A Wyvrn member");
        let mut body = json!({ "content": content, "username": name.chars().take(80).collect::<String>(), "allowed_mentions": allowed });
        if let Some(picture) = author["picture"].as_str() {
            body["avatar_url"] = json!(picture);
        }
        if let Some(embed) = match post.get("reply_to").filter(|r| r.is_object()) {
            Some(reply) => self.reply_embed(community, guild.as_deref(), reply).await,
            None => None,
        } {
            body["embeds"] = json!([embed]);
        }
        if let Some(poll) = poll {
            body["poll"] = poll;
        }
        let new_forum_post = forum && thread.is_none();
        if new_forum_post {
            let title = post["title"].as_str().filter(|t| !t.trim().is_empty()).map(str::to_string).unwrap_or_else(|| text.lines().next().unwrap_or("A post").chars().take(100).collect());
            body["thread_name"] = json!(title.chars().take(100).collect::<String>());
            let tags = self.discord_tags(community, channel, &pair.discord_channel, &post["tags"]).await;
            if !tags.is_empty() {
                body["applied_tags"] = json!(tags);
            }
        }
        let made = discord.execute_webhook(&pair.webhook_id, &pair.webhook_token, thread.as_deref(), &body, &files).await?;
        let Some(message) = made["id"].as_str() else { anyhow::bail!("Discord made no message") };
        let where_said = match (&thread, new_forum_post) {
            (Some(thread), _) => thread.clone(),
            (None, true) => made["channel_id"].as_str().unwrap_or(&pair.discord_channel).to_string(),
            (None, false) => pair.discord_channel.clone(),
        };
        if new_forum_post {
            self.store.pair_thread(community, id, &where_said)?;
        }
        let copy = Copy { community: community.into(), post: id.into(), discord_channel: where_said, discord_message: message.into(), from_discord: false, content: Some(content) };
        self.store.copied(&copy, now())?;
        Ok(())
    }

    /// A post's text with its custom emoji as Discord writes them ([`emoji_for_discord`]).
    async fn emoji_there(&self, guild: Option<&str>, text: &str) -> String {
        if written_emoji_in(text) {
            let theirs = match guild {
                Some(guild) => self.guild_emoji(guild).await,
                None => Vec::new(),
            };
            emoji_for_discord(text, &theirs)
        } else {
            text.to_string()
        }
    }

    /// A forum post's tags here, as the Discord forum's (by name).
    async fn discord_tags(&self, community: &str, channel: &str, discord_channel: &str, tags: &Value) -> Vec<String> {
        let ours = self.channel_here(community, channel)["tags"].as_array().cloned().unwrap_or_default();
        let theirs = self.discord_channel(discord_channel).await["available_tags"].as_array().cloned().unwrap_or_default();
        tags.as_array()
            .into_iter()
            .flatten()
            .filter_map(|tag| ours.iter().find(|t| t["id"] == *tag)?["name"].as_str())
            .filter_map(|name| theirs.iter().find(|t| t["name"].as_str().is_some_and(|n| same_name(n, name)))?["id"].as_str().map(str::to_string))
            .take(5)
            .collect()
    }

    /// The Discord thread a Wyvrn thread is, grown from its first post's copy if it
    /// isn't one yet. None where that post has no copy.
    async fn discord_thread_for(&self, community: &str, root: &str) -> anyhow::Result<Option<String>> {
        if let Some(thread) = self.store.discord_thread(community, root)? {
            return Ok(Some(thread));
        }
        let Some(copy) = self.store.copy_of_post(community, root)? else { return Ok(None) };
        let name = copy.content.as_deref().unwrap_or("Thread").lines().next().unwrap_or("Thread").to_string();
        let thread = self.discord()?.start_thread(&copy.discord_channel, &copy.discord_message, &name).await?;
        self.store.pair_thread(community, root, &thread)?;
        lock(&self.threads).insert(thread.clone(), Thread { parent: copy.discord_channel.clone(), name, tags: Vec::new() });
        Ok(Some(thread))
    }

    /// A post that changed: its copy changed, deleted or reacted to as it now is.
    pub async fn wyvrn_changed(&self, community: &str, post: &Value) -> anyhow::Result<()> {
        let Some(id) = post["id"].as_str() else { return Ok(()) };
        let Some(copy) = self.store.copy_of_post(community, id)? else {
            // A post a member grew a thread from here: its Discord copy grows one too.
            if post["grew"].is_object() && post["grew"]["private"] != true {
                let _ = self.discord_thread_for(community, id).await;
            }
            return Ok(());
        };
        let discord = self.discord()?;
        let pair = self.store.pairs(community)?.into_iter().find(|p| post["channel"] == p.channel.as_str());
        let thread = (copy.discord_channel != pair.as_ref().map(|p| p.discord_channel.clone()).unwrap_or_default()).then(|| copy.discord_channel.clone());
        if !copy.from_discord {
            if let Some(pair) = &pair {
                if post["deleted"] == true {
                    discord.delete_webhook_message(&pair.webhook_id, &pair.webhook_token, thread.as_deref(), &copy.discord_message).await?;
                    return Ok(());
                }
                if let Some(text) = post["content"].as_str() {
                    let guild = self.store.linked(community)?.map(|(guild, _)| guild);
                    let (text, _) = self.discord_mentions(community, guild.as_deref(), post, text).await;
                    let text = self.emoji_there(guild.as_deref(), &text).await;
                    let content = render_wyvrn(&text, &footer_of(copy.content.as_deref().unwrap_or_default()));
                    if Some(&content) != copy.content.as_ref() && !content.is_empty() {
                        discord.edit_webhook_message(&pair.webhook_id, &pair.webhook_token, thread.as_deref(), &copy.discord_message, &content).await?;
                        self.store.set_copy_content(community, id, &content)?;
                    }
                }
            }
        }
        if post["grew"].is_object() && post["grew"]["private"] != true && thread.is_none() {
            let _ = self.discord_thread_for(community, id).await;
        }
        // Reactions made here, shown on Discord as the bot's own (one of each).
        let mut wanted = Vec::new();
        for reaction in post["reactions"].as_array().into_iter().flatten() {
            let Some(emoji) = reaction["emoji"].as_str().filter(|e| is_unicode_emoji(e)) else { continue };
            let count = reaction["count"].as_i64().unwrap_or_else(|| reaction["by"].as_array().map_or(0, |b| b.len() as i64));
            if count > self.store.discord_count(community, id, emoji)? {
                wanted.push(emoji.to_string());
            }
        }
        let had = self.store.own_reactions(community, id)?;
        for emoji in wanted.iter().filter(|e| !had.contains(e)) {
            discord.own_reaction(&copy.discord_channel, &copy.discord_message, emoji, true).await?;
            self.store.set_own_reaction(community, id, emoji, true)?;
        }
        for emoji in had.iter().filter(|e| !wanted.contains(e)) {
            discord.own_reaction(&copy.discord_channel, &copy.discord_message, emoji, false).await?;
            self.store.set_own_reaction(community, id, emoji, false)?;
        }
        Ok(())
    }

    // From Discord.

    /// One gateway event.
    pub async fn discord_event(&self, name: &str, data: &Value) -> anyhow::Result<()> {
        let _one = self.busy.lock().await;
        match name {
            "READY" => {
                *self.me.write().unwrap_or_else(std::sync::PoisonError::into_inner) = data["user"]["id"].as_str().map(str::to_string);
                let application = data["application"]["id"].as_str().map(str::to_string);
                *self.application.write().unwrap_or_else(std::sync::PoisonError::into_inner) = application.clone();
                if let Some(application) = application {
                    self.discord()?.register_commands(&application).await?;
                }
                tracing::info!(servers = data["guilds"].as_array().map_or(0, Vec::len), "on Discord");
            }
            "GUILD_CREATE" | "GUILD_UPDATE" => {
                self.took_guild(data);
                for thread in data["threads"].as_array().into_iter().flatten() {
                    self.took_thread(thread);
                }
            }
            "GUILD_EMOJIS_UPDATE" => {
                if let (Some(guild), Some(emoji)) = (data["guild_id"].as_str(), data["emojis"].as_array()) {
                    lock(&self.guild_emoji).insert(guild.to_string(), emoji.clone());
                }
            }
            "GUILD_ROLE_CREATE" | "GUILD_ROLE_UPDATE" | "GUILD_ROLE_DELETE" => {
                if let Some(guild) = data["guild_id"].as_str() {
                    lock(&self.roles).remove(guild);
                }
            }
            "CHANNEL_UPDATE" => {
                if let Some(id) = data["id"].as_str() {
                    lock(&self.discord_channels).insert(id.to_string(), data.clone());
                }
            }
            "THREAD_CREATE" | "THREAD_UPDATE" => self.took_thread(data),
            "MESSAGE_CREATE" => self.discord_message(data).await?,
            "MESSAGE_UPDATE" => self.discord_edit(data).await?,
            "MESSAGE_DELETE" => self.discord_delete(data).await?,
            "MESSAGE_REACTION_ADD" => self.discord_reaction(data, true).await?,
            "MESSAGE_REACTION_REMOVE" => self.discord_reaction(data, false).await?,
            "INTERACTION_CREATE" => self.interaction(data).await?,
            "GUILD_SCHEDULED_EVENT_CREATE" => self.discord_event_made(data).await?,
            "GUILD_SCHEDULED_EVENT_UPDATE" => self.discord_event_changed(data).await?,
            "GUILD_SCHEDULED_EVENT_DELETE" => self.discord_event_gone(data).await?,
            _ => {}
        }
        Ok(())
    }

    fn took_thread(&self, thread: &Value) {
        if let (Some(id), Some(parent)) = (thread["id"].as_str(), thread["parent_id"].as_str()) {
            let name = thread["name"].as_str().unwrap_or("Thread").to_string();
            let tags = thread["applied_tags"].as_array().into_iter().flatten().filter_map(|t| t.as_str().map(str::to_string)).collect();
            lock(&self.threads).insert(id.to_string(), Thread { parent: parent.to_string(), name, tags });
        }
    }

    /// Where a message in a Discord channel goes here. A Discord thread not yet one
    /// here is grown here from the post its first message is; in a forum, its first
    /// message is a new post.
    async fn wyvrn_place(&self, channel: &str, message: &str) -> anyhow::Result<Option<Place>> {
        if let Some(pair) = self.store.pair_on_discord(channel)? {
            return Ok(Some(Place { pair, root: None, forum_post: None }));
        }
        let known = lock(&self.threads).get(channel).cloned();
        let thread = match known {
            Some(known) => known,
            None => {
                let found = self.discord()?.channel(channel).await?;
                if !found["type"].as_i64().is_some_and(|t| THREADS.contains(&t)) {
                    return Ok(None);
                }
                self.took_thread(&found);
                lock(&self.threads).get(channel).cloned().unwrap_or_default()
            }
        };
        let Some(pair) = self.store.pair_on_discord(&thread.parent)? else { return Ok(None) };
        if let Some((_, root)) = self.store.wyvrn_thread(channel)? {
            return Ok(Some(Place { pair, root: Some(root), forum_post: None }));
        }
        if self.is_forum(&pair.community, &pair.channel) {
            // A forum post's first message has the thread's id.
            if message != channel {
                return Ok(None);
            }
            let ours = self.channel_here(&pair.community, &pair.channel)["tags"].as_array().cloned().unwrap_or_default();
            let theirs = self.discord_channel(&thread.parent).await["available_tags"].as_array().cloned().unwrap_or_default();
            let tags = thread
                .tags
                .iter()
                .filter_map(|tag| theirs.iter().find(|t| t["id"] == tag.as_str())?["name"].as_str())
                .filter_map(|name| ours.iter().find(|t| t["name"].as_str().is_some_and(|n| same_name(n, name)))?["id"].as_str().map(str::to_string))
                .take(5)
                .collect();
            let title: String = thread.name.chars().take(100).collect();
            return Ok(Some(Place { pair, root: None, forum_post: Some((title, tags)) }));
        }
        // A thread grown from a message: the thread's id is the message's.
        let Some(root) = self.store.copy_of_message(channel)?.filter(|c| c.community == pair.community).map(|c| c.post) else { return Ok(None) };
        let name: String = thread.name.chars().take(80).collect();
        if let Err(error) = self.ask(&pair.community, &format!("{C}create-thread"), json!({ "to": { "id": root }, "name": name })).await {
            // (Grown already, here, is as good.)
            tracing::debug!(%error, "growing a thread");
        }
        self.store.pair_thread(&pair.community, &root, channel)?;
        Ok(Some(Place { pair, root: Some(root), forum_post: None }))
    }

    /// The picture of someone on Discord, as put at the community's files host
    /// (once for each picture they have).
    async fn discord_avatar(&self, community: &str, author: &Value) -> Option<Value> {
        let (user, hash) = (author["id"].as_str()?, author["avatar"].as_str()?);
        if let Ok(Some(kept)) = self.store.avatar_of(community, user, hash) {
            return Some(kept);
        }
        self.max_file(community)?;
        let url = format!("{}/avatars/{user}/{hash}.png?size=128", self.cdn);
        let (plain, _) = crate::files::fetch_public(&self.guarded, &url, MAX_AVATAR).await.ok()??;
        let kept = self.keep_file(community, "avatar.png", "image/png", &plain, None).await.map_err(|error| tracing::debug!(%error, "keeping a picture")).ok()?;
        let avatar = json!({
            "links": kept.attachment["data"]["links"],
            "hash": kept.attachment["data"]["hash"],
            "media_type": "image/png",
            "byte_count": kept.attachment["byte_count"],
            "ciphering": kept.item["ciphering"],
        });
        let _ = self.store.set_avatar(community, user, hash, &avatar);
        Some(avatar)
    }

    /// A Discord message's files, put at the community's files host: the post's
    /// `attachments` and `media`, and links to those that couldn't be.
    async fn files_from_discord(&self, community: &str, message: &Value) -> (Vec<Value>, Vec<Value>, Vec<String>) {
        let (mut attachments, mut media, mut links) = (Vec::new(), Vec::new(), Vec::new());
        let most = self.max_file(community);
        for file in message["attachments"].as_array().into_iter().flatten() {
            let Some(url) = file["url"].as_str() else { continue };
            let fits = most.is_some_and(|most| file["size"].as_u64().unwrap_or(0) <= most) && media.len() < MAX_FILES;
            let kept = if fits {
                let name = file["filename"].as_str().unwrap_or("file");
                let size = file["width"].as_u64().zip(file["height"].as_u64());
                match crate::files::fetch_public(&self.guarded, url, most.unwrap_or(0)).await {
                    Ok(Some((plain, served))) => {
                        let media_type = file["content_type"].as_str().map(str::to_string).or(served).unwrap_or_else(|| "application/octet-stream".into());
                        self.keep_file(community, name, &media_type, &plain, size).await.map_err(|error| tracing::warn!(%error, "keeping a file from Discord")).ok()
                    }
                    _ => None,
                }
            } else {
                None
            };
            match kept {
                Some(kept) => {
                    attachments.push(kept.attachment);
                    media.push(kept.item);
                }
                None => links.push(url.to_string()),
            }
        }
        (attachments, media, links)
    }

    /// Who a Discord message called on, as the community takes it: everyone where
    /// Discord pinged everyone, and each role it pinged that is matched here.
    async fn wyvrn_mentions(&self, community: &str, message: &Value, roles_there: &[Value]) -> Vec<Value> {
        let mut called = Vec::new();
        let text = message["content"].as_str().unwrap_or_default();
        if message["mention_everyone"] == true {
            for (written, name) in [("@everyone", "everyone"), ("@here", "here")] {
                if text.contains(written) {
                    called.push(json!({ "who": "everyone", "name": name }));
                    break;
                }
            }
        }
        let Some(guild) = message["guild_id"].as_str() else { return called };
        let member_roles: Vec<&str> = message["member"]["roles"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let may_any = server_permissions(guild, &member_roles, roles_there) & (ADMINISTRATOR | MENTION_EVERYONE) != 0;
        for role in message["mention_roles"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            let Some(there) = roles_there.iter().find(|r| r["id"] == role) else { continue };
            // Pinged on Discord: a role anyone may mention, or someone who may ping any.
            if !(there["mentionable"] == true || may_any) {
                continue;
            }
            if let Some((here, name)) = self.role_here(community, there) {
                called.push(json!({ "who": format!("role:{here}"), "name": name }));
            }
        }
        // Someone pinged who is a member here (by a claim, or a linked account).
        if message["mentions"].as_array().is_some_and(|m| !m.is_empty()) {
            let members = self.discord_members(community).await;
            for user in message["mentions"].as_array().into_iter().flatten() {
                let Some(member) = user["id"].as_str().and_then(|id| members.get(id)) else { continue };
                if !called.iter().any(|c| c["who"] == member.as_str()) {
                    called.push(json!({ "who": member, "name": shown_name(user, &user["member"]) }));
                }
            }
        }
        called
    }

    async fn discord_message(&self, message: &Value) -> anyhow::Result<()> {
        if message["webhook_id"].as_str().is_some_and(|hook| self.store.is_own_webhook(hook).unwrap_or(false)) {
            return Ok(());
        }
        if message["author"]["id"].as_str().is_some() && message["author"]["id"].as_str().map(str::to_string) == self.me() {
            return Ok(());
        }
        // Said by someone (or a reply), not Discord's own notices.
        if !matches!(message["type"].as_i64(), Some(0 | 19)) {
            return Ok(());
        }
        let (Some(id), Some(channel)) = (message["id"].as_str(), message["channel_id"].as_str()) else { return Ok(()) };
        let Some(Place { pair, root, forum_post }) = self.wyvrn_place(channel, id).await? else { return Ok(()) };
        let community = pair.community.clone();
        // What the Storm takes (its file size, its emoji, its members) is asked
        // before anything is read from it, as after a restart nothing is known yet.
        self.knows(&community).await;
        let roles_there = match message["guild_id"].as_str() {
            Some(guild) => self.guild_roles(guild).await,
            None => Vec::new(),
        };
        let role_names: HashMap<String, String> = roles_there
            .iter()
            .filter_map(|role| {
                let id = role["id"].as_str()?.to_string();
                let name = self.role_here(&community, role).map(|(_, name)| name).or_else(|| role["name"].as_str().map(str::to_string))?;
                Some((id, name))
            })
            .collect();
        let known = self.storm_expressions(&community).await;
        let mut content = render_discord(message, &role_names, &known.emoji);
        let (mut attachments, mut media, links) = self.files_from_discord(&community, message).await;
        for link in &links {
            push_line(&mut content, link);
        }
        let (sticker, lines) = self.stickers_from_discord(message, &known, media.is_empty());
        if let Some((item, attachment)) = sticker {
            media.push(item);
            attachments.push(attachment);
        }
        for line in &lines {
            push_line(&mut content, line);
        }
        let poll = wyvrn_poll(&message["poll"], now());
        if content.is_empty() && media.is_empty() && poll.is_none() {
            return Ok(());
        }
        let author = &message["author"];
        let Some(author_id) = author["id"].as_str() else { return Ok(()) };
        let mut said = json!({ "from": "discord", "id": id, "channel": channel, "author": { "id": author_id, "name": shown_name(author, &message["member"]) } });
        if author["bot"] == true {
            said["author"]["bot"] = json!(true);
        }
        if let Some(avatar) = self.discord_avatar(&community, author).await {
            said["author"]["avatar"] = avatar;
        }
        let mut body = json!({ "channel": pair.channel, "content": content, "bridged": said });
        if !media.is_empty() {
            body["media"] = json!(media);
            body["attachments"] = json!(attachments);
        }
        if let Some(poll) = poll {
            body["poll"] = poll;
        }
        let mentions = self.wyvrn_mentions(&community, message, &roles_there).await;
        if !mentions.is_empty() {
            body["mentions"] = json!(mentions);
        }
        if let Some(root) = &root {
            body["thread"] = json!(root);
        }
        if let Some((title, tags)) = &forum_post {
            body["title"] = json!(title);
            if !tags.is_empty() {
                body["tags"] = json!(tags);
            }
        }
        if let Some(answered) = message["message_reference"]["message_id"].as_str() {
            if let Some(copy) = self.store.copy_of_message(answered)?.filter(|c| c.community == community) {
                body["reply_to"] = json!({ "id": copy.post });
            }
        }
        let posted = self.ask(&community, &format!("{C}post"), body).await?;
        let post = posted["id"].as_str().unwrap_or_default();
        if !post.is_empty() {
            if forum_post.is_some() {
                self.store.pair_thread(&community, post, channel)?;
            }
            let copy = Copy { community: community.clone(), post: post.into(), discord_channel: channel.into(), discord_message: id.into(), from_discord: true, content: Some(content) };
            self.store.copied(&copy, now())?;
        }
        Ok(())
    }

    async fn discord_edit(&self, message: &Value) -> anyhow::Result<()> {
        if message.get("content").is_none() {
            return Ok(());
        }
        let Some(copy) = message["id"].as_str().map(|id| self.store.copy_of_message(id)).transpose()?.flatten().filter(|c| c.from_discord) else { return Ok(()) };
        let roles_there = match message["guild_id"].as_str() {
            Some(guild) => self.guild_roles(guild).await,
            None => Vec::new(),
        };
        let role_names: HashMap<String, String> = roles_there.iter().filter_map(|r| Some((r["id"].as_str()?.to_string(), self.role_here(&copy.community, r).map(|(_, n)| n).or_else(|| r["name"].as_str().map(str::to_string))?))).collect();
        let known = self.storm_expressions(&copy.community).await;
        let mut content = render_discord(message, &role_names, &known.emoji);
        // (Its files and stickers stay as they were; links to files that weren't
        // kept, and the names of stickers that weren't, too.)
        let (_, sticker_lines) = self.stickers_from_discord(message, &known, false);
        for line in added_lines(copy.content.as_deref().unwrap_or_default(), message, &sticker_lines, &content) {
            push_line(&mut content, line);
        }
        if content.is_empty() || Some(&content) == copy.content.as_ref() {
            return Ok(());
        }
        self.ask(&copy.community, EDIT, json!({ "to": { "id": copy.post }, "content": content })).await?;
        self.store.set_copy_content(&copy.community, &copy.post, &content)?;
        Ok(())
    }

    async fn discord_delete(&self, message: &Value) -> anyhow::Result<()> {
        let Some(copy) = message["id"].as_str().map(|id| self.store.copy_of_message(id)).transpose()?.flatten() else { return Ok(()) };
        // A copy of a Wyvrn post deleted on Discord leaves the post as it is.
        if copy.from_discord {
            self.ask(&copy.community, DELETE, json!({ "to": { "id": copy.post } })).await?;
        }
        Ok(())
    }

    async fn discord_reaction(&self, reaction: &Value, added: bool) -> anyhow::Result<()> {
        let Some(user) = reaction["user_id"].as_str() else { return Ok(()) };
        if Some(user.to_string()) == self.me() {
            return Ok(());
        }
        // The server's own emoji have no Unicode to send.
        if reaction["emoji"]["id"].is_string() {
            return Ok(());
        }
        let Some(emoji) = reaction["emoji"]["name"].as_str().filter(|e| is_unicode_emoji(e)) else { return Ok(()) };
        let Some(copy) = reaction["message_id"].as_str().map(|id| self.store.copy_of_message(id)).transpose()?.flatten() else { return Ok(()) };
        let all = self.store.react(&copy.community, &copy.post, user, emoji, added)?;
        let name = if reaction["member"].is_object() { shown_name(&reaction["member"]["user"], &reaction["member"]) } else { user.to_string() };
        self.ask(&copy.community, REACT, json!({ "to": { "id": copy.post }, "emoji": all, "as": { "id": user, "name": name } })).await?;
        Ok(())
    }

    /// `/wyvrn link code:<code>`: the server linked to the community whose code it is.
    async fn interaction(&self, interaction: &Value) -> anyhow::Result<()> {
        let (Some(id), Some(token)) = (interaction["id"].as_str(), interaction["token"].as_str()) else { return Ok(()) };
        if interaction["type"] != 2 || interaction["data"]["name"] != "wyvrn" {
            return Ok(());
        }
        let discord = self.discord()?;
        let sub = &interaction["data"]["options"][0];
        let code = sub["options"].as_array().into_iter().flatten().find(|o| o["name"] == "code").and_then(|o| o["value"].as_str()).unwrap_or_default().trim().to_uppercase();
        let permissions: u64 = interaction["member"]["permissions"].as_str().and_then(|p| p.parse().ok()).unwrap_or(0);
        let answer = match interaction["guild_id"].as_str() {
            None => "Use this in the Discord server to link.".to_string(),
            Some(_) if permissions & (MANAGE_GUILD | ADMINISTRATOR) == 0 => "Linking takes Manage Server.".to_string(),
            Some(_) if sub["name"] != "link" => "Try /wyvrn link.".to_string(),
            Some(guild) => match self.store.take_code(&code, now())? {
                None => "That code isn't one, or it has run out. Make a new one on the community's Bridges page.".to_string(),
                Some(community) => {
                    let guild_name = discord.guild(guild).await.ok().and_then(|g| g["name"].as_str().map(str::to_string));
                    self.store.link(&community, guild, guild_name.as_deref(), now())?;
                    let community_name = self.store.community_name(&community)?.unwrap_or_else(|| "the community".into());
                    tracing::info!(%community, guild, "a Discord server linked");
                    format!("Linked to {community_name} on Wyvrn. Pair channels on its Bridges page.")
                }
            },
        };
        discord.answer_interaction(id, token, &answer).await?;
        Ok(())
    }
}

/// How long a member's name and picture are kept before they're asked again, in
/// seconds: a change shows on Discord within this, at a request per author per
/// this at most.
const MEMBER_FRESH: i64 = 5 * 60;

/// How long a community's custom emoji are taken as read.
const EMOJI_FRESH: i64 = 10 * 60;
/// The most a pack's list may be (as the app reads one).
const MAX_PACK: u64 = 512 * 1024;

/// Whether `text` has a custom emoji written in it at all.
fn written_emoji_in(text: &str) -> bool {
    text.match_indices("![").any(|(at, _)| written_emoji(&text[at..]).is_some())
}

/// Whether a member asked at `asked` may still be taken as they were at `at`.
fn still_fresh(asked: i64, at: i64) -> bool {
    (asked..asked + MEMBER_FRESH).contains(&at)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_edit_keeps_only_the_lines_the_bridge_added() {
        let file = "https://cdn.discordapp.com/attachments/1/2/big.mp4?ex=aa&hm=bb";
        let old = format!("https://old.example/page\n{file}\n![Wave](https://media.example/s.png)\n![think](https://c.example/e.png)");
        // The person's link changed; the file and the sticker are still there (with a new signature).
        let edited = json!({
            "content": "https://new.example/page",
            "attachments": [{ "url": "https://cdn.discordapp.com/attachments/1/2/big.mp4?ex=cc&hm=dd" }],
            "sticker_items": [{ "id": "5", "name": "Wave" }],
        });
        let stickers = vec!["![Wave](https://media.example/s.png)".to_string()];
        let kept = added_lines(&old, &edited, &stickers, "https://new.example/page");
        assert_eq!(kept, vec![file, "![Wave](https://media.example/s.png)"]);
        // Without the files and stickers in the edit, lines that look added are kept.
        let partial = json!({ "content": "https://new.example/page" });
        assert_eq!(added_lines(&old, &partial, &[], "https://new.example/page").len(), 4);
    }

    #[test]
    fn a_member_is_asked_again_after_a_while() {
        assert!(still_fresh(1_000, 1_000));
        assert!(still_fresh(1_000, 1_000 + MEMBER_FRESH - 1));
        assert!(!still_fresh(1_000, 1_000 + MEMBER_FRESH));
        // A clock set back doesn't keep one for good.
        assert!(!still_fresh(1_000, 999));
    }

    #[test]
    fn discord_text_is_written_as_wyvrn_shows_it() {
        let message = json!({
            "content": "hi <@123> and <@!124>, see <#9> <@&5> <@&6> <:wave:77> <a:dance:78> <t:1700000000:R>",
            "mentions": [{ "id": "123", "username": "ann", "global_name": "Ann" }, { "id": "124", "username": "bo", "member": { "nick": "Bobby" } }],
            "attachments": [{ "url": "https://cdn.discordapp.com/a.png" }],
            "sticker_items": [{ "name": "Hello" }]
        });
        let roles = HashMap::from([("5".to_string(), "Mods".to_string())]);
        let picture = format!("https://stickers.example/storm/{}.png", "a".repeat(32));
        let emoji = HashMap::from([("name:dance".to_string(), format!("![dance]({picture})")), ("id:77".to_string(), format!("![hello]({picture})"))]);
        assert_eq!(render_discord(&message, &roles, &emoji), format!("hi @Ann and @Bobby, see #channel @Mods @role ![hello]({picture}) ![dance]({picture}) <t:1700000000:R>"));
        assert_eq!(render_discord(&json!({ "content": "a < b > c" }), &HashMap::new(), &HashMap::new()), "a < b > c");
    }

    #[test]
    fn custom_emoji_go_to_discord_as_its_own_or_as_a_named_link() {
        let wave = format!("https://stickers.example/storm/{}.png", "a".repeat(32));
        let cat = format!("https://stickers.example/storm/{}.gif", "b".repeat(32));
        let theirs = [json!({ "id": "77", "name": "Wave" }), json!({ "id": "78", "name": "party", "animated": true }), json!({ "id": "79", "name": "cat", "available": false })];
        // The server's own of the same name; else a link named for it, that shows
        // the picture only where it is all the post says.
        assert_eq!(emoji_for_discord(&format!("hi ![wave]({wave}) and ![cat]({cat})"), &theirs), format!("hi <:Wave:77> and [:cat:](<{cat}>)"));
        assert_eq!(emoji_for_discord(&format!(" ![cat]({cat}) "), &theirs), format!(" [:cat:]({cat}) "));
        assert_eq!(emoji_for_discord(&format!("![party]({wave})"), &theirs), "<a:party:78>");
        // A shortcode with capitals (stickers/1.0 allows them) is one too.
        assert_eq!(emoji_for_discord(&format!("![WAVE]({wave})"), &theirs), "<:Wave:77>");
        // Code, and pictures that aren't custom emoji, are left alone.
        let code = format!("`![wave]({wave})` and ```\n![wave]({wave})\n```");
        assert_eq!(emoji_for_discord(&code, &theirs), code);
        let photo = "see ![wave](https://example.com/photo.png) and ![](x) !";
        assert_eq!(emoji_for_discord(photo, &theirs), photo);
        assert!(!written_emoji_in(photo));
    }

    #[test]
    fn a_gif_s_page_is_sent_on_as_its_picture() {
        let page = "https://klipy.com/gifs/markiplier-smash";
        let picture = "https://static2.klipy.com/ii/4493/25/63/UYblMQwsHEz24SVnqvoM.webp";
        let embed = json!({ "type": "gifv", "url": page, "thumbnail": { "url": picture }, "video": { "url": "https://static2.klipy.com/ii/4493/25/63/li9hJlrXfyDbxi.mp4" } });
        let message = json!({ "content": page, "embeds": [embed] });
        assert_eq!(render_discord(&message, &HashMap::new(), &HashMap::new()), picture);
        // Not yet previewed; said with words; a picture elsewhere.
        assert_eq!(render_discord(&json!({ "content": page }), &HashMap::new(), &HashMap::new()), page);
        let with_words = json!({ "content": format!("{page} lol"), "embeds": [embed] });
        assert_eq!(render_discord(&with_words, &HashMap::new(), &HashMap::new()), format!("{page} lol"));
        let elsewhere = json!({ "content": page, "embeds": [{ "type": "gifv", "url": page, "thumbnail": { "url": "https://evil.example/x.gif" } }] });
        assert_eq!(render_discord(&elsewhere, &HashMap::new(), &HashMap::new()), page);
    }

    #[test]
    fn a_storm_s_emoji_and_stickers_are_read_from_its_packs() {
        let file = format!("{}.webp", "c".repeat(32));
        let pack = json!({ "kind": "emoji", "stickers": [{ "shortcode": "wave", "file": file }, { "shortcode": "Bad Code", "file": file }, { "shortcode": "nofile" }, { "shortcode": "odd", "file": "../x.png" }] });
        let (emoji, stickers) = read_pack("https://stickers.example/storm", &pack);
        assert_eq!(emoji, vec![("wave".to_string(), format!("https://stickers.example/storm/{file}"))]);
        assert!(stickers.is_empty());
        let sha256 = format!("{}{}", "c".repeat(32), "d".repeat(32));
        let pack = json!({ "kind": "sticker", "stickers": [{ "id": "c".repeat(32), "file": file, "media_type": "image/webp", "width": 320, "height": 320, "sha256": sha256, "animated": true, "emoji": "🙂" }] });
        let (emoji, stickers) = read_pack("https://stickers.example/s", &pack);
        assert!(emoji.is_empty());
        let (item, attachment) = wyvrn_sticker(&stickers[0].1).unwrap();
        assert_eq!(item, json!({ "attachment": "s", "kind": "sticker", "sticker": { "pack": "https://stickers.example/s", "id": "c".repeat(32), "file": file, "media_type": "image/webp", "width": 320, "height": 320, "sha256": sha256, "animated": true, "emoji": "🙂" } }));
        assert_eq!(attachment["data"]["links"][0], format!("https://stickers.example/s/{file}"));
        // The picture's multihash (sha2-256), as the app writes a sticker's.
        let hash = bs58::decode(attachment["data"]["hash"].as_str().unwrap()).into_vec().unwrap();
        assert_eq!(&hash[..2], &[0x12, 0x20]);
        assert_eq!(hash[2], 0xcc);
    }

    #[test]
    fn a_discord_sticker_s_picture_is_where_its_kind_is() {
        let at = |format: i64| sticker_picture(&json!({ "id": "123", "format_type": format }), "https://cdn", "https://media").map(|(url, kind, _)| (url, kind));
        assert_eq!(at(1), Some(("https://cdn/stickers/123.png".into(), "image/png")));
        assert_eq!(at(2), Some(("https://cdn/stickers/123.png".into(), "image/png")));
        assert_eq!(at(4), Some(("https://media/stickers/123.gif".into(), "image/gif")));
        assert_eq!(at(3), None);
        assert_eq!(sticker_picture(&json!({ "id": "../x", "format_type": 1 }), "https://cdn", "https://media"), None);
    }

    #[test]
    fn a_file_without_a_name_is_named_so_discord_shows_it() {
        let sticker = json!({ "kind": "sticker", "sticker": { "file": "x.gif" } });
        assert_eq!(name_on_discord(&json!({ "media_type": "image/gif" }), &sticker), "sticker.gif");
        assert_eq!(name_on_discord(&json!({ "media_type": "image/png", "filename": "" }), &json!({})), "file.png");
        assert_eq!(name_on_discord(&json!({ "media_type": "image/png", "filename": "shot" }), &json!({})), "shot.png");
        assert_eq!(name_on_discord(&json!({ "media_type": "image/png", "filename": "shot.PNG" }), &json!({})), "shot.PNG");
        assert_eq!(name_on_discord(&json!({ "media_type": "application/pdf", "filename": "notes" }), &json!({})), "notes");
    }

    #[test]
    fn a_wyvrn_post_says_what_isnt_sent_and_fits() {
        assert_eq!(render_wyvrn("look", &footer(2)), "look\n-# 📎 2 more files on Wyvrn");
        assert_eq!(footer_of("look\n-# 📎 2 more files on Wyvrn"), "-# 📎 2 more files on Wyvrn");
        let long = render_wyvrn(&"x".repeat(3000), &footer(1));
        assert_eq!(long.chars().count(), MAX_CONTENT);
        assert!(long.ends_with("-# 📎 1 more file on Wyvrn"));
        assert_eq!(render_wyvrn(&"x".repeat(3000), "").chars().count(), MAX_CONTENT);
    }

    #[test]
    fn a_poll_is_asked_on_discord_for_as_long() {
        let poll = json!({ "question": "Lunch?", "answers": [{ "id": "a", "text": "Pizza", "emoji": "🍕" }, { "id": "b", "text": "Soup" }], "multiple": true, "ends_at": 1000 + 5400 });
        assert_eq!(
            discord_poll(&poll, 1000),
            Some(json!({ "question": { "text": "Lunch?" }, "answers": [{ "poll_media": { "text": "Pizza", "emoji": { "name": "🍕" } } }, { "poll_media": { "text": "Soup" } }], "duration": 2, "allow_multiselect": true }))
        );
        assert_eq!(discord_poll(&json!({ "question": "One?", "answers": [{ "text": "Only" }] }), 0), None);
        assert_eq!(discord_poll(&Value::Null, 0), None);
    }

    #[test]
    fn a_discord_poll_is_asked_here_until_it_ends_there() {
        let poll = json!({
            "question": { "text": "Lunch?" },
            "answers": [
                { "answer_id": 1, "poll_media": { "text": "Pizza", "emoji": { "id": null, "name": "🍕" } } },
                { "answer_id": 2, "poll_media": { "text": "Soup", "emoji": { "id": "123", "name": "soup" } } },
                { "answer_id": 3, "poll_media": { "emoji": { "name": "🥗" } } },
                { "answer_id": 4, "poll_media": { "emoji": { "id": "9", "name": "custom" } } }
            ],
            "expiry": "1970-01-01T02:00:00+00:00",
            "allow_multiselect": true,
            "layout_type": 1
        });
        assert_eq!(
            wyvrn_poll(&poll, 0),
            Some(json!({ "question": "Lunch?", "answers": [{ "id": "1", "text": "Pizza", "emoji": "🍕" }, { "id": "2", "text": "Soup" }, { "id": "3", "text": "🥗", "emoji": "🥗" }], "multiple": true, "ends_at": 7200 }))
        );
        // Ending sooner than a community takes (it arrived late), or with no end
        // said: kept within an hour and 32 days.
        let soon = json!({ "question": { "text": "Now?" }, "answers": [{ "poll_media": { "text": "Yes" } }, { "poll_media": { "text": "No" } }], "expiry": "1970-01-01T00:10:00Z" });
        let read = wyvrn_poll(&soon, 0).unwrap();
        assert_eq!(read["ends_at"], 3660);
        assert_eq!(read["answers"][1]["id"], "2");
        assert_eq!(read["multiple"], false);
        assert_eq!(wyvrn_poll(&json!({ "question": { "text": "Now?" }, "answers": soon["answers"] }), 0).unwrap()["ends_at"], 86_400);
        assert_eq!(wyvrn_poll(&json!({ "question": { "text": "One?" }, "answers": [{ "poll_media": { "text": "Only" } }] }), 0), None);
        assert_eq!(wyvrn_poll(&json!({ "question": { "text": " " }, "answers": soon["answers"] }), 0), None);
        assert_eq!(wyvrn_poll(&Value::Null, 0), None);
    }

    #[test]
    fn channels_pair_with_their_like_and_match_by_name() {
        assert!(fits(&json!({ "kind": "text" }), &json!({ "type": 0 })));
        assert!(fits(&json!({}), &json!({ "type": 5 })));
        assert!(fits(&json!({ "kind": "forum" }), &json!({ "type": 15 })));
        assert!(!fits(&json!({ "kind": "forum" }), &json!({ "type": 0 })));
        assert!(!fits(&json!({}), &json!({ "type": 15 })));
        assert!(!fits(&json!({ "closed": true }), &json!({ "type": 0 })));
        assert!(same_name("Off Topic", "off-topic"));
        assert!(!same_name("general", "general-2"));
    }

    #[test]
    fn who_may_ping_any_role_is_read_from_their_roles() {
        let roles = [json!({ "id": "g", "permissions": "0" }), json!({ "id": "mod", "permissions": (1u64 << 17).to_string() })];
        assert_ne!(server_permissions("g", &["mod"], &roles) & MENTION_EVERYONE, 0);
        assert_eq!(server_permissions("g", &[], &roles) & MENTION_EVERYONE, 0);
    }

    #[test]
    fn names_are_as_discord_shows_them() {
        assert_eq!(shown_name(&json!({ "username": "ann", "global_name": "Ann" }), &json!({ "nick": "Annie" })), "Annie");
        assert_eq!(shown_name(&json!({ "username": "ann", "global_name": null }), &Value::Null), "ann");
    }

    #[test]
    fn only_unicode_emoji_cross() {
        assert!(is_unicode_emoji("👍"));
        assert!(is_unicode_emoji("❤️"));
        assert!(!is_unicode_emoji(":wave:"));
        assert!(!is_unicode_emoji("pepe"));
    }

    /// The profile it sends is one a community reads, picture and all, with the
    /// same reader the community server uses (user-profile/1.0's `displayPicture`).
    #[test]
    fn its_profile_carries_its_name_and_picture_as_a_community_reads_them() {
        use wyvrn_service::profile::{Change, Field};
        let agent = didcomm_agent::Agent::with_endpoint(didcomm_agent::Identity::generate().unwrap(), "http://127.0.0.1:1/").unwrap();
        let bridge = super::Bridge::new(agent, crate::store::Store::scratch().unwrap(), None, "Discord Bridge", "An unofficial bridge");
        let message = bridge.profile_message();
        assert_eq!(message["body"]["profile"]["bot"], true);
        let change = Change::read(&message).unwrap();
        assert_eq!(change.name, Field::Set("Discord Bridge".to_string()));
        match change.picture {
            Field::Set(read) => assert_eq!(read.media_type, "image/png"),
            other => panic!("no picture: {other:?}"),
        }
    }
}
