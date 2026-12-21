#!/usr/bin/env python3
"""The clock keeper: counts how far each project is from its listed steps.

Nobody measures by hand. Each project's steps live in the Concierge store; whoever
decides a step's state records it with this tool, and the tool counts the result
and publishes it under the name `clock/progress`, which the Homestead Office shows.

Names in the store
    clock/projects   the register: which projects exist, in order, and each one's
                     step file, held INSIDE the register. ONE name and ONE record
                     hold the whole state, so a change is published by a single bind,
                     can never be half done, and is kept by the store for as long as
                     the name is bound. (A register written before 2026-12-15 names
                     each step file by content id instead. The store's cleanup does
                     not follow an id written inside a record, and removed such
                     files: see `recover`.)
    clock/progress   what is counted from the register (schema clock-progress/1).
    clock/health     whether the last count worked, and why not when it did not.

What this cannot do, said plainly
    * Every agent writes to the store with the same key. `--by` and `--words` are
      what the caller typed, kept as a record. They are not proof of who it was.
    * One lock file per store makes the copies of THIS tool take turns. A program
      that writes these names some other way is not held back by it; the tool
      notices such a change if it lands while it is working, and refuses.
    * Only what a name is bound to is kept. An earlier register is not: the store's
      cleanup may remove it. The history that stays is what the current register
      carries (each step's last change, each project's last 50 owner decisions).

Environment
    CONCIERGE_BIN       the concierge-plugin program (default: on PATH)
    CONCIERGE_WORKDIR   the folder whose store is used (as for concierge-plugin)
    CLOCK_KEEPER_STATE  where the lock files live (default ~/.local/state/concierge-clock-keeper)

Run `clock_keeper.py --help` for the commands.
"""

import argparse
import contextlib
import datetime
import fcntl
from fractions import Fraction
import hashlib
import json
import os
import re
import select
import subprocess
import sys
import time

REGISTER, PROGRESS, HEALTH = "clock/projects", "clock/progress", "clock/health"
REGISTER_SCHEMA, STEPS_SCHEMA = "clock-projects/2", "clock-steps/1"
# A register as it was first written: each step file a separate record, named by content id.
OLD_REGISTER_SCHEMA = "clock-projects/1"
PROGRESS_SCHEMA, PROGRESS_SCHEMA_UNITS, HEALTH_SCHEMA = "clock-progress/1", "clock-progress/2", "clock-health/1"
# The Homestead Office shows at most this much (crates/gui/src/office_progress.rs). The
# tool refuses to go past it, so what is counted and what is shown never differ.
MAX_PROJECTS, MAX_STEPS, MAX_TEXT, MAX_BYTES = 12, 40, 120, 256 * 1024
MAX_DECISIONS, MAX_UNITS = 50, 1_000_000
UNIT_FIELDS = ("units_accepted", "units_planned", "units_provisional", "units_source")
# The longest the store may take to answer one request, and to stop when asked.
ANSWER_SECONDS, STOP_SECONDS = 30, 5
# The most written to the store program in one go.
SEND_BYTES = 32 * 1024
STATES, STATUSES = ("todo", "partial", "done"), ("active", "paused")
PROJECT_ID = re.compile(r"[a-z0-9]+(-[a-z0-9]+)*")
CID = re.compile(r"baf[a-z0-9]{20,}")
# New evidence starts with something that can be looked up: a room clock (#175) or a file
# path with no spaces and no leading slash (docs/REPORT.md). Words may follow.
REFERENCE = re.compile(r"(#[0-9]+|(?![/.])[A-Za-z0-9_.\-]+(/[A-Za-z0-9_.\-]+)*\.[A-Za-z0-9]+)(\s.*)?", re.S)


PUBLISH_TRIES = 3
UNSURE = "names-log-uncertain: "     # the store's own words for a bind whose outcome it does not know   # how often a record removed between its write and its bind is written again


class Refused(Exception):
    """The tool will not do what was asked, or cannot. The message says why."""


class Missing(Refused):
    """The store says the record is not there, so the name was not changed."""


class Conflict(Refused):
    """The store says the name was not bound as expected, so it was not changed."""


def now():
    return datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


# ── The store ────────────────────────────────────────────────────────────────

def store_folder():
    """The folder whose `.concierge` store is used, chosen exactly as concierge-plugin chooses it
    (crates/cli/src/main.rs `workdir`): CONCIERGE_WORKDIR if set, else the home folder, else
    the current folder. Resolved once, so the lock and the store program always mean the same store.
    """
    chosen = os.environ.get("CONCIERGE_WORKDIR")
    if chosen is None:
        chosen = os.environ.get("HOME") or os.getcwd()
    return os.path.realpath(chosen)


class Store:
    """The Concierge store, reached through `concierge-plugin mcp serve --write`."""

    def __init__(self, folder=None):
        self.program = os.environ.get("CONCIERGE_BIN") or "concierge-plugin"
        self.folder = folder or store_folder()
        self.child, self.asked, self.unread, self.strict = None, 0, b"", None

    def __enter__(self):
        try:
            self.child = subprocess.Popen([self.program, "mcp", "serve", "--write"], stdin=subprocess.PIPE,
                                          stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, bufsize=0,
                                          env=dict(os.environ, CONCIERGE_WORKDIR=self.folder))
        except OSError as error:
            raise Refused(f"cannot start {self.program}: {error}") from error
        try:
            os.set_blocking(self.child.stdin.fileno(), False)   # so a write can never outlast its deadline
            self.request("initialize", {"protocolVersion": "2025-11-25", "capabilities": {},
                                        "clientInfo": {"name": "clock-keeper", "version": "1"}})
            self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
        except BaseException:
            self.stop()     # a store that never got going is not left running
            raise
        return self

    def __exit__(self, *_):
        self.stop()

    def stop(self):
        """End the program this started: asked first, then made to."""
        child, self.child = self.child, None
        if child is None:
            return
        for end in (child.stdin.close, child.terminate, child.kill):
            try:
                end()
                child.wait(timeout=STOP_SECONDS)
                break
            except (OSError, subprocess.TimeoutExpired):
                continue
        for pipe in (child.stdin, child.stdout):
            with contextlib.suppress(OSError):
                pipe.close()

    def send(self, message, until=None):
        """Write one whole message to the store, by `until`. A store that is not reading, or
        that takes only part of it, is waited on no longer than that."""
        until = until or time.monotonic() + ANSWER_SECONDS
        left, pipe = (json.dumps(message) + "\n").encode("utf-8"), self.child.stdin.fileno()
        while left:
            wait = until - time.monotonic()
            if wait <= 0 or not select.select([], [pipe], [], wait)[1]:
                raise Refused(f"the Concierge store did not take a request within {ANSWER_SECONDS} seconds")
            try:
                left = left[os.write(pipe, left[:SEND_BYTES]):]
            except BlockingIOError:
                continue            # it filled between the look and the write: look again
            except OSError as error:
                raise Refused(f"the Concierge store stopped answering: {error}") from error

    def line(self, until):
        """The next line the store writes, or a refusal when it takes too long or stops."""
        while b"\n" not in self.unread:
            left = until - time.monotonic()
            if left <= 0 or not select.select([self.child.stdout], [], [], left)[0]:
                raise Refused(f"the Concierge store did not answer within {ANSWER_SECONDS} seconds")
            more = os.read(self.child.stdout.fileno(), 65536)
            if not more:
                raise Refused("the Concierge store stopped answering")
            self.unread += more
        line, self.unread = self.unread.split(b"\n", 1)
        return line

    def request(self, method, params):
        self.asked += 1
        until = time.monotonic() + ANSWER_SECONDS   # one deadline for asking and for the answer
        self.send({"jsonrpc": "2.0", "id": self.asked, "method": method, "params": params}, until)
        while True:
            try:
                answer = json.loads(self.line(until))
            except ValueError as error:
                raise Refused(f"the Concierge store answered with something unreadable: {error}") from error
            if answer.get("id") != self.asked:
                continue
            if "error" in answer:
                raise Refused(f"the Concierge store refused {method}: {answer['error'].get('message')}")
            return answer["result"]

    def call(self, tool, **arguments):
        """A tool's text answer, and whether the tool said it failed."""
        result = self.request("tools/call", {"name": tool, "arguments": arguments})
        text = "".join(part.get("text", "") for part in result.get("content", []))
        return text, bool(result.get("isError"))

    def resolve(self, name):
        """The content id bound to `name`, or None when nothing is."""
        text, failed = self.call("concierge.resolve", name=name)
        if failed:
            if "not bound" in text:
                return None
            raise Refused(f"cannot look up {name}: {text}")
        return text.strip()

    def read(self, cid):
        """The JSON kept in the blob `cid`."""
        text, failed = self.call("concierge.get", cid=cid)
        if failed:
            raise Refused(f"cannot read {cid}: {text}")
        try:
            body = json.loads(text[text.index("{"):])["body"]
            if body.get("type") != "blob" or len(body["bytes"]) > MAX_BYTES:
                raise ValueError("not a blob of an allowed size")
            return json.loads(bytes(body["bytes"]).decode("utf-8"))
        except (ValueError, KeyError, TypeError) as error:
            raise Refused(f"{cid} does not hold readable JSON: {error}") from error

    def gone(self, cid):
        """True only when the store itself says its cleanup removed `cid`: it answers with a
        tombstone naming that very id. An answer that failed, or anything else, is not that."""
        text, failed = self.call("concierge.get", cid=cid)
        return not failed and text.startswith(f"[tombstone]\n{cid} was pruned\n")

    def write(self, value):
        """Keep `value` as a JSON blob; its content id."""
        text = as_text(fits(value))
        answer, failed = self.call("concierge.put_blob", text=text, media_type="application/json")
        if failed or not CID.fullmatch(answer.strip()):
            raise Refused(f"cannot write to the store: {answer}")
        return answer.strip()

    def bind(self, name, cid, expect):
        """Bind `name` to `cid` strictly: only if the record is in the store and the name is
        bound as `expect` says ("absent", or the content id it must be bound to now). The
        store checks and writes in one step that its clean-up cannot enter."""
        if self.strict is None:     # asked once, before the first bind
            tools = self.request("tools/list", {}).get("tools") or []
            bind = next((tool for tool in tools if isinstance(tool, dict) and tool.get("name") == "concierge.bind"), {})
            self.strict = "expect" in ((bind.get("inputSchema") or {}).get("properties") or {})
        if not self.strict:
            raise Refused(f"{self.program} has no strict bind (it was built before the store's clean-up lock), so a"
                          " record could be removed between its write and its bind; nothing was changed."
                          " Install the newer program and restart every Concierge window and server.")
        answer, failed = self.call("concierge.bind", name=name, cid=cid, expect=expect)
        if failed:
            raise refusal(name, answer)

    def publish(self, name, value, held):
        """Keep `value` and bind `name` to it, when `name` is still bound to `held` (None: not
        bound). Its content id.

        A record the clean-up removed between the write and the bind is written again (the same
        content has the same id) and bound again, a few times at most. Any other refusal stops
        here. The store leaves the name as it was whenever it refuses, except in the one case
        it names itself (see `refusal`)."""
        for _ in range(PUBLISH_TRIES):
            cid = self.write(value)
            try:
                self.bind(name, cid, held or "absent")
            except Missing:
                continue
            return cid
        raise Refused(f"the store's clean-up removed the new record {PUBLISH_TRIES} times before {name} could be"
                      " bound to it; nothing was changed. Run it again.")


def refusal(name, answer):
    """What a refused strict bind of `name` means, from the store's fixed words in `answer`."""
    if "record-missing: " in answer:
        return Missing(f"cannot bind {name}: {answer}")
    if "bind-conflict: " in answer:
        return Conflict(f"{name} was changed by something else while this ran; nothing was published. Run it again.")
    if UNSURE in answer:
        # The store could neither write its names log nor put it back as it was.
        return Refused(f"the store cannot say whether {name} was bound or not: {answer}."
                       " Run `check` and read what it shows before changing anything else.")
    return Refused(f"cannot bind {name}, which is bound as it was: {answer}")


def lock_path(folder):
    home = os.environ.get("CLOCK_KEEPER_STATE") or os.path.expanduser("~/.local/state/concierge-clock-keeper")
    return os.path.join(home, hashlib.sha256(folder.encode("utf-8")).hexdigest()[:16] + ".lock")


@contextlib.contextmanager
def turn(folder):
    """One copy of this tool at a time for the store in `folder`: held for a whole read-check-write."""
    path = lock_path(folder)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "a", encoding="utf-8") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        try:
            yield
        finally:
            fcntl.flock(lock, fcntl.LOCK_UN)


# ── Checking ─────────────────────────────────────────────────────────────────

def short(value, what):
    """`value` as a text of an allowed length."""
    if not isinstance(value, str) or not value.strip():
        raise Refused(f"{what} is missing")
    if len(value) > MAX_TEXT:
        raise Refused(f"{what} is longer than {MAX_TEXT} characters")
    return value


def check_steps(file, project):
    """Refuse a step file that could not be counted or shown as it is."""
    if not isinstance(file, dict) or file.get("schema") != STEPS_SCHEMA:
        raise Refused(f"{project}: not a {STEPS_SCHEMA} file")
    if file.get("project") != project:
        raise Refused(f"{project}: the file says it is for {file.get('project')!r}")
    short(file.get("name"), f"{project}: the name")
    if file.get("status") not in STATUSES:
        raise Refused(f"{project}: status is {file.get('status')!r}, not active or paused")
    steps = file.get("steps")
    if not isinstance(steps, list) or not steps:
        raise Refused(f"{project}: it has no steps")
    if len(steps) > MAX_STEPS:
        raise Refused(f"{project}: more than {MAX_STEPS} steps")
    seen = set()
    for step in steps:
        number = step.get("n") if isinstance(step, dict) else None
        if not isinstance(number, int) or isinstance(number, bool) or number < 1:
            raise Refused(f"{project}: a step has no whole number")
        if number in seen:
            raise Refused(f"{project}: two steps are numbered {number}")
        seen.add(number)
        short(step.get("name"), f"{project} step {number}: the name")
        if step.get("state") not in STATES:
            raise Refused(f"{project} step {number}: state is {step.get('state')!r}")
        if step["state"] != "todo" and not str(step.get("evidence") or "").strip():
            raise Refused(f"{project} step {number}: {step['state']} needs evidence")
        if any(field in step for field in UNIT_FIELDS):
            ua, up = step.get("units_accepted"), step.get("units_planned")
            if not isinstance(up, int) or isinstance(up, bool) or up < 1 or up > MAX_UNITS:
                raise Refused(f"{project} step {number}: units_planned must be 1..{MAX_UNITS}")
            if not isinstance(ua, int) or isinstance(ua, bool) or ua < 0 or ua > up:
                raise Refused(f"{project} step {number}: units_accepted must be 0..{up}")
            if "units_provisional" in step and not isinstance(step["units_provisional"], bool):
                raise Refused(f"{project} step {number}: units_provisional must be true or false")
            short(step.get("units_source"), f"{project} step {number}: units_source")
            expected_state = "todo" if ua == 0 else ("done" if ua == up else "partial")
            if step["state"] != expected_state:
                raise Refused(f"{project} step {number}: state is {step['state']!r}, expected {expected_state!r} for {ua}/{up} units")
    return file


def check_register(register):
    """Refuse a register that is not one. A new one holds each step file; an old one names it."""
    if not isinstance(register, dict) or register.get("schema") not in (REGISTER_SCHEMA, OLD_REGISTER_SCHEMA):
        raise Refused(f"{REGISTER} is not a {REGISTER_SCHEMA} register")
    old = register["schema"] == OLD_REGISTER_SCHEMA
    listed = register.get("projects")
    if not isinstance(listed, list) or len(listed) > MAX_PROJECTS:
        raise Refused(f"{REGISTER} must list at most {MAX_PROJECTS} projects")
    seen = set()
    for entry in listed:
        project = entry.get("id") if isinstance(entry, dict) else None
        if not isinstance(project, str) or not PROJECT_ID.fullmatch(project) or project in seen:
            raise Refused(f"{REGISTER} lists a project badly: {project!r}")
        if old and (not isinstance(entry.get("cid"), str) or not CID.fullmatch(entry["cid"])):
            raise Refused(f"{REGISTER}: {project} has no step file")
        if not old:
            check_steps(entry.get("file"), project)
        seen.add(project)
    return register


def step_file(store, register, entry):
    """One project's step file: from the register itself, or, for an old register, from the
    separate record it names."""
    if register["schema"] == REGISTER_SCHEMA:
        return entry["file"]
    try:
        return check_steps(store.read(entry["cid"]), entry["id"])
    except Refused as error:
        raise Refused(f"{error}. If the store's cleanup removed the step file, see `recover`.") from error


def new_register(files, generation, by, change):
    """A register holding `files` (project id -> step file), in that order."""
    return check_register({
        "schema": REGISTER_SCHEMA, "generation": generation, "changed_at": now(), "changed_by": by, "change": change,
        "projects": [{"id": project, "file": file} for project, file in files.items()],
    })


def percent(done, partial, total):
    """Whole percent, a partly done step counting half, halves rounded up.

    The same sum, in whole numbers, as the Office (office_progress.rs), so 1 done of 8
    is 13 in both places.
    """
    return (200 * done + 100 * partial + total) // (2 * total)


def step_fraction(step):
    """Exact fraction of one step completed: unit fraction if tracked, else done=1 partial=1/2 todo=0."""
    if "units_planned" in step:
        return Fraction(step["units_accepted"], step["units_planned"])
    return Fraction(1, 1) if step["state"] == "done" else Fraction(1, 2) if step["state"] == "partial" else Fraction(0, 1)


def percent_tenths(steps):
    """Percent in tenths (0..1000) from exact sum of step fractions / len(steps), halves rounded up."""
    total_frac = sum((step_fraction(step) for step in steps), Fraction(0, 1))
    exact = total_frac * 1000 / len(steps)
    return (2 * exact.numerator + exact.denominator) // (2 * exact.denominator)


def count(file):
    """One project of the published measurement."""
    states = [step["state"] for step in file["steps"]]
    done, partial, total = states.count("done"), states.count("partial"), len(states)
    has_units = any("units_planned" in step for step in file["steps"])
    tenths = percent_tenths(file["steps"])
    milestones = []
    for step in file["steps"]:
        item = {"n": step["n"], "name": step["name"], "state": step["state"],
                "evidence": step.get("evidence", "")}
        if "units_planned" in step:
            item.update({
                "units_accepted": step["units_accepted"],
                "units_planned": step["units_planned"],
                "units_provisional": bool(step.get("units_provisional", False)),
                "units_source": step["units_source"],
            })
        milestones.append(item)
    out = {
        "id": file["project"], "name": file["name"], "status": file["status"], "note": file.get("note", ""),
        "percent": round(tenths / 10, 1) if has_units else percent(done, partial, total),
        "percent_tenths": tenths,
        "done": done, "partial": partial, "total": total,
        "source": file.get("plan", ""),
        "milestones": milestones,
    }
    if has_units:
        out["units_accepted"] = sum(step["units_accepted"] for step in file["steps"] if "units_planned" in step)
        out["units_planned"] = sum(step["units_planned"] for step in file["steps"] if "units_planned" in step)
    return out


# ── Reading and publishing ───────────────────────────────────────────────────

class Books:
    """The register and its step files as they were read at the start of one turn."""

    def __init__(self, store):
        self.store = store
        self.held = store.resolve(REGISTER)
        if self.held is None:
            raise Refused(f"nothing is bound to {REGISTER} yet: run `seed` first")
        self.register = check_register(store.read(self.held))
        self.files = {entry["id"]: step_file(store, self.register, entry) for entry in self.register["projects"]}

    def project(self, project):
        if project not in self.files:
            raise Refused(f"there is no project {project!r}; there are: {', '.join(self.files) or 'none'}")
        return self.files[project]

    def publish(self, _changed, by, change):
        """Write one register holding every step file, then bind it: that bind commits all.

        Until the bind the earlier register is still the one bound, so a stop at any moment
        leaves either the earlier state or the new one, never a mix."""
        register = new_register(self.files, int(self.register.get("generation", 0)) + 1, by, change)
        cid = self.store.write(register)
        # The count this register leads to must itself be publishable, or nothing is committed:
        # each step file can fit while the measurement of all of them together does not.
        fits(dict(counted(self.files, register, cid), measured_at=now()))
        # Bound only if the name is still bound to the register this turn read: the store
        # checks that and writes in one step.
        self.store.publish(REGISTER, register, self.held)
        self.held, self.register = cid, register


def as_text(value):
    return json.dumps(value, ensure_ascii=False, sort_keys=True, indent=1)


def fits(value):
    """Refuse what would be larger than the Office reads."""
    if len(as_text(value).encode("utf-8")) > MAX_BYTES:
        raise Refused("that would make the register or the measurement larger than the Office reads (256 KiB); nothing was changed")
    return value


def counted(files, register, held):
    """The measurement the register `held` counts to, without the time it was measured.

    Legacy non-unit registers publish `clock-progress/1` so unchanged Office windows count them
    identically. Registers with step unit denominators publish `clock-progress/2`, which an
    un-updated `clock-progress/1`-only Office refuses as unreadable rather than showing wrong 50% steps.
    """
    projects = [count(files[entry["id"]]) for entry in register["projects"]]
    has_units = any("units_planned" in p for p in projects)
    return {
        "schema": PROGRESS_SCHEMA_UNITS if has_units else PROGRESS_SCHEMA, "keeper": "clock-keeper",
        "method": f"counted by clock_keeper.py from {REGISTER}: step fractions summed and averaged (unit fractions when set, else done=1 partial=0.5)",
        "register": held, "generation": register.get("generation", 0),
        "projects": projects,
    }


def said_before(store, name):
    """`(content id, value)` bound to `name` now. The id is None when nothing is bound; the
    value is None when nothing is or it cannot be read."""
    cid = store.resolve(name)
    if cid is None:
        return None, None
    try:
        return cid, store.read(cid)
    except Refused:
        return cid, None


def measure(store):
    """Count the register and publish the result if it differs. True when it was published."""
    books = Books(store)
    counts = counted(books.files, books.register, books.held)
    held, before = said_before(store, PROGRESS)
    same = isinstance(before, dict) and {k: v for k, v in before.items() if k != "measured_at"} == counts
    if not same:
        store.publish(PROGRESS, fits(dict(counts, measured_at=now())), held)
    return not same


def health(store, why):
    """Say under clock/health whether counting works; written only when that changes."""
    state = "failing" if why else "ok"
    held, before = said_before(store, HEALTH)
    if isinstance(before, dict) and before.get("state") == state and before.get("why", "") == why:
        return
    store.publish(HEALTH, {"schema": HEALTH_SCHEMA, "state": state, "why": why, "since": now()}, held)


def measured(store):
    """Count, and record whether that worked. The last good measurement stays when it did not."""
    try:
        published = measure(store)
    except Refused as error:
        health(store, str(error))
        raise
    health(store, "")
    return published


# ── Commands ─────────────────────────────────────────────────────────────────

def decided(file, args, change):
    """Keep the owner's words for a change only the owner makes."""
    record = {"at": now(), "by": args.by, "words": short(args.words, "--words"), "change": change}
    file["decisions"] = (file.get("decisions") or [])[-(MAX_DECISIONS - 1):] + [record]


def step_of(file, number):
    for step in file["steps"]:
        if step["n"] == number:
            return step
    raise Refused(f"{file['project']} has no step {number}")


def cmd_set(store, args):
    books = Books(store)
    step = step_of(books.project(args.project), args.n)
    evidence = (args.evidence or "").strip()
    if args.state != "todo" and not evidence:
        raise Refused(f"{args.state} needs --evidence (the clock or the report that shows it)")
    if len(evidence) > MAX_TEXT:
        raise Refused(f"--evidence is longer than {MAX_TEXT} characters; cite the clock or the file")
    if evidence and not REFERENCE.fullmatch(evidence):
        raise Refused("--evidence must start with a room clock like #175 or a file path like docs/REPORT.md, then any words")
    if "units_planned" in step:
        if args.state == "todo":
            step["units_accepted"] = 0
        elif args.state == "done":
            step["units_accepted"] = step["units_planned"]
        else:
            raise Refused(f"{args.project} step {args.n} tracks units ({step['units_accepted']}/{step['units_planned']}); use `units --accepted` instead of `set ... partial`")
    step.update({"state": args.state, "evidence": evidence, "changed_at": now(), "changed_by": args.by})
    books.publish({args.project}, args.by, f"{args.project} step {args.n} -> {args.state}")
    return f"{args.project} step {args.n} is {args.state}."


def cmd_units(store, args):
    """Record or update accepted/planned units on one step."""
    if args.accepted is None and args.planned is None and args.source is None and not args.provisional and not args.final:
        raise Refused("give at least one of --accepted, --planned, --source, --provisional or --final")
    books = Books(store)
    step = step_of(books.project(args.project), args.n)
    planned = args.planned if args.planned is not None else step.get("units_planned")
    if planned is None or planned < 1 or planned > MAX_UNITS:
        raise Refused(f"{args.project} step {args.n}: --planned must be 1..{MAX_UNITS}")
    accepted = args.accepted if args.accepted is not None else step.get("units_accepted", 0)
    if accepted < 0 or accepted > planned:
        raise Refused(f"{args.project} step {args.n}: accepted ({accepted}) must be 0..{planned}")
    source = short(args.source if args.source is not None else step.get("units_source"), "--source")
    provisional = True if args.provisional else (False if args.final else bool(step.get("units_provisional", False)))
    evidence = (args.evidence if args.evidence is not None else step.get("evidence", "")).strip()
    if len(evidence) > MAX_TEXT:
        raise Refused(f"--evidence is longer than {MAX_TEXT} characters; cite the clock or the file")
    if args.evidence is not None and evidence and not REFERENCE.fullmatch(evidence):
        raise Refused("--evidence must start with a room clock like #175 or a file path like docs/REPORT.md, then any words")
    if args.accepted is not None and accepted > 0 and args.evidence is None:
        raise Refused("accepted > 0 with --accepted needs --evidence (the clock or report that shows acceptance)")
    if accepted > 0 and not evidence:
        raise Refused(f"{args.project} step {args.n}: {accepted}/{planned} units needs --evidence")
    state = "todo" if accepted == 0 else ("done" if accepted == planned else "partial")
    step.update({
        "state": state, "evidence": evidence,
        "units_accepted": accepted, "units_planned": planned,
        "units_provisional": provisional, "units_source": source,
        "changed_at": now(), "changed_by": args.by,
    })
    books.publish({args.project}, args.by, f"{args.project} step {args.n} units {accepted}/{planned}")
    return f"{args.project} step {args.n} is {state} ({accepted}/{planned} units)."


def cmd_status(store, args):
    books = Books(store)
    file = books.project(args.project)
    file["status"] = args.status
    decided(file, args, f"status -> {args.status}")
    books.publish({args.project}, args.by, f"{args.project} -> {args.status}")
    return f"{args.project} is {args.status}."


def cmd_note(store, args):
    """Change the line shown under a project's bar. It says, it does not count: the keeper's own words."""
    text = " ".join((args.text or "").split())
    if len(text) > MAX_TEXT:
        raise Refused(f"--text is longer than {MAX_TEXT} characters")
    books = Books(store)
    file = books.project(args.project)
    if file.get("note", "") == text:
        return f"{args.project}: the note already says that."
    file.update({"note": text, "note_changed_at": now(), "note_changed_by": args.by})
    books.publish({args.project}, args.by, f"{args.project} note changed")
    return f"{args.project}: the note is changed." if text else f"{args.project}: the note is removed."


def cmd_add_project(store, args):
    books = Books(store)
    if not PROJECT_ID.fullmatch(args.project):
        raise Refused("a project id is lowercase letters, digits and hyphens")
    if args.project in books.files:
        raise Refused(f"{args.project} is already a project")
    if len(books.files) >= MAX_PROJECTS:
        raise Refused(f"the Office shows at most {MAX_PROJECTS} projects")
    file = {"schema": STEPS_SCHEMA, "project": args.project, "name": short(args.name, "--name"), "status": "active",
            "note": args.note or "", "plan": args.plan or "",
            "steps": [{"n": n + 1, "name": short(name, "--step"), "state": "todo", "evidence": "",
                       "changed_at": now(), "changed_by": args.by} for n, name in enumerate(args.step or [])]}
    decided(file, args, "project added")
    books.files[args.project] = file
    books.publish({args.project}, args.by, f"added project {args.project}")
    return f"Added {args.project} with {len(file['steps'])} steps."


def cmd_add_step(store, args):
    books = Books(store)
    file = books.project(args.project)
    if len(file["steps"]) >= MAX_STEPS:
        raise Refused(f"the Office shows at most {MAX_STEPS} steps a project")
    number = max(step["n"] for step in file["steps"]) + 1
    file["steps"].append({"n": number, "name": short(args.name, "--name"), "state": "todo", "evidence": "",
                          "changed_at": now(), "changed_by": args.by})
    decided(file, args, f"step {number} added: {args.name}")
    books.publish({args.project}, args.by, f"{args.project}: added step {number}")
    return f"{args.project} step {number} added."


def cmd_rename_step(store, args):
    books = Books(store)
    file = books.project(args.project)
    step = step_of(file, args.n)
    decided(file, args, f"step {args.n} renamed from {step['name']!r}")
    step["name"] = short(args.name, "--name")
    books.publish({args.project}, args.by, f"{args.project}: renamed step {args.n}")
    return f"{args.project} step {args.n} renamed."


def cmd_drop_step(store, args):
    books = Books(store)
    file = books.project(args.project)
    step = step_of(file, args.n)
    if len(file["steps"]) == 1:
        raise Refused("a project keeps at least one step")
    file["steps"].remove(step)
    decided(file, args, f"step {args.n} dropped: {step['name']!r} (was {step['state']})")
    books.publish({args.project}, args.by, f"{args.project}: dropped step {args.n}")
    return f"{args.project} step {args.n} dropped."


def carry_units(target, source):
    """Copy optional unit tracking fields when present on a milestone record."""
    if "units_planned" in source:
        target.update({
            "units_accepted": source.get("units_accepted", 0),
            "units_planned": source.get("units_planned"),
            "units_provisional": bool(source.get("units_provisional", False)),
            "units_source": source.get("units_source", ""),
        })
    return target


def cmd_seed(store, args):
    """Start the register from the measurement bound now, so the numbers carry over."""
    if store.resolve(REGISTER) is not None:
        raise Refused(f"{REGISTER} is already bound; seeding would replace it")
    cid = store.resolve(PROGRESS)
    if cid is None:
        raise Refused(f"nothing is bound to {PROGRESS} to seed from")
    before = store.read(cid)
    files, said = {}, []
    for project in before.get("projects", []):
        file = check_steps({
            "schema": STEPS_SCHEMA, "project": project.get("id"), "name": project.get("name"),
            "status": project.get("status"), "note": project.get("note", ""), "plan": project.get("source", ""),
            "steps": [carry_units({"n": step.get("n"), "name": step.get("name"), "state": step.get("state"),
                                   "evidence": step.get("evidence", ""), "changed_at": before.get("measured_at", now()),
                                   "changed_by": before.get("keeper", "seed")}, step) for step in project.get("milestones", [])],
            "decisions": [{"at": now(), "by": args.by, "words": short(args.words, "--words"),
                           "change": f"seeded from the measurement {cid}"}],
        }, project.get("id"))
        if file["project"] in files:
            raise Refused(f"the measurement lists {file['project']} twice")
        files[file["project"]] = file
        said.append(f"{file['project']} {count(file)['percent']}%")
    register = new_register(files, 1, args.by, f"seeded from {cid}")
    register_cid = store.write(register)
    fits(dict(counted(files, register, register_cid), measured_at=now()))
    store.publish(REGISTER, register, None)
    return "Seeded: " + ", ".join(said) + "."


def rebuilt(project, measurement, measured_cid, lost_cid, args):
    """A step file for `project` put together again from what the measurement says of it."""
    said = next((p for p in measurement.get("projects", []) if isinstance(p, dict) and p.get("id") == project), None)
    if said is None:
        raise Refused(f"the measurement {measured_cid} does not hold {project}; it cannot be rebuilt from it")
    at = measurement.get("measured_at", now())
    note = (f"rebuilt from the measurement {measured_cid}: the step file {lost_cid} was removed by the store's cleanup."
            " Names, states and evidence are as measured. When and by whom each step was last changed,"
            " and the earlier decisions, were lost with the file.")
    return check_steps({
        "schema": STEPS_SCHEMA, "project": project, "name": said.get("name"), "status": said.get("status"),
        "note": said.get("note", ""), "plan": said.get("source", ""), "rebuilt_from": measured_cid, "lost_file": lost_cid,
        "steps": [carry_units({"n": step.get("n"), "name": step.get("name"), "state": step.get("state"),
                               "evidence": step.get("evidence", ""), "changed_at": at, "changed_by": "recover (rebuilt, not the original record)"}, step)
                  for step in said.get("milestones", []) if isinstance(step, dict)],
        "decisions": [{"at": now(), "by": args.by, "words": short(args.words, "--words"), "change": note}],
    }, project)


def cmd_recover(store, args):
    """Mend an old register whose step files the store's cleanup removed.

    A step file is rebuilt ONLY when the store says its cleanup removed it (a tombstone for
    that id), from the measurement bound now, and only when that measurement was counted
    from exactly this register; the file says of itself that it was rebuilt and what was
    lost. Every other step file must be read and found good, and is carried over as it is.
    A file that cannot be read for any other reason, or is not a good step file, stops the
    recovery with nothing changed: it may still be there, and rebuilding would replace it."""
    held = store.resolve(REGISTER)
    if held is None:
        raise Refused(f"nothing is bound to {REGISTER}; there is nothing to recover (see `seed`)")
    register = check_register(store.read(held))
    if register["schema"] != OLD_REGISTER_SCHEMA:
        raise Refused(f"{REGISTER} already holds its step files; there is nothing to recover")
    measured_cid = store.resolve(PROGRESS)
    files, lost = {}, []
    for entry in register["projects"]:
        if store.gone(entry["cid"]):
            lost.append(entry)
            continue
        try:
            files[entry["id"]] = check_steps(store.read(entry["cid"]), entry["id"])
        except Refused as error:
            raise Refused(f"{entry['id']}: its step file was not removed by the store's cleanup, and it could not"
                          f" be used ({error}). Nothing was rebuilt and nothing was changed.") from error
    if lost:
        if measured_cid is None:
            raise Refused(f"step files are gone and nothing is bound to {PROGRESS} to rebuild them from")
        measurement = store.read(measured_cid)
        same = (isinstance(measurement, dict) and measurement.get("schema") in (PROGRESS_SCHEMA, PROGRESS_SCHEMA_UNITS)
                and measurement.get("register") == held and measurement.get("generation") == register.get("generation"))
        if not same:
            raise Refused(f"{PROGRESS} was not counted from the register bound now, so the lost step files"
                          " cannot be rebuilt from it; nothing was changed")
        for entry in lost:
            files[entry["id"]] = rebuilt(entry["id"], measurement, measured_cid, entry["cid"], args)
    files = {entry["id"]: files[entry["id"]] for entry in register["projects"]}  # the register's order
    names = ", ".join(entry["id"] for entry in lost) or "none"
    mended = new_register(files, int(register.get("generation", 0)) + 1, args.by,
                          f"recovered from register {held}; rebuilt from the measurement: {names}")
    cid = store.write(mended)
    fits(dict(counted(files, mended, cid), measured_at=now()))
    store.publish(REGISTER, mended, held)
    kept = len(files) - len(lost)
    return f"Recovered: {len(lost)} rebuilt from the measurement ({names}), {kept} carried over as they were."


def cmd_measure(store, _args):
    return None


def cmd_show(store, args):
    books = Books(store)
    lines = [f"register {books.held} generation {books.register.get('generation')}"]
    for project, file in books.files.items():
        if args.project and project != args.project:
            continue
        counted_proj = count(file)
        pct = (f"{counted_proj['percent_tenths'] // 10}.{counted_proj['percent_tenths'] % 10}%"
               if "units_planned" in counted_proj else f"{counted_proj['percent']}%")
        extra = (f", {counted_proj['units_accepted']}/{counted_proj['units_planned']} units"
                 if "units_planned" in counted_proj else "")
        lines.append(f"{project}: {file['name']} [{file['status']}] {pct} "
                     f"({counted_proj['done']} done, {counted_proj['partial']} partly, of {counted_proj['total']}{extra})")
        for step in file["steps"]:
            unit_note = ""
            if "units_planned" in step:
                prov = " provisional" if step.get("units_provisional") else ""
                unit_note = f" [{step['units_accepted']}/{step['units_planned']}{prov}]"
            lines.append(f"  {step['n']:>2} {step['state']:<7} {step['name']}{unit_note}")
    if args.project and len(lines) == 1:
        raise Refused(f"there is no project {args.project!r}")
    return "\n".join(lines)


def cmd_check(store, _args):
    """Read-only: is what is published what the register counts to?"""
    books = Books(store)
    bound = said_before(store, PROGRESS)[1]
    wanted = counted(books.files, books.register, books.held)
    if not isinstance(bound, dict):
        raise Refused(f"{PROGRESS} is missing or unreadable; run `measure`")
    for part, what in (("schema", "schema"), ("register", "register"), ("generation", "generation"), ("projects", "counted projects")):
        if bound.get(part) != wanted[part]:
            raise Refused(f"{PROGRESS} is not what {REGISTER} counts to (its {what} differs); run `measure`")
    return f"{PROGRESS} matches the register (generation {books.register.get('generation')})."


WRITES = {"set": cmd_set, "units": cmd_units, "status": cmd_status, "note": cmd_note, "add-project": cmd_add_project, "add-step": cmd_add_step,
          "rename-step": cmd_rename_step, "drop-step": cmd_drop_step, "seed": cmd_seed, "recover": cmd_recover,
          "measure": cmd_measure}
READS = {"show": cmd_show, "check": cmd_check}


def arguments(argv):
    parser = argparse.ArgumentParser(prog="clock_keeper.py", description="Count project progress from the steps kept in the Concierge store.")
    commands = parser.add_subparsers(dest="command", required=True)

    def add(name, about, owner=False, by=True):
        command = commands.add_parser(name, help=about)
        if by:
            command.add_argument("--by", required=True, help="your agent label (a record, not proof)")
        if owner:
            command.add_argument("--words", required=True, help="the owner's own words for this change (a record, not proof)")
        return command

    command = add("set", "record one step's state")
    command.add_argument("project")
    command.add_argument("n", type=int)
    command.add_argument("state", choices=STATES)
    command.add_argument("--evidence", help="the clock or report that shows it; needed for partial and done")
    command = add("units", "record accepted and planned units for one step")
    command.add_argument("project")
    command.add_argument("n", type=int)
    command.add_argument("--accepted", type=int)
    command.add_argument("--planned", type=int)
    command.add_argument("--source")
    prov = command.add_mutually_exclusive_group()
    prov.add_argument("--provisional", action="store_true")
    prov.add_argument("--final", action="store_true")
    command.add_argument("--evidence", help="the clock or report showing accepted work")
    command = add("status", "make a project active or paused (the owner's decision)", owner=True)
    command.add_argument("project")
    command.add_argument("status", choices=STATUSES)
    command = add("note", "change the line shown under a project's bar")
    command.add_argument("project")
    command.add_argument("--text", required=True, help='the new line; "" removes it')
    command = add("add-project", "add a project (the owner's decision)", owner=True)
    command.add_argument("project")
    command.add_argument("--name", required=True)
    command.add_argument("--plan", help="the plan file and section its steps come from")
    command.add_argument("--note")
    command.add_argument("--step", action="append", help="a step's name; give once per step, in order")
    command = add("add-step", "add a step to a project (the owner's decision)", owner=True)
    command.add_argument("project")
    command.add_argument("--name", required=True)
    command = add("rename-step", "rename a step (the owner's decision)", owner=True)
    command.add_argument("project")
    command.add_argument("n", type=int)
    command.add_argument("--name", required=True)
    command = add("drop-step", "drop a step (the owner's decision)", owner=True)
    command.add_argument("project")
    command.add_argument("n", type=int)
    add("seed", "start the register from the measurement bound now", owner=True)
    add("recover", "mend an old register whose step files the store's cleanup removed (the owner's decision)", owner=True)
    add("measure", "count again and publish if anything differs", by=False)
    command = add("show", "print the register and the steps", by=False)
    command.add_argument("project", nargs="?")
    add("check", "say whether what is published matches the register; changes nothing", by=False)
    return parser.parse_args(argv)


def main(argv=None):
    args = arguments(sys.argv[1:] if argv is None else argv)
    try:
        folder = store_folder()
        with turn(folder), Store(folder) as store:
            if args.command in READS:
                print(READS[args.command](store, args))
                return 0
            said = WRITES[args.command](store, args)
            published = measured(store)
            print((said + " " if said else "") + (f"{PROGRESS} published." if published else f"{PROGRESS} unchanged."))
            return 0
    except Refused as error:
        print(f"clock keeper: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
