//! The bridge's admin page (bot-commands/1.0's "A bot's admin pages"), a
//! workflow/1.0 template it runs, opened by a community's admins through the
//! community: link a Discord server (a code, which someone who manages that server
//! gives the bot there with `/wyvrn link`), then pair the community's channels
//! with the server's. Its steps are Workflow UI items, as the community's own
//! administration's are.
//!
//! Whoever opened it is the community's word (`opener`, member id and
//! permissions), taken only from a community the bridge is in (server.rs).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use wyvrn_service::now;

use crate::bridge::{fits, same_name, Bridge};
use crate::discord::{Discord, PAIRABLE};
use crate::store::{OpenPage, Pair};

/// The page's id, as the profile lists it.
pub const PAGE: &str = "discord";
pub const P: &str = "https://didcomm.org/workflow/1.0/";
/// What opening it takes, in the community.
const MAY: &[&str] = &["manage_community", "administrator"];

#[derive(Default)]
pub struct Pages {
    // The pages open (whose community, who opened it, what to say on it next)
    // are kept in the store, so that a restart doesn't close them.
    /// Pairing going on in the background, by community: how far it has got (or
    /// how it ended), said on the page until it is next drawn after it ended.
    pairing: Arc<Mutex<HashMap<String, Pairing>>>,
}

/// Channels being paired at once ("Pair the matching"), one webhook after
/// another: Discord limits how fast a bot makes them, so pairing a server's
/// worth takes minutes, longer than anyone waits for an answer.
#[derive(Debug, Clone)]
struct Pairing {
    total: usize,
    paired: Vec<String>,
    /// Ended: how (`Ok`, or the channel it stopped at and why).
    ended: Option<Result<(), String>>,
}

impl Pairing {
    fn said(&self) -> (bool, String) {
        let names = || self.paired.join(", ");
        match &self.ended {
            None => (true, format!("Pairing {} channels: {} done so far. Refresh to see how far it has got.", self.total, self.paired.len())),
            Some(Ok(())) => (true, format!("Paired {}: {}.", self.paired.len(), names())),
            Some(Err(why)) => (false, format!("Paired {} before {why}", if self.paired.is_empty() { "none".to_string() } else { names() })),
        }
    }
}

/// A refusal, as workflow/1.0's `problem-report`.
fn problem(code: &str, comment: &str) -> (String, Value) {
    (format!("{P}problem-report"), json!({ "code": code, "comment": comment }))
}

fn button(label: &str, event: &str, input: Value) -> Value {
    json!({ "type": "submit-button", "label": label, "event": event, "input": input })
}

/// A code to link with: easy to type, hard to guess.
fn new_code() -> String {
    let letters: Vec<char> = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789".chars().collect();
    let random = uuid::Uuid::new_v4();
    let code: String = random.as_bytes().iter().take(8).map(|b| letters[*b as usize % letters.len()]).collect();
    format!("{}-{}", &code[..4], &code[4..])
}

impl Pages {
    /// A workflow message from `community` for the page: its answer.
    pub async fn handle(&self, bridge: &Arc<Bridge>, community: &str, kind: &str, body: &Value) -> (String, Value) {
        let permissions: Vec<&str> = body["opener"]["permissions"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        if !permissions.iter().any(|p| MAY.contains(p)) {
            return problem("not_authorized", "The Discord bridge's page takes Manage community.");
        }
        let Some(instance) = body["instance_id"].as_str().filter(|i| !i.is_empty()).map(str::to_string) else { return problem("instance_not_found", "Which page?") };
        match kind {
            "start" => {
                if body["template_id"] != PAGE {
                    return problem("template_not_found", "This bot has no such page.");
                }
                let opener = body["opener"]["member"].as_str().map(str::to_string);
                if let Err(error) = bridge.store.set_open_page(&instance, &OpenPage { community: community.to_string(), opener, note: None }, now()) {
                    tracing::warn!(%error, "keeping an open page");
                    return problem("guard_failed", "The page couldn't be opened. Try again.");
                }
            }
            "status" | "advance" | "cancel" => {}
            _ => return problem("guard_failed", "That can't be done here."),
        }
        let Some(mut open) = bridge.store.open_page(&instance, now()).ok().flatten().filter(|open| open.community == community) else {
            return problem("instance_not_found", "This page was closed. Open it again.");
        };
        if kind == "cancel" || (kind == "advance" && body["event"] == "done") {
            if let Err(error) = bridge.store.close_page(&instance) {
                tracing::warn!(%error, "closing a page");
            }
            return (format!("{P}complete"), json!({ "instance_id": instance, "state": "done", "status": "completed", "allowed_events": [], "ui": [{ "type": "pass", "text": "Done." }], "ui_profile": "receiver", "artifacts": {}, "action_menu": {} }));
        }
        if kind == "advance" {
            open.note = Some(match self.act(bridge, community, body["event"].as_str().unwrap_or_default(), &body["input"]).await {
                Ok(Some(said)) => (true, said),
                Ok(None) => (true, String::new()),
                Err(error) => (false, error.to_string()),
            })
            .filter(|(_, said)| !said.is_empty());
        }
        let (ui, events) = self.drawn(bridge, community, open.note.take()).await;
        if let Err(error) = bridge.store.set_open_page(&instance, &open, now()) {
            tracing::warn!(%error, "keeping an open page");
        }
        (format!("{P}status"), json!({ "instance_id": instance, "state": "main", "status": "active", "allowed_events": events, "ui": ui, "ui_profile": "receiver", "artifacts": { "template": PAGE }, "action_menu": {} }))
    }

    /// What an event does: what to say of it.
    async fn act(&self, bridge: &Arc<Bridge>, community: &str, event: &str, input: &Value) -> anyhow::Result<Option<String>> {
        let discord = bridge.discord.as_ref().ok_or_else(|| anyhow::anyhow!("This bridge has no Discord bot set up."))?;
        match event {
            "link" => {
                bridge.store.add_code(&new_code(), community, now())?;
                Ok(None)
            }
            "refresh" => Ok(None),
            "unlink" => {
                for pair in bridge.store.unlink(community)? {
                    let _ = discord.delete_webhook(&pair.webhook_id, &pair.webhook_token).await;
                }
                Ok(Some("Unlinked. Nothing is bridged now.".into()))
            }
            "pair" => {
                let channel = input["channel"].as_str().unwrap_or_default();
                let discord_channel = input["discord_channel"].as_str().unwrap_or_default();
                let Some((guild, _)) = bridge.store.linked(community)? else { anyhow::bail!("Link a Discord server first.") };
                let ours = bridge.channels_of(community);
                let Some(wyvrn) = ours.iter().find(|c| c["id"] == channel) else { anyhow::bail!("Choose one of this community's channels.") };
                let theirs = discord.guild_channels(&guild).await?;
                let Some(there) = theirs.iter().find(|c| c["id"] == discord_channel && c["type"].as_i64().is_some_and(|t| PAIRABLE.contains(&t))) else {
                    anyhow::bail!("Choose one of the Discord server's text or forum channels.")
                };
                if !fits(wyvrn, there) {
                    anyhow::bail!("A text channel pairs with a text channel, and a forum with a forum.");
                }
                if bridge.store.pair_of(community, channel)?.is_some() || bridge.store.pair_on_discord(discord_channel)?.is_some() {
                    anyhow::bail!("One of those is paired already.");
                }
                Self::paired(bridge, discord, community, wyvrn, there).await?;
                Ok(Some(format!("#{} is paired with #{} on Discord. What is said in either from now on is said in both.", wyvrn["name"].as_str().unwrap_or(channel), there["name"].as_str().unwrap_or(discord_channel))))
            }
            "pair_all" => {
                let Some((guild, _)) = bridge.store.linked(community)? else { anyhow::bail!("Link a Discord server first.") };
                let theirs = discord.guild_channels(&guild).await?;
                let found = matching(&bridge.channels_of(community), &bridge.categories_of(community), &theirs, &bridge.store.pairs(community)?);
                if found.is_empty() {
                    return Ok(Some("No channels match that aren't paired already.".into()));
                }
                {
                    let mut pairing = self.pairing.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    if pairing.get(community).is_some_and(|p| p.ended.is_none()) {
                        anyhow::bail!("Channels are being paired already. Refresh to see how far it has got.");
                    }
                    pairing.insert(community.to_string(), Pairing { total: found.len(), paired: Vec::new(), ended: None });
                }
                // In the background, for as long as it takes: the page says how far
                // it has got each time it is drawn. (Done within the answer, it was
                // cut off when the community stopped waiting: 52 of storm's ~160.)
                let count = found.len();
                let (bridge, discord, community, progress) = (bridge.clone(), discord.clone(), community.to_string(), self.pairing.clone());
                tokio::spawn(async move {
                    tracing::info!(%community, channels = found.len(), "pairing channels");
                    let mark = |change: &dyn Fn(&mut Pairing)| {
                        if let Some(p) = progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get_mut(&community) {
                            change(p);
                        }
                    };
                    for (wyvrn, there) in &found {
                        let name = format!("#{}", wyvrn["name"].as_str().unwrap_or_default());
                        match Self::paired(&bridge, &discord, &community, wyvrn, there).await {
                            Ok(()) => mark(&|p| p.paired.push(name.clone())),
                            Err(error) => {
                                tracing::warn!(%community, channel = %name, %error, "pairing stopped");
                                mark(&|p| p.ended = Some(Err(format!("{name} failed: {error}"))));
                                return;
                            }
                        }
                    }
                    tracing::info!(%community, channels = found.len(), "paired");
                    mark(&|p| p.ended = Some(Ok(())));
                });
                Ok(Some(format!("Pairing {count} channels. It takes a while (Discord limits how fast webhooks are made): refresh to see how far it has got.")))
            }
            "unpair" => {
                let channel = input["channel"].as_str().unwrap_or_default();
                match bridge.store.unpair(community, channel)? {
                    Some(pair) => {
                        let _ = discord.delete_webhook(&pair.webhook_id, &pair.webhook_token).await;
                        Ok(Some("Unpaired.".into()))
                    }
                    None => anyhow::bail!("That channel isn't paired."),
                }
            }
            _ => anyhow::bail!("That can't be done here."),
        }
    }

    /// Pairs `wyvrn` with `there`, making the webhook the bridge posts there by.
    async fn paired(bridge: &Bridge, discord: &Discord, community: &str, wyvrn: &Value, there: &Value) -> anyhow::Result<()> {
        let (channel, discord_channel) = (wyvrn["id"].as_str().unwrap_or_default(), there["id"].as_str().unwrap_or_default());
        let (webhook_id, webhook_token) = discord.create_webhook(discord_channel, "Wyvrn").await.map_err(|e| anyhow::anyhow!("The bot couldn't make a webhook in #{} ({e}): give it Manage Webhooks there.", there["name"].as_str().unwrap_or(discord_channel)))?;
        bridge.store.pair(&Pair { community: community.into(), channel: channel.into(), discord_channel: discord_channel.into(), webhook_id, webhook_token }, now())?;
        Ok(())
    }

    /// The page as it stands: its items, and the events it takes.
    async fn drawn(&self, bridge: &Bridge, community: &str, note: Option<(bool, String)>) -> (Value, Vec<&'static str>) {
        bridge.knows(community).await;
        let mut items = vec![json!({ "type": "title", "text": "Discord" })];
        // Pairing in the background: how far it has got, or how it ended (said once).
        let note = note.or_else(|| {
            let mut pairing = self.pairing.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let said = pairing.get(community).map(Pairing::said);
            if pairing.get(community).is_some_and(|p| p.ended.is_some()) {
                pairing.remove(community);
            }
            said
        });
        if let Some((ok, said)) = note {
            items.push(json!({ "type": if ok { "pass" } else { "fail" }, "text": said }));
        }
        let Some(discord) = &bridge.discord else {
            items.push(json!({ "type": "fail", "text": "This bridge has no Discord bot set up: whoever runs it gives it one (DISCORD_BOT_TOKEN)." }));
            items.push(button("Done", "done", json!({})));
            return (Value::Array(items), vec!["done"]);
        };
        let linked = bridge.store.linked(community).ok().flatten();
        let Some((guild, guild_name)) = linked else {
            items.push(json!({ "type": "text", "text": "Link a Discord server to pair its channels with this community's. Everything said in a paired channel is said in both: people on Discord appear here with a DISCORD badge, and members here appear there by name." }));
            let application = bridge.application.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
            match application {
                Some(application) => items.push(json!({ "type": "text", "text": format!("1. Add the bot to your Discord server: {}", Discord::invite_url(&application)) })),
                None => items.push(json!({ "type": "text", "text": "1. Add the bot to your Discord server (its invitation shows here once the bot is connected to Discord)." })),
            }
            match bridge.store.code_of(community, now()).ok().flatten() {
                Some(code) => {
                    items.push(json!({ "type": "text", "text": format!("2. There, someone who may manage the server types:  /wyvrn link code:{code}  (the code lasts an hour).") }));
                    items.push(json!({ "type": "row", "children": [button("Check again", "refresh", json!({})), button("New code", "link", json!({})), button("Done", "done", json!({}))] }));
                }
                None => items.push(json!({ "type": "row", "children": [button("Make a code to link with", "link", json!({})), button("Done", "done", json!({}))] })),
            }
            return (Value::Array(items), vec!["link", "refresh", "done"]);
        };
        items.push(json!({ "type": "pass", "text": format!("Linked to {} on Discord.", guild_name.unwrap_or_else(|| "a server".into())) }));
        let ours = bridge.channels_of(community);
        let theirs = discord.guild_channels(&guild).await.unwrap_or_default();
        let name_here = |id: &str| ours.iter().find(|c| c["id"] == id).and_then(|c| c["name"].as_str()).unwrap_or(id).to_string();
        let name_there = |id: &str| theirs.iter().find(|c| c["id"] == id).and_then(|c| c["name"].as_str()).unwrap_or(id).to_string();
        let pairs = bridge.store.pairs(community).unwrap_or_default();
        if pairs.is_empty() {
            items.push(json!({ "type": "text", "text": "No channels are paired yet." }));
        }
        for pair in &pairs {
            items.push(json!({ "type": "row", "children": [
                { "type": "text", "text": format!("#{}  ↔  #{} on Discord", name_here(&pair.channel), name_there(&pair.discord_channel)) },
                button("Unpair", "unpair", json!({ "channel": pair.channel }))
            ] }));
        }
        let free_here: Vec<Value> = ours
            .iter()
            .filter(|c| matches!(c["kind"].as_str().unwrap_or("text"), "text" | "forum" | "gallery") && c["voice"].is_null() && c["closed"] != true)
            .filter(|c| !pairs.iter().any(|p| c["id"] == p.channel.as_str()))
            .map(|c| json!({ "value": c["id"], "label": format!("#{}", c["name"].as_str().unwrap_or_default()) }))
            .collect();
        let free_there: Vec<Value> = theirs
            .iter()
            .filter(|c| c["type"].as_i64().is_some_and(|t| PAIRABLE.contains(&t)))
            .filter(|c| !pairs.iter().any(|p| c["id"] == p.discord_channel.as_str()))
            .map(|c| json!({ "value": c["id"], "label": format!("#{}", c["name"].as_str().unwrap_or_default()) }))
            .collect();
        if !free_here.is_empty() && !free_there.is_empty() {
            items.push(json!({ "type": "form", "children": [
                { "type": "drop-down", "form-id": "channel", "label": "This community's channel", "value": free_here[0]["value"], "options": free_here },
                { "type": "drop-down", "form-id": "discord_channel", "label": "The Discord server's channel", "value": free_there[0]["value"], "options": free_there },
                button("Pair", "pair", json!({}))
            ] }));
        }
        let categories = bridge.categories_of(community);
        let matched = matching(&ours, &categories, &theirs, &pairs).len();
        if matched > 0 {
            items.push(json!({ "type": "text", "text": format!("{matched} of this community's channels match one of the Discord server's: by where a Discord import brought them from, else by name and category.") }));
            items.push(button(&format!("Pair the {matched} matching"), "pair_all", json!({})));
        }
        items.push(json!({ "type": "row", "children": [button("Unlink the Discord server", "unlink", json!({})), button("Done", "done", json!({}))] }));
        (Value::Array(items), vec!["pair", "pair_all", "unpair", "unlink", "refresh", "done"])
    }
}

/// The channels here and on Discord that match, neither paired yet: by where a
/// Discord import brought the channel here from (`discord`), else by name in the
/// same category (by its `discord`, else its name); each of the same kind.
pub fn matching(ours: &[Value], categories: &[Value], theirs: &[Value], pairs: &[Pair]) -> Vec<(Value, Value)> {
    let paired_here = |c: &Value| pairs.iter().any(|p| c["id"] == p.channel.as_str());
    let paired_there = |c: &Value| pairs.iter().any(|p| c["id"] == p.discord_channel.as_str());
    let category_there = |c: &Value| c["parent_id"].as_str().and_then(|parent| theirs.iter().find(|t| t["id"] == parent));
    let same_category = |here: &Value, there: &Value| {
        let ours = here["category"].as_str().and_then(|id| categories.iter().find(|c| c["id"] == id));
        match (ours, category_there(there)) {
            (None, None) => true,
            (Some(ours), Some(theirs)) => ours["discord"] == theirs["id"] || ours["name"].as_str().zip(theirs["name"].as_str()).is_some_and(|(a, b)| same_name(a, b)),
            _ => false,
        }
    };
    let mut found: Vec<(Value, Value)> = Vec::new();
    let taken = |found: &Vec<(Value, Value)>, here: &Value, there: &Value| found.iter().any(|(h, t)| h["id"] == here["id"] || t["id"] == there["id"]);
    let free_here: Vec<&Value> = ours.iter().filter(|c| !paired_here(c)).collect();
    let free_there: Vec<&Value> = theirs.iter().filter(|c| c["type"].as_i64().is_some_and(|t| PAIRABLE.contains(&t)) && !paired_there(c)).collect();
    for here in &free_here {
        if let Some(there) = here["discord"].as_str().and_then(|id| free_there.iter().find(|t| t["id"] == id)) {
            if fits(here, there) && !taken(&found, here, there) {
                found.push(((*here).clone(), (*there).clone()));
            }
        }
    }
    for here in &free_here {
        let Some(name) = here["name"].as_str() else { continue };
        if let Some(there) = free_there.iter().find(|t| t["name"].as_str().is_some_and(|n| same_name(n, name)) && fits(here, t) && same_category(here, t) && !taken(&found, here, t)) {
            found.push(((*here).clone(), (*there).clone()));
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_two_groups_of_four_easy_letters() {
        let code = new_code();
        assert_eq!(code.len(), 9);
        assert_eq!(&code[4..5], "-");
        assert!(code.chars().all(|c| c == '-' || "ABCDEFGHJKLMNPQRSTUVWXYZ23456789".contains(c)));
        assert_ne!(new_code(), new_code());
    }

    #[test]
    fn channels_match_by_the_import_else_by_name_and_category() {
        let ours = [
            json!({ "id": "w-general", "name": "general" }),
            json!({ "id": "w-renamed", "name": "chat-here", "discord": "d-chat" }),
            json!({ "id": "w-art", "name": "Art", "category": "cat" }),
            json!({ "id": "w-ideas", "name": "ideas", "kind": "forum" }),
            json!({ "id": "w-paired", "name": "news" }),
            json!({ "id": "w-wrongcat", "name": "memes" }),
        ];
        let categories = [json!({ "id": "cat", "name": "Creative" })];
        let theirs = [
            json!({ "id": "d-general", "name": "general", "type": 0 }),
            json!({ "id": "d-chat", "name": "chat", "type": 0 }),
            json!({ "id": "d-cat", "name": "creative", "type": 4 }),
            json!({ "id": "d-art", "name": "art", "type": 0, "parent_id": "d-cat" }),
            json!({ "id": "d-ideas", "name": "ideas", "type": 0 }),
            json!({ "id": "d-news", "name": "news", "type": 5 }),
            json!({ "id": "d-memes", "name": "memes", "type": 0, "parent_id": "d-cat" }),
        ];
        let pairs = [Pair { community: "c".into(), channel: "w-paired".into(), discord_channel: "d-news".into(), webhook_id: "w".into(), webhook_token: "t".into() }];
        let found: Vec<(String, String)> = matching(&ours, &categories, &theirs, &pairs).into_iter().map(|(h, t)| (h["id"].as_str().unwrap().into(), t["id"].as_str().unwrap().into())).collect();
        assert_eq!(found, vec![("w-renamed".into(), "d-chat".into()), ("w-general".into(), "d-general".into()), ("w-art".into(), "d-art".into())]);
    }
}
