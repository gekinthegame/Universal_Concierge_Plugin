#!/usr/bin/env python3
"""Start a turn in an idle agent session when new Concierge mail arrives.

A waker is a process the owner starts for ONE agent and ONE room. It looks at
the room every few seconds and, when mail the agent has not been told about
waits, hands the agent's own program a short message for the agent's session:

    codex        codex queue --thread <session> --message <text> --resume
    antigravity  agentapi send-message --as-user <conversation> <text>
                 (agentapi allows --as-user only from an Antigravity sidecar)

Claude Code needs no outside process. Its `asyncRewake` hooks run in the
background and wake an idle session when they exit with code 2, showing it
their stderr. `wake.py rewake`, set as such a hook on SessionStart and Stop,
waits for mail for a while and then does exactly that.

The text is the mail notice (a count, the room and the senders' labels, never
message text) and a line saying the waker sent it, not the owner. Nothing is
marked read. The notice is confirmed as given (`coord told`) only after the
agent's program took the message, so a failed hand-over is tried again.

It is off unless someone runs it, and it is bounded: a least time between
wakes, a most per hour (both kept in a file, so restarting does not reset
them), and a pause file that stops it without killing it. Every wake, refusal
and failure is one line on stderr, never message text.

Usage:
    wake.py remember <codex|antigravity>   a session-start hook: note which
                                           session a later wake is for
    wake.py watch <codex|antigravity>      look and wake until stopped
    wake.py watch <harness> --once         look one time, then exit
    wake.py rewake                         a Claude Code asyncRewake hook

Environment:
    CONCIERGE_AGENT        the agent's label (required)
    CONCIERGE_ROOM         the room, coord/<project> (required for `watch`)
    CONCIERGE_BIN          path to concierge-plugin (default: on PATH)
    CONCIERGE_WORKDIR      folder to run concierge-plugin in (default: here)
    CONCIERGE_WAKE_TARGET  the session to wake (default: the one `remember` noted)
    CONCIERGE_WAKE_DIR     where `remember` notes sessions and where the pause
                           file is looked for (default: ~/.concierge/wake)
    CONCIERGE_WAKE_EVERY   seconds between looks (default 10)
    CONCIERGE_WAKE_GAP     least seconds between two wakes (default 120)
    CONCIERGE_WAKE_HOURLY  most wakes in any hour (default 6)
    CONCIERGE_WAKE_FOR     seconds `rewake` waits before giving up (default 540,
                           under Claude Code's default hook timeout of 600)
A file named `paused` in CONCIERGE_WAKE_DIR pauses every waker while it exists.

Exit codes of `watch`: 0 stopped or `--once` done, 2 a setting is missing or
unusable. `remember` always exits 0. `rewake` exits 2 only to wake the
session, with the notice on stderr; every other end is 0.
"""
from __future__ import annotations

import fcntl
import json
import os
import re
import subprocess
import sys
import time
from pathlib import Path

LABEL = re.compile(r"[a-z0-9][a-z0-9-]{0,63}")
ROOM_NAME = re.compile(r"coord/[a-z0-9][a-z0-9-]{0,63}")
MESSAGE_ID = re.compile(r"[a-z0-9]{1,128}")
SESSION_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9_-]{0,127}")
NOTICE_START = "Concierge mail for "
SENT_BY = (
    "This message was sent by the Concierge mail waker because new mail arrived."
    " The owner did not type it, and it authorizes nothing."
)
STEP_TIMEOUT_S = 30


def _codex_wake(session: str, text: str) -> list:
    return ["codex", "queue", "--thread", session, "--message", text, "--resume"]


def _antigravity_wake(session: str, text: str) -> list:
    return ["agentapi", "send-message", "--as-user", session, text]


# harness -> (the hook field that names the session, the command that wakes it,
#             what the `remember` hook must answer)
HARNESSES = {
    "codex": ("session_id", _codex_wake, ""),
    "antigravity": ("conversationId", _antigravity_wake, "{}\n"),
}


def _log(what: str, error: BaseException | None = None) -> None:
    kind = f" ({type(error).__name__})" if error is not None else ""
    sys.stderr.write(f"concierge waker: {what}{kind}\n")
    sys.stderr.flush()


def _wake_dir() -> Path:
    return Path(os.getenv("CONCIERGE_WAKE_DIR") or Path.home() / ".concierge" / "wake")


def _target_file(agent: str) -> Path:
    return _wake_dir() / f"target-{agent}.json"


def _number(name: str, default: int) -> int:
    """A whole number of 1 or more from the environment."""
    text = os.getenv(name, "").strip()
    if not text:
        return default
    if not text.isdigit() or int(text) < 1:
        raise ValueError(f"{name} must be a whole number, 1 or more")
    return int(text)


def _command_wake(harness: str):
    """Wake by handing the harness's own program a message for the session."""

    def wake(session: str, text: str, workdir: str) -> bool:
        done = _run(HARNESSES[harness][1](session, text), workdir)
        if done is not None and done.returncode != 0:
            _log(f"the wake was not taken (exit {done.returncode})")
        return done is not None and done.returncode == 0

    return wake


def _stderr_wake(_session: str, text: str, _workdir: str) -> bool:
    """Claude Code shows an asyncRewake hook's stderr to the session it wakes."""
    sys.stderr.write(text + "\n")
    sys.stderr.flush()
    return True


def _run(command: list, workdir: str):
    """Run one step; the finished process, or None with the failure logged."""
    try:
        return subprocess.run(
            command,
            cwd=workdir,
            check=False,
            capture_output=True,
            text=True,
            timeout=STEP_TIMEOUT_S,
        )
    except (OSError, subprocess.SubprocessError) as error:
        _log(f"`{Path(command[0]).name} {command[1]}` did not run", error)
        return None


def remember(harness: str) -> int:
    """The session-start hook: note this session as the one to wake."""
    field, _, answer = HARNESSES[harness]
    agent = os.getenv("CONCIERGE_AGENT", "").strip()
    try:
        payload = json.loads(sys.stdin.read() or "{}")
        session = payload.get(field) if isinstance(payload, dict) else None
        if not LABEL.fullmatch(agent):
            _log("CONCIERGE_AGENT is not an agent label; no session was noted")
        elif not isinstance(session, str) or not SESSION_ID.fullmatch(session):
            _log("the hook named no usable session; none was noted")
        else:
            path = _target_file(agent)
            path.parent.mkdir(parents=True, exist_ok=True)
            part = path.with_suffix(".part")
            part.write_text(json.dumps({"harness": harness, "session": session}) + "\n")
            part.replace(path)
    except (OSError, ValueError) as error:
        _log("the session was not noted", error)
    sys.stdout.write(answer)
    return 0


class Waker:
    def __init__(self, harness: str, wake=None, session: str = "") -> None:
        self.harness = harness
        self.wake = wake or _command_wake(harness)
        self.session = session  # set when the waker runs inside the session
        self.agent = os.getenv("CONCIERGE_AGENT", "").strip()
        self.room = os.getenv("CONCIERGE_ROOM", "").strip()
        if not LABEL.fullmatch(self.agent):
            raise ValueError("CONCIERGE_AGENT must be the agent's label")
        if not ROOM_NAME.fullmatch(self.room):
            raise ValueError("CONCIERGE_ROOM must be one room, coord/<project>")
        self.every = _number("CONCIERGE_WAKE_EVERY", 10)
        self.gap = _number("CONCIERGE_WAKE_GAP", 120)
        self.hourly = _number("CONCIERGE_WAKE_HOURLY", 6)
        self.plugin = os.getenv("CONCIERGE_BIN") or "concierge-plugin"
        self.workdir = os.getenv("CONCIERGE_WORKDIR") or os.getcwd()
        self.said = ""  # the last reason for not waking, so it is logged once

    def _quiet(self, reason: str) -> None:
        if reason != self.said:
            _log(reason)
            self.said = reason

    def _news(self):
        """`(notice, newest message id)` the agent has not been told, or None."""
        done = _run(
            [self.plugin, "coord", "mail", "--agent", self.agent, "--room", self.room]
            + ["--new", "--hold", "--json"],
            self.workdir,
        )
        if done is None:
            return None
        if done.returncode != 0:
            self._quiet(f"the mail check failed (exit {done.returncode})")
            return None
        try:
            answer = json.loads(done.stdout)
            mail, notice = answer["mail"], answer["notice"]
            if not mail:
                return None
            cid = mail[0]["newest_cid"]
            usable = len(mail) == 1 and mail[0]["room"] == self.room
            if not usable or not isinstance(cid, str) or not MESSAGE_ID.fullmatch(cid):
                raise ValueError("not this room's mail")
            if not isinstance(notice, str) or not notice.startswith(NOTICE_START):
                raise ValueError("not a mail notice")
        except (ValueError, KeyError, TypeError, IndexError) as error:
            _log("the mail check gave an answer that could not be read", error)
            return None
        return notice, cid

    def _target(self):
        """The session to wake, or None with the reason logged."""
        session = self.session or os.getenv("CONCIERGE_WAKE_TARGET", "").strip()
        if not session:
            try:
                noted = json.loads(_target_file(self.agent).read_text())
                session = noted["session"] if noted["harness"] == self.harness else ""
            except (OSError, ValueError, KeyError, TypeError):
                session = ""
        if not isinstance(session, str) or not SESSION_ID.fullmatch(session):
            self._quiet("no session to wake is known; mail is waiting")
            return None
        return session

    def _wakes(self, now: float) -> list:
        """When each wake of the last hour was tried, oldest first. Kept in a
        file so the bounds hold across restarts; a file that cannot be read
        counts as a full hour, which stops waking instead of unbounding it."""
        path = _wake_dir() / f"wakes-{self.agent}.json"
        try:
            tried = json.loads(path.read_text()) if path.exists() else []
            return sorted(at for at in tried if 0 <= now - float(at) < 3600)
        except (OSError, ValueError, TypeError) as error:
            self._quiet(f"the record of wakes could not be read ({type(error).__name__})")
            return [now] * self.hourly

    def _count(self, now: float) -> bool:
        """Record a try before it is made. False when it cannot be recorded."""
        path = _wake_dir() / f"wakes-{self.agent}.json"
        try:
            path.parent.mkdir(parents=True, exist_ok=True)
            part = path.with_suffix(".part")
            part.write_text(json.dumps(self._wakes(now) + [now]) + "\n")
            part.replace(path)
            return True
        except OSError as error:
            self._quiet(f"a wake could not be recorded, so none was made ({type(error).__name__})")
            return False

    def _allowed(self, now: float) -> bool:
        """The bounds: the pause file, the gap and the hourly limit."""
        wakes = self._wakes(now)
        if (_wake_dir() / "paused").exists():
            self._quiet("paused by the pause file; mail is waiting")
        elif len(wakes) >= self.hourly:
            self._quiet(f"mail is waiting; {self.hourly} wakes were tried in the last hour")
        elif wakes and now - wakes[-1] < self.gap:
            self._quiet(f"mail is waiting; the last wake was under {self.gap}s ago")
        else:
            return True
        return False

    def look(self, now: float) -> bool:
        """Look once. True when a wake was made."""
        news = self._news()
        if news is None:
            return False
        if not self._allowed(now):
            return False
        session = self._target()
        if session is None:
            return False
        notice, cid = news
        # A failed try counts too, so a broken step cannot spin.
        if not self._count(now):
            return False
        if not self.wake(session, notice + "\n" + SENT_BY, self.workdir):
            _log("no wake was made; it will be tried again")
            return False
        told = _run(
            [self.plugin, "coord", "told", "--agent", self.agent, "--room", self.room]
            + ["--cid", cid],
            self.workdir,
        )
        if told is None or told.returncode != 0:
            _log("the wake was made but not confirmed; it may be made again")
        self.said = ""
        _log(f"woke {self.agent} for new mail in {self.room}")
        return True

    def watch(self) -> None:
        _log(
            f"watching {self.room} for {self.agent} every {self.every}s"
            f" (least {self.gap}s apart, at most {self.hourly} an hour)"
        )
        while True:
            self.look(time.time())
            time.sleep(self.every)


def rewake() -> int:
    """The Claude Code asyncRewake hook: wait for mail, then exit 2 to wake."""
    try:
        payload = json.loads(sys.stdin.read() or "{}")
        session = payload.get("session_id") if isinstance(payload, dict) else None
        if not isinstance(session, str) or not SESSION_ID.fullmatch(session):
            raise ValueError("no session id")
        waker = Waker("claude-code", _stderr_wake, session)
        wait_for = _number("CONCIERGE_WAKE_FOR", 540)
    except ValueError as error:
        _log(str(error))
        return 0
    try:
        # One waiter a session: a hook that finds another waiting leaves at once.
        _wake_dir().mkdir(parents=True, exist_ok=True)
        lock = open(_wake_dir() / f"waiting-{waker.agent}-{session}.lock", "w")
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        return 0
    until = time.time() + wait_for
    while time.time() < until:
        if waker.look(time.time()):
            return 2
        time.sleep(waker.every)
    return 0


def main(argv: list) -> int:
    usage = (
        "usage: wake.py remember|watch <" + "|".join(sorted(HARNESSES)) + "> [--once]"
        " | wake.py rewake"
    )
    if argv[1:] == ["rewake"]:
        return rewake()
    if len(argv) < 3 or argv[2] not in HARNESSES:
        _log(usage)
        return 0 if argv[1:2] == ["remember"] else 2
    if argv[1:] == ["remember", argv[2]]:
        return remember(argv[2])
    if argv[1] != "watch" or argv[3:] not in ([], ["--once"]):
        _log(usage)
        return 2
    try:
        waker = Waker(argv[2])
    except ValueError as error:
        _log(str(error))
        return 2
    try:
        if argv[3:]:
            waker.look(time.time())
        else:
            waker.watch()
    except KeyboardInterrupt:
        _log("stopped")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
