"""What the mail waker keeps between looks, in one folder shared by every waker.

    wakes-<agent>.json            when each hand-over of the last hour was tried
    pending-<agent>.json          one hand-over a room that is not yet seen to
                                  be taken: `reserved` (counted, about to be
                                  made), `handed` (the program accepted it) or
                                  `failed` (the program refused it)
    target-<agent>-<room>.json    the session to wake, noted by `remember`
    budget-<agent>.lock           held while a hand-over is decided and reserved
    paused                        while it exists, no waker hands anything over

Everything here fails closed: a record that cannot be read, is not what it
should be, or cannot be written means no hand-over, never an unlimited one.
"""
from __future__ import annotations

import contextlib
import errno
import fcntl
import json
import os
from pathlib import Path


class Unusable(Exception):
    """A record is there but cannot be relied on. The message says which."""


def wake_dir() -> Path:
    return Path(os.getenv("CONCIERGE_WAKE_DIR") or Path.home() / ".concierge" / "wake")


def room_slug(room: str) -> str:
    return room.replace("/", "-")


def target_file(agent: str, room: str) -> Path:
    return wake_dir() / f"target-{agent}-{room_slug(room)}.json"


def read_json(path: Path, default):
    """The file's JSON, or `default` when there is no file."""
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return default
    except (OSError, ValueError) as error:
        raise Unusable(f"{path.name} could not be read ({type(error).__name__})") from error


def write_json(path: Path, value) -> None:
    """Replace the file in one step. Each writer has its own part file."""
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        part = path.with_name(f"{path.name}.{os.getpid()}.part")
        part.write_text(json.dumps(value) + "\n", encoding="utf-8")
        part.replace(path)
    except OSError as error:
        raise Unusable(f"{path.name} could not be written ({type(error).__name__})") from error


@contextlib.contextmanager
def held(name: str, wait: bool = True):
    """Hold the lock file `name`. Without `wait`, yields False when another
    process holds it. A lock that cannot be taken for any other reason is
    Unusable: nothing may be decided without it."""
    try:
        wake_dir().mkdir(parents=True, exist_ok=True)
        lock = open(wake_dir() / name, "w")
    except OSError as error:
        raise Unusable(f"{name} could not be opened ({type(error).__name__})") from error
    with lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | (0 if wait else fcntl.LOCK_NB))
        except OSError as error:
            if wait or error.errno not in (errno.EWOULDBLOCK, errno.EACCES):
                raise Unusable(f"{name} could not be locked ({type(error).__name__})") from error
            yield False
            return
        yield True


LATEST = 1e11  # seconds: far beyond any real clock, small enough for a float


def is_time(value) -> bool:
    """A real number of seconds a clock could show. True for nothing else: not
    a bool, a string, NaN, an infinity or a number too large to be a time."""
    return type(value) in (int, float) and 0 <= value < LATEST


STATES = ("reserved", "handed", "failed", "unsure")


def is_entry(one) -> bool:
    """Is this one room's pending hand-over, whole?"""
    texts = ("cid", "session", "record")
    return (
        type(one) is dict
        and all(type(one.get(name)) is str for name in texts)
        and is_time(one.get("at"))
        and type(one.get("mark")) is int
        and 0 <= one["mark"] < LATEST
        and type(one.get("handed")) is int
        and 0 <= one["handed"] < 1000
        and one.get("state") in STATES
    )


class Book:
    """One agent's hand-overs: the hourly record and what is still pending."""

    def __init__(self, agent: str, gap: int, hourly: int) -> None:
        self.agent, self.gap, self.hourly = agent, gap, hourly
        self.wakes_file = wake_dir() / f"wakes-{agent}.json"
        self.pending_file = wake_dir() / f"pending-{agent}.json"

    def tries(self, now: float) -> list:
        """When each hand-over that still counts was tried, oldest first. A time
        ahead of the clock (the clock was set back) counts as made just now."""
        tried = read_json(self.wakes_file, [])
        if type(tried) is not list or not all(is_time(at) for at in tried):
            raise Unusable(f"{self.wakes_file.name} is not a list of times")
        return sorted(min(at, now) for at in tried if now - at < 3600)

    def pending(self) -> dict:
        """`room -> the hand-over made for it and not yet seen to be taken`."""
        pending = read_json(self.pending_file, {})
        if type(pending) is not dict or not all(is_entry(one) for one in pending.values()):
            raise Unusable(f"{self.pending_file.name} is not a record of hand-overs")
        return pending

    def refusal(self, now: float) -> str:
        """Why no hand-over may be made now, or "" when one may."""
        tries = self.tries(now)
        if (wake_dir() / "paused").exists():
            return "paused by the pause file"
        if len(tries) >= self.hourly:
            return f"{self.hourly} hand-overs were tried in the last hour"
        if tries and now - tries[-1] < self.gap:
            return f"the last hand-over was under {self.gap}s ago"
        return ""

    def reserve(self, now: float, room: str, entry: dict, instead_of) -> str:
        """Count a hand-over and note it as pending, in one step that no other
        waker of this agent can interleave. `instead_of` is the pending entry
        this waker looked at (None when it saw none): if the room's entry is no
        longer that, another waker got there first. Returns "" when reserved,
        else why not. A try is counted before it is made, so a failed one counts."""
        with held(f"budget-{self.agent}.lock"):
            pending = self.pending()
            if pending.get(room) != instead_of:
                return "another waker is handing this room's mail over"
            why = self.refusal(now)
            if why:
                return why
            write_json(self.wakes_file, self.tries(now) + [now])
            pending[room] = entry
            write_json(self.pending_file, pending)
            return ""

    def count(self, now: float) -> str:
        """Count one wake that is not a hand-over of mail (a renewal), under
        the same pause and limits. Returns "" when counted, else why not."""
        with held(f"budget-{self.agent}.lock"):
            why = self.refusal(now)
            if not why:
                write_json(self.wakes_file, self.tries(now) + [now])
            return why

    def made(self, room: str, cid: str, accepted: bool, unsure: bool = False) -> None:
        """The reserved hand-over was made: the program accepted or refused it.
        `unsure`: it may or may not have been sent. That is kept as a state of its
        own, which no setting and no restart turns back into something to try again."""
        with held(f"budget-{self.agent}.lock"):
            pending = self.pending()
            entry = pending.get(room)
            if entry and entry["cid"] == cid and entry["state"] == "reserved":
                entry["state"] = "unsure" if accepted and unsure else "handed" if accepted else "failed"
                entry["handed"] += 1 if accepted else 0
                write_json(self.pending_file, pending)

    def lost(self, room: str, cid: str) -> None:
        """A reserved hand-over whose waker died before saying how it went: it may
        have been sent. Kept as `unsure`."""
        with held(f"budget-{self.agent}.lock"):
            pending = self.pending()
            entry = pending.get(room)
            if entry and entry["cid"] == cid and entry["state"] == "reserved":
                entry["state"] = "unsure"
                write_json(self.pending_file, pending)

    def settle(self, room: str, cid: str) -> None:
        """Drop the pending hand-over of `cid` for `room`: it was taken."""
        with held(f"budget-{self.agent}.lock"):
            pending = self.pending()
            if room in pending and pending[room]["cid"] == cid:
                del pending[room]
                write_json(self.pending_file, pending)
