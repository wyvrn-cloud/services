use std::sync::Arc;

use wyvrn_discord_bridge::{bridge::Bridge, config::Config, discord::Discord, gateway, pages::Pages, server, store::Store};

const USAGE: &str = "\
wyvrn-discord-bridge [--config <path>] [serve]                 run the bridge
wyvrn-discord-bridge [--config <path>] join <community> [code] ask to join a community
wyvrn-discord-bridge [--config <path>] communities             the communities it is in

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

fn build(config: &Config) -> anyhow::Result<(Arc<Bridge>, Option<wyvrn_service::address::Published>)> {
    let location = wyvrn_service::db::Location::from_env("BRIDGE", &config.store.path)?;
    let identity = wyvrn_service::identity::load_or_generate(&location, &config.identity.path, "discord-bridge")?;
    let (agent, did_document) = server::build_agent(config, identity)?;
    let discord = config.discord.token.as_deref().map(|token| Discord::new(&config.discord.api, token));
    let profile = config.profile.or("BRIDGE", "Discord bridge", "Bridges this community's channels with a Discord server's.");
    let bridge = Bridge::new(agent, open_store(config)?, discord, profile.name.as_deref().unwrap_or("Discord bridge"), profile.description.as_deref().unwrap_or_default()).with_cdn(&config.discord.cdn);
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
    let state = Arc::new(server::AppState { bridge, pages: Pages::default(), did_document });
    wyvrn_service::http::serve(&config.server.bind, server::router(state)).await
}
