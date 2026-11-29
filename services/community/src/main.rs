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
wyvrn-community [--config <path>] import <folder>      bring the community in <folder> (an export's data/: identity.json,
                                                       community.sqlite, stickers.sqlite, files/) into where this server keeps
                                                       it (DATABASE_URL, else its files), then its files into the bucket if
                                                       it has one; refused where anything is kept already. Server stopped.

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

fn files_of(config: &Config) -> anyhow::Result<wyvrn_community::files::Files> {
    wyvrn_community::serve::open_files(config)?.ok_or_else(|| anyhow::anyhow!("this community keeps no files ([files], or COMMUNITY_FILES_DIR)"))
}
