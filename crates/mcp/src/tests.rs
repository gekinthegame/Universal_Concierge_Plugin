use super::*;

fn store() -> (tempfile::TempDir, MemCli) {
    let dir = tempfile::tempdir().unwrap();
    let mem = MemCli::new(dir.path());
    (dir, mem)
}

fn call(mem: &MemCli, write_enabled: bool, method: &str, params: Value) -> Value {
    dispatch(mem, write_enabled, method, Some(&params), &json!(1))
}

#[test]
fn initialization_unknown_methods_and_output_framing_are_json_rpc() {
    let (_dir, mem) = store();
    let initialized = dispatch(&mem, false, "initialize", None, &json!(7));
    assert_eq!(initialized["jsonrpc"], "2.0");
    assert_eq!(initialized["id"], 7);
    assert_eq!(initialized["result"]["protocolVersion"], PROTOCOL_VERSION);

    let unknown = dispatch(&mem, false, "missing", None, &json!(8));
    assert_eq!(unknown["error"]["code"], -32601);

    let mut out = Vec::new();
    write_msg(&mut out, &initialized).unwrap();
    assert_eq!(out.iter().filter(|byte| **byte == b'\n').count(), 1);
    serde_json::from_slice::<Value>(&out[..out.len() - 1]).unwrap();
}

#[test]
fn read_only_mode_hides_and_rejects_every_write_tool() {
    let (_dir, mem) = store();
    let listed = dispatch(&mem, false, "tools/list", None, &json!(1));
    let names = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect::<Vec<_>>();
    for write in [
        "concierge.put_node",
        "concierge.put_blob",
        "concierge.bind",
        "concierge.write_site",
        "concierge.write_asset",
        "concierge.scaffold_engine",
    ] {
        assert!(!names.contains(&write));
        let rejected = call(
            &mem,
            false,
            "tools/call",
            json!({ "name": write, "arguments": {} }),
        );
        assert_eq!(rejected["result"]["isError"], true);
    }
}

#[test]
fn design_guide_exposes_game_studio_topics() {
    let (_dir, mem) = store();
    let listed = dispatch(&mem, false, "tools/list", None, &json!(1));
    let design_tool = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "concierge.design_guide")
        .expect("design guide tool listed");
    let description = design_tool["description"].as_str().unwrap();
    assert!(description.contains("Game Studio"));
    assert!(description.contains("game design"));

    for (topic, token) in [
        ("studio", "Collaborative Consultant"),
        ("game_design", "MDA Framework"),
        ("art_direction", "Art Bible"),
        // The Phase 3 end-to-end pipeline, retargeted to the Babylon engine + its constraints.
        ("game_studio", "Game Studio Pipeline"),
        ("pipeline", "Quality Gates"),
        ("workflow", "Traceability"),
    ] {
        let res = call(
            &mem,
            false,
            "tools/call",
            json!({
                "name": "concierge.design_guide",
                "arguments": { "topic": topic }
            }),
        );
        assert_eq!(res["result"]["isError"], false, "{topic} should load");
        let text = res["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains(token),
            "{topic} guide should contain `{token}`: {text}"
        );
        assert!(
            !text.contains("invoke_agent"),
            "{topic} guide must not advertise unsupported agent spawning"
        );
    }

    let overview = call(
        &mem,
        false,
        "tools/call",
        json!({
            "name": "concierge.design_guide",
            "arguments": {}
        }),
    );
    let overview_text = overview["result"]["content"][0]["text"].as_str().unwrap();
    assert!(overview_text.contains("Game Studio (CCGS"));
    assert!(overview_text.contains("game_design"));
    // The Phase 3 pipeline is the advertised starting point for game/3D/movie work.
    assert!(overview_text.contains("game_studio"));
}

#[test]
fn write_tools_only_stage_local_files_and_reject_unsafe_paths() {
    let (_dir, mem) = store();
    let staged = call(
        &mem,
        true,
        "tools/call",
        json!({
            "name": "concierge.write_site",
            "arguments": { "name": "demo", "html": "<h1>staged</h1>" }
        }),
    );
    assert_eq!(staged["result"]["isError"], false);
    let path = mem.store_dir().unwrap().join("canvas/demo/index.html");
    assert_eq!(std::fs::read_to_string(path).unwrap(), "<h1>staged</h1>");
    assert!(mem.publish_receipts().unwrap().is_empty());

    let traversal = call(
        &mem,
        true,
        "tools/call",
        json!({
            "name": "concierge.write_asset",
            "arguments": { "path": "../secret", "content": "x" }
        }),
    );
    assert_eq!(traversal["result"]["isError"], true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("outside.txt");
        std::fs::write(&outside_file, "original").unwrap();
        symlink(
            &outside_file,
            mem.store_dir().unwrap().join("canvas/demo/linked.txt"),
        )
        .unwrap();
        let symlink_write = call(
            &mem,
            true,
            "tools/call",
            json!({
                "name": "concierge.write_asset",
                "arguments": { "site": "demo", "path": "linked.txt", "content": "changed" }
            }),
        );
        assert_eq!(symlink_write["result"]["isError"], true);
        assert_eq!(std::fs::read_to_string(&outside_file).unwrap(), "original");
    }

    let bad_base64 = call(
        &mem,
        true,
        "tools/call",
        json!({
            "name": "concierge.write_asset",
            "arguments": { "path": "x.bin", "content": "%%%", "base64": "true" }
        }),
    );
    assert_eq!(bad_base64["result"]["isError"], true);
}

#[test]
fn write_tools_target_the_active_studio_project_not_draft() {
    let (_dir, mem) = store();
    // Simulate the GUI marking a freshly-created Studio project as active.
    let canvas = mem.store_dir().unwrap().join("canvas");
    std::fs::create_dir_all(&canvas).unwrap();
    std::fs::write(canvas.join(".active"), b"my-movie").unwrap();

    // write_asset with NO `site` arg must land in the active project, not "draft".
    let staged = call(
        &mem,
        true,
        "tools/call",
        json!({
            "name": "concierge.write_asset",
            "arguments": { "path": "animation.js", "content": "// gsap timeline" }
        }),
    );
    let text = staged["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("my-movie"),
        "asset should target the active project: {text}"
    );
    assert!(
        mem.store_dir()
            .unwrap()
            .join("canvas/my-movie/animation.js")
            .is_file(),
        "file should be written into the active project folder"
    );

    // Stage capture.js so list_site recognizes a Movie project.
    call(
        &mem,
        true,
        "tools/call",
        json!({
            "name": "concierge.write_asset",
            "arguments": { "path": "capture.js", "content": "// renderer" }
        }),
    );

    // list_site (a read tool, no args) enumerates the staged files + the movie directive.
    let listed = call(
        &mem,
        false,
        "tools/call",
        json!({ "name": "concierge.list_site", "arguments": {} }),
    );
    let lt = listed["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        lt.contains("animation.js") && lt.contains("capture.js"),
        "list_site should enumerate staged files: {lt}"
    );
    assert!(
        lt.contains("EDITING animation.js"),
        "list_site should steer the model to edit, not re-scaffold: {lt}"
    );

    // With no `.active` marker, write tools fall back to the default "draft".
    std::fs::remove_file(canvas.join(".active")).unwrap();
    let fallback = call(
        &mem,
        true,
        "tools/call",
        json!({
            "name": "concierge.write_asset",
            "arguments": { "path": "index.html", "content": "<!doctype html>" }
        }),
    );
    let ft = fallback["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        ft.contains("'draft'"),
        "with no active project, should fall back to draft: {ft}"
    );
}

#[test]
fn resources_read_returns_bound_records_and_rejects_bad_uris() {
    let (_dir, mem) = store();
    let cid = mem
        .put_node(&Node {
            kind: "memory".into(),
            fields_json: json!({ "text": "hello", "kind": "reference" }).to_string(),
        })
        .unwrap();
    mem.bind("latest", &cid).unwrap();
    let read = call(
        &mem,
        false,
        "resources/read",
        json!({ "uri": "concierge://name/latest" }),
    );
    assert!(read["result"]["contents"][0]["text"]
        .as_str()
        .unwrap()
        .contains("hello"));

    let bad = call(
        &mem,
        false,
        "resources/read",
        json!({ "uri": "file:///etc/passwd" }),
    );
    assert_eq!(bad["error"]["code"], -32602);
}

#[test]
fn scaffold_engine_motion_bundles_gsap_and_lottie() {
    let (_dir, mem) = store();
    let res = call(
        &mem,
        true,
        "tools/call",
        json!({
            "name": "concierge.scaffold_engine",
            "arguments": { "engine": "motion", "site": "anim" }
        }),
    );
    assert_eq!(res["result"]["isError"], false);
    // The 2D motion path points 3D work at the cinematic three scaffold, so a 3D movie
    // inherits the premium defaults instead of being steered to Blender.
    let motion_text = res["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        motion_text.contains("scaffold_engine(engine='three')"),
        "motion scaffold should route 3D to the cinematic three path: {motion_text}"
    );
    let folder = mem.store_dir().unwrap().join("canvas/anim");
    assert!(std::fs::metadata(folder.join("gsap.min.js")).unwrap().len() > 1000);
    assert!(
        std::fs::metadata(folder.join("lottie.min.js"))
            .unwrap()
            .len()
            > 1000
    );
    // STAGING ONLY — nothing published.
    assert!(mem.publish_receipts().unwrap().is_empty());

    // The capture renderer must blit through a 2D scratch canvas (so WebGL/3D frames
    // aren't captured blank) and select #stage / __canvas, not just the first canvas.
    let capture = std::fs::read_to_string(folder.join("capture.js")).unwrap();
    assert!(
        capture.contains("sctx.drawImage(canvas") && capture.contains("new VideoFrame(scratch"),
        "capture.js must encode a 2D blit, not the raw (possibly-WebGL) canvas"
    );
    assert!(
        capture.contains("window.__canvas || document.querySelector('#stage')"),
        "capture.js must prefer __canvas/#stage so a Three.js scene is the captured canvas"
    );
}

#[test]
fn scaffold_engine_three_gives_a_capturable_seekable_3d_contract() {
    let (_dir, mem) = store();
    let res = call(
        &mem,
        true,
        "tools/call",
        json!({
            "name": "concierge.scaffold_engine",
            "arguments": { "engine": "three", "site": "scene" }
        }),
    );
    assert_eq!(res["result"]["isError"], false);
    let text = res["result"]["content"][0]["text"].as_str().unwrap();
    // Without these, a Three.js scene renders live but exports a BLANK video.
    assert!(
        text.contains("preserveDrawingBuffer: true"),
        "three snippet must keep the WebGL buffer so it can be captured: {text}"
    );
    assert!(
        text.contains("window.__seek") && text.contains("renderer.render(scene, camera)"),
        "three snippet must expose a seekable contract that renders per frame: {text}"
    );
    // Cinematic defaults (PBR env map + soft shadows + tone mapping + eased motion) baked in,
    // so 3D doesn't look flat — all offline and deterministic.
    for token in [
        "PMREMGenerator",
        "ACESFilmicToneMapping",
        "PCFSoftShadowMap",
        "MeshPhysicalMaterial",
        "receiveShadow",
        "easeInOut",
    ] {
        assert!(
            text.contains(token),
            "three snippet must bake in cinematic default `{token}`: {text}"
        );
    }
    // Easing is seekable (a function of t), and the guidance explicitly forbids the
    // clock-delta form that would desync the frame-by-frame export.
    assert!(
        text.contains("NEVER \nclock.getDelta()") || text.contains("NEVER clock.getDelta()"),
        "three snippet must warn against clock-delta easing: {text}"
    );
    let scene_dir = mem.store_dir().unwrap().join("canvas/scene");
    assert!(
        std::fs::metadata(scene_dir.join("three.module.min.js"))
            .unwrap()
            .len()
            > 1000
    );
    // The global/classic build is vendored too, and the snippet loads it with a plain
    // <script> + global THREE — so non-module AI code works and there's no CORS/importmap to
    // fail in the sandboxed preview (the bug that produced "THREE is not defined").
    let global = std::fs::read_to_string(scene_dir.join("three.min.js")).unwrap();
    assert!(
        global.contains("window.THREE") && global.len() > 1000,
        "global three build must define window.THREE"
    );
    assert!(
        text.contains("./three.min.js"),
        "snippet must load the global build with a classic script: {text}"
    );
    assert!(
        !text.contains("import * as THREE"),
        "snippet must use the global THREE, not an ES-module import: {text}"
    );
}

#[test]
fn scaffold_engine_babylon_is_a_seekable_engine_for_scene_game_and_movie() {
    let (_dir, mem) = store();
    let res = call(
        &mem,
        true,
        "tools/call",
        json!({
            "name": "concierge.scaffold_engine",
            "arguments": { "engine": "babylon", "site": "world" }
        }),
    );
    assert_eq!(res["result"]["isError"], false);
    let text = res["result"]["content"][0]["text"].as_str().unwrap();
    // The engine substrate + the SEEKABLE, deterministic movie contract + cinematic defaults.
    for token in [
        "BABYLON.Engine",
        "preserveDrawingBuffer",
        "AnimationGroup",
        "goToFrame",
        "window.__seek",
        "TONEMAPPING_ACES",
        "ShadowGenerator",
        "createDefaultEnvironment",
    ] {
        assert!(
            text.contains(token),
            "babylon snippet must include `{token}`: {text}"
        );
    }
    // Engine + the video exporter are staged so a scene is a movie out of the box.
    let dir = mem.store_dir().unwrap().join("canvas/world");
    assert!(
        std::fs::metadata(dir.join("babylon.js")).unwrap().len() > 1_000_000,
        "the full Babylon engine must be vendored"
    );
    assert!(dir.join("webm-muxer.js").is_file() && dir.join("capture.js").is_file());
    // A plain 'babylon' scene is NOT a game — no character controller unless asked.
    assert!(!dir.join("CharacterController.js").is_file());

    // The 'game' variant adds the drop-in character controller.
    let game = call(
        &mem,
        true,
        "tools/call",
        json!({
            "name": "concierge.scaffold_engine",
            "arguments": { "engine": "game", "site": "platformer" }
        }),
    );
    assert_eq!(game["result"]["isError"], false);
    let gdir = mem.store_dir().unwrap().join("canvas/platformer");
    assert!(
        std::fs::metadata(gdir.join("CharacterController.js"))
            .unwrap()
            .len()
            > 1000,
        "the 'game' scaffold must stage the CharacterController"
    );
    assert!(game["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("CharacterController"));
}

#[test]
fn scaffold_engine_babylon_addons_gltf_and_physics() {
    let (_dir, mem) = store();
    // glTF import: the loaders bundle + a SceneLoader snippet (vendor-the-asset guidance).
    let gltf = call(
        &mem,
        true,
        "tools/call",
        json!({
            "name": "concierge.scaffold_engine",
            "arguments": { "engine": "gltf", "site": "world" }
        }),
    );
    assert_eq!(gltf["result"]["isError"], false);
    let gtext = gltf["result"]["content"][0]["text"].as_str().unwrap();
    assert!(gtext.contains("SceneLoader.ImportMeshAsync") && gtext.contains("VENDORED"));
    assert!(
        std::fs::metadata(
            mem.store_dir()
                .unwrap()
                .join("canvas/world/babylonjs.loaders.min.js")
        )
        .unwrap()
        .len()
            > 1000
    );

    // Physics: ammo.js + an impostor snippet, explicitly games-only (not seek-deterministic).
    let phys = call(
        &mem,
        true,
        "tools/call",
        json!({
            "name": "concierge.scaffold_engine",
            "arguments": { "engine": "physics", "site": "world" }
        }),
    );
    assert_eq!(phys["result"]["isError"], false);
    let ptext = phys["result"]["content"][0]["text"].as_str().unwrap();
    assert!(ptext.contains("AmmoJSPlugin") && ptext.contains("NOT seek-deterministic"));
    assert!(
        std::fs::metadata(mem.store_dir().unwrap().join("canvas/world/ammo.js"))
            .unwrap()
            .len()
            > 1_000_000
    );
}

#[test]
fn scaffold_engine_aframe_bundles_declarative_world_engine() {
    let (_dir, mem) = store();
    let res = call(
        &mem,
        true,
        "tools/call",
        json!({
            "name": "concierge.scaffold_engine",
            "arguments": { "engine": "aframe", "site": "world" }
        }),
    );
    assert_eq!(res["result"]["isError"], false);
    let text = res["result"]["content"][0]["text"].as_str().unwrap();
    for token in [
        "A-Frame",
        "aframe.min.js",
        "aframe-environment-component.min.js",
        "<a-scene>",
        "environment=\"preset: forest; shadow: true\"",
        "design_guide(topic='art_direction')",
    ] {
        assert!(
            text.contains(token),
            "aframe scaffold should include `{token}` in the usage guidance: {text}"
        );
    }
    // Guard the two failure modes that render A-Frame BLANK: loading the script after
    // <a-scene> (must be in <head>), and a display:none parent (0x0 renderer). The snippet
    // must steer the model away from both.
    assert!(
        text.contains("<head>") && text.contains("BEFORE any <a-scene>"),
        "aframe snippet must require loading A-Frame in <head> before <a-scene>: {text}"
    );
    assert!(
        text.contains("display:none"),
        "aframe snippet must warn against a display:none scene container: {text}"
    );

    let folder = mem.store_dir().unwrap().join("canvas/world");
    assert!(
        std::fs::metadata(folder.join("aframe.min.js"))
            .unwrap()
            .len()
            > 1000
    );
    assert!(
        std::fs::metadata(folder.join("aframe-environment-component.min.js"))
            .unwrap()
            .len()
            > 1000
    );
    // STAGING ONLY — nothing published.
    assert!(mem.publish_receipts().unwrap().is_empty());
}

#[test]
fn scaffold_engine_unknown_engine_lists_aframe() {
    let (_dir, mem) = store();
    let res = call(
        &mem,
        true,
        "tools/call",
        json!({
            "name": "concierge.scaffold_engine",
            "arguments": { "engine": "unity", "site": "world" }
        }),
    );
    assert_eq!(res["result"]["isError"], true);
    let text = res["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("'aframe'") && text.contains("'three'") && text.contains("'phaser'"),
        "unknown-engine error should list supported renderers: {text}"
    );
}

fn tool_json(mem: &MemCli, write: bool, name: &str, arguments: Value) -> (bool, Value) {
    let reply = call(
        mem,
        write,
        "tools/call",
        json!({ "name": name, "arguments": arguments }),
    );
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let failed = reply["result"]["isError"] == true;
    (
        failed,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    )
}

#[test]
fn message_tools_have_names_every_harness_can_load() {
    let (_dir, mem) = store();
    let listed = dispatch(&mem, true, "tools/list", None, &json!(1));
    let names = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .filter(|name| name.contains("msg_"))
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "concierge_msg_digest",
            "concierge_msg_inbox",
            "concierge_msg_thread",
            "concierge_msg_send"
        ]
    );
    // The strictest rule met so far (Antigravity): ^[a-zA-Z0-9_-]{1,64}$.
    for name in &names {
        assert!(
            name.len() <= 64
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        );
    }
    let read_only = dispatch(&mem, false, "tools/list", None, &json!(1));
    let listed_read_only = read_only["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect::<Vec<_>>();
    assert!(
        listed_read_only.contains(&"concierge_msg_inbox")
            && !listed_read_only.contains(&"concierge_msg_send")
    );
}

#[test]
fn agents_send_read_and_acknowledge_through_the_tools() {
    let (_dir, mem) = store();
    let room = "coord/test-project";
    let (failed, first) = tool_json(
        &mem,
        true,
        "concierge_msg_send",
        json!({
            "room": room, "from": "builder-1", "to": ["auditor-1"], "type": "handoff", "body": "TEST: one",
        }),
    );
    assert!(!failed, "{first}");
    assert_eq!(
        (first["sent"].as_bool(), first["clock"].as_u64()),
        (Some(true), Some(1))
    );
    let (failed, _) = tool_json(
        &mem,
        true,
        "concierge.msg_send",
        json!({
            "room": room, "from": "auditor-1", "to": ["owner"], "type": "ready-for-review",
            "reply_to": first["cid"], "body": "TEST: two",
        }),
    );
    assert!(!failed, "the dotted spelling is accepted");

    let (_, thread) = tool_json(&mem, false, "concierge_msg_thread", json!({ "room": room }));
    let messages = thread["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1]["reply_to"], first["cid"]);
    assert_eq!(
        (
            messages[0]["needs_owner"].as_bool(),
            messages[1]["needs_owner"].as_bool()
        ),
        (Some(false), Some(true))
    );
    let (_, later) = tool_json(
        &mem,
        false,
        "concierge_msg_thread",
        json!({ "room": room, "after": 1 }),
    );
    assert_eq!(later["messages"].as_array().unwrap().len(), 1);

    let (_, inbox) = tool_json(
        &mem,
        false,
        "concierge_msg_inbox",
        json!({ "room": room, "agent": "auditor-1" }),
    );
    assert_eq!(
        (
            inbox["read_through"].as_u64(),
            inbox["unread"].as_array().unwrap().len()
        ),
        (Some(0), 1)
    );
    let handled = inbox["unread"][0]["cid"].as_str().unwrap().to_string();
    let (failed, why) = tool_json(
        &mem,
        false,
        "concierge_msg_inbox",
        json!({ "room": room, "agent": "auditor-1", "ack": handled }),
    );
    assert!(
        failed && why.as_str().unwrap().contains("read-only"),
        "an ack is a write"
    );
    // A clock, or a message that is not in this room, marks nothing read.
    for stale in [json!(1), json!("bafy-not-in-this-room")] {
        let (failed, why) = tool_json(
            &mem,
            true,
            "concierge_msg_inbox",
            json!({ "room": room, "agent": "auditor-1", "ack": stale }),
        );
        assert!(failed, "{why}");
    }
    let (_, still) = tool_json(
        &mem,
        false,
        "concierge_msg_inbox",
        json!({ "room": room, "agent": "auditor-1" }),
    );
    assert_eq!(still["read_through"].as_u64(), Some(0));
    let (_, acked) = tool_json(
        &mem,
        true,
        "concierge_msg_inbox",
        json!({ "room": room, "agent": "auditor-1", "ack": handled }),
    );
    assert_eq!(
        (
            acked["read_through"].as_u64(),
            acked["unread"].as_array().unwrap().len()
        ),
        (Some(1), 0)
    );
    let (_, owners) = tool_json(
        &mem,
        false,
        "concierge_msg_inbox",
        json!({ "room": room, "agent": "owner" }),
    );
    assert_eq!(owners["unread"][0]["type"], "ready-for-review");
}

#[test]
fn message_tools_refuse_what_breaks_the_rules_and_say_why() {
    let (_dir, mem) = store();
    let ok = json!({ "room": "coord/test-project", "from": "builder-1", "to": ["*"], "type": "note", "body": "TEST" });
    let (failed, why) = tool_json(&mem, false, "concierge_msg_send", ok.clone());
    assert!(failed && why.as_str().unwrap().contains("read-only"));
    let broken: [(&str, Value, &str); 9] = [
        ("room", json!("dm/friend"), "coord/<project>"),
        ("from", json!("owner"), "`from`"),
        ("to", json!("auditor-1"), "'to'"),
        ("type", json!("approval"), "only the owner approves"),
        ("reply_to", json!("bafy-nothing"), "`reply_to`"),
        ("reply_to", json!(7), "'reply_to' must be text"),
        (
            "reply_to",
            json!(["bafy-nothing"]),
            "'reply_to' must be text",
        ),
        ("reply_to", json!(true), "'reply_to' must be text"),
        ("body", json!(""), "`body`"),
    ];
    for (key, value, named) in broken {
        let mut arguments = ok.clone();
        arguments[key] = value;
        let (failed, why) = tool_json(&mem, true, "concierge_msg_send", arguments);
        assert!(
            failed && why.as_str().unwrap().contains(named),
            "{key}: {why}"
        );
    }
    let (_, thread) = tool_json(
        &mem,
        false,
        "concierge_msg_thread",
        json!({ "room": "coord/test-project" }),
    );
    assert_eq!(
        thread["messages"].as_array().unwrap().len(),
        0,
        "nothing refused was stored"
    );
    let (failed, _) = tool_json(
        &mem,
        false,
        "concierge_msg_thread",
        json!({ "room": "coord/test-project", "after": -1 }),
    );
    assert!(failed);
}

// ── Separate processes ──────────────────────────────────────────────────
// Each agent's harness starts its own server process on the one store. These
// tests start real separate processes (this test program, run again as a helper)
// that post at the same moment, then a fresh process reopens the store and reads.

const HELPER: &str = "tests::coordination_process_helper";
const HELPER_ROOM: &str = "coord/test-processes";

/// Not a check by itself: the work one helper process does, chosen by its
/// environment. Run with nothing set, it does nothing.
#[test]
fn coordination_process_helper() {
    let Ok(dir) = std::env::var("CONCIERGE_TEST_COORD_DIR") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    let mem = MemCli::new(&dir);
    if let Ok(expected) = std::env::var("CONCIERGE_TEST_COORD_EXPECT") {
        let expected: u64 = expected.parse().unwrap();
        let (failed, thread) = tool_json(
            &mem,
            false,
            "concierge_msg_thread",
            json!({ "room": HELPER_ROOM }),
        );
        assert!(!failed, "{thread}");
        let clocks = thread["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["clock"].as_u64().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            clocks,
            (1..=expected).collect::<Vec<_>>(),
            "one unbroken chain holding every message"
        );
        return;
    }
    let who = std::env::var("CONCIERGE_TEST_COORD_WHO").unwrap();
    let count: usize = std::env::var("CONCIERGE_TEST_COORD_COUNT")
        .unwrap()
        .parse()
        .unwrap();
    // Every writer waits for the same signal, so they post together.
    while !dir.join("go").exists() {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    for n in 0..count {
        let (failed, sent) = tool_json(
            &mem,
            true,
            "concierge_msg_send",
            json!({
                "room": HELPER_ROOM, "from": who, "to": ["*"], "type": "note", "body": format!("TEST {who} {n}"),
            }),
        );
        assert!(!failed, "{sent}");
    }
}

fn helper(dir: &std::path::Path, backend: &str, env: &[(&str, String)]) -> std::process::Child {
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", HELPER, "--nocapture"])
        .env("CONCIERGE_TEST_COORD_DIR", dir)
        .env("CONCIERGE_INDEX", backend)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    for (name, value) in env {
        command.env(name, value);
    }
    command.spawn().unwrap()
}

fn finished(child: std::process::Child, what: &str) {
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{what} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn separate_processes_keep_one_chain(backend: &str) {
    const WRITERS: usize = 5;
    const EACH: usize = 6;
    let dir = tempfile::tempdir().unwrap();
    // One message first, alone, so the store and its identity exist before the rush.
    std::fs::write(dir.path().join("go"), b"").unwrap();
    let writer = |who: String, count: usize| {
        helper(
            dir.path(),
            backend,
            &[
                ("CONCIERGE_TEST_COORD_WHO", who),
                ("CONCIERGE_TEST_COORD_COUNT", count.to_string()),
            ],
        )
    };
    finished(writer("starter".to_string(), 1), "the first writer");
    std::fs::remove_file(dir.path().join("go")).unwrap();
    let writers = (0..WRITERS)
        .map(|w| writer(format!("agent-{w}"), EACH))
        .collect::<Vec<_>>();
    std::thread::sleep(std::time::Duration::from_millis(300));
    std::fs::write(dir.path().join("go"), b"").unwrap();
    for child in writers {
        finished(child, "a writer");
    }
    // A fresh process reopens the store and must find every message on one chain.
    let total = (WRITERS * EACH + 1).to_string();
    finished(
        helper(
            dir.path(),
            backend,
            &[("CONCIERGE_TEST_COORD_EXPECT", total)],
        ),
        "the reader",
    );
}

#[test]
fn separate_processes_posting_together_keep_one_chain_on_the_json_index() {
    separate_processes_keep_one_chain("json");
}

#[test]
fn separate_processes_posting_together_keep_one_chain_on_the_sqlite_index() {
    separate_processes_keep_one_chain("sqlite");
}

mod mail_notices {
    use super::*;
    use concierge_core::coordination::PAYLOAD_VERSION;

    const ROOM: &str = "coord/test-project";
    const SECRET: &str = "TEST the body must not be in a notice";

    fn send(mem: &MemCli, room: &str, to: &str) {
        let message = AgentMessage {
            v: PAYLOAD_VERSION,
            from: "builder-1".to_string(),
            to: vec![to.to_string()],
            kind: "handoff".to_string(),
            reply_to: None,
            body: SECRET.to_string(),
        };
        mem.coord_send(room, &message).unwrap();
    }

    fn notices(room: &str) -> MailNotices {
        MailNotices::read("auditor-1", room, false)
            .unwrap()
            .unwrap()
    }

    fn request(tool: &str, arguments: Value) -> String {
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": tool, "arguments": arguments } })
        .to_string()
            + "\n"
    }

    fn thread() -> String {
        request("concierge_msg_thread", json!({ "room": ROOM }))
    }

    /// The text blocks of each answer the server wrote for `input`.
    fn answers(mem: &MemCli, notices: Option<&MailNotices>, input: &str) -> Vec<Vec<String>> {
        let mut out = Vec::new();
        serve(mem, false, notices, input.as_bytes(), &mut out).unwrap();
        let block = |b: &Value| b["text"].as_str().unwrap_or_default().to_string();
        String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .map(|answer| match answer["result"]["content"].as_array() {
                Some(blocks) => blocks.iter().map(block).collect(),
                None => Vec::new(),
            })
            .collect()
    }

    struct Broken;
    impl Write for Broken {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("the reader is gone"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_label_must_be_named_and_usable() {
        assert_eq!(MailNotices::read("", ROOM, false), Ok(None));
        assert_eq!(MailNotices::read(" auditor-1 ", "", true), Ok(None));
        assert!(MailNotices::read("Not A Label", "", false).is_err());
        assert!(MailNotices::read("auditor-1", "not-a-room", false).is_err());
        assert!(MailNotices::read("auditor-1", "", false).unwrap().is_some());
    }

    #[test]
    fn a_tool_answer_says_new_mail_once_and_never_its_text() {
        let (_dir, mem) = store();
        send(&mem, ROOM, "auditor-1");
        let said = answers(&mem, Some(&notices("")), &(thread() + &thread()));
        assert_eq!((said[0].len(), said[1].len()), (2, 1));
        assert_eq!(
            said[0][1].lines().next().unwrap(),
            "Concierge mail for auditor-1: 1 unread in coord/test-project, from builder-1 (newest #1)."
        );
        assert!(!said[0][1].contains(SECRET));
        // Nothing was marked read by telling.
        let (position, unread) = mem.coord_inbox(ROOM, "auditor-1", None).unwrap();
        assert_eq!((position, unread.len()), (0, 1));

        send(&mem, ROOM, "auditor-1");
        let again = answers(&mem, Some(&notices("")), &thread());
        assert!(again[0][1].starts_with("Concierge mail for auditor-1: 2 unread"));
    }

    #[test]
    fn nothing_is_added_without_a_label_for_others_mail_or_outside_tool_calls() {
        let (_dir, mem) = store();
        send(&mem, ROOM, "artist-1");
        assert_eq!(answers(&mem, Some(&notices("")), &thread())[0].len(), 1);
        send(&mem, ROOM, "auditor-1");
        assert_eq!(answers(&mem, None, &thread())[0].len(), 1);

        let listing = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }).to_string();
        let unknown = request("concierge_no_such_tool", json!({}));
        let input = format!("{listing}\n{unknown}");
        let quiet = answers(&mem, Some(&notices("")), &input);
        assert_eq!(quiet, vec![Vec::<String>::new(), Vec::new()]);
        // Neither of those counted as telling.
        assert_eq!(answers(&mem, Some(&notices("")), &thread())[0].len(), 2);
    }

    #[test]
    fn the_inbox_answer_carries_no_notice_and_one_room_can_be_chosen() {
        let (_dir, mem) = store();
        send(&mem, ROOM, "auditor-1");
        send(&mem, "coord/other-project", "auditor-1");
        let inbox = request(
            "concierge_msg_inbox",
            json!({ "room": ROOM, "agent": "auditor-1" }),
        );
        assert_eq!(answers(&mem, Some(&notices("")), &inbox)[0].len(), 1);

        let one = answers(&mem, Some(&notices(ROOM)), &thread());
        assert!(one[0][1].contains(ROOM) && !one[0][1].contains("coord/other-project"));
        let all = answers(&mem, Some(&notices("")), &thread());
        assert!(all[0][1].contains("coord/other-project") && !all[0][1].contains(ROOM));
    }

    #[test]
    fn a_notice_on_an_answer_that_could_not_be_written_is_given_again() {
        let (_dir, mem) = store();
        send(&mem, ROOM, "auditor-1");
        let lost = serve(
            &mem,
            false,
            Some(&notices("")),
            thread().as_bytes(),
            &mut Broken,
        );
        assert!(lost.is_err());
        assert_eq!(answers(&mem, Some(&notices("")), &thread())[0].len(), 2);
    }
}

/// CK264-R2: the strict form of `concierge.bind`, through the tool itself.
#[test]
fn a_strict_bind_refuses_by_fixed_words_and_never_falls_back_to_a_plain_bind() {
    let (_dir, mem) = store();
    let tool = |name: &str, arguments: Value| {
        let answer = call(
            &mem,
            true,
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        );
        let text = answer["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        (answer["result"]["isError"] == true, text)
    };
    let put = |text: &str| {
        tool(
            "concierge.put_blob",
            json!({ "text": text, "media_type": "text/plain" }),
        )
        .1
    };
    let (first, second) = (put("TEST first"), put("TEST second"));

    // The listed tool tells a caller that the strict form exists.
    let listed = dispatch(&mem, true, "tools/list", None, &json!(1));
    let bind = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "concierge.bind")
        .unwrap();
    assert!(bind["inputSchema"]["properties"]["expect"].is_object());

    let (failed, said) = tool(
        "concierge.bind",
        json!({ "name": "TEST/n", "cid": first, "expect": second }),
    );
    assert!(failed && said.contains("bind-conflict: "), "{said}");
    let (failed, _) = tool(
        "concierge.bind",
        json!({ "name": "TEST/n", "cid": first, "expect": "absent" }),
    );
    assert!(!failed);
    let (failed, said) = tool(
        "concierge.bind",
        json!({ "name": "TEST/n", "cid": second, "expect": "absent" }),
    );
    assert!(failed && said.contains("bind-conflict: "), "{said}");

    // An `expect` that cannot be used is refused; the name stays as it was.
    for bad in [
        json!(""),
        json!("  "),
        json!(7),
        json!(null),
        json!(true),
        json!("not-a-cid"),
        json!(["absent"]),
    ] {
        let (failed, said) = tool(
            "concierge.bind",
            json!({ "name": "TEST/n", "cid": second, "expect": bad }),
        );
        assert!(failed, "{bad}: {said}");
        assert_eq!(
            tool("concierge.resolve", json!({ "name": "TEST/n" }))
                .1
                .trim(),
            first,
            "{bad}"
        );
    }

    // A record the clean-up removed between its write and its bind.
    let third = put("TEST third");
    mem.gc(&concierge_core::GcPolicy {
        keep_checkpoints: Some(0),
        sweep_fresh: true,
    })
    .unwrap();
    let (failed, said) = tool(
        "concierge.bind",
        json!({ "name": "TEST/n", "cid": third, "expect": first }),
    );
    assert!(failed && said.contains("record-missing: "), "{said}");
    assert_eq!(put("TEST third"), third);
    let (failed, said) = tool(
        "concierge.bind",
        json!({ "name": "TEST/n", "cid": third, "expect": first }),
    );
    assert!(!failed, "{said}");
    assert_eq!(
        tool("concierge.resolve", json!({ "name": "TEST/n" }))
            .1
            .trim(),
        third
    );

    // Without `expect` the bind is the plain one, as before.
    let (failed, _) = tool(
        "concierge.bind",
        json!({ "name": "TEST/plain", "cid": first }),
    );
    assert!(!failed);
}

#[test]
fn compress_and_msg_digest_are_listed_read_only_and_route_through_resident_desk() {
    let (dir, mem) = store();
    let listed = dispatch(&mem, false, "tools/list", None, &json!(1));
    let names = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect::<Vec<_>>();
    assert!(names.contains(&"concierge.compress"));
    assert!(names.contains(&"concierge_msg_digest"));

    let rdir = dir.path().join(".concierge").join("residents");
    std::fs::create_dir_all(&rdir).unwrap();
    std::fs::write(
        rdir.join("auditor.json"),
        r#"{"name":"auditor","state":"idle"}"#,
    )
    .unwrap();

    let shot_path = dir.path().join("screen.png");
    std::fs::write(&shot_path, b"\x89PNG\r\n\x1a\nfake").unwrap();

    let rdir_clone = rdir.clone();
    let seen_images = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Vec<String>>::new()));
    let seen_clone = seen_images.clone();
    let responder = std::thread::spawn(move || {
        let agent = rdir_clone.join("auditor.agent");
        let result = rdir_clone.join("auditor.agentresult");
        let mut handled = 0usize;
        for _ in 0..160 {
            if let Ok(raw) = std::fs::read_to_string(&agent) {
                let _ = std::fs::remove_file(&agent);
                if let Ok(req) = serde_json::from_str::<Value>(&raw) {
                    let id = req["id"].as_str().unwrap().to_string();
                    let imgs: Vec<String> = req
                        .get("images")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(|x| x.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    seen_clone.lock().unwrap().push(imgs);
                    let reply = json!({
                        "id": id,
                        "ok": true,
                        "model": "gemma4:e4b-mlx",
                        "output": "Compact structured UI summary."
                    });
                    std::fs::write(&result, reply.to_string()).unwrap();
                    handled += 1;
                    if handled >= 2 {
                        return;
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    });

    // 1) Inline HTML/DOM compression
    let long_dom = format!(
        "<html><script>bad()</script><body>{}</body></html>",
        "<div>Dashboard status row</div> ".repeat(30)
    );
    let dom_res = call(
        &mem,
        false,
        "tools/call",
        json!({
            "name": "concierge.compress",
            "arguments": { "text": long_dom, "timeout_secs": 5 }
        }),
    );
    assert_eq!(dom_res["result"]["isError"], false, "{dom_res}");
    let dom_json: Value =
        serde_json::from_str(dom_res["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(dom_json["untrusted_data"], true);
    assert_eq!(dom_json["kind"], "dom");
    assert_eq!(dom_json["model"], "gemma4:e4b-mlx");
    assert!(dom_json["est_tokens_saved"].as_u64().unwrap() > 0);

    // 2) Screenshot compression passes base64 image payload
    let shot_res = call(
        &mem,
        false,
        "tools/call",
        json!({
            "name": "concierge.compress",
            "arguments": { "path": shot_path, "kind": "screenshot", "timeout_secs": 5 }
        }),
    );
    assert_eq!(shot_res["result"]["isError"], false, "{shot_res}");
    let shot_json: Value =
        serde_json::from_str(shot_res["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(shot_json["kind"], "screenshot");
    assert!(shot_json["est_tokens_saved"].as_u64().unwrap() > 0);
    responder.join().unwrap();
    let captured = seen_images.lock().unwrap();
    assert!(captured[0].is_empty());
    assert_eq!(captured[1].len(), 1);
    assert!(captured[1][0].starts_with("iVBORw0K"));
}

#[test]
fn msg_digest_fails_open_without_resident_and_uses_clerk_when_online() {
    let (dir, mem) = store();
    for i in 1..=2 {
        let sent = call(
            &mem,
            true,
            "tools/call",
            json!({
                "name": "concierge_msg_send",
                "arguments": {
                    "room": "coord/test",
                    "from": "chad",
                    "to": ["codex"],
                    "type": "handoff",
                    "body": format!("Message {i}: detailed engineering report {}", "x".repeat(200))
                }
            }),
        );
        assert_eq!(sent["result"]["isError"], false);
    }

    // Resident offline -> metadata-only headers (nothing acked)
    let fallback = call(
        &mem,
        false,
        "tools/call",
        json!({
            "name": "concierge_msg_digest",
            "arguments": { "room": "coord/test", "agent": "codex", "timeout_secs": 5 }
        }),
    );
    assert_eq!(fallback["result"]["isError"], false);
    let fb_json: Value =
        serde_json::from_str(fallback["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(fb_json["source"], "metadata_fallback");
    assert_eq!(fb_json["count"], 2);
    assert_eq!(fb_json["untrusted_data"], true);

    // Resident online -> concise digest items
    let rdir = dir.path().join(".concierge").join("residents");
    std::fs::create_dir_all(&rdir).unwrap();
    std::fs::write(
        rdir.join("clerk.json"),
        r#"{"name":"clerk","state":"idle"}"#,
    )
    .unwrap();
    let rdir_clone = rdir.clone();
    let responder = std::thread::spawn(move || {
        let agent = rdir_clone.join("clerk.agent");
        let result = rdir_clone.join("clerk.agentresult");
        for _ in 0..100 {
            if let Ok(raw) = std::fs::read_to_string(&agent) {
                let _ = std::fs::remove_file(&agent);
                if let Ok(req) = serde_json::from_str::<Value>(&raw) {
                    let id = req["id"].as_str().unwrap();
                    let out = json!({
                        "items": [
                            {"clock": 1, "from": "chad", "type": "handoff", "cid": "c1", "ask": "Read report 1"},
                            {"clock": 2, "from": "chad", "type": "handoff", "cid": "c2", "ask": "Read report 2"}
                        ]
                    })
                    .to_string();
                    let reply = json!({
                        "id": id,
                        "ok": true,
                        "model": "gemma4:e4b-mlx",
                        "output": out
                    });
                    std::fs::write(&result, reply.to_string()).unwrap();
                    return;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    });

    let dig = call(
        &mem,
        false,
        "tools/call",
        json!({
            "name": "concierge_msg_digest",
            "arguments": { "room": "coord/test", "agent": "codex", "timeout_secs": 5 }
        }),
    );
    responder.join().unwrap();
    assert_eq!(dig["result"]["isError"], false, "{dig}");
    let dig_json: Value =
        serde_json::from_str(dig["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(dig_json["source"], "resident");
    assert_eq!(dig_json["model"], "gemma4:e4b-mlx");
    assert_eq!(dig_json["items"].as_array().unwrap().len(), 2);

    // Still read-only: unread count in inbox remains 2
    let inbox = call(
        &mem,
        false,
        "tools/call",
        json!({
            "name": "concierge_msg_inbox",
            "arguments": { "room": "coord/test", "agent": "codex" }
        }),
    );
    let in_json: Value =
        serde_json::from_str(inbox["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(in_json["unread"].as_array().unwrap().len(), 2);
}
