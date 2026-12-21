//! Homestead land manifest (Phase 4) — the engine-neutral interop layer.
//!
//! A land is published as `concierge-land.json`: an engine-**neutral** core (name,
//! coordinates, renderer, portals, residents) that every renderer shares, plus a
//! renderer-specific `render` block only the matching engine reads. The owner signs the
//! **core** with the AgentID (Ed25519), so authenticity, portals, and the Consent Gate
//! verify identically whether a land is 2D (Phaser) or 3D (Babylon). See HOMESTEAD_PLAN.md.
//!
//! This module only builds, signs, verifies, and serializes the manifest. Pinning the land
//! to the network (public PSA vs private capability) goes through the existing
//! consent-gated publish path — no crypto or egress logic lives here.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result};
use crate::identity::{self, AgentId};
use crate::MemCli;

const RENDERER_PHASER_2D: &str = "phaser2d";
const RENDERER_BABYLON_3D: &str = "babylon3d";
/// Vanilla-canvas isometric world engine (no Phaser): the lean renderer + auto map generator.
const RENDERER_CANVAS_2D: &str = "canvas2d";

/// A tile/world coordinate. Integers so the signed bytes are exact (no float drift).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Coordinates {
    pub x: i64,
    pub y: i64,
}

/// A doorway to another land (possibly a different engine). Cross-engine lands connect by
/// portal; same-engine neighbours can also edge-stitch (see Phase 6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Portal {
    pub portal_id: String,
    /// `ipns://…` (or another resolvable address) of the target land's manifest.
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn: Option<Coordinates>,
}

/// A resident that lives on this land (rendered per engine; identity is neutral).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resident {
    pub name: String,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

/// The engine-neutral core — and the **only** thing the owner signature covers. Field
/// order is fixed (serde serializes in declaration order, no maps), so the signed bytes
/// are deterministic across runs and machines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandCore {
    pub name: String,
    pub coordinates: Coordinates,
    /// `"phaser2d"` | `"babylon3d"` — which engine renders this land.
    pub renderer: String,
    #[serde(default)]
    pub portals: Vec<Portal>,
    #[serde(default)]
    pub residents: Vec<Resident>,
}

/// The full `concierge-land.json`: the signed core (flattened to the top level) plus the
/// engine-specific `render` block, the signer's AgentID, and the signature over the core.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LandManifest {
    #[serde(flatten)]
    pub core: LandCore,
    /// Renderer-specific payload, e.g. `{"phaser2d": {"tilemap": "...", "tilesets": [...]}}`
    /// or `{"babylon3d": {"scene": "...glb"}}`. NOT signed (presentation, not identity).
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub render: Value,
    /// AgentID (hex Ed25519 public key) of the owner who signed the core.
    pub signer: String,
    /// Hex Ed25519 signature over `canonical_core_bytes(core)`.
    pub signature: String,
}

impl LandManifest {
    /// Build a manifest from a core + render block and sign the core with this node's
    /// AgentID. Reuses the install identity — no new keys.
    pub fn build_signed(mem: &MemCli, core: LandCore, render: Value) -> Result<Self> {
        validate_core_and_render(&core, &render)
            .map_err(|error| Error::Io(format!("invalid land manifest: {error}")))?;
        let id = mem.identity()?;
        let bytes = canonical_core_bytes(&core)?;
        Ok(Self {
            signature: id.sign(&bytes),
            signer: id.agent_id().0,
            core,
            render,
        })
    }

    /// True iff the signature covers exactly this core and matches the declared signer.
    /// Engine-blind: a `phaser2d` and a `babylon3d` land verify the same way.
    pub fn verify(&self) -> bool {
        let Ok(bytes) = canonical_core_bytes(&self.core) else {
            return false;
        };
        identity::verify(&AgentId(self.signer.clone()), &bytes, &self.signature).unwrap_or(false)
    }

    /// Serialize to the `concierge-land.json` text.
    pub fn to_json(&self) -> Result<String> {
        serde_json::to_string_pretty(self)
            .map_err(|error| Error::Io(format!("serialize land manifest: {error}")))
    }
}

/// Validate the shared land contract before signing. The signature remains over the
/// engine-neutral core only; this ensures the unsigned render block at least matches
/// the renderer declared by that core.
pub fn validate_core_and_render(
    core: &LandCore,
    render: &Value,
) -> std::result::Result<(), String> {
    if core.name.trim().is_empty() {
        return Err("name is required".to_string());
    }
    if !matches!(
        core.renderer.as_str(),
        RENDERER_PHASER_2D | RENDERER_BABYLON_3D | RENDERER_CANVAS_2D
    ) {
        return Err(format!(
            "unsupported renderer `{}` (expected `{RENDERER_PHASER_2D}`, `{RENDERER_BABYLON_3D}`, or `{RENDERER_CANVAS_2D}`)",
            core.renderer
        ));
    }
    let Some(render_obj) = render.as_object() else {
        return Err("render must be an object keyed by renderer".to_string());
    };
    let Some(renderer_block) = render_obj.get(&core.renderer) else {
        return Err(format!(
            "render block must contain a `{}` entry",
            core.renderer
        ));
    };
    let Some(renderer_obj) = renderer_block.as_object() else {
        return Err(format!("render.{} must be an object", core.renderer));
    };
    if renderer_obj.is_empty() {
        return Err(format!("render.{} must not be empty", core.renderer));
    }
    Ok(())
}

/// Scheme that marks a portal `target` as a private, capability-gated land. Any
/// other address (`ipns://…`, `ipfs://…`, `https://…`, a bare CID) is public.
pub const PORTAL_PRIVATE_SCHEME: &str = "private:";

/// How a portal's `target` resolves — the engine-neutral half of the Phase 5
/// handshake. A `Private` door routes through the Consent Gate (owner unseals from
/// the vault; a visitor needs an issued bearer read-key); a `Public` door is a
/// plain address any visitor can load. Keeping this a string classification means
/// the *signed core* stays engine- and transport-neutral: the door visual differs
/// per renderer, but the handshake is identical for a 2D or a 3D land.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortalTarget {
    /// A public address — load it directly, no capability required.
    Public(String),
    /// A private land behind the Consent Gate; the inner string is the ciphertext root.
    Private(String),
}

/// Classify a portal `target`. `private:<ciphertext_root>` (optionally
/// `private://<root>`) is the only private form; everything else is public.
/// Surrounding whitespace is trimmed. An empty private root yields
/// `Private(String::new())` so callers can reject it with a clear message rather
/// than silently treating a malformed door as public.
pub fn parse_portal_target(target: &str) -> PortalTarget {
    let trimmed = target.trim();
    if let Some(rest) = trimmed.strip_prefix(PORTAL_PRIVATE_SCHEME) {
        let root = rest.trim_start_matches('/').trim();
        return PortalTarget::Private(root.to_string());
    }
    PortalTarget::Public(trimmed.to_string())
}

// ── Phase 6: decentralized stitching + geo (ocean by default) ───────────────────
//
// The Atlas is **fully engine-neutral**: it reads only the manifest core (name,
// renderer, coordinates, portals), so it maps every land regardless of how it
// renders. Placement is **anonymous by default** — a land sits in an abstract
// "ocean" derived from its name, never a real-world location, unless the owner
// opts into geo via the Anonymity Switch.

/// Half-width of the Atlas coordinate grid; islands live in `[-SPAN, SPAN]²`.
pub const ATLAS_OCEAN_SPAN: i64 = 1000;

/// How two adjacent lands connect. Seamless edge-stitching (walking off one land
/// straight onto another) only works between **same-renderer** neighbours — you
/// can't blend a 2D tile world into a 3D scene in one view. Cross-renderer
/// neighbours connect by a **portal**, a discrete transition where the host swaps
/// engines (it reads as a doorway).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NeighborTransition {
    /// Same renderer → render the neighbour inline at the shared edge.
    Stitch,
    /// Different renderer → a portal the host traverses by swapping engines.
    Portal,
}

/// Decide how to connect to a neighbour: same renderer stitches, different
/// renderers portal. This is the whole engine boundary in one function.
pub fn neighbor_transition(mine: &str, theirs: &str) -> NeighborTransition {
    if mine == theirs {
        NeighborTransition::Stitch
    } else {
        NeighborTransition::Portal
    }
}

/// A stable, location-free Atlas position derived purely from a seed (the land
/// name). Deterministic across runs and machines (FNV-1a → spread over the grid),
/// so an island never moves and never reveals where its owner actually is.
pub fn ocean_placement(seed: &str) -> (i64, i64) {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in seed.bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let span = ATLAS_OCEAN_SPAN as u64;
    let modulo = span * 2 + 1;
    let x = (hash % modulo) as i64 - ATLAS_OCEAN_SPAN;
    let hash2 = hash.rotate_left(32) ^ hash.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let y = (hash2 % modulo) as i64 - ATLAS_OCEAN_SPAN;
    (x, y)
}

/// Project a real `(lat, lon)` onto the Atlas grid (north up). Only ever used when
/// the owner has explicitly opted into geo — never by default.
pub fn geo_placement(lat: f64, lon: f64) -> (i64, i64) {
    let span = ATLAS_OCEAN_SPAN as f64;
    let x = ((lon / 180.0) * span).round() as i64;
    let y = (-(lat / 90.0) * span).round() as i64;
    (
        x.clamp(-ATLAS_OCEAN_SPAN, ATLAS_OCEAN_SPAN),
        y.clamp(-ATLAS_OCEAN_SPAN, ATLAS_OCEAN_SPAN),
    )
}

/// Where to place a land on the Atlas. **Ocean (anonymous) by default**: only when
/// `geo_opt_in` is true *and* a real `geo` fix is available is the island moved to
/// its true location (with a small per-name jitter so a user's own lands don't
/// stack on one pixel). Otherwise it stays in the location-free ocean.
pub fn place_land(seed: &str, geo_opt_in: bool, geo: Option<(f64, f64)>) -> (i64, i64) {
    match (geo_opt_in, geo) {
        (true, Some((lat, lon))) => {
            let (gx, gy) = geo_placement(lat, lon);
            let (jx, jy) = ocean_placement(seed);
            (
                (gx + jx / 40).clamp(-ATLAS_OCEAN_SPAN, ATLAS_OCEAN_SPAN),
                (gy + jy / 40).clamp(-ATLAS_OCEAN_SPAN, ATLAS_OCEAN_SPAN),
            )
        }
        _ => ocean_placement(seed),
    }
}

/// The Anonymity Switch state. **Default is anonymous** (`geo_opt_in = false`): no
/// physical location is ever derived or surfaced until the owner turns it on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HomesteadSettings {
    #[serde(default)]
    pub geo_opt_in: bool,
}

/// One manifest source for the Atlas. Local lands are the owner's own spaces;
/// crawled neighbor manifests are visible on the map but must not receive
/// owner-only auto-portals or this node's GeoIP placement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtlasLand {
    pub core: LandCore,
    pub is_self: bool,
    pub signer: Option<String>,
    pub signature: Option<String>,
}

impl AtlasLand {
    pub fn owned(core: LandCore) -> Self {
        Self {
            core,
            is_self: true,
            signer: None,
            signature: None,
        }
    }

    pub fn owned_manifest(manifest: LandManifest) -> Self {
        Self {
            core: manifest.core,
            is_self: true,
            signer: Some(manifest.signer),
            signature: Some(manifest.signature),
        }
    }

    pub fn crawled(core: LandCore) -> Self {
        Self {
            core,
            is_self: false,
            signer: None,
            signature: None,
        }
    }
}

/// Auto-generate portals connecting a user's own lands in a ring, so they can walk
/// between their multiple spaces. Each portal targets the next land by name
/// (`land:<name>`); cross-renderer hops are still valid portals. Returns
/// `(from_land_name, portal)` pairs. Empty for fewer than two lands (nothing to link).
pub fn auto_portals(lands: &[LandCore]) -> Vec<(String, Portal)> {
    if lands.len() < 2 {
        return Vec::new();
    }
    let count = lands.len();
    (0..count)
        .map(|index| {
            let from = &lands[index];
            let to = &lands[(index + 1) % count];
            (
                from.name.clone(),
                Portal {
                    portal_id: format!("auto_{}_to_{}", from.name, to.name),
                    target: format!("land:{}", to.name),
                    spawn: None,
                },
            )
        })
        .collect()
}

/// One land as the Atlas plots it. Engine-neutral: `renderer` is carried for the
/// door visual, but the Atlas itself treats 2D and 3D lands identically.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AtlasIsland {
    pub name: String,
    pub coordinates: Coordinates,
    pub renderer: String,
    pub x: i64,
    pub y: i64,
    /// True for the local node's own lands; false for crawled neighbours.
    pub is_self: bool,
    /// Declared portals plus any auto-generated links to the owner's other lands.
    pub portals: Vec<Portal>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub residents: Vec<Resident>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
}

/// Build the Atlas from local and crawled manifest sources. Placement honours the
/// Anonymity Switch for the owner's own lands only; crawled neighbors remain in the
/// abstract ocean unless a later signed manifest source provides its own opt-in geo.
/// Auto-portals are appended only among the owner's own spaces.
pub fn build_atlas_from_lands(
    lands: &[AtlasLand],
    geo_opt_in: bool,
    self_geo: Option<(f64, f64)>,
) -> Vec<AtlasIsland> {
    let owned: Vec<LandCore> = lands
        .iter()
        .filter(|land| land.is_self)
        .map(|land| land.core.clone())
        .collect();
    let autos = auto_portals(&owned);
    lands
        .iter()
        .map(|land| {
            let core = &land.core;
            let (x, y) = place_land(&core.name, geo_opt_in && land.is_self, self_geo);
            let mut portals = core.portals.clone();
            for (from, portal) in &autos {
                if land.is_self && *from == core.name {
                    portals.push(portal.clone());
                }
            }
            AtlasIsland {
                name: core.name.clone(),
                coordinates: core.coordinates.clone(),
                renderer: core.renderer.clone(),
                x,
                y,
                is_self: land.is_self,
                portals,
                residents: core.residents.clone(),
                signer: land.signer.clone(),
                signature: land.signature.clone(),
            }
        })
        .collect()
}

/// Build the Atlas from the owner's own land cores. This is the single-node helper
/// used by existing callers/tests; crawled neighbors should call
/// `build_atlas_from_lands` so `is_self` and auto-portals stay accurate.
pub fn build_atlas(
    cores: &[LandCore],
    geo_opt_in: bool,
    self_geo: Option<(f64, f64)>,
) -> Vec<AtlasIsland> {
    let lands: Vec<AtlasLand> = cores.iter().cloned().map(AtlasLand::owned).collect();
    build_atlas_from_lands(&lands, geo_opt_in, self_geo)
}

/// The exact bytes the signature covers: the canonical JSON of the engine-neutral core.
fn canonical_core_bytes(core: &LandCore) -> Result<Vec<u8>> {
    serde_json::to_vec(core).map_err(|error| Error::Io(format!("serialize land core: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_core() -> LandCore {
        LandCore {
            name: "My Workspace".to_string(),
            coordinates: Coordinates { x: 12, y: -45 },
            renderer: "phaser2d".to_string(),
            portals: vec![Portal {
                portal_id: "exit_east".to_string(),
                target: "ipns://k51qzi5u".to_string(),
                spawn: Some(Coordinates { x: 5, y: 10 }),
            }],
            residents: vec![Resident {
                name: "indexer".to_string(),
                kind: Some("embedder_droid".to_string()),
            }],
        }
    }

    fn sign_manifest(core: LandCore, render: Value) -> LandManifest {
        let dir = tempfile::tempdir().unwrap();
        let id = identity::Identity::load_or_create(&dir.path().join("identity.key")).unwrap();
        let bytes = canonical_core_bytes(&core).unwrap();
        LandManifest {
            signature: id.sign(&bytes),
            signer: id.agent_id().0,
            core,
            render,
        }
    }

    #[test]
    fn signature_roundtrips_and_core_tamper_fails() {
        let manifest = sign_manifest(
            sample_core(),
            serde_json::json!({"phaser2d": {"tilemap": "a.json"}}),
        );
        assert!(manifest.verify());

        // Tampering the signed core invalidates the signature.
        let mut tampered = manifest.clone();
        tampered.core.name = "Someone Else's Land".to_string();
        assert!(!tampered.verify());

        // A different signer can't claim this core.
        let mut wrong_signer = manifest.clone();
        wrong_signer.signer = AgentId("00".repeat(32)).0;
        assert!(!wrong_signer.verify());
    }

    #[test]
    fn render_block_is_not_signed_so_a_2d_and_3d_land_share_the_core_contract() {
        // The plan signs the core only; changing the render block must NOT break verify
        // (presentation differs per engine without re-signing the identity/links/gate).
        let manifest = sign_manifest(
            sample_core(),
            serde_json::json!({"phaser2d": {"tilemap": "a.json"}}),
        );
        let mut reskinned = manifest.clone();
        reskinned.render = serde_json::json!({"babylon3d": {"scene": "office.glb"}});
        assert!(reskinned.verify());
    }

    #[test]
    fn manifest_json_has_neutral_core_at_top_level() {
        let manifest = sign_manifest(
            sample_core(),
            serde_json::json!({"phaser2d": {"tilemap": "a.json"}}),
        );
        let json: Value = serde_json::from_str(&manifest.to_json().unwrap()).unwrap();
        for key in [
            "name",
            "coordinates",
            "renderer",
            "portals",
            "residents",
            "signer",
            "signature",
            "render",
        ] {
            assert!(json.get(key).is_some(), "manifest is missing `{key}`");
        }
        assert_eq!(json["renderer"], "phaser2d");
    }

    #[test]
    fn build_signed_rejects_unknown_renderer_and_missing_render_block() {
        let dir = tempfile::tempdir().unwrap();
        let mem = MemCli::new(dir.path());

        let mut unknown_renderer = sample_core();
        unknown_renderer.renderer = "threejs".to_string();
        assert!(LandManifest::build_signed(
            &mem,
            unknown_renderer,
            serde_json::json!({"threejs": {"scene": "x.glb"}}),
        )
        .is_err());

        let missing_render = sample_core();
        assert!(LandManifest::build_signed(
            &mem,
            missing_render,
            serde_json::json!({"babylon3d": {"scene": "office.glb"}}),
        )
        .is_err());

        let empty_render = sample_core();
        assert!(LandManifest::build_signed(
            &mem,
            empty_render,
            serde_json::json!({"phaser2d": {}}),
        )
        .is_err());
    }

    #[test]
    fn portal_targets_classify_private_vs_public() {
        // The two private spellings both yield the bare ciphertext root.
        assert_eq!(
            parse_portal_target("private:bafyRoot"),
            PortalTarget::Private("bafyRoot".to_string())
        );
        assert_eq!(
            parse_portal_target("private://bafyRoot"),
            PortalTarget::Private("bafyRoot".to_string())
        );
        // Surrounding whitespace never changes the classification or the root.
        assert_eq!(
            parse_portal_target("  private:bafyRoot  "),
            PortalTarget::Private("bafyRoot".to_string())
        );
        // Public addresses pass through trimmed and unchanged.
        assert_eq!(
            parse_portal_target("ipns://k51qzi5u"),
            PortalTarget::Public("ipns://k51qzi5u".to_string())
        );
        assert_eq!(
            parse_portal_target("  https://example.com/land  "),
            PortalTarget::Public("https://example.com/land".to_string())
        );
        // A malformed private door surfaces as an empty root for the caller to reject.
        assert_eq!(
            parse_portal_target("private:"),
            PortalTarget::Private(String::new())
        );
    }

    #[test]
    fn neighbor_transition_stitches_same_renderer_and_portals_across() {
        assert_eq!(
            neighbor_transition("phaser2d", "phaser2d"),
            NeighborTransition::Stitch
        );
        assert_eq!(
            neighbor_transition("babylon3d", "babylon3d"),
            NeighborTransition::Stitch
        );
        assert_eq!(
            neighbor_transition("phaser2d", "babylon3d"),
            NeighborTransition::Portal
        );
    }

    #[test]
    fn ocean_placement_is_deterministic_and_on_grid() {
        let a = ocean_placement("My Workspace");
        let b = ocean_placement("My Workspace");
        assert_eq!(a, b, "same seed always maps to the same island");
        assert_ne!(
            ocean_placement("Alpha"),
            ocean_placement("Beta"),
            "different lands scatter"
        );
        for seed in ["", "a", "Alpha", "a much longer land name here"] {
            let (x, y) = ocean_placement(seed);
            assert!((-ATLAS_OCEAN_SPAN..=ATLAS_OCEAN_SPAN).contains(&x));
            assert!((-ATLAS_OCEAN_SPAN..=ATLAS_OCEAN_SPAN).contains(&y));
        }
    }

    #[test]
    fn geo_placement_projects_corners_and_clamps() {
        assert_eq!(geo_placement(0.0, 0.0), (0, 0));
        // North-west corner maps up-left (north is up, so +lat → -y).
        assert_eq!(
            geo_placement(90.0, -180.0),
            (-ATLAS_OCEAN_SPAN, -ATLAS_OCEAN_SPAN)
        );
        assert_eq!(
            geo_placement(-90.0, 180.0),
            (ATLAS_OCEAN_SPAN, ATLAS_OCEAN_SPAN)
        );
    }

    #[test]
    fn place_land_is_ocean_by_default_and_geo_only_on_opt_in() {
        // Anonymous (default): always the location-free ocean, even if a fix exists.
        assert_eq!(
            place_land("Home", false, Some((40.0, -74.0))),
            ocean_placement("Home"),
            "a real fix must NOT move the island while anonymous",
        );
        assert_eq!(place_land("Home", true, None), ocean_placement("Home"));
        // Opted in WITH a fix: clustered near the projected location (within jitter).
        let (gx, gy) = geo_placement(40.0, -74.0);
        let (x, y) = place_land("Home", true, Some((40.0, -74.0)));
        assert!((x - gx).abs() <= ATLAS_OCEAN_SPAN / 40 + 1);
        assert!((y - gy).abs() <= ATLAS_OCEAN_SPAN / 40 + 1);
    }

    #[test]
    fn auto_portals_ring_connects_only_multiple_lands() {
        let land = |name: &str, renderer: &str| LandCore {
            name: name.to_string(),
            coordinates: Coordinates { x: 0, y: 0 },
            renderer: renderer.to_string(),
            portals: vec![],
            residents: vec![],
        };
        assert!(auto_portals(&[land("solo", "phaser2d")]).is_empty());

        let lands = [land("A", "phaser2d"), land("B", "babylon3d")];
        let portals = auto_portals(&lands);
        assert_eq!(portals.len(), 2, "two lands link both ways");
        assert!(portals
            .iter()
            .any(|(from, p)| from == "A" && p.target == "land:B"));
        assert!(portals
            .iter()
            .any(|(from, p)| from == "B" && p.target == "land:A"));
    }

    #[test]
    fn build_atlas_places_every_land_and_appends_auto_portals() {
        let land = |name: &str, renderer: &str| LandCore {
            name: name.to_string(),
            coordinates: Coordinates { x: 0, y: 0 },
            renderer: renderer.to_string(),
            portals: vec![],
            residents: vec![],
        };
        let cores = [land("A", "phaser2d"), land("B", "babylon3d")];
        let atlas = build_atlas(&cores, false, Some((40.0, -74.0)));
        assert_eq!(atlas.len(), 2);
        // Anonymous by default: every island sits at its ocean position.
        assert_eq!((atlas[0].x, atlas[0].y), ocean_placement("A"));
        assert!(atlas.iter().all(|island| island.is_self));
        // Each land gained its auto-portal to the other.
        assert!(atlas
            .iter()
            .find(|i| i.name == "A")
            .unwrap()
            .portals
            .iter()
            .any(|p| p.target == "land:B"));
    }

    #[test]
    fn build_atlas_from_lands_keeps_crawled_neighbors_out_of_self_links() {
        let land = |name: &str, renderer: &str| LandCore {
            name: name.to_string(),
            coordinates: Coordinates { x: 0, y: 0 },
            renderer: renderer.to_string(),
            portals: vec![],
            residents: vec![],
        };
        let lands = [
            AtlasLand::owned(land("Home", "phaser2d")),
            AtlasLand::crawled(land("Neighbor", "phaser2d")),
        ];

        let atlas = build_atlas_from_lands(&lands, true, Some((40.0, -74.0)));
        let home = atlas.iter().find(|island| island.name == "Home").unwrap();
        let neighbor = atlas
            .iter()
            .find(|island| island.name == "Neighbor")
            .unwrap();

        assert!(home.is_self);
        assert!(!neighbor.is_self);
        assert!(
            home.portals.is_empty(),
            "owner-only auto-portals must not target crawled neighbors"
        );
        assert_eq!(
            (neighbor.x, neighbor.y),
            ocean_placement("Neighbor"),
            "a crawled neighbor must not inherit this node's opted-in geo"
        );
    }
}
