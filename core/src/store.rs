//! Local event store on nostrdb (LMDB, zero-copy reads).
//!
//! Relay messages go in as raw JSON (`["EVENT", sub, {...}]`); nostrdb
//! validates signatures on its ingester threads and drops duplicates.
//! Reads return small owned structs for the UI, never whole events.

use std::time::{Duration, Instant};

use nostrdb::{Config, Filter, Ndb, Note, Transaction};

/// iOS gives apps limited virtual address space; keep the LMDB map modest.
pub const DEFAULT_MAPSIZE: usize = 512 * 1024 * 1024;

pub const KIND_METADATA: u64 = 0;
pub const KIND_CHANNEL_CREATE: u64 = 40;
pub const KIND_CHANNEL_METADATA: u64 = 41;
pub const KIND_CHANNEL_MESSAGE: u64 = 42;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("nostrdb: {0}")]
    Ndb(#[from] nostrdb::Error),
}

pub struct Store {
    ndb: Ndb,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelMessage {
    pub id: String,
    pub pubkey: String,
    pub created_at: u64,
    pub content: String,
    /// event id this message replies to (NIP-10 "reply" marker on an `e` tag)
    pub reply_to: Option<String>,
    pub tags: Vec<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelInfo {
    pub id: String,
    pub creator: String,
    pub created_at: u64,
    pub name: String,
    pub about: String,
    pub picture: String,
}

/// nostrdb drops events whose JSON has `\uXXXX` escapes (it checks the id on
/// the text as written), but relays written in Go escape `&`, `<`, `>` and
/// others that way. Re-serialize such messages the NIP-01 way (serde writes
/// those characters as they are), so the id matches again.
pub fn normalize_escapes(json: &str) -> std::borrow::Cow<'_, str> {
    if !json.contains("\\u") {
        return std::borrow::Cow::Borrowed(json);
    }
    match serde_json::from_str::<serde_json::Value>(json) {
        Ok(v) => std::borrow::Cow::Owned(v.to_string()),
        Err(_) => std::borrow::Cow::Borrowed(json),
    }
}

impl Store {
    pub fn open(dir: &str, mapsize: usize) -> Result<Self, StoreError> {
        std::fs::create_dir_all(dir).ok();
        let cfg = Config::new().set_mapsize(mapsize).set_ingester_threads(2);
        Ok(Self { ndb: Ndb::new(dir, &cfg)? })
    }

    /// Ingest a relay message `["EVENT", "<sub>", {...}]`. Returns immediately.
    pub fn ingest_relay_message(&self, json: &str) -> Result<(), StoreError> {
        Ok(self.ndb.process_event(&normalize_escapes(json))?)
    }

    /// Ingest a relay message and record which relay it came from (nostrdb keeps
    /// every relay an event was seen on, also for duplicates).
    pub fn ingest_from(&self, json: &str, relay: &str) -> Result<(), StoreError> {
        let json = normalize_escapes(json);
        Ok(self.ndb.process_event_with(&json, nostrdb::IngestMetadata::new().client(false).relay(relay))?)
    }

    /// Relays this event was received from, in the order first seen.
    pub fn seen_on(&self, id: &str) -> Vec<String> {
        let Some(id): Option<[u8; 32]> = hex::decode(id).ok().and_then(|v| v.try_into().ok()) else { return vec![] };
        let Ok(txn) = Transaction::new(&self.ndb) else { return vec![] };
        let Ok(n) = self.ndb.get_note_by_id(&txn, &id) else { return vec![] };
        let mut out: Vec<String> = vec![];
        for r in n.relays(&txn) {
            if !r.is_empty() && !out.iter().any(|x| x == r) {
                out.push(r.to_string());
            }
        }
        out
    }

    /// Ingest an event we created ourselves (`["EVENT", {...}]`).
    pub fn ingest_own_event(&self, event_json: &str) -> Result<(), StoreError> {
        self.ndb.process_client_event(&format!("[\"EVENT\",{event_json}]"))?;
        // nostrdb stores on its own threads: wait (briefly) until our event can be
        // read, so lists drawn right after posting already have it
        if let Some(id) = serde_json::from_str::<serde_json::Value>(event_json).ok().and_then(|v| v.get("id")?.as_str().map(str::to_string)) {
            let f = format!("{{\"ids\":[\"{id}\"]}}");
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(500) {
                if self.query_json(&f, 1).map(|v| !v.is_empty()).unwrap_or(false) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        Ok(())
    }

    fn query_json(&self, filter_json: &str, max: i32) -> Result<Vec<OwnedNote>, StoreError> {
        let f = Filter::from_json(filter_json)?;
        let txn = Transaction::new(&self.ndb)?;
        let mut v: Vec<OwnedNote> =
            self.ndb.query(&txn, &[f], max)?.into_iter().map(|r| OwnedNote::from(&r.note)).collect();
        v.sort_by_key(|n| n.created_at);
        Ok(v)
    }

    /// Newest `limit` messages of a channel, oldest first (chat order).
    /// `before`: only messages strictly older than this (nostrdb treats `until`
    /// as exclusive), i.e. pass the oldest timestamp on screen to page back.
    pub fn channel_messages(&self, channel_id: &str, limit: u32, before: Option<u64>) -> Result<Vec<ChannelMessage>, StoreError> {
        let until = before.map(|u| format!(",\"until\":{u}")).unwrap_or_default();
        let f = format!("{{\"kinds\":[{KIND_CHANNEL_MESSAGE}],\"#e\":[\"{channel_id}\"],\"limit\":{limit}{until}}}");
        Ok(self.query_json(&f, limit as i32)?.into_iter().map(to_message).collect())
    }

    /// Generic "chat feed" query: newest `limit` notes matching `base` (a filter
    /// JSON object without limit/until/since), oldest first. `before` exclusive.
    pub fn feed(&self, base: &serde_json::Value, limit: u32, before: Option<u64>) -> Result<Vec<FeedNote>, StoreError> {
        // nostrdb fills `limit` kind by kind, so with several kinds the newest
        // of a later kind (e.g. reposts after notes) can be cut off: query each
        // kind on its own and keep the newest `limit` overall.
        let kinds: Vec<serde_json::Value> = base.get("kinds").and_then(|k| k.as_array()).cloned().unwrap_or_default();
        let groups: Vec<Option<serde_json::Value>> = if kinds.len() > 1 { kinds.into_iter().map(Some).collect() } else { vec![None] };
        let mut all: Vec<OwnedNote> = vec![];
        for k in groups {
            let mut f = base.clone();
            if let Some(k) = k {
                f["kinds"] = serde_json::json!([k]);
            }
            f["limit"] = limit.into();
            if let Some(b) = before {
                f["until"] = b.into();
            }
            all.extend(self.query_json(&f.to_string(), limit as i32)?);
        }
        all.sort_by_key(|n| n.created_at);
        let skip = all.len().saturating_sub(limit as usize);
        Ok(all.into_iter().skip(skip).map(FeedNote::from).collect())
    }

    /// Notes after `after` (exclusive) for a feed, oldest first, without gaps.
    pub fn feed_after(&self, base: &serde_json::Value, after: u64, limit: u32, now: u64) -> Result<Vec<FeedNote>, StoreError> {
        let count = |until: u64| -> usize {
            let mut f = base.clone();
            f["since"] = (after + 1).into();
            f["until"] = until.into();
            f["limit"] = (limit + 1).into();
            self.count(&f.to_string(), limit as i32 + 1)
        };
        let mut good = 0u64;
        let mut span = 64u64;
        loop {
            let until = after + 1 + span;
            if count(until) > limit as usize {
                break;
            }
            good = span;
            if until > now + 60 {
                break;
            }
            span *= 2;
        }
        if good == 0 {
            span = 32;
            while span > 1 && count(after + 1 + span) > limit as usize {
                span /= 2;
            }
            good = span;
        }
        let mut f = base.clone();
        f["since"] = (after + 1).into();
        f["until"] = (after + 1 + good).into();
        // the window holds at most `limit` notes in total, so per-kind queries get them all
        let kinds = base.get("kinds").and_then(|k| k.as_array()).cloned().unwrap_or_default();
        let mut all: Vec<OwnedNote> = vec![];
        if kinds.len() > 1 {
            for k in kinds {
                let mut g = f.clone();
                g["kinds"] = serde_json::json!([k]);
                g["limit"] = limit.into();
                all.extend(self.query_json(&g.to_string(), limit as i32)?);
            }
            all.sort_by_key(|n| n.created_at);
            all.truncate(limit as usize);
        } else {
            f["limit"] = limit.into();
            all = self.query_json(&f.to_string(), limit as i32)?;
        }
        Ok(all.into_iter().map(FeedNote::from).collect())
    }

    /// Reactions (kind 7) to these notes: (target id, reactor pubkey, content, emoji url).
    pub fn reactions(&self, ids: &[String], max: i32) -> Vec<(String, String, String, Option<String>)> {
        if ids.is_empty() {
            return vec![];
        }
        let f = serde_json::json!({"kinds": [7], "#e": ids, "limit": max}).to_string();
        let notes = self.query_json(&f, max).unwrap_or_default();
        // reactions taken back by their authors (NIP-09)
        let rx_ids: Vec<String> = notes.iter().map(|n| n.id.clone()).collect();
        let mut deleted = std::collections::HashSet::new();
        for chunk in rx_ids.chunks(300) {
            let df = serde_json::json!({"kinds": [5], "#e": chunk, "limit": 2000}).to_string();
            for d in self.query_json(&df, 2000).unwrap_or_default() {
                for t in d.tags.iter().filter(|t| t.first().map(String::as_str) == Some("e")) {
                    if let Some(id) = t.get(1) {
                        deleted.insert((id.clone(), d.pubkey.clone()));
                    }
                }
            }
        }
        notes
            .into_iter()
            .filter(|n| !deleted.contains(&(n.id.clone(), n.pubkey.clone())))
            .filter_map(|n| {
                let target = n.tags.iter().rev().find(|t| t.first().map(String::as_str) == Some("e"))?.get(1)?.clone();
                let url = crate::content::emoji_map(&n.tags).get(n.content.trim_matches(':')).cloned();
                Some((target, n.pubkey, n.content, url))
            })
            .collect()
    }

    /// Newest kind 3 of `pubkey` as (tags, content), to edit and republish.
    pub fn contact_list(&self, pubkey: &str) -> Option<(Vec<Vec<String>>, String, u64)> {
        let f = format!("{{\"kinds\":[3],\"authors\":[\"{pubkey}\"],\"limit\":1}}");
        self.query_json(&f, 1).ok()?.into_iter().last().map(|n| (n.tags, n.content, n.created_at))
    }

    /// NIP-65 relay list (kind 10002) of `pubkey`: (url, read, write).
    pub fn relay_list(&self, pubkey: &str) -> Option<Vec<(String, bool, bool)>> {
        let n = self.relay_metadata(pubkey)?;
        Some(
            n.tags
                .iter()
                .filter(|t| t.first().map(String::as_str) == Some("r"))
                .filter_map(|t| {
                    let url = crate::cluster::normalize_relay_url(t.get(1)?)?;
                    let (r, w) = match t.get(2).map(String::as_str) {
                        Some("read") => (true, false),
                        Some("write") => (false, true),
                        _ => (true, true),
                    };
                    Some((url, r, w))
                })
                .collect(),
        )
    }

    pub(crate) fn relay_metadata(&self, pubkey: &str) -> Option<FeedNote> {
        let f = format!("{{\"kinds\":[10002],\"authors\":[\"{pubkey}\"],\"limit\":1}}");
        self.query_json(&f, 1).ok()?.into_iter().last().map(Into::into)
    }

    /// Check the public post kind and the NIP-70 marker without serializing each list row.
    pub fn forwardable_post(&self, id: &str) -> Option<String> {
        let id: [u8; 32] = hex::decode(id).ok()?.try_into().ok()?;
        let txn = Transaction::new(&self.ndb).ok()?;
        let note = self.ndb.get_note_by_id(&txn, &id).ok()?;
        if !matches!(note.kind(), 1 | 6 | 16 | 42) || note.tags().iter().any(|t| {
            t.get(0).is_some_and(|v| matches!(v.variant(), nostrdb::NdbStrVariant::Str("-")))
        }) {
            return None;
        }
        Some(hex::encode(note.pubkey()))
    }

    /// Raw JSON of a stored event, as nostrdb has it (signed, verified).
    pub fn event_json(&self, id: &str) -> Option<String> {
        let id: [u8; 32] = hex::decode(id).ok()?.try_into().ok()?;
        let txn = Transaction::new(&self.ndb).ok()?;
        let n = self.ndb.get_note_by_id(&txn, &id).ok()?;
        n.json().ok()
    }

    /// Follow list (kind 3) of `pubkey`: followed pubkeys in hex.
    pub fn follows(&self, pubkey: &str) -> Vec<String> {
        let f = format!("{{\"kinds\":[3],\"authors\":[\"{pubkey}\"],\"limit\":1}}");
        self.query_json(&f, 1)
            .ok()
            .and_then(|v| v.into_iter().last())
            .map(|n| n.tags.into_iter().filter(|t| t.first().map(String::as_str) == Some("p")).filter_map(|t| t.get(1).cloned()).filter(|p| p.len() == 64).collect())
            .unwrap_or_default()
    }

    /// (newest created_at, count up to `max`) of a channel's messages: a cheap change check.
    pub fn channel_head(&self, channel_id: &str, max: i32) -> (u64, usize) {
        let Ok(f) = Filter::from_json(&format!("{{\"kinds\":[{KIND_CHANNEL_MESSAGE}],\"#e\":[\"{channel_id}\"],\"limit\":{max}}}")) else { return (0, 0) };
        let Ok(txn) = Transaction::new(&self.ndb) else { return (0, 0) };
        let Ok(v) = self.ndb.query(&txn, &[f], max) else { return (0, 0) };
        (v.iter().map(|r| r.note.created_at()).max().unwrap_or(0), v.len())
    }

    /// Channel metadata: the kind 40 content, overridden by the newest kind 41
    /// from the same author (NIP-28).
    pub fn channel_info(&self, channel_id: &str) -> Result<Option<ChannelInfo>, StoreError> {
        let created = self.query_json(&format!("{{\"ids\":[\"{channel_id}\"],\"kinds\":[{KIND_CHANNEL_CREATE}]}}"), 1)?;
        let Some(c) = created.into_iter().next() else { return Ok(None) };
        let mut meta = parse_channel_meta(&c.content);
        let updates = self.query_json(
            &format!("{{\"kinds\":[{KIND_CHANNEL_METADATA}],\"authors\":[\"{}\"],\"#e\":[\"{channel_id}\"],\"limit\":1}}", c.pubkey),
            1,
        )?;
        if let Some(u) = updates.last() {
            let m = parse_channel_meta(&u.content);
            for (dst, src) in [(&mut meta.0, m.0), (&mut meta.1, m.1), (&mut meta.2, m.2)] {
                if !src.is_empty() {
                    *dst = src;
                }
            }
        }
        Ok(Some(ChannelInfo { id: c.id, creator: c.pubkey, created_at: c.created_at, name: meta.0, about: meta.1, picture: meta.2 }))
    }

    /// Channels that have recent messages, newest activity first.
    /// Scans the newest `scan` kind 42 messages; cheap on nostrdb (no copies).
    pub fn active_channels(&self, scan: i32, max: usize) -> Result<Vec<ChannelSummary>, StoreError> {
        let f = Filter::from_json(&format!("{{\"kinds\":[{KIND_CHANNEL_MESSAGE}],\"limit\":{scan}}}"))?;
        let txn = Transaction::new(&self.ndb)?;
        let mut by_channel: std::collections::HashMap<String, ChannelSummary> = std::collections::HashMap::new();
        for r in self.ndb.query(&txn, &[f], scan)? {
            let n = &r.note;
            let Some(cid) = root_channel(n) else { continue };
            let e = by_channel.entry(cid.clone()).or_insert_with(|| ChannelSummary {
                id: cid,
                last_at: 0,
                last_pubkey: String::new(),
                last_content: String::new(),
                recent_count: 0,
            });
            e.recent_count += 1;
            if n.created_at() > e.last_at {
                e.last_at = n.created_at();
                e.last_pubkey = hex::encode(n.pubkey());
                e.last_content = n.content().chars().take(120).collect();
            }
        }
        let mut v: Vec<ChannelSummary> = by_channel.into_values().collect();
        v.sort_by_key(|x| std::cmp::Reverse(x.last_at));
        v.truncate(max);
        Ok(v)
    }

    /// Display name from the author's kind 0 (nostrdb indexes profiles).
    pub fn display_name(&self, pubkey_hex: &str) -> Option<String> {
        let pk: [u8; 32] = hex::decode(pubkey_hex).ok()?.try_into().ok()?;
        let txn = Transaction::new(&self.ndb).ok()?;
        let p = self.ndb.get_profile_by_pubkey(&txn, &pk).ok()?;
        let rec = p.record();
        let prof = rec.profile()?;
        prof.display_name().filter(|s| !s.is_empty()).or(prof.name()).filter(|s| !s.is_empty()).map(str::to_string)
    }

    /// Full kind 0 profile fields we show on the profile screen.
    pub fn profile(&self, pubkey_hex: &str) -> Option<ProfileInfo> {
        let pk: [u8; 32] = hex::decode(pubkey_hex).ok()?.try_into().ok()?;
        let txn = Transaction::new(&self.ndb).ok()?;
        let p = self.ndb.get_profile_by_pubkey(&txn, &pk).ok()?;
        let r = p.record();
        let pr = r.profile()?;
        let s = |x: Option<&str>| x.unwrap_or("").to_string();
        Some(ProfileInfo {
            name: s(pr.name()),
            display_name: s(pr.display_name()),
            about: s(pr.about()),
            picture: s(pr.picture()),
            banner: s(pr.banner()),
            website: s(pr.website()),
            nip05: s(pr.nip05()),
            lud16: s(pr.lud16()),
        })
    }

    /// nostrdb profile index search (name / display name prefix).
    /// nostrdb's search index is ordered by key, not filtered: walking it from the
    /// query returns every later name too, so keep only names that start with it.
    pub fn search_profiles(&self, query: &str, limit: u32) -> Vec<String> {
        let q = query.to_lowercase();
        // collect ids and close the read transaction before looking profiles up
        let found: Vec<String> = {
            let Ok(txn) = Transaction::new(&self.ndb) else { return vec![] };
            let Ok(v) = self.ndb.search_profile(&txn, query, limit.saturating_mul(4).max(40)) else { return vec![] };
            v.into_iter().map(hex::encode).collect()
        };
        let mut out: Vec<String> = vec![];
        for hex_pk in found {
            if out.contains(&hex_pk) {
                continue;
            }
            let ok = self.profile(&hex_pk).is_some_and(|p| {
                [p.name, p.display_name].iter().any(|n| n.to_lowercase().starts_with(&q) || n.to_lowercase().split_whitespace().any(|w| w.starts_with(&q)))
            });
            if ok {
                out.push(hex_pk);
                if out.len() >= limit as usize {
                    break;
                }
            }
        }
        out
    }

    pub fn picture(&self, pubkey_hex: &str) -> Option<String> {
        let pk: [u8; 32] = hex::decode(pubkey_hex).ok()?.try_into().ok()?;
        let txn = Transaction::new(&self.ndb).ok()?;
        let p = self.ndb.get_profile_by_pubkey(&txn, &pk).ok()?;
        p.record().profile()?.picture().filter(|s| !s.is_empty()).map(str::to_string)
    }

    /// Messages strictly after `after` (exclusive), oldest first, at most `limit`.
    /// nostrdb returns the newest N of a range, so the range is grown from `after`
    /// until it holds about `limit` notes; nothing in between is skipped.
    pub fn channel_messages_after(&self, channel_id: &str, after: u64, limit: u32, now: u64) -> Result<Vec<ChannelMessage>, StoreError> {
        let count = |until: u64| -> usize {
            self.count(
                &format!("{{\"kinds\":[{KIND_CHANNEL_MESSAGE}],\"#e\":[\"{channel_id}\"],\"since\":{},\"until\":{until},\"limit\":{}}}", after + 1, limit + 1),
                limit as i32 + 1,
            )
        };
        let mut good = 0u64; // span known to hold <= limit
        let mut span = 64u64;
        loop {
            let until = after + 1 + span;
            if count(until) > limit as usize {
                break;
            }
            good = span;
            if until > now + 60 {
                break;
            }
            span *= 2;
        }
        if good == 0 {
            // more than `limit` within 64 s: narrow down
            span = 32;
            while span > 1 && count(after + 1 + span) > limit as usize {
                span /= 2;
            }
            good = span;
        }
        let f = format!(
            "{{\"kinds\":[{KIND_CHANNEL_MESSAGE}],\"#e\":[\"{channel_id}\"],\"since\":{},\"until\":{},\"limit\":{limit}}}",
            after + 1,
            after + 1 + good
        );
        Ok(self.query_json(&f, limit as i32)?.into_iter().map(to_message).collect())
    }

    /// Newest `max` notes of kinds 40/42 for building the channel index.
    pub fn scan_channel_notes(&self, kind: u64, max: i32, mut f: impl FnMut(ChannelNote)) -> Result<(), StoreError> {
        let filter = Filter::from_json(&format!("{{\"kinds\":[{kind}],\"limit\":{max}}}"))?;
        let txn = Transaction::new(&self.ndb)?;
        for r in self.ndb.query(&txn, &[filter], max)? {
            if let Some(c) = ChannelNote::from_note(&r.note) {
                f(c);
            }
        }
        Ok(())
    }

    /// New kind 40/42 notes on a subscription, as channel index updates.
    pub fn poll_channel_notes(&self, sub: nostrdb::Subscription, max: u32) -> Vec<ChannelNote> {
        let keys = self.ndb.poll_for_notes(sub, max);
        if keys.is_empty() {
            return vec![];
        }
        let Ok(txn) = Transaction::new(&self.ndb) else { return vec![] };
        keys.into_iter().filter_map(|k| self.ndb.get_note_by_key(&txn, k).ok()).filter_map(|n| ChannelNote::from_note(&n)).collect()
    }

    /// nostrdb subscription for new notes of these kinds (no polling of the DB).
    pub fn subscribe_kinds(&self, kinds: &[u64]) -> Result<nostrdb::Subscription, StoreError> {
        let f = Filter::from_json(&serde_json::json!({ "kinds": kinds }).to_string())?;
        Ok(self.ndb.subscribe(&[f])?)
    }

    /// Number of new notes on a subscription since the last call (keys are dropped).
    pub fn poll_new(&self, sub: nostrdb::Subscription, max: u32) -> usize {
        self.ndb.poll_for_notes(sub, max).len()
    }

    /// Number of stored notes matching a filter (bounded by `max`).
    pub fn count(&self, filter_json: &str, max: i32) -> usize {
        // per kind (see `feed`): nostrdb's limit is filled kind by kind
        let Ok(txn) = Transaction::new(&self.ndb) else { return 0 };
        let v: serde_json::Value = serde_json::from_str(filter_json).unwrap_or_default();
        let kinds = v.get("kinds").and_then(|k| k.as_array()).cloned().unwrap_or_default();
        let filters: Vec<String> = if kinds.len() > 1 {
            kinds.into_iter().map(|k| { let mut f = v.clone(); f["kinds"] = serde_json::json!([k]); f.to_string() }).collect()
        } else {
            vec![filter_json.to_string()]
        };
        let mut n = 0;
        for fj in filters {
            let Ok(f) = Filter::from_json(&fj) else { continue };
            n += self.ndb.query(&txn, &[f], max).map(|v| v.len()).unwrap_or(0);
        }
        n.min(max.max(0) as usize)
    }

    /// Wait (bounded) until the ingester threads have written `n` notes matching `filter_json`.
    /// Test helper; ingestion is asynchronous.
    pub fn wait_for(&self, filter_json: &str, n: usize, timeout: Duration) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if self.query_json(filter_json, (n + 1) as i32).map(|v| v.len() >= n).unwrap_or(false) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProfileInfo {
    pub name: String,
    pub display_name: String,
    pub about: String,
    pub picture: String,
    pub banner: String,
    pub website: String,
    pub nip05: String,
    pub lud16: String,
}

/// A note for a generic feed (timeline, notifications).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedNote {
    pub id: String,
    pub pubkey: String,
    pub created_at: u64,
    pub kind: u32,
    pub content: String,
    pub tags: Vec<Vec<String>>,
}

impl From<OwnedNote> for FeedNote {
    fn from(n: OwnedNote) -> Self {
        Self { id: n.id, pubkey: n.pubkey, created_at: n.created_at, kind: n.kind, content: n.content, tags: n.tags }
    }
}

fn to_message(n: OwnedNote) -> ChannelMessage {
    ChannelMessage {
        reply_to: n.tags.iter().find(|t| t.first().map(String::as_str) == Some("e") && t.get(3).map(String::as_str) == Some("reply")).and_then(|t| t.get(1).cloned()),
        id: n.id,
        pubkey: n.pubkey,
        created_at: n.created_at,
        content: n.content,
        tags: n.tags,
    }
}

/// What the channel index needs from a kind 40 (creation) or 42 (message).
#[derive(Debug, Clone)]
pub struct ChannelNote {
    pub channel: String,
    pub created_at: u64,
    pub is_create: bool,
    pub pubkey: String,
    pub content: String,
}

impl ChannelNote {
    fn from_note(n: &Note<'_>) -> Option<Self> {
        let k = n.kind() as u64;
        let channel = match k {
            KIND_CHANNEL_CREATE => hex::encode(n.id()),
            KIND_CHANNEL_MESSAGE => root_channel(n)?,
            _ => return None,
        };
        Some(Self {
            channel,
            created_at: n.created_at(),
            is_create: k == KIND_CHANNEL_CREATE,
            pubkey: hex::encode(n.pubkey()),
            content: if k == KIND_CHANNEL_MESSAGE { n.content().chars().take(120).collect() } else { String::new() },
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelSummary {
    pub id: String,
    pub last_at: u64,
    pub last_pubkey: String,
    pub last_content: String,
    pub recent_count: u32,
}

/// The channel a kind 42 belongs to: the `e` tag marked "root", else the first `e`.
fn root_channel(n: &Note<'_>) -> Option<String> {
    let mut first = None;
    for t in n.tags().iter() {
        if t.count() < 2 || t.get_str(0) != Some("e") {
            continue;
        }
        let id = match t.get(1)?.variant() {
            nostrdb::NdbStrVariant::Id(id) => hex::encode(id),
            nostrdb::NdbStrVariant::Str(s) => s.to_string(),
        };
        if t.count() >= 4 && t.get_str(3) == Some("root") {
            return Some(id);
        }
        first.get_or_insert(id);
    }
    first
}

fn parse_channel_meta(content: &str) -> (String, String, String) {
    let v: serde_json::Value = serde_json::from_str(content).unwrap_or_default();
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    (s("name"), s("about"), s("picture"))
}

struct OwnedNote {
    id: String,
    pubkey: String,
    created_at: u64,
    kind: u32,
    content: String,
    tags: Vec<Vec<String>>,
}

impl From<&Note<'_>> for OwnedNote {
    fn from(n: &Note<'_>) -> Self {
        let tags = n
            .tags()
            .iter()
            .map(|t| {
                (0..t.count())
                    .filter_map(|i| {
                        let s = t.get(i)?;
                        Some(match s.variant() {
                            nostrdb::NdbStrVariant::Str(s) => s.to_string(),
                            nostrdb::NdbStrVariant::Id(id) => hex::encode(id),
                        })
                    })
                    .collect()
            })
            .collect();
        Self {
            id: hex::encode(n.id()),
            pubkey: hex::encode(n.pubkey()),
            created_at: n.created_at(),
            kind: n.kind(),
            content: n.content().to_string(),
            tags,
        }
    }
}

#[cfg(test)]
mod escape_tests {
    #[test]
    fn go_style_escapes_are_normalized() {
        use nostr::prelude::*;
        let dir = std::env::temp_dir().join(format!("nosnya-esc-{}", std::process::id()));
        let s = super::Store::open(dir.to_str().unwrap(), 1 << 28).unwrap();
        let k = Keys::generate();
        let ev = EventBuilder::new(Kind::TextNote, "https://example.com/?a=1&b=<2>").finalize(&k).unwrap().as_json();
        let go = ev.replace('&', "\\u0026").replace('<', "\\u003c").replace('>', "\\u003e");
        assert!(go.contains("\\u0026"));
        s.ingest_from(&format!("[\"EVENT\",\"x\",{go}]"), "ws://x/").unwrap();
        for _ in 0..20 {
            if !s.feed(&serde_json::json!({"kinds": [1]}), 10, None).unwrap().is_empty() { break; }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let got = s.feed(&serde_json::json!({"kinds": [1]}), 10, None).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].content, "https://example.com/?a=1&b=<2>");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::prelude::*;

    fn tmpdir(name: &str) -> String {
        let d = std::env::temp_dir().join(format!("nosnya-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d.to_string_lossy().into_owned()
    }

    fn relay_msg(e: &Event) -> String {
        format!("[\"EVENT\",\"s\",{}]", e.as_json())
    }

    #[test]
    fn channel_roundtrip() {
        let store = Store::open(&tmpdir("chan"), 64 * 1024 * 1024).unwrap();
        let alice = Keys::generate();
        let bob = Keys::generate();
        let create = EventBuilder::new(Kind::ChannelCreation, r#"{"name":"nostr-dev","about":"dev chat","picture":""}"#)
            .finalize(&alice)
            .unwrap();
        let cid = create.id.to_hex();
        store.ingest_relay_message(&relay_msg(&create)).unwrap();

        let update = EventBuilder::new(Kind::ChannelMetadata, r#"{"about":"Nostr 開発の雑談"}"#)
            .tag(Tag::parse(["e", &cid]).unwrap())
            .custom_created_at(Timestamp::from(create.created_at.as_secs() + 1))
            .finalize(&alice)
            .unwrap();
        store.ingest_relay_message(&relay_msg(&update)).unwrap();
        // a kind 41 from someone else must be ignored
        let fake = EventBuilder::new(Kind::ChannelMetadata, r#"{"name":"hijacked"}"#)
            .tag(Tag::parse(["e", &cid]).unwrap())
            .custom_created_at(Timestamp::from(create.created_at.as_secs() + 2))
            .finalize(&bob)
            .unwrap();
        store.ingest_relay_message(&relay_msg(&fake)).unwrap();

        let mut ids: Vec<String> = vec![];
        for i in 0..5u64 {
            let mut b = EventBuilder::new(Kind::ChannelMessage, format!("msg {i}"))
                .tag(Tag::parse(["e", &cid, "", "root"]).unwrap())
                .custom_created_at(Timestamp::from(1_700_000_000 + i));
            if i == 4 {
                b = b.tag(Tag::parse(["e", &ids[0], "", "reply"]).unwrap());
            }
            let m = b.finalize(if i % 2 == 0 { &alice } else { &bob }).unwrap();
            ids.push(m.id.to_hex());
            store.ingest_relay_message(&relay_msg(&m)).unwrap();
            // duplicates are dropped by nostrdb
            store.ingest_relay_message(&relay_msg(&m)).unwrap();
        }
        // a message with a bad signature must not be stored
        let mut bad: serde_json::Value = serde_json::from_str(
            &EventBuilder::new(Kind::ChannelMessage, "forged").tag(Tag::parse(["e", &cid, "", "root"]).unwrap()).finalize(&bob).unwrap().as_json(),
        )
        .unwrap();
        bad["content"] = "tampered".into();
        store.ingest_relay_message(&format!("[\"EVENT\",\"s\",{bad}]")).unwrap();

        let f = format!("{{\"kinds\":[42],\"#e\":[\"{cid}\"]}}");
        assert!(store.wait_for(&f, 5, Duration::from_secs(5)));
        assert!(store.wait_for(&format!("{{\"kinds\":[41],\"authors\":[\"{}\"]}}", alice.public_key().to_hex()), 1, Duration::from_secs(5)));
        std::thread::sleep(Duration::from_millis(200));

        let msgs = store.channel_messages(&cid, 50, None).unwrap();
        assert_eq!(msgs.iter().map(|m| m.content.as_str()).collect::<Vec<_>>(), ["msg 0", "msg 1", "msg 2", "msg 3", "msg 4"]);
        assert_eq!(msgs[4].reply_to.as_deref(), Some(ids[0].as_str()));
        let last2 = store.channel_messages(&cid, 2, None).unwrap();
        assert_eq!(last2.iter().map(|m| m.content.as_str()).collect::<Vec<_>>(), ["msg 3", "msg 4"]);
        let older = store.channel_messages(&cid, 2, Some(1_700_000_003)).unwrap();
        assert_eq!(older.iter().map(|m| m.content.as_str()).collect::<Vec<_>>(), ["msg 1", "msg 2"]);

        let info = store.channel_info(&cid).unwrap().unwrap();
        assert_eq!(info.name, "nostr-dev");
        assert_eq!(info.about, "Nostr 開発の雑談");
        assert_eq!(info.creator, alice.public_key().to_hex());
    }
}

#[cfg(test)]
mod search_tests {
    use super::Store;
    use nostr::prelude::*;

    #[test]
    fn search_finds_every_prefix_match() {
        let dir = std::env::temp_dir().join(format!("nosnya-srch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s = Store::open(dir.to_str().unwrap(), 64 * 1024 * 1024).unwrap();
        for (n, d) in [("alice", "ありす"), ("albert", ""), ("bob", "")] {
            let k = Keys::generate();
            let c = if d.is_empty() { format!(r#"{{"name":"{n}"}}"#) } else { format!(r#"{{"name":"{n}","display_name":"{d}"}}"#) };
            let ev = EventBuilder::new(Kind::Metadata, c).finalize(&k).unwrap();
            s.ingest_relay_message(&format!(r#"["EVENT","s",{}]"#, ev.as_json())).unwrap();
        }
        assert!(s.wait_for(r#"{"kinds":[0]}"#, 3, std::time::Duration::from_secs(3)));
        std::thread::sleep(std::time::Duration::from_millis(300));
        let r = s.search_profiles("al", 10);
        assert_eq!(r.len(), 2);
        assert_eq!(s.search_profiles("ありす", 10).len(), 1);
        assert_eq!(s.search_profiles("zz", 10).len(), 0);
    }
}
