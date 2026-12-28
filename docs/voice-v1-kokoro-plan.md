# Plan: Voice v1 — on-node narration with Kokoro

_Status: draft (supersedes the Piper draft) · Owner: Jason · Last updated: 2026-12-28_

## 1. Goal and the quality bar

Give the Concierge a **sovereign voice**: text → audio rendered entirely on the
node, the way Ollama renders text. The bar is set by the flagship consumer —
**GEK Education's videos and games**, which compete with professionally-voiced
products (Miacademy) in front of 8-year-olds who *hear* quality before they can
read fluently. Utility-grade TTS (Piper, OS voices) is below that bar; the
engine is **Kokoro-82M**: the consensus best small open TTS — near-cloud
naturalness, Apache-2.0 weights, CPU-realtime, 54 voices across 8 languages,
including the **Spanish** that gekedu Phase 7 requires as *essential* listening
audio (`ef_dora`, `em_alex`, `em_santa`).

Consumers, in order:

1. **Studio movies** — narration WAVs staged into the open project and muxed
   into the WebM by the existing webm-muxer pipeline (audio-track support).
2. **Studio games** — character/narration lines baked as assets the game plays.
3. **gekedu asset kits** — batch-rendered narration that lands as immutable,
   hashed, versioned audio in theme kits (its `"audio": {}` slot), reviewable by
   operator and parent like any art. Rendered by this feature, reviewed in that
   repo's own pipeline.
4. **Desk (v2, out of scope)** — residents speaking replies, voice per resident.

No cloud TTS, ever. Voice is exactly the kind of data this project promises
never leaves the node.

## 2. Why Kokoro (and what changed from the Piper draft)

- **Quality**: consistently ranked at/near the top of open TTS for naturalness;
  Piper is clearly synthetic by comparison. For narration kids compare to
  Miacademy, that difference is the product.
- **License**: Apache-2.0 model weights — commercial-safe for gekedu.
- **Footprint**: one ~80–310 MB ONNX model (quantization choice) + one small
  voices file covers **all 54 voices and 8 languages**. Piper needed a separate
  20–60 MB download per voice.
- **Runtime**: the Concierge already ships ONNX Runtime (the fastembed
  embedder in `concierge-core`). Kokoro runs **in-process over the same ort
  stack** — no sidecar binary, no per-OS executable resolution, no process
  supervision. CPU-only synthesis is a few × realtime on a laptop.
- **The honest cost**: G2P (text → phonemes). English uses a bundled
  grapheme-to-phoneme path; non-English (Spanish included) leans on
  espeak-ng phonemization. espeak-ng is GPL-3.0 — so it is **spawned as a
  subprocess, never linked** (a GPL CLI invoked as a process does not touch our
  licensing), resolved per-OS like `concierge-resident[.exe]`. English-only
  works with no espeak-ng present; Spanish requires it and the status route
  says so plainly.

## 3. Architecture

```
.concierge/voices/
  kokoro/model.onnx + voices.bin            ← one download, every voice
  espeak-ng/[espeak-ng.exe …]               ← optional; needed for non-English
        │
  concierge-core (voice.rs, in-process via the existing ort runtime)
  ├─ status()      → model present? voices? espeak-ng? languages available?
  ├─ synthesize(text, voice, speed) → WAV bytes (24 kHz mono)
        │
  GUI (loopback + CSRF, like every route)
  ├─ GET  /api/voice/status    (Brain-tab Voice card: absent is a fact, not an error)
  ├─ POST /api/voice/say       → audio/wav (preview in the card; parents hear a
  │                              voice before it narrates anything)
  MCP plugin (crates/mcp)
  └─ concierge.voice           → { text, voice, speed, file } — synthesizes and
                                 stages the WAV into the open Studio project via
                                 the write_asset plumbing; returns the staged path
```

- **Config**: `[voice]` in `config.toml` — `default_voice` (e.g. `af_heart`),
  optional `dir` override. Per-resident voices are v2, as `[voices.<name>]`.
- **Batch**: `concierge.voice` accepts a `lines` array (`[{text, file, voice?}]`)
  so a lesson's full narration set renders in one call — the gekedu kit shape.

## 4. Getting the model (egress-honest)

Nothing downloads silently. The Brain-tab Voice card mirrors the Sovereign LLM
card: it states what is missing and offers **Fetch** — a consented download of
pinned URLs with SHA-256 checksums recorded in this repo (Kokoro ONNX release +
voices file; espeak-ng per-OS build as a separate optional fetch). The pin
table is per-platform where binaries are involved; the model files themselves
are platform-neutral. No URL is ever taken from a request.

## 5. Consumer integration

- **Movies**: capture gains the voiceover convention — a `voiceover/cues.json`
  (`[{file, at_ms}]`) decoded via WebAudio and fed to webm-muxer's audio track
  alongside the canvas frames. Scaffold guide text updated.
- **Games**: staged WAVs are already servable; the game-studio guide gains a
  "voice lines" section (preload, play on event, honor the host's sound toggle).
- **gekedu**: a narration profile per theme kit (voice id + speed per character/
  narrator) lives in gekedu, not here; gekedu's build calls `concierge.voice`
  in batch and then hashes/versions the WAVs under its own asset contract
  (immutable `v2/` kits, operator release, parent approval, neutral
  mastery-check acknowledgements — all enforced on gekedu's side).

## 6. Security

- Loopback + CSRF; `concierge.voice` respects the same write gate as
  `write_asset`. Text capped (8 KB/line, 64 lines/batch), speed clamped, voice
  id must match the voices file (names only, never paths).
- In-process synthesis has a time budget per line; espeak-ng (when used) is
  spawned with no window, no inherited handles beyond pipes, and a hard timeout.
- Downloads: pinned URL + checksum or refusal.

## 7. Testing

- `core::voice` unit tests behind a tiny **stub model** fixture (checked-in,
  kilobytes): status/caps/timeout/WAV-shape paths run in CI with no download.
- Route tests (status shape; say → `audio/wav`; caps) and an MCP tool test
  (listed, schema, staged path), following the existing test styles.
- One `#[ignore]`d integration test against the real model when
  `CONCIERGE_KOKORO_DIR` is set — local verification, English and Spanish.
- CI note: ubuntu runs everything; the espeak-ng spawn path gets a stub script
  the way piper would have.

## 8. Phases

- **A** — `core::voice` in-process synthesis (English), stub-model tests.
- **B** — `/api/voice/status` + `/api/voice/say` + Brain-tab Voice card with
  voice preview.
- **C** — `concierge.voice` MCP tool (single + batch) + guide text (movies,
  games); first real gekedu narration rendered end-to-end as the acceptance
  demo.
- **D** — Fetch buttons (model, voices, espeak-ng) with pins and checksums.
- **E** — Spanish: espeak-ng path proven, `ef_dora`/`em_alex` rendered against
  a gekedu Phase 7 listening stimulus.

## 9. Open questions

1. Quantization: fp16 (~170 MB, near-lossless) vs int8 (~80 MB, slight quality
   cost) as the pinned default — decide by ear on real gekedu narration.
2. Narration mastering: normalize loudness (EBU R128-ish) at synthesis time or
   leave to the consumer? Leaning: normalize here, so every consumer inherits it.
3. Does the desk (v2) reuse `af_heart` as the shared default or assign four
   distinct resident voices out of the box?
