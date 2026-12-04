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
use std::sync::Mutex;

use serde_json::{json, Value};
use wyvrn_service::now;

use crate::bridge::Bridge;
use crate::discord::{Discord, PAIRABLE};
use crate::store::Pair;

/// The page's id, as the profile lists it.
pub const PAGE: &str = "discord";
pub const P: &str = "https://didcomm.org/workflow/1.0/";
/// What opening it takes, in the community.
const MAY: &[&str] = &["manage_community", "administrator"];

/// One page open: whose community, and what to say on it next.
#[derive(Debug, Clone)]
struct Open {
    community: String,
    note: Option<(bool, String)>,
}

#[derive(Default)]
pub struct Pages {
    open: Mutex<HashMap<String, Open>>,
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
    pub async fn handle(&self, bridge: &Bridge, community: &str, kind: &str, body: &Value) -> (String, Value) {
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
                self.open.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(instance.clone(), Open { community: community.to_string(), note: None });
            }
            "status" | "advance" | "cancel" => {}
            _ => return problem("guard_failed", "That can't be done here."),
        }
        let Some(mut open) = self.open.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&instance).cloned() else {
            return problem("instance_not_found", "This page was closed. Open it again.");
        };
        if open.community != community {
            return problem("instance_not_found", "This page was closed. Open it again.");
        }
        if kind == "cancel" || (kind == "advance" && body["event"] == "done") {
            self.open.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&instance);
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
        self.open.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(instance.clone(), open);
        (format!("{P}status"), json!({ "instance_id": instance, "state": "main", "status": "active", "allowed_events": events, "ui": ui, "ui_profile": "receiver", "artifacts": { "template": PAGE }, "action_menu": {} }))
    }

    /// What an event does: what to say of it.
    async fn act(&self, bridge: &Bridge, community: &str, event: &str, input: &Value) -> anyhow::Result<Option<String>> {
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
                    anyhow::bail!("Choose one of the Discord server's text channels.")
                };
                if bridge.store.pair_of(community, channel)?.is_some() || bridge.store.pair_on_discord(discord_channel)?.is_some() {
                    anyhow::bail!("One of those is paired already.");
                }
                let (webhook_id, webhook_token) = discord.create_webhook(discord_channel, "Wyvrn").await.map_err(|e| anyhow::anyhow!("The bot couldn't make a webhook there ({e}): give it Manage Webhooks in that channel."))?;
                bridge.store.pair(&Pair { community: community.into(), channel: channel.into(), discord_channel: discord_channel.into(), webhook_id, webhook_token }, now())?;
                Ok(Some(format!("#{} is paired with #{} on Discord. What is said in either from now on is said in both.", wyvrn["name"].as_str().unwrap_or(channel), there["name"].as_str().unwrap_or(discord_channel))))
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

    /// The page as it stands: its items, and the events it takes.
    async fn drawn(&self, bridge: &Bridge, community: &str, note: Option<(bool, String)>) -> (Value, Vec<&'static str>) {
        let mut items = vec![json!({ "type": "title", "text": "Discord" })];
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
            .filter(|c| c["kind"].as_str().is_none_or(|k| k == "text") && c["voice"].is_null() && c["closed"] != true)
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
        items.push(json!({ "type": "row", "children": [button("Unlink the Discord server", "unlink", json!({})), button("Done", "done", json!({}))] }));
        (Value::Array(items), vec!["pair", "unpair", "unlink", "refresh", "done"])
    }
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
}
