#!/usr/bin/env python3
"""Start a turn in an idle agent session when new Concierge mail arrives.

A waker serves ONE agent and ONE room. When mail the agent has not been told
about waits there, it hands the agent's own program a short message for the
agent's session (see wake_doors.py for each program's door):

    codex        codex queue --thread <session> --message <text> --resume
    antigravity  agentapi send-message --as-user <conversation> <text>
                 (run as an Antigravity sidecar that has a projectId)
    claude-code  `wake.py rewake` as an asyncRewake hook, which exits 2
    claude-app   typed into the Claude desktop app's message box (macOS),
                 after the checks in wake_doors.ClaudeApp

The text is the mail notice (a count, the room and the senders' labels, never
message text), a line saying the waker sent it and not the owner, and a
reference to find it again. Nothing is marked read.

A hand-over is not a wake. The waker notes each hand-over as pending and
confirms the notice as given (`coord told`) only on a receipt: the session's
own record of its conversation gaining the reference of exactly this mail (see
wake_doors.py). Nothing else a session does counts. A pending hand-over is

    reserved   counted and about to be made. Still so after RESERVED_S seconds,
               its waker died before making it: it is made again. Not so for a
               door that says a lost try may have been sent (`careful`): that
               one becomes `unsure`.
    unsure     it may or may not have been sent. Never made again for the same
               mail, whatever the settings and however often the waker is
               started again. Only the agent dealing with its mail ends it.
    failed     the program refused it: made again when the limits allow.
    handed     the program accepted it. With no receipt after
               CONCIERGE_WAKE_RETRY seconds it is made again, at most
               CONCIERGE_WAKE_TRIES times for one message. After that the
               notice is left for the session's next prompt; it is never
               marked as given without a receipt.

Bounds, shared by every waker of an agent and decided under one lock (see
wake_state.py): a least time between hand-overs, a most per hour, one pending
hand-over a room, and a pause file. A failed try counts. Anything that cannot
be read or written means no hand-over. Every hand-over, receipt, refusal and
failure is one line on stderr, never message text or a program's own words.

Usage:
    wake.py remember <codex|antigravity>   a hook: note this session as the one
                                           to wake, if it works in the project
    wake.py watch <codex|antigravity|antigravity-message|claude-app|claude-app-ax>
                                           look and hand over until stopped
    wake.py watch <harness> --once         look one time, then exit
    wake.py rewake                         a Claude Code asyncRewake hook

Environment:
    CONCIERGE_AGENT         the agent's label (required)
    CONCIERGE_ROOM          the room, coord/<project> (required)
    CONCIERGE_WAKE_PROJECT  `remember`: the project's folder. Only a session
                            working inside it is noted for this room.
    CONCIERGE_BIN           path to concierge-plugin (default: on PATH)
    CONCIERGE_WORKDIR       folder to run concierge-plugin in (default: here)
    CONCIERGE_WAKE_TARGET   the session to wake (default: the one `remember` noted)
    CONCIERGE_WAKE_DIR      the waker's records (default: ~/.concierge/wake)
    CONCIERGE_WAKE_EVERY    seconds between looks (default 10)
    CONCIERGE_WAKE_GAP      least seconds between two hand-overs (default 120)
    CONCIERGE_WAKE_HOURLY   most hand-overs in any hour (default 6)
    CONCIERGE_WAKE_RETRY    seconds before an untaken hand-over is made again (default 900)
    CONCIERGE_WAKE_TRIES    most accepted hand-overs of one message (default 3)
    CONCIERGE_WAKE_FOR      seconds `rewake` waits for mail (default 540, under
                            Claude Code's default hook timeout of 600, which
                            it enforces). Then, without CONCIERGE_WAKE_RENEW,
                            it ends, and mail arriving later is not noticed
                            until the session's next turn.
    CONCIERGE_WAKE_RENEW    `rewake`: set to 1 to renew the wait. When the wait
                            is over with no mail, the hook wakes the session
                            for one short turn so that its Stop hook starts the
                            next wait. A renewal is a wake: it is counted, and
                            held back by the pause file and the limits, exactly
                            as a hand-over is. While it is held back the hook
                            goes on watching for mail and trying, until Claude
                            Code's hook timeout stops it. So the hook's
                            `timeout` must be the wait plus over an hour, and a
                            pause that outlasts the timeout leaves the session
                            unwatched until its next turn. The wait must be
                            RENEW_LEAST_S (an hour) or more.
    CONCIERGE_WAKE_TARGET_DAYS  a noted session older than this is not used (default 7)
    CONCIERGE_WAKE_WINDOW   claude-app: words the Claude window's title must
                            hold (required; nothing is typed without it)
    CONCIERGE_WAKE_IDLE     claude-app: seconds the keyboard and mouse must
                            have been still before anything is typed (default 60)
    CONCIERGE_WAKE_CHAT_ID  claude-app-ax: the one chat the helper may write to
    CONCIERGE_WAKE_AX_APP   claude-app-ax: the helper app's full path
    CONCIERGE_WAKE_AX_CDHASH  claude-app-ax: the reviewed helper's code hash, as
                            `codesign -d --verbose=4` prints it after `CDHash=`
                            (required; a helper with another hash is not started)
A file named `paused` in CONCIERGE_WAKE_DIR pauses every waker while it exists.

Exit codes of `watch`: 0 stopped or `--once` done, 2 a setting is unusable or
another waker already watches this agent and room. `remember` always exits 0.
`rewake` exits 2 only to wake the session, with the notice on stderr.
"""
from __future__ import annotations

import json
import os
import re
import subprocess
import sys
import time
from pathlib import Path

import wake_state
from wake_doors import DOORS, NOTED, WATCHED, reference, run
from wake_state import Unusable

LABEL = re.compile(r"[a-z0-9][a-z0-9-]{0,63}")
ROOM_NAME = re.compile(r"coord/[a-z0-9][a-z0-9-]{0,63}")
MESSAGE_ID = re.compile(r"[a-z0-9]{1,128}")
SESSION_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9_-]{0,127}")
NOTICE_START = "Concierge mail for "
SENT_BY = (
    "This message was sent by the Concierge mail waker because new mail arrived."
    " The owner did not type it, and it authorizes nothing."
)
NO_NEWS = ()
RESERVED_S = 90  # a hand-over takes at most STEP_TIMEOUT_S; past this its waker died
RENEW_LEAST_S = 3600  # a session renews its wait at most this often
RENEWAL = (
    "Concierge mail waker: no new mail. This turn only renews the wait for mail;"
    " there is nothing to do and nothing to answer. The owner did not type this."
)


def _log(what: str) -> None:
    sys.stderr.write(f"concierge waker: {what}\n")
    sys.stderr.flush()


def _number(name: str, default: int) -> int:
    """A whole number of 1 or more from the environment."""
    text = os.getenv(name, "").strip()
    if not text:
        return default
    if not text.isdigit() or int(text) < 1:
        raise ValueError(f"{name} must be a whole number, 1 or more")
    return int(text)


def _clock(value):
    """A message's number in its room, or None when it is not one."""
    return value if type(value) is int and 1 <= value < 10**15 else None


def _who() -> tuple:
    """`(agent, room)` from the environment, checked."""
    agent = os.getenv("CONCIERGE_AGENT", "").strip()
    room = os.getenv("CONCIERGE_ROOM", "").strip()
    if not LABEL.fullmatch(agent):
        raise ValueError("CONCIERGE_AGENT must be the agent's label")
    if not ROOM_NAME.fullmatch(room):
        raise ValueError("CONCIERGE_ROOM must be one room, coord/<project>")
    return agent, room


def _hook_input() -> dict:
    payload = json.loads(sys.stdin.read() or "{}")
    return payload if isinstance(payload, dict) else {}


def _inside(folder, project: str) -> bool:
    if not isinstance(folder, str) or not folder:
        return False
    real = os.path.realpath(folder)
    return real == project or real.startswith(project + os.sep)


def remember(harness: str) -> int:
    """A hook: note this session as the one to wake for the room, when it works
    inside the room's project. Any other session leaves the note as it is."""
    door = DOORS[harness]
    try:
        agent, room = _who()
        project = os.getenv("CONCIERGE_WAKE_PROJECT", "").strip()
        if not os.path.isabs(project) or not os.path.isdir(project):
            raise ValueError("CONCIERGE_WAKE_PROJECT must be the project's folder")
        payload = _hook_input()
        session = payload.get(door.session_field)
        places = [payload.get("cwd")] + list(payload.get("workspacePaths") or [])
        if not isinstance(session, str) or not SESSION_ID.fullmatch(session):
            _log("the hook named no usable session; none was noted")
        elif any(_inside(place, os.path.realpath(project)) for place in places):
            note = {"harness": harness, "session": session, "room": room, "seen": time.time()}
            wake_state.write_json(wake_state.target_file(agent, room), note)
    except (OSError, ValueError, TypeError, Unusable) as error:
        _log(f"the session was not noted: {error}")
    sys.stdout.write(door.hook_answer)
    return 0


class Waker:
    def __init__(self, harness: str, session: str = "", record: str = "") -> None:
        self.harness, self.door = harness, DOORS[harness]()
        self.session = session  # set when the waker runs inside the session,
        self.record = record  # with the path of the session's own transcript
        self.tries = _number("CONCIERGE_WAKE_TRIES", 3)
        self.agent, self.room = _who()
        self.every = _number("CONCIERGE_WAKE_EVERY", 10)
        self.retry = _number("CONCIERGE_WAKE_RETRY", 900)
        self.stale = _number("CONCIERGE_WAKE_TARGET_DAYS", 7) * 86400
        gap, hourly = _number("CONCIERGE_WAKE_GAP", 120), _number("CONCIERGE_WAKE_HOURLY", 6)
        self.book = wake_state.Book(self.agent, gap, hourly)
        self.plugin = os.getenv("CONCIERGE_BIN") or "concierge-plugin"
        self.workdir = os.getenv("CONCIERGE_WORKDIR") or os.getcwd()
        self.triage_resident = os.getenv("CONCIERGE_WAKE_TRIAGE_RESIDENT", "").strip()
        self.triage_script = (
            os.getenv("CONCIERGE_WAKE_TRIAGE_SCRIPT", "").strip()
            or str(Path.home() / ".local/share/concierge/homestead-tools/gemma_resident_triage.py")
        )
        self.triage_timeout = _number("CONCIERGE_WAKE_TRIAGE_TIMEOUT", 90)
        self.said = ""  # the last reason for not handing over, so it is logged once
        # The room's own numbers from the last mail check, when it gave them: how far
        # the agent has acknowledged, and the newest message's number. None otherwise.
        self.read = self.newest = None

    def _quiet(self, reason: str) -> None:
        if reason != self.said:
            _log(reason)
            self.said = reason

    def _coord(self, *args: str):
        done = run([self.plugin, "coord", *args, "--agent", self.agent, "--room", self.room], self.workdir)
        if isinstance(done, str):
            self._quiet(f"`coord {args[0]}` did not run ({done})")
            return None
        if done.returncode != 0:
            self._quiet(f"`coord {args[0]}` failed (exit {done.returncode})")
            return None
        return done

    def _news(self):
        """`(notice, newest message id)` the agent has not been told; NO_NEWS
        when there is none; None when the room could not be asked."""
        self.read = self.newest = None
        done = self._coord("mail", "--new", "--hold", "--json")
        if done is None:
            return None
        try:
            answer = json.loads(done.stdout)
            mail, notice = answer["mail"], answer["notice"]
            if not mail:
                return NO_NEWS
            cid = mail[0]["newest_cid"]
            usable = len(mail) == 1 and mail[0]["room"] == self.room
            if not usable or not isinstance(cid, str) or not MESSAGE_ID.fullmatch(cid):
                raise ValueError("not this room's mail")
            if not isinstance(notice, str) or not notice.startswith(NOTICE_START):
                raise ValueError("not a mail notice")
            self.read, self.newest = (_clock(mail[0].get(name)) for name in ("read_through", "newest_clock"))
        except (ValueError, KeyError, TypeError, IndexError) as error:
            self._quiet(f"the mail check gave an answer that could not be read ({type(error).__name__})")
            return None
        return notice, cid

    def told(self, cid: str) -> None:
        if self._coord("told", "--cid", cid) is None:
            _log("the hand-over was taken but not confirmed; the notice may come again")

    def _triage_skip(self, cid: str) -> bool:
        """Ask the configured Concierge resident whether `cid` is FYI-only.
        Fails open to False (wake normally) on any timeout, error, or bad JSON."""
        if not self.triage_resident:
            return False
        command = [
            sys.executable,
            self.triage_script,
            "--agent", self.agent,
            "--room", self.room,
            "--cid", cid,
            "--resident", self.triage_resident,
            "--plugin", self.plugin,
            "--workdir", self.workdir,
            "--timeout", str(self.triage_timeout),
            "--cache-dir", str(wake_state.wake_dir()),
        ]
        try:
            done = subprocess.run(
                command,
                cwd=self.workdir,
                check=False,
                capture_output=True,
                text=True,
                timeout=self.triage_timeout + 15,
            )
        except (OSError, subprocess.SubprocessError):
            return False
        if done.returncode != 0:
            return False
        try:
            verdict = json.loads((done.stdout or "").strip())
        except ValueError:
            return False
        if isinstance(verdict, dict) and verdict.get("decision") == "SKIP":
            self.told(cid)
            _log(f"resident triage ({self.triage_resident}) skipped FYI-only mail; no paid wake")
            return True
        return False

    def _noted(self, now: float):
        """The session `remember` noted for this room, or None."""
        note = wake_state.read_json(wake_state.target_file(self.agent, self.room), None)
        usable = (
            type(note) is dict
            and note.get("harness") == (self.door.noted_as or self.harness)
            and note.get("room") == self.room
            and isinstance(note.get("session"), str)
            and SESSION_ID.fullmatch(note["session"]) is not None
            and wake_state.is_time(note.get("seen"))
        )
        if usable and now - note["seen"] > self.stale:
            self._quiet("the noted session is too old to use; mail is waiting")
            return None
        return note if usable else None

    def _target(self, noted):
        """The session to hand over to, or None with the reason logged."""
        session = self.session or self.door.session or os.getenv("CONCIERGE_WAKE_TARGET", "").strip()
        session = session or (noted["session"] if noted else "")
        if not SESSION_ID.fullmatch(session):
            self._quiet("no session to wake is known for this room; mail is waiting")
            return None
        return session

    def _blocked(self, entry: dict, news, now: float) -> bool:
        """Deal with the room's pending hand-over. True while nothing may be
        handed over; False when `entry` should be made again or replaced."""
        if news == NO_NEWS:
            self.book.settle(self.room, entry["cid"])
            _log("the notice was confirmed elsewhere (the session's own prompt notice)")
            return True
        if self.door.taken(entry):
            self.told(entry["cid"])
            self.book.settle(self.room, entry["cid"])
            _log(f"{self.agent}'s session took the hand-over")
            return True  # anything newer is news at the next look
        # A clock set back makes a hand-over look younger, never older.
        age, state = max(0.0, now - entry["at"]), entry["state"]
        if state == "reserved" and age < RESERVED_S:
            self._quiet("a hand-over is being made")
            return True
        if entry["cid"] == news[1]:
            lost = state == "reserved" and age >= RESERVED_S and entry.get("careful")
            if lost:
                self.book.lost(self.room, entry["cid"])
            if lost or state == "unsure":
                self._quiet("a hand-over of this mail may have been sent and was not seen to be taken;"
                            " it is not sent again for this mail")
                return True
        if state == "handed" and age < self.retry:
            # The agent has acknowledged its inbox up to the handed-over mail or past
            # it, and there is newer mail: that hand-over did its work, so the wait
            # for it ends here. Nothing is logged: the gap and the hourly limit still
            # hold the newer mail back, and say so themselves. Only `handed` ends this
            # way; `reserved` and `unsure` are decided above, as before.
            if entry["cid"] != news[1] and self._read_past(entry):
                return False
            self._quiet("handed over; the session has not taken it yet")
            return True
        if state == "handed" and entry["cid"] == news[1] and entry["handed"] >= self.tries:
            self._quiet(
                f"handed over {entry['handed']} times and never seen to be taken;"
                " the notice is left for the session's next prompt"
            )
            return True
        return False

    def _read_past(self, entry: dict) -> bool:
        """Has the agent acknowledged its inbox up to the mail of this hand-over?
        True only when both numbers are known: the one written down when the
        hand-over was made, and the one the room gives now."""
        handed = _clock(entry.get("clock"))
        return handed is not None and self.read is not None and self.read >= handed

    def look(self, now: float) -> bool:
        """Look once. True when a hand-over was made."""
        try:
            return self._look(now)
        except Unusable as error:
            self._quiet(f"no hand-over: {error}")
            return False

    def _look(self, now: float) -> bool:
        news = self._news()
        if news is None:
            return False
        noted = self._noted(now)
        before = self.book.pending().get(self.room)
        if before is not None and self._blocked(before, news, now):
            return False
        if news == NO_NEWS:
            return False
        notice, cid = news
        if self._triage_skip(cid):
            return False
        unready = self.door.ready()
        if unready:
            self._quiet(f"mail is waiting; {unready}")
            return False
        session = self._target(noted)
        if session is None:
            return False
        record = self.door.record(session, self.record)
        again = before["handed"] if before and before["cid"] == cid else 0
        entry = {"cid": cid, "session": session, "at": now, "record": record,
                 "mark": self.door.mark(record), "state": "reserved", "handed": again,
                 "careful": bool(self.door.careful)}
        if self.newest is not None:
            entry["clock"] = self.newest  # the mail's number in the room, for `_read_past`
        why = self.book.reserve(now, self.room, entry, before)
        if why:
            self._quiet(f"mail is waiting; {why}")
            return False
        text = "\n".join([notice, SENT_BY, reference(cid)])
        problem = self.door.hand_over(session, text, self.workdir)
        # A hand-over whose outcome the door could not see may have been sent. That is
        # written down as a state of its own (`unsure`), never as a number of tries.
        unsure = not problem and bool(self.door.unsure)
        self.book.made(self.room, cid, not problem, unsure)
        if problem:
            _log(f"not handed over: {problem}; it will be tried again")
            return False
        self.said = ""
        if unsure:
            _log(f"handed over to {self.agent}'s session, but {self.door.unsure};"
                 " it is not sent again for this mail")
            return True
        _log(f"handed over to {self.agent}'s session; waiting for it to take it")
        return True

    def watch(self) -> None:
        _log(
            f"watching {self.room} for {self.agent} every {self.every}s"
            f" (least {self.book.gap}s apart, at most {self.book.hourly} an hour)"
        )
        while True:
            self.look(time.time())
            time.sleep(self.every)


def _record_path(payload: dict) -> str:
    """The session's transcript, as its hook names it; "" when it names none."""
    path = payload.get("transcript_path")
    return path if isinstance(path, str) and os.path.isabs(path) and path.endswith(".jsonl") else ""


def rewake() -> int:
    """The Claude Code asyncRewake hook: wait for mail, then exit 2 to wake."""
    try:
        payload = _hook_input()
        session = payload.get("session_id")
        if not isinstance(session, str) or not SESSION_ID.fullmatch(session):
            raise ValueError("the hook named no usable session")
        waker = Waker("claude-code", session, _record_path(payload))
        wait_for = _number("CONCIERGE_WAKE_FOR", 540)
        renew = os.getenv("CONCIERGE_WAKE_RENEW", "").strip() == "1"
        if renew and wait_for < RENEW_LEAST_S:
            raise ValueError(f"with CONCIERGE_WAKE_RENEW, CONCIERGE_WAKE_FOR must be {RENEW_LEAST_S} or more")
        return _wait_to_wake(waker, session, wait_for, renew)
    except ValueError as error:
        _log(str(error))
    except Unusable as error:
        _log(f"no hand-over: {error}")
    return 0


def _wait_to_wake(waker: Waker, session: str, wait_for: int, renew: bool) -> int:
    # One waiter a session: a hook that finds another waiting leaves at once.
    with wake_state.held(f"waiting-{waker.agent}-{session}.lock", wait=False) as alone:
        if not alone:
            return 0
        due = time.time() + wait_for
        while True:
            if waker.look(time.time()):
                return 2
            if time.time() >= due:
                if not renew:
                    return 0
                held_back = waker.book.count(time.time())
                if not held_back:
                    sys.stderr.write(RENEWAL + "\n")
                    return 2
                waker._quiet(f"the wait is over; its renewal is held back: {held_back}")
            time.sleep(waker.every)


def watch(harness: str, once: bool) -> int:
    try:
        waker = Waker(harness)
    except ValueError as error:
        _log(str(error))
        return 2
    name = f"watching-{waker.agent}-{wake_state.room_slug(waker.room)}.lock"
    try:
        with wake_state.held(name, wait=False) as alone:
            if not alone:
                _log(f"another waker already watches {waker.room} for {waker.agent}")
                return 2
            waker.look(time.time()) if once else waker.watch()
    except Unusable as error:
        _log(f"no hand-over: {error}")
        return 2
    except KeyboardInterrupt:
        _log("stopped")
    return 0


def main(argv: list) -> int:
    usage = "usage: wake.py remember|watch <" + "|".join(WATCHED) + "> [--once] | wake.py rewake"
    if argv[1:] == ["rewake"]:
        return rewake()
    if len(argv) < 3 or argv[2] not in WATCHED:
        _log(usage)
        return 0 if argv[1:2] == ["remember"] else 2
    if argv[1:] == ["remember", argv[2]]:
        if argv[2] in NOTED:
            return remember(argv[2])
        _log(f"{argv[2]} has no session to note")
        return 0
    if argv[1] != "watch" or argv[3:] not in ([], ["--once"]):
        _log(usage)
        return 2
    return watch(argv[2], bool(argv[3:]))


if __name__ == "__main__":
    sys.exit(main(sys.argv))
