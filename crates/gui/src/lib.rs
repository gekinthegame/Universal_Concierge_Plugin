//! Phase 7 explorer + Phase D Data Platter privacy controls.
//!
//! Reads (`GET`) are the read-only Visual Memory Explorer. Phase D adds the
//! privacy *mutations* — lock a subgraph, unlock for viewing, set the store
//! password, and authorize exactly one reviewed public publication — exposed as
//! `POST` routes behind a loopback security gate: a per-process CSRF token
//! required in a custom header (cross-origin pages cannot set it without a CORS
//! preflight we never answer), plus loopback `Host`/`Origin` validation (DNS
//! rebinding + cross-site defense), no CORS headers, and no request-body
//! logging (passwords never touch logs). Password verification rate-limiting
//! lives in the core (`verify_password`).

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use concierge_core::deploy::SiteDeployPlan;
use concierge_core::domain::DomainSetupPlan;
#[cfg(test)]
use concierge_core::CidOrName;
use concierge_core::{
    event::Event as CoreEvent, verify_capability, verify_membership, Cid, CoreBinding,
    EgressOperation, EgressPlan, Error, MemCli, PrivateSharePlan, Result as CoreResult, UserId,
};
use concierge_net::{
    ed25519_hex_from_peer_id, peer_id_from_ed25519_hex, peer_id_in, store_provider, ConciergeNode,
    Multiaddr, NodeConfig, NodeEvent, CONCIERGE_PROTOCOL_VERSION,
};
use rand_core::{OsRng, RngCore};

mod canvas;
mod chat_node;
mod gate;
mod geoip;
mod mutations;
mod office;
mod office_progress;
mod pair_wire;
mod read_routes;
mod server;

use chat_node::ensure_chat_node;
use gate::{loopback_gate, ParsedRequest};

#[cfg(test)]
use canvas::preview_token;
use canvas::{
    approved_agent_matches_peer, approved_contact_card_author, atlas_json, canvas_draft_get,
    canvas_file_get, canvas_fileb64_get, canvas_files_get, canvas_mtime_get, canvas_preview_serve,
    canvas_projects_get, canvas_signal_get, canvas_videos_get, homestead_presence_get,
    mutation_canvas_delete, mutation_canvas_new, mutation_canvas_open, mutation_canvas_pwa,
    mutation_canvas_signal, mutation_canvas_snapshot, mutation_canvas_write,
    mutation_homestead_presence, mutation_save_checkpoint, parse_canvas_signal, parse_contact_card,
    parse_presence, queue_canvas_signal, record_site_checkpoint, site_checkpoint_response,
    site_checkpoints_json,
};
#[cfg(test)]
use concierge_routes::node_and_links_from_record;
use concierge_routes::session_of;
use concierge_routes::PrivacyOverlay;
use mutations::{
    body_str, contacts_json, deploy_status_json, domain_providers_json, domain_status_json,
    mcp_status_json, oauth_status_json, parse_body, pin_status_json, profile_json,
    reachability_json, requests_json, sites_json, valid_site_name, wallet_json,
    wallet_proposals_json, youtube_receipts_json, youtube_status_json, youtube_upload_status_json,
};
use read_routes::{
    activity_response, blob_response, checkpoints_response, egress_plan_response, graph_response,
    homestead_desk_response, homestead_events_response, homestead_forge_response,
    homestead_lands_response, homestead_resident_models_response, homestead_residents_response,
    homestead_workspace_response, hot_pins_response, me_response, meta_response, names_response,
    network_json, peers_response, privacy_response, record_response, resolve_response, rooms_json,
    search_response, stats_response, thread_response,
};
use server::{
    aider_ingest, aider_status_json, antigravity_ingest, antigravity_status_json,
    claude_app_ingest, claude_code_ingest, claude_code_status_json, cline_ingest,
    cline_status_json, codex_ingest, codex_status_json, continue_ingest, continue_status_json,
    copilot_ingest, copilot_status_json, cursor_ingest, cursor_status_json, gemini_ingest,
    gemini_status_json, mutation_aider_attach, mutation_antigravity_attach,
    mutation_claude_app_attach, mutation_claude_code_attach, mutation_cline_attach,
    mutation_codex_attach, mutation_continue_attach, mutation_copilot_attach,
    mutation_cursor_attach, mutation_gemini_attach, mutation_openclaw_attach,
    mutation_opendevin_attach, mutation_sidekick, openclaw_ingest, openclaw_status_json,
    opendevin_ingest, opendevin_status_json, sidekick_status_json,
};
pub use server::{
    brave_path, open_app, open_app_window, open_browser, opera_path, pick_free_port,
    running_gui_port, serve, serve_with_options, wallet_browser, WalletBrowser,
};
#[cfg(test)]
use server::{
    claude_code_attached, load_capture_offsets, route_request, save_capture_offsets,
    serve_connection,
};

const INDEX_HTML: &str = include_str!("index.html");
const APP_CSS: &str = include_str!("app.css");
const APP_JS: &str = include_str!("app.js");
const WALLET_JS: &str = include_str!("wallet.js");
const STUDIO_JS: &str = include_str!("studio.js");
/// The desk chat window (`/desk?name=<resident>`): its own page so it can live in its own
/// browser window, open while the user works in any tab.
const DESK_HTML: &str = include_str!("desk.html");
// Vendored engine assets, served locally so "zero-install" holds. Lands bundle their own
// engine copy; these stay available for any land HTML that links them directly. (Babylon
// reuses the copy already embedded for the Studio Game/3D scaffold.)
const PHASER_JS: &[u8] = include_bytes!("../../mcp/src/engines/phaser.min.js");
const CHARACTER_CONTROLLER_JS: &[u8] =
    include_bytes!("../../mcp/src/engines/CharacterController.js");
const WORLDMAP_JSON: &str = include_str!("worldmap.json");
const BRAIN_PNG: &[u8] = include_bytes!("brain.png");
const LOGO_PNG: &[u8] = include_bytes!("logo.png");
const SWARM_PNG: &[u8] = include_bytes!("swarm.png");
const YARAX_PNG: &[u8] = include_bytes!("yarax.png");
const IMPECCABLE_PNG: &[u8] = include_bytes!("impeccable.png");
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 16 * 1024;
/// Ingest and Site publishing get a much larger body budget than small control mutations.
const MAX_LARGE_BODY_BYTES: usize = 100 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
const MUTATION_RATE_WINDOW: Duration = Duration::from_secs(10);
const MUTATION_RATE_MAX: usize = 60;
const REVIEW_TOKEN_TTL: Duration = Duration::from_secs(300);
const MAX_CANVAS_SESSIONS: usize = 64;
const MAX_CANVAS_SIGNAL_QUEUE: usize = 128;
const MAX_CANVAS_SIGNAL_BYTES: usize = 64 * 1024;
const MAX_CANVAS_SESSION_LEN: usize = 128;
const MAX_PREVIEW_DIRS: usize = 64;
// Effectively uncapped for the map — the public DHT routing table tops out in the low
// thousands, so this just bounds memory against pathological growth (each entry is a
// small struct). Every discovered peer renders, so the global pattern is visible.
const MAX_DISCOVERY_PEERS: usize = 20000;
const DISCOVERY_PEER_TTL_SECS: u64 = 600;

/// A fresh, unguessable CSRF token for one server process.
fn new_csrf_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The libp2p chat node hosted inside the GUI process. Created lazily on the
/// first send (or `/api/me` view) so a user who never chats never starts a
/// network node — the "it just happens in the background" contract. The node's
/// key is the install's AgentID, so its PeerID *is* the user's username. The
/// owned tokio `Runtime` keeps the swarm + the inbound-drain task alive for the
/// life of the server; dropping the `ChatNode` shuts the node down.
struct ChatNode {
    _runtime: tokio::runtime::Runtime,
    node: ConciergeNode,
    /// The username we share: hex Ed25519 public key (the AgentID).
    agent_id: String,
    /// The libp2p PeerID derived from that same key.
    peer_id: String,
    /// Dialable listen addresses, filled in as the swarm reports them.
    addrs: Arc<Mutex<Vec<String>>>,
    /// Peers this node has discovered/connected to, keyed by PeerID — the live
    /// source for the Network tab's discovery map. Filled from swarm events.
    peers: Arc<Mutex<std::collections::BTreeMap<String, PeerInfo>>>,
}

/// One peer on the discovery map: who it is, how we found it, and whether we're
/// connected. Rendered to JSON by `/api/peers`.
#[derive(Debug, Clone)]
struct PeerInfo {
    peer_id: String,
    /// "connected" (a live connection) or "discovered" (located, not yet/no longer connected).
    status: &'static str,
    /// Best-effort discovery channel: "lan/direct", "relay", "rendezvous", or "dht".
    source: String,
    /// Whether the live connection is via a relay circuit (vs a direct connection).
    relayed: bool,
    /// Dialable addresses we learned (for rendezvous/DHT-routed peers).
    addresses: Vec<String>,
    /// Unix seconds we last saw activity from this peer.
    last_seen: u64,
    /// The peer identified itself as a Concierge (advertised
    /// `CONCIERGE_PROTOCOL_VERSION` over libp2p identify) — drawn as a brain.
    is_concierge: bool,
}

fn prune_discovery_peers(map: &mut std::collections::BTreeMap<String, PeerInfo>, now: u64) {
    map.retain(|_, peer| {
        peer.status == "connected" || now.saturating_sub(peer.last_seen) < DISCOVERY_PEER_TTL_SECS
    });
    if map.len() <= MAX_DISCOVERY_PEERS {
        return;
    }
    let mut removable: Vec<(String, u64)> = map
        .iter()
        .filter(|(_, peer)| peer.status != "connected")
        .map(|(id, peer)| (id.clone(), peer.last_seen))
        .collect();
    removable.sort_by_key(|(_, last_seen)| *last_seen);
    for (id, _) in removable {
        if map.len() <= MAX_DISCOVERY_PEERS {
            break;
        }
        map.remove(&id);
    }
}

impl std::fmt::Debug for ChatNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatNode")
            .field("peer_id", &self.peer_id)
            .finish()
    }
}

/// Every POST the window takes, once it has passed the gate: the owner's Office
/// routes are the Office's own, and the rest are the window's mutations.
fn handle_mutation(mem: &MemCli, options: &GuiOptions, path: &str, body: &str) -> Response {
    if path.starts_with("/api/coord/owner/") {
        return office::owner_post(mem, options, path, body);
    }
    mutations::handle_mutation(mem, options, path, body)
}

/// Display-only details supplied by the harness or manual GUI command, plus the
/// per-process CSRF token that gates privacy mutations. The token is empty by
/// default (mutations disabled); `serve_with_options` fills it with a fresh
/// random value, so a bare `GuiOptions` cannot accidentally permit a `POST`.
#[derive(Debug, Clone)]
pub struct GuiOptions {
    pub mounted_model: String,
    pub store_label: String,
    pub open_browser: bool,
    pub watch_pid: Option<u32>,
    pub csrf_token: String,
    mutation_limiter: Arc<Mutex<MutationRateLimiter>>,
    review_cache: Arc<Mutex<HashMap<String, CachedReview>>>,
    /// The lazily-spawned libp2p chat node (private peer messaging). `None` until
    /// the first send or `/api/me`, then shared across all connection threads.
    chat: Arc<Mutex<Option<ChatNode>>>,
    /// Live Canvas signaling relay: `session -> pending signal messages`. Browsers
    /// exchange WebRTC offer/answer/ICE through here (same-machine), and remote
    /// peers' signals arrive over the libp2p DM channel and land here too. The
    /// canvas *content* never touches this — it flows peer-to-peer over WebRTC.
    canvas: Arc<Mutex<HashMap<String, Vec<serde_json::Value>>>>,
    /// Live multiplayer presence beacons per land: `land -> (agentId -> latest beacon)`.
    /// Fed by inbound gossipsub on the land's `presence-<land>` topic and drained by the
    /// page's poll, so peers viewing the same land see each other's avatars move (map or
    /// inside a building). Ephemeral — position/identity, never written to the DAG.
    presence: Arc<Mutex<HashMap<String, HashMap<String, serde_json::Value>>>>,
    /// Live website-builder preview roots: `token -> site source folder`. The
    /// preview iframe loads `/canvas-preview/<token>/…` so a multi-file site (HTML +
    /// CSS + JS + assets) renders with correct relative paths and hot-reloads as the
    /// folder changes. Read-only file serving, fenced to the folder.
    preview_dirs: Arc<Mutex<HashMap<String, std::path::PathBuf>>>,
    /// The owner's signing key, once the owner has unlocked it in this window
    /// (HOMESTEAD_OFFICE_PLAN.md, slice 5). It is held in this process's memory
    /// until the owner locks it or the window ends, and is never written out.
    owner_signer: Arc<Mutex<Option<concierge_core::OwnerSigner>>>,
    /// The System Console feed: a rolling, monotonic record of what the concierge
    /// actually does in-process — embedder load + indexing + retrieval, every
    /// mutation (publish, sidekick, MCP writes, canvas drafts), chat node lifecycle.
    /// The GUI polls `/api/activity?since=<seq>` and prints it so the user can see
    /// the plugin does what it says (no hidden network or model activity).
    activity: Arc<Mutex<ActivityLog>>,
    /// Structured event feed for Homestead's reactive renderers. It reuses the
    /// host-neutral capture event types, so resident animation never parses console text.
    homestead_events: Arc<Mutex<HomesteadEventLog>>,
}

/// One line in the System Console feed.
#[derive(Debug, Clone)]
struct ActivityEntry {
    seq: u64,
    ts_unix: u64,
    /// Severity/colour bucket the GUI maps to a console class: `ok` | `ev` | `wn`.
    level: &'static str,
    text: String,
}

/// A bounded, monotonic activity feed. New entries get an ever-increasing `seq`
/// so the GUI can poll incrementally (`?since=<last seq>`); the oldest are dropped
/// past the cap so memory stays bounded for a long-running session.
#[derive(Debug, Default)]
struct ActivityLog {
    next_seq: u64,
    entries: VecDeque<ActivityEntry>,
}

/// One structured event in the browser-facing Homestead feed.
#[derive(Debug, Clone)]
struct HomesteadEventEntry {
    seq: u64,
    ts_unix: u64,
    event: serde_json::Value,
}

/// A bounded, monotonic feed of typed kernel/host events for reactive renderers.
#[derive(Debug, Default)]
struct HomesteadEventLog {
    next_seq: u64,
    entries: VecDeque<HomesteadEventEntry>,
}

/// Wall-clock seconds since the Unix epoch, for stamping console lines.
fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn atomic_local_write(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("state");
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let tmp = path.with_file_name(format!(".{name}.{}.{}.tmp", std::process::id(), nonce));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    result
}

fn homestead_workspace_root(mem: &MemCli) -> std::path::PathBuf {
    if let Some(path) = std::env::var_os("CONCIERGE_WORKSPACE")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
    {
        return path;
    }
    std::env::current_dir().unwrap_or_else(|_| mem.working_dir().to_path_buf())
}

impl ActivityLog {
    /// Keep roughly the last ten minutes of a busy session on screen.
    const CAP: usize = 500;

    fn push(&mut self, level: &'static str, text: String) {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.entries.push_back(ActivityEntry {
            seq,
            ts_unix: now_unix(),
            level,
            text,
        });
        while self.entries.len() > Self::CAP {
            self.entries.pop_front();
        }
    }
}

impl HomesteadEventLog {
    /// Same cap as the system console; enough for a mounted renderer to catch up,
    /// bounded for all-day GUI sessions.
    const CAP: usize = 500;

    fn push(&mut self, event: serde_json::Value) {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.entries.push_back(HomesteadEventEntry {
            seq,
            ts_unix: now_unix(),
            event,
        });
        while self.entries.len() > Self::CAP {
            self.entries.pop_front();
        }
    }
}

/// Shape a resident-control command into the renderer event the land animates. Accepts
/// `{ "role": <str>, "gx": <num>, "gy": <num> }` (walk to a tile) or `{ "role": <str>,
/// "dx": <num>, "dy": <num> }` (one relative step); returns `None` for a malformed command.
/// Shared by the HTTP endpoint (`/api/homestead/resident`) and the MCP command-file drain —
/// both feed the same `resident_goto`/`resident_move` events to the land bridge.
pub(crate) fn shape_resident_command(value: &serde_json::Value) -> Option<serde_json::Value> {
    let role = value
        .get("role")
        .and_then(|item| item.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if role.is_empty() || role.len() > 64 {
        return None;
    }
    let num = |key: &str| {
        value
            .get(key)
            .and_then(serde_json::Value::as_f64)
            .filter(|n| n.is_finite())
    };
    if let (Some(gx), Some(gy)) = (num("gx"), num("gy")) {
        Some(serde_json::json!({ "type": "resident_goto", "role": role, "gx": gx, "gy": gy }))
    } else if let (Some(dx), Some(dy)) = (num("dx"), num("dy")) {
        Some(serde_json::json!({ "type": "resident_move", "role": role, "dx": dx, "dy": dy }))
    } else {
        None
    }
}

#[derive(Debug)]
struct MutationRateLimiter {
    attempts: VecDeque<Instant>,
}

#[derive(Debug, Clone)]
struct CachedReview {
    plan: CachedReviewPlan,
    expires_at: Instant,
}

#[derive(Debug, Clone)]
enum CachedReviewPlan {
    Egress(EgressPlan),
    Private(PrivateSharePlan),
    SiteDeploy(SiteDeployPlan),
    DomainSetup(DomainSetupPlan),
}

impl MutationRateLimiter {
    fn allow(&mut self, now: Instant) -> bool {
        while self
            .attempts
            .front()
            .is_some_and(|attempt| now.duration_since(*attempt) >= MUTATION_RATE_WINDOW)
        {
            self.attempts.pop_front();
        }
        if self.attempts.len() >= MUTATION_RATE_MAX {
            return false;
        }
        self.attempts.push_back(now);
        true
    }
}

impl Default for GuiOptions {
    fn default() -> Self {
        Self {
            mounted_model: "not declared".to_string(),
            store_label: "current store".to_string(),
            open_browser: false,
            watch_pid: None,
            csrf_token: String::new(),
            mutation_limiter: Arc::new(Mutex::new(MutationRateLimiter {
                attempts: VecDeque::new(),
            })),
            review_cache: Arc::new(Mutex::new(HashMap::new())),
            chat: Arc::new(Mutex::new(None)),
            canvas: Arc::new(Mutex::new(HashMap::new())),
            presence: Arc::new(Mutex::new(HashMap::new())),
            preview_dirs: Arc::new(Mutex::new(HashMap::new())),
            owner_signer: Arc::new(Mutex::new(None)),
            activity: Arc::new(Mutex::new(ActivityLog::default())),
            homestead_events: Arc::new(Mutex::new(HomesteadEventLog::default())),
        }
    }
}

impl GuiOptions {
    pub fn new(
        mounted_model: String,
        store_label: String,
        open_browser: bool,
        watch_pid: Option<u32>,
    ) -> Self {
        Self {
            mounted_model,
            store_label,
            open_browser,
            watch_pid,
            ..Self::default()
        }
    }

    fn allow_mutation(&self) -> bool {
        self.mutation_limiter
            .lock()
            .map(|mut limiter| limiter.allow(Instant::now()))
            .unwrap_or(false)
    }

    /// Record one line in the System Console feed. `level` is the colour bucket the
    /// GUI maps to a console class (`ok` | `ev` | `wn`). Never blocks the request on
    /// a poisoned lock — transparency is best-effort, never load-bearing.
    fn log(&self, level: &'static str, text: impl Into<String>) {
        if let Ok(mut feed) = self.activity.lock() {
            feed.push(level, text.into());
        }
    }

    /// Emit a typed event to Homestead's renderer-host channel. The event is the
    /// same capture contract adapters already produce (`type`, plus event fields).
    fn emit_homestead_event(&self, event: CoreEvent) {
        let Ok(value) = serde_json::to_value(event) else {
            return;
        };
        if let Ok(mut feed) = self.homestead_events.lock() {
            feed.push(value);
        }
    }

    /// Push an already-shaped renderer event (carrying its own `type` field) to the
    /// Homestead feed. Used to drive land residents from the host or an agent — e.g.
    /// `{ "type": "resident_goto", "role": "builder", "gx": 12, "gy": 8 }`, which the
    /// land's capability bridge animates (see canvas.rs `coworkMoveResident`).
    fn emit_homestead_event_json(&self, value: serde_json::Value) {
        if let Ok(mut feed) = self.homestead_events.lock() {
            feed.push(value);
        }
    }

    fn cache_review(&self, plan: EgressPlan) -> CoreResult<String> {
        let token = new_csrf_token();
        let mut cache = self
            .review_cache
            .lock()
            .map_err(|_| Error::SecurityPolicy("review cache lock poisoned".to_string()))?;
        let now = Instant::now();
        cache.retain(|_, review| review.expires_at > now);
        cache.insert(
            token.clone(),
            CachedReview {
                plan: CachedReviewPlan::Egress(plan),
                expires_at: now + REVIEW_TOKEN_TTL,
            },
        );
        Ok(token)
    }

    fn reviewed_plan(&self, token: &str) -> Option<EgressPlan> {
        let mut cache = self.review_cache.lock().ok()?;
        let now = Instant::now();
        cache.retain(|_, review| review.expires_at > now);
        cache.get(token).and_then(|review| match &review.plan {
            CachedReviewPlan::Egress(plan) => Some(plan.clone()),
            CachedReviewPlan::Private(_)
            | CachedReviewPlan::SiteDeploy(_)
            | CachedReviewPlan::DomainSetup(_) => None,
        })
    }

    fn cache_private_review(&self, plan: PrivateSharePlan) -> CoreResult<String> {
        let token = new_csrf_token();
        let mut cache = self
            .review_cache
            .lock()
            .map_err(|_| Error::SecurityPolicy("review cache lock poisoned".to_string()))?;
        let now = Instant::now();
        cache.retain(|_, review| review.expires_at > now);
        cache.insert(
            token.clone(),
            CachedReview {
                plan: CachedReviewPlan::Private(plan),
                expires_at: now + REVIEW_TOKEN_TTL,
            },
        );
        Ok(token)
    }

    fn reviewed_private_plan(&self, token: &str) -> Option<PrivateSharePlan> {
        let mut cache = self.review_cache.lock().ok()?;
        let now = Instant::now();
        cache.retain(|_, review| review.expires_at > now);
        cache.get(token).and_then(|review| match &review.plan {
            CachedReviewPlan::Private(plan) => Some(plan.clone()),
            CachedReviewPlan::Egress(_)
            | CachedReviewPlan::SiteDeploy(_)
            | CachedReviewPlan::DomainSetup(_) => None,
        })
    }

    fn cache_site_deploy_review(&self, plan: SiteDeployPlan) -> CoreResult<String> {
        let token = new_csrf_token();
        let mut cache = self
            .review_cache
            .lock()
            .map_err(|_| Error::SecurityPolicy("review cache lock poisoned".to_string()))?;
        let now = Instant::now();
        cache.retain(|_, review| review.expires_at > now);
        cache.insert(
            token.clone(),
            CachedReview {
                plan: CachedReviewPlan::SiteDeploy(plan),
                expires_at: now + REVIEW_TOKEN_TTL,
            },
        );
        Ok(token)
    }

    fn reviewed_site_deploy(&self, token: &str) -> Option<SiteDeployPlan> {
        let mut cache = self.review_cache.lock().ok()?;
        let now = Instant::now();
        cache.retain(|_, review| review.expires_at > now);
        cache.get(token).and_then(|review| match &review.plan {
            CachedReviewPlan::SiteDeploy(plan) => Some(plan.clone()),
            CachedReviewPlan::Egress(_)
            | CachedReviewPlan::Private(_)
            | CachedReviewPlan::DomainSetup(_) => None,
        })
    }

    fn cache_domain_review(&self, plan: DomainSetupPlan) -> CoreResult<String> {
        let token = new_csrf_token();
        let mut cache = self
            .review_cache
            .lock()
            .map_err(|_| Error::SecurityPolicy("review cache lock poisoned".to_string()))?;
        let now = Instant::now();
        cache.retain(|_, review| review.expires_at > now);
        cache.insert(
            token.clone(),
            CachedReview {
                plan: CachedReviewPlan::DomainSetup(plan),
                expires_at: now + REVIEW_TOKEN_TTL,
            },
        );
        Ok(token)
    }

    fn reviewed_domain_setup(&self, token: &str) -> Option<DomainSetupPlan> {
        let mut cache = self.review_cache.lock().ok()?;
        let now = Instant::now();
        cache.retain(|_, review| review.expires_at > now);
        cache.get(token).and_then(|review| match &review.plan {
            CachedReviewPlan::DomainSetup(plan) => Some(plan.clone()),
            CachedReviewPlan::Egress(_)
            | CachedReviewPlan::Private(_)
            | CachedReviewPlan::SiteDeploy(_) => None,
        })
    }

    fn discard_review(&self, token: &str) {
        if let Ok(mut cache) = self.review_cache.lock() {
            cache.remove(token);
        }
    }
}

/// An HTTP response.
pub struct Response {
    pub status: u16,
    pub content_type: &'static str,
    /// Overrides `content_type` when set (for dynamic media types on blob assets).
    pub content_type_owned: Option<String>,
    /// Overrides the default GUI CSP when a route needs a narrower browser sandbox.
    pub csp: Option<&'static str>,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// When true, the response may be framed same-origin (so a PDF blob can
    /// render in an `<iframe>`); otherwise framing is denied as usual.
    pub embeddable: bool,
}

impl Response {
    fn html(body: &str) -> Self {
        Self::new(200, "text/html; charset=utf-8", body.as_bytes().to_vec())
    }

    fn json(body: String) -> Self {
        Self::new(200, "application/json", body.into_bytes())
    }

    fn bad_request(message: &str) -> Self {
        Self::json_error(400, message)
    }

    fn not_found() -> Self {
        Self::json_error(404, "not found")
    }

    fn method_not_allowed() -> Self {
        Self::json_error(405, "method not allowed")
    }

    fn unsupported_media_type() -> Self {
        Self::json_error(415, "mutations require application/json")
    }

    fn too_many_requests() -> Self {
        Self::json_error(429, "mutation rate limit exceeded")
    }

    /// A generic loopback-gate rejection. Intentionally detail-free so a probing
    /// page learns nothing about which check failed.
    fn forbidden() -> Self {
        Self::json_error(403, "forbidden")
    }

    fn forbidden_with_message(message: String) -> Self {
        Self::json_error(403, &message)
    }

    fn header_too_large() -> Self {
        Self::json_error(431, "request headers too large")
    }

    fn payload_too_large() -> Self {
        Self::json_error(413, "request body too large")
    }

    fn error(message: String) -> Self {
        Self::json_error(500, &message)
    }

    fn json_error(status: u16, message: &str) -> Self {
        Self::new(
            status,
            "application/json",
            serde_json::json!({ "error": message })
                .to_string()
                .into_bytes(),
        )
    }

    fn new(status: u16, content_type: &'static str, body: Vec<u8>) -> Self {
        Self {
            status,
            content_type,
            content_type_owned: None,
            csp: None,
            headers: Vec::new(),
            body,
            embeddable: false,
        }
    }

    /// Serve raw bytes (a stored blob) with a dynamic media type. Same-origin
    /// framing is permitted so PDFs render inline; `filename` adds a
    /// `Content-Disposition` (inline, or attachment when `download`).
    fn asset(media_type: &str, body: Vec<u8>, filename: Option<&str>, download: bool) -> Self {
        let mut response = Self::new(200, "application/octet-stream", body);
        response.content_type_owned = Some(media_type.to_string());
        response.embeddable = true;
        if let Some(name) = filename {
            let safe: String = name
                .chars()
                .map(|ch| {
                    if ch == '"' || ch == '\\' || ch.is_control() {
                        '_'
                    } else {
                        ch
                    }
                })
                .collect();
            let disposition = if download { "attachment" } else { "inline" };
            response.headers.push((
                "Content-Disposition".to_string(),
                format!("{disposition}; filename=\"{safe}\""),
            ));
        }
        response
    }
}

/// Route a GET request with default display metadata. Kept as a small pure seam
/// for callers and tests that do not need harness-specific mounted details.
pub fn handle(mem: &MemCli, path: &str, query: &str) -> Response {
    handle_with_options(mem, &GuiOptions::default(), path, query)
}

/// Route a GET request. Every route is read-only over the store.
pub fn handle_with_options(
    mem: &MemCli,
    options: &GuiOptions,
    path: &str,
    query: &str,
) -> Response {
    // Live-builder preview: serve a registered site folder's files so a multi-file
    // site renders with correct relative paths.
    if let Some(rest) = path.strip_prefix("/canvas-preview/") {
        return canvas_preview_serve(mem, options, rest);
    }
    if let Some(file) = path.strip_prefix("/office/art/") {
        return office::office_art(file);
    }
    match path {
        "/" => Response::html(INDEX_HTML),
        "/desk" => Response::html(DESK_HTML),
        "/office" => office::office_page(),
        "/office_tab.js" => office::office_tab_script(),
        "/app.css" => Response::new(200, "text/css; charset=utf-8", APP_CSS.as_bytes().to_vec()),
        "/app.js" => Response::new(
            200,
            "text/javascript; charset=utf-8",
            APP_JS.as_bytes().to_vec(),
        ),
        "/wallet.js" => Response::new(
            200,
            "text/javascript; charset=utf-8",
            WALLET_JS.as_bytes().to_vec(),
        ),
        "/studio.js" => Response::new(
            200,
            "text/javascript; charset=utf-8",
            STUDIO_JS.as_bytes().to_vec(),
        ),
        // Local engine assets, served so "zero-install" holds. Lands bundle their own engine
        // copy, so these are kept available for any land HTML that references them directly.
        "/engines/phaser.min.js" => Response::new(
            200,
            "text/javascript; charset=utf-8",
            PHASER_JS.to_vec(),
        ),
        "/engines/babylon.js" => Response::new(
            200,
            "text/javascript; charset=utf-8",
            canvas::BABYLON_JS.to_vec(),
        ),
        "/engines/CharacterController.js" => Response::new(
            200,
            "text/javascript; charset=utf-8",
            CHARACTER_CONTROLLER_JS.to_vec(),
        ),
        "/worldmap.json" => Response::new(
            200,
            "application/json; charset=utf-8",
            WORLDMAP_JSON.as_bytes().to_vec(),
        ),
        "/api/brain.png" => Response::new(200, "image/png", BRAIN_PNG.to_vec()),
        "/api/logo.png" => Response::new(200, "image/png", LOGO_PNG.to_vec()),
        "/api/swarm.png" => Response::new(200, "image/png", SWARM_PNG.to_vec()),
        "/api/yarax.png" => Response::new(200, "image/png", YARAX_PNG.to_vec()),
        "/api/impeccable.png" => Response::new(200, "image/png", IMPECCABLE_PNG.to_vec()),
        "/api/meta" => meta_response(mem, options),
        "/api/me" => me_response(mem, options),
        "/api/sites" => to_response(sites_json(mem)),
        "/api/publish/reachability" => to_response(reachability_json(mem)),
        "/api/site/checkpoints" => to_response(site_checkpoints_json(mem)),
        "/api/site/checkpoint" => site_checkpoint_response(mem, query),
        "/api/mcp/status" => to_response(mcp_status_json(mem)),
        "/api/canvas/files" => canvas_files_get(mem, options, query),
        "/api/canvas/file" => canvas_file_get(mem, options, query),
        "/api/canvas/fileb64" => canvas_fileb64_get(mem, options, query),
        "/api/canvas/projects" => canvas_projects_get(mem),
        "/api/assets" => canvas::assets_get(mem, query),
        "/api/canvas/mtime" => canvas_mtime_get(mem, options, query),
        "/api/canvas/draft" => canvas_draft_get(mem),
        "/api/canvas/signal" => canvas_signal_get(options, query),
        "/api/requests" => to_response(requests_json(mem)),
        "/api/network/pair/wire" => to_response(pair_wire::wire_state_json(mem)),
        "/api/contacts" => to_response(contacts_json(mem)),
        "/api/profile" => to_response(profile_json(mem)),
        "/api/resolve" => resolve_response(mem, query),
        "/api/names" => names_response(mem),
        "/api/record" => record_response(mem, query),
        "/api/blob" => blob_response(mem, query),
        "/api/checkpoints" => checkpoints_response(mem),
        "/api/graph" => graph_response(mem, query),
        "/api/stats" => stats_response(mem, options, query),
        "/api/activity" => activity_response(mem, options, query),
        "/api/homestead/events" => homestead_events_response(mem, options, query),
        "/api/homestead/presence" => homestead_presence_get(mem, options, query),
        "/api/homestead/residents" => homestead_residents_response(mem),
        "/api/homestead/resident-models" => homestead_resident_models_response(mem),
        "/api/homestead/lands" => homestead_lands_response(mem),
        "/api/homestead/forge" => homestead_forge_response(mem, query),
        "/api/homestead/desk" => homestead_desk_response(mem, query),
        "/api/homestead/workspace" => homestead_workspace_response(mem, query),
        "/api/atlas" => atlas_json(mem, options),
        "/api/rooms" => to_response(rooms_json(mem)),
        "/api/coord/rooms" => to_response(office::coord_rooms_json(mem)),
        "/api/coord/room" => office::coord_room_response(mem, query),
        "/api/coord/owner/mail" => to_response(office::owner_mail_json(mem)),
        "/api/coord/owner/inbox" => office::owner_inbox_response(mem, query),
        "/api/coord/owner/key" => office::owner_key_response(mem, options),
        "/api/coord/progress" => office_progress::progress_response(mem),
        "/api/network" => to_response(network_json(mem)),
        "/api/peers" => peers_response(mem, options),
        "/api/hot-pins" => hot_pins_response(mem),
        "/api/thread" => thread_response(mem, query),
        "/api/privacy" => privacy_response(mem, query),
        "/api/search" => search_response(mem, options, query),
        "/api/sidekick/status" => to_response(sidekick_status_json(mem)),
        "/api/claude-code/status" => to_response(claude_code_status_json(mem)),
        "/api/aider/status" => to_response(aider_status_json(mem)),
        "/api/codex/status" => to_response(codex_status_json(mem)),
        "/api/gemini/status" => to_response(gemini_status_json(mem)),
        "/api/continue/status" => to_response(continue_status_json(mem)),
        "/api/antigravity/status" => to_response(antigravity_status_json(mem)),
        "/api/openclaw/status" => to_response(openclaw_status_json(mem)),
        "/api/cline/status" => to_response(cline_status_json(mem)),
        "/api/cursor/status" => to_response(cursor_status_json(mem)),
        "/api/opendevin/status" => to_response(opendevin_status_json(mem)),
        "/api/copilot/status" => to_response(copilot_status_json(mem)),
        "/api/update/status" => to_response(update_status_json(mem)),
        "/api/brain/metrics" => to_response(brain_metrics_json(mem)),
        "/api/deploy/credentials" => to_response(deploy_status_json(mem)),
        "/api/domain/providers" => to_response(domain_providers_json()),
        "/api/domain/status" => to_response(domain_status_json(mem, query)),
        "/api/deploy/cloudflare/oauth-status" => Response::json(oauth_status_json("cloudflare")),
        "/api/deploy/firebase/oauth-status" => Response::json(oauth_status_json("firebase")),
        "/api/youtube/status" => to_response(youtube_status_json(mem)),
        "/api/youtube/oauth-status" => Response::json(oauth_status_json("youtube")),
        "/api/youtube/upload-status" => Response::json(youtube_upload_status_json()),
        "/api/youtube/receipts" => to_response(youtube_receipts_json(mem)),
        "/api/youtube/videos" => canvas_videos_get(mem),
        "/api/pin/credentials" => to_response(pin_status_json(mem)),
        "/api/wallet" => to_response(wallet_json(mem)),
        "/api/wallet/proposals" => to_response(wallet_proposals_json(mem)),
        "/api/egress-plan" => egress_plan_response(mem, options, query),
        "/api/export-car" => Response::bad_request(
            "browser plaintext CAR download is intentionally disabled; use the reviewed CLI export flow",
        ),
        _ => Response::not_found(),
    }
}

fn to_response(result: CoreResult<String>) -> Response {
    match result {
        Ok(body) => Response::json(body),
        Err(error) => Response::error(error.to_string()),
    }
}

/// `GET /api/update/status`: the running app version plus the signed-rules status
/// (epoch, version, freshness, publisher, kill-switch). Read-only — no network is
/// touched here (refresh/check are explicit POSTs); this is just current state.
fn update_status_json(mem: &MemCli) -> CoreResult<String> {
    let cfg = mem.config()?;
    let configured_ipns = cfg.update.rules_ipns.trim();
    let baked_ipns = concierge_core::update::baseline::default_rules_ipns().unwrap_or("");
    let rules_ipns = if configured_ipns.is_empty() {
        baked_ipns
    } else {
        configured_ipns
    };
    let body = serde_json::json!({
        "app_version": env!("CARGO_PKG_VERSION"),
        "app_update": mem.update_cached_status()?,
        "rules_ipns": rules_ipns,
        "rules_source_configured": !rules_ipns.is_empty(),
        "rules": mem.rules_status()?,
    });
    serde_json::to_string(&body).map_err(|e| Error::Io(format!("serialize update status: {e}")))
}

/// `GET /api/brain/metrics`: a full Brain snapshot — engine baseline (+ rich when the
/// provider has it) and the on-node embedder status. Core does any short network probes
/// behind 1.5s timeouts and never errors when the engine is down (baseline.up = false).
fn brain_metrics_json(mem: &MemCli) -> CoreResult<String> {
    serde_json::to_string(&mem.brain_metrics()?)
        .map_err(|e| Error::Io(format!("serialize brain metrics: {e}")))
}

/// A username is the hex-encoded 32-byte Ed25519 public key (the AgentID): 64
/// lowercase hex chars. Used to tell a direct-message recipient from a room name
/// in the chat bar's single "to" field.
fn looks_like_username(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The shared, deterministic 1:1 thread id for two usernames (order-independent),
/// so both sides store the conversation under the same room.
fn dm_room_id(a: &str, b: &str) -> String {
    let mut pair = [a, b];
    pair.sort_unstable();
    format!("dm:{}-{}", pair[0], pair[1])
}

/// Every room this install knows, so the chat node can subscribe to them on
/// start and receive inbound messages on existing threads.
fn known_rooms(mem: &MemCli) -> Vec<String> {
    let mut rooms: BTreeSet<String> = BTreeSet::new();
    if let Ok(book) = mem.room_book() {
        rooms.extend(book.rooms.keys().cloned());
    }
    if let Ok(names) = mem.names() {
        for (name, _) in names {
            if let Some(room) = name.strip_prefix("room-latest-") {
                rooms.insert(room.to_string());
            }
        }
    }
    rooms.into_iter().collect()
}

/// `/api/peers`: the live network-discovery map data — this node + every peer it
/// has discovered or connected to. Brings the chat node online (so discovery is
/// actually running) before reading the registry. Discovered-but-stale peers
/// (located, never connected, not seen in 10 min) are pruned from the view.
fn parse_query(query: &str) -> HashMap<String, String> {
    url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect()
}

#[cfg(test)]
include!("tests.rs");
