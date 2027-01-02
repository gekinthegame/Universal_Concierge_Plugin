//! Runs the clock keeper while the window's server is open, so project progress follows
//! the projects themselves and nobody has to remember to record it.
//!
//! It does nothing until the owner puts a rules file in the store's `clock-rules` folder
//! (see `docs/clock-keeper.md`). The keeper reads the project's git repository, never
//! writes to it, and publishes only when its count changed. Why it could not count is
//! kept under `clock/health`, which the Office shows.

use super::*;
use concierge_core::clock;

/// Before the store's clean-up, which starts two minutes after launch and holds up writes.
const FIRST_RUN: Duration = Duration::from_secs(15);
const EVERY: Duration = Duration::from_secs(120);

pub(super) fn spawn(mem: MemCli) {
    std::thread::spawn(move || {
        std::thread::sleep(FIRST_RUN);
        let mut said = String::new();
        loop {
            let why = count(&mem).err().unwrap_or_default();
            if why != said && !why.is_empty() {
                eprintln!("clock keeper: {why}");
            }
            said = why;
            std::thread::sleep(EVERY);
        }
    });
}

/// Count by the store's rules, if it has any. True when it counted.
fn count(mem: &MemCli) -> Result<bool, String> {
    let store = mem.store_dir().map_err(|error| error.to_string())?;
    let rules = store.join(clock::RULES_FOLDER);
    let has_rules = std::fs::read_dir(&rules).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
    });
    if !has_rules {
        return Ok(false);
    }
    clock::sync(mem, &rules, false)
        .map(|_| true)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_rules_nothing_is_written_or_run() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mem = MemCli::new(dir.path());
        assert_eq!(count(&mem), Ok(false));
        assert_eq!(std::fs::read_dir(dir.path()).expect("list").count(), 0);
    }

    #[test]
    fn with_rules_it_counts_and_what_went_wrong_is_kept_for_the_office() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mem = MemCli::new(dir.path());
        let rules = mem.store_dir().expect("store").join(clock::RULES_FOLDER);
        std::fs::create_dir_all(&rules).expect("rules");
        std::fs::write(rules.join("test.json"), "{}").expect("rule");
        let why = count(&mem).expect_err("not a rules file");
        assert!(why.contains("not a clock-rules/1 file"), "{why}");
        let health = mem.resolve(clock::HEALTH);
        assert!(health.is_ok(), "the reason is kept in the store");
    }
}
