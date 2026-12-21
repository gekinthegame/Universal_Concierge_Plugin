# Third-party data & attribution

## Compressed vector index — turbovec (TurboQuant)

The always-on local **vector index** (Phase 3 of `sqlite_indexing_plan.md`) stores
embeddings compressed (~16× smaller than `f32`) and scans them with SIMD, via the
**turbovec** library. All turbovec usage is isolated in `crates/core/src/vector.rs`;
the library is vendored under `turbovec-main/turbovec` (kept out of the Cargo workspace
via `exclude`).

- Source: **turbovec** — <https://github.com/RyanCodrai/turbovec>
- Author: **Ryan Codrai**
- License: **MIT** — the MIT permission notice is retained in
  `turbovec-main/turbovec/LICENSE` alongside the vendored source.
- Method: the compression is **TurboQuant**, a data-oblivious vector quantization
  scheme (the *TurboQuant* paper). We use 4-bit quantization at d≈384 (bge-small);
  recall at that bit width is validated against the cosine baseline before relying on it.

## IP geolocation — DB-IP City Lite

The **Network discovery map** plots discovered libp2p/IPFS peers at their real
geographic location. Those locations come from the **DB-IP City Lite** database,
bundled offline inside the binary (`crates/gui/src/dbip-city-lite.mmdb.gz`) so the
lookup never calls an external service.

- Source: **DB-IP** — <https://db-ip.com>
- Database: *IP to City Lite*
- License: **Creative Commons Attribution 4.0 International (CC BY 4.0)** —
  <https://creativecommons.org/licenses/by/4.0/>

Per the license, this product includes IP geolocation data created by DB-IP.com,
available from <https://db-ip.com>. The required attribution is also shown in the
app's Network-map caption ("Geo © DB-IP (CC BY 4.0)").

The database is a point-in-time snapshot; locations are approximate and peers
without a resolvable public IP (relay-only / LAN) fall back to a stylized position.

## Homestead spatial substrate — OfficeVerse (2D) & Dream-scape (3D)

The Homestead is a decentralized, interconnected hybrid world **powered by OfficeVerse
(2D) and Dream-scape (3D)**: OfficeVerse anchors the Phaser 2D template and patterns, and
Dream-scape anchors the Babylon 3D reference and glTF asset kit. Both are credited here, and
the credit is also surfaced in the Homestead's in-world "About / Credits" copy.

### OfficeVerse — 2D template & patterns (Phaser)

The `phaser2d` land template and its UX patterns (office tilemap/tilesets, scene/entity/zone
structure, minimap) derive from **OfficeVerse**.

- Source: **OfficeVerse** — <https://github.com/zoo-hair/OfficeVerse>
- Author: **Juhair Islam Sami and OfficeVerse Contributors**
- License: **MIT** — Copyright (c) 2024 Juhair Islam Sami and OfficeVerse Contributors.
  The MIT permission notice is retained with any reused source.
- Used: spatial/UX layer and 2D assets only. OfficeVerse's backend (Spring Boot server,
  WebSocket multiplayer authority, cloud Mistral AI) is **not** used.

### Dream-scape — 3D reference & glTF asset kit (Babylon.js)

The `babylon3d` path references **Dream-scape** for its Babylon.js glTF pipeline, cameras,
character movement, and portal/world meshes (`.glb` models such as the player avatar and
portal meshes).

- Source: **Dream-scape** — <https://github.com/ginomartelli/Dream-scape> (Games On Web 2025)
- Author: **Gino Martelli and the Dream-scape team**
- License (code): **GNU GPL-3.0** — compatible with this project's AGPL-3.0 license; GPL/AGPL
  notices and source availability are preserved for any reused code.
- **Per-asset licensing (action required before shipping):** Dream-scape's bundled 3D assets
  (`.glb` models, textures, sounds) may carry their own third-party terms (e.g. CC/attribution/
  non-commercial) not covered by the repository's GPL file. Each asset's provenance must be
  verified and attributed individually here before it is shipped; any asset that is
  non-redistributable (or non-commercial, relevant once Phase 8 economics apply) is replaced.
- Used: engine scaffolding and verified assets only; the game logic (orbs, timer, parkour) is
  not used.
