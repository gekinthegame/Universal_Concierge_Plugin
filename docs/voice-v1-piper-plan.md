# Plan: Voice v1 — on-node TTS with Piper

_Status: draft · Owner: Jason · Last updated: 2026-12-28_

## 1. Goal

Give the Concierge a **sovereign voice**: text → audio rendered entirely on the
node, the way Ollama renders text. One engine, three consumers, in order:

1. **Studio movies** — voiceover WAVs written into the open project's files and
   muxed into the WebM the existing pipeline already renders.
2. **Studio games** — character/narration lines baked as audio assets the game
   plays back at runtime.
3. **Desk (v2, out of scope here)** — residents speaking replies aloud, with a
   per-resident voice picked like the per-resident model.

v1 ships 1 + 2 and the plumbing they stand on. No cloud TTS, ever — voice is
exactly the kind of data this project promises never leaves the node.

## 2. Why Piper

- MIT-licensed, single self-contained binary (~20 MB), CPU-only, fast
  (realtime×10 on a laptop), outputs WAV.
- ~50 voices across many languages as `.onnx` + `.onnx.json` pairs
  (20–60 MB each), downloadable individually — the Ollama model story, for voices.
- No daemon required: spawn per synthesis, read WAV, done. No new long-lived
  process to supervise (and none of the supervision bugs that come with one).

English-only voices for v1; the engine itself is language-agnostic, so more
languages are a download, not a code change.

## 3. Architecture

```
.concierge/voices/
  piper/piper[.exe] (+ espeak-ng data dir it ships with)   ← per-OS binary, like
                                                             concierge-resident
  en_US-lessac-medium.onnx + .onnx.json          ← one or more voices
        │
  GUI (loopback, CSRF-gated like every route)
  ├─ GET  /api/voice/status   → engine present? voices installed? (Brain-tab style:
  │                             absent is a stated fact, never an error)
  ├─ POST /api/voice/say      → { text, voice, speed } → audio/wav bytes
  │
  MCP plugin (crates/mcp)
  └─ concierge.voice tool     → { text, voice, file } — synthesizes via the same
                                code path and stages the WAV into the open Studio
                                project (the write_asset plumbing), returning the
                                staged path for index.html / game code to reference
```

- **Spawn, don't serve.** Each synthesis runs `piper -m <voice> -f <out.wav>`,
  text on stdin, hard timeout, `CREATE_NO_WINDOW` on Windows (the resident-console
  lesson), output to a temp file under the store, then moved into place.
- **Shared implementation** lives in `crates/core` (`voice.rs`): locate engine,
  list voices, synthesize-to-file. GUI route and MCP tool are thin callers, the
  same split `brain.rs` uses.
- **Config**: `[voice]` in `config.toml` — `default_voice`, optional `engine_dir`
  override. Per-resident voices are v2 and will reuse the `[models.<name>]`
  pattern as `[voices.<name>]`.

## 4. Getting the engine and voices (egress-honest)

v1 does **not** silently download anything. `/api/voice/status` reports what is
missing and the Brain tab shows a "Voice" card mirroring the Sovereign LLM card:

- Engine absent → "No voice engine — put piper in `.concierge/voices/piper/`
  (or click Fetch)." The **Fetch** button goes through the same explicit-consent
  egress path as other downloads (one click, pinned URLs + SHA-256 of the
  release artifacts, from the official piper GitHub releases).
- Voices → listed with install state; fetching a voice is the same consented,
  checksummed download (HuggingFace `rhasspy/piper-voices` pinned revisions).

Checksums live in the repo, so a release of the Concierge pins exactly which
artifacts it will fetch. No URL is ever taken from a request. The pin table is
per-platform — piper ships windows-amd64, macos-{x64,aarch64}, and linux builds,
and `core::voice` resolves the binary name per OS the way the kernel resolves
`concierge-resident[.exe]`. Everything above it is platform-neutral.

## 5. Studio integration

- **Movies**: `webm-muxer` already supports an audio track. The scaffold's
  capture step gains an optional `voiceover.wav` convention: if the project
  contains one (or a `voiceover/*.wav` list with start times in a small JSON),
  capture decodes it (WebAudio `decodeAudioData`) and feeds it to the muxer
  alongside the canvas frames. Scaffold guide text updated accordingly.
- **Games**: nothing to build — a staged WAV is already servable; the game-studio
  guide gains a short "voice lines" section (preload, play on event, keep under
  ~10 lines per scene for size).
- The `concierge.voice` MCP tool description teaches both uses, the way
  `scaffold_engine`'s description teaches the movie flow today.

## 6. Security

- Loopback + CSRF like every mutation; `concierge.voice` respects the same
  write-enable gate as `write_asset`.
- Text capped (8 KB), speed clamped, voice name must match an installed voice
  file (no paths accepted — a name, resolved inside `.concierge/voices/` only).
- Synthesis timeout (30 s) and output-size cap; the spawned process gets no
  inherited handles beyond the pipes, no window, and its own temp output path.
- Downloads: pinned URL + checksum or refusal. No redirects followed off-host.

## 7. Testing

- `core::voice` unit tests run against a **stub engine** (a tiny script that
  emits a fixed WAV), so CI needs no piper binary: locate/list/synthesize/timeout
  paths all covered.
- Route tests in `crates/gui/tests.rs` (status shape; say → `audio/wav`; caps
  enforced) against the stub.
- MCP tool test in `crates/mcp/tests.rs`: tool listed, schema, staging path.
- One `#[ignore]`d integration test that runs only when real piper is present
  (`CONCIERGE_PIPER_DIR` set), for local verification on this machine.

## 8. Phases

- **A** — `core::voice` + stub-engine tests.
- **B** — `/api/voice/status` + `/api/voice/say` + Brain-tab Voice card.
- **C** — `concierge.voice` MCP tool + guide text (movies, games).
- **D** — Fetch buttons (consented, checksummed downloads).

A→C is the useful core (movies and games can speak); D can trail.

## 9. Open questions

1. Bundle a default voice with the installer (~60 MB heavier) or first-run fetch?
2. Voiceover timing format for movies: single track vs. `[{file, at_ms}]` cue
   list — start with the cue list?
3. Does the Office want voice events later (resident announcements)? Shapes
   nothing in v1, but the `/api/voice/say` contract should not preclude it.
