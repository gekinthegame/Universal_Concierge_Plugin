//! `concierge-resident` — a supervised resident process for the Homestead (Phase 2).
//!
//! A resident is a long-lived OS process the kernel find-or-spawns and restarts on
//! crash (see `crates/kernel/src/residents.rs`). It is deliberately a **separate
//! process**, not a kernel thread, so it can crash, grind on a compile, or go execute a
//! contract without freezing the city — and so the kernel stays thin and runs no
//! inference loop. Because its parent is the kernel daemon (which already outlives the
//! GUI), the resident keeps running when the GUI window closes.
//!
//! It heart-beats its status under the store (so the GUI and `pgrep` see it alive and
//! "mid-task") and works two inboxes beside that status file: the **Anvil** (`<name>.cmd`
//! → an allowlisted harness command, result in `<name>.forge`) and the **Desk**
//! (`<name>.agent` → a real Concierge session turn on the local LLM via `mem::desk`,
//! result in `<name>.agentresult`). A desk task in `"mode": "world"` turns the model's
//! answer into a walk on the Homestead land (see `run_world_task`). The LLM step stays in
//! THIS process — never in the kernel.
//!
//! Usage: `concierge-resident --name <id> --workdir <path>`

use std::io::Write;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const TICK: Duration = Duration::from_secs(2);
const LLM_CONNECT_TIMEOUT: Duration = Duration::from_millis(75);
/// Cap stored harness output so a noisy build can't bloat the result file.
const FORGE_OUTPUT_CAP: usize = 4000;
const FORGE_TIMEOUT: Duration = Duration::from_secs(120);
/// Desk task modes: `chat` answers; `world` turns the answer into a walk on the land.
const MODE_CHAT: &str = "chat";
const MODE_WORLD: &str = "world";
/// The Homestead's fallback droid when neither the model nor the map names one.
const DEFAULT_DROID: &str = "builder";

#[derive(Debug, Clone, PartialEq, Eq)]
struct ForgeCommand {
    id: String,
    task: String,
    workspace: Option<PathBuf>,
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let name = flag(&args, "--name").unwrap_or_else(|| "resident".to_string());
    // The city role (Phase 7): coder/designer/auditor/clerk. Defaults to the name, so a
    // single-resident node still works. The GUI maps this to a sprite + station.
    let role = flag(&args, "--role").unwrap_or_else(|| name.clone());
    let workdir = flag(&args, "--workdir")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());

    // Status lives beside the store the kernel uses, so observers share one location.
    let residents_dir = workdir.join(".concierge").join("residents");
    let _ = std::fs::create_dir_all(&residents_dir);
    let status_path = residents_dir.join(format!("{name}.json"));
    // The forge command inbox + result. Non-`.json` extensions so the GUI's residents
    // route (which lists `*.json`) never mistakes them for resident heartbeats.
    let cmd_path = residents_dir.join(format!("{name}.cmd"));
    let forge_path = residents_dir.join(format!("{name}.forge"));
    // The Desk inbox: an agent task to run as a real session turn, on its own
    // filenames so it never collides with the forge (allowlisted build) inbox.
    let agent_cmd_path = residents_dir.join(format!("{name}.agent"));
    let agent_result_path = residents_dir.join(format!("{name}.agentresult"));

    let pid = std::process::id();
    let mut tick: u64 = 0;
    // True while a harness task is running in a worker thread. Kept off the main loop so
    // the resident keeps heart-beating (stays "online") even through a long compile.
    let forging = Arc::new(AtomicBool::new(false));
    let mut last_forge_id = String::new();
    // True while a session turn (local LLM) runs in a worker thread. Kept off the
    // main loop so the resident keeps heart-beating through a long generation.
    let thinking = Arc::new(AtomicBool::new(false));
    let mut last_agent_id = String::new();

    loop {
        // The Anvil: pick up a forge command and run an ALLOWLISTED task in this process.
        if !forging.load(Ordering::SeqCst) {
            if let Some(command) = read_forge_command(&cmd_path) {
                let _ = std::fs::remove_file(&cmd_path); // ack so it runs once
                let ForgeCommand {
                    id,
                    task,
                    workspace,
                } = command;
                if id != last_forge_id {
                    last_forge_id = id.clone();
                    match allowlisted_task(&task) {
                        Some(argv) => {
                            forging.store(true, Ordering::SeqCst);
                            let workspace = workspace.unwrap_or_else(|| workdir.clone());
                            let (forge_path, forging2) = (forge_path.clone(), Arc::clone(&forging));
                            std::thread::spawn(move || {
                                let result = run_harness(&argv, &workspace);
                                let _ = write_forge_result(
                                    &forge_path,
                                    &id,
                                    &task,
                                    result.ok,
                                    result.timed_out,
                                    &result.output,
                                );
                                forging2.store(false, Ordering::SeqCst);
                            });
                        }
                        None => {
                            let _ = write_forge_result(
                                &forge_path,
                                &id,
                                &task,
                                false,
                                false,
                                "unknown task (not in the resident allowlist)",
                            );
                        }
                    }
                }
            }
        }

        // The Desk: run a queued agent task as a real Concierge session turn — the
        // local-LLM step now lives here, not in the do_work stub. The idle heartbeat
        // resumes when there is no task or no reachable LLM.
        if !thinking.load(Ordering::SeqCst) && !forging.load(Ordering::SeqCst) {
            if let Some(AgentTask {
                id,
                task,
                mode,
                images,
            }) = read_agent_task(&agent_cmd_path)
            {
                let _ = std::fs::remove_file(&agent_cmd_path); // ack so it runs once
                if id != last_agent_id {
                    last_agent_id = id.clone();
                    let reachable = local_llm_runtime_status()
                        .get("reachable")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false);
                    if reachable {
                        thinking.store(true, Ordering::SeqCst);
                        let (workdir2, name2) = (workdir.clone(), name.clone());
                        let (result_path, thinking2) =
                            (agent_result_path.clone(), Arc::clone(&thinking));
                        std::thread::spawn(move || {
                            let outcome = run_agent_task(&workdir2, &name2, &task, &mode, &images);
                            let _ = write_agent_result(&result_path, &id, &task, &mode, outcome);
                            thinking2.store(false, Ordering::SeqCst);
                        });
                    } else {
                        // No brain reachable: record why and stay idle, do not spin.
                        let _ = write_agent_result(
                            &agent_result_path,
                            &id,
                            &task,
                            &mode,
                            AgentOutcome::failed(
                                "local LLM unreachable — start Ollama on this node to run \
                                 agent tasks",
                            ),
                        );
                    }
                }
            }
        }

        let state = if forging.load(Ordering::SeqCst) || thinking.load(Ordering::SeqCst) {
            "working"
        } else {
            do_work(&mut tick)
        };
        let runtime = local_llm_runtime_status();
        let _ = write_status(
            &status_path,
            &name,
            &role,
            &workdir,
            pid,
            state,
            tick,
            runtime,
        );
        std::thread::sleep(TICK);
    }
}

/// The forge allowlist — the security boundary. The GUI sends a task **key**; this maps
/// it to a FIXED argv. Arbitrary command strings are never accepted or run.
fn allowlisted_task(task: &str) -> Option<Vec<String>> {
    match task {
        "check" => Some(vec!["cargo".to_string(), "check".to_string()]),
        "test" => Some(vec!["cargo".to_string(), "test".to_string()]),
        "web" => Some(vec![
            "npm".to_string(),
            "run".to_string(),
            "dev".to_string(),
        ]),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HarnessResult {
    ok: bool,
    timed_out: bool,
    output: String,
}

/// Run an allowlisted harness command in the workspace, returning success + tail of
/// combined stdout/stderr. Runs in the resident process — never the kernel or browser.
fn run_harness(argv: &[String], workdir: &Path) -> HarnessResult {
    run_harness_with_timeout(argv, workdir, FORGE_TIMEOUT)
}

fn run_harness_with_timeout(argv: &[String], workdir: &Path, timeout: Duration) -> HarnessResult {
    if argv.is_empty() {
        return HarnessResult {
            ok: false,
            timed_out: false,
            output: "empty harness command".to_string(),
        };
    }
    let log_path = std::env::temp_dir().join(format!(
        "concierge-resident-forge-{}-{}.log",
        std::process::id(),
        now_nanos()
    ));
    let log = match std::fs::File::create(&log_path) {
        Ok(file) => file,
        Err(error) => {
            return HarnessResult {
                ok: false,
                timed_out: false,
                output: format!("failed to capture {} output: {error}", argv[0]),
            };
        }
    };
    let stderr = match log.try_clone() {
        Ok(file) => file,
        Err(error) => {
            return HarnessResult {
                ok: false,
                timed_out: false,
                output: format!("failed to capture {} stderr: {error}", argv[0]),
            };
        }
    };
    let mut child = match Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(workdir)
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(stderr))
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            let _ = std::fs::remove_file(&log_path);
            return HarnessResult {
                ok: false,
                timed_out: false,
                output: format!("failed to run {}: {error}", argv[0]),
            };
        }
    };
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let output = read_and_remove_log(&log_path);
                return HarnessResult {
                    ok: status.success(),
                    timed_out: false,
                    output,
                };
            }
            Ok(None) if started.elapsed() >= timeout => {
                let _ = child.kill();
                let _ = child.wait();
                let output = read_and_remove_log(&log_path);
                return HarnessResult {
                    ok: false,
                    timed_out: true,
                    output: if output.is_empty() {
                        format!("{} timed out after {:?}", argv[0], timeout)
                    } else {
                        format!("{}\n{} timed out after {:?}", output, argv[0], timeout)
                    },
                };
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                let output = read_and_remove_log(&log_path);
                return HarnessResult {
                    ok: false,
                    timed_out: false,
                    output: if output.is_empty() {
                        format!("failed waiting for {}: {error}", argv[0])
                    } else {
                        format!("{output}\nfailed waiting for {}: {error}", argv[0])
                    },
                };
            }
        }
    }
}

fn read_and_remove_log(path: &Path) -> String {
    let output = std::fs::read_to_string(path).unwrap_or_default();
    let _ = std::fs::remove_file(path);
    tail(&output, FORGE_OUTPUT_CAP)
}

/// Keep the last `cap` chars — build output is most useful at the end.
fn tail(s: &str, cap: usize) -> String {
    if s.len() <= cap {
        return s.to_string();
    }
    let start = s.len() - cap;
    // Snap to a char boundary so we never split a multi-byte char.
    let start = (start..s.len())
        .find(|i| s.is_char_boundary(*i))
        .unwrap_or(s.len());
    format!("…{}", &s[start..])
}

/// Read `{ "id": "...", "task": "...", "workspace": "..." }` from the command inbox.
fn read_forge_command(path: &Path) -> Option<ForgeCommand> {
    let body = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&body).ok()?;
    let id = value.get("id")?.as_str()?.to_string();
    let task = value.get("task")?.as_str()?.to_string();
    let workspace = value
        .get("workspace")
        .and_then(|workspace| workspace.as_str())
        .filter(|workspace| !workspace.trim().is_empty())
        .map(PathBuf::from);
    Some(ForgeCommand {
        id,
        task,
        workspace,
    })
}

fn write_forge_result(
    path: &Path,
    id: &str,
    task: &str,
    ok: bool,
    timed_out: bool,
    output: &str,
) -> std::io::Result<()> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let body = serde_json::json!({
        "id": id,
        "task": task,
        "ok": ok,
        "timed_out": timed_out,
        "output": output,
        "finished_at": now,
    });
    atomic_write(path, body.to_string().as_bytes())
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// One queued desk task: `{ "id", "task", "mode"?, "images"? }` — `mode` defaults to `chat`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AgentTask {
    id: String,
    task: String,
    mode: String,
    images: Vec<String>,
}

/// What a desk task produced, flattened for the result file.
struct AgentOutcome {
    ok: bool,
    output: String,
    resumed: bool,
    model: String,
    /// World mode: the walk that was queued (`role` + `gx`/`gy` or `dx`/`dy`, plus the
    /// model's `say`), or `None` when nothing was queued.
    action: Option<serde_json::Value>,
}

impl AgentOutcome {
    fn failed(output: impl Into<String>) -> Self {
        Self {
            ok: false,
            output: output.into(),
            resumed: false,
            model: String::new(),
            action: None,
        }
    }
}

/// Run one agent task as a real Concierge session turn via the memory desk. This is
/// the wiring that replaces the heartbeat stub: the resident now drives a local-LLM
/// step through `mem::desk`, recording the turn in the node's content-addressed store
/// and resuming its own checkpoint chain across restarts.
fn run_agent_task(
    workdir: &Path,
    name: &str,
    task: &str,
    mode: &str,
    images: &[String],
) -> AgentOutcome {
    if mode == MODE_WORLD {
        return run_world_task(workdir, name, task);
    }
    match mem::desk::run_task_with_images(workdir, name, task, images) {
        Ok(report) => AgentOutcome {
            ok: true,
            output: report.answer,
            resumed: report.resumed,
            model: report.model,
            action: None,
        },
        Err(err) => AgentOutcome::failed(err.to_string()),
    }
}

/// Read `{ "id": "...", "task": "...", "mode": "chat" | "world", "images": [...] }` from the desk inbox.
fn read_agent_task(path: &Path) -> Option<AgentTask> {
    let body = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&body).ok()?;
    let id = value.get("id")?.as_str()?.to_string();
    let task = value.get("task")?.as_str()?.to_string();
    let mode = value
        .get("mode")
        .and_then(|mode| mode.as_str())
        .map(|mode| mode.trim().to_ascii_lowercase())
        .filter(|mode| !mode.is_empty())
        .unwrap_or_else(|| MODE_CHAT.to_string());
    let images = value
        .get("images")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    Some(AgentTask {
        id,
        task,
        mode,
        images,
    })
}

/// Write the desk task result beside the status file (atomic temp + rename).
fn write_agent_result(
    path: &Path,
    id: &str,
    task: &str,
    mode: &str,
    outcome: AgentOutcome,
) -> std::io::Result<()> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let body = serde_json::json!({
        "id": id,
        "task": task,
        "mode": mode,
        "ok": outcome.ok,
        "resumed": outcome.resumed,
        "model": outcome.model,
        "action": outcome.action,
        "output": tail(&outcome.output, FORGE_OUTPUT_CAP),
        "finished_at": now,
    });
    atomic_write(path, body.to_string().as_bytes())
}

// ── World mode: the resident's eyes and hands on the Homestead land ─────────────────────
//
// The brain stays generic (a desk turn is a desk turn); what makes it *act* is that the
// resident reads the land from disk, tells the model what it sees, and turns the model's
// answer into the same command the MCP `concierge.move_resident` tool queues. Control
// only — nothing is published and no stored memory changes, beyond the turn itself.

/// What the resident can see of the land: its folder, the map size, and where the droids
/// stand (from the land's `world.json` + `placements.json`).
#[derive(Debug, Clone, PartialEq)]
struct WorldBrief {
    land: String,
    w: i64,
    h: i64,
    /// `(role, gx, gy)` for every droid in `placements.json`.
    droids: Vec<(String, f64, f64)>,
}

/// A move the model asked for: which droid, where, and what it says while going.
#[derive(Debug, Clone, PartialEq)]
struct MoveCommand {
    role: Option<String>,
    target: MoveTarget,
    say: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
enum MoveTarget {
    /// Walk to tile `(gx, gy)`.
    Goto(f64, f64),
    /// Take one relative step `(dx, dy)`.
    Step(f64, f64),
}

/// The Studio/Homestead canvas root — lands are folders under it, and the resident
/// command queue sits beside them.
fn canvas_root(workdir: &Path) -> PathBuf {
    workdir.join(".concierge").join("canvas")
}

/// The land the Homestead tab points at: `.homestead-land` (the switcher's pointer), else
/// Studio's `.active`, else the first land folder that has a `world.json`.
fn world_brief(workdir: &Path) -> Option<WorldBrief> {
    let canvas = canvas_root(workdir);
    let pointer = |file: &str| {
        std::fs::read_to_string(canvas.join(file))
            .ok()
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty() && canvas.join(name).join("world.json").is_file())
    };
    let land = pointer(".homestead-land")
        .or_else(|| pointer(".active"))
        .or_else(|| {
            let mut names: Vec<String> = std::fs::read_dir(&canvas)
                .ok()?
                .flatten()
                .filter(|entry| entry.path().join("world.json").is_file())
                .filter_map(|entry| entry.file_name().to_str().map(|s| s.to_string()))
                .collect();
            names.sort();
            names.into_iter().next()
        })?;
    world_brief_in(&canvas.join(&land), land)
}

/// Read one land folder's `world.json` (map size) and `placements.json` (droids).
fn world_brief_in(folder: &Path, land: String) -> Option<WorldBrief> {
    let world: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(folder.join("world.json")).ok()?).ok()?;
    let w = world.get("W")?.as_i64()?;
    let h = world.get("H")?.as_i64()?;
    let droids = std::fs::read_to_string(folder.join("placements.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|placements| placements.get("droids")?.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|droid| {
            Some((
                droid.get("role")?.as_str()?.to_string(),
                droid.get("gx")?.as_f64()?,
                droid.get("gy")?.as_f64()?,
            ))
        })
        .collect();
    Some(WorldBrief { land, w, h, droids })
}

/// The prompt for a world task: the map, the droids, the task, and the exact JSON shape
/// to answer with. Small models follow a shape better than a description, so the shape
/// is spelled out and the answer is asked for alone.
fn world_prompt(brief: &WorldBrief, resident: &str, task: &str) -> String {
    let mut prompt = format!(
        "You are the resident \"{resident}\" and you control a droid in an isometric tile world \
called \"{land}\". The map is {w} tiles wide (x runs from 0 at the west edge to {xmax} at the \
east edge) and {h} tiles tall (y runs from 0 at the north edge to {ymax} at the south edge). \
The world animates the walk and routes around water and buildings; you only choose the \
destination tile.\n\nDroids on the map:\n",
        land = brief.land,
        w = brief.w,
        h = brief.h,
        xmax = (brief.w - 1).max(0),
        ymax = (brief.h - 1).max(0),
    );
    if brief.droids.is_empty() {
        prompt.push_str("- (no droid positions on file; the world moves its first droid)\n");
    }
    for (role, gx, gy) in &brief.droids {
        prompt.push_str(&format!("- {role} at ({}, {})\n", gx.round(), gy.round()));
    }
    prompt.push_str(&format!("\nTask: {task}\n\n"));
    prompt.push_str(
        "Reply with ONLY one JSON object and nothing else, in exactly this shape:\n\
{\"role\": \"<which droid>\", \"gx\": <integer>, \"gy\": <integer>, \
\"say\": \"<one short sentence about what you are doing>\"}\n",
    );
    prompt
}

/// Read a move out of a model answer. Small models wrap the JSON in prose or a ```json
/// fence, quote numbers, or answer with a relative step — all of that is accepted. The two
/// shapes are the Homestead's own: `gx`+`gy` walks to a tile, `dx`+`dy` steps.
fn parse_move(answer: &str) -> Option<MoveCommand> {
    let value = first_json_object(answer)?;
    let num = |key: &str| {
        let field = value.get(key)?;
        field
            .as_f64()
            .or_else(|| field.as_str()?.trim().parse::<f64>().ok())
            .filter(|n| n.is_finite())
    };
    let target = if let (Some(gx), Some(gy)) = (num("gx"), num("gy")) {
        MoveTarget::Goto(gx, gy)
    } else if let (Some(dx), Some(dy)) = (num("dx"), num("dy")) {
        MoveTarget::Step(dx, dy)
    } else {
        return None;
    };
    let text = |key: &str| {
        value
            .get(key)
            .and_then(|field| field.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    Some(MoveCommand {
        role: text("role").map(|role| role.to_ascii_lowercase()),
        target,
        say: text("say"),
    })
}

/// The first balanced `{ … }` in `text` that parses as a JSON object. A brace scan that
/// respects strings, so prose or a code fence around the object doesn't matter and braces
/// inside quoted text don't confuse it.
fn first_json_object(text: &str) -> Option<serde_json::Value> {
    let bytes = text.as_bytes();
    let (mut start, mut depth, mut in_str, mut escaped) = (None, 0usize, false, false);
    for (i, &b) in bytes.iter().enumerate() {
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' => {
                if depth == 0 {
                    start = Some(i);
                }
                depth += 1;
            }
            b'}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    if let Some(s) = start.take() {
                        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text[s..=i]) {
                            if value.is_object() {
                                return Some(value);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    None
}

/// Which droid a move applies to when the model names none: the droid matching this
/// resident's own name (an `auditor` resident moves the auditor droid), else the first
/// droid on the map, else the Homestead's fallback.
fn default_droid(brief: &WorldBrief, resident: &str) -> String {
    let resident = resident.to_ascii_lowercase();
    brief
        .droids
        .iter()
        .map(|(role, _, _)| role.to_ascii_lowercase())
        .find(|role| role.contains(resident.as_str()) || resident.contains(role.as_str()))
        .or_else(|| {
            brief
                .droids
                .first()
                .map(|(role, _, _)| role.to_ascii_lowercase())
        })
        .unwrap_or_else(|| DEFAULT_DROID.to_string())
}

/// Queue a walk exactly the way the MCP `concierge.move_resident` tool does: one JSON line
/// appended to `<store>/canvas/.resident-commands`, which the GUI's events poll drains into
/// a `resident_goto`/`resident_move` event the land animates (Homestead tab open).
fn queue_move(workdir: &Path, command: &serde_json::Value) -> std::io::Result<()> {
    let canvas = canvas_root(workdir);
    std::fs::create_dir_all(&canvas)?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(canvas.join(".resident-commands"))?;
    writeln!(file, "{command}")
}

/// World mode: read the land, ask the model for a destination, queue the walk. The model's
/// turn still goes through the desk, so the decision lands in the node's memory like any
/// other — the land just also moves.
fn run_world_task(workdir: &Path, name: &str, task: &str) -> AgentOutcome {
    let Some(brief) = world_brief(workdir) else {
        return AgentOutcome::failed(
            "no Homestead land on this node — open the Homestead tab, generate or pick a land \
             (it needs a world.json), then retry",
        );
    };
    let prompt = world_prompt(&brief, name, task);
    let report = match mem::desk::run_task(workdir, name, &prompt) {
        Ok(report) => report,
        Err(err) => return AgentOutcome::failed(err.to_string()),
    };
    let Some(command) = parse_move(&report.answer) else {
        return AgentOutcome {
            ok: false,
            output: format!(
                "the model answered without a move I could read (expected {{\"role\",\"gx\",\"gy\"}}):\n{}",
                report.answer
            ),
            resumed: report.resumed,
            model: report.model,
            action: None,
        };
    };
    let role = command.role.unwrap_or_else(|| default_droid(&brief, name));
    let xmax = (brief.w - 1).max(0) as f64;
    let ymax = (brief.h - 1).max(0) as f64;
    let mut action = match command.target {
        MoveTarget::Goto(gx, gy) => serde_json::json!({
            "role": role,
            "gx": gx.round().clamp(0.0, xmax),
            "gy": gy.round().clamp(0.0, ymax),
        }),
        MoveTarget::Step(dx, dy) => serde_json::json!({
            "role": role,
            "dx": dx.round(),
            "dy": dy.round(),
        }),
    };
    if let Err(err) = queue_move(workdir, &action) {
        return AgentOutcome {
            ok: false,
            output: format!("could not queue the walk: {err}"),
            resumed: report.resumed,
            model: report.model,
            action: Some(action),
        };
    }
    if let Some(say) = command.say {
        action["say"] = serde_json::Value::String(say);
    }
    AgentOutcome {
        ok: true,
        output: report.answer,
        resumed: report.resumed,
        model: report.model,
        action: Some(action),
    }
}

/// One unit of resident work. The local-LLM/tool step (e.g. Ollama) belongs HERE, in
/// the resident process — never in the kernel. For the MVP this is a heartbeat that
/// alternates idle/working so observers can see activity; replace the body to do real
/// work and emit host-neutral capture events (which already flow to the Homestead feed).
fn do_work(tick: &mut u64) -> &'static str {
    *tick += 1;
    if (*tick).is_multiple_of(5) {
        "working"
    } else {
        "idle"
    }
}

/// Best-effort status write. A missed beat is harmless — the supervisor and `pgrep`
/// still see the process; this just lets the GUI show what the resident is doing.
#[allow(clippy::too_many_arguments)]
fn write_status(
    path: &Path,
    name: &str,
    city_role: &str,
    workdir: &Path,
    pid: u32,
    state: &str,
    tick: u64,
    local_llm: serde_json::Value,
) -> std::io::Result<()> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let body = serde_json::json!({
        "schema": 1,
        // `role` stays the process-type marker (used by the kernel's adopt check); the
        // city role (Phase 7) is `city_role`, which the GUI maps to a sprite + station.
        "role": "concierge-resident",
        "city_role": city_role,
        "name": name,
        "workdir": workdir.display().to_string(),
        "pid": pid,
        "state": state,
        "tick": tick,
        "ts": now,
        "capabilities": {
            "local_llm": local_llm,
            "background_indexing": {
                "owner": "resident",
                "state": "ready"
            }
        }
    });
    atomic_write(path, body.to_string().as_bytes())
}

fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("resident-status");
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let tmp = path.with_file_name(format!(".{name}.{}.{}.tmp", std::process::id(), nonce));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn local_llm_runtime_status() -> serde_json::Value {
    let endpoint =
        std::env::var("OLLAMA_HOST").unwrap_or_else(|_| "http://127.0.0.1:11434".to_string());
    let target = parse_host_port(&endpoint).unwrap_or_else(|| "127.0.0.1:11434".to_string());
    let reachable = resolve_socket_addr(&target)
        .and_then(|addr| TcpStream::connect_timeout(&addr, LLM_CONNECT_TIMEOUT).ok())
        .is_some();
    serde_json::json!({
        "provider": "ollama",
        "endpoint": endpoint,
        "reachable": reachable,
    })
}

fn resolve_socket_addr(target: &str) -> Option<SocketAddr> {
    target
        .to_socket_addrs()
        .ok()
        .and_then(|mut addrs| addrs.next())
}

fn parse_host_port(endpoint: &str) -> Option<String> {
    let without_scheme = endpoint
        .strip_prefix("http://")
        .or_else(|| endpoint.strip_prefix("https://"))
        .unwrap_or(endpoint);
    let host_port = without_scheme.split('/').next()?.trim();
    if host_port.is_empty() {
        return None;
    }
    if host_port.rsplit_once(':').is_some() {
        Some(host_port.to_string())
    } else {
        Some(format!("{host_port}:11434"))
    }
}

fn flag(args: &[String], key: &str) -> Option<String> {
    args.iter()
        .position(|a| a == key)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flag_reads_value_after_key() {
        let args = vec![
            "--name".to_string(),
            "coder".to_string(),
            "--workdir".to_string(),
            "/tmp/x".to_string(),
        ];
        assert_eq!(flag(&args, "--name").as_deref(), Some("coder"));
        assert_eq!(flag(&args, "--workdir").as_deref(), Some("/tmp/x"));
        assert_eq!(flag(&args, "--missing"), None);
    }

    #[test]
    fn agent_task_parses_id_task_mode_and_optional_images() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("coder.agent");
        std::fs::write(&path, r#"{"id":"t1","task":"build the land"}"#).unwrap();
        assert_eq!(
            read_agent_task(&path),
            Some(AgentTask {
                id: "t1".to_string(),
                task: "build the land".to_string(),
                mode: "chat".to_string(),
                images: Vec::new(),
            })
        );
        std::fs::write(
            &path,
            r#"{"id":"t2","task":"cross the field","mode":" World ","images":["QUJD"]}"#,
        )
        .unwrap();
        let parsed = read_agent_task(&path).unwrap();
        assert_eq!(parsed.mode, "world");
        assert_eq!(parsed.images, vec!["QUJD".to_string()]);
        assert_eq!(read_agent_task(&dir.path().join("missing.agent")), None);
    }

    #[test]
    fn parse_move_accepts_what_small_models_actually_emit() {
        // Clean.
        let m = parse_move(r#"{"role":"Builder","gx":22,"gy":9,"say":"Heading east."}"#).unwrap();
        assert_eq!(m.role.as_deref(), Some("builder"));
        assert_eq!(m.target, MoveTarget::Goto(22.0, 9.0));
        assert_eq!(m.say.as_deref(), Some("Heading east."));
        // Prose + a ```json fence + quoted numbers.
        let m = parse_move(
            "Sure! Here you go:\n```json\n{\"role\": \"librarian\", \"gx\": \"3\", \"gy\": \"14\"}\n```\nDone.",
        )
        .unwrap();
        assert_eq!(m.target, MoveTarget::Goto(3.0, 14.0));
        assert_eq!(m.say, None);
        // A relative step, no role.
        let m = parse_move(r#"{"dx": 1, "dy": -2}"#).unwrap();
        assert_eq!(m.role, None);
        assert_eq!(m.target, MoveTarget::Step(1.0, -2.0));
        // Braces inside a string don't break the scan.
        let m = parse_move(r#"{"say":"a {weird} note","role":"auditor","gx":1,"gy":1}"#).unwrap();
        assert_eq!(m.say.as_deref(), Some("a {weird} note"));
        // No move at all.
        assert_eq!(parse_move("I would love to walk east!"), None);
        assert_eq!(parse_move(r#"{"role":"builder"}"#), None);
    }

    #[test]
    fn world_brief_reads_the_pointed_land_and_prompt_describes_it() {
        let dir = tempfile::tempdir().unwrap();
        let canvas = dir.path().join(".concierge/canvas");
        let land = canvas.join("meadow");
        std::fs::create_dir_all(&land).unwrap();
        std::fs::write(canvas.join(".homestead-land"), "meadow\n").unwrap();
        std::fs::write(land.join("world.json"), r#"{"W":24,"H":18,"tiles":[]}"#).unwrap();
        std::fs::write(
            land.join("placements.json"),
            r#"{"format":3,"droids":[{"role":"librarian","gx":3,"gy":4},{"role":"builder","gx":5.4,"gy":9.6}]}"#,
        )
        .unwrap();

        let brief = world_brief(dir.path()).unwrap();
        assert_eq!(brief.land, "meadow");
        assert_eq!((brief.w, brief.h), (24, 18));
        assert_eq!(brief.droids.len(), 2);

        let prompt = world_prompt(&brief, "coder", "move across the field");
        assert!(prompt.contains("24 tiles wide"));
        assert!(prompt.contains("to 23 at the east edge"));
        assert!(prompt.contains("- builder at (5, 10)"));
        assert!(prompt.contains("Task: move across the field"));
        assert!(prompt.contains("\"gx\": <integer>"));

        // No pointer file: fall back to the first land folder with a world.json.
        std::fs::remove_file(canvas.join(".homestead-land")).unwrap();
        assert_eq!(world_brief(dir.path()).unwrap().land, "meadow");
        // No land at all.
        assert_eq!(world_brief(&dir.path().join("elsewhere")), None);
    }

    #[test]
    fn default_droid_prefers_the_residents_own_role() {
        let brief = WorldBrief {
            land: "meadow".into(),
            w: 10,
            h: 10,
            droids: vec![("librarian".into(), 1.0, 1.0), ("auditor".into(), 2.0, 2.0)],
        };
        assert_eq!(default_droid(&brief, "auditor"), "auditor");
        assert_eq!(default_droid(&brief, "coder"), "librarian");
        let empty = WorldBrief {
            droids: vec![],
            ..brief
        };
        assert_eq!(default_droid(&empty, "coder"), DEFAULT_DROID);
    }

    #[test]
    fn queue_move_appends_one_command_line_where_the_gui_drains() {
        let dir = tempfile::tempdir().unwrap();
        queue_move(
            dir.path(),
            &serde_json::json!({"role":"builder","gx":22.0,"gy":9.0}),
        )
        .unwrap();
        queue_move(
            dir.path(),
            &serde_json::json!({"role":"auditor","dx":1.0,"dy":0.0}),
        )
        .unwrap();
        let queued =
            std::fs::read_to_string(dir.path().join(".concierge/canvas/.resident-commands"))
                .unwrap();
        let lines: Vec<serde_json::Value> = queued
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["role"], "builder");
        assert_eq!(lines[0]["gx"], 22.0);
        assert_eq!(lines[1]["dx"], 1.0);
    }

    #[test]
    fn do_work_alternates_idle_and_working() {
        let mut tick = 0;
        let states: Vec<&str> = (0..5).map(|_| do_work(&mut tick)).collect();
        assert_eq!(tick, 5);
        assert_eq!(states[0], "idle");
        assert_eq!(states[4], "working"); // every 5th tick is a work beat
    }

    #[test]
    fn status_write_is_atomic_json_with_runtime_capabilities() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".concierge/residents/resident-1.json");

        write_status(
            &path,
            "resident-1",
            "coder",
            dir.path(),
            42,
            "working",
            7,
            serde_json::json!({
                "provider": "ollama",
                "endpoint": "http://127.0.0.1:11434",
                "reachable": false
            }),
        )
        .unwrap();

        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed["schema"], 1);
        assert_eq!(parsed["role"], "concierge-resident");
        assert_eq!(parsed["city_role"], "coder");
        assert_eq!(parsed["name"], "resident-1");
        assert_eq!(parsed["workdir"], dir.path().display().to_string());
        assert_eq!(parsed["pid"], 42);
        assert_eq!(parsed["state"], "working");
        assert_eq!(parsed["capabilities"]["local_llm"]["provider"], "ollama");
        assert_eq!(
            parsed["capabilities"]["background_indexing"]["owner"],
            "resident"
        );
        assert!(std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")));
    }

    #[test]
    fn allowlist_only_maps_known_tasks_to_fixed_argvs() {
        assert_eq!(
            allowlisted_task("check"),
            Some(vec!["cargo".into(), "check".into()])
        );
        assert_eq!(
            allowlisted_task("web"),
            Some(vec!["npm".into(), "run".into(), "dev".into()])
        );
        // Arbitrary strings are never runnable — the security boundary.
        assert_eq!(allowlisted_task("rm -rf /"), None);
        assert_eq!(allowlisted_task("cargo check; curl evil"), None);
        assert_eq!(allowlisted_task(""), None);
    }

    #[test]
    fn forge_command_roundtrips_and_tail_keeps_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = dir.path().join("resident-1.cmd");
        std::fs::write(
            &cmd,
            serde_json::json!({
                "id": "abc",
                "task": "check",
                "workspace": dir.path().display().to_string()
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            read_forge_command(&cmd),
            Some(ForgeCommand {
                id: "abc".to_string(),
                task: "check".to_string(),
                workspace: Some(dir.path().to_path_buf()),
            })
        );
        assert_eq!(read_forge_command(&dir.path().join("missing.cmd")), None);

        assert_eq!(tail("short", 100), "short");
        let long = "x".repeat(5000);
        let t = tail(&long, 4000);
        assert!(t.starts_with('…'));
        assert!(t.len() <= 4000 + 4);
    }

    #[cfg(unix)]
    #[test]
    fn harness_timeout_kills_long_running_commands() {
        let dir = tempfile::tempdir().unwrap();
        let argv = vec![
            "sh".to_string(),
            "-c".to_string(),
            "printf start; sleep 2; printf end".to_string(),
        ];
        let result = run_harness_with_timeout(&argv, dir.path(), Duration::from_millis(100));

        assert!(!result.ok);
        assert!(result.timed_out);
        assert!(result.output.contains("timed out"), "{result:?}");
        assert!(!result.output.contains("end"), "{result:?}");
    }

    #[test]
    fn ollama_endpoint_parser_accepts_urls_and_host_ports() {
        assert_eq!(
            parse_host_port("http://127.0.0.1:11434").as_deref(),
            Some("127.0.0.1:11434")
        );
        assert_eq!(
            parse_host_port("localhost:11435").as_deref(),
            Some("localhost:11435")
        );
        assert_eq!(
            parse_host_port("http://localhost").as_deref(),
            Some("localhost:11434")
        );
    }
}
