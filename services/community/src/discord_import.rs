//! `import-discord`: a Discord server's history, from DiscordChatExporter's JSON
//! backup, brought into a community: the channels asked for matched to the
//! community's own, said, then written ([`crate::discord_history`] does the work).
//! For the standalone server (`wyvrn-community import-discord`) and community-host
//! (`wyvrn-community-host import-discord <name>`) alike.
//!
//! Each channel's file is read as it goes ([`history::Source`]), so a channel of
//! any size takes the memory of one chunk of its posts.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Context as _;

use crate::discord_history::{self as history, Context as Setting, Target};
use crate::files::Files;
use crate::store::{retried, Store, RETRY_WAIT};

/// What `import-discord` was asked.
pub struct Asked {
    pub folder: PathBuf,
    /// Files chosen: a Discord channel id, or part of a file's name.
    pub channels: Vec<String>,
    /// Every file in the folder (`--all`), whatever `channels` says.
    pub all: bool,
    /// Discord channel id -> channel here (id or name).
    pub map: HashMap<String, String>,
    pub media: bool,
    /// `import-expressions`' folder, whose `imported.json` says what the server's
    /// own emoji and stickers became.
    pub expressions: Option<PathBuf>,
    pub dry_run: bool,
    /// A channel's threads come with it.
    pub threads: bool,
    /// Only the embeds of the posts already imported, written again from the export
    /// (`--refresh-embeds`): nothing new is brought in.
    pub refresh_embeds: bool,
    /// Their files kept as theirs where they aren't yet (`--refresh-files`).
    pub refresh_files: bool,
    /// Their text and whom they call on written again (`--refresh-mentions`).
    pub refresh_mentions: bool,
    /// Authors passed over (`--skip-webhooks <id>[,<id>...]`): a Discord bridge's
    /// webhooks, whose messages are what it reposted there from here
    /// (`wyvrn-discord-bridge webhooks` lists them).
    pub skip_authors: HashSet<String>,
}

impl Asked {
    /// `import-discord`'s arguments after the folder: the channels, and its flags.
    pub fn parse(folder: &str, args: &[&str]) -> anyhow::Result<Asked> {
        let mut asked = Asked {
            folder: PathBuf::from(folder),
            channels: Vec::new(),
            all: false,
            map: HashMap::new(),
            media: true,
            expressions: None,
            dry_run: false,
            threads: true,
            refresh_embeds: false,
            refresh_files: false,
            refresh_mentions: false,
            skip_authors: HashSet::new(),
        };
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            match *arg {
                "--all" => asked.all = true,
                "--dry-run" => asked.dry_run = true,
                "--text-only" => asked.media = false,
                "--no-threads" => asked.threads = false,
                "--refresh-embeds" => asked.refresh_embeds = true,
                "--refresh-files" => asked.refresh_files = true,
                "--refresh-mentions" => asked.refresh_mentions = true,
                "--skip-webhooks" => {
                    let given = args.next().context("--skip-webhooks needs <id>[,<id>...]")?;
                    for id in given.split(',').map(str::trim).filter(|id| !id.is_empty()) {
                        anyhow::ensure!(id.chars().all(|c| c.is_ascii_digit()), "--skip-webhooks: {id} isn't a Discord id");
                        asked.skip_authors.insert(id.to_string());
                    }
                }
                "--expressions" => asked.expressions = Some(args.next().context("--expressions needs a folder")?.into()),
                "--map" => {
                    let given = args.next().context("--map needs <discord-id>=<channel>")?;
                    let (from, to) = given.split_once('=').context("--map needs <discord-id>=<channel>")?;
                    asked.map.insert(from.to_string(), to.to_string());
                    if !asked.channels.iter().any(|c| c == from) {
                        asked.channels.push(from.to_string());
                    }
                }
                flag if flag.starts_with("--") => anyhow::bail!("{flag}: unrecognized"),
                channel => asked.channels.push(channel.to_string()),
            }
        }
        anyhow::ensure!(asked.all || !asked.channels.is_empty(), "name the channels to import, or --all");
        anyhow::ensure!(!(asked.all && !asked.threads), "--all brings every file, threads included: name the channels for --no-threads");
        Ok(asked)
    }
}

/// The export files `chosen` names, from `folder`: each a Discord channel's id, or
/// its name (a forum's too, which has no file of its own: its posts' files). A
/// channel brings its threads, unless `threads` is false.
pub fn chosen(folder: &Path, chosen: &[String], threads: bool) -> anyhow::Result<Vec<PathBuf>> {
    let all: Vec<(PathBuf, history::ExportChannel)> = history::files_in(folder)?.into_iter().filter_map(|path| history::header(&path).ok().map(|(_, c)| (path, c))).collect();
    let key = |name: &str| history::name_key(name);
    let mut files: Vec<PathBuf> = Vec::new();
    for want in chosen {
        let channels: Vec<&(PathBuf, history::ExportChannel)> = all
            .iter()
            .filter(|(_, c)| !c.is_thread() && if want.chars().all(|ch| ch.is_ascii_digit()) { c.id == *want } else { key(&c.name) == key(want) })
            .collect();
        anyhow::ensure!(channels.len() <= 1, "{want}: {} channels have that name; give its id (the number in [...] in its file's name)", channels.len());
        let parent_id = channels.first().map(|(_, c)| c.id.clone());
        let picked: Vec<&PathBuf> = all
            .iter()
            .filter(|(_, c)| {
                let is_it = parent_id.as_deref() == Some(c.id.as_str()) || (c.is_thread() && c.id == *want);
                let its_thread = threads
                    && c.is_thread()
                    && match &parent_id {
                        Some(parent) => c.category_id.as_deref() == Some(parent.as_str()),
                        // A forum, by name: its posts are threads of a channel with no file.
                        None => !want.chars().all(|ch| ch.is_ascii_digit()) && c.category.as_deref().is_some_and(|n| key(n) == key(want)),
                    };
                is_it || its_thread
            })
            .map(|(path, _)| path)
            .collect();
        anyhow::ensure!(!picked.is_empty(), "{want}: no file in {} is that channel, thread or forum", folder.display());
        for path in picked {
            if !files.contains(path) {
                files.push(path.clone());
            }
        }
    }
    Ok(files)
}

fn shown(target: &Target) -> String {
    let from = match &target.source.category {
        Some(category) if !category.is_empty() => format!("{} / #{}", category, target.source.name),
        _ => format!("#{}", target.source.name),
    };
    match &target.channel {
        Ok(channel) => format!("{from} ({}) -> #{} [{}], {}", target.source.id, channel.name, channel.id, target.how),
        Err(why) => format!("{from} ({}) -> not imported: {why}", target.source.id),
    }
}

/// Imports what `asked` says into `store` (the community called `name` in what is
/// said), its files kept in `files` (none: text only), or says what it would.
/// `make_room` is told the bytes of files about to come in before any do, to make
/// room for them (or refuse).
#[allow(clippy::too_many_arguments)]
pub fn run(store: &Store, files: Option<&Files>, public_url: &str, name: &str, asked: &Asked, now: i64, make_room: &mut dyn FnMut(&Files, u64) -> anyhow::Result<()>) -> anyhow::Result<()> {
    let all = history::files_in(&asked.folder)?;
    let chosen_files = match asked.all {
        true => all.clone(),
        false => chosen(&asked.folder, &asked.channels, asked.threads)?,
    };
    let targets = history::match_channels(store, &chosen_files, &all, &asked.map)?;
    let expressions = match &asked.expressions {
        Some(folder) => {
            let path = folder.join("imported.json");
            let text = std::fs::read_to_string(&path).with_context(|| format!("{}: run import-expressions first", path.display()))?;
            let imported: serde_json::Value = serde_json::from_str(&text)?;
            // Kept, for a bridge to write the server's own emoji and stickers as these.
            if !asked.dry_run {
                crate::community::Community::keep_discord_expressions(store, &imported)?;
            }
            history::expressions_from(&imported, &format!("{public_url}s/"))
        }
        None => HashMap::new(),
    };
    let channel_names = history::channel_names(&all);
    let files = files.filter(|_| asked.media);
    if asked.refresh_embeds || asked.refresh_files || asked.refresh_mentions {
        anyhow::ensure!(!asked.refresh_files || files.is_some(), "--refresh-files keeps files: not with --text-only, nor for a community that keeps none");
        return refresh(store, name, asked, &targets, files.filter(|_| asked.refresh_files), channel_names, expressions, now);
    }
    println!("Into {name}{}:", if asked.media { "" } else { " (text only)" });
    let mut planned_bytes = 0u64;
    let mut ready = Vec::new();
    for target in &targets {
        println!("  {}", shown(target));
        let Ok(channel) = &target.channel else { continue };
        let export = history::Without::new(history::Source::open(&target.file)?, asked.skip_authors.clone());
        let planned = history::plan_one(store, &asked.folder, &export, channel, asked.media)?;
        let skipped = export.skipped();
        if skipped > 0 {
            println!("    {skipped} messages by the bridge's webhooks passed over (what it reposted there from here)");
        }
        println!(
            "    {} posts to bring in, {} already here, {} system messages left out; {} files ({}){}",
            planned.posts,
            planned.already,
            planned.left_out,
            planned.files,
            history::bytes(planned.file_bytes),
            if planned.linked > 0 { format!(", {} attachments only a link", planned.linked) } else { String::new() }
        );
        if planned.interleaved > 0 {
            println!("    {} of them are from after the channel's first post here: they are read among its posts by time", planned.interleaved);
        }
        planned_bytes += planned.file_bytes;
        ready.push((channel.clone(), export));
    }
    if asked.dry_run || ready.is_empty() {
        if ready.is_empty() {
            println!("nothing to import");
        }
        return Ok(());
    }

    // Room for what comes in. Each file is kept whatever its size (the largest a
    // member may send stays as it was).
    if let Some(files) = files {
        make_room(files, planned_bytes)?;
    }
    for (channel, export) in &ready {
        let setting = Setting {
            folder: &asked.folder,
            files,
            channel_names: channel_names.clone(),
            roles: history::roles_for(store, export)?,
            expressions: expressions.clone(),
            users: history::users_in(export)?,
            now,
        };
        let written = history::write(store, export, channel, &setting, |done, total| {
            if total > 0 && (done == total || done % 5000 == 0) {
                println!("    #{}: {done}/{total}", channel.name);
            }
        })?;
        println!(
            "  #{}: {} posts brought in ({} files, {}; {} reactions), {} already here",
            channel.name,
            written.posts,
            written.files,
            history::bytes(written.file_bytes),
            written.reactions,
            written.already
        );
        if written.reactions_left_out > 0 {
            println!("    {} reactions with another server's emoji left out", written.reactions_left_out);
        }
        for failed in &written.files_failed {
            println!("    not brought over: {failed}");
        }
    }
    // The channels' imported posts are in what members are told of the community.
    // (Done again where MariaDB says a row changed since it was read: the running
    // server writes meanwhile.)
    for (discord_id, posts) in retried(RETRY_WAIT, || store.claim_again(now))? {
        println!("  {posts} posts by Discord account {discord_id} made the member's who claimed it");
    }
    retried(RETRY_WAIT, || store.ask_to_tell_members())?;
    println!("members are told the community as it now stands within a minute; they read the posts the next time they open those channels and scroll back, and nobody is notified");
    Ok(())
}

/// `--refresh-embeds`, `--refresh-files`, `--refresh-mentions`: the posts of
/// `targets` already here, written again from the export in what was asked, each
/// that changed sent as changed (as an edit is).
#[allow(clippy::too_many_arguments)]
fn refresh(
    store: &Store,
    name: &str,
    asked: &Asked,
    targets: &[Target],
    files: Option<&Files>,
    channel_names: HashMap<String, String>,
    expressions: HashMap<String, (String, String)>,
    now: i64,
) -> anyhow::Result<()> {
    let what = history::Refresh { embeds: asked.refresh_embeds, files: asked.refresh_files, mentions: asked.refresh_mentions };
    let parts: Vec<&str> = [(what.embeds, "embeds"), (what.files, "files"), (what.mentions, "text and mentions")].into_iter().filter(|(on, _)| *on).map(|(_, part)| part).collect();
    println!("The {} of what was imported into {name}{}:", parts.join(", "), if asked.dry_run { " (dry run: nothing is changed)" } else { "" });
    for target in targets {
        println!("  {}", shown(target));
        let Ok(channel) = &target.channel else { continue };
        let export = history::Source::open(&target.file)?;
        let setting = Setting {
            folder: &asked.folder,
            files,
            channel_names: channel_names.clone(),
            roles: history::roles_for(store, &export)?,
            expressions: expressions.clone(),
            users: history::users_in(&export)?,
            now,
        };
        let refreshed = history::refresh(store, &export, channel, &setting, what, asked.dry_run)?;
        println!(
            "    {} posts {} ({} of them their text or mentions; {} files, {}), {} already as the export has them, {} not here",
            refreshed.posts,
            if asked.dry_run { "to write again" } else { "written again" },
            refreshed.texts,
            refreshed.files,
            history::bytes(refreshed.file_bytes),
            refreshed.same,
            refreshed.missing
        );
        if refreshed.edited_here > 0 {
            println!("    {} edited here since: their text left as it is", refreshed.edited_here);
        }
        for failed in &refreshed.files_failed {
            println!("    not brought over: {failed}");
        }
    }
    if !asked.dry_run {
        for (discord_id, posts) in retried(RETRY_WAIT, || store.claim_again(now))? {
            println!("  {posts} posts by Discord account {discord_id} made the member's who claimed it");
        }
        retried(RETRY_WAIT, || store.ask_to_tell_members())?;
        println!("members are told the community as it now stands within a minute, and their apps take up the changed posts as they do an edit");
    }
    Ok(())
}

