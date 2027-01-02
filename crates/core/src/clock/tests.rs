//! The keeper run against a real store in a temporary folder, its real clean-up and, for
//! counting, a real git repository. Only what a store does at a bad moment (a clean-up
//! or another program between two of the keeper's steps) is put in by hand, by [`Between`].

use super::*;
use crate::binding::GcPolicy;
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::process::Command as Program;

/// A store, and something that happens just before its next binds or after its reads.
#[allow(clippy::type_complexity)]
struct Between<'a> {
    mem: &'a MemCli,
    before_bind: Option<Box<dyn Fn(&str, &str) -> Outcome<()> + 'a>>,
    after_read: Option<Box<dyn Fn(&str) -> Outcome<()> + 'a>>,
    after_resolve: Option<Box<dyn Fn(&str) + 'a>>,
}

impl<'a> Between<'a> {
    fn new(mem: &'a MemCli) -> Self {
        Self {
            mem,
            before_bind: None,
            after_read: None,
            after_resolve: None,
        }
    }

    fn keeper(&self) -> Keeper<'_> {
        Keeper {
            store: self,
            max_bytes: MAX_BYTES,
        }
    }
}

impl ClockStore for Between<'_> {
    fn resolve(&self, name: &str) -> Outcome<Option<String>> {
        let found = ClockStore::resolve(self.mem, name);
        if let Some(then) = &self.after_resolve {
            then(name);
        }
        found
    }
    fn read(&self, cid: &str) -> Outcome<Value> {
        let value = self.mem.read(cid)?;
        if let Some(then) = &self.after_read {
            then(cid)?;
        }
        Ok(value)
    }
    fn gone(&self, cid: &str) -> bool {
        self.mem.gone(cid)
    }
    fn write(&self, text: &str) -> Outcome<String> {
        self.mem.write(text)
    }
    fn bind(&self, name: &str, cid: &str, held: Option<&str>) -> Outcome<()> {
        if let Some(first) = &self.before_bind {
            first(name, cid)?;
        }
        ClockStore::bind(self.mem, name, cid, held)
    }
}

struct Desk {
    dir: tempfile::TempDir,
    mem: MemCli,
}

fn text_of(words: &str) -> String {
    words.to_string()
}

fn milestones(states: &[&str]) -> Vec<Value> {
    let each = states.iter().enumerate().map(|(i, state)| {
        let evidence = if *state == "todo" { "" } else { "TEST clock 1" };
        json!({ "n": i + 1, "name": format!("TEST step {}", i + 1), "state": state, "evidence": evidence })
    });
    each.collect()
}

impl Desk {
    /// A store with a measurement as it was once written by hand, seeded.
    fn new() -> Self {
        let desk = Self::unseeded();
        desk.run(Command::Seed {
            by: text_of("claude"),
            words: text_of("TEST Yes build it"),
        })
        .expect("seed");
        desk
    }

    fn unseeded() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let mem = MemCli::new(dir.path());
        let desk = Self { dir, mem };
        let project = |id: &str, status: &str, states: &[&str]| {
            json!({ "id": id, "name": format!("TEST {id}"), "status": status, "note": "",
                    "source": "TEST_PLAN.md", "milestones": milestones(states) })
        };
        let office = ["done", "done", "done", "done", "partial", "todo"];
        let school = [&["done", "done", "partial", "partial"][..], &["todo"; 8]].concat();
        desk.put(
            PROGRESS,
            &json!({ "schema": PROGRESS_SCHEMA, "keeper": "clapp", "measured_at": "2026-12-14T17:29:00Z",
                     "projects": [project("office", "active", &office), project("school", "paused", &school)] }),
        );
        desk
    }

    fn run(&self, command: Command) -> Outcome<String> {
        run(&self.mem, &command)
    }

    /// Bind `name` to `value` whatever it was bound to. Its content id.
    fn put(&self, name: &str, value: &Value) -> String {
        let cid = self.mem.write(&as_text(value)).expect("write");
        CoreBinding::bind(&self.mem, name, &Cid(cid.clone())).expect("bind");
        cid
    }

    fn bound(&self, name: &str) -> Option<String> {
        ClockStore::resolve(&self.mem, name).expect("resolve")
    }

    fn names(&self) -> [Option<String>; 3] {
        [REGISTER, PROGRESS, HEALTH].map(|name| self.bound(name))
    }

    fn value(&self, name: &str) -> Value {
        let cid = self.bound(name).expect("bound");
        self.mem.read(&cid).expect("read")
    }

    fn percents(&self) -> Vec<(String, f64)> {
        let progress = self.value(PROGRESS);
        let projects = progress["projects"].as_array().expect("projects").iter();
        let each = projects.map(|p| {
            (
                text_of(text(p, "id")),
                p["percent"].as_f64().expect("percent"),
            )
        });
        each.collect()
    }

    fn percent_of(&self, project: &str) -> f64 {
        let all = self.percents();
        let found = all.iter().find(|(id, _)| id == project);
        found.expect("the project").1
    }

    fn measured_project(&self, project: &str) -> Value {
        let progress = self.value(PROGRESS);
        let mut projects = progress["projects"].as_array().expect("projects").iter();
        projects
            .find(|p| text(p, "id") == project)
            .expect("the project")
            .clone()
    }

    /// The store's real clean-up, with nothing spared for being new.
    fn clean(&self) -> u64 {
        let policy = GcPolicy {
            keep_checkpoints: None,
            sweep_fresh: true,
        };
        self.mem.gc(&policy).expect("clean-up").removed
    }

    fn remove_block(&self, cid: &str) {
        let blocks = self.mem.store_dir().expect("store").join("blocks");
        std::fs::remove_file(blocks.join(cid)).expect("remove the block");
    }

    /// The state the first keeper left: a register naming each step file by content id,
    /// and the measurement counted from it. The register's id, and the entries.
    fn old_register(&self) -> (String, Vec<Value>) {
        let new = self.value(REGISTER);
        let entries: Vec<Value> = new["projects"]
            .as_array()
            .expect("projects")
            .iter()
            .map(|entry| {
                let cid = self.mem.write(&as_text(&entry["file"])).expect("write");
                json!({ "id": entry["id"], "cid": cid })
            })
            .collect();
        let held = self.put(
            REGISTER,
            &json!({ "schema": OLD_REGISTER_SCHEMA, "generation": 1, "changed_at": "2026-12-14T23:00:00Z",
                     "changed_by": "t", "change": "TEST seeded", "projects": entries }),
        );
        self.run(Command::Measure).expect("measure");
        (held, entries)
    }
}

fn set(project: &str, step: i64, state: &str, evidence: &str) -> Command {
    Command::Set {
        project: text_of(project),
        step,
        state: text_of(state),
        evidence: (!evidence.is_empty()).then(|| text_of(evidence)),
        by: text_of("codex"),
    }
}

fn add_step_to(project: &str, name: &str) -> Command {
    Command::AddStep {
        project: text_of(project),
        name: text_of(name),
        by: text_of("c"),
        words: text_of("TEST add it"),
    }
}

fn add_project(project: &str, steps: &[&str]) -> Command {
    Command::AddProject {
        project: text_of(project),
        name: format!("TEST {project}"),
        plan: None,
        note: None,
        steps: steps.iter().map(ToString::to_string).collect(),
        by: text_of("c"),
        words: text_of("TEST track it"),
    }
}

fn drop_step(project: &str, step: i64) -> Command {
    Command::DropStep {
        project: text_of(project),
        step,
        by: text_of("c"),
        words: text_of("TEST drop"),
    }
}

fn rename(project: &str, step: i64, name: &str) -> Command {
    Command::RenameStep {
        project: text_of(project),
        step,
        name: text_of(name),
        by: text_of("c"),
        words: text_of("TEST rename"),
    }
}

fn note(project: &str, said: &str) -> Command {
    Command::Note {
        project: text_of(project),
        text: text_of(said),
        by: text_of("clapp"),
    }
}

fn recover() -> Command {
    Command::Recover {
        by: text_of("claude"),
        words: text_of("TEST Update the progress bars"),
    }
}

struct Units(
    Option<i64>,
    Option<i64>,
    Option<&'static str>,
    Option<bool>,
    Option<&'static str>,
);

fn units(project: &str, step: i64, with: Units) -> Command {
    let Units(accepted, planned, source, provisional, evidence) = with;
    Command::Units {
        project: text_of(project),
        step,
        accepted,
        planned,
        source: source.map(text_of),
        provisional,
        evidence: evidence.map(text_of),
        by: text_of("ag"),
    }
}

#[track_caller]
fn refused(said: Outcome<String>, why: &str) {
    let error = said.expect_err("refused").to_string();
    assert!(error.contains(why), "{error:?} does not say {why:?}");
}

// ── Recording and counting ──────────────────────────────────────────────────

#[test]
fn seeding_carries_the_numbers_over_and_cannot_be_done_twice() {
    let desk = Desk::new();
    assert_eq!(
        desk.percents(),
        [(text_of("office"), 75.0), (text_of("school"), 25.0)]
    );
    let again = Command::Seed {
        by: text_of("x"),
        words: text_of("TEST"),
    };
    refused(desk.run(again), "already bound");
}

#[test]
fn percent_is_the_offices_sum_with_halves_rounded_up() {
    for (done, partial, total, want) in [
        (1, 0, 8, 13),
        (4, 1, 6, 75),
        (2, 2, 12, 25),
        (1, 0, 3, 33),
        (0, 1, 1, 50),
        (0, 0, 5, 0),
        (5, 0, 5, 100),
        (0, 1, 40, 1),
    ] {
        assert_eq!(
            percent(done, partial, total),
            want,
            "{done} {partial} {total}"
        );
    }
}

#[test]
fn the_exact_average_never_overflows_or_rounds_on_the_way() {
    // (1 + 1 + 2/7 + 9/100) / 12 = 1663 / 8400 = 19.797…%
    let twelve = [&[(1, 1), (1, 1), (2, 7), (9, 100)][..], &[(0, 1); 8]].concat();
    assert_eq!(average_tenths(&twelve), Some(198));
    assert_eq!(average_tenths(&[(1, 2), (1, 20)]), Some(275));
    assert_eq!(average_tenths(&[(1, 10), (1, 3)]), Some(217));
    let primes = [
        999_983, 999_979, 999_961, 999_959, 999_953, 999_931, 999_917,
    ];
    let thirds: Vec<(u64, u64)> = primes.iter().map(|p| (p / 3, *p)).collect();
    assert_eq!(average_tenths(&thirds), Some(333));
    assert_eq!(average_tenths(&[(1_000_000, 1_000_000); 40]), Some(1000));
    assert_eq!(average_tenths(&[(0, 9); 40]), Some(0));
    assert_eq!(
        (average_tenths(&[]), average_tenths(&[(1, 0)])),
        (None, None)
    );
}

#[test]
fn a_step_change_is_published_and_counted() {
    let desk = Desk::new();
    let said = desk
        .run(set("office", 5, "done", "#9 TEST review"))
        .expect("set");
    assert!(said.contains("clock/progress published"), "{said}");
    let office = desk.measured_project("office");
    assert_eq!(
        (&office["percent"], &office["done"], &office["partial"]),
        (&json!(83), &json!(5), &json!(0))
    );
    assert_eq!(office["milestones"][4]["evidence"], "#9 TEST review");
    assert_eq!(desk.value(REGISTER)["generation"], 2);
    assert_eq!(desk.value(HEALTH)["state"], "ok");
}

#[test]
fn done_and_partial_both_need_evidence_and_todo_does_not() {
    let desk = Desk::new();
    for state in ["done", "partial"] {
        refused(desk.run(set("office", 6, state, "")), "needs --evidence");
        refused(desk.run(set("office", 6, state, "  ")), "needs --evidence");
    }
    desk.run(set("office", 5, "todo", "")).expect("todo");
    assert_eq!(desk.percent_of("office"), 67.0);
    refused(
        desk.run(set("office", 5, "finished", "#1")),
        "`todo`, `partial` or `done`",
    );
}

#[test]
fn new_evidence_must_start_with_a_clock_or_a_file_and_seeded_evidence_is_kept() {
    let desk = Desk::new();
    for good in [
        "#175 TEST Codex accepts",
        "#175",
        "docs/TEST_REPORT.md section 2",
        "TEST_PLAN.md",
        "a.b/c-d.md\nx",
    ] {
        desk.run(set("office", 6, "partial", good)).expect(good);
    }
    let long = format!("#9 {}", "e".repeat(MAX_TEXT));
    for bad in [
        "TEST it works",
        "see #175",
        "/etc/TEST.md",
        "../TEST.md",
        "#x1 TEST",
        "#",
        "docs/TEST report",
        "docs//TEST.md",
        "docs/TEST.",
        ".md",
        long.as_str(),
    ] {
        refused(desk.run(set("office", 6, "done", bad)), "--evidence");
    }
    // What was written by hand before this rule ("TEST clock 1") is still there and still counts.
    assert_eq!(
        desk.measured_project("office")["milestones"][0]["evidence"],
        "TEST clock 1"
    );
    desk.run(Command::Measure).expect("measure");
    assert!(check(&desk.mem).expect("check").contains("matches"));
}

#[test]
fn what_does_not_exist_is_refused_and_nothing_changes() {
    let desk = Desk::new();
    let before = desk.names();
    refused(desk.run(set("office", 9, "done", "#1 TEST")), "no step 9");
    refused(desk.run(set("nope", 1, "todo", "")), "no project 'nope'");
    assert_eq!(desk.names(), before);
}

#[test]
fn counting_again_with_nothing_changed_writes_nothing() {
    let desk = Desk::new();
    let (before, at) = (desk.names(), desk.value(PROGRESS)["measured_at"].clone());
    assert!(desk
        .run(Command::Measure)
        .expect("measure")
        .contains("unchanged"));
    assert_eq!(
        (desk.names(), desk.value(PROGRESS)["measured_at"].clone()),
        (before, at)
    );
}

#[test]
fn a_note_is_changed_and_says_who_changed_it_and_counts_nothing() {
    let desk = Desk::new();
    let before = desk.percents();
    let said = desk
        .run(note("school", "  TEST resumed\n on the owner's word "))
        .expect("note");
    assert!(said.contains("the note is changed"));
    assert_eq!(
        desk.measured_project("school")["note"],
        "TEST resumed on the owner's word"
    );
    assert_eq!(
        desk.value(REGISTER)["projects"][1]["file"]["note_changed_by"],
        "clapp"
    );
    assert_eq!(desk.percents(), before);
    let names = desk.names();
    let same = desk
        .run(note("school", "TEST resumed on the owner's word"))
        .expect("same");
    assert!(same.contains("already says that"));
    assert_eq!(desk.names(), names, "the same note again writes nothing");
    assert!(desk
        .run(note("school", ""))
        .expect("none")
        .contains("the note is removed"));
    assert_eq!(desk.measured_project("school")["note"], "");
    let names = desk.names();
    refused(
        desk.run(note("school", &"x".repeat(MAX_TEXT + 1))),
        "longer than",
    );
    refused(desk.run(note("nowhere", "TEST")), "no project");
    assert_eq!(desk.names(), names);
}

#[test]
fn the_owners_changes_keep_the_owners_words() {
    let desk = Desk::new();
    desk.run(Command::Status {
        project: text_of("school"),
        status: text_of("active"),
        by: text_of("clapp"),
        words: text_of("TEST resume school"),
    })
    .expect("status");
    desk.run(add_step_to("office", "TEST seventh"))
        .expect("add");
    desk.run(rename("office", 7, "TEST seven")).expect("rename");
    desk.run(add_project("garden", &["TEST dig", "TEST plant"]))
        .expect("project");
    let far: Vec<f64> = desk.percents().into_iter().map(|(_, far)| far).collect();
    assert_eq!(far, [64.0, 25.0, 0.0]);
    assert_eq!(desk.measured_project("school")["status"], "active");
    let office = desk.value(REGISTER)["projects"][0]["file"].clone();
    let words: Vec<&str> = office["decisions"]
        .as_array()
        .expect("decisions")
        .iter()
        .map(|d| text(d, "words"))
        .collect();
    assert_eq!(words, ["TEST Yes build it", "TEST add it", "TEST rename"]);
    desk.run(drop_step("office", 7)).expect("drop");
    assert_eq!(desk.percent_of("office"), 75.0);
    desk.run(drop_step("garden", 1)).expect("drop");
    refused(desk.run(drop_step("garden", 2)), "at least one step");
}

#[test]
fn the_offices_limits_are_refused_not_passed() {
    let desk = Desk::new();
    for n in 0..MAX_STEPS - 6 {
        desk.run(add_step_to("office", &format!("TEST extra {n}")))
            .expect("add");
    }
    refused(
        desk.run(add_step_to("office", "TEST one more")),
        "at most 40 steps",
    );
    refused(
        desk.run(rename("office", 1, &"x".repeat(MAX_TEXT + 1))),
        "longer than",
    );
    for n in 0..MAX_PROJECTS - 2 {
        desk.run(add_project(&format!("p{n}"), &["TEST a"]))
            .expect("project");
    }
    refused(
        desk.run(add_project("extra", &["TEST a"])),
        "at most 12 projects",
    );
    for bad in ["Bad Id", "-a", "a-", "a--b", ""] {
        refused(desk.run(add_project(bad, &["TEST a"])), "lowercase");
    }
}

#[test]
fn a_bad_step_file_keeps_the_last_good_measurement_and_says_so() {
    let desk = Desk::new();
    let good = desk.bound(PROGRESS);
    let mut register = desk.value(REGISTER);
    register["projects"][0]["file"]["steps"][1]["state"] = json!("finished");
    desk.put(REGISTER, &register);
    refused(desk.run(Command::Measure), "state is 'finished'");
    assert_eq!(desk.bound(PROGRESS), good);
    let health = desk.value(HEALTH);
    assert_eq!(health["state"], "failing");
    assert!(text(&health, "why").contains("finished"));
    let names = desk.names();
    refused(desk.run(Command::Measure), "finished");
    assert_eq!(desk.names(), names, "the same failure is not written again");
    refused(desk.run(set("office", 1, "todo", "")), "step 2");
}

#[test]
fn a_change_whose_count_would_not_fit_changes_nothing() {
    let desk = Desk::new();
    for n in 0..MAX_STEPS - 6 {
        desk.run(add_step_to("office", &format!("TEST extra {n}")))
            .expect("add");
    }
    let names = desk.names();
    let small = Keeper {
        store: &desk.mem,
        max_bytes: as_text(&desk.value(PROGRESS)).len() + 50,
    };
    let long = format!("#7 {}", "e".repeat(100));
    refused(
        small.run(&set("office", 6, "done", &long)),
        "larger than the Office reads",
    );
    assert_eq!(desk.names(), names);
    assert!(check(&desk.mem).expect("check").contains("matches"));
}

#[test]
fn check_and_show_write_nothing() {
    let desk = Desk::new();
    let names = desk.names();
    let said = show(&desk.mem, None).expect("show");
    assert!(said.contains("office: TEST office [active] 75%"), "{said}");
    assert!(!show(&desk.mem, Some("school"))
        .expect("show")
        .contains("office"));
    refused(show(&desk.mem, Some("nope")), "no project");
    check(&desk.mem).expect("check");
    assert_eq!(desk.names(), names);
    assert_eq!(
        desk.clean(),
        1,
        "only the measurement seeded from is not named now"
    );
}

#[test]
fn what_is_kept_is_the_same_text_for_the_same_content() {
    let (a, b) = (
        json!({ "b": [], "a": { "d": 1, "c": "é\n" } }),
        json!({ "a": { "c": "é\n", "d": 1 }, "b": [] }),
    );
    assert_eq!(as_text(&a), as_text(&b));
    assert_eq!(
        as_text(&a),
        "{\n \"a\": {\n  \"c\": \"é\\n\",\n  \"d\": 1\n },\n \"b\": []\n}"
    );
}

// ── Units ───────────────────────────────────────────────────────────────────

#[test]
fn unit_steps_count_exactly_and_an_older_office_is_not_misled() {
    let desk = Desk::new();
    assert_eq!(desk.value(PROGRESS)["schema"], PROGRESS_SCHEMA);
    for step in [1, 2] {
        desk.run(set("school", step, "done", "#100 TEST"))
            .expect("done");
    }
    for step in [3, 4] {
        desk.run(set("school", step, "todo", "")).expect("todo");
    }
    desk.run(units(
        "school",
        4,
        Units(
            Some(2),
            Some(7),
            Some("PLAN.md L1-L5"),
            None,
            Some("#200 TEST"),
        ),
    ))
    .expect("units");
    desk.run(units(
        "school",
        7,
        Units(
            Some(9),
            Some(100),
            Some("PLAN.md G2"),
            Some(true),
            Some("#859 TEST"),
        ),
    ))
    .expect("units");
    let school = desk.measured_project("school");
    assert_eq!(
        (&school["percent_tenths"], &school["percent"]),
        (&json!(198), &json!(19.8))
    );
    assert_eq!(
        (&school["units_accepted"], &school["units_planned"]),
        (&json!(11), &json!(107))
    );
    let (four, seven) = (&school["milestones"][3], &school["milestones"][6]);
    assert_eq!(
        (&four["state"], &four["units_provisional"]),
        (&json!("partial"), &json!(false))
    );
    assert_eq!(
        (&seven["units_source"], &seven["units_provisional"]),
        (&json!("PLAN.md G2"), &json!(true))
    );
    assert_eq!(desk.value(PROGRESS)["schema"], PROGRESS_SCHEMA_UNITS);
    assert!(check(&desk.mem).expect("check").contains("matches"));
    assert!(show(&desk.mem, Some("school"))
        .expect("show")
        .contains("19.8%"));
    // All of them accepted, and final: done by itself.
    desk.run(units(
        "school",
        7,
        Units(Some(100), None, None, Some(false), Some("#900 TEST")),
    ))
    .expect("units");
    let seven = desk.measured_project("school")["milestones"][6].clone();
    assert_eq!(
        (&seven["state"], &seven["units_provisional"]),
        (&json!("done"), &json!(false))
    );
}

#[test]
fn units_are_checked_and_a_unit_step_is_set_only_whole() {
    let desk = Desk::new();
    let names = desk.names();
    for (with, why) in [
        (
            Units(Some(1), None, Some("P.md"), None, Some("#1 T")),
            "--planned",
        ),
        (Units(None, Some(5), None, None, None), "--source"),
        (
            Units(Some(6), Some(5), Some("P.md"), None, Some("#1 T")),
            "0..5",
        ),
        (
            Units(Some(-1), Some(5), Some("P.md"), None, Some("#1 T")),
            "0..5",
        ),
        (
            Units(None, Some(MAX_UNITS + 1), Some("P.md"), None, None),
            "--planned",
        ),
        (
            Units(Some(2), Some(5), Some("P.md"), None, None),
            "--evidence",
        ),
        (Units(None, None, None, None, None), "give at least one"),
    ] {
        refused(desk.run(units("office", 1, with)), why);
    }
    assert_eq!(desk.names(), names);
    desk.run(units(
        "office",
        6,
        Units(Some(0), Some(10), Some("PLAN.md"), None, None),
    ))
    .expect("none yet");
    refused(
        desk.run(set("office", 6, "partial", "#1 TEST")),
        "units --accepted",
    );
    desk.run(set("office", 6, "done", "#2 TEST")).expect("done");
    let six = desk.measured_project("office")["milestones"][5].clone();
    assert_eq!(
        (&six["state"], &six["units_accepted"]),
        (&json!("done"), &json!(10))
    );
}

#[test]
fn seeding_keeps_units_and_a_state_that_does_not_fit_them_is_refused() {
    let desk = Desk::new();
    desk.run(units(
        "office",
        6,
        Units(Some(3), Some(8), Some("PLAN.md"), None, Some("#50 TEST")),
    ))
    .expect("units");
    let fresh = Desk::unseeded();
    fresh.put(PROGRESS, &desk.value(PROGRESS));
    fresh
        .run(Command::Seed {
            by: text_of("ag"),
            words: text_of("TEST reseed"),
        })
        .expect("seed");
    let six = fresh.measured_project("office")["milestones"][5].clone();
    assert_eq!(
        (&six["units_accepted"], &six["units_planned"]),
        (&json!(3), &json!(8))
    );
    let mut bad = desk.value(REGISTER);
    bad["projects"][0]["file"]["steps"][5]["units_accepted"] = json!(0);
    let why = check_register(&bad).expect_err("refused").to_string();
    assert!(why.contains("expected 'todo'"), "{why}");
}

// ── Other programs and the clean-up ─────────────────────────────────────────

fn half_done(keeper: &Keeper<'_>, state: &str) -> Books {
    let mut books = keeper.books().expect("books");
    let step = step_of(books.project("office").expect("office"), 6).expect("step");
    step["state"] = json!(state);
    step["evidence"] = json!("#3 TEST");
    books
}

#[test]
fn a_change_from_outside_during_a_turn_is_refused() {
    let desk = Desk::new();
    let store = Between::new(&desk.mem);
    let keeper = store.keeper();
    let mut books = half_done(&keeper, "done");
    let mut other = desk.value(REGISTER);
    other["generation"] = json!(99);
    desk.put(REGISTER, &other);
    let error = keeper
        .publish_books(&mut books, "x", "TEST")
        .expect_err("refused");
    assert!(matches!(error, Refused::Conflict(_)), "{error}");
    assert_eq!(desk.value(REGISTER)["generation"], 99);
}

#[test]
fn a_stop_between_the_two_binds_is_seen_and_mended_by_measure() {
    let desk = Desk::new();
    let store = Between::new(&desk.mem);
    let keeper = store.keeper();
    keeper
        .publish_books(&mut half_done(&keeper, "done"), "x", "TEST stopped here")
        .expect("bound");
    refused(check(&desk.mem), "register differs");
    assert!(desk
        .run(Command::Measure)
        .expect("measure")
        .contains("published"));
    assert_eq!(desk.percent_of("office"), 92.0);
    assert!(check(&desk.mem).expect("check").contains("generation 2"));
    let good = desk.value(PROGRESS);
    for (part, wrong) in [
        ("schema", json!("clock-progress/0")),
        ("generation", json!(7)),
    ] {
        let mut bound = good.clone();
        bound[part] = wrong;
        desk.put(PROGRESS, &bound);
        refused(check(&desk.mem), &format!("{part} differs"));
    }
}

#[test]
fn a_change_stopped_before_its_bind_leaves_the_earlier_state_whole_through_the_clean_up() {
    let desk = Desk::new();
    let held = desk.bound(REGISTER);
    let mut store = Between::new(&desk.mem);
    store.before_bind = Some(Box::new(|_, _| refuse("TEST stopped before the bind")));
    let keeper = store.keeper();
    let error = keeper
        .publish_books(&mut half_done(&keeper, "done"), "x", "TEST")
        .expect_err("stopped");
    assert!(error.to_string().contains("stopped before the bind"));
    assert_eq!(desk.bound(REGISTER), held);
    assert!(
        desk.clean() > 0,
        "the register that was never bound is removed"
    );
    assert!(check(&desk.mem).expect("check").contains("matches"));
    assert_eq!(desk.percent_of("office"), 75.0);
}

#[test]
fn every_change_survives_the_clean_up() {
    let desk = Desk::new();
    desk.clean();
    desk.run(set("office", 5, "done", "#9 TEST")).expect("set");
    desk.run(add_project("garden", &["TEST dig"]))
        .expect("project");
    assert!(desk.clean() > 0, "earlier registers and counts are removed");
    assert!(check(&desk.mem).expect("check").contains("matches"));
    desk.run(set("garden", 1, "done", "#10 TEST")).expect("set");
    assert_eq!(desk.percent_of("garden"), 100.0);
}

#[test]
fn a_record_swept_before_its_bind_is_written_again_and_only_so_often() {
    for (names, times, works) in [
        (&[REGISTER, PROGRESS][..], 2, true),
        (&[REGISTER], 99, false),
    ] {
        let desk = Desk::new();
        let held = desk.names();
        let tried = RefCell::new(Vec::new());
        let mut store = Between::new(&desk.mem);
        store.before_bind = Some(Box::new(|name, cid| {
            tried.borrow_mut().push(name.to_string());
            let so_far = tried.borrow().iter().filter(|each| *each == name).count();
            if names.contains(&name) && so_far <= times {
                desk.remove_block(cid);
            }
            Ok(())
        }));
        let said = store.keeper().run(&set("office", 5, "done", "#9 TEST"));
        let count = |name: &str| tried.borrow().iter().filter(|each| *each == name).count();
        assert_eq!(count(REGISTER), PUBLISH_TRIES);
        if works {
            said.expect("written again");
            assert_eq!(count(PROGRESS), PUBLISH_TRIES);
            assert_eq!(desk.percent_of("office"), 83.0);
        } else {
            refused(said, "removed the new record 3 times");
            assert_eq!(desk.names(), held);
        }
    }
}

#[test]
fn any_other_refusal_is_not_tried_again() {
    let desk = Desk::new();
    let held = desk.bound(REGISTER);
    let tried = Cell::new(0);
    let mut store = Between::new(&desk.mem);
    store.before_bind = Some(Box::new(|_, _| {
        tried.set(tried.get() + 1);
        refuse("cannot bind: TEST the disk is full")
    }));
    refused(
        store.keeper().run(&set("office", 5, "done", "#9 TEST")),
        "the disk is full",
    );
    assert_eq!((tried.get(), desk.bound(REGISTER)), (1, held));
}

#[test]
fn what_the_store_answers_decides_what_a_refused_bind_means() {
    let conflict = Error::BindConflict {
        name: text_of("clock/x"),
        expected: text_of("a"),
        found: text_of("b"),
    };
    assert!(matches!(
        bind_refusal("clock/x", &Error::RecordMissing(text_of("c"))),
        Refused::Missing(_)
    ));
    assert!(matches!(
        bind_refusal("clock/x", &conflict),
        Refused::Conflict(_)
    ));
    let unsure = Error::Io(format!(
        "bind clock/x: {}the log could not be written",
        mem::names::UNCERTAIN
    ));
    let unsure = bind_refusal("clock/x", &unsure).to_string();
    assert!(
        unsure.contains("cannot say whether clock/x was bound or not")
            && unsure.contains("Run `check`")
    );
    assert!(!unsure.contains("as it was"));
    let other = bind_refusal("clock/x", &Error::NameAuthority(text_of("TEST")));
    assert!(matches!(&other, Refused::Plain(why) if why.contains("bound as it was")));
}

#[test]
fn a_count_or_a_register_published_by_something_else_meanwhile_is_not_overwritten() {
    let desk = Desk::new();
    let store = Between::new(&desk.mem);
    store
        .keeper()
        .publish_books(&mut half_done(&store.keeper(), "done"), "x", "TEST")
        .expect("bound");
    let counted = desk.bound(PROGRESS).expect("bound");
    let other = RefCell::new(None);
    let mut store = Between::new(&desk.mem);
    store.after_read = Some(Box::new(|cid| {
        if cid == counted && other.borrow().is_none() {
            let mut value = desk.mem.read(cid)?;
            value["measured_at"] = json!("TEST from another program");
            *other.borrow_mut() = Some(desk.put(PROGRESS, &value));
        }
        Ok(())
    }));
    let error = store.keeper().measure().expect_err("refused");
    assert!(matches!(error, Refused::Conflict(_)), "{error}");
    assert_eq!(desk.bound(PROGRESS), *other.borrow());

    let desk = Desk::unseeded();
    let other = RefCell::new(None);
    let mut store = Between::new(&desk.mem);
    store.after_resolve = Some(Box::new(|name| {
        if name == REGISTER && other.borrow().is_none() {
            *other.borrow_mut() = Some(desk.put(REGISTER, &json!({ "schema": "TEST other" })));
        }
    }));
    let seed = Command::Seed {
        by: text_of("c"),
        words: text_of("TEST"),
    };
    refused(store.keeper().run(&seed), "changed by something else");
    assert_eq!(desk.bound(REGISTER), *other.borrow());
}

#[test]
fn keepers_running_at_once_lose_no_change() {
    let desk = Desk::new();
    desk.run(add_project(
        "eighth",
        &["a", "b", "c", "d", "e", "f", "g", "h"],
    ))
    .expect("project");
    std::thread::scope(|scope| {
        for step in 1..=8 {
            let folder = desk.dir.path();
            scope.spawn(move || {
                // A handle of its own, as another program has.
                let mem = MemCli::new(folder);
                run(&mem, &set("eighth", step, "partial", "#1 TEST")).expect("set");
            });
        }
    });
    assert_eq!(desk.percent_of("eighth"), 50.0);
    assert_eq!(desk.value(REGISTER)["generation"], 10);
    assert!(check(&desk.mem).expect("check").contains("matches"));
}

// ── Old registers ───────────────────────────────────────────────────────────

#[test]
fn an_old_register_whose_files_are_there_is_read_and_becomes_a_new_one() {
    let desk = Desk::new();
    desk.old_register();
    assert!(show(&desk.mem, None).expect("show").contains("75%"));
    desk.run(set("office", 5, "done", "#9 TEST")).expect("set");
    let register = desk.value(REGISTER);
    assert_eq!(
        (&register["schema"], &register["generation"]),
        (&json!(REGISTER_SCHEMA), &json!(2))
    );
    desk.clean();
    assert_eq!(desk.percent_of("office"), 83.0);
    assert!(check(&desk.mem).expect("check").contains("matches"));
    refused(desk.run(recover()), "nothing to recover");
}

#[test]
fn files_the_clean_up_removed_stop_every_command_until_they_are_rebuilt() {
    let desk = Desk::new();
    let (held, entries) = desk.old_register();
    let counted = desk.bound(PROGRESS);
    desk.clean();
    refused(show(&desk.mem, None), "see `recover`");
    refused(check(&desk.mem), "see `recover`");
    refused(
        desk.run(set("office", 5, "done", "#9 TEST")),
        "see `recover`",
    );
    assert_eq!(desk.bound(REGISTER), Some(held));
    assert_eq!(desk.percent_of("office"), 75.0, "the last count stays");

    let said = desk.run(recover()).expect("recover");
    assert!(
        said.contains("2 rebuilt from the measurement (office, school), 0 carried over"),
        "{said}"
    );
    let register = desk.value(REGISTER);
    assert_eq!(register["generation"], 2);
    let office = &register["projects"][0]["file"];
    assert_eq!(
        (office["rebuilt_from"].as_str(), &office["lost_file"]),
        (counted.as_deref(), &entries[0]["cid"])
    );
    assert_eq!(
        office["decisions"][0]["words"],
        "TEST Update the progress bars"
    );
    assert!(text(&office["decisions"][0], "change").contains("were lost with the file"));
    assert!(text(&office["steps"][0], "changed_by").contains("rebuilt"));
    desk.clean();
    assert_eq!(desk.percent_of("office"), 75.0);
}

#[test]
fn recover_rebuilds_only_what_the_store_says_it_removed() {
    let desk = Desk::new();
    let (held, entries) = desk.old_register();
    let office = text(&entries[0], "cid").to_string();
    // Missing with no receipt: the store has not said why, so nothing is rebuilt.
    let kept = desk.mem.read(&office).expect("read");
    desk.remove_block(&office);
    refused(
        desk.run(recover()),
        "was not removed by the store's cleanup",
    );
    assert_eq!(
        desk.mem.write(&as_text(&kept)).expect("write"),
        office,
        "the same content, the same id"
    );
    // There, but the store does not answer once: the same.
    let failed = Cell::new(false);
    let mut store = Between::new(&desk.mem);
    store.after_read = Some(Box::new(|cid| {
        if cid == office && !failed.replace(true) {
            return refuse("TEST the store did not answer");
        }
        Ok(())
    }));
    refused(store.keeper().run(&recover()), "Nothing was rebuilt");
    assert_eq!(desk.bound(REGISTER), Some(held));
    assert!(show(&desk.mem, None).expect("show").contains("75%"));
}

#[test]
fn recover_refuses_a_measurement_that_was_not_counted_from_this_register() {
    let desk = Desk::new();
    let (held, _) = desk.old_register();
    let good = desk.value(PROGRESS);
    desk.clean();
    for (part, wrong) in [
        ("register", json!("bafyother")),
        ("generation", json!(7)),
        ("schema", json!("clock-progress/0")),
    ] {
        let mut bound = good.clone();
        bound[part] = wrong;
        desk.put(PROGRESS, &bound);
        refused(
            desk.run(recover()),
            "was not counted from the register bound now",
        );
        assert_eq!(desk.bound(REGISTER), Some(held.clone()));
    }
    let mut without = good;
    without["projects"]
        .as_array_mut()
        .expect("projects")
        .truncate(1);
    desk.put(PROGRESS, &without);
    refused(desk.run(recover()), "does not hold school");
    assert_eq!(desk.bound(REGISTER), Some(held));
}

// ── Counting from the project itself ────────────────────────────────────────

const PLAN: &str =
    "# TEST plan\n\n## Phases and gates\n\nWords first.\n\n| Phase | Work |\n| --- | --- |\n\
| 1. Prototype | x |\n| 2. Format | y |\n\nAfter.\n";
const PLAN_MORE: &str = "# TEST plan\n\n## Phases and gates\n\n| Phase | Work |\n| --- | --- |\n\
| 1. Prototype | x |\n| 2. Format | y |\n| 3. Grade 6 | z |\n";

/// A seeded store beside a real git repository, and the rules that count one from the other.
struct Project {
    desk: Desk,
    folder: tempfile::TempDir,
}

impl Project {
    fn new() -> Self {
        let project = Self {
            desk: Desk::new(),
            folder: tempfile::tempdir().expect("tempdir"),
        };
        std::fs::create_dir(project.repo()).expect("repo");
        project.git(&["init", "-q", "-b", "dev"]);
        for n in 1..=4 {
            project.lesson(&format!("grade-2/math/m1-l0{n}"), 1, 1);
        }
        project.lesson("grade-2/math/m1-l01", 2, 2);
        project.write("docs/PLAN.md", PLAN);
        project.commit("TEST start");
        project.rules(&json!({}));
        project
    }

    fn repo(&self) -> PathBuf {
        self.folder.path().join("repo")
    }

    fn rules_file(&self) -> PathBuf {
        self.folder.path().join("rules.json")
    }

    fn git(&self, args: &[&str]) {
        let who = [
            "user.name=TEST",
            "user.email=test@example.invalid",
            "commit.gpgsign=false",
            "core.autocrlf=false",
        ];
        let mut git = Program::new("git");
        git.arg("-C").arg(self.repo());
        for each in who {
            git.args(["-c", each]);
        }
        let done = git.args(args).output().expect("git");
        assert!(
            done.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&done.stderr)
        );
    }

    fn write(&self, path: &str, words: &str) {
        let path = self.repo().join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("folders");
        std::fs::write(path, words).expect("write");
    }

    fn lesson(&self, lesson: &str, version: u32, format: u32) {
        let said = json!({ "format": format, "lessonId": lesson }).to_string();
        self.write(
            &format!("content/lessons/{lesson}/v{version}/lesson.json"),
            &said,
        );
    }

    fn commit(&self, words: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", words]);
    }

    fn rules(&self, changed: &Value) {
        let mut rules = json!({
            "schema": "clock-rules/1", "project": "office", "words": "TEST count it from the project",
            "repo": self.repo(), "accepted_ref": "dev", "format": 2,
            "plan": { "file": "docs/PLAN.md", "heading": "Phases and gates", "counted": ["1", "2"] },
            "steps": { "5": { "name": "TEST math", "count": "lessons", "format": 2, "grade": "grade-2", "subject": "math" } },
        });
        for (key, value) in changed.as_object().into_iter().flatten() {
            rules[key] = value.clone();
        }
        std::fs::write(self.rules_file(), rules.to_string()).expect("rules");
    }

    fn sync(&self) -> Outcome<String> {
        sync(&self.desk.mem, &self.rules_file(), false)
    }

    fn office(&self) -> Value {
        self.desk.measured_project("office")
    }

    fn tenths(&self) -> u64 {
        self.office()["percent_tenths"].as_u64().expect("tenths")
    }

    fn units(&self, step: i64) -> (i64, i64) {
        let office = self.office();
        let mut steps = office["milestones"].as_array().expect("steps").iter();
        units_of(steps.find(|s| number_of(s) == step).expect("step")).expect("units")
    }
}

#[test]
fn a_merged_lesson_raises_the_count_and_one_taken_out_lowers_it() {
    let project = Project::new();
    project.sync().expect("sync");
    assert_eq!(project.units(5), (1, 4));
    let first = project.tenths();
    project.lesson("grade-2/math/m1-l02", 2, 2);
    project.commit("TEST second story");
    project.sync().expect("sync");
    assert_eq!(project.units(5), (2, 4));
    assert!(project.tenths() > first);
    assert!(text(&project.office(), "note").contains("up from"));
    project.git(&["revert", "--no-edit", "HEAD"]);
    project.sync().expect("sync");
    assert_eq!((project.units(5), project.tenths()), ((1, 4), first));
    assert!(text(&project.office(), "note").contains("down from"));
}

#[test]
fn more_lessons_to_do_lower_the_percent() {
    let project = Project::new();
    project.sync().expect("sync");
    let before = project.tenths();
    for n in 5..=8 {
        project.lesson(&format!("grade-2/math/m1-l0{n}"), 1, 1);
    }
    project.commit("TEST the project grew");
    project.sync().expect("sync");
    assert_eq!(project.units(5), (1, 8));
    assert!(project.tenths() < before);
}

#[test]
fn a_new_plan_phase_becomes_a_step_and_goes_when_the_plan_drops_it() {
    let project = Project::new();
    project.sync().expect("sync");
    let before = project.office();
    project.write("docs/PLAN.md", PLAN_MORE);
    project.sync().expect("sync");
    let grown = project.office();
    let last = grown["milestones"]
        .as_array()
        .expect("steps")
        .last()
        .expect("a step")
        .clone();
    assert_eq!(
        (text(&last, "name"), text(&last, "state")),
        ("Plan phase 3: Grade 6", "todo")
    );
    assert_eq!((&before["total"], &grown["total"]), (&json!(6), &json!(7)));
    assert!(grown["percent_tenths"].as_u64() < before["percent_tenths"].as_u64());
    // A plan whose table cannot be found removes nothing, and that is said.
    project.write("docs/PLAN.md", "# TEST plan with no table\n");
    assert!(project.sync().expect("sync").contains("could not be read"));
    assert_eq!(project.office()["total"], 7);
    project.write("docs/PLAN.md", PLAN);
    project.sync().expect("sync");
    assert_eq!(
        (
            &project.office()["total"],
            &project.office()["percent_tenths"]
        ),
        (&before["total"], &before["percent_tenths"])
    );
}

#[test]
fn parts_count_when_merged_and_an_empty_or_replaced_branch_does_not() {
    let project = Project::new();
    let part =
        json!({ "name": "TEST parts", "count": "branches", "prefix": "part-", "ignore": ["*-ag"] });
    project.rules(&json!({ "steps": { "5": part } }));
    for name in ["part-a", "part-b", "part-b-v2", "part-c-ag"] {
        project.git(&["checkout", "-q", "-b", name, "dev"]);
        project.write(&format!("{name}.txt"), name);
        project.commit(name);
    }
    project.git(&["branch", "part-new", "dev"]); // made, and nothing on it yet
    project.git(&["checkout", "-q", "dev"]);
    project.git(&["merge", "-q", "--no-ff", "-m", "TEST merge a", "part-a"]);
    project.sync().expect("sync");
    assert_eq!(project.units(5), (1, 3)); // a is in; b-v2 and new are not
    project.git(&["merge", "-q", "--no-ff", "-m", "TEST merge b", "part-b-v2"]);
    project.sync().expect("sync");
    assert_eq!(project.units(5), (2, 3));
}

#[test]
fn lessons_on_another_branch_and_grades_not_yet_written_are_work_to_do() {
    let project = Project::new();
    project.git(&["checkout", "-q", "-b", "more"]);
    project.lesson("grade-1/math/m1-l01", 1, 1);
    project.commit("TEST grade 1");
    project.git(&["checkout", "-q", "dev"]);
    let all = json!({ "name": "TEST all", "count": "lessons", "format": 2, "expected": { "grade-3": 10 } });
    project.rules(&json!({ "lesson_refs": ["more"], "steps": { "5": all } }));
    project.sync().expect("sync");
    assert_eq!(project.units(5), (1, 15));
    assert_eq!(project.office()["milestones"][4]["units_provisional"], true);
    project.lesson("grade-3/math/m1-l01", 1, 1);
    project.commit("TEST one of them written");
    project.sync().expect("sync");
    assert_eq!(
        project.units(5),
        (1, 15),
        "one of the ten that were expected"
    );
}

#[test]
fn a_preview_changes_nothing_and_a_counted_step_is_not_set_by_hand() {
    let project = Project::new();
    let names = project.desk.names();
    let said = sync(&project.desk.mem, &project.rules_file(), true).expect("preview");
    assert!(
        said.contains("Nothing was changed") && said.contains("TEST math [1/4] (counted)"),
        "{said}"
    );
    assert_eq!(project.desk.names(), names);
    project.sync().expect("sync");
    refused(
        project.desk.run(set("office", 5, "done", "#1 TEST")),
        "not set by hand",
    );
    refused(
        project.desk.run(units(
            "office",
            5,
            Units(Some(4), None, None, None, Some("#1")),
        )),
        "not set by hand",
    );
    project
        .desk
        .run(set("office", 6, "done", "#1 TEST"))
        .expect("by hand");
    project.sync().expect("sync");
    assert_eq!(project.office()["milestones"][5]["state"], "done");
}

#[test]
fn an_unchanged_project_writes_nothing_even_when_the_commit_moved() {
    let project = Project::new();
    project.sync().expect("sync");
    let names = project.desk.names();
    project.write("README.md", "TEST unrelated");
    project.commit("TEST unrelated");
    project.sync().expect("sync");
    assert_eq!(project.desk.names(), names);
}

#[test]
fn a_project_that_cannot_be_read_keeps_the_last_count_and_says_why() {
    let project = Project::new();
    project.sync().expect("sync");
    let kept = project.desk.bound(PROGRESS);
    let gone = project.folder.path().join("gone");
    for (changed, why) in [
        (
            json!({ "repo": gone }),
            "cannot read the project's repository",
        ),
        (json!({ "accepted_ref": "nowhere" }), "cannot find nowhere"),
        (json!({ "lesson_refs": ["nowhere"] }), "cannot find nowhere"),
        (
            json!({ "steps": { "99": { "name": "TEST", "count": "lessons", "format": 2 } } }),
            "no step 99",
        ),
        (
            json!({ "steps": { "5": { "name": "TEST", "count": "guesses" } } }),
            "cannot read the rules",
        ),
    ] {
        project.rules(&changed);
        refused(project.sync(), why);
        let health = project.desk.value(HEALTH);
        assert!(
            text(&health, "why").contains(why),
            "{why} is kept for the Office"
        );
        assert_eq!(project.desk.bound(PROGRESS), kept, "{why}");
    }
    project.rules(&json!({ "repo": gone }));
    refused(project.sync(), "cannot read");
    assert_eq!(project.desk.value(HEALTH)["state"], "failing");
    project.rules(&json!({}));
    project.sync().expect("sync");
    assert_eq!(project.desk.value(HEALTH)["state"], "ok");
}
