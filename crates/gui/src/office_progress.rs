//! The Homestead Office's project progress (HOMESTEAD_OFFICE_PLAN.md, slice 8).
//!
//! The clock keeper (an agent) measures each project against its plan and binds
//! the result to the Concierge name `clock/progress`. This reads that one name and
//! hands the page a small, checked summary of it: nothing here writes, and no other
//! name is read.
//!
//! What the keeper wrote is a claim by an agent, not a verified fact. It is treated
//! as untrusted data: sizes are capped, every text is cut to a short length, only the
//! three known step states and two known project states pass, and the percentage
//! shown is worked out here from the counted steps, never taken from the file.

use super::*;

/// The one name this reads.
const PROGRESS_NAME: &str = "clock/progress";
/// Supported measurement schemas: legacy whole-percent and fractional unit-bearing.
const PROGRESS_SCHEMA: &str = "clock-progress/1";
const PROGRESS_SCHEMA_UNITS: &str = "clock-progress/2";
/// The largest measurement read, in bytes.
const MAX_BYTES: usize = 256 * 1024;
const MAX_PROJECTS: usize = 12;
const MAX_STEPS: usize = 40;
const MAX_TEXT: usize = 120;
const MAX_UNITS: u64 = 1_000_000;

/// `GET /api/coord/progress`: the keeper's latest measurement.
///
/// `state` is `ok` (with `projects`), `none` (nothing is bound to the name yet) or
/// `unreadable` (with `why`). A project the keeper wrote in a way that cannot be
/// counted is left out and counted in `skipped`.
pub(super) fn progress_response(mem: &MemCli) -> Response {
    Response::json(progress_json(mem).to_string())
}

fn progress_json(mem: &MemCli) -> serde_json::Value {
    match measurement(mem) {
        Ok(Some(measured)) => summary(&measured),
        Ok(None) => serde_json::json!({ "state": "none", "projects": [] }),
        Err(why) => unreadable(&why),
    }
}

fn unreadable(why: &str) -> serde_json::Value {
    serde_json::json!({ "state": "unreadable", "why": why, "projects": [] })
}

/// What is bound to the name, as JSON; `None` when nothing is.
fn measurement(mem: &MemCli) -> Result<Option<serde_json::Value>, String> {
    let record = match mem.get(&concierge_core::CidOrName::Name(PROGRESS_NAME.to_string())) {
        Ok(record) => record,
        Err(concierge_core::Error::NameUnbound(_)) => return Ok(None),
        Err(_) => return Err("the measurement could not be read from the store".to_string()),
    };
    let concierge_core::Record::Live { body_json, .. } = record else {
        return Err("the measurement was removed from the store".to_string());
    };
    let stored: serde_json::Value = serde_json::from_str(&body_json)
        .map_err(|_| "the stored record is not JSON".to_string())?;
    measured_in(stored.get("body").unwrap_or(&stored)).map(Some)
}

/// The measurement inside a stored record's body. The clock keeper stores it as a
/// blob holding the JSON text, and that is the only form checked end to end. The
/// other branch is defensive only: should a body that is not a blob ever be bound
/// to the name, it is read as the JSON itself under the same size limit. No store
/// operation is known to produce such a body carrying this schema.
fn measured_in(body: &serde_json::Value) -> Result<serde_json::Value, String> {
    if body.get("type").and_then(|kind| kind.as_str()) == Some("blob") {
        let bytes = blob_bytes(body)?;
        return serde_json::from_slice(&bytes)
            .map_err(|_| "the measurement is not JSON".to_string());
    }
    if body.to_string().len() > MAX_BYTES {
        return Err("the measurement is too large".to_string());
    }
    Ok(body.clone())
}

/// A stored blob's bytes (the store keeps them as a list of numbers).
fn blob_bytes(body: &serde_json::Value) -> Result<Vec<u8>, String> {
    let listed = body
        .get("bytes")
        .and_then(|bytes| bytes.as_array())
        .ok_or_else(|| "the measurement has no bytes".to_string())?;
    if listed.len() > MAX_BYTES {
        return Err("the measurement is too large".to_string());
    }
    listed
        .iter()
        .map(|byte| byte.as_u64().and_then(|byte| u8::try_from(byte).ok()))
        .collect::<Option<Vec<u8>>>()
        .ok_or_else(|| "the measurement's bytes are damaged".to_string())
}

fn summary(measured: &serde_json::Value) -> serde_json::Value {
    let allow_units = match measured.get("schema").and_then(|schema| schema.as_str()) {
        Some(PROGRESS_SCHEMA) => false,
        Some(PROGRESS_SCHEMA_UNITS) => true,
        _ => return unreadable("it is not a clock-progress/1 or clock-progress/2 measurement"),
    };
    let Some(listed) = measured
        .get("projects")
        .and_then(|projects| projects.as_array())
    else {
        return unreadable("it lists no projects");
    };
    let projects: Vec<serde_json::Value> = listed
        .iter()
        .take(MAX_PROJECTS)
        .filter_map(|listed_project| project(listed_project, allow_units))
        .collect();
    serde_json::json!({
        "state": "ok",
        "keeper": text(measured, "keeper"),
        "measured_at": text(measured, "measured_at"),
        "projects": projects,
        "skipped": listed.len() - projects.len(),
    })
}

struct StepUnits {
    accepted: u64,
    planned: u64,
    provisional: bool,
    source: String,
}

fn big_from_u64(v: u64) -> Vec<u32> {
    if v == 0 {
        return Vec::new();
    }
    let lo = v as u32;
    let hi = (v >> 32) as u32;
    if hi == 0 {
        vec![lo]
    } else {
        vec![lo, hi]
    }
}

fn big_mul_u64(digits: &mut Vec<u32>, factor: u64) {
    if factor == 0 || digits.is_empty() {
        digits.clear();
        return;
    }
    let mut carry: u128 = 0;
    let f = u128::from(factor);
    for d in digits.iter_mut() {
        let prod = u128::from(*d) * f + carry;
        *d = prod as u32;
        carry = prod >> 32;
    }
    while carry > 0 {
        digits.push(carry as u32);
        carry >>= 32;
    }
}

fn big_add_assign(dst: &mut Vec<u32>, src: &[u32]) {
    if src.is_empty() {
        return;
    }
    let max_len = dst.len().max(src.len());
    dst.resize(max_len, 0);
    let mut carry: u64 = 0;
    for (i, slot) in dst.iter_mut().enumerate() {
        let a = u64::from(*slot);
        let b = u64::from(*src.get(i).unwrap_or(&0));
        let sum = a + b + carry;
        *slot = sum as u32;
        carry = sum >> 32;
    }
    if carry > 0 {
        dst.push(carry as u32);
    }
}

fn big_cmp(a: &[u32], b: &[u32]) -> std::cmp::Ordering {
    a.len().cmp(&b.len()).then_with(|| {
        for i in (0..a.len()).rev() {
            match a[i].cmp(&b[i]) {
                std::cmp::Ordering::Equal => continue,
                ord => return ord,
            }
        }
        std::cmp::Ordering::Equal
    })
}

/// Exact sum of step fractions / step count in tenths (0..=1000), halves rounded up.
/// Uses arbitrary-precision limbs so up to MAX_STEPS=40 with MAX_UNITS=1_000_000 never overflows.
fn expected_tenths(steps: &[(String, &'static str, Option<StepUnits>)]) -> Option<u64> {
    if steps.is_empty() {
        return None;
    }
    let pairs: Vec<(u64, u64)> = steps
        .iter()
        .map(|(_, state, units)| match units {
            Some(u) => (u.accepted, u.planned),
            None => match *state {
                "done" => (1, 1),
                "partial" => (1, 2),
                _ => (0, 1),
            },
        })
        .collect();
    let mut prod_all = vec![1u32];
    for &(_, den) in &pairs {
        big_mul_u64(&mut prod_all, den);
    }
    let mut sum_num = Vec::new();
    for (i, &(num, _)) in pairs.iter().enumerate() {
        if num == 0 {
            continue;
        }
        let mut term = big_from_u64(num);
        for (j, &(_, den)) in pairs.iter().enumerate() {
            if i != j {
                big_mul_u64(&mut term, den);
            }
        }
        big_add_assign(&mut sum_num, &term);
    }
    let total_steps = u64::try_from(steps.len()).ok()?;
    let mut lhs = sum_num;
    big_mul_u64(&mut lhs, 2000);
    let mut half_bias = prod_all.clone();
    big_mul_u64(&mut half_bias, total_steps);
    big_add_assign(&mut lhs, &half_bias);

    let mut den = prod_all;
    big_mul_u64(&mut den, total_steps * 2);

    let (mut lo, mut hi) = (0u64, 1000u64);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let mut cand = den.clone();
        big_mul_u64(&mut cand, mid);
        if big_cmp(&cand, &lhs) != std::cmp::Ordering::Greater {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    Some(lo)
}

/// One project, counted from its steps; `None` when it cannot be counted or fails verification.
fn project(listed: &serde_json::Value, allow_units: bool) -> Option<serde_json::Value> {
    let name = text(listed, "name");
    let status = match listed.get("status").and_then(|status| status.as_str()) {
        Some("active") => "active",
        Some("paused") => "paused",
        _ => return None,
    };
    let steps = steps(listed)?;
    let count = |wanted: &str| {
        steps
            .iter()
            .filter(|(_, state, _)| *state == wanted)
            .count()
    };
    let (done, partial, total) = (count("done"), count("partial"), steps.len());
    if name.is_empty() || total == 0 {
        return None;
    }
    // A step partly done counts half in legacy mode; fractional steps average exact unit ratios.
    let legacy_percent = (200 * done + 100 * partial + total) / (2 * total);
    let has_units = steps.iter().any(|(_, _, units)| units.is_some());
    if has_units && !allow_units {
        return None;
    }
    let tenths = expected_tenths(&steps)?;
    let had_published_tenths = match listed.get("percent_tenths") {
        None => false,
        Some(value) => {
            if value.as_u64() != Some(tenths) {
                return None;
            }
            true
        }
    };
    if has_units || had_published_tenths {
        if let Some(published_percent) = listed.get("percent") {
            let pct = published_percent.as_f64().filter(|p| p.is_finite())?;
            if has_units {
                if (pct - (tenths as f64 / 10.0)).abs() > 1e-6 {
                    return None;
                }
            } else if (pct - legacy_percent as f64).abs() > 1e-6
                && (pct - (tenths as f64 / 10.0)).abs() > 1e-6
            {
                return None;
            }
        }
    }
    let mut sum_accepted: u64 = 0;
    let mut sum_planned: u64 = 0;
    if has_units {
        for (_, _, units) in &steps {
            if let Some(u) = units {
                sum_accepted = sum_accepted.checked_add(u.accepted)?;
                sum_planned = sum_planned.checked_add(u.planned)?;
            }
        }
        if let Some(ua) = listed.get("units_accepted") {
            if ua.as_u64() != Some(sum_accepted) {
                return None;
            }
        }
        if let Some(up) = listed.get("units_planned") {
            if up.as_u64() != Some(sum_planned) {
                return None;
            }
        }
    }
    let percent_val = if has_units {
        serde_json::json!(tenths as f64 / 10.0)
    } else {
        serde_json::json!(legacy_percent)
    };
    let percent_text = if has_units {
        format!("{}.{}", tenths / 10, tenths % 10)
    } else {
        format!("{legacy_percent}")
    };
    let mut out = serde_json::json!({
        "id": text(listed, "id"),
        "name": name,
        "status": status,
        "note": text(listed, "note"),
        "percent": percent_val,
        "percent_tenths": tenths,
        "percent_text": percent_text,
        "has_units": has_units,
        "done": done,
        "partial": partial,
        "total": total,
        "steps": steps
            .iter()
            .map(|(name, state, units)| {
                let mut item = serde_json::json!({ "name": name, "state": state });
                if let Some(u) = units {
                    let obj = item.as_object_mut().expect("step object");
                    obj.insert("units_accepted".to_string(), serde_json::json!(u.accepted));
                    obj.insert("units_planned".to_string(), serde_json::json!(u.planned));
                    obj.insert("units_provisional".to_string(), serde_json::json!(u.provisional));
                    obj.insert("units_source".to_string(), serde_json::json!(u.source));
                }
                item
            })
            .collect::<Vec<_>>(),
    });
    if has_units {
        let obj = out.as_object_mut().expect("project object");
        obj.insert(
            "units_accepted".to_string(),
            serde_json::json!(sum_accepted),
        );
        obj.insert("units_planned".to_string(), serde_json::json!(sum_planned));
    }
    Some(out)
}

/// A project's steps as (name, state, optional units); `None` when invalid or mismatched.
fn steps(listed: &serde_json::Value) -> Option<Vec<(String, &'static str, Option<StepUnits>)>> {
    let milestones = listed.get("milestones")?.as_array()?;
    if milestones.len() > MAX_STEPS {
        return None;
    }
    milestones
        .iter()
        .map(|step| {
            let state = match step.get("state")?.as_str()? {
                "done" => "done",
                "partial" => "partial",
                "todo" => "todo",
                _ => return None,
            };
            let has_unit_field = [
                "units_accepted",
                "units_planned",
                "units_provisional",
                "units_source",
            ]
            .iter()
            .any(|key| step.get(key).is_some());
            let units = if has_unit_field {
                let accepted = step.get("units_accepted")?.as_u64()?;
                let planned = step.get("units_planned")?.as_u64()?;
                if planned == 0 || planned > MAX_UNITS || accepted > planned {
                    return None;
                }
                let provisional = match step.get("units_provisional") {
                    None => false,
                    Some(v) => v.as_bool()?,
                };
                let raw_source = step.get("units_source")?.as_str()?;
                if raw_source.trim().is_empty() {
                    return None;
                }
                let source = text(step, "units_source");
                let expected_state = if accepted == 0 {
                    "todo"
                } else if accepted == planned {
                    "done"
                } else {
                    "partial"
                };
                if state != expected_state {
                    return None;
                }
                Some(StepUnits {
                    accepted,
                    planned,
                    provisional,
                    source,
                })
            } else {
                None
            };
            Some((text(step, "name"), state, units))
        })
        .collect()
}

/// A short text field: missing or not text is empty; long text is cut.
fn text(from: &serde_json::Value, field: &str) -> String {
    let whole = from
        .get(field)
        .and_then(|value| value.as_str())
        .unwrap_or("");
    let mut cut: String = whole.chars().take(MAX_TEXT).collect();
    if whole.chars().count() > MAX_TEXT {
        cut.push('…');
    }
    cut
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, MemCli) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mem = MemCli::new(dir.path());
        (dir, mem)
    }

    fn bind(mem: &MemCli, measured: &serde_json::Value) {
        let cid = mem
            .put_blob(measured.to_string().as_bytes(), "application/json")
            .expect("blob");
        mem.bind(PROGRESS_NAME, &cid).expect("bind");
    }

    fn step(state: &str) -> serde_json::Value {
        serde_json::json!({ "n": 1, "name": format!("TEST step {state}"), "state": state, "evidence": "TEST" })
    }

    fn a_project(name: &str, status: &str, states: &[&str]) -> serde_json::Value {
        serde_json::json!({
            "id": name.to_lowercase(), "name": name, "status": status, "note": "TEST note",
            "percent": 99, "done": 99, "partial": 99, "total": 99,
            "milestones": states.iter().map(|state| step(state)).collect::<Vec<_>>(),
        })
    }

    fn measured(projects: Vec<serde_json::Value>) -> serde_json::Value {
        serde_json::json!({
            "schema": PROGRESS_SCHEMA, "keeper": "clapp", "measured_at": "2026-12-14T17:29:00Z",
            "method": "TEST", "projects": projects,
        })
    }

    fn answer(mem: &MemCli) -> serde_json::Value {
        let response = handle(mem, "/api/coord/progress", "");
        assert_eq!(response.status, 200);
        assert!(!response.embeddable);
        serde_json::from_slice(&response.body).expect("json")
    }

    #[test]
    fn nothing_bound_is_none_and_not_an_error() {
        let (_dir, mem) = store();
        let got = answer(&mem);
        assert_eq!(got["state"], "none");
        assert_eq!(got["projects"].as_array().map(Vec::len), Some(0));
    }

    #[test]
    fn percent_is_counted_here_from_the_steps_not_taken_from_the_file() {
        let (_dir, mem) = store();
        bind(
            &mem,
            &measured(vec![
                a_project(
                    "TEST Office",
                    "active",
                    &["done", "done", "done", "done", "partial", "todo"],
                ),
                a_project(
                    "TEST School",
                    "paused",
                    &[
                        "done", "done", "partial", "partial", "todo", "todo", "todo", "todo",
                        "todo", "todo", "todo", "todo",
                    ],
                ),
                a_project("TEST Thirds", "active", &["done", "todo", "todo"]),
            ]),
        );
        let got = answer(&mem);
        assert_eq!(got["state"], "ok");
        assert_eq!(
            (got["keeper"].as_str(), got["skipped"].as_u64()),
            (Some("clapp"), Some(0))
        );
        let read = |n: usize, field: &str| got["projects"][n][field].as_u64();
        assert_eq!(
            (
                read(0, "percent"),
                read(0, "done"),
                read(0, "partial"),
                read(0, "total")
            ),
            (Some(75), Some(4), Some(1), Some(6))
        );
        assert_eq!(
            (read(1, "percent"), got["projects"][1]["status"].as_str()),
            (Some(25), Some("paused"))
        );
        assert_eq!(read(2, "percent"), Some(33));
        assert_eq!(got["projects"][0]["steps"][4]["state"], "partial");
        assert!(
            got["projects"][0].get("milestones").is_none()
                && got["projects"][0]["steps"][0].get("evidence").is_none()
        );
    }

    #[test]
    fn a_project_that_cannot_be_counted_is_left_out_and_said_so() {
        let (_dir, mem) = store();
        let mut no_steps = a_project("TEST No steps", "active", &[]);
        no_steps
            .as_object_mut()
            .expect("object")
            .remove("milestones");
        bind(
            &mem,
            &measured(vec![
                a_project("TEST Good", "active", &["done"]),
                a_project("TEST Odd state", "active", &["done", "finished"]),
                a_project("TEST Odd status", "abandoned", &["done"]),
                a_project("", "active", &["done"]),
                a_project("TEST Empty", "active", &[]),
                no_steps,
                a_project("TEST Too many", "active", &["todo"; MAX_STEPS + 1]),
            ]),
        );
        let got = answer(&mem);
        assert_eq!(
            (
                got["projects"].as_array().map(Vec::len),
                got["skipped"].as_u64()
            ),
            (Some(1), Some(6))
        );
        assert_eq!(got["projects"][0]["percent"], 100);
    }

    #[test]
    fn long_text_is_cut_and_extra_projects_are_dropped() {
        let (_dir, mem) = store();
        let long = "TEST ".repeat(100);
        let mut projects: Vec<_> = (0..MAX_PROJECTS + 3)
            .map(|n| a_project(&format!("TEST {n}"), "active", &["todo"]))
            .collect();
        projects[0]["name"] = serde_json::json!(long);
        projects[0]["note"] = serde_json::json!(long);
        bind(&mem, &measured(projects));
        let got = answer(&mem);
        assert_eq!(got["projects"].as_array().map(Vec::len), Some(MAX_PROJECTS));
        assert_eq!(got["skipped"], 3);
        for field in ["name", "note"] {
            assert_eq!(
                got["projects"][0][field]
                    .as_str()
                    .map(|text| text.chars().count()),
                Some(MAX_TEXT + 1),
                "{field}"
            );
        }
    }

    #[test]
    fn what_is_not_a_measurement_is_unreadable_with_a_reason() {
        let (_dir, mem) = store();
        let mut other_schema = measured(vec![]);
        other_schema["schema"] = serde_json::json!("clock-progress/9");
        let mut no_projects = measured(vec![]);
        no_projects
            .as_object_mut()
            .expect("object")
            .remove("projects");
        for (wrong, why) in [
            (other_schema, "clock-progress/1"),
            (no_projects, "no projects"),
            (serde_json::json!("TEST words"), "clock-progress/1"),
        ] {
            bind(&mem, &wrong);
            let got = answer(&mem);
            assert_eq!(got["state"], "unreadable", "{wrong}");
            assert!(
                got["why"].as_str().is_some_and(|said| said.contains(why)),
                "{got}"
            );
        }
        let cid = mem
            .put_blob(b"TEST not json \x7b", "application/json")
            .expect("blob");
        mem.bind(PROGRESS_NAME, &cid).expect("bind");
        assert_eq!(answer(&mem)["why"], "the measurement is not JSON");
        let cid = mem
            .put_blob(&vec![b' '; MAX_BYTES + 1], "application/json")
            .expect("blob");
        mem.bind(PROGRESS_NAME, &cid).expect("bind");
        assert_eq!(answer(&mem)["why"], "the measurement is too large");
    }

    #[test]
    fn a_measurement_stored_as_a_node_has_the_same_size_limit_as_a_blob() {
        let small = measured(vec![a_project("TEST Node", "active", &["done"])]);
        assert_eq!(
            summary(&measured_in(&small).expect("small node"))["projects"][0]["percent"],
            100
        );
        let mut large = measured(vec![]);
        large["method"] = serde_json::json!("x".repeat(MAX_BYTES));
        assert_eq!(
            measured_in(&large),
            Err("the measurement is too large".to_string())
        );
        let blob = serde_json::json!({ "type": "blob", "bytes": vec![32; MAX_BYTES + 1] });
        assert_eq!(
            measured_in(&blob),
            Err("the measurement is too large".to_string())
        );
    }

    #[test]
    fn reading_progress_writes_nothing_and_reads_no_other_name() {
        let (_dir, mem) = store();
        let other = mem
            .put_blob(
                measured(vec![a_project("TEST Other", "active", &["done"])])
                    .to_string()
                    .as_bytes(),
                "application/json",
            )
            .expect("blob");
        mem.bind("clock/other", &other).expect("bind");
        assert_eq!(answer(&mem)["state"], "none");
        assert!(mem.resolve(PROGRESS_NAME).is_err(), "asking binds nothing");
    }

    #[test]
    fn fractional_units_compute_tenths_and_refuse_mismatches() {
        let (_dir, mem) = store();
        let valid = serde_json::json!({
            "id": "school",
            "name": "TEST School",
            "status": "active",
            "note": "",
            "percent": 45.9,
            "percent_tenths": 459,
            "units_accepted": 11,
            "units_planned": 107,
            "milestones": [
                { "n": 1, "name": "S1", "state": "done", "evidence": "#1" },
                { "n": 2, "name": "S2", "state": "partial", "evidence": "#2",
                  "units_accepted": 2, "units_planned": 7, "units_provisional": false, "units_source": "PLAN.md" },
                { "n": 3, "name": "S3", "state": "partial", "evidence": "#3",
                  "units_accepted": 9, "units_planned": 100, "units_provisional": true, "units_source": "PLAN.md prov" }
            ]
        });
        let mut wrong_tenths = valid.clone();
        wrong_tenths["percent_tenths"] = serde_json::json!(460);
        let mut wrong_percent = valid.clone();
        wrong_percent["percent"] = serde_json::json!(46.0);
        let mut wrong_units_total = valid.clone();
        wrong_units_total["units_accepted"] = serde_json::json!(12);
        let mut bad_range = valid.clone();
        bad_range["milestones"][1]["units_accepted"] = serde_json::json!(8);
        let mut bad_state = valid.clone();
        bad_state["milestones"][1]["units_accepted"] = serde_json::json!(0);

        let mut valid_doc = measured(vec![
            valid,
            wrong_tenths,
            wrong_percent,
            wrong_units_total,
            bad_range,
            bad_state,
        ]);
        valid_doc["schema"] = serde_json::json!(PROGRESS_SCHEMA_UNITS);
        bind(&mem, &valid_doc);
        let got = answer(&mem);
        assert_eq!(got["state"], "ok");
        assert_eq!(got["projects"].as_array().map(Vec::len), Some(1));
        assert_eq!(got["skipped"], 5);
        let p = &got["projects"][0];
        assert_eq!(p["percent"], 45.9);
        assert_eq!(p["percent_tenths"], 459);
        assert_eq!(p["percent_text"], "45.9");
        assert_eq!(p["has_units"], true);
        assert_eq!(p["units_accepted"], 11);
        assert_eq!(p["units_planned"], 107);
        assert_eq!(p["steps"][2]["units_provisional"], true);
    }

    #[test]
    fn cku_r1_seven_large_prime_denominators_and_40_steps_exact() {
        let (_dir, mem) = store();
        let primes = [999983u64, 999979, 999961, 999959, 999953, 999931, 999917];
        let seven = serde_json::json!({
            "id": "primes7",
            "name": "TEST Primes 7",
            "status": "active",
            "note": "",
            "percent": 33.3,
            "percent_tenths": 333,
            "units_accepted": primes.iter().map(|p| p / 3).sum::<u64>(),
            "units_planned": primes.iter().sum::<u64>(),
            "milestones": primes.iter().enumerate().map(|(i, p)| serde_json::json!({
                "n": i + 1, "name": format!("P{}", i + 1), "state": "partial", "evidence": "#1",
                "units_accepted": p / 3, "units_planned": p, "units_provisional": false, "units_source": "PLAN.md"
            })).collect::<Vec<_>>()
        });
        let primes40: Vec<u64> = (0..MAX_STEPS)
            .map(|i| 999_000 + i as u64 * 17 + 1)
            .collect();
        let forty = serde_json::json!({
            "id": "steps40",
            "name": "TEST 40 Steps",
            "status": "active",
            "note": "",
            "milestones": primes40.iter().enumerate().map(|(i, p)| serde_json::json!({
                "n": i + 1, "name": format!("S{}", i + 1), "state": "partial", "evidence": "#2",
                "units_accepted": p / 2, "units_planned": p, "units_provisional": false, "units_source": "PLAN.md"
            })).collect::<Vec<_>>()
        });
        let mut doc = measured(vec![seven, forty]);
        doc["schema"] = serde_json::json!(PROGRESS_SCHEMA_UNITS);
        bind(&mem, &doc);
        let got = answer(&mem);
        assert_eq!(got["state"], "ok");
        assert_eq!(got["skipped"], 0);
        assert_eq!(got["projects"][0]["percent"], 33.3);
        assert_eq!(got["projects"][0]["percent_tenths"], 333);
        assert_eq!(got["projects"][1]["percent"], 50.0);
        assert_eq!(got["projects"][1]["percent_tenths"], 500);
    }

    #[test]
    fn cku_r2_schema_versioning_protects_old_readers_and_refuses_whitespace_source() {
        let (_dir, mem) = store();
        // Unit fields smuggled under clock-progress/1 are rejected.
        let smuggled = serde_json::json!({
            "id": "smuggled", "name": "TEST Smuggled", "status": "active", "note": "",
            "milestones": [
                { "n": 1, "name": "S1", "state": "partial", "evidence": "#1",
                  "units_accepted": 1, "units_planned": 10, "units_source": "PLAN.md" }
            ]
        });
        bind(&mem, &measured(vec![smuggled]));
        let got_v1 = answer(&mem);
        assert_eq!(
            (
                got_v1["projects"].as_array().map(Vec::len),
                got_v1["skipped"].as_u64()
            ),
            (Some(0), Some(1))
        );

        // Whitespace-only units_source is refused under clock-progress/2.
        let ws_source = serde_json::json!({
            "id": "ws", "name": "TEST Whitespace", "status": "active", "note": "",
            "milestones": [
                { "n": 1, "name": "S1", "state": "partial", "evidence": "#1",
                  "units_accepted": 1, "units_planned": 10, "units_source": "   " }
            ]
        });
        let two_steps = serde_json::json!({
            "id": "two", "name": "TEST Two", "status": "active", "note": "",
            "percent": 21.7, "percent_tenths": 217, "units_accepted": 2, "units_planned": 13,
            "milestones": [
                { "n": 1, "name": "S1", "state": "partial", "evidence": "#1",
                  "units_accepted": 1, "units_planned": 10, "units_source": "PLAN.md" },
                { "n": 2, "name": "S2", "state": "partial", "evidence": "#2",
                  "units_accepted": 1, "units_planned": 3, "units_source": "PLAN.md" }
            ]
        });
        let mut doc = measured(vec![ws_source, two_steps]);
        doc["schema"] = serde_json::json!(PROGRESS_SCHEMA_UNITS);
        bind(&mem, &doc);
        let got_v2 = answer(&mem);
        assert_eq!(
            (
                got_v2["projects"].as_array().map(Vec::len),
                got_v2["skipped"].as_u64()
            ),
            (Some(1), Some(1))
        );
        assert_eq!(got_v2["projects"][0]["percent"], 21.7);
        assert_eq!(got_v2["projects"][0]["percent_text"], "21.7");
    }

    #[test]
    fn cku_h1_raw_whitespace_units_source_rejected_before_truncation() {
        let (_dir, mem) = store();
        let make_project = |id: &str, source: String| {
            serde_json::json!({
                "id": id,
                "name": id,
                "status": "active",
                "note": "",
                "percent": 10.0,
                "percent_tenths": 100,
                "units_accepted": 1,
                "units_planned": 10,
                "milestones": [{
                    "n": 1,
                    "name": "S1",
                    "state": "partial",
                    "evidence": "#1",
                    "units_accepted": 1,
                    "units_planned": 10,
                    "units_source": source
                }]
            })
        };
        let mut doc = measured(vec![
            make_project("ws-120", " ".repeat(120)),
            make_project("ws-121", " ".repeat(121)),
            make_project("ws-200", " ".repeat(200)),
            make_project("ws-nbsp", "\u{00a0}".repeat(121)),
            make_project("valid-ctrl", "PLAN.md".to_string()),
        ]);
        doc["schema"] = serde_json::json!(PROGRESS_SCHEMA_UNITS);
        bind(&mem, &doc);
        let got = answer(&mem);
        assert_eq!(
            (
                got["projects"].as_array().map(Vec::len),
                got["skipped"].as_u64()
            ),
            (Some(1), Some(4))
        );
        assert_eq!(got["projects"][0]["id"], "valid-ctrl");
        assert_eq!(got["projects"][0]["percent"], 10.0);
        assert_eq!(got["projects"][0]["percent_text"], "10.0");
    }
}
