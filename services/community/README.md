# wyvrn-community

A Storm (the `wyvrn-community` server): a set of channels that the people let in, and nobody else,
read and post in. To an app it is a contact that says, when asked what it
supports, that it is one.

It speaks [`https://wyvrn.app/community/1.0`](https://github.com/wyvrn-cloud/protocols/blob/community/protocols/community/1.0/readme.md),
and [`workflow/1.0`](https://didcomm.org/workflow/1.0) for answering questions.

- **By invitation.** Only a DID on its list is answered. Anyone else is told
  they aren't on it, and nothing of what is in it. An admin lets people in.
- **Channels.** An admin opens, renames and closes them (members too, if the
  Storm says so). What is posted in one is kept, so that it can be read
  back, and sent to every member whose app has joined: all of it over the live
  connection of an app that has the Storm on screen (`watch`), and through
  the member's mediator, where it is a push, only what they chose: everything, a
  mention, an answer to them or a thread they follow (the default), or nothing.
- **Questions.** A post can ask up to four questions, each with a few answers
  to choose from. A member's app answers with a small form; the first to
  finish has answered it, and the answer is posted in their name.
- **It knows nothing of who its members are for.** A program that posts on
  something's behalf (a bot) is a member like any other, let in the same way.

It does not show its channels on the web, and has no page that says who is in it.

## Running it

```sh
COMMUNITY_ADMINS="did:peer:4zQm..." docker compose up community
```

from the root of this repository. `COMMUNITY_ADMINS` is whoever runs it: the ID
their app shows for them. Without one nobody is let in, and the server says so
when it starts. Its own DID is logged at start-up, and is what members add as a
contact.

Without Docker: `cargo run` in this directory (it reads `config/default.toml`,
and keeps its data in `data/`).

| Setting | What it is |
|---|---|
| `COMMUNITY_PUBLIC_URL` | Where the server is reached. |
| `COMMUNITY_DID_METHOD` | `peer` (the default), or `web`: the server is then the `did:web` at its public URL, which has to be HTTPS. |
| `COMMUNITY_NAME` | What the Storm is called. |
| `COMMUNITY_ADMINS` | DIDs let in as admins, separated by commas. |
| `COMMUNITY_MEMBERS` | DIDs let in as members. |
| `COMMUNITY_TRUSTED_PROXIES` | `[server] trusted_proxies`: the reverse proxies in front of it (addresses or ranges, separated by commas), whose `X-Forwarded-For` every limit by address believes, with the web view on or off. Unset, the Docker networks' gateways (`172.16.0.1` to `172.31.0.1`) and this machine. A trusted proxy's own requests, with nobody forwarded, aren't counted. |

Both lists are added to what the server holds each time it starts. They never
take anyone out: that is done from an admin's app, or here.

A phone app won't send to a plain `http://` address, and a server at home has
none the phone can reach. Either put it behind HTTPS, or have it reached
through a mediator: the `[mediator]` section of `config/default.toml`.

## Who is let in

```sh
docker compose exec community wyvrn-community members
docker compose exec community wyvrn-community add "did:peer:4zQm..."          # a member
docker compose exec community wyvrn-community add "did:peer:4zQm..." admin
docker compose exec community wyvrn-community remove "did:peer:4zQm..."
docker compose exec community wyvrn-community channels
```

Whoever adds the Storm as a contact asks to enter. By default they wait on a
list that admins see in the app, where an admin lets them in or turns them away.
An admin can instead have the server let in everyone with an invite (an invite
has optional uses and expiry, and admins make them in the app), or everyone who
asks. That setting can also let members make invites. The configuration's
`admission` and `members_may_invite` are where it starts; what an admin sets in
the app wins after that.

An admin can give the Storm rules (Markdown, set in the app), and require
them: whoever asks to enter is shown them first and is let in, or put on the
waiting list, only once they agree. Members who were in already can still read
but can't post until they accept the current version, which is new whenever the
text changes.

A member can report a post or another member to the admins, with a reason and a
note. The server keeps a copy of the post as it stood, sends every admin the open
reports at once, and an admin marks each dealt with. Only admins see reports, and
they see who made each.

**Voice channels** (community-voice/1.0) are on when the configuration has a
`[voice]` section:

```toml
[voice]
transport = "moq"                       # the default for new voice channels: moq or webrtc
relay_url = "https://voice.example/"    # the moq relay members connect to
# relay_fingerprint = "ab12..."         # SHA-256 of a self-signed relay certificate, to pin
```

The relay (moq-relay) is configured to ask this server who may do what:
`[auth] url = "<public_url>/voice/auth"`. The server answers from who is in
each room now, every 15 seconds, so leaving, an admin's mute or removal takes
effect at the relay within that. The media is end-to-end encrypted: the server
and the relay only ever pass keys and frames on. Who is in each voice channel is
told only to members connected live (a WebSocket to the server's own address).
Rooms are kept in memory: a restart empties them and apps join again.

Someone whose devices change gets a new DID. Their app tells the server, signed
by the old one, and they stay who they were: nobody needs letting in again.

## What it keeps

**The files members attach** (with `[files]` or `COMMUNITY_FILES_DIR` set) are kept under that folder, or in an S3-compatible bucket: `[files.bucket]`, or `COMMUNITY_FILES_BUCKET_ENDPOINT`, `_NAME`, `_REGION`, `_PREFIX`, `_DOWNLOADS`, with the key and secret only ever in `COMMUNITY_FILES_BUCKET_KEY` and `COMMUNITY_FILES_BUCKET_SECRET`. How it works is in [wyvrn-files' README, "In a bucket"](../files/README.md#in-a-bucket). `wyvrn-community files-places`, `bucket-check` and `move-files-to-bucket` say where they are, check the bucket, and move files from before into it.


The `community-data` volume holds the server's own keys, the list of members,
every channel and everything said in them (with `COMMUNITY_DATABASE_URL` set, all
of it is in that MySQL database instead:
[where a service keeps its data](../../README.md#where-a-service-keeps-its-data)). **Posts are kept as they were sent:**
the server can read them. A channel here is not end-to-end encrypted between its
members; each member's messages are encrypted to the server, and the server's to
each member.

**In MySQL or MariaDB**: `DATABASE_URL` (or `COMMUNITY_DATABASE_URL`), `mysql://` or `mariadb://user:password@host/database`, holds the Storm, its keys, its packs and its files' records in one database. The packs' tables are `s_<table>` and the files' `f_<table>` there, as a Storm host keeps them, since their names are the Storm's too. `COMMUNITY_STICKERS_DATABASE_URL` and `COMMUNITY_FILES_DATABASE_URL` put either in a database of its own instead. Without a URL, each store is its SQLite file.

**Bringing SQLite files into a database** (a Storm moved out of a Storm host, whose export is SQLite, or one that started on SQLite): with the server stopped and the URL above set, `wyvrn-community import <folder>`, where `<folder>` holds `identity.json`, `community.sqlite`, and `stickers.sqlite` and `files/` if it has them (an export's `data/`). Its keys, every table, its packs and its files' records are copied; the files themselves too where `<folder>/files` isn't the configured files folder, and then into the bucket if there is one. A database already holding keys or rows is refused, and an import that fails leaves nothing: the keys go in last, and the tables copied before a failure are emptied again. Never start the server with its URL set before importing: it would take the keys from `identity.json` and come up as an empty Storm. The SQLite files copied are renamed `<name>.imported`, and `identity.json` is no longer read; remove them once it runs.

**Moving server to server** ([community-move/1.0](https://github.com/wyvrn-cloud/protocols/blob/master/protocols/community-move/1.0/readme.md)): the faster way, with no export carried by hand. The old server gives a **migration code**: `wyvrn-community move-code [<minutes>]` here (good for an hour by default, a day at most; the running server takes it within half a minute), or the owner's "Move to your own server" page on a Storm host. It names the Storm's DID and holds a one-time secret, of which the old server keeps only the hash; the keys aren't in it. Start the new server (configured as it is to run, any of the stores above, nothing in them) with `COMMUNITY_MOVE_CODE` (or `COMMUNITY_MOVE_CODE_FILE`) set to it: before it serves, it writes to the old one over DIDComm, proves the code, and the old one goes read-only (members are told), makes a snapshot of everything and describes it in a manifest. The new one pulls it a piece at a time (4 MiB; each table's rows into its own store, each file into the files folder), checks every piece, every table and every file against the manifest's SHA-256s, takes the Storm's keys last, says it is done, and serves. Stopped part-way (by either side), it picks up at the next piece it doesn't hold the next time it starts, or with `wyvrn-community move-in`; `move-in --abandon` gives a move up, emptying what it brought. Then point the Storm's domain at it (or let it take up its public address). A used, replaced or expired code is refused, and five wrong secrets spend one.

The old server stays read-only afterwards, its `community` saying where the Storm went (`moved_to`), and stops writing its public address; nothing there is removed by itself. `wyvrn-community remove-moved` (server stopped) removes it for good: its tables, files and keys. `move-status` says where a move stands, and `move-cancel` calls it off on the old server (open again as it was).

**Bringing in a Discord server's history**, from a [DiscordChatExporter](https://github.com/Tyrrrz/DiscordChatExporter) backup (JSON, exported with `--media`, one file per channel and thread, each file's media in `<file>_Files/` beside it):

```
wyvrn-community discord-survey <folder> [<channel>...] [--out survey.md]
wyvrn-community import-discord <folder> <channel>... [--map <discord-id>=<channel>] [--dry-run]
wyvrn-community import-discord <folder> --all --dry-run
```

`discord-survey` counts what the backup holds and what importing it would take (messages, attachments, disk space), and nothing anyone wrote. `import-discord` brings each channel named (by its Discord id, the number in `[...]` in its file's name, or its name; `--all` every file in the folder) with its threads into the channel here of the same category and name, as a Discord template import made them (`--map <discord-id>=<channel>` to say otherwise). Posts keep their Discord times and are read among the posts already here by time; authors are shown as on Discord, with a DISCORD badge, until they claim their account; nobody is notified. Each file is sealed as members' apps seal theirs and kept with the Storm's files: on disk first, then moved to the bucket by the running server, a few at a time (`files-places` says how many wait). Run again, it brings in only what isn't there yet, so a big server can be brought in a few channels at a time, letting the files go to the bucket in between where disk is short. A channel's file is read as it goes, so the biggest channel needs no more memory than the smallest (#general's 744 MB, 357,000 messages, read in 19 MB). Safe while the server runs; `--dry-run` says what it would do. The rest (`--text-only`, `--no-threads`, `--expressions`, `--refresh-*`) is as [community-host's](../community-host/README.md#bringing-in-a-discord-servers-history). `wyvrn-community keep-discord-expressions <imported.json>` tells the Storm what the Discord server's own emoji and stickers became (the file `import-expressions` wrote), for a bridge to use them; `import-discord --expressions` does so as well. Safe while the server runs.

**Linked accounts** (community/1.0's Profiles): of a member's profile, up to 12
linked-account credentials (64 KiB), kept only once the profile's public address
is shown to be theirs, and the pictures they refer to, sent beside them and
checked against the digests the credentials sign (`linked_summary.rs`). Each
credential is checked when it comes (from an issuer in `linked_account_issuers`,
signed, in date, not revoked), and the member list carries a summary of each one
that checked out, with its picture served at `/m/<member id>/linked/<digest>`;
the credentials themselves only in one member's whole entry (`member-request`).
A member's statement, their public address's signature on their member id here
(`memberStatement`), is kept once it checks out against the address as it
resolves, and given in their entries for apps to check themselves.

## On the web

The server shows the Storm on the web too ([community/1.0's "On the web"](https://wyvrn-cloud.github.io/protocols/protocols/community/1.0/)):
its page (name, picture, description, channels, who is in voice), and the posts
of the channels its admins make public, with a link to every channel and post.
The pages are plain HTML, light and dark, readable by search engines, and need no
JavaScript but for the light/dark switch and signing in.

- **On for a new Storm, off for one from before** (its members were promised
  nothing outside it): an admin turns it on (`set-web`). A channel's posts are
  public only once an admin makes the channel public, from then on or with its
  history.
- **Members sign in** with Wyvrn on their phone (website-sign-in/1.0), and then
  see every channel, as they do in the app.
- **Other websites can sign members in** through the Storm with OpenID
  Connect ([community-sign-in/1.0](https://wyvrn-cloud.github.io/protocols/profiles/community-sign-in/1.0/)).
  Discovery is at `<web address>.well-known/openid-configuration`. Admins add
  websites in the app (the `web` workflow), where they also set the look:
  colours for light and dark, corner radius, font, and CSS of their own.

`[web]` in the configuration (or the environment):

| Setting | Environment | Default | What |
|---|---|---|---|
| `enabled` | `COMMUNITY_WEB=off` | on | Whether anything is shown on the web. |
| `public_url` | `COMMUNITY_WEB_URL` | the server's `public_url` | Where the web view is: any origin and path, ending in `/`. Every absolute address in it is made from this, never from a request. |
| `trusted_proxies` | `COMMUNITY_WEB_TRUSTED_PROXIES` | | The older place for `[server] trusted_proxies` (`COMMUNITY_TRUSTED_PROXIES`), read when that isn't set, whether or not the web view is on. |
| `hsts` | | off | Send `Strict-Transport-Security`. |
| `sign_in_issuers` | | `did:web:verify.wyvrn.app` | Whose sign-in credential is trusted. |
| `requests_per_minute` | | 300 | Per address. |

**Behind a reverse proxy, at any path.** The web view's links are relative, so a
proxy may forward its path with the prefix or without:

```caddy
# At the root of the community's own address: nothing to do.
community.example {
    reverse_proxy community:8080
}

# At a path of another site (public_url = "https://example.com/forum/"):
example.com {
    handle_path /forum/* {        # takes /forum off; `handle` would keep it
        reverse_proxy community:8080
    }
}
```

```nginx
location /forum/ {
    proxy_pass http://community:8080/;          # the trailing / takes /forum off
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
}
```

Pages can't be framed, load nothing from elsewhere, and run no script but the
server's own; the pages that read a session send no CORS headers, and every form
is checked for its origin and a token.

## In the app

Add the server's DID as a contact. Someone on its list sees the Storm in
their chats with its channels under it; someone who isn't sees "Waiting to be
let in". In a channel, `/ask Which one? | This | That` posts a question with
those answers (`/ask*` lets several be chosen).

## Not built

- Editing or deleting a post, reactions, and replies.
- Limits on how fast anyone posts.
- Removing someone does not tell their app; it is told the next time it asks.
- Turning away someone waiting does not tell them either.
- Admins aren't notified when someone asks to enter; they see it when they look.
