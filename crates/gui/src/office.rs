//! Homestead Office (HOMESTEAD_OFFICE_PLAN.md): routes over a project's
//! coordination room, for the page that shows the room as a workspace. The `GET`
//! routes only read. The two `POST` routes are the owner's: one posts what the
//! owner typed, one moves the owner's reading position. They sit behind the
//! window's gate like every other write, and nothing else in the program posts
//! as the owner. Once the owner has made a signing key, sending needs it unlocked
//! in this window, and what is sent is signed.

use super::*;

use concierge_core::coordination::{check_room, OwnerSay, OwnerSend, OWNER};
use concierge_core::CoordMessage;

const OFFICE_HTML: &str = include_str!("office.html");
const OFFICE_TAB_JS: &str = include_str!("office_tab.js");

/// Bundle one of AG's Homestead Office files (`assets/homestead_office/`).
macro_rules! office_art {
    ($file:literal) => {
        (
            $file,
            include_bytes!(concat!("../../../assets/homestead_office/", $file)).as_slice(),
        )
    };
}

/// The art the page draws, by the name it asks for under `/office/art/`: AG's faceless
/// figures (one colour an agent, purple for a guest) and the boss, the room (floor,
/// walls and a guest's desk), then the comic strip's portraits and speaking mark, then
/// the clock keeper's progress board and meter pieces, then the cubicles: each agent's
/// floor, the glass partitions and posts, the command centre in two layers, the desks,
/// racks and chairs, the strip's wide panel backdrops, and the side benches, storage
/// and hallway furniture, then the boss board: its plate, rows, pills, wall board
/// and the mark of a message from the owner's phone. Only what the page places
/// is here; the packs' other views are not served.
const ART: [(&str, &[u8]); 105] = [
    office_art!("faceless/figure_claude.png"),
    office_art!("faceless/figure_codex.png"),
    office_art!("faceless/figure_clapp.png"),
    office_art!("faceless/figure_ag.png"),
    office_art!("faceless/figure_chad.png"),
    office_art!("faceless/figure_gemma.png"),
    office_art!("faceless/figure_guest.png"),
    office_art!("droid_boss.png"),
    office_art!("office_floor_slate_1_80x40.png"),
    office_art!("office_floor_slate_2_80x40.png"),
    office_art!("office_wall_panel_se.png"),
    office_art!("office_wall_panel_sw.png"),
    office_art!("office_wall_window_se.png"),
    office_art!("office_wall_window_sw.png"),
    office_art!("office_desk_sw.png"),
    office_art!("comic/comic_claude.png"),
    office_art!("comic/comic_codex.png"),
    office_art!("comic/comic_clapp.png"),
    office_art!("comic/comic_ag.png"),
    office_art!("comic/comic_chad.png"),
    office_art!("comic/comic_gemma.png"),
    office_art!("comic/comic_owner.png"),
    office_art!("comic/comic_guest.png"),
    office_art!("comic/comic_speaking_icon.png"),
    office_art!("progress/progress_wall_board_2tile_sw.png"),
    office_art!("progress/progress_clock_icon_32.png"),
    office_art!("progress/progress_hud_card_bg.png"),
    office_art!("progress/progress_bar_track.png"),
    office_art!("progress/progress_bar_fill_active.png"),
    office_art!("progress/progress_bar_fill_partial.png"),
    office_art!("progress/progress_bar_fill_paused.png"),
    office_art!("progress/progress_pip_done.png"),
    office_art!("progress/progress_pip_partial.png"),
    office_art!("progress/progress_pip_todo.png"),
    office_art!("cubicles/boss_command_floor_80x40.png"),
    office_art!("cubicles/cubicle_floor_ag_80x40.png"),
    office_art!("cubicles/cubicle_floor_chad_80x40.png"),
    office_art!("cubicles/cubicle_floor_clapp_80x40.png"),
    office_art!("cubicles/cubicle_floor_claude_80x40.png"),
    office_art!("cubicles/cubicle_floor_codex_80x40.png"),
    office_art!("cubicles/cubicle_floor_ace_80x40.png"),
    office_art!("cubicles/cubicle_floor_chatgpt_80x40.png"),
    office_art!("cubicles/cubicle_floor_gemma_80x40.png"),
    office_art!("cubicles/cubicle_partition_se.png"),
    office_art!("cubicles/cubicle_partition_sw.png"),
    office_art!("cubicles/cubicle_post.png"),
    office_art!("cubicles/boss_command_back_se.png"),
    office_art!("cubicles/boss_command_front_se.png"),
    office_art!("cubicles/cubicle_desk_ag_se.png"),
    office_art!("cubicles/cubicle_desk_chad_se.png"),
    office_art!("cubicles/cubicle_desk_clapp_se.png"),
    office_art!("cubicles/cubicle_desk_claude_se.png"),
    office_art!("cubicles/cubicle_desk_codex_sw.png"),
    office_art!("cubicles/cubicle_rack_ag_sw.png"),
    office_art!("cubicles/cubicle_rack_clapp_se.png"),
    office_art!("cubicles/cubicle_rack_claude_sw.png"),
    office_art!("cubicles/cubicle_rack_codex_sw.png"),
    office_art!("cubicles/cubicle_chair_se.png"),
    office_art!("cubicles/cubicle_chair_sw.png"),
    office_art!("cubicles/comic_wide_bg_ag.png"),
    office_art!("cubicles/comic_wide_bg_chad.png"),
    office_art!("cubicles/comic_wide_bg_gemma.png"),
    office_art!("cubicles/comic_wide_bg_alert.png"),
    office_art!("cubicles/comic_wide_bg_clapp.png"),
    office_art!("cubicles/comic_wide_bg_claude.png"),
    office_art!("cubicles/comic_wide_bg_codex.png"),
    office_art!("cubicles/comic_wide_bg_guest.png"),
    office_art!("cubicles/comic_wide_bg_owner.png"),
    office_art!("cubicles/cubicle_side_ag_sw.png"),
    office_art!("cubicles/cubicle_side_chad_se.png"),
    office_art!("cubicles/cubicle_side_clapp_se.png"),
    office_art!("cubicles/cubicle_side_claude_sw.png"),
    office_art!("cubicles/cubicle_side_codex_se.png"),
    office_art!("cubicles/cubicle_storage_ag_se.png"),
    office_art!("cubicles/cubicle_storage_chad_se.png"),
    office_art!("cubicles/cubicle_storage_clapp_sw.png"),
    office_art!("cubicles/cubicle_storage_claude_se.png"),
    office_art!("cubicles/cubicle_storage_codex_se.png"),
    office_art!("cubicles/cubicle_desk_ace_se.png"),
    office_art!("cubicles/cubicle_chair_ace_se.png"),
    office_art!("cubicles/cubicle_side_ace_se.png"),
    office_art!("cubicles/cubicle_storage_ace_se.png"),
    office_art!("cubicles/cubicle_desk_chatgpt_se.png"),
    office_art!("cubicles/cubicle_chair_chatgpt_se.png"),
    office_art!("cubicles/cubicle_storage_chatgpt_se.png"),
    office_art!("cubicles/cubicle_rack_chatgpt_se.png"),
    office_art!("cubicles/cubicle_desk_gemma_se.png"),
    office_art!("cubicles/cubicle_chair_gemma_se.png"),
    office_art!("cubicles/cubicle_storage_gemma_se.png"),
    office_art!("cubicles/cubicle_rack_gemma_se.png"),
    office_art!("cubicles/office_common_coffeetable_se.png"),
    office_art!("cubicles/office_common_couch_se.png"),
    office_art!("cubicles/office_common_couch_sw.png"),
    office_art!("cubicles/office_common_kitchenette_sw.png"),
    office_art!("cubicles/office_common_server_se.png"),
    office_art!("bossboard/bossboard_emblem_32.png"),
    office_art!("bossboard/bossboard_pill_answered.png"),
    office_art!("bossboard/bossboard_pill_blocking.png"),
    office_art!("bossboard/bossboard_pill_open.png"),
    office_art!("bossboard/bossboard_row_answered_bg.png"),
    office_art!("bossboard/bossboard_row_blocking_bg.png"),
    office_art!("bossboard/bossboard_row_open_bg.png"),
    office_art!("bossboard/bossboard_scoreboard_plate.png"),
    office_art!("bossboard/bossboard_telegram_badge_24.png"),
    office_art!("bossboard/bossboard_wall_2tile_se.png"),
];

/// `GET /office`: the page. It may be framed by this app's own pages (the Office
/// tab does); the room routes and every other response stay unframeable.
pub(super) fn office_page() -> Response {
    let mut page = Response::html(OFFICE_HTML);
    page.embeddable = true;
    page
}

/// `GET /office_tab.js`: the script that gives the window its Office tab.
pub(super) fn office_tab_script() -> Response {
    Response::new(
        200,
        "text/javascript; charset=utf-8",
        OFFICE_TAB_JS.as_bytes().to_vec(),
    )
}

/// `GET /office/art/<file>`: one of the bundled character sheets, or 404.
pub(super) fn office_art(file: &str) -> Response {
    match ART.iter().find(|(name, _)| *name == file) {
        Some((_, bytes)) => Response::new(200, "image/png", bytes.to_vec()),
        None => Response::not_found(),
    }
}

/// The most messages one answer carries; the page asks again for what follows.
const MAX_MESSAGES: usize = 500;

/// `GET /api/coord/rooms`: the names of the `coord/<project>` rooms in this store.
pub(super) fn coord_rooms_json(mem: &MemCli) -> CoreResult<String> {
    Ok(serde_json::json!({ "rooms": mem.coord_rooms()? }).to_string())
}

/// `GET /api/coord/room?room=coord/<project>&after=<clock>&at=<cid>`: the room's
/// verified messages after that position, oldest first. Any room that is not a
/// project coordination room is refused, so this never reads the owner's other
/// threads.
///
/// `at` is the message the asker holds at clock `after`. A room deleted and started
/// again reuses the same clocks, so a clock alone cannot tell the asker that what it
/// holds is another room's history. When `at` is not the message now at that clock,
/// the answer says `reset` and starts from the first message.
///
/// `last=<n>` asks for the newest `n` instead (500 at most), and with `before=<clock>`
/// for the `n` just before that message. `earlier` is then how many came before the first
/// one given. Without `before` the answer also carries what a page needs of the rest of the
/// room, so it can open at the end without reading the whole room: `board`, the messages
/// that ask for the owner, the owner's replies to them and the ones that only say they are
/// the owner's (each with its words cut short); and `people`, who has spoken, in the order
/// they first did.
///
/// `unread` is how many messages each agent the room names (and the owner) has
/// not yet marked read, so the page can show who has mail waiting. `same` is the
/// owner's list of earlier labels that are one agent (`earlier → now`), so the
/// page seats that agent once.
pub(super) fn coord_room_response(mem: &MemCli, query: &str) -> Response {
    let params = parse_query(query);
    let Some(room) = params.get("room").filter(|room| !room.is_empty()) else {
        return Response::bad_request("need ?room=coord/<project>");
    };
    if let Err(why) = check_room(room) {
        return Response::bad_request(&why);
    }
    let after = match params.get("after").map(|text| text.parse::<u64>()) {
        None => 0,
        Some(Ok(clock)) => clock,
        Some(Err(_)) => return Response::bad_request("`after` must be a whole number, 0 or more"),
    };
    let whole = |key: &str| match params.get(key).map(|text| text.parse::<u64>()) {
        None => Ok(None),
        Some(Ok(number)) if number > 0 => Ok(Some(number)),
        Some(_) => Err(Response::bad_request(&format!(
            "`{key}` must be a whole number, 1 or more"
        ))),
    };
    let (last, before) = match (whole("last"), whole("before")) {
        (Ok(last), Ok(before)) => (last, before),
        (Err(refusal), _) | (_, Err(refusal)) => return refusal,
    };
    if let Some(last) = last {
        return to_response(coord_room_end_json(mem, room, last, before));
    }
    let held = params.get("at").filter(|cid| !cid.is_empty());
    to_response(coord_room_json(mem, room, after, held.map(String::as_str)))
}

/// The most of a message's words the board carries; the page shows fewer.
const BOARD_CHARS: usize = 400;

/// The newest `last` messages of a room, or the `last` just before the clock `before`.
fn coord_room_end_json(
    mem: &MemCli,
    room: &str,
    last: u64,
    before: Option<u64>,
) -> CoreResult<String> {
    let (mut thread, unread) = mem.coord_room_status(room)?;
    let newest = thread.last().map(|message| message.clock).unwrap_or(0);
    let mut answer = serde_json::json!({
        "room": room, "after": 0, "reset": false, "newest": newest, "more": false,
        "unread": unread, "same": mem.coord_same_agents(room)?,
    });
    match before {
        Some(before) => thread.retain(|message| message.clock < before),
        None => {
            answer["board"] = serde_json::json!(board_of(&thread));
            answer["people"] = serde_json::json!(people_of(&thread));
        }
    }
    let last = usize::try_from(last).unwrap_or(MAX_MESSAGES);
    let earlier = thread.len().saturating_sub(last.min(MAX_MESSAGES));
    answer["earlier"] = serde_json::json!(earlier);
    answer["messages"] = serde_json::json!(thread.split_off(earlier));
    Ok(answer.to_string())
}

/// What the boss board is made from, in the room's order: every message that asks for the
/// owner, the owner's replies to those, and every message that only says it is the owner's.
fn board_of(thread: &[CoordMessage]) -> Vec<CoordMessage> {
    let asks: BTreeSet<&str> = thread
        .iter()
        .filter(|message| message.needs_owner)
        .map(|message| message.cid.as_str())
        .collect();
    let replies = |message: &CoordMessage| {
        message.from.as_deref() == Some(OWNER)
            && message
                .reply_to
                .as_deref()
                .is_some_and(|cid| asks.contains(cid))
    };
    let unconfirmed = |message: &CoordMessage| {
        message.owner_sent.as_deref() == Some(concierge_core::coordination::OWNER_SENT_UNCONFIRMED)
    };
    thread
        .iter()
        .filter(|message| message.needs_owner || replies(message) || unconfirmed(message))
        .map(|message| {
            let mut short = message.clone();
            short.body = message.body.chars().take(BOARD_CHARS).collect();
            short
        })
        .collect()
}

/// Every label that has spoken, in the order each first did.
fn people_of(thread: &[CoordMessage]) -> Vec<&str> {
    let mut people: Vec<&str> = Vec::new();
    for from in thread.iter().filter_map(|message| message.from.as_deref()) {
        if !people.contains(&from) {
            people.push(from);
        }
    }
    people
}

fn coord_room_json(mem: &MemCli, room: &str, after: u64, held: Option<&str>) -> CoreResult<String> {
    let (thread, unread) = mem.coord_room_status(room)?;
    let newest = thread.last().map(|message| message.clock).unwrap_or(0);
    let still_held = |cid: &str| thread.iter().any(|m| m.clock == after && m.cid == cid);
    let reset = after > 0 && held.is_some_and(|cid| !still_held(cid));
    let after = if reset { 0 } else { after };
    let mut messages: Vec<CoordMessage> = thread.into_iter().filter(|m| m.clock > after).collect();
    let more = messages.len() > MAX_MESSAGES;
    messages.truncate(MAX_MESSAGES);
    Ok(serde_json::json!({
        "room": room,
        "after": after,
        "reset": reset,
        "newest": newest,
        "more": more,
        "unread": unread,
        "same": mem.coord_same_agents(room)?,
        "messages": messages,
    })
    .to_string())
}

/// `GET /api/coord/owner/mail`: what waits for the owner, one entry for each
/// project room that holds unread mail for them, and the total. The Office tab
/// shows the total. Reads only.
pub(super) fn owner_mail_json(mem: &MemCli) -> CoreResult<String> {
    let rooms = mem.coord_mail(OWNER, None)?;
    let unread: u64 = rooms.iter().map(|room| room.unread).sum();
    let needs_owner: u64 = rooms.iter().map(|room| room.needs_owner).sum();
    Ok(
        serde_json::json!({ "unread": unread, "needs_owner": needs_owner, "rooms": rooms })
            .to_string(),
    )
}

/// `GET /api/coord/owner/inbox?room=coord/<project>`: the owner's inbox for one
/// room: the messages addressed to the owner or to everyone, and every message
/// of a type that asks for the owner, after the owner's reading position; oldest
/// first, with that position. `waits` is how many there are; with `last=<n>` only the
/// newest `n` of them are given. Reads only: nothing is marked read here.
pub(super) fn owner_inbox_response(mem: &MemCli, query: &str) -> Response {
    let params = parse_query(query);
    let Some(room) = params.get("room").filter(|room| !room.is_empty()) else {
        return Response::bad_request("need ?room=coord/<project>");
    };
    if let Err(why) = check_room(room) {
        return Response::bad_request(&why);
    }
    let last = match params.get("last").map(|text| text.parse::<usize>()) {
        None => usize::MAX,
        Some(Ok(last)) => last,
        Some(Err(_)) => return Response::bad_request("`last` must be a whole number"),
    };
    to_response(
        mem.coord_inbox(room, OWNER, None)
            .map(|(read_through, mut unread)| {
                let waits = unread.len();
                let unread = unread.split_off(waits.saturating_sub(last));
                let trouble = mem.coord_owner_check_trouble();
                serde_json::json!({ "room": room, "read_through": read_through, "unread": unread, "waits": waits, "trouble": trouble })
                    .to_string()
            }),
    )
}

/// The owner's POST routes, all under `/api/coord/owner/`.
pub(super) fn owner_post(mem: &MemCli, options: &GuiOptions, path: &str, body: &str) -> Response {
    match path {
        "/api/coord/owner/send" => owner_send(mem, options, body),
        "/api/coord/owner/read" => owner_read(mem, body),
        "/api/coord/owner/key/create" => owner_key_open(mem, options, body, true),
        "/api/coord/owner/key/unlock" => owner_key_open(mem, options, body, false),
        "/api/coord/owner/key/lock" => owner_key_lock(mem, options),
        _ => Response::not_found(),
    }
}

/// `POST /api/coord/owner/send` with `{room, to: [labels or "*"], type, body,
/// reply_to?, draft?}`: post what the owner typed into the window. `type` is
/// `note` when left out. `draft` is the page's id for this draft: sending it
/// again answers with the message already posted (`repeat`) and posts nothing.
///
/// An error answer means nothing was posted. `{sent: true, cid, recorded: false}`
/// means the message is in the room but could not be put on the list of what the
/// window sent; it is not to be sent again.
fn owner_send(mem: &MemCli, options: &GuiOptions, body: &str) -> Response {
    let value = match parse_body(body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let text = |key: &str| value.get(key).and_then(|item| item.as_str());
    let (Some(room), Some(said)) = (text("room"), text("body")) else {
        return Response::bad_request("need `room` and `body`");
    };
    let named = value.get("to").and_then(|to| to.as_array());
    let to: Option<Vec<String>> = named.and_then(|to| {
        let labels = to.iter().map(|label| label.as_str().map(str::to_string));
        labels.collect()
    });
    let Some(to) = to else {
        return Response::bad_request(
            "`to` must be a list of agent labels, or [\"*\"] for everyone",
        );
    };
    let say = OwnerSay {
        room,
        to: &to,
        kind: text("type").unwrap_or("note"),
        body: said,
        reply_to: text("reply_to"),
        draft: text("draft"),
    };
    // A draft that is already in the room is answered first, whatever the key's
    // state: saying what became of it posts nothing and signs nothing.
    match mem.coord_owner_draft_status(&say) {
        Ok(Some(sent)) => return owner_sent_response(&sent),
        Ok(None) => {}
        Err(error) => return to_response(Err(error)),
    }
    // With a key, only a signed message is sent, so the owner never sends an
    // unsigned one without knowing. A key file that cannot be read is `changed`.
    let state = owner_key_state(mem, options).unwrap_or("changed");
    if state != "none" && state != "unlocked" {
        return Response::forbidden_with_message(format!(
            "the owner key is {state}; nothing was sent"
        ));
    }
    let Ok(signer) = options.owner_signer.lock() else {
        return Response::error("the owner key could not be reached; nothing was sent".to_string());
    };
    match mem.coord_send_as_owner(&say, signer.as_ref()) {
        Ok(sent) => owner_sent_response(&sent),
        Err(error) => to_response(Err(error)),
    }
}

/// The answer for a message that is in the room.
fn owner_sent_response(sent: &OwnerSend) -> Response {
    Response::json(
        serde_json::json!({ "sent": true, "cid": sent.cid, "signed": sent.signed,
            "recorded": sent.recorded, "repeat": sent.repeat })
        .to_string(),
    )
}

/// Where the owner's key stands for this window: `none` (the owner has made no
/// key), `locked`, `unlocked`, or `changed` (the key file no longer holds the key
/// this window unlocked: someone has replaced it).
fn owner_key_state(mem: &MemCli, options: &GuiOptions) -> CoreResult<&'static str> {
    let public = mem.coord_owner_key_public()?;
    let signer = options.owner_signer.lock();
    let held = signer.as_ref().ok().and_then(|held| held.as_ref());
    Ok(match (public, held) {
        (None, None) => "none",
        (Some(_), None) => "locked",
        (Some(public), Some(held)) if held.public_hex() == public => "unlocked",
        _ => "changed",
    })
}

/// `GET /api/coord/owner/key`: the state of the owner's key (see
/// [`owner_key_state`]) and a short mark of its public half, for the owner to
/// know it by. A key file that cannot be read is `changed`. `trouble` says why
/// owner messages cannot be checked, when they cannot; the page asks here often,
/// so it learns of that without waiting for new mail. Never the key.
pub(super) fn owner_key_response(mem: &MemCli, options: &GuiOptions) -> Response {
    let state = owner_key_state(mem, options).unwrap_or("changed");
    let mark = mem.coord_owner_key_public().ok().flatten().map(|public| {
        let short: String = public.chars().take(8).collect();
        short
    });
    let trouble = mem.coord_owner_check_trouble();
    Response::json(
        serde_json::json!({ "state": state, "mark": mark, "trouble": trouble }).to_string(),
    )
}

/// `POST /api/coord/owner/key/create` and `…/unlock`, each with `{passphrase}`:
/// make the owner's key, or open the one there is, and hold it in this window.
fn owner_key_open(mem: &MemCli, options: &GuiOptions, body: &str, create: bool) -> Response {
    let value = match parse_body(body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let Some(passphrase) = value.get("passphrase").and_then(|item| item.as_str()) else {
        return Response::bad_request("need `passphrase`");
    };
    let opened = if create {
        mem.coord_owner_key_create(passphrase)
    } else {
        mem.coord_owner_key_unlock(passphrase)
    };
    let signer = match opened {
        Ok(signer) => signer,
        Err(error) => return Response::forbidden_with_message(error.to_string()),
    };
    match options.owner_signer.lock() {
        Ok(mut held) => *held = Some(signer),
        Err(_) => return Response::error("the owner key could not be kept".to_string()),
    }
    owner_key_response(mem, options)
}

/// `POST /api/coord/owner/key/lock`: forget the opened key. Sending then needs
/// the passphrase again.
fn owner_key_lock(mem: &MemCli, options: &GuiOptions) -> Response {
    if let Ok(mut held) = options.owner_signer.lock() {
        *held = None;
    }
    owner_key_response(mem, options)
}

/// `POST /api/coord/owner/read` with `{room, cid}`: the owner has read up to that
/// message. Moves the owner's reading position forward to it, never back, and
/// answers with the position and how many messages still wait.
fn owner_read(mem: &MemCli, body: &str) -> Response {
    let value = match parse_body(body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let text = |key: &str| value.get(key).and_then(|item| item.as_str());
    let (Some(room), Some(cid)) = (text("room"), text("cid")) else {
        return Response::bad_request("need `room` and `cid`");
    };
    to_response(mem.coord_inbox(room, OWNER, Some(cid)).map(|(read_through, unread)| {
        serde_json::json!({ "room": room, "read_through": read_through, "unread": unread.len() })
            .to_string()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use concierge_core::coordination::PAYLOAD_VERSION;
    use concierge_core::AgentMessage;

    const ROOM: &str = "coord/test-project";

    fn store() -> (tempfile::TempDir, MemCli) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mem = MemCli::new(dir.path());
        (dir, mem)
    }

    fn send(mem: &MemCli, room: &str, from: &str, body: &str) {
        let message = AgentMessage {
            v: PAYLOAD_VERSION,
            from: from.to_string(),
            to: vec!["*".to_string()],
            kind: "note".to_string(),
            reply_to: None,
            body: body.to_string(),
        };
        mem.coord_send(room, &message).expect("send");
    }

    fn answer(mem: &MemCli, path: &str, query: &str) -> (u16, serde_json::Value) {
        let response = handle(mem, path, query);
        let value = serde_json::from_slice(&response.body).expect("a JSON answer");
        (response.status, value)
    }

    fn clocks(value: &serde_json::Value) -> Vec<u64> {
        value["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .map(|message| message["clock"].as_u64().expect("clock"))
            .collect()
    }

    #[test]
    fn the_page_and_its_art_are_served_and_the_page_never_builds_html_from_messages() {
        let (_dir, mem) = store();
        let page = handle(&mem, "/office", "room=coord/test-project");
        let html = String::from_utf8_lossy(&page.body).into_owned();
        assert_eq!(page.status, 200);
        assert!(html.contains("/api/coord/room?room=") && html.contains("/api/coord/rooms"));
        for unsafe_sink in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
            "eval(",
        ] {
            assert!(!html.contains(unsafe_sink), "{unsafe_sink}");
        }
        for (name, bytes) in ART {
            let art = handle(&mem, &format!("/office/art/{name}"), "");
            assert_eq!((art.status, art.content_type), (200, "image/png"), "{name}");
            assert_eq!(art.body, bytes);
            assert!(html.contains(name), "the page uses {name}");
        }
        for missing in [
            "/office/art/",
            "/office/art/../lib.rs",
            "/office/art/logo.png",
            "/office/art/droid_builder.png",
            "/office/art/comic/../droid_boss.png",
            "/office/art/comic/manifest.json",
            "/office/art/cubicles/manifest.json",
            "/office/art/bossboard/manifest.json",
            "/office/art/bossboard/bossboard_office_mockup.png",
            "/office/art/cubicles/cubicles_office_mockup.png",
            "/office/art/comic/comic_panel_bg_claude.png",
            "/office/art/office_holo_console_se.png",
        ] {
            assert_eq!(handle(&mem, missing, "").status, 404, "{missing}");
        }
    }

    #[test]
    fn only_the_page_may_be_framed_and_only_by_this_app() {
        let (_dir, mem) = store();
        assert!(handle(&mem, "/office", "").embeddable);
        for (path, query) in [
            ("/api/coord/rooms", ""),
            ("/api/coord/room", "room=coord/test-project"),
            ("/office/art/droid_boss.png", ""),
        ] {
            assert!(!handle(&mem, path, query).embeddable, "{path}");
        }
    }

    #[test]
    fn a_room_lists_the_earlier_labels_the_owner_has_said_are_one_agent() {
        let (dir, mem) = store();
        send(&mem, ROOM, "artist-old-name", "TEST one");
        let (_, plain) = answer(&mem, "/api/coord/room", "room=coord/test-project");
        assert_eq!(plain["same"], serde_json::json!({}));

        let listed = serde_json::json!({
            ROOM: { "artist-old-name": "artist-1", "Not A Label": "artist-1",
                    "loop-a": "loop-b", "loop-b": "loop-a", "self-1": "self-1" },
            "coord/other-project": { "builder-0": "builder-1" },
        });
        let file = dir.path().join(".concierge/coord-same-agent.json");
        std::fs::write(file, listed.to_string()).expect("write");
        let (_, room) = answer(&mem, "/api/coord/room", "room=coord/test-project");
        assert_eq!(
            room["same"],
            serde_json::json!({ "artist-old-name": "artist-1" })
        );
        // The messages and the counts are as they were: nothing stored is renamed.
        assert_eq!(room["messages"][0]["from"], "artist-old-name");
        assert_eq!(room["unread"], plain["unread"]);
    }

    #[test]
    fn the_room_list_holds_only_project_coordination_rooms() {
        let (_dir, mem) = store();
        let (status, empty) = answer(&mem, "/api/coord/rooms", "");
        assert_eq!((status, &empty["rooms"]), (200, &serde_json::json!([])));

        send(&mem, ROOM, "builder-1", "TEST one");
        send(&mem, "coord/other-project", "builder-1", "TEST two");
        mem.post_message("conservation", "TEST not a project room")
            .expect("post");
        let (_, listed) = answer(&mem, "/api/coord/rooms", "");
        assert_eq!(
            listed["rooms"],
            serde_json::json!(["coord/other-project", ROOM])
        );
    }

    #[test]
    fn a_room_answers_with_its_messages_in_order_and_after_filters_them() {
        let (_dir, mem) = store();
        let (status, empty) = answer(&mem, "/api/coord/room", "room=coord/test-project");
        assert_eq!(status, 200);
        assert_eq!(
            (clocks(&empty), &empty["newest"]),
            (vec![], &serde_json::json!(0))
        );

        send(&mem, ROOM, "builder-1", "TEST one");
        send(&mem, ROOM, "auditor-1", "TEST two");
        send(&mem, ROOM, "artist-1", "TEST three");
        let (_, all) = answer(&mem, "/api/coord/room", "room=coord/test-project");
        assert_eq!(clocks(&all), vec![1, 2, 3]);
        assert_eq!(all["messages"][1]["from"], "auditor-1");
        assert_eq!(all["messages"][1]["type"], "note");
        assert_eq!(all["messages"][1]["to"], serde_json::json!(["*"]));
        assert_eq!(
            (&all["newest"], &all["more"]),
            (&serde_json::json!(3), &serde_json::json!(false))
        );

        let (_, later) = answer(&mem, "/api/coord/room", "room=coord/test-project&after=2");
        assert_eq!(clocks(&later), vec![3]);
        let (_, none) = answer(&mem, "/api/coord/room", "room=coord/test-project&after=3");
        assert_eq!(
            (clocks(&none), &none["newest"]),
            (vec![], &serde_json::json!(3))
        );
    }

    fn ask_owner(mem: &MemCli, body: &str) -> String {
        let message = AgentMessage {
            v: PAYLOAD_VERSION,
            from: "auditor-1".to_string(),
            to: vec![OWNER.to_string()],
            kind: "question".to_string(),
            reply_to: None,
            body: body.to_string(),
        };
        mem.coord_send(ROOM, &message).expect("send").0
    }

    #[test]
    fn a_room_opened_at_its_end_carries_the_whole_board_and_who_has_spoken() {
        let (_dir, mem) = store();
        let asked = ask_owner(&mem, &"TEST long ".repeat(100));
        let reply = OwnerSay {
            room: ROOM,
            to: &["auditor-1".to_string()],
            kind: "reply",
            body: "TEST answer",
            reply_to: Some(&asked),
            draft: None,
        };
        let answered = mem.coord_send_as_owner(&reply, None).expect("reply").cid;
        for n in 0..10 {
            send(&mem, ROOM, "builder-1", &format!("TEST {n}"));
        }
        let (status, end) = answer(&mem, "/api/coord/room", "room=coord/test-project&last=3");
        assert_eq!((status, clocks(&end)), (200, vec![10, 11, 12]));
        assert_eq!((&end["earlier"], &end["newest"]), (&9.into(), &12.into()));
        assert_eq!(end["more"], false);
        let board = end["board"].as_array().expect("board");
        let cids: Vec<&str> = board.iter().filter_map(|m| m["cid"].as_str()).collect();
        assert_eq!(cids, [asked.as_str(), answered.as_str()]);
        assert_eq!(board[0]["body"].as_str().map(str::len), Some(BOARD_CHARS));
        assert_eq!(
            board[1]["owner_sent"], "window",
            "the page judges the reply by this"
        );
        assert_eq!(
            end["people"],
            serde_json::json!(["auditor-1", "owner", "builder-1"])
        );
        // The unread counts are the same as in a whole read.
        let (_, all) = answer(&mem, "/api/coord/room", "room=coord/test-project");
        assert_eq!(end["unread"], all["unread"]);
    }

    #[test]
    fn earlier_messages_are_read_back_to_the_first_with_none_missed_or_twice() {
        let (_dir, mem) = store();
        for n in 1..=10 {
            send(&mem, ROOM, "builder-1", &format!("TEST {n}"));
        }
        let (mut before, mut got) = (String::new(), Vec::new());
        loop {
            let query = format!("room=coord/test-project&last=4{before}");
            let (_, part) = answer(&mem, "/api/coord/room", &query);
            assert_eq!(part.get("board").is_some(), before.is_empty());
            let these = clocks(&part);
            before = format!("&before={}", these[0]);
            got.splice(0..0, these);
            if part["earlier"] == 0 {
                break;
            }
        }
        assert_eq!(got, (1..=10).collect::<Vec<u64>>());
        let (_, none) = answer(
            &mem,
            "/api/coord/room",
            "room=coord/test-project&last=4&before=1",
        );
        assert_eq!((clocks(&none), &none["earlier"]), (vec![], &0.into()));
        let empty = answer(&mem, "/api/coord/room", "room=coord/nothing-here&last=4").1;
        assert_eq!(
            (clocks(&empty), &empty["board"]),
            (vec![], &serde_json::json!([]))
        );
        for bad in ["last=0", "last=x", "last=4&before=x"] {
            let query = format!("room=coord/test-project&{bad}");
            assert_eq!(answer(&mem, "/api/coord/room", &query).0, 400, "{bad}");
        }
    }

    #[test]
    fn the_inbox_gives_the_newest_and_says_how_many_wait() {
        let (_dir, mem) = store();
        for n in 1..=5 {
            send(&mem, ROOM, "builder-1", &format!("TEST {n}"));
        }
        let room = "room=coord/test-project";
        let (_, all) = answer(&mem, "/api/coord/owner/inbox", room);
        let (_, two) = answer(&mem, "/api/coord/owner/inbox", &format!("{room}&last=2"));
        let count = |value: &serde_json::Value| value["unread"].as_array().map(Vec::len);
        assert_eq!((count(&all), &all["waits"]), (Some(5), &5.into()));
        assert_eq!((count(&two), &two["waits"]), (Some(2), &5.into()));
        assert_eq!(two["unread"][1]["clock"], 5);
    }

    /// Ask for what follows the last message of `held`, naming that message.
    fn following(mem: &MemCli, held: &serde_json::Value) -> serde_json::Value {
        let last = held["messages"].as_array().expect("messages").last();
        let last = last.expect("a message to stand on");
        let query = format!(
            "room=coord/test-project&after={}&at={}",
            last["clock"],
            last["cid"].as_str().expect("cid")
        );
        answer(mem, "/api/coord/room", &query).1
    }

    fn bodies(value: &serde_json::Value) -> Vec<String> {
        let messages = value["messages"].as_array().expect("messages");
        let body = |m: &serde_json::Value| m["body"].as_str().expect("body").to_string();
        messages.iter().map(body).collect()
    }

    fn refill(mem: &MemCli, which: &str, total: usize) {
        mem.delete_thread(ROOM).expect("delete");
        for n in 1..=total {
            send(mem, ROOM, "builder-1", &format!("TEST {which} {n}"));
        }
    }

    #[test]
    fn a_room_started_again_is_answered_from_its_first_message_whatever_its_length() {
        use concierge_core::index::IndexBackend;
        for backend in [IndexBackend::Json, IndexBackend::Sqlite] {
            let dir = tempfile::tempdir().expect("tempdir");
            let mem = MemCli::new_with_backend(dir.path(), backend);
            for n in 1..=4 {
                send(&mem, ROOM, "builder-1", &format!("TEST old {n}"));
            }
            let (_, held) = answer(&mem, "/api/coord/room", "room=coord/test-project");
            // Nothing changed: no reset, nothing new, then only what is new.
            let same = following(&mem, &held);
            assert_eq!(
                (&same["reset"], bodies(&same).len()),
                (&serde_json::json!(false), 0)
            );
            send(&mem, ROOM, "builder-1", "TEST old 5");
            let grown = following(&mem, &held);
            assert_eq!(
                (&grown["reset"], bodies(&grown)),
                (&serde_json::json!(false), vec!["TEST old 5".to_string()])
            );

            // Emptied, shorter, the same length and longer: each is another room.
            for (which, total) in [("gone", 0), ("short", 2), ("equal", 4), ("long", 7)] {
                refill(&mem, which, total);
                let again = following(&mem, &held);
                let expected: Vec<String> =
                    (1..=total).map(|n| format!("TEST {which} {n}")).collect();
                assert_eq!(again["reset"], true, "{which}");
                assert_eq!(again["after"], 0, "{which}");
                assert_eq!(bodies(&again), expected, "{which}");
            }
            // Without `at` the answer is by clock alone, as before.
            let (_, bare) = answer(&mem, "/api/coord/room", "room=coord/test-project&after=4");
            assert_eq!(
                (&bare["reset"], clocks(&bare)),
                (&serde_json::json!(false), vec![5, 6, 7])
            );
        }
    }

    #[test]
    fn a_room_says_how_much_each_agent_has_not_marked_read_and_asking_marks_nothing() {
        let (dir, mem) = store();
        let (_, empty) = answer(&mem, "/api/coord/room", "room=coord/test-project");
        assert_eq!(empty["unread"], serde_json::json!({ "owner": 0 }));

        send(&mem, ROOM, "builder-1", "TEST one");
        send(&mem, ROOM, "auditor-1", "TEST two");
        let (_, room) = answer(&mem, "/api/coord/room", "room=coord/test-project");
        let two = serde_json::json!({ "auditor-1": 1, "builder-1": 1, "owner": 2 });
        assert_eq!(room["unread"], two);
        // The counts are for the whole room, whatever part of it was asked for.
        let (_, later) = answer(&mem, "/api/coord/room", "room=coord/test-project&after=2");
        assert_eq!((clocks(&later), &later["unread"]), (vec![], &two));
        assert!(
            !dir.path().join(".concierge/coord-cursors.json").exists(),
            "the page reads positions and never writes one"
        );

        let newest = room["messages"][1]["cid"].as_str().expect("cid");
        mem.coord_inbox(ROOM, "builder-1", Some(newest))
            .expect("ack");
        let (_, read) = answer(&mem, "/api/coord/room", "room=coord/test-project");
        assert_eq!(
            read["unread"],
            serde_json::json!({ "auditor-1": 1, "builder-1": 0, "owner": 2 })
        );
    }

    #[test]
    fn a_room_that_is_not_a_project_room_or_a_bad_position_is_refused() {
        let (_dir, mem) = store();
        mem.post_message("conservation", "TEST private words")
            .expect("post");
        for query in [
            "",
            "room=",
            "room=conservation",
            "room=dm/friend",
            "room=coord/Not%20A%20Label",
            "room=coord/test-project&after=-1",
            "room=coord/test-project&after=soon",
        ] {
            let (status, refused) = answer(&mem, "/api/coord/room", query);
            assert_eq!(status, 400, "{query}");
            assert!(refused.get("messages").is_none(), "{query}");
            assert!(!refused.to_string().contains("private words"), "{query}");
        }
    }

    #[test]
    fn message_text_comes_back_as_data_exactly_as_written() {
        let (_dir, mem) = store();
        let text = "TEST <script>alert(1)</script> & \"quotes\"\nsecond line";
        send(&mem, ROOM, "builder-1", text);
        let (_, room) = answer(&mem, "/api/coord/room", "room=coord/test-project");
        assert_eq!(room["messages"][0]["body"], text);
    }

    #[test]
    fn a_long_room_is_answered_in_parts_that_join_without_a_gap() {
        let (_dir, mem) = store();
        let total = MAX_MESSAGES as u64 + 3;
        for n in 1..=total {
            send(&mem, ROOM, "builder-1", &format!("TEST {n}"));
        }
        let (_, first) = answer(&mem, "/api/coord/room", "room=coord/test-project");
        let got = clocks(&first);
        assert_eq!(got, (1..=MAX_MESSAGES as u64).collect::<Vec<_>>());
        assert_eq!(
            (&first["more"], &first["newest"]),
            (&serde_json::json!(true), &serde_json::json!(total))
        );
        let next = format!("room=coord/test-project&after={}", got[got.len() - 1]);
        let (_, rest) = answer(&mem, "/api/coord/room", &next);
        assert_eq!(
            clocks(&rest),
            ((MAX_MESSAGES as u64 + 1)..=total).collect::<Vec<_>>()
        );
        assert_eq!(rest["more"], false);
    }

    /// Post one message of `kind` from `from` to `to`.
    fn post(mem: &MemCli, from: &str, to: &str, kind: &str, body: &str) {
        let message = AgentMessage {
            v: PAYLOAD_VERSION,
            from: from.to_string(),
            to: vec![to.to_string()],
            kind: kind.to_string(),
            reply_to: None,
            body: body.to_string(),
        };
        mem.coord_send(ROOM, &message).expect("send");
    }

    #[test]
    fn the_owners_inbox_holds_what_is_for_them_and_what_asks_for_them() {
        let (_dir, mem) = store();
        let (_, empty) = answer(&mem, "/api/coord/owner/mail", "");
        assert_eq!(
            empty,
            serde_json::json!({ "unread": 0, "needs_owner": 0, "rooms": [] })
        );
        post(
            &mem,
            "builder-1",
            "auditor-1",
            "note",
            "TEST 1 between agents",
        );
        post(&mem, "builder-1", "owner", "note", "TEST 2 to the owner");
        post(
            &mem,
            "auditor-1",
            "builder-1",
            "question",
            "TEST 3 asks for the owner",
        );
        post(&mem, "auditor-1", "*", "note", "TEST 4 to everyone");
        let (status, inbox) = answer(&mem, "/api/coord/owner/inbox", "room=coord/test-project");
        assert_eq!(
            (status, &inbox["read_through"]),
            (200, &serde_json::json!(0))
        );
        let unread = inbox["unread"].as_array().expect("unread");
        let clocks: Vec<u64> = unread
            .iter()
            .map(|m| m["clock"].as_u64().unwrap())
            .collect();
        assert_eq!(clocks, vec![2, 3, 4]);
        assert_eq!(unread[1]["needs_owner"], true);
        let (_, mail) = answer(&mem, "/api/coord/owner/mail", "");
        assert_eq!(
            (&mail["unread"], &mail["needs_owner"]),
            (&serde_json::json!(3), &serde_json::json!(1))
        );
        assert_eq!(mail["rooms"][0]["room"], ROOM);
        assert_eq!(
            mail["rooms"][0]["from"],
            serde_json::json!(["auditor-1", "builder-1"])
        );
    }

    #[test]
    fn the_owners_inbox_follows_their_reading_position_and_reading_marks_nothing() {
        let (_dir, mem) = store();
        post(&mem, "builder-1", "owner", "note", "TEST 1");
        post(&mem, "builder-1", "owner", "note", "TEST 2");
        for _ in 0..2 {
            let (_, inbox) = answer(&mem, "/api/coord/owner/inbox", "room=coord/test-project");
            assert_eq!(inbox["unread"].as_array().expect("unread").len(), 2);
        }
        let first = mem.coord_thread(ROOM, 0).expect("thread")[0].cid.clone();
        mem.coord_inbox(ROOM, "owner", Some(&first)).expect("ack");
        let (_, inbox) = answer(&mem, "/api/coord/owner/inbox", "room=coord/test-project");
        assert_eq!(inbox["read_through"], 1);
        assert_eq!(inbox["unread"].as_array().expect("unread").len(), 1);
        let (_, mail) = answer(&mem, "/api/coord/owner/mail", "");
        assert_eq!(mail["unread"], 1);
    }

    #[test]
    fn the_owners_inbox_is_refused_for_anything_but_a_project_room() {
        let (_dir, mem) = store();
        for query in [
            "",
            "room=",
            "room=room-of-the-owner",
            "room=coord/test-project/outbox/x",
        ] {
            let (status, _) = answer(&mem, "/api/coord/owner/inbox", query);
            assert_eq!(status, 400, "{query}");
        }
    }

    /// The window loads the tab's script, and the shared script holds none of it.
    #[test]
    fn the_office_tab_has_its_own_script() {
        let (_dir, mem) = store();
        let script = handle(&mem, "/office_tab.js", "");
        assert_eq!(script.status, 200);
        assert!(script.content_type.starts_with("text/javascript"));
        assert!(String::from_utf8_lossy(&script.body).contains("/api/coord/owner/mail"));
        assert!(INDEX_HTML.contains(r#"<script src="/office_tab.js"></script>"#));
        assert!(INDEX_HTML.contains(r#"id="office-viewport""#));
        assert!(!APP_JS.contains("office-viewport"));
    }

    fn posted(mem: &MemCli, path: &str, body: serde_json::Value) -> (u16, serde_json::Value) {
        posted_in(mem, &GuiOptions::default(), path, body)
    }

    /// A POST to one window: `window` keeps what it has unlocked between calls.
    fn posted_in(
        mem: &MemCli,
        window: &GuiOptions,
        path: &str,
        body: serde_json::Value,
    ) -> (u16, serde_json::Value) {
        let response = handle_mutation(mem, window, path, &body.to_string());
        let value = serde_json::from_slice(&response.body).expect("a JSON answer");
        (response.status, value)
    }

    fn key_state(mem: &MemCli, window: &GuiOptions) -> serde_json::Value {
        let response = handle_with_options(mem, window, "/api/coord/owner/key", "");
        serde_json::from_slice(&response.body).expect("a JSON answer")
    }

    #[test]
    fn with_a_key_the_owner_unlocks_once_and_what_they_send_is_signed() {
        let (_dir, mem) = store();
        let window = GuiOptions::default();
        let say = serde_json::json!({ "room": ROOM, "to": ["*"], "body": "TEST" });
        assert_eq!(
            key_state(&mem, &window),
            serde_json::json!({ "state": "none", "mark": null, "trouble": null })
        );
        let pass = serde_json::json!({ "passphrase": "TEST correct horse" });
        for bad in [
            serde_json::json!({}),
            serde_json::json!({ "passphrase": "short" }),
        ] {
            assert!(posted_in(&mem, &window, "/api/coord/owner/key/create", bad).0 >= 400);
        }
        let (status, made) = posted_in(&mem, &window, "/api/coord/owner/key/create", pass.clone());
        assert_eq!(
            (status, &made["state"]),
            (200, &serde_json::json!("unlocked"))
        );
        assert_eq!(made["mark"].as_str().map(str::len), Some(8));
        let (_, sent) = posted_in(&mem, &window, "/api/coord/owner/send", say.clone());
        assert_eq!(sent["signed"], true);
        // Locked, or in another window that has not unlocked: nothing is sent.
        assert_eq!(
            posted_in(
                &mem,
                &window,
                "/api/coord/owner/key/lock",
                serde_json::json!({})
            )
            .1["state"],
            "locked"
        );
        for closed in [&window, &GuiOptions::default()] {
            let (status, refused) = posted_in(&mem, closed, "/api/coord/owner/send", say.clone());
            assert_eq!(status, 403);
            assert!(refused["error"].as_str().unwrap_or("").contains("locked"));
        }
        let wrong = serde_json::json!({ "passphrase": "TEST wrong horse" });
        assert_eq!(
            posted_in(&mem, &window, "/api/coord/owner/key/unlock", wrong).0,
            403
        );
        assert_eq!(key_state(&mem, &window)["state"], "locked");
        assert!(posted_in(&mem, &window, "/api/coord/owner/key/create", pass.clone()).0 >= 400);
        assert_eq!(
            posted_in(&mem, &window, "/api/coord/owner/key/unlock", pass).0,
            200
        );
        assert_eq!(
            posted_in(&mem, &window, "/api/coord/owner/send", say).1["signed"],
            true
        );
        let (_, room) = answer(&mem, "/api/coord/room", "room=coord/test-project");
        let read: Vec<&str> = room["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .map(|m| m["owner_sent"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(read, vec!["signed", "signed"]);
        // Nothing the window answers holds the passphrase or the key.
        let text = key_state(&mem, &window).to_string() + &room.to_string();
        assert!(!text.contains("horse") && !text.contains("sealed"));
    }

    #[test]
    fn a_key_file_changed_under_an_unlocked_window_stops_sending_and_says_so() {
        let (dir, mem) = store();
        let window = GuiOptions::default();
        let pass = serde_json::json!({ "passphrase": "TEST correct horse" });
        posted_in(&mem, &window, "/api/coord/owner/key/create", pass);
        let path = find_file(dir.path(), "owner-key.json");
        let text = std::fs::read_to_string(&path).expect("key file");
        let public = text.split('"').nth(5).expect("public").to_string();
        std::fs::write(&path, text.replace(&public, &"ab".repeat(32))).expect("write");
        assert_eq!(key_state(&mem, &window)["state"], "changed");
        let say = serde_json::json!({ "room": ROOM, "to": ["*"], "body": "TEST" });
        let (status, refused) = posted_in(&mem, &window, "/api/coord/owner/send", say);
        assert_eq!(status, 403);
        assert!(refused["error"].as_str().unwrap_or("").contains("changed"));
        std::fs::write(&path, "not a key").expect("write");
        assert_eq!(key_state(&mem, &window)["state"], "changed");
    }

    /// Codex O89-R1: a signed message whose answer was lost is found again by its
    /// draft id even with the key locked, and is never posted a second time.
    #[test]
    fn a_draft_already_in_the_room_is_answered_without_the_key() {
        let (_dir, mem) = store();
        let window = GuiOptions::default();
        let pass = serde_json::json!({ "passphrase": "TEST correct horse" });
        posted_in(&mem, &window, "/api/coord/owner/key/create", pass.clone());
        let say = |draft: &str, body: &str| serde_json::json!({ "room": ROOM, "to": ["*"], "body": body, "draft": draft });
        let (_, first) = posted_in(&mem, &window, "/api/coord/owner/send", say("d-1", "TEST 1"));
        assert_eq!(
            (&first["signed"], &first["repeat"]),
            (&true.into(), &false.into())
        );
        posted_in(
            &mem,
            &window,
            "/api/coord/owner/key/lock",
            serde_json::json!({}),
        );
        // The page never saw that answer and tries again, the key now locked.
        let (status, again) =
            posted_in(&mem, &window, "/api/coord/owner/send", say("d-1", "TEST 1"));
        assert_eq!(status, 200);
        assert_eq!(
            (&again["cid"], &again["repeat"], &again["signed"]),
            (&first["cid"], &true.into(), &true.into())
        );
        // A new draft is still refused while the key is locked, and so is the old
        // id on other words; neither posts.
        assert_eq!(
            posted_in(&mem, &window, "/api/coord/owner/send", say("d-2", "TEST 2")).0,
            403
        );
        assert!(
            posted_in(
                &mem,
                &window,
                "/api/coord/owner/send",
                say("d-1", "TEST other")
            )
            .0 >= 400
        );
        posted_in(&mem, &window, "/api/coord/owner/key/unlock", pass);
        let (_, third) = posted_in(&mem, &window, "/api/coord/owner/send", say("d-1", "TEST 1"));
        assert_eq!(
            (&third["cid"], &third["repeat"]),
            (&first["cid"], &true.into())
        );
        let (_, room) = answer(&mem, "/api/coord/room", "room=coord/test-project");
        assert_eq!(room["messages"].as_array().map(Vec::len), Some(1));
        // The key route reports owner-file trouble by itself, with no new mail.
        let list = find_file(_dir.path(), "owner-sent.json");
        std::fs::write(&list, "damaged").expect("write");
        assert!(key_state(&mem, &window)["trouble"]
            .as_str()
            .is_some_and(|why| why.contains("list")));
    }

    /// Codex O85-R3 and O85-R4: a damaged owner file must not stop any room being
    /// read, and a refused send must have posted nothing.
    #[test]
    fn damaged_owner_files_stop_sending_cleanly_and_never_stop_reading() {
        let (dir, mem) = store();
        let window = GuiOptions::default();
        post(&mem, "builder-1", "*", "note", "TEST 1 agents only");
        let say = |draft: &str| serde_json::json!({ "room": ROOM, "to": ["*"], "body": "TEST 2", "draft": draft });
        let (status, first) = posted_in(&mem, &window, "/api/coord/owner/send", say("d-1"));
        assert_eq!(
            (status, &first["recorded"], &first["repeat"]),
            (200, &true.into(), &false.into())
        );
        let pass = serde_json::json!({ "passphrase": "TEST correct horse" });
        posted_in(&mem, &window, "/api/coord/owner/key/create", pass);
        for name in ["owner-key.json", "owner-sent.json"] {
            let path = find_file(dir.path(), name);
            let good = std::fs::read_to_string(&path).expect("read");
            std::fs::write(&path, "damaged").expect("write");
            let (status, room) = answer(&mem, "/api/coord/room", "room=coord/test-project");
            assert_eq!(
                (status, room["messages"].as_array().map(Vec::len)),
                (200, Some(2)),
                "{name}"
            );
            // The owner's message was sent before the key was made, so the list alone
            // vouches for it: a damaged key leaves it as it was, a damaged list does not.
            let reads = if name == "owner-sent.json" {
                "unavailable"
            } else {
                "window"
            };
            assert_eq!(room["messages"][1]["owner_sent"], reads, "{name}");
            let (status, inbox) = answer(&mem, "/api/coord/owner/inbox", "room=coord/test-project");
            assert_eq!(status, 200, "{name}");
            assert!(
                inbox["trouble"]
                    .as_str()
                    .is_some_and(|why| why.contains("cannot be read")),
                "{name}"
            );
            let (status, refused) = posted_in(&mem, &window, "/api/coord/owner/send", say("d-2"));
            assert!(status >= 400, "{name}: {refused}");
            let (_, room) = answer(&mem, "/api/coord/room", "room=coord/test-project");
            assert_eq!(
                room["messages"].as_array().map(Vec::len),
                Some(2),
                "{name}: nothing was posted"
            );
            std::fs::write(&path, good).expect("write");
        }
        // Mended: the same draft goes once, and a second try of it posts nothing more.
        let (_, inbox) = answer(&mem, "/api/coord/owner/inbox", "room=coord/test-project");
        assert_eq!(inbox["trouble"], serde_json::Value::Null);
        let (_, sent) = posted_in(&mem, &window, "/api/coord/owner/send", say("d-2"));
        let (_, again) = posted_in(&mem, &window, "/api/coord/owner/send", say("d-2"));
        assert_eq!(
            (&again["cid"], &again["repeat"], &sent["signed"]),
            (&sent["cid"], &true.into(), &true.into())
        );
        let (_, room) = answer(&mem, "/api/coord/room", "room=coord/test-project");
        assert_eq!(room["messages"].as_array().map(Vec::len), Some(3));
    }

    fn find_file(under: &std::path::Path, name: &str) -> std::path::PathBuf {
        let mut folders = vec![under.to_path_buf()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(&folder).expect("read dir").flatten() {
                let path = entry.path();
                if path.is_dir() {
                    folders.push(path);
                } else if path.file_name().is_some_and(|file| file == name) {
                    return path;
                }
            }
        }
        panic!("no {name} under {}", under.display());
    }

    #[test]
    fn the_owner_speaks_to_everyone_or_to_one_agent_and_it_reads_as_sent_by_the_window() {
        let (_dir, mem) = store();
        post(&mem, "builder-1", "owner", "question", "TEST 1 may I?");
        let asked = mem.coord_thread(ROOM, 0).expect("thread")[0].cid.clone();
        let (status, all) = posted(
            &mem,
            "/api/coord/owner/send",
            serde_json::json!({ "room": ROOM, "to": ["*"], "body": "TEST 2 to all" }),
        );
        assert_eq!((status, &all["sent"]), (200, &serde_json::json!(true)));
        let reply = serde_json::json!({
            "room": ROOM, "to": ["builder-1"], "type": "reply", "body": "TEST 3", "reply_to": asked,
        });
        assert_eq!(posted(&mem, "/api/coord/owner/send", reply).0, 200);
        let (_, room) = answer(&mem, "/api/coord/room", "room=coord/test-project");
        let said = &room["messages"];
        assert_eq!(said[1]["cid"], all["cid"]);
        for (at, to, kind) in [(1, "*", "note"), (2, "builder-1", "reply")] {
            assert_eq!(said[at]["from"], "owner");
            assert_eq!(said[at]["to"], serde_json::json!([to]));
            assert_eq!(said[at]["type"], kind);
            assert_eq!(said[at]["owner_sent"], "window");
        }
        assert_eq!(said[2]["reply_to"], asked);
        assert!(said[0].get("owner_sent").is_none());
        // What the owner said is mail for the agents, and never for the owner.
        assert_eq!(room["unread"]["builder-1"], 2);
        let (_, inbox) = answer(&mem, "/api/coord/owner/inbox", "room=coord/test-project");
        assert_eq!(inbox["unread"].as_array().expect("unread").len(), 1);
    }

    #[test]
    fn an_owner_message_the_window_did_not_send_reads_as_unconfirmed() {
        let (_dir, mem) = store();
        let forged = r#"{"v":1,"from":"owner","to":["*"],"type":"note","body":"TEST","via":"concierge-window"}"#;
        mem.post_message(ROOM, forged).expect("post");
        let (_, room) = answer(&mem, "/api/coord/room", "room=coord/test-project");
        assert_eq!(room["messages"][0]["from"], "owner");
        assert_eq!(room["messages"][0]["owner_sent"], "unconfirmed");
    }

    #[test]
    fn a_send_that_is_not_the_owners_to_make_is_refused_and_posts_nothing() {
        let (_dir, mem) = store();
        let cases = [
            serde_json::json!({ "to": ["*"], "body": "TEST" }),
            serde_json::json!({ "room": ROOM, "to": ["*"] }),
            serde_json::json!({ "room": ROOM, "body": "TEST" }),
            serde_json::json!({ "room": ROOM, "to": "*", "body": "TEST" }),
            serde_json::json!({ "room": ROOM, "to": [7], "body": "TEST" }),
            serde_json::json!({ "room": ROOM, "to": [], "body": "TEST" }),
            serde_json::json!({ "room": ROOM, "to": ["owner"], "body": "TEST" }),
            serde_json::json!({ "room": ROOM, "to": ["*"], "body": "  " }),
            serde_json::json!({ "room": ROOM, "to": ["*"], "type": "handoff", "body": "TEST" }),
            serde_json::json!({ "room": "room-of-the-owner", "to": ["*"], "body": "TEST" }),
            serde_json::json!({ "room": ROOM, "to": ["*"], "body": "TEST", "reply_to": "nothing" }),
        ];
        for case in cases {
            let (status, _) = posted(&mem, "/api/coord/owner/send", case.clone());
            assert!(status >= 400, "{case}");
        }
        let (status, _) = posted(
            &mem,
            "/api/coord/owner/send",
            serde_json::json!("not an object"),
        );
        assert!(status >= 400);
        assert!(mem.coord_thread(ROOM, 0).expect("thread").is_empty());
        // The read routes do not post: a GET to the send route is not a route at all.
        assert_eq!(handle(&mem, "/api/coord/owner/send", "").status, 404);
    }

    #[test]
    fn marking_read_moves_the_owners_position_forward_only() {
        let (_dir, mem) = store();
        for n in 1..=3 {
            post(&mem, "builder-1", "owner", "note", &format!("TEST {n}"));
        }
        let cids: Vec<String> = mem
            .coord_thread(ROOM, 0)
            .expect("thread")
            .into_iter()
            .map(|m| m.cid)
            .collect();
        let read = |cid: &str| {
            posted(
                &mem,
                "/api/coord/owner/read",
                serde_json::json!({ "room": ROOM, "cid": cid }),
            )
        };
        let (status, second) = read(&cids[1]);
        assert_eq!(
            (status, &second["read_through"], &second["unread"]),
            (200, &serde_json::json!(2), &serde_json::json!(1))
        );
        let (_, first) = read(&cids[0]);
        assert_eq!(first["read_through"], 2);
        assert!(read("not-a-message").0 >= 400);
        assert!(
            posted(
                &mem,
                "/api/coord/owner/read",
                serde_json::json!({ "room": ROOM })
            )
            .0 >= 400
        );
        let (_, mail) = answer(&mem, "/api/coord/owner/mail", "");
        assert_eq!(mail["unread"], 1);
        // An agent's position is its own: the owner reading moves nothing else.
        let (_, room) = answer(&mem, "/api/coord/room", "room=coord/test-project");
        assert_eq!(room["unread"]["owner"], 1);
    }
}
