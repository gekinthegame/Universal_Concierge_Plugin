//! A message room through the real program, over its real protocol, in a throwaway store:
//! six separate processes post at once, then an auditor reads, acknowledges and answers.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

const ROOM: &str = "coord/test-real-binary";

/// One running `concierge-plugin mcp serve`.
struct Server {
    child: Child,
    asks: Option<ChildStdin>,
    answers: BufReader<ChildStdout>,
}

impl Server {
    fn start(store: &Path, backend: &str, write: bool) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_concierge-plugin"));
        command.args(["mcp", "serve"]);
        if write {
            command.arg("--write");
        }
        let mut child = command
            .current_dir(store)
            // The program's store is the home folder unless this is set.
            .env("CONCIERGE_WORKDIR", store)
            .env("CONCIERGE_INDEX", backend)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start the program");
        let asks = child.stdin.take();
        let answers = BufReader::new(child.stdout.take().expect("stdout"));
        Self {
            child,
            asks,
            answers,
        }
    }

    fn ask(&mut self, method: &str, params: Value) -> Value {
        let asks = self.asks.as_mut().expect("open");
        let request = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        writeln!(asks, "{request}").expect("ask");
        let mut line = String::new();
        self.answers.read_line(&mut line).expect("answer");
        serde_json::from_str::<Value>(&line).expect("json")["result"].take()
    }

    /// What a tool answered, or why it refused.
    fn tool(&mut self, name: &str, arguments: Value) -> Result<Value, String> {
        let result = self.ask(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        );
        let text = result["content"][0]["text"].as_str().expect("text");
        if result["isError"] == json!(true) {
            return Err(text.to_string());
        }
        Ok(serde_json::from_str(text).expect("json"))
    }

    fn send(
        &mut self,
        from: &str,
        to: &str,
        kind: &str,
        body: &str,
        reply_to: Value,
    ) -> Result<Value, String> {
        let mut message =
            json!({ "room": ROOM, "from": from, "to": [to], "type": kind, "body": body });
        if !reply_to.is_null() {
            message["reply_to"] = reply_to;
        }
        self.tool("concierge_msg_send", message)
    }

    fn inbox(&mut self, agent: &str, ack: Value) -> Result<Value, String> {
        let mut ask = json!({ "room": ROOM, "agent": agent });
        if !ack.is_null() {
            ask["ack"] = ack;
        }
        self.tool("concierge_msg_inbox", ask)
    }

    fn end(mut self) {
        drop(self.asks.take());
        self.child.wait().expect("end");
    }
}

impl Drop for Server {
    /// A check that failed half way leaves no program running.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn listed(value: &Value) -> &[Value] {
    value.as_array().expect("list")
}

fn clocks(messages: &Value) -> Vec<u64> {
    let clock = |message: &Value| message["clock"].as_u64().expect("clock");
    listed(messages).iter().map(clock).collect()
}

/// The file of that name somewhere under `folder`.
fn find(folder: &Path, name: &str) -> Option<std::path::PathBuf> {
    std::fs::read_dir(folder)
        .ok()?
        .flatten()
        .find_map(|entry| match entry.path() {
            path if path.is_dir() => find(&path, name),
            path if entry.file_name() == name => Some(path),
            _ => None,
        })
}

fn a_round(backend: &str) {
    let none = Value::Null;
    let store = tempfile::tempdir().expect("tempdir");
    let start = |write| Server::start(store.path(), backend, write);
    let mut first = start(true);
    let tools = first.ask("tools/list", json!({}));
    for tool in [
        "concierge_msg_send",
        "concierge_msg_thread",
        "concierge_msg_inbox",
    ] {
        let known = listed(&tools["tools"]).iter().any(|t| t["name"] == tool);
        assert!(known, "{tool} is not offered");
    }
    let sent = first
        .send(
            "builder-1",
            "auditor-1",
            "handoff",
            "TEST handoff",
            none.clone(),
        )
        .expect("sent");
    assert_eq!(sent["clock"], 1);

    // Five more separate programs post six messages each, at once.
    let writers: Vec<Server> = (0..5).map(|_| start(true)).collect();
    std::thread::scope(|scope| {
        for (who, mut writer) in writers.into_iter().enumerate() {
            scope.spawn(move || {
                for n in 0..6 {
                    let (from, body) = (format!("agent-{who}"), format!("TEST {who}-{n}"));
                    writer
                        .send(&from, "*", "note", &body, Value::Null)
                        .expect("sent");
                }
                writer.end();
            });
        }
    });
    first.end();

    // A new read-only program opens the store: everything is there once, on one chain.
    let mut auditor = start(false);
    let thread = auditor
        .tool("concierge_msg_thread", json!({ "room": ROOM }))
        .expect("thread");
    assert_eq!(
        clocks(&thread["messages"]),
        (1..=31).collect::<Vec<u64>>(),
        "{backend}"
    );
    let inbox = auditor.inbox("auditor-1", none.clone()).expect("inbox");
    assert_eq!(listed(&inbox["unread"]).len(), 31);
    assert_eq!(inbox["unread"][0]["body"], "TEST handoff");
    let newest = thread["messages"][30]["cid"].clone();
    let why = auditor
        .inbox("auditor-1", newest.clone())
        .expect_err("refused");
    assert!(why.contains("read-only"), "{why}");
    auditor.end();

    // An acknowledgment names a message of this room by its id; a number, or a message
    // from elsewhere, marks nothing read.
    let mut program = start(true);
    for stale in [json!(31), json!("bafy-not-in-this-room")] {
        let why = program.inbox("auditor-1", stale).expect_err("refused");
        assert!(why.contains("'ack'") || why.contains("`ack`"), "{why}");
    }
    let acked = program.inbox("auditor-1", newest).expect("acknowledged");
    assert_eq!(
        (&acked["read_through"], &acked["unread"]),
        (&json!(31), &json!([]))
    );
    let reply = program
        .send(
            "auditor-1",
            "builder-1",
            "review",
            "TEST findings",
            sent["cid"].clone(),
        )
        .expect("sent");
    assert_eq!(reply["clock"], 32);
    let mine = program.inbox("builder-1", none.clone()).expect("inbox");
    let from_auditor: Vec<&Value> = listed(&mine["unread"])
        .iter()
        .filter(|message| message["from"] == "auditor-1")
        .map(|message| &message["type"])
        .collect();
    assert_eq!(from_auditor, ["review"]);

    // What is refused is not stored.
    let why = program
        .send("builder-1", "*", "approval", "TEST", none.clone())
        .expect_err("refused");
    assert!(why.contains("only the owner approves"), "{why}");
    let why = program
        .send("builder-1", "*", "reply", "TEST", json!(7))
        .expect_err("refused");
    assert!(why.contains("'reply_to' must be text"), "{why}");
    let after = program
        .tool("concierge_msg_thread", json!({ "room": ROOM, "after": 32 }))
        .expect("thread");
    assert_eq!(after["messages"], json!([]));

    // A question addressed only to another agent is still in the owner's inbox.
    let asked = program
        .send(
            "builder-1",
            "auditor-1",
            "question",
            "TEST question",
            none.clone(),
        )
        .expect("sent");
    assert_eq!(asked["clock"], 33);
    let owners = program.inbox("owner", none.clone()).expect("inbox");
    let waiting: Vec<&Value> = listed(&owners["unread"])
        .iter()
        .filter(|message| message["needs_owner"] == json!(true))
        .map(|message| &message["clock"])
        .collect();
    assert_eq!(waiting, [&json!(33)]);
    program.end();

    // A position an earlier version stored as a bare number hides nothing: the room is
    // listed again, and the agent is told why until it acknowledges.
    let positions = find(store.path(), "coord-cursors.json").expect("positions");
    let old = json!({ "rooms": { ROOM: { "auditor-1": 2 } } });
    std::fs::write(positions, old.to_string()).expect("write");
    let mut program = start(true);
    let again = program.inbox("auditor-1", none.clone()).expect("inbox");
    assert_eq!(
        (&again["read_through"], &again["unread"][0]["clock"]),
        (&json!(0), &json!(1))
    );
    assert_eq!(again["listed_again"]["old_position"], 2);
    let settled = program
        .inbox("auditor-1", asked["cid"].clone())
        .expect("acknowledged");
    assert_eq!(
        (&settled["read_through"], &settled["unread"]),
        (&json!(33), &json!([]))
    );
    let quiet = program.inbox("auditor-1", none).expect("inbox");
    assert_eq!(quiet["read_through"], 33);
    assert!(quiet.get("listed_again").is_none());
    program.end();
}

#[test]
fn a_round_of_messages_with_the_json_index() {
    a_round("json");
}

#[test]
fn a_round_of_messages_with_the_sqlite_index() {
    a_round("sqlite");
}
