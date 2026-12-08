use std::sync::Arc;

use anyhow::Context;
use wyvrn_did_host::{
    config::Config,
    host::Host,
    names::Name,
    server::{self, AppState},
    store::Store,
};
use wyvrn_service::now;

const USAGE: &str = "\
wyvrn-did-host [--config <path>] [serve]             run the host
wyvrn-did-host [--config <path>] names               every name the host knows of
wyvrn-did-host [--config <path>] assign <name> <did> set a name aside for a DID to claim
wyvrn-did-host [--config <path>] assign <name> none  set a name aside for nobody
wyvrn-did-host [--config <path>] free <name>         end what is hosted under a name

The config path is --config, else $DID_HOST_CONFIG, else config/default.toml.
`assign` and `free` are what an admin's messages do, for whoever is at the machine.";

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
        None => std::env::var("DID_HOST_CONFIG").unwrap_or_else(|_| "config/default.toml".to_string()),
    };
    let config = Config::load(&config_path)?;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        [] | ["serve"] => serve(config).await,
        ["names"] => names(&config),
        ["assign", name, holder] => assign(&config, name, (*holder != "none").then_some(*holder)),
        ["free", name] => free(&config, name),
        ["help" | "--help" | "-h"] => {
            println!("{USAGE}");
            Ok(())
        }
        _ => anyhow::bail!("unrecognized arguments\n\n{USAGE}"),
    }
}

fn open_store(config: &Config) -> anyhow::Result<Store> {
    // In the file the configuration names, unless the environment names a
    // database (DID_HOST_DATABASE_URL or DATABASE_URL: mysql://user:password@host/database).
    let location = wyvrn_service::db::Location::from_env("DID_HOST", &config.store.path)?;
    Store::open(&location).with_context(|| format!("store {location}"))
}

fn host(config: &Config) -> anyhow::Result<Host> {
    Ok(Host::new(open_store(config)?, config.host.clone(), didcomm_quickstart::default_resolver()))
}

fn name(config: &Config, text: &str) -> anyhow::Result<Name> {
    Name::parse(text, config.host.max_labels).with_context(|| format!("{text:?} is not a name this host allows"))
}

fn names(config: &Config) -> anyhow::Result<()> {
    let host = host(config)?;
    for record in host.store.all()? {
        let state = match Name::parse(&record.name, usize::MAX) {
            Some(name) => host.state_of(&name, Some(&record), now()).as_str(),
            None => "?",
        };
        println!(
            "{}\t{}\t{}\t{}",
            record.name,
            state,
            record.did.as_deref().unwrap_or("-"),
            record.assigned.as_deref().map(|did| format!("for {did}")).unwrap_or_default(),
        );
    }
    Ok(())
}

fn assign(config: &Config, text: &str, holder: Option<&str>) -> anyhow::Result<()> {
    let name = name(config, text)?;
    let store = open_store(config)?;
    if store.get(&name.as_did_path())?.is_some_and(|r| r.did.is_some()) {
        anyhow::bail!("a DID is hosted under {name}; free it first");
    }
    store.assign(&name.as_did_path(), holder)?;
    println!("{name} is set aside for {}", holder.unwrap_or("nobody"));
    Ok(())
}

fn free(config: &Config, text: &str) -> anyhow::Result<()> {
    let name = name(config, text)?;
    let store = open_store(config)?;
    let was = store.get(&name.as_did_path())?.and_then(|r| r.did);
    store.free(&name.as_did_path())?;
    println!("{name} is free{}", was.map(|did| format!(" (it was {did})")).unwrap_or_default());
    Ok(())
}

async fn serve(config: Config) -> anyhow::Result<()> {
    wyvrn_service::logging::init();

    // Kept with the store: in the database, for a service that has one.
    let location = wyvrn_service::db::Location::from_env("DID_HOST", &config.store.path)?;
    let identity = wyvrn_service::identity::load_or_generate(&location, &config.identity.path, "did-host")?;
    let (agent, did_document) = server::build_agent(&config, identity)?;
    if let Some(mediator) = &config.mediator {
        wyvrn_service::mediator::register(&agent, mediator).await?;
    }
    let mut host = host(&config)?;
    if config.host.witness {
        // Kept with the host's other keys, sealed as they are.
        let witness = wyvrn_did_host::witness::Witness::load_or_make(&host.store, &wyvrn_did_host::witness::bound_to(agent.identity()))?;
        tracing::info!(witness = %witness.did, "witnessing the logs hosted here");
        host = host.with_witness(witness);
    }
    tracing::info!(
        did = %agent.did(),
        domain = %config.host.domain,
        names = host.store.all()?.len(),
        admins = config.host.admins.len(),
        "host ready"
    );

    let state = Arc::new(AppState { agent, host, did_document, admin: Default::default() });
    tokio::spawn(server::run_staleness_checks(state.clone()));
    tokio::spawn(server::run_pending(state.clone()));
    tokio::spawn(server::run_lapse_checks(state.clone()));
    if let Some(mediator) = &config.mediator {
        let service = Arc::new(server::HostService(state.clone()));
        tokio::spawn(wyvrn_service::mediator::run_pickups(service, mediator.poll_every()));
    }
    wyvrn_service::http::serve(&config.server.bind, server::router(state)).await
}
