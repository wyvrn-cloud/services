//! The bridge itself: what is said in a paired Discord channel is posted in its
//! Wyvrn channel by the bridge, as a bot member that bridges (community/1.0's
//! "Posts bridged from elsewhere"), under the name of whoever said it; what is
//! posted in the Wyvrn channel is posted in the Discord channel through a webhook
//! of the bridge's, as the member who posted it. Edits, deletions, reactions,
//! replies and threads follow, as far as each side can show them.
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

use crate::discord::{Discord, MANAGE_GUILD, MAX_CONTENT, THREADS};
use crate::store::{Copy, Store};

pub const C: &str = "https://wyvrn.app/community/1.0/";
pub const EDIT: &str = "https://wyvrn.app/message-edits/1.0/edit";
pub const DELETE: &str = "https://wyvrn.app/message-edits/1.0/delete";
pub const REACT: &str = "https://wyvrn.app/message-reactions/1.0/reactions";
pub const PROFILE: &str = "https://didcomm.org/user-profile/1.0/profile";
pub const REQUEST_PROFILE: &str = "https://didcomm.org/user-profile/1.0/request-profile";
/// Administrator, on Discord.
const ADMINISTRATOR: u64 = 1 << 3;

pub struct Bridge {
    pub agent: Agent,
    pub store: Store,
    /// Discord, where the bot has a token.
    pub discord: Option<Discord>,
    /// What the bridge says it is, in a community.
    pub name: String,
    pub description: String,
    /// The bot's own user id and application id, once the gateway said.
    pub me: RwLock<Option<String>>,
    pub application: RwLock<Option<String>>,
    /// Each community's channels, as it last said them (`community`).
    pub channels: Mutex<HashMap<String, Vec<Value>>>,
    /// Members' pictures, by community and member id: an https address, or none.
    pictures: Mutex<HashMap<(String, String), Option<String>>>,
    /// Discord threads: their parent channel and name.
    threads: Mutex<HashMap<String, (String, String)>>,
    pub busy: tokio::sync::Mutex<()>,
}

/// Someone on Discord as they are shown there: their nickname in the server, else
/// their display name, else their account name.
pub fn shown_name(author: &Value, member: &Value) -> String {
    [&member["nick"], &author["global_name"], &author["username"]]
        .into_iter()
        .find_map(|name| name.as_str().filter(|n| !n.trim().is_empty()))
        .unwrap_or("someone")
        .to_string()
}

/// What a Discord message says, as Wyvrn shows it: people, roles, channels and the
/// server's own emoji called by name (`@Ann`, `:wave:`), stickers by name, and
/// links to its attachments.
pub fn render_discord(message: &Value) -> String {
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
            id.chars().all(|c| c.is_ascii_digit()).then(|| "@role".to_string())
        } else if let Some(id) = inner.strip_prefix('@') {
            let id = id.trim_start_matches('!');
            id.chars().all(|c| c.is_ascii_digit()).then(|| format!("@{}", mentioned.get(id).cloned().unwrap_or_else(|| "someone".into())))
        } else if let Some(id) = inner.strip_prefix('#') {
            id.chars().all(|c| c.is_ascii_digit()).then(|| "#channel".to_string())
        } else if inner.starts_with(':') || inner.starts_with("a:") {
            let parts: Vec<&str> = inner.trim_start_matches("a:").trim_start_matches(':').splitn(2, ':').collect();
            (parts.len() == 2 && parts[1].chars().all(|c| c.is_ascii_digit())).then(|| format!(":{}:", parts[0]))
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
    for sticker in message["sticker_items"].as_array().into_iter().flatten() {
        if let Some(name) = sticker["name"].as_str() {
            push_line(&mut out, &format!("[sticker: {name}]"));
        }
    }
    for attachment in message["attachments"].as_array().into_iter().flatten() {
        if let Some(url) = attachment["url"].as_str() {
            push_line(&mut out, url);
        }
    }
    out.trim().to_string()
}

fn push_line(text: &mut String, line: &str) {
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(line);
}

/// A Wyvrn post as Discord shows it: its text, and a line for each file it carries
/// that isn't sent with it; cut to Discord's length.
pub fn render_wyvrn(post: &Value) -> String {
    let mut text = post["content"].as_str().unwrap_or_default().to_string();
    let files = post["media"].as_array().map_or(0, Vec::len);
    if files > 0 {
        push_line(&mut text, &format!("-# 📎 {files} file{} on Wyvrn", if files == 1 { "" } else { "s" }));
    }
    if let Some(poll) = post["poll"]["question"].as_str() {
        push_line(&mut text, &format!("-# 📊 A poll on Wyvrn: {poll}"));
    }
    if text.chars().count() > MAX_CONTENT {
        text = text.chars().take(MAX_CONTENT - 1).collect::<String>() + "…";
    }
    text
}

/// A Unicode emoji, as both sides take it (a server's own emoji, `<:name:id>` on
/// Discord or a pack's on Wyvrn, isn't).
fn is_unicode_emoji(emoji: &str) -> bool {
    !emoji.is_empty() && emoji.chars().count() <= 16 && !emoji.chars().any(|c| c.is_ascii_alphanumeric() || c == ':' || c == '<')
}

impl Bridge {
    pub fn new(agent: Agent, store: Store, discord: Option<Discord>, name: &str, description: &str) -> Self {
        Self {
            agent,
            store,
            discord,
            name: name.to_string(),
            description: description.to_string(),
            me: RwLock::new(None),
            application: RwLock::new(None),
            channels: Mutex::new(HashMap::new()),
            pictures: Mutex::new(HashMap::new()),
            threads: Mutex::new(HashMap::new()),
            busy: tokio::sync::Mutex::new(()),
        }
    }

    fn discord(&self) -> anyhow::Result<&Discord> {
        self.discord.as_ref().ok_or_else(|| anyhow::anyhow!("this bridge has no Discord bot token"))
    }

    fn me(&self) -> Option<String> {
        self.me.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    /// Asks a community something and returns its answer's body; a problem report
    /// as an error.
    pub async fn ask(&self, community: &str, message_type: &str, body: Value) -> anyhow::Result<Value> {
        let message = json!({ "type": message_type, "id": uuid::Uuid::new_v4().to_string(), "body": body });
        let answer = self.agent.request(community, &message).await?;
        Ok(answer.message["body"].clone())
    }

    /// The bridge's profile in a community: a bot, with its admin page.
    pub fn profile(&self) -> Value {
        json!({ "profile": {
            "displayName": self.name,
            "description": self.description,
            "bot": true,
            "admin_pages": [{ "id": crate::pages::PAGE, "name": "Discord", "section": "bridges", "description": "Pair this community's channels with a Discord server's." }]
        } })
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
                    self.agent.send(community, &json!({ "type": PROFILE, "id": uuid::Uuid::new_v4().to_string(), "body": self.profile() })).await?;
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

    /// A community, as it says it is now: its channels kept.
    pub fn took_community(&self, community: &str, body: &Value) {
        if let Some(channels) = body["channels"].as_array() {
            self.channels.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(community.to_string(), channels.clone());
        }
        if let Some(name) = body["name"].as_str() {
            let _ = self.store.joined(community, Some(name), now());
        }
    }

    pub fn channels_of(&self, community: &str) -> Vec<Value> {
        self.channels.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(community).cloned().unwrap_or_default()
    }

    /// A member's picture, where it is at an https address (asked once).
    async fn picture_of(&self, community: &str, member: &str) -> Option<String> {
        let key = (community.to_string(), member.to_string());
        if let Some(known) = self.pictures.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&key) {
            return known.clone();
        }
        let listed = self.ask(community, &format!("{C}members-request"), json!({ "ids": [member], "brief": true })).await.ok();
        let picture = listed
            .as_ref()
            .and_then(|l| l["members"].as_array()?.iter().find(|m| m["member"] == member).cloned())
            .and_then(|m| m["here"]["picture"].as_str().or(m["profile"]["picture"].as_str()).map(str::to_string))
            .filter(|p| p.starts_with("https://"));
        self.pictures.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(key, picture.clone());
        picture
    }

    // From Wyvrn.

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
        let thread = match post["thread"].as_str() {
            Some(root) => self.discord_thread_for(community, root).await?,
            None => None,
        };
        let content = render_wyvrn(post);
        if content.is_empty() {
            return Ok(());
        }
        let name = post["author"]["name"].as_str().filter(|n| !n.trim().is_empty()).unwrap_or("A Wyvrn member");
        let picture = match post["author"]["member"].as_str() {
            Some(member) => self.picture_of(community, member).await,
            None => None,
        };
        let made = discord.execute_webhook(&pair.webhook_id, &pair.webhook_token, thread.as_deref(), &content, name, picture.as_deref()).await?;
        let Some(message) = made["id"].as_str() else { anyhow::bail!("Discord made no message") };
        let copy = Copy { community: community.into(), post: id.into(), discord_channel: thread.unwrap_or(pair.discord_channel), discord_message: message.into(), from_discord: false, content: Some(content) };
        self.store.copied(&copy, now())?;
        Ok(())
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
        self.threads.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(thread.clone(), (copy.discord_channel.clone(), name));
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
                let content = render_wyvrn(post);
                if Some(&content) != copy.content.as_ref() && !content.is_empty() {
                    discord.edit_webhook_message(&pair.webhook_id, &pair.webhook_token, thread.as_deref(), &copy.discord_message, &content).await?;
                    self.store.set_copy_content(community, id, &content)?;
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
            "GUILD_CREATE" => {
                for thread in data["threads"].as_array().into_iter().flatten() {
                    self.took_thread(thread);
                }
            }
            "THREAD_CREATE" | "THREAD_UPDATE" => self.took_thread(data),
            "MESSAGE_CREATE" => self.discord_message(data).await?,
            "MESSAGE_UPDATE" => self.discord_edit(data).await?,
            "MESSAGE_DELETE" => self.discord_delete(data).await?,
            "MESSAGE_REACTION_ADD" => self.discord_reaction(data, true).await?,
            "MESSAGE_REACTION_REMOVE" => self.discord_reaction(data, false).await?,
            "INTERACTION_CREATE" => self.interaction(data).await?,
            _ => {}
        }
        Ok(())
    }

    fn took_thread(&self, thread: &Value) {
        if let (Some(id), Some(parent)) = (thread["id"].as_str(), thread["parent_id"].as_str()) {
            let name = thread["name"].as_str().unwrap_or("Thread").to_string();
            self.threads.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(id.to_string(), (parent.to_string(), name));
        }
    }

    /// Where a Discord channel is here: `(community, Wyvrn channel, thread root)`.
    /// A Discord thread not yet one here is grown here from the post its first
    /// message is.
    async fn wyvrn_place(&self, channel: &str) -> anyhow::Result<Option<(crate::store::Pair, Option<String>)>> {
        if let Some(pair) = self.store.pair_on_discord(channel)? {
            return Ok(Some((pair, None)));
        }
        let known = self.threads.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(channel).cloned();
        let (parent, name) = match known {
            Some(known) => known,
            None => {
                let found = self.discord()?.channel(channel).await?;
                if !found["type"].as_i64().is_some_and(|t| THREADS.contains(&t)) {
                    return Ok(None);
                }
                self.took_thread(&found);
                (found["parent_id"].as_str().unwrap_or_default().to_string(), found["name"].as_str().unwrap_or("Thread").to_string())
            }
        };
        let Some(pair) = self.store.pair_on_discord(&parent)? else { return Ok(None) };
        if let Some((_, root)) = self.store.wyvrn_thread(channel)? {
            return Ok(Some((pair, Some(root))));
        }
        // A thread grown from a message: the thread's id is the message's.
        let Some(root) = self.store.copy_of_message(channel)?.filter(|c| c.community == pair.community).map(|c| c.post) else { return Ok(None) };
        let name: String = name.chars().take(80).collect();
        let grown = self.ask(&pair.community, &format!("{C}create-thread"), json!({ "to": { "id": root }, "name": name })).await;
        if let Err(error) = &grown {
            // (Grown already, here, is as good.)
            tracing::debug!(%error, "growing a thread");
        }
        self.store.pair_thread(&pair.community, &root, channel)?;
        Ok(Some((pair, Some(root))))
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
        let Some((pair, root)) = self.wyvrn_place(channel).await? else { return Ok(()) };
        let content = render_discord(message);
        if content.is_empty() {
            return Ok(());
        }
        let author = &message["author"];
        let Some(author_id) = author["id"].as_str() else { return Ok(()) };
        let mut said = json!({ "from": "discord", "id": id, "channel": channel, "author": { "id": author_id, "name": shown_name(author, &message["member"]) } });
        if author["bot"] == true {
            said["author"]["bot"] = json!(true);
        }
        let mut body = json!({ "channel": pair.channel, "content": content, "bridged": said });
        if let Some(root) = &root {
            body["thread"] = json!(root);
        }
        if let Some(answered) = message["message_reference"]["message_id"].as_str() {
            if let Some(copy) = self.store.copy_of_message(answered)?.filter(|c| c.community == pair.community) {
                body["reply_to"] = json!({ "id": copy.post });
            }
        }
        let posted = self.ask(&pair.community, &format!("{C}post"), body).await?;
        let post = posted["id"].as_str().unwrap_or_default();
        if !post.is_empty() {
            let copy = Copy { community: pair.community.clone(), post: post.into(), discord_channel: channel.into(), discord_message: id.into(), from_discord: true, content: Some(content) };
            self.store.copied(&copy, now())?;
        }
        Ok(())
    }

    async fn discord_edit(&self, message: &Value) -> anyhow::Result<()> {
        if message.get("content").is_none() {
            return Ok(());
        }
        let Some(copy) = message["id"].as_str().map(|id| self.store.copy_of_message(id)).transpose()?.flatten().filter(|c| c.from_discord) else { return Ok(()) };
        let content = render_discord(message);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discord_text_is_written_as_wyvrn_shows_it() {
        let message = json!({
            "content": "hi <@123> and <@!124>, see <#9> <@&5> <:wave:77> <a:dance:78> <t:1700000000:R>",
            "mentions": [{ "id": "123", "username": "ann", "global_name": "Ann" }, { "id": "124", "username": "bo", "member": { "nick": "Bobby" } }],
            "attachments": [{ "url": "https://cdn.discordapp.com/a.png" }],
            "sticker_items": [{ "name": "Hello" }]
        });
        assert_eq!(render_discord(&message), "hi @Ann and @Bobby, see #channel @role :wave: :dance: <t:1700000000:R>\n[sticker: Hello]\nhttps://cdn.discordapp.com/a.png");
        assert_eq!(render_discord(&json!({ "content": "a < b > c" })), "a < b > c");
    }

    #[test]
    fn a_wyvrn_post_says_what_isnt_sent_and_fits() {
        assert_eq!(render_wyvrn(&json!({ "content": "look", "media": [{}, {}] })), "look\n-# 📎 2 files on Wyvrn");
        assert_eq!(render_wyvrn(&json!({ "content": "x".repeat(3000) })).chars().count(), MAX_CONTENT);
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
}
