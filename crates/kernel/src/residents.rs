//! Resident supervision — Homestead Phase 2.
//!
//! The kernel is already the long-lived, GUI-independent daemon, so it is the right
//! place to keep residents alive. This mirrors `client::ensure_running`'s lifecycle for
//! the kernel itself, applied to resident processes: find-or-spawn, then restart on
//! crash with backoff. The kernel stays **thin** — it spawns and watches OS processes
//! and runs no inference loop; all model/tool work lives inside the resident process.
//!
//! Phase 7 makes this a real city: one supervised process per role
//! (Coder/Designer/Auditor/Clerk) via `roster()`, each find-or-spawned and restarted on
//! its own watcher thread — so one resident crashing or grinding never stalls the others.
//! The roster is right-sizable per node via `CONCIERGE_RESIDENT_ROSTER`.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const RESIDENT_BIN_ENV: &str = "CONCIERGE_RESIDENT_BIN";
#[cfg(windows)]
const RESIDENT_BIN_NAME: &str = "concierge-resident.exe";
#[cfg(not(windows))]
const RESIDENT_BIN_NAME: &str = "concierge-resident";

/// The default city roster (Phase 7): one supervised resident per role. Each runs as
/// its own OS process with its own status/inbox, so one crashing or grinding never
/// stalls the others or the world.
const DEFAULT_ROSTER: &[&str] = &["coder", "designer", "auditor", "clerk"];

/// Env override to right-size the city on low-power nodes (a node can't host four local
/// models at once). Comma-separated names, e.g. `CONCIERGE_RESIDENT_ROSTER=coder` runs a
/// single resident. Empty/unset → the default four. `CONCIERGE_NO_RESIDENTS=1` disables all.
const RESIDENT_ROSTER_ENV: &str = "CONCIERGE_RESIDENT_ROSTER";

/// The roster to supervise: the env override when set, else the default four roles.
fn roster() -> Vec<String> {
    parse_roster(std::env::var(RESIDENT_ROSTER_ENV).ok().as_deref())
}

/// Parse a roster spec: trimmed, **validated**, de-duplicated names; falls back to the
/// default four when the input is absent or yields no valid name. Pure, so it's
/// unit-testable without touching process-global env.
fn parse_roster(value: Option<&str>) -> Vec<String> {
    if let Some(value) = value {
        let mut names: Vec<String> = Vec::new();
        for raw in value.split(',') {
            let name = raw.trim();
            // Unsafe names (path separators, `..`, odd chars) are dropped, not just trimmed —
            // a roster name becomes a status filename and the resident's `--name`.
            if is_safe_resident_name(name) && !names.iter().any(|existing| existing == name) {
                names.push(name.to_string());
            }
        }
        if !names.is_empty() {
            return names;
        }
    }
    DEFAULT_ROSTER.iter().map(|role| role.to_string()).collect()
}

/// A roster name is used to build a status filename and is passed as the resident's
/// `--name`, so restrict it to safe characters — no path separators, no `..`, no traversal.
/// Mirrors the GUI forge route's `is_safe_resident_name` (crates/gui/src/mutations.rs).
fn is_safe_resident_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

const BACKOFF_MIN: Duration = Duration::from_millis(500);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
const ADOPT_POLL: Duration = Duration::from_secs(2);
const STATUS_STALE_AFTER: Duration = Duration::from_secs(15);
/// A run shorter than this is treated as a crash loop (back off); longer resets backoff.
const HEALTHY_RUN: Duration = Duration::from_secs(10);

/// Set once the kernel is shutting down: watcher threads stop restarting, so a
/// resident killed on the way out is not immediately spawned again.
static STOPPING: AtomicBool = AtomicBool::new(false);

/// The live child of each watcher thread, by roster name. A thread parks in
/// `child.wait()` and so cannot be asked to kill its own child, and the PID is all
/// [`stop_all`] needs — the entries are kept here rather than in the thread.
static CHILDREN: LazyLock<Mutex<HashMap<String, u32>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn remember_child(name: &str, pid: u32) {
    if let Ok(mut children) = CHILDREN.lock() {
        children.insert(name.to_string(), pid);
    }
}

fn forget_child(name: &str) {
    if let Ok(mut children) = CHILDREN.lock() {
        children.remove(name);
    }
}

/// Stop every supervised resident. Called from the kernel's shutdown path: without it
/// the residents outlive the only process that supervises them, and survive as orphans
/// that nothing will ever restart or reap. Closing the GUI still leaves them running —
/// the kernel is deliberately the long-lived, GUI-independent daemon — but the kernel
/// going away now takes its city with it.
pub fn stop_all() {
    STOPPING.store(true, Ordering::SeqCst);
    let pids: Vec<(String, u32)> = match CHILDREN.lock() {
        Ok(children) => children.iter().map(|(n, p)| (n.clone(), *p)).collect(),
        Err(_) => return,
    };
    for (name, pid) in pids {
        if terminate(pid) {
            eprintln!("kernel: resident '{name}' (pid {pid}) stopped");
        }
        forget_child(&name);
    }
}

/// Ask a resident process to go away. Best-effort: a resident that has already exited
/// is not an error, and shutdown must not block on one that refuses.
#[cfg(unix)]
fn terminate(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe { libc::kill(pid as i32, libc::SIGTERM) == 0 }
}

#[cfg(windows)]
fn terminate(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // `/T` takes the resident's own children with it; `/F` because a console-less
    // background process has no window to receive a polite close. Mirrors the way
    // `process_alive` shells out to `tasklist`.
    let mut command = Command::new("taskkill");
    command.args(["/PID", &pid.to_string(), "/T", "/F"]);
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    command
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResidentStatus {
    role: String,
    name: String,
    pid: u32,
    ts: u64,
    workdir: String,
}

/// Start the resident supervisor: one watcher thread per resident. No-op (with a note)
/// when the binary isn't found, or when `CONCIERGE_NO_RESIDENTS=1` is set.
pub fn spawn_supervisor() {
    if std::env::var_os("CONCIERGE_NO_RESIDENTS").is_some() {
        return;
    }
    let Some(bin) = resident_binary_path() else {
        eprintln!("kernel: concierge-resident binary not found; residents disabled");
        return;
    };
    let workdir = concierge_kernel::workdir();
    for name in roster() {
        let bin = bin.clone();
        let workdir = workdir.clone();
        std::thread::spawn(move || supervise_one(&bin, &workdir, &name));
    }
}

/// Spawn the resident, wait for it, and restart on exit. Backoff grows on crash loops
/// and resets after a healthy run, so a resident that can't start can't peg the CPU.
fn supervise_one(bin: &Path, workdir: &Path, name: &str) {
    let mut backoff = BACKOFF_MIN;
    loop {
        if STOPPING.load(Ordering::SeqCst) {
            return;
        }
        if existing_resident_is_adoptable(workdir, name, now_unix()) {
            std::thread::sleep(ADOPT_POLL);
            continue;
        }

        let started = Instant::now();
        match spawn_resident(bin, workdir, name) {
            Ok(mut child) => {
                eprintln!("kernel: resident '{name}' up (pid {})", child.id());
                remember_child(name, child.id());
                let _ = child.wait();
                forget_child(name);
                if STOPPING.load(Ordering::SeqCst) {
                    return;
                }
                if started.elapsed() >= HEALTHY_RUN {
                    backoff = BACKOFF_MIN;
                } else {
                    backoff = (backoff * 2).min(BACKOFF_MAX);
                }
                eprintln!(
                    "kernel: resident '{name}' exited after {:?}; restarting in {:?}",
                    started.elapsed(),
                    backoff
                );
            }
            Err(error) => {
                eprintln!("kernel: failed to spawn resident '{name}': {error}");
                backoff = (backoff * 2).min(BACKOFF_MAX);
            }
        }
        std::thread::sleep(backoff);
    }
}

fn spawn_resident(bin: &Path, workdir: &Path, name: &str) -> std::io::Result<Child> {
    let mut command = Command::new(bin);
    command
        .arg("--name")
        .arg(name)
        // In the default city the name *is* the role; passed explicitly so a future
        // multi-instance roster (e.g. `coder-1`, `coder-2`) can still carry one role.
        .arg("--role")
        .arg(name)
        .arg("--workdir")
        .arg(workdir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW. A supervised resident is a background process, but on
        // Windows a console subsystem binary spawned without this flag gets its own
        // console window — one empty window per roster entry, reopened by the restart
        // loop as fast as they are closed. The kernel itself is spawned with the
        // equivalent care in `kernel-client` (DETACHED_PROCESS); residents want
        // CREATE_NO_WINDOW instead, so they stay children this process can stop.
        command.creation_flags(0x0800_0000);
    }
    command.spawn()
}

/// Locate the `concierge-resident` binary: an explicit env override, otherwise next to
/// the running kernel, with a release→debug fallback for dev builds (mirrors the way the
/// kernel-client locates the kernel binary).
fn resident_binary_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(RESIDENT_BIN_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
    {
        if path.exists() {
            return Some(path);
        }
        eprintln!(
            "kernel: {RESIDENT_BIN_ENV} points at missing binary {}; residents disabled",
            path.display()
        );
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let mut candidates = vec![dir.join(RESIDENT_BIN_NAME)];
    if dir.file_name().and_then(|name| name.to_str()) == Some("release") {
        if let Some(target_dir) = dir.parent() {
            candidates.push(target_dir.join("debug").join(RESIDENT_BIN_NAME));
        }
    }
    candidates.into_iter().find(|path| path.exists())
}

fn status_path(workdir: &Path, name: &str) -> PathBuf {
    workdir
        .join(".concierge")
        .join("residents")
        .join(format!("{name}.json"))
}

fn existing_resident_is_adoptable(workdir: &Path, name: &str, now: u64) -> bool {
    let Some(status) = read_resident_status(&status_path(workdir, name)) else {
        return false;
    };
    status.role == "concierge-resident"
        && status.name == name
        && status.workdir == workdir.display().to_string()
        && resident_status_is_fresh(&status, now)
        && process_alive(status.pid)
}

fn read_resident_status(path: &Path) -> Option<ResidentStatus> {
    let body = fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&body).ok()?;
    Some(ResidentStatus {
        role: value.get("role")?.as_str()?.to_string(),
        name: value.get("name")?.as_str()?.to_string(),
        pid: value.get("pid")?.as_u64()?.try_into().ok()?,
        ts: value.get("ts")?.as_u64()?,
        workdir: value.get("workdir")?.as_str()?.to_string(),
    })
}

fn resident_status_is_fresh(status: &ResidentStatus, now: u64) -> bool {
    now.saturating_sub(status.ts) <= STATUS_STALE_AFTER.as_secs()
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let pid = pid.to_string();
    let output = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .output();
    output
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).contains(&pid))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_status(workdir: &Path, name: &str, pid: u32, ts: u64) {
        write_status_with_role(workdir, name, "concierge-resident", workdir, pid, ts);
    }

    fn write_status_with_role(
        status_workdir: &Path,
        name: &str,
        role: &str,
        claimed_workdir: &Path,
        pid: u32,
        ts: u64,
    ) {
        let path = status_path(status_workdir, name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            path,
            serde_json::json!({
                "name": name,
                "role": role,
                "pid": pid,
                "state": "idle",
                "tick": 1,
                "ts": ts,
                "workdir": claimed_workdir.display().to_string()
            })
            .to_string(),
        )
        .unwrap();
    }

    #[test]
    fn roster_defaults_to_four_roles_and_honours_a_trimmed_deduped_override() {
        // Default city: one resident per role.
        let default: Vec<String> = DEFAULT_ROSTER.iter().map(|role| role.to_string()).collect();
        assert_eq!(parse_roster(None), default);
        assert_eq!(parse_roster(Some("")), default);
        assert_eq!(parse_roster(Some("   ")), default);
        assert_eq!(parse_roster(Some(", ,")), default);
        // Override: trimmed, de-duplicated, order preserved (right-size a low-power node).
        assert_eq!(parse_roster(Some("coder")), vec!["coder".to_string()]);
        assert_eq!(
            parse_roster(Some(" coder , auditor ,coder")),
            vec!["coder".to_string(), "auditor".to_string()]
        );

        // Unsafe names (path separators / traversal / odd chars) are dropped; valid ones kept.
        assert_eq!(
            parse_roster(Some("../etc, coder, a/b, c\\d, ok_1")),
            vec!["coder".to_string(), "ok_1".to_string()]
        );
        // An all-unsafe override yields nothing valid → fall back to the default roster.
        assert_eq!(parse_roster(Some("../x, a/b, ..")), default);
    }

    #[test]
    fn safe_resident_name_rejects_traversal_and_separators() {
        assert!(is_safe_resident_name("coder"));
        assert!(is_safe_resident_name("coder-1"));
        assert!(is_safe_resident_name("coder_1"));
        assert!(!is_safe_resident_name(""));
        assert!(!is_safe_resident_name(".."));
        assert!(!is_safe_resident_name("../etc/passwd"));
        assert!(!is_safe_resident_name("a/b"));
        assert!(!is_safe_resident_name("a\\b"));
        assert!(!is_safe_resident_name("a.b"));
        assert!(!is_safe_resident_name(&"x".repeat(65)));
    }

    #[test]
    fn fresh_live_status_is_adopted_instead_of_spawned() {
        let dir = tempfile::tempdir().unwrap();
        let now = now_unix();
        write_status(dir.path(), "resident-1", std::process::id(), now);

        assert!(existing_resident_is_adoptable(
            dir.path(),
            "resident-1",
            now
        ));
    }

    #[test]
    fn stale_status_is_not_adopted() {
        let dir = tempfile::tempdir().unwrap();
        let now = now_unix();
        write_status(
            dir.path(),
            "resident-1",
            std::process::id(),
            now.saturating_sub(STATUS_STALE_AFTER.as_secs() + 1),
        );

        assert!(!existing_resident_is_adoptable(
            dir.path(),
            "resident-1",
            now
        ));
    }

    #[test]
    fn wrong_resident_name_is_not_adopted() {
        let dir = tempfile::tempdir().unwrap();
        let now = now_unix();
        write_status(dir.path(), "resident-2", std::process::id(), now);

        assert!(!existing_resident_is_adoptable(
            dir.path(),
            "resident-1",
            now
        ));
    }

    #[test]
    fn wrong_role_or_workdir_is_not_adopted() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let now = now_unix();
        write_status_with_role(
            dir.path(),
            "resident-1",
            "not-a-resident",
            dir.path(),
            std::process::id(),
            now,
        );
        assert!(!existing_resident_is_adoptable(
            dir.path(),
            "resident-1",
            now
        ));

        write_status_with_role(
            dir.path(),
            "resident-1",
            "concierge-resident",
            other.path(),
            std::process::id(),
            now,
        );
        assert!(!existing_resident_is_adoptable(
            dir.path(),
            "resident-1",
            now
        ));
    }
}
