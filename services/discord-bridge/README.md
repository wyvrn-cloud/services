# wyvrn-discord-bridge

Bridges a Wyvrn community's channels with a Discord server's. In a paired
channel, whatever is said on either side is said on the other:

- **Discord to Wyvrn.** Each message is posted in the community by the bridge,
  which is a bot member there, under the name and picture of whoever said it on
  Discord (community/1.0's "Posts bridged from elsewhere"). The app shows these
  posts with a DISCORD badge. Someone who has claimed their Discord account in the
  community (a verified linked account) is shown as themselves. Files are copied
  into the community, sealed as a member's app seals them; one too big for it
  stays a link. Edits follow, and so do deletions, which are ordinary takebacks,
  so moderators can still see what was said. Reactions follow too, each Discord
  user's as their own. Replies are answers here, threads are threads, and a forum
  post is a forum post, with its title and tags. `@everyone`, `@here` and role
  pings cross where Discord pinged them: `@everyone`/`@here` when Discord says it
  did, a role when it may be mentioned or the author may ping any.
- **Wyvrn to Discord.** Each post is sent through a webhook the bridge makes in
  the Discord channel, as the member who wrote it, with their name and picture
  (the community's address for it, where that is https). Its files are attached,
  as many as Discord takes (10 MiB a message, 25 MiB on a server boosted to level
  2); the rest are a line under the post. An answer carries an embed naming who it
  answers, with a line of it and a link to it on Discord. Pings cross where the
  community let the member make them. A poll is a Discord poll (votes on each side
  are counted apart). Edits and deletions follow. Reactions show as the bot's own,
  one of each emoji the Wyvrn side has. A thread here grows a thread from the
  Discord copy of its first post; a forum post is a Discord forum post.

A text channel pairs with a Discord text or announcement channel, and a forum
with a Discord forum or media channel. Roles and channels are matched as a
Discord import matched them (the community tells the bridge, and nobody else,
which Discord id each came from), else by name.

Neither side's copies are sent back. The bridge never stores what was said, only
which post is which message.

## Setting up the Discord bot

1. In Discord's developer portal, make an application, and under **Bot**, take
   its token and turn on **Message Content Intent**.
2. Run the bridge with the token as `DISCORD_BOT_TOKEN` (never in the config file).
   It registers one command, `/wyvrn link`, for members who may manage a server.

## Getting it into a community

1. The bridge joins the community. Either run
   `wyvrn-discord-bridge join <community DID> [invite code]`, or send the bridge
   a message (basicmessage) saying `join <community DID> [invite code]`.
2. In the community, someone who may manage roles approves it as a bot. Then
   make it an **admin**: it posts under other people's names, and only a bot
   holding Administrator may do that.
3. The community's admin page now shows **Bridges, Discord** (bot-commands/1.0's
   "A bot's admin pages", passed on through the community). There:
   - **Make a code**. Add the bot to the Discord server with the link shown,
     and in that server, someone with Manage Server types
     `/wyvrn link code:<code>`. The code lasts an hour and works once.
   - **Pair the matching** channels at once: each paired with the Discord channel
     a Discord import brought it from, else the one of the same name in the same
     category. Or **pair** one channel with one of the server's. The bot needs
     Manage Webhooks there.

## Settings

`config/default.toml`, and the environment over it: `BRIDGE_BIND`,
`BRIDGE_PUBLIC_URL`, `BRIDGE_DID_METHOD` (`web` for a public one),
`BRIDGE_DISCORD_API`, `BRIDGE_DISCORD_CDN`, `BRIDGE_DATABASE_URL` (MySQL or MariaDB instead of SQLite),
`BRIDGE_PROFILE_NAME`, `BRIDGE_PROFILE_DESCRIPTION`, `BRIDGE_PROFILE_PICTURE` (a PNG,
JPEG, WebP or GIF file of at most 200 KB), and `DISCORD_BOT_TOKEN`.

In a community the bridge is "Discord Bridge", says it is an unofficial bridge
between the community and a Discord server, and has Discord's logo (from
simple-icons, CC0) as its picture, unless those settings say otherwise. It tells
every community it is in its profile each time it starts.

## Not yet

- Polls are asked on both sides, but their votes are counted apart.
- When Discord deletes the copy of a Wyvrn post, the post stays.
- Pinging a person (not a role) crosses as their name, not as a ping.
