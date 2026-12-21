//! Agent coordination tools (AGENT_COORDINATION_PROPOSAL.md, step 1).

use super::*;

pub(super) fn messages_json(messages: &[CoordMessage]) -> Value {
    serde_json::to_value(messages).unwrap_or_else(|_| json!([]))
}

/// A non-negative whole number argument, or `None` when it is absent.
pub(super) fn count_arg(args: &Value, key: &str) -> Result<Option<u64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("'{key}' must be a whole number, 0 or more")),
    }
}

/// The message this one answers, if it names one. A `reply_to` that is present
/// but is not text is refused, so a reply is never stored with its link dropped.
fn reply_target(args: &Value) -> Result<Option<String>, String> {
    match args.get("reply_to") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(cid)) => Ok(Some(cid.clone())),
        Some(_) => Err(
            "'reply_to' must be text: the `cid` of the message this answers. Nothing was sent."
                .to_string(),
        ),
    }
}

pub(super) fn tool_msg_send(mem: &MemCli, args: &Value) -> Result<String, String> {
    let room = arg(args, "room")?;
    let to = args
        .get("to")
        .and_then(Value::as_array)
        .ok_or("missing required argument 'to' (a list of recipients)")?
        .iter()
        .map(|one| {
            one.as_str()
                .map(str::to_string)
                .ok_or("'to' must hold only text")
        })
        .collect::<Result<Vec<_>, _>>()?;
    let message = AgentMessage {
        v: concierge_core::coordination::PAYLOAD_VERSION,
        from: arg(args, "from")?.to_string(),
        to,
        kind: arg(args, "type")?.to_string(),
        reply_to: reply_target(args)?,
        body: arg(args, "body")?.to_string(),
    };
    let cid = mem.coord_send(room, &message).map_err(|e| e.to_string())?;
    let sent = mem
        .coord_thread(room, 0)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|m| m.cid == cid.0);
    Ok(json!({ "sent": true, "cid": cid.0, "clock": sent.map(|m| m.clock) }).to_string())
}

pub(super) fn tool_msg_thread(mem: &MemCli, args: &Value) -> Result<String, String> {
    let room = arg(args, "room")?;
    let after = count_arg(args, "after")?.unwrap_or(0);
    let messages = mem.coord_thread(room, after).map_err(|e| e.to_string())?;
    Ok(json!({ "room": room, "messages": messages_json(&messages) }).to_string())
}

/// The message an acknowledgment names. It must be the message's `cid`: a clock
/// does not say which room it was read in, and a room started again reuses clocks.
fn handled_message(args: &Value) -> Result<Option<String>, String> {
    match args.get("ack") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(cid)) if !cid.trim().is_empty() => Ok(Some(cid.trim().to_string())),
        Some(_) => Err("'ack' must be the `cid` (text) of the message you have handled up to, as the inbox lists it. A clock number is not accepted: a room that is deleted and started again reuses the same clocks, so a number could mark messages you never read.".to_string()),
    }
}

/// Said with an inbox whose position an earlier version stored as a bare number.
const LISTED_AGAIN: &str = "Your reading position was stored by an earlier version, which could not \
tell this room from an earlier room of the same name. Nothing is hidden: the room is listed from its \
first message. Pass `ack` with the `cid` of the message you have handled up to and the list will not repeat.";

pub(super) fn tool_msg_inbox(
    mem: &MemCli,
    write_enabled: bool,
    args: &Value,
) -> Result<String, String> {
    let room = arg(args, "room")?;
    let agent = arg(args, "agent")?;
    let ack = handled_message(args)?;
    if ack.is_some() && !write_enabled {
        return Err("'ack' moves your reading position, which is a write; this server is running read-only. Call again without 'ack' to read.".to_string());
    }
    let unmarked = mem
        .coord_unmarked_position(room, agent)
        .map_err(|e| e.to_string())?;
    let (position, unread) = mem
        .coord_inbox(room, agent, ack.as_deref())
        .map_err(|e| e.to_string())?;
    let mut inbox = json!({ "room": room, "agent": agent, "read_through": position, "unread": messages_json(&unread) });
    if let Some(old) = unmarked.filter(|_| ack.is_none()) {
        inbox["listed_again"] = json!({ "old_position": old, "why": LISTED_AGAIN });
    }
    Ok(inbox.to_string())
}
