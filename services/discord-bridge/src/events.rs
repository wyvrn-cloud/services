//! Events, both ways: a linked community's (community/1.0's "Events") and its
//! Discord server's scheduled events (Discord's Guild Scheduled Event API).
//!
//! - **From Wyvrn**: each `event` the community sends (made, changed, cancelled)
//!   is made, changed or cancelled on Discord. A Wyvrn event in a voice channel is
//!   one in the Discord voice channel that matches it; on a stage, or anywhere
//!   else, it is one "somewhere else" (Discord's external), so the bot needs no
//!   stage powers. A repeat Discord can say the same way is Discord's repeat; any
//!   other is only its next occurrence there, a new Discord event made for each
//!   as the last ends ([`Mode::Next`]).
//! - **From Discord**: an event made there by anyone but the bot is made in the
//!   community (the bot its organizer), and what is changed there after is
//!   changed here; one cancelled before it starts, or deleted, is cancelled.
//!   A repeating one's times changed there (not Discord moving it on to its
//!   next occurrence) change the Wyvrn event's, and its rule with them.
//!   Discord cancels a voice event nobody started by itself, a while after its
//!   start: that isn't carried over, but a repeating one is made there again
//!   from its next occurrence, so that it doesn't stop showing on Discord.
//! - **Every few minutes** ([`Bridge::events_tick`]) each side's events are looked
//!   at for one the other lacks (made before the link, or while the bridge was
//!   down), and a [`Mode::Next`] event moves on to its next occurrence.
//!
//! A change the bridge makes isn't sent back: the community tells everyone but
//! whoever changed it, and a Discord event whose fields are as the bridge last
//! saw them ([`fingerprint`]) is its own change coming back. Going, maybe and
//! can't go stay on each side: Discord says nothing of who is interested.

use base64::Engine;
use chrono::{DateTime, Datelike, Duration, Offset, TimeZone, Utc, Weekday};
use chrono_tz::Tz;
use serde_json::{json, Value};
use wyvrn_service::now;

use crate::bridge::{same_name, Bridge, C};
use crate::store::EventPair;

/// Discord's places for an event, and its statuses.
const VOICE: i64 = 2;
const EXTERNAL: i64 = 3;
const SCHEDULED: i64 = 1;
const ACTIVE: i64 = 2;
const CANCELED: i64 = 4;
/// Discord's voice and stage channels.
const VOICE_CHANNEL: i64 = 2;
const STAGE_CHANNEL: i64 = 13;
/// The longest place Discord takes ("1-100 characters"), and Wyvrn (200).
const MAX_DISCORD_LOCATION: usize = 100;
const MAX_WYVRN_LOCATION: usize = 200;
/// The biggest cover sent to Discord, as a picture's bytes.
const MAX_COVER: u64 = 8 * 1024 * 1024;
/// How often each side is looked at, in seconds.
pub const TICK: u64 = 300;

/// How a Wyvrn event is on Discord.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Once, as it is (or, made on Discord with a repeat Wyvrn can't say, as
    /// Discord moves it on).
    Once,
    /// Repeating, by a rule both say the same way.
    Repeat,
    /// Only the next occurrence, a Discord event of its own for each.
    Next,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Once => "once",
            Mode::Repeat => "repeat",
            Mode::Next => "next",
        }
    }

    pub fn from(text: &str) -> Self {
        match text {
            "repeat" => Mode::Repeat,
            "next" => Mode::Next,
            _ => Mode::Once,
        }
    }
}

fn parse_time(value: &Value) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value.as_str()?).ok().map(|t| t.with_timezone(&Utc))
}

fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// A time as one form, however it was written (Discord writes `+00:00`).
fn same_form(value: &Value) -> Value {
    parse_time(value).map(|t| json!(iso(t))).unwrap_or(Value::Null)
}

fn cut(text: &str, most: usize) -> String {
    let text = text.replace(['\n', '\r'], " ");
    if text.chars().count() <= most {
        return text;
    }
    let mut kept: String = text.chars().take(most - 1).collect();
    kept.push('…');
    kept
}

/// The parts of an RRULE a community's event repeats by.
#[derive(Debug, PartialEq)]
struct Rule {
    freq: String,
    interval: i64,
    /// `COUNT` or `UNTIL`: Discord's repeats can't be given an end.
    bounded: bool,
    by_day: Vec<Weekday>,
}

fn read_rule(text: &str) -> Option<Rule> {
    let mut rule = Rule { freq: String::new(), interval: 1, bounded: false, by_day: Vec::new() };
    for part in text.trim().trim_start_matches("RRULE:").split(';').filter(|p| !p.is_empty()) {
        let (key, value) = part.split_once('=')?;
        match key.to_ascii_uppercase().as_str() {
            "FREQ" => rule.freq = value.to_ascii_uppercase(),
            "INTERVAL" => rule.interval = value.parse().ok()?,
            "COUNT" | "UNTIL" => rule.bounded = true,
            "BYDAY" => {
                for day in value.split(',') {
                    rule.by_day.push(day_of(day)?);
                }
            }
            _ => {}
        }
    }
    (!rule.freq.is_empty()).then_some(rule)
}

fn day_of(code: &str) -> Option<Weekday> {
    Some(match code.to_ascii_uppercase().as_str() {
        "MO" => Weekday::Mon,
        "TU" => Weekday::Tue,
        "WE" => Weekday::Wed,
        "TH" => Weekday::Thu,
        "FR" => Weekday::Fri,
        "SA" => Weekday::Sat,
        "SU" => Weekday::Sun,
        _ => return None,
    })
}

fn code_of(day: Weekday) -> &'static str {
    ["MO", "TU", "WE", "TH", "FR", "SA", "SU"][day.num_days_from_monday() as usize]
}

/// When an event (next) happens: its `next` where it repeats, else its own.
pub fn occurrence(event: &Value) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let next = &event["next"];
    match (parse_time(&next["start"]), parse_time(&next["end"])) {
        (Some(start), Some(end)) => Some((start, end)),
        _ => Some((parse_time(&event["start"])?, parse_time(&event["end"])?)),
    }
}

/// How a Wyvrn event goes on Discord, and Discord's repeat for it if it repeats as
/// Discord can say (its `start` left to the caller). Discord's repeats have no end
/// and no time zone: one in a zone whose clocks change would drift an hour from the
/// Wyvrn event's twice a year, and a day of the week is only the same day in both
/// where the local and UTC days agree. Anything else goes as its next occurrence.
pub fn mode_of(event: &Value) -> (Mode, Option<Value>) {
    let Some(rrule) = event["recurrence"]["rrule"].as_str() else { return (Mode::Once, None) };
    let fits = || -> Option<Value> {
        let rule = read_rule(rrule)?;
        let exdates = event["recurrence"]["exdates"].as_array().is_some_and(|d| !d.is_empty());
        if rule.bounded || exdates {
            return None;
        }
        let zone: Tz = event["timezone"].as_str().unwrap_or("UTC").parse().ok()?;
        let (start, _) = occurrence(event)?;
        let offset = |at: DateTime<Utc>| zone.offset_from_utc_datetime(&at.naive_utc()).fix();
        if offset(start) != offset(start + Duration::days(182)) {
            return None;
        }
        let local_day = start.with_timezone(&zone).weekday();
        if local_day != start.weekday() {
            return None;
        }
        match (rule.freq.as_str(), rule.by_day.as_slice()) {
            ("DAILY", []) if rule.interval == 1 => Some(json!({ "frequency": 3, "interval": 1 })),
            ("WEEKLY", []) => Some(json!({ "frequency": 2, "interval": rule.interval, "by_weekday": [local_day.num_days_from_monday()] })),
            ("WEEKLY", [day]) if *day == local_day => Some(json!({ "frequency": 2, "interval": rule.interval, "by_weekday": [day.num_days_from_monday()] })),
            _ => None,
        }
    };
    match fits() {
        Some(rule) => (Mode::Repeat, Some(rule)),
        None => (Mode::Next, None),
    }
}

/// A Discord event's repeat as a Wyvrn RRULE, where Wyvrn can say it the same way
/// (counted in UTC, which is what Discord gives): every day, or every N weeks on
/// the day it starts.
pub fn wyvrn_rule(event: &Value) -> Option<String> {
    let rule = &event["recurrence_rule"];
    if !rule.is_object() {
        return None;
    }
    let start = parse_time(&event["scheduled_start_time"])?;
    let interval = rule["interval"].as_i64().unwrap_or(1);
    let days: Vec<i64> = rule["by_weekday"].as_array().map(|d| d.iter().filter_map(Value::as_i64).collect()).unwrap_or_default();
    let others = ["by_n_weekday", "by_month", "by_month_day"].iter().any(|k| rule[*k].as_array().is_some_and(|a| !a.is_empty()));
    if others {
        return None;
    }
    match (rule["frequency"].as_i64()?, days.as_slice()) {
        (3, []) if interval == 1 => Some("FREQ=DAILY".into()),
        (2, [day]) if *day == start.weekday().num_days_from_monday() as i64 => {
            let every = if interval > 1 { format!(";INTERVAL={interval}") } else { String::new() };
            Some(format!("FREQ=WEEKLY{every};BYDAY={}", code_of(start.weekday())))
        }
        _ => None,
    }
}

/// Where a Wyvrn event is, on Discord.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// A voice channel there.
    Voice(String),
    /// Somewhere else, in words.
    External(String),
}

/// A Wyvrn event as Discord's scheduled event, at `(start, end)`, with `repeat`
/// (its `start` set here) if it repeats there. `recurrence_rule` is said only when
/// there is one, or `clear` asks that one go.
pub fn discord_body(event: &Value, place: &Place, repeat: Option<&Value>, (start, end): (DateTime<Utc>, DateTime<Utc>), clear: bool) -> Value {
    let description = event["description"].as_str().filter(|d| !d.trim().is_empty());
    let mut body = json!({
        "name": cut(event["title"].as_str().unwrap_or("Event"), 100),
        "privacy_level": 2,
        "scheduled_start_time": iso(start),
        "scheduled_end_time": iso(end),
        "description": description.map(|d| json!(d.chars().take(1000).collect::<String>())).unwrap_or(Value::Null),
    });
    match place {
        Place::Voice(channel) => {
            body["entity_type"] = json!(VOICE);
            body["channel_id"] = json!(channel);
            body["entity_metadata"] = Value::Null;
        }
        Place::External(location) => {
            body["entity_type"] = json!(EXTERNAL);
            body["channel_id"] = Value::Null;
            body["entity_metadata"] = json!({ "location": cut(location, MAX_DISCORD_LOCATION) });
        }
    }
    if let Some(repeat) = repeat {
        let mut repeat = repeat.clone();
        repeat["start"] = json!(iso(start));
        body["recurrence_rule"] = repeat;
    } else if clear {
        body["recurrence_rule"] = Value::Null;
    }
    body
}

/// What of a Discord event crosses, as one value: two that are equal say the same.
pub fn fingerprint(event: &Value) -> Value {
    let rule = &event["recurrence_rule"];
    json!({
        "name": event["name"],
        "description": event["description"].as_str().filter(|d| !d.is_empty()),
        "start": same_form(&event["scheduled_start_time"]),
        "end": same_form(&event["scheduled_end_time"]),
        "entity_type": event["entity_type"],
        "channel_id": event["channel_id"],
        "location": event["entity_metadata"]["location"],
        "rule": if rule.is_object() { json!({ "frequency": rule["frequency"], "interval": rule["interval"], "by_weekday": rule["by_weekday"], "by_n_weekday": rule["by_n_weekday"], "by_month": rule["by_month"], "by_month_day": rule["by_month_day"] }) } else { Value::Null },
        "image": event["image"],
    })
}

/// What `seen` (a [`fingerprint`]) says differs from `now`: their keys.
fn changed(seen: &Value, now: &Value) -> Vec<String> {
    now.as_object().into_iter().flatten().filter(|(key, value)| seen.get(key.as_str()).unwrap_or(&Value::Null) != *value).map(|(key, _)| key.clone()).collect()
}

/// The fields of a Wyvrn event a Discord one gives, apart from its place and
/// cover: everything when `seen` is none (a new event), else what changed.
/// `times` says whether its start and end count (not for a Wyvrn event repeating
/// as Discord moves its own on).
pub fn wyvrn_fields(event: &Value, seen: Option<&Value>, times: bool) -> Value {
    let now = fingerprint(event);
    let all = ["name", "description", "start", "end", "rule"].map(String::from).to_vec();
    let differing = match seen {
        Some(seen) => changed(seen, &now),
        None => all,
    };
    let mut body = json!({});
    for key in differing {
        match key.as_str() {
            "name" => body["title"] = json!(cut(event["name"].as_str().unwrap_or("Event"), 100)),
            "description" => body["description"] = json!(event["description"].as_str().unwrap_or_default().chars().take(1000).collect::<String>()),
            "start" | "end" if times => {
                body["start"] = now["start"].clone();
                // A voice event may have no end: Wyvrn's is then an hour, or as long as it was.
                if now["end"].is_string() {
                    body["end"] = now["end"].clone();
                }
            }
            "rule" => match wyvrn_rule(event) {
                Some(rrule) => body["recurrence"] = json!({ "rrule": rrule }),
                None if !event["recurrence_rule"].is_object() && seen.is_some() => body["recurrence"] = Value::Null,
                None => {}
            },
            _ => {}
        }
    }
    if seen.is_none() {
        body["timezone"] = json!("UTC");
        if body["description"] == "" {
            body.as_object_mut().map(|b| b.remove("description"));
        }
    }
    body
}

/// How far apart a Discord repeat's occurrences are, where the bridge can say
/// (every N days or N weeks, on one day).
fn period(rule: &Value) -> Option<Duration> {
    let interval = rule["interval"].as_i64().unwrap_or(1).max(1);
    let days = rule["by_weekday"].as_array().map_or(0, Vec::len);
    match (rule["frequency"].as_i64()?, days) {
        (3, 0) => Some(Duration::days(interval)),
        (2, 0 | 1) => Some(Duration::weeks(interval)),
        _ => None,
    }
}

/// Whether a repeating Discord event's times differ from what was seen other
/// than by Discord moving it on to a later occurrence (whole periods later, as
/// long): someone changed them there.
pub fn times_changed(seen: &Value, event: &Value) -> bool {
    let now = fingerprint(event);
    let times = |f: &Value| parse_time(&f["start"]).map(|start| (start, parse_time(&f["end"])));
    let (Some((was, was_end)), Some((is, is_end))) = (times(seen), times(&now)) else { return false };
    if was == is && was_end == is_end {
        return false;
    }
    let lasts = |start: DateTime<Utc>, end: Option<DateTime<Utc>>| end.map(|end| end - start);
    if lasts(was, was_end) != lasts(is, is_end) {
        return true;
    }
    match period(&event["recurrence_rule"]) {
        Some(every) if is > was => (is - was).num_seconds() % every.num_seconds() != 0,
        _ => true,
    }
}

/// The first occurrence of a repeat ending after `now`, from one at `(start, end)`.
pub fn next_occurrence((start, end): (DateTime<Utc>, DateTime<Utc>), rule: &Value, now: DateTime<Utc>) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let every = period(rule)?;
    let (mut start, mut end) = (start, end);
    while end <= now || start <= now {
        start += every;
        end += every;
    }
    Some((start, end))
}

/// Whether a Discord event's place differs from what was seen.
fn place_changed(seen: &Value, event: &Value) -> bool {
    let now = fingerprint(event);
    ["entity_type", "channel_id", "location"].iter().any(|k| seen.get(*k).unwrap_or(&Value::Null) != &now[*k])
}

impl Bridge {
    // From Wyvrn.

    /// Where a Wyvrn event goes on Discord: the matching voice channel there (by
    /// the import's id, else by name), else words naming the channel here.
    async fn place_on_discord(&self, community: &str, guild: &str, event: &Value) -> Place {
        let Some(channel) = event["channel"].as_str() else {
            let location = event["location"].as_str().filter(|l| !l.trim().is_empty()).unwrap_or("Wyvrn");
            return Place::External(location.to_string());
        };
        let here = self.channels_of(community).into_iter().find(|c| c["id"] == channel).unwrap_or(Value::Null);
        let name = here["name"].as_str().unwrap_or("a voice channel");
        if here["voice"]["stage"] == true {
            return Place::External(format!("{name} (a stage on Wyvrn)"));
        }
        let there = match self.discord() {
            Ok(discord) => discord.guild_channels(guild).await.unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        let voice = |c: &&Value| c["type"] == VOICE_CHANNEL;
        let matched = there.iter().filter(voice).find(|c| here["discord"].as_str().is_some_and(|d| c["id"] == d)).or_else(|| there.iter().filter(voice).find(|c| c["name"].as_str().is_some_and(|n| same_name(n, name))));
        match matched.and_then(|c| c["id"].as_str()) {
            Some(id) => Place::Voice(id.to_string()),
            None => Place::External(format!("{name} (voice, on Wyvrn)")),
        }
    }

    /// A Wyvrn event's cover as Discord takes one: a data URI of a JPEG, PNG or GIF.
    async fn cover_for_discord(&self, community: &str, event: &Value) -> Option<String> {
        if !event["image"].is_object() {
            return None;
        }
        let (files, _) = self.files_for_discord(community, &event["image"], MAX_COVER).await;
        let file = files.into_iter().next()?;
        if !["image/jpeg", "image/png", "image/gif"].contains(&file.media_type.as_str()) {
            return None;
        }
        Some(format!("data:{};base64,{}", file.media_type, base64::engine::general_purpose::STANDARD.encode(&file.bytes)))
    }

    /// A Wyvrn event, as the community said it (`listed`: as it lists them, every
    /// few minutes, rather than told of a change), made, changed or cancelled on
    /// the Discord server linked to the community.
    pub async fn wyvrn_event(&self, community: &str, event: &Value, listed: bool) -> anyhow::Result<()> {
        let (Some((guild, _)), Some(id)) = (self.store.linked(community)?, event["event_id"].as_str()) else { return Ok(()) };
        let discord = self.discord()?;
        let held = self.store.event_of(community, id)?;
        let status = event["status"].as_str().unwrap_or_default();
        if status == "cancelled" {
            if let Some(held) = held.filter(|h| !h.cancelled) {
                self.cancel_on_discord(&held).await?;
            }
            return Ok(());
        }
        if held.as_ref().is_some_and(|h| h.cancelled) || status == "completed" {
            return Ok(());
        }
        let Some((start, end)) = occurrence(event) else { return Ok(()) };
        let (mode, repeat) = mode_of(event);
        let moved_on = |h: &EventPair| Mode::from(&h.mode) == Mode::Next && h.occurrence_end <= now() && end.timestamp() > h.occurrence_end;
        let anew = match &held {
            None => !listed || status == "scheduled",
            Some(h) => Mode::from(&h.mode) != mode && !listed || moved_on(h),
        };
        if listed && !anew {
            return Ok(());
        }
        let was_repeat = held.as_ref().is_some_and(|h| Mode::from(&h.mode) == Mode::Repeat);
        let place = self.place_on_discord(community, &guild, event).await;
        let mut body = discord_body(event, &place, repeat.as_ref(), (start, end), was_repeat && !anew);
        let image = event["image"]["attachments"][0]["data"]["hash"].as_str().map(str::to_string);
        if anew || held.as_ref().is_some_and(|h| h.wyvrn_image != image) {
            match self.cover_for_discord(community, event).await {
                Some(cover) => body["image"] = json!(cover),
                None if !anew => body["image"] = Value::Null,
                None => {}
            }
        }
        let made = match &held {
            Some(h) if !anew => discord.modify_scheduled_event(&guild, &h.discord_event, &body).await?,
            _ => {
                // Discord's description is optional when made, not empty.
                if body["description"].is_null() {
                    body.as_object_mut().map(|b| b.remove("description"));
                }
                // One that went as another kind before goes: the new one is it.
                if let Some(h) = held.as_ref().filter(|h| Mode::from(&h.mode) != mode) {
                    if let Err(error) = discord.delete_scheduled_event(&guild, &h.discord_event).await {
                        tracing::info!(%error, "couldn't take away an event on Discord being made again");
                    }
                }
                discord.create_scheduled_event(&guild, &body).await?
            }
        };
        let Some(discord_event) = made["id"].as_str() else { anyhow::bail!("Discord gave an event without an id") };
        self.store.set_event(
            &EventPair {
                community: community.to_string(),
                event_id: id.to_string(),
                guild,
                discord_event: discord_event.to_string(),
                from_discord: held.as_ref().is_some_and(|h| h.from_discord),
                mode: mode.as_str().into(),
                occurrence_end: end.timestamp(),
                seen: fingerprint(&made).to_string(),
                wyvrn_image: image,
                discord_image: made["image"].as_str().map(str::to_string),
                cancelled: false,
            },
            now(),
        )?;
        Ok(())
    }

    /// Cancelled on Discord: by its status while it hasn't started, else taken away.
    async fn cancel_on_discord(&self, held: &EventPair) -> anyhow::Result<()> {
        let discord = self.discord()?;
        match discord.modify_scheduled_event(&held.guild, &held.discord_event, &json!({ "status": CANCELED })).await {
            Ok(made) => self.store.set_event(&EventPair { cancelled: true, seen: fingerprint(&made).to_string(), ..held.clone() }, now())?,
            Err(_) => {
                if let Err(error) = discord.delete_scheduled_event(&held.guild, &held.discord_event).await {
                    tracing::info!(%error, "couldn't cancel an event on Discord");
                }
                self.store.set_event(&EventPair { cancelled: true, ..held.clone() }, now())?;
            }
        }
        Ok(())
    }

    // From Discord.

    /// Where a Discord event is, as a Wyvrn event says it: `{ channel }` where a
    /// voice channel or stage here matches its channel there, else `{ location }`.
    async fn place_here(&self, community: &str, guild: &str, event: &Value) -> Value {
        if event["entity_type"] == EXTERNAL {
            let location = event["entity_metadata"]["location"].as_str().unwrap_or("Discord");
            return json!({ "location": cut(location, MAX_WYVRN_LOCATION) });
        }
        let channel = event["channel_id"].as_str().unwrap_or_default();
        let there = match self.discord() {
            Ok(discord) => discord.guild_channels(guild).await.unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        let found = there.iter().find(|c| c["id"] == channel && [VOICE_CHANNEL, STAGE_CHANNEL].contains(&c["type"].as_i64().unwrap_or_default()));
        let name = found.and_then(|c| c["name"].as_str()).unwrap_or("a voice channel");
        let voice_here: Vec<Value> = self.channels_of(community).into_iter().filter(|c| !c["voice"].is_null()).collect();
        let here = voice_here.iter().find(|c| c["discord"] == channel).or_else(|| voice_here.iter().find(|c| c["name"].as_str().is_some_and(|n| same_name(n, name))));
        match here.and_then(|c| c["id"].as_str()) {
            Some(id) => json!({ "channel": id }),
            None => json!({ "location": cut(&format!("{name} on Discord"), MAX_WYVRN_LOCATION) }),
        }
    }

    /// A Discord event's cover, put at the community's files host as a Wyvrn
    /// event carries one.
    async fn cover_here(&self, community: &str, event: &Value) -> Option<Value> {
        let (id, hash) = (event["id"].as_str()?, event["image"].as_str()?);
        let url = format!("{}/guild-events/{id}/{hash}.png", self.cdn);
        let most = self.max_file(community)?;
        let (bytes, _) = crate::files::fetch_public(&self.guarded, &url, most).await.ok()??;
        let kept = self.keep_file(community, "cover.png", "image/png", &bytes, None).await.map_err(|error| tracing::warn!(%error, "keeping an event's cover from Discord")).ok()?;
        Some(json!({ "media": [kept.item], "attachments": [kept.attachment] }))
    }

    /// A Discord event, made there by someone other than the bot: made in the
    /// community linked to its server.
    pub async fn discord_event_made(&self, event: &Value) -> anyhow::Result<()> {
        let (Some(id), Some(guild)) = (event["id"].as_str(), event["guild_id"].as_str()) else { return Ok(()) };
        let mine = self.me().is_some_and(|me| event["creator_id"].as_str() == Some(me.as_str()));
        if mine || self.store.event_on_discord(id)?.is_some() || ![SCHEDULED, ACTIVE].contains(&event["status"].as_i64().unwrap_or_default()) {
            return Ok(());
        }
        let Some(community) = self.store.community_of_guild(guild)? else { return Ok(()) };
        self.knows(&community).await;
        let mut body = wyvrn_fields(event, None, true);
        for (key, value) in self.place_here(&community, guild, event).await.as_object().cloned().unwrap_or_default() {
            body[key] = value;
        }
        if let Some(cover) = self.cover_here(&community, event).await {
            body["image"] = cover;
        }
        let made = self.ask(&community, &format!("{C}create-event"), body).await?;
        let made = &made["event"];
        let Some(event_id) = made["event_id"].as_str() else { anyhow::bail!("the community made no event") };
        let end = parse_time(&event["scheduled_end_time"]).or_else(|| occurrence(made).map(|(_, end)| end)).map_or(0, |t| t.timestamp());
        self.store.set_event(
            &EventPair {
                community,
                event_id: event_id.to_string(),
                guild: guild.to_string(),
                discord_event: id.to_string(),
                from_discord: true,
                mode: if wyvrn_rule(event).is_some() { Mode::Repeat } else { Mode::Once }.as_str().into(),
                occurrence_end: end,
                seen: fingerprint(event).to_string(),
                wyvrn_image: made["image"]["attachments"][0]["data"]["hash"].as_str().map(str::to_string),
                discord_image: event["image"].as_str().map(str::to_string),
                cancelled: false,
            },
            now(),
        )?;
        Ok(())
    }

    /// A Discord event changed: what changed changed in the community, unless it
    /// is the bridge's own change coming back. Cancelled before it starts, it is
    /// cancelled here (only that occurrence, for one going as its next).
    pub async fn discord_event_changed(&self, event: &Value) -> anyhow::Result<()> {
        let Some(id) = event["id"].as_str() else { return Ok(()) };
        let Some(held) = self.store.event_on_discord(id)? else { return self.discord_event_made(event).await };
        if held.cancelled {
            return Ok(());
        }
        let seen: Value = serde_json::from_str(&held.seen).unwrap_or(Value::Null);
        let now_seen = fingerprint(event);
        if event["status"] == CANCELED {
            let before_start = parse_time(&event["scheduled_start_time"]).is_some_and(|start| start.timestamp() > now());
            if before_start {
                self.cancel_here(&held, event).await?;
            } else if Mode::from(&held.mode) == Mode::Repeat {
                // Cancelled by Discord itself (nobody started it): made there again
                // from its next occurrence, else it stops showing there.
                self.made_again(&held).await?;
            }
            return Ok(());
        }
        if now_seen == seen {
            return Ok(());
        }
        let mode = Mode::from(&held.mode);
        let times = match mode {
            Mode::Once => true,
            Mode::Repeat => times_changed(&seen, event),
            Mode::Next => false,
        };
        let mut body = wyvrn_fields(event, Some(&seen), times);
        if mode == Mode::Repeat && times && body.get("start").is_some() && body.get("recurrence").is_none() {
            // Its rule said again from its new start (a weekly one's day is the start's).
            if let Some(rrule) = wyvrn_rule(event) {
                body["recurrence"] = json!({ "rrule": rrule });
            }
        }
        if mode == Mode::Next {
            // Its rule is the Wyvrn event's: Discord's has none.
            body.as_object_mut().map(|b| b.remove("recurrence"));
        }
        if place_changed(&seen, event) {
            for (key, value) in self.place_here(&held.community, &held.guild, event).await.as_object().cloned().unwrap_or_default() {
                body[key] = value;
            }
        }
        let mut wyvrn_image = held.wyvrn_image.clone();
        if event["image"].as_str() != held.discord_image.as_deref() {
            match self.cover_here(&held.community, event).await {
                Some(cover) => {
                    wyvrn_image = cover["attachments"][0]["data"]["hash"].as_str().map(str::to_string);
                    body["image"] = cover;
                }
                None if event["image"].is_null() => {
                    wyvrn_image = None;
                    body["image"] = Value::Null;
                }
                None => {}
            }
        }
        if body.as_object().is_some_and(|b| !b.is_empty()) {
            body["event_id"] = json!(held.event_id);
            self.ask(&held.community, &format!("{C}update-event"), body).await?;
        }
        let occurrence_end = parse_time(&event["scheduled_end_time"]).map_or(held.occurrence_end, |t| t.timestamp());
        self.store.set_event(&EventPair { seen: now_seen.to_string(), discord_image: event["image"].as_str().map(str::to_string), wyvrn_image, occurrence_end: if mode == Mode::Next { held.occurrence_end } else { occurrence_end }, ..held }, now())?;
        Ok(())
    }

    /// A Wyvrn event repeating on Discord as Discord's own repeat, whose Discord
    /// event Discord cancelled: that one taken away, and the event made there
    /// again from its next occurrence.
    async fn made_again(&self, held: &EventPair) -> anyhow::Result<()> {
        let listed = self.ask(&held.community, &format!("{C}events-request"), json!({})).await?;
        let Some(event) = listed["events"].as_array().into_iter().flatten().find(|e| e["event_id"] == held.event_id.as_str()).cloned() else { return Ok(()) };
        if matches!(event["status"].as_str(), Some("cancelled" | "completed")) {
            return Ok(());
        }
        let (Mode::Repeat, Some(repeat)) = mode_of(&event) else { return Ok(()) };
        let Some((start, end)) = occurrence(&event).and_then(|at| next_occurrence(at, &repeat, Utc::now())) else { return Ok(()) };
        let discord = self.discord()?;
        if let Err(error) = discord.delete_scheduled_event(&held.guild, &held.discord_event).await {
            tracing::info!(%error, "couldn't take away an event Discord cancelled");
        }
        let place = self.place_on_discord(&held.community, &held.guild, &event).await;
        let mut body = discord_body(&event, &place, Some(&repeat), (start, end), false);
        if body["description"].is_null() {
            body.as_object_mut().map(|b| b.remove("description"));
        }
        if let Some(cover) = self.cover_for_discord(&held.community, &event).await {
            body["image"] = json!(cover);
        }
        let made = discord.create_scheduled_event(&held.guild, &body).await?;
        let Some(discord_event) = made["id"].as_str() else { anyhow::bail!("Discord gave an event without an id") };
        tracing::info!(community = %held.community, event = %held.event_id, "made again on Discord after Discord cancelled it");
        self.store.set_event(
            &EventPair { discord_event: discord_event.to_string(), occurrence_end: end.timestamp(), seen: fingerprint(&made).to_string(), discord_image: made["image"].as_str().map(str::to_string), ..held.clone() },
            now(),
        )?;
        Ok(())
    }

    /// A Discord event taken away: cancelled here, as cancelling it would be.
    pub async fn discord_event_gone(&self, event: &Value) -> anyhow::Result<()> {
        let Some(id) = event["id"].as_str() else { return Ok(()) };
        let Some(held) = self.store.event_on_discord(id)? else { return Ok(()) };
        if held.cancelled {
            return Ok(());
        }
        let ended = held.occurrence_end > 0 && held.occurrence_end <= now();
        if ended {
            return Ok(());
        }
        self.cancel_here(&held, event).await
    }

    /// Cancelled in the community: the whole event, or for one going as its next
    /// only that occurrence (the next is then made on Discord, as any is).
    async fn cancel_here(&self, held: &EventPair, event: &Value) -> anyhow::Result<()> {
        if Mode::from(&held.mode) == Mode::Next {
            if let Some(start) = parse_time(&event["scheduled_start_time"]) {
                self.ask(&held.community, &format!("{C}cancel-event"), json!({ "event_id": held.event_id, "recurrence_id": iso(start) })).await?;
                // So that the next occurrence is made, as when one ends.
                self.store.set_event(&EventPair { occurrence_end: 0, seen: fingerprint(event).to_string(), ..held.clone() }, now())?;
                return Ok(());
            }
        }
        self.ask(&held.community, &format!("{C}cancel-event"), json!({ "event_id": held.event_id })).await?;
        self.store.set_event(&EventPair { cancelled: true, seen: fingerprint(event).to_string(), ..held.clone() }, now())?;
        Ok(())
    }

    // Both.

    /// Each linked community's events and its Discord server's looked at: one the
    /// other side lacks is made there, and one going as its next moves on.
    pub async fn events_tick(&self) {
        let (Ok(links), Ok(discord)) = (self.store.links(), self.discord()) else { return };
        for (community, guild) in links {
            let _one = self.busy.lock().await;
            self.knows(&community).await;
            match self.ask(&community, &format!("{C}events-request"), json!({})).await {
                Ok(listed) => {
                    for event in listed["events"].as_array().into_iter().flatten() {
                        if let Err(error) = self.wyvrn_event(&community, event, true).await {
                            tracing::info!(%community, %error, "couldn't bring an event to Discord");
                        }
                    }
                }
                Err(error) => tracing::info!(%community, %error, "couldn't ask a community for its events"),
            }
            match discord.scheduled_events(&guild).await {
                Ok(there) => {
                    for event in there {
                        if let Err(error) = self.discord_event_made(&event).await {
                            tracing::info!(%community, %error, "couldn't bring an event from Discord");
                        }
                    }
                }
                Err(error) => tracing::info!(%guild, %error, "couldn't read a Discord server's events"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(rrule: Option<&str>, zone: &str, start: &str) -> Value {
        let mut event = json!({ "title": "Game night", "timezone": zone, "start": start, "end": "2027-01-08T05:00:00Z" });
        if let Some(rrule) = rrule {
            event["recurrence"] = json!({ "rrule": rrule });
        }
        event
    }

    #[test]
    fn a_repeat_discord_can_say_the_same_way_is_discord_s_else_the_next_one_goes() {
        let utc = |r| mode_of(&event(Some(r), "UTC", "2027-01-08T03:00:00Z"));
        assert_eq!(mode_of(&event(None, "UTC", "2027-01-08T03:00:00Z")), (Mode::Once, None));
        assert_eq!(utc("FREQ=DAILY"), (Mode::Repeat, Some(json!({ "frequency": 3, "interval": 1 }))));
        // 8 January 2027 is a Friday (Discord's 4).
        assert_eq!(utc("FREQ=WEEKLY;INTERVAL=2"), (Mode::Repeat, Some(json!({ "frequency": 2, "interval": 2, "by_weekday": [4] }))));
        assert_eq!(utc("FREQ=WEEKLY;BYDAY=FR").0, Mode::Repeat);
        for other in ["FREQ=DAILY;INTERVAL=2", "FREQ=MONTHLY", "FREQ=WEEKLY;BYDAY=MO,FR", "FREQ=WEEKLY;BYDAY=MO", "FREQ=WEEKLY;COUNT=4", "FREQ=DAILY;UNTIL=20270301"] {
            assert_eq!(utc(other), (Mode::Next, None), "{other}");
        }
        // Clocks that change, and a local day that isn't UTC's, can't be said.
        assert_eq!(mode_of(&event(Some("FREQ=DAILY"), "America/Denver", "2027-01-08T03:00:00Z")).0, Mode::Next);
        assert_eq!(mode_of(&event(Some("FREQ=WEEKLY"), "Asia/Tokyo", "2027-01-08T03:00:00Z")).0, Mode::Repeat);
        assert_eq!(mode_of(&event(Some("FREQ=WEEKLY"), "Asia/Tokyo", "2027-01-08T20:00:00Z")).0, Mode::Next);
        let mut skipped = event(Some("FREQ=DAILY"), "UTC", "2027-01-08T03:00:00Z");
        skipped["recurrence"]["exdates"] = json!(["2027-01-09T03:00:00Z"]);
        assert_eq!(mode_of(&skipped).0, Mode::Next);
    }

    #[test]
    fn a_discord_repeat_wyvrn_can_say_becomes_its_rule() {
        let discord = |rule: Value| json!({ "scheduled_start_time": "2027-01-08T03:00:00+00:00", "recurrence_rule": rule });
        assert_eq!(wyvrn_rule(&discord(json!({ "frequency": 3, "interval": 1 }))).as_deref(), Some("FREQ=DAILY"));
        assert_eq!(wyvrn_rule(&discord(json!({ "frequency": 2, "interval": 2, "by_weekday": [4] }))).as_deref(), Some("FREQ=WEEKLY;INTERVAL=2;BYDAY=FR"));
        assert_eq!(wyvrn_rule(&discord(json!({ "frequency": 2, "interval": 1, "by_weekday": [4] }))).as_deref(), Some("FREQ=WEEKLY;BYDAY=FR"));
        // A day other than the start's (another zone's), weekdays, by the month, none.
        assert_eq!(wyvrn_rule(&discord(json!({ "frequency": 2, "interval": 1, "by_weekday": [3] }))), None);
        assert_eq!(wyvrn_rule(&discord(json!({ "frequency": 3, "interval": 1, "by_weekday": [0, 1, 2, 3, 4] }))), None);
        assert_eq!(wyvrn_rule(&discord(json!({ "frequency": 1, "interval": 1, "by_n_weekday": [{ "n": 2, "day": 1 }] }))), None);
        assert_eq!(wyvrn_rule(&discord(Value::Null)), None);
    }

    #[test]
    fn a_wyvrn_event_goes_to_discord_in_a_voice_channel_or_somewhere_else() {
        let mut wyvrn = event(None, "UTC", "2027-01-08T03:00:00Z");
        wyvrn["description"] = json!("Bring snacks");
        let at = occurrence(&wyvrn).unwrap();
        let voice = discord_body(&wyvrn, &Place::Voice("901".into()), None, at, false);
        assert_eq!(voice["entity_type"], VOICE);
        assert_eq!(voice["channel_id"], "901");
        assert_eq!(voice["scheduled_start_time"], "2027-01-08T03:00:00Z");
        assert_eq!(voice["description"], "Bring snacks");
        assert!(voice.get("recurrence_rule").is_none());
        let far = discord_body(&wyvrn, &Place::External("x".repeat(150)), None, at, true);
        assert_eq!(far["entity_type"], EXTERNAL);
        assert_eq!(far["entity_metadata"]["location"].as_str().unwrap().chars().count(), 100);
        assert_eq!(far["recurrence_rule"], Value::Null);
        let repeat = discord_body(&wyvrn, &Place::Voice("901".into()), Some(&json!({ "frequency": 3, "interval": 1 })), at, false);
        assert_eq!(repeat["recurrence_rule"]["start"], "2027-01-08T03:00:00Z");
    }

    #[test]
    fn the_next_occurrence_is_where_a_repeating_event_is() {
        let mut wyvrn = event(Some("FREQ=MONTHLY"), "UTC", "2027-01-08T03:00:00Z");
        wyvrn["next"] = json!({ "start": "2027-02-08T03:00:00Z", "end": "2027-02-08T05:00:00Z" });
        assert_eq!(occurrence(&wyvrn).map(|(s, _)| iso(s)).as_deref(), Some("2027-02-08T03:00:00Z"));
    }

    #[test]
    fn only_what_changed_on_discord_crosses_and_the_bridge_s_own_change_is_nothing() {
        let discord = json!({ "id": "1", "name": "Game night", "description": "Snacks", "scheduled_start_time": "2027-01-08T03:00:00+00:00", "scheduled_end_time": "2027-01-08T05:00:00+00:00", "entity_type": 3, "entity_metadata": { "location": "The park" }, "status": 1 });
        let seen = fingerprint(&discord);
        let mut started = discord.clone();
        started["status"] = json!(2);
        assert_eq!(fingerprint(&started), seen, "a status alone isn't a change");
        let mut renamed = discord.clone();
        renamed["name"] = json!("Board game night");
        renamed["scheduled_start_time"] = json!("2027-01-08T04:00:00+00:00");
        assert_eq!(wyvrn_fields(&renamed, Some(&seen), true), json!({ "title": "Board game night", "start": "2027-01-08T04:00:00Z", "end": "2027-01-08T05:00:00Z" }));
        // Repeating as Discord moves it on: its times stay the Wyvrn event's.
        assert_eq!(wyvrn_fields(&renamed, Some(&seen), false), json!({ "title": "Board game night" }));
        assert!(!place_changed(&seen, &renamed));
        renamed["entity_metadata"]["location"] = json!("The library");
        assert!(place_changed(&seen, &renamed));
        let new = wyvrn_fields(&discord, None, true);
        assert_eq!(new, json!({ "title": "Game night", "description": "Snacks", "start": "2027-01-08T03:00:00Z", "end": "2027-01-08T05:00:00Z", "timezone": "UTC" }));
    }

    #[test]
    fn a_repeat_moved_on_by_discord_is_no_change_but_new_times_are() {
        let weekly = json!({ "frequency": 2, "interval": 1, "by_weekday": [4] });
        let at = |start: &str, end: &str| json!({ "name": "Game night", "scheduled_start_time": start, "scheduled_end_time": end, "entity_type": 3, "recurrence_rule": weekly });
        let seen = fingerprint(&at("2027-01-08T03:00:00+00:00", "2027-01-08T05:00:00+00:00"));
        // Discord moved on a week, or two: the same times.
        assert!(!times_changed(&seen, &at("2027-01-15T03:00:00+00:00", "2027-01-15T05:00:00+00:00")));
        assert!(!times_changed(&seen, &at("2027-01-22T03:00:00+00:00", "2027-01-22T05:00:00+00:00")));
        // An hour later, longer, a day later: changed there.
        assert!(times_changed(&seen, &at("2027-01-15T04:00:00+00:00", "2027-01-15T06:00:00+00:00")));
        assert!(times_changed(&seen, &at("2027-01-08T03:00:00+00:00", "2027-01-08T06:00:00+00:00")));
        let moved = at("2027-01-09T03:00:00+00:00", "2027-01-09T05:00:00+00:00");
        assert!(times_changed(&seen, &moved));
        assert!(!times_changed(&seen, &at("2027-01-08T03:00:00+00:00", "2027-01-08T05:00:00+00:00")));
        // What crosses: the new times, and the rule on the new start's day.
        let mut moved = moved;
        moved["recurrence_rule"]["by_weekday"] = json!([5]);
        let fields = wyvrn_fields(&moved, Some(&seen), true);
        assert_eq!((fields["start"].as_str(), fields["recurrence"]["rrule"].as_str()), (Some("2027-01-09T03:00:00Z"), Some("FREQ=WEEKLY;BYDAY=SA")), "{fields}");
    }

    #[test]
    fn a_repeat_discord_cancelled_is_made_again_from_its_next_occurrence() {
        let t = |s: &str| parse_time(&json!(s)).unwrap();
        let at = (t("2027-01-08T03:00:00Z"), t("2027-01-08T05:00:00Z"));
        // Cancelled during the occurrence: the next one, a week on.
        assert_eq!(next_occurrence(at, &json!({ "frequency": 2, "interval": 1, "by_weekday": [4] }), t("2027-01-08T03:30:00Z")), Some((t("2027-01-15T03:00:00Z"), t("2027-01-15T05:00:00Z"))));
        assert_eq!(next_occurrence(at, &json!({ "frequency": 2, "interval": 2, "by_weekday": [4] }), t("2027-01-30T00:00:00Z")), Some((t("2027-02-05T03:00:00Z"), t("2027-02-05T05:00:00Z"))));
        assert_eq!(next_occurrence(at, &json!({ "frequency": 3, "interval": 1 }), t("2027-01-08T04:00:00Z")), Some((t("2027-01-09T03:00:00Z"), t("2027-01-09T05:00:00Z"))));
        assert_eq!(next_occurrence(at, &json!({ "frequency": 1, "interval": 1 }), t("2027-01-08T04:00:00Z")), None);
    }
}
