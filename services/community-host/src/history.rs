//! A Discord server's history brought into a hosted community: the host's side of
//! [`wyvrn_community::discord_history`]: which community, its stores and files,
//! and its file limits raised to hold what comes in.

use std::path::Path;

use anyhow::Context;

use crate::tenants::Host;

pub use wyvrn_community::discord_import::Asked;

/// Imports what `asked` says into the community `name`, or says what it would
/// ([`wyvrn_community::discord_import::run`]); its file total raised first to
/// hold what comes in.
pub fn run(host: &Host, name: &str, asked: &Asked, now: i64) -> anyhow::Result<()> {
    let record = host.registry.get(name)?.with_context(|| format!("there is no community called {name}"))?;
    let stores = host.stores(&record, record.storage)?;
    let settings = host.settings(&record);
    let store = wyvrn_community::store::Store::open(&stores.community)?;
    let public_url = &settings.server.public_url;
    let files = match (&settings.files, &stores.files) {
        (Some(config), Some(location)) => Some(wyvrn_community::files::Files::open(config, location, public_url)?),
        _ => None,
    };
    // Room for what comes in: the community's total raised to hold it.
    let mut make_room = |files: &wyvrn_community::files::Files, planned_bytes: u64| -> anyhow::Result<()> {
        let limits = record.limits.clone().unwrap_or_else(|| host.config.limits.clone());
        let used = files.host.store.used_total()?;
        if limits.files_total > 0 && used + planned_bytes > limits.files_total {
            let mut raised = limits.clone();
            raised.files_total = (used + planned_bytes).div_ceil(1 << 30).saturating_add(1) << 30;
            host.change_limits(name, record.limits.as_ref(), &raised)?;
            println!("its files may now take {} in all (was {})", wyvrn_community::discord_history::bytes(raised.files_total), wyvrn_community::discord_history::bytes(limits.files_total));
        }
        Ok(())
    };
    wyvrn_community::discord_import::run(&store, files.as_ref(), public_url, name, asked, now, &mut make_room)
}

/// `picture-sizes`: the pictures of the community `name`'s posts kept before their
/// sizes were (a Discord history brought in before), opened and measured, each
/// post that gains them sent as changed (as an edit is). Safe while it runs, and to
/// run again.
pub fn picture_sizes(host: &Host, name: &str, dry_run: bool) -> anyhow::Result<()> {
    let record = host.registry.get(name)?.with_context(|| format!("there is no community called {name}"))?;
    let stores = host.stores(&record, record.storage)?;
    let settings = host.settings(&record);
    let (Some(config), Some(location)) = (&settings.files, &stores.files) else { anyhow::bail!("{name} keeps no files") };
    let store = wyvrn_community::store::Store::open(&stores.community)?;
    let files = wyvrn_community::files::Files::open(config, location, &settings.server.public_url)?;
    println!("The pictures of {name}'s posts without their sizes{}:", if dry_run { " (dry run: nothing is changed)" } else { "" });
    let mut last_told = 0;
    let filled = wyvrn_community::picture_sizes::fill(&store, &files, dry_run, |so_far| {
        if so_far.posts_read >= last_told + 5000 {
            last_told = so_far.posts_read;
            println!("    {} posts with files read, {} pictures measured", so_far.posts_read, so_far.pictures);
        }
    })?;
    println!(
        "  {} posts with files read; {} pictures in {} posts {}; {} pictures kept elsewhere or gone, {} that couldn't be read, left as they are",
        filled.posts_read,
        filled.pictures,
        filled.posts,
        if dry_run { "to measure" } else { "measured" },
        filled.not_here,
        filled.unreadable
    );
    if filled.changed_meanwhile > 0 {
        println!("  {} posts changed while this ran: run it again for them", filled.changed_meanwhile);
    }
    if !dry_run && filled.posts > 0 {
        store.ask_to_tell_members()?;
        println!("members are told the community as it now stands within a minute, and their apps take up the changed posts as they do an edit");
    }
    Ok(())
}

/// `import-discord-roles`: a Discord server's roles and member overrides, read
/// from `folder` (`members.json`, `roles.json`, `channels.json`, as Discord's API
/// gives them), kept for each account of the community `name`
/// ([`wyvrn_community::discord_roles::import`]); its report printed, as Markdown.
pub fn import_discord_roles(host: &Host, name: &str, folder: &Path, dry_run: bool, now: i64) -> anyhow::Result<()> {
    let record = host.registry.get(name)?.with_context(|| format!("there is no community called {name}"))?;
    let stores = host.stores(&record, record.storage)?;
    let (members, roles, channels) = wyvrn_community::discord_roles::read_folder(folder)?;
    let store = wyvrn_community::store::Store::open(&stores.community)?;
    let report = wyvrn_community::discord_roles::import(&store, &members, &roles, &channels, dry_run, now)?;
    println!("{}", report.markdown());
    if !dry_run {
        // Roles given to members who claimed their accounts are in what each is told.
        store.ask_to_tell_members()?;
    }
    Ok(())
}

/// `tell-members`: the community `name`'s running server asked to send every
/// joined member the community as it now stands, as when its channels change, so
/// that each app asks for whatever changed since it last did (`changes-request`).
/// Safe at any time, changed or not: done within a minute, once however often asked.
pub fn tell_members(host: &Host, name: &str) -> anyhow::Result<()> {
    let record = host.registry.get(name)?.with_context(|| format!("there is no community called {name}"))?;
    let stores = host.stores(&record, record.storage)?;
    wyvrn_community::store::Store::open(&stores.community)?.ask_to_tell_members()?;
    println!("{name}'s members are told the community as it now stands within a minute (while the host is running)");
    Ok(())
}
