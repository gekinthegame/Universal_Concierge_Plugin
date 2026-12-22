//! The mutable name index — THE one place mutation is legal. Immutable CIDs
//! can't answer "my *current* project"; this maps human/model-friendly names to
//! the latest root CID. Lives beside the blocks, NOT inside the DAG.
//!
//! Well-known names (conventions, not hardcoded types):
//! `current-project`, `active-agent-memory`, `user-profile`, `task-head`,
//! `convo:<id>`, `skill:<name>`.
//!
//! Tracing of a bind happens one layer up in `store` (the orchestration layer);
//! this layer stays pure so it can be tested in isolation.

use crate::cid::Cid;
use atomic_write_file::AtomicWriteFile;
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::PathBuf;

/// Persisted as `.concierge/names.json` (name -> cid string). Allowed to be
/// boring. Writes go through `AtomicWriteFile` (temp + rename), so this — the
/// only mutable state in the system — can never be left partially written.
/// Append-only on disk: each `bind`/`unbind` appends one record to `names.log` (O(1)),
/// and the full map is compacted to `names.json` periodically. The in-memory `map` is the
/// live state; `load` rebuilds it from the snapshot plus a replay of the log.
pub struct NameIndex {
    /// The compacted snapshot (`names.json`).
    path: PathBuf,
    /// The append-only write log (`names.log`), folded into the snapshot on compaction.
    log_path: PathBuf,
    map: HashMap<String, Cid>,
    /// Records appended since the last compaction; past `COMPACT_THRESHOLD` we compact.
    log_len: usize,
}

/// Compact once the log reaches this many records. Turns ~N whole-file rewrites into
/// ~N/threshold, while keeping replay-on-load cheap.
const COMPACT_THRESHOLD: usize = 256;

/// How the text of an error begins when a log line could not be written AND the log
/// could not be put back as it was: the line may or may not be there, so the name may
/// be bound either way. Every other append error means the log is as it was.
pub const UNCERTAIN: &str = "names-log-uncertain: ";

/// The whole lines of a log, and whether bytes follow the last line break (a record
/// whose write was cut off; it was never answered as done, because a record is done
/// only once its line break is synced).
fn whole_lines(bytes: &[u8]) -> (&[u8], bool) {
    match bytes.iter().rposition(|byte| *byte == b'\n') {
        Some(last) => (&bytes[..=last], last + 1 < bytes.len()),
        None => (&[], !bytes.is_empty()),
    }
}

/// Replay names.log over `map`. How many records it held.
///
/// The log is read as bytes and taken line by line, so one bad byte cannot hide the
/// records before it. Two things are told apart:
///   * bytes after the last line break: a record cut off mid-write. Ignored; nothing
///     ever answered that it was written;
///   * a whole line that is not a record (not UTF-8, not JSON, not a bind or an
///     unbind, a content id that does not parse), or a log that is there and cannot
///     be read: the log is damaged. That is an error, never an empty log: a name
///     silently missing here would let the clean-up remove what it names.
fn replay_log(log_path: &std::path::Path, map: &mut HashMap<String, Cid>) -> anyhow::Result<usize> {
    let bytes = match std::fs::read(log_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => anyhow::bail!("names log {} cannot be read: {error}", log_path.display()),
    };
    let damaged = |number: usize, why: &str| {
        anyhow::anyhow!(
            "names log {} is damaged at line {number} ({why}); no names were loaded from it",
            log_path.display()
        )
    };
    let mut records = 0usize;
    let (whole, _cut_off) = whole_lines(&bytes);
    for (index, line) in whole.split(|byte| *byte == b'\n').enumerate() {
        let number = index + 1;
        let line = std::str::from_utf8(line)
            .map_err(|_| damaged(number, "not text"))?
            .trim();
        if line.is_empty() {
            continue;
        }
        let record: serde_json::Value =
            serde_json::from_str(line).map_err(|_| damaged(number, "not a record"))?;
        if let Some(name) = record.get("u").and_then(|v| v.as_str()) {
            map.remove(name);
        } else if let (Some(name), Some(cid_str)) = (
            record.get("b").and_then(|v| v.as_str()),
            record.get("c").and_then(|v| v.as_str()),
        ) {
            let cid = cid_str
                .parse::<Cid>()
                .map_err(|_| damaged(number, "a content id that cannot be read"))?;
            map.insert(name.to_string(), cid);
        } else {
            return Err(damaged(number, "neither a bind nor an unbind"));
        }
        records += 1;
    }
    Ok(records)
}

fn write_and_sync(file: &mut std::fs::File, bytes: &[u8]) -> std::io::Result<()> {
    file.write_all(bytes)?;
    file.sync_data() // durable, but only one block — not the whole map
}

/// Append one record to the log as a whole line, or leave the log as it was.
///
/// A write or a sync that fails may still have put bytes in the file (all of the line,
/// or a part). So on any failure the log is cut back to the length it had before, and
/// that cut is synced. Only if the cut itself fails is the outcome unknown, and the
/// error then starts with [`UNCERTAIN`].
///
/// A record an earlier crash cut off mid-write (bytes after the last line break) is
/// removed first, so this record is never glued to that fragment and the fragment
/// never becomes a damaged whole line. It was never answered as written.
///
/// `write` is the write-and-sync step, passed in so a test can make it fail.
fn append_line(
    log_path: &std::path::Path,
    record: &serde_json::Value,
    write: impl FnOnce(&mut std::fs::File, &[u8]) -> std::io::Result<()>,
) -> anyhow::Result<()> {
    if let Some(parent) = log_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let mut line = serde_json::to_string(record)?;
    line.push('\n');
    let before = match std::fs::read(log_path) {
        Ok(bytes) => whole_lines(&bytes).0.len() as u64,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => return Err(error.into()),
    };
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)?;
    if file.metadata()?.len() != before {
        cut_back_to(log_path, before)?; // drop the cut-off record
    }
    let Err(error) = write(&mut file, line.as_bytes()) else {
        return Ok(());
    };
    match cut_back_to(log_path, before).and_then(|()| file.sync_data()) {
        Ok(()) => Err(anyhow::anyhow!(
            "the names log could not be written ({error}); it is as it was"
        )),
        Err(cut) => Err(anyhow::anyhow!(
            "{UNCERTAIN}the names log could not be written ({error}) and could not be put back \
             as it was ({cut}), so the last record may or may not be in it"
        )),
    }
}


/// Truncate the log through its own short-lived write handle. The append handle
/// cannot do it on Windows: `set_len` needs FILE_WRITE_DATA, and an append-only
/// handle carries only FILE_APPEND_DATA — the cut was denied there (os error 5),
/// which broke exactly the two recoveries above. The appends themselves stay on
/// the append-mode handle, so concurrent writers still land whole lines at the end.
fn cut_back_to(log_path: &std::path::Path, len: u64) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(log_path)?
        .set_len(len)
}

impl NameIndex {
    /// Load the index: the compacted snapshot (`names.json`), then a replay of the
    /// append-only log (`names.log`) on top. Starts empty if neither exists.
    pub fn load(path: impl Into<PathBuf>) -> anyhow::Result<Self> {
        let path = path.into();
        let log_path = path.with_extension("log");
        // Base snapshot (whole-file JSON). Strict parse — a corrupt snapshot is a real error.
        let mut map = if path.try_exists()? {
            let content = std::fs::read_to_string(&path)?;
            // On disk, CIDs are stored as their canonical strings; parse them
            // back explicitly rather than relying on a format-specific serde.
            let raw: BTreeMap<String, String> = serde_json::from_str(&content)
                .map_err(|e| anyhow::anyhow!("names index parse: {e}"))?;
            let mut map = HashMap::with_capacity(raw.len());
            for (name, cid_str) in raw {
                let cid: Cid = cid_str
                    .parse()
                    .map_err(|e| anyhow::anyhow!("names index: bad CID for {name:?}: {e}"))?;
                map.insert(name, cid);
            }
            map
        } else {
            HashMap::new()
        };
        // Replay the append-only log over the snapshot.
        let log_len = replay_log(&log_path, &mut map)?;
        // Loading only READS. It used to fold a long log into the snapshot here, which
        // made every reader a writer of names.json: a reader holding an older view could
        // write it over a bind made meanwhile (CK264-R2). A long log is folded in by the
        // next `bind`/`unbind` instead (`maybe_compact`), which the caller serializes.
        Ok(Self {
            path,
            log_path,
            map,
            log_len,
        })
    }

    /// The only mutable operation in the system. Point a name at a root CID. O(1): appends
    /// one record to the log (no whole-file rewrite); the snapshot is compacted periodically.
    ///
    /// The appended, synced line IS the bind. `Err` means the line is not in the log
    /// and the name is bound as it was (the one exception is an error whose text
    /// starts with [`UNCERTAIN`]). Folding the log into the snapshot afterwards is
    /// upkeep: if it fails the bind is still done and still `Ok`, and the next write
    /// tries the fold again.
    pub fn bind(&mut self, name: &str, root: Cid) -> anyhow::Result<()> {
        self.append(&serde_json::json!({ "b": name, "c": root.to_string() }))?;
        self.map.insert(name.to_string(), root);
        self.fold_if_due();
        Ok(())
    }

    /// Remove a name binding, persisting atomically. Returns whether the name was
    /// bound. Used to forget a pointer entirely (e.g. deleting a message thread) —
    /// the content-addressed blocks it referenced are untouched.
    pub fn unbind(&mut self, name: &str) -> anyhow::Result<bool> {
        if !self.map.contains_key(name) {
            return Ok(false);
        }
        // As in `bind`: the appended line is the unbind; the fold after it is upkeep.
        self.append(&serde_json::json!({ "u": name }))?;
        self.map.remove(name);
        self.fold_if_due();
        Ok(true)
    }

    /// Resolve a name to its current root CID.
    pub fn resolve(&self, name: &str) -> anyhow::Result<Cid> {
        self.map
            .get(name)
            .copied()
            .ok_or_else(|| anyhow::anyhow!("no name bound: {name:?}"))
    }

    /// The names as they are on disk now, which another program may have changed.
    pub fn reload(&self) -> anyhow::Result<Self> {
        Self::load(&self.path)
    }

    /// All current bindings, for listing (`mem ls`).
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Cid)> {
        self.map.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// Build an index from an already-parsed map (a warm cache) without touching disk —
    /// avoids re-parsing the snapshot + replaying the log. The log path is derived from
    /// `path`, so subsequent `bind`/`unbind` still append correctly.
    pub fn from_map(path: impl Into<PathBuf>, map: HashMap<String, Cid>) -> Self {
        let path = path.into();
        let log_path = path.with_extension("log");
        Self {
            path,
            log_path,
            map,
            log_len: 0,
        }
    }

    /// Durably append a bind record to the names log **without** loading or holding the map.
    /// For a derived backend (the SQLite index) that owns the authoritative map elsewhere but
    /// keeps this log as the canonical, replayable durable journal — so a deleted/corrupt
    /// index.db rebuilds from it. O(1): one appended line + fsync, no snapshot rewrite and no
    /// compaction (the backend compacts via `from_map(..).compact()`). `names_path` is the
    /// snapshot path (`names.json`); the log is its `.log` sibling, matching `load`.
    pub fn append_bind_to_log(
        names_path: &std::path::Path,
        name: &str,
        root: &Cid,
    ) -> anyhow::Result<()> {
        Self::append_log_record(
            names_path,
            &serde_json::json!({ "b": name, "c": root.to_string() }),
        )
    }

    /// Durably append an unbind record to the names log (see [`append_bind_to_log`]).
    pub fn append_unbind_to_log(names_path: &std::path::Path, name: &str) -> anyhow::Result<()> {
        Self::append_log_record(names_path, &serde_json::json!({ "u": name }))
    }

    fn append_log_record(
        names_path: &std::path::Path,
        record: &serde_json::Value,
    ) -> anyhow::Result<()> {
        append_line(&names_path.with_extension("log"), record, write_and_sync)
    }

    /// The current bindings as a map, for snapshotting into a cache.
    pub fn snapshot_map(&self) -> &HashMap<String, Cid> {
        &self.map
    }

    /// Append one record to the write log. O(1): a single small append + fsync, never a
    /// rewrite of the whole index.
    fn append(&mut self, record: &serde_json::Value) -> anyhow::Result<()> {
        append_line(&self.log_path, record, write_and_sync)?;
        self.log_len += 1;
        Ok(())
    }

    /// Fold the log into the snapshot once it is long enough. Upkeep only: the write
    /// that called this is already done, so a failure here changes no answer. The
    /// count stays where it is, so the next write tries again.
    fn fold_if_due(&mut self) {
        if self.log_len >= COMPACT_THRESHOLD {
            let _ = self.compact();
        }
    }

    /// Fold the log into the snapshot: write the full map to `names.json` atomically
    /// (temp + rename), then clear the log. If a crash lands between the snapshot write and
    /// the log clear, replay just re-applies the same records (idempotent), so the index is
    /// never corrupted — this is where the atomic-write safety lives now.
    pub fn compact(&mut self) -> anyhow::Result<()> {
        self.write_snapshot()?;
        let _ = std::fs::remove_file(&self.log_path); // best-effort; replay is idempotent
        self.log_len = 0;
        Ok(())
    }

    fn write_snapshot(&self) -> anyhow::Result<()> {
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        // BTreeMap → deterministic key order, so the file is stable across saves.
        let serializable: BTreeMap<&str, String> = self
            .map
            .iter()
            .map(|(k, v)| (k.as_str(), v.to_string()))
            .collect();
        let json = serde_json::to_string_pretty(&serializable)?;
        let mut f = AtomicWriteFile::open(&self.path)?;
        f.write_all(json.as_bytes())?;
        f.commit()?; // temp + atomic rename — a partial snapshot can never be observed
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn cid(b: &[u8]) -> Cid {
        crate::cid::compute(b)
    }

    fn fresh() -> (TempDir, NameIndex) {
        let dir = TempDir::new().unwrap();
        let idx = NameIndex::load(dir.path().join(".concierge/names.json")).unwrap();
        (dir, idx)
    }

    #[test]
    fn bind_then_resolve() {
        let (_d, mut idx) = fresh();
        let c = cid(b"root");
        idx.bind("current-project", c).unwrap();
        assert_eq!(idx.resolve("current-project").unwrap(), c);
    }

    #[test]
    fn resolve_unknown_name_errors() {
        let (_d, idx) = fresh();
        assert!(idx.resolve("nope").is_err());
    }

    #[test]
    fn survives_process_restart() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(".concierge/names.json");
        let c = cid(b"persisted root");
        {
            let mut idx = NameIndex::load(path.clone()).unwrap();
            idx.bind("user-profile", c).unwrap();
        } // index dropped — only the on-disk file remains
        let reloaded = NameIndex::load(path.clone()).unwrap();
        assert_eq!(reloaded.resolve("user-profile").unwrap(), c);
    }

    #[test]
    fn rebind_takes_latest_and_persists() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(".concierge/names.json");
        let (c1, c2) = (cid(b"v1"), cid(b"v2"));
        {
            let mut idx = NameIndex::load(path.clone()).unwrap();
            idx.bind("head", c1).unwrap();
            idx.bind("head", c2).unwrap();
            assert_eq!(idx.resolve("head").unwrap(), c2);
        }
        let reloaded = NameIndex::load(path.clone()).unwrap();
        assert_eq!(reloaded.resolve("head").unwrap(), c2);
    }

    #[test]
    fn load_missing_file_is_empty() {
        let (_d, idx) = fresh();
        assert_eq!(idx.iter().count(), 0);
        assert!(idx.resolve("x").is_err());
    }

    #[test]
    fn iter_lists_all_bindings() {
        let (_d, mut idx) = fresh();
        idx.bind("a", cid(b"a")).unwrap();
        idx.bind("b", cid(b"b")).unwrap();
        let names: std::collections::BTreeSet<&str> = idx.iter().map(|(n, _)| n).collect();
        assert_eq!(idx.iter().count(), 2);
        assert!(names.contains("a") && names.contains("b"));
    }

    #[test]
    fn bind_appends_to_log_without_rewriting_snapshot() {
        let dir = TempDir::new().unwrap();
        let json_path = dir.path().join(".concierge/names.json");
        let log_path = dir.path().join(".concierge/names.log");
        let c = cid(b"r");
        {
            let mut idx = NameIndex::load(json_path.clone()).unwrap();
            idx.bind("head", c).unwrap();
            // Under the threshold: the write goes to the log, not a snapshot rewrite.
            assert!(log_path.exists(), "bind should append to the log");
            assert!(
                !json_path.exists(),
                "snapshot must not be rewritten on every bind"
            );
        }
        // Reload reconstructs state purely from the log replay.
        let reloaded = NameIndex::load(json_path).unwrap();
        assert_eq!(reloaded.resolve("head").unwrap(), c);
    }

    #[test]
    fn a_record_cut_off_at_the_end_of_the_log_is_ignored() {
        let dir = TempDir::new().unwrap();
        let json_path = dir.path().join(".concierge/names.json");
        let log_path = dir.path().join(".concierge/names.log");
        std::fs::create_dir_all(json_path.parent().unwrap()).unwrap();
        let good = cid(b"ok");
        let line = serde_json::json!({ "b": "head", "c": good.to_string() }).to_string();
        // A whole record, a blank line, then a record cut off mid-write in several ways:
        // plain, inside a multi-byte character (CK326-R1), and as bytes that are no text.
        let tails: [&[u8]; 4] = [
            b"{\"b\":\"half\",\"c\":\"bafy",
            b"{\"b\":\"caf\xc3",
            b"\xff\xfe\x00",
            b"{",
        ];
        for tail in tails {
            let mut bytes = format!("{line}\n\n").into_bytes();
            bytes.extend_from_slice(tail);
            std::fs::write(&log_path, &bytes).unwrap();
            let idx = NameIndex::load(&json_path).unwrap();
            assert_eq!(
                idx.resolve("head").unwrap(),
                good,
                "{tail:?}: the records before it are kept"
            );
            assert_eq!(idx.iter().count(), 1, "{tail:?}");
        }
        // A log that is nothing but a cut-off record.
        std::fs::write(&log_path, b"{\"b\":\"caf\xc3").unwrap();
        assert_eq!(NameIndex::load(&json_path).unwrap().iter().count(), 0);
    }

    // CK326-R1: a damaged or unreadable log is an error, never an empty log.
    #[test]
    fn a_damaged_whole_line_or_an_unreadable_log_fails_the_load() {
        let dir = TempDir::new().unwrap();
        let json_path = dir.path().join("names.json");
        let log_path = dir.path().join("names.log");
        let good = serde_json::json!({ "b": "head", "c": cid(b"ok").to_string() }).to_string();
        let bad: [&[u8]; 6] = [
            b"not json",
            b"{\"b\":\"caf\xc3\",\"c\":\"x\"}", // not text
            b"{\"b\":\"head\",\"c\":\"not-a-cid\"}",
            b"{\"b\":\"head\"}", // a bind with no content id
            b"{\"x\":1}",
            b"[]",
        ];
        for line in bad {
            for after in [true, false] {
                let mut bytes = format!("{good}\n").into_bytes();
                bytes.extend_from_slice(line);
                bytes.push(b'\n');
                if after {
                    bytes.extend_from_slice(format!("{good}\n").as_bytes());
                }
                std::fs::write(&log_path, &bytes).unwrap();
                let said = NameIndex::load(&json_path)
                    .err()
                    .expect("refused")
                    .to_string();
                assert!(said.contains("is damaged at line 2"), "{line:?}: {said}");
            }
        }
        // There, and not readable (a folder in its place).
        std::fs::remove_file(&log_path).unwrap();
        std::fs::create_dir(&log_path).unwrap();
        let said = NameIndex::load(&json_path)
            .err()
            .expect("refused")
            .to_string();
        assert!(said.contains("cannot be read"), "{said}");
    }

    #[test]
    fn compaction_folds_log_into_snapshot_and_clears_it() {
        let dir = TempDir::new().unwrap();
        let json_path = dir.path().join(".concierge/names.json");
        let log_path = dir.path().join(".concierge/names.log");
        let c = cid(b"r");
        let mut idx = NameIndex::load(json_path.clone()).unwrap();
        idx.bind("a", c).unwrap();
        idx.bind("b", c).unwrap();
        idx.compact().unwrap();
        assert!(json_path.exists(), "compaction writes the snapshot");
        assert!(!log_path.exists(), "compaction clears the log");
        let reloaded = NameIndex::load(json_path).unwrap();
        assert_eq!(reloaded.iter().count(), 2);
        assert_eq!(reloaded.resolve("a").unwrap(), c);
    }

    #[test]
    fn from_map_serves_reads_and_still_appends_writes_to_the_log() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(".concierge/names.json");
        let mut seed = std::collections::HashMap::new();
        seed.insert("a".to_string(), cid(b"a"));
        let mut idx = NameIndex::from_map(&path, seed);
        // The warm map is served without touching disk.
        assert_eq!(idx.resolve("a").unwrap(), cid(b"a"));
        assert_eq!(idx.snapshot_map().len(), 1);
        // A subsequent bind still appends to the derived log and survives a real reload.
        idx.bind("b", cid(b"b")).unwrap();
        let reloaded = NameIndex::load(&path).unwrap();
        assert_eq!(reloaded.resolve("b").unwrap(), cid(b"b"));
    }

    #[test]
    fn unbind_persists_across_reload_via_log() {
        let dir = TempDir::new().unwrap();
        let json_path = dir.path().join(".concierge/names.json");
        let c = cid(b"r");
        {
            let mut idx = NameIndex::load(json_path.clone()).unwrap();
            idx.bind("temp", c).unwrap();
            assert!(idx.unbind("temp").unwrap());
        }
        let reloaded = NameIndex::load(json_path).unwrap();
        assert!(reloaded.resolve("temp").is_err());
    }

    #[test]
    fn load_malformed_json_errors() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(".concierge/names.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{").unwrap();

        let err = match NameIndex::load(path) {
            Ok(_) => panic!("malformed names.json must not load"),
            Err(err) => err.to_string(),
        };
        assert!(
            err.contains("names index parse"),
            "malformed names.json must fail explicitly: {err}"
        );
    }

    #[test]
    fn load_bad_cid_string_errors() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(".concierge/names.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"head":"not-a-cid"}"#).unwrap();

        let err = match NameIndex::load(path) {
            Ok(_) => panic!("bad CID strings must not load"),
            Err(err) => err.to_string(),
        };
        assert!(
            err.contains("bad CID"),
            "malformed CID strings must fail explicitly: {err}"
        );
    }

    #[test]
    fn interrupted_uncommitted_write_preserves_committed_index() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(".concierge/names.json");
        let c = cid(b"committed");

        let mut idx = NameIndex::load(path.clone()).unwrap();
        idx.bind("head", c).unwrap();
        {
            let mut f = AtomicWriteFile::open(&path).unwrap();
            std::io::Write::write_all(&mut f, b"{").unwrap();
        } // dropped before commit, simulating interruption before rename

        let reloaded = NameIndex::load(path).unwrap();
        assert_eq!(reloaded.resolve("head").unwrap(), c);
    }

    // CK294-R1: the appended line is the commit; the fold after it is upkeep.
    #[test]
    fn a_fold_that_fails_after_the_line_is_written_does_not_fail_the_bind_or_the_unbind() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("names.json");
        let mut idx = NameIndex::load(&path).unwrap();
        for n in 0..COMPACT_THRESHOLD - 1 {
            idx.bind(&format!("n{n}"), cid(b"old")).unwrap();
        }
        // The snapshot cannot be written: its place is taken by a folder.
        std::fs::create_dir(&path).unwrap();
        idx.bind("n0", cid(b"new")).unwrap(); // the 256th line: a fold is due, and fails
        assert_eq!(idx.resolve("n0").unwrap(), cid(b"new"));
        assert!(idx.unbind("n1").unwrap()); // due again, fails again
        assert!(idx.resolve("n1").is_err());
        // What was answered is what is on disk.
        std::fs::remove_dir(&path).unwrap();
        let mut reopened = NameIndex::load(&path).unwrap();
        assert_eq!(reopened.resolve("n0").unwrap(), cid(b"new"));
        assert!(reopened.resolve("n1").is_err());
        assert_eq!(reopened.resolve("n2").unwrap(), cid(b"old"));
        // With the snapshot writable again the next write folds the log.
        reopened.bind("n2", cid(b"newer")).unwrap();
        assert!(path.is_file() && !path.with_extension("log").exists());
        assert_eq!(
            NameIndex::load(&path).unwrap().resolve("n2").unwrap(),
            cid(b"newer")
        );
    }

    // CK294-R2: a write or a sync that fails after bytes reached the file.
    #[test]
    fn a_line_whose_write_or_sync_fails_is_cut_back_out_of_the_log() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("names.json");
        let log = path.with_extension("log");
        let mut idx = NameIndex::load(&path).unwrap();
        idx.bind("kept", cid(b"old")).unwrap();
        let before = std::fs::read(&log).unwrap();
        let record = serde_json::json!({ "b": "kept", "c": cid(b"new").to_string() });
        let failed = |_: &mut std::fs::File, _: &[u8]| -> std::io::Result<()> {
            Err(std::io::Error::other("no space"))
        };
        let half = |file: &mut std::fs::File, bytes: &[u8]| -> std::io::Result<()> {
            file.write_all(&bytes[..bytes.len() / 2])?;
            Err(std::io::Error::other("no space"))
        };
        // All of the line is in the file, and then the sync fails.
        let unsynced = |file: &mut std::fs::File, bytes: &[u8]| -> std::io::Result<()> {
            file.write_all(bytes)?;
            Err(std::io::Error::other("sync failed"))
        };
        for (what, result) in [
            ("nothing written", append_line(&log, &record, failed)),
            ("half written", append_line(&log, &record, half)),
            ("written, not synced", append_line(&log, &record, unsynced)),
        ] {
            let said = result.unwrap_err().to_string();
            assert!(
                said.ends_with("it is as it was") && !said.starts_with(UNCERTAIN),
                "{what}: {said}"
            );
            assert_eq!(std::fs::read(&log).unwrap(), before, "{what}");
            assert_eq!(
                NameIndex::load(&path).unwrap().resolve("kept").unwrap(),
                cid(b"old"),
                "{what}"
            );
        }
        // The journal-only append used by the SQLite backend goes through the same step.
        NameIndex::append_bind_to_log(&path, "kept", &cid(b"new")).unwrap();
        assert_eq!(
            NameIndex::load(&path).unwrap().resolve("kept").unwrap(),
            cid(b"new")
        );
    }

    #[test]
    fn a_record_cut_off_by_an_earlier_crash_is_removed_before_the_next_one_is_written() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("names.json");
        let log = path.with_extension("log");
        let mut idx = NameIndex::load(&path).unwrap();
        idx.bind("a", cid(b"a")).unwrap();
        let whole = std::fs::read(&log).unwrap();
        for torn in [&br#"{"b":"torn","c":"baf"#[..], &b"{\"b\":\"caf\xc3"[..]] {
            let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
            file.write_all(torn).unwrap();
            drop(file);
            let mut idx = NameIndex::load(&path).unwrap();
            idx.bind("b", cid(b"b")).unwrap();
            NameIndex::append_bind_to_log(&path, "c", &cid(b"c")).unwrap();
            let bytes = std::fs::read(&log).unwrap();
            assert!(bytes.starts_with(&whole) && bytes.ends_with(b"\n"));
            assert!(std::str::from_utf8(&bytes).is_ok(), "the fragment is gone");
            let reopened = NameIndex::load(&path).unwrap();
            for (name, bytes) in [("a", b"a"), ("b", b"b"), ("c", b"c")] {
                assert_eq!(reopened.resolve(name).unwrap(), cid(bytes), "{name}");
            }
            assert_eq!(reopened.iter().count(), 3);
        }
    }

    #[test]
    fn failed_bind_does_not_advance_in_memory_pointer() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(".concierge/names.json");
        let log_path = dir.path().join(".concierge/names.log");
        let (c1, c2) = (cid(b"committed"), cid(b"not committed"));

        let mut idx = NameIndex::load(path.clone()).unwrap();
        idx.bind("head", c1).unwrap();

        std::fs::remove_file(&log_path).unwrap();
        std::fs::create_dir(&log_path).unwrap();

        assert!(idx.bind("head", c2).is_err());
        assert_eq!(idx.resolve("head").unwrap(), c1);
    }
}
