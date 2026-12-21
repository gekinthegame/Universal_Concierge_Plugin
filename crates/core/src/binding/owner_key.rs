//! The owner's signing key (HOMESTEAD_OFFICE_PLAN.md, slice 5, tier 2).
//!
//! A second signing key, apart from the install's. Its private half is sealed
//! with a passphrase only the owner knows and is opened only inside the Concierge
//! window, for as long as that window runs. A message the window posts for the
//! owner then carries a signature that any reader checks against the public half.
//!
//! What it adds to tier 1: an agent that can write the store's files still cannot
//! sign as the owner. What it does not add: the public half lies beside the store,
//! so a program that replaces the whole key file makes its own signatures read as
//! good until the owner next unlocks, when the passphrase no longer opens the file
//! and the window says so.

use super::*;

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};

use crate::coordination::AgentMessage;
use crate::identity::{from_hex, to_hex};

/// The fewest characters an owner passphrase may have.
pub const MIN_OWNER_PASSPHRASE: usize = 8;
const KEY_FILE_VERSION: u32 = 1;
const SALT_LEN: usize = 16;
/// Says what is signed, so an owner signature is never good for anything else.
const DOMAIN: &str = "concierge-owner-message-v1";

fn refused(why: &str) -> Error {
    Error::SecurityPolicy(why.to_string())
}

/// The key as kept beside the store: the public half, and the private half sealed.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct OwnerKeyFile {
    v: u32,
    public: String,
    salt: String,
    sealed: String,
}

/// The owner's key, opened. It lives in the Concierge window's memory and nowhere else.
pub struct OwnerSigner {
    signing: SigningKey,
}

/// Shows the public half only; the private half is never printed.
impl std::fmt::Debug for OwnerSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "OwnerSigner({})", self.public_hex())
    }
}

impl OwnerSigner {
    /// The public half, as readers know it.
    pub fn public_hex(&self) -> String {
        to_hex(self.signing.verifying_key().as_bytes())
    }

    /// Sign one owner message for one room, at one place in it.
    pub(crate) fn sign(&self, room: &str, after: &str, message: &AgentMessage) -> Result<String> {
        let bytes = signed_bytes(room, after, message)?;
        Ok(to_hex(&self.signing.sign(&bytes).to_bytes()))
    }
}

/// What an owner signature covers: the room, the message the room ended with when
/// it was signed (`after`; empty for a room's first message), and every field of
/// the message. So a signed message cannot be moved to another room, or posted
/// again after other words. Messages are named by their content, so a room that
/// is deleted and rebuilt word for word up to that message is the same room to
/// a signature; nothing different can be placed before it.
fn signed_bytes(room: &str, after: &str, message: &AgentMessage) -> Result<Vec<u8>> {
    let fields = serde_json::to_string(message).map_err(|e| Error::Io(e.to_string()))?;
    Ok(format!("{DOMAIN}\n{room}\n{after}\n{fields}").into_bytes())
}

/// Is `sig` the signature of the holder of `public` over this message, here?
pub(crate) fn owner_signed(
    public: &str,
    room: &str,
    after: &str,
    message: &AgentMessage,
    sig: &str,
) -> bool {
    let key = from_hex(public)
        .ok()
        .and_then(|raw| <[u8; 32]>::try_from(raw).ok());
    let sig = from_hex(sig)
        .ok()
        .and_then(|raw| <[u8; 64]>::try_from(raw).ok());
    let (Some(key), Some(sig), Ok(bytes)) = (key, sig, signed_bytes(room, after, message)) else {
        return false;
    };
    VerifyingKey::from_bytes(&key)
        .is_ok_and(|key| key.verify(&bytes, &Signature::from_bytes(&sig)).is_ok())
}

impl MemCli {
    fn coord_owner_key_path(&self) -> Result<PathBuf> {
        Ok(self.store_dir()?.join("owner-key.json"))
    }

    fn coord_owner_key_file(&self) -> Result<Option<OwnerKeyFile>> {
        let path = self.coord_owner_key_path()?;
        if !path.exists() {
            return Ok(None);
        }
        let text = std::fs::read_to_string(&path).map_err(|e| Error::Io(e.to_string()))?;
        let file: OwnerKeyFile = serde_json::from_str(&text)
            .map_err(|_| refused("the owner key file cannot be read; it may have been changed"))?;
        if file.v != KEY_FILE_VERSION {
            return Err(refused(
                "the owner key file is of a version this program does not know",
            ));
        }
        Ok(Some(file))
    }

    /// The public half of the owner's key, or `None` when the owner has made none.
    pub fn coord_owner_key_public(&self) -> Result<Option<String>> {
        Ok(self.coord_owner_key_file()?.map(|file| file.public))
    }

    /// Make the owner's key, sealed with `passphrase`, and hand it back opened.
    /// Refused when a key already exists: a key is replaced only by removing the
    /// file by hand, which every reader then sees as a new key.
    pub fn coord_owner_key_create(&self, passphrase: &str) -> Result<OwnerSigner> {
        if passphrase.chars().count() < MIN_OWNER_PASSPHRASE {
            return Err(refused(&format!(
                "the passphrase must have at least {MIN_OWNER_PASSPHRASE} characters"
            )));
        }
        let signing = SigningKey::generate(&mut OsRng);
        let mut salt = [0u8; SALT_LEN];
        OsRng.fill_bytes(&mut salt);
        let vault = concierge_crypto::derive_vault_key(passphrase, &salt)
            .map_err(|e| Error::Io(e.to_string()))?;
        let file = OwnerKeyFile {
            v: KEY_FILE_VERSION,
            public: to_hex(signing.verifying_key().as_bytes()),
            salt: to_hex(&salt),
            sealed: to_hex(&vault.seal_bytes(&signing.to_bytes())),
        };
        if !crate::state::create_json(&self.coord_owner_key_path()?, &file)? {
            return Err(refused("an owner key already exists; unlock it instead"));
        }
        Ok(OwnerSigner { signing })
    }

    /// Open the owner's key with `passphrase`. A wrong passphrase and a changed
    /// file are told apart only as far as they can be: a file whose public half
    /// is not the one its sealed half holds has been changed, and says so.
    pub fn coord_owner_key_unlock(&self, passphrase: &str) -> Result<OwnerSigner> {
        let Some(file) = self.coord_owner_key_file()? else {
            return Err(refused("no owner key has been made yet"));
        };
        let changed = || refused("the owner key file has been changed since it was made");
        let salt = from_hex(&file.salt).map_err(|_| changed())?;
        let sealed = from_hex(&file.sealed).map_err(|_| changed())?;
        let vault = concierge_crypto::derive_vault_key(passphrase, &salt)
            .map_err(|e| Error::Io(e.to_string()))?;
        let secret = vault.open_bytes(&sealed).map_err(|_| {
            refused(
                "that passphrase does not open the owner key (or the key file has been changed)",
            )
        })?;
        let secret = <[u8; 32]>::try_from(secret.as_slice()).map_err(|_| changed())?;
        let signer = OwnerSigner {
            signing: SigningKey::from_bytes(&secret),
        };
        if signer.public_hex() != file.public {
            return Err(changed());
        }
        Ok(signer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOM: &str = "coord/test-project";
    const PASSPHRASE: &str = "TEST correct horse";

    fn store() -> (tempfile::TempDir, MemCli) {
        let dir = tempfile::tempdir().unwrap();
        let mem = MemCli::new(dir.path());
        (dir, mem)
    }

    fn everyone() -> Vec<String> {
        vec!["*".to_string()]
    }

    fn say(mem: &MemCli, signer: Option<&OwnerSigner>, body: &str) -> Cid {
        mem.coord_say(ROOM, &everyone(), "note", body, None, signer)
            .unwrap()
    }

    fn sent(mem: &MemCli) -> Vec<String> {
        let thread = mem.coord_thread(ROOM, 0).unwrap();
        thread
            .into_iter()
            .map(|m| m.owner_sent.unwrap_or_default())
            .collect()
    }

    #[test]
    fn a_key_is_made_once_and_opened_only_by_its_passphrase() {
        let (_dir, mem) = store();
        assert_eq!(mem.coord_owner_key_public().unwrap(), None);
        assert!(mem.coord_owner_key_unlock(PASSPHRASE).is_err());
        assert!(mem.coord_owner_key_create("short").is_err());
        assert_eq!(mem.coord_owner_key_public().unwrap(), None);
        let made = mem.coord_owner_key_create(PASSPHRASE).unwrap();
        let public = mem.coord_owner_key_public().unwrap().unwrap();
        assert_eq!((public.len(), &public), (64, &made.public_hex()));
        assert!(mem.coord_owner_key_create("TEST another one").is_err());
        assert_eq!(mem.coord_owner_key_public().unwrap().unwrap(), public);
        let opened = mem.coord_owner_key_unlock(PASSPHRASE).unwrap();
        assert_eq!(opened.public_hex(), public);
        let wrong = mem
            .coord_owner_key_unlock("TEST wrong horse")
            .err()
            .unwrap();
        assert!(wrong.to_string().contains("does not open"));
        // The private half is not in the file as it is.
        let text = std::fs::read_to_string(mem.coord_owner_key_path().unwrap()).unwrap();
        assert!(!text.contains(&to_hex(&made.signing.to_bytes())));
    }

    #[test]
    fn a_signed_owner_message_reads_as_signed_and_an_unsigned_one_does_not() {
        let (_dir, mem) = store();
        say(&mem, None, "TEST 1 before any key");
        let signer = mem.coord_owner_key_create(PASSPHRASE).unwrap();
        say(&mem, Some(&signer), "TEST 2");
        say(&mem, None, "TEST 3 window only");
        say(&mem, Some(&signer), "TEST 4");
        assert_eq!(sent(&mem), vec!["window", "signed", "window", "signed"]);
        // A reader that asks for the end of the room judges it the same way.
        let last = mem.coord_thread(ROOM, 3).unwrap();
        assert_eq!(last[0].owner_sent.as_deref(), Some("signed"));
    }

    #[test]
    fn a_signature_is_good_only_for_its_own_words_room_and_place() {
        let (_dir, mem) = store();
        let signer = mem.coord_owner_key_create(PASSPHRASE).unwrap();
        let first = say(&mem, Some(&signer), "TEST 1 do the small thing");
        let payload = mem.read_message_link(&first).unwrap().payload;
        // Other words under the same signature.
        mem.post_message(ROOM, &payload.replace("small", "large"))
            .unwrap();
        // The very same message, posted a second time.
        mem.post_message(ROOM, &payload).unwrap();
        assert_eq!(sent(&mem), vec!["signed", "unconfirmed", "unconfirmed"]);
        // The same message carried into another room.
        mem.post_message("coord/another-project", &payload).unwrap();
        let other = mem.coord_thread("coord/another-project", 0).unwrap();
        assert_eq!(other[0].owner_sent.as_deref(), Some("unconfirmed"));
        // A signature by some other key.
        let stranger = OwnerSigner {
            signing: SigningKey::generate(&mut OsRng),
        };
        say(&mem, Some(&stranger), "TEST 2");
        assert_eq!(sent(&mem)[3], "window");
    }

    #[test]
    fn a_signed_message_cannot_be_posted_again_into_a_room_started_afresh() {
        let (_dir, mem) = store();
        let signer = mem.coord_owner_key_create(PASSPHRASE).unwrap();
        let agent = AgentMessage {
            v: crate::coordination::PAYLOAD_VERSION,
            from: "builder-1".to_string(),
            to: everyone(),
            kind: "note".to_string(),
            reply_to: None,
            body: "TEST 1".to_string(),
        };
        let before = mem.coord_send(ROOM, &agent).unwrap();
        let approval = say(&mem, Some(&signer), "TEST 2 yes, go ahead");
        let payload = mem.read_message_link(&approval).unwrap().payload;
        mem.delete_thread(ROOM).unwrap();
        // A room started afresh with other words before it: the approval has no place.
        let other = AgentMessage {
            body: "TEST 1, another start".to_string(),
            ..agent.clone()
        };
        mem.coord_send(ROOM, &other).unwrap();
        mem.post_message(ROOM, &payload).unwrap();
        assert_eq!(sent(&mem), vec!["", "unconfirmed"]);
        // The approval is signed over the block before it, not over that block's
        // words: the same words written again at another second are another block.
        // A room that again ends in that very block IS the room the owner approved
        // in, and the approval reads as signed there. Nothing new can be put before it.
        mem.delete_thread(ROOM).unwrap();
        mem.bind(&crate::binding::room_latest_name(ROOM), &before)
            .unwrap();
        mem.post_message(ROOM, &payload).unwrap();
        assert_eq!(sent(&mem), vec!["", "signed"]);
    }

    #[test]
    fn a_changed_key_file_is_noticed_when_the_owner_next_unlocks() {
        let (_dir, mem) = store();
        let signer = mem.coord_owner_key_create(PASSPHRASE).unwrap();
        say(&mem, Some(&signer), "TEST 1");
        let path = mem.coord_owner_key_path().unwrap();
        let mine = std::fs::read_to_string(&path).unwrap();
        // Someone swaps in a public half of their own and signs with it.
        let stranger = OwnerSigner {
            signing: SigningKey::generate(&mut OsRng),
        };
        let swapped = mine.replace(&signer.public_hex(), &stranger.public_hex());
        std::fs::write(&path, swapped).unwrap();
        say(&mem, Some(&stranger), "TEST 2 forged");
        // Until the owner looks, readers are fooled; the owner's own message is not.
        assert_eq!(sent(&mem), vec!["window", "signed"]);
        let told = mem.coord_owner_key_unlock(PASSPHRASE).err().unwrap();
        assert!(told.to_string().contains("has been changed"));
        // A file that is no key file at all stops no reader: the room is read, and
        // nothing reads as signed, and there is a reason to show. (Both messages
        // here went through the window, so its list still vouches for them.)
        std::fs::write(&path, "not a key").unwrap();
        assert_eq!(sent(&mem), vec!["window", "window"]);
        let trouble = mem.coord_owner_check_trouble().unwrap();
        assert!(trouble.contains("owner key file"));
        assert!(mem.coord_owner_key_unlock(PASSPHRASE).is_err());
        std::fs::write(&path, mine).unwrap();
        assert_eq!(mem.coord_owner_check_trouble(), None);
        assert_eq!(sent(&mem), vec!["signed", "window"]);
    }

    fn draft<'a>(
        to: &'a [String],
        body: &'a str,
        id: &'a str,
    ) -> crate::coordination::OwnerSay<'a> {
        crate::coordination::OwnerSay {
            room: ROOM,
            to,
            kind: "note",
            body,
            reply_to: None,
            draft: Some(id),
        }
    }

    #[test]
    fn a_damaged_list_stops_a_send_before_anything_is_posted_and_never_stops_reading() {
        let (_dir, mem) = store();
        let to = everyone();
        say(&mem, None, "TEST 1");
        let list = mem.coord_owner_sent_path().unwrap();
        let good = std::fs::read_to_string(&list).unwrap();
        std::fs::write(&list, "not a list").unwrap();
        // Reading goes on, for the owner's message and for anyone's.
        assert_eq!(sent(&mem), vec!["unavailable"]);
        assert!(mem.coord_owner_check_trouble().unwrap().contains("list"));
        assert!(mem.coord_inbox(ROOM, "builder-1", None).is_ok());
        // Sending is refused, and the room is as it was: nothing half-sent.
        assert!(mem
            .coord_send_as_owner(&draft(&to, "TEST 2", "d-2"), None)
            .is_err());
        assert_eq!(mem.coord_thread(ROOM, 0).unwrap().len(), 1);
        std::fs::write(&list, good).unwrap();
        assert_eq!(sent(&mem), vec!["window"]);
    }

    #[test]
    fn the_same_draft_sent_again_posts_nothing_new_and_mends_the_list() {
        let (_dir, mem) = store();
        let to = everyone();
        let first = mem
            .coord_send_as_owner(&draft(&to, "TEST 1", "d-1"), None)
            .unwrap();
        assert!(first.recorded && !first.repeat);
        // The id never reached the list, as after a failure between the two steps.
        std::fs::write(mem.coord_owner_sent_path().unwrap(), "{}").unwrap();
        assert_eq!(sent(&mem), vec!["unconfirmed"]);
        let again = mem
            .coord_send_as_owner(&draft(&to, "TEST 1", "d-1"), None)
            .unwrap();
        assert_eq!(
            (again.cid, again.recorded, again.repeat),
            (first.cid, true, true)
        );
        assert_eq!(sent(&mem), vec!["window"]);
        // One draft is one message: other words under its id are refused.
        assert!(mem
            .coord_send_as_owner(&draft(&to, "TEST other", "d-1"), None)
            .is_err());
        assert!(mem
            .coord_send_as_owner(&draft(&to, "TEST 2", "not an id!"), None)
            .is_err());
        assert_eq!(mem.coord_thread(ROOM, 0).unwrap().len(), 1);
        // A signed draft sent again is the same signed message, not a second one.
        let signer = mem.coord_owner_key_create(PASSPHRASE).unwrap();
        let signed = mem
            .coord_send_as_owner(&draft(&to, "TEST 3", "d-3"), Some(&signer))
            .unwrap();
        let repeat = mem
            .coord_send_as_owner(&draft(&to, "TEST 3", "d-3"), Some(&signer))
            .unwrap();
        assert_eq!((repeat.cid, repeat.repeat), (signed.cid, true));
        assert_eq!(sent(&mem), vec!["window", "signed"]);
    }
}
