//! Importers for chats other programs have saved: a ChatGPT data export, an AutoGPT run,
//! an OpenHands trajectory and Claude Cowork transcripts.
//!
//! Each reads the program's own files and never writes to them, calls nothing over the
//! network and touches no keys. Every envelope carries where it came from and a stable id,
//! so importing the same file again writes the same records.
//!
//! `concierge-plugin import chatgpt|autogpt|openhands|cowork <path>`

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use concierge_core::{utc_time, Envelope, Event, ImportedFrom, Reasoning, ReasoningSource};
use serde_json::{Map, Value};

use crate::Importer;

const EPOCH: &str = "1970-01-01T00:00:00Z";
/// The most characters kept of one text, so a giant tool result never bloats a record.
const MAX_FIELD: usize = 8192;

/// Which program saved the chats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatImporter {
    ChatGpt,
    AutoGpt,
    OpenHands,
    Cowork,
}

impl ChatImporter {
    /// The names [`Self::named`] knows.
    pub const NAMES: [&'static str; 4] = ["chatgpt", "autogpt", "openhands", "cowork"];

    pub fn named(name: &str) -> Option<Self> {
        Some(match name {
            "chatgpt" => Self::ChatGpt,
            "autogpt" => Self::AutoGpt,
            "openhands" => Self::OpenHands,
            "cowork" => Self::Cowork,
            _ => return None,
        })
    }

    fn host(self) -> &'static str {
        match self {
            Self::Cowork => "claude-cowork",
            other => other.source_system(),
        }
    }
}

impl Importer for ChatImporter {
    fn source_system(&self) -> &'static str {
        match self {
            Self::ChatGpt => "chatgpt",
            Self::AutoGpt => "autogpt",
            Self::OpenHands => "openhands",
            Self::Cowork => "cowork",
        }
    }

    fn read(&self, source: &Path) -> Result<Vec<Envelope>, String> {
        let text = |path: &Path| {
            std::fs::read_to_string(path)
                .map_err(|error| format!("cannot read {}: {error}", path.display()))
        };
        let json = |said: &str| {
            serde_json::from_str::<Value>(said)
                .map_err(|error| format!("{} is not JSON: {error}", source.display()))
        };
        let stem = source.file_stem().and_then(|stem| stem.to_str());
        let named = |otherwise: &str| stem.unwrap_or(otherwise).to_string();
        let found = match self {
            Self::ChatGpt => chatgpt(&json(&text(source)?)?),
            Self::AutoGpt => autogpt(
                &document_or_lines(&text(source)?),
                &named("autogpt-session"),
            ),
            Self::OpenHands => openhands(&json(&text(source)?)?, &named("openhands-session")),
            Self::Cowork => {
                let mut all = Vec::new();
                for file in transcripts(source)? {
                    all.extend(cowork(&lines_of(&text(&file)?)));
                }
                all
            }
        };
        if found.is_empty() {
            return Err(format!(
                "{} holds nothing that reads as {} chats",
                source.display(),
                self.source_system()
            ));
        }
        Ok(found)
    }
}

// ── Building envelopes ──────────────────────────────────────────────────────

/// One session's envelopes, in order.
struct Session {
    from: ChatImporter,
    id: String,
    project: Option<String>,
    out: Vec<Envelope>,
}

impl Session {
    fn new(from: ChatImporter, id: &str) -> Self {
        Self {
            from,
            id: id.to_string(),
            project: None,
            out: Vec::new(),
        }
    }

    fn push(&mut self, ts: &str, event: Event) {
        self.push_with(ts, event, None);
    }

    fn push_with(&mut self, ts: &str, event: Event, reasoning: Option<Reasoning>) {
        let id = format!("{}#{}", self.id, self.out.len());
        self.out.push(Envelope {
            host_id: self.from.host().to_string(),
            session_id: self.id.clone(),
            project_id: self.project.clone(),
            event_id: Some(id.clone()),
            ts: ts.to_string(),
            imported_from: Some(ImportedFrom {
                source_system: self.from.source_system().to_string(),
                original_id: id,
                original_ts: ts.to_string(),
            }),
            reasoning,
            event,
        });
    }
}

fn cap(text: &str) -> String {
    text.chars().take(MAX_FIELD).collect()
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

/// The first of `keys` that holds words, without the space around them.
fn first_text<'a>(value: &'a Value, keys: &[&str]) -> &'a str {
    let mut held = keys.iter().map(|key| text(value, key));
    held.find(|words| !words.is_empty()).unwrap_or("").trim()
}

fn said(text: &str) -> Event {
    Event::ModelResponse { text: cap(text) }
}

fn asked(text: &str) -> Event {
    Event::UserPrompt { text: cap(text) }
}

fn noted(text: String) -> Event {
    Event::MemoryRecorded { text }
}

/// A value as the text kept of it: words as they are, anything else as its JSON.
fn compact(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Null => None,
        Value::String(text) => Some(cap(text)),
        other => Some(cap(&other.to_string())),
    }
}

fn arguments(args: &Map<String, Value>) -> Option<String> {
    (!args.is_empty()).then(|| cap(&Value::Object(args.clone()).to_string()))
}

fn items(value: Option<&Value>) -> &[Value] {
    value.and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// Every line that is JSON, in order; the ones that are not are passed over.
fn lines_of(said: &str) -> Vec<Value> {
    said.lines()
        .filter_map(|line| serde_json::from_str(line.trim()).ok())
        .collect()
}

/// One JSON document, or else one value a line.
fn document_or_lines(said: &str) -> Value {
    serde_json::from_str(said).unwrap_or_else(|_| Value::Array(lines_of(said)))
}

// ── ChatGPT ─────────────────────────────────────────────────────────────────

/// `conversations.json` of a ChatGPT data export: a list of conversations, each a tree of
/// messages. The branch that was showing is followed from `current_node` to its root.
fn chatgpt(export: &Value) -> Vec<Envelope> {
    let wrapped = export.get("conversations");
    let conversations = items(Some(wrapped.unwrap_or(export)));
    let mut all = Vec::new();
    for (index, conversation) in conversations.iter().enumerate() {
        if !conversation.is_object() {
            continue;
        }
        let id = match first_text(conversation, &["conversation_id", "id"]) {
            "" => format!("chatgpt-{index}"),
            id => id.to_string(),
        };
        let mut session = Session::new(ChatImporter::ChatGpt, &id);
        let started = unix_time(conversation.get("create_time"));
        session.push(&started, Event::SessionStarted { cwd: None });
        let title = text(conversation, "title");
        if !title.is_empty() {
            session.push(&started, noted(format!("ChatGPT conversation: {title}")));
        }
        for message in branch(conversation) {
            let parts = items(message.pointer("/content/parts"));
            let parts: Vec<&str> = parts.iter().filter_map(Value::as_str).collect();
            let parts: Vec<&str> = parts.into_iter().filter(|part| !part.is_empty()).collect();
            let words = parts.join("\n");
            let words = words.trim();
            if words.is_empty() {
                continue;
            }
            let own = message
                .get("create_time")
                .filter(|time| seconds(time) > 0.0);
            let ts = own.map_or_else(|| started.clone(), |time| unix_time(Some(time)));
            match message.pointer("/author/role").and_then(Value::as_str) {
                Some("user") => session.push(&ts, asked(words)),
                Some("assistant") => session.push(&ts, said(words)),
                _ => {} // the system's and the tools' messages are not the conversation
            }
        }
        let ended = unix_time(conversation.get("update_time"));
        session.push(&ended, Event::SessionEnded);
        all.extend(session.out);
    }
    all
}

fn seconds(time: &Value) -> f64 {
    let number = time.as_f64();
    number
        .or_else(|| time.as_str()?.parse().ok())
        .filter(|seconds| seconds.is_finite())
        .unwrap_or(0.0)
}

fn unix_time(time: Option<&Value>) -> String {
    // `as` stops at the ends of the range, and a time before 1970 is the epoch.
    time.map_or_else(|| EPOCH.to_string(), |time| utc_time(seconds(time) as u64))
}

/// A conversation's messages in turn order; by time when the links between them are missing.
fn branch(conversation: &Value) -> Vec<&Value> {
    let Some(nodes) = conversation.get("mapping").and_then(Value::as_object) else {
        return Vec::new();
    };
    let message = |node: &'_ Value| node.get("message").is_some_and(Value::is_object);
    let (mut ordered, mut seen) = (Vec::new(), HashSet::new());
    let mut at = conversation.get("current_node").and_then(Value::as_str);
    while let Some((id, node)) = at.and_then(|id| Some((id, nodes.get(id)?))) {
        if !seen.insert(id) {
            break;
        }
        if message(node) {
            ordered.push(&node["message"]);
        }
        at = node.get("parent").and_then(Value::as_str);
    }
    if !ordered.is_empty() {
        ordered.reverse();
        return ordered;
    }
    let mut every: Vec<&Value> = nodes.values().filter(|node| message(node)).collect();
    every.sort_by(|a, b| {
        let time = |node: &Value| seconds(&node["message"]["create_time"]);
        time(a).total_cmp(&time(b))
    });
    every.into_iter().map(|node| &node["message"]).collect()
}

// ── AutoGPT ─────────────────────────────────────────────────────────────────

/// An AutoGPT run: a list of its cycles (what it thought, and the command it gave), one
/// cycle, or an object that holds the list beside the agent's name and goals.
fn autogpt(run: &Value, session: &str) -> Vec<Envelope> {
    let held = ["history", "cycles", "messages", "responses"]
        .into_iter()
        .find_map(|key| run.get(key).filter(|list| list.is_array()));
    let cycles: Vec<&Value> = match held {
        Some(list) => items(Some(list)).iter().collect(),
        None if run.get("thoughts").is_some() || run.get("command").is_some() => vec![run],
        None => items(Some(run)).iter().collect(),
    };
    let cycles: Vec<&Value> = cycles
        .into_iter()
        .filter(|cycle| cycle.is_object())
        .collect();
    if cycles.is_empty() && !run.is_object() {
        return Vec::new();
    }
    let mut session = Session::new(ChatImporter::AutoGpt, session);
    session.push(EPOCH, Event::SessionStarted { cwd: None });
    let name = text(run, "ai_name");
    if !name.is_empty() {
        session.push(EPOCH, noted(format!("AutoGPT agent: {name}")));
    }
    let goals = run.get("ai_goals").or_else(|| run.get("goals"));
    match goals.filter(|goals| goals.is_array()) {
        Some(goals) => {
            let goals = items(Some(goals)).iter().filter_map(Value::as_str);
            for goal in goals.map(str::trim).filter(|goal| !goal.is_empty()) {
                session.push(EPOCH, asked(goal));
            }
        }
        None if !text(run, "task").trim().is_empty() => {
            session.push(EPOCH, asked(text(run, "task").trim()));
        }
        None => {}
    }
    for cycle in cycles {
        autogpt_cycle(&mut session, cycle);
    }
    session.push(EPOCH, Event::SessionEnded);
    session.out
}

fn autogpt_cycle(session: &mut Session, cycle: &Value) {
    let thoughts = cycle.get("thoughts").unwrap_or(&Value::Null);
    let words = first_text(thoughts, &["speak", "text"]);
    if !words.is_empty() {
        // Written beside the action, not thinking tokens: the record says so.
        let why: Vec<String> = ["reasoning", "plan", "criticism"]
            .into_iter()
            .map(|key| (key, text(thoughts, key).trim()))
            .filter(|(_, words)| !words.is_empty())
            .map(|(key, words)| format!("{key}: {words}"))
            .collect();
        let why = (!why.is_empty()).then(|| Reasoning {
            text: cap(&why.join("\n")),
            source: ReasoningSource::InlinePreamble,
        });
        session.push_with(EPOCH, said(words), why);
    }
    let command = cycle.get("command").unwrap_or(&Value::Null);
    let tool = text(command, "name");
    let ends = [
        "task_complete",
        "finish",
        "do_nothing",
        "goals_accomplished",
    ];
    if tool.is_empty() || ends.contains(&tool) {
        return;
    }
    let args = command.get("args").and_then(Value::as_object);
    let started = Event::ToolCallStarted {
        tool: tool.to_string(),
        args_json: args.and_then(arguments),
    };
    session.push(EPOCH, started);
    let path = first_text(
        command.get("args").unwrap_or(&Value::Null),
        &["filename", "file", "path", "filepath"],
    );
    let path = path.to_string();
    match tool {
        _ if path.is_empty() => {}
        "write_to_file" | "write_file" | "append_to_file" => {
            session.push(EPOCH, Event::FileWritten { path });
        }
        "read_file" | "read" => session.push(EPOCH, Event::FileRead { path }),
        _ => {}
    }
}

// ── OpenHands ───────────────────────────────────────────────────────────────

/// An OpenHands trajectory: its list of actions and observations, or the `entries` its
/// viewer makes of them.
fn openhands(trajectory: &Value, session: &str) -> Vec<Envelope> {
    let entries = trajectory.get("entries").filter(|list| list.is_array());
    let held = ["events", "history"]
        .into_iter()
        .find_map(|key| trajectory.get(key).filter(|list| list.is_array()));
    let list = entries.or(held).unwrap_or(trajectory);
    if !list.is_array() {
        return Vec::new();
    }
    let events: Vec<&Value> = items(Some(list)).iter().filter(|e| e.is_object()).collect();
    let time = |event: &Value| match text(event, "timestamp") {
        ts if ts.contains('T') => ts.to_string(),
        _ => EPOCH.to_string(),
    };
    let first = events
        .first()
        .map_or_else(|| EPOCH.to_string(), |event| time(event));
    let mut session = Session::new(ChatImporter::OpenHands, session);
    session.push(&first, Event::SessionStarted { cwd: None });
    for event in events {
        let ts = time(event);
        match entries {
            Some(_) => openhands_entry(&mut session, &ts, event),
            None => openhands_event(&mut session, &ts, event),
        }
    }
    let last = session.out.last().map_or(first, |last| last.ts.clone());
    session.push(&last, Event::SessionEnded);
    session.out
}

fn openhands_event(session: &mut Session, ts: &str, event: &Value) {
    let args = event.get("args").unwrap_or(&Value::Null);
    if let Some(action) = event.get("action").and_then(Value::as_str) {
        if action == "message" {
            let words = match text(args, "content") {
                "" => text(event, "message"),
                words => words,
            };
            match words.trim() {
                "" => {}
                words if text(event, "source") == "user" => session.push(ts, asked(words)),
                words => session.push(ts, said(words)),
            }
            return;
        }
        let quiet = ["finish", "system", "change_agent_state", "recall"].contains(&action);
        let thought = match quiet {
            true => first_text(args, &["thought", "final_thought"]),
            false => text(args, "thought").trim(),
        };
        if !thought.is_empty() {
            session.push(ts, said(thought));
        }
        if quiet {
            return;
        }
        let started = Event::ToolCallStarted {
            tool: action.to_string(),
            args_json: args.as_object().and_then(arguments),
        };
        session.push(ts, started);
        let path = text(args, "path").to_string();
        match action {
            _ if path.is_empty() => {}
            "edit" | "write" | "str_replace_editor" => {
                session.push(ts, Event::FileWritten { path });
            }
            "read" => session.push(ts, Event::FileRead { path }),
            _ => {}
        }
    } else if let Some(tool) = event.get("observation").and_then(Value::as_str) {
        let failed = event.pointer("/extras/error").is_some_and(is_true);
        let finished = Event::ToolCallFinished {
            tool: tool.to_string(),
            ok: tool != "error" && !failed,
            result_json: None,
        };
        session.push(ts, finished);
    }
}

fn openhands_entry(session: &mut Session, ts: &str, entry: &Value) {
    let kind = text(entry, "type").to_lowercase();
    let words = text(entry, "content").trim();
    match kind.as_str() {
        "message" | "thought" if words.is_empty() => {}
        "message" | "thought" if text(entry, "actorType").eq_ignore_ascii_case("user") => {
            session.push(ts, asked(words));
        }
        "message" | "thought" => session.push(ts, said(words)),
        "command" => {
            let command = entry.get("command").filter(|command| is_true(command));
            let args = command.map(|command| serde_json::json!({ "command": command }));
            let started = Event::ToolCallStarted {
                tool: "run".to_string(),
                args_json: args.map(|args| cap(&args.to_string())),
            };
            session.push(ts, started);
        }
        _ => {}
    }
}

/// Is there something here: not null, false, zero or empty?
fn is_true(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(yes) => *yes,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

// ── Claude Cowork ───────────────────────────────────────────────────────────

/// A transcript as it is, or every `.jsonl` under a folder, in order of name.
fn transcripts(source: &Path) -> Result<Vec<PathBuf>, String> {
    if !source.is_dir() {
        return Ok(vec![source.to_path_buf()]);
    }
    let (mut found, mut folders) = (Vec::new(), vec![source.to_path_buf()]);
    while let Some(folder) = folders.pop() {
        let entries = std::fs::read_dir(&folder)
            .map_err(|error| format!("cannot read {}: {error}", folder.display()))?;
        for entry in entries.flatten() {
            let path = entry.path();
            // A link is not followed, so a folder that leads back to itself ends.
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => folders.push(path),
                _ if path.extension().is_some_and(|ext| ext == "jsonl") => found.push(path),
                _ => {}
            }
        }
    }
    found.sort();
    Ok(found)
}

/// One Cowork transcript: a line for each message, as the Claude Agent SDK writes them.
fn cowork(lines: &[Value]) -> Vec<Envelope> {
    let mut session = Session::new(ChatImporter::Cowork, "cowork-session");
    let mut last = EPOCH.to_string();
    let mut calls: HashMap<&str, (&str, &Value)> = HashMap::new();
    let mut cwd: Option<&str> = None;
    for line in lines.iter().filter(|line| line.is_object()) {
        let ts = text(line, "timestamp");
        if !ts.is_empty() {
            last = ts.to_string();
        }
        let id = first_text(line, &["sessionId", "session_id"]);
        if !id.is_empty() {
            session.id = id.to_string();
        }
        if cwd.is_none() {
            cwd = line.get("cwd").and_then(Value::as_str);
            let base = cwd.and_then(|cwd| Path::new(cwd).file_name()?.to_str());
            session.project = base.map(str::to_string);
        }
        let message = line.get("message").unwrap_or(&Value::Null);
        let role = match text(line, "type") {
            "" => text(message, "role"),
            kind => kind,
        };
        if role != "user" && role != "assistant" {
            continue; // the system's own lines carry no turn
        }
        if session.out.is_empty() {
            let cwd = cwd.map(str::to_string);
            session.push(&last, Event::SessionStarted { cwd });
        }
        let content = message.get("content");
        if role == "user" {
            let of = |kind: &'static str| move |block: &&Value| text(block, "type") == kind;
            let results: Vec<&Value> = items(content).iter().filter(of("tool_result")).collect();
            if results.is_empty() {
                if let Some(words) = words_of(content, "text") {
                    session.push(&last, Event::UserPrompt { text: words });
                }
            }
            for result in results {
                let call = calls.get(text(result, "tool_use_id"));
                let (tool, input) = call.copied().unwrap_or(("tool", &Value::Null));
                cowork_result(&mut session, &last, result, tool, input);
            }
            continue;
        }
        let why = words_of(content, "thinking").map(|thinking| Reasoning {
            text: cap(&thinking),
            source: ReasoningSource::Thinking,
        });
        if let Some(text) = words_of(content, "text") {
            session.push_with(&last, Event::ModelResponse { text }, why.clone());
        }
        let uses = items(content).iter();
        for block in uses.filter(|block| text(block, "type") == "tool_use") {
            let tool = match text(block, "name") {
                "" => "tool",
                name => name,
            };
            if !text(block, "id").is_empty() {
                let input = block.get("input").unwrap_or(&Value::Null);
                calls.insert(text(block, "id"), (tool, input));
            }
            let started = Event::ToolCallStarted {
                tool: tool.to_string(),
                args_json: compact(block.get("input")),
            };
            session.push_with(&last, started, why.clone());
        }
    }
    if !session.out.is_empty() {
        session.push(&last, Event::SessionEnded);
    }
    session.out
}

/// A tool's result, and the file it read or wrote.
fn cowork_result(session: &mut Session, ts: &str, result: &Value, tool: &str, input: &Value) {
    let inner = result.get("content");
    let failed = result.get("is_error").is_some_and(is_true)
        || ["is_error", "error"]
            .iter()
            .any(|key| inner.and_then(|inner| inner.get(key)).is_some_and(is_true));
    let finished = Event::ToolCallFinished {
        tool: tool.to_string(),
        ok: !failed,
        result_json: compact(inner),
    };
    session.push(ts, finished);
    let path = first_text(input, &["file_path", "path", "notebook_path"]).to_string();
    match tool {
        _ if path.is_empty() => {}
        "Read" => session.push(ts, Event::FileRead { path }),
        "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
            session.push(ts, Event::FileWritten { path });
        }
        _ => {}
    }
}

/// The words of a message's blocks of one kind, or of a message that is only words.
fn words_of(content: Option<&Value>, kind: &str) -> Option<String> {
    let content = content?;
    if let (Some(words), "text") = (content.as_str(), kind) {
        return (!words.is_empty()).then(|| words.to_string());
    }
    let blocks = items(Some(content)).iter();
    let words: Vec<&str> = blocks
        .filter(|block| text(block, "type") == kind)
        .map(|block| text(block, kind))
        .filter(|words| !words.is_empty())
        .collect();
    (!words.is_empty()).then(|| words.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Import `said` as `name` reads it from a file, as the values ingest is given.
    fn import(name: &str, file: &str, said: &str) -> Result<Vec<Value>, String> {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(file);
        std::fs::write(&path, said).expect("write");
        let found = ChatImporter::named(name).expect("known").read(&path)?;
        Ok(found
            .iter()
            .map(|envelope| serde_json::to_value(envelope).expect("json"))
            .collect())
    }

    fn kinds(found: &[Value]) -> Vec<&str> {
        found
            .iter()
            .map(|envelope| text(envelope, "type"))
            .collect()
    }

    #[test]
    fn a_chatgpt_export_follows_the_branch_that_was_showing() {
        let message = |role: &str, time: f64, parts: Value| json!({ "create_time": time, "author": { "role": role }, "content": { "parts": parts } });
        let export = json!([{
            "id": "c1", "title": "TEST title", "create_time": 1_700_000_000.0, "update_time": 1_700_000_100.5,
            "current_node": "d",
            "mapping": {
                "a": { "message": null, "parent": null },
                "b": { "message": message("user", 1_700_000_001.0, json!(["Hi", { "image": 1 }, "there"])), "parent": "a" },
                "x": { "message": message("assistant", 1_700_000_002.0, json!(["a retried answer"])), "parent": "b" },
                "c": { "message": message("system", 0.0, json!(["not shown"])), "parent": "b" },
                "d": { "message": message("assistant", 0.0, json!(["Hello"])), "parent": "c" },
            }
        }]);
        let found = import("chatgpt", "conversations.json", &export.to_string()).expect("read");
        let want = [
            "session_started",
            "memory_recorded",
            "user_prompt",
            "model_response",
            "session_ended",
        ];
        assert_eq!(kinds(&found), want);
        assert_eq!(found[1]["text"], "ChatGPT conversation: TEST title");
        assert_eq!(
            (&found[2]["text"], &found[2]["ts"]),
            (&json!("Hi\nthere"), &json!("2023-11-14T22:13:21Z"))
        );
        assert_eq!(
            (&found[3]["text"], &found[3]["ts"]),
            (&json!("Hello"), &json!("2023-11-14T22:13:20Z"))
        );
        assert_eq!(found[4]["ts"], "2023-11-14T22:15:00Z");
        assert_eq!(found[2]["imported_from"]["original_id"], "c1#2");
        // No links: by time. Wrapped in an object, and with no id: still read.
        let loose = json!({ "conversations": [{ "mapping": {
            "1": { "message": message("assistant", 9.0, json!(["second"])) },
            "2": { "message": message("user", 5.0, json!(["first"])) } } }] });
        let found = import("chatgpt", "conversations.json", &loose.to_string()).expect("read");
        assert_eq!(
            (&found[1]["text"], &found[2]["text"]),
            (&json!("first"), &json!("second"))
        );
        assert_eq!(found[0]["session_id"], "chatgpt-0");
    }

    #[test]
    fn an_autogpt_run_is_its_goals_thoughts_and_commands() {
        let run = json!({
            "ai_name": "ResearchGPT", "ai_goals": ["Find the answer", " "],
            "history": [
                { "thoughts": { "text": "I will search", "reasoning": "need info", "plan": "- search", "speak": "Searching now" },
                  "command": { "name": "web_search", "args": { "query": "rust ipld" } } },
                { "thoughts": { "text": "Saving" }, "command": { "name": "write_to_file", "args": { "filename": "out.md" } } },
                { "thoughts": { "speak": "Done" }, "command": { "name": "task_complete", "args": { "reason": "done" } } },
            ]
        });
        let found = import("autogpt", "run-7.json", &run.to_string()).expect("read");
        let want = [
            "session_started",
            "memory_recorded",
            "user_prompt",
            "model_response",
            "tool_call_started",
            "model_response",
            "tool_call_started",
            "file_written",
            "model_response",
            "session_ended",
        ];
        assert_eq!(kinds(&found), want);
        assert_eq!(found[0]["session_id"], "run-7");
        assert_eq!(found[3]["text"], "Searching now");
        assert_eq!(
            found[3]["reasoning"],
            json!({ "text": "reasoning: need info\nplan: - search", "source": "inline_preamble" })
        );
        assert_eq!(found[4]["args_json"], r#"{"query":"rust ipld"}"#);
        assert_eq!(found[7]["path"], "out.md");
        // One cycle a line, and a line that is not JSON passed over.
        let lines =
            "{\"thoughts\":{\"speak\":\"one\"}}\nnot json\n{\"thoughts\":{\"speak\":\"two\"}}\n";
        let found = import("autogpt", "run.jsonl", lines).expect("read");
        assert_eq!(
            kinds(&found),
            [
                "session_started",
                "model_response",
                "model_response",
                "session_ended"
            ]
        );
    }

    #[test]
    fn an_openhands_trajectory_is_read_in_both_of_its_shapes() {
        let at = "2025-03-07T17:45:20Z";
        let events = json!([
            { "timestamp": at, "source": "user", "action": "message", "args": { "content": "Fix it" } },
            { "timestamp": at, "source": "agent", "action": "edit", "args": { "path": "a.rs", "thought": "I will edit" } },
            { "timestamp": at, "observation": "edit", "content": "ok" },
            { "timestamp": at, "observation": "run", "extras": { "error": "x" } },
            { "timestamp": at, "observation": "error" },
            { "timestamp": at, "source": "agent", "action": "finish", "args": { "final_thought": "Finished" } },
        ]);
        for shape in [events.clone(), json!({ "history": events })] {
            let found = import("openhands", "traj.json", &shape.to_string()).expect("read");
            let want = [
                "session_started",
                "user_prompt",
                "model_response",
                "tool_call_started",
                "file_written",
                "tool_call_finished",
                "tool_call_finished",
                "tool_call_finished",
                "model_response",
                "session_ended",
            ];
            assert_eq!(kinds(&found), want);
            let ok: Vec<&Value> = found[5..8].iter().map(|e| &e["ok"]).collect();
            assert_eq!(ok, [&json!(true), &json!(false), &json!(false)]);
            assert_eq!(found[9]["ts"], at);
        }
        let entries = json!({ "entries": [
            { "type": "message", "actorType": "User", "content": "Hi" },
            { "type": "thought", "actorType": "Assistant", "content": "Hm" },
            { "type": "command", "command": "ls" } ] });
        let found = import("openhands", "traj.json", &entries.to_string()).expect("read");
        assert_eq!(
            kinds(&found),
            [
                "session_started",
                "user_prompt",
                "model_response",
                "tool_call_started",
                "session_ended"
            ]
        );
        assert_eq!(found[3]["args_json"], r#"{"command":"ls"}"#);
    }

    #[test]
    fn a_cowork_transcript_pairs_each_result_with_its_tool() {
        let line = |kind: &str, at: u32, content: Value| {
            json!({ "type": kind, "timestamp": format!("2026-06-23T10:00:0{at}Z"), "sessionId": "s1",
                    "cwd": "/Users/x/UCP", "message": { "role": kind, "content": content } }).to_string()
        };
        let lines = [
            r#"{"type":"summary","summary":"not a turn"}"#.to_string(),
            line("user", 0, json!("Build the thing")),
            line(
                "assistant",
                1,
                json!([
                { "type": "thinking", "thinking": "I should write a file" },
                { "type": "text", "text": "Writing it now." },
                { "type": "tool_use", "id": "t1", "name": "Write", "input": { "file_path": "/a.txt" } } ]),
            ),
            line(
                "user",
                2,
                json!([{ "type": "tool_result", "tool_use_id": "t1", "content": "ok" }]),
            ),
            line(
                "assistant",
                3,
                json!([{ "type": "tool_use", "id": "t2", "name": "Read", "input": { "file_path": "/a.txt" } }]),
            ),
            line(
                "user",
                4,
                json!([{ "type": "tool_result", "tool_use_id": "t2", "content": "no", "is_error": true }]),
            ),
        ];
        let found = import("cowork", "session.jsonl", &lines.join("\n")).expect("read");
        let want = [
            "session_started",
            "user_prompt",
            "model_response",
            "tool_call_started",
            "tool_call_finished",
            "file_written",
            "tool_call_started",
            "tool_call_finished",
            "file_read",
            "session_ended",
        ];
        assert_eq!(kinds(&found), want);
        assert!(found
            .iter()
            .all(|e| e["host_id"] == "claude-cowork" && e["project_id"] == "UCP"));
        for with_why in [2, 3] {
            assert_eq!(
                found[with_why]["reasoning"]["text"],
                "I should write a file"
            );
        }
        assert_eq!(
            (&found[4]["tool"], &found[4]["ok"], &found[4]["result_json"]),
            (&json!("Write"), &json!(true), &json!("ok"))
        );
        assert_eq!(
            (&found[7]["tool"], &found[7]["ok"]),
            (&json!("Read"), &json!(false))
        );
    }

    #[test]
    fn a_folder_of_transcripts_is_read_and_what_is_not_a_chat_is_said() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("in")).expect("folder");
        for (file, id) in [
            ("b.jsonl", "two"),
            ("in/a.jsonl", "three"),
            ("a.jsonl", "one"),
        ] {
            let line = json!({ "type": "user", "sessionId": id, "message": { "content": "hi" } });
            std::fs::write(dir.path().join(file), line.to_string()).expect("write");
        }
        let found = ChatImporter::Cowork.read(dir.path()).expect("read");
        let ids: Vec<&str> = found
            .iter()
            .step_by(3)
            .map(|e| e.session_id.as_str())
            .collect();
        assert_eq!(ids, ["one", "two", "three"]);
        for name in ["chatgpt", "openhands"] {
            let why = import(name, "x.json", "not json").expect_err("refused");
            assert!(why.contains("is not JSON"), "{why}");
        }
        for name in ChatImporter::NAMES {
            let why = import(name, "x.json", "\"words\"").expect_err("refused");
            assert!(why.contains("holds nothing that reads as"), "{name}: {why}");
        }
        assert_eq!(ChatImporter::named("nobody"), None);
    }
}
