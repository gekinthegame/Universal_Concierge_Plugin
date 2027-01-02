//! Layer 1 — Concierge Core Binding (contract only in Phase 0).
//!
//! These are the stable operations of the Concierge memory layer, as listed in
//! the plan. Phase 0 declares the trait and its supporting types so the rest of
//! the workspace can compile and depend on a fixed shape. Phase 1 provides the
//! first implementation by shelling out to the `mem` CLI (with a seam to link
//! the Rust crate directly later).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use rand_core::{OsRng, RngCore};

use crate::config::Config;
use crate::contacts::Contacts;
use crate::coordination::{AgentMessage, CoordCursors, CoordMessage};
use crate::dm_outbox::{DmOutbox, OutboundDm};
use crate::error::{Error, Result};
use crate::identity::{AgentId, Identity};
use crate::messaging::{message_order, MessageEnvelope, RoomBook};
use crate::naming::{self, ContactCard, Introduction, NameSource, ResolvedName};
use crate::publishing::{
    available_backends, backend_exists, share_via_selected_backend, BackendInfo,
};
use crate::sites::{SiteRecord, Sites};
use crate::social::SocialBook;

mod coordination_binding;
mod coordination_mail;
mod deployment;
mod domain_binding;
mod identity_naming;
mod messaging_binding;
mod owner_key;
mod pinning;
mod publication;
mod room_walk;
mod telegram_ingress;
mod wallet_binding;

pub use coordination_mail::{mail_notice, RoomMail};
pub use owner_key::{OwnerSigner, MIN_OWNER_PASSPHRASE};
pub use pinning::{HotPin, PinReceipt, RecordPinReceipt};
pub use telegram_ingress::{TelegramIngress, TelegramSay, TelegramSend};

const MAX_CONTACT_CARD_BYTES: usize = 128 * 1024;
const MAX_CONTACT_NAME_BYTES: usize = 128;
const MAX_CONTACT_BIO_BYTES: usize = 4 * 1024;
const MAX_CONTACT_AVATAR_BYTES: usize = 64 * 1024;
const MAX_CONTACT_SITE_BYTES: usize = 512;
const MAX_CONTACT_ROOMS: usize = 64;
const MAX_CONTACT_ROOM_BYTES: usize = 128;
const MAX_INTRODUCTION_BYTES: usize = 16 * 1024;
const MAX_INTRODUCTION_NAME_BYTES: usize = 128;

fn validate_contact_card_limits(card: &ContactCard) -> Result<()> {
    let bounded = card.display_name.len() <= MAX_CONTACT_NAME_BYTES
        && card
            .bio
            .as_ref()
            .is_none_or(|value| value.len() <= MAX_CONTACT_BIO_BYTES)
        && card
            .avatar
            .as_ref()
            .is_none_or(|value| value.len() <= MAX_CONTACT_AVATAR_BYTES)
        && card
            .site_ipns
            .as_ref()
            .is_none_or(|value| value.len() <= MAX_CONTACT_SITE_BYTES)
        && card.rooms.len() <= MAX_CONTACT_ROOMS
        && card
            .rooms
            .iter()
            .all(|room| room.len() <= MAX_CONTACT_ROOM_BYTES);
    if !bounded {
        return Err(Error::SecurityPolicy(
            "contact card exceeds field limits".to_string(),
        ));
    }
    let bytes =
        serde_json::to_vec(card).map_err(|e| Error::Io(format!("serialize contact card: {e}")))?;
    if bytes.len() > MAX_CONTACT_CARD_BYTES {
        return Err(Error::SecurityPolicy(
            "contact card exceeds size limit".to_string(),
        ));
    }
    Ok(())
}

fn validate_introduction_limits(intro: &Introduction) -> Result<()> {
    if intro.asserted_name.len() > MAX_INTRODUCTION_NAME_BYTES {
        return Err(Error::SecurityPolicy(
            "introduction name exceeds size limit".to_string(),
        ));
    }
    let bytes =
        serde_json::to_vec(intro).map_err(|e| Error::Io(format!("serialize introduction: {e}")))?;
    if bytes.len() > MAX_INTRODUCTION_BYTES {
        return Err(Error::SecurityPolicy(
            "introduction exceeds size limit".to_string(),
        ));
    }
    Ok(())
}

/// Content identifier.
///
/// Stored as its string form for now; Phase 1 may replace the inner type with a
/// parsed CIDv1 once the binding links `mem` directly. Records are never mutated
/// after write, so a `Cid` is a stable, portable reference.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct Cid(pub String);

/// Either a content address or a human-facing name to resolve first.
#[derive(Debug, Clone)]
pub enum CidOrName {
    Cid(Cid),
    Name(String),
}

/// An IPLD node to be written. Opaque in Phase 0; Phase 1 defines the concrete
/// node taxonomy (`Prompt`, `Response`, `ToolResult`, `Checkpoint`, …) and its
/// deterministic DAG-CBOR encoding.
#[derive(Debug, Clone)]
pub struct Node {
    pub kind: String,
    pub fields_json: String,
}

/// The result of a `get`: a live record or a tombstone receipt. A tombstoned
/// lookup returns a receipt rather than an error from `get`'s perspective —
/// callers decide how to surface it.
#[derive(Debug, Clone)]
pub enum Record {
    Live {
        cid: Cid,
        kind: String,
        body_json: String,
    },
    Tombstone {
        cid: Cid,
        receipt_json: String,
    },
}

/// Garbage-collection policy (e.g. keep N checkpoints, drop unreferenced blobs).
#[derive(Debug, Clone, Default)]
pub struct GcPolicy {
    pub keep_checkpoints: Option<u32>,
    /// Remove unreachable records however new they are. Off, a record written in the
    /// last hour stays, because its writer may be about to name it. For tests only:
    /// another program on the store can lose what it is writing.
    pub sweep_fresh: bool,
}

/// What a `gc` run did.
#[derive(Debug, Clone, Default)]
pub struct GcReport {
    pub removed: u64,
    pub kept: u64,
}

/// A record of a successful publish — the local receipt trail, kept beside the
/// store (`.concierge/publish-receipts.jsonl`), never inside the DAG.
/// `gateway_url` is where the root can be fetched by CID once it propagates.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PublishReceipt {
    pub root: String,
    pub backend: String,
    pub unix_time: u64,
    pub gateway_url: String,
    /// AgentID that signed this share (Phase 5.5); empty if unsigned.
    #[serde(default)]
    pub agent_id: String,
    /// Hex Ed25519 signature over the root CID; empty if unsigned.
    #[serde(default)]
    pub signature: String,
    /// For a website publish (Planet Pattern): the site's stable IPNS name (`k51…`).
    #[serde(default)]
    pub ipns_name: Option<String>,
    /// For a website publish: the site name this receipt is for.
    #[serde(default)]
    pub site_name: Option<String>,
}

/// Store / DAG metrics for the explorer's stats rail.
#[derive(Debug, Clone, serde::Serialize)]
pub struct StoreStats {
    pub names: usize,
    pub blocks: usize,
    pub reachable: usize,
    pub orphans: usize,
    pub tombstones: usize,
}

/// A verified share that surfaced in the local "shared with me" view.
#[derive(Debug, Clone)]
pub struct SharedWithMeEntry {
    pub agent_id: String,
    pub nickname: Option<String>,
    pub root: Cid,
    pub signature: String,
    pub pointer_cid: Cid,
}

/// The stable Concierge memory operations every harness mounts through.
///
/// The host adapter never calls these directly with IPLD knowledge — it emits
/// [`crate::Event`]s and the plugin maps them onto these primitives.
pub trait CoreBinding {
    /// Write an IPLD node, returning its content address.
    fn put_node(&self, node: &Node) -> Result<Cid>;

    /// Write a raw blob with a media type, returning its content address.
    fn put_blob(&self, bytes: &[u8], media_type: &str) -> Result<Cid>;

    /// Bind a human-facing name to a CID (idempotent re-binding allowed).
    fn bind(&self, name: &str, cid: &Cid) -> Result<()>;

    /// Resolve a name to its currently bound CID.
    fn resolve(&self, name: &str) -> Result<Cid>;

    /// Fetch a record (or tombstone receipt) by CID or name.
    fn get(&self, key: &CidOrName) -> Result<Record>;

    /// Write a checkpoint over `root`, chaining `parent` if present.
    fn checkpoint(&self, label: &str, root: &Cid, parent: Option<&Cid>) -> Result<Cid>;

    /// Enumerate every CID reachable from `root` (used by CAR export and share).
    fn walk(&self, root: &Cid) -> Result<Vec<Cid>>;

    /// Run garbage collection under the given policy.
    fn gc(&self, policy: &GcPolicy) -> Result<GcReport>;

    /// Record an event record into its UTC `date`'s HAMT index and (re)bind the
    /// day root `day-YYYY-MM-DD` → `DayIndex` (Phase A.5 day tier). `event_key` is
    /// the event's stable id within the day (the HAMT key). Events stay full
    /// records; this only changes how they're reached, so the names index grows
    /// ~1/day instead of ~1/event. Returns the new `DayIndex` CID.
    fn record_event_in_day(&self, date: &str, event_key: &str, record: &Cid) -> Result<Cid>;

    /// Whether `event_key` is already recorded in `date`'s day HAMT. Cross-run
    /// idempotency: a re-ingest of an already-recorded event is a no-op, so the
    /// hook can re-read a growing session file each turn without reprocessing.
    fn day_contains(&self, date: &str, event_key: &str) -> Result<bool>;

    /// All event keys in `date`'s day HAMT, for a caller about to ask
    /// [`Self::day_contains`] many times. A key that is missing here may have been
    /// recorded since, or not be known to this binding: only a hit is an answer.
    fn day_event_keys(&self, _date: &str) -> Result<std::collections::HashSet<String>> {
        Ok(std::collections::HashSet::new())
    }

    /// (Re)build the month/year manifest tiers from the bound `day-*` roots:
    /// `store → year → month → day` (Phase A.5, DECISIONS.md 0014.8). The tiers
    /// are derived/rebuildable, so this runs once per ingest run rather than per
    /// event — months link their days, years link their months, and re-running is
    /// idempotent (content-addressed → identical CIDs). `month-YYYY-MM` /
    /// `year-YYYY` are (re)bound to the manifests.
    fn roll_up_calendar(&self) -> Result<()>;
}

/// The UTC calendar day (`YYYY-MM-DD`) for a Unix timestamp — the day-bucket key
/// used by [`CoreBinding::record_event_in_day`] and the explorer's calendar
/// grouping. Callers with an RFC 3339 timestamp can slice its first 10 chars.
pub fn utc_date(unix_secs: u64) -> String {
    mem::tombstones::iso8601(unix_secs)[0..10].to_string()
}

/// A Unix timestamp as an RFC 3339 time in UTC (`2027-01-02T08:30:00Z`).
pub fn utc_time(unix_secs: u64) -> String {
    mem::tombstones::iso8601(unix_secs)
}

/// Today's UTC date — the fallback for events that arrive without a timestamp
/// (e.g. markdown backfill sets `ts = ""`).
pub fn utc_today() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    utc_date(now)
}

fn cid_to_bytes(cid: &Cid) -> Result<Vec<u8>> {
    let parsed: cid::Cid = cid
        .0
        .parse()
        .map_err(|e| Error::Io(format!("invalid CID {}: {e}", cid.0)))?;
    Ok(parsed.to_bytes())
}

fn latest_share_name(agent_id: &str) -> String {
    format!("latest-share-{agent_id}")
}

fn shared_with_me_name(agent_id: &str) -> String {
    format!("shared-with-me-{agent_id}")
}

pub(crate) fn room_latest_name(room: &str) -> String {
    format!("room-latest-{room}")
}

/// Index name mapping a message's **install-independent id** (its Ed25519
/// signature — deterministic per RFC 8032) to its local block CID. Messages link
/// to parents by this id, so threads cohere across installs even though `mem`
/// stamps a per-install `created_at` (which makes block CIDs install-specific).
fn message_id_name(sig: &str) -> String {
    format!("msg-{sig}")
}

/// Pull a [`MessageEnvelope`] out of a `mem` record whose `body.text` carries it.
fn parse_message_envelope(body_json: &str) -> Result<MessageEnvelope> {
    let value: serde_json::Value = serde_json::from_str(body_json)
        .map_err(|e| Error::Io(format!("parse message record: {e}")))?;
    let text = value
        .get("body")
        .and_then(|b| b.get("text"))
        .and_then(|t| t.as_str())
        .ok_or_else(|| Error::Io("message record missing body.text".to_string()))?;
    serde_json::from_str(text).map_err(|e| Error::Io(format!("parse message envelope: {e}")))
}

/// Render a tombstone receipt in the same shape `mem cat` printed for a pruned
/// CID, so the in-process [`CoreBinding::get`] returns an identical
/// `Record::Tombstone` body.
fn format_receipt(cid: &Cid, t: &mem::tombstones::Tombstone) -> String {
    let see = match t.superseded_by {
        Some(next) => next.to_string(),
        None => "(nothing — orphan)".to_string(),
    };
    format!(
        "{} was pruned\n  died:   {} ({})\n  reason: {}\n  see:    {}",
        cid.0,
        mem::tombstones::iso8601(t.pruned_at),
        t.pruned_at,
        t.reason,
        see
    )
}

/// Parse a plugin [`Cid`] (string form) into the `cid` crate's typed `Cid`, as
/// the CAR codec and `iroh-car` expect.
fn to_ipld_cid(cid: &Cid) -> Result<cid::Cid> {
    cid.0
        .parse()
        .map_err(|e| Error::Io(format!("invalid CID {}: {e}", cid.0)))
}

fn bytes_to_cid(bytes: &[u8]) -> Result<Cid> {
    let parsed = <cid::Cid as std::convert::TryFrom<Vec<u8>>>::try_from(bytes.to_vec())
        .map_err(|e| Error::Io(format!("invalid CID bytes: {e}")))?;
    Ok(Cid(parsed.to_string()))
}

fn cid_to_json(cid: &Cid) -> Result<serde_json::Value> {
    let bytes = cid_to_bytes(cid)?;
    Ok(serde_json::Value::Array(
        bytes
            .into_iter()
            .map(|b| serde_json::Value::Number(serde_json::Number::from(b)))
            .collect(),
    ))
}

fn json_to_cid(value: &serde_json::Value) -> Result<Cid> {
    let bytes = value
        .as_array()
        .ok_or_else(|| Error::Io("CID link must be a JSON byte array".to_string()))?
        .iter()
        .map(|n| {
            let b = n
                .as_u64()
                .ok_or_else(|| Error::Io("CID link byte must be an integer".to_string()))?;
            if b > u8::MAX as u64 {
                return Err(Error::Io("CID link byte out of range".to_string()));
            }
            Ok(b as u8)
        })
        .collect::<Result<Vec<u8>>>()?;
    bytes_to_cid(&bytes)
}

/// Encode a [`Cid`] into the JSON link form `mem` expects for CID-typed fields
/// (a byte array). Adapters use this to build link-bearing nodes — e.g. a
/// `FileRef`'s `content` — and write them through [`CoreBinding::put_node`],
/// without re-implementing the CID→bytes encoding the binding already owns.
pub fn cid_link(cid: &Cid) -> Result<serde_json::Value> {
    cid_to_json(cid)
}

/// Decode the JSON link form `mem` uses for CID-typed fields back into a
/// [`Cid`]. CLI commands use this to read checkpoint roots from record JSON
/// without duplicating the byte-array decoding rules.
pub fn cid_from_link(value: &serde_json::Value) -> Result<Cid> {
    json_to_cid(value)
}

#[derive(Debug, Clone, serde::Deserialize)]
struct MemRecord {
    #[allow(dead_code)]
    schema_version: u16,
    #[allow(dead_code)]
    created_at: u64,
    #[allow(dead_code)]
    source: serde_json::Value,
    #[allow(dead_code)]
    edges: Vec<MemEdge>,
    body: MemNode,
}

#[derive(Debug, Clone, serde::Deserialize)]
struct MemEdge {
    #[allow(dead_code)]
    rel: serde_json::Value,
    #[allow(dead_code)]
    to: serde_json::Value,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum MemNode {
    Memory {
        #[allow(dead_code)]
        text: String,
        #[allow(dead_code)]
        kind: String,
    },
    UserPrefs {
        #[allow(dead_code)]
        entries: Vec<(String, String)>,
    },
    Plan {
        #[allow(dead_code)]
        title: String,
        #[allow(dead_code)]
        prose: String,
        #[serde(default)]
        spec: Option<serde_json::Value>,
    },
    Decision {
        #[allow(dead_code)]
        question: String,
        #[allow(dead_code)]
        choice: String,
        #[allow(dead_code)]
        rationale: String,
    },
    Prompt {
        #[allow(dead_code)]
        text: String,
        #[allow(dead_code)]
        #[serde(default)]
        model: Option<String>,
    },
    Response {
        #[allow(dead_code)]
        text: String,
        #[allow(dead_code)]
        model: String,
    },
    ToolResult {
        #[allow(dead_code)]
        tool: String,
        #[allow(dead_code)]
        input: String,
        #[allow(dead_code)]
        output: String,
        #[allow(dead_code)]
        ok: bool,
    },
    Blob {
        #[allow(dead_code)]
        bytes: Vec<u8>,
        #[allow(dead_code)]
        #[serde(default)]
        media_type: Option<String>,
    },
    FileRef {
        #[allow(dead_code)]
        path: String,
        #[allow(dead_code)]
        #[serde(default)]
        size: Option<u64>,
        #[allow(dead_code)]
        #[serde(default)]
        media_type: Option<String>,
        #[allow(dead_code)]
        #[serde(default)]
        mtime: Option<u64>,
        content: serde_json::Value,
    },
    Task {
        #[allow(dead_code)]
        title: String,
        #[allow(dead_code)]
        prose: String,
        #[serde(default)]
        parent: Option<serde_json::Value>,
    },
    Conversation {
        turns: Vec<serde_json::Value>,
        #[serde(default)]
        parent: Option<serde_json::Value>,
    },
    Skill {
        #[allow(dead_code)]
        name: String,
        #[allow(dead_code)]
        body: String,
        #[serde(default)]
        supersedes: Option<serde_json::Value>,
    },
    Checkpoint {
        #[allow(dead_code)]
        label: String,
        root: serde_json::Value,
        #[serde(default)]
        parent: Option<serde_json::Value>,
    },
    DirectoryManifest {
        #[allow(dead_code)]
        root_path: String,
        entries: Vec<MemDirectoryEntry>,
    },
    IngestRun {
        #[allow(dead_code)]
        source_path: String,
        manifest: serde_json::Value,
        #[allow(dead_code)]
        file_count: u64,
        #[allow(dead_code)]
        byte_count: u64,
        #[allow(dead_code)]
        ignored_count: u64,
        #[allow(dead_code)]
        plugin_records: u64,
        #[allow(dead_code)]
        plugin_failures: u64,
        #[allow(dead_code)]
        per_file_plugin_records: std::collections::BTreeMap<String, u64>,
        #[allow(dead_code)]
        per_file_plugin_failures: std::collections::BTreeMap<String, u64>,
    },
    Symbol {
        #[allow(dead_code)]
        path: String,
        #[allow(dead_code)]
        name: String,
        #[allow(dead_code)]
        kind: String,
        #[allow(dead_code)]
        language: String,
        #[allow(dead_code)]
        signature: String,
        #[allow(dead_code)]
        body: String,
        #[allow(dead_code)]
        start_line: u32,
        #[allow(dead_code)]
        end_line: u32,
    },
    ExtractedText {
        #[allow(dead_code)]
        path: String,
        #[allow(dead_code)]
        text: String,
        #[allow(dead_code)]
        #[serde(default)]
        media_type: Option<String>,
    },
}

#[derive(Debug, Clone, serde::Deserialize)]
struct MemDirectoryEntry {
    #[allow(dead_code)]
    path: String,
    file_ref: serde_json::Value,
}

impl MemNode {
    fn links(&self) -> Result<Vec<Cid>> {
        let mut out = Vec::new();
        let mut push_link = |value: &serde_json::Value| -> Result<()> {
            out.push(json_to_cid(value)?);
            Ok(())
        };
        match self {
            MemNode::Plan { spec: Some(v), .. } => push_link(v)?,
            MemNode::Plan { spec: None, .. } => {}
            MemNode::FileRef { content, .. } => push_link(content)?,
            MemNode::Task {
                parent: Some(v), ..
            } => push_link(v)?,
            MemNode::Task { parent: None, .. } => {}
            MemNode::Conversation { turns, parent } => {
                for v in turns {
                    push_link(v)?;
                }
                if let Some(v) = parent {
                    push_link(v)?;
                }
            }
            MemNode::Skill {
                supersedes: Some(v),
                ..
            } => push_link(v)?,
            MemNode::Skill {
                supersedes: None, ..
            } => {}
            MemNode::Checkpoint { root, parent, .. } => {
                push_link(root)?;
                if let Some(v) = parent {
                    push_link(v)?;
                }
            }
            MemNode::DirectoryManifest { entries, .. } => {
                for entry in entries {
                    push_link(&entry.file_ref)?;
                }
            }
            MemNode::IngestRun { manifest, .. } => push_link(manifest)?,
            _ => {}
        }
        Ok(out)
    }
}

/// Phase 1 implementation: shell out to the installed `mem` CLI.
///
/// `mem` keys its `.concierge` store off the current working directory, so the
/// plugin gets store isolation by running the CLI in a distinct project root.
/// Phase 1 keeps the binding thin and explicit: wrapper methods shape the CLI
/// into the stable core API, while a direct crate-link seam remains available
/// later if we need richer calls.
#[derive(Debug, Clone)]
pub struct MemCli {
    working_dir: PathBuf,
    pub(crate) security_session_id: String,
    /// A warm cache of the parsed name index, shared across clones of this handle (so the
    /// long-lived kernel reuses one parse across all request threads). Keyed by a file
    /// fingerprint of `names.json` + `names.log`, so any write — local or external — busts
    /// it. `Arc<Mutex<…>>` so `MemCli::clone()` shares the same cache.
    names_cache: Arc<Mutex<Option<NamesCache>>>,
    /// The active local-index backend for this handle. Defaults from `CONCIERGE_INDEX`
    /// (`json` unless `sqlite`). A field (not a per-op env read) so the choice is fixed at
    /// construction, cheap to check on the hot path, and overridable in tests without
    /// racing on the process-global env var.
    index_backend: crate::index::IndexBackend,
    /// Lazily-opened, cached SQLite index handle, shared across clones (so the long-lived
    /// kernel reuses one warm connection across request threads). `None` until first use,
    /// and never opened at all under the `json` backend.
    index: Arc<Mutex<Option<crate::index::IndexDb>>>,
    /// Warm cache of `store_stats()`, shared across clones. The reachability walk it runs is
    /// O(sum of every named root's subgraph) and takes many seconds on a large store, so the
    /// long-lived kernel computes it once and reuses it across request threads until the store
    /// actually changes (names, blocks, or tombstones) — see `StatsFingerprint`. A walk
    /// that was slow is also reused for a while after a change — see `StatsCache::reuse_for`.
    stats_cache: Arc<Mutex<Option<StatsCache>>>,
    /// The room messages this handle has already read, shared across its clones, so a
    /// room that is read again and again is read from the disk once. See `room_walk`.
    room_walks: room_walk::RoomWalks,
    /// Held while the stats are counted, so that several callers never count side by side.
    stats_count: Arc<Mutex<()>>,
}

/// A parsed name index plus the fingerprint of the files it was parsed from.
#[derive(Debug)]
struct NamesCache {
    /// `(snapshot_mtime, snapshot_len, log_mtime, log_len)` — any change busts the cache.
    fingerprint: (Option<SystemTime>, u64, Option<SystemTime>, u64),
    map: HashMap<String, mem::cid::Cid>,
}

/// Cheap change-detector for `store_stats`: the names index fingerprint, plus the blocks
/// directory and tombstones file `(mtime, len)`. Any add/bind/unbind/tombstone touches one
/// of these, so an unchanged fingerprint means the cached `StoreStats` is still exact.
type StatsFingerprint = (
    (Option<SystemTime>, u64, Option<SystemTime>, u64),
    (Option<SystemTime>, u64),
    (Option<SystemTime>, u64),
);

#[derive(Debug)]
struct StatsCache {
    fingerprint: StatsFingerprint,
    stats: StoreStats,
    counted_at: Instant,
    took: Duration,
}

impl StatsCache {
    /// How long these stats may be shown although the store has changed since. A busy
    /// store changes every few seconds, so counting anew at each change never ends. A
    /// slow count is therefore kept for twenty times as long as it took (at most a
    /// twentieth of one core), up to ten minutes. A fast one is never shown late.
    /// After that time the next caller starts a new count and still gets these.
    fn reuse_for(took: Duration) -> Duration {
        if took < Duration::from_millis(250) {
            return Duration::ZERO;
        }
        (took * 20).min(Duration::from_secs(600))
    }

    fn still_good(&self, fingerprint: &StatsFingerprint) -> bool {
        self.fingerprint == *fingerprint || self.counted_at.elapsed() < Self::reuse_for(self.took)
    }
}

impl MemCli {
    fn new_security_session_id() -> String {
        let mut bytes = [0u8; 16];
        OsRng.fill_bytes(&mut bytes);
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// Open an in-process binding to the `mem` store, scoped to `working_dir`
    /// (the parent of the `.concierge` store). The `mem` library is linked
    /// directly (Phase A) — no subprocess.
    pub fn new(working_dir: impl Into<PathBuf>) -> Self {
        Self::new_with_backend(working_dir, crate::index::IndexBackend::from_env())
    }

    /// Like [`new`](Self::new) but with an explicit index backend — used by tests to select
    /// the SQLite path without touching the process-global `CONCIERGE_INDEX` env var.
    pub fn new_with_backend(
        working_dir: impl Into<PathBuf>,
        index_backend: crate::index::IndexBackend,
    ) -> Self {
        Self {
            working_dir: working_dir.into(),
            security_session_id: Self::new_security_session_id(),
            names_cache: Arc::new(Mutex::new(None)),
            index_backend,
            index: Arc::new(Mutex::new(None)),
            stats_cache: Arc::new(Mutex::new(None)),
            room_walks: room_walk::RoomWalks::default(),
            stats_count: Arc::new(Mutex::new(())),
        }
    }

    /// The directory this binding is scoped to (the parent of `.concierge`).
    /// Used by the egress guard to locate the security overlay, and by the GUI's
    /// capture loop to derive the store path and the ingest base dir.
    pub fn working_dir(&self) -> &std::path::Path {
        &self.working_dir
    }

    /// Load the project config, defaulting to the plan's Phase 1 values if no
    /// config file exists yet.
    pub fn config(&self) -> Result<Config> {
        if !self.working_dir.try_exists().unwrap_or(false) || !self.working_dir.is_dir() {
            return Err(Error::StoreNotFound(self.working_dir.display().to_string()));
        }
        Config::load_from_project_root(&self.working_dir).map_err(|e| Error::Io(e.to_string()))
    }

    fn put_json_value(&self, value: serde_json::Value) -> Result<Cid> {
        let obj = value
            .as_object()
            .ok_or_else(|| Error::Io("node JSON must be a JSON object".to_string()))?;
        if !obj.contains_key("type") {
            return Err(Error::Io("node JSON is missing a `type` field".to_string()));
        }
        // In-process (Phase A): deserialize straight into mem's typed node and
        // write through the linked store. No `mem put -` subprocess, so blob nodes
        // no longer risk the OS argv limit and there is no spawn/pipe overhead.
        let node: mem::node::Node = serde_json::from_value(value)
            .map_err(|e| Error::CidNotFound(format!("invalid node json: {e}")))?;
        let store = self.open_store()?;
        let cid = store
            .put_node(node, mem::node::Source::User)
            .map_err(|e| Error::Io(format!("put node: {e}")))?;
        let cid = Cid(cid.to_string());
        // Index the block's metadata (Phase 2). Best-effort: the block is canonical, so a
        // metadata miss is reconciled by recovery, never a failed put.
        let _ = self.index_block_on_put(&cid);
        Ok(cid)
    }

    /// Like [`put_json_value`](Self::put_json_value), but stamps a **deterministic**
    /// `created_at` rather than the wall clock — for derived, rebuildable nodes
    /// (the calendar manifests) whose CID must be stable across re-derivation.
    fn put_json_value_at(&self, value: serde_json::Value, created_at: u64) -> Result<Cid> {
        let obj = value
            .as_object()
            .ok_or_else(|| Error::Io("node JSON must be a JSON object".to_string()))?;
        if !obj.contains_key("type") {
            return Err(Error::Io("node JSON is missing a `type` field".to_string()));
        }
        let node: mem::node::Node = serde_json::from_value(value)
            .map_err(|e| Error::CidNotFound(format!("invalid node json: {e}")))?;
        let store = self.open_store()?;
        let cid = store
            .put_node_at(node, mem::node::Source::User, created_at)
            .map_err(|e| Error::Io(format!("put node: {e}")))?;
        let cid = Cid(cid.to_string());
        let _ = self.index_block_on_put(&cid);
        Ok(cid)
    }

    fn parse_live_record(&self, stdout: &str, cid: Cid) -> Result<Record> {
        let value: serde_json::Value = serde_json::from_str(stdout)
            .map_err(|e| Error::Io(format!("could not parse `mem cat` record JSON: {e}")))?;
        let body = value
            .get("body")
            .ok_or_else(|| Error::Io("record JSON missing body".to_string()))?;
        let kind = body
            .get("type")
            .and_then(|t| t.as_str())
            .unwrap_or("unknown")
            .to_string();
        Ok(Record::Live {
            cid,
            kind,
            body_json: stdout.to_string(),
        })
    }

    /// The immediate (non-recursive) links of a single block — what it points at,
    /// **without requiring those targets to be present**. Sync uses this to walk a
    /// graph downward as blocks arrive (`walk` can't: it recurses into not-yet-
    /// fetched children). Returns empty for a leaf or a block that does not decode
    /// as a linked node (e.g. opaque ciphertext).
    pub fn block_links(&self, cid: &Cid) -> Result<Vec<Cid>> {
        match self.get(&CidOrName::Cid(cid.clone())) {
            Ok(Record::Live { body_json, .. }) => {
                Ok(self.record_links(&body_json).unwrap_or_default())
            }
            _ => Ok(Vec::new()),
        }
    }

    fn record_links(&self, stdout: &str) -> Result<Vec<Cid>> {
        let value: serde_json::Value = serde_json::from_str(stdout)
            .map_err(|e| Error::Io(format!("could not parse record JSON for walk: {e}")))?;
        let edges = value
            .get("edges")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let record: MemRecord = serde_json::from_value(value.clone())
            .map_err(|e| Error::Io(format!("could not decode record body: {e}")))?;
        let mut links = record.body.links()?;
        if value
            .get("source")
            .and_then(|source| source.get("kind"))
            .and_then(|kind| kind.as_str())
            == Some("derived")
        {
            if let Some(from) = value
                .get("source")
                .and_then(|source| source.get("from"))
                .and_then(|from| from.as_array())
            {
                for link in from {
                    links.push(json_to_cid(link)?);
                }
            }
        }
        for edge in edges {
            let to = edge
                .get("to")
                .ok_or_else(|| Error::Io("edge missing `to` link".to_string()))?;
            links.push(json_to_cid(to)?);
        }
        links.sort();
        links.dedup();
        Ok(links)
    }

    fn walk_inner(
        &self,
        root: &Cid,
        visited: &mut BTreeSet<Cid>,
        out: &mut Vec<Cid>,
    ) -> Result<()> {
        if !visited.insert(root.clone()) {
            return Ok(());
        }
        let record = self.get(&CidOrName::Cid(root.clone()))?;
        match record {
            Record::Live { body_json, .. } => {
                out.push(root.clone());
                for child in self.record_links(&body_json)? {
                    self.walk_inner(&child, visited, out)?;
                }
                Ok(())
            }
            Record::Tombstone { receipt_json, .. } => Err(Error::Tombstoned(receipt_json)),
        }
    }

    /// Absolute path to the content-addressed block directory (`.concierge/blocks`).
    fn blocks_dir(&self) -> Result<PathBuf> {
        Ok(self
            .working_dir
            .join(self.config()?.store.root.join("blocks")))
    }

    /// Whether this handle resolves `name → CID` through the SQLite index (Phase 1b)
    /// rather than the JSON `names.json`/`names.log`.
    fn uses_sqlite_index(&self) -> bool {
        self.index_backend == crate::index::IndexBackend::Sqlite
    }

    /// The local-index backend this handle uses (`json` by default, `sqlite` opt-in via
    /// `CONCIERGE_INDEX`). Lets the kernel report which backing is live without reaching
    /// into the env again.
    pub fn index_backend(&self) -> crate::index::IndexBackend {
        self.index_backend
    }

    /// Eagerly open (and run the one-time JSON→SQLite import for) the shared index
    /// connection, so the long-lived kernel can hold it warm from startup instead of
    /// paying the lazy open on the first name request. No-op under the JSON backend. The
    /// connection is shared across `MemCli` clones, so this warms the *exact* connection
    /// every later request reuses — one writer per process, as the plan intends.
    pub fn warm_index(&self) -> Result<()> {
        if self.uses_sqlite_index() {
            self.with_index(|_| Ok(()))?;
            // One-time block-metadata backfill for blocks that predate the SQLite backend.
            self.backfill_block_index()?;
            // Fold a grown durable names.log into its snapshot (best-effort, startup only).
            // It rewrites names.json, so it is a name write: under the name-write locks,
            // taken here with the index mutex NOT held (lock order: store locks, then the
            // index mutex inside `with_index`).
            if let Ok(_held) = crate::store_lock::name_write(&self.store_dir()?) {
                if self.claim_authority().is_ok() {
                    let _ = self.compact_names_log();
                }
            }
        }
        Ok(())
    }

    /// Fold the durable `names.log` into `names.json` **from the SQLite authority** when the
    /// log has grown past a threshold, then clear the log — bounding the journal and keeping
    /// recovery-replay fast. Cheap no-op when the log is small. The snapshot is written from
    /// SQLite (the live read index), so it always reflects the full current binding set.
    ///
    /// Decides via a single `metadata` stat (byte size), not by reading the whole file, so it
    /// is cheap enough to call on **every bind** — not just at startup. Without that, a
    /// long-running process that never restarts would grow `names.log` without bound (messaging
    /// binds two names per message), since the durable append path does no inline compaction.
    fn compact_names_log(&self) -> Result<()> {
        // A names.log line is ~80–150 bytes, so 256 KiB ≈ a few thousand bindings between
        // folds — large enough that compaction is rare/amortized, small enough to stay bounded.
        const NAMES_LOG_COMPACT_BYTES: u64 = 256 * 1024;
        let names_path = self.store_dir()?.join("names.json");
        let log_path = names_path.with_extension("log");
        let log_bytes = std::fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
        if log_bytes < NAMES_LOG_COMPACT_BYTES {
            return Ok(());
        }
        let pairs = self.with_index(|index| index.iter_names())?;
        let mut map: HashMap<String, mem::cid::Cid> = HashMap::with_capacity(pairs.len());
        for (name, cid_str) in pairs {
            if let Ok(cid) = cid_str.parse::<mem::cid::Cid>() {
                map.insert(name, cid);
            }
        }
        mem::names::NameIndex::from_map(&names_path, map)
            .compact()
            .map_err(|error| Error::Io(format!("names log compact: {error}")))
    }

    /// Force a rebuild of the **derived** index by deleting its artifacts — `index.db`
    /// (+ WAL/SHM), the turbovec vectors, and the Librarian snapshot. The canonical sources
    /// are untouched: the
    /// content-addressed blocks and the durable `names.log`/`names.json`. On the next open,
    /// names replay from `names.log`, `block_index` backfills from the blocks, and the vector
    /// index re-embeds. Run with the kernel stopped (it drops this handle's connection first,
    /// but a separate running process would still hold its own). Returns the removed paths.
    pub fn rebuild_index(&self) -> Result<Vec<String>> {
        // Drop our cached connection so the DB file can be removed cleanly.
        if let Ok(mut slot) = self.index.lock() {
            *slot = None;
        }
        let dir = self.store_dir()?;
        let derived = [
            "index.db",
            "index.db-wal",
            "index.db-shm",
            "vectors.tvim",
            "vectors.tvmap.json",
            // The Librarian metadata snapshot is also derived; drop it so the rebuild is clean
            // (a stale snapshot would otherwise be ignored only because its `.tvim` is gone).
            "index-snapshot.json",
        ];
        let mut removed = Vec::new();
        for name in derived {
            let path = dir.join(name);
            match std::fs::remove_file(&path) {
                Ok(()) => removed.push(path.display().to_string()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(Error::Io(format!("rebuild: remove {name}: {error}"))),
            }
        }
        Ok(removed)
    }

    /// One-time backfill of `block_index` for blocks that predate the SQLite backend (or were
    /// written before metadata indexing existed). Idempotent via the `blocks_backfilled` meta
    /// flag; on-put indexing keeps it current thereafter. Enumerates the **same content scope
    /// the Librarian indexes** (`scope_all`), so the resulting SQL graph matches the in-memory
    /// one used for PageRank. Returns the number of blocks (re)indexed.
    pub fn backfill_block_index(&self) -> Result<usize> {
        if !self.uses_sqlite_index() {
            return Ok(0);
        }
        if self
            .with_index(|index| index.meta_get("blocks_backfilled"))?
            .as_deref()
            == Some("1")
        {
            return Ok(0);
        }
        // Fetch the whole content scope in ONE store open (`get_many`) instead of re-opening
        // the store per block — backfill over a large store was O(nodes) opens otherwise.
        let cids: Vec<Cid> = crate::retrieval::scope_all(self)?
            .into_iter()
            .map(Cid)
            .collect();
        let records = self.get_many(&cids)?;
        let mut count = 0usize;
        for cid in &cids {
            // Best-effort per block: a non-record (HAMT internal node, ciphertext) is absent
            // from `records` and simply isn't indexed. The block stays canonical regardless.
            if let Some(record) = records.get(&cid.0) {
                if self.index_record_meta(cid, record).is_ok() {
                    count += 1;
                }
            }
        }
        self.with_index(|index| index.meta_set("blocks_backfilled", "1"))?;
        Ok(count)
    }

    /// Run `f` with the cached SQLite index handle, lazily opening it (and running the
    /// one-time JSON→SQLite name import) on first use. The handle is shared across clones
    /// via the `Arc`, so the kernel keeps one warm connection across request threads.
    fn with_index<T>(&self, f: impl FnOnce(&crate::index::IndexDb) -> Result<T>) -> Result<T> {
        let mut slot = self
            .index
            .lock()
            .map_err(|_| Error::Io("index handle lock poisoned".to_string()))?;
        if slot.is_none() {
            let index = self.open_index()?;
            self.ensure_names_imported(&index)?;
            *slot = Some(index);
        }
        f(slot.as_ref().expect("index handle was just opened"))
    }

    /// Build a store whose name index is hydrated from SQLite — used only by GC, so its
    /// named roots come from `name_index` (never a now-frozen `names.json`). The general
    /// [`open_store`](Self::open_store) leaves the names empty under the SQLite backend.
    fn open_store_with_index_names(
        &self,
    ) -> Result<mem::store::Store<mem::blockstore::LocalBlocks>> {
        let root = self.working_dir.join(self.config()?.store.root);
        let blocks = mem::blockstore::LocalBlocks::new(root.join("blocks"));
        let names_path = root.join("names.json");
        let pairs = self.with_index(|index| index.iter_names())?;
        let mut map: HashMap<String, mem::cid::Cid> = HashMap::with_capacity(pairs.len());
        for (name, cid_str) in pairs {
            if let Ok(cid) = cid_str.parse::<mem::cid::Cid>() {
                map.insert(name, cid);
            }
        }
        Ok(mem::store::Store::new(
            blocks,
            mem::names::NameIndex::from_map(names_path, map),
        ))
    }

    /// Populate `block_index` for a freshly-put block (Phase 2). Gated on the SQLite backend
    /// and **best-effort**: the block is already canonical in the blockstore, so a metadata
    /// failure never fails the put — Phase 4's watermark/recovery reconciles a miss.
    fn index_block_on_put(&self, cid: &Cid) -> Result<()> {
        if !self.uses_sqlite_index() {
            return Ok(());
        }
        let record = self.get(&CidOrName::Cid(cid.clone()))?;
        self.index_record_meta(cid, &record)
    }

    /// Extract one record's metadata and upsert it into `block_index`. Shared by the on-put
    /// path and the batched backfill so both index **identically** — kind/created_at, the
    /// canonical searchable text (the same `searchable_text` the Librarian embeds), and the
    /// outbound links via the same `links_from_record_json` extraction. Tombstones are skipped.
    /// Callers gate on `uses_sqlite_index` before calling.
    fn index_record_meta(&self, cid: &Cid, record: &Record) -> Result<()> {
        let Record::Live {
            kind, body_json, ..
        } = record
        else {
            return Ok(());
        };
        // `created_at` is top-level in the record JSON (MemRecord.created_at).
        let created_at = serde_json::from_str::<serde_json::Value>(body_json)
            .ok()
            .and_then(|value| value.get("created_at").and_then(serde_json::Value::as_u64))
            .map(|t| t as i64);
        // Record the canonical searchable text (all string leaves, CIDs skipped) — the exact
        // text the Librarian embeds — so Phase 3's embed worker can trust `block_index.text`.
        let text = crate::retrieval::searchable_text(body_json);
        let text = (!text.trim().is_empty()).then_some(text);
        let links: Vec<String> = self
            .links_from_record_json(body_json)
            .unwrap_or_default()
            .into_iter()
            .map(|link| link.0)
            .collect();
        let links_json = serde_json::to_string(&links)
            .map_err(|e| Error::Io(format!("index: serialize links: {e}")))?;
        self.with_index(|index| {
            index.upsert_block(&cid.0, kind, created_at, text.as_deref(), Some(&links_json))
        })
    }

    /// Open the `mem` store in-process, rooted at the same `.concierge` path the
    /// CLI used (`working_dir` + the config's store root). Built per call to
    /// mirror the CLI's load→op→persist model — `NameIndex` writes atomically, so
    /// concurrent writers stay safe (central-store discipline). `config()` already
    /// fails with `StoreNotFound` when `working_dir` is absent.
    fn open_store(&self) -> Result<mem::store::Store<mem::blockstore::LocalBlocks>> {
        let root = self.working_dir.join(self.config()?.store.root);
        let blocks = mem::blockstore::LocalBlocks::new(root.join("blocks"));
        let names_path = root.join("names.json");

        // Under the SQLite backend, names live in the index, not `names.json`. Every name
        // read/write is routed there (resolve/bind/unbind/names), and GC uses
        // `open_store_with_index_names`, so this store's NameIndex is intentionally **empty**
        // — and we skip parsing `names.json` entirely (the per-op lag this phase removes).
        if self.uses_sqlite_index() {
            return Ok(mem::store::Store::new(
                blocks,
                mem::names::NameIndex::from_map(names_path, HashMap::new()),
            ));
        }

        let log_path = names_path.with_extension("log");
        let fp = Self::names_fingerprint(&names_path, &log_path);

        // Warm cache: if neither the snapshot nor the log changed since we last parsed, build
        // the index from the cached map (a cheap clone) instead of re-reading + re-parsing the
        // whole index on every request. This is what keeps the long-lived kernel's reads fast.
        if let Ok(cache) = self.names_cache.lock() {
            if let Some(entry) = cache.as_ref() {
                if entry.fingerprint == fp {
                    let names = mem::names::NameIndex::from_map(names_path, entry.map.clone());
                    return Ok(mem::store::Store::new(blocks, names));
                }
            }
        }

        // Miss: parse the snapshot + replay the log once. Cache the result only if the files
        // didn't change while we were loading (a concurrent write — or our own compaction
        // inside `load` — bumps the fingerprint, so we just re-parse next time rather than
        // ever caching a stale map).
        let names = mem::names::NameIndex::load(&names_path)
            .map_err(|e| Error::Io(format!("open names index: {e}")))?;
        let fp_after = Self::names_fingerprint(&names_path, &log_path);
        if fp_after == fp {
            if let Ok(mut cache) = self.names_cache.lock() {
                *cache = Some(NamesCache {
                    fingerprint: fp,
                    map: names.snapshot_map().clone(),
                });
            }
        }
        Ok(mem::store::Store::new(blocks, names))
    }

    /// Cheap change-detector for the name index: the modified-time and byte length of the
    /// snapshot and the append-only log. An append changes the log's length even if the
    /// filesystem's mtime resolution is coarse, so a write can never go unnoticed.
    fn names_fingerprint(
        snapshot: &std::path::Path,
        log: &std::path::Path,
    ) -> (Option<SystemTime>, u64, Option<SystemTime>, u64) {
        let (snap_mtime, snap_len) = Self::file_fingerprint(snapshot);
        let (log_mtime, log_len) = Self::file_fingerprint(log);
        (snap_mtime, snap_len, log_mtime, log_len)
    }

    fn file_fingerprint(path: &std::path::Path) -> (Option<SystemTime>, u64) {
        match std::fs::metadata(path) {
            Ok(meta) => (meta.modified().ok(), meta.len()),
            Err(_) => (None, 0),
        }
    }

    /// A `LocalBlocks` over this store's block dir, for the day-tier HAMT (which
    /// operates on raw content-addressed blocks rather than the typed `Store`).
    fn blockstore(&self) -> Result<mem::blockstore::LocalBlocks> {
        Ok(mem::blockstore::LocalBlocks::new(self.blocks_dir()?))
    }

    /// The `(event_key, record CID)` pairs recorded in `date`'s day HAMT — for the
    /// explorer to fan a day out to its events (Phase A.5). Empty if no day root is
    /// bound for that date. Order is by key hash, not insertion.
    pub fn day_events(&self, date: &str) -> Result<Vec<(String, Cid)>> {
        let day_name = format!("day-{date}");
        let Some(hamt_root) = self.day_hamt_root(&day_name)? else {
            return Ok(Vec::new());
        };
        let blocks = self.blockstore()?;
        let hamt: mem::hamt::Hamt<_, mem::cid::Cid> = mem::hamt::Hamt::load(&blocks, &hamt_root)
            .map_err(|e| Error::Io(format!("load day hamt: {e}")))?;
        let mut out = Vec::new();
        hamt.for_each(|key, cid| {
            out.push((
                String::from_utf8_lossy(key).into_owned(),
                Cid(cid.to_string()),
            ));
            Ok(())
        })
        .map_err(|e| Error::Io(format!("hamt iterate: {e}")))?;
        Ok(out)
    }

    /// The HAMT root CID inside the currently-bound `DayIndex` for `day_name`, or
    /// `None` if no day root is bound yet.
    fn day_hamt_root(&self, day_name: &str) -> Result<Option<mem::cid::Cid>> {
        let day_cid = match self.resolve(day_name) {
            Ok(cid) => cid,
            Err(Error::NameUnbound(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        let body_json = match self.get(&CidOrName::Cid(day_cid))? {
            Record::Live { body_json, .. } => body_json,
            Record::Tombstone { .. } => return Ok(None),
        };
        let value: serde_json::Value = serde_json::from_str(&body_json)
            .map_err(|e| Error::Io(format!("parse day index: {e}")))?;
        let events = value
            .get("body")
            .and_then(|body| body.get("events"))
            .ok_or_else(|| Error::Io("day index missing events link".to_string()))?;
        let core_cid = cid_from_link(events)?;
        let parsed: mem::cid::Cid = core_cid
            .0
            .parse()
            .map_err(|e| Error::CidNotFound(format!("invalid day hamt cid {}: {e}", core_cid.0)))?;
        Ok(Some(parsed))
    }

    /// Read a block's raw bytes from the store by CID.
    pub(crate) fn read_block(&self, cid: &Cid) -> Result<Vec<u8>> {
        let path = self.blocks_dir()?.join(&cid.0);
        std::fs::read(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => Error::CidNotFound(cid.0.clone()),
            _ => Error::Io(format!("read block {}: {e}", cid.0)),
        })
    }

    /// Store an already content-addressed raw block after verifying its CID.
    /// Capability-encrypted blocks use this path so they remain interoperable
    /// with CAR/Kubo while staying opaque to the plaintext `mem` decoder.
    pub(crate) fn store_verified_raw_block(&self, cid: &Cid, bytes: &[u8]) -> Result<()> {
        let parsed = to_ipld_cid(cid)?;
        crate::car::verify_block(&parsed, bytes)?;
        let blocks_dir = self.blocks_dir()?;
        std::fs::create_dir_all(&blocks_dir)
            .map_err(|error| Error::Io(format!("create blocks dir: {error}")))?;
        let path = blocks_dir.join(&cid.0);
        if path
            .try_exists()
            .map_err(|error| Error::Io(format!("inspect raw block {}: {error}", cid.0)))?
        {
            let existing = std::fs::read(&path)
                .map_err(|error| Error::Io(format!("read raw block {}: {error}", cid.0)))?;
            if existing != bytes {
                return Err(Error::SecurityPolicy(format!(
                    "existing block bytes do not match verified CID {}",
                    cid.0
                )));
            }
            return Ok(());
        }
        std::fs::write(&path, bytes)
            .map_err(|error| Error::Io(format!("write raw block {}: {error}", cid.0)))
    }

    /// Export the subgraph reachable from `root` as CARv1 bytes (root in the
    /// header). Blocks are the store's own bytes, so their CIDs are preserved.
    pub(crate) fn export_car(&self, root: &Cid) -> Result<Vec<u8>> {
        let cids = self.walk(root)?;
        let mut blocks = Vec::with_capacity(cids.len());
        for cid in &cids {
            blocks.push((to_ipld_cid(cid)?, self.read_block(cid)?));
        }
        crate::car::build_car(&to_ipld_cid(root)?, &blocks)
    }

    /// Write the exact reviewed plaintext-CAR plan while holding the
    /// cross-process policy lock through the filesystem egress.
    pub fn write_reviewed_plaintext_car(
        &self,
        reviewed: &crate::egress::EgressPlan,
        path: &std::path::Path,
    ) -> Result<u64> {
        if reviewed.operation != crate::egress::EgressOperation::PlaintextCarExport {
            return Err(Error::EgressPlanChanged(
                "reviewed plan is not a plaintext CAR export".to_string(),
            ));
        }
        if reviewed.backend != "local-file" || reviewed.backend_target != path.display().to_string()
        {
            return Err(Error::EgressPlanChanged(
                "reviewed plaintext export destination changed".to_string(),
            ));
        }
        self.execute_approved_egress(reviewed, |approved| {
            let car = self.export_car(&approved.root)?;
            std::fs::write(path, &car)
                .map_err(|error| Error::Io(format!("write plaintext CAR: {error}")))?;
            Ok(car.len() as u64)
        })
    }

    /// The CIDs and total block byte size a CAR for `root` would contain — the
    /// dry-run / manifest preview, computed without writing anything.
    /// Same reachable set as [`Binding::walk`] (the record-link closure, erroring
    /// on a tombstone or missing block within it) but fetched with one batched
    /// `get_many` per BFS level instead of one lookup per node. The set
    /// is identical; only the order differs, which is safe because every consumer
    /// (manifest digest, byte total, block shipping) is order-independent.
    pub(crate) fn walk_batched(&self, root: &Cid) -> Result<Vec<Cid>> {
        let mut visited: BTreeSet<Cid> = BTreeSet::new();
        let mut out: Vec<Cid> = Vec::new();
        visited.insert(root.clone());
        let mut frontier: Vec<Cid> = vec![root.clone()];
        while !frontier.is_empty() {
            let level = std::mem::take(&mut frontier);
            let fetched = self.get_many(&level)?;
            for cid in &level {
                match fetched.get(&cid.0) {
                    Some(Record::Live { body_json, .. }) => {
                        out.push(cid.clone());
                        for child in self.record_links(body_json)? {
                            if visited.insert(child.clone()) {
                                frontier.push(child);
                            }
                        }
                    }
                    Some(Record::Tombstone { receipt_json, .. }) => {
                        return Err(Error::Tombstoned(receipt_json.clone()));
                    }
                    // `get_many` omits a CID it could not read; `walk` would have
                    // surfaced that as a hard error, so preserve the strictness.
                    None => return Err(Error::CidNotFound(cid.0.clone())),
                }
            }
        }
        Ok(out)
    }

    pub fn export_car_manifest(&self, root: &Cid) -> Result<(Vec<Cid>, u64)> {
        let cids = self.walk_batched(root)?;
        let mut total: u64 = 0;
        for cid in &cids {
            total += self.read_block(cid)?.len() as u64;
        }
        Ok((cids, total))
    }

    /// Import CARv1 bytes: **verify every block's CID**, write the blocks into
    /// the store, bind the root under `name`, and return the root CID. A tampered
    /// block aborts the import before anything is written or bound.
    pub fn import_car(&self, car: &[u8], name: &str) -> Result<Cid> {
        let (roots, blocks) = crate::car::read_car_verified(car)?;
        let root = roots
            .first()
            .ok_or_else(|| Error::Io("CAR has no root in its header".to_string()))?;
        self.import_verified_car(root, &blocks, name)
    }

    /// Import a signed share: verify the signer before accepting the root.
    pub fn import_signed_car(
        &self,
        car: &[u8],
        name: &str,
        agent_id: &str,
        signature: &str,
    ) -> Result<Cid> {
        let (roots, blocks) = crate::car::read_car_verified(car)?;
        let root = roots
            .first()
            .ok_or_else(|| Error::Io("CAR has no root in its header".to_string()))?;
        let root_cid = Cid(root.to_string());

        let book = self.social_book()?;
        if !book.is_following(agent_id) {
            return Err(Error::Io(format!(
                "unknown signer `{agent_id}` is not on the follow list"
            )));
        }
        if !self.verify_share(&root_cid, agent_id, signature)? {
            return Err(Error::Io(format!(
                "share signature did not verify for `{agent_id}`"
            )));
        }

        let imported_root = self.import_verified_car(root, &blocks, name)?;
        self.record_shared_with_me(agent_id, &imported_root, signature)?;
        Ok(imported_root)
    }

    /// The publishing backends compiled into this build, with their
    /// requirements manifest for display.
    pub fn list_backends(&self) -> Result<Vec<BackendInfo>> {
        Ok(available_backends(&self.config()?))
    }

    /// Every name → CID binding in the store (the names browser source).
    pub fn names(&self) -> Result<Vec<(String, Cid)>> {
        if self.uses_sqlite_index() {
            return self.with_index(|index| {
                Ok(index
                    .iter_names()?
                    .into_iter()
                    .map(|(name, cid)| (name, Cid(cid)))
                    .collect())
            });
        }
        let store = self.open_store()?;
        Ok(store
            .names()
            .map(|(name, cid)| (name.to_string(), Cid(cid.to_string())))
            .collect())
    }

    /// The direct outbound links of a record (its edges + structural link fields)
    /// — the clickable references in the record viewer.
    pub fn outbound_links(&self, cid: &Cid) -> Result<Vec<Cid>> {
        match self.get(&CidOrName::Cid(cid.clone()))? {
            Record::Live { body_json, .. } => self.record_links(&body_json),
            Record::Tombstone { .. } => Ok(Vec::new()),
        }
    }

    /// The direct outbound links of a record whose JSON is already in hand — the
    /// same result as [`Self::outbound_links`] but with no `mem` round-trip.
    /// Callers that have just fetched a record (e.g. via [`Self::get_many`]) use
    /// this to avoid re-`get`ting it.
    pub fn links_from_record_json(&self, record_json: &str) -> Result<Vec<Cid>> {
        self.record_links(record_json)
    }

    /// Fetch many records against a single in-process store. The block/name
    /// indexes load once and each CID is looked up directly, so building a
    /// whole-store graph costs one store open instead of one spawn per node.
    /// Tombstoned CIDs are returned alongside live ones; CIDs that fail to
    /// parse/look up are dropped. Order is not guaranteed, so the result is keyed
    /// by CID string.
    pub fn get_many(&self, cids: &[Cid]) -> Result<std::collections::HashMap<String, Record>> {
        use std::collections::HashMap;
        if cids.is_empty() {
            return Ok(HashMap::new());
        }
        let store = self.open_store()?;
        let mut out = HashMap::with_capacity(cids.len());
        for cid in cids {
            let Ok(parsed) = cid.0.parse::<mem::cid::Cid>() else {
                continue; // unparseable CID: omit (matches the old "error" entry)
            };
            match store.lookup(&parsed) {
                Ok(mem::store::Lookup::Present(record)) => {
                    let Ok(body_json) = serde_json::to_string_pretty(&record) else {
                        continue;
                    };
                    if let Ok(parsed_record) = self.parse_live_record(&body_json, cid.clone()) {
                        out.insert(cid.0.clone(), parsed_record);
                    }
                }
                Ok(mem::store::Lookup::Pruned(t)) => {
                    let receipt_json = format_receipt(cid, &t);
                    out.insert(
                        cid.0.clone(),
                        Record::Tombstone {
                            cid: cid.clone(),
                            receipt_json,
                        },
                    );
                }
                Err(_) => {} // missing / undecodable: omitted from the map
            }
        }
        Ok(out)
    }

    /// The union of every CID reachable from `roots`, computed at the block level
    /// with a SINGLE store open (no per-node re-open). This is the cheap path the
    /// `store_stats` rail uses, exposed for the search indexer: calling `walk` per
    /// root re-opens the store (and re-parses `names.json`) for every node, which
    /// is O(nodes) store opens — minutes on a large store. This is one open total.
    pub fn reachable_union(&self, roots: &[Cid]) -> Result<std::collections::HashSet<String>> {
        Ok(self
            .reachable_blocks(roots)?
            .iter()
            .map(|cid| cid.to_string())
            .collect())
    }

    /// The blocks behind [`Self::reachable_union`]: each read once, however many roots
    /// share it, and the tombstone ledger (tens of megabytes on an old store) read at
    /// most once, when the first missing block is met.
    fn reachable_blocks<'a>(
        &self,
        roots: impl IntoIterator<Item = &'a Cid>,
    ) -> Result<std::collections::HashSet<mem::cid::Cid>> {
        let blocks = self.blockstore()?;
        let ledger = std::cell::OnceCell::new();
        Ok(mem::dag::reachable_union(
            &blocks,
            roots.into_iter().filter_map(|root| root.0.parse().ok()),
            |cid| {
                ledger
                    .get_or_init(|| blocks.load_tombstones().ok())
                    .as_ref()
                    .is_some_and(|tombstones| tombstones.contains(cid))
            },
        ))
    }

    /// The last counted stats, if they may still be shown for `fingerprint`.
    fn cached_stats(&self, fingerprint: &StatsFingerprint) -> Option<StoreStats> {
        let cache = self.stats_cache.lock().ok()?;
        let entry = cache.as_ref()?;
        entry.still_good(fingerprint).then(|| entry.stats.clone())
    }

    /// The last stats, however old, if counting them was slow.
    fn slow_stats(&self) -> Option<StoreStats> {
        let cache = self.stats_cache.lock().ok()?;
        let entry = cache.as_ref()?;
        (!StatsCache::reuse_for(entry.took).is_zero()).then(|| entry.stats.clone())
    }

    /// Store / DAG metrics for the explorer's stats rail.
    ///
    /// Only the first slow count is waited for. The window gives the kernel twenty
    /// seconds and then counts the whole store itself, so once there are stats, they are
    /// returned at once and a new count runs beside them.
    pub fn store_stats(&self) -> Result<StoreStats> {
        if let Some(stats) = self.cached_stats(&self.stats_fingerprint()?) {
            return Ok(stats);
        }
        if let Some(stats) = self.slow_stats() {
            let mem = self.clone();
            std::thread::spawn(move || {
                // Somebody is counting already: theirs will do.
                let Ok(_counting) = mem.stats_count.try_lock() else {
                    return;
                };
                if mem.count_stats_if_changed().is_err() {
                    // The next caller counts in person and is told what is wrong.
                    if let Ok(mut cache) = mem.stats_cache.lock() {
                        *cache = None;
                    }
                }
            });
            return Ok(stats);
        }
        // One count at a time: whoever waited here takes the result of the one before.
        let _counting = self.stats_count.lock().unwrap_or_else(|e| e.into_inner());
        self.count_stats_if_changed()
    }

    fn stats_fingerprint(&self) -> Result<StatsFingerprint> {
        let store_root = self.store_dir()?;
        Ok((
            Self::names_fingerprint(
                &store_root.join("names.json"),
                &store_root.join("names.log"),
            ),
            Self::file_fingerprint(&self.blocks_dir()?),
            Self::file_fingerprint(&store_root.join("tombstones.json")),
        ))
    }

    /// Count the store, unless the last stats still hold. The caller holds `stats_count`.
    fn count_stats_if_changed(&self) -> Result<StoreStats> {
        // Taken before the count: a change during it must not pass for counted.
        let fingerprint = self.stats_fingerprint()?;
        if let Some(stats) = self.cached_stats(&fingerprint) {
            return Ok(stats);
        }
        let blocks_dir = self.blocks_dir()?;
        let tomb_path = self.store_dir()?.join("tombstones.json");
        let started = Instant::now();

        let names = self.names()?;
        let blocks = std::fs::read_dir(&blocks_dir)
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.file_type().is_ok_and(|kind| kind.is_file()))
                    .count()
            })
            .unwrap_or(0);
        // Reachable = the union of every named root's subgraph, computed at the
        // block level in-process (no record bodies, no spawn). Every bound name
        // is a root. This is the expensive part the cache above protects.
        let reachable = self.reachable_blocks(names.iter().map(|(_name, root)| root))?;
        let tombstones = std::fs::read_to_string(&tomb_path)
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .map(|v| match v {
                serde_json::Value::Array(a) => a.len(),
                serde_json::Value::Object(o) => o.len(),
                _ => 0,
            })
            .unwrap_or(0);
        let stats = StoreStats {
            names: names.len(),
            blocks,
            reachable: reachable.len(),
            orphans: blocks.saturating_sub(reachable.len()),
            tombstones,
        };
        if let Ok(mut cache) = self.stats_cache.lock() {
            *cache = Some(StatsCache {
                fingerprint,
                stats: stats.clone(),
                counted_at: Instant::now(),
                took: started.elapsed(),
            });
        }
        Ok(stats)
    }

    fn import_verified_car(
        &self,
        root: &cid::Cid,
        blocks: &[(cid::Cid, Vec<u8>)],
        name: &str,
    ) -> Result<Cid> {
        let blocks_dir = self.blocks_dir()?;
        std::fs::create_dir_all(&blocks_dir)
            .map_err(|e| Error::Io(format!("create blocks dir: {e}")))?;
        for (cid, data) in blocks {
            std::fs::write(blocks_dir.join(cid.to_string()), data)
                .map_err(|e| Error::Io(format!("write block {cid}: {e}")))?;
        }
        let root_cid = Cid(root.to_string());
        self.bind(name, &root_cid)?;
        Ok(root_cid)
    }

    fn record_latest_share(&self, receipt: &PublishReceipt, root: &Cid) -> Result<()> {
        let payload = serde_json::json!({
            "agent_id": receipt.agent_id,
            "root": cid_to_json(root)?,
            "signature": receipt.signature,
            "published_at": receipt.unix_time,
        });
        let cid = self.put_node(&Node {
            kind: "memory".to_string(),
            fields_json: serde_json::to_string(&serde_json::json!({
                "text": payload.to_string(),
                "kind": "reference",
            }))
            .map_err(|e| Error::Io(format!("serialize share pointer: {e}")))?,
        })?;
        self.bind(&latest_share_name(&receipt.agent_id), &cid)
    }

    fn record_shared_with_me(&self, agent_id: &str, root: &Cid, signature: &str) -> Result<()> {
        let payload = serde_json::json!({
            "agent_id": agent_id,
            "root": cid_to_json(root)?,
            "signature": signature,
            "received_at": now_secs(),
        });
        let cid = self.put_node(&Node {
            kind: "memory".to_string(),
            fields_json: serde_json::to_string(&serde_json::json!({
                "text": payload.to_string(),
                "kind": "reference",
            }))
            .map_err(|e| Error::Io(format!("serialize incoming share: {e}")))?,
        })?;
        self.bind(&shared_with_me_name(agent_id), &cid)
    }
}

#[derive(Debug, serde::Deserialize)]
struct SharePointerBody {
    agent_id: String,
    root: serde_json::Value,
    signature: String,
}

fn parse_share_pointer(body_json: &str) -> Result<(String, Cid, String)> {
    let value: serde_json::Value = serde_json::from_str(body_json)
        .map_err(|e| Error::Io(format!("parse share pointer JSON: {e}")))?;
    let body = value
        .get("body")
        .ok_or_else(|| Error::Io("share pointer JSON missing body".to_string()))?;
    let text = body
        .get("text")
        .and_then(|v| v.as_str())
        .ok_or_else(|| Error::Io("share pointer JSON missing text".to_string()))?;
    let pointer: SharePointerBody = serde_json::from_str(text)
        .map_err(|e| Error::Io(format!("parse share pointer body: {e}")))?;
    Ok((
        pointer.agent_id,
        cid_from_link(&pointer.root)?,
        pointer.signature,
    ))
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Days from the Unix epoch to a civil date (Howard Hinnant's algorithm).
/// Deterministic; no wall clock.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// The deterministic `created_at` for a calendar manifest: midnight UTC of the
/// **start of the period** it represents (a month `YYYY-MM` → its 1st; a year
/// `YYYY` → Jan 1). A derived manifest's timestamp is a function of *which period
/// it indexes*, not of when it happened to be rebuilt — so re-deriving it yields
/// an identical CID (idempotent rollup).
fn period_start_unix(label: &str) -> u64 {
    let mut parts = label.split('-');
    let year: i64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(1970);
    let month: i64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(1);
    (days_from_civil(year, month, 1).max(0) as u64) * 86_400
}

/// What a strict bind expects the name to be bound to just before it writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindExpect {
    /// Whatever it is now.
    Any,
    /// Not bound at all.
    Absent,
    /// Bound to exactly this CID.
    Current(Cid),
}

fn parse_cid(cid: &Cid) -> Result<mem::cid::Cid> {
    cid.0
        .parse()
        .map_err(|e| Error::CidNotFound(format!("invalid cid {}: {e}", cid.0)))
}

impl MemCli {
    /// Bind `name` to `cid` only if the record is in the store and the name is bound
    /// as `expect` says, all in one step that neither the clean-up nor another name
    /// write can enter (store_lock.rs).
    ///
    /// * [`Error::RecordMissing`]: the record is not on disk (the clean-up may have
    ///   removed it since it was written). Nothing was changed. Writing the same
    ///   content again restores the same CID, and the bind can be retried.
    /// * [`Error::BindConflict`]: the name is not bound as expected. Nothing was changed.
    ///
    /// Once this returns `Ok`, the name keeps the record through every later clean-up:
    /// a clean-up cannot have been running between the check and the write, and one
    /// that starts afterwards reads the name.
    pub fn bind_checked(&self, name: &str, cid: &Cid, expect: &BindExpect) -> Result<()> {
        let parsed = parse_cid(cid)?;
        let wanted = match expect {
            BindExpect::Current(current) => Some(parse_cid(current)?.to_string()),
            _ => None,
        };
        let _held = crate::store_lock::name_write(&self.store_dir()?)?;
        self.claim_authority()?;
        let present = mem::blockstore::Blockstore::has(&self.blockstore()?, &parsed)
            .map_err(|e| Error::Io(format!("look for record {parsed}: {e}")))?;
        if !present {
            return Err(Error::RecordMissing(parsed.to_string()));
        }
        let found = match self.resolve_fresh(name) {
            Ok(cid) => Some(parse_cid(&cid)?.to_string()),
            Err(Error::NameUnbound(_)) => None,
            Err(error) => return Err(error),
        };
        let conflict = |expected: String| Error::BindConflict {
            name: name.to_string(),
            expected,
            found: found.clone().unwrap_or_else(|| "not bound".to_string()),
        };
        match expect {
            BindExpect::Any => {}
            BindExpect::Absent if found.is_some() => return Err(conflict("not bound".to_string())),
            BindExpect::Absent => {}
            BindExpect::Current(_) if found != wanted => {
                return Err(conflict(wanted.unwrap_or_default()))
            }
            BindExpect::Current(_) => {}
        }
        self.bind_locked(name, &parsed)
    }

    /// Check, with a store lock held, that this handle's name backend is the one that
    /// keeps this store's names; called on every name write and every clean-up.
    ///
    /// * no marker yet: this handle's backend becomes the store's (first use);
    /// * the marker names this backend: nothing to do;
    /// * the marker says json and this handle is SQLite: the store passes to SQLite.
    ///   The index is made to hold exactly the names the JSON files hold now, and
    ///   then the marker is written. If that stops part-way the marker still says
    ///   json and the same step runs again next time;
    /// * the marker says sqlite and this handle is JSON: refused. There is no way back;
    /// * the marker cannot be read or says something else: refused.
    ///
    /// The caller's lock keeps every other name write and clean-up out meanwhile.
    pub(crate) fn claim_authority(&self) -> Result<()> {
        use crate::store_lock::Authority;
        let dir = self.store_dir()?;
        let mine = if self.uses_sqlite_index() {
            Authority::Sqlite
        } else {
            Authority::Json
        };
        match (crate::store_lock::authority(&dir)?, mine) {
            (Some(theirs), mine) if theirs == mine => Ok(()),
            // The names files hold every bind either backend ever made (the SQLite
            // backend journals each of its own there too), so a JSON handle adopting
            // an unmarked store already reads all of them.
            (None, Authority::Json) => crate::store_lock::set_authority(&dir, Authority::Json),
            // An unmarked store adopted by SQLite. An index.db may already be there,
            // filled by an import made at some earlier open; it is a copy, possibly
            // an old one, and is NOT taken as the names merely because it exists
            // (CK326-R2). The names files decide, name by name; see `adopt_names`.
            (None, Authority::Sqlite) => {
                self.adopt_names(false)?;
                crate::store_lock::set_authority(&dir, Authority::Sqlite)
            }
            (Some(Authority::Json), Authority::Sqlite) => {
                self.adopt_names(true)?;
                crate::store_lock::set_authority(&dir, Authority::Sqlite)
            }
            (Some(_), _) => Err(Error::NameAuthority(
                "this store's names are kept by the SQLite index, and this program is set to the \
                 JSON names files (CONCIERGE_INDEX)"
                    .to_string(),
            )),
        }
    }

    /// Make `name_index` hold the names this store has, as the SQLite backend takes it
    /// over. The caller holds a store lock.
    ///
    /// `json_kept_them` (the marker said json): the names files ARE the names; the
    /// index is made to hold exactly those.
    ///
    /// Otherwise (no marker: a store from before markers, used by either backend or
    /// both): the names files still decide, because every bind by either backend
    /// was appended there, in the order made. One exception, name by name: where the
    /// files bind a name to a record that is NOT in the store and the index holds
    /// another binding for that name, the index's binding is kept. That is the trace
    /// of a SQLite bind that died between its journal line and its commit, whose
    /// record an older clean-up then removed.
    fn adopt_names(&self, json_kept_them: bool) -> Result<()> {
        let mut names = self.json_names_map()?;
        if !json_kept_them {
            let blocks = self.blockstore()?;
            let index: BTreeMap<String, String> = self
                .with_index(|index| index.iter_names())?
                .into_iter()
                .collect();
            for (name, held) in &index {
                let Some(journaled) = names.get(name) else {
                    continue; // unbound in the files after the index copied it
                };
                if journaled == held {
                    continue;
                }
                let parsed = parse_cid(&Cid(journaled.clone()))?;
                let present = mem::blockstore::Blockstore::has(&blocks, &parsed)
                    .map_err(|e| Error::Io(format!("look for record {parsed}: {e}")))?;
                if !present {
                    names.insert(name.clone(), held.clone());
                }
            }
        }
        let pairs: Vec<(String, String)> = names.into_iter().collect();
        self.with_index(|index| {
            index.replace_names(&pairs)?;
            index.mark_names_migrated()
        })
    }

    /// SQLite backend only (the JSON backend's journal IS its names): make names.log say
    /// exactly what `name_index` says, by appending a correcting line for every name
    /// on which they differ. The caller holds the clean-up lock, so no name is being
    /// written meanwhile. How many lines were appended.
    ///
    /// The journal can differ from the index only where a journaled write stopped
    /// between its journal line and its commit (the program died, or the commit failed
    /// and the correcting line could not be written), or where a failed append could
    /// not be cut back out. If this cannot finish, the clean-up does not run.
    pub(crate) fn settle_journal(&self) -> Result<usize> {
        if !self.uses_sqlite_index() {
            return Ok(0);
        }
        let journal = self.json_names_map()?;
        let index: BTreeMap<String, String> = self
            .with_index(|index| index.iter_names())?
            .into_iter()
            .collect();
        let names_path = self.store_dir()?.join("names.json");
        let mut corrected = 0;
        for (name, cid) in &index {
            if journal.get(name) != Some(cid) {
                let parsed = parse_cid(&Cid(cid.clone()))?;
                mem::names::NameIndex::append_bind_to_log(&names_path, name, &parsed)
                    .map_err(|e| Error::Io(format!("names log correction: {e}")))?;
                corrected += 1;
            }
        }
        for name in journal.keys().filter(|name| !index.contains_key(*name)) {
            mem::names::NameIndex::append_unbind_to_log(&names_path, name)
                .map_err(|e| Error::Io(format!("names log correction: {e}")))?;
            corrected += 1;
        }
        Ok(corrected)
    }

    /// Remove a name. The caller holds the name-write locks. `Ok(existed)`.
    /// The same commit rules as [`bind_locked`](Self::bind_locked).
    pub(crate) fn unbind_locked(&self, name: &str) -> Result<bool> {
        if !self.uses_sqlite_index() {
            let mut store = self.open_store()?;
            return store
                .unbind(name)
                .map_err(|e| Error::Io(format!("unbind {name}: {e}")));
        }
        let names_path = self.store_dir()?.join("names.json");
        let earlier = match self.resolve_fresh(name) {
            Ok(cid) => Some(parse_cid(&cid)?),
            Err(Error::NameUnbound(_)) => None,
            Err(error) => return Err(error),
        };
        let journal = || {
            mem::names::NameIndex::append_unbind_to_log(&names_path, name)
                .map_err(|e| Error::Io(format!("names log append: {e}")))
        };
        let removed = self.with_index(|index| Ok(index.unbind_name_journaled(name, journal)))?;
        match removed {
            Ok(existed) => {
                // Bound the durable journal (best-effort; never fails the unbind).
                let _ = self.compact_names_log();
                Ok(existed)
            }
            Err((error, false)) => Err(error),
            Err((error, true)) => {
                let corrected = match &earlier {
                    Some(cid) => mem::names::NameIndex::append_bind_to_log(&names_path, name, cid),
                    None => Ok(()),
                };
                Err(match corrected {
                    Ok(()) => error,
                    Err(_) => Error::Io(format!(
                        "{error}; the name is bound as before, but names.log is one record ahead of the index for {name:?}"
                    )),
                })
            }
        }
    }

    /// The name's binding as the authoritative index has it now.
    fn resolve_fresh(&self, name: &str) -> Result<Cid> {
        if self.uses_sqlite_index() {
            return self.with_index(|index| {
                index
                    .resolve_name(name)?
                    .map(Cid)
                    .ok_or_else(|| Error::NameUnbound(name.to_string()))
            });
        }
        let store = self.open_store()?;
        store
            .resolve(name)
            .map(|cid| Cid(cid.to_string()))
            .map_err(|_| Error::NameUnbound(name.to_string()))
    }

    /// Write the binding. The caller holds the name-write locks (store_lock.rs);
    /// this takes none, so it is safe to call with them held.
    ///
    /// When it returns an error the name is bound as it was before the call. The
    /// exceptions say so in the error's own text: a journal one record ahead (SQLite
    /// branch), and a names log that could be neither written nor put back
    /// (`mem::names::UNCERTAIN`).
    ///
    /// JSON backend: the binding IS one appended, synced line of names.log. Until that
    /// line is written nothing changed; once it is, the bind is done and `Ok`, whether
    /// or not the fold of the log into names.json that may follow succeeds. A line
    /// whose write or sync fails is cut back out of the log.
    ///
    /// SQLite backend: `name_index` is what `resolve` and the clean-up read, so its
    /// commit is the commit point. names.log is the durable journal a lost index.db is
    /// rebuilt from. Inside one SQLite transaction: write the row, append the journal
    /// line, commit.
    ///   * the row or the journal append fails: rolled back, nothing changed;
    ///   * the commit fails after the journal line was written: a correcting line (the
    ///     earlier binding, or an unbind) is appended so the journal agrees again; if
    ///     that also fails the error says the journal is one record ahead;
    ///   * the program dies between the journal line and the commit: the journal is one
    ///     record ahead of the index. Reads and the clean-up use the index, so they see
    ///     the earlier binding. That bind never answered, so either outcome is a true
    ///     one; what must not happen is a name left on a swept record, and
    ///     [`settle_journal`](Self::settle_journal) sees to that: every clean-up first
    ///     makes the journal say what the index says, and only then sweeps. A rebuild
    ///     of the index BEFORE the next clean-up replays the journal and so completes
    ///     that bind (its record is still there, nothing having swept it); a rebuild
    ///     AFTER it finds the journal already corrected.
    pub(crate) fn bind_locked(&self, name: &str, parsed: &mem::cid::Cid) -> Result<()> {
        if self.uses_sqlite_index() {
            let names_path = self.store_dir()?.join("names.json");
            let earlier = match self.resolve_fresh(name) {
                Ok(cid) => Some(parse_cid(&cid)?),
                Err(Error::NameUnbound(_)) => None,
                Err(error) => return Err(error),
            };
            let journal = || {
                mem::names::NameIndex::append_bind_to_log(&names_path, name, parsed)
                    .map_err(|e| Error::Io(format!("names log append: {e}")))
            };
            let written = self.with_index(|index| {
                Ok(index.bind_name_journaled(name, &parsed.to_string(), journal))
            })?;
            if let Err((error, journaled)) = written {
                if !journaled {
                    return Err(error);
                }
                let corrected = match &earlier {
                    Some(cid) => mem::names::NameIndex::append_bind_to_log(&names_path, name, cid),
                    None => mem::names::NameIndex::append_unbind_to_log(&names_path, name),
                };
                return Err(match corrected {
                    Ok(()) => error,
                    Err(_) => Error::Io(format!(
                        "{error}; the name is bound as before, but names.log is one record ahead of the index for {name:?}"
                    )),
                });
            }
            // Bound the durable journal: fold it into names.json once it grows large enough
            // (best-effort — a failure here never fails the bind, and startup compacts too).
            let _ = self.compact_names_log();
            // Match the JSON path's observability: `store.bind` emits this trace line, so
            // the SQLite path must too (it is a stderr observer only — never behaviour).
            mem::trace::bind(name, parsed);
            return Ok(());
        }
        let mut store = self.open_store()?;
        store
            .bind(name, *parsed)
            .map_err(|e| Error::Io(format!("bind {name}: {e}")))
    }
}

impl CoreBinding for MemCli {
    fn put_node(&self, node: &Node) -> Result<Cid> {
        let mut value: serde_json::Value = serde_json::from_str(&node.fields_json)
            .map_err(|e| Error::Io(format!("node fields_json is not valid JSON: {e}")))?;
        let obj = value
            .as_object_mut()
            .ok_or_else(|| Error::Io("node fields_json must be a JSON object".to_string()))?;
        obj.insert(
            "type".to_string(),
            serde_json::Value::String(node.kind.clone()),
        );
        self.put_json_value(value)
    }

    fn put_blob(&self, bytes: &[u8], media_type: &str) -> Result<Cid> {
        let mut map = serde_json::Map::new();
        map.insert(
            "type".to_string(),
            serde_json::Value::String("blob".to_string()),
        );
        map.insert(
            "bytes".to_string(),
            serde_json::Value::Array(
                bytes
                    .iter()
                    .copied()
                    .map(|b| serde_json::Value::Number(serde_json::Number::from(b)))
                    .collect(),
            ),
        );
        map.insert(
            "media_type".to_string(),
            serde_json::Value::String(media_type.to_string()),
        );
        // A blob's identity is its bytes plus media type. Wall-clock metadata
        // would make identical content produce different CIDs across seconds.
        self.put_json_value_at(serde_json::Value::Object(map), 0)
    }

    fn bind(&self, name: &str, cid: &Cid) -> Result<()> {
        // Validate the CID format under either backend (canonicalise before storing).
        let parsed = parse_cid(cid)?;
        // Not while the clean-up runs, and one name write at a time (store_lock.rs).
        let _held = crate::store_lock::name_write(&self.store_dir()?)?;
        self.claim_authority()?;
        self.bind_locked(name, &parsed)
    }

    fn resolve(&self, name: &str) -> Result<Cid> {
        self.resolve_fresh(name)
    }

    fn get(&self, key: &CidOrName) -> Result<Record> {
        let cid = match key {
            CidOrName::Cid(c) => c.clone(),
            CidOrName::Name(n) => self.resolve(n)?,
        };
        let parsed: mem::cid::Cid = cid
            .0
            .parse()
            .map_err(|e| Error::CidNotFound(format!("invalid cid {}: {e}", cid.0)))?;
        // lookup only reads blocks and tombstones. Resolving the key above is the
        // last step that needs names. Cloning the name index here for every row
        // makes both the Memories list and room history quadratic on JSON stores.
        let root = self.store_dir()?;
        let store = mem::store::Store::new(
            mem::blockstore::LocalBlocks::new(root.join("blocks")),
            mem::names::NameIndex::from_map(root.join("names.json"), HashMap::new()),
        );
        match store
            .lookup(&parsed)
            .map_err(|e| Error::CidNotFound(format!("{e}")))?
        {
            mem::store::Lookup::Present(record) => {
                let body_json = serde_json::to_string_pretty(&record)
                    .map_err(|e| Error::Io(format!("serialize record: {e}")))?;
                self.parse_live_record(&body_json, cid)
            }
            mem::store::Lookup::Pruned(t) => {
                let receipt_json = format_receipt(&cid, &t);
                Ok(Record::Tombstone { cid, receipt_json })
            }
        }
    }

    fn checkpoint(&self, label: &str, root: &Cid, parent: Option<&Cid>) -> Result<Cid> {
        let mut map = serde_json::Map::new();
        map.insert(
            "type".to_string(),
            serde_json::Value::String("checkpoint".to_string()),
        );
        map.insert(
            "label".to_string(),
            serde_json::Value::String(label.to_string()),
        );
        map.insert("root".to_string(), cid_to_json(root)?);
        map.insert(
            "parent".to_string(),
            match parent {
                Some(cid) => cid_to_json(cid)?,
                None => serde_json::Value::Null,
            },
        );
        let checkpoint = self.put_json_value(serde_json::Value::Object(map))?;
        self.lock_default_checkpoint(&checkpoint, label)?;
        Ok(checkpoint)
    }

    fn walk(&self, root: &Cid) -> Result<Vec<Cid>> {
        let mut visited = std::collections::BTreeSet::new();
        let mut out = Vec::new();
        self.walk_inner(root, &mut visited, &mut out)?;
        Ok(out)
    }

    fn gc(&self, policy: &GcPolicy) -> Result<GcReport> {
        // This binds names (through `bind`, which takes the name-write locks), so it
        // runs BEFORE the clean-up lock is taken: nothing that holds a store lock may
        // call a function that takes one.
        self.coord_keep_outbox_history()?;
        // From here to the last delete no name can be written. The store is opened,
        // and so the names are read, only after the lock is held: a record named
        // before this point is seen as named, and one named after it is not swept
        // by this pass's view of the names, because its bind waits for the pass.
        let _held = crate::store_lock::cleanup(&self.store_dir()?)?;
        self.claim_authority()?;
        // Before anything is swept the journal is made to say what the index says, so
        // no later rebuild of the index can bring back a name this pass did not see.
        self.settle_journal()?;
        let keep = policy
            .keep_checkpoints
            .unwrap_or(self.config()?.checkpoint.keep_checkpoints);
        // Named roots must come from the live index. Under SQLite the general `open_store`
        // has an empty NameIndex, so GC hydrates one from `name_index` (else it would see no
        // roots and prune live blocks).
        let store = if self.uses_sqlite_index() {
            self.open_store_with_index_names()?
        } else {
            self.open_store()?
        };
        // `checkpoint_name` is mem's well-known chain-head pointer (default
        // `latest`); core does not override it, matching the prior CLI behavior.
        let report = store
            .gc(&mem::gc::RetentionPolicy {
                keep_checkpoints: keep as usize,
                checkpoint_name: "latest".to_string(),
                settle: if policy.sweep_fresh {
                    std::time::Duration::ZERO
                } else {
                    mem::gc::SETTLE
                },
            })
            .map_err(|e| Error::Io(format!("gc: {e}")))?;
        Ok(GcReport {
            removed: (report.pruned_checkpoints.len() + report.pruned_orphans.len()) as u64,
            kept: report.kept as u64,
        })
    }

    fn record_event_in_day(&self, date: &str, event_key: &str, record: &Cid) -> Result<Cid> {
        let day_name = format!("day-{date}");
        let blocks = self.blockstore()?;
        let record_cid: mem::cid::Cid = record
            .0
            .parse()
            .map_err(|e| Error::CidNotFound(format!("invalid cid {}: {e}", record.0)))?;

        // Load the day's existing HAMT (via the bound day root) or start fresh.
        let mut hamt = match self.day_hamt_root(&day_name)? {
            Some(hamt_root) => mem::hamt::Hamt::load(&blocks, &hamt_root)
                .map_err(|e| Error::Io(format!("load day hamt: {e}")))?,
            None => mem::hamt::Hamt::new(&blocks),
        };
        hamt.set(event_key.as_bytes(), record_cid)
            .map_err(|e| Error::Io(format!("hamt set: {e}")))?;
        let hamt_root = hamt
            .flush()
            .map_err(|e| Error::Io(format!("hamt flush: {e}")))?;

        // Wrap the HAMT root in a DayIndex node and (re)bind the day root name.
        let events_link = cid_link(&Cid(hamt_root.to_string()))?;
        let day_node = Node {
            kind: "day_index".to_string(),
            fields_json: serde_json::json!({ "date": date, "events": events_link }).to_string(),
        };
        let day_cid = self.put_node(&day_node)?;
        self.bind(&day_name, &day_cid)?;
        Ok(day_cid)
    }

    fn day_contains(&self, date: &str, event_key: &str) -> Result<bool> {
        let day_name = format!("day-{date}");
        match self.day_hamt_root(&day_name)? {
            None => Ok(false),
            Some(hamt_root) => {
                let blocks = self.blockstore()?;
                let hamt: mem::hamt::Hamt<_, mem::cid::Cid> =
                    mem::hamt::Hamt::load(&blocks, &hamt_root)
                        .map_err(|e| Error::Io(format!("load day hamt: {e}")))?;
                Ok(hamt
                    .get(event_key.as_bytes())
                    .map_err(|e| Error::Io(format!("hamt get: {e}")))?
                    .is_some())
            }
        }
    }

    fn day_event_keys(&self, date: &str) -> Result<std::collections::HashSet<String>> {
        Ok(self
            .day_events(date)?
            .into_iter()
            .map(|(key, _cid)| key)
            .collect())
    }

    fn roll_up_calendar(&self) -> Result<()> {
        // Group the bound day roots by month, then months by year.
        let mut by_month: BTreeMap<String, Vec<(String, Cid)>> = BTreeMap::new();
        for (name, cid) in self.names()? {
            if let Some(date) = name.strip_prefix("day-") {
                if date.len() >= 7 {
                    by_month
                        .entry(date[0..7].to_string())
                        .or_default()
                        .push((date.to_string(), cid));
                }
            }
        }

        // Each month: a manifest linking its (key-sorted) day roots.
        let mut by_year: BTreeMap<String, Vec<(String, Cid)>> = BTreeMap::new();
        for (month, mut days) in by_month {
            days.sort();
            let mut entries = Vec::with_capacity(days.len());
            for (date, day_cid) in &days {
                entries.push(serde_json::json!({ "label": date, "node": cid_link(day_cid)? }));
            }
            // Derived manifest: a deterministic, period-derived `created_at` (not the
            // wall clock) so re-rolling produces the identical CID (idempotent).
            let month_value =
                serde_json::json!({ "type": "month_index", "month": month, "days": entries });
            let month_cid = self.put_json_value_at(month_value, period_start_unix(&month))?;
            self.bind(&format!("month-{month}"), &month_cid)?;
            by_year
                .entry(month[0..4].to_string())
                .or_default()
                .push((month, month_cid));
        }

        // Each year: a manifest linking its (key-sorted) month roots.
        for (year, mut months) in by_year {
            months.sort();
            let mut entries = Vec::with_capacity(months.len());
            for (month, month_cid) in &months {
                entries.push(serde_json::json!({ "label": month, "node": cid_link(month_cid)? }));
            }
            let year_value =
                serde_json::json!({ "type": "year_index", "year": year, "months": entries });
            let year_cid = self.put_json_value_at(year_value, period_start_unix(&year))?;
            self.bind(&format!("year-{year}"), &year_cid)?;
        }
        Ok(())
    }
}

#[cfg(test)]
include!("binding/tests.rs");
