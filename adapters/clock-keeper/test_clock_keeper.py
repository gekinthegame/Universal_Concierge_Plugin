"""Checks for clock_keeper.py.

Most use a stand-in store held in memory. The last class runs the real concierge-plugin
(CONCIERGE_BIN) on a throwaway store in a temporary folder that is removed afterwards;
it is skipped when CONCIERGE_BIN is not set.

    python3 -m unittest test_clock_keeper -v
"""

import contextlib
import hashlib
import io
import json
import os
import subprocess
import sys
import tempfile
import time
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import clock_keeper as ck  # noqa: E402


class FakeStore:
    """Blobs by a made-up content id, and names bound to them."""

    def __init__(self):
        self.blobs, self.names, self.binds, self.tombstones = {}, {}, [], set()

    def __enter__(self):
        return self

    def __exit__(self, *_):
        return False

    def resolve(self, name):
        return self.names.get(name)

    def read(self, cid):
        if cid not in self.blobs:
            raise ck.Refused(f"cannot read {cid}")
        return json.loads(self.blobs[cid])

    def gone(self, cid):
        return cid in self.tombstones

    def write(self, value):
        text = json.dumps(value, sort_keys=True)
        cid = "bafy" + hashlib.sha256(text.encode()).hexdigest()[:40]
        self.blobs[cid] = text
        return cid

    def bind(self, name, cid, expect):
        """As the store's strict bind: the record must be there, the name as expected."""
        if cid not in self.blobs:
            raise ck.Missing(f"cannot bind {name}: record-missing: {cid}")
        if self.names.get(name) != (None if expect == "absent" else expect):
            raise ck.Conflict(f"{name} was changed by something else while this ran; nothing was published. Run it again.")
        self.names[name] = cid
        self.binds.append(name)

    def put(self, name, value):
        """Test set-up: bind `name` to `value` whatever it was bound to."""
        cid = self.write(value)
        self.names[name] = cid
        self.binds.append(name)
        return cid

    publish = ck.Store.publish

    def clean(self):
        """The store's cleanup as the real one treats these records: a record is kept only
        while a name is bound to it. A content id written inside another record's JSON keeps
        nothing (the keeper's records carry no links). How many were removed."""
        gone = [cid for cid in self.blobs if cid not in self.names.values()]
        for cid in gone:
            del self.blobs[cid]
        self.tombstones.update(gone)  # the real cleanup leaves a tombstone for each
        return len(gone)


def steps(states):
    return [{"n": n + 1, "name": f"TEST step {n + 1}", "state": state, "evidence": "" if state == "todo" else "TEST clock 1"}
            for n, state in enumerate(states)]


def by_hand(projects):
    """A measurement as the keeper once wrote it by hand (clock-progress/1)."""
    return {"schema": "clock-progress/1", "keeper": "clapp", "measured_at": "2026-12-14T17:29:00Z", "projects": [
        {"id": project, "name": "TEST " + project, "status": status, "note": "", "source": "TEST_PLAN.md", "milestones": steps(states)}
        for project, status, states in projects]}


class Tool:
    """A seeded stand-in store, and the tool run against it."""

    def setUp(self):
        self.store = FakeStore()
        self.store.put(ck.PROGRESS, by_hand([
            ("office", "active", ["done"] * 4 + ["partial", "todo"]),
            ("school", "paused", ["done"] * 2 + ["partial"] * 2 + ["todo"] * 8)]))
        self.run_tool("seed", "--by", "claude", "--words", "TEST Yes build it")

    def run_tool(self, *argv, fails=False):
        """Run one command against the stand-in store; what it printed."""
        said, errors = io.StringIO(), io.StringIO()
        original = ck.Store
        ck.Store = lambda folder=None: self.store
        try:
            with tempfile.TemporaryDirectory() as state, contextlib.redirect_stdout(said), contextlib.redirect_stderr(errors):
                os.environ["CLOCK_KEEPER_STATE"] = state
                status = ck.main(list(argv))
        finally:
            ck.Store = original
            os.environ.pop("CLOCK_KEEPER_STATE", None)
        self.assertEqual(status, 1 if fails else 0, said.getvalue() + errors.getvalue())
        return errors.getvalue() if fails else said.getvalue()

    def progress(self):
        return self.store.read(self.store.names[ck.PROGRESS])

    def percents(self):
        return {project["id"]: project["percent"] for project in self.progress()["projects"]}


class Keeper(Tool, unittest.TestCase):
    def test_seeding_carries_the_numbers_over_and_cannot_be_done_twice(self):
        self.assertEqual(self.percents(), {"office": 75, "school": 25})
        self.assertIn("already bound", self.run_tool("seed", "--by", "x", "--words", "TEST", fails=True))

    def test_percent_is_the_offices_sum_with_halves_rounded_up(self):
        for done, partial, total, want in [(1, 0, 8, 13), (4, 1, 6, 75), (2, 2, 12, 25), (1, 0, 3, 33), (0, 1, 1, 50), (0, 0, 5, 0), (5, 0, 5, 100), (0, 1, 40, 1)]:
            self.assertEqual(ck.percent(done, partial, total), want, (done, partial, total))

    def test_a_step_change_is_published_and_counted(self):
        said = self.run_tool("set", "office", "5", "done", "--by", "codex", "--evidence", "#9 TEST review")
        self.assertIn("published", said)
        office = self.progress()["projects"][0]
        self.assertEqual((office["percent"], office["done"], office["partial"]), (83, 5, 0))
        self.assertEqual(office["milestones"][4]["evidence"], "#9 TEST review")
        self.assertEqual(self.store.read(self.store.names[ck.REGISTER])["generation"], 2)

    def test_done_and_partial_both_need_evidence_and_todo_does_not(self):
        for state in ("done", "partial"):
            self.assertIn("needs --evidence", self.run_tool("set", "office", "6", state, "--by", "codex", fails=True))
            self.assertIn("needs --evidence", self.run_tool("set", "office", "6", state, "--by", "codex", "--evidence", "  ", fails=True))
        self.run_tool("set", "office", "5", "todo", "--by", "codex")
        self.assertEqual(self.percents()["office"], 67)

    def test_new_evidence_must_start_with_a_clock_or_a_file_and_seeded_evidence_is_kept(self):
        for good in ("#175 TEST Codex accepts", "#175", "docs/TEST_REPORT.md section 2", "TEST_PLAN.md"):
            self.run_tool("set", "office", "6", "partial", "--by", "codex", "--evidence", good)
        for bad in ("TEST it works", "see #175", "/etc/TEST.md", "../TEST.md", "#x1 TEST", "docs/TEST report", "#9 " + "e" * ck.MAX_TEXT):
            self.assertIn("--evidence", self.run_tool("set", "office", "6", "done", "--by", "codex", "--evidence", bad, fails=True), bad)
        # What the keeper wrote by hand before this rule ("TEST clock 1") is still there and still counts.
        self.assertEqual(self.progress()["projects"][0]["milestones"][0]["evidence"], "TEST clock 1")
        self.run_tool("measure")
        self.assertIn("matches", self.run_tool("check"))

    def test_what_does_not_exist_is_refused_and_nothing_changes(self):
        before = dict(self.store.names)
        self.assertIn("no step 9", self.run_tool("set", "office", "9", "done", "--by", "x", "--evidence", "#1 TEST", fails=True))
        self.assertIn("no project", self.run_tool("set", "nope", "1", "todo", "--by", "x", fails=True))
        self.assertEqual(self.store.names, before)

    def test_counting_again_with_nothing_changed_writes_nothing(self):
        binds, measured_at = len(self.store.binds), self.progress()["measured_at"]
        self.assertIn("unchanged", self.run_tool("measure"))
        self.assertEqual((len(self.store.binds), self.progress()["measured_at"]), (binds, measured_at))

    def test_a_note_is_changed_and_says_who_changed_it_and_counts_nothing(self):
        before = self.percents()
        self.assertIn("the note is changed", self.run_tool("note", "school", "--text", "  TEST resumed\n on the owner's word ", "--by", "clapp"))
        self.assertEqual(self.progress()["projects"][1]["note"], "TEST resumed on the owner's word")
        school = self.store.read(self.store.names[ck.REGISTER])["projects"][1]["file"]
        self.assertEqual((school["note"], school["note_changed_by"]), ("TEST resumed on the owner's word", "clapp"))
        self.assertEqual(self.percents(), before)
        binds = len(self.store.binds)
        self.assertIn("already says that", self.run_tool("note", "school", "--text", "TEST resumed on the owner's word", "--by", "clapp"))
        self.assertEqual(len(self.store.binds), binds, "the same note again writes nothing")
        self.assertIn("the note is removed", self.run_tool("note", "school", "--text", "", "--by", "clapp"))
        self.assertEqual(self.progress()["projects"][1]["note"], "")

    def test_a_note_too_long_or_for_no_project_changes_nothing(self):
        before = dict(self.store.names)
        self.assertIn("longer than", self.run_tool("note", "school", "--text", "x" * (ck.MAX_TEXT + 1), "--by", "clapp", fails=True))
        self.run_tool("note", "nowhere", "--text", "TEST", "--by", "clapp", fails=True)
        self.assertEqual(self.store.names, before)

    def test_the_owners_changes_keep_the_owners_words(self):
        self.run_tool("status", "school", "active", "--by", "clapp", "--words", "TEST resume school")
        self.run_tool("add-step", "office", "--name", "TEST seventh", "--by", "claude", "--words", "TEST add it")
        self.run_tool("rename-step", "office", "7", "--name", "TEST seven", "--by", "claude", "--words", "TEST rename")
        self.run_tool("add-project", "garden", "--name", "TEST Garden", "--by", "claude", "--words", "TEST track it", "--step", "TEST dig", "--step", "TEST plant")
        self.assertEqual(self.percents(), {"office": 64, "school": 25, "garden": 0})
        self.assertEqual(self.progress()["projects"][1]["status"], "active")
        register = self.store.read(self.store.names[ck.REGISTER])
        office = register["projects"][0]["file"]
        self.assertEqual([d["words"] for d in office["decisions"]], ["TEST Yes build it", "TEST add it", "TEST rename"])
        self.run_tool("drop-step", "office", "7", "--by", "claude", "--words", "TEST drop")
        self.assertEqual(self.percents()["office"], 75)
        self.run_tool("drop-step", "garden", "1", "--by", "c", "--words", "TEST")
        self.assertIn("at least one step", self.run_tool("drop-step", "garden", "2", "--by", "c", "--words", "TEST", fails=True))

    def test_the_offices_limits_are_refused_not_passed(self):
        for n in range(ck.MAX_STEPS - 6):
            self.run_tool("add-step", "office", "--name", f"TEST extra {n}", "--by", "c", "--words", "TEST")
        self.assertIn(f"at most {ck.MAX_STEPS} steps", self.run_tool("add-step", "office", "--name", "TEST one more", "--by", "c", "--words", "TEST", fails=True))
        self.assertIn("longer than", self.run_tool("rename-step", "office", "1", "--name", "x" * (ck.MAX_TEXT + 1), "--by", "c", "--words", "TEST", fails=True))
        for n in range(ck.MAX_PROJECTS - 2):
            self.run_tool("add-project", f"p{n}", "--name", f"TEST {n}", "--by", "c", "--words", "TEST", "--step", "TEST a")
        self.assertIn(f"at most {ck.MAX_PROJECTS} projects", self.run_tool("add-project", "extra", "--name", "TEST", "--by", "c", "--words", "TEST", "--step", "TEST a", fails=True))
        self.assertIn("lowercase", self.run_tool("add-project", "Bad Id", "--name", "TEST", "--by", "c", "--words", "TEST", fails=True))

    def test_a_bad_step_file_keeps_the_last_good_measurement_and_says_so(self):
        good = self.store.names[ck.PROGRESS]
        register = self.store.read(self.store.names[ck.REGISTER])
        register["projects"][0]["file"]["steps"][1]["state"] = "finished"
        self.store.put(ck.REGISTER, register)
        self.assertIn("state is 'finished'", self.run_tool("measure", fails=True))
        self.assertEqual(self.store.names[ck.PROGRESS], good)
        health = self.store.read(self.store.names[ck.HEALTH])
        self.assertEqual(health["state"], "failing")
        self.assertIn("finished", health["why"])
        binds = len(self.store.binds)
        self.run_tool("measure", fails=True)
        self.assertEqual(len(self.store.binds), binds, "the same failure is not written again")
        self.assertIn("step 2", self.run_tool("set", "office", "1", "todo", "--by", "x", fails=True))

    def test_a_change_from_outside_during_a_turn_is_refused(self):
        books = ck.Books(self.store)
        ck.step_of(books.project("office"), 6).update({"state": "done", "evidence": "TEST"})
        other = self.store.read(self.store.names[ck.REGISTER])
        other["generation"] = 99
        self.store.put(ck.REGISTER, other)
        with self.assertRaisesRegex(ck.Refused, "changed by something else"):
            books.publish({"office"}, "x", "TEST")
        self.assertEqual(self.store.read(self.store.names[ck.REGISTER])["generation"], 99)

    def test_a_stop_between_the_two_binds_is_seen_and_mended_by_measure(self):
        books = ck.Books(self.store)
        ck.step_of(books.project("office"), 6).update({"state": "done", "evidence": "TEST"})
        books.publish({"office"}, "x", "TEST stopped here")      # the register is bound, the count is not
        self.assertIn("is not what", self.run_tool("check", fails=True))
        self.assertIn("published", self.run_tool("measure"))
        self.assertEqual(self.percents()["office"], 92)
        self.assertIn("matches", self.run_tool("check"))

    def test_check_sees_a_newer_register_even_when_the_figures_are_the_same(self):
        books = ck.Books(self.store)
        books.publish(set(), "x", "TEST a new generation, nothing visible changed")
        said = self.run_tool("check", fails=True)
        self.assertIn("register differs", said)
        self.run_tool("measure")
        self.assertIn("generation 2", self.run_tool("check"))
        for part, wrong in (("schema", "clock-progress/0"), ("generation", 7)):
            bound = self.progress()
            good = self.store.names[ck.PROGRESS]
            bound[part] = wrong
            self.store.put(ck.PROGRESS, bound)
            self.assertIn(part + " differs", self.run_tool("check", fails=True))
            self.store.names[ck.PROGRESS] = good

    def test_a_change_whose_count_would_not_fit_changes_nothing(self):
        for n in range(ck.MAX_STEPS - 6):
            self.run_tool("add-step", "office", "--name", f"TEST extra {n}", "--by", "c", "--words", "TEST")
        names = dict(self.store.names)
        original, ck.MAX_BYTES = ck.MAX_BYTES, len(ck.as_text(self.progress()).encode()) + 50
        try:
            said = self.run_tool("set", "office", "6", "done", "--by", "codex", "--evidence", "#7 " + "e" * 100, fails=True)
        finally:
            ck.MAX_BYTES = original
        self.assertIn("larger than the Office reads", said)
        self.assertEqual({k: v for k, v in self.store.names.items() if k != ck.HEALTH}, {k: v for k, v in names.items() if k != ck.HEALTH})
        self.assertIn("matches", self.run_tool("check"))

    def test_check_and_show_write_nothing(self):
        binds, blobs = len(self.store.binds), len(self.store.blobs)
        self.assertIn("office: TEST office [active] 75%", self.run_tool("show"))
        self.run_tool("check")
        self.assertEqual((len(self.store.binds), len(self.store.blobs)), (binds, blobs))


class Cleanup(Tool, unittest.TestCase):
    """CK253-R1: the store's cleanup removed the step files an old register only named."""

    def old_register(self):
        """Put the store in the state the first keeper left: a clock-projects/1 register
        naming each step file by content id, and the measurement counted from it."""
        new = self.store.read(self.store.names[ck.REGISTER])
        entries = [{"id": e["id"], "cid": self.store.write(e["file"])} for e in new["projects"]]
        old = {"schema": ck.OLD_REGISTER_SCHEMA, "generation": 1, "changed_at": "2026-12-14T23:00:00Z",
               "changed_by": "t", "change": "TEST seeded", "projects": entries}
        self.store.put(ck.REGISTER, old)
        self.run_tool("measure")
        return self.store.names[ck.REGISTER], entries

    def test_seed_and_every_later_change_survive_cleanup(self):
        self.assertGreaterEqual(self.store.clean(), 0)          # right after seed
        self.assertIn("office: TEST office [active] 75%", self.run_tool("show"))
        self.run_tool("set", "office", "5", "done", "--by", "codex", "--evidence", "#9 TEST")
        self.run_tool("add-project", "garden", "--name", "TEST Garden", "--by", "c", "--words", "TEST", "--step", "TEST dig")
        self.run_tool("status", "school", "active", "--by", "c", "--words", "TEST resume")
        self.assertGreater(self.store.clean(), 0, "earlier registers and counts are removed")
        self.assertEqual(sorted(self.store.blobs), sorted(set(self.store.names.values())))
        self.assertIn("matches", self.run_tool("check"))
        self.assertEqual(self.percents(), {"office": 83, "school": 25, "garden": 0})
        self.run_tool("set", "garden", "1", "done", "--by", "codex", "--evidence", "#10 TEST")
        self.assertEqual(self.percents()["garden"], 100)

    def test_a_change_stopped_before_its_bind_leaves_the_earlier_state_whole_through_cleanup(self):
        books = ck.Books(self.store)
        ck.step_of(books.project("office"), 6).update({"state": "done", "evidence": "#3 TEST"})
        bind, held = self.store.bind, self.store.names[ck.REGISTER]

        def stopped(name, cid, expect):
            raise ck.Refused("TEST stopped before the bind")
        self.store.bind = stopped
        try:
            with self.assertRaisesRegex(ck.Refused, "stopped before the bind"):
                books.publish({"office"}, "x", "TEST")
        finally:
            self.store.bind = bind
        self.assertEqual(self.store.names[ck.REGISTER], held)
        self.store.clean()                                       # removes the register that was never bound
        self.assertIn("matches", self.run_tool("check"))
        self.assertEqual(self.percents()["office"], 75)

    def test_an_old_register_whose_files_are_still_there_is_read_and_becomes_a_new_one_at_the_next_change(self):
        self.old_register()
        self.assertIn("office: TEST office [active] 75%", self.run_tool("show"))
        self.assertIn("matches", self.run_tool("check"))
        self.run_tool("set", "office", "5", "done", "--by", "codex", "--evidence", "#9 TEST")
        register = self.store.read(self.store.names[ck.REGISTER])
        self.assertEqual((register["schema"], register["generation"]), (ck.REGISTER_SCHEMA, 2))
        self.store.clean()
        self.assertEqual(self.percents()["office"], 83)
        self.assertIn("matches", self.run_tool("check"))

    def test_cleanup_of_an_old_register_stops_every_command_and_names_recover(self):
        held, entries = self.old_register()
        self.store.clean()
        self.assertFalse([e for e in entries if e["cid"] in self.store.blobs], "the step files were only named")
        for command in (("show",), ("check",), ("set", "office", "5", "done", "--by", "c", "--evidence", "#9 TEST")):
            self.assertIn("see `recover`", self.run_tool(*command, fails=True), command)
        self.assertEqual(self.store.names[ck.REGISTER], held)
        self.assertEqual(self.percents(), {"office": 75, "school": 25}, "the last count stays")

    def test_recover_rebuilds_what_was_removed_and_says_so_in_the_file(self):
        held, entries = self.old_register()
        counted = self.store.names[ck.PROGRESS]
        self.store.clean()
        said = self.run_tool("recover", "--by", "claude", "--words", "TEST Update the progress bars")
        self.assertIn("2 rebuilt from the measurement (office, school), 0 carried over", said)
        register = self.store.read(self.store.names[ck.REGISTER])
        self.assertEqual((register["schema"], register["generation"]), (ck.REGISTER_SCHEMA, 2))
        self.assertEqual([e["id"] for e in register["projects"]], ["office", "school"])
        office = register["projects"][0]["file"]
        self.assertEqual((office["rebuilt_from"], office["lost_file"]), (counted, entries[0]["cid"]))
        self.assertEqual([d["words"] for d in office["decisions"]], ["TEST Update the progress bars"])
        self.assertIn("were lost with the file", office["decisions"][0]["change"])
        self.assertTrue(all("rebuilt" in step["changed_by"] for step in office["steps"]))
        self.assertEqual(self.percents(), {"office": 75, "school": 25})
        self.assertIn("generation 2", self.run_tool("check"))
        self.store.clean()
        self.run_tool("set", "office", "5", "done", "--by", "codex", "--evidence", "#9 TEST")
        self.assertEqual(self.percents()["office"], 83)
        self.assertIn("nothing to recover", self.run_tool("recover", "--by", "c", "--words", "TEST", fails=True))

    def test_recover_carries_over_a_file_that_is_still_there_as_it_is(self):
        _held, entries = self.old_register()
        kept = self.store.read(entries[1]["cid"])
        del self.store.blobs[entries[0]["cid"]]
        self.store.tombstones.add(entries[0]["cid"])
        self.assertIn("1 rebuilt from the measurement (office), 1 carried over", self.run_tool("recover", "--by", "c", "--words", "TEST"))
        register = self.store.read(self.store.names[ck.REGISTER])
        self.assertEqual(register["projects"][1]["file"], kept)
        self.assertNotIn("rebuilt_from", register["projects"][1]["file"])

    def test_recover_rebuilds_only_what_the_store_says_was_removed(self):  # CK264-R1
        held, entries = self.old_register()
        names, read = dict(self.store.names), self.store.read
        office = entries[0]["cid"]
        before = self.run_tool("show")

        failed = False

        def failing_once(cid):
            nonlocal failed
            if cid == office and not failed:
                failed = True
                raise ck.Refused(f"cannot read {cid}: TEST the store did not answer")
            return read(cid)
        # A read that fails for a file that is still there: nothing is rebuilt or changed.
        self.store.read = failing_once
        try:
            said = self.run_tool("recover", "--by", "c", "--words", "TEST", fails=True)
        finally:
            self.store.read = read
        self.assertIn("was not removed by the store's cleanup", said)
        self.assertIn("Nothing was rebuilt", said)
        # A file that is there but is not a good step file: the same.
        good = self.store.blobs[office]
        self.store.blobs[office] = json.dumps(dict(json.loads(good), status="finished"))
        self.assertIn("Nothing was rebuilt", self.run_tool("recover", "--by", "c", "--words", "TEST", fails=True))
        self.store.blobs[office] = good
        # A file that is missing with no tombstone (the store has not said why): the same.
        del self.store.blobs[office]
        self.assertIn("Nothing was rebuilt", self.run_tool("recover", "--by", "c", "--words", "TEST", fails=True))
        self.store.blobs[office] = good
        self.assertEqual({k: v for k, v in self.store.names.items() if k != ck.HEALTH}, {k: v for k, v in names.items() if k != ck.HEALTH})
        self.assertEqual(self.store.names[ck.REGISTER], held)
        self.assertEqual(self.run_tool("show"), before)

    def test_only_a_tombstone_for_that_very_id_means_removed(self):  # CK264-R1
        cid, other = "bafy" + "a" * 40, "bafy" + "b" * 40
        store = ck.Store.__new__(ck.Store)
        answers = {
            (f"[tombstone]\n{cid} was pruned\n  died:   2026-12-15T00:08:38Z (1)\n  reason: orphan", False): True,
            (f"[tombstone]\n{other} was pruned\n  reason: orphan", False): False,
            (f"[tombstone]\n{cid} was pruned\n", True): False,
            ("[blob]\n{}", False): False,
            (f"something about [tombstone]\n{cid} was pruned\n", False): False,
            ("TEST the store did not answer", True): False,
        }
        for answer, want in answers.items():
            store.call = lambda tool, answer=answer, **_: answer
            self.assertEqual(store.gone(cid), want, answer)

    def test_recover_refuses_a_measurement_that_was_not_counted_from_this_register(self):
        held, _entries = self.old_register()
        good = self.store.names[ck.PROGRESS]
        self.store.clean()
        for part, wrong in (("register", "bafy" + "0" * 40), ("generation", 7), ("schema", "clock-progress/0")):
            self.store.put(ck.PROGRESS, dict(self.store.read(good), **{part: wrong}))
            self.assertIn("was not counted from the register bound now", self.run_tool("recover", "--by", "c", "--words", "TEST", fails=True), part)
            self.assertEqual(self.store.names[ck.REGISTER], held)
        without = self.store.read(good)
        without["projects"] = without["projects"][:1]
        self.store.put(ck.PROGRESS, without)
        self.assertIn("does not hold school", self.run_tool("recover", "--by", "c", "--words", "TEST", fails=True))
        self.assertEqual(self.store.names[ck.REGISTER], held)
        del self.store.names[ck.PROGRESS]
        self.assertIn("nothing is bound to clock/progress", self.run_tool("recover", "--by", "c", "--words", "TEST", fails=True))


class Publication(Tool, unittest.TestCase):
    """CK264-R2: each of the three names is bound strictly, with a bounded retry."""

    def swept(self, names, times):
        """Make the store's clean-up remove the record just written, before its bind, the
        first `times` times one of `names` is bound. The binds tried, in order."""
        bind, tried = self.store.bind, []

        def bind_after_a_sweep(name, cid, expect):
            tried.append(name)
            if name in names and tried.count(name) <= times:
                del self.store.blobs[cid]
            return bind(name, cid, expect)
        self.store.bind = bind_after_a_sweep
        return tried

    def test_a_record_swept_before_its_bind_is_written_again_for_every_one_of_the_three_names(self):
        tried = self.swept({ck.REGISTER, ck.PROGRESS}, 2)
        self.run_tool("set", "office", "5", "done", "--by", "codex", "--evidence", "#9 TEST")
        self.assertEqual(tried, [ck.REGISTER] * 3 + [ck.PROGRESS] * 3)
        self.assertEqual(self.percents()["office"], 83)
        self.assertTrue(all(cid in self.store.blobs for cid in self.store.names.values()), "every name is on a record that is there")
        # The health record too: a failing count is said under clock/health.
        self.store.put(ck.REGISTER, {"schema": "not a register"})
        tried[:] = []
        self.swept({ck.HEALTH}, 1)
        self.run_tool("measure", fails=True)
        health = self.store.names[ck.HEALTH]
        self.assertIn(health, self.store.blobs)
        self.assertEqual(self.store.read(health)["state"], "failing")

    def test_a_record_swept_every_time_stops_with_the_name_as_it_was(self):
        held, counted = self.store.names[ck.REGISTER], self.store.names[ck.PROGRESS]
        tried = self.swept({ck.REGISTER}, 99)
        said = self.run_tool("set", "office", "5", "done", "--by", "codex", "--evidence", "#9 TEST", fails=True)
        self.assertIn(f"removed the new record {ck.PUBLISH_TRIES} times", said)
        self.assertEqual(tried.count(ck.REGISTER), ck.PUBLISH_TRIES)
        self.assertEqual((self.store.names[ck.REGISTER], self.store.names[ck.PROGRESS]), (held, counted))

    def test_what_the_store_answers_decides_what_a_refused_bind_means(self):
        missing = ck.refusal("clock/x", "record-missing: bafy is not in the store, so the name was not changed")
        conflict = ck.refusal("clock/x", "bind-conflict: clock/x is bound to bafyA, not bafyB")
        unsure = ck.refusal("clock/x", "bind clock/x: names-log-uncertain: the names log could not be written")
        other = ck.refusal("clock/x", "name-authority: this store's names are kept by the SQLite index; nothing was changed")
        self.assertIs(type(missing), ck.Missing)
        self.assertIs(type(conflict), ck.Conflict)
        for plain in (unsure, other):
            self.assertIs(type(plain), ck.Refused)      # neither is tried again
        self.assertIn("cannot say whether clock/x was bound or not", str(unsure))
        self.assertIn("Run `check`", str(unsure))
        self.assertNotIn("as it was", str(unsure))
        self.assertIn("bound as it was", str(other))

    def test_only_a_missing_record_is_tried_again(self):
        held, bind, tried = self.store.names[ck.REGISTER], self.store.bind, []

        def refusing(name, cid, expect):
            tried.append(name)
            raise ck.Refused("cannot bind: TEST the disk is full")
        self.store.bind = refusing
        try:
            said = self.run_tool("set", "office", "5", "done", "--by", "codex", "--evidence", "#9 TEST", fails=True)
        finally:
            self.store.bind = bind
        self.assertIn("TEST the disk is full", said)
        self.assertEqual(tried.count(ck.REGISTER), 1)
        self.assertEqual(self.store.names[ck.REGISTER], held)

    def test_a_count_changed_by_something_else_between_the_read_and_the_bind_is_not_overwritten(self):
        books = ck.Books(self.store)
        ck.step_of(books.project("office"), 6).update({"state": "done", "evidence": "#3 TEST"})
        books.publish({"office"}, "x", "TEST")
        read = self.store.read

        def read_then_someone_else_publishes(cid):
            value = read(cid)
            if cid == self.store.names.get(ck.PROGRESS) and not hasattr(self, "other"):
                self.other = self.store.put(ck.PROGRESS, dict(value, measured_at="TEST from another program"))
            return value
        self.store.read = read_then_someone_else_publishes
        try:
            with self.assertRaisesRegex(ck.Conflict, "changed by something else"):
                ck.measure(self.store)
        finally:
            self.store.read = read
        self.assertEqual(self.store.names[ck.PROGRESS], self.other)

    def test_seed_refuses_a_register_bound_by_something_else_meanwhile(self):
        del self.store.names[ck.REGISTER]
        resolve = self.store.resolve
        seen = []

        def resolve_then_someone_else_seeds(name):
            found = resolve(name)
            if name == ck.REGISTER and not seen:
                seen.append(self.store.put(ck.REGISTER, {"schema": "TEST other"}))
            return found
        self.store.resolve = resolve_then_someone_else_seeds
        try:
            said = self.run_tool("seed", "--by", "c", "--words", "TEST", fails=True)
        finally:
            self.store.resolve = resolve
        self.assertIn("changed by something else", said)
        self.assertEqual(self.store.names[ck.REGISTER], seen[0])

    def test_a_store_program_without_the_strict_bind_is_refused_before_anything_is_bound(self):
        store = ck.Store.__new__(ck.Store)
        store.program, store.strict, called = "concierge-plugin", False, []
        store.call = lambda tool, **arguments: called.append(tool) or ("TEST", False)
        with self.assertRaisesRegex(ck.Refused, "has no strict bind"):
            store.bind("clock/projects", "bafy" + "a" * 40, "absent")
        self.assertEqual(called, [])
        store.strict = True
        answers = {"record-missing: x is not in the store": ck.Missing, "bind-conflict: n is a, not b": ck.Conflict,
                   "core binding I/O error: TEST": ck.Refused}
        for answer, kind in answers.items():
            store.call = lambda tool, answer=answer, **arguments: (answer, True)
            with self.assertRaises(kind) as raised:
                store.bind("clock/projects", "bafy" + "a" * 40, "absent")
            self.assertIs(type(raised.exception), kind, answer)
        store.call = lambda tool, **arguments: called.append(arguments) or ("bound", False)
        store.bind("clock/projects", "bafy" + "a" * 40, "bafy" + "b" * 40)
        self.assertEqual(called, [{"name": "clock/projects", "cid": "bafy" + "a" * 40, "expect": "bafy" + "b" * 40}])


class WhichStore(unittest.TestCase):
    """The lock is for the store the program will really use, wherever the tool is started from."""

    def setUp(self):
        self.kept = {name: os.environ.get(name) for name in ("CONCIERGE_WORKDIR", "HOME", "CLOCK_KEEPER_STATE")}
        self.here = os.getcwd()
        self.folders = [tempfile.TemporaryDirectory() for _ in range(4)]
        self.home, self.one, self.two, self.state = (os.path.realpath(folder.name) for folder in self.folders)
        os.environ["CLOCK_KEEPER_STATE"] = self.state

    def tearDown(self):
        os.chdir(self.here)
        for name, value in self.kept.items():
            os.environ.pop(name, None) if value is None else os.environ.__setitem__(name, value)
        for folder in self.folders:
            folder.cleanup()

    def from_folder(self, folder):
        os.chdir(folder)
        return ck.store_folder(), ck.lock_path(ck.store_folder())

    def test_with_no_override_every_folder_means_the_home_store_and_one_lock(self):
        os.environ.pop("CONCIERGE_WORKDIR", None)
        os.environ["HOME"] = self.home
        first, second = self.from_folder(self.one), self.from_folder(self.two)
        self.assertEqual(first, second)
        self.assertEqual(first[0], self.home)

    def test_the_override_wins_and_without_a_home_the_current_folder_is_used(self):
        os.environ["HOME"] = self.home
        os.environ["CONCIERGE_WORKDIR"] = self.one
        self.assertEqual(self.from_folder(self.two)[0], self.one)
        self.assertNotEqual(ck.lock_path(self.one), ck.lock_path(self.home))
        os.environ.pop("CONCIERGE_WORKDIR")
        os.environ.pop("HOME")
        self.assertEqual(self.from_folder(self.two)[0], self.two)

    def test_the_store_program_is_told_the_same_folder_the_lock_is_for(self):
        os.environ.pop("CONCIERGE_WORKDIR", None)
        os.environ["HOME"] = self.home
        program = os.path.join(self.one, "store.py")
        with open(program, "w", encoding="utf-8") as file:
            file.write("#!" + sys.executable + "\nimport json, os, sys\nsys.stdin.readline()\n"
                       "print(json.dumps({'jsonrpc': '2.0', 'id': 1, 'result': {'folder': os.environ.get('CONCIERGE_WORKDIR')}}), flush=True)\n"
                       "sys.stdin.readline()\nsys.stdin.read()\n")
        os.chmod(program, 0o755)
        os.environ["CONCIERGE_BIN"] = program
        try:
            os.chdir(self.two)
            told = []
            original = ck.Store.request
            ck.Store.request = lambda store, method, params: told.append(original(store, method, params)) or told[-1]
            try:
                with ck.turn(ck.store_folder()), ck.Store(ck.store_folder()):
                    pass
            finally:
                ck.Store.request = original
            self.assertEqual(told[0]["folder"], self.home)
            self.assertEqual(os.listdir(self.state), [os.path.basename(ck.lock_path(self.home))])
        finally:
            os.environ.pop("CONCIERGE_BIN")


class SilentStore(unittest.TestCase):
    """A store program that stops answering is not waited on for ever, and is not left running."""

    def stand_in(self, body):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        path = os.path.join(folder.name, "store.py")
        with open(path, "w", encoding="utf-8") as file:
            file.write("#!" + sys.executable + "\nimport os, sys, time\nopen(sys.argv[0] + '.pid', 'w').write(str(os.getpid()))\n" + body)
        os.chmod(path, 0o755)
        return path

    def run_against(self, program):
        os.environ["CONCIERGE_BIN"], seconds, stop = program, ck.ANSWER_SECONDS, ck.STOP_SECONDS
        ck.ANSWER_SECONDS, ck.STOP_SECONDS = 1, 1
        try:
            started = time.monotonic()
            with self.assertRaises(ck.Refused) as refused:
                with ck.Store() as store:
                    store.resolve("clock/projects")
            return str(refused.exception), time.monotonic() - started
        finally:
            ck.ANSWER_SECONDS, ck.STOP_SECONDS = seconds, stop
            os.environ.pop("CONCIERGE_BIN")

    def gone(self, program):
        with open(program + ".pid", encoding="utf-8") as file:
            pid = int(file.read())
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return True
        return False

    def test_no_answer_to_the_first_request_is_refused_and_the_program_is_stopped(self):
        program = self.stand_in("time.sleep(600)\n")
        said, took = self.run_against(program)
        self.assertIn("did not answer within 1 seconds", said)
        self.assertLess(took, 6)
        self.assertTrue(self.gone(program))

    def test_silence_after_a_first_answer_is_refused_even_when_the_program_ignores_being_asked_to_stop(self):
        program = self.stand_in(
            "import signal\nsignal.signal(signal.SIGTERM, signal.SIG_IGN)\nsys.stdin.readline()\n"
            "print('{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}', flush=True)\ntime.sleep(600)\n")
        said, took = self.run_against(program)
        self.assertIn("did not answer within 1 seconds", said)
        self.assertLess(took, 8)
        self.assertTrue(self.gone(program))

    def test_a_program_that_never_reads_is_refused_at_the_deadline_while_being_written_to(self):
        program = self.stand_in("time.sleep(600)\n")
        os.environ["CONCIERGE_BIN"], seconds, stop = program, ck.ANSWER_SECONDS, ck.STOP_SECONDS
        ck.ANSWER_SECONDS, ck.STOP_SECONDS = 1, 1
        try:
            store = ck.Store()
            store.child = subprocess.Popen([program], stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0)
            os.set_blocking(store.child.stdin.fileno(), False)
            started = time.monotonic()
            with self.assertRaisesRegex(ck.Refused, "did not take a request within 1 seconds"):
                store.request("tools/call", {"text": "x" * 4_000_000})      # far more than a pipe holds
            self.assertLess(time.monotonic() - started, 4)
            store.stop()
            self.assertTrue(self.gone(program))
        finally:
            ck.ANSWER_SECONDS, ck.STOP_SECONDS = seconds, stop
            os.environ.pop("CONCIERGE_BIN")

    def test_a_write_taken_in_small_pieces_is_sent_whole_and_no_progress_ends_at_the_deadline(self):
        program = self.stand_in("import json\nfor line in sys.stdin:\n    asked = json.loads(line)\n"
                                "    if 'id' in asked: print(json.dumps({'jsonrpc': '2.0', 'id': asked['id'], 'result': {'got': len(line)}}), flush=True)\n")
        os.environ["CONCIERGE_BIN"] = program
        real, pieces = os.write, []
        try:
            with ck.Store() as store:
                def five(pipe, data):
                    pieces.append(len(data[:5]))
                    return real(pipe, data[:5])
                os.write = five
                got = store.request("tools/call", {"text": "TEST " * 40})
                os.write = real
                sent = len(json.dumps({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"text": "TEST " * 40}})) + 1
                self.assertEqual((got["got"], sum(pieces)), (sent, sent))
                self.assertGreater(len(pieces), 40)
                seconds, ck.ANSWER_SECONDS = ck.ANSWER_SECONDS, 1

                def none(_pipe, _data):
                    raise BlockingIOError()
                os.write = none
                try:
                    started = time.monotonic()
                    with self.assertRaisesRegex(ck.Refused, "did not take a request"):
                        store.request("tools/call", {})
                    self.assertLess(time.monotonic() - started, 3)
                finally:
                    os.write, ck.ANSWER_SECONDS = real, seconds
        finally:
            os.write = real
            os.environ.pop("CONCIERGE_BIN")

    def test_a_program_that_ends_or_writes_rubbish_is_refused(self):
        self.assertIn("stopped answering", self.run_against(self.stand_in("sys.exit(0)\n"))[0])
        self.assertIn("unreadable", self.run_against(self.stand_in("print('TEST not json', flush=True)\ntime.sleep(600)\n"))[0])
        self.assertIn("cannot start", self.run_against("/nonexistent/TEST-concierge")[0])


@unittest.skipUnless(os.environ.get("CONCIERGE_BIN"), "set CONCIERGE_BIN to run against the real program")
class RealProgram(unittest.TestCase):
    def test_copies_running_at_once_lose_no_change(self):
        tool = os.path.join(os.path.dirname(os.path.abspath(__file__)), "clock_keeper.py")
        with tempfile.TemporaryDirectory() as folder:
            env = dict(os.environ, CONCIERGE_WORKDIR=os.path.join(folder, "store"), CLOCK_KEEPER_STATE=os.path.join(folder, "state"))
            os.mkdir(env["CONCIERGE_WORKDIR"])
            subprocess.run([env["CONCIERGE_BIN"], "init"], env=env, check=True, capture_output=True)
            os.environ.update({k: env[k] for k in ("CONCIERGE_WORKDIR", "CLOCK_KEEPER_STATE")})
            try:
                with ck.Store() as store:
                    store.publish(ck.PROGRESS, by_hand([("eighth", "active", ["todo"] * 8)]), None)
            finally:
                for key in ("CONCIERGE_WORKDIR", "CLOCK_KEEPER_STATE"):
                    os.environ.pop(key)
            # With no override the store is the home folder's, whatever folder a copy is started from.
            home = dict(env, HOME=env["CONCIERGE_WORKDIR"])
            del home["CONCIERGE_WORKDIR"]
            starts = [os.path.join(folder, name) for name in ("a", "b", "c")]
            for start in starts:
                os.mkdir(start)
            run = lambda *argv: subprocess.run([sys.executable, tool, *argv], env=env, capture_output=True, text=True)
            self.assertEqual(run("seed", "--by", "t", "--words", "TEST").returncode, 0)
            self.assertEqual(run("set", "eighth", "1", "done", "--by", "t", "--evidence", "#1 TEST").returncode, 0)
            going = [subprocess.Popen([sys.executable, tool, "set", "eighth", str(n), "partial", "--by", f"t{n}", "--evidence", "#1 TEST"], env=home,
                                      cwd=starts[n % 3], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) for n in range(2, 8)]
            self.assertEqual([child.wait() for child in going], [0] * 6)
            shown = run("show").stdout
            self.assertIn("50% (1 done, 6 partly, of 8)", shown)
            self.assertIn("generation 8", shown)
            self.assertEqual(run("check").returncode, 0)
            self.assertEqual(len(os.listdir(env["CLOCK_KEEPER_STATE"])), 1, "one store, one lock")


class FractionalUnits(Tool, unittest.TestCase):
    """Step fractions (units accepted / units planned) and overall one-decimal percent."""

    def test_fractional_steps_compute_exact_one_decimal_and_half_up_rounding(self):
        # Set up 12 steps like a real project: step 1 done, step 2 done, step 4 partial (2/7 parts), step 7 9/100 provisional
        self.run_tool("set", "school", "1", "done", "--by", "clapp", "--evidence", "#100 TEST done")
        self.run_tool("set", "school", "2", "done", "--by", "clapp", "--evidence", "#101 TEST done")
        self.run_tool("set", "school", "3", "todo", "--by", "clapp")
        self.run_tool("set", "school", "4", "todo", "--by", "clapp")
        # Step 4 (parts): 2/7 accepted; Step 7 (G2 math): 9/100 provisional
        self.run_tool("units", "school", "4", "--planned", "7", "--accepted", "2",
                      "--source", "PLAN.md L1-L5", "--evidence", "#200 TEST L2 accepted", "--by", "ag")
        self.run_tool("units", "school", "7", "--planned", "100", "--accepted", "9", "--provisional",
                      "--source", "PLAN.md G2 Math (provisional)", "--evidence", "#859 TEST 9 accepted", "--by", "ag")
        school = self.progress()["projects"][1]
        # Exact: (1 + 1 + 2/7 + 9/100) / 12 = (2 + 200/700 + 63/700) / 12 = 1663 / 8400 = 19.7976...% -> 19.8%
        self.assertEqual(school["percent_tenths"], 198)
        self.assertEqual(school["percent"], 19.8)
        self.assertEqual((school["units_accepted"], school["units_planned"]), (11, 107))
        self.assertEqual(school["milestones"][3]["units_accepted"], 2)
        self.assertEqual(school["milestones"][3]["units_planned"], 7)
        self.assertFalse(school["milestones"][3]["units_provisional"])
        self.assertTrue(school["milestones"][6]["units_provisional"])
        self.assertEqual(school["milestones"][6]["units_source"], "PLAN.md G2 Math (provisional)")
        # Unit-bearing records publish clock-progress/2 so un-updated Office windows refuse them cleanly (#870, CKU-R2).
        self.assertEqual(self.progress()["schema"], ck.PROGRESS_SCHEMA_UNITS)
        self.assertEqual(school["milestones"][3]["state"], "partial")
        self.assertEqual(school["milestones"][6]["state"], "partial")
        self.assertIn("matches", self.run_tool("check"))
        self.assertIn("19.8%", self.run_tool("show", "school"))

    def test_cku_r1_large_prime_denominators_and_cku_r2_old_reader_guard(self):
        # Non-unit register continues publishing legacy clock-progress/1 for un-updated readers.
        self.assertEqual(self.progress()["schema"], ck.PROGRESS_SCHEMA)
        old_reader_accepts = lambda doc: doc.get("schema") == "clock-progress/1"
        self.assertTrue(old_reader_accepts(self.progress()))

        # CKU-R1 exact reproduction: 7 large prime denominators, accepted = floor(planned / 3) -> 33.3% (333 tenths).
        primes = [999983, 999979, 999961, 999959, 999953, 999931, 999917]
        self.run_tool("add-project", "p7", "--name", "TEST Primes", "--by", "owner", "--words", "TEST add",
                      *[x for i in range(1, 8) for x in ("--step", f"TEST s{i}")])
        for i, p in enumerate(primes, 1):
            self.run_tool("units", "p7", str(i), "--planned", str(p), "--accepted", str(p // 3),
                          "--source", "PLAN.md", "--evidence", "#1025 TEST prime", "--by", "ag")
        doc = self.progress()
        self.assertEqual(doc["schema"], ck.PROGRESS_SCHEMA_UNITS)
        self.assertFalse(old_reader_accepts(doc))
        p7 = [p for p in doc["projects"] if p["id"] == "p7"][0]
        self.assertEqual((p7["percent"], p7["percent_tenths"]), (33.3, 333))

        # CKU-R2 real 1/10 + 1/3 -> 21.7% case: transitions to clock-progress/2 and is rejected by old reader.
        self.run_tool("add-project", "t2", "--name", "TEST Two", "--by", "owner", "--words", "TEST add",
                      "--step", "TEST s1", "--step", "TEST s2")
        self.run_tool("units", "t2", "1", "--planned", "10", "--accepted", "1",
                      "--source", "PLAN.md", "--evidence", "#1026 TEST a", "--by", "ag")
        self.run_tool("units", "t2", "2", "--planned", "3", "--accepted", "1",
                      "--source", "PLAN.md", "--evidence", "#1026 TEST b", "--by", "ag")
        doc2 = self.progress()
        self.assertEqual(doc2["schema"], ck.PROGRESS_SCHEMA_UNITS)
        self.assertFalse(old_reader_accepts(doc2))
        t2 = [p for p in doc2["projects"] if p["id"] == "t2"][0]
        self.assertEqual((t2["percent"], t2["percent_tenths"]), (21.7, 217))

    def test_unit_boundaries_half_up_and_final_flag(self):
        # 2 steps: 1/2 + 0/20 -> 0.5 / 2 = 25.0%; 11/20 -> (10+11)/40 = 21/40 = 52.5% -> 525 tenths
        self.run_tool("add-project", "u", "--name", "TEST Units", "--by", "owner", "--words", "TEST add",
                      "--step", "TEST part a", "--step", "TEST part b")
        self.run_tool("units", "u", "1", "--planned", "2", "--accepted", "1",
                      "--source", "TEST_PLAN.md", "--evidence", "#10 TEST a1", "--by", "ag")
        self.run_tool("units", "u", "2", "--planned", "20", "--accepted", "1", "--provisional",
                      "--source", "TEST_PLAN.md prov", "--evidence", "#11 TEST b1", "--by", "ag")
        # Exact: (1/2 + 1/20) / 2 = 11/40 = 27.5% -> 275 tenths
        proj = [p for p in self.progress()["projects"] if p["id"] == "u"][0]
        self.assertEqual((proj["percent"], proj["percent_tenths"]), (27.5, 275))
        # Promote step 2 to final and fill all planned -> state becomes done automatically
        self.run_tool("units", "u", "2", "--accepted", "20", "--final", "--evidence", "#12 TEST done", "--by", "ag")
        proj = [p for p in self.progress()["projects"] if p["id"] == "u"][0]
        self.assertEqual((proj["percent"], proj["percent_tenths"]), (75.0, 750))
        self.assertEqual(proj["milestones"][1]["state"], "done")
        self.assertFalse(proj["milestones"][1]["units_provisional"])

    def test_unit_validation_and_set_guards(self):
        before = dict(self.store.names)
        # Missing --planned / --source / invalid ranges / missing evidence
        self.assertIn("--planned", self.run_tool("units", "office", "1", "--accepted", "1", "--source", "P.md", "--evidence", "#1 T", "--by", "ag", fails=True))
        self.assertIn("--source", self.run_tool("units", "office", "1", "--planned", "5", "--by", "ag", fails=True))
        self.assertIn("0..5", self.run_tool("units", "office", "1", "--planned", "5", "--accepted", "6", "--source", "P.md", "--evidence", "#1 T", "--by", "ag", fails=True))
        self.assertIn("--evidence", self.run_tool("units", "office", "1", "--planned", "5", "--accepted", "2", "--source", "P.md", "--by", "ag", fails=True))
        self.assertIn("give at least one", self.run_tool("units", "office", "1", "--by", "ag", fails=True))
        self.assertEqual(self.store.names, before)
        # Setting 0 accepted needs no evidence and keeps step as todo; `set ... partial` is then refused
        self.run_tool("units", "office", "6", "--planned", "10", "--accepted", "0", "--source", "PLAN.md", "--by", "ag")
        self.assertIn("units --accepted", self.run_tool("set", "office", "6", "partial", "--by", "ag", "--evidence", "#1 TEST", fails=True))
        # `set ... done` syncs accepted to planned
        self.run_tool("set", "office", "6", "done", "--by", "ag", "--evidence", "#2 TEST")
        step6 = self.progress()["projects"][0]["milestones"][5]
        self.assertEqual((step6["state"], step6["units_accepted"], step6["units_planned"]), ("done", 10, 10))
        # Note still changes zero counts
        before_pct = self.progress()["projects"][0]["percent"]
        self.run_tool("note", "office", "--text", "TEST units unchanged", "--by", "clapp")
        self.assertEqual(self.progress()["projects"][0]["percent"], before_pct)

    def test_seed_preserves_units_and_check_steps_rejects_mismatched_state(self):
        self.run_tool("units", "office", "6", "--planned", "8", "--accepted", "3",
                      "--source", "PLAN.md", "--evidence", "#50 TEST", "--by", "ag")
        # Re-seed a fresh store from the published progress record: unit fields survive!
        fresh = FakeStore()
        fresh.put(ck.PROGRESS, self.progress())
        real_store = self.store
        self.store = fresh
        try:
            self.run_tool("seed", "--by", "ag", "--words", "TEST reseed")
            self.assertIn("matches", self.run_tool("check"))
            step6 = self.progress()["projects"][0]["milestones"][5]
            self.assertEqual((step6["units_accepted"], step6["units_planned"]), (3, 8))
        finally:
            self.store = real_store
        # Corrupted register where accepted=0 but state='partial' is refused
        bad = self.store.read(self.store.names[ck.REGISTER])
        bad["projects"][0]["file"]["steps"][5]["units_accepted"] = 0
        with self.assertRaisesRegex(ck.Refused, "expected 'todo'"):
            ck.check_register(bad)


if __name__ == "__main__":
    unittest.main()
