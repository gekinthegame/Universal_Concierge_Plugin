# One communication round with nobody announcing a post, driven through the real
# program in a throwaway store: a builder hands off, a waiting auditor is woken by
# `coord wait`, reads, acknowledges and answers, and the waiting builder is woken by
# the answer. Also: the Claude Code hook's notice, a restart, an interrupted wait, a
# notice whose reader is gone (it must come again), and options given wrongly.
#   python3 real_binary_mail_round.py <path to concierge-plugin>
import json, os, subprocess, sys, tempfile, time
BIN = os.path.abspath(sys.argv[1])
HOOK = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "adapters", "claude-code", "concierge_hook.py")
ROOM = "coord/test-mail-round"
SECRET = "TEST body that must never appear in a notice"

def env_for(d, backend, **more):
    env = dict(os.environ); env.update({"CONCIERGE_INDEX": backend, "CONCIERGE_WORKDIR": d}); env.update(more)
    return env
def server(d, env):
    return subprocess.Popen([BIN, "mcp", "serve", "--write"], cwd=d, env=env, stdin=subprocess.PIPE,
                            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
def tool(p, n, name, args):
    p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": n, "method": "tools/call", "params": {"name": name, "arguments": args}}) + "\n"); p.stdin.flush()
    r = json.loads(p.stdout.readline())["result"]
    text = r["content"][0]["text"]
    assert not r["isError"], text
    return json.loads(text)
def coord(d, env, *args, timeout=60):
    done = subprocess.run([BIN, "coord", *args], cwd=d, env=env, capture_output=True, text=True, timeout=timeout)
    return done.returncode, done.stdout.strip()
def waiter(d, env, agent, *more):
    return subprocess.Popen([BIN, "coord", "wait", "--agent", agent, "--room", ROOM, *more], cwd=d, env=env,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
def gone():
    # The write end of a pipe nobody reads: whatever is written to it fails.
    read_end, write_end = os.pipe(); os.close(read_end)
    return os.fdopen(write_end, "w")
def lost(d, env, *args):
    # A coord command whose reader is gone. Returns its exit code and what it said on stderr.
    with gone() as out:
        done = subprocess.run([BIN, "coord", *args], cwd=d, env=env, stdout=out, stderr=subprocess.PIPE, text=True, timeout=60)
    return done.returncode, done.stderr
def hook_run(d, env, agent, stdout=subprocess.PIPE):
    payload = {"hook_event_name": "UserPromptSubmit", "session_id": "s1", "cwd": d, "prompt": "TEST"}
    henv = dict(env); henv.update({"CONCIERGE_BIN": BIN, "CONCIERGE_AGENT": agent, "CONCIERGE_GUI_DISABLE": "1"})
    done = subprocess.run([sys.executable, HOOK], input=json.dumps(payload), stdout=stdout, stderr=subprocess.PIPE, text=True, env=henv, timeout=60)
    assert done.returncode == 0, done.stderr
    return (done.stdout or "").strip(), done.stderr
def hook(d, env, agent):
    said, trouble = hook_run(d, env, agent)
    assert trouble == "", trouble
    return said
def cursors(d):
    found = [os.path.join(at, "coord-cursors.json") for at, _, files in os.walk(d) if "coord-cursors.json" in files]
    return open(found[0]).read() if found else None

for backend in ["json", "sqlite"]:
    with tempfile.TemporaryDirectory() as d:
        env = env_for(d, backend)
        # Nothing yet: no mail, no notice, and a wait with a limit gives up with code 3.
        assert coord(d, env, "mail", "--agent", "auditor-1") == (0, "No unread mail for auditor-1.")
        assert coord(d, env, "mail", "--agent", "auditor-1", "--new") == (0, "")
        assert hook(d, env, "auditor-1") == ""
        code, said = coord(d, env, "wait", "--agent", "auditor-1", "--room", ROOM, "--timeout", "0")
        assert code == 3 and "No new mail" in said, (code, said)
        assert coord(d, env, "wait", "--agent", "auditor-1")[0] == 2, "a wait must name its room"
        assert coord(d, env, "mail", "--agent", "auditor-1", "--room", "conservation")[0] == 2
        # An option without its value, or one the command does not have, is refused: it
        # neither widens the answer to every room nor starts a wait with no time limit.
        watch = ["wait", "--agent", "auditor-1", "--room", ROOM]
        for wrong in (["mail", "--agent", "auditor-1", "--room"], [*watch, "--timeout"], [*watch, "--timeout", "soon"],
                      ["mail", "--agent", "auditor-1", "--rooom", ROOM], [*watch, "--new"], ["mail", "--agent"],
                      ["told", "--agent", "auditor-1", "--room", ROOM, "--cid"], ["mail", "--agent", "auditor-1", "--hold"]):
            assert coord(d, env, *wrong, timeout=20) == (2, ""), wrong

        # The idle auditor and a bystander wait. The builder hands off to the auditor only.
        auditor_waits, artist_waits = waiter(d, env, "auditor-1"), waiter(d, env, "artist-1", "--timeout", "4")
        time.sleep(1.0)
        assert auditor_waits.poll() is None, "still waiting: nothing has been posted"
        builder = server(d, env)
        sent = tool(builder, 1, "concierge_msg_send", {"room": ROOM, "from": "builder-1", "to": ["auditor-1"], "type": "handoff", "body": SECRET})
        woke, _ = auditor_waits.communicate(timeout=30)
        assert auditor_waits.returncode == 0, woke
        assert woke.startswith("Concierge mail for auditor-1: 1 unread in coord/test-mail-round, from builder-1 (newest #1)."), woke
        assert "TEST" not in woke and "concierge_msg_inbox" in woke, woke
        said, _ = artist_waits.communicate(timeout=30)
        assert artist_waits.returncode == 3 and "TEST" not in said, "the bystander is not woken for another agent's mail"
        # Being told moved no reading position, and is not repeated by the hook or a second wait.
        assert cursors(d) is None, "a notice marks nothing read"
        assert hook(d, env, "auditor-1") == ""
        assert coord(d, env, "wait", "--agent", "auditor-1", "--room", ROOM, "--timeout", "0")[0] == 3
        code, listed = coord(d, env, "mail", "--agent", "auditor-1", "--json")
        assert code == 0 and json.loads(listed)["mail"][0]["unread"] == 1 and "TEST" not in listed, listed

        # The builder now waits for an answer. The auditor reads, acknowledges and replies.
        builder_waits = waiter(d, env, "builder-1")
        auditor = server(d, env)
        inbox = tool(auditor, 1, "concierge_msg_inbox", {"room": ROOM, "agent": "auditor-1"})
        assert [m["body"] for m in inbox["unread"]] == [SECRET], inbox
        acked = tool(auditor, 2, "concierge_msg_inbox", {"room": ROOM, "agent": "auditor-1", "ack": inbox["unread"][0]["cid"]})
        assert acked["read_through"] == 1 and acked["unread"] == [], acked
        assert coord(d, env, "mail", "--agent", "auditor-1") == (0, "No unread mail for auditor-1.")
        time.sleep(0.5)
        assert builder_waits.poll() is None, "an acknowledgment is not mail"
        tool(auditor, 3, "concierge_msg_send", {"room": ROOM, "from": "auditor-1", "to": ["builder-1"], "type": "review", "reply_to": sent["cid"], "body": SECRET})
        woke, _ = builder_waits.communicate(timeout=30)
        assert builder_waits.returncode == 0 and "1 unread in coord/test-mail-round, from auditor-1 (newest #2)" in woke, woke
        reply = tool(builder, 2, "concierge_msg_inbox", {"room": ROOM, "agent": "builder-1"})
        assert [(m["type"], m["reply_to"]) for m in reply["unread"]] == [("review", sent["cid"])], reply

        # Interrupted delivery: a waiter is killed, mail arrives while nobody waits, and
        # the next wait (a restart) returns it at once. The hook would say it too, once.
        killed = waiter(d, env, "auditor-1"); time.sleep(0.5); killed.kill(); killed.wait()
        tool(builder, 3, "concierge_msg_send", {"room": ROOM, "from": "builder-1", "to": ["*"], "type": "question", "body": SECRET})
        for p in (builder, auditor):
            p.stdin.close(); p.wait()
        # Failed delivery: the notice is chosen but its reader is gone, three ways. Each
        # says so without the message, remembers nothing, and the notice comes again.
        for failed in (["mail", "--agent", "auditor-1", "--new"], [*watch, "--timeout", "0"]):
            code, trouble = lost(d, env, *failed)
            assert code == 4 and "could not be written" in trouble and "TEST" not in trouble, (failed, code, trouble)
        with gone() as out:
            said, trouble = hook_run(d, env, "auditor-1", stdout=out)
        assert "could not be written" in trouble and "TEST" not in trouble, trouble
        held = ["mail", "--agent", "auditor-1", "--new", "--hold", "--json"]
        first = coord(d, env, *held)
        assert first == coord(d, env, *held) and json.loads(first[1])["mail"][0]["unread"] == 1, "a held notice is repeated"
        assert cursors(d).count("auditor-1") == 2, "still only the one acknowledgment (position and mark)"
        code, said = coord(d, env, *watch, "--timeout", "0")
        assert code == 0 and "1 unread" in said and "1 asking for the owner" in said, (code, said)
        assert coord(d, env, *watch, "--timeout", "0")[0] == 3, "given once it went out"
        assert json.loads(coord(d, env, *held)[1])["mail"] == []
        assert hook(d, env, "auditor-1") == "", "already told by the wait"
        told = hook(d, env, "owner")
        assert told.startswith("Concierge mail for owner: 1 unread in coord/test-mail-round, from builder-1 (newest #3, 1 asking for the owner)."), told
        assert hook(d, env, "owner") == "", "said once: the hook confirmed its own notice"
        assert hook(d, dict(env, CONCIERGE_MAIL_DISABLE="1"), "artist-1") == "", "switched off"
        assert "1 unread" in hook(d, env, "artist-1")
        # The room itself is whole after all of it.
        check = server(d, env)
        thread = tool(check, 1, "concierge_msg_thread", {"room": ROOM})
        assert [(m["clock"], m["from"], m["type"]) for m in thread["messages"]] == [(1, "builder-1", "handoff"), (2, "auditor-1", "review"), (3, "builder-1", "question")], thread
        check.stdin.close(); check.wait()
        sys.stdout.write(f"ok  {backend}\n")
sys.stdout.write("mail round passed\n")
