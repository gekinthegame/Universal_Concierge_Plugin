//! Agent coordination over rooms (AGENT_COORDINATION_PROPOSAL.md, step 1).
//!
//! Agents working on one project talk in an ordinary message room named
//! `coord/<project>`. Each message is a normal signed [`MessageEnvelope`]
//! (`crate::messaging`); this module defines only what goes in its payload and
//! the rules for it:
//!
//! - who it is from and to, as agent labels;
//! - a type from a **closed list**. Four of the types mean "this needs the owner".
//!   The store reads the type; nothing reads the body to decide who is alerted;
//! - an optional link to the message it answers.
//!
//! **Honest limits of step 1.** Every agent on one computer signs with the same
//! install key, so `from` is a label the sender typed, not a proven identity
//! (step 3 fixes that with actor keys). And no type here is an approval: an
//! approval is the owner's own act and will be its own signed record. A message
//! from a peer never authorizes anything.
//!
//! [`MessageEnvelope`]: crate::messaging::MessageEnvelope

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Payload format version.
pub const PAYLOAD_VERSION: u32 = 1;
/// Every type a coordination message may carry.
pub const MESSAGE_TYPES: [&str; 8] = [
    "note",
    "handoff",
    "review",
    "reply",
    "question",
    "approval-request",
    "blocked",
    "ready-for-review",
];
/// The types that ask for the owner's attention.
pub const NEEDS_OWNER_TYPES: [&str; 4] = [
    "question",
    "approval-request",
    "blocked",
    "ready-for-review",
];
/// The label that addresses every agent in the room.
pub const EVERYONE: &str = "*";
/// The label that addresses the owner. No agent may send as it.
pub const OWNER: &str = "owner";
/// Longest body a coordination message may carry.
pub const MAX_BODY_BYTES: usize = 64 * 1024;
/// Most recipients one message may name.
pub const MAX_RECIPIENTS: usize = 16;
const ROOM_PREFIX: &str = "coord/";
const MAX_LABEL: usize = 64;

/// What an agent sends: the payload of a room message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMessage {
    pub v: u32,
    pub from: String,
    pub to: Vec<String>,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    pub body: String,
}

/// How an owner message says it was posted: by the Concierge window.
pub const OWNER_VIA: &str = "concierge-window";
/// How an owner message says it was posted when it came in from the owner's phone:
/// by the Telegram bridge on this computer. See `MemCli::coord_send_from_telegram`.
pub const OWNER_VIA_TELEGRAM: &str = "telegram-bridge";
/// The types the owner's box offers. The owner asks and tells; the other types
/// are the agents' working vocabulary.
pub const OWNER_TYPES: [&str; 3] = ["note", "reply", "question"];
/// [`CoordMessage::owner_sent`] for an owner message the Concierge window on this
/// computer recorded sending.
pub const OWNER_SENT_WINDOW: &str = "window";
/// [`CoordMessage::owner_sent`] for an owner message that carries a good signature
/// by the owner's key, made for this room at this place in it.
pub const OWNER_SENT_SIGNED: &str = "signed";
/// [`CoordMessage::owner_sent`] for an owner message that could not be checked,
/// because the owner key file or the list of what the window sent cannot be read.
pub const OWNER_SENT_UNAVAILABLE: &str = "unavailable";
/// [`CoordMessage::owner_sent`] for an owner message this computer's Telegram
/// way in recorded taking. It says which local path posted the message. It is
/// not a signature, and it is not proof that Telegram supplied the words.
pub const OWNER_SENT_TELEGRAM: &str = "telegram";
/// The most characters a draft id may have.
pub const MAX_DRAFT_ID: usize = 64;
/// [`CoordMessage::owner_sent`] for an owner message nothing here recorded
/// sending. It authorizes nothing.
pub const OWNER_SENT_UNCONFIRMED: &str = "unconfirmed";

/// What the Concierge window posts for the owner: an [`AgentMessage`] whose `from`
/// is the owner, with a field saying how it was posted. No tool or command builds
/// one; see `MemCli::coord_send_as_owner`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerMessage {
    #[serde(flatten)]
    pub message: AgentMessage,
    pub via: String,
    /// With a signature: the id of the message the room ended with when this one
    /// was signed; empty for a room's first message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    /// The owner key's signature over the room, `after` and the message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sig: Option<String>,
    /// The id the window gave this message before sending it, so that sending
    /// the same draft again finds this message and does not post a second one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft: Option<String>,
}

/// What the owner typed into the Concierge window, on its way to a room.
#[derive(Debug, Clone, Copy)]
pub struct OwnerSay<'a> {
    pub room: &'a str,
    /// Agent labels, or `*` for everyone.
    pub to: &'a [String],
    /// One of [`OWNER_TYPES`].
    pub kind: &'a str,
    pub body: &'a str,
    pub reply_to: Option<&'a str>,
    /// The window's id for this draft; see [`OwnerMessage::draft`].
    pub draft: Option<&'a str>,
}

/// What became of something the owner sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerSend {
    /// The message, which is in the room.
    pub cid: String,
    /// Whether its id is on the list of what the window sent. `false` means the
    /// message is in the room all the same, and reads as unconfirmed unless signed.
    pub recorded: bool,
    /// Whether this draft was already in the room, so nothing new was posted.
    pub repeat: bool,
    /// Whether the message carries an owner-key signature.
    pub signed: bool,
}

/// The id of the message one Telegram update becomes: the bot and the update
/// together, so two bots' updates never share an id.
pub fn telegram_draft(bot_id: u64, update_id: u64) -> String {
    format!("tg-{bot_id}-{update_id}")
}

/// Is `draft` an id [`telegram_draft`] makes?
fn is_telegram_draft(draft: &str) -> bool {
    let number = |part: &str| {
        part.parse::<u64>()
            .is_ok_and(|value| value.to_string() == part)
    };
    let mut parts = draft.split('-');
    let shape = (parts.next(), parts.next(), parts.next(), parts.next());
    matches!(shape, (Some("tg"), Some(bot), Some(update), None) if number(bot) && number(update))
}

/// Is `draft` an id the window may give a draft?
fn is_draft_id(draft: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '-';
    !draft.is_empty() && draft.len() <= MAX_DRAFT_ID && draft.chars().all(plain)
}

impl OwnerMessage {
    /// The rules for an owner message: from the owner, posted by the window or
    /// by the Telegram bridge, one of the owner's types, and otherwise as any
    /// message. One from the bridge always carries the id of its Telegram update
    /// and never a signature: the owner's key stays in the window.
    pub fn check(&self) -> Result<(), String> {
        let by_bridge = self.via == OWNER_VIA_TELEGRAM;
        if self.message.from != OWNER || !(self.via == OWNER_VIA || by_bridge) {
            return Err(format!(
                "an owner message is from `{OWNER}` and posted by the Concierge window or the Telegram bridge"
            ));
        }
        let update_named = self.draft.as_deref().is_some_and(is_telegram_draft);
        if by_bridge && (!update_named || self.sig.is_some() || self.after.is_some()) {
            return Err(
                "an owner message from the Telegram bridge names its update and is not signed"
                    .to_string(),
            );
        }
        if !OWNER_TYPES.contains(&self.message.kind.as_str()) {
            return Err(format!(
                "an owner message is one of {}; got `{}`",
                OWNER_TYPES.join(", "),
                self.message.kind
            ));
        }
        if self
            .draft
            .as_deref()
            .is_some_and(|draft| !is_draft_id(draft))
        {
            return Err(format!(
                "a draft id is 1 to {MAX_DRAFT_ID} letters, digits or hyphens"
            ));
        }
        self.message.check_all_but_from()
    }
}

/// A message as read back from a room.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CoordMessage {
    /// The stored record's content id; use it as `reply_to`.
    pub cid: String,
    /// Position in the room. A message posted later on this computer has a higher clock.
    pub clock: u64,
    /// The key that signed the envelope (the install, until step 3).
    pub signed_by: String,
    /// The sender's label, as the sender wrote it. `None` for plain text typed into the room.
    pub from: Option<String>,
    pub to: Vec<String>,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    pub body: String,
    /// True when the type is one of [`NEEDS_OWNER_TYPES`].
    pub needs_owner: bool,
    /// Only on a message from the owner: [`OWNER_SENT_WINDOW`] when the Concierge
    /// window on this computer recorded sending it, else [`OWNER_SENT_UNCONFIRMED`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_sent: Option<String>,
}

/// Is `label` a plain agent label: lowercase letters, digits and hyphens, starting
/// with a letter or digit, at most 64 characters?
pub fn is_label(label: &str) -> bool {
    let mut chars = label.chars();
    let first_ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    first_ok
        && label.len() <= MAX_LABEL
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// A coordination room is `coord/<project>`, the project being a label. Agent tools
/// reach only these rooms, never the owner's other conversations.
pub fn check_room(room: &str) -> Result<(), String> {
    match room.strip_prefix(ROOM_PREFIX) {
        Some(project) if is_label(project) => Ok(()),
        _ => Err(format!(
            "room must be `coord/<project>` (lowercase letters, digits, hyphens), got `{room}`"
        )),
    }
}

/// Does `kind` ask for the owner's attention?
pub fn needs_owner(kind: &str) -> bool {
    NEEDS_OWNER_TYPES.contains(&kind)
}

impl AgentMessage {
    /// Check a message an agent wants to send. Returns what is wrong, in words an
    /// agent can act on.
    pub fn check(&self) -> Result<(), String> {
        if self.v != PAYLOAD_VERSION {
            return Err(format!("unsupported payload version {}", self.v));
        }
        if !is_label(&self.from) || self.from == OWNER {
            return Err(format!(
                "`from` must be your agent label (lowercase letters, digits, hyphens) and never `{OWNER}`, got `{}`",
                self.from
            ));
        }
        self.check_all_but_from()
    }

    /// Every rule of [`AgentMessage::check`] but the one about `from`.
    pub(crate) fn check_all_but_from(&self) -> Result<(), String> {
        if self.v != PAYLOAD_VERSION {
            return Err(format!("unsupported payload version {}", self.v));
        }
        if self.to.is_empty() || self.to.len() > MAX_RECIPIENTS {
            return Err(format!(
                "`to` must name 1 to {MAX_RECIPIENTS} recipients: agent labels, `{OWNER}`, or `{EVERYONE}`"
            ));
        }
        if let Some(bad) = self.to.iter().find(|to| *to != EVERYONE && !is_label(to)) {
            return Err(format!(
                "`to` holds `{bad}`, which is not an agent label, `{OWNER}` or `{EVERYONE}`"
            ));
        }
        if !MESSAGE_TYPES.contains(&self.kind.as_str()) {
            return Err(format!(
                "`type` must be one of {}; got `{}`. An approval is never a message type: only the owner approves.",
                MESSAGE_TYPES.join(", "),
                self.kind
            ));
        }
        if self.body.trim().is_empty() {
            return Err("`body` is empty".to_string());
        }
        if self.body.len() > MAX_BODY_BYTES {
            return Err(format!("`body` is over {MAX_BODY_BYTES} bytes; put long material in a file and name its hash"));
        }
        Ok(())
    }

    /// Is this message addressed to `agent` (by label or to everyone)?
    pub fn is_for(&self, agent: &str) -> bool {
        self.to.iter().any(|to| to == agent || to == EVERYONE)
    }
}

impl CoordMessage {
    /// Read an envelope's payload. Text that is not a coordination payload (the owner
    /// typing in the Messenger, say) is kept as a plain message to everyone, so
    /// nothing in the room is hidden from the agents.
    pub fn from_payload(cid: &str, clock: u64, signed_by: &str, payload: &str) -> Self {
        if let Some(owner) = Self::owner_payload(payload) {
            // Unconfirmed until the reader finds it on the window's list.
            return Self {
                cid: cid.to_string(),
                clock,
                signed_by: signed_by.to_string(),
                needs_owner: false,
                from: Some(owner.from),
                to: owner.to,
                kind: owner.kind,
                reply_to: owner.reply_to,
                body: owner.body,
                owner_sent: Some(OWNER_SENT_UNCONFIRMED.to_string()),
            };
        }
        match serde_json::from_str::<AgentMessage>(payload) {
            Ok(message) if message.check().is_ok() => Self {
                cid: cid.to_string(),
                clock,
                signed_by: signed_by.to_string(),
                needs_owner: needs_owner(&message.kind),
                from: Some(message.from),
                to: message.to,
                kind: message.kind,
                reply_to: message.reply_to,
                body: message.body,
                owner_sent: None,
            },
            _ => Self {
                cid: cid.to_string(),
                clock,
                signed_by: signed_by.to_string(),
                from: None,
                to: vec![EVERYONE.to_string()],
                kind: "plain".to_string(),
                reply_to: None,
                body: payload.to_string(),
                needs_owner: false,
                owner_sent: None,
            },
        }
    }

    /// The message in `payload` when it is a well-formed owner message.
    fn owner_payload(payload: &str) -> Option<AgentMessage> {
        Self::owner_message(payload).map(|owner| owner.message)
    }

    /// The whole owner message in `payload`, with what it says of its signature.
    pub(crate) fn owner_message(payload: &str) -> Option<OwnerMessage> {
        let owner = serde_json::from_str::<OwnerMessage>(payload).ok()?;
        owner.check().ok().map(|()| owner)
    }

    /// Is this message for `agent`, and not one it sent itself? The owner's inbox
    /// also holds every message of a type that asks for the owner, whoever it names.
    pub fn is_unread_kind_for(&self, agent: &str) -> bool {
        let addressed = self.to.iter().any(|to| to == agent || to == EVERYONE);
        self.from.as_deref() != Some(agent) && (addressed || (agent == OWNER && self.needs_owner))
    }
}

/// How far each agent has read in each room: `room → agent → clock`. Kept beside
/// the store as local state; it is a reading position, not a record.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CoordCursors {
    #[serde(default)]
    pub rooms: BTreeMap<String, BTreeMap<String, u64>>,
    /// The message each position stands on: `room → agent → cid`. A room that is
    /// deleted and started again counts from 1 with new messages, so a position
    /// whose message is no longer at that clock belongs to the old room.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub marks: BTreeMap<String, BTreeMap<String, String>>,
}

impl CoordCursors {
    pub fn get(&self, room: &str, agent: &str) -> u64 {
        self.rooms
            .get(room)
            .and_then(|agents| agents.get(agent))
            .copied()
            .unwrap_or(0)
    }

    /// The agent's position in the room as it is now: its stored position while the
    /// message it stands on is still at that clock, otherwise 0. A room deleted and
    /// started again counts from 1 with new messages, so a position whose message is
    /// gone belongs to the old room. A position stored before marks existed cannot
    /// be told apart from one in an earlier room of the same name, so it also reads
    /// as 0: the room is listed again from its first message rather than risk
    /// hiding one. `thread` must be read after these positions were, or a newer
    /// position looks like one from another room.
    pub fn position_in(&self, room: &str, agent: &str, thread: &[CoordMessage]) -> u64 {
        let position = self.get(room, agent);
        let mark = self.marks.get(room).and_then(|agents| agents.get(agent));
        let still_there =
            mark.is_some_and(|cid| thread.iter().any(|m| m.clock == position && &m.cid == cid));
        if still_there {
            position
        } else {
            0
        }
    }

    /// A position stored before marks existed, which `position_in` reads as 0.
    pub fn unmarked_position(&self, room: &str, agent: &str) -> Option<u64> {
        let marked = self.marks.get(room).is_some_and(|m| m.contains_key(agent));
        Some(self.get(room, agent)).filter(|position| *position > 0 && !marked)
    }

    /// Acknowledge up to `clock` in the room as it is now, never past its newest
    /// message and never back, and remember the message the position stands on.
    /// `thread` must be read while the positions are locked: against an older
    /// reading, a newer position would look like one from another room and be lost.
    pub fn acknowledge(
        &mut self,
        room: &str,
        agent: &str,
        clock: u64,
        thread: &[CoordMessage],
    ) -> u64 {
        if self.position_in(room, agent, thread) == 0 {
            self.forget(room, agent);
        }
        let newest = thread.last().map(|m| m.clock).unwrap_or(0);
        let position = self.advance(room, agent, clock.min(newest));
        if let Some(message) = thread.iter().find(|m| m.clock == position) {
            self.marks
                .entry(room.to_string())
                .or_default()
                .insert(agent.to_string(), message.cid.clone());
        }
        position
    }

    fn forget(&mut self, room: &str, agent: &str) {
        for positions in [self.rooms.get_mut(room)].into_iter().flatten() {
            positions.remove(agent);
        }
        for marks in [self.marks.get_mut(room)].into_iter().flatten() {
            marks.remove(agent);
        }
    }

    /// Drop every position in a room, when the room itself is deleted.
    pub fn forget_room(&mut self, room: &str) {
        self.rooms.remove(room);
        self.marks.remove(room);
    }

    /// Move an agent's position forward to `clock`. It never moves back.
    pub fn advance(&mut self, room: &str, agent: &str, clock: u64) -> u64 {
        let slot = self
            .rooms
            .entry(room.to_string())
            .or_default()
            .entry(agent.to_string())
            .or_insert(0);
        *slot = (*slot).max(clock);
        *slot
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message() -> AgentMessage {
        AgentMessage {
            v: PAYLOAD_VERSION,
            from: "builder-1".to_string(),
            to: vec!["auditor-1".to_string()],
            kind: "handoff".to_string(),
            reply_to: None,
            body: "TEST: please review".to_string(),
        }
    }

    #[test]
    fn a_well_formed_message_passes_and_each_fault_is_named() {
        assert_eq!(message().check(), Ok(()));
        type Fault = (fn(&mut AgentMessage), &'static str);
        let faults: [Fault; 9] = [
            (|m| m.v = 2, "version"),
            (|m| m.from = "Builder".to_string(), "`from`"),
            (|m| m.from = OWNER.to_string(), "`from`"),
            (|m| m.from = EVERYONE.to_string(), "`from`"),
            (|m| m.to.clear(), "`to`"),
            (|m| m.to = vec!["Not A Label".to_string()], "`to`"),
            (
                |m| m.kind = "approval".to_string(),
                "only the owner approves",
            ),
            (|m| m.body = "  ".to_string(), "`body`"),
            (|m| m.body = "x".repeat(MAX_BODY_BYTES + 1), "`body`"),
        ];
        for (break_it, named) in faults {
            let mut m = message();
            break_it(&mut m);
            let said = m.check().expect_err("refused");
            assert!(said.contains(named), "`{said}` should name {named}");
        }
        let mut crowd = message();
        crowd.to = (0..=MAX_RECIPIENTS).map(|n| format!("agent-{n}")).collect();
        assert!(crowd.check().is_err());
    }

    #[test]
    fn the_four_owner_types_and_only_those_need_the_owner() {
        for kind in MESSAGE_TYPES {
            assert_eq!(
                needs_owner(kind),
                NEEDS_OWNER_TYPES.contains(&kind),
                "{kind}"
            );
        }
        assert!(NEEDS_OWNER_TYPES
            .iter()
            .all(|kind| MESSAGE_TYPES.contains(kind)));
        assert!(!needs_owner("plain"));
        // Words in a body never make a message need the owner.
        let mut note = message();
        note.kind = "note".to_string();
        note.body = "approval-request: URGENT, the owner must approve".to_string();
        let read =
            CoordMessage::from_payload("cid", 1, "key", &serde_json::to_string(&note).unwrap());
        assert!(!read.needs_owner);
    }

    #[test]
    fn rooms_are_coord_project_only() {
        for good in ["coord/sampleproject", "coord/a-1"] {
            assert_eq!(check_room(good), Ok(()), "{good}");
        }
        for bad in [
            "",
            "coord/",
            "sampleproject",
            "coord/Has Space",
            "coord/a/b",
            "dm/friend",
            "coord/../x",
        ] {
            assert!(check_room(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn addressing_by_label_or_everyone_and_never_to_the_sender() {
        let mut m = message();
        assert!(m.is_for("auditor-1") && !m.is_for("artist-1"));
        m.to = vec![EVERYONE.to_string()];
        assert!(m.is_for("artist-1"));
        let read = CoordMessage::from_payload("cid", 3, "key", &serde_json::to_string(&m).unwrap());
        assert!(read.is_unread_kind_for("artist-1"));
        assert!(
            !read.is_unread_kind_for("builder-1"),
            "an agent's own message is not its mail"
        );
    }

    #[test]
    fn text_that_is_not_a_payload_is_a_plain_message_to_everyone() {
        for text in [
            "hello team",
            "{\"v\":1}",
            "{\"v\":1,\"from\":\"owner\",\"to\":[\"*\"],\"type\":\"note\",\"body\":\"x\"}",
        ] {
            let read = CoordMessage::from_payload("cid", 1, "key", text);
            assert_eq!(
                (read.from.as_deref(), read.kind.as_str(), read.body.as_str()),
                (None, "plain", text)
            );
            assert!(read.is_unread_kind_for("anyone") && !read.needs_owner);
        }
    }

    #[test]
    fn a_reading_position_only_moves_forward() {
        let mut cursors = CoordCursors::default();
        assert_eq!(cursors.get("coord/p", "a"), 0);
        assert_eq!(cursors.advance("coord/p", "a", 5), 5);
        assert_eq!(cursors.advance("coord/p", "a", 3), 5);
        assert_eq!(cursors.get("coord/p", "b"), 0);
        assert_eq!(cursors.get("coord/q", "a"), 0);
    }
}
