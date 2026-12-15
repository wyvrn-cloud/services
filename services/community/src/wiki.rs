//! Wiki channels (community/1.0's "Wiki channels", asked 2026-11-18): a tree of
//! pages members edit together. A page is a Yjs document in slate-yjs's shape
//! (`content`, an XmlText of one embedded XmlText per paragraph, each a line of
//! Markdown), kept here with yrs: every change as it came, with who sent it and
//! when (its history, and who wrote what), and the document they make now.
//!
//! A Yjs client id is one member's on a page: the first to send it holds it, so
//! "who wrote what" (each piece of text's client) can't be claimed by another.
//! Changes and cursors (Yjs awareness) go to whoever has the page open, over
//! their live connection only; a page is open for a minute after its last
//! awareness.

use std::collections::HashMap;

use base64::Engine;
use serde_json::{json, Value};
use yrs::types::text::YChange;
use yrs::updates::decoder::Decode;
use yrs::{Any, Doc, GetString, Out, ReadTxn, StateVector, Text, Transact, Update, Xml, XmlTextPrelim};

use crate::community::{line, refuse, reply_to, Community, Outcome};
use crate::store::{Channel, Member, Store, WikiComment, WikiPage, WikiVersion};

const P: &str = "https://wyvrn.app/community/1.0/";
/// How long a page stays open for someone after their last awareness.
const OPEN_FOR: i64 = 60;
/// A new version after this long apart, or another member's change.
const VERSION_GAP: i64 = 5 * 60;
const MAX_TITLE: usize = 100;
const MAX_PAGES: usize = 500;
const MAX_UPDATE_BYTES: usize = 512 * 1024;
const MAX_COMMENT: usize = 2000;

fn b64() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::STANDARD
}

/// The page a document makes, as text: each paragraph a line.
pub fn text_of(doc: &Doc) -> String {
    let root = doc.get_or_insert_text("content");
    let txn = doc.transact();
    root.diff(&txn, YChange::identity)
        .into_iter()
        .filter_map(|d| match d.insert {
            Out::YXmlText(paragraph) => Some(paragraph.get_string(&txn)),
            Out::YText(paragraph) => Some(paragraph.get_string(&txn)),
            Out::Any(Any::String(text)) => Some(text.to_string()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A document from what a page holds (one Yjs update), or an empty one.
fn doc_from(state: Option<&[u8]>) -> anyhow::Result<Doc> {
    let doc = Doc::new();
    if let Some(state) = state {
        let update = Update::decode_v1(state)?;
        doc.transact_mut().apply_update(update)?;
    }
    Ok(doc)
}

fn encoded(doc: &Doc) -> Vec<u8> {
    doc.transact().encode_state_as_update_v1(&StateVector::default())
}

/// The change that makes `doc` say `text` (each line a paragraph), made as Yjs
/// client `client`: a restore.
fn saying(doc: &Doc, text: &str) -> Vec<u8> {
    let root = doc.get_or_insert_text("content");
    let before = doc.transact().state_vector();
    {
        let mut txn = doc.transact_mut();
        let len = root.len(&txn);
        root.remove_range(&mut txn, 0, len);
        for (n, paragraph) in text.split('\n').enumerate() {
            let embedded = root.insert_embed(&mut txn, n as u32, XmlTextPrelim::new(paragraph));
            embedded.insert_attribute(&mut txn, "type", "paragraph");
        }
    }
    doc.transact().encode_state_as_update_v1(&before)
}

impl Community {
    fn wiki_channel(&self, did: &str, id: Option<&str>) -> anyhow::Result<Option<Channel>> {
        let Some(channel) = id.map(|id| self.store.channel(id)).transpose()?.flatten().filter(|c| c.wiki) else { return Ok(None) };
        Ok(self.sees_id(did, &channel.id)?.then_some(channel))
    }

    /// The page `id` and its channel, if `did` sees it.
    fn wiki_page(&self, did: &str, id: Option<&str>) -> anyhow::Result<Option<(WikiPage, Channel)>> {
        let Some(page) = id.map(|id| self.store.wiki_page(id)).transpose()?.flatten().filter(|p| !p.deleted) else { return Ok(None) };
        Ok(self.wiki_channel(did, Some(&page.channel))?.map(|channel| (page, channel)))
    }

    fn pages_body(&self, channel: &Channel) -> anyhow::Result<Value> {
        let pages: Vec<Value> = self
            .store
            .wiki_pages(&channel.id)?
            .into_iter()
            .filter(|p| !p.deleted)
            .map(|p| {
                let mut page = json!({ "id": p.id, "title": p.title, "position": p.position, "updated_at": p.updated_at });
                if let Some(parent) = &p.parent {
                    page["parent"] = json!(parent);
                }
                page
            })
            .collect();
        Ok(json!({ "channel": channel.id, "pages": pages }))
    }

    /// Who has `page` open now. Whoever made the change too: an account's devices
    /// share its DID, so leaving it out left their other devices behind (seen on a
    /// phone and a second device of its account). The device it came from gets it
    /// back, which changes nothing there: Yjs takes an update or an awareness state
    /// it already has as nothing new, and comments come whole.
    fn open_on(&self, page: &str, now: i64) -> Vec<String> {
        let mut open = self.wiki_open.lock().unwrap_or_else(|p| p.into_inner());
        let Some(here) = open.get_mut(page) else { return Vec::new() };
        here.retain(|_, at| *at > now - OPEN_FOR);
        here.keys().cloned().collect()
    }

    fn comments_body(&self, page: &str, now: i64) -> anyhow::Result<Value> {
        let comments: Vec<Value> = self
            .store
            .wiki_comments(page)?
            .into_iter()
            .map(|c| {
                let mut comment = json!({ "id": c.id, "text": c.text, "by": self.store.member_id(&c.did, now).unwrap_or_default(), "at": c.at });
                for (key, value) in [("start", &c.start), ("end", &c.end), ("quote", &c.quote), ("reply_to", &c.reply_to)] {
                    if let Some(value) = value {
                        comment[key] = json!(value);
                    }
                }
                if c.resolved {
                    comment["resolved"] = json!(true);
                }
                comment
            })
            .collect();
        Ok(json!({ "page": page, "comments": comments }))
    }

    /// The messages of wiki channels, from a member.
    pub fn handle_wiki_message(&self, member: &Member, message: &Value, now: i64) -> anyhow::Result<Option<Outcome>> {
        let Some(kind) = message["type"].as_str().and_then(|t| t.strip_prefix(P)).filter(|k| k.starts_with("wiki-")) else { return Ok(None) };
        let body = &message["body"];
        let did = member.did.as_str();
        let no_page = || refuse(message, "e.p.msg.unknown-page", "There is no such page.").map(Some);
        let not_allowed = |why: &str| refuse(message, "e.p.trust.not-authorized", why).map(Some);
        match kind {
            "wiki-pages-request" => {
                let Some(channel) = self.wiki_channel(did, body["channel"].as_str())? else { return refuse(message, "e.p.msg.unknown-channel", "There is no such wiki.").map(Some) };
                Ok(Some(Outcome::reply(reply_to(message, &format!("{P}wiki-pages"), self.pages_body(&channel)?))))
            }
            "wiki-create-page" | "wiki-update-page" | "wiki-delete-page" => {
                // One page change at a time, as one text change: two re-parents at
                // once could each pass the check below and together make a loop
                // (security review 2026-12, STORM-14); two creations, pass the cap.
                let _writing = self.wiki_writing.lock().unwrap_or_else(|p| p.into_inner());
                let (mut page, channel) = if kind == "wiki-create-page" {
                    let Some(channel) = self.wiki_channel(did, body["channel"].as_str())? else { return refuse(message, "e.p.msg.unknown-channel", "There is no such wiki.").map(Some) };
                    if self.store.wiki_pages(&channel.id)?.iter().filter(|p| !p.deleted).count() >= MAX_PAGES {
                        return refuse(message, "e.p.msg.too-many", "A wiki holds 500 pages at most.").map(Some);
                    }
                    let page = WikiPage { id: uuid::Uuid::new_v4().simple().to_string()[..16].to_string(), channel: channel.id.clone(), parent: None, title: String::new(), position: now, created_by: did.into(), created_at: now, updated_at: now, deleted: false };
                    (page, channel)
                } else {
                    match self.wiki_page(did, body["page"].as_str())? {
                        Some(found) => found,
                        None => return no_page(),
                    }
                };
                if !self.may_in(did, &channel, "post")? {
                    return not_allowed("Editing this wiki takes posting in it.");
                }
                if kind == "wiki-delete-page" {
                    page.deleted = true;
                } else {
                    if kind == "wiki-create-page" {
                        page.title = line(&body["title"], MAX_TITLE).unwrap_or_else(|| "Untitled".into());
                    } else if let Some(title) = body.get("title") {
                        match line(title, MAX_TITLE) {
                            Some(title) => page.title = title,
                            None => return refuse(message, "e.p.msg.empty", "A page needs a title.").map(Some),
                        }
                    }
                    if let Some(parent) = body.get("parent") {
                        page.parent = match parent.as_str() {
                            // Under a page of the same wiki, and never under itself or its own.
                            // (A wiki has at most MAX_PAGES pages, so a walk up any longer is
                            // going round a loop already there, which nothing is put under.)
                            Some(id) => {
                                let mut at = Some(id.to_string());
                                let mut steps = 0;
                                while let Some(up) = at {
                                    steps += 1;
                                    if up == page.id || steps > MAX_PAGES {
                                        return refuse(message, "e.p.msg.unknown-page", "A page can't be under itself.").map(Some);
                                    }
                                    at = self.store.wiki_page(&up)?.filter(|p| p.channel == channel.id && !p.deleted).and_then(|p| p.parent);
                                }
                                if self.store.wiki_page(id)?.is_none_or(|p| p.channel != channel.id || p.deleted) {
                                    return no_page();
                                }
                                Some(id.to_string())
                            }
                            None => None,
                        };
                    }
                    if let Some(position) = body["position"].as_i64() {
                        page.position = position;
                    }
                }
                page.updated_at = now;
                self.store.save_wiki_page(&page)?;
                self.audit(now, did, &format!("wiki.{}", kind.trim_start_matches("wiki-").trim_end_matches("-page")), Some(&page.id), Some(json!({ "title": page.title })));
                let pages = self.pages_body(&channel)?;
                let mut outcome = Outcome::reply(reply_to(message, &format!("{P}wiki-pages"), pages.clone()));
                if kind == "wiki-create-page" {
                    if let Some(reply) = outcome.reply.as_mut() {
                        reply["body"]["created"] = json!(page.id);
                    }
                }
                for other in self.store.joined()?.into_iter().filter(|m| m.did != did) {
                    if self.sees_id(&other.did, &channel.id)? {
                        outcome.notices.push((other.did, json!({ "type": format!("{P}wiki-pages"), "id": uuid::Uuid::new_v4().to_string(), "body": pages })));
                    }
                }
                Ok(Some(outcome))
            }
            "wiki-page-request" => {
                let Some((page, _)) = self.wiki_page(did, body["page"].as_str())? else { return no_page() };
                let (state, seq) = self.store.wiki_state(&page.id)?.unwrap_or_default();
                let clients: Vec<Value> = self.store.wiki_clients(&page.id)?.into_iter().map(|(client, who)| json!({ "client": client, "member": self.store.member_id(&who, now).unwrap_or_default() })).collect();
                Ok(Some(Outcome::reply(reply_to(message, &format!("{P}wiki-page"), json!({ "page": page.id, "state": b64().encode(&state), "seq": seq, "clients": clients })))))
            }
            "wiki-update" => {
                let Some((mut page, channel)) = self.wiki_page(did, body["page"].as_str())? else { return no_page() };
                if !self.may_in(did, &channel, "post")? {
                    return not_allowed("Editing this wiki takes posting in it.");
                }
                let bytes = match body["update"].as_str().map(|u| b64().decode(u)) {
                    Some(Ok(bytes)) if bytes.len() <= MAX_UPDATE_BYTES => bytes,
                    _ => return refuse(message, "e.p.msg.invalid-update", "That isn't a Yjs update.").map(Some),
                };
                let Ok(update) = Update::decode_v1(&bytes) else { return refuse(message, "e.p.msg.invalid-update", "That isn't a Yjs update.").map(Some) };
                // One change at a time: each reads the page, applies itself and writes
                // it back whole (and takes its client id on the first), so two at once
                // would both be numbered next and the later would write over the
                // earlier (seen: a fast typist's second send refused as a duplicate,
                // and those keys lost).
                let _writing = self.wiki_writing.lock().unwrap_or_else(|p| p.into_inner());
                // Every client whose text it brings is the sender's on this page.
                let clients: Vec<u64> = update.state_vector().iter().map(|(client, _)| client.get()).collect();
                for client in &clients {
                    match self.store.wiki_client(&page.id, *client)? {
                        Some(holder) if holder != did => return refuse(message, "e.p.msg.not-your-client", "That Yjs client id is someone else's on this page.").map(Some),
                        Some(_) => {}
                        None => self.store.add_wiki_client(&page.id, *client, did)?,
                    }
                }
                let (state, seq) = self.store.wiki_state(&page.id)?.unwrap_or_default();
                let doc = doc_from((!state.is_empty()).then_some(state.as_slice()))?;
                if doc.transact_mut().apply_update(update).is_err() {
                    return refuse(message, "e.p.msg.invalid-update", "That update doesn't apply.").map(Some);
                }
                let seq = seq + 1;
                let state = encoded(&doc);
                self.store.add_wiki_update(&page.id, seq, &bytes, did, now)?;
                self.store.set_wiki_state(&page.id, &state, seq)?;
                keep_change(&self.store, &page.id, &Change { seq, did, at: now, restored: false }, &doc, Some(&state))?;
                page.updated_at = now;
                self.store.save_wiki_page(&page)?;
                let by = self.store.member_id(did, now)?;
                let mut outcome = Outcome::reply(reply_to(message, &format!("{P}wiki-updated"), json!({ "page": page.id, "seq": seq })));
                for other in self.open_on(&page.id, now) {
                    outcome.live_to.push((other, json!({ "type": format!("{P}wiki-update"), "id": uuid::Uuid::new_v4().to_string(), "body": { "page": page.id, "update": body["update"], "seq": seq, "by": by, "clients": clients } })));
                }
                Ok(Some(outcome))
            }
            "wiki-awareness" => {
                let Some((page, _)) = self.wiki_page(did, body["page"].as_str())? else { return no_page() };
                let state = body["state"].as_str().filter(|s| s.len() <= 16 * 1024).unwrap_or_default();
                self.wiki_open.lock().unwrap_or_else(|p| p.into_inner()).entry(page.id.clone()).or_default().insert(did.to_string(), now);
                let by = self.store.member_id(did, now)?;
                let mut outcome = Outcome::default();
                for other in self.open_on(&page.id, now) {
                    outcome.live_to.push((other, json!({ "type": format!("{P}wiki-awareness"), "id": uuid::Uuid::new_v4().to_string(), "body": { "page": page.id, "state": state, "by": by } })));
                }
                Ok(Some(outcome))
            }
            "wiki-history-request" => {
                let Some((page, _)) = self.wiki_page(did, body["page"].as_str())? else { return no_page() };
                // A page of it at a time, as Wikipedia's: a history has no end,
                // and reading it costs what the page shown does (STORM-R8). With no
                // `limit` (an app from before), the newest page.
                let limit = body["limit"].as_u64().map_or(HISTORY_PAGE, |l| l.clamp(1, HISTORY_PAGE as u64) as usize);
                let before = body["before"].as_i64();
                let mut rows = self.store.wiki_versions_before(&page.id, before, limit as i64 + 1)?;
                let more = rows.len() > limit;
                rows.truncate(limit);
                let versions: Vec<Value> = rows.into_iter().map(|(seq, at, who)| json!({ "seq": seq, "at": at, "by": self.store.member_id(&who, now).unwrap_or_default() })).collect();
                Ok(Some(Outcome::reply(reply_to(message, &format!("{P}wiki-history"), json!({ "page": page.id, "versions": versions, "more": more })))))
            }
            "wiki-blame-request" => {
                let Some((page, _)) = self.wiki_page(did, body["page"].as_str())? else { return no_page() };
                let newest = self.store.wiki_last_version(&page.id)?;
                // Worked out once for each state of the page, and kept; and from the
                // versions kept, not by replaying the history: the version before
                // the newest knows who wrote each of its lines, so it costs one
                // diff (security review 2026-12 (re-review), STORM-R8). The server
                // runs it off the runtime's threads, a few at once (server.rs,
                // `BLAMES`).
                let latest = newest.as_ref().map_or(0, |version| version.seq);
                let kept = self.wiki_blames.lock().unwrap_or_else(|p| p.into_inner()).get(&page.id).filter(|(seq, _)| *seq == latest).map(|(_, lines)| std::sync::Arc::clone(lines));
                let blamed = match kept {
                    Some(lines) => lines,
                    None => {
                        let lines: Vec<BlameLine> = match &newest {
                            Some(version) => {
                                let by = blamed(&self.store, &page.id, version, std::time::Instant::now() + BLAME_TIME, false)?;
                                version.text.split('\n').map(str::to_string).zip(by).collect()
                            }
                            None => Vec::new(),
                        };
                        let lines = std::sync::Arc::new(lines);
                        let mut blames = self.wiki_blames.lock().unwrap_or_else(|p| p.into_inner());
                        if blames.len() >= BLAMES_KEPT && !blames.contains_key(&page.id) {
                            blames.clear();
                        }
                        blames.insert(page.id.clone(), (latest, std::sync::Arc::clone(&lines)));
                        lines
                    }
                };
                let lines: Vec<Value> = blamed
                    .iter()
                    .map(|(text, by)| match by {
                        Some((seq, at, who)) => json!({ "text": text, "seq": seq, "at": at, "by": self.store.member_id(&who, now).unwrap_or_default() }),
                        None => json!({ "text": text }),
                    })
                    .collect();
                Ok(Some(Outcome::reply(reply_to(message, &format!("{P}wiki-blame"), json!({ "page": page.id, "lines": lines })))))
            }
            "wiki-version-request" | "wiki-restore" => {
                let Some((mut page, channel)) = self.wiki_page(did, body["page"].as_str())? else { return no_page() };
                let Some(seq) = body["seq"].as_i64().filter(|s| *s >= 0) else { return no_page() };
                let text = text_at(&self.store, &page.id, seq)?;
                if kind == "wiki-version-request" {
                    return Ok(Some(Outcome::reply(reply_to(message, &format!("{P}wiki-version"), json!({ "page": page.id, "seq": seq, "text": text })))));
                }
                if !self.may_in(did, &channel, "manage_messages")? {
                    return not_allowed("Restoring a version takes managing posts in the wiki.");
                }
                // As a change of the restorer's, by a client id of theirs alone; one
                // change at a time, as an edit is.
                let _writing = self.wiki_writing.lock().unwrap_or_else(|p| p.into_inner());
                let (state, last) = self.store.wiki_state(&page.id)?.unwrap_or_default();
                let doc = doc_from((!state.is_empty()).then_some(state.as_slice()))?;
                let client = loop {
                    let candidate = u64::from(uuid::Uuid::new_v4().as_u128() as u32) & 0x3FFF_FFFF;
                    if self.store.wiki_client(&page.id, candidate)?.is_none() {
                        break candidate;
                    }
                };
                let restoring = Doc::with_client_id(client);
                restoring.transact_mut().apply_update(Update::decode_v1(&encoded(&doc))?)?;
                let change = saying(&restoring, &text);
                self.store.add_wiki_client(&page.id, client, did)?;
                doc.transact_mut().apply_update(Update::decode_v1(&change)?)?;
                let seq_now = last + 1;
                let state = encoded(&doc);
                self.store.add_wiki_update(&page.id, seq_now, &change, did, now)?;
                self.store.add_wiki_restore(&page.id, seq_now)?;
                self.store.set_wiki_state(&page.id, &state, seq_now)?;
                keep_change(&self.store, &page.id, &Change { seq: seq_now, did, at: now, restored: true }, &doc, Some(&state))?;
                page.updated_at = now;
                self.store.save_wiki_page(&page)?;
                self.audit(now, did, "wiki.restore", Some(&page.id), Some(json!({ "seq": seq })));
                let by = self.store.member_id(did, now)?;
                let encoded_change = b64().encode(&change);
                let mut outcome = Outcome::reply(reply_to(message, &format!("{P}wiki-updated"), json!({ "page": page.id, "seq": seq_now, "update": encoded_change })));
                for other in self.open_on(&page.id, now) {
                    outcome.live_to.push((other, json!({ "type": format!("{P}wiki-update"), "id": uuid::Uuid::new_v4().to_string(), "body": { "page": page.id, "update": encoded_change, "seq": seq_now, "by": by, "clients": [client] } })));
                }
                Ok(Some(outcome))
            }
            "wiki-comment" | "wiki-resolve" | "wiki-delete-comment" | "wiki-comments-request" => {
                let page_id = match kind {
                    "wiki-comment" | "wiki-comments-request" => body["page"].as_str().map(str::to_string),
                    _ => body["comment"].as_str().map(|c| self.store.wiki_comment(c)).transpose()?.flatten().map(|c| c.page),
                };
                let Some((page, channel)) = self.wiki_page(did, page_id.as_deref())? else { return no_page() };
                match kind {
                    "wiki-comment" => {
                        if !self.may_in(did, &channel, "post")? {
                            return not_allowed("Commenting takes posting in the wiki.");
                        }
                        let text = body["text"].as_str().map(str::trim).filter(|t| !t.is_empty() && t.chars().count() <= MAX_COMMENT);
                        let Some(text) = text else { return refuse(message, "e.p.msg.empty", "A comment says something, in up to 2,000 characters.").map(Some) };
                        let reply_to_id = body["reply_to"].as_str().filter(|r| self.store.wiki_comment(r).ok().flatten().is_some_and(|c| c.page == page.id)).map(str::to_string);
                        let anchor = |v: &Value| v.as_str().filter(|s| s.len() <= 512).map(str::to_string);
                        if reply_to_id.is_none() && (anchor(&body["start"]).is_none() || anchor(&body["end"]).is_none()) {
                            return refuse(message, "e.p.msg.unknown-comment", "A comment is on a stretch of text, or answers another.").map(Some);
                        }
                        let comment = WikiComment {
                            id: uuid::Uuid::new_v4().simple().to_string()[..16].to_string(),
                            page: page.id.clone(),
                            start: anchor(&body["start"]),
                            end: anchor(&body["end"]),
                            quote: body["quote"].as_str().map(|q| q.chars().take(200).collect()),
                            text: text.to_string(),
                            did: did.to_string(),
                            at: now,
                            reply_to: reply_to_id,
                            resolved: false,
                        };
                        self.store.save_wiki_comment(&comment)?;
                    }
                    "wiki-resolve" | "wiki-delete-comment" => {
                        let Some(mut comment) = body["comment"].as_str().map(|c| self.store.wiki_comment(c)).transpose()?.flatten() else {
                            return refuse(message, "e.p.msg.unknown-comment", "There is no such comment.").map(Some);
                        };
                        let moderator = self.may_in(did, &channel, "manage_messages")?;
                        if kind == "wiki-delete-comment" {
                            if comment.did != did && !moderator {
                                return not_allowed("A comment is deleted by whoever wrote it, or a moderator.");
                            }
                            self.store.delete_wiki_comment(&comment.id)?;
                        } else {
                            if !self.may_in(did, &channel, "post")? {
                                return not_allowed("Resolving takes posting in the wiki.");
                            }
                            comment.resolved = body["resolved"] != false;
                            self.store.save_wiki_comment(&comment)?;
                        }
                    }
                    _ => {}
                }
                let comments = self.comments_body(&page.id, now)?;
                let mut outcome = Outcome::reply(reply_to(message, &format!("{P}wiki-comments"), comments.clone()));
                if kind != "wiki-comments-request" {
                    for other in self.open_on(&page.id, now) {
                        outcome.live_to.push((other, json!({ "type": format!("{P}wiki-comments"), "id": uuid::Uuid::new_v4().to_string(), "body": comments })));
                    }
                }
                Ok(Some(outcome))
            }
            _ => Ok(None),
        }
    }

    /// A wiki page as it now reads, for the web view.
    pub fn wiki_text(&self, page: &str) -> anyhow::Result<String> {
        let (state, _) = self.store.wiki_state(page)?.unwrap_or_default();
        Ok(text_of(&doc_from((!state.is_empty()).then_some(state.as_slice()))?))
    }
}

/// Pages open, by page, each with who has it open and since when they last said.
pub type OpenPages = std::sync::Mutex<HashMap<String, HashMap<String, i64>>>;

/// A line of a page's blame: its text, and the version (number, time, sender) it
/// is from.
pub type BlameLine = (String, Option<(i64, i64, String)>);

/// Each page's blame as last worked out, by page: for the change numbered, and
/// good until another comes (STORM-R8).
pub type Blames = std::sync::Mutex<HashMap<String, (i64, std::sync::Arc<Vec<BlameLine>>)>>;

/// How many pages' blames are kept at once, in one community.
const BLAMES_KEPT: usize = 32;

/// `wiki-blame-request`, which the server answers off the runtime's threads.
pub const BLAME_REQUEST: &str = "https://wyvrn.app/community/1.0/wiki-blame-request";

/// Changes to a page and old versions of it, which the server also takes off the
/// runtime's threads: a change may close a version and diff it, and an old
/// version is worked out from a kept document and up to `CHECKPOINT_EVERY`
/// changes (STORM-R8).
pub const OFF_RUNTIME: [&str; 3] = ["https://wyvrn.app/community/1.0/wiki-update", "https://wyvrn.app/community/1.0/wiki-restore", "https://wyvrn.app/community/1.0/wiki-version-request"];

/// How many blames may be worked out at once in this process (every Storm a host
/// serves): each reads two versions and diffs them, for up to `BLAME_TIME`
/// (security review 2026-12 (re-review), STORM-R8).
pub static BLAMES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

/// How many versions a page of a page's history holds at most, and with no
/// `limit` asked for.
pub const HISTORY_PAGE: usize = 50;

/// A page's document is kept every this many changes: any change is worked out
/// from the kept one at or before it and at most this many changes after.
pub const CHECKPOINT_EVERY: i64 = 50;

/// How long working out who wrote each line of a version may take as it is
/// closed by the next: a change waits on it (`wiki_writing`), so less than a
/// request's `BLAME_TIME`.
const CLOSE_BLAME_TIME: std::time::Duration = std::time::Duration::from_millis(250);

/// A change to a page, as `keep_change` takes it.
pub struct Change<'a> {
    pub seq: i64,
    pub did: &'a str,
    pub at: i64,
    pub restored: bool,
}

/// Keeps change `change` (already kept itself, and applied to `doc`) in the
/// page's versions: it joins the newest, one member's changes close together, or
/// starts another, which closes the newest and works out who wrote its lines.
/// Every `CHECKPOINT_EVERY` changes, the document is kept too (`state` if it
/// is at hand). A restore is a version of its own, so what it undid stays in the
/// history to go back to, and what is written after it isn't hidden in it either.
pub fn keep_change(store: &Store, page: &str, change: &Change, doc: &Doc, state: Option<&[u8]>) -> anyhow::Result<()> {
    if change.seq % CHECKPOINT_EVERY == 0 {
        match state {
            Some(state) => store.add_wiki_checkpoint(page, change.seq, state)?,
            None => store.add_wiki_checkpoint(page, change.seq, &encoded(doc))?,
        }
    }
    let text = text_of(doc);
    match store.wiki_last_version(page)? {
        Some(last) if !change.restored && !last.restored && last.did == change.did && change.at - last.at < VERSION_GAP => {
            store.grow_wiki_version(page, last.first_seq, change.seq, change.at, &text)?;
        }
        last => {
            if let Some(last) = last.filter(|last| last.blame.is_none()) {
                blamed(store, page, &last, std::time::Instant::now() + CLOSE_BLAME_TIME, true)?;
            }
            let version = WikiVersion { first_seq: change.seq, seq: change.seq, at: change.at, did: change.did.to_string(), restored: change.restored, text, blame: None };
            store.add_wiki_version(page, &version)?;
        }
    }
    Ok(())
}

/// What `page` said after change `seq`: a version's text as kept, or worked out
/// from the document kept at or before it and the changes after (at most
/// `CHECKPOINT_EVERY`), never from the whole history.
pub fn text_at(store: &Store, page: &str, seq: i64) -> anyhow::Result<String> {
    if let Some(version) = store.wiki_version_at(page, seq)? {
        return Ok(version.text);
    }
    let (from, state) = store.wiki_checkpoint_at_or_before(page, seq)?.unwrap_or_default();
    let doc = doc_from((!state.is_empty()).then_some(state.as_slice()))?;
    for (_, update, _, _) in store.wiki_updates_between(page, from, seq, CHECKPOINT_EVERY)? {
        if let Ok(update) = Update::decode_v1(&update) {
            let _ = doc.transact_mut().apply_update(update);
        }
    }
    Ok(text_of(&doc))
}

/// The versions of a store from before they were kept, or of one stopped
/// between keeping a change and its version, kept from their pages' changes:
/// once, as the community opens (a page's whole history replayed this once).
pub fn keep_versions_from_before(store: &Store) -> anyhow::Result<usize> {
    let pages = store.wiki_pages_unversioned()?;
    for page in &pages {
        store.forget_wiki_versions(page)?;
        let restores: std::collections::HashSet<i64> = store.wiki_restores(page)?.into_iter().collect();
        let doc = Doc::new();
        let mut after = 0;
        loop {
            let changes = store.wiki_updates_between(page, after, i64::MAX, 500)?;
            if changes.is_empty() {
                break;
            }
            for (seq, update, did, at) in changes {
                if let Ok(update) = Update::decode_v1(&update) {
                    let _ = doc.transact_mut().apply_update(update);
                }
                keep_change(store, page, &Change { seq, did: &did, at, restored: restores.contains(&seq) }, &doc, None)?;
                after = seq;
            }
        }
    }
    Ok(pages.len())
}

/// A version as a line of blame names it: its number, time and sender.
type By = (i64, i64, String);

/// Who wrote each line of a version, as kept: the versions named once, and each
/// line's index among them (or `null`).
fn blame_json(lines: &[Option<By>]) -> String {
    let mut named: Vec<&By> = Vec::new();
    let mut index: HashMap<i64, usize> = HashMap::new();
    let of: Vec<Option<usize>> = lines
        .iter()
        .map(|by| {
            by.as_ref().map(|by| {
                *index.entry(by.0).or_insert_with(|| {
                    named.push(by);
                    named.len() - 1
                })
            })
        })
        .collect();
    json!({ "v": named.iter().map(|(seq, at, did)| json!([seq, at, did])).collect::<Vec<_>>(), "l": of }).to_string()
}

fn blame_from_json(kept: &str) -> Option<Vec<Option<By>>> {
    let kept: Value = serde_json::from_str(kept).ok()?;
    let named: Vec<By> = kept["v"].as_array()?.iter().map(|v| Some((v[0].as_i64()?, v[1].as_i64()?, v[2].as_str()?.to_string()))).collect::<Option<_>>()?;
    kept["l"].as_array()?.iter().map(|l| if l.is_null() { Some(None) } else { named.get(l.as_u64()? as usize).cloned().map(Some) }).collect()
}

/// Who wrote each line of `version`, from who wrote each line of the one before
/// (kept as it was closed) and the two texts: one diff. Should the one before
/// not know (a store whose blame was lost), each before it that doesn't is
/// worked out in turn, oldest first, and kept. `keep` keeps `version`'s too:
/// only for a closed version, as the newest still grows.
fn blamed(store: &Store, page: &str, version: &WikiVersion, deadline: std::time::Instant, keep: bool) -> anyhow::Result<Vec<Option<By>>> {
    if let Some(lines) = version.blame.as_deref().and_then(blame_from_json) {
        return Ok(lines);
    }
    let mut unknown = vec![version.clone()];
    let mut base: Option<(String, Vec<Option<By>>)> = None;
    while let Some(before) = store.wiki_version_before(page, unknown.last().map_or(0, |v| v.first_seq))? {
        if let Some(lines) = before.blame.as_deref().and_then(blame_from_json) {
            base = Some((before.text, lines));
            break;
        }
        unknown.push(before);
    }
    let mut first = base.is_none();
    let (mut text, mut lines) = base.unwrap_or_default();
    while let Some(next) = unknown.pop() {
        let by = (next.seq, next.at, next.did.clone());
        let old: Vec<(&str, Option<By>)> = if first { Vec::new() } else { text.split('\n').zip(lines.iter().cloned().chain(std::iter::repeat(None))).collect() };
        lines = blame_step(&old, &next.text, &by, deadline);
        if !unknown.is_empty() || keep {
            store.set_wiki_version_blame(page, next.first_seq, &blame_json(&lines))?;
        }
        text = next.text;
        first = false;
    }
    Ok(lines)
}

/// Who wrote each line of a page, as git blame says it (asked 2026-11-21: Yjs's
/// own record of which client inserted a piece gave Bob's line to Yuki, since
/// joining or splitting paragraphs inserts their text again). A version's text is
/// diffed by lines against the one before (Myers, as git diff), `old` its lines
/// with whose each is, and a line added or changed is the version's (`by`); a line
/// kept keeps whose it was. Diffing is O((N+M)·D): past `deadline`, what isn't the
/// same at the start and the end is the new version's (security review 2026-12,
/// STORM-4).
fn blame_step(old: &[(&str, Option<By>)], new_text: &str, by: &By, deadline: std::time::Instant) -> Vec<Option<By>> {
    use similar::{capture_diff_slices_deadline, Algorithm, DiffOp};
    let new: Vec<&str> = new_text.split('\n').collect();
    let old_lines: Vec<&str> = old.iter().map(|(line, _)| *line).collect();
    let mut blamed: Vec<Option<By>> = Vec::with_capacity(new.len());
    for op in capture_diff_slices_deadline(Algorithm::Myers, &old_lines, &new, Some(deadline)) {
        match op {
            DiffOp::Equal { old_index, len, .. } => blamed.extend((0..len).map(|i| old[old_index + i].1.clone())),
            DiffOp::Insert { new_len, .. } | DiffOp::Replace { new_len, .. } => blamed.extend((0..new_len).map(|_| Some(by.clone()))),
            DiffOp::Delete { .. } => {}
        }
    }
    blamed
}

/// How long working out a page's blame on request may take.
const BLAME_TIME: std::time::Duration = std::time::Duration::from_secs(2);

#[cfg(test)]
mod tests {
    use super::*;
    use yrs::Text;

    /// A page as slate-yjs makes one: paragraphs embedded in `content`.
    fn page(lines: &[&str]) -> Doc {
        let doc = Doc::with_client_id(1);
        let root = doc.get_or_insert_text("content");
        {
            let mut txn = doc.transact_mut();
            for (n, line) in lines.iter().enumerate() {
                let p = root.insert_embed(&mut txn, n as u32, XmlTextPrelim::new(*line));
                p.insert_attribute(&mut txn, "type", "paragraph");
            }
        }
        doc
    }

    #[test]
    fn a_page_reads_as_its_paragraphs_and_is_made_to_say_an_old_version() {
        let doc = page(&["# Rules", "Be kind"]);
        assert_eq!(text_of(&doc), "# Rules\nBe kind");
        // Edited elsewhere, and the edit brought here as an update.
        let other = Doc::with_client_id(2);
        other.transact_mut().apply_update(Update::decode_v1(&encoded(&doc)).unwrap()).unwrap();
        let before = other.transact().state_vector();
        {
            let root = other.get_or_insert_text("content");
            let mut txn = other.transact_mut();
            let p = root.insert_embed(&mut txn, 2, XmlTextPrelim::new("No spam"));
            p.insert_attribute(&mut txn, "type", "paragraph");
        }
        let change = other.transact().encode_state_as_update_v1(&before);
        doc.transact_mut().apply_update(Update::decode_v1(&change).unwrap()).unwrap();
        assert_eq!(text_of(&doc), "# Rules\nBe kind\nNo spam");
        // Made to say the first again, by a client of its own.
        let restorer = Doc::with_client_id(3);
        restorer.transact_mut().apply_update(Update::decode_v1(&encoded(&doc)).unwrap()).unwrap();
        let back = saying(&restorer, "# Rules\nBe kind");
        doc.transact_mut().apply_update(Update::decode_v1(&back).unwrap()).unwrap();
        assert_eq!(text_of(&doc), "# Rules\nBe kind");
        assert_eq!(Update::decode_v1(&back).unwrap().state_vector().iter().map(|(c, _)| c.get()).collect::<Vec<_>>(), vec![3]);
    }

    #[test]
    fn blame_past_its_time_stops_diffing_line_by_line() {
        // Security review 2026-12, STORM-4: diffing a version had no bound. Past
        // the deadline, a version's lines between what is the same at the start
        // and the end are all its own, without looking further: the middle line
        // kept is credited to it too.
        let (bob, yuki) = ((1, 100, "bob".to_string()), (2, 200, "yuki".to_string()));
        let old: Vec<(&str, Option<By>)> = ["top", "x", "kept", "y"].into_iter().map(|line| (line, Some(bob.clone()))).collect();
        let seqs = |lines: Vec<Option<By>>| lines.into_iter().map(|by| by.map(|v| v.0)).collect::<Vec<_>>();
        let far = std::time::Instant::now() + std::time::Duration::from_secs(60);
        assert_eq!(seqs(blame_step(&old, "top\na\nkept\nb", &yuki, far)), [Some(1), Some(2), Some(1), Some(2)]);
        assert_eq!(seqs(blame_step(&old, "top\na\nkept\nb", &yuki, std::time::Instant::now())), [Some(1), Some(2), Some(2), Some(2)]);
    }

    #[test]
    fn blame_credits_each_line_to_the_version_that_last_changed_it_whoever_reinserted_it() {
        let store = Store::in_memory().unwrap();
        let server = Doc::new();
        let mut seq = 0;
        let mut send = |update: &[u8], did: &str, at: i64| {
            server.transact_mut().apply_update(Update::decode_v1(update).unwrap()).unwrap();
            seq += 1;
            keep_change(&store, "p", &Change { seq, did, at, restored: false }, &server, None).unwrap();
        };
        // Bob writes two lines (version 1).
        let bob = page(&["Welcome to the handbook.", "Bob: say hello in #general first."]);
        let first = encoded(&bob);
        send(&first, "bob", 100);
        // Yuki's edit inserts every line again (as joining or splitting paragraphs
        // does), and adds one of hers (version 2): to Yjs, all of it is now hers.
        let yuki = Doc::with_client_id(7);
        yuki.transact_mut().apply_update(Update::decode_v1(&first).unwrap()).unwrap();
        let second = saying(&yuki, "Welcome to the handbook.\nBob: say hello in #general first.\nYuki, from the second device.");
        send(&second, "yuki", 200);
        // Bob changes his first line (version 3).
        let bob_again = Doc::with_client_id(1);
        bob_again.transact_mut().apply_update(Update::decode_v1(&first).unwrap()).unwrap();
        bob_again.transact_mut().apply_update(Update::decode_v1(&second).unwrap()).unwrap();
        let third = saying(&bob_again, "Welcome! Everyone can edit this page.\nBob: say hello in #general first.\nYuki, from the second device.");
        send(&third, "bob", 300);
        let newest = store.wiki_last_version("p").unwrap().unwrap();
        let far = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let by: Vec<Option<i64>> = blamed(&store, "p", &newest, far, false).unwrap().into_iter().map(|by| by.map(|v| v.0)).collect();
        assert_eq!(by, [Some(3), Some(1), Some(2)]);
        // The newest still grows: who wrote its lines isn't kept yet; the one
        // before's is, as it was closed.
        assert_eq!(store.wiki_last_version("p").unwrap().unwrap().blame, None);
        assert!(store.wiki_version_before("p", 3).unwrap().unwrap().blame.is_some());
    }

    /// A Storm with a wiki page, an owner and two members who write in it.
    struct Wiki {
        community: Community,
        page: String,
        now: i64,
    }

    const OWNER: &str = "did:example:owner";
    const BEA: &str = "did:example:bea";
    const CY: &str = "did:example:cy";

    impl Wiki {
        fn new() -> Self {
            Self::with(Store::in_memory().unwrap())
        }

        fn with(store: Store) -> Self {
            let community = Community::new(store, crate::config::CommunityConfig::default(), None).unwrap();
            let now = 1_800_000_000;
            community.store.admit(OWNER, crate::store::Role::Admin, now).unwrap();
            community.store.admit(BEA, crate::store::Role::Member, now).unwrap();
            community.store.admit(CY, crate::store::Role::Member, now).unwrap();
            community.store.add_channel("handbook", "handbook", "", OWNER, now).unwrap();
            community.store.set_wiki_channel("handbook").unwrap();
            let mut wiki = Self { community, page: String::new(), now };
            let made = wiki.ask(BEA, "wiki-create-page", json!({ "channel": "handbook", "title": "Rules" }));
            wiki.page = made["body"]["created"].as_str().expect("a page").to_string();
            wiki
        }

        fn ask(&self, did: &str, kind: &str, body: Value) -> Value {
            let member = self.community.store.member(did).unwrap().unwrap();
            let message = json!({ "type": format!("{P}{kind}"), "id": uuid::Uuid::new_v4().to_string(), "body": body });
            self.community.handle_wiki_message(&member, &message, self.now).unwrap().unwrap().reply.unwrap()
        }

        /// `n` changes: runs of three by one member (one version each), Bea's and
        /// Cy's in turn, each adding a line and, past 30, taking the oldest away.
        /// A minute between them; the owner restores an old version halfway.
        fn write(&mut self, n: usize) {
            let (bea, cy) = (Doc::with_client_id(11), Doc::with_client_id(22));
            let mut lines = 0u32;
            for i in 0..n {
                if i == n / 2 {
                    let restored = self.ask(OWNER, "wiki-restore", json!({ "page": self.page, "seq": (n / 4) as i64 }));
                    let change = b64().decode(restored["body"]["update"].as_str().expect("a restore")).unwrap();
                    for doc in [&bea, &cy] {
                        doc.transact_mut().apply_update(Update::decode_v1(&change).unwrap()).unwrap();
                    }
                    lines = text_of(&bea).split('\n').count() as u32;
                }
                let (did, doc, other) = if (i / 3) % 2 == 0 { (BEA, &bea, &cy) } else { (CY, &cy, &bea) };
                let before = doc.transact().state_vector();
                {
                    let root = doc.get_or_insert_text("content");
                    let mut txn = doc.transact_mut();
                    let p = root.insert_embed(&mut txn, lines, XmlTextPrelim::new(format!("change {i} by {did}")));
                    p.insert_attribute(&mut txn, "type", "paragraph");
                    lines += 1;
                    if lines > 30 {
                        root.remove_range(&mut txn, 0, 1);
                        lines -= 1;
                    }
                }
                let update = doc.transact().encode_state_as_update_v1(&before);
                other.transact_mut().apply_update(Update::decode_v1(&update).unwrap()).unwrap();
                self.now += 60;
                let sent = self.ask(did, "wiki-update", json!({ "page": self.page, "update": b64().encode(&update), "client": doc.client_id() }));
                assert!(sent["body"]["seq"].is_i64(), "{sent}");
            }
        }

        /// Every version, newest first, a page of history at a time.
        fn whole_history(&self, limit: Option<u64>) -> Vec<Value> {
            let mut all = Vec::new();
            let mut before: Option<i64> = None;
            loop {
                let mut body = json!({ "page": self.page });
                if let Some(limit) = limit {
                    body["limit"] = json!(limit);
                }
                if let Some(before) = before {
                    body["before"] = json!(before);
                }
                let answer = self.ask(BEA, "wiki-history-request", body)["body"].clone();
                let versions = answer["versions"].as_array().unwrap().clone();
                assert!(versions.len() <= limit.map_or(HISTORY_PAGE, |l| l as usize).min(HISTORY_PAGE));
                before = versions.last().and_then(|v| v["seq"].as_i64());
                all.extend(versions);
                if answer["more"] != true {
                    return all;
                }
            }
        }

        fn rows(&self, sql: &str) -> Vec<(i64, String, i64, String)> {
            self.community.store.db.lock().query(sql, wyvrn_service::params![self.page.as_str()], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))).unwrap()
        }

        fn blame(&self) -> Value {
            self.community.wiki_blames.lock().unwrap().clear();
            self.ask(CY, "wiki-blame-request", json!({ "page": self.page }))["body"]["lines"].clone()
        }
    }

    /// What the page's history was, worked out as before versions were kept: every
    /// change replayed, versions found from who sent each and when, each diffed
    /// against the one before. Each version (oldest first) with its text, and the
    /// page's blame now.
    fn replayed(wiki: &Wiki) -> (Vec<(i64, i64, String, String)>, Vec<(String, Option<i64>)>) {
        let changes = wiki.rows("SELECT seq, data, at, did FROM wiki_updates WHERE page = ?1 ORDER BY seq");
        let restores = wiki.community.store.wiki_restores(&wiki.page).unwrap();
        let doc = Doc::new();
        let mut versions: Vec<(i64, i64, String, String)> = Vec::new();
        let mut after_restore = false;
        for (seq, data, at, did) in changes {
            doc.transact_mut().apply_update(Update::decode_v1(&b64().decode(data).unwrap()).unwrap()).unwrap();
            let restore = restores.contains(&seq);
            let joins = !restore && !after_restore;
            after_restore = restore;
            match versions.last_mut() {
                Some(last) if joins && last.2 == did && at - last.1 < VERSION_GAP => (last.0, last.1, last.3) = (seq, at, text_of(&doc)),
                _ => versions.push((seq, at, did, text_of(&doc))),
            }
        }
        let far = std::time::Instant::now() + std::time::Duration::from_secs(600);
        let mut lines: Vec<Option<By>> = Vec::new();
        let mut text = String::new();
        for (n, (seq, at, did, now)) in versions.iter().enumerate() {
            let old: Vec<(&str, Option<By>)> = if n == 0 { Vec::new() } else { text.split('\n').zip(lines.iter().cloned()).collect() };
            lines = blame_step(&old, now, &(*seq, *at, did.clone()), far);
            text = now.clone();
        }
        (versions, text.split('\n').map(str::to_string).zip(lines.into_iter().map(|by| by.map(|v| v.0))).collect())
    }

    #[test]
    fn a_page_of_thousands_of_changes_pages_its_history_and_blames_and_shows_old_versions_from_what_is_kept() {
        // Security review 2026-12 (re-review), STORM-R8, as decided 2026-12-08:
        // no cap on a page's history, as Wikipedia has none, but reading it costs
        // what the page shown does.
        let mut wiki = Wiki::new();
        wiki.write(3000);
        let (versions, blame_then) = replayed(&wiki);
        assert!(versions.len() > 1000, "{}", versions.len());

        // Paged, newest first, nothing missed or twice, in pages of 50 or fewer.
        let seqs = |history: &[Value]| history.iter().map(|v| v["seq"].as_i64().unwrap()).collect::<Vec<_>>();
        let expected: Vec<i64> = versions.iter().rev().map(|v| v.0).collect();
        assert_eq!(seqs(&wiki.whole_history(None)), expected);
        assert_eq!(seqs(&wiki.whole_history(Some(7))), expected);
        // Asking for more than a page gets a page; an app from before (no limit)
        // the newest page, told there is more.
        let asked = wiki.ask(BEA, "wiki-history-request", json!({ "page": wiki.page, "limit": 100_000 }));
        assert_eq!(asked["body"]["versions"].as_array().unwrap().len(), HISTORY_PAGE);
        let first = wiki.ask(BEA, "wiki-history-request", json!({ "page": wiki.page }));
        assert_eq!(seqs(first["body"]["versions"].as_array().unwrap()), expected[..HISTORY_PAGE]);
        assert_eq!(first["body"]["versions"][0]["by"], wiki.community.store.member_id(CY, wiki.now).unwrap());
        assert_eq!(first["body"]["more"], true);
        let last = wiki.ask(BEA, "wiki-history-request", json!({ "page": wiki.page, "before": expected[expected.len() - 3] }));
        assert_eq!((seqs(last["body"]["versions"].as_array().unwrap()), last["body"]["more"].clone()), (expected[expected.len() - 2..].to_vec(), json!(false)));

        // Every change but the few after a kept document thrown away: blame and
        // an old version are worked out all the same, so neither reads them.
        let newest = *expected.first().unwrap();
        let inside = 1001; // within one of the runs of three: no version ends there
        assert!(!expected.contains(&inside));
        let doc = Doc::new();
        for (_, data, _, _) in wiki.rows("SELECT seq, data, at, did FROM wiki_updates WHERE page = ?1 AND seq <= 1001 ORDER BY seq") {
            doc.transact_mut().apply_update(Update::decode_v1(&b64().decode(data).unwrap()).unwrap()).unwrap();
        }
        let then = text_of(&doc);
        let kept_from = inside / CHECKPOINT_EVERY * CHECKPOINT_EVERY;
        wiki.community.store.db.lock().execute("DELETE FROM wiki_updates WHERE page = ?1 AND NOT (seq > ?2 AND seq <= ?3)", wyvrn_service::params![wiki.page.as_str(), kept_from, inside]).unwrap();
        assert_eq!(wiki.rows("SELECT seq, data, at, did FROM wiki_updates WHERE page = ?1").len() as i64, inside - kept_from);
        assert_eq!(wiki.ask(BEA, "wiki-version-request", json!({ "page": wiki.page, "seq": inside }))["body"]["text"], then);
        let (seq, _, _, text) = &versions[700];
        assert_eq!(&wiki.ask(BEA, "wiki-version-request", json!({ "page": wiki.page, "seq": seq }))["body"]["text"], text);
        let blamed: Vec<(String, Option<i64>)> = wiki.blame().as_array().unwrap().iter().map(|l| (l["text"].as_str().unwrap().to_string(), l["seq"].as_i64())).collect();
        assert_eq!(blamed, blame_then);
        assert_eq!(blamed.len(), 30);
        assert_eq!(wiki.blame()[0]["by"], wiki.community.store.member_id(versions.iter().find(|v| v.0 == blamed[0].1.unwrap()).unwrap().2.as_str(), wiki.now).unwrap());
        assert!(newest > 3000);
    }

    #[test]
    fn a_store_from_before_versions_were_kept_keeps_them_from_its_history_as_it_opens() {
        let mut wiki = Wiki::new();
        wiki.write(240);
        let history = wiki.whole_history(None);
        let blame = wiki.blame();
        let checkpoints = wiki.rows("SELECT seq, state, seq, page FROM wiki_checkpoints WHERE page = ?1").len();
        assert_eq!(checkpoints, 241 / CHECKPOINT_EVERY as usize);
        // As a store from before has it: the changes, and no versions.
        {
            let mut db = wiki.community.store.db.lock();
            db.execute("DELETE FROM wiki_versions", wyvrn_service::params![]).unwrap();
            db.execute("DELETE FROM wiki_checkpoints", wyvrn_service::params![]).unwrap();
        }
        assert_eq!(keep_versions_from_before(&wiki.community.store).unwrap(), 1);
        assert_eq!(wiki.whole_history(None), history);
        assert_eq!(wiki.blame(), blame);
        assert_eq!(wiki.rows("SELECT seq, state, seq, page FROM wiki_checkpoints WHERE page = ?1").len(), checkpoints);
        // Kept already: nothing to do.
        assert_eq!(keep_versions_from_before(&wiki.community.store).unwrap(), 0);
        // Stopped between a change and its version: kept again whole.
        wiki.community.store.db.lock().execute("UPDATE wiki_state SET seq = seq + 1", wyvrn_service::params![]).unwrap();
        assert_eq!(keep_versions_from_before(&wiki.community.store).unwrap(), 1);
        wiki.community.store.db.lock().execute("UPDATE wiki_state SET seq = seq - 1", wyvrn_service::params![]).unwrap();
        assert_eq!(keep_versions_from_before(&wiki.community.store).unwrap(), 0);
        let newest = wiki.community.store.wiki_last_version(&wiki.page).unwrap().unwrap();
        wiki.community.store.db.lock().execute("DELETE FROM wiki_versions WHERE first_seq = ?1", wyvrn_service::params![newest.first_seq]).unwrap();
        assert_eq!(keep_versions_from_before(&wiki.community.store).unwrap(), 1);
        assert_eq!(wiki.whole_history(None), history);
        assert_eq!(wiki.blame(), blame);
    }

    /// The same on MySQL, production's database, which `cargo test` doesn't
    /// otherwise reach: the tables made, written and read, and a store from before
    /// them (its changes, without them) given them as it opens. Run against a
    /// throwaway database: `COMMUNITY_TEST_MYSQL_URL=mysql://... cargo test -p
    /// wyvrn-community --lib on_mysql -- --ignored`.
    #[test]
    #[ignore]
    fn on_mysql_versions_are_kept_paged_and_given_to_a_store_from_before() {
        let url = std::env::var("COMMUNITY_TEST_MYSQL_URL").expect("COMMUNITY_TEST_MYSQL_URL");
        let location = wyvrn_service::db::Location::parse(&url).unwrap();
        let mut wiki = Wiki::with(Store::open(&location).unwrap());
        wiki.write(240);
        // A long line: a version's text and a kept document are LONGTEXT.
        let long = Doc::with_client_id(99);
        let base = wiki.ask(BEA, "wiki-page-request", json!({ "page": wiki.page }));
        long.transact_mut().apply_update(Update::decode_v1(&b64().decode(base["body"]["state"].as_str().unwrap()).unwrap()).unwrap()).unwrap();
        let before = long.transact().state_vector();
        {
            let root = long.get_or_insert_text("content");
            let mut txn = long.transact_mut();
            let p = root.insert_embed(&mut txn, 0, XmlTextPrelim::new("x".repeat(100_000)));
            p.insert_attribute(&mut txn, "type", "paragraph");
        }
        wiki.now += 3600;
        let update = long.transact().encode_state_as_update_v1(&before);
        assert!(wiki.ask(BEA, "wiki-update", json!({ "page": wiki.page, "update": b64().encode(&update), "client": 99 }))["body"]["seq"].is_i64());
        let history = wiki.whole_history(Some(9));
        assert_eq!(history.len(), 82, "{}", history.len());
        let blame = wiki.blame();
        assert_eq!(blame[0]["text"].as_str().unwrap().len(), 100_000);
        let old = wiki.ask(BEA, "wiki-version-request", json!({ "page": wiki.page, "seq": 101 }))["body"]["text"].clone();
        let (page, now) = (wiki.page.clone(), wiki.now);
        drop(wiki);

        // A store from before: its wiki's changes, and neither table.
        {
            let store = Store::open(&location).unwrap();
            let mut db = store.db.lock();
            db.execute("DROP TABLE wiki_versions", wyvrn_service::params![]).unwrap();
            db.execute("DROP TABLE wiki_checkpoints", wyvrn_service::params![]).unwrap();
        }
        let again = Wiki { community: Community::new(Store::open(&location).unwrap(), crate::config::CommunityConfig::default(), None).unwrap(), page, now };
        assert_eq!(again.whole_history(None), history);
        assert_eq!(again.blame(), blame);
        assert_eq!(again.ask(BEA, "wiki-version-request", json!({ "page": again.page, "seq": 101 }))["body"]["text"], old);
        assert_eq!(again.rows("SELECT seq, state, seq, page FROM wiki_checkpoints WHERE page = ?1").len(), 4);
    }
}
