use super::*;

pub(super) fn mutation_save_checkpoint(mem: &MemCli, body: &str) -> Response {
    let value = match parse_body(body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let name = match body_str(&value, "name") {
        Ok(name) => name.trim().to_string(),
        Err(response) => return response,
    };
    if !valid_site_name(&name) {
        return Response::bad_request("site name must be letters, digits, - _ . (max 64)");
    }
    // The draft HTML comes inline (Write tab) or is read from the open folder.
    let html = match value
        .get("html")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        Some(html) => html.to_string(),
        None => match value
            .get("folder")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            Some(folder) => {
                let root = match canvas_root(mem) {
                    Ok(root) => root,
                    Err(response) => return response,
                };
                let dir = match require_canvas_dir(mem, std::path::Path::new(folder)) {
                    Ok(dir) => dir,
                    Err(response) => return response,
                };
                match read_canvas_text(&root, &dir, std::path::Path::new("index.html")) {
                    Ok(html) => html,
                    Err(error) => {
                        return Response::error(format!("read folder index.html: {error}"))
                    }
                }
            }
            None => return Response::bad_request("write some HTML or open a folder first"),
        },
    };

    // Store-side: a content-addressed snapshot + a real checkpoint node in Records.
    let cid = match mem.save_site_checkpoint(&name, &html) {
        Ok((cid, _ts)) => cid,
        Err(error) => return Response::error(error.to_string()),
    };
    // Sidecar: stage the HTML so the ⏱ Checkpoints list can reopen this version.
    let mut warning: Option<String> = None;
    if let Ok(root) = canvas_root(mem) {
        let folder = root.join(safe_site(&name));
        if std::fs::create_dir_all(&folder).is_ok()
            && write_canvas_file(
                &root,
                &folder,
                std::path::Path::new("index.html"),
                html.as_bytes(),
            )
            .is_ok()
        {
            warning = record_site_checkpoint(mem, &name, &folder.to_string_lossy(), None, &cid, "")
                .err()
                .map(|error| error.to_string());
        }
    }
    Response::json(
        serde_json::json!({ "ok": true, "cid": cid, "checkpoint_warning": warning }).to_string(),
    )
}

// ── Studio publish checkpoints ──────────────────────────────────────────────
// Every successful publish snapshots the published index.html + its stable IPNS
// address + a timestamp. Because the IPNS address stays the same across updates,
// the user can re-open any past published version in the editor and re-publish to
// the SAME address. Stored under `<store>/canvas/.checkpoints/`.

/// Sanitize a site name to a safe single path segment (matches the publish name set).
fn safe_site(name: &str) -> String {
    let s: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(48)
        .collect();
    if s.is_empty() || s == "." || s == ".." {
        "draft".to_string()
    } else {
        s
    }
}

fn site_ckpt_dir(mem: &MemCli) -> Option<std::path::PathBuf> {
    mem.store_dir()
        .ok()
        .map(|d| d.join("canvas").join(".checkpoints"))
}

pub(super) fn record_site_checkpoint(
    mem: &MemCli,
    site: &str,
    folder: &str,
    ipns: Option<&str>,
    cid: &str,
    url: &str,
) -> CoreResult<()> {
    let base = site_ckpt_dir(mem).ok_or_else(|| Error::Io("store unavailable".to_string()))?;
    let html = std::fs::read_to_string(std::path::Path::new(folder).join("index.html"))
        .map_err(|error| Error::Io(format!("read checkpoint source: {error}")))?;
    let safe = safe_site(site);
    let mut ts = now_unix();
    let dir = base.join(&safe);
    std::fs::create_dir_all(&dir)
        .map_err(|error| Error::Io(format!("create checkpoint dir: {error}")))?;
    loop {
        let path = dir.join(format!("{ts}.html"));
        match std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
        {
            Ok(mut file) => {
                file.write_all(html.as_bytes())
                    .map_err(|error| Error::Io(format!("write checkpoint: {error}")))?;
                file.sync_all()
                    .map_err(|error| Error::Io(format!("sync checkpoint: {error}")))?;
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => ts += 1,
            Err(error) => return Err(Error::Io(format!("create checkpoint: {error}"))),
        }
    }
    let mpath = base.join("manifest.json");
    let mut manifest: serde_json::Value = std::fs::read_to_string(&mpath)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}));
    let entry = serde_json::json!({ "ts": ts, "ipns": ipns, "cid": cid, "url": url });
    if let Some(obj) = manifest.as_object_mut() {
        let list = obj
            .entry(safe)
            .or_insert_with(|| serde_json::Value::Array(Vec::new()));
        if let Some(arr) = list.as_array_mut() {
            arr.insert(0, entry); // newest first
            arr.truncate(40); // bound the history
        }
    }
    atomic_local_write(&mpath, manifest.to_string().as_bytes())
        .map_err(|error| Error::Io(format!("write checkpoint manifest: {error}")))
}

/// `GET /api/site/checkpoints` — every publish checkpoint across all sites, newest first.
pub(super) fn site_checkpoints_json(mem: &MemCli) -> CoreResult<String> {
    let mut out: Vec<serde_json::Value> = Vec::new();
    if let Some(base) = site_ckpt_dir(mem) {
        if let Ok(text) = std::fs::read_to_string(base.join("manifest.json")) {
            if let Ok(map) = serde_json::from_str::<serde_json::Value>(&text) {
                if let Some(obj) = map.as_object() {
                    for (site, list) in obj {
                        if let Some(arr) = list.as_array() {
                            for e in arr {
                                out.push(serde_json::json!({
                                    "site": site,
                                    "ts": e.get("ts"),
                                    "ipns": e.get("ipns"),
                                    "cid": e.get("cid"),
                                    "url": e.get("url"),
                                }));
                            }
                        }
                    }
                }
            }
        }
    }
    out.sort_by(|a, b| {
        b.get("ts")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
            .cmp(&a.get("ts").and_then(serde_json::Value::as_u64).unwrap_or(0))
    });
    Ok(serde_json::json!({ "checkpoints": out }).to_string())
}

/// `GET /api/site/checkpoint?site=&ts=` — the saved HTML of one checkpoint, to
/// reload into the editor and update.
pub(super) fn site_checkpoint_response(mem: &MemCli, query: &str) -> Response {
    let params = parse_query(query);
    let site = params.get("site").map(|s| safe_site(s)).unwrap_or_default();
    let ts = params.get("ts").cloned().unwrap_or_default();
    if site.is_empty() || ts.is_empty() || !ts.chars().all(|c| c.is_ascii_digit()) {
        return Response::bad_request("site and numeric ts are required");
    }
    let Some(base) = site_ckpt_dir(mem) else {
        return Response::error("store unavailable".to_string());
    };
    let path = base.join(&site).join(format!("{ts}.html"));
    match std::fs::read_to_string(&path) {
        Ok(html) => {
            Response::json(serde_json::json!({ "site": site, "ts": ts, "html": html }).to_string())
        }
        Err(e) => Response::error(format!("checkpoint not found: {e}")),
    }
}

// ── Live Collaborative Canvas (WebRTC signaling relay + snapshot) ───────────
//
// The canvas runs in the browser over a native WebRTC data channel (content never
// touches the server — ephemeral, peer-to-peer). The Rust node only relays the
// WebRTC handshake (offer/answer/ICE): same-machine peers poll this in-memory
// relay; remote peers' signals arrive over the libp2p DM channel and land here
// too. "Snapshot" stages the current HTML into a folder for the Phase-1 publish
// gate — the only thing that crosses into permanence (Decision 0026/0030).

/// Recognise a DM payload that is a canvas-signal envelope (`{"type":"canvas-signal"}`)
/// rather than a chat `MessageEnvelope`, returning the inner signal.
pub(super) fn parse_canvas_signal(json: &str) -> Option<serde_json::Value> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    if value.get("type").and_then(|t| t.as_str()) == Some("canvas-signal") {
        value.get("signal").cloned()
    } else {
        None
    }
}

/// Recognise a `{"type":"contact-card","card":{…}}` DM envelope (Layer 2), returning
/// the inner card JSON to verify + import.
pub(super) fn parse_contact_card(json: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    if value.get("type").and_then(|t| t.as_str()) == Some("contact-card") {
        value.get("card").map(|c| c.to_string())
    } else {
        None
    }
}

pub(super) fn approved_agent_matches_peer(mem: &MemCli, agent_id: &str, from_peer: &str) -> bool {
    mem.is_contact(agent_id)
        && peer_id_from_ed25519_hex(agent_id)
            .map(|peer| peer.to_string() == from_peer)
            .unwrap_or(false)
}

pub(super) fn approved_contact_card_author(
    mem: &MemCli,
    card_json: &str,
    from_peer: &str,
) -> Option<String> {
    let card: concierge_core::naming::ContactCard = serde_json::from_str(card_json).ok()?;
    if !card.verify() {
        return None;
    }
    let agent_id = card.agent_id().ok()?.0;
    approved_agent_matches_peer(mem, &agent_id, from_peer).then_some(agent_id)
}

pub(super) fn queue_canvas_signal(
    store: &mut HashMap<String, Vec<serde_json::Value>>,
    signal: serde_json::Value,
) -> bool {
    let Some(session) = signal
        .get("session")
        .and_then(|value| value.as_str())
        .map(str::trim)
    else {
        return false;
    };
    if session.is_empty()
        || session.len() > MAX_CANVAS_SESSION_LEN
        || serde_json::to_vec(&signal).map_or(true, |bytes| bytes.len() > MAX_CANVAS_SIGNAL_BYTES)
    {
        return false;
    }
    if !store.contains_key(session) && store.len() >= MAX_CANVAS_SESSIONS {
        return false;
    }
    let queue = store.entry(session.to_string()).or_default();
    queue.push(signal);
    if queue.len() > MAX_CANVAS_SIGNAL_QUEUE {
        let excess = queue.len() - MAX_CANVAS_SIGNAL_QUEUE;
        queue.drain(0..excess);
    }
    true
}

/// `GET /api/canvas/signal?session=&me=`: drain pending signaling messages
/// addressed to `me` (or broadcast `*`) for this session.
pub(super) fn canvas_signal_get(options: &GuiOptions, query: &str) -> Response {
    let params = parse_query(query);
    let session = params.get("session").cloned().unwrap_or_default();
    let me = params.get("me").cloned().unwrap_or_default();
    if session.is_empty() || me.is_empty() {
        return Response::bad_request("session and me are required");
    }
    let mut delivered = Vec::new();
    if let Ok(mut store) = options.canvas.lock() {
        if let Some(queue) = store.get_mut(&session) {
            let mut keep = Vec::new();
            for msg in queue.drain(..) {
                let to = msg.get("to").and_then(|v| v.as_str()).unwrap_or("");
                if to == me || to == "*" {
                    delivered.push(msg);
                } else {
                    keep.push(msg);
                }
            }
            *queue = keep;
        }
    }
    Response::json(serde_json::json!({ "messages": delivered }).to_string())
}

/// `POST /api/canvas/signal`: relay one WebRTC signaling message. Pushed to the
/// local relay (same-machine peers) and, if `to` is a username, sent over the DM
/// channel to that peer's node.
pub(super) fn mutation_canvas_signal(mem: &MemCli, options: &GuiOptions, body: &str) -> Response {
    let value = match parse_body(body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let to = value
        .get("to")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let queued = options
        .canvas
        .lock()
        .map(|mut store| queue_canvas_signal(&mut store, value.clone()))
        .unwrap_or(false);
    if !queued {
        return Response::bad_request("invalid signal or signaling capacity reached");
    }
    if looks_like_username(&to) && ensure_chat_node(mem, options).is_ok() {
        if let Some(peer) = peer_id_from_ed25519_hex(&to) {
            if let Ok(guard) = options.chat.lock() {
                if let Some(chat) = guard.as_ref() {
                    let wire = serde_json::json!({ "type": "canvas-signal", "signal": value });
                    let _ = chat.node.find_peer(peer);
                    let _ = chat.node.send_dm(peer, wire.to_string().into_bytes());
                }
            }
        }
    }
    Response::json(serde_json::json!({ "ok": true }).to_string())
}

/// Recognize a live-presence beacon envelope `{type:"presence", land, beacon}` arriving over
/// gossipsub, so the drain can stash it in the live presence map instead of a chat thread.
/// Presence is ephemeral position/identity — never written to the DAG.
pub(super) fn parse_presence(json: &str) -> Option<(String, serde_json::Value)> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    if value.get("type").and_then(|t| t.as_str()) != Some("presence") {
        return None;
    }
    let land = value.get("land").and_then(|l| l.as_str())?.to_string();
    let beacon = value.get("beacon").cloned()?;
    Some((land, beacon))
}

fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `POST /api/homestead/presence`: publish this viewer's presence beacon to the land's
/// gossipsub topic (`presence-<land>`) so other peers viewing the same land see them move.
/// Identity (`agent`) and timestamp are stamped server-side — a page can't spoof another
/// player. Scope is the land's peers only; beacons are ephemeral (never stored in the DAG).
pub(super) fn mutation_homestead_presence(
    mem: &MemCli,
    options: &GuiOptions,
    body: &str,
) -> Response {
    let value = match parse_body(body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let land = value
        .get("land")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if land.is_empty() {
        return Response::bad_request("land is required");
    }
    let mut beacon = value
        .get("beacon")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    if ensure_chat_node(mem, options).is_err() {
        return Response::json(serde_json::json!({ "ok": false, "reason": "no node" }).to_string());
    }
    let room = format!("presence-{land}");
    if let Ok(guard) = options.chat.lock() {
        if let Some(chat) = guard.as_ref() {
            if let Some(obj) = beacon.as_object_mut() {
                obj.insert(
                    "agent".into(),
                    serde_json::Value::String(chat.agent_id.clone()),
                );
                obj.insert("t".into(), serde_json::json!(unix_secs()));
            }
            let _ = chat.node.subscribe(&room); // also receive other viewers on this land
            let wire = serde_json::json!({ "type": "presence", "land": land, "beacon": beacon });
            let _ = chat.node.publish(&room, wire.to_string().into_bytes());
        }
    }
    Response::json(serde_json::json!({ "ok": true }).to_string())
}

/// `GET /api/homestead/presence?land=<land>`: the live beacons of OTHER peers viewing this
/// land (own beacon excluded by agent id). Stale entries (>12s) are pruned. Ephemeral.
pub(super) fn homestead_presence_get(mem: &MemCli, options: &GuiOptions, query: &str) -> Response {
    let params = parse_query(query);
    let land = params.get("land").cloned().unwrap_or_default();
    if land.is_empty() {
        return Response::bad_request("land is required");
    }
    let _ = ensure_chat_node(mem, options);
    let me = options
        .chat
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|c| c.agent_id.clone()))
        .unwrap_or_default();
    let now = unix_secs();
    let mut out = Vec::new();
    if let Ok(mut store) = options.presence.lock() {
        if let Some(by_agent) = store.get_mut(&land) {
            by_agent.retain(|_, b| {
                now.saturating_sub(b.get("t").and_then(|v| v.as_u64()).unwrap_or(0)) < 12
            });
            for (aid, beacon) in by_agent.iter() {
                if *aid != me {
                    out.push(beacon.clone());
                }
            }
        }
    }
    Response::json(serde_json::json!({ "beacons": out }).to_string())
}

/// `POST /api/canvas/snapshot`: stage the canvas's current HTML into a folder under
/// the store, ready to publish through the Phase-1 gate. Returns the folder + a
/// suggested site name; publishing remains the user's explicit, password-gated act.
pub(super) fn mutation_canvas_snapshot(mem: &MemCli, body: &str) -> Response {
    let value = match parse_body(body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let session = value
        .get("session")
        .and_then(|v| v.as_str())
        .unwrap_or("snapshot");
    let html = value.get("html").and_then(|v| v.as_str()).unwrap_or("");
    if html.is_empty() {
        return Response::bad_request("html is required");
    }
    let root = match canvas_root(mem) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let safe: String = session
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(48)
        .collect();
    let safe = if safe.is_empty() {
        "snapshot".to_string()
    } else {
        safe
    };
    let folder = root.join(&safe);
    if let Err(error) = std::fs::create_dir_all(&folder) {
        return Response::error(format!("create snapshot dir: {error}"));
    }
    if let Err(error) = write_canvas_file(
        &root,
        &folder,
        std::path::Path::new("index.html"),
        html.as_bytes(),
    ) {
        return Response::error(format!("write snapshot: {error}"));
    }
    Response::json(
        serde_json::json!({
            "ok": true,
            "folder": folder.to_string_lossy(),
            "name": format!("canvas-{safe}"),
        })
        .to_string(),
    )
}

// ── Live website-builder: folder preview (multi-file, hot-reloading) ────────

/// Proper **web** content types for serving a site to a browser (the explorer's
/// `guess_media_type_path` serves source as `text/plain` to *display* it — here we
/// need the browser to *render* it, so html/css/js get their real types).
fn site_media_type(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "json" | "map" => "application/json; charset=utf-8",
        "wasm" => "application/wasm",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "bmp" => "image/bmp",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" | "oga" => "audio/ogg",
        "m4a" => "audio/mp4",
        "pdf" => "application/pdf",
        "txt" | "md" => "text/plain; charset=utf-8",
        "xml" => "application/xml; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// A stable short token for a folder path (the preview route key).
pub(super) fn preview_token(dir: &std::path::Path) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    dir.to_string_lossy().hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

const PREVIEW_CSP: &str = "sandbox allow-scripts; default-src 'self' data: blob:; style-src 'self' 'unsafe-inline' data: blob:; script-src 'self' 'unsafe-inline' data: blob:; img-src 'self' data: blob:; media-src 'self' data: blob:; font-src 'self' data:; connect-src 'self' blob:; frame-ancestors 'self'; object-src 'none'; base-uri 'none'; form-action 'none'";

fn canvas_root(mem: &MemCli) -> Result<std::path::PathBuf, Response> {
    let root = mem
        .store_dir()
        .map_err(|error| Response::error(error.to_string()))?
        .join("canvas");
    std::fs::create_dir_all(&root)
        .map_err(|error| Response::error(format!("create canvas root: {error}")))?;
    let metadata = std::fs::symlink_metadata(&root)
        .map_err(|error| Response::error(format!("inspect canvas root: {error}")))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(Response::forbidden());
    }
    root.canonicalize()
        .map_err(|error| Response::error(format!("resolve canvas root: {error}")))
}

fn require_canvas_dir(
    mem: &MemCli,
    folder: &std::path::Path,
) -> Result<std::path::PathBuf, Response> {
    let root = canvas_root(mem)?;
    // A folder that no longer exists (e.g. the project was deleted while its preview token is
    // still registered) is "gone", not an internal error — return 404 so hot-reload polling
    // doesn't spam 500s in the console.
    let canon = folder.canonicalize().map_err(|_| Response::not_found())?;
    if !canon.is_dir() {
        return Err(Response::not_found());
    }
    if !canon.starts_with(&root) {
        return Err(Response::forbidden());
    }
    Ok(canon)
}

fn registered_canvas_dir(
    mem: &MemCli,
    options: &GuiOptions,
    token: &str,
) -> Result<std::path::PathBuf, Response> {
    let Some(dir) = options
        .preview_dirs
        .lock()
        .ok()
        .and_then(|dirs| dirs.get(token).cloned())
    else {
        return Err(Response::bad_request("unknown or missing preview token"));
    };
    require_canvas_dir(mem, &dir)
}

fn reject_symlink_components(root: &std::path::Path, path: &std::path::Path) -> Result<(), String> {
    let rel = path
        .strip_prefix(root)
        .map_err(|_| "canvas path escaped the canvas root".to_string())?;
    let mut cur = root.to_path_buf();
    for component in rel.components() {
        cur.push(component.as_os_str());
        match std::fs::symlink_metadata(&cur) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(format!("refusing to follow symlink: {}", cur.display()));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("inspect {}: {error}", cur.display())),
        }
    }
    Ok(())
}

fn prepare_canvas_write(
    root: &std::path::Path,
    dir: &std::path::Path,
    rel: &std::path::Path,
) -> Result<std::path::PathBuf, String> {
    let target = dir.join(rel);
    let parent = target
        .parent()
        .ok_or_else(|| "invalid canvas target".to_string())?;
    std::fs::create_dir_all(parent).map_err(|error| format!("create dir: {error}"))?;
    let parent_canon = parent
        .canonicalize()
        .map_err(|error| format!("resolve parent dir: {error}"))?;
    if !parent_canon.starts_with(dir) || !parent_canon.starts_with(root) {
        return Err("canvas path escaped the open project folder".to_string());
    }
    reject_symlink_components(root, &target)?;
    if let Ok(metadata) = std::fs::symlink_metadata(&target) {
        if metadata.is_dir() {
            return Err(format!("target is a directory: {}", target.display()));
        }
    }
    Ok(target)
}

fn write_canvas_file(
    root: &std::path::Path,
    dir: &std::path::Path,
    rel: &std::path::Path,
    bytes: &[u8],
) -> Result<std::path::PathBuf, String> {
    let target = prepare_canvas_write(root, dir, rel)?;
    std::fs::write(&target, bytes).map_err(|error| format!("write file: {error}"))?;
    Ok(target)
}

fn read_canvas_text(
    root: &std::path::Path,
    dir: &std::path::Path,
    rel: &std::path::Path,
) -> Result<String, String> {
    let target = dir.join(rel);
    reject_symlink_components(root, &target)?;
    let canon = target
        .canonicalize()
        .map_err(|error| format!("read file: {error}"))?;
    if !canon.starts_with(dir) || !canon.starts_with(root) || !canon.is_file() {
        return Err("canvas file escaped the open project folder".to_string());
    }
    std::fs::read_to_string(&canon).map_err(|error| format!("read file: {error}"))
}

/// Like `read_canvas_text` but returns the raw bytes (for binary assets, e.g. a character PNG the
/// land wants to voxelize into a 3D avatar). Same folder fence + symlink guard.
fn read_canvas_bytes(
    root: &std::path::Path,
    dir: &std::path::Path,
    rel: &std::path::Path,
) -> Result<Vec<u8>, String> {
    let target = dir.join(rel);
    reject_symlink_components(root, &target)?;
    let canon = target
        .canonicalize()
        .map_err(|error| format!("read file: {error}"))?;
    if !canon.starts_with(dir) || !canon.starts_with(root) || !canon.is_file() {
        return Err("canvas file escaped the open project folder".to_string());
    }
    std::fs::read(&canon).map_err(|error| format!("read file: {error}"))
}

/// `GET /api/canvas/fileb64?token=&path=`: one file in the registered folder as base64 (binary-safe).
/// The land uses this to pull a character sprite's bytes into a `data:` URL so `getImageData` works
/// inside the sandboxed frame (tainted cross-origin `<img>` can't be read) → sprite→voxel conversion.
pub(super) fn canvas_fileb64_get(mem: &MemCli, options: &GuiOptions, query: &str) -> Response {
    let params = parse_query(query);
    let token = params.get("token").cloned().unwrap_or_default();
    let dir = match registered_canvas_dir(mem, options, &token) {
        Ok(dir) => dir,
        Err(response) => return response,
    };
    let root = match canvas_root(mem) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let rel = params
        .get("path")
        .map(|p| percent_decode(p))
        .unwrap_or_default();
    let Some(rel) = safe_rel_path(&rel) else {
        return Response::bad_request("invalid path");
    };
    match read_canvas_bytes(&root, &dir, &rel) {
        Ok(bytes) => Response::json(
            serde_json::json!({
                "path": rel.to_string_lossy().replace('\\', "/"),
                "base64": base64_encode(&bytes),
            })
            .to_string(),
        ),
        Err(error) => Response::error(format!("read file: {error}")),
    }
}

/// Minimal percent-decoder for a URL path segment (`%20` → space, …).
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(&value[i + 1..i + 3], 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn _skip_dir(name: &str) -> bool {
    name.starts_with('.') || matches!(name, "node_modules" | "target" | "dist" | "build")
}

/// Relative paths of every file under `dir` (the AI-written site files), sorted.
fn folder_files(dir: &std::path::Path) -> Vec<String> {
    fn walk(base: &std::path::Path, cur: &std::path::Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(cur) else {
            return;
        };
        for entry in entries.flatten() {
            if out.len() > 2000 {
                return;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if _skip_dir(&name) {
                continue;
            }
            let path = entry.path();
            let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                walk(base, &path, out);
            } else if metadata.is_file() {
                if let Ok(rel) = path.strip_prefix(base) {
                    out.push(rel.to_string_lossy().replace('\\', "/"));
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// The newest modification time (unix secs) across the folder — the hot-reload signal.
fn folder_mtime(dir: &std::path::Path) -> u64 {
    fn walk(cur: &std::path::Path, max: &mut u64) {
        let Ok(entries) = std::fs::read_dir(cur) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if _skip_dir(&name.to_string_lossy()) {
                continue;
            }
            let path = entry.path();
            let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                walk(&path, max);
            } else if metadata.is_file() {
                if let Ok(modified) = metadata.modified() {
                    if let Ok(dur) = modified.duration_since(std::time::UNIX_EPOCH) {
                        *max = (*max).max(dur.as_secs());
                    }
                }
            }
        }
    }
    let mut max = 0;
    walk(dir, &mut max);
    max
}

/// `GET /api/canvas/draft`: the site the AI staged via the MCP write tools
/// (`concierge.write_site` / `concierge.write_asset`, which default to
/// `<store>/canvas/draft/`), so the Studio can auto-prefill the site-folder field and
/// open the AI's folder live. Returns `{folder, mtime, html}` (all null/0 if none yet);
/// `mtime` is the whole-folder modified time so multi-file AI writes register too.
pub(super) fn canvas_draft_get(mem: &MemCli) -> Response {
    let none = || {
        Response::json(
            serde_json::json!({
                "folder": serde_json::Value::Null,
                "mtime": 0,
                "html": serde_json::Value::Null,
            })
            .to_string(),
        )
    };
    let Some(folder) = mem
        .store_dir()
        .ok()
        .map(|dir| dir.join("canvas").join("draft"))
    else {
        return none();
    };
    let root = match canvas_root(mem) {
        Ok(root) => root,
        Err(_) => return none(),
    };
    let folder = match require_canvas_dir(mem, &folder) {
        Ok(folder) => folder,
        Err(_) => return none(),
    };
    match read_canvas_text(&root, &folder, std::path::Path::new("index.html")) {
        Ok(html) => Response::json(
            serde_json::json!({
                "folder": folder.to_string_lossy(),
                "mtime": folder_mtime(&folder),
                "html": html,
            })
            .to_string(),
        ),
        Err(_) => none(),
    }
}

/// Reject path traversal: split a client-supplied relative path into safe components,
/// rejecting absolute paths, `.` / `..`, backslashes, and empty segments. The returned
/// PathBuf is always relative and stays inside the canvas folder it is joined onto.
fn safe_rel_path(relpath: &str) -> Option<std::path::PathBuf> {
    let relpath = relpath.trim().trim_start_matches('/');
    if relpath.is_empty() {
        return None;
    }
    let mut out = std::path::PathBuf::new();
    for seg in relpath.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains('\\') {
            return None;
        }
        out.push(seg);
    }
    Some(out)
}

/// `GET /api/canvas/file?token=&path=`: the text of one file in the registered folder
/// (defaults to index.html), so the Studio editor can load a file to edit. Fenced to
/// the folder (no traversal).
pub(super) fn canvas_file_get(mem: &MemCli, options: &GuiOptions, query: &str) -> Response {
    let params = parse_query(query);
    let token = params.get("token").cloned().unwrap_or_default();
    let dir = match registered_canvas_dir(mem, options, &token) {
        Ok(dir) => dir,
        Err(response) => return response,
    };
    let root = match canvas_root(mem) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let rel = params
        .get("path")
        .map(|p| percent_decode(p))
        .unwrap_or_else(|| "index.html".to_string());
    let Some(rel) = safe_rel_path(&rel) else {
        return Response::bad_request("invalid path");
    };
    match read_canvas_text(&root, &dir, &rel) {
        Ok(content) => Response::json(
            serde_json::json!({
                "path": rel.to_string_lossy().replace('\\', "/"),
                "content": content,
            })
            .to_string(),
        ),
        Err(error) => Response::error(format!("read file: {error}")),
    }
}

/// `POST /api/canvas/write` `{token, path, content}`: write one file into the registered
/// canvas folder (path defaults to index.html). This is the unified writeable-canvas
/// seam — the Studio editor saves the file you are editing straight into the open
/// folder, which the live preview then hot-reloads. Fenced to the folder (no traversal).
pub(super) fn mutation_canvas_write(mem: &MemCli, options: &GuiOptions, body: &str) -> Response {
    let value = match parse_body(body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let token = match body_str(&value, "token") {
        Ok(token) => token.trim().to_string(),
        Err(response) => return response,
    };
    let dir = match registered_canvas_dir(mem, options, &token) {
        Ok(dir) => dir,
        Err(response) => return response,
    };
    let root = match canvas_root(mem) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let rel = value
        .get("path")
        .and_then(|v| v.as_str())
        .unwrap_or("index.html");
    let Some(rel) = safe_rel_path(rel) else {
        return Response::bad_request("invalid path");
    };
    let content = value.get("content").and_then(|v| v.as_str()).unwrap_or("");
    // Binary assets (e.g. an auto-captured animation video) arrive base64-encoded.
    let is_b64 = value
        .get("base64")
        .map(|v| v.as_bool() == Some(true) || v.as_str() == Some("true"))
        .unwrap_or(false);
    let bytes: Vec<u8> = if is_b64 {
        match b64_decode(content) {
            Some(bytes) => bytes,
            None => return Response::bad_request("content is not valid base64"),
        }
    } else {
        content.as_bytes().to_vec()
    };
    // Streaming write: `pos` is a byte offset, so a long animation video can be written to
    // disk chunk-by-chunk (bounded memory, no whole-file buffer). pos == 0 starts fresh
    // (truncate); later chunks seek + write in place.
    if let Some(pos) = value.get("pos").and_then(|v| v.as_u64()) {
        use std::io::{Seek, SeekFrom, Write};
        let target = match prepare_canvas_write(&root, &dir, &rel) {
            Ok(target) => target,
            Err(error) => return Response::forbidden_with_message(error),
        };
        let open = if pos == 0 {
            std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&target)
        } else {
            std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(&target)
        };
        let result = open.and_then(|mut file| {
            file.seek(SeekFrom::Start(pos))?;
            file.write_all(&bytes)
        });
        if let Err(error) = result {
            return Response::error(format!("write file: {error}"));
        }
        return Response::json(serde_json::json!({ "ok": true }).to_string());
    }
    if let Err(error) = write_canvas_file(&root, &dir, &rel, &bytes) {
        return Response::forbidden_with_message(error);
    }
    Response::json(serde_json::json!({ "ok": true, "mtime": folder_mtime(&dir) }).to_string())
}

/// `POST /api/canvas/pwa`: turn the open project into an installable **Progressive Web
/// App**. Writes a `manifest.json`, a `service-worker.js`, and icons into the folder, and
/// injects the PWA tags into `index.html`. After this, publishing the folder to *any*
/// host yields a URL that installs to the phone home screen (no app store, no fees, no
/// native build). Local file edits only — no egress, no code execution. Idempotent.
pub(super) fn mutation_canvas_pwa(mem: &MemCli, options: &GuiOptions, body: &str) -> Response {
    let value = match parse_body(body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let token = match body_str(&value, "token") {
        Ok(token) => token.trim().to_string(),
        Err(response) => return response,
    };
    let dir = match registered_canvas_dir(mem, options, &token) {
        Ok(dir) => dir,
        Err(response) if response.status == 400 => {
            return Response::bad_request(
                "unknown or missing preview token — open the project first",
            )
        }
        Err(response) => return response,
    };
    let root = match canvas_root(mem) {
        Ok(root) => root,
        Err(response) => return response,
    };
    match apply_pwa(&root, &dir) {
        Ok((name, injected)) => Response::json(
            serde_json::json!({
                "ok": true,
                "name": name,
                "already": !injected,
                "files": ["manifest.json", "service-worker.js", "icon-192.png", "icon-512.png", "icon.svg"],
                "mtime": folder_mtime(&dir),
            })
            .to_string(),
        ),
        Err(error) => Response::error(error),
    }
}

/// Make a folder an installable PWA: write the manifest, service worker, and icons, and
/// inject the PWA tags into its index.html. Returns the app name + whether anything was
/// newly injected. Idempotent — reused by the "New → Mobile App/Game" scaffold.
fn apply_pwa(root: &std::path::Path, dir: &std::path::Path) -> Result<(String, bool), String> {
    let index_rel = std::path::Path::new("index.html");
    let mut html = read_canvas_text(root, dir, index_rel)
        .map_err(|_| "a PWA needs a web entry point — add an index.html first".to_string())?;

    let name = extract_title(&html)
        .or_else(|| dir.file_name().map(|s| s.to_string_lossy().to_string()))
        .unwrap_or_else(|| "App".to_string());
    let name = name.trim().to_string();
    let short: String = name
        .split_whitespace()
        .next()
        .unwrap_or(&name)
        .chars()
        .take(18)
        .collect();

    write_canvas_file(
        root,
        dir,
        std::path::Path::new("icon-512.png"),
        &pwa_png_icon(512),
    )
    .map_err(|e| format!("write icon: {e}"))?;
    let _ = write_canvas_file(
        root,
        dir,
        std::path::Path::new("icon-192.png"),
        &pwa_png_icon(192),
    );
    let _ = write_canvas_file(
        root,
        dir,
        std::path::Path::new("icon.svg"),
        PWA_ICON_SVG.as_bytes(),
    );

    let manifest = serde_json::json!({
        "name": name,
        "short_name": short,
        "start_url": ".",
        "scope": ".",
        "display": "standalone",
        "orientation": "any",
        "background_color": "#0a0b1a",
        "theme_color": "#d122e3",
        "icons": [
            { "src": "icon-192.png", "sizes": "192x192", "type": "image/png", "purpose": "any maskable" },
            { "src": "icon-512.png", "sizes": "512x512", "type": "image/png", "purpose": "any maskable" },
            { "src": "icon.svg", "sizes": "any", "type": "image/svg+xml" }
        ]
    });
    write_canvas_file(
        root,
        dir,
        std::path::Path::new("manifest.json"),
        &serde_json::to_vec_pretty(&manifest).unwrap_or_default(),
    )
    .map_err(|e| format!("write manifest: {e}"))?;
    write_canvas_file(
        root,
        dir,
        std::path::Path::new("service-worker.js"),
        PWA_SERVICE_WORKER.as_bytes(),
    )
    .map_err(|e| format!("write service worker: {e}"))?;

    let mut injected = false;
    if !html.contains("rel=\"manifest\"") {
        let head_tags = format!(
            "\n<link rel=\"manifest\" href=\"manifest.json\">\n<meta name=\"theme-color\" content=\"#d122e3\">\n<meta name=\"apple-mobile-web-app-capable\" content=\"yes\">\n<meta name=\"apple-mobile-web-app-status-bar-style\" content=\"black-translucent\">\n<meta name=\"apple-mobile-web-app-title\" content=\"{name}\">\n<link rel=\"apple-touch-icon\" href=\"icon-192.png\">\n"
        );
        html = inject_before(&html, "</head>", &head_tags);
        injected = true;
    }
    if !html.contains("width=device-width") {
        html = inject_before(
            &html,
            "</head>",
            "<meta name=\"viewport\" content=\"width=device-width, initial-scale=1, viewport-fit=cover\">\n",
        );
        injected = true;
    }
    if !html.contains("serviceWorker") {
        html = inject_before(&html, "</body>", PWA_SW_REGISTER);
        injected = true;
    }
    write_canvas_file(root, dir, index_rel, html.as_bytes())
        .map_err(|e| format!("update index.html: {e}"))?;
    Ok((name, injected))
}

/// `POST /api/canvas/new`: scaffold a fresh project under `<store>/canvas/<name>` and
/// stage starter files for the chosen kind — **"website"** (a site / web app) or **"app"**
/// (a mobile app / game, staged as an installable PWA from the start). Returns the new
/// folder path; the Studio then opens it. Local file writes only.
pub(super) fn mutation_canvas_new(mem: &MemCli, body: &str) -> Response {
    let value = match parse_body(body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let display = value
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let kind = value
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("website")
        .trim();
    let safe = sanitize_project_name(display);

    let canvas = match canvas_root(mem) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let dir = canvas.join(&safe);
    if std::fs::symlink_metadata(&dir).is_ok() {
        return Response::bad_request(
            "a project with that name already exists — pick another name",
        );
    }
    if let Err(error) = std::fs::create_dir_all(&dir) {
        return Response::error(format!("create project: {error}"));
    }

    let title = if display.is_empty() {
        safe.clone()
    } else {
        display.to_string()
    };
    // A "land" is a canvas project that also carries a signed concierge-land.json (written
    // below). 2D lands use the 2D land starter; 3D lands reuse the Babylon "game" scaffold
    // (engine + character controller + video capture) so the land ships a real 3D renderer.
    let land_renderer = if value.get("renderer").and_then(|v| v.as_str()) == Some("babylon3d") {
        "babylon3d"
    } else {
        "canvas2d"
    };
    let stage_kind = match kind {
        "land" if land_renderer == "babylon3d" => "game",
        other => other,
    };
    let (index, css) = match stage_kind {
        "app" => app_starter(&title),
        "movie" => movie_starter(&title),
        "game" => game_starter(&title),
        "land" => land_starter(&title),
        _ => website_starter(&title),
    };
    if let Err(error) = write_canvas_file(
        &canvas,
        &dir,
        std::path::Path::new("index.html"),
        index.as_bytes(),
    ) {
        return Response::error(format!("write index.html: {error}"));
    }
    let _ = write_canvas_file(
        &canvas,
        &dir,
        std::path::Path::new("style.css"),
        css.as_bytes(),
    );
    match stage_kind {
        "app" => {
            let _ = write_canvas_file(
                &canvas,
                &dir,
                std::path::Path::new("app.js"),
                APP_JS_STARTER.as_bytes(),
            );
            if let Err(error) = apply_pwa(&canvas, &dir) {
                return Response::error(error);
            }
        }
        "movie" => {
            // Self-contained animation skill: GSAP + Lottie are bundled into the project
            // (no CDN, no installs — works offline + on IPFS). The AI builds the motion in
            // animation.js; it plays in the preview and records to video in the browser
            // (MediaRecorder — no ffmpeg). For 3D the README points to scaffold_engine('three')
            // (in-browser, cinematic, seekable); Blender stays the optional heavy-offline path.
            let _ = write_canvas_file(&canvas, &dir, std::path::Path::new("gsap.min.js"), GSAP_JS);
            let _ = write_canvas_file(
                &canvas,
                &dir,
                std::path::Path::new("lottie.min.js"),
                LOTTIE_JS,
            );
            let _ = write_canvas_file(
                &canvas,
                &dir,
                std::path::Path::new("webm-muxer.js"),
                WEBM_MUXER_JS,
            );
            let _ = write_canvas_file(
                &canvas,
                &dir,
                std::path::Path::new("animation.js"),
                MOVIE_ANIMATION_JS.as_bytes(),
            );
            let _ = write_canvas_file(
                &canvas,
                &dir,
                std::path::Path::new("capture.js"),
                MOVIE_CAPTURE_JS.as_bytes(),
            );
            let _ = write_canvas_file(
                &canvas,
                &dir,
                std::path::Path::new("README.md"),
                movie_readme(&title).as_bytes(),
            );
        }
        "game" => {
            // The medium ENGINE (Babylon.js) + the deterministic video exporter + a drop-in
            // character controller — one scene is a 3D scene, a game, OR a movie. Self-contained.
            let _ = write_canvas_file(
                &canvas,
                &dir,
                std::path::Path::new("babylon.js"),
                BABYLON_JS,
            );
            let _ = write_canvas_file(
                &canvas,
                &dir,
                std::path::Path::new("webm-muxer.js"),
                WEBM_MUXER_JS,
            );
            let _ = write_canvas_file(
                &canvas,
                &dir,
                std::path::Path::new("capture.js"),
                MOVIE_CAPTURE_JS.as_bytes(),
            );
            let _ = write_canvas_file(
                &canvas,
                &dir,
                std::path::Path::new("CharacterController.js"),
                CHARACTER_CONTROLLER_JS,
            );
            let _ = write_canvas_file(
                &canvas,
                &dir,
                std::path::Path::new("README.md"),
                game_readme(&title).as_bytes(),
            );
        }
        "land" => {
            // A canvas2d land needs NO engine bundle — it renders with pure <canvas> (offline + IPFS,
            // no CDN). Legacy phaser2d lands still ship the engine locally.
            if land_renderer == "phaser2d" {
                let _ = write_canvas_file(
                    &canvas,
                    &dir,
                    std::path::Path::new("phaser.min.js"),
                    PHASER_JS,
                );
            }
            // The three default droid residents (the user's connected AIs) + their default layout.
            for (file, bytes) in [
                ("droid_librarian.png", DROID_LIBRARIAN_PNG),
                ("droid_builder.png", DROID_BUILDER_PNG),
                ("droid_auditor.png", DROID_AUDITOR_PNG),
                ("grass_1.png", TILE_GRASS_1),
                ("grass_2.png", TILE_GRASS_2),
                ("grass_3.png", TILE_GRASS_3),
                ("forest_2.png", TILE_FOREST_2),
                ("road.png", TILE_ROAD),
                ("water.png", TILE_WATER),
                ("Tree.png", TILE_TREE),
                ("Tree2.png", TILE_TREE2),
                ("Tree_tall.png", TILE_TREE_TALL),
                ("bush_1.png", TILE_BUSH_1),
                ("bush_2.png", TILE_BUSH_2),
                ("bush_3.png", TILE_BUSH_3),
                ("bush_4.png", TILE_BUSH_4),
                ("bush_5.png", TILE_BUSH_5),
                ("desert_bush_1.png", TILE_DESERT_BUSH_1),
                ("desert_bush_2.png", TILE_DESERT_BUSH_2),
                ("desert_bush_3.png", TILE_DESERT_BUSH_3),
                ("desert_bush_4.png", TILE_DESERT_BUSH_4),
                ("desert_bush_5.png", TILE_DESERT_BUSH_5),
                ("desert_bush_6.png", TILE_DESERT_BUSH_6),
                ("desert_forest_1.png", TILE_DESERT_FOREST_1),
                ("desert_grass_1.png", TILE_DESERT_GRASS_1),
                ("desert_grass_2.png", TILE_DESERT_GRASS_2),
                ("desert_grass_3.png", TILE_DESERT_GRASS_3),
                ("desert_road.png", TILE_DESERT_ROAD),
                ("desert_tree_1.png", TILE_DESERT_TREE_1),
                ("desert_tree_2.png", TILE_DESERT_TREE_2),
                ("desert_water.png", TILE_DESERT_WATER),
                ("rock_grey_1.png", TILE_ROCK_GREY_1),
                ("rock_grey_2.png", TILE_ROCK_GREY_2),
                ("rock_grey_3.png", TILE_ROCK_GREY_3),
                ("rock_grey_4.png", TILE_ROCK_GREY_4),
                ("rock_red_1.png", TILE_ROCK_RED_1),
                ("rock_red_2.png", TILE_ROCK_RED_2),
                ("rock_red_3.png", TILE_ROCK_RED_3),
                ("rock_red_4.png", TILE_ROCK_RED_4),
                ("rock_grey_5.png", TILE_ROCK_GREY_5),
                ("rock_grey_6.png", TILE_ROCK_GREY_6),
                ("rock_grey_7.png", TILE_ROCK_GREY_7),
                ("rock_grey_8.png", TILE_ROCK_GREY_8),
                ("rock_red_5.png", TILE_ROCK_RED_5),
                ("rock_red_6.png", TILE_ROCK_RED_6),
                ("rock_red_7.png", TILE_ROCK_RED_7),
                ("rock_red_8.png", TILE_ROCK_RED_8),
                ("rock_brown_1.png", TILE_ROCK_BROWN_1),
                ("rock_brown_2.png", TILE_ROCK_BROWN_2),
                ("rock_brown_3.png", TILE_ROCK_BROWN_3),
                ("rock_brown_4.png", TILE_ROCK_BROWN_4),
                ("rock_brown_5.png", TILE_ROCK_BROWN_5),
                ("rock_brown_6.png", TILE_ROCK_BROWN_6),
                ("rock_brown_7.png", TILE_ROCK_BROWN_7),
                ("rock_brown_8.png", TILE_ROCK_BROWN_8),
                ("rock_snow_1.png", TILE_ROCK_SNOW_1),
                ("rock_snow_2.png", TILE_ROCK_SNOW_2),
                ("rock_snow_3.png", TILE_ROCK_SNOW_3),
                ("rock_snow_4.png", TILE_ROCK_SNOW_4),
                ("rock_snow_5.png", TILE_ROCK_SNOW_5),
                ("rock_snow_6.png", TILE_ROCK_SNOW_6),
                ("rock_snow_7.png", TILE_ROCK_SNOW_7),
                ("rock_snow_8.png", TILE_ROCK_SNOW_8),
                ("rock_sand_1.png", TILE_ROCK_SAND_1),
                ("rock_sand_2.png", TILE_ROCK_SAND_2),
                ("rock_sand_3.png", TILE_ROCK_SAND_3),
                ("rock_sand_4.png", TILE_ROCK_SAND_4),
                ("rock_sand_5.png", TILE_ROCK_SAND_5),
                ("rock_sand_6.png", TILE_ROCK_SAND_6),
                ("rock_sand_7.png", TILE_ROCK_SAND_7),
                ("rock_sand_8.png", TILE_ROCK_SAND_8),
                ("snow_bush_1.png", TILE_SNOW_BUSH_1),
                ("snow_bush_2.png", TILE_SNOW_BUSH_2),
                ("snow_bush_3.png", TILE_SNOW_BUSH_3),
                ("snow_bush_4.png", TILE_SNOW_BUSH_4),
                ("snow_bush_5.png", TILE_SNOW_BUSH_5),
                ("snow_forest_1.png", TILE_SNOW_FOREST_1),
                ("snow_grass_1.png", TILE_SNOW_GRASS_1),
                ("snow_grass_2.png", TILE_SNOW_GRASS_2),
                ("snow_grass_3.png", TILE_SNOW_GRASS_3),
                ("snow_road.png", TILE_SNOW_ROAD),
                ("snow_tree_1.png", TILE_SNOW_TREE_1),
                ("snow_tree_2.png", TILE_SNOW_TREE_2),
                ("snow_tree_3.png", TILE_SNOW_TREE_3),
                ("snow_water.png", TILE_SNOW_WATER),
                ("volcanic_bush_1.png", TILE_VOLCANIC_BUSH_1),
                ("volcanic_bush_2.png", TILE_VOLCANIC_BUSH_2),
                ("volcanic_bush_3.png", TILE_VOLCANIC_BUSH_3),
                ("volcanic_bush_4.png", TILE_VOLCANIC_BUSH_4),
                ("volcanic_bush_5.png", TILE_VOLCANIC_BUSH_5),
                ("volcanic_forest_1.png", TILE_VOLCANIC_FOREST_1),
                ("volcanic_grass_1.png", TILE_VOLCANIC_GRASS_1),
                ("volcanic_grass_2.png", TILE_VOLCANIC_GRASS_2),
                ("volcanic_grass_3.png", TILE_VOLCANIC_GRASS_3),
                ("volcanic_road.png", TILE_VOLCANIC_ROAD),
                ("volcanic_tree_1.png", TILE_VOLCANIC_TREE_1),
                ("volcanic_tree_2.png", TILE_VOLCANIC_TREE_2),
                ("volcanic_tree_3.png", TILE_VOLCANIC_TREE_3),
                ("volcanic_water.png", TILE_VOLCANIC_WATER),
                ("water_surface_temperate.png", TILE_WATER_SURFACE_TEMPERATE),
                ("water_surface_snow.png", TILE_WATER_SURFACE_SNOW),
                ("water_surface_desert.png", TILE_WATER_SURFACE_DESERT),
                ("water_surface_volcanic.png", TILE_WATER_SURFACE_VOLCANIC),
                ("babylon.js", BABYLON_JS), // 2.5D building interiors (lazy-loaded by the land only when you enter a room)
                ("road_desert_cross.png", TILE_ROAD_DESERT_CROSS),
                ("road_desert_straight.png", TILE_ROAD_DESERT_STRAIGHT),
                ("road_desert_turnL.png", TILE_ROAD_DESERT_TURNL),
                ("road_desert_turnR.png", TILE_ROAD_DESERT_TURNR),
                ("road_ice_cross.png", TILE_ROAD_ICE_CROSS),
                ("road_ice_straight.png", TILE_ROAD_ICE_STRAIGHT),
                ("road_ice_turnL.png", TILE_ROAD_ICE_TURNL),
                ("road_ice_turnR.png", TILE_ROAD_ICE_TURNR),
                ("road_lunar_cross.png", TILE_ROAD_LUNAR_CROSS),
                ("road_lunar_straight.png", TILE_ROAD_LUNAR_STRAIGHT),
                ("road_lunar_turnL.png", TILE_ROAD_LUNAR_TURNL),
                ("road_lunar_turnR.png", TILE_ROAD_LUNAR_TURNR),
                ("road_stone_cross.png", TILE_ROAD_STONE_CROSS),
                ("road_stone_straight.png", TILE_ROAD_STONE_STRAIGHT),
                ("road_stone_turnL.png", TILE_ROAD_STONE_TURNL),
                ("road_stone_turnR.png", TILE_ROAD_STONE_TURNR),
                ("road_volc_cross.png", TILE_ROAD_VOLC_CROSS),
                ("road_volc_straight.png", TILE_ROAD_VOLC_STRAIGHT),
                ("road_volc_turnL.png", TILE_ROAD_VOLC_TURNL),
                ("road_volc_turnR.png", TILE_ROAD_VOLC_TURNR),
            ] {
                let _ = write_canvas_file(&canvas, &dir, std::path::Path::new(file), bytes);
            }
            let _ = write_canvas_file(
                &canvas,
                &dir,
                std::path::Path::new("placements.json"),
                DEFAULT_PLACEMENTS.as_bytes(),
            );
        }
        _ => {}
    }

    // A land is born signed: stamp a verified concierge-land.json so the saved project shows up
    // in the Homestead (where the manifest signature is the gate). Signed with the node's AgentID.
    if kind == "land" {
        let mut render = serde_json::Map::new();
        render.insert(
            land_renderer.to_string(),
            serde_json::json!({ "entry": "index.html" }),
        );
        let core = concierge_core::homestead::LandCore {
            name: title.clone(),
            coordinates: concierge_core::homestead::Coordinates { x: 0, y: 0 },
            renderer: land_renderer.to_string(),
            portals: Vec::new(),
            residents: Vec::new(),
        };
        match concierge_core::homestead::LandManifest::build_signed(
            mem,
            core,
            serde_json::Value::Object(render),
        ) {
            Ok(manifest) => match manifest.to_json() {
                Ok(json) => {
                    if let Err(error) = write_canvas_file(
                        &canvas,
                        &dir,
                        std::path::Path::new("concierge-land.json"),
                        json.as_bytes(),
                    ) {
                        return Response::error(format!("write land manifest: {error}"));
                    }
                }
                Err(error) => return Response::error(error.to_string()),
            },
            Err(error) => return Response::error(error.to_string()),
        }
    }

    // Tell the MCP server (a separate process) which project the user is now in, so its
    // write tools edit THESE staged files instead of defaulting to a stray "draft" folder.
    set_active_project(mem, &safe);

    Response::json(
        serde_json::json!({
            "ok": true,
            "name": safe,
            "kind": kind,
            "path": dir.to_string_lossy(),
        })
        .to_string(),
    )
}

/// Record the project the Studio currently has open in `<store>/canvas/.active` (one line, the
/// bare folder name). The MCP server — a *separate process* that only shares the filesystem —
/// reads this so its write/read tools default to the folder the user is looking at, instead of a
/// stray "draft" the user never sees. Best-effort: a write failure here only loses the default.
pub(super) fn set_active_project(mem: &MemCli, name: &str) {
    if let Ok(root) = canvas_root(mem) {
        let _ = std::fs::write(root.join(".active"), name.as_bytes());
    }
}

/// `POST /api/canvas/delete`: permanently remove a saved project folder under
/// `<store>/canvas/<name>`. Path-guarded to a *direct child* of the canvas folder — never
/// `.checkpoints`, never traversal. Local file delete only, irreversible.
pub(super) fn mutation_canvas_delete(mem: &MemCli, body: &str) -> Response {
    let value = match parse_body(body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let name = match body_str(&value, "name") {
        Ok(name) => name.trim().to_string(),
        Err(response) => return response,
    };
    if name.is_empty()
        || name.starts_with('.')
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
    {
        return Response::bad_request("invalid project name");
    }
    let canvas = match canvas_root(mem) {
        Ok(root) => root,
        Err(response) => return response,
    };
    // The realised target must be an existing direct child of the canvas folder.
    let canon_dir = match canvas.join(&name).canonicalize() {
        Ok(dir) => dir,
        _ => return Response::bad_request("no such project"),
    };
    if !canon_dir.is_dir() || canon_dir.parent() != Some(canvas.as_path()) {
        return Response::forbidden();
    }
    if let Err(error) = std::fs::remove_dir_all(&canon_dir) {
        return Response::error(format!("delete project: {error}"));
    }
    Response::json(serde_json::json!({ "ok": true }).to_string())
}

/// Folder-safe project slug: letters/digits/`-`/`_`, spaces → `-`, everything else dropped;
/// trimmed to 64 chars; never empty.
fn sanitize_project_name(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
            out.push(c);
        } else if c == ' ' && !out.ends_with('-') {
            out.push('-');
        }
        // Cap at 48 to match the MCP server's safe_site(), so the `.active` folder name
        // round-trips exactly and its write tools target the same folder.
        if out.len() >= 48 {
            break;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "new-project".to_string()
    } else {
        trimmed
    }
}

fn website_starter(title: &str) -> (String, String) {
    let html = format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n<title>{title}</title>\n<link rel=\"stylesheet\" href=\"style.css\">\n</head>\n<body>\n  <main>\n    <span class=\"eyebrow\">New site</span>\n    <h1>{title}</h1>\n    <p>Your new website. Tell the Concierge what to build &mdash; it writes the files right here, and they render live beside you.</p>\n    <a class=\"cta\" href=\"#\">Get started</a>\n  </main>\n</body>\n</html>\n"
    );
    (html, STARTER_SITE_CSS.to_string())
}

fn app_starter(title: &str) -> (String, String) {
    let html = format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1, viewport-fit=cover\">\n<title>{title}</title>\n<link rel=\"stylesheet\" href=\"style.css\">\n</head>\n<body>\n  <div id=\"app\">\n    <h1>{title}</h1>\n    <p>Your new app. Describe the app or game you want &mdash; the Concierge builds it here, already set up to install on a phone.</p>\n    <button id=\"start\">Tap to start</button>\n  </div>\n  <script src=\"app.js\"></script>\n</body>\n</html>\n"
    );
    (html, STARTER_APP_CSS.to_string())
}

/// A **land** starter: a self-contained, dependency-free HTML page that already speaks the
/// Homestead capability bridge (see HOMESTEAD_CAPABILITY_BRIDGE.md). It runs in a sandboxed,
/// null-origin iframe, so it can't touch `/api/*` directly — every privileged action is an
/// `rpc` request to the trusted host (the parent window). The template ships a tiny inlined
/// bridge client and demos it: it lists residents from the event feed and saves a note to its
/// own folder via `fs.write`. No engine bundled, so it always renders (even under Brave's
/// farbled canvas). Create → pin it from Studio → it appears in the Homestead.
fn land_starter(title: &str) -> (String, String) {
    (
        LAND_INDEX_HTML.replace("__TITLE__", title),
        STARTER_LAND_CSS.to_string(),
    )
}

const LAND_INDEX_HTML: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1, maximum-scale=1" />
<title>__TITLE__</title>
<!--
  Concierge 2D isometric land — canvas2d renderer (pure <canvas>, no engine bundle; offline + IPFS).
  World = tile grid drawn as solid iso CUBES (pixel-art tiles bundled in-folder). AUTO MAP GENERATOR
  (WFC + lake/forest shaping + roads + tree/bush planting) persists to world.json (content-addressed
  in the signed manifest). Droid residents stand on the world and are controllable — by you (click +
  WASD) and by the AI (resident_goto / window.coworkMoveResident). Inject assets from Studio (or the
  ⊕ INJECT button) → click a tile to place; placements persist to maps.json. Edit freely.
-->
<link rel="preconnect" href="https://fonts.googleapis.com" />
<link rel="preconnect" href="https://fonts.gstatic.com" crossorigin />
<link href="https://fonts.googleapis.com/css2?family=Press+Start+2P&family=VT323&family=Baloo+2:wght@500;600;700&display=swap" rel="stylesheet" />
<script>
window.addEventListener('error', function (e) {
  var d = document.getElementById('err');
  if (!d) { d = document.createElement('div'); d.id = 'err';
    d.style.cssText = 'position:fixed;left:10px;top:10px;z-index:99999;background:#3a0d0d;color:#ffd9d9;border:1px solid #a33;padding:8px 12px;border-radius:6px;font:13px monospace;max-width:88%;white-space:pre-wrap';
    (document.body || document.documentElement).appendChild(d); }
  d.textContent = 'ERROR: ' + (e.message || e) + (e.filename ? '  [' + String(e.filename).split('/').pop() + ':' + e.lineno + ']' : '');
});
</script>
<style>
  :root{--gold:#d8b24a;--gold-hi:#f1d97e;--gold-lo:#6e5320;--bronze:#8a6a2c;--ink:#271b08;--parch:#ece0c0;--green:#6fbf73;--red:#c75c45;--dim:#b6a784;
    --pixel:'Press Start 2P',ui-monospace,monospace;--read:'VT323',ui-monospace,monospace;--soft:'Baloo 2',system-ui,sans-serif;}
  *{box-sizing:border-box} html,body{height:100%;margin:0}
  body{background:radial-gradient(1100px 700px at 50% -10%,#1c1408 0%,#0a0703 65%),#070501;color:var(--parch);font-family:var(--read);overflow:hidden;image-rendering:pixelated}
  #stage{position:fixed;inset:0;overflow:hidden;background:#0c0a05}
  #game{position:absolute;inset:0;display:block;cursor:grab} #game:active{cursor:grabbing} body.placing #game{cursor:crosshair}
  #game3d{position:absolute;inset:0;display:none;z-index:5;touch-action:none} body.room3d #game3d{display:block} body.room3d.placing #game3d{cursor:crosshair}
  #controls{position:absolute;right:14px;bottom:14px;z-index:6;display:flex;gap:8px;flex-wrap:wrap;justify-content:flex-end;max-width:80%}
  .ctl{font-family:var(--pixel);font-size:9px;letter-spacing:1px;color:var(--ink);cursor:pointer;padding:9px 12px;border-radius:5px;border:2px solid var(--gold-lo);border-top-color:var(--gold-hi);
    background:linear-gradient(180deg,var(--gold-hi),var(--bronze));box-shadow:inset 0 2px 0 rgba(255,255,255,.35),0 2px 0 #000;text-shadow:0 1px 0 rgba(255,255,255,.25)}
  .ctl:hover{filter:brightness(1.08)} .ctl:active{transform:translateY(2px)}
  .owner{display:none} body.can-edit .owner{display:inline-block}
  #gen{position:absolute;left:14px;top:14px;z-index:6;display:none;flex-direction:column;gap:6px;background:rgba(12,10,5,.86);padding:10px;border:1px solid #3a2f15;border-radius:8px;font-family:var(--read);font-size:15px}
  body.can-edit #gen{display:flex}
  #gen .row{display:flex;align-items:center;gap:6px} #gen label{color:var(--dim);min-width:52px} #gen input[type=range]{width:110px}
  #gen.collapsed .row:not(.hdr){display:none} #gen.collapsed{padding:8px 12px} #gen .hdr{cursor:pointer;gap:10px}
  #gen .v{color:var(--green);min-width:24px;text-align:right} #gen input[type=number]{width:74px;background:#1c160a;color:var(--gold-hi);border:1px solid var(--gold-lo);border-radius:4px;padding:2px 4px;font-family:var(--read)}
  #size{position:absolute;right:14px;top:14px;z-index:7;display:none;flex-direction:column;gap:6px;background:rgba(12,10,5,.92);padding:10px 12px;border:1px solid #3a2f15;border-radius:8px;font-family:var(--read);font-size:15px;min-width:188px}
  body.has-sel #size{display:flex}
  #size .row{display:flex;align-items:center;gap:6px} #size label{color:var(--dim);min-width:46px} #size input[type=range]{width:120px} #size .v{color:var(--green);min-width:34px;text-align:right}
  #size .title{font-family:var(--pixel);font-size:8px;color:var(--gold-hi);letter-spacing:.5px}
  #palette{position:absolute;left:14px;top:14px;z-index:8;display:none;flex-direction:column;gap:5px;background:rgba(12,10,5,.93);padding:10px;border:1px solid #3a2f15;border-radius:8px}
  body.can-edit.design #palette{display:flex} body.design #gen{display:none}
  /* inside a room: hide the iso Studio panels for a clean view, but KEEP the add-asset (Inject) button so you can decorate indoors */
  body.interior #gen, body.interior #palette, body.interior #size{display:none !important}
  body.interior #controls .ctl{display:none !important}
  body.interior #controls #injectBtn{display:inline-flex !important}
  #palette .title{font-family:var(--pixel);font-size:8px;color:var(--gold-hi);margin-bottom:2px}
  .brush{font-family:var(--read);font-size:15px;color:#ece0c0;background:#1c160a;border:2px solid #3a2f15;border-radius:5px;padding:5px 10px;cursor:pointer;display:flex;align-items:center;gap:8px}
  .brush:before{content:'';width:12px;height:12px;border-radius:2px;background:var(--sw,#4a9e4e)}
  .brush[data-b=forest]{--sw:#2f6e3a}.brush[data-b=water]{--sw:#3a78c8}.brush[data-b=road]{--sw:#8d8a82}.brush[data-b=tree]{--sw:#2f7a3a}.brush[data-b=bush]{--sw:#3f8f49}.brush[data-b=eraser]{--sw:#c75c45}
  .brush[data-b=mountain]{--sw:#6a4a30}.brush[data-b=lower]{--sw:#9c8a6a}
  .brush[data-b=bio_temperate]{--sw:#4a8b3a}.brush[data-b=bio_snow]{--sw:#dfe9f2}.brush[data-b=bio_desert]{--sw:#d8b170}.brush[data-b=bio_volcanic]{--sw:#7a3b2e}
  .brush.sel{border-color:var(--gold-hi);background:#2a2010}
  #bubbles{position:absolute;top:16px;left:50%;transform:translateX(-50%);width:min(640px,86%);display:flex;flex-direction:column;align-items:center;gap:9px;pointer-events:none;z-index:5}
  .bubble{max-width:100%;font-family:var(--soft);font-weight:600;font-size:15px;line-height:1.35;color:#4a3b1e;padding:10px 18px;border-radius:18px;
    background:linear-gradient(180deg,#fffdf6,#fbefcf 0%,#fcefd2);border:2px solid #f0dca6;box-shadow:0 8px 22px rgba(0,0,0,.28),inset 0 1px 0 rgba(255,255,255,.85);
    opacity:0;transform:translateY(-8px) scale(.96);animation:bin .34s cubic-bezier(.2,.9,.3,1.25) forwards}
  .bubble .tag{color:#3a8f5b;font-weight:700} .bubble.ok .tag{color:#2f9e54} .bubble.warn .tag{color:#c98a2e}
  .bubble.fade{animation:bout .5s ease forwards} @keyframes bin{to{opacity:1;transform:translateY(0) scale(1)}} @keyframes bout{to{opacity:0;transform:translateY(-6px) scale(.98)}}
  #hud-bl{position:absolute;left:16px;bottom:14px;z-index:5;display:flex;flex-direction:column;gap:6px;pointer-events:none;user-select:none}
  .res{display:inline-flex;align-items:center;gap:9px;line-height:1;white-space:nowrap;font-size:18px;color:var(--parch);text-shadow:1px 1px 0 #000,0 0 7px rgba(0,0,0,.7)}
  .res .gem{width:9px;height:9px;transform:rotate(45deg);border:1px solid #000;flex:0 0 auto}
  .res .gem.lib{background:var(--green);box-shadow:0 0 7px var(--green)} .res .gem.bld{background:var(--gold);box-shadow:0 0 7px var(--gold)} .res .gem.aud{background:var(--red);box-shadow:0 0 7px var(--red)}
  .res .name{font-family:var(--pixel);font-size:8px;letter-spacing:.5px;color:var(--gold-hi);text-shadow:1px 1px 0 #000} .res .who{color:var(--parch)} .res.off{opacity:.62} .res.off .who{color:var(--dim)}
  /* ── in-game Workshop 2D asset editor ── */
  #workshop{position:fixed;inset:0;z-index:99997;display:none;flex-direction:column;background:rgba(8,10,14,.98);color:#d9e3f0;font:14px 'VT323',ui-monospace,monospace}
  body.workshop #workshop{display:flex}
  #workshop .wk-head{display:flex;align-items:center;gap:12px;padding:10px 16px;border-bottom:1px solid #273142;background:#111722;flex-wrap:wrap}
  #workshop .wk-title{color:#f1c15e;font-size:20px}
  #workshop .wk-sp{flex:1}
  #workshop select,#workshop input[type=text],#workshop #wkName{background:#1c160a;color:#f1d97e;border:1px solid #6e5320;border-radius:4px;padding:3px 6px;font:inherit}
  #workshop #wkName{width:130px}
  #workshop label{color:#8393a8}
  #workshop .wk-body{flex:1;display:flex;min-height:0}
  #workshop .wk-tools{width:180px;padding:12px;display:flex;flex-direction:column;gap:6px;border-right:1px solid #273142;overflow:auto}
  #workshop .wk-tool,#workshop .wk-bz,#workshop .ctl{background:#1a2230;color:#cfe0ff;border:1px solid #33405a;border-radius:5px;padding:6px 9px;cursor:pointer;text-align:left;font:inherit}
  #workshop .wk-tool.sel,#workshop .wk-bz.sel{background:#2b4c8c;border-color:#4ad8ff;color:#fff}
  #workshop .wk-bz{width:36px;text-align:center}
  #workshop .row{display:flex;gap:5px}
  #workshop .wk-sub{color:#8393a8;font-size:13px;margin-top:8px}
  #workshop .wk-swatches{display:flex;flex-wrap:wrap;gap:4px}
  #workshop .wk-sw{width:22px;height:22px;border:1px solid #000;border-radius:3px;cursor:pointer}
  #workshop .wk-canvas-wrap{flex:1;display:grid;place-items:center;overflow:auto;background:#07090d}
  #workshop #wkcanvas{image-rendering:pixelated;box-shadow:0 0 0 1px #33405a;cursor:crosshair}
  #workshop .wk-left{width:46%;max-width:560px;padding:16px;display:flex;flex-direction:column;gap:8px;border-right:1px solid #273142;overflow:auto}
  #workshop .wk-right{flex:1;padding:16px;display:flex;flex-direction:column;gap:8px;min-width:0}
  #workshop textarea{background:#0c1017;color:#d9e3f0;border:1px solid #33405a;border-radius:6px;padding:9px;font:14px 'VT323',ui-monospace,monospace;resize:none;width:100%;box-sizing:border-box}
  #workshop #wkPrompt{min-height:130px}
  #workshop #wkFull{flex:1;min-height:180px;color:#8ea6c0;font-size:13px;line-height:1.35}
  #workshop .wk-types{display:flex;flex-wrap:wrap;gap:6px}
  #workshop .wk-type{background:#1a2230;color:#cfe0ff;border:1px solid #33405a;border-radius:6px;padding:8px 13px;cursor:pointer;font:inherit}
  #workshop .wk-type.sel{background:#2b4c8c;border-color:#4ad8ff;color:#fff}
  #workshop .wk-build{background:#2f7d3f;border-color:#4ad86a;color:#fff;font-size:17px;padding:11px;text-align:center}
  #workshop .wk-mini{padding:2px 8px;font-size:12px}
  #workshop .wk-status{color:#8393a8;font-size:13px}
  #workshop input[type=file]{color:#8393a8;font:inherit}
</style>
</head>
<body>
  <section id="stage">
    <canvas id="game"></canvas>
    <canvas id="game3d"></canvas>
    <div id="gen" class="collapsed">
      <div class="row hdr" id="genHdr"><strong style="color:var(--gold-hi)">AUTO WORLD</strong><span id="genTog" style="margin-left:auto;color:var(--gold-hi)">▸</span></div>
      <div class="row"><label>Size</label><input id="msz" type="range" min="10" max="64" value="32"><span class="v" id="mszv"></span></div>
      <div class="row"><strong style="color:var(--gold-hi);font-size:11px">BIOME MIX</strong></div>
      <div class="row"><label>Temp.</label><input id="bT" type="range" min="0" max="10" value="10"><span class="v" id="bTv"></span></div>
      <div class="row"><label>Snow</label><input id="bS" type="range" min="0" max="10" value="0"><span class="v" id="bSv"></span></div>
      <div class="row"><label>Desert</label><input id="bD" type="range" min="0" max="10" value="0"><span class="v" id="bDv"></span></div>
      <div class="row"><label>Volcanic</label><input id="bV" type="range" min="0" max="10" value="0"><span class="v" id="bVv"></span></div>
      <div class="row"><strong style="color:var(--gold-hi);font-size:11px">TERRAIN</strong></div>
      <div class="row"><label>Grass</label><input id="wg" type="range" min="0" max="30" value="12"><span class="v" id="wgv"></span></div>
      <div class="row"><label>Forest</label><input id="wf" type="range" min="0" max="30" value="5"><span class="v" id="wfv"></span></div>
      <div class="row"><label>Water</label><input id="ww" type="range" min="0" max="30" value="3"><span class="v" id="wwv"></span></div>
      <div class="row"><label>Trees</label><input id="td" type="range" min="0" max="100" value="55"><span class="v" id="tdv"></span></div>
      <div class="row"><label>Bushes</label><input id="bd" type="range" min="0" max="100" value="22"><span class="v" id="bdv"></span></div>
      <div class="row"><label>Roads</label><input id="rc" type="range" min="0" max="8" value="3"><span class="v" id="rcv"></span></div>
      <div class="row"><label>Seed</label><input id="seedI" type="number" value="1"></div>
    </div>
    <div id="palette">
      <div class="title">PAINT BRUSH</div>
      <button class="brush sel" data-b="grass">Grass</button>
      <button class="brush" data-b="forest">Forest</button>
      <button class="brush" data-b="water">Water</button>
      <button class="brush" data-b="road">Road</button>
      <button class="brush" data-b="mountain">Mountain ▲</button>
      <button class="brush" data-b="lower">Lower ▼</button>
      <button class="brush" data-b="tree">Tree</button>
      <button class="brush" data-b="bush">Bush</button>
      <div class="title" style="margin-top:6px">BIOME</div>
      <button class="brush" data-b="bio_temperate">Temperate</button>
      <button class="brush" data-b="bio_snow">Snow</button>
      <button class="brush" data-b="bio_desert">Desert</button>
      <button class="brush" data-b="bio_volcanic">Volcanic</button>
      <button class="brush" data-b="eraser">Eraser</button>
    </div>
    <div id="controls">
      <button class="ctl owner" id="genBtn">⟳ GENERATE</button>
      <button class="ctl owner" id="seedBtn">🎲 NEW SEED</button>
      <button class="ctl owner" id="injectBtn">⊕ INJECT</button>
      <button class="ctl owner" id="autoBtn">⊞ AUTOTILE</button>
      <button class="ctl owner" id="designBtn">✎ DESIGN</button>
      <button class="ctl owner" id="workshopBtn">🛠 WORKSHOP</button>
      <button class="ctl" id="teamBtn">★ TEAM</button>
      <button class="ctl" id="rotateBtn">⟳ ROTATE</button>
      <button class="ctl" id="zoomInBtn">＋</button>
      <button class="ctl" id="zoomOutBtn">－</button>
      <button class="ctl" id="fitBtn">⤢ FIT</button>
      <button class="ctl owner" id="updateBtn">⤴ UPDATE LAND</button>
    </div>
    <div id="size">
      <div class="title" id="sizeName">ASSET</div>
      <div class="row"><label>Size X</label><input id="sxR" type="range" min="0.125" max="4" step="0.05" value="1"><span class="v" id="sxV">1.00</span></div>
      <div class="row"><label>Size Y</label><input id="syR" type="range" min="0.125" max="4" step="0.05" value="1"><span class="v" id="syV">1.00</span></div>
      <div class="row" style="gap:8px;margin-top:2px"><button class="ctl" id="flipBtn">⇋ FLIP</button><button class="ctl" id="copyBtn">⧉ COPY</button><button class="ctl" id="delBtn">✖ REMOVE</button><button class="ctl" id="deselBtn">✓ DONE</button></div>
    </div>
    <div id="workshop">
      <div class="wk-head">
        <span class="wk-title">🛠 WORKSHOP — build with AI</span>
        <label>Name <input id="wkName" type="text" value="asset" maxlength="24"></label>
        <span class="wk-sp"></span>
        <button class="ctl" id="wkClose">✖ CLOSE</button>
      </div>
      <div class="wk-body">
        <div class="wk-left">
          <div class="wk-sub">1 · What are you building?</div>
          <div class="wk-types" id="wkTypes"></div>
          <div class="wk-sub">2 · Describe it in your own words</div>
          <textarea id="wkPrompt" placeholder="e.g. a rugged desert dune-buggy — roll cage, fat sand tyres, faded orange paint, exposed engine"></textarea>
          <button class="ctl wk-build" id="wkBuild">✦ BUILD WITH AI</button>
          <div class="wk-sub">Already generated the image? Import it</div>
          <input type="file" id="wkImport" accept="image/*">
        </div>
        <div class="wk-right">
          <div class="wk-sub">Exact prompt your AI receives <button class="ctl wk-mini" id="wkCopy">⧉ Copy</button></div>
          <textarea id="wkFull" readonly placeholder="Pick a type and describe your asset — the isometric spec (and, for characters/vehicles, the full animated-sheet requirement) is added here automatically."></textarea>
          <div class="wk-status" id="wkStatus">Choose a type to begin.</div>
          <div class="wk-preview" id="wkPreview"></div>
        </div>
      </div>
    </div>
    <div id="bubbles"></div>
    <div id="hud-bl"><div class="res-list">
      <div class="res" data-role="librarian"><span class="gem lib"></span><span class="name">LIBRARIAN</span><span class="who">You · Scholarly Droid</span></div>
      <div class="res off" data-role="builder"><span class="gem bld"></span><span class="name">BUILDER</span><span class="who">unassigned</span></div>
      <div class="res off" data-role="auditor"><span class="gem aud"></span><span class="name">AUDITOR</span><span class="who">unassigned</span></div>
    </div></div>
  </section>

<script>
/* Capability bridge — sandboxed null-origin iframe ↔ trusted host via postMessage. */
(function (w) { "use strict";
  var pending = Object.create(null), seq = 0, listeners = [];
  w.addEventListener("message", function (e) {
    if (e.source !== w.parent) return; var m = e.data; if (!m || typeof m !== "object") return;
    if (m.concierge === "rpc-reply" && pending[m.id]) { var p = pending[m.id]; delete pending[m.id]; clearTimeout(p.timer); if (m.ok) p.resolve(m.result); else p.reject(m.error || { code: "error" }); }
    else if (m.concierge === "event") { for (var i = 0; i < listeners.length; i++) { try { listeners[i](m); } catch (_) {} } }
  });
  function rpc(verb, args) { return new Promise(function (resolve, reject) { var id = "r" + (++seq);
    pending[id] = { resolve: resolve, reject: reject, timer: setTimeout(function () { delete pending[id]; reject({ code: "timeout" }); }, 30000) };
    w.parent.postMessage({ concierge: "rpc", id: id, verb: verb, args: args || {} }, "*"); }); }
  w.Concierge = { rpc: rpc, onEvent: function (fn) { listeners.push(fn); return function () { var i = listeners.indexOf(fn); if (i >= 0) listeners.splice(i, 1); }; },
    fs: { read: function (p) { return rpc("fs.read", { path: p }); }, write: function (p, c) { return rpc("fs.write", { path: p, content: c }); } } };
})(window);
var MAX_BUBBLES = 4, BUBBLE_TTL = 5200;
function say(text, kind) { var wrap = document.getElementById('bubbles'); var el = document.createElement('div'); el.className = 'bubble ' + (kind || 'sys');
  el.innerHTML = text.replace(/^(\[[^\]]+\])/, '<span class="tag">$1</span>'); wrap.appendChild(el);
  while (wrap.children.length > MAX_BUBBLES) wrap.removeChild(wrap.firstChild);
  setTimeout(function () { el.classList.add('fade'); setTimeout(function () { el.remove(); }, 500); }, BUBBLE_TTL); }
function bridgeFs(){ return window.Concierge && window.Concierge.fs; }
</script>

<script>
/* ── canvas2d isometric land (v2: generator + inject + control) ─────────────── */
var TW = 64, STEP = 35, SPRITE = 64, HW = TW / 2;
var ASSET_SCALE = 0.125;   // injected props render at their OWN art pixels × this. 0.5/N for N× HD art (N=4) so 4× source keeps the SAME in-world footprint, just sharper — see ART_HD_REMASTER_PLAN.md. (tune to taste)
var WATER_TEX_SCALE = 0.62;   // seamless water ripple: on-screen size of one texture repeat = tex px × scale × this. ~1.2 tiles/repeat (non-tile-aligned so the body never looks gridded). Lower = finer ripple.
var SLAB_DEPTH = 2.8;    // map's earth-slab thickness, in tile-steps (bigger = chunkier land mass at the edges)
var CAN_EDIT = false, DIRTY = false;

/* seeded RNG */
function mulberry32(a){return function(){a|=0;a=a+0x6D2B79F5|0;var t=Math.imul(a^a>>>15,1|a);t=t+Math.imul(t^t>>>7,61|t)^t;return((t^t>>>14)>>>0)/4294967296;};}
var RNG = mulberry32(1); function ri(n){return Math.floor(RNG()*n);} function rrange(a,b){return a+Math.floor(RNG()*(b-a));} function rbool(p){return RNG()<p;}

/* tiles + adjacency */
var G=0,F=1,W=2,R=3,TREE=4,BUSH=5;
var ADJ={0:[0,1,2,3,4,5],1:[0,1,3],2:[2,0],3:[3,0,4,5],4:[4,0,3],5:[5,0,3]};
function compat(a,b){return ADJ[a].indexOf(b)>=0 && ADJ[b].indexOf(a)>=0;}

/* iso math (tile space, base TW/STEP — used for movement & click→tile) */
function rotTile(gx,gy,kk){var cx=(WORLD.W-1)/2,cy=(WORLD.H-1)/2,dx=gx-cx,dy=gy-cy;switch(((kk%4)+4)%4){case 1:return[cx-dy,cy+dx];case 2:return[cx-dx,cy-dy];case 3:return[cx+dy,cy-dx];default:return[cx+dx,cy+dy];}}
function unrotTile(gx,gy,kk){return rotTile(gx,gy,(4-(((kk%4)+4)%4))%4);}
function tileToScreen(gx,gy){var r=rotTile(gx,gy,k);return[(r[0]-r[1])*TW/2,(r[0]+r[1])*STEP/2];}
function screenToTile(sx,sy){var a=sx/(TW/2),b=sy/(STEP/2),rx=(a+b)/2,ry=(b-a)/2;return unrotTile(rx,ry,k);}
function depthOf(gx,gy){var r=rotTile(gx,gy,k);return r[0]+r[1];}

/* generator (ported from world.rs) */
function chooseWeighted(c,wt){var t=0,i;for(i=0;i<c.length;i++)t+=wt[c[i]]||0;if(t===0)return c[ri(c.length)];var roll=ri(t);for(i=0;i<c.length;i++){var w=wt[c[i]]||0;if(roll<w)return c[i];roll-=w;}return c[c.length-1];}
function genRandom(MW,MH,opt,wt){var n=MW*MH,t=new Array(n),i;for(i=0;i<n;i++)t[i]=chooseWeighted(opt.slice(),wt);return t;}
function tryWFC(MW,MH,opt,wt){var n=MW*MH,wave=new Array(n),i;for(i=0;i<n;i++)wave[i]=opt.slice();
  function nb(j){var x=j%MW,y=(j/MW)|0,r=[];if(y>0)r.push(j-MW);if(y<MH-1)r.push(j+MW);if(x>0)r.push(j-1);if(x<MW-1)r.push(j+1);return r;}
  function minE(){var be=1e9,j;for(j=0;j<n;j++){var e=wave[j].length;if(e>1&&e<be)be=e;}if(be===1e9)return -1;var m=[];for(j=0;j<n;j++)if(wave[j].length===be)m.push(j);return m[ri(m.length)];}
  function prop(s){var q=[s];while(q.length){var c=q.pop(),cur=wave[c],ns=nb(c),kk;for(kk=0;kk<ns.length;kk++){var ni=ns[kk],bf=wave[ni].length;wave[ni]=wave[ni].filter(function(nc){return cur.some(function(cc){return compat(cc,nc);});});if(wave[ni].length===0)return false;if(wave[ni].length!==bf)q.push(ni);}}return true;}
  var cell;while((cell=minE())>=0){wave[cell]=[chooseWeighted(wave[cell],wt)];if(!prop(cell))return null;}
  var t=new Array(n);for(i=0;i<n;i++){if(!wave[i].length)return null;t[i]=wave[i].length===1?wave[i][0]:chooseWeighted(wave[i],wt);}return t;}
function genWFC(MW,MH,opt,wt){for(var r=0;r<24;r++){var t=tryWFC(MW,MH,opt,wt);if(t)return t;}return genRandom(MW,MH,opt,wt);}
function count8(t,MW,MH,i,kind){var x=i%MW,y=(i/MW)|0,c=0,dx,dy;for(dy=-1;dy<=1;dy++)for(dx=-1;dx<=1;dx++){if(!dx&&!dy)continue;var nx=x+dx,ny=y+dy;if(nx<0||ny<0||nx>=MW||ny>=MH)continue;if(t[ny*MW+nx]===kind)c++;}return c;}
function shapeLakes(t,MW,MH,it){for(var s=0;s<it;s++){var nx=t.slice(),i;for(i=0;i<t.length;i++){var wn=count8(t,MW,MH,i,W);if(t[i]===W){if(wn<2)nx[i]=G;}else if(t[i]===G&&wn>=4&&count8(t,MW,MH,i,F)===0)nx[i]=W;}for(i=0;i<t.length;i++)t[i]=nx[i];}}
function growForest(t,MW,MH,seedc,spread,decay,steps){var q=[],i;for(i=0;i<t.length;i++){if((t[i]===G||t[i]===F)&&count8(t,MW,MH,i,W)===0&&rbool(seedc)){t[i]=F;q.push([i,spread,0]);}}var h=0;while(h<q.length){var e=q[h++],ix=e[0],ch=e[1],st=e[2];if(st>=steps||ch<=0)continue;var x=ix%MW,y=(ix/MW)|0,ns=[];if(y>0)ns.push(ix-MW);if(y<MH-1)ns.push(ix+MW);if(x>0)ns.push(ix-1);if(x<MW-1)ns.push(ix+1);for(var kk=0;kk<ns.length;kk++){var ni=ns[kk];if(t[ni]===G&&count8(t,MW,MH,ni,W)===0&&rbool(ch)){t[ni]=F;q.push([ni,Math.max(0,ch-decay),st+1]);}}}}
function findPath(t,MW,MH,s,e){var n=MW*MH,vis=new Uint8Array(n),prev=new Int32Array(n).fill(-1),q=[s];vis[s]=1;var h=0;while(h<q.length){var i=q[h++];if(i===e)break;var x=i%MW,y=(i/MW)|0,ns=[];if(y>0)ns.push(i-MW);if(y<MH-1)ns.push(i+MW);if(x>0)ns.push(i-1);if(x<MW-1)ns.push(i+1);for(var a=ns.length-1;a>0;a--){var b=ri(a+1),tmp=ns[a];ns[a]=ns[b];ns[b]=tmp;}for(var kk=0;kk<ns.length;kk++){var ni=ns[kk];if(vis[ni])continue;if(ni!==e&&t[ni]===W)continue;vis[ni]=1;prev[ni]=i;q.push(ni);}}if(!vis[e])return null;var path=[],cur=e;while(cur!==s){path.push(cur);cur=prev[cur];if(cur<0)return null;}path.push(s);return path;}
function carveRoads(t,MW,MH,count){if(MW<2||MH<1||count===0)return;var carved=0,a=0,mx=Math.max(count*12,24);while(a<mx&&carved<count){a++;var h=rbool(0.5),s,e;if(h){s=ri(MH)*MW;e=ri(MH)*MW+(MW-1);}else{s=ri(MW);e=(MH-1)*MW+ri(MW);}var p=findPath(t,MW,MH,s,e);if(p){for(var i=0;i<p.length;i++)t[p[i]]=R;carved++;}}}
function plantObjects(t,MW,MH,treeD,bushD){var n=MW*MH,obj=new Array(n).fill(null),i;for(i=0;i<n;i++){if(t[i]!==G&&t[i]!==F)continue;if(count8(t,MW,MH,i,W)>0||count8(t,MW,MH,i,R)>0)continue;if(t[i]===F&&rbool(treeD))obj[i]={k:TREE,v:ri(1000)};else if(t[i]===G&&rbool(bushD))obj[i]={k:BUSH,v:ri(1000)};}return obj;}   // v = variant index, taken modulo the tile's biome tree/bush count at draw
/* BIOME MAP: assign each tile one of the 4 themes via smooth low-frequency noise weighted by the
   biome sliders, so higher weight ⇒ bigger region and weight 0 ⇒ that biome is absent. Contiguous
   blobs (not per-tile noise) keep regions coherent. */
function genBiomes(MW,MH,wts){ var n=MW*MH,biome=new Array(n).fill(0);
  var active=[]; for(var b=0;b<4;b++) if((wts[b]||0)>0) active.push(b);
  if(active.length<=1){ var only=active.length?active[0]:0; for(var i=0;i<n;i++)biome[i]=only; return biome; }
  var cell=Math.max(3,Math.round(Math.min(MW,MH)/3.2));   // region scale in tiles
  var gw=Math.ceil(MW/cell)+2, gh=Math.ceil(MH/cell)+2, fields={};
  active.forEach(function(bb){ var f=new Array(gw*gh); for(var j=0;j<f.length;j++)f[j]=RNG(); fields[bb]=f; });
  function samp(f,px,py){ var fx=px/cell,fy=py/cell,x0=Math.floor(fx),y0=Math.floor(fy),tx=fx-x0,ty=fy-y0;
    function g(a,c){return f[c*gw+a];} var a=g(x0,y0),b2=g(x0+1,y0),c2=g(x0,y0+1),d2=g(x0+1,y0+1);
    return (a*(1-tx)+b2*tx)*(1-ty)+(c2*(1-tx)+d2*tx)*ty; }
  for(var y=0;y<MH;y++)for(var x=0;x<MW;x++){ var best=-1e9,pick=active[0];
    for(var ai=0;ai<active.length;ai++){ var bi=active[ai], v=samp(fields[bi],x,y)*Math.pow(wts[bi],0.85); if(v>best){best=v;pick=bi;} }
    biome[y*MW+x]=pick; }
  return biome; }
function generateWorld(p){RNG=mulberry32((p.seed>>>0)||1);var t=genWFC(p.mw,p.mh,[G,F,W],[p.wg,p.wf,p.ww,0]);shapeLakes(t,p.mw,p.mh,3);growForest(t,p.mw,p.mh,0.015,0.85,0.18,6);carveRoads(t,p.mw,p.mh,p.rc);var biome=genBiomes(p.mw,p.mh,[p.bT||0,p.bS||0,p.bD||0,p.bV||0]);return {format:3,seed:p.seed,params:p,W:p.mw,H:p.mh,tiles:t,biome:biome,obj:plantObjects(t,p.mw,p.mh,p.td/100,p.bd/100),elev:new Array(p.mw*p.mh).fill(0)};}

/* assets: pixel-art tiles + droid sheets + dynamic (injected) image cache */
/* THEMES — every biome carries its own ground/tree/bush/rock art. The per-tile biome map
   (WORLD.biome) selects which theme draws each tile, so one world blends grassland, snow,
   desert and volcanic regions. Temperate = the base set; snow/desert/volcanic use <theme>_ files;
   each biome has its own rock set: temperate=rock_brown (mossy), snow=rock_snow (capped), desert=rock_sand (dunes), volcanic=rock_red; rock_grey stays in the library as lunar/neutral. */
var THEME_KEYS=['temperate','snow','desert','volcanic'];
var THEMES={
  temperate:{grass:['grass_1.png','grass_2.png','grass_3.png'],forest:['forest_2.png'],road:['road.png'],water:['water.png'],surface:['water_surface_temperate.png'],tree:['Tree.png','Tree2.png','Tree_tall.png'],bush:['bush_1.png','bush_2.png','bush_3.png','bush_4.png','bush_5.png'],rock:['rock_brown_1.png','rock_brown_2.png','rock_brown_3.png','rock_brown_4.png','rock_brown_5.png','rock_brown_6.png','rock_brown_7.png','rock_brown_8.png']},
  snow:{grass:['snow_grass_1.png','snow_grass_2.png','snow_grass_3.png'],forest:['snow_forest_1.png'],road:['snow_road.png'],water:['snow_water.png'],surface:['water_surface_snow.png'],tree:['snow_tree_1.png','snow_tree_2.png','snow_tree_3.png'],bush:['snow_bush_1.png','snow_bush_2.png','snow_bush_3.png','snow_bush_4.png','snow_bush_5.png'],rock:['rock_snow_1.png','rock_snow_2.png','rock_snow_3.png','rock_snow_4.png','rock_snow_5.png','rock_snow_6.png','rock_snow_7.png','rock_snow_8.png']},
  desert:{grass:['desert_grass_1.png','desert_grass_2.png','desert_grass_3.png'],forest:['desert_forest_1.png'],road:['desert_road.png'],water:['desert_water.png'],surface:['water_surface_desert.png'],tree:['desert_tree_1.png','desert_tree_2.png'],bush:['desert_bush_1.png','desert_bush_2.png','desert_bush_3.png','desert_bush_4.png','desert_bush_5.png','desert_bush_6.png'],rock:['rock_sand_1.png','rock_sand_2.png','rock_sand_3.png','rock_sand_4.png','rock_sand_5.png','rock_sand_6.png','rock_sand_7.png','rock_sand_8.png']},
  volcanic:{grass:['volcanic_grass_1.png','volcanic_grass_2.png','volcanic_grass_3.png'],forest:['volcanic_forest_1.png'],road:['volcanic_road.png'],water:['volcanic_water.png'],surface:['water_surface_volcanic.png'],tree:['volcanic_tree_1.png','volcanic_tree_2.png','volcanic_tree_3.png'],bush:['volcanic_bush_1.png','volcanic_bush_2.png','volcanic_bush_3.png','volcanic_bush_4.png','volcanic_bush_5.png'],rock:['rock_red_1.png','rock_red_2.png','rock_red_3.png','rock_red_4.png','rock_red_5.png','rock_red_6.png','rock_red_7.png','rock_red_8.png']}
};
var TIMG={}; THEME_KEYS.forEach(function(t){TIMG[t]={grass:[],forest:[],road:[],water:[],surface:[],tree:[],bush:[],rock:[]};});
function waterTex(bm){ var s=TIMG[biomeKey(bm)].surface; return s&&s[0]; }   // seamless bankless ripple for this biome
function biomeKey(b){return THEME_KEYS[(((b|0)%4)+4)%4];}
var DROIDS=[{role:'librarian',file:'droid_librarian.png',label:'LIBRARIAN'},{role:'builder',file:'droid_builder.png',label:'BUILDER'},{role:'auditor',file:'droid_auditor.png',label:'AUDITOR'}];
var droidImg={}, IMGCACHE={};
function getImg(src,cb){ if(IMGCACHE[src]){ if(IMGCACHE[src].complete)cb&&cb(IMGCACHE[src]); else IMGCACHE[src].addEventListener('load',function(){cb&&cb(IMGCACHE[src]);}); return IMGCACHE[src]; }
  var im=new Image(); IMGCACHE[src]=im; im.onload=function(){im._w=im.naturalWidth;im._h=im.naturalHeight;cb&&cb(im);requestFrame();}; im.onerror=function(){cb&&cb(null);}; im.src=src; return im; }
function loadAssets(cb){ var srcs=[]; THEME_KEYS.forEach(function(t){Object.keys(THEMES[t]).forEach(function(kk){THEMES[t][kk].forEach(function(f){srcs.push([t,kk,f]);});});});
  var left=srcs.length+DROIDS.length; function done(){if(--left<=0)cb();}
  srcs.forEach(function(s){var im=new Image();im.onload=function(){im._w=im.naturalWidth;im._h=im.naturalHeight;done();};im.onerror=done;im.src=s[2];TIMG[s[0]][s[1]].push(im);});   // browser caches by URL so shared files (rock_grey/rock_red, temperate base) cost one fetch
  DROIDS.forEach(function(d){var im=new Image();im.onload=im.onerror=done;im.src=d.file;droidImg[d.role]=im;}); }
function kindArr(kind,biome){ var T=TIMG[biomeKey(biome)]||TIMG.temperate; return kind===G?T.grass:kind===F?(T.forest.length?T.forest:T.grass):kind===W?T.water:kind===R?T.road:T.grass; }
function vpick(arr,x,y,seed){if(!arr||!arr.length)return null;var h=(seed^((x*73856093)>>>0)^((y*19349663)>>>0))>>>0;h^=(h>>>13);return arr[h%arr.length];}
/* Derive a BANKLESS rippled water tile from water.png: keep its cyan ripple pixels, recolour the
   baked bank/rim/grass to water. Touching water then merges into one body using the REAL pixel art;
   the bank is re-added only on LAND-facing edges (from water.png's own rim, clipped). */
var waterFill={};   // per-theme bankless water surface (built from each theme's own water tile)
function buildWaterFill(){ THEME_KEYS.forEach(function(th){ var im=TIMG[th].water&&TIMG[th].water[0]; if(!im)return; var w=im._w||im.naturalWidth, h=im._h||im.naturalHeight; if(!w||!h)return;
  var c=document.createElement('canvas'); c.width=w; c.height=h; var x=c.getContext('2d'); x.imageSmoothingEnabled=false; x.drawImage(im,0,0); var d;
  try{ d=x.getImageData(0,0,w,h); }catch(e){ return; } var p=d.data, i, rs=[],gs=[],bs=[];
  for(i=0;i<p.length;i+=4){ if(p[i+3]>40 && p[i+2]>140 && p[i+2]>p[i]+15){ rs.push(p[i]); gs.push(p[i+1]); bs.push(p[i+2]); } }   // ripple (cyan) pixels
  if(!rs.length) return; function md(a){ a.sort(function(u,v){return u-v;}); return a[a.length>>1]; } var mr=md(rs),mg=md(gs),mb=md(bs);
  for(i=0;i<p.length;i+=4){ if(p[i+3]>40 && !(p[i+2]>140 && p[i+2]>p[i]+15)){ p[i]=mr; p[i+1]=mg; p[i+2]=mb; p[i+3]=255; } }   // recolour bank → water
  x.putImageData(d,0,0); waterFill[th]=c; }); }
/* Trim transparent padding client-side (same-origin land files), so an injected asset is content-tight
   no matter what the host serves. Returns {canvas, w, h, ax} where ax = bottom-row ground-contact column. */
function trimImage(img){ var w=img.naturalWidth||img.width, h=img.naturalHeight||img.height; if(!w||!h) return null;
  var c=document.createElement('canvas'); c.width=w; c.height=h; var x=c.getContext('2d'); x.drawImage(img,0,0);
  var d; try{ d=x.getImageData(0,0,w,h).data; }catch(e){ return {canvas:img,w:w,h:h,ax:0.5}; }
  var minx=w,miny=h,maxx=0,maxy=0,any=false,yy,xx;
  for(yy=0;yy<h;yy++)for(xx=0;xx<w;xx++){ if(d[(yy*w+xx)*4+3]>8){ any=true; if(xx<minx)minx=xx; if(xx>maxx)maxx=xx; if(yy<miny)miny=yy; if(yy>maxy)maxy=yy; } }
  if(!any) return {canvas:img,w:w,h:h,ax:0.5};
  var tw2=maxx-minx+1, th2=maxy-miny+1, oc=document.createElement('canvas'); oc.width=tw2; oc.height=th2;
  oc.getContext('2d').drawImage(c, minx,miny,tw2,th2, 0,0,tw2,th2);
  var lo=tw2,hi=0; for(xx=0;xx<tw2;xx++){ if(d[(maxy*w+(minx+xx))*4+3]>8){ if(xx<lo)lo=xx; if(xx>hi)hi=xx; } }
  return {canvas:oc, w:tw2, h:th2, ax: hi>=lo ? ((lo+hi)/2)/tw2 : 0.5};
}
function backPath(file){ return String(file).replace(/(\.[a-z0-9]+)([?#].*)?$/i, '_back$1$2'); }   // rear-view convention: <name>.png → <name>_back.png
function loadBack(o){ if(!(o.kind==='building' || /building/i.test(o.file)))return; var bp=backPath(o.file); if(bp===o.file)return;   // a building can ship a back sprite; auto-used at 180°/270°. Absent → silently keeps using the front (1-view buildings still work)
  getImg(bp,function(bimg){ if(!bimg)return; var bt=trimImage(bimg); o.cvBack=bt?bt.canvas:bimg; o.wBack=bt?bt.w:(bimg.naturalWidth||o.w); o.hBack=bt?bt.h:(bimg.naturalHeight||o.h); o.axBack=(bt&&bt.ax>=0&&bt.ax<=1)?bt.ax:0.5; staticBake(); frame(); }); }
var ROAD_FOOT=4, ROAD_ANCHOR_Y=0.355;
function assetBase(file){ return String(file||'').split('/').pop().replace(/[?#].*$/,'').toLowerCase(); }
function isRoadAsset(file,kind,media){ var n=assetBase(file); return kind==='road'||(media&&media.kind==='road')||(/^road_/.test(n))||/^(road|desert_road|snow_road|volcanic_road)\.png$/.test(n); }
function roadBiome(file,fallback){ var n=assetBase(file); if(/desert/.test(n))return 2; if(/ice|snow/.test(n))return 1; if(/volc|lava/.test(n))return 3; return fallback!=null?fallback:0; }
function roadFootFromScale(scale,fallbackFoot){ var v=+scale; if(isFinite(v)&&v>0)return Math.max(1,Math.round(ROAD_FOOT*v)); return Math.max(1,Math.round(fallbackFoot||ROAD_FOOT)); }
function roadScaleFromFoot(foot){ return Math.max(1,Math.round(foot||ROAD_FOOT))/ROAD_FOOT; }
function normalizeRoadSize(o){ if(!o)return; var fw=roadFootFromScale(o.sx,o.footw),fh=roadFootFromScale(o.sy,o.footh||o.footw); if(WORLD){fw=Math.max(1,Math.min(WORLD.W,fw));fh=Math.max(1,Math.min(WORLD.H,fh));} o.footw=fw;o.footh=fh;o.sx=roadScaleFromFoot(fw);o.sy=roadScaleFromFoot(fh);o.gx=Math.round(o.gx||0);o.gy=Math.round(o.gy||0); if(WORLD){o.gx=Math.max(0,Math.min(WORLD.W-fw,o.gx));o.gy=Math.max(0,Math.min(WORLD.H-fh,o.gy));} }
function roadFootprint(gx,gy,p){ var fw=roadFootFromScale(p&&p.sx,p&&p.footw),fh=roadFootFromScale(p&&p.sy,p&&p.footh||p&&p.footw); fw=Math.max(1,Math.min(WORLD.W,fw));fh=Math.max(1,Math.min(WORLD.H,fh)); var x0=Math.round(gx),y0=Math.round(gy); x0=Math.max(0,Math.min(WORLD.W-fw,x0)); y0=Math.max(0,Math.min(WORLD.H-fh,y0)); return {large:true,fw:fw,fh:fh,x0:x0,y0:y0,x1:x0+fw-1,y1:y0+fh-1,drawX:x0+(fw-1)/2,drawY:y0+(fh-1)/2,depth:depthOf(x0+fw-1,y0+fh-1)}; }
/* Road art comes from imported PNG assets; do not redraw it procedurally. */
function addProp(file,gx,gy,save,sx,sy,flip,kind,media,footw,footh){ getImg(file,function(img){ if(!img)return; var road=isRoadAsset(file,kind,media), tr=road?null:trimImage(img);
  var roadFw=road?roadFootFromScale(sx,footw):null, roadFh=road?roadFootFromScale(sy,footh||footw):null;
  var o={file:file,gx:road?Math.round(gx):gx,gy:road?Math.round(gy):gy,kind:road?'road':(kind||null),media:media||null,footw:road?roadFw:(footw||null),footh:road?roadFh:(footh||null),cv:tr?tr.canvas:img,w:tr?tr.w:(img.naturalWidth||64),h:tr?tr.h:(img.naturalHeight||64),ax:road?0.5:(tr?tr.ax:0.5),sx:road?roadScaleFromFoot(roadFw):(sx||1),sy:road?roadScaleFromFoot(roadFh):(sy||1),flip:road?false:!!flip,cvBack:null,road:road,solid:road?false:undefined,block:road?false:(/(?:^|\/)block_/i.test(String(file))||kind==='block'),ramp:road?false:(/stair|ramp|slope/i.test(String(file))||kind==='ramp'||kind==='stair')};   // block=stackable iso cube: sized to ONE tile + stacks by its true cube height (like the map's own cubes / solid crates), independent of art resolution
  if(road)normalizeRoadSize(o);
  var b=o.media&&o.media.building, sz=String((b&&b.size)||'').toLowerCase(); if(!o.footw&&b&&b.footprint){ o.footw=b.footprint.w||b.footprint.width||b.footprint.x||null; o.footh=b.footprint.h||b.footprint.height||b.footprint.y||o.footw; }
  if(!o.footw&&sz){ o.footw=sz==='large'?6:(sz==='medium'?4:3); o.footh=o.footw; }
  OBJECTS.push(o); loadBack(o); autoTileWalls(); staticBake(); if(save){ selectProp(o); saveMaps(); say('[STUDIO] Placed '+String(file).split('/').pop()+' — drag to move · stack · resize · ✖.','ok'); } frame(); }); }

/* character animation (12x5 sheet, 64x80) */
var ANIMS={down:[0,11],up:[12,23],left:[24,35],right:[36,47],work:[48,59]};
var REST={down:0,up:12,left:24,right:36};

/* state */
var WORLD=null, OBJECTS=[], CHARS=[], OBJDRAW=[], CELLS=[], SOLID={}, ROAD={}, RAMP={}, BLOCKH={}, BLOCKTOP={}, controlled=null, pending=null;   // ROAD: injected road props from older maps. RAMP: stair/ramp tiles (climb +1). BLOCKH/BLOCKTOP: stacked blocks are walkable elevated ground — count of levels + top-face px so characters stand ON TOP and climb them via stairs.
var MODE='iso', INT=null, nearDoor=null;   // interior side-scroll mode (P1: walk into buildings with E)
var DRIVE=null, CAR_SPEED_MULT=4;   // when set {car,seats,cap}: you're driving a vehicle on the map (view unchanged); car moves 4× walk with the same terrainSpeed off-road slowdown
var REMOTE={};   // live multiplayer presence: agentId -> {name,sheet,place,building,x,y,tx,ty,facing,state,frame,t}. Empty until other peers on this land are online — the world is shared, so remote players show on the MAP and inside ROOMS the same way.
function myName(){ return (controlled&&(controlled.label||controlled.role)) || 'Player'; }
function buildingId(o){ return (o&&o.uid) || (String((o&&o.file)||'building').split('/').pop().replace(/\.[a-z0-9]+$/i,'')+'@'+Math.round((o&&o.gx)||0)+','+Math.round((o&&o.gy)||0)); }   // stable per-instance id so two players resolve the SAME room
var INTERIORS={};   // per-building indoor furniture: {buildingId:{furniture:[{file,x,scale}]}} — persisted to interiors.json, restored on enter
var k=0, scale=1, panX=0, panY=0, OFF=document.createElement('canvas'), OCTX=OFF.getContext('2d'), worldOX=0, worldOY=0, worldW=0, worldH=0, worldMinX=0, worldMinY=0;
var autoFit=true;   // while true, resizing/maximizing re-fits the map to fill the window; a manual zoom/pan turns it off (FIT re-enables)
var cv=document.getElementById('game'), ctx=cv.getContext('2d');
var keys={}, lastT=0, loopOn=false;
var AQ_T=0, FISH=[], nextFishT=3, hasWater=false;   // animated water: elapsed seconds, active fish jumps, next spawn time, whether the world has any water
var WALK_PX_PER_SEC=64, TARGET_TILES_PER_SEC=1.15, OFFROAD_SPEED=0.42, STONE_ROAD_SPEED=OFFROAD_SPEED*2, STREET_ROAD_SPEED=1, TEAM_GAP=1.05, CAM_FOLLOW=7.5, WALK_ANIM_FPS=6.5, FOLLOW_ANIM_FPS=10;
var TEAM=null, TEAM_SEQ=1;

/* ── static bake: terrain + generated objects + injected props ───────────── */
function projOff(gx,gy){var r=rotTile(gx,gy,k);return [worldOX+(r[0]-r[1])*(TW*scale)/2, worldOY+(r[0]+r[1])*(STEP*scale)/2];}
function elevAt(gx,gy){ if(!WORLD||!WORLD.elev)return 0; var rx=Math.round(gx),ry=Math.round(gy); if(rx<0||ry<0||rx>=WORLD.W||ry>=WORLD.H)return 0; return WORLD.elev[ry*WORLD.W+rx]||0; }
function elevLift(gx,gy){ return elevAt(gx,gy)*(STEP*scale)*0.9; }   // px a tile (and anything on it) is raised per elevation level → mountains/depth
function standH(gx,gy){ var i=Math.round(gy)*WORLD.W+Math.round(gx); return elevAt(gx,gy)+((BLOCKH&&BLOCKH[i])||0); }   // effective standable LEVEL = terrain elevation + stacked blocks (used for climb rules)
function standLift(gx,gy){ var rx=Math.round(gx),ry=Math.round(gy), i=ry*WORLD.W+rx, r=(RAMP&&RAMP[i]);
  if(r&&r.loLift!=null){ var t=(r.axis==='x')?(gx-rx+0.5):(gy-ry+0.5); if(r.dir<0)t=1-t; t=Math.max(0,Math.min(1,t)); return r.loLift+(r.hiLift-r.loLift)*t; }   // on a stair: ride the incline — height eases from the low end to the high end across the tile
  return elevLift(gx,gy)+Math.max((BLOCKTOP&&BLOCKTOP[i])||0, subBlockLift(gx,gy)); }   // px a character is raised to stand on TOP of terrain + stacked blocks (incl. sub-tile shrunk blocks at the exact point)
function subBlockLift(x,y){ var t=0; for(var i=0;i<SUBBLK.length;i++){ var b=SUBBLK[i]; if(x>=b.x0&&x<b.x1&&y>=b.y0&&y<b.y1&&b.top>t) t=b.top; } return t; }   // visual lift on a shrunk block = the tallest rect under the point
/* Wall AUTO-TILING: a directional `*_se/_sw` asset connects along ONE diagonal; auto-flip each piece
   to face the axis where its same-family neighbours are, so dropped walls form continuous lines +
   corners without manual flipping. Family = the base name without the _se/_sw suffix. */
var autoTile=true, GRID=0.125;   // placement snap step in tiles — ALWAYS eighth-tile: every asset places/drags on the finest grid (roads + full-size blocks still self-snap coarser so they connect)
var SUBBLK=[];   // shrunk (<1-tile) blocks' precise collision rects {x0,y0,x1,y1,h} in tile coords — rebuilt each staticBake
function snap(v){ return GRID>=1 ? Math.round(v) : Math.round(v/GRID)*GRID; }
function famOf(file){ var m=/^(.*)_(se|sw|ne|nw)(\.[a-z0-9]+)$/i.exec(String(file||'').replace(/[?].*$/,'')); return m?m[1].toLowerCase():null; }
function autoTileWalls(){ if(!autoTile)return; var byTile={},i;
  for(i=0;i<OBJECTS.length;i++){ var o=OBJECTS[i]; o._fam=famOf(o.file); if(o._fam) byTile[Math.round(o.gx)+','+Math.round(o.gy)+'|'+o._fam]=true; }
  for(i=0;i<OBJECTS.length;i++){ var p=OBJECTS[i]; if(!p._fam)continue; var gx=Math.round(p.gx),gy=Math.round(p.gy);
    var hasGx=byTile[(gx-1)+','+gy+'|'+p._fam]||byTile[(gx+1)+','+gy+'|'+p._fam];
    var hasGy=byTile[gx+','+(gy-1)+'|'+p._fam]||byTile[gx+','+(gy+1)+'|'+p._fam];
    if(hasGx&&!hasGy){p.flip=true;p._corner=false;} else if(hasGy&&!hasGx){p.flip=false;p._corner=false;} else if(hasGx&&hasGy){p.flip=false;p._corner=true;} else {p._corner=false;} }   // gx-line⇒flip · gy-line⇒unflipped · corner⇒draw BOTH faces (closes the notch)
}
function hasLargeFootprint(p){ return !!p && !p.block && (p.footw || p.kind==='building' || /building|garage|arena|factory|vault|beacom|workshop|house/i.test(String(p.file||''))); }
function assetFootprint(p,pw,tw){
  var large=hasLargeFootprint(p), fw=1, fh=1;
  if(large){
    if(p.footw){ fw=Math.round(p.footw); fh=Math.round(p.footh||p.footw); }
    else { var fn=String(p.file||'').toLowerCase(), min=/arena|coliseum|factory|vault|workshop/i.test(fn)?6:(/garage|gearhead|house/i.test(fn)?3:2); fw=Math.max(min,Math.min(9,Math.round(pw/tw))); fh=fw; }
    fw=Math.max(1,Math.min(WORLD.W,fw)); fh=Math.max(1,Math.min(WORLD.H,fh));
    var x0=Math.round(p.gx)-Math.floor((fw-1)/2), y0=Math.round(p.gy)-Math.floor((fh-1)/2);
    x0=Math.max(0,Math.min(WORLD.W-fw,x0)); y0=Math.max(0,Math.min(WORLD.H-fh,y0));
    var x1=x0+fw-1, y1=y0+fh-1, cs=[[x0,y0],[x1,y0],[x0,y1],[x1,y1]], best=cs[0], bd=depthOf(cs[0][0],cs[0][1]);
    for(var i=1;i<cs.length;i++){ var d=depthOf(cs[i][0],cs[i][1]); if(d>bd){ bd=d; best=cs[i]; } }
    return {large:true,fw:fw,fh:fh,x0:x0,y0:y0,x1:x1,y1:y1,drawX:best[0],drawY:best[1],depth:bd};
  }
  return {large:false,fw:1,fh:1,x0:Math.round(p.gx),y0:Math.round(p.gy),x1:Math.round(p.gx),y1:Math.round(p.gy),drawX:p.gx,drawY:p.gy,depth:depthOf(p.gx,p.gy)};
}
function staticBake(){
  if(!WORLD)return; var tw=TW*scale, step=STEP*scale, sprite=SPRITE*scale, hw=tw/2;
  var cells=[],minx=1e9,miny=1e9,maxx=-1e9,maxy=-1e9,x,y;
  for(y=0;y<WORLD.H;y++)for(x=0;x<WORLD.W;x++){var r=rotTile(x,y,k),ix=(r[0]-r[1])*tw/2,iy=(r[0]+r[1])*step/2;
    cells.push({x:x,y:y,ix:ix,iy:iy,d:r[0]+r[1]});
    minx=Math.min(minx,ix-hw);maxx=Math.max(maxx,ix+hw);miny=Math.min(miny,iy-Math.max(sprite,tw*2.6));maxy=Math.max(maxy,iy+step*SLAB_DEPTH);}   // reserve room below for the earth slab so FIT frames it
  var pad=24;worldOX=-minx+pad;worldOY=-miny+pad;
  worldW=Math.ceil(maxx-minx+2*pad);worldH=Math.ceil(maxy-miny+2*pad);   // world content size (for centering) — NOT an offscreen canvas anymore
  cells.sort(function(a,b){return a.d-b.d;});
  // Build the draw lists. Flat terrain is drawn DIRECTLY to the visible canvas (culled) each frame
  // rather than baked into one world-sized offscreen canvas — that canvas blew past the webview's
  // ~2048px limit past size ~30 and dropped pixels (the black-gaps bug). Trees/props/cubes go in
  // OBJDRAW so they depth-sort against characters.
  OBJDRAW=[]; CELLS=[];
  var hh=step/2, WSIZE=computeWaterSizes();   // connected water-body size per tile → shore scales (small=grass, big=beach)
  hasWater=false; if(WORLD&&WORLD.tiles){ for(var _hw=0;_hw<WORLD.tiles.length;_hw++){ if(WORLD.tiles[_hw]===W){hasWater=true;break;} } } if(hasWater&&MODE==='iso') requestFrame();   // water present → keep the anim loop running for ripples + fish
  for(var ci=0;ci<cells.length;ci++){var c=cells[ci],i=c.y*WORLD.W+c.x,ix=c.ix+worldOX,iy=c.iy+worldOY;
    var tk=WORLD.tiles[i]; if(tk!==0&&tk!==1&&tk!==2&&tk!==3){tk=0;WORLD.tiles[i]=0;}   // BASELINE: any out-of-range/empty slot defaults to grass (never a gap)
    var bm=(WORLD.biome&&WORLD.biome[i])||0;   // which theme paints this tile (0=temperate,1=snow,2=desert,3=volcanic)
    var tile=vpick(kindArr(tk,bm),c.x,c.y,WORLD.seed>>>0);
    var er=rotTile(c.x,c.y,k);   // max rotated r0 = front-RIGHT map edge, max r1 = front-LEFT edge → draw an earth-layer slab face there
    var bNE=false,bSE=false,bSW=false,bNW=false;   // water shore: a bank shows on a screen edge only where the neighbour across it is NOT water (so touching water merges into one body)
    if(tk===W){ var land=function(rr0,rr1){ var o=unrotTile(rr0,rr1,k),oX=Math.round(o[0]),oY=Math.round(o[1]); return (oX<0||oY<0||oX>=WORLD.W||oY>=WORLD.H)||WORLD.tiles[oY*WORLD.W+oX]!==W; };
      bSE=land(er[0]+1,er[1]); bSW=land(er[0],er[1]+1); bNW=land(er[0]-1,er[1]); bNE=land(er[0],er[1]-1); }
    var beach=false; if(tk!==W&&WSIZE){ var _nb=[[c.x-1,c.y],[c.x+1,c.y],[c.x,c.y-1],[c.x,c.y+1]]; for(var _q=0;_q<4;_q++){ var _qx=_nb[_q][0],_qy=_nb[_q][1]; if(_qx<0||_qy<0||_qx>=WORLD.W||_qy>=WORLD.H)continue; var _qi=_qy*WORLD.W+_qx; if(WORLD.tiles[_qi]===W&&WSIZE[_qi]>=60){beach=true;break;} } }   // a LAND tile touching a BIG (≥60-tile) water body → render as a full sand beach tile
    CELLS.push({ix:ix,iy:iy,tile:tile,tw:tw,sprite:sprite,step:step,k:tk,se:Math.round(er[0])===WORLD.W-1,sw:Math.round(er[1])===WORLD.H-1,seed:((c.x*73856093)^(c.y*19349663))>>>0,bNE:bNE,bSE:bSE,bSW:bSW,bNW:bNW,bm:bm,bodySize:(WSIZE&&tk===W?(WSIZE[i]||1):0),beach:beach});   // flat ground — drawn + culled per frame (k=kind; bm=biome/theme; se/sw=slab faces; bNE..=water shore edges; seed=stable earth texture)
    var e=(WORLD.elev&&WORLD.elev[i])||0, lift=e*step*0.9;
    if(e>0){ OBJDRAW.push({d:c.d-0.0006, terr:true, tile:tile, ix:ix, iy:iy, lift:lift, hh:hh, hw:hw, tw:tw, sprite:sprite});   // raised cube → goes in the depth-sorted list so characters/props correctly hide BEHIND mountains (not draw over)
      var isPeak=e>=elevAt(c.x+1,c.y)&&e>=elevAt(c.x-1,c.y)&&e>=elevAt(c.x,c.y+1)&&e>=elevAt(c.x,c.y-1);   // mountains use the biome's rock set: a themed rock sprite crowns each peak (cube stays for the base + collision)
      var rkArr=TIMG[biomeKey(bm)].rock; if(isPeak&&rkArr&&rkArr.length){ var rim=vpick(rkArr,c.x,c.y,(WORLD.seed>>>0)^0x9e3779b1); if(rim&&rim.complete){ var rbW=tw*1.7, rbH=rbW*(rim._h/rim._w); OBJDRAW.push({d:c.d-0.0004, im:rim, x:(ix-rbW/2), y:(iy-lift-rbH+step*0.35), w:rbW, h:rbH}); } } }
    var o=WORLD.obj[i]; if(o){ var _T=TIMG[biomeKey(bm)], oarr=o.k===TREE?_T.tree:_T.bush; if(!oarr||!oarr.length)oarr=TIMG.temperate[o.k===TREE?'tree':'bush']; var im=oarr[o.v%oarr.length]; if(im&&im.complete){ var oh=tw*(im._h/im._w); OBJDRAW.push({d:c.d, im:im, x:(ix-tw/2), y:(iy-lift-oh+(o.k===TREE?-30:-25)*scale), w:tw, h:oh}); } }
  }
  var viewMinX=0, viewMinY=0, viewMaxX=worldW, viewMaxY=worldH;
  var stackZ={}; SOLID={}; ROAD={}; RAMP={}; BLOCKH={}; BLOCKTOP={}; SUBBLK=[]; var ramps=[];   // props stack per tile + are collidable; ROAD marks old injected roads; STAIRS/ramps are directional ascenders (solid sides, climb the front); blocks are walkable elevated ground
  for(var pi=0;pi<OBJECTS.length;pi++){ var p=OBJECTS[pi]; if(!p.cv)continue; if(p._driving)continue; var key=p.gx.toFixed(3)+','+p.gy.toFixed(3); var z=stackZ[key]||0; var pp=projOff(p.gx,p.gy), fp=null;
    if(isVehicle(p)){ var _vsi=carSheetImg(p); if(isSheetArt(_vsi)){   // a PARKED directional-sheet vehicle draws ONE rest frame (front-facing), not the whole strip — like a character standing still
      var _fw=(_vsi.naturalWidth/12)|0,_fh=(_vsi.naturalHeight/5)|0,_rf=vehRestFrame('down'),_dw=64*scale*0.9*(p.sx||1),_dh=80*scale*0.9*(p.sy||1);
      OBJDRAW.push({d:depthOf(p.gx,p.gy), im:_vsi, srcX:(_rf%12)*_fw, srcY:((_rf/12)|0)*_fh, srcW:_fw, srcH:_fh, x:pp[0]-_dw/2, y:(pp[1]-30*scale)-_dh, w:_dw, h:_dh});
      var _vgx=Math.round(p.gx),_vgy=Math.round(p.gy); if(_vgx>=0&&_vgy>=0&&_vgx<WORLD.W&&_vgy<WORLD.H) SOLID[_vgy*WORLD.W+_vgx]=1;
      p._ox=pp[0]-_dw/2; p._oy=(pp[1]-30*scale)-_dh; p._ow=_dw; p._oh=_dh; continue; } }
    var useBack=(k>=2)&&!!p.cvBack, pcv=useBack?p.cvBack:p.cv, pw0=useBack?p.wBack:p.w, ph0=useBack?p.hBack:p.h, pax0=useBack?p.axBack:p.ax;   // 180°/270° show the BACK sprite when the building provides one (else front)
    var pw,ph;
    if(p.road||isRoadAsset(p.file,p.kind,p.media)){ p.road=true;p.kind='road';normalizeRoadSize(p);p.flip=false;p.solid=false; var rfp=roadFootprint(p.gx,p.gy,p), rb=roadBiome(p.file,(WORLD.biome&&WORLD.biome[rfp.y0*WORLD.W+rfp.x0])||0), rpp=projOff(rfp.drawX,rfp.drawY), rl=standLift(rfp.drawX,rfp.drawY); for(var rdx=0;rdx<rfp.fw;rdx++)for(var rdy=0;rdy<rfp.fh;rdy++){ var rr=(rfp.y0+rdy)*WORLD.W+(rfp.x0+rdx); ROAD[rr]=1; } var rw=tw*rfp.fw,rh=tw*rfp.fh,rx=rpp[0]-rw/2,ry=rpp[1]-rh*ROAD_ANCHOR_Y-rl,dR=rfp.depth-0.0005; OBJDRAW.push({d:dR, cv:p.cv, x:rx, y:ry, w:rw, h:rh, flip:false}); p._ox=rx;p._oy=ry;p._ow=rw;p._oh=rh;p._depth=dR;p._foot=rfp; viewMinX=Math.min(viewMinX,rx); viewMinY=Math.min(viewMinY,ry); viewMaxX=Math.max(viewMaxX,rx+rw); viewMaxY=Math.max(viewMaxY,ry+rh); continue; }
    if(p.block){ var bn=Math.max(0.125,Math.min(4,Math.round(Math.max(p.sx||1,p.sy||1)*8)/8)); p._bn=bn; p.gx=Math.round(p.gx/bn)*bn; p.gy=Math.round(p.gy/bn)*bn; pw=tw*bn; ph=pw*((ph0||tw)/(pw0||tw)); }   // BLOCK cube: size snaps to EIGHTH-tile steps (0.125..4); position AUTO-SNAPS to the block's OWN size-grid → any-size blocks always tessellate/connect wherever dropped (no GRID matching needed; ideal for AI placement too)
    else { pw=(pw0||tw)*ASSET_SCALE*scale*(p.sx||1); ph=(ph0||tw)*ASSET_SCALE*scale*(p.sy||1); }   // props: size from the art's real pixels × ASSET_SCALE
    if(p.ramp){ var rgx=Math.round(p.gx), rgy=Math.round(p.gy); if(rgx>=0&&rgy>=0&&rgx<WORLD.W&&rgy<WORLD.H) ramps.push([rgx,rgy]); }   // stair/ramp/slope tile — its climb axis is resolved AFTER blocks are known (second pass below)
    else if(p.block){ var bn2=p._bn||1;   // a block SPANS [gx-0.5, gx-0.5+bn] in tile coords (it draws centred on gx+(bn-1)/2)
      if(bn2>=1){ var t0x=Math.floor(p.gx+1e-6), t0y=Math.floor(p.gy+1e-6), t1x=Math.ceil(p.gx+bn2-1-1e-6), t1y=Math.ceil(p.gy+bn2-1-1e-6);   // exact covered tiles (the old Math.round anchor put collision one tile OFF at fractional positions)
        for(var fgx=t0x;fgx<=t1x;fgx++)for(var fgy=t0y;fgy<=t1y;fgy++){ if(fgx>=0&&fgy>=0&&fgx<WORLD.W&&fgy<WORLD.H){ var ki=fgy*WORLD.W+fgx; BLOCKH[ki]=(BLOCKH[ki]||0)+bn2; BLOCKTOP[ki]=z+ph*0.52; } } }
      else SUBBLK.push({x0:p.gx-0.5, y0:p.gy-0.5, x1:p.gx-0.5+bn2, y1:p.gy-0.5+bn2, h:bn2, top:z+ph*0.52}); }   // SHRUNK (<1 tile) block: collision + stand-on-top lift use its TRUE sub-tile rect, not the whole tile
    else if(p.solid!==false){ fp=assetFootprint(p,pw,tw); for(var fdx=0;fdx<fp.fw;fdx++)for(var fdy=0;fdy<fp.fh;fdy++){ var fgx=fp.x0+fdx,fgy=fp.y0+fdy; if(fgx>=0&&fgy>=0&&fgx<WORLD.W&&fgy<WORLD.H) SOLID[fgy*WORLD.W+fgx]=1; } }   // collision = whole footprint tiles; large buildings are clamped inside the map instead of hanging off an edge tile
    if(p.block){ var bn3=p._bn||1; pp=projOff(p.gx+(bn3-1)/2, p.gy+(bn3-1)/2); }   // draw a block centred on its bn×bn footprint at its ACTUAL grid-snapped position — use the real (possibly fractional) gx/gy, NOT rounded, so shrunk blocks placed on a fine grid tessellate/connect
    else { fp=fp||assetFootprint(p,pw,tw); pp=fp.large?projOff(fp.drawX+(p.gx-Math.round(p.gx)),fp.drawY+(p.gy-Math.round(p.gy))):projOff(fp.drawX,fp.drawY); }   // large assets: collision stays whole-tile, but DRAW keeps the fine-grid (½/¼/⅛) fraction of gx/gy — otherwise buildings ignore the GRID setting
    var rax=(pax0>=0&&pax0<=1)?pax0:0.5;
    // Rotation-flip ONLY cube-blocks and directional wall pieces (they genuinely have per-side faces). A plain
    // billboard (building/tree/prop) must NOT mirror on odd turns: mirroring re-picks the pivot as (1-ax), and
    // since our `ax` is only an estimate of the true base-centre, that turns the tiny pivot error into a
    // horizontal shift of width×error — which is invisible when small but DRIFTS more the bigger the sprite, and
    // only on the 2 flipped angles. Keeping billboards un-mirrored holds the origin identical at every rotation.
    var eflip=(p.block||famOf(p.file))?((!!p.flip)!==((k&1)===1)):(!!p.flip), drawDepth=(fp&&fp.large)?fp.depth:depthOf(p.gx,p.gy), drawLift=(fp&&fp.large)?elevLift(fp.drawX,fp.drawY):elevLift(p.gx,p.gy);
    var pax=eflip?(1-rax):rax; var pxx=pp[0]-pw*pax, pyy=(pp[1]-30*scale)-ph-z-drawLift;
    var d0=drawDepth+z*0.0001;
    OBJDRAW.push({d:d0, cv:pcv, x:pxx, y:pyy, w:pw, h:ph, flip:eflip, block:!!p.block, mat:(p.block?blockMat(p):null)}); p._ox=pxx;p._oy=pyy;p._ow=pw;p._oh=ph;p._depth=d0;p._foot=fp;
    viewMinX=Math.min(viewMinX,pxx); viewMinY=Math.min(viewMinY,pyy); viewMaxX=Math.max(viewMaxX,pxx+pw); viewMaxY=Math.max(viewMaxY,pyy+ph);
    if(p._corner){ var oppax=(!eflip)?(1-rax):rax; OBJDRAW.push({d:d0+0.00002, cv:pcv, x:pp[0]-pw*oppax, y:pyy, w:pw, h:ph, flip:!eflip}); }   // corner: also draw the perpendicular face to close the notch
    stackZ[key]=z+ph*(p.block?0.52:0.45); }   // blocks raise by their true cube-wall height (0.52 of the sprite, measured) so stacks are flush with NO gaps; other props keep the gentle 45% stack
  worldMinX=Math.floor(viewMinX); worldMinY=Math.floor(viewMinY); worldW=Math.ceil(viewMaxX-viewMinX); worldH=Math.ceil(viewMaxY-viewMinY);
  // ── resolve each stair's climb axis (blocks/elevation are final now). A stair bridges its
  //    HIGHEST orthogonal neighbour (the platform) and the OPPOSITE tile (the low approach). It is
  //    passable ONLY along that line (front/back); its two sides are solid → no walking through it.
  var NB=[[1,0],[-1,0],[0,1],[0,-1]];
  for(var ri=0;ri<ramps.length;ri++){ var rgx=ramps[ri][0], rgy=ramps[ri][1], rii=rgy*WORLD.W+rgx, bestH=-1, bd=null;
    for(var ni=0;ni<4;ni++){ var ngx=rgx+NB[ni][0], ngy=rgy+NB[ni][1]; if(ngx<0||ngy<0||ngx>=WORLD.W||ngy>=WORLD.H)continue; var nh=standH(ngx,ngy); if(nh>bestH){ bestH=nh; bd=NB[ni]; } }
    if(!bd) bd=[1,0];
    var hgx=rgx+bd[0], hgy=rgy+bd[1], lgx=rgx-bd[0], lgy=rgy-bd[1];
    var hiLift=elevLift(hgx,hgy)+((BLOCKTOP[hgy*WORLD.W+hgx])||0), loLift=elevLift(lgx,lgy)+((BLOCKTOP[lgy*WORLD.W+lgx])||0);
    RAMP[rii]={ axis:(bd[0]!==0?'x':'y'), dir:(bd[0]||bd[1]), lgx:lgx,lgy:lgy, hgx:hgx,hgy:hgy, loLift:loLift, hiLift:hiLift }; }
  OBJDRAW.sort(function(a,b){return a.d-b.d;});
}

/* earth-layer slab edges, PIXEL-ART: pre-render a tiny strata texture ONCE (chunky bands + 1px dither
   seams + pebbles/rocks/root flecks), then SHEAR it onto each perimeter edge with NEAREST sampling.
   Reads as hand-pixeled cliff layers that match the tiles — not a smooth vector gradient. */
var EARTH_TEX=null, EARTH_TW=16, EARTH_TH=49;
function buildEarthTex(){
  var bands=[[0.00,0.05,'#4a6336'],[0.05,0.13,'#7a5c38'],[0.13,0.34,'#82592f'],[0.34,0.55,'#5f4124'],[0.55,0.78,'#6b5c50'],[0.78,1.00,'#4f463e']];
  function mk(shade,seed){ var c=document.createElement('canvas'); c.width=EARTH_TW; c.height=EARTH_TH; var x=c.getContext('2d'); x.imageSmoothingEnabled=false;
    var r=(seed>>>0)||1, rnd=function(){ r=(r*1664525+1013904223)>>>0; return r/4294967296; };
    var sh=function(hex){ var n=parseInt(hex.slice(1),16); return 'rgb('+Math.min(255,Math.round((n>>16)*shade))+','+Math.min(255,Math.round((n>>8&255)*shade))+','+Math.min(255,Math.round((n&255)*shade))+')'; };
    var b,px,py;
    for(b=0;b<bands.length;b++){ var y0=Math.round(bands[b][0]*EARTH_TH), y1=Math.round(bands[b][1]*EARTH_TH); x.fillStyle=sh(bands[b][2]); x.fillRect(0,y0,EARTH_TW,y1-y0);
      if(b<bands.length-1){ x.fillStyle=sh(bands[b+1][2]); for(px=0;px<EARTH_TW;px++) if(((px+y1)&1)===0) x.fillRect(px,y1-1,1,1); } }   // 1px dithered seam between bands
    for(b=0;b<5;b++){ py=Math.round(rnd()*EARTH_TH); x.fillStyle=sh('#33241a'); for(px=0;px<EARTH_TW;px++) if(rnd()<0.6) x.fillRect(px,py,1,1); }   // sedimentary striations
    for(b=0;b<16;b++){ px=Math.round(rnd()*(EARTH_TW-1)); py=Math.round(rnd()*(EARTH_TH-1)); var s=1+(rnd()<0.28?1:0);
      var col=py>EARTH_TH*0.55?(rnd()<0.5?'#7d776c':'#3f3933'):(py<EARTH_TH*0.12?'#2f2018':(rnd()<0.5?'#946d41':'#5a3d22'));
      x.fillStyle=sh(col); x.fillRect(px,py,s,s); }   // pebbles · rock chunks (low) · root flecks (top)
    x.fillStyle=sh('#2c3d20'); x.fillRect(0,0,EARTH_TW,1);   // grass overhang line
    return c; }
  EARTH_TEX={ sw:[mk(1.0,11),mk(1.0,23),mk(1.0,37)], se:[mk(0.78,52),mk(0.78,64),mk(0.78,79)] };   // sw=lit, se=shaded; 3 seed variants each
}
// Shear the pre-rendered strata texture onto one perimeter edge (x1,y1→x2,y2 = diamond lower edge),
// extruded straight down by D. NEAREST sampling keeps it crisply pixelated like the tiles.
function drawEarthFace(tex,x1,y1,x2,y2,D){ if(!tex)return; ctx.save(); ctx.imageSmoothingEnabled=false; ctx.setTransform((x2-x1)/EARTH_TW,(y2-y1)/EARTH_TW,0,D/EARTH_TH,x1,y1); ctx.drawImage(tex,0,0); ctx.restore(); }
/* Flood-fill each connected water body and return its tile count per tile index. Lets the shore scale
   with size: small ponds get grassy banks, big lakes (≥60 tiles) get a full sand-tile beach ring. */
function computeWaterSizes(){ if(!WORLD||!WORLD.tiles)return null; var W2=WORLD.W,H2=WORLD.H,n=W2*H2,t=WORLD.tiles,sz=new Int32Array(n),seen=new Uint8Array(n),i;
  for(i=0;i<n;i++){ if(t[i]===W&&!seen[i]){ var st=[i],comp=[]; seen[i]=1;
      while(st.length){ var c=st.pop(); comp.push(c); var x=c%W2,y=(c/W2)|0, nb=[[x-1,y],[x+1,y],[x,y-1],[x,y+1]];
        for(var d=0;d<4;d++){ var nx=nb[d][0],ny=nb[d][1]; if(nx<0||ny<0||nx>=W2||ny>=H2)continue; var nc=ny*W2+nx; if(t[nc]===W&&!seen[nc]){seen[nc]=1;st.push(nc);} } }
      for(var j=0;j<comp.length;j++) sz[comp[j]]=comp.length; } }
  return sz; }
/* Tile the ripple texture from a given (scrolling) origin — one animated water layer. */
function tileWater(wt, ox, oy, ts, dx, dhw, tvy, dy){ var wx0=ox+Math.floor((dx-dhw-ox)/ts)*ts, wy0=oy+Math.floor((tvy-oy)/ts)*ts;
  for(var wyy=wy0; wyy<dy+2; wyy+=ts) for(var wxx=wx0; wxx<dx+dhw+2; wxx+=ts) ctx.drawImage(wt, wxx, wyy, ts, ts); }
/* Occasionally spawn a fish that arcs out of a VISIBLE water tile, and retire finished ones. */
function updateFish(dt){ if(!hasWater||MODE!=='iso'){ if(FISH.length)FISH.length=0; return; }
  if(AQ_T>nextFishT){ nextFishT=AQ_T+2.5+Math.random()*6; var off=blitOffset(), vis=[];
    for(var i=0;i<CELLS.length;i++){ var c=CELLS[i]; if(c.k!==W)continue; var sx=off.x+c.ix, sy=off.y+c.iy; if(sx>0&&sx<cv.width&&sy>0&&sy<cv.height) vis.push(c); }
    if(vis.length){ var wc=vis[(Math.random()*vis.length)|0]; FISH.push({cell:wc, t0:AQ_T, dur:1.0+Math.random()*0.6, peak:26+Math.random()*26, dir:(Math.random()<0.5?-1:1)}); } }
  for(var f=FISH.length-1;f>=0;f--){ if(AQ_T-FISH[f].t0>FISH[f].dur) FISH.splice(f,1); } }
/* Draw active fish jumps: a parabolic arc out of the water, oriented along its velocity, with a splash
   ring on exit and re-entry. Purely decorative — drawn over the water surface. */
function drawFish(off){ if(!FISH.length)return;
  for(var i=0;i<FISH.length;i++){ var fi=FISH[i], c=fi.cell; if(!c)continue; var p=(AQ_T-fi.t0)/fi.dur; if(p<0||p>1)continue;
    var wx=off.x+c.ix, wy=off.y+c.iy-c.sprite*0.72;                 // water-surface point of this tile
    var arc=fi.peak*scale*4*p*(1-p), driftPx=fi.dir*c.tw*0.5*(p-0.5);   // parabola up-and-down + slight travel across
    var fx=wx+driftPx, fy=wy-arc, vyv=-fi.peak*scale*4*(1-2*p), vxv=fi.dir*c.tw*0.5, ang=Math.atan2(vyv,vxv);
    if(p<0.16||p>0.84){ var sp=(p<0.16?p/0.16:(1-p)/0.16); ctx.strokeStyle='rgba(224,246,255,'+(0.55*(1-sp))+')'; ctx.lineWidth=2*scale; ctx.beginPath(); ctx.ellipse(wx,wy,(4+sp*12)*scale,(2+sp*6)*scale,0,0,7); ctx.stroke(); }
    var sf=scale*(0.85+0.3*Math.sin(p*Math.PI));
    ctx.save(); ctx.translate(fx,fy); ctx.rotate(ang);
    ctx.fillStyle='#7fa8c4'; ctx.beginPath(); ctx.ellipse(0,0,11*sf,4.6*sf,0,0,7); ctx.fill();                          // body
    ctx.beginPath(); ctx.moveTo(-9*sf,0); ctx.lineTo(-16*sf,-5*sf); ctx.lineTo(-16*sf,5*sf); ctx.closePath(); ctx.fill(); // tail
    ctx.fillStyle='#c3dbe9'; ctx.beginPath(); ctx.ellipse(2*sf,1*sf,5*sf,2*sf,0,0,7); ctx.fill();                        // belly sheen
    ctx.fillStyle='#12303f'; ctx.beginPath(); ctx.arc(7*sf,-1*sf,1.4*sf,0,7); ctx.fill();                               // eye
    ctx.restore(); } }

/* ── frame: blit static, draw characters (depth-sorted, animated) on top ──── */
function charScreen(ch){ var off=blitOffset(); var p=projOff(ch.gx,ch.gy); return {x:off.x+p[0], y:off.y+p[1]}; }
function blitOffset(){ return { x: panX+(cv.width-worldW)/2-worldMinX, y: panY+(cv.height-worldH)/2-worldMinY }; }
function followControlledCamera(dt){
  var f=(DRIVE&&DRIVE.car)?DRIVE.car:controlled;
  if(!f||MODE!=='iso'||!WORLD)return false;
  var p=projOff(f.gx,f.gy), tx=cv.width/2-p[0]-(cv.width-worldW)/2+worldMinX, ty=cv.height*0.54-p[1]-(cv.height-worldH)/2+worldMinY;
  autoFit=false; var a=dt>=1?1:Math.min(1,dt*CAM_FOLLOW); panX+=(tx-panX)*a; panY+=(ty-panY)*a; return Math.abs(tx-panX)>0.4||Math.abs(ty-panY)>0.4;
}
/* A block's TOP material as a small square, cropped from the centre of its top diamond via drawImage
   (no getImageData → works in the sandboxed iframe). Cached on the object. */
function blockMat(p){ if(p._mat!==undefined) return p._mat; var im=p.cv, w=(im&&(im.width||im.naturalWidth))||0, h=(im&&(im.height||im.naturalHeight))||0;
  if(!w||!h) return (p._mat=null);
  var s=Math.max(4,Math.round(w*0.30)), sx=Math.round(w/2-s/2), sy=Math.round(h*0.14);   // centre of the top-face diamond
  var c=document.createElement('canvas'); c.width=s; c.height=s; var x=c.getContext('2d'); x.imageSmoothingEnabled=false;
  try{ x.drawImage(im, sx,sy,s,s, 0,0,s,s); }catch(e){ return (p._mat=null); } return (p._mat=c); }
/* Shear a block's top material onto one side-face parallelogram [A, B, B+down, A+down] and shade it,
   so a block shows its own material on ALL faces (not plain brown). Same trick as the terrain slab. */
function drawBlockFace(mat, ax,ay, bx,by, wallH, dark){ var ux=bx-ax, uy=by-ay, mw=mat.width, mh=mat.height;
  ctx.save(); ctx.imageSmoothingEnabled=false; ctx.setTransform(ux/mw, uy/mw, 0, wallH/mh, ax, ay);
  ctx.drawImage(mat, 0,0, mw, mh); ctx.fillStyle='rgba(0,0,0,'+dark+')'; ctx.fillRect(0,0,mw,mh); ctx.restore(); }
/* Build a water tile's diamond path, ROUNDING only the convex corners that face land on both sides
   (exT/exR/exB/exL). Water-to-water edges/corners stay sharp so the body stays one connected shape;
   the exposed shore corners become smooth curves instead of hard angles. */
function waterDiamond(dx,tvy,dq,dhw, exT,exR,exB,exL, sc){ var rr=0.4, cx=dx, cy=tvy+dq; sc=sc||1;
    var V=[[dx,tvy],[dx+dhw,tvy+dq],[dx,tvy+2*dq],[dx-dhw,tvy+dq]], EX=[exT,exR,exB,exL];
  if(sc!==1){ for(var j=0;j<4;j++){ V[j]=[cx+(V[j][0]-cx)*sc, cy+(V[j][1]-cy)*sc]; } }   // sc<1 shrinks toward the tile centre → used to inset the bright ripple so it doesn't bleed onto the shore
  ctx.beginPath();
  for(var i=0;i<4;i++){ var c=V[i], p=V[(i+3)%4], q=V[(i+1)%4];
    if(EX[i]){ var ax=c[0]+(p[0]-c[0])*rr, ay=c[1]+(p[1]-c[1])*rr, bx=c[0]+(q[0]-c[0])*rr, by=c[1]+(q[1]-c[1])*rr;
      if(i===0) ctx.moveTo(ax,ay); else ctx.lineTo(ax,ay); ctx.quadraticCurveTo(c[0],c[1], bx,by); }
    else { if(i===0) ctx.moveTo(c[0],c[1]); else ctx.lineTo(c[0],c[1]); } }
  ctx.closePath(); }
function frame(){
  if(MODE==='interior'){ if(!R3) interiorFrame(); return; }   // inside a building → 2D room (or the 3D room via Babylon), not the iso world
  ctx.imageSmoothingEnabled=false; ctx.clearRect(0,0,cv.width,cv.height);
  if(!WORLD){ctx.fillStyle='#9be29f';ctx.font="20px 'VT323',monospace";ctx.fillText('loading…',24,40);return;}
  var off=blitOffset();
  // flat terrain drawn straight to the visible canvas, culled to the viewport (no oversized offscreen canvas → no black gaps on big maps, and only ~visible tiles cost anything)
  // BASELINE FILL PASS: each cell gets a ground-coloured 2:1 diamond first (these tile seamlessly), then
  // the tile sprite on top. So even a missing/unloaded/transparent tile reads as ground, never black.
  var BASECOL={ temperate:{0:'#4a8b3a',1:'#2f6e34',2:'#2eb5f6',3:'#8d8a82'},
                snow:{0:'#dfe9f2',1:'#c3d4e0',2:'#39b6e3',3:'#aebcc6'},
                desert:{0:'#d8b170',1:'#b98a45',2:'#1db0a2',3:'#b79a68'},
                volcanic:{0:'#7a3b2e',1:'#5a2a20',2:'#2eb5f6',3:'#6b5048'} };   // baseline fill per biome (water=bright ripple median so a merged body reads seamless under the surface texture)
  for(var ti=0;ti<CELLS.length;ti++){ var cc=CELLS[ti]; var dx=off.x+cc.ix, dy=off.y+cc.iy; if(dx+cc.tw/2<0||dx-cc.tw/2>cv.width||dy<0||dy-cc.sprite>cv.height)continue;
    var tvy=dy-cc.sprite, dq=cc.sprite*0.28, dhw=cc.tw/2;   // ground diamond ≈ the (top-aligned) tile top-face, so the baseline tiles seamlessly under everything
    var bcol=BASECOL[biomeKey(cc.bm)]||BASECOL.temperate;   // this tile's biome baseline palette
    if(cc.se||cc.sw){ var eD=cc.step*SLAB_DEPTH, ev=cc.seed%3;   // earth-layer slab: shear the pixel strata texture onto the perimeter edges before laying the surface tile on top
      if(cc.sw) drawEarthFace(EARTH_TEX&&EARTH_TEX.sw[ev], dx-dhw,tvy+dq, dx,tvy+2*dq, eD);    // front-left face (lit)
      if(cc.se) drawEarthFace(EARTH_TEX&&EARTH_TEX.se[ev], dx+dhw,tvy+dq, dx,tvy+2*dq, eD); }  // front-right face (shaded)
    if(cc.k===2){   // WATER: tile a SEAMLESS ripple surface aligned to a shared world origin so touching water forms ONE continuous body; the tile's REAL pixel rim is clipped back only on LAND-facing edges
      var _wua=(TIMG[biomeKey(cc.bm)]||TIMG.temperate).grass, _wu=_wua&&_wua[0];   // GROUND under the water (full diamond) → rounded corners/gaps show biome ground (never black) and the pool sits WITHIN the land instead of bleeding onto the neighbour banks
      ctx.fillStyle=bcol[0]||'#4a8b3a'; ctx.beginPath(); ctx.moveTo(dx,tvy); ctx.lineTo(dx+dhw,tvy+dq); ctx.lineTo(dx,tvy+2*dq); ctx.lineTo(dx-dhw,tvy+dq); ctx.closePath(); ctx.fill();
      if(_wu&&_wu.complete) ctx.drawImage(_wu, dx-cc.tw/2, dy-cc.sprite, cc.tw, cc.sprite);
      var exT=cc.bNW&&cc.bNE, exR=cc.bNE&&cc.bSE, exB=cc.bSE&&cc.bSW, exL=cc.bSW&&cc.bNW;   // a corner rounds only when BOTH its edges face land (convex shore corner); water-to-water stays sharp/connected
      ctx.fillStyle=bcol[2]||'#2eb5f6'; waterDiamond(dx,tvy,dq,dhw,exT,exR,exB,exL); ctx.fill();   // bright ripple-median baseline (rounded outline)
      var wt=waterTex(cc.bm);
      if(wt&&wt.complete){
        ctx.save(); waterDiamond(dx,tvy,dq,dhw,exT,exR,exB,exL); ctx.clip();   // seamless ripple fills the whole (rounded) water shape — full diamond, so touching water tiles stay one continuous surface
        var ts=Math.max(6,(wt.naturalWidth||128)*scale*WATER_TEX_SCALE), wox=off.x+worldOX, woy=off.y+worldOY;   // world-aligned tiling ⇒ neighbouring diamonds continue the same ripple (no per-tile seam)
        tileWater(wt, wox+(AQ_T*ts*0.05)%ts, woy+Math.sin(AQ_T*0.6)*ts*0.05, ts, dx,dhw,tvy,dy);   // ANIMATED ripple layer 1: slow drift + gentle sway
        ctx.globalAlpha=0.4; tileWater(wt, wox-(AQ_T*ts*0.033)%ts, woy+(AQ_T*ts*0.022)%ts, ts, dx,dhw,tvy,dy); ctx.globalAlpha=1;   // layer 2 drifts the opposite way → shimmering ripples
        ctx.restore();
      } else if(waterFill[biomeKey(cc.bm)]){ ctx.drawImage(waterFill[biomeKey(cc.bm)], dx-cc.tw/2, dy-cc.sprite, cc.tw, cc.sprite); }   // fallback: old per-tile bankless fill
      // NO partial shore band on the water tile (those left sharp triangles). The beach, when the body is big
      // enough, is a FULL sand tile on the surrounding LAND cells (see the beach branch below) — grass otherwise.
    } else {
      ctx.fillStyle=bcol[cc.k]||'#4a8b3a'; ctx.beginPath(); ctx.moveTo(dx,tvy); ctx.lineTo(dx+dhw,tvy+dq); ctx.lineTo(dx,tvy+2*dq); ctx.lineTo(dx-dhw,tvy+dq); ctx.closePath(); ctx.fill();
      var _sand=cc.beach&&TIMG.desert&&TIMG.desert.grass&&TIMG.desert.grass[0];   // BEACH: a full sand tile (desert sand) on land bordering a big water body
      if(_sand&&_sand.complete){ ctx.drawImage(_sand, dx-cc.tw/2, dy-cc.sprite, cc.tw, cc.sprite); }
      else { var _uarr=(TIMG[biomeKey(cc.bm)]||TIMG.temperate).grass, _ut=_uarr&&_uarr[0];   // UNDERLAYER = biome grass so gaps read as real ground (never black); then the cell's own tile on top
        if(_ut&&_ut.complete) ctx.drawImage(_ut, dx-cc.tw/2, dy-cc.sprite, cc.tw, cc.sprite);
        if(cc.tile&&cc.tile.complete) ctx.drawImage(cc.tile, dx-cc.tw/2, dy-cc.sprite, cc.tw, cc.sprite); }
    } }
  // merge static objects (trees/props) with characters, depth-sorted, drawn over the terrain
  var list=OBJDRAW.slice();
  for(var ci=0;ci<CHARS.length;ci++){ var c=CHARS[ci]; if(c._riding)continue; var p=projOff(c.gx,c.gy); var crz=(c.rz!=null?c.rz:standLift(c.gx,c.gy)); list.push({d:depthOf(c.gx,c.gy)+0.001, ch:c, px:off.x+p[0], py:off.y+p[1]-crz-(c.jz||0)}); }
  if(DRIVE&&DRIVE.car){ var _dc=DRIVE.car, _dsi=carSheetImg(_dc);   // driven vehicle, live + depth-sorted: directional SHEET → same facing/animation path as a character; single image → left/right flip
    if(isSheetArt(_dsi)){ var _dp=projOff(_dc.gx,_dc.gy); list.push({d:depthOf(_dc.gx,_dc.gy)+0.0013, ch:{img:_dsi, facing:_dc.facing||'down', state:_dc._moving?'walk':'idle', frame:_dc._frame||0, sx:_dc.sx||1, sy:_dc.sy||1, flip:false}, px:off.x+_dp[0], py:off.y+_dp[1]-standLift(_dc.gx,_dc.gy)}); }
    else if(_dc.cv) list.push(carDrawItem(_dc)); }
  for(var ra in REMOTE){ var re=REMOTE[ra]; if(re.place&&re.place!=='map') continue;   // other online players walking the map (interior players are drawn in interiorFrame instead)
    re.x+=((re.tx==null?re.x:re.tx)-re.x)*0.25; re.y+=((re.ty==null?re.y:re.ty)-re.y)*0.25; if(re.state==='walk')re.frame+=0.28;   // smooth toward the latest beacon
    var rimg=re.sheet?getImg(re.sheet):(droidImg&&droidImg.librarian), rp=projOff(re.x,re.y);
    list.push({ d:depthOf(re.x,re.y)+0.0009, remote:true, ch:{img:rimg, gx:re.x, gy:re.y, facing:re.facing, state:re.state, frame:re.frame, label:(re.name||('#'+String(ra).slice(0,4))), sx:1, sy:1, flip:false}, px:off.x+rp[0], py:off.y+rp[1] }); }
  list.sort(function(a,b){return a.d-b.d;});
  for(var i=0;i<list.length;i++){ var it=list[i];
    var _L,_T,_R,_B;   // viewport cull (so big worlds only pay for what's on screen)
    if(it.ch){ var _w=70*scale*(it.ch.sx||1); _L=it.px-_w;_R=it.px+_w;_T=it.py-150*scale;_B=it.py+12; }
    else if(it.terr){ _L=off.x+it.ix-it.tw;_R=off.x+it.ix+it.tw;_T=off.y+it.iy-it.lift-it.sprite;_B=off.y+it.iy+it.sprite; }
    else { _L=off.x+it.x;_R=off.x+it.x+it.w;_T=off.y+it.y;_B=off.y+it.y+it.h; }
    if(_R<0||_L>cv.width||_B<0||_T>cv.height) continue;
    if(it.ch){ var ch=it.ch, px=it.px, py=it.py, dw=64*scale*0.9*(ch.sx||1), dh=80*scale*0.9*(ch.sy||1);
      ch._sx=px; ch._sy=py; ch._w=dw; ch._h=dh;
      var sheet=ch.img; if(!sheet||!sheet.complete) continue;
      if(it.remote) ctx.globalAlpha=0.82;   // remote players render slightly translucent so you can tell who's another viewer
      var rng=ANIMS[ch.state==='work'?'work':ch.facing]||ANIMS.down;
      var fr=(ch.state==='walk'||ch.state==='work') ? (rng[0] + (Math.floor(ch.frame) % (rng[1]-rng[0]+1))) : (REST[ch.facing]||0);
      var fw=(sheet.naturalWidth/12)|0, fh=(sheet.naturalHeight/5)|0, sxx=(fr%12)*fw, syy=((fr/12)|0)*fh;   // frame size derived from the sheet (12×5 layout) → any resolution sheet works without code edits
      if(controlled===ch){ ctx.strokeStyle='rgba(241,217,126,.85)';ctx.lineWidth=2;ctx.beginPath();ctx.ellipse(px,py-2,dw*0.34,dh*0.12,0,0,7);ctx.stroke(); }
      if(ch.flip){ ctx.save(); ctx.translate(px+dw/2, py-dh-30*scale); ctx.scale(-1,1); ctx.drawImage(sheet, sxx,syy,fw,fh, 0,0, dw, dh); ctx.restore(); } else { ctx.drawImage(sheet, sxx,syy,fw,fh, px-dw/2, py-dh-30*scale, dw, dh); }
      if(ch.label){ ctx.font=(11*scale|0)+"px 'VT323',monospace";ctx.fillStyle='#ece0c0';ctx.textAlign='center';ctx.lineWidth=3;ctx.strokeStyle='rgba(0,0,0,.7)';ctx.strokeText(ch.label,px,py-2);ctx.fillText(ch.label,px,py-2); }
      if(it.remote) ctx.globalAlpha=1;
    } else if(it.terr){ var bx=off.x+it.ix, by=off.y+it.iy, lf=it.lift, ehh=it.hh, ehw=it.hw;   // raised terrain cube: dirt cliff (two faces) + the tile lifted onto it
      ctx.fillStyle='#6a4a30'; ctx.beginPath(); ctx.moveTo(bx-ehw,by-lf-ehh); ctx.lineTo(bx,by-lf); ctx.lineTo(bx,by); ctx.lineTo(bx-ehw,by-ehh); ctx.closePath(); ctx.fill();
      ctx.fillStyle='#4e3420'; ctx.beginPath(); ctx.moveTo(bx,by-lf); ctx.lineTo(bx+ehw,by-lf-ehh); ctx.lineTo(bx+ehw,by-ehh); ctx.lineTo(bx,by); ctx.closePath(); ctx.fill();
      if(it.tile&&it.tile.complete) ctx.drawImage(it.tile, bx-it.tw/2, by-lf-it.sprite, it.tw, it.sprite);
    } else { var _im=it.im||it.cv, _sc=(it.srcW>0);
      if(it.flip){ ctx.save(); ctx.translate(off.x+it.x+it.w, off.y+it.y); ctx.scale(-1,1); if(_sc)ctx.drawImage(_im, it.srcX,it.srcY,it.srcW,it.srcH, 0,0, it.w, it.h); else ctx.drawImage(_im, 0,0, it.w, it.h); ctx.restore(); }
      else { if(_sc)ctx.drawImage(_im, it.srcX,it.srcY,it.srcW,it.srcH, off.x+it.x, off.y+it.y, it.w, it.h); else ctx.drawImage(_im, off.x+it.x, off.y+it.y, it.w, it.h); }
      if(it.block&&it.mat){ var bx=off.x+it.x, by=off.y+it.y, bw=it.w, bh=it.h, tv=0.235*bh, db=0.47*bh, wall=bh-db;   // paint the two visible SIDE faces with the block's own top material (sheared + shaded), covering the plain brown → block is its material on all sides
        drawBlockFace(it.mat, bx, by+tv, bx+bw/2, by+db, wall, 0.26);          // front-left face (lit)
        drawBlockFace(it.mat, bx+bw/2, by+db, bx+bw, by+tv, wall, 0.46); } }   // front-right face (shaded)
  }
  drawFish(off);   // fish jumping out of the water, over the surface
  if(MSEL.length>1){ ctx.strokeStyle='rgba(74,216,255,.85)'; ctx.lineWidth=2; for(var msi=0;msi<MSEL.length;msi++){ var msp=MSEL[msi]; if(msp._ox!=null) ctx.strokeRect(off.x+msp._ox, off.y+msp._oy, msp._ow, msp._oh); } }   // multi-selection highlight
  if(MARQ){ var qx=Math.min(MARQ.x0,MARQ.x1), qy=Math.min(MARQ.y0,MARQ.y1), qw=Math.abs(MARQ.x1-MARQ.x0), qh=Math.abs(MARQ.y1-MARQ.y0);   // live SHIFT+drag marquee (gold = fill, cyan = select)
    ctx.fillStyle=MARQ.fill?'rgba(241,217,126,.10)':'rgba(74,216,255,.10)'; ctx.fillRect(off.x+qx,off.y+qy,qw,qh);
    ctx.strokeStyle=MARQ.fill?'rgba(241,217,126,.95)':'rgba(74,216,255,.95)'; ctx.lineWidth=1.5; ctx.setLineDash([6,4]); ctx.strokeRect(off.x+qx,off.y+qy,qw,qh); ctx.setLineDash([]); }
  if(selected){ var r=null; if(selected.type==='prop'){ var sp=selected.item; if(sp._ow!=null) r={x:off.x+sp._ox,y:off.y+sp._oy,w:sp._ow,h:sp._oh}; } else { var s2=selected.item; if(s2._sx!=null) r={x:s2._sx-s2._w/2,y:s2._sy-s2._h-30*scale,w:s2._w,h:s2._h}; }
    if(r){ ctx.strokeStyle='rgba(155,226,159,.95)';ctx.setLineDash([6,4]);ctx.lineWidth=2;ctx.strokeRect(r.x,r.y,r.w,r.h);ctx.setLineDash([]); } }
  for(var qs=0;qs<CHARS.length;qs++){ var qc=CHARS[qs]; if(!(qc._teamPick||qc.teamName)||qc._sx==null)continue; ctx.strokeStyle=qc._teamPick?'rgba(74,216,255,.95)':'rgba(241,217,126,.75)'; ctx.lineWidth=2; ctx.beginPath(); ctx.ellipse(qc._sx,qc._sy-2,qc._w*0.42,qc._h*0.14,0,0,7); ctx.stroke(); }
}

/* ── animation loop (runs only while something is active) ──────────────────── */
function active(){ if(controlled && (keys.w||keys.a||keys.s||keys.d||keys.up||keys.down||keys.left||keys.right)) return true; for(var i=0;i<CHARS.length;i++) if(CHARS[i].tgt||CHARS[i].state==='work') return true; return false; }
function requestFrame(){ if(!loopOn){ loopOn=true; lastT=performance.now(); requestAnimationFrame(loop); } }
function tileSolid(gx,gy){ var rx=Math.round(gx),ry=Math.round(gy); if(rx<0||ry<0||rx>=WORLD.W||ry>=WORLD.H)return true; if(WORLD.tiles[ry*WORLD.W+rx]===W)return true; if(SOLID[ry*WORLD.W+rx])return true; return false; }   // placed assets are collidable (walls block movement)
function canStep(fx,fy,tx,ty,jumping){ var rx=Math.round(tx),ry=Math.round(ty); if(rx<0||ry<0||rx>=WORLD.W||ry>=WORLD.H)return false; if(WORLD.tiles[ry*WORLD.W+rx]===W)return false; if(SOLID[ry*WORLD.W+rx])return false;
  var fx2=Math.round(fx),fy2=Math.round(fy), fi=fy2*WORLD.W+fx2, ti=ry*WORLD.W+rx, tr=RAMP[ti], fr=RAMP[fi], same=(fx2===rx&&fy2===ry);
  if(tr&&!same&&!((fx2===tr.lgx&&fy2===tr.lgy)||(fx2===tr.hgx&&fy2===tr.hgy))) return false;   // enter a stair only from its front (low) or back (high) — its sides are solid
  if(fr&&!same&&!((rx===fr.lgx&&ry===fr.lgy)||(rx===fr.hgx&&ry===fr.hgy))) return false;       // leave a stair only to its front/back
  var climb=(jumping||tr||fr)?1:0.26; return ((standH(tx,ty)+subBlockH(tx,ty))-(standH(fx,fy)+subBlockH(fx,fy))) <= climb; }   // level = terrain + blocks + sub-tile blocks at the EXACT point; walking steps up ≤¼ (slabs are steps), stair/jump climbs 1; down/across free
function subBlockH(x,y){ var h=0; for(var i=0;i<SUBBLK.length;i++){ var b=SUBBLK[i]; if(x>=b.x0&&x<b.x1&&y>=b.y0&&y<b.y1) h+=b.h; } return h; }   // stacked shrunk blocks at a point sum up
function terrainSpeed(gx,gy){ var rx=Math.round(gx),ry=Math.round(gy); if(!WORLD||!WORLD.tiles||rx<0||ry<0||rx>=WORLD.W||ry>=WORLD.H)return OFFROAD_SPEED; var i=ry*WORLD.W+rx; if(ROAD&&ROAD[i])return STREET_ROAD_SPEED; return WORLD.tiles[i]===R?STONE_ROAD_SPEED:OFFROAD_SPEED; }
function applyTeamFollow(){
  if(!TEAM||!TEAM.members||TEAM.members.length<2)return false;
  TEAM.members=TEAM.members.filter(function(c){return CHARS.indexOf(c)>=0;}); if(TEAM.members.length<2){ for(var ci=0;ci<CHARS.length;ci++) CHARS[ci].teamName=null; TEAM=null;updateTeamButton();return false;}
  var leader=(controlled&&TEAM.members.indexOf(controlled)>=0)?controlled:TEAM.members[0]; if(TEAM.members[0]!==leader){TEAM.members=[leader].concat(TEAM.members.filter(function(c){return c!==leader;}));}
  var changed=false;
  for(var i=1;i<TEAM.members.length;i++){ var lead=TEAM.members[i-1], ch=TEAM.members[i], dx=lead.gx-ch.gx, dy=lead.gy-ch.gy, dist=Math.hypot(dx,dy);
    if(dist>TEAM_GAP+0.22){ ch.tgt={gx:lead.gx-(dx/dist)*TEAM_GAP, gy:lead.gy-(dy/dist)*TEAM_GAP, team:true}; ch._teamFollow=true; ch.state='walk'; changed=true; }
    else if(ch._teamFollow&&dist<=TEAM_GAP){ ch._teamFollow=false; if(ch.tgt&&ch.tgt.team)ch.tgt=null; if(ch.state==='walk'){ ch.state='idle'; ch.frame=0; } changed=true; } }
  return changed;
}
function loop(now){ var dt=Math.min(0.05,(now-lastT)/1000); lastT=now;
  if(MODE==='interior'){ if(!R3){ interiorTick(dt); interiorFrame(); } requestAnimationFrame(loop); return; }   // 2.5D room (R3) renders via Babylon's own loop; else the 2D side-scroll owns the loop
  var moving=false;
  AQ_T+=dt; updateFish(dt);   // advance water animation clock + fish
  // user-controlled movement + jump (driving a vehicle takes over the controls)
  if(DRIVE&&DRIVE.car){ if(driveCar(dt)) moving=true; }
  else if(controlled){
    if((controlled.jvel||0)!==0 || (controlled.jz||0)>0){ controlled.jz=(controlled.jz||0)+controlled.jvel*dt; controlled.jvel-=1100*scale*dt; if(controlled.jz<=0){controlled.jz=0;controlled.jvel=0;} moving=true; }   // jump arc under gravity
    var jmp=(controlled.jz||0)>0;
    var vx=(keys.d||keys.right?1:0)-(keys.a||keys.left?1:0), vy=(keys.s||keys.down?1:0)-(keys.w||keys.up?1:0);
    if(vx||vy){ var len=Math.hypot(vx,vy), spPx=WALK_PX_PER_SEC*terrainSpeed(controlled.gx,controlled.gy)*dt; var s=tileToScreen(controlled.gx,controlled.gy);
      var t=screenToTile(s[0]+(vx/len)*spPx, s[1]+(vy/len)*spPx);
      var nx=Math.max(0,Math.min(WORLD.W-1,t[0])), ny=Math.max(0,Math.min(WORLD.H-1,t[1]));
      if(!canStep(controlled.gx,controlled.gy,nx,ny,jmp)){ if(canStep(controlled.gx,controlled.gy,nx,controlled.gy,jmp)){ny=controlled.gy;} else if(canStep(controlled.gx,controlled.gy,controlled.gx,ny,jmp)){nx=controlled.gx;} else {nx=controlled.gx;ny=controlled.gy;} }   // blocked by cliffs/walls/water → slide along the free axis
      controlled.gx=nx;controlled.gy=ny;
      controlled.facing=Math.abs(vx)>Math.abs(vy)?(vx<0?'left':'right'):(vy<0?'up':'down'); controlled.state='walk'; controlled.frame+=WALK_ANIM_FPS*dt; moving=true; controlled.tgt=null;
    } else if(controlled.state==='walk'){ controlled.state='idle'; controlled.frame=0; savePlacements(); } }
  if(applyTeamFollow()) moving=true;
  // AI-driven movement (resident_goto)
  for(var i=0;i<CHARS.length;i++){ var ch=CHARS[i]; if(ch===controlled||!ch.tgt)continue;
    var ddx=ch.tgt.gx-ch.gx, ddy=ch.tgt.gy-ch.gy, dist=Math.hypot(ddx,ddy);
    if(dist<(ch._teamFollow?0.025:0.12)){ ch.gx=ch.tgt.gx;ch.gy=ch.tgt.gy;ch.tgt=null;ch._teamFollow=false;ch.state='idle';ch.frame=0;savePlacements(); }
    else { var step=Math.min(dist,TARGET_TILES_PER_SEC*terrainSpeed(ch.gx,ch.gy)*dt), ogx=ch.gx, ogy=ch.gy; var ngx=ch.gx+ddx/dist*step, ngy=ch.gy+ddy/dist*step;
      if(!canStep(ch.gx,ch.gy,ngx,ngy,false)){ ch.tgt=null; ch._teamFollow=false; ch.state='idle'; } else { ch.gx=ngx;ch.gy=ngy; var s0=tileToScreen(ch.gx,ch.gy),s1=tileToScreen(ch.tgt?ch.tgt.gx:ngx,ch.tgt?ch.tgt.gy:ngy); var sdx=s1[0]-s0[0],sdy=s1[1]-s0[1]; ch.facing=Math.abs(sdx)>Math.abs(sdy)?(sdx<0?'left':'right'):(sdy<0?'up':'down'); ch.state='walk'; ch.frame+=(ch._teamFollow?FOLLOW_ANIM_FPS:(WALK_ANIM_FPS+1.5))*dt; moving=moving||Math.hypot(ch.gx-ogx,ch.gy-ogy)>0.001; } } }
  // work-loop animation for busy residents
  for(var j=0;j<CHARS.length;j++){ if(CHARS[j].state==='work'){ CHARS[j].frame+=10*dt; moving=true; } }
  // smooth elevation glide so walking up/down terraces doesn't pop
  for(var z=0;z<CHARS.length;z++){ var cz=CHARS[z], tl=standLift(cz.gx,cz.gy); if(cz.rz==null){cz.rz=tl;} else if(Math.abs(tl-cz.rz)>0.4){ cz.rz+=(tl-cz.rz)*Math.min(1,12*dt); moving=true; } else { cz.rz=tl; } }
  if(controlled&&(moving||keys.w||keys.a||keys.s||keys.d||keys.up||keys.down||keys.left||keys.right)) moving=followControlledCamera(dt)||moving;
  updateDoorHint();
  frame();
  if(active()||moving||hasWater||FISH.length){ requestAnimationFrame(loop); } else { loopOn=false; frame(); }   // keep looping while water is on-screen so ripples/fish animate
}

/* ── building interiors: 2D side-scroll mode (P1) ──────────────────────────────
   Press E at a building's doorway → the iso world is replaced by a side-view room you
   walk/jump around in. Procedural themed room for now (no interior art yet); authored
   interiors (backdrop + furniture from asset.json) come in P2/P3. See INTERIOR_MODE_PLAN.md. */
function vehBase(o){ return String((o&&o.file)||'').split('/').pop().replace(/\.[a-z0-9]+$/i,'').toLowerCase(); }
function isVehicle(o){ if(!o)return false; if(o.kind==='vehicle')return true; var n=vehBase(o);
  return /(^|[^a-z])(car|truck|vehicle|rover|jeep|tank|bike|buggy|hover|cruiser|speeder|van|bus|kart|racer|wagon|cycle|scooter|hovercar|hoverbike|mecha?)([^a-z]|$)/.test(n); }
function vehicleCap(o){ var n=vehBase(o); if(/bus|truck|van|carrier|transport|wagon|carriage|tank/.test(n))return 8; if(/bike|speeder|pod|kart|cycle|scooter|racer|small/.test(n))return 2; return 4; }
function vehName(o){ return (o&&o.label)||vehBase(o)||'vehicle'; }
function isBuildingObj(o){ return !!o && !isVehicle(o) && (o.kind==='building' || /building|workshop|vault|garage|arena|gearhead|beacom|factory|house/i.test(o.file||'')); }
function setHint(t){ var h=document.getElementById('doorhint'); if(!t){ if(h)h.style.display='none'; return; }
  if(!h){ h=document.createElement('div'); h.id='doorhint'; h.style.cssText='position:fixed;left:50%;bottom:84px;transform:translateX(-50%);z-index:99998;background:rgba(12,10,5,.82);color:#f1d97e;font:14px VT323,ui-monospace,monospace;padding:6px 14px;border:2px solid #6e5320;border-radius:6px;pointer-events:none'; (document.body||document.documentElement).appendChild(h); }
  h.textContent=t; h.style.display='block'; }
function updateDoorHint(){ if(DRIVE&&DRIVE.car){ nearDoor=null; setHint('Press E to exit '+vehName(DRIVE.car)+' · WASD drive'); return; }
  if(MODE!=='iso'||!controlled||designMode){ nearDoor=null; setHint(''); return; }
  var best=null, bd=1e9; for(var i=0;i<OBJECTS.length;i++){ var o=OBJECTS[i]; if(!isBuildingObj(o)&&!isVehicle(o))continue; var fp=o._foot, nx=o.gx, ny=o.gy; if(fp&&fp.large){ nx=Math.max(fp.x0,Math.min(fp.x1,controlled.gx)); ny=Math.max(fp.y0,Math.min(fp.y1,controlled.gy)); } var d=Math.hypot(nx-controlled.gx,ny-controlled.gy); if(d<bd){bd=d;best=o;} }
  if(best && bd<2.0){ nearDoor=best; setHint('Press E to '+(isWorkshopBuilding(best)?'open the WORKSHOP':(isVehicle(best)?('drive '+vehName(best)):('enter '+vehName(best))))); } else { nearDoor=null; setHint(''); } }
function buildInterior(b){ var th=(b.interior&&b.interior.theme) || (/cyber|tech|vault|beacom|server|factory|droid/i.test(b.file||'')?'cyber':'medieval');
  var io=b.interior||{}, W=io.width||2400, floorY=io.floor_y||0.82, doorX=io.door_x||0.10;
  var plats=(io.platforms&&io.platforms.length)?io.platforms:[{x:0.42,y:0.56,w:0.16},{x:0.66,y:0.42,w:0.16}];   // default ledges so platforming has something to do
  return { building:b, theme:th, W:W, floorY:floorY, doorX:doorX, platforms:plats,
           px:doorX*W, py:cv.height*floorY, vy:0, onGround:true, camX:0, _prevPy:cv.height*floorY }; }
function saveInteriors(){ writeJson('interiors.json', INTERIORS); }   // best-effort persist (bridge fs)
function furnImg(f){ if(!f.img) f.img=getImg(f.file,function(){requestFrame();}); return f.img; }
function placeInteriorAsset(e){ if(!INT||!pending) return; var rc=cv.getBoundingClientRect();
  var roomX=INT.camX + MX(e,rc), fx=Math.max(-0.95,Math.min(0.95, roomX/INT.W*2-1));   // screen → normalized floor x
  var f={file:pending.file, fx:fx, fz:0, scale:1}; furnImg(f);
  INT.furniture.push(f); INTERIORS[INT.id]={furniture:INT.furniture.map(function(g){return {file:g.file,fx:g.fx,fz:g.fz,scale:g.scale};})}; saveInteriors();
  say('[ROOM] Placed '+String(f.file).split('/').pop()+' indoors.','ok'); pending=null; document.body.classList.remove('placing'); requestFrame(); frame(); }
function enterInterior(b){ if(!controlled||!b)return; INT=buildInterior(b); INT.id=buildingId(b); INT._return={gx:controlled.gx,gy:controlled.gy};
  INT.furniture=((INTERIORS[INT.id]&&INTERIORS[INT.id].furniture)||[]).map(function(g){ var fx=(g.fx!=null?g.fx:(g.x!=null?(g.x/INT.W*2-1):0)); return {file:g.file,fx:fx,fz:(g.fz!=null?g.fz:0),scale:g.scale||1}; }); INT.furniture.forEach(furnImg);   // floor coords fx,fz (normalized −1..1); legacy 1D x upgraded
  MODE='interior'; document.body.classList.add('interior'); keys={}; controlled.facing='down'; controlled.state='idle'; controlled.frame=0; setHint('');
  ensureBabylon(function(ok){ if(ok && MODE==='interior' && INT && !R3){ try{ build3DRoom(); }catch(e){ disposeRoom3D(); say('[ROOM] 3D unavailable — 2D view.','warn'); } } });   // 2.5D room if the engine loads; the 2D side-scroll shows meanwhile / as fallback
  say('[ENTER] '+(b.label||'building')+' — WASD walk · E exit.','ok'); requestFrame(); frame(); }
function exitInterior(){ disposeRoom3D(); if(INT&&INT._return&&controlled){ controlled.gx=INT._return.gx; controlled.gy=INT._return.gy; controlled.state='idle'; controlled.frame=0; }
  MODE='iso'; document.body.classList.remove('interior'); INT=null; keys={}; say('[EXIT] Back outside.','sys'); requestFrame(); frame(); }
/* ── drivable vehicles: board a car ON THE MAP (no interior). Up to cap ride; the car becomes the
   controlled entity, moving 4× walk with the same terrainSpeed() off-road slowdown as on foot. ── */
function boardVehicle(car){ if(!controlled||!car||DRIVE)return; var cap=vehicleCap(car), seats=[controlled];
  for(var i=0;i<CHARS.length&&seats.length<cap;i++){ var c=CHARS[i]; if(c===controlled)continue; if(Math.hypot(c.gx-car.gx,c.gy-car.gy)<2.4) seats.push(c); }   // nearby crew pile in
  seats.forEach(function(c){ c._riding=car; c.state='idle'; c.frame=0; }); car._driving=true; car.gx=Math.round(car.gx); car.gy=Math.round(car.gy);
  DRIVE={car:car,seats:seats,cap:cap}; keys={}; staticBake();   // rebake: the car leaves the static SOLID/OBJDRAW lists (now live-driven)
  say('[DRIVE] '+seats.length+'/'+cap+' aboard '+vehName(car)+' — WASD drive · E exit.','ok'); updateDoorHint(); requestFrame(); frame(); }
function exitVehicle(){ if(!DRIVE)return; var car=DRIVE.car, seats=DRIVE.seats, gx0=Math.round(car.gx), gy0=Math.round(car.gy);
  var spots=[[1,0],[-1,0],[0,1],[0,-1],[1,1],[-1,1],[1,-1],[-1,-1],[0,0]];
  seats.forEach(function(c,idx){ c._riding=null; c.state='idle'; c.frame=0; var done=false;
    for(var s=0;s<spots.length&&!done;s++){ var sp=spots[(s+idx)%spots.length], tx=gx0+sp[0], ty=gy0+sp[1];
      if(tx>=0&&ty>=0&&tx<WORLD.W&&ty<WORLD.H&&canStep(car.gx,car.gy,tx,ty,false)){ c.gx=tx; c.gy=ty; done=true; } }
    if(!done){ c.gx=gx0; c.gy=gy0; } });
  car._driving=false; DRIVE=null; keys={}; staticBake(); savePlacements(); saveMaps();
  say('[DRIVE] Parked '+vehName(car)+'. Back on foot.','sys'); updateDoorHint(); requestFrame(); frame(); }
function driveCar(dt){ var car=DRIVE.car; var vx=(keys.d||keys.right?1:0)-(keys.a||keys.left?1:0), vy=(keys.s||keys.down?1:0)-(keys.w||keys.up?1:0);
  var mv=false;
  if(vx||vy){ var len=Math.hypot(vx,vy), spPx=CAR_SPEED_MULT*WALK_PX_PER_SEC*terrainSpeed(car.gx,car.gy)*dt, s=tileToScreen(car.gx,car.gy);
    var t=screenToTile(s[0]+(vx/len)*spPx, s[1]+(vy/len)*spPx), nx=Math.max(0,Math.min(WORLD.W-1,t[0])), ny=Math.max(0,Math.min(WORLD.H-1,t[1]));
    if(!canStep(car.gx,car.gy,nx,ny,false)){ if(canStep(car.gx,car.gy,nx,car.gy,false))ny=car.gy; else if(canStep(car.gx,car.gy,car.gx,ny,false))nx=car.gx; else {nx=car.gx;ny=car.gy;} }
    car.gx=nx; car.gy=ny; car.facing=Math.abs(vx)>Math.abs(vy)?(vx<0?'left':'right'):(vy<0?'up':'down'); if(vx)car.flip=(vx>0); mv=true; }   // car art faces LEFT natively → mirror it when driving RIGHT
  car._moving=mv; car._frame=mv?((car._frame||0)+WALK_ANIM_FPS*dt):0;   // directional-sheet vehicles animate + face like characters
  DRIVE.seats.forEach(function(c){ c.gx=car.gx; c.gy=car.gy; });   // riders travel with the car (hidden)
  return mv; }
function carSheetImg(car){ if(!car)return null; if(!car._sheet) car._sheet=getImg(car.file, function(){requestFrame();}); return car._sheet; }
function isSheetArt(img){ return !!(img && img.complete && img.naturalWidth && img.naturalWidth>=img.naturalHeight*1.8); }   // 12×5 directional sheet (like characters, ~2.4:1) vs a single-view sprite (~square)
function vehRestFrame(facing){ return (REST[facing]!=null?REST[facing]:0); }
function carDrawItem(car){ var tw=TW*scale, pw=(car.w||tw)*ASSET_SCALE*scale*(car.sx||1), ph=(car.h||tw)*ASSET_SCALE*scale*(car.sy||1);
  var pp=projOff(car.gx,car.gy), rax=(car.ax>=0&&car.ax<=1)?car.ax:0.5, eflip=(!!car.flip)!==((k&1)===1), pax=eflip?(1-rax):rax;
  return {d:depthOf(car.gx,car.gy)+0.0013, cv:car.cv, x:pp[0]-pw*pax, y:(pp[1]-30*scale)-ph-elevLift(car.gx,car.gy), w:pw, h:ph, flip:eflip}; }
function interiorTick(dt){ if(!INT||!controlled)return; var FY=cv.height*INT.floorY, GRAV=2600, WALK=440;
  var dir=((keys.d||keys.right)?1:0)-((keys.a||keys.left)?1:0);
  if(dir){ INT.px+=dir*WALK*dt; controlled.facing=dir<0?'left':'right'; controlled.state='walk'; controlled.frame+=10*dt; }
  else if(controlled.state!=='idle'){ controlled.state='idle'; controlled.frame=0; }
  INT.px=Math.max(40,Math.min(INT.W-40,INT.px));
  INT._prevPy=INT.py; INT.vy+=GRAV*dt; INT.py+=INT.vy*dt;
  var ground=FY;   // floor + one-way platforms (land only when falling onto them from above)
  if(INT.vy>=0){ for(var i=0;i<INT.platforms.length;i++){ var p=INT.platforms[i], pl=p.x*INT.W, pr=(p.x+p.w)*INT.W, pt=p.y*cv.height;
    if(INT.px>=pl && INT.px<=pr && INT._prevPy<=pt+2 && INT.py>=pt && pt<ground) ground=pt; } }
  if(INT.py>=ground){ INT.py=ground; INT.vy=0; INT.onGround=true; } else INT.onGround=false;
  INT.camX = (INT.W<=cv.width) ? (INT.W-cv.width)/2 : Math.max(0,Math.min(INT.W-cv.width, INT.px-cv.width/2)); }
function interiorFrame(){ if(!INT){ return; } ctx.setTransform(1,0,0,1,0,0); ctx.imageSmoothingEnabled=false;
  var FY=cv.height*INT.floorY, cy=(INT.theme==='cyber');
  var g=ctx.createLinearGradient(0,0,0,FY); g.addColorStop(0,cy?'#0c1a24':'#241a12'); g.addColorStop(1,cy?'#16323f':'#3a2a1c'); ctx.fillStyle=g; ctx.fillRect(0,0,cv.width,FY);
  ctx.fillStyle=cy?'#2b3b46':'#5a4632'; ctx.fillRect(0,FY,cv.width,cv.height-FY);
  ctx.fillStyle='rgba(0,0,0,.35)'; ctx.fillRect(0,FY,cv.width,4);
  ctx.strokeStyle=cy?'rgba(67,220,255,.12)':'rgba(202,160,106,.12)'; ctx.lineWidth=2;   // faint back-wall panels, parallax with the camera, for depth
  for(var wx=-(((INT.camX*0.4)%160)+160)%160; wx<cv.width; wx+=160){ ctx.beginPath(); ctx.moveTo(wx,0); ctx.lineTo(wx,FY); ctx.stroke(); }
  for(var i=0;i<INT.platforms.length;i++){ var p=INT.platforms[i], x=p.x*INT.W-INT.camX, y=p.y*cv.height, w=p.w*INT.W;
    ctx.fillStyle=cy?'#35506a':'#6a4a30'; ctx.fillRect(x,y,w,16); ctx.fillStyle=cy?'#43dcff':'#caa06a'; ctx.fillRect(x,y,w,4); }
  var dx=INT.doorX*INT.W-INT.camX, dh=110;   // exit door marker
  ctx.fillStyle='rgba(255,210,80,.18)'; ctx.fillRect(dx-34,FY-dh,68,dh); ctx.strokeStyle='rgba(255,210,80,.9)'; ctx.lineWidth=3; ctx.strokeRect(dx-34,FY-dh,68,dh);
  ctx.fillStyle='#f1d97e'; ctx.font="15px 'VT323',monospace"; ctx.textAlign='center'; ctx.fillText('EXIT · E', dx, FY-dh-8);
  if(INT.furniture) for(var fi=0;fi<INT.furniture.length;fi++){ var f=INT.furniture[fi], fim=furnImg(f);   // assets placed indoors: base on the floor, camera-scrolled
    if(fim&&fim.complete){ var ffh=cv.height*0.24*(f.scale||1), ffw=ffh*((fim.naturalWidth||1)/(fim.naturalHeight||1)), fpx=((f.fx+1)/2)*INT.W; ctx.drawImage(fim, fpx-INT.camX-ffw/2, FY-ffh, ffw, ffh); } }
  var sheet=controlled&&controlled.img;   // player, side view, reusing the left/right walk frames
  if(sheet&&sheet.complete){ var fw=(sheet.naturalWidth/12)|0, fh=(sheet.naturalHeight/5)|0, face=(controlled.facing==='left')?'left':'right';
    var rng=ANIMS[face]||ANIMS.right, fr=(controlled.state==='walk')?(rng[0]+(Math.floor(controlled.frame)%(rng[1]-rng[0]+1))):(REST[face]||0);
    var sxx=(fr%12)*fw, syy=((fr/12)|0)*fh, ph=cv.height*0.20, pw=ph*(fw/fh), sx=INT.px-INT.camX, sy=INT.py;
    ctx.drawImage(sheet, sxx,syy,fw,fh, sx-pw/2, sy-ph, pw, ph); }
  for(var ra in REMOTE){ var re=REMOTE[ra]; if(re.place!=='interior'||re.building!==INT.id) continue;   // other players standing in THIS room
    re.x+=((re.tx==null?re.x:re.tx)-re.x)*0.25; if(re.state==='walk')re.frame+=0.28;
    var rs=re.sheet?getImg(re.sheet):(droidImg&&droidImg.librarian);
    if(rs&&rs.complete){ var rfw=(rs.naturalWidth/12)|0, rfh=(rs.naturalHeight/5)|0, rface=(re.facing==='left')?'left':'right';
      var rrng=ANIMS[rface]||ANIMS.right, rfr=(re.state==='walk')?(rrng[0]+(Math.floor(re.frame)%(rrng[1]-rrng[0]+1))):(REST[rface]||0);
      var rsx=(rfr%12)*rfw, rsy=((rfr/12)|0)*rfh, rph=cv.height*0.20, rpw=rph*(rfw/rfh), rx=((re.x+1)/2)*INT.W-INT.camX, ry=cv.height*INT.floorY;   // re.x is normalized floor x (shared with the 3D room); stand on the local floor
      ctx.globalAlpha=0.82; ctx.drawImage(rs, rsx,rsy,rfw,rfh, rx-rpw/2, ry-rph, rpw, rph); ctx.globalAlpha=1;
      ctx.font="12px 'VT323',monospace"; ctx.fillStyle='#ece0c0'; ctx.textAlign='center'; ctx.lineWidth=3; ctx.strokeStyle='rgba(0,0,0,.7)'; ctx.strokeText(re.name||'',rx,ry-rph-4); ctx.fillText(re.name||'',rx,ry-rph-4); } }
  ctx.fillStyle=cy?'#8fe':'#f1d97e'; ctx.font="14px 'VT323',monospace"; ctx.textAlign='left';
  ctx.fillText('INSIDE '+((INT.building.label)||String(INT.building.file||'building').split('/').pop())+'   ·   A/D walk · SPACE jump · E exit', 14, 24); }

/* ── multiplayer presence: broadcast my position + draw other online players (map AND rooms) ──
   Transport is the host bridge (app.js presence.publish/poll → the land's gossipsub topic, identity
   stamped server-side). This is renderer-agnostic: the same REMOTE feed lights up the iso map now
   and the 2.5D room later. No-op when the bridge/peers are absent. */
function presenceBeacon(){ if(!controlled) return null; var loc,x,y;
  if(MODE==='interior'&&INT){ loc={place:'interior',building:INT.id}; x=(R3?R3.pfx:(INT.px/INT.W*2-1)); y=(R3?R3.pfz:0); }   // normalized floor coords fx,fz so 2D and 3D peers agree on where you're standing
  else { loc={place:'map'}; x=controlled.gx; y=controlled.gy; }                                 // map tile-space
  return { name:myName(), sheet:controlled.file, loc:loc, x:x, y:y, facing:controlled.facing||'down', state:controlled.state||'idle' }; }
function presenceTick(){ if(!window.Concierge||!window.Concierge.rpc) return;
  var b=presenceBeacon(); if(b) window.Concierge.rpc('presence.publish',{beacon:b}).catch(function(){});   // only broadcast once you're controlling an avatar
  window.Concierge.rpc('presence.poll',{}).then(function(r){ var now=Date.now(), seen={}, arr=(r&&r.beacons)||[];
    for(var i=0;i<arr.length;i++){ var q=arr[i]; if(!q||!q.agent) continue; seen[q.agent]=1; var e=REMOTE[q.agent];
      if(!e){ e={x:q.x,y:q.y,frame:0}; REMOTE[q.agent]=e; }   // first sight: snap; then interpolate toward tx/ty
      e.name=q.name; e.sheet=q.sheet; e.place=(q.loc&&q.loc.place)||'map'; e.building=(q.loc&&q.loc.building)||null;
      e.tx=q.x; e.ty=q.y; e.facing=q.facing||'down'; e.state=q.state||'idle'; e.t=now; }
    for(var a in REMOTE){ if(!seen[a] && now-(REMOTE[a].t||0)>2500) delete REMOTE[a]; }   // drop players who left / went stale
    requestFrame(); }).catch(function(){}); }
(function startPresence(){ if(window.Concierge&&window.Concierge.rpc){ setInterval(presenceTick, 300); } else { setTimeout(startPresence, 1000); } })();   // ~3.3 Hz beacon + poll; wait for the host bridge to appear

/* ── 2.5D building interior (Babylon): a real room you walk around in with depth — your pixel
   sprites as billboards on a themed floor. Lazy-loads the engine on first enter; if Babylon/WebGL
   is unavailable it silently falls back to the 2D side-scroll interior above (so a room always works). */
var R3=null, BABYLON_LOADING=false;
function ensureBabylon(cb){ if(window.BABYLON){cb(true);return;}
  if(BABYLON_LOADING){ var iv=setInterval(function(){ if(window.BABYLON){clearInterval(iv);cb(true);} },120); setTimeout(function(){ clearInterval(iv); if(!window.BABYLON)cb(false); },20000); return; }
  BABYLON_LOADING=true; var s=document.createElement('script'); s.src='babylon.js'; s.async=true;
  s.onload=function(){ cb(!!window.BABYLON); }; s.onerror=function(){ cb(false); }; (document.head||document.documentElement).appendChild(s); }
function roomTheme(th){ return th==='cyber'
  ? {floor:[0.15,0.21,0.25],wall:[0.09,0.14,0.18],amb:[0.55,0.66,0.78],clear:[0.05,0.09,0.12]}
  : {floor:[0.34,0.25,0.16],wall:[0.24,0.17,0.11],amb:[0.75,0.68,0.55],clear:[0.10,0.08,0.05]}; }
function charMgr(file){ if(!R3)return null; if(R3.charMgrs[file])return R3.charMgrs[file]; var im=getImg(file); if(!im||!im.naturalWidth)return null;
  var mgr=new BABYLON.SpriteManager('cm_'+file, file, 8, {width:Math.round(im.naturalWidth/12), height:Math.round(im.naturalHeight/5)}, R3.scene);
  mgr.texture.updateSamplingMode(BABYLON.Texture.NEAREST_SAMPLINGMODE); R3.charMgrs[file]=mgr; return mgr; }
function addRoomFurniture(f){ if(!R3)return; try{
  var im=getImg(f.file); var mat=new BABYLON.StandardMaterial('fm',R3.scene);
  var tex=new BABYLON.Texture(f.file,R3.scene,false,true); tex.hasAlpha=true; tex.updateSamplingMode(BABYLON.Texture.NEAREST_SAMPLINGMODE);
  mat.diffuseTexture=tex; mat.useAlphaFromDiffuseTexture=true; mat.transparencyMode=BABYLON.Material.MATERIAL_ALPHATEST; mat.emissiveColor=new BABYLON.Color3(1,1,1); mat.disableLighting=true; mat.backFaceCulling=false; mat.specularColor=new BABYLON.Color3(0,0,0);
  var asp=(im&&im.naturalWidth&&im.naturalHeight)?(im.naturalWidth/im.naturalHeight):0.8, h=2.2*(f.scale||1), w=h*asp;
  var pl=BABYLON.MeshBuilder.CreatePlane('furn',{width:w,height:h},R3.scene); pl.material=mat; pl.billboardMode=BABYLON.Mesh.BILLBOARDMODE_Y;
  pl.position=new BABYLON.Vector3(f.fx*(R3.RW/2), h/2, f.fz*(R3.RD/2)); R3.furn.push(pl);
  }catch(e){} }
function roomPlaceFurniture(fx,fz){ if(!INT||!pending)return; fx=Math.max(-0.95,Math.min(0.95,fx)); fz=Math.max(-0.95,Math.min(0.95,fz));
  var f={file:pending.file,fx:fx,fz:fz,scale:1}; INT.furniture.push(f); addRoomFurniture(f);
  INTERIORS[INT.id]={furniture:INT.furniture.map(function(g){return {file:g.file,fx:g.fx,fz:g.fz,scale:g.scale};})}; saveInteriors();
  say('[ROOM] Placed '+String(f.file).split('/').pop()+' indoors.','ok'); pending=null; document.body.classList.remove('placing'); }
/* ── avatar3d RECIPE engine (HOMESTEAD_IN_GAME_WORKSHOP_PLAN.md) ─────────────────────────────
   A character's 2D identity → a data recipe {body, head, palette, accessories} → a primitive 3D
   avatar. Feet at y=0, FRONT = +z. Each body template ships its OWN animate(t,moving) so a droid,
   a feline and a bird all move correctly. The SAME engine powers runtime auto-conversion + the
   in-game Workshop editor (plan "Positioning", line 498). ─────────────────────────────────── */
function hexRgb(h){ if(Array.isArray(h))return h; h=String(h||'').replace('#',''); if(h.length===3)h=h[0]+h[0]+h[1]+h[1]+h[2]+h[2]; var n=parseInt(h||'888888',16)||0; return [((n>>16)&255)/255,((n>>8)&255)/255,(n&255)/255]; }
function avMat(sc,n,c,em){ var m=new BABYLON.StandardMaterial(n,sc); var r=hexRgb(c); m.diffuseColor=new BABYLON.Color3(r[0],r[1],r[2]); m.specularColor=new BABYLON.Color3(0.12,0.12,0.12); if(em){ var e=hexRgb(em); m.emissiveColor=new BABYLON.Color3(e[0]*0.5,e[1]*0.5,e[2]*0.5); } return m; }
function avB(sc,n,s,p,mat,par){ var b=BABYLON.MeshBuilder.CreateBox(n,{width:s[0],height:s[1],depth:s[2]},sc); b.position.set(p[0],p[1],p[2]); b.material=mat; if(par)b.parent=par; return b; }
function avS(sc,n,d,p,sl,mat,par){ var b=BABYLON.MeshBuilder.CreateSphere(n,{diameter:d,segments:12},sc); b.position.set(p[0],p[1],p[2]); if(sl)b.scaling.set(sl[0],sl[1],sl[2]); b.material=mat; if(par)b.parent=par; return b; }
function avC(sc,n,d,h,p,rot,mat,par){ var b=BABYLON.MeshBuilder.CreateCylinder(n,{diameter:d,height:h,tessellation:12},sc); b.position.set(p[0],p[1],p[2]); if(rot)b.rotation.set(rot[0],rot[1],rot[2]); b.material=mat; if(par)b.parent=par; return b; }
function roleFromFile(f){ f=String(f||'').toLowerCase(); if(f.indexOf('builder')>=0)return 'builder'; if(f.indexOf('auditor')>=0)return 'auditor'; if(f.indexOf('librarian')>=0||f.indexOf('scholar')>=0)return 'librarian'; if(f.indexOf('cop')>=0||f.indexOf('police')>=0)return 'cop'; if(f.indexOf('tiger')>=0)return 'tiger'; if(f.indexOf('falcon')>=0)return 'falcon'; return 'droid'; }
function paletteFor(role,file){ var t=(role||'')+' '+String(file||'').toLowerCase(), P;   // default palette by type (task #3 will derive this from the sprite's own pixels)
  if(/builder/.test(t))P={primary:'#d99b22',secondary:'#4b5563',visor:'#4ad8ff',joints:'#111722'};
  else if(/librarian|scholar/.test(t))P={primary:'#2f9e54',secondary:'#1d5b34',visor:'#8effc0',joints:'#0e1a12'};
  else if(/auditor/.test(t))P={primary:'#c0392b',secondary:'#7d2018',visor:'#ff9d4a',joints:'#1a0d0b'};
  else if(/cop|police/.test(t))P={primary:'#2b4c8c',secondary:'#1a2f57',visor:'#cfe0ff',joints:'#0b1220'};
  else if(/tiger|lion|cat/.test(t))P={primary:'#e08a2a',secondary:'#3a2a18',visor:'#ffd24a',joints:'#161009'};
  else if(/falcon|hawk|eagle|bird/.test(t))P={primary:'#5a6b7d',secondary:'#2e3742',visor:'#9fe8ff',joints:'#12171c'};
  else P={primary:'#3f7fb8',secondary:'#274c66',visor:'#5fd8ff',joints:'#0e1620'};
  return P; }
function bodyForChar(role,file){ var t=(role||'')+' '+String(file||'').toLowerCase();
  if(/builder/.test(t))return 'heavy_droid'; if(/tiger|lion|cat/.test(t))return 'feline';
  if(/falcon|hawk|eagle|bird/.test(t))return 'avian'; if(/cop|police|human|person/.test(t))return 'humanoid';
  return 'standard_droid'; }
var AVATAR_RECIPES={ 'droid_builder.png':{recipe:'builder-heavy-mech',source_sprite:'droid_builder.png',body:'heavy_droid',head:'visor_helmet',palette:{primary:'#d99b22',secondary:'#4b5563',visor:'#4ad8ff',joints:'#111722'},accessories:['wrench','toolpack'],animations:['idle','walk','work','battle_ready']} };
function recipeFor(char){ var file=(char&&char.file)||'', role=(char&&char.role)||''; var au=AVATAR_RECIPES[String(file).split('/').pop()]; if(au)return au;
  return {recipe:'auto',source_sprite:file,body:bodyForChar(role,file),head:'visor_helmet',palette:paletteFor(role,file),accessories:[],animations:['idle','walk']}; }
function avMats(sc,pal){ pal=pal||paletteFor('',''); return { main:avMat(sc,'am',pal.primary), sec:avMat(sc,'as',pal.secondary), joint:avMat(sc,'aj',pal.joints), visor:avMat(sc,'av',pal.visor,pal.visor), metal:avMat(sc,'amt','#3d454e') }; }
var AV_BODY={};
AV_BODY.standard_droid=function(sc,m){ var root=new BABYLON.TransformNode('av',sc);
  avB(sc,'hips',[0.5,0.2,0.3],[0,0.92,0],m.metal,root); var torso=avB(sc,'torso',[0.56,0.55,0.34],[0,1.28,0],m.main,root);
  avB(sc,'chest',[0.38,0.22,0.05],[0,1.34,0.18],m.sec,root); avB(sc,'cell',[0.16,0.09,0.06],[0,1.33,0.2],m.visor,root);
  avS(sc,'head',0.4,[0,1.7,0.01],[1.05,0.92,0.95],m.main,root); avB(sc,'visor',[0.28,0.09,0.04],[0,1.71,0.2],m.visor,root);
  avS(sc,'earL',0.12,[-0.21,1.7,0],[0.7,1,1],m.metal,root); avS(sc,'earR',0.12,[0.21,1.7,0],[0.7,1,1],m.metal,root);
  function arm(sd){ var n=new BABYLON.TransformNode('arm',sc); n.parent=root; n.position.set(0.36*sd,1.5,0);
    avS(sc,'sh',0.23,[0,0,0],[1.05,0.9,0.9],m.main,n); avC(sc,'ua',0.13,0.34,[0.05*sd,-0.21,0],null,m.metal,n); avS(sc,'el',0.13,[0.08*sd,-0.4,0],null,m.joint,n); avC(sc,'fa',0.14,0.32,[0.11*sd,-0.58,0.01],null,m.main,n); avB(sc,'hnd',[0.15,0.1,0.13],[0.13*sd,-0.77,0.01],m.joint,n); return n; }
  var la=arm(-1), ra=arm(1);
  function leg(sd){ var n=new BABYLON.TransformNode('leg',sc); n.parent=root; n.position.set(0.15*sd,0.9,0);
    avS(sc,'hp',0.15,[0,0,0],null,m.joint,n); avC(sc,'th',0.16,0.32,[0,-0.21,0],null,m.metal,n); avS(sc,'kn',0.14,[0.02*sd,-0.38,0],null,m.sec,n); avC(sc,'shn',0.17,0.32,[0.03*sd,-0.57,0],null,m.main,n); avB(sc,'boot',[0.19,0.11,0.32],[0.04*sd,-0.78,0.08],m.joint,n); return n; }
  var ll=leg(-1), rl=leg(1); avB(sc,'pack',[0.4,0.42,0.13],[0,1.32,-0.21],m.metal,root);
  return {root:root,handR:ra,torso:torso,animate:function(t,mv){ if(mv){var s=Math.sin(t*11); la.rotation.x=s*0.55; ra.rotation.x=-s*0.55; ll.rotation.x=-s*0.55; rl.rotation.x=s*0.55; torso.position.y=1.28+Math.abs(Math.sin(t*11))*0.03;} else {var b=Math.sin(t*1.6); la.rotation.x=b*0.05; ra.rotation.x=-b*0.05; ll.rotation.x=0; rl.rotation.x=0; torso.position.y=1.28+b*0.012;} }}; };
AV_BODY.humanoid=AV_BODY.standard_droid;
AV_BODY.heavy_droid=function(sc,m){ var root=new BABYLON.TransformNode('av',sc);
  avB(sc,'hips',[0.62,0.24,0.4],[0,0.95,0],m.metal,root); var torso=avB(sc,'torso',[0.78,0.68,0.5],[0,1.4,0],m.main,root);
  avB(sc,'chest',[0.5,0.3,0.06],[0,1.5,0.26],m.sec,root); avB(sc,'cell',[0.22,0.12,0.07],[0,1.48,0.29],m.visor,root); avB(sc,'belt',[0.86,0.12,0.5],[0,1.08,0],m.joint,root);
  avS(sc,'head',0.46,[0,1.92,0],[1.08,0.86,0.94],m.main,root); avB(sc,'visor',[0.34,0.11,0.05],[0,1.93,0.28],m.visor,root); avB(sc,'jaw',[0.4,0.12,0.2],[0,1.78,0.16],m.sec,root);
  avS(sc,'earL',0.16,[-0.3,1.9,0],[0.68,1,1],m.metal,root); avS(sc,'earR',0.16,[0.3,1.9,0],[0.68,1,1],m.metal,root); avC(sc,'ant',0.03,0.28,[0.22,2.2,0.02],[0.2,0,-0.2],m.metal,root); avS(sc,'antt',0.08,[0.28,2.34,0.05],null,m.visor,root);
  function arm(sd){ var n=new BABYLON.TransformNode('arm',sc); n.parent=root; n.position.set(0.5*sd,1.62,0);
    avS(sc,'sh',0.3,[0,0,0],[1.08,0.95,0.92],m.main,n); avC(sc,'ua',0.18,0.4,[0.07*sd,-0.26,0],null,m.metal,n); avS(sc,'el',0.17,[0.11*sd,-0.5,0],null,m.joint,n); avC(sc,'fa',0.2,0.4,[0.15*sd,-0.74,0.01],null,m.main,n); avB(sc,'hnd',[0.2,0.13,0.18],[0.17*sd,-0.98,0.01],m.joint,n); return n; }
  var la=arm(-1), ra=arm(1);
  function leg(sd){ var n=new BABYLON.TransformNode('leg',sc); n.parent=root; n.position.set(0.22*sd,0.92,0);
    avS(sc,'hp',0.2,[0,0,0],null,m.joint,n); avC(sc,'th',0.22,0.36,[0,-0.24,0],null,m.metal,n); avS(sc,'kn',0.19,[0.03*sd,-0.46,0],null,m.sec,n); avC(sc,'shn',0.24,0.36,[0.05*sd,-0.68,0],null,m.main,n); avB(sc,'boot',[0.28,0.14,0.42],[0.06*sd,-0.92,0.1],m.joint,n); return n; }
  var ll=leg(-1), rl=leg(1);
  avB(sc,'pack',[0.56,0.6,0.18],[0,1.5,-0.3],m.metal,root); avB(sc,'packY',[0.36,0.4,0.08],[0,1.54,-0.42],m.sec,root); avC(sc,'exL',0.1,0.34,[-0.22,1.64,-0.44],[Math.PI/2,0,0],m.metal,root); avC(sc,'exR',0.1,0.34,[0.22,1.64,-0.44],[Math.PI/2,0,0],m.metal,root);
  return {root:root,handR:ra,torso:torso,animate:function(t,mv){ if(mv){var s=Math.sin(t*9); la.rotation.x=s*0.45; ra.rotation.x=-s*0.45; ll.rotation.x=-s*0.45; rl.rotation.x=s*0.45; torso.position.y=1.4+Math.abs(Math.sin(t*9))*0.035;} else {var b=Math.sin(t*1.4); la.rotation.x=b*0.04; ra.rotation.x=-b*0.04; ll.rotation.x=0; rl.rotation.x=0; torso.position.y=1.4+b*0.014;} }}; };
AV_BODY.feline=function(sc,m){ var root=new BABYLON.TransformNode('av',sc);
  var body=avB(sc,'body',[0.5,0.42,1.1],[0,0.62,0],m.main,root); avB(sc,'stripe',[0.52,0.1,1.0],[0,0.72,0],m.sec,root); avB(sc,'chestF',[0.46,0.42,0.3],[0,0.6,0.55],m.main,root);
  var head=new BABYLON.TransformNode('hn',sc); head.parent=root; head.position.set(0,0.74,0.78);
  avS(sc,'head',0.42,[0,0,0],[1,0.95,1.05],m.main,head); avB(sc,'snout',[0.2,0.16,0.18],[0,-0.08,0.24],m.sec,head); avS(sc,'nose',0.08,[0,-0.06,0.34],null,m.joint,head);
  avS(sc,'eyeL',0.08,[-0.13,0.06,0.28],null,m.visor,head); avS(sc,'eyeR',0.08,[0.13,0.06,0.28],null,m.visor,head); avB(sc,'earL',[0.1,0.14,0.05],[-0.18,0.28,0.05],m.sec,head); avB(sc,'earR',[0.1,0.14,0.05],[0.18,0.28,0.05],m.sec,head);
  function leg(x,z){ var n=new BABYLON.TransformNode('lg',sc); n.parent=root; n.position.set(x,0.42,z); avC(sc,'l',0.16,0.42,[0,-0.21,0],null,m.metal,n); avB(sc,'paw',[0.18,0.1,0.22],[0,-0.4,0.03],m.joint,n); return n; }
  var fl=leg(-0.22,0.42), fr=leg(0.22,0.42), bl=leg(-0.22,-0.42), br=leg(0.22,-0.42);
  var tail=new BABYLON.TransformNode('tl',sc); tail.parent=root; tail.position.set(0,0.66,-0.55); avC(sc,'tail',0.1,0.6,[0,0,-0.28],[Math.PI/2.4,0,0],m.main,tail); avS(sc,'tailt',0.12,[0,0.02,-0.55],null,m.sec,tail);
  return {root:root,handR:null,torso:body,animate:function(t,mv){ var a=mv?Math.sin(t*12):Math.sin(t*2)*0.25, b=mv?Math.sin(t*12+Math.PI):Math.sin(t*2+Math.PI)*0.25;
    fl.rotation.x=a*0.5; br.rotation.x=a*0.5; fr.rotation.x=b*0.5; bl.rotation.x=b*0.5; tail.rotation.y=Math.sin(t*3)*0.3; body.position.y=0.62+(mv?Math.abs(Math.sin(t*12))*0.02:0); }}; };
AV_BODY.avian=function(sc,m){ var root=new BABYLON.TransformNode('av',sc);
  var body=avS(sc,'body',0.5,[0,0.85,0],[1,1.3,1.1],m.main,root); avB(sc,'chest',[0.3,0.4,0.1],[0,0.85,0.22],m.sec,root);
  var head=new BABYLON.TransformNode('hn',sc); head.parent=root; head.position.set(0,1.32,0.06);
  avS(sc,'head',0.34,[0,0,0],null,m.main,head); avB(sc,'beak',[0.1,0.1,0.22],[0,-0.02,0.22],m.joint,head); avS(sc,'eyeL',0.07,[-0.11,0.06,0.14],null,m.visor,head); avS(sc,'eyeR',0.07,[0.11,0.06,0.14],null,m.visor,head);
  function wing(sd){ var n=new BABYLON.TransformNode('wg',sc); n.parent=root; n.position.set(0.22*sd,0.95,0); avB(sc,'w',[0.7,0.08,0.5],[0.35*sd,0,0],m.main,n); avB(sc,'wt',[0.4,0.06,0.36],[0.72*sd,-0.02,-0.08],m.sec,n); return n; }
  var wl=wing(-1), wr=wing(1);
  function leg(sd){ var n=new BABYLON.TransformNode('lg',sc); n.parent=root; n.position.set(0.1*sd,0.55,0); avC(sc,'l',0.07,0.5,[0,-0.25,0],null,m.joint,n); avB(sc,'foot',[0.1,0.05,0.18],[0,-0.5,0.04],m.joint,n); return n; }
  leg(-1); leg(1); avB(sc,'tailf',[0.34,0.06,0.4],[0,0.7,-0.4],m.sec,root);
  return {root:root,handR:null,torso:body,animate:function(t,mv){ var f=mv?Math.sin(t*14)*0.6:Math.sin(t*3)*0.18; wl.rotation.z=-f; wr.rotation.z=f; body.position.y=0.85+(mv?Math.abs(Math.sin(t*14))*0.05:Math.sin(t*3)*0.01); }}; };
var AV_ACC={};
AV_ACC.wrench=function(sc,m,body){ if(!body.handR)return; var t=new BABYLON.TransformNode('wr',sc); t.parent=body.handR; t.position.set(0.02,-1.0,0.08); t.rotation.set(-0.6,0,0.2);
  avC(sc,'wh',0.05,0.5,[0,0.22,0],null,m.metal,t); var ring=BABYLON.MeshBuilder.CreateTorus('wrr',{diameter:0.22,thickness:0.04,tessellation:18},sc); ring.position.set(0,0.5,0); ring.rotation.x=Math.PI/2; ring.material=m.metal; ring.parent=t; };
AV_ACC.toolpack=function(sc,m,body){ avB(sc,'tp1',[0.16,0.2,0.1],[-0.34,1.05,-0.02],m.sec,body.root); avB(sc,'tp2',[0.16,0.2,0.1],[0.34,1.05,-0.02],m.sec,body.root); };
function buildAvatarFromRecipe(sc, rec){ rec=rec||{}; var mats=avMats(sc,rec.palette); var mk=AV_BODY[rec.body]||AV_BODY.standard_droid; var body=mk(sc,mats);
  (rec.accessories||[]).forEach(function(a){ try{ if(AV_ACC[a]) AV_ACC[a](sc,mats,body); }catch(e){} }); body.recipe=rec; return body; }
function disposeAvatar(A){ if(!A||!A.root)return; try{ A.root.getChildMeshes(false).forEach(function(m){m.dispose();}); A.root.dispose(); }catch(e){} }
/* ── sprite → VOXEL avatar (the automatic conversion that makes each 3D model look like ITS OWN
   sprite, not a shared body). The sandbox can't read a cross-origin <img>, so we pull the PNG's
   bytes through the bridge (fs.readb64), build a same-origin data: URL (getImageData works on it),
   voxelise the front rest frame, and render it as merged coloured boxes. Cached per file. ────── */
var VOXCACHE={};
function voxHex(r,g,b){ function h(n){ n=Math.max(0,Math.min(255,n)); return (n<16?'0':'')+n.toString(16); } return '#'+h(r)+h(g)+h(b); }
function voxFromImage(img){ var W=img.naturalWidth||img.width, H=img.naturalHeight||img.height; if(!W||!H) throw 'no image';
  var cols=12, rows=5, fw=(W/cols)|0, fh=(H/rows)|0; if(fw<2||fh<2) throw 'tiny frame';
  var rf=(typeof REST!=='undefined'&&REST.down!=null)?REST.down:0, fc=rf%cols, fr=(rf/cols)|0;   // front (down-facing) rest frame
  var tvh=36, tvw=Math.max(4,Math.round(fw*(tvh/fh)));   // downsample, keep aspect → bounded voxel count
  var c=document.createElement('canvas'); c.width=tvw; c.height=tvh; var x=c.getContext('2d'); x.imageSmoothingEnabled=false;
  x.drawImage(img, fc*fw, fr*fh, fw, fh, 0,0, tvw, tvh); var d=x.getImageData(0,0,tvw,tvh).data;   // data: URL ⇒ NOT tainted ⇒ readable
  function q(v){ return Math.min(255,Math.round(v/32)*32); } var cells=[];
  for(var yy=0; yy<tvh; yy++){ var rx=-1, rc=null;
    for(var xx=0; xx<=tvw; xx++){ var col=null; if(xx<tvw){ var i=(yy*tvw+xx)*4; if(d[i+3]>70) col=voxHex(q(d[i]),q(d[i+1]),q(d[i+2])); }
      if(col!==rc){ if(rc!==null) cells.push({x:rx,y:yy,w:xx-rx,c:rc}); rc=col; rx=xx; } } }
  return {vw:tvw, vh:tvh, cells:cells}; }
function getVoxManifest(file, cb){ var key=String(file||''); if(VOXCACHE[key]!==undefined){ cb(VOXCACHE[key]); return; }
  if(!key||!window.Concierge||!window.Concierge.rpc){ cb(null); return; } var base=key.split('/').pop();
  window.Concierge.rpc('fs.readb64',{path:base}).then(function(r){ if(!r||!r.base64){ VOXCACHE[key]=null; cb(null); return; }
    var img=new Image(); img.onload=function(){ try{ var man=voxFromImage(img); VOXCACHE[key]=(man.cells.length?man:null); cb(VOXCACHE[key]); }catch(e){ VOXCACHE[key]=null; cb(null); } };
    img.onerror=function(){ VOXCACHE[key]=null; cb(null); }; img.src='data:image/png;base64,'+r.base64;
  }, function(){ VOXCACHE[key]=null; cb(null); }); }
function buildVoxelMesh(sc, man){ var root=new BABYLON.TransformNode('vox',sc), pivot=new BABYLON.TransformNode('vp',sc); pivot.parent=root;
  var Hh=2.0, s=Hh/man.vh, depth=Math.max(2,Math.round(man.vh*0.16)), byC={};
  man.cells.forEach(function(cl){ (byC[cl.c]=byC[cl.c]||[]).push(cl); });
  Object.keys(byC).forEach(function(c){ var mat=avMat(sc,'vx',c), boxes=[];
    byC[c].forEach(function(cl){ var b=BABYLON.MeshBuilder.CreateBox('vb',{width:cl.w*s,height:s,depth:depth*s},sc); b.position.set((cl.x+cl.w/2-man.vw/2)*s,(man.vh-cl.y-0.5)*s,0); boxes.push(b); });
    var mg=(boxes.length>1)?BABYLON.Mesh.MergeMeshes(boxes,true,true,undefined,false,false):boxes[0]; if(mg){ mg.material=mat; mg.parent=pivot; } });
  return {root:root, voxel:true, animate:function(t,mv){ if(mv){ pivot.position.y=Math.abs(Math.sin(t*12))*0.045; pivot.rotation.x=Math.sin(t*12)*0.03; } else { pivot.position.y=Math.sin(t*1.6)*0.01; pivot.rotation.x=0; } }}; }
function makeVoxAvatar(sc, char, cb){ getVoxManifest((char&&char.file)||'', function(man){ if(!man){ cb(null); return; } try{ cb(buildVoxelMesh(sc,man)); }catch(e){ cb(null); } }); }
function build3DRoom(){ if(!controlled||!INT) return; var cv3=document.getElementById('game3d'); var th=roomTheme(INT.theme);
  var engine=new BABYLON.Engine(cv3,true,{preserveDrawingBuffer:false,stencil:false,antialias:true});
  var scene=new BABYLON.Scene(engine); scene.clearColor=new BABYLON.Color4(th.clear[0],th.clear[1],th.clear[2],1);
  var RW=16, RD=12, WH=5;
  var cam=new BABYLON.UniversalCamera('rc',new BABYLON.Vector3(0,3.4,-5.5),scene); cam.fov=0.9; cam.minZ=0.05;
  var hemi=new BABYLON.HemisphericLight('rh',new BABYLON.Vector3(0.2,1,-0.1),scene); hemi.intensity=1.0; hemi.diffuse=new BABYLON.Color3(th.amb[0],th.amb[1],th.amb[2]); hemi.groundColor=new BABYLON.Color3(th.amb[0]*0.4,th.amb[1]*0.4,th.amb[2]*0.4);
  var key=new BABYLON.DirectionalLight('rk',new BABYLON.Vector3(-0.5,-1,0.35),scene); key.position=new BABYLON.Vector3(4,8,-4); key.intensity=0.85;
  var floor=BABYLON.MeshBuilder.CreateGround('rf',{width:RW,height:RD},scene); var fm=new BABYLON.StandardMaterial('rfm',scene); fm.diffuseColor=new BABYLON.Color3(th.floor[0],th.floor[1],th.floor[2]); fm.specularColor=new BABYLON.Color3(0.02,0.02,0.02); floor.material=fm;
  function wall(w,h,x,y,z,ry){ var b=BABYLON.MeshBuilder.CreatePlane('rw',{width:w,height:h},scene); var m=new BABYLON.StandardMaterial('rwm',scene); m.diffuseColor=new BABYLON.Color3(th.wall[0],th.wall[1],th.wall[2]); m.specularColor=new BABYLON.Color3(0,0,0); m.backFaceCulling=false; b.material=m; b.position=new BABYLON.Vector3(x,y,z); if(ry)b.rotation.y=ry; }
  wall(RW,WH,0,WH/2,RD/2,0); wall(RD,WH,-RW/2,WH/2,0,Math.PI/2); wall(RD,WH,RW/2,WH/2,0,Math.PI/2);
  var sz=-RD/2+2.5;
  var avatar=buildAvatarFromRecipe(scene, recipeFor(controlled)); avatar.root.position.set(0,0,sz);   // 2D character → its own avatar3d recipe → 3D

  R3={engine:engine,scene:scene,cam:cam,avatar:avatar,floor:floor,px:0,pz:sz,pyaw:0,camYaw:Math.PI,camPitch:0,camDist:5.5,fp:false,dragging:false,RW:RW,RD:RD,frame:0,furn:[],remotes:{},charMgrs:{},pfx:0,pfz:sz/(RD/2)};
  makeVoxAvatar(scene, controlled, function(av){ if(!R3||!av)return; av.root.position.set(R3.px,0,R3.pz); av.root.rotation.y=R3.pyaw; var old=R3.avatar; R3.avatar=av; disposeAvatar(old); });   // upgrade the placeholder to the sprite-accurate voxel avatar once its pixels arrive
  (INT.furniture||[]).forEach(addRoomFurniture);
  scene.onPointerDown=function(evt,pick){ if(pending&&pick&&pick.hit&&pick.pickedMesh===floor){ var p=pick.pickedPoint; roomPlaceFurniture(p.x/(RW/2),p.z/(RD/2)); } };
  scene.onPointerObservable.add(function(pi){ var e=pi.event; if(!R3)return;   // drag = look around, wheel = zoom the follow camera
    if(pi.type===BABYLON.PointerEventTypes.POINTERDOWN){ if(!pending){ R3.dragging=true; R3._lx=e.clientX; R3._ly=e.clientY; } }
    else if(pi.type===BABYLON.PointerEventTypes.POINTERMOVE){ if(R3.dragging){ R3.camYaw-=(e.clientX-(R3._lx||e.clientX))*0.008; R3.camPitch=Math.max(-0.4,Math.min(0.9,R3.camPitch+(e.clientY-(R3._ly||e.clientY))*0.004)); R3._lx=e.clientX; R3._ly=e.clientY; } }
    else if(pi.type===BABYLON.PointerEventTypes.POINTERUP){ R3.dragging=false; }
    else if(pi.type===BABYLON.PointerEventTypes.POINTERWHEEL){ R3.camDist=Math.max(2.5,Math.min(11,R3.camDist+((e.deltaY>0?1:-1)*0.6))); } });
  engine.runRenderLoop(function(){ var dt=engine.getDeltaTime()/1000; room3DTick(Math.min(0.05,dt||0.016)); scene.render(); });
  document.body.classList.add('room3d'); cv3.width=cv.width; cv3.height=cv.height; engine.resize(); }
function room3DTick(dt){ if(!R3||!controlled) return; R3.frame+=dt; var t=R3.frame;
  var cy=R3.camYaw, fx=-Math.sin(cy), fz=-Math.cos(cy), rx=fz, rz=-fx;   // forward = away from camera; right = up×forward
  var mf=(keys.w||keys.up?1:0)-(keys.s||keys.down?1:0), mr=(keys.d||keys.right?1:0)-(keys.a||keys.left?1:0);
  var dx=fx*mf+rx*mr, dz=fz*mf+rz*mr, moving=!!(mf||mr);
  if(moving){ var L=Math.hypot(dx,dz)||1; dx/=L; dz/=L; R3.px+=dx*6.5*dt; R3.pz+=dz*6.5*dt; R3.pyaw=Math.atan2(dx,dz); controlled.state='walk'; } else controlled.state='idle';
  var hx=R3.RW/2-0.5, hz=R3.RD/2-0.5; R3.px=Math.max(-hx,Math.min(hx,R3.px)); R3.pz=Math.max(-hz,Math.min(hz,R3.pz));
  R3.avatar.root.position.set(R3.px,0,R3.pz); R3.avatar.root.rotation.y=R3.pyaw; if(R3.avatar.animate)R3.avatar.animate(t,moving);
  if(moving&&!R3.dragging){ var want=R3.pyaw+Math.PI, d=((want-R3.camYaw+Math.PI*3)%(Math.PI*2))-Math.PI; R3.camYaw+=d*Math.min(1,dt*2.5); }
  if(R3.fp){ R3.avatar.root.setEnabled(false); var ex=R3.px+Math.sin(R3.pyaw)*0.15, ez=R3.pz+Math.cos(R3.pyaw)*0.15; R3.cam.position.set(ex,1.66,ez); R3.cam.setTarget(new BABYLON.Vector3(R3.px+Math.sin(R3.pyaw)*6, 1.66+R3.camPitch*4, R3.pz+Math.cos(R3.pyaw)*6)); }
  else { R3.avatar.root.setEnabled(true); var dist=R3.camDist, camx=R3.px+Math.sin(R3.camYaw)*dist, camz=R3.pz+Math.cos(R3.camYaw)*dist, camy=3.4+R3.camPitch*3.2;
    camx=Math.max(-R3.RW/2+0.3,Math.min(R3.RW/2-0.3,camx)); camz=Math.max(-R3.RD/2-4,Math.min(R3.RD/2-0.3,camz));   // stay out of the back/side walls; open front lets it trail behind
    R3.cam.position.set(camx,Math.max(1.3,camy),camz); R3.cam.setTarget(new BABYLON.Vector3(R3.px,1.35,R3.pz)); }
  R3.pfx=R3.px/(R3.RW/2); R3.pfz=R3.pz/(R3.RD/2); syncRoomRemotes(dt); }
function syncRoomRemotes(dt){ if(!R3)return; var live={};
  for(var a in REMOTE){ var e=REMOTE[a]; if(e.place!=='interior'||e.building!==INT.id) continue; live[a]=1;
    var rs=R3.remotes[a]; if(!rs){ var av=buildAvatarFromRecipe(R3.scene, recipeFor({file:e.sheet||'',role:roleFromFile(e.sheet||'')})); rs={av:av,frame:0,yaw:0}; R3.remotes[a]=rs;
      makeVoxAvatar(R3.scene, {file:e.sheet||''}, function(v){ if(v&&R3&&R3.remotes[a]===rs){ var old=rs.av; v.root.position.copyFrom(old.root.position); v.root.rotation.y=old.root.rotation.y; rs.av=v; disposeAvatar(old); } }); }
    var wx=(e.tx==null?0:e.tx)*(R3.RW/2), wz=(e.ty==null?0:e.ty)*(R3.RD/2), p=rs.av.root.position;
    var nx=p.x+(wx-p.x)*0.25, nz=p.z+(wz-p.z)*0.25, mv=(Math.abs(wx-p.x)+Math.abs(wz-p.z))>0.03;
    if(mv) rs.yaw=Math.atan2(nx-p.x,nz-p.z); rs.av.root.position.set(nx,0,nz); rs.av.root.rotation.y=rs.yaw;
    rs.frame+=dt; if(rs.av.animate)rs.av.animate(rs.frame,(e.state==='walk')||mv); }
  for(var a2 in R3.remotes){ if(!live[a2]){ disposeAvatar(R3.remotes[a2].av); delete R3.remotes[a2]; } } }
function disposeRoom3D(){ if(!R3)return; try{ R3.engine.stopRenderLoop(); R3.scene.dispose(); R3.engine.dispose(); }catch(e){} R3=null; document.body.classList.remove('room3d'); }

/* ── world generation + droid placement ────────────────────────────────────── */
function autoPlaceDroids(){ CHARS=CHARS.filter(function(c){return c.injected;}); var placed=0,tries=0;
  while(placed<DROIDS.length&&tries<6000){tries++;var gx=rrange(2,WORLD.W-2),gy=rrange(2,WORLD.H-2),i=gy*WORLD.W+gx;
    if(WORLD.tiles[i]===G&&!WORLD.obj[i]&&!CHARS.some(function(c){return Math.round(c.gx)===gx&&Math.round(c.gy)===gy;})){ var d=DROIDS[placed]; CHARS.push(mkChar(d.role,d.file,d.label,gx,gy,false)); placed++; } } }
function mkChar(role,file,label,gx,gy,injected){ return {role:role,file:file,label:label,img:(droidImg[role]||getImg(file)),gx:gx,gy:gy,facing:'down',state:'idle',frame:0,tgt:null,injected:!!injected,sx:1,sy:1,flip:false,jz:0,jvel:0,rz:null}; }
function curParams(){return {seed:+seedI.value|0,mw:+msz.value,mh:+msz.value,wg:+wg.value,wf:+wf.value,ww:+ww.value,td:+td.value,bd:+bd.value,rc:+rc.value,bT:+bT.value,bS:+bS.value,bD:+bD.value,bV:+bV.value};}
function fitView(){ if(!WORLD)return; autoFit=true; staticBake(); var s=Math.min(cv.width/Math.max(1,worldW), cv.height/Math.max(1,worldH))*0.98; scale=Math.max(0.08,Math.min(8,scale*s)); panX=0;panY=0; staticBake(); frame(); }   // zoom so the WHOLE world fits the viewport (big maps no longer run off the edges); re-enables auto-fit-on-resize
function doGenerate(save){ WORLD=generateWorld(curParams()); if(!CHARS.length) autoPlaceDroids(); fitView(); if(save&&CAN_EDIT){saveWorld();savePlacements();saveMaps();say('[STUDIO] New terrain — your placed assets are kept.','ok');} }   // keeps OBJECTS + characters so Generate never deletes built work; auto-fits so the new world is fully visible

/* ── persistence ──────────────────────────────────────────────────────────── */
function readJson(path){ if(bridgeFs()) return window.Concierge.fs.read(path).then(function(r){try{return r&&r.content?JSON.parse(r.content):null;}catch(e){return null;}}).catch(function(){return null;}); return fetch(path).then(function(r){return r.ok?r.json():null;}).catch(function(){return null;}); }
function writeJson(path,obj){ DIRTY=true; refreshUpdate(); if(bridgeFs()) return window.Concierge.fs.write(path,JSON.stringify(obj)).catch(function(){}); return Promise.resolve(); }
function saveWorld(){ if(WORLD) writeJson('world.json',WORLD); }
function savePlacements(){ writeJson('placements.json',{format:3,droids:CHARS.filter(function(c){return !c.injected;}).map(function(c){return {role:c.role,gx:c.gx,gy:c.gy,facing:c.facing,sx:c.sx,sy:c.sy,flip:!!c.flip};})}); }
function saveMaps(){ saveWorld(); writeJson('maps.json',{format:3,objects:OBJECTS.map(function(o){return {file:o.file,gx:o.gx,gy:o.gy,ax:o.ax,sx:o.sx,sy:o.sy,flip:!!o.flip,kind:o.kind,media:o.media,footw:o.footw,footh:o.footh};}),characters:CHARS.filter(function(c){return c.injected;}).map(function(c){return {file:c.file,role:c.role,label:c.label,gx:c.gx,gy:c.gy,media:c.media,sx:c.sx,sy:c.sy,flip:!!c.flip};})}); }   // persist the world alongside maps so a reload restores the EXACT terrain + every placed asset
function refreshUpdate(){var b=document.getElementById('updateBtn');if(b)b.disabled=!(CAN_EDIT&&DIRTY);}

/* ── input: pan vs click; click selects a droid or places a pending asset ──── */
var down=null, moved=false, grab=null;
var designMode=false, brush='grass', painting=false, strokeTiles={};
function MX(e,rc){ return (e.clientX-rc.left)*(cv.width/Math.max(1,rc.width)); }   // CSS-px click → canvas backing px (canvas is CSS-stretched, so scale input to match)
function MY(e,rc){ return (e.clientY-rc.top)*(cv.height/Math.max(1,rc.height)); }
function tileAt(e){ var rc=cv.getBoundingClientRect(), off=blitOffset(); var mx=MX(e,rc)-off.x-worldOX, my=MY(e,rc)-off.y-worldOY; var t=screenToTile(mx/scale, my/scale + SPRITE*0.72); return {gx:Math.round(t[0]),gy:Math.round(t[1])}; }   // +0.72·SPRITE: tiles are drawn with their top-face ABOVE the projection anchor, so shift the pick down onto the diamond under the cursor
function paintAt(e){ if(!WORLD)return; var p=tileAt(e); if(p.gx<0||p.gy<0||p.gx>=WORLD.W||p.gy>=WORLD.H)return; var i=p.gy*WORLD.W+p.gx;
  if(brush==='mountain'||brush==='lower'){ if(!WORLD.elev)WORLD.elev=new Array(WORLD.W*WORLD.H).fill(0); if(strokeTiles[i])return; strokeTiles[i]=1;   // one elevation step per tile per drag-stroke (click again to keep raising)
    WORLD.elev[i]=brush==='mountain'?Math.min(8,(WORLD.elev[i]||0)+1):Math.max(0,(WORLD.elev[i]||0)-1); }
  else if(brush==='tree'){ if(WORLD.tiles[i]!==W) WORLD.obj[i]={k:TREE,v:ri(1000)}; }   // v modulo the tile's biome tree/bush count at draw
  else if(brush==='bush'){ if(WORLD.tiles[i]!==W) WORLD.obj[i]={k:BUSH,v:ri(1000)}; }
  else if(brush==='eraser'){ WORLD.obj[i]=null; }
  else if(brush.indexOf('bio_')===0){ if(!WORLD.biome||WORLD.biome.length!==WORLD.W*WORLD.H)WORLD.biome=new Array(WORLD.W*WORLD.H).fill(0); WORLD.biome[i]=({bio_temperate:0,bio_snow:1,bio_desert:2,bio_volcanic:3})[brush]; }   // paint a region's theme; tile kind is unchanged
  else { var kind={grass:G,forest:F,water:W,road:R}[brush]; if(kind!=null){ WORLD.tiles[i]=kind; if(kind===W) WORLD.obj[i]=null; } }
  staticBake(); frame(); }
function clickToTile(e){ var rc=cv.getBoundingClientRect(), off=blitOffset(); var mx=MX(e,rc)-off.x-worldOX, my=MY(e,rc)-off.y-worldOY; var t=screenToTile(mx/scale, my/scale + SPRITE*0.72); return {gx:snap(t[0]),gy:snap(t[1])}; }   // same top-face pick correction as tileAt
function charAt(e){ var rc=cv.getBoundingClientRect(), mx=MX(e,rc), my=MY(e,rc), best=null,bd=-1e9;
  for(var i=0;i<CHARS.length;i++){var c=CHARS[i]; if(c._sx==null)continue; if(mx>=c._sx-c._w/2&&mx<=c._sx+c._w/2&&my>=c._sy-c._h-30*scale&&my<=c._sy){ var d=depthOf(c.gx,c.gy); if(d>bd){bd=d;best=c;} }} return best; }
function propHit(e){ var rc=cv.getBoundingClientRect(), off=blitOffset(); var ox2=MX(e,rc)-off.x, oy2=MY(e,rc)-off.y, best=null,bd=-1e9;
  for(var i=0;i<OBJECTS.length;i++){var p=OBJECTS[i]; if(p._ow==null)continue; if(ox2>=p._ox&&ox2<=p._ox+p._ow&&oy2>=p._oy&&oy2<=p._oy+p._oh){ var d=p._depth!=null?p._depth:depthOf(p.gx,p.gy); if(d>bd){bd=d;best=p;} }} return best; }
function hitAsset(e){ var ch=charAt(e); if(ch)return{item:ch,type:'char'}; var pr=propHit(e); if(pr)return{item:pr,type:'prop'}; return null; }
cv.addEventListener('mousedown',function(e){ if(MODE==='interior'){ if(pending&&e.button===0) placeInteriorAsset(e); return; } if(designMode&&CAN_EDIT&&e.button===0){ painting=true; strokeTiles={}; paintAt(e); return; }
  if(e.shiftKey&&e.button===0&&CAN_EDIT){ var m0=marqXY(e); MARQ={x0:m0.x,y0:m0.y,x1:m0.x,y1:m0.y,fill:!!pending}; frame(); return; }   // SHIFT+drag sweeps a region: fills it with the pending inject, or multi-selects placed assets
  down={x:e.clientX,y:e.clientY,px:panX,py:panY}; moved=false; grab=null; if(!pending&&CAN_EDIT){ var h=hitAsset(e); if(h)grab=(h.type==='prop'&&MSEL.length>1&&MSEL.indexOf(h.item)>=0)?{type:'multi',items:MSEL.slice(),origins:MSEL.map(function(o){return {gx:o.gx,gy:o.gy};}),startT:clickToTile(e)}:h; } });   // grabbing a multi-selected asset drags the whole group
window.addEventListener('mousemove',function(e){ if(painting){ paintAt(e); return; } if(MARQ){ var mm=marqXY(e); MARQ.x1=mm.x; MARQ.y1=mm.y; frame(); return; } if(!down)return; var dx=e.clientX-down.x,dy=e.clientY-down.y; if(!moved&&Math.abs(dx)+Math.abs(dy)>4)moved=true; if(!moved)return;
  if(grab&&grab.type==='multi'){ var tm=clickToTile(e), mdx=tm.gx-grab.startT.gx, mdy=tm.gy-grab.startT.gy;   // group drag: every selected asset moves by the same grid-snapped delta
    for(var qi=0;qi<grab.items.length;qi++){ var q=grab.items[qi], qo=grab.origins[qi]; q.gx=Math.max(0,Math.min(WORLD.W-1,qo.gx+mdx)); q.gy=Math.max(0,Math.min(WORLD.H-1,qo.gy+mdy)); if(q.road)normalizeRoadSize(q); }
    autoTileWalls(); staticBake(); frame(); return; }
  if(grab){ var t=clickToTile(e), whole=grab.type==='prop'&&isRoadAsset(grab.item.file,grab.item.kind,grab.item.media); if(whole){ grab.item.gx=Math.round(t.gx);grab.item.gy=Math.round(t.gy);normalizeRoadSize(grab.item); } else { grab.item.gx=Math.max(0,Math.min(WORLD.W-1,t.gx)); grab.item.gy=Math.max(0,Math.min(WORLD.H-1,t.gy)); } if(grab.type==='prop'){autoTileWalls();staticBake();} frame(); }
  else { autoFit=false; var rc=cv.getBoundingClientRect(); panX=down.px+dx*(cv.width/Math.max(1,rc.width)); panY=down.py+dy*(cv.height/Math.max(1,rc.height)); frame(); } });
window.addEventListener('mouseup',function(e){ if(MODE==='interior')return; if(painting){ painting=false; saveWorld(); saveMaps(); frame(); return; } if(MARQ){ finishMarquee(); return; } if(!down)return; var wasClick=!moved, g=grab; down=null; grab=null;
  if(g&&moved){ if(g.type==='multi'){ autoTileWalls(); staticBake(); saveMaps(); frame(); return; } if(g.type==='prop'){ autoTileWalls(); staticBake(); saveMaps(); selectProp(g.item); } else { if(g.item.injected)saveMaps(); else savePlacements(); selectChar(g.item); } frame(); return; }
  if(wasClick) onClick(e); });
function onClick(e){
  if(MODE==='interior')return;   // inside a room, clicks don't drive the iso world (no deselecting the avatar you're controlling)
  if(MSEL.length>1&&!pending){ var prm=propHit(e); if(prm&&MSEL.indexOf(prm)>=0)return; MSEL=[]; }   // click a group member = keep the group; click elsewhere = drop it and select normally
  if(pending){ var tt=clickToTile(e); if(tt.gx>=0&&tt.gy>=0&&tt.gx<WORLD.W&&tt.gy<WORLD.H) placePending(tt.gx,tt.gy); return; }
  var ch=charAt(e); if(ch){ controlled=ch; selectChar(ch); ch.state='idle'; followControlledCamera(1); say('[CONTROL] Controlling '+(ch.label||ch.role)+' — WASD move · SPACE jump/climb · Esc release.','ok'); requestFrame(); frame(); return; }
  var pr=propHit(e); if(pr){ selectProp(pr); return; }
  if(controlled){controlled=null;savePlacements();} deselect(); frame();
}
/* ── selection + size panel (stretch X/Y, remove) ─────────────────────────── */
var selected=null;
function gid(id){return document.getElementById(id);}
function showSize(){ var it=selected&&selected.item; if(!it){document.body.classList.remove('has-sel');return;} document.body.classList.add('has-sel');
  var road=selected.type==='prop'&&isRoadAsset(it.file,it.kind,it.media); if(road)normalizeRoadSize(it);
  gid('sizeName').textContent=(it.label||String(it.file||'asset').split('/').pop().replace(/\.[a-z0-9]+$/i,'')).toUpperCase();
  gid('sxR').value=it.sx||1; gid('syR').value=it.sy||1; gid('sxV').textContent=road?(it.footw+' tiles'):(+(it.sx||1)).toFixed(2); gid('syV').textContent=road?(it.footh+' tiles'):(+(it.sy||1)).toFixed(2); }
function clearTeamPicks(){ for(var i=0;i<CHARS.length;i++) CHARS[i]._teamPick=false; }
function updateTeamButton(){ var b=gid('teamBtn'); if(b)b.textContent=TEAM?('★ '+TEAM.name):'★ TEAM'; }
function selectProp(p){ clearTeamPicks(); selected={type:'prop',item:p}; showSize(); frame(); }
function selectChar(c){ selected={type:'char',item:c}; c._teamPick=true; showSize(); frame(); }
function deselect(){ selected=null; MSEL=[]; clearTeamPicks(); document.body.classList.remove('has-sel'); }
/* ── multi-select + region fill (SHIFT+drag) ─────────────────────────────── */
var MSEL=[], MARQ=null;   // multi-selected placed assets + the live marquee rect (screen-space, blit-offset-less coords)
function marqXY(e){ var rc=cv.getBoundingClientRect(), off=blitOffset(); return {x:MX(e,rc)-off.x, y:MY(e,rc)-off.y}; }
function showSizeMulti(){ document.body.classList.add('has-sel'); gid('sizeName').textContent=MSEL.length+' ASSETS'; gid('sxR').value=1; gid('syR').value=1; gid('sxV').textContent='—'; gid('syV').textContent='—'; }
function groupSize(axis,value){ for(var i=0;i<MSEL.length;i++){ var it=MSEL[i]; if(it.road)continue; it[axis==='x'?'sx':'sy']=+value; } gid(axis==='x'?'sxV':'syV').textContent=(+value).toFixed(2); staticBake(); saveMaps(); frame(); }
function groupCopy(){ var clones=[]; for(var i=0;i<MSEL.length;i++){ var it=MSEL[i], o={}; for(var k in it){ if(it.hasOwnProperty(k)&&k.charAt(0)!=='_'&&k!=='uid') o[k]=it[k]; }   // clone keeps the loaded art (cv) so the copy draws instantly
    o.gx=Math.max(0,Math.min(WORLD.W-1,it.gx+1)); o.gy=Math.max(0,Math.min(WORLD.H-1,it.gy+1)); if(o.road)normalizeRoadSize(o); OBJECTS.push(o); clones.push(o); }
  MSEL=clones; autoTileWalls(); staticBake(); saveMaps(); showSizeMulti(); say('[STUDIO] Copied '+clones.length+' assets (offset one tile) — drag any one to move the group.','ok'); frame(); }
function finishMarquee(){ var m=MARQ; MARQ=null; var x0=Math.min(m.x0,m.x1),x1=Math.max(m.x0,m.x1),y0=Math.min(m.y0,m.y1),y1=Math.max(m.y0,m.y1);
  if(x1-x0<6&&y1-y0<6){ frame(); return; }   // a shift-click, not a sweep
  if(m.fill&&pending){ fillRegion(x0,y0,x1,y1); return; }
  var hits=[]; for(var i=0;i<OBJECTS.length;i++){ var p=OBJECTS[i]; if(p._ox==null)continue; var cxp=p._ox+p._ow/2, cyp=p._oy+p._oh; if(cxp>=x0&&cxp<=x1&&cyp>=y0&&cyp<=y1) hits.push(p); }   // an asset is "in" the sweep if its base point is
  if(!hits.length){ deselect(); frame(); return; }
  if(hits.length===1){ selectProp(hits[0]); return; }
  selected=null; MSEL=hits; showSizeMulti(); say('[STUDIO] '+hits.length+' assets selected — drag any one to move the group · COPY duplicates · REMOVE deletes · ✓ DONE clears.','ok'); frame(); }
function fillRegion(x0,y0,x1,y1){ var f=pending.file, kind=pending.kind, media=pending.media;
  if(media&&media.animations){ say('[STUDIO] Fill places props/tiles — characters are placed one at a time.','warn'); frame(); return; }
  var cs=[[x0,y0],[x1,y0],[x0,y1],[x1,y1]], mnx=1e9,mny=1e9,mxx=-1e9,mxy=-1e9;
  for(var i=0;i<4;i++){ var t=screenToTile((cs[i][0]-worldOX)/scale,(cs[i][1]-worldOY)/scale + SPRITE*0.72); mnx=Math.min(mnx,t[0]); mxx=Math.max(mxx,t[0]); mny=Math.min(mny,t[1]); mxy=Math.max(mxy,t[1]); }
  var placed=0, cap=600, capped=false;   // fill every whole tile whose centre falls inside the swept rectangle (WYSIWYG on the iso diamond)
  for(var gy=Math.max(0,Math.floor(mny));gy<=Math.min(WORLD.H-1,Math.ceil(mxy))&&!capped;gy++)
    for(var gx=Math.max(0,Math.floor(mnx));gx<=Math.min(WORLD.W-1,Math.ceil(mxx));gx++){
      var pp=projOff(gx,gy); if(pp[0]<x0||pp[0]>x1||pp[1]<y0||pp[1]>y1)continue;
      if(placed>=cap){ capped=true; break; }
      addProp(f,gx,gy,false,undefined,undefined,undefined,kind,media); placed++; }
  pending=null; document.body.classList.remove('placing');
  getImg(f,function(){ autoTileWalls(); staticBake(); saveMaps(); frame(); });   // queued after the fill's own loads → bake+save once, when the art is in
  say('[STUDIO] Filled '+placed+' tiles with '+String(f).split('/').pop()+(capped?' (capped at '+cap+' — sweep a smaller area for more)':'')+'.','ok'); frame(); }
function pickedChars(){ var out=[]; for(var i=0;i<CHARS.length;i++) if(CHARS[i]._teamPick) out.push(CHARS[i]); if(selected&&selected.type==='char'&&out.indexOf(selected.item)<0) out.push(selected.item); return out; }
function charName(c){ return c.label||c.role||String(c.file||'char').split('/').pop().replace(/\.[a-z0-9]+$/i,''); }
function openTeamDialog(){
  var members=pickedChars(); if(members.length<2){ say('[TEAM] Select two or more characters first.','warn'); return; }
  var old=document.getElementById('teamDlg'); if(old)old.remove();
  var dlg=document.createElement('div'); dlg.id='teamDlg'; dlg.style.cssText='position:fixed;left:50%;top:50%;transform:translate(-50%,-50%);z-index:99999;background:rgba(12,10,5,.96);color:#ece0c0;border:2px solid #6e5320;border-radius:8px;padding:14px;min-width:260px;font:16px VT323,ui-monospace,monospace;box-shadow:0 18px 50px rgba(0,0,0,.5)';
  dlg.innerHTML='<div style="color:#f1d97e;margin-bottom:8px">Name team</div><input id="teamNameI" style="width:100%;box-sizing:border-box;background:#1c160a;color:#f1d97e;border:1px solid #6e5320;border-radius:5px;padding:7px 8px;font:16px VT323,monospace" value="Team '+TEAM_SEQ+'"><div style="display:flex;gap:8px;justify-content:flex-end;margin-top:10px"><button id="teamCancel" class="ctl">Cancel</button><button id="teamCreate" class="ctl">Create</button></div>';
  document.body.appendChild(dlg); var input=document.getElementById('teamNameI'); input.focus(); input.select();
  function done(ok){ var name=(input.value||('Team '+TEAM_SEQ)).trim()||('Team '+TEAM_SEQ); dlg.remove(); if(!ok)return; createTeam(name,members); }
  document.getElementById('teamCancel').onclick=function(){done(false);};
  document.getElementById('teamCreate').onclick=function(){done(true);};
  input.onkeydown=function(e){ if(e.key==='Enter')done(true); else if(e.key==='Escape')done(false); };
}
function createTeam(name,members){
  var leader=(controlled&&members.indexOf(controlled)>=0)?controlled:members[0];
  members=[leader].concat(members.filter(function(c){return c!==leader;})); TEAM={name:name,members:members}; TEAM_SEQ++;
  for(var i=0;i<CHARS.length;i++){ CHARS[i].teamName=members.indexOf(CHARS[i])>=0?name:null; CHARS[i]._teamPick=false; }
  controlled=leader; followControlledCamera(1); updateTeamButton(); say('[TEAM] '+name+' formed: '+members.map(charName).join(' → '),'ok'); requestFrame(); frame();
}
function applySize(){ if(!selected)return; if(selected.type==='prop'&&isRoadAsset(selected.item.file,selected.item.kind,selected.item.media))normalizeRoadSize(selected.item); if(selected.type==='prop')staticBake(); frame(); if(selected.type==='prop'||selected.item.injected)saveMaps(); else savePlacements(); }
function setSelectedSize(axis,value){ if(!selected)return; var it=selected.item, road=selected.type==='prop'&&isRoadAsset(it.file,it.kind,it.media); if(road){ var foot=roadFootFromScale(value,axis==='x'?it.footw:it.footh); if(axis==='x'){it.footw=foot;it.sx=roadScaleFromFoot(foot);} else {it.footh=foot;it.sy=roadScaleFromFoot(foot);} normalizeRoadSize(it); showSize(); } else { it[axis==='x'?'sx':'sy']=+value; gid(axis==='x'?'sxV':'syV').textContent=(+value).toFixed(2); } applySize(); }
gid('sxR').addEventListener('input',function(){ if(MSEL.length>1){ groupSize('x',this.value); return; } setSelectedSize('x',this.value); });
gid('syR').addEventListener('input',function(){ if(MSEL.length>1){ groupSize('y',this.value); return; } setSelectedSize('y',this.value); });
gid('flipBtn').addEventListener('click',function(){ if(MSEL.length>1){ for(var i=0;i<MSEL.length;i++) if(!MSEL[i].road) MSEL[i].flip=!MSEL[i].flip; staticBake(); saveMaps(); frame(); return; } if(!selected)return; selected.item.flip=!selected.item.flip; applySize(); });
gid('copyBtn').addEventListener('click',function(){ if(MSEL.length>1&&WORLD){ groupCopy(); return; } if(!selected||!WORLD)return;   // duplicate the selected asset one tile over, then select the copy so it can be dragged/stacked
  var it=selected.item, cx=Math.round(it.gx), cy=Math.round(it.gy);
  var ngx=Math.max(0,Math.min(WORLD.W-1,cx+1)), ngy=Math.max(0,Math.min(WORLD.H-1,cy+1));
  if(ngx===cx&&ngy===cy){ ngx=Math.max(0,cx-1); }   // at the map edge, offset the other way so the copy isn't hidden exactly on top
  if(selected.type==='prop'){ addProp(it.file, ngx, ngy, true, it.sx, it.sy, it.flip, it.kind, it.media, it.footw, it.footh); }   // addProp loads, pushes, selects the copy + saves
  else { if(!it.injected){ say('[STUDIO] Residents can not be copied.','warn'); return; } var nc=mkChar(it.role,it.file,it.label,ngx,ngy,true); nc.media=it.media; nc.sx=it.sx; nc.sy=it.sy; nc.flip=!!it.flip; CHARS.push(nc); getImg(it.file,function(){frame();}); saveMaps(); selectChar(nc); say('[STUDIO] Copied — drag to move.','ok'); frame(); } });
gid('deselBtn').addEventListener('click',function(){ deselect(); frame(); });
gid('teamBtn').addEventListener('click',openTeamDialog);
gid('delBtn').addEventListener('click',function(){ if(MSEL.length>1){ var n=MSEL.length; for(var i=0;i<MSEL.length;i++){ var ix=OBJECTS.indexOf(MSEL[i]); if(ix>=0)OBJECTS.splice(ix,1); } deselect(); autoTileWalls(); staticBake(); saveMaps(); say('[STUDIO] Removed '+n+' assets.','ok'); frame(); return; } if(!selected)return;
  if(selected.type==='prop'){ var i=OBJECTS.indexOf(selected.item); if(i>=0)OBJECTS.splice(i,1); autoTileWalls(); staticBake(); saveMaps(); say('[STUDIO] Removed asset.','ok'); }
  else { if(!selected.item.injected){ say('[STUDIO] Residents can not be removed.','warn'); return; } var j=CHARS.indexOf(selected.item); if(j>=0){ if(controlled===selected.item)controlled=null; CHARS.splice(j,1); } saveMaps(); say('[STUDIO] Removed character.','ok'); }
  deselect(); frame(); });
window.addEventListener('keydown',function(e){ if(document.body.classList.contains('workshop')||/^(input|select|textarea)$/i.test((e.target&&e.target.tagName)||''))return;   // the Workshop editor + form fields own the keyboard
  var n={KeyW:'w',KeyA:'a',KeyS:'s',KeyD:'d',ArrowUp:'up',ArrowDown:'down',ArrowLeft:'left',ArrowRight:'right'}[e.code];
  if(e.code==='KeyE'){ if(MODE==='interior'){ if(R3||Math.abs(INT.px-INT.doorX*INT.W)<160) exitInterior(); else say('[INSIDE] Head to the EXIT door to leave (E).','sys'); } else if(DRIVE){ exitVehicle(); } else if(nearDoor){ if(isVehicle(nearDoor)) boardVehicle(nearDoor); else if(isWorkshopBuilding(nearDoor)) wkOpen(); else enterInterior(nearDoor); } e.preventDefault(); return; }   // E: enter building · open the designated Workshop · board vehicle
  if(e.code==='KeyV'){ if(MODE==='interior'&&R3){ R3.fp=!R3.fp; say('[VIEW] '+(R3.fp?'first-person':'third-person'),'ok'); } e.preventDefault(); return; }   // toggle first/third-person inside a 3D building
  if(e.code==='Space'){ if(DRIVE){ e.preventDefault(); return; } if(MODE==='interior'){ if(INT.onGround){ INT.vy=-1180; INT.onGround=false; requestFrame(); } e.preventDefault(); return; } if(controlled){ if(!((controlled.jz||0)>0)&&!((controlled.jvel||0)>0)){ controlled.jvel=300*scale; requestFrame(); } e.preventDefault(); } return; }   // jump (interior: platform hop · iso: ledge hop)
  if(n){ if(MODE==='interior'){ keys[n]=true; e.preventDefault(); requestFrame(); return; } if(!controlled)return; keys[n]=true; e.preventDefault(); requestFrame(); }
  else if(e.code==='Escape'){ if(MODE==='interior'){ exitInterior(); return; } if(controlled){controlled=null;savePlacements();frame();} if(pending){pending=null;document.body.classList.remove('placing');say('[STUDIO] Inject cancelled.','sys');} if(MSEL.length){deselect();frame();} } });
window.addEventListener('keyup',function(e){ var n={KeyW:'w',KeyA:'a',KeyS:'s',KeyD:'d',ArrowUp:'up',ArrowDown:'down',ArrowLeft:'left',ArrowRight:'right'}[e.code]; if(n)keys[n]=false; });
cv.addEventListener('wheel',function(e){e.preventDefault();if(MODE==='interior')return;autoFit=false;scale=Math.max(0.08,Math.min(8,scale*(e.deltaY<0?1.1:0.9)));staticBake();frame();},{passive:false});

/* ── injection ────────────────────────────────────────────────────────────── */
function beginPlace(file,kind,media){ pending={file:file,kind:kind,media:media}; document.body.classList.add('placing');
  getImg(file+(/[?]/.test(file)?'':'?trim=1'),function(){ requestFrame(); }); // preload (host trims)
  // also fetch ground-contact column for props
  if(window.Concierge&&window.Concierge.rpc){ window.Concierge.rpc('asset.anchor',{file:file}).then(function(r){ if(pending&&pending.file===file)pending.ax=(r&&r.ax>=0&&r.ax<=1)?r.ax:0.5; },function(){}); }
  say('[STUDIO] Click a tile to place '+String(file).split('/').pop()+'.','warn'); }
function placePending(gx,gy){ var f=pending.file;
  if(isRoadAsset(f,pending.kind,pending.media)){ addProp(f, Math.round(gx), Math.round(gy), true, undefined, undefined, undefined, 'road', pending.media); pending=null; document.body.classList.remove('placing'); frame(); return; }
  if(pending.media&&pending.media.animations){ // injected character (sprite sheet — not trimmed)
    var ch=mkChar(pending.media.name||'char', f, String(pending.media.name||'character').toUpperCase(), gx, gy, true); ch.media=pending.media; CHARS.push(ch); getImg(f,function(){frame();}); saveMaps(); say('[STUDIO] Placed character — click it to control.','ok'); requestFrame(); }
  else { addProp(f, gx, gy, true, undefined, undefined, undefined, pending.kind, pending.media); }
  pending=null; document.body.classList.remove('placing'); frame(); }

/* ── AI control hook (host/agent drives a droid) ──────────────────────────── */
function residentByRole(role){ role=(role||'').toLowerCase(); for(var i=0;i<CHARS.length;i++){ if(!CHARS[i].injected && (CHARS[i].role||'').toLowerCase().indexOf(role)!==-1) return CHARS[i]; } return null; }
window.coworkMoveResident=function(role,gx,gy){ var c=residentByRole(role)||CHARS[0]; if(!c||!WORLD)return false; c.tgt={gx:Math.max(0,Math.min(WORLD.W-1,gx)),gy:Math.max(0,Math.min(WORLD.H-1,gy))}; requestFrame(); return true; };
window.coworkSetResidentState=function(role,state){ var c=residentByRole(role); if(c){c.state=state||'idle';c.frame=0;requestFrame();} };

/* ── caps + residents + injection events (host) ───────────────────────────── */
function applyCaps(caps){ if(!caps)return; CAN_EDIT=!!caps.can_edit; document.body.classList.toggle('can-edit',CAN_EDIT); refreshUpdate();
  if(CAN_EDIT&&!applyCaps._h){applyCaps._h=1;setTimeout(function(){say('[STUDIO] Generate a world, click a droid to drive it, or ⊕ Inject assets.','ok');},700);} }
function setResidents(residents){ ['librarian','builder','auditor'].forEach(function(role){var el=document.querySelector('.res[data-role="'+role+'"]');if(!el)return;var m=(residents||[]).find(function(r){return(((r.city_role||r.role||'')+'').toLowerCase().indexOf(role)!==-1);});if(m){var who=el.querySelector('.who');if(who&&m.name)who.textContent=m.name;el.classList.toggle('off',m.online===false);
  var c=residentByRole(role); if(c){ var busy=!!(m.busy||m.active||m.working); if(busy&&c.state!=='walk'&&!c.tgt){c.state='work';requestFrame();} else if(!busy&&c.state==='work'){c.state='idle';c.frame=0;} } }}); }
(function(){ var C=window.Concierge; if(!C||!C.onEvent)return; C.onEvent(function(ev){ if(!ev)return;
  if(ev.type==='capabilities'){applyCaps(ev);return;}
  if(ev.type==='resident_status'&&ev.residents){setResidents(ev.residents);return;}
  if(ev.type==='resident_goto'&&ev.role){ window.coworkMoveResident(ev.role,ev.gx,ev.gy); return; }
  if(ev.type==='resident_move'&&ev.role){ var c=residentByRole(ev.role); if(c){c.tgt={gx:Math.max(0,Math.min(WORLD.W-1,c.gx+(ev.dx||0))),gy:Math.max(0,Math.min(WORLD.H-1,c.gy+(ev.dy||0)))};requestFrame();} return; }
  if(ev.type==='asset_injected'&&ev.file){ beginPlace(ev.file, ev.kind||(ev.media&&ev.media.kind), ev.media); return; }
}); })();

/* ── controls ─────────────────────────────────────────────────────────────── */
function syncVals(){ [['msz','mszv'],['bT','bTv'],['bS','bSv'],['bD','bDv'],['bV','bVv'],['wg','wgv'],['wf','wfv'],['ww','wwv'],['td','tdv'],['bd','bdv'],['rc','rcv']].forEach(function(p){var e=document.getElementById(p[0]),v=document.getElementById(p[1]);if(e&&v)v.textContent=e.value;}); }
function applyParamsToUI(p){ if(!p)return; var set=function(id,v){var e=document.getElementById(id);if(e&&v!=null)e.value=v;}; set('seedI',p.seed);set('msz',p.mw);set('wg',p.wg);set('wf',p.wf);set('ww',p.ww);set('td',p.td);set('bd',p.bd);set('rc',p.rc);set('bT',p.bT);set('bS',p.bS);set('bD',p.bD);set('bV',p.bV); syncVals(); }
document.getElementById('genBtn').addEventListener('click',function(){doGenerate(true);});
document.getElementById('seedBtn').addEventListener('click',function(){seedI.value=(Math.random()*1e9|0);doGenerate(true);});
document.getElementById('injectBtn').addEventListener('click',function(){ if(window.Concierge&&window.Concierge.rpc){window.Concierge.rpc('assets.open',{});} else say('[STUDIO] Open Studio → Inject Asset to add assets.','warn'); });
document.getElementById('autoBtn').addEventListener('click',function(){ autoTile=!autoTile; this.textContent=autoTile?'⊞ AUTOTILE':'⊞ AUTOTILE: OFF'; if(autoTile){autoTileWalls();staticBake();} frame(); say('[STUDIO] Wall auto-tiling '+(autoTile?'ON — walls orient to connect.':'OFF — use ⇋ Flip manually.'),'ok'); });
document.getElementById('designBtn').addEventListener('click',function(){ designMode=!designMode; document.body.classList.toggle('design',designMode); this.textContent=designMode?'✎ DESIGN: ON':'✎ DESIGN'; if(designMode){ controlled=null; deselect(); say('[STUDIO] Design mode — pick a brush, click/drag to paint terrain & decoration. Right-click erases a tile.','ok'); } frame(); });
/* ── in-game 2D asset editor (Workshop — HOMESTEAD_IN_GAME_WORKSHOP_PLAN.md, 2D authoring) ─────── */
var WK={type:null};
var WORKSHOP_ID=null;   // the player designates ANY building on their map as the Workshop; entering it opens the AI build screen
function isWorkshopBuilding(b){ return !!(WORKSHOP_ID && isBuildingObj(b) && buildingId(b)===WORKSHOP_ID); }
function saveWorkshop(){ writeJson('workshop.json',{id:WORKSHOP_ID}); }
var WK_TYPE_LIST=[['vehicle','Vehicle'],['character','Character'],['building','Building'],['prop','Prop'],['furniture','Furniture'],['decoration','Decoration'],['block','Block'],['floor','Floor / Terrain']];
var WK_ISO_HEAD="Make an ISOMETRIC GAME ASSET for a 2:1 iso grid (80x40 px tiles). Output a PNG, 8-bit RGBA, FULLY TRANSPARENT background (no panel, no backdrop) and NO baked drop shadow. 32-bit clean pixel art: crisp pixels (no blur, no anti-aliased fuzz, no photographic gradients), a 1px dark outline, light from the top-left. Draw NOTHING but the asset — no text, numbers, labels, borders or grid lines.";
var WK_SHEET_RULE="COMPLETE ANIMATED SPRITE SHEET (mandatory — a single-frame or partial sheet is NOT acceptable). One PNG, 768x400 px, a uniform grid of 12 columns x 5 rows (each cell exactly 64x80 px). The 5 rows are five full directions/states; EACH row is a complete 12-frame looping animation cycle with frame 0 = the resting pose. Draw ALL 60 cells — fill every row's cycle, never leave a cell blank. The SAME subject in every frame: identical design, colours, proportions, scale and gear — only the pose changes. Feet/base on a consistent baseline near the bottom of every cell (no vertical drift).";
var WK_SPEC={
  prop:"TYPE: PROP / OBJECT. One single 3/4 isometric facing. Content-tight silhouette; the BOTTOM-MOST opaque row is the ground contact (draw the real foot/base as the lowest pixels). Base spans about ONE tile wide.",
  furniture:"TYPE: FURNITURE. One single 3/4 isometric facing; base = the bottom-most opaque row, about one tile wide. Reads well on the iso map and inside a room.",
  decoration:"TYPE: DECORATION. One single 3/4 isometric facing, content-tight, base at the bottom-most opaque row, about one tile wide.",
  block:"TYPE: BLOCK. A single isometric CUBE / SLAB at 2:1 — a diamond TOP face plus the two visible SIDE faces below it. Content-tight, base at the bottom.",
  building:"TYPE: BUILDING. A large 3/4 isometric building; the base spans several tiles, the bottom-most opaque row is the ground contact, doors and details in the same 3/4 view. You may also provide a rear view named the same with a _back suffix.",
  floor:"TYPE: FLOOR / GROUND TILE. Draw ONLY a 2:1 diamond TOP face that fills the FULL tile width and is about HALF as tall (64 wide -> ~32 tall), top vertex at the canvas top, transparent everywhere else, so the tiles interlock seamlessly edge-to-edge with no gaps.",
  character:"TYPE: CHARACTER. "+WK_SHEET_RULE+" Rows top-to-bottom: DOWN (facing the viewer), UP (facing away), LEFT profile, RIGHT profile, WORK (the character's job/action). A 3/4 isometric pixel-art figure.",
  vehicle:"TYPE: VEHICLE. "+WK_SHEET_RULE+" Rows top-to-bottom: DOWN (driving toward the viewer), UP (driving away), LEFT, RIGHT, and a 5th IDLE/parked row. Frame 0 of each row = parked; the 12 frames are the driving animation (wheels/treads turning). 3/4 isometric view, consistent between frames."
};
function wkName(){ return ((gid('wkName').value||'asset').toLowerCase().replace(/[^a-z0-9_-]+/g,'_').slice(0,24))||'asset'; }
function wkTarget(){ return 'wk_'+wkName()+'.png'; }
function wkKind(){ return WK.type==='vehicle'?'vehicle':WK.type==='building'?'building':WK.type==='block'?'block':WK.type==='character'?'character':WK.type==='floor'?'floor':null; }
function wkAssemble(){ if(!WK.type) return ''; return WK_ISO_HEAD+"\n\n"+(WK_SPEC[WK.type]||WK_SPEC.prop)+"\n\nSAVE THE RESULT AS: "+wkTarget()+"\n\nASSET DESCRIPTION (from the player):\n"+(((gid('wkPrompt')||{}).value||'').trim()||'(describe the asset above)'); }
function wkRefresh(){ var f=gid('wkFull'); if(f)f.value=wkAssemble(); }
function wkTypesInit(){ var el=gid('wkTypes'); if(!el||el._done)return; el._done=1; WK_TYPE_LIST.forEach(function(t){ var b=document.createElement('button'); b.className='wk-type'; b.textContent=t[1]; b.onclick=function(){ WK.type=t[0]; Array.prototype.forEach.call(el.children,function(x){x.classList.remove('sel');}); b.classList.add('sel'); var sheet=(t[0]==='character'||t[0]==='vehicle'); gid('wkStatus').textContent='Describe your '+t[1].toLowerCase()+', then Build with AI.'+(sheet?' A full 12x5 animated sprite sheet will be requested.':''); wkRefresh(); }; el.appendChild(b); }); }
function wkOpen(){ if(!CAN_EDIT){ say('[WORKSHOP] Owner only.','warn'); return; } controlled=null; if(typeof deselect==='function')deselect(); document.body.classList.add('workshop'); wkTypesInit(); wkRefresh(); }
var WK_POLL=null;
function wkClose(){ if(WK_POLL){clearInterval(WK_POLL);WK_POLL=null;} document.body.classList.remove('workshop'); frame(); }
function wkGotResult(tgt){ wkClose();
  if(wkKind()==='character'){ var gx=Math.round((WORLD?WORLD.W:20)/2), gy=Math.round((WORLD?WORLD.H:20)/2); var c=mkChar('resident',tgt,wkName().toUpperCase(),gx,gy,true); CHARS.push(c); getImg(tgt,function(){frame();}); if(typeof saveMaps==='function')saveMaps(); say('[WORKSHOP] Character "'+wkName()+'" added at the map centre — click it to control, or drag to move.','ok'); requestFrame(); frame(); return; }
  pending={file:tgt,ax:0.5,kind:wkKind()}; document.body.classList.add('placing'); getImg(tgt,function(){requestFrame();}); say('[WORKSHOP] '+tgt+' is ready — click the map to place it.','ok'); }
function wkPoll(tgt){ if(WK_POLL)clearInterval(WK_POLL); var tries=0; WK_POLL=setInterval(function(){ tries++; if(tries>240||!document.body.classList.contains('workshop')){ clearInterval(WK_POLL); WK_POLL=null; return; }
  var im=new Image(); im.onload=function(){ if(im.naturalWidth){ clearInterval(WK_POLL); WK_POLL=null; wkGotResult(tgt); } }; im.src=tgt+'?t='+(new Date().getTime()); },2500); }   // watch the land for the AI-written PNG, then auto-place it
function wkBuild(){ if(!WK.type){ say('[WORKSHOP] Pick a type first.','warn'); return; } if(!(((gid('wkPrompt')||{}).value||'').trim())){ say('[WORKSHOP] Describe the asset first.','warn'); return; }
  var tgt=wkTarget();
  if(window.Concierge&&window.Concierge.rpc){ window.Concierge.rpc('fs.write',{path:'workshop_build.json',content:JSON.stringify({type:WK.type,name:wkName(),target:tgt,kind:wkKind(),prompt:wkAssemble(),ts:(new Date().getTime())})}).catch(function(){}); }
  gid('wkStatus').textContent='Prompt ready. Your AI (or image tool) generates '+tgt+' from the prompt and saves it to this land — it auto-places, or use Import below.';
  say('[WORKSHOP] Build request written (workshop_build.json) — generate '+tgt+' and it drops right in.','ok'); wkPoll(tgt); }
function wkImportFile(file){ if(!window.Concierge||!window.Concierge.rpc){ say('[WORKSHOP] No host bridge.','warn'); return; } var r=new FileReader(); r.onload=function(){ var b64=String(r.result||'').split(',')[1]; if(!b64){ say('[WORKSHOP] Could not read that image.','warn'); return; } var tgt=wkTarget(); window.Concierge.rpc('fs.write',{path:tgt,content:b64,base64:true}).then(function(){ wkGotResult(tgt); },function(){ say('[WORKSHOP] Import failed.','warn'); }); }; r.readAsDataURL(file); }
gid('workshopBtn').addEventListener('click',function(){ if(selected&&selected.type==='prop'&&isBuildingObj(selected.item)){ WORKSHOP_ID=buildingId(selected.item); saveWorkshop(); updateDoorHint(); say('[WORKSHOP] "'+(selected.item.label||String(selected.item.file||'building').split('/').pop().replace(/\.[a-z0-9]+$/i,''))+'" is now your Workshop — walk in and press E to create assets.','ok'); } else { say('[WORKSHOP] Select a BUILDING on your map first, then press WORKSHOP to make it your creation studio.','warn'); } });   // designate any building as the Workshop (entry point)
gid('wkClose').addEventListener('click',wkClose);
gid('wkBuild').addEventListener('click',wkBuild);
gid('wkCopy').addEventListener('click',function(){ var t=gid('wkFull'); if(!t)return; t.select(); try{document.execCommand('copy');}catch(e){} say('[WORKSHOP] Prompt copied — paste it into your image AI.','ok'); });
gid('wkPrompt').addEventListener('input',wkRefresh);
gid('wkImport').addEventListener('change',function(){ if(this.files&&this.files[0]) wkImportFile(this.files[0]); });
(function(){ var bs=document.querySelectorAll('.brush'); for(var i=0;i<bs.length;i++){ bs[i].addEventListener('click',function(){ brush=this.getAttribute('data-b'); for(var j=0;j<bs.length;j++) bs[j].classList.remove('sel'); this.classList.add('sel'); }); } })();
cv.addEventListener('contextmenu',function(e){ if(!designMode)return; e.preventDefault(); var p=tileAt(e); if(p.gx>=0&&p.gy>=0&&p.gx<WORLD.W&&p.gy<WORLD.H){ var i=p.gy*WORLD.W+p.gx; WORLD.obj[i]=null; WORLD.tiles[i]=G; if(WORLD.elev)WORLD.elev[i]=0; staticBake(); frame(); saveWorld(); saveMaps(); } });
document.getElementById('rotateBtn').addEventListener('click',function(){k=(k+1)%4;staticBake();frame();say('[VIEW] '+(k*90)+'°','ok');});
document.getElementById('zoomInBtn').addEventListener('click',function(){autoFit=false;scale=Math.min(8,scale*1.15);staticBake();frame();});
document.getElementById('genHdr').addEventListener('click',function(){ var g=document.getElementById('gen'); var c=g.classList.toggle('collapsed'); document.getElementById('genTog').textContent=c?'▸':'▾'; });   // collapse/expand the AUTO WORLD panel so it stops covering the map
document.getElementById('zoomOutBtn').addEventListener('click',function(){autoFit=false;scale=Math.max(0.08,scale/1.15);staticBake();frame();});
document.getElementById('fitBtn').addEventListener('click',fitView);
document.getElementById('updateBtn').addEventListener('click',function(){ if(!(CAN_EDIT&&window.Concierge&&window.Concierge.rpc))return; say('[STUDIO] Requesting update — confirm in Studio…','sys');
  window.Concierge.rpc('land.publish',{}).then(function(r){DIRTY=false;refreshUpdate();say('[PUBLISH] Land updated → '+((r&&r.cid)?(String(r.cid).slice(0,10)+'…'):'published')+'.','ok');},function(err){say('[STUDIO] Update: '+((err&&err.code)||'use Studio → Publish')+'.','warn');}); });
['msz','bT','bS','bD','bV','wg','wf','ww','td','bd','rc'].forEach(function(id){var e=document.getElementById(id);if(e)e.addEventListener('input',syncVals);});

/* ── boot ─────────────────────────────────────────────────────────────────── */
var CANVAS_MAX=2100;   // backing-store per-dimension cap. Old webviews cap ~2048 (overflow renders black — "half the map" holes), but the land opens in the desktop browser which supports far larger. Raised to 2100 to allow full device-pixel (dpr=2) rendering at the current window size; bump higher (e.g. 4096) for full sharpness on larger windows/monitors.
function resize(){ var dpr=Math.max(1,window.devicePixelRatio||1), cw=Math.max(1,innerWidth), ch=Math.max(1,innerHeight);
  var bw=Math.round(cw*dpr), bh=Math.round(ch*dpr), f=Math.min(1, CANVAS_MAX/Math.max(bw,bh));   // if either device-pixel dimension exceeds the cap, scale BOTH by the same factor → backing keeps the window's aspect ratio, so CSS stretches it uniformly (no widescreen distortion). Fills the whole window edge-to-edge.
  cv.width=Math.max(1,Math.round(bw*f)); cv.height=Math.max(1,Math.round(bh*f));   // backing store at (capped) device-pixel resolution → crisp on HiDPI/Retina
  cv.style.width=cw+'px'; cv.style.height=ch+'px';                       // displayed size = full window in CSS px. Click/pan math scales by cv.width/rc.width, so input stays aligned.
  var c3=document.getElementById('game3d'); if(c3){ c3.width=cv.width; c3.height=cv.height; c3.style.width=cw+'px'; c3.style.height=ch+'px'; } if(R3){ try{R3.engine.resize();}catch(e){} }   // keep the interior WebGL canvas matched to the window
  if(autoFit&&WORLD) fitView(); else frame(); }   // on maximize/resize, re-fit so the map fills the new window — unless the user has manually zoomed/panned (FIT re-enables)
window.addEventListener('resize',resize);
loadAssets(function(){ buildWaterFill(); buildEarthTex(); resize();
  if(window.Concierge&&window.Concierge.rpc) window.Concierge.rpc('session.info',{}).then(applyCaps,function(){});
  Promise.all([readJson('world.json'),readJson('placements.json'),readJson('maps.json'),readJson('interiors.json'),readJson('workshop.json')]).then(function(res){
    var w=res[0],pl=res[1],mp=res[2]; if(res[3]&&typeof res[3]==='object') INTERIORS=res[3];   // restore indoor furniture per building
    if(res[4]&&res[4].id) WORKSHOP_ID=res[4].id;   // restore the designated Workshop building
    if(w&&w.tiles&&w.tiles.length){ WORLD=w; if(!WORLD.elev||WORLD.elev.length!==WORLD.W*WORLD.H)WORLD.elev=new Array(WORLD.W*WORLD.H).fill(0); applyParamsToUI(w.params); }
    else { syncVals(); WORLD=generateWorld(curParams()); }   // deterministic from the seed; injected assets restore below regardless
    CHARS=[];
    if(pl&&pl.droids&&pl.droids.length){ pl.droids.forEach(function(d){var dd=DROIDS.find(function(x){return x.role===d.role;})||{file:'droid_librarian.png',label:d.role}; var c=mkChar(d.role,dd.file,dd.label,d.gx,d.gy,false); c.facing=d.facing||'down'; c.sx=d.sx||1; c.sy=d.sy||1; c.flip=!!d.flip; CHARS.push(c);}); }
    else autoPlaceDroids();
    if(mp&&mp.characters) mp.characters.forEach(function(c){var ch=mkChar(c.role||'char',c.file,c.label||'CHAR',c.gx,c.gy,true);ch.media=c.media;ch.sx=c.sx||1;ch.sy=c.sy||1;ch.flip=!!c.flip;CHARS.push(ch);getImg(c.file,function(){frame();});});
    OBJECTS=[]; if(mp&&mp.objects) mp.objects.forEach(function(o){ addProp(o.file,o.gx,o.gy,false,o.sx,o.sy,o.flip,o.kind,o.media,o.footw,o.footh); });   // ALWAYS restore injected props (previously skipped when world.json was absent → the disappearing-assets bug)
    fitView();   // open the land already framed to fit (esp. large worlds)
  });
});
(function(){ var C=window.Concierge; if(C&&C.rpc) C.rpc('session.info',{}).then(applyCaps,function(){}); })();
</script>
</body>
</html>
"##;

const STARTER_LAND_CSS: &str = r#"/* This land's styles are inline in index.html (single-file template). */
"#;

const STARTER_SITE_CSS: &str = r#":root{--bg:#0a0b1a;--ink:#e0e6ff;--muted:#8a90b8;--grad:linear-gradient(120deg,#f085fa,#d122e3 40%,#00e5ff)}
*{box-sizing:border-box}
body{margin:0;min-height:100vh;display:grid;place-items:center;background:var(--bg);color:var(--ink);font:16px/1.6 -apple-system,system-ui,sans-serif;text-align:center;padding:24px}
main{max-width:640px}
.eyebrow{font:12px/1 ui-monospace,monospace;letter-spacing:.2em;text-transform:uppercase;color:#a855f7}
h1{font-size:clamp(36px,8vw,72px);margin:16px 0 10px;background:var(--grad);-webkit-background-clip:text;background-clip:text;color:transparent}
p{color:var(--muted);font-size:18px}
.cta{display:inline-block;margin-top:22px;padding:12px 24px;border-radius:10px;background:var(--grad);color:#0a0b1a;font-weight:700;text-decoration:none}
"#;

// GSAP + Lottie, vendored into the GUI binary so a Movie/Animation project ships them
// inline — no CDN, no npm, works offline and on IPFS. (Same recipe as the bundled
// Three.js/Phaser engines.) GSAP © GreenSock (no-charge license); Lottie © Airbnb, MIT.
const GSAP_JS: &[u8] = include_bytes!("engines/gsap.min.js");
const LOTTIE_JS: &[u8] = include_bytes!("engines/lottie.min.js");
// webm-muxer (© Vanilla, MIT) — turns WebCodecs frames into a real .webm container in the
// browser, so movies render frame-by-frame (any length) with no ffmpeg.
const WEBM_MUXER_JS: &[u8] = include_bytes!("engines/webm-muxer.js");
// Babylon.js (Apache-2.0) — the medium ENGINE for a "Game / 3D" project: scene graph + PBR + a
// seekable timeline, so one scene is a 3D scene, a game, OR a movie. Vendored into the GUI binary
// too (a second copy, ~8.5 MB) so a New project ships it inline — no CDN, offline, on IPFS.
pub(crate) const BABYLON_JS: &[u8] = include_bytes!("engines/babylon.js");
// Phaser (MIT, © Phaser Studio) — the 2D ENGINE for a blank "2D land". Vendored into the GUI
// binary so a new land ships it inline — no CDN, offline, on IPFS.
const PHASER_JS: &[u8] = include_bytes!("engines/phaser.min.js");
// The three default droid residents — `sprite2d` placeholder sheets (256x320 RGBA, 4x4 grid of
// 64x80 frames: idle/walk/work/active). Vendored so every new 2D land ships them inline. Swap these
// files for final art (same names/grid) and rebuild. See ASSET_SPRITE_SHEET_SPEC.md.
const DROID_LIBRARIAN_PNG: &[u8] = include_bytes!("sprites/droid_librarian.png");
const DROID_BUILDER_PNG: &[u8] = include_bytes!("sprites/droid_builder.png");
const DROID_AUDITOR_PNG: &[u8] = include_bytes!("sprites/droid_auditor.png");
// Bundled pixel-art iso tiles (cube sprites) + props for canvas2d lands.
const TILE_GRASS_1: &[u8] = include_bytes!("tiles/grass_1.png");
const TILE_GRASS_2: &[u8] = include_bytes!("tiles/grass_2.png");
const TILE_GRASS_3: &[u8] = include_bytes!("tiles/grass_3.png");
const TILE_FOREST_2: &[u8] = include_bytes!("tiles/forest_2.png");
const TILE_ROAD: &[u8] = include_bytes!("tiles/road.png");
const TILE_WATER: &[u8] = include_bytes!("tiles/water.png");
const TILE_TREE: &[u8] = include_bytes!("tiles/Tree.png");
const TILE_TREE2: &[u8] = include_bytes!("tiles/Tree2.png");
const TILE_TREE_TALL: &[u8] = include_bytes!("tiles/Tree_tall.png");
const TILE_BUSH_1: &[u8] = include_bytes!("tiles/bush_1.png");
const TILE_BUSH_2: &[u8] = include_bytes!("tiles/bush_2.png");
const TILE_BUSH_3: &[u8] = include_bytes!("tiles/bush_3.png");
const TILE_BUSH_4: &[u8] = include_bytes!("tiles/bush_4.png");
const TILE_BUSH_5: &[u8] = include_bytes!("tiles/bush_5.png");
// ---- Themed tiles/props (snow · desert · volcanic/autumn) + shared rock sets. Ground tiles use the
// same 2:1 top-face convention as the base set; trees/bushes are billboards; rocks are mountain props.
// Temperate = the base grass_*/road/water/forest_2 + Tree*/bush_* above (rock_grey shared). ----
const TILE_DESERT_BUSH_1: &[u8] = include_bytes!("tiles/desert_bush_1.png");
const TILE_DESERT_BUSH_2: &[u8] = include_bytes!("tiles/desert_bush_2.png");
const TILE_DESERT_BUSH_3: &[u8] = include_bytes!("tiles/desert_bush_3.png");
const TILE_DESERT_BUSH_4: &[u8] = include_bytes!("tiles/desert_bush_4.png");
const TILE_DESERT_BUSH_5: &[u8] = include_bytes!("tiles/desert_bush_5.png");
const TILE_DESERT_BUSH_6: &[u8] = include_bytes!("tiles/desert_bush_6.png");
const TILE_DESERT_FOREST_1: &[u8] = include_bytes!("tiles/desert_forest_1.png");
const TILE_DESERT_GRASS_1: &[u8] = include_bytes!("tiles/desert_grass_1.png");
const TILE_DESERT_GRASS_2: &[u8] = include_bytes!("tiles/desert_grass_2.png");
const TILE_DESERT_GRASS_3: &[u8] = include_bytes!("tiles/desert_grass_3.png");
const TILE_DESERT_ROAD: &[u8] = include_bytes!("tiles/desert_road.png");
const TILE_DESERT_TREE_1: &[u8] = include_bytes!("tiles/desert_tree_1.png");
const TILE_DESERT_TREE_2: &[u8] = include_bytes!("tiles/desert_tree_2.png");
const TILE_DESERT_WATER: &[u8] = include_bytes!("tiles/desert_water.png");
const TILE_ROCK_GREY_1: &[u8] = include_bytes!("tiles/rock_grey_1.png");
const TILE_ROCK_GREY_2: &[u8] = include_bytes!("tiles/rock_grey_2.png");
const TILE_ROCK_GREY_3: &[u8] = include_bytes!("tiles/rock_grey_3.png");
const TILE_ROCK_GREY_4: &[u8] = include_bytes!("tiles/rock_grey_4.png");
const TILE_ROCK_RED_1: &[u8] = include_bytes!("tiles/rock_red_1.png");
const TILE_ROCK_RED_2: &[u8] = include_bytes!("tiles/rock_red_2.png");
const TILE_ROCK_RED_3: &[u8] = include_bytes!("tiles/rock_red_3.png");
const TILE_ROCK_RED_4: &[u8] = include_bytes!("tiles/rock_red_4.png");
const TILE_ROCK_GREY_5: &[u8] = include_bytes!("tiles/rock_grey_5.png");
const TILE_ROCK_GREY_6: &[u8] = include_bytes!("tiles/rock_grey_6.png");
const TILE_ROCK_GREY_7: &[u8] = include_bytes!("tiles/rock_grey_7.png");
const TILE_ROCK_GREY_8: &[u8] = include_bytes!("tiles/rock_grey_8.png");
const TILE_ROCK_RED_5: &[u8] = include_bytes!("tiles/rock_red_5.png");
const TILE_ROCK_RED_6: &[u8] = include_bytes!("tiles/rock_red_6.png");
const TILE_ROCK_RED_7: &[u8] = include_bytes!("tiles/rock_red_7.png");
const TILE_ROCK_RED_8: &[u8] = include_bytes!("tiles/rock_red_8.png");
// Biome rock variants — palette-swapped from rock_grey/rock_red (temperate=brown+moss, snow=capped, desert=sand).
const TILE_ROCK_BROWN_1: &[u8] = include_bytes!("tiles/rock_brown_1.png");
const TILE_ROCK_BROWN_2: &[u8] = include_bytes!("tiles/rock_brown_2.png");
const TILE_ROCK_BROWN_3: &[u8] = include_bytes!("tiles/rock_brown_3.png");
const TILE_ROCK_BROWN_4: &[u8] = include_bytes!("tiles/rock_brown_4.png");
const TILE_ROCK_BROWN_5: &[u8] = include_bytes!("tiles/rock_brown_5.png");
const TILE_ROCK_BROWN_6: &[u8] = include_bytes!("tiles/rock_brown_6.png");
const TILE_ROCK_BROWN_7: &[u8] = include_bytes!("tiles/rock_brown_7.png");
const TILE_ROCK_BROWN_8: &[u8] = include_bytes!("tiles/rock_brown_8.png");
const TILE_ROCK_SNOW_1: &[u8] = include_bytes!("tiles/rock_snow_1.png");
const TILE_ROCK_SNOW_2: &[u8] = include_bytes!("tiles/rock_snow_2.png");
const TILE_ROCK_SNOW_3: &[u8] = include_bytes!("tiles/rock_snow_3.png");
const TILE_ROCK_SNOW_4: &[u8] = include_bytes!("tiles/rock_snow_4.png");
const TILE_ROCK_SNOW_5: &[u8] = include_bytes!("tiles/rock_snow_5.png");
const TILE_ROCK_SNOW_6: &[u8] = include_bytes!("tiles/rock_snow_6.png");
const TILE_ROCK_SNOW_7: &[u8] = include_bytes!("tiles/rock_snow_7.png");
const TILE_ROCK_SNOW_8: &[u8] = include_bytes!("tiles/rock_snow_8.png");
const TILE_ROCK_SAND_1: &[u8] = include_bytes!("tiles/rock_sand_1.png");
const TILE_ROCK_SAND_2: &[u8] = include_bytes!("tiles/rock_sand_2.png");
const TILE_ROCK_SAND_3: &[u8] = include_bytes!("tiles/rock_sand_3.png");
const TILE_ROCK_SAND_4: &[u8] = include_bytes!("tiles/rock_sand_4.png");
const TILE_ROCK_SAND_5: &[u8] = include_bytes!("tiles/rock_sand_5.png");
const TILE_ROCK_SAND_6: &[u8] = include_bytes!("tiles/rock_sand_6.png");
const TILE_ROCK_SAND_7: &[u8] = include_bytes!("tiles/rock_sand_7.png");
const TILE_ROCK_SAND_8: &[u8] = include_bytes!("tiles/rock_sand_8.png");
const TILE_SNOW_BUSH_1: &[u8] = include_bytes!("tiles/snow_bush_1.png");
const TILE_SNOW_BUSH_2: &[u8] = include_bytes!("tiles/snow_bush_2.png");
const TILE_SNOW_BUSH_3: &[u8] = include_bytes!("tiles/snow_bush_3.png");
const TILE_SNOW_BUSH_4: &[u8] = include_bytes!("tiles/snow_bush_4.png");
const TILE_SNOW_BUSH_5: &[u8] = include_bytes!("tiles/snow_bush_5.png");
const TILE_SNOW_FOREST_1: &[u8] = include_bytes!("tiles/snow_forest_1.png");
const TILE_SNOW_GRASS_1: &[u8] = include_bytes!("tiles/snow_grass_1.png");
const TILE_SNOW_GRASS_2: &[u8] = include_bytes!("tiles/snow_grass_2.png");
const TILE_SNOW_GRASS_3: &[u8] = include_bytes!("tiles/snow_grass_3.png");
const TILE_SNOW_ROAD: &[u8] = include_bytes!("tiles/snow_road.png");
const TILE_SNOW_TREE_1: &[u8] = include_bytes!("tiles/snow_tree_1.png");
const TILE_SNOW_TREE_2: &[u8] = include_bytes!("tiles/snow_tree_2.png");
const TILE_SNOW_TREE_3: &[u8] = include_bytes!("tiles/snow_tree_3.png");
const TILE_SNOW_WATER: &[u8] = include_bytes!("tiles/snow_water.png");
const TILE_VOLCANIC_BUSH_1: &[u8] = include_bytes!("tiles/volcanic_bush_1.png");
const TILE_VOLCANIC_BUSH_2: &[u8] = include_bytes!("tiles/volcanic_bush_2.png");
const TILE_VOLCANIC_BUSH_3: &[u8] = include_bytes!("tiles/volcanic_bush_3.png");
const TILE_VOLCANIC_BUSH_4: &[u8] = include_bytes!("tiles/volcanic_bush_4.png");
const TILE_VOLCANIC_BUSH_5: &[u8] = include_bytes!("tiles/volcanic_bush_5.png");
const TILE_VOLCANIC_FOREST_1: &[u8] = include_bytes!("tiles/volcanic_forest_1.png");
const TILE_VOLCANIC_GRASS_1: &[u8] = include_bytes!("tiles/volcanic_grass_1.png");
const TILE_VOLCANIC_GRASS_2: &[u8] = include_bytes!("tiles/volcanic_grass_2.png");
const TILE_VOLCANIC_GRASS_3: &[u8] = include_bytes!("tiles/volcanic_grass_3.png");
const TILE_VOLCANIC_ROAD: &[u8] = include_bytes!("tiles/volcanic_road.png");
const TILE_VOLCANIC_TREE_1: &[u8] = include_bytes!("tiles/volcanic_tree_1.png");
const TILE_VOLCANIC_TREE_2: &[u8] = include_bytes!("tiles/volcanic_tree_2.png");
const TILE_VOLCANIC_TREE_3: &[u8] = include_bytes!("tiles/volcanic_tree_3.png");
const TILE_VOLCANIC_WATER: &[u8] = include_bytes!("tiles/volcanic_water.png");
// ---- Terrain BLOCK cubes (themed top-face + earth sides) — seeded into the injectable-asset library
// so any tile can be placed as a stackable block, like the map's mountain cubes. ----
const TILE_BLOCK_TEMPERATE_GRASS: &[u8] = include_bytes!("tiles/block_temperate_grass.png");
const TILE_BLOCK_TEMPERATE_FOREST: &[u8] = include_bytes!("tiles/block_temperate_forest.png");
const TILE_BLOCK_TEMPERATE_ROAD: &[u8] = include_bytes!("tiles/block_temperate_road.png");
const TILE_BLOCK_TEMPERATE_WATER: &[u8] = include_bytes!("tiles/block_temperate_water.png");
const TILE_BLOCK_SNOW_GRASS: &[u8] = include_bytes!("tiles/block_snow_grass.png");
const TILE_BLOCK_SNOW_FOREST: &[u8] = include_bytes!("tiles/block_snow_forest.png");
const TILE_BLOCK_SNOW_ROAD: &[u8] = include_bytes!("tiles/block_snow_road.png");
const TILE_BLOCK_SNOW_WATER: &[u8] = include_bytes!("tiles/block_snow_water.png");
const TILE_BLOCK_DESERT_GRASS: &[u8] = include_bytes!("tiles/block_desert_grass.png");
const TILE_BLOCK_DESERT_FOREST: &[u8] = include_bytes!("tiles/block_desert_forest.png");
const TILE_BLOCK_DESERT_ROAD: &[u8] = include_bytes!("tiles/block_desert_road.png");
const TILE_BLOCK_DESERT_WATER: &[u8] = include_bytes!("tiles/block_desert_water.png");
const TILE_BLOCK_VOLCANIC_GRASS: &[u8] = include_bytes!("tiles/block_volcanic_grass.png");
const TILE_BLOCK_VOLCANIC_FOREST: &[u8] = include_bytes!("tiles/block_volcanic_forest.png");
const TILE_BLOCK_VOLCANIC_ROAD: &[u8] = include_bytes!("tiles/block_volcanic_road.png");
const TILE_BLOCK_VOLCANIC_WATER: &[u8] = include_bytes!("tiles/block_volcanic_water.png");
// Seamless water SURFACE textures (bankless, vignette-flattened ripple). Tiled across a connected water
// body from a shared world origin so touching water reads as ONE body with no per-tile seams; the
// original water tile still supplies the shore bank on land-facing edges.
const TILE_WATER_SURFACE_TEMPERATE: &[u8] = include_bytes!("tiles/water_surface_temperate.png");
const TILE_WATER_SURFACE_SNOW: &[u8] = include_bytes!("tiles/water_surface_snow.png");
const TILE_WATER_SURFACE_DESERT: &[u8] = include_bytes!("tiles/water_surface_desert.png");
const TILE_WATER_SURFACE_VOLCANIC: &[u8] = include_bytes!("tiles/water_surface_volcanic.png");
// ---- new outdoor packs: themed road pieces (autotile + injectable) + buildings (enterable) ----
const TILE_ROAD_DESERT_CROSS: &[u8] = include_bytes!("tiles/road_desert_cross.png");
const TILE_ROAD_DESERT_STRAIGHT: &[u8] = include_bytes!("tiles/road_desert_straight.png");
const TILE_ROAD_DESERT_TURNL: &[u8] = include_bytes!("tiles/road_desert_turnL.png");
const TILE_ROAD_DESERT_TURNR: &[u8] = include_bytes!("tiles/road_desert_turnR.png");
const TILE_ROAD_ICE_CROSS: &[u8] = include_bytes!("tiles/road_ice_cross.png");
const TILE_ROAD_ICE_STRAIGHT: &[u8] = include_bytes!("tiles/road_ice_straight.png");
const TILE_ROAD_ICE_TURNL: &[u8] = include_bytes!("tiles/road_ice_turnL.png");
const TILE_ROAD_ICE_TURNR: &[u8] = include_bytes!("tiles/road_ice_turnR.png");
const TILE_ROAD_LUNAR_CROSS: &[u8] = include_bytes!("tiles/road_lunar_cross.png");
const TILE_ROAD_LUNAR_STRAIGHT: &[u8] = include_bytes!("tiles/road_lunar_straight.png");
const TILE_ROAD_LUNAR_TURNL: &[u8] = include_bytes!("tiles/road_lunar_turnL.png");
const TILE_ROAD_LUNAR_TURNR: &[u8] = include_bytes!("tiles/road_lunar_turnR.png");
const TILE_ROAD_STONE_CROSS: &[u8] = include_bytes!("tiles/road_stone_cross.png");
const TILE_ROAD_STONE_STRAIGHT: &[u8] = include_bytes!("tiles/road_stone_straight.png");
const TILE_ROAD_STONE_TURNL: &[u8] = include_bytes!("tiles/road_stone_turnL.png");
const TILE_ROAD_STONE_TURNR: &[u8] = include_bytes!("tiles/road_stone_turnR.png");
const TILE_ROAD_VOLC_CROSS: &[u8] = include_bytes!("tiles/road_volc_cross.png");
const TILE_ROAD_VOLC_STRAIGHT: &[u8] = include_bytes!("tiles/road_volc_straight.png");
const TILE_ROAD_VOLC_TURNL: &[u8] = include_bytes!("tiles/road_volc_turnL.png");
const TILE_ROAD_VOLC_TURNR: &[u8] = include_bytes!("tiles/road_volc_turnR.png");
const TILE_BUILDING_CYBER_1: &[u8] = include_bytes!("tiles/building_cyber_1.png");
const TILE_BUILDING_CYBER_2: &[u8] = include_bytes!("tiles/building_cyber_2.png");
const TILE_BUILDING_CYBER_3: &[u8] = include_bytes!("tiles/building_cyber_3.png");
const TILE_BUILDING_CYBER_4: &[u8] = include_bytes!("tiles/building_cyber_4.png");
const TILE_BUILDING_CYBER_5: &[u8] = include_bytes!("tiles/building_cyber_5.png");
// (car tile slot removed — vehicles load from the land dir at runtime, not include_bytes!)
const TILE_BUILDING_CYBER_7: &[u8] = include_bytes!("tiles/building_cyber_7.png");
const TILE_BUILDING_CYBER_8: &[u8] = include_bytes!("tiles/building_cyber_8.png");
const TILE_BUILDING_CYBER_9: &[u8] = include_bytes!("tiles/building_cyber_9.png");
const TILE_BUILDING_CYBER_10: &[u8] = include_bytes!("tiles/building_cyber_10.png");
const TILE_BUILDING_CYBER_11: &[u8] = include_bytes!("tiles/building_cyber_11.png");
const TILE_BUILDING_CYBER_12: &[u8] = include_bytes!("tiles/building_cyber_12.png");
// (car tile slot removed)
const TILE_BUILDING_CYBER_14: &[u8] = include_bytes!("tiles/building_cyber_14.png");
const TILE_BUILDING_CYBER_15: &[u8] = include_bytes!("tiles/building_cyber_15.png");
const TILE_BUILDING_CYBER_16: &[u8] = include_bytes!("tiles/building_cyber_16.png");
const TILE_BUILDING_CYBER_17: &[u8] = include_bytes!("tiles/building_cyber_17.png");
const TILE_BUILDING_CYBER_18: &[u8] = include_bytes!("tiles/building_cyber_18.png");
const TILE_BUILDING_CYBER_19: &[u8] = include_bytes!("tiles/building_cyber_19.png");
// (car tile slot removed)
const TILE_BUILDING_CYBER_21: &[u8] = include_bytes!("tiles/building_cyber_21.png");
const TILE_BUILDING_CYBER_22: &[u8] = include_bytes!("tiles/building_cyber_22.png");
const TILE_BUILDING_CYBER_23: &[u8] = include_bytes!("tiles/building_cyber_23.png");
const TILE_BUILDING_CYBER_24: &[u8] = include_bytes!("tiles/building_cyber_24.png");
const TILE_BUILDING_DESERT_1: &[u8] = include_bytes!("tiles/building_desert_1.png");
const TILE_BUILDING_DESERT_2: &[u8] = include_bytes!("tiles/building_desert_2.png");
const TILE_BUILDING_DESERT_3: &[u8] = include_bytes!("tiles/building_desert_3.png");
const TILE_BUILDING_DESERT_4: &[u8] = include_bytes!("tiles/building_desert_4.png");
// (car tile slot removed)
const TILE_BUILDING_DESERT_6: &[u8] = include_bytes!("tiles/building_desert_6.png");
const TILE_BUILDING_DESERT_7: &[u8] = include_bytes!("tiles/building_desert_7.png");
const TILE_BUILDING_DESERT_8: &[u8] = include_bytes!("tiles/building_desert_8.png");
const TILE_BUILDING_MARS_1: &[u8] = include_bytes!("tiles/building_mars_1.png");
const TILE_BUILDING_MARS_2: &[u8] = include_bytes!("tiles/building_mars_2.png");
const TILE_BUILDING_MARS_3: &[u8] = include_bytes!("tiles/building_mars_3.png");
const TILE_BUILDING_MARS_4: &[u8] = include_bytes!("tiles/building_mars_4.png");
// (car tile slot removed)
const TILE_BUILDING_MARS_6: &[u8] = include_bytes!("tiles/building_mars_6.png");
const TILE_BUILDING_MARS_7: &[u8] = include_bytes!("tiles/building_mars_7.png");
const TILE_BUILDING_MARS_8: &[u8] = include_bytes!("tiles/building_mars_8.png");
// ---- interior furniture (injectable, placed indoors) ----
const TILE_FURNITURE_1: &[u8] = include_bytes!("tiles/furniture_1.png");
const TILE_FURNITURE_2: &[u8] = include_bytes!("tiles/furniture_2.png");
const TILE_FURNITURE_3: &[u8] = include_bytes!("tiles/furniture_3.png");
const TILE_FURNITURE_4: &[u8] = include_bytes!("tiles/furniture_4.png");
const TILE_FURNITURE_5: &[u8] = include_bytes!("tiles/furniture_5.png");
const TILE_FURNITURE_6: &[u8] = include_bytes!("tiles/furniture_6.png");
const TILE_FURNITURE_7: &[u8] = include_bytes!("tiles/furniture_7.png");
const TILE_FURNITURE_8: &[u8] = include_bytes!("tiles/furniture_8.png");
const TILE_FURNITURE_9: &[u8] = include_bytes!("tiles/furniture_9.png");
const TILE_FURNITURE_10: &[u8] = include_bytes!("tiles/furniture_10.png");
const TILE_FURNITURE_11: &[u8] = include_bytes!("tiles/furniture_11.png");
const TILE_FURNITURE_12: &[u8] = include_bytes!("tiles/furniture_12.png");
const TILE_FURNITURE_13: &[u8] = include_bytes!("tiles/furniture_13.png");
const TILE_FURNITURE_14: &[u8] = include_bytes!("tiles/furniture_14.png");
const TILE_FURNITURE_15: &[u8] = include_bytes!("tiles/furniture_15.png");
const TILE_FURNITURE_16: &[u8] = include_bytes!("tiles/furniture_16.png");
const TILE_FURNITURE_17: &[u8] = include_bytes!("tiles/furniture_17.png");
const TILE_FURNITURE_18: &[u8] = include_bytes!("tiles/furniture_18.png");
const TILE_FURNITURE_19: &[u8] = include_bytes!("tiles/furniture_19.png");
const TILE_FURNITURE_20: &[u8] = include_bytes!("tiles/furniture_20.png");
const TILE_FURNITURE_21: &[u8] = include_bytes!("tiles/furniture_21.png");
const TILE_FURNITURE_22: &[u8] = include_bytes!("tiles/furniture_22.png");
const TILE_FURNITURE_23: &[u8] = include_bytes!("tiles/furniture_23.png");
const TILE_FURNITURE_24: &[u8] = include_bytes!("tiles/furniture_24.png");
const TILE_FURNITURE_25: &[u8] = include_bytes!("tiles/furniture_25.png");
const TILE_FURNITURE_26: &[u8] = include_bytes!("tiles/furniture_26.png");
const TILE_FURNITURE_27: &[u8] = include_bytes!("tiles/furniture_27.png");
const TILE_FURNITURE_28: &[u8] = include_bytes!("tiles/furniture_28.png");
const TILE_FURNITURE_29: &[u8] = include_bytes!("tiles/furniture_29.png");
const TILE_FURNITURE_30: &[u8] = include_bytes!("tiles/furniture_30.png");
const TILE_FURNITURE_31: &[u8] = include_bytes!("tiles/furniture_31.png");
const TILE_FURNITURE_32: &[u8] = include_bytes!("tiles/furniture_32.png");
const TILE_FURNITURE_33: &[u8] = include_bytes!("tiles/furniture_33.png");
const TILE_FURNITURE_34: &[u8] = include_bytes!("tiles/furniture_34.png");
const TILE_FURNITURE_35: &[u8] = include_bytes!("tiles/furniture_35.png");
const TILE_FURNITURE_36: &[u8] = include_bytes!("tiles/furniture_36.png");
const TILE_FURNITURE_37: &[u8] = include_bytes!("tiles/furniture_37.png");
const TILE_FURNITURE_38: &[u8] = include_bytes!("tiles/furniture_38.png");
const TILE_FURNITURE_39: &[u8] = include_bytes!("tiles/furniture_39.png");
const TILE_FURNITURE_40: &[u8] = include_bytes!("tiles/furniture_40.png");
const TILE_FURNITURE_41: &[u8] = include_bytes!("tiles/furniture_41.png");
const TILE_FURNITURE_42: &[u8] = include_bytes!("tiles/furniture_42.png");
const TILE_FURNITURE_43: &[u8] = include_bytes!("tiles/furniture_43.png");
const TILE_FURNITURE_44: &[u8] = include_bytes!("tiles/furniture_44.png");
const TILE_FURNITURE_45: &[u8] = include_bytes!("tiles/furniture_45.png");
const TILE_FURNITURE_46: &[u8] = include_bytes!("tiles/furniture_46.png");
const TILE_FURNITURE_47: &[u8] = include_bytes!("tiles/furniture_47.png");
const TILE_FURNITURE_48: &[u8] = include_bytes!("tiles/furniture_48.png");
const TILE_FURNITURE_49: &[u8] = include_bytes!("tiles/furniture_49.png");
const TILE_FURNITURE_50: &[u8] = include_bytes!("tiles/furniture_50.png");
const TILE_FURNITURE_51: &[u8] = include_bytes!("tiles/furniture_51.png");
const TILE_FURNITURE_52: &[u8] = include_bytes!("tiles/furniture_52.png");
const TILE_FURNITURE_53: &[u8] = include_bytes!("tiles/furniture_53.png");
const TILE_FURNITURE_54: &[u8] = include_bytes!("tiles/furniture_54.png");
const TILE_FURNITURE_55: &[u8] = include_bytes!("tiles/furniture_55.png");
const TILE_FURNITURE_56: &[u8] = include_bytes!("tiles/furniture_56.png");
const TILE_FURNITURE_57: &[u8] = include_bytes!("tiles/furniture_57.png");
const TILE_FURNITURE_58: &[u8] = include_bytes!("tiles/furniture_58.png");
const TILE_FURNITURE_59: &[u8] = include_bytes!("tiles/furniture_59.png");
const TILE_FURNITURE_60: &[u8] = include_bytes!("tiles/furniture_60.png");
const TILE_FURNITURE_61: &[u8] = include_bytes!("tiles/furniture_61.png");
const TILE_FURNITURE_62: &[u8] = include_bytes!("tiles/furniture_62.png");
const TILE_FURNITURE_63: &[u8] = include_bytes!("tiles/furniture_63.png");
const TILE_FURNITURE_64: &[u8] = include_bytes!("tiles/furniture_64.png");
const TILE_FURNITURE_65: &[u8] = include_bytes!("tiles/furniture_65.png");
const TILE_FURNITURE_66: &[u8] = include_bytes!("tiles/furniture_66.png");
const TILE_FURNITURE_67: &[u8] = include_bytes!("tiles/furniture_67.png");
const TILE_FURNITURE_68: &[u8] = include_bytes!("tiles/furniture_68.png");
const TILE_FURNITURE_69: &[u8] = include_bytes!("tiles/furniture_69.png");
const TILE_FURNITURE_70: &[u8] = include_bytes!("tiles/furniture_70.png");
const TILE_FURNITURE_71: &[u8] = include_bytes!("tiles/furniture_71.png");
const TILE_FURNITURE_72: &[u8] = include_bytes!("tiles/furniture_72.png");
const TILE_FURNITURE_73: &[u8] = include_bytes!("tiles/furniture_73.png");
const TILE_FURNITURE_74: &[u8] = include_bytes!("tiles/furniture_74.png");
const TILE_FURNITURE_75: &[u8] = include_bytes!("tiles/furniture_75.png");
const TILE_FURNITURE_76: &[u8] = include_bytes!("tiles/furniture_76.png");
const TILE_FURNITURE_77: &[u8] = include_bytes!("tiles/furniture_77.png");
const TILE_FURNITURE_78: &[u8] = include_bytes!("tiles/furniture_78.png");
const TILE_FURNITURE_79: &[u8] = include_bytes!("tiles/furniture_79.png");
const TILE_FURNITURE_80: &[u8] = include_bytes!("tiles/furniture_80.png");
// Default on-map positions for the three residents (tile-snapped). The user re-places them in the
// Studio (Edit Layout → drag); their choices persist to the land's own placements.json.
const DEFAULT_PLACEMENTS: &str =
    "{\n  \"librarian\": { \"gx\": 11, \"gy\": 10 },\n  \"builder\": { \"gx\": 13, \"gy\": 10 },\n  \"auditor\": { \"gx\": 15, \"gy\": 10 }\n}\n";
// Drop-in 3rd/1st-person character controller (Apache-2.0) — walk/run/jump, no physics engine.
const CHARACTER_CONTROLLER_JS: &[u8] = include_bytes!("engines/CharacterController.js");

/// A Movie/Animation project draws to a `<canvas>` from a **seekable** timeline. The
/// Concierge renders it **frame-by-frame, offline** (any length) to a real video on
/// Save/Publish — no Record button, no screen capture, no time limit. `capture.js` is
/// the deterministic renderer (WebCodecs + the bundled WebM muxer); `animation.js` is
/// the motion (it declares `window.__duration`).
fn movie_starter(title: &str) -> (String, String) {
    let html = format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n<title>{title}</title>\n<link rel=\"stylesheet\" href=\"style.css\">\n<script src=\"gsap.min.js\"></script>\n<script src=\"lottie.min.js\"></script>\n<script src=\"webm-muxer.js\"></script>\n</head>\n<body>\n  <canvas id=\"stage\"></canvas>\n  <script src=\"animation.js\"></script>\n  <script src=\"capture.js\"></script>\n</body>\n</html>\n"
    );
    (html, STARTER_MOVIE_CSS.to_string())
}

fn movie_readme(title: &str) -> String {
    format!(
        "# {title} — Movie / Animation\n\nA self-contained browser animation, built with **GSAP** + **Lottie** and rendered to real video **frame-by-frame, offline** — all bundled, no CDN, no npm, no ffmpeg, no installs. Works offline and on IPFS.\n\n> **Building this with an AI assistant?** This project is **already staged** — `index.html`, `animation.js`, `capture.js`, `gsap.min.js`, `lottie.min.js`, `webm-muxer.js`, and `style.css` all exist. **Build the movie by EDITING `animation.js`.** Do NOT scaffold a new project, do NOT re-add the engine files, and do NOT create a parallel folder — the renderer (`capture.js`) is already wired in and produces the video automatically on Save. (Via MCP: call `concierge.list_site` to see these files, then `concierge.write_asset` with `path='animation.js'`.)\n\n## How it works\n- The animation draws to a `<canvas id=\"stage\">` from a **paused, seekable GSAP timeline**. `animation.js` exposes three things the renderer uses:\n  - `window.__duration` — the movie length in **seconds** (defaults to the timeline length; set it to anything — 30, 900, 1800…).\n  - `window.__fps` — frames per second (default 30).\n  - `window.__seek(t)` — deterministically draws the frame at time `t`.\n- **Video is automatic and full-length.** On **Save** or **Publish**, the Concierge renders every frame (`__duration × __fps`) with **WebCodecs** + the bundled WebM muxer and writes `animation.webm` into the folder. It renders **as fast as your machine allows** — not in real time — so a 15- or 30-minute movie is just more frames, not a 30-minute wait while a tab records.\n- Because it's deterministic, build with a **seekable** timeline (no `Math.random()` / wall-clock); seeking to time `t` must always draw the same frame. Lottie works too: `renderer:'canvas'` + `anim.goToAndStop(t*1000, false)`.\n\n## 3D in your movie\nFor **in-browser 3D** — self-contained, cinematic, no install — start a **Game / 3D** project (the Babylon.js engine: PBR, soft shadows, ACES tone mapping, and a **seekable** animation timeline), or add it here via `concierge.scaffold_engine(engine='babylon')`. The same paused-`AnimationGroup` timeline that animates a movie also runs as a game, and exports to video exactly like this 2D path. Keep `window.__seek(t)` deterministic (a function of `t`, never a clock or live physics). `concierge.scaffold_engine(engine='three')` remains for low-level/bespoke Three.js.\nFor heavy *offline* 3D, drive **Blender** instead (must be installed): `concierge-plugin blender-setup`, install `vendor/blender-mcp/addon.py`, connect it.\n"
    )
}

const STARTER_MOVIE_CSS: &str = r#"html,body{height:100%;margin:0;overflow:hidden;background:#0a0b1a}
#stage{display:block;width:100vw;height:100vh}
"#;

/// A Game / 3D project built on **Babylon.js** — a real engine (scene graph, PBR, shadows, and a
/// **seekable** animation timeline), so one scene is a 3D scene, a game, OR a movie. The deterministic
/// `capture.js` exports the timeline to video exactly like the Movie path.
fn game_starter(title: &str) -> (String, String) {
    let html = format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n<title>{title}</title>\n<link rel=\"stylesheet\" href=\"style.css\">\n<script src=\"babylon.js\"></script>\n<script src=\"webm-muxer.js\"></script>\n<script src=\"capture.js\"></script>\n<script src=\"CharacterController.js\"></script>\n</head>\n<body>\n  <canvas id=\"stage\" width=\"1280\" height=\"720\"></canvas>\n  <script>\n{BABYLON_GAME_JS}\n  </script>\n</body>\n</html>\n"
    );
    (html, STARTER_GAME_CSS.to_string())
}

fn game_readme(title: &str) -> String {
    format!(
        "# {title} — Game / 3D\n\nA self-contained 3D project on **Babylon.js** — a real engine (scene graph, PBR, soft shadows, ACES tone mapping, and a **seekable** animation timeline), all bundled (no CDN, no install). Works offline and on IPFS.\n\n> **Building with an AI assistant?** This project is **already staged** — `index.html`, `babylon.js`, `webm-muxer.js`, `capture.js`, `CharacterController.js`, `style.css`. **Build by EDITING the scene `<script>` in `index.html`.** Do NOT re-scaffold or re-add the engine files. (Via MCP: `concierge.list_site`, then `concierge.write_asset` with `path='index.html'`.)\n\n## One scene, three modes\n- **3D scene** — model + light the world (PBR materials, soft shadows, ACES tone mapping are set up).\n- **Movie** — keep a PAUSED `AnimationGroup` and drive it from `window.__seek(t)` via `goToFrame`. On Save/Publish the Concierge renders every frame to a real video (any length, no ffmpeg). MUST be deterministic: a function of `t`, never a clock or live physics.\n- **Game** — put input + logic in `engine.runRenderLoop`. For a walk/run/jump character, use the bundled `CharacterController.js` (attach it to a rigged glTF character with named animation ranges idle/walk/run/jump).\n\n## Physics\nLive physics is great for games but is **not** seek-deterministic — for MOVIES use keyframe/AnimationGroup animation, not physics.\n"
    )
}

const STARTER_GAME_CSS: &str = r#"html,body{height:100%;margin:0;overflow:hidden;background:#0a0b1a}
#stage{display:block;width:100vw;height:100vh;outline:none;touch-action:none}
"#;

/// The starter scene: cinematic defaults (ACES tone mapping, soft shadows, PBR) + the deterministic
/// SEEKABLE contract (a paused AnimationGroup driven by `goToFrame`). The same scene serves a movie
/// (recorded) or a game (interactive). No double quotes inside, so it concatenates cleanly.
const BABYLON_GAME_JS: &str = r#"  const canvas = document.getElementById('stage');
  const engine = new BABYLON.Engine(canvas, true, { preserveDrawingBuffer: true, stencil: true });
  const scene = new BABYLON.Scene(engine);
  scene.clearColor = new BABYLON.Color4(0.04, 0.045, 0.10, 1);

  // Cinematic default: ACES filmic tone mapping (not flat).
  const ip = scene.imageProcessingConfiguration;
  ip.toneMappingEnabled = true; ip.toneMappingType = BABYLON.ImageProcessingConfiguration.TONEMAPPING_ACES; ip.exposure = 1.1;

  const camera = new BABYLON.ArcRotateCamera('cam', Math.PI/3, Math.PI/2.6, 9, BABYLON.Vector3.Zero(), scene);
  camera.attachControl(canvas, true);

  // IBL: image-based lighting so PBR metal/roughness surfaces have a real environment to reflect.
  // createDefaultEnvironment sets scene.environmentTexture (a built-in studio .env) + a skybox/ground.
  const env = scene.createDefaultEnvironment({ createSkybox: true, skyboxSize: 150, groundColor: new BABYLON.Color3(0.2,0.2,0.25), enableGroundShadow: true });

  // Hemispheric ambient (sky/ground tint) + a key directional with SOFT shadows.
  const hemi = new BABYLON.HemisphericLight('hemi', new BABYLON.Vector3(0,1,0), scene);
  hemi.intensity = 0.55; hemi.diffuse = new BABYLON.Color3(0.55,0.6,0.78); hemi.groundColor = new BABYLON.Color3(0.08,0.09,0.16);
  const key = new BABYLON.DirectionalLight('key', new BABYLON.Vector3(-1,-2,-1.2), scene);
  key.position = new BABYLON.Vector3(8,12,8); key.intensity = 2.2;
  const shadow = new BABYLON.ShadowGenerator(2048, key); shadow.useBlurExponentialShadowMap = true; shadow.blurKernel = 32;

  // Ground catches the shadow.
  const ground = BABYLON.MeshBuilder.CreateGround('ground', { width:60, height:60 }, scene);
  const gmat = new BABYLON.PBRMaterial('gmat', scene); gmat.albedoColor = new BABYLON.Color3(0.05,0.06,0.13); gmat.metallic = 0; gmat.roughness = 1;
  ground.material = gmat; ground.receiveShadows = true; ground.position.y = -1;

  // PBR hero — metalness/roughness matched to the surface.
  const hero = BABYLON.MeshBuilder.CreatePolyhedron('hero', { type:2, size:1 }, scene);
  const hmat = new BABYLON.PBRMaterial('hmat', scene); hmat.albedoColor = new BABYLON.Color3(0.54,0.36,1.0); hmat.metallic = 0.3; hmat.roughness = 0.25;
  hero.material = hmat; shadow.addShadowCaster(hero);

  // MOVIE: a SEEKABLE keyframe timeline (deterministic). Extend it; its length = the video length.
  const fps = 30, dur = 6;
  const spin = new BABYLON.Animation('spin','rotation.y',fps,BABYLON.Animation.ANIMATIONTYPE_FLOAT,BABYLON.Animation.ANIMATIONLOOPMODE_CYCLE);
  spin.setKeys([{frame:0,value:0},{frame:fps*dur,value:Math.PI*2}]);
  const bob = new BABYLON.Animation('bob','position.y',fps,BABYLON.Animation.ANIMATIONTYPE_FLOAT,BABYLON.Animation.ANIMATIONLOOPMODE_CYCLE);
  bob.setKeys([{frame:0,value:0},{frame:fps*dur/2,value:0.5},{frame:fps*dur,value:0}]);
  const timeline = new BABYLON.AnimationGroup('timeline', scene);
  timeline.addTargetedAnimation(spin, hero); timeline.addTargetedAnimation(bob, hero);
  timeline.normalize(0, fps*dur); timeline.pause();

  // The Concierge's deterministic export drives this per frame on Save/Publish:
  window.__canvas = canvas; window.__fps = fps; window.__duration = dur;
  window.__seek = (t) => { timeline.goToFrame(Math.min(t, dur) * fps); scene.render(); };

  // Live preview loops by wall clock; capture stops it and calls __seek directly (deterministic).
  const preview = () => window.__seek((performance.now()/1000) % dur);
  engine.runRenderLoop(preview);
  window.__beginRender = () => engine.stopRenderLoop();
  window.__endRender   = () => engine.runRenderLoop(preview);
  window.addEventListener('resize', () => engine.resize());

  // GAME instead? Skip __seek; put input + logic in runRenderLoop. CharacterController.js is loaded —
  // attach it to a rigged glTF character (named animations idle/walk/run/jump) for walk/run/jump."#;

const MOVIE_ANIMATION_JS: &str = r#"// Build your movie by EXTENDING this timeline — its length sets the video length, and the
// Concierge renders every frame deterministically on Save/Publish (seconds or 30 minutes).
// Keep it seekable: no Math.random() or Date.now() — seeking to time t must always draw
// the same frame. Lottie also works (renderer:'canvas' + goToAndStop).
const canvas = document.getElementById('stage');
const ctx = canvas.getContext('2d');
const DPR = Math.min(window.devicePixelRatio || 1, 2);
function fit() { canvas.width = innerWidth * DPR; canvas.height = innerHeight * DPR; }
fit();
addEventListener('resize', fit);

const state = { y: 60, opacity: 0, scale: 1 };
function draw() {
  const w = canvas.width, h = canvas.height;
  ctx.fillStyle = '#0a0b1a';
  ctx.fillRect(0, 0, w, h);
  ctx.save();
  ctx.translate(w / 2, h / 2 + state.y * DPR);
  ctx.scale(state.scale, state.scale);
  ctx.globalAlpha = Math.max(0, Math.min(1, state.opacity));
  ctx.textAlign = 'center';
  ctx.textBaseline = 'middle';
  ctx.font = '700 ' + Math.min(w / 8, 120 * DPR) + 'px -apple-system, system-ui, sans-serif';
  const g = ctx.createLinearGradient(-w / 3, 0, w / 3, 0);
  g.addColorStop(0, '#f085fa'); g.addColorStop(0.5, '#d122e3'); g.addColorStop(1, '#00e5ff');
  ctx.fillStyle = g;
  ctx.fillText(document.title || 'Animation', 0, 0);
  ctx.restore();
}

// A PAUSED, seekable timeline — the renderer seeks to each frame and draws it.
const tl = gsap.timeline({ paused: true });
tl.to(state, { y: 0, opacity: 1, duration: 1, ease: 'power3.out' })
  .to(state, { scale: 1.08, duration: 1.4, ease: 'sine.inOut' })
  .to(state, { scale: 1, duration: 1, ease: 'sine.inOut' });

window.__fps = 30;
window.__duration = tl.duration();          // ← set this to make a longer movie
window.__seek = function (t) { tl.time(Math.max(0, Math.min(t, tl.duration()))); draw(); };

// Live preview: loop the timeline so the canvas shows motion while you edit (the renderer
// pauses + seeks during capture, so this never affects the output).
let preview = true;
window.__beginRender = function () { preview = false; };
window.__endRender = function () { preview = true; tl.play(0); requestAnimationFrame(loop); };
function loop() { if (!preview) return; draw(); requestAnimationFrame(loop); }
tl.repeat(-1).yoyo(true).play(0);
requestAnimationFrame(loop);
"#;

const MOVIE_CAPTURE_JS: &str = r#"// Concierge deterministic STREAMING renderer. On Save/Publish the Studio asks this frame
// to render the FULL animation (window.__duration seconds) to a real video, frame-by-frame,
// offline. WebCodecs + the bundled WebM muxer in streaming mode emit encoded chunks as
// they're produced; each is streamed to disk (bounded memory, no whole-file buffer) — so a
// 30-minute movie has no time or size limit. No ffmpeg, no Record button. Falls back to a
// short real-time capture if WebCodecs is unavailable.
(function () {
  function send(extra, transfer) { try { parent.postMessage(Object.assign({ concierge: 'capture' }, extra), '*', transfer || []); } catch (e) {} }
  var ackResolve = null;
  window.addEventListener('message', function (e) {
    if (e.data && e.data.concierge === 'chunk-ack' && ackResolve) { var r = ackResolve; ackResolve = null; r(); }
  });
  function pushChunk(buf, position) {
    var ack = new Promise(function (r) { ackResolve = r; });
    send({ phase: 'chunk', position: position, buf: buf }, [buf]);
    return ack;   // backpressure: wait until the Studio has written this chunk to disk
  }

  async function renderStreaming(canvas, durationSec, fps) {
    if (typeof VideoEncoder === 'undefined' || !window.WebMMuxer) return false;
    var w = canvas.width, h = canvas.height;
    // Blit each frame onto a 2D scratch canvas before encoding. A WebGL/Three.js canvas
    // (without preserveDrawingBuffer) is cleared after compositing, so new VideoFrame(canvas)
    // captures BLANK 3D. Drawing the source onto a 2D canvas synchronously — right after
    // __seek renders, before the browser clears the buffer — captures it correctly for BOTH
    // WebGL and 2D (the 2D-source case is just a cheap copy).
    var scratch = document.createElement('canvas');
    scratch.width = w; scratch.height = h;
    var sctx = scratch.getContext('2d');
    var queue = [];
    var muxer = new WebMMuxer.Muxer({
      target: new WebMMuxer.StreamTarget({
        chunked: true,
        chunkSize: 4 * 1024 * 1024,
        onData: function (data, position) { queue.push({ buf: data.slice().buffer, position: position }); }
      }),
      video: { codec: 'V_VP9', width: w, height: h, frameRate: fps },
      streaming: true
    });
    var encoder = new VideoEncoder({ output: function (c, m) { muxer.addVideoChunk(c, m); }, error: function (err) { console.error(err); } });
    encoder.configure({ codec: 'vp09.00.10.08', width: w, height: h, framerate: fps, bitrate: 8000000 });
    async function drain() { while (queue.length) { var c = queue.shift(); await pushChunk(c.buf, c.position); } }

    if (typeof window.__beginRender === 'function') window.__beginRender();
    var total = Math.max(1, Math.round(durationSec * fps));
    for (var f = 0; f < total; f++) {
      var t = f / fps;
      if (typeof window.__seek === 'function') window.__seek(t);
      sctx.drawImage(canvas, 0, 0, w, h);
      var vf = new VideoFrame(scratch, { timestamp: Math.round(t * 1e6), duration: Math.round(1e6 / fps) });
      encoder.encode(vf, { keyFrame: f % (fps * 2) === 0 });
      vf.close();
      if (encoder.encodeQueueSize > 8) await new Promise(function (r) { setTimeout(r, 0); });
      if (queue.length) await drain();
      if (f % fps === 0) send({ phase: 'render', frame: f, total: total });
    }
    await encoder.flush();
    muxer.finalize();
    await drain();
    if (typeof window.__endRender === 'function') window.__endRender();
    return true;
  }

  async function renderRealtime(canvas, durationSec) {
    if (!canvas.captureStream || typeof MediaRecorder === 'undefined') return false;
    var chunks = [];
    var rec = new MediaRecorder(canvas.captureStream(30), { mimeType: 'video/webm' });
    rec.ondataavailable = function (ev) { if (ev.data && ev.data.size) chunks.push(ev.data); };
    var stopped = new Promise(function (r) { rec.onstop = r; });
    rec.start();
    await new Promise(function (r) { setTimeout(r, Math.min(durationSec, 120) * 1000); });
    rec.stop();
    await stopped;
    var buf = await new Blob(chunks, { type: 'video/webm' }).arrayBuffer();
    await pushChunk(buf, 0);
    return true;
  }

  window.addEventListener('message', async function (e) {
    var msg = e.data || {};
    if (msg.concierge !== 'record') return;
    // Prefer an explicit author hint, then the scaffold's #stage, then any canvas — so a
    // Three.js scene that renders into #stage is captured, not an empty 2D canvas.
    var canvas = window.__canvas || document.querySelector('#stage') || document.querySelector('canvas');
    if (!canvas) { send({ phase: 'done', ok: false }); return; }
    var fps = window.__fps || 30;
    var dur = Math.max(0.2, window.__duration || (msg.ms ? msg.ms / 1000 : 4));
    var ok = false;
    try { ok = await renderStreaming(canvas, dur, fps); } catch (err) { console.error(err); }
    if (!ok) { try { ok = await renderRealtime(canvas, dur); } catch (e2) {} }
    send({ phase: 'done', ok: ok });
  });
})();
"#;

const STARTER_APP_CSS: &str = r#":root{--bg:#0a0b1a;--ink:#e0e6ff;--muted:#8a90b8;--grad:linear-gradient(120deg,#f085fa,#d122e3 40%,#00e5ff)}
*{box-sizing:border-box}
html,body{height:100%;margin:0;overflow:hidden}
body{background:var(--bg);color:var(--ink);font:16px/1.5 -apple-system,system-ui,sans-serif}
#app{height:100%;display:flex;flex-direction:column;align-items:center;justify-content:center;gap:14px;text-align:center;padding:env(safe-area-inset-top,24px) 24px env(safe-area-inset-bottom,24px)}
h1{font-size:clamp(32px,9vw,64px);margin:0;background:var(--grad);-webkit-background-clip:text;background-clip:text;color:transparent}
p{color:var(--muted);max-width:520px;margin:0}
#start{margin-top:10px;padding:16px 30px;border:0;border-radius:14px;background:var(--grad);color:#0a0b1a;font:700 18px/1 system-ui;cursor:pointer;touch-action:manipulation}
"#;

const APP_JS_STARTER: &str = r#"// Starter — describe your app or game and the Concierge will build it here.
const start = document.getElementById('start');
if (start) start.addEventListener('click', () => {
  start.textContent = 'Building… ask the Concierge to make this real.';
});
"#;

/// Minimal standard-alphabet base64 decoder (no padding required) so binary assets
/// (e.g. an auto-captured animation video) can be staged without pulling in a crate.
fn b64_decode(s: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut bits = 0u32;
    let mut nbits = 0;
    let mut out = Vec::new();
    for &c in s.as_bytes() {
        if c == b'=' || c.is_ascii_whitespace() {
            continue;
        }
        let v = val(c)?;
        bits = (bits << 6) | v;
        nbits += 6;
        if nbits >= 8 {
            nbits -= 8;
            out.push((bits >> nbits) as u8);
        }
    }
    Some(out)
}

/// Pull the text of the first `<title>…</title>` from an HTML document.
fn extract_title(html: &str) -> Option<String> {
    let lower = html.to_lowercase();
    let start = lower.find("<title>")? + "<title>".len();
    let end = lower[start..].find("</title>")? + start;
    let title = html.get(start..end)?.trim().to_string();
    (!title.is_empty()).then_some(title)
}

/// Insert `insert` just before the last `marker` (case-insensitive); append if absent.
fn inject_before(html: &str, marker: &str, insert: &str) -> String {
    match html.to_lowercase().rfind(&marker.to_lowercase()) {
        Some(pos) => {
            let mut out = String::with_capacity(html.len() + insert.len());
            out.push_str(&html[..pos]);
            out.push_str(insert);
            out.push_str(&html[pos..]);
            out
        }
        None => format!("{html}{insert}"),
    }
}

/// A simple, on-brand PWA icon: a glowing radial orb (full-bleed → maskable-safe).
fn pwa_png_icon(size: u32) -> Vec<u8> {
    let s = size as f32;
    let (cx, cy) = (s / 2.0, s * 0.46);
    let maxd = (cx).hypot(cy).max(1.0);
    let lerp = |a: f32, b: f32, t: f32| a + (b - a) * t;
    let n = size as usize;
    let mut data = vec![0u8; n * n * 4];
    for y in 0..size {
        for x in 0..size {
            let t = ((x as f32 - cx).hypot(y as f32 - cy) / maxd)
                .min(1.0)
                .powf(0.9);
            let i = (y as usize * n + x as usize) * 4;
            data[i] = lerp(209.0, 10.0, t) as u8;
            data[i + 1] = lerp(34.0, 11.0, t) as u8;
            data[i + 2] = lerp(227.0, 26.0, t) as u8;
            data[i + 3] = 255;
        }
    }
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, size, size);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        if let Ok(mut writer) = enc.write_header() {
            let _ = writer.write_image_data(&data);
        }
    }
    out
}

const PWA_ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="512" height="512" viewBox="0 0 512 512">
<defs><radialGradient id="o" cx="50%" cy="46%" r="62%">
<stop offset="0%" stop-color="#d122e3"/><stop offset="70%" stop-color="#8a1299"/><stop offset="100%" stop-color="#0a0b1a"/>
</radialGradient></defs>
<rect width="512" height="512" fill="#0a0b1a"/>
<rect width="512" height="512" fill="url(#o)"/>
</svg>
"##;

const PWA_SERVICE_WORKER: &str = r#"const CACHE = 'concierge-pwa-v1';
self.addEventListener('install', function (e) {
  self.skipWaiting();
  e.waitUntil(caches.open(CACHE).then(function (c) {
    return c.addAll(['.', 'index.html', 'manifest.json']).catch(function () {});
  }));
});
self.addEventListener('activate', function (e) { e.waitUntil(self.clients.claim()); });
self.addEventListener('fetch', function (e) {
  if (e.request.method !== 'GET') return;
  e.respondWith(caches.match(e.request).then(function (hit) {
    return hit || fetch(e.request).then(function (res) {
      var copy = res.clone();
      caches.open(CACHE).then(function (c) { c.put(e.request, copy); }).catch(function () {});
      return res;
    }).catch(function () { return caches.match('index.html'); });
  }));
});
"#;

const PWA_SW_REGISTER: &str = r#"<script>if('serviceWorker' in navigator){window.addEventListener('load',function(){navigator.serviceWorker.register('service-worker.js').catch(function(){})});}</script>
"#;

/// `GET /api/assets`: the injectable asset library — top-level image files under
/// `<store>/canvas/assets/`. With `?file=<name>` it returns that asset's bytes base64-encoded so
/// the host can copy it into a land (path-guarded to the assets dir via `file_name()`). MVP for
/// `ASSET_SYSTEM_PLAN.md` — copy-by-value only, no signing / CID / Land Record yet.
/// Crop fully-transparent borders off a PNG so an injected asset sits flush on the iso ground
/// (its visual bottom becomes the image bottom, which the land anchors to the tile). ANY PNG is
/// first normalized to 8-bit channels — palette, sub-8-bit grayscale, 16-bit and tRNS are all
/// expanded — so a single code path handles the whole 32-bit world. Output is always RGBA-8.
/// Returns None (leave as-is) only for: opaque images with no alpha channel to crop against,
/// fully-transparent images, or anything that fails to decode. On success returns
/// `(trimmed_png, anchor_x)` where `anchor_x` is the horizontal centre of the BOTTOM-most opaque
/// row as a fraction of the trimmed width — the asset's true ground-contact column. For an
/// edge-based iso wall this is far from 0.5, which is exactly why centre-anchoring made them float.
fn trim_png(bytes: &[u8]) -> Option<(Vec<u8>, f32)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    // Expand palette→RGB(A), sub-8-bit grayscale→8-bit, tRNS→alpha; strip 16-bit→8-bit. After
    // this the frame is Grayscale / GrayscaleAlpha / Rgb / Rgba at 8 bits, nothing exotic left.
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    if info.bit_depth != png::BitDepth::Eight {
        return None;
    }
    // Channels per pixel and the offset of the alpha sample (if any) after normalization.
    let (channels, alpha_off) = match info.color_type {
        png::ColorType::Rgba => (4usize, 3usize),
        png::ColorType::GrayscaleAlpha => (2usize, 1usize),
        // No alpha channel → nothing transparent to crop. Opaque art fills its own box, so leave it.
        _ => return None,
    };
    let w = info.width as usize;
    let h = info.height as usize;
    let data = &buf[..w * h * channels];
    let (mut minx, mut miny, mut maxx, mut maxy) = (w, h, 0usize, 0usize);
    let mut any = false;
    for y in 0..h {
        for x in 0..w {
            if data[(y * w + x) * channels + alpha_off] > 8 {
                any = true;
                if x < minx {
                    minx = x;
                }
                if x > maxx {
                    maxx = x;
                }
                if y < miny {
                    miny = y;
                }
                if y > maxy {
                    maxy = y;
                }
            }
        }
    }
    if !any || (minx == 0 && miny == 0 && maxx == w - 1 && maxy == h - 1) {
        return None;
    }
    let tw = maxx - minx + 1;
    let th = maxy - miny + 1;
    // Always emit RGBA-8; grayscale+alpha is widened to R=G=B=gray so the land has one format.
    let mut cropped = vec![0u8; tw * th * 4];
    for y in 0..th {
        for x in 0..tw {
            let sp = ((miny + y) * w + (minx + x)) * channels;
            let dp = (y * tw + x) * 4;
            if channels == 4 {
                cropped[dp..dp + 4].copy_from_slice(&data[sp..sp + 4]);
            } else {
                let (g, a) = (data[sp], data[sp + 1]);
                cropped[dp] = g;
                cropped[dp + 1] = g;
                cropped[dp + 2] = g;
                cropped[dp + 3] = a;
            }
        }
    }
    // Ground-contact column: centre of the bottom-most opaque row of the cropped image. The bottom
    // row (th-1) is guaranteed to hold content (it's the max-y of the alpha scan). Anchoring the
    // sprite here — not at 0.5 — sits the asset's real base on the tile, edge-walls included.
    let by = th - 1;
    let (mut lo, mut hi) = (tw, 0usize);
    for x in 0..tw {
        if cropped[(by * tw + x) * 4 + 3] > 8 {
            if x < lo {
                lo = x;
            }
            if x > hi {
                hi = x;
            }
        }
    }
    let anchor_x = if hi >= lo {
        ((lo + hi) as f32 / 2.0) / (tw as f32)
    } else {
        0.5
    };
    let mut out: Vec<u8> = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, tw as u32, th as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(&cropped).ok()?;
    }
    Some((out, anchor_x))
}

// Built-in injectable assets: terrain blocks (stackable cubes), themed trees/bushes, and rock/mountain
// props. Seeded (idempotently) into the shared assets library so they appear in the Inject picker and
// place/stack via the same path as user-uploaded assets. Trees/bushes/rocks reuse the tile byte consts.
const BUILTIN_INJECTABLES: &[(&str, &[u8])] = &[
    // blocks (stackable cubes)
    ("block_temperate_grass.png", TILE_BLOCK_TEMPERATE_GRASS),
    ("block_temperate_forest.png", TILE_BLOCK_TEMPERATE_FOREST),
    ("block_temperate_road.png", TILE_BLOCK_TEMPERATE_ROAD),
    ("block_temperate_water.png", TILE_BLOCK_TEMPERATE_WATER),
    ("block_snow_grass.png", TILE_BLOCK_SNOW_GRASS),
    ("block_snow_forest.png", TILE_BLOCK_SNOW_FOREST),
    ("block_snow_road.png", TILE_BLOCK_SNOW_ROAD),
    ("block_snow_water.png", TILE_BLOCK_SNOW_WATER),
    ("block_desert_grass.png", TILE_BLOCK_DESERT_GRASS),
    ("block_desert_forest.png", TILE_BLOCK_DESERT_FOREST),
    ("block_desert_road.png", TILE_BLOCK_DESERT_ROAD),
    ("block_desert_water.png", TILE_BLOCK_DESERT_WATER),
    ("block_volcanic_grass.png", TILE_BLOCK_VOLCANIC_GRASS),
    ("block_volcanic_forest.png", TILE_BLOCK_VOLCANIC_FOREST),
    ("block_volcanic_road.png", TILE_BLOCK_VOLCANIC_ROAD),
    ("block_volcanic_water.png", TILE_BLOCK_VOLCANIC_WATER),
    // trees
    ("tree_temperate_1.png", TILE_TREE),
    ("tree_temperate_2.png", TILE_TREE2),
    ("tree_temperate_3.png", TILE_TREE_TALL),
    ("tree_snow_1.png", TILE_SNOW_TREE_1),
    ("tree_snow_2.png", TILE_SNOW_TREE_2),
    ("tree_snow_3.png", TILE_SNOW_TREE_3),
    ("tree_desert_1.png", TILE_DESERT_TREE_1),
    ("tree_desert_2.png", TILE_DESERT_TREE_2),
    ("tree_volcanic_1.png", TILE_VOLCANIC_TREE_1),
    ("tree_volcanic_2.png", TILE_VOLCANIC_TREE_2),
    ("tree_volcanic_3.png", TILE_VOLCANIC_TREE_3),
    // bushes
    ("bush_temperate_1.png", TILE_BUSH_1),
    ("bush_temperate_2.png", TILE_BUSH_2),
    ("bush_temperate_3.png", TILE_BUSH_3),
    ("bush_temperate_4.png", TILE_BUSH_4),
    ("bush_temperate_5.png", TILE_BUSH_5),
    ("bush_snow_1.png", TILE_SNOW_BUSH_1),
    ("bush_snow_2.png", TILE_SNOW_BUSH_2),
    ("bush_snow_3.png", TILE_SNOW_BUSH_3),
    ("bush_snow_4.png", TILE_SNOW_BUSH_4),
    ("bush_snow_5.png", TILE_SNOW_BUSH_5),
    ("bush_desert_1.png", TILE_DESERT_BUSH_1),
    ("bush_desert_2.png", TILE_DESERT_BUSH_2),
    ("bush_desert_3.png", TILE_DESERT_BUSH_3),
    ("bush_desert_4.png", TILE_DESERT_BUSH_4),
    ("bush_desert_5.png", TILE_DESERT_BUSH_5),
    ("bush_desert_6.png", TILE_DESERT_BUSH_6),
    ("bush_volcanic_1.png", TILE_VOLCANIC_BUSH_1),
    ("bush_volcanic_2.png", TILE_VOLCANIC_BUSH_2),
    ("bush_volcanic_3.png", TILE_VOLCANIC_BUSH_3),
    ("bush_volcanic_4.png", TILE_VOLCANIC_BUSH_4),
    ("bush_volcanic_5.png", TILE_VOLCANIC_BUSH_5),
    // rocks / mountains
    ("rock_grey_1.png", TILE_ROCK_GREY_1),
    ("rock_grey_2.png", TILE_ROCK_GREY_2),
    ("rock_grey_3.png", TILE_ROCK_GREY_3),
    ("rock_grey_4.png", TILE_ROCK_GREY_4),
    ("rock_red_1.png", TILE_ROCK_RED_1),
    ("rock_red_2.png", TILE_ROCK_RED_2),
    ("rock_red_3.png", TILE_ROCK_RED_3),
    ("rock_red_4.png", TILE_ROCK_RED_4),
    ("rock_grey_5.png", TILE_ROCK_GREY_5),
    ("rock_grey_6.png", TILE_ROCK_GREY_6),
    ("rock_grey_7.png", TILE_ROCK_GREY_7),
    ("rock_grey_8.png", TILE_ROCK_GREY_8),
    ("rock_red_5.png", TILE_ROCK_RED_5),
    ("rock_red_6.png", TILE_ROCK_RED_6),
    ("rock_red_7.png", TILE_ROCK_RED_7),
    ("rock_red_8.png", TILE_ROCK_RED_8),
    // new road pieces (injectable) + buildings (enterable)
    ("road_desert_cross.png", TILE_ROAD_DESERT_CROSS),
    ("road_desert_straight.png", TILE_ROAD_DESERT_STRAIGHT),
    ("road_desert_turnL.png", TILE_ROAD_DESERT_TURNL),
    ("road_desert_turnR.png", TILE_ROAD_DESERT_TURNR),
    ("road_ice_cross.png", TILE_ROAD_ICE_CROSS),
    ("road_ice_straight.png", TILE_ROAD_ICE_STRAIGHT),
    ("road_ice_turnL.png", TILE_ROAD_ICE_TURNL),
    ("road_ice_turnR.png", TILE_ROAD_ICE_TURNR),
    ("road_lunar_cross.png", TILE_ROAD_LUNAR_CROSS),
    ("road_lunar_straight.png", TILE_ROAD_LUNAR_STRAIGHT),
    ("road_lunar_turnL.png", TILE_ROAD_LUNAR_TURNL),
    ("road_lunar_turnR.png", TILE_ROAD_LUNAR_TURNR),
    ("road_stone_cross.png", TILE_ROAD_STONE_CROSS),
    ("road_stone_straight.png", TILE_ROAD_STONE_STRAIGHT),
    ("road_stone_turnL.png", TILE_ROAD_STONE_TURNL),
    ("road_stone_turnR.png", TILE_ROAD_STONE_TURNR),
    ("road_volc_cross.png", TILE_ROAD_VOLC_CROSS),
    ("road_volc_straight.png", TILE_ROAD_VOLC_STRAIGHT),
    ("road_volc_turnL.png", TILE_ROAD_VOLC_TURNL),
    ("road_volc_turnR.png", TILE_ROAD_VOLC_TURNR),
    ("building_cyber_1.png", TILE_BUILDING_CYBER_1),
    ("building_cyber_2.png", TILE_BUILDING_CYBER_2),
    ("building_cyber_3.png", TILE_BUILDING_CYBER_3),
    ("building_cyber_4.png", TILE_BUILDING_CYBER_4),
    ("building_cyber_5.png", TILE_BUILDING_CYBER_5),
    // (car tile removed)
    ("building_cyber_7.png", TILE_BUILDING_CYBER_7),
    ("building_cyber_8.png", TILE_BUILDING_CYBER_8),
    ("building_cyber_9.png", TILE_BUILDING_CYBER_9),
    ("building_cyber_10.png", TILE_BUILDING_CYBER_10),
    ("building_cyber_11.png", TILE_BUILDING_CYBER_11),
    ("building_cyber_12.png", TILE_BUILDING_CYBER_12),
    // (car tile removed)
    ("building_cyber_14.png", TILE_BUILDING_CYBER_14),
    ("building_cyber_15.png", TILE_BUILDING_CYBER_15),
    ("building_cyber_16.png", TILE_BUILDING_CYBER_16),
    ("building_cyber_17.png", TILE_BUILDING_CYBER_17),
    ("building_cyber_18.png", TILE_BUILDING_CYBER_18),
    ("building_cyber_19.png", TILE_BUILDING_CYBER_19),
    // (car tile removed)
    ("building_cyber_21.png", TILE_BUILDING_CYBER_21),
    ("building_cyber_22.png", TILE_BUILDING_CYBER_22),
    ("building_cyber_23.png", TILE_BUILDING_CYBER_23),
    ("building_cyber_24.png", TILE_BUILDING_CYBER_24),
    ("building_desert_1.png", TILE_BUILDING_DESERT_1),
    ("building_desert_2.png", TILE_BUILDING_DESERT_2),
    ("building_desert_3.png", TILE_BUILDING_DESERT_3),
    ("building_desert_4.png", TILE_BUILDING_DESERT_4),
    // (car tile removed)
    ("building_desert_6.png", TILE_BUILDING_DESERT_6),
    ("building_desert_7.png", TILE_BUILDING_DESERT_7),
    ("building_desert_8.png", TILE_BUILDING_DESERT_8),
    ("building_mars_1.png", TILE_BUILDING_MARS_1),
    ("building_mars_2.png", TILE_BUILDING_MARS_2),
    ("building_mars_3.png", TILE_BUILDING_MARS_3),
    ("building_mars_4.png", TILE_BUILDING_MARS_4),
    // (car tile removed)
    ("building_mars_6.png", TILE_BUILDING_MARS_6),
    ("building_mars_7.png", TILE_BUILDING_MARS_7),
    ("building_mars_8.png", TILE_BUILDING_MARS_8),
    // interior furniture
    ("furniture_1.png", TILE_FURNITURE_1),
    ("furniture_2.png", TILE_FURNITURE_2),
    ("furniture_3.png", TILE_FURNITURE_3),
    ("furniture_4.png", TILE_FURNITURE_4),
    ("furniture_5.png", TILE_FURNITURE_5),
    ("furniture_6.png", TILE_FURNITURE_6),
    ("furniture_7.png", TILE_FURNITURE_7),
    ("furniture_8.png", TILE_FURNITURE_8),
    ("furniture_9.png", TILE_FURNITURE_9),
    ("furniture_10.png", TILE_FURNITURE_10),
    ("furniture_11.png", TILE_FURNITURE_11),
    ("furniture_12.png", TILE_FURNITURE_12),
    ("furniture_13.png", TILE_FURNITURE_13),
    ("furniture_14.png", TILE_FURNITURE_14),
    ("furniture_15.png", TILE_FURNITURE_15),
    ("furniture_16.png", TILE_FURNITURE_16),
    ("furniture_17.png", TILE_FURNITURE_17),
    ("furniture_18.png", TILE_FURNITURE_18),
    ("furniture_19.png", TILE_FURNITURE_19),
    ("furniture_20.png", TILE_FURNITURE_20),
    ("furniture_21.png", TILE_FURNITURE_21),
    ("furniture_22.png", TILE_FURNITURE_22),
    ("furniture_23.png", TILE_FURNITURE_23),
    ("furniture_24.png", TILE_FURNITURE_24),
    ("furniture_25.png", TILE_FURNITURE_25),
    ("furniture_26.png", TILE_FURNITURE_26),
    ("furniture_27.png", TILE_FURNITURE_27),
    ("furniture_28.png", TILE_FURNITURE_28),
    ("furniture_29.png", TILE_FURNITURE_29),
    ("furniture_30.png", TILE_FURNITURE_30),
    ("furniture_31.png", TILE_FURNITURE_31),
    ("furniture_32.png", TILE_FURNITURE_32),
    ("furniture_33.png", TILE_FURNITURE_33),
    ("furniture_34.png", TILE_FURNITURE_34),
    ("furniture_35.png", TILE_FURNITURE_35),
    ("furniture_36.png", TILE_FURNITURE_36),
    ("furniture_37.png", TILE_FURNITURE_37),
    ("furniture_38.png", TILE_FURNITURE_38),
    ("furniture_39.png", TILE_FURNITURE_39),
    ("furniture_40.png", TILE_FURNITURE_40),
    ("furniture_41.png", TILE_FURNITURE_41),
    ("furniture_42.png", TILE_FURNITURE_42),
    ("furniture_43.png", TILE_FURNITURE_43),
    ("furniture_44.png", TILE_FURNITURE_44),
    ("furniture_45.png", TILE_FURNITURE_45),
    ("furniture_46.png", TILE_FURNITURE_46),
    ("furniture_47.png", TILE_FURNITURE_47),
    ("furniture_48.png", TILE_FURNITURE_48),
    ("furniture_49.png", TILE_FURNITURE_49),
    ("furniture_50.png", TILE_FURNITURE_50),
    ("furniture_51.png", TILE_FURNITURE_51),
    ("furniture_52.png", TILE_FURNITURE_52),
    ("furniture_53.png", TILE_FURNITURE_53),
    ("furniture_54.png", TILE_FURNITURE_54),
    ("furniture_55.png", TILE_FURNITURE_55),
    ("furniture_56.png", TILE_FURNITURE_56),
    ("furniture_57.png", TILE_FURNITURE_57),
    ("furniture_58.png", TILE_FURNITURE_58),
    ("furniture_59.png", TILE_FURNITURE_59),
    ("furniture_60.png", TILE_FURNITURE_60),
    ("furniture_61.png", TILE_FURNITURE_61),
    ("furniture_62.png", TILE_FURNITURE_62),
    ("furniture_63.png", TILE_FURNITURE_63),
    ("furniture_64.png", TILE_FURNITURE_64),
    ("furniture_65.png", TILE_FURNITURE_65),
    ("furniture_66.png", TILE_FURNITURE_66),
    ("furniture_67.png", TILE_FURNITURE_67),
    ("furniture_68.png", TILE_FURNITURE_68),
    ("furniture_69.png", TILE_FURNITURE_69),
    ("furniture_70.png", TILE_FURNITURE_70),
    ("furniture_71.png", TILE_FURNITURE_71),
    ("furniture_72.png", TILE_FURNITURE_72),
    ("furniture_73.png", TILE_FURNITURE_73),
    ("furniture_74.png", TILE_FURNITURE_74),
    ("furniture_75.png", TILE_FURNITURE_75),
    ("furniture_76.png", TILE_FURNITURE_76),
    ("furniture_77.png", TILE_FURNITURE_77),
    ("furniture_78.png", TILE_FURNITURE_78),
    ("furniture_79.png", TILE_FURNITURE_79),
    ("furniture_80.png", TILE_FURNITURE_80),
];
fn is_builtin_road_asset(name: &str) -> bool {
    name.starts_with("road_") && name.ends_with(".png")
}

// Write missing built-ins into the assets dir. User assets are preserved, but built-in road pieces
// are refreshed because older seeded copies had arrow markings and mismatched bounds.
fn seed_builtin_assets(dir: &std::path::Path) {
    for &(name, bytes) in BUILTIN_INJECTABLES {
        let path = dir.join(name);
        if !path.exists() || is_builtin_road_asset(name) {
            let _ = std::fs::write(&path, bytes);
        }
    }
}

pub(super) fn assets_get(mem: &MemCli, query: &str) -> Response {
    let dir = match canvas_root(mem) {
        Ok(root) => root.join("assets"),
        Err(resp) => return resp,
    };
    if let Err(error) = std::fs::create_dir_all(&dir) {
        return Response::error(format!("create assets dir: {error}"));
    }
    seed_builtin_assets(&dir); // ensure the built-in blocks/trees/rocks are always in the inject library
                               // ?file=<name> → one asset's bytes, base64. Allows a bare file or one sub-folder level (a
                               // character asset's sheet); rejects `..`/absolute traversal — only Normal path components.
    if let Some(raw) = assets_query_file(query) {
        let mut safe = std::path::PathBuf::new();
        for comp in std::path::Path::new(&raw).components() {
            match comp {
                std::path::Component::Normal(c) => safe.push(c),
                _ => return Response::bad_request("invalid asset path"),
            }
        }
        return match std::fs::read(dir.join(&safe)) {
            Ok(bytes) => {
                // `&raw=1` → the raw image bytes with an image content-type, so a picker can use a plain
                // <img src> thumbnail (native lazy-loading) instead of decoding base64 JSON per asset.
                if query.split('&').any(|p| p == "raw=1") {
                    let lower = safe.to_string_lossy().to_lowercase();
                    let ct = if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
                        "image/jpeg"
                    } else {
                        "image/png"
                    };
                    return Response::new(200, ct, bytes);
                }
                // `ax` = ground-contact column (0..1) of the trimmed art — the land asks the host
                // for this (verb `asset.anchor`) and anchors the sprite there so edge-walls don't
                // float. 0.5 for opaque/undecodable art (symmetric props are centre-anchored anyway).
                let ax = match safe.to_string_lossy().to_lowercase().ends_with(".png") {
                    true => trim_png(&bytes).map(|(_, a)| a).unwrap_or(0.5),
                    false => 0.5,
                };
                Response::json(
                    serde_json::json!({ "name": safe.to_string_lossy(), "base64": base64_encode(&bytes), "ax": ax })
                        .to_string(),
                )
            }
            Err(error) => Response::error(format!("read asset: {error}")),
        };
    }
    // else → list injectable assets: top-level images (kind:image) + sub-folder character assets
    // (a folder with an asset.json describing its sheet + animations).
    let mut assets: Vec<serde_json::Value> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if path.is_file() {
                let lower = name.to_lowercase();
                if lower.ends_with(".png") || lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
                    let stem = name
                        .rsplit_once('.')
                        .map(|(s, _)| s)
                        .unwrap_or(&name)
                        .to_string();
                    assets.push(serde_json::json!({ "name": stem, "file": name, "kind": "image" }));
                }
            } else if path.is_dir() {
                if let Ok(txt) = std::fs::read_to_string(path.join("asset.json")) {
                    if let Ok(meta) = serde_json::from_str::<serde_json::Value>(&txt) {
                        let media = meta.get("media").cloned().unwrap_or(serde_json::json!({}));
                        if let Some(mfile) = media.get("file").and_then(|f| f.as_str()) {
                            assets.push(serde_json::json!({
                                "name": meta.get("name").cloned().unwrap_or(serde_json::json!(name.clone())),
                                "file": format!("{name}/{mfile}"),
                                "kind": meta.get("kind").cloned().unwrap_or(serde_json::json!("sprite2d")),
                                "media": media,
                            }));
                        }
                    }
                }
            }
        }
    }
    assets.sort_by(|a, b| {
        a.get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .cmp(
                b.get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(""),
            )
    });
    Response::json(
        serde_json::json!({ "dir": dir.to_string_lossy(), "assets": assets }).to_string(),
    )
}

fn assets_query_file(query: &str) -> Option<String> {
    // Reuses the module's existing `percent_decode` (defined above) so an encoded sub-path
    // (`droid_cop%2F…`) resolves back to `droid_cop/…` before we read it under the assets dir.
    let raw = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("file="))?;
    Some(percent_decode(raw))
}

/// Standard-alphabet base64 (self-contained, so the route carries no new dependency).
fn base64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = chunk.get(1).copied().unwrap_or(0) as usize;
        let b2 = chunk.get(2).copied().unwrap_or(0) as usize;
        out.push(T[b0 >> 2] as char);
        out.push(T[((b0 & 0x03) << 4) | (b1 >> 4)] as char);
        out.push(if chunk.len() > 1 {
            T[((b1 & 0x0f) << 2) | (b2 >> 6)] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[b2 & 0x3f] as char
        } else {
            '='
        });
    }
    out
}

/// `GET /api/canvas/projects`: the saved site projects under `<store>/canvas/` (each
/// immediate subfolder), so the Studio's Open button can show a "pick a project"
/// explorer instead of making the user type a path. Internal dirs (`.checkpoints`,
/// dotfolders) are skipped; newest-modified first.
pub(super) fn canvas_projects_get(mem: &MemCli) -> Response {
    let empty = || serde_json::json!({ "root": "", "projects": [] }).to_string();
    let canvas = match canvas_root(mem) {
        Ok(canvas) => canvas,
        Err(_) => return Response::json(empty()),
    };
    let mut projects: Vec<serde_json::Value> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&canvas) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            projects.push(serde_json::json!({
                "name": name,
                "path": path.to_string_lossy(),
                "files": folder_files(&path).len(),
                "has_index": path.join("index.html").is_file(),
                "mtime": folder_mtime(&path),
            }));
        }
    }
    projects.sort_by(|a, b| {
        b.get("mtime")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
            .cmp(
                &a.get("mtime")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0),
            )
    });
    Response::json(
        serde_json::json!({ "root": canvas.to_string_lossy(), "projects": projects }).to_string(),
    )
}

/// `GET /api/atlas` (Phase 6): the engine-neutral World Map. Crawls the local Studio
/// projects for stamped `concierge-land.json` manifests, verifies the signed manifest,
/// reads the signed core (name, renderer, coordinates, portals), and places each as an island. **Anonymous by
/// default:** an island sits in the location-free ocean unless the Anonymity Switch is
/// opted in — only then is this node's real geo even computed. Auto-portals link the
/// owner's own spaces. Maps every land regardless of renderer.
pub(super) fn atlas_json(mem: &MemCli, options: &GuiOptions) -> Response {
    let settings = mem.homestead_settings().unwrap_or_default();

    let mut lands: Vec<concierge_core::homestead::AtlasLand> = Vec::new();
    if let Ok(root) = canvas_root(mem) {
        if let Ok(entries) = std::fs::read_dir(&root) {
            for entry in entries.flatten() {
                let manifest = entry.path().join("concierge-land.json");
                if !manifest.is_file() {
                    continue;
                }
                let Ok(bytes) = std::fs::read(&manifest) else {
                    continue;
                };
                let Ok(manifest) =
                    serde_json::from_slice::<concierge_core::homestead::LandManifest>(&bytes)
                else {
                    continue;
                };
                if concierge_core::homestead::validate_core_and_render(
                    &manifest.core,
                    &manifest.render,
                )
                .is_err()
                    || !manifest.verify()
                {
                    continue;
                }
                lands.push(concierge_core::homestead::AtlasLand::owned_manifest(
                    manifest,
                ));
            }
        }
    }

    // Privacy: only derive a real location when the owner has opted in. Otherwise we
    // never even look at our own address.
    let self_geo = if settings.geo_opt_in {
        let addrs = match options.chat.lock() {
            Ok(guard) => match guard.as_ref() {
                Some(chat) => chat.addrs.lock().map(|a| a.clone()).unwrap_or_default(),
                None => Vec::new(),
            },
            Err(_) => Vec::new(),
        };
        crate::geoip::locate_addrs(&addrs).map(|(lat, lon, _)| (lat, lon))
    } else {
        None
    };

    let islands =
        concierge_core::homestead::build_atlas_from_lands(&lands, settings.geo_opt_in, self_geo);
    Response::json(
        serde_json::json!({
            "geo_opt_in": settings.geo_opt_in,
            "ocean_span": concierge_core::homestead::ATLAS_OCEAN_SPAN,
            "islands": islands,
        })
        .to_string(),
    )
}

/// `GET /api/youtube/videos`: every rendered video (.webm/.mp4/.mov/.mkv) under the
/// canvas root, with its **absolute** path — so the YouTube upload picker can hand a
/// path the core's `validate_upload_source` accepts (it must sit inside the canvas
/// output). Mirrors `canvas_projects_get`; read-only; newest-modified first.
pub(super) fn canvas_videos_get(mem: &MemCli) -> Response {
    let empty = || serde_json::json!({ "root": "", "videos": [] }).to_string();
    let canvas = match canvas_root(mem) {
        Ok(canvas) => canvas,
        Err(_) => return Response::json(empty()),
    };
    let is_video = |name: &str| {
        let lower = name.to_ascii_lowercase();
        lower.ends_with(".webm")
            || lower.ends_with(".mp4")
            || lower.ends_with(".mov")
            || lower.ends_with(".mkv")
    };
    let mut videos: Vec<serde_json::Value> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&canvas) {
        for entry in entries.flatten() {
            let dir = entry.path();
            let Ok(metadata) = std::fs::symlink_metadata(&dir) else {
                continue;
            };
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                continue;
            }
            let project = entry.file_name().to_string_lossy().to_string();
            if project.starts_with('.') {
                continue;
            }
            for rel in folder_files(&dir) {
                if !is_video(&rel) {
                    continue;
                }
                let abs = dir.join(&rel);
                let mtime = std::fs::symlink_metadata(&abs)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let size = std::fs::symlink_metadata(&abs)
                    .map(|m| m.len())
                    .unwrap_or(0);
                videos.push(serde_json::json!({
                    "project": project,
                    "rel": rel,
                    "path": abs.to_string_lossy(),
                    "size": size,
                    "mtime": mtime,
                }));
            }
        }
    }
    videos.sort_by(|a, b| {
        b.get("mtime")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
            .cmp(
                &a.get("mtime")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0),
            )
    });
    Response::json(
        serde_json::json!({ "root": canvas.to_string_lossy(), "videos": videos }).to_string(),
    )
}

/// `POST /api/canvas/open`: register a site source folder for live preview. Returns
/// a token (used in `/canvas-preview/<token>/…`), the file list, and the mtime.
pub(super) fn mutation_canvas_open(mem: &MemCli, options: &GuiOptions, body: &str) -> Response {
    let value = match parse_body(body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let folder = match body_str(&value, "folder") {
        Ok(folder) => folder.trim(),
        Err(response) => return response,
    };
    if folder.is_empty() {
        return Response::bad_request("a folder path is required");
    }
    let canon = match require_canvas_dir(mem, std::path::Path::new(folder)) {
        Ok(canon) => canon,
        Err(response) => return response,
    };
    let token = preview_token(&canon);
    if let Ok(mut dirs) = options.preview_dirs.lock() {
        if !dirs.contains_key(&token) && dirs.len() >= MAX_PREVIEW_DIRS {
            return Response::too_many_requests();
        }
        dirs.insert(token.clone(), canon.clone());
    }
    // `peek: true` registers the preview without claiming the active slot. The Homestead tab
    // merely *views* a land (and switches between them), so it must not silently re-point
    // Studio's open project or the MCP write target the way a real Studio "open" does.
    let peek = value
        .get("peek")
        .map(|v| v.as_bool() == Some(true) || v.as_str() == Some("true"))
        .unwrap_or(false);
    // Mark this as the active project so MCP write tools target it (see set_active_project).
    if !peek {
        if let Some(name) = canon.file_name().and_then(|n| n.to_str()) {
            set_active_project(mem, name);
        }
    }
    Response::json(
        serde_json::json!({
            "ok": true,
            "token": token,
            "files": folder_files(&canon),
            "mtime": folder_mtime(&canon),
            "has_index": canon.join("index.html").is_file(),
        })
        .to_string(),
    )
}

/// `GET /api/canvas/files?token=`: the folder's file list + mtime + whether it has
/// an index.html (so the builder can show the AI's files and a publish-readiness hint).
pub(super) fn canvas_files_get(mem: &MemCli, options: &GuiOptions, query: &str) -> Response {
    let token = parse_query(query).get("token").cloned().unwrap_or_default();
    match registered_canvas_dir(mem, options, &token) {
        Ok(dir) => Response::json(
            serde_json::json!({
                "files": folder_files(&dir),
                "mtime": folder_mtime(&dir),
                "has_index": dir.join("index.html").is_file(),
            })
            .to_string(),
        ),
        Err(response) => response,
    }
}

/// `GET /api/canvas/mtime?token=`: the folder's newest mtime, for hot-reload polling.
pub(super) fn canvas_mtime_get(mem: &MemCli, options: &GuiOptions, query: &str) -> Response {
    let token = parse_query(query).get("token").cloned().unwrap_or_default();
    match registered_canvas_dir(mem, options, &token) {
        Ok(dir) => Response::json(serde_json::json!({ "mtime": folder_mtime(&dir) }).to_string()),
        Err(response) => response,
    }
}

/// Serve `/canvas-preview/<token>/<relpath>` from the registered folder, read-only
/// and fenced to that folder (no path traversal). This is what the preview iframe
/// loads, so a multi-file site renders with correct relative links.
pub(super) fn canvas_preview_serve(mem: &MemCli, options: &GuiOptions, rest: &str) -> Response {
    let (token, relpath) = rest.split_once('/').unwrap_or((rest, ""));
    // A `?…` suffix (e.g. `prop.png?trim=1`) is a serve-time directive, not part of the filename.
    let (relpath, query) = relpath.split_once('?').unwrap_or((relpath, ""));
    let want_trim = query.contains("trim=1");
    let relpath = percent_decode(relpath);
    let relpath = if relpath.trim_matches('/').is_empty() {
        "index.html".to_string()
    } else {
        relpath
    };
    let Some(relpath) = safe_rel_path(&relpath) else {
        return Response::forbidden();
    };
    let Some(registered) = options
        .preview_dirs
        .lock()
        .ok()
        .and_then(|d| d.get(token).cloned())
    else {
        return Response::not_found();
    };
    let dir = match require_canvas_dir(mem, &registered) {
        Ok(dir) => dir,
        Err(response) if response.status == 400 => return Response::not_found(),
        Err(response) => return response,
    };
    let candidate = dir.join(&relpath);
    if reject_symlink_components(
        &match canvas_root(mem) {
            Ok(root) => root,
            Err(response) => return response,
        },
        &candidate,
    )
    .is_err()
    {
        return Response::forbidden();
    }
    let canon = match candidate.canonicalize() {
        Ok(canon) => canon,
        Err(_) => return Response::not_found(),
    };
    if !canon.starts_with(&dir) {
        return Response::forbidden();
    }
    if !canon.is_file() {
        return Response::not_found();
    }
    match std::fs::read(&canon) {
        Ok(bytes) => {
            // The land requests props/buildings with `?trim=1`; crop their transparent padding so the
            // sprite is content-tight. Floor tiles and character sheets load without the flag, so
            // their bytes pass through untouched. (The ground-contact ANCHOR is delivered separately
            // via the `asset.anchor` RPC — see app.js — not via a header the sandbox can't read.)
            let bytes = if want_trim && canon.to_string_lossy().to_lowercase().ends_with(".png") {
                trim_png(&bytes).map(|(t, _)| t).unwrap_or(bytes)
            } else {
                bytes
            };
            let mut response = Response::new(200, site_media_type(&canon.to_string_lossy()), bytes);
            response.embeddable = true;
            response.csp = Some(PREVIEW_CSP);
            // The preview iframe runs sandboxed with an OPAQUE (null) origin, so it can't reach
            // the parent's CSRF token or API. But ES modules + importmaps fetch in CORS mode, and
            // a null→loopback fetch is cross-origin — without these headers the vendored
            // `three.module.min.js` and a module `app.js` are blocked ("from origin 'null' …
            // blocked by CORS policy"). These are the user's own staged static files (no secrets);
            // the CSRF-gated mutation API sends no such header, so sandbox isolation is preserved.
            response
                .headers
                .push(("Access-Control-Allow-Origin".to_string(), "*".to_string()));
            response.headers.push((
                "Cross-Origin-Resource-Policy".to_string(),
                "cross-origin".to_string(),
            ));
            response
        }
        Err(_) => Response::not_found(),
    }
}

#[cfg(test)]
mod presence_tests {
    use super::parse_presence;

    #[test]
    fn parses_a_presence_envelope_the_publisher_produces() {
        // Exactly the wire mutation_homestead_presence publishes to the land topic.
        let wire = r#"{"type":"presence","land":"/ipns/k2land","beacon":{"agent":"aid123","name":"Scholar","loc":{"place":"interior","building":"gearheads@4,5"},"x":320.0,"y":540.0,"facing":"left","state":"walk","t":42}}"#;
        let (land, beacon) = parse_presence(wire).expect("presence envelope should parse");
        assert_eq!(land, "/ipns/k2land");
        assert_eq!(beacon.get("agent").and_then(|v| v.as_str()), Some("aid123"));
        assert_eq!(
            beacon
                .get("loc")
                .and_then(|l| l.get("building"))
                .and_then(|b| b.as_str()),
            Some("gearheads@4,5")
        );
    }

    #[test]
    fn does_not_mistake_chat_or_junk_for_presence() {
        // A chat/room message must fall through so it still reaches the DAG, not the presence store.
        assert!(parse_presence(r#"{"type":"message","text":"hi"}"#).is_none());
        assert!(parse_presence(r#"{"foo":"bar"}"#).is_none());
        assert!(parse_presence("not json at all").is_none());
        // A presence type missing land or beacon is incomplete → ignored (no partial inserts).
        assert!(parse_presence(r#"{"type":"presence"}"#).is_none());
        assert!(parse_presence(r#"{"type":"presence","land":"L"}"#).is_none());
    }
}
