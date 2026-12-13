//! community-voice/1.0: voice channels. Who is in each room, what they share,
//! the keys they hand each other, invitations, moderation, and the answers to
//! the forwarding service's "may this session publish that?".
//!
//! Rooms live in memory: a restart empties them, and everyone's app joins again,
//! naming the participant it was (`join`'s `participant`), which it is again: its
//! id is made from the community's own key ([`Rooms::with_secret`]), so it and its
//! token are the same, and those watching it, and its session at the forwarding
//! service, carry on. Nothing here touches the network; `server.rs` sends what it
//! says to send, over a member's live connection where there is one.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;

use serde_json::{json, Value};

use crate::community::{problem, Community};
use crate::store::Member;

pub const PIURI: &str = "https://wyvrn.app/community-voice/1.0";
pub const WATCH_PRESENCE: &str = "https://wyvrn.app/community-voice/1.0/watch-presence";
pub const PRESENCE: &str = "https://wyvrn.app/community-voice/1.0/presence";
pub const JOIN: &str = "https://wyvrn.app/community-voice/1.0/join";
pub const JOINED: &str = "https://wyvrn.app/community-voice/1.0/joined";
pub const LEAVE: &str = "https://wyvrn.app/community-voice/1.0/leave";
pub const STATE: &str = "https://wyvrn.app/community-voice/1.0/state";
pub const KEYS: &str = "https://wyvrn.app/community-voice/1.0/keys";
/// Asking others in the room for the key they seal with now, for frames that
/// can't be opened (one handed out was lost, or came before its asker was ready).
pub const KEY_REQUEST: &str = "https://wyvrn.app/community-voice/1.0/key-request";
/// How often one participant may ask another for their key.
const KEY_ASK_SECONDS: i64 = 5;
/// A still of a screen being shared, sealed with its sharer's own key, for the
/// others in the room to see before they choose to watch it.
pub const STILL: &str = "https://wyvrn.app/community-voice/1.0/still";
/// The longest a sealed still may be, base64url.
const MOST_STILL_CHARS: usize = 300_000;
pub const INVITE: &str = "https://wyvrn.app/community-voice/1.0/invite";
pub const RING: &str = "https://wyvrn.app/community-voice/1.0/ring";
pub const SET_PREFERENCES: &str = "https://wyvrn.app/community-voice/1.0/set-preferences";
pub const PREFERENCES: &str = "https://wyvrn.app/community-voice/1.0/preferences";
pub const MODERATE: &str = "https://wyvrn.app/community-voice/1.0/moderate";

/// How long someone in a room may go without saying anything (`state`, or any
/// message of this protocol) before they are taken to have gone.
pub const SILENT_FOR: i64 = 60;
/// How often the forwarding service asks again what a session may do, and how
/// long each answer lasts if it can't ask.
pub const REVALIDATE_SECONDS: u64 = 15;
pub const GRANT_SECONDS: i64 = 60;
/// How long someone moved to another voice channel has to get there.
pub const MOVE_GRACE: i64 = 15;
/// How long a participant whose live connection closed stays in the room for its
/// device to come back on another (a network that changed, a server restarted
/// behind a proxy): a `join` from it within this keeps it, as it was.
pub const LIVE_GRACE: i64 = 20;
/// For this long after the server starts, a token it may have issued before it
/// started (well formed, for a participant it hasn't given out since) is answered
/// "ask again" rather than refused: its app is joining again over its live
/// connection, and the forwarding service holds its session meanwhile.
pub const RESTART_GRACE: i64 = 45;
/// As many as one `invite` asks.
const MAX_INVITEES: usize = 10;
/// How long a ring lasts.
const RING_SECONDS: i64 = 120;

/// What someone in a room is doing, as their `state` last said.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Sharing {
    pub camera: bool,
    pub screen: bool,
    pub avatar: bool,
}

#[derive(Debug, Clone)]
pub struct Participant {
    /// Opaque: what the forwarding service knows them by.
    pub id: String,
    /// The member's.
    pub did: String,
    /// The device's own id (`join`'s `device`; empty for one that sent none). A
    /// member's devices share its DID, and each is a participant of its own.
    pub device: String,
    /// The `did:key` this device made for its time in the room, which the others
    /// seal their keys to: members aren't told each other's DIDs (community-voice/1.0's
    /// room keys). Empty from an app from before them.
    pub room_key: String,
    /// The live connection it joined over (or its device spoke over since), if it
    /// did: closing that takes it out, after [`LIVE_GRACE`].
    pub live: Option<u64>,
    /// When its live connection closed, with no other of its device's open: taken
    /// out [`LIVE_GRACE`] after, unless its device joins again first.
    pub orphaned: Option<i64>,
    /// What their app gives the forwarding service.
    pub token: String,
    pub muted: bool,
    pub deafened: bool,
    pub server_muted: bool,
    pub sharing: Sharing,
    pub seen: i64,
    /// Moved by a moderator: the voice channel their app is to join instead, and
    /// since when. Taken out of this one if it hasn't within [`MOVE_GRACE`].
    pub moving_to: Option<(String, i64)>,
    /// On a stage: among those who speak, not the audience (a moderator's say).
    pub speaker: bool,
    /// On a stage, in the audience: when they raised their hand to speak.
    pub hand: Option<i64>,
    /// What they are watching (`<participant>/<kind>`), as their `state` last said:
    /// so a sharer can be told how many watch (community-voice/1.0's `watching`).
    pub watching: Vec<String>,
    /// How its connection to the room's media stands, as its `state` last said
    /// (`connecting`, `connected`, `reconnecting`; empty: never said).
    pub link: String,
    /// The participants whose sound it can't play, as its `state` last said.
    pub unheard: Vec<String>,
    /// `good` or `poor`, as its `state` last said (empty: never said).
    pub network: String,
    /// When it last asked each other participant for their key (`key-request`),
    /// by their id: once in [`KEY_ASK_SECONDS`].
    pub key_asked: BTreeMap<String, i64>,
}

/// The most a `state`'s `watching` may name.
const MOST_WATCHED: usize = 32;

/// `state`'s `unheard`, kept only where well formed: participant ids, each once,
/// at most [`MOST_WATCHED`].
fn unheard_from(value: &Value) -> Option<Vec<String>> {
    let list = value.as_array()?;
    let mut out: Vec<String> = Vec::new();
    for item in list.iter().filter_map(Value::as_str) {
        if !item.is_empty() && item.len() <= 100 && !out.iter().any(|held| held == item) && out.len() < MOST_WATCHED {
            out.push(item.to_string());
        }
    }
    Some(out)
}

/// One of `allowed`, or `None` for anything else (kept as it was).
fn one_of(value: &Value, allowed: &[&str]) -> Option<String> {
    value.as_str().filter(|said| allowed.contains(said)).map(str::to_string)
}

/// `state`'s `watching`, kept only where well formed: `<participant>/<kind>`, a
/// kind that can be shared, each once, at most [`MOST_WATCHED`].
fn watching_from(value: &Value) -> Option<Vec<String>> {
    let list = value.as_array()?;
    let mut out: Vec<String> = Vec::new();
    for item in list.iter().filter_map(Value::as_str) {
        let well_formed = item.len() <= 200 && item.split_once('/').is_some_and(|(id, kind)| !id.is_empty() && ["camera", "screen", "avatar"].contains(&kind));
        if well_formed && !out.iter().any(|held| held == item) && out.len() < MOST_WATCHED {
            out.push(item.to_string());
        }
    }
    Some(out)
}

/// Whether a voice channel is a stage (community-voice/1.0's "Stages"): its
/// speakers are heard, everyone else listens, and moderators choose who speaks.
pub fn is_stage(channel: &crate::store::Channel) -> bool {
    channel.voice.as_ref().is_some_and(|voice| voice["stage"] == true)
}

/// Whether `p` may be heard in `channel`: as anyone may in a voice channel, and on
/// a stage, only as a speaker.
fn heard(community: &Community, p: &Participant, channel: &crate::store::Channel) -> bool {
    may(community, &p.did, channel, "speak") && !p.server_muted && (!is_stage(channel) || p.speaker)
}

/// Whether the forwarding service lets `p` send a voice at all. On a stage that
/// is the audience too, so that one asked up to speak is heard at once: the relay
/// holds what it was told for up to `REVALIDATE_SECONDS`, and a session of its own
/// for the new speaker took joining again. Who is *heard* there is the listeners'
/// to decide, from who the server says speaks (community-voice/1.0, "Stages"):
/// they take no voice from the audience.
fn may_send_voice(community: &Community, p: &Participant, channel: &crate::store::Channel) -> bool {
    may(community, &p.did, channel, "speak") && !p.server_muted
}

/// Whether `p` may show `field` (`video`, `screen`): on a stage, only a speaker.
fn shows(community: &Community, p: &Participant, channel: &crate::store::Channel, field: &str) -> bool {
    may(community, &p.did, channel, field) && (!is_stage(channel) || p.speaker)
}

#[derive(Debug, Default)]
struct Room {
    /// By participant id.
    participants: BTreeMap<String, Participant>,
}

impl Room {
    /// The participant of `did` that a request means: the one it names, if it is
    /// theirs, else their only one (the first, for a member that sent none from
    /// several devices).
    fn of(&self, did: &str, named: Option<&str>) -> Option<String> {
        match named {
            Some(id) => self.participants.get(id).filter(|p| p.did == did).map(|p| p.id.clone()),
            None => self.participants.values().find(|p| p.did == did).map(|p| p.id.clone()),
        }
    }

    fn holds(&self, did: &str) -> bool {
        self.participants.values().any(|p| p.did == did)
    }
}

/// A member's live connection (community-voice/1.0's Connectivity): where
/// presence goes, and what reaches them fastest.
struct Live {
    did: String,
    watching: bool,
    /// The devices (`join`'s `device`) whose participants joined or spoke over it:
    /// where a participant whose connection closed is moved, if it is one of them.
    devices: HashSet<String>,
}

#[derive(Default)]
struct Inner {
    rooms: HashMap<String, Room>,
    live: HashMap<u64, Live>,
    /// When time in voice was last counted (insights).
    counted: i64,
    /// The participant ids given out since the server started, while
    /// [`RESTART_GRACE`] lasts: a token of one of them that is in no room now was
    /// given out here, and is refused at once.
    issued: HashSet<String>,
}

/// Every voice room of the community, and who holds a live connection.
pub struct Rooms {
    inner: Mutex<Inner>,
    /// What every participant's token starts with: where one host keeps many
    /// communities, which of them the forwarding service's question is for.
    token_prefix: String,
    /// What participant ids and tokens are made with: the same across restarts
    /// where it is the community's own ([`Rooms::with_secret`]), so a device that
    /// joins again naming the participant it was is that participant again, with
    /// the same token. Random otherwise (a test), good for one run.
    secret: [u8; 32],
    /// When these rooms were made (the server started), for [`RESTART_GRACE`].
    started: i64,
}

impl Default for Rooms {
    fn default() -> Self {
        let mut secret = [0u8; 32];
        secret[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        secret[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        Self { inner: Mutex::default(), token_prefix: String::new(), secret, started: crate::gates::now() }
    }
}

type Mac = hmac::Hmac<sha2::Sha256>;

impl Rooms {
    fn mac(&self, parts: &[&str]) -> Vec<u8> {
        use hmac::Mac as _;
        let mut mac = Mac::new_from_slice(&self.secret).expect("any key length");
        for part in parts {
            mac.update(part.as_bytes());
            mac.update(&[0]);
        }
        mac.finalize().into_bytes().to_vec()
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// A new participant id for `did`'s `device` in `channel`: `p-`, eight random
    /// hex digits and eight that only this community's key makes for them, so that
    /// one named back in a later `join` can be told to be theirs.
    fn new_participant_id(&self, channel: &str, did: &str, device: &str) -> String {
        let nonce = random_id(4);
        let check = Self::hex(&self.mac(&["participant", channel, did, device, &nonce])[..4]);
        format!("p-{nonce}{check}")
    }

    /// Whether `id` is one this community made for `did`'s `device` in `channel`.
    fn participant_is_theirs(&self, id: &str, channel: &str, did: &str, device: &str) -> bool {
        let Some(rest) = id.strip_prefix("p-").filter(|rest| rest.len() == 16 && rest.bytes().all(|b| b.is_ascii_hexdigit())) else { return false };
        let (nonce, check) = rest.split_at(8);
        Self::hex(&self.mac(&["participant", channel, did, device, nonce])[..4]) == check.to_ascii_lowercase()
    }

    /// The token of participant `id` in `channel` (`<prefix><id>.<check>`): the
    /// same each time it is that participant, across restarts with the community's
    /// own key. The id is bound to its member and device too
    /// ([`Rooms::participant_is_theirs`]).
    fn token_for(&self, id: &str, channel: &str) -> String {
        format!("{}{id}.{}", self.token_prefix, Self::hex(&self.mac(&["token", channel, id])[..24]))
    }

    /// Whether `token` is one this community made for a voice channel that can
    /// still be joined, whoever holds it now.
    fn token_of_an_open_room(&self, community: &Community, token: &str) -> bool {
        let Some((id, _)) = token.strip_prefix(self.token_prefix.as_str()).and_then(|rest| rest.split_once('.')) else { return false };
        let Ok(channels) = community.store.voice_channels() else { return false };
        channels.iter().filter(|channel| channel.voice.is_some() && !channel.closed && !community.channel_off(channel)).any(|channel| self.token_for(id, &channel.id) == token)
    }
}

impl Rooms {
    /// Whether anyone is in a room, or holds a live connection.
    pub fn occupied(&self) -> bool {
        let inner = self.lock();
        !inner.live.is_empty() || inner.rooms.values().any(|room| !room.participants.is_empty())
    }

    /// The seconds since time in voice was last counted, at most a minute (a host
    /// asleep in between doesn't count); none the first time.
    pub fn uncounted(&self, now: i64) -> i64 {
        let mut inner = self.lock();
        let last = std::mem::replace(&mut inner.counted, now);
        if last == 0 { 0 } else { (now - last).clamp(0, 60) }
    }

    /// Who is in each room now: the members' DIDs, each once, by channel.
    pub fn in_rooms(&self) -> HashMap<String, Vec<String>> {
        let inner = self.lock();
        inner
            .rooms
            .iter()
            .map(|(channel, room)| {
                let mut dids: Vec<String> = room.participants.values().map(|p| p.did.clone()).collect();
                dids.dedup();
                dids.sort();
                dids.dedup();
                (channel.clone(), dids)
            })
            .filter(|(_, dids)| !dids.is_empty())
            .collect()
    }

    /// Rooms whose participants' tokens start with `prefix`.
    pub fn with_token_prefix(prefix: &str) -> Self {
        Self { token_prefix: prefix.to_string(), ..Self::default() }
    }

    /// Participant ids and tokens made with `secret`, which outlives a restart (one
    /// drawn from the community's own key): see [`Rooms::secret`].
    pub fn with_secret(mut self, secret: [u8; 32]) -> Self {
        self.secret = secret;
        self
    }

    /// As if started at `at` (tests of [`RESTART_GRACE`]).
    pub fn started_at(mut self, at: i64) -> Self {
        self.started = at;
        self
    }
}

/// The secret participant ids and tokens are made with, from the community's own
/// signing key: the same wherever and whenever it runs.
pub fn secret_from(signing_seed: &[u8; 32]) -> [u8; 32] {
    use hmac::Mac as _;
    let mut mac = Mac::new_from_slice(signing_seed).expect("any key length");
    mac.update(b"community-voice/1.0 participants");
    mac.finalize().into_bytes().into()
}

/// What [`Rooms::grant`] answers.
#[derive(Debug, PartialEq)]
pub enum Grant {
    /// What the session may do.
    May(Value),
    /// Nothing: refuse it.
    Refused,
    /// Not known yet: the server has just started and its participant hasn't
    /// joined again yet. The forwarding service asks again.
    NotYet,
}

/// What handling a message came to.
#[derive(Debug, Default)]
pub struct VoiceOutcome {
    pub reply: Option<Value>,
    /// Messages for members, a DID each: over their live connection if they hold
    /// one, through DIDComm otherwise.
    pub notices: Vec<(String, Value)>,
    /// Messages for live connections only (presence).
    pub live: Vec<(u64, Value)>,
    /// Whether something was posted (an invitation for someone who won't be rung).
    pub posted: bool,
}

impl VoiceOutcome {
    fn reply(reply: Value) -> Self {
        Self { reply: Some(reply), ..Self::default() }
    }
}

fn reply_to(message: &Value, message_type: &str, body: Value) -> Value {
    let mut reply = json!({ "type": message_type, "body": body });
    if let Some(thid) = message["thid"].as_str().or(message["id"].as_str()) {
        reply["thid"] = json!(thid);
    }
    reply
}

fn refuse(message: &Value, code: &str, comment: &str) -> anyhow::Result<VoiceOutcome> {
    Ok(VoiceOutcome::reply(problem(message, code, comment)))
}

fn random_id(bytes: usize) -> String {
    let mut out = String::new();
    while out.len() < bytes * 2 {
        out.push_str(&uuid::Uuid::new_v4().simple().to_string());
    }
    out.truncate(bytes * 2);
    out
}

/// Whether `did` may do `field` (`speak`, `video`, `screen`) in the voice
/// channel: the channel's permission (`speak`, or `video` for either kind of
/// picture), held to the channel's own setting, `admins` meaning those who are
/// admins in older terms.
fn may(community: &Community, did: &str, channel: &crate::store::Channel, field: &str) -> bool {
    let check = || -> anyhow::Result<bool> {
        let powers = community.powers(did)?;
        let permission = if field == "speak" { "speak" } else { "video" };
        let setting = channel.voice.as_ref().and_then(|voice| voice[field].as_str().map(str::to_string));
        let timed_out = field == "speak" && community.timed_out(did, crate::gates::now())?;
        Ok(!timed_out && community.channel_permissions(did, &powers, channel)?.contains(permission) && (setting.as_deref() != Some("admins") || powers.all()))
    };
    check().unwrap_or(false)
}

/// The room's path at the forwarding service: the community's DID hashed, so
/// that it names no DID, and the channel.
pub fn room_path(community_did: &str, channel: &str) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(community_did.as_bytes());
    let short: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
    format!("c/{short}/{channel}")
}

impl Rooms {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// A live connection opened by `did`; returns its number.
    pub fn open_live(&self, id: u64, did: &str) {
        self.lock().live.insert(id, Live { did: did.to_string(), watching: false, devices: HashSet::new() });
    }

    /// The live connections `did` holds.
    pub fn live_of(&self, did: &str) -> Vec<u64> {
        self.lock().live.iter().filter(|(_, live)| live.did == did).map(|(id, _)| *id).collect()
    }

    /// A live connection closed. Whoever joined over it is moved to another live
    /// connection their device has spoken over, if one is open; otherwise they stay
    /// [`LIVE_GRACE`] for it to come back (`join` again), and are taken out by
    /// [`Rooms::sweep`] after. The same for a participant of its holder that joined
    /// otherwise, if the holder holds no other. Nobody has left yet, but those kept
    /// are `away` meanwhile: the rooms they are in are returned, for their presence.
    pub fn close_live(&self, id: u64, now: i64) -> Vec<String> {
        let mut inner = self.lock();
        let Some(live) = inner.live.remove(&id) else { return Vec::new() };
        let holds_another = inner.live.values().any(|other| other.did == live.did);
        // Each device's other open connection: its newest, where it has several.
        let mut others: Vec<(u64, &Live)> = inner.live.iter().filter(|(_, other)| other.did == live.did).map(|(id, other)| (*id, other)).collect();
        others.sort_by_key(|(id, _)| *id);
        let moved_to: HashMap<String, u64> = others.iter().flat_map(|(id, other)| other.devices.iter().map(move |device| (device.clone(), *id))).collect();
        let Inner { rooms, .. } = &mut *inner;
        let mut away = Vec::new();
        for (channel, room) in rooms.iter_mut() {
            for p in room.participants.values_mut() {
                let joined_otherwise = p.live.is_none() && p.orphaned.is_none() && p.did == live.did && !holds_another;
                if p.live != Some(id) && !joined_otherwise {
                    continue;
                }
                match moved_to.get(&p.device) {
                    Some(other) if p.live == Some(id) => p.live = Some(*other),
                    _ => {
                        p.live = None;
                        p.orphaned = Some(now);
                        if !away.contains(channel) {
                            away.push(channel.clone());
                        }
                    }
                }
            }
        }
        away
    }

    /// `channel`'s presence, for every live connection watching that may see it.
    pub fn presence_now(&self, community: &Community, channel: &str) -> Vec<(u64, Value)> {
        self.presence_for_watchers(community, channel)
    }

    /// Who is in `channel`, as `presence` says them.
    fn participants_body(&self, community: &Community, inner: &Inner, channel: &str) -> Vec<Value> {
        let Some(room) = inner.rooms.get(channel) else { return Vec::new() };
        let stage = community.store.channel(channel).ok().flatten().is_some_and(|held| is_stage(&held));
        room.participants
            .values()
            .map(|p| {
                let did = &p.did;
                let mut entry = json!({
                    "did": did,
                    "participant": p.id,
                    "muted": p.muted,
                    "deafened": p.deafened,
                    "server_muted": p.server_muted,
                    "sharing": { "camera": p.sharing.camera, "screen": p.sharing.screen, "avatar": p.sharing.avatar },
                });
                // What they are shown as here, as members lists them: their nickname here first.
                let nickname = community.store.member_here(did).ok().flatten().and_then(|here| here.nickname);
                if let Some(name) = nickname.or_else(|| community.store.member(did).ok().flatten().and_then(|m| m.name)) {
                    entry["name"] = json!(name);
                }
                if !p.room_key.is_empty() {
                    entry["room_key"] = json!(p.room_key);
                }
                if let Some((to, _)) = &p.moving_to {
                    entry["moving_to"] = json!(to);
                }
                if stage {
                    entry["speaker"] = json!(p.speaker);
                    if let Some(at) = p.hand {
                        entry["hand"] = json!(at);
                    }
                }
                if !p.watching.is_empty() {
                    entry["watching"] = json!(p.watching);
                }
                // Who isn't fully there, for anyone shown the room (community-voice/1.0).
                if !p.link.is_empty() {
                    entry["link"] = json!(p.link);
                }
                if !p.unheard.is_empty() {
                    entry["unheard"] = json!(p.unheard);
                }
                if !p.network.is_empty() {
                    entry["network"] = json!(p.network);
                }
                if p.orphaned.is_some() {
                    entry["away"] = json!(true);
                }
                entry
            })
            .collect()
    }

    /// `presence` for `channel`, for every live connection that watches.
    fn presence_for_watchers(&self, community: &Community, channel: &str) -> Vec<(u64, Value)> {
        let inner = self.lock();
        let body = json!({ "channels": [{ "channel": channel, "participants": self.participants_body(community, &inner, channel) }] });
        // Not to anyone who may not see the channel.
        inner.live.iter().filter(|(_, live)| live.watching && community.sees_id(&live.did, channel).unwrap_or(false)).map(|(id, _)| (*id, json!({ "type": PRESENCE, "body": body.clone() }))).collect()
    }

    /// Empties every room whose channel `off` names: a kind of channel its host has
    /// just turned off (`disabled_channel_kinds`). Each one's presence says why
    /// (`ended`), so that the apps in it leave and say so, rather than lose the
    /// room without a word when the forwarding service next asks. Returns the
    /// presence to send.
    pub fn end_rooms(&self, community: &Community, off: impl Fn(&crate::store::Channel) -> bool, reason: &str) -> Vec<(u64, Value)> {
        let ended: Vec<String> = {
            let mut inner = self.lock();
            let mut ended = Vec::new();
            for (channel, room) in inner.rooms.iter_mut() {
                if room.participants.is_empty() || !community.store.channel(channel).ok().flatten().is_some_and(|held| off(&held)) {
                    continue;
                }
                room.participants.clear();
                ended.push(channel.clone());
            }
            ended
        };
        ended
            .iter()
            .flat_map(|channel| {
                self.presence_for_watchers(community, channel).into_iter().map(|(id, mut presence)| {
                    presence["body"]["channels"][0]["ended"] = json!(reason);
                    (id, presence)
                })
            })
            .collect()
    }

    /// Those who have said nothing for too long, taken out. Returns the presence
    /// to send.
    pub fn sweep(&self, community: &Community, now: i64) -> Vec<(u64, Value)> {
        let gone: Vec<String> = {
            let mut inner = self.lock();
            let live_dids: Vec<String> = inner.live.values().map(|live| live.did.clone()).collect();
            let live_ids: Vec<u64> = inner.live.keys().copied().collect();
            let mut gone = Vec::new();
            for (channel, room) in inner.rooms.iter_mut() {
                let before = room.participants.len();
                // Someone holding a live connection is still there, whatever they last
                // said: the one they joined over, or any of theirs if they joined otherwise.
                room.participants.retain(|_, p| {
                    // Moved, and not gone where they were moved: out.
                    if p.moving_to.as_ref().is_some_and(|(_, since)| now - since > MOVE_GRACE) {
                        return false;
                    }
                    // Its connection closed, and its device hasn't come back on another.
                    if let Some(since) = p.orphaned {
                        return now - since <= LIVE_GRACE;
                    }
                    now - p.seen <= SILENT_FOR
                        || match p.live {
                            Some(live) => live_ids.contains(&live),
                            None => live_dids.contains(&p.did),
                        }
                });
                if room.participants.len() != before {
                    gone.push(channel.clone());
                }
            }
            gone
        };
        gone.iter().flat_map(|channel| self.presence_for_watchers(community, channel)).collect()
    }

    /// The forwarding service's question (moq-auth's auth contract): what the
    /// session holding `token` may do; refused for a token of no one in a room,
    /// unless the server has only just started and it may be of someone joining
    /// again ([`RESTART_GRACE`]).
    pub fn grant(&self, community: &Community, community_did: &str, token: &str, now: i64) -> Grant {
        if let Some(may) = self.grant_held(community, community_did, token, now) {
            return Grant::May(may);
        }
        let mut inner = self.lock();
        if now - self.started > RESTART_GRACE {
            inner.issued = HashSet::new();
            return Grant::Refused;
        }
        let given_out_since = token.strip_prefix(self.token_prefix.as_str()).and_then(|rest| rest.split_once('.')).is_some_and(|(id, _)| inner.issued.contains(id));
        drop(inner);
        if !given_out_since && self.token_of_an_open_room(community, token) { Grant::NotYet } else { Grant::Refused }
    }

    fn grant_held(&self, community: &Community, community_did: &str, token: &str, now: i64) -> Option<Value> {
        let inner = self.lock();
        for (channel, room) in &inner.rooms {
            let Some(p) = room.participants.values().find(|p| p.token == token) else { continue };
            let did = &p.did;
            let held = community.store.channel(channel).ok().flatten().filter(|held| held.voice.is_some())?;
            community.store.member(did).ok().flatten()?;
            let path = room_path(community_did, channel);
            let mut publish = vec![format!("{path}/{}/position", p.id)];
            if may_send_voice(community, p, &held) {
                publish.push(format!("{path}/{}/mic", p.id));
            }
            if shows(community, p, &held, "video") {
                publish.push(format!("{path}/{}/camera", p.id));
                publish.push(format!("{path}/{}/avatar", p.id));
            }
            if shows(community, p, &held, "screen") {
                publish.push(format!("{path}/{}/screen", p.id));
            }
            // A grant that is revalidated has to say when it runs out (moq-auth):
            // well after the next asking, so a slow answer doesn't cut anyone off.
            return Some(json!({ "publish": publish, "subscribe": [format!("{path}/**")], "revalidate": REVALIDATE_SECONDS, "expires": now + GRANT_SECONDS }));
        }
        None
    }

    /// Acts on one message of this protocol from `member`, which came over the
    /// live connection `live` if it did.
    pub fn handle(&self, community: &Community, community_did: &str, member: &Member, message: &Value, live: Option<u64>, now: i64) -> anyhow::Result<VoiceOutcome> {
        let Some(voice) = &community.voice else {
            return refuse(message, "e.p.msg.unsupported", "This server has no voice channels.");
        };
        let body = &message["body"];
        let message_type = message["type"].as_str().unwrap_or_default();
        let sender = member.did.as_str();
        // Which of the sender's participants a request means (several devices of
        // one member; community-voice/1.0).
        let named = body["participant"].as_str();
        // Anything said from inside a room says they are still there.
        // Said over a live connection, by the participant it names (or the member's
        // only one there), it is that device's connection now: where it is moved
        // if the one it joined over closes, and why it isn't taken out meanwhile.
        if let Some(channel) = body["channel"].as_str() {
            let mut inner = self.lock();
            let Inner { rooms, live: lives, .. } = &mut *inner;
            if let Some(room) = rooms.get_mut(channel) {
                let only_one = room.participants.values().filter(|p| p.did == sender).count() == 1;
                if let Some(id) = room.of(sender, named) {
                    if let Some(p) = room.participants.get_mut(&id) {
                        p.seen = now;
                        // (A `join` says which device it is, and sees to its own.)
                        if let Some(entry) = live.filter(|_| message_type != JOIN).and_then(|live| lives.get_mut(&live)) {
                            entry.devices.insert(p.device.clone());
                            if named.is_some() || only_one {
                                p.live = live;
                                p.orphaned = None;
                            }
                        }
                    }
                }
            }
        }
        let voice_channel = |id: &str| -> anyhow::Result<Option<(crate::store::Channel, Value)>> {
            // (One they may not see is no voice channel to them.)
            Ok(community.channel_for(sender, id)?.and_then(|channel| channel.voice.clone().map(|settings| (channel, settings))))
        };

        match message_type {
            WATCH_PRESENCE => {
                let Some(live) = live else {
                    return refuse(message, "e.p.req.live-only", "Presence is sent only over a live connection: open a WebSocket to the server.");
                };
                let stop = body["stop"] == true;
                let mut inner = self.lock();
                if let Some(entry) = inner.live.get_mut(&live) {
                    entry.watching = !stop;
                }
                if stop {
                    return Ok(VoiceOutcome::default());
                }
                let channels: Vec<Value> = community
                    .store
                    .voice_channels()?
                    .iter()
                    .filter(|channel| channel.voice.is_some() && !channel.closed)
                    .filter(|channel| community.sees_id(sender, &channel.id).unwrap_or(false))
                    .map(|channel| json!({ "channel": channel.id, "participants": self.participants_body(community, &inner, &channel.id) }))
                    .collect();
                Ok(VoiceOutcome::reply(reply_to(message, PRESENCE, json!({ "channels": channels }))))
            }

            JOIN => {
                let channel_id = body["channel"].as_str().unwrap_or_default();
                let Some((channel, settings)) = voice_channel(channel_id)? else {
                    return refuse(message, "e.p.msg.unknown-channel", "There is no such voice channel.");
                };
                if channel.closed {
                    return refuse(message, "e.p.msg.closed", "That voice channel is closed.");
                }
                if community.channel_off(&channel) {
                    return refuse(message, "e.p.msg.kind-off", "Voice was turned off for this Storm.");
                }
                if community.rules_owed_by(sender)? {
                    return refuse(message, "e.p.msg.rules-not-accepted", "Accept this Storm's rules first.");
                }
                // Moved here by a moderator (`moderate`'s `move_to`): let in, as on Discord,
                // whatever its limit and Connect.
                let inner_moved_here = {
                    let device = body["device"].as_str().unwrap_or_default();
                    self.lock().rooms.values().flat_map(|room| room.participants.values()).any(|p| p.did == sender && p.device == device && p.moving_to.as_ref().is_some_and(|(to, _)| *to == channel.id))
                };
                if !inner_moved_here && !community.may_in(sender, &channel, "connect")? {
                    return refuse(message, "e.p.trust.not-authorized", "You can't join this voice channel.");
                }
                let transport = settings["transport"].as_str().map(str::to_string).or_else(|| community.voice_defaults().ok().flatten().and_then(|v| v["transport"].as_str().map(str::to_string))).unwrap_or_else(|| "moq".into());
                if transport != "moq" {
                    return refuse(message, "e.p.msg.unsupported", "This server doesn't forward that transport yet.");
                }
                let device = body["device"].as_str().unwrap_or_default().to_string();
                let room_key = body["room_key"].as_str().filter(|key| key.starts_with("did:key:") && key.len() <= 256).unwrap_or_default().to_string();
                // The participant this device was in this room, to be again (joining
                // again after its live connection, or the server, went): taken if this
                // community made it for this device here and nobody else is it now.
                let again = body["participant"].as_str().filter(|id| self.participant_is_theirs(id, &channel.id, sender, &device)).map(str::to_string);
                let mut left = Vec::new();
                let participant = {
                    let mut inner = self.lock();
                    if let Some(entry) = live.and_then(|live| inner.live.get_mut(&live)) {
                        entry.devices.insert(device.clone());
                    }
                    let room = inner.rooms.entry(channel.id.clone()).or_default();
                    // "Move here": the member's other devices are taken out first.
                    if body["replace"] == true {
                        room.participants.retain(|_, p| p.did != sender || p.device == device);
                    }
                    let held = room.participants.values().find(|p| p.did == sender && p.device == device).map(|p| p.id.clone());
                    // (Someone a moderator moved here comes in whatever the limit, as on Discord.)
                    let moved_here = inner_moved_here;
                    let again = again.filter(|id| !room.participants.contains_key(id));
                    let full = !moved_here && settings["limit"].as_i64().is_some_and(|limit| held.is_none() && room.participants.len() as i64 >= limit);
                    if full {
                        drop(inner);
                        return refuse(message, "e.p.req.room-full", "That voice channel is full.");
                    }
                    let participant = match held.and_then(|id| room.participants.get_mut(&id)) {
                        Some(p) => {
                            p.seen = now;
                            if live.is_some() {
                                p.live = live;
                            }
                            // Back before its grace ran out.
                            p.orphaned = None;
                            if !room_key.is_empty() {
                                p.room_key = room_key.clone();
                            }
                            p.clone()
                        }
                        None => {
                            let id = again.unwrap_or_else(|| self.new_participant_id(&channel.id, sender, &device));
                            let p = Participant {
                                token: self.token_for(&id, &channel.id),
                                id,
                                did: sender.to_string(),
                                device: device.clone(),
                                room_key: room_key.clone(),
                                live,
                                orphaned: None,
                                muted: false,
                                deafened: false,
                                server_muted: false,
                                sharing: Sharing::default(),
                                seen: now,
                                moving_to: None,
                                // On a stage everyone comes in listening.
                                speaker: false,
                                hand: None,
                                watching: Vec::new(),
                                link: String::new(),
                                unheard: Vec::new(),
                                network: String::new(),
                                key_asked: BTreeMap::new(),
                            };
                            room.participants.insert(p.id.clone(), p.clone());
                            p
                        }
                    };
                    if now - self.started <= RESTART_GRACE {
                        inner.issued.insert(participant.id.clone());
                    }
                    // One room per community, for each device: joining this one leaves any other.
                    for (other_id, other) in inner.rooms.iter_mut() {
                        let before = other.participants.len();
                        if other_id != &channel.id {
                            other.participants.retain(|_, p| p.did != sender || p.device != device);
                        }
                        if other.participants.len() != before {
                            left.push(other_id.clone());
                        }
                    }
                    participant
                };
                let inner = self.lock();
                // Everyone else, the member's other devices included: each has a key of its own.
                let participants: Vec<Value> = self.participants_body(community, &inner, &channel.id).into_iter().filter(|p| p["participant"] != participant.id.as_str()).collect();
                drop(inner);
                let mut transport_body = json!({ "kind": "moq", "url": voice.relay_url, "path": room_path(community_did, &channel.id), "token": participant.token });
                if let Some(fingerprint) = &voice.relay_fingerprint {
                    transport_body["fingerprint"] = json!(fingerprint);
                }
                let mut joined = json!({
                    "channel": channel.id,
                    "participant": participant.id,
                    "transport": transport_body,
                    "may": { "speak": heard(community, &participant, &channel), "video": shows(community, &participant, &channel, "video"), "screen": shows(community, &participant, &channel, "screen") },
                    "participants": participants,
                });
                // On a stage: the voice is the relay's to forward from the start, so
                // one asked up to speak turns their microphone on where they are.
                if is_stage(&channel) {
                    joined["stage_mic"] = json!("held");
                }
                let mut outcome = VoiceOutcome::reply(reply_to(message, JOINED, joined));
                outcome.live.extend(self.presence_for_watchers(community, &channel.id));
                for channel in left {
                    outcome.live.extend(self.presence_for_watchers(community, &channel));
                }
                Ok(outcome)
            }

            LEAVE => {
                let channel = body["channel"].as_str().unwrap_or_default();
                let removed = self.lock().rooms.get_mut(channel).is_some_and(|room| {
                    let before = room.participants.len();
                    room.participants.retain(|id, p| p.did != sender || named.is_some_and(|named| named != id));
                    room.participants.len() != before
                });
                let mut outcome = VoiceOutcome::default();
                if removed {
                    outcome.live = self.presence_for_watchers(community, channel);
                }
                Ok(outcome)
            }

            STATE => {
                let channel = body["channel"].as_str().unwrap_or_default();
                let Some((held, _)) = voice_channel(channel)? else {
                    return refuse(message, "e.p.msg.unknown-channel", "There is no such voice channel.");
                };
                let sharing = Sharing {
                    camera: body["sharing"]["camera"] == true,
                    screen: body["sharing"]["screen"] == true,
                    avatar: body["sharing"]["avatar"] == true,
                };
                let stage = is_stage(&held);
                let changed = {
                    let mut inner = self.lock();
                    let Some(p) = inner.rooms.get_mut(channel).and_then(|room| room.of(sender, named).and_then(|id| room.participants.get_mut(&id))) else {
                        drop(inner);
                        return refuse(message, "e.p.msg.not-in-room", "You aren't in that voice channel.");
                    };
                    if ((sharing.camera || sharing.avatar) && !shows(community, p, &held, "video")) || (sharing.screen && !shows(community, p, &held, "screen")) {
                        drop(inner);
                        return refuse(message, "e.p.trust.not-authorized", "You may not share that here.");
                    }
                    let muted = body["muted"] == true;
                    let deafened = body["deafened"] == true;
                    // A hand raised to speak, on a stage, by someone listening.
                    let hand = match body.get("hand").and_then(Value::as_bool) {
                        Some(true) if stage && !p.speaker => p.hand.or(Some(now)),
                        Some(_) => None,
                        None => p.hand,
                    };
                    // What they watch, where they say (an app from before says nothing: as it was).
                    let watching = body.get("watching").and_then(watching_from).unwrap_or_else(|| p.watching.clone());
                    let link = one_of(&body["link"], &["connecting", "connected", "reconnecting"]).unwrap_or_else(|| p.link.clone());
                    let unheard = body.get("unheard").and_then(unheard_from).unwrap_or_else(|| p.unheard.clone());
                    let network = one_of(&body["network"], &["good", "poor"]).unwrap_or_else(|| p.network.clone());
                    let changed = p.muted != muted
                        || p.deafened != deafened
                        || p.sharing != sharing
                        || p.hand != hand
                        || p.watching != watching
                        || p.link != link
                        || p.unheard != unheard
                        || p.network != network;
                    p.link = link;
                    p.unheard = unheard;
                    p.network = network;
                    p.muted = muted;
                    p.deafened = deafened;
                    p.sharing = sharing;
                    p.hand = hand;
                    p.watching = watching;
                    changed
                };
                let mut outcome = VoiceOutcome::default();
                if changed {
                    outcome.live = self.presence_for_watchers(community, channel);
                }
                Ok(outcome)
            }

            KEYS => {
                let channel = body["channel"].as_str().unwrap_or_default();
                let inner = self.lock();
                let Some(room) = inner.rooms.get(channel) else {
                    drop(inner);
                    return refuse(message, "e.p.msg.not-in-room", "You aren't in that voice channel.");
                };
                let Some(from) = room.of(sender, named) else {
                    drop(inner);
                    return refuse(message, "e.p.msg.not-in-room", "You aren't in that voice channel.");
                };
                let mut outcome = VoiceOutcome::default();
                for entry in body["keys"].as_array().into_iter().flatten() {
                    let Some(to) = entry["to"].as_str() else { continue };
                    // Only to someone else in the room (another device of the sender's
                    // is), and passed on as it is: the server can't open it. `to` goes
                    // along, for a member in the room from several devices.
                    if let Some(p) = room.participants.get(to).filter(|p| p.id != from) {
                        outcome.notices.push((
                            p.did.clone(),
                            json!({ "type": KEYS, "id": uuid::Uuid::new_v4().to_string(), "body": { "channel": channel, "from": from, "to": to, "kid": entry["kid"], "jwe": entry["jwe"] } }),
                        ));
                    }
                }
                Ok(outcome)
            }

            // Passed on to each named, at most once in KEY_ASK_SECONDS from one asker
            // to one other: each answers with `keys`, as it gives a key to anyone.
            KEY_REQUEST => {
                let channel = body["channel"].as_str().unwrap_or_default();
                let mut inner = self.lock();
                let Some(room) = inner.rooms.get_mut(channel) else {
                    drop(inner);
                    return refuse(message, "e.p.msg.not-in-room", "You aren't in that voice channel.");
                };
                let Some(from) = room.of(sender, named) else {
                    drop(inner);
                    return refuse(message, "e.p.msg.not-in-room", "You aren't in that voice channel.");
                };
                let mut asked = Vec::new();
                for of in body["of"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                    if of != from && !asked.iter().any(|(id, _)| id == of) {
                        if let Some(p) = room.participants.get(of) {
                            asked.push((p.id.clone(), p.did.clone()));
                        }
                    }
                }
                let asker = room.participants.get_mut(&from).expect("the asker is in the room");
                asker.key_asked.retain(|_, at| now - *at < KEY_ASK_SECONDS);
                let mut outcome = VoiceOutcome::default();
                for (id, did) in asked {
                    if asker.key_asked.contains_key(&id) {
                        continue;
                    }
                    asker.key_asked.insert(id.clone(), now);
                    outcome.notices.push((
                        did,
                        json!({ "type": KEY_REQUEST, "id": uuid::Uuid::new_v4().to_string(), "body": { "channel": channel, "from": from, "to": id } }),
                    ));
                }
                Ok(outcome)
            }

            // Passed on as it is, sealed with the sharer's own frame key: the server
            // can't open it, as it can't the screen's frames.
            STILL => {
                let channel = body["channel"].as_str().unwrap_or_default();
                let picture = body["picture"].as_str().unwrap_or_default();
                if picture.is_empty() || picture.len() > MOST_STILL_CHARS {
                    return refuse(message, "e.p.msg.invalid", "A still is a small picture.");
                }
                let inner = self.lock();
                let Some(room) = inner.rooms.get(channel) else {
                    drop(inner);
                    return refuse(message, "e.p.msg.not-in-room", "You aren't in that voice channel.");
                };
                let Some(from) = room.of(sender, named).filter(|id| room.participants.get(id).is_some_and(|p| p.sharing.screen)) else {
                    drop(inner);
                    return refuse(message, "e.p.msg.not-sharing", "Only a screen being shared has a still.");
                };
                let mut outcome = VoiceOutcome::default();
                for p in room.participants.values().filter(|p| p.id != from) {
                    outcome.notices.push((
                        p.did.clone(),
                        json!({ "type": STILL, "id": uuid::Uuid::new_v4().to_string(), "body": { "channel": channel, "from": from, "to": p.id, "picture": picture } }),
                    ));
                }
                Ok(outcome)
            }

            INVITE => {
                let channel_id = body["channel"].as_str().unwrap_or_default();
                let Some((channel, _)) = voice_channel(channel_id)? else {
                    return refuse(message, "e.p.msg.unknown-channel", "There is no such voice channel.");
                };
                let in_room = self.lock().rooms.get(channel_id).map(|room| (room.holds(sender), room.participants.len()));
                let Some((true, count)) = in_room else {
                    return refuse(message, "e.p.trust.not-authorized", "Invite people from inside the voice channel.");
                };
                let invitees: Vec<&str> = body["to"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                if invitees.len() > MAX_INVITEES {
                    return refuse(message, "e.p.msg.too-many", "Ten at a time, at most.");
                }
                let mut outcome = VoiceOutcome::default();
                let mut not_rung = Vec::new();
                for did in invitees {
                    if did == sender || community.store.member(did)?.is_none() || !community.sees_id(did, &channel.id)? {
                        continue;
                    }
                    if community.store.voice_rings(did)? {
                        let mut from = json!({ "did": sender });
                        if let Some(name) = &member.name {
                            from["name"] = json!(name);
                        }
                        outcome.notices.push((
                            did.to_string(),
                            json!({ "type": RING, "id": uuid::Uuid::new_v4().to_string(), "body": { "channel": channel.id, "from": from, "participants": count, "expires_at": now + RING_SECONDS } }),
                        ));
                    } else {
                        not_rung.push(did.to_string());
                    }
                }
                if !not_rung.is_empty() {
                    if let Some(text) = community.invitations_channel()? {
                        community.post_voice_invite(&text, member, &channel, &not_rung, now)?;
                        outcome.posted = true;
                    }
                }
                Ok(outcome)
            }

            SET_PREFERENCES => {
                if let Some(ring) = body["ring"].as_bool() {
                    community.store.set_voice_rings(sender, ring)?;
                }
                Ok(VoiceOutcome::reply(reply_to(message, PREFERENCES, json!({ "ring": community.store.voice_rings(sender)? }))))
            }

            MODERATE => {
                let channel = body["channel"].as_str().unwrap_or_default();
                let participant = body["participant"].as_str().unwrap_or_default();
                let Some((held, _)) = voice_channel(channel)? else {
                    return refuse(message, "e.p.msg.unknown-channel", "There is no such voice channel.");
                };
                let target = self.lock().rooms.get(channel).and_then(|room| room.participants.get(participant)).map(|p| p.did.clone());
                // On a stage, a speaker may go back to the audience by themselves.
                let stepping_down = body["speak"] == false && target.as_deref() == Some(sender) && body.get("mute").is_none() && body.get("move_to").is_none() && body["remove"] != true;
                if !stepping_down && !community.may_in(sender, &held, "moderate_voice")? {
                    return refuse(message, "e.p.trust.not-authorized", "Moderating a voice channel takes Mute and remove people in voice channels.");
                }
                if body.get("speak").is_some() && !is_stage(&held) {
                    return refuse(message, "e.p.msg.not-a-stage", "Only a stage has speakers.");
                }
                if let Some(target) = target.clone().filter(|target| target != sender) {
                    if !community.outranks(&community.powers(sender)?, &target)? {
                        return refuse(message, "e.p.trust.not-authorized", "You can only moderate someone ranked below you.");
                    }
                }
                // Moved to another voice channel: one the mover moderates too, and the
                // one moved sees.
                let move_to = match body["move_to"].as_str() {
                    None => None,
                    Some(to) => {
                        let Some((there, _)) = voice_channel(to)? else {
                            return refuse(message, "e.p.msg.unknown-channel", "There is no such voice channel to move them to.");
                        };
                        if there.closed || there.id == channel {
                            return refuse(message, "e.p.msg.unknown-channel", "That isn't another open voice channel.");
                        }
                        if !community.may_in(sender, &there, "moderate_voice")? {
                            return refuse(message, "e.p.trust.not-authorized", "Moving someone takes Mute and remove people in voice channels in both channels.");
                        }
                        if let Some(target) = &target {
                            if !community.sees_id(target, &there.id)? {
                                return refuse(message, "e.p.trust.not-authorized", "They can't see that voice channel.");
                            }
                        }
                        Some(there.id)
                    }
                };
                let found = {
                    let mut inner = self.lock();
                    let Some(room) = inner.rooms.get_mut(channel) else {
                        drop(inner);
                        return refuse(message, "e.p.msg.not-in-room", "Nobody is in that voice channel.");
                    };
                    if let Some(to) = &move_to {
                        match room.participants.get_mut(participant) {
                            Some(p) => {
                                p.moving_to = Some((to.clone(), now));
                                true
                            }
                            None => false,
                        }
                    } else if body["remove"] == true {
                        room.participants.remove(participant).is_some()
                    } else if let Some(p) = room.participants.get_mut(participant) {
                        if let Some(mute) = body["mute"].as_bool() {
                            p.server_muted = mute;
                        }
                        // Asked up to speak, or back to the audience: either way the hand is down.
                        if let Some(speak) = body["speak"].as_bool() {
                            p.speaker = speak;
                            p.hand = None;
                        }
                        true
                    } else {
                        false
                    }
                };
                if !found {
                    return refuse(message, "e.p.msg.not-in-room", "They aren't in that voice channel.");
                }
                let mut presence = self.presence_for_watchers(community, channel);
                // Taken out by a moderator, said so: its app tells the person, rather
                // than take it for a connection that dropped and join again.
                if body["remove"] == true && move_to.is_none() {
                    for (_, said) in &mut presence {
                        said["body"]["channels"][0]["removed"] = json!([participant]);
                    }
                }
                Ok(VoiceOutcome { live: presence, ..VoiceOutcome::default() })
            }

            _ => refuse(message, "e.p.msg.unsupported", "This server doesn't know that message."),
        }
    }
}
