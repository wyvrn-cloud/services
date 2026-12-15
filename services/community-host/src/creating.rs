//! Making a community from the app (asked 2026-11-17): `community-create`, a
//! workflow at the host's DID for anyone, as far as the host's admins allow --
//! nobody (`closed`, where a host starts), whoever brings a code they hand out
//! (`codes`), or anyone (`anyone`), chosen on the admin page. The one who makes it
//! is its owner. Each person may have made so many here (`per_owner`), one at a
//! time a while apart (`every_seconds`); each client address so many a day
//! (`per_address_per_day`), and the whole host so many an hour (`per_hour`), as
//! a new DID for each costs nothing (HOST-5). What is made is handed back as
//! `artifacts`, `{ community, name, url }`, `community` the DID the app adds: its
//! public address where the host has a DID host, else its own.
//!
//! A page as the admin pages are (wyvrn_service::admin): one screen, its form, and
//! what was last done said at its top.

use std::collections::HashMap;
use std::sync::Mutex;

use serde_json::{json, Value};
use wyvrn_service::admin::{button, Page, Pages};

use crate::registry::Storage;
use crate::server::AppState;

pub const CREATE: &str = "community-create";
/// What its template id starts with (the open pages' prefix).
pub const PREFIX: &str = "community-";
const MODE: &str = "creating.mode";

/// Who may make a community here now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Closed,
    Codes,
    Anyone,
}

impl Mode {
    pub fn parse(said: &str) -> Option<Self> {
        match said {
            "closed" => Some(Self::Closed),
            "codes" => Some(Self::Codes),
            "anyone" => Some(Self::Anyone),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Codes => "codes",
            Self::Anyone => "anyone",
        }
    }
}

/// The open pages' workflows, kept as admin pages are.
pub fn open_pages() -> wyvrn_service::admin::Admin {
    wyvrn_service::admin::Admin::with_prefix(PREFIX)
}

/// What each person last made here, for their page's `artifacts`; and when each
/// client address launched one, for `per_address_per_day`.
#[derive(Default)]
pub struct Made(Mutex<HashMap<String, Value>>, Launches);

const DAY: i64 = 24 * 3600;

/// When each client address (its `client_address` bucket) launched a Storm here,
/// in the last day: in memory, so a restart forgets it (the hourly cap does not).
#[derive(Default)]
pub struct Launches(Mutex<HashMap<std::net::IpAddr, Vec<i64>>>);

/// Client addresses remembered at once, before the quietest are let go.
const ADDRESSES: usize = 10_000;

impl Launches {
    /// Whether `client` has launched fewer than `most` in the day before `now`.
    pub fn may(&self, client: std::net::IpAddr, now: i64, most: i64) -> bool {
        let mut launched = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let times = launched.entry(client).or_default();
        times.retain(|at| now - at < DAY);
        (times.len() as i64) < most
    }

    /// Notes that `client` launched one at `now`.
    pub fn note(&self, client: std::net::IpAddr, now: i64) {
        let mut launched = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if launched.len() >= ADDRESSES && !launched.contains_key(&client) {
            launched.retain(|_, times| times.iter().any(|at| now - at < DAY));
            if launched.len() >= ADDRESSES {
                let quietest = launched.iter().min_by_key(|(_, times)| times.iter().max().copied()).map(|(address, _)| *address);
                if let Some(address) = quietest {
                    launched.remove(&address);
                }
            }
        }
        launched.entry(client).or_default().push(now);
    }
}

impl AppState {
    /// The mode the admins chose, else the config's.
    pub fn creating_mode(&self) -> Mode {
        let host = &self.host;
        host.registry.setting(MODE).ok().flatten().and_then(|said| Mode::parse(&said)).or_else(|| Mode::parse(&host.config.creating.mode)).unwrap_or(Mode::Closed)
    }

    pub fn set_creating_mode(&self, mode: Mode) -> anyhow::Result<()> {
        self.host.registry.set_setting(MODE, mode.as_str())
    }

    /// The DID a community called `name` is known by: its public address once it
    /// holds it (its own store keeps the address's log), else its own (opened to
    /// learn it). The address is named after the community, but someone else may
    /// have taken that name at the DID host first: handing it out unheld sent the
    /// community's owner to whoever had (security review 2026-12, HOST-1).
    fn did_of(&self, name: &str) -> anyhow::Result<String> {
        if let Some(address) = self.host.address(name)? {
            let record = self.host.registry.get(name)?.ok_or_else(|| anyhow::anyhow!("there is no community called {name}"))?;
            let stores = self.host.stores(&record, record.storage)?;
            if wyvrn_service::hosted_address::Kept::open(&stores.community, "community")?.load(&address)?.is_some() {
                return Ok(address.did_web.clone());
            }
        }
        let tenant = tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(self.host.tenant(name)))?;
        tenant.map(|tenant| tenant.state.agent.did()).ok_or_else(|| anyhow::anyhow!("{name} was made and then couldn't be opened"))
    }
}

/// The open pages, as wyvrn_service::admin draws them, for whoever asks.
pub struct ForAnyone<'a>(pub &'a AppState);

impl Pages for ForAnyone<'_> {
    fn pages(&self) -> Vec<Page> {
        if self.0.creating_mode() == Mode::Closed {
            return Vec::new();
        }
        vec![Page { id: CREATE, title: "Launch a Storm", summary: "A Storm of your own, kept by this host.", events: &["create"] }]
    }

    fn view(&self, _page: &str, _owner: &str, _now: i64) -> anyhow::Result<Vec<Value>> {
        let state = self.0;
        let mode = state.creating_mode();
        if mode == Mode::Closed {
            return Ok(vec![json!({ "type": "text", "text": "Only this host's admins launch Storms here now." })]);
        }
        let creating = &state.host.config.creating;
        let mut fields = vec![
            json!({ "type": "text", "text": format!("It is yours: you are its owner, and can hand it on. Its name is its address, and can't be changed. You can have made {} here.", creating.per_owner) }),
            json!({ "type": "text-input", "form-id": "title", "label": "What it is called", "placeholder": "The Workshop", "required": true }),
            json!({ "type": "text-input", "form-id": "name", "label": "Its address (3 to 32 lowercase letters, digits and -)", "placeholder": "the-workshop", "required": true }),
        ];
        if mode == Mode::Codes {
            fields.push(json!({ "type": "text-input", "form-id": "code", "label": "The code you were given", "required": true }));
        }
        fields.push(button("Make it", "create", json!({})));
        Ok(vec![json!({ "type": "form", "children": fields })])
    }

    fn act(&self, _page: &str, event: &str, input: &Value, owner: &str, now: i64) -> Result<Option<String>, String> {
        let state = self.0;
        if event != "create" {
            return Err("That can't be done here.".into());
        }
        let mode = state.creating_mode();
        if mode == Mode::Closed {
            return Err("Only this host's admins launch Storms here now.".into());
        }
        let registry = &state.host.registry;
        let creating = &state.host.config.creating;
        let failed = |error: anyhow::Error| {
            tracing::error!(error = %format!("{error:#}"), "making a community from the app failed");
            "Something went wrong here; try again.".to_string()
        };
        if registry.made_by(owner).map_err(failed)? >= creating.per_owner {
            return Err(format!("You have launched {} Storms here, as many as one person may.", creating.per_owner));
        }
        if registry.last_made_by(owner).map_err(failed)?.is_some_and(|at| now - at < creating.every_seconds) {
            return Err("You made one a moment ago: wait a little before making another.".into());
        }
        // Open to anyone, a person here is only a DID, and a new one costs nothing:
        // held to their address too, and the host to so many an hour (security
        // review 2026-12, HOST-5). (With codes, the admins' codes are the limit.)
        // No address: a request from a proxy the host trusts, its own.
        let client = wyvrn_service::fetch_budget::request_client();
        let anyone = mode == Mode::Anyone;
        if anyone && creating.per_address_per_day > 0 && client.is_some_and(|client| !state.made.1.may(client, now, creating.per_address_per_day)) {
            return Err("As many Storms have been launched from where you are today as may be. Try again tomorrow.".into());
        }
        if anyone && creating.per_hour > 0 && registry.made_since(now - 3600).map_err(failed)? >= creating.per_hour {
            return Err("As many Storms have been launched here this hour as this host takes. Try again later.".into());
        }
        let name = input["name"].as_str().map(str::trim).unwrap_or_default().to_lowercase();
        let title: String = input["title"].as_str().map(str::trim).unwrap_or_default().chars().take(100).collect();
        if title.is_empty() {
            return Err("It needs a name to be called by.".into());
        }
        if !crate::registry::valid_name(&name) {
            return Err("Its address: 3 to 32 lowercase letters, digits and -, starting with a letter.".into());
        }
        let code = input["code"].as_str().map(str::trim).unwrap_or_default();
        if mode == Mode::Codes && !registry.use_code(code).map_err(failed)? {
            return Err("That code isn't one, or has been used.".into());
        }
        let storage = Storage::parse(&state.host.config.storage.default).unwrap_or(Storage::Sqlite);
        if state.host.leftover(&name).is_some() {
            if mode == Mode::Codes {
                let _ = registry.unuse_code(code);
            }
            return Err("That address is taken.".into());
        }
        let record = match registry.create(&name, &title, storage, owner, owner, now) {
            Ok(record) => record,
            Err(error) => {
                if mode == Mode::Codes {
                    let _ = registry.unuse_code(code);
                }
                return Err(error.to_string());
            }
        };
        let did = state.did_of(&record.name).map_err(failed)?;
        let url = format!("{}c/{}/", state.host.config.server.public_url, record.name);
        if let Some(client) = client {
            state.made.1.note(client, now);
        }
        tracing::info!(community = %record.name, owner = %owner, mode = mode.as_str(), "made a community from the app");
        state.made.0.lock().unwrap_or_else(|p| p.into_inner()).insert(owner.to_string(), json!({ "community": did, "name": record.name, "url": url }));
        Ok(Some(format!("{} is made. It opens in your app now.", record.title)))
    }

    fn artifacts(&self, _page: &str, owner: &str) -> Value {
        self.0.made.0.lock().unwrap_or_else(|p| p.into_inner()).get(owner).cloned().unwrap_or_else(|| json!({}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_launches_so_many_a_day() {
        let launches = Launches::default();
        let (here, there) = ("192.0.2.1".parse().unwrap(), "192.0.2.2".parse().unwrap());
        for at in [100, 200] {
            assert!(launches.may(here, at, 2));
            launches.note(here, at);
        }
        assert!(!launches.may(here, 300, 2));
        assert!(launches.may(there, 300, 2));
        // A day after the first, one more.
        assert!(launches.may(here, 100 + DAY, 2));
    }
}
