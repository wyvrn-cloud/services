//! `wyvrn-community import`: a community's SQLite files (an export's `data/`)
//! brought into where the server is configured to keep it. Into SQLite files
//! elsewhere always; into MySQL or MariaDB too where WYVRN_TEST_DATABASE_URL
//! names a server (`mysql://user:password@host:port`, or `mariadb://`).

use std::path::{Path, PathBuf};

use didcomm_agent::Identity;
use wyvrn_community::{config::Config, serve::Stores, store::Role};
use wyvrn_service::db::Location;

fn unique() -> String {
    format!("{}_{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos())
}

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("wyvrn-import-{name}-{}", unique()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A community as an export leaves it: its keys, a member, a pack store, a file.
fn exported(data: &Path) -> Identity {
    std::fs::create_dir_all(data.join("files")).unwrap();
    let keys = Identity::generate().unwrap();
    keys.save(data.join("identity.json")).unwrap();
    let community = Location::Sqlite(data.join("community.sqlite"));
    let store = wyvrn_community::store::Store::open(&community).unwrap();
    wyvrn_service::profile::Kept::open(&community, "community").unwrap();
    wyvrn_service::hosted_address::Kept::open(&community, "community").unwrap();
    store.set_member("did:peer:2.ana", Role::Admin, 1).unwrap();
    store.set_member("did:peer:2.ben", Role::Member, 2).unwrap();
    store.set_setting(wyvrn_community::community::MOVING_SETTING, "1").unwrap();
    wyvrn_stickers::store::Store::open(&Location::Sqlite(data.join("stickers.sqlite"))).unwrap();
    wyvrn_files::store::Store::open(&Location::Sqlite(data.join("files/files.sqlite")), &data.join("files")).unwrap();
    std::fs::create_dir_all(data.join("files/ab")).unwrap();
    std::fs::write(data.join("files/ab/abcdef"), b"a picture").unwrap();
    keys
}

/// The configuration a moved-out community runs with, at `root`.
fn config(root: &Path) -> Config {
    let path = root.join("default.toml");
    let at = |rest: &str| root.join(rest).display().to_string();
    std::fs::write(
        &path,
        format!(
            "[server]\nbind = \"127.0.0.1:0\"\npublic_url = \"https://community.example/\"\ndid_method = \"web\"\n\n[identity]\npath = {:?}\n\n[store]\npath = {:?}\n\n[community]\nname = \"Moved\"\n\n[stickers]\npath = {:?}\n\n[files]\ndir = {:?}\n",
            at("data/identity.json"),
            at("data/community.sqlite"),
            at("data/stickers.sqlite"),
            at("data/files"),
        ),
    )
    .unwrap();
    Config::load(&path).unwrap()
}

fn members(location: &Location) -> Vec<String> {
    let mut dids: Vec<String> = wyvrn_community::store::Store::open(location).unwrap().members().unwrap().into_iter().map(|member| member.did).collect();
    dids.sort();
    dids
}

#[test]
fn an_export_comes_into_sqlite_files_elsewhere_with_its_keys_members_and_files() {
    let from = folder("from");
    let keys = exported(&from.join("data"));
    let root = folder("to");
    let config = config(&root);
    let to = Stores {
        community: Location::Sqlite(root.join("data/community.sqlite")),
        stickers: Some(Location::Sqlite(root.join("data/stickers.sqlite"))),
        files: Some(Location::Sqlite(root.join("data/files/files.sqlite"))),
    };
    std::fs::create_dir_all(root.join("data/files")).unwrap();

    let imported = wyvrn_community::import::from_folder(&config, &to, &from.join("data")).unwrap();
    assert_eq!(imported.files, 1);
    assert!(imported.copied.iter().any(|(table, rows)| table == "members" && *rows == 2), "{:?}", imported.copied);
    assert_eq!(members(&to.community), ["did:peer:2.ana", "did:peer:2.ben"]);
    let held = wyvrn_service::identity::load(&to.community, &root.join("data/identity.json"), "community").unwrap().unwrap();
    assert_eq!(held.to_json().unwrap(), keys.to_json().unwrap());
    // Served, not moving; the file beside it; what it came from set aside.
    let store = wyvrn_community::store::Store::open(&to.community).unwrap();
    assert_eq!(store.setting(wyvrn_community::community::MOVING_SETTING).unwrap().as_deref(), Some("0"));
    assert_eq!(std::fs::read(root.join("data/files/ab/abcdef")).unwrap(), b"a picture");
    assert!(!from.join("data/community.sqlite").exists());
    assert!(from.join("data/community.sqlite.imported").exists());

    // Again, into the same place: refused, as it holds the community now.
    let again = folder("again");
    exported(&again.join("data"));
    let refused = wyvrn_community::import::from_folder(&config, &to, &again.join("data")).unwrap_err();
    assert!(format!("{refused:#}").contains("another community's keys"), "{refused:#}");
    assert_eq!(members(&to.community), ["did:peer:2.ana", "did:peer:2.ben"]);
}

#[cfg(unix)]
#[test]
fn a_link_among_an_exports_files_is_refused_not_followed() {
    // Security review 2026-12, STORM-5: a link named as a file copied what it
    // pointed at (the server's keys, say) into the files anyone may fetch.
    let from = folder("link");
    exported(&from.join("data"));
    let secret = from.join("secret.txt");
    std::fs::write(&secret, b"not for anyone").unwrap();
    std::os::unix::fs::symlink(&secret, from.join("data/files/AAAAAAAAAAAAAAAAAAAAAAAAAAA")).unwrap();
    let root = folder("link-to");
    let config = config(&root);
    let to = Stores {
        community: Location::Sqlite(root.join("data/community.sqlite")),
        stickers: Some(Location::Sqlite(root.join("data/stickers.sqlite"))),
        files: Some(Location::Sqlite(root.join("data/files/files.sqlite"))),
    };
    std::fs::create_dir_all(root.join("data/files")).unwrap();
    let refused = wyvrn_community::import::from_folder(&config, &to, &from.join("data")).unwrap_err();
    assert!(format!("{refused:#}").contains("isn't a plain file"), "{refused:#}");
    assert!(!root.join("data/files/AAAAAAAAAAAAAAAAAAAAAAAAAAA").exists());
}

#[test]
fn a_folder_that_is_already_where_the_server_keeps_it_is_nothing_to_import() {
    let root = folder("same");
    exported(&root.join("data"));
    let config = config(&root);
    let to = Stores::from_env(&config).unwrap();
    if !matches!(to.community, Location::Sqlite(_)) {
        return; // DATABASE_URL set in this environment
    }
    let refused = wyvrn_community::import::from_folder(&config, &to, &root.join("data")).unwrap_err();
    assert!(format!("{refused:#}").contains("nothing to import"), "{refused:#}");
    assert!(root.join("data/community.sqlite").exists());
}

#[test]
fn a_folder_without_its_keys_is_refused_before_anything_is_written() {
    let from = folder("nokeys");
    exported(&from.join("data"));
    std::fs::remove_file(from.join("data/identity.json")).unwrap();
    let root = folder("nokeys-to");
    let config = config(&root);
    let to = Stores { community: Location::Sqlite(root.join("data/community.sqlite")), stickers: None, files: None };
    let refused = wyvrn_community::import::from_folder(&config, &to, &from.join("data")).unwrap_err();
    assert!(format!("{refused:#}").contains("identity.json"), "{refused:#}");
    assert!(!root.join("data/community.sqlite").exists());
}

/// Into MySQL (or MariaDB): one database for all three stores, as a bare
/// `DATABASE_URL` gives (the packs' and files' tables under `s_` and `f_`, as a
/// community host keeps them), or one each. A second import into either is
/// refused, and leaves it as it was.
#[test]
fn an_export_comes_into_mysql_in_one_database_or_one_each() {
    let Some(server) = std::env::var("WYVRN_TEST_DATABASE_URL").ok().filter(|url| !url.is_empty()) else { return };
    let server = server.replacen("mariadb://", "mysql://", 1);
    let made = |what: &str| {
        use mysql::prelude::Queryable;
        let database = format!("wyvrn_test_import_{what}_{}", unique());
        let mut admin = mysql::Conn::new(mysql::Opts::from_url(&server).unwrap()).unwrap();
        admin.query_drop(format!("CREATE DATABASE {database}")).unwrap();
        Location::MySql(format!("{}/{database}", server.trim_end_matches('/')))
    };
    let one = made("one");
    let in_one = Stores::beside(one.clone(), Some(one.clone()), Some(one.clone()));
    assert!(matches!(&in_one.stickers, Some(Location::Shared { prefix, .. }) if prefix == "s_"), "{:?}", in_one.stickers);
    assert!(matches!(&in_one.files, Some(Location::Shared { prefix, .. }) if prefix == "f_"), "{:?}", in_one.files);
    let each = Stores::beside(made("community"), Some(made("stickers")), Some(made("files")));
    assert!(matches!(&each.stickers, Some(Location::MySql(_))));

    for to in [in_one, each] {
        let from = folder("mysql");
        let keys = exported(&from.join("data"));
        let root = folder("mysql-to");
        let config = config(&root);
        std::fs::create_dir_all(root.join("data/files")).unwrap();
        let imported = wyvrn_community::import::from_folder(&config, &to, &from.join("data")).unwrap();
        assert!(imported.copied.iter().any(|(table, rows)| table == "members" && *rows == 2), "{:?}", imported.copied);
        assert_eq!(members(&to.community), ["did:peer:2.ana", "did:peer:2.ben"]);
        // The server's own way of finding its keys: in the database, no file needed.
        let held = wyvrn_service::identity::load_or_generate(&to.community, &root.join("data/no-such-identity.json"), "community").unwrap();
        assert_eq!(held.to_json().unwrap(), keys.to_json().unwrap());
        // Each store opens where the server will open it.
        wyvrn_community::store::Store::open(&to.community).unwrap();
        wyvrn_stickers::store::Store::open(to.stickers.as_ref().unwrap()).unwrap();
        wyvrn_files::store::Store::open(to.files.as_ref().unwrap(), &root.join("data/files")).unwrap();

        let again = folder("mysql-again");
        exported(&again.join("data"));
        assert!(wyvrn_community::import::from_folder(&config, &to, &again.join("data")).is_err());
        assert_eq!(members(&to.community), ["did:peer:2.ana", "did:peer:2.ben"]);
    }
}
