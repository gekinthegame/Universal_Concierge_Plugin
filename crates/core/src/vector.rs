//! turbovec-backed compressed vector store (Phase 3).
//!
//! Wraps turbovec's `IdMapIndex` so the rest of the code works in terms of CIDs, not
//! turbovec's `u64` slot ids. **This is the only module that touches the turbovec API**, so
//! the dependency — and its BLAS linkage (Accelerate on macOS, OpenBLAS on Linux) — is
//! isolated here. Vectors are stored compressed (4-bit TurboQuant), ~16× smaller than `f32`.
//!
//! The store is a derived, rebuildable artifact: the content-addressed blocks remain the
//! single source of truth, so a missing/corrupt index just triggers a rebuild.

use std::collections::HashMap;
use std::path::Path;

use turbovec::IdMapIndex;

use crate::error::{Error, Result};

/// Quantization bit width. 4-bit at d≈384 (bge-small) per `sqlite_indexing_plan.md`; validate
/// recall before considering 2-bit.
pub const VECTOR_BIT_WIDTH: usize = 4;

/// A CID-keyed view over a turbovec `IdMapIndex`.
pub struct VectorStore {
    index: IdMapIndex,
    cid_to_id: HashMap<String, u64>,
    id_to_cid: HashMap<u64, String>,
    /// Monotonic id allocator. Ids are ephemeral (the store is rebuildable), so a simple
    /// counter is enough; `remove` frees the slot but we never reuse the id.
    next_id: u64,
}

impl VectorStore {
    /// A new, empty store. Dimensionality is locked on the first `add` (lazy), so this works
    /// for any embedder (384-dim bge, or otherwise) without hard-coding the dimension.
    pub fn new() -> Result<Self> {
        Ok(Self {
            index: IdMapIndex::new_lazy(VECTOR_BIT_WIDTH)
                .map_err(|error| Error::Io(format!("vector index: init: {error}")))?,
            cid_to_id: HashMap::new(),
            id_to_cid: HashMap::new(),
            next_id: 0,
        })
    }

    pub fn len(&self) -> usize {
        self.cid_to_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cid_to_id.is_empty()
    }

    pub fn contains(&self, cid: &str) -> bool {
        self.cid_to_id.contains_key(cid)
    }

    /// The current turbovec id a CID maps to. This id is **ephemeral** — it is reassigned on
    /// rebuild/replace — so the live mapping lives here + in the `.tvmap.json` sidecar, not in
    /// `block_index.vec_id` (which would drift). Returns `None` for an unknown CID.
    pub fn id_of(&self, cid: &str) -> Option<u64> {
        self.cid_to_id.get(cid).copied()
    }

    /// Add or replace a CID's vector. Returns the turbovec id now assigned to it.
    ///
    /// Failure-atomic: the new vector is added **first**, and any prior vector for this CID is
    /// dropped only once that succeeds — so a failed re-embed (e.g. a dimension mismatch)
    /// leaves the existing vector intact rather than silently losing it.
    pub fn add(&mut self, cid: &str, vector: &[f32]) -> Result<u64> {
        let id = self.next_id;
        // `add_with_ids_2d` (not `add_with_ids`) so the dim is set on the first add of a lazy
        // index rather than panicking; subsequent adds must match that dim. If this errors we
        // return before mutating any mapping, so the store is unchanged.
        self.index
            .add_with_ids_2d(vector, vector.len(), &[id])
            .map_err(|error| Error::Io(format!("vector index: add {cid}: {error}")))?;
        self.next_id = self.next_id.wrapping_add(1);
        // Point the CID at the new id; if it was already mapped, evict the old vector now.
        if let Some(old) = self.cid_to_id.insert(cid.to_string(), id) {
            self.index.remove(old);
            self.id_to_cid.remove(&old);
        }
        self.id_to_cid.insert(id, cid.to_string());
        Ok(id)
    }

    /// Top-`k` `(cid, score)` for one query vector, highest score first. With `allow`, the
    /// search is restricted to those CIDs. `turbovec::search_with_allowlist` **panics** on an
    /// empty allowlist or an id not in the index, so we filter the allowlist to present ids
    /// and return no hits (never panic) when nothing remains.
    pub fn search(&self, query: &[f32], k: usize, allow: Option<&[String]>) -> Vec<(String, f32)> {
        if self.index.is_empty() || k == 0 {
            return Vec::new();
        }
        let (scores, ids) = match allow {
            Some(cids) => {
                let allow_ids: Vec<u64> = cids
                    .iter()
                    .filter_map(|cid| self.cid_to_id.get(cid).copied())
                    .filter(|id| self.index.contains(*id))
                    .collect();
                if allow_ids.is_empty() {
                    return Vec::new();
                }
                self.index.search_with_allowlist(query, k, Some(&allow_ids))
            }
            None => self.index.search(query, k),
        };
        ids.into_iter()
            .zip(scores)
            .filter_map(|(id, score)| self.id_to_cid.get(&id).map(|cid| (cid.clone(), score)))
            .collect()
    }

    /// Persist the index + a cid↔id sidecar beside `base`: `base.tvim` (turbovec) and
    /// `base.tvmap.json` (the id mapping). Both are needed to reload.
    ///
    /// Each file is written to a `.tmp`, synced to the disk and renamed into place, and
    /// both temps are written before either rename — so a crash never leaves a
    /// half-written file. A crash between the two renames leaves an index and a mapping
    /// of different saves. The mapping therefore names the index it was saved with, by
    /// the SHA-256 of that file's bytes; `load` refuses any other index beside it, and
    /// the caller rebuilds from the canonical blocks.
    pub fn save(&self, base: &Path) -> Result<()> {
        let tvim = base.with_extension("tvim");
        let tvim_tmp = base.with_extension("tvim.tmp");
        let map = base.with_extension("tvmap.json");
        let map_tmp = base.with_extension("tvmap.json.tmp");

        self.index
            .write(&tvim_tmp)
            .map_err(|error| Error::Io(format!("vector index: write: {error}")))?;
        let pairs: Vec<(u64, &String)> =
            self.id_to_cid.iter().map(|(id, cid)| (*id, cid)).collect();
        let digest = file_digest(&tvim_tmp)
            .map_err(|error| Error::Io(format!("vector index: read back: {error}")))?;
        let sidecar = serde_json::json!({
            "next_id": self.next_id,
            "ids": pairs,
            INDEX_DIGEST: digest,
        });
        let bytes = serde_json::to_vec(&sidecar)
            .map_err(|error| Error::Io(format!("vector index: sidecar: {error}")))?;
        std::fs::write(&map_tmp, bytes)
            .map_err(|error| Error::Io(format!("vector index: write sidecar: {error}")))?;
        for written in [&tvim_tmp, &map_tmp] {
            sync_to_disk(written)
                .map_err(|error| Error::Io(format!("vector index: sync: {error}")))?;
        }

        std::fs::rename(&tvim_tmp, &tvim)
            .map_err(|error| Error::Io(format!("vector index: commit index: {error}")))?;
        std::fs::rename(&map_tmp, &map)
            .map_err(|error| Error::Io(format!("vector index: commit sidecar: {error}")))
    }

    /// Load a persisted store, or `None` if either file is absent or invalid, or the two
    /// are not of the same save (the caller then rebuilds from the canonical blocks).
    ///
    /// A mapping written before the digest was added names no index, and nothing in it
    /// can show that the index beside it is the one it was saved with: two saves can
    /// agree in every count and id and still hold each other's vectors. It is refused
    /// like any other pair that cannot be shown whole, and the index is built again.
    pub fn load(base: &Path) -> Option<Self> {
        let tvim = base.with_extension("tvim");
        let bytes = std::fs::read(base.with_extension("tvmap.json")).ok()?;
        let sidecar: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        if sidecar.get(INDEX_DIGEST)?.as_str()? != file_digest(&tvim).ok()? {
            return None;
        }
        let index = IdMapIndex::load(&tvim).ok()?;
        let next_id = sidecar.get("next_id").and_then(serde_json::Value::as_u64)?;
        let pairs = sidecar.get("ids").and_then(serde_json::Value::as_array)?;
        let mut cid_to_id = HashMap::with_capacity(pairs.len());
        let mut id_to_cid = HashMap::with_capacity(pairs.len());
        for pair in pairs {
            let arr = pair.as_array()?;
            let id = arr.first()?.as_u64()?;
            let cid = arr.get(1)?.as_str()?.to_string();
            cid_to_id.insert(cid.clone(), id);
            id_to_cid.insert(id, cid);
        }
        // Checked as well as the digest: one vector for each record, each under the
        // id the mapping gives it, and no id at or past the next one to be handed out.
        let counts_agree = index.len() == cid_to_id.len() && cid_to_id.len() == id_to_cid.len();
        let ids_agree = id_to_cid
            .keys()
            .all(|id| *id < next_id && index.contains(*id));
        if !counts_agree || !ids_agree {
            return None;
        }
        Some(Self {
            index,
            cid_to_id,
            id_to_cid,
            next_id,
        })
    }
}

/// The field of the mapping file that names the index file it was saved with.
const INDEX_DIGEST: &str = "index_sha256";

/// The SHA-256 of a file's bytes, in hex.
fn file_digest(path: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    let bytes = std::fs::read(path)?;
    Ok(Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Make a file that was just written last through a loss of power, so that the rename
/// which follows never puts a name on bytes that are not on the disk yet.
pub(crate) fn sync_to_disk(path: &Path) -> std::io::Result<()> {
    std::fs::File::open(path)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_store_loads_and_a_pair_of_two_saves_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let (older, newer) = (dir.path().join("older"), dir.path().join("newer"));
        let mut store = VectorStore::new().unwrap();
        store.add("one", &unit(1)).unwrap();
        store.add("two", &unit(2)).unwrap();
        store.add("one", &unit(3)).unwrap();
        store.save(&older).unwrap();
        let loaded = VectorStore::load(&older).expect("a whole save loads");
        assert_eq!(loaded.len(), 2, "a vector replaced is still one vector");
        for left in ["tvim.tmp", "tvmap.json.tmp"] {
            assert!(
                !older.with_extension(left).exists(),
                "{left} is left behind"
            );
        }

        store.add("three", &unit(4)).unwrap();
        store.save(&newer).unwrap();
        // What a stop between the two renames leaves: the newer index, the older mapping.
        std::fs::copy(newer.with_extension("tvim"), older.with_extension("tvim")).unwrap();
        assert!(
            VectorStore::load(&older).is_none(),
            "newer index, older map"
        );
        forget_the_digest(&older);
        assert!(VectorStore::load(&older).is_none(), "by the counts alone");
        std::fs::copy(
            newer.with_extension("tvmap.json"),
            older.with_extension("tvmap.json"),
        )
        .unwrap();
        assert_eq!(VectorStore::load(&older).unwrap().len(), 3, "the same save");
    }

    /// Put the newer save's index beside the older save's mapping: what a stop between
    /// the two renames leaves.
    fn newer_index_beside_older_map(older: &Path, newer: &Path) {
        std::fs::copy(newer.with_extension("tvim"), older.with_extension("tvim")).unwrap();
    }

    /// Take the name of its index out of a mapping, as one saved before CL-08 is.
    fn forget_the_digest(base: &Path) {
        let path = base.with_extension("tvmap.json");
        let mut map: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(map.as_object_mut().unwrap().remove(INDEX_DIGEST).is_some());
        std::fs::write(&path, serde_json::to_vec(&map).unwrap()).unwrap();
    }

    /// Found by Codex (CL08-B1): a vector replaced between two saves keeps the count
    /// and changes the id it is stored under.
    #[test]
    fn a_pair_of_two_saves_with_the_same_count_does_not_load() {
        let dir = tempfile::tempdir().unwrap();
        let (older, newer) = (dir.path().join("older"), dir.path().join("newer"));
        let mut store = VectorStore::new().unwrap();
        store.add("one", &unit(1)).unwrap();
        store.add("two", &unit(2)).unwrap();
        store.save(&older).unwrap();
        store.add("one", &unit(3)).unwrap();
        store.save(&newer).unwrap();
        newer_index_beside_older_map(&older, &newer);
        assert!(VectorStore::load(&older).is_none(), "with the digest");
        // The ids alone give this pair away, so a mapping with no digest is refused too.
        forget_the_digest(&older);
        assert!(VectorStore::load(&older).is_none(), "without the digest");
    }

    /// Found by Codex (CL08-B1): the same records added in another order have the same
    /// count and the same ids, and each id holds the other record's vector.
    #[test]
    fn a_pair_of_two_saves_with_the_same_ids_does_not_load() {
        let dir = tempfile::tempdir().unwrap();
        let (older, newer) = (dir.path().join("older"), dir.path().join("newer"));
        let mut first = VectorStore::new().unwrap();
        first.add("one", &unit(1)).unwrap();
        first.add("two", &unit(2)).unwrap();
        first.save(&older).unwrap();
        let mut second = VectorStore::new().unwrap();
        second.add("two", &unit(2)).unwrap();
        second.add("one", &unit(1)).unwrap();
        second.save(&newer).unwrap();
        for whole in [&older, &newer] {
            let loaded = VectorStore::load(whole).expect("a whole save loads");
            assert_eq!(loaded.search(&unit(1), 1, None)[0].0, "one");
        }
        newer_index_beside_older_map(&older, &newer);
        assert!(VectorStore::load(&older).is_none());
    }

    /// Found by Codex (CL08-B1, second review): a mapping with no digest was taken on
    /// its counts and ids, which two saves of the same records in another order share.
    /// It answered a search with the other record, and the next save named that pair.
    #[test]
    fn a_save_from_before_the_digest_does_not_load() {
        let dir = tempfile::tempdir().unwrap();
        let (older, newer) = (dir.path().join("older"), dir.path().join("newer"));
        let mut first = VectorStore::new().unwrap();
        first.add("one", &unit(1)).unwrap();
        first.add("two", &unit(2)).unwrap();
        first.save(&older).unwrap();
        let mut second = VectorStore::new().unwrap();
        second.add("two", &unit(2)).unwrap();
        second.add("one", &unit(1)).unwrap();
        second.save(&newer).unwrap();

        forget_the_digest(&older);
        assert!(VectorStore::load(&older).is_none(), "its own index");
        newer_index_beside_older_map(&older, &newer);
        assert!(VectorStore::load(&older).is_none(), "another save's index");
        let map = std::fs::read_to_string(older.with_extension("tvmap.json")).unwrap();
        assert!(!map.contains(INDEX_DIGEST), "a refusal writes nothing");
    }

    #[test]
    fn a_mapping_that_hands_out_an_id_already_used_does_not_load() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("vectors");
        let mut store = VectorStore::new().unwrap();
        store.add("one", &unit(1)).unwrap();
        store.add("two", &unit(2)).unwrap();
        store.save(&base).unwrap();
        let path = base.with_extension("tvmap.json");
        let map = std::fs::read_to_string(&path).unwrap();
        assert!(map.contains(r#""next_id":2"#), "{map}");
        std::fs::write(&path, map.replace(r#""next_id":2"#, r#""next_id":1"#)).unwrap();
        assert!(VectorStore::load(&base).is_none());
    }

    /// The digest names the index file and says nothing of the mapping's own lines.
    #[test]
    fn a_mapping_with_a_record_taken_out_does_not_load() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("vectors");
        let mut store = VectorStore::new().unwrap();
        store.add("one", &unit(1)).unwrap();
        store.add("two", &unit(2)).unwrap();
        store.save(&base).unwrap();
        let path = base.with_extension("tvmap.json");
        let mut map: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        map["ids"].as_array_mut().unwrap().pop().unwrap();
        std::fs::write(&path, serde_json::to_vec(&map).unwrap()).unwrap();
        assert!(VectorStore::load(&base).is_none());
    }

    /// A unit-ish vector at the real embedding dimension (so we exercise turbovec at d=384,
    /// not a degenerate tiny dim): all zeros except one hot coordinate.
    fn unit(hot: usize) -> Vec<f32> {
        (0..384).map(|i| if i == hot { 1.0 } else { 0.0 }).collect()
    }

    #[test]
    fn add_search_allowlist_and_replace() {
        let mut store = VectorStore::new().unwrap();
        store.add("a", &unit(0)).unwrap();
        store.add("b", &unit(1)).unwrap();
        store.add("c", &unit(2)).unwrap();
        assert_eq!(store.len(), 3);
        assert!(store.contains("a"));

        // Unrestricted search returns k hits.
        assert_eq!(store.search(&unit(0), 2, None).len(), 2);

        // Allowlist restricts to the allowed CID(s).
        let only_b = store.search(&unit(0), 5, Some(&["b".to_string()]));
        assert_eq!(only_b.len(), 1);
        assert_eq!(only_b[0].0, "b");

        // An allowlist with no present ids yields no hits (and must not panic).
        assert!(store
            .search(&unit(0), 5, Some(&["nope".to_string()]))
            .is_empty());

        // Replace updates in place (same count, new id).
        let id_before = store.id_of("a").unwrap();
        store.add("a", &unit(3)).unwrap();
        assert_eq!(store.len(), 3);
        assert_ne!(store.id_of("a").unwrap(), id_before);
    }

    #[test]
    fn failed_replace_leaves_the_existing_vector_intact() {
        let mut store = VectorStore::new().unwrap();
        store.add("a", &unit(0)).unwrap();
        let id_before = store.id_of("a").unwrap();

        // A wrong-dimension re-add must error and must NOT drop the existing vector.
        let wrong_dim = vec![1.0f32; 100];
        assert!(store.add("a", &wrong_dim).is_err());
        assert_eq!(store.len(), 1);
        assert_eq!(store.id_of("a"), Some(id_before), "id must be unchanged");
        assert_eq!(
            store.search(&unit(0), 1, None).len(),
            1,
            "vector still searchable"
        );
    }

    #[test]
    fn save_leaves_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("vectors");
        let mut store = VectorStore::new().unwrap();
        store.add("a", &unit(0)).unwrap();
        store.save(&base).unwrap();
        assert!(base.with_extension("tvim").exists());
        assert!(base.with_extension("tvmap.json").exists());
        assert!(
            !base.with_extension("tvim.tmp").exists(),
            "temp left behind"
        );
        assert!(
            !base.with_extension("tvmap.json.tmp").exists(),
            "temp left behind"
        );
    }

    #[test]
    fn save_and_load_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("vectors");
        let mut store = VectorStore::new().unwrap();
        store.add("a", &unit(0)).unwrap();
        store.add("b", &unit(1)).unwrap();
        store.save(&base).unwrap();

        let loaded = VectorStore::load(&base).unwrap();
        assert_eq!(loaded.len(), 2);
        assert!(loaded.contains("a") && loaded.contains("b"));
        assert_eq!(loaded.search(&unit(0), 1, None).len(), 1);
    }
}
