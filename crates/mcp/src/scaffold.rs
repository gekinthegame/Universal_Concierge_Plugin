//! Bundled engines and `concierge.scaffold_engine`, which copies one into a site.

use super::*;

// Proven renderers, vendored so published media stays self-contained/offline (MIT).
pub(super) const ENGINE_THREE: &[u8] = include_bytes!("engines/three.module.min.js");
// Global/classic build (generated from the ESM module): a normal <script> sets window.THREE, so
// non-module AI code works and there is no CORS/importmap to fail in the sandboxed preview iframe.
pub(super) const ENGINE_THREE_GLOBAL: &[u8] = include_bytes!("engines/three.min.js");
pub(super) const ENGINE_PHASER: &[u8] = include_bytes!("engines/phaser.min.js");
// Babylon.js (Apache-2.0) — the medium ENGINE: scene graph + PBR + a seekable animation timeline, so
// one substrate serves 3D scenes, games (interactive), AND movies (the same timeline recorded by our
// frame-by-frame capture). Official prebuilt UMD (global window.BABYLON) — classic <script>, no CORS.
pub(super) const ENGINE_BABYLON: &[u8] = include_bytes!("engines/babylon.js");
// 3rd/1st-person character controller (Apache-2.0) — animated movement (idle/walk/run/jump/strafe),
// no physics engine needed. Drop-in for games; depends on the BABYLON global.
pub(super) const ENGINE_CHARACTER_CONTROLLER: &[u8] =
    include_bytes!("engines/CharacterController.js");
// Babylon loaders (Apache-2.0) — import real .glb/.gltf models (rigged characters, scenery). A
// classic <script> after babylon.js registers the glTF loader on BABYLON.SceneLoader.
pub(super) const ENGINE_BABYLON_LOADERS: &[u8] = include_bytes!("engines/babylonjs.loaders.min.js");
// ammo.js (zlib) — Bullet physics for GAMES (rigid bodies, gravity, collisions). NOT seek-
// deterministic, so never for movies. ~1.8 MB; an opt-in add-on, not bundled into every scene.
pub(super) const ENGINE_AMMO: &[u8] = include_bytes!("engines/ammo.js");
pub(super) const ENGINE_AFRAME: &[u8] = include_bytes!("engines/aframe.min.js");
pub(super) const ENGINE_AFRAME_ENV: &[u8] =
    include_bytes!("engines/aframe-environment-component.min.js");
// The motion/animation skill bundles two libs together. GSAP © GreenSock (no-charge
// license); Lottie © Airbnb (MIT).
pub(super) const ENGINE_GSAP: &[u8] = include_bytes!("engines/gsap.min.js");
pub(super) const ENGINE_LOTTIE: &[u8] = include_bytes!("engines/lottie.min.js");
// webm-muxer (© Vanilla, MIT) — turns WebCodecs frames into a real .webm in the browser.
pub(super) const ENGINE_WEBM_MUXER: &[u8] = include_bytes!("engines/webm-muxer.js");
pub(super) const AFRAME_SNIPPET: &str = r##"A-Frame is declarative (HTML). TWO MUST-DOs or the scene renders BLANK:
1) Load A-Frame in <head>, BEFORE any <a-scene>. It must DEFINE the custom elements before the
   browser parses them — a <script> at the bottom of <body> loads too late and <a-scene> stays inert.
2) NEVER put <a-scene> (or any ancestor) under display:none. A-Frame sizes its WebGL canvas when the
   scene loads; a hidden 0x0 parent renders nothing and STAYS 0x0 even after you show it. For a
   "click to start" screen, OVERLAY the start UI over the always-visible scene and remove it on click
   (below) — or hide with visibility:hidden / opacity:0 (these keep the element's size). If you truly
   must toggle display, call sceneEl.resize() right after showing.

<!doctype html>
<html>
<head>
  <script src="./aframe.min.js"></script>
  <script src="./aframe-environment-component.min.js"></script>
</head>
<body style="margin:0">
  <a-scene>
    <!-- 1 line = a full 3D world (forest, volcano, egypt, contact, dream, ... ) -->
    <a-entity environment="preset: forest; shadow: true"></a-entity>
    <a-entity id="player" position="0 1.6 4"><a-camera></a-camera></a-entity>
    <!-- High-level assets: AI writes <a-entity> tags better than JS code -->
    <a-box position="-1 0.5 -3" rotation="0 45 0" color="#4CC3D9" shadow></a-box>
    <a-sphere position="0 1.25 -5" radius="1.25" color="#EF2D5E" shadow></a-sphere>
    <a-cylinder position="1 0.75 -3" radius="0.5" height="1.5" color="#FFC65D" shadow></a-cylinder>
  </a-scene>

  <!-- Start screen done RIGHT: an overlay removed on click — the scene stays mounted + sized. -->
  <div id="start" style="position:fixed;inset:0;display:flex;align-items:center;justify-content:center;background:#0a0b1a;color:#fff;z-index:10">
    <button onclick="document.getElementById('start').remove()">ENGAGE</button>
  </div>
</body>
</html>"##;
pub(super) const BABYLON_SNIPPET: &str = r#"A medium 3D ENGINE. One scene = a SCENE, a GAME (interactive), or a MOVIE (the same timeline recorded). For VIDEO it must be DETERMINISTIC: window.__seek(t) draws the IDENTICAL frame every time — animate with a PAUSED AnimationGroup driven by goToFrame, NEVER a real-time clock or live physics. Load Babylon with a plain <script> (global BABYLON). index.html:
<canvas id="stage" width="1280" height="720" style="width:100vw;height:100vh;display:block"></canvas>
<script src="./babylon.js"></script>
<script src="./webm-muxer.js"></script>
<script src="./capture.js"></script>   <!-- the deterministic video exporter, written for you -->
<script>
  const canvas = document.getElementById('stage');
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

  // Studio lighting: hemispheric ambient (sky/ground tint) + a key directional with SOFT shadows.
  const hemi = new BABYLON.HemisphericLight('hemi', new BABYLON.Vector3(0,1,0), scene);
  hemi.intensity = 0.55; hemi.diffuse = new BABYLON.Color3(0.55,0.6,0.78); hemi.groundColor = new BABYLON.Color3(0.08,0.09,0.16);
  const key = new BABYLON.DirectionalLight('key', new BABYLON.Vector3(-1,-2,-1.2), scene);
  key.position = new BABYLON.Vector3(8,12,8); key.intensity = 2.2;
  const shadow = new BABYLON.ShadowGenerator(2048, key); shadow.useBlurExponentialShadowMap = true; shadow.blurKernel = 32;

  // Ground catches the shadow (without a receiver, shadows do nothing).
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

  // GAME instead? Skip __seek; put input + logic in runRenderLoop. For a walk/run/jump character,
  //      call concierge.scaffold_engine(engine='game') to add the CharacterController.
</script>"#;
pub(super) const GLTF_SNIPPET: &str = r#"Import real 3D models (.glb/.gltf) — rigged characters, scenery, props. Drop the model file INTO this project folder (assets must be VENDORED — no CDN/runtime fetch, since you publish to public IPFS; Poly Haven is CC0, check the license of anything else). Load AFTER babylon.js:
<script src="./babylonjs.loaders.min.js"></script>
Then in the scene:
  const result = await BABYLON.SceneLoader.ImportMeshAsync('', './', 'character.glb', scene);
  result.meshes.forEach(m => { m.receiveShadows = true; });   // shadow.addShadowCaster(result.meshes[0]) to cast
  // result.animationGroups holds the model's clips. For a MOVIE, keep one PAUSED and drive it with
  // window.__seek (goToFrame) — deterministic. For a playable character, attach the bundled
  // CharacterController to the rigged mesh whose animation ranges are named idle/walk/run/jump."#;
pub(super) const PHYSICS_SNIPPET: &str = r#"Add real physics (rigid bodies, gravity, collisions) — for a GAME only. Physics is NOT seek-deterministic, so NEVER use it in a movie (use keyframe AnimationGroups there). Load AFTER babylon.js:
<script src="./ammo.js"></script>
Then, once, before building impostors:
  await Ammo();
  scene.enablePhysics(new BABYLON.Vector3(0, -9.81, 0), new BABYLON.AmmoJSPlugin());
  ground.physicsImpostor = new BABYLON.PhysicsImpostor(ground, BABYLON.PhysicsImpostor.BoxImpostor, { mass: 0, restitution: 0.3 }, scene);
  hero.physicsImpostor   = new BABYLON.PhysicsImpostor(hero,  BABYLON.PhysicsImpostor.SphereImpostor, { mass: 1, restitution: 0.5 }, scene);
  // Drive input + logic in engine.runRenderLoop (game mode), NOT the __seek path."#;
pub(super) const MOTION_SNIPPET: &str = r#"Draw to a <canvas> from a SEEKABLE timeline; the Concierge renders every frame to video on Save/Publish (any length, no ffmpeg). index.html:
<canvas id="stage"></canvas>
<script src="./gsap.min.js"></script>
<script src="./lottie.min.js"></script>
<script src="./webm-muxer.js"></script>
<script src="./capture.js"></script>   <!-- deterministic renderer, written for you -->
<script>
  const c = document.getElementById('stage'), ctx = c.getContext('2d');
  const state = { opacity: 0 };
  const tl = gsap.timeline({ paused: true }).to(state, {opacity:1, duration:1});   // extend this; its length = the movie length
  function draw(){ ctx.fillStyle='#0a0b1a'; ctx.fillRect(0,0,c.width,c.height); /* draw using state… */ }
  window.__fps = 30;
  window.__duration = tl.duration();             // seconds — set to 30, 900, 1800… for longer movies
  window.__seek = (t) => { tl.time(Math.min(t, tl.duration())); draw(); };   // MUST be deterministic (no random/clock)
  // Lottie to canvas: const a = lottie.loadAnimation({container:c, renderer:'canvas'}); window.__seek = t => { a.goToAndStop(t*1000, false); };
</script>"#;
// The deterministic renderer — identical to the GUI's Movie scaffold so AI-built motion
// projects also render full-length video on Save/Publish.
pub(super) const MOTION_CAPTURE: &str = r#"// Concierge deterministic STREAMING renderer. On Save/Publish the Studio asks this frame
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

/// Drop a vendored, self-contained renderer into a site folder.
pub(super) fn tool_scaffold_engine(mem: &MemCli, args: &Value) -> Result<String, String> {
    let engine = arg(args, "engine")?.to_lowercase();
    let site_owned = resolve_site(args, mem, "site");
    let site = site_owned.as_str();
    let folder = site_dir(mem, site)?;
    let root = canvas_root(mem)?;
    std::fs::create_dir_all(&folder).map_err(|e| format!("create dir: {e}"))?;

    if matches!(
        engine.as_str(),
        "motion" | "animation" | "animate" | "gsap" | "lottie"
    ) {
        return scaffold_motion(&root, &folder, site);
    }
    if matches!(
        engine.as_str(),
        "babylon" | "babylonjs" | "engine" | "game3d" | "scene3d" | "game"
    ) {
        return scaffold_babylon(engine.as_str(), &root, &folder, site);
    }
    if matches!(
        engine.as_str(),
        "gltf" | "glb" | "assets" | "models" | "model"
    ) {
        return scaffold_gltf(&root, &folder, site);
    }
    if matches!(engine.as_str(), "physics" | "ammo" | "ammojs") {
        return scaffold_physics(&root, &folder, site);
    }
    if matches!(engine.as_str(), "aframe" | "vr" | "ar") {
        return scaffold_aframe(&root, &folder, site);
    }
    scaffold_library(engine.as_str(), &root, &folder, site)
}

// Motion/animation skill — bundles GSAP + Lottie (two files). Browser-native video
// export via MediaRecorder, no ffmpeg, no installs.
fn scaffold_motion(
    root: &std::path::Path,
    folder: &std::path::Path,
    site: &str,
) -> Result<String, String> {
    write_canvas_file(
        root,
        folder,
        std::path::Path::new("gsap.min.js"),
        ENGINE_GSAP,
    )
    .map_err(|e| format!("write gsap: {e}"))?;
    write_canvas_file(
        root,
        folder,
        std::path::Path::new("lottie.min.js"),
        ENGINE_LOTTIE,
    )
    .map_err(|e| format!("write lottie: {e}"))?;
    write_canvas_file(
        root,
        folder,
        std::path::Path::new("webm-muxer.js"),
        ENGINE_WEBM_MUXER,
    )
    .map_err(|e| format!("write webm-muxer: {e}"))?;
    write_canvas_file(
        root,
        folder,
        std::path::Path::new("capture.js"),
        MOTION_CAPTURE.as_bytes(),
    )
    .map_err(|e| format!("write capture.js: {e}"))?;
    Ok(format!(
        "Vendored GSAP ({} KB) + Lottie ({} KB) + webm-muxer + capture.js into site '{}' — self-contained (no CDN, works offline + on IPFS).\n\nUse them in index.html:\n{}\n\nFor motion guidance call concierge.design_guide(topic='motion'). The video is AUTOMATIC and FULL-LENGTH: on Save/Publish the Concierge renders every frame (window.__duration × window.__fps) to a real video with WebCodecs — any length, as fast as the machine allows, no Record button, no ffmpeg. Keep the timeline SEEKABLE (no random/clock). For 3D, call concierge.scaffold_engine(engine='babylon') — a real engine (scene graph, PBR, soft shadows, ACES tone mapping) whose paused-AnimationGroup timeline is seekable, so the SAME scene exports video like this 2D path AND runs as a game; concierge.scaffold_engine(engine='three') stays for low-level Three.js. Stage with concierge.write_asset, preview ({}) live, then publish. Nothing has been published.",
        ENGINE_GSAP.len() / 1024,
        ENGINE_LOTTIE.len() / 1024,
        safe_site(site),
        MOTION_SNIPPET,
        folder.display()
    ))
}

fn scaffold_babylon(
    engine: &str,
    root: &std::path::Path,
    folder: &std::path::Path,
    site: &str,
) -> Result<String, String> {
    // The engine + the deterministic video exporter (same capture.js as the motion path), so a
    // Babylon scene is a SCENE, a GAME, or a MOVIE out of the box — self-contained, offline.
    let is_game = matches!(engine, "game" | "game3d");
    write_canvas_file(
        root,
        folder,
        std::path::Path::new("babylon.js"),
        ENGINE_BABYLON,
    )
    .map_err(|e| format!("write babylon: {e}"))?;
    write_canvas_file(
        root,
        folder,
        std::path::Path::new("webm-muxer.js"),
        ENGINE_WEBM_MUXER,
    )
    .map_err(|e| format!("write webm-muxer: {e}"))?;
    write_canvas_file(
        root,
        folder,
        std::path::Path::new("capture.js"),
        MOTION_CAPTURE.as_bytes(),
    )
    .map_err(|e| format!("write capture.js: {e}"))?;
    // Game projects also get the drop-in character controller (walk/run/jump, no physics engine).
    if is_game {
        write_canvas_file(
            root,
            folder,
            std::path::Path::new("CharacterController.js"),
            ENGINE_CHARACTER_CONTROLLER,
        )
        .map_err(|e| format!("write character controller: {e}"))?;
    }
    let game_note = if is_game {
        " CharacterController.js is included (3rd/1st-person walk/run/jump, no physics engine): load it AFTER babylon.js, attach it to a rigged glTF character whose animation ranges are named idle/walk/run/jump, and drive it from input in runRenderLoop — see its README API."
    } else {
        ""
    };
    Ok(format!(
        "Vendored Babylon.js ({} MB){} + webm-muxer + capture.js into site '{}' — a medium 3D ENGINE, self-contained (no CDN, works offline + on IPFS).\n\nUse it:\n{}\n\nOne scene serves a SCENE, a GAME (interactive), or a MOVIE (the same seekable timeline recorded — video is AUTOMATIC and FULL-LENGTH on Save/Publish, any length, no ffmpeg). MOVIES must stay DETERMINISTIC: animate with a paused AnimationGroup + goToFrame, never a clock or live physics (physics is for games).{} Building a real game? START with concierge.design_guide(topic='game_studio') — the end-to-end pipeline (concept → GDD → art bible → architecture → stories → QA gates) retargeted to this engine. Add-ons: scaffold_engine(engine='gltf') imports .glb/.gltf models, scaffold_engine(engine='physics') adds Bullet physics (games only). Cinematic FX (bloom, vignette, grain, FXAA) need no extra file — add a BABYLON.DefaultRenderingPipeline (built into babylon.js). Stage with concierge.write_asset, preview ({}) live, then publish. Nothing has been published.",
        ENGINE_BABYLON.len() / (1024 * 1024),
        if is_game { " + CharacterController" } else { "" },
        safe_site(site),
        BABYLON_SNIPPET,
        game_note,
        folder.display()
    ))
}

// Add-ons to a Babylon (Game / 3D) project. Opt-in so they don't bloat every scene.
fn scaffold_gltf(
    root: &std::path::Path,
    folder: &std::path::Path,
    site: &str,
) -> Result<String, String> {
    write_canvas_file(
        root,
        folder,
        std::path::Path::new("babylonjs.loaders.min.js"),
        ENGINE_BABYLON_LOADERS,
    )
    .map_err(|e| format!("write babylon loaders: {e}"))?;
    Ok(format!(
        "Vendored Babylon loaders ({} KB) into site '{}' — import real .glb/.gltf models into your Babylon scene (add it to a Game / 3D project).\n\nUse it:\n{}\n\nStage with concierge.write_asset (and drop your model file in the folder), preview ({}) live, then publish. Nothing has been published.",
        ENGINE_BABYLON_LOADERS.len() / 1024,
        safe_site(site),
        GLTF_SNIPPET,
        folder.display()
    ))
}

fn scaffold_physics(
    root: &std::path::Path,
    folder: &std::path::Path,
    site: &str,
) -> Result<String, String> {
    write_canvas_file(root, folder, std::path::Path::new("ammo.js"), ENGINE_AMMO)
        .map_err(|e| format!("write ammo: {e}"))?;
    Ok(format!(
        "Vendored ammo.js ({} MB, Bullet physics) into site '{}' — rigid bodies, gravity, collisions for a GAME (add it to a Game / 3D project). Physics is NOT seek-deterministic — never use it in a movie.\n\nUse it:\n{}\n\nStage with concierge.write_asset, preview ({}) live, then publish. Nothing has been published.",
        ENGINE_AMMO.len() / (1024 * 1024),
        safe_site(site),
        PHYSICS_SNIPPET,
        folder.display()
    ))
}

fn scaffold_aframe(
    root: &std::path::Path,
    folder: &std::path::Path,
    site: &str,
) -> Result<String, String> {
    write_canvas_file(
        root,
        folder,
        std::path::Path::new("aframe.min.js"),
        ENGINE_AFRAME,
    )
    .map_err(|e| format!("write aframe: {e}"))?;
    write_canvas_file(
        root,
        folder,
        std::path::Path::new("aframe-environment-component.min.js"),
        ENGINE_AFRAME_ENV,
    )
    .map_err(|e| format!("write aframe-env: {e}"))?;
    Ok(format!(
        "Vendored A-Frame ({} KB) + Environment Component into site '{}' — self-contained (no CDN, works offline + on IPFS).\n\nUse it:\n{}\n\nFor 3D world-building guidance call concierge.design_guide(topic='art_direction'). Stage with concierge.write_asset, preview ({}) live, then publish. Nothing has been published.",
        ENGINE_AFRAME.len() / 1024,
        safe_site(site),
        AFRAME_SNIPPET,
        folder.display()
    ))
}

/// One engine file plus how to use it: Three.js or Phaser.
fn scaffold_library(
    engine: &str,
    root: &std::path::Path,
    folder: &std::path::Path,
    site: &str,
) -> Result<String, String> {
    let (file, bytes, snippet): (&str, &[u8], String) = match engine {
        "three" | "threejs" | "three.js" => {
            // Also vendor the GLOBAL/classic build so window.THREE is available to plain (non-module)
            // code — the dominant way models write Three.js. A normal <script> sets the global, so
            // there is no importmap or ES-module CORS to fail inside the sandboxed preview iframe.
            // The ESM module (three.module.min.js) is still written for anyone using `import`.
            write_canvas_file(
                root,
                folder,
                std::path::Path::new("three.min.js"),
                ENGINE_THREE_GLOBAL,
            )
            .map_err(|e| format!("write three global: {e}"))?;
            (
            "three.module.min.js",
            ENGINE_THREE,
            "Three.js — build CINEMATIC 3D, not flat. The vendored build loads with a NORMAL <script> \
and sets a global `THREE` (no ES modules, no importmap, no CORS — works in the sandboxed preview). For \
VIDEO it must render into the SAME <canvas id=\"stage\"> the Concierge captures (preserveDrawingBuffer) \
and be DETERMINISTIC: seeking to time t always draws the same frame — easing is a function of t, NEVER \
clock.getDelta() / requestAnimationFrame lerp (those desync the frame-by-frame export). In index.html:\n\
<canvas id=\"stage\" width=\"1280\" height=\"720\"></canvas>\n\
<script src=\"./three.min.js\"></script>   <!-- sets window.THREE; three.module.min.js is also staged for ESM -->\n\
<script>\n\
  const stage = document.getElementById('stage');\n\
  const renderer = new THREE.WebGLRenderer({ canvas: stage, antialias: true, preserveDrawingBuffer: true });\n\
  renderer.setSize(stage.width, stage.height, false);\n\
  renderer.outputColorSpace = THREE.SRGBColorSpace;            // correct color, not washed out\n\
  renderer.toneMapping = THREE.ACESFilmicToneMapping;          // filmic grade\n\
  renderer.toneMappingExposure = 1.1;\n\
  renderer.shadowMap.enabled = true;\n\
  renderer.shadowMap.type = THREE.PCFSoftShadowMap;            // soft, not jagged, shadows\n\
\n\
  const scene = new THREE.Scene();\n\
  scene.background = new THREE.Color(0x0a0b1a);\n\
  const camera = new THREE.PerspectiveCamera(45, stage.width / stage.height, 0.1, 100);\n\
\n\
  // Studio environment generated OFFLINE (no HDR/CDN): a soft gradient so PBR reflections have\n\
  // something to bounce off — the single biggest upgrade over flat materials.\n\
  const pmrem = new THREE.PMREMGenerator(renderer);\n\
  const gc = document.createElement('canvas'); gc.width = 16; gc.height = 256;\n\
  const g2 = gc.getContext('2d'); const grad = g2.createLinearGradient(0, 0, 0, 256);\n\
  grad.addColorStop(0, '#7e8ec6'); grad.addColorStop(0.5, '#2a2f4a'); grad.addColorStop(1, '#0a0b1a');\n\
  g2.fillStyle = grad; g2.fillRect(0, 0, 16, 256);\n\
  const envTex = new THREE.CanvasTexture(gc); envTex.mapping = THREE.EquirectangularReflectionMapping;\n\
  scene.environment = pmrem.fromEquirectangular(envTex).texture; envTex.dispose();\n\
\n\
  // Three-point lighting (key / fill / rim). The env map carries soft ambient — no flat AmbientLight.\n\
  const key = new THREE.DirectionalLight(0xffffff, 2.4); key.position.set(5, 8, 6);\n\
  key.castShadow = true; key.shadow.mapSize.set(2048, 2048);\n\
  key.shadow.camera.near = 1; key.shadow.camera.far = 40; key.shadow.bias = -0.0002; scene.add(key);\n\
  const fill = new THREE.DirectionalLight(0x99bbff, 0.6); fill.position.set(-6, 2, 4); scene.add(fill);\n\
  const rim = new THREE.DirectionalLight(0xffffff, 1.2); rim.position.set(-3, 5, -6); scene.add(rim);\n\
\n\
  // A ground catches the shadow — without a receiver, castShadow does nothing.\n\
  const ground = new THREE.Mesh(new THREE.PlaneGeometry(60, 60),\n\
    new THREE.MeshStandardMaterial({ color: 0x0d0f22, roughness: 1, metalness: 0 }));\n\
  ground.rotation.x = -Math.PI / 2; ground.position.y = -1; ground.receiveShadow = true; scene.add(ground);\n\
\n\
  // PBR hero — metalness/roughness MATCHED to the surface (not chrome-everything).\n\
  const hero = new THREE.Mesh(new THREE.IcosahedronGeometry(1, 0),\n\
    new THREE.MeshPhysicalMaterial({ color: 0x8a5cff, metalness: 0.3, roughness: 0.25, clearcoat: 0.6, clearcoatRoughness: 0.2 }));\n\
  hero.castShadow = true; scene.add(hero);\n\
\n\
  window.__canvas = stage; window.__fps = 30; window.__duration = 6;\n\
  const easeInOut = (x) => x < 0.5 ? 4 * x * x * x : 1 - Math.pow(-2 * x + 2, 3) / 2;\n\
  // SEEKABLE + EASED: motion is a pure function of t (deterministic), with acceleration/deceleration.\n\
  window.__seek = (t) => {\n\
    const loop = window.__duration, k = easeInOut((t % loop) / loop), a = k * Math.PI * 2;\n\
    hero.rotation.y = a; hero.position.y = Math.sin(a) * 0.15;\n\
    camera.position.set(Math.sin(a) * 4.5, 2.2, Math.cos(a) * 4.5); camera.lookAt(0, 0, 0);\n\
    renderer.render(scene, camera);\n\
  };\n\
  // Live preview while you edit (the deterministic capture drives __seek directly, not this clock):\n\
  (function loop(){ window.__seek((performance.now() / 1000) % window.__duration); requestAnimationFrame(loop); })();\n\
  // Richer choreography? scaffold_engine('motion') adds GSAP; drive a paused timeline with tl.time(t).\n\
</script>".to_string(),
            )
        }
        "phaser" | "phaserjs" => (
            "phaser.min.js",
            ENGINE_PHASER,
            "Phaser exposes a global. In your index.html:\n\
<script src=\"./phaser.min.js\"></script>\n\
<script>\n  const game = new Phaser.Game({ type: Phaser.AUTO, width: 800, height: 600, scene: { preload(){}, create(){}, update(){} } });\n</script>".to_string(),
        ),
        other => return Err(format!("unknown engine '{other}'. Use 'aframe' (3D HTML), 'three' (3D), 'phaser' (2D), or 'motion' (GSAP + Lottie animation).")),
    };
    write_canvas_file(root, folder, std::path::Path::new(file), bytes)
        .map_err(|e| format!("write engine: {e}"))?;
    Ok(format!(
        "Vendored {} ({} KB) into site '{}' as {}. Self-contained — no CDN, works offline + on IPFS.\n\nUse it:\n{}\n\nThen stage your game code with concierge.write_asset, preview the folder ({}) live in the Studio, and publish. Nothing has been published.",
        if file.starts_with("three") { "Three.js" } else { "Phaser" },
        bytes.len() / 1024, safe_site(site), file, snippet, folder.display()
    ))
}
