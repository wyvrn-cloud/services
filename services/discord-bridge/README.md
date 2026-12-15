# wyvrn-discord-bridge

Bridges a Wyvrn Storm's channels with a Discord server's. In a paired
channel, whatever is said on either side is said on the other:

- **Discord to Wyvrn.** Each message is posted in the Storm by the bridge,
  which is a bot member there, under the name and picture of whoever said it on
  Discord (community/1.0's "Posts bridged from elsewhere"). The app shows these
  posts with a DISCORD badge. Someone who has claimed their Discord account in the
  Storm (a verified linked account) is shown as themselves. Files are copied
  into the Storm, sealed as a member's app seals them; one too big for it
  stays a link. Edits follow, and so do deletions, which are ordinary takebacks,
  so moderators can still see what was said. Reactions follow too, each Discord
  user's as their own. Replies are answers here, threads are threads, and a forum
  post is a forum post, with its title and tags. `@everyone`, `@here` and role
  pings cross where Discord pinged them: `@everyone`/`@here` when Discord says it
  did, a role when it may be mentioned or the author may ping any. A Discord
  user who is a member here (an account they claimed, or linked and verified) is
  pinged as that member. A Discord poll is a poll here, with its question,
  answers, choice of one or more, and end (votes on each side are counted apart).
  The Discord server's own emoji are the Storm's where it
  has them (by the id they were brought from, else by name), else `:name:`. A
  sticker the Storm brought in is sent as its own sticker; another is Discord's
  picture of it, linked from Discord, never copied.
- **Wyvrn to Discord.** Each post is sent through a webhook the bridge makes in
  the Discord channel, as the member who wrote it, with their name and picture
  (the Storm's address for it, where that is https). Its files are attached,
  as many as Discord takes (10 MiB a message, 25 MiB on a server boosted to level
  2); the rest are a line under the post. An answer carries an embed naming who it
  answers, with a line of it and a link to it on Discord. Pings cross where the
  Storm let the member make them, a member with a Discord account in the server
  as that account. The Storm's emoji are the Discord server's of the same name,
  else a `:name:` link to the picture. A poll is a Discord poll (votes on each side
  are counted apart). Edits and deletions follow. Reactions show as the bot's own,
  one of each emoji the Wyvrn side has. A thread here grows a thread from the
  Discord copy of its first post; a forum post is a Discord forum post.

**Events** cross both ways once a Discord server is linked (no pairing needed):
an event made, changed or cancelled in the Storm is made, changed or cancelled
among the server's scheduled events, and one made on Discord (by anyone but the
bot) is made in the Storm, the bridge its organizer, with what is changed or
cancelled there after. An event in a Storm voice channel is one in the Discord
voice channel matching it; on a stage or anywhere else it is "somewhere else"
there, naming the place. A repeat Discord can say the same way (every day, or
every N weeks on one day, in a zone whose clocks don't change, with no end) is
Discord's repeat; any other shows on Discord as its next occurrence only, a new
Discord event for each as the last ends. Covers cross both ways. A repeat's
times changed on Discord (not Discord moving it on to its next occurrence)
change the Storm event's, its rule with them. Going and
interested are each side's own. Discord cancels a voice event nobody started by
itself, some hours after its start: that cancels nothing in the Storm, and a
repeating one is made on Discord again from its next occurrence, so that it
keeps showing there. Every five minutes the bridge also looks at both
sides for an event the other lacks.

A text channel pairs with a Discord text or announcement channel, and a forum
with a Discord forum or media channel. Roles and channels are matched as a
Discord import matched them (the Storm tells the bridge, and nobody else,
which Discord id each came from), else by name; so are emoji and stickers, and
the Storm tells the bridge which members are which Discord accounts.

Neither side's copies are sent back. The bridge never stores what was said, only
which post is which message.

## Setting up the Discord bot

1. In Discord's developer portal, make an application, and under **Bot**, take
   its token and turn on **Message Content Intent**.
2. Run the bridge with the token as `DISCORD_BOT_TOKEN` (never in the config file).
   It registers one command, `/wyvrn link`, for members who may manage a server.
   The invite link asks for what it needs, events included (Create Events,
   Manage Events, and Connect for a voice channel's event); a server the bot
   joined before events crossed has to give it those three, or add it again.

## Getting it into a Storm

1. The bridge enters the Storm. Either run
   `wyvrn-discord-bridge join <community DID> [invite code]`, or send the bridge
   a message (basicmessage) saying `join <community DID> [invite code]`.
2. In the Storm, someone who may manage roles approves it as a bot. Then
   make it an **admin**: it posts under other people's names, and only a bot
   holding Administrator may do that.
3. The Storm's admin page now shows **Bridges, Discord** (bot-commands/1.0's
   "A bot's admin pages", passed on through the Storm). There:
   - **Make a code**. Add the bot to the Discord server with the link shown,
     and in that server, someone with Manage Server types
     `/wyvrn link code:<code>`. The code lasts an hour and works once.
   - **Pair the matching** channels at once: each paired with the Discord channel
     a Discord import brought it from, else the one of the same name in the same
     category. Or **pair** one channel with one of the server's. The bot needs
     Manage Webhooks there.

   An open page stays open while the bridge restarts (a week unused closes it).

## Importing the Discord server's history after pairing

What the bridge brought from Discord is skipped by an import already. What it
reposted on Discord from the Storm (through its webhooks) would come in again
as a bot's: `wyvrn-discord-bridge webhooks <community DID>` prints the
`--skip-webhooks <ids>` to give `import-discord`, every webhook it has posted by
there, paired now or once.

## Settings

`config/default.toml`, and the environment over it: `BRIDGE_BIND`,
`BRIDGE_PUBLIC_URL`, `BRIDGE_DID_METHOD` (`web` for a public one),
`BRIDGE_DISCORD_API`, `BRIDGE_DISCORD_CDN`, `BRIDGE_DATABASE_URL` (MySQL or MariaDB instead of SQLite),
`BRIDGE_PROFILE_NAME`, `BRIDGE_PROFILE_DESCRIPTION`, `BRIDGE_PROFILE_PICTURE` (a PNG,
JPEG, WebP or GIF file of at most 200 KB), and `DISCORD_BOT_TOKEN`.

In a Storm the bridge is "Discord Bridge", says it is an unofficial bridge
between the Storm and a Discord server, and has Discord's logo (from
simple-icons, CC0) as its picture, unless those settings say otherwise. It tells
every Storm it is in its profile each time it starts.

## Not yet

- Polls are asked on both sides, but their votes are counted apart.
- When Discord deletes the copy of a Wyvrn post, the post stays.
- A change on Discord to the times of one occurrence of a Storm event that shows
  there as its next occurrence only doesn't cross (the Storm's repeat has no
  occurrence of its own to change); its name, description, place and cover do.
