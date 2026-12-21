# Drives the real release program over its real stdio protocol, in a throwaway store.
import json, subprocess, sys, tempfile, threading
BIN = sys.argv[1]
ROOM = "coord/test-real-binary"
def server(cwd, env_extra=None, write=True):
    import os
    env = dict(os.environ); env.update(env_extra or {})
    return subprocess.Popen([BIN, "mcp", "serve"] + (["--write"] if write else []), cwd=cwd, env=env,
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
def ask(p, n, method, params=None):
    p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": n, "method": method, "params": params or {}}) + "\n"); p.stdin.flush()
    return json.loads(p.stdout.readline())
def tool(p, n, name, args):
    r = ask(p, n, "tools/call", {"name": name, "arguments": args})["result"]
    text = r["content"][0]["text"]
    return r["isError"], (json.loads(text) if not r["isError"] else text)
for backend in ["json", "sqlite"]:
    with tempfile.TemporaryDirectory() as d:
        env = {"CONCIERGE_INDEX": backend, "CONCIERGE_WORKDIR": d}  # the program's store is HOME unless this is set
        first = server(d, env)
        names = [t["name"] for t in ask(first, 1, "tools/list")["result"]["tools"]]
        assert {"concierge_msg_send", "concierge_msg_thread", "concierge_msg_inbox"} <= set(names), names
        err, sent = tool(first, 2, "concierge_msg_send", {"room": ROOM, "from": "builder-1", "to": ["auditor-1"], "type": "handoff", "body": "TEST handoff"})
        assert not err and sent["clock"] == 1, sent
        # Five more separate server processes post six messages each, at once.
        writers = [server(d, env) for _ in range(5)]
        def run(i, p):
            for n in range(6):
                e, s = tool(p, n + 1, "concierge_msg_send", {"room": ROOM, "from": f"agent-{i}", "to": ["*"], "type": "note", "body": f"TEST {i}-{n}"})
                assert not e, s
        threads = [threading.Thread(target=run, args=(i, p)) for i, p in enumerate(writers)]
        [t.start() for t in threads]; [t.join() for t in threads]
        for p in writers + [first]:
            p.stdin.close(); p.wait()
        # A fresh read-only process reopens the store: the auditor's round.
        auditor = server(d, env, write=False)
        err, thread = tool(auditor, 1, "concierge_msg_thread", {"room": ROOM})
        clocks = [m["clock"] for m in thread["messages"]]
        assert clocks == list(range(1, 32)), clocks
        err, inbox = tool(auditor, 2, "concierge_msg_inbox", {"room": ROOM, "agent": "auditor-1"})
        assert len(inbox["unread"]) == 31 and inbox["unread"][0]["body"] == "TEST handoff"
        cid = {m["clock"]: m["cid"] for m in thread["messages"]}
        err, why = tool(auditor, 3, "concierge_msg_inbox", {"room": ROOM, "agent": "auditor-1", "ack": cid[31]})
        assert err and "read-only" in why
        auditor.stdin.close(); auditor.wait()
        w = server(d, env)
        # An acknowledgment names a message of this room by its cid; a clock or a
        # message from elsewhere marks nothing read (C1-R4).
        for stale in [31, "bafy-not-in-this-room"]:
            err, why = tool(w, 0, "concierge_msg_inbox", {"room": ROOM, "agent": "auditor-1", "ack": stale})
            assert err and ("'ack'" in why or "`ack`" in why), why
        err, acked = tool(w, 1, "concierge_msg_inbox", {"room": ROOM, "agent": "auditor-1", "ack": cid[31]})
        assert not err and acked["read_through"] == 31 and acked["unread"] == []
        err, reply = tool(w, 2, "concierge_msg_send", {"room": ROOM, "from": "auditor-1", "to": ["builder-1"], "type": "review", "reply_to": sent["cid"], "body": "TEST findings"})
        assert not err and reply["clock"] == 32
        err, mine = tool(w, 3, "concierge_msg_inbox", {"room": ROOM, "agent": "builder-1"})
        assert [m["type"] for m in mine["unread"] if m["from"] == "auditor-1"] == ["review"]
        err, bad = tool(w, 4, "concierge_msg_send", {"room": ROOM, "from": "builder-1", "to": ["*"], "type": "approval", "body": "TEST"})
        assert err and "only the owner approves" in bad
        # A reply target that is not text is refused and nothing is stored (C1-R2).
        err, bad = tool(w, 5, "concierge_msg_send", {"room": ROOM, "from": "builder-1", "to": ["*"], "type": "reply", "reply_to": 7, "body": "TEST"})
        assert err and "'reply_to' must be text" in bad, bad
        err, after = tool(w, 6, "concierge_msg_thread", {"room": ROOM, "after": 32})
        assert not err and after["messages"] == [], after
        # A question addressed only to a peer is still in the owner's inbox (C106-D1).
        err, asked = tool(w, 7, "concierge_msg_send", {"room": ROOM, "from": "builder-1", "to": ["auditor-1"], "type": "question", "body": "TEST question"})
        assert not err and asked["clock"] == 33, asked
        err, owners = tool(w, 8, "concierge_msg_inbox", {"room": ROOM, "agent": "owner"})
        assert not err and [m["clock"] for m in owners["unread"] if m["needs_owner"]] == [33], owners
        w.stdin.close(); w.wait()
        # A position an earlier version stored as a bare number hides nothing: the room
        # is listed again and the agent is told why, until it acknowledges (C1-R1).
        import os
        [cursors] = [os.path.join(at, "coord-cursors.json") for at, _, files in os.walk(d) if "coord-cursors.json" in files]
        with open(cursors, "w") as f:
            json.dump({"rooms": {ROOM: {"auditor-1": 2}}}, f)
        w = server(d, env)
        err, again = tool(w, 1, "concierge_msg_inbox", {"room": ROOM, "agent": "auditor-1"})
        assert not err and again["read_through"] == 0 and again["listed_again"]["old_position"] == 2, again
        assert again["unread"][0]["clock"] == 1, again
        err, settled = tool(w, 2, "concierge_msg_inbox", {"room": ROOM, "agent": "auditor-1", "ack": asked["cid"]})
        assert not err and settled["read_through"] == 33 and settled["unread"] == [], settled
        err, quiet = tool(w, 3, "concierge_msg_inbox", {"room": ROOM, "agent": "auditor-1"})
        assert not err and quiet["read_through"] == 33 and "listed_again" not in quiet, quiet
        w.stdin.close(); w.wait()
        print(f"{backend}: real program ok: 3 tools listed, 31 messages from 6 processes on one chain, inbox, ack, reply, refusals, owner inbox, old-format position")
