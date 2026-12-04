//! Discord's REST API, as much of it as the bridge uses: its bot reads the
//! server's channels, makes a webhook in each paired channel and posts through it
//! as the Wyvrn member who wrote, changes and deletes those posts, reacts, and
//! starts threads. Each call is the bot's (`Authorization: Bot <token>`), but for
//! a webhook's own, which its token authorises.

use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde_json::{json, Value};

/// The permissions the bot asks for when it is added to a server: View Channels,
/// Send Messages, Send Messages in Threads, Create Public Threads, Read Message
/// History, Add Reactions and Manage Webhooks.
pub const PERMISSIONS: u64 = (1 << 10) | (1 << 11) | (1 << 38) | (1 << 35) | (1 << 16) | (1 << 6) | (1 << 29);
/// Manage Server: who may link a Discord server to a community (`/wyvrn link`).
pub const MANAGE_GUILD: u64 = 1 << 5;
/// What the gateway sends the bot: servers and their channels, messages and
/// reactions in them, and what messages say (a privileged intent, turned on for
/// the bot in Discord's developer portal).
pub const INTENTS: u64 = (1 << 0) | (1 << 9) | (1 << 10) | (1 << 15);
/// Channels a pair may be made with: text and announcement channels.
pub const PAIRABLE: &[i64] = &[0, 5];
/// A thread, public, private or an announcement channel's.
pub const THREADS: &[i64] = &[10, 11, 12];
/// The most a message says, on Discord.
pub const MAX_CONTENT: usize = 2000;

#[derive(Clone)]
pub struct Discord {
    http: reqwest::Client,
    api: String,
    token: String,
}

/// What a failed call came to.
#[derive(Debug)]
pub struct Failed {
    pub status: Option<StatusCode>,
    pub said: String,
}

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.status {
            Some(status) => write!(f, "Discord answered {status}: {}", self.said),
            None => write!(f, "Discord couldn't be reached: {}", self.said),
        }
    }
}

impl std::error::Error for Failed {}

/// Percent-encodes an emoji (or anything) for a path.
fn path_part(text: &str) -> String {
    text.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

impl Discord {
    pub fn new(api: &str, token: &str) -> Self {
        let http = reqwest::Client::builder().timeout(Duration::from_secs(30)).user_agent("DiscordBot (https://wyvrn.app, 1) wyvrn-discord-bridge").build().unwrap_or_default();
        Self { http, api: api.trim_end_matches('/').to_string(), token: token.to_string() }
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// One call, tried again as Discord says when it is limited (429), up to three
    /// times. `None` body for a 204.
    async fn call(&self, method: Method, path: &str, body: Option<&Value>, as_bot: bool) -> Result<Option<Value>, Failed> {
        let url = format!("{}{path}", self.api);
        for _ in 0..4 {
            let mut request = self.http.request(method.clone(), &url);
            if as_bot {
                request = request.header("Authorization", format!("Bot {}", self.token));
            }
            if let Some(body) = body {
                request = request.json(body);
            }
            let response = request.send().await.map_err(|e| Failed { status: None, said: e.without_url().to_string() })?;
            let status = response.status();
            if status == StatusCode::TOO_MANY_REQUESTS {
                let said: Value = response.json().await.unwrap_or_default();
                let wait = said["retry_after"].as_f64().unwrap_or(1.0).clamp(0.05, 30.0);
                tokio::time::sleep(Duration::from_secs_f64(wait)).await;
                continue;
            }
            if status == StatusCode::NO_CONTENT {
                return Ok(None);
            }
            let text = response.text().await.unwrap_or_default();
            if !status.is_success() {
                let said = serde_json::from_str::<Value>(&text).ok().and_then(|v| v["message"].as_str().map(str::to_string)).unwrap_or_else(|| text.chars().take(200).collect());
                return Err(Failed { status: Some(status), said });
            }
            return Ok(Some(serde_json::from_str(&text).unwrap_or(Value::Null)));
        }
        Err(Failed { status: Some(StatusCode::TOO_MANY_REQUESTS), said: "still limited after waiting".into() })
    }

    async fn bot(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Value, Failed> {
        Ok(self.call(method, path, body, true).await?.unwrap_or(Value::Null))
    }

    /// Where the gateway is.
    pub async fn gateway_url(&self) -> Result<String, Failed> {
        let said = self.bot(Method::GET, "/gateway/bot", None).await?;
        said["url"].as_str().map(str::to_string).ok_or(Failed { status: None, said: "no gateway url".into() })
    }

    pub async fn guild(&self, guild: &str) -> Result<Value, Failed> {
        self.bot(Method::GET, &format!("/guilds/{guild}"), None).await
    }

    /// A server's channels, every kind.
    pub async fn guild_channels(&self, guild: &str) -> Result<Vec<Value>, Failed> {
        Ok(self.bot(Method::GET, &format!("/guilds/{guild}/channels"), None).await?.as_array().cloned().unwrap_or_default())
    }

    pub async fn channel(&self, channel: &str) -> Result<Value, Failed> {
        self.bot(Method::GET, &format!("/channels/{channel}"), None).await
    }

    /// A webhook in `channel` for the bridge's posts: `(id, token)`.
    pub async fn create_webhook(&self, channel: &str, name: &str) -> Result<(String, String), Failed> {
        let made = self.bot(Method::POST, &format!("/channels/{channel}/webhooks"), Some(&json!({ "name": name }))).await?;
        match (made["id"].as_str(), made["token"].as_str()) {
            (Some(id), Some(token)) => Ok((id.to_string(), token.to_string())),
            _ => Err(Failed { status: None, said: "a webhook without an id or token".into() }),
        }
    }

    pub async fn delete_webhook(&self, id: &str, token: &str) -> Result<(), Failed> {
        self.call(Method::DELETE, &format!("/webhooks/{id}/{token}"), None, false).await.map(|_| ())
    }

    fn thread_query(thread: Option<&str>, first: char) -> String {
        thread.map(|t| format!("{first}thread_id={t}")).unwrap_or_default()
    }

    /// Posts through a webhook as `username` (with `avatar_url`), in `thread` if
    /// one; nobody is called on. The message made.
    pub async fn execute_webhook(&self, id: &str, token: &str, thread: Option<&str>, content: &str, username: &str, avatar_url: Option<&str>) -> Result<Value, Failed> {
        let mut body = json!({ "content": content, "username": username, "allowed_mentions": { "parse": [] } });
        if let Some(avatar) = avatar_url {
            body["avatar_url"] = json!(avatar);
        }
        let path = format!("/webhooks/{id}/{token}?wait=true{}", Self::thread_query(thread, '&'));
        Ok(self.call(Method::POST, &path, Some(&body), false).await?.unwrap_or(Value::Null))
    }

    pub async fn edit_webhook_message(&self, id: &str, token: &str, thread: Option<&str>, message: &str, content: &str) -> Result<(), Failed> {
        let path = format!("/webhooks/{id}/{token}/messages/{message}{}", Self::thread_query(thread, '?'));
        self.call(Method::PATCH, &path, Some(&json!({ "content": content, "allowed_mentions": { "parse": [] } })), false).await.map(|_| ())
    }

    pub async fn delete_webhook_message(&self, id: &str, token: &str, thread: Option<&str>, message: &str) -> Result<(), Failed> {
        let path = format!("/webhooks/{id}/{token}/messages/{message}{}", Self::thread_query(thread, '?'));
        self.call(Method::DELETE, &path, None, false).await.map(|_| ())
    }

    /// The bot's own reaction, put on or taken off.
    pub async fn own_reaction(&self, channel: &str, message: &str, emoji: &str, on: bool) -> Result<(), Failed> {
        let path = format!("/channels/{channel}/messages/{message}/reactions/{}/@me", path_part(emoji));
        self.call(if on { Method::PUT } else { Method::DELETE }, &path, None, true).await.map(|_| ())
    }

    /// A thread grown from a message: its channel id.
    pub async fn start_thread(&self, channel: &str, message: &str, name: &str) -> Result<String, Failed> {
        let name: String = name.chars().take(100).collect();
        let made = self.bot(Method::POST, &format!("/channels/{channel}/messages/{message}/threads"), Some(&json!({ "name": if name.trim().is_empty() { "Thread".into() } else { name } }))).await?;
        made["id"].as_str().map(str::to_string).ok_or(Failed { status: None, said: "a thread without an id".into() })
    }

    /// `/wyvrn link code:<code>`, the bot's one command, for whoever may manage a server.
    pub async fn register_commands(&self, application: &str) -> Result<(), Failed> {
        let commands = json!([{
            "name": "wyvrn",
            "description": "Bridge this server with a Wyvrn community",
            "default_member_permissions": MANAGE_GUILD.to_string(),
            "dm_permission": false,
            "options": [{
                "type": 1, "name": "link", "description": "Link this server to the community that gave you the code",
                "options": [{ "type": 3, "name": "code", "description": "The code shown on the community's Bridges page", "required": true }]
            }]
        }]);
        self.bot(Method::PUT, &format!("/applications/{application}/commands"), Some(&commands)).await.map(|_| ())
    }

    /// Answers a command, seen only by whoever used it.
    pub async fn answer_interaction(&self, id: &str, token: &str, content: &str) -> Result<(), Failed> {
        let body = json!({ "type": 4, "data": { "content": content, "flags": 64 } });
        self.call(Method::POST, &format!("/interactions/{id}/{token}/callback"), Some(&body), false).await.map(|_| ())
    }

    /// Where the bot is sent to be added to a server.
    pub fn invite_url(application: &str) -> String {
        format!("https://discord.com/oauth2/authorize?client_id={application}&permissions={PERMISSIONS}&scope=bot%20applications.commands")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emoji_are_put_in_a_path_encoded() {
        assert_eq!(path_part("👍"), "%F0%9F%91%8D");
        assert_eq!(path_part("ok"), "ok");
    }

    #[test]
    fn the_invite_asks_for_what_the_bridge_does_and_no_more() {
        assert_eq!(PERMISSIONS, 1024 + 2048 + 274877906944 + 34359738368 + 65536 + 64 + 536870912);
        assert!(Discord::invite_url("123").contains("permissions=309774584896"));
    }
}
