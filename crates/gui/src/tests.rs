#[cfg(test)]
mod tests {
    use super::*;
    use concierge_core::{cid_link, naming::ContactCard, CoreBinding, GcPolicy, Identity, Node};
    use std::io::{Read, Write};
    use std::path::Path;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn store() -> (tempfile::TempDir, MemCli) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mem = MemCli::new(dir.path());
        (dir, mem)
    }

    /// RAII: disable kernel routing for the duration of a test (`CONCIERGE_NO_KERNEL=1`) while
    /// holding `ENV_LOCK`. Read routes prefer a running kernel (`kernel_get` → `send_supervised`,
    /// which will even spawn one), so without this an in-process test on a machine with a live
    /// node would read the *real* store instead of its tempdir `mem`. Serialized against the
    /// kernel-routing tests (`with_kernel_env`/`with_kernel_disabled`), which also take `ENV_LOCK`.
    struct KernelOff {
        _lock: std::sync::MutexGuard<'static, ()>,
        prev: Option<std::ffi::OsString>,
    }
    impl KernelOff {
        fn on() -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            let prev = std::env::var_os("CONCIERGE_NO_KERNEL");
            std::env::set_var("CONCIERGE_NO_KERNEL", "1");
            Self { _lock: lock, prev }
        }
    }
    impl Drop for KernelOff {
        fn drop(&mut self) {
            match self.prev.take() {
                Some(value) => std::env::set_var("CONCIERGE_NO_KERNEL", value),
                None => std::env::remove_var("CONCIERGE_NO_KERNEL"),
            }
        }
    }

    /// RAII: disable the libp2p chat node (`CONCIERGE_NO_CHAT=1`) while holding `ENV_LOCK`,
    /// so wire-pairing/message routes record locally instead of spawning a real node
    /// (ports, mDNS) inside a test. Callers treat the failure as "queued for later".
    struct ChatOff {
        _lock: std::sync::MutexGuard<'static, ()>,
        prev: Option<std::ffi::OsString>,
    }
    impl ChatOff {
        fn on() -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            let prev = std::env::var_os("CONCIERGE_NO_CHAT");
            std::env::set_var("CONCIERGE_NO_CHAT", "1");
            Self { _lock: lock, prev }
        }
    }
    impl Drop for ChatOff {
        fn drop(&mut self) {
            match self.prev.take() {
                Some(value) => std::env::set_var("CONCIERGE_NO_CHAT", value),
                None => std::env::remove_var("CONCIERGE_NO_CHAT"),
            }
        }
    }

    fn canvas_project(mem: &MemCli, name: &str) -> std::path::PathBuf {
        let path = mem.store_dir().unwrap().join("canvas").join(name);
        std::fs::create_dir_all(&path).expect("canvas project dir");
        path
    }

    fn signed_land_json(
        mem: &MemCli,
        options: &GuiOptions,
        csrf: &str,
        name: &str,
        renderer: &str,
    ) -> String {
        let render = match renderer {
            "babylon3d" => serde_json::json!({"babylon3d": {"scene": format!("{name}.glb")}}),
            _ => serde_json::json!({"phaser2d": {"tilemap": format!("{name}.json")}}),
        };
        let request_body = serde_json::json!({
            "name": name,
            "coordinates": { "x": 0, "y": 0 },
            "renderer": renderer,
            "portals": [],
            "residents": [],
            "render": render,
        })
        .to_string();
        let response = route_request(
            mem,
            options,
            &post(
                "/api/homestead/land/build",
                &request_body,
                Some("127.0.0.1:4173"),
                Some("http://127.0.0.1:4173"),
                Some(csrf),
            ),
        );
        assert_eq!(
            response.status,
            200,
            "signing land {name} failed: {}",
            body(&response)
        );
        body(&response)
    }

    fn body(response: &Response) -> String {
        String::from_utf8_lossy(&response.body).into_owned()
    }

    fn put_named(mem: &MemCli, name: &str, text: &str) -> Cid {
        let cid = mem
            .put_node(&Node {
                kind: "memory".to_string(),
                fields_json: serde_json::json!({ "text": text, "kind": "project" }).to_string(),
            })
            .expect("put");
        mem.bind(name, &cid).expect("bind");
        cid
    }

    #[cfg(unix)]
    fn with_kernel_env<R>(workdir: &Path, f: impl FnOnce() -> R) -> R {
        let _guard = ENV_LOCK.lock().unwrap();
        // Routing to the kernel is on by default now (opt out via CONCIERGE_NO_KERNEL),
        // so making the fake kernel reachable is just a matter of pointing
        // `socket_path()` at its socket dir via CONCIERGE_WORKDIR.
        let old_workdir = std::env::var_os("CONCIERGE_WORKDIR");
        let old_no_kernel = std::env::var_os("CONCIERGE_NO_KERNEL");
        std::env::set_var("CONCIERGE_WORKDIR", workdir);
        std::env::remove_var("CONCIERGE_NO_KERNEL");
        let result = f();
        match old_workdir {
            Some(value) => std::env::set_var("CONCIERGE_WORKDIR", value),
            None => std::env::remove_var("CONCIERGE_WORKDIR"),
        }
        match old_no_kernel {
            Some(value) => std::env::set_var("CONCIERGE_NO_KERNEL", value),
            None => std::env::remove_var("CONCIERGE_NO_KERNEL"),
        }
        result
    }

    #[cfg(unix)]
    fn with_kernel_disabled<R>(workdir: &Path, f: impl FnOnce() -> R) -> R {
        let _guard = ENV_LOCK.lock().unwrap();
        let old_workdir = std::env::var_os("CONCIERGE_WORKDIR");
        let old_no_kernel = std::env::var_os("CONCIERGE_NO_KERNEL");
        std::env::set_var("CONCIERGE_WORKDIR", workdir);
        std::env::set_var("CONCIERGE_NO_KERNEL", "1");
        let result = f();
        match old_workdir {
            Some(value) => std::env::set_var("CONCIERGE_WORKDIR", value),
            None => std::env::remove_var("CONCIERGE_WORKDIR"),
        }
        match old_no_kernel {
            Some(value) => std::env::set_var("CONCIERGE_NO_KERNEL", value),
            None => std::env::remove_var("CONCIERGE_NO_KERNEL"),
        }
        result
    }

    fn with_workspace_env<R>(workspace: &Path, f: impl FnOnce() -> R) -> R {
        let _guard = ENV_LOCK.lock().unwrap();
        let old_workspace = std::env::var_os("CONCIERGE_WORKSPACE");
        std::env::set_var("CONCIERGE_WORKSPACE", workspace);
        let result = f();
        match old_workspace {
            Some(value) => std::env::set_var("CONCIERGE_WORKSPACE", value),
            None => std::env::remove_var("CONCIERGE_WORKSPACE"),
        }
        result
    }

    #[cfg(unix)]
    fn spawn_fake_kernel(
        workdir: &Path,
        body: serde_json::Value,
    ) -> std::thread::JoinHandle<concierge_kernel::protocol::Request> {
        use std::os::unix::net::UnixListener;

        let sock = workdir.join(".concierge/kernel.sock");
        std::fs::create_dir_all(sock.parent().unwrap()).unwrap();
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let frame = concierge_kernel::transport::read_frame(&mut stream)
                .unwrap()
                .unwrap();
            let req: concierge_kernel::protocol::Request = serde_json::from_slice(&frame).unwrap();
            let response = concierge_kernel::protocol::Response::json(req.id, 200, body.to_string());
            let bytes = serde_json::to_vec(&response).unwrap();
            concierge_kernel::transport::write_frame(&mut stream, &bytes).unwrap();
            req
        })
    }

    fn configure_fake_ipfs_backend(
        mem: &MemCli,
        dir: &Path,
        expected_requests: usize,
    ) -> std::thread::JoinHandle<()> {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake node");
        let addr = listener.local_addr().expect("addr");
        let api_url = format!("http://{addr}/api/v0");
        let join = std::thread::spawn(move || {
            for _ in 0..expected_requests {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut request = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let read = stream.read(&mut buf).expect("read request");
                    request.extend_from_slice(&buf[..read]);
                    if read == 0 || request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let headers_end = request
                    .windows(4)
                    .position(|window| window == b"\r\n\r\n")
                    .expect("headers end")
                    + 4;
                let header_text = String::from_utf8_lossy(&request[..headers_end]);
                let content_length = header_text
                    .lines()
                    .find_map(|line| {
                        line.split_once(':').and_then(|(key, value)| {
                            key.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                    })
                    .expect("content length");
                let remaining = content_length.saturating_sub(request.len() - headers_end);
                if remaining > 0 {
                    let mut body = vec![0u8; remaining];
                    stream.read_exact(&mut body).expect("read body");
                }
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    )
                    .expect("write response");
            }
        });
        let mut config = mem.config().expect("config");
        config.publishing.backend = "ipfs".to_string();
        config.publishing.ipfs_api = api_url;
        config.save_to_project_root(dir).expect("save config");
        join
    }

    #[test]
    fn index_is_the_safe_live_explorer_shell() {
        let (_dir, mem) = store();
        let response = handle(&mem, "/", "");
        let page = body(&response);
        assert_eq!(response.status, 200);
        assert!(page.contains("Visual Memory Explorer"));
        // CAR export is CLI-only now (the redundant GUI button was removed).
        assert!(!page.contains("Export-CAR"));
        assert!(
            !page.contains("innerHTML"),
            "store data must never enter innerHTML"
        );
    }

    #[test]
    fn names_record_and_meta_endpoints_return_live_data() {
        let (_dir, mem) = store();
        let _kernel_off = KernelOff::on();
        let cid = put_named(&mem, "latest", "<img src=x onerror=alert(1)>");
        let names = body(&handle(&mem, "/api/names", ""));
        let record = body(&handle(&mem, "/api/record", "name=latest"));
        let options = GuiOptions::new(
            "hermes-model".to_string(),
            "/tmp/store".to_string(),
            false,
            None,
        );
        let meta = body(&handle_with_options(&mem, &options, "/api/meta", ""));
        assert!(names.contains("latest"));
        // The Names timeline needs a date, a kind, and a human description per
        // binding — not just the raw name/CID — to fold records by month/day.
        let names_value: serde_json::Value = serde_json::from_str(&names).expect("names json");
        let entry = &names_value.as_array().expect("array")[0];
        assert!(entry.get("created_at").and_then(|v| v.as_u64()).unwrap() > 0);
        assert_eq!(entry.get("kind").and_then(|v| v.as_str()), Some("memory"));
        assert!(entry
            .get("preview")
            .and_then(|v| v.as_str())
            .unwrap()
            .contains("<img src=x onerror=alert(1)>"));
        assert!(record.contains(&cid.0));
        assert!(record.contains("<img src=x onerror=alert(1)>"));
        assert!(meta.contains("hermes-model"));
        assert!(meta.contains("/tmp/store"));
    }

    #[test]
    fn a_fence_is_an_egress_badge_not_a_local_view_hider() {
        let (_dir, mem) = store();
        let cid = put_named(&mem, "secret", "sensitive text");
        let record = mem.get(&CidOrName::Cid(cid.clone())).unwrap();

        // Decision 0026: fenced from egress by default, nothing cleared.
        let privacy = PrivacyOverlay {
            cleared_roots: BTreeSet::new(),
            cleared_cids: BTreeSet::new(),
            known_public: BTreeSet::new(),
            quarantined: BTreeSet::new(),
        };
        let (node, _) = node_and_links_from_record(&mem, &privacy, &BTreeSet::new(), &cid, &record);

        // A fence is an EGRESS safeguard, not a local-view control — the user sees
        // their own data on their own device. So content + metadata are fully
        // visible locally …
        assert_eq!(node["preview"], "sensitive text");
        assert_ne!(node["kind"], "locked", "real kind shown locally");
        assert!(node["created_at"].as_i64().is_some(), "timestamp visible");
        // … and the fence surfaces only as a badge (the default, not cleared).
        assert_eq!(node["fenced"], true);
        assert_eq!(node["cleared"], false);
    }

    #[test]
    fn forest_groups_sessions_into_calendar_tiers() {
        let (_dir, mem) = store();
        // Two session-named events under one session. The forest groups by
        // session (store → year → month → day → session), not by record.
        let e1 = put_named(&mem, "host:test:session:S1:event:E1", "first");
        let e2 = put_named(&mem, "host:test:session:S1:event:E2", "second");

        let forest = body(&handle(&mem, "/api/graph", ""));
        let today = concierge_core::utc_today();
        let year = &today[0..4];
        let month = &today[0..7];

        assert!(forest.contains("\"cid\":\"store:root\""));
        assert!(
            forest.contains(&format!("year:{year}")),
            "year tier present"
        );
        assert!(
            forest.contains(&format!("month:{month}")),
            "month tier present"
        );
        assert!(forest.contains(&format!("day:{today}")), "day tier present");
        assert!(forest.contains("\"relation\":\"year\""));
        assert!(forest.contains("\"relation\":\"day\""));
        // The leaf is the SESSION, not the individual records.
        assert!(
            forest.contains("\"relation\":\"session\""),
            "session relation"
        );
        assert!(
            forest.contains("\"kind\":\"session\""),
            "session leaf present"
        );
        // Individual event records are not drawn — the Records tab goes deeper.
        assert!(
            !forest.contains(&e1.0) && !forest.contains(&e2.0),
            "records are not drawn as graph leaves"
        );
    }

    #[test]
    fn graph_checkpoint_stats_and_guarded_car_preview_cover_the_plan_views() {
        let (_dir, mem) = store();
        let _kernel_off = KernelOff::on();
        let root = put_named(&mem, "root", "explore me");
        let public = put_named(&mem, "public", "safe export");
        let checkpoint = mem.checkpoint("head", &root, None).expect("checkpoint");
        mem.bind("latest", &checkpoint).expect("latest");
        mem.set_password("pw").expect("password");

        let graph = body(&handle(&mem, "/api/graph", "name=latest"));
        let checkpoints = body(&handle(&mem, "/api/checkpoints", ""));
        let stats = body(&handle(&mem, "/api/stats", "name=latest"));
        let public_plan = mem
            .build_egress_plan_for_target_and_backend(
                "public",
                concierge_core::EgressOperation::PlaintextCarExport,
                "browser-download",
                "browser-download",
                "plaintext-portable",
            )
            .expect("public plan");
        let plan_response = handle(&mem, "/api/egress-plan", "name=public");
        let locked_car = handle(&mem, "/api/export-car", "name=latest");
        let car = handle(&mem, "/api/export-car", "name=public");
        let unreviewed = handle(&mem, "/api/export-car", "name=public");
        let missing_target = handle(&mem, "/api/export-car", "");

        assert!(graph.contains(&checkpoint.0));
        assert!(graph.contains(&root.0));
        assert!(graph.contains("checkpoint_root"));
        assert!(checkpoints.contains("\"label\":\"head\""));
        assert!(stats.contains("\"reachable\":"));
        assert!(stats.contains("\"pin_status\":"));
        // Phase B: stats always reports publishing readiness (opt-in signal).
        assert!(stats.contains("\"publishing_ready\":"));
        assert_eq!(locked_car.status, 400);
        assert_eq!(missing_target.status, 400);
        assert_eq!(unreviewed.status, 400);
        assert_eq!(plan_response.status, 200);
        assert!(body(&plan_response).contains(&public_plan.manifest_digest));
        assert!(body(&plan_response).contains("\"review_token\":"));
        assert_eq!(car.status, 400);
        assert_ne!(public, checkpoint);
    }

    #[test]
    fn publishing_reads_as_opt_in_when_no_node_is_running() {
        // Phase B: an absent publishing node is a normal "not set up yet" state,
        // surfaced as opt-in guidance — never a startup failure or error status.
        let (dir, mem) = store();
        let _kernel_off = KernelOff::on();
        // Pin the backend at a guaranteed-closed local port.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let dead_port = listener.local_addr().unwrap().port();
        drop(listener);
        let mut config = mem.config().expect("config");
        config.publishing.ipfs_api = format!("http://127.0.0.1:{dead_port}/api/v0");
        config
            .save_to_project_root(dir.path())
            .expect("save config");

        let response = handle(&mem, "/api/stats", "");
        assert_eq!(
            response.status, 200,
            "stats must never fail when the node is down"
        );
        let stats = body(&response);
        assert!(stats.contains("\"publishing_ready\":false"));
        assert!(stats.contains("\"reachable\":false"));
        assert!(stats.contains("publishing is optional"));
    }

    #[test]
    fn network_map_surfaces_membership_capabilities_and_revocation() {
        let (_dir, mem) = store();
        let opts = GuiOptions::default();

        // Empty before any network exists.
        assert!(body(&handle(&mem, "/api/network", "")).contains("\"networks\":[]"));

        // Found a network from the Data Platter (no CLI).
        let created = handle_mutation(
            &mem,
            &opts,
            "/api/network/create",
            r#"{"name":"research-team"}"#,
        );
        assert_eq!(created.status, 200);
        let map = body(&created);
        assert!(map.contains("research-team"));
        assert!(map.contains("\"is_root\":true"), "this device founded it");
        assert!(map.contains("\"membership_epoch\":0"));
        assert!(map.contains("\"descriptor_valid\":true"));
        assert!(
            map.contains("\"valid\":true"),
            "the founding device's membership/capabilities verify"
        );

        // Revoke a subject → the epoch advances and the subject is listed revoked.
        let subject = "aaaa1111bbbb2222cccc3333dddd4444eeee5555ffff6666aaaa7777bbbb8888";
        let revoked = handle_mutation(
            &mem,
            &opts,
            "/api/network/revoke",
            &format!(r#"{{"subject":"{subject}"}}"#),
        );
        assert_eq!(revoked.status, 200);
        let after = body(&revoked);
        assert!(
            after.contains("\"membership_epoch\":1"),
            "revocation advanced the epoch"
        );
        assert!(
            after.contains(subject),
            "the revoked subject is surfaced in the map"
        );
    }

    #[test]
    fn network_delete_forgets_one_network_and_rejects_unknown_ids() {
        let (_dir, mem) = store();
        let opts = GuiOptions::default();

        handle_mutation(&mem, &opts, "/api/network/create", r#"{"name":"expired"}"#);
        handle_mutation(&mem, &opts, "/api/network/create", r#"{"name":"live"}"#);
        let map: serde_json::Value =
            serde_json::from_str(&body(&handle(&mem, "/api/network", ""))).expect("map json");
        let expired_id = map["networks"]
            .as_array()
            .expect("networks array")
            .iter()
            .find(|n| n["name"] == "expired")
            .expect("expired network listed")["network_id"]
            .as_str()
            .expect("network id")
            .to_string();

        let deleted = handle_mutation(
            &mem,
            &opts,
            "/api/network/delete",
            &format!(r#"{{"network_id":"{expired_id}"}}"#),
        );
        assert_eq!(deleted.status, 200);
        let after = body(&deleted);
        assert!(
            !after.contains("expired"),
            "the deleted network is gone from the map"
        );
        assert!(after.contains("live"), "the other network survives");

        // Its certificate/capability files went with the descriptor.
        let networks_dir = mem.security_dir().expect("security dir").join("networks");
        let leftovers = std::fs::read_dir(&networks_dir)
            .expect("networks dir")
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(&expired_id))
            .count();
        assert_eq!(leftovers, 0, "no files remain for the deleted network");

        // Deleting it again (any unknown id) fails closed instead of passing silently.
        let again = handle_mutation(
            &mem,
            &opts,
            "/api/network/delete",
            &format!(r#"{{"network_id":"{expired_id}"}}"#),
        );
        assert_ne!(again.status, 200);
        assert_ne!(
            handle_mutation(&mem, &opts, "/api/network/delete", r#"{"network_id":""}"#).status,
            200,
            "an empty id is refused"
        );
    }

    #[test]
    fn wire_pairing_completes_over_the_dm_plane() {
        let _chat_off = ChatOff::on();
        let (_dir_a, admin) = store();
        let (_dir_b, joiner) = store();
        let opts = GuiOptions::default();
        let a_user = admin.identity().expect("admin id").agent_id().0;
        let b_user = joiner.identity().expect("joiner id").agent_id().0;
        admin.add_contact(&b_user).expect("admin approves joiner");
        joiner.add_contact(&a_user).expect("joiner approves admin");

        // The transport, in miniature: copy every signed envelope in the shared
        // DM room from one store into the other (idempotent, like gossip replay).
        let room = dm_room_id(&a_user, &b_user);
        let ferry = |from: &MemCli, to: &MemCli| {
            for (_cid, env) in from.room_thread(&room).expect("thread") {
                let json = serde_json::to_string(&env).expect("envelope json");
                let _ = to.accept_message(&json);
            }
        };

        // 1. The admin invites the joiner (network + one-use offer minted, DM'd).
        let invited = handle_mutation(
            &admin,
            &opts,
            "/api/network/pair/invite",
            &format!(r#"{{"peer":"{b_user}"}}"#),
        );
        assert_eq!(invited.status, 200, "{}", body(&invited));
        let invited_json: serde_json::Value =
            serde_json::from_str(&body(&invited)).expect("invite json");
        let offer_id = invited_json["offer_id"].as_str().expect("offer id").to_string();
        assert!(
            body(&handle(&admin, "/api/network/pair/wire", "")).contains("\"waiting\""),
            "admin sees the invitation pending"
        );

        ferry(&admin, &joiner);

        // 2. The joiner sees the invitation card and accepts it.
        let cards = body(&handle(&joiner, "/api/network/pair/wire", ""));
        assert!(cards.contains("\"invite\""), "joiner sees the invitation: {cards}");
        let responded = handle_mutation(
            &joiner,
            &opts,
            "/api/network/pair/wire/respond",
            &format!(r#"{{"peer":"{a_user}","offer_id":"{offer_id}"}}"#),
        );
        assert_eq!(responded.status, 200, "{}", body(&responded));
        let phrase_joiner = serde_json::from_str::<serde_json::Value>(&body(&responded))
            .expect("respond json")["phrase"]
            .as_str()
            .expect("phrase")
            .to_string();

        ferry(&joiner, &admin);

        // 3. The admin's approve card derives the SAME safety phrase (the SAS
        //    both humans compare — the MITM defense the wire changes nothing about).
        let state: serde_json::Value =
            serde_json::from_str(&body(&handle(&admin, "/api/network/pair/wire", "")))
                .expect("wire state");
        let card = state["cards"]
            .as_array()
            .expect("cards")
            .iter()
            .find(|c| c["kind"] == "approve")
            .expect("approve card");
        assert_eq!(
            card["phrase"].as_str().expect("admin phrase"),
            phrase_joiner,
            "both sides compare one phrase"
        );

        // 4. Phrases match → approve with full scope; the grant rides back.
        let approved = handle_mutation(
            &admin,
            &opts,
            "/api/network/pair/wire/approve",
            &format!(r#"{{"peer":"{b_user}","offer_id":"{offer_id}","scope":"full"}}"#),
        );
        assert_eq!(approved.status, 200, "{}", body(&approved));

        ferry(&admin, &joiner);

        // 5. The joiner confirms and is now a verified member of the network.
        let cards = body(&handle(&joiner, "/api/network/pair/wire", ""));
        assert!(cards.contains("\"confirm\""), "joiner sees the grant: {cards}");
        let accepted = handle_mutation(
            &joiner,
            &opts,
            "/api/network/pair/wire/accept",
            &format!(r#"{{"peer":"{a_user}","offer_id":"{offer_id}"}}"#),
        );
        assert_eq!(accepted.status, 200, "{}", body(&accepted));
        let map = body(&handle(&joiner, "/api/network", ""));
        assert!(map.contains("home"), "joiner holds the network: {map}");
        assert!(map.contains("\"valid\":true"), "membership verifies: {map}");
        // The finished handshake leaves no pending card on the joiner.
        assert_eq!(
            body(&handle(&joiner, "/api/network/pair/wire", "")),
            r#"{"cards":[]}"#
        );
    }

    #[test]
    fn pairing_offer_skips_a_network_whose_descriptor_no_longer_verifies() {
        let (_dir, mem) = store();
        let opts = GuiOptions::default();

        // "a-stale" sorts before "b-live", so the old first-by-name pick used it.
        handle_mutation(&mem, &opts, "/api/network/create", r#"{"name":"a-stale"}"#);
        handle_mutation(&mem, &opts, "/api/network/create", r#"{"name":"b-live"}"#);

        // Corrupt a-stale's descriptor signature on disk — the shape a dead or
        // tampered network leaves behind.
        let networks_dir = mem.security_dir().expect("security dir").join("networks");
        for entry in std::fs::read_dir(&networks_dir).expect("networks dir").flatten() {
            let path = entry.path();
            if !path.to_string_lossy().ends_with(".descriptor.json") {
                continue;
            }
            let text = std::fs::read_to_string(&path).expect("descriptor");
            if !text.contains("a-stale") {
                continue;
            }
            let mut value: serde_json::Value = serde_json::from_str(&text).expect("json");
            value["signature"] = serde_json::Value::String("00".repeat(64));
            std::fs::write(&path, serde_json::to_string(&value).expect("serialize"))
                .expect("tamper descriptor");
        }

        let offer = handle_mutation(&mem, &opts, "/api/network/pair/offer", "");
        assert_eq!(offer.status, 200);
        assert!(
            body(&offer).contains("\"network\":\"b-live\""),
            "the offer must be minted for the verifying network, not the stale one"
        );
    }

    #[test]
    fn network_rotate_requires_the_ciphertext_root_and_password_in_the_body() {
        // The rotation crypto is proven in core; here we check the endpoint guards
        // its required fields and never takes the password in the URL.
        let (_dir, mem) = store();
        let opts = GuiOptions::default();
        assert_eq!(
            handle_mutation(&mem, &opts, "/api/network/rotate", r#"{"password":"pw"}"#).status,
            400
        );
        assert_eq!(
            handle_mutation(
                &mem,
                &opts,
                "/api/network/rotate",
                r#"{"ciphertext_root":"bafyX"}"#
            )
            .status,
            400
        );
        // Well-formed but unknown root → a clean error, not a panic.
        let resp = handle_mutation(
            &mem,
            &opts,
            "/api/network/rotate",
            r#"{"ciphertext_root":"bafyUNKNOWN","password":"pw"}"#,
        );
        assert_ne!(resp.status, 200);
    }

    #[test]
    fn homestead_resident_emits_a_goto_event_for_the_land() {
        // Host-side half of AI droid control: POST a target tile → a shaped `resident_goto`
        // event is returned (and pushed to the Homestead feed, which the land animates).
        let (_dir, mem) = store();
        let opts = GuiOptions::default();
        let json = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap();
        let resp = handle_mutation(
            &mem,
            &opts,
            "/api/homestead/resident",
            r#"{"role":"Builder","gx":12,"gy":8}"#,
        );
        assert_eq!(resp.status, 200);
        let v = json(&body(&resp));
        assert_eq!(v["ok"].as_bool(), Some(true));
        assert_eq!(v["event"]["type"].as_str(), Some("resident_goto"));
        assert_eq!(v["event"]["role"].as_str(), Some("builder")); // normalised to lower-case
        assert_eq!(v["event"]["gx"].as_f64(), Some(12.0));
        // A relative step uses dx/dy → resident_move.
        let step = handle_mutation(
            &mem,
            &opts,
            "/api/homestead/resident",
            r#"{"role":"auditor","dx":1,"dy":0}"#,
        );
        assert_eq!(step.status, 200);
        assert_eq!(
            json(&body(&step))["event"]["type"].as_str(),
            Some("resident_move")
        );
        // Missing role or coordinates → a clean 400, never a panic.
        assert_eq!(
            handle_mutation(&mem, &opts, "/api/homestead/resident", r#"{"gx":1,"gy":2}"#).status,
            400
        );
        assert_eq!(
            handle_mutation(&mem, &opts, "/api/homestead/resident", r#"{"role":"builder"}"#).status,
            400
        );
    }

    #[test]
    fn homestead_events_drain_queued_resident_commands_from_the_mcp_bridge() {
        // The MCP `move_resident` tool queues commands to <store>/canvas/.resident-commands
        // (the MCP↔GUI filesystem bridge); the events poll drains them into the feed so the
        // land animates the droid. Here we verify the GUI half end to end.
        let (_dir, mem) = store();
        let opts = GuiOptions::default();
        let canvas = mem.store_dir().unwrap().join("canvas");
        std::fs::create_dir_all(&canvas).unwrap();
        std::fs::write(
            canvas.join(".resident-commands"),
            "{\"role\":\"builder\",\"gx\":5,\"gy\":7}\n{\"role\":\"auditor\",\"dx\":-1,\"dy\":0}\n",
        )
        .unwrap();
        let feed = body(&handle_with_options(&mem, &opts, "/api/homestead/events", ""));
        let parsed: serde_json::Value = serde_json::from_str(&feed).unwrap();
        let events = parsed["events"].as_array().unwrap();
        assert!(
            events
                .iter()
                .any(|e| e["type"] == "resident_goto" && e["role"] == "builder" && e["gx"] == 5.0),
            "drained a resident_goto for the builder: {feed}"
        );
        assert!(
            events
                .iter()
                .any(|e| e["type"] == "resident_move" && e["role"] == "auditor"),
            "drained a resident_move for the auditor: {feed}"
        );
        // The command file is consumed so it doesn't replay on the next poll.
        assert!(!canvas.join(".resident-commands").exists());
    }

    #[test]
    fn studio_publish_checkpoints_record_list_and_restore() {
        let (dir, mem) = store();
        // A "published" folder with its index.html.
        let folder = dir.path().join("pub");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("index.html"), "<h1>v1</h1>").unwrap();
        record_site_checkpoint(
            &mem,
            "my-site",
            folder.to_str().unwrap(),
            Some("k51test"),
            "bafytest",
            "https://ipfs.io/ipns/k51test",
        )
        .unwrap();

        // Listed (timestamped, with the stable IPNS), newest first.
        let listed = body(&handle(&mem, "/api/site/checkpoints", ""));
        let v: serde_json::Value = serde_json::from_str(&listed).unwrap();
        let first = &v["checkpoints"][0];
        assert_eq!(first["site"].as_str(), Some("my-site"), "{listed}");
        assert_eq!(first["ipns"].as_str(), Some("k51test"));
        let ts = first["ts"].as_u64().expect("timestamp present");

        // Restorable: the saved HTML comes back for re-editing.
        let restored = body(&handle(
            &mem,
            "/api/site/checkpoint",
            &format!("site=my-site&ts={ts}"),
        ));
        assert!(
            restored.contains("<h1>v1</h1>"),
            "restores saved html: {restored}"
        );

        // A non-numeric ts is rejected (no path games).
        assert_eq!(
            handle(&mem, "/api/site/checkpoint", "site=my-site&ts=evil").status,
            400
        );
    }

    #[test]
    fn compact_runs_gc_and_reports_what_it_reclaimed() {
        let (_dir, mem) = store();
        // A named node survives; an unnamed put is a reclaimable orphan.
        put_named(&mem, "keep", "a kept memory under a live name");
        mem.put_node(&Node {
            kind: "memory".to_string(),
            fields_json: r#"{"text":"orphan","kind":"project"}"#.to_string(),
        })
        .expect("put orphan");

        let opts = GuiOptions::default();
        let resp = handle_mutation(&mem, &opts, "/api/compact", "{}");
        assert_eq!(resp.status, 200, "{}", body(&resp));
        let parsed: serde_json::Value = serde_json::from_str(&body(&resp)).unwrap();
        assert!(
            parsed["removed"].is_u64(),
            "reports a reclaimed count: {parsed}"
        );
        assert!(
            parsed["kept"].as_u64().unwrap() >= 1,
            "the named node is kept: {parsed}"
        );
        // The live graph is intact after compaction.
        assert_eq!(handle(&mem, "/api/names", "").status, 200);
    }

    #[test]
    fn tombstone_record_returns_a_receipt_instead_of_an_error() {
        let (_dir, mem) = store();
        let _kernel_off = KernelOff::on();
        let cid = mem
            .put_node(&Node {
                kind: "memory".to_string(),
                fields_json: r#"{"text":"orphan","kind":"project"}"#.to_string(),
            })
            .expect("put");
        mem.gc(&GcPolicy {
            keep_checkpoints: Some(0),
            sweep_fresh: true,
        })
        .expect("gc");
        let response = handle(&mem, "/api/record", &format!("cid={}", cid.0));
        assert_eq!(response.status, 200);
        assert!(body(&response).contains("\"live\":false"));
    }

    #[test]
    fn thread_endpoint_includes_policy_participants_and_hidden_cids() {
        let (_dir, mem) = store();
        let cid = mem
            .post_message("conservation", "protect the wetlands")
            .expect("post");
        let response = handle(&mem, "/api/thread", "room=conservation");
        let text = body(&response);
        assert!(text.contains("protect the wetlands"));
        assert!(text.contains(&cid.0));
        assert!(text.contains("\"ai_send\":\"on\""));
        // Moderator badge data (Phase 8 §3/§4): Guardian status + synthesis flag.
        assert!(
            text.contains("\"guardian\":\"active\""),
            "Guardian badge present"
        );
        assert!(
            text.contains("\"synthesis_candidate\":false"),
            "short thread is not a candidate"
        );
        assert!(text.contains("\"message_count\":1"));
        // Phase N · Phase I — social legibility: a self-authored message is `Local`,
        // carries a structural-importance count, and the follow-lens flag.
        assert!(
            text.contains("\"trust_tier\":\"local\""),
            "own message is the Local tier"
        );
        assert!(text.contains("\"trust_label\":\"Local\""));
        assert!(
            text.contains("\"importance\":0"),
            "an orphan message ties nothing together yet"
        );
        assert!(text.contains("\"followed\":false"));
    }

    #[test]
    fn malformed_unicode_query_never_panics() {
        let (_dir, mem) = store();
        let response = handle(&mem, "/api/record", "name=%a%C3%A9");
        assert_eq!(response.status, 500);
    }

    #[test]
    fn missing_parameters_and_unknown_paths_have_specific_statuses() {
        let (_dir, mem) = store();
        assert_eq!(handle(&mem, "/api/record", "").status, 400);
        assert_eq!(handle(&mem, "/api/thread", "").status, 400);
        assert_eq!(handle(&mem, "/nope", "").status, 404);
    }

    #[test]
    fn ingest_path_blocks_yara_matches_before_storing_files() {
        let (_dir, mem) = store();
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("clean.txt"), "ordinary notes").unwrap();
        std::fs::write(
            folder.path().join("eicar.txt"),
            "X5O!P%@AP[4\\PZX54(P^)7CC)7}$EICAR-STANDARD-ANTIVIRUS-TEST-FILE!$H+H*",
        )
        .unwrap();

        let response = handle_mutation(
            &mem,
            &GuiOptions::default(),
            "/api/ingest-path",
            &serde_json::json!({ "path": folder.path().to_string_lossy() }).to_string(),
        );
        assert_eq!(response.status, 200, "{}", body(&response));
        let parsed: serde_json::Value = serde_json::from_str(&body(&response)).unwrap();
        assert_eq!(parsed["files"], 1);
        assert_eq!(parsed["ignored"], 1);
        assert!(
            parsed["ignored_examples"]
                .to_string()
                .contains("UCP_EICAR_Test_File"),
            "blocked rule surfaced: {parsed}"
        );
    }

    #[test]
    fn update_rules_source_persists_ipns_name() {
        let (_dir, mem) = store();
        let response = handle_mutation(
            &mem,
            &GuiOptions::default(),
            "/api/update/rules/source",
            r#"{"ipns":"/ipns/k51rulespublisher"}"#,
        );
        assert_eq!(response.status, 200, "{}", body(&response));
        assert_eq!(mem.config().unwrap().update.rules_ipns, "k51rulespublisher");
    }

    #[test]
    fn socket_responses_use_correct_reason_phrases_and_bound_headers() {
        let (_dir, mem) = store();
        let options = GuiOptions::default();
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let addr = listener.local_addr().expect("addr");
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            serve_connection(&mem, &options, stream).expect("serve");
        });
        let mut client = TcpStream::connect(addr).expect("connect");
        client
            .write_all(b"GET /missing HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .expect("write");
        let mut response = String::new();
        client.read_to_string(&mut response).expect("read");
        server.join().expect("join");
        assert!(response.starts_with("HTTP/1.1 404 Not Found\r\n"));
        assert!(response.contains("Content-Security-Policy:"));
        assert!(response.contains("frame-ancestors 'none'"));
        assert!(response.contains("X-Frame-Options: DENY"));
        assert!(response.contains("Cache-Control: no-store"));
        assert!(!response.contains("Access-Control-Allow-Origin"));
        assert!(!response.contains("Set-Cookie"));
    }

    #[test]
    fn canvas_preview_is_opaque_origin_and_frameable() {
        let (_dir, mem) = store();
        let options = GuiOptions::default();
        let site = canvas_project(&mem, "preview");
        std::fs::write(
            site.join("index.html"),
            "<script>document.body.textContent='ok'</script>",
        )
        .expect("write preview");
        let token = preview_token(&site.canonicalize().expect("canonical site"));
        options
            .preview_dirs
            .lock()
            .expect("preview lock")
            .insert(token.clone(), site.canonicalize().expect("canonical site"));

        let preview = canvas_preview_serve(&mem, &options, &format!("{token}/index.html"));
        assert_eq!(preview.status, 200);
        assert!(preview.embeddable);
        assert!(preview
            .csp
            .expect("preview csp")
            .contains("sandbox allow-scripts"));
        // The opaque-origin iframe loads ES modules (vendored Three.js, importmaps) in CORS mode;
        // these headers let those cross-origin (null→loopback) fetches succeed. Without them the
        // module scripts are blocked. Only the preview static files carry CORS — never the API.
        let cors = |name: &str| {
            preview
                .headers
                .iter()
                .any(|(k, v)| k == name && (v == "*" || v == "cross-origin"))
        };
        assert!(
            cors("Access-Control-Allow-Origin"),
            "preview must allow cross-origin module fetches from the null-origin iframe"
        );
        assert!(cors("Cross-Origin-Resource-Policy"));

        let page = body(&handle(&mem, "/", ""));
        assert!(page.contains(r#"sandbox="allow-scripts""#));
        assert!(!page.contains("allow-same-origin"));
        assert!(!page.contains("allow-popups"));
        assert!(!page.contains("allow-forms"));
    }

    #[test]
    fn canvas_write_saves_into_the_open_folder_and_reads_back() {
        let (_dir, mem) = store();
        let options = GuiOptions::default();
        let site = canvas_project(&mem, "write");
        let folder = site.to_string_lossy().to_string();

        // Open the folder → token (the unified writeable canvas registers it for preview).
        let open = body(&mutation_canvas_open(
            &mem,
            &options,
            &serde_json::json!({ "folder": folder }).to_string(),
        ));
        let open: serde_json::Value = serde_json::from_str(&open).expect("open json");
        let token = open["token"].as_str().expect("token").to_string();

        // Write index.html through the editor seam, then read it straight back.
        let write = mutation_canvas_write(
            &mem,
            &options,
            &serde_json::json!({ "token": token, "path": "index.html", "content": "<h1>hi</h1>" })
                .to_string(),
        );
        assert_eq!(write.status, 200);
        assert_eq!(
            std::fs::read_to_string(site.join("index.html")).expect("read index"),
            "<h1>hi</h1>"
        );
        let file = body(&canvas_file_get(
            &mem,
            &options,
            &format!("token={token}&path=index.html"),
        ));
        let file: serde_json::Value = serde_json::from_str(&file).expect("file json");
        assert_eq!(file["content"].as_str(), Some("<h1>hi</h1>"));

        // A nested path creates its parent inside the folder.
        let nested = mutation_canvas_write(
            &mem,
            &options,
            &serde_json::json!({ "token": token, "path": "css/site.css", "content": "body{}" })
                .to_string(),
        );
        assert_eq!(nested.status, 200);
        assert!(site.join("css").join("site.css").is_file());
    }

    #[test]
    fn canvas_write_streams_binary_chunks_at_offsets() {
        let (_dir, mem) = store();
        let options = GuiOptions::default();
        let site = canvas_project(&mem, "stream");
        let folder = site.to_string_lossy().to_string();
        let open = body(&mutation_canvas_open(
            &mem,
            &options,
            &serde_json::json!({ "folder": folder }).to_string(),
        ));
        let token = serde_json::from_str::<serde_json::Value>(&open).unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string();
        // Stream two base64 chunks at offsets 0 and 3 ("ABC"=QUJD, "DEF"=REVG) → "ABCDEF".
        for (b64, pos) in [("QUJD", 0u64), ("REVG", 3)] {
            let w = mutation_canvas_write(
                &mem,
                &options,
                &serde_json::json!({ "token": token, "path": "v.bin", "content": b64, "base64": true, "pos": pos })
                    .to_string(),
            );
            assert_eq!(w.status, 200);
        }
        assert_eq!(std::fs::read(site.join("v.bin")).unwrap(), b"ABCDEF");
        // A fresh pos:0 chunk truncates first (a new render starts clean): "X"=WA==.
        let w = mutation_canvas_write(
            &mem,
            &options,
            &serde_json::json!({ "token": token, "path": "v.bin", "content": "WA==", "base64": true, "pos": 0 })
                .to_string(),
        );
        assert_eq!(w.status, 200);
        assert_eq!(std::fs::read(site.join("v.bin")).unwrap(), b"X");
    }

    #[test]
    fn canvas_pwa_makes_the_project_installable() {
        let (_dir, mem) = store();
        let options = GuiOptions::default();
        let site = canvas_project(&mem, "pwa");
        let folder = site.to_string_lossy().to_string();
        std::fs::write(
            site.join("index.html"),
            "<!doctype html><html><head><title>My Game</title></head><body><h1>hi</h1></body></html>",
        )
        .unwrap();

        let open = body(&mutation_canvas_open(
            &mem,
            &options,
            &serde_json::json!({ "folder": folder }).to_string(),
        ));
        let token = serde_json::from_str::<serde_json::Value>(&open).unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string();

        let resp = mutation_canvas_pwa(
            &mem,
            &options,
            &serde_json::json!({ "token": token }).to_string(),
        );
        assert_eq!(resp.status, 200);

        // Manifest + service worker + (non-empty) icons are written.
        let manifest = std::fs::read_to_string(site.join("manifest.json")).expect("manifest");
        assert!(manifest.contains("\"My Game\""));
        assert!(manifest.contains("standalone"));
        assert!(site.join("service-worker.js").is_file());
        assert!(std::fs::metadata(site.join("icon-512.png")).unwrap().len() > 100);
        assert!(std::fs::metadata(site.join("icon-192.png")).unwrap().len() > 100);

        // index.html now links the manifest, registers the worker, and has the iOS icon.
        let html = std::fs::read_to_string(site.join("index.html")).unwrap();
        assert!(html.contains("rel=\"manifest\""));
        assert!(html.contains("serviceWorker"));
        assert!(html.contains("apple-touch-icon"));

        // Idempotent: a second pass reports already-done and doesn't double-inject.
        let again = body(&mutation_canvas_pwa(
            &mem,
            &options,
            &serde_json::json!({ "token": token }).to_string(),
        ));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&again).unwrap()["already"].as_bool(),
            Some(true)
        );
        let html2 = std::fs::read_to_string(site.join("index.html")).unwrap();
        assert_eq!(html2.matches("rel=\"manifest\"").count(), 1);
    }

    #[test]
    fn canvas_new_scaffolds_a_website_and_an_app() {
        let (_dir, mem) = store();

        // Website: index.html + style.css, no PWA files.
        let web = body(&mutation_canvas_new(
            &mem,
            &serde_json::json!({ "name": "My Site", "kind": "website" }).to_string(),
        ));
        let web: serde_json::Value = serde_json::from_str(&web).unwrap();
        let web_path = std::path::PathBuf::from(web["path"].as_str().unwrap());
        assert!(web_path.join("index.html").is_file());
        assert!(web_path.join("style.css").is_file());
        assert!(!web_path.join("manifest.json").exists());
        assert!(std::fs::read_to_string(web_path.join("index.html"))
            .unwrap()
            .contains("My Site"));

        // App/game: staged as an installable PWA from the start.
        let app = body(&mutation_canvas_new(
            &mem,
            &serde_json::json!({ "name": "My Game", "kind": "app" }).to_string(),
        ));
        let app: serde_json::Value = serde_json::from_str(&app).unwrap();
        let app_path = std::path::PathBuf::from(app["path"].as_str().unwrap());
        assert!(app_path.join("manifest.json").is_file());
        assert!(app_path.join("service-worker.js").is_file());
        assert!(app_path.join("app.js").is_file());
        assert!(
            std::fs::metadata(app_path.join("icon-512.png"))
                .unwrap()
                .len()
                > 100
        );
        let ahtml = std::fs::read_to_string(app_path.join("index.html")).unwrap();
        assert!(ahtml.contains("rel=\"manifest\"") && ahtml.contains("serviceWorker"));

        // Movie/animation: a self-contained browser animation — GSAP + Lottie bundled in.
        let movie = body(&mutation_canvas_new(
            &mem,
            &serde_json::json!({ "name": "My Film", "kind": "movie" }).to_string(),
        ));
        let movie: serde_json::Value = serde_json::from_str(&movie).unwrap();
        let movie_path = std::path::PathBuf::from(movie["path"].as_str().unwrap());
        assert!(
            std::fs::metadata(movie_path.join("gsap.min.js"))
                .unwrap()
                .len()
                > 1000
        );
        assert!(
            std::fs::metadata(movie_path.join("lottie.min.js"))
                .unwrap()
                .len()
                > 1000
        );
        assert!(movie_path.join("animation.js").is_file());
        assert!(movie_path.join("capture.js").is_file());
        assert!(
            std::fs::metadata(movie_path.join("webm-muxer.js"))
                .unwrap()
                .len()
                > 1000
        );
        assert!(movie_path.join("README.md").is_file());
        let ajs = std::fs::read_to_string(movie_path.join("animation.js")).unwrap();
        // Deterministic, seekable, full-length rendering (not a fixed-time clip).
        assert!(ajs.contains("__duration") && ajs.contains("__seek"));
        let mhtml = std::fs::read_to_string(movie_path.join("index.html")).unwrap();
        assert!(mhtml.contains("<canvas id=\"stage\"") && mhtml.contains("webm-muxer.js"));

        // A Game / 3D project ships the Babylon engine + the character controller + the seekable,
        // capturable scene — one substrate for a scene, a game, OR a movie.
        let game = body(&mutation_canvas_new(
            &mem,
            &serde_json::json!({ "name": "Voxel World", "kind": "game" }).to_string(),
        ));
        let game: serde_json::Value = serde_json::from_str(&game).unwrap();
        let game_path = std::path::PathBuf::from(game["path"].as_str().unwrap());
        assert!(
            std::fs::metadata(game_path.join("babylon.js"))
                .unwrap()
                .len()
                > 1_000_000,
            "Game project must bundle the full Babylon engine"
        );
        assert!(game_path.join("CharacterController.js").is_file());
        assert!(
            game_path.join("capture.js").is_file() && game_path.join("webm-muxer.js").is_file()
        );
        let ghtml = std::fs::read_to_string(game_path.join("index.html")).unwrap();
        // Cinematic + deterministic-seekable scene wired to the video exporter.
        assert!(ghtml.contains("BABYLON.Engine") && ghtml.contains("babylon.js"));
        assert!(ghtml.contains("window.__seek") && ghtml.contains("goToFrame"));
        assert!(ghtml.contains("TONEMAPPING_ACES"));
        assert!(ghtml.contains("createDefaultEnvironment"));

        // A Land project: a self-contained, dependency-free page that already speaks the
        // capability bridge (source-pinned rpc + fs.*) — the "create → pin → it's a land" path.
        let land = body(&mutation_canvas_new(
            &mem,
            &serde_json::json!({ "name": "My Homestead", "kind": "land" }).to_string(),
        ));
        let land: serde_json::Value = serde_json::from_str(&land).unwrap();
        let land_path = std::path::PathBuf::from(land["path"].as_str().unwrap());
        assert!(land_path.join("index.html").is_file());
        assert!(land_path.join("style.css").is_file());
        // Default canvas2d land omits Phaser and bundles babylon.js for lazy-loaded 2.5D interiors.
        assert!(land_path.join("babylon.js").is_file() && !land_path.join("phaser.min.js").exists());
        let lhtml = std::fs::read_to_string(land_path.join("index.html")).unwrap();
        assert!(lhtml.contains("My Homestead"));
        // The inlined bridge client: source-pinned to the host, rpc envelope, fs.* helpers.
        assert!(lhtml.contains("e.source !== w.parent"));
        assert!(lhtml.contains("rpc-reply") && lhtml.contains("\"rpc\""));
        assert!(lhtml.contains("fs.write") && lhtml.contains("fs.read"));
        assert!(lhtml.contains("window.Concierge"));

        // A duplicate name is refused (no silent overwrite).
        let dup = mutation_canvas_new(
            &mem,
            &serde_json::json!({ "name": "My Site", "kind": "website" }).to_string(),
        );
        assert_eq!(dup.status, 400);

        // Delete removes the project folder; traversal/escape names are refused.
        let escape = mutation_canvas_delete(
            &mem,
            &serde_json::json!({ "name": "../secret" }).to_string(),
        );
        assert_eq!(escape.status, 400);
        assert!(web_path.is_dir());
        let del =
            mutation_canvas_delete(&mem, &serde_json::json!({ "name": "My-Site" }).to_string());
        assert_eq!(del.status, 200);
        assert!(!web_path.exists());
    }

    #[test]
    fn canvas_write_refuses_to_escape_the_folder() {
        let (_dir, mem) = store();
        let options = GuiOptions::default();
        let site = canvas_project(&mem, "escape");
        let folder = site.to_string_lossy().to_string();
        let open = body(&mutation_canvas_open(
            &mem,
            &options,
            &serde_json::json!({ "folder": folder }).to_string(),
        ));
        let open: serde_json::Value = serde_json::from_str(&open).expect("open json");
        let token = open["token"].as_str().expect("token").to_string();

        // A traversal path is rejected and nothing is written above the folder.
        let escape = mutation_canvas_write(
            &mem,
            &options,
            &serde_json::json!({ "token": token, "path": "../escape.html", "content": "x" })
                .to_string(),
        );
        assert!(escape.status >= 400);
        assert!(!site.parent().unwrap().join("escape.html").exists());

        // An unknown token is rejected outright.
        let bogus = mutation_canvas_write(
            &mem,
            &options,
            &serde_json::json!({ "token": "deadbeef", "path": "index.html", "content": "x" })
                .to_string(),
        );
        assert!(bogus.status >= 400);
    }

    #[test]
    fn canvas_open_refuses_folders_outside_the_canvas_root() {
        let (_dir, mem) = store();
        let options = GuiOptions::default();
        let outside = tempfile::tempdir().expect("outside tempdir");
        std::fs::write(outside.path().join("index.html"), "<h1>outside</h1>").unwrap();

        let response = mutation_canvas_open(
            &mem,
            &options,
            &serde_json::json!({ "folder": outside.path().to_string_lossy() }).to_string(),
        );

        assert_eq!(response.status, 403);
        assert!(options.preview_dirs.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn canvas_write_and_pwa_refuse_final_symlink_targets() {
        use std::os::unix::fs::symlink;

        let (_dir, mem) = store();
        let options = GuiOptions::default();
        let site = canvas_project(&mem, "symlink-write");
        let outside = tempfile::tempdir().expect("outside tempdir");
        let outside_index = outside.path().join("outside-index.html");
        std::fs::write(&outside_index, "original").unwrap();
        symlink(&outside_index, site.join("index.html")).unwrap();

        let open = body(&mutation_canvas_open(
            &mem,
            &options,
            &serde_json::json!({ "folder": site.to_string_lossy() }).to_string(),
        ));
        let token = serde_json::from_str::<serde_json::Value>(&open).unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string();

        let write = mutation_canvas_write(
            &mem,
            &options,
            &serde_json::json!({ "token": token, "path": "index.html", "content": "changed" })
                .to_string(),
        );
        assert_eq!(write.status, 403);
        assert_eq!(std::fs::read_to_string(&outside_index).unwrap(), "original");

        let pwa = mutation_canvas_pwa(
            &mem,
            &options,
            &serde_json::json!({ "token": token }).to_string(),
        );
        assert!(pwa.status >= 400);
        assert_eq!(std::fs::read_to_string(&outside_index).unwrap(), "original");
    }

    #[test]
    fn pairing_wizard_round_trip_between_two_devices() {
        let (_dir_a, mem_a) = store();
        let (_dir_b, mem_b) = store();
        let opts = GuiOptions::default();
        let json = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap();

        // Device A mints a one-use offer (auto-creating its network).
        let offer_v = json(&body(&handle_mutation(
            &mem_a,
            &opts,
            "/api/network/pair/offer",
            "{}",
        )));
        assert_eq!(offer_v["ok"], true, "{offer_v}");
        let offer = offer_v["offer"].clone();

        // Device B proves possession → response + safety phrase.
        let respond = json(&body(&handle_mutation(
            &mem_b,
            &opts,
            "/api/network/pair/respond",
            &serde_json::json!({ "offer": offer }).to_string(),
        )));
        assert_eq!(respond["ok"], true, "{respond}");
        let response = respond["response"].clone();
        let phrase_b = respond["phrase"].as_str().unwrap().to_string();
        assert!(!phrase_b.is_empty());

        // Device A derives the same phrase from offer + response (the SAS check).
        let phrase = json(&body(&handle_mutation(
            &mem_a,
            &opts,
            "/api/network/pair/phrase",
            &serde_json::json!({ "offer": offer, "response": response }).to_string(),
        )));
        assert_eq!(
            phrase["phrase"].as_str().unwrap(),
            phrase_b,
            "both devices must show the same phrase"
        );

        // Device A approves a full-access grant for B's device.
        let grant_v = json(&body(&handle_mutation(
            &mem_a,
            &opts,
            "/api/network/pair/approve",
            &serde_json::json!({ "response": response, "scope": "full" }).to_string(),
        )));
        assert_eq!(grant_v["ok"], true, "{grant_v}");

        // Device B accepts → becomes a scoped member.
        let accept = json(&body(&handle_mutation(
            &mem_b,
            &opts,
            "/api/network/pair/accept",
            &serde_json::json!({ "grant": grant_v["grant"].clone() }).to_string(),
        )));
        assert_eq!(accept["ok"], true, "{accept}");
        assert!(accept["capabilities"].as_u64().unwrap() >= 1);
    }

    #[test]
    fn publish_refuses_a_folder_that_is_not_a_website() {
        let (_dir, mem) = store();
        let options = GuiOptions::default();

        // A non-web project (no index.html) is rejected with a clear message — not published.
        let proj = tempfile::tempdir().expect("proj tempdir");
        std::fs::write(proj.path().join("main.rs"), "fn main(){}").expect("write source");
        let refused = handle_mutation(
            &mem,
            &options,
            "/api/site/deploy-plan",
            &serde_json::json!({
                "name": "myapp",
                "folder": proj.path().to_string_lossy(),
                "platform": "ipfs",
            })
            .to_string(),
        );
        assert_eq!(refused.status, 400);
        assert!(body(&refused).contains("Only websites"));

        // Adding an index.html clears the gate (it gets past the web-entry check).
        std::fs::write(proj.path().join("index.html"), "<h1>hi</h1>").expect("write index");
        let allowed = handle_mutation(
            &mem,
            &options,
            "/api/site/deploy-plan",
            &serde_json::json!({
                "name": "myapp",
                "folder": proj.path().to_string_lossy(),
                "platform": "ipfs",
            })
            .to_string(),
        );
        assert!(!body(&allowed).contains("Only websites"));
    }

    #[test]
    fn canvas_draft_returns_the_ai_staged_folder_for_prefill() {
        let (_dir, mem) = store();
        // No draft yet → null folder.
        let empty = body(&canvas_draft_get(&mem));
        let empty: serde_json::Value = serde_json::from_str(&empty).expect("draft json");
        assert!(empty["folder"].is_null());

        // The MCP write tools stage into <store>/canvas/draft/ — the bridge surfaces it.
        let draft = mem
            .store_dir()
            .expect("store dir")
            .join("canvas")
            .join("draft");
        std::fs::create_dir_all(&draft).expect("draft dir");
        std::fs::write(draft.join("index.html"), "<h1>ai</h1>").expect("write draft");
        let staged = body(&canvas_draft_get(&mem));
        let staged: serde_json::Value = serde_json::from_str(&staged).expect("draft json");
        let canonical_draft = draft.canonicalize().expect("canonical draft");
        assert_eq!(
            staged["folder"].as_str(),
            Some(canonical_draft.to_string_lossy().as_ref())
        );
        assert_eq!(staged["html"].as_str(), Some("<h1>ai</h1>"));
    }

    #[test]
    fn remote_canvas_and_cards_require_the_approved_transport_peer() {
        let (_dir, mem) = store();
        let identity = Identity::generate();
        let agent_id = identity.agent_id().0;
        let peer_id = peer_id_from_ed25519_hex(&agent_id)
            .expect("peer id")
            .to_string();
        assert!(!approved_agent_matches_peer(&mem, &agent_id, &peer_id));
        mem.add_contact(&agent_id).expect("approve contact");
        assert!(approved_agent_matches_peer(&mem, &agent_id, &peer_id));
        assert!(!approved_agent_matches_peer(&mem, &agent_id, "forged-peer"));

        let mut card = ContactCard::new(&identity.agent_id(), "approved", 1).expect("card");
        card.sign(&identity);
        let card_json = serde_json::to_string(&card).expect("card json");
        assert_eq!(
            approved_contact_card_author(&mem, &card_json, &peer_id),
            Some(agent_id)
        );
        assert!(approved_contact_card_author(&mem, &card_json, "forged-peer").is_none());
    }

    #[test]
    fn canvas_signaling_and_discovery_registries_are_bounded() {
        let mut canvas = HashMap::new();
        for index in 0..(MAX_CANVAS_SESSIONS + 1) {
            let accepted = queue_canvas_signal(
                &mut canvas,
                serde_json::json!({ "session": format!("session-{index}"), "from": "a", "to": "b" }),
            );
            assert_eq!(accepted, index < MAX_CANVAS_SESSIONS);
        }
        for index in 0..(MAX_CANVAS_SIGNAL_QUEUE + 10) {
            assert!(queue_canvas_signal(
                &mut canvas,
                serde_json::json!({ "session": "session-0", "from": "a", "to": "b", "index": index }),
            ));
        }
        assert_eq!(canvas["session-0"].len(), MAX_CANVAS_SIGNAL_QUEUE);

        let now = 1_000;
        let mut peers = std::collections::BTreeMap::new();
        for index in 0..(MAX_DISCOVERY_PEERS + 20) {
            peers.insert(
                format!("peer-{index:04}"),
                PeerInfo {
                    peer_id: format!("peer-{index:04}"),
                    status: "discovered",
                    source: "test".to_string(),
                    relayed: false,
                    addresses: Vec::new(),
                    last_seen: now,
                    is_concierge: false,
                },
            );
        }
        prune_discovery_peers(&mut peers, now);
        assert_eq!(peers.len(), MAX_DISCOVERY_PEERS);
    }

    #[test]
    fn discovery_map_ages_out_stale_discovered_peers_but_keeps_connected() {
        let now = 1_000;
        let mut peers = std::collections::BTreeMap::new();
        let mk = |id: &str, status: &'static str| PeerInfo {
            peer_id: id.to_string(),
            status,
            source: "dht".to_string(),
            relayed: false,
            addresses: Vec::new(),
            last_seen: now,
            is_concierge: false,
        };
        peers.insert("discovered".to_string(), mk("discovered", "discovered"));
        peers.insert("connected".to_string(), mk("connected", "connected"));

        // After the TTL, a merely-discovered peer we never reached again ages out;
        // a live connection persists. No source is immortal (no bootstrap carve-out).
        prune_discovery_peers(&mut peers, now + DISCOVERY_PEER_TTL_SECS + 1);
        assert!(
            !peers.contains_key("discovered"),
            "stale discovered peers should age out by TTL"
        );
        assert!(
            peers.contains_key("connected"),
            "connected peers should never be pruned"
        );
    }

    #[test]
    fn oversized_headers_receive_431_without_unbounded_reads() {
        let (_dir, mem) = store();
        let options = GuiOptions::default();
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let addr = listener.local_addr().expect("addr");
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            serve_connection(&mem, &options, stream).expect("serve");
        });
        let mut client = TcpStream::connect(addr).expect("connect");
        let request = format!(
            "GET / HTTP/1.1\r\nX-Large: {}\r\n\r\n",
            "x".repeat(MAX_HEADER_BYTES)
        );
        client.write_all(request.as_bytes()).expect("write");
        let mut response = String::new();
        client.read_to_string(&mut response).expect("read");
        server.join().expect("join");
        assert!(response.starts_with("HTTP/1.1 431 Request Header Fields Too Large\r\n"));
    }

    // ---- Phase D: loopback gate + privacy mutations --------------------------

    fn options_with_csrf(token: &str) -> GuiOptions {
        GuiOptions {
            csrf_token: token.to_string(),
            ..GuiOptions::default()
        }
    }

    fn post(
        path: &str,
        body: &str,
        host: Option<&str>,
        origin: Option<&str>,
        csrf: Option<&str>,
    ) -> ParsedRequest {
        let mut headers = HashMap::new();
        if let Some(host) = host {
            headers.insert("host".to_string(), host.to_string());
        }
        if let Some(origin) = origin {
            headers.insert("origin".to_string(), origin.to_string());
        }
        if let Some(csrf) = csrf {
            headers.insert("x-csrf-token".to_string(), csrf.to_string());
        }
        headers.insert("content-type".to_string(), "application/json".to_string());
        ParsedRequest {
            method: "POST".to_string(),
            target: path.to_string(),
            headers,
            body: body.to_string(),
        }
    }

    fn get(path: &str, host: Option<&str>) -> ParsedRequest {
        let mut headers = HashMap::new();
        if let Some(host) = host {
            headers.insert("host".to_string(), host.to_string());
        }
        ParsedRequest {
            method: "GET".to_string(),
            target: path.to_string(),
            headers,
            body: String::new(),
        }
    }

    #[test]
    fn domain_providers_endpoint_returns_catalog() {
        let (_dir, mem) = store();
        let _kernel_off = KernelOff::on();
        let options = GuiOptions::default();
        let response = route_request(
            &mem,
            &options,
            &get("/api/domain/providers", Some("127.0.0.1")),
        );
        assert_eq!(response.status, 200, "{}", body(&response));
        let text = body(&response);
        assert!(text.contains("\"id\":\"porkbun\""));
        assert!(text.contains("\"id\":\"unstoppable\""));
        assert!(text.contains("\"replaces_record_sets_on_update\":true"));
    }

    #[test]
    fn domain_plan_endpoint_returns_dnslink_review() {
        let (_dir, mem) = store();
        let _kernel_off = KernelOff::on();
        let options = options_with_csrf("tok");
        let request_body = serde_json::json!({
            "domain": "example.org",
            "platform": "ipfs",
            "mode": "apex",
            "ipns_name": "k51example",
        })
        .to_string();
        let response = route_request(
            &mem,
            &options,
            &post(
                "/api/domain/plan",
                &request_body,
                Some("127.0.0.1"),
                Some("http://127.0.0.1"),
                Some("tok"),
            ),
        );
        assert_eq!(response.status, 200, "{}", body(&response));
        let text = body(&response);
        assert!(text.contains("\"review_token\""));
        assert!(text.contains("_dnslink.example.org"));
        assert!(text.contains("dnslink=/ipns/k51example"));
    }

    #[test]
    fn studio_domain_button_recovers_published_checkpoint_context() {
        assert!(STUDIO_JS.contains("publishedByName: new Map()"));
        assert!(STUDIO_JS.contains("cvLoadPublishCheckpoints"));
        assert!(STUDIO_JS.contains("/api/site/checkpoints"));
        assert!(STUDIO_JS.contains("cvInferPublishPlatform"));
        assert!(STUDIO_JS.contains("needs_publish: true"));
        assert!(STUDIO_JS.contains("domainAfterPublish"));
        assert!(STUDIO_JS.contains("Concierge will continue into domain setup"));
        assert!(STUDIO_JS.contains("Use Connect domain to serve your custom domain"));
        assert!(STUDIO_JS.contains("default host; use Connect domain for your custom domain"));
        assert!(STUDIO_JS.contains("const defaultProvider = (context.platform === \"cloudflare\""));
        assert!(STUDIO_JS.contains("Could not build domain plan"));
        assert!(STUDIO_JS.contains("Domain review failed"));
        assert!(APP_CSS.contains(".domain-card .input { flex: 0 0 auto; width: 100%; box-sizing: border-box; }"));
        assert!(STUDIO_JS.contains("byId(\"publish-modal\").style.display = \"flex\""));
    }

    #[cfg(unix)]
    #[test]
    fn semantic_search_returns_ranked_hits_for_a_query() {
        let (dir, mem) = store();
        let kernel = spawn_fake_kernel(
            dir.path(),
            serde_json::json!({
                "query": "rust ownership",
                "indexed": 2,
                "used_tokens": 12,
                "budget_tokens": 2000,
                "items": [{
                    "cid": "kernel-ranked-cid",
                    "kind": "memory",
                    "preview": "from kernel",
                    "score": 1.0,
                    "similarity": 1.0,
                    "gravity": 0.0,
                    "tokens": 12,
                    "hop": 0
                }]
            }),
        );
        let body = with_kernel_env(dir.path(), || {
            body(&handle(
                &mem,
                "/api/search",
                "q=rust%20ownership&budget=2000&depth=summary",
            ))
        });
        let req = kernel.join().unwrap();
        assert_eq!(req.path, "/api/search");
        assert!(body.contains("\"indexed\":"), "reports index size");
        assert!(body.contains("\"items\":"), "returns a ranked item list");
        assert!(
            body.contains("kernel-ranked-cid"),
            "the GUI returns the kernel-ranked item list: {body}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn semantic_search_routes_to_kernel_when_opted_in() {
        let (dir, mem) = store();
        let kernel = spawn_fake_kernel(
            dir.path(),
            serde_json::json!({
                "query": "rust ownership",
                "indexed": 1,
                "used_tokens": 12,
                "budget_tokens": 2000,
                "items": [{
                    "cid": "kernel-cid",
                    "kind": "memory",
                    "preview": "from kernel",
                    "score": 1.0,
                    "similarity": 1.0,
                    "gravity": 0.0,
                    "tokens": 12,
                    "hop": 0
                }]
            }),
        );
        let options = GuiOptions::default();
        let search_body = with_kernel_env(dir.path(), || {
            body(&handle_with_options(
                &mem,
                &options,
                "/api/search",
                "q=rust%20ownership&budget=2000&depth=summary&kinds=memory",
            ))
        });
        let req = kernel.join().unwrap();
        assert_eq!(req.path, "/api/search");
        assert!(req.query.contains("q=rust%20ownership"));
        assert!(req.query.contains("kinds=memory"));
        assert!(
            search_body.contains("kernel-cid"),
            "uses kernel response: {search_body}"
        );
        let activity = body(&handle_with_options(&mem, &options, "/api/activity", ""));
        assert!(
            activity.contains("retrieve"),
            "kernel searches still appear in activity feed: {activity}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn semantic_search_returns_unavailable_when_kernel_is_disabled() {
        let (dir, mem) = store();
        put_named(
            &mem,
            "rustdoc",
            "the rust borrow checker enforces ownership and lifetimes",
        );
        let response = with_kernel_disabled(dir.path(), || {
            handle(
                &mem,
                "/api/search",
                "q=rust%20ownership&budget=2000&depth=summary",
            )
        });
        let search_body = body(&response);
        assert_eq!(response.status, 503);
        assert!(
            search_body.contains("kernel unavailable"),
            "missing kernel should be explicit, not a GUI-owned index: {search_body}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn peers_route_to_kernel_when_opted_in() {
        let (dir, mem) = store();
        let kernel = spawn_fake_kernel(
            dir.path(),
            serde_json::json!({
                "self": {
                    "peer_id": "kernel-peer",
                    "agent_id": "agent",
                    "online": true,
                    "lat": null,
                    "lon": null
                },
                "peers": [{
                    "peer_id": "generic-ipfs-peer",
                    "status": "discovered",
                    "source": "dht",
                    "relayed": false,
                    "addresses": [],
                    "last_seen": 1,
                    "is_concierge": false,
                    "username": null,
                    "lat": null,
                    "lon": null,
                    "country": null
                }],
                "total": 1,
                "connected": 0
            }),
        );
        let peers_body = with_kernel_env(dir.path(), || body(&handle(&mem, "/api/peers", "")));
        let req = kernel.join().unwrap();
        assert_eq!(req.path, "/api/peers");
        assert!(
            peers_body.contains("generic-ipfs-peer")
                && peers_body.contains("\"is_concierge\":false"),
            "uses kernel peers response: {peers_body}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn phase3_store_read_routes_use_kernel_when_opted_in() {
        let (dir, mem) = store();
        let options = GuiOptions::new(
            "gui-model".to_string(),
            "gui-store".to_string(),
            false,
            None,
        );
        for (path, query, marker) in [
            ("/api/meta", "", "meta"),
            ("/api/resolve", "q=alice", "resolve"),
            ("/api/names", "", "names"),
            ("/api/record", "name=latest", "record"),
            ("/api/checkpoints", "", "checkpoints"),
            ("/api/graph", "name=latest", "graph"),
            ("/api/stats", "name=latest", "stats"),
            ("/api/hot-pins", "", "hot-pins"),
            ("/api/privacy", "name=latest", "privacy"),
        ] {
            let kernel = spawn_fake_kernel(
                dir.path(),
                serde_json::json!({
                    "marker": marker,
                    "mounted_model": "kernel-model",
                    "store": "kernel-store",
                    "csrf_token": "kernel-token",
                }),
            );
            let response_body = with_kernel_env(dir.path(), || {
                body(&handle_with_options(&mem, &options, path, query))
            });
            let req = kernel.join().unwrap();
            assert_eq!(req.path, path);
            assert_eq!(req.query, query);
            assert!(
                response_body.contains(marker),
                "{path} should return the fake kernel response: {response_body}"
            );
            if path == "/api/meta" {
                assert!(response_body.contains("gui-model"));
                assert!(response_body.contains("gui-store"));
                assert!(!response_body.contains("kernel-token"));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn system_console_activity_feed_records_what_the_concierge_does() {
        let (dir, mem) = store();
        put_named(
            &mem,
            "rustdoc",
            "the rust borrow checker enforces ownership and lifetimes",
        );
        let options = GuiOptions::default();

        // Before any work the feed is empty, but the embedder is always reported
        // (declared, not yet loaded) so the console can show the model immediately.
        let initial = body(&handle_with_options(&mem, &options, "/api/activity", ""));
        assert!(
            initial.contains("\"embedder\":"),
            "always reports the embedder: {initial}"
        );
        assert!(
            initial.contains("\"built\":false"),
            "the GUI does not own a loaded search model: {initial}"
        );
        assert!(
            initial.contains("\"owner\":\"kernel\""),
            "retrieval ownership is reported: {initial}"
        );

        let kernel = spawn_fake_kernel(
            dir.path(),
            serde_json::json!({
                "query": "rust ownership",
                "indexed": 1,
                "used_tokens": 12,
                "budget_tokens": 2000,
                "items": [{
                    "cid": "kernel-cid",
                    "kind": "memory",
                    "preview": "from kernel",
                    "score": 1.0,
                    "similarity": 1.0,
                    "gravity": 0.0,
                    "tokens": 12,
                    "hop": 0
                }]
            }),
        );
        let _ = with_kernel_env(dir.path(), || {
            handle_with_options(
                &mem,
                &options,
                "/api/search",
                "q=rust%20ownership&budget=2000",
            )
        });
        let req = kernel.join().unwrap();
        assert_eq!(req.path, "/api/search");
        let after = body(&handle_with_options(&mem, &options, "/api/activity", ""));
        assert!(after.contains("retrieve"), "retrieval shown: {after}");
        assert!(
            after.contains("\"built\":false"),
            "the GUI still does not report a local loaded model: {after}"
        );

        // Incremental polling: ?since=<next_seq> returns only newer lines.
        let parsed: serde_json::Value = serde_json::from_str(&after).unwrap();
        let next_seq = parsed["next_seq"].as_u64().unwrap();
        let tail = body(&handle_with_options(
            &mem,
            &options,
            "/api/activity",
            &format!("since={next_seq}"),
        ));
        let tail_parsed: serde_json::Value = serde_json::from_str(&tail).unwrap();
        assert_eq!(
            tail_parsed["entries"].as_array().unwrap().len(),
            0,
            "no new activity since the last poll: {tail}"
        );
    }

    #[test]
    fn semantic_search_requires_a_query() {
        let (_dir, mem) = store();
        assert_eq!(handle(&mem, "/api/search", "q=").status, 400);
        assert_eq!(handle(&mem, "/api/search", "").status, 400);
    }

    #[test]
    fn messenger_lists_and_revokes_approved_peers() {
        let (_dir, mem) = store();
        let peer = "ab".repeat(32); // a 64-hex username (AgentID)
        mem.add_contact(&peer).unwrap();

        let listed = body(&handle(&mem, "/api/contacts", ""));
        assert!(
            listed.contains(&peer),
            "the approved peer is listed: {listed}"
        );
        assert!(
            listed.contains("\"room\""),
            "each peer carries its 1:1 thread id"
        );

        // Revoke through the same loopback mutation gate the UI uses.
        let options = options_with_csrf("tok");
        let remove = route_request(
            &mem,
            &options,
            &post(
                "/api/contacts/remove",
                &format!("{{\"username\":\"{peer}\"}}"),
                Some("127.0.0.1"),
                Some("http://127.0.0.1"),
                Some("tok"),
            ),
        );
        assert_eq!(remove.status, 200, "{}", body(&remove));
        assert!(body(&remove).contains("\"removed\":true"));

        let after = body(&handle(&mem, "/api/contacts", ""));
        assert!(
            !after.contains(&peer),
            "peer is gone after removal: {after}"
        );
    }

    #[test]
    fn claude_code_capture_is_opt_in_and_toggles_on_attach() {
        let (_dir, mem) = store();
        // Phase C: capture is consent-gated — off until the user attaches.
        assert!(!claude_code_attached(&mem));
        let status = body(&handle(&mem, "/api/claude-code/status", ""));
        assert!(status.contains("\"attached\":false"));

        let options = options_with_csrf("tok");
        let local = Some("127.0.0.1");
        let origin = Some("http://127.0.0.1");

        let attach = route_request(
            &mem,
            &options,
            &post("/api/claude-code/attach", "{}", local, origin, Some("tok")),
        );
        assert_eq!(attach.status, 200, "{}", body(&attach));
        assert!(body(&attach).contains("\"attached\":true"));
        assert!(claude_code_attached(&mem), "consent persisted to the store");
        assert!(body(&handle(&mem, "/api/claude-code/status", "")).contains("\"attached\":true"));

        // Detaching is the safe direction; no password needed.
        let detach = route_request(
            &mem,
            &options,
            &post("/api/claude-code/detach", "{}", local, origin, Some("tok")),
        );
        assert!(body(&detach).contains("\"attached\":false"));
        assert!(!claude_code_attached(&mem));
    }

    #[test]
    fn capture_offsets_persist_across_relaunch() {
        let (_dir, mem) = store();
        // No file yet → empty.
        assert!(load_capture_offsets(&mem).is_empty());
        // Save a couple of offsets, then load them back (simulating a relaunch).
        let mut offsets = std::collections::HashMap::new();
        offsets.insert(std::path::PathBuf::from("/p/a.jsonl"), 128u64);
        offsets.insert(std::path::PathBuf::from("/p/b.jsonl"), 4096u64);
        save_capture_offsets(&mem, &offsets);
        let reloaded = load_capture_offsets(&mem);
        assert_eq!(reloaded.get(std::path::Path::new("/p/a.jsonl")), Some(&128));
        assert_eq!(
            reloaded.get(std::path::Path::new("/p/b.jsonl")),
            Some(&4096)
        );
    }

    #[test]
    fn status_reports_current_project_session_count() {
        let (_dir, mem) = store();
        // The field is always present so the banner can foreground this project.
        let status = body(&handle(&mem, "/api/claude-code/status", ""));
        assert!(status.contains("\"current_project_sessions\":"));
        assert!(status.contains("\"session_count\":"));
    }

    #[test]
    fn claude_code_attach_requires_csrf_like_every_mutation() {
        let (_dir, mem) = store();
        let options = options_with_csrf("tok");
        let no_token = route_request(
            &mem,
            &options,
            &post(
                "/api/claude-code/attach",
                "{}",
                Some("127.0.0.1"),
                Some("http://127.0.0.1"),
                None,
            ),
        );
        assert_eq!(no_token.status, 403, "attach must be CSRF-gated");
        assert!(!claude_code_attached(&mem));
    }

    #[test]
    fn loopback_gate_blocks_cross_site_missing_csrf_and_bad_host() {
        let (_dir, mem) = store();
        put_named(&mem, "latest", "lock me");
        mem.set_password("pw").expect("password");
        let options = options_with_csrf("tok");
        let body = r#"{"target":"latest"}"#;
        let local = Some("127.0.0.1:4173");
        let local_origin = Some("http://127.0.0.1:4173");

        // A fully valid same-origin request with the CSRF token locks the root.
        let ok = route_request(
            &mem,
            &options,
            &post("/api/lock", body, local, local_origin, Some("tok")),
        );
        assert_eq!(ok.status, 200, "valid same-origin POST should lock");

        // Each missing/forged credential is forbidden.
        let no_csrf = route_request(
            &mem,
            &options,
            &post("/api/lock", body, local, local_origin, None),
        );
        let bad_csrf = route_request(
            &mem,
            &options,
            &post("/api/lock", body, local, local_origin, Some("nope")),
        );
        let cross_origin = route_request(
            &mem,
            &options,
            &post(
                "/api/lock",
                body,
                local,
                Some("http://evil.example"),
                Some("tok"),
            ),
        );
        let rebinding_host = route_request(
            &mem,
            &options,
            &post(
                "/api/lock",
                body,
                Some("evil.example"),
                local_origin,
                Some("tok"),
            ),
        );
        for blocked in [&no_csrf, &bad_csrf, &cross_origin, &rebinding_host] {
            assert_eq!(blocked.status, 403, "credential check must forbid");
        }
    }

    #[test]
    fn get_cannot_reach_a_mutation_route_and_rebinding_host_is_forbidden() {
        let (_dir, mem) = store();
        let options = options_with_csrf("tok");
        // GET on a mutation path is simply not a route (read router owns GET).
        let mut get_lock = post("/api/lock", "", Some("127.0.0.1"), None, None);
        get_lock.method = "GET".to_string();
        assert_eq!(route_request(&mem, &options, &get_lock).status, 404);

        // A read with a non-loopback Host (DNS rebinding) is forbidden.
        let mut rebinding = post("/", "", Some("attacker.example"), None, None);
        rebinding.method = "GET".to_string();
        assert_eq!(route_request(&mem, &options, &rebinding).status, 403);

        let mut missing_host = post("/", "", None, None, None);
        missing_host.method = "GET".to_string();
        assert_eq!(route_request(&mem, &options, &missing_host).status, 403);
    }

    #[test]
    fn mutations_are_disabled_when_no_csrf_token_is_configured() {
        let (_dir, mem) = store();
        put_named(&mem, "latest", "x");
        // Default options have an empty token => every POST is refused.
        let options = GuiOptions::default();
        let request = post(
            "/api/lock",
            r#"{"target":"latest"}"#,
            Some("127.0.0.1"),
            Some("http://127.0.0.1"),
            Some(""),
        );
        assert_eq!(route_request(&mem, &options, &request).status, 403);
    }

    #[test]
    fn password_is_never_echoed_by_mutation_responses() {
        let (_dir, mem) = store();
        let fenced = put_named(&mem, "fenced", "x");
        mem.lock_subgraph(&fenced, "fence").expect("lock");
        let options = options_with_csrf("tok");
        let local = Some("127.0.0.1");
        let origin = Some("http://127.0.0.1");
        let secret = "hunter2-very-secret";

        let set = route_request(
            &mem,
            &options,
            &post(
                "/api/set-password",
                &format!(r#"{{"password":"{secret}","confirm_password":"{secret}"}}"#),
                local,
                origin,
                Some("tok"),
            ),
        );
        assert_eq!(set.status, 200);
        assert!(
            !body(&set).contains(secret),
            "set-password must not echo the password"
        );

        // A wrong-password egress-unlock attempt fails 401 and never reflects the input.
        let wrong = route_request(
            &mem,
            &options,
            &post(
                "/api/unlock",
                r#"{"target":"fenced","password":"WRONG"}"#,
                local,
                origin,
                Some("tok"),
            ),
        );
        assert_eq!(wrong.status, 401);
        assert!(!body(&wrong).contains("WRONG"));
    }

    #[test]
    fn password_confirmation_and_first_gui_lock_fail_closed() {
        let (_dir, mem) = store();
        put_named(&mem, "latest", "lock me");
        let options = options_with_csrf("tok");
        let local = Some("127.0.0.1");
        let origin = Some("http://127.0.0.1");

        let premature_lock = route_request(
            &mem,
            &options,
            &post(
                "/api/lock",
                r#"{"target":"latest"}"#,
                local,
                origin,
                Some("tok"),
            ),
        );
        assert_eq!(premature_lock.status, 400);
        assert!(mem.locks().expect("locks").is_empty());

        let mismatch = route_request(
            &mem,
            &options,
            &post(
                "/api/set-password",
                r#"{"password":"one","confirm_password":"two"}"#,
                local,
                origin,
                Some("tok"),
            ),
        );
        assert_eq!(mismatch.status, 400);
        assert!(!mem.password_is_set().expect("password state"));
    }

    #[test]
    fn authorize_publish_requires_acknowledgement_then_password() {
        let (_dir, mem) = store();
        let root = put_named(&mem, "secret", "classified");
        mem.lock_subgraph(&root, "private").expect("lock");
        mem.set_password("pw").expect("password");
        let options = options_with_csrf("tok");
        let local = Some("127.0.0.1");
        let origin = Some("http://127.0.0.1");
        let plan = mem
            .build_egress_plan_for_target("secret", EgressOperation::PublicPublish)
            .unwrap();
        let review_token = options.cache_review(plan.clone()).expect("cache review");

        // No acknowledgement => 400 before any password handling.
        let no_ack_body = serde_json::json!({
            "review_token": &review_token,
            "password": "pw",
        })
        .to_string();
        let no_ack = route_request(
            &mem,
            &options,
            &post(
                "/api/authorize-publish",
                &no_ack_body,
                local,
                origin,
                Some("tok"),
            ),
        );
        assert_eq!(no_ack.status, 400);

        // Acknowledged but wrong password => 401, no grant minted, still blocked.
        let wrong_body = serde_json::json!({
            "review_token": &review_token,
            "password": "WRONG",
            "acknowledge_irreversible": true,
        })
        .to_string();
        let wrong_pw = route_request(
            &mem,
            &options,
            &post(
                "/api/authorize-publish",
                &wrong_body,
                local,
                origin,
                Some("tok"),
            ),
        );
        assert_eq!(wrong_pw.status, 401);
        // No grant was minted by the failed attempt: the root is still blocked.
        let plan = mem
            .build_egress_plan_for_target("secret", EgressOperation::PublicPublish)
            .unwrap();
        assert!(matches!(
            mem.publish_public(&plan),
            Err(Error::PublicationBlocked { .. })
        ));
    }

    #[test]
    fn the_fence_badges_a_subgraph_for_egress_without_hiding_local_view() {
        let (_dir, mem) = store();
        let _kernel_off = KernelOff::on();
        let content = mem
            .put_blob(b"hidden-body-value", "text/plain")
            .expect("put blob");
        let secret = mem
            .put_node(&Node {
                kind: "file_ref".to_string(),
                fields_json: serde_json::json!({
                    "path": "docs/notes.txt",
                    "size": 17,
                    "content": cid_link(&content).expect("content link"),
                })
                .to_string(),
            })
            .expect("put");
        mem.bind("secret", &secret).expect("bind");
        let checkpoint = mem
            .checkpoint("private", &secret, None)
            .expect("checkpoint");
        mem.bind("latest", &checkpoint).expect("bind checkpoint");

        let locked_record = body(&handle(&mem, "/api/record", &format!("cid={}", secret.0)));
        let locked_graph = body(&handle(
            &mem,
            "/api/graph",
            &format!("cid={}", checkpoint.0),
        ));
        let privacy = body(&handle(&mem, "/api/privacy", &format!("cid={}", secret.0)));
        // Content is fully visible locally — the fence guards egress, not viewing …
        assert!(locked_record.contains("docs/notes.txt"));
        assert!(locked_graph.contains("docs/notes.txt"));
        // … and surfaces only as a fence badge (the default under Decision 0026).
        assert!(locked_record.contains("\"locked\":true"));
        assert!(locked_graph.contains("\"fenced\":true"));
        assert!(locked_graph.contains("\"cleared\":false"));
        // The egress-side privacy summary still reports what is fenced from export.
        assert!(privacy.contains("\"fenced\":true"));
        assert!(privacy.contains("\"reachable_node_count\":2"));
        assert!(privacy.contains("\"file_count\":1"));
        assert!(privacy.contains("\"blocked_file_count\":1"));
    }

    #[test]
    fn locked_room_messages_stay_visible_locally_with_an_egress_badge() {
        let (_dir, mem) = store();
        let cid = mem
            .post_message("private-room", "hidden-message-body")
            .expect("post");
        mem.lock_subgraph(&cid, "private room").expect("lock");
        let thread = body(&handle(&mem, "/api/thread", "room=private-room"));
        // The body is shown locally — the lock only fences it from egress …
        assert!(thread.contains("hidden-message-body"));
        // … and surfaces as a lock badge on the message.
        assert!(thread.contains("\"locked\":true"));
    }

    #[test]
    fn gui_publishes_clear_and_locked_exact_reviewed_plans() {
        let (dir, mem) = store();
        let _kernel_off = KernelOff::on();
        mem.set_password("pw").expect("password");
        let options = options_with_csrf("tok");
        let local = Some("127.0.0.1");
        let origin = Some("http://127.0.0.1");

        let clear = put_named(&mem, "clear", "public body");
        let clear_backend = configure_fake_ipfs_backend(&mem, dir.path(), 1);
        let clear_plan = mem
            .build_egress_plan_for_target("clear", EgressOperation::PublicPublish)
            .expect("clear plan");
        let clear_token = options
            .cache_review(clear_plan.clone())
            .expect("cache clear review");
        let clear_body = serde_json::json!({
            "review_token": clear_token,
            "password": "pw",
            "acknowledge_irreversible": true,
        })
        .to_string();
        let clear_response = route_request(
            &mem,
            &options,
            &post(
                "/api/authorize-publish",
                &clear_body,
                local,
                origin,
                Some("tok"),
            ),
        );
        assert_eq!(clear_response.status, 200, "{}", body(&clear_response));
        clear_backend.join().expect("clear backend");

        let locked = put_named(&mem, "locked", "locked body");
        mem.lock_subgraph(&locked, "private").expect("lock");
        let locked_backend = configure_fake_ipfs_backend(&mem, dir.path(), 1);
        let locked_plan = mem
            .build_egress_plan_for_target("locked", EgressOperation::PublicPublish)
            .expect("locked plan");
        let locked_token = options
            .cache_review(locked_plan.clone())
            .expect("cache locked review");
        let locked_body = serde_json::json!({
            "review_token": locked_token,
            "password": "pw",
            "acknowledge_irreversible": true,
        })
        .to_string();
        let locked_response = route_request(
            &mem,
            &options,
            &post(
                "/api/authorize-publish",
                &locked_body,
                local,
                origin,
                Some("tok"),
            ),
        );
        assert_eq!(locked_response.status, 200, "{}", body(&locked_response));
        assert!(body(&locked_response).contains("\"authorization_consumed\":true"));
        locked_backend.join().expect("locked backend");

        let privacy = body(&handle(&mem, "/api/privacy", &format!("cid={}", locked.0)));
        assert!(privacy.contains("\"known_public\":true"));
        let graph = body(&handle(&mem, "/api/graph", &format!("cid={}", locked.0)));
        assert!(graph.contains("\"known_public\":true"));
        let current = mem
            .build_egress_plan_for_target("locked", EgressOperation::PublicPublish)
            .expect("current locked plan");
        assert!(matches!(
            mem.publish_public(&current),
            Err(Error::PublicationBlocked { .. })
        ));
        assert_ne!(clear, locked);
    }

    #[test]
    fn authorize_publish_rejects_a_modified_reviewed_plan() {
        let (_dir, mem) = store();
        let root = put_named(&mem, "secret", "classified");
        mem.set_password("pw").expect("password");
        mem.lock_subgraph(&root, "private").expect("lock");
        let mut reviewed = mem
            .build_egress_plan_for_target("secret", EgressOperation::PublicPublish)
            .expect("plan");
        reviewed.byte_size += 1;
        let options = options_with_csrf("tok");
        let review_token = options
            .cache_review(reviewed)
            .expect("cache modified review");
        let request_body = serde_json::json!({
            "review_token": review_token,
            "password": "pw",
            "acknowledge_irreversible": true,
        })
        .to_string();
        let response = route_request(
            &mem,
            &options,
            &post(
                "/api/authorize-publish",
                &request_body,
                Some("127.0.0.1"),
                Some("http://127.0.0.1"),
                Some("tok"),
            ),
        );
        assert_eq!(response.status, 409);
    }

    #[test]
    fn loopback_gate_requires_host_matching_origin_json_and_rate_limits() {
        let (_dir, mem) = store();
        let options = options_with_csrf("tok");
        let valid = post(
            "/api/nope",
            "{}",
            Some("127.0.0.1:4173"),
            Some("http://127.0.0.1:4173"),
            Some("tok"),
        );

        let missing_host = post(
            "/api/nope",
            "{}",
            None,
            Some("http://127.0.0.1:4173"),
            Some("tok"),
        );
        assert_eq!(route_request(&mem, &options, &missing_host).status, 403);

        let mismatched_origin = post(
            "/api/nope",
            "{}",
            Some("127.0.0.1:4173"),
            Some("http://127.0.0.1:4174"),
            Some("tok"),
        );
        assert_eq!(
            route_request(&mem, &options, &mismatched_origin).status,
            403
        );

        let mut wrong_type = valid;
        wrong_type
            .headers
            .insert("content-type".to_string(), "text/plain".to_string());
        assert_eq!(route_request(&mem, &options, &wrong_type).status, 415);

        for _ in 0..MUTATION_RATE_MAX {
            assert_eq!(
                route_request(
                    &mem,
                    &options,
                    &post(
                        "/api/nope",
                        "{}",
                        Some("127.0.0.1:4173"),
                        Some("http://127.0.0.1:4173"),
                        Some("tok"),
                    ),
                )
                .status,
                404
            );
        }
        assert_eq!(
            route_request(
                &mem,
                &options,
                &post(
                    "/api/nope",
                    "{}",
                    Some("127.0.0.1:4173"),
                    Some("http://127.0.0.1:4173"),
                    Some("tok"),
                ),
            )
            .status,
            429
        );
    }

    #[test]
    fn browser_shell_contains_phase_d_secret_and_state_safeguards() {
        let (_dir, mem) = store();
        let page = ["/", "/app.css", "/app.js", "/wallet.js", "/studio.js"]
            .into_iter()
            .map(|path| body(&handle(&mem, path, "")))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!page.contains(r#"autocomplete = "off""#));
        assert!(page.contains(r#"autocomplete = "new-password""#));
        assert!(page.contains(r#"autocomplete = "current-password""#));
        assert!(page.contains("finally { input.value = \"\"; }"));
        assert!(page.contains("review_token: plan.review_token"));
        assert!(page.contains("Exact CID manifest"));
        assert!(page.contains("cleared-root"));
        assert!(page.contains("partial-cleared"));
        assert!(page.contains("known-public"));
    }

    #[test]
    fn meta_exposes_a_csrf_token_for_the_page() {
        let (_dir, mem) = store();
        let options = options_with_csrf("page-token");
        let meta = body(&handle_with_options(&mem, &options, "/api/meta", ""));
        assert!(meta.contains("page-token"));
        assert!(meta.contains("\"password_set\""));
    }

    #[test]
    fn app_does_not_heartbeat_lifecycle_is_server_owned() {
        // Lifecycle is owned by the server (it watches the browser process it spawned), so the
        // page must not ping /api/heartbeat or /api/closing — a backgrounded tab stopping those
        // pings is exactly what used to kill the server.
        assert!(!APP_JS.contains("/api/heartbeat"));
        assert!(!APP_JS.contains("/api/closing"));
        assert!(!APP_JS.contains("startLifecycle"));
    }

    #[test]
    fn homestead_engine_assets_are_served_locally() {
        let (_dir, mem) = store();
        let options = options_with_csrf("tok");

        // The heavy engines are never loaded by the shell up front.
        assert!(!INDEX_HTML.contains(r#"<script src="/engines/phaser.min.js"></script>"#));
        assert!(!INDEX_HTML.contains(r#"<script src="/engines/babylon.js"></script>"#));
        // The retired procedural-world scripts are gone (replaced by the sandboxed-iframe land).
        assert!(!INDEX_HTML.contains("/homestead-host.js"));
        assert!(!INDEX_HTML.contains("/homestead.js"));

        // Both engines (and the Babylon character controller) are served from local
        // assets — the zero-install promise; each is non-trivial in size.
        for path in [
            "/engines/phaser.min.js",
            "/engines/babylon.js",
            "/engines/CharacterController.js",
        ] {
            let res = handle_with_options(&mem, &options, path, "");
            assert_eq!(res.status, 200, "{path} should be served");
            assert!(res.body.len() > 1000, "{path} should be a real asset");
        }
    }

    #[test]
    fn homestead_renders_the_default_land_in_a_sandboxed_iframe() {
        // The Homestead tab no longer boots a main-page Phaser world (it crashed under the
        // shell's farbled canvas). It renders the default *land* — a pinned, self-contained
        // HTML site — through the proven canvas-preview iframe, and bridges the node to it.

        // The retired main-page mount is gone.
        assert!(!APP_JS.contains("Homestead.boot"));
        assert!(!APP_JS.contains("HomesteadHost"));

        // The tab + viewport exist, and the iframe land path is wired.
        assert!(INDEX_HTML.contains("data-view=\"homestead\""));
        assert!(INDEX_HTML.contains("id=\"homestead-viewport\""));
        assert!(APP_JS.contains("HomesteadLand"));
        assert!(APP_JS.contains("/api/homestead/lands"));
        assert!(APP_JS.contains("/canvas-preview/"));
        // Viewing a land must not hijack Studio's active project.
        assert!(APP_JS.contains("peek: true"));

        // The capability bridge (2a transport + 2b fs.*) is present, source-pinned, default-deny.
        assert!(APP_JS.contains("rpc-reply"));
        assert!(APP_JS.contains("e.source !== frame.contentWindow"));
        assert!(APP_JS.contains("fs.read") && APP_JS.contains("fs.write") && APP_JS.contains("fs.list"));
        assert!(APP_JS.contains("not granted")); // default-deny for ungranted verbs
        // The Phase 1 event feed is folded into the bridge as {concierge:"event"}.
        assert!(APP_JS.contains("/api/homestead/events?since="));
        assert!(APP_JS.contains("/api/homestead/residents"));
        // Per-resident model pickers: the list route and the pin mutation.
        assert!(APP_JS.contains("/api/homestead/resident-models"));
        assert!(APP_JS.contains("/api/homestead/resident-model\""));
        assert!(APP_JS.contains("concierge: \"event\""));
    }

    #[test]
    fn homestead_phase3_objects_drive_real_routes() {
        let (_dir, mem) = store();
        let options = options_with_csrf("tok");
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::create_dir_all(workspace.path().join("src")).unwrap();
        std::fs::write(workspace.path().join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
        let forge = |body: &str| {
            post(
                "/api/homestead/forge",
                body,
                Some("127.0.0.1:4173"),
                Some("http://127.0.0.1:4173"),
                Some("tok"),
            )
        };

        with_workspace_env(workspace.path(), || {
            // Chests: browse the real workspace tree, fenced to the configured workspace.
            let listing = body(&handle_with_options(
                &mem,
                &options,
                "/api/homestead/workspace",
                "",
            ));
            let parsed: serde_json::Value = serde_json::from_str(&listing).unwrap();
            let workspace_root = std::fs::canonicalize(workspace.path())
                .unwrap()
                .display()
                .to_string();
            assert_eq!(parsed["root"].as_str(), Some(workspace_root.as_str()));
            assert!(
                parsed["entries"].to_string().contains("Cargo.toml"),
                "workspace listing should include real repo files: {listing}"
            );
            assert!(
                parsed["entries"].to_string().contains("\"src\""),
                "workspace listing should include real folders: {listing}"
            );
            assert_eq!(
                handle_with_options(&mem, &options, "/api/homestead/workspace", "path=..").status,
                400
            );

            // Anvil: the allowlist is the security boundary — arbitrary commands are rejected.
            assert_eq!(
                route_request(
                    &mem,
                    &options,
                    &forge("{\"name\":\"resident-1\",\"task\":\"rm -rf /\"}")
                )
                .status,
                400
            );
            // A resident name that could escape the residents dir is rejected.
            assert_eq!(
                route_request(
                    &mem,
                    &options,
                    &forge("{\"name\":\"../etc\",\"task\":\"check\"}")
                )
                .status,
                400
            );
            // A valid allowlisted task is queued with the workspace the resident must run in.
            let ok = route_request(
                &mem,
                &options,
                &forge("{\"name\":\"resident-1\",\"task\":\"check\"}"),
            );
            assert_eq!(ok.status, 200);
            assert!(body(&ok).contains("\"id\""));
            let cmd_path = mem.store_dir().unwrap().join("residents/resident-1.cmd");
            let cmd: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(cmd_path).unwrap()).unwrap();
            assert_eq!(cmd["task"].as_str(), Some("check"));
            assert_eq!(cmd["workspace"].as_str(), Some(workspace_root.as_str()));

            // The result route is name-validated and returns JSON (empty until a result exists).
            let res = handle_with_options(&mem, &options, "/api/homestead/forge", "name=resident-1");
            assert_eq!(res.status, 200);
        });
    }

    #[test]
    fn homestead_desk_routes_hand_a_resident_a_task() {
        let (_dir, mem) = store();
        let options = options_with_csrf("tok");
        let desk = |body: &str| {
            post(
                "/api/homestead/desk",
                body,
                Some("127.0.0.1:4173"),
                Some("http://127.0.0.1:4173"),
                Some("tok"),
            )
        };

        // Name, task, and mode are validated.
        assert_eq!(
            route_request(
                &mem,
                &options,
                &desk("{\"name\":\"../etc\",\"task\":\"hi\"}")
            )
            .status,
            400
        );
        assert_eq!(
            route_request(
                &mem,
                &options,
                &desk("{\"name\":\"coder\",\"task\":\"   \"}")
            )
            .status,
            400
        );
        assert_eq!(
            route_request(
                &mem,
                &options,
                &desk("{\"name\":\"coder\",\"task\":\"hi\",\"mode\":\"fly\"}")
            )
            .status,
            400
        );

        // A task lands in the resident's desk inbox with an id and a normalized mode.
        let ok = route_request(
            &mem,
            &options,
            &desk("{\"name\":\"coder\",\"task\":\"Walk east.\",\"mode\":\" World \"}"),
        );
        assert_eq!(ok.status, 200);
        let reply: serde_json::Value = serde_json::from_str(&body(&ok)).unwrap();
        let id = reply["id"].as_str().unwrap().to_string();
        let inbox = mem.store_dir().unwrap().join("residents/coder.agent");
        let queued: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&inbox).unwrap()).unwrap();
        assert_eq!(queued["id"].as_str(), Some(id.as_str()));
        assert_eq!(queued["task"].as_str(), Some("Walk east."));
        assert_eq!(queued["mode"].as_str(), Some("world"));

        // The desk view reports the task as pending until the resident acks it…
        let view = handle_with_options(&mem, &options, "/api/homestead/desk", "name=coder");
        assert_eq!(view.status, 200);
        let parsed: serde_json::Value = serde_json::from_str(&body(&view)).unwrap();
        assert_eq!(parsed["pending"], true);
        assert!(parsed["result"].is_null());
        assert!(parsed["status"].is_null());

        // …and surfaces the resident's answer (and its status) once written.
        std::fs::remove_file(&inbox).unwrap();
        let residents = mem.store_dir().unwrap().join("residents");
        std::fs::write(
            residents.join("coder.agentresult"),
            format!(
                "{{\"id\":\"{id}\",\"ok\":true,\"mode\":\"world\",\"output\":\"ok\",\
                 \"action\":{{\"role\":\"builder\",\"gx\":23,\"gy\":10}}}}"
            ),
        )
        .unwrap();
        std::fs::write(
            residents.join("coder.json"),
            format!(
                "{{\"name\":\"coder\",\"state\":\"idle\",\"ts\":{}}}",
                now_unix()
            ),
        )
        .unwrap();
        let view = handle_with_options(&mem, &options, "/api/homestead/desk", "name=coder");
        let parsed: serde_json::Value = serde_json::from_str(&body(&view)).unwrap();
        assert_eq!(parsed["pending"], false);
        assert_eq!(parsed["result"]["id"].as_str(), Some(id.as_str()));
        assert_eq!(parsed["result"]["action"]["gx"], 23);
        assert_eq!(parsed["status"]["online"], true);
        assert_eq!(
            handle_with_options(&mem, &options, "/api/homestead/desk", "name=../x").status,
            400
        );

        // The chat window is its own page, and the Brain tab opens it.
        let page = handle_with_options(&mem, &options, "/desk", "name=coder");
        assert_eq!(page.status, 200);
        assert!(body(&page).contains("/api/homestead/desk"));
        assert!(INDEX_HTML.contains("brain-residents"));
        assert!(APP_JS.contains("/desk?name="));
    }

    #[test]
    fn homestead_phase4_land_manifest_is_built_and_signed() {
        let (_dir, mem) = store();
        let options = options_with_csrf("tok");

        // A valid engine-neutral core is built into a signed concierge-land.json.
        let ok = route_request(
            &mem,
            &options,
            &post(
                "/api/homestead/land/build",
                "{\"name\":\"My Homestead\",\"coordinates\":{\"x\":1,\"y\":2},\"renderer\":\"phaser2d\",\"render\":{\"phaser2d\":{\"tilemap\":\"a.json\"}}}",
                Some("127.0.0.1:4173"),
                Some("http://127.0.0.1:4173"),
                Some("tok"),
            ),
        );
        assert_eq!(ok.status, 200);
        let json = body(&ok);
        assert!(json.contains("\"signature\""));
        assert!(json.contains("\"signer\""));
        assert!(json.contains("\"renderer\""));

        // A core missing required fields (no renderer) is rejected before signing.
        let bad = route_request(
            &mem,
            &options,
            &post(
                "/api/homestead/land/build",
                "{\"name\":\"x\"}",
                Some("127.0.0.1:4173"),
                Some("http://127.0.0.1:4173"),
                Some("tok"),
            ),
        );
        assert_eq!(bad.status, 400);

        let bad_render = route_request(
            &mem,
            &options,
            &post(
                "/api/homestead/land/build",
                "{\"name\":\"My Homestead\",\"coordinates\":{\"x\":1,\"y\":2},\"renderer\":\"phaser2d\",\"render\":{\"babylon3d\":{\"scene\":\"office.glb\"}}}",
                Some("127.0.0.1:4173"),
                Some("http://127.0.0.1:4173"),
                Some("tok"),
            ),
        );
        assert_eq!(bad_render.status, 400);
    }

    #[test]
    fn homestead_phase4_publish_as_land_reuses_the_gated_publish() {
        // Studio's "Publish as Land": build + sign the manifest, stamp concierge-land.json
        // into the open project, then reuse the existing consent-gated IPFS publish — no new
        // crypto or publish path.
        assert!(STUDIO_JS.contains("cvPublishAsLand"));
        assert!(STUDIO_JS.contains("/api/homestead/land/build"));
        assert!(STUDIO_JS.contains("cvLandRenderBlock"));
        assert!(STUDIO_JS.contains("concierge-land.json"));
        assert!(STUDIO_JS.contains("/api/canvas/write"));
        assert!(STUDIO_JS.contains("cvPublish(\"ipfs\")"));
        assert!(STUDIO_JS.contains("/api/homestead/land/private-plan"));
        assert!(STUDIO_JS.contains("/api/homestead/land/private-publish"));
        assert!(INDEX_HTML.contains("cv-pub-land"));
        assert!(INDEX_HTML.contains("public IPFS or private encrypted swarm"));
    }

    #[test]
    fn homestead_phase4_private_land_review_requires_signed_manifest_and_ack() {
        let (_dir, mem) = store();
        let options = options_with_csrf("tok");
        let folder = canvas_project(&mem, "private-land");
        std::fs::write(folder.join("index.html"), "<h1>land</h1>").expect("index");

        let bad_name = route_request(
            &mem,
            &options,
            &post(
                "/api/homestead/land/private-plan",
                &serde_json::json!({"name":"../private-land","folder":folder}).to_string(),
                Some("127.0.0.1:4173"),
                Some("http://127.0.0.1:4173"),
                Some("tok"),
            ),
        );
        assert_eq!(bad_name.status, 400);

        let missing_manifest = route_request(
            &mem,
            &options,
            &post(
                "/api/homestead/land/private-plan",
                &serde_json::json!({"name":"private-land","folder":folder}).to_string(),
                Some("127.0.0.1:4173"),
                Some("http://127.0.0.1:4173"),
                Some("tok"),
            ),
        );
        assert_eq!(missing_manifest.status, 400);

        let manifest_response = route_request(
            &mem,
            &options,
            &post(
                "/api/homestead/land/build",
                "{\"name\":\"private-land\",\"coordinates\":{\"x\":0,\"y\":0},\"renderer\":\"phaser2d\",\"render\":{\"phaser2d\":{\"entry\":\"index.html\"}}}",
                Some("127.0.0.1:4173"),
                Some("http://127.0.0.1:4173"),
                Some("tok"),
            ),
        );
        assert_eq!(manifest_response.status, 200);
        std::fs::write(folder.join("concierge-land.json"), body(&manifest_response))
            .expect("manifest");

        let plan_response = route_request(
            &mem,
            &options,
            &post(
                "/api/homestead/land/private-plan",
                &serde_json::json!({"name":"private-land","folder":folder}).to_string(),
                Some("127.0.0.1:4173"),
                Some("http://127.0.0.1:4173"),
                Some("tok"),
            ),
        );
        assert_eq!(plan_response.status, 200);
        let plan: serde_json::Value = serde_json::from_str(&body(&plan_response)).unwrap();
        assert_eq!(plan["plan"]["platform"], "private");
        assert!(plan["plan"]["manifest"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["rel"] == "concierge-land.json"));
        let review_token = plan["review_token"].as_str().unwrap();

        let no_ack = route_request(
            &mem,
            &options,
            &post(
                "/api/homestead/land/private-publish",
                &serde_json::json!({
                    "review_token": review_token,
                    "password": "pw"
                })
                .to_string(),
                Some("127.0.0.1:4173"),
                Some("http://127.0.0.1:4173"),
                Some("tok"),
            ),
        );
        assert_eq!(no_ack.status, 400);
    }

    #[test]
    fn homestead_phase5_portal_handshake_routes_gate_private_doors() {
        let (_dir, mem) = store();
        mem.set_password("pw").expect("password");
        let options = options_with_csrf("tok");
        let portal = |path: &str, payload: serde_json::Value| {
            route_request(
                &mem,
                &options,
                &post(
                    path,
                    &payload.to_string(),
                    Some("127.0.0.1:4173"),
                    Some("http://127.0.0.1:4173"),
                    Some("tok"),
                ),
            )
        };

        // A public door opens immediately, no capability required.
        let public = portal(
            "/api/homestead/portal/unlock",
            serde_json::json!({ "target": "ipns://k51qzi5u" }),
        );
        assert_eq!(public.status, 200);
        let public: serde_json::Value = serde_json::from_str(&body(&public)).unwrap();
        assert_eq!(public["state"], "open");
        assert_eq!(public["public"], true);

        // A private door with no ciphertext root is a malformed request.
        let empty = portal(
            "/api/homestead/portal/unlock",
            serde_json::json!({ "target": "private:", "password": "pw" }),
        );
        assert_eq!(empty.status, 400);

        // A private door we hold no capability for stays LOCKED (no error leak).
        let locked = portal(
            "/api/homestead/portal/unlock",
            serde_json::json!({ "target": "private:bafyNoSuchRoot", "password": "pw" }),
        );
        assert_eq!(locked.status, 200);
        let locked: serde_json::Value = serde_json::from_str(&body(&locked)).unwrap();
        assert_eq!(locked["state"], "locked");

        // A visitor presenting a well-formed but bogus bearer key is turned away.
        let guest = portal(
            "/api/homestead/portal/guest-open",
            serde_json::json!({
                "target": "private:bafyNoSuchRoot",
                "capability": { "ciphertext_root": "bafyNoSuchRoot", "read_key": vec![0u8; 32] }
            }),
        );
        assert_eq!(guest.status, 200);
        let guest: serde_json::Value = serde_json::from_str(&body(&guest)).unwrap();
        assert_eq!(guest["state"], "locked");

        // A malformed capability is a bad request, not a silent lock.
        let malformed = portal(
            "/api/homestead/portal/guest-open",
            serde_json::json!({
                "target": "private:bafyNoSuchRoot",
                "capability": { "ciphertext_root": "x" }
            }),
        );
        assert_eq!(malformed.status, 400);

        // Issue and revoke require a private door and surface auth/lookup failures.
        let issue_public = portal(
            "/api/homestead/portal/issue",
            serde_json::json!({ "target": "ipns://k51qzi5u", "password": "pw" }),
        );
        assert_eq!(issue_public.status, 400);
        let revoke_unknown = portal(
            "/api/homestead/portal/revoke",
            serde_json::json!({ "target": "private:bafyNoSuchRoot", "password": "pw" }),
        );
        assert!(revoke_unknown.status >= 400);

        let package = serde_json::json!({
            "type": "concierge-private-land-package",
            "version": 1,
            "name": "phase5-private-land",
            "destination": "private://homestead/phase5-private-land",
            "manifest_digest": "test-digest",
            "total_bytes": 2,
            "manifest": [],
            "files": [{
                "path": "concierge-land.json",
                "content_type": "application/json",
                "sha256": "test-sha256",
                "bytes_base64": "e30="
            }]
        });
        let package_bytes = serde_json::to_vec_pretty(&package).unwrap();
        let package_root = mem
            .put_node(&Node {
                kind: "blob".to_string(),
                fields_json: serde_json::json!({
                    "bytes": package_bytes
                        .iter()
                        .copied()
                        .map(serde_json::Value::from)
                        .collect::<Vec<_>>(),
                    "media_type": "application/vnd.concierge.land-package+json"
                })
                .to_string(),
            })
            .unwrap();
        mem.bind("phase5-private-land", &package_root).unwrap();
        let private_plan = mem
            .build_encrypt_and_share_plan(
                "phase5-private-land",
                "homestead:phase5",
                &["agent-visitor".to_string()],
            )
            .unwrap();
        mem.create_encrypt_and_share_private_grant(&private_plan, "pw")
            .unwrap();
        let private_share = mem.convert_and_share_private(&private_plan, "pw").unwrap();
        let old_root = private_share.conversion.ciphertext_root;
        let old_target = format!("private:{old_root}");

        // Owner traversal unseals the real private-land package, including its
        // signed concierge-land.json payload, not just a plaintext root.
        let owner_open = portal(
            "/api/homestead/portal/unlock",
            serde_json::json!({ "target": &old_target, "password": "pw" }),
        );
        assert_eq!(owner_open.status, 200, "{}", body(&owner_open));
        let owner_open: serde_json::Value = serde_json::from_str(&body(&owner_open)).unwrap();
        assert_eq!(owner_open["state"], "open");
        assert_eq!(owner_open["ciphertext_root"].as_str(), Some(old_root.as_str()));
        assert_eq!(owner_open["land"]["type"], "concierge-private-land-package");
        assert_eq!(owner_open["land"]["name"], "phase5-private-land");
        assert!(owner_open["land"]["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| file["path"] == "concierge-land.json"
                && file["bytes_base64"].as_str().is_some()));

        // Owner approval issues a bearer, and a visitor can enter the current door
        // with that bearer and no owner password.
        let issued = portal(
            "/api/homestead/portal/issue",
            serde_json::json!({ "target": &old_target, "password": "pw" }),
        );
        assert_eq!(issued.status, 200, "{}", body(&issued));
        let issued: serde_json::Value = serde_json::from_str(&body(&issued)).unwrap();
        assert_eq!(issued["state"], "approved");
        assert_eq!(issued["ciphertext_root"].as_str(), Some(old_root.as_str()));
        let old_bearer = issued["capability"].clone();

        let visitor_open = portal(
            "/api/homestead/portal/guest-open",
            serde_json::json!({ "target": &old_target, "capability": old_bearer.clone() }),
        );
        assert_eq!(visitor_open.status, 200, "{}", body(&visitor_open));
        let visitor_open: serde_json::Value = serde_json::from_str(&body(&visitor_open)).unwrap();
        assert_eq!(visitor_open["state"], "open");
        assert_eq!(
            visitor_open["ciphertext_root"].as_str(),
            Some(old_root.as_str())
        );
        assert_eq!(visitor_open["land"]["name"], "phase5-private-land");

        let revoked = portal(
            "/api/homestead/portal/revoke",
            serde_json::json!({ "target": &old_target, "password": "pw" }),
        );
        assert_eq!(revoked.status, 200, "{}", body(&revoked));
        let revoked: serde_json::Value = serde_json::from_str(&body(&revoked)).unwrap();
        assert_eq!(revoked["state"], "relocked");
        let new_root = revoked["new_root"].as_str().unwrap().to_string();
        let new_target = format!("private:{new_root}");

        // Revoke makes the old door root stale at the portal boundary. The old
        // bearer can still satisfy the core honest-limit behavior for already-held
        // ciphertext, but it cannot pass through a Homestead door anymore.
        let old_target_after_revoke = portal(
            "/api/homestead/portal/guest-open",
            serde_json::json!({ "target": &old_target, "capability": old_bearer.clone() }),
        );
        assert_eq!(old_target_after_revoke.status, 200);
        let old_target_after_revoke: serde_json::Value =
            serde_json::from_str(&body(&old_target_after_revoke)).unwrap();
        assert_eq!(old_target_after_revoke["state"], "locked");

        let new_target_old_bearer = portal(
            "/api/homestead/portal/guest-open",
            serde_json::json!({ "target": &new_target, "capability": old_bearer }),
        );
        assert_eq!(new_target_old_bearer.status, 200);
        let new_target_old_bearer: serde_json::Value =
            serde_json::from_str(&body(&new_target_old_bearer)).unwrap();
        assert_eq!(new_target_old_bearer["state"], "locked");

        // A reload still has the signed manifest's old target. The portal resolves
        // that stale root to the latest current root locally, so the owner can still
        // enter and approve without mutating the signed concierge-land.json.
        let stale_owner_open = portal(
            "/api/homestead/portal/unlock",
            serde_json::json!({ "target": &old_target, "password": "pw" }),
        );
        assert_eq!(stale_owner_open.status, 200, "{}", body(&stale_owner_open));
        let stale_owner_open: serde_json::Value =
            serde_json::from_str(&body(&stale_owner_open)).unwrap();
        assert_eq!(stale_owner_open["state"], "open");
        assert_eq!(
            stale_owner_open["ciphertext_root"].as_str(),
            Some(new_root.as_str())
        );

        // The rotated door can be approved again through the stale signed target,
        // proving revoke re-locked rather than destroying the private land.
        let reissued = portal(
            "/api/homestead/portal/issue",
            serde_json::json!({ "target": &old_target, "password": "pw" }),
        );
        assert_eq!(reissued.status, 200, "{}", body(&reissued));
        let reissued: serde_json::Value = serde_json::from_str(&body(&reissued)).unwrap();
        assert_eq!(reissued["state"], "approved");
        assert_eq!(reissued["ciphertext_root"].as_str(), Some(new_root.as_str()));
        let reopened = portal(
            "/api/homestead/portal/guest-open",
            serde_json::json!({ "target": &old_target, "capability": reissued["capability"].clone() }),
        );
        assert_eq!(reopened.status, 200, "{}", body(&reopened));
        let reopened: serde_json::Value = serde_json::from_str(&body(&reopened)).unwrap();
        assert_eq!(reopened["state"], "open");
        assert_eq!(reopened["ciphertext_root"].as_str(), Some(new_root.as_str()));
    }

    #[test]
    fn homestead_phase6_atlas_maps_lands_anonymous_by_default() {
        let (_dir, mem) = store();
        let options = options_with_csrf("tok");

        // Default: anonymous switch off; no lands stamped yet.
        let empty = handle_with_options(&mem, &options, "/api/atlas", "");
        assert_eq!(empty.status, 200);
        let empty: serde_json::Value = serde_json::from_str(&body(&empty)).unwrap();
        assert_eq!(empty["geo_opt_in"], false);

        // Stamp two signed lands (2D + 3D) as Studio projects carrying concierge-land.json.
        let alpha = canvas_project(&mem, "alpha");
        std::fs::write(
            alpha.join("concierge-land.json"),
            signed_land_json(&mem, &options, "tok", "Alpha", "phaser2d"),
        )
        .unwrap();
        let beta = canvas_project(&mem, "beta");
        std::fs::write(
            beta.join("concierge-land.json"),
            signed_land_json(&mem, &options, "tok", "Beta", "babylon3d"),
        )
        .unwrap();
        let forged = canvas_project(&mem, "forged");
        std::fs::write(
            forged.join("concierge-land.json"),
            r#"{"name":"Forged","coordinates":{"x":0,"y":0},"renderer":"phaser2d","portals":[],"residents":[]}"#,
        )
        .unwrap();

        let atlas = handle_with_options(&mem, &options, "/api/atlas", "");
        assert_eq!(atlas.status, 200);
        let atlas: serde_json::Value = serde_json::from_str(&body(&atlas)).unwrap();
        let islands = atlas["islands"].as_array().unwrap();
        assert_eq!(islands.len(), 2);
        // Engine-neutral: a 2D and a 3D land both map.
        assert!(islands
            .iter()
            .any(|i| i["name"] == "Alpha" && i["renderer"] == "phaser2d"));
        assert!(islands
            .iter()
            .any(|i| i["name"] == "Beta" && i["renderer"] == "babylon3d"));
        assert!(
            !islands.iter().any(|i| i["name"] == "Forged"),
            "unsigned land manifests must not enter the Atlas"
        );
        let alpha_island = islands.iter().find(|i| i["name"] == "Alpha").unwrap();
        assert!(alpha_island["is_self"].as_bool().unwrap());
        assert!(alpha_island["signer"].as_str().is_some());
        assert!(alpha_island["signature"].as_str().is_some());
        // Auto-portal links the owner's own spaces.
        assert!(alpha_island["portals"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["target"] == "land:Beta"));

        // Flip the Anonymity Switch on; it persists across reads.
        let on = route_request(
            &mem,
            &options,
            &post(
                "/api/atlas/anonymity",
                r#"{"geo_opt_in":true}"#,
                Some("127.0.0.1:4173"),
                Some("http://127.0.0.1:4173"),
                Some("tok"),
            ),
        );
        assert_eq!(on.status, 200);
        let after: serde_json::Value =
            serde_json::from_str(&body(&handle_with_options(&mem, &options, "/api/atlas", "")))
                .unwrap();
        assert_eq!(after["geo_opt_in"], true);

        // The Atlas view is wired.
        assert!(INDEX_HTML.contains("data-view=\"atlas\""));
        assert!(APP_JS.contains("/api/atlas"));
    }

    #[test]
    fn homestead_phase7_multiple_residents_render_independently() {
        let (_dir, mem) = store();
        let options = options_with_csrf("tok");
        let residents = mem.store_dir().unwrap().join("residents");
        std::fs::create_dir_all(&residents).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        // A busy resident + a stale one (as if it crashed or the node can't host it).
        std::fs::write(
            residents.join("coder.json"),
            serde_json::json!({
                "schema": 1, "role": "concierge-resident", "city_role": "coder",
                "name": "coder", "pid": 101, "state": "working", "tick": 3, "ts": now,
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            residents.join("clerk.json"),
            serde_json::json!({
                "schema": 1, "role": "concierge-resident", "city_role": "clerk",
                "name": "clerk", "pid": 102, "state": "idle", "tick": 9,
                "ts": now.saturating_sub(100),
            })
            .to_string(),
        )
        .unwrap();

        let res = handle_with_options(&mem, &options, "/api/homestead/residents", "");
        assert_eq!(res.status, 200);
        let payload: serde_json::Value = serde_json::from_str(&body(&res)).unwrap();
        let list = payload["residents"].as_array().unwrap();
        assert_eq!(list.len(), 2, "every resident appears, independently");

        let coder = list.iter().find(|r| r["name"] == "coder").unwrap();
        let clerk = list.iter().find(|r| r["name"] == "clerk").unwrap();
        // city_role passes through so the world can map each to its sprite.
        assert_eq!(coder["city_role"], "coder");
        assert_eq!(coder["online"], true);
        assert_eq!(coder["state"], "working");
        // A stale resident is simply offline — its neighbours and the world keep running.
        assert_eq!(clerk["city_role"], "clerk");
        assert_eq!(clerk["online"], false);
    }

    // Write the pin registry (sites.json) the lands endpoint reads. Each tuple is
    // (folder/dir, ipns, last_cid, published_at); a None CID means "not pinned" (a draft).
    fn write_sites(mem: &MemCli, rows: &[(&str, &str, Option<&str>, i64)]) {
        let mut sites = serde_json::Map::new();
        for (dir, ipns, cid, ts) in rows {
            sites.insert(
                (*dir).to_string(),
                serde_json::json!({
                    "name": dir, "ipns": ipns, "dir": dir,
                    "last_cid": cid, "published_at": ts,
                }),
            );
        }
        std::fs::write(
            mem.store_dir().unwrap().join("sites.json"),
            serde_json::json!({ "sites": sites }).to_string(),
        )
        .unwrap();
    }

    fn land_project(mem: &MemCli, name: &str) -> std::path::PathBuf {
        let p = canvas_project(mem, name);
        std::fs::write(p.join("index.html"), "<h1>land</h1>").unwrap();
        p
    }

    fn signed_land_project(
        mem: &MemCli,
        folder: &str,
        display_name: &str,
        renderer: &str,
    ) -> std::path::PathBuf {
        let p = land_project(mem, folder);
        let mut render = serde_json::Map::new();
        render.insert(
            renderer.to_string(),
            serde_json::json!({ "entry": "index.html" }),
        );
        let core = concierge_core::homestead::LandCore {
            name: display_name.to_string(),
            coordinates: concierge_core::homestead::Coordinates { x: 0, y: 0 },
            renderer: renderer.to_string(),
            portals: Vec::new(),
            residents: Vec::new(),
        };
        let manifest = concierge_core::homestead::LandManifest::build_signed(
            mem,
            core,
            serde_json::Value::Object(render),
        )
        .unwrap();
        std::fs::write(
            p.join("concierge-land.json"),
            manifest.to_json().unwrap(),
        )
        .unwrap();
        p
    }

    #[test]
    fn homestead_lands_lists_only_pinned_projects_under_the_canvas_root() {
        let (_dir, mem) = store();
        let options = options_with_csrf("tok");

        signed_land_project(&mem, "alpha", "Alpha Land", "babylon3d");
        signed_land_project(&mem, "beta", "Beta Land", "canvas2d");
        land_project(&mem, "draft");
        let unsigned = land_project(&mem, "unsigned");
        std::fs::write(
            unsigned.join("concierge-land.json"),
            r#"{"name":"Unsigned","renderer":"canvas2d"}"#,
        )
        .unwrap();

        // A pinned record pointing OUTSIDE the canvas root must never become a land.
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("index.html"), "<h1>x</h1>").unwrap();
        let outside_dir = outside.path().to_string_lossy().to_string();
        write_sites(
            &mem,
            &[
                ("alpha", "k51alpha", Some("bafyalpha"), 100),
                ("beta", "k51beta", Some("bafybeta"), 200),
                ("draft", "k51draft", None, 0),
                (&outside_dir, "k51else", Some("bafyelse"), 300),
            ],
        );

        let resp: serde_json::Value = serde_json::from_str(&body(&handle_with_options(
            &mem,
            &options,
            "/api/homestead/lands",
            "",
        )))
        .unwrap();
        let lands = resp["lands"].as_array().unwrap();
        // Only the two signed, in-canvas, index-bearing projects are lands.
        assert_eq!(lands.len(), 2, "{resp}");
        let names: Vec<&str> = lands
            .iter()
            .filter_map(|l| l["folder_name"].as_str())
            .collect();
        assert!(names.contains(&"alpha") && names.contains(&"beta"));
        assert!(!names.contains(&"draft"), "unsigned drafts are not lands");
        assert!(!names.contains(&"unsigned"), "unsigned manifests are not lands");
        // Signed manifest fields and pin metadata surface through.
        let alpha = lands.iter().find(|l| l["folder_name"] == "alpha").unwrap();
        assert_eq!(alpha["name"], "Alpha Land");
        assert_eq!(alpha["renderer"], "babylon3d");
        assert_eq!(alpha["pinned"], true);
        let beta = lands.iter().find(|l| l["folder_name"] == "beta").unwrap();
        assert_eq!(beta["renderer"], "canvas2d");
        assert_eq!(beta["pinned"], true);
        // No pointer set → default is the most-recently-pinned (beta -> "Beta Land", published_at 200).
        assert_eq!(resp["default"], "Beta Land");
        assert_eq!(beta["is_default"], true);
    }

    #[test]
    fn homestead_default_land_pointer_overrides_newest_and_is_settable() {
        let (_dir, mem) = store();
        let options = options_with_csrf("tok");
        signed_land_project(&mem, "older", "Older", "canvas2d");
        signed_land_project(&mem, "newer", "Newer", "canvas2d");
        write_sites(
            &mem,
            &[
                ("older", "k1", Some("c1"), 100),
                ("newer", "k2", Some("c2"), 200),
            ],
        );
        let lands = |mem: &MemCli| -> serde_json::Value {
            serde_json::from_str(&body(&handle_with_options(
                mem,
                &options,
                "/api/homestead/lands",
                "",
            )))
            .unwrap()
        };
        let set_default = |mem: &MemCli, name: &str| {
            route_request(
                mem,
                &options,
                &post(
                    "/api/homestead/default-land",
                    &serde_json::json!({ "folder_name": name }).to_string(),
                    Some("127.0.0.1:4173"),
                    Some("http://127.0.0.1:4173"),
                    Some("tok"),
                ),
            )
        };

        // No pointer → newest ("Newer") is the default.
        assert_eq!(lands(&mem)["default"], "Newer");

        // The Homestead's own pointer (decoupled from Studio's .active) wins over newest.
        let canvas_root = mem.store_dir().unwrap().join("canvas");
        assert_eq!(set_default(&mem, "older").status, 200);
        assert_eq!(
            std::fs::read_to_string(canvas_root.join(".homestead-land")).unwrap(),
            "older"
        );
        assert_eq!(lands(&mem)["default"], "Older");

        // Traversal + unknown land are refused; the pointer is left intact.
        assert_eq!(set_default(&mem, "../etc").status, 400);
        assert_eq!(set_default(&mem, "ghost").status, 400);
        assert_eq!(
            std::fs::read_to_string(canvas_root.join(".homestead-land")).unwrap(),
            "older"
        );
    }

    #[test]
    fn canvas_open_peek_does_not_claim_the_active_project() {
        let (_dir, mem) = store();
        let options = GuiOptions::default();
        let site = land_project(&mem, "peeked");
        let folder = site.to_string_lossy().to_string();
        let active = mem.store_dir().unwrap().join("canvas/.active");

        // Peek registers the preview but must leave Studio's active project untouched.
        let r = mutation_canvas_open(
            &mem,
            &options,
            &serde_json::json!({ "folder": folder, "peek": true }).to_string(),
        );
        assert_eq!(r.status, 200);
        assert!(!active.exists(), "peek must not claim the active project");

        // A real open (no peek) claims it, as Studio expects.
        let r = mutation_canvas_open(
            &mem,
            &options,
            &serde_json::json!({ "folder": folder }).to_string(),
        );
        assert_eq!(r.status, 200);
        assert_eq!(std::fs::read_to_string(&active).unwrap(), "peeked");
    }

    #[test]
    fn canvas_write_rejects_paths_escaping_the_land_folder() {
        // The bridge's fs.write forwards a relative path under the token's folder; the server
        // path-guard is what actually confines it. Traversal must be refused.
        let (_dir, mem) = store();
        let options = GuiOptions::default();
        let site = land_project(&mem, "guarded");
        let open = body(&mutation_canvas_open(
            &mem,
            &options,
            &serde_json::json!({ "folder": site.to_string_lossy() }).to_string(),
        ));
        let token = serde_json::from_str::<serde_json::Value>(&open).unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string();

        for bad in ["../escape.txt", "../../escape.txt", "sub/../../escape.txt"] {
            let w = mutation_canvas_write(
                &mem,
                &options,
                &serde_json::json!({ "token": token, "path": bad, "content": "x" }).to_string(),
            );
            assert!(w.status >= 400, "{bad} must be rejected, got {}", w.status);
        }
        // A legitimate relative write still works, inside the folder.
        let ok = mutation_canvas_write(
            &mem,
            &options,
            &serde_json::json!({ "token": token, "path": "notes.txt", "content": "hi" }).to_string(),
        );
        assert_eq!(ok.status, 200);
        assert!(site.join("notes.txt").is_file());
        // Nothing escaped the canvas root.
        assert!(!mem.store_dir().unwrap().join("canvas/escape.txt").exists());
        assert!(!mem.store_dir().unwrap().join("escape.txt").exists());
    }

    #[test]
    fn homestead_phase1_ingested_jsonl_events_reach_the_resident_feed() {
        let (_dir, mem) = store();
        let options = options_with_csrf("tok");
        let content = [
            serde_json::json!({
                "host_id": "phase1-test",
                "session_id": "s1",
                "ts": "2026-06-21T12:00:00Z",
                "type": "tool_call_started",
                "tool": "compile",
                "args_json": "{\"cmd\":\"cargo check\"}"
            })
            .to_string(),
            serde_json::json!({
                "host_id": "phase1-test",
                "session_id": "s1",
                "ts": "2026-06-21T12:00:01Z",
                "type": "model_response",
                "text": "I checked the project."
            })
            .to_string(),
            serde_json::json!({
                "host_id": "phase1-test",
                "session_id": "s1",
                "ts": "2026-06-21T12:00:02Z",
                "type": "tool_call_finished",
                "tool": "compile",
                "ok": true,
                "result_json": "{\"status\":0}"
            })
            .to_string(),
        ]
        .join("\n");
        let request_body = serde_json::json!({ "content": content }).to_string();

        let ingest = route_request(
            &mem,
            &options,
            &post(
                "/api/ingest",
                &request_body,
                Some("127.0.0.1"),
                Some("http://127.0.0.1"),
                Some("tok"),
            ),
        );
        assert_eq!(ingest.status, 200);

        let feed = body(&handle_with_options(
            &mem,
            &options,
            "/api/homestead/events",
            "",
        ));
        let parsed: serde_json::Value = serde_json::from_str(&feed).unwrap();
        let events = parsed["events"].as_array().unwrap();
        assert_eq!(events.len(), 3, "resident feed should mirror live JSONL events: {feed}");
        assert_eq!(events[0]["type"], "tool_call_started");
        assert_eq!(events[0]["tool"], "compile");
        assert_eq!(events[1]["type"], "model_response");
        assert_eq!(events[1]["text"], "I checked the project.");
        assert_eq!(events[2]["type"], "tool_call_finished");
        assert_eq!(events[2]["ok"], true);
    }

    #[test]
    fn homestead_phase2_resident_status_route_reads_supervised_heartbeats() {
        let (_dir, mem) = store();
        let options = options_with_csrf("tok");
        let residents_dir = mem.store_dir().unwrap().join("residents");
        std::fs::create_dir_all(&residents_dir).unwrap();
        std::fs::write(
            residents_dir.join("resident-1.json"),
            serde_json::json!({
                "schema": 1,
                "role": "concierge-resident",
                "name": "resident-1",
                "workdir": mem.working_dir().display().to_string(),
                "pid": 12345,
                "state": "working",
                "tick": 9,
                "ts": now_unix(),
                "capabilities": {
                    "local_llm": {
                        "provider": "ollama",
                        "endpoint": "http://127.0.0.1:11434",
                        "reachable": false
                    },
                    "background_indexing": {
                        "owner": "resident",
                        "state": "ready"
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(residents_dir.join("broken.json"), "{").unwrap();

        let body = body(&handle_with_options(
            &mem,
            &options,
            "/api/homestead/residents",
            "",
        ));
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        let residents = parsed["residents"].as_array().unwrap();
        assert_eq!(residents.len(), 1, "bad status files are skipped: {body}");
        assert_eq!(residents[0]["name"], "resident-1");
        assert_eq!(residents[0]["state"], "working");
        assert_eq!(residents[0]["online"], true);
        assert_eq!(residents[0]["capabilities"]["local_llm"]["provider"], "ollama");
        assert_eq!(
            residents[0]["capabilities"]["background_indexing"]["owner"],
            "resident"
        );
    }

    #[test]
    fn homestead_phase0_events_are_structured_and_incremental() {
        let (_dir, mem) = store();
        let options = options_with_csrf("tok");

        options.emit_homestead_event(CoreEvent::ToolCallStarted {
            tool: "phase0_test".to_string(),
            args_json: Some(serde_json::json!({ "from": "kernel" }).to_string()),
        });
        options.emit_homestead_event(CoreEvent::ModelResponse {
            text: "event channel ready".to_string(),
        });

        let first = body(&handle_with_options(
            &mem,
            &options,
            "/api/homestead/events",
            "",
        ));
        let parsed: serde_json::Value = serde_json::from_str(&first).unwrap();
        let events = parsed["events"].as_array().unwrap();
        assert_eq!(events.len(), 2, "both typed events are returned: {first}");
        assert_eq!(events[0]["type"], "tool_call_started");
        assert_eq!(events[0]["tool"], "phase0_test");
        assert_eq!(events[0]["source"], "kernel");
        assert_eq!(events[1]["type"], "model_response");
        assert_eq!(events[1]["text"], "event channel ready");

        let next_seq = parsed["next_seq"].as_u64().unwrap();
        let empty = body(&handle_with_options(
            &mem,
            &options,
            "/api/homestead/events",
            &format!("since={next_seq}"),
        ));
        let empty_parsed: serde_json::Value = serde_json::from_str(&empty).unwrap();
        assert_eq!(empty_parsed["events"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn convert_private_is_gated_password_protected_and_surfaces_in_privacy() {
        let (_dir, mem) = store();
        let _kernel_off = KernelOff::on();
        put_named(&mem, "latest", "secret content");
        let options = options_with_csrf("tok");
        let local = Some("127.0.0.1");
        let origin = Some("http://127.0.0.1");

        let set = route_request(
            &mem,
            &options,
            &post(
                "/api/set-password",
                r#"{"password":"pw","confirm_password":"pw"}"#,
                local,
                origin,
                Some("tok"),
            ),
        );
        assert_eq!(set.status, 200);

        let review = handle_with_options(
            &mem,
            &options,
            "/api/egress-plan",
            "op=private&name=latest&namespace=team%3Awetlands&recipients=agent-recipient",
        );
        assert_eq!(review.status, 200);
        let review: serde_json::Value = serde_json::from_slice(&review.body).unwrap();
        let review_token = review["review_token"].as_str().unwrap();

        // Missing CSRF is forbidden by the gate (never reaches the handler).
        let no_csrf = route_request(
            &mem,
            &options,
            &post(
                "/api/convert-private",
                &serde_json::json!({
                    "review_token": review_token,
                    "password": "pw",
                    "acknowledge_private": true,
                })
                .to_string(),
                local,
                origin,
                None,
            ),
        );
        assert_eq!(no_csrf.status, 403);

        // Destination and recipient review must be explicitly acknowledged.
        let no_acknowledgement = route_request(
            &mem,
            &options,
            &post(
                "/api/convert-private",
                &serde_json::json!({
                    "review_token": review_token,
                    "password": "pw",
                })
                .to_string(),
                local,
                origin,
                Some("tok"),
            ),
        );
        assert_eq!(no_acknowledgement.status, 400);

        // Wrong password is rejected (authentication failed).
        let wrong = route_request(
            &mem,
            &options,
            &post(
                "/api/convert-private",
                &serde_json::json!({
                    "review_token": review_token,
                    "password": "WRONG",
                    "acknowledge_private": true,
                })
                .to_string(),
                local,
                origin,
                Some("tok"),
            ),
        );
        assert_eq!(wrong.status, 401);

        // A valid request converts and the privacy endpoint then shows the copy.
        let ok = route_request(
            &mem,
            &options,
            &post(
                "/api/convert-private",
                &serde_json::json!({
                    "review_token": review_token,
                    "password": "pw",
                    "acknowledge_private": true,
                })
                .to_string(),
                local,
                origin,
                Some("tok"),
            ),
        );
        assert_eq!(ok.status, 200);
        assert!(body(&ok).contains("ciphertext_root"));
        assert!(body(&ok).contains("\"capability\""));

        let privacy = body(&handle(&mem, "/api/privacy", "name=latest"));
        assert!(privacy.contains("encrypted_private_copy"));
        assert!(privacy.contains("\"baf"));
        assert!(!privacy.contains("read_key"));
        let graph = body(&handle(&mem, "/api/graph", "name=latest"));
        assert!(graph.contains("\"encrypted_private\":true"));
    }

    #[test]
    fn no_running_gui_means_no_reuse() {
        let (_dir, mem) = store();
        assert!(running_gui_port(&mem).is_none());
    }

    #[test]
    fn stale_lockfile_does_not_match_a_dead_server() {
        let (_dir, mem) = store();
        // A lockfile pointing at a port nothing serves must not be reused.
        let path = mem.store_dir().unwrap().join("gui.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"pid":999999,"port":59123}"#).unwrap();
        assert!(running_gui_port(&mem).is_none());
    }

    #[test]
    fn pick_free_port_returns_a_bindable_port() {
        let port = pick_free_port(48910);
        // Whatever it returns must actually be bindable now.
        assert!(TcpListener::bind(("127.0.0.1", port)).is_ok());
    }

    #[test]
    fn wallet_browser_detection_is_callable_and_any_path_is_real() {
        // Environment-dependent: just prove it can't panic and never returns a
        // non-existent path (the shell launcher relies on that), for both browsers.
        for path in [brave_path(), opera_path()].into_iter().flatten() {
            assert!(path.exists(), "a detected browser path must exist");
        }
        if let Some((kind, path)) = wallet_browser() {
            assert!(path.exists());
            assert!(matches!(kind, WalletBrowser::Brave | WalletBrowser::Opera));
        }
    }
}
