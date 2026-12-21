//! Locate Claude App (Claude Desktop) on-disk session logs, configuration, and MCP settings.
//!
//! Claude Desktop stores its configuration in `claude_desktop_config.json` and session histories
//! in its application support directory (`~/Library/Application Support/Claude` on macOS,
//! `%APPDATA%\Claude` on Windows, and `~/.config/Claude` on Linux).

use std::path::{Path, PathBuf};

const MAX_DEPTH: usize = 4;

/// Discovered Claude App session file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeAppSession {
    /// Absolute path to the session file or SQLite database.
    pub file: PathBuf,
    /// Number of sessions (defaults to 1 per file).
    pub session_count: usize,
}

/// The user's home directory.
pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Locate the Claude App configuration & data directory for a given home directory.
pub fn claude_app_config_dir_in(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Claude")
    } else if cfg!(target_os = "windows") {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData/Roaming"))
            .join("Claude")
    } else {
        home.join(".config/Claude")
    }
}

/// Default system path to the Claude App data directory.
pub fn claude_app_config_dir() -> Option<PathBuf> {
    home_dir().map(|h| claude_app_config_dir_in(&h))
}

/// Default system path to `claude_desktop_config.json`.
pub fn claude_desktop_config_path() -> Option<PathBuf> {
    claude_app_config_dir().map(|dir| dir.join("claude_desktop_config.json"))
}

/// Scan roots: system default directories plus `CONCIERGE_CLAUDE_APP_ROOTS` override.
pub fn scan_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(dir) = claude_app_config_dir() {
        roots.push(dir);
    }
    if let Some(extra) = std::env::var_os("CONCIERGE_CLAUDE_APP_ROOTS") {
        for part in extra.to_string_lossy().split(':') {
            let part = part.trim();
            if !part.is_empty() {
                roots.push(PathBuf::from(part));
            }
        }
    }
    roots
}

/// Extract session ID from path.
pub fn session_of(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    if stem != "history" && stem != "conversations" && stem != "ui_messages" {
        Some(stem.to_string())
    } else {
        let parent = path.parent()?;
        Some(parent.file_name()?.to_str()?.to_string())
    }
}

fn scan(root: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_dir() {
            if depth < MAX_DEPTH {
                scan(&path, depth + 1, out);
            }
        } else if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if name == "history.json"
                || name == "conversations.json"
                || name.ends_with("_session.json")
                || name.ends_with(".jsonl")
                || (path.extension().and_then(|e| e.to_str()) == Some("json")
                    && !name.ends_with("config.json"))
            {
                out.push(path);
            }
        }
    }
}

/// Discover all Claude App session files.
pub fn discover() -> Vec<ClaudeAppSession> {
    let mut files = Vec::new();
    for root in scan_roots() {
        scan(&root, 0, &mut files);
    }
    files.sort();
    files.dedup();
    files
        .into_iter()
        .map(|file| ClaudeAppSession {
            file,
            session_count: 1,
        })
        .collect()
}

pub fn total_sessions(sessions: &[ClaudeAppSession]) -> usize {
    sessions.iter().map(|s| s.session_count).sum()
}

/// Ensure the UCP Concierge MCP server is configured in `claude_desktop_config.json`.
pub fn ensure_mcp_config(config_file: &Path) -> std::io::Result<bool> {
    let mut root: serde_json::Value = if config_file.exists() {
        let text = std::fs::read_to_string(config_file)?;
        serde_json::from_str(&text).unwrap_or_else(|_| serde_json::json!({}))
    } else {
        serde_json::json!({})
    };

    if !root.is_object() {
        root = serde_json::json!({});
    }

    let obj = root.as_object_mut().unwrap();
    let mcp_servers = obj
        .entry("mcpServers")
        .or_insert_with(|| serde_json::json!({}));

    if !mcp_servers.is_object() {
        *mcp_servers = serde_json::json!({});
    }

    let concierge_server = serde_json::json!({
        "command": "concierge-plugin",
        "args": ["mcp", "serve", "--write"]
    });

    let mcp_obj = mcp_servers.as_object_mut().unwrap();
    if mcp_obj.get("concierge") != Some(&concierge_server) {
        mcp_obj.insert("concierge".to_string(), concierge_server);
        if let Some(parent) = config_file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let pretty = serde_json::to_string_pretty(&root)?;
        std::fs::write(config_file, pretty)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_claude_app_session_files() {
        let dir = tempfile::tempdir().unwrap();
        let conv_file = dir.path().join("conversations.json");
        std::fs::write(&conv_file, "[]").unwrap();
        let hist_file = dir.path().join("history.json");
        std::fs::write(&hist_file, "[]").unwrap();

        let mut out = Vec::new();
        scan(dir.path(), 0, &mut out);
        assert!(out.contains(&conv_file));
        assert!(out.contains(&hist_file));
    }

    #[test]
    fn ensures_mcp_config_registers_concierge() {
        let dir = tempfile::tempdir().unwrap();
        let config_file = dir.path().join("claude_desktop_config.json");

        let updated = ensure_mcp_config(&config_file).unwrap();
        assert!(updated);

        let content = std::fs::read_to_string(&config_file).unwrap();
        assert!(content.contains("\"concierge\""));
        assert!(content.contains("\"concierge-plugin\""));

        // Idempotent second run
        let updated2 = ensure_mcp_config(&config_file).unwrap();
        assert!(!updated2);
    }
}
