//! "You have mail" on a tool's answer (AGENT_COORDINATION_PROPOSAL.md, step 2).
//!
//! For a harness with no hook of its own to carry a notice (the Claude app):
//! when the server is started with `CONCIERGE_AGENT` naming its agent, the
//! answer to a tool call carries one more text block saying that new mail waits
//! in a project room. Unset, nothing is added. The agent hears only when it
//! calls a Concierge tool; this starts no turn.
//!
//! The notice is the one `coord mail` gives: a count, the room and the senders'
//! labels, never message text. It moves no reading position. It is remembered
//! as given only after the answer was written out, so an answer that could not
//! be written leaves the notice to be given again.

use super::*;

use concierge_core::coordination::{check_room, is_label};
use concierge_core::{mail_notice, RoomMail};

/// Whose mail this server tells about, and in which room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailNotices {
    agent: String,
    room: Option<String>,
}

fn switched_on(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

impl MailNotices {
    /// From the server's environment: `CONCIERGE_AGENT` (the agent's label),
    /// `CONCIERGE_ROOM` (limit to one room) and `CONCIERGE_MAIL_DISABLE`. A
    /// setting that cannot be used is named on stderr and switches notices off.
    pub fn from_env() -> Option<Self> {
        let setting = |name: &str| std::env::var(name).unwrap_or_default();
        let read = Self::read(
            &setting("CONCIERGE_AGENT"),
            &setting("CONCIERGE_ROOM"),
            switched_on(&setting("CONCIERGE_MAIL_DISABLE")),
        );
        read.unwrap_or_else(|why| {
            eprintln!("[concierge-mcp] mail notices are off: {why}");
            None
        })
    }

    /// `None` when no agent is named or notices are switched off.
    pub fn read(agent: &str, room: &str, disabled: bool) -> Result<Option<Self>, String> {
        let (agent, room) = (agent.trim(), room.trim());
        if agent.is_empty() || disabled {
            return Ok(None);
        }
        if !is_label(agent) {
            return Err(
                "CONCIERGE_AGENT must be an agent label (lowercase letters, digits, hyphens)"
                    .to_string(),
            );
        }
        if !room.is_empty() {
            check_room(room).map_err(|why| format!("CONCIERGE_ROOM: {why}"))?;
        }
        Ok(Some(Self {
            agent: agent.to_string(),
            room: (!room.is_empty()).then(|| room.to_string()),
        }))
    }

    /// Put the notice on a tool call's answer. Returns the mail it is about, for
    /// [`MailNotices::told`] once the answer is written. An answer that is a
    /// protocol error, and the answer to the inbox tool (which lists the mail
    /// itself), are left as they are.
    pub(super) fn add_to(
        &self,
        mem: &MemCli,
        params: Option<&Value>,
        response: &mut Value,
    ) -> Vec<RoomMail> {
        let tool = params
            .and_then(|p| p.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if matches!(tool, "concierge_msg_inbox" | "concierge.msg_inbox") {
            return Vec::new();
        }
        let Some(content) = response
            .pointer_mut("/result/content")
            .and_then(Value::as_array_mut)
        else {
            return Vec::new();
        };
        let news = match mem.coord_mail_news(&self.agent, self.room.as_deref()) {
            Ok(news) => news,
            Err(error) => {
                eprintln!("[concierge-mcp] the mail check failed: {error}");
                return Vec::new();
            }
        };
        if !news.is_empty() {
            content.push(json!({ "type": "text", "text": mail_notice(&self.agent, &news) }));
        }
        news
    }

    /// Remember the notice as given. Called only after the answer went out.
    pub(super) fn told(&self, mem: &MemCli, news: &[RoomMail]) {
        for mail in news {
            if let Err(error) = mem.coord_mail_told(&self.agent, &mail.room, &mail.newest_cid) {
                eprintln!(
                    "[concierge-mcp] the mail notice was given but not remembered, so it may be given again: {error}"
                );
            }
        }
    }
}
