//! Reading a room without reading every message from the disk every time.
//!
//! A window asks for its room every two seconds, and each answer used to open the
//! store three times for every message the room has ever held. What is remembered
//! here is only what cannot change: a message's envelope and whether its signature is
//! good, under the id of its block. A block's id is the hash of its bytes, so while a
//! file is there under that id the remembered envelope is the one in it.
//!
//! Everything that can change is looked at again on every read: which message is the
//! newest, which block each link leads to, whether each block is still there, and who
//! is muted. So a message that was deleted goes, one that arrived late comes, and a
//! room started again under the same name holds none of the earlier room's messages.
//!
//! Not looked at again: the bytes of a block that is still there. A block damaged in
//! place after it was read keeps being shown as it was read, until the program ends.

use super::*;

/// A room message as it was read.
#[derive(Debug)]
pub(super) struct Kept {
    env: MessageEnvelope,
    /// Its signature is its author's. One that is not is walked through and not shown.
    shown: bool,
}

/// For each room, the messages the last read of it reached, by block id.
pub(super) type RoomWalks = Arc<Mutex<HashMap<String, HashMap<String, Arc<Kept>>>>>;

#[cfg(test)]
thread_local! {
    /// How many messages this thread has read from the disk.
    pub(super) static READ_ANEW: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl MemCli {
    fn room_walk_kept(&self, room: &str) -> HashMap<String, Arc<Kept>> {
        let walks = self.room_walks.lock().unwrap_or_else(|p| p.into_inner());
        walks.get(room).cloned().unwrap_or_default()
    }

    /// A room that is gone keeps nothing.
    pub(super) fn forget_room_walk(&self, room: &str) {
        let mut walks = self.room_walks.lock().unwrap_or_else(|p| p.into_inner());
        walks.remove(room);
    }

    /// The message in this block: the remembered one while a file is there under its
    /// id, else read now. `None` when it is not there or is not a message.
    fn kept_message(
        &self,
        blocks: &mem::blockstore::LocalBlocks,
        kept: &HashMap<String, Arc<Kept>>,
        cid: &Cid,
    ) -> Option<Arc<Kept>> {
        let block: mem::cid::Cid = cid.0.parse().ok()?;
        if !blocks.is_kept(&block) {
            return None;
        }
        if let Some(known) = kept.get(&cid.0) {
            return Some(Arc::clone(known));
        }
        #[cfg(test)]
        READ_ANEW.with(|count| count.set(count.get() + 1));
        let env = self.read_message_link(cid).ok()?;
        let shown =
            crate::identity::verify(&AgentId(env.key.clone()), &env.signing_bytes(), &env.sig)
                .unwrap_or(false);
        Some(Arc::new(Kept { env, shown }))
    }

    /// Every message that can be reached from `head` and whose signature is good, in
    /// no order. The names are read once for the whole walk, after `head` was
    /// resolved, so each link leads where it leads now.
    pub(super) fn walk_room(&self, room: &str, head: &Cid) -> Result<Vec<(Cid, MessageEnvelope)>> {
        let kept = self.room_walk_kept(room);
        let blocks = self.blockstore()?;
        let by_index = self.uses_sqlite_index();
        let store = self.open_store()?;
        let block_of = |entry: &str| -> Cid {
            let name = message_id_name(entry);
            let found = if by_index {
                self.resolve_fresh(&name).ok()
            } else {
                store.resolve(&name).ok().map(|cid| Cid(cid.to_string()))
            };
            // A link that is no known message id is taken as a block id.
            found.unwrap_or_else(|| Cid(entry.to_string()))
        };
        let mut reached: HashMap<String, Arc<Kept>> = HashMap::new();
        let mut visited: BTreeSet<Cid> = BTreeSet::new();
        let mut out = Vec::new();
        let mut stack = vec![head.clone()];
        while let Some(cid) = stack.pop() {
            if !visited.insert(cid.clone()) {
                continue;
            }
            // Not there, or not a message: nothing to show and nothing to walk.
            let Some(message) = self.kept_message(&blocks, &kept, &cid) else {
                continue;
            };
            stack.extend(message.env.next.iter().map(|entry| block_of(entry)));
            if message.shown {
                out.push((cid.clone(), message.env.clone()));
            }
            reached.insert(cid.0, message);
        }
        let mut walks = self.room_walks.lock().unwrap_or_else(|p| p.into_inner());
        walks.insert(room.to_string(), reached);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::PAYLOAD_VERSION;

    const ROOM: &str = "coord/test-project";

    fn store() -> (tempfile::TempDir, MemCli) {
        let dir = tempfile::tempdir().unwrap();
        let mem = MemCli::new(dir.path());
        (dir, mem)
    }

    fn post(mem: &MemCli, room: &str, body: &str) -> Cid {
        let message = AgentMessage {
            v: PAYLOAD_VERSION,
            from: "builder-1".to_string(),
            to: vec!["*".to_string()],
            kind: "note".to_string(),
            reply_to: None,
            body: body.to_string(),
        };
        mem.coord_send(room, &message).unwrap()
    }

    fn fill(mem: &MemCli, count: usize) -> Vec<Cid> {
        (1..=count)
            .map(|n| post(mem, ROOM, &format!("TEST {n}")))
            .collect()
    }

    fn text(thread: Vec<(Cid, MessageEnvelope)>) -> Vec<(String, String)> {
        thread
            .into_iter()
            .map(|(cid, env)| (cid.0, serde_json::to_string(&env).unwrap()))
            .collect()
    }

    /// The room as the remembering walk gives it, which must be the room as a
    /// handle that remembers nothing reads it; and how many messages it read anew.
    fn read(mem: &MemCli) -> (Vec<String>, usize) {
        let before = READ_ANEW.with(|count| count.get());
        let thread = text(mem.room_thread(ROOM).unwrap());
        let anew = READ_ANEW.with(|count| count.get()) - before;
        let plain = text(mem.room_thread_read_anew(ROOM).unwrap());
        assert_eq!(thread, plain, "the same room as one read from the disk");
        (thread.into_iter().map(|(cid, _)| cid).collect(), anew)
    }

    fn ids(cids: &[Cid]) -> Vec<String> {
        cids.iter().map(|cid| cid.0.clone()).collect()
    }

    fn block_path(mem: &MemCli, cid: &Cid) -> PathBuf {
        mem.store_dir().unwrap().join("blocks").join(&cid.0)
    }

    /// Not a check: prints what reading a long room costs, each way. Run it with
    /// `cargo test -p concierge-core --lib a_long_room -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement, and slow"]
    fn a_long_room_read_both_ways() {
        let (_dir, mem) = store();
        fill(&mem, 1500);
        // The live store holds some 7,500 names; every name makes opening it dearer.
        let first = mem.room_thread(ROOM).unwrap()[0].0.clone();
        for n in 0..4500 {
            mem.bind(&format!("other-name-{n}"), &first).unwrap();
        }
        let timed = |what: &str, read: &dyn Fn() -> usize| {
            let start = Instant::now();
            let count = read();
            println!("{what}: {count} messages in {:?}", start.elapsed());
        };
        timed("from the disk", &|| {
            mem.room_thread_read_anew(ROOM).unwrap().len()
        });
        let other = mem.clone();
        other.forget_room_walk(ROOM);
        timed("first remembering read", &|| {
            other.room_thread(ROOM).unwrap().len()
        });
        timed("second remembering read", &|| {
            other.room_thread(ROOM).unwrap().len()
        });
        timed("as the window asks", &|| {
            mem.coord_room_status(ROOM).unwrap().0.len()
        });
    }

    #[test]
    fn a_room_read_again_is_not_read_from_the_disk_again() {
        let (_dir, mem) = store();
        let sent = fill(&mem, 5);
        assert_eq!(read(&mem), (ids(&sent), 5), "the first read reads them all");
        assert_eq!(read(&mem), (ids(&sent), 0), "the second reads none");
        assert_eq!(read(&mem.clone()), (ids(&sent), 0), "nor does a clone");
    }

    #[test]
    fn only_a_new_message_is_read_and_another_program_s_post_is_seen() {
        let (dir, mem) = store();
        let mut sent = fill(&mem, 3);
        read(&mem);
        // Another handle on the same store is what another program is.
        let other = MemCli::new(dir.path());
        sent.push(post(&other, ROOM, "TEST from another program"));
        assert_eq!(read(&mem), (ids(&sent), 1));
        sent.push(post(&mem, ROOM, "TEST 5"));
        assert_eq!(read(&mem), (ids(&sent), 1));
        assert_eq!(read(&other), (ids(&sent), 5), "each program reads once");
    }

    #[test]
    fn a_message_whose_block_is_gone_goes_with_all_that_only_it_led_to() {
        let (_dir, mem) = store();
        let sent = fill(&mem, 5);
        read(&mem);
        let (path, away) = (block_path(&mem, &sent[2]), block_path(&mem, &sent[0]));
        let away = away.with_file_name("away");
        std::fs::rename(&path, &away).unwrap();
        assert_eq!(
            read(&mem),
            (ids(&sent[3..]), 0),
            "3 is gone, and so 1 and 2"
        );
        std::fs::rename(&away, &path).unwrap();
        assert_eq!(read(&mem), (ids(&sent), 3), "back, and read from the disk");
    }

    #[test]
    fn a_room_started_again_holds_none_of_the_earlier_room_s_messages() {
        let (_dir, mem) = store();
        fill(&mem, 4);
        read(&mem);
        {
            let _held = crate::store_lock::name_write(&mem.store_dir().unwrap()).unwrap();
            assert!(mem.unbind_locked(&room_latest_name(ROOM)).unwrap());
        }
        assert_eq!(read(&mem), (vec![], 0), "a room with no newest message");
        let again = vec![post(&mem, ROOM, "TEST first of the new room")];
        assert_eq!(read(&mem), (ids(&again), 1));
    }

    #[test]
    fn a_link_that_leads_to_another_block_now_is_followed_there() {
        let (_dir, mem) = store();
        let sent = fill(&mem, 3);
        read(&mem);
        // The second message's id now names the first message's block.
        let id = message_id_name(&mem.read_message(&sent[1]).unwrap().sig);
        mem.bind(&id, &sent[0]).unwrap();
        assert_eq!(read(&mem).0, ids(&[sent[0].clone(), sent[2].clone()]));
        mem.bind(&id, &sent[1]).unwrap();
        assert_eq!(read(&mem), (ids(&sent), 1), "and back");
    }

    #[test]
    fn a_message_that_was_missing_and_arrives_is_shown() {
        let (_dir, mem) = store();
        let sent = fill(&mem, 3);
        let (path, away) = (block_path(&mem, &sent[0]), block_path(&mem, &sent[1]));
        let away = away.with_file_name("away");
        std::fs::rename(&path, &away).unwrap();
        assert_eq!(
            read(&mem),
            (ids(&sent[1..]), 2),
            "the first is not here yet"
        );
        std::fs::rename(&away, &path).unwrap();
        assert_eq!(read(&mem), (ids(&sent), 1));
    }

    #[test]
    fn muting_and_a_bad_signature_hide_a_remembered_message() {
        let (_dir, mem) = store();
        let sent = fill(&mem, 3);
        read(&mem);
        let author = mem.read_message(&sent[0]).unwrap().key;
        mem.mute_in_room(ROOM, &author).unwrap();
        assert_eq!(read(&mem), (vec![], 0), "muted: walked, not shown");

        // A message nobody signed, linked into a room of its own.
        let room = "coord/forged";
        let first = post(&mem, room, "TEST 1");
        let mut forged = mem.read_message(&first).unwrap();
        forged.next = vec![forged.sig.clone()];
        forged.clock += 1;
        let node = Node {
            kind: "memory".to_string(),
            fields_json: serde_json::json!({
                "text": serde_json::to_string(&forged).unwrap(),
                "kind": "reference",
            })
            .to_string(),
        };
        let bad = mem.put_node(&node).unwrap();
        mem.bind(&room_latest_name(room), &bad).unwrap();
        for _ in 0..2 {
            let shown = text(mem.room_thread(room).unwrap());
            assert_eq!(shown, text(mem.room_thread_read_anew(room).unwrap()));
            assert_eq!(
                shown.len(),
                1,
                "the forged one is walked through, not shown"
            );
            assert_eq!(shown[0].0, first.0);
        }
    }
}
