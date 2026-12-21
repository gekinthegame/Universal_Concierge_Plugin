//! Media toolkit: design guides, the design auditor, and staging site and canvas files.

use super::*;

// Impeccable design knowledge (Apache-2.0, © 2025-2026 Paul Bakaus) — see
// `guides/IMPECCABLE-LICENSE.txt` and `guides/IMPECCABLE-NOTICE.md`.
// CCGS-derived game-studio guidance (MIT, © 2026 Donchitos) — see
// `guides/CCGS-LICENSE.txt`.
pub(super) const GUIDE_OVERVIEW: &str = include_str!("guides/overview.md");
pub(super) const GUIDE_TYPOGRAPHY: &str = include_str!("guides/typography.md");
pub(super) const GUIDE_COLOR: &str = include_str!("guides/color.md");
pub(super) const GUIDE_SPACING: &str = include_str!("guides/spacing.md");
pub(super) const GUIDE_MOTION: &str = include_str!("guides/motion.md");
pub(super) const GUIDE_INTERACTION: &str = include_str!("guides/interaction.md");
pub(super) const GUIDE_RESPONSIVE: &str = include_str!("guides/responsive.md");
pub(super) const GUIDE_WRITING: &str = include_str!("guides/writing.md");
pub(super) const GUIDE_CRITIQUE: &str = include_str!("guides/critique.md");
pub(super) const GUIDE_STUDIO: &str = include_str!("guides/studio.md");
pub(super) const GUIDE_GAME_STUDIO: &str = include_str!("guides/game_studio.md");
pub(super) const GUIDE_GAME_DESIGN: &str = include_str!("guides/game_design.md");
pub(super) const GUIDE_ART_DIRECTION: &str = include_str!("guides/art_direction.md");
pub(super) fn tool_write_site(mem: &MemCli, args: &Value) -> Result<String, String> {
    let html = arg(args, "html")?;
    let name_owned = resolve_site(args, mem, "name");
    let name = name_owned.as_str();
    let safe: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(48)
        .collect();
    let safe = if safe.is_empty() {
        "draft".to_string()
    } else {
        safe
    };
    let root = canvas_root(mem)?;
    let folder = root.join(&safe);
    std::fs::create_dir_all(&folder).map_err(|e| format!("create draft dir: {e}"))?;
    write_canvas_file(
        &root,
        &folder,
        std::path::Path::new("index.html"),
        html.as_bytes(),
    )
    .map_err(|e| format!("write draft: {e}"))?;
    Ok(format!(
        "Staged site '{safe}' ({} bytes) at {}. The Concierge Studio auto-prefills its site-folder \
field with this path and opens it as the live writeable canvas. The user previews it and publishes \
it themselves — nothing has been published or made public.",
        html.len(),
        folder.join("index.html").display()
    ))
}

/// Sanitize a site/folder name to a safe single path segment (defaults to "draft").
pub(super) fn safe_site(name: &str) -> String {
    let s: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(48)
        .collect();
    if s.is_empty() {
        "draft".to_string()
    } else {
        s
    }
}

/// Resolve `<store>/canvas/<site>/`, sanitizing the site name.
pub(super) fn site_dir(mem: &MemCli, site: &str) -> Result<std::path::PathBuf, String> {
    Ok(canvas_root(mem)?.join(safe_site(site)))
}

/// The project the Studio currently has open. The GUI writes its folder name to
/// `<canvas>/.active` on New/Open (a cross-process bridge — the MCP server and the GUI are
/// separate processes that only share the filesystem). Write/read tools default to it so the
/// model edits the files the user is actually looking at instead of staging a stray "draft"
/// folder the user never sees.
pub(super) fn active_site(mem: &MemCli) -> Option<String> {
    let root = mem.store_dir().ok()?.join("canvas");
    let name = std::fs::read_to_string(root.join(".active")).ok()?;
    let trimmed = name.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(safe_site(trimmed))
    }
}

/// Resolve the target site folder for a tool call: an explicit arg (`key`) wins, else the
/// Studio's currently-open project, else "draft".
pub(super) fn resolve_site(args: &Value, mem: &MemCli, key: &str) -> String {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| active_site(mem))
        .unwrap_or_else(|| "draft".to_string())
}

pub(super) fn canvas_root(mem: &MemCli) -> Result<std::path::PathBuf, String> {
    let root = mem.store_dir().map_err(|e| e.to_string())?.join("canvas");
    std::fs::create_dir_all(&root).map_err(|e| format!("create canvas root: {e}"))?;
    let metadata = std::fs::symlink_metadata(&root)
        .map_err(|e| format!("inspect canvas root {}: {e}", root.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(format!(
            "canvas root is not a real directory: {}",
            root.display()
        ));
    }
    root.canonicalize()
        .map_err(|e| format!("resolve canvas root {}: {e}", root.display()))
}

/// Move a Homestead resident (droid) from an agent. The MCP server and the GUI are separate
/// processes that bridge over the shared filesystem, so this queues a command line to
/// `<store>/canvas/.resident-commands`; the GUI's events poll drains it and the land animates
/// the walk (`resident_goto` / `resident_move`). Control only — it publishes nothing and changes
/// no stored memory.
pub(super) fn tool_move_resident(mem: &MemCli, args: &Value) -> Result<String, String> {
    let role = args
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if role.is_empty() {
        return Err("missing required argument 'role' (librarian / builder / auditor)".to_string());
    }
    let num = |key: &str| {
        args.get(key)
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite())
    };
    let cmd = if let (Some(gx), Some(gy)) = (num("gx"), num("gy")) {
        json!({ "role": role, "gx": gx, "gy": gy })
    } else if let (Some(dx), Some(dy)) = (num("dx"), num("dy")) {
        json!({ "role": role, "dx": dx, "dy": dy })
    } else {
        return Err(
            "provide a target tile (gx, gy) to walk to, or a relative step (dx, dy)".to_string(),
        );
    };
    let path = canvas_root(mem)?.join(".resident-commands");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("queue resident command: {e}"))?;
    writeln!(file, "{cmd}").map_err(|e| format!("write resident command: {e}"))?;
    Ok(format!(
        "Queued: move {role} → {cmd}. The Homestead land animates the walk within ~2s (the GUI's \
event poll drains the command). Open the Homestead tab to watch."
    ))
}

pub(super) fn reject_symlink_components(
    root: &std::path::Path,
    path: &std::path::Path,
) -> Result<(), String> {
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

pub(super) fn prepare_canvas_write(
    root: &std::path::Path,
    folder: &std::path::Path,
    rel: &std::path::Path,
) -> Result<std::path::PathBuf, String> {
    let target = folder.join(rel);
    let parent = target
        .parent()
        .ok_or_else(|| "invalid canvas target".to_string())?;
    std::fs::create_dir_all(parent).map_err(|e| format!("create dir: {e}"))?;
    let parent_canon = parent
        .canonicalize()
        .map_err(|e| format!("resolve parent dir: {e}"))?;
    if !parent_canon.starts_with(folder) || !parent_canon.starts_with(root) {
        return Err("canvas path escaped the site folder".to_string());
    }
    reject_symlink_components(root, &target)?;
    if let Ok(metadata) = std::fs::symlink_metadata(&target) {
        if metadata.is_dir() {
            return Err(format!("target is a directory: {}", target.display()));
        }
    }
    Ok(target)
}

pub(super) fn write_canvas_file(
    root: &std::path::Path,
    folder: &std::path::Path,
    rel: &std::path::Path,
    bytes: &[u8],
) -> Result<std::path::PathBuf, String> {
    let target = prepare_canvas_write(root, folder, rel)?;
    std::fs::write(&target, bytes).map_err(|e| format!("write file: {e}"))?;
    Ok(target)
}

/// Sanitize a relative file path: reject absolute / `..`, keep safe filename chars.
pub(super) fn safe_rel_path(path: &str) -> Result<std::path::PathBuf, String> {
    if path.trim().is_empty() {
        return Err("'path' must not be empty".into());
    }
    let mut out = std::path::PathBuf::new();
    for comp in path.split(['/', '\\']) {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp == ".." {
            return Err("'path' must stay inside the site folder (no '..')".into());
        }
        let seg: String = comp
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            .collect();
        if seg.is_empty() || seg == ".." {
            return Err(format!("invalid path segment: '{comp}'"));
        }
        out.push(seg);
    }
    if out.as_os_str().is_empty() {
        return Err("'path' resolved to nothing".into());
    }
    Ok(out)
}

/// The proven design guidance the AI loads before building UI/media.
pub(super) fn tool_design_guide(args: &Value) -> Result<String, String> {
    let topic = args
        .get("topic")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let body = match topic.as_str() {
        "typography" | "type" | "fonts" | "typeset" => GUIDE_TYPOGRAPHY,
        "color" | "colour" | "palette" | "colorize" => GUIDE_COLOR,
        "spacing" | "layout" | "space" | "grid" => GUIDE_SPACING,
        "motion" | "animate" | "animation" => GUIDE_MOTION,
        "interaction" | "interactions" | "ui" => GUIDE_INTERACTION,
        "responsive" | "adapt" | "mobile" => GUIDE_RESPONSIVE,
        "writing" | "copy" | "ux" | "ux-writing" | "clarify" => GUIDE_WRITING,
        "critique" | "review" | "audit" => GUIDE_CRITIQUE,
        "studio" | "protocol" | "collaboration" | "ccgs" => GUIDE_STUDIO,
        "game_studio" | "pipeline" | "workflow" | "build" | "gamedev" | "process" => {
            GUIDE_GAME_STUDIO
        }
        "game_design" | "mechanics" | "gdd" | "loops" | "balance" => GUIDE_GAME_DESIGN,
        "art_direction" | "visuals" | "style" | "art_bible" => GUIDE_ART_DIRECTION,
        "overview" | "" => {
            return Ok(format!(
                "# Proven design guidance (built into the Concierge)\n\n\
Call `concierge.design_guide` with a `topic` to load any of:\n\n\
### Impeccable (Web & UI)\n\
- `typography`  · type systems, font pairing, scales\n\
- `color`       · palettes, OKLCH, contrast, dark mode\n\
- `spacing`     · spacing systems, grids, hierarchy\n\
- `motion`      · easing, staggering, reduced motion\n\
- `interaction` · forms, focus, loading states\n\
- `responsive`  · mobile-first, fluid, container queries\n\
- `writing`     · button labels, errors, empty states\n\
- `critique`    · a full design-review checklist\n\n\
### Game Studio (CCGS, on the Babylon engine)\n\
- `game_studio` · the END-TO-END build pipeline (concept → GDD → art → architecture → stories → QA gates)\n\
- `studio`      · collaborative protocol, roles, delegation\n\
- `game_design` · MDA framework, systems, loops, GDD standard\n\
- `art_direction`· visual identity, art bibles, juice, aesthetics\n\n\
Building a game/3D/movie? START with `game_studio`. Then build, and run `concierge.design_audit` on what you staged.\n\n\
---\n\n{GUIDE_OVERVIEW}"
            ));
        }
        other => return Err(format!("unknown topic '{other}'. Try: typography, color, spacing, motion, interaction, responsive, writing, critique, game_studio, studio, game_design, art_direction (or omit for an overview).")),
    };
    Ok(body.to_string())
}

/// Deterministic design-quality audit of a staged site's index.html.
pub(super) fn tool_design_audit(mem: &MemCli, args: &Value) -> Result<String, String> {
    let site_owned = resolve_site(args, mem, "site_name");
    let site = site_owned.as_str();
    let path = site_dir(mem, site)?.join("index.html");
    let html = std::fs::read_to_string(&path).map_err(|e| {
        format!(
            "no staged index.html for '{}' at {}: {e}",
            safe_site(site),
            path.display()
        )
    })?;
    let findings = design::audit(&html);
    if findings.is_empty() {
        return Ok(format!("No design anti-patterns found in '{}' — looks clean. (Advisory check; the Concierge's own brand intentionally uses gradients/dark glow.)", safe_site(site)));
    }
    let mut report = format!(
        "{} design note{} for '{}' (advisory — fix what fits your intent; brand-deliberate palette/gradients are fine):\n",
        findings.len(),
        if findings.len() == 1 { "" } else { "s" },
        safe_site(site),
    );
    for f in &findings {
        report.push_str(&format!(
            "\n• [{}] {} (line {}): {}\n   → {}",
            f.severity, f.name, f.line, f.snippet, f.description
        ));
    }
    Ok(report)
}

/// List files already staged in a site folder so the model edits them instead of recreating
/// them. Read-only; defaults to the project the Studio currently has open.
pub(super) fn tool_list_site(mem: &MemCli, args: &Value) -> Result<String, String> {
    let site_owned = resolve_site(args, mem, "site");
    let site = site_owned.as_str();
    let folder = site_dir(mem, site)?;
    if !folder.is_dir() {
        return Ok(format!(
            "Project '{}' has no staged files yet. Use concierge.write_asset (or scaffold_engine) to create them.",
            safe_site(site)
        ));
    }
    let mut entries: Vec<(String, u64)> = Vec::new();
    let mut stack = vec![folder.clone()];
    while let Some(dir) = stack.pop() {
        let read = match std::fs::read_dir(&dir) {
            Ok(read) => read,
            Err(_) => continue,
        };
        for ent in read.flatten() {
            let meta = match ent.metadata() {
                Ok(meta) => meta,
                Err(_) => continue,
            };
            let path = ent.path();
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                if let Ok(rel) = path.strip_prefix(&folder) {
                    entries.push((rel.display().to_string(), meta.len()));
                }
            }
        }
    }
    if entries.is_empty() {
        return Ok(format!(
            "Project '{}' is staged but empty — stage files with concierge.write_asset.",
            safe_site(site)
        ));
    }
    entries.sort();
    let list = entries
        .iter()
        .map(|(name, size)| format!("  {name} ({size} bytes)"))
        .collect::<Vec<_>>()
        .join("\n");
    let is_movie = entries.iter().any(|(n, _)| n == "capture.js");
    let hint = if is_movie {
        "\n\nThis is a Movie/animation project — the renderer (capture.js) is already wired in. \
BUILD THE MOVIE BY EDITING animation.js (concierge.write_asset, path='animation.js'). Do NOT \
re-scaffold and do NOT add gsap/lottie/webm-muxer — they are already here. The video renders \
automatically on Save/Publish."
    } else {
        "\n\nEDIT these existing files with concierge.write_asset — do not recreate the project."
    };
    Ok(format!(
        "Project '{}' has {} staged file(s):\n{}{}",
        safe_site(site),
        entries.len(),
        list,
        hint
    ))
}

/// Stage any file into a site folder (multi-file media/games).
pub(super) fn tool_write_asset(mem: &MemCli, args: &Value) -> Result<String, String> {
    let rel = safe_rel_path(arg(args, "path")?)?;
    let content = arg(args, "content")?;
    let site_owned = resolve_site(args, mem, "site");
    let site = site_owned.as_str();
    let is_b64 = args
        .get("base64")
        .and_then(Value::as_str)
        .map(|s| s.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let bytes: Vec<u8> = if is_b64 {
        b64_decode(content).ok_or_else(|| "content is not valid base64".to_string())?
    } else {
        content.as_bytes().to_vec()
    };
    let folder = site_dir(mem, site)?;
    let root = canvas_root(mem)?;
    let dest =
        write_canvas_file(&root, &folder, &rel, &bytes).map_err(|e| format!("write asset: {e}"))?;
    Ok(format!(
        "Staged '{}' ({} bytes) in site '{}' at {}. Open the folder {} in the Studio to preview live (the default 'draft' site auto-prefills the site-folder field); the user publishes it. Nothing has been published.",
        rel.display(), bytes.len(), safe_site(site), dest.display(), folder.display()
    ))
}

/// Minimal standard-alphabet base64 decoder (no padding required), so binary
/// assets can be staged without pulling in a crate.
pub(super) fn b64_decode(s: &str) -> Option<Vec<u8>> {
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
