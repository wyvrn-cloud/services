# What to add on the server

quickbuild.sh copies this file to the server on each run of its `services` part. It lists what the server needs before the newest images can run: the additions to the compose file, `.env`, Caddy and Anubis. Anything here already on the server can be skipped.

The images themselves arrive with each run: `wyvrn-did-host`, `wyvrn-stickers`, `wyvrn-community`, `wyvrn-announce`, `wyvrn-cards`, `wyvrn-files`, `wyvrn-relay`, `wyvrn-verify`, and new since 2026-11-02, `wyvrn-community-host` and `wyvrn-claude`.

The full compose blocks are in `docker-compose.yml` beside this file in wyvrn-services. Below, each is given as it goes in a compose file of the server's own (images carried over, `image:` and no `build:`).

## A Storm run on its own moves back from its owner's pages (new 2026-12-15, new image)

The owner of a Storm that moved to a server of its own has a **Move back** page among its admin pages there, listed while that server keeps where the Storm came from. It does what `wyvrn-community move-back` does, inside the running server: the server lets go of its public address first (so it can't write an entry of its own while the address is handed over), goes read-only at once, and tells its members where the Storm went once the old server has taken it back. No restart is needed. The CLI still works as before, and is the way for a Storm that moved before where it came from was kept.

A public address at a DID host that witnesses its names (id.wyvrn.app does) may have the change held back for up to a day, as the host holds back any change of where mail goes. That is kept, not worked around: until it is published, the address still names the server the Storm went back from, which answers read-only and says where it went. Both `move-back` and the page say so.

## The outbound relay: closed unless `RELAY_OPEN=true`, and sockets have a budget of their own (new 2026-12-14, new image)

`RELAY_OPEN` now defaults to `false` in this compose file and in the image's own config, as the code always did (security review HOST-6): only the DIDs in `RELAY_CLIENTS` may register. **Before running the new image, check the server's `.env`**: a relay the app's users are offered must have `RELAY_OPEN=true` there, or every client but those listed is refused (`e.p.req.not-allowed`), and voice channels' media through the relay with them.

The frames on a socket a client holds open through the relay no longer count against its sends a minute: counted, they ended a voice channel's media within the minute. `RELAY_PER_MINUTE` (120) is the sends alone; the new `RELAY_SOCKETS_PER_MINUTE` (60) is how many sockets one client may open a minute. Add it to the compose block's `environment` only to change it:

```yaml
      RELAY_SOCKETS_PER_MINUTE: "${RELAY_SOCKETS_PER_MINUTE:-60}"
```

## Trusted proxies: the name each service reads (checked 2026-12-03)

Each service believes `X-Forwarded-For` only from its trusted proxies, and with none set falls back to the Docker networks' gateways (`172.16.0.1` to `172.31.0.1`). Caddy in the same compose network reaches the services from its own container address (`172.18.0.x`), not a gateway, so a service whose setting isn't read counts every client as Caddy: everyone shares one address's limits. The names read are:

| Service | Reads |
|---|---|
| `wyvrn-community` | `COMMUNITY_TRUSTED_PROXIES` (else `COMMUNITY_WEB_TRUSTED_PROXIES`) |
| `wyvrn-community-host` (and the Storms it keeps) | `COMMUNITY_HOST_WEB_TRUSTED_PROXIES` |
| `wyvrn-relay` | `RELAY_TRUSTED_PROXIES` |
| `wyvrn-verify` | `VERIFY_TRUSTED_PROXIES` |
| mediator, socketdock | `TRUSTED_PROXIES` |

`COMMUNITY_HOST_TRUSTED_PROXIES`, `RELAY_HOST_TRUSTED_PROXIES` and `VERIFY_HOST_TRUSTED_PROXIES` are not read by anything. community-host warns "requests come from a private address that isn't a trusted proxy" when it is counting a proxy.

## A live connection over its limit is slowed, not closed (new 2026-12-03, new image, nothing to add)

A Storm's WebSocket past its address's 300 messages a minute no longer has the connection closed with 1013: the server reads no more of it until the minute turns, then carries on, so nothing sent on it is lost. A server moving a Storm in (community-move/1.0) now asks for the pieces on the old server's WebSocket (`wss://`, listed in its DID document) where it has one: one connection, so Caddy's `rate_limit` on `/c/*` and community-host's 600 posts a minute per address see one request, not one per piece. It falls back to HTTPS where the socket can't be used.

## A moved Storm can go back (new 2026-12-03, new images on both sides)

A Storm that moved to another server goes back to the server it came from with `wyvrn-community move-back` on the server it went to (community-move/1.0's `return`), and only that way: the old server (a host, or a Storm run on its own) opens it again only at that server's word, never from its own CLI or admin page. On the server it went to, with the server running (the old server reads its `did:web` document from it), then restarted so it goes read-only:

```
docker compose exec community wyvrn-community move-back                       # where it moved after this release
docker compose exec community wyvrn-community move-back did:web:c.wyvrn.app:c:<name>   # moved before: name where it came from
docker compose restart community
```

It asks the old server first and changes nothing unless it agrees; then goes read-only (pointing back), writes its public address's next entry if it held the address (the old server publishes it), and carries the Storm's keys back as they are now. The old server is open again within seconds, telling its members (a standalone old server whose keys changed stays read-only until restarted). **Anything written on the server it went to since the move stays there**: it is an undo, not a move in reverse. Both servers need this release. Run it again if it stops part way.

## Restarting a Storm: its voice relay too, until each pair shares a network of its own

`community-voice` and `community-host-voice` run in the network of `community` and `community-host` (`network_mode: service:...`). Recreating either Storm container (a new image) leaves its relay in the old container's network, where nothing reaches it: voice channels say "Can't reach the voice server" (seen 2026-11-07). Recreate the relay with it:

```sh
docker-compose -f compose.yml up -d --no-deps community community-host
docker-compose -f compose.yml up -d --no-deps --force-recreate community-voice community-host-voice
```

**Proposed (2026-11-27), so that neither has to be recreated with the other**: each pair shares the network of a container that does nothing else and publishes their ports, as wyvrn-services' own `docker-compose.yml` now does (`community-net`). Moving to it is one recreation of all four, once:

```yaml
  community-net:
    image: "alpine:3.20"
    command: ["sleep", "infinity"]
    init: true
    ports: # what community publishes now, its relay's included
    restart: unless-stopped
  community:
    network_mode: "service:community-net"   # in place of its ports:
    depends_on: [community-net]
  community-voice:
    network_mode: "service:community-net"
    depends_on: [community-net, community]
  # and the same for community-host / community-host-voice, with a community-host-net
```

```sh
docker-compose -f compose.yml up -d --force-recreate community-net community community-voice community-host-net community-host community-host-voice
```

After that a new Storm image is `up -d --no-deps community community-host` alone; the relays carry on. A service restart is then ridden out by the apps (community-voice/1.0's rejoin after a live connection comes back): each joins again as the participant it was, the relay holding its session meanwhile.

## 1. The Storm web view (in `wyvrn-community`, no new image)

Each Storm server now answers a browser at its own address with its web view: its page, its public channels, and signing in. The web view of a Storm that existed before this release stays off until an admin turns it on in the app (Admin, On the web).

**.env**

```sh
# Where the web view is, if not at the community's own address (another origin,
# or a path: https://wyvrn.app/community/). Empty: the community's own address.
COMMUNITY_WEB_URL=
# The proxies whose X-Forwarded-For, -Proto and -Prefix the server believes:
# the Docker networks, where Caddy's (or Anubis's) requests come from.
COMMUNITY_WEB_TRUSTED_PROXIES=172.16.0.0/12
```

**Compose**, in the `community` service's `environment`:

```yaml
      COMMUNITY_WEB_URL: "${COMMUNITY_WEB_URL:-}"
      COMMUNITY_WEB_TRUSTED_PROXIES: "${COMMUNITY_WEB_TRUSTED_PROXIES:-172.16.0.0/12}"
```

**Anubis.** The pages are for browsers and can be behind its challenge. These can't, because what asks for them isn't a browser:

| Path | Who asks |
|---|---|
| `POST /`, and WebSocket upgrades on `/` | Apps (DIDComm). Already let through if the Storm works today. |
| `/.well-known/openid-configuration`, `/.well-known/oauth-authorization-server` | Other websites' servers, signing in with the Storm |
| `/oauth/token`, `/oauth/userinfo`, `/oauth/jwks`, `/oauth/revoke`, `/oauth/register` | The same |
| `/voice/auth` | The voice relay (moq-relay) |
| `/u/*`, `/f/*`, `/s/*` | Apps: files members attach, and the Storm's sticker packs |
| `/invite/*` | Apps taking up an invite link, and link previews (Discord, Telegram, Wyvrn's own) that are sent on to the invite's page |
| `/m/*`, `/picture/*` | Apps: members' pictures and banners, and the Storm's own picture |
| `/whois.vp`, `/profile-picture/*` | Apps and link cards reading who the Storm is, and the picture its profile names |
| `/api/webhooks/*`, `/calendar/*.ics` | Other programs posting to a webhook; calendar apps reading a feed |
| `/robots.txt`, `/sitemap.xml` | Search engines, if the pages are to be found. Check that Anubis's bot policy lets the crawlers you want through. |

`/oauth/authorize` and `/sign-in/*` are opened in the person's own browser and can stay behind the challenge.

With an Anubis new enough for CEL expressions (1.18 and later), in its bot policy, above the catch-all rules. Ask whether the `Upgrade` header is there before reading it: Anubis 1.28.2 fails every request without one on `headers["Upgrade"]` alone (seen on a Storm moved to its own server, 2026-12-03). The line is in single quotes because it starts with a double quote.

```yaml
- name: wyvrn-community-machines
  action: ALLOW
  expression:
    any:
      - method == "POST" && path == "/"
      - '"Upgrade" in headers && headers["Upgrade"] == "websocket"'
      - path.startsWith("/.well-known/")
      - path.startsWith("/oauth/") && path != "/oauth/authorize"
      - path == "/voice/auth"
      - path.startsWith("/u/") || path.startsWith("/f/") || path.startsWith("/s/")
      - path.startsWith("/invite/")
      - path == "/whois.vp" || path.startsWith("/profile-picture/")
      - path.matches("^/(m/[^/]+/[^/]+/[^/]+|picture/[^/]+|api/webhooks/.+|calendar/[^/]+\\.ics)$")
```

With an older one, which matches paths only (`path_regex`), the paths can still be let through, except `/` itself: let the domain's `POST` requests reach the service without Anubis in Caddy instead (a `@didcomm method POST` matcher before the Anubis `reverse_proxy`).

## 2. The Storm host (`wyvrn-community-host`)

Many Storms in one process, each at `https://<its domain>/c/<name>/` with a did:web of its own there. Its admins launch, change and remove Storms from the app. Each Storm gets a MySQL database of its own.

**DNS**: a domain for it, say `communities.wyvrn.app`. It is part of every Storm's DID, so choose it once.

**MySQL**:

```sql
CREATE DATABASE wyvrn_community_host;
GRANT ALL ON wyvrn_community_host.* TO 'wyvrn'@'%';
-- Each community's own database, made when the community is: wyvrn_c<its id>.
GRANT ALL ON `wyvrn_c%`.* TO 'wyvrn'@'%';
```

**.env**

```sh
COMMUNITY_HOST_DOMAIN=communities.wyvrn.app
# Who may make, change and remove communities (DIDs, or public addresses), by commas.
COMMUNITY_HOST_ADMINS=
COMMUNITY_HOST_DATABASE_URL=mysql://wyvrn:password@host.docker.internal:3306/wyvrn_community_host
# The MySQL server itself, with no database: each community's is made on it.
COMMUNITY_HOST_MYSQL_URL=mysql://wyvrn:password@host.docker.internal:3306
# Voice channels for every community, through one moq-relay (optional).
COMMUNITY_HOST_VOICE_RELAY_URL=
COMMUNITY_HOST_VOICE_RELAY_FINGERPRINT=
```

**Compose**:

```yaml
  community-host:
    image: wyvrn-community-host
    restart: unless-stopped
    extra_hosts:
      - "host.docker.internal:host-gateway"
    ports:
      - "127.0.0.1:8189:8095"
    environment:
      COMMUNITY_HOST_PUBLIC_URL: "https://${COMMUNITY_HOST_DOMAIN}/"
      COMMUNITY_HOST_DID_METHOD: "web"
      COMMUNITY_HOST_ADMINS: "${COMMUNITY_HOST_ADMINS:-}"
      # The DID host each community holds its public address at (community:<name>).
      COMMUNITY_HOST_DID_HOST: "id.wyvrn.app"
      COMMUNITY_HOST_DATABASE_URL: "${COMMUNITY_HOST_DATABASE_URL}"
      COMMUNITY_HOST_STORAGE: "mysql-db"
      COMMUNITY_HOST_MYSQL_URL: "${COMMUNITY_HOST_MYSQL_URL}"
      COMMUNITY_HOST_VOICE_RELAY_URL: "${COMMUNITY_HOST_VOICE_RELAY_URL:-}"
      COMMUNITY_HOST_VOICE_RELAY_FINGERPRINT: "${COMMUNITY_HOST_VOICE_RELAY_FINGERPRINT:-}"
    # Each open community holds a few files open, and each member's live connection one.
    ulimits:
      nofile:
        soft: 65536
        hard: 65536
    volumes:
      # Members' attachments, for every community.
      - community-host-data:/app/data
```

and `community-host-data:` under the file's top-level `volumes:`.

**Caddy**:

```
communities.wyvrn.app {
	encode gzip
	reverse_proxy 127.0.0.1:8189
}
```

(or through Anubis, as the other sites are).

**Anubis**: as for a Storm (section 1), with every path also under `/c/<name>/`: `POST /c/<name>/` and WebSocket upgrades, `/c/<name>/.well-known/*`, `/c/<name>/oauth/*` but `authorize`, `/c/<name>/u/*`, `/f/*` and `/s/*`, `/c/<name>/invite/*`, `/c/<name>/whois.vp`, and its pictures, webhooks and calendar feeds. Also `POST /` (the host's own DIDComm, for its admins), `/voice/auth`, and `/export/*` (a Storm moving out to a server of its own fetches its export). In CEL:

```yaml
- name: wyvrn-community-host-machines
  action: ALLOW
  expression:
    any:
      - method == "POST" && (path == "/" || path.matches("^/c/[^/]+/?$"))
      - '"Upgrade" in headers && headers["Upgrade"] == "websocket"'
      - path.matches("^(/c/[^/]+)?/\\.well-known/")
      - path.matches("^(/c/[^/]+)?/oauth/") && !path.endsWith("/oauth/authorize")
      - path == "/voice/auth" || path.startsWith("/export/")
      - path.matches("^/c/[^/]+/(u|f|s|invite|profile-picture)/") || path.matches("^/c/[^/]+/whois\\.vp$")
      - path.matches("^/c/[^/]+/(m/[^/]+/[^/]+/[^/]+|picture/[^/]+|api/webhooks/.+|calendar/[^/]+\\.ics)$")
```

**Check**: `curl https://communities.wyvrn.app/healthz` says `ok`.

## 3. Claude rooms (`wyvrn-claude`)

A Storm server whose rooms Claude answers in, on the operator's Anthropic API key. Everything posted in a room is sent to Anthropic, and the app tells every member so. Who may use it is who the Storm lets in, as in any Storm.

**DNS**: a domain, say `claude.wyvrn.app`.

**MySQL**:

```sql
CREATE DATABASE wyvrn_claude;
GRANT ALL ON wyvrn_claude.* TO 'wyvrn'@'%';
```

**.env**

```sh
CLAUDE_DOMAIN=claude.wyvrn.app
CLAUDE_NAME=Claude rooms
# Nobody is let in until someone is named here (DIDs, or public addresses).
CLAUDE_ADMINS=
CLAUDE_MEMBERS=
CLAUDE_DATABASE_URL=mysql://wyvrn:password@host.docker.internal:3306/wyvrn_claude
# The key that pays for every room. Without one, rooms say Claude couldn't answer.
ANTHROPIC_API_KEY=
# Optional: the model, answers a member may ask for a day (50), and tokens the
# whole service may use in 30 days (0: no limit).
CLAUDE_MODEL=
CLAUDE_DAILY_REQUESTS=
CLAUDE_PERIOD_TOKENS=
```

**Compose**:

```yaml
  claude:
    image: wyvrn-claude
    restart: unless-stopped
    extra_hosts:
      - "host.docker.internal:host-gateway"
    ports:
      - "127.0.0.1:8190:8080"
    environment:
      COMMUNITY_PUBLIC_URL: "https://${CLAUDE_DOMAIN}/"
      COMMUNITY_DID_METHOD: "web"
      COMMUNITY_NAME: "${CLAUDE_NAME:-Claude rooms}"
      COMMUNITY_ADMINS: "${CLAUDE_ADMINS:-}"
      COMMUNITY_MEMBERS: "${CLAUDE_MEMBERS:-}"
      COMMUNITY_DATABASE_URL: "${CLAUDE_DATABASE_URL}"
      ANTHROPIC_API_KEY: "${ANTHROPIC_API_KEY:-}"
      CLAUDE_MODEL: "${CLAUDE_MODEL:-}"
      CLAUDE_DAILY_REQUESTS: "${CLAUDE_DAILY_REQUESTS:-}"
      CLAUDE_PERIOD_TOKENS: "${CLAUDE_PERIOD_TOKENS:-}"
```

**Caddy**: as for the Storm host, to `127.0.0.1:8190`.

**Anubis**: as for a Storm (section 1). It is one.

**Check**: `curl https://claude.wyvrn.app/healthz` says `ok`, and `docker compose logs claude` doesn't say "No ANTHROPIC_API_KEY".

## 4. Several owners of a Storm (new 2026-11-06)

A Storm can have more than one owner, all equal: each holds every permission, is an admin, and can't be taken out, banned or timed out by anyone. Owners are named only where the server is run, never from the app.

**A Storm on its own** (`wyvrn-community`): in `.env`, and in the service's `environment` as `COMMUNITY_OWNERS: "${COMMUNITY_OWNERS:-}"`:

```sh
# DIDs, separated by commas or spaces. Empty: one owner, as before.
COMMUNITY_OWNERS=
```

**A Storm on the host**: the owner it was made for, and in the host's configuration file (`community-host.toml` on the server) those beside them, by the Storm's name:

```toml
[owners]
saikous = ["did:web:id.wyvrn.app:...", "did:peer:2..."]
```

Taken up when the Storm is next opened (restart the host to have it at once). A Storm with owners named here can't be handed on from the app.

Name an owner by their public address (`did:web:id.wyvrn.app:...`) where they have one: they are an owner under the DID they write from once they next write to the Storm, and stay one when their app moves to a new DID. One named by a `did:peer` stays one when they move too (from the version of 2026-11-07; before it, a move lost them it).

## 5. Bringing a Storm run on its own onto the host (the Niko Storm)

`wyvrn-community-host import` copies a Storm run by `wyvrn-community` onto the host: its keys, everything it keeps, its sticker packs and its members' files. It keeps its public address (`community:<name>` at the DID host): once the host opens it, the address's document names the host, with the same keys, so members who hold the Storm by its address (`did:web:id.wyvrn.app:community:saikous`) reach it there without doing anything. A member who holds it by its own `did:web` (`did:web:saikous.community.<domain>`) doesn't: nothing answers there once the old server is stopped, and they add it again by its address. Nothing of the old server is changed, so going back is starting it again (and removing the Storm from the host: `wyvrn-community-host delete <name>`).

For the Niko Storm (`community-niko`, address `community:saikous`, kept in the MySQL database `COMMUNITY_DB2` names, with its packs and files in `./community2`):

1. Deploy the new `wyvrn-community-host` image first.
2. Stop the old server, and keep it stopped: `docker compose stop community-niko`.
3. Bring it in. The name has to be `saikous`, the name its address is held under. `<owner-did>` is the owner it is made for; add the others in step 4.

   ```sh
   cd /root/wyvrn
   # Just the one value: .env is written for Compose, not the shell, and a line in it can break `.`
   COMMUNITY_DB2=$(sed -n 's/^COMMUNITY_DB2=//p' .env | tail -1 | sed "s/^[\"']//; s/[\"']\$//")
   docker compose run --rm -v ./community2:/import community-host \
     import saikous <owner-did> --community "$COMMUNITY_DB2" \
     --stickers /import/stickers --files /import/files --title "<its name>"
   ```

   It says how many tables and rows it copied. A name already taken, or a copy that fails, leaves nothing on the host. (If `COMMUNITY_STICKERS_DIR2` or `COMMUNITY_FILES_DIR2` in `.env` name other places than `/community/stickers` and `/community/files`, use those, under `/import`.)
4. Its other owners, in `community-host.toml`'s `[owners]` (section 4), then `docker compose restart community-host`.
5. Check: `docker compose logs community-host | grep saikous` shows it opened, and the app opens the Storm as before.
6. Once it works, remove the `community-niko` service from the compose file, and Caddy's `saikous.community` route.

Before step 2, check in the app which DID the Storm is held by (its profile, or Settings, Developer): the address (`did:web:id.wyvrn.app:community:saikous`) moves with it; its own `did:web` doesn't, and every member holding that one adds it again by the address afterwards.

## 6. Events sent out from a Storm (new 2026-11-17, no new image)

A Storm's admin can now name a receiver in Admin, Channels, Webhooks, "Sending events out": the Storm server then POSTs new posts, changed posts and members coming and going to it, signed. Nothing to add on the server: the two tables (`event_hooks`, `event_queue`) make themselves.

The server sends only to `https://` addresses out on the internet, so a receiver must be reachable from the container over the internet. A receiver on the server's own network (another container) is refused unless the Storm's config allows it, which is for testing only:

```toml
[community]
outgoing_private = true
```

## 7. Launching a Storm from the app (new 2026-11-17, in `wyvrn-community-host`, no new image)

Nothing to add: it starts closed. To open it, a host admin chooses on the host's admin page (Storms) who may launch one: whoever has a code made there, or anyone. Its other settings, in the host's config if wanted:

```toml
[creating]
mode = "closed"        # the default until the admin page says otherwise: closed, codes or anyone
per_owner = 3          # communities one person may have made here
every_seconds = 600    # how long between two from the same person
per_address_per_day = 3  # with `anyone`: launches from one client address a day (0: no limit)
per_hour = 10          # with `anyone`: launches on the whole host an hour (0: no limit)
```

`codes` is the better choice for a public host: with `anyone`, a person is only a DID and can make a new one for each Storm, so only the address and hourly caps hold them.

The app offers it under "Add a Storm or channel" when the host (`did:web:communities.wyvrn.app`) lists it.

## 8. Backups of each hosted Storm (new 2026-11-17, in `wyvrn-community-host`)

Off until a key is set: a backup holds each Storm's keys. To turn them on, make a key and keep a copy of it somewhere else (without it no backup opens):

```sh
openssl rand -hex 32 > community-host-backup.key
chmod 600 community-host-backup.key
```

and give it to `community-host`, by environment (`COMMUNITY_HOST_BACKUP_KEY=<the 64 hex digits>` in `.env`) or by file, with the rest optional:

```toml
[backups]
key = "/community-host/backup.key"   # or COMMUNITY_HOST_BACKUP_KEY
dir = ""                             # empty: <storage.dir>/.backups (a volume: keep it off the same disk if you can)
every_hours = 24
keep = 7
```

Each Storm is then backed up once a day, sealed (AES-256-GCM), the last 7 kept; Admin, Storms shows when and has "Back up now". To open one: `docker compose run --rm community-host open-backup <file> /tmp/out.tar.gz`, which is what an export is (it runs as its own `wyvrn-community`, or can be brought back in with `import`).

Also new on that page: a Storm's roles, posts a minute from everyone, its store's size, and its own packs: 1 sticker pack of 25 and 1 emoji pack of 75 unless set, under What it may hold.

## Storms' keys sealed at rest, and Storms at their own domains (2026-11-22)

**Keys at rest.** Give the Storm host a key and every Storm's keys are sealed with it (AES-256-GCM), in their folders and databases alike; keys found unsealed are sealed as each Storm is next opened. Keep the key out of the store and its backups: in `.env` or a secrets file.

```sh
openssl rand -base64 32   # once; keep it safe: without it no community opens
```

```yaml
  community-host:
    environment:
      COMMUNITY_HOST_SEAL_KEY: ${COMMUNITY_HOST_SEAL_KEY}   # or COMMUNITY_HOST_SEAL_KEY_FILE: /run/secrets/seal
```

It is optional: without a key, keys are kept as before (readable by whoever can read the store).

**Rotating it.** Make a new key, set it as `COMMUNITY_HOST_SEAL_KEY` and put the old one in `COMMUNITY_HOST_SEAL_KEY_PREVIOUS` (or `COMMUNITY_HOST_SEAL_KEY_PREVIOUS_FILE`; several, separated by commas). Keys sealed with the old one still open and are sealed with the new one as each Storm is next opened; `wyvrn-community-host reseal` does all of them (and the host's own) at once, and says if any couldn't be read. Then drop the previous key. To turn sealing off, give only `COMMUNITY_HOST_SEAL_KEY_PREVIOUS` and run `reseal`: everything is kept unsealed again. Keep the old key as long as you keep backups taken under it.

A backup then holds sealed keys: opening one to run elsewhere needs this key too. An owner's move-out export carries its keys readable, for their own server.

**Own domains.** Owners may put their Storm's web pages at a domain of their own (Admin, "Your own domain": a CNAME to the host and a TXT record `_wyvrn.<domain>` the page gives, checked over DNS-over-HTTPS). Off unless turned on:

```toml
[domains]
enabled = true
cname = "c.wyvrn.app"      # what owners point their CNAME at
```

and Caddy gets certificates for proved domains only, asking the host:

```caddyfile
{
	on_demand_tls {
		ask http://community-host:8095/domains/ask
	}
}

https:// {
	tls {
		on_demand
	}
	reverse_proxy community-host:8095
}
```

(That is for a Caddy in Docker on this stack's network; `community-host` listens on 8095 inside its container. A Caddy on the machine itself goes to `127.0.0.1:8189`, `COMMUNITY_HOST_PORT`: see `Caddyfile.example`.)

The Storm's DID stays as it is (members' apps know it by it); its web view and the links it gives use the domain.

## Hardening after the security review (2026-11-22)

**Storm host limits (WYV-22).** A Storm whose limits aren't set now gets `posts_per_minute = 600` and `store_bytes = 10 GiB` (they were unlimited). Set them per Storm (`wyvrn-community-host limits`) or in `[limits]` if yours need more. Opening one Storm no longer holds up opening others. Rate-limit `/c/*` at Caddy too, so a client walking through many names can't keep the host busy opening and closing them; with the `caddy-ratelimit` module:

```caddy
rate_limit {
    zone communities {
        match { path /c/* }
        key {remote_host}
        events 300
        window 1m
    }
}
```

**Deploying (WYV-52, WYV-53).** The files service answers `/f/` with a sandboxing Content-Security-Policy, and keeps 100 GiB in all unless `FILES_TOTAL_BYTES` says otherwise (a host that set its own keeps it). Caddyfile.example has a `(wyvrn-headers)` snippet (HSTS, nosniff, no framing, no referrer) imported by each site: add it to yours. The Storm's web view now believes `X-Forwarded-*` only from the Docker networks' gateways (`172.16.0.1` to `172.31.0.1`), not the whole `172.16.0.0/12`, so another container can't pass as Caddy; if your network's gateway is elsewhere (`docker network inspect`), set `COMMUNITY_WEB_TRUSTED_PROXIES`. The mediator's and socketdock's images now run as a user of their own (they keep nothing on disk), and every image builds `--locked`. Two things left to you: pin the base images you build from by digest (`FROM debian:bookworm-slim@sha256:...`), and run deploys as a user other than root, in the `docker` group, with its own SSH key.

**The host as a whole (WYV-22).** Besides each Storm's `store_bytes`, the host now stops new posts in every Storm when the disk its `storage.dir` is on has less than `storage.min_free_bytes` free (1 GiB unless set; 0 not to look), or all the Storms' stores together reach `storage.budget_bytes` (0, the default, for no budget). Posting starts again by itself once there is room.

**Storms gone for good (WYV-46, WYV-48).** A Storm deleted or moved is now purged once its time to be kept runs out (`sealed_until`): its tables (in MySQL, its own; a database of its own is left empty for you to drop), its folder, and its name in the registry, which is then free again. Back up first if you want to keep them longer. A new Storm or an import is refused over a folder left at its name (keys and all); a failed import now leaves nothing behind.

**Backups, version 2 (WYV-47).** A Storm's backup is now packed and sealed in one go (no unsealed archive on disk), its snapshot staged where only the service's user can read it, and each piece bound to the file's header and the Storm's name. `open-backup` opens both versions and says whose a new one is.

**Keys sealed for every service (WYV-32).** `WYVRN_SEAL_KEY` (and `_FILE`, `_PREVIOUS`) seals each service's own keys, the mediator's and verify's included; see the README's "Keys at rest". Give each service a database user of its own.

**Mediator (WYV-05, WYV-13/14).** socketdock's webhooks are now on a listener of their own: set `WEBHOOK_BIND=0.0.0.0:8081` (not published) and `SOCKETDOCK_URL=http://socketdock:8765` on the mediator, and point socketdock's `--connect-uri`/`--message-uri`/`--disconnect-uri` at `http://mediator:8081/webhooks/...`. Until you do, live delivery stops. New, all optional: `QUEUE_MAX_MESSAGES` (10000), `QUEUE_MAX_MB` (256), `FORWARD_MAX_MB` (10), `FORWARDS_PER_MINUTE` (600), `QUEUE_TTL_DAYS` (30), `REQUESTS_PER_MINUTE_PER_IP` (1200; behind Caddy set `TRUST_FORWARDED_FOR=true`).

**Community-host sees each client (WYV-74).** The host believes `X-Forwarded-For` only from its trusted proxies, now settable as `COMMUNITY_HOST_WEB_TRUSTED_PROXIES` (comma-separated addresses or ranges) and, when unset, the Docker networks' gateways (`172.16.0.1` to `172.31.0.1`), as the standalone Storm has it. Its Storms take the same list, so their web view's per-minute limit and live-page caps count each visitor rather than Caddy. Add `COMMUNITY_HOST_WEB_TRUSTED_PROXIES: "${COMMUNITY_HOST_WEB_TRUSTED_PROXIES:-}"` to the host's environment if your Caddy reaches it from somewhere other than a gateway (`docker network inspect`).

**Mediator and socketdock: one rule for who a client is (WYV-86).** Both now believe `X-Forwarded-For` only from `TRUSTED_PROXIES` (comma-separated addresses or ranges; the Docker gateways `172.16.0.1`-`172.31.0.1` when unset), and take the rightmost address that isn't a proxy, an IPv6 client by its /64. `TRUST_FORWARDED_FOR` is no longer read (a warning says so if it is still set): remove it. Socketdock now counts every client against `SOCKETS_PER_ADDRESS` but this machine's own, rather than only public addresses.

**Mediator: refusals are told, v1 held to the same limits, rotations remembered (spec conformance, WYV-72, WYV-27, WYV-05; 2026-11-23).**
- A forward the mediator won't take is no longer answered 200 and dropped: 413 when it is larger than `FORWARD_MAX_MB`, 429 with `Retry-After` when its recipient has had `FORWARDS_PER_MINUTE` this minute, 503 with `Retry-After: 300` when the mailbox (or its owner's mailboxes together) is full. If anything in front of the mediator rewrites 4xx/5xx answers or retries them, let these through as they are. The HTTP body limit now follows from `FORWARD_MAX_MB` (about 17.8 MiB for the default 10, was a fixed 20 MiB); a larger body gets 413.
- v1 (`routing/1.0`) forwards are now held to those same limits and answers, and a v1 pickup hands over at most 10 MiB a reply (always at least one message). Any authenticated v1 message renews its sender's keys.
- New, optional: `OWNER_MAX_MB` (1024), the bytes all the mailboxes one owner registered may hold together.
- The usage query behind the quotas failed on MySQL and Postgres (a SUM read as an integer), so on MySQL every forward to a registered mailbox was refused since the WYV-14 quotas; fixed.
- The mediator remembers the `from_prior` rotations it applied, in two new tables (`did_rotation`, `did_holding`) that its migrations create at start-up. The same rotation again is still accepted; a conflicting one, or one dated before its DID registered, is answered with a problem-report.
- An expired control message (past its `expires_time`) is answered `e.p.req.time` and not acted on; expired forwards are still delivered.
- `SOCKETDOCK_URL` unset no longer means "any send URL": it means socketdock's default `http://127.0.0.1:8765`, and a live connection elsewhere is refused (403), with a warning at start-up. The server's compose already sets `SOCKETDOCK_URL=http://socketdock:8765`; check that it does.

**Sealed keys: what is found unsealed is no longer taken quietly (WYV-32).** With `WYVRN_SEAL_KEY` (or the host's `COMMUNITY_HOST_SEAL_KEY`) set, a service that finds its keys or secrets unsealed now refuses to start, rather than sealing whatever it found (someone able to write its store could have put keys of their own there). **The first start with a seal key** on a service whose keys are still plain: set `WYVRN_SEAL_ADOPT_PLAIN=true` for that one start, then remove it. Also new: each hosted Storm's keys in a shared database are sealed under its own database and prefix (those sealed under the service alone still open, and are sealed again so), the Storm's OIDC ID-token signing keys and web secret are sealed too (bound to the Storm's DID, so they move with it), and setting only `WYVRN_SEAL_KEY_PREVIOUS` is warned about.

**Mediator: lookups a client may cause (WYV-73).** An authcrypted message's sender is looked up (its did:web or did:webvh document fetched) before anything is decrypted, so anyone could make the mediator fetch without end. Each client address may now cause `FETCHES_PER_MINUTE_PER_IP` (60; 0 for no limit) a minute; past it the message is answered 429 with Retry-After. Fetches the mediator makes for its own work, and ones from the machine itself, aren't counted. The resolvers' caches are now bounded (about 1,000 documents, oldest first) with failed lookups remembered for a minute.

**Storm: who a client is, with the web view on or off (WYV-97, WYV-98, WYV-106; 2026-11-23).**
- New, optional: `COMMUNITY_TRUSTED_PROXIES` (`[server] trusted_proxies`), the proxies whose `X-Forwarded-For` every per-address limit believes: DIDComm messages, live connections and the web view, whether or not the web view is on. Unset, `COMMUNITY_WEB_TRUSTED_PROXIES` is still read; with neither, the Docker gateways (`172.16.0.1` to `172.31.0.1`) and loopback. A standalone Storm with `COMMUNITY_WEB=off` behind Caddy no longer counts every member as one address. If Caddy reaches it from anywhere else (another container's address, a host proxy), set it.
- A request from a trusted proxy with nobody forwarded (the proxy's own, a health check) isn't counted. The first request from a private or loopback address that isn't trusted is warned about in the log: that is usually a proxy to add.
- Each frame on a member's live connection now counts against the 300 messages a minute per address, as a POST does; past it the connection is closed with WebSocket code 1013 (try again later) and the app reconnects (since 2026-12-03: slowed to the next minute instead, see above). Frames on a member's connection from anyone else are dropped unopened.
- The web view's per-minute limit and OIDC's registrations an hour count an IPv6 client by its /64.
- In every service, an `X-Forwarded-For` entry that isn't an address (`unknown`) now ends the reading there, and all such clients share one bucket, rather than being skipped (which believed what the client wrote further left). `ip:port` entries are read as the address.

**Storm: event receivers pause with their maker (WYV-99, WYV-115).** An event receiver (Admin, Webhooks, sending events out) whose maker left or was banned is sent nothing until they are back, and what was queued for it is dropped, as their incoming webhooks are already paused. A member who moves to a new DID keeps their channels, webhooks, event receivers and bot approvals.

**Storm: signing secrets sealed, and every sealed secret opened at start-up (WYV-32, WYV-111).** With `WYVRN_SEAL_KEY` (or the host's `COMMUNITY_HOST_SEAL_KEY`) set, event receivers' and announcement followers' signing secrets are now sealed too. The web secret, the OIDC keys and those secrets are opened when the Storm starts, so the one start with `WYVRN_SEAL_ADOPT_PLAIN=true` adopts all of them, not only those it happened to use. **If your Storms already run with a seal key** and their web secret or OIDC keys were never used since (still plain), the next start refuses with "keys were found unsealed" (on community-host, that Storm doesn't open and is answered 503): start once with `WYVRN_SEAL_ADOPT_PLAIN=true`, then remove it. A receiver's secret that doesn't open is warned about and nothing is sent to it until an admin gives it a new secret. On MySQL, the two secret columns are widened to TEXT at the first start (a quick ALTER; nothing to do). OIDC token and userinfo requests now fail with `server_error` if the web secret can't be opened, instead of giving every member a new `sub`.

**Community-host: custom domains, the first to prove wins (WYV-81).** Naming a domain no longer holds it against other Storms: any of them may name it, each with its own TXT token, and the first to prove it has it (the other claims are let go). An unproved claim runs out a day after it was made, and naming it again doesn't renew it. A new table, `domain_pending`, is made at start-up.

**Every service: a reply that couldn't be delivered (WYV-92).** When a service can't deliver its reply to the sender's endpoint, the sender is answered 502 "couldn't deliver the reply"; the reason is in the service's log only.
