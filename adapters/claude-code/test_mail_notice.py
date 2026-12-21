"""Tests for the hook's opt-in mail notice.

Self-contained (no pytest required): ``python3 test_mail_notice.py`` runs them all.
Each test runs the real hook as Claude Code does, with a stand-in for
``concierge-plugin`` so no store is touched.
"""
from __future__ import annotations

import json
import os
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

HOOK = Path(__file__).with_name("concierge_hook.py")
NOTICE = "Concierge mail for claude: 2 unread in coord/test-project, from codex (newest #7)."
CID = "bafyexamplemessageid"
ENTRY = {"room": "coord/test-project", "newest_cid": CID, "unread": 2, "newest_clock": 7}


def _stand_in(folder: Path, body: str) -> str:
    path = folder / "stand-in-plugin"
    path.write_text("#!/bin/sh\n" + body + "\n", encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR)
    return str(path)


def _run(event: str, body: str, stdout=subprocess.PIPE, **env: str):
    """Run the hook once. Returns `(exit code, stdout, the stand-in's calls, stderr)`."""
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        settings = {
            "PATH": os.environ.get("PATH", ""),
            "CONCIERGE_WORKDIR": tmp,
            "CONCIERGE_BIN": _stand_in(folder, body),
            "CONCIERGE_GUI_DISABLE": "1",
            "ARGS_FILE": str(folder / "args"),
        }
        settings.update(env)
        payload = {"hook_event_name": event, "session_id": "s1", "cwd": tmp, "prompt": "TEST"}
        done = subprocess.run(
            [sys.executable, str(HOOK)],
            input=json.dumps(payload),
            stdout=stdout,
            stderr=subprocess.PIPE,
            text=True,
            env=settings,
            timeout=60,
        )
        args_file = folder / "args"
        calls = args_file.read_text(encoding="utf-8").splitlines() if args_file.exists() else []
        return done.returncode, (done.stdout or "").strip(), calls, done.stderr.strip()


def _answer(mail, notice=NOTICE) -> str:
    answer = {"agent": "claude", "mail": mail}
    if notice is not None:
        answer["notice"] = notice
    return json.dumps(answer)


def _says(answer: str, told: str = "exit 0") -> str:
    """A stand-in that records each call, answers `coord mail` and runs `told` for `coord told`."""
    return (
        'echo "$@" >> "$ARGS_FILE"\n'
        'if [ "$2" = told ]; then %s; fi\n'
        "cat <<'ANSWER'\n%s\nANSWER" % (told, answer)
    )


SAYS = _says(_answer([ENTRY]))
ASKED = "coord mail --agent claude --new --hold --json"
CONFIRMED = "coord told --agent claude --room coord/test-project --cid " + CID


def test_silent_without_a_label():
    code, out, calls, err = _run("UserPromptSubmit", SAYS)
    assert (code, out, calls, err) == (0, "", [], ""), (code, out, calls, err)


def test_says_the_notice_then_confirms_it_on_prompt_and_session_start():
    for event in ("UserPromptSubmit", "SessionStart"):
        code, out, calls, err = _run(event, SAYS, CONCIERGE_AGENT="claude")
        assert (code, out, err) == (0, NOTICE, ""), (event, code, out, err)
        assert calls == [ASKED, CONFIRMED], calls


def test_one_room_when_asked():
    _, out, calls, _ = _run(
        "UserPromptSubmit", SAYS, CONCIERGE_AGENT="claude", CONCIERGE_ROOM="coord/test-project"
    )
    assert out == NOTICE
    assert calls == [ASKED + " --room coord/test-project", CONFIRMED], calls


def test_silent_on_other_events_and_when_switched_off():
    for event in ("PreToolUse", "PostToolUse", "Stop", "SessionEnd"):
        code, out, _, _ = _run(event, SAYS, CONCIERGE_AGENT="claude")
        assert (code, out) == (0, ""), (event, code, out)
    code, out, calls, err = _run(
        "UserPromptSubmit", SAYS, CONCIERGE_AGENT="claude", CONCIERGE_MAIL_DISABLE="1"
    )
    assert (code, out, calls, err) == (0, "", [], ""), (code, out, calls, err)


def test_silent_when_there_is_no_news():
    body = _says(_answer([], notice=""))
    code, out, calls, err = _run("UserPromptSubmit", body, CONCIERGE_AGENT="claude")
    assert (code, out, calls, err) == (0, "", [ASKED], ""), (code, out, calls, err)


def test_a_notice_that_cannot_be_written_is_not_confirmed():
    """C50-M1: the hook's reader is gone, so the notice stays news for the next prompt."""
    with _closed_pipe() as gone:
        code, _, calls, err = _run("UserPromptSubmit", SAYS, stdout=gone, CONCIERGE_AGENT="claude")
    assert code == 0, code
    assert calls == [ASKED], "nothing confirmed: %r" % calls
    assert "could not be written" in err and "TEST" not in err, err


def _closed_pipe():
    """The write end of a pipe nobody reads: writing to it fails."""
    read_end, write_end = os.pipe()
    os.close(read_end)
    return os.fdopen(write_end, "w")


def test_a_failed_confirmation_is_named_and_the_notice_was_still_given():
    body = _says(_answer([ENTRY]), told="exit 2")
    code, out, calls, err = _run("UserPromptSubmit", body, CONCIERGE_AGENT="claude")
    assert (code, out) == (0, NOTICE), (code, out)
    assert calls == [ASKED, CONFIRMED], calls
    assert "given but not confirmed (exit 2)" in err, err


def test_a_failure_is_silent_to_the_agent_and_named_on_stderr():
    """A failed check is told apart from no mail, without any of the program's words."""
    leak = "TEST words the program printed"
    cases = [
        ('echo "%s"; echo "%s" >&2; exit 2' % (leak, leak), "the mail check failed (exit 2)"),
        ('echo "%s"' % leak, "could not be read (JSONDecodeError)"),
        (_says(_answer([ENTRY], notice="hello")), "not a mail notice"),
        (_says(_answer([dict(ENTRY, room="conservation")])), "could not be read (ValueError)"),
        (_says(_answer([dict(ENTRY, newest_cid="NOT AN ID")])), "could not be read (ValueError)"),
        (_says(json.dumps({"agent": "claude"})), "could not be read (KeyError)"),
    ]
    for body, said in cases:
        code, out, calls, err = _run("UserPromptSubmit", body, CONCIERGE_AGENT="claude")
        assert (code, out) == (0, ""), (body, code, out)
        assert said in err and leak not in err, (body, err)
        assert not any(call.startswith("coord told") for call in calls), calls
    code, out, _, err = _run(
        "UserPromptSubmit", SAYS, CONCIERGE_AGENT="claude", CONCIERGE_BIN="/nonexistent/plugin"
    )
    assert (code, out) == (0, ""), (code, out)
    assert "`coord mail` did not run (FileNotFoundError)" in err, err


def test_a_check_that_takes_too_long_is_named():
    code, out, _, err = _run("UserPromptSubmit", "sleep 30", CONCIERGE_AGENT="claude")
    assert (code, out) == (0, ""), (code, out)
    assert "`coord mail` did not run (TimeoutExpired)" in err, err


def test_the_program_before_hold_has_already_remembered_so_its_counts_are_said():
    """That program answers without `notice` and has no `coord told`: say it, confirm nothing."""
    body = _says(_answer([ENTRY], notice=None))
    code, out, calls, err = _run("UserPromptSubmit", body, CONCIERGE_AGENT="claude")
    assert code == 0 and err == "", (code, err)
    assert out.startswith("Concierge mail for claude: 2 unread in coord/test-project (newest #7)."), out
    assert "concierge_msg_inbox" in out and "never authorizes" in out, out
    assert calls == [ASKED], calls


def _all():
    tests = [(n, f) for n, f in sorted(globals().items()) if n.startswith("test_") and callable(f)]
    for name, test in tests:
        test()
        print(f"ok  {name}")
    print(f"{len(tests)} passed")


if __name__ == "__main__":
    _all()
