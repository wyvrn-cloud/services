//! A community here moved to another server, server to server, over DIDComm
//! (community-move/1.0): what the host does for wyvrn-community's `moving.rs`.
//!
//! Its owner makes a migration code on their "Move to your own server" page, or
//! a host admin with `wyvrn-community-host move-code <name>`. Once the new server
//! has used it the community is `moving` (read-only, as for an export); once that
//! server has everything and says so, it is `moved-out`: still served here,
//! read-only, its `community` naming where it went, for
//! `[host] moved_out_days` (7), and then removed for good by housekeeping, unless
//! a host admin keeps it (`keep <name>`, or the admin page).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use serde_json::Value;
use wyvrn_community::moving::Departure;
use wyvrn_community::server::AppState;

use crate::registry::State;
use crate::tenants::Host;

/// How long a community moved away stays here, unless the configuration says.
pub const MOVED_OUT_DAYS: u32 = 7;

pub struct HostDeparture {
    pub host: Weak<Host>,
    pub community: String,
}

impl HostDeparture {
    fn host(&self) -> anyhow::Result<Arc<Host>> {
        self.host.upgrade().ok_or_else(|| anyhow::anyhow!("the host is stopping"))
    }
}

impl Departure for HostDeparture {
    fn snapshots(&self) -> PathBuf {
        match self.host.upgrade() {
            Some(host) => host.config.storage.dir.join(".moves").join(&self.community),
            None => PathBuf::from(".moves").join(&self.community),
        }
    }

    fn snapshot(&self, _state: &Arc<AppState>, into: &Path) -> anyhow::Result<()> {
        // As an export's data/, files brought down from any bucket.
        self.host()?.snapshot(&self.community, into, true)
    }

    fn freeze(&self, _state: &Arc<AppState>) -> anyhow::Result<()> {
        self.host()?.set_state(&self.community, State::Moving, None)?;
        Ok(())
    }

    fn thaw(&self, _state: &Arc<AppState>) -> anyhow::Result<()> {
        self.host()?.set_state(&self.community, State::Active, None)?;
        Ok(())
    }

    fn handed_off(&self, _state: &Arc<AppState>, moved_to: &Value) -> anyhow::Result<Option<i64>> {
        let host = self.host()?;
        let days = host.config.host.moved_out_days.unwrap_or(MOVED_OUT_DAYS);
        let until = (days > 0).then(|| wyvrn_service::now() + i64::from(days) * 24 * 60 * 60);
        host.exports.forget(&self.community);
        host.set_state(&self.community, State::MovedOut, until)?;
        tracing::warn!(community = %self.community, %moved_to, ?until, "moved to another server: read-only here until then");
        // Opened again without its address (the new server's to write now), once
        // this answer has gone.
        let (weak, name) = (self.host.clone(), self.community.clone());
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            if let Some(host) = weak.upgrade() {
                host.unload(&name);
            }
        });
        Ok(until)
    }
}

impl Host {
    /// A migration code for `name`, from the command line (a host admin's). Blocks.
    pub fn move_code(&self, name: &str, valid_for: i64) -> anyhow::Result<wyvrn_community::moving::Code> {
        let record = self.registry.get(name)?.ok_or_else(|| anyhow::anyhow!("there is no community called {name}"))?;
        anyhow::ensure!(record.state == State::Active, "{name} is {}: only an open community can be moved", record.state.as_str());
        let stores = self.stores(&record, record.storage)?;
        let settings = self.settings(&record);
        let did = wyvrn_community::moving::community_did(&settings, &stores)?;
        let store = match self.loaded(name) {
            Some(tenant) => return wyvrn_community::moving::make_code(&tenant.state.community.store, &did, &settings.server.public_url, valid_for, wyvrn_service::now()),
            None => wyvrn_community::store::Store::open(&stores.community)?,
        };
        wyvrn_community::moving::make_code(&store, &did, &settings.server.public_url, valid_for, wyvrn_service::now())
    }

    /// What `name`'s move stands at, in lines.
    pub fn move_status(&self, name: &str) -> anyhow::Result<Vec<String>> {
        let record = self.registry.get(name)?.ok_or_else(|| anyhow::anyhow!("there is no community called {name}"))?;
        let stores = self.stores(&record, record.storage)?;
        let mut lines = vec![format!("{name} is {}{}", record.state.as_str(), record.sealed_until.map(|until| format!(", kept until {until}")).unwrap_or_default())];
        lines.extend(wyvrn_community::moving::status(&wyvrn_community::store::Store::open(&stores.community)?, wyvrn_service::now())?);
        Ok(lines)
    }

    /// Calls `name`'s move off from the command line: open again.
    pub fn move_cancel(&self, name: &str) -> anyhow::Result<String> {
        let record = self.registry.get(name)?.ok_or_else(|| anyhow::anyhow!("there is no community called {name}"))?;
        anyhow::ensure!(record.state != State::MovedOut, "{name} has moved away already: nothing to call off");
        let settings = self.settings(&record);
        let stores = self.stores(&record, record.storage)?;
        let said = wyvrn_community::moving::cancel_offline(&settings, &stores)?;
        if record.state == State::Moving {
            self.registry.set_state(name, State::Active, None)?;
        }
        Ok(said)
    }
}
