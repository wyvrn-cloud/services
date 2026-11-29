//! Who is watching is looked up by DID: a delivery asks it of every member, and
//! walking every watching connection for each (as it did until 2026-11-29) made a
//! post cost members x watchers lookups. Run with `--nocapture` to see the times.

use std::sync::Arc;
use std::time::Instant;

use didcomm_agent::Identity;
use serde_json::json;
use tokio::sync::mpsc;
use wyvrn_community::{
    community::Community,
    server::{self, AppState},
    store::Store,
};

fn state() -> Arc<AppState> {
    let config: wyvrn_community::config::Config =
        toml::from_str("[server]\nbind = \"unused\"\npublic_url = \"http://127.0.0.1:1/\"\n[identity]\npath = \"unused\"\n[store]\npath = \"unused\"\n[community]\nname = \"Watched\"\n").unwrap();
    let (agent, did_document) = server::build_agent(&config, Identity::generate().unwrap()).unwrap();
    let community = Community::new(Store::in_memory().unwrap(), config.community.clone(), Some(wyvrn_service::profile::Kept::scratch().unwrap())).unwrap();
    Arc::new(AppState::new(agent, Default::default(), community, did_document, didcomm_quickstart::default_resolver()))
}

/// Connection `id`, `did`'s, open (its messages put where `room` allows) and watching.
fn watching(state: &AppState, id: u64, did: &str, room: usize) -> mpsc::Receiver<serde_json::Value> {
    let (out, taken) = mpsc::channel(room);
    state.live.lock().unwrap().insert(id, (did.to_string(), out));
    state.watching.lock().unwrap().insert(id, did);
    taken
}

#[test]
fn a_member_is_sent_on_their_own_watching_connections_and_one_that_cant_take_it_stops_watching() {
    let state = state();
    let mut alice_phone = watching(&state, 1, "did:example:alice", 1);
    let mut alice_desk = watching(&state, 2, "did:example:alice", 8);
    let mut bob = watching(&state, 3, "did:example:bob", 8);
    // Open, not watching: sent nothing.
    let (out, mut carol) = mpsc::channel(8);
    state.live.lock().unwrap().insert(4, ("did:example:carol".into(), out));

    assert!(state.is_watching("did:example:alice") && state.is_watching("did:example:bob"));
    assert!(!state.is_watching("did:example:carol") && !state.is_watching("did:example:nobody"));
    assert!(state.to_watching("did:example:alice", &json!({ "n": 1 })));
    assert_eq!(alice_phone.try_recv().unwrap()["n"], 1);
    assert_eq!(alice_desk.try_recv().unwrap()["n"], 1);
    assert!(bob.try_recv().is_err() && carol.try_recv().is_err());
    assert!(!state.to_watching("did:example:carol", &json!({ "n": 2 })));

    // The phone's room is full: it stops watching; the desk still has it.
    assert!(state.to_watching("did:example:alice", &json!({ "n": 2 })));
    assert!(state.to_watching("did:example:alice", &json!({ "n": 3 })));
    assert_eq!(state.watching.lock().unwrap().of("did:example:alice").collect::<Vec<_>>(), vec![2]);
    // The desk closes: nobody of Alice's watches, though the phone is still open.
    drop(alice_desk);
    assert!(!state.to_watching("did:example:alice", &json!({ "n": 4 })));
    assert!(!state.is_watching("did:example:alice"));
    assert_eq!(state.watching.lock().unwrap().len(), 1);

    // A connection that has gone from `live` isn't watching, whatever is noted.
    state.live.lock().unwrap().remove(&3);
    assert!(!state.is_watching("did:example:bob"));
    state.watching.lock().unwrap().remove(3);
    assert!(state.watching.lock().unwrap().is_empty());
}

#[test]
fn asking_every_member_whether_they_watch_costs_members_not_members_times_watchers() {
    let mut times = Vec::new();
    for (members, watchers) in [(1_000usize, 100usize), (10_000, 1_000), (50_000, 5_000)] {
        let state = state();
        let mut held = Vec::new();
        for n in 0..watchers {
            held.push(watching(&state, n as u64, &format!("did:example:{n}"), 8));
        }
        let dids: Vec<String> = (0..members).map(|n| format!("did:example:{n}")).collect();
        let started = Instant::now();
        let watching_now = dids.iter().filter(|did| state.is_watching(did)).count();
        let took = started.elapsed();
        assert_eq!(watching_now, watchers);
        println!("{members:>6} members, {watchers:>5} watching: {:>8.2} ms to ask each", took.as_secs_f64() * 1000.0);
        times.push(took);
    }
    // 50 times the members and watchers of the first: about 50 times as long, not
    // 2,500 (allowing plenty for a busy machine).
    assert!(times[2] < times[0] * 500, "{times:?}");
}
