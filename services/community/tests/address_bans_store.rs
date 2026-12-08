//! A ban following the public address a member was let in with (security review
//! 2026-12 (re-review), STORM-R2), on a store as each database keeps it: SQLite
//! always, and MySQL where WYVRN_TEST_DATABASE_URL names a server
//! (`mysql://user:password@host:port`).
use wyvrn_community::store::{Ban, Role, Store};

fn exercise(store: &Store) {
    // DIDs and an address as long as they come.
    let troll = format!("did:peer:4zQm{}", "t".repeat(1400));
    let moved = format!("did:peer:4zQm{}", "m".repeat(1400));
    let address = format!("did:webvh:QmScid:id.example:{}", "a".repeat(900));
    store.set_member(&troll, Role::Member, 1).unwrap();
    store.set_member_address(&troll, &address, 1).unwrap();
    assert_eq!(store.banned_address(&address, 10).unwrap(), None, "not banned yet");
    // The member's DID changes: the address follows them.
    store.rotate(&troll, &moved, 2).unwrap();
    let ban = |until| Ban { did: moved.clone(), name: None, by: "did:example:owner".into(), at: 5, until, reason: None };
    store.ban(&ban(Some(100))).unwrap();
    assert_eq!(store.banned_address(&address, 10).unwrap(), Some(moved.clone()), "banned, though no profile names it");
    assert_eq!(store.banned_address("did:webvh:QmScid:id.example:other", 10).unwrap(), None);
    assert_eq!(store.banned_address(&address, 100).unwrap(), None, "over when the ban is");
    store.ban(&ban(None)).unwrap();
    assert!(store.banned_address(&address, 1000).unwrap().is_some());
    store.unban(&moved).unwrap();
    assert_eq!(store.banned_address(&address, 1000).unwrap(), None, "lifted");
}

#[test]
fn a_ban_follows_the_address_a_member_was_let_in_with_on_sqlite() {
    exercise(&Store::in_memory().unwrap());
}

#[test]
fn a_ban_follows_the_address_a_member_was_let_in_with_on_mysql() {
    let Some(url) = std::env::var("WYVRN_TEST_DATABASE_URL").ok().filter(|url| !url.is_empty()) else { return };
    let server = url.trim_end_matches('/');
    let database = format!("wyvrn_test_address_bans_{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
    {
        let mut admin = mysql::Conn::new(mysql::Opts::from_url(server).unwrap()).unwrap();
        mysql::prelude::Queryable::query_drop(&mut admin, format!("CREATE DATABASE {database}")).unwrap();
    }
    exercise(&Store::open(&wyvrn_service::db::Location::MySql(format!("{server}/{database}"))).unwrap());
}
