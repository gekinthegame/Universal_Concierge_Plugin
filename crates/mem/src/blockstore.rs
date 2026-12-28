//! The content-addressed block layer. Local disk and every network backend are
//! both just implementations of `Blockstore` — the CID is identical across all
//! of them, which is what makes sync trivial.

use crate::cid::Cid;
use atomic_write_file::AtomicWriteFile;
use std::collections::HashSet;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// A content-addressed block store.
///
/// `put` stores bytes under the CID derived from *those exact bytes*; it must
/// never re-hash or re-wrap. `get(cid)` returns bytes whose hash equals `cid`.
pub trait Blockstore {
    fn put(&self, bytes: &[u8]) -> anyhow::Result<Cid>;
    fn get(&self, cid: &Cid) -> anyhow::Result<Vec<u8>>;
    fn has(&self, cid: &Cid) -> anyhow::Result<bool>;

    /// If an absent block was intentionally pruned by GC, return its tombstone
    /// (a receipt of truth) so a DAG walk treats it as a legitimate frontier
    /// rather than corruption. The default has no tombstone knowledge — every
    /// absence is then unexplained, which the walk reports as an error.
    fn tombstone(&self, _cid: &Cid) -> Option<crate::tombstones::Tombstone> {
        None
    }
}

/// The default, always-compiled store: one file per block under a directory,
/// named by the block's CID (the `.concierge/blocks/<cid>` layout — `root` is
/// that blocks directory). Tracing of *what kind* of node a block holds happens
/// one layer up in `store`, which knows the node type; this layer is pure IO.
pub struct LocalBlocks {
    pub root: PathBuf,
}

/// When a block was last written or put again. A time that cannot be read, or that
/// lies in the future, counts as just now: when in doubt the clean-up keeps it.
enum Age {
    Absent,
    Unknown,
    Since(SystemTime),
}

fn unless_absent(done: std::io::Result<()>) -> std::io::Result<()> {
    match done {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// On Unix, opened for reading: the owner of a file may set its time even if it is
/// read-only. On Windows, `SetFileTime` needs FILE_WRITE_ATTRIBUTES on the handle —
/// a read-only open has only GENERIC_READ, so `set_modified` through it is denied
/// (os error 5). Ask for exactly that right and nothing more: unlike GENERIC_WRITE
/// it is granted even on a file whose read-only attribute is set, which keeps the
/// Unix semantics (the owner may renew a read-only block) on both platforms.
fn start_age_over(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        std::fs::File::options()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .open(path)?
    };
    #[cfg(not(windows))]
    let file = std::fs::File::open(path)?;
    file.set_modified(SystemTime::now())
}

fn cids_in(dir: &Path) -> anyhow::Result<Vec<Cid>> {
    if !dir.try_exists()? {
        return Ok(Vec::new());
    }
    let mut cids = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let name = entry?.file_name();
        cids.extend(name.to_str().and_then(|name| name.parse::<Cid>().ok()));
    }
    Ok(cids)
}

impl LocalBlocks {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn path_for(&self, cid: &Cid) -> PathBuf {
        // CID base32 strings are filesystem-safe (lowercase alphanumeric).
        self.root.join(cid.to_string())
    }

    /// The tombstone ledger sits beside the blocks directory (`<store>/blocks`
    /// → `<store>/tombstones.json`), matching `Config::tombstones_path`.
    fn tombstones_path(&self) -> Option<PathBuf> {
        self.root.parent().map(|p| p.join("tombstones.json"))
    }

    /// Load the tombstone ledger for this store (empty if none exists). Used by
    /// GC to record deaths and by `tombstone()` to explain a pruned absence.
    pub fn load_tombstones(&self) -> anyhow::Result<crate::tombstones::Tombstones> {
        let path = self
            .tombstones_path()
            .unwrap_or_else(|| PathBuf::from("tombstones.json"));
        crate::tombstones::Tombstones::load(path)
    }

    /// Where the clean-up puts blocks before it deletes them: beside the blocks
    /// directory, so that moving one is a single rename.
    fn aside_dir(&self) -> PathBuf {
        self.root.with_file_name("blocks-aside")
    }

    /// Every block CID currently on disk, for GC's sweep. Filenames that don't
    /// parse as CIDs are skipped — only blocks live in this directory.
    pub fn iter_cids(&self) -> anyhow::Result<Vec<Cid>> {
        cids_in(&self.root)
    }

    /// Take a block out of use without deleting it. GC-only. From here on a `put`
    /// of the same bytes writes the block anew, and `get` still finds it.
    pub(crate) fn set_aside(&self, cid: &Cid) -> anyhow::Result<()> {
        std::fs::create_dir_all(self.aside_dir())?;
        let to = self.aside_dir().join(cid.to_string());
        unless_absent(std::fs::rename(self.path_for(cid), to))
            .map_err(|e| anyhow::anyhow!("block {cid} cannot be set aside: {e}"))
    }

    /// Undo [`Self::set_aside`]. The block is in use again, so its age starts over.
    pub(crate) fn bring_back(&self, cid: &Cid) -> anyhow::Result<()> {
        let from = self.aside_dir().join(cid.to_string());
        unless_absent(start_age_over(&from))
            .and_then(|()| unless_absent(std::fs::rename(&from, self.path_for(cid))))
            .map_err(|e| anyhow::anyhow!("block {cid} cannot be brought back: {e}"))
    }

    /// Bring back whatever is set aside: what a pass that was cut short left there.
    pub(crate) fn bring_all_back(&self) -> anyhow::Result<()> {
        let left = cids_in(&self.aside_dir())?;
        left.iter().try_for_each(|cid| self.bring_back(cid))
    }

    /// Delete a block that was set aside. It never touches the blocks in use, so a
    /// block put again or claimed in the meantime stays. `true` if the block is gone.
    pub(crate) fn delete_aside(&self, cid: &Cid) -> anyhow::Result<bool> {
        let removed = match std::fs::remove_file(self.aside_dir().join(cid.to_string())) {
            Ok(()) => true,
            Err(e) if e.kind() == ErrorKind::NotFound => false,
            Err(e) => anyhow::bail!("block {cid} not removable: {e}"),
        };
        Ok(removed && !self.path_for(cid).try_exists()?)
    }

    /// The turn that keeps a deletion out of the middle of a `put`. A `put` holds it
    /// with others (`alone` false) from before it writes its block until it has
    /// claimed what the block reaches; the clean-up holds it alone while it deletes.
    /// It is given back when the returned file is dropped.
    pub(crate) fn turn(&self, alone: bool) -> anyhow::Result<std::fs::File> {
        let path = self.root.with_file_name("blocks.lock");
        let held = || -> std::io::Result<std::fs::File> {
            std::fs::create_dir_all(path.parent().unwrap_or(Path::new("")))?;
            // `read` matters on Windows: `LockFileEx` (what `lock`/`lock_shared`
            // call) needs GENERIC_READ or GENERIC_WRITE on the handle, and an
            // append-only open grants neither — every lock would be denied with
            // "Access is denied. (os error 5)". Unix `flock` takes any descriptor,
            // which is why this only ever bit on Windows.
            let file = std::fs::File::options()
                .create(true)
                .read(true)
                .append(true)
                .open(&path)?;
            if alone {
                file.lock()?;
            } else {
                file.lock_shared()?;
            }
            Ok(file)
        };
        held().map_err(|e| anyhow::anyhow!("no turn at {}: {e}", path.display()))
    }

    /// `put`, with something done between writing the block and claiming what it
    /// reaches. `put` does nothing there; a test waits there.
    pub(crate) fn put_then(&self, bytes: &[u8], written: impl FnOnce()) -> anyhow::Result<Cid> {
        let cid = crate::cid::compute(bytes);
        let _turn = self.turn(false)?;
        // Content-addressed: identical bytes map to the same path, so an
        // existing block may be reused only if it really is this content.
        if !self.reuse(&cid)? {
            self.write_block(&cid, bytes)?;
        }
        written();
        self.claim_what_it_reaches(&cid)?;
        Ok(cid)
    }

    /// Is a file there under this block's id, in use or set aside? Nothing is read,
    /// so this does not say that its bytes are good. When in doubt, no: the caller
    /// then reads the block and learns what is wrong with it.
    pub fn is_kept(&self, cid: &Cid) -> bool {
        let there = |path: PathBuf| path.try_exists().unwrap_or(false);
        there(self.path_for(cid)) || there(self.aside_dir().join(cid.to_string()))
    }

    /// Is this block still set aside? A writer may have claimed it since.
    pub(crate) fn is_aside(&self, cid: &Cid) -> bool {
        let aside = self.aside_dir().join(cid.to_string());
        aside.try_exists().unwrap_or(true)
    }

    /// Set aside, with no copy written anew: what the clean-up is about to delete.
    pub(crate) fn is_only_aside(&self, cid: &Cid) -> bool {
        self.is_aside(cid) && !self.path_for(cid).try_exists().unwrap_or(false)
    }

    /// Is a clean-up holding anything aside? When in doubt, yes.
    fn any_aside(&self) -> bool {
        match std::fs::read_dir(self.aside_dir()) {
            Ok(mut left) => left.next().is_some(),
            Err(e) => e.kind() != ErrorKind::NotFound,
        }
    }

    /// Take a block back from the clean-up, for a record that links to it. If the
    /// clean-up deleted it at this very moment, the record must not be accepted.
    fn claim(&self, cid: &Cid) -> anyhow::Result<()> {
        if !self.is_aside(cid) {
            return Ok(());
        }
        self.bring_back(cid)?;
        if self.path_for(cid).try_exists()? {
            return Ok(());
        }
        anyhow::bail!(
            "block {cid} was deleted by a clean-up while a record linking to it was saved"
        )
    }

    /// The write barrier. While a clean-up holds blocks aside, a block that was just
    /// written takes back everything it reaches. It runs AFTER the block is written:
    /// what is set aside later is set aside before the clean-up's second look, which
    /// sees the new block; what is set aside already is claimed here. The caller
    /// holds the turn, so nothing is deleted between the write and the claim.
    fn claim_what_it_reaches(&self, cid: &Cid) -> anyhow::Result<()> {
        if !self.any_aside() {
            return Ok(());
        }
        let mut seen = HashSet::new();
        let mut stack = crate::dag::block_links(self, cid).unwrap_or_default();
        while let Some(link) = stack.pop() {
            if seen.insert(link) {
                self.claim(&link)?;
                stack.extend(crate::dag::block_links(self, &link).unwrap_or_default());
            }
        }
        Ok(())
    }

    /// Was this block written, or put again, less than `within` ago? See [`Age`].
    pub(crate) fn is_fresh(&self, cid: &Cid, within: Duration) -> bool {
        match self.written_at(cid) {
            Age::Absent => false,
            Age::Unknown => !within.is_zero(),
            Age::Since(at) => at.elapsed().map_or(!within.is_zero(), |age| age < within),
        }
    }

    /// Was this block written, or put again, at `start` or later?
    pub(crate) fn is_written_since(&self, cid: &Cid, start: SystemTime) -> bool {
        match self.written_at(cid) {
            Age::Absent => false,
            Age::Unknown => true,
            Age::Since(at) => at >= start,
        }
    }

    fn written_at(&self, cid: &Cid) -> Age {
        let aside = self.aside_dir().join(cid.to_string());
        let meta = std::fs::metadata(self.path_for(cid)).or_else(|_| std::fs::metadata(aside));
        match meta.and_then(|meta| meta.modified()) {
            Ok(at) => Age::Since(at),
            Err(e) if e.kind() == ErrorKind::NotFound => Age::Absent,
            Err(_) => Age::Unknown,
        }
    }

    /// The bytes of a block, in use or set aside. The last look is for a block that
    /// was brought back between the first two.
    fn read(&self, cid: &Cid) -> std::io::Result<Vec<u8>> {
        let path = self.path_for(cid);
        let absent = |e: &std::io::Error| e.kind() == ErrorKind::NotFound;
        match std::fs::read(&path) {
            Err(e) if absent(&e) => match std::fs::read(self.aside_dir().join(cid.to_string())) {
                Err(e) if absent(&e) => std::fs::read(&path),
                other => other,
            },
            other => other,
        }
    }

    /// Is this very block there, and has its age just started over? `false` means it
    /// has to be written: it is absent, damaged, or its time cannot be set.
    ///
    /// The order matters. The time is set first and the block looked for after; the
    /// clean-up moves a block first and reads its time after. So either the clean-up
    /// sees the new time, or this sees that the block is gone.
    fn reuse(&self, cid: &Cid) -> anyhow::Result<bool> {
        let path = self.path_for(cid);
        let existing = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            Err(e) => anyhow::bail!("block {cid} not readable: {e}"),
        };
        Ok(crate::cid::compute(&existing) == *cid
            && start_age_over(&path).is_ok()
            && path.try_exists()?)
    }

    fn write_block(&self, cid: &Cid, bytes: &[u8]) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.root)?;
        let mut f = AtomicWriteFile::open(self.path_for(cid))?;
        f.write_all(bytes)?;
        f.commit()?; // atomic rename into place — a reader never sees a partial block
        Ok(())
    }
}

impl Blockstore for LocalBlocks {
    fn put(&self, bytes: &[u8]) -> anyhow::Result<Cid> {
        self.put_then(bytes, || {})
    }

    fn get(&self, cid: &Cid) -> anyhow::Result<Vec<u8>> {
        let bytes = self
            .read(cid)
            .map_err(|e| anyhow::anyhow!("block {cid} not readable: {e}"))?;
        let actual = crate::cid::compute(&bytes);
        if &actual != cid {
            anyhow::bail!("block {cid} hash mismatch: file hashes to {actual}");
        }
        Ok(bytes)
    }

    fn has(&self, cid: &Cid) -> anyhow::Result<bool> {
        match self.read(cid) {
            Ok(bytes) => Ok(crate::cid::compute(&bytes) == *cid),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(anyhow::anyhow!("block {cid} not readable: {e}")),
        }
    }

    /// Consult the on-disk ledger so a walk can tell "GC pruned this" (a
    /// receipt) from "this is missing" (corruption). A frontier hit is rare
    /// (only at a pruned edge), so a fresh read of the small ledger is fine; an
    /// unreadable ledger means "no tombstone", and the walk reports the absence.
    fn tombstone(&self, cid: &Cid) -> Option<crate::tombstones::Tombstone> {
        self.load_tombstones().ok()?.get(cid).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn store() -> (TempDir, LocalBlocks) {
        let dir = TempDir::new().unwrap();
        let bs = LocalBlocks::new(dir.path().join("blocks"));
        (dir, bs)
    }

    #[test]
    fn put_then_get_round_trips() {
        let (_d, bs) = store();
        let data = b"hello blocks";
        let cid = bs.put(data).unwrap();
        assert_eq!(bs.get(&cid).unwrap(), data);
    }

    #[test]
    fn put_is_content_addressed_and_idempotent() {
        let (_d, bs) = store();
        let data = b"same bytes";
        let c1 = bs.put(data).unwrap();
        let c2 = bs.put(data).unwrap();
        assert_eq!(c1, c2, "same bytes must yield the same CID");

        let files = std::fs::read_dir(&bs.root).unwrap().count();
        assert_eq!(files, 1, "idempotent put must not duplicate the block");
        assert!(
            bs.root.join(c1.to_string()).exists(),
            "block file is named by its CID"
        );
    }

    #[test]
    fn has_reflects_presence() {
        let (_d, bs) = store();
        let cid = bs.put(b"x").unwrap();
        assert!(bs.has(&cid).unwrap());

        let missing = crate::cid::compute(b"never stored");
        assert!(!bs.has(&missing).unwrap());
    }

    #[test]
    fn get_missing_block_errors() {
        let (_d, bs) = store();
        let missing = crate::cid::compute(b"absent");
        assert!(bs.get(&missing).is_err());
    }

    #[test]
    fn distinct_bytes_coexist() {
        let (_d, bs) = store();
        let a = bs.put(b"alpha").unwrap();
        let b = bs.put(b"beta").unwrap();
        assert_ne!(a, b);
        assert_eq!(bs.get(&a).unwrap(), b"alpha");
        assert_eq!(bs.get(&b).unwrap(), b"beta");
    }

    #[test]
    fn get_rejects_cid_named_file_with_wrong_bytes() {
        let (_d, bs) = store();
        let cid = crate::cid::compute(b"expected bytes");

        std::fs::create_dir_all(&bs.root).unwrap();
        std::fs::write(bs.root.join(cid.to_string()), b"corrupt bytes").unwrap();

        let err = bs.get(&cid).unwrap_err().to_string();
        assert!(
            err.contains("hash mismatch"),
            "corrupt CID-named block must not be returned: {err}"
        );
    }

    #[test]
    fn has_is_false_for_cid_named_file_with_wrong_bytes() {
        let (_d, bs) = store();
        let cid = crate::cid::compute(b"expected bytes");

        std::fs::create_dir_all(&bs.root).unwrap();
        std::fs::write(bs.root.join(cid.to_string()), b"corrupt bytes").unwrap();

        assert!(!bs.has(&cid).unwrap());
    }

    #[test]
    fn put_repairs_existing_cid_named_file_with_wrong_bytes() {
        let (_d, bs) = store();
        let data = b"repair me";
        let cid = crate::cid::compute(data);

        std::fs::create_dir_all(&bs.root).unwrap();
        std::fs::write(bs.root.join(cid.to_string()), b"wrong block").unwrap();

        assert_eq!(bs.put(data).unwrap(), cid);
        assert_eq!(bs.get(&cid).unwrap(), data);
    }

    #[cfg(unix)] // only the Unix-permission tests below age blocks this way
    fn aged(bs: &LocalBlocks, data: &[u8]) -> (Cid, PathBuf) {
        let cid = bs.put(data).unwrap();
        let path = bs.path_for(&cid);
        let then = SystemTime::now() - Duration::from_secs(7200);
        let file = std::fs::File::open(&path).unwrap();
        file.set_modified(then).unwrap();
        (cid, path)
    }

    /// Renewal must work on every platform: `set_aside`/`bring_back` and a `put`
    /// of bytes already kept both go through `start_age_over`. Windows denies
    /// `set_modified` on a read-only handle (`SetFileTime` wants
    /// FILE_WRITE_ATTRIBUTES), which broke both paths with os error 5.
    #[test]
    fn a_block_can_be_renewed_aside_and_on_a_second_put() {
        let (_d, bs) = store();
        let cid = bs.put(b"renewable").unwrap();
        bs.set_aside(&cid).unwrap();
        bs.bring_back(&cid).unwrap();
        assert!(bs.is_kept(&cid));
        assert_eq!(bs.put(b"renewable").unwrap(), cid, "same bytes, same block");
        assert!(bs.is_fresh(&cid, Duration::from_secs(60)));
    }

    /// A turn must actually be takeable, shared and alone. Windows' `LockFileEx`
    /// refuses a handle that was opened append-only, so `turn` failed there with
    /// "Access is denied. (os error 5)" and every `put` failed with it; Unix `flock`
    /// takes any descriptor and so never showed it. Cheap here, and the only guard
    /// against that coming back on a platform CI does not run.
    #[test]
    fn a_turn_can_be_taken_shared_and_alone() {
        let (_d, bs) = store();
        drop(bs.turn(false).expect("a turn held with others"));
        drop(bs.turn(true).expect("a turn held alone"));
    }

    /// CL07-R3: `put` says yes only if the block's age really started over.
    #[cfg(unix)]
    #[test]
    fn a_read_only_block_put_again_is_fresh() {
        use std::os::unix::fs::PermissionsExt;
        let (_d, bs) = store();
        let (cid, path) = aged(&bs, b"read only");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        assert_eq!(bs.put(b"read only").unwrap(), cid);
        assert!(bs.is_fresh(&cid, Duration::from_secs(60)));
    }

    /// A locked file can be neither renewed nor replaced.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_block_that_cannot_be_renewed_is_an_error() {
        let (_d, bs) = store();
        let (_, path) = aged(&bs, b"locked");
        let flag = |word: &str| {
            let done = std::process::Command::new("chflags")
                .arg(word)
                .arg(&path)
                .status();
            assert!(done.unwrap().success());
        };
        flag("uchg");
        let put = bs.put(b"locked");
        flag("nouchg");
        assert!(put.is_err(), "no promise for a block whose age stays old");
    }
}
