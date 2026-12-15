use wyvrn_community::{config::Config, store::Role};
use wyvrn_service::now;

const USAGE: &str = "\
wyvrn-community [--config <path>] [serve]              run the server
wyvrn-community [--config <path>] members              everyone let in
wyvrn-community [--config <path>] add <did> [admin]    let someone in, or make them an admin
wyvrn-community [--config <path>] remove <did>         take someone out
wyvrn-community [--config <path>] channels             every channel
wyvrn-community [--config <path>] recount              clear the kept counts and count again
wyvrn-community [--config <path>] tell-members         every joined member sent the community as it stands, so each app asks what changed
wyvrn-community [--config <path>] files-places         how many attached files, and bytes, are on disk and in buckets
wyvrn-community [--config <path>] bucket-check [<origin>]
                                                       write, read back and remove a test file in the files' bucket, and say
                                                       whether a page at <origin> (http://tauri.localhost unless given) may fetch from it
wyvrn-community [--config <path>] move-files-to-bucket move every attached file not in the bucket there, hashes checked before and after
wyvrn-community [--config <path>] discord-survey <folder> [<channel>...] [--out <file>]
                                                       what a DiscordChatExporter backup (JSON, --media) holds and what
                                                       importing it would take: messages, attachments, disk space. Counts only.
wyvrn-community [--config <path>] keep-discord-expressions <imported.json>
                                                       keeps what import-expressions made of a Discord server's own
                                                       emoji and stickers here, for a bridge to write them as these
wyvrn-community [--config <path>] import-discord <folder> <channel>...|--all [--map <discord-id>=<channel>]
                     [--text-only] [--no-threads] [--expressions <folder>] [--refresh-embeds] [--refresh-files]
                     [--refresh-mentions] [--skip-webhooks <id>[,<id>...]] [--dry-run]
                                                       a Discord channel's history and its threads (by its id or name; a
                                                       forum's by name; --all: every file in the folder) into the channel
                                                       here of the same category and name (or as --map says), read among its
                                                       posts by time. Files sealed, then moved to the bucket by the running
                                                       server; nobody notified; again, only what isn't there yet. Each file
                                                       is read as it goes, so a big channel needs no more memory than a
                                                       small one. The --refresh-* flags write the posts already imported
                                                       again (see wyvrn-community-host's help). --skip-webhooks passes over
                                                       what those webhooks said (a Discord bridge's, as wyvrn-discord-bridge
                                                       webhooks lists them: what it reposted there). --dry-run says what it would do.
                                                       Safe while the server runs.
wyvrn-community [--config <path>] import <folder>      bring the community in <folder> (an export's data/: identity.json,
                                                       community.sqlite, stickers.sqlite, files/) into where this server keeps
                                                       it (DATABASE_URL, else its files), then its files into the bucket if
                                                       it has one; refused where anything is kept already. Server stopped.

Moving server to server (community-move/1.0):
wyvrn-community [--config <path>] move-code [<minutes>] a migration code for this community, good for <minutes> (60; at most
                                                       a day): start the new server with it. The running server takes it within
                                                       half a minute; the community goes read-only when the new server uses it.
wyvrn-community [--config <path>] move-status          the code out and the move going on, if any
wyvrn-community [--config <path>] move-cancel          call the move off (and forget the code): open again as it was
wyvrn-community [--config <path>] move-in [<code>]     move the community the code names here (or COMMUNITY_MOVE_CODE), or carry
                                                       on with the move stopped here; `serve` does it too, before starting
wyvrn-community [--config <path>] move-in --abandon    give up the move going on here, emptying what it brought
wyvrn-community [--config <path>] move-back [<did>]     take a community moved here back to the server it came from, once that
                                                       server agrees (its DID where none is kept). Server running
                                                       (its did:web is read from it), then restarted. The owner's
                                                       Move back page does it inside the running server.
wyvrn-community [--config <path>] remove-moved         remove for good what is left of a community that moved away: its tables,
                                                       files and keys. Server stopped.

The config path is --config, else $COMMUNITY_CONFIG, else config/default.toml.
Only someone let in is answered. A DID is the ID their app shows for them.";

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
        None => std::env::var("COMMUNITY_CONFIG").unwrap_or_else(|_| "config/default.toml".to_string()),
    };
    let config = Config::load(&config_path)?;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        [] | ["serve"] => serve(config).await,
        ["members"] => {
            for member in wyvrn_community::serve::open_store(&config)?.members()? {
                println!("{}\t{}\t{}\t{}", member.role.as_str(), if member.joined { "joined" } else { "not joined" }, member.name.unwrap_or_default(), member.did);
            }
            Ok(())
        }
        ["add", did] | ["add", did, "member"] => add(&config, did, Role::Member),
        ["add", did, "admin"] => add(&config, did, Role::Admin),
        ["remove", did] => {
            let store = wyvrn_community::serve::open_store(&config)?;
            if store.member(did)?.is_some_and(|member| member.role == Role::Admin) && store.admin_count()? <= 1 {
                anyhow::bail!("that is the only admin: make someone else one first");
            }
            println!("{}", if store.remove_member(did)? { "taken out" } else { "they weren't in" });
            Ok(())
        }
        ["channels"] => {
            for channel in wyvrn_community::serve::open_store(&config)?.channels()? {
                println!("{}\t{}\t{}\t{}", channel.id, if channel.closed { "closed" } else { "open" }, channel.latest_seq, channel.name);
            }
            Ok(())
        }
        ["tell-members"] => {
            wyvrn_community::serve::open_store(&config)?.ask_to_tell_members()?;
            println!("members are told the community as it now stands within a minute (while the server is running)");
            Ok(())
        }
        ["keep-discord-expressions", file] => {
            let text = std::fs::read_to_string(file).map_err(|e| anyhow::anyhow!("{file}: {e}"))?;
            let kept = wyvrn_community::community::Community::keep_discord_expressions(&wyvrn_community::serve::open_store(&config)?, &serde_json::from_str(&text)?)?;
            println!("kept what {kept} of the Discord server's emoji and stickers became here, for a bridge");
            Ok(())
        }
        ["recount"] => {
            let (threads, members, sections) = wyvrn_community::serve::open_store(&config)?.rebuild_counts()?;
            println!("counted {threads} threads, {members} members' forum posts and {sections} forum sections");
            Ok(())
        }
        ["files-places"] => wyvrn_files::commands::places(&files_of(&config)?.host.store),
        ["bucket-check"] => wyvrn_files::commands::bucket_check(&files_of(&config)?.host.store, "http://tauri.localhost").await,
        ["bucket-check", origin] => wyvrn_files::commands::bucket_check(&files_of(&config)?.host.store, origin).await,
        ["move-files-to-bucket"] => wyvrn_files::commands::move_to_bucket(&files_of(&config)?.host.store).await,
        ["import", folder] => import(&config, std::path::Path::new(folder)).await,
        ["discord-survey", folder, rest @ ..] => discord_survey(folder, rest),
        ["import-discord", folder, rest @ ..] => {
            let asked = wyvrn_community::discord_import::Asked::parse(folder, rest).map_err(|why| anyhow::anyhow!("{why}\n\n{USAGE}"))?;
            tokio::task::block_in_place(|| import_discord(&config, &asked))
        }
        ["move-code"] => move_code(&config, wyvrn_community::moving::CODE_FOR),
        ["move-code", minutes] => move_code(&config, minutes.parse::<i64>().map_err(|_| anyhow::anyhow!("{minutes} isn't a number of minutes"))? * 60),
        ["move-status"] => move_status(&config),
        ["move-cancel"] => {
            let stores = wyvrn_community::serve::Stores::from_env(&config)?;
            println!("{}", wyvrn_community::moving::cancel_offline(&config, &stores)?);
            Ok(())
        }
        ["move-in", "--abandon"] => {
            let stores = wyvrn_community::serve::Stores::from_env(&config)?;
            let given_up = wyvrn_community::moving_in::abandon(&config, &stores)?;
            println!("{}", if given_up { "given up: what it brought is gone (call it off on the old server too)" } else { "no move is going on here" });
            Ok(())
        }
        ["move-in"] => move_in(&config, None).await,
        ["move-in", code] => move_in(&config, Some(code)).await,
        ["move-back"] | ["move-back", _] => {
            wyvrn_service::logging::init();
            let stores = wyvrn_community::serve::Stores::from_env(&config)?;
            println!("{}", wyvrn_community::moving_in::move_back(&config, &stores, args.get(1).copied()).await?);
            Ok(())
        }
        ["remove-moved"] => {
            let stores = wyvrn_community::serve::Stores::from_env(&config)?;
            println!("{}", wyvrn_community::moving::remove_moved(&config, &stores)?);
            Ok(())
        }
        ["help" | "--help" | "-h"] => {
            println!("{USAGE}");
            Ok(())
        }
        _ => anyhow::bail!("unrecognized arguments\n\n{USAGE}"),
    }
}

fn add(config: &Config, did: &str, role: Role) -> anyhow::Result<()> {
    if !did.starts_with("did:") {
        anyhow::bail!("{did} isn't a DID");
    }
    let store = wyvrn_community::serve::open_store(config)?;
    if store.is_superseded(did)? {
        anyhow::bail!("that DID has been replaced by another");
    }
    store.set_member(did, role, now())?;
    println!("let in as {}", role.as_str());
    Ok(())
}

async fn serve(config: Config) -> anyhow::Result<()> {
    wyvrn_community::serve::serve(config, None).await
}

/// The files members attach, or why there are none.
async fn import(config: &Config, folder: &std::path::Path) -> anyhow::Result<()> {
    let stores = wyvrn_community::serve::Stores::from_env(config)?;
    let (config_now, folder_now) = (config.clone(), folder.to_path_buf());
    let imported = tokio::task::spawn_blocking(move || wyvrn_community::import::from_folder(&config_now, &stores, &folder_now)).await??;
    let rows: usize = imported.copied.iter().map(|(_, rows)| rows).sum();
    println!("brought in: {} tables, {rows} rows, {} files", imported.copied.len(), imported.files);
    for (table, rows) in &imported.copied {
        println!("\t{table}\t{rows}");
    }
    for path in &imported.set_aside {
        println!("set aside (no longer read; remove it once the server runs): {}", path.display());
    }
    if let Some(files) = wyvrn_community::serve::open_files(config)? {
        if files.host.store.bucket().is_some() {
            println!("moving the files to the bucket");
            wyvrn_files::commands::move_to_bucket(&files.host.store).await?;
        }
    }
    println!("the keys are kept with the store now: identity.json may be removed once the server runs");
    Ok(())
}

/// `discord-survey`: counts of what a backup holds, as Markdown.
fn discord_survey(folder: &str, rest: &[&str]) -> anyhow::Result<()> {
    let mut only = Vec::new();
    let mut out = None;
    let mut args = rest.iter();
    while let Some(arg) = args.next() {
        match *arg {
            "--out" => out = Some(args.next().ok_or_else(|| anyhow::anyhow!("--out needs a file"))?.to_string()),
            flag if flag.starts_with("--") => anyhow::bail!("{flag}: unrecognized\n\n{USAGE}"),
            channel => only.push(channel.to_string()),
        }
    }
    let survey = wyvrn_community::discord_history::survey(std::path::Path::new(folder), &only, |file| eprintln!("reading {file}"))?;
    match out {
        Some(out) => {
            std::fs::write(&out, survey.markdown())?;
            println!("written: {out}");
        }
        None => println!("{}", survey.markdown()),
    }
    Ok(())
}

/// `import-discord`: into this community, its files where it keeps them (on disk
/// first; the running server moves them to the bucket if there is one).
fn import_discord(config: &Config, asked: &wyvrn_community::discord_import::Asked) -> anyhow::Result<()> {
    let store = wyvrn_community::serve::open_store(config)?;
    let files = wyvrn_community::serve::open_files(config)?;
    let total = config.files.as_ref().map_or(0, |files| files.total_bytes);
    // The configured total is this server's own to raise: said, not changed.
    let mut make_room = |files: &wyvrn_community::files::Files, planned: u64| -> anyhow::Result<()> {
        let used = files.host.store.used_total()?;
        anyhow::ensure!(
            total == 0 || used + planned <= total,
            "the community's files would take {} of the {} its configuration allows ([files] total_bytes): raise it first",
            wyvrn_community::discord_history::bytes(used + planned),
            wyvrn_community::discord_history::bytes(total)
        );
        Ok(())
    };
    wyvrn_community::discord_import::run(&store, files.as_ref(), &config.server.public_url, "this community", asked, now(), &mut make_room)
}

/// A migration code, printed once: it is the community's to whoever holds it.
fn move_code(config: &Config, valid_for: i64) -> anyhow::Result<()> {
    let stores = wyvrn_community::serve::Stores::from_env(config)?;
    let did = wyvrn_community::moving::community_did(config, &stores)?;
    let store = wyvrn_community::store::Store::open(&stores.community)?;
    let code = wyvrn_community::moving::make_code(&store, &did, &config.server.public_url, valid_for, now())?;
    println!("{}", code.text());
    eprintln!("A migration code for {did}, good for {} minutes and once. Whoever holds it can move the community: give it only to whoever runs the new server, and start that with COMMUNITY_MOVE_CODE set to it.", valid_for / 60);
    Ok(())
}

fn move_status(config: &Config) -> anyhow::Result<()> {
    let stores = wyvrn_community::serve::Stores::from_env(config)?;
    let store = wyvrn_community::store::Store::open(&stores.community)?;
    for line in wyvrn_community::moving::status(&store, now())? {
        println!("{line}");
    }
    if wyvrn_community::moving_in::in_progress(&stores)? {
        println!("a move here is going on: `move-in` (or starting the server) carries on with it");
    }
    Ok(())
}

async fn move_in(config: &Config, code: Option<&str>) -> anyhow::Result<()> {
    wyvrn_service::logging::init();
    let stores = wyvrn_community::serve::Stores::from_env(config)?;
    let code = code.map(str::to_string).or_else(|| std::env::var("COMMUNITY_MOVE_CODE").ok().filter(|code| !code.trim().is_empty()));
    match wyvrn_community::moving_in::move_in(config, &stores, code.as_deref(), Default::default()).await? {
        wyvrn_community::moving_in::Outcome::Done { tables, rows, files, bytes, did, handed_off } => {
            println!("moved here: {tables} tables, {rows} rows, {files} files ({bytes} bytes), as {did}");
            if !handed_off {
                println!("the old server didn't say it handed off: check it is read-only there");
            }
            wyvrn_community::moving_in::files_to_bucket(config).await?;
            println!("start the server, point the community's domain here (or let it take up its public address), and remove COMMUNITY_MOVE_CODE");
        }
        wyvrn_community::moving_in::Outcome::Stopped { pieces } => println!("stopped after {pieces} pieces: run again to carry on"),
    }
    Ok(())
}

fn files_of(config: &Config) -> anyhow::Result<wyvrn_community::files::Files> {
    wyvrn_community::serve::open_files(config)?.ok_or_else(|| anyhow::anyhow!("this community keeps no files ([files], or COMMUNITY_FILES_DIR)"))
}
