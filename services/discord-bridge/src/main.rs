use std::sync::Arc;

use anyhow::Context;

use wyvrn_discord_bridge::{bridge::Bridge, config::Config, discord::Discord, gateway, pages::Pages, server, store::Store};

const USAGE: &str = "\
wyvrn-discord-bridge [--config <path>] [serve]                 run the bridge
wyvrn-discord-bridge [--config <path>] join <community> [code] ask to join a community
wyvrn-discord-bridge [--config <path>] communities             the communities it is in
wyvrn-discord-bridge [--config <path>] webhooks <community>    the webhooks it has posted by on the Discord server
                                                               linked to it, now or once, as the community's
                                                               import-discord --skip-webhooks takes them: what
                                                               they said was said there first

The config path is --config, else $BRIDGE_CONFIG, else config/default.toml.
The Discord bot's token is DISCORD_BOT_TOKEN.";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let config_path = match args.iter().position(|arg| arg == "--config") {
        Some(at) if at + 1 < args.len() => {
            let path = args.remove(at + 1);
            args.remove(at);
            path
        }
        Some(_) => anyhow::bail!("--config needs a path\n\n{USAGE}"),
        None => std::env::var("BRIDGE_CONFIG").unwrap_or_else(|_| "config/default.toml".to_string()),
    };
    let config = Config::load(&config_path)?;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        [] | ["serve"] => serve(config).await,
        ["join", community] | ["join", community, _] => {
            let bridge = build(&config)?.0;
            let let_in = bridge.join(community, args.get(2).copied()).await?;
            println!("{}", if let_in { "joined: approve it as a bot and make it an admin there" } else { "waiting to be let in" });
            Ok(())
        }
        ["communities"] => {
            for (did, name) in open_store(&config)?.communities()? {
                println!("{did}\t{}", name.unwrap_or_default());
            }
            Ok(())
        }
        ["webhooks", community] => {
            let ids = open_store(&config)?.webhooks_ever(community)?;
            anyhow::ensure!(!ids.is_empty(), "no webhooks for {community}: no channel of it was ever paired");
            println!("--skip-webhooks {}", ids.join(","));
            Ok(())
        }
        ["help" | "--help" | "-h"] => {
            println!("{USAGE}");
            Ok(())
        }
        _ => anyhow::bail!("unrecognized arguments\n\n{USAGE}"),
    }
}

fn open_store(config: &Config) -> anyhow::Result<Store> {
    let location = wyvrn_service::db::Location::from_env("BRIDGE", &config.store.path)?;
    Store::open(&location)
}

/// What the bridge calls itself in a community, unless the settings say otherwise.
const NAME: &str = "Discord Bridge";
const DESCRIPTION: &str = "An unofficial bridge between this community and a Discord server: posts, replies, reactions and files pass both ways between paired channels. Not made by or affiliated with Discord.";

/// The bridge's picture from a file the settings name (`BRIDGE_PROFILE_PICTURE`).
fn picture_file(path: &std::path::Path) -> anyhow::Result<wyvrn_service::profile::Picture> {
    use base64::Engine;
    let bytes = std::fs::read(path).with_context(|| format!("the bridge's picture, {}", path.display()))?;
    let media_type = match path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        _ => anyhow::bail!("the bridge's picture, {}, has to be a PNG, JPEG, WebP or GIF", path.display()),
    };
    anyhow::ensure!(bytes.len() <= wyvrn_service::address::MAX_PICTURE_BYTES, "the bridge's picture, {}, is over {} KB", path.display(), wyvrn_service::address::MAX_PICTURE_BYTES / 1024);
    Ok(wyvrn_service::profile::Picture { media_type: media_type.into(), base64: base64::engine::general_purpose::STANDARD.encode(bytes) })
}

fn build(config: &Config) -> anyhow::Result<(Arc<Bridge>, Option<wyvrn_service::address::Published>)> {
    let location = wyvrn_service::db::Location::from_env("BRIDGE", &config.store.path)?;
    let identity = wyvrn_service::identity::load_or_generate(&location, &config.identity.path, "discord-bridge")?;
    let (agent, did_document) = server::build_agent(config, identity)?;
    let discord = config.discord.token.as_deref().map(|token| Discord::new(&config.discord.api, token));
    let profile = config.profile.or("BRIDGE", NAME, DESCRIPTION);
    let picture = match &profile.picture {
        Some(path) => Some(picture_file(path)?),
        None => Some(wyvrn_discord_bridge::bridge::default_picture()),
    };
    let bridge = Bridge::new(agent, open_store(config)?, discord, profile.name.as_deref().unwrap_or(NAME), profile.description.as_deref().unwrap_or_default())
        .with_cdn(&config.discord.cdn)
        .with_picture(picture);
    Ok((Arc::new(bridge), did_document))
}

async fn serve(config: Config) -> anyhow::Result<()> {
    wyvrn_service::logging::init();
    let (bridge, did_document) = build(&config)?;
    tracing::info!(did = %bridge.agent.did(), url = %config.server.public_url, discord = bridge.discord.is_some(), "bridge ready");
    if let Some(discord) = bridge.discord.clone() {
        let (events, mut taken) = tokio::sync::mpsc::channel(1000);
        tokio::spawn(gateway::run(discord, config.discord.gateway.clone(), events));
        let bridge = bridge.clone();
        tokio::spawn(async move {
            while let Some((name, data)) = taken.recv().await {
                if let Err(error) = bridge.discord_event(&name, &data).await {
                    tracing::warn!(event = %name, %error, "couldn't bridge from Discord");
                }
            }
        });
    } else {
        tracing::warn!("no DISCORD_BOT_TOKEN: nothing is bridged");
    }
    // Events, each side's looked at for what the other lacks, every few minutes.
    if bridge.discord.is_some() {
        let bridge = bridge.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            loop {
                bridge.events_tick().await;
                tokio::time::sleep(std::time::Duration::from_secs(wyvrn_discord_bridge::events::TICK)).await;
            }
        });
    }
    // Its name, description and picture, to the communities it is in already.
    tokio::spawn({
        let bridge = bridge.clone();
        async move { bridge.tell_profile().await }
    });
    let state = Arc::new(server::AppState { bridge, pages: Pages::default(), did_document });
    wyvrn_service::http::serve(&config.server.bind, server::router(state)).await
}
