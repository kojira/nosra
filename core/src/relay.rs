//! Relay pool: one tokio task per relay, reconnect with backoff, shared
//! subscriptions replayed on every (re)connect. Incoming EVENTs go straight
//! into nostrdb as raw JSON; nothing is parsed on this path.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use crate::store::Store;

mod routing;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnState {
    Connecting,
    Connected,
    Disconnected,
    /// stopped retrying: DNS failed, or MAX_RETRIES attempts in a row failed.
    /// Woken by `retry_given_up` (foreground, relay set change, or a slow timer).
    GaveUp,
}

/// Attempts after the first failed connect before giving up (1s, 2s, 4s backoff).
pub const MAX_RETRIES: u32 = 3;

/// True when the error says the host name could not be resolved.
pub fn is_dns_error(e: &str) -> bool {
    let e = e.to_ascii_lowercase();
    e.contains("failed to lookup address") || e.contains("nodename nor servname") || e.contains("name or service not known")
        || e.contains("no such host") || e.contains("dns error") || e.contains("name resolution")
}

#[derive(Debug, Clone)]
pub struct RelayStatus {
    connection: u64,
    pub url: String,
    pub state: ConnState,
    /// time to open the WebSocket, last successful connect
    pub connect_ms: Option<u32>,
    /// do not send events until this instant (after `rate-limited:` / `blocked:`)
    pub backoff_until: Option<Instant>,
    pub last_error: Option<String>,
}

enum Cmd {
    SendOnce(u64, String),
    Send(String),
    Stop,
    /// leave the GaveUp state and try again now
    Wake,
}

/// Replies to a one-shot query, per relay.
#[derive(Debug)]
pub enum QueryReply {
    /// created_at of an event (the event itself goes into nostrdb)
    Event(u64),
    Mute(String),
    /// end of stored events from this relay
    Eose,
}

type Pending = Arc<Mutex<BTreeMap<String, mpsc::UnboundedSender<QueryReply>>>>;

struct Handle {
    tx: mpsc::UnboundedSender<Cmd>,
    status: Arc<Mutex<RelayStatus>>,
}

/// How long to stop sending to a relay that answered `rate-limited:` or `blocked:`.
pub const SEND_BACKOFF: Duration = Duration::from_secs(120);

pub struct RelayPool {
    rt: tokio::runtime::Handle,
    store: Arc<Store>,
    relays: Arc<Mutex<BTreeMap<String, Handle>>>,
    /// sub id -> filters JSON array body, e.g. `{"kinds":[42]},{"kinds":[40]}`
    subs: Arc<Mutex<BTreeMap<String, String>>>,
    /// called whenever a relay changes state
    on_change: Arc<dyn Fn() + Send + Sync>,
    pending: Pending,
    next_query: std::sync::atomic::AtomicU64,
    /// our events not yet accepted (OK true) by any relay: id -> EVENT message
    outbox: Outbox,
    accepted: Accepted,
    /// one-shot filters waiting to be sent together (see `request_once`)
    batch: Arc<Mutex<Vec<String>>>,
    batch_seq: Arc<std::sync::atomic::AtomicU64>,
    routes: routing::Routes,
}

/// Our event id -> relays that accepted it (bounded).
pub type Accepted = Arc<Mutex<std::collections::HashMap<String, Vec<String>>>>;

/// Events waiting for an OK from at least one relay; resent on (re)connect.
pub type Outbox = Arc<Mutex<BTreeMap<String, OutEntry>>>;

/// One of our events and the relays that still have to accept it.
pub struct OutEntry {
    pub msg: String,
    metadata: Option<String>,
    /// relays (urls) that have not answered OK true / duplicate yet
    pub missing: std::collections::BTreeSet<String>,
    pub created: Instant,
    /// at least one relay accepted it (it is out on the network)
    pub accepted_somewhere: bool,
}

/// How long an event is kept for relays that are down (they get it when they come back).
pub const OUTBOX_TTL: Duration = Duration::from_secs(24 * 3600);

impl RelayPool {
    pub fn new(rt: tokio::runtime::Handle, store: Arc<Store>, on_change: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            rt,
            store,
            relays: Arc::new(Mutex::new(BTreeMap::new())),
            subs: Arc::new(Mutex::new(BTreeMap::new())),
            on_change,
            pending: Arc::new(Mutex::new(BTreeMap::new())),
            next_query: std::sync::atomic::AtomicU64::new(1),
            routes: routing::Routes::default(),
            outbox: Arc::new(Mutex::new(BTreeMap::new())),
            accepted: Arc::new(Mutex::new(Default::default())),
            batch: Arc::new(Mutex::new(vec![])),
            batch_seq: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    /// Connect to exactly these relays: start new ones, stop the others.
    pub fn set_relays(&self, urls: &[String]) {
        // compare normalized URLs ("wss://a.b" and "wss://a.b/" are the same relay)
        let urls: Vec<String> = urls.iter().map(|u| crate::cluster::normalize_relay_url(u).unwrap_or_else(|| u.clone())).collect();
        let urls = &urls[..];
        let mut relays = self.relays.lock().unwrap();
        // the same set again: nothing to do (no reconnects)
        if relays.len() == urls.len() && urls.iter().all(|u| relays.contains_key(u)) {
            return;
        }
        relays.retain(|url, h| {
            let keep = urls.contains(url);
            if !keep {
                let _ = h.tx.send(Cmd::Stop);
            }
            keep
        });
        for url in urls {
            if relays.contains_key(url) {
                continue;
            }
            let (tx, rx) = mpsc::unbounded_channel();
            let status = Arc::new(Mutex::new(RelayStatus {
                connection: 0,
                url: url.clone(),
                state: ConnState::Connecting,
                connect_ms: None,
                backoff_until: None,
                last_error: None,
            }));
            let shared = Shared { store: self.store.clone(), subs: self.subs.clone(), on_change: self.on_change.clone(), pending: self.pending.clone(), outbox: self.outbox.clone(), accepted: self.accepted.clone() };
            self.rt.spawn(run_relay(url.clone(), rx, status.clone(), shared));
            relays.insert(url.clone(), Handle { tx, status });
        }
        drop(relays);
        (self.on_change)();
    }

    pub fn urls(&self) -> Vec<String> {
        self.relays.lock().unwrap().keys().cloned().collect()
    }

    pub fn statuses(&self) -> Vec<RelayStatus> {
        self.relays.lock().unwrap().values().map(|h| h.status.lock().unwrap().clone()).collect()
    }

    /// Open (or replace) a subscription on every relay, now and after reconnects.
    /// `filters` is a list of filter JSON objects.
    pub fn subscribe(&self, sub_id: &str, filters: &[String]) {
        // replace: close parts of the old subscription that the new one does not use
        let old = self.close_parts(sub_id);
        let parts = split_req(sub_id, filters);
        let mut subs = self.subs.lock().unwrap();
        for (id, body) in &parts {
            subs.insert(id.clone(), body.clone());
        }
        drop(subs);
        for id in old.iter().filter(|o| !parts.iter().any(|(id, _)| id == *o)) {
            self.broadcast(&format!("[\"CLOSE\",{}]", json_str(id)));
        }
        for (id, body) in parts {
            self.broadcast(&format!("[\"REQ\",{},{body}]", json_str(&id)));
        }
    }

    /// One-shot request, not replayed on reconnect. Filters from all callers are
    /// collected for BATCH_DELAY, merged (lists of the same shape joined, repeats
    /// dropped) and sent as one REQ; relays answer with EVENTs that are stored and
    /// sorted out by kind on our side. `_sub_id` only names the caller.
    pub fn request_once(&self, _sub_id: &str, filters: &[String]) {
        let first = {
            let mut b = self.batch.lock().unwrap();
            let first = b.is_empty();
            b.extend(filters.iter().cloned());
            first
        };
        if !first {
            return;
        }
        let batch = self.batch.clone();
        let seq = self.batch_seq.clone();
        let me = self.sender();
        self.rt.spawn(async move {
            tokio::time::sleep(BATCH_DELAY).await;
            let filters: Vec<String> = std::mem::take(&mut *batch.lock().unwrap());
            let merged = merge_filters(&filters);
            if merged.is_empty() {
                return;
            }
            // unique id per batch, so the delayed CLOSE of one batch never closes another
            let n = seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let id = format!("b{n}");
            let parts = split_req(&id, &merged);
            for (pid, body) in &parts {
                me(&format!("[\"REQ\",{},{body}]", json_str(pid)));
            }
            // relays keep subscriptions open until CLOSE; one-shots are closed after a while
            tokio::time::sleep(Duration::from_secs(15)).await;
            for (pid, _) in &parts {
                me(&format!("[\"CLOSE\",{}]", json_str(pid)));
            }
        });
    }

    /// A function that sends a message to every relay connected at the time it is called.
    fn sender(&self) -> impl Fn(&str) + Send + 'static {
        let relays = self.relays.clone();
        move |msg: &str| {
            for h in relays.lock().unwrap().values() {
                let _ = h.tx.send(Cmd::Send(msg.to_string()));
            }
        }
    }

    /// Remove `sub_id` and its split parts (`sub_id~N`) from the replayed set; returns their ids.
    fn close_parts(&self, sub_id: &str) -> Vec<String> {
        let mut subs = self.subs.lock().unwrap();
        let prefix = format!("{sub_id}~");
        let ids: Vec<String> = subs.keys().filter(|k| *k == sub_id || k.starts_with(&prefix)).cloned().collect();
        for k in &ids {
            subs.remove(k);
        }
        ids
    }

    /// A replacement must not be based on a partial read. Use a distinct
    /// subscription per relay and keep the raw events until EOSE: nostrdb's
    /// asynchronous writer may not have committed those events yet.
    pub async fn mute_snapshot(&self, author: &str) -> Option<Vec<String>> {
        let targets = {
            let relays = self.relays.lock().unwrap();
            let mut targets = Vec::new();
            for h in relays.values() {
                let status = h.status.lock().unwrap();
                if status.state != ConnState::Connected { return None; }
                targets.push((h.tx.clone(), status.connection));
            }
            targets
        };
        if targets.is_empty() { return None; }
        let filter = serde_json::json!({"kinds":[10000], "authors":[author], "limit":1});
        let requests = targets.into_iter().map(|(tx, epoch)| {
            let filter = &filter;
            async move {
                let id = format!("mute{}", self.next_query.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
                let (reply, mut rx) = mpsc::unbounded_channel();
                self.pending.lock().unwrap().insert(id.clone(), reply);
                let _ = tx.send(Cmd::SendOnce(epoch, format!(r#"["REQ","{id}",{filter}]"#)));
                let result = tokio::time::timeout(Duration::from_secs(5), async {
                    let mut events = Vec::new();
                    loop {
                        match rx.recv().await? {
                            QueryReply::Mute(event) if events.len() < 4 => events.push(event),
                            QueryReply::Eose => return Some(events),
                            _ => return None,
                        }
                    }
                }).await;
                self.pending.lock().unwrap().remove(&id);
                let _ = tx.send(Cmd::SendOnce(epoch, format!(r#"["CLOSE","{id}"]"#)));
                result.ok().flatten()
            }
        });
        let lists = futures_util::future::join_all(requests).await.into_iter().collect::<Option<Vec<_>>>()?;
        Some(lists.into_iter().flatten().collect())
    }

    /// One-shot query to every connected relay; waits for EOSE from all of them
    /// (or `timeout`). Events are stored in nostrdb as usual. Returns
    /// (number of events received, oldest created_at seen).
    pub async fn query(&self, filters: &[String], timeout: Duration) -> (usize, Option<u64>) {
        let (n, o, _) = self.query_eose(filters, timeout).await;
        (n, o)
    }

    /// Like `query`, also returning how many relays answered EOSE.
    pub async fn query_eose(&self, filters: &[String], timeout: Duration) -> (usize, Option<u64>, usize) {
        let id = format!("q{}", self.next_query.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        let (tx, mut rx) = mpsc::unbounded_channel();
        self.pending.lock().unwrap().insert(id.clone(), tx);
        let targets: Vec<mpsc::UnboundedSender<Cmd>> = self
            .relays
            .lock()
            .unwrap()
            .values()
            .filter(|h| h.status.lock().unwrap().state == ConnState::Connected)
            .map(|h| h.tx.clone())
            .collect();
        // one subscription id; if the filters are too big for one message, the
        // extra parts get their own ids that reply to the same waiter
        let parts = split_req(&id, filters);
        for (pid, _) in parts.iter().skip(1) {
            if let Some(tx) = self.pending.lock().unwrap().get(&id).cloned() {
                self.pending.lock().unwrap().insert(pid.clone(), tx);
            }
        }
        let mut waiting = 0;
        for t in &targets {
            for (pid, body) in &parts {
                if t.send(Cmd::Send(format!("[\"REQ\",{},{body}]", json_str(pid)))).is_ok() {
                    waiting += 1;
                }
            }
        }
        let (mut n, mut oldest, mut eose) = (0usize, None::<u64>, 0usize);
        let deadline = tokio::time::Instant::now() + timeout;
        while waiting > 0 {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(QueryReply::Event(t))) => {
                    n += 1;
                    oldest = Some(oldest.map_or(t, |o| o.min(t)));
                }
                Ok(Some(QueryReply::Eose)) => {
                    waiting -= 1;
                    eose += 1;
                }
                _ => break,
            }
        }
        for (pid, _) in &parts {
            self.pending.lock().unwrap().remove(pid);
        }
        for t in &targets {
            for (pid, _) in &parts {
                let _ = t.send(Cmd::Send(format!("[\"CLOSE\",{}]", json_str(pid))));
            }
        }
        (n, oldest, eose)
    }

    pub fn unsubscribe(&self, sub_id: &str) {
        for id in self.close_parts(sub_id) {
            self.broadcast(&format!("[\"CLOSE\",{}]", json_str(&id)));
        }
    }

    /// Send a signed event to every relay that is connected and not backing off.
    /// Returns the urls it was sent to.
    /// Wake relays that gave up (call on foreground / network change).
    pub fn retry_given_up(&self) {
        for h in self.relays.lock().unwrap().values() {
            if h.status.lock().unwrap().state == ConnState::GaveUp {
                let _ = h.tx.send(Cmd::Wake);
            }
        }
    }

    /// Number of our events that no relay has accepted yet.
    pub fn unsent(&self) -> usize {
        self.outbox.lock().unwrap().values().filter(|e| !e.accepted_somewhere).count()
    }

    /// Relays that answered OK (accepted / duplicate) for one of our events.
    pub fn accepted_by(&self, id: &str) -> Vec<String> {
        self.accepted.lock().unwrap().get(id).cloned().unwrap_or_default()
    }

    /// Number of (event, relay) deliveries still pending, e.g. for relays that are down.
    pub fn pending_deliveries(&self) -> usize {
        self.outbox.lock().unwrap().values().map(|e| e.missing.len()).sum()
    }

    pub fn publish(&self, event_json: &str) -> Vec<String> {
        self.publish_to(event_json, &self.urls().into_iter().collect(), None)
    }

    fn publish_to(&self, event_json: &str, targets: &std::collections::BTreeSet<String>, metadata: Option<&str>) -> Vec<String> {
        let msg = format!("[\"EVENT\",{event_json}]");
        let relays = self.relays.lock().unwrap();
        if let Some(id) = serde_json::from_str::<serde_json::Value>(event_json).ok().and_then(|v| v.get("id")?.as_str().map(str::to_string)) {
            // Reconnect must replay only to destinations selected for this event.
            let missing = targets.clone();
            let mut ob = self.outbox.lock().unwrap();
            ob.retain(|_, e| e.created.elapsed() < OUTBOX_TTL && !e.missing.is_empty());
            if !missing.is_empty() {
                ob.insert(id, OutEntry { msg: msg.clone(), metadata: metadata.map(str::to_owned), missing, created: Instant::now(), accepted_somewhere: false });
            }
        }
        let now = Instant::now();
        let mut sent = vec![];
        for url in targets {
            let Some(h) = relays.get(url) else { continue };
            let st = h.status.lock().unwrap();
            if st.state != ConnState::Connected || st.backoff_until.is_some_and(|t| t > now) {
                continue;
            }
            drop(st);
            if h.tx.send(Cmd::Send(msg.clone())).is_ok() {
                if let Some(list) = metadata { let _ = h.tx.send(Cmd::Send(list.to_owned())); }
                sent.push(url.clone());
            }
        }
        sent
    }

    /// Manual forwarding is tied to the current socket, never the publication outbox.
    pub fn forward_connected(&self, json: &str) -> u32 {
        let msg = format!(r#"["EVENT",{json}]"#);
        self.relays.lock().unwrap().values().filter(|h| {
            let st = h.status.lock().unwrap();
            st.state == ConnState::Connected && h.tx.send(Cmd::SendOnce(st.connection, msg.clone())).is_ok()
        }).count() as u32
    }

    fn broadcast(&self, msg: &str) {
        for h in self.relays.lock().unwrap().values() {
            let _ = h.tx.send(Cmd::Send(msg.to_string()));
        }
    }
}

/// How long one-shot filters are collected before they go out as one REQ.
const BATCH_DELAY: Duration = Duration::from_millis(300);

/// Merge one-shot filters: filters that differ only in one list field (ids,
/// authors, #e, #p, ...) are joined into one; exact repeats are dropped.
pub fn merge_filters(filters: &[String]) -> Vec<String> {
    use serde_json::{Map, Value};
    // key: the filter without its list field (as JSON) + the list field name
    // (filter without the list as JSON, list field name, that filter, joined list)
    type Group = (String, String, Map<String, Value>, Vec<Value>);
    let mut groups: Vec<Group> = vec![];
    let mut others: Vec<String> = vec![];
    for f in filters {
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(f) else { continue };
        let list_key = ["ids", "authors", "#e", "#p", "#a", "#q"].into_iter().find(|k| obj.get(*k).is_some_and(|v| v.is_array()));
        match list_key {
            // one list field and no `limit` (a limit applies to the whole filter, so do not join)
            // any other tag filter (#d, #t, …) makes it a different query: keep it whole
            Some(k) if !obj.contains_key("limit")
                && ["ids", "authors", "#e", "#p", "#a", "#q"].iter().filter(|x| obj.contains_key(**x)).count() == 1
                && !obj.keys().any(|x| x.starts_with('#') && !["#e", "#p", "#a", "#q"].contains(&x.as_str())) => {
                let mut rest = obj.clone();
                let list = rest.remove(k).and_then(|v| v.as_array().cloned()).unwrap_or_default();
                let key = Value::Object(rest.clone()).to_string();
                match groups.iter_mut().find(|g| g.0 == key && g.1 == k) {
                    Some(g) => {
                        for v in list {
                            if !g.3.contains(&v) {
                                g.3.push(v);
                            }
                        }
                    }
                    None => {
                        let mut uniq = vec![];
                        for v in list {
                            if !uniq.contains(&v) {
                                uniq.push(v);
                            }
                        }
                        groups.push((key, k.to_string(), rest, uniq));
                    }
                }
            }
            _ => {
                let s = Value::Object(obj).to_string();
                if !others.contains(&s) {
                    others.push(s);
                }
            }
        }
    }
    let mut out: Vec<String> = groups
        .into_iter()
        .filter(|g| !g.3.is_empty())
        .map(|(_, k, mut rest, list)| {
            rest.insert(k, Value::Array(list));
            Value::Object(rest).to_string()
        })
        .collect();
    out.extend(others);
    out
}

/// Most relays drop the connection on messages over 128 KB (NIP-11 max_message_length).
const MAX_REQ_BYTES: usize = 96 * 1024;
/// Long lists in one filter are split into filters of at most this many entries.
const MAX_LIST: usize = 300;

/// Split filters so that no list (authors / ids / #e / #p) is longer than MAX_LIST
/// and no REQ message is bigger than MAX_REQ_BYTES. Returns (subscription id,
/// comma-joined filters); the first part keeps `sub_id`, the rest are `sub_id~1`, ...
pub fn split_req(sub_id: &str, filters: &[String]) -> Vec<(String, String)> {
    let mut small: Vec<String> = vec![];
    for f in filters {
        let Ok(serde_json::Value::Object(obj)) = serde_json::from_str::<serde_json::Value>(f) else {
            small.push(f.clone());
            continue;
        };
        let long = ["authors", "ids", "#e", "#p"].iter().find(|k| obj.get(**k).and_then(|v| v.as_array()).is_some_and(|a| a.len() > MAX_LIST));
        match long {
            Some(k) => {
                let list = obj[*k].as_array().cloned().unwrap_or_default();
                for chunk in list.chunks(MAX_LIST) {
                    let mut o = obj.clone();
                    o.insert(k.to_string(), serde_json::Value::Array(chunk.to_vec()));
                    // replaceable kinds (profiles, lists): one event per author is
                    // expected, so ask for as many (relays cut at their default limit otherwise)
                    if *k == "authors" && !o.contains_key("limit") {
                        let replaceable = o.get("kinds").and_then(|v| v.as_array()).is_some_and(|ks| {
                            !ks.is_empty() && ks.iter().all(|x| x.as_u64().is_some_and(|n| n == 0 || n == 3 || (10000..20000).contains(&n)))
                        });
                        if replaceable {
                            o.insert("limit".into(), serde_json::json!(chunk.len()));
                        }
                    }
                    small.push(serde_json::Value::Object(o).to_string());
                }
            }
            None => small.push(f.clone()),
        }
    }
    let mut out: Vec<(String, String)> = vec![];
    let mut cur: Vec<String> = vec![];
    let mut size = 0;
    for f in small {
        if !cur.is_empty() && size + f.len() + 1 > MAX_REQ_BYTES {
            out.push((String::new(), cur.join(",")));
            cur.clear();
            size = 0;
        }
        size += f.len() + 1;
        cur.push(f);
    }
    if !cur.is_empty() || out.is_empty() {
        out.push((String::new(), cur.join(",")));
    }
    out.into_iter().enumerate().map(|(i, (_, b))| (if i == 0 { sub_id.to_string() } else { format!("{sub_id}~{i}") }, b)).collect()
}

fn json_str(s: &str) -> String {
    serde_json::Value::String(s.to_string()).to_string()
}

/// What every relay connection shares with the pool.
struct Shared {
    store: Arc<Store>,
    subs: Arc<Mutex<BTreeMap<String, String>>>,
    on_change: Arc<dyn Fn() + Send + Sync>,
    pending: Pending,
    outbox: Outbox,
    accepted: Accepted,
}

async fn run_relay(url: String, mut rx: mpsc::UnboundedReceiver<Cmd>, status: Arc<Mutex<RelayStatus>>, shared: Shared) {
    let Shared { store, subs, on_change, pending, outbox, accepted } = shared;
    let mut backoff = Duration::from_secs(1);
    let mut failures: u32 = 0;
    let set = |f: &dyn Fn(&mut RelayStatus)| {
        f(&mut status.lock().unwrap());
        on_change();
    };
    loop {
        set(&|s| s.state = ConnState::Connecting);
        let started = Instant::now();
        let conn = tokio::time::timeout(Duration::from_secs(10), crate::tls::connect_ws(url.as_str())).await;
        match conn {
            Ok(Ok((ws, _))) => {
                let ms = started.elapsed().as_millis() as u32;
                set(&|s| {
                    s.connection += 1;
                    s.state = ConnState::Connected;
                    s.connect_ms = Some(ms);
                    s.last_error = None;
                });
                let connection = status.lock().unwrap().connection;
                let connected_at = Instant::now();
                let (mut w, mut r) = ws.split();
                let mut reqs: Vec<String> = subs
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|(id, body)| format!("[\"REQ\",{},{body}]", json_str(id)))
                    .collect();
                // send our events this relay has not accepted yet (posted while it was down)
                {
                    let ob = outbox.lock().unwrap();
                    for entry in ob.values().filter(|e| e.missing.contains(&url)) {
                        reqs.push(entry.msg.clone());
                        if let Some(list) = &entry.metadata { reqs.push(list.clone()); }
                    }
                }
                let mut ok = true;
                for q in reqs {
                    if w.send(Message::text(q)).await.is_err() {
                        ok = false;
                        break;
                    }
                }
                // the loop ends with `break` (connection lost) or `return` (stop)
                if ok { loop {
                    tokio::select! {
                        cmd = rx.recv() => match cmd {
                            Some(Cmd::SendOnce(epoch, _)) if epoch != connection => {}
                            Some(Cmd::Send(m) | Cmd::SendOnce(_, m)) => {
                                if w.send(Message::text(m)).await.is_err() { break; }
                            }
                            Some(Cmd::Stop) | None => {
                                let _ = w.close().await;
                                return;
                            }
                            Some(Cmd::Wake) => {}
                        },
                        msg = r.next() => match msg {
                            Some(Ok(Message::Text(t))) => { handle_message(t.as_str(), &url, &store, &status, &pending, &outbox, &accepted); on_change(); }
                            Some(Ok(Message::Close(_))) | None => break,
                            Some(Ok(_)) => {}
                            Some(Err(e)) => {
                                let e = e.to_string();
                                set(&|s| s.last_error = Some(e.clone()));
                                break;
                            }
                        },
                    }
                } }
                // a connection that lasted a while: start over with a short wait.
                // one that dropped right away (auth required, rejects our REQ, ...)
                // counts as a failure, so it is not redialed every second.
                if connected_at.elapsed() >= Duration::from_secs(30) {
                    backoff = Duration::from_secs(1);
                    failures = 0;
                } else {
                    failures += 1;
                }
            }
            Ok(Err(e)) => {
                let e = e.to_string();
                failures += 1;
                // a name that does not resolve will not start resolving in a few seconds
                if is_dns_error(&e) {
                    failures = MAX_RETRIES + 1;
                }
                set(&|s| s.last_error = Some(e.clone()));
            }
            Err(_) => {
                failures += 1;
                set(&|s| s.last_error = Some("connect timeout".into()));
            }
        }
        if failures > MAX_RETRIES {
            // give up until woken; our unsent events stay in the outbox for the other relays
            set(&|s| s.state = ConnState::GaveUp);
            loop {
                match rx.recv().await {
                    Some(Cmd::Stop) | None => return,
                    Some(Cmd::Wake) => break,
                    Some(Cmd::Send(_) | Cmd::SendOnce(_, _)) => {}
                }
            }
            failures = 0;
            backoff = Duration::from_secs(1);
            continue;
        }
        set(&|s| s.state = ConnState::Disconnected);
        // wait before reconnecting (exponential backoff), but still obey Stop / Wake
        let sleep = tokio::time::sleep(backoff);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = &mut sleep => break,
                cmd = rx.recv() => match cmd {
                    Some(Cmd::Stop) | None => return,
                    Some(Cmd::Wake) => break,
                    Some(Cmd::Send(_) | Cmd::SendOnce(_, _)) => {} // dropped while offline; subs and the outbox are replayed on connect
                },
            }
        }
        backoff = (backoff * 2).min(Duration::from_secs(60));
    }
}

/// Sub id of `["EVENT","<id>",...]` / `["EOSE","<id>"]` without parsing the event.
fn sub_id_of(text: &str, prefix: &str) -> Option<String> {
    let rest = text.strip_prefix(prefix)?.trim_start().strip_prefix(',')?.trim_start().strip_prefix('"')?;
    Some(rest[..rest.find('"')?].to_string())
}

fn created_at_of(text: &str) -> Option<u64> {
    let i = text.find("\"created_at\"")? + 12;
    let rest = text[i..].trim_start().strip_prefix(':')?.trim_start();
    rest[..rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len())].parse().ok()
}

fn handle_message(text: &str, url: &str, store: &Store, status: &Mutex<RelayStatus>, pending: &Pending, outbox: &Outbox, accepted_by: &Accepted) {
    if text.starts_with("[\"EVENT\"") {
        let _ = store.ingest_from(text, url);
        if let Some(id) = sub_id_of(text, "[\"EVENT\"") {
            if let Some(tx) = pending.lock().unwrap().get(&id) {
                if id.starts_with("mute") {
                    let _ = tx.send(QueryReply::Mute(text.to_owned()));
                } else if let Some(t) = created_at_of(text) {
                    let _ = tx.send(QueryReply::Event(t));
                }
            }
        }
    } else if text.starts_with("[\"EOSE\"") {
        if let Some(id) = sub_id_of(text, "[\"EOSE\"") {
            if let Some(tx) = pending.lock().unwrap().get(&id) {
                let _ = tx.send(QueryReply::Eose);
            }
        }
    } else if text.starts_with("[\"OK\"") {
        // ["OK", <id>, false, "rate-limited: ..."]
        if let Ok(serde_json::Value::Array(a)) = serde_json::from_str::<serde_json::Value>(text) {
            let accepted = a.get(2).and_then(|v| v.as_bool()).unwrap_or(true);
            let reason = a.get(3).and_then(|v| v.as_str()).unwrap_or("");
            let id = a.get(1).and_then(|v| v.as_str()).unwrap_or("");
            // accepted, or a duplicate the relay already has: done
            if accepted || reason.starts_with("duplicate:") {
                let mut a = accepted_by.lock().unwrap();
                if a.len() > 5000 {
                    a.clear();
                }
                let v = a.entry(id.to_string()).or_default();
                if !v.iter().any(|x| x == url) {
                    v.push(url.to_string());
                }
            }
            let mut ob = outbox.lock().unwrap();
            if accepted || reason.starts_with("duplicate:") || reason.starts_with("invalid:") || reason.starts_with("pow:") || reason.starts_with("blocked:") {
                // delivered (or this relay will never take it): done for this relay
                if let Some(e) = ob.get_mut(id) {
                    e.missing.remove(url);
                    e.accepted_somewhere |= accepted || reason.starts_with("duplicate:");
                    if e.missing.is_empty() {
                        ob.remove(id);
                    }
                }
            }
            drop(ob);
            if !accepted && (reason.starts_with("rate-limited:") || reason.starts_with("blocked:")) {
                let mut s = status.lock().unwrap();
                s.backoff_until = Some(Instant::now() + SEND_BACKOFF);
                s.last_error = Some(reason.to_string());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sub_id_and_created_at() {
        let e = r#"["EVENT", "q12",{"id":"x","created_at": 1700000123,"kind":42}]"#;
        assert_eq!(sub_id_of(e, "[\"EVENT\"").as_deref(), Some("q12"));
        assert_eq!(created_at_of(e), Some(1700000123));
        assert_eq!(sub_id_of(r#"["EOSE","q3"]"#, "[\"EOSE\"").as_deref(), Some("q3"));
    }

    #[test]
    fn one_shots_are_merged() {
        let f = |s: &str| s.to_string();
        let merged = merge_filters(&[
            f(r##"{"ids":["a","b"]}"##),
            f(r##"{"kinds":[0],"authors":["p1"]}"##),
            f(r##"{"ids":["b","c"]}"##),
            f(r##"{"kinds":[0],"authors":["p2","p1"]}"##),
            f(r##"{"kinds":[7],"#e":["x"],"since":5}"##),
            f(r##"{"kinds":[7],"#e":["y"],"since":5}"##),
            f(r##"{"kinds":[40],"since":9,"limit":300}"##),
            f(r##"{"kinds":[40],"since":9,"limit":300}"##),
            f(r##"{"kinds":[9735],"#e":["z"],"limit":10}"##),
        ]);
        let vals: Vec<serde_json::Value> = merged.iter().map(|m| serde_json::from_str(m).unwrap()).collect();
        assert_eq!(vals.len(), 5, "{merged:?}");
        assert!(vals.iter().any(|v| v["ids"] == serde_json::json!(["a", "b", "c"])));
        assert!(vals.iter().any(|v| v["authors"] == serde_json::json!(["p1", "p2"]) && v["kinds"] == serde_json::json!([0])));
        assert!(vals.iter().any(|v| v["#e"] == serde_json::json!(["x", "y"]) && v["since"] == 5));
        // limit filters are kept as they are, repeats dropped
        assert_eq!(vals.iter().filter(|v| v["kinds"] == serde_json::json!([40])).count(), 1);
        assert!(vals.iter().any(|v| v["kinds"] == serde_json::json!([9735]) && v["limit"] == 10));
    }

    #[test]
    fn big_filters_are_split() {
        let authors: Vec<String> = (0..1101).map(|i| format!("{:064x}", i)).collect();
        let f = serde_json::json!({"kinds": [1, 6], "authors": authors, "limit": 200}).to_string();
        let small = serde_json::json!({"kinds": [5], "#p": ["a"]}).to_string();
        let parts = split_req("feed-home", &[f, small.clone()]);
        let mut total = 0;
        for (i, (id, body)) in parts.iter().enumerate() {
            assert_eq!(id, &if i == 0 { "feed-home".to_string() } else { format!("feed-home~{i}") });
            assert!(body.len() + 40 < 128 * 1024, "part {i} is {} bytes", body.len());
            let v: Vec<serde_json::Value> = serde_json::from_str(&format!("[{body}]")).unwrap();
            for f in &v {
                if let Some(a) = f.get("authors").and_then(|a| a.as_array()) {
                    assert!(a.len() <= 300);
                    total += a.len();
                }
            }
        }
        assert_eq!(total, 1101, "no author lost");
        assert!(parts.last().unwrap().1.contains("\"#p\""));
        // small requests stay one message with the same id
        let one = split_req("x", &[small]);
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].0, "x");
    }
}

#[cfg(test)]
mod dns_tests {
    use super::is_dns_error;

    #[test]
    fn recognises_dns_failures() {
        assert!(is_dns_error("IO error: failed to lookup address information: nodename nor servname provided, or not known"));
        assert!(is_dns_error("failed to lookup address information: Name or service not known"));
        assert!(!is_dns_error("HTTP error: 200 OK"));
        assert!(!is_dns_error("Connection refused (os error 61)"));
    }
}

#[cfg(test)]
mod merge_d_tests {
    use super::*;
    #[test]
    fn d_tag_filters_stay_apart() {
        let a = r##"{"kinds":[31892,31893],"authors":["aa"],"#d":["x"]}"##.to_string();
        let b = r##"{"kinds":[31892,31893],"authors":["bb"],"#d":["y"]}"##.to_string();
        let m = merge_filters(&[a.clone(), b.clone()]);
        println!("{m:?}");
        assert_eq!(m.len(), 2);
    }
}

/// Send one message to a relay we are not otherwise connected to, wait for its
/// OK (or 8 s), then close. Used to tell relays dropped from / added to our
/// relay list about the new list.
pub async fn send_once(url: &str, msg: &str) -> Result<(), String> {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let (mut ws, _) = tokio::time::timeout(Duration::from_secs(6), crate::tls::connect_ws(url)).await.map_err(|_| "timeout")?.map_err(|e| e.to_string())?;
    ws.send(Message::text(msg.to_string())).await.map_err(|e| e.to_string())?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while let Ok(Some(Ok(m))) = tokio::time::timeout_at(deadline, ws.next()).await {
        if let Message::Text(t) = m {
            if t.starts_with("[\"OK\"") {
                break;
            }
        }
    }
    let _ = ws.close(None).await;
    Ok(())
}
