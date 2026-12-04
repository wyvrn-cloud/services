# wyvrn-discord-bridge

Bridges a Wyvrn community's channels with a Discord server's. In a paired
channel, whatever is said on either side is said on the other:

- **Discord to Wyvrn.** Each message is posted in the community by the bridge,
  which is a bot member there, under the name of whoever said it on Discord
  (community/1.0's "Posts bridged from elsewhere"). The app shows these posts
  with a DISCORD badge. Someone who has claimed their Discord account in the
  community (a verified linked account) is shown as themselves. Edits follow,
  and so do deletions, which are ordinary takebacks, so moderators can still see
  what was said. Reactions follow too, each Discord user's as their own. Replies
  are answers here, and threads are threads.
- **Wyvrn to Discord.** Each post is sent through a webhook the bridge makes in
  the Discord channel, as the member who wrote it, with their name and picture
  (where the community serves pictures at an https address). Nobody is pinged.
  Edits and deletions follow. Reactions show as the bot's own, one of each emoji
  the Wyvrn side has. A thread here grows a thread from the Discord copy of its
  first post. Discord can't show some things, so they aren't sent: replies (a
  webhook can't reply), and polls and files, which are mentioned in a line under
  the post instead.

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
   - **Pair** a community channel with one of the server's text channels. The
     bot needs Manage Webhooks there.

## Settings

`config/default.toml`, and the environment over it: `BRIDGE_BIND`,
`BRIDGE_PUBLIC_URL`, `BRIDGE_DID_METHOD` (`web` for a public one),
`BRIDGE_DISCORD_API`, `BRIDGE_DATABASE_URL` (MySQL or MariaDB instead of SQLite),
`BRIDGE_PROFILE_NAME`, `BRIDGE_PROFILE_DESCRIPTION`, and `DISCORD_BOT_TOKEN`.

## Not yet

- Files cross as links (Discord to Wyvrn: the attachment's address, which Discord
  lets expire) or as a line saying how many (Wyvrn to Discord). They aren't copied.
- The pictures of people on Discord aren't shown in Wyvrn.
- A forum channel can't be paired, only text and announcement channels.
- When Discord deletes the copy of a Wyvrn post, the post stays.
