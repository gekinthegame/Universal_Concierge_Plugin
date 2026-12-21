//! The kernel's owned state: the IPLD store binding plus the single warm index
//! that every client (GUI, CLI, MCP) shares. The index is built lazily on the
//! first search, restored from a snapshot on daemon start, and appended to by
//! kernel-owned capture loops. This is the whole point of the kernel: build the
//! index at most once and let everyone retrieve against the same warm copy.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use concierge_core::index::IndexBackend;
use concierge_core::retrieval::Checkpoints;
use concierge_core::{Cid, Depth, Librarian, MemCli, SharedEmbedder};
use concierge_kernel::protocol::Response;

use crate::node::KernelNode;

/// How long a built index is reused before a search rebuilds it. Generous: the
/// shared warm index is the common case, and a rebuild only ever happens on a
/// search (never idle, never on a timer).
const INDEX_TTL: Duration = Duration::from_secs(300);

/// How often a save of a changed search index is tried while the kernel runs: by a
/// thread of its own when the index is at rest, and by the indexing itself, between
/// batches, while a long build or catch-up is under way. A kernel that is killed
/// then indexes again what came after its last save, and no longer everything since
/// its last orderly stop. This is when a save is tried, not a promise of how little
/// is lost: a save takes time, can fail, and waits for the batch in hand.
/// Each save writes the whole index, so it is not done more often than this.
const INDEX_SAVE_EVERY: Duration = Duration::from_secs(15 * 60);

/// How many records a long build or catch-up indexes before it asks whether a save
/// is due.
const INDEX_BATCH: usize = 64;

pub const KERNEL_ROUTES: &[&str] = &[
    "/__kernel/ping",
    "/__kernel/status",
    "/api/search",
    "/api/peers",
    "/api/meta",
    "/api/resolve",
    "/api/names",
    "/api/record",
    "/api/checkpoints",
    "/api/graph",
    "/api/stats",
    "/api/hot-pins",
    "/api/privacy",
];

/// Map a depth string to the retrieval [`Depth`]; unknown/absent → summary.
pub fn parse_depth(depth: Option<&str>) -> Depth {
    match depth {
        Some("brief") => Depth::Brief,
        Some("full") => Depth::Full,
        _ => Depth::Summary,
    }
}

pub struct KernelState {
    mem: MemCli,
    index: Mutex<Index>,
    node: Mutex<Option<KernelNode>>,
    /// When indexing saves its progress: [`INDEX_SAVE_EVERY`] and [`INDEX_BATCH`],
    /// other only in tests.
    save_every: Duration,
    index_batch: usize,
}

#[derive(Default)]
struct Index {
    embedder: Option<SharedEmbedder>,
    librarian: Option<Librarian<SharedEmbedder>>,
    built_at: Option<Instant>,
    complete: bool,
    /// The index holds something its saved copy does not.
    unsaved: bool,
}

impl KernelState {
    pub fn new(workdir: PathBuf) -> Self {
        Self {
            mem: MemCli::new(workdir),
            index: Mutex::new(Index::default()),
            node: Mutex::new(None),
            save_every: INDEX_SAVE_EVERY,
            index_batch: INDEX_BATCH,
        }
    }

    /// Test-only constructor that pins the index backend explicitly, so tests never mutate
    /// the process-global `CONCIERGE_INDEX` (which would race parallel tests that read it
    /// through `MemCli::new`).
    #[cfg(test)]
    fn new_with_backend(workdir: PathBuf, backend: IndexBackend) -> Self {
        Self {
            mem: MemCli::new_with_backend(workdir, backend),
            index: Mutex::new(Index::default()),
            node: Mutex::new(None),
            save_every: INDEX_SAVE_EVERY,
            index_batch: INDEX_BATCH,
        }
    }

    pub fn start_background(self: &Arc<Self>) {
        // Warm the search index OFF the startup path. Loading the embedder model and
        // reconciling a large store takes seconds, and `serve()` runs this BEFORE the
        // accept loop — so doing it synchronously leaves the socket bound but not
        // accepting, and clients connect then block forever (the GUI's "Working…" hang).
        // Same fix as the libp2p node below: warm in the background; store reads answer
        // immediately, and the first search builds/reconciles if the index isn't ready.
        match concierge_core::retrieval::hot_window_days() {
            Some(days) => eprintln!(
                "kernel: hot search window = last {days} day(s) of captured history (older days \
                 stay on disk, retrievable but not pre-embedded; set CONCIERGE_HOT_DAYS=0 for all)"
            ),
            None => eprintln!("kernel: hot search window = whole store (CONCIERGE_HOT_DAYS=all)"),
        }
        let index_state = Arc::clone(self);
        std::thread::spawn(move || index_state.warm_index_from_snapshot());
        let saving_state = Arc::clone(self);
        std::thread::spawn(move || loop {
            std::thread::sleep(INDEX_SAVE_EVERY);
            saving_state.save_index_snapshot();
        });
        // Phase 1: under `CONCIERGE_INDEX=sqlite`, open the shared name→CID connection once,
        // off the startup path (the one-time JSON import can touch a large `names.json`), and
        // hold it warm for the kernel's life. Routes reuse this exact connection via `mem`,
        // so name reads never pay a lazy open. A failure falls back to lazy open / JSON.
        let sqlite_state = Arc::clone(self);
        std::thread::spawn(move || {
            if let Err(error) = sqlite_state.mem.warm_index() {
                eprintln!("kernel: SQLite index warm failed (will lazy-open on demand): {error}");
            }
        });
        crate::capture::spawn_all(Arc::clone(self));
        // Phase 2: keep the Homestead's residents alive as supervised processes, so they
        // outlive the GUI and restart on crash. The kernel only spawns/watches them.
        crate::residents::spawn_supervisor();
        // Bring the libp2p discovery node up OFF the startup path. Building the tokio
        // runtime and binding TCP/QUIC/mDNS can be slow — and because `serve()` runs
        // this before entering the accept loop, any slowness here means the socket is
        // bound but not yet accepting, so clients connect and then block forever
        // (the Windows "spins forever" symptom). The daemon must answer store reads
        // immediately; the network node warms up in the background.
        let node_state = Arc::clone(self);
        std::thread::spawn(move || {
            let _ = node_state.ensure_node();
        });
    }

    pub(crate) fn mem(&self) -> MemCli {
        self.mem.clone()
    }

    /// Load a valid index snapshot immediately on daemon start. No bulk build is
    /// attempted here; the first search still performs the full build when no
    /// snapshot exists.
    fn warm_index_from_snapshot(&self) {
        let mut guard = self.index.lock().unwrap_or_else(|p| p.into_inner());
        let embedder = self.embedder_for(&mut guard);
        if let Some(mut librarian) = Librarian::load_snapshot(&self.mem, &embedder) {
            let added = librarian.reconcile_saving(&self.mem, &mut self.checkpoints());
            // An error may have come after some records were added: count it as a change.
            guard.unsaved |= added.map_or(true, |added| added > 0);
            guard.librarian = Some(librarian);
            guard.built_at = Some(Instant::now());
            guard.complete = true;
        }
    }

    /// Saves on the way through a long build or catch-up: one is due each time
    /// `save_every` has passed since the indexing began or last saved.
    fn checkpoints(&self) -> Checkpoints<'static> {
        let every = self.save_every;
        let mut last = Instant::now();
        Checkpoints {
            batch: self.index_batch,
            due: Box::new(move || {
                let due = last.elapsed() >= every;
                if due {
                    last = Instant::now();
                }
                due
            }),
        }
    }

    fn embedder_for(&self, guard: &mut Index) -> SharedEmbedder {
        if guard.embedder.is_none() {
            guard.embedder = Some(self.mem.librarian_embedder());
        }
        guard.embedder.clone().expect("embedder built above")
    }

    /// Ensure the search path has a complete index. A missing index loads a valid
    /// snapshot and reconciles it, or builds from the store when no snapshot exists.
    /// A stale/incomplete in-memory index is reconciled in place; it is not replaced
    /// by an older snapshot that could drop capture appends.
    fn prepare_index_for_search(&self, guard: &mut Index) -> concierge_core::Result<()> {
        let embedder = self.embedder_for(guard);
        match guard.librarian.as_mut() {
            Some(librarian) => {
                let stale = guard
                    .built_at
                    .map(|t| t.elapsed() >= INDEX_TTL)
                    .unwrap_or(true);
                if stale || !guard.complete {
                    let added = librarian.reconcile_saving(&self.mem, &mut self.checkpoints());
                    guard.unsaved |= added.as_ref().map_or(true, |added| *added > 0);
                    added?;
                    guard.built_at = Some(Instant::now());
                    guard.complete = true;
                }
            }
            None => {
                let (mut librarian, built) = match Librarian::load_snapshot(&self.mem, &embedder) {
                    Some(librarian) => (librarian, false),
                    None => {
                        let saving = &mut self.checkpoints();
                        let built =
                            Librarian::index_all_persistent_saving(&self.mem, embedder, saving)?;
                        (built, true)
                    }
                };
                let added = librarian.reconcile_saving(&self.mem, &mut self.checkpoints());
                guard.unsaved |= built || added.as_ref().map_or(true, |added| *added > 0);
                guard.librarian = Some(librarian);
                added?;
                guard.built_at = Some(Instant::now());
                guard.complete = true;
            }
        }
        Ok(())
    }

    /// Append newly captured records to the warm index. This is the Phase 4
    /// kernel-internal path: capture hands over exact CIDs, so there is no IPC hop
    /// and no polling loop. If capture runs before the first full search, the index
    /// starts as append-only and the next search reconciles any pre-existing store
    /// records. Capture can hand over any number of records at once, so this saves
    /// between batches as a build does.
    pub(crate) fn append_index_records(&self, cids: &[Cid]) -> concierge_core::Result<usize> {
        if cids.is_empty() {
            return Ok(0);
        }
        let mut guard = self.index.lock().unwrap_or_else(|p| p.into_inner());
        let embedder = self.embedder_for(&mut guard);
        if guard.librarian.is_none() {
            guard.librarian = Some(
                Librarian::load_snapshot(&self.mem, &embedder)
                    .unwrap_or_else(|| Librarian::empty(embedder)),
            );
            guard.complete = false;
        }
        let added = guard
            .librarian
            .as_mut()
            .expect("index initialized above")
            .append_records_saving(&self.mem, cids, &mut self.checkpoints());
        // An error may have come after some records were added: count it as a change.
        guard.unsaved |= added.as_ref().map_or(true, |added| *added > 0);
        let added = added?;
        if added > 0 {
            guard.built_at = Some(Instant::now());
        }
        Ok(added)
    }

    /// Save the warm index to the disk when it holds something its saved copy does
    /// not, so the next start loads it instead of indexing again. Called every
    /// [`INDEX_SAVE_EVERY`] while the kernel runs, and when it is asked to stop.
    /// Returns whether a save was made. One that fails is tried again the next time.
    ///
    /// Searches wait while it runs: the index is written as it is at one moment.
    /// It waits in turn for a build, catch-up or capture that is under way, which
    /// saves its own progress between batches (see [`Self::checkpoints`]).
    pub fn save_index_snapshot(&self) -> bool {
        let mut guard = self.index.lock().unwrap_or_else(|p| p.into_inner());
        if !guard.unsaved {
            return false;
        }
        let saved = guard
            .librarian
            .as_ref()
            .is_some_and(|librarian| librarian.save_snapshot(&self.mem));
        guard.unsaved = !saved;
        saved
    }

    /// Lightweight liveness/info. Uses `try_lock` so a status check never blocks
    /// behind an in-flight build — the same discipline that keeps the GUI's poll
    /// responsive, applied at the kernel boundary.
    pub fn status(&self) -> serde_json::Value {
        let indexed = self
            .index
            .try_lock()
            .ok()
            .and_then(|g| g.librarian.as_ref().map(Librarian::len));
        serde_json::json!({
            "ok": true,
            // null until the first search builds the index; a number once warm.
            "indexed": indexed,
            // Which local-index backing is live: the shared SQLite connection (held warm by
            // `mem`) under `CONCIERGE_INDEX=sqlite`, otherwise the default JSON backing.
            "index_backend": match self.mem.index_backend() {
                IndexBackend::Sqlite => "sqlite",
                IndexBackend::Json => "json",
            },
            "node": self
                .node
                .lock()
                .ok()
                .and_then(|guard| guard.as_ref().map(|node| node.peer_id().to_string())),
        })
    }

    pub fn handle(&self, req: &concierge_kernel::protocol::Request) -> Response {
        match req.path.as_str() {
            "/__kernel/ping" => Response::ok(req.id, serde_json::json!({ "pong": true })),
            "/__kernel/status" => Response::ok(req.id, self.status()),
            "/api/search" => self.search_response(req.id, &req.query),
            "/api/peers" => self.peers_response(req.id),
            // Phase 3: shared store-read routes (one impl in concierge-routes).
            "/api/meta" => self.meta_response(req.id),
            "/api/resolve" => json_route(
                req.id,
                concierge_routes::resolve_json_for_query(&self.mem, &req.query),
            ),
            "/api/names" => json_route(req.id, concierge_routes::names_json(&self.mem)),
            "/api/record" => self.record_response(req.id, &req.query),
            "/api/checkpoints" => json_route(req.id, concierge_routes::checkpoints_json(&self.mem)),
            "/api/graph" => json_route(
                req.id,
                concierge_routes::graph_json_for_query(&self.mem, &req.query),
            ),
            "/api/stats" => self.stats_response(req.id, &req.query),
            "/api/hot-pins" => json_route(req.id, concierge_routes::hot_pins_json(&self.mem)),
            "/api/privacy" => self.privacy_response(req.id, &req.query),
            other => Response::not_found(req.id, other),
        }
    }

    fn meta_response(&self, id: u64) -> Response {
        let store_label = self.store_label();
        json_route(
            id,
            concierge_routes::meta_json(&self.mem, "kernel", &store_label, ""),
        )
    }

    fn record_response(&self, id: u64, query: &str) -> Response {
        let params = concierge_routes::parse_query(query);
        match concierge_routes::query_key(&params) {
            Some(key) => json_route(id, concierge_routes::record_json(&self.mem, key)),
            None => Response::bad_request(id, "need ?name= or ?cid="),
        }
    }

    fn stats_response(&self, id: u64, query: &str) -> Response {
        let store_label = self.store_label();
        json_route(
            id,
            concierge_routes::stats_json_for_query(&self.mem, query, &store_label),
        )
    }

    fn privacy_response(&self, id: u64, query: &str) -> Response {
        let params = concierge_routes::parse_query(query);
        let Some(target) = params
            .get("cid")
            .or_else(|| params.get("root"))
            .or_else(|| params.get("name"))
            .filter(|target| !target.is_empty())
        else {
            return Response::bad_request(id, "privacy state requires an explicit ?cid= or ?name=");
        };
        json_route(id, concierge_routes::privacy_json(&self.mem, target))
    }

    fn store_label(&self) -> String {
        self.mem
            .store_dir()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|_| "kernel store".to_string())
    }

    fn search_response(&self, id: u64, query: &str) -> Response {
        let params = parse_query(query);
        let q = params
            .get("q")
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if q.is_empty() {
            return Response::bad_request(id, "search requires a non-empty ?q=");
        }
        let budget = params
            .get("budget")
            .and_then(|b| b.parse::<usize>().ok())
            .unwrap_or(4000);
        let depth = parse_depth(params.get("depth").map(String::as_str));
        let hops = params
            .get("hops")
            .and_then(|h| h.parse::<u8>().ok())
            .unwrap_or(0)
            .min(3);
        let kinds: Option<Vec<String>> = params.get("kinds").map(|k| {
            k.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        });
        match self.search(&q, budget, depth, hops, kinds.as_deref()) {
            Ok(value) => Response::json(id, 200, value.to_string()),
            Err(error) => Response::json(
                id,
                500,
                serde_json::json!({ "error": error.to_string() }).to_string(),
            ),
        }
    }

    fn peers_response(&self, id: u64) -> Response {
        match self.ensure_node() {
            Ok(value) => Response::json(id, 200, value.to_string()),
            Err(error) => {
                Response::json(id, 500, serde_json::json!({ "error": error }).to_string())
            }
        }
    }

    fn ensure_node(&self) -> Result<serde_json::Value, String> {
        let mut guard = self
            .node
            .lock()
            .map_err(|_| "kernel node lock poisoned".to_string())?;
        if guard.is_none() {
            *guard = Some(KernelNode::spawn(self.mem.clone())?);
        }
        Ok(guard
            .as_ref()
            .expect("kernel node set above")
            .peers_json(&self.mem))
    }

    /// Semantic + graph-gravity retrieval over the shared warm index. Builds the
    /// index on demand (and on TTL staleness) and reuses it otherwise.
    pub fn search(
        &self,
        query: &str,
        budget: usize,
        depth: Depth,
        hops: u8,
        kinds: Option<&[String]>,
    ) -> concierge_core::Result<serde_json::Value> {
        if query.trim().is_empty() {
            return Ok(serde_json::json!({
                "query": query,
                "indexed": 0,
                "used_tokens": 0,
                "budget_tokens": budget,
                "items": []
            }));
        }
        if self.mem.names().map(|n| n.is_empty()).unwrap_or(false) {
            return Ok(serde_json::json!({
                "query": query,
                "indexed": 0,
                "used_tokens": 0,
                "budget_tokens": budget,
                "items": []
            }));
        }
        let mut guard = self.index.lock().unwrap_or_else(|p| p.into_inner());
        self.prepare_index_for_search(&mut guard)?;
        let librarian = guard.librarian.as_ref().expect("index built above");
        let result = librarian.retrieve_multihop(query, budget, &[], depth, hops.min(3), kinds);
        let items: Vec<serde_json::Value> = result
            .items
            .iter()
            .map(|hit| {
                serde_json::json!({
                    "cid": hit.cid,
                    "kind": hit.kind,
                    "preview": hit.preview,
                    "score": hit.score,
                    "similarity": hit.similarity,
                    "gravity": hit.gravity,
                    "tokens": hit.tokens,
                    "hop": hit.hop,
                })
            })
            .collect();
        Ok(serde_json::json!({
            "query": query,
            "indexed": librarian.len(),
            "used_tokens": result.used_tokens,
            "budget_tokens": result.budget_tokens,
            "items": items,
        }))
    }
}

fn parse_query(query: &str) -> std::collections::HashMap<String, String> {
    url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect()
}

/// Wrap a shared-handler JSON result in a kernel `Response` (200 on Ok, 500 on Err).
fn json_route(id: u64, result: concierge_core::Result<String>) -> Response {
    match result {
        Ok(body) => Response::json(id, 200, body),
        Err(error) => Response::json(
            id,
            500,
            serde_json::json!({ "error": error.to_string() }).to_string(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use concierge_core::{CoreBinding, Node};

    fn add_memory(mem: &MemCli, name: &str, text: &str) -> Cid {
        let cid = mem
            .put_node(&Node {
                kind: "memory".to_string(),
                fields_json: serde_json::json!({
                    "text": text,
                    "kind": "reference",
                })
                .to_string(),
            })
            .unwrap();
        mem.bind(name, &cid).unwrap();
        cid
    }

    #[test]
    fn snapshot_warm_populates_status_and_reconciles_newer_records() {
        let dir = tempfile::tempdir().unwrap();
        let mem = MemCli::new(dir.path());
        let first = add_memory(&mem, "first", "snapshot warm first memory");
        let lib = Librarian::index_all_persistent(&mem, mem.librarian_embedder()).unwrap();
        assert!(lib.contains(&first.0));
        lib.save_snapshot(&mem);

        let second = add_memory(&mem, "second", "snapshot warm second memory");
        let state = KernelState::new(dir.path().to_path_buf());
        state.warm_index_from_snapshot();

        assert_eq!(state.status()["indexed"].as_u64(), Some(2));
        let result = state
            .search("second memory", 4000, Depth::Summary, 0, None)
            .unwrap();
        assert!(
            result["items"].to_string().contains(&second.0),
            "reconciled search results should include the post-snapshot record: {result}"
        );
    }

    /// A kernel that is killed never reaches the save it makes when it stops. What a
    /// new kernel finds is the last save the running one made.
    #[test]
    fn a_changed_index_is_saved_while_running_and_an_unchanged_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let state = KernelState::new(dir.path().to_path_buf());
        let mem = state.mem();
        let snapshot = mem.store_dir().unwrap().join("index-snapshot.json");
        assert!(
            !state.save_index_snapshot(),
            "no index yet: nothing to save"
        );

        let first = add_memory(&mem, "first", "first comet telemetry");
        state
            .append_index_records(std::slice::from_ref(&first))
            .unwrap();
        assert!(state.save_index_snapshot(), "a record was added");
        let saved_at = std::fs::metadata(&snapshot).unwrap().modified().unwrap();
        assert!(!state.save_index_snapshot(), "nothing changed since");
        state
            .append_index_records(std::slice::from_ref(&first))
            .unwrap();
        assert!(!state.save_index_snapshot(), "a record it already holds");
        assert_eq!(
            std::fs::metadata(&snapshot).unwrap().modified().unwrap(),
            saved_at
        );

        // Found by a search and never handed over by capture: also a change.
        let second = add_memory(&mem, "second", "second comet telemetry");
        state
            .search("comet", 4000, Depth::Summary, 0, None)
            .unwrap();
        assert!(state.save_index_snapshot(), "the search indexed a record");

        // The kernel is killed here: `state` is never asked to stop. A new one
        // holds both records before anything is indexed again.
        let after = KernelState::new(dir.path().to_path_buf());
        let embedder = after.mem().librarian_embedder();
        let loaded = Librarian::load_snapshot(&after.mem(), &embedder).unwrap();
        assert!(loaded.contains(&first.0) && loaded.contains(&second.0));
        after.warm_index_from_snapshot();
        assert!(
            !after.save_index_snapshot(),
            "loaded whole: nothing to save"
        );
    }

    /// An embedder that stops inside its third record until it is let go.
    struct StopsInTheThird {
        calls: std::sync::atomic::AtomicUsize,
        reached: std::sync::mpsc::Sender<()>,
        go_on: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl concierge_core::retrieval::Embedder for StopsInTheThird {
        fn dims(&self) -> usize {
            384
        }
        fn id(&self) -> String {
            "test-stops-in-the-third".to_string()
        }
        fn embed(&self, _text: &str) -> Vec<f32> {
            if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 2 {
                self.reached.send(()).unwrap();
                self.go_on.lock().unwrap().recv().unwrap();
            }
            let mut vector = vec![0.0; 384];
            vector[0] = 1.0;
            vector
        }
    }

    /// Three records in a store, and a kernel that saves after every record and stops
    /// inside the third. `index` is the indexing to be tried. It is run until it
    /// stops there; what is on the disk then is what a kernel killed at that moment
    /// leaves to its next start, and it must be the two records that were finished.
    fn two_of_three_are_saved_during(index: fn(&KernelState, &[Cid])) {
        let dir = tempfile::tempdir().unwrap();
        let mut state = KernelState::new(dir.path().to_path_buf());
        state.save_every = Duration::ZERO;
        state.index_batch = 1;
        let state = Arc::new(state);
        let mem = state.mem();
        let records: Vec<Cid> = (0..3)
            .map(|n| add_memory(&mem, &format!("item-{n}"), &format!("comet record {n}")))
            .collect();
        let (reached, at_the_third) = std::sync::mpsc::channel();
        let (let_go, go_on) = std::sync::mpsc::channel();
        state.index.lock().unwrap().embedder = Some(Arc::new(StopsInTheThird {
            calls: Default::default(),
            reached,
            go_on: Mutex::new(go_on),
        }));
        let indexer = Arc::clone(&state);
        let indexing = std::thread::spawn(move || index(&indexer, &records));
        at_the_third.recv_timeout(Duration::from_secs(30)).unwrap();

        let store = mem.store_dir().unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(store.join("index-snapshot.json")).unwrap())
                .unwrap();
        assert_eq!(saved["entries"].as_array().unwrap().len(), 2);
        assert!(
            state.index.try_lock().is_err(),
            "the indexing is still under way"
        );

        let_go.send(()).unwrap();
        indexing.join().unwrap();
        assert_eq!(state.status()["indexed"].as_u64(), Some(3));
        assert!(
            state.save_index_snapshot(),
            "the third is saved when the indexing is done"
        );
    }

    /// Found by Codex (CL08-B2): the saver waits for the whole of a build, so the
    /// build itself must save what it has finished.
    #[test]
    fn a_build_under_way_has_saved_the_records_it_finished() {
        two_of_three_are_saved_during(|state, _| {
            let mut guard = state.index.lock().unwrap();
            state.prepare_index_for_search(&mut guard).unwrap();
        });
    }

    /// Found by Codex (CL08-B2, second review): capture hands over any number of
    /// records in one call, and that call held the index without saving.
    #[test]
    fn a_capture_under_way_has_saved_the_records_it_finished() {
        two_of_three_are_saved_during(|state, records| {
            assert_eq!(state.append_index_records(records).unwrap(), 3);
        });
    }

    /// The first record a search for `query` puts forward.
    fn first_found(state: &KernelState, query: &str) -> String {
        let result = state.search(query, 4000, Depth::Summary, 0, None).unwrap();
        result["items"][0]["cid"].as_str().unwrap().to_string()
    }

    /// Found by Codex (CL08-B1, second review): a saved index from before CL-08 names
    /// no vector file. Each start took it as it was, and it could answer with the
    /// wrong record. It is not loaded: the index is built again from the records.
    #[test]
    fn a_saved_index_from_before_the_digest_is_built_again_from_the_records() {
        let dir = tempfile::tempdir().unwrap();
        let before = KernelState::new(dir.path().to_path_buf());
        let mem = before.mem();
        let harbor = add_memory(&mem, "harbor", "harbor pilots tide tables");
        let orchard = add_memory(&mem, "orchard", "orchard grafting apple rootstock");
        assert_eq!(first_found(&before, "harbor pilots tide tables"), harbor.0);
        assert!(before.save_index_snapshot());

        // The mapping as an earlier version saved it, and with the two records' ids
        // changed over: every count and id agrees, and each id is the other's vector.
        let path = mem.store_dir().unwrap().join("vectors.tvmap.json");
        let mut map: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(map
            .as_object_mut()
            .unwrap()
            .remove("index_sha256")
            .is_some());
        let (first, second) = (map["ids"][0][1].take(), map["ids"][1][1].take());
        map["ids"][0][1] = second;
        map["ids"][1][1] = first;
        let earlier = serde_json::to_vec(&map).unwrap();
        std::fs::write(&path, &earlier).unwrap();

        let after = KernelState::new(dir.path().to_path_buf());
        after.warm_index_from_snapshot();
        assert!(
            after.index.lock().unwrap().librarian.is_none(),
            "the earlier save is not loaded"
        );
        assert!(
            !after.save_index_snapshot(),
            "and is not written over as it is"
        );
        assert_eq!(std::fs::read(&path).unwrap(), earlier);

        assert_eq!(first_found(&after, "harbor pilots tide tables"), harbor.0);
        assert_eq!(
            first_found(&after, "orchard grafting apple rootstock"),
            orchard.0
        );
        assert!(
            after.save_index_snapshot(),
            "the index built again is saved"
        );
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("index_sha256"));

        // The next start loads that save whole and has nothing to add to it.
        let next = KernelState::new(dir.path().to_path_buf());
        next.warm_index_from_snapshot();
        assert_eq!(next.status()["indexed"].as_u64(), Some(2));
        assert!(!next.save_index_snapshot());
        assert_eq!(first_found(&next, "harbor pilots tide tables"), harbor.0);
    }

    /// A save that cannot be written is not counted as made.
    #[test]
    fn a_save_that_fails_is_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let state = KernelState::new(dir.path().to_path_buf());
        let mem = state.mem();
        let first = add_memory(&mem, "first", "first comet telemetry");
        state
            .append_index_records(std::slice::from_ref(&first))
            .unwrap();
        // A directory where the vectors are to be renamed to: the save cannot finish.
        let blocked = mem.store_dir().unwrap().join("vectors.tvim");
        std::fs::create_dir(&blocked).unwrap();
        assert!(
            !state.save_index_snapshot(),
            "the vectors could not be saved"
        );
        std::fs::remove_dir(&blocked).unwrap();
        assert!(state.save_index_snapshot(), "tried again, and made");
    }

    #[test]
    fn kernel_reports_backend_and_warms_the_shared_sqlite_connection() {
        // Default (JSON): status reports json and no DB file is created.
        let dir = tempfile::tempdir().unwrap();
        let state = KernelState::new_with_backend(dir.path().to_path_buf(), IndexBackend::Json);
        assert_eq!(state.status()["index_backend"].as_str(), Some("json"));
        assert!(!state.mem().store_dir().unwrap().join("index.db").exists());

        // SQLite: status reports the SQLite backing, and warming opens the one shared
        // connection (the same one routes reuse), landing the DB file in the store.
        let dir = tempfile::tempdir().unwrap();
        let state = KernelState::new_with_backend(dir.path().to_path_buf(), IndexBackend::Sqlite);
        assert_eq!(state.status()["index_backend"].as_str(), Some("sqlite"));
        let db_path = state.mem().store_dir().unwrap().join("index.db");
        assert!(!db_path.exists(), "index opens lazily, not at construction");
        state.mem().warm_index().unwrap();
        assert!(
            db_path.exists(),
            "warming should open the shared index at {db_path:?}"
        );
    }

    #[test]
    fn capture_append_updates_warm_index_without_polling() {
        let dir = tempfile::tempdir().unwrap();
        let state = KernelState::new(dir.path().to_path_buf());
        let mem = state.mem();
        let captured = add_memory(&mem, "captured", "captured comet telemetry");

        assert_eq!(
            state
                .append_index_records(std::slice::from_ref(&captured))
                .unwrap(),
            1
        );
        assert_eq!(state.status()["indexed"].as_u64(), Some(1));

        let result = state
            .search("comet telemetry", 4000, Depth::Summary, 0, None)
            .unwrap();
        assert_eq!(result["indexed"].as_u64(), Some(1));
        assert!(
            result["items"].to_string().contains(&captured.0),
            "captured record should be immediately searchable: {result}"
        );
    }
}
