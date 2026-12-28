//! Wire pairing: the offer → response → grant exchange ferried over the
//! existing direct-message plane instead of human copy-paste. The blobs were
//! always channel-safe (no secrets; the offer doc allows a QR code) and the
//! MITM defense is unchanged — both humans still compare the confirmation
//! phrase (SAS) on their own screens before the grant is issued or accepted.
//! Each pairing message is an ordinary signed DM whose payload is JSON tagged
//! `concierge_pair`, so delivery, store-and-forward retry, and contact
//! approval all behave exactly like chat.

use super::*;
use crate::mutations::{body_str, deliver_to_user, pair_scope_caps, parse_body, preferred_network};

/// The payload tag that marks a DM as a pairing message.
const PAIR_KEY: &str = "concierge_pair";

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Parse a DM payload as a pairing message: a JSON object whose `concierge_pair`
/// value names the step. Ordinary chat text fails the parse and is ignored.
fn parse_pair_payload(payload: &str) -> Option<(String, serde_json::Value)> {
    let value: serde_json::Value = serde_json::from_str(payload).ok()?;
    let kind = value.get(PAIR_KEY)?.as_str()?.to_string();
    Some((kind, value))
}

/// Everything collected from one DM thread, keyed by `offer_id`. Later
/// messages win, matching the one-use offer rule (a re-sent blob replaces
/// the earlier copy, never duplicates the state).
#[derive(Default)]
struct PairThread {
    offers: std::collections::BTreeMap<String, (concierge_core::PairingOffer, String)>,
    responses: std::collections::BTreeMap<String, (concierge_core::PairingResponse, String)>,
    grants: std::collections::BTreeMap<String, (concierge_core::PairingGrant, String)>,
}

/// Scan the DM thread with `contact` for pairing messages authored by either
/// end. A message signed by anyone else never reaches the thread unverified
/// (`accept_message` checks signatures), but filtering keeps the state honest.
fn scan_thread(mem: &MemCli, me: &str, contact: &str) -> PairThread {
    let mut state = PairThread::default();
    let room = dm_room_id(me, contact);
    let Ok(thread) = mem.room_thread(&room) else {
        return state;
    };
    for (_cid, env) in thread {
        if env.key != me && env.key != contact {
            continue;
        }
        let Some((kind, value)) = parse_pair_payload(&env.payload) else {
            continue;
        };
        match kind.as_str() {
            "offer" => {
                if let Some(offer) = value
                    .get("offer")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                {
                    let offer: concierge_core::PairingOffer = offer;
                    state
                        .offers
                        .insert(offer.offer_id.clone(), (offer, env.key.clone()));
                }
            }
            "response" => {
                if let Some(response) = value
                    .get("response")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                {
                    let response: concierge_core::PairingResponse = response;
                    state
                        .responses
                        .insert(response.offer_id.clone(), (response, env.key.clone()));
                }
            }
            "grant" => {
                let offer_id = value
                    .get("offer_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                if offer_id.is_empty() {
                    continue;
                }
                if let Some(grant) = value
                    .get("grant")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                {
                    state.grants.insert(offer_id, (grant, env.key.clone()));
                }
            }
            _ => {}
        }
    }
    state
}

/// Post a pairing payload into the DM thread with `peer` and deliver it
/// point-to-point (store-and-forward retries if they are offline).
fn send_pair_payload(
    mem: &MemCli,
    options: &GuiOptions,
    me: &str,
    peer: &str,
    payload: serde_json::Value,
) -> Result<bool, Response> {
    let room = dm_room_id(me, peer);
    let cid = mem
        .post_message(&room, &payload.to_string())
        .map_err(|e| Response::error(e.to_string()))?;
    let _ = mem.add_contact(peer);
    Ok(deliver_to_user(mem, options, peer, &cid))
}

fn body_peer<'a>(
    mem: &MemCli,
    value: &'a serde_json::Value,
) -> Result<(&'a str, String), Response> {
    let peer = body_str(value, "peer")?.trim();
    if !looks_like_username(peer) {
        return Err(Response::bad_request("peer must be a 64-hex username"));
    }
    let me = mem
        .identity()
        .map_err(|e| Response::error(e.to_string()))?
        .agent_id()
        .0;
    if peer == me {
        return Err(Response::bad_request("cannot pair with yourself"));
    }
    Ok((peer, me))
}

/// `GET /api/network/pair/wire`: the pending wire-pairing exchanges with every
/// approved contact, as action cards for the Network tab. The phrase on an
/// `approve`/`confirm` card is the SAS both humans compare before clicking.
pub(super) fn wire_state_json(mem: &MemCli) -> CoreResult<String> {
    let me = mem.identity()?.agent_id().0;
    let now = now_secs();
    let mut cards = Vec::new();
    for contact in mem.approved_contacts()? {
        if contact == me {
            continue;
        }
        let state = scan_thread(mem, &me, &contact);
        for (offer_id, (offer, offer_from)) in &state.offers {
            let expired = now >= offer.expires_at;
            let response = state.responses.get(offer_id);
            let grant = state.grants.get(offer_id);
            if offer_from == &contact {
                // This device was invited (joiner side).
                if offer.admin_device_id != contact || offer.verify().is_err() {
                    continue;
                }
                match (response, grant) {
                    (None, None) if !expired => cards.push(serde_json::json!({
                        "kind": "invite", "peer": contact, "offer_id": offer_id,
                        "network_id": offer.network_id.0, "expires_at": offer.expires_at,
                    })),
                    (Some((resp, resp_from)), Some((grant, grant_from)))
                        if resp_from == &me && grant_from == &contact =>
                    {
                        let already_member = mem
                            .device_membership(&grant.descriptor.network_id)
                            .ok()
                            .flatten()
                            .map(|cert| cert.subject_id == me)
                            .unwrap_or(false);
                        if !already_member {
                            cards.push(serde_json::json!({
                                "kind": "confirm", "peer": contact, "offer_id": offer_id,
                                "network": grant.descriptor.name,
                                "phrase": concierge_core::confirmation_phrase(offer, resp),
                            }));
                        }
                    }
                    (Some((_, resp_from)), None) if resp_from == &me && !expired => {
                        cards.push(serde_json::json!({
                            "kind": "waiting", "side": "joiner", "peer": contact,
                            "offer_id": offer_id,
                        }))
                    }
                    _ => {}
                }
            } else if offer_from == &me {
                // This device invited them (admin side).
                match (response, grant) {
                    (Some((resp, resp_from)), None) if resp_from == &contact && !expired => {
                        let network = mem
                            .network_descriptor(&offer.network_id)
                            .map(|d| d.name)
                            .unwrap_or_default();
                        cards.push(serde_json::json!({
                            "kind": "approve", "peer": contact, "offer_id": offer_id,
                            "network": network,
                            "phrase": concierge_core::confirmation_phrase(offer, resp),
                        }));
                    }
                    (None, None) if !expired => cards.push(serde_json::json!({
                        "kind": "waiting", "side": "admin", "peer": contact,
                        "offer_id": offer_id, "expires_at": offer.expires_at,
                    })),
                    _ => {}
                }
            }
        }
    }
    Ok(serde_json::json!({ "cards": cards }).to_string())
}

/// Admin step 1: mint a one-use offer for the preferred network (creating the
/// default if none exists) and DM it to a connected peer. The offer carries no
/// secrets; the usual 10-minute TTL and one-use consumption apply unchanged.
pub(super) fn mutation_pair_invite(mem: &MemCli, options: &GuiOptions, body: &str) -> Response {
    let value = match parse_body(body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let (peer, me) = match body_peer(mem, &value) {
        Ok(pair) => pair,
        Err(response) => return response,
    };
    let descriptor = match preferred_network(mem) {
        Some(descriptor) => descriptor,
        None => match mem.create_network("home") {
            Ok(descriptor) => descriptor,
            Err(error) => return Response::error(error.to_string()),
        },
    };
    let offer = match mem.create_pairing_offer(&descriptor.network_id, "/ip4/127.0.0.1/tcp/4001") {
        Ok(offer) => offer,
        Err(error) => return Response::error(error.to_string()),
    };
    let payload = serde_json::json!({ PAIR_KEY: "offer", "offer": offer });
    match send_pair_payload(mem, options, &me, peer, payload) {
        Ok(delivered) => Response::json(
            serde_json::json!({
                "ok": true, "network": descriptor.name,
                "offer_id": offer.offer_id, "delivered": delivered,
            })
            .to_string(),
        ),
        Err(response) => response,
    }
}

/// Joiner step 1: accept an invitation seen in the DM thread — build the
/// response, DM it back, and hand the human the phrase to compare.
pub(super) fn mutation_pair_wire_respond(
    mem: &MemCli,
    options: &GuiOptions,
    body: &str,
) -> Response {
    let value = match parse_body(body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let (peer, me) = match body_peer(mem, &value) {
        Ok(pair) => pair,
        Err(response) => return response,
    };
    let offer_id = match body_str(&value, "offer_id") {
        Ok(offer_id) => offer_id.trim(),
        Err(response) => return response,
    };
    let state = scan_thread(mem, &me, peer);
    let Some((offer, offer_from)) = state.offers.get(offer_id) else {
        return Response::bad_request("no such invitation in this thread");
    };
    if offer_from.as_str() != peer || offer.admin_device_id.as_str() != peer {
        return Response::bad_request("invitation was not sent by this peer");
    }
    if let Err(error) = offer.verify() {
        return Response::bad_request(&format!("offer rejected: {error}"));
    }
    if now_secs() >= offer.expires_at {
        return Response::bad_request("invitation expired — ask for a new one");
    }
    let device = match mem.identity() {
        Ok(device) => device,
        Err(error) => return Response::error(error.to_string()),
    };
    let response = concierge_core::PairingResponse::create(offer, &device);
    let phrase = concierge_core::confirmation_phrase(offer, &response);
    let payload = serde_json::json!({ PAIR_KEY: "response", "response": response });
    match send_pair_payload(mem, options, &me, peer, payload) {
        Ok(delivered) => Response::json(
            serde_json::json!({ "ok": true, "phrase": phrase, "delivered": delivered }).to_string(),
        ),
        Err(response) => response,
    }
}

/// Admin step 2: after comparing the phrase, issue the scoped grant against the
/// response found in the thread and DM it over. `complete_pairing` consumes the
/// pending offer, so a replayed response fails closed.
pub(super) fn mutation_pair_wire_approve(
    mem: &MemCli,
    options: &GuiOptions,
    body: &str,
) -> Response {
    let value = match parse_body(body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let (peer, me) = match body_peer(mem, &value) {
        Ok(pair) => pair,
        Err(response) => return response,
    };
    let offer_id = match body_str(&value, "offer_id") {
        Ok(offer_id) => offer_id.trim(),
        Err(response) => return response,
    };
    let scope = value
        .get("scope")
        .and_then(|s| s.as_str())
        .unwrap_or("full");
    let state = scan_thread(mem, &me, peer);
    let Some((offer, offer_from)) = state.offers.get(offer_id) else {
        return Response::bad_request("no such invitation in this thread");
    };
    if offer_from != &me {
        return Response::bad_request("this invitation was not sent from this device");
    }
    let Some((response, resp_from)) = state.responses.get(offer_id) else {
        return Response::bad_request("the peer has not responded yet");
    };
    if resp_from.as_str() != peer {
        return Response::bad_request("response was not sent by this peer");
    }
    let (namespace, ops) = pair_scope_caps(offer.network_id.clone(), scope);
    let grant = match mem.complete_pairing(
        response,
        &[(namespace, ops)],
        concierge_core::DEFAULT_CERT_TTL_SECS,
    ) {
        Ok(grant) => grant,
        Err(error) => return Response::error(error.to_string()),
    };
    let payload = serde_json::json!({ PAIR_KEY: "grant", "grant": grant, "offer_id": offer_id });
    match send_pair_payload(mem, options, &me, peer, payload) {
        Ok(delivered) => Response::json(
            serde_json::json!({
                "ok": true, "network": grant.descriptor.name, "delivered": delivered,
            })
            .to_string(),
        ),
        Err(response) => response,
    }
}

/// Joiner step 2: after comparing the phrase, verify + persist the grant found
/// in the thread. `accept_pairing_grant` re-checks every signature and that the
/// grant names this device, so a forwarded or tampered grant fails closed.
pub(super) fn mutation_pair_wire_accept(mem: &MemCli, body: &str) -> Response {
    let value = match parse_body(body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let (peer, me) = match body_peer(mem, &value) {
        Ok(pair) => pair,
        Err(response) => return response,
    };
    let offer_id = match body_str(&value, "offer_id") {
        Ok(offer_id) => offer_id.trim(),
        Err(response) => return response,
    };
    let state = scan_thread(mem, &me, peer);
    let Some((grant, grant_from)) = state.grants.get(offer_id) else {
        return Response::bad_request("no grant for this invitation yet");
    };
    if grant_from.as_str() != peer {
        return Response::bad_request("grant was not sent by this peer");
    }
    match mem.accept_pairing_grant(grant) {
        Ok(()) => Response::json(
            serde_json::json!({ "ok": true, "network": grant.descriptor.name }).to_string(),
        ),
        Err(error) => Response::error(error.to_string()),
    }
}
