//! Running a community server: what `wyvrn-community` and `wyvrn-claude` both
//! start (the latter with an assistant answering in its channels), and what
//! `wyvrn-community-host` opens once for each community it keeps ([`open`]).

use std::sync::Arc;

use anyhow::Context;
use wyvrn_service::db::Location;
use wyvrn_service::hosted_address::{Address, Holding};
use wyvrn_service::now;

use crate::{
    assistant::Assistant,
    community::Community,
    config::Config,
    server::{self, AppState},
    store::Store,
};

/// Where each of a community's stores is. The community's own also keeps its
/// keys (for a database), what an admin changed of its profile, and its public
/// address's log; its packs and its files' records are kept apart, since their
/// tables share names with its own.
#[derive(Debug, Clone)]
pub struct Stores {
    pub community: Location,
    pub stickers: Option<Location>,
    pub files: Option<Location>,
}

impl Stores {
    /// Where the configuration and the environment say, for a community that is
    /// the only one its process runs: `COMMUNITY_DATABASE_URL` (or `DATABASE_URL`),
    /// `COMMUNITY_STICKERS_DATABASE_URL` and `COMMUNITY_FILES_DATABASE_URL`, each
    /// else its file.
    ///
    /// Packs or files' records named to the community's own database (a bare
    /// `DATABASE_URL`, or the same URL given twice) are kept there under tables of
    /// their own, `s_<table>` and `f_<table>`, as a community host keeps a
    /// community's three stores in one database: their tables share names with
    /// the community's. The community's own tables keep their names.
    pub fn from_env(config: &Config) -> anyhow::Result<Self> {
        let community = Location::from_env("COMMUNITY", &config.store.path)?;
        let stickers = config.stickers.as_ref().map(|stickers| Location::from_env("COMMUNITY_STICKERS", &stickers.path)).transpose()?;
        let files = config.files.as_ref().map(|files| Location::from_env("COMMUNITY_FILES", &files.dir.join("files.sqlite"))).transpose()?;
        Ok(Self::beside(community, stickers, files))
    }

    /// `community`, `stickers` and `files`, with whichever of the last two is the
    /// community's own MySQL database put under its prefix there (`from_env`).
    pub fn beside(community: Location, stickers: Option<Location>, files: Option<Location>) -> Self {
        let apart = |location: Location, prefix: &str| match (&community, &location) {
            (Location::MySql(own), Location::MySql(other)) if own == other => in_database(own, prefix).unwrap_or(location),
            _ => location,
        };
        let stickers = stickers.map(|location| apart(location, STICKERS_PREFIX));
        let files = files.map(|location| apart(location, FILES_PREFIX));
        Self { community, stickers, files }
    }
}

/// The prefixes a community's packs' and files' tables have in its own database,
/// the same as a community host gives them (community-host's `tenants.rs`).
pub const STICKERS_PREFIX: &str = "s_";
pub const FILES_PREFIX: &str = "f_";

/// The tables under `prefix` in the database `url` names
/// (`mysql://user:password@host:port/database[?options]`), on the same server.
fn in_database(url: &str, prefix: &str) -> Option<Location> {
    let (path, options) = url.split_once('?').map_or((url, None), |(path, options)| (path, Some(options)));
    let (server, database) = path.rsplit_once('/')?;
    if server.ends_with('/') || database.is_empty() {
        return None;
    }
    let server = match options {
        Some(options) => format!("{server}?{options}"),
        None => server.to_string(),
    };
    Some(Location::Shared { server, database: database.to_string(), prefix: prefix.to_string() })
}

/// The files members attach, if the community keeps them: what the bucket
/// commands work on.
pub fn open_files(config: &Config) -> anyhow::Result<Option<crate::files::Files>> {
    let stores = Stores::from_env(config)?;
    match (&config.files, &stores.files) {
        (Some(files), Some(location)) => Ok(Some(crate::files::Files::open(files, location, &config.server.public_url)?)),
        _ => Ok(None),
    }
}

pub fn open_store(config: &Config) -> anyhow::Result<Store> {
    // In the file the configuration names, unless the environment names a
    // database (COMMUNITY_DATABASE_URL or DATABASE_URL: mysql://user:password@host/database).
    let location = Location::from_env("COMMUNITY", &config.store.path)?;
    Store::open(&location).with_context(|| format!("store {location}"))
}

/// How a community is opened beside its configuration and its stores.
#[derive(Default)]
pub struct Opening {
    /// The start of the environment settings that may say who it is
    /// (`COMMUNITY`: `COMMUNITY_PROFILE_NAME`, …); none where one process keeps
    /// many communities, which the environment can't speak for one by one.
    pub profile_env: Option<&'static str>,
    /// The public address it holds at a DID host, if any.
    pub address: Option<Address>,
    /// What its voice participants' tokens start with (see [`crate::voice::Rooms`]).
    pub voice_tokens: String,
    /// An assistant answering in its channels.
    pub assistant: Option<Assistant>,
    /// Pages its host adds for its owner alone (see `AppState::owner_pages`).
    pub owner_pages: Option<Arc<dyn wyvrn_service::admin::Pages>>,
    /// What moving it to another server needs of whoever runs it
    /// (community-move/1.0, moving.rs); none, and it can't be moved so.
    pub departure: Option<Arc<dyn crate::moving::Departure>>,
}

/// A community, opened: its state, which [`server::router`] serves, and its hold
/// on its public address, to be run for as long as it is open.
pub struct Opened {
    pub state: Arc<AppState>,
    pub holding: Option<Holding>,
}

/// Opens `config`'s community from `stores`, ready to be served. Nothing here
/// reads the environment, and nothing is started: the caller runs the holding,
/// and the background work (`server::deliver_pending`, `polls_once`, `sweep_once`,
/// `prune_once`), as it sees fit.
pub async fn open(config: &Config, stores: &Stores, opening: Opening) -> anyhow::Result<Opened> {
    let location = &stores.community;
    let speak_as_did_web = speaks_as_did_web(opening.profile_env)?;
    // Kept with the store: in the database, for a service that has one.
    let identity = wyvrn_service::identity::load_or_generate(location, &config.identity.path, "community")?;
    // Its DID's Ed25519 key, which also signs what announcement channels send
    // other services (announcements.rs).
    let signing_seed = signing_seed(&identity);
    let (agent, did_document) = server::build_agent_for(config, identity, opening.profile_env)?;
    // What an admin has changed of its name, description and picture is kept with
    // the rest, and laid over the settings.
    let kept = wyvrn_service::profile::Kept::open(location, "community")?;
    let store = Store::open(location).with_context(|| format!("store {location}"))?;
    // On the web: on for a community made now, off for one from before (until an
    // admin turns it on). Settled before anyone is let in.
    let web = crate::web::Web::new(config)?.map(Arc::new);
    if web.is_some() {
        crate::web::settle_new(&store)?;
    }
    let mut community = Community::new(store, config.community.clone(), Some(kept))?.with_voice(config.voice.clone());
    community.web_url = web.as_ref().map(|web| web.url.to_string());
    community.public_url = config.server.public_url.clone();
    community.signing_seed = signing_seed;
    community.assistant = opening.assistant.as_ref().map(Assistant::listing);
    if let Some(stickers) = &stores.stickers {
        let expressions = crate::expressions::Expressions::open(stickers, &config.server.public_url, &config.community).context("the community's packs")?;
        // Packs made as the DID it had before it moved are its own still.
        match expressions.adopt(&agent.did()) {
            Ok(0) => {}
            Ok(former) => tracing::info!(former, "packs made as the community's former DID are its own DID's now"),
            Err(error) => tracing::warn!(%error, "couldn't make the packs of the community's former DID its own"),
        }
        community.expressions = Some(expressions);
    }
    if let (Some(files), Some(location)) = (&config.files, &stores.files) {
        community.files = Some(crate::files::Files::open(files, location, &config.server.public_url).context("the files members attach")?);
    }
    if let Some(document) = &did_document {
        document.changed(&community.changed());
    }
    community.admit_configured(now())?;

    let mut state = AppState::new(agent, Default::default(), community, did_document, didcomm_quickstart::default_resolver());
    // Participant ids and tokens made from the community's own key: the same after
    // a restart for a device that joins again naming the participant it was.
    let rooms = crate::voice::Rooms::with_token_prefix(&opening.voice_tokens);
    state.rooms = match &signing_seed {
        Some(seed) => rooms.with_secret(crate::voice::secret_from(seed)),
        None => rooms,
    };
    state.owner_pages = opening.owner_pages;
    state.departure = opening.departure;
    state.web = web;
    // Read whether or not the web view is on (WYV-98).
    state.clients = crate::clients::Clients::new(&config.trusted_proxies())?;
    // Every secret kept sealed, opened now beside the identity (WYV-111): one that
    // doesn't open stops the start, and WYVRN_SEAL_ADOPT_PLAIN adopts them all.
    let sealing = state.community.sealing();
    crate::web::settle_secret(&state.community.store, &sealing)?;
    crate::web::oidc::settle_keys(&state.community.store, &sealing)?;
    state.community.settle_secrets()?;
    let state = Arc::new(match opening.assistant {
        Some(assistant) => {
            tracing::info!(name = %assistant.config.name, model = %assistant.config.model, "an assistant answers in every channel");
            state.with_assistant(assistant)
        }
        None => state,
    });
    let holding = match (opening.address, state.did_document.clone()) {
        (Some(address), Some(document)) => Some(holding(&state, address, document, location, speak_as_did_web)?),
        _ => None,
    };
    Ok(Opened { state, holding })
}

/// Whether a community that holds a public address speaks as its own `did:web`
/// rather than as the address (`COMMUNITY_SPEAK_AS`: `address`, the default, or
/// `did-web`). Speaking as its `did:web`, it holds the address only to be verified
/// by it: the address's history says the `did:web` is the community's
/// (`alsoKnownAs`, each naming the other). Only a server of its own says so: a
/// host's communities speak as their addresses.
fn speaks_as_did_web(profile_env: Option<&str>) -> anyhow::Result<bool> {
    let Some(prefix) = profile_env else { return Ok(false) };
    let setting = format!("{prefix}_SPEAK_AS");
    match std::env::var(&setting).ok().map(|value| value.trim().to_ascii_lowercase()).filter(|value| !value.is_empty()).as_deref() {
        None | Some("address") => Ok(false),
        Some("did-web") => Ok(true),
        Some(other) => anyhow::bail!("{setting}={other:?}: say address or did-web"),
    }
}

/// The community's hold on `address`: asked of its DID host as its `did:web`, and
/// spoken as once held.
fn holding(state: &Arc<AppState>, address: Address, document: wyvrn_service::address::Published, location: &Location, speak_as_did_web: bool) -> anyhow::Result<Holding> {
    let asking = state.clone();
    let ask: wyvrn_service::hosted_address::Ask = Box::new(move |to, message| {
        let asking = asking.clone();
        // As its did:web, which the host set the name aside for, whatever
        // DID the service speaks as to everyone else.
        Box::pin(async move { Ok(asking.agent.request_as(asking.agent.base_did(), &to, &message).await?.message) })
    });
    let kept = wyvrn_service::hosted_address::Kept::open(location, "community")?;
    let speaking = state.clone();
    let held: wyvrn_service::hosted_address::Held = Box::new(move |did, address| {
        let speaking = speaking.clone();
        Box::pin(async move {
            match speak_as_did_web {
                true => speaking.voice.keep_own(&speaking.agent, &did, &address, wyvrn_service::now()).await,
                false => speaking.voice.take_up(&speaking.agent, &did, &address, wyvrn_service::now()).await,
            }
        })
    });
    // Its owners (and, where none are configured, its admins as well) are told
    // when its address is about to lapse at its DID host, which they wouldn't hear
    // from a community that is down (did-hosting/1.0, "Names that lapse").
    let owning = state.clone();
    let contacts: wyvrn_service::hosted_address::Contacts = Box::new(move || owning.community.lapse_contacts());
    Ok(Holding::new(address, kept, document, ask)?.when_held(held).with_contacts(contacts))
}

/// Serves `config`'s community until stopped, with `assistant` answering in its
/// channels where there is one.
pub async fn serve(config: Config, assistant: Option<Assistant>) -> anyhow::Result<()> {
    wyvrn_service::logging::init();

    let stores = Stores::from_env(&config)?;
    // Moving here from another server first (COMMUNITY_MOVE_CODE), or carrying on
    // with a move that was stopped: before the keys are made, which would make it
    // an empty community at the address.
    move_in_first(&config, &stores).await?;
    // A public address at a DID host, if it is set to hold one (COMMUNITY_PUBLIC_ADDRESS):
    // taken up once the service is serving, and kept up to date from then on.
    let address = Address::from_env("COMMUNITY")?;
    let departure = Arc::new(crate::moving::Standalone::new(config.clone(), stores.clone()));
    // The owner's page for taking a Storm moved here back where it came from.
    let move_back = Arc::new(crate::moving_back::MoveBack::new(departure.clone()));
    let opening = Opening { profile_env: Some("COMMUNITY"), address, voice_tokens: String::new(), assistant, owner_pages: Some(move_back.clone()), departure: Some(departure.clone()) };
    let Opened { state, holding } = open(&config, &stores, opening).await?;
    let _ = move_back.state.set(Arc::downgrade(&state));
    if let Some(mediator) = &config.mediator {
        wyvrn_service::mediator::register(&state.agent, mediator).await?;
    }
    let members = state.community.store.members()?;
    tracing::info!(did = %state.agent.did(), url = %config.server.public_url, name = %config.community.name, members = members.len(), channels = state.community.store.channels()?.len(), "community server ready");
    if members.is_empty() {
        tracing::warn!("nobody is let in yet: set COMMUNITY_ADMINS, or run `wyvrn-community add <did> admin`");
    }
    if let Some(holding) = holding {
        let store = &state.community.store;
        if store.setting(crate::moving::MOVED_TO_SETTING)?.is_some() {
            // Moved away: the address is the new server's to write. Still spoken
            // as, never written, so that whoever knows the community by it is
            // answered, and told where it went, until it names the new server.
            tracing::warn!("this community has moved away: read-only here, and its address left to the new server (`wyvrn-community remove-moved` removes it)");
            let task = tokio::spawn(holding.keep_speaking());
            *departure.holding.lock().unwrap_or_else(|p| p.into_inner()) = Some(task.abort_handle());
        } else {
            let task = if crate::moving::outgoing(store)?.is_some() { tokio::spawn(holding.keep_speaking()) } else { tokio::spawn(holding.run()) };
            *departure.holding.lock().unwrap_or_else(|p| p.into_inner()) = Some(task.abort_handle());
        }
    }
    tokio::spawn(server::run_deliveries(state.clone()));
    tokio::spawn(crate::outgoing::run_outgoing(state.clone()));
    tokio::spawn(server::run_pruning(state.clone()));
    tokio::spawn(server::run_voice_sweep(state.clone()));
    tokio::spawn(server::run_ban_watch(state.clone()));
    tokio::spawn(server::claim_from_kept_profiles(state.clone()));
    tokio::spawn(server::run_member_telling(state.clone()));
    tokio::spawn(server::run_polls(state.clone()));
    if let Some(mediator) = &config.mediator {
        let service = Arc::new(server::CommunityService(state.clone()));
        tokio::spawn(wyvrn_service::mediator::run_pickups(service, mediator.poll_every()));
    }
    // The same proxies as every other limit by address here (WYV-73's DID fetches).
    let proxies = wyvrn_service::client_address::Proxies::parse(&config.trusted_proxies())?;
    wyvrn_service::http::serve_with(&config.server.bind, server::router(state), proxies).await
}

/// The move to this server, if one is to be made or carried on: with the code in
/// `COMMUNITY_MOVE_CODE` (or the file `COMMUNITY_MOVE_CODE_FILE` names), while the
/// server holds no keys yet. Once it has them the code is nothing to it.
pub async fn move_in_first(config: &Config, stores: &Stores) -> anyhow::Result<()> {
    let code = match std::env::var("COMMUNITY_MOVE_CODE_FILE").ok().filter(|path| !path.trim().is_empty()) {
        Some(path) => Some(std::fs::read_to_string(path.trim()).context("COMMUNITY_MOVE_CODE_FILE")?),
        None => std::env::var("COMMUNITY_MOVE_CODE").ok(),
    }
    .map(|code| code.trim().to_string())
    .filter(|code| !code.is_empty());
    let held = wyvrn_service::identity::load(&stores.community, &config.identity.path, "community")?.is_some();
    let going_on = crate::moving_in::in_progress(stores)?;
    if held && !going_on {
        if code.is_some() {
            tracing::warn!("COMMUNITY_MOVE_CODE is set, and this server holds its community already: the code is nothing to it now, remove it");
        }
        return Ok(());
    }
    if code.is_none() && !going_on {
        return Ok(());
    }
    loop {
        match crate::moving_in::move_in(config, stores, code.as_deref(), Default::default()).await? {
            crate::moving_in::Outcome::Done { tables, rows, files, did, handed_off, .. } => {
                tracing::warn!(%did, tables, rows, files, handed_off, "the community moved here: serving it now. Point its domain here, and remove COMMUNITY_MOVE_CODE");
                crate::moving_in::files_to_bucket(config).await?;
                return Ok(());
            }
            crate::moving_in::Outcome::Stopped { .. } => continue,
        }
    }
}

/// The seed of `identity`'s Ed25519 key, from its saved form.
fn signing_seed(identity: &didcomm_agent::Identity) -> Option<[u8; 32]> {
    use base64::Engine;
    let saved: serde_json::Value = serde_json::from_str(&identity.to_json().ok()?).ok()?;
    let d = saved["verification_key"]["d"].as_str()?;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(d).ok()?.try_into().ok()
}
