//! A community's SQLite files brought into where this server is configured to
//! keep it (`wyvrn-community import <folder>`): above all an export from a
//! community host (its `data/` folder) going into a MySQL or MariaDB database
//! that `DATABASE_URL` names, so a community moved out needn't stay on SQLite.
//!
//! Its keys, every table of its store, its packs and its files' records are
//! copied; the files themselves too, where the folder isn't already where the
//! configuration keeps them. Nothing is written until the copy is known to be
//! wanted: a target that holds other keys, or any rows, is refused. The keys go
//! in last, after the tables, and a copy whose keys can't be kept is undone, so a
//! failed import never leaves a database holding the keys and nothing else,
//! which the server would start from as an empty community at the real address.

use std::path::{Path, PathBuf};

use anyhow::Context;
use wyvrn_service::db::{Copied, Location};

use crate::config::Config;
use crate::serve::Stores;

/// What one import did.
#[derive(Debug, Default)]
pub struct Imported {
    /// Each table copied, and how many rows, across the three stores.
    pub copied: Copied,
    /// Files copied into the configuration's files folder.
    pub files: usize,
    /// The SQLite files set aside once copied (renamed `<name>.imported`), so a
    /// server started on them later by mistake doesn't come up as a second,
    /// older copy of the community.
    pub set_aside: Vec<PathBuf>,
}

/// The SQLite files a community run on its own keeps, in `folder` (an export's
/// `data/`): `identity.json`, `community.sqlite`, and `stickers.sqlite` and
/// `files/` (with `files/files.sqlite`) where it has them.
struct Source {
    keys: PathBuf,
    community: PathBuf,
    stickers: Option<PathBuf>,
    files: Option<PathBuf>,
}

impl Source {
    fn in_folder(folder: &Path) -> anyhow::Result<Self> {
        let keys = folder.join("identity.json");
        let community = folder.join("community.sqlite");
        anyhow::ensure!(community.exists(), "there is no community.sqlite in {} (an export's data/ folder is wanted)", folder.display());
        anyhow::ensure!(keys.exists(), "there is no identity.json in {}: without its keys it isn't the community", folder.display());
        let stickers = Some(folder.join("stickers.sqlite")).filter(|path| path.exists());
        let files = Some(folder.join("files")).filter(|path| path.is_dir());
        Ok(Self { keys, community, stickers, files })
    }
}

/// Brings the community in `folder` into `to`, the stores this server's
/// configuration and environment name (`Stores::from_env`). Blocks.
pub fn from_folder(config: &Config, to: &Stores, folder: &Path) -> anyhow::Result<Imported> {
    let from = Source::in_folder(folder)?;
    let source = Location::Sqlite(from.community.clone());
    if let Location::Sqlite(path) = &to.community {
        anyhow::ensure!(
            !same_file(path, &from.community),
            "{} is already where this server keeps the community: there is nothing to import (set DATABASE_URL to bring it into a database)",
            from.community.display()
        );
    }

    // Everything checked before anything is written.
    let identity = wyvrn_service::identity::load(&source, &from.keys, "community")?.ok_or_else(|| anyhow::anyhow!("no keys in {}", from.keys.display()))?;
    let keys_at = &config.identity.path;
    if let Some(held) = wyvrn_service::identity::load(&to.community, keys_at, "community")? {
        anyhow::ensure!(held.to_json()? == identity.to_json()?, "{} already holds another community's keys: import only into an empty one", to.community);
    }

    // Its tables made, then filled: each copy one transaction that refuses a
    // table holding anything.
    crate::store::Store::open(&to.community).with_context(|| format!("store {}", to.community))?;
    wyvrn_service::profile::Kept::open(&to.community, "community")?;
    wyvrn_service::hosted_address::Kept::open(&to.community, "community")?;
    let mut imported = Imported::default();
    let mut undo: Vec<(&Location, &str, Vec<String>)> = Vec::new();
    let community = wyvrn_service::db::copy_store_held(&source, &to.community, "community", &["wyvrn_identity"])?;
    undo.push((&to.community, "community", community.iter().map(|(table, _)| table.clone()).collect()));
    imported.copied.extend(community);

    let rest = (|| -> anyhow::Result<()> {
        // Served here, not moving (whatever it was in the middle of where it was).
        crate::store::Store::open(&to.community)?.set_setting(crate::community::MOVING_SETTING, "0")?;
        if let (Some(path), Some(target)) = (&from.stickers, &to.stickers) {
            if !matches!(target, Location::Sqlite(at) if same_file(at, path)) {
                wyvrn_stickers::store::Store::open(target)?;
                let copied = wyvrn_service::db::copy_store_held(&Location::Sqlite(path.clone()), target, "stickers", &[])?;
                undo.push((target, "stickers", copied.iter().map(|(table, _)| table.clone()).collect()));
                imported.copied.extend(copied);
            }
        }
        if let (Some(dir), Some(files), Some(target)) = (&from.files, &config.files, &to.files) {
            let records = dir.join("files.sqlite");
            if records.exists() && !matches!(target, Location::Sqlite(at) if same_file(at, &records)) {
                wyvrn_files::store::Store::open(target, &files.dir)?;
                let copied = wyvrn_service::db::copy_store_held(&Location::Sqlite(records), target, "files", &[])?;
                undo.push((target, "files", copied.iter().map(|(table, _)| table.clone()).collect()));
                imported.copied.extend(copied);
            }
            if !same_file(dir, &files.dir) {
                imported.files = copy_files(dir, &files.dir)?;
            }
        }
        // The keys last: until they are in, the server won't start from the
        // database as this community.
        wyvrn_service::identity::keep(&to.community, keys_at, "community", &identity)
    })();
    if let Err(error) = rest {
        for (location, service, tables) in undo.iter().rev() {
            if let Err(undoing) = wyvrn_service::db::empty_tables(location, service, tables) {
                tracing::warn!(error = %format!("{undoing:#}"), "an import that failed couldn't be undone in {location}: empty its tables before trying again");
            }
        }
        return Err(error);
    }

    // The SQLite files set aside, now that the database holds them.
    for (path, target) in [(Some(&from.community), Some(&to.community)), (from.stickers.as_ref(), to.stickers.as_ref())] {
        let (Some(path), Some(target)) = (path, target) else { continue };
        if !matches!(target, Location::Sqlite(at) if same_file(at, path)) {
            imported.set_aside.push(set_aside(path)?);
        }
    }
    if let (Some(dir), Some(target)) = (&from.files, &to.files) {
        let records = dir.join("files.sqlite");
        if records.exists() && !matches!(target, Location::Sqlite(at) if same_file(at, &records)) {
            imported.set_aside.push(set_aside(&records)?);
        }
    }
    let rows: usize = imported.copied.iter().map(|(_, rows)| rows).sum();
    tracing::info!(tables = imported.copied.len(), rows, files = imported.files, "brought a community in");
    Ok(imported)
}

/// Whether `a` and `b` are the same file or folder (either may not exist yet).
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// `path` renamed `<path>.imported`, with SQLite's journal files beside it.
fn set_aside(path: &Path) -> anyhow::Result<PathBuf> {
    let aside = PathBuf::from(format!("{}.imported", path.display()));
    anyhow::ensure!(!aside.exists(), "{} is there already", aside.display());
    std::fs::rename(path, &aside).with_context(|| format!("setting {} aside", path.display()))?;
    for journal in ["-wal", "-shm"] {
        let beside = PathBuf::from(format!("{}{journal}", path.display()));
        if beside.exists() {
            std::fs::rename(&beside, format!("{}{journal}", aside.display()))?;
        }
    }
    Ok(aside)
}

/// Members' files, but not the records' own database (copied apart): how many.
fn copy_files(from: &Path, to: &Path) -> anyhow::Result<usize> {
    std::fs::create_dir_all(to)?;
    let mut count = 0;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        let file = entry.file_name().to_string_lossy().to_string();
        // (`file_type` doesn't follow a link.) Only real folders and files: a link
        // would copy whatever it points at, the server's keys say, into files
        // anyone may fetch (security review 2026-12, STORM-5).
        let kind = entry.file_type()?;
        if kind.is_dir() {
            count += copy_files(&entry.path(), &target)?;
        } else if !kind.is_file() {
            anyhow::bail!("{} isn't a plain file (a link?): not brought in", entry.path().display());
        } else if file != "files.sqlite" && !file.starts_with("files.sqlite-") {
            anyhow::ensure!(!target.exists(), "{} is there already", target.display());
            std::fs::copy(entry.path(), &target)?;
            count += 1;
        }
    }
    Ok(count)
}
