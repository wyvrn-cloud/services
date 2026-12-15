# wyvrn-community-host

Many Storms (each a `wyvrn-community` server) in one process, the way ACA-Py keeps many agents. Each Storm is `wyvrn-community`'s own server, opened from settings the host makes for it. It has its own DID (the `did:web` at `<public_url>c/<name>/`), its own keys, stores and public address (`community:<name>` at the DID host), and nothing of one reaches another. There is no shared table with a community column.

The single `wyvrn-community` is still the build for one Storm on its own server, and is where a hosted Storm goes when its owner moves it to a server of their own (community/1.0, "Hosted communities, and moving").

## Where a Storm is kept

Chosen per Storm when it is made:

| Kind | Where |
|---|---|
| `sqlite` | `<storage.dir>/<name>/`: `identity.json` (its keys), `community.sqlite` (with its profile and address log), `stickers.sqlite`, `files.sqlite` |
| `mysql-db` | A database of its own on the MySQL server, `<database_prefix><id>`: its own tables starting `m_`, its packs' `s_`, its files' records' `f_` |
| `mysql-shared` | Tables of its own in `shared_database`, starting `c<id>_m_` (`c<id>_s_`, `c<id>_f_`) |

The files members attach are kept in `<storage.dir>/<name>/files` whatever the kind, unless there is a bucket (below). All MySQL Storms share the server's connections (`WYVRN_MYSQL_CONNECTIONS`, 64 by default).

### Files in a bucket

With `[storage.bucket]` set (an S3-compatible bucket: Linode Object Storage, MinIO, AWS S3), every Storm's attached files are kept there instead, each Storm in a folder of its own, `<prefix>/c<id>/`:

```toml
[storage.bucket]
endpoint = "https://us-east-1.linodeobjects.com"
name = "wyvrn-communities"
region = "us-east-1"
prefix = "files"
downloads = "redirect"   # or "proxy"
```

The key and secret only ever come from the environment: `COMMUNITY_HOST_BUCKET_KEY` and `COMMUNITY_HOST_BUCKET_SECRET` (the whole bucket may be set there too: `COMMUNITY_HOST_BUCKET_ENDPOINT`, `_NAME`, `_REGION`, `_PREFIX`, `_DOWNLOADS`). How it works, why downloads are redirects, and the CORS the bucket must allow, are in [wyvrn-files' README, "In a bucket"](../files/README.md#in-a-bucket): uploads land on disk as ever and are moved to the bucket once stored; files from before stay where they were, read there, until moved.

- **A Storm's owner may bring a bucket of their own**: its owner page "Where files are kept" (in the app's Storm settings) takes the endpoint, bucket, folder, key and secret. The host writes, reads back and removes a test file first, and says whether apps may fetch from it (CORS). What they give is kept sealed in the registry (`own_buckets`) with a key in `<storage.dir>/.bucket-secrets.key`, which only this service's user can read; it is never logged nor shown again. "Move files there" moves the files from before; "Stop using it" sends new files back to the host's storage (its files still read there until moved back), then "Forget my bucket". `storage.own_buckets = false` turns the page off.
- **Moving files from before**: `wyvrn-community-host move-files-to-bucket <name>` (or `--all`), each file checked against its hash before it goes and read back after, the old copy removed only then. `files-places <name>` says where a Storm's files are; `bucket-check <name>` checks its bucket. Safe while the host runs.
- **An export** (moving out) brings a Storm's files down from the bucket into it, since its own server won't have the bucket. **A backup** leaves them in the bucket (which keeps them): its records still name it.
- **A Storm brought in** (import) has its files moved to the bucket as new ones are.
- **Purged**: its folder in the host's bucket is emptied, and from its owner's own bucket exactly the files its records name are removed, nothing else there.
- **Don't change the host's bucket or prefix** once files are in it: each file's record names the bucket and folder it is in.

A host admin can move a Storm to another kind from its admin page (Move … to). It is closed, every table and its keys are copied, and it opens from the new place at the next request; requests that come meanwhile wait. What it was kept in is left for an admin to remove, and SQLite files it left before are renamed aside if it comes back to them. A MySQL database or tables that already hold something are refused. Its DID, members and posts stay as they were.

## Thousands, few open

A Storm is opened when it is spoken to. It is closed once nobody has spoken to it for `loading.idle_seconds` and nobody holds a live connection or is in a voice room. Past `loading.max_loaded`, the least recently used are closed first. Something it still has to do unasked is noted as when to open it again, and the host opens it then: trying again a member who couldn't be reached (a minute later), or telling everyone that a poll ended.

## Launching and managing Storms

Host admins (`host.admins`, or `COMMUNITY_HOST_ADMINS`) see the host's admin page in the app, under Settings, Services you run. It lists every Storm, launches new ones, sets what each may hold, and suspends, removes or restores them. The same from the command line:

```
wyvrn-community-host create <name> <owner-did> [sqlite|mysql-db|mysql-shared] [<title>]
wyvrn-community-host list
wyvrn-community-host suspend|resume|delete|restore <name>
wyvrn-community-host limits <name> <members> <channels>
wyvrn-community-host move-code|move-status|move-cancel|keep <name>
```

A Storm's owner is its first admin. A removed Storm is kept for 30 days and can be restored until then.

## Bringing in a Discord server's history

From a DiscordChatExporter backup (JSON, with `--media`), a channel at a time:

```
wyvrn-community-host discord-survey <folder> [<channel>...]
wyvrn-community-host import-discord <name> <folder> <channel>...|--all [--map <discord-id>=<channel>]
                     [--text-only] [--no-threads] [--expressions <folder>] [--refresh-embeds] [--dry-run]
```

A Storm on a server of its own has the same, as `wyvrn-community discord-survey` and `wyvrn-community import-discord <folder> ...` ([its README](../community/README.md#what-it-keeps)). Each channel's file is read as it goes, a message at a time, so a channel of any size takes little memory.

`discord-survey` counts what a backup holds. `import-discord` brings each channel's posts (and its threads) into the channel here of the same name, oldest first, read among its posts by time; nobody is notified. Run again, it brings only what isn't there yet. Discord's markup is Markdown here, as the app draws it: `<@id>`, `<@&id>` and `<#id>` become `@name` and `#channel`, the server's own emoji its packs' (`--expressions`, the folder `import-expressions` filled), and `<t:…>` is left for the app to show in the reader's zone. The same goes for the words of a post's embeds (a bot's rules, a webhook's cards): title, description, and each field's name and value.

A bridge to that Discord server (`discord-bridge`) writes the server's own emoji and sends its stickers as the Storm's, where it knows which they became. `import-expressions` keeps that with the Storm as it writes `imported.json`, as does `import-discord --expressions`. A Storm whose emoji were brought in before then is told with `wyvrn-community keep-discord-expressions <folder>/imported.json` (a Storm of its own); running either import again does the same here.

`--refresh-embeds` brings in nothing new: for the posts already imported from those channels it writes their embeds again from the backup, as an import does now, and marks each one that changed as changed (as an edit is), so members' apps take it up. What a post says, its reactions and files are left as they are. It is how posts imported before embeds were read this way are put right, without importing again, and how the pictures of their embeds gain the width and height the backup gives them (so a member's app keeps their room before they load; `picture-sizes` measures only files kept here, and an embed's picture is on Discord's servers):

```
wyvrn-community-host import-discord <name> <folder> rules --refresh-embeds --dry-run   # what it would change
wyvrn-community-host import-discord <name> <folder> rules --refresh-embeds
```

## Moving out to a server of its own

A Storm's owner (its owner in community/1.0's sense, which follows them when their DID changes and when they hand the Storm on) has a page in the Storm's own admin workflows, "Move to your own server", listed to them alone:

1. **Begin moving.** The Storm is read-only from then on (`e.p.req.moving`). Every member is told by a `community` with `moving`, sent from the Storm's public address with the `from_prior` that brings a member who knew it at its path to the address.
2. **Make the export.** It is offered once, at a link good for 15 minutes (`/export/<token>`). It is a `.tar.gz` of everything, as the single `wyvrn-community` keeps it in SQLite: its keys, its store (members, posts, roles, invites, its address's log), its packs, its files, a `config/default.toml` and a README.
3. The owner runs it at their own domain with `COMMUNITY_PUBLIC_ADDRESS` set to the same address. Holding it (with the same keys) writes the address's next log entry, which names their server, and members' apps follow.
4. The host checks every minute. Once the address no longer names this copy, it is stopped and kept for 30 days (`moved`), and a host admin can restore it. Without a DID host, a host admin marks it handed over.

Called off before then, it is open here again as it was.

### Server to server, with a migration code

The same page has **Make a migration code** ([community-move/1.0](https://github.com/wyvrn-cloud/protocols/blob/master/protocols/community-move/1.0/readme.md)), as has a host admin's `wyvrn-community-host move-code <name> [<minutes>]`. The owner starts their own `wyvrn-community` with `COMMUNITY_MOVE_CODE` set to it (see its README): it takes the Storm straight from here over DIDComm, files brought down from any bucket on the way. Nothing changes here until the code is used; from then the Storm is `moving` (read-only, members told), and once the new server has everything and its keys, `moved-out`: still served here, read-only, its `community` naming where it went, without its public address (the new server's to write), for `[host] moved_out_days` (7; `COMMUNITY_HOST_MOVED_OUT_DAYS`; 0 keeps it until removed), and then removed for good by housekeeping. A host admin keeps it longer with **Keep it** on the admin page or `keep <name>`, or removes it sooner. `move-status <name>` says where a move stands; `move-cancel <name>`, or the owner's **Call it off**, opens it again.

## Limits

`[limits]` sets what each Storm may hold, and an admin can change them for one Storm. Each limit is refused where it is met, with community/1.0's codes:
- members: `e.p.req.community-full`;
- channels: `e.p.msg.too-many`;
- files: files/1.0's `e.p.msg.quota`;
- kinds of channel: `disabled_channel_kinds = ["wiki", "stage"]` turns those off (any of `announcement`, `voice`, `stage`, `forum`, `gallery`, `calendar`, `form`, `wiki`; a text channel can't be). A new one is refused with `e.p.msg.kind-off`, and one a Storm has already is read-only: seen and moderated, but nothing new is posted, answered or joined in it. A Storm's own setting, on the admin page, takes the place of the host's; set back to the host's, it follows the host's again.

## Voice

Every Storm shares one moq-relay. Its `[auth] url` is `<public_url>voice/auth`. A participant's token starts with the Storm's name (`<name>.`), so the host passes each question to the Storm whose token it is.

## Deploying

`docker compose --profile communities up -d`, behind HTTPS with `COMMUNITY_HOST_DID_METHOD=web` (did:web resolves over HTTPS only; `peer` is for a host without it).

## Testing as deployed

`tests/handover.rs` runs a hosted community's move to its owner's server the way it is deployed: a DID host, the community host and the owner's `wyvrn-community`, each over HTTPS at its own name under `wyvrn.localhost`, each the `did:web` there. `wyvrn_service::test_tls` (feature `test-tls`) makes a development CA per test process and points `SSL_CERT_FILE` at it, so that process trusts that CA and nothing else; nothing is installed. Every name under `.localhost` is the machine itself (at `::1`). The wildcard is `*.wyvrn.localhost`, not `*.localhost`, because a wildcard needs two labels after it. A did:webvh at such a name is fetched over plain HTTP, which the same ports answer.
