//! Layer 3 — **Claude App (Claude Desktop)** harness adapter.
//!
//! Translates Claude Desktop application chat histories and session transcripts
//! into host-neutral Concierge [`Envelope`]s.
//!
//! Supports discovering chat sessions from `~/Library/Application Support/Claude` (macOS),
//! `%APPDATA%\Claude` (Windows), or `~/.config/Claude` (Linux), and injecting the UCP
//! Concierge server into `claude_desktop_config.json`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use concierge_adapter_jsonl::{ingest_envelopes, IngestReport};
use concierge_core::{Cid, CoreBinding, Envelope, Event, ImportedFrom, Reasoning, ReasoningSource};
use serde::{Deserialize, Serialize};

pub mod discovery;

const HOST_ID: &str = "claude-app";
const SOURCE_SYSTEM: &str = "claude-app";
const EPOCH: &str = "1970-01-01T00:00:00Z";

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ClaudeAppMessage {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default, rename = "sender")]
    pub role: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub content: Option<serde_json::Value>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub timestamp: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ClaudeAppConversation {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub uuid: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub chat_messages: Option<Vec<ClaudeAppMessage>>,
    #[serde(default)]
    pub messages: Option<Vec<ClaudeAppMessage>>,
    #[serde(default)]
    pub created_at: Option<String>,
}

struct Emit {
    session_id: String,
    project_id: Option<String>,
    seq: usize,
    out: Vec<Envelope>,
}

impl Emit {
    fn new(session_id: &str, project_id: Option<String>) -> Self {
        Self {
            session_id: session_id.to_string(),
            project_id,
            seq: 0,
            out: Vec::new(),
        }
    }

    fn push(&mut self, ts: &str, event: Event, reasoning: Option<Reasoning>) {
        let event_id = format!("{}#{}", self.session_id, self.seq);
        self.seq += 1;
        self.out.push(Envelope {
            host_id: HOST_ID.to_string(),
            session_id: self.session_id.clone(),
            project_id: self.project_id.clone(),
            event_id: Some(event_id.clone()),
            ts: ts.to_string(),
            imported_from: Some(ImportedFrom {
                source_system: SOURCE_SYSTEM.to_string(),
                original_id: event_id,
                original_ts: ts.to_string(),
            }),
            reasoning,
            event,
        });
    }
}

/// Translate raw Claude App messages into host-neutral Envelopes.
pub fn translate_messages(
    messages: &[ClaudeAppMessage],
    session_id: &str,
    project_id: Option<String>,
) -> Vec<Envelope> {
    let mut e = Emit::new(session_id, project_id);

    let initial_ts = messages
        .first()
        .and_then(|m| m.created_at.as_deref().or(m.timestamp.as_deref()))
        .unwrap_or(EPOCH);

    e.push(initial_ts, Event::SessionStarted { cwd: None }, None);

    for msg in messages {
        let ts = msg
            .created_at
            .as_deref()
            .or(msg.timestamp.as_deref())
            .unwrap_or(initial_ts);
        let role = msg.role.as_deref().unwrap_or("unknown");

        let mut thinking: Option<String> = None;

        // Process message content
        if let Some(content_val) = &msg.content {
            if let Some(blocks) = content_val.as_array() {
                for block in blocks {
                    let btype = block.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    match btype {
                        "text" => {
                            if let Some(txt) = block.get("text").and_then(|v| v.as_str()) {
                                if !txt.trim().is_empty() {
                                    if role == "human" || role == "user" {
                                        e.push(
                                            ts,
                                            Event::UserPrompt {
                                                text: txt.to_string(),
                                            },
                                            None,
                                        );
                                    } else {
                                        let reasoning_obj = thinking.take().map(|t| Reasoning {
                                            text: t,
                                            source: ReasoningSource::Thinking,
                                        });
                                        e.push(
                                            ts,
                                            Event::ModelResponse {
                                                text: txt.to_string(),
                                            },
                                            reasoning_obj,
                                        );
                                    }
                                }
                            }
                        }
                        "thinking" => {
                            if let Some(txt) = block.get("thinking").and_then(|v| v.as_str()) {
                                thinking = Some(txt.to_string());
                            }
                        }
                        "tool_use" => {
                            let tool = block
                                .get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("tool")
                                .to_string();
                            let args_json = block.get("input").map(|v| v.to_string());
                            e.push(ts, Event::ToolCallStarted { tool, args_json }, None);
                        }
                        "tool_result" => {
                            let tool = block
                                .get("name")
                                .or_else(|| block.get("tool_use_id"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("tool")
                                .to_string();
                            let is_error = block
                                .get("is_error")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            let result_json = block.get("content").map(|v| {
                                if v.is_string() {
                                    v.as_str().unwrap().to_string()
                                } else {
                                    v.to_string()
                                }
                            });
                            e.push(
                                ts,
                                Event::ToolCallFinished {
                                    tool,
                                    ok: !is_error,
                                    result_json,
                                },
                                None,
                            );
                        }
                        _ => {}
                    }
                }
            } else if let Some(txt) = content_val.as_str() {
                if !txt.trim().is_empty() {
                    if role == "human" || role == "user" {
                        e.push(
                            ts,
                            Event::UserPrompt {
                                text: txt.to_string(),
                            },
                            None,
                        );
                    } else {
                        e.push(
                            ts,
                            Event::ModelResponse {
                                text: txt.to_string(),
                            },
                            None,
                        );
                    }
                }
            }
        } else if let Some(txt) = &msg.text {
            if !txt.trim().is_empty() {
                if role == "human" || role == "user" {
                    e.push(
                        ts,
                        Event::UserPrompt {
                            text: txt.to_string(),
                        },
                        None,
                    );
                } else {
                    e.push(
                        ts,
                        Event::ModelResponse {
                            text: txt.to_string(),
                        },
                        None,
                    );
                }
            }
        }
    }

    let final_ts = messages
        .last()
        .and_then(|m| m.created_at.as_deref().or(m.timestamp.as_deref()))
        .unwrap_or(initial_ts);
    e.push(final_ts, Event::SessionEnded, None);
    e.out
}

/// Translate a full Claude App conversation JSON into host-neutral Envelopes.
pub fn translate_conversation(conv: &ClaudeAppConversation, path: &Path) -> Vec<Envelope> {
    let sid = conv
        .id
        .clone()
        .or_else(|| conv.uuid.clone())
        .unwrap_or_else(|| {
            discovery::session_of(path).unwrap_or_else(|| "claude-app-session".to_string())
        });
    let project_id = conv.name.clone().or_else(|| conv.title.clone());
    let messages = conv
        .chat_messages
        .as_deref()
        .or_else(|| conv.messages.as_deref())
        .unwrap_or(&[]);
    translate_messages(messages, &sid, project_id)
}

/// Ingest a single Claude App session JSON file.
pub fn ingest_file<B: CoreBinding>(
    path: &Path,
    binding: &B,
    base_dir: &Path,
) -> std::io::Result<IngestReport> {
    let text = std::fs::read_to_string(path)?;
    let envelopes = if let Ok(conv) = serde_json::from_str::<ClaudeAppConversation>(&text) {
        translate_conversation(&conv, path)
    } else if let Ok(convs) = serde_json::from_str::<Vec<ClaudeAppConversation>>(&text) {
        convs
            .iter()
            .flat_map(|c| translate_conversation(c, path))
            .collect()
    } else if let Ok(msgs) = serde_json::from_str::<Vec<ClaudeAppMessage>>(&text) {
        let sid = discovery::session_of(path).unwrap_or_else(|| "claude-app-session".to_string());
        translate_messages(&msgs, &sid, None)
    } else {
        Vec::new()
    };

    let items = envelopes.into_iter().enumerate().map(|(i, e)| (i + 1, e));
    Ok(ingest_envelopes(
        items,
        binding,
        base_dir,
        IngestReport::default(),
    ))
}

/// Perform one capture pass over discovered Claude App sessions.
pub fn capture_once<B: CoreBinding>(
    lens: &mut HashMap<PathBuf, u64>,
    binding: &B,
    base_dir: &Path,
) -> Vec<Cid> {
    let mut captured = Vec::new();
    for session in discovery::discover() {
        let Ok(meta) = std::fs::metadata(&session.file) else {
            continue;
        };
        let len = meta.len();
        if lens.get(&session.file).copied() == Some(len) {
            continue;
        }
        let busy = meta
            .modified()
            .ok()
            .and_then(|m| m.elapsed().ok())
            .map(|since| since < std::time::Duration::from_secs(10))
            .unwrap_or(false);
        if busy {
            continue;
        }
        if let Ok(report) = ingest_file(&session.file, binding, base_dir) {
            captured.extend(report.record_cids);
        }
        lens.insert(session.file, len);
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    captured
}

/// Seed lens for discovered files to skip historical backfill on startup.
pub fn seed_lens(lens: &mut HashMap<PathBuf, u64>) {
    for session in discovery::discover() {
        if let Ok(meta) = std::fs::metadata(&session.file) {
            lens.insert(session.file, meta.len());
        }
    }
}

/// Perform a full historical ingest across all discovered Claude App sessions.
pub fn ingest_all<B: CoreBinding>(binding: &B, base_dir: &Path) -> usize {
    let mut total = 0usize;
    for session in discovery::discover() {
        if let Ok(report) = ingest_file(&session.file, binding, base_dir) {
            total += report.events;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    total
}

/// Automatically configure UCP as an MCP server for the Claude Desktop application.
pub fn setup_claude_desktop_mcp() -> std::io::Result<bool> {
    if let Some(config_path) = discovery::claude_desktop_config_path() {
        discovery::ensure_mcp_config(&config_path)
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "Claude Desktop config path could not be resolved",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_claude_app_conversation() {
        let text = r#"{
            "id": "chat-999",
            "name": "Project Alpha",
            "chat_messages": [
                {
                    "sender": "human",
                    "created_at": "2026-10-07T10:00:00Z",
                    "text": "How do I build the project?"
                },
                {
                    "sender": "assistant",
                    "created_at": "2026-10-07T10:00:05Z",
                    "content": [
                        {"type": "thinking", "thinking": "Analyze cargo files"},
                        {"type": "text", "text": "Run `cargo build`."},
                        {"type": "tool_use", "name": "cargo", "input": {"cmd": "check"}}
                    ]
                },
                {
                    "sender": "human",
                    "created_at": "2026-10-07T10:00:10Z",
                    "content": [
                        {"type": "tool_result", "name": "cargo", "content": "Ok", "is_error": false}
                    ]
                }
            ]
        }"#;

        let conv: ClaudeAppConversation = serde_json::from_str(text).unwrap();
        let path = Path::new("/tmp/test_session.json");
        let envs = translate_conversation(&conv, path);

        assert_eq!(envs.len(), 6); // SessionStarted + UserPrompt + ModelResponse(with reasoning) + ToolCallStarted + ToolCallFinished + SessionEnded
        assert!(matches!(envs[0].event, Event::SessionStarted { .. }));
        assert_eq!(envs[1].project_id.as_deref(), Some("Project Alpha"));
        assert!(
            matches!(&envs[1].event, Event::UserPrompt { text } if text == "How do I build the project?")
        );

        let resp = &envs[2];
        assert!(
            matches!(&resp.event, Event::ModelResponse { text } if text == "Run `cargo build`.")
        );
        assert_eq!(
            resp.reasoning.as_ref().map(|r| r.text.as_str()),
            Some("Analyze cargo files")
        );

        assert!(matches!(&envs[3].event, Event::ToolCallStarted { tool, .. } if tool == "cargo"));
        assert!(
            matches!(&envs[4].event, Event::ToolCallFinished { tool, ok, .. } if tool == "cargo" && *ok)
        );
        assert!(matches!(envs[5].event, Event::SessionEnded));
    }
}
