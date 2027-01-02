//! The clock keeper: counts how far each project is from its listed steps.
//!
//! Nobody measures by hand. Each project's steps live in the store; whoever decides a
//! step's state records it here, or a rules file says how to count it from the project's
//! own repository ([`sync`]), and the result is published under `clock/progress`, which
//! the Homestead Office shows.
//!
//! Names in the store:
//!
//! * `clock/projects`: the register. Which projects exist, in order, and each one's step
//!   file, held INSIDE the register. One name and one record hold the whole state, so a
//!   change is published by a single bind, can never be half done, and is kept by the
//!   store for as long as the name is bound. (A register written before 2026-12-15 names
//!   each step file by content id instead. The clean-up does not follow an id written
//!   inside a record, and removed such files: see `recover`.)
//! * `clock/progress`: what is counted from the register.
//! * `clock/health`: whether the last count worked, and why not when it did not.
//!
//! What this cannot do, said plainly: every agent writes to the store with the same key,
//! so `by` and `words` are what the caller typed, kept as a record and not proof of who
//! it was. And only what a name is bound to is kept: the history that stays is what the
//! current register carries (each step's last change, each project's last 50 decisions).

mod project;
#[cfg(test)]
mod tests;

use std::fmt;
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::binding::{BindExpect, Cid, CidOrName, CoreBinding, MemCli, Record};
use crate::error::Error;

pub use project::{read_rules, rules_in, Rules};

pub const REGISTER: &str = "clock/projects";
pub const PROGRESS: &str = "clock/progress";
pub const HEALTH: &str = "clock/health";
/// The folder in the store that holds the owner's rules files (see [`sync`]).
pub const RULES_FOLDER: &str = "clock-rules";
const REGISTER_SCHEMA: &str = "clock-projects/2";
/// A register as it was first written: each step file a separate record, named by id.
const OLD_REGISTER_SCHEMA: &str = "clock-projects/1";
const STEPS_SCHEMA: &str = "clock-steps/1";
const PROGRESS_SCHEMA: &str = "clock-progress/1";
const PROGRESS_SCHEMA_UNITS: &str = "clock-progress/2";
const HEALTH_SCHEMA: &str = "clock-health/1";

// The Homestead Office shows at most this much (crates/gui/src/office_progress.rs). What
// goes past it is refused, so what is counted and what is shown never differ.
const MAX_PROJECTS: usize = 12;
const MAX_STEPS: usize = 40;
const MAX_TEXT: usize = 120;
const MAX_BYTES: usize = 256 * 1024;
const MAX_DECISIONS: usize = 50;
const MAX_UNITS: i64 = 1_000_000;
/// How often a record removed between its write and its bind is written again.
const PUBLISH_TRIES: usize = 3;
const STATES: [&str; 3] = ["todo", "partial", "done"];
const STATUSES: [&str; 2] = ["active", "paused"];

/// Why the keeper will not do what was asked, or cannot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    Plain(String),
    /// The record is not in the store, so the name was not changed.
    Missing(String),
    /// The name was not bound as expected, so it was not changed.
    Conflict(String),
}

impl fmt::Display for Refused {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (Refused::Plain(why) | Refused::Missing(why) | Refused::Conflict(why)) = self;
        out.write_str(why)
    }
}

impl std::error::Error for Refused {}

type Outcome<T> = std::result::Result<T, Refused>;

fn refuse<T>(why: impl Into<String>) -> Outcome<T> {
    Err(Refused::Plain(why.into()))
}

// ── The store ───────────────────────────────────────────────────────────────

/// What the keeper asks of the store.
trait ClockStore {
    /// The content id bound to `name`, if any.
    fn resolve(&self, name: &str) -> Outcome<Option<String>>;
    /// The JSON kept in the blob `cid`.
    fn read(&self, cid: &str) -> Outcome<Value>;
    /// True only when the store itself says its clean-up removed `cid`.
    fn gone(&self, cid: &str) -> bool;
    /// Keep `text` as a JSON blob; its content id.
    fn write(&self, text: &str) -> Outcome<String>;
    /// Bind `name` strictly: only if the record is in the store and the name is bound to
    /// `held` (`None`: not bound), in one step the clean-up cannot enter.
    fn bind(&self, name: &str, cid: &str, held: Option<&str>) -> Outcome<()>;
}

impl ClockStore for MemCli {
    fn resolve(&self, name: &str) -> Outcome<Option<String>> {
        match CoreBinding::resolve(self, name) {
            Ok(cid) => Ok(Some(cid.0)),
            Err(Error::NameUnbound(_)) => Ok(None),
            Err(error) => refuse(format!("cannot look up {name}: {error}")),
        }
    }

    fn read(&self, cid: &str) -> Outcome<Value> {
        let record = self
            .get(&CidOrName::Cid(Cid(cid.to_string())))
            .map_err(|error| Refused::Plain(format!("cannot read {cid}: {error}")))?;
        let Record::Live { body_json, .. } = record else {
            return refuse(format!(
                "cannot read {cid}: the store's clean-up removed it"
            ));
        };
        blob_json(&body_json)
            .map_err(|why| Refused::Plain(format!("{cid} does not hold readable JSON: {why}")))
    }

    fn gone(&self, cid: &str) -> bool {
        matches!(
            self.get(&CidOrName::Cid(Cid(cid.to_string()))),
            Ok(Record::Tombstone { cid: removed, .. }) if removed.0 == cid
        )
    }

    fn write(&self, text: &str) -> Outcome<String> {
        self.put_blob(text.as_bytes(), "application/json")
            .map(|cid| cid.0)
            .map_err(|error| Refused::Plain(format!("cannot write to the store: {error}")))
    }

    fn bind(&self, name: &str, cid: &str, held: Option<&str>) -> Outcome<()> {
        let expect = match held {
            Some(held) => BindExpect::Current(Cid(held.to_string())),
            None => BindExpect::Absent,
        };
        self.bind_checked(name, &Cid(cid.to_string()), &expect)
            .map_err(|error| bind_refusal(name, &error))
    }
}

/// The JSON in a stored blob's record (the store keeps the bytes as a list of numbers).
fn blob_json(body_json: &str) -> std::result::Result<Value, String> {
    let record: Value = serde_json::from_str(body_json).map_err(|e| e.to_string())?;
    let body = record.get("body").unwrap_or(&record);
    let listed = body.get("bytes").and_then(Value::as_array);
    let (Some("blob"), Some(listed)) = (body.get("type").and_then(Value::as_str), listed) else {
        return Err("not a blob".to_string());
    };
    if listed.len() > MAX_BYTES {
        return Err("not of an allowed size".to_string());
    }
    let bytes: Option<Vec<u8>> = listed
        .iter()
        .map(|byte| byte.as_u64().and_then(|byte| u8::try_from(byte).ok()))
        .collect();
    serde_json::from_slice(&bytes.ok_or("its bytes are damaged")?).map_err(|e| e.to_string())
}

/// What a refused strict bind of `name` means.
fn bind_refusal(name: &str, error: &Error) -> Refused {
    match error {
        Error::RecordMissing(_) => Refused::Missing(format!("cannot bind {name}: {error}")),
        Error::BindConflict { .. } => Refused::Conflict(format!(
            "{name} was changed by something else while this ran; nothing was published. Run it again."
        )),
        // The store could neither write its names log nor put it back as it was.
        _ if error.to_string().contains(mem::names::UNCERTAIN) => Refused::Plain(format!(
            "the store cannot say whether {name} was bound or not: {error}. Run `check` and \
read what it shows before changing anything else."
        )),
        _ => Refused::Plain(format!(
            "cannot bind {name}, which is bound as it was: {error}"
        )),
    }
}

// ── Checking ────────────────────────────────────────────────────────────────

/// `value` as a text of an allowed length.
fn short<'a>(value: &'a str, what: &str) -> Outcome<&'a str> {
    if value.trim().is_empty() {
        return refuse(format!("{what} is missing"));
    }
    if value.chars().count() > MAX_TEXT {
        return refuse(format!("{what} is longer than {MAX_TEXT} characters"));
    }
    Ok(value)
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

/// A value as a message shows it: a text in quotes, anything else as its JSON.
fn shown(value: Option<&Value>) -> String {
    match value {
        None => "nothing".to_string(),
        Some(Value::String(text)) => format!("'{text}'"),
        Some(other) => other.to_string(),
    }
}

fn steps_of(file: &Value) -> &[Value] {
    file.get("steps")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn number_of(step: &Value) -> i64 {
    step.get("n").and_then(Value::as_i64).unwrap_or(0)
}

/// `(accepted, planned)` of a step counted in units.
fn units_of(step: &Value) -> Option<(i64, i64)> {
    let planned = step.get("units_planned")?.as_i64()?;
    Some((step.get("units_accepted")?.as_i64()?, planned))
}

fn state_for(accepted: i64, planned: i64) -> &'static str {
    if accepted == 0 {
        "todo"
    } else if accepted == planned {
        "done"
    } else {
        "partial"
    }
}

/// Is this a project's id: lowercase letters, digits and single hyphens between them?
fn is_project_id(id: &str) -> bool {
    !id.is_empty()
        && id.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// Is this something that can be looked up: a room clock (`#175`) or a file path, then any words?
fn is_reference(evidence: &str) -> bool {
    let first = evidence.split(char::is_whitespace).next().unwrap_or("");
    if let Some(clock) = first.strip_prefix('#') {
        return !clock.is_empty() && clock.bytes().all(|b| b.is_ascii_digit());
    }
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-');
    let Some((stem, ending)) = first.rsplit_once('.') else {
        return false;
    };
    !first.starts_with(['/', '.'])
        && !stem.is_empty()
        && stem.split('/').all(|part| !part.is_empty())
        && first.split('/').all(|part| part.chars().all(plain))
        && !ending.is_empty()
        && ending.chars().all(|c| c.is_ascii_alphanumeric())
}

/// Refuse a step file that could not be counted or shown as it is.
fn check_steps(file: &Value, project: &str) -> Outcome<()> {
    if text(file, "schema") != STEPS_SCHEMA {
        return refuse(format!("{project}: not a {STEPS_SCHEMA} file"));
    }
    if file.get("project").and_then(Value::as_str) != Some(project) {
        let says = shown(file.get("project"));
        return refuse(format!("{project}: the file says it is for {says}"));
    }
    short(text(file, "name"), &format!("{project}: the name"))?;
    if !STATUSES.contains(&text(file, "status")) {
        let status = shown(file.get("status"));
        return refuse(format!(
            "{project}: status is {status}, not active or paused"
        ));
    }
    let steps = steps_of(file);
    if steps.is_empty() {
        return refuse(format!("{project}: it has no steps"));
    }
    if steps.len() > MAX_STEPS {
        return refuse(format!("{project}: more than {MAX_STEPS} steps"));
    }
    let mut seen = Vec::new();
    for step in steps {
        let number = match step.get("n").and_then(Value::as_i64) {
            Some(number) if number >= 1 => number,
            _ => return refuse(format!("{project}: a step has no whole number")),
        };
        if seen.contains(&number) {
            return refuse(format!("{project}: two steps are numbered {number}"));
        }
        seen.push(number);
        let here = format!("{project} step {number}");
        short(text(step, "name"), &format!("{here}: the name"))?;
        let state = text(step, "state");
        if !STATES.contains(&state) {
            let state = shown(step.get("state"));
            return refuse(format!("{here}: state is {state}"));
        }
        if state != "todo" && text(step, "evidence").trim().is_empty() {
            return refuse(format!("{here}: {state} needs evidence"));
        }
        check_units(step, state, &here)?;
    }
    Ok(())
}

const UNIT_FIELDS: [&str; 4] = [
    "units_accepted",
    "units_planned",
    "units_provisional",
    "units_source",
];

fn check_units(step: &Value, state: &str, here: &str) -> Outcome<()> {
    if !UNIT_FIELDS.iter().any(|field| step.get(field).is_some()) {
        return Ok(());
    }
    let planned = match step.get("units_planned").and_then(Value::as_i64) {
        Some(planned) if (1..=MAX_UNITS).contains(&planned) => planned,
        _ => {
            return refuse(format!(
                "{here}: units_planned must be a whole number from 1 to {MAX_UNITS}"
            ))
        }
    };
    let accepted = match step.get("units_accepted").and_then(Value::as_i64) {
        Some(accepted) if (0..=planned).contains(&accepted) => accepted,
        _ => return refuse(format!("{here}: units_accepted must be 0..{planned}")),
    };
    if !matches!(step.get("units_provisional"), None | Some(Value::Bool(_))) {
        return refuse(format!("{here}: units_provisional must be true or false"));
    }
    short(text(step, "units_source"), &format!("{here}: units_source"))?;
    let expected = state_for(accepted, planned);
    if state != expected {
        return refuse(format!(
            "{here}: state is '{state}', expected '{expected}' for {accepted}/{planned} units"
        ));
    }
    Ok(())
}

/// Refuse a register that is not one. A new one holds each step file; an old one names it.
fn check_register(register: &Value) -> Outcome<()> {
    let schema = text(register, "schema");
    if schema != REGISTER_SCHEMA && schema != OLD_REGISTER_SCHEMA {
        return refuse(format!("{REGISTER} is not a {REGISTER_SCHEMA} register"));
    }
    let listed = match register.get("projects").and_then(Value::as_array) {
        Some(listed) if listed.len() <= MAX_PROJECTS => listed,
        _ => {
            return refuse(format!(
                "{REGISTER} must list at most {MAX_PROJECTS} projects"
            ))
        }
    };
    let mut seen = Vec::new();
    for entry in listed {
        let project = text(entry, "id");
        if !is_project_id(project) || seen.contains(&project) {
            let project = shown(entry.get("id"));
            return refuse(format!("{REGISTER} lists a project badly: {project}"));
        }
        if schema == REGISTER_SCHEMA {
            check_steps(entry.get("file").unwrap_or(&Value::Null), project)?;
        } else if text(entry, "cid").is_empty() {
            return refuse(format!("{REGISTER}: {project} has no step file"));
        }
        seen.push(project);
    }
    Ok(())
}

fn generation_of(register: &Value) -> i64 {
    register
        .get("generation")
        .and_then(Value::as_i64)
        .unwrap_or(0)
}

// ── Counting ────────────────────────────────────────────────────────────────

/// Whole percent, a partly done step counting half, halves rounded up. The same sum, in
/// whole numbers, as the Office shows, so 1 done of 8 is 13 in both places.
fn percent(done: usize, partial: usize, total: usize) -> usize {
    (200 * done + 100 * partial + total) / (2 * total)
}

/// How far a list of steps is, in tenths of a percent (0..=1000), from each one's
/// `(accepted, planned)`: the exact average of the fractions, halves rounded up. Worked
/// out in whole numbers of any size, so large denominators never overflow or round.
/// `None` for no steps, or for a step planned as nothing.
pub fn average_tenths(steps: &[(u64, u64)]) -> Option<u64> {
    if steps.is_empty() || steps.iter().any(|&(_, planned)| planned == 0) {
        return None;
    }
    let mut whole = vec![1u32];
    for &(_, planned) in steps {
        big_mul(&mut whole, planned);
    }
    let mut sum = Vec::new();
    for (i, &(accepted, _)) in steps.iter().enumerate() {
        let mut term = vec![1u32];
        big_mul(&mut term, accepted);
        for (j, &(_, planned)) in steps.iter().enumerate() {
            if i != j {
                big_mul(&mut term, planned);
            }
        }
        big_add(&mut sum, &term);
    }
    // The answer is the largest t with t * 2 * steps * whole <= sum * 2000 + steps * whole.
    let total = u64::try_from(steps.len()).ok()?;
    big_mul(&mut sum, 2000);
    let mut half = whole.clone();
    big_mul(&mut half, total);
    big_add(&mut sum, &half);
    big_mul(&mut whole, 2 * total);
    let (mut low, mut high) = (0u64, 1000u64);
    while low < high {
        let middle = low + (high - low).div_ceil(2);
        let mut tried = whole.clone();
        big_mul(&mut tried, middle);
        if big_cmp(&tried, &sum) == std::cmp::Ordering::Greater {
            high = middle - 1;
        } else {
            low = middle;
        }
    }
    Some(low)
}

fn big_mul(digits: &mut Vec<u32>, factor: u64) {
    if factor == 0 || digits.is_empty() {
        digits.clear();
        return;
    }
    let mut carry: u128 = 0;
    for digit in digits.iter_mut() {
        let product = u128::from(*digit) * u128::from(factor) + carry;
        *digit = product as u32;
        carry = product >> 32;
    }
    while carry > 0 {
        digits.push(carry as u32);
        carry >>= 32;
    }
}

fn big_add(into: &mut Vec<u32>, other: &[u32]) {
    into.resize(into.len().max(other.len()), 0);
    let mut carry: u64 = 0;
    for (i, digit) in into.iter_mut().enumerate() {
        let sum = u64::from(*digit) + u64::from(*other.get(i).unwrap_or(&0)) + carry;
        *digit = sum as u32;
        carry = sum >> 32;
    }
    if carry > 0 {
        into.push(carry as u32);
    }
}

fn big_cmp(a: &[u32], b: &[u32]) -> std::cmp::Ordering {
    a.len()
        .cmp(&b.len())
        .then_with(|| a.iter().rev().cmp(b.iter().rev()))
}

fn file_tenths(file: &Value) -> u64 {
    let fractions: Vec<(u64, u64)> = steps_of(file)
        .iter()
        .map(|step| match units_of(step) {
            Some((accepted, planned)) => (accepted.unsigned_abs(), planned.unsigned_abs()),
            None => match text(step, "state") {
                "done" => (1, 1),
                "partial" => (1, 2),
                _ => (0, 1),
            },
        })
        .collect();
    average_tenths(&fractions).unwrap_or(0)
}

fn tenths_text(tenths: u64) -> String {
    format!("{}.{}%", tenths / 10, tenths % 10)
}

/// One project of the published measurement.
fn count(file: &Value) -> Value {
    let steps = steps_of(file);
    let in_state = |state: &str| steps.iter().filter(|s| text(s, "state") == state).count();
    let (done, partial, total) = (in_state("done"), in_state("partial"), steps.len());
    let units: Vec<(i64, i64)> = steps.iter().filter_map(units_of).collect();
    let tenths = file_tenths(file);
    let milestones: Vec<Value> = steps
        .iter()
        .map(|step| {
            let mut item = json!({
                "n": number_of(step), "name": text(step, "name"),
                "state": text(step, "state"), "evidence": text(step, "evidence"),
            });
            carry_units(&mut item, step);
            item
        })
        .collect();
    let mut out = json!({
        "id": text(file, "project"), "name": text(file, "name"),
        "status": text(file, "status"), "note": text(file, "note"),
        "percent": percent(done, partial, total.max(1)), "percent_tenths": tenths,
        "done": done, "partial": partial, "total": total,
        "source": text(file, "plan"), "milestones": milestones,
    });
    if !units.is_empty() {
        out["percent"] = json!(tenths as f64 / 10.0);
        out["units_accepted"] = json!(units.iter().map(|unit| unit.0).sum::<i64>());
        out["units_planned"] = json!(units.iter().map(|unit| unit.1).sum::<i64>());
    }
    out
}

/// Copy a step's unit counts onto `target`, when it has them.
fn carry_units(target: &mut Value, source: &Value) {
    if source.get("units_planned").is_none() {
        return;
    }
    let of = |field: &str, otherwise: Value| source.get(field).cloned().unwrap_or(otherwise);
    target["units_accepted"] = of("units_accepted", json!(0));
    target["units_planned"] = of("units_planned", Value::Null);
    target["units_provisional"] = of("units_provisional", json!(false));
    target["units_source"] = of("units_source", json!(""));
}

/// The measurement the register `held` counts to, without the time it was measured.
///
/// Registers with no units publish `clock-progress/1`. One with units publishes
/// `clock-progress/2`, which an Office that only knows the first refuses as unreadable
/// rather than showing its unit steps as half done.
fn counted(files: &Files, register: &Value, held: &str) -> Value {
    let projects: Vec<Value> = files.iter().map(|(_, file)| count(file)).collect();
    let units = projects.iter().any(|p| p.get("units_planned").is_some());
    json!({
        "schema": if units { PROGRESS_SCHEMA_UNITS } else { PROGRESS_SCHEMA },
        "keeper": "clock-keeper",
        "method": format!(
            "counted by the clock keeper from {REGISTER}: step fractions summed and averaged \
    (unit fractions when set, else done=1 partial=0.5)"
        ),
        "register": held, "generation": generation_of(register), "projects": projects,
    })
}

// ── Reading and publishing ──────────────────────────────────────────────────

/// Each project's step file, in the register's order.
type Files = Vec<(String, Value)>;

/// A value as the store keeps it: keys in order, one space of indent. The same content
/// always has the same text, and so the same content id.
fn as_text(value: &Value) -> String {
    fn sorted(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                let pairs = keys.into_iter().map(|key| (key.clone(), sorted(&map[key])));
                Value::Object(pairs.collect::<Map<String, Value>>())
            }
            Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    let mut out = Vec::new();
    let pretty = serde_json::ser::PrettyFormatter::with_indent(b" ");
    let mut writer = serde_json::Serializer::with_formatter(&mut out, pretty);
    let written = serde::Serialize::serialize(&sorted(value), &mut writer);
    debug_assert!(written.is_ok(), "a JSON value always serializes");
    String::from_utf8(out).unwrap_or_default()
}

/// The register and its step files as they were read at the start of one turn.
struct Books {
    held: String,
    register: Value,
    files: Files,
}

impl Books {
    fn project(&mut self, project: &str) -> Outcome<&mut Value> {
        let known = self.files.iter().position(|(id, _)| id == project);
        match known {
            Some(at) => Ok(&mut self.files[at].1),
            None => {
                let ids: Vec<&str> = self.files.iter().map(|(id, _)| id.as_str()).collect();
                let ids = if ids.is_empty() {
                    "none".to_string()
                } else {
                    ids.join(", ")
                };
                refuse(format!("there is no project '{project}'; there are: {ids}"))
            }
        }
    }
}

/// The step numbered `number` of a step file.
fn step_of(file: &mut Value, number: i64) -> Outcome<&mut Value> {
    let project = text(file, "project").to_string();
    let steps = file.get_mut("steps").and_then(Value::as_array_mut);
    steps
        .into_iter()
        .flatten()
        .find(|step| number_of(step) == number)
        .ok_or_else(|| Refused::Plain(format!("{project} has no step {number}")))
}

/// Refuse to set by hand what is counted from the project: the next count would undo it.
fn by_hand(file: &mut Value, number: i64) -> Outcome<&mut Value> {
    let project = text(file, "project").to_string();
    let step = step_of(file, number)?;
    if text(step, "auto") == "counted" {
        return refuse(format!(
            "{project} step {number} is counted from the project itself and is not set by hand"
        ));
    }
    Ok(step)
}

/// Keep the owner's words for a change only the owner makes.
fn decided(file: &mut Value, at: &str, by: &str, words: &str, change: String) -> Outcome<()> {
    let record = json!({ "at": at, "by": by, "words": short(words, "--words")?, "change": change });
    let mut kept = file
        .get("decisions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    kept.push(record);
    let from = kept.len().saturating_sub(MAX_DECISIONS);
    file["decisions"] = Value::Array(kept.split_off(from));
    Ok(())
}

/// What the keeper can be told to do. `words` are the owner's, for a change only the
/// owner makes.
#[derive(Debug, Clone)]
pub enum Command {
    Set {
        project: String,
        step: i64,
        state: String,
        evidence: Option<String>,
        by: String,
    },
    Units {
        project: String,
        step: i64,
        accepted: Option<i64>,
        planned: Option<i64>,
        source: Option<String>,
        provisional: Option<bool>,
        evidence: Option<String>,
        by: String,
    },
    Status {
        project: String,
        status: String,
        by: String,
        words: String,
    },
    Note {
        project: String,
        text: String,
        by: String,
    },
    AddProject {
        project: String,
        name: String,
        plan: Option<String>,
        note: Option<String>,
        steps: Vec<String>,
        by: String,
        words: String,
    },
    AddStep {
        project: String,
        name: String,
        by: String,
        words: String,
    },
    RenameStep {
        project: String,
        step: i64,
        name: String,
        by: String,
        words: String,
    },
    DropStep {
        project: String,
        step: i64,
        by: String,
        words: String,
    },
    /// Start the register from the measurement bound now, so the numbers carry over.
    Seed { by: String, words: String },
    /// Mend an old register whose step files the clean-up removed.
    Recover { by: String, words: String },
    /// Count again; publishes only if something differs.
    Measure,
}

/// One turn of the keeper.
struct Keeper<'a> {
    store: &'a dyn ClockStore,
    max_bytes: usize,
}

impl Keeper<'_> {
    fn now(&self) -> String {
        let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        mem::tombstones::iso8601(since.map_or(0, |since| since.as_secs()))
    }

    /// The text to keep, refused when it is larger than the Office reads.
    fn fits(&self, value: &Value) -> Outcome<String> {
        let text = as_text(value);
        if text.len() > self.max_bytes {
            return refuse(
                "that would make the register or the measurement larger than the Office reads \
(256 KiB); nothing was changed",
            );
        }
        Ok(text)
    }

    fn write(&self, value: &Value) -> Outcome<String> {
        self.store.write(&self.fits(value)?)
    }

    /// Keep `value` and bind `name` to it, when `name` is still bound to `held`. Its
    /// content id.
    ///
    /// A record the clean-up removed between the write and the bind is written again (the
    /// same content has the same id) and bound again, a few times at most. Any other
    /// refusal stops here, and leaves the name as it was, except in the one case the
    /// store names itself (see [`bind_refusal`]).
    fn publish(&self, name: &str, value: &Value, held: Option<&str>) -> Outcome<String> {
        for _ in 0..PUBLISH_TRIES {
            let cid = self.write(value)?;
            match self.store.bind(name, &cid, held) {
                Ok(()) => return Ok(cid),
                Err(Refused::Missing(_)) => continue,
                Err(other) => return Err(other),
            }
        }
        refuse(format!(
            "the store's clean-up removed the new record {PUBLISH_TRIES} times before {name} \
could be bound to it; nothing was changed. Run it again."
        ))
    }

    /// One project's step file: from the register itself, or, for an old register, from
    /// the separate record it names.
    fn step_file(&self, register: &Value, entry: &Value) -> Outcome<Value> {
        if text(register, "schema") == REGISTER_SCHEMA {
            return Ok(entry.get("file").cloned().unwrap_or(Value::Null));
        }
        let read = self.store.read(text(entry, "cid")).and_then(|file| {
            check_steps(&file, text(entry, "id"))?;
            Ok(file)
        });
        read.map_err(|error| {
            Refused::Plain(format!(
                "{error}. If the store's cleanup removed the step file, see `recover`."
            ))
        })
    }

    fn books(&self) -> Outcome<Books> {
        let Some(held) = self.store.resolve(REGISTER)? else {
            return refuse(format!(
                "nothing is bound to {REGISTER} yet: run `seed` first"
            ));
        };
        let register = self.store.read(&held)?;
        check_register(&register)?;
        let mut files = Files::new();
        for entry in register["projects"].as_array().into_iter().flatten() {
            let file = self.step_file(&register, entry)?;
            files.push((text(entry, "id").to_string(), file));
        }
        Ok(Books {
            held,
            register,
            files,
        })
    }

    fn new_register(
        &self,
        files: &Files,
        generation: i64,
        by: &str,
        change: &str,
    ) -> Outcome<Value> {
        let projects: Vec<Value> = files
            .iter()
            .map(|(id, file)| json!({ "id": id, "file": file }))
            .collect();
        let register = json!({
            "schema": REGISTER_SCHEMA, "generation": generation, "changed_at": self.now(),
            "changed_by": by, "change": change, "projects": projects,
        });
        check_register(&register)?;
        Ok(register)
    }

    /// Write one register holding every step file, then bind it: that bind commits all.
    ///
    /// Until the bind the earlier register is still the one bound, so a stop at any moment
    /// leaves either the earlier state or the new one, never a mix. The count it leads to
    /// must itself be publishable, or nothing is committed: each step file can fit while
    /// the measurement of all of them together does not.
    fn commit(&self, files: &Files, register: &Value, held: Option<&str>) -> Outcome<String> {
        let cid = self.write(register)?;
        let mut leads_to = counted(files, register, &cid);
        leads_to["measured_at"] = json!(self.now());
        self.fits(&leads_to)?;
        self.publish(REGISTER, register, held)
    }

    fn publish_books(&self, books: &mut Books, by: &str, change: &str) -> Outcome<()> {
        let generation = generation_of(&books.register) + 1;
        let register = self.new_register(&books.files, generation, by, change)?;
        books.held = self.commit(&books.files, &register, Some(&books.held))?;
        books.register = register;
        Ok(())
    }

    /// `(content id, value)` bound to `name` now; no value when it cannot be read.
    fn said_before(&self, name: &str) -> Outcome<(Option<String>, Option<Value>)> {
        let cid = self.store.resolve(name)?;
        let value = cid.as_deref().and_then(|cid| self.store.read(cid).ok());
        Ok((cid, value))
    }

    /// Count the register and publish the result if it differs. True when it was published.
    fn measure(&self) -> Outcome<bool> {
        let books = self.books()?;
        let mut counts = counted(&books.files, &books.register, &books.held);
        let (held, before) = self.said_before(PROGRESS)?;
        let same = before.is_some_and(|mut before| {
            if let Some(map) = before.as_object_mut() {
                map.remove("measured_at");
            }
            before == counts
        });
        if !same {
            counts["measured_at"] = json!(self.now());
            self.publish(PROGRESS, &counts, held.as_deref())?;
        }
        Ok(!same)
    }

    /// Say under `clock/health` whether counting works; written only when that changes.
    fn health(&self, why: &str) -> Outcome<()> {
        let state = if why.is_empty() { "ok" } else { "failing" };
        let (held, before) = self.said_before(HEALTH)?;
        if before.is_some_and(|b| text(&b, "state") == state && text(&b, "why") == why) {
            return Ok(());
        }
        let health =
            json!({ "schema": HEALTH_SCHEMA, "state": state, "why": why, "since": self.now() });
        self.publish(HEALTH, &health, held.as_deref()).map(|_| ())
    }

    /// Count, and record whether that worked. The last good measurement stays when it did
    /// not.
    fn measured(&self) -> Outcome<bool> {
        match self.measure() {
            Ok(published) => self.health("").map(|()| published),
            Err(error) => {
                self.health(&error.to_string())?;
                Err(error)
            }
        }
    }

    // ── Commands ────────────────────────────────────────────────────────────

    /// Do what was asked, then count and publish in the same go. What to say.
    fn run(&self, command: &Command) -> Outcome<String> {
        let said = self.change(command)?;
        let published = self.measured()?;
        let end = if published { "published" } else { "unchanged" };
        let gap = if said.is_empty() { "" } else { " " };
        Ok(format!("{said}{gap}{PROGRESS} {end}."))
    }

    fn change(&self, command: &Command) -> Outcome<String> {
        let now = self.now();
        match command {
            Command::Measure => Ok(String::new()),
            Command::Seed { by, words } => self.seed(by, words),
            Command::Recover { by, words } => self.recover(by, words),
            Command::Set {
                project,
                step,
                state,
                evidence,
                by,
            } => self.set(project, *step, state, evidence.as_deref(), by),
            Command::Units { .. } => self.units(command),
            Command::Status {
                project,
                status,
                by,
                words,
            } => {
                if !STATUSES.contains(&status.as_str()) {
                    return refuse("a project is `active` or `paused`");
                }
                let mut books = self.books()?;
                let file = books.project(project)?;
                file["status"] = json!(status);
                decided(file, &now, by, words, format!("status -> {status}"))?;
                self.publish_books(&mut books, by, &format!("{project} -> {status}"))?;
                Ok(format!("{project} is {status}."))
            }
            Command::Note { project, text, by } => self.note(project, text, by),
            Command::AddProject { .. } => self.add_project(command),
            Command::AddStep {
                project,
                name,
                by,
                words,
            } => {
                let mut books = self.books()?;
                let file = books.project(project)?;
                let number = add_step(file, name, by, &now)?;
                decided(
                    file,
                    &now,
                    by,
                    words,
                    format!("step {number} added: {name}"),
                )?;
                self.publish_books(&mut books, by, &format!("{project}: added step {number}"))?;
                Ok(format!("{project} step {number} added."))
            }
            Command::RenameStep {
                project,
                step,
                name,
                by,
                words,
            } => {
                let mut books = self.books()?;
                let file = books.project(project)?;
                let was = text(step_of(file, *step)?, "name").to_string();
                let change = format!("step {step} renamed from '{was}'");
                decided(file, &now, by, words, change)?;
                step_of(file, *step)?["name"] = json!(short(name, "--name")?);
                self.publish_books(&mut books, by, &format!("{project}: renamed step {step}"))?;
                Ok(format!("{project} step {step} renamed."))
            }
            Command::DropStep {
                project,
                step,
                by,
                words,
            } => {
                let mut books = self.books()?;
                let file = books.project(project)?;
                let dropped = step_of(file, *step)?.clone();
                if steps_of(file).len() == 1 {
                    return refuse("a project keeps at least one step");
                }
                if let Some(steps) = file["steps"].as_array_mut() {
                    steps.retain(|kept| number_of(kept) != *step);
                }
                let (name, state) = (text(&dropped, "name"), text(&dropped, "state"));
                let change = format!("step {step} dropped: '{name}' (was {state})");
                decided(file, &now, by, words, change)?;
                self.publish_books(&mut books, by, &format!("{project}: dropped step {step}"))?;
                Ok(format!("{project} step {step} dropped."))
            }
        }
    }

    fn set(
        &self,
        project: &str,
        number: i64,
        state: &str,
        evidence: Option<&str>,
        by: &str,
    ) -> Outcome<String> {
        if !STATES.contains(&state) {
            return refuse("a step is `todo`, `partial` or `done`");
        }
        let mut books = self.books()?;
        let step = by_hand(books.project(project)?, number)?;
        let evidence = evidence.unwrap_or("").trim();
        if state != "todo" && evidence.is_empty() {
            return refuse(format!(
                "{state} needs --evidence (the clock or the report that shows it)"
            ));
        }
        check_evidence(evidence)?;
        if let Some((accepted, planned)) = units_of(step) {
            step["units_accepted"] = match state {
                "todo" => json!(0),
                "done" => json!(planned),
                _ => {
                    return refuse(format!(
                        "{project} step {number} tracks units ({accepted}/{planned}); use \
`units --accepted` instead of `set ... partial`"
                    ))
                }
            };
        }
        step["state"] = json!(state);
        step["evidence"] = json!(evidence);
        step["changed_at"] = json!(self.now());
        step["changed_by"] = json!(by);
        self.publish_books(
            &mut books,
            by,
            &format!("{project} step {number} -> {state}"),
        )?;
        Ok(format!("{project} step {number} is {state}."))
    }

    /// Record or update accepted and planned units on one step.
    fn units(&self, command: &Command) -> Outcome<String> {
        let Command::Units {
            project,
            step: number,
            accepted,
            planned,
            source,
            provisional,
            evidence,
            by,
        } = command
        else {
            return refuse("not a units command");
        };
        if accepted.is_none() && planned.is_none() && source.is_none() && provisional.is_none() {
            return refuse(
                "give at least one of --accepted, --planned, --source, --provisional or --final",
            );
        }
        let mut books = self.books()?;
        let step = by_hand(books.project(project)?, *number)?;
        let here = format!("{project} step {number}");
        let before = |field: &str| step.get(field).and_then(Value::as_i64);
        let planned = match planned.or_else(|| before("units_planned")) {
            Some(planned) if (1..=MAX_UNITS).contains(&planned) => planned,
            _ => return refuse(format!("{here}: --planned must be 1..{MAX_UNITS}")),
        };
        let now_accepted = accepted.or_else(|| before("units_accepted")).unwrap_or(0);
        if !(0..=planned).contains(&now_accepted) {
            return refuse(format!(
                "{here}: accepted ({now_accepted}) must be 0..{planned}"
            ));
        }
        let source = source
            .clone()
            .unwrap_or_else(|| text(step, "units_source").to_string());
        short(&source, "--source")?;
        let provisional = provisional.unwrap_or_else(|| {
            step.get("units_provisional").and_then(Value::as_bool) == Some(true)
        });
        let given = evidence.is_some();
        let evidence = evidence
            .clone()
            .unwrap_or_else(|| text(step, "evidence").to_string());
        let evidence = evidence.trim();
        if given {
            check_evidence(evidence)?;
        } else if accepted.is_some() && now_accepted > 0 {
            return refuse(
                "accepted > 0 with --accepted needs --evidence (the clock or report that shows \
acceptance)",
            );
        }
        if now_accepted > 0 && evidence.is_empty() {
            return refuse(format!(
                "{here}: {now_accepted}/{planned} units needs --evidence"
            ));
        }
        let state = state_for(now_accepted, planned);
        step["state"] = json!(state);
        step["evidence"] = json!(evidence);
        step["units_accepted"] = json!(now_accepted);
        step["units_planned"] = json!(planned);
        step["units_provisional"] = json!(provisional);
        step["units_source"] = json!(source);
        step["changed_at"] = json!(self.now());
        step["changed_by"] = json!(by);
        self.publish_books(
            &mut books,
            by,
            &format!("{here} units {now_accepted}/{planned}"),
        )?;
        Ok(format!(
            "{here} is {state} ({now_accepted}/{planned} units)."
        ))
    }

    /// Change the line shown under a project's bar. It says, it does not count.
    fn note(&self, project: &str, said: &str, by: &str) -> Outcome<String> {
        let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
        if said.chars().count() > MAX_TEXT {
            return refuse(format!("--text is longer than {MAX_TEXT} characters"));
        }
        let mut books = self.books()?;
        let file = books.project(project)?;
        if text(file, "note") == said {
            return Ok(format!("{project}: the note already says that."));
        }
        file["note"] = json!(said);
        file["note_changed_at"] = json!(self.now());
        file["note_changed_by"] = json!(by);
        self.publish_books(&mut books, by, &format!("{project} note changed"))?;
        let what = if said.is_empty() {
            "removed"
        } else {
            "changed"
        };
        Ok(format!("{project}: the note is {what}."))
    }

    fn add_project(&self, command: &Command) -> Outcome<String> {
        let Command::AddProject {
            project,
            name,
            plan,
            note,
            steps,
            by,
            words,
        } = command
        else {
            return refuse("not an add-project command");
        };
        let mut books = self.books()?;
        if !is_project_id(project) {
            return refuse("a project id is lowercase letters, digits and hyphens");
        }
        if books.files.iter().any(|(id, _)| id == project) {
            return refuse(format!("{project} is already a project"));
        }
        if books.files.len() >= MAX_PROJECTS {
            return refuse(format!("the Office shows at most {MAX_PROJECTS} projects"));
        }
        let now = self.now();
        let mut file = json!({
            "schema": STEPS_SCHEMA, "project": project, "name": short(name, "--name")?,
            "status": "active", "note": note.as_deref().unwrap_or(""),
            "plan": plan.as_deref().unwrap_or(""), "steps": [],
        });
        for name in steps {
            add_step(&mut file, name, by, &now)?;
        }
        decided(&mut file, &now, by, words, "project added".to_string())?;
        books.files.push((project.clone(), file));
        self.publish_books(&mut books, by, &format!("added project {project}"))?;
        Ok(format!("Added {project} with {} steps.", steps.len()))
    }

    fn seed(&self, by: &str, words: &str) -> Outcome<String> {
        if self.store.resolve(REGISTER)?.is_some() {
            return refuse(format!(
                "{REGISTER} is already bound; seeding would replace it"
            ));
        }
        let Some(cid) = self.store.resolve(PROGRESS)? else {
            return refuse(format!("nothing is bound to {PROGRESS} to seed from"));
        };
        let before = self.store.read(&cid)?;
        let now = self.now();
        let (mut files, mut said) = (Files::new(), Vec::new());
        for measured in before["projects"].as_array().into_iter().flatten() {
            let at = before.get("measured_at").cloned().unwrap_or(json!(now));
            let keeper = before.get("keeper").cloned().unwrap_or(json!("seed"));
            let mut file = file_from(measured, &at, &keeper);
            let change = format!("seeded from the measurement {cid}");
            decided(&mut file, &now, by, words, change)?;
            let project = text(measured, "id").to_string();
            check_steps(&file, &project)?;
            if files.iter().any(|(id, _)| *id == project) {
                return refuse(format!("the measurement lists {project} twice"));
            }
            said.push(format!("{project} {}%", count(&file)["percent"]));
            files.push((project, file));
        }
        let register = self.new_register(&files, 1, by, &format!("seeded from {cid}"))?;
        self.commit(&files, &register, None)?;
        Ok(format!("Seeded: {}.", said.join(", ")))
    }

    /// Mend an old register whose step files the clean-up removed.
    ///
    /// A step file is rebuilt ONLY when the store says its clean-up removed it, from the
    /// measurement bound now, and only when that measurement was counted from exactly this
    /// register; the file says of itself that it was rebuilt and what was lost. Every other
    /// step file must be read and found good, and is carried over as it is. A file that
    /// cannot be read for any other reason stops the recovery with nothing changed: it may
    /// still be there, and rebuilding would replace it.
    fn recover(&self, by: &str, words: &str) -> Outcome<String> {
        let Some(held) = self.store.resolve(REGISTER)? else {
            return refuse(format!(
                "nothing is bound to {REGISTER}; there is nothing to recover (see `seed`)"
            ));
        };
        let register = self.store.read(&held)?;
        check_register(&register)?;
        if text(&register, "schema") != OLD_REGISTER_SCHEMA {
            return refuse(format!(
                "{REGISTER} already holds its step files; there is nothing to recover"
            ));
        }
        let measured_cid = self.store.resolve(PROGRESS)?;
        let entries = register["projects"].as_array().cloned().unwrap_or_default();
        let (mut files, mut lost) = (Files::new(), Vec::new());
        for entry in &entries {
            let (project, cid) = (text(entry, "id"), text(entry, "cid"));
            let file = if self.store.gone(cid) {
                lost.push(project.to_string());
                self.rebuilt(
                    project,
                    cid,
                    &register,
                    &held,
                    measured_cid.as_deref(),
                    by,
                    words,
                )?
            } else {
                let read = self.store.read(cid).and_then(|file| {
                    check_steps(&file, project)?;
                    Ok(file)
                });
                read.map_err(|error| {
                    Refused::Plain(format!(
                        "{project}: its step file was not removed by the store's cleanup, and it \
could not be used ({error}). Nothing was rebuilt and nothing was changed."
                    ))
                })?
            };
            files.push((project.to_string(), file));
        }
        let names = if lost.is_empty() {
            "none".to_string()
        } else {
            lost.join(", ")
        };
        let change =
            format!("recovered from register {held}; rebuilt from the measurement: {names}");
        let mended = self.new_register(&files, generation_of(&register) + 1, by, &change)?;
        self.commit(&files, &mended, Some(&held))?;
        let kept = files.len() - lost.len();
        Ok(format!(
            "Recovered: {} rebuilt from the measurement ({names}), {kept} carried over as they were.",
            lost.len()
        ))
    }

    /// A step file for `project` put together again from what the measurement says of it.
    #[allow(clippy::too_many_arguments)]
    fn rebuilt(
        &self,
        project: &str,
        lost: &str,
        register: &Value,
        held: &str,
        measured_cid: Option<&str>,
        by: &str,
        words: &str,
    ) -> Outcome<Value> {
        let Some(measured_cid) = measured_cid else {
            return refuse(format!(
                "step files are gone and nothing is bound to {PROGRESS} to rebuild them from"
            ));
        };
        let measurement = self.store.read(measured_cid)?;
        let same = [PROGRESS_SCHEMA, PROGRESS_SCHEMA_UNITS].contains(&text(&measurement, "schema"))
            && text(&measurement, "register") == held
            && measurement.get("generation") == register.get("generation");
        if !same {
            return refuse(format!(
                "{PROGRESS} was not counted from the register bound now, so the lost step files \
cannot be rebuilt from it; nothing was changed"
            ));
        }
        let listed = measurement["projects"].as_array().into_iter().flatten();
        let Some(said) = listed.into_iter().find(|p| text(p, "id") == project) else {
            return refuse(format!(
                "the measurement {measured_cid} does not hold {project}; it cannot be rebuilt from it"
            ));
        };
        let now = self.now();
        let at = measurement
            .get("measured_at")
            .cloned()
            .unwrap_or(json!(now));
        let mut file = file_from(
            said,
            &at,
            &json!("recover (rebuilt, not the original record)"),
        );
        file["rebuilt_from"] = json!(measured_cid);
        file["lost_file"] = json!(lost);
        let change = format!(
            "rebuilt from the measurement {measured_cid}: the step file {lost} was removed by the \
store's cleanup. Names, states and evidence are as measured. When and by whom each step was last \
changed, and the earlier decisions, were lost with the file."
        );
        decided(&mut file, &now, by, words, change)?;
        check_steps(&file, project)?;
        Ok(file)
    }

    /// The register and the steps, as text. Writes nothing.
    fn show(&self, only: Option<&str>) -> Outcome<String> {
        let books = self.books()?;
        let generation = generation_of(&books.register);
        let mut lines = vec![format!("register {} generation {generation}", books.held)];
        for (project, file) in &books.files {
            if only.is_some_and(|only| only != project) {
                continue;
            }
            let counts = count(file);
            let units = counts.get("units_planned").is_some();
            let far = match units {
                true => tenths_text(counts["percent_tenths"].as_u64().unwrap_or(0)),
                false => format!("{}%", counts["percent"]),
            };
            let extra = match units {
                true => format!(
                    ", {}/{} units",
                    counts["units_accepted"], counts["units_planned"]
                ),
                false => String::new(),
            };
            lines.push(format!(
                "{project}: {} [{}] {far} ({} done, {} partly, of {}{extra})",
                text(file, "name"),
                text(file, "status"),
                counts["done"],
                counts["partial"],
                counts["total"]
            ));
            lines.extend(steps_of(file).iter().map(step_line));
        }
        if let (Some(only), 1) = (only, lines.len()) {
            return refuse(format!("there is no project '{only}'"));
        }
        Ok(lines.join("\n"))
    }

    /// Is what is published what the register counts to? Writes nothing.
    fn check(&self) -> Outcome<String> {
        let books = self.books()?;
        let Some(bound) = self.said_before(PROGRESS)?.1 else {
            return refuse(format!(
                "{PROGRESS} is missing or unreadable; run `measure`"
            ));
        };
        let wanted = counted(&books.files, &books.register, &books.held);
        for (part, what) in [
            ("schema", "schema"),
            ("register", "register"),
            ("generation", "generation"),
            ("projects", "counted projects"),
        ] {
            if bound.get(part) != wanted.get(part) {
                return refuse(format!(
                    "{PROGRESS} is not what {REGISTER} counts to (its {what} differs); run `measure`"
                ));
            }
        }
        let generation = generation_of(&books.register);
        Ok(format!(
            "{PROGRESS} matches the register (generation {generation})."
        ))
    }
}

fn step_line(step: &Value) -> String {
    let units = units_of(step).map_or(String::new(), |(accepted, planned)| {
        let provisional = step.get("units_provisional") == Some(&Value::Bool(true));
        let provisional = if provisional { " provisional" } else { "" };
        format!(" [{accepted}/{planned}{provisional}]")
    });
    let counted = if step.get("auto").is_some() {
        " (counted)"
    } else {
        ""
    };
    format!(
        "  {:>2} {:<7} {}{units}{counted}",
        number_of(step),
        text(step, "state"),
        text(step, "name")
    )
}

/// A step file made from one project of a measurement.
fn file_from(measured: &Value, at: &Value, by: &Value) -> Value {
    let steps: Vec<Value> = measured["milestones"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|step| {
            let of = |field: &str| step.get(field).cloned().unwrap_or(Value::Null);
            let mut made = json!({
                "n": of("n"), "name": of("name"), "state": of("state"),
                "evidence": text(step, "evidence"), "changed_at": at, "changed_by": by,
            });
            carry_units(&mut made, step);
            made
        })
        .collect();
    let of = |field: &str| measured.get(field).cloned().unwrap_or(Value::Null);
    json!({
        "schema": STEPS_SCHEMA, "project": of("id"), "name": of("name"), "status": of("status"),
        "note": text(measured, "note"), "plan": text(measured, "source"), "steps": steps,
    })
}

/// Add a step that is not started; its number.
fn add_step(file: &mut Value, name: &str, by: &str, now: &str) -> Outcome<i64> {
    let steps = steps_of(file);
    if steps.len() >= MAX_STEPS {
        return refuse(format!(
            "the Office shows at most {MAX_STEPS} steps a project"
        ));
    }
    let number = steps.iter().map(number_of).max().unwrap_or(0) + 1;
    let step = json!({
        "n": number, "name": short(name, "--name")?, "state": "todo", "evidence": "",
        "changed_at": now, "changed_by": by,
    });
    if let Some(steps) = file["steps"].as_array_mut() {
        steps.push(step);
    }
    Ok(number)
}

/// Refuse evidence that is too long, or that cannot be looked up.
fn check_evidence(evidence: &str) -> Outcome<()> {
    if evidence.chars().count() > MAX_TEXT {
        return refuse(format!(
            "--evidence is longer than {MAX_TEXT} characters; cite the clock or the file"
        ));
    }
    if !evidence.is_empty() && !is_reference(evidence) {
        return refuse(
            "--evidence must start with a room clock like #175 or a file path like \
docs/REPORT.md, then any words",
        );
    }
    Ok(())
}

// ── The ways in ─────────────────────────────────────────────────────────────

/// One keeper at a time for a store: held for a whole read-check-write, on every platform.
fn turn<T>(mem: &MemCli, work: impl FnOnce(&Keeper<'_>) -> Outcome<T>) -> Outcome<T> {
    let cannot = |error: &dyn fmt::Display| {
        Refused::Plain(format!("cannot take the clock keeper's turn: {error}"))
    };
    let store = mem.store_dir().map_err(|error| cannot(&error))?;
    std::fs::create_dir_all(&store).map_err(|error| cannot(&error))?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(store.join(".clock-keeper.lock"))
        .map_err(|error| cannot(&error))?;
    lock.lock().map_err(|error| cannot(&error))?;
    let done = work(&Keeper {
        store: mem,
        max_bytes: MAX_BYTES,
    });
    let _ = lock.unlock();
    done
}

/// Record a change, then count and publish. What to say.
pub fn run(mem: &MemCli, command: &Command) -> Outcome<String> {
    turn(mem, |keeper| keeper.run(command))
}

/// The register and the steps, of every project or only one. Writes nothing.
pub fn show(mem: &MemCli, project: Option<&str>) -> Outcome<String> {
    turn(mem, |keeper| keeper.show(project))
}

/// Whether what is published matches the register. Writes nothing.
pub fn check(mem: &MemCli) -> Outcome<String> {
    turn(mem, |keeper| keeper.check())
}

/// Count, from the projects themselves, the steps the rules at `rules` name (a file, or a
/// folder of them), and publish if that changed anything. With `preview` nothing is
/// changed. What to say.
pub fn sync(mem: &MemCli, rules: &Path, preview: bool) -> Outcome<String> {
    turn(mem, |keeper| keeper.sync(rules, preview))
}
