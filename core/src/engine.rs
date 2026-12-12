//! The object Swift talks to. Owns the tokio runtime, nostrdb and the relay
//! pool, runs cluster discovery, and exposes small records over UniFFI.

mod private_mutes;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use nostr::prelude::*;

use crate::cluster::{self, Query};
use crate::discovery::{self, Collected};
use crate::relay::{ConnState, RelayPool};
use crate::store::{Store, DEFAULT_MAPSIZE};

pub const DEFAULT_CLUSTER: &str = "jp-cluster";
pub const DEFAULT_SEED: &str = "wss://r.kojira.io/";
/// Used when no cluster member is usable (NIP-65 style fallback).
pub const FALLBACK_RELAYS: [&str; 3] = ["wss://yabu.me/", "wss://r.kojira.io/", "wss://x.kojira.io/"];
pub const CONTEXT_ID: &str = "nosnya";
/// Relays that support NIP-50 search (asked in parallel; results land in nostrdb).
pub const SEARCH_RELAYS: [&str; 4] = ["wss://search.nos.today/", "wss://r.kojira.io/", "wss://x.kojira.io/", "wss://nostr.wine/"];

/// Overlap when resuming a subscription from the newest cached note (seconds).
const SINCE_OVERLAP: u64 = 600;

/// NIP-89 client name added to our events.
pub const CLIENT_NAME: &str = "nosnya";

/// NIP-89 `["client", name, ...]` of an event.
fn client_of(tags: &[Vec<String>]) -> Option<String> {
    tags.iter()
        .find(|t| t.first().map(String::as_str) == Some("client"))
        .and_then(|t| t.get(1))
        .map(|s| s.trim().chars().take(40).collect::<String>())
        .filter(|s| !s.is_empty())
}

/// Who signs our events.
#[derive(Clone)]
pub enum Signer {
    Local(Keys),
    Remote(Arc<crate::nip46::RemoteSigner>),
    /// npub only: can read, cannot post
    ReadOnly(PublicKey),
}

impl Signer {
    fn pubkey(&self) -> PublicKey {
        match self {
            Signer::Local(k) => k.public_key(),
            Signer::Remote(r) => r.user_pubkey(),
            Signer::ReadOnly(p) => *p,
        }
    }
}

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum NosnyaError {
    #[error("{0}")]
    Msg(String),
}

macro_rules! from_err {
    ($($t:ty),*) => {$(
        impl From<$t> for NosnyaError {
            fn from(e: $t) -> Self { NosnyaError::Msg(e.to_string()) }
        }
    )*};
}
from_err!(std::io::Error, crate::store::StoreError, nostr::error::Error);

/// Some conversions (e.g. to_bech32 of a valid key) cannot fail: `Infallible`
/// has no values, so there is nothing to convert.
impl From<std::convert::Infallible> for NosnyaError {
    fn from(e: std::convert::Infallible) -> Self {
        match e {}
    }
}

/// Swift implements this to hear about changes (batched, at most every 100 ms).
#[uniffi::export(with_foreign)]
pub trait Observer: Send + Sync {
    fn changed(&self);
}

#[derive(uniffi::Record, Clone)]
pub struct Message42 {
    pub id: String,
    pub pubkey: String,
    pub author: String,
    /// kind 0 picture URL, if known
    pub picture: Option<String>,
    pub created_at: u64,
    pub content: String,
    pub segments: Vec<crate::content::Segment>,
    pub reply_to: Option<String>,
    /// author and first line of the message replied to, when stored
    pub reply_preview: Option<String>,
    pub reactions: Vec<ReactionCount>,
    /// NIP-89 `client` tag of the event ("via …")
    pub client: Option<String>,
    pub mine: bool,
    /// the author has a lightning address: show the zap button
    pub zappable: bool,
}

#[derive(uniffi::Record, Clone, PartialEq)]
pub struct Profile {
    pub pubkey: String,
    pub npub: String,
    /// display name (falls back to name, then short npub)
    pub name: String,
    pub username: String,
    pub about: String,
    pub picture: Option<String>,
    pub banner: Option<String>,
    pub website: String,
    pub nip05: String,
    pub lud16: String,
    /// has a lightning address (lud16 or lud06): show the zap button
    pub zappable: bool,
    /// number of accounts this user follows (None until their kind 3 arrives)
    pub following: Option<u32>,
    /// true when we follow them
    pub followed_by_me: bool,
    pub is_me: bool,
    /// about text split into segments (links, mentions, hashtags)
    pub about_segments: Vec<crate::content::Segment>,
    /// every other field of the kind 0 content, in its own order (key, value as text)
    pub extra: Vec<ProfileField>,
    /// id of the kind 0 event shown (for "JSON を表示")
    pub event_id: Option<String>,
    /// NIP-38 user status (kind 30315, d = "general"), if set and not expired
    pub status: Option<String>,
    /// kind 0 `birthday` ({year?, month?, day?}) as text, e.g. "8月25日" / "1990年8月25日"
    pub birthday: Option<String>,
    /// today is the birthday
    pub birthday_today: bool,
}

#[derive(uniffi::Record, Clone, PartialEq)]
pub struct ProfileField {
    pub key: String,
    pub value: String,
}

#[derive(uniffi::Record, Clone, PartialEq)]
pub struct NoteSearch {
    pub items: Vec<FeedRow>,
    /// all search relays answered (or timed out)
    pub done: bool,
    /// no more pages
    pub exhausted: bool,
}

#[derive(uniffi::Record, Clone, PartialEq)]
pub struct PeopleSearch {
    pub items: Vec<Profile>,
    pub done: bool,
    pub exhausted: bool,
}

#[derive(Clone)]
struct SearchState {
    ids: Vec<String>,
    done: bool,
    kind: String,
    query: String,
    author: Option<String>,
    /// no older results on the relays
    exhausted: bool,
    pages: u32,
}

/// The original note inside a repost.
#[derive(uniffi::Record, Clone, PartialEq)]
pub struct RepostedNote {
    pub id: String,
    pub pubkey: String,
    pub author: String,
    pub picture: Option<String>,
    pub created_at: u64,
    pub segments: Vec<crate::content::Segment>,
    pub client: Option<String>,
    pub zappable: bool,
    /// it is a reply: a short preview of what it answers
    pub reply_to_content: Option<String>,
}

#[derive(uniffi::Record, Clone, PartialEq)]
pub struct MentionCandidate {
    pub pubkey: String,
    pub npub: String,
    pub name: String,
    pub username: String,
    pub picture: Option<String>,
}

#[derive(uniffi::Record, Clone, PartialEq)]
pub struct MutedPerson {
    pub pubkey: String,
    pub name: String,
    pub picture: Option<String>,
}

#[derive(uniffi::Record, Clone, PartialEq)]
pub struct MuteList {
    pub people: Vec<MutedPerson>,
    pub words: Vec<String>,
}

#[derive(uniffi::Record, Clone, PartialEq)]
pub struct ZapTotal {
    pub count: u32,
    pub sats: u64,
    pub mine: bool,
}

#[derive(uniffi::Record, Clone, PartialEq, Default)]
pub struct EditableProfile {
    pub name: String,
    pub display_name: String,
    pub about: String,
    pub picture: String,
    pub banner: String,
    pub website: String,
    pub nip05: String,
    pub lud16: String,
    /// 0 = not set
    pub birth_year: u32,
    pub birth_month: u32,
    pub birth_day: u32,
}

#[derive(uniffi::Record, Clone, PartialEq)]
pub struct CategoryCount {
    pub name: String,
    pub count: u32,
}

#[derive(uniffi::Record, Clone, PartialEq)]
pub struct AddrSummary {
    pub title: String,
    pub summary: String,
}

#[derive(uniffi::Record, Clone, PartialEq)]
pub struct AddrEvent {
    pub id: String,
    pub kind: u32,
    pub pubkey: String,
    pub author: String,
    pub picture: Option<String>,
    pub identifier: String,
    pub created_at: u64,
    /// title / name tag, or "title" / "name" in JSON content, else the d identifier
    pub title: String,
    /// summary tag, description, or the start of the text content
    pub summary: String,
    /// for long-form articles (30023): the content as segments
    pub segments: Vec<crate::content::Segment>,
}

#[derive(uniffi::Record, Clone, PartialEq)]
pub struct YoRow {
    pub id: String,
    /// the other person (sender of a received Yo, recipient of a sent one)
    pub pubkey: String,
    pub name: String,
    pub picture: Option<String>,
    pub created_at: u64,
}

#[derive(uniffi::Record, Clone, PartialEq)]
pub struct CustomEmoji {
    pub shortcode: String,
    pub url: String,
    /// title of the emoji set it came from ("" for the user's own list)
    pub set: String,
}

#[derive(uniffi::Record, Clone, PartialEq)]
pub struct SigningStatus {
    pub waiting: u32,
    pub last_error: Option<String>,
}

#[derive(uniffi::Record, Clone, PartialEq)]
pub struct ReactionCount {
    /// "+" is shown as ❤️; custom emoji have `url`
    pub content: String,
    pub url: Option<String>,
    pub count: u32,
    pub mine: bool,
}

/// One row of a generic feed (timeline / notifications).
#[derive(uniffi::Record, Clone, PartialEq)]
pub struct FeedRow {
    pub id: String,
    pub pubkey: String,
    pub author: String,
    pub picture: Option<String>,
    pub created_at: u64,
    pub kind: u32,
    pub content: String,
    pub segments: Vec<crate::content::Segment>,
    /// for reactions / reposts / replies: the note they point at
    pub target: Option<String>,
    /// short text of the target note, when we have it
    pub target_content: Option<String>,
    /// NIP-89 `client` tag of the event ("via …")
    pub client: Option<String>,
    /// kind 7 with a custom emoji: its image URL
    pub emoji_url: Option<String>,
    /// a valid Yo (nostr-yo SPEC rules 1-6) addressed to us
    pub is_yo: bool,
    pub mine: bool,
    /// the author has a lightning address (lud16 / lud06): show the zap button
    pub zappable: bool,
    /// kind 6: the reposted note itself, drawn as a normal post under "X reposted"
    pub reposted: Option<RepostedNote>,
    /// reaction counts, one chip per kind of reaction (filled only when the
    /// timeline shows them)
    pub reactions: Vec<ReactionCount>,
    /// the link card of this post (or of the reposted note) is ready: changes
    /// when it arrives, so the list measures the row again
    pub card_ready: bool,
    /// how many of the embedded notes / addressable events (quotes, drawings…)
    /// are here: changes when one arrives, so the row is measured again
    pub embeds_ready: u32,
}

/// Who reacted to a note, grouped by reaction (for the "who reacted" sheet).
#[derive(uniffi::Record, Clone, PartialEq)]
pub struct ReactionGroup {
    pub content: String,
    pub url: Option<String>,
    pub people: Vec<Reactor>,
}

#[derive(uniffi::Record, Clone, PartialEq)]
pub struct Reactor {
    pub pubkey: String,
    pub name: String,
    pub picture: Option<String>,
    pub created_at: u64,
    pub mine: bool,
}

#[derive(uniffi::Record, Clone)]
pub struct ChannelRow {
    pub id: String,
    pub name: String,
    pub about: String,
    pub picture: String,
    pub last_at: u64,
    pub last_author: String,
    pub last_content: String,
    pub recent_count: u32,
    /// category from NIP-32 labels (curators first)
    pub category: Option<String>,
    /// adult channel (labelled nsfw by a curator or 3+ users, or content-warning on the channel)
    pub nsfw: bool,
    /// in our kind 10005 list
    pub joined: bool,
}

#[derive(uniffi::Record, Clone)]
pub struct RelayRow {
    pub url: String,
    /// "connected" | "connecting" | "disconnected"
    pub state: String,
    pub connect_ms: Option<u32>,
    pub load: Option<u8>,
    /// "active" | "standby" | "busy" | "excluded" | "fallback"
    pub role: String,
    pub note: String,
}

#[derive(uniffi::Record, Clone)]
pub struct ClusterInfo {
    pub enabled: bool,
    pub name: String,
    pub seed: String,
    /// true when using cluster members; false when on fallback relays
    pub using_cluster: bool,
    pub relays: Vec<RelayRow>,
    pub status: String,
}

struct ClusterState {
    enabled: bool,
    name: String,
    seed: String,
    n: usize,
    active: Vec<String>,
    rows: Vec<RelayRow>,
    using_cluster: bool,
    status: String,
    nip11: HashMap<String, Option<String>>,
}

#[derive(uniffi::Object)]
pub struct Engine {
    rt: tokio::runtime::Runtime,
    store: Arc<Store>,
    pool: Arc<RelayPool>,
    keys: Mutex<Option<Signer>>,
    cluster: Arc<Mutex<ClusterState>>,
    observer: Arc<Mutex<Option<Arc<dyn Observer>>>>,
    names: Mutex<HashMap<String, String>>,
    pictures: Mutex<HashMap<String, Option<String>>>,
    /// channel id -> metadata (cleared when kind 40/41 arrive)
    chan_meta: Mutex<HashMap<String, Option<crate::store::ChannelInfo>>>,
    /// bumped whenever profiles / channel metadata arrive
    meta_gen: std::sync::atomic::AtomicU64,
    index: Mutex<crate::chanindex::ChannelIndex>,
    /// bumped whenever the channel index changes
    index_gen: std::sync::atomic::AtomicU64,
    /// oldest point the relays were asked about for the channel list
    list_cursor: Mutex<Option<u64>>,
    /// channel id -> oldest point the relays were asked about (None = no more)
    history_cursor: Mutex<HashMap<String, Option<u64>>>,
    loading: Mutex<std::collections::HashSet<String>>,
    fallback: Mutex<Vec<String>>,
    /// pubkeys whose kind 0 we already asked for (bounded)
    asked_profiles: Mutex<std::collections::HashSet<String>>,
    asked_notes: Mutex<std::collections::HashSet<String>>,
    pending_connect: Mutex<Option<tokio::task::JoinHandle<Result<crate::nip46::RemoteSigner, String>>>>,
    /// events handed to the remote signer and not yet signed
    signing_arc: Arc<std::sync::atomic::AtomicUsize>,
    sign_error_arc: Arc<Mutex<Option<String>>>,
    send_client_tag: std::sync::atomic::AtomicBool,
    /// hide replies / mentions with a link from people we do not follow (spam)
    hide_stranger_links: std::sync::atomic::AtomicBool,
    /// relays answered our kind 3 query (so "no list" really means empty)
    contacts_checked: Arc<std::sync::atomic::AtomicBool>,
    /// bumped when notes / reactions arrive (feeds show target text from them)
    note_gen: std::sync::atomic::AtomicU64,
    /// bumped when a deletion (kind 5) arrives or is made: lists must redraw
    del_gen: std::sync::atomic::AtomicU64,
    /// bumped when reactions (kind 7) arrive: timelines with counts redraw
    rx_gen: std::sync::atomic::AtomicU64,
    /// bumped when a link card arrives (rows with it must be measured again)
    card_gen: Arc<std::sync::atomic::AtomicU64>,
    /// quoted notes ("<id>") / addressable events ("a:<filter>") we asked relays for
    awaited: Mutex<std::collections::HashSet<String>>,
    /// timelines show reaction counts (setting)
    feed_reactions: std::sync::atomic::AtomicBool,
    ogp: crate::ogp::Ogp,
    /// set when a link preview finishes loading (picked up by the change ticker)
    dirty: Arc<std::sync::atomic::AtomicBool>,
    ogp_enabled: std::sync::atomic::AtomicBool,
    /// uploads made in this session: url -> blob (for NIP-92 imeta tags)
    media: Mutex<HashMap<String, crate::blossom::UploadedBlob>>,
    searches: Arc<Mutex<HashMap<u64, SearchState>>>,
    search_seq: std::sync::atomic::AtomicU64,
    /// bumped when labels (kind 1985) or our kind 10005 change
    cat_gen: Arc<std::sync::atomic::AtomicU64>,
    labels_cache: Mutex<Option<(u64, LabelsByChannel)>>,
    illegal_cache: Mutex<Option<(u64, std::collections::HashSet<String>)>>,
    mute_gen: std::sync::atomic::AtomicU64,
    mute_cache: Mutex<Option<(u64, std::sync::Arc<Mutes>)>>,
    /// a weak handle to ourselves, for tasks started from `&self` methods
    me: Mutex<std::sync::Weak<Engine>>,
    /// device-only mutes (never published): JSON file in the data directory
    local_mutes: Mutex<LocalMutes>,
    local_mutes_path: String,
    private_mutes: private_mutes::PrivateMutes,
}

/// Mutes kept only on this device (not sent to relays).
#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct LocalMutes {
    #[serde(default)]
    pub pubkeys: Vec<String>,
    #[serde(default)]
    pub words: Vec<String>,
}

impl LocalMutes {
    fn load(path: &str) -> Self {
        std::fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }
    fn save(&self, path: &str) {
        if let Ok(j) = serde_json::to_string(self) {
            let tmp = format!("{path}.tmp");
            if std::fs::write(&tmp, j).is_ok() {
                let _ = std::fs::rename(&tmp, path);
            }
        }
    }
}

/// Effective mute filters (local, private and legacy public).
#[derive(Default)]
pub struct Mutes {
    pub pubkeys: std::collections::HashSet<String>,
    pub words: Vec<String>,
}

impl Mutes {
    pub fn hides(&self, pubkey: &str, content: &str) -> bool {
        if self.pubkeys.contains(pubkey) {
            return true;
        }
        if self.words.is_empty() {
            return false;
        }
        let c = content.to_lowercase();
        self.words.iter().any(|w| c.contains(w.as_str()))
    }
}

/// Upper bound for the small per-engine caches. When exceeded the cache is
/// simply cleared: entries are cheap to rebuild from nostrdb.
const CACHE_MAX: usize = 2000;

fn install_crypto() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        #[allow(deprecated)]
        let p = rustls::crypto::ring::default_provider();
        let _ = p.install_default();
    });
}

#[uniffi::export]
impl Engine {
    /// `data_dir`: app container directory for nostrdb.
    #[uniffi::constructor]
    pub fn new(data_dir: String) -> Result<Arc<Self>, NosnyaError> {
        install_crypto();
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
        let store = Arc::new(Store::open(&format!("{data_dir}/ndb"), DEFAULT_MAPSIZE)?);
        let observer: Arc<Mutex<Option<Arc<dyn Observer>>>> = Arc::new(Mutex::new(None));
        // coalesce change notifications: a flag + a 100 ms ticker
        let dirty = Arc::new(std::sync::atomic::AtomicBool::new(true));
        {
            let dirty = dirty.clone();
            let observer = observer.clone();
            rt.spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_millis(100));
                loop {
                    tick.tick().await;
                    if dirty.swap(false, std::sync::atomic::Ordering::AcqRel) {
                        if let Some(o) = observer.lock().unwrap().clone() {
                            o.changed();
                        }
                    }
                }
            });
        }
        let d2 = dirty.clone();
        let pool = Arc::new(RelayPool::new(rt.handle().clone(), store.clone(), Arc::new(move || d2.store(true, std::sync::atomic::Ordering::Release))));
        let engine = Arc::new(Self {
            rt,
            store,
            pool,
            keys: Mutex::new(None),
            cluster: Arc::new(Mutex::new(ClusterState {
                enabled: true,
                name: DEFAULT_CLUSTER.into(),
                seed: DEFAULT_SEED.into(),
                n: 3,
                active: vec![],
                rows: vec![],
                using_cluster: false,
                status: "starting".into(),
                nip11: HashMap::new(),
            })),
            observer,
            names: Mutex::new(HashMap::new()),
            pictures: Mutex::new(HashMap::new()),
            chan_meta: Mutex::new(HashMap::new()),
            meta_gen: std::sync::atomic::AtomicU64::new(0),
            index: Mutex::new(Default::default()),
            index_gen: std::sync::atomic::AtomicU64::new(0),
            list_cursor: Mutex::new(None),
            history_cursor: Mutex::new(HashMap::new()),
            loading: Mutex::new(Default::default()),
            fallback: Mutex::new(FALLBACK_RELAYS.iter().map(|s| s.to_string()).collect()),
            asked_profiles: Mutex::new(Default::default()),
            asked_notes: Mutex::new(Default::default()),
            pending_connect: Mutex::new(None),
            signing_arc: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            sign_error_arc: Arc::new(Mutex::new(None)),
            send_client_tag: std::sync::atomic::AtomicBool::new(true),
            hide_stranger_links: std::sync::atomic::AtomicBool::new(true),
            contacts_checked: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            note_gen: std::sync::atomic::AtomicU64::new(0),
            del_gen: std::sync::atomic::AtomicU64::new(0),
            rx_gen: std::sync::atomic::AtomicU64::new(0),
            card_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            awaited: Mutex::new(Default::default()),
            feed_reactions: std::sync::atomic::AtomicBool::new(true),
            ogp: crate::ogp::Ogp::with_dir(&format!("{data_dir}/ogp")),
            dirty: dirty.clone(),
            ogp_enabled: std::sync::atomic::AtomicBool::new(true),
            media: Mutex::new(HashMap::new()),
            searches: Arc::new(Mutex::new(HashMap::new())),
            search_seq: std::sync::atomic::AtomicU64::new(0),
            cat_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            labels_cache: Mutex::new(None),
            illegal_cache: Mutex::new(None),
            mute_gen: std::sync::atomic::AtomicU64::new(0),
            mute_cache: Mutex::new(None),
            me: Mutex::new(std::sync::Weak::new()),
            private_mutes: private_mutes::PrivateMutes::default(),
            local_mutes: Mutex::new(LocalMutes::load(&format!("{data_dir}/local-mutes.json"))),
            local_mutes_path: format!("{data_dir}/local-mutes.json"),
        });
        // channel index from what nostrdb already has (all channels, not only recent)
        {
            let mut ix = engine.index.lock().unwrap();
            let _ = engine.store.scan_channel_notes(crate::store::KIND_CHANNEL_CREATE, 100_000, |n| ix.apply(n));
            let _ = engine.store.scan_channel_notes(crate::store::KIND_CHANNEL_MESSAGE, 200_000, |n| ix.apply(n));
        }
        // nostrdb ingests on its own threads; its subscriptions tell us about new notes
        {
            let msg_sub = engine.store.subscribe_kinds(&[40, 42])?;
            // deletions change what chat shows too (note_sub bumps note_gen; channels read index_gen)
            let meta_sub = engine.store.subscribe_kinds(&[0, 41, 10030, 30030])?;
            let relay_sub = engine.store.subscribe_kinds(&[10002])?;
            // our own relay list (created_at), to tell it apart from everyone else's 10002
            let mut last_list_at: u64 = 0;
            let cat_sub = engine.store.subscribe_kinds(&[1984, 1985, 10005])?;
            let mute_sub = engine.store.subscribe_kinds(&[10000])?;
            let mut last_me: Option<String> = None;
            // notes / reactions: only change what rows show, no cache to clear
            let note_sub = engine.store.subscribe_kinds(&[1, 5, 6, 7, 16, 9735, 30078, KIND_DRAWING as u64, KIND_DRAW_COLLAB as u64])?;
            let del_sub = engine.store.subscribe_kinds(&[5])?;
            let rx_sub = engine.store.subscribe_kinds(&[7])?;
            let weak = Arc::downgrade(&engine);
            *engine.me.lock().unwrap() = weak.clone();
            engine.rt.spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_millis(100));
                loop {
                    tick.tick().await;
                    let Some(e) = weak.upgrade() else { return };
                    let notes = e.store.poll_channel_notes(msg_sub, 1024);
                    let msgs = notes.len();
                    let created = notes.iter().any(|n| n.is_create);
                    if msgs > 0 {
                        let mut ix = e.index.lock().unwrap();
                        for n in notes {
                            ix.apply(n);
                        }
                        e.index_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    }
                    let meta = e.store.poll_new(meta_sub, 256) + usize::from(created);
                    if meta > 0 {
                        e.names.lock().unwrap().clear();
                        e.pictures.lock().unwrap().clear();
                        e.chan_meta.lock().unwrap().clear();
                        e.meta_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    }
                    // our relay list changed: re-pick relays when the cluster is off
                    let me_now = e.my_pubkey();
                    let switched = me_now != last_me;
                    last_me = me_now.clone();
                    // only OUR relay list changing matters (others' kind 10002 arrive all the time)
                    let mut mine_changed = false;
                    if e.store.poll_new(relay_sub, 256) > 0 {
                        if let Some(me) = me_now.as_ref() {
                            let at = e.store.feed(&serde_json::json!({"kinds": [10002], "authors": [me]}), 1, None).ok().and_then(|v| v.into_iter().last()).map(|n| n.created_at).unwrap_or(0);
                            if at != last_list_at {
                                last_list_at = at;
                                mine_changed = true;
                            }
                        }
                    }
                    if switched {
                        last_list_at = 0;
                    }
                    if (mine_changed || switched) && !e.cluster.lock().unwrap().enabled {
                        e.clone().refresh_cluster();
                    }
                    if e.store.poll_new(mute_sub, 1024) > 0 || switched {
                        e.mutes_changed();
                    }
                    if e.store.poll_new(cat_sub, 1024) > 0 {
                        e.cat_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                        dirty.store(true, std::sync::atomic::Ordering::Release);
                    }
                    let notes_n = e.store.poll_new(note_sub, 1024);
                    if notes_n > 0 {
                        e.note_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    }
                    // a quoted note / drawing we were waiting for arrived: rows with it grow
                    if notes_n + meta > 0 && e.embed_arrived() {
                        e.card_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    }
                    if e.store.poll_new(del_sub, 1024) > 0 {
                        e.del_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    }
                    if e.store.poll_new(rx_sub, 1024) > 0 {
                        e.rx_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    }
                    if msgs + meta + notes_n > 0 {
                        dirty.store(true, std::sync::atomic::Ordering::Release);
                    }
                }
            });
        }
        Ok(engine)
    }

    /// Relays used when no cluster member is usable. Call before `start`.
    pub fn set_fallback_relays(&self, urls: Vec<String>) {
        *self.fallback.lock().unwrap() = urls;
    }

    /// Cluster on/off before `start` without triggering discovery.
    pub fn configure_cluster(&self, enabled: bool) {
        self.cluster.lock().unwrap().enabled = enabled;
    }

    /// Add `["client","nosnya"]` (NIP-89) to our events. On by default.
    /// Hide replies and mentions that contain a URL from people we do not
    /// follow (link spam from throwaway keys). On by default.
    pub fn set_hide_stranger_links(&self, on: bool) {
        self.hide_stranger_links.store(on, std::sync::atomic::Ordering::Release);
        self.meta_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    pub fn set_send_client_tag(&self, on: bool) {
        self.send_client_tag.store(on, std::sync::atomic::Ordering::Release);
    }

    pub fn set_observer(&self, observer: Arc<dyn Observer>) {
        *self.observer.lock().unwrap() = Some(observer);
    }

    /// Start: connect to fallback relays at once, then refine with cluster discovery
    /// every 5 minutes. Subscribes to public chat.
    pub fn start(self: Arc<Self>) {
        let fallback = self.fallback_relays();
        self.pool.set_relays(&fallback);
        self.pool.subscribe(
            "chat",
            &[
                self.with_since(serde_json::json!({"kinds": [42], "limit": 500})),
                self.with_since(serde_json::json!({"kinds": [40, 41], "limit": 200})),
                // channel categories / adult labels (NIP-32)
                self.with_since(serde_json::json!({"kinds": [1985], "#L": [crate::curation::NS_CATEGORY, crate::curation::NS_CW], "limit": 2000})),
                // curators' illegal-content reports (NIP-56): those channels are never shown
                self.with_since(serde_json::json!({"kinds": [1984], "authors": crate::curation::CURATORS, "limit": 2000})),
            ],
        );
        {
            let pool = self.pool.clone();
            self.rt.spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(600)).await;
                    pool.retry_given_up();
                }
            });
        }
        let me = self.clone();
        self.rt.spawn(async move {
            loop {
                me.clone().refresh_cluster_inner().await;
                me.fetch_missing_meta();
                tokio::time::sleep(Duration::from_secs(300)).await;
            }
        });
        let me = self.clone();
        self.rt.spawn(async move {
            // channel metadata and profiles trickle in; fetch what is missing a few times
            for _ in 0..6 {
                tokio::time::sleep(Duration::from_secs(3)).await;
                me.fetch_missing_meta();
            }
        });
    }

    pub fn refresh_cluster(self: Arc<Self>) {
        let me = self.clone();
        self.rt.spawn(async move { me.refresh_cluster_inner().await });
    }

    pub fn set_cluster_enabled(self: Arc<Self>, enabled: bool) {
        self.cluster.lock().unwrap().enabled = enabled;
        self.refresh_cluster();
    }

    pub fn cluster_info(&self) -> ClusterInfo {
        let c = self.cluster.lock().unwrap();
        let statuses = self.pool.statuses();
        let mut rows = c.rows.clone();
        for r in rows.iter_mut() {
            if let Some(s) = statuses.iter().find(|s| s.url == r.url) {
                r.state = state_str(s.state).into();
                r.connect_ms = s.connect_ms;
            }
        }
        if !c.using_cluster {
            rows = statuses
                .iter()
                .map(|s| RelayRow {
                    url: s.url.clone(),
                    state: state_str(s.state).into(),
                    connect_ms: s.connect_ms,
                    load: None,
                    role: "fallback".into(),
                    note: s.last_error.clone().unwrap_or_default(),
                })
                .collect();
        }
        ClusterInfo { enabled: c.enabled, name: c.name.clone(), seed: c.seed.clone(), using_cluster: c.using_cluster, relays: rows, status: c.status.clone() }
    }

    // ---- keys ----

    /// Import an nsec / hex secret key. Returns the npub.
    pub fn login(&self, secret: String) -> Result<String, NosnyaError> {
        let k = Keys::parse(secret.trim())?;
        let npub = k.public_key().to_bech32()?;
        self.set_mute_session(Some(Signer::Local(k)));
        self.subscribe_me();
        Ok(npub)
    }

    /// NIP-46: pair with a `bunker://` URI. Blocks until the signer answers
    /// (call off the main thread). Returns the session JSON to keep in the Keychain.
    pub fn login_bunker(&self, uri: String) -> Result<String, NosnyaError> {
        let h = self.rt.handle().clone();
        let s = self.rt.block_on(crate::nip46::connect_bunker(&h, &uri)).map_err(NosnyaError::Msg)?;
        Ok(self.use_remote(s))
    }

    /// NIP-46 client-initiated pairing: returns a `nostrconnect://` URI to show
    /// (QR code / open in the signer app). Then call `wait_nostrconnect`.
    pub fn begin_nostrconnect(&self, relays: Vec<String>) -> Result<String, NosnyaError> {
        let relays: Vec<String> = if relays.is_empty() { crate::nip46::DEFAULT_CONNECT_RELAYS.iter().map(|s| s.to_string()).collect() } else { relays };
        let (uri, handle) = crate::nip46::start_nostrconnect(self.rt.handle(), relays).map_err(NosnyaError::Msg)?;
        *self.pending_connect.lock().unwrap() = Some(handle);
        Ok(uri)
    }

    /// Blocks (up to 5 minutes) until a signer accepts the nostrconnect URI.
    /// Returns the session JSON.
    pub fn wait_nostrconnect(&self) -> Result<String, NosnyaError> {
        let h = self.pending_connect.lock().unwrap().take().ok_or_else(|| NosnyaError::Msg("接続を始めていません".into()))?;
        let s = self.rt.block_on(h).map_err(|e| NosnyaError::Msg(e.to_string()))?.map_err(NosnyaError::Msg)?;
        Ok(self.use_remote(s))
    }

    pub fn cancel_nostrconnect(&self) {
        if let Some(h) = self.pending_connect.lock().unwrap().take() {
            h.abort();
        }
    }

    /// Restore a NIP-46 session saved earlier. Returns the npub.
    pub fn restore_remote(&self, session_json: String) -> Result<String, NosnyaError> {
        let sess: crate::nip46::Session = serde_json::from_str(&session_json).map_err(|e| NosnyaError::Msg(e.to_string()))?;
        let r = crate::nip46::restore(self.rt.handle(), &sess).map_err(NosnyaError::Msg)?;
        let npub = r.user_pubkey().to_bech32()?;
        self.set_mute_session(Some(Signer::Remote(Arc::new(r))));
        self.subscribe_me();
        Ok(npub)
    }

    /// "local" | "remote" | "none"
    pub fn signer_kind(&self) -> String {
        match &*self.keys.lock().unwrap() {
            Some(Signer::Local(_)) => "local",
            Some(Signer::Remote(_)) => "remote",
            Some(Signer::ReadOnly(_)) => "readonly",
            None => "none",
        }
        .into()
    }

    /// Approval URL sent by the remote signer, if it asked for one.
    pub fn signer_auth_url(&self) -> Option<String> {
        match &*self.keys.lock().unwrap() {
            Some(Signer::Remote(r)) => r.auth_url.lock().unwrap().clone(),
            _ => None,
        }
    }

    /// Posts waiting for the remote signer, and the last signing error.
    pub fn signing_status(&self) -> SigningStatus {
        SigningStatus { waiting: self.signing_arc.load(std::sync::atomic::Ordering::Acquire) as u32, last_error: self.sign_error_arc.lock().unwrap().clone() }
    }

    pub fn npub(&self) -> Option<String> {
        self.keys.lock().unwrap().as_ref().and_then(|k| k.pubkey().to_bech32().ok())
    }

    /// Read-only login with an npub (or hex). Returns the npub.
    pub fn login_readonly(&self, npub: String) -> Result<String, NosnyaError> {
        let p = PublicKey::parse(npub.trim())?;
        let n = p.to_bech32()?;
        self.set_mute_session(Some(Signer::ReadOnly(p)));
        self.subscribe_me();
        Ok(n)
    }

    pub fn logout(&self) {
        self.set_mute_session(None);
        self.pool.unsubscribe("me");
    }

    /// Generate a key pair. Returns the nsec (Swift stores it in the Keychain).
    pub fn generate_key(&self) -> Result<String, NosnyaError> {
        let k = Keys::generate();
        let nsec = k.secret_key().to_bech32()?;
        self.set_mute_session(Some(Signer::Local(k)));
        self.subscribe_me();
        Ok(nsec)
    }

    pub fn my_pubkey(&self) -> Option<String> {
        self.keys.lock().unwrap().as_ref().map(|k| k.pubkey().to_hex())
    }

    // ---- chat ----

    /// A page of all known channels, most recently active first.
    pub fn channels(&self, offset: u32, limit: u32) -> Vec<ChannelRow> {
        let page = self.index.lock().unwrap().page(offset as usize, limit as usize);
        page.into_iter().filter(|s| !self.is_blocked(&s.id)).map(|s| self.channel_row(s)).collect()
    }

    // ---- joined channels (NIP-51 kind 10005) and categories (NIP-32) ----

    /// Channels in our kind 10005 list, most recently active first.
    pub fn joined_channels(&self) -> Vec<ChannelRow> {
        let ids = self.joined_ids();
        // names / icons / last messages of joined channels we have not seen yet
        let missing: Vec<String> = ids.iter().filter(|id| self.channel_meta(id).is_none()).cloned().collect();
        for chunk in missing.chunks(100) {
            if self.asked_notes.lock().unwrap().insert(format!("joinedmeta:{}", chunk.join(","))) {
                self.pool.request_once(
                    "joinmeta",
                    &[
                        serde_json::json!({"ids": chunk}).to_string(),
                        serde_json::json!({"kinds": [41], "#e": chunk}).to_string(),
                        serde_json::json!({"kinds": [42], "#e": chunk, "limit": 100}).to_string(),
                    ],
                );
            }
        }
        let mut rows: Vec<ChannelRow> = ids
            .iter()
            .filter(|id| !self.is_blocked(id))
            .map(|id| {
                let e = self.index.lock().unwrap().get(id).unwrap_or(crate::chanindex::Entry { id: id.clone(), ..Default::default() });
                self.channel_row(e)
            })
            .collect();
        rows.sort_by_key(|x| std::cmp::Reverse(x.last_at));
        rows
    }

    /// Join / leave: edits our newest kind 10005 and republishes it (keeps other entries).
    pub fn set_joined(&self, channel_id: String, join: bool) -> Result<Vec<String>, NosnyaError> {
        let signer = self.keys.lock().unwrap().clone().ok_or_else(|| NosnyaError::Msg("鍵を設定してください".into()))?;
        let me = signer.pubkey().to_hex();
        let cur = self.store.feed(&serde_json::json!({"kinds": [10005], "authors": [me]}), 1, None).ok().and_then(|v| v.into_iter().last());
        let (mut tags, content) = cur.map(|n| (n.tags, n.content)).unwrap_or_default();
        tags.retain(|t| !(t.first().map(String::as_str) == Some("e") && t.get(1) == Some(&channel_id)));
        if join {
            tags.push(vec!["e".into(), channel_id.clone()]);
        }
        let tags: Vec<Tag> = tags.iter().filter_map(|t| Tag::parse(t.iter().map(String::as_str)).ok()).collect();
        let r = self.finish_plain(EventBuilder::new(Kind::Custom(10005), content).custom_created_at(self.next_replaceable_at(10005)), tags, &signer);
        self.cat_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        r
    }

    /// Categories with how many (non-adult, non-blocked) channels each has.
    pub fn channel_categories(&self) -> Vec<CategoryCount> {
        let labels = self.labels();
        let mut counts: HashMap<String, u32> = HashMap::new();
        for (id, l) in labels.iter() {
            if self.is_blocked(id) || l.is_nsfw() {
                continue;
            }
            if let Some(c) = l.category() {
                *counts.entry(c).or_default() += 1;
            }
        }
        crate::curation::CATEGORIES.iter().filter_map(|c| counts.get(*c).map(|n| CategoryCount { name: c.to_string(), count: *n })).collect()
    }

    /// Create a public chat channel (NIP-28 kind 40), label its category (NIP-32,
    /// so it shows under 見つける) and join it (kind 10005). Returns the channel id.
    pub fn create_channel(&self, name: String, about: String, picture: String, category: Option<String>) -> Result<String, NosnyaError> {
        let signer = self.keys.lock().unwrap().clone().ok_or_else(|| NosnyaError::Msg("鍵を設定してください".into()))?;
        let name = name.trim().to_string();
        if name.is_empty() {
            return Err(NosnyaError::Msg("チャンネル名を入れてください".into()));
        }
        let meta = serde_json::json!({"name": name, "about": about.trim(), "picture": picture.trim(), "relays": self.pool.urls()});
        let mut tags = vec![];
        if self.send_client_tag.load(std::sync::atomic::Ordering::Acquire) {
            tags.push(Tag::parse(["client", CLIENT_NAME])?);
        }
        let id = self.sign_publish_now(EventBuilder::new(Kind::ChannelCreation, meta.to_string()).tags(tags), &signer)?;
        if let Some(c) = category.filter(|c| crate::curation::CATEGORIES.contains(&c.as_str())) {
            let _ = self.set_channel_category(id.clone(), Some(c));
        }
        let _ = self.set_joined(id.clone(), true);
        Ok(id)
    }

    /// Newly created channels (kind 40 in the last `days` days), newest first.
    /// Adult-labelled ones only with `include_adult`; curator-reported illegal ones never.
    pub fn new_channels(&self, days: u32, limit: u32, include_adult: bool) -> Vec<ChannelRow> {
        let since = Timestamp::now().as_secs().saturating_sub(days as u64 * 86400);
        // ask relays for recent channel creations we may not have yet
        if self.asked_notes.lock().unwrap().insert(format!("newch:{}", since / 3600)) {
            self.pool.request_once("newch", &[serde_json::json!({"kinds": [40], "since": since, "limit": 300}).to_string()]);
        }
        let entries = self.index.lock().unwrap().created_since(since, limit as usize * 2);
        entries
            .into_iter()
            .filter(|e| !self.is_blocked(&e.id))
            .map(|e| self.channel_row(e))
            .filter(|r| include_adult || !r.nsfw)
            .take(limit as usize)
            .collect()
    }

    /// Channels in a category, most recently active first. `include_adult` shows nsfw ones too.
    /// The special name "成人向け" lists adult channels (only when `include_adult`).
    pub fn channels_in_category(&self, category: String, include_adult: bool) -> Vec<ChannelRow> {
        let labels = self.labels();
        let adult_list = category == "成人向け";
        if adult_list && !include_adult {
            return vec![];
        }
        let ids: Vec<String> = labels
            .iter()
            .filter(|(id, _)| !self.is_blocked(id))
            .filter(|(_, l)| if adult_list { l.is_nsfw() } else { l.category().as_deref() == Some(category.as_str()) && (include_adult || !l.is_nsfw()) })
            .map(|(id, _)| id.clone())
            .collect();
        // channels we have never seen: ask relays for their kind 40/41 (observer fires)
        let missing: Vec<String> = ids.iter().filter(|id| self.channel_meta(id).is_none()).cloned().collect();
        for chunk in missing.chunks(100) {
            if self.asked_notes.lock().unwrap().insert(format!("chmeta:{}", chunk[0])) {
                self.pool.request_once("catmeta", &[serde_json::json!({"ids": chunk}).to_string(), serde_json::json!({"kinds": [41, 42], "#e": chunk, "limit": 300}).to_string()]);
            }
        }
        let mut rows: Vec<ChannelRow> = ids
            .into_iter()
            .map(|id| {
                let e = self.index.lock().unwrap().get(&id).unwrap_or(crate::chanindex::Entry { id: id.clone(), ..Default::default() });
                self.channel_row(e)
            })
            .collect();
        rows.sort_by_key(|x| std::cmp::Reverse(x.last_at));
        rows
    }

    /// The user's own category for a channel (None = not set).
    pub fn my_channel_category(&self, channel_id: String) -> Option<String> {
        let me = self.my_pubkey()?;
        let evs = self.store.feed(&serde_json::json!({"kinds": [1985], "authors": [me], "#e": [channel_id], "#L": [crate::curation::NS_CATEGORY]}), 50, None).ok()?;
        let tuples: Vec<(String, u64, Vec<Vec<String>>)> = evs.into_iter().map(|n| (n.pubkey, n.created_at, n.tags)).collect();
        crate::curation::fold(&tuples).get(&channel_id)?.category()
    }

    /// Label a channel with a category (NIP-32 kind 1985). `category = None` clears ours.
    pub fn set_channel_category(&self, channel_id: String, category: Option<String>) -> Result<Vec<String>, NosnyaError> {
        let signer = self.keys.lock().unwrap().clone().ok_or_else(|| NosnyaError::Msg("鍵を設定してください".into()))?;
        if let Some(c) = &category {
            if !crate::curation::CATEGORIES.contains(&c.as_str()) {
                return Err(NosnyaError::Msg("そのカテゴリはありません".into()));
            }
        }
        let tags: Vec<Tag> = crate::curation::category_label_tags(&channel_id, category.as_deref())
            .iter()
            .filter_map(|t| Tag::parse(t.iter().map(String::as_str)).ok())
            .collect();
        let r = self.finish_plain(EventBuilder::new(Kind::Custom(1985), ""), tags, &signer);
        self.cat_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        r
    }

    /// Mark a channel as adult (NIP-32 content-warning nsfw label).
    pub fn report_channel_adult(&self, channel_id: String) -> Result<Vec<String>, NosnyaError> {
        let signer = self.keys.lock().unwrap().clone().ok_or_else(|| NosnyaError::Msg("鍵を設定してください".into()))?;
        let tags = vec![
            Tag::parse(["L", crate::curation::NS_CW])?,
            Tag::parse(["l", "nsfw", crate::curation::NS_CW])?,
            Tag::parse(["e", channel_id.as_str()])?,
        ];
        let r = self.finish_plain(EventBuilder::new(Kind::Custom(1985), ""), tags, &signer);
        self.cat_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        r
    }

    /// NIP-56 report of a channel as illegal (kind 1984, against the channel and its creator).
    /// A user's report alone does not hide anything; curators review reports.
    pub fn report_channel_illegal(&self, channel_id: String) -> Result<Vec<String>, NosnyaError> {
        let signer = self.keys.lock().unwrap().clone().ok_or_else(|| NosnyaError::Msg("鍵を設定してください".into()))?;
        let creator = self
            .store
            .feed(&serde_json::json!({"ids": [channel_id]}), 1, None)
            .ok()
            .and_then(|v| v.into_iter().next())
            .map(|n| n.pubkey)
            .ok_or_else(|| NosnyaError::Msg("チャンネルの作成者が分かりません".into()))?;
        let tags = vec![Tag::parse(["e", channel_id.as_str(), "illegal"])?, Tag::parse(["p", creator.as_str(), "illegal"])?];
        self.finish_plain(EventBuilder::new(Kind::Custom(1984), ""), tags, &signer)
    }

    pub fn categories_list(&self) -> Vec<String> {
        crate::curation::CATEGORIES.iter().map(|s| s.to_string()).collect()
    }

    /// Changes whenever labels or our joined list change.
    pub fn curation_version(&self) -> u64 {
        self.cat_gen.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Channels whose name (or about) contains `query`, most recently active first.
    /// Also asks the search relays for channel names (kind 40 / 41), so channels
    /// we have not seen yet show up as they arrive (observer fires).
    pub fn search_channels(&self, query: String, limit: u32) -> Vec<ChannelRow> {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return self.channels(0, limit);
        }
        {
            let mut asked = self.asked_notes.lock().unwrap();
            if asked.insert(format!("chsearch:{q}")) {
                let f = serde_json::json!({"kinds": [40, 41], "search": query.trim(), "limit": 100}).to_string();
                let store = self.store.clone();
                let dirty = self.dirty.clone();
                let relays: Vec<String> = SEARCH_RELAYS.iter().map(|s| s.to_string()).collect();
                self.rt.spawn(async move {
                    for url in relays {
                        let _ = search_relay(&url, &f, &store, |_| {}).await;
                        dirty.store(true, std::sync::atomic::Ordering::Release);
                    }
                });
            }
        }
        let ids = self.index.lock().unwrap().ids();
        let mut out = vec![];
        for id in ids {
            if self.is_blocked(&id) {
                continue;
            }
            let Some(info) = self.channel_meta(&id) else { continue };
            if info.name.to_lowercase().contains(&q) || info.about.to_lowercase().contains(&q) {
                if let Some(e) = self.index.lock().unwrap().get(&id) {
                    out.push(self.channel_row(e));
                }
            }
            if out.len() >= limit as usize {
                break;
            }
        }
        out
    }

    pub fn channel_count(&self) -> u32 {
        self.index.lock().unwrap().len() as u32
    }

    /// Changes whenever the channel list or names/pictures change.
    pub fn channels_version(&self) -> u64 {
        self.index_gen.load(std::sync::atomic::Ordering::Acquire) * 1_000_003 + self.meta_gen.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Ask relays for older channels (kind 40 and 42 before the oldest we know).
    /// Returns false when relays have nothing older.
    pub fn load_older_channels(self: Arc<Self>) -> bool {
        if !self.loading.lock().unwrap().insert("list".into()) {
            return true;
        }
        let until = {
            let c = *self.list_cursor.lock().unwrap();
            c.or_else(|| self.index.lock().unwrap().oldest()).unwrap_or_else(|| Timestamp::now().as_secs())
        };
        let me = self.clone();
        self.rt.spawn(async move {
            let f40 = serde_json::json!({"kinds": [40], "until": until, "limit": 200}).to_string();
            let f42 = serde_json::json!({"kinds": [42], "until": until, "limit": 500}).to_string();
            let (n, oldest) = me.pool.query(&[f40, f42], Duration::from_secs(10)).await;
            *me.list_cursor.lock().unwrap() = if n == 0 { Some(0) } else { oldest.map(|o| o.saturating_sub(1)) };
            me.loading.lock().unwrap().remove("list");
            me.fetch_missing_meta();
        });
        until > 0
    }

    /// Change token for a channel: differs whenever its newest messages change.
    pub fn channel_version(&self, channel_id: String, limit: u32) -> String {
        let (t, n) = self.store.channel_head(&channel_id, limit as i32);
        let g = self.meta_gen.load(std::sync::atomic::Ordering::Acquire);
        // deletions (kind 5) and reactions arrive as notes
        let d = self.del_gen.load(std::sync::atomic::Ordering::Acquire);
        let r = self.rx_gen.load(std::sync::atomic::Ordering::Acquire);
        let m = self.mute_gen.load(std::sync::atomic::Ordering::Acquire);
        format!("{t}:{n}:{g}:{d}:{r}:{m}")
    }

    /// Newest `limit` messages, oldest first. `before`: page back from this timestamp.
    pub fn messages(&self, channel_id: String, limit: u32, before: Option<u64>) -> Vec<Message42> {
        let rows = self.store.channel_messages(&channel_id, limit, before).unwrap_or_default();
        self.to_rows(rows)
    }


    pub fn messages_after(&self, channel_id: String, after: u64, limit: u32) -> Vec<Message42> {
        let rows = self.store.channel_messages_after(&channel_id, after, limit, Timestamp::now().as_secs()).unwrap_or_default();
        self.to_rows(rows)
    }

    /// Ask relays for messages older than `before` in this channel. The result
    /// lands in nostrdb; the UI pages it in with `messages(before:)`.
    /// Returns false when relays have no older messages.
    pub fn load_older_messages(self: Arc<Self>, channel_id: String, before: u64) -> bool {
        let key = format!("h:{channel_id}");
        if let Some(None) = self.history_cursor.lock().unwrap().get(&channel_id) {
            return false;
        }
        if !self.loading.lock().unwrap().insert(key.clone()) {
            return true;
        }
        let me = self.clone();
        self.rt.spawn(async move {
            let f = serde_json::json!({"kinds": [42], "#e": [channel_id], "until": before, "limit": 200}).to_string();
            let (n, oldest) = me.pool.query(&[f], Duration::from_secs(10)).await;
            // n counts the boundary message too (relays treat until as inclusive)
            let more = n > 1;
            me.history_cursor.lock().unwrap().insert(channel_id.clone(), if more { oldest } else { None });
            me.loading.lock().unwrap().remove(&key);
            me.fetch_missing_meta();
        });
        true
    }

    /// Subscribe to one channel's messages and fetch older ones.
    pub fn open_channel(&self, channel_id: String) {
        let f1 = self.with_since(serde_json::json!({"kinds": [42], "#e": [channel_id], "limit": 200}));
        let f2 = serde_json::json!({"ids": [channel_id]}).to_string();
        let f3 = self.with_since(serde_json::json!({"kinds": [41], "#e": [channel_id], "limit": 5}));
        self.pool.subscribe(&format!("ch-{}", &channel_id[..12.min(channel_id.len())]), &[f1, f2, f3]);
        self.fetch_deletions_for(&channel_id);
        self.fetch_reactions_for(&channel_id);
    }

    pub fn close_channel(&self, channel_id: String) {
        self.pool.unsubscribe(&format!("ch-{}", &channel_id[..12.min(channel_id.len())]));
    }

    /// Post a kind 42 to a channel. Adds the cluster tag when the cluster is on.
    /// Returns the relays it was sent to.
    pub fn post_message(&self, channel_id: String, content: String, reply_to: Option<String>) -> Result<Vec<String>, NosnyaError> {
        let keys = self.keys.lock().unwrap().clone().ok_or_else(|| NosnyaError::Msg("no key".into()))?;
        let relay_hint = self.pool.urls().into_iter().next().unwrap_or_default();
        let mut tags = vec![Tag::parse(["e", channel_id.as_str(), relay_hint.as_str(), "root"])?];
        tags.extend(self.imeta_tags(&content));
        if let Some(r) = reply_to.as_deref() {
            tags.push(Tag::parse(["e", r, relay_hint.as_str(), "reply"])?);
            // the author of the message we answer gets it in their notifications
            if let Some(n) = self.store.feed(&serde_json::json!({"ids": [r]}), 1, None).ok().and_then(|v| v.into_iter().next()) {
                if self.my_pubkey().as_deref() != Some(n.pubkey.as_str()) {
                    tags.push(Tag::parse(["p", n.pubkey.as_str()])?);
                }
            }
        }
        tags.extend(self.quote_tags(&content));
        let mentions = mention_tags(&content, &tags);
        tags.extend(mentions);
        tags.extend(self.custom_emoji_tags(&content));
        self.finish(EventBuilder::new(Kind::ChannelMessage, content), tags, &keys)
    }

    // ---- feeds: "home" (follows), "global", "notifications" ----

    /// Newest `limit` rows of a feed, oldest first. `before`: page back (exclusive).
    pub fn feed(&self, name: String, limit: u32, before: Option<u64>) -> Vec<FeedRow> {
        let Some(base) = self.feed_filter(&name) else { return vec![] };
        let rows = self.store.feed(&base, limit, before).unwrap_or_default();
        self.feed_rows(rows)
    }

    /// Rows after `after` (exclusive), oldest first.
    pub fn feed_after(&self, name: String, after: u64, limit: u32) -> Vec<FeedRow> {
        let Some(base) = self.feed_filter(&name) else { return vec![] };
        let rows = self.store.feed_after(&base, after, limit, Timestamp::now().as_secs()).unwrap_or_default();
        self.feed_rows(rows)
    }

    /// Change token: newest created_at + count of the head of the feed + meta generation.
    pub fn feed_version(&self, name: String) -> String {
        let Some(base) = self.feed_filter(&name) else { return String::new() };
        let head = self.store.feed(&base, 50, None).unwrap_or_default();
        // notifications show text of the notes they point at: refresh when notes arrive
        let g = self.meta_gen.load(std::sync::atomic::Ordering::Acquire)
            + if name == "notifications" { self.note_gen.load(std::sync::atomic::Ordering::Acquire) * 1_000_003 } else { 0 };
        let d = self.del_gen.load(std::sync::atomic::Ordering::Acquire);
        // reaction counts on rows: redraw when reactions arrive (only when shown)
        let r = if self.feed_reactions.load(std::sync::atomic::Ordering::Acquire) { self.rx_gen.load(std::sync::atomic::Ordering::Acquire) } else { 0 };
        let c = self.card_gen.load(std::sync::atomic::Ordering::Acquire);
        let m = self.mute_gen.load(std::sync::atomic::Ordering::Acquire);
        format!("{}:{}:{g}:{d}:{r}:{c}:{m}", head.last().map(|n| n.created_at).unwrap_or(0), head.len())
    }

    /// Notifications newer than `since` (unix seconds) from others, for the tab badge (capped at 99+).
    pub fn unread_notifications(&self, since: u64) -> u32 {
        let (Some(base), Some(me)) = (self.feed_filter("notifications"), self.my_pubkey()) else { return 0 };
        let now = Timestamp::now().as_secs();
        let stranger_link = self.stranger_link_filter();
        let mutes = self.mutes();
        self.store
            .feed_after(&base, since, 100, now + 60)
            .unwrap_or_default()
            .into_iter()
            .filter(|n| n.pubkey != me)
            .filter(|n| !stranger_link(&n.pubkey, n.kind, &n.content, &n.tags))
            .filter(|n| !mutes.hides(&n.pubkey, &n.content))
            .count() as u32
    }

    /// Subscribe a feed on the relays (live) and fetch its recent history.
    pub fn open_feed(&self, name: String) {
        if let Some(mut f) = self.feed_filter(&name) {
            f["limit"] = 200.into();
            // deletions (NIP-09) by the same people, so deleted notes disappear
            let mut d = f.clone();
            d["kinds"] = serde_json::json!([5]);
            d.as_object_mut().map(|o| o.remove("#p"));
            let mut filters = vec![self.with_since(f)];
            if d.get("authors").is_some() || name == "global" {
                filters.push(self.with_since(d));
            }
            self.pool.subscribe(&format!("feed-{name}"), &filters);
        }
    }

    pub fn close_feed(&self, name: String) {
        self.pool.unsubscribe(&format!("feed-{name}"));
    }

    /// Ask relays for feed rows older than `before`. Returns false when there are none.
    pub fn load_older_feed(self: Arc<Self>, name: String, before: u64) -> bool {
        let key = format!("f:{name}");
        if let Some(None) = self.history_cursor.lock().unwrap().get(&key) {
            if self.store.feed(&self.feed_filter(&name).unwrap_or_default(), 1, Some(before)).map(|v| v.is_empty()).unwrap_or(true) {
                return false;
            }
        }
        if !self.loading.lock().unwrap().insert(key.clone()) {
            return true;
        }
        let me = self.clone();
        self.rt.spawn(async move {
            if let Some(mut f) = me.feed_filter(&name) {
                f["until"] = before.into();
                f["limit"] = 200.into();
                let (n, oldest) = me.pool.query(&[f.to_string()], Duration::from_secs(10)).await;
                me.history_cursor.lock().unwrap().insert(key.clone(), if n > 1 { oldest } else { None });
            }
            me.loading.lock().unwrap().remove(&key);
            me.fetch_missing_meta();
        });
        true
    }

    /// Post a kind 1 note (timeline composer). Cluster tag when the cluster is on.
    pub fn post_note(&self, content: String, reply_to: Option<String>) -> Result<Vec<String>, NosnyaError> {
        let keys = self.keys.lock().unwrap().clone().ok_or_else(|| NosnyaError::Msg("no key".into()))?;
        let mut tags = vec![];
        if let Some(r) = reply_to.as_deref() {
            // NIP-10: root marker (the thread root, or the parent itself), reply marker,
            // and p tags for the parent author and everyone it mentioned
            let parent = self.store.feed(&serde_json::json!({"ids": [r]}), 1, None).ok().and_then(|v| v.into_iter().next());
            let root = parent.as_ref().and_then(|n| thread_root(&n.tags));
            match root {
                Some(root) if root != r => {
                    tags.push(Tag::parse(["e", root.as_str(), "", "root"])?);
                    tags.push(Tag::parse(["e", r, "", "reply"])?);
                }
                _ => tags.push(Tag::parse(["e", r, "", "root"])?),
            }
            if let Some(n) = parent {
                let mut ps = vec![n.pubkey.clone()];
                for t in n.tags.iter().filter(|t| t.first().map(String::as_str) == Some("p")) {
                    if let Some(p) = t.get(1).filter(|p| p.len() == 64 && !ps.contains(p)) {
                        ps.push(p.clone());
                    }
                }
                let me = self.my_pubkey();
                for p in ps.into_iter().filter(|p| Some(p) != me.as_ref()) {
                    tags.push(Tag::parse(["p", p.as_str()])?);
                }
            }
        }
        tags.extend(self.quote_tags(&content));
        tags.extend(mention_tags(&content, &tags));
        tags.extend(self.custom_emoji_tags(&content));
        tags.extend(self.imeta_tags(&content));
        let ev = self.finish(EventBuilder::new(Kind::TextNote, content), tags, &keys)?;
        Ok(ev)
    }

    // ---- Yo (nostr-yo convention) ----

    /// Send a Yo to `pubkey`: a kind 7 `:yo:` reaction to their newest kind 0
    /// with a verified signature (fetched first if we do not have it).
    pub fn send_yo(&self, pubkey: String) -> Result<Vec<String>, NosnyaError> {
        let signer = self.keys.lock().unwrap().clone().ok_or_else(|| NosnyaError::Msg("鍵を設定してください".into()))?;
        let to = PublicKey::parse(pubkey.trim()).map_err(|_| NosnyaError::Msg("相手の公開鍵が正しくありません".into()))?.to_hex();
        if Some(&to) == self.my_pubkey().as_ref() {
            return Err(NosnyaError::Msg("自分には Yo できません".into()));
        }
        let f = serde_json::json!({"kinds": [0], "authors": [to]});
        let mut prof = self.store.feed(&f, 1, None).ok().and_then(|v| v.into_iter().last());
        if prof.is_none() {
            let pool = self.pool.clone();
            let ff = f.to_string();
            self.rt.block_on(async move { pool.query(&[ff], Duration::from_secs(6)).await });
            std::thread::sleep(Duration::from_millis(300));
            prof = self.store.feed(&f, 1, None).ok().and_then(|v| v.into_iter().last());
        }
        let prof = prof.ok_or_else(|| NosnyaError::Msg("相手のプロフィール（kind 0）が見つからないため送れません".into()))?;
        let hint = self.pool.urls().into_iter().next().unwrap_or_default();
        let tags: Vec<Tag> = crate::yo::build_tags(&prof.id, &to, &hint)
            .iter()
            .filter_map(|t| Tag::parse(t.iter().map(String::as_str)).ok())
            .collect();
        // a Yo is a fixed-format event: no cluster / client tags
        self.finish_plain(EventBuilder::new(Kind::Reaction, crate::yo::YO_CONTENT), tags, &signer)
    }

    /// Yo received (incoming=true) or sent, newest first.
    pub fn yos(&self, incoming: bool, limit: u32) -> Vec<YoRow> {
        let Some(me) = self.my_pubkey() else { return vec![] };
        let f = if incoming {
            serde_json::json!({"kinds": [7], "#p": [me], "#k": ["0"]})
        } else {
            serde_json::json!({"kinds": [7], "authors": [me], "#k": ["0"]})
        };
        let now = Timestamp::now().as_secs();
        let mut rows: Vec<YoRow> = self
            .store
            .feed(&f, 500, None)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|n| {
                let y = crate::yo::parse_shape(7, &n.content, n.created_at, &n.pubkey, &n.tags, now, true)?;
                let other = if incoming {
                    if y.recipient != me { return None; }
                    y.author.clone()
                } else {
                    if y.author != me { return None; }
                    y.recipient.clone()
                };
                Some(YoRow { id: n.id, pubkey: other.clone(), name: self.name_of(&other), picture: self.picture_of(&other), created_at: n.created_at })
            })
            .collect();
        rows.sort_by_key(|x| std::cmp::Reverse(x.created_at));
        rows.truncate(limit as usize);
        self.fetch_profiles(rows.iter().map(|r| r.pubkey.as_str()));
        rows
    }

    /// Ask relays for our Yo history (received and sent).
    pub fn open_yos(&self) {
        let Some(me) = self.my_pubkey() else { return };
        self.pool.subscribe(
            "yo",
            &[
                serde_json::json!({"kinds": [7], "#p": [me], "#k": ["0"], "limit": 100}).to_string(),
                serde_json::json!({"kinds": [7], "authors": [me], "#k": ["0"], "limit": 100}).to_string(),
            ],
        );
    }

    /// One note for the single-note screen (from nostrdb, else fetched; observer fires).
    pub fn note(&self, id: String) -> Option<FeedRow> {
        self.quoted_note(id, vec![])
    }

    /// Relays this event was received from (and, for our own, the relays that accepted it).
    pub fn seen_on(&self, id: String) -> Vec<String> {
        let mut v = self.store.seen_on(&id);
        for u in self.pool.accepted_by(&id) {
            if !v.contains(&u) {
                v.push(u);
            }
        }
        v
    }

    /// The person an event is addressed to: its single `p` tag (reactions, Yo).
    pub fn event_recipient(&self, id: String) -> Option<String> {
        let n = self.store.feed(&serde_json::json!({"ids": [id]}), 1, None).ok()?.into_iter().next()?;
        let ps: Vec<&Vec<String>> = n.tags.iter().filter(|t| t.first().map(String::as_str) == Some("p")).collect();
        if ps.len() == 1 { ps[0].get(1).cloned().filter(|p| p.len() == 64) } else { None }
    }

    pub fn can_broadcast(&self, id: String) -> bool {
        self.store.forwardable_post(&id).is_some()
    }

    /// Number of open sockets queued, not relay acknowledgements. No signer needed.
    pub fn broadcast_post(&self, id: String) -> Result<u32, NosnyaError> {
        let unavailable = || NosnyaError::Msg("この投稿はブロードキャストできません".into());
        let author = self.store.forwardable_post(&id).ok_or_else(unavailable)?;
        if self.is_deleted(&id, &author) {
            return Err(unavailable());
        }
        let raw = self.store.event_json(&id).ok_or_else(unavailable)?;
        let event = Event::from_json(&raw).map_err(|_| unavailable())?;
        event.verify().map_err(|_| unavailable())?;
        Ok(self.pool.forward_connected(&raw))
    }

    /// The event as JSON, pretty-printed (for "JSON を表示"). None until it is stored.
    pub fn event_json(&self, id: String) -> Option<String> {
        let raw = self.store.event_json(&id)?;
        let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
        // canonical field order, like most tools show it
        let order = ["id", "pubkey", "created_at", "kind", "tags", "content", "sig"];
        let mut out = String::from("{\n");
        let obj = v.as_object()?;
        let keys: Vec<&str> = order.iter().copied().filter(|k| obj.contains_key(*k)).chain(obj.keys().map(String::as_str).filter(|k| !order.contains(k))).collect();
        for (i, k) in keys.iter().enumerate() {
            let val = &obj[*k];
            let body = if *k == "tags" {
                let tags = val.as_array().cloned().unwrap_or_default();
                if tags.is_empty() {
                    "[]".to_string()
                } else {
                    let rows: Vec<String> = tags.iter().map(|t| format!("    {}", serde_json::to_string(t).unwrap_or_default())).collect();
                    format!("[\n{}\n  ]", rows.join(",\n"))
                }
            } else {
                serde_json::to_string(val).unwrap_or_default()
            };
            out.push_str(&format!("  \"{k}\": {body}{}\n", if i + 1 < keys.len() { "," } else { "" }));
        }
        out.push('}');
        Some(out)
    }

    /// Notes that reply to `id` (kind 1 with an `e` tag to it), oldest first.
    pub fn replies(&self, id: String, limit: u32) -> Vec<FeedRow> {
        let rows = self.store.feed(&serde_json::json!({"kinds": [1], "#e": [id]}), limit, None).unwrap_or_default();
        // direct replies only: the reply marker (or, for root-only tags, the root) is `id`
        let rows: Vec<_> = rows.into_iter().filter(|n| parent_of(&n.tags).as_deref() == Some(id.as_str())).collect();
        let mut out = self.feed_rows(rows);
        // the post screen always shows reactions on replies (whatever the timeline setting)
        let mut by = self.reaction_counts(&out.iter().map(|r| r.id.clone()).collect::<Vec<_>>());
        for r in &mut out {
            r.reactions = by.remove(&r.id).unwrap_or_default();
        }
        out
    }

    // ---- zaps (NIP-57) / wallet connect (NIP-47) ----

    /// Whether `pubkey` can receive zaps (has lud16 / lud06 in kind 0).
    pub fn zap_address(&self, pubkey: String) -> Option<String> {
        let pk = PublicKey::parse(&pubkey).map(|p| p.to_hex()).unwrap_or(pubkey);
        let m = self.my_kind0(&pk);
        ["lud16", "lud06"].iter().find_map(|k| m.get(*k).and_then(|v| v.as_str()).map(str::trim).filter(|v| !v.is_empty()).map(str::to_string))
    }

    /// Ask the recipient's LNURL server for a zap invoice (bolt11). Signs the
    /// kind 9734 zap request with our key (a remote signer is waited for).
    /// `event_id`: the note being zapped (None = zap the profile).
    pub fn zap_invoice(&self, pubkey: String, event_id: Option<String>, sats: u64, comment: String) -> Result<String, NosnyaError> {
        let signer = self.keys.lock().unwrap().clone().ok_or_else(|| NosnyaError::Msg("鍵を設定してください".into()))?;
        if matches!(signer, Signer::ReadOnly(_)) {
            return Err(NosnyaError::Msg("閲覧専用のため Zap できません".into()));
        }
        let pk = PublicKey::parse(&pubkey).map(|p| p.to_hex()).map_err(|e| NosnyaError::Msg(e.to_string()))?;
        let lud = self.zap_address(pk.clone()).ok_or_else(|| NosnyaError::Msg("この人はライトニングアドレスを設定していません".into()))?;
        let ep = crate::zap::pay_endpoint(&lud).map_err(NosnyaError::Msg)?;
        let msat = sats.saturating_mul(1000);
        if !ep.allows_nostr || ep.nostr_pubkey.is_none() {
            // not a zap endpoint: a plain LNURL payment (no receipt on Nostr)
            return crate::zap::fetch_invoice(&ep, msat, None, &comment).map_err(NosnyaError::Msg);
        }
        let mut relays = self.pool.urls();
        relays.truncate(6);
        let b = crate::zap::zap_request(&pk, event_id.as_deref(), msat, &comment, &relays, &ep.lnurl).map_err(NosnyaError::Msg)?;
        let ev = match &signer {
            Signer::Local(keys) => b.finalize(keys)?,
            Signer::Remote(r) => {
                let unsigned = b.finalize_unsigned(r.user_pubkey());
                let r = r.clone();
                self.rt.block_on(async move { r.sign(unsigned).await }).map_err(NosnyaError::Msg)?
            }
            Signer::ReadOnly(_) => unreachable!(),
        };
        let inv = crate::zap::fetch_invoice(&ep, msat, Some(&ev.as_json()), &comment).map_err(NosnyaError::Msg)?;
        if let Some(a) = crate::zap::bolt11_msat(&inv) {
            if a != msat {
                return Err(NosnyaError::Msg("請求書の金額が違います。支払いを止めました".into()));
            }
        }
        // watch for the receipt (kind 9735) on our relays
        if let Some(id) = &event_id {
            self.pool.request_once("zaprcpt", &[serde_json::json!({"kinds": [9735], "#e": [id], "since": Timestamp::now().as_secs().saturating_sub(60)}).to_string()]);
        }
        Ok(inv)
    }

    /// Pay a bolt11 invoice with Nostr Wallet Connect. `nwc_uri` comes from the
    /// device keychain on each call; the core never keeps it. Returns the preimage.
    pub fn nwc_pay(&self, nwc_uri: String, invoice: String) -> Result<String, NosnyaError> {
        let uri = crate::zap::parse_nwc(&nwc_uri).map_err(NosnyaError::Msg)?;
        self.rt.block_on(async move { crate::zap::nwc_pay(&uri, &invoice).await }).map_err(NosnyaError::Msg)
    }

    /// Check an NWC connection; returns the balance in sats.
    pub fn nwc_balance(&self, nwc_uri: String) -> Result<u64, NosnyaError> {
        let uri = crate::zap::parse_nwc(&nwc_uri).map_err(NosnyaError::Msg)?;
        self.rt.block_on(async move { crate::zap::nwc_balance(&uri).await }).map(|m| m / 1000).map_err(NosnyaError::Msg)
    }

    /// Zaps on a note: (count, total sats, did I zap). From kind 9735 receipts
    /// (amount from the bolt11 in the receipt, sender from its zap request).
    pub fn note_zaps(&self, id: String) -> ZapTotal {
        let me = self.my_pubkey();
        let rows = self.store.feed(&serde_json::json!({"kinds": [9735], "#e": [id]}), 2000, None).unwrap_or_default();
        let mut t = ZapTotal { count: 0, sats: 0, mine: false };
        let mut seen = std::collections::HashSet::new();
        for n in rows {
            let Some(b11) = n.tags.iter().find(|t| t.first().map(String::as_str) == Some("bolt11")).and_then(|t| t.get(1)) else { continue };
            if !seen.insert(b11.clone()) {
                continue;
            }
            t.count += 1;
            t.sats += crate::zap::bolt11_msat(b11).unwrap_or(0) / 1000;
            let sender = n
                .tags
                .iter()
                .find(|t| t.first().map(String::as_str) == Some("description"))
                .and_then(|t| t.get(1))
                .and_then(|d| serde_json::from_str::<serde_json::Value>(d).ok())
                .and_then(|v| v.get("pubkey")?.as_str().map(str::to_string));
            if sender.is_some() && sender == me {
                t.mine = true;
            }
        }
        t
    }

    /// Reaction counts for one note.
    pub fn note_reactions(&self, id: String) -> Vec<ReactionCount> {
        self.reaction_counts(std::slice::from_ref(&id)).remove(&id).unwrap_or_default()
    }

    // ---- search (NIP-50) ----

    /// Start a search on the search relays. `kind`: "notes" (kind 1) or
    /// "people" (kind 0). `author`: limit notes to one pubkey (profile search).
    /// Returns a token; poll `search_results(token)` (observer fires as results arrive).
    pub fn search(&self, query: String, kind: String, author: Option<String>) -> u64 {
        let token = self.search_seq.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
        let q = query.trim().to_string();
        self.searches.lock().unwrap().insert(
            token,
            SearchState { ids: vec![], done: false, kind, query: q, author, exhausted: false, pages: 0 },
        );
        self.run_search_page(token, None);
        token
    }

    /// Infinite scroll: ask the search relays for results older than the oldest
    /// one we have. Returns false when there are no more.
    pub fn search_more(&self, token: u64) -> bool {
        let until = {
            let mut m = self.searches.lock().unwrap();
            let Some(s) = m.get_mut(&token) else { return false };
            if s.exhausted {
                return false;
            }
            if !s.done {
                return true; // a page is still loading
            }
            let oldest = if s.ids.is_empty() {
                None
            } else {
                self.store.feed(&serde_json::json!({"ids": s.ids}), s.ids.len() as u32, None).ok().and_then(|v| v.iter().map(|n| n.created_at).min())
            };
            let Some(o) = oldest else {
                s.exhausted = true;
                return false;
            };
            s.done = false;
            o
        };
        self.run_search_page(token, Some(until));
        true
    }

    /// Results so far: notes newest first. Includes matches from the local cache.
    pub fn search_notes(&self, token: u64) -> NoteSearch {
        let Some(s) = self.searches.lock().unwrap().get(&token).cloned() else { return NoteSearch { items: vec![], done: true, exhausted: true } };
        let mut ids = s.ids.clone();
        // local cache: nostrdb full-text search over what we already have
        let mut local = serde_json::json!({"kinds": [1], "search": s.query});
        if let Some(a) = s.author.as_ref().and_then(|a| PublicKey::parse(a).ok()) {
            local["authors"] = serde_json::json!([a.to_hex()]);
        }
        for n in self.store.feed(&local, 100, None).unwrap_or_default() {
            if !ids.contains(&n.id) {
                ids.push(n.id);
            }
        }
        let mut rows = if ids.is_empty() { vec![] } else { self.store.feed(&serde_json::json!({"ids": ids}), ids.len() as u32, None).unwrap_or_default() };
        rows.sort_by_key(|x| std::cmp::Reverse(x.created_at));
        NoteSearch { items: self.feed_rows(rows), done: s.done, exhausted: s.exhausted }
    }

    /// People matching the query: relay results plus nostrdb's profile index.
    pub fn search_people(&self, token: u64) -> PeopleSearch {
        let Some(s) = self.searches.lock().unwrap().get(&token).cloned() else { return PeopleSearch { items: vec![], done: true, exhausted: true } };
        let mut pks: Vec<String> = vec![];
        // an npub / hex typed directly
        if let Ok(p) = PublicKey::parse(s.query.trim()) {
            pks.push(p.to_hex());
        }
        for id in &s.ids {
            if let Some(n) = self.store.feed(&serde_json::json!({"ids": [id]}), 1, None).ok().and_then(|v| v.into_iter().next()) {
                if !pks.contains(&n.pubkey) {
                    pks.push(n.pubkey);
                }
            }
        }
        for p in self.store.search_profiles(&s.query, 30) {
            if !pks.contains(&p) {
                pks.push(p);
            }
        }
        self.fetch_profiles(pks.iter().map(String::as_str));
        let n = (s.pages.max(1) * 100) as usize;
        PeopleSearch { items: pks.into_iter().take(n).map(|p| self.profile(p)).collect(), done: s.done, exhausted: s.exhausted }
    }

    /// For a kind 42: the channel it belongs to.
    pub fn channel_of(&self, id: String) -> Option<String> {
        let n = self.store.feed(&serde_json::json!({"ids": [id]}), 1, None).ok()?.into_iter().next()?;
        if n.kind != 42 {
            return None;
        }
        thread_root(&n.tags)
    }

    /// The note this one replies to, if any.
    pub fn parent_id(&self, id: String) -> Option<String> {
        let n = self.store.feed(&serde_json::json!({"ids": [id]}), 1, None).ok()?.into_iter().next()?;
        parent_of(&n.tags)
    }

    /// Subscribe to replies and reactions of a note (and fetch it / its parent).
    pub fn open_thread(&self, id: String) {
        let key = format!("th-{}", &id[..12.min(id.len())]);
        let mut fs = vec![
            serde_json::json!({"ids": [id]}).to_string(),
            serde_json::json!({"kinds": [1, 7], "#e": [id], "limit": 300}).to_string(),
        ];
        if let Some(p) = self.parent_id(id.clone()) {
            fs.push(serde_json::json!({"ids": [p]}).to_string());
        }
        self.pool.subscribe(&key, &fs);
    }

    pub fn close_thread(&self, id: String) {
        self.pool.unsubscribe(&format!("th-{}", &id[..12.min(id.len())]));
    }

    /// React to a note (kind 7). `content` is "+" or an emoji.
    pub fn react(&self, note_id: String, author: String, content: String) -> Result<Vec<String>, NosnyaError> {
        self.react_with(note_id, author, content, None)
    }

    // ---- mute (NIP-51 kind 10000) and report (NIP-56) ----

    pub fn mute_session(&self) -> u64 {
        self.private_mutes.session.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn public_mute_revision(&self) -> Option<String> { self.public_revision() }

    pub fn private_mutes_readable(&self) -> bool {
        self.my_pubkey().is_some_and(|me| self.current_mute_list(&me).1)
    }

    pub fn migrate_mutes(&self, session: u64, revision: String) -> Result<Vec<String>, NosnyaError> {
        self.edit_mute_list(session, Some(revision), |_| {})
    }

    pub fn set_muted(&self, session: u64, pubkey: String, mute: bool) -> Result<Vec<String>, NosnyaError> {
        let pk = PublicKey::parse(&pubkey).map(|p| p.to_hex()).map_err(|e| NosnyaError::Msg(e.to_string()))?;
        self.edit_mute_list(session, None, |tags| {
            tags.retain(|t| !(t.first().map(String::as_str) == Some("p") && t.get(1) == Some(&pk)));
            if mute {
                tags.push(vec!["p".into(), pk.clone()]);
            }
        })
    }

    /// Mute or unmute a word (case-insensitive substring of the text).
    pub fn set_muted_word(&self, session: u64, word: String, mute: bool) -> Result<Vec<String>, NosnyaError> {
        let w = word.trim().to_lowercase();
        if w.is_empty() {
            return Err(NosnyaError::Msg("言葉を入れてください".into()));
        }
        self.edit_mute_list(session, None, |tags| {
            tags.retain(|t| !(t.first().map(String::as_str) == Some("word") && t.get(1).map(|x| x.to_lowercase()) == Some(w.clone())));
            if mute {
                tags.push(vec!["word".into(), w.clone()]);
            }
        })
    }

    /// Mute / unmute a person on this device only (nothing is sent to relays).
    /// Works without a key (read-only and logged-out too).
    pub fn set_muted_local(&self, pubkey: String, mute: bool) -> Result<(), NosnyaError> {
        let pk = PublicKey::parse(&pubkey).map(|p| p.to_hex()).map_err(|e| NosnyaError::Msg(e.to_string()))?;
        let mut l = self.local_mutes.lock().unwrap();
        l.pubkeys.retain(|p| p != &pk);
        if mute {
            l.pubkeys.push(pk);
        }
        l.save(&self.local_mutes_path);
        drop(l);
        self.mutes_changed();
        Ok(())
    }

    /// Mute / unmute a word on this device only.
    pub fn set_muted_word_local(&self, word: String, mute: bool) -> Result<(), NosnyaError> {
        let w = word.trim().to_lowercase();
        if w.is_empty() {
            return Err(NosnyaError::Msg("言葉を入れてください".into()));
        }
        let mut l = self.local_mutes.lock().unwrap();
        l.words.retain(|x| x != &w);
        if mute {
            l.words.push(w);
        }
        l.save(&self.local_mutes_path);
        drop(l);
        self.mutes_changed();
        Ok(())
    }

    /// Device-only mutes, for the settings screen.
    pub fn local_mute_list(&self) -> MuteList {
        let l = self.local_mutes.lock().unwrap().clone();
        let mut people: Vec<MutedPerson> = l.pubkeys.iter().map(|p| MutedPerson { pubkey: p.clone(), name: self.name_of(p), picture: self.picture_of(p) }).collect();
        people.sort_by(|a, b| a.name.cmp(&b.name));
        MuteList { people, words: l.words }
    }

    /// Where a person is muted: "" (not), "synced" (NIP-51 list), "local" (this device), "both".
    pub fn mute_state(&self, pubkey: String) -> String {
        let pk = PublicKey::parse(&pubkey).map(|p| p.to_hex()).unwrap_or(pubkey);
        let local = self.local_mutes.lock().unwrap().pubkeys.contains(&pk);
        let synced = self.my_pubkey().is_some_and(|me| self.current_mute_list(&me).0.iter().any(|t| t.first().map(String::as_str) == Some("p") && t.get(1) == Some(&pk)));
        match (synced, local) {
            (true, true) => "both",
            (true, false) => "synced",
            (false, true) => "local",
            _ => "",
        }
        .into()
    }

    pub fn is_muted(&self, pubkey: String) -> bool {
        let pk = PublicKey::parse(&pubkey).map(|p| p.to_hex()).unwrap_or(pubkey);
        self.mutes().pubkeys.contains(&pk)
    }

    /// Muted people (pubkey, name) and words, for the settings screen.
    pub fn mute_list(&self) -> MuteList {
        let tags = self.my_pubkey().map(|me| self.current_mute_list(&me).0).unwrap_or_default();
        let mut people: Vec<MutedPerson> = tags
            .iter()
            .filter(|t| t.first().map(String::as_str) == Some("p"))
            .filter_map(|t| t.get(1).filter(|p| p.len() == 64).cloned())
            .map(|p| MutedPerson { name: self.name_of(&p), picture: self.picture_of(&p), pubkey: p })
            .collect();
        people.sort_by(|a, b| a.name.cmp(&b.name));
        let words = tags.iter().filter(|t| t.first().map(String::as_str) == Some("word")).filter_map(|t| t.get(1).map(|w| w.trim().to_lowercase())).collect();
        MuteList { people, words }
    }

    /// NIP-56 report of a note / channel message (kind 1984 with e + p tags).
    /// `report_type`: nudity, malware, profanity, illegal, spam, impersonation, other.
    pub fn report_note(&self, note_id: String, author: String, report_type: String, comment: String) -> Result<Vec<String>, NosnyaError> {
        let t = check_report_type(&report_type)?;
        let signer = self.keys.lock().unwrap().clone().ok_or_else(|| NosnyaError::Msg("鍵を設定してください".into()))?;
        let pk = PublicKey::parse(&author).map(|p| p.to_hex()).map_err(|e| NosnyaError::Msg(e.to_string()))?;
        let tags = vec![Tag::parse(["e", note_id.as_str(), t])?, Tag::parse(["p", pk.as_str(), t])?];
        self.finish_plain(EventBuilder::new(Kind::Reporting, comment.trim()), tags, &signer)
    }

    /// NIP-56 report of a person (kind 1984 with a p tag).
    pub fn report_user(&self, pubkey: String, report_type: String, comment: String) -> Result<Vec<String>, NosnyaError> {
        let t = check_report_type(&report_type)?;
        let signer = self.keys.lock().unwrap().clone().ok_or_else(|| NosnyaError::Msg("鍵を設定してください".into()))?;
        let pk = PublicKey::parse(&pubkey).map(|p| p.to_hex()).map_err(|e| NosnyaError::Msg(e.to_string()))?;
        let tags = vec![Tag::parse(["p", pk.as_str(), t])?];
        self.finish_plain(EventBuilder::new(Kind::Reporting, comment.trim()), tags, &signer)
    }

    /// Candidates for `@name` completion: local profiles whose name / display
    /// name starts with (or contains) `query`. People we follow and `context`
    /// pubkeys (the conversation) come first. Instant: local data only.
    pub fn mention_candidates(&self, query: String, context: Vec<String>, limit: u32) -> Vec<MentionCandidate> {
        let q = query.trim().trim_start_matches('@').to_lowercase();
        let me = self.my_pubkey();
        let follows: std::collections::HashSet<String> = me.as_ref().map(|m| self.store.follows(m).into_iter().collect()).unwrap_or_default();
        let mut pool: Vec<String> = context.clone();
        pool.extend(follows.iter().cloned());
        if !q.is_empty() {
            pool.extend(self.store.search_profiles(&q, 40));
        }
        let mut seen = std::collections::HashSet::new();
        let mut out: Vec<(u32, MentionCandidate)> = vec![];
        for pk in pool {
            if pk.len() != 64 || Some(&pk) == me.as_ref() || !seen.insert(pk.clone()) {
                continue;
            }
            let Some(info) = self.store.profile(&pk) else { continue };
            if info.display_name.trim().is_empty() && info.name.trim().is_empty() {
                continue;
            }
            let names = [info.display_name.to_lowercase(), info.name.to_lowercase()];
            let hit = q.is_empty() || names.iter().any(|n| n.starts_with(&q)) || names.iter().any(|n| n.contains(&q));
            if !hit {
                continue;
            }
            let prefix = names.iter().any(|n| n.starts_with(&q));
            let rank = if context.contains(&pk) { 0 } else if follows.contains(&pk) { 1 } else { 2 } * 2 + if prefix { 0 } else { 1 };
            let display = if info.display_name.trim().is_empty() { info.name.clone() } else { info.display_name.clone() };
            out.push((
                rank,
                MentionCandidate {
                    npub: PublicKey::from_hex(&pk).ok().and_then(|p| p.to_bech32().ok()).unwrap_or_default(),
                    pubkey: pk,
                    name: display,
                    username: info.name,
                    picture: if info.picture.is_empty() { None } else { Some(info.picture) },
                },
            ));
            if out.len() > 200 {
                break;
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.name.len().cmp(&b.1.name.len())));
        out.into_iter().take(limit as usize).map(|(_, c)| c).collect()
    }

    /// Reply to any event from a notification: a channel message (kind 42) is
    /// answered in its channel (kind 42 reply), everything else with a kind 1 reply.
    pub fn reply_to_event(&self, event_id: String, content: String) -> Result<Vec<String>, NosnyaError> {
        if let Some(channel) = self.channel_of(event_id.clone()) {
            return self.post_message(channel, content, Some(event_id));
        }
        self.post_note(content, Some(event_id))
    }

    /// Repost (kind 6 / 16): content is always empty. The original note is
    /// referred to only by its `e` tag (with a relay hint) and `p` tag.
    ///
    /// NEVER copy the original event (JSON or text) into content, even though
    /// NIP-18 suggests it: a copy inside someone else's event cannot be removed
    /// by the author, so they could no longer delete their own note.
    pub fn repost(&self, note_id: String) -> Result<Vec<String>, NosnyaError> {
        let keys = self.keys.lock().unwrap().clone().ok_or_else(|| NosnyaError::Msg("鍵を設定してください".into()))?;
        let orig = self.store.feed(&serde_json::json!({"ids": [note_id]}), 1, None).ok().and_then(|v| v.into_iter().next()).ok_or_else(|| NosnyaError::Msg("元の投稿が見つかりません".into()))?;
        // NIP-18: the e tag MUST carry a relay where the note can be fetched
        let relay = self.hint_relay(&note_id);
        let mut tags = vec![Tag::parse(["e", note_id.as_str(), relay.as_str()])?, Tag::parse(["p", orig.pubkey.as_str()])?];
        // NIP-18: other kinds are a generic repost (kind 16) with a k tag
        let kind = if orig.kind == 1 {
            Kind::Repost
        } else {
            tags.push(Tag::parse(["k", orig.kind.to_string().as_str()])?);
            // replaceable / addressable: name the coordinate (a tag) so content can stay empty
            let k = orig.kind;
            let d = orig.tags.iter().find(|t| t.first().map(String::as_str) == Some("d")).and_then(|t| t.get(1)).cloned().unwrap_or_default();
            if (10000..20000).contains(&k) || k == 0 || k == 3 {
                tags.push(Tag::parse(["a", format!("{k}:{}:", orig.pubkey).as_str(), relay.as_str()])?);
            } else if (30000..40000).contains(&k) {
                tags.push(Tag::parse(["a", format!("{k}:{}:{d}", orig.pubkey).as_str(), relay.as_str()])?);
            }
            Kind::GenericRepost
        };
        self.finish(EventBuilder::new(kind, ""), tags, &keys)
    }

    /// Quote a note (NIP-18): kind 1 with `nostr:nevent…` at the end and a `q` tag.
    /// `notify`: also tag the original author (p), so it reaches their notifications.
    pub fn quote_note(&self, note_id: String, content: String, notify: bool) -> Result<Vec<String>, NosnyaError> {
        self.publish_quote(None, note_id, content, notify)
    }

    /// Destination is the open channel, never inferred from the quoted event.
    pub fn quote_message(&self, channel_id: String, note_id: String, content: String, notify: bool) -> Result<Vec<String>, NosnyaError> {
        let channel = EventId::from_hex(&channel_id).map_err(|e| NosnyaError::Msg(e.to_string()))?;
        self.publish_quote(Some(channel), note_id, content, notify)
    }

    pub fn react_with(&self, note_id: String, author: String, content: String, emoji_url: Option<String>) -> Result<Vec<String>, NosnyaError> {
        let keys = self.keys.lock().unwrap().clone().ok_or_else(|| NosnyaError::Msg("no key".into()))?;
        let kind = self.store.feed(&serde_json::json!({"ids": [note_id]}), 1, None).ok().and_then(|v| v.into_iter().next()).map(|n| n.kind).unwrap_or(1);
        let mut tags = vec![Tag::parse(["e", note_id.as_str()])?, Tag::parse(["p", author.as_str()])?, Tag::parse(["k", kind.to_string().as_str()])?];
        if let Some(url) = emoji_url.filter(|u| u.starts_with("http")) {
            let code = content.trim_matches(':');
            tags.push(Tag::parse(["emoji", code, url.as_str()])?);
        }
        self.finish(EventBuilder::new(Kind::Reaction, content), tags, &keys)
    }

    /// Take back my reaction `content` (with `emoji_url` for a custom emoji) on a
    /// note: deletes (NIP-09) every reaction of mine that matches. Returns how many.
    pub fn unreact(&self, note_id: String, content: String, emoji_url: Option<String>) -> Result<u32, NosnyaError> {
        let signer = self.keys.lock().unwrap().clone().ok_or_else(|| NosnyaError::Msg("鍵を設定してください".into()))?;
        let me = self.my_pubkey().ok_or_else(|| NosnyaError::Msg("鍵を設定してください".into()))?;
        let mine = self.store.feed(&serde_json::json!({"kinds": [7], "authors": [me], "#e": [note_id]}), 500, None).unwrap_or_default();
        let ids: Vec<String> = mine
            .into_iter()
            .filter(|n| n.tags.iter().rev().find(|t| t.first().map(String::as_str) == Some("e")).and_then(|t| t.get(1)) == Some(&note_id))
            .filter(|n| {
                let key = if n.content.is_empty() { "+" } else { n.content.as_str() };
                let url = crate::content::emoji_map(&n.tags).get(key.trim_matches(':')).cloned();
                key == content && url == emoji_url
            })
            .filter(|n| !self.is_deleted(&n.id, &n.pubkey))
            .map(|n| n.id)
            .collect();
        if ids.is_empty() {
            return Ok(0);
        }
        let mut tags: Vec<Tag> = ids.iter().filter_map(|i| Tag::parse(["e", i.as_str()]).ok()).collect();
        tags.push(Tag::parse(["k", "7"])?);
        self.finish_plain(EventBuilder::new(Kind::EventDeletion, ""), tags, &signer)?;
        // the deletion is stored a moment later: lists redraw then too
        self.del_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.dirty.store(true, std::sync::atomic::Ordering::Release);
        Ok(ids.len() as u32)
    }

    /// The user's custom emoji (NIP-51 kind 10030: inline `emoji` tags plus the
    /// kind 30030 sets it references). Fetches missing sets; observer fires.
    pub fn my_emojis(&self) -> Vec<CustomEmoji> {
        let Some(me) = self.my_pubkey() else { return vec![] };
        let Some(list) = self.store.feed(&serde_json::json!({"kinds": [10030], "authors": [me]}), 1, None).ok().and_then(|v| v.into_iter().last()) else {
            return vec![];
        };
        let mut out: Vec<CustomEmoji> = vec![];
        let push = |code: &str, url: &str, set: &str, out: &mut Vec<CustomEmoji>| {
            if !code.is_empty() && url.starts_with("http") && !out.iter().any(|e| e.shortcode == code && e.url == url) {
                out.push(CustomEmoji { shortcode: code.into(), url: url.into(), set: set.into() });
            }
        };
        for t in list.tags.iter().filter(|t| t.first().map(String::as_str) == Some("emoji")) {
            push(t.get(1).map(String::as_str).unwrap_or(""), t.get(2).map(String::as_str).unwrap_or(""), "", &mut out);
        }
        let mut missing = vec![];
        for a in list.tags.iter().filter(|t| t.first().map(String::as_str) == Some("a")).filter_map(|t| t.get(1)) {
            // "30030:<pubkey>:<d>"
            let parts: Vec<&str> = a.splitn(3, ':').collect();
            if parts.len() != 3 || parts[0] != "30030" {
                continue;
            }
            let set = self.store.feed(&serde_json::json!({"kinds": [30030], "authors": [parts[1]], "#d": [parts[2]]}), 1, None).ok().and_then(|v| v.into_iter().last());
            match set {
                Some(set) => {
                    let title = set.tags.iter().find(|t| t.first().map(String::as_str) == Some("title")).and_then(|t| t.get(1).cloned()).unwrap_or_else(|| parts[2].to_string());
                    for t in set.tags.iter().filter(|t| t.first().map(String::as_str) == Some("emoji")) {
                        push(t.get(1).map(String::as_str).unwrap_or(""), t.get(2).map(String::as_str).unwrap_or(""), &title, &mut out);
                    }
                }
                None => missing.push((parts[1].to_string(), parts[2].to_string())),
            }
        }
        if !missing.is_empty() {
            let mut asked = self.asked_notes.lock().unwrap();
            let fs: Vec<String> = missing
                .iter()
                .filter(|(p, d)| asked.insert(format!("30030:{p}:{d}")))
                .map(|(p, d)| serde_json::json!({"kinds": [30030], "authors": [p], "#d": [d]}).to_string())
                .collect();
            drop(asked);
            for chunk in fs.chunks(20) {
                self.pool.request_once("emoji", chunk);
            }
        }
        out
    }

    /// Wake relays that stopped retrying (app came to the foreground, network back).
    pub fn retry_relays(&self) {
        self.pool.retry_given_up();
    }

    /// Number of relays currently connected.
    pub fn connected_relays(&self) -> u32 {
        self.pool.statuses().iter().filter(|s| s.state == ConnState::Connected).count() as u32
    }

    // ---- profiles ----

    /// Our current kind 0 fields for the edit screen. Asks relays first (up to 4 s)
    /// so we edit the newest version, not a stale cached one.
    pub fn my_profile_fields(&self) -> Result<EditableProfile, NosnyaError> {
        let me = self.my_pubkey().ok_or_else(|| NosnyaError::Msg("鍵を設定してください".into()))?;
        let f = serde_json::json!({"kinds": [0], "authors": [me], "limit": 1}).to_string();
        let pool = self.pool.clone();
        self.rt.block_on(async move { pool.query(&[f], Duration::from_secs(4)).await });
        let m = self.my_kind0(&me);
        let g = |k: &str| m.get(k).and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let birthday = m.get("birthday").cloned().unwrap_or_default();
        let bnum = |k: &str| birthday.get(k).and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        Ok(EditableProfile {
            name: g("name"),
            display_name: { let d = g("display_name"); if d.is_empty() { g("displayName") } else { d } },
            about: g("about"),
            picture: g("picture"),
            banner: g("banner"),
            website: g("website"),
            nip05: g("nip05"),
            lud16: g("lud16"),
            birth_year: bnum("year"),
            birth_month: bnum("month"),
            birth_day: bnum("day"),
        })
    }

    /// Publish kind 0 with these fields. Other fields of the current kind 0 are kept as they are.
    pub fn update_profile(&self, p: EditableProfile) -> Result<Vec<String>, NosnyaError> {
        let signer = self.keys.lock().unwrap().clone().ok_or_else(|| NosnyaError::Msg("鍵を設定してください".into()))?;
        let me = signer.pubkey().to_hex();
        let mut m = self.my_kind0(&me);
        let mut set = |k: &str, v: &str| {
            let v = v.trim();
            if v.is_empty() { m.remove(k); } else { m.insert(k.to_string(), serde_json::Value::String(v.to_string())); }
        };
        set("name", &p.name);
        set("display_name", &p.display_name);
        set("about", &p.about);
        set("picture", &p.picture);
        set("banner", &p.banner);
        set("website", &p.website);
        set("nip05", &p.nip05);
        set("lud16", &p.lud16);
        m.remove("displayName");
        if p.birth_month >= 1 && p.birth_month <= 12 && p.birth_day >= 1 && p.birth_day <= 31 {
            let mut b = serde_json::Map::new();
            if p.birth_year > 0 { b.insert("year".into(), p.birth_year.into()); }
            b.insert("month".into(), p.birth_month.into());
            b.insert("day".into(), p.birth_day.into());
            m.insert("birthday".into(), serde_json::Value::Object(b));
        } else {
            m.remove("birthday");
        }
        let r = self.finish_plain(EventBuilder::new(Kind::Metadata, serde_json::Value::Object(m).to_string()).custom_created_at(self.next_replaceable_at(0)), vec![], &signer);
        self.meta_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        r
    }

    /// Profile screen data. Fetches kind 0 / kind 3 from relays when missing.
    pub fn profile(&self, pubkey: String) -> Profile {
        let pk = match PublicKey::parse(&pubkey) {
            Ok(p) => p.to_hex(),
            Err(_) => pubkey.clone(),
        };
        let info = self.store.profile(&pk).unwrap_or_default();
        let me = self.my_pubkey();
        let contacts = self.store.follows(&pk);
        let has_contacts = self.store.contact_list(&pk).is_some();
        let followed_by_me = me.as_ref().map(|m| self.store.follows(m).contains(&pk)).unwrap_or(false);
        let mut about_segments = crate::content::parse(&info.about, &[]);
        for s in about_segments.iter_mut() {
            if let crate::content::Segment::Mention { pubkey, label } = s {
                *label = self.name_of(pubkey);
            }
        }
        let opt = |s: &str| if s.is_empty() { None } else { Some(s.to_string()) };
        // the whole kind 0 content: nostrdb's profile index keeps only some fields
        let latest = self.store.feed(&serde_json::json!({"kinds": [0], "authors": [pk]}), 1, None).ok().and_then(|v| v.into_iter().last());
        let shown = ["name", "display_name", "displayName", "about", "picture", "banner", "website", "nip05", "lud16", "birthday"];
        let birthday = latest
            .as_ref()
            .and_then(|n| serde_json::from_str::<serde_json::Value>(&n.content).ok())
            .and_then(|v| v.get("birthday").cloned())
            .and_then(|b| format_birthday(&b));
        let extra: Vec<ProfileField> = latest
            .as_ref()
            .and_then(|n| serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&n.content).ok())
            .map(|m| {
                m.into_iter()
                    .filter(|(k, _)| !shown.contains(&k.as_str()))
                    .filter_map(|(k, v)| {
                        let value = match v {
                            serde_json::Value::Null => return None,
                            serde_json::Value::String(s) if s.trim().is_empty() => return None,
                            serde_json::Value::String(s) => s,
                            other => other.to_string(),
                        };
                        Some(ProfileField { key: k, value: value.chars().take(2000).collect() })
                    })
                    .collect()
            })
            .unwrap_or_default();
        // NIP-38 general status
        let now = Timestamp::now().as_secs();
        let status = self
            .store
            .feed(&serde_json::json!({"kinds": [30315], "authors": [pk], "#d": ["general"]}), 1, None)
            .ok()
            .and_then(|v| v.into_iter().last())
            .filter(|n| {
                !n.tags.iter().any(|t| t.first().map(String::as_str) == Some("expiration") && t.get(1).and_then(|x| x.parse::<u64>().ok()).is_some_and(|x| x <= now))
            })
            .map(|n| n.content.trim().to_string())
            .filter(|c| !c.is_empty());
        let birthday_today = birthday.as_ref().is_some_and(|(m, d, _)| {
            let (tm, td) = local_month_day();
            Some(tm) == *m && Some(td) == *d
        });
        Profile {
            birthday: birthday.map(|(_, _, s)| s),
            birthday_today,
            status,
            extra,
            event_id: latest.map(|n| n.id),
            npub: PublicKey::from_hex(&pk).ok().and_then(|p| p.to_bech32().ok()).unwrap_or_default(),
            name: self.name_of(&pk),
            username: info.name.clone(),
            about: info.about.clone(),
            picture: opt(&info.picture),
            banner: opt(&info.banner),
            website: info.website.clone(),
            nip05: info.nip05.clone(),
            lud16: info.lud16.clone(),
            zappable: self.zap_address(pk.clone()).is_some(),
            following: if has_contacts { Some(contacts.len() as u32) } else { None },
            followed_by_me,
            is_me: me.as_deref() == Some(pk.as_str()),
            about_segments,
            pubkey: pk,
        }
    }

    /// Subscribe to a user's profile, follow list and recent notes.
    pub fn open_profile(&self, pubkey: String) {
        let key = format!("prof-{}", &pubkey[..12.min(pubkey.len())]);
        self.pool.subscribe(
            &key,
            &[
                serde_json::json!({"kinds": [0, 3], "authors": [pubkey]}).to_string(),
                serde_json::json!({"kinds": [30315], "authors": [pubkey], "#d": ["general"]}).to_string(),
                self.with_since(serde_json::json!({"kinds": [1, 6], "authors": [pubkey], "limit": 100})),
                self.with_since(serde_json::json!({"kinds": [5], "authors": [pubkey], "limit": 100})),
            ],
        );
    }

    pub fn close_profile(&self, pubkey: String) {
        self.pool.unsubscribe(&format!("prof-{}", &pubkey[..12.min(pubkey.len())]));
    }

    /// Follow / unfollow: edits our newest kind 3 and republishes it.
    /// Refuses when our follow list has not been loaded yet, so it never
    /// overwrites a real list with an empty one.
    pub fn set_following(&self, pubkey: String, follow: bool) -> Result<Vec<String>, NosnyaError> {
        let signer = self.keys.lock().unwrap().clone().ok_or_else(|| NosnyaError::Msg("no key".into()))?;
        let me = signer.pubkey().to_hex();
        let (tags, content, prev_at) = match self.store.contact_list(&me) {
            Some((t, c, at)) => (t, c, at),
            None if self.contacts_checked.load(std::sync::atomic::Ordering::Acquire) => (vec![], String::new(), 0),
            None => return Err(NosnyaError::Msg("フォローリストをまだ読み込めていません。少し待ってからもう一度試してください".into())),
        };
        let mut tags: Vec<Vec<String>> = tags.into_iter().filter(|t| !(t.first().map(String::as_str) == Some("p") && t.get(1) == Some(&pubkey))).collect();
        if follow {
            tags.push(vec!["p".into(), pubkey.clone()]);
        }
        let tags: Vec<Tag> = tags.iter().filter_map(|t| Tag::parse(t.iter().map(String::as_str)).ok()).collect();
        // kind 3 is replaceable and must stay a plain list: no cluster/client tags.
        // newer than the list it replaces (same second would let relays keep the old one)
        let at = Timestamp::now().as_secs().max(prev_at + 1);
        self.finish_plain(EventBuilder::new(Kind::ContactList, content).custom_created_at(Timestamp::from(at)), tags, &signer)
    }

    /// A quoted note (`nostr:note…` / `nevent…`). Returns it when stored;
    /// otherwise asks relays (and the nevent relay hints) and returns None —
    /// the observer fires when it arrives.
    pub fn quoted_note(&self, id: String, relays: Vec<String>) -> Option<FeedRow> {
        let found = self.store.feed(&serde_json::json!({"ids": [id]}), 1, None).ok().and_then(|v| v.into_iter().next());
        if let Some(n) = found {
            return self.feed_rows_any(vec![n]).into_iter().next();
        }
        {
            let mut asked = self.asked_notes.lock().unwrap();
            if asked.contains(&id) {
                return None;
            }
            asked.insert(id.clone());
        }
        let f = serde_json::json!({"ids": [id]}).to_string();
        self.awaited.lock().unwrap().insert(id.clone());
        self.pool.request_once("quote", std::slice::from_ref(&f));
        // relays from the nevent that we are not connected to: one-shot fetch
        let ours = self.pool.urls();
        let extra: Vec<String> = relays.into_iter().filter_map(|r| cluster::normalize_relay_url(&r)).filter(|r| !ours.contains(r)).take(3).collect();
        if !extra.is_empty() {
            let store = self.store.clone();
            self.rt.spawn(async move {
                for url in extra {
                    let _ = fetch_once(&url, &f, &store).await;
                }
            });
        }
        None
    }

    /// Title / summary of any stored event (for the event card of non-text kinds).
    pub fn event_summary(&self, id: String) -> Option<AddrSummary> {
        let n = self.store.feed(&serde_json::json!({"ids": [id]}), 1, None).ok()?.into_iter().next()?;
        Some(AddrSummary { title: addr_title(&n), summary: addr_summary(&n) })
    }

    /// An addressable event (naddr: kind + author + d). Newest stored one, or
    /// None while it is fetched from relays and the naddr hints (observer fires).
    pub fn addressable(&self, kind: u32, pubkey: String, identifier: String, relays: Vec<String>) -> Option<AddrEvent> {
        let f = serde_json::json!({"kinds": [kind], "authors": [pubkey], "#d": [identifier]});
        if let Some(n) = self.store.feed(&f, 1, None).ok().and_then(|v| v.into_iter().last()) {
            let title = addr_title(&n);
            let summary = addr_summary(&n);
            let row = self.feed_rows(vec![n.clone()]).into_iter().next();
            return Some(AddrEvent {
                id: n.id,
                kind,
                author: self.name_of(&pubkey),
                picture: self.picture_of(&pubkey),
                pubkey,
                identifier,
                created_at: n.created_at,
                title,
                summary,
                segments: if kind == 30023 { row.map(|r| r.segments).unwrap_or_default() } else { vec![] },
            });
        }
        let key = format!("addr:{kind}:{pubkey}:{identifier}");
        {
            let mut asked = self.asked_notes.lock().unwrap();
            if !asked.insert(key) {
                return None;
            }
        }
        let fs = f.to_string();
        self.awaited.lock().unwrap().insert(format!("a:{fs}"));
        self.pool.request_once("addr", std::slice::from_ref(&fs));
        self.fetch_address_hints(&pubkey, relays, fs);
        None
    }

    /// Watch the coordinate even when a cached version exists: empty tracks withdraw a song.
    pub fn open_song(&self, token: String, pubkey: String, identifier: String, relays: Vec<String>) {
        if !identifier.starts_with("sfx-song/") || PublicKey::parse(&pubkey).is_err() { return; }
        let filter = serde_json::json!({"kinds":[30078], "authors":[pubkey], "#d":[identifier]}).to_string();
        self.awaited.lock().unwrap().insert(format!("a:{filter}"));
        self.pool.subscribe(&format!("song:{token}"), std::slice::from_ref(&filter));
        self.fetch_address_hints(&pubkey, relays, filter);
        self.fetch_profiles([pubkey.as_str()]);
    }

    pub fn close_song(&self, token: String) {
        self.pool.unsubscribe(&format!("song:{token}"));
    }

    pub fn latest_song(&self, pubkey: String, identifier: String) -> Option<String> {
        let f = serde_json::json!({"kinds":[30078], "authors":[pubkey], "#d":[identifier]});
        let n = self.store.feed(&f, 1, None).ok()?.pop()?;
        (n.pubkey == pubkey && song_identifier(&n).as_ref() == Some(&identifier)).then_some(n.id)
    }

    pub fn song_info(&self, id: String) -> Option<crate::song::SongInfo> {
        let n = self.store.feed(&serde_json::json!({"ids":[id]}), 1, None).ok()?.pop()?;
        let d = song_identifier(&n)?;
        Some(crate::song::parse(&n.content, d.strip_prefix("sfx-song/")?, self.name_of(&n.pubkey), self.is_deleted(&id, &n.pubkey)))
    }

    /// Open Graph preview of a link. Returns the cached preview, or None while
    /// it loads (the observer fires when it is ready) or when the page has none.
    pub fn link_preview(&self, url: String) -> Option<crate::ogp::LinkPreview> {
        if !self.ogp_enabled.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        if let Some(p) = self.ogp.get(&url) {
            return p;
        }
        let dirty = self.dirty.clone();
        let card = self.card_gen.clone();
        self.ogp.request(self.rt.handle(), &url, move || {
            card.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            dirty.store(true, std::sync::atomic::Ordering::Release)
        });
        None
    }

    /// Start fetching the link card of the first link of a post (the one the
    /// app shows) as soon as the row is made, before it reaches the screen.
    fn prefetch_links(&self, segs: &[crate::content::Segment]) {
        if !self.ogp_enabled.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        // the app shows a card only when the post has no image
        if segs.iter().any(|s| matches!(s, crate::content::Segment::Image { .. } | crate::content::Segment::Video { .. })) {
            return;
        }
        if let Some(url) = segs.iter().find_map(|s| if let crate::content::Segment::Link { url } = s { Some(url) } else { None }) {
            if self.ogp.get(url).is_none() {
                let dirty = self.dirty.clone();
                let card = self.card_gen.clone();
                self.ogp.request(self.rt.handle(), url, move || {
                    card.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    dirty.store(true, std::sync::atomic::Ordering::Release)
                });
            }
        }
    }

    /// Some awaited quote / addressable event is now stored (they are taken off the list).
    fn embed_arrived(&self) -> bool {
        let waiting: Vec<String> = self.awaited.lock().unwrap().iter().cloned().collect();
        if waiting.is_empty() {
            return false;
        }
        let mut got = vec![];
        for w in &waiting {
            let have = if let Some(f) = w.strip_prefix("a:") {
                serde_json::from_str::<serde_json::Value>(f).ok().and_then(|f| self.store.feed(&f, 1, None).ok()).is_some_and(|v| !v.is_empty())
            } else {
                self.store.feed(&serde_json::json!({"ids": [w]}), 1, None).map(|v| !v.is_empty()).unwrap_or(false)
            };
            if have {
                got.push(w.clone());
            }
        }
        let mut a = self.awaited.lock().unwrap();
        for g in &got {
            a.remove(g);
        }
        // forget old asks that never came
        if a.len() > 500 {
            a.clear();
        }
        !got.is_empty()
    }

    /// How many quoted notes / addressable events of these segments we have.
    fn embeds_ready(&self, segs: &[crate::content::Segment]) -> u32 {
        let mut n = 0;
        for s in segs {
            let have = match s {
                crate::content::Segment::Quote { id, .. } => self.store.feed(&serde_json::json!({"ids": [id]}), 1, None).map(|v| !v.is_empty()).unwrap_or(false),
                crate::content::Segment::Addr { kind, pubkey, identifier, .. } => self
                    .store
                    .feed(&serde_json::json!({"kinds": [kind], "authors": [pubkey], "#d": [identifier]}), 1, None)
                    .map(|v| !v.is_empty())
                    .unwrap_or(false),
                _ => continue,
            };
            if have {
                n += 1;
            }
        }
        n
    }

    /// The link card the app would show for these segments is in the cache.
    fn card_ready(&self, segs: &[crate::content::Segment]) -> bool {
        if !self.ogp_enabled.load(std::sync::atomic::Ordering::Acquire)
            || segs.iter().any(|s| matches!(s, crate::content::Segment::Image { .. } | crate::content::Segment::Video { .. }))
        {
            return false;
        }
        segs.iter()
            .find_map(|s| if let crate::content::Segment::Link { url } = s { Some(url) } else { None })
            .is_some_and(|u| matches!(self.ogp.get(u), Some(Some(_))))
    }

    /// Show reaction counts under posts in timelines (setting).
    pub fn set_feed_reactions(&self, on: bool) {
        self.feed_reactions.store(on, std::sync::atomic::Ordering::Release);
        self.del_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel); // lists redraw
        self.dirty.store(true, std::sync::atomic::Ordering::Release);
    }

    /// Who reacted to `id`, grouped by reaction, most used first; newest person first.
    pub fn note_reactors(&self, id: String) -> Vec<ReactionGroup> {
        let me = self.my_pubkey();
        let f = serde_json::json!({"kinds": [7], "#e": [id], "limit": 5000});
        let mut groups: Vec<ReactionGroup> = vec![];
        let mut seen = std::collections::HashSet::new();
        let mut notes = self.store.feed(&f, 5000, None).unwrap_or_default();
        let mutes = self.mutes();
        notes.retain(|n| !mutes.pubkeys.contains(&n.pubkey));
        self.fetch_profiles(notes.iter().map(|n| n.pubkey.as_str()));
        for n in notes.into_iter().rev().filter(|n| !self.is_deleted(&n.id, &n.pubkey)) {
            // the last e tag is the reacted note (NIP-25)
            if n.tags.iter().rev().find(|t| t.first().map(String::as_str) == Some("e")).and_then(|t| t.get(1)) != Some(&id) {
                continue;
            }
            let key = if n.content.is_empty() { "+".to_string() } else { n.content.clone() };
            let url = crate::content::emoji_map(&n.tags).get(key.trim_matches(':')).cloned();
            // one person counts once per kind of reaction (same text and same image)
            if !seen.insert((key.clone(), url.clone(), n.pubkey.clone())) {
                continue;
            }
            let person = Reactor { mine: me.as_deref() == Some(n.pubkey.as_str()), name: self.name_of(&n.pubkey), picture: self.picture_of(&n.pubkey), created_at: n.created_at, pubkey: n.pubkey };
            match groups.iter_mut().find(|g| g.content == key && g.url == url) {
                Some(g) => g.people.push(person),
                None => groups.push(ReactionGroup { content: key, url, people: vec![person] }),
            }
        }
        groups.sort_by_key(|g| std::cmp::Reverse(g.people.len()));
        groups
    }

    pub fn set_link_previews(&self, on: bool) {
        self.ogp_enabled.store(on, std::sync::atomic::Ordering::Release);
    }

    // ---- media (Blossom) ----

    /// Upload an already-compressed image to the Blossom server. Blocks until
    /// done (call from a background task). With a NIP-46 signer, the user
    /// approves the upload authorization in the signer app.
    pub fn upload_media(&self, data: Vec<u8>, mime: String, server: String) -> Result<crate::blossom::UploadedBlob, NosnyaError> {
        let server = crate::blossom::normalize_server(&server).ok_or_else(|| NosnyaError::Msg("サーバーの URL が正しくありません".into()))?;
        let signer = self.keys.lock().unwrap().clone().ok_or_else(|| NosnyaError::Msg("鍵を設定してください".into()))?;
        let sha = crate::blossom::sha256_hex(&data);
        let unsigned = crate::blossom::auth_event(signer.pubkey(), &sha, data.len() as u64, &server);
        let auth = match &signer {
            Signer::Local(k) => unsigned.finalize(k).map_err(|e| NosnyaError::Msg(e.to_string()))?,
            Signer::Remote(r) => {
                let r = r.clone();
                self.rt.block_on(async move { r.sign(unsigned).await }).map_err(NosnyaError::Msg)?
            }
            Signer::ReadOnly(_) => return Err(NosnyaError::Msg("閲覧専用のため投稿できません".into())),
        };
        let blob = crate::blossom::put(&server, &data, &mime, &auth).map_err(NosnyaError::Msg)?;
        self.media.lock().unwrap().insert(blob.url.clone(), blob.clone());
        Ok(blob)
    }

    /// Our events that no relay has accepted yet (shown as "送信待ち").
    pub fn unsent_count(&self) -> u32 {
        self.pool.unsent() as u32
    }

    pub fn author_name(&self, pubkey: String) -> String {
        self.name_of(&pubkey)
    }

    pub fn author_picture(&self, pubkey: String) -> Option<String> {
        self.store.picture(&pubkey)
    }
}

/// One NIP-50 REQ on a search relay; each event is stored and its id reported.
async fn search_relay(url: &str, filter: &str, store: &Store, mut found: impl FnMut(String)) -> Result<(), String> {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let (mut ws, _) = tokio::time::timeout(Duration::from_secs(6), crate::tls::connect_ws(url)).await.map_err(|_| "timeout")?.map_err(|e| e.to_string())?;
    ws.send(Message::text(format!("[\"REQ\",\"s\",{filter}]"))).await.map_err(|e| e.to_string())?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while let Ok(Some(Ok(m))) = tokio::time::timeout_at(deadline, ws.next()).await {
        let Message::Text(t) = m else { continue };
        if t.starts_with("[\"EOSE\"") || t.starts_with("[\"CLOSED\"") {
            break;
        }
        if t.starts_with("[\"EVENT\"") {
            let _ = store.ingest_from(t.as_str(), url);
            if let Some(id) = serde_json::from_str::<serde_json::Value>(t.as_str()).ok().and_then(|v| v.get(2)?.get("id")?.as_str().map(str::to_string)) {
                found(id);
            }
        }
    }
    let _ = ws.close(None).await;
    Ok(())
}

/// http(s) URL in text, also written without a scheme like "example.com/path".
fn has_web_link(content: &str) -> bool {
    let c = content.to_lowercase();
    if c.contains("http://") || c.contains("https://") {
        return true;
    }
    // bare domains: word.tld/ or word.tld followed by end / space
    c.split(|ch: char| ch.is_whitespace() || "()[]<>「」".contains(ch)).any(|w| {
        let w = w.trim_matches(|ch: char| ".,!?。、".contains(ch));
        let host = w.split('/').next().unwrap_or("");
        !host.starts_with("nostr:")
            && host.contains('.')
            && !host.contains('@')
            && host.rsplit('.').next().is_some_and(|tld| (2..=10).contains(&tld.len()) && tld.chars().all(|ch| ch.is_ascii_alphabetic()))
            && host.split('.').all(|part| !part.is_empty() && part.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-'))
    })
}

/// `p` tags for `nostr:npub…` / `nostr:nprofile…` mentions in content
/// (skips pubkeys that already have a p tag).
fn mention_tags(content: &str, existing: &[Tag]) -> Vec<Tag> {
    let have: std::collections::HashSet<String> = existing
        .iter()
        .filter(|t| t.as_slice().first().map(String::as_str) == Some("p"))
        .filter_map(|t| t.as_slice().get(1).cloned())
        .collect();
    let mut out = vec![];
    let mut seen = std::collections::HashSet::new();
    for word in content.split(|c: char| c.is_whitespace() || "()[]<>「」、。,".contains(c)) {
        let Some(b) = word.strip_prefix("nostr:") else { continue };
        let b: String = b.chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
        let pk = match Nip19::from_bech32(&b) {
            Ok(Nip19::Pubkey(p)) => p.to_hex(),
            Ok(Nip19::Profile(p)) => p.public_key.to_hex(),
            _ => continue,
        };
        if !have.contains(&pk) && seen.insert(pk.clone()) {
            if let Ok(t) = Tag::parse(["p", pk.as_str()]) {
                out.push(t);
            }
        }
    }
    out
}

fn check_report_type(t: &str) -> Result<&'static str, NosnyaError> {
    const TYPES: [&str; 7] = ["nudity", "malware", "profanity", "illegal", "spam", "impersonation", "other"];
    TYPES.iter().copied().find(|x| *x == t).ok_or_else(|| NosnyaError::Msg("通報の種類が正しくありません".into()))
}

fn tag_value(tags: &[Vec<String>], name: &str) -> Option<String> {
    tags.iter().find(|t| t.first().map(String::as_str) == Some(name)).and_then(|t| t.get(1).cloned()).filter(|v| !v.trim().is_empty())
}

fn song_identifier(n: &crate::store::FeedNote) -> Option<String> {
    if n.kind != 30078 { return None; }
    tag_value(&n.tags, "d").filter(|d| d.starts_with("sfx-song/"))
}

#[test]
fn song_coordinate_uses_latest_withdrawal_but_nevent_is_pinned() {
    let keys = Keys::generate();
    let author = keys.public_key().to_hex();
    let dir = std::env::temp_dir().join(format!("nosnya-song-{author}"));
    let engine = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    engine.configure_cluster(false);
    engine.set_fallback_relays(vec!["ws://localhost:1/".into()]);
    let d = "sfx-song/sample";
    let publish = |time, body: &str| {
        let event = EventBuilder::new(Kind::Custom(30078), body.to_string())
            .tag(Tag::parse(["d", d]).unwrap())
            .custom_created_at(Timestamp::from(time))
            .finalize(&keys).unwrap();
        engine.store.ingest_own_event(&event.as_json()).unwrap();
        event.id.to_hex()
    };
    let first = publish(100_u64, r#"{"tracks":[{"steps":[[440,1]]}]}"#);
    assert_eq!(engine.latest_song(author.clone(), d.into()), Some(first.clone()));
    assert!(engine.latest_song(author.clone(), "sfx-song/other".into()).is_none());
    let last = publish(110_u64, r#"{"tracks":[]}"#);
    assert_eq!(engine.latest_song(author, d.into()), Some(last.clone()));
    assert!(engine.song_info(last).unwrap().withdrawn);
    assert!(engine.song_info(first.clone()).unwrap().audio.is_some());
    assert_eq!(engine.note(first.clone()).unwrap().segments, vec![crate::content::Segment::Song { id: first }]);
}

/// Best human title for an addressable event.
fn addr_title(n: &crate::store::FeedNote) -> String {
    let json = serde_json::from_str::<serde_json::Value>(&n.content).ok();
    tag_value(&n.tags, "title")
        .or_else(|| tag_value(&n.tags, "name"))
        .or_else(|| json.as_ref().and_then(|j| j.get("title").or(j.get("name"))?.as_str().map(str::to_string)))
        .or_else(|| tag_value(&n.tags, "d"))
        .unwrap_or_default()
        .chars()
        .take(120)
        .collect()
}

fn addr_summary(n: &crate::store::FeedNote) -> String {
    let json = serde_json::from_str::<serde_json::Value>(&n.content).ok();
    tag_value(&n.tags, "summary")
        .or_else(|| tag_value(&n.tags, "description"))
        .or_else(|| json.as_ref().and_then(|j| j.get("description").or(j.get("summary"))?.as_str().map(str::to_string)))
        .or_else(|| if json.is_none() { Some(n.content.clone()) } else { None })
        .unwrap_or_default()
        .chars()
        .take(200)
        .collect()
}

/// kind 0 `birthday`: an object {"year"?, "month"?, "day"?} (numbers or numeric
/// strings). Returns (month, day, display text) when at least month or year is set.
fn format_birthday(b: &serde_json::Value) -> Option<(Option<u32>, Option<u32>, String)> {
    let num = |k: &str| -> Option<u32> {
        let v = b.get(k)?;
        v.as_u64().map(|x| x as u32).or_else(|| v.as_str()?.trim().parse().ok())
    };
    let (y, m, d) = (num("year").filter(|y| (1..=9999).contains(y)), num("month").filter(|m| (1..=12).contains(m)), num("day").filter(|d| (1..=31).contains(d)));
    let text = match (y, m, d) {
        (Some(y), Some(m), Some(d)) => format!("{y}年{m}月{d}日"),
        (None, Some(m), Some(d)) => format!("{m}月{d}日"),
        (Some(y), Some(m), None) => format!("{y}年{m}月"),
        (None, Some(m), None) => format!("{m}月"),
        (Some(y), None, _) => format!("{y}年"),
        _ => return None,
    };
    Some((m, d, text))
}

/// Today's (month, day) in the device's local time zone (iOS sets TZ for the process).
fn local_month_day() -> (u32, u32) {
    // localtime_r: offset-aware without pulling in a date crate
    let t = Timestamp::now().as_secs() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    ((tm.tm_mon + 1) as u32, tm.tm_mday as u32)
}

/// NIP-10: the thread root of a note (marked root, else first `e`).
fn thread_root(tags: &[Vec<String>]) -> Option<String> {
    let es: Vec<&Vec<String>> = tags.iter().filter(|t| t.first().map(String::as_str) == Some("e") && t.get(1).is_some_and(|x| x.len() == 64)).collect();
    es.iter().find(|t| t.get(3).map(String::as_str) == Some("root")).or(es.first()).and_then(|t| t.get(1).cloned())
}

/// NIP-10: the note this one directly replies to (reply marker, else root marker
/// when it is the only one, else the last unmarked `e` — deprecated positional form).
fn parent_of(tags: &[Vec<String>]) -> Option<String> {
    let es: Vec<&Vec<String>> = tags.iter().filter(|t| t.first().map(String::as_str) == Some("e") && t.get(1).is_some_and(|x| x.len() == 64)).collect();
    if let Some(r) = es.iter().find(|t| t.get(3).map(String::as_str) == Some("reply")) {
        return r.get(1).cloned();
    }
    if let Some(r) = es.iter().find(|t| t.get(3).map(String::as_str) == Some("root")) {
        return r.get(1).cloned();
    }
    let unmarked: Vec<_> = es.iter().filter(|t| t.get(3).map(|m| m.is_empty()).unwrap_or(true)).collect();
    unmarked.last().and_then(|t| t.get(1).cloned())
}

/// Connect to a relay we do not normally use, run one REQ until EOSE, store results.
async fn fetch_once(url: &str, filter: &str, store: &Store) -> Result<(), String> {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let (mut ws, _) = tokio::time::timeout(Duration::from_secs(6), crate::tls::connect_ws(url)).await.map_err(|_| "timeout")?.map_err(|e| e.to_string())?;
    ws.send(Message::text(format!("[\"REQ\",\"q\",{filter}]"))).await.map_err(|e| e.to_string())?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while let Ok(Some(Ok(Message::Text(t)))) = tokio::time::timeout_at(deadline, ws.next()).await {
        if t.starts_with("[\"EOSE\"") {
            break;
        }
        if t.starts_with("[\"EVENT\"") {
            let _ = store.ingest_from(t.as_str(), url);
        }
    }
    let _ = ws.close(None).await;
    Ok(())
}

fn state_str(s: ConnState) -> &'static str {
    match s {
        ConnState::Connected => "connected",
        ConnState::Connecting => "connecting",
        ConnState::Disconnected => "disconnected",
        ConnState::GaveUp => "gaveup",
    }
}

impl Engine {
    fn fetch_address_hints(&self, pubkey: &str, relays: Vec<String>, fs: String) {
        let ours = self.pool.urls();
        let extra: Vec<String> = relays.into_iter().filter_map(|r| cluster::normalize_relay_url(&r)).filter(|r| !ours.contains(r)).take(3).collect();
        // the author's own write relays are the best bet for their events
        let extra: Vec<String> = extra
            .into_iter()
            .chain(self.store.relay_list(pubkey).unwrap_or_default().into_iter().filter(|(_, _, w)| *w).map(|(u, _, _)| u).filter(|u| !ours.contains(u)).take(3))
            .collect();
        if !extra.is_empty() {
            let store = self.store.clone();
            let dirty = self.dirty.clone();
            self.rt.spawn(async move {
                for url in extra {
                    let _ = fetch_once(&url, &fs, &store).await;
                }
                dirty.store(true, std::sync::atomic::Ordering::Release);
            });
        }
    }

    /// NIP-30 `emoji` tags for `:shortcode:` in content that are in our custom emoji list.
    fn custom_emoji_tags(&self, content: &str) -> Vec<Tag> {
        if !content.contains(':') {
            return vec![];
        }
        let mine = self.my_emojis();
        let mut out = vec![];
        let mut seen = std::collections::HashSet::new();
        for e in &mine {
            if content.contains(&format!(":{}:", e.shortcode)) && seen.insert(e.shortcode.clone()) {
                if let Ok(t) = Tag::parse(["emoji", e.shortcode.as_str(), e.url.as_str()]) {
                    out.push(t);
                }
            }
        }
        out
    }

    /// Profiles (kind 0) of everyone we follow that we do not have yet, so `@`
    /// completion and names work without waiting for them to appear on screen.
    /// One batched REQ (split into 300-author filters by the pool).
    fn fetch_follow_profiles(&self) {
        let Some(me) = self.my_pubkey() else { return };
        let follows = self.store.follows(&me);
        let want: Vec<String> = {
            let mut asked = self.asked_profiles.lock().unwrap();
            follows.into_iter().filter(|p| self.store.display_name(p).is_none() && asked.insert(p.clone())).collect()
        };
        if !want.is_empty() {
            self.pool.request_once("followprof", &[serde_json::json!({"kinds": [0], "authors": want}).to_string()]);
        }
    }

    fn weak_self(&self) -> std::sync::Weak<Engine> {
        self.me.lock().unwrap().clone()
    }

    /// created_at for a new version of our replaceable event `kind`: strictly
    /// newer than the stored one (relays keep the older event on a tie).
    fn next_replaceable_at(&self, kind: u32) -> Timestamp {
        let me = self.my_pubkey().unwrap_or_default();
        let prev = self.store.feed(&serde_json::json!({"kinds": [kind], "authors": [me]}), 1, None).ok().and_then(|v| v.into_iter().last()).map(|n| n.created_at).unwrap_or(0);
        Timestamp::from(Timestamp::now().as_secs().max(prev + 1))
    }

    /// A predicate for link spam: a kind 1 that replies to something or tags
    /// us, has an http(s) URL, and comes from someone we do not follow.
    fn stranger_link_filter(&self) -> impl Fn(&str, u32, &str, &[Vec<String>]) -> bool {
        let on = self.hide_stranger_links.load(std::sync::atomic::Ordering::Acquire);
        let me = self.my_pubkey();
        let follows: std::collections::HashSet<String> = me.as_ref().map(|m| self.store.follows(m).into_iter().collect()).unwrap_or_default();
        move |pubkey: &str, kind: u32, content: &str, tags: &[Vec<String>]| -> bool {
            if !on || kind != 1 || me.as_deref() == Some(pubkey) || follows.contains(pubkey) {
                return false;
            }
            let reply_or_mention = tags.iter().any(|t| match t.first().map(String::as_str) {
                Some("e") => true,
                Some("p") => me.as_deref() == t.get(1).map(String::as_str),
                _ => false,
            });
            reply_or_mention && has_web_link(content)
        }
    }

    // Publish the cache invalidation before waking views, even offline.
    fn mutes_changed(&self) {
        self.cat_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.mute_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.dirty.store(true, std::sync::atomic::Ordering::Release);
    }

    /// Our mute list, cached per curation generation (kind 10000 bumps it).
    fn mutes(&self) -> std::sync::Arc<Mutes> {
        let g = self.cat_gen.load(std::sync::atomic::Ordering::Acquire);
        if let Some((cg, m)) = self.mute_cache.lock().unwrap().as_ref() {
            if *cg == g {
                return m.clone();
            }
        }
        let mut m = Mutes::default();
        {
            let l = self.local_mutes.lock().unwrap();
            m.pubkeys.extend(l.pubkeys.iter().cloned());
            m.words.extend(l.words.iter().cloned());
        }
        if let Some(me) = self.my_pubkey() {
            let (tags, _) = self.current_mute_list(&me);
            {
                for t in &tags {
                    match (t.first().map(String::as_str), t.get(1)) {
                        (Some("p"), Some(p)) if p.len() == 64 => {
                            m.pubkeys.insert(p.clone());
                        }
                        (Some("word"), Some(w)) if !w.trim().is_empty() => m.words.push(w.trim().to_lowercase()),
                        _ => {}
                    }
                }
            }
        }
        let m = std::sync::Arc::new(m);
        *self.mute_cache.lock().unwrap() = Some((g, m.clone()));
        m
    }

    /// NIP-09: the author published a kind 5 naming this event.
    fn is_deleted(&self, id: &str, author: &str) -> bool {
        self.store.count(&serde_json::json!({"kinds": [5], "authors": [author], "#e": [id], "limit": 1}).to_string(), 1) > 0
    }

    fn publish_quote(&self, channel: Option<EventId>, note_id: String, content: String, notify: bool) -> Result<Vec<String>, NosnyaError> {
        let keys = self.keys.lock().unwrap().clone().ok_or_else(|| NosnyaError::Msg("鍵を設定してください".into()))?;
        let orig = self.store.feed(&serde_json::json!({"ids": [note_id]}), 1, None).ok().and_then(|v| v.into_iter().next()).ok_or_else(|| NosnyaError::Msg("元の投稿が見つかりません".into()))?;
        let id = EventId::from_hex(&note_id).map_err(|e| NosnyaError::Msg(e.to_string()))?;
        let author = PublicKey::from_hex(&orig.pubkey).map_err(|e| NosnyaError::Msg(e.to_string()))?;
        let hint = self.hint_relay(&note_id);
        let relays: Vec<RelayUrl> = std::iter::once(hint.clone()).chain(self.pool.urls()).filter_map(|u| RelayUrl::parse(&u).ok()).take(2).collect();
        let nevent = Nip19Event::new(id).author(author).relays(relays).to_bech32().map_err(|e| NosnyaError::Msg(e.to_string()))?;
        let text = content.trim_end();
        let body = if text.is_empty() { format!("nostr:{nevent}") } else { format!("{text}\n\nnostr:{nevent}") };
        // q tags (with relay hint and author) come from quote_tags(); p only when notifying
        let mut tags = self.quote_tags(&body);
        if notify {
            tags.push(Tag::parse(["p", orig.pubkey.as_str()])?);
        }
        tags.extend(self.custom_emoji_tags(&body));
        tags.extend(self.imeta_tags(&body));
        let kind = if let Some(channel) = channel {
            let root = channel.to_hex();
            tags.insert(0, Tag::parse(["e", &root, &self.hint_relay(&root), "root"])?);
            Kind::ChannelMessage
        } else {
            Kind::TextNote
        };
        self.finish(EventBuilder::new(kind, body), tags, &keys)
    }

    /// A relay to name in tags for `id`: one we received it from, else our first relay.
    fn hint_relay(&self, id: &str) -> String {
        let all: Vec<String> = self.store.seen_on(id).into_iter().chain(self.pool.accepted_by(id)).chain(self.pool.urls()).collect();
        all.iter().find(|u| u.starts_with("wss://")).or_else(|| all.iter().find(|u| u.starts_with("ws://"))).cloned().unwrap_or_default()
    }

    /// NIP-18: every `nostr:note` / `nevent` / `naddr` in content becomes a `q` tag
    /// `["q", <id or address>, <relay>, <author pubkey>]`.
    fn quote_tags(&self, content: &str) -> Vec<Tag> {
        let mut out: Vec<Tag> = vec![];
        let mut seen = std::collections::HashSet::new();
        for word in content.split(|c: char| c.is_whitespace() || "()[]<>「」、。,".contains(c)) {
            let Some(b) = word.strip_prefix("nostr:") else { continue };
            let b: String = b.chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
            let tag = match Nip19::from_bech32(&b) {
                Ok(Nip19::EventId(id)) => {
                    let id = id.to_hex();
                    let author = self.store.feed(&serde_json::json!({"ids": [id]}), 1, None).ok().and_then(|v| v.into_iter().next()).map(|n| n.pubkey).unwrap_or_default();
                    vec!["q".to_string(), id.clone(), self.hint_relay(&id), author]
                }
                Ok(Nip19::Event(e)) => {
                    let id = e.event_id.to_hex();
                    let relay = e.relays.first().map(|r| r.to_string()).unwrap_or_else(|| self.hint_relay(&id));
                    let author = e
                        .author
                        .map(|a| a.to_hex())
                        .or_else(|| self.store.feed(&serde_json::json!({"ids": [id]}), 1, None).ok().and_then(|v| v.into_iter().next()).map(|n| n.pubkey))
                        .unwrap_or_default();
                    vec!["q".to_string(), id, relay, author]
                }
                Ok(Nip19::Coordinate(c)) => {
                    let addr = format!("{}:{}:{}", c.kind.as_u16(), c.public_key.to_hex(), c.identifier);
                    vec!["q".to_string(), addr, c.relays.first().map(|r| r.to_string()).unwrap_or_default()]
                }
                _ => continue,
            };
            if seen.insert(tag[1].clone()) {
                // drop a trailing empty pubkey slot
                let tag: Vec<String> = if tag.len() == 4 && tag[3].is_empty() { tag[..3].to_vec() } else { tag };
                if let Ok(t) = Tag::parse(tag) {
                    out.push(t);
                }
            }
        }
        out
    }

    fn my_kind0(&self, me: &str) -> serde_json::Map<String, serde_json::Value> {
        self.store
            .feed(&serde_json::json!({"kinds": [0], "authors": [me]}), 1, None)
            .ok()
            .and_then(|v| v.into_iter().last())
            .and_then(|n| serde_json::from_str(&n.content).ok())
            .unwrap_or_default()
    }

    fn channel_row(&self, s: crate::chanindex::Entry) -> ChannelRow {
        let info = self.channel_meta(&s.id);
        let labels = self.labels();
        let l = labels.get(&s.id);
        let joined = self.joined_ids().contains(&s.id);
        ChannelRow {
            name: info.as_ref().map(|i| i.name.clone()).filter(|n| !n.is_empty()).unwrap_or_else(|| format!("#{}", &s.id[..8.min(s.id.len())])),
            about: info.as_ref().map(|i| i.about.clone()).unwrap_or_default(),
            picture: info.as_ref().map(|i| i.picture.clone()).unwrap_or_default(),
            last_author: if s.last_pubkey.is_empty() { String::new() } else { self.name_of(&s.last_pubkey) },
            category: l.and_then(|l| l.category()),
            nsfw: l.is_some_and(|l| l.is_nsfw()),
            joined,
            id: s.id,
            last_at: s.last_at,
            last_content: s.last_content,
            recent_count: 0,
        }
    }

    /// Our kind 10005 channel ids (cached per curation generation).
    fn joined_ids(&self) -> Vec<String> {
        let Some(me) = self.my_pubkey() else { return vec![] };
        self.store
            .feed(&serde_json::json!({"kinds": [10005], "authors": [me]}), 1, None)
            .ok()
            .and_then(|v| v.into_iter().last())
            .map(|n| n.tags.into_iter().filter(|t| t.first().map(String::as_str) == Some("e")).filter_map(|t| t.get(1).cloned()).filter(|x| x.len() == 64).collect())
            .unwrap_or_default()
    }

    /// Channels a curator reported as illegal (NIP-56), cached per curation generation.
    fn is_blocked(&self, id: &str) -> bool {
        let g = self.cat_gen.load(std::sync::atomic::Ordering::Acquire);
        {
            if let Some((cg, set)) = self.illegal_cache.lock().unwrap().as_ref() {
                if *cg == g {
                    return set.contains(id);
                }
            }
        }
        let curators: Vec<&str> = crate::curation::CURATORS.to_vec();
        let evs = self.store.feed(&serde_json::json!({"kinds": [1984], "authors": curators}), 5000, None).unwrap_or_default();
        let set = crate::curation::illegal_from_reports(&evs.into_iter().map(|n| (n.pubkey, n.tags)).collect::<Vec<_>>());
        let hit = set.contains(id);
        *self.illegal_cache.lock().unwrap() = Some((g, set));
        hit
    }

    /// All category / nsfw labels folded (cached until labels change).
    fn labels(&self) -> std::sync::Arc<HashMap<String, crate::curation::ChannelLabels>> {
        let g = self.cat_gen.load(std::sync::atomic::Ordering::Acquire);
        if let Some((cg, l)) = self.labels_cache.lock().unwrap().as_ref() {
            if *cg == g {
                return l.clone();
            }
        }
        let evs = self.store.feed(&serde_json::json!({"kinds": [1985], "#L": [crate::curation::NS_CATEGORY, crate::curation::NS_CW]}), 5000, None).unwrap_or_default();
        let tuples: Vec<(String, u64, Vec<Vec<String>>)> = evs.into_iter().map(|n| (n.pubkey, n.created_at, n.tags)).collect();
        let l = std::sync::Arc::new(crate::curation::fold(&tuples));
        *self.labels_cache.lock().unwrap() = Some((g, l.clone()));
        l
    }

    /// One page of a search (100 per relay) on all search relays.
    fn run_search_page(&self, token: u64, until: Option<u64>) {
        let Some(st) = self.searches.lock().unwrap().get(&token).cloned() else { return };
        let kinds: Vec<u32> = if st.kind == "people" { vec![0] } else { vec![1] };
        let mut f = serde_json::json!({"kinds": kinds, "search": st.query, "limit": 100});
        if let Some(a) = st.author.as_ref().and_then(|a| PublicKey::parse(a).ok()) {
            f["authors"] = serde_json::json!([a.to_hex()]);
        }
        if let Some(u) = until {
            f["until"] = u.into();
        }
        let before = st.ids.len();
        let searches = self.searches.clone();
        let store = self.store.clone();
        let dirty = self.dirty.clone();
        let filter = f.to_string();
        let relays: Vec<String> = SEARCH_RELAYS.iter().map(|s| s.to_string()).collect();
        self.rt.spawn(async move {
            let mut tasks = vec![];
            for url in relays {
                let (searches, store, dirty, filter) = (searches.clone(), store.clone(), dirty.clone(), filter.clone());
                tasks.push(tokio::spawn(async move {
                    let _ = search_relay(&url, &filter, &store, |id| {
                        if let Some(s) = searches.lock().unwrap().get_mut(&token) {
                            if !s.ids.contains(&id) {
                                s.ids.push(id);
                            }
                        }
                        dirty.store(true, std::sync::atomic::Ordering::Release);
                    })
                    .await;
                }));
            }
            for t in tasks {
                let _ = t.await;
            }
            if let Some(s) = searches.lock().unwrap().get_mut(&token) {
                s.done = true;
                s.pages += 1;
                // nothing new on a follow-up page: no older matches on the relays
                if s.ids.len() == before && until.is_some() {
                    s.exhausted = true;
                }
            }
            dirty.store(true, std::sync::atomic::Ordering::Release);
        });
    }

    /// Cache-first subscriptions: when nostrdb already has notes for this filter,
    /// ask relays only for what is newer than the newest cached one (minus a
    /// small overlap for clock skew and late arrivals). Older history is
    /// fetched on demand when the user scrolls past what is cached.
    fn with_since(&self, mut f: serde_json::Value) -> String {
        let mut probe = f.clone();
        if let Some(o) = probe.as_object_mut() {
            o.remove("limit");
            o.remove("since");
        }
        if let Some(newest) = self.store.feed(&probe, 1, None).ok().and_then(|v| v.into_iter().last()) {
            f["since"] = newest.created_at.saturating_sub(SINCE_OVERLAP).into();
        }
        f.to_string()
    }

    /// Own profile, follow list, relay list, and anything that mentions us.
    fn subscribe_me(&self) {
        let Some(me) = self.my_pubkey() else { return };
        self.contacts_checked.store(false, std::sync::atomic::Ordering::Release);
        {
            let pool = self.pool.clone();
            let checked = self.contacts_checked.clone();
            let f = serde_json::json!({"kinds": [3], "authors": [me.clone()], "limit": 1}).to_string();
            let weak = self.weak_self();
            self.rt.spawn(async move {
                // wait for relays to connect, then ask until one answers EOSE
                for _ in 0..30 {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    if pool.statuses().iter().any(|s| s.state == ConnState::Connected) {
                        let (_, _, eose) = pool.query_eose(std::slice::from_ref(&f), Duration::from_secs(8)).await;
                        if eose > 0 {
                            checked.store(true, std::sync::atomic::Ordering::Release);
                            if let Some(e) = weak.upgrade() {
                                e.fetch_follow_profiles();
                            }
                            return;
                        }
                    }
                }
            });
        }
        self.pool.subscribe(
            "me",
            &[
                serde_json::json!({"kinds": [0, 3, 10000, 10002, 10005, 10030], "authors": [me]}).to_string(),
                serde_json::json!({"kinds": [1, 6, 7, 42, 9735], "#p": [me], "limit": 200}).to_string(),
            ],
        );
    }

    /// Base filter (no limit/since/until) of a named feed.
    fn feed_filter(&self, name: &str) -> Option<serde_json::Value> {
        match name {
            "global" => Some(serde_json::json!({"kinds": [1, 6, 16]})),
            "home" => {
                let me = self.my_pubkey()?;
                let mut authors = self.store.follows(&me);
                authors.push(me);
                Some(serde_json::json!({"kinds": [1, 6, 16], "authors": authors}))
            }
            u if u.starts_with("user:") => {
                // accepts hex or npub
                let pk = PublicKey::parse(&u[5..]).map(|p| p.to_hex()).unwrap_or_else(|_| u[5..].to_string());
                Some(serde_json::json!({"kinds": [1, 6, 16], "authors": [pk]}))
            }
            "notifications" => {
                let me = self.my_pubkey()?;
                Some(serde_json::json!({"kinds": [1, 6, 7, 42, 9735], "#p": [me]}))
            }
            _ => None,
        }
    }

    fn feed_rows(&self, rows: Vec<crate::store::FeedNote>) -> Vec<FeedRow> {
        self.feed_rows_inner(rows, true)
    }

    /// Like feed_rows, but keeps our own events of any kind (quotes, repost originals).
    fn feed_rows_any(&self, rows: Vec<crate::store::FeedNote>) -> Vec<FeedRow> {
        self.feed_rows_inner(rows, false)
    }

    fn feed_rows_inner(&self, rows: Vec<crate::store::FeedNote>, feed: bool) -> Vec<FeedRow> {
        self.fetch_profiles(rows.iter().map(|n| n.pubkey.as_str()));
        let mut zap_cache: HashMap<String, bool> = HashMap::new();
        // notes that reactions / replies point at, so their text can be shown
        {
            let mut want = vec![];
            let mut asked = self.asked_notes.lock().unwrap();
            if asked.len() > 20_000 {
                asked.clear();
            }
            for n in &rows {
                for t in n.tags.iter().filter(|t| t.first().map(String::as_str) == Some("e")) {
                    if let Some(id) = t.get(1).filter(|id| id.len() == 64) {
                        if !asked.contains(id) && self.store.count(&serde_json::json!({"ids": [id]}).to_string(), 1) == 0 {
                            asked.insert(id.clone());
                            want.push(id.clone());
                        }
                    }
                }
            }
            drop(asked);
            for chunk in want.chunks(150) {
                self.pool.request_once("tgt", &[serde_json::json!({"ids": chunk}).to_string(), serde_json::json!({"kinds": [5], "#e": chunk}).to_string()]);
            }
        }
        let me = self.my_pubkey();
        let mutes = self.mutes();
        let stranger_link = self.stranger_link_filter();
        rows.into_iter()
            .filter(|n| !stranger_link(&n.pubkey, n.kind, &n.content, &n.tags))
            .filter(|n| !self.is_deleted(&n.id, &n.pubkey))
            .filter(|n| !mutes.hides(&n.pubkey, &n.content))
            // reposts of a muted person's note
            .filter(|n| (n.kind != 6 && n.kind != 16) || !n.tags.iter().any(|t| t.first().map(String::as_str) == Some("p") && t.get(1).is_some_and(|p| mutes.pubkeys.contains(p))))
            // in feeds, our own reactions / zaps etc. are not shown as rows
            .filter(|n| !feed || me.as_deref() != Some(n.pubkey.as_str()) || n.kind == 1 || n.kind == 6 || n.kind == 16)
            .map(|n| {
                let target = match n.kind {
                    6 | 7 | 16 => n.tags.iter().rev().find(|t| t.first().map(String::as_str) == Some("e")).and_then(|t| t.get(1).cloned()),
                    // replies: the same rule as the thread view (reply marker, else root, else the last unmarked e)
                    1 => parent_of(&n.tags),
                    _ => None,
                };
                let target_content = target.as_ref().and_then(|t| {
                    self.store.feed(&serde_json::json!({"ids": [t]}), 1, None).ok()?.into_iter().next().map(|x| if song_identifier(&x).is_some() { "♫ sfx-song".into() } else { x.content.chars().take(200).collect() })
                });
                let mut segments = if song_identifier(&n).is_some() {
                    vec![crate::content::Segment::Song { id: n.id.clone() }]
                } else if matches!(n.kind, 6 | 7 | 16) {
                    vec![]
                } else {
                    crate::content::parse(&n.content, &n.tags)
                };
                for s in segments.iter_mut() {
                    if let crate::content::Segment::Mention { pubkey, label } = s {
                        *label = self.name_of(pubkey);
                    }
                }
                let emoji_url = if n.kind == 7 { crate::content::emoji_map(&n.tags).get(n.content.trim_matches(':')).cloned() } else { None };
                // nostrdb only stores events whose signature checked out (rule 1)
                let is_yo = n.kind == 7
                    && crate::yo::parse_shape(7, &n.content, n.created_at, &n.pubkey, &n.tags, Timestamp::now().as_secs(), true)
                        .is_some_and(|y| me.as_deref() == Some(y.recipient.as_str()));
                let zappable = *zap_cache.entry(n.pubkey.clone()).or_insert_with(|| self.zap_address(n.pubkey.clone()).is_some());
                // kind 6: the original note, looked up by its e tag (fetched from
                // relays like any target). The repost's own content is never used:
                // a copied note would stay visible after its author deleted it.
                let reposted = if n.kind == 6 || n.kind == 16 {
                    let orig = target
                        .as_ref()
                        .and_then(|t| self.store.feed(&serde_json::json!({"ids": [t]}), 1, None).ok()?.into_iter().next())
                        // never from the repost's content: a copy would outlive the author's deletion
                        .filter(|o| !self.is_deleted(&o.id, &o.pubkey));
                    // any kind: looked up by id only, shown with its content
                    orig.and_then(|o| self.feed_rows_any(vec![o]).into_iter().next()).map(|r| RepostedNote {
                        id: r.id,
                        pubkey: r.pubkey,
                        author: r.author,
                        picture: r.picture,
                        created_at: r.created_at,
                        segments: r.segments,
                        client: r.client,
                        zappable: r.zappable,
                        reply_to_content: r.target_content,
                    })
                } else {
                    None
                };
                FeedRow {
                    card_ready: false,
                    embeds_ready: 0,
                    reactions: vec![],
                    reposted,
                    zappable,
                    is_yo,
                    emoji_url,
                    segments,
                    author: self.name_of(&n.pubkey),
                    picture: self.picture_of(&n.pubkey),
                    mine: me.as_deref() == Some(n.pubkey.as_str()),
                    id: n.id,
                    pubkey: n.pubkey,
                    created_at: n.created_at,
                    kind: n.kind,
                    content: if n.kind == 6 || n.kind == 16 { String::new() } else { n.content },
                    client: client_of(&n.tags),
                    target,
                    target_content,
                }
            })
            .collect::<Vec<FeedRow>>()
            .into_iter()
            .inspect(|r| {
                self.prefetch_links(&r.segments);
                if let Some(o) = &r.reposted {
                    self.prefetch_links(&o.segments);
                }
            })
            .collect::<Vec<FeedRow>>()
            .pipe_reactions(self, feed)
            .into_iter()
            .map(|mut r| {
                r.card_ready = self.card_ready(&r.segments) || r.reposted.as_ref().is_some_and(|o| self.card_ready(&o.segments));
                r.embeds_ready = self.embeds_ready(&r.segments) + r.reposted.as_ref().map(|o| self.embeds_ready(&o.segments)).unwrap_or(0);
                r
            })
            .collect()
    }

    /// Add the cluster tag (when on), sign, store locally and publish.
    /// Add the cluster tag (when on), sign, store locally and publish.
    /// With a remote signer this returns at once (empty list) and finishes in
    /// the background when the user approves in the signer app.
    fn finish_plain(&self, b: EventBuilder, tags: Vec<Tag>, signer: &Signer) -> Result<Vec<String>, NosnyaError> {
        self.sign_and_publish(b.tags(tags), signer)
    }

    /// NIP-92 `imeta` tags for media we uploaded that appear in `content`.
    fn imeta_tags(&self, content: &str) -> Vec<Tag> {
        let media = self.media.lock().unwrap();
        media
            .values()
            .filter(|b| content.contains(&b.url))
            .filter_map(|b| {
                // some servers report "video/mp4; codecs=..." : NIP-92 wants the bare type
                let m = b.mime.split(';').next().unwrap_or(&b.mime).trim();
                Tag::parse(["imeta", format!("url {}", b.url).as_str(), format!("m {m}").as_str(), format!("x {}", b.sha256).as_str(), format!("size {}", b.size).as_str()]).ok()
            })
            .collect()
    }

    fn finish(&self, b: EventBuilder, mut tags: Vec<Tag>, signer: &Signer) -> Result<Vec<String>, NosnyaError> {
        let (on, name) = {
            let c = self.cluster.lock().unwrap();
            (c.enabled, c.name.clone())
        };
        if on {
            tags.push(Tag::parse([cluster::CLUSTER_TAG, name.as_str()])?);
        }
        if self.send_client_tag.load(std::sync::atomic::Ordering::Acquire) {
            tags.push(Tag::parse(["client", CLIENT_NAME])?);
        }
        self.sign_and_publish(b.tags(tags), signer)
    }

    fn sign_and_publish(&self, b: EventBuilder, signer: &Signer) -> Result<Vec<String>, NosnyaError> {
        match signer {
            Signer::ReadOnly(_) => Err(NosnyaError::Msg("閲覧専用のため投稿できません".into())),
            Signer::Local(keys) => {
                let ev = b.finalize(keys)?;
                let json = ev.as_json();
                self.store.ingest_own_event(&json)?;
                Ok(self.pool.publish_signed(&ev, &json))
            }
            Signer::Remote(r) => {
                let unsigned = b.finalize_unsigned(r.user_pubkey());
                let r = r.clone();
                let store = self.store.clone();
                let pool = self.pool.clone();
                self.signing_arc.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                let me_err = self.sign_error_handle();
                let counter = self.signing_handle();
                self.rt.spawn(async move {
                    match r.sign(unsigned).await {
                        Ok(ev) => {
                            let json = ev.as_json();
                            let _ = store.ingest_own_event(&json);
                            pool.publish_signed(&ev, &json);
                            *me_err.lock().unwrap() = None;
                        }
                        Err(e) => *me_err.lock().unwrap() = Some(e),
                    }
                    counter.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                });
                Ok(vec![])
            }
        }
    }

    /// Sign right away (waits for a remote signer) and publish; returns the event id.
    fn sign_publish_now(&self, b: EventBuilder, signer: &Signer) -> Result<String, NosnyaError> {
        let ev = match signer {
            Signer::ReadOnly(_) => return Err(NosnyaError::Msg("閲覧専用のため投稿できません".into())),
            Signer::Local(keys) => b.finalize(keys)?,
            Signer::Remote(r) => {
                let unsigned = b.finalize_unsigned(r.user_pubkey());
                let r = r.clone();
                self.rt.block_on(async move { r.sign(unsigned).await }).map_err(NosnyaError::Msg)?
            }
        };
        let json = ev.as_json();
        self.store.ingest_own_event(&json)?;
        self.pool.publish_signed(&ev, &json);
        Ok(ev.id.to_hex())
    }

    fn sign_error_handle(&self) -> Arc<Mutex<Option<String>>> {
        self.sign_error_arc.clone()
    }

    fn signing_handle(&self) -> Arc<std::sync::atomic::AtomicUsize> {
        self.signing_arc.clone()
    }

    fn use_remote(&self, s: crate::nip46::RemoteSigner) -> String {
        let session = serde_json::to_string(&s.session()).unwrap_or_default();
        self.set_mute_session(Some(Signer::Remote(Arc::new(s))));
        self.subscribe_me();
        session
    }

    fn to_rows(&self, rows: Vec<crate::store::ChannelMessage>) -> Vec<Message42> {
        self.fetch_profiles(rows.iter().map(|n| n.pubkey.as_str()));
        let me = self.my_pubkey();
        let ids: Vec<String> = rows.iter().map(|m| m.id.clone()).collect();
        // reactions for the whole page in one query (shared counting)
        let mut by_target = self.reaction_counts(&ids);
        let mut zap_cache: HashMap<String, bool> = HashMap::new();
        let mutes = self.mutes();
        // NIP-09: deletions by the authors of this page, in one query
        let deleted: std::collections::HashSet<String> = {
            let authors: Vec<&str> = rows.iter().map(|m| m.pubkey.as_str()).collect::<std::collections::HashSet<_>>().into_iter().collect();
            let ids: Vec<&str> = rows.iter().map(|m| m.id.as_str()).collect();
            let mut d = std::collections::HashSet::new();
            if !ids.is_empty() {
                for n in self.store.feed(&serde_json::json!({"kinds": [5], "authors": authors, "#e": ids}), 1000, None).unwrap_or_default() {
                    for t in n.tags.iter().filter(|t| t.first().map(String::as_str) == Some("e")) {
                        if let Some(id) = t.get(1) {
                            // only the author's own deletion counts
                            if rows.iter().any(|m| &m.id == id && m.pubkey == n.pubkey) {
                                d.insert(id.clone());
                            }
                        }
                    }
                }
            }
            d
        };
        rows.into_iter()
            .filter(|m| !deleted.contains(&m.id))
            .filter(|m| !mutes.hides(&m.pubkey, &m.content))
            .map(|m| {
                let zappable = *zap_cache.entry(m.pubkey.clone()).or_insert_with(|| self.zap_address(m.pubkey.clone()).is_some());
                let mut segments = crate::content::parse(&m.content, &m.tags);
                for s in segments.iter_mut() {
                    if let crate::content::Segment::Mention { pubkey, label } = s {
                        *label = self.name_of(pubkey);
                    }
                }
                let reply_preview = m.reply_to.as_ref().and_then(|r| {
                    let n = self.store.feed(&serde_json::json!({"ids": [r]}), 1, None).ok()?.into_iter().next()?;
                    Some(format!("{}: {}", self.name_of(&n.pubkey), n.content.lines().next().unwrap_or("").chars().take(80).collect::<String>()))
                });
                let reactions = by_target.remove(&m.id).unwrap_or_default();
                Message42 {
                    zappable,
                    author: self.name_of(&m.pubkey),
                    picture: self.picture_of(&m.pubkey),
                    mine: me.as_deref() == Some(m.pubkey.as_str()),
                    id: m.id,
                    pubkey: m.pubkey,
                    created_at: m.created_at,
                    content: m.content,
                    segments,
                    reply_to: m.reply_to,
                    reply_preview,
                    reactions,
                    client: client_of(&m.tags),
                }
            })
            .collect::<Vec<Message42>>()
            .into_iter()
            .inspect(|m| self.prefetch_links(&m.segments))
            .collect()
    }

    /// Every relay in our NIP-65 list (people list many relays for a reason):
    /// write relays first, then read-only ones, de-duplicated.
    fn nip65_relays(&self) -> Option<Vec<String>> {
        let me = self.my_pubkey()?;
        let list = self.store.relay_list(&me)?;
        let mut out: Vec<String> = vec![];
        for (u, _, w) in &list {
            if *w && !out.contains(u) {
                out.push(u.clone());
            }
        }
        for (u, r, _) in &list {
            if *r && !out.contains(u) {
                out.push(u.clone());
            }
        }
        Some(out)
    }

    fn fallback_relays(&self) -> Vec<String> {
        self.fallback.lock().unwrap().clone()
    }

    fn picture_of(&self, pubkey: &str) -> Option<String> {
        if let Some(p) = self.pictures.lock().unwrap().get(pubkey) {
            return p.clone();
        }
        let p = self.store.picture(pubkey);
        if p.is_some() {
            let mut c = self.pictures.lock().unwrap();
            if c.len() >= CACHE_MAX {
                c.clear();
            }
            c.insert(pubkey.to_string(), p.clone());
        }
        p
    }

    fn channel_meta(&self, id: &str) -> Option<crate::store::ChannelInfo> {
        if let Some(m) = self.chan_meta.lock().unwrap().get(id) {
            return m.clone();
        }
        let m = self.store.channel_info(id).ok().flatten();
        let mut c = self.chan_meta.lock().unwrap();
        if c.len() >= CACHE_MAX {
            c.clear();
        }
        c.insert(id.to_string(), m.clone());
        m
    }

    fn name_of(&self, pubkey: &str) -> String {
        if let Some(n) = self.names.lock().unwrap().get(pubkey) {
            return n.clone();
        }
        match self.store.display_name(pubkey) {
            Some(n) => {
                let mut c = self.names.lock().unwrap();
                if c.len() >= CACHE_MAX {
                    c.clear();
                }
                c.insert(pubkey.to_string(), n.clone());
                n
            }
            None => PublicKey::from_hex(pubkey)
                .ok()
                .and_then(|p| p.to_bech32().ok())
                .map(|s| format!("{}…{}", &s[..10], &s[s.len() - 4..]))
                .unwrap_or_else(|| pubkey.chars().take(8).collect()),
        }
    }

    /// Reactions to the newest messages of a channel (kind 7 #e).
    fn fetch_reactions_for(&self, channel_id: &str) {
        let ids: Vec<String> = self.store.channel_messages(channel_id, 200, None).unwrap_or_default().into_iter().map(|m| m.id).collect();
        for chunk in ids.chunks(150) {
            self.pool.request_once("rx", &[self.with_since(serde_json::json!({"kinds": [7], "#e": chunk}))]);
        }
    }

    /// Ask relays for profiles (kind 0) of these authors that we do not have.
    fn fetch_profiles<'a>(&self, pubkeys: impl IntoIterator<Item = &'a str>) {
        let mut want: Vec<String> = vec![];
        {
            let mut asked = self.asked_profiles.lock().unwrap();
            if asked.len() > 20_000 {
                asked.clear();
            }
            for p in pubkeys {
                if p.len() == 64 && !asked.contains(p) && self.store.display_name(p).is_none() {
                    asked.insert(p.to_string());
                    want.push(p.to_string());
                }
            }
        }
        for chunk in want.chunks(200) {
            self.pool.request_once("prof", &[serde_json::json!({"kinds": [0], "authors": chunk}).to_string()]);
        }
    }

    /// Ask relays for channel metadata and profiles we do not have yet.
    fn fetch_missing_meta(&self) {
        let list = self.index.lock().unwrap().page(0, 300);
        let mut ids = vec![];
        let mut authors = std::collections::BTreeSet::new();
        for s in list.iter().take(300) {
            if self.channel_meta(&s.id).is_none() {
                ids.push(s.id.clone());
            }
            if !s.last_pubkey.is_empty() && self.store.display_name(&s.last_pubkey).is_none() {
                authors.insert(s.last_pubkey.clone());
            }
        }
        for s in list.iter().take(30) {
            for m in self.store.channel_messages(&s.id, 50, None).unwrap_or_default() {
                if !self.names.lock().unwrap().contains_key(&m.pubkey) && self.store.display_name(&m.pubkey).is_none() {
                    authors.insert(m.pubkey);
                }
            }
        }
        self.names.lock().unwrap().clear();
        self.pictures.lock().unwrap().clear();
        self.chan_meta.lock().unwrap().clear();
        // only what we have not asked for yet (the relays answered before, or do not have it)
        {
            let mut asked = self.asked_notes.lock().unwrap();
            ids.retain(|id| asked.insert(format!("meta:{id}")));
        }
        let authors: Vec<String> = {
            let mut asked = self.asked_profiles.lock().unwrap();
            authors.into_iter().filter(|a| asked.insert(a.clone())).take(300).collect()
        };
        let mut filters = vec![];
        if !ids.is_empty() {
            filters.push(serde_json::json!({"ids": ids}).to_string());
            filters.push(serde_json::json!({"kinds": [41], "#e": ids}).to_string());
        }
        if !authors.is_empty() {
            filters.push(serde_json::json!({"kinds": [0], "authors": authors}).to_string());
        }
        if !filters.is_empty() {
            self.pool.request_once("meta", &filters);
        }
    }

    async fn refresh_cluster_inner(self: Arc<Self>) {
        let (enabled, name, seed, n) = {
            let c = self.cluster.lock().unwrap();
            (c.enabled, c.name.clone(), c.seed.clone(), c.n)
        };
        let fallback = self.fallback_relays();
        if !enabled {
            // cluster off: the user's own NIP-65 relays, else the defaults
            let (relays, status) = match self.nip65_relays() {
                Some(r) if !r.is_empty() => {
                    let n = r.len();
                    (r, format!("クラスタはオフ。あなたのリレーリスト（NIP-65）の {n} 台を使用"))
                }
                _ if self.my_pubkey().is_some() => (fallback, "クラスタはオフ。リレーリスト（NIP-65）が見つからないため、既定のリレーを使用".to_string()),
                _ => (fallback, "クラスタはオフ。既定のリレーを使用".to_string()),
            };
            self.pool.set_relays(&relays);
            let mut c = self.cluster.lock().unwrap();
            c.using_cluster = false;
            c.active.clear();
            c.status = status;
            return;
        }
        let mut collected = Collected::default();
        // ask the seed and the relays we already use; any of them may carry the reports
        let mut sources = vec![seed.clone()];
        sources.extend(self.pool.urls());
        sources.dedup();
        for s in &sources {
            let _ = discovery::fetch_reports(s, Some(&name), &mut collected).await;
        }
        let mut nip11 = std::mem::take(&mut self.cluster.lock().unwrap().nip11);
        let (reports, nip11) = tokio::task::spawn_blocking(move || {
            let r = discovery::verified(&collected, &mut nip11);
            (r, nip11, collected.frequency)
        })
        .await
        .map(|(r, n, f)| ((r, f), n))
        .unwrap_or_default();
        let (reports, frequency) = reports;
        let now = Timestamp::now().as_secs();
        let by_url: HashMap<String, cluster::Report> = cluster::latest_per_relay(&reports).into_iter().filter_map(|r| Some((r.url.clone()?, r.clone()))).collect();
        let seed_norm = cluster::normalize_relay_url(&seed).unwrap_or(seed.clone());
        let members = cluster::cluster_members(&name, &by_url, &seed_norm);
        let member_reports: Vec<cluster::Report> = members.iter().filter_map(|u| by_url.get(u).cloned()).collect();
        let q = Query { use_: "social", country: Some("JP"), now, frequency: &frequency };
        let ranked = cluster::rank_by_load(&member_reports, CONTEXT_ID, &q);
        let current = self.cluster.lock().unwrap().active.clone();
        let chosen = cluster::reselect(&ranked, &current, n);

        let mut rows = vec![];
        for r in &member_reports {
            let url = r.url.clone().unwrap_or_default();
            let ex = cluster::exclusion(r, &q);
            let (role, note) = if chosen.contains(&url) {
                ("active", format!("load {}", r.load.unwrap_or(0)))
            } else if let Some(e) = ex {
                let why = match e {
                    cluster::Exclusion::Busy => "混雑",
                    cluster::Exclusion::Stale => "申告が古い",
                    cluster::Exclusion::NoLoad => "load なし",
                    cluster::Exclusion::RefusesUse => "social を受けない",
                    cluster::Exclusion::Country => "国の制限",
                };
                (if e == cluster::Exclusion::Busy { "busy" } else { "excluded" }, why.to_string())
            } else {
                ("standby", format!("load {}", r.load.unwrap_or(0)))
            };
            rows.push(RelayRow { url, state: "disconnected".into(), connect_ms: None, load: r.load, role: role.into(), note });
        }
        rows.sort_by_key(|r| (match r.role.as_str() { "active" => 0, "standby" => 1, "busy" => 2, _ => 3 }, r.load.unwrap_or(255)));

        let using = !chosen.is_empty();
        self.pool.set_relays(if using { &chosen } else { &fallback });
        let mut c = self.cluster.lock().unwrap();
        c.nip11 = nip11;
        c.active = chosen;
        c.rows = rows;
        c.using_cluster = using;
        c.status = if using {
            format!("{} のメンバー {} 台から {} 台を使用", name, members.len(), c.active.len())
        } else if reports.is_empty() {
            format!("{name} の申告が見つからないため、既定のリレーを使用")
        } else {
            format!("{name} の相互 peer がまだないため、既定のリレーを使用")
        };
    }
}

#[cfg(test)]
mod birthday_tests {
    use super::format_birthday;
    use serde_json::json;

    #[test]
    fn formats() {
        assert_eq!(format_birthday(&json!({"month": 8, "day": 25})).unwrap().2, "8月25日");
        assert_eq!(format_birthday(&json!({"year": 1990, "month": 8, "day": 25})).unwrap().2, "1990年8月25日");
        assert_eq!(format_birthday(&json!({"month": "12", "day": "9"})).unwrap().2, "12月9日");
        assert_eq!(format_birthday(&json!({"year": 2000})).unwrap().2, "2000年");
        assert!(format_birthday(&json!({"day": 3})).is_none());
        assert!(format_birthday(&json!({"month": 13, "day": 40})).is_none());
        assert!(format_birthday(&json!("1990-08-25")).is_none());
    }
}

#[cfg(test)]
mod link_tests {
    use super::has_web_link;

    #[test]
    fn links() {
        assert!(has_web_link("claim now https://airdrop.example/x"));
        assert!(has_web_link("go to free-airdrop.xyz/claim"));
        assert!(has_web_link("visit nostr-gift.com"));
        assert!(!has_web_link("おはよう"));
        assert!(!has_web_link("nostr:npub1abc を見て"));
        assert!(!has_web_link("ver 1.2.3 です"));
        assert!(!has_web_link("kojira@example.com"));
    }
}

// ---- drawings (spec: docs/spec/drawing.html) ----

pub const KIND_DRAWING: u16 = 31892;

/// curator / user labels per channel, shared with readers
type LabelsByChannel = std::sync::Arc<HashMap<String, crate::curation::ChannelLabels>>;
pub const KIND_DRAW_COLLAB: u16 = 31893;

/// One drawing for the gallery.
#[derive(uniffi::Record, Clone, PartialEq)]
pub struct DrawingRow {
    pub id: String,
    pub pubkey: String,
    pub author: String,
    pub picture: Option<String>,
    pub identifier: String,
    pub created_at: u64,
    pub title: String,
    pub summary: String,
    /// the encoded drawing ("nd:…"); decode with draw_decode
    pub content: String,
    /// "follows" | "anyone" | "none"
    pub collab: String,
    /// naddr for links
    pub naddr: String,
    /// "31892:<pubkey>:<d>" of this drawing
    pub address: String,
    /// address of the first drawing of the family ("" when this is it)
    pub root: String,
    /// address of the drawing this one was added onto ("" when none)
    pub parent: String,
}

/// One drawing in a family tree (collab), parents before children.
#[derive(uniffi::Record, Clone, PartialEq)]
pub struct DrawNode {
    pub row: DrawingRow,
    pub depth: u32,
    /// number of direct additions shown under this one
    pub children: u32,
    /// part of a branch hidden because its author is muted
    pub hidden: bool,
}

/// What the composer sends when posting a drawing.
#[derive(uniffi::Record, Clone)]
pub struct DrawPost {
    /// d tag; reuse to replace an earlier version of the same drawing
    pub identifier: String,
    pub title: String,
    pub summary: String,
    pub hashtags: Vec<String>,
    /// "follows" | "anyone" | "none"
    pub collab: String,
    /// encoded drawing (draw_encode)
    pub content: String,
    pub width: u32,
    pub height: u32,
    pub layers: u32,
    pub pixel: bool,
    /// uploaded thumbnail / timeline image URL (WebP), may be empty
    pub image_url: String,
    /// when adding onto someone's drawing: its address ("31892:<pubkey>:<d>");
    /// content then holds only the new layers
    pub parent: String,
    /// also post a kind 1 note with the image and an naddr link
    pub timeline: bool,
}

impl Engine {
    fn request_drawing(&self, address: &str) {
        if let Some((pk, d)) = split_draw_address(address) {
            let f = serde_json::json!({"kinds": [KIND_DRAWING, KIND_DRAW_COLLAB], "authors": [pk], "#d": [d]});
            self.pool.request_once("drawing", &[f.to_string()]);
        }
    }

    fn drawing_row(&self, n: crate::store::FeedNote) -> Option<DrawingRow> {
        if !n.content.starts_with(crate::draw::PREFIX) || n.content.len() > crate::draw::MAX_CONTENT + 64 {
            return None;
        }
        let d = tag_value(&n.tags, "d").unwrap_or_default();
        let (root, parent) = draw_links(&n.tags);
        let address = format!("{KIND_DRAWING}:{}:{d}", n.pubkey);
        // the family's setting (an addition follows its root)
        let collab = self.collab_of(if root.is_empty() { &address } else { &root }).0;
        let naddr = PublicKey::parse(&n.pubkey)
            .ok()
            .and_then(|pk| {
                let c = Coordinate::new(Kind::Custom(KIND_DRAWING), pk).identifier(d.clone());
                let relays: Vec<RelayUrl> = self.store.seen_on(&n.id).into_iter().filter_map(|u| RelayUrl::parse(&u).ok()).take(2).collect();
                Nip19Coordinate::new(c, relays).to_bech32().ok()
            })
            .unwrap_or_default();
        Some(DrawingRow {
            author: self.name_of(&n.pubkey),
            picture: self.picture_of(&n.pubkey),
            title: tag_value(&n.tags, "title").unwrap_or_default().chars().take(80).collect(),
            summary: tag_value(&n.tags, "summary").unwrap_or_default().chars().take(280).collect(),
            id: n.id,
            pubkey: n.pubkey,
            identifier: d,
            created_at: n.created_at,
            content: n.content,
            collab,
            naddr,
            address,
            root,
            parent,
        })
    }

    /// Newest drawing at an address ("31892:<pubkey>:<d>"), unless deleted.
    fn drawing_at(&self, address: &str) -> Option<DrawingRow> {
        let (pk, d) = split_draw_address(address)?;
        let f = serde_json::json!({"kinds": [KIND_DRAWING], "authors": [pk], "#d": [d]});
        let n = self.store.feed(&f, 1, None).ok()?.into_iter().last()?;
        if self.is_deleted(&n.id, &n.pubkey) {
            return None;
        }
        self.drawing_row(n)
    }

    /// The family's collab setting (by the root's author): (value, created_at).
    fn collab_of(&self, root: &str) -> (String, u64) {
        let Some((pk, d)) = split_draw_address(root) else { return ("none".into(), 0) };
        self.store
            .feed(&serde_json::json!({"kinds": [KIND_DRAW_COLLAB], "authors": [pk], "#d": [d]}), 1, None)
            .ok()
            .and_then(|v| v.into_iter().last())
            .and_then(|c| tag_value(&c.tags, "collab").filter(|v| ["follows", "anyone", "none"].contains(&v.as_str())).map(|v| (v, c.created_at)))
            .unwrap_or_else(|| ("none".into(), 0))
    }

    /// Settings over time for a family: [(from, value)], oldest first. The
    /// 31893 event carries earlier settings as `["history", value, from]`.
    fn collab_history(&self, root: &str) -> Vec<(u64, String)> {
        let Some((pk, d)) = split_draw_address(root) else { return vec![] };
        let Some(c) = self
            .store
            .feed(&serde_json::json!({"kinds": [KIND_DRAW_COLLAB], "authors": [pk], "#d": [d]}), 1, None)
            .ok()
            .and_then(|v| v.into_iter().last())
        else {
            return vec![];
        };
        let ok = |v: &str| ["follows", "anyone", "none"].contains(&v);
        let mut h: Vec<(u64, String)> = c
            .tags
            .iter()
            .filter(|t| t.first().map(String::as_str) == Some("history") && t.len() >= 3 && ok(&t[1]))
            .filter_map(|t| Some((t[2].parse::<u64>().ok()?, t[1].clone())))
            .filter(|(at, _)| *at < c.created_at)
            .collect();
        if let Some(v) = tag_value(&c.tags, "collab").filter(|v| ok(v)) {
            h.push((c.created_at, v));
        }
        h.sort_by_key(|x| x.0);
        h.dedup_by_key(|x| x.0);
        h
    }

    fn permits(&self, setting: &str, root_pk: &str, who: &str) -> bool {
        root_pk == who
            || match setting {
                "anyone" => true,
                "follows" => self.store.follows(root_pk).iter().any(|p| p == who),
                _ => false,
            }
    }

    /// Tags of a 31893 setting event: the new value plus the earlier settings
    /// (kept so additions are judged by the setting of their time; at most 50).
    fn collab_tags(&self, address: &str, d: &str, collab: &str) -> Vec<Tag> {
        let mut t = vec![vec!["d".to_string(), d.to_string()], vec!["a".to_string(), address.to_string()], vec!["collab".to_string(), collab.to_string()]];
        let hist = self.collab_history(address);
        for (from, v) in hist.iter().rev().take(50).rev() {
            t.push(vec!["history".to_string(), v.clone(), from.to_string()]);
        }
        t.into_iter().filter_map(|x| Tag::parse(x).ok()).collect()
    }

    /// Whether `who` may add onto drawings of the family rooted at `root` now.
    fn may_add(&self, root: &str, who: &str) -> bool {
        let Some((root_pk, _)) = split_draw_address(root) else { return false };
        self.permits(&self.collab_of(root).0, &root_pk, who)
    }

    /// Spec 6-1: an addition is shown when the setting in force when it was
    /// made allowed its author (so turning collab off later keeps what was
    /// already drawn, and nothing that was never allowed gets in).
    fn addition_allowed(&self, r: &DrawingRow) -> bool {
        if r.parent.is_empty() || r.root.is_empty() {
            return r.parent.is_empty();
        }
        let Some((root_pk, _)) = split_draw_address(&r.root) else { return false };
        let history = self.collab_history(&r.root);
        // the setting from the newest change at or before the addition; the first
        // setting also covers additions stamped slightly earlier (clock skew)
        let at = history.iter().rev().find(|(from, _)| *from <= r.created_at).or(history.first());
        at.is_some_and(|(_, v)| self.permits(v, &root_pk, &r.pubkey))
    }
}

/// ("root", "reply") addresses from a drawing's `a` tags
fn draw_links(tags: &[Vec<String>]) -> (String, String) {
    let mut root = String::new();
    let mut parent = String::new();
    for t in tags.iter().filter(|t| t.first().map(String::as_str) == Some("a") && t.len() >= 2) {
        if split_draw_address(&t[1]).is_none() {
            continue;
        }
        match t.get(3).map(String::as_str) {
            Some("root") => root = t[1].clone(),
            Some("reply") => parent = t[1].clone(),
            _ => {}
        }
    }
    // a direct addition to the root may name it only once
    if parent.is_empty() && !root.is_empty() {
        parent = root.clone();
    }
    (root, parent)
}

/// "31892:<64 hex>:<d>" -> (pubkey, d)
fn split_draw_address(a: &str) -> Option<(String, String)> {
    let mut it = a.splitn(3, ':');
    let (k, pk, d) = (it.next()?, it.next()?, it.next()?);
    if k != KIND_DRAWING.to_string() || pk.len() != 64 || !pk.bytes().all(|b| b.is_ascii_hexdigit()) || d.is_empty() {
        return None;
    }
    Some((pk.to_lowercase(), d.to_string()))
}

#[uniffi::export]
impl Engine {
    /// Publish a drawing: the drawing (31892), its collab setting (31893) and,
    /// when asked, a timeline note with the image and a link. Returns the naddr.
    pub fn post_drawing(&self, p: DrawPost) -> Result<String, NosnyaError> {
        let signer = self.keys.lock().unwrap().clone().ok_or_else(|| NosnyaError::Msg("鍵を設定してください".into()))?;
        if !p.content.starts_with(crate::draw::PREFIX) || p.content.len() > crate::draw::MAX_CONTENT {
            return Err(NosnyaError::Msg("絵のデータが正しくないか、大きすぎます".into()));
        }
        if crate::draw::decode_content(&p.content).is_none() {
            return Err(NosnyaError::Msg("絵のデータを読めません".into()));
        }
        let me = self.my_pubkey().ok_or_else(|| NosnyaError::Msg("鍵を設定してください".into()))?;
        let collab = if ["follows", "anyone", "none"].contains(&p.collab.as_str()) { p.collab.clone() } else { "follows".into() };
        let d = p.identifier.trim().to_string();
        if d.is_empty() || d.len() > 64 {
            return Err(NosnyaError::Msg("絵の id が正しくありません".into()));
        }
        let alt = if p.pixel { "のすにゃのお絵描き（ドット絵）" } else { "のすにゃのお絵描き" };
        let mut tags: Vec<Vec<String>> = vec![
            vec!["d".into(), d.clone()],
            vec!["alt".into(), if p.parent.trim().is_empty() { alt.into() } else { "のすにゃのお絵描き（描き足し）".into() }],
            vec!["size".into(), p.width.to_string(), p.height.to_string()],
            vec!["layers".into(), p.layers.to_string()],
        ];
        if !p.title.trim().is_empty() {
            tags.push(vec!["title".into(), p.title.trim().chars().take(80).collect()]);
        }
        if !p.summary.trim().is_empty() {
            tags.push(vec!["summary".into(), p.summary.trim().chars().take(280).collect()]);
        }
        if p.pixel {
            tags.push(vec!["t".into(), "pixelart".into()]);
        }
        for h in p.hashtags.iter().map(|h| h.trim().trim_start_matches('#').to_lowercase()).filter(|h| !h.is_empty()).take(10) {
            tags.push(vec!["t".into(), h]);
        }
        if !p.image_url.is_empty() {
            tags.push(vec!["image".into(), p.image_url.clone()]);
        }
        let parent = p.parent.trim().to_string();
        if !parent.is_empty() {
            let prow = self.drawing_at(&parent).ok_or_else(|| NosnyaError::Msg("元の絵が見つかりません".into()))?;
            let root = if prow.root.is_empty() { parent.clone() } else { prow.root.clone() };
            if !self.may_add(&root, &me) {
                return Err(NosnyaError::Msg("この絵には描き足せません（作者の設定）".into()));
            }
            let (root_pk, _) = split_draw_address(&root).unwrap_or_default();
            let relay = self.hint_relay(&prow.id);
            tags.push(vec!["a".into(), root.clone(), relay.clone(), "root".into()]);
            if root != parent {
                tags.push(vec!["a".into(), parent.clone(), relay, "reply".into()]);
            }
            tags.push(vec!["p".into(), root_pk.clone()]);
            if prow.pubkey != root_pk {
                tags.push(vec!["p".into(), prow.pubkey.clone()]);
            }
        }
        let tags: Vec<Tag> = tags.into_iter().filter_map(|t| Tag::parse(t).ok()).collect();
        let at = self.next_replaceable_at(KIND_DRAWING as u32);
        let mut builder_tags = tags.clone();
        builder_tags.extend(self.imeta_tags(&p.image_url));
        self.finish(EventBuilder::new(Kind::Custom(KIND_DRAWING), p.content.clone()).custom_created_at(at), builder_tags, &signer)?;
        let address = format!("{KIND_DRAWING}:{me}:{d}");
        let ctags = self.collab_tags(&address, &d, &collab);
        if parent.is_empty() {
            let cat = self.next_replaceable_at(KIND_DRAW_COLLAB as u32);
            self.finish_plain(EventBuilder::new(Kind::Custom(KIND_DRAW_COLLAB), "").custom_created_at(cat), ctags, &signer)?;
        }

        let pk = PublicKey::parse(&me).map_err(|e| NosnyaError::Msg(e.to_string()))?;
        let relays: Vec<RelayUrl> = self.pool.urls().into_iter().filter_map(|u| RelayUrl::parse(&u).ok()).take(2).collect();
        let naddr = Nip19Coordinate::new(Coordinate::new(Kind::Custom(KIND_DRAWING), pk).identifier(d), relays)
            .to_bech32()
            .map_err(|e| NosnyaError::Msg(e.to_string()))?;
        if p.timeline {
            let mut text = String::new();
            let words = if !p.summary.trim().is_empty() { p.summary.trim() } else { p.title.trim() };
            if !words.is_empty() {
                text.push_str(words);
                text.push('\n');
            }
            if !p.image_url.is_empty() {
                text.push_str(&p.image_url);
                text.push('\n');
            }
            text.push_str(&format!("nostr:{naddr}"));
            self.post_note(text, None)?;
        }
        Ok(naddr)
    }

    /// Gallery: "new" (everyone), "collab" (open to me), "mine". Newest first.
    pub fn drawings(&self, section: String, limit: u32) -> Vec<DrawingRow> {
        let me = self.my_pubkey();
        let mut f = serde_json::json!({"kinds": [KIND_DRAWING]});
        if section == "mine" {
            let Some(me) = me.as_ref() else { return vec![] };
            f["authors"] = serde_json::json!([me]);
        }
        let mutes = self.mutes();
        let mut rows: Vec<DrawingRow> = self
            .store
            .feed(&f, (limit * 3).min(600), None)
            .unwrap_or_default()
            .into_iter()
            .rev()
            .filter(|n| !mutes.hides(&n.pubkey, ""))
            .filter(|n| !self.is_deleted(&n.id, &n.pubkey))
            .filter_map(|n| self.drawing_row(n))
            .filter(|r| self.addition_allowed(r))
            .filter(|r| match section.as_str() {
                "collab" => {
                    let root = if r.root.is_empty() { r.address.clone() } else { r.root.clone() };
                    me.as_ref().is_some_and(|m| *m != r.pubkey && self.may_add(&root, m))
                }
                _ => true,
            })
            .collect();
        rows.truncate(limit as usize);
        self.fetch_profiles(rows.iter().map(|r| r.pubkey.as_str()));
        rows
    }

    /// Change token for one family (additions arriving, settings changing).
    pub fn drawing_family_version(&self, address: String) -> String {
        let root = self.drawing_at(&address).map(|r| if r.root.is_empty() { r.address } else { r.root }).unwrap_or(address);
        let n = self.store.feed(&serde_json::json!({"kinds": [KIND_DRAWING], "#a": [root]}), 2000, None).map(|v| v.len()).unwrap_or(0);
        format!("{n}:{}:{}", self.drawings_version(), self.cat_gen.load(std::sync::atomic::Ordering::Acquire))
    }

    /// Subscribe drawings and their collab settings on the relays.
    pub fn open_drawings(&self) {
        let f = serde_json::json!({"kinds": [KIND_DRAWING], "limit": 200});
        let c = serde_json::json!({"kinds": [KIND_DRAW_COLLAB], "limit": 400});
        let filters = vec![self.with_since(f), self.with_since(c)];
        self.pool.subscribe("drawings", &filters);
        if let Some(me) = self.my_pubkey() {
            let mine = serde_json::json!({"kinds": [KIND_DRAWING, KIND_DRAW_COLLAB, 5], "authors": [me], "limit": 200});
            self.pool.request_once("drawings-mine", &[mine.to_string()]);
        }
    }

    pub fn close_drawings(&self) {
        self.pool.unsubscribe("drawings");
    }

    /// Change token for the gallery.
    pub fn drawings_version(&self) -> String {
        let head = self.store.feed(&serde_json::json!({"kinds": [KIND_DRAWING, KIND_DRAW_COLLAB]}), 50, None).unwrap_or_default();
        format!("{}:{}:{}", head.last().map(|n| n.created_at).unwrap_or(0), head.len(), self.meta_gen.load(std::sync::atomic::Ordering::Acquire))
    }

    /// One drawing by address (for naddr links); fetched when missing.
    pub fn drawing(&self, pubkey: String, identifier: String) -> Option<DrawingRow> {
        let f = serde_json::json!({"kinds": [KIND_DRAWING], "authors": [pubkey], "#d": [identifier]});
        if let Some(n) = self.store.feed(&f, 1, None).ok().and_then(|v| v.into_iter().last()) {
            if self.is_deleted(&n.id, &n.pubkey) {
                return None;
            }
            return self.drawing_row(n).filter(|r| self.addition_allowed(r));
        }
        let c = serde_json::json!({"kinds": [KIND_DRAW_COLLAB], "authors": [pubkey], "#d": [identifier]});
        self.pool.request_once("drawing", &[f.to_string(), c.to_string()]);
        None
    }

    /// Change who may add onto my drawing (root drawings only). Additions made
    /// while it was allowed stay visible.
    pub fn set_drawing_collab(&self, identifier: String, collab: String) -> Result<(), NosnyaError> {
        let signer = self.keys.lock().unwrap().clone().ok_or_else(|| NosnyaError::Msg("鍵を設定してください".into()))?;
        let me = self.my_pubkey().ok_or_else(|| NosnyaError::Msg("鍵を設定してください".into()))?;
        if !["follows", "anyone", "none"].contains(&collab.as_str()) {
            return Err(NosnyaError::Msg("設定が正しくありません".into()));
        }
        let address = format!("{KIND_DRAWING}:{me}:{identifier}");
        let r = self.drawing_at(&address).ok_or_else(|| NosnyaError::Msg("絵が見つかりません".into()))?;
        if !r.parent.is_empty() {
            return Err(NosnyaError::Msg("描き足しの許可は、最初に描いた人が決めます".into()));
        }
        let tags = self.collab_tags(&address, &identifier, &collab);
        let at = self.next_replaceable_at(KIND_DRAW_COLLAB as u32);
        self.finish_plain(EventBuilder::new(Kind::Custom(KIND_DRAW_COLLAB), "").custom_created_at(at), tags, &signer)?;
        Ok(())
    }

    /// Display name for a pubkey known only by its first hex characters
    /// (layer authors); looks among the profiles we have.
    pub fn name_by_prefix(&self, prefix: String) -> Option<String> {
        if prefix.len() < 8 || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let me = self.my_pubkey().unwrap_or_default();
        // people who drew something we have (collab layers), then follows and me
        let drawers = self.store.feed(&serde_json::json!({"kinds": [KIND_DRAWING]}), 600, None).unwrap_or_default().into_iter().map(|n| n.pubkey);
        let mut cands = drawers.chain(self.store.follows(&me)).chain(std::iter::once(me));
        cands.find(|p| p.starts_with(&prefix)).map(|p| self.name_of(&p))
    }

    /// Whether I may add onto the drawing at `address` (collab setting of its family).
    pub fn can_add_to_drawing(&self, address: String) -> bool {
        let (Some(me), Some(r)) = (self.my_pubkey(), self.drawing_at(&address)) else { return false };
        let root = if r.root.is_empty() { r.address.clone() } else { r.root.clone() };
        self.may_add(&root, &me)
    }

    /// Chain from the first drawing to `address` (oldest first, at most 32).
    /// Missing (deleted) drawings on the way are left out.
    pub fn drawing_path(&self, address: String) -> Vec<DrawingRow> {
        let mut out = vec![];
        let mut cur = address;
        let mut seen = std::collections::HashSet::new();
        while out.len() < 32 && seen.insert(cur.clone()) {
            let Some(r) = self.drawing_at(&cur) else {
                self.request_drawing(&cur);
                break;
            };
            let next = r.parent.clone();
            out.push(r);
            if next.is_empty() {
                break;
            }
            cur = next;
        }
        out.reverse();
        out
    }

    /// The drawing at `address` with every drawing below it merged in:
    /// canvas and background of the first, layers bottom to top.
    pub fn drawing_merged(&self, address: String) -> Option<crate::draw::Drawing> {
        let path = self.drawing_path(address);
        let mut merged: Option<crate::draw::Drawing> = None;
        for r in &path {
            let Some(d) = crate::draw::decode_content(&r.content) else { continue };
            let author: String = r.pubkey.chars().take(8).collect();
            let layers = d.layers.into_iter().map(|mut l| {
                if l.author.is_empty() {
                    l.author = author.clone();
                }
                l
            });
            match merged.as_mut() {
                None => {
                    merged = Some(crate::draw::Drawing { layers: layers.collect(), ..d });
                }
                Some(m) => m.layers.extend(layers),
            }
        }
        merged
    }

    /// The whole family of the drawing at `address`, as a tree in depth-first
    /// order (root first). Additions not allowed by the root's setting are left
    /// out; branches by muted people are marked hidden.
    pub fn drawing_family(&self, address: String) -> Vec<DrawNode> {
        let Some(r) = self.drawing_at(&address) else { return vec![] };
        let root = if r.root.is_empty() { r.address.clone() } else { r.root.clone() };
        let Some(root_row) = self.drawing_at(&root) else { return vec![] };
        let mutes = self.mutes();
        let mut kids: HashMap<String, Vec<DrawingRow>> = HashMap::new();
        for n in self.store.feed(&serde_json::json!({"kinds": [KIND_DRAWING], "#a": [root]}), 2000, None).unwrap_or_default() {
            if self.is_deleted(&n.id, &n.pubkey) {
                continue;
            }
            let Some(row) = self.drawing_row(n) else { continue };
            if row.root != root || !self.addition_allowed(&row) {
                continue;
            }
            kids.entry(row.parent.clone()).or_default().push(row);
        }
        for v in kids.values_mut() {
            v.sort_by_key(|r| r.created_at);
        }
        let mut out = vec![];
        let mut stack = vec![(root_row, 0u32, false)];
        while let Some((row, depth, hidden_above)) = stack.pop() {
            if out.len() >= 500 || depth > 32 {
                continue;
            }
            let hidden = hidden_above || mutes.hides(&row.pubkey, "");
            let children = kids.get(&row.address).cloned().unwrap_or_default();
            for c in children.iter().rev() {
                stack.push((c.clone(), depth + 1, hidden));
            }
            out.push(DrawNode { children: children.len() as u32, depth, hidden, row });
        }
        self.fetch_profiles(out.iter().map(|n| n.row.pubkey.as_str()));
        out
    }

    /// Ask relays for a drawing family: the root, its collab setting and every addition.
    pub fn open_drawing_family(&self, address: String) {
        let root = self.drawing_at(&address).map(|r| if r.root.is_empty() { r.address } else { r.root }).unwrap_or(address.clone());
        let mut fs = vec![serde_json::json!({"kinds": [KIND_DRAWING], "#a": [root], "limit": 500}).to_string()];
        if let Some((pk, d)) = split_draw_address(&root) {
            fs.push(serde_json::json!({"kinds": [KIND_DRAWING, KIND_DRAW_COLLAB], "authors": [pk], "#d": [d]}).to_string());
            // the root author's follow list decides "follows"
            fs.push(serde_json::json!({"kinds": [3], "authors": [pk], "limit": 1}).to_string());
        }
        self.pool.request_once("draw-family", &fs);
        for a in [address, root] {
            self.request_drawing(&a);
        }
    }

    /// Delete my drawing (NIP-09 with the address and the event id).
    pub fn delete_drawing(&self, id: String, identifier: String) -> Result<(), NosnyaError> {
        let signer = self.keys.lock().unwrap().clone().ok_or_else(|| NosnyaError::Msg("鍵を設定してください".into()))?;
        let me = self.my_pubkey().ok_or_else(|| NosnyaError::Msg("鍵を設定してください".into()))?;
        let tags: Vec<Tag> = [
            vec!["e".to_string(), id],
            vec!["a".to_string(), format!("{KIND_DRAWING}:{me}:{identifier}")],
            vec!["k".to_string(), KIND_DRAWING.to_string()],
        ]
        .into_iter()
        .filter_map(|t| Tag::parse(t).ok())
        .collect();
        self.finish_plain(EventBuilder::new(Kind::EventDeletion, ""), tags, &signer)?;
        Ok(())
    }
}

// ---- relay list editing (NIP-65, kind 10002) ----

/// One entry of my relay list.
#[derive(uniffi::Record, Clone, PartialEq, Debug)]
pub struct MyRelay {
    pub url: String,
    pub read: bool,
    pub write: bool,
}

#[uniffi::export]
impl Engine {
    /// My NIP-65 relay list as stored (None when I have none yet).
    pub fn my_relay_list(&self) -> Option<Vec<MyRelay>> {
        let me = self.my_pubkey()?;
        Some(self.store.relay_list(&me)?.into_iter().map(|(url, read, write)| MyRelay { url, read, write }).collect())
    }

    /// Ask relays for my newest relay list (before editing, so nothing is lost).
    pub fn fetch_my_relay_list(&self) {
        if let Some(me) = self.my_pubkey() {
            let f = serde_json::json!({"kinds": [10002], "authors": [me], "limit": 1}).to_string();
            self.pool.request_once("my-relays", &[f]);
        }
    }

    /// Check and normalize a relay URL typed by the user ("relay.example" -> "wss://relay.example/").
    pub fn normalize_relay(&self, url: String) -> Option<String> {
        let u = url.trim();
        if u.is_empty() || u.contains(char::is_whitespace) {
            return None;
        }
        let u = if u.contains("://") { u.to_string() } else { format!("wss://{u}") };
        cluster::normalize_relay_url(&u)
    }

    /// Publish a new relay list. Other tags of the old list and its content are
    /// kept; the event goes to the old and the new relays, so both learn it.
    pub fn save_my_relay_list(&self, relays: Vec<MyRelay>) -> Result<(), NosnyaError> {
        let signer = self.keys.lock().unwrap().clone().ok_or_else(|| NosnyaError::Msg("鍵を設定してください".into()))?;
        let me = self.my_pubkey().ok_or_else(|| NosnyaError::Msg("鍵を設定してください".into()))?;
        let mut seen = std::collections::HashSet::new();
        let mut list = vec![];
        for r in relays {
            let url = self.normalize_relay(r.url.clone()).ok_or_else(|| NosnyaError::Msg(format!("リレーの URL が正しくありません: {}", r.url)))?;
            if !(r.read || r.write) || !seen.insert(url.clone()) {
                continue;
            }
            list.push((url, r.read, r.write));
        }
        if list.is_empty() {
            return Err(NosnyaError::Msg("リレーを 1 つ以上残してください".into()));
        }
        if !list.iter().any(|(_, _, w)| *w) {
            return Err(NosnyaError::Msg("書き込み（投稿を送る）リレーを 1 つ以上にしてください".into()));
        }
        let old = self.store.feed(&serde_json::json!({"kinds": [10002], "authors": [me]}), 1, None).ok().and_then(|v| v.into_iter().last());
        let old_urls: Vec<String> = self.store.relay_list(&me).unwrap_or_default().into_iter().map(|(u, _, _)| u).collect();
        let mut tags: Vec<Tag> = list
            .iter()
            .filter_map(|(u, r, w)| {
                let t: Vec<&str> = match (r, w) {
                    (true, true) => vec!["r", u],
                    (true, false) => vec!["r", u, "read"],
                    _ => vec!["r", u, "write"],
                };
                Tag::parse(t).ok()
            })
            .collect();
        // keep anything else the old list carried (other clients' tags)
        if let Some(o) = &old {
            tags.extend(o.tags.iter().filter(|t| t.first().map(String::as_str) != Some("r")).filter_map(|t| Tag::parse(t.clone()).ok()));
        }
        let content = old.map(|o| o.content).unwrap_or_default();
        let at = self.next_replaceable_at(10002);
        let b = EventBuilder::new(Kind::RelayList, content).custom_created_at(at).tags(tags);
        let ev = match &signer {
            Signer::ReadOnly(_) => return Err(NosnyaError::Msg("閲覧専用のため変更できません".into())),
            Signer::Local(k) => b.finalize(k)?,
            Signer::Remote(r) => {
                let unsigned = b.finalize_unsigned(r.user_pubkey());
                let r = r.clone();
                self.rt.block_on(async move { r.sign(unsigned).await }).map_err(NosnyaError::Msg)?
            }
        };
        let json = ev.as_json();
        self.store.ingest_own_event(&json)?;
        self.pool.publish(&json);
        // also to relays we are not connected to (new ones, and dropped ones so they learn the change)
        let connected = self.pool.urls();
        let extra: Vec<String> = list.iter().map(|(u, _, _)| u.clone()).chain(old_urls).filter(|u| !connected.contains(u)).collect();
        if !extra.is_empty() {
            let msg = format!("[\"EVENT\",{json}]");
            self.rt.spawn(async move {
                for u in extra {
                    let _ = crate::relay::send_once(&u, &msg).await;
                }
            });
        }
        Ok(())
    }
}

// ---- deleting my posts (NIP-09) ----

#[uniffi::export]
impl Engine {
    /// Ask relays to delete one of my events (note, channel message, repost, reaction).
    /// The app hides it at once; relays and other clients that honour NIP-09 drop it.
    pub fn delete_event(&self, id: String) -> Result<(), NosnyaError> {
        let signer = self.keys.lock().unwrap().clone().ok_or_else(|| NosnyaError::Msg("鍵を設定してください".into()))?;
        let me = self.my_pubkey().ok_or_else(|| NosnyaError::Msg("鍵を設定してください".into()))?;
        let n = self
            .store
            .feed(&serde_json::json!({"ids": [id]}), 1, None)
            .ok()
            .and_then(|v| v.into_iter().next())
            .ok_or_else(|| NosnyaError::Msg("投稿が見つかりません".into()))?;
        if n.pubkey != me {
            return Err(NosnyaError::Msg("自分の投稿だけ消せます".into()));
        }
        let tags: Vec<Tag> = [vec!["e".to_string(), id], vec!["k".to_string(), n.kind.to_string()]]
            .into_iter()
            .filter_map(|t| Tag::parse(t).ok())
            .collect();
        self.finish_plain(EventBuilder::new(Kind::EventDeletion, ""), tags, &signer)?;
        // lists redraw now (the kind 5 also arrives through nostrdb a moment later)
        self.del_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.dirty.store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }
}

#[uniffi::export]
impl Engine {
    /// Of `ids` (rows on screen), those whose authors deleted them (NIP-09);
    /// lists drop these at once instead of waiting for a full reload.
    pub fn deleted_among(&self, ids: Vec<String>) -> Vec<String> {
        let mut out = vec![];
        for chunk in ids.chunks(300) {
            let dels = self.store.feed(&serde_json::json!({"kinds": [5], "#e": chunk}), 2000, None).unwrap_or_default();
            if dels.is_empty() {
                continue;
            }
            let notes = self.store.feed(&serde_json::json!({"ids": chunk}), chunk.len() as u32, None).unwrap_or_default();
            for n in notes {
                // only the author's own deletion counts
                if dels.iter().any(|d| d.pubkey == n.pubkey && d.tags.iter().any(|t| t.first().map(String::as_str) == Some("e") && t.get(1) == Some(&n.id))) {
                    out.push(n.id);
                }
            }
        }
        out
    }
}

impl Engine {
    /// Deletions (kind 5) that point into this channel's recent messages.
    fn fetch_deletions_for(&self, channel_id: &str) {
        let rows = self.store.channel_messages(channel_id, 300, None).unwrap_or_default();
        let ids: Vec<String> = rows.iter().map(|m| m.id.clone()).collect();
        for chunk in ids.chunks(200) {
            self.pool.request_once("del", &[serde_json::json!({"kinds": [5], "#e": chunk}).to_string()]);
        }
    }
}

impl Engine {
    /// Reaction chips for notes, by note id: one chip per kind of reaction
    /// (same text and same image), one person counted once per chip, taken-back
    /// reactions left out (the store drops those), most used first. The one place
    /// that counts reactions: timeline, chat and the note screen all use it.
    pub(crate) fn reaction_counts(&self, ids: &[String]) -> HashMap<String, Vec<ReactionCount>> {
        let me = self.my_pubkey();
        let mut by: HashMap<String, Vec<ReactionCount>> = HashMap::new();
        let mut counted = std::collections::HashSet::new();
        let mutes = self.mutes();
        for chunk in ids.chunks(200) {
            for (t, who, content, url) in self.store.reactions(chunk, 5000) {
                if mutes.pubkeys.contains(&who) {
                    continue;
                }
                let key = if content.is_empty() { "+".to_string() } else { content };
                if !counted.insert((t.clone(), key.clone(), url.clone(), who.clone())) {
                    continue;
                }
                let mine = me.as_deref() == Some(who.as_str());
                let v = by.entry(t).or_default();
                match v.iter_mut().find(|r| r.content == key && r.url == url) {
                    Some(r) => {
                        r.count += 1;
                        r.mine |= mine;
                    }
                    None => v.push(ReactionCount { content: key, url, count: 1, mine }),
                }
            }
        }
        for v in by.values_mut() {
            v.sort_by_key(|x| std::cmp::Reverse(x.count));
        }
        by
    }
}

/// Reaction counts for a page of timeline rows: one store query for the page,
/// one relay request for the notes not asked about yet.
trait PipeReactions {
    fn pipe_reactions(self, e: &Engine, feed: bool) -> Vec<FeedRow>;
}

impl PipeReactions for Vec<FeedRow> {
    fn pipe_reactions(mut self, e: &Engine, feed: bool) -> Vec<FeedRow> {
        if !feed || !e.feed_reactions.load(std::sync::atomic::Ordering::Acquire) {
            return self;
        }
        // the note each row is about (a repost: the reposted note)
        let target = |r: &FeedRow| -> Option<String> {
            match r.kind {
                1 | 42 => Some(r.id.clone()),
                6 | 16 => r.reposted.as_ref().map(|o| o.id.clone()),
                _ => None,
            }
        };
        let ids: Vec<String> = self.iter().filter_map(target).collect();
        if ids.is_empty() {
            return self;
        }
        let mut by = e.reaction_counts(&ids);
        // ask relays once per note
        let want: Vec<String> = {
            let mut asked = e.asked_notes.lock().unwrap();
            ids.iter().filter(|i| asked.insert(format!("rx:{i}"))).cloned().collect()
        };
        for chunk in want.chunks(150) {
            e.pool.request_once("rx", &[serde_json::json!({"kinds": [7], "#e": chunk}).to_string()]);
        }
        for r in &mut self {
            if let Some(t) = target(r) {
                if let Some(v) = by.remove(&t) {
                    r.reactions = v;
                }
            }
        }
        self
    }
}


#[cfg(test)]
mod quote_media_tests {
    use super::*;

    #[test]
    fn media_only_quote_preserves_order_metadata_and_notification_choice() {
        let me = Keys::generate();
        let dir = std::env::temp_dir().join(format!("nosnya-quote-media-{}", me.public_key()));
        let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
        e.set_fallback_relays(vec!["ws://localhost:1/".into()]);
        e.configure_cluster(false);
        *e.keys.lock().unwrap() = Some(Signer::Local(me.clone()));
        let orig = EventBuilder::new(Kind::TextNote, "original").finalize(&Keys::generate()).unwrap();
        e.store.ingest_own_event(&orig.as_json()).unwrap();
        let video = "https://example.invalid/v.mp4";
        let photo = "https://example.invalid/i.webp";
        // Uploads completed in reverse order. Only the composer's order matters.
        for (url, mime) in [(photo, "image/webp"), (video, "video/mp4; codecs=avc1")] {
            e.media.lock().unwrap().insert(url.into(), crate::blossom::UploadedBlob {
                url: url.into(), mime: mime.into(), sha256: crate::blossom::sha256_hex(url.as_bytes()), size: 42,
            });
        }
        let channel = orig.id.to_hex();
        for (prefix, notify) in [("", false), ("comment\n", true)] {
            let body = format!("{prefix}{video}\n{photo}");
            e.quote_note(orig.id.to_hex(), body.clone(), notify).unwrap();
            e.quote_message(channel.clone(), orig.id.to_hex(), body.clone(), notify).unwrap();
            let filter = serde_json::json!({"kinds": [1, 42], "authors": [me.public_key().to_hex()]});
            let rows = e.store.feed(&filter, 4, None).unwrap();
            for kind in [1, 42] {
                let note = rows.iter().find(|n| n.kind == kind && n.content.starts_with(&format!("{body}\n\nnostr:nevent1"))).unwrap();
                assert!(note.tags.iter().any(|t| t[0] == "q" && t[1] == orig.id.to_hex()));
                assert_eq!(note.tags.iter().any(|t| t[0] == "p" && t[1] == orig.pubkey.to_hex()), notify);
                for (url, mime) in [(photo, "image/webp"), (video, "video/mp4")] {
                    assert!(note.tags.iter().any(|t| t[0] == "imeta" && t[1] == format!("url {url}") && t[2] == format!("m {mime}")));
                }
            }
        }
    }
}

#[cfg(test)]
mod forwarding_tests {
    use super::*;

    #[test]
    fn broadcast_rejects_nip70_and_non_posts_without_signing() {
        let keys = Keys::generate();
        let dir = std::env::temp_dir().join(format!("nosnya-forward-{}", keys.public_key()));
        let engine = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
        engine.set_fallback_relays(vec!["ws://localhost:1/".into()]);
        engine.configure_cluster(false);
        for (kind, marker, allowed) in [(1, "-", false), (42, "-", false), (4, "t", false), (1, "t", true), (42, "t", true)] {
            let event = EventBuilder::new(Kind::Custom(kind), "test").tag(Tag::parse([marker]).unwrap()).finalize(&keys).unwrap();
            engine.store.ingest_own_event(&event.as_json()).unwrap();
            assert!(engine.store.event_json(&event.id.to_hex()).is_some());
            assert_eq!(engine.can_broadcast(event.id.to_hex()), allowed);
            assert_eq!(engine.broadcast_post(event.id.to_hex()).is_ok(), allowed);
        }
    }
}

#[cfg(test)]
mod reaction_mute_tests {
    use super::*;

    #[test]
    fn muted_reactors_leave_counts_lists_and_notifications_until_unmuted() {
        let me = Keys::generate();
        let hidden = Keys::generate();
        let visible = Keys::generate();
        let pk = hidden.public_key().to_hex();
        let dir = std::env::temp_dir().join(format!("nosnya-reaction-mute-{}", me.public_key()));
        let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
        e.set_fallback_relays(vec!["ws://localhost:1/".into()]);
        e.configure_cluster(false);
        *e.keys.lock().unwrap() = Some(Signer::Local(me.clone()));
        let store = |b: EventBuilder, author: &Keys| {
            let ev = b.finalize(author).unwrap();
            e.store.ingest_own_event(&ev.as_json()).unwrap();
            ev.id.to_hex()
        };
        let root = store(EventBuilder::new(Kind::TextNote, "root"), &me);
        let tag = Tag::parse(["e", &root, "", "root"]).unwrap();
        let reply = store(EventBuilder::new(Kind::TextNote, "reply").tag(tag.clone()), &me);
        let msg = store(EventBuilder::new(Kind::Custom(42), "chat").tag(tag), &me);
        for who in [&hidden, &visible] {
            for id in [&reply, &msg] {
                let rx = EventBuilder::new(Kind::Reaction, "+")
                    .tag(Tag::parse(["e", id]).unwrap())
                    .tag(Tag::parse(["p", &me.public_key().to_hex()]).unwrap());
                store(rx, who);
            }
        }
        let check = |count: u32| {
            let feed = e.feed("global".into(), 10, None);
            assert_eq!(feed.iter().find(|r| r.id == reply).unwrap().reactions[0].count, count);
            assert_eq!(e.replies(root.clone(), 10)[0].reactions[0].count, count);
            assert_eq!(e.messages(root.clone(), 10, None)[0].reactions[0].count, count);
            assert_eq!(e.note_reactions(reply.clone())[0].count, count);
            let groups = e.note_reactors(reply.clone());
            assert_eq!(groups[0].people.len(), count as usize);
            assert!(groups[0].people.iter().any(|p| p.pubkey == visible.public_key().to_hex()));
            assert_eq!(e.feed("notifications".into(), 10, None).len(), 2 * count as usize);
            assert_eq!(e.unread_notifications(0), 2 * count);
        };
        check(2);
        for muted in [true, false] {
            let versions = || (e.feed_version("global".into()), e.feed_version("notifications".into()), e.channel_version(root.clone(), 10));
            let before = versions();
            e.set_muted_local(pk.clone(), muted).unwrap();
            let after = versions();
            assert_ne!(before.0, after.0);
            assert_ne!(before.1, after.1);
            assert_ne!(before.2, after.2);
            check(if muted { 1 } else { 2 });
            assert!(e.mute_list().people.is_empty());
        }
        let data = serde_json::json!([["p", pk]]).to_string();
        store(EventBuilder::new(Kind::MuteList, me.nip44_encrypt(&me.public_key(), &data).unwrap()), &me);
        e.mutes_changed();
        check(1);
        e.set_muted_local(pk.clone(), true).unwrap();
        assert_eq!(e.mute_state(pk.clone()), "both");
        e.set_muted_local(pk, false).unwrap();
        check(1);
    }
}
