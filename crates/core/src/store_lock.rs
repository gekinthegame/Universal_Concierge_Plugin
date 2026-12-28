//! Locks that keep the store's clean-up (GC) and name writes from overlapping.
//!
//! The clean-up reads every name, marks what the names reach, and deletes the rest.
//! Without a lock, a record written before the clean-up listed the blocks and named
//! after it read the names is deleted while a name points at it (CK264-R2).
//!
//! Two lock files in the store folder, both `flock`ed, held for one operation:
//!
//! * `.gc.lock` — the clean-up holds it EXCLUSIVELY from before it reads the names
//!   until its last delete. Every name write holds it SHARED.
//! * `.names.lock` — every name write holds it EXCLUSIVELY, so reading a name's
//!   current binding and replacing it is one step no other writer can enter.
//!
//! Order, always: `.gc.lock`, then `.names.lock`. The clean-up never takes
//! `.names.lock`, and nothing that holds either lock calls a function that takes
//! one (the `*_locked` helpers exist for that), so there is no cycle.
//!
//! Against the other locks in this crate, the order is: a room or state-file lock
//! (`state.rs`, the room book, coordination cursors) if the operation has one, then
//! `.gc.lock`, then `.names.lock`, then the per-handle index mutex inside
//! `MemCli::with_index`. So: never take a store lock from inside a `with_index`
//! closure (the one-time name import runs there and takes none), and never take a
//! room or state-file lock while holding a store lock (`delete_thread` drops its
//! name-write locks before it updates the room book).
//!
//! Loading the name index only reads (`mem::names::NameIndex::load` no longer folds
//! the log), so readers need no lock. Folding the log is done only by name writes.
//!
//! A program built before these locks does not take them. On a platform without
//! `flock` they do nothing, as in `state.rs`.

use std::fs::{File, OpenOptions};
use std::path::Path;

use crate::error::{Error, Result};

const GC_LOCK: &str = ".gc.lock";
const NAMES_LOCK: &str = ".names.lock";

/// One held lock file. Released when dropped.
pub(crate) struct StoreLock {
    file: File,
}

impl StoreLock {
    fn acquire(dir: &Path, name: &str, exclusive: bool) -> Result<Self> {
        std::fs::create_dir_all(dir)
            .map_err(|e| Error::Io(format!("create store folder for {name}: {e}")))?;
        let path = dir.join(name);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| Error::Io(format!("open store lock {}: {e}", path.display())))?;
        flock(&file, exclusive)
            .map_err(|e| Error::Io(format!("take store lock {}: {e}", path.display())))?;
        Ok(Self { file })
    }
}

impl Drop for StoreLock {
    fn drop(&mut self) {
        let _ = unlock(&self.file);
    }
}

/// Held by the clean-up for its whole pass.
pub(crate) fn cleanup(dir: &Path) -> Result<StoreLock> {
    StoreLock::acquire(dir, GC_LOCK, true)
}

/// Held by one name write. The fields drop in order: `.names.lock` first.
pub(crate) struct NameWrite {
    _names: StoreLock,
    _gc: StoreLock,
}

/// Take both locks for one name write, in the fixed order.
pub(crate) fn name_write(dir: &Path) -> Result<NameWrite> {
    let gc = StoreLock::acquire(dir, GC_LOCK, false)?;
    let names = StoreLock::acquire(dir, NAMES_LOCK, true)?;
    Ok(NameWrite {
        _names: names,
        _gc: gc,
    })
}

/// Which name backend keeps a store's names, as the store's marker file says.
///
/// One store, one authority. The JSON backend's names are `names.json` + `names.log`;
/// the SQLite backend's are `name_index` in `index.db`, which a JSON handle never
/// reads. Two handles of different kinds on one store would each miss the other's
/// names, and a clean-up by one would sweep what only the other had named. A lock
/// cannot mend that, so a handle of the wrong kind is refused instead.
///
/// The marker is read (and, on first use, written) only by a caller that holds a
/// store lock, on EVERY guarded operation, so a handle opened long ago sees a change
/// made since. Authority is never guessed from which files exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Authority {
    Json,
    Sqlite,
}

const AUTHORITY: &str = ".name-authority";

impl Authority {
    fn word(self) -> &'static str {
        match self {
            Authority::Json => "json",
            Authority::Sqlite => "sqlite",
        }
    }
}

/// The store's marker: `Ok(None)` when there is none yet. A marker that cannot be
/// read, or says anything but one of the two words, is an error, never a guess.
pub(crate) fn authority(dir: &Path) -> Result<Option<Authority>> {
    let path = dir.join(AUTHORITY);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(Error::NameAuthority(format!(
                "the store's marker {} cannot be read ({error})",
                path.display()
            )))
        }
    };
    match text.trim_end_matches('\n') {
        "json" => Ok(Some(Authority::Json)),
        "sqlite" => Ok(Some(Authority::Sqlite)),
        _ => Err(Error::NameAuthority(format!(
            "the store's marker {} does not say json or sqlite",
            path.display()
        ))),
    }
}

/// Write the marker: a synced temporary file renamed into place, so a reader sees the
/// earlier marker or this one, never a part of one. The caller holds a store lock.
pub(crate) fn set_authority(dir: &Path, authority: Authority) -> Result<()> {
    use std::io::Write;
    let failed = |what: &str, error: std::io::Error| {
        Error::NameAuthority(format!("the store's marker could not be {what} ({error})"))
    };
    let part = dir.join(format!("{AUTHORITY}.{}.part", std::process::id()));
    let mut file = File::create(&part).map_err(|e| failed("created", e))?;
    file.write_all(format!("{}\n", authority.word()).as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|e| failed("written", e))?;
    std::fs::rename(&part, dir.join(AUTHORITY)).map_err(|e| {
        let _ = std::fs::remove_file(&part);
        failed("put in place", e)
    })?;
    if let Ok(folder) = File::open(dir) {
        let _ = folder.sync_all();
    }
    Ok(())
}

#[cfg(unix)]
fn flock(file: &File, exclusive: bool) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let how = if exclusive {
        libc::LOCK_EX
    } else {
        libc::LOCK_SH
    };
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), how) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(not(unix))]
fn flock(_file: &File, _exclusive: bool) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn unlock(file: &File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
fn unlock(_file: &File) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    //! CK264-R2. Each test runs on both name backends (JSON and SQLite).
    use super::*;
    use crate::binding::{BindExpect, Cid, CidOrName, CoreBinding, GcPolicy, MemCli, Record};
    use crate::index::IndexBackend;
    use std::sync::mpsc;
    use std::time::Duration;

    const BACKENDS: [IndexBackend; 2] = [IndexBackend::Json, IndexBackend::Sqlite];
    const SHORT: Duration = Duration::from_millis(400);
    const LONG: Duration = Duration::from_secs(20);

    fn sweep(mem: &MemCli) {
        mem.gc(&GcPolicy {
            keep_checkpoints: Some(0),
            sweep_fresh: true,
        })
        .expect("clean-up");
    }

    fn put(mem: &MemCli, text: &str) -> Cid {
        mem.put_blob(text.as_bytes(), "text/plain").expect("put")
    }

    fn live(mem: &MemCli, cid: &Cid) -> bool {
        matches!(
            mem.get(&CidOrName::Cid(cid.clone())),
            Ok(Record::Live { .. })
        )
    }

    fn store_dir(mem: &MemCli) -> std::path::PathBuf {
        mem.store_dir().expect("store folder")
    }

    #[test]
    fn a_record_swept_between_its_write_and_its_bind_is_refused_then_restored_and_kept() {
        for backend in BACKENDS {
            let dir = tempfile::tempdir().unwrap();
            let mem = MemCli::new_with_backend(dir.path(), backend);
            let first = put(&mem, "TEST first");
            mem.bind_checked("TEST/name", &first, &BindExpect::Absent)
                .expect("first bind");
            // Written, not yet bound, and the clean-up runs in between.
            let second = put(&mem, "TEST second");
            sweep(&mem);
            assert!(
                !live(&mem, &second),
                "{backend:?}: the unnamed record was swept"
            );
            let refused =
                mem.bind_checked("TEST/name", &second, &BindExpect::Current(first.clone()));
            assert!(
                matches!(refused, Err(Error::RecordMissing(_))),
                "{backend:?}: {refused:?}"
            );
            assert!(refused
                .unwrap_err()
                .to_string()
                .starts_with("record-missing: "));
            assert_eq!(
                mem.resolve("TEST/name").unwrap(),
                first,
                "{backend:?}: unchanged"
            );
            assert!(live(&mem, &first));
            // The same content again is the same id, live in spite of its tombstone.
            assert_eq!(put(&mem, "TEST second"), second);
            assert!(
                live(&mem, &second),
                "{backend:?}: restored over its tombstone"
            );
            mem.bind_checked("TEST/name", &second, &BindExpect::Current(first.clone()))
                .expect("bind after restoring");
            // Named now: later passes keep it, also for a handle opened afresh.
            sweep(&mem);
            sweep(&mem);
            let reopened = MemCli::new_with_backend(dir.path(), backend);
            assert_eq!(reopened.resolve("TEST/name").unwrap(), second);
            assert!(
                live(&reopened, &second),
                "{backend:?}: the name points at a live record"
            );
            assert!(
                !live(&reopened, &first),
                "{backend:?}: the replaced record is swept"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_bind_whose_journal_cannot_be_written_leaves_the_name_as_it_was() {
        for backend in BACKENDS {
            let dir = tempfile::tempdir().unwrap();
            let mem = MemCli::new_with_backend(dir.path(), backend);
            let (first, second) = (put(&mem, "TEST first"), put(&mem, "TEST second"));
            mem.bind_checked("TEST/j", &first, &BindExpect::Absent)
                .unwrap();
            // names.log can be read but not appended to.
            use std::os::unix::fs::PermissionsExt;
            let log = store_dir(&mem).join("names.log");
            if !log.exists() {
                std::fs::write(&log, "").unwrap();
            }
            let allow = |mode: u32| {
                std::fs::set_permissions(&log, std::fs::Permissions::from_mode(mode)).unwrap()
            };
            allow(0o444);
            let strict = mem.bind_checked("TEST/j", &second, &BindExpect::Current(first.clone()));
            let plain = mem.bind("TEST/j", &second);
            let fresh = mem.bind_checked("TEST/new", &second, &BindExpect::Absent);
            allow(0o644);
            for refused in [strict, plain, fresh] {
                assert!(
                    matches!(refused, Err(Error::Io(_))),
                    "{backend:?}: {refused:?}"
                );
            }
            // As it was, for this handle and for one opened afresh.
            for handle in [&mem, &MemCli::new_with_backend(dir.path(), backend)] {
                assert_eq!(handle.resolve("TEST/j").unwrap(), first, "{backend:?}");
                assert!(handle.resolve("TEST/new").is_err(), "{backend:?}");
            }
            // And the name can still be bound once the journal can be written.
            mem.bind_checked("TEST/j", &second, &BindExpect::Current(first.clone()))
                .unwrap();
            assert_eq!(mem.resolve("TEST/j").unwrap(), second);
        }
    }

    #[test]
    fn loading_the_names_only_reads_however_long_the_log_is() {
        let dir = tempfile::tempdir().unwrap();
        let mem = MemCli::new_with_backend(dir.path(), IndexBackend::Json);
        let record = put(&mem, "TEST record");
        // A long log, as other programs' appends would leave it (past the fold threshold).
        let log = store_dir(&mem).join("names.log");
        let mut lines = String::new();
        for n in 0..600 {
            lines.push_str(&format!("{{\"b\":\"TEST/n{n}\",\"c\":\"{}\"}}\n", record.0));
        }
        std::fs::write(&log, &lines).unwrap();
        let snapshot = store_dir(&mem).join("names.json");
        let before = (std::fs::read(&log).unwrap(), std::fs::read(&snapshot).ok());
        for _ in 0..3 {
            let reader = MemCli::new_with_backend(dir.path(), IndexBackend::Json);
            assert_eq!(reader.resolve("TEST/n599").unwrap(), record);
            assert!(live(&reader, &record));
        }
        let after = (std::fs::read(&log).unwrap(), std::fs::read(&snapshot).ok());
        assert_eq!(before, after, "a reader rewrote the names");
    }

    fn marker(mem: &MemCli) -> Option<String> {
        std::fs::read_to_string(store_dir(mem).join(AUTHORITY)).ok()
    }

    #[test]
    fn the_first_name_write_or_clean_up_marks_the_store_with_its_backend() {
        for backend in BACKENDS {
            let word = if backend == IndexBackend::Json {
                "json\n"
            } else {
                "sqlite\n"
            };
            // Reading and writing records marks nothing.
            let dir = tempfile::tempdir().unwrap();
            let mem = MemCli::new_with_backend(dir.path(), backend);
            let record = put(&mem, "TEST record");
            assert!(live(&mem, &record) && mem.resolve("TEST/none").is_err());
            assert_eq!(marker(&mem), None, "{backend:?}");
            mem.bind("TEST/a", &record).unwrap();
            assert_eq!(marker(&mem).as_deref(), Some(word), "{backend:?}: a bind");
            // A clean-up marks it too.
            let dir = tempfile::tempdir().unwrap();
            let mem = MemCli::new_with_backend(dir.path(), backend);
            sweep(&mem);
            assert_eq!(
                marker(&mem).as_deref(),
                Some(word),
                "{backend:?}: a clean-up"
            );
            // And a strict bind, seen by a handle opened afresh.
            let dir = tempfile::tempdir().unwrap();
            let mem = MemCli::new_with_backend(dir.path(), backend);
            let record = put(&mem, "TEST record");
            mem.bind_checked("TEST/a", &record, &BindExpect::Absent)
                .unwrap();
            assert_eq!(
                marker(&MemCli::new_with_backend(dir.path(), backend)).as_deref(),
                Some(word)
            );
        }
    }

    #[test]
    fn a_json_handle_changes_nothing_in_a_store_whose_names_sqlite_keeps() {
        let dir = tempfile::tempdir().unwrap();
        // Opened BEFORE the store passes to SQLite: a long-lived handle.
        let stale = MemCli::new_with_backend(dir.path(), IndexBackend::Json);
        let old = put(&stale, "TEST old");
        stale.bind("TEST/kept", &old).unwrap();
        stale.bind("TEST/dropped", &old).unwrap();
        let sqlite = MemCli::new_with_backend(dir.path(), IndexBackend::Sqlite);
        assert_eq!(
            sqlite.resolve("TEST/kept").unwrap(),
            old,
            "the first import"
        );
        // The JSON side goes on after that first import: one name moved, one added, one removed.
        let newer = put(&stale, "TEST newer");
        stale.bind("TEST/kept", &newer).unwrap();
        stale.bind("TEST/late", &newer).unwrap();
        {
            let mut names =
                mem::names::NameIndex::load(store_dir(&stale).join("names.json")).unwrap();
            assert!(names.unbind("TEST/dropped").unwrap());
        }
        assert_eq!(marker(&stale).as_deref(), Some("json\n"));
        // The first guarded SQLite operation takes the store over, with the names as they are NOW.
        let own = put(&sqlite, "TEST sqlite's own");
        sqlite
            .bind_checked("TEST/own", &own, &BindExpect::Absent)
            .unwrap();
        assert_eq!(marker(&sqlite).as_deref(), Some("sqlite\n"));
        for handle in [
            &sqlite,
            &MemCli::new_with_backend(dir.path(), IndexBackend::Sqlite),
        ] {
            assert_eq!(
                handle.resolve("TEST/kept").unwrap(),
                newer,
                "moved after the first import"
            );
            assert_eq!(
                handle.resolve("TEST/late").unwrap(),
                newer,
                "added after the first import"
            );
            assert!(
                handle.resolve("TEST/dropped").is_err(),
                "removed after the first import"
            );
            assert_eq!(handle.resolve("TEST/own").unwrap(), own);
        }
        // Its clean-up keeps what the JSON side had named, and sweeps what nothing names.
        sweep(&sqlite);
        assert!(live(&sqlite, &newer) && live(&sqlite, &own) && !live(&sqlite, &old));
        // The old JSON handle, and a new one, are refused every guarded operation, changing nothing.
        for json in [
            &stale,
            &MemCli::new_with_backend(dir.path(), IndexBackend::Json),
        ] {
            let another = put(json, "TEST from the json side");
            let refusals = [
                json.bind("TEST/kept", &another),
                json.bind_checked("TEST/kept", &another, &BindExpect::Any),
                json.bind_checked("TEST/more", &another, &BindExpect::Absent),
                json.gc(&GcPolicy {
                    keep_checkpoints: Some(0),
                    sweep_fresh: true,
                })
                .map(|_| ()),
                json.delete_thread("TEST-room").map(|_| ()),
            ];
            for refused in refusals {
                let error = refused.expect_err("refused");
                assert!(matches!(error, Error::NameAuthority(_)), "{error:?}");
                assert!(error.to_string().starts_with("name-authority: "));
            }
            assert!(
                live(&sqlite, &another),
                "its clean-up was refused before it swept anything"
            );
        }
        assert_eq!(sqlite.resolve("TEST/kept").unwrap(), newer);
        assert!(sqlite.resolve("TEST/more").is_err());
        assert_eq!(marker(&sqlite).as_deref(), Some("sqlite\n"));
    }

    // CK326-R2: an index.db filled by an earlier import is a copy, not the names.
    #[test]
    fn an_unmarked_store_is_adopted_from_its_names_files_not_from_an_older_copy_in_the_index() {
        for by_clean_up in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let json = MemCli::new_with_backend(dir.path(), IndexBackend::Json);
            let a = put(&json, "TEST root A");
            mem::names::NameIndex::append_bind_to_log(&names_json(&json), "TEST/root", &native(&a))
                .unwrap();
            mem::names::NameIndex::append_bind_to_log(&names_json(&json), "TEST/gone", &native(&a))
                .unwrap();
            // A SQLite handle only READS: that imports the names into index.db. No marker.
            let sqlite = MemCli::new_with_backend(dir.path(), IndexBackend::Sqlite);
            assert_eq!(sqlite.resolve("TEST/root").unwrap(), a);
            // The JSON side goes on, as a program from before markers would: root moves
            // to B, one name is removed, one is added.
            let b = put(&json, "TEST root B");
            let c = put(&json, "TEST added later");
            mem::names::NameIndex::append_bind_to_log(&names_json(&json), "TEST/root", &native(&b))
                .unwrap();
            mem::names::NameIndex::append_unbind_to_log(&names_json(&json), "TEST/gone").unwrap();
            mem::names::NameIndex::append_bind_to_log(&names_json(&json), "TEST/late", &native(&c))
                .unwrap();
            assert_eq!(marker(&json), None);
            assert_eq!(
                sqlite.resolve("TEST/root").unwrap(),
                a,
                "the index still holds its old copy"
            );
            // SQLite's first guarded operation adopts the store.
            if by_clean_up {
                sweep(&sqlite);
            } else {
                let own = put(&sqlite, "TEST own");
                sqlite
                    .bind_checked("TEST/own", &own, &BindExpect::Absent)
                    .unwrap();
                sweep(&sqlite);
            }
            assert_eq!(marker(&sqlite).as_deref(), Some("sqlite\n"));
            for handle in [
                &sqlite,
                &MemCli::new_with_backend(dir.path(), IndexBackend::Sqlite),
            ] {
                assert_eq!(
                    handle.resolve("TEST/root").unwrap(),
                    b,
                    "{by_clean_up}: the later root"
                );
                assert_eq!(handle.resolve("TEST/late").unwrap(), c, "{by_clean_up}");
                assert!(handle.resolve("TEST/gone").is_err(), "{by_clean_up}");
            }
            assert!(
                live(&sqlite, &b) && live(&sqlite, &c),
                "{by_clean_up}: the later records are kept"
            );
            assert!(
                !live(&sqlite, &a),
                "{by_clean_up}: only the old root is swept"
            );
            sqlite.rebuild_index().unwrap();
            assert_eq!(
                sqlite.resolve("TEST/root").unwrap(),
                b,
                "{by_clean_up}: and after a rebuild"
            );
        }
    }

    #[test]
    fn adopting_an_unmarked_store_keeps_the_index_where_the_files_name_a_record_that_is_gone() {
        // A SQLite bind from before this change died between its journal line and its
        // commit, and an older clean-up then removed its record.
        let dir = tempfile::tempdir().unwrap();
        let json = MemCli::new_with_backend(dir.path(), IndexBackend::Json);
        let kept = put(&json, "TEST kept");
        mem::names::NameIndex::append_bind_to_log(&names_json(&json), "TEST/name", &native(&kept))
            .unwrap();
        let sqlite = MemCli::new_with_backend(dir.path(), IndexBackend::Sqlite);
        assert_eq!(sqlite.resolve("TEST/name").unwrap(), kept); // imported
        let gone = mem::cid::compute(b"TEST a record that is not in the store");
        mem::names::NameIndex::append_bind_to_log(&names_json(&sqlite), "TEST/name", &gone)
            .unwrap();
        assert_eq!(marker(&sqlite), None);
        sweep(&sqlite);
        assert_eq!(sqlite.resolve("TEST/name").unwrap(), kept);
        assert!(live(&sqlite, &kept));
        sqlite.rebuild_index().unwrap();
        assert_eq!(
            sqlite.resolve("TEST/name").unwrap(),
            kept,
            "the journal was corrected before the sweep"
        );
    }

    #[test]
    fn a_marker_that_cannot_be_trusted_stops_every_guarded_operation() {
        for backend in BACKENDS {
            for bad in [
                "",
                "JSON\n",
                "json sqlite\n",
                "sqlite3\n",
                "\n",
                "json\n\nsqlite\n",
                "\u{0}",
            ] {
                let dir = tempfile::tempdir().unwrap();
                let mem = MemCli::new_with_backend(dir.path(), backend);
                let record = put(&mem, "TEST record");
                mem.bind("TEST/a", &record).unwrap();
                let other = put(&mem, "TEST other");
                std::fs::write(store_dir(&mem).join(AUTHORITY), bad).unwrap();
                let refusals = [
                    mem.bind("TEST/a", &other),
                    mem.bind_checked("TEST/a", &other, &BindExpect::Any),
                    mem.gc(&GcPolicy {
                        keep_checkpoints: Some(0),
                        sweep_fresh: true,
                    })
                    .map(|_| ()),
                ];
                for refused in refusals {
                    assert!(
                        matches!(refused, Err(Error::NameAuthority(_))),
                        "{backend:?} {bad:?}: {refused:?}"
                    );
                }
                assert_eq!(
                    mem.resolve("TEST/a").unwrap(),
                    record,
                    "{backend:?} {bad:?}"
                );
                assert!(live(&mem, &other), "{backend:?} {bad:?}: nothing was swept");
                assert_eq!(
                    marker(&mem).as_deref(),
                    Some(bad),
                    "the marker is not rewritten"
                );
            }
        }
    }

    #[test]
    fn handles_of_both_kinds_racing_for_first_use_leave_one_authority_and_no_lost_name() {
        for round in 0..6 {
            let dir = tempfile::tempdir().unwrap();
            let workers: Vec<_> = (0..6)
                .map(|n| {
                    let path = dir.path().to_path_buf();
                    std::thread::spawn(move || {
                        let backend = BACKENDS[n % 2];
                        let mem = MemCli::new_with_backend(&path, backend);
                        let record = put(&mem, &format!("TEST {round} writer {n}"));
                        let name = format!("TEST/w{n}");
                        match mem.bind_checked(&name, &record, &BindExpect::Absent) {
                            Ok(()) => Some((name, record)),
                            Err(Error::NameAuthority(_)) if backend == IndexBackend::Json => None,
                            Err(other) => panic!("{backend:?}: {other:?}"),
                        }
                    })
                })
                .collect();
            let bound: Vec<(String, Cid)> = workers
                .into_iter()
                .filter_map(|w| w.join().unwrap())
                .collect();
            // A SQLite handle is never refused, so the store ends as SQLite's.
            let word =
                std::fs::read_to_string(dir.path().join(".concierge").join(AUTHORITY)).unwrap();
            assert_eq!(word, "sqlite\n", "round {round}");
            assert!(
                bound.len() >= 3,
                "round {round}: every SQLite writer succeeded"
            );
            // Every bind that was reported done is there for the authority, JSON-made ones too.
            let reader = MemCli::new_with_backend(dir.path(), IndexBackend::Sqlite);
            sweep(&reader);
            for (name, record) in &bound {
                assert_eq!(
                    &reader.resolve(name).unwrap(),
                    record,
                    "round {round}: {name}"
                );
                assert!(
                    live(&reader, record),
                    "round {round}: {name} points at a swept record"
                );
            }
        }
    }

    // ── CK294-R2: a write that stopped between its journal line and its commit ──

    fn names_json(mem: &MemCli) -> std::path::PathBuf {
        store_dir(mem).join("names.json")
    }

    fn native(cid: &Cid) -> mem::cid::Cid {
        cid.0.parse().unwrap()
    }

    /// A SQLite store with `TEST/name` bound to `old`, and the state a bind to `new`
    /// leaves when the program dies after its journal line and before its commit.
    fn stopped_before_the_commit(dir: &std::path::Path) -> (MemCli, Cid, Cid) {
        let mem = MemCli::new_with_backend(dir, IndexBackend::Sqlite);
        let old = put(&mem, "TEST old");
        mem.bind("TEST/name", &old).unwrap();
        let new = put(&mem, "TEST new");
        mem::names::NameIndex::append_bind_to_log(&names_json(&mem), "TEST/name", &native(&new))
            .unwrap();
        assert_eq!(
            mem.resolve("TEST/name").unwrap(),
            old,
            "the index never committed it"
        );
        (mem, old, new)
    }

    #[test]
    fn a_bind_that_died_before_its_commit_is_not_brought_back_onto_a_swept_record() {
        // Clean-up first, then the index is rebuilt from the journal.
        let dir = tempfile::tempdir().unwrap();
        let (mem, old, new) = stopped_before_the_commit(dir.path());
        sweep(&mem);
        assert!(
            live(&mem, &old) && !live(&mem, &new),
            "the index named only the old record"
        );
        mem.rebuild_index().unwrap();
        for handle in [
            &mem,
            &MemCli::new_with_backend(dir.path(), IndexBackend::Sqlite),
        ] {
            assert_eq!(
                handle.resolve("TEST/name").unwrap(),
                old,
                "the journal was corrected before the sweep"
            );
        }
        sweep(&mem);
        assert!(live(&mem, &old));

        // The index is rebuilt first: the journal completes that bind, and its record is kept.
        let dir = tempfile::tempdir().unwrap();
        let (mem, old, new) = stopped_before_the_commit(dir.path());
        mem.rebuild_index().unwrap();
        assert_eq!(mem.resolve("TEST/name").unwrap(), new);
        sweep(&mem);
        assert!(live(&mem, &new) && !live(&mem, &old));
        mem.rebuild_index().unwrap();
        assert_eq!(mem.resolve("TEST/name").unwrap(), new);
        assert!(live(&mem, &new));
    }

    #[test]
    fn an_unbind_or_a_first_bind_that_died_before_its_commit_is_settled_the_same_way() {
        // An unbind whose journal line was written and whose removal never committed.
        let dir = tempfile::tempdir().unwrap();
        let mem = MemCli::new_with_backend(dir.path(), IndexBackend::Sqlite);
        let kept = put(&mem, "TEST kept");
        mem.bind("TEST/name", &kept).unwrap();
        mem::names::NameIndex::append_unbind_to_log(&names_json(&mem), "TEST/name").unwrap();
        // A first bind of another name, stopped the same way.
        let never = put(&mem, "TEST never bound");
        mem::names::NameIndex::append_bind_to_log(&names_json(&mem), "TEST/never", &native(&never))
            .unwrap();
        sweep(&mem);
        assert!(live(&mem, &kept) && !live(&mem, &never));
        mem.rebuild_index().unwrap();
        assert_eq!(
            mem.resolve("TEST/name").unwrap(),
            kept,
            "still bound after the rebuild"
        );
        assert!(
            mem.resolve("TEST/never").is_err(),
            "not brought back onto a swept record"
        );
        // Settled: a second pass has nothing to correct.
        let _pass = cleanup(&store_dir(&mem)).unwrap();
        assert_eq!(mem.settle_journal().unwrap(), 0);
    }

    /// Unix-permission-driven: simulates failure with mode bits Windows has no
    /// equivalent for.
    #[cfg(unix)]
    #[test]
    fn a_clean_up_that_cannot_correct_the_journal_sweeps_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (mem, old, new) = stopped_before_the_commit(dir.path());
        let log = names_json(&mem).with_extension("log");
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o444)).unwrap();
        let refused = mem.gc(&GcPolicy {
            keep_checkpoints: Some(0),
            sweep_fresh: true,
        });
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(refused.is_err(), "{refused:?}");
        assert!(live(&mem, &old) && live(&mem, &new), "nothing was swept");
        sweep(&mem);
        assert!(live(&mem, &old) && !live(&mem, &new));
    }

    /// Unix-permission-driven: simulates failure with mode bits Windows has no
    /// equivalent for.
    #[cfg(unix)]
    #[test]
    fn deleting_a_thread_removes_its_name_from_the_index_and_the_journal_together() {
        for backend in BACKENDS {
            let dir = tempfile::tempdir().unwrap();
            let mem = MemCli::new_with_backend(dir.path(), backend);
            let head = put(&mem, "TEST head");
            let name = crate::binding::room_latest_name("TEST-room");
            mem.bind(&name, &head).unwrap();
            // The journal cannot be written: the unbind is refused and the name stays.
            use std::os::unix::fs::PermissionsExt;
            let log = names_json(&mem).with_extension("log");
            std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o444)).unwrap();
            let refused = mem.delete_thread("TEST-room");
            std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(refused.is_err(), "{backend:?}: {refused:?}");
            for handle in [&mem, &MemCli::new_with_backend(dir.path(), backend)] {
                assert_eq!(handle.resolve(&name).unwrap(), head, "{backend:?}");
            }
            // Writable again: removed, and it stays removed through a rebuild of the index.
            assert!(mem.delete_thread("TEST-room").unwrap(), "{backend:?}");
            assert!(
                !mem.delete_thread("TEST-room").unwrap(),
                "{backend:?}: already gone"
            );
            if backend == IndexBackend::Sqlite {
                mem.rebuild_index().unwrap();
            }
            assert!(
                MemCli::new_with_backend(dir.path(), backend)
                    .resolve(&name)
                    .is_err(),
                "{backend:?}"
            );
        }
    }

    /// Unix-permission-driven: simulates failure with mode bits Windows has no
    /// equivalent for.
    #[cfg(unix)]
    #[test]
    fn a_fold_that_fails_after_the_bind_is_written_does_not_fail_the_bind() {
        // CK294-R1, through the core's own bind on the JSON backend.
        let dir = tempfile::tempdir().unwrap();
        let mem = MemCli::new_with_backend(dir.path(), IndexBackend::Json);
        let old = put(&mem, "TEST old");
        for n in 0..255 {
            mem.bind(&format!("TEST/n{n}"), &old).unwrap();
        }
        // The store folder takes no new file: the line can still be appended to the
        // log that is there, and the fold (a new snapshot file) cannot be written.
        use std::os::unix::fs::PermissionsExt;
        let folder = store_dir(&mem);
        let new = put(&mem, "TEST new");
        let log_before = std::fs::metadata(names_json(&mem).with_extension("log"))
            .unwrap()
            .len();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555)).unwrap();
        let answered = mem.bind_checked("TEST/n0", &new, &BindExpect::Current(old.clone()));
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
        answered.expect("the line was written, so the bind is done");
        let log = names_json(&mem).with_extension("log");
        assert!(
            std::fs::metadata(&log).unwrap().len() > log_before,
            "the fold did not happen"
        );
        assert!(!names_json(&mem).exists(), "no snapshot could be written");
        let reopened = MemCli::new_with_backend(dir.path(), IndexBackend::Json);
        assert_eq!(reopened.resolve("TEST/n0").unwrap(), new);
        assert_eq!(reopened.resolve("TEST/n1").unwrap(), old);
    }

    // ── Separate processes ───────────────────────────────────────────────────
    // The tests below start this same test program again as child processes. A child
    // runs `in_a_child_process`, which does one job named by the environment and is a
    // test that does nothing when run in the ordinary way.

    const ROLE: &str = "CONCIERGE_STORE_LOCK_TEST_ROLE";
    const WHERE: &str = "CONCIERGE_STORE_LOCK_TEST_DIR";
    const KIND: &str = "CONCIERGE_STORE_LOCK_TEST_BACKEND";
    const WHO: &str = "CONCIERGE_STORE_LOCK_TEST_N";
    const GENERATIONS: usize = 10;

    fn backend_word(backend: IndexBackend) -> &'static str {
        if backend == IndexBackend::Json {
            "json"
        } else {
            "sqlite"
        }
    }

    fn child(
        role: &str,
        dir: &std::path::Path,
        backend: IndexBackend,
        n: usize,
    ) -> std::process::Child {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "store_lock::tests::in_a_child_process",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(ROLE, role)
            .env(WHERE, dir)
            .env(KIND, backend_word(backend))
            .env(WHO, n.to_string())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn finished(child: std::process::Child) -> (i32, String) {
        let done = child.wait_with_output().unwrap();
        (
            done.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&done.stderr).into_owned(),
        )
    }

    #[test]
    fn in_a_child_process() {
        let Ok(role) = std::env::var(ROLE) else {
            return;
        };
        let dir = std::path::PathBuf::from(std::env::var(WHERE).unwrap());
        let backend = if std::env::var(KIND).unwrap() == "json" {
            IndexBackend::Json
        } else {
            IndexBackend::Sqlite
        };
        let n: usize = std::env::var(WHO).unwrap().parse().unwrap();
        let mem = MemCli::new_with_backend(&dir, backend);
        let name = format!("TEST/p{n}");
        match role.as_str() {
            "collect" => {
                for _ in 0..GENERATIONS {
                    sweep(&mem);
                }
            }
            "write" => {
                for generation in 1..=GENERATIONS {
                    let text = format!("TEST process {n} generation {generation}");
                    let expect = match mem.resolve(&name) {
                        Ok(held) => BindExpect::Current(held),
                        Err(_) => BindExpect::Absent,
                    };
                    let mut tries = 0;
                    loop {
                        let next = put(&mem, &text);
                        match mem.bind_checked(&name, &next, &expect) {
                            Ok(()) => break,
                            Err(Error::RecordMissing(_)) if tries < 100 => tries += 1,
                            Err(other) => panic!("{other:?}"),
                        }
                    }
                }
            }
            // One strict bind; exit code 3 when it is refused for the store's authority.
            "bind-once" => {
                let record = put(&mem, &format!("TEST process {n} once"));
                match mem.bind_checked(&name, &record, &BindExpect::Absent) {
                    Ok(()) => {}
                    Err(Error::NameAuthority(_)) => std::process::exit(3),
                    Err(other) => panic!("{other:?}"),
                }
            }
            // Take the clean-up lock, say so by a file, hold it until told to let go.
            "hold-clean-up-lock" => {
                let store = mem.store_dir().unwrap();
                let _pass = cleanup(&store).unwrap();
                std::fs::write(dir.join("holding"), "").unwrap();
                while !dir.join("let-go").exists() {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            other => panic!("unknown role {other}"),
        }
    }

    #[test]
    fn separate_processes_writing_and_cleaning_up_never_leave_a_name_on_a_swept_record() {
        for backend in BACKENDS {
            let dir = tempfile::tempdir().unwrap();
            // The store exists and is marked before the processes start.
            sweep(&MemCli::new_with_backend(dir.path(), backend));
            let mut children: Vec<_> = (0..2)
                .map(|n| child("collect", dir.path(), backend, n))
                .collect();
            children.extend((0..3).map(|n| child("write", dir.path(), backend, n)));
            for one in children {
                let (code, said) = finished(one);
                assert_eq!(code, 0, "{backend:?}: {said}");
            }
            // Opened afresh, after one more pass.
            let reopened = MemCli::new_with_backend(dir.path(), backend);
            sweep(&reopened);
            for n in 0..3 {
                let bound = reopened.resolve(&format!("TEST/p{n}")).unwrap();
                assert!(
                    live(&reopened, &bound),
                    "{backend:?}: TEST/p{n} points at a swept record"
                );
                assert_eq!(
                    bound,
                    put(
                        &reopened,
                        &format!("TEST process {n} generation {GENERATIONS}")
                    )
                );
            }
        }
    }

    #[test]
    fn a_bind_in_one_process_waits_for_a_clean_up_lock_held_by_another() {
        for backend in BACKENDS {
            let dir = tempfile::tempdir().unwrap();
            sweep(&MemCli::new_with_backend(dir.path(), backend));
            let holder = child("hold-clean-up-lock", dir.path(), backend, 0);
            let started = std::time::Instant::now();
            while !dir.path().join("holding").exists() {
                assert!(
                    started.elapsed() < LONG,
                    "{backend:?}: the other process never took the lock"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            let writer = child("bind-once", dir.path(), backend, 1);
            std::thread::sleep(SHORT * 2);
            let reader = MemCli::new_with_backend(dir.path(), backend);
            assert!(
                reader.resolve("TEST/p1").is_err(),
                "{backend:?}: bound while the lock was held"
            );
            std::fs::write(dir.path().join("let-go"), "").unwrap();
            for one in [holder, writer] {
                let (code, said) = finished(one);
                assert_eq!(code, 0, "{backend:?}: {said}");
            }
            assert!(
                reader.resolve("TEST/p1").is_ok(),
                "{backend:?}: bound once the lock was let go"
            );
        }
    }

    #[test]
    fn two_processes_set_to_different_backends_cannot_both_write_one_store() {
        // SQLite first: the JSON process is refused, and nothing of its bind is there.
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            finished(child("bind-once", dir.path(), IndexBackend::Sqlite, 0)).0,
            0
        );
        assert_eq!(
            finished(child("bind-once", dir.path(), IndexBackend::Json, 1)).0,
            3
        );
        let sqlite = MemCli::new_with_backend(dir.path(), IndexBackend::Sqlite);
        assert!(sqlite.resolve("TEST/p0").is_ok() && sqlite.resolve("TEST/p1").is_err());
        // JSON first, then SQLite: the store passes to SQLite with the JSON name carried
        // over; the JSON process is refused from then on.
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            finished(child("bind-once", dir.path(), IndexBackend::Json, 0)).0,
            0
        );
        assert_eq!(
            finished(child("bind-once", dir.path(), IndexBackend::Sqlite, 1)).0,
            0
        );
        assert_eq!(
            finished(child("bind-once", dir.path(), IndexBackend::Json, 2)).0,
            3
        );
        let sqlite = MemCli::new_with_backend(dir.path(), IndexBackend::Sqlite);
        sweep(&sqlite);
        for n in 0..2 {
            let bound = sqlite.resolve(&format!("TEST/p{n}")).unwrap();
            assert!(live(&sqlite, &bound), "TEST/p{n} points at a swept record");
        }
        assert!(sqlite.resolve("TEST/p2").is_err());
    }

    #[test]
    fn a_strict_bind_changes_nothing_unless_the_name_is_as_expected() {
        for backend in BACKENDS {
            let dir = tempfile::tempdir().unwrap();
            let mem = MemCli::new_with_backend(dir.path(), backend);
            let (a, b, c) = (
                put(&mem, "TEST a"),
                put(&mem, "TEST b"),
                put(&mem, "TEST c"),
            );
            let conflict = |result: crate::error::Result<()>| {
                let error = result.expect_err("refused");
                assert!(
                    matches!(error, Error::BindConflict { .. }),
                    "{backend:?}: {error:?}"
                );
                assert!(error.to_string().starts_with("bind-conflict: "));
            };
            conflict(mem.bind_checked("TEST/n", &b, &BindExpect::Current(a.clone())));
            assert!(
                mem.resolve("TEST/n").is_err(),
                "{backend:?}: still not bound"
            );
            mem.bind_checked("TEST/n", &a, &BindExpect::Absent).unwrap();
            conflict(mem.bind_checked("TEST/n", &b, &BindExpect::Absent));
            conflict(mem.bind_checked("TEST/n", &c, &BindExpect::Current(b.clone())));
            assert_eq!(mem.resolve("TEST/n").unwrap(), a);
            mem.bind_checked("TEST/n", &b, &BindExpect::Current(a.clone()))
                .unwrap();
            mem.bind_checked("TEST/n", &c, &BindExpect::Any).unwrap();
            assert_eq!(mem.resolve("TEST/n").unwrap(), c);
            let bad = mem.bind_checked("TEST/n", &Cid("not-a-cid".to_string()), &BindExpect::Any);
            assert!(
                matches!(bad, Err(Error::CidNotFound(_))),
                "{backend:?}: {bad:?}"
            );
            assert_eq!(mem.resolve("TEST/n").unwrap(), c);
        }
    }

    #[test]
    fn of_many_writers_expecting_the_same_current_binding_exactly_one_wins() {
        for backend in BACKENDS {
            let dir = tempfile::tempdir().unwrap();
            let mem = MemCli::new_with_backend(dir.path(), backend);
            let start = put(&mem, "TEST start");
            mem.bind_checked("TEST/race", &start, &BindExpect::Absent)
                .unwrap();
            let workers: Vec<_> = (0..8)
                .map(|n| {
                    let (path, start) = (dir.path().to_path_buf(), start.clone());
                    std::thread::spawn(move || {
                        // A handle of its own, as a separate program would have.
                        let mem = MemCli::new_with_backend(&path, backend);
                        let mine = put(&mem, &format!("TEST writer {n}"));
                        let won = mem.bind_checked("TEST/race", &mine, &BindExpect::Current(start));
                        match won {
                            Ok(()) => Some(mine),
                            Err(Error::BindConflict { .. }) => None,
                            Err(other) => panic!("{backend:?}: {other:?}"),
                        }
                    })
                })
                .collect();
            let winners: Vec<Cid> = workers
                .into_iter()
                .filter_map(|w| w.join().unwrap())
                .collect();
            assert_eq!(winners.len(), 1, "{backend:?}: {winners:?}");
            assert_eq!(mem.resolve("TEST/race").unwrap(), winners[0]);
        }
    }

    #[test]
    fn a_bind_waits_for_a_clean_up_that_holds_its_lock_and_then_finds_the_record_gone() {
        for backend in BACKENDS {
            let dir = tempfile::tempdir().unwrap();
            let mem = MemCli::new_with_backend(dir.path(), backend);
            let record = put(&mem, "TEST written before the pass");
            // A clean-up that has taken its lock and is part-way through its pass.
            let pass = cleanup(&store_dir(&mem)).unwrap();
            let (done, finished) = mpsc::channel();
            let (path, wanted) = (dir.path().to_path_buf(), record.clone());
            let writer = std::thread::spawn(move || {
                let mem = MemCli::new_with_backend(&path, backend);
                let plain = mem.bind("TEST/plain", &wanted);
                done.send(()).unwrap();
                plain
            });
            assert!(
                finished.recv_timeout(SHORT).is_err(),
                "{backend:?}: the bind did not wait"
            );
            drop(pass);
            finished
                .recv_timeout(LONG)
                .expect("the bind went on after the pass");
            writer.join().unwrap().expect("plain bind");
            assert_eq!(mem.resolve("TEST/plain").unwrap(), record);
        }
    }

    #[test]
    fn a_clean_up_waits_for_a_name_write_and_then_sees_the_name() {
        for backend in BACKENDS {
            let dir = tempfile::tempdir().unwrap();
            let mem = MemCli::new_with_backend(dir.path(), backend);
            let record = put(&mem, "TEST being bound");
            // A name write that holds its locks: checked, about to write.
            let writing = name_write(&store_dir(&mem)).unwrap();
            let (done, finished) = mpsc::channel();
            let path = dir.path().to_path_buf();
            let collector = std::thread::spawn(move || {
                let mem = MemCli::new_with_backend(&path, backend);
                sweep(&mem);
                done.send(()).unwrap();
            });
            assert!(
                finished.recv_timeout(SHORT).is_err(),
                "{backend:?}: the clean-up did not wait"
            );
            assert!(
                live(&mem, &record),
                "{backend:?}: nothing was swept meanwhile"
            );
            mem.bind_locked("TEST/held", &record.0.parse().unwrap())
                .unwrap();
            drop(writing);
            finished
                .recv_timeout(LONG)
                .expect("the clean-up went on after the write");
            collector.join().unwrap();
            assert!(
                live(&mem, &record),
                "{backend:?}: the clean-up read the new name"
            );
            assert_eq!(mem.resolve("TEST/held").unwrap(), record);
        }
    }

    #[test]
    fn writers_and_clean_ups_at_once_never_leave_a_name_on_a_swept_record() {
        for backend in BACKENDS {
            let dir = tempfile::tempdir().unwrap();
            let seed = MemCli::new_with_backend(dir.path(), backend);
            for n in 0..3 {
                let first = put(&seed, &format!("TEST {n} generation 0"));
                seed.bind_checked(&format!("TEST/w{n}"), &first, &BindExpect::Absent)
                    .unwrap();
            }
            let collectors = (0..2).map(|_| {
                let path = dir.path().to_path_buf();
                std::thread::spawn(move || {
                    let mem = MemCli::new_with_backend(&path, backend);
                    for _ in 0..12 {
                        sweep(&mem);
                    }
                })
            });
            let writers = (0..3).map(|n| {
                let path = dir.path().to_path_buf();
                std::thread::spawn(move || {
                    let mem = MemCli::new_with_backend(&path, backend);
                    let name = format!("TEST/w{n}");
                    for generation in 1..=12 {
                        let text = format!("TEST {n} generation {generation}");
                        let held = mem.resolve(&name).unwrap();
                        let mut tries = 0;
                        loop {
                            let next = put(&mem, &text);
                            match mem.bind_checked(&name, &next, &BindExpect::Current(held.clone()))
                            {
                                Ok(()) => break,
                                Err(Error::RecordMissing(_)) if tries < 50 => tries += 1,
                                Err(other) => panic!("{backend:?}: {other:?}"),
                            }
                        }
                    }
                })
            });
            let all: Vec<_> = collectors.chain(writers).collect();
            for thread in all {
                thread.join().unwrap();
            }
            let reopened = MemCli::new_with_backend(dir.path(), backend);
            sweep(&reopened);
            for n in 0..3 {
                let bound = reopened.resolve(&format!("TEST/w{n}")).unwrap();
                assert!(
                    live(&reopened, &bound),
                    "{backend:?}: TEST/w{n} points at a swept record"
                );
                assert_eq!(bound, put(&reopened, &format!("TEST {n} generation 12")));
            }
        }
    }
}
