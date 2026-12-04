//! A Discord channel's export read as it goes and written a chunk at a time, on a
//! store as each database keeps it: SQLite always, and MySQL (or MariaDB) where
//! WYVRN_TEST_DATABASE_URL names a server (`mysql://user:password@host:port`).
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use wyvrn_community::discord_history::{self as history, Context, Source};
use wyvrn_community::store::Store;

/// Message `id`, `n` seconds into 2021; a reply to `to` if given, with a reaction.
fn said(id: u32, n: u32, to: Option<u32>) -> Value {
    let at = format!("2021-01-01T{:02}:{:02}:{:02}+00:00", n / 3600, n / 60 % 60, n % 60);
    let mut m = json!({
        "id": id.to_string(), "type": "Default", "timestamp": at, "isPinned": false,
        // A long post now and then, so a statement holds less than a chunk.
        "content": if id % 97 == 0 { "words ".repeat(20_000) } else { format!("post {id}") },
        "author": { "id": "111", "name": "ann", "nickname": "Ann", "isBot": false, "roles": [] },
        "attachments": [], "embeds": [], "stickers": [], "mentions": [], "inlineEmojis": [],
        "reactions": [{ "emoji": { "id": "", "name": "❤️", "isAnimated": false, "imageUrl": "" }, "count": 2, "users": [{ "id": "222", "name": "bo" }, { "id": "333", "name": "cy" }] }]
    });
    if let Some(to) = to {
        m["type"] = json!("Reply");
        m["reference"] = json!({ "messageId": to.to_string(), "channelId": "9", "guildId": "1" });
    }
    m
}

fn export_file(dir: &Path, messages: &[Value]) -> PathBuf {
    let path = dir.join("G - Talk - general [9].json");
    let text = format!(
        r#"{{"guild":{{"id":"1","name":"G"}},"channel":{{"id":"9","type":"GuildTextChat","categoryId":"8","category":"Talk","name":"general","topic":null}},"messages":{},"messageCount":{}}}"#,
        Value::from(messages.to_vec()),
        messages.len()
    );
    std::fs::write(&path, text).unwrap();
    path
}

fn exercise(store: &Store) {
    let dir = std::env::temp_dir().join(format!("dce-store-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    // Three chunks and some: replies within a chunk, to an earlier chunk, and to a post not here.
    let total = 1203;
    let messages: Vec<Value> = (1..=total)
        .map(|n| {
            let to = match n {
                3 => Some(2),
                700 => Some(1),
                1200 => Some(999_999),
                _ => None,
            };
            said(1000 + n, n, to.map(|to| if to == 999_999 { to } else { 1000 + to }))
        })
        .collect();
    let path = export_file(&dir, &messages);
    store.add_channel("g", "general", "", "did:example:owner", 1).unwrap();
    let channel = store.channel("g").unwrap().unwrap();
    let ctx = Context { folder: &dir, files: None, channel_names: HashMap::new(), roles: HashMap::new(), expressions: HashMap::new(), users: HashMap::new(), now: 2_000_000_000 };
    let written = history::write(store, &Source::open(&path).unwrap(), &channel, &ctx, |_, _| {}).unwrap();
    assert_eq!((written.posts, written.reactions), (total as usize, 2 * total as usize));
    let post = |n: u32| store.post_by_id(&format!("discord-{}", 1000 + n)).unwrap().unwrap();
    assert_eq!((post(3).reply_to.as_deref(), post(3).reply_snippet.as_deref()), (Some("discord-1002"), Some("post 1002")));
    assert_eq!(post(700).reply_to.as_deref(), Some("discord-1001"));
    assert_eq!(post(1200).reply_to, None);
    assert_eq!(post(67).content.len(), "words ".len() * 20_000);
    assert_eq!(post(1203).reactions[0].count, 2);
    assert_eq!(store.channel("g").unwrap().unwrap().latest_seq, total as i64);
    // Again: nothing new.
    let again = history::write(store, &Source::open(&path).unwrap(), &channel, &ctx, |_, _| {}).unwrap();
    assert_eq!((again.posts, again.already), (0, total as usize));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_channel_is_written_in_chunks_on_sqlite() {
    exercise(&Store::in_memory().unwrap());
}

#[test]
fn a_channel_is_written_in_chunks_on_mysql() {
    let Some(url) = std::env::var("WYVRN_TEST_DATABASE_URL").ok().filter(|url| !url.is_empty()) else { return };
    let server = url.trim_end_matches('/');
    let database = format!("wyvrn_test_discord_history_{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
    {
        let mut admin = mysql::Conn::new(mysql::Opts::from_url(server).unwrap()).unwrap();
        mysql::prelude::Queryable::query_drop(&mut admin, format!("CREATE DATABASE {database}")).unwrap();
    }
    exercise(&Store::open(&wyvrn_service::db::Location::MySql(format!("{server}/{database}"))).unwrap());
}
