//! Phase 5.3 — retention / garbage collection.
//!
//! Two jobs, both safe by construction over the immutable DAG:
//!
//! 1. **Trim the auto-checkpoint chain** to the newest N. Auto-checkpoints
//!    chain via `Checkpoint.parent`, so left alone they accrete one tiny block
//!    per turn forever. GC walks that chain from the well-known head (`latest`)
//!    and deletes the `Checkpoint` blocks past N. Their root `Conversation`s
//!    stay reachable through the conversation `parent` chain, so trimming frees
//!    only the checkpoint nodes themselves — never conversation history.
//!
//! 2. **Sweep orphans** — blocks no live name, kept checkpoint, or `Decision`
//!    can reach (abandoned `mem put`s, heads rebound away, blocks of deleted
//!    names). This is git-gc's mark-and-sweep: delete only the unreachable.
//!
//! Every deletion is recorded as a [`Tombstone`] — a receipt of truth. A later
//! walk that crosses a pruned link reports the receipt and stops there, instead
//! of treating the (intentional) absence as corruption.
//!
//! A block written a short time ago is kept even when nothing reaches it yet: a
//! writer puts a record first and names it after, and a pass that read the names
//! in between would delete what is about to be named. The store's locks prevent
//! that only between programs that take them; the age of the block protects the
//! record whoever wrote it ([`SETTLE`]).
//!
//! Writers do not wait for a pass, so a block can come into use while one runs.
//! Nothing is therefore deleted where it stands: the pass sets the unreachable
//! blocks aside, looks again at what was written or named since it started, brings
//! back what that reaches, and deletes only what is still set aside. A block put
//! again after it was set aside is written anew and is never touched. A block
//! written after that second look takes back from the pass whatever it reaches
//! (the write barrier in `LocalBlocks::put`), so no later look is needed. The
//! deletion itself waits for every `put` that is under way (`LocalBlocks::turn`).
//!
//! GC never deletes a block reachable from a kept root, so the kept closure is
//! always complete: the only links it leaves dangling are checkpoint `parent`
//! pointers into the trimmed tail, which resolve to tombstones, not holes.

use crate::blockstore::{Blockstore, LocalBlocks};
use crate::cid::Cid;
use crate::names::NameIndex;
use crate::node::Node;
use crate::tombstones::{Tombstone, Tombstones};
use std::collections::HashSet;
use std::time::{Duration, SystemTime};

/// How long an unreachable block is left alone after it was last written. Far
/// longer than a writer needs between putting a record and naming it.
pub const SETTLE: Duration = Duration::from_secs(60 * 60);

/// What to retain. Derived from `[checkpoint]` config.
#[derive(Debug, Clone)]
pub struct RetentionPolicy {
    /// Keep this many newest auto-checkpoints in the chain; trim the rest.
    pub keep_checkpoints: usize,
    /// The well-known name pointing at the chain head (default `latest`).
    pub checkpoint_name: String,
    /// Unreachable blocks younger than this stay, with what they link to.
    pub settle: Duration,
}

/// The outcome of one GC pass.
#[derive(Debug, Clone, Default)]
pub struct GcReport {
    pub scanned: usize,
    pub kept: usize,
    pub pruned_checkpoints: Vec<Cid>,
    pub pruned_orphans: Vec<Cid>,
}

impl GcReport {
    pub fn pruned_total(&self) -> usize {
        self.pruned_checkpoints.len() + self.pruned_orphans.len()
    }
}

/// Run one GC pass: trim the checkpoint chain, sweep orphans, record tombstones.
///
/// `now` stamps each tombstone's time of death (injectable for deterministic
/// tests). Deletes blocks from `blocks` and persists the death certificates to
/// `tombstones` in a single write.
pub fn collect(
    blocks: &LocalBlocks,
    names: &NameIndex,
    tombstones: &mut Tombstones,
    policy: &RetentionPolicy,
    now: u64,
) -> anyhow::Result<GcReport> {
    blocks.bring_all_back()?; // left by a pass that was cut short
    let mut pass = Pass::choose(blocks, names, policy)?;
    let done = pass.finish(tombstones, now);
    if done.is_err() {
        blocks.bring_all_back()?;
    }
    done
}

/// One pass: what it keeps, what it trims, and what it means to delete.
struct Pass<'a> {
    blocks: &'a LocalBlocks,
    names: &'a NameIndex,
    policy: &'a RetentionPolicy,
    start: SystemTime,
    scanned: usize,
    keep: HashSet<Cid>,
    trim: HashSet<Cid>,
    surviving_tip: Option<Cid>,
    doomed: Vec<Cid>,
}

impl<'a> Pass<'a> {
    /// Read the store and choose what to delete. Changes nothing.
    fn choose(
        blocks: &'a LocalBlocks,
        names: &'a NameIndex,
        policy: &'a RetentionPolicy,
    ) -> anyhow::Result<Self> {
        let start = SystemTime::now();
        let on_disk = blocks.iter_cids()?;

        // Named roots: every explicit binding survives, along with its closure.
        let named: HashSet<Cid> = names.iter().map(|(_, cid)| *cid).collect();

        // Enumerate the auto-checkpoint chain from the configured head, newest
        // first. The newest `keep` survive; the tail beyond them is trimmed —
        // unless a checkpoint is also bound by an explicit name (then it stays).
        let chain = checkpoint_chain(blocks, names, &policy.checkpoint_name)?;
        let keep_n = policy.keep_checkpoints;
        let surviving_tip = chain.get(keep_n.saturating_sub(1)).copied();
        let trim: HashSet<Cid> = chain
            .iter()
            .skip(keep_n)
            .copied()
            .filter(|cid| !named.contains(cid))
            .collect();

        // Decisions are kept wherever they live — a settled call is never garbage.
        // Finding them means decoding each block. Only *records* decode as a `Node`;
        // HAMT internal nodes, blobs, and other structural blocks don't — and a
        // non-record can never be a Decision, so skip a block that fails to decode
        // rather than aborting GC on any store that contains them (it always does).
        let mut decisions: Vec<Cid> = Vec::new();
        for cid in &on_disk {
            let bytes = blocks.get(cid)?;
            if let Ok(record) = crate::node::decode(&bytes) {
                if matches!(record.body, Node::Decision(_)) {
                    decisions.push(*cid);
                }
            }
        }

        // Mark: the reachable closure of every root, refusing to cross into the
        // trimmed tail (so old checkpoints actually become collectable).
        let roots = named
            .iter()
            .copied()
            .chain(chain.iter().take(keep_n).copied())
            .chain(decisions.iter().copied());
        let mut keep = mark(blocks, roots, &trim)?;
        let fresh = on_disk
            .iter()
            .filter(|cid| blocks.is_fresh(cid, policy.settle));
        keep_closure(blocks, fresh.copied(), &trim, &mut keep);

        let doomed = on_disk.iter().filter(|cid| !keep.contains(*cid));
        Ok(Self {
            doomed: doomed.copied().collect(),
            scanned: on_disk.len(),
            blocks,
            names,
            policy,
            start,
            keep,
            trim,
            surviving_tip,
        })
    }

    fn finish(&mut self, tombstones: &mut Tombstones, now: u64) -> anyhow::Result<GcReport> {
        self.set_aside()?;
        self.spare()?;
        self.delete(tombstones, now)
    }

    fn set_aside(&self) -> anyhow::Result<()> {
        self.doomed
            .iter()
            .try_for_each(|cid| self.blocks.set_aside(cid))
    }

    /// Bring back what came into use while the pass ran. Whatever was written or
    /// named before the blocks were set aside is seen here; a `put` that comes later
    /// writes its own block anew and claims what it links to.
    fn spare(&mut self) -> anyhow::Result<()> {
        let named = self.names.reload()?;
        let mut used: HashSet<Cid> = named.iter().map(|(_, cid)| *cid).collect();
        for cid in self.blocks.iter_cids()?.iter().chain(&self.doomed) {
            let settling =
                || !self.trim.contains(cid) && self.blocks.is_fresh(cid, self.policy.settle);
            if self.blocks.is_written_since(cid, self.start) || settling() {
                used.insert(*cid);
            }
        }
        used.retain(|cid| !self.keep.contains(cid));
        // A trimmed checkpoint stays trimmed unless it came into use itself.
        self.trim.retain(|cid| !used.contains(cid));
        keep_closure(self.blocks, used, &self.trim, &mut self.keep);
        let (spared, doomed) = self.doomed.iter().partition(|cid| self.keep.contains(*cid));
        self.doomed = doomed;
        let spared: Vec<Cid> = spared;
        spared
            .iter()
            .try_for_each(|cid| self.blocks.bring_back(cid))
    }

    /// Record the deaths, then delete what is still set aside. If the process dies in
    /// between, the next pass brings the rest back and a lookup prefers a present
    /// block to its tombstone; a deleted block's absence is always explained.
    ///
    /// A writer may claim a block up to the moment the pass has the turn alone, so
    /// the report names only the blocks that really went. With the turn held, no
    /// `put` is between writing its block and claiming what that block reaches: one
    /// that began earlier has claimed already, one that begins later finds the
    /// blocks gone before it writes.
    fn delete(&self, tombstones: &mut Tombstones, now: u64) -> anyhow::Result<GcReport> {
        let _turn = self.blocks.turn(true)?;
        let deaths: Vec<(Cid, Tombstone)> = self
            .doomed
            .iter()
            .filter(|cid| self.blocks.is_only_aside(cid))
            .map(|cid| (*cid, self.receipt(cid, now)))
            .collect();
        tombstones.record(deaths.iter().cloned())?;
        let mut gone: Vec<Cid> = Vec::new();
        for cid in &self.doomed {
            if self.blocks.delete_aside(cid)? {
                crate::trace::pruned(cid, &self.receipt(cid, now));
                gone.push(*cid);
            }
        }
        crate::trace::walk("gc kept(roots)", self.keep.len());
        let (pruned_checkpoints, pruned_orphans) =
            gone.iter().partition(|cid| self.trim.contains(*cid));
        Ok(GcReport {
            scanned: self.scanned,
            kept: self.keep.len(),
            pruned_checkpoints,
            pruned_orphans,
        })
    }

    /// A trimmed checkpoint points forward to the surviving tip; a plain orphan just
    /// records its death.
    fn receipt(&self, cid: &Cid, now: u64) -> Tombstone {
        let trimmed = self.trim.contains(cid);
        let keep = self.policy.keep_checkpoints;
        Tombstone {
            pruned_at: now,
            reason: if trimmed {
                format!("auto-checkpoint trimmed (keep={keep})")
            } else {
                "orphan".to_string()
            },
            superseded_by: self.surviving_tip.filter(|_| trimmed),
        }
    }
}

/// Walk the `Checkpoint.parent` chain from the head bound to `name`, newest
/// first. Stops at the first non-checkpoint (or already-pruned) link. An empty
/// vec means the name isn't bound or doesn't point at a checkpoint.
fn checkpoint_chain(
    blocks: &LocalBlocks,
    names: &NameIndex,
    name: &str,
) -> anyhow::Result<Vec<Cid>> {
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    let mut cursor = names.resolve(name).ok();
    while let Some(cid) = cursor {
        if !seen.insert(cid) || !blocks.has(&cid)? {
            break;
        }
        let record = blocks
            .get(&cid)
            .and_then(|bytes| crate::node::decode(&bytes))?;
        match record.body {
            Node::Checkpoint(checkpoint) => {
                chain.push(cid);
                cursor = checkpoint.parent;
            }
            _ => break,
        }
    }
    Ok(chain)
}

/// Mark-phase reachability: the closure of `roots`, never entering `cut`.
///
/// `cut` is the trimmed checkpoint tail. A link into it (e.g. the surviving
/// tip's `parent`) is simply not followed, so those blocks fall out of the keep
/// set and become collectable; everything else reachable is retained. A link to
/// an already-pruned block (from a prior pass) is a tombstoned frontier and is
/// likewise skipped, not an error.
fn mark(
    blocks: &LocalBlocks,
    roots: impl IntoIterator<Item = Cid>,
    cut: &HashSet<Cid>,
) -> anyhow::Result<HashSet<Cid>> {
    let mut keep: HashSet<Cid> = HashSet::new();
    let mut stack: Vec<Cid> = roots.into_iter().filter(|c| !cut.contains(c)).collect();
    while let Some(cid) = stack.pop() {
        if cut.contains(&cid) || !keep.insert(cid) {
            continue;
        }
        match crate::dag::block_links(blocks, &cid) {
            Ok(links) => {
                for link in links {
                    if !keep.contains(&link) && !cut.contains(&link) {
                        stack.push(link);
                    }
                }
            }
            // A kept root/link whose block is gone: fine only if GC pruned it
            // before (a tombstone). Otherwise it's a real hole — surface it.
            Err(e) => {
                keep.remove(&cid);
                if blocks.tombstone(&cid).is_none() {
                    return Err(e);
                }
            }
        }
    }
    Ok(keep)
}

/// Keep these blocks and what they link to. They need not be named yet, so a link
/// that leads nowhere is no damage here: it is passed over and does not stop the
/// clean-up.
fn keep_closure(
    blocks: &LocalBlocks,
    from: impl IntoIterator<Item = Cid>,
    cut: &HashSet<Cid>,
    keep: &mut HashSet<Cid>,
) {
    let mut stack: Vec<Cid> = from.into_iter().collect();
    while let Some(cid) = stack.pop() {
        if cut.contains(&cid) || !keep.insert(cid) {
            continue;
        }
        stack.extend(crate::dag::block_links(blocks, &cid).unwrap_or_default());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::{Checkpoint, Conversation, Decision, Memory, MemoryKind, Source};
    use crate::store::{Clock, Store};
    use crate::tombstones::Tombstones;
    use tempfile::TempDir;

    struct FixedClock(u64);
    impl Clock for FixedClock {
        fn now_unix(&self) -> anyhow::Result<u64> {
            Ok(self.0)
        }
    }

    /// A store backed by a real temp dir so GC can scan/delete files, with a
    /// fixed clock so checkpoint CIDs and tombstone times are deterministic.
    fn store(now: u64) -> (TempDir, Store<LocalBlocks, FixedClock>) {
        let dir = TempDir::new().unwrap();
        let blocks = LocalBlocks::new(dir.path().join("blocks"));
        let names = NameIndex::load(dir.path().join("names.json")).unwrap();
        (dir, Store::with_clock(blocks, names, FixedClock(now)))
    }

    fn policy(keep: usize) -> RetentionPolicy {
        RetentionPolicy {
            keep_checkpoints: keep,
            checkpoint_name: "latest".to_string(),
            settle: Duration::ZERO,
        }
    }

    /// The policy real callers use.
    fn settling() -> RetentionPolicy {
        RetentionPolicy {
            settle: SETTLE,
            ..policy(10)
        }
    }

    fn make_old(dir: &TempDir, cid: &Cid) {
        let path = dir.path().join("blocks").join(cid.to_string());
        let file = std::fs::File::options().write(true).open(path).unwrap();
        let then = std::time::SystemTime::now() - 2 * SETTLE;
        file.set_modified(then).unwrap();
    }

    /// What happened to message 1308: a writer that takes no lock puts a record,
    /// the clean-up runs with the names as they were, and only then is it named.
    #[test]
    fn a_record_named_after_the_names_were_read_is_still_there() {
        let (dir, mut writer) = store(5);
        let stale = writer.put_node(memory("orphan"), Source::User).unwrap();
        make_old(&dir, &stale);
        let record = writer.put_node(memory("posted"), Source::User).unwrap();

        let blocks = LocalBlocks::new(dir.path().join("blocks"));
        let names = NameIndex::load(dir.path().join("names.json")).unwrap();
        let cleaner = Store::with_clock(blocks, names, FixedClock(5));
        let report = cleaner.gc(&settling()).unwrap();
        writer.bind("room-latest", record).unwrap();

        assert!(writer.has_block(&record).unwrap(), "the named record stays");
        assert_eq!(
            report.pruned_orphans,
            vec![stale],
            "an old orphan still goes"
        );
    }

    #[test]
    fn a_fresh_record_keeps_the_older_blocks_it_links_to() {
        let (dir, s) = store(5);
        let old = s.put_node(memory("older"), Source::User).unwrap();
        make_old(&dir, &old);
        let fresh = s
            .put_node(
                Node::Checkpoint(Checkpoint {
                    root: old,
                    label: "test".into(),
                    parent: None,
                }),
                Source::User,
            )
            .unwrap();
        assert_eq!(s.gc(&settling()).unwrap().pruned_total(), 0);
        make_old(&dir, &fresh);
        assert_eq!(
            s.gc(&settling()).unwrap().pruned_total(),
            2,
            "later both go"
        );
    }

    #[test]
    fn an_old_orphan_put_again_is_in_use_again() {
        let (dir, s) = store(5);
        let cid = s.put_node(memory("again"), Source::User).unwrap();
        make_old(&dir, &cid);
        assert_eq!(s.put_node(memory("again"), Source::User).unwrap(), cid);
        assert_eq!(s.gc(&settling()).unwrap().pruned_total(), 0);
        assert!(s.has_block(&cid).unwrap());
    }

    #[test]
    fn a_fresh_record_with_a_dead_link_does_not_stop_the_clean_up() {
        let (dir, s) = store(5);
        let gone = s.put_node(memory("gone"), Source::User).unwrap();
        std::fs::remove_file(dir.path().join("blocks").join(gone.to_string())).unwrap();
        let fresh = s
            .put_node(
                Node::Checkpoint(Checkpoint {
                    root: gone,
                    label: "test".into(),
                    parent: None,
                }),
                Source::User,
            )
            .unwrap();
        let stale = s.put_node(memory("stale"), Source::User).unwrap();
        make_old(&dir, &stale);
        assert_eq!(s.gc(&settling()).unwrap().pruned_orphans, vec![stale]);
        assert!(s.has_block(&fresh).unwrap());
    }

    /// The steps of a pass, so that a test can write between them.
    fn steps(
        s: &Store<LocalBlocks, FixedClock>,
        dir: &TempDir,
        between: [&dyn Fn(); 3],
    ) -> GcReport {
        let names = NameIndex::load(dir.path().join("names.json")).unwrap();
        let blocks = LocalBlocks::new(dir.path().join("blocks"));
        let policy = settling();
        let mut tombstones = s.tombstones().unwrap();
        let mut pass = Pass::choose(&blocks, &names, &policy).unwrap();
        between[0]();
        pass.set_aside().unwrap();
        between[1]();
        pass.spare().unwrap();
        between[2]();
        pass.delete(&mut tombstones, 5).unwrap()
    }

    fn over(root: Cid) -> Node {
        Node::Checkpoint(Checkpoint {
            root,
            label: "test".into(),
            parent: None,
        })
    }

    fn bind_unlocked(dir: &TempDir, cid: Cid) {
        let mut names = NameIndex::load(dir.path().join("names.json")).unwrap();
        names.bind("late", cid).unwrap();
    }

    /// CL07-R1: a parent written, or put again, while the pass runs keeps its child.
    #[test]
    fn a_parent_that_comes_during_the_pass_keeps_its_older_child() {
        for existed in [false, true] {
            for step in 0..3 {
                let (dir, s) = store(5);
                let leaf = s.put_node(memory("leaf"), Source::User).unwrap();
                let parent = s.put_node(over(leaf), Source::User).unwrap();
                make_old(&dir, &leaf);
                make_old(&dir, &parent);
                if !existed {
                    std::fs::remove_file(dir.path().join("blocks").join(parent.to_string()))
                        .unwrap();
                }
                let late = || {
                    s.put_node(over(leaf), Source::User).unwrap();
                };
                let mut between: [&dyn Fn(); 3] = [&|| {}, &|| {}, &|| {}];
                between[step] = &late;
                let report = steps(&s, &dir, between);
                assert!(s.has_block(&parent).unwrap(), "{existed} {step}");
                assert!(s.has_block(&leaf).unwrap(), "{existed} {step}");
                assert_eq!(report.pruned_total(), 0, "{existed} {step}");
            }
        }
    }

    /// CL07-R1, the last interval: a record written after the second look takes back
    /// everything it reaches, not only the block it links to directly.
    #[test]
    fn a_record_written_after_the_second_look_keeps_all_it_reaches() {
        let (dir, s) = store(5);
        let leaf = s.put_node(memory("leaf"), Source::User).unwrap();
        let middle = s.put_node(over(leaf), Source::User).unwrap();
        let stale = s.put_node(memory("stale"), Source::User).unwrap();
        for cid in [leaf, middle, stale] {
            make_old(&dir, &cid);
        }
        let top = std::cell::Cell::new(None);
        let late = || {
            let cid = s.put_node(over(middle), Source::User).unwrap();
            bind_unlocked(&dir, cid);
            top.set(Some(cid));
        };
        let report = steps(&s, &dir, [&|| {}, &|| {}, &late]);
        let file = |cid: &Cid| dir.path().join("blocks").join(cid.to_string());
        for cid in [top.get().unwrap(), middle, leaf] {
            assert!(file(&cid).exists(), "in use again, not merely set aside");
        }
        assert_eq!(
            report.pruned_orphans,
            vec![stale],
            "only what went is reported"
        );
        assert!(!s.has_block(&stale).unwrap());
        let ledger = s.tombstones().unwrap();
        assert!(ledger.get(&leaf).is_none() && ledger.get(&stale).is_some());
        assert_eq!(s.gc(&settling()).unwrap().pruned_total(), 0);
    }

    /// CL07-R1, the overlap: the deletion cannot fall inside a `put`, between the
    /// moment its block is written and the moment it claims what the block reaches.
    #[test]
    fn the_deletion_waits_for_a_put_that_is_under_way() {
        use std::sync::mpsc::sync_channel;
        for existed in [false, true] {
            let (dir, s) = store(5);
            let leaf = s.put_node(memory("leaf"), Source::User).unwrap();
            let parent = s.put_node(over(leaf), Source::User).unwrap();
            let blocks = LocalBlocks::new(dir.path().join("blocks"));
            let bytes = blocks.get(&parent).unwrap();
            make_old(&dir, &leaf);
            make_old(&dir, &parent);
            if !existed {
                std::fs::remove_file(blocks.root.join(parent.to_string())).unwrap();
            }
            let names = NameIndex::load(dir.path().join("names.json")).unwrap();
            let policy = settling();
            let mut ledger = s.tombstones().unwrap();
            let mut pass = Pass::choose(&blocks, &names, &policy).unwrap();
            pass.set_aside().unwrap();
            pass.spare().unwrap();

            let (written, is_written) = sync_channel(0);
            let (go_on, may_go_on) = sync_channel::<()>(0);
            let (deleted, is_deleted) = sync_channel(1);
            let (put, report) = std::thread::scope(|scope| {
                let (blocks, bytes) = (&blocks, &bytes);
                let writer = scope.spawn(move || {
                    blocks.put_then(bytes, || {
                        written.send(()).unwrap();
                        may_go_on.recv().unwrap();
                    })
                });
                is_written.recv().unwrap();
                let cleaner = scope.spawn(|| {
                    let report = pass.delete(&mut ledger, 5);
                    deleted.send(()).unwrap();
                    report
                });
                let early = is_deleted.recv_timeout(Duration::from_millis(500));
                let child_there = blocks.has(&leaf).unwrap();
                go_on.send(()).unwrap();
                assert!(
                    early.is_err(),
                    "the deletion ran inside the put ({existed})"
                );
                assert!(child_there, "the child went inside the put ({existed})");
                (writer.join().unwrap(), cleaner.join().unwrap())
            });
            assert_eq!(put.unwrap(), parent);
            bind_unlocked(&dir, parent);
            for cid in [parent, leaf] {
                assert!(blocks.root.join(cid.to_string()).exists(), "{existed}");
            }
            assert_eq!(report.unwrap().pruned_total(), 0, "{existed}");
            assert!(s.tombstones().unwrap().get(&leaf).is_none(), "{existed}");
        }
    }

    /// A `put` that begins while the pass deletes waits, and then finds the child
    /// gone before it writes: a link to an absent block, which stays allowed.
    #[test]
    fn a_put_that_begins_during_the_deletion_waits_for_it() {
        let (dir, s) = store(5);
        let blocks = LocalBlocks::new(dir.path().join("blocks"));
        let turn = blocks.turn(true).unwrap();
        let (done, is_done) = std::sync::mpsc::sync_channel(1);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let put = s.put_node(memory("late"), Source::User);
                done.send(put.is_ok()).unwrap();
            });
            let early = is_done.recv_timeout(Duration::from_millis(500));
            drop(turn);
            assert!(early.is_err(), "the put did not wait for the deletion");
            assert!(is_done.recv().unwrap());
        });
    }

    /// CL07-R2: whenever a block is put again during the pass, it stays.
    #[test]
    fn a_record_put_again_at_any_step_of_the_pass_stays() {
        for step in 0..3 {
            let (dir, s) = store(5);
            let cid = s.put_node(memory("again"), Source::User).unwrap();
            make_old(&dir, &cid);
            let late = || {
                s.put_node(memory("again"), Source::User).unwrap();
                bind_unlocked(&dir, cid);
            };
            let mut between: [&dyn Fn(); 3] = [&|| {}, &|| {}, &|| {}];
            between[step] = &late;
            steps(&s, &dir, between);
            assert!(s.has_block(&cid).unwrap(), "put again at step {step}");
            assert!(dir.path().join("blocks").join(cid.to_string()).exists());
            assert_eq!(s.gc(&settling()).unwrap().pruned_total(), 0);
        }
    }

    /// A program from before this change puts nothing new and renews nothing: it only
    /// names an old record, without a lock.
    #[test]
    fn an_old_record_named_during_the_pass_stays() {
        for step in [0, 1] {
            let (dir, s) = store(5);
            let leaf = s.put_node(memory("leaf"), Source::User).unwrap();
            let parent = s.put_node(over(leaf), Source::User).unwrap();
            make_old(&dir, &leaf);
            make_old(&dir, &parent);
            let late = || bind_unlocked(&dir, parent);
            let mut between: [&dyn Fn(); 3] = [&|| {}, &|| {}, &|| {}];
            between[step] = &late;
            assert_eq!(steps(&s, &dir, between).pruned_total(), 0);
            assert!(s.has_block(&parent).unwrap() && s.has_block(&leaf).unwrap());
        }
    }

    #[test]
    fn a_pass_that_is_cut_short_or_fails_loses_nothing() {
        let (dir, s) = store(5);
        let cid = s.put_node(memory("stale"), Source::User).unwrap();
        make_old(&dir, &cid);
        let file = dir.path().join("blocks").join(cid.to_string());
        let blocks = LocalBlocks::new(dir.path().join("blocks"));

        blocks.set_aside(&cid).unwrap();
        assert!(!file.exists());
        assert!(s.has_block(&cid).unwrap(), "still readable while set aside");
        assert_eq!(s.gc(&settling()).unwrap().pruned_total(), 0);
        assert!(file.exists(), "the next pass brings it back");

        make_old(&dir, &cid);
        let names = NameIndex::load(dir.path().join("names.json")).unwrap();
        let mut ledger = Tombstones::load(dir.path().join("none.json")).unwrap();
        // The ledger cannot be written, so nothing may be deleted.
        std::fs::create_dir(dir.path().join("none.json")).unwrap();
        assert!(collect(&blocks, &names, &mut ledger, &settling(), 5).is_err());
        assert!(file.exists(), "a pass that fails brings everything back");
    }

    fn memory(text: &str) -> Node {
        Node::Memory(Memory {
            text: text.into(),
            kind: MemoryKind::Project,
        })
    }

    /// Build a chain of N auto-checkpoints, each over its own conversation head
    /// chained to the prior one, rebinding `latest` each step — exactly what the
    /// session's auto-checkpoint observer produces. Returns CIDs newest-first.
    fn build_chain(store: &mut Store<LocalBlocks, FixedClock>, n: usize) -> Vec<Cid> {
        let mut checkpoints = Vec::new();
        let mut head: Option<Cid> = None;
        let mut last_checkpoint: Option<Cid> = None;
        for i in 0..n {
            let turn = store
                .put_node(memory(&format!("turn {i}")), Source::User)
                .unwrap();
            let convo = store
                .put_node(
                    Node::Conversation(Conversation {
                        turns: vec![turn],
                        parent: head,
                    }),
                    Source::System,
                )
                .unwrap();
            store.bind("conversation", convo).unwrap();
            head = Some(convo);
            let cp = store
                .put_node(
                    Node::Checkpoint(Checkpoint {
                        label: "auto".into(),
                        root: convo,
                        parent: last_checkpoint,
                    }),
                    Source::System,
                )
                .unwrap();
            store.bind("latest", cp).unwrap();
            last_checkpoint = Some(cp);
            checkpoints.push(cp);
        }
        checkpoints.reverse(); // newest first
        checkpoints
    }

    #[test]
    fn trims_old_checkpoints_keeping_newest_n_and_tombstones_them() {
        let (_d, mut s) = store(1000);
        let chain = build_chain(&mut s, 5); // newest first: [c0,c1,c2,c3,c4]

        let report = s.gc(&policy(2)).unwrap();

        // c2,c3,c4 trimmed; c0,c1 kept.
        assert_eq!(report.pruned_checkpoints.len(), 3);
        for trimmed in &chain[2..] {
            assert!(!s.has_block(trimmed).unwrap(), "old checkpoint deleted");
        }
        for kept in &chain[..2] {
            assert!(s.has_block(kept).unwrap(), "newest N checkpoints survive");
        }

        // The tombstone is a receipt pointing forward to the surviving tip (c1,
        // the oldest kept), with a time of death.
        let tombstones = s.tombstones().unwrap();
        let receipt = tombstones.get(&chain[4]).unwrap();
        assert_eq!(receipt.pruned_at, 1000);
        assert_eq!(receipt.superseded_by, Some(chain[1]));
        assert!(receipt.reason.contains("keep=2"));
    }

    #[test]
    fn trimming_preserves_conversation_history() {
        // Even after trimming old checkpoints, every conversation turn stays
        // reachable from `latest` (via the conversation parent chain) — so a
        // resume from the kept tip still sees full history.
        let (_d, mut s) = store(7);
        let chain = build_chain(&mut s, 4);
        s.gc(&policy(1)).unwrap();

        // The single kept checkpoint reaches every surviving block, with no
        // hole (the tombstoned parent frontier is tolerated, not an error).
        let reachable = s.reachable(&chain[0]).unwrap();
        // 1 checkpoint + 4 conversations + 4 turns = 9 present blocks.
        assert_eq!(reachable.len(), 9, "full conversation history retained");
    }

    #[test]
    fn gc_tolerates_non_node_blocks_like_hamt_internal_nodes() {
        // Regression: GC scanned EVERY on-disk block as a `Node` to find Decisions
        // and aborted (`dag-cbor version probe failed`) on the first that didn't
        // decode — HAMT internal nodes, blobs, index blocks, which every real store
        // has. A non-record can't be a Decision, so GC must skip it, not abort.
        let (dir, mut s) = store(5);
        let named = s.put_node(memory("kept by name"), Source::User).unwrap();
        s.bind("keep", named).unwrap();

        // Inject a raw, non-`Node` block into the same blocks dir — a stand-in for a
        // HAMT internal node: storable, content-addressed, but not a record.
        let raw_blocks = LocalBlocks::new(dir.path().join("blocks"));
        let raw = raw_blocks
            .put(b"not a node, just structural bytes")
            .unwrap();

        // GC completes (previously this returned Err and aborted), keeps the named
        // record, and sweeps the unreferenced non-Node block as an orphan.
        let report = s.gc(&policy(10)).unwrap();
        assert!(s.has_block(&named).unwrap(), "named record kept");
        assert!(!s.has_block(&raw).unwrap(), "non-Node orphan reclaimed");
        assert!(report.pruned_orphans.contains(&raw));
    }

    #[test]
    fn sweeps_orphans_but_keeps_named_and_decisions() {
        let (_d, mut s) = store(5);

        // An orphan: put but never bound, nothing links to it.
        let orphan = s.put_node(memory("abandoned"), Source::User).unwrap();
        // A named memory: bound, so kept.
        let named = s.put_node(memory("kept by name"), Source::User).unwrap();
        s.bind("current-project", named).unwrap();
        // A Decision: kept wherever it is, even unbound.
        let decision = s
            .put_node(
                Node::Decision(Decision {
                    question: "trim?".into(),
                    choice: "keep last N".into(),
                    rationale: "immutability".into(),
                }),
                Source::System,
            )
            .unwrap();

        let report = s.gc(&policy(10)).unwrap();

        assert!(!s.has_block(&orphan).unwrap(), "orphan swept");
        assert!(s.has_block(&named).unwrap(), "named block kept");
        assert!(s.has_block(&decision).unwrap(), "decision kept");
        assert_eq!(report.pruned_orphans, vec![orphan]);

        let receipt = s.tombstones().unwrap();
        let t = receipt.get(&orphan).unwrap();
        assert_eq!(t.reason, "orphan");
        assert_eq!(t.superseded_by, None);
    }

    #[test]
    fn failed_tombstone_write_does_not_delete_blocks() {
        let (dir, s) = store(5);
        let orphan = s.put_node(memory("abandoned"), Source::User).unwrap();
        let blocks = LocalBlocks::new(dir.path().join("blocks"));
        let names = NameIndex::load(dir.path().join("names.json")).unwrap();

        let blocker = dir.path().join("not-a-directory");
        let mut tombstones = Tombstones::load(blocker.join("tombstones.json")).unwrap();
        std::fs::write(&blocker, "x").unwrap();

        assert!(
            collect(&blocks, &names, &mut tombstones, &policy(10), 5).is_err(),
            "ledger write must fail before any block deletion"
        );
        assert!(
            s.has_block(&orphan).unwrap(),
            "GC must not delete without a durable tombstone receipt"
        );
    }

    #[test]
    fn keeps_everything_when_chain_is_within_budget() {
        let (_d, mut s) = store(0);
        let chain = build_chain(&mut s, 3);
        let report = s.gc(&policy(10)).unwrap();
        assert_eq!(report.pruned_checkpoints.len(), 0);
        for cp in &chain {
            assert!(s.has_block(cp).unwrap());
        }
    }

    #[test]
    fn gc_is_idempotent() {
        let (_d, mut s) = store(3);
        build_chain(&mut s, 5);
        let first = s.gc(&policy(2)).unwrap();
        assert!(first.pruned_total() > 0);
        let second = s.gc(&policy(2)).unwrap();
        assert_eq!(
            second.pruned_total(),
            0,
            "a second pass finds nothing new to prune"
        );
    }

    #[test]
    fn empty_store_is_a_noop() {
        let (_d, s) = store(0);
        let report = s.gc(&policy(10)).unwrap();
        assert_eq!(report.scanned, 0);
        assert_eq!(report.pruned_total(), 0);
    }

    /// A named binding pointing at an old checkpoint protects it from the trim.
    #[test]
    fn an_explicitly_named_old_checkpoint_survives_trimming() {
        let (_d, mut s) = store(9);
        let chain = build_chain(&mut s, 5);
        s.bind("milestone", chain[4]).unwrap(); // pin the oldest

        let report = s.gc(&policy(2)).unwrap();
        assert!(
            s.has_block(&chain[4]).unwrap(),
            "named old checkpoint is not trimmed"
        );
        assert!(!report.pruned_checkpoints.contains(&chain[4]));
    }
}
