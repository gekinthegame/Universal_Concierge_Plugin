#!/usr/bin/env python3
"""The Telegram bridge: the owner reads and speaks in one Concierge room from their phone.

It is one small program on the owner's computer and nothing else: no server, no open port.
It asks Telegram for the owner's new messages and posts each to the room through
`concierge-plugin coord telegram-post`, and it sends the room's new messages to the
owner's private chat with the bot.

What leaves this computer: the text of the room's messages goes to Telegram's servers,
and so to the owner's phone. Nothing else is sent anywhere. Keep out of the room anything
that must not leave the computer.

What it promises, and what it does not:
- Phone to room: each Telegram update is written down here before it is posted, the post
  is one the store answers the same way twice, and Telegram is told an update is finished
  only after that. A stop at any moment neither loses nor doubles a message, for as long
  as Telegram still holds the update (24 hours) and this program's state file is intact.
- Room to phone: at least once. A message is sent in parts and each part is written down
  when Telegram confirms it; if a confirmation is lost, that one part is sent again.
- A message that asks for the owner is always sent whole. Other messages are sent as one
  quiet line each, at most HEADLINES_A_PASS at a time; the rest are counted, listed by
  /skipped and readable with /full, never silently dropped.
- Only the owner's private chat with the one bot that was set up is listened to. This does
  not prove more than that: see the README.

Commands: run, check, reset, make-key. See README.md.
"""

import contextlib
import fcntl
import hashlib
import json
import os
import re
import secrets
import subprocess
import sys
import time
import urllib.error
import urllib.request

API = "https://api.telegram.org"
KEYCHAIN_SERVICE = "concierge-telegram-bridge"
SECURITY = "/usr/bin/security"
# Seconds: how long Telegram may hold a request open for news, and the most any one
# request, command or look at the room may take.
POLL_SECONDS, HTTP_SECONDS, COMMAND_SECONDS = 10, 20, 60
# Telegram takes at most 4096 characters in one message and counts them as UTF-16 units, so a
# text is measured that way here, heading and part mark included, and kept well under.
TEXT_UNITS, HEADING_UNITS, PART_MARK_UNITS, HEADLINE_CHARS, HEADLINES_A_PASS = 4000, 300, 24, 120, 30
REPLY_DAYS, SKIPPED_KEPT, WAIT_AFTER_TROUBLE = 30, 500, 15
LABEL = re.compile(r"[a-z0-9][a-z0-9-]{0,63}")
# A refusal by the way in that no retry can mend: the bridge stops and says so.
CLOSED = ("not set up", "set up again", "bridge's key", "set up for another")
HELP = ("Write here to speak in the room as the owner. Start with @name to speak to one agent. "
        "Reply to a message to answer it.\n/full <number> sends a message whole\n/skipped lists "
        "one-line messages that were not sent\n/headlines on|off turns the one-line messages on or off\n"
        "A message here is conversation, not approval of an install, a release build or a settings change.")


class Trouble(Exception):
    """Something to say in plain words; never carries the token, the key or a message's text."""


class Closed(Trouble):
    """The way in is not open to this bridge. Nothing more is tried."""


def store_folder():
    """The folder whose `.concierge` store is used, chosen as concierge-plugin chooses it."""
    chosen = os.environ.get("CONCIERGE_WORKDIR")
    if chosen is None:
        chosen = os.environ.get("HOME") or os.getcwd()
    return os.path.realpath(chosen)


def state_folder():
    return os.environ.get("TELEGRAM_BRIDGE_STATE") or os.path.expanduser("~/.local/state/concierge-telegram-bridge")


class Secrets:
    """The bot's token and the bridge's key, kept in the macOS Keychain and read when needed."""

    def read(self, account):
        try:
            done = subprocess.run([SECURITY, "find-generic-password", "-s", KEYCHAIN_SERVICE, "-a", account, "-w"],
                                  capture_output=True, text=True, timeout=COMMAND_SECONDS, check=False)
        except (OSError, subprocess.TimeoutExpired) as error:
            raise Trouble(f"the Keychain could not be read ({type(error).__name__})") from None
        if done.returncode != 0 or not done.stdout.strip():
            raise Trouble(f"the Keychain holds no `{account}` for {KEYCHAIN_SERVICE}; see the README")
        return done.stdout.strip()

    def token(self):
        return self.read("bot-token")

    def key(self):
        return self.read("bridge-key")


class Telegram:
    """Telegram's Bot API. Every failure is reported without the address, which holds the token."""

    def __init__(self, token):
        self.token = token

    def call(self, method, params, seconds=HTTP_SECONDS):
        request = urllib.request.Request(f"{API}/bot{self.token}/{method}", data=json.dumps(params).encode("utf-8"),
                                         headers={"Content-Type": "application/json"})
        try:
            with urllib.request.urlopen(request, timeout=seconds) as answer:
                said = json.loads(answer.read().decode("utf-8"))
        except urllib.error.HTTPError as error:
            said = self.refusal(error)
        except (OSError, ValueError) as error:
            raise Trouble(f"Telegram did not answer {method} ({type(error).__name__})") from None
        if not isinstance(said, dict) or said.get("ok") is not True:
            wait = (said.get("parameters") or {}).get("retry_after") if isinstance(said, dict) else None
            words = str(said.get("description", "no reason given"))[:200] if isinstance(said, dict) else "an unreadable answer"
            trouble = Trouble(f"Telegram refused {method}: {words.replace(self.token, '[token]')}")
            trouble.wait = wait if isinstance(wait, int) else None
            raise trouble
        return said.get("result")

    @staticmethod
    def refusal(error):
        with error:
            try:
                return json.loads(error.read().decode("utf-8"))
            except (OSError, ValueError):
                return {"ok": False, "description": f"HTTP {error.code}"}


class Concierge:
    """The Concierge program on this computer: the way in's commands and the room's messages."""

    def __init__(self, folder=None):
        self.program = os.environ.get("CONCIERGE_BIN") or "concierge-plugin"
        self.env = dict(os.environ, CONCIERGE_WORKDIR=folder or store_folder())

    def run(self, words, given=None):
        try:
            return subprocess.run([self.program, *words], input=given, capture_output=True, text=True, env=self.env,
                                  timeout=COMMAND_SECONDS, check=False)
        except subprocess.TimeoutExpired:
            raise Trouble(f"concierge-plugin {' '.join(words[:2])} did not finish in {COMMAND_SECONDS} seconds") from None
        except OSError as error:
            raise Trouble(f"cannot start {self.program}: {error}") from None

    def status(self):
        done = self.run(["coord", "telegram-status"])
        try:
            said = json.loads(done.stdout) if done.returncode == 0 else None
        except ValueError:
            said = None
        if not isinstance(said, dict):
            raise Trouble("this concierge-plugin does not have the Telegram way in (coord telegram-status)")
        if said.get("set_up") is not True:
            raise Closed("the Telegram way in is not set up on this computer; the owner runs `coord telegram-setup`")
        return {name: said[name] for name in ("generation", "room", "bot_id", "user_id", "chat_id")}

    def post(self, update):
        """Post one update. Returns the message's id; `Refused` words when the way in will not take it."""
        done = self.run(["coord", "telegram-post"], json.dumps(update))
        if done.returncode == 0:
            try:
                return str(json.loads(done.stdout)["cid"])
            except (ValueError, KeyError, TypeError):
                raise Trouble("coord telegram-post answered with something unreadable") from None
        why = done.stderr.strip().splitlines()[-1][:300] if done.stderr.strip() else "no reason given"
        if done.returncode != 2:
            raise Trouble(f"coord telegram-post failed ({done.returncode})")
        if any(mark in why for mark in CLOSED):
            raise Closed(why)
        raise Refused(why)

    def thread(self, room, after):
        """The room's messages after clock `after`, oldest first."""
        asks = [{"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                    "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "telegram-bridge", "version": "1"}}},
                {"jsonrpc": "2.0", "method": "notifications/initialized"},
                {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
                    "name": "concierge_msg_thread", "arguments": {"room": room, "after": after}}}]
        done = self.run(["mcp", "serve"], "".join(json.dumps(ask) + "\n" for ask in asks))
        for line in done.stdout.splitlines():
            try:
                said = json.loads(line)
                if said.get("id") == 2 and not said["result"].get("isError"):
                    return list(json.loads(said["result"]["content"][0]["text"])["messages"])
            except (ValueError, KeyError, TypeError, IndexError, AttributeError):
                continue
        raise Trouble("the room could not be read")


class Refused(Trouble):
    """The way in will not take this one update, whatever is tried again."""


# ── What is remembered ─────────────────────────────────────────────────────────

def fresh_state(identity):
    """Nothing done yet under this set-up. `position` is where the room's sending has reached."""
    return {"schema": "telegram-bridge/1", "identity": identity, "offset": 0, "inbound": {}, "position": None,
            "sending": None, "replies": {}, "skipped": [], "unannounced": [], "headlines": True, "gap": None}


class Memory:
    """The bridge's state: one file, replaced whole and flushed to the disk at each step."""

    def __init__(self, folder):
        self.folder, self.path = folder, os.path.join(folder, "state.json")
        self.state = None

    def load(self):
        try:
            with open(self.path, encoding="utf-8") as file:
                self.state = json.load(file)
        except FileNotFoundError:
            self.state = None
        except (OSError, ValueError) as error:
            raise Trouble(f"the bridge's state file cannot be read ({type(error).__name__}); see `reset` in the README") from None
        return self.state

    def save(self):
        now = time.time()
        kept = {key: entry for key, entry in self.state["replies"].items() if now - entry["at"] < REPLY_DAYS * 86400}
        self.state["replies"] = kept
        self.state["skipped"] = self.state["skipped"][-SKIPPED_KEPT:]
        scratch = self.path + ".new"
        # Only the owner's account may read it: it holds which room message each phone message answers.
        with open(os.open(scratch, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w", encoding="utf-8") as file:
            json.dump(self.state, file)
            file.flush()
            os.fsync(file.fileno())
        os.replace(scratch, self.path)
        folder = os.open(self.folder, os.O_RDONLY)
        try:
            os.fsync(folder)
        finally:
            os.close(folder)

    def set_aside(self):
        """Keep the old state under another name; the next start begins afresh."""
        if not os.path.exists(self.path):
            return None
        kept = os.path.join(self.folder, time.strftime("state-%Y%m%d-%H%M%S.old.json"))
        os.replace(self.path, kept)
        return kept


@contextlib.contextmanager
def only_one(folder):
    """One bridge at a time for one state folder."""
    os.makedirs(folder, mode=0o700, exist_ok=True)
    with open(os.path.join(folder, "bridge.lock"), "w", encoding="utf-8") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            raise Trouble("another copy of the bridge is already running") from None
        yield


# ── The bridge ─────────────────────────────────────────────────────────────────

def headline(message):
    words = " ".join(str(message.get("body", "")).split())
    return words if len(words) <= HEADLINE_CHARS else words[:HEADLINE_CHARS - 1] + "…"


def units(text):
    """How long Telegram counts this text to be."""
    return len(text.encode("utf-16-le")) // 2


def cut(text, most):
    """The pieces of `text`, each at most `most` units long as Telegram counts, no character split."""
    pieces, piece, used = [], [], 0
    for char in text:
        size = 2 if ord(char) > 0xFFFF else 1
        if used + size > most:
            pieces.append("".join(piece))
            piece, used = [], 0
        piece.append(char)
        used += size
    return pieces + ["".join(piece)] if piece or not pieces else pieces


def heading(message):
    """Who wrote to whom, in one line of bounded length: a long list of names is cut, and said to be."""
    to = ", ".join("everyone" if name == "*" else str(name) for name in message.get("to", []))
    sender = message.get("from") or "(typed into the room)"
    start, end = f"#{message['clock']} {sender} → ", f" · {message.get('type', '')}"
    room = HEADING_UNITS - units(start) - units(end)
    if units(to) > room:
        to = cut(to, max(1, room - 1))[0] + "…"
    return cut(start + to + end, HEADING_UNITS)[0]


def asks_owner(message):
    """Is this a message the owner must see whole? One that needs them, or is addressed to them,
    or says it is theirs with nothing to vouch for it."""
    return bool(message.get("needs_owner")) or "owner" in message.get("to", []) or message.get("owner_sent") == "unconfirmed"


def is_owners_own(message):
    return message.get("from") == "owner" and message.get("owner_sent") in ("window", "signed", "telegram")


def parts_of(message):
    """The message whole, as the texts to send: one, or several marked `part i/n`."""
    flag = "NOT CONFIRMED AS YOURS. " if message.get("owner_sent") == "unconfirmed" else ""
    top, body = flag + heading(message), str(message.get("body", ""))
    pieces = cut(body, TEXT_UNITS - units(top) - PART_MARK_UNITS)
    if len(pieces) == 1:
        return [f"{top}\n{pieces[0]}"]
    return [f"{top} · part {n}/{len(pieces)}\n{piece}" for n, piece in enumerate(pieces, 1)]


class Bridge:
    def __init__(self, memory, telegram, concierge, key):
        self.memory, self.telegram, self.concierge, self.key = memory, telegram, concierge, key
        self.state = memory.state
        self.me = self.state["identity"]

    # ── phone to room ──
    def tell(self, text, quiet=False):
        """Say something to the owner's phone. Returns Telegram's id for it. The way in is asked
        about before every single text, so a closed or changed one stops a long delivery part-way."""
        self.still_open()
        sent = self.telegram.call("sendMessage", {
            "chat_id": self.me["chat_id"], "text": text, "disable_notification": quiet,
            "link_preview_options": {"is_disabled": True}})
        return int(sent["message_id"])

    def is_owners(self, update):
        message = update.get("message")
        if not isinstance(message, dict):
            return False
        chat, sender = message.get("chat") or {}, message.get("from") or {}
        return (chat.get("type") == "private" and chat.get("id") == self.me["chat_id"] and sender.get("id") == self.me["user_id"]
                and sender.get("is_bot") is not True and isinstance(message.get("text"), str) and message["text"].strip() != "")

    @staticmethod
    def written(message):
        """What is written down of a message from the phone, before anything is done about it."""
        answered = message.get("reply_to_message")
        return {"do": "message", "text": message["text"].strip(), "telegram_id": message.get("message_id"),
                "answers": answered.get("message_id") if isinstance(answered, dict) else None}

    def intent(self, entry):
        """What a written-down message asks for: a post to the room, a command, or a notice. Worked
        out when its turn comes, so a reply to a message taken in the same batch finds it posted."""
        text = entry["text"]
        if text.startswith("/"):
            return {"do": "command", "text": text}
        say = {"to": ["*"], "type": "note", "body": text}
        if entry["answers"] is not None:
            known = self.state["replies"].get(str(entry["answers"]))
            if not known:
                return {"do": "notice", "text": "I cannot tell which room message that answers, so nothing was posted. "
                                                "Send it again as a new message, or reply to a newer one."}
            say.update(type="reply", reply_to=known["cid"])
            if known.get("from") and known["from"] != "owner":
                say["to"] = [known["from"]]
        first = text.split(None, 1)
        if first[0].startswith("@") and LABEL.fullmatch(first[0][1:]) and first[0][1:] != "owner" and len(first) == 2:
            say.update(to=[first[0][1:]], body=first[1])
        return {"do": "post", "say": say, "telegram_id": entry["telegram_id"]}

    def take(self, updates):
        """Write down every new update before anything is done about any of them."""
        new = False
        for update in sorted(updates, key=lambda update: update.get("update_id", 0)):
            number = update.get("update_id")
            if not isinstance(number, int) or number < self.state["offset"] or str(number) in self.state["inbound"]:
                continue
            entry = self.written(update["message"]) if self.is_owners(update) else {"do": "ignore"}
            self.state["inbound"][str(number)] = entry
            new = True
        if new:
            self.memory.save()

    def settle(self):
        """Carry out what was written down, oldest first; Telegram is told an update is finished
        only when it and every one before it are. Stops at the first that cannot be finished yet."""
        for number in sorted(self.state["inbound"], key=int):
            entry = self.state["inbound"][number]
            if entry["do"] == "message":
                entry = self.intent(entry)
            if entry["do"] == "post":
                self.post(int(number), entry)
            elif entry["do"] == "command":
                self.command(entry["text"])
            elif entry["do"] == "notice":
                self.tell(entry["text"])
            del self.state["inbound"][number]
            self.state["offset"] = int(number) + 1
            self.memory.save()

    def post(self, number, entry):
        update = dict(entry["say"], room=self.me["room"], generation=self.me["generation"], bot_id=self.me["bot_id"],
                      update_id=number, chat_id=self.me["chat_id"], user_id=self.me["user_id"], key=self.key)
        try:
            cid = self.concierge.post(update)
        except Closed:
            raise
        except Refused as refusal:
            self.tell(f"Not posted: {refusal}")
            return
        if isinstance(entry.get("telegram_id"), int):
            self.state["replies"][str(entry["telegram_id"])] = {"cid": cid, "from": "owner", "at": time.time()}

    def command(self, text):
        word, _, rest = text.partition(" ")
        word, rest = word.split("@")[0].lower(), rest.strip()
        if word == "/headlines" and rest in ("on", "off"):
            self.state["headlines"] = rest == "on"
            self.tell("One-line messages are " + rest + ". Messages that ask for you are always sent whole.")
        elif word == "/skipped":
            listed = ", ".join(f"#{clock}" for clock in self.state["skipped"][-60:])
            self.tell(f"Not sent as one line ({len(self.state['skipped'])}): {listed}\n/full <number> sends one whole."
                      if listed else "Nothing was left unsent.")
        elif word == "/full" and rest.lstrip("#").isdigit():
            self.full(int(rest.lstrip("#")))
        else:
            self.tell(HELP)

    def full(self, clock):
        self.still_open()
        found = [message for message in self.concierge.thread(self.me["room"], clock - 1) if message.get("clock") == clock]
        if not found:
            self.tell(f"There is no message #{clock} in {self.me['room']}.")
            return
        for text in parts_of(found[0]):
            self.remember(self.tell(text), found[0])
        if clock in self.state["skipped"]:
            self.state["skipped"].remove(clock)

    # ── room to phone ──
    def remember(self, telegram_id, message):
        self.state["replies"][str(telegram_id)] = {"cid": message["cid"], "from": message.get("from"), "at": time.time()}

    def new_messages(self):
        """The room's messages after where sending has reached. The place is checked by the message
        that stands there, not by its number alone: a room started again is a gap, not a silence."""
        at = self.state["position"]
        if at is None:
            thread = self.concierge.thread(self.me["room"], 0)
            self.state["position"] = {"clock": thread[-1]["clock"], "cid": thread[-1]["cid"]} if thread else {"clock": 0, "cid": ""}
            self.memory.save()
            return []
        thread = self.concierge.thread(self.me["room"], max(0, at["clock"] - 1))
        if at["clock"] == 0:
            return thread
        if thread and thread[0].get("clock") == at["clock"] and thread[0].get("cid") == at["cid"]:
            return thread[1:]
        whole = self.concierge.thread(self.me["room"], 0)
        self.state["gap"] = (f"The room {self.me['room']} is not as it was at message #{at['clock']}: it was started again or changed. "
                             f"What came in between was not sent. It now holds {len(whole)} messages; /full <number> sends one.")
        self.state["position"] = {"clock": whole[-1]["clock"], "cid": whole[-1]["cid"]} if whole else {"clock": 0, "cid": ""}
        self.state["sending"] = None
        self.memory.save()
        return []

    def deliver(self):
        """Send what is new in the room. The place moves past a message only once every part of
        it was confirmed, or it was written down as not sent."""
        waiting = self.new_messages()
        if self.state["gap"]:
            self.tell(self.state["gap"])
            self.state["gap"] = None
            self.memory.save()
        self.announce()
        lines = 0
        for message in waiting:
            if is_owners_own(message):
                pass
            elif asks_owner(message):
                self.send_whole(message)
            elif self.state["headlines"] and lines < HEADLINES_A_PASS:
                self.remember(self.tell(f"{heading(message)}\n{headline(message)}", quiet=True), message)
                lines += 1
            elif self.state["headlines"]:
                self.state["skipped"].append(message["clock"])
                self.state["unannounced"].append(message["clock"])
            self.state["position"] = {"clock": message["clock"], "cid": message["cid"]}
            self.memory.save()
        self.announce()

    def announce(self):
        """Say which one-line messages were written down as not sent. They stay listed by /skipped
        whether or not this notice arrives; the notice itself is owed until Telegram confirms it."""
        left = self.state["unannounced"]
        if not left:
            return
        self.tell(f"{len(left)} more one-line messages were not sent: #{left[0]} to #{left[-1]}. "
                  "/skipped lists them and /full <number> sends one whole.", quiet=True)
        self.state["unannounced"] = []
        self.memory.save()

    def send_whole(self, message):
        texts, doing = parts_of(message), self.state["sending"]
        if not doing or doing["cid"] != message["cid"]:
            doing = self.state["sending"] = {"cid": message["cid"], "sent": []}
            self.memory.save()
        for text in texts[len(doing["sent"]):]:
            doing["sent"].append(self.tell(text))
            self.memory.save()
        for telegram_id in doing["sent"]:
            self.remember(telegram_id, message)
        self.state["sending"] = None

    # ── the round ──
    def still_open(self):
        """Stop unless the way in is still the set-up this bridge started under. Asked at the start of
        a round, after the wait for news, and before each text that is sent, so a closed or changed
        way in is not served from memory. One request already on its way is not called back."""
        if self.concierge.status() != self.me:
            raise Closed("the way in has been set up again since this bridge started; nothing more was sent or posted")

    def once(self, poll=POLL_SECONDS):
        self.still_open()
        self.settle()
        updates = self.telegram.call("getUpdates", {"offset": self.state["offset"], "timeout": poll, "allowed_updates": ["message"]},
                                     seconds=poll + HTTP_SECONDS)
        self.take(updates if isinstance(updates, list) else [])
        self.still_open()                       # the wait for news is long: ask again before acting on it
        self.settle()
        self.deliver()


def open_bridge(secrets_store=None, telegram=None, concierge=None):
    """Check that the set-up, the bot and what is remembered all belong together, and give the bridge."""
    secrets_store, concierge = secrets_store or Secrets(), concierge or Concierge()
    identity = concierge.status()
    telegram = telegram or Telegram(secrets_store.token())
    bot = telegram.call("getMe", {})
    if not isinstance(bot, dict) or bot.get("id") != identity["bot_id"]:
        raise Closed("the bot whose token is in the Keychain is not the bot the way in was set up for")
    memory = Memory(state_folder())
    if memory.load() is None:
        memory.state = fresh_state(identity)
        memory.save()
    elif memory.state.get("schema") != "telegram-bridge/1" or memory.state.get("identity") != identity:
        raise Closed("what the bridge remembers belongs to another set-up (bot, account, room or set-up number). "
                     "Run `bridge.py reset` to set it aside and begin afresh; nothing was sent or posted.")
    return Bridge(memory, telegram, concierge, secrets_store.key())


def cmd_run(rounds=None, opened=open_bridge, sleep=time.sleep):
    with only_one(state_folder()):
        bridge = opened()
        print(f"telegram-bridge: running for {bridge.me['room']}", file=sys.stderr, flush=True)
        while rounds is None or rounds > 0:
            rounds = None if rounds is None else rounds - 1
            try:
                bridge.once()
            except Closed:
                raise
            except Trouble as trouble:
                print(f"telegram-bridge: {trouble}; trying again shortly", file=sys.stderr, flush=True)
                sleep(getattr(trouble, "wait", None) or WAIT_AFTER_TROUBLE)
    return 0


def cmd_check():
    with only_one(state_folder()):
        bridge = open_bridge()
    print(f"The bridge is ready for {bridge.me['room']} (set-up number {bridge.me['generation']}). Nothing was sent or posted.")
    return 0


def cmd_reset():
    with only_one(state_folder()):
        kept = Memory(state_folder()).set_aside()
    print(f"The old state was kept as {kept}. The next start begins at the room's newest message." if kept
          else "There was no state to set aside.")
    return 0


def cmd_make_key():
    """The owner's step: make the bridge's key, keep it in the Keychain, and print its SHA-256
    for `coord telegram-setup --key-hash`. The key itself is never shown or put on a command line."""
    if not sys.stdin.isatty():
        raise Trouble("`make-key` is the owner's step: run it yourself in a terminal")
    key = secrets.token_urlsafe(48)
    order = f"add-generic-password -U -s {KEYCHAIN_SERVICE} -a bridge-key -w {key}\n"
    done = subprocess.run([SECURITY, "-i"], input=order, capture_output=True, text=True, timeout=COMMAND_SECONDS, check=False)
    if done.returncode != 0:
        raise Trouble("the Keychain did not take the key")
    print(hashlib.sha256(key.encode("utf-8")).hexdigest())
    return 0


COMMANDS = {"run": cmd_run, "check": cmd_check, "reset": cmd_reset, "make-key": cmd_make_key}


def main(argv):
    if len(argv) != 1 or argv[0] not in COMMANDS:
        print("usage: bridge.py run | check | reset | make-key", file=sys.stderr)
        return 2
    try:
        return COMMANDS[argv[0]]()
    except Trouble as trouble:
        print(f"telegram-bridge: {trouble}", file=sys.stderr)
        return 3 if isinstance(trouble, Closed) else 1
    except KeyboardInterrupt:
        return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
