//! A bot's admin pages (bot-commands/1.0's "A bot's admin pages"; asked
//! 2026-12-04 for the Discord bridge): a bot's profile lists pages it adds to the
//! community's administration, each a workflow/1.0 template the bot runs. While
//! the bot is approved and holds `administrator`, members holding a page's
//! permission are offered it (`community`'s `bot_pages`, and `discover`), and open
//! it as they open the community's own (`start`, template `bot:<member>:<id>`).
//! The community passes each of their workflow messages on to the bot, with who
//! sent it by member id (`opener`), and the bot's answers back: the bot never
//! learns a DID from it, and the app talks to the community alone.
//!
//! What is open is kept in memory ([`Relays`]): a page is short-lived, and one left
//! open across a restart is opened again.

use std::collections::HashMap;
use std::sync::Mutex;

use serde_json::{json, Value};
use wyvrn_service::params;

use crate::community::{line, Community};
use crate::store::Store;

/// Where a page's template id starts: `bot:<member>:<id>`.
pub const PREFIX: &str = "bot:";
pub const MAX_PAGES: usize = 10;
const SECTIONS: &[&str] = &["bridges", "bots"];
/// How long a bot has to answer before it is answered for, in seconds.
pub const ANSWER_WITHIN: u64 = 10;
/// How long an open page is kept with nothing said on it, in seconds.
const OPEN_FOR: i64 = 6 * 3600;

fn is_name(text: &str) -> bool {
    (1..=32).contains(&text.len()) && text.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// A bot's admin pages as its profile gives them, checked: `None` for none that do.
pub fn pages_from(given: &Value) -> Option<Value> {
    let mut pages = Vec::new();
    for page in given.as_array()?.iter().take(MAX_PAGES) {
        let Some(id) = page["id"].as_str().filter(|id| is_name(id)) else { continue };
        let Some(name) = line(&page["name"], 50) else { continue };
        if pages.iter().any(|kept: &Value| kept["id"] == id) {
            continue;
        }
        let section = page["section"].as_str().filter(|s| SECTIONS.contains(s)).unwrap_or("bots");
        let permission = page["permission"].as_str().filter(|p| is_name(p)).unwrap_or("manage_community");
        let mut kept = json!({ "id": id, "name": name, "section": section, "permission": permission });
        if let Some(description) = line(&page["description"], 200) {
            kept["description"] = json!(description);
        }
        pages.push(kept);
    }
    (!pages.is_empty()).then(|| Value::Array(pages))
}

impl Store {
    /// The admin pages a bot member's profile lists, approved or not.
    pub fn bot_pages(&self, did: &str) -> wyvrn_service::db::Result<Option<Value>> {
        let found: Option<String> = self.db.lock().query_row("SELECT pages FROM bot_pages WHERE did = ?1", params![did], |row| row.get(0))?;
        Ok(found.and_then(|text| serde_json::from_str(&text).ok()))
    }

    pub fn set_bot_pages(&self, did: &str, pages: Option<&Value>, now: i64) -> wyvrn_service::db::Result<()> {
        let mut db = self.db.lock();
        match pages {
            Some(pages) => db.execute("INSERT OR REPLACE INTO bot_pages (did, pages, at) VALUES (?1, ?2, ?3)", params![did, pages.to_string(), now])?,
            None => db.execute("DELETE FROM bot_pages WHERE did = ?1", params![did])?,
        };
        Ok(())
    }

    /// Every bot member listing pages: `(did, pages)`.
    pub fn all_bot_pages(&self) -> wyvrn_service::db::Result<Vec<(String, Value)>> {
        let rows: Vec<(String, String)> = self.db.lock().query("SELECT did, pages FROM bot_pages", params![], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.into_iter().filter_map(|(did, pages)| serde_json::from_str(&pages).ok().map(|pages| (did, pages))).collect())
    }
}

/// What a page's items name to be drawn from the web, by the item's type: an app
/// draws a picture or a video as the page opens, and so its host would learn the
/// opener's address and when they looked (the app's workflow pages).
const DRAWN_FROM: &[(&str, &[&str])] = &[("image", &["url"]), ("tile", &["image", "url"]), ("video", &["video-url", "url"])];

/// A bot's answer with no picture or video named from the web left in it: only
/// a `data:` picture of its own. A bot never learns a DID from its pages, and it
/// mustn't learn the address of whoever opens one (security review 2026-12
/// (re-review), UI-R4, the server's side).
pub fn without_remote_media(said: &mut Value) {
    match said {
        Value::Object(fields) => {
            let drawn = fields.get("type").and_then(Value::as_str).and_then(|kind| DRAWN_FROM.iter().find(|(type_, _)| *type_ == kind)).map(|(_, keys)| *keys);
            for key in drawn.unwrap_or_default() {
                if fields.get(*key).is_some_and(|value| !value.as_str().is_some_and(|text| text.trim_start().get(..5).is_some_and(|scheme| scheme.eq_ignore_ascii_case("data:")))) {
                    fields.remove(*key);
                }
            }
            fields.values_mut().for_each(without_remote_media);
        }
        Value::Array(items) => items.iter_mut().for_each(without_remote_media),
        _ => {}
    }
}

/// One page of a bot's, as a member may open it.
#[derive(Debug, Clone)]
pub struct Page {
    pub bot: String,
    pub page: Value,
}

impl Community {
    /// What a profile says of a bot's admin pages, kept. Whether it changed.
    pub(crate) fn take_bot_pages(&self, sender: &str, profile: &Value, now: i64) -> anyhow::Result<bool> {
        if profile.get("bot").is_none() && profile.get("admin_pages").is_none() {
            return Ok(false);
        }
        let wanted = (profile["bot"] == true).then(|| pages_from(&profile["admin_pages"])).flatten();
        if self.store.bot_pages(sender)? == wanted {
            return Ok(false);
        }
        self.store.set_bot_pages(sender, wanted.as_ref(), now)?;
        Ok(true)
    }

    /// Whether `did` is a bot that may have pages here now: a joined member, approved,
    /// holding `administrator`.
    fn bot_may_have_pages(&self, did: &str) -> anyhow::Result<bool> {
        Ok(self.store.member(did)?.is_some_and(|m| m.joined) && self.store.bot_approved(did)? && self.powers(did)?.has("administrator"))
    }

    /// The bots' pages `did` may open: `(bot's DID, page)`.
    pub fn pages_for(&self, did: &str) -> anyhow::Result<Vec<Page>> {
        let powers = self.powers(did)?;
        let mut open = Vec::new();
        for (bot, pages) in self.store.all_bot_pages()? {
            if !self.bot_may_have_pages(&bot)? {
                continue;
            }
            for page in pages.as_array().into_iter().flatten() {
                if powers.has(page["permission"].as_str().unwrap_or("manage_community")) {
                    open.push(Page { bot: bot.clone(), page: page.clone() });
                }
            }
        }
        Ok(open)
    }

    /// `community`'s `bot_pages` for `did`: `{ template, bot, id, name, section, description? }`.
    pub fn bot_pages_body(&self, did: &str, now: i64) -> anyhow::Result<Vec<Value>> {
        let mut listed = Vec::new();
        for Page { bot, page } in self.pages_for(did)? {
            let member = self.store.member_id(&bot, now)?;
            let mut entry = json!({ "template": format!("{PREFIX}{member}:{}", page["id"].as_str().unwrap_or_default()), "bot": member, "id": page["id"], "name": page["name"], "section": page["section"] });
            if let Some(description) = page.get("description") {
                entry["description"] = description.clone();
            }
            listed.push(entry);
        }
        Ok(listed)
    }

    /// The page a template id names, if `did` may open it.
    pub fn page_named(&self, did: &str, template: &str) -> anyhow::Result<Option<Page>> {
        let Some((member, id)) = template.strip_prefix(PREFIX).and_then(|rest| rest.split_once(':')) else { return Ok(None) };
        let Some(bot) = self.store.did_of_member(member)? else { return Ok(None) };
        Ok(self.pages_for(did)?.into_iter().find(|page| page.bot == bot && page.page["id"] == id))
    }

    /// Who opened a page, as the bot is told: by DID here, a member id once sent
    /// (`masked_for`); with their name and every permission they hold.
    pub fn opener(&self, did: &str) -> anyhow::Result<Value> {
        let powers = self.powers(did)?;
        let mut opener = json!({ "member": did, "permissions": powers.listed() });
        if let Some(name) = self.store.member(did)?.and_then(|m| m.name) {
            opener["name"] = json!(name);
        }
        Ok(opener)
    }
}

/// A page open, by its instance id.
#[derive(Debug, Clone)]
pub struct Open {
    pub opener: String,
    pub bot: String,
    /// The thread its opener's `start` began, which everything the bot says unasked
    /// is sent on.
    pub thid: String,
    pub at: i64,
}

/// Something passed on to a bot, waiting for its answer, by the id it was sent as.
#[derive(Debug, Clone)]
pub struct Asked {
    pub instance: String,
    pub opener: String,
    pub bot: String,
    /// The id of the opener's message: the thread its answer goes on.
    pub thid: String,
}

/// What is open and asked, kept in memory.
#[derive(Default)]
pub struct Relays {
    open: Mutex<HashMap<String, Open>>,
    asked: Mutex<HashMap<String, Asked>>,
    /// Openers waiting on the connection for the answer (`return_route`), by the
    /// id of what was passed on.
    waiting: Mutex<HashMap<String, tokio::sync::oneshot::Sender<Value>>>,
}

impl Relays {
    pub fn open(&self, instance: &str, now: i64) -> Option<Open> {
        let mut open = self.open.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        open.retain(|_, page| now - page.at < OPEN_FOR);
        open.get(instance).cloned()
    }

    pub fn opened(&self, instance: &str, page: Open) {
        self.open.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(instance.to_string(), page);
    }

    pub fn touch(&self, instance: &str, now: i64) {
        if let Some(page) = self.open.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get_mut(instance) {
            page.at = now;
        }
    }

    pub fn closed(&self, instance: &str) {
        self.open.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(instance);
    }

    pub fn ask(&self, id: &str, asked: Asked) {
        self.asked.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(id.to_string(), asked);
    }

    /// The answer to `id` is to be handed to whoever waits on the connection.
    pub fn wait(&self, id: &str) -> tokio::sync::oneshot::Receiver<Value> {
        let (handed, taken) = tokio::sync::oneshot::channel();
        self.waiting.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(id.to_string(), handed);
        taken
    }

    /// The answer to `id`, to whoever waits for it on the connection; given back
    /// when nobody does (any longer).
    pub fn hand(&self, id: &str, answer: Value) -> Option<Value> {
        let waiter = self.waiting.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(id);
        match waiter {
            Some(waiter) => waiter.send(answer).err(),
            None => Some(answer),
        }
    }

    /// Nobody waits for the answer to `id` any longer.
    pub fn gave_up(&self, id: &str) {
        self.waiting.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(id);
    }

    /// The question `id` answered, taken off the list: once only, and only by the
    /// bot it was put to (`by`; `None` for whoever answers for it).
    pub fn answered(&self, id: &str, by: Option<&str>) -> Option<Asked> {
        let mut asked = self.asked.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if by.is_some_and(|by| asked.get(id).is_some_and(|a| a.bot != by)) {
            return None;
        }
        asked.remove(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_are_checked_as_the_profile_gives_them() {
        let pages = pages_from(&json!([
            { "id": "discord", "name": "Discord", "section": "bridges", "description": "Pair channels" },
            { "id": "discord", "name": "Again" },
            { "id": "Bad Id", "name": "Nope" },
            { "id": "other", "name": "Other", "section": "elsewhere", "permission": "manage_channels" },
            { "id": "nameless" }
        ]))
        .unwrap();
        assert_eq!(
            pages,
            json!([
                { "id": "discord", "name": "Discord", "section": "bridges", "permission": "manage_community", "description": "Pair channels" },
                { "id": "other", "name": "Other", "section": "bots", "permission": "manage_channels" }
            ])
        );
        assert_eq!(pages_from(&json!([])), None);
        assert_eq!(pages_from(&json!("x")), None);
    }

    #[test]
    fn a_bots_pictures_and_videos_from_the_web_are_left_out() {
        let mut said = json!({ "ui": { "type": "column", "children": [
            { "type": "image", "url": "https://bot.example/p.png?opener=m1", "label": "Chart" },
            { "type": "image", "url": "data:image/png;base64,AAAA" },
            { "type": "tile", "title": "Server", "image": "HTTP://bot.example/t.png", "url": "//bot.example/u.png" },
            { "type": "video", "video-url": "https://bot.example/v.mp4", "url": "https://bot.example/v2.mp4" },
            { "type": "web-link", "url": "https://bot.example/docs", "label": "Docs" },
            { "type": "row", "items": [{ "type": "image", "url": " https://bot.example/nested.png" }] }
        ] } });
        without_remote_media(&mut said);
        assert_eq!(
            said,
            json!({ "ui": { "type": "column", "children": [
                { "type": "image", "label": "Chart" },
                { "type": "image", "url": "data:image/png;base64,AAAA" },
                { "type": "tile", "title": "Server" },
                { "type": "video" },
                // (A link is opened by a tap, not drawn: kept.)
                { "type": "web-link", "url": "https://bot.example/docs", "label": "Docs" },
                { "type": "row", "items": [{ "type": "image" }] }
            ] } })
        );
    }

    #[test]
    fn an_answer_is_taken_once() {
        let relays = Relays::default();
        relays.ask("m1", Asked { instance: "i".into(), opener: "did:example:o".into(), bot: "did:example:b".into(), thid: "t".into() });
        assert!(relays.answered("m1", Some("did:example:other")).is_none());
        assert!(relays.answered("m1", Some("did:example:b")).is_some());
        assert!(relays.answered("m1", None).is_none());
        relays.opened("i", Open { opener: "o".into(), bot: "b".into(), thid: "t".into(), at: 0 });
        assert!(relays.open("i", 10).is_some());
        assert!(relays.open("i", OPEN_FOR + 1).is_none());
    }
}
