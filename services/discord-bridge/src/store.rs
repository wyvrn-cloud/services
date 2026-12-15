//! What the bridge keeps: the communities it is in, the Discord server linked to
//! each, the channels paired, and which post is which message on the other side.
//! Nothing of what is said, but the last text it sent each copy (to know an edit
//! from a reaction).

use wyvrn_service::db::{Db, Location, Schema, MYSQL_DID, MYSQL_TABLE};
use serde_json::Value;
use wyvrn_service::params;

const SQLITE: &str = "
CREATE TABLE IF NOT EXISTS communities (did TEXT PRIMARY KEY, name TEXT, joined_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS links (community TEXT PRIMARY KEY, guild TEXT NOT NULL, guild_name TEXT, at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS link_codes (code TEXT PRIMARY KEY, community TEXT NOT NULL, at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS pairs (community TEXT NOT NULL, channel TEXT NOT NULL, discord_channel TEXT NOT NULL UNIQUE, webhook_id TEXT NOT NULL, webhook_token TEXT NOT NULL, at INTEGER NOT NULL, PRIMARY KEY (community, channel));
CREATE TABLE IF NOT EXISTS copies (community TEXT NOT NULL, post TEXT NOT NULL, discord_channel TEXT NOT NULL, discord_message TEXT NOT NULL, from_discord INTEGER NOT NULL, content TEXT, at INTEGER NOT NULL, PRIMARY KEY (community, post));
CREATE INDEX IF NOT EXISTS copies_message ON copies (discord_message);
CREATE TABLE IF NOT EXISTS threads (community TEXT NOT NULL, root TEXT NOT NULL, discord_thread TEXT NOT NULL, PRIMARY KEY (community, root));
CREATE INDEX IF NOT EXISTS threads_discord ON threads (discord_thread);
CREATE TABLE IF NOT EXISTS reactions (community TEXT NOT NULL, post TEXT NOT NULL, user_id TEXT NOT NULL, emoji TEXT NOT NULL, PRIMARY KEY (community, post, user_id, emoji));
CREATE TABLE IF NOT EXISTS own_reactions (community TEXT NOT NULL, post TEXT NOT NULL, emoji TEXT NOT NULL, PRIMARY KEY (community, post, emoji));
CREATE TABLE IF NOT EXISTS avatars (community TEXT NOT NULL, user_id TEXT NOT NULL, hash TEXT NOT NULL, avatar TEXT NOT NULL, PRIMARY KEY (community, user_id));
CREATE TABLE IF NOT EXISTS events (community TEXT NOT NULL, event_id TEXT NOT NULL, guild TEXT NOT NULL, discord_event TEXT NOT NULL UNIQUE, from_discord INTEGER NOT NULL, mode TEXT NOT NULL, occurrence_end INTEGER NOT NULL, seen TEXT NOT NULL, wyvrn_image TEXT, discord_image TEXT, cancelled INTEGER NOT NULL, at INTEGER NOT NULL, PRIMARY KEY (community, event_id));
CREATE TABLE IF NOT EXISTS open_pages (instance TEXT PRIMARY KEY, community TEXT NOT NULL, opener TEXT, note TEXT, at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS old_webhooks (community TEXT NOT NULL, webhook_id TEXT NOT NULL, at INTEGER NOT NULL, PRIMARY KEY (community, webhook_id));
";

fn schema() -> Schema {
    static MYSQL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let mysql = MYSQL.get_or_init(|| {
        format!(
            "CREATE TABLE IF NOT EXISTS communities (did {MYSQL_DID} NOT NULL, name VARCHAR(255), joined_at BIGINT NOT NULL, PRIMARY KEY (did(255))) {MYSQL_TABLE};
CREATE TABLE IF NOT EXISTS links (community {MYSQL_DID} NOT NULL, guild VARCHAR(32) NOT NULL, guild_name VARCHAR(255), at BIGINT NOT NULL, PRIMARY KEY (community(255))) {MYSQL_TABLE};
CREATE TABLE IF NOT EXISTS link_codes (code VARCHAR(32) NOT NULL PRIMARY KEY, community {MYSQL_DID} NOT NULL, at BIGINT NOT NULL) {MYSQL_TABLE};
CREATE TABLE IF NOT EXISTS pairs (community {MYSQL_DID} NOT NULL, channel VARCHAR(64) NOT NULL, discord_channel VARCHAR(32) NOT NULL UNIQUE, webhook_id VARCHAR(32) NOT NULL, webhook_token VARCHAR(255) NOT NULL, at BIGINT NOT NULL, PRIMARY KEY (community(200), channel)) {MYSQL_TABLE};
CREATE TABLE IF NOT EXISTS copies (community {MYSQL_DID} NOT NULL, post VARCHAR(64) NOT NULL, discord_channel VARCHAR(32) NOT NULL, discord_message VARCHAR(32) NOT NULL, from_discord TINYINT NOT NULL, content MEDIUMTEXT, at BIGINT NOT NULL, PRIMARY KEY (community(200), post), KEY copies_message (discord_message)) {MYSQL_TABLE};
CREATE TABLE IF NOT EXISTS threads (community {MYSQL_DID} NOT NULL, root VARCHAR(64) NOT NULL, discord_thread VARCHAR(32) NOT NULL, PRIMARY KEY (community(200), root), KEY threads_discord (discord_thread)) {MYSQL_TABLE};
CREATE TABLE IF NOT EXISTS reactions (community {MYSQL_DID} NOT NULL, post VARCHAR(64) NOT NULL, user_id VARCHAR(32) NOT NULL, emoji VARCHAR(64) NOT NULL, PRIMARY KEY (community(200), post, user_id, emoji)) {MYSQL_TABLE};
CREATE TABLE IF NOT EXISTS own_reactions (community {MYSQL_DID} NOT NULL, post VARCHAR(64) NOT NULL, emoji VARCHAR(64) NOT NULL, PRIMARY KEY (community(200), post, emoji)) {MYSQL_TABLE};
CREATE TABLE IF NOT EXISTS avatars (community {MYSQL_DID} NOT NULL, user_id VARCHAR(32) NOT NULL, hash VARCHAR(64) NOT NULL, avatar TEXT NOT NULL, PRIMARY KEY (community(200), user_id)) {MYSQL_TABLE};
CREATE TABLE IF NOT EXISTS events (community {MYSQL_DID} NOT NULL, event_id VARCHAR(64) NOT NULL, guild VARCHAR(32) NOT NULL, discord_event VARCHAR(32) NOT NULL UNIQUE, from_discord TINYINT NOT NULL, mode VARCHAR(8) NOT NULL, occurrence_end BIGINT NOT NULL, seen MEDIUMTEXT NOT NULL, wyvrn_image VARCHAR(128), discord_image VARCHAR(64), cancelled TINYINT NOT NULL, at BIGINT NOT NULL, PRIMARY KEY (community(200), event_id)) {MYSQL_TABLE};
CREATE TABLE IF NOT EXISTS open_pages (instance VARCHAR(128) NOT NULL PRIMARY KEY, community {MYSQL_DID} NOT NULL, opener {MYSQL_DID}, note TEXT, at BIGINT NOT NULL, KEY open_pages_at (at)) {MYSQL_TABLE};
CREATE TABLE IF NOT EXISTS old_webhooks (community {MYSQL_DID} NOT NULL, webhook_id VARCHAR(32) NOT NULL, at BIGINT NOT NULL, PRIMARY KEY (community(200), webhook_id)) {MYSQL_TABLE};"
        )
    });
    Schema { sqlite: SQLITE, mysql }
}

/// A Wyvrn channel paired with a Discord channel, and the webhook its posts go
/// to Discord through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pair {
    pub community: String,
    pub channel: String,
    pub discord_channel: String,
    pub webhook_id: String,
    pub webhook_token: String,
}

/// A post and its copy on the other side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Copy {
    pub community: String,
    pub post: String,
    pub discord_channel: String,
    pub discord_message: String,
    /// Said on Discord first (the post is the copy), or here (the message is).
    pub from_discord: bool,
    /// What the copy was last made to say.
    pub content: Option<String>,
}

/// A Wyvrn event and the Discord event that is it on the other side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventPair {
    pub community: String,
    pub event_id: String,
    pub guild: String,
    pub discord_event: String,
    /// Made on Discord first (the Wyvrn event is the copy).
    pub from_discord: bool,
    /// How it is on Discord (`crate::events::Mode`): `once`, `repeat` or `next`.
    pub mode: String,
    /// Where the occurrence on Discord ends (seconds): for `next`, when to move on.
    pub occurrence_end: i64,
    /// The Discord event as the bridge last saw it (`crate::events::fingerprint`),
    /// to tell a change from the echo of its own.
    pub seen: String,
    /// The cover's hash on Wyvrn, and on Discord, as last carried over.
    pub wyvrn_image: Option<String>,
    pub discord_image: Option<String>,
    pub cancelled: bool,
}

pub struct Store {
    db: Db,
}

fn pair_from(row: &wyvrn_service::db::Row) -> wyvrn_service::db::Result<Pair> {
    Ok(Pair { community: row.get(0)?, channel: row.get(1)?, discord_channel: row.get(2)?, webhook_id: row.get(3)?, webhook_token: row.get(4)? })
}

fn copy_from(row: &wyvrn_service::db::Row) -> wyvrn_service::db::Result<Copy> {
    Ok(Copy { community: row.get(0)?, post: row.get(1)?, discord_channel: row.get(2)?, discord_message: row.get(3)?, from_discord: row.get::<i64>(4)? != 0, content: row.get(5)? })
}

fn event_from(row: &wyvrn_service::db::Row) -> wyvrn_service::db::Result<EventPair> {
    Ok(EventPair {
        community: row.get(0)?,
        event_id: row.get(1)?,
        guild: row.get(2)?,
        discord_event: row.get(3)?,
        from_discord: row.get::<i64>(4)? != 0,
        mode: row.get(5)?,
        occurrence_end: row.get(6)?,
        seen: row.get(7)?,
        wyvrn_image: row.get(8)?,
        discord_image: row.get(9)?,
        cancelled: row.get::<i64>(10)? != 0,
    })
}

const EVENT: &str = "SELECT community, event_id, guild, discord_event, from_discord, mode, occurrence_end, seen, wyvrn_image, discord_image, cancelled FROM events";
const PAIR: &str = "SELECT community, channel, discord_channel, webhook_id, webhook_token FROM pairs";
const COPY: &str = "SELECT community, post, discord_channel, discord_message, from_discord, content FROM copies";

impl Store {
    pub fn open(location: &Location) -> anyhow::Result<Self> {
        Ok(Self { db: Db::open(location, &schema(), "discord-bridge")? })
    }

    pub fn scratch() -> anyhow::Result<Self> {
        Ok(Self { db: Db::scratch(&schema())? })
    }

    // Communities.

    pub fn joined(&self, did: &str, name: Option<&str>, now: i64) -> anyhow::Result<()> {
        let mut db = self.db.lock();
        db.execute("DELETE FROM communities WHERE did = ?1", params![did])?;
        db.execute("INSERT INTO communities (did, name, joined_at) VALUES (?1, ?2, ?3)", params![did, name, now])?;
        Ok(())
    }

    pub fn communities(&self) -> anyhow::Result<Vec<(String, Option<String>)>> {
        Ok(self.db.lock().query("SELECT did, name FROM communities ORDER BY joined_at", params![], |row| Ok((row.get(0)?, row.get(1)?)))?)
    }

    pub fn is_community(&self, did: &str) -> anyhow::Result<bool> {
        Ok(self.db.lock().query_row("SELECT did FROM communities WHERE did = ?1", params![did], |row| row.get::<String>(0))?.is_some())
    }

    pub fn community_name(&self, did: &str) -> anyhow::Result<Option<String>> {
        Ok(self.db.lock().query_row("SELECT name FROM communities WHERE did = ?1", params![did], |row| row.get::<Option<String>>(0))?.flatten())
    }

    // Linking a Discord server.

    pub fn add_code(&self, code: &str, community: &str, now: i64) -> anyhow::Result<()> {
        let mut db = self.db.lock();
        db.execute("DELETE FROM link_codes WHERE community = ?1 OR at < ?2", params![community, now - CODE_LASTS])?;
        db.execute("INSERT INTO link_codes (code, community, at) VALUES (?1, ?2, ?3)", params![code, community, now])?;
        Ok(())
    }

    /// The community a code is for, while it lasts: taken, once.
    pub fn take_code(&self, code: &str, now: i64) -> anyhow::Result<Option<String>> {
        let mut db = self.db.lock();
        let found = db.query_row("SELECT community, at FROM link_codes WHERE code = ?1", params![code], |row| Ok((row.get::<String>(0)?, row.get::<i64>(1)?)))?;
        db.execute("DELETE FROM link_codes WHERE code = ?1", params![code])?;
        Ok(found.filter(|(_, at)| now - at < CODE_LASTS).map(|(community, _)| community))
    }

    pub fn code_of(&self, community: &str, now: i64) -> anyhow::Result<Option<String>> {
        Ok(self.db.lock().query_row("SELECT code FROM link_codes WHERE community = ?1 AND at >= ?2", params![community, now - CODE_LASTS], |row| row.get(0))?)
    }

    pub fn link(&self, community: &str, guild: &str, guild_name: Option<&str>, now: i64) -> anyhow::Result<()> {
        let mut db = self.db.lock();
        db.execute("DELETE FROM links WHERE community = ?1", params![community])?;
        db.execute("INSERT INTO links (community, guild, guild_name, at) VALUES (?1, ?2, ?3, ?4)", params![community, guild, guild_name, now])?;
        Ok(())
    }

    /// The Discord server linked to a community: `(id, name)`.
    pub fn linked(&self, community: &str) -> anyhow::Result<Option<(String, Option<String>)>> {
        Ok(self.db.lock().query_row("SELECT guild, guild_name FROM links WHERE community = ?1", params![community], |row| Ok((row.get(0)?, row.get(1)?)))?)
    }

    /// Unlinked: its pairs go with it.
    pub fn unlink(&self, community: &str) -> anyhow::Result<Vec<Pair>> {
        let pairs = self.pairs(community)?;
        for pair in &pairs {
            self.keep_old_webhook(pair)?;
        }
        let mut db = self.db.lock();
        db.execute("DELETE FROM links WHERE community = ?1", params![community])?;
        db.execute("DELETE FROM pairs WHERE community = ?1", params![community])?;
        db.execute("DELETE FROM events WHERE community = ?1", params![community])?;
        Ok(pairs)
    }

    /// Every community linked to a Discord server: `(community, guild)`.
    pub fn links(&self) -> anyhow::Result<Vec<(String, String)>> {
        Ok(self.db.lock().query("SELECT community, guild FROM links ORDER BY at", params![], |row| Ok((row.get(0)?, row.get(1)?)))?)
    }

    /// The community a Discord server is linked to.
    pub fn community_of_guild(&self, guild: &str) -> anyhow::Result<Option<String>> {
        Ok(self.db.lock().query_row("SELECT community FROM links WHERE guild = ?1 ORDER BY at DESC", params![guild], |row| row.get(0))?)
    }

    // Pairs.

    pub fn pair(&self, pair: &Pair, now: i64) -> anyhow::Result<()> {
        self.db.lock().execute(
            "INSERT INTO pairs (community, channel, discord_channel, webhook_id, webhook_token, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![pair.community, pair.channel, pair.discord_channel, pair.webhook_id, pair.webhook_token, now],
        )?;
        Ok(())
    }

    pub fn unpair(&self, community: &str, channel: &str) -> anyhow::Result<Option<Pair>> {
        let pair = self.pair_of(community, channel)?;
        if let Some(pair) = &pair {
            self.keep_old_webhook(pair)?;
        }
        self.db.lock().execute("DELETE FROM pairs WHERE community = ?1 AND channel = ?2", params![community, channel])?;
        Ok(pair)
    }

    pub fn pairs(&self, community: &str) -> anyhow::Result<Vec<Pair>> {
        Ok(self.db.lock().query(&format!("{PAIR} WHERE community = ?1 ORDER BY at"), params![community], pair_from)?)
    }

    pub fn pair_of(&self, community: &str, channel: &str) -> anyhow::Result<Option<Pair>> {
        Ok(self.db.lock().query_row(&format!("{PAIR} WHERE community = ?1 AND channel = ?2"), params![community, channel], pair_from)?)
    }

    pub fn pair_on_discord(&self, discord_channel: &str) -> anyhow::Result<Option<Pair>> {
        Ok(self.db.lock().query_row(&format!("{PAIR} WHERE discord_channel = ?1"), params![discord_channel], pair_from)?)
    }

    /// A webhook the bridge no longer posts by: what it posted is still a copy, to
    /// an import of the server's history ([`Self::webhooks_ever`]).
    fn keep_old_webhook(&self, pair: &Pair) -> anyhow::Result<()> {
        let mut db = self.db.lock();
        db.execute("DELETE FROM old_webhooks WHERE community = ?1 AND webhook_id = ?2", params![pair.community, pair.webhook_id])?;
        db.execute("INSERT INTO old_webhooks (community, webhook_id, at) VALUES (?1, ?2, ?3)", params![pair.community, pair.webhook_id, wyvrn_service::now()])?;
        Ok(())
    }

    /// Every webhook the bridge has posted by for a community, paired now or once:
    /// what an import of the Discord server's history passes over.
    pub fn webhooks_ever(&self, community: &str) -> anyhow::Result<Vec<String>> {
        let mut ids: Vec<String> = self.pairs(community)?.into_iter().map(|p| p.webhook_id).collect();
        for old in self.db.lock().query("SELECT webhook_id FROM old_webhooks WHERE community = ?1 ORDER BY at", params![community], |row| row.get::<String>(0))? {
            if !ids.contains(&old) {
                ids.push(old);
            }
        }
        Ok(ids)
    }

    /// Whether a webhook is one of the bridge's own: what it posts is a copy.
    pub fn is_own_webhook(&self, webhook_id: &str) -> anyhow::Result<bool> {
        Ok(self.db.lock().query_row("SELECT webhook_id FROM pairs WHERE webhook_id = ?1", params![webhook_id], |row| row.get::<String>(0))?.is_some())
    }

    // Copies.

    pub fn copied(&self, copy: &Copy, now: i64) -> anyhow::Result<()> {
        let mut db = self.db.lock();
        db.execute("DELETE FROM copies WHERE community = ?1 AND post = ?2", params![copy.community, copy.post])?;
        db.execute(
            "INSERT INTO copies (community, post, discord_channel, discord_message, from_discord, content, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![copy.community, copy.post, copy.discord_channel, copy.discord_message, copy.from_discord as i64, copy.content, now],
        )?;
        Ok(())
    }

    pub fn copy_of_post(&self, community: &str, post: &str) -> anyhow::Result<Option<Copy>> {
        Ok(self.db.lock().query_row(&format!("{COPY} WHERE community = ?1 AND post = ?2"), params![community, post], copy_from)?)
    }

    pub fn copy_of_message(&self, discord_message: &str) -> anyhow::Result<Option<Copy>> {
        Ok(self.db.lock().query_row(&format!("{COPY} WHERE discord_message = ?1"), params![discord_message], copy_from)?)
    }

    pub fn set_copy_content(&self, community: &str, post: &str, content: &str) -> anyhow::Result<()> {
        self.db.lock().execute("UPDATE copies SET content = ?3 WHERE community = ?1 AND post = ?2", params![community, post, content])?;
        Ok(())
    }

    // Threads.

    pub fn pair_thread(&self, community: &str, root: &str, discord_thread: &str) -> anyhow::Result<()> {
        let mut db = self.db.lock();
        db.execute("DELETE FROM threads WHERE community = ?1 AND root = ?2", params![community, root])?;
        db.execute("INSERT INTO threads (community, root, discord_thread) VALUES (?1, ?2, ?3)", params![community, root, discord_thread])?;
        Ok(())
    }

    pub fn discord_thread(&self, community: &str, root: &str) -> anyhow::Result<Option<String>> {
        Ok(self.db.lock().query_row("SELECT discord_thread FROM threads WHERE community = ?1 AND root = ?2", params![community, root], |row| row.get(0))?)
    }

    /// The Wyvrn thread a Discord thread is: `(community, root)`.
    pub fn wyvrn_thread(&self, discord_thread: &str) -> anyhow::Result<Option<(String, String)>> {
        Ok(self.db.lock().query_row("SELECT community, root FROM threads WHERE discord_thread = ?1", params![discord_thread], |row| Ok((row.get(0)?, row.get(1)?)))?)
    }

    // Reactions.

    /// A Discord user's reactions to a post, as they are after `emoji` was put on
    /// (`added`) or taken off.
    pub fn react(&self, community: &str, post: &str, user: &str, emoji: &str, added: bool) -> anyhow::Result<Vec<String>> {
        let mut db = self.db.lock();
        if added {
            db.execute("DELETE FROM reactions WHERE community = ?1 AND post = ?2 AND user_id = ?3 AND emoji = ?4", params![community, post, user, emoji])?;
            db.execute("INSERT INTO reactions (community, post, user_id, emoji) VALUES (?1, ?2, ?3, ?4)", params![community, post, user, emoji])?;
        } else {
            db.execute("DELETE FROM reactions WHERE community = ?1 AND post = ?2 AND user_id = ?3 AND emoji = ?4", params![community, post, user, emoji])?;
        }
        Ok(db.query("SELECT emoji FROM reactions WHERE community = ?1 AND post = ?2 AND user_id = ?3", params![community, post, user], |row| row.get(0))?)
    }

    /// How many on Discord put `emoji` on a post's copy (that the bridge knows of).
    pub fn discord_count(&self, community: &str, post: &str, emoji: &str) -> anyhow::Result<i64> {
        Ok(self.db.lock().query_value("SELECT COUNT(*) FROM reactions WHERE community = ?1 AND post = ?2 AND emoji = ?3", params![community, post, emoji])?)
    }

    /// The emoji the bridge's own Discord account put on a post's copy.
    pub fn own_reactions(&self, community: &str, post: &str) -> anyhow::Result<Vec<String>> {
        Ok(self.db.lock().query("SELECT emoji FROM own_reactions WHERE community = ?1 AND post = ?2", params![community, post], |row| row.get(0))?)
    }

    pub fn set_own_reaction(&self, community: &str, post: &str, emoji: &str, on: bool) -> anyhow::Result<()> {
        let mut db = self.db.lock();
        db.execute("DELETE FROM own_reactions WHERE community = ?1 AND post = ?2 AND emoji = ?3", params![community, post, emoji])?;
        if on {
            db.execute("INSERT INTO own_reactions (community, post, emoji) VALUES (?1, ?2, ?3)", params![community, post, emoji])?;
        }
        Ok(())
    }
}

impl Store {
    pub fn set_event(&self, event: &EventPair, now: i64) -> anyhow::Result<()> {
        let mut db = self.db.lock();
        db.execute("DELETE FROM events WHERE (community = ?1 AND event_id = ?2) OR discord_event = ?3", params![event.community, event.event_id, event.discord_event])?;
        db.execute(
            "INSERT INTO events (community, event_id, guild, discord_event, from_discord, mode, occurrence_end, seen, wyvrn_image, discord_image, cancelled, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![event.community, event.event_id, event.guild, event.discord_event, event.from_discord as i64, event.mode, event.occurrence_end, event.seen, event.wyvrn_image, event.discord_image, event.cancelled as i64, now],
        )?;
        Ok(())
    }

    pub fn event_of(&self, community: &str, event_id: &str) -> anyhow::Result<Option<EventPair>> {
        Ok(self.db.lock().query_row(&format!("{EVENT} WHERE community = ?1 AND event_id = ?2"), params![community, event_id], event_from)?)
    }

    pub fn event_on_discord(&self, discord_event: &str) -> anyhow::Result<Option<EventPair>> {
        Ok(self.db.lock().query_row(&format!("{EVENT} WHERE discord_event = ?1"), params![discord_event], event_from)?)
    }

    pub fn forget_event(&self, discord_event: &str) -> anyhow::Result<()> {
        self.db.lock().execute("DELETE FROM events WHERE discord_event = ?1", params![discord_event])?;
        Ok(())
    }

    /// A Discord account's picture as put at a community's files host, while it is
    /// still the picture whose hash is `hash` (Discord's).
    pub fn avatar_of(&self, community: &str, user: &str, hash: &str) -> anyhow::Result<Option<Value>> {
        let kept: Option<(String, String)> = self.db.lock().query_row("SELECT hash, avatar FROM avatars WHERE community = ?1 AND user_id = ?2", params![community, user], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(kept.filter(|(h, _)| h == hash).and_then(|(_, avatar)| serde_json::from_str(&avatar).ok()))
    }

    pub fn set_avatar(&self, community: &str, user: &str, hash: &str, avatar: &Value) -> anyhow::Result<()> {
        let mut db = self.db.lock();
        db.execute("DELETE FROM avatars WHERE community = ?1 AND user_id = ?2", params![community, user])?;
        db.execute("INSERT INTO avatars (community, user_id, hash, avatar) VALUES (?1, ?2, ?3, ?4)", params![community, user, hash, avatar.to_string()])?;
        Ok(())
    }
}

/// An admin page open (`crate::pages`): whose community, who opened it, and what
/// to say on it next (`(ok, said)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenPage {
    pub community: String,
    pub opener: Option<String>,
    pub note: Option<(bool, String)>,
}

impl Store {
    /// A page opened, or drawn again: kept (across restarts) until it is closed,
    /// or left unused for `PAGE_LASTS`.
    pub fn set_open_page(&self, instance: &str, page: &OpenPage, now: i64) -> anyhow::Result<()> {
        let note = page.note.as_ref().map(|(ok, said)| serde_json::json!([ok, said]).to_string());
        let mut db = self.db.lock();
        db.execute("DELETE FROM open_pages WHERE instance = ?1 OR at < ?2", params![instance, now - PAGE_LASTS])?;
        db.execute("INSERT INTO open_pages (instance, community, opener, note, at) VALUES (?1, ?2, ?3, ?4, ?5)", params![instance, page.community, page.opener, note, now])?;
        Ok(())
    }

    pub fn open_page(&self, instance: &str, now: i64) -> anyhow::Result<Option<OpenPage>> {
        let found = self.db.lock().query_row("SELECT community, opener, note FROM open_pages WHERE instance = ?1 AND at >= ?2", params![instance, now - PAGE_LASTS], |row| {
            Ok((row.get::<String>(0)?, row.get::<Option<String>>(1)?, row.get::<Option<String>>(2)?))
        })?;
        Ok(found.map(|(community, opener, note)| {
            let note = note.and_then(|n| serde_json::from_str::<(bool, String)>(&n).ok());
            OpenPage { community, opener, note }
        }))
    }

    pub fn close_page(&self, instance: &str) -> anyhow::Result<()> {
        self.db.lock().execute("DELETE FROM open_pages WHERE instance = ?1", params![instance])?;
        Ok(())
    }
}

/// How long an admin page left unused stays open, in seconds.
pub const PAGE_LASTS: i64 = 7 * 24 * 3600;

/// How long a code linking a Discord server lasts, in seconds.
pub const CODE_LASTS: i64 = 3600;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_links_once_while_it_lasts() {
        let store = Store::scratch().unwrap();
        store.add_code("ABC", "did:example:c", 100).unwrap();
        assert_eq!(store.code_of("did:example:c", 200).unwrap().as_deref(), Some("ABC"));
        assert_eq!(store.take_code("ABC", 200).unwrap().as_deref(), Some("did:example:c"));
        assert_eq!(store.take_code("ABC", 200).unwrap(), None);
        store.add_code("OLD", "did:example:c", 100).unwrap();
        assert_eq!(store.take_code("OLD", 100 + CODE_LASTS).unwrap(), None);
    }

    #[test]
    fn pairs_copies_and_reactions_are_kept() {
        let store = Store::scratch().unwrap();
        let pair = Pair { community: "c".into(), channel: "general".into(), discord_channel: "10".into(), webhook_id: "w".into(), webhook_token: "t".into() };
        store.pair(&pair, 1).unwrap();
        assert_eq!(store.pair_on_discord("10").unwrap(), Some(pair.clone()));
        assert!(store.is_own_webhook("w").unwrap());
        let copy = Copy { community: "c".into(), post: "p".into(), discord_channel: "10".into(), discord_message: "20".into(), from_discord: true, content: Some("hi".into()) };
        store.copied(&copy, 1).unwrap();
        assert_eq!(store.copy_of_message("20").unwrap(), Some(copy));
        assert_eq!(store.react("c", "p", "u1", "👍", true).unwrap(), vec!["👍".to_string()]);
        store.react("c", "p", "u2", "👍", true).unwrap();
        assert_eq!(store.discord_count("c", "p", "👍").unwrap(), 2);
        assert!(store.react("c", "p", "u1", "👍", false).unwrap().is_empty());
        store.link("c", "g", Some("Guild"), 1).unwrap();
        assert_eq!(store.links().unwrap(), vec![("c".to_string(), "g".to_string())]);
        assert_eq!(store.community_of_guild("g").unwrap().as_deref(), Some("c"));
        let event = EventPair { community: "c".into(), event_id: "evt-1".into(), guild: "g".into(), discord_event: "30".into(), from_discord: false, mode: "next".into(), occurrence_end: 9, seen: "{}".into(), wyvrn_image: Some("h".into()), discord_image: None, cancelled: false };
        store.set_event(&event, 1).unwrap();
        assert_eq!(store.event_on_discord("30").unwrap(), Some(event.clone()));
        // Moved on to another Discord event: the one row, under the new id.
        store.set_event(&EventPair { discord_event: "31".into(), ..event.clone() }, 2).unwrap();
        assert!(store.event_on_discord("30").unwrap().is_none());
        assert_eq!(store.event_of("c", "evt-1").unwrap().map(|e| e.discord_event).as_deref(), Some("31"));
        store.pair(&Pair { channel: "art".into(), discord_channel: "11".into(), webhook_id: "w2".into(), ..pair.clone() }, 2).unwrap();
        store.unpair("c", "art").unwrap();
        assert_eq!(store.webhooks_ever("c").unwrap(), vec!["w".to_string(), "w2".to_string()]);
        assert_eq!(store.unlink("c").unwrap(), vec![pair]);
        // Gone, and still the bridge's to an import.
        let mut ever = store.webhooks_ever("c").unwrap();
        ever.sort();
        assert_eq!(ever, vec!["w".to_string(), "w2".to_string()]);
        assert!(store.event_of("c", "evt-1").unwrap().is_none());
        assert!(store.pair_on_discord("10").unwrap().is_none());
    }

    #[test]
    fn an_open_page_is_kept_until_closed_or_left() {
        let store = Store::scratch().unwrap();
        let page = OpenPage { community: "c".into(), opener: Some("did:example:admin".into()), note: Some((false, "That can't be done here.".into())) };
        store.set_open_page("i-1", &page, 100).unwrap();
        assert_eq!(store.open_page("i-1", 200).unwrap(), Some(page.clone()));
        // Drawn again, with nothing to say: the one row, kept from then.
        store.set_open_page("i-1", &OpenPage { note: None, ..page.clone() }, 100 + PAGE_LASTS).unwrap();
        assert_eq!(store.open_page("i-1", 100 + PAGE_LASTS + 1).unwrap().map(|p| p.note), Some(None));
        // Left unused for long enough: gone.
        assert_eq!(store.open_page("i-1", 101 + 2 * PAGE_LASTS).unwrap(), None);
        store.set_open_page("i-2", &page, 1).unwrap();
        store.close_page("i-2").unwrap();
        assert_eq!(store.open_page("i-2", 1).unwrap(), None);
        assert_eq!(store.open_page("unknown", 1).unwrap(), None);
    }
}
