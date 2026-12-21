//! The always-on local index (Phase 0) — a SQLite database that is *authoritative for
//! local queries*, **not a disposable cache**.
//!
//! The content-addressed blockstore (`.concierge/blocks/`) remains the single source of
//! truth; this database is the fast, durable, always-ready index *over* those blocks. It is
//! meant to be opened **once** by the long-lived kernel (WAL mode, held warm) so every
//! request hits a live, indexed connection — no per-request open, no startup walk. Because
//! the blocks are canonical, the database is always reconstructible, but reconstruction is a
//! **recovery path** (first-init or corruption), never a normal-startup cost.
//!
//! Phase 0 establishes the module + schema + the core operations (and is wired in behind a
//! flag, default off). Later phases move `name → CID` (retiring `names.json`/`names.log`),
//! block metadata, and the turbovec vector layer onto it. See `sqlite_indexing_plan.md`.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension};

use crate::binding::MemCli;
use crate::error::{Error, Result};

/// Bump when the schema changes; `migrate` records/reconciles it in `meta`.
const SCHEMA_VERSION: i64 = 1;

/// The schema. `CREATE … IF NOT EXISTS` so init is idempotent and re-running is a no-op.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS name_index (
    name        TEXT PRIMARY KEY,
    cid         TEXT NOT NULL,
    updated_at  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_name_cid ON name_index(cid);

CREATE TABLE IF NOT EXISTS block_index (
    cid             TEXT PRIMARY KEY,
    kind            TEXT NOT NULL,
    created_at      INTEGER,
    text            TEXT,
    outbound_links  TEXT,
    vec_id          INTEGER
);
CREATE INDEX IF NOT EXISTS idx_kind       ON block_index(kind);
CREATE INDEX IF NOT EXISTS idx_created_at ON block_index(created_at);
CREATE UNIQUE INDEX IF NOT EXISTS idx_vec ON block_index(vec_id) WHERE vec_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
";

/// Map a `rusqlite` error into the crate error type with a static context label.
fn sqlite_err(context: &'static str) -> impl Fn(rusqlite::Error) -> Error {
    move |error| Error::Io(format!("index: {context}: {error}"))
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Which local-index backing is active, selected by `CONCIERGE_INDEX` (plan: `sqlite|json`).
/// Until name→CID parity and turbovec recall are proven, the default stays [`Json`] — the
/// SQLite path is strictly opt-in.
///
/// [`Json`]: IndexBackend::Json
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexBackend {
    /// The legacy `names.json` / `embed-cache.json` backing. The default.
    Json,
    /// The always-on SQLite (+ turbovec, later) index.
    Sqlite,
}

impl IndexBackend {
    /// Resolve the backend from `CONCIERGE_INDEX`. Unset / empty / `json` → [`Json`];
    /// `sqlite` → [`Sqlite`] (both case-insensitive). Any *other* value is a likely typo
    /// (e.g. `sqlit`, `sqlite3`) — we warn and fall back to the safe default rather than
    /// silently swallowing it.
    ///
    /// [`Json`]: IndexBackend::Json
    /// [`Sqlite`]: IndexBackend::Sqlite
    pub fn from_env() -> Self {
        match std::env::var("CONCIERGE_INDEX") {
            Ok(value) => Self::parse(&value),
            Err(_) => IndexBackend::Json,
        }
    }

    fn parse(value: &str) -> Self {
        let value = value.trim();
        if value.is_empty() || value.eq_ignore_ascii_case("json") {
            IndexBackend::Json
        } else if value.eq_ignore_ascii_case("sqlite") {
            IndexBackend::Sqlite
        } else {
            eprintln!(
                "index: unknown CONCIERGE_INDEX={value:?} (expected `sqlite` or `json`); \
                 using the default `json` backing"
            );
            IndexBackend::Json
        }
    }
}

/// Is the SQLite index backend active? Phase 1 wires this into the `NameIndex` seam; until
/// parity + recall are proven the default stays `json`, so this is opt-in.
pub fn sqlite_backend_enabled() -> bool {
    IndexBackend::from_env() == IndexBackend::Sqlite
}

/// A handle to the always-on local index database.
pub struct IndexDb {
    conn: Connection,
}

impl std::fmt::Debug for IndexDb {
    // The SQLite `Connection` isn't meaningfully printable; keep `MemCli`'s derived
    // `Debug` working without leaking connection internals.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("IndexDb").finish_non_exhaustive()
    }
}

/// A block's indexed metadata (Phase 2). `outbound_links` is decoded from the stored JSON
/// array; `vec_id` is the turbovec slot (Phase 3), `None` until embedded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockMeta {
    pub cid: String,
    pub kind: String,
    pub created_at: Option<i64>,
    pub text: Option<String>,
    pub outbound_links: Vec<String>,
    pub vec_id: Option<i64>,
}

/// Decode the `outbound_links` column (a JSON array of target CIDs) into a list. A NULL or
/// unparseable value is an empty link set.
fn parse_links(raw: Option<String>) -> Vec<String> {
    raw.and_then(|json| serde_json::from_str::<Vec<String>>(&json).ok())
        .unwrap_or_default()
}

impl IndexDb {
    /// Open (creating if needed) the index at `path`, set WAL, and run migrations.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| Error::Io(format!("index: create dir: {error}")))?;
        }
        let conn = Connection::open(path).map_err(sqlite_err("open"))?;
        Self::from_conn(conn)
    }

    /// An in-memory index — for tests only (no WAL on `:memory:`, which is fine).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().map_err(sqlite_err("open in-memory"))?;
        Self::from_conn(conn)
    }

    fn from_conn(conn: Connection) -> Result<Self> {
        // WAL: concurrent readers + a single writer with ACID crash-safety (better than the
        // JSON append-log). `synchronous=NORMAL` is the standard WAL durability/throughput
        // trade. `busy_timeout` makes a connection *wait* (up to 5s) for the write lock
        // instead of failing instantly with `SQLITE_BUSY`: name writes go through whichever
        // process holds a `MemCli` (kernel capture, CLI, MCP, GUI), so two connections can
        // race for the writer — the timeout serialises them the way the old atomic-file
        // append-log did, rather than surfacing a hard error. Pragmas via `execute_batch` so
        // the row `journal_mode` returns is ignored.
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA busy_timeout=5000; PRAGMA foreign_keys=ON;",
        )
        .map_err(sqlite_err("set pragmas"))?;
        let db = Self { conn };
        db.migrate()?;
        Ok(db)
    }

    fn migrate(&self) -> Result<()> {
        self.conn
            .execute_batch(SCHEMA)
            .map_err(sqlite_err("init schema"))?;
        // Record the schema version on first init; future versions run stepwise migrations
        // here before reconciling. v0→1 is just create-if-not-exists, handled above.
        match self.meta_get("schema_version")? {
            // First init (or a meta row that predates versioning): stamp the current version.
            None => self.meta_set("schema_version", &SCHEMA_VERSION.to_string())?,
            Some(found) => {
                let found: i64 = found
                    .parse()
                    .map_err(|_| Error::Io(format!("index: corrupt schema_version {found:?}")))?;
                if found > SCHEMA_VERSION {
                    // The DB was written by a newer build. Refuse to "downgrade" it —
                    // silently stamping it back to our version would strand whatever a
                    // future migration added. Fail loudly so the user runs the newer binary.
                    return Err(Error::Io(format!(
                        "index: schema version {found} is newer than this build ({SCHEMA_VERSION}); \
                         run a newer concierge or rebuild the index from blocks"
                    )));
                }
                if found < SCHEMA_VERSION {
                    // Older DB: stepwise upgrades run here as versions are added (v0→1 is
                    // create-if-not-exists, already applied above). Stamp once they have run.
                    self.meta_set("schema_version", &SCHEMA_VERSION.to_string())?;
                }
                // found == SCHEMA_VERSION: already current, nothing to do.
            }
        }
        Ok(())
    }

    // ── meta (watermark / schema version / small key-values) ─────────────────────────

    pub fn meta_get(&self, key: &str) -> Result<Option<String>> {
        self.conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
                row.get::<_, String>(0)
            })
            .optional()
            .map_err(sqlite_err("meta_get"))
    }

    pub fn meta_set(&self, key: &str, value: &str) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                rusqlite::params![key, value],
            )
            .map_err(sqlite_err("meta_set"))?;
        Ok(())
    }

    pub fn schema_version(&self) -> Result<i64> {
        Ok(self
            .meta_get("schema_version")?
            .and_then(|value| value.parse().ok())
            .unwrap_or(0))
    }

    // ── name → CID (the seam that replaces names.json/log in Phase 1) ─────────────────

    /// Bind (or rebind) a name to a CID. Single-row transactional write.
    pub fn bind_name(&self, name: &str, cid: &str) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO name_index (name, cid, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(name) DO UPDATE SET cid = excluded.cid, updated_at = excluded.updated_at",
                rusqlite::params![name, cid, now_secs()],
            )
            .map_err(sqlite_err("bind_name"))?;
        Ok(())
    }

    /// Bind a name, and run `journal` (the durable names.log append) before the write is
    /// committed. If `journal` fails the write is rolled back, so the name is bound as it
    /// was. Returns `Err((error, journaled))`: `journaled` is true only when the journal
    /// append succeeded and the commit itself then failed, which leaves the journal one
    /// record ahead of this index (the caller writes a correcting record).
    pub fn bind_name_journaled(
        &self,
        name: &str,
        cid: &str,
        journal: impl FnOnce() -> Result<()>,
    ) -> std::result::Result<(), (Error, bool)> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| (sqlite_err("bind_name begin")(e), false))?;
        tx.execute(
            "INSERT INTO name_index (name, cid, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(name) DO UPDATE SET cid = excluded.cid, updated_at = excluded.updated_at",
            rusqlite::params![name, cid, now_secs()],
        )
        .map_err(|e| (sqlite_err("bind_name")(e), false))?;
        // Dropping `tx` on this early return rolls the write back.
        journal().map_err(|e| (e, false))?;
        tx.commit()
            .map_err(|e| (sqlite_err("bind_name commit")(e), true))
    }

    /// Remove a name binding, and run `journal` (the durable names.log append) before the
    /// removal is committed, exactly as [`bind_name_journaled`](Self::bind_name_journaled)
    /// does for a bind. `Ok(existed)`. `journal` is not run when the name was not bound.
    pub fn unbind_name_journaled(
        &self,
        name: &str,
        journal: impl FnOnce() -> Result<()>,
    ) -> std::result::Result<bool, (Error, bool)> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| (sqlite_err("unbind_name begin")(e), false))?;
        let removed = tx
            .execute("DELETE FROM name_index WHERE name = ?1", [name])
            .map_err(|e| (sqlite_err("unbind_name")(e), false))?;
        if removed == 0 {
            return Ok(false);
        }
        // Dropping `tx` on this early return rolls the removal back.
        journal().map_err(|e| (e, false))?;
        tx.commit()
            .map_err(|e| (sqlite_err("unbind_name commit")(e), true))?;
        Ok(true)
    }

    /// Remove a name binding (idempotent — removing an absent name is not an error).
    pub fn unbind_name(&self, name: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM name_index WHERE name = ?1", [name])
            .map_err(sqlite_err("unbind_name"))?;
        Ok(())
    }

    /// Resolve a name to its CID, if bound.
    pub fn resolve_name(&self, name: &str) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT cid FROM name_index WHERE name = ?1",
                [name],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(sqlite_err("resolve_name"))
    }

    /// All `(name, cid)` pairs, sorted by name. (Parity helper for the JSON `iter`.)
    pub fn iter_names(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT name, cid FROM name_index ORDER BY name")
            .map_err(sqlite_err("prepare iter_names"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(sqlite_err("query iter_names"))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(sqlite_err("row iter_names"))?);
        }
        Ok(out)
    }

    pub fn name_count(&self) -> Result<i64> {
        self.conn
            .query_row("SELECT COUNT(*) FROM name_index", [], |row| row.get(0))
            .map_err(sqlite_err("name_count"))
    }

    // ── block metadata (Phase 2 fills these; the vector slot is Phase 3) ──────────────

    /// Upsert a block's metadata. Never touches `vec_id` (preserved across re-index).
    pub fn upsert_block(
        &self,
        cid: &str,
        kind: &str,
        created_at: Option<i64>,
        text: Option<&str>,
        outbound_links: Option<&str>,
    ) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO block_index (cid, kind, created_at, text, outbound_links)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(cid) DO UPDATE SET
                     kind = excluded.kind,
                     created_at = excluded.created_at,
                     text = excluded.text,
                     outbound_links = excluded.outbound_links",
                rusqlite::params![cid, kind, created_at, text, outbound_links],
            )
            .map_err(sqlite_err("upsert_block"))?;
        Ok(())
    }

    /// CIDs of blocks of a given kind, newest first (chronological filter demo).
    pub fn blocks_by_kind(&self, kind: &str) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT cid FROM block_index WHERE kind = ?1 ORDER BY created_at DESC, cid")
            .map_err(sqlite_err("prepare blocks_by_kind"))?;
        let rows = stmt
            .query_map([kind], |row| row.get::<_, String>(0))
            .map_err(sqlite_err("query blocks_by_kind"))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(sqlite_err("row blocks_by_kind"))?);
        }
        Ok(out)
    }

    /// Attach a turbovec slot id to a block — the SQL side of the plan's write-path embed
    /// worker (`missing_embeddings` → embed → `set_vec_id`). **Reserved, not yet wired:**
    /// Phase 3 embeds inline in the Librarian and keeps the live cid↔id map in the turbovec
    /// `.tvmap.json` sidecar (where it can't drift from the `.tvim`), so `block_index.vec_id`
    /// stays NULL today. A future SQL-driven worker can populate it via this API.
    pub fn set_vec_id(&self, cid: &str, vec_id: i64) -> Result<()> {
        let changed = self
            .conn
            .execute(
                "UPDATE block_index SET vec_id = ?2 WHERE cid = ?1",
                rusqlite::params![cid, vec_id],
            )
            .map_err(sqlite_err("set_vec_id"))?;
        if changed == 0 {
            return Err(Error::Io(format!("index: set_vec_id: no block {cid}")));
        }
        Ok(())
    }

    /// CIDs still awaiting an embedding (`vec_id IS NULL`), capped at `limit` — the queue a
    /// future SQL-driven embed worker would drain (see [`set_vec_id`](Self::set_vec_id) for why
    /// this is reserved and not yet wired in Phase 3).
    pub fn missing_embeddings(&self, limit: i64) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT cid FROM block_index WHERE vec_id IS NULL LIMIT ?1")
            .map_err(sqlite_err("prepare missing_embeddings"))?;
        let rows = stmt
            .query_map([limit], |row| row.get::<_, String>(0))
            .map_err(sqlite_err("query missing_embeddings"))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(sqlite_err("row missing_embeddings"))?);
        }
        Ok(out)
    }

    // ── one-time migration from the JSON name index (Phase 1a) ───────────────────────

    /// Bulk-import `name → CID` pairs in a single transaction — the one-time import of the
    /// JSON `names.json` / `names.log` into `name_index`. Upsert semantics, so re-importing
    /// the same pairs is an idempotent no-op. Returns the number of pairs written.
    pub fn import_names(&self, pairs: &[(String, String)]) -> Result<usize> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(sqlite_err("begin import"))?;
        let now = now_secs();
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO name_index (name, cid, updated_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT(name) DO UPDATE SET cid = excluded.cid, updated_at = excluded.updated_at",
                )
                .map_err(sqlite_err("prepare import"))?;
            for (name, cid) in pairs {
                stmt.execute(rusqlite::params![name, cid, now])
                    .map_err(sqlite_err("import row"))?;
            }
        }
        tx.commit().map_err(sqlite_err("commit import"))?;
        Ok(pairs.len())
    }

    /// Make `name_index` hold exactly `pairs`, in one transaction: every earlier row is
    /// removed first. Used when a store's names pass from the JSON files to this index
    /// (store_lock.rs), so a name bound or unbound in the files since the first import
    /// is carried over as it is now.
    pub fn replace_names(&self, pairs: &[(String, String)]) -> Result<usize> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(sqlite_err("begin replace names"))?;
        tx.execute("DELETE FROM name_index", [])
            .map_err(sqlite_err("clear names"))?;
        let now = now_secs();
        {
            let mut stmt = tx
                .prepare("INSERT INTO name_index (name, cid, updated_at) VALUES (?1, ?2, ?3)")
                .map_err(sqlite_err("prepare replace names"))?;
            for (name, cid) in pairs {
                stmt.execute(rusqlite::params![name, cid, now])
                    .map_err(sqlite_err("replace names row"))?;
            }
        }
        tx.commit().map_err(sqlite_err("commit replace names"))?;
        Ok(pairs.len())
    }

    /// The one-time import of the names files into an index that has none yet (a new
    /// index.db, or one rebuilt after a loss), done at most once however many programs
    /// open the index at the same moment.
    ///
    /// Everything happens inside one IMMEDIATE transaction, which takes SQLite's write
    /// lock first: the "already imported?" question, `load` (the read of the names
    /// files), the rows and the flag. A journaled bind appends its journal line while it
    /// holds that same write lock, so `load` can never read the files, lose its turn to
    /// such a bind, and then write an older binding over it. `Ok(false)`: another
    /// opener had already imported.
    pub fn import_names_once(
        &self,
        load: impl FnOnce() -> Result<Vec<(String, String)>>,
    ) -> Result<bool> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )
        .map_err(sqlite_err("begin import once"))?;
        let done: Option<String> = tx
            .query_row(
                "SELECT value FROM meta WHERE key = 'names_migrated'",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(sqlite_err("import once: read flag"))?;
        if done.as_deref() == Some("1") {
            return Ok(false);
        }
        let pairs = load()?;
        let now = now_secs();
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO name_index (name, cid, updated_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT(name) DO UPDATE SET cid = excluded.cid, updated_at = excluded.updated_at",
                )
                .map_err(sqlite_err("prepare import once"))?;
            for (name, cid) in &pairs {
                stmt.execute(rusqlite::params![name, cid, now])
                    .map_err(sqlite_err("import once row"))?;
            }
        }
        tx.execute(
            "INSERT INTO meta (key, value) VALUES ('names_migrated', '1')
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [],
        )
        .map_err(sqlite_err("import once: set flag"))?;
        tx.commit().map_err(sqlite_err("commit import once"))?;
        Ok(true)
    }

    /// Whether the one-time JSON→SQLite name migration has already run for this store.
    pub fn names_migrated(&self) -> Result<bool> {
        Ok(self.meta_get("names_migrated")?.as_deref() == Some("1"))
    }

    /// Record that the one-time JSON→SQLite name migration has completed.
    pub fn mark_names_migrated(&self) -> Result<()> {
        self.meta_set("names_migrated", "1")
    }

    // ── block metadata structured queries (Phase 2) ──────────────────────────────────

    /// A block's full indexed metadata, if present.
    pub fn block_meta(&self, cid: &str) -> Result<Option<BlockMeta>> {
        self.conn
            .query_row(
                "SELECT cid, kind, created_at, text, outbound_links, vec_id
                 FROM block_index WHERE cid = ?1",
                [cid],
                |row| {
                    Ok(BlockMeta {
                        cid: row.get(0)?,
                        kind: row.get(1)?,
                        created_at: row.get(2)?,
                        text: row.get(3)?,
                        outbound_links: parse_links(row.get::<_, Option<String>>(4)?),
                        vec_id: row.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(sqlite_err("block_meta"))
    }

    /// CIDs whose `created_at` falls within `[start, end]` (inclusive; `None` = unbounded on
    /// that side), newest first. Blocks with no timestamp are excluded once either bound is set.
    pub fn blocks_in_range(&self, start: Option<i64>, end: Option<i64>) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT cid FROM block_index
                 WHERE (?1 IS NULL OR created_at >= ?1)
                   AND (?2 IS NULL OR created_at <= ?2)
                 ORDER BY created_at DESC, cid",
            )
            .map_err(sqlite_err("prepare blocks_in_range"))?;
        let rows = stmt
            .query_map(rusqlite::params![start, end], |row| row.get::<_, String>(0))
            .map_err(sqlite_err("query blocks_in_range"))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(sqlite_err("row blocks_in_range"))?);
        }
        Ok(out)
    }

    /// The outbound link CIDs of a single block (empty if absent or unlinked).
    pub fn outbound_links_of(&self, cid: &str) -> Result<Vec<String>> {
        let raw = self
            .conn
            .query_row(
                "SELECT outbound_links FROM block_index WHERE cid = ?1",
                [cid],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(sqlite_err("outbound_links_of"))?;
        Ok(parse_links(raw.flatten()))
    }

    /// The full directed link graph `(cid, outbound CIDs)` for every indexed block — the
    /// input PageRank needs (Phase 2b moves the gravity computation onto this).
    pub fn link_graph(&self) -> Result<Vec<(String, Vec<String>)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT cid, outbound_links FROM block_index")
            .map_err(sqlite_err("prepare link_graph"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })
            .map_err(sqlite_err("query link_graph"))?;
        let mut out = Vec::new();
        for row in rows {
            let (cid, links) = row.map_err(sqlite_err("row link_graph"))?;
            out.push((cid, parse_links(links)));
        }
        Ok(out)
    }
}

/// The result of comparing the SQLite `name_index` against a reference `name → CID` map
/// (the JSON `NameIndex`'s view). An empty report means the two backings resolve identically.
///
/// Phase 0 scaffolding: Phase 1 feeds the live JSON index in as `expected` and asserts
/// [`in_parity`](NameParity::in_parity) before retiring `names.json` / `names.log`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct NameParity {
    /// Names in the reference that SQLite cannot resolve.
    pub missing: Vec<String>,
    /// Names SQLite resolves that the reference does not have.
    pub extra: Vec<String>,
    /// Names in both that point at different CIDs: `(name, expected_cid, sqlite_cid)`.
    pub mismatched: Vec<(String, String, String)>,
}

impl NameParity {
    /// True when the SQLite name index matches the reference exactly.
    pub fn in_parity(&self) -> bool {
        self.missing.is_empty() && self.extra.is_empty() && self.mismatched.is_empty()
    }
}

impl IndexDb {
    /// Compare this index's `name_index` against a reference `name → CID` map (the JSON
    /// `NameIndex`'s bindings) and report every difference. The Phase 0 parity harness:
    /// Phase 1 drives it with the live JSON index to prove equivalence before retiring it.
    pub fn name_parity(&self, expected: &BTreeMap<String, String>) -> Result<NameParity> {
        let actual: BTreeMap<String, String> = self.iter_names()?.into_iter().collect();
        let mut report = NameParity::default();
        for (name, want) in expected {
            match actual.get(name) {
                None => report.missing.push(name.clone()),
                Some(got) if got != want => {
                    report
                        .mismatched
                        .push((name.clone(), want.clone(), got.clone()));
                }
                Some(_) => {}
            }
        }
        for name in actual.keys() {
            if !expected.contains_key(name) {
                report.extra.push(name.clone());
            }
        }
        Ok(report)
    }
}

impl MemCli {
    /// Open the always-on local index for this store (`<store>/index.db`). The kernel calls
    /// this once on startup (under `CONCIERGE_INDEX=sqlite`) and holds the handle warm; this
    /// is the `MemCli` seam through which every client shares the one connection.
    pub fn open_index(&self) -> Result<IndexDb> {
        IndexDb::open(&self.store_dir()?.join("index.db"))
    }

    /// One-time import of the JSON name index (`names.json` + log) into the SQLite
    /// `name_index`, returning a [`NameParity`] report that proves the two resolve
    /// identically. Idempotent: the import is skipped once `names_migrated` is set (the
    /// upsert would be harmless anyway). **Phase 1a — no read/write cutover yet:** the JSON
    /// index stays authoritative until Phase 1b flips the `bind`/`resolve`/`names` seam, so
    /// this is safe to run under either backend.
    ///
    /// The original `names.json` / `names.log` are **retired in place, not deleted**: once
    /// the SQLite backend is active they are no longer read or written, but the files remain
    /// (a rollback safety net). Note this makes the cutover **one-way** — names bound while
    /// running on SQLite are not mirrored back to the frozen JSON, so switching
    /// `CONCIERGE_INDEX` back to `json` would lose any SQLite-era binds.
    pub fn migrate_names_to_index(&self) -> Result<NameParity> {
        let index = self.open_index()?;
        self.ensure_names_imported(&index)?;
        let expected = self.json_names_map()?;
        index.name_parity(&expected)
    }

    /// One-time import of the JSON name index (`names.json` + log) into SQLite. Idempotent
    /// — gated by the `names_migrated` meta flag, and the import itself is an upsert — so it
    /// is safe to call on every first open of the index handle. Shared by the explicit
    /// [`migrate_names_to_index`](Self::migrate_names_to_index) and the lazy `with_index`
    /// open in Phase 1b.
    pub(crate) fn ensure_names_imported(&self, index: &IndexDb) -> Result<()> {
        if index.names_migrated()? {
            return Ok(());
        }
        index
            .import_names_once(|| Ok(self.json_names_map()?.into_iter().collect()))
            .map(|_| ())
    }

    /// The current `name → CID` bindings as the JSON `NameIndex` resolves them (snapshot +
    /// replayed log). The migration source and the parity reference.
    pub(crate) fn json_names_map(&self) -> Result<BTreeMap<String, String>> {
        let names_path = self.store_dir()?.join("names.json");
        let json = mem::names::NameIndex::load(&names_path)
            .map_err(|error| Error::Io(format!("index: load names.json: {error}")))?;
        Ok(json
            .snapshot_map()
            .iter()
            .map(|(name, cid)| (name.clone(), cid.to_string()))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> IndexDb {
        IndexDb::open_in_memory().unwrap()
    }

    #[test]
    fn schema_init_is_idempotent_and_records_version() {
        let db = db();
        assert_eq!(db.schema_version().unwrap(), SCHEMA_VERSION);
        // Re-running migrations must be a no-op (create-if-not-exists).
        db.migrate().unwrap();
        db.migrate().unwrap();
        assert_eq!(db.schema_version().unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn meta_roundtrips() {
        let db = db();
        assert_eq!(db.meta_get("last_indexed_seq").unwrap(), None);
        db.meta_set("last_indexed_seq", "42").unwrap();
        assert_eq!(
            db.meta_get("last_indexed_seq").unwrap().as_deref(),
            Some("42")
        );
        // Upsert overwrites.
        db.meta_set("last_indexed_seq", "43").unwrap();
        assert_eq!(
            db.meta_get("last_indexed_seq").unwrap().as_deref(),
            Some("43")
        );
    }

    #[test]
    fn name_index_binds_rebinds_resolves_unbinds_and_iterates() {
        let db = db();
        assert_eq!(db.resolve_name("alice").unwrap(), None);

        db.bind_name("alice", "bafyA").unwrap();
        db.bind_name("bob", "bafyB").unwrap();
        assert_eq!(db.resolve_name("alice").unwrap().as_deref(), Some("bafyA"));
        assert_eq!(db.name_count().unwrap(), 2);

        // Rebind updates in place (no duplicate row).
        db.bind_name("alice", "bafyA2").unwrap();
        assert_eq!(db.resolve_name("alice").unwrap().as_deref(), Some("bafyA2"));
        assert_eq!(db.name_count().unwrap(), 2);

        // Sorted iteration.
        assert_eq!(
            db.iter_names().unwrap(),
            vec![
                ("alice".to_string(), "bafyA2".to_string()),
                ("bob".to_string(), "bafyB".to_string()),
            ]
        );

        // Unbind is idempotent.
        db.unbind_name("alice").unwrap();
        db.unbind_name("alice").unwrap();
        assert_eq!(db.resolve_name("alice").unwrap(), None);
        assert_eq!(db.name_count().unwrap(), 1);
    }

    #[test]
    fn block_metadata_upserts_filters_and_tracks_embeddings() {
        let db = db();
        db.upsert_block("bafy1", "prompt", Some(100), Some("hello"), None)
            .unwrap();
        db.upsert_block(
            "bafy2",
            "response",
            Some(200),
            Some("world"),
            Some("[\"bafy1\"]"),
        )
        .unwrap();
        db.upsert_block("bafy3", "prompt", Some(300), Some("again"), None)
            .unwrap();

        // Filter by kind, newest first.
        assert_eq!(
            db.blocks_by_kind("prompt").unwrap(),
            vec!["bafy3".to_string(), "bafy1".to_string()]
        );

        // All three await embeddings.
        let mut missing = db.missing_embeddings(10).unwrap();
        missing.sort();
        assert_eq!(missing, vec!["bafy1", "bafy2", "bafy3"]);

        // Attaching a vec_id removes it from the missing set and survives a metadata re-upsert.
        db.set_vec_id("bafy1", 7).unwrap();
        db.upsert_block("bafy1", "prompt", Some(101), Some("hello!"), None)
            .unwrap();
        let mut missing = db.missing_embeddings(10).unwrap();
        missing.sort();
        assert_eq!(missing, vec!["bafy2", "bafy3"]);

        // Re-upserting must not have cleared the vec_id.
        assert!(!db
            .missing_embeddings(10)
            .unwrap()
            .contains(&"bafy1".to_string()));

        // Setting a vec_id on a missing block is an error (no silent no-op).
        assert!(db.set_vec_id("nope", 1).is_err());
    }

    #[test]
    fn migrate_rejects_a_newer_schema_version() {
        // A DB stamped by a future build must not be silently downgraded — that would
        // strand whatever a later migration added. Opening it should fail loudly.
        let db = db();
        db.meta_set("schema_version", &(SCHEMA_VERSION + 1).to_string())
            .unwrap();
        let err = db.migrate().unwrap_err().to_string();
        assert!(err.contains("newer than this build"), "got: {err}");
    }

    #[test]
    fn migrate_upgrades_an_older_schema_version() {
        // An older DB is brought forward to the current version (stepwise migrations would
        // run here as they are added); the recorded version ends current.
        let db = db();
        db.meta_set("schema_version", "0").unwrap();
        db.migrate().unwrap();
        assert_eq!(db.schema_version().unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn migrate_errors_on_a_corrupt_schema_version() {
        let db = db();
        db.meta_set("schema_version", "not-a-number").unwrap();
        let err = db.migrate().unwrap_err().to_string();
        assert!(err.contains("corrupt schema_version"), "got: {err}");
    }

    #[test]
    fn open_persists_across_reopen() {
        // The on-disk (WAL) path, not just `:memory:`: data written, the handle dropped,
        // then reopened from the same file must still resolve.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".concierge/index.db");
        {
            let db = IndexDb::open(&path).unwrap();
            db.bind_name("current-project", "bafyPersist").unwrap();
            db.upsert_block("bafyPersist", "prompt", Some(1), Some("hi"), None)
                .unwrap();
        } // handle dropped — only the file remains
        let reopened = IndexDb::open(&path).unwrap();
        assert_eq!(reopened.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(
            reopened.resolve_name("current-project").unwrap().as_deref(),
            Some("bafyPersist")
        );
        assert_eq!(reopened.name_count().unwrap(), 1);
    }

    #[test]
    fn name_parity_reports_missing_extra_and_mismatched() {
        let db = db();
        db.bind_name("alice", "bafyA").unwrap();
        db.bind_name("bob", "bafyB").unwrap(); // diverges from expected below
        db.bind_name("carol", "bafyC").unwrap(); // extra (not in expected)

        // Exact match → empty, in-parity report.
        let mut exact = BTreeMap::new();
        exact.insert("alice".to_string(), "bafyA".to_string());
        exact.insert("bob".to_string(), "bafyB".to_string());
        exact.insert("carol".to_string(), "bafyC".to_string());
        assert!(db.name_parity(&exact).unwrap().in_parity());

        // Introduce a missing name, a CID mismatch, and leave an extra.
        let mut expected = BTreeMap::new();
        expected.insert("alice".to_string(), "bafyA".to_string()); // ok
        expected.insert("bob".to_string(), "bafyB_other".to_string()); // mismatch
        expected.insert("dave".to_string(), "bafyD".to_string()); // missing in SQLite
        let report = db.name_parity(&expected).unwrap();
        assert!(!report.in_parity());
        assert_eq!(report.missing, vec!["dave".to_string()]);
        assert_eq!(report.extra, vec!["carol".to_string()]);
        assert_eq!(
            report.mismatched,
            vec![(
                "bob".to_string(),
                "bafyB_other".to_string(),
                "bafyB".to_string()
            )]
        );
    }

    #[test]
    fn index_backend_parses_values_without_touching_global_env() {
        // Test the pure parser directly: no env mutation, so this can never race a parallel
        // test that reads `CONCIERGE_INDEX` through `MemCli::new`. (`from_env` is just this
        // over `std::env::var`, defaulting to `Json` when unset.)
        assert_eq!(IndexBackend::parse("sqlite"), IndexBackend::Sqlite);
        assert_eq!(IndexBackend::parse("SQLite"), IndexBackend::Sqlite); // case-insensitive
        assert_eq!(IndexBackend::parse("json"), IndexBackend::Json);
        assert_eq!(IndexBackend::parse(""), IndexBackend::Json); // empty → default
        assert_eq!(IndexBackend::parse("   "), IndexBackend::Json); // blank → default
        assert_eq!(IndexBackend::parse("sqlit"), IndexBackend::Json); // typo → default, not sqlite
    }

    #[test]
    fn import_names_is_transactional_and_idempotent() {
        let db = db();
        let pairs = vec![
            ("alice".to_string(), "bafyA".to_string()),
            ("bob".to_string(), "bafyB".to_string()),
        ];
        assert_eq!(db.import_names(&pairs).unwrap(), 2);
        assert_eq!(db.resolve_name("alice").unwrap().as_deref(), Some("bafyA"));
        assert_eq!(db.name_count().unwrap(), 2);

        // Re-import upserts (idempotent) and stays in parity with the same map.
        db.import_names(&pairs).unwrap();
        assert_eq!(db.name_count().unwrap(), 2);
        let expected: BTreeMap<String, String> = pairs.iter().cloned().collect();
        assert!(db.name_parity(&expected).unwrap().in_parity());

        // The migration flag round-trips.
        assert!(!db.names_migrated().unwrap());
        db.mark_names_migrated().unwrap();
        assert!(db.names_migrated().unwrap());
    }

    #[test]
    fn migrate_imports_names_json_and_reports_parity() {
        use crate::binding::{CoreBinding, Node};
        let dir = tempfile::tempdir().unwrap();
        let mem = MemCli::new(dir.path());

        // Seed the JSON name index via the normal bind path (writes names.json).
        let a = mem
            .put_node(&Node {
                kind: "memory".to_string(),
                fields_json: r#"{"text":"a","kind":"project"}"#.to_string(),
            })
            .unwrap();
        let b = mem
            .put_node(&Node {
                kind: "memory".to_string(),
                fields_json: r#"{"text":"b","kind":"project"}"#.to_string(),
            })
            .unwrap();
        mem.bind("alice", &a).unwrap();
        mem.bind("bob", &b).unwrap();

        // First migration imports everything; SQLite resolves identically to the JSON index.
        let report = mem.migrate_names_to_index().unwrap();
        assert!(report.in_parity(), "{report:?}");

        let index = mem.open_index().unwrap();
        assert_eq!(
            index.resolve_name("alice").unwrap().as_deref(),
            Some(a.0.as_str())
        );
        assert_eq!(
            index.resolve_name("bob").unwrap().as_deref(),
            Some(b.0.as_str())
        );
        assert!(index.names_migrated().unwrap());

        // Idempotent: a second migration is a no-op and still in parity.
        assert!(mem.migrate_names_to_index().unwrap().in_parity());
    }

    #[test]
    fn sqlite_backend_routes_names_and_does_not_write_names_json() {
        use crate::binding::{CoreBinding, GcPolicy, Node};
        let dir = tempfile::tempdir().unwrap();
        // Explicit backend (no global env) so this never races other tests.
        let mem = MemCli::new_with_backend(dir.path(), IndexBackend::Sqlite);

        let a = mem
            .put_node(&Node {
                kind: "memory".to_string(),
                fields_json: r#"{"text":"a","kind":"project"}"#.to_string(),
            })
            .unwrap();
        let b = mem
            .put_node(&Node {
                kind: "memory".to_string(),
                fields_json: r#"{"text":"b","kind":"project"}"#.to_string(),
            })
            .unwrap();
        mem.bind("alice", &a).unwrap();
        mem.bind("bob", &b).unwrap();

        // resolve + names route through SQLite.
        assert_eq!(mem.resolve("alice").unwrap(), a);
        let mut names = mem.names().unwrap();
        names.sort();
        assert_eq!(
            names,
            vec![
                ("alice".to_string(), a.clone()),
                ("bob".to_string(), b.clone())
            ]
        );

        // Rebind updates in place; an unknown name is NameUnbound.
        mem.bind("alice", &b).unwrap();
        assert_eq!(mem.resolve("alice").unwrap(), b);
        assert!(matches!(
            mem.resolve("ghost"),
            Err(crate::error::Error::NameUnbound(_))
        ));

        // Under SQLite: the DB is the read index; `names.log` is the durable canonical
        // journal (Phase 4) so a deleted index.db rebuilds; the compacted `names.json`
        // snapshot is only written once the log grows past the compaction threshold (not
        // here, with a couple of binds).
        let store = mem.store_dir().unwrap();
        assert!(store.join("index.db").exists(), "index.db missing");
        assert!(
            store.join("names.log").exists(),
            "durable names.log written"
        );
        assert!(
            !store.join("names.json").exists(),
            "no compaction at this size"
        );

        // GC hydrates its roots from the index (must not error; named roots survive).
        let cp = mem.checkpoint("latest", &a, None).unwrap();
        mem.bind("latest", &cp).unwrap();
        mem.gc(&GcPolicy::default()).unwrap();
        assert_eq!(mem.resolve("latest").unwrap(), cp);
        assert_eq!(mem.resolve("bob").unwrap(), b);
    }

    // Parity with the JSON `names.rs` suite, exercised through the SQLite backend: durable
    // across a fresh handle (process restart), rebind-takes-latest, unknown-name errors.
    #[test]
    fn sqlite_names_survive_a_fresh_handle_and_rebind_takes_latest() {
        use crate::binding::{CoreBinding, Node};
        let dir = tempfile::tempdir().unwrap();
        let put = |mem: &MemCli, text: &str| {
            mem.put_node(&Node {
                kind: "memory".to_string(),
                fields_json: format!(r#"{{"text":"{text}","kind":"project"}}"#),
            })
            .unwrap()
        };

        let (a, b) = {
            // First "process": bind, rebind, then drop the handle (and its connection).
            let mem = MemCli::new_with_backend(dir.path(), IndexBackend::Sqlite);
            let a = put(&mem, "a");
            let b = put(&mem, "b");
            mem.bind("head", &a).unwrap();
            mem.bind("head", &b).unwrap(); // rebind: latest wins, no duplicate
            assert_eq!(mem.resolve("head").unwrap(), b);
            (a, b)
        };

        // Second "process": a fresh handle on the same store reads the committed binds from
        // the DB — no JSON file involved.
        let reopened = MemCli::new_with_backend(dir.path(), IndexBackend::Sqlite);
        assert_eq!(reopened.resolve("head").unwrap(), b);
        assert_ne!(reopened.resolve("head").unwrap(), a);
        assert!(matches!(
            reopened.resolve("missing"),
            Err(crate::error::Error::NameUnbound(_))
        ));
        assert!(!dir.path().join(".concierge/names.json").exists());
    }

    // Regression for the missing `busy_timeout`: two independent connections (separate
    // `MemCli` handles, no shared `Arc`) writing to the same store must both succeed rather
    // than one failing with `SQLITE_BUSY`. This is the cross-process writer reality (kernel
    // capture + CLI + MCP + GUI) reproduced in-process.
    #[test]
    fn sqlite_two_independent_connections_can_both_write() {
        use crate::binding::{CoreBinding, Node};
        let dir = tempfile::tempdir().unwrap();
        let put = |mem: &MemCli, text: &str| {
            mem.put_node(&Node {
                kind: "memory".to_string(),
                fields_json: format!(r#"{{"text":"{text}","kind":"project"}}"#),
            })
            .unwrap()
        };

        let one = MemCli::new_with_backend(dir.path(), IndexBackend::Sqlite);
        let two = MemCli::new_with_backend(dir.path(), IndexBackend::Sqlite);
        let a = put(&one, "from-one");
        let b = put(&two, "from-two");

        one.bind("one", &a).unwrap();
        two.bind("two", &b).unwrap();

        // Either connection sees both writes — one shared DB, two writers, no busy error.
        assert_eq!(one.resolve("two").unwrap(), b);
        assert_eq!(two.resolve("one").unwrap(), a);
    }

    #[test]
    fn block_index_structured_queries_filter_by_kind_time_and_links() {
        let db = db();
        db.upsert_block("c1", "memory", Some(100), Some("a"), Some(r#"["c2","c3"]"#))
            .unwrap();
        db.upsert_block("c2", "checkpoint", Some(200), None, Some("[]"))
            .unwrap();
        db.upsert_block("c3", "memory", Some(300), Some("c"), None)
            .unwrap();

        // block_meta decodes the link array.
        let meta = db.block_meta("c1").unwrap().unwrap();
        assert_eq!(meta.kind, "memory");
        assert_eq!(meta.created_at, Some(100));
        assert_eq!(
            meta.outbound_links,
            vec!["c2".to_string(), "c3".to_string()]
        );
        assert_eq!(db.block_meta("missing").unwrap(), None);

        // Kind filter (newest first) + inclusive time range.
        assert_eq!(
            db.blocks_by_kind("memory").unwrap(),
            vec!["c3".to_string(), "c1".to_string()]
        );
        assert_eq!(
            db.blocks_in_range(Some(150), Some(250)).unwrap(),
            vec!["c2".to_string()]
        );
        assert_eq!(db.blocks_in_range(None, None).unwrap().len(), 3);

        // Per-block links + the full directed graph (PageRank input).
        assert_eq!(
            db.outbound_links_of("c1").unwrap(),
            vec!["c2".to_string(), "c3".to_string()]
        );
        assert!(db.outbound_links_of("c3").unwrap().is_empty());
        let mut graph = db.link_graph().unwrap();
        graph.sort();
        assert_eq!(
            graph,
            vec![
                ("c1".to_string(), vec!["c2".to_string(), "c3".to_string()]),
                ("c2".to_string(), vec![]),
                ("c3".to_string(), vec![]),
            ]
        );
    }

    #[test]
    fn blocks_in_range_excludes_null_timestamps_only_when_bounded() {
        let db = db();
        db.upsert_block("dated", "memory", Some(100), None, None)
            .unwrap();
        db.upsert_block("undated", "memory", None, None, None)
            .unwrap();

        // A bound on either side excludes the timestamp-less block (NULL fails the compare).
        assert_eq!(db.blocks_in_range(Some(0), None).unwrap(), vec!["dated"]);
        assert_eq!(db.blocks_in_range(None, Some(200)).unwrap(), vec!["dated"]);
        // Fully unbounded returns everything, timestamp or not.
        let mut all = db.blocks_in_range(None, None).unwrap();
        all.sort();
        assert_eq!(all, vec!["dated".to_string(), "undated".to_string()]);
    }

    #[test]
    fn block_index_is_populated_on_put_via_the_binding() {
        use crate::binding::{CoreBinding, Node};
        let dir = tempfile::tempdir().unwrap();
        let mem = MemCli::new_with_backend(dir.path(), IndexBackend::Sqlite);

        let a = mem
            .put_node(&Node {
                kind: "memory".to_string(),
                fields_json: r#"{"text":"alpha","kind":"project"}"#.to_string(),
            })
            .unwrap();
        // A checkpoint links to its root (`a`) — a real, schema-typed link.
        let cp = mem.checkpoint("latest", &a, None).unwrap();
        let index = mem.open_index().unwrap();

        // `a`: kind/text/created_at recorded; links match the canonical extraction.
        let ma = index.block_meta(&a.0).unwrap().expect("a indexed on put");
        assert_eq!(ma.kind, "memory");
        // Canonical searchable text (all string leaves), not just the `text` field.
        assert!(
            ma.text.as_deref().unwrap_or_default().contains("alpha"),
            "expected canonical text to contain the body text: {:?}",
            ma.text
        );
        assert!(ma.created_at.is_some());
        let canonical_a: Vec<String> = mem
            .outbound_links(&a)
            .unwrap()
            .into_iter()
            .map(|link| link.0)
            .collect();
        assert_eq!(ma.outbound_links, canonical_a);

        // `cp`: indexed as a checkpoint; its links MATCH the canonical extraction (the Phase 2
        // parity property the SQL graph relies on) and are non-trivial (point at the root).
        let mcp = index
            .block_meta(&cp.0)
            .unwrap()
            .expect("checkpoint indexed on put");
        assert_eq!(mcp.kind, "checkpoint");
        let canonical_cp: Vec<String> = mem
            .outbound_links(&cp)
            .unwrap()
            .into_iter()
            .map(|link| link.0)
            .collect();
        assert_eq!(mcp.outbound_links, canonical_cp);
        assert!(
            canonical_cp.contains(&a.0),
            "checkpoint should link its root: {canonical_cp:?}"
        );

        // Structured queries see both blocks.
        assert!(index.blocks_by_kind("memory").unwrap().contains(&a.0));
        assert!(index.blocks_by_kind("checkpoint").unwrap().contains(&cp.0));

        // A non-`{text:…}` node records the *canonical* searchable text (all string leaves),
        // not just a `body.text` field — the exact text the Librarian embeds. Before the fix
        // this decision's `text` would have been NULL.
        let d = mem
            .put_node(&Node {
                kind: "decision".to_string(),
                fields_json:
                    r#"{"question":"lock egress?","choice":"adopt the egress lock","rationale":"sovereign default"}"#
                        .to_string(),
            })
            .unwrap();
        let md = index
            .block_meta(&d.0)
            .unwrap()
            .expect("decision indexed on put");
        let text = md
            .text
            .expect("decision should record canonical searchable text");
        for needle in ["lock egress?", "adopt the egress lock", "sovereign default"] {
            assert!(text.contains(needle), "missing {needle:?} in {text:?}");
        }
    }

    #[test]
    fn names_survive_index_db_loss_via_names_log() {
        use crate::binding::{CoreBinding, Node};
        let dir = tempfile::tempdir().unwrap();
        let put = |mem: &MemCli, text: &str| {
            mem.put_node(&Node {
                kind: "memory".to_string(),
                fields_json: format!(r#"{{"text":"{text}","kind":"project"}}"#),
            })
            .unwrap()
        };

        let store;
        let (a, b) = {
            let mem = MemCli::new_with_backend(dir.path(), IndexBackend::Sqlite);
            store = mem.store_dir().unwrap();
            let a = put(&mem, "a");
            let b = put(&mem, "b");
            mem.bind("alice", &a).unwrap();
            mem.bind("bob", &b).unwrap();
            assert_eq!(mem.resolve("alice").unwrap(), a);
            (a, b)
        }; // first handle dropped → its SQLite connection closes

        // Lose the derived index (deletion / corruption). The canonical names.log remains.
        for file in ["index.db", "index.db-wal", "index.db-shm"] {
            let _ = std::fs::remove_file(store.join(file));
        }
        assert!(!store.join("index.db").exists());
        assert!(
            store.join("names.log").exists(),
            "durable names journal kept"
        );

        // A fresh handle rebuilds name_index from names.log on first use — names survive.
        let mem2 = MemCli::new_with_backend(dir.path(), IndexBackend::Sqlite);
        assert_eq!(mem2.resolve("alice").unwrap(), a);
        assert_eq!(mem2.resolve("bob").unwrap(), b);
    }

    #[test]
    fn rebuild_index_drops_derived_and_reheals_names_and_blocks() {
        use crate::binding::{CoreBinding, Node};
        let dir = tempfile::tempdir().unwrap();
        let mem = MemCli::new_with_backend(dir.path(), IndexBackend::Sqlite);
        let store = mem.store_dir().unwrap();
        let a = mem
            .put_node(&Node {
                kind: "memory".to_string(),
                fields_json: r#"{"text":"alpha","kind":"project"}"#.to_string(),
            })
            .unwrap();
        mem.bind("alice", &a).unwrap();
        mem.backfill_block_index().unwrap();

        // The derived index exists and the block is catalogued.
        assert!(store.join("index.db").exists());
        assert!(mem
            .open_index()
            .unwrap()
            .block_meta(&a.0)
            .unwrap()
            .is_some());

        // `index rebuild` drops the derived files; canonical blocks + names journal stay.
        let removed = mem.rebuild_index().unwrap();
        assert!(
            removed.iter().any(|p| p.ends_with("index.db")),
            "index.db should be removed: {removed:?}"
        );
        assert!(!store.join("index.db").exists());
        assert!(store.join("names.log").exists(), "names journal kept");

        // A fresh handle re-heals BOTH: names replay from the log, block_index re-derives from
        // the blocks (the plan's "delete index.db → names and search still work").
        let mem2 = MemCli::new_with_backend(dir.path(), IndexBackend::Sqlite);
        mem2.warm_index().unwrap();
        assert_eq!(mem2.resolve("alice").unwrap(), a);
        assert!(
            mem2.open_index()
                .unwrap()
                .block_meta(&a.0)
                .unwrap()
                .is_some(),
            "block_index should re-derive from blocks after rebuild"
        );
    }

    #[test]
    fn backfill_is_skipped_once_complete_so_a_warm_start_does_no_walk() {
        use crate::binding::{CoreBinding, Node};
        let dir = tempfile::tempdir().unwrap();
        let mem = MemCli::new_with_backend(dir.path(), IndexBackend::Sqlite);
        let a = mem
            .put_node(&Node {
                kind: "memory".to_string(),
                fields_json: r#"{"text":"alpha","kind":"project"}"#.to_string(),
            })
            .unwrap();
        mem.bind("alice", &a).unwrap();

        // First backfill walks the scope; once the `blocks_backfilled` flag is set the second
        // is a no-op — the "no walk when the catalog is current" guarantee.
        assert!(mem.backfill_block_index().unwrap() >= 1);
        assert_eq!(mem.backfill_block_index().unwrap(), 0, "must not re-walk");
    }
}
