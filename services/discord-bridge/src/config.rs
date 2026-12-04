//! `config/default.toml`, and the environment over it.

use std::path::{Path, PathBuf};

use serde::Deserialize;
pub use wyvrn_service::address::DidMethod;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub server: ServerConfig,
    pub identity: PathConfig,
    pub store: PathConfig,
    #[serde(default)]
    pub discord: DiscordConfig,
    /// Who the bridge says it is, to someone looking its DID up, and to the
    /// communities it is in.
    #[serde(default)]
    pub profile: wyvrn_service::address::ProfileConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerConfig {
    pub bind: String,
    pub public_url: String,
    #[serde(default)]
    pub did_method: DidMethod,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PathConfig {
    pub path: PathBuf,
}

#[derive(Clone, Deserialize)]
#[serde(default)]
pub struct DiscordConfig {
    /// Discord's REST API (a stand-in's, in tests).
    pub api: String,
    /// The bot's token: `DISCORD_BOT_TOKEN`. Without one, nothing is bridged and the
    /// admin page says so.
    #[serde(skip)]
    pub token: Option<String>,
    /// The gateway's address, where it isn't the one Discord names (tests).
    pub gateway: Option<String>,
    /// Where Discord serves people's pictures (a stand-in's, in tests).
    pub cdn: String,
}

impl Default for DiscordConfig {
    fn default() -> Self {
        Self { api: "https://discord.com/api/v10".into(), token: None, gateway: None, cdn: "https://cdn.discordapp.com".into() }
    }
}

// (Never printed whole: it holds the token.)
impl std::fmt::Debug for DiscordConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiscordConfig").field("api", &self.api).field("token", &self.token.as_ref().map(|_| "(set)")).field("gateway", &self.gateway).field("cdn", &self.cdn).finish()
    }
}

impl Config {
    /// Reads `path`, then the environment: `BRIDGE_BIND`, `BRIDGE_PUBLIC_URL`,
    /// `BRIDGE_DID_METHOD`, `BRIDGE_DISCORD_API`, `BRIDGE_DISCORD_CDN`, and the bot's
    /// `DISCORD_BOT_TOKEN`.
    pub fn load(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("reading config {}: {e}", path.display()))?;
        let mut config: Self = toml::from_str(&text)?;
        config.apply_env()?;
        Ok(config)
    }

    pub fn apply_env(&mut self) -> anyhow::Result<()> {
        let env = |name: &str| std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        if let Some(bind) = env("BRIDGE_BIND") {
            self.server.bind = bind;
        }
        if let Some(url) = env("BRIDGE_PUBLIC_URL") {
            self.server.public_url = url;
        }
        if let Some(method) = env("BRIDGE_DID_METHOD") {
            self.server.did_method = DidMethod::parse(&method, "BRIDGE_DID_METHOD")?;
        }
        if let Some(api) = env("BRIDGE_DISCORD_API") {
            self.discord.api = api;
        }
        if let Some(cdn) = env("BRIDGE_DISCORD_CDN") {
            self.discord.cdn = cdn;
        }
        if let Some(token) = env("DISCORD_BOT_TOKEN") {
            self.discord.token = Some(token);
        }
        if !self.server.public_url.ends_with('/') {
            self.server.public_url.push('/');
        }
        self.discord.api = self.discord.api.trim_end_matches('/').to_string();
        self.discord.cdn = self.discord.cdn.trim_end_matches('/').to_string();
        Ok(())
    }
}
