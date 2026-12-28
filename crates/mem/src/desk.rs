//! The desk — a resident's headless seat at a session (AI-partner wiring, P2).
//!
//! `mem chat` hands a session to a human at a terminal; the desk hands the same
//! session to a resident process. Same store, same configured model roles, same
//! checkpoint discipline — no terminal. One call runs one task through a session
//! anchored at the node's workdir, so everything the agent thinks is recorded in
//! the content-addressed store exactly like a human turn (Prompt, ToolResult,
//! Response, Checkpoint), and the agent survives restarts by resuming its own
//! checkpoint chain on the next task.
//!
//! Isolation discipline: a desk session binds only names under
//! `resident/<name>` — its conversation head and its checkpoint pointer — so it
//! never contends with the human REPL's `conversation`/`latest` bindings or with
//! another resident's names. Blocks are content-addressed and append-only, so
//! concurrent writers are safe at the block layer; the name index stays the one
//! mutable seam (see `names.rs`), and the per-resident prefix keeps this
//! process's writes on its own keys.

use crate::blockstore::LocalBlocks;
use crate::config::{CONFIG_PATH, CheckpointConfig, Config, ModelConfig};
use crate::model::{self, Model};
use crate::names::NameIndex;
use crate::session::Session;
use crate::store::Store;
use crate::trace;
use std::path::Path;

/// What one desk task produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeskReport {
    /// The model's answer to the task (the full text also lives in the store
    /// as a `Response` node — this copy is for the caller's receipt).
    pub answer: String,
    /// Whether the session resumed this resident's previous checkpoint (false
    /// on the first task ever, or after the chain was pruned).
    pub resumed: bool,
    /// Which model answered, for the receipt.
    pub model: String,
}

/// The name this resident's conversation head is bound to.
pub fn conversation_name(resident: &str) -> String {
    format!("resident/{resident}")
}

/// The name this resident's checkpoint pointer is bound to — its private
/// `latest`, resumed at the start of every task.
pub fn checkpoint_name(resident: &str) -> String {
    format!("resident/{resident}/latest")
}

/// Run one task at the desk: load the node's config from
/// `<workdir>/.concierge/config.toml`, open the node's store, build the
/// configured model roles, resume this resident's checkpoint if one exists, and
/// run the task as one session turn. Blocking — call it from a worker thread.
pub fn run_task(workdir: &Path, resident: &str, task: &str) -> anyhow::Result<DeskReport> {
    run_task_with_images(workdir, resident, task, &[])
}

/// Run one task at the desk with optional base64 images (for vision models).
pub fn run_task_with_images(
    workdir: &Path,
    resident: &str,
    task: &str,
    images: &[String],
) -> anyhow::Result<DeskReport> {
    let mut cfg = Config::load_from(&workdir.join(CONFIG_PATH))?;
    // Anchor a relative store root at the workdir, not the process cwd — the
    // resident's cwd is wherever the kernel spawned it.
    if cfg.store.root.is_relative() {
        cfg.store.root = workdir.join(&cfg.store.root);
    }
    trace::set_verbosity(cfg.trace.verbosity);
    // The resident's own role first ([models.<name>], the Brain tab's per-resident
    // pick), then the shared [models.concierge], then the Brain tab's engine. So one
    // node can give coder the heavyweight and clerk the light model, while residents
    // without a pick keep following the shared setting.
    let concierge_cfg = match cfg
        .models
        .role(resident)
        .or_else(|| cfg.models.role("concierge"))
    {
        Some(role) => role.clone(),
        None => brain_fallback(&workdir.join(CONFIG_PATH))?,
    };
    let concierge = model::build(&concierge_cfg)?;
    let worker = match cfg.models.role("worker") {
        Some(role) => Some(model::build(role)?),
        None => None,
    };
    let cleanup = match cfg.models.role("cleanup") {
        Some(role) => Some(model::build(role)?),
        None => None,
    };
    run_task_with(
        &cfg, workdir, resident, task, images, concierge, worker, cleanup,
    )
}

/// Without an explicit `[models.concierge]`, follow the Brain tab. The Concierge keeps the
/// user's engine + active model under `[brain]` in the same file; when that engine is
/// Ollama (port 11434) the desk can use the very same model, so picking a model in one
/// place drives the residents too. Anything else is a clear error — a resident quietly
/// falling back to a model that isn't installed just surfaces as a 404 from Ollama.
fn brain_fallback(config_path: &Path) -> anyhow::Result<ModelConfig> {
    let raw: toml::Value = std::fs::read_to_string(config_path)
        .ok()
        .and_then(|text| toml::from_str(&text).ok())
        .unwrap_or_else(|| toml::Value::Table(toml::Table::new()));
    let brain = raw.get("brain");
    let name = brain
        .and_then(|brain| brain.get("active_model"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let url = brain
        .and_then(|brain| brain.get("engine_base_url"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .unwrap_or("");
    match name {
        Some(name) if url.contains(":11434") => Ok(ModelConfig {
            provider: "ollama".to_string(),
            // Ollama's OpenAI-compatible base is `…:11434/v1`; its native API is the root.
            host: url
                .trim_end_matches('/')
                .trim_end_matches("/v1")
                .to_string(),
            name: name.to_string(),
            api_key_env: None,
        }),
        _ => anyhow::bail!(
            "no model configured for residents: add [models.concierge] (provider, host, name) \
             to .concierge/config.toml, or pick an Ollama model in the Brain tab"
        ),
    }
}

/// The desk with the models injected — the seam `run_task` and the tests share.
#[allow(clippy::too_many_arguments)]
fn run_task_with(
    cfg: &Config,
    workdir: &Path,
    resident: &str,
    task: &str,
    images: &[String],
    concierge: Box<dyn Model>,
    worker: Option<Box<dyn Model>>,
    cleanup: Option<Box<dyn Model>>,
) -> anyhow::Result<DeskReport> {
    let model_name = concierge.name().to_string();
    let checkpoint = checkpoint_name(resident);

    let blocks = LocalBlocks::new(cfg.blocks_dir());
    let names = NameIndex::load(cfg.names_path())?;
    let store = Store::new(blocks, names);

    let mut session = Session::new(store, concierge, conversation_name(resident))
        .with_workspace_root(workdir)
        .with_checkpoints(CheckpointConfig {
            name: checkpoint.clone(),
            ..cfg.checkpoint.clone()
        })
        .with_verifier(cfg.verify.clone());
    if let Some(worker) = worker {
        session = session.with_worker(worker);
    }
    if let Some(cleanup) = cleanup {
        session = session.with_cleanup(cleanup);
    }

    // Continuity: pick the conversation back up where the last task left it. A
    // miss is normal (first task, or the chain was GC'd) — start fresh.
    let resumed = session.resume_from_checkpoint(&checkpoint).is_ok();

    let answer = if images.is_empty() {
        session.turn(task)?
    } else {
        session.turn_with_images(task, images)?
    };

    // Auto-checkpointing (on by default) already snapshotted the turn. If the
    // node's config turned it off, snapshot explicitly — without a checkpoint
    // the next task cannot resume, and desk continuity is the whole point.
    if !cfg.checkpoint.auto {
        session.checkpoint("desk", &checkpoint)?;
    }

    Ok(DeskReport {
        answer,
        resumed,
        model: model_name,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// A model that always answers the same thing — enough to drive the desk.
    struct StubModel(&'static str);

    impl Model for StubModel {
        fn complete(&self, _prompt: &str) -> anyhow::Result<String> {
            Ok(self.0.to_string())
        }
        fn name(&self) -> &str {
            "stub"
        }
    }

    fn cfg_at(workdir: &Path) -> Config {
        let mut cfg = Config::default();
        cfg.store.root = workdir.join(".concierge");
        cfg
    }

    #[test]
    fn first_task_starts_fresh_and_binds_resident_names() {
        let dir = TempDir::new().unwrap();
        let cfg = cfg_at(dir.path());

        let report = run_task_with(
            &cfg,
            dir.path(),
            "coder",
            "hello",
            &[],
            Box::new(StubModel("hi from the desk")),
            None,
            None,
        )
        .unwrap();

        assert_eq!(report.answer, "hi from the desk");
        assert_eq!(report.model, "stub");
        assert!(!report.resumed, "no checkpoint existed yet");

        // The session's names landed under the resident prefix, nowhere else.
        let names = NameIndex::load(cfg.names_path()).unwrap();
        let bound: Vec<&str> = names.iter().map(|(name, _)| name).collect();
        assert!(bound.contains(&"resident/coder"));
        assert!(bound.contains(&"resident/coder/latest"));
        assert!(!bound.contains(&"latest"));
        assert!(!bound.contains(&"conversation"));
    }

    #[test]
    fn second_task_resumes_the_first_ones_checkpoint() {
        let dir = TempDir::new().unwrap();
        let cfg = cfg_at(dir.path());

        let first = run_task_with(
            &cfg,
            dir.path(),
            "coder",
            "task one",
            &[],
            Box::new(StubModel("one")),
            None,
            None,
        )
        .unwrap();
        assert!(!first.resumed);

        let second = run_task_with(
            &cfg,
            dir.path(),
            "coder",
            "task two",
            &[],
            Box::new(StubModel("two")),
            None,
            None,
        )
        .unwrap();
        assert!(second.resumed, "the desk resumes its own checkpoint chain");
        assert_eq!(second.answer, "two");
    }

    #[test]
    fn brain_fallback_follows_the_brain_tab_only_when_it_is_ollama() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");

        // No [models.concierge], Brain tab on Ollama: use its model, at the native API root.
        std::fs::write(
            &path,
            "[brain]\nengine_base_url = \"http://localhost:11434/v1\"\nactive_model = \"gemma4:e4b-mlx\"\n",
        )
        .unwrap();
        let cfg = brain_fallback(&path).unwrap();
        assert_eq!(cfg.provider, "ollama");
        assert_eq!(cfg.host, "http://localhost:11434");
        assert_eq!(cfg.name, "gemma4:e4b-mlx");

        // Brain tab on some other engine: refuse loudly rather than guess.
        std::fs::write(
            &path,
            "[brain]\nengine_base_url = \"http://localhost:8000\"\nactive_model = \"x\"\n",
        )
        .unwrap();
        assert!(brain_fallback(&path).is_err());

        // Nothing configured at all: same.
        std::fs::write(&path, "[store]\nroot = \".concierge\"\n").unwrap();
        assert!(brain_fallback(&path).is_err());
    }

    #[test]
    fn residents_keep_separate_desks() {
        let dir = TempDir::new().unwrap();
        let cfg = cfg_at(dir.path());

        run_task_with(
            &cfg,
            dir.path(),
            "coder",
            "coder task",
            &[],
            Box::new(StubModel("a")),
            None,
            None,
        )
        .unwrap();
        let clerk = run_task_with(
            &cfg,
            dir.path(),
            "clerk",
            "clerk task",
            &[],
            Box::new(StubModel("b")),
            None,
            None,
        )
        .unwrap();

        // The clerk shares the store but not the coder's conversation.
        assert!(!clerk.resumed, "another resident's checkpoint is not ours");
        let names = NameIndex::load(cfg.names_path()).unwrap();
        let bound: Vec<&str> = names.iter().map(|(name, _)| name).collect();
        assert!(bound.contains(&"resident/coder/latest"));
        assert!(bound.contains(&"resident/clerk/latest"));
    }
}
