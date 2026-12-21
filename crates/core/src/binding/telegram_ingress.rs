//! The way in for what the owner sends from their phone through the Telegram
//! bridge on this computer.
//!
//! It is its own narrow path, apart from the agents' `coord_send` (which still
//! refuses `from: owner`) and from the Concierge window's `coord_send_as_owner`.
//! It posts only when the owner has set it up for one bot, one Telegram account
//! and one room, and only to a caller that holds the bridge's key; the store
//! keeps that key's SHA-256 and never the key.
//!
//! What this does and does not show. A message it takes reads as
//! `owner_sent: "telegram"`: this computer's bridge path, holding the key the
//! owner set up, recorded it. It is an allowlist and a local claim, not a
//! signature and not proof that Telegram supplied the words. Any program running
//! as this computer's user can read the key where the bridge keeps it, or change
//! the store's files, exactly as it could already change the window's list.

use super::coordination_binding::refused;
use super::*;

use crate::coordination::{
    check_room, telegram_draft, OwnerMessage, OWNER, OWNER_VIA_TELEGRAM, PAYLOAD_VERSION,
};
use sha2::{Digest, Sha256};

/// The fewest characters the bridge's key may have.
const MIN_KEY: usize = 32;

/// What the owner set the way in up for. One at a time.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TelegramIngress {
    /// Goes up by one each time the owner sets the way in up again. A bridge
    /// still working from an earlier set-up is refused.
    pub generation: u64,
    /// The one room the phone's messages go to.
    pub room: String,
    pub bot_id: u64,
    /// The owner's Telegram account.
    pub user_id: u64,
    /// The owner's private chat with the bot.
    pub chat_id: i64,
    /// SHA-256 of the bridge's key, in lowercase hex.
    pub key_hash: String,
}

/// The set-up file: the latest generation given out, and the set-up if there is one.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct IngressFile {
    #[serde(default)]
    generation: u64,
    #[serde(default)]
    now: Option<TelegramIngress>,
}

/// Which update a taken message came from.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Taken {
    bot_id: u64,
    update_id: u64,
    generation: u64,
}

/// The messages this way in took: `room → message id → update`. Kept beside the
/// store, like the window's list; it is not a record.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct TelegramSent {
    #[serde(default)]
    rooms: BTreeMap<String, BTreeMap<String, Taken>>,
}

/// One Telegram update on its way to the room, as the bridge reports it.
#[derive(Debug, Clone, Copy)]
pub struct TelegramSay<'a> {
    pub room: &'a str,
    /// The generation of the set-up the bridge is working from.
    pub generation: u64,
    pub bot_id: u64,
    pub update_id: u64,
    pub chat_id: i64,
    pub user_id: u64,
    /// The bridge's key.
    pub key: &'a str,
    /// Agent labels, or `*` for everyone.
    pub to: &'a [String],
    /// One of the owner's types.
    pub kind: &'a str,
    pub body: &'a str,
    pub reply_to: Option<&'a str>,
}

/// What became of an update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramSend {
    /// The message, which is in the room.
    pub cid: String,
    /// Whether its id is on the list of what this way in took. `false` means the
    /// message is in the room all the same and reads as unconfirmed.
    pub recorded: bool,
    /// Whether this update was already in the room, so nothing new was posted.
    pub repeat: bool,
}

fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn is_sha256_hex(text: &str) -> bool {
    let hex = |c: char| c.is_ascii_digit() || ('a'..='f').contains(&c);
    text.len() == 64 && text.chars().all(hex)
}

impl TelegramIngress {
    /// Why `say` is not for this set-up, if it is not. The key is looked at
    /// last, so a wrong key is told nothing about the rest.
    fn refuses(&self, say: &TelegramSay<'_>) -> Option<&'static str> {
        if say.key.len() < MIN_KEY || sha256_hex(say.key) != self.key_hash {
            return Some("the bridge's key is not the one the way in was set up with");
        }
        if say.generation != self.generation {
            return Some("the way in has been set up again since this bridge started");
        }
        if say.room != self.room {
            return Some("the way in is set up for another room");
        }
        if say.bot_id != self.bot_id {
            return Some("the way in is set up for another bot");
        }
        if say.user_id != self.user_id || say.chat_id != self.chat_id {
            return Some("the way in is set up for another Telegram account or chat");
        }
        None
    }
}

impl MemCli {
    fn coord_telegram_ingress_path(&self) -> Result<PathBuf> {
        Ok(self.store_dir()?.join("telegram-ingress.json"))
    }

    pub(super) fn coord_telegram_sent_path(&self) -> Result<PathBuf> {
        Ok(self.store_dir()?.join("telegram-sent.json"))
    }

    /// Set the way in up, replacing any earlier set-up: one bot, the owner's
    /// account and private chat, one room, and the hash of the bridge's key.
    /// **The owner does this**, through a command that asks them at a terminal;
    /// nothing that posts a message can reach it.
    pub fn coord_telegram_setup(
        &self,
        room: &str,
        bot_id: u64,
        user_id: u64,
        key_hash: &str,
    ) -> Result<TelegramIngress> {
        check_room(room).map_err(refused)?;
        if bot_id == 0 || user_id == 0 || bot_id == user_id {
            return Err(refused(
                "the bot and the owner's account are two different Telegram ids, neither 0"
                    .to_string(),
            ));
        }
        // In a private chat the chat's id is the person's id; no other kind of
        // chat is ever set up.
        let chat_id = i64::try_from(user_id)
            .map_err(|_| refused("the account id is too large".to_string()))?;
        if !is_sha256_hex(key_hash) {
            return Err(refused(
                "the key's hash is 64 lowercase hex characters (SHA-256)".to_string(),
            ));
        }
        let path = self.coord_telegram_ingress_path()?;
        self.coord_telegram_turn(|| {
            crate::state::update_json::<IngressFile, _>(&path, |file| {
                file.generation += 1;
                let ingress = TelegramIngress {
                    generation: file.generation,
                    room: room.to_string(),
                    bot_id,
                    user_id,
                    chat_id,
                    key_hash: key_hash.to_string(),
                };
                file.now = Some(ingress.clone());
                Ok(ingress)
            })
        })
    }

    /// The set-up, if the way in is set up.
    pub fn coord_telegram_ingress(&self) -> Result<Option<TelegramIngress>> {
        let path = self.coord_telegram_ingress_path()?;
        Ok(crate::state::load_json_or_default::<IngressFile>(&path)?.now)
    }

    /// Close the way in. `false` when it was not set up. The generation is kept,
    /// so a later set-up never matches a bridge from before.
    pub fn coord_telegram_close(&self) -> Result<bool> {
        let path = self.coord_telegram_ingress_path()?;
        self.coord_telegram_turn(|| {
            crate::state::update_json::<IngressFile, _>(&path, |file| Ok(file.now.take().is_some()))
        })
    }

    /// One at a time for the whole way in: posting an update, setting up and
    /// closing all take this turn first, and only then the lock of the file they
    /// change. So a set-up or a close waits for an update already being posted,
    /// and returns only when nothing admitted before it is still on its way; an
    /// update that comes after reads the set-up as it then is.
    fn coord_telegram_turn<R>(&self, work: impl FnOnce() -> Result<R>) -> Result<R> {
        let lock = self.coord_telegram_turn_path()?;
        crate::state::with_lock(&lock, work)
    }

    fn coord_telegram_turn_path(&self) -> Result<PathBuf> {
        Ok(self.store_dir()?.join("telegram-post"))
    }

    /// Why the list of what this way in took cannot be read, if it cannot.
    pub(super) fn coord_telegram_trouble(&self) -> Option<&'static str> {
        let unreadable = self.coord_telegram_taken("").is_err();
        unreadable.then_some("the list of what the Telegram way in took cannot be read")
    }

    /// Post one Telegram update from the owner to the room the way in is set up
    /// for, and record its id on the list of what this way in took.
    ///
    /// One update is one message. The message carries the id of its bot and
    /// update; sending the same update again finds that message, posts nothing,
    /// and answers with the same id. The same update with other words, another
    /// recipient or another reply target is refused. Looking and posting happen
    /// under one turn, so two copies sending one update at once post it once; a
    /// set-up or close takes the same turn (see `coord_telegram_turn`).
    ///
    /// The list is proved writable before anything is posted, so a refusal means
    /// nothing was sent. If recording the id still fails afterwards, the answer
    /// says so and carries the id.
    pub fn coord_send_from_telegram(&self, say: &TelegramSay<'_>) -> Result<TelegramSend> {
        self.coord_telegram_turn(|| self.coord_send_from_telegram_locked(say))
    }

    fn coord_send_from_telegram_locked(&self, say: &TelegramSay<'_>) -> Result<TelegramSend> {
        let Some(ingress) = self.coord_telegram_ingress()? else {
            return Err(refused(
                "the Telegram way in is not set up on this computer".to_string(),
            ));
        };
        if let Some(why) = ingress.refuses(say) {
            return Err(refused(why.to_string()));
        }
        let owner = self.coord_telegram_message(say)?;
        let taken = Taken {
            bot_id: say.bot_id,
            update_id: say.update_id,
            generation: ingress.generation,
        };
        if let Some(cid) = self.coord_telegram_update_sent(say.room, &owner)? {
            let recorded = self
                .coord_telegram_record(say.room, Some((&cid, &taken)))
                .is_ok();
            return Ok(TelegramSend {
                cid,
                recorded,
                repeat: true,
            });
        }
        self.coord_telegram_record(say.room, None)?;
        let payload = serde_json::to_string(&owner).map_err(|e| Error::Io(e.to_string()))?;
        let cid = self.post_message(say.room, &payload)?.0;
        let recorded = self
            .coord_telegram_record(say.room, Some((&cid, &taken)))
            .is_ok();
        Ok(TelegramSend {
            cid,
            recorded,
            repeat: false,
        })
    }

    /// The owner message `say` asks for, once it has passed every rule.
    fn coord_telegram_message(&self, say: &TelegramSay<'_>) -> Result<OwnerMessage> {
        let owner = OwnerMessage {
            message: AgentMessage {
                v: PAYLOAD_VERSION,
                from: OWNER.to_string(),
                to: say.to.to_vec(),
                kind: say.kind.to_string(),
                reply_to: say.reply_to.map(str::to_string),
                body: say.body.to_string(),
            },
            via: OWNER_VIA_TELEGRAM.to_string(),
            after: None,
            sig: None,
            draft: Some(telegram_draft(say.bot_id, say.update_id)),
        };
        owner.check().map_err(refused)?;
        if say.to.iter().any(|to| to == OWNER) {
            return Err(refused(format!("the owner does not write to `{OWNER}`")));
        }
        self.check_reply_target(say.room, say.reply_to)?;
        Ok(owner)
    }

    /// The id of the message already in `room` for this update, if there is one.
    /// The same update on a different message is refused.
    fn coord_telegram_update_sent(
        &self,
        room: &str,
        owner: &OwnerMessage,
    ) -> Result<Option<String>> {
        for (cid, env) in self.coord_room_thread(room)? {
            let Some(earlier) = CoordMessage::owner_message(&env.payload) else {
                continue;
            };
            if earlier.via != OWNER_VIA_TELEGRAM || earlier.draft != owner.draft {
                continue;
            }
            if earlier.message != owner.message {
                return Err(refused(
                    "this Telegram update is already in the room as a different message"
                        .to_string(),
                ));
            }
            return Ok(Some(cid.0));
        }
        Ok(None)
    }

    /// Put a message on the list of what this way in took. Without one the list
    /// is only read and written back, which proves it can be.
    fn coord_telegram_record(&self, room: &str, taken: Option<(&str, &Taken)>) -> Result<()> {
        let path = self.coord_telegram_sent_path()?;
        crate::state::update_json::<TelegramSent, _>(&path, |sent| {
            if let Some((cid, taken)) = taken {
                let ids = sent.rooms.entry(room.to_string()).or_default();
                ids.insert(cid.to_string(), taken.clone());
            }
            Ok(())
        })
    }

    /// The ids of the messages in `room` this way in took.
    pub(super) fn coord_telegram_taken(&self, room: &str) -> Result<BTreeSet<String>> {
        let path = self.coord_telegram_sent_path()?;
        let sent = crate::state::load_json_or_default::<TelegramSent>(&path)?;
        let ids = sent.rooms.get(room);
        Ok(ids
            .map(|ids| ids.keys().cloned().collect())
            .unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::OwnerSay;

    const ROOM: &str = "coord/test-project";
    const KEY: &str = "TEST-bridge-key-0123456789abcdefghij";
    const BOT: u64 = 7001;
    const OWNER_ID: u64 = 4242;

    fn store() -> (tempfile::TempDir, MemCli) {
        let dir = tempfile::tempdir().unwrap();
        let mem = MemCli::new(dir.path());
        (dir, mem)
    }

    fn set_up(mem: &MemCli) -> TelegramIngress {
        mem.coord_telegram_setup(ROOM, BOT, OWNER_ID, &sha256_hex(KEY))
            .unwrap()
    }

    fn everyone() -> Vec<String> {
        vec!["*".to_string()]
    }

    fn say<'a>(to: &'a [String], update_id: u64, body: &'a str) -> TelegramSay<'a> {
        TelegramSay {
            room: ROOM,
            generation: 1,
            bot_id: BOT,
            update_id,
            chat_id: OWNER_ID as i64,
            user_id: OWNER_ID,
            key: KEY,
            to,
            kind: "note",
            body,
            reply_to: None,
        }
    }

    fn read(mem: &MemCli) -> Vec<(Option<String>, String, Option<String>)> {
        let thread = mem.coord_thread(ROOM, 0).unwrap();
        let line = |m: &CoordMessage| (m.from.clone(), m.body.clone(), m.owner_sent.clone());
        thread.iter().map(line).collect()
    }

    fn told(result: Result<TelegramSend>) -> String {
        result.unwrap_err().to_string()
    }

    #[test]
    fn an_update_from_the_set_up_account_is_one_owner_message_read_as_telegram() {
        let (_dir, mem) = store();
        set_up(&mem);
        let to = everyone();
        let sent = mem
            .coord_send_from_telegram(&say(&to, 51, "TEST hello"))
            .unwrap();
        assert!(sent.recorded && !sent.repeat);
        let owner = Some("owner".to_string());
        let telegram = Some("telegram".to_string());
        let want = vec![(owner.clone(), "TEST hello".to_string(), telegram.clone())];
        assert_eq!(read(&mem), want);
        // The same update again is the same message: nothing new is posted.
        let again = mem
            .coord_send_from_telegram(&say(&to, 51, "TEST hello"))
            .unwrap();
        assert_eq!(
            (again.cid.as_str(), again.repeat),
            (sent.cid.as_str(), true)
        );
        assert_eq!(read(&mem), want);
        // The same update with other words, another recipient or type is refused.
        let codex = vec!["codex".to_string()];
        let mut question = say(&to, 51, "TEST hello");
        question.kind = "question";
        for other in [
            say(&to, 51, "TEST other"),
            say(&codex, 51, "TEST hello"),
            question,
        ] {
            let why = told(mem.coord_send_from_telegram(&other));
            assert!(
                why.contains("already in the room as a different message"),
                "{why}"
            );
        }
        assert_eq!(read(&mem), want);
        // The next update is the next message, and may answer the first.
        let mut reply = say(&codex, 52, "TEST reply");
        reply.kind = "reply";
        reply.reply_to = Some(&sent.cid);
        mem.coord_send_from_telegram(&reply).unwrap();
        let thread = mem.coord_thread(ROOM, 0).unwrap();
        assert_eq!(thread.len(), 2);
        assert_eq!(thread[1].reply_to.as_deref(), Some(sent.cid.as_str()));
        assert_eq!(thread[1].owner_sent, telegram);
    }

    #[test]
    fn nothing_is_posted_without_a_set_up_or_for_anything_but_what_was_set_up() {
        let (_dir, mem) = store();
        let to = everyone();
        let why = told(mem.coord_send_from_telegram(&say(&to, 1, "TEST")));
        assert!(why.contains("not set up"), "{why}");
        set_up(&mem);
        let ok = say(&to, 1, "TEST");
        let short = "TEST-short";
        let other_key = "TEST-another-key-0123456789abcdefghij";
        let cases: Vec<(&str, TelegramSay<'_>)> = vec![
            (
                "key",
                TelegramSay {
                    key: other_key,
                    ..ok
                },
            ),
            ("key", TelegramSay { key: short, ..ok }),
            ("key", TelegramSay { key: "", ..ok }),
            (
                "set up again",
                TelegramSay {
                    generation: 2,
                    ..ok
                },
            ),
            (
                "another room",
                TelegramSay {
                    room: "coord/another-project",
                    ..ok
                },
            ),
            (
                "another bot",
                TelegramSay {
                    bot_id: BOT + 1,
                    ..ok
                },
            ),
            (
                "another Telegram account",
                TelegramSay {
                    user_id: OWNER_ID + 1,
                    ..ok
                },
            ),
            (
                "another Telegram account",
                TelegramSay {
                    chat_id: -100,
                    ..ok
                },
            ),
            (
                "one of note, reply, question",
                TelegramSay {
                    kind: "handoff",
                    ..ok
                },
            ),
            ("`body` is empty", TelegramSay { body: " ", ..ok }),
            (
                "not a message in this store",
                TelegramSay {
                    reply_to: Some("nothing"),
                    ..ok
                },
            ),
        ];
        for (want, case) in cases {
            let why = told(mem.coord_send_from_telegram(&case));
            assert!(why.contains(want), "{want}: {why}");
        }
        let to_owner = vec!["owner".to_string()];
        let why = told(mem.coord_send_from_telegram(&say(&to_owner, 1, "TEST")));
        assert!(why.contains("does not write to `owner`"), "{why}");
        assert!(mem.coord_thread(ROOM, 0).unwrap().is_empty());
        assert!(!mem.coord_telegram_sent_path().unwrap().exists());
        // A wrong key learns nothing about the rest of the set-up.
        let wrong = TelegramSay {
            key: other_key,
            bot_id: BOT + 1,
            generation: 9,
            ..ok
        };
        assert!(told(mem.coord_send_from_telegram(&wrong)).contains("key"));
    }

    #[test]
    fn setting_up_again_or_closing_shuts_out_a_bridge_from_before() {
        let (_dir, mem) = store();
        assert_eq!(mem.coord_telegram_ingress().unwrap(), None);
        assert!(!mem.coord_telegram_close().unwrap());
        let first = set_up(&mem);
        assert_eq!((first.generation, first.chat_id), (1, OWNER_ID as i64));
        let to = everyone();
        mem.coord_send_from_telegram(&say(&to, 1, "TEST 1"))
            .unwrap();
        assert_eq!(set_up(&mem).generation, 2);
        let why = told(mem.coord_send_from_telegram(&say(&to, 2, "TEST 2")));
        assert!(why.contains("set up again"), "{why}");
        let now = TelegramSay {
            generation: 2,
            ..say(&to, 2, "TEST 2")
        };
        mem.coord_send_from_telegram(&now).unwrap();
        assert!(mem.coord_telegram_close().unwrap());
        let why = told(mem.coord_send_from_telegram(&TelegramSay {
            update_id: 3,
            ..now
        }));
        assert!(why.contains("not set up"), "{why}");
        // A later set-up never reuses a generation, and what was taken before
        // still reads as taken.
        assert_eq!(set_up(&mem).generation, 3);
        let read = read(&mem);
        assert_eq!(read.len(), 2);
        assert!(read
            .iter()
            .all(|line| line.2.as_deref() == Some("telegram")));
    }

    #[test]
    fn a_set_up_is_for_a_project_room_two_real_ids_and_a_key_hash() {
        let (_dir, mem) = store();
        let hash = sha256_hex(KEY);
        let upper = hash.to_uppercase();
        let cases: Vec<(&str, u64, u64, &str)> = vec![
            ("room-of-the-owner", BOT, OWNER_ID, &hash),
            (ROOM, 0, OWNER_ID, &hash),
            (ROOM, BOT, 0, &hash),
            (ROOM, BOT, BOT, &hash),
            (ROOM, BOT, u64::MAX, &hash),
            (ROOM, BOT, OWNER_ID, KEY),
            (ROOM, BOT, OWNER_ID, &upper),
            (ROOM, BOT, OWNER_ID, ""),
        ];
        for (room, bot, user, hash) in cases {
            let set = mem.coord_telegram_setup(room, bot, user, hash);
            assert!(set.is_err(), "{room} {bot} {user} {hash}");
        }
        assert_eq!(mem.coord_telegram_ingress().unwrap(), None);
        // The file holds the hash and never the key.
        set_up(&mem);
        let file = std::fs::read_to_string(mem.coord_telegram_ingress_path().unwrap()).unwrap();
        assert!(file.contains(&hash) && !file.contains(KEY));
    }

    #[test]
    fn a_look_alike_the_way_in_did_not_take_reads_as_unconfirmed_or_plain() {
        let (_dir, mem) = store();
        set_up(&mem);
        // Shaped exactly like the bridge's message, posted some other way.
        let forged = r#"{"v":1,"from":"owner","to":["*"],"type":"note","body":"TEST 1","via":"telegram-bridge","draft":"tg-7001-9"}"#;
        let forged_cid = mem.post_message(ROOM, forged).unwrap();
        // Without the update's id, with a signature, or with an id not of the
        // bridge's making, it is not an owner message at all.
        for odd in [
            r#"{"v":1,"from":"owner","to":["*"],"type":"note","body":"TEST 2","via":"telegram-bridge"}"#,
            r#"{"v":1,"from":"owner","to":["*"],"type":"note","body":"TEST 3","via":"telegram-bridge","draft":"tg-7001-9","sig":"00","after":""}"#,
            r#"{"v":1,"from":"owner","to":["*"],"type":"note","body":"TEST 4","via":"telegram-bridge","draft":"d-1"}"#,
            r#"{"v":1,"from":"owner","to":["*"],"type":"note","body":"TEST 5","via":"telegram-bridge","draft":"tg-07001-9"}"#,
            r#"{"v":1,"from":"owner","to":["*"],"type":"note","body":"TEST 6","via":"telegram"}"#,
        ] {
            mem.post_message(ROOM, odd).unwrap();
        }
        // The agents' way in still refuses the label.
        let agent = AgentMessage {
            v: PAYLOAD_VERSION,
            from: OWNER.to_string(),
            to: everyone(),
            kind: "note".to_string(),
            reply_to: None,
            body: "TEST".to_string(),
        };
        assert!(mem
            .coord_send(ROOM, &agent)
            .unwrap_err()
            .to_string()
            .contains("never `owner`"));
        let read = read(&mem);
        assert_eq!(read[0].2.as_deref(), Some("unconfirmed"));
        assert!(read[1..]
            .iter()
            .all(|line| line.0.is_none() && line.2.is_none()));
        // The window's list never vouches for a message that says it came by the bridge.
        let list = serde_json::json!({ "rooms": { ROOM: [forged_cid.0] } });
        std::fs::write(mem.coord_owner_sent_path().unwrap(), list.to_string()).unwrap();
        assert_eq!(read_first(&mem), Some("unconfirmed".to_string()));
    }

    fn read_first(mem: &MemCli) -> Option<String> {
        mem.coord_thread(ROOM, 0).unwrap()[0].owner_sent.clone()
    }

    #[test]
    fn the_windows_drafts_and_the_bridges_updates_never_answer_for_each_other() {
        let (_dir, mem) = store();
        set_up(&mem);
        let to = everyone();
        let draft = telegram_draft(BOT, 5);
        let from_window = OwnerSay {
            room: ROOM,
            to: &to,
            kind: "note",
            body: "TEST same words",
            reply_to: None,
            draft: Some(&draft),
        };
        let window = mem.coord_send_as_owner(&from_window, None).unwrap();
        let bridge = mem
            .coord_send_from_telegram(&say(&to, 5, "TEST same words"))
            .unwrap();
        assert!(!bridge.repeat && bridge.cid != window.cid);
        let again = mem.coord_send_as_owner(&from_window, None).unwrap();
        assert_eq!((again.cid, again.repeat), (window.cid, true));
        let kinds: Vec<_> = read(&mem).into_iter().map(|line| line.2.unwrap()).collect();
        assert_eq!(kinds, ["window", "telegram"]);
        // And the bridge's list never vouches for a window message.
        let window_only = serde_json::json!({ "rooms": {} });
        std::fs::write(
            mem.coord_owner_sent_path().unwrap(),
            window_only.to_string(),
        )
        .unwrap();
        assert_eq!(read_first(&mem), Some("unconfirmed".to_string()));
    }

    #[test]
    fn an_update_posted_but_not_recorded_is_found_again_and_recorded() {
        let (_dir, mem) = store();
        set_up(&mem);
        let to = everyone();
        let sent = mem.coord_send_from_telegram(&say(&to, 8, "TEST")).unwrap();
        // As after a stop between posting and recording: the list is gone.
        std::fs::remove_file(mem.coord_telegram_sent_path().unwrap()).unwrap();
        assert_eq!(read_first(&mem), Some("unconfirmed".to_string()));
        let again = mem.coord_send_from_telegram(&say(&to, 8, "TEST")).unwrap();
        assert_eq!(
            (again.cid, again.repeat, again.recorded),
            (sent.cid, true, true)
        );
        assert_eq!(read(&mem).len(), 1);
        assert_eq!(read_first(&mem), Some("telegram".to_string()));
        // A list that cannot be read: the room still reads, the message as unavailable,
        // and nothing new is posted.
        std::fs::write(mem.coord_telegram_sent_path().unwrap(), "not json").unwrap();
        assert_eq!(read_first(&mem), Some("unavailable".to_string()));
        assert!(mem
            .coord_send_from_telegram(&say(&to, 9, "TEST 9"))
            .is_err());
        assert_eq!(mem.coord_thread(ROOM, 0).unwrap().len(), 1);
    }

    /// While an update is being posted (its turn is held), `change` does not
    /// finish; once the turn is given up, it does.
    fn waits_for_the_turn(dir: &std::path::Path, change: impl Fn(&MemCli) + Sync) {
        use std::sync::atomic::{AtomicBool, Ordering};
        let mem = MemCli::new(dir);
        let (done, done_early) = (AtomicBool::new(false), AtomicBool::new(true));
        std::thread::scope(|scope| {
            let held = mem.coord_telegram_turn(|| {
                scope.spawn(|| {
                    change(&MemCli::new(dir));
                    done.store(true, Ordering::SeqCst);
                });
                std::thread::sleep(std::time::Duration::from_millis(400));
                done_early.store(done.load(Ordering::SeqCst), Ordering::SeqCst);
                Ok(())
            });
            held.unwrap();
        });
        assert!(!done_early.load(Ordering::SeqCst), "finished during a post");
        assert!(done.load(Ordering::SeqCst));
    }

    #[test]
    fn closing_and_setting_up_wait_for_an_update_already_being_posted() {
        let (dir, mem) = store();
        set_up(&mem);
        waits_for_the_turn(dir.path(), |mem| {
            mem.coord_telegram_close().unwrap();
        });
        assert_eq!(mem.coord_telegram_ingress().unwrap(), None);
        waits_for_the_turn(dir.path(), |mem| {
            set_up(mem);
        });
        assert_eq!(mem.coord_telegram_ingress().unwrap().unwrap().generation, 2);
        // An update that comes after a close has finished is refused: the set-up
        // is read under the same turn.
        mem.coord_telegram_close().unwrap();
        let to = everyone();
        let late = TelegramSay {
            generation: 2,
            ..say(&to, 3, "TEST late")
        };
        assert!(told(mem.coord_send_from_telegram(&late)).contains("not set up"));
        assert!(mem.coord_thread(ROOM, 0).unwrap().is_empty());
    }

    #[test]
    fn an_unreadable_list_is_reported_as_trouble_until_it_is_mended() {
        let (_dir, mem) = store();
        set_up(&mem);
        let to = everyone();
        mem.coord_send_from_telegram(&say(&to, 1, "TEST")).unwrap();
        assert_eq!(mem.coord_owner_check_trouble(), None);
        let path = mem.coord_telegram_sent_path().unwrap();
        let good = std::fs::read(&path).unwrap();
        std::fs::write(&path, "not json").unwrap();
        let trouble = mem.coord_owner_check_trouble().unwrap();
        assert!(
            trouble.contains("Telegram way in took cannot be read"),
            "{trouble}"
        );
        assert_eq!(read_first(&mem), Some("unavailable".to_string()));
        std::fs::write(&path, good).unwrap();
        assert_eq!(mem.coord_owner_check_trouble(), None);
        assert_eq!(read_first(&mem), Some("telegram".to_string()));
    }

    #[test]
    fn one_update_sent_by_several_at_once_is_posted_once() {
        let (dir, mem) = store();
        set_up(&mem);
        let to = everyone();
        let cids: Vec<String> = std::thread::scope(|scope| {
            let sending: Vec<_> = (0..6)
                .map(|_| {
                    scope.spawn(|| {
                        let mem = MemCli::new(dir.path());
                        mem.coord_send_from_telegram(&say(&to, 77, "TEST once"))
                            .unwrap()
                            .cid
                    })
                })
                .collect();
            sending.into_iter().map(|s| s.join().unwrap()).collect()
        });
        assert!(cids.iter().all(|cid| *cid == cids[0]));
        assert_eq!(read(&mem).len(), 1);
    }
}
