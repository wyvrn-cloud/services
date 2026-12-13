//! Posting later (community/1.0's "Posting later"; asked 2026-12-12: "the ability
//! to send a message at a scheduled time", a Storm's channel holding its own).
//!
//! A `post` with `send_at` is held whole and posted as its author's when that time
//! comes, by [`Community::post`] itself, so every rule is applied then. Only
//! words: files, polls, questions and bridged posts aren't held.

use serde_json::{json, Value};

use crate::community::{refuse, reply_to, Community, Outcome};
use crate::store::Member;

pub const SCHEDULED: &str = "https://wyvrn.app/community/1.0/scheduled";
pub const SCHEDULED_REQUEST: &str = "https://wyvrn.app/community/1.0/scheduled-request";
pub const EDIT_SCHEDULED: &str = "https://wyvrn.app/community/1.0/edit-scheduled";
pub const CANCEL_SCHEDULED: &str = "https://wyvrn.app/community/1.0/cancel-scheduled";

/// The soonest and the furthest ahead a post may be held for (seconds).
const SOONEST: i64 = 60;
const FURTHEST: i64 = 366 * 24 * 60 * 60;
/// The most one member holds at once.
const MOST_HELD: usize = 50;

impl Community {
    /// A `post` with `send_at`: held, or refused as it would be now.
    pub(crate) fn schedule_post(&self, member: &Member, message: &Value, now: i64) -> anyhow::Result<Outcome> {
        let body = &message["body"];
        let Some(send_at) = body["send_at"].as_i64() else {
            return refuse(message, "e.p.msg.invalid-time", "That isn't a time to post it at.");
        };
        if send_at < now + SOONEST || send_at > now + FURTHEST {
            return refuse(message, "e.p.msg.invalid-time", "Pick a time from a minute to a year from now.");
        }
        // Words, and files kept at a host (`media`, by reference, as any post's
        // are): nothing carried in the message itself, which isn't kept.
        if ["poll", "question", "bridged"].iter().any(|field| body.get(*field).is_some_and(|v| !v.is_null())) || message.get("attachments").is_some_and(|v| !v.is_null()) {
            return refuse(message, "e.p.req.not-schedulable", "Only words and files can be posted later.");
        }
        let has_media = body.get("media").is_some_and(|v| !v.is_null());
        let content = body["content"].as_str().unwrap_or_default().trim();
        if content.is_empty() && !has_media {
            return refuse(message, "e.p.msg.empty", "There is nothing to post.");
        }
        if content.chars().count() > self.config.max_post_length {
            return refuse(message, "e.p.msg.too-long", "That is too long to post.");
        }
        let sender = member.did.as_str();
        let channel_id = body["channel"].as_str().unwrap_or_default();
        let Some(channel) = self.channel_for(sender, channel_id)? else {
            return refuse(message, "e.p.msg.unknown-channel", "There is no such channel.");
        };
        if channel.closed {
            return refuse(message, "e.p.msg.closed", "That channel is closed.");
        }
        let towards_thread = body["thread"].as_str().is_some_and(|t| !t.is_empty()) || body.get("reply_to").is_some_and(|r| !r.is_null());
        let permission = if towards_thread { "send_in_threads" } else { "post" };
        if !self.may_in(sender, &channel, permission)? {
            return refuse(message, "e.p.trust.not-authorized", "You can't post in this channel.");
        }
        if has_media {
            if !self.may_in(sender, &channel, "attach_files")? {
                return refuse(message, "e.p.trust.not-authorized", "You can't attach files in this channel.");
            }
            // Its files checked as a post's are now, so a mistake is told while
            // its author is there; and again when it is posted.
            if let Err((code, comment)) = crate::posting::read_extra(body, &channel, towards_thread, now) {
                return refuse(message, code, &comment);
            }
        }
        if self.store.scheduled_of(sender, None)?.len() >= MOST_HELD {
            return refuse(message, "e.p.req.too-many", "You have as many posts waiting as can be held.");
        }
        let id = body["id"].as_str().filter(|id| !id.is_empty() && id.len() <= 64).map(str::to_string).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        if self.store.post_by_id(&id)?.is_some() {
            return refuse(message, "e.p.msg.id-taken", "There is a post with that id already.");
        }
        // Posted later as it was sent, less `send_at`, with its id.
        let mut held = json!({ "type": crate::community::POST, "body": body.clone() });
        if let Some(fields) = held["body"].as_object_mut() {
            fields.remove("send_at");
            fields.insert("id".into(), json!(id));
        }
        self.store.hold_scheduled(&id, sender, &channel.id, &held, send_at, now)?;
        Ok(Outcome::reply(reply_to(message, SCHEDULED, self.scheduled_body(sender, None, Some(&id))?)))
    }

    /// `scheduled-request`, `edit-scheduled` and `cancel-scheduled`.
    pub(crate) fn handle_scheduled(&self, member: &Member, message_type: &str, message: &Value, now: i64) -> anyhow::Result<Option<Outcome>> {
        let sender = member.did.as_str();
        let body = &message["body"];
        match message_type {
            SCHEDULED_REQUEST => {
                let channel = body["channel"].as_str().filter(|c| !c.is_empty());
                Ok(Some(Outcome::reply(reply_to(message, SCHEDULED, self.scheduled_body(sender, channel, None)?))))
            }
            EDIT_SCHEDULED | CANCEL_SCHEDULED => {
                let id = body["id"].as_str().unwrap_or_default();
                let held = self.store.scheduled_of(sender, None)?;
                let Some((_, channel, mut post, send_at, created_at)) = held.into_iter().find(|(held_id, ..)| held_id == id) else {
                    return refuse(message, "e.p.msg.unknown-post", "You have no such post waiting.").map(Some);
                };
                if message_type == CANCEL_SCHEDULED {
                    self.store.drop_scheduled(id, sender)?;
                } else {
                    let send_at = match body.get("send_at").and_then(Value::as_i64) {
                        Some(at) if at < now + SOONEST || at > now + FURTHEST => {
                            return refuse(message, "e.p.msg.invalid-time", "Pick a time from a minute to a year from now.").map(Some);
                        }
                        Some(at) => at,
                        None => send_at,
                    };
                    if let Some(content) = body.get("content").and_then(Value::as_str) {
                        let content = content.trim();
                        if content.is_empty() && post["body"].get("media").is_none_or(Value::is_null) {
                            return refuse(message, "e.p.msg.empty", "There is nothing to post.").map(Some);
                        }
                        if content.chars().count() > self.config.max_post_length {
                            return refuse(message, "e.p.msg.too-long", "That is too long to post.").map(Some);
                        }
                        post["body"]["content"] = json!(content);
                    }
                    self.store.hold_scheduled(id, sender, &channel, &post, send_at, created_at)?;
                }
                Ok(Some(Outcome::reply(reply_to(message, SCHEDULED, self.scheduled_body(sender, None, Some(id))?))))
            }
            _ => Ok(None),
        }
    }

    /// What `author` holds (of `channel`, where named), as `scheduled` says it.
    pub(crate) fn scheduled_body(&self, author: &str, channel: Option<&str>, id: Option<&str>) -> anyhow::Result<Value> {
        let posts: Vec<Value> = self
            .store
            .scheduled_of(author, channel)?
            .into_iter()
            .map(|(id, channel, post, send_at, created_at)| {
                let body = &post["body"];
                let mut entry = json!({ "id": id, "channel": channel, "content": body["content"], "send_at": send_at, "created_at": created_at });
                for field in ["reply_to", "thread", "mentions", "media", "attachments"] {
                    if let Some(value) = body.get(field).filter(|v| !v.is_null()) {
                        entry[field] = value.clone();
                    }
                }
                entry
            })
            .collect();
        let mut said = json!({ "posts": posts });
        if let Some(channel) = channel {
            said["channel"] = json!(channel);
        }
        if let Some(id) = id {
            said["id"] = json!(id);
        }
        Ok(said)
    }

    /// Everything due by `now`, posted as its author's, each with what it came to
    /// and the `scheduled` its author is to be sent unasked: `(author, outcome, scheduled)`.
    /// One whose author is no longer a member, or that is refused now, is dropped.
    pub fn post_due_scheduled(&self, now: i64) -> anyhow::Result<Vec<(String, Outcome, Value)>> {
        let mut done = Vec::new();
        for (id, author, post) in self.store.take_due_scheduled(now)? {
            let outcome = match self.store.member(&author)? {
                Some(member) if member.joined => match self.post(&member, &post, now, true) {
                    Ok(outcome) => {
                        if outcome.reply.as_ref().is_some_and(|reply| reply["type"] == crate::community::PROBLEM_REPORT) {
                            tracing::info!(post = %id, "a post held for later was refused when its time came");
                        }
                        outcome
                    }
                    Err(error) => {
                        tracing::warn!(post = %id, %error, "a post held for later couldn't be posted");
                        Outcome::default()
                    }
                },
                _ => Outcome::default(),
            };
            let scheduled = json!({ "type": SCHEDULED, "id": uuid::Uuid::new_v4().to_string(), "body": self.scheduled_body(&author, None, Some(&id))? });
            done.push((author, outcome, scheduled));
        }
        Ok(done)
    }
}
