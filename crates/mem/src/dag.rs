//! Graph traversal over the content-addressed DAG. `reachable_from` returns the
//! transitive closure of blocks a root depends on — used by sync (and GC later).
//!
//! It must follow BOTH structural links (typed fields like `Checkpoint.root`,
//! `Skill.supersedes`) AND associative `Record.edges`. We get that for free by
//! decoding to generic IPLD and collecting every `Ipld::Link`: both kinds
//! encode as DAG-CBOR tag-42 links, so there is no per-variant list to drift.

use crate::blockstore::Blockstore;
use crate::cid::Cid;
use ipld_core::ipld::Ipld;
use std::collections::{HashMap, HashSet};

/// Every CID link inside one block, structural or associative alike.
pub(crate) fn block_links<B: Blockstore + ?Sized>(
    store: &B,
    cid: &Cid,
) -> anyhow::Result<Vec<Cid>> {
    let bytes = store.get(cid)?;
    let ipld: Ipld = serde_ipld_dagcbor::from_slice(&bytes)
        .map_err(|e| anyhow::anyhow!("dag-cbor decode of {cid} failed: {e}"))?;
    let mut links = Vec::new();
    collect_links(&ipld, &mut links);
    Ok(links)
}

fn collect_links(ipld: &Ipld, out: &mut Vec<Cid>) {
    match ipld {
        Ipld::Link(cid) => out.push(*cid),
        Ipld::Map(m) => {
            for v in m.values() {
                collect_links(v, out);
            }
        }
        Ipld::List(l) => {
            for v in l {
                collect_links(v, out);
            }
        }
        _ => {}
    }
}

/// Every *present* block CID reachable from `root` (including `root`),
/// deduplicated.
///
/// A block GC pruned on purpose is a frontier, not corruption: when a link
/// resolves to a tombstoned (intentionally deleted) block, we print the receipt
/// and stop there, excluding it from the closure — so `share` ships exactly the
/// blocks that still exist instead of crashing on a deleted ancestor. A block
/// that is missing WITHOUT a tombstone is still a loud error: that would make
/// sync ship a broken DAG. Content addressing keeps the graph acyclic; the
/// `visited` set collapses diamonds and guards the walk regardless.
pub fn reachable_from<B: Blockstore + ?Sized>(store: &B, root: &Cid) -> anyhow::Result<Vec<Cid>> {
    let mut visited: HashSet<Cid> = HashSet::new();
    let mut order: Vec<Cid> = Vec::new();
    let mut stack = vec![*root];
    while let Some(cid) = stack.pop() {
        if !visited.insert(cid) {
            continue;
        }
        match block_links(store, &cid) {
            Ok(links) => {
                order.push(cid);
                for link in links {
                    if !visited.contains(&link) {
                        stack.push(link);
                    }
                }
            }
            // The block isn't readable. If GC pruned it, that's a receipt of
            // truth — trace it and treat it as a frontier. Otherwise it's a
            // genuine hole in the DAG: propagate the error.
            Err(e) => match store.tombstone(&cid) {
                Some(t) => crate::trace::pruned(&cid, &t),
                None => return Err(e),
            },
        }
    }
    crate::trace::walk("reachable(root)", order.len());
    Ok(order)
}

/// The union of [`reachable_from`] over many roots, reading each block once.
///
/// Walking each root on its own costs the SUM of the subgraphs, and the roots of
/// a real store overlap almost entirely (a checkpoint contains its ancestors).
/// The result is the same as that union, including this: a root whose walk meets
/// a missing, untombstoned block adds nothing of its own.
///
/// So the graph under all roots is read first and kept as numbers. Going back
/// along its links from the holes finds the roots that fail, and what the others
/// reach is the union. Reads and steps grow with blocks and links, not with roots.
///
/// `is_pruned` says whether a missing block was pruned on purpose. It is the
/// caller's, so a large tombstone ledger can be read once, not once per block.
pub fn reachable_union<B: Blockstore + ?Sized>(
    store: &B,
    roots: impl IntoIterator<Item = Cid>,
    is_pruned: impl Fn(&Cid) -> bool,
) -> HashSet<Cid> {
    // `blocks[n]` is block number n, `links[n]` the numbers it links to. A block is
    // numbered when first met, so the numbers without links yet are those to read.
    let mut blocks: Vec<Cid> = Vec::new();
    let mut numbers: HashMap<Cid, usize> = HashMap::new();
    let mut number = |blocks: &mut Vec<Cid>, cid: Cid| {
        *numbers.entry(cid).or_insert_with(|| {
            blocks.push(cid);
            blocks.len() - 1
        })
    };
    let roots: Vec<usize> = roots
        .into_iter()
        .map(|root| number(&mut blocks, root))
        .collect();
    let mut links: Vec<Vec<usize>> = Vec::new();
    let mut unread: HashSet<usize> = HashSet::new();
    let mut holes: Vec<usize> = Vec::new();
    while let Some(cid) = blocks.get(links.len()).copied() {
        let found = block_links(store, &cid).unwrap_or_else(|_| {
            unread.insert(links.len());
            if !is_pruned(&cid) {
                holes.push(links.len());
            }
            Vec::new()
        });
        links.push(
            found
                .into_iter()
                .map(|link| number(&mut blocks, link))
                .collect(),
        );
    }

    let broken = if holes.is_empty() {
        vec![false; links.len()]
    } else {
        let mut linked_from: Vec<Vec<usize>> = vec![Vec::new(); links.len()];
        for (from, to) in links.iter().enumerate() {
            for &to in to {
                linked_from[to].push(from);
            }
        }
        reached(holes, &linked_from)
    };
    let sound = roots.into_iter().filter(|&root| !broken[root]).collect();
    let reached = reached(sound, &links);
    blocks
        .into_iter()
        .enumerate()
        .filter(|(n, _)| reached[*n] && !unread.contains(n))
        .map(|(_, cid)| cid)
        .collect()
}

/// Which numbers can be reached from `from` along `links`, `from` included.
fn reached(from: Vec<usize>, links: &[Vec<usize>]) -> Vec<bool> {
    let mut reached = vec![false; links.len()];
    let mut stack = from;
    while let Some(n) = stack.pop() {
        if !std::mem::replace(&mut reached[n], true) {
            stack.extend(links[n].iter().filter(|&&to| !reached[to]));
        }
    }
    reached
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blockstore::LocalBlocks;
    use crate::node::{Checkpoint, Edge, EdgeRel, Memory, MemoryKind, Node, Record, Skill, Source};
    use std::collections::BTreeSet;
    use tempfile::TempDir;

    fn blocks() -> (TempDir, LocalBlocks) {
        let dir = TempDir::new().unwrap();
        let bs = LocalBlocks::new(dir.path().join("blocks"));
        (dir, bs)
    }

    fn mem(text: &str) -> Node {
        Node::Memory(Memory {
            text: text.into(),
            kind: MemoryKind::Project,
        })
    }

    /// Store a record built directly (so we can set source/edges) and return its CID.
    fn put(bs: &LocalBlocks, body: Node, source: Source, edges: Vec<Edge>) -> Cid {
        let rec = Record {
            schema_version: crate::node::CURRENT_SCHEMA_VERSION,
            created_at: 0,
            source,
            edges,
            body,
        };
        let bytes = crate::node::encode(&rec).unwrap();
        bs.put(&bytes).unwrap()
    }

    fn refs(to: Cid) -> Vec<Edge> {
        vec![Edge {
            rel: EdgeRel::References,
            to,
        }]
    }

    fn set(cids: Vec<Cid>) -> BTreeSet<Cid> {
        cids.into_iter().collect()
    }

    #[test]
    fn leaf_reaches_only_itself() {
        let (_d, bs) = blocks();
        let a = put(&bs, mem("a"), Source::User, vec![]);
        assert_eq!(reachable_from(&bs, &a).unwrap(), vec![a]);
    }

    #[test]
    fn follows_structural_links() {
        let (_d, bs) = blocks();
        let root = put(&bs, mem("root"), Source::User, vec![]);
        let cp = put(
            &bs,
            Node::Checkpoint(Checkpoint {
                label: "c".into(),
                root,
                parent: None,
            }),
            Source::System,
            vec![],
        );
        assert_eq!(set(reachable_from(&bs, &cp).unwrap()), set(vec![cp, root]));
    }

    #[test]
    fn follows_skill_supersedes_structural_link() {
        let (_d, bs) = blocks();
        let previous = put(
            &bs,
            Node::Skill(Skill {
                name: "review".into(),
                body: "old".into(),
                supersedes: None,
            }),
            Source::User,
            vec![],
        );
        let current = put(
            &bs,
            Node::Skill(Skill {
                name: "review".into(),
                body: "new".into(),
                supersedes: Some(previous),
            }),
            Source::User,
            vec![],
        );
        assert_eq!(
            set(reachable_from(&bs, &current).unwrap()),
            set(vec![current, previous])
        );
    }

    #[test]
    fn follows_associative_edges() {
        let (_d, bs) = blocks();
        let target = put(&bs, mem("target"), Source::User, vec![]);
        let src = put(
            &bs,
            mem("src"),
            Source::User,
            vec![Edge {
                rel: EdgeRel::Produced,
                to: target,
            }],
        );
        assert_eq!(
            set(reachable_from(&bs, &src).unwrap()),
            set(vec![src, target])
        );
    }

    #[test]
    fn follows_source_provenance_links() {
        let (_d, bs) = blocks();
        let origin = put(&bs, mem("origin"), Source::User, vec![]);
        let derived = put(
            &bs,
            mem("derived"),
            Source::Derived { from: vec![origin] },
            vec![],
        );
        assert_eq!(
            set(reachable_from(&bs, &derived).unwrap()),
            set(vec![derived, origin])
        );
    }

    #[test]
    fn diamond_is_deduplicated() {
        let (_d, bs) = blocks();
        let a = put(&bs, mem("a"), Source::User, vec![]);
        let b = put(&bs, mem("b"), Source::User, refs(a));
        let c = put(&bs, mem("c"), Source::User, refs(a));
        let d = put(
            &bs,
            mem("d"),
            Source::User,
            vec![
                Edge {
                    rel: EdgeRel::References,
                    to: b,
                },
                Edge {
                    rel: EdgeRel::References,
                    to: c,
                },
            ],
        );
        let reachable = reachable_from(&bs, &d).unwrap();
        assert_eq!(reachable.len(), 4, "A reached via two paths appears once");
        assert_eq!(set(reachable), set(vec![a, b, c, d]));
    }

    /// A store that counts its reads, so a test can tell one walk from many.
    struct Counting<'a>(&'a LocalBlocks, std::cell::Cell<usize>);
    impl Blockstore for Counting<'_> {
        fn put(&self, bytes: &[u8]) -> anyhow::Result<Cid> {
            self.0.put(bytes)
        }
        fn get(&self, cid: &Cid) -> anyhow::Result<Vec<u8>> {
            self.1.set(self.1.get() + 1);
            self.0.get(cid)
        }
        fn has(&self, cid: &Cid) -> anyhow::Result<bool> {
            self.0.has(cid)
        }
    }

    /// `len` records, each referring to the one before; `first` is what the oldest refers to.
    fn chain(bs: &LocalBlocks, label: &str, len: usize, first: Vec<Edge>) -> Vec<Cid> {
        let mut edges = first;
        (0..len)
            .map(|i| {
                let cid = put(
                    bs,
                    mem(&format!("{label}-{i}")),
                    Source::User,
                    std::mem::take(&mut edges),
                );
                edges = refs(cid);
                cid
            })
            .collect()
    }

    /// What the union must equal: every root walked on its own, failures left out.
    fn one_by_one(bs: &LocalBlocks, roots: &[Cid]) -> HashSet<Cid> {
        roots
            .iter()
            .filter_map(|root| reachable_from(bs, root).ok())
            .flatten()
            .collect()
    }

    #[test]
    fn union_reads_each_block_once() {
        let (_d, bs) = blocks();
        let roots = chain(&bs, "c", 40, vec![]);
        for order in [
            roots.clone(),
            roots.iter().rev().copied().collect::<Vec<_>>(),
        ] {
            let counting = Counting(&bs, std::cell::Cell::new(0));
            let union = reachable_union(&counting, order, |_| false);
            assert_eq!(union, one_by_one(&bs, &roots));
            assert_eq!(counting.1.get(), 40);
        }
    }

    #[test]
    fn union_drops_exactly_the_roots_that_reach_a_hole() {
        let (_d, bs) = blocks();
        let phantom = crate::cid::compute(b"unstored block");
        let good = chain(&bs, "good", 6, vec![]);
        let holed = chain(&bs, "holed", 30, refs(phantom));
        // Reaches both: sound blocks it shares with `good` must survive its failure.
        let both = put(
            &bs,
            mem("both"),
            Source::User,
            [refs(good[5]), refs(holed[29])].concat(),
        );
        let mut roots = vec![both, phantom];
        roots.extend(holed.iter().rev());
        roots.extend(&good);
        for order in [
            roots.clone(),
            roots.iter().rev().copied().collect::<Vec<_>>(),
        ] {
            let counting = Counting(&bs, std::cell::Cell::new(0));
            let union = reachable_union(&counting, order, |_| false);
            assert_eq!(union, one_by_one(&bs, &roots));
            assert_eq!(union, good.iter().copied().collect());
            // 37 records and the hole.
            assert_eq!(counting.1.get(), 38);
        }
    }

    #[test]
    fn union_reads_a_chain_shared_by_failing_roots_once() {
        let (_d, bs) = blocks();
        let phantom = crate::cid::compute(b"unstored block");
        let shared = chain(&bs, "shared", 25, vec![]);
        let failing = |i: usize, links: [Cid; 2]| {
            put(
                &bs,
                mem(&format!("failing-{i}")),
                Source::User,
                links.into_iter().flat_map(refs).collect(),
            )
        };
        // The chain is met before the hole in one half, after it in the other.
        let mut roots: Vec<Cid> = (0..50)
            .map(|i| match i % 2 {
                0 => failing(i, [phantom, shared[24]]),
                _ => failing(i, [shared[24], phantom]),
            })
            .collect();
        let counting = Counting(&bs, std::cell::Cell::new(0));
        let union = reachable_union(&counting, roots.clone(), |_| false);
        assert_eq!(union, HashSet::new());
        assert_eq!(counting.1.get(), 50 + 25 + 1);

        // One sound root into the chain: that much of it counts, and no more.
        roots.push(shared[9]);
        let counting = Counting(&bs, std::cell::Cell::new(0));
        let union = reachable_union(&counting, roots, |_| false);
        assert_eq!(union, shared[..10].iter().copied().collect());
        assert_eq!(counting.1.get(), 50 + 25 + 1);
    }

    /// A store in which some missing blocks were pruned on purpose.
    struct Pruned<'a>(&'a LocalBlocks, HashSet<Cid>);
    impl Blockstore for Pruned<'_> {
        fn put(&self, bytes: &[u8]) -> anyhow::Result<Cid> {
            self.0.put(bytes)
        }
        fn get(&self, cid: &Cid) -> anyhow::Result<Vec<u8>> {
            self.0.get(cid)
        }
        fn has(&self, cid: &Cid) -> anyhow::Result<bool> {
            self.0.has(cid)
        }
        fn tombstone(&self, cid: &Cid) -> Option<crate::tombstones::Tombstone> {
            self.1.contains(cid).then(|| crate::tombstones::Tombstone {
                pruned_at: 1,
                reason: "test".into(),
                superseded_by: None,
            })
        }
    }

    #[test]
    fn union_equals_one_walk_per_root_in_made_up_graphs() {
        let mut seed = 7_u64;
        let mut below = |n: usize| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) as usize % n
        };
        let (mut empty, mut partial) = (0, 0);
        for graph in 0..60 {
            let (_d, bs) = blocks();
            let gone = crate::cid::compute(b"pruned block");
            let mut nodes = vec![crate::cid::compute(b"unstored block"), gone];
            let store = Pruned(&bs, HashSet::from([gone]));
            for i in 0..25 {
                let edges = (0..below(4))
                    .flat_map(|_| refs(nodes[below(nodes.len())]))
                    .collect();
                nodes.push(put(&bs, mem(&format!("{graph}-{i}")), Source::User, edges));
            }
            for _ in 0..10 {
                let roots: Vec<Cid> = (0..=below(12)).map(|_| nodes[below(nodes.len())]).collect();
                let union = reachable_union(&store, roots.clone(), |cid| *cid == gone);
                let expected: HashSet<Cid> = roots
                    .iter()
                    .filter_map(|root| reachable_from(&store, root).ok())
                    .flatten()
                    .collect();
                assert_eq!(union, expected, "graph {graph}");
                let failed = roots.iter().any(|r| reachable_from(&store, r).is_err());
                empty += usize::from(union.is_empty());
                partial += usize::from(failed && !union.is_empty());
            }
        }
        // The graphs must hold what they are for.
        assert!(
            empty > 20 && partial > 100,
            "{empty} empty, {partial} partial"
        );
    }

    #[test]
    fn union_stops_at_a_pruned_block_and_asks_about_it_once() {
        let (_d, bs) = blocks();
        let gone = crate::cid::compute(b"pruned block");
        let roots = chain(&bs, "c", 5, refs(gone));
        let asked = std::cell::Cell::new(0);
        let mut all = roots.clone();
        all.push(gone);
        let union = reachable_union(&bs, all, |cid| {
            asked.set(asked.get() + 1);
            *cid == gone
        });
        assert_eq!(union, roots.into_iter().collect());
        assert_eq!(asked.get(), 1);
    }

    #[test]
    fn missing_root_errors() {
        let (_d, bs) = blocks();
        let missing = crate::cid::compute(b"never stored");
        assert!(reachable_from(&bs, &missing).is_err());
    }

    #[test]
    fn missing_linked_block_errors() {
        // Root is present but links to a block that was never stored: a loud
        // error, not a silently truncated closure.
        let (_d, bs) = blocks();
        let phantom = crate::cid::compute(b"unstored block");
        let src = put(&bs, mem("src"), Source::User, refs(phantom));
        assert!(reachable_from(&bs, &src).is_err());
    }
}
