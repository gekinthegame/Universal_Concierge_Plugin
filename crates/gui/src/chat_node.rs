//! The libp2p chat node the app starts the first time something needs the network.

use super::*;

/// Lazily spawn the libp2p chat node (idempotent). The node's key is the
/// install's AgentID, so its PeerID is the user's username; it listens on an
/// ephemeral port, joins mDNS (LAN) + the public DHT (global) for discovery, and
/// a background task drains inbound gossipsub messages into the store via
/// [`MemCli::accept_message`]. Best-effort: a failure to start is surfaced to the
/// caller but never panics the request.
pub(super) fn ensure_chat_node(mem: &MemCli, options: &GuiOptions) -> Result<(), String> {
    // Test kill switch, mirroring CONCIERGE_NO_KERNEL: route tests must never
    // spawn a real libp2p node (ports, mDNS). Callers already treat a chat-node
    // failure as "record locally, deliver later", so this degrades cleanly.
    if std::env::var_os("CONCIERGE_NO_CHAT").is_some() {
        return Err("chat node disabled (CONCIERGE_NO_CHAT)".to_string());
    }
    let mut guard = options
        .chat
        .lock()
        .map_err(|_| "chat node lock poisoned".to_string())?;
    if guard.is_some() {
        return Ok(());
    }
    let identity = mem.identity().map_err(|e| e.to_string())?;
    let secret = identity.secret_bytes();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("chat runtime: {e}"))?;
    let provider = store_provider(Arc::new(mem.clone()));
    // Network/rendezvous settings come from config (survives a GUI relaunch), with
    // the env vars as an override for power users / ephemeral testing.
    let net_cfg = mem.config().map(|c| c.network).unwrap_or_default();
    let mut node_config = NodeConfig::default();
    // Opt-in: designate this always-on node as the shared rendezvous point, so other
    // Concierges can register + discover each other under the "concierge" namespace.
    if net_cfg.rendezvous_server || std::env::var("CONCIERGE_RENDEZVOUS_SERVER").is_ok() {
        node_config.rendezvous_point = true;
    }
    let (node, mut events) = {
        // `spawn_with_provider` calls `tokio::spawn` internally, so it must run
        // inside the runtime context.
        let _enter = runtime.enter();
        ConciergeNode::spawn_with_provider(secret, node_config.clone(), provider)?
    };
    // Listen on TCP and QUIC (UDP). QUIC avoids the TCP port-reuse collision when
    // two nodes share a host and traverses NAT better. A rendezvous point needs a
    // STABLE address, so let the operator pin the port via CONCIERGE_LISTEN_PORT
    // (ordinary nodes stay on an ephemeral port, which is fine).
    let listen_addrs: Vec<String> = match std::env::var("CONCIERGE_LISTEN_PORT")
        .ok()
        .and_then(|p| p.trim().parse::<u16>().ok())
        .or(Some(net_cfg.listen_port).filter(|p| *p != 0))
    {
        Some(port) => vec![
            format!("/ip4/0.0.0.0/tcp/{port}"),
            format!("/ip4/0.0.0.0/udp/{port}/quic-v1"),
        ],
        None => vec![
            "/ip4/0.0.0.0/tcp/0".to_string(),
            "/ip4/0.0.0.0/udp/0/quic-v1".to_string(),
        ],
    };
    for listen in &listen_addrs {
        if let Ok(addr) = listen.parse::<Multiaddr>() {
            let _ = node.listen(addr);
        }
    }
    // If a rendezvous point is configured, dial it and keep registering + discovering
    // under the "concierge" namespace so Concierge nodes find each other beyond the LAN
    // (they render as brains on the map). Rendezvous results are point-in-time, so we
    // refresh on an interval; re-dial each pass in case the connection dropped.
    if let Some(addr) = std::env::var("CONCIERGE_RENDEZVOUS")
        .ok()
        .or_else(|| Some(net_cfg.rendezvous.clone()).filter(|s| !s.trim().is_empty()))
        .and_then(|s| s.trim().parse::<Multiaddr>().ok())
    {
        if let Some(point) = peer_id_in(&addr) {
            let rdv_node = node.clone();
            runtime.spawn(async move {
                let _ = rdv_node.dial(addr.clone());
                tokio::time::sleep(Duration::from_secs(3)).await;
                loop {
                    let _ = rdv_node.dial(addr.clone());
                    let _ = rdv_node.register_rendezvous(point, "concierge");
                    let _ = rdv_node.discover_rendezvous(point, "concierge");
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }
            });
        }
    }
    for room in known_rooms(mem) {
        let _ = node.subscribe(&room);
    }
    let agent_id = identity.agent_id().0;
    let peer_id = node.peer_id.to_string();
    let addrs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    // The map starts empty and fills only with peers we genuinely discover or connect
    // to (mDNS, the DHT routing table, rendezvous) — no synthetic seeds.
    let peers: Arc<Mutex<std::collections::BTreeMap<String, PeerInfo>>> =
        Arc::new(Mutex::new(std::collections::BTreeMap::new()));

    // Drain inbound network events into the store. A received message is a signed
    // envelope (verified by `accept_message`); a `Listening` event records a
    // dialable address for `/api/me`.
    let drain_mem = mem.clone();
    let drain_addrs = addrs.clone();
    let drain_peers = peers.clone();
    let drain_canvas = options.canvas.clone();
    let drain_presence = options.presence.clone();
    let drain_activity = options.activity.clone();
    let drain_node = node.clone();
    runtime.spawn(async move {
        // Upsert a peer into the discovery map, preserving the strongest known state
        // (a live connection outranks a bare discovery; a direct link outranks relayed).
        let touch_peer = |id: String,
                          status: &'static str,
                          source: &str,
                          relayed: bool,
                          addresses: Vec<String>| {
            if let Ok(mut map) = drain_peers.lock() {
                let now = now_unix();
                let entry = map.entry(id.clone()).or_insert_with(|| PeerInfo {
                    peer_id: id,
                    status: "discovered",
                    source: source.to_string(),
                    relayed: true,
                    addresses: Vec::new(),
                    last_seen: now,
                    is_concierge: false,
                });
                if status == "connected" || entry.status != "connected" {
                    entry.status = status;
                }
                if !source.is_empty() {
                    entry.source = source.to_string();
                }
                if status == "connected" {
                    entry.relayed = relayed;
                }
                if !addresses.is_empty() {
                    entry.addresses = addresses;
                }
                entry.last_seen = now;
                prune_discovery_peers(&mut map, now);
            }
        };
        while let Some(event) = events.recv().await {
            match event {
                // A direct (1:1) message over the concierge-only request-response
                // protocol. Live-canvas WebRTC signaling rides the same channel — it
                // is routed to the signaling relay, not a chat thread. Everything else
                // is consent-gated: only an approved contact's message enters a thread.
                NodeEvent::DirectMessage {
                    from_peer,
                    data,
                    delivery_id,
                } => {
                    let json = String::from_utf8_lossy(&data).into_owned();
                    let mut accepted = false;
                    if let Some(signal) = parse_canvas_signal(&json) {
                        let claimed = signal
                            .get("from")
                            .and_then(|value| value.as_str())
                            .unwrap_or("");
                        if approved_agent_matches_peer(&drain_mem, claimed, &from_peer) {
                            if let Ok(mut store) = drain_canvas.lock() {
                                accepted = queue_canvas_signal(&mut store, signal);
                            }
                        }
                    } else if let Some(card_json) = parse_contact_card(&json) {
                        // A peer's signed contact card (Layer 2) — verify + cache.
                        if let Some(aid) =
                            approved_contact_card_author(&drain_mem, &card_json, &from_peer)
                        {
                            if drain_mem.import_card(&card_json).is_ok() {
                                accepted = true;
                                if let Ok(mut feed) = drain_activity.lock() {
                                    feed.push(
                                        "ev",
                                        format!(
                                            "received a contact card · {}…",
                                            &aid[..aid.len().min(10)]
                                        ),
                                    );
                                }
                            }
                        }
                    } else if drain_mem.receive_message(&json).is_ok() {
                        accepted = true;
                        if let Ok(mut feed) = drain_activity.lock() {
                            feed.push(
                                "ev",
                                "received a private message from an approved contact".into(),
                            );
                        }
                    }
                    let _ = drain_node.acknowledge_dm(delivery_id, accepted);
                }
                // A group-room message over gossipsub — same consent gate.
                NodeEvent::Message { data, .. } => {
                    let json = String::from_utf8_lossy(&data).into_owned();
                    if let Some((land, beacon)) = parse_presence(&json) {
                        // Live presence: stash the peer's latest beacon for this land; never a chat thread.
                        if let Some(aid) = beacon
                            .get("agent")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string())
                        {
                            if let Ok(mut store) = drain_presence.lock() {
                                store.entry(land).or_default().insert(aid, beacon);
                            }
                        }
                    } else if drain_mem.receive_message(&json).is_ok() {
                        if let Ok(mut feed) = drain_activity.lock() {
                            feed.push("ev", "received a room message".into());
                        }
                    }
                }
                // A peer acked a direct message — clear it from the retry outbox.
                NodeEvent::DirectMessageDelivered { message_id, .. } => {
                    let _ = drain_mem.mark_outbound_delivered(&message_id);
                }
                NodeEvent::Listening(addr) => {
                    if let Ok(mut list) = drain_addrs.lock() {
                        if !list.contains(&addr) {
                            list.push(addr);
                        }
                    }
                }
                // A peer observed us at this address (our public IP). Record it so the
                // map can geo-locate THIS node — listen addrs alone are LAN/loopback.
                NodeEvent::ExternalAddressAdded { address } => {
                    if let Ok(mut list) = drain_addrs.lock() {
                        if !list.contains(&address) {
                            list.push(address);
                        }
                    }
                }
                // ── Discovery-map signals ──
                NodeEvent::ConnectionEstablished {
                    peer_id,
                    relayed,
                    address,
                } => {
                    let source = if relayed { "relay" } else { "lan/direct" };
                    // Keep the connection's remote multiaddr: for a direct internet
                    // connection it carries the peer's real public IP, which geo-locates
                    // it on the map (relay-circuit addresses just won't resolve).
                    touch_peer(peer_id, "connected", source, relayed, vec![address]);
                }
                NodeEvent::DirectConnectionUpgrade {
                    peer_id,
                    succeeded: true,
                    ..
                } => touch_peer(peer_id, "connected", "lan/direct", false, Vec::new()),
                NodeEvent::DirectConnectionUpgrade { .. } => {}
                NodeEvent::RendezvousDiscovered { peer_id, addresses } => {
                    touch_peer(peer_id, "discovered", "rendezvous", true, addresses);
                }
                NodeEvent::PeerRouted { peer_id, addresses } => {
                    touch_peer(peer_id, "discovered", "dht", true, addresses);
                }
                NodeEvent::PeerDiscovered {
                    peer_id,
                    source,
                    addresses,
                } => {
                    touch_peer(peer_id, "discovered", source, false, addresses);
                }
                // Identify told us what the peer runs. Mark fellow Concierges (by
                // protocol version) so the map draws them as brains, whatever channel
                // first surfaced them. Never downgrades a peer already known to be one.
                NodeEvent::PeerIdentified {
                    peer_id,
                    protocol_version,
                    ..
                } => {
                    let is_concierge = protocol_version == CONCIERGE_PROTOCOL_VERSION;
                    if let Ok(mut map) = drain_peers.lock() {
                        let now = now_unix();
                        let entry = map.entry(peer_id.clone()).or_insert_with(|| PeerInfo {
                            peer_id,
                            status: "discovered",
                            source: "identify".to_string(),
                            relayed: true,
                            addresses: Vec::new(),
                            last_seen: now,
                            is_concierge: false,
                        });
                        entry.last_seen = now;
                        if is_concierge {
                            entry.is_concierge = true;
                        }
                        prune_discovery_peers(&mut map, now);
                    }
                }
                _ => {}
            }
        }
    });

    // Store-and-forward retry: every 30s re-send each undelivered direct message
    // (and on startup, flushing anything queued in a previous session). The
    // recipient de-dupes by signature, and the delivery ack clears the entry, so
    // a message sent while the peer was offline lands once they come online.
    let retry_mem = mem.clone();
    let retry_opts = options.clone();
    runtime.spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(30));
        loop {
            tick.tick().await;
            // Store-and-forward retry for undelivered DMs.
            let pending = retry_mem.pending_outbound().unwrap_or_default();
            // Best-effort contact-card sync: share my signed card with each approved
            // contact (Layer 2, no Kubo needed). Re-tried each tick so it lands once
            // a peer is online; import on the other side is idempotent.
            let card_env = retry_mem.my_card().ok().map(|card| {
                serde_json::json!({ "type": "contact-card", "card": card }).to_string()
            });
            let contacts = retry_mem.approved_contacts().unwrap_or_default();
            if let Ok(guard) = retry_opts.chat.lock() {
                if let Some(chat) = guard.as_ref() {
                    for (_id, recipient, envelope) in pending {
                        if let Some(peer) = peer_id_from_ed25519_hex(&recipient) {
                            let _ = chat.node.find_peer(peer);
                            let _ = chat.node.send_dm(peer, envelope.into_bytes());
                        }
                    }
                    if let Some(env) = &card_env {
                        for recipient in &contacts {
                            if let Some(peer) = peer_id_from_ed25519_hex(recipient) {
                                let _ = chat.node.find_peer(peer);
                                let _ = chat.node.send_dm(peer, env.clone().into_bytes());
                            }
                        }
                    }
                }
            }
        }
    });

    options.log(
        "ok",
        "peer messaging node online · listening for approved-contact messages",
    );
    *guard = Some(ChatNode {
        _runtime: runtime,
        node,
        agent_id,
        peer_id,
        addrs,
        peers,
    });
    Ok(())
}
