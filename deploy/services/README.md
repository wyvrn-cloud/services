# Running the services behind a web server you already have

For a machine that already has Caddy (or nginx, ...) answering for its domains
and a MySQL or MariaDB server to use. Each service runs in Docker, listens on
this machine only, and keeps what it keeps in a database of its own. Your web
server holds the certificates and passes each domain on.

With no web server yet, [`deploy/did-host`](../did-host) brings its own Caddy.

| Service | What an app expects | Needed for a release of the app? |
|---|---|---|
| `did-host` | `did:web:id.wyvrn.app`, unless built with `VITE_DID_HOST_DID` | Yes: public addresses |
| `stickers` | `did:web:stickers.wyvrn.app`, unless built with `VITE_STICKER_SERVICE_DID` | Yes: making and sending sticker packs |
| `community` | Nothing: people are given its DID (it is a Storm) | No |
| `announce` | Nothing: people are given its DID | No |
| `files` | Nothing: an uploader is given its DID | No |
| `relay` | Nothing: people are given its DID (Settings, Developer, in the app) | No |
| `community-host` | Nothing: many Storms, each given its own DID | No |
| `claude` | Nothing: people are given its DID | No |

What a server already running some of these needs before the newest images can
run (the compose file, `.env`, Caddy, Anubis) is in [WHATS-NEW.md](WHATS-NEW.md).

## 1. Domains

One domain or subdomain per service, serving nothing else, with DNS pointing at
this machine. A service's domain is part of every address it hands out (a
public address, a pack's address): it can't be changed afterwards.

## 2. Databases

Each service needs **a database of its own**. Their tables share names
(`members`, `posts`), so a service started on another's database refuses to
run and says whose it is. Give each **a user of its own** too, allowed only its
own database: then a bug in one service, or someone who gets into it, reaches
no other service's data or keys (security review WYV-32).

```sql
CREATE DATABASE wyvrn_did_host;
CREATE USER 'wyvrn_did_host'@'172.16.0.0/255.240.0.0' IDENTIFIED BY 'a long password';
GRANT ALL ON wyvrn_did_host.* TO 'wyvrn_did_host'@'172.16.0.0/255.240.0.0';

CREATE DATABASE wyvrn_stickers;
CREATE USER 'wyvrn_stickers'@'172.16.0.0/255.240.0.0' IDENTIFIED BY 'another long password';
GRANT ALL ON wyvrn_stickers.* TO 'wyvrn_stickers'@'172.16.0.0/255.240.0.0';

-- And so on for wyvrn_community, wyvrn_announce, wyvrn_files, wyvrn_relay,
-- wyvrn_claude, wyvrn_verify, each its own user. The community host makes a
-- database a community (`wyvrn_c_<name>`) besides its own and the shared one:
CREATE USER 'wyvrn_community_host'@'172.16.0.0/255.240.0.0' IDENTIFIED BY 'yet another';
GRANT ALL ON `wyvrn\_c\_%`.* TO 'wyvrn_community_host'@'172.16.0.0/255.240.0.0';
GRANT ALL ON wyvrn_community_host.* TO 'wyvrn_community_host'@'172.16.0.0/255.240.0.0';
GRANT ALL ON wyvrn_communities.* TO 'wyvrn_community_host'@'172.16.0.0/255.240.0.0';
```

(`172.16.0.0/255.240.0.0` is Docker's default range: use your network's. One user
for everything, `'wyvrn'@'%'`, still works, and is what an older setup has.)

**Keys at rest.** Every service keeps its own keys in its database. Give each
`WYVRN_SEAL_KEY` (base64 of 32 bytes: `openssl rand -base64 32`; or
`WYVRN_SEAL_KEY_FILE`, a secrets file) and they are kept sealed with it, sealed
as they are next read; a database dump alone then makes nobody any service. Keep
the key out of the database and its backups. To rotate it, give the new one and
the old in `WYVRN_SEAL_KEY_PREVIOUS`. Without the key, nothing sealed opens. (The
Storm host's own `COMMUNITY_HOST_SEAL_KEY` works as before.)

A service makes its own tables the first time it starts. MySQL 8 and MariaDB 11
are what the tests are run against.

Where the database server is decides the host in each `DATABASE_URL`:

- **On this machine itself**: `host.docker.internal`. The server has to listen
  on more than `127.0.0.1` for a container to reach it (`bind-address`), and
  the user has to be allowed from the Docker network (`'wyvrn'@'%'`, or the
  network's range).
- **In another Docker Compose stack** (the mediator's, say): put these services
  on that stack's network and use its service name. Add to
  `docker-compose.override.yml`:

  ```yaml
  networks:
    default:
      name: <that stack's network>   # `docker network ls`
      external: true
  ```
- **Elsewhere**: its hostname.

## 3. Configure and start

```sh
cd deploy/services
cp .env.example .env     # the domains, the database URLs, the admins
docker compose up -d                                          # did-host and stickers
docker compose --profile community --profile announce up -d   # the other two as well
docker compose --profile files up -d                          # the files service
```

The first start builds from source, which takes several minutes.

### The files service, step by step

It is the one service that keeps something outside its database: the bytes,
in a Docker volume on this machine. Adding it to a machine that already runs
the others:

1. DNS for `files.example` (its domain is part of every file's address, so
   choose it once), and in `.env`: `FILES_DOMAIN`, `FILES_DATABASE_URL` and
   `FILES_UPLOADERS` (the DIDs allowed to put files there; a public address at
   the DID host works, matched by its holder's key).
2. `CREATE DATABASE wyvrn_files;` and the grant, as above.
3. The Caddy block from `Caddyfile.example` (`files.example`): no `encode`, a
   `request_body` that lets a 64 MiB chunk through, and longer proxy timeouts.
   Reload Caddy.
4. `docker compose --profile files up -d`, then
   `curl https://files.example/did` → `did:web:files.example`.
5. For it to be known by an address at the DID host, set the name aside and
   tell it: `docker compose exec did-host wyvrn-did-host assign official:files did:web:files.example`,
   `FILES_PUBLIC_ADDRESS=did:web:id.example:official:files` in `.env`, and
   `docker compose --profile files up -d` again.
6. Give an uploader its DID. The first `upload` from an allowed DID is the
   test: `docker compose logs files` says "upload granted".

The volume is `wyvrn-services_files-data` (`docker volume inspect` says
where on disk). Files expire (14 days unless an uploader asks for longer),
so it doesn't need backing up; the quota (`FILES_QUOTA_BYTES`, per uploader)
bounds how much it can hold.

### With a compose file of your own

Build the images where the source is, and carry them over:

```sh
# From the folder this repository is in, beside wyvrn-sign-in (the community
# server's path dependency, which every image's build reads).
docker build -f wyvrn-services/services/did-host/Dockerfile -t wyvrn-did-host .
docker build -f wyvrn-services/services/stickers/Dockerfile -t wyvrn-stickers .
docker save wyvrn-did-host wyvrn-stickers | gzip | ssh you@server 'gunzip | docker load'
```

(An image is for the processor it was built on. For a server of another kind:
`docker buildx build --platform linux/arm64 …`.)

Then a service in your compose file is its image and its settings.
Everything it needs is in the image, everything it keeps is in its database,
and it listens on 8080.

```yaml
  did-host:
    image: wyvrn-did-host
    restart: unless-stopped
    environment:
      DID_HOST_DOMAIN: "id.example"
      DID_HOST_PUBLIC_URL: "https://id.example/"
      DID_HOST_DID_METHOD: "web"
      DID_HOST_ADMINS: ""
      DID_HOST_DATABASE_URL: "mysql://wyvrn:password@mysql:3306/wyvrn_did_host"

  stickers:
    image: wyvrn-stickers
    restart: unless-stopped
    environment:
      STICKERS_PUBLIC_URL: "https://stickers.example/"
      STICKERS_DID_METHOD: "web"
      STICKERS_ADMINS: ""
      STICKERS_DATABASE_URL: "mysql://wyvrn:password@mysql:3306/wyvrn_stickers"
```

Optional, for any of them: who it says it is when someone looks its DID up
(`<SERVICE>_PROFILE_NAME`, `_PROFILE_DESCRIPTION`, and `_PROFILE_PICTURE`,
`_PROFILE_BANNER` and `_PROFILE_BACKGROUND` for pictures mounted into the
container), as
[the root README](../../README.md#who-a-service-says-it-is) has it:

```yaml
    environment:
      ANNOUNCE_PROFILE_PICTURE: "/app/profile.png"
      ANNOUNCE_PROFILE_BANNER: "/app/banner.jpg"
    volumes:
      - ./updates.png:/app/profile.png:ro
      - ./updates-banner.jpg:/app/banner.jpg:ro
```

Link cards (below) are one more, with no database:

```yaml
  cards:
    image: wyvrn-cards
    restart: unless-stopped
    environment:
      CARDS_DID_HOST: "id.example"
      CARDS_OFFICIAL_DOMAINS: "id.example,stickers.example,updates.example"
```

`docker-compose.yml` here has the same for `community` and `announce`. With
Caddy in the same compose file, it reaches them by name (`reverse_proxy
did-host:8080`) and they need no `ports`.

## 4. Your web server

[`Caddyfile.example`](Caddyfile.example) has what to add to Caddy: each domain,
passed to `127.0.0.1` at the port its service listens on (8181 to 8185, or
what `.env` says). Reload Caddy, then:

```sh
curl https://id.example/did                    # did:web:id.example
curl https://id.example/.well-known/did.json   # its DID document
curl https://stickers.example/did              # did:web:stickers.example
```

That DID is what the app is given: `VITE_DID_HOST_DID` and
`VITE_STICKER_SERVICE_DID` at build time, unless the domains are
`id.wyvrn.app` and `stickers.wyvrn.app`, which it expects already.

### A rate limit

The services limit nothing themselves, and stock Caddy has no rate limit: it
comes as a module, [`caddy-ratelimit`](https://github.com/mholt/caddy-ratelimit),
that Caddy is built with.

- Caddy installed on the machine: `xcaddy build --with github.com/mholt/caddy-ratelimit`,
  and put the binary it makes in place of the one there
  (`caddy list-modules | grep rate_limit` says whether it took).
- Caddy in Docker: build its image with the module, and use that image.

  ```dockerfile
  FROM caddy:2-builder AS builder
  RUN xcaddy build --with github.com/mholt/caddy-ratelimit
  FROM caddy:2
  COPY --from=builder /usr/bin/caddy /usr/bin/caddy
  ```

`Caddyfile.example` then limits each address to 60 messages and 600 reads a
minute; past that it answers `429` with a `Retry-After`. Those numbers are a
starting point, not measured: one person making a pack sends a few messages a
minute, and opening a pack reads one picture per sticker. The counts are kept
in that Caddy's memory, so they are per Caddy and start again when it does.

### Link cards

A link the app hands out (`https://chat.example/dl/did:web:id.example:alice`, or
one carrying a contact invite) opens a page of the web app. Somewhere a link is
posted -- a chat, a social network -- doesn't run that page: it fetches the link
once and reads its OpenGraph tags. [`services/cards`](../../services/cards)
answers that fetch with who the link is to, and a picture of it: their name,
address, picture, banner and background.

```sh
docker compose --profile cards up -d    # listens on 127.0.0.1:8185
```

It goes in front of the **web app's** domain, not a domain of its own:
`Caddyfile.example` has the lines. What fetches links to show them is told from
a person's browser by its `User-Agent`, and only those are passed to it; the
pictures (`/card/…`) always are. To see what one gets:

```sh
curl -A Discordbot https://chat.example/dl/did:web:id.example:alice
```

Look at `og:image` in what comes back: it has to start with `https://`. The
service takes the scheme and host from the proxy (`X-Forwarded-Proto`, `Host`),
and where TLS ends before that proxy it is told `http`, and nothing shows a
picture. Set `CARDS_PUBLIC_URL=https://chat.example` in `.env` then.

Some of what fetches links reads the domain's `robots.txt` first and fetches
nothing it is turned away by (Twitter's does; Discord's doesn't). A site that
turns everything away has to let these two paths through, in a group of its
own for each such fetcher or in the one for `*`:

```
User-agent: Twitterbot
Allow: /dl
Allow: /card/
Disallow: /
```

## 5. Keep it

- **The databases** hold everything a service was told: back them up as you do
  the mediator's.
- That is all there is to keep: a service's own keys are in its database too
  (unencrypted, as the file they used to be in was: whoever can read the
  database can be the service). A container can be remade, or the service
  moved to another machine, with nothing carried over but its settings.
- Updating: `git pull`, `docker compose build`, `docker compose up -d`.

## A service's own commands

Run inside its container, on the same database:

```sh
docker compose exec did-host wyvrn-did-host names
docker compose exec stickers wyvrn-stickers packs
docker compose exec community wyvrn-community add <did> admin
docker compose exec files wyvrn-files files
```

Each service's README lists its commands.
