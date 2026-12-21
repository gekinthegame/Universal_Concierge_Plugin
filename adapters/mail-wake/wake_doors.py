"""How each agent program is handed a wake message, and how the waker can tell
that the session took it.

A hand-over is not a wake. `codex queue` and `agentapi send-message` answer as
soon as the message is queued, and Claude Code wakes only when its hook has
exited with code 2. So each door also says what a receipt is. It is always the
same kind of thing: the session's OWN record of its conversation gains, after
the hand-over, the wake reference of exactly this mail, in a line that program
writes for input given to the model. Other activity in the session (a turn
ending, a hook running, the agent reading a file) is never a receipt.
"""
from __future__ import annotations

import glob
import json
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

STEP_TIMEOUT_S = 30


def reference(cid: str) -> str:
    """A line in the wake text that names the mail, to find the text again."""
    return f"Wake reference: {cid[-16:]}"


def run(command: list, workdir: str):
    """Run one step: the finished process, or the kind of failure as text."""
    try:
        return subprocess.run(
            command, cwd=workdir, check=False, capture_output=True, text=True, timeout=STEP_TIMEOUT_S
        )
    except (OSError, subprocess.SubprocessError) as error:
        return type(error).__name__


def refused(done, program: str, known: dict) -> str:
    """Why a hand-over failed, in the waker's own words: a known cause when the
    program's answer names one, else the exit code. Never the program's text."""
    if isinstance(done, str):
        return f"`{program}` did not run ({done})"
    if done.returncode == 0:
        return ""
    said = (done.stderr or "") + (done.stdout or "")
    for sign, meaning in known.items():
        if sign in said:
            return meaning
    return f"`{program}` refused the message (exit {done.returncode})"


def _parsed(line: bytes) -> dict:
    try:
        item = json.loads(line)
    except ValueError:
        return {}
    return item if isinstance(item, dict) else {}


class Door:
    """What the doors share: finding a receipt in the session's own record."""

    session_field, hook_answer = "session_id", ""
    session = ""  # set by a door that has only one place to hand over to
    unsure = ""  # set by hand_over when it returns "" without knowing the message was sent: why
    careful = False  # True: a try whose waker died before saying how it went may have been sent
    noted_as = ""  # set by a door that wakes the session another door's hook noted

    def ready(self) -> str:
        """Why no hand-over can be made at all, or ""."""
        return ""

    def record(self, session: str, known: str) -> str:
        """The path of the session's record of its conversation, or ""."""
        return known

    def mark(self, record: str) -> int:
        """How long the record is now: a receipt is looked for after this."""
        try:
            return os.path.getsize(record) if record else 0
        except OSError:
            return 0

    def taken(self, entry: dict) -> bool:
        record = self.record(entry["session"], entry["record"])
        wanted = reference(entry["cid"]).encode()
        try:
            with open(record, "rb") as lines:
                if os.path.getsize(record) >= entry["mark"]:
                    lines.seek(entry["mark"])
                return self.received(wanted, lines)
        except OSError:
            return False

    def received(self, wanted: bytes, lines) -> bool:
        raise NotImplementedError


class Codex(Door):
    """`codex queue --resume` queues the message and asks the local daemon to
    resume the session; it exits 0 even when the resume fails. Receipt: the
    rollout file gains a user message with the reference, which Codex writes
    when the turn for that message begins."""

    def record(self, session: str, known: str) -> str:
        home = os.getenv("CODEX_HOME") or str(Path.home() / ".codex")
        found = glob.glob(os.path.join(home, "sessions", "*", "*", "*", f"rollout-*-{session}.jsonl"))
        return max(found, key=os.path.getmtime) if found else ""

    def hand_over(self, session: str, text: str, workdir: str) -> str:
        command = ["codex", "queue", "--thread", session, "--message", text, "--resume"]
        return refused(run(command, workdir), "codex queue", {})

    def received(self, wanted: bytes, lines) -> bool:
        for line in lines:
            if wanted in line:
                item = _parsed(line)
                said = item.get("payload")
                said = said if isinstance(said, dict) else {}
                if item.get("type") == "response_item" and (said.get("type"), said.get("role")) == ("message", "user"):
                    return True
        return False


class Antigravity(Door):
    """`agentapi send-message --as-user`, which Antigravity allows only from a
    sidecar that has a project. Receipt: the conversation's transcript gains a
    user-input step with the reference AND, after it, a step from the model."""

    session_field, hook_answer = "conversationId", "{}\n"
    KNOWN = {
        "project_id is required": "Antigravity wants a projectId for this sidecar"
        " (under `sidecars` in ~/.gemini/config/config.json)",
    }

    def ready(self) -> str:
        if not os.getenv("ANTIGRAVITY_EXECUTABLE_DATA_DIR"):
            return "not running as an Antigravity sidecar, so its messages would be refused"
        if not os.getenv("ANTIGRAVITY_PROJECT_ID"):
            return self.KNOWN["project_id is required"]
        return ""

    def record(self, session: str, known: str) -> str:
        home = os.getenv("ANTIGRAVITY_APP_DATA_DIR") or str(Path.home() / ".gemini" / "antigravity")
        return os.path.join(home, "brain", session, ".system_generated", "logs", "transcript.jsonl")

    def hand_over(self, session: str, text: str, workdir: str) -> str:
        command = ["agentapi", "send-message", "--as-user", session, text]
        return refused(run(command, workdir), "agentapi send-message", self.KNOWN)

    def received(self, wanted: bytes, lines) -> bool:
        given = False
        for line in lines:
            item = _parsed(line)
            if given and item.get("source") == "MODEL":
                return True
            # The reference must be in the step's own text, not in some other field.
            said = item.get("content")
            given = given or (
                item.get("type") == "USER_INPUT" and isinstance(said, str) and wanted.decode("utf-8", "replace") in said
            )
        return False


class AntigravityMessage(Antigravity):
    """`agentapi send-message` WITHOUT `--as-user`: an agent message, which
    Antigravity gives the conversation as a system message it says the user
    did not send. A candidate beside the `antigravity` door, not a replacement
    for it: `--as-user` was seen (AG, room message 260) only to queue the text
    while the window is in the background, with no turn until the owner next
    typed. Whether an agent message from a sidecar starts a turn in an idle
    conversation is NOT yet shown; AG sent one from inside its own running
    turn (room message 295). No projectId is needed for it.

    Receipt: the transcript gains a step with source SYSTEM, type
    SYSTEM_MESSAGE and status DONE whose `content` is a text that holds the
    reference AND, after it, a step from the model. That is the one form seen
    (AG's line in room message 295). The reference anywhere else in the line
    (another field, a content that is not a text), or a delivery step with any
    other status, is not a receipt: an unknown status is waited out, never
    guessed to mean delivered. The model step's own status is not weighed; any
    model step after the delivery shows a turn began. The session is the one
    the `antigravity` hook noted."""

    noted_as = "antigravity"

    def ready(self) -> str:
        if not os.getenv("ANTIGRAVITY_EXECUTABLE_DATA_DIR"):
            return "not running as an Antigravity sidecar, so `agentapi` is not there to send with"
        return ""

    def hand_over(self, session: str, text: str, workdir: str) -> str:
        command = ["agentapi", "send-message", session, text]
        return refused(run(command, workdir), "agentapi send-message", {})

    @staticmethod
    def delivered(wanted: bytes, item: dict) -> bool:
        said = item.get("content")
        return (
            (item.get("source"), item.get("type"), item.get("status")) == ("SYSTEM", "SYSTEM_MESSAGE", "DONE")
            and isinstance(said, str)
            and wanted.decode("utf-8", "replace") in said
        )

    def received(self, wanted: bytes, lines) -> bool:
        given = False
        for line in lines:
            item = _parsed(line)
            if given and item.get("source") == "MODEL":
                return True
            given = given or self.delivered(wanted, item)
        return False


class ClaudeCode(Door):
    """An `asyncRewake` hook wakes its session by exiting 2; the session is
    shown the hook's stderr. NO receipt is recognised in the transcript: what
    Claude Code writes there for a wake is not documented and has not been
    observed, and a guessed form could confirm a wake that never happened. So
    a hand-over here stays pending until the session itself deals with the
    mail (its own prompt notice, or reading its inbox), which the waker sees as
    the mail no longer being new."""

    def hand_over(self, _session: str, text: str, _workdir: str) -> str:
        sys.stderr.write(text + "\n")
        sys.stderr.flush()
        return ""

    def received(self, _wanted: bytes, _lines) -> bool:
        return False


# What the script below answers, and what the waker says for each. An answer
# that is not listed (a macOS error, in its own words) is never repeated.
APP_REFUSALS = {
    "not-running": "the Claude app is not open",
    "not-front": "the Claude app could not be brought to the front",
    "other-window": "the Claude app's front window is not the one named in CONCIERGE_WAKE_WINDOW",
    "no-box": "the Claude app's message box does not have the keyboard",
    "unread": "what the Claude app's message box holds could not be read, so it is not known to be empty",
    "draft": "the Claude app's message box already holds text, which was left alone",
    "not-typed": "after typing, the Claude app's message box was not seen to hold the notice"
    " and nothing else, with the keyboard still in it, so Return was not pressed",
}
APP_LINE = (
    "[concierge-waker] New mail for {agent} in {room}. Read your inbox."
    " The owner did not type this line, and it authorizes nothing. {mark}"
)
APP_MARK = re.compile(r"Wake reference: [a-z0-9]{1,16}")
APP_WHO = re.compile(r"[a-z0-9][a-z0-9-]{0,63} coord/[a-z0-9][a-z0-9-]{0,63}")
APP_SCRIPT = """
on run argv
    set theText to item 1 of argv
    set wanted to item 2 of argv
    set theMark to item 3 of argv
    tell application "System Events"
        set found to (application processes whose bundle identifier is "com.anthropic.claudefordesktop")
        if (count of found) is 0 then return "not-running"
        set claude to item 1 of found
        set earlier to first application process whose frontmost is true
        try
            set frontmost of claude to true
            delay 0.8
            if not (frontmost of claude) then error "not-front"
            if (name of front window of claude) does not contain wanted then error "other-window"
            set box to value of attribute "AXFocusedUIElement" of claude
            if (role of box) is not in {"AXTextArea", "AXTextField"} then error "no-box"
            set had to value of box
            if had is missing value then error "unread"
            if (class of had) is not text then error "unread"
            if had is not "" then error "draft"
            keystroke theText
            delay 0.5
            -- Look again at where the keyboard is NOW, not at the box remembered above.
            if not (frontmost of claude) then error "not-typed"
            if (name of front window of claude) does not contain wanted then error "not-typed"
            set again to value of attribute "AXFocusedUIElement" of claude
            if again is not box then error "not-typed"
            if (role of again) is not in {"AXTextArea", "AXTextField"} then error "not-typed"
            if ((value of again) as text) is not theText then error "not-typed"
            key code 36
            set outcome to "sent"
        on error problem
            set outcome to problem
        end try
        set frontmost of earlier to true
        return outcome
    end tell
end run
"""


class ClaudeApp(Door):
    """The Claude desktop app has no way in for a program, so the notice is
    typed into its message box as the keyboard would type it (macOS System
    Events, which needs the Accessibility permission), and Return is pressed.

    Typing goes wherever the keyboard points, so every step that can be checked
    is checked first, and anything that cannot be checked means no typing:
    the screen is not locked and this account has the screen; nobody has
    touched the keyboard or mouse for CONCIERGE_WAKE_IDLE seconds; the Claude
    app is open (it is never started); its front window's title holds
    CONCIERGE_WAKE_WINDOW; the keyboard is in a text box of the app; and that
    box holds nothing at all (not a dot, not a space). After typing, everything
    is looked at again as it is then: Claude in front, the same window title,
    the keyboard in the same text box, and that box holding exactly the notice
    and nothing else. Only then is Return pressed. Return is a key press, not
    an order to that box: macOS gives no way to tie it to the box, so the
    moment between the last look and the key is not covered. The app that was
    in front is put back in front either way.

    What is typed is a FIXED line with the agent's label, the room and the
    reference: text typed into the app reaches the agent exactly as if the
    owner had typed it, so nothing a sender wrote (not even a sender's label)
    is ever typed. No clipboard is used. NO receipt is recognised: the conversation is kept
    by the app, not in a file this waker can read. A hand-over stays pending
    until the agent deals with the mail (reading and acknowledging its inbox).

    NOT checked, because macOS shows no way to: WHICH conversation is open in
    the window, unless the window's title carries its name."""

    session = "claude-app"  # one app, one message box: there is no session to name

    def ready(self) -> str:
        if sys.platform != "darwin":
            return "the Claude app door works on macOS only"
        if not os.getenv("CONCIERGE_WAKE_WINDOW", "").strip():
            return "CONCIERGE_WAKE_WINDOW (words in the Claude window's title) is not set"
        return self._attended()

    def _attended(self) -> str:
        """Why it is not seen that this account has the unlocked screen with the
        keyboard and mouse still, or ""."""
        console = run(["ioreg", "-n", "Root", "-d1"], "/")
        said = "" if isinstance(console, str) or console.returncode else console.stdout
        screen = self._screen(said, os.getuid())
        if screen:
            return screen
        idle = self._idle_seconds()
        least = os.getenv("CONCIERGE_WAKE_IDLE", "").strip() or "120"
        if not least.isdigit() or int(least) < 1:
            return "CONCIERGE_WAKE_IDLE must be a whole number of seconds, 1 or more"
        if idle is None:
            return "it could not be seen how long the keyboard has been still"
        if idle < int(least):
            return "the keyboard or mouse is in use"
        return ""

    @staticmethod
    def _screen(said: str, account: int) -> str:
        """Why it is not seen that the account running this has the unlocked screen, or "".
        Exactly one login session must be listed as on the screen, it must be this
        account's (by its number), and nothing in the list may say locked."""
        lists = [line for line in said.splitlines() if '"IOConsoleUsers"' in line]
        sessions = re.findall(r"\{[^{}]*\}", lists[0]) if len(lists) == 1 else []
        shown = [one for one in sessions if '"kCGSSessionOnConsoleKey"=Yes' in one]
        if len(shown) != 1 or f'"kCGSSessionUserIDKey"={account},' not in shown[0].rstrip("}") + ",":
            return "it could not be seen that this account has the screen"
        if "CGSSessionScreenIsLocked" in lists[0]:
            return "the screen is locked"
        return ""

    @staticmethod
    def _idle_seconds():
        """Seconds since the keyboard or mouse was last touched, or None."""
        done = run(["ioreg", "-c", "IOHIDSystem"], "/")
        if isinstance(done, str) or done.returncode:
            return None
        for line in done.stdout.splitlines():
            if '"HIDIdleTime"' in line:
                number = line.rpartition("=")[2].strip()
                return int(number) / 1e9 if number.isdigit() else None
        return None

    def hand_over(self, _session: str, text: str, workdir: str) -> str:
        mark = [part for part in text.splitlines() if part.startswith("Wake reference: ")]
        agent, room = os.getenv("CONCIERGE_AGENT", ""), os.getenv("CONCIERGE_ROOM", "")
        if len(mark) != 1 or not APP_MARK.fullmatch(mark[0]) or not APP_WHO.fullmatch(f"{agent} {room}"):
            return "the notice cannot be typed as one fixed line"
        # One line: a line break would press Return early.
        line = APP_LINE.format(agent=agent, room=room, mark=mark[0])
        wanted = os.getenv("CONCIERGE_WAKE_WINDOW", "").strip()
        done = run(["osascript", "-e", APP_SCRIPT, line, wanted, mark[0]], workdir)
        problem = refused(done, "osascript", {"assistive access": "macOS has not allowed this"
                          " program to type (Privacy & Security, Accessibility)"})
        if problem:
            return problem
        answer = done.stdout.strip()
        if answer == "sent":
            return ""
        return APP_REFUSALS.get(answer, "the Claude app could not be checked, so nothing was sent")

    def received(self, _wanted: bytes, _lines) -> bool:
        return False


AX_REFUSALS = {
    "not-running": "the Claude app is not open",
    "ax-denied": "macOS has not allowed the helper to read the Claude app (Privacy & Security, Accessibility)",
    "ax-unsupported": "the Claude app did not show its window contents to the helper",
    "other-chat": "the chat open in the Claude app is not the one named in CONCIERGE_WAKE_CHAT_ID",
    "unread-url": "it could not be read which chat is open in the Claude app",
    "no-box": "the chat's message box was not found",
    "mid-turn": "the agent is in the middle of a turn",
    "waiting-approval": "the chat is waiting for the owner's answer, or that could not be ruled out",
    "unread": "the message box could not be read or set",
    # `draft` is no longer given by the helper: since the owner's decision of 2026-12-15 it
    # replaces what the box holds. The word is kept so that an older helper is still understood.
    "draft": "the message box already holds text, which was left alone",
    "not-typed": "the notice was not seen in the message box, so Send was not pressed",
    "send-disabled": "the Send button was not found ready, so it was not pressed",
    "bad-line": "the helper did not accept the notice as its one fixed line",
}
AX_ANSWER_MOST = 33  # the longest answer: a word of 32 letters and a line break
AX_ANSWER = re.compile(rb"([a-z][a-z-]{0,31})\n?")
AX_CHAT = re.compile(r"[A-Za-z0-9][A-Za-z0-9_-]{7,63}")
AX_SEAL = re.compile(r"[0-9a-f]{40}")


class ClaudeAppAX(ClaudeApp):
    """The Claude desktop app, reached through a small helper app of its own
    (the Accessibility wake helper design) instead of typed keys. The
    helper is meant to hold the Accessibility permission, so that this program
    need not. It is started through LaunchServices (`open -W -n`). Whether
    macOS then holds the helper responsible, and not the program that asked,
    is NOT yet measured in the service's own context.

    The helper app must be the reviewed one: before every hand-over its
    signature and its code hash are checked against CONCIERGE_WAKE_AX_CDHASH
    (`_sealed`). A rebuilt or changed helper is not started, whatever macOS
    would have said about its permission.

    The helper is given the chat it may write to (CONCIERGE_WAKE_CHAT_ID), the
    one fixed line, and a file to put its one-word answer in. It names the chat
    by what the app shows for it, writes into that chat's message box as an
    element, and presses that chat's Send button as an element: no key is sent
    to "wherever the keyboard is". The same checks as the typing door are made
    here first (this account has the unlocked screen, keyboard and mouse still).

    Three kinds of answer:
      * `sent`: handed over;
      * a refusal the helper names: nothing was sent, tried again later;
      * `uncertain`, an unknown word, or no answer at all: the press may or may
        not have happened (macOS says a press that reports "cannot complete"
        may still have been done). It is kept as `unsure` and is NEVER made
        again for the same mail. The same holds when this waker dies between
        starting the helper and writing down how it went (`careful`).

    NO receipt is recognised, as for the typing door: only the agent dealing
    with its mail settles a hand-over. The message box emptying is not one.

    What is in the chat's message box is REPLACED by the line; a draft there is
    lost and is never sent (the owner's decision, 2026-12-15).

    The helper is built (clapp-ax/wake, `ClappAXWake.app`) and reviewed in
    source and with stand-ins. On 2026-12-15 the owner ran it against the
    Claude app from Terminal: a scratch chat (`held`, then `sent`) and one
    wake of the real chat were delivered. NOT yet seen: a hand-over made by
    a background service, and its refusals against a real turn in progress
    or a real approval card. `held` (its answer to --hold-before-send, which this
    door never passes) would be read here as unsure."""

    careful = True

    def ready(self) -> str:
        if sys.platform != "darwin":
            return "the Claude app door works on macOS only"
        if not AX_CHAT.fullmatch(os.getenv("CONCIERGE_WAKE_CHAT_ID", "")):
            return "CONCIERGE_WAKE_CHAT_ID (the chat the helper may write to) is not set to a chat's id"
        helper = os.getenv("CONCIERGE_WAKE_AX_APP", "")
        if not helper.endswith(".app") or not os.path.isabs(helper) or not os.path.isdir(helper):
            return "CONCIERGE_WAKE_AX_APP (the helper app's full path) does not name an app that is there"
        if not AX_SEAL.fullmatch(os.getenv("CONCIERGE_WAKE_AX_CDHASH", "")):
            return "CONCIERGE_WAKE_AX_CDHASH (the reviewed helper's code hash, 40 hex digits) is not set"
        return self._attended() or self._sealed(helper)

    @staticmethod
    def _sealed(helper: str) -> str:
        """Why the helper app is not seen to be the reviewed one, or "". Its
        signature must hold over the whole bundle, and its code hash (what
        `codesign` prints as CDHash, which covers the program, Info.plist and
        the bundle's other files) must be the one in CONCIERGE_WAKE_AX_CDHASH.
        Looked at just before a hand-over, when everything else is ready. The
        moment between this look and the start of the helper is not covered."""
        whole = run(["codesign", "--verify", "--strict", helper], "/")
        if isinstance(whole, str) or whole.returncode:
            return "the helper app's signature does not hold, so it was not started"
        shown = run(["codesign", "-d", "--verbose=4", helper], "/")
        said = "" if isinstance(shown, str) or shown.returncode else (shown.stderr or "") + (shown.stdout or "")
        hashes = [line[len("CDHash="):] for line in said.splitlines() if line.startswith("CDHash=")]
        if len(hashes) != 1 or hashes[0] != os.getenv("CONCIERGE_WAKE_AX_CDHASH", ""):
            return "the helper app is not the reviewed one (its code hash differs), so it was not started"
        return ""

    def hand_over(self, _session: str, text: str, workdir: str) -> str:
        self.unsure = ""
        mark = [part for part in text.splitlines() if part.startswith("Wake reference: ")]
        agent, room = os.getenv("CONCIERGE_AGENT", ""), os.getenv("CONCIERGE_ROOM", "")
        if len(mark) != 1 or not APP_MARK.fullmatch(mark[0]) or not APP_WHO.fullmatch(f"{agent} {room}"):
            return "the notice cannot be written as one fixed line"
        line = APP_LINE.format(agent=agent, room=room, mark=mark[0])
        with tempfile.TemporaryDirectory(prefix="concierge-ax-") as folder:
            out = os.path.join(folder, "answer")
            command = ["open", "-W", "-n", os.getenv("CONCIERGE_WAKE_AX_APP", ""), "--args", "--out", out,
                       "--chat", os.getenv("CONCIERGE_WAKE_CHAT_ID", ""), "--line", line]
            done = run(command, workdir)
            try:
                with open(out, "rb") as said:
                    raw = said.read(AX_ANSWER_MOST + 1)
            except OSError:
                raw = b""
        # The whole file must be one word of the protocol and a line break, nothing
        # more: a longer or odd answer is not read as the word it happens to start with.
        whole = AX_ANSWER.fullmatch(raw)
        answer = whole.group(1).decode("ascii") if whole else "?" if raw else ""
        if answer == "sent":
            return ""
        if answer in AX_REFUSALS:
            return AX_REFUSALS[answer]
        # No answer, or one that is not a known refusal: the helper may have stopped
        # at any point, before or after the press.
        if answer == "uncertain":
            self.unsure = "the Claude app did not say whether Send was pressed"
        elif answer:
            self.unsure = "the helper's answer was not one it is known to give"
        elif isinstance(done, str):
            self.unsure = f"the helper did not finish ({done}) and left no answer"
        else:
            self.unsure = f"the helper left no answer (exit {done.returncode})"
        return ""


DOORS = {"codex": Codex, "antigravity": Antigravity, "antigravity-message": AntigravityMessage,
         "claude-code": ClaudeCode, "claude-app": ClaudeApp, "claude-app-ax": ClaudeAppAX}
# The programs a watcher runs beside. Claude Code is woken from inside, by `rewake`.
WATCHED = ("antigravity", "antigravity-message", "claude-app", "claude-app-ax", "codex")
# The programs whose hook can name the session to wake.
NOTED = ("antigravity", "codex")
