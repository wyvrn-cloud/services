# wyvrn-did-host

Hosts short, stable DIDs for agents that have nowhere to put one.

An agent whose DID is a `did:peer:4` has an address hundreds of characters long
that changes whenever its keys do. This gives it a second one to hand out:

```
did:webvh:QmfGEUAcMpzo25kF2Rhn8L5FAXysfGnkzjwdKoNPi615XQ:id.example:alice
did:web:id.example:alice
```

The agent (the **holder**) writes its own `did:webvh` log and signs every entry.
This service checks each entry, stores it, and serves it, with the parallel
`did:web` that `did:webvh` derives from it and the holder's `whois`. It holds none
of the holder's keys: it cannot change a DID or read what is sent to one.

It speaks [`https://wyvrn.app/did-hosting/1.0`](https://github.com/wyvrn-cloud/protocols/blob/did-hosting/protocols/did-hosting/1.0/readme.md).
That document is the reference for what a holder sends and what is checked; this
one is about running the host.

## Running it

From the root of this repository:

```sh
docker compose up did-host
```

That runs it at <http://localhost:8081/>, where it can be written to and its
checks tried. Nothing it hosts will *resolve* from there: a `did:webvh` names a
domain, and is fetched from it over HTTPS.

Without Docker: `cargo run` in this directory (`services/did-host`; it reads
`config/default.toml` from there).

### For real

**[`deploy/did-host`](../../deploy/did-host) is the guide**: the host and Caddy
in Docker at your own domain, and linking a website to an address it hosts.

In short, it needs a domain of its own, served over HTTPS, with every path
passed to it:

```sh
DID_HOST_DOMAIN=id.example \
DID_HOST_PUBLIC_URL=https://id.example/ \
DID_HOST_DID_METHOD=web \
DID_HOST_ADMINS="did:peer:4zQm..." \
docker compose up -d did-host
```

- `DID_HOST_DOMAIN` is the host as it appears in the DIDs: `alice` is then
  `did:webvh:<SCID>:id.example:alice`, fetched from
  `https://id.example/alice/did.jsonl`.
- `DID_HOST_PUBLIC_URL` is where holders send their messages. It can be the same
  place. With `DID_HOST_DID_METHOD=web` the host itself is `did:web:id.example`.
- The `did-host-data` volume holds the host's own keys and every log it hosts:
  keep it, and back it up. A hosted DID whose log is lost cannot be put back by
  anyone but its holder. With `DID_HOST_DATABASE_URL` set, all of it is
  in that MySQL database instead
  ([where a service keeps its data](../../README.md#where-a-service-keeps-its-data)).

## What is served

| Path | What |
|---|---|
| `/<name>/did.jsonl` | The `did:webvh` log, as its holder wrote it. |
| `/<name>/did.json` | The parallel `did:web` document, derived from the log as `did:webvh` says to: with its `#files` and `#whois` services, whether or not a whois is published. |
| `/<name>/did-witness.json` | The host's witness's proofs for the log (below): written before the log, and served, like the log and `did.json`, `no-cache` with an `ETag`. |
| `/<name>/whois.vp` | The holder's whois, if it has published one. |
| `/<name>/<digest>.webp`, `.jpg` | A picture a linked account in the whois refers to, published beside it as an attachment of `publish-whois` and checked against the digest the credential signs (did-hosting/1.0, "Linked accounts' pictures"). Kept for good by whoever fetches it (`immutable`); gone with the whois. |
| `POST /` | `did-hosting/1.0` messages. Only ones their sender authenticated (authcrypt): anything else is answered 403. |
| `/did`, `/.well-known/did.json` | The host's own DID. |
| `/.well-known/did-configuration.json` | With `DID_HOST_DID_METHOD=web`: the host's own DID saying, signed, that this domain is its own. Its DID document names the domain back, so the two are a linked domain an app can check. Made by the host itself, each day; there is nothing to set up. |
| `/healthz` | `ok`. |

A name with nothing published under it answers 404 to all three, whether it is
free, reserved, or being claimed. A name with labels is a path: `official:news`
is at `/official/news/did.jsonl`.

## The host as a witness

By default (`witness = true` under `[host]`, or `DID_HOST_WITNESS`) the host
witnesses every log it hosts (did-hosting/1.0, "The host as a witness"). It has a
witness key of its own, a `did:key`, kept with its other keys (sealed where the
service seals its keys) and given in `reservation`, `published` and `status`. A
log names it as its only witness from its first entry, or from the next entry of
a log published before; the host refuses one that doesn't. Each entry it takes it
signs for in `did-witness.json` before the log is updated.

An entry that takes something away (a device's key, an update key, a recovery
key, where mail goes, the witness, or the DID itself) is held back for 24 hours,
served nowhere meanwhile, and its holder's devices are sent `pending` at the
hosted DID (again an hour before it is published). A recovery key the last
witnessed entry lists can co-sign it (`recovery_proof` on `publish`, or `cosign`)
to have it published at once; the holder can `withdraw` it. Pending entries are
kept in the store, and published once a minute as they fall due.

An entry that gives the log its **first** recovery key (the last witnessed entry
lists none) is held back the same way, since a thief holding one trusted device
would otherwise give the address a recovery key of its own and co-sign the rest at
once. There is no recovery key yet to end that wait, so a second trusted device
can: a `cosign` with an attachment `cosign` whose bytes are the entry's
`versionId`, signed (`jws`) by an update key of the last witnessed entry that
didn't write the entry. Only for such an entry (anything else it takes away still
waits, or needs a recovery key). An account with **one** trusted device (the last
witnessed entry has one update key, and it wrote the entry) isn't held at all:
whoever holds that device is the account, since a second device can only be added
with it, and an entry held before this rule is published at the next minute's pass.
While an entry is pending, a `publish` that would be held back too is refused
(`e.p.msg.pending`, with when the pending one is published): the app writes it
again once the pending one is published or dropped.

Turning witnessing on for a host with names already hosted asks their holders'
apps to add the witness to their next entry: an app that doesn't know to is
refused until it does.

## Names

First come, first served, one to a holder, except for names that are **reserved**.

New names go in a namespace by kind of holder (`open_namespaces`, or
`DID_HOST_OPEN_NAMESPACES`): `user:alice` for a person's app, `community:makers`
for a Storm server. A name outside them is refused. A `community:` name is
held only for an agent that answers the host's discover-features query with
`https://wyvrn.app/community/1.0` as `server` (`[host.kinds]` says which
namespace wants what), so it has to be a service the host can post to. Names held
before the namespaces are left where they are. `open_namespaces = []` lets a name
be anything, as before.

- `reserved_names` in the configuration: by default the host's own routes and the
  names that would pass for the host itself (`admin`, `support`, `official`, ...).
- `reserved_namespaces`: leading labels under which every name is reserved. By
  default `official`.
- Any name an admin sets aside while the host runs.

A reserved name can be claimed only by the DID an admin has assigned it to. That
is all an admin decides: the holder then reserves and publishes like anyone else,
and from there the DID is the holder's. An admin cannot change it, only free the
name, which ends its hosting.

Admins are the DIDs in `DID_HOST_ADMINS` (`host.admins`), and send `assign` and
`free` as DIDComm messages. In the app they have an admin page for it (a
workflow only admins are shown): every name and how it stands, with setting one
aside and freeing it. Whoever is at the machine can do the same:

```sh
docker compose exec did-host wyvrn-did-host names
docker compose exec did-host wyvrn-did-host assign official:news "did:peer:4zQm..."
docker compose exec did-host wyvrn-did-host assign famous none
docker compose exec did-host wyvrn-did-host free alice
```

There is no list of unfit names beyond `reserved_names`. Add to it what you
don't want claimed.

A hold (`hold_seconds`, 600) is not renewed: asked for again by whoever holds
it, it still runs out when it was to. A name whose hold ran out (or was moved to
another name) with nothing published can't be held again, by anyone, for
`hold_cooldown_seconds` (a day), so no one keeps a name from others by holding it
over and over, with one key or many.

## Names that lapse

A name in a namespace held for a kind (`community:`) stays its holder's only while
its DID still is that kind. Once a day the host asks the DID published under each
such name, as it asked when the name was claimed (discover-features, over the
DID's own endpoint), whether it is a community server. From the first day it
doesn't answer:

- **At `lapse_after_days - lapse_warn_days` (76 days)** the Storm and its
  contacts (its owners, which a Storm names with `contacts`) are sent `lapse`,
  `soon`: the name lapses in two weeks unless the Storm answers.
- **At `lapse_after_days` (90)** the name lapses: its log, `did.json` and whois
  are no longer served, which `did:web` and `did:webvh` resolvers take as the
  DID's end, and the Storm and its contacts are told (`lapsed`). The name is kept
  for its holder: nobody else may take it.
- **For `lapse_grace_days` (30) more** the Storm answering again (asked at its own
  `did:web`, which its log names, since the address no longer resolves), or
  publishing its next entry, has it served again as it was (`restored`).
- **At 120 days** it is freed, as an admin's `free` does.

A Storm that answers again before it lapses is as it was, and if it was warned,
it and its contacts are told so. A day on which no such DID answers counts for
none: the host is more likely cut off than every Storm gone. `user:` names don't
lapse. `lapse_after_days = 0` turns this off.

## A holder that has gone quiet

A holder that never changes its devices never writes again, so silence means
nothing by itself. After `ask_after_days` (365) without hearing from a holder the
host sends its DID a trust-ping; any message back counts. After
`answer_within_days` (7) more with nothing, the name is `stale`: still served,
and one an admin may free.

## Configuration

`config/default.toml`, or the file `--config` or `$DID_HOST_CONFIG` names. The
environment overrides `DID_HOST_BIND`, `DID_HOST_PUBLIC_URL`,
`DID_HOST_DID_METHOD`, `DID_HOST_DOMAIN` and `DID_HOST_ADMINS`. Under `[host]`
there are also `hold_seconds` (600: how long a name is held for whoever asked),
`hold_cooldown_seconds` (86400: how long a name held and not published under
can't be held again), `lapse_after_days` (90), `lapse_warn_days` (14) and `lapse_grace_days` (30) (above),
`max_labels` (2), `require_portable` (true), `max_log_bytes` (256 KiB) and
`max_whois_bytes` (256 KiB: a picture and banner, and the twelve linked
accounts a profile shows at most, with room to spare), `max_whois_pictures` (12) and
`max_whois_pictures_bytes` (96 KiB): the linked accounts' pictures, which go
beside the whois rather than in it. A `[mediator]` section has messages to the host arrive through a
mediator instead of at `public_url`. They are the same messages either way: a
mediator carries what a sender sealed, and the host opens it and knows the sender
by the key it used. What the host serves is fetched over HTTPS regardless.

## What it does not do yet

- **No witnesses or watchers.** A host that withheld a holder's newer entries
  would not be caught by anything here.
- **No rate limits.** Put one in front of it.

## Reading what it hosts

The other side of this -- being given `did:web:id.example:alice` and ending up
with a verified DID and a profile -- is [`crates/wyvrn-hosted-did`](../../crates/wyvrn-hosted-did).
It decides everything from bytes it is handed, and is given a `Fetch` to get
them with. That is what lets the tests here resolve `https://id.example/...`
without a network: the fetch is answered by the host under test, or by a
prepared answer where the test is of a host that lies.

## Development

```sh
cargo test -p wyvrn-did-host
```

`tests/host.rs` runs the server and has holders write real `did:webvh` logs,
publish them over DIDComm, and fetch them back; then resolves them as someone
given the short name would, including from a host that serves something else.
