//! `clock …`: the clock keeper's commands (`concierge_core::clock`). Each one that
//! changes something also counts and publishes, so the Office shows it at once.

use super::*;

use concierge_core::clock::{self, Command};

const USAGE: &str = "usage: concierge-plugin clock <command>

  set PROJECT N todo|partial|done --by LABEL [--evidence TEXT]
  units PROJECT N [--accepted A] [--planned P] [--source TEXT] [--provisional|--final]
        [--evidence TEXT] --by LABEL
  note PROJECT --text TEXT --by LABEL          the line under the bar; \"\" removes it
  show [PROJECT]                               the steps; changes nothing
  check                                        is what is published what the steps count to?
  measure                                      count again; publishes only what differs
  sync [--rules FILE_OR_FOLDER] [--preview]    count the steps a rules file names from the
                                               project's own repository; without --rules,
                                               the store's clock-rules folder

The owner's decisions, each with --by LABEL --words \"the owner's own words\":
  status PROJECT active|paused
  add-project ID --name NAME [--plan TEXT] [--note TEXT] [--step NAME ...]
  add-step PROJECT --name NAME
  rename-step PROJECT N --name NAME
  drop-step PROJECT N
  seed                                         start from the measurement bound now
  recover                                      mend an old register whose files are gone

Evidence starts with something that can be looked up: a room clock (#175) or a file
(docs/REPORT.md), then any words. --by and --words are a record, not proof.";

/// What was typed after the command: words in order, and options by name.
#[derive(Debug, Default)]
struct Typed {
    words: Vec<String>,
    options: Vec<(String, String)>,
}

const SWITCHES: [&str; 3] = ["provisional", "final", "preview"];

impl Typed {
    fn read(args: &[String], allowed: &[&str]) -> Result<Self, String> {
        let mut typed = Self::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let Some(option) = arg.strip_prefix("--") else {
                typed.words.push(arg.clone());
                continue;
            };
            let (name, given) = match option.split_once('=') {
                Some((name, value)) => (name, Some(value.to_string())),
                None => (option, None),
            };
            if !allowed.contains(&name) {
                return Err(format!(
                    "`--{name}` does not belong to this command\n{USAGE}"
                ));
            }
            let value = match given {
                Some(value) => value,
                None if SWITCHES.contains(&name) => String::new(),
                None => args
                    .next()
                    .cloned()
                    .ok_or_else(|| format!("`--{name}` needs a value"))?,
            };
            if name != "step" && typed.option(name).is_some() {
                return Err(format!("`--{name}` is given twice"));
            }
            typed.options.push((name.to_string(), value));
        }
        Ok(typed)
    }

    fn option(&self, name: &str) -> Option<String> {
        let found = self.options.iter().find(|(held, _)| held == name);
        found.map(|(_, value)| value.clone())
    }

    fn needed(&self, name: &str) -> Result<String, String> {
        self.option(name)
            .ok_or_else(|| format!("`--{name}` is needed\n{USAGE}"))
    }

    fn number(&self, name: &str) -> Result<Option<i64>, String> {
        let number = self.option(name).map(|value| value.parse());
        number
            .transpose()
            .map_err(|_| format!("`--{name}` must be a whole number"))
    }

    /// Exactly `N` words.
    fn words<const N: usize>(&self) -> Result<[String; N], String> {
        let words = self.words.clone();
        words
            .try_into()
            .map_err(|_| format!("this command takes {N} words before its options\n{USAGE}"))
    }
}

fn step_number(word: &str) -> Result<i64, String> {
    word.parse()
        .map_err(|_| format!("`{word}` is not a step's number"))
}

/// The change `name` asks for; `None` when it is not one that changes something.
fn change(name: &str, rest: &[String]) -> Result<Option<Command>, String> {
    let owner = ["by", "words"];
    let typed = |more: &[&str]| Typed::read(rest, more);
    Ok(Some(match name {
        "set" => {
            let typed = typed(&["by", "evidence"])?;
            let [project, step, state] = typed.words()?;
            Command::Set {
                project,
                step: step_number(&step)?,
                state,
                evidence: typed.option("evidence"),
                by: typed.needed("by")?,
            }
        }
        "units" => {
            let typed = typed(&[
                "by",
                "accepted",
                "planned",
                "source",
                "provisional",
                "final",
                "evidence",
            ])?;
            let [project, step] = typed.words()?;
            let (provisional, last) = (typed.option("provisional"), typed.option("final"));
            if provisional.is_some() && last.is_some() {
                return Err("give --provisional or --final, not both".to_string());
            }
            Command::Units {
                project,
                step: step_number(&step)?,
                accepted: typed.number("accepted")?,
                planned: typed.number("planned")?,
                source: typed.option("source"),
                provisional: provisional.map(|_| true).or(last.map(|_| false)),
                evidence: typed.option("evidence"),
                by: typed.needed("by")?,
            }
        }
        "note" => {
            let typed = typed(&["by", "text"])?;
            let [project] = typed.words()?;
            Command::Note {
                project,
                text: typed.needed("text")?,
                by: typed.needed("by")?,
            }
        }
        "status" => {
            let typed = typed(&owner)?;
            let [project, status] = typed.words()?;
            Command::Status {
                project,
                status,
                by: typed.needed("by")?,
                words: typed.needed("words")?,
            }
        }
        "add-project" => {
            let typed = typed(&["by", "words", "name", "plan", "note", "step"])?;
            let [project] = typed.words()?;
            let steps = typed.options.iter().filter(|(name, _)| name == "step");
            Command::AddProject {
                project,
                name: typed.needed("name")?,
                plan: typed.option("plan"),
                note: typed.option("note"),
                steps: steps.map(|(_, step)| step.clone()).collect(),
                by: typed.needed("by")?,
                words: typed.needed("words")?,
            }
        }
        "add-step" => {
            let typed = typed(&["by", "words", "name"])?;
            let [project] = typed.words()?;
            Command::AddStep {
                project,
                name: typed.needed("name")?,
                by: typed.needed("by")?,
                words: typed.needed("words")?,
            }
        }
        "rename-step" => {
            let typed = typed(&["by", "words", "name"])?;
            let [project, step] = typed.words()?;
            Command::RenameStep {
                project,
                step: step_number(&step)?,
                name: typed.needed("name")?,
                by: typed.needed("by")?,
                words: typed.needed("words")?,
            }
        }
        "drop-step" => {
            let typed = typed(&owner)?;
            let [project, step] = typed.words()?;
            Command::DropStep {
                project,
                step: step_number(&step)?,
                by: typed.needed("by")?,
                words: typed.needed("words")?,
            }
        }
        "seed" | "recover" => {
            let typed = typed(&owner)?;
            let [] = typed.words()?;
            let (by, words) = (typed.needed("by")?, typed.needed("words")?);
            match name {
                "seed" => Command::Seed { by, words },
                _ => Command::Recover { by, words },
            }
        }
        "measure" => {
            let [] = typed(&[])?.words()?;
            Command::Measure
        }
        _ => return Ok(None),
    }))
}

fn clock(mem: &MemCli, args: &[String]) -> Result<String, String> {
    let Some((name, rest)) = args.split_first() else {
        return Err(USAGE.to_string());
    };
    if let Some(command) = change(name, rest)? {
        return clock::run(mem, &command).map_err(|error| error.to_string());
    }
    let done = match name.as_str() {
        "show" => match Typed::read(rest, &[])?.words.as_slice() {
            [] => clock::show(mem, None),
            [project] => clock::show(mem, Some(project)),
            _ => return Err(USAGE.to_string()),
        },
        "check" => {
            let [] = Typed::read(rest, &[])?.words()?;
            clock::check(mem)
        }
        "sync" => {
            let typed = Typed::read(rest, &["rules", "preview"])?;
            let [] = typed.words()?;
            let rules = match typed.option("rules") {
                Some(rules) => PathBuf::from(rules),
                None => mem
                    .store_dir()
                    .map_err(|error| error.to_string())?
                    .join(clock::RULES_FOLDER),
            };
            clock::sync(mem, &rules, typed.option("preview").is_some())
        }
        "help" | "--help" | "-h" => return Ok(USAGE.to_string()),
        other => return Err(format!("unknown clock command: {other}\n{USAGE}")),
    };
    done.map_err(|error| error.to_string())
}

/// `clock <command>`.
pub(super) fn cmd_clock(args: &[String]) -> ExitCode {
    match clock(&MemCli::new(workdir()), args.get(1..).unwrap_or(&[])) {
        Ok(said) => {
            println!("{said}");
            ExitCode::SUCCESS
        }
        Err(why) => {
            eprintln!("clock keeper: {why}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(mem: &MemCli, line: &[&str]) -> Result<String, String> {
        let args: Vec<String> = line.iter().map(ToString::to_string).collect();
        clock(mem, &args)
    }

    #[test]
    fn a_project_is_started_changed_and_shown_from_the_command_line() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mem = MemCli::new(dir.path());
        let measured = serde_json::json!({ "schema": "clock-progress/1", "projects": [
            { "id": "office", "name": "TEST office", "status": "active", "milestones": [
                { "n": 1, "name": "TEST one", "state": "todo" },
                { "n": 2, "name": "TEST two", "state": "todo" } ] } ] });
        let cid = mem
            .put_blob(measured.to_string().as_bytes(), "application/json")
            .expect("blob");
        mem.bind(clock::PROGRESS, &cid).expect("bind");
        let owner = ["--by", "t", "--words", "TEST yes"];
        let with = |line: &[&'static str]| [line, owner.as_slice()].concat();

        said(&mem, &with(&["seed"])).expect("seed");
        let set = [
            "set",
            "office",
            "1",
            "done",
            "--by=t",
            "--evidence",
            "#1 TEST",
        ];
        assert!(said(&mem, &set).expect("set").contains("published"));
        let units = [
            "units",
            "office",
            "2",
            "--planned",
            "4",
            "--accepted",
            "1",
            "--source",
            "P.md",
        ];
        let units = [
            units.as_slice(),
            &["--provisional", "--evidence", "#2", "--by", "t"],
        ]
        .concat();
        assert!(said(&mem, &units).expect("units").contains("(1/4 units)"));
        said(&mem, &with(&["add-step", "office", "--name", "TEST three"])).expect("add");
        let show = said(&mem, &["show", "office"]).expect("show");
        assert!(show.contains("41.7%"), "{show}");
        assert!(show.contains("TEST two [1/4 provisional]"), "{show}");
        assert!(said(&mem, &["check"]).expect("check").contains("matches"));
    }

    #[test]
    fn what_was_mistyped_is_refused_and_says_how() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mem = MemCli::new(dir.path());
        for (line, why) in [
            (vec![], "usage"),
            (vec!["sett"], "unknown clock command"),
            (vec!["set", "office", "1", "done"], "`--by` is needed"),
            (
                vec!["set", "office", "one", "done", "--by", "t"],
                "not a step's number",
            ),
            (vec!["set", "office", "1", "--by", "t"], "takes 3 words"),
            (vec!["set", "office", "1", "done", "--by"], "needs a value"),
            (
                vec!["set", "a", "1", "done", "--by", "t", "--by", "u"],
                "given twice",
            ),
            (
                vec!["set", "a", "1", "done", "--by", "t", "--words", "x"],
                "does not belong",
            ),
            (
                vec!["units", "a", "1", "--by", "t", "--planned", "x"],
                "whole number",
            ),
            (
                vec!["units", "a", "1", "--by", "t", "--final", "--provisional"],
                "not both",
            ),
            (vec!["seed", "--by", "t"], "`--words` is needed"),
        ] {
            let refused = said(&mem, &line).expect_err("refused");
            assert!(refused.contains(why), "{line:?}: {refused}");
        }
    }
}
