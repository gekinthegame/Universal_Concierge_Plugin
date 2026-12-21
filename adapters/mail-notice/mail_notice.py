#!/usr/bin/env python3
"""A harness hook that tells its agent when new Concierge mail waits.

For harnesses whose hooks can put text in front of the model: Codex and
Antigravity. Wired to the harness's session-start and before-the-prompt events,
it asks ``concierge-plugin coord mail --new --hold --json`` and passes the
notice on in the shape that harness reads. The notice is a count, the room and
the senders' labels, never message text, and it marks nothing read. It is
confirmed as given (``coord told``) only after it was written out, so a notice
that could not be written is given again next time.

It never blocks the session: every path exits 0, and a failure is one line on
stderr naming the step and the kind of failure, never the program's words.
It starts no turn; the agent hears at its next session start or prompt.

Usage (the harness gives the hook's JSON on stdin):
    mail_notice.py codex
    mail_notice.py antigravity

Environment:
    CONCIERGE_AGENT         this session's agent label (e.g. "codex"). Unset,
                            the hook stays silent.
    CONCIERGE_ROOM          limit notices to one room (coord/<project>)
    CONCIERGE_MAIL_DISABLE  "1" to switch notices off
    CONCIERGE_BIN           path to concierge-plugin (default: on PATH)
    CONCIERGE_WORKDIR       folder to run concierge-plugin in (default: the
                            session's cwd as the harness reports it)
"""
from __future__ import annotations

import json
import os
import re
import subprocess
import sys

MAIL_TIMEOUT_S = 10
ROOM_NAME = re.compile(r"coord/[a-z0-9][a-z0-9-]{0,63}")
MESSAGE_ID = re.compile(r"[a-z0-9]{1,128}")
NOTICE_START = "Concierge mail for "


def _trouble(what: str, error: BaseException | None = None) -> None:
    kind = f" ({type(error).__name__})" if error is not None else ""
    sys.stderr.write(f"concierge mail hook: {what}{kind}\n")


def _codex_asks(payload: dict) -> bool:
    return payload.get("hook_event_name") in {"SessionStart", "UserPromptSubmit"}


def _antigravity_asks(payload: dict) -> bool:
    """Session start, and the first model call of a turn. Antigravity runs
    PreInvocation before every model call; later calls of a turn are skipped."""
    event = payload.get("hookEventName")
    return event == "SessionStart" or (
        event == "PreInvocation" and payload.get("invocationNum", 0) == 0
    )


def _codex_says(notice: str) -> str:
    """Codex adds a hook's plain stdout to the model's context."""
    return notice + "\n" if notice else ""


def _antigravity_says(notice: str) -> str:
    """Antigravity reads one JSON object, strictly: no key it does not know."""
    if not notice:
        return "{}\n"
    step = {"systemMessage": {"systemMessage": notice}}
    return json.dumps({"injectSteps": [step]}) + "\n"


# harness -> (does this event ask for a mail check, how a notice is written)
HARNESSES = {
    "codex": (_codex_asks, _codex_says),
    "antigravity": (_antigravity_asks, _antigravity_says),
}


def _disabled() -> bool:
    return os.getenv("CONCIERGE_MAIL_DISABLE", "").lower() in {"1", "true", "yes", "on"}


def _coord(workdir: str, *args: str):
    """Run `concierge-plugin coord …`; the finished process, or None with the
    failure named on stderr."""
    try:
        return subprocess.run(
            [os.getenv("CONCIERGE_BIN") or "concierge-plugin", "coord", *args],
            cwd=workdir,
            check=False,
            capture_output=True,
            text=True,
            timeout=MAIL_TIMEOUT_S,
        )
    except (OSError, subprocess.SubprocessError) as error:
        _trouble(f"`coord {args[0]}` did not run", error)
        return None


def _is_room_mail(entry) -> bool:
    return (
        isinstance(entry, dict)
        and isinstance(entry.get("room"), str)
        and ROOM_NAME.fullmatch(entry["room"]) is not None
        and isinstance(entry.get("newest_cid"), str)
        and MESSAGE_ID.fullmatch(entry["newest_cid"]) is not None
    )


def _news(workdir: str, agent: str):
    """What the agent has not been told yet: `(notice, rooms to confirm)`.
    No news is `("", [])`; so is any failure, which is named on stderr."""
    command = ["mail", "--agent", agent, "--new", "--hold", "--json"]
    room = os.getenv("CONCIERGE_ROOM", "").strip()
    if room:
        command += ["--room", room]
    done = _coord(workdir, *command)
    if done is None:
        return "", []
    if done.returncode != 0:
        _trouble(f"the mail check failed (exit {done.returncode})")
        return "", []
    try:
        answer = json.loads(done.stdout)
        mail, notice = answer["mail"], answer["notice"]
        if not all(_is_room_mail(m) for m in mail):
            raise ValueError("an entry is not room mail")
        if not isinstance(notice, str) or (mail and not notice.startswith(NOTICE_START)):
            raise ValueError("the notice is not a mail notice")
    except (ValueError, KeyError, TypeError) as error:
        _trouble("the mail check gave an answer that could not be read", error)
        return "", []
    if not mail:
        return "", []
    return notice, [(m["room"], m["newest_cid"]) for m in mail]


def _told(workdir: str, agent: str, rooms: list) -> None:
    for room, cid in rooms:
        done = _coord(workdir, "told", "--agent", agent, "--room", room, "--cid", cid)
        if done is not None and done.returncode != 0:
            _trouble(
                f"the mail notice was given but not confirmed (exit {done.returncode});"
                " it will be given again"
            )


def _write(text: str) -> bool:
    """Write the hook's answer. False, with stdout pointed at nowhere so Python
    does not fail again on exit, when it could not be written."""
    try:
        sys.stdout.write(text)
        sys.stdout.flush()
        return True
    except OSError as error:
        _trouble("the hook's answer could not be written", error)
        os.dup2(os.open(os.devnull, os.O_WRONLY), sys.stdout.fileno())
        return False


def _payload() -> dict:
    try:
        raw = sys.stdin.read()
        payload = json.loads(raw) if raw.strip() else {}
    except (OSError, ValueError) as error:
        _trouble("the hook's input could not be read", error)
        return {}
    return payload if isinstance(payload, dict) else {}


def main(argv: list) -> int:
    if len(argv) != 2 or argv[1] not in HARNESSES:
        _trouble("name the harness: " + " or ".join(sorted(HARNESSES)))
        return 0
    asks, says = HARNESSES[argv[1]]
    notice, rooms, workdir = "", [], ""
    agent = os.getenv("CONCIERGE_AGENT", "").strip()
    try:
        payload = _payload()
        workdir = os.getenv("CONCIERGE_WORKDIR") or payload.get("cwd") or os.getcwd()
        if agent and not _disabled() and asks(payload):
            notice, rooms = _news(workdir, agent)
    except Exception as error:  # a mail check must never break the session
        _trouble("the mail check stopped", error)
        notice, rooms = "", []
    if _write(says(notice)) and rooms:
        _told(workdir, agent, rooms)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
