//! Counting from the project itself.
//!
//! A rules file (`clock-rules/1`) says which steps are counted from the project's own git
//! repository, and how. Those steps are never set by hand: they go up when work is merged,
//! and down when the plan grows, a lesson is added or merged work is taken back out.
//!
//! The repository is only ever read, through the `git` program.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as Program, Stdio};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};

use super::{
    add_step, decided, file_tenths, refuse, short, state_for, step_of, steps_of, tenths_text, text,
    Keeper, Outcome, Refused, MAX_TEXT,
};

const RULES_SCHEMA: &str = "clock-rules/1";
/// Who a change made by counting says it is by.
const SYNC: &str = "clock-sync";
const GIT_LIMIT: Duration = Duration::from_secs(60);

/// How the steps of one project are counted from its repository.
#[derive(Debug, Clone, Deserialize)]
pub struct Rules {
    schema: String,
    project: String,
    /// The owner's words for counting it this way, kept with the project's decisions.
    words: String,
    repo: String,
    #[serde(default)]
    source: Option<String>,
    /// Where accepted work is: a branch or other ref.
    accepted_ref: String,
    /// Other refs that hold lessons still to be done.
    #[serde(default)]
    lesson_refs: Vec<String>,
    #[serde(default)]
    format: Value,
    steps: BTreeMap<String, StepRule>,
    #[serde(default)]
    plan: Option<Plan>,
}

#[derive(Debug, Clone, Deserialize)]
struct StepRule {
    name: String,
    count: Counting,
    /// Branches: the start of their names, and patterns (`*`, `?`) for the ones left out.
    #[serde(default)]
    prefix: String,
    #[serde(default)]
    ignore: Vec<String>,
    /// Lessons: the format a finished one is in, and which lessons count.
    #[serde(default)]
    format: Value,
    #[serde(default)]
    grade: Option<String>,
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    lessons: Option<Vec<String>>,
    /// How many lessons a grade will have, for grades that are not all written yet.
    #[serde(default)]
    expected: BTreeMap<String, i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Counting {
    Lessons,
    Branches,
}

/// Where the project's plan lists its phases.
#[derive(Debug, Clone, Deserialize)]
struct Plan {
    file: String,
    #[serde(default)]
    refs: Vec<String>,
    heading: String,
    /// The phases other steps already count.
    #[serde(default)]
    counted: Vec<String>,
}

/// The rules in one file.
pub fn read_rules(path: &Path) -> Outcome<Rules> {
    let cannot =
        |why: String| Refused::Plain(format!("cannot read the rules {}: {why}", path.display()));
    let said = std::fs::read_to_string(path).map_err(|error| cannot(error.to_string()))?;
    let value: Value = serde_json::from_str(&said).map_err(|error| cannot(error.to_string()))?;
    if text(&value, "schema") != RULES_SCHEMA {
        return refuse(format!("{} is not a {RULES_SCHEMA} file", path.display()));
    }
    let rules: Rules = serde_json::from_value(value).map_err(|error| cannot(error.to_string()))?;
    debug_assert_eq!(rules.schema, RULES_SCHEMA);
    for (field, said) in [
        ("project", &rules.project),
        ("words", &rules.words),
        ("repo", &rules.repo),
        ("accepted_ref", &rules.accepted_ref),
    ] {
        if said.trim().is_empty() {
            return refuse(format!("{}: `{field}` is missing", path.display()));
        }
    }
    if rules.steps.is_empty() {
        return refuse(format!("{}: `steps` is missing", path.display()));
    }
    Ok(rules)
}

/// The rules at `path`: the file itself, or every `.json` file in that folder, by name.
pub fn rules_in(path: &Path) -> Outcome<Vec<Rules>> {
    if !path.is_dir() {
        return Ok(vec![read_rules(path)?]);
    }
    let entries = std::fs::read_dir(path).map_err(|error| {
        Refused::Plain(format!("cannot read the rules {}: {error}", path.display()))
    })?;
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|file| file.extension().is_some_and(|ext| ext == "json"))
        .collect();
    files.sort();
    files.iter().map(|file| read_rules(file)).collect()
}

/// `~/…` with the home folder in its place.
fn with_home(path: &str) -> PathBuf {
    let rest = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\"));
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    match (rest, home) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(path),
    }
}

// ── The repository ──────────────────────────────────────────────────────────

/// A git repository, only ever read.
struct Repo {
    folder: PathBuf,
}

/// Lesson id → the blob of its newest version's `lesson.json`.
type Lessons = BTreeMap<String, String>;

impl Repo {
    fn cannot(&self, why: impl std::fmt::Display) -> Refused {
        let folder = self.folder.display();
        Refused::Plain(format!(
            "cannot read the project's repository {folder}: {why}"
        ))
    }

    fn git(&self, args: &[&str], feed: Option<String>) -> Outcome<Vec<u8>> {
        let mut program = Program::new("git");
        program
            .arg("-C")
            .arg(&self.folder)
            .args(args)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdin(if feed.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            program.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = program
            .spawn()
            .map_err(|error| self.cannot(format!("git could not be started: {error}")))?;
        // Each pipe has its own thread, so neither side ever waits for the other to read.
        let writer = child.stdin.take().zip(feed).map(|(mut to, feed)| {
            std::thread::spawn(move || {
                let _ = to.write_all(feed.as_bytes());
            })
        });
        let (out, err) = (drain(child.stdout.take()), drain(child.stderr.take()));
        let started = Instant::now();
        let status = loop {
            match child.try_wait().map_err(|error| self.cannot(error))? {
                Some(status) => break Some(status),
                None if started.elapsed() > GIT_LIMIT => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                None => std::thread::sleep(Duration::from_millis(5)),
            }
        };
        if let Some(writer) = writer {
            let _ = writer.join();
        }
        let (out, err) = (
            out.join().unwrap_or_default(),
            err.join().unwrap_or_default(),
        );
        match status {
            None => Err(self.cannot(format!(
                "git did not finish within {} seconds",
                GIT_LIMIT.as_secs()
            ))),
            Some(status) if !status.success() => {
                let err = String::from_utf8_lossy(&err);
                Err(self.cannot(err.trim().lines().next().unwrap_or("git failed")))
            }
            Some(_) => Ok(out),
        }
    }

    fn lines(&self, args: &[&str]) -> Outcome<Vec<String>> {
        let out = self.git(args, None)?;
        let out = String::from_utf8_lossy(&out);
        Ok(out.lines().map(str::to_string).collect())
    }

    fn commit(&self, reference: &str) -> Outcome<String> {
        self.git(&["rev-parse", "--git-dir"], None)?; // a repository that is not there says so itself
        let commit = format!("{reference}^{{commit}}");
        let found = self.lines(&["rev-parse", "--verify", &commit]);
        found
            .ok()
            .and_then(|lines| lines.into_iter().next())
            .ok_or_else(|| {
                let folder = self.folder.display();
                Refused::Plain(format!(
                    "cannot find {reference} in the project's repository {folder}"
                ))
            })
    }

    fn lessons(&self, reference: &str) -> Outcome<Lessons> {
        let listed = self.lines(&["ls-tree", "-r", reference, "--", "content/lessons"])?;
        let mut newest: HashMap<String, (u64, String)> = HashMap::new();
        for line in &listed {
            let Some((about, path)) = line.split_once('\t') else {
                continue;
            };
            let Some((lesson, version)) = lesson_version(path) else {
                continue;
            };
            let blob = about.split_whitespace().nth(2).unwrap_or("").to_string();
            if newest.get(lesson).is_none_or(|(held, _)| version > *held) {
                newest.insert(lesson.to_string(), (version, blob));
            }
        }
        Ok(newest
            .into_iter()
            .map(|(lesson, (_, blob))| (lesson, blob))
            .collect())
    }

    /// Blob id → the lesson format it says it is in.
    fn formats(&self, lessons: &Lessons) -> Outcome<HashMap<String, Value>> {
        let wanted: BTreeSet<&String> = lessons.values().collect();
        if wanted.is_empty() {
            return Ok(HashMap::new());
        }
        let feed: String = wanted.iter().map(|blob| format!("{blob}\n")).collect();
        let data = self.git(&["cat-file", "--batch"], Some(feed))?;
        let (mut out, mut rest) = (HashMap::new(), data.as_slice());
        for blob in wanted {
            let unreadable = || {
                let start = blob.get(..12).unwrap_or(blob);
                Refused::Plain(format!(
                    "a lesson in the repository is not readable JSON ({start})"
                ))
            };
            let end = rest
                .iter()
                .position(|b| *b == b'\n')
                .ok_or_else(unreadable)?;
            let about = String::from_utf8_lossy(&rest[..end]);
            let size: Option<usize> = about.split_whitespace().nth(2).and_then(|n| n.parse().ok());
            let body = size
                .and_then(|size| rest.get(end + 1..end + 1 + size))
                .ok_or_else(unreadable)?;
            let lesson: Value = serde_json::from_slice(body).map_err(|_| unreadable())?;
            out.insert(
                blob.clone(),
                lesson.get("format").cloned().unwrap_or_default(),
            );
            rest = rest.get(end + 1 + body.len() + 1..).unwrap_or(&[]);
        }
        Ok(out)
    }

    /// How many of the branches named `prefix…` have their work in `accepted`, and how
    /// many there are.
    ///
    /// Only the newest of `x`, `x-v2`, `x-v3` counts. A branch just made from `accepted`,
    /// with nothing on it yet and never pushed, is work to do and not work done.
    fn parts(&self, prefix: &str, ignore: &[String], accepted: &str) -> Outcome<(i64, i64)> {
        const LOCAL: &str = "refs/heads/";
        const PUSHED: &str = "refs/remotes/origin/";
        let each = "--format=%(refname) %(objectname)";
        let every = self.lines(&["for-each-ref", each, LOCAL, PUSHED])?;
        let merged: BTreeSet<String> = self
            .lines(&["for-each-ref", each, "--merged", accepted, LOCAL, PUSHED])?
            .into_iter()
            .collect();
        let mainline: BTreeSet<String> = self
            .lines(&["rev-list", "--first-parent", accepted])?
            .into_iter()
            .collect();
        let mut found: BTreeMap<String, bool> = BTreeMap::new();
        for line in &every {
            let Some((reference, tip)) = line.split_once(' ') else {
                continue;
            };
            let pushed = reference.strip_prefix(PUSHED);
            let Some(name) = pushed.or_else(|| reference.strip_prefix(LOCAL)) else {
                continue;
            };
            if name.starts_with(prefix) && !ignore.iter().any(|each| like(each, name)) {
                let is_in = merged.contains(line) && (pushed.is_some() || !mainline.contains(tip));
                *found.entry(name.to_string()).or_default() |= is_in;
            }
        }
        let mut newest: BTreeMap<&str, (u64, bool)> = BTreeMap::new();
        for (name, is_in) in &found {
            let (base, version) = versioned(name);
            if newest.get(base).is_none_or(|(held, _)| version > *held) {
                newest.insert(base, (version, *is_in));
            }
        }
        let is_in = newest.values().filter(|(_, is_in)| *is_in).count();
        Ok((whole(is_in), whole(newest.len())))
    }

    /// A file as it is in the working folder, else in the first of `refs` that has it.
    fn text(&self, path: &str, refs: &[String]) -> Option<String> {
        std::fs::read_to_string(self.folder.join(path))
            .ok()
            .or_else(|| {
                refs.iter().find_map(|reference| {
                    let held = self
                        .git(&["show", &format!("{reference}:{path}")], None)
                        .ok()?;
                    Some(String::from_utf8_lossy(&held).into_owned())
                })
            })
    }
}

fn drain(from: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut out = Vec::new();
        if let Some(mut from) = from {
            let _ = from.read_to_end(&mut out);
        }
        out
    })
}

fn whole(count: usize) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

/// `content/lessons/<grade>/<subject>/<lesson>/v<n>/lesson.json` → the lesson and `n`.
fn lesson_version(path: &str) -> Option<(&str, u64)> {
    let inside = path
        .strip_prefix("content/lessons/")?
        .strip_suffix("/lesson.json")?;
    let (lesson, version) = inside.rsplit_once("/v")?;
    let whole_path = lesson.split('/').count() == 3 && lesson.starts_with("grade-");
    (whole_path && !version.starts_with('+'))
        .then(|| version.parse().ok())
        .flatten()
        .map(|version| (lesson, version))
}

/// `name-v3` → `("name", 3)`; a name with no version is its own first.
fn versioned(name: &str) -> (&str, u64) {
    let split = name.rsplit_once("-v").and_then(|(base, version)| {
        let digits = !version.is_empty() && version.bytes().all(|b| b.is_ascii_digit());
        (digits && !base.is_empty()).then(|| version.parse().ok().map(|v| (base, v)))?
    });
    split.unwrap_or((name, 1))
}

/// Is `name` like `pattern`, where `*` stands for any characters and `?` for one?
fn like(pattern: &str, name: &str) -> bool {
    let (pattern, name): (Vec<char>, Vec<char>) =
        (pattern.chars().collect(), name.chars().collect());
    let (mut p, mut n, mut star) = (0, 0, None);
    while n < name.len() {
        match pattern.get(p) {
            Some('*') => {
                star = Some((p, n));
                p += 1;
            }
            Some(c) if *c == '?' || *c == name[n] => {
                p += 1;
                n += 1;
            }
            _ => match star {
                Some((at, held)) => {
                    star = Some((at, held + 1));
                    (p, n) = (at + 1, held + 1);
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

/// `(number, title)` of the plan's phases: the first table under `heading`.
fn phases(plan: &str, heading: &str) -> Vec<(String, String)> {
    let (mut rows, mut here) = (Vec::new(), false);
    for line in plan.lines().map(str::trim) {
        if line.starts_with('#') {
            if here {
                break;
            }
            let title = line.trim_start_matches('#').trim();
            here = title.to_lowercase() == heading.to_lowercase();
        } else if here && line.starts_with('|') {
            let cell = line.trim_matches('|').split('|').next().unwrap_or("");
            rows.extend(phase(cell.trim().trim_matches('*')));
        } else if here && !rows.is_empty() {
            break;
        }
    }
    rows
}

/// `4. Grade 2` → `("4", "Grade 2")`.
fn phase(cell: &str) -> Option<(String, String)> {
    let digits = cell.len() - cell.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let (number, rest) = cell.split_at(digits);
    let rest = rest.strip_prefix(['.', ')', ':']).unwrap_or(rest);
    let title = rest.trim_start();
    (digits > 0 && title.len() < rest.len() && !title.is_empty())
        .then(|| (number.to_string(), title.trim_end().to_string()))
}

// ── What was found ──────────────────────────────────────────────────────────

struct StepFact {
    number: i64,
    name: String,
    accepted: i64,
    planned: i64,
    provisional: bool,
    evidence: String,
    source: String,
}

/// What the repository says now about each step the rules count, and the plan's phases.
struct Facts {
    steps: Vec<StepFact>,
    /// The plan's phases that no step counts; `None` when the plan could not be read.
    phases: Option<Vec<(String, String)>>,
    lessons: usize,
    ready: usize,
}

fn cut(words: &str) -> String {
    words.chars().take(MAX_TEXT).collect()
}

fn facts(rules: &Rules) -> Outcome<Facts> {
    let repo = Repo {
        folder: with_home(&rules.repo),
    };
    let reference = rules.accepted_ref.as_str();
    let commit = repo.commit(reference)?;
    let at = format!("{reference} {}", commit.get(..8).unwrap_or(&commit));
    let accepted = repo.lessons(reference)?;
    let mut every: BTreeSet<String> = accepted.keys().cloned().collect();
    for other in &rules.lesson_refs {
        repo.commit(other)?;
        every.extend(repo.lessons(other)?.into_keys());
    }
    let formats = repo.formats(&accepted)?;
    let in_format = |blob: &String, format: &Value| formats.get(blob) == Some(format);
    let mut steps = Vec::new();
    for (number, rule) in &rules.steps {
        let project = &rules.project;
        let Ok(step) = number.parse::<i64>() else {
            return refuse(format!("{project}: `{number}` is not a step's number"));
        };
        let (done, planned, provisional, what) = match rule.count {
            Counting::Branches => {
                let (done, planned) = repo.parts(&rule.prefix, &rule.ignore, reference)?;
                (done, planned, false, "parts merged")
            }
            Counting::Lessons => {
                let done = accepted
                    .iter()
                    .filter(|(lesson, blob)| rule.takes(lesson) && in_format(blob, &rule.format))
                    .count();
                let (planned, provisional) = rule.planned(&every);
                (whole(done), planned, provisional, "lessons")
            }
        };
        if planned == 0 {
            return refuse(format!(
                "{project}: nothing to count for step {number} at {at}"
            ));
        }
        short(&rule.name, &format!("step {number}: the name"))?;
        steps.push(StepFact {
            number: step,
            name: rule.name.clone(),
            accepted: done,
            planned,
            provisional,
            evidence: cut(&format!("{at}: {done} of {planned} {what}")),
            source: cut(&format!("counted from {reference} by clock sync")),
        });
    }
    // No plan, or a table that is no longer where it was, changes no step: it is said instead.
    let phases = rules.plan.as_ref().and_then(|plan| {
        let listed = phases(&repo.text(&plan.file, &plan.refs)?, &plan.heading);
        let uncounted = |(number, _): &(String, String)| !plan.counted.contains(number);
        (!listed.is_empty()).then(|| listed.into_iter().filter(uncounted).collect())
    });
    let ready = accepted
        .values()
        .filter(|blob| in_format(blob, &rules.format));
    Ok(Facts {
        steps,
        phases,
        lessons: every.len(),
        ready: ready.count(),
    })
}

impl StepRule {
    /// Does this rule count `lesson` (`grade/subject/lesson`)?
    fn takes(&self, lesson: &str) -> bool {
        let mut parts = lesson.split('/');
        let (grade, subject) = (parts.next(), parts.next());
        let is = |wanted: &Option<String>, part| wanted.is_none() || wanted.as_deref() == part;
        is(&self.grade, grade)
            && is(&self.subject, subject)
            && self
                .lessons
                .as_ref()
                .is_none_or(|listed| listed.iter().any(|each| each == lesson))
    }

    /// How many lessons there are to do, and whether some of them are only expected.
    fn planned(&self, every: &BTreeSet<String>) -> (i64, bool) {
        if let Some(listed) = &self.lessons {
            return (whole(listed.len()), false);
        }
        let have: Vec<&String> = every.iter().filter(|lesson| self.takes(lesson)).collect();
        let (mut planned, mut provisional) = (whole(have.len()), false);
        for (grade, expected) in &self.expected {
            let written = have
                .iter()
                .filter(|lesson| lesson.split('/').next() == Some(grade))
                .count();
            if *expected > whole(written) {
                planned += expected - whole(written);
                provisional = true;
            }
        }
        (planned, provisional)
    }
}

// ── Bringing the steps to it ────────────────────────────────────────────────

/// Bring one project's step file to what was found. True when that changed anything.
fn apply(file: &mut Value, rules: &Rules, found: &Facts, now: &str) -> Outcome<bool> {
    let (before, was) = (file.clone(), file_tenths(file));
    for fact in &found.steps {
        let step = step_of(file, fact.number)?;
        let new = [
            ("name", json!(fact.name)),
            ("state", json!(state_for(fact.accepted, fact.planned))),
            ("auto", json!("counted")),
            ("units_accepted", json!(fact.accepted)),
            ("units_planned", json!(fact.planned)),
            ("units_provisional", json!(fact.provisional)),
            ("units_source", json!(fact.source)),
        ];
        // The commit named as evidence moves with every merge; alone, it is not a change.
        if new
            .iter()
            .any(|(field, value)| step.get(*field) != Some(value))
        {
            for (field, value) in new {
                step[field] = value;
            }
            step["evidence"] = json!(fact.evidence);
            step["changed_at"] = json!(now);
            step["changed_by"] = json!(SYNC);
        }
    }
    if let Some(phases) = &found.phases {
        follow_plan(file, phases, now)?;
    }
    let first = file.get("synced").is_none();
    if *file == before && !first {
        return Ok(false);
    }
    let is_now = file_tenths(file);
    if first {
        let change = "counted from the project itself from now on".to_string();
        decided(file, now, SYNC, &rules.words, change)?;
    }
    if first || is_now != was {
        file["synced"] = json!({ "from": was, "to": is_now, "at": now });
    }
    let moved = |field: &str| file["synced"][field].as_u64().unwrap_or(0);
    let (from, to) = (moved("from"), moved("to"));
    let way = match to.cmp(&from) {
        std::cmp::Ordering::Greater => "up from",
        std::cmp::Ordering::Less => "down from",
        std::cmp::Ordering::Equal => "same as",
    };
    let day = local_day(text(&file["synced"], "at"));
    let note = format!(
        "{} of {} written lessons in story format; {way} {} on {day}",
        found.ready,
        found.lessons,
        tenths_text(from)
    );
    let plan = match rules.source.as_deref() {
        Some(source) if !source.is_empty() => source.to_string(),
        _ if !text(file, "plan").is_empty() => text(file, "plan").to_string(),
        _ => rules.repo.clone(),
    };
    short(&plan, "the source")?;
    file["note"] = json!(cut(&note));
    file["note_changed_at"] = json!(now);
    file["note_changed_by"] = json!(SYNC);
    file["plan"] = json!(plan);
    Ok(true)
}

/// A phase of the plan that no step counts is a step not started; when the plan drops it,
/// so does the project.
fn follow_plan(file: &mut Value, phases: &[(String, String)], now: &str) -> Outcome<()> {
    let wanted: Vec<(String, String)> = phases
        .iter()
        .map(|(number, title)| {
            let name = cut(&format!("Plan phase {number}: {title}"));
            (format!("phase:{number}"), name)
        })
        .collect();
    if let Some(steps) = file["steps"].as_array_mut() {
        steps.retain(|step| {
            let auto = text(step, "auto");
            !auto.starts_with("phase:") || wanted.iter().any(|(wanted, _)| wanted == auto)
        });
    }
    for (auto, name) in &wanted {
        let held = steps_of(file).iter().position(|s| text(s, "auto") == auto);
        let at = match held {
            Some(at) => at,
            None => {
                add_step(file, name, SYNC, now)?;
                steps_of(file).len() - 1
            }
        };
        file["steps"][at]["auto"] = json!(auto);
        file["steps"][at]["name"] = json!(name);
    }
    Ok(())
}

/// The day of a UTC time (`2027-01-02T07:31:00Z`), as the owner's clock has it.
fn local_day(at: &str) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let name = |month: usize, day: i64| {
        let month = MONTHS.get(month).copied().unwrap_or("?");
        format!("{month} {day:02}")
    };
    let part = |from: usize, to: usize| at.get(from..to).and_then(|n| n.parse::<i64>().ok());
    let parts = [(0, 4), (5, 7), (8, 10), (11, 13), (14, 16), (17, 19)];
    let parts: Vec<i64> = parts.iter().filter_map(|&(a, b)| part(a, b)).collect();
    let &[year, month, day, hour, minute, second] = parts.as_slice() else {
        return at.to_string();
    };
    let seconds = days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second;
    match local_month_day(seconds) {
        Some((month, day)) => name(month, day),
        None => name(usize::try_from(month - 1).unwrap_or(12), day),
    }
}

/// Days from 1970-01-01 to a date of the Gregorian calendar.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let of_era = year.rem_euclid(400);
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468
}

/// The month (from 0) and day at `seconds` in this computer's time zone.
#[cfg(unix)]
fn local_month_day(seconds: i64) -> Option<(usize, i64)> {
    let at: libc::time_t = seconds;
    let mut local = std::mem::MaybeUninit::<libc::tm>::uninit();
    // SAFETY: `localtime_r` writes only to the struct it is given, and returns null when it did not.
    let local = unsafe {
        if libc::localtime_r(&at, local.as_mut_ptr()).is_null() {
            return None;
        }
        local.assume_init()
    };
    Some((
        usize::try_from(local.tm_mon).ok()?,
        i64::from(local.tm_mday),
    ))
}

/// Elsewhere the day is the one in UTC.
#[cfg(not(unix))]
fn local_month_day(_seconds: i64) -> Option<(usize, i64)> {
    None
}

impl Keeper<'_> {
    /// Count from the projects themselves, and publish if that changed anything. Why it
    /// could not is kept under `clock/health`, and the last good count stays; not when
    /// another program only got there first, which the next count mends.
    pub(super) fn sync(&self, rules: &Path, preview: bool) -> Outcome<String> {
        let done = self.count_projects(rules, preview);
        match &done {
            Err(Refused::Conflict(_)) | Ok(_) => {}
            Err(_) if preview => {}
            Err(error) => self.health(&error.to_string())?,
        }
        done
    }

    fn count_projects(&self, rules: &Path, preview: bool) -> Outcome<String> {
        let mut found = Vec::new();
        for rules in rules_in(rules)? {
            let facts = facts(&rules)?;
            found.push((rules, facts));
        }
        let now = self.now();
        let mut books = self.books()?;
        let (mut said, mut changed) = (Vec::new(), Vec::new());
        for (rules, found) in &found {
            let file = books.project(&rules.project)?;
            let was = file_tenths(file);
            if apply(file, rules, found, &now)? {
                changed.push(rules.project.as_str());
            }
            said.push(format!(
                "{}: {} -> {}. {}",
                text(file, "name"),
                tenths_text(was),
                tenths_text(file_tenths(file)),
                text(file, "note")
            ));
            if rules.plan.is_some() && found.phases.is_none() {
                said.push(
                    "  The plan's phase table could not be read, so new phases are not seen."
                        .to_string(),
                );
            }
            if preview {
                said.extend(steps_of(file).iter().map(super::step_line));
            }
        }
        if preview {
            said.push("Preview only. Nothing was changed.".to_string());
            return Ok(said.join("\n"));
        }
        if !changed.is_empty() {
            let change = format!("counted from the project: {}", changed.join(", "));
            self.publish_books(&mut books, SYNC, &change)?;
        }
        self.measured()?;
        Ok(said.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_versions_and_patterns_are_read_as_written() {
        assert_eq!(versioned("part-b-v2"), ("part-b", 2));
        assert_eq!(versioned("part-b"), ("part-b", 1));
        assert_eq!(versioned("part-very"), ("part-very", 1));
        assert_eq!(versioned("x-v"), ("x-v", 1));
        for (pattern, name, want) in [
            ("format2-content-*", "format2-content-g2", true),
            ("format2-content-*", "format2-checker", false),
            ("*-ag", "format2-s2-ag", true),
            ("*-ag", "format2-s2-agx", false),
            ("a?c*", "abcd", true),
            ("*a*b", "xxaxxabxb", true),
            ("", "", true),
            ("", "x", false),
        ] {
            assert_eq!(like(pattern, name), want, "{pattern} {name}");
        }
        let path = "content/lessons/grade-2/math/m1-l01/v3/lesson.json";
        assert_eq!(lesson_version(path), Some(("grade-2/math/m1-l01", 3)));
        for other in [
            "content/lessons/grade-2/math/m1-l01/v3/key.json",
            "content/lessons/grade-2/math/v3/lesson.json",
            "content/lessons/other/math/m1-l01/v3/lesson.json",
            "content/lessons/grade-2/math/m1-l01/vx/lesson.json",
        ] {
            assert_eq!(lesson_version(other), None, "{other}");
        }
    }

    #[test]
    fn the_phases_are_the_first_table_under_the_heading() {
        let plan = "# P\n## Other\n| 9. No | x |\n## Phases and gates\nWords.\n\n| Phase | W |\n\
| --- | --- |\n| 1. Prototype | x |\n| **2. Format** | y |\n| 3) Pilot | z |\n\n| 4. Later | n |\n";
        let got = phases(plan, "phases AND gates");
        let want = [("1", "Prototype"), ("2", "Format"), ("3", "Pilot")];
        let want = want.map(|(n, title)| (n.to_string(), title.to_string()));
        assert_eq!(got, want);
        assert_eq!(phases(plan, "Nowhere"), []);
    }

    #[test]
    fn a_day_is_told_from_a_utc_time() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        assert_eq!(days_from_civil(2027, 1, 2), 20_820);
        // Noon in UTC is the same day in every zone from -11 to +11.
        assert_eq!(local_day("2027-01-02T12:00:00Z"), "Jan 02");
        assert_eq!(local_day("not a time"), "not a time");
    }
}
