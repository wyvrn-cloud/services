//! Posts bridged from elsewhere (community/1.0's "Posts bridged from elsewhere";
//! asked 2026-12-04 for the Discord bridge): a bot that is a member both here and
//! of another service's server (a Discord server's) posts what is said there as it
//! is said, under the name of whoever said it there. The author is the outside
//! account, as an imported post's is (`did:wyvrn:tmp:discord:<id>`, the same
//! author as their imported history), or the member who claimed that account
//! (claims.rs). Its edits, its being taken back and the reactions to it there
//! follow it here, from the bot alone.
//!
//! Only an approved bot holding `administrator` bridges: it writes under names
//! that aren't its own.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::community::{line, Community};
use crate::discord_history::AUTHOR_PREFIX;
use crate::store::{Member, Post, Role};

/// The services posts are bridged from: their author's DIDs are made as
/// [`AUTHOR_PREFIX`] makes a Discord account's.
const FROM: &[&str] = &["discord"];

/// A post being bridged: who it is written as, and its `bridged`.
pub struct Bridged {
    pub author: Member,
    pub extra: Value,
    /// The post's id here: `<from>-<id>`, as its history imported would have.
    pub id: String,
}

/// An id on the other service: Discord's are numbers.
fn outside_id(value: &Value) -> Option<&str> {
    value.as_str().filter(|id| !id.is_empty() && id.len() <= 32 && id.chars().all(|c| c.is_ascii_digit()))
}

/// The bot that bridged a post, by DID, if it was bridged.
pub fn bridged_by(post: &Post) -> Option<&str> {
    post.extra.as_ref()?.get("bridged")?.get("by")?.as_str()
}

impl Community {
    /// Whether `did` may bridge another service's posts here.
    /// Says, in the community as told to a bot that bridges, which Discord channel,
    /// category and role each one here was brought in from: `discord`, the id
    /// there, as the Discord imports matched them (`discord_mapped`, else where a
    /// channel's history came from). What a bridge pairs or calls on by.
    pub fn add_discord_ids(&self, body: &mut Value) -> anyhow::Result<()> {
        let mut channels: HashMap<String, String> = HashMap::new();
        for (discord, local) in crate::discord_roles::channels_by_history(&self.store)? {
            channels.entry(local).or_insert(discord);
        }
        for mapped in self.store.discord_mapped("channel")? {
            if let Some(local) = mapped.local {
                channels.insert(local, mapped.discord_id);
            }
        }
        let roles: HashMap<String, String> = self.store.discord_mapped("role")?.into_iter().filter_map(|m| Some((m.local?, m.discord_id))).collect();
        let mark = |list: &mut Value, ids: &HashMap<String, String>, prefix: &str| {
            for entry in list.as_array_mut().into_iter().flatten() {
                let key = format!("{prefix}{}", entry["id"].as_str().unwrap_or_default());
                if let Some(discord) = ids.get(&key) {
                    entry["discord"] = json!(discord);
                }
            }
        };
        mark(&mut body["channels"], &channels, "");
        mark(&mut body["categories"], &channels, "category:");
        mark(&mut body["roles"], &roles, "");
        // Who is who there, and what the server's own emoji and stickers became.
        let mut accounts: Vec<(String, String)> = self.store.claimed_discord()?;
        for (did, summaries) in self.store.all_member_linked()? {
            for account in discord_accounts_in(&summaries) {
                if !accounts.iter().any(|(known, _)| *known == account) {
                    accounts.push((account, did.clone()));
                }
            }
        }
        let mut members = Vec::new();
        for (account, did) in accounts {
            if self.store.member(&did)?.is_some() {
                members.push(json!({ "account": account, "member": self.store.member_id(&did, wyvrn_service::now())? }));
            }
        }
        let mut expressions = Vec::new();
        if let Some(kept) = &self.expressions {
            for kind in ["emoji", "sticker"] {
                for mapped in self.store.discord_mapped(kind)? {
                    let Some((pack, file)) = mapped.local.as_deref().and_then(|local| local.split_once('/')) else { continue };
                    expressions.push(json!({ "id": mapped.discord_id, "kind": kind, "pack": kept.processor.link(pack), "file": file }));
                }
            }
        }
        body["discord"] = json!({ "members": members, "expressions": expressions });
        Ok(())
    }

    /// Keeps what an `import-expressions` run says each of a Discord server's own
    /// emoji and stickers became here (its `imported.json`: Discord id ->
    /// `{ kind, discord_name, pack, file }`), for a bridge to write them as these.
    /// How many it kept.
    pub fn keep_discord_expressions(store: &crate::store::Store, imported: &Value) -> anyhow::Result<usize> {
        let mut kept = 0;
        for (id, item) in imported.as_object().into_iter().flatten() {
            let kind = match item["kind"].as_str() {
                Some("sticker") => "sticker",
                Some(_) => "emoji",
                None => continue,
            };
            let (Some(pack), Some(file)) = (item["pack"].as_str(), item["file"].as_str()) else { continue };
            if !id.chars().all(|c| c.is_ascii_digit()) || pack.contains('/') || file.contains('/') {
                continue;
            }
            let name = item["discord_name"].as_str().unwrap_or_default().to_string();
            store.set_discord_mapped(kind, &crate::discord_roles::Mapped { discord_id: id.clone(), local: Some(format!("{pack}/{file}")), name, bot: None })?;
            kept += 1;
        }
        Ok(kept)
    }

    pub fn bridges(&self, did: &str) -> anyhow::Result<bool> {
        Ok(self.store.bot_approved(did)? && self.powers(did)?.has("administrator"))
    }

    /// Who an outside account is here: the member who claimed it, if they still
    /// are one (`true`), else the account itself as an author.
    fn outside_author(&self, id: &str) -> anyhow::Result<(String, bool)> {
        if let Some(claim) = self.store.claim(id)?.filter(|claim| claim.state == "claimed") {
            if self.store.member(&claim.did)?.is_some() {
                return Ok((claim.did, true));
            }
        }
        Ok((format!("{AUTHOR_PREFIX}{id}"), false))
    }

    /// A `post`'s `bridged`, checked: `None` where it has none.
    pub fn bridged_of(&self, sender: &str, body: &Value) -> anyhow::Result<Result<Option<Bridged>, (&'static str, String)>> {
        let Some(given) = body.get("bridged").filter(|b| !b.is_null()) else { return Ok(Ok(None)) };
        if !self.bridges(sender)? {
            return Ok(Err(("e.p.trust.not-authorized", "Only a bot holding Administrator bridges posts here.".into())));
        }
        let invalid = |why: &str| Ok(Err(("e.p.msg.invalid-bridged", why.to_string())));
        let Some(from) = given["from"].as_str().filter(|from| FROM.contains(from)) else { return invalid("Posts are bridged from Discord only.") };
        let (Some(id), Some(channel)) = (outside_id(&given["id"]), outside_id(&given["channel"])) else { return invalid("bridged needs the message's and the channel's ids there.") };
        let author = &given["author"];
        let (Some(author_id), Some(name)) = (outside_id(&author["id"]), line(&author["name"], 100)) else { return invalid("bridged needs who said it there: their id and name.") };
        let (did, claimed) = self.outside_author(author_id)?;
        let mut kept_author = json!({ "id": author_id, "name": name });
        if author["bot"] == true {
            kept_author["bot"] = json!(true);
        }
        if let Some(avatar) = author.get("avatar").filter(|a| a.is_object()) {
            kept_author["avatar"] = avatar.clone();
        }
        let mut extra = json!({ "from": from, "id": id, "channel": channel, "author": kept_author, "by": sender });
        if claimed {
            extra["claimed"] = json!(true);
        }
        let author = Member { did, role: Role::Member, name: (!claimed).then(|| name.clone()), joined: false, since: 0, delivered: 0, left_at: None };
        Ok(Ok(Some(Bridged { author, extra, id: format!("{from}-{id}") })))
    }

    /// Whose reactions a `reactions` with `as` sets: the outside account's (or the
    /// member's who claimed it). Refused from anyone who doesn't bridge.
    pub fn reactor_as(&self, sender: &str, body: &Value) -> anyhow::Result<Result<String, (&'static str, String)>> {
        if !self.bridges(sender)? {
            return Ok(Err(("e.p.trust.not-authorized", "Only a bot holding Administrator reacts as someone elsewhere.".into())));
        }
        let Some(id) = outside_id(&body["as"]["id"]) else {
            return Ok(Err(("e.p.msg.invalid-reaction", "as needs their id there.".into())));
        };
        Ok(Ok(self.outside_author(id)?.0))
    }
}

/// The Discord accounts (user ids) a member's linked accounts' summaries name.
fn discord_accounts_in(summaries: &Value) -> Vec<String> {
    summaries
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| s["platform"] == "discord")
        .filter_map(|s| outside_id(&s["account"]).map(str::to_string))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_server_s_own_emoji_and_stickers_became_is_kept() {
        let store = crate::store::Store::in_memory().unwrap();
        let imported = json!({
            "500775750010535967": { "kind": "emoji", "discord_name": "Frosty67Smile", "pack": "fort-emoji", "shortcode": "frosty67smile", "file": "edc1.png" },
            "600": { "kind": "sticker", "discord_name": "Coke Shakey", "pack": "fort-stickers", "file": "aa.gif" },
            "../x": { "kind": "emoji", "pack": "p", "file": "f.png" },
            "601": { "kind": "emoji", "pack": "../p", "file": "f.png" }
        });
        assert_eq!(Community::keep_discord_expressions(&store, &imported).unwrap(), 2);
        let emoji = store.discord_mapped("emoji").unwrap();
        assert_eq!((emoji.len(), emoji[0].local.as_deref(), emoji[0].name.as_str()), (1, Some("fort-emoji/edc1.png"), "Frosty67Smile"));
        assert_eq!(store.discord_mapped("sticker").unwrap()[0].local.as_deref(), Some("fort-stickers/aa.gif"));
        // Kept again, the same.
        assert_eq!(Community::keep_discord_expressions(&store, &imported).unwrap(), 2);
        assert_eq!(store.discord_mapped("emoji").unwrap().len(), 1);
    }

    #[test]
    fn a_member_s_discord_accounts_are_the_checked_ones() {
        let summaries = json!([{ "platform": "discord", "account": "80351110224678912" }, { "platform": "twitch", "account": "1" }, { "platform": "discord", "account": "name" }]);
        assert_eq!(discord_accounts_in(&summaries), vec!["80351110224678912".to_string()]);
    }
}
