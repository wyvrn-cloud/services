//! The owner's "Move back" page, on a server of its own that a Storm moved to
//! (community-move/1.0's `return`): the move back run by the server itself, as
//! `wyvrn-community move-back` runs it beside the server.
//!
//! Run here, the server lets go of its public address first, so it writes no
//! entry of its own while the address is handed over, and is read-only at once
//! (moving_in::move_back_running). The page is listed to the owner only while
//! there is somewhere to go back to (where it moved from is kept), or a move
//! back from it has been tried since the server started.

use std::sync::{Arc, Mutex, OnceLock, Weak};

use serde_json::{json, Value};
use wyvrn_service::admin::{button, Page, Pages};

use crate::moving::Standalone;
use crate::server::AppState;

pub const MOVE_BACK: &str = "admin-move-back";

/// Where a move back from this page stands.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum Progress {
    #[default]
    Idle,
    Going,
    Done(String),
    Failed(String),
}

/// The owner's page on a single server.
pub struct MoveBack {
    /// The server, once it is open (the page is made before it).
    pub state: OnceLock<Weak<AppState>>,
    /// Its configuration and stores, and its hold on its address.
    pub departure: Arc<Standalone>,
    progress: Arc<Mutex<Progress>>,
}

impl MoveBack {
    pub fn new(departure: Arc<Standalone>) -> Self {
        Self { state: OnceLock::new(), departure, progress: Default::default() }
    }

    /// Where the move back stands now.
    pub fn progress(&self) -> Progress {
        self.progress.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn state(&self) -> Option<Arc<AppState>> {
        self.state.get().and_then(Weak::upgrade)
    }

    /// Where it came from, while it can go back there.
    fn came_from(&self) -> Option<String> {
        let state = self.state()?;
        let store = &state.community.store;
        let from = store.setting(crate::moving::MOVED_FROM_SETTING).ok().flatten()?;
        // Moved away since: only where a move back to there stopped part way.
        let moved = store.setting(crate::moving::MOVED_TO_SETTING).ok().flatten().and_then(|text| serde_json::from_str::<Value>(&text).ok());
        match moved {
            Some(moved) if moved["did"].as_str() != Some(from.as_str()) => None,
            _ => Some(from),
        }
    }

    /// Starts the move back, in the background: what it says once done, or why
    /// not, is the page's to show.
    pub fn start(&self) -> Result<(), String> {
        let state = self.state().ok_or("The server is stopping.")?;
        if self.came_from().is_none() {
            return Err("There is nowhere kept to go back to: this Storm didn't move here, or has gone back already.".into());
        }
        {
            let mut progress = self.progress.lock().unwrap_or_else(|p| p.into_inner());
            if *progress == Progress::Going {
                return Err("It is going back already.".into());
            }
            *progress = Progress::Going;
        }
        let (progress, departure) = (self.progress.clone(), self.departure.clone());
        tokio::spawn(async move {
            let stop_holding = || {
                if let Some(holding) = departure.holding.lock().unwrap_or_else(|p| p.into_inner()).take() {
                    holding.abort();
                }
            };
            let done = match crate::moving_in::move_back_running(&state, &departure.config, &departure.stores, stop_holding).await {
                Ok(said) => Progress::Done(said),
                Err(error) => {
                    tracing::error!(error = %format!("{error:#}"), "moving the Storm back failed");
                    Progress::Failed(format!("{error:#}"))
                }
            };
            *progress.lock().unwrap_or_else(|p| p.into_inner()) = done;
        });
        Ok(())
    }
}

impl Pages for MoveBack {
    fn pages(&self) -> Vec<Page> {
        if self.came_from().is_none() && self.progress() == Progress::Idle {
            return Vec::new();
        }
        vec![Page { id: MOVE_BACK, title: "Move back", summary: "Take this Storm back to the server it moved here from.", events: &["move_back"] }]
    }

    fn view(&self, _page: &str, _owner: &str, _now: i64) -> anyhow::Result<Vec<Value>> {
        let mut items = vec![json!({ "type": "text", "text": "Your Storm can go back to the server it moved here from. That server is asked first, and nothing changes unless it takes it back. Then it is read-only here, its public address and its keys as they are now go back with it, and members' apps follow it there. Posts, members and files written here since it moved stay here, and aren't carried back." })];
        match self.progress() {
            Progress::Going => items.push(json!({ "type": "information", "text": "It is going back now." })),
            Progress::Done(said) => items.push(json!({ "type": "information", "text": said })),
            progress => {
                if let Progress::Failed(why) = progress {
                    items.push(json!({ "type": "error", "text": format!("It didn't go back: {why}. Try again: it carries on where it stopped.") }));
                }
                match self.came_from() {
                    Some(from) => {
                        items.push(json!({ "type": "text", "text": format!("It moved here from {from}.") }));
                        items.push(json!({ "type": "text", "text": "If it has a public address at a DID host that witnesses its names (as id.wyvrn.app does), that host may hold the change of address back for up to a day, as it does any change of where mail goes. Until then the address still names this server, which answers read-only and says where the Storm went." }));
                        items.push(button("Move it back", "move_back", json!({})));
                    }
                    None => items.push(json!({ "type": "text", "text": "There is nowhere kept to go back to." })),
                }
            }
        }
        Ok(items)
    }

    fn act(&self, _page: &str, event: &str, _input: &Value, owner: &str, _now: i64) -> Result<Option<String>, String> {
        match event {
            "move_back" => {
                self.start()?;
                tracing::warn!(by = %owner, "the owner is moving the Storm back to the server it came from");
                Ok(Some("Asking the old server to take it back. Open this page again to see how it went.".into()))
            }
            _ => Err("That can't be done now.".into()),
        }
    }
}
