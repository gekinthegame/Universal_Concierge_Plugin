"""Tests for the Telegram bridge. Nothing here reaches Telegram or a real Concierge store:
Telegram is a stand-in object (and, for the HTTP layer, a server on this computer), and
Concierge is a stand-in object (and, for the command layer, a small script)."""

import http.server
import json
import os
import stat
import sys
import tempfile
import threading
import unittest

import bridge

ROOM, TOKEN, KEY = "coord/test-project", "7001:TEST-token", "TEST-bridge-key-0123456789abcdefghij"
IDENTITY = {"generation": 1, "room": ROOM, "bot_id": 7001, "user_id": 4242, "chat_id": 4242}


class FakeTelegram:
    """Remembers what was sent; hands out the updates it is given; can fail on request."""

    def __init__(self):
        self.sent, self.updates, self.fail, self.bot = [], [], [], 7001

    def call(self, method, params, seconds=0):
        if self.fail and self.fail[0][0] == method:
            raise self.fail.pop(0)[1]
        if method == "getMe":
            return {"id": self.bot, "is_bot": True}
        if method == "getUpdates":
            return [update for update in self.updates if update["update_id"] >= params["offset"]]
        self.sent.append(params)
        return {"message_id": 900 + len(self.sent)}

    def texts(self):
        return [params["text"] for params in self.sent]


class FakeConcierge:
    """A room in memory with the way in's rule: one bot and update is one message."""

    def __init__(self):
        self.room, self.by_update, self.posts, self.fail, self.identity = [], {}, [], [], dict(IDENTITY)

    def status(self):
        return dict(self.identity)

    def add(self, sender, to, kind, body, **more):
        message = dict({"cid": f"cid-{len(self.room) + 1}", "clock": len(self.room) + 1, "from": sender, "to": to, "type": kind,
                        "body": body, "needs_owner": kind in ("question", "approval-request", "blocked", "ready-for-review")}, **more)
        self.room.append(message)
        return message

    def post(self, update):
        self.posts.append(dict(update))
        if self.fail:
            raise self.fail.pop(0)
        known = (update["bot_id"], update["update_id"])
        if known not in self.by_update:
            made = self.add("owner", update["to"], update["type"], update["body"], owner_sent="telegram", reply_to=update.get("reply_to"))
            self.by_update[known] = made["cid"]
        return self.by_update[known]

    def thread(self, room, after):
        return [dict(message) for message in self.room if message["clock"] > after]


def update(number, text, **more):
    message = dict({"message_id": 100 + number, "chat": {"id": 4242, "type": "private"}, "from": {"id": 4242, "is_bot": False}, "text": text}, **more)
    return {"update_id": number, "message": message}


class Bridged(unittest.TestCase):
    def setUp(self):
        self.folder = tempfile.TemporaryDirectory()
        self.telegram, self.concierge = FakeTelegram(), FakeConcierge()
        self.bridge = self.start()

    def tearDown(self):
        self.folder.cleanup()

    def start(self):
        """A bridge as after a start: what it knows is what is on the disk."""
        memory = bridge.Memory(self.folder.name)
        if memory.load() is None:
            memory.state = bridge.fresh_state(dict(IDENTITY))
            memory.save()
        return bridge.Bridge(memory, self.telegram, self.concierge, KEY)

    def round(self):
        self.bridge.once(poll=0)

    def owner_words(self):
        return [(m["to"], m["type"], m["body"], m.get("reply_to")) for m in self.concierge.room if m["from"] == "owner"]


class PhoneToRoom(Bridged):
    def test_an_update_from_the_owner_is_posted_once_and_then_finished(self):
        self.telegram.updates = [update(5, "TEST hello")]
        self.round()
        self.assertEqual(self.owner_words(), [(["*"], "note", "TEST hello", None)])
        sent = self.concierge.posts[0]
        self.assertEqual({name: sent[name] for name in ("room", "generation", "bot_id", "update_id", "chat_id", "user_id", "key")},
                         dict(IDENTITY, update_id=5, key=KEY))
        self.assertEqual((self.bridge.state["offset"], self.bridge.state["inbound"]), (6, {}))
        self.round()                                # Telegram would not hand it out again; nor is it posted again
        self.assertEqual(len(self.concierge.posts), 1)
        self.assertEqual(self.telegram.sent, [], "the owner's own words are not sent back to the phone")

    def test_a_stop_at_any_step_neither_loses_nor_doubles_the_message(self):
        self.telegram.updates = [update(5, "TEST one"), update(6, "TEST two")]
        # Stop after the updates are written down, before anything is posted.
        self.bridge.take(self.telegram.updates)
        self.assertEqual((sorted(self.bridge.state["inbound"]), self.bridge.state["offset"], self.concierge.posts), (["5", "6"], 0, []))
        self.bridge = self.start()
        # The post lands, but the stop comes before that is written down: it is posted again, and is the same message.
        self.concierge.post({"to": ["*"], "type": "note", "body": "TEST one", "bot_id": 7001, "update_id": 5})
        self.bridge = self.start()
        # A try with no certain outcome finishes nothing: the update stays written down, and nothing after it is done.
        self.concierge.fail = [bridge.Trouble("TEST no answer")]
        with self.assertRaises(bridge.Trouble):
            self.bridge.settle()
        self.assertEqual((self.bridge.state["offset"], sorted(self.bridge.state["inbound"])), (0, ["5", "6"]))
        self.bridge = self.start()
        self.round()
        self.assertEqual([words[2] for words in self.owner_words()], ["TEST one", "TEST two"])
        self.assertEqual((self.bridge.state["offset"], self.bridge.state["inbound"]), (7, {}))

    def test_only_the_owners_private_chat_is_listened_to(self):
        self.telegram.updates = [
            update(1, "TEST other person", **{"from": {"id": 99, "is_bot": False}}),
            update(2, "TEST group", chat={"id": -100, "type": "group"}),
            update(3, "TEST other chat", chat={"id": 77, "type": "private"}),
            update(4, "TEST bot", **{"from": {"id": 4242, "is_bot": True}}),
            {"update_id": 5, "message": {"message_id": 1, "chat": {"id": 4242, "type": "private"}, "from": {"id": 4242}, "photo": []}},
            {"update_id": 6, "edited_message": {"text": "TEST edit"}},
            update(7, "   "),
        ]
        self.round()
        self.assertEqual((self.concierge.posts, self.telegram.sent, self.bridge.state["offset"]), ([], [], 8))

    def test_a_reply_answers_the_room_message_it_was_made_to_and_an_unknown_one_is_not_posted(self):
        asked = self.concierge.add("codex", ["owner"], "question", "TEST may I?")
        self.bridge.state["position"] = {"clock": 0, "cid": ""}
        self.round()
        shown = 900 + len(self.telegram.sent)
        self.telegram.updates = [update(8, "TEST yes", reply_to_message={"message_id": shown}),
                                 update(9, "TEST to what?", reply_to_message={"message_id": 12345})]
        self.round()
        self.assertEqual(self.owner_words(), [(["codex"], "reply", "TEST yes", asked["cid"])])
        self.assertIn("cannot tell which room message", self.telegram.texts()[-1])
        # The owner's own message can be replied to as well: it was remembered when it was posted.
        self.telegram.updates = [update(10, "TEST more", reply_to_message={"message_id": 108})]
        self.round()
        self.assertEqual(self.owner_words()[-1], (["*"], "reply", "TEST more", self.concierge.room[1]["cid"]))

    def test_a_reply_to_a_message_fetched_in_the_same_batch_is_posted_as_a_reply(self):
        # Codex TG209-R3: two messages arrive together, the second answering the first.
        self.telegram.updates = [update(5, "TEST first"), update(6, "TEST about the first", reply_to_message={"message_id": 105})]
        self.round()
        first = self.concierge.room[0]["cid"]
        self.assertEqual(self.owner_words(), [(["*"], "note", "TEST first", None), (["*"], "reply", "TEST about the first", first)])
        self.assertEqual((self.bridge.state["offset"], self.telegram.sent), (7, []))
        # Written down, stopped, and started again before either is posted: the same outcome.
        self.telegram.updates = [update(7, "TEST third"), update(8, "TEST about the third", reply_to_message={"message_id": 107})]
        self.bridge.take(self.telegram.updates)
        self.assertEqual(self.bridge.state["inbound"]["8"], {"do": "message", "text": "TEST about the third", "telegram_id": 108, "answers": 107})
        self.bridge = self.start()
        self.round()
        self.assertEqual(self.owner_words()[-1], (["*"], "reply", "TEST about the third", self.concierge.room[2]["cid"]))

    def test_a_way_in_closed_or_set_up_again_while_running_stops_the_bridge_before_anything_is_done(self):
        # Codex TG209-R1.
        self.round()
        self.concierge.add("codex", ["owner"], "question", "TEST must not leave after the close")
        self.telegram.updates = [update(5, "TEST must wait")]
        for changed in ({"generation": 2}, {"room": "coord/another-project"}):
            self.concierge.identity = dict(IDENTITY, **changed)
            with self.assertRaisesRegex(bridge.Closed, "set up again"):
                self.round()
        real = self.concierge.status
        self.concierge.status = lambda: (_ for _ in ()).throw(bridge.Closed("the Telegram way in is not set up on this computer"))
        with self.assertRaisesRegex(bridge.Closed, "not set up"):
            self.round()
        self.assertEqual((self.telegram.sent, self.concierge.posts, self.bridge.state["offset"], self.bridge.state["position"]["clock"]), ([], [], 0, 0))
        # Closed during the long wait for news: the update is written down, and nothing is posted or sent.
        self.concierge.status, self.concierge.identity, asked = real, dict(IDENTITY), []

        def closes_after_the_wait():
            asked.append(1)
            if len(asked) == 2:
                raise bridge.Closed("the Telegram way in is not set up on this computer")
            return dict(IDENTITY)
        self.concierge.status = closes_after_the_wait
        with self.assertRaises(bridge.Closed):
            self.round()
        self.assertEqual((self.telegram.sent, self.concierge.posts, sorted(self.bridge.state["inbound"]), self.bridge.state["offset"]), ([], [], ["5"], 0))
        # Open again under the same set-up: both go through, once.
        self.concierge.status = real
        self.bridge = self.start()
        self.round()
        self.assertEqual((len(self.concierge.posts), len(self.telegram.sent)), (1, 1))
        with self.assertRaises(bridge.Closed):
            self.concierge.identity = dict(IDENTITY, generation=3)
            self.bridge.command("/full 1")

    def test_a_first_word_with_an_at_sign_speaks_to_one_agent(self):
        self.telegram.updates = [update(1, "@codex TEST please look"), update(2, "@owner TEST not a label to write to"),
                                 update(3, "@Not-A-Label TEST"), update(4, "@codex")]
        self.round()
        self.assertEqual([(words[0], words[2]) for words in self.owner_words()],
                         [(["codex"], "TEST please look"), (["*"], "@owner TEST not a label to write to"),
                          (["*"], "@Not-A-Label TEST"), (["*"], "@codex")])

    def test_a_refused_update_is_said_so_and_a_closed_way_in_stops_the_bridge_with_nothing_lost(self):
        self.telegram.updates = [update(1, "TEST too long"), update(2, "TEST kept")]
        self.concierge.fail = [bridge.Refused("TEST `body` is over the limit"), bridge.Closed("the way in has been set up again")]
        with self.assertRaises(bridge.Closed):
            self.round()
        self.assertEqual(self.telegram.texts(), ["Not posted: TEST `body` is over the limit"])
        self.assertEqual((self.bridge.state["offset"], sorted(self.bridge.state["inbound"]), self.owner_words()), (2, ["2"], []))

    def test_commands_are_answered_here_and_never_posted(self):
        self.telegram.updates = [update(1, "/help"), update(2, "/headlines off"), update(3, "/nonsense"), update(4, "/skipped")]
        self.round()
        self.assertEqual(self.concierge.posts, [])
        self.assertEqual(self.bridge.state["headlines"], False)
        self.assertIn("not approval", self.telegram.texts()[0])
        self.assertEqual(self.telegram.texts()[3], "Nothing was left unsent.")


class RoomToPhone(Bridged):
    def test_the_first_start_begins_at_the_rooms_newest_message(self):
        for n in range(3):
            self.concierge.add("claude", ["owner"], "question", f"TEST old {n}")
        self.round()
        self.assertEqual((self.telegram.sent, self.bridge.state["position"]), ([], {"clock": 3, "cid": "cid-3"}))
        self.concierge.add("claude", ["owner"], "question", "TEST new")
        self.round()
        self.assertEqual(self.telegram.texts(), ["#4 claude → owner · question\nTEST new"])

    def test_what_asks_for_the_owner_is_sent_whole_and_aloud_and_the_rest_as_one_quiet_line(self):
        self.round()
        self.concierge.add("codex", ["claude"], "review", "TEST first line\nsecond line " + "x" * 300)
        self.concierge.add("codex", ["claude"], "blocked", "TEST blocked " + "y" * 300)
        self.concierge.add("ag", ["owner"], "note", "TEST to the owner")
        self.concierge.add("owner", ["*"], "note", "TEST from the window", owner_sent="window")
        self.concierge.add("owner", ["*"], "note", "TEST not proven", owner_sent="unconfirmed")
        self.round()
        texts = self.telegram.texts()
        self.assertEqual(len(texts), 4)
        self.assertTrue(texts[0].startswith("#1 codex → claude · review\nTEST first line second line x") and texts[0].endswith("…"))
        self.assertLessEqual(len(texts[0].splitlines()[1]), bridge.HEADLINE_CHARS)
        self.assertTrue(texts[1].endswith("y" * 300))
        self.assertEqual(texts[2], "#3 ag → owner · note\nTEST to the owner")
        self.assertTrue(texts[3].startswith("NOT CONFIRMED AS YOURS. #5 owner"))
        self.assertEqual([params["disable_notification"] for params in self.telegram.sent], [True, False, False, False])
        for params in self.telegram.sent:
            self.assertEqual(params["link_preview_options"], {"is_disabled": True})
            self.assertNotIn("parse_mode", params)
            self.assertEqual(params["chat_id"], 4242)

    def test_a_long_message_goes_in_parts_and_a_stop_between_parts_sends_only_the_rest(self):
        self.round()
        body = "TEST " + "a" * 4500 + "b" * 4500 + "c" * 10
        self.concierge.add("claude", ["owner"], "ready-for-review", body)
        # Part 1 is confirmed, part 2 fails.
        real = self.telegram.call
        calls = []

        def second_fails(method, params, seconds=0):
            calls.append(method)
            if method == "sendMessage" and calls.count("sendMessage") == 2:
                raise bridge.Trouble("TEST the line dropped")
            return real(method, params, seconds)
        self.telegram.call = second_fails
        with self.assertRaises(bridge.Trouble):
            self.bridge.deliver()
        self.assertEqual((len(self.telegram.sent), self.bridge.state["position"]["clock"], len(self.bridge.state["sending"]["sent"])), (1, 0, 1))
        self.telegram.call = real
        self.bridge = self.start()
        self.bridge.deliver()
        texts = self.telegram.texts()
        self.assertEqual([text.splitlines()[0] for text in texts], [f"#1 claude → owner · ready-for-review · part {n}/3" for n in (1, 2, 3)])
        self.assertEqual("".join(text.split("\n", 1)[1] for text in texts), body)
        self.assertEqual((self.bridge.state["position"]["clock"], self.bridge.state["sending"]), (1, None))
        self.assertEqual(len([entry for entry in self.bridge.state["replies"].values() if entry["cid"] == "cid-1"]), 3)

    def test_a_way_in_closed_during_a_long_delivery_stops_it_at_the_next_text(self):
        # Codex 222: the look before a round is not enough for a queue of messages or parts.
        self.round()
        self.concierge.add("claude", ["owner"], "ready-for-review", "TEST " + "a" * 4500 + "b" * 4500)
        for n in range(5):
            self.concierge.add("claude", ["codex"], "note", f"TEST note {n}")
        real, asked = self.concierge.status, []

        def closes_after(most):
            def status():
                asked.append(1)
                if len(asked) > most:
                    raise bridge.Closed("the Telegram way in is not set up on this computer")
                return real()
            return status
        # Two looks open the round; the third is for part 1, which goes; the fourth, for part 2, finds it closed.
        self.concierge.status = closes_after(3)
        with self.assertRaises(bridge.Closed):
            self.round()
        self.assertEqual((len(self.telegram.sent), len(self.bridge.state["sending"]["sent"]), self.bridge.state["position"]["clock"]), (1, 1, 0))
        # Open again: the rest of that message, then two one-line messages before it closes once more.
        asked.clear()
        self.concierge.status = closes_after(2 + 2 + 2)
        self.bridge = self.start()
        with self.assertRaises(bridge.Closed):
            self.round()
        self.assertEqual((len(self.telegram.sent), self.bridge.state["sending"], self.bridge.state["position"]["clock"]), (5, None, 3))
        # A queued answer to a command, and a notice, are held back the same way.
        self.concierge.status = real
        self.bridge = self.start()
        self.bridge.take([update(5, "/help"), update(6, "TEST to what?", reply_to_message={"message_id": 12345})])
        asked.clear()
        self.concierge.status = closes_after(0)
        with self.assertRaises(bridge.Closed):
            self.bridge.settle()
        self.assertEqual((len(self.telegram.sent), sorted(self.bridge.state["inbound"]), self.bridge.state["offset"]), (5, ["5", "6"], 0))
        self.concierge.status = real
        self.round()
        self.assertEqual((len(self.telegram.sent), self.bridge.state["inbound"], self.bridge.state["position"]["clock"]), (5 + 2 + 3, {}, 6))

    def test_no_text_is_longer_than_telegram_takes_whatever_the_heading_or_the_letters(self):
        # Codex TG209-R2: sixteen long names in the heading, and letters Telegram counts as two.
        self.round()
        names = [chr(97 + n) * 64 for n in range(16)]
        body = "TEST " + "é" * 5000 + "\U0001F600" * 3000 + "z"
        self.concierge.add("s" * 64, names, "approval-request", body)
        self.concierge.add("s" * 64, names, "note", "TEST short")
        self.concierge.add("owner", names, "note", body, owner_sent="unconfirmed")
        self.round()
        texts = self.telegram.texts()
        self.assertEqual(max(bridge.units(text) for text in texts) <= 4096, True, [bridge.units(text) for text in texts])
        whole = [text for text in texts if " · approval-request · part " in text.splitlines()[0]]
        self.assertGreater(len(whole), 2)
        self.assertEqual("".join(text.split("\n", 1)[1] for text in whole), body)
        self.assertTrue(all(text.splitlines()[0].startswith("#1 " + "s" * 64 + " → " + "a" * 64) and "… · approval-request" in text.splitlines()[0] for text in whole))
        self.assertTrue(any(text.startswith("NOT CONFIRMED AS YOURS. #3 owner") for text in texts))
        self.assertEqual((self.bridge.state["position"]["clock"], self.bridge.state["sending"]), (3, None))
        self.assertEqual((bridge.cut("", 5), bridge.cut("abcdef", 4), bridge.cut("a\U0001F600b", 2)), ([""], ["abcd", "ef"], ["a", "\U0001F600", "b"]))

    def test_one_line_messages_beyond_the_limit_are_written_down_announced_and_can_be_read(self):
        self.round()
        for n in range(bridge.HEADLINES_A_PASS + 5):
            self.concierge.add("claude", ["codex"], "note", f"TEST note {n}")
        self.concierge.add("codex", ["owner"], "question", "TEST still sent whole")
        self.telegram.fail = []
        self.round()
        texts = self.telegram.texts()
        self.assertEqual(len(texts), bridge.HEADLINES_A_PASS + 2)
        self.assertEqual(texts[-2], "#36 codex → owner · question\nTEST still sent whole")
        self.assertEqual(texts[-1].split(".")[0], "5 more one-line messages were not sent: #31 to #35")
        self.assertEqual((self.bridge.state["skipped"], self.bridge.state["unannounced"], self.bridge.state["position"]["clock"]),
                         ([31, 32, 33, 34, 35], [], 36))
        self.round()
        self.assertEqual(len(self.telegram.sent), bridge.HEADLINES_A_PASS + 2, "nothing is said twice")
        self.telegram.updates = [update(1, "/skipped"), update(2, "/full 33"), update(3, "/full #999")]
        self.round()
        self.assertIn("#31, #32, #33, #34, #35", self.telegram.texts()[-3])
        self.assertEqual(self.telegram.texts()[-2], "#33 claude → codex · note\nTEST note 32")
        self.assertIn("no message #999", self.telegram.texts()[-1])
        self.assertEqual(self.bridge.state["skipped"], [31, 32, 34, 35])

    def test_a_notice_of_unsent_lines_that_did_not_arrive_is_still_owed(self):
        self.round()
        for n in range(bridge.HEADLINES_A_PASS + 2):
            self.concierge.add("claude", ["codex"], "note", f"TEST note {n}")
        real, count = self.telegram.call, []

        def last_fails(method, params, seconds=0):
            count.append(method)
            if method == "sendMessage" and count.count("sendMessage") == bridge.HEADLINES_A_PASS + 1:
                raise bridge.Trouble("TEST the line dropped")
            return real(method, params, seconds)
        self.telegram.call = last_fails
        with self.assertRaises(bridge.Trouble):
            self.round()
        self.assertEqual((self.bridge.state["unannounced"], self.bridge.state["skipped"]), ([31, 32], [31, 32]))
        self.telegram.call = real
        self.bridge = self.start()
        self.round()
        self.assertIn("2 more one-line messages were not sent: #31 to #32", self.telegram.texts()[-1])
        self.assertEqual(self.bridge.state["unannounced"], [])

    def test_with_one_line_messages_off_only_what_asks_for_the_owner_is_sent(self):
        self.round()
        self.bridge.state["headlines"] = False
        self.concierge.add("claude", ["codex"], "note", "TEST quiet")
        self.concierge.add("claude", ["owner"], "question", "TEST aloud")
        self.round()
        self.assertEqual(self.telegram.texts(), ["#2 claude → owner · question\nTEST aloud"])
        self.assertEqual((self.bridge.state["skipped"], self.bridge.state["position"]["clock"]), ([], 2))

    def test_a_room_started_again_is_reported_as_a_gap_and_not_as_silence(self):
        self.concierge.add("claude", ["owner"], "question", "TEST one")
        self.concierge.add("claude", ["owner"], "question", "TEST two")
        self.round()
        self.concierge.room = []
        for n in range(4):
            self.concierge.add("codex", ["owner"], "question", f"TEST another room {n}")
        self.concierge.room[1]["cid"] = "cid-other"
        self.round()
        self.assertEqual(len(self.telegram.sent), 1)
        self.assertIn("is not as it was at message #2", self.telegram.texts()[0])
        self.assertEqual(self.bridge.state["position"], {"clock": 4, "cid": "cid-4"})
        # A numbering gap alone, with the place still standing, is not a gap.
        self.concierge.room.append(dict(self.concierge.room[-1], clock=9, cid="cid-9", body="TEST after a jump"))
        self.round()
        self.assertEqual(self.telegram.texts()[-1], "#9 codex → owner · question\nTEST after a jump")


class Opening(unittest.TestCase):
    def setUp(self):
        self.folder = tempfile.TemporaryDirectory()
        self.kept = os.environ.get("TELEGRAM_BRIDGE_STATE")
        os.environ["TELEGRAM_BRIDGE_STATE"] = self.folder.name
        self.telegram, self.concierge = FakeTelegram(), FakeConcierge()
        self.secrets = type("S", (), {"token": lambda self: TOKEN, "key": lambda self: KEY})()

    def tearDown(self):
        os.environ.pop("TELEGRAM_BRIDGE_STATE") if self.kept is None else os.environ.__setitem__("TELEGRAM_BRIDGE_STATE", self.kept)
        self.folder.cleanup()

    def open(self):
        return bridge.open_bridge(self.secrets, self.telegram, self.concierge)

    def test_the_set_up_the_bot_and_what_is_remembered_must_belong_together(self):
        first = self.open()
        self.assertEqual(first.me, IDENTITY)
        self.assertEqual(stat.S_IMODE(os.stat(os.path.join(self.folder.name, "state.json")).st_mode) & 0o077, 0)
        self.telegram.bot = 7002
        with self.assertRaisesRegex(bridge.Closed, "not the bot the way in was set up for"):
            self.open()
        self.telegram.bot = 7001
        for changed in ({"generation": 2}, {"room": "coord/another-project"}, {"user_id": 5, "chat_id": 5}):
            self.concierge.identity = dict(IDENTITY, **changed)
            with self.assertRaisesRegex(bridge.Closed, "belongs to another set-up"):
                self.open()
        # Set aside, the bridge begins afresh under the new set-up and the old state is kept.
        self.assertEqual(bridge.cmd_reset(), 0)
        again = self.open()
        self.assertEqual((again.me["user_id"], again.state["offset"]), (5, 0))
        self.assertEqual(len([name for name in os.listdir(self.folder.name) if name.endswith(".old.json")]), 1)

    def test_the_running_loop_waits_after_trouble_and_stops_when_the_way_in_is_closed(self):
        made, waits, rounds = self.open(), [], []
        slow = bridge.Trouble("TEST Telegram says slow down")
        slow.wait = 7
        script = [None, bridge.Trouble("TEST no answer"), slow, None, bridge.Closed("TEST the way in is closed"), None]

        def once(poll=0):
            rounds.append(1)
            step = script.pop(0)
            if step:
                raise step
        made.once = once
        with self.assertRaisesRegex(bridge.Closed, "TEST the way in is closed"):
            bridge.cmd_run(opened=lambda: made, sleep=waits.append)
        self.assertEqual((len(rounds), waits, script), (5, [bridge.WAIT_AFTER_TROUBLE, 7], [None]))
        # The lock is let go when it stops, and a counted run ends by itself.
        self.assertEqual(bridge.cmd_run(rounds=1, opened=lambda: made, sleep=waits.append), 0)
        # From the command line a closed way in is exit 3 and other trouble exit 1.
        real = bridge.COMMANDS["check"]
        try:
            bridge.COMMANDS["check"] = lambda: (_ for _ in ()).throw(bridge.Closed("TEST closed"))
            self.assertEqual(bridge.main(["check"]), 3)
            bridge.COMMANDS["check"] = lambda: (_ for _ in ()).throw(bridge.Trouble("TEST trouble"))
            self.assertEqual(bridge.main(["check"]), 1)
        finally:
            bridge.COMMANDS["check"] = real

    def test_a_state_file_that_cannot_be_read_stops_the_bridge(self):
        with open(os.path.join(self.folder.name, "state.json"), "w", encoding="utf-8") as file:
            file.write("not json")
        with self.assertRaisesRegex(bridge.Trouble, "state file cannot be read"):
            self.open()

    def test_a_second_copy_is_refused(self):
        with bridge.only_one(self.folder.name):
            with self.assertRaisesRegex(bridge.Trouble, "already running"):
                with bridge.only_one(self.folder.name):
                    pass


class Answering(http.server.BaseHTTPRequestHandler):
    """Telegram's API on this computer, for the HTTP layer alone."""
    seen = []

    def do_POST(self):
        Answering.seen.append((self.path, json.loads(self.rfile.read(int(self.headers["Content-Length"])))))
        method = self.path.rsplit("/", 1)[1]
        status, said = {"getMe": (200, {"ok": True, "result": {"id": 7001}}),
                        "sendMessage": (429, {"ok": False, "description": f"Too Many Requests for {TOKEN}", "parameters": {"retry_after": 7}}),
                        "getUpdates": (200, {"ok": False, "description": "TEST refused"})}.get(method, (500, None))
        body = json.dumps(said).encode() if said else b"<html>not json</html>"
        self.send_response(status)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_):
        pass


class OverHttp(unittest.TestCase):
    def setUp(self):
        self.server = http.server.HTTPServer(("127.0.0.1", 0), Answering)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.api, bridge.API = bridge.API, f"http://127.0.0.1:{self.server.server_port}"
        Answering.seen = []

    def tearDown(self):
        bridge.API = self.api
        self.server.shutdown()
        self.server.server_close()

    def test_answers_and_refusals_are_read_and_the_token_is_never_in_what_is_reported(self):
        telegram = bridge.Telegram(TOKEN)
        self.assertEqual(telegram.call("getMe", {}), {"id": 7001})
        self.assertEqual(Answering.seen[0][0], f"/bot{TOKEN}/getMe")
        for method in ("sendMessage", "getUpdates", "deleteWebhook"):
            with self.assertRaises(bridge.Trouble) as caught:
                telegram.call(method, {"chat_id": 1, "text": "TEST"})
            self.assertNotIn(TOKEN, str(caught.exception))
            self.assertNotIn("127.0.0.1", str(caught.exception))
        self.assertEqual(caught.exception.wait, None)
        with self.assertRaises(bridge.Trouble) as slow:
            telegram.call("sendMessage", {})
        self.assertEqual(slow.exception.wait, 7)
        bridge.API = "http://127.0.0.1:9"                     # nothing listens there
        with self.assertRaises(bridge.Trouble) as down:
            telegram.call("getMe", {}, seconds=2)
        self.assertNotIn(TOKEN, str(down.exception))


STAND_IN = '''#!{python}
import json, sys
words = sys.argv[1:]
if words == ["coord", "telegram-status"]:
    print(json.dumps({status}))
elif words == ["coord", "telegram-post"]:
    update = json.load(sys.stdin)
    if update["body"] == "TEST refuse":
        print("security policy failure: `body` is over the limit", file=sys.stderr); sys.exit(2)
    if update["body"] == "TEST closed":
        print("security policy failure: the way in has been set up again since this bridge started", file=sys.stderr); sys.exit(2)
    if update["body"] == "TEST crash":
        sys.exit(1)
    print(json.dumps({{"cid": "cid-" + str(update["update_id"]), "recorded": True, "repeat": False}}))
elif words == ["mcp", "serve"]:
    for line in sys.stdin:
        ask = json.loads(line)
        if ask.get("method") == "initialize":
            print(json.dumps({{"jsonrpc": "2.0", "id": ask["id"], "result": {{}}}}))
        if ask.get("method") == "tools/call":
            after = ask["params"]["arguments"]["after"]
            text = json.dumps({{"room": ask["params"]["arguments"]["room"], "messages": [{{"cid": "cid-9", "clock": after + 1}}]}})
            print(json.dumps({{"jsonrpc": "2.0", "id": ask["id"], "result": {{"content": [{{"type": "text", "text": text}}], "isError": {error}}}}}))
'''


class ThroughTheProgram(unittest.TestCase):
    def setUp(self):
        self.folder = tempfile.TemporaryDirectory()
        self.kept = os.environ.get("CONCIERGE_BIN")

    def tearDown(self):
        os.environ.pop("CONCIERGE_BIN", None) if self.kept is None else os.environ.__setitem__("CONCIERGE_BIN", self.kept)
        self.folder.cleanup()

    def program(self, status, error="False"):
        path = os.path.join(self.folder.name, "concierge-stand-in")
        with open(path, "w", encoding="utf-8") as file:
            file.write(STAND_IN.format(python=sys.executable, status=repr(status), error=error))
        os.chmod(path, 0o755)
        os.environ["CONCIERGE_BIN"] = path
        return bridge.Concierge(self.folder.name)

    def test_the_way_ins_commands_and_the_room_are_read_as_the_program_gives_them(self):
        concierge = self.program(dict(IDENTITY, set_up=True))
        self.assertEqual(concierge.status(), IDENTITY)
        say = {"update_id": 5, "body": "TEST"}
        self.assertEqual(concierge.post(say), "cid-5")
        with self.assertRaisesRegex(bridge.Refused, "over the limit"):
            concierge.post(dict(say, body="TEST refuse"))
        with self.assertRaisesRegex(bridge.Closed, "set up again"):
            concierge.post(dict(say, body="TEST closed"))
        with self.assertRaises(bridge.Trouble) as unsure:
            concierge.post(dict(say, body="TEST crash"))
        self.assertNotIsInstance(unsure.exception, (bridge.Refused, bridge.Closed))
        self.assertEqual(concierge.thread(ROOM, 4), [{"cid": "cid-9", "clock": 5}])

    def test_a_way_in_that_is_not_set_up_or_a_room_that_cannot_be_read_is_said_so(self):
        with self.assertRaisesRegex(bridge.Closed, "not set up"):
            self.program({"set_up": False}).status()
        with self.assertRaisesRegex(bridge.Trouble, "could not be read"):
            self.program(dict(IDENTITY, set_up=True), error="True").thread(ROOM, 0)
        os.environ["CONCIERGE_BIN"] = os.path.join(self.folder.name, "missing")
        with self.assertRaisesRegex(bridge.Trouble, "cannot start"):
            bridge.Concierge(self.folder.name).status()


@unittest.skipUnless(os.environ.get("CONCIERGE_BIN"), "set CONCIERGE_BIN to a concierge-plugin that has the Telegram way in")
class WithTheRealProgram(unittest.TestCase):
    """The bridge against the real `concierge-plugin`, on a store made for this test and thrown away.
    The set-up file is written here by hand, in the form the program keeps it: `coord telegram-setup`
    asks for a terminal and the owner, and is not tried."""

    def setUp(self):
        self.folder = tempfile.TemporaryDirectory()
        self.store = os.path.join(self.folder.name, "store")
        os.makedirs(self.store)
        self.concierge = bridge.Concierge(self.store)
        self.assertEqual(json.loads(self.concierge.run(["coord", "telegram-status"]).stdout), {"set_up": False})
        found = [os.path.join(root) for root, _, _ in os.walk(self.store) if os.path.basename(root) == ".concierge"]
        self.inside = found[0] if found else os.path.join(self.store, ".concierge")
        os.makedirs(self.inside, exist_ok=True)
        self.set_up(1)
        self.telegram = FakeTelegram()
        memory = bridge.Memory(os.path.join(self.folder.name, "state"))
        os.makedirs(memory.folder)
        memory.state = bridge.fresh_state(self.concierge.status())
        memory.save()
        self.bridge = bridge.Bridge(memory, self.telegram, self.concierge, KEY)

    def tearDown(self):
        self.folder.cleanup()

    def set_up(self, generation):
        import hashlib
        now = dict(IDENTITY, generation=generation, key_hash=hashlib.sha256(KEY.encode()).hexdigest()) if generation else None
        with open(os.path.join(self.inside, "telegram-ingress.json"), "w", encoding="utf-8") as file:
            json.dump({"generation": generation or 9, "now": now}, file)

    def test_the_phones_messages_reach_the_real_room_once_and_come_back_marked(self):
        self.assertEqual(self.concierge.status(), IDENTITY)
        self.telegram.updates = [update(5, "TEST from the phone"), update(6, "@codex TEST about it", reply_to_message={"message_id": 105})]
        self.bridge.once(poll=0)
        room = self.concierge.thread(ROOM, 0)
        self.assertEqual([(m["from"], m["to"], m["type"], m["body"], m.get("owner_sent")) for m in room],
                         [("owner", ["*"], "note", "TEST from the phone", "telegram"), ("owner", ["codex"], "reply", "TEST about it", "telegram")])
        self.assertEqual((room[1]["reply_to"], self.bridge.state["offset"], self.telegram.sent), (room[0]["cid"], 7, []))
        # The same update again is the same message, not a second one.
        entry = {"to": ["*"], "type": "note", "body": "TEST from the phone"}
        again = self.concierge.post(dict(entry, room=ROOM, generation=1, bot_id=7001, update_id=5, chat_id=4242, user_id=4242, key=KEY))
        self.assertEqual((again, len(self.concierge.thread(ROOM, 0))), (room[0]["cid"], 2))
        # A wrong key, and a body the room will not take, are told apart from a closed way in.
        with self.assertRaises(bridge.Closed):
            self.concierge.post(dict(entry, room=ROOM, generation=1, bot_id=7001, update_id=7, chat_id=4242, user_id=4242, key="x" * 40))
        with self.assertRaises(bridge.Refused) as refused:
            self.concierge.post(dict(entry, body="", room=ROOM, generation=1, bot_id=7001, update_id=8, chat_id=4242, user_id=4242, key=KEY))
        self.assertNotIsInstance(refused.exception, bridge.Closed)

    def test_set_up_again_or_closed_the_real_program_stops_the_bridge(self):
        self.bridge.once(poll=0)
        self.telegram.updates = [update(5, "TEST after the change")]
        self.set_up(2)
        with self.assertRaisesRegex(bridge.Closed, "set up again"):
            self.bridge.once(poll=0)
        # Even a post that slips past the bridge's own look is refused by the program as closed.
        with self.assertRaises(bridge.Closed):
            self.concierge.post({"to": ["*"], "type": "note", "body": "TEST", "room": ROOM, "generation": 1, "bot_id": 7001,
                                 "update_id": 5, "chat_id": 4242, "user_id": 4242, "key": KEY})
        self.set_up(0)
        with self.assertRaisesRegex(bridge.Closed, "not set up"):
            self.bridge.once(poll=0)
        self.assertEqual((self.concierge.thread(ROOM, 0), self.telegram.sent), ([], []))


if __name__ == "__main__":
    unittest.main()
