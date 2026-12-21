//! `coord mail`, `coord wait` and `coord told`: telling an agent it has mail in a
//! project room (AGENT_COORDINATION_PROPOSAL.md, step 2).
//!
//! A notice holds a count, the room and the senders' labels, never message text,
//! and no command here moves a reading position: the agent reads its mail through
//! `concierge_msg_inbox`. `coord wait` is for a harness that starts an agent's
//! turn when a background command ends; it is asked for one named room.
//!
//! A notice is remembered as given only after it went out. `mail --new` and
//! `wait` write the notice and then remember it; if the writing fails they
//! remember nothing and say so, and the notice is given again next time. A caller
//! that passes the notice on itself asks with `--hold`, which remembers nothing,
//! and confirms with `coord told` once its own reader has the notice.

use super::*;

// The Telegram way in's commands are `coord` commands too, and live beside these.
#[path = "telegram_commands.rs"]
mod telegram_commands;

use std::io::Write;
use std::time::{Duration, Instant};

use concierge_core::coordination::{check_room, is_label, OWNER};
use concierge_core::{mail_notice, RoomMail};

const USAGE: &str =
    "usage: concierge-plugin coord mail --agent <label> [--room coord/<project>] [--new [--hold]] [--json]
       concierge-plugin coord wait --agent <label> --room coord/<project> [--timeout <seconds>]
       concierge-plugin coord told --agent <label> --room coord/<project> --cid <message id>";
/// How often a waiting process looks at the room.
const LOOK_EVERY: Duration = Duration::from_secs(2);
/// The exit code of `coord wait` when its `--timeout` passes with no new mail.
const NOTHING_CAME: u8 = 3;
/// The exit code when a notice could not be written out. Nothing is remembered
/// as given, so the same notice comes again.
const NOT_DELIVERED: u8 = 4;

/// `coord <mail|wait|told> …`
pub(super) fn cmd_coord(args: &[String]) -> ExitCode {
    if let Some(code) = telegram_commands::cmd_coord_telegram(args) {
        return code;
    }
    let command = match Command::read(args) {
        Ok(command) => command,
        Err(why) => {
            eprintln!("{why}");
            return ExitCode::from(2);
        }
    };
    let mem = MemCli::new(workdir());
    match command.run(&mem, LOOK_EVERY) {
        Ok(said) => ExitCode::from(deliver(said, &mem, &mut std::io::stdout())),
        Err(why) => {
            eprintln!("{why}");
            ExitCode::from(2)
        }
    }
}

/// Write the answer out, and only then remember a notice as given. Returns the
/// exit code.
fn deliver(said: Said, mem: &MemCli, out: &mut impl Write) -> u8 {
    let (words, news, code) = match said {
        Said::Words(words) => (words, Vec::new(), 0),
        Said::News(words, news) => (words, news, 0),
        Said::NothingCame(words) => (words, Vec::new(), NOTHING_CAME),
    };
    let written = match words.is_empty() {
        true => Ok(()),
        false => writeln!(out, "{words}").and_then(|()| out.flush()),
    };
    if let Err(e) = written {
        eprintln!(
            "coord: the answer could not be written ({}); nothing was remembered as told, so a notice will be given again",
            e.kind()
        );
        return NOT_DELIVERED;
    }
    for mail in &news {
        if let Err(e) = mem.coord_mail_told(&mail.agent, &mail.room, &mail.newest_cid) {
            eprintln!("coord: the notice was given but could not be remembered, so it may be given again: {e}");
        }
    }
    code
}

/// What a command answers with.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Said {
    /// Printed when it is not empty; the command succeeded.
    Words(String),
    /// A notice, and the mail it is about: remembered as told once it is written.
    News(String, Vec<RoomMail>),
    /// `coord wait` reached its time limit.
    NothingCame(String),
}

/// One `coord` command, checked in full before the store is opened.
#[derive(Debug)]
pub(super) enum Command {
    Mail(Asked),
    Wait(Asked, Option<Duration>),
    Told(Asked, String),
}

impl Command {
    pub(super) fn read(args: &[String]) -> Result<Self, String> {
        let given = args.get(2..).unwrap_or(&[]);
        match args.get(1).map(String::as_str) {
            Some("mail") => {
                let options = Options::read(
                    given,
                    &["--agent", "--room"],
                    &["--new", "--hold", "--json"],
                )?;
                let asked = Asked::read(&options)?;
                if asked.hold && !asked.only_news {
                    return Err("--hold goes with --new".to_string());
                }
                Ok(Self::Mail(asked))
            }
            Some("wait") => {
                let options = Options::read(given, &["--agent", "--room", "--timeout"], &[])?;
                let asked = Asked::read(&options)?;
                if asked.room.is_none() {
                    return Err(WAIT_NEEDS_ROOM.to_string());
                }
                Ok(Self::Wait(asked, wait_limit(&options)?))
            }
            Some("told") => {
                let options = Options::read(given, &["--agent", "--room", "--cid"], &[])?;
                let asked = Asked::read(&options)?;
                let cid = options.value("--cid").ok_or(USAGE)?.to_string();
                if asked.room.is_none() {
                    return Err(USAGE.to_string());
                }
                Ok(Self::Told(asked, cid))
            }
            _ => Err(format!("{USAGE}\n{}", telegram_commands::USAGE)),
        }
    }

    fn run(&self, mem: &MemCli, pause: Duration) -> Result<Said, String> {
        match self {
            Self::Mail(asked) => asked.mail(mem),
            Self::Wait(asked, limit) => asked.wait(mem, *limit, pause),
            Self::Told(asked, cid) => asked.told(mem, cid),
        }
    }
}

const WAIT_NEEDS_ROOM: &str =
    "coord wait needs --room coord/<project>: an agent is woken only for a room it was asked to watch";

/// The options of one command: each one known to it, given once, and with its
/// value when it takes one.
struct Options<'a> {
    values: Vec<(&'a str, &'a str)>,
    switches: Vec<&'a str>,
}

impl<'a> Options<'a> {
    fn read(given: &'a [String], with_value: &[&str], switches: &[&str]) -> Result<Self, String> {
        let mut options = Self {
            values: Vec::new(),
            switches: Vec::new(),
        };
        let mut rest = given.iter().map(String::as_str);
        while let Some(name) = rest.next() {
            if options.has(name) {
                return Err(format!("{name} is given twice\n{USAGE}"));
            }
            if switches.contains(&name) {
                options.switches.push(name);
            } else if with_value.contains(&name) {
                match rest.next() {
                    Some(value) if !value.is_empty() && !value.starts_with("--") => {
                        options.values.push((name, value));
                    }
                    _ => return Err(format!("{name} needs a value\n{USAGE}")),
                }
            } else {
                return Err(format!(
                    "`{name}` is not an option of this command\n{USAGE}"
                ));
            }
        }
        Ok(options)
    }

    fn has(&self, name: &str) -> bool {
        self.switches.contains(&name) || self.values.iter().any(|(n, _)| *n == name)
    }

    fn value(&self, name: &str) -> Option<&'a str> {
        self.values
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| *v)
    }
}

/// What the caller asked for.
#[derive(Debug)]
pub(super) struct Asked {
    agent: String,
    room: Option<String>,
    only_news: bool,
    hold: bool,
    json: bool,
}

impl Asked {
    fn read(options: &Options) -> Result<Self, String> {
        let agent = options.value("--agent").ok_or(USAGE)?.to_string();
        if !is_label(&agent) && agent != OWNER {
            return Err(format!(
                "--agent must be an agent label (lowercase letters, digits, hyphens) or `{OWNER}`, got `{agent}`"
            ));
        }
        let room = options.value("--room").map(str::to_string);
        if let Some(room) = &room {
            check_room(room)?;
        }
        Ok(Self {
            agent,
            room,
            only_news: options.has("--new"),
            hold: options.has("--hold"),
            json: options.has("--json"),
        })
    }

    /// `coord mail`: what waits for the agent, or with `--new` only what it has
    /// not been told about yet (and nothing at all when there is no news, so a
    /// hook can print the answer as it is). With `--json` the answer also holds
    /// the notice as `notice`.
    pub(super) fn mail(&self, mem: &MemCli) -> Result<Said, String> {
        let room = self.room.as_deref();
        let mail = if self.only_news {
            mem.coord_mail_news(&self.agent, room)
        } else {
            mem.coord_mail(&self.agent, room)
        }
        .map_err(|e| format!("coord mail failed: {e}"))?;
        let words = if self.json {
            let said = mail_notice(&self.agent, &mail);
            serde_json::json!({ "agent": self.agent, "mail": mail, "notice": said }).to_string()
        } else if mail.is_empty() && !self.only_news {
            format!("No unread mail for {}.", self.agent)
        } else {
            mail_notice(&self.agent, &mail)
        };
        match self.only_news && !self.hold {
            true => Ok(Said::News(words, mail)),
            false => Ok(Said::Words(words)),
        }
    }

    /// `coord told`: the caller's own reader has the notice for this room up to
    /// this message.
    fn told(&self, mem: &MemCli, cid: &str) -> Result<Said, String> {
        let room = self.room.as_deref().ok_or(USAGE)?;
        mem.coord_mail_told(&self.agent, room, cid)
            .map_err(|e| format!("coord told failed: {e}"))?;
        Ok(Said::Words(String::new()))
    }

    /// `coord wait`: return when the named room holds mail the agent has not been
    /// told about, looking again every `pause`. The room is read in full only
    /// when its newest message has changed.
    pub(super) fn wait(
        &self,
        mem: &MemCli,
        limit: Option<Duration>,
        pause: Duration,
    ) -> Result<Said, String> {
        let room = self.room.as_deref().ok_or(WAIT_NEEDS_ROOM)?;
        let failed = |e: concierge_core::Error| format!("coord wait failed: {e}");
        let started = Instant::now();
        let mut seen_head = None;
        loop {
            let head = mem.coord_room_head(room).map_err(failed)?;
            if seen_head.as_ref() != Some(&head) {
                let news = mem
                    .coord_mail_news(&self.agent, Some(room))
                    .map_err(failed)?;
                if !news.is_empty() {
                    return Ok(Said::News(mail_notice(&self.agent, &news), news));
                }
                seen_head = Some(head);
            }
            if limit.is_some_and(|limit| started.elapsed() >= limit) {
                return Ok(Said::NothingCame(format!(
                    "No new mail for {} in {room} within the time asked for.",
                    self.agent
                )));
            }
            std::thread::sleep(pause);
        }
    }
}

fn wait_limit(options: &Options) -> Result<Option<Duration>, String> {
    match options.value("--timeout") {
        None => Ok(None),
        Some(text) => text
            .parse::<u64>()
            .map(|seconds| Some(Duration::from_secs(seconds)))
            .map_err(|_| "--timeout must be a whole number of seconds".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use concierge_core::coordination::PAYLOAD_VERSION;
    use concierge_core::AgentMessage;

    const ROOM: &str = "coord/test-project";

    fn store() -> (tempfile::TempDir, MemCli) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mem = MemCli::new(dir.path());
        (dir, mem)
    }

    fn send(mem: &MemCli, from: &str, to: &str, kind: &str, body: &str) {
        let message = AgentMessage {
            v: PAYLOAD_VERSION,
            from: from.to_string(),
            to: vec![to.to_string()],
            kind: kind.to_string(),
            reply_to: None,
            body: body.to_string(),
        };
        mem.coord_send(ROOM, &message).expect("send");
    }

    fn command(words: &str) -> Result<Command, String> {
        let args: Vec<String> = words.split(' ').map(str::to_string).collect();
        Command::read(&args)
    }

    fn asked(words: &str) -> Asked {
        match command(words).expect(words) {
            Command::Mail(asked) | Command::Wait(asked, _) | Command::Told(asked, _) => asked,
        }
    }

    /// The answer as it is written out, with a notice remembered as given.
    fn given(mem: &MemCli, said: Result<Said, String>) -> String {
        let mut out = Vec::new();
        assert_eq!(deliver(said.expect("answered"), mem, &mut out), 0);
        String::from_utf8(out).expect("text").trim_end().to_string()
    }

    /// A reader that has gone away.
    struct Gone;
    impl Write for Gone {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_bad_label_or_room_is_refused_before_the_store_is_opened() {
        for bad in [
            "coord",
            "coord post",
            "coord mail",
            "coord mail --agent Not-A-Label",
            "coord mail --agent auditor-1 --room conservation",
            "coord mail --agent auditor-1 --room coord/../x",
            "coord wait --agent auditor-1",
            "coord told --agent auditor-1 --room coord/test-project",
            "coord told --agent auditor-1 --cid bafyexample",
        ] {
            assert!(command(bad).is_err(), "{bad}");
        }
        assert!(command("coord mail --agent owner --room coord/test-project").is_ok());
        assert!(
            command("coord told --agent owner --room coord/test-project --cid bafyexample").is_ok()
        );
    }

    /// C50-M2: an option with its value missing, one the command does not have,
    /// or one given twice is refused; none of them changes what the command does.
    #[test]
    fn a_missing_value_an_unknown_option_or_a_repeat_is_refused() {
        for bad in [
            "coord mail --agent auditor-1 --room",
            "coord mail --agent",
            "coord mail --agent auditor-1 --room --new",
            "coord mail --room coord/test-project --agent",
            "coord wait --agent auditor-1 --room coord/test-project --timeout",
            "coord wait --agent auditor-1 --room coord/test-project --timeout --json",
            "coord wait --agent auditor-1 --room coord/test-project --timeout soon",
            "coord wait --agent auditor-1 --room coord/test-project --timeout -1",
            "coord told --agent auditor-1 --room coord/test-project --cid",
            "coord mail --agent auditor-1 --rooom coord/test-project",
            "coord mail --agent auditor-1 --timeout 5",
            "coord mail --agent auditor-1 extra",
            "coord wait --agent auditor-1 --room coord/test-project --new",
            "coord mail --agent auditor-1 --agent builder-1",
            "coord mail --agent auditor-1 --new --new",
            "coord mail --agent auditor-1 --hold",
            "coord mail --agent auditor-1 ",
        ] {
            assert!(command(bad).is_err(), "{bad}");
        }
        let limit = |words: &str| match command(words) {
            Ok(Command::Wait(_, limit)) => limit,
            other => panic!("{words}: {other:?}"),
        };
        let watch = "coord wait --agent auditor-1 --room coord/test-project";
        assert_eq!(limit(watch), None);
        assert_eq!(
            limit(&format!("{watch} --timeout 30")),
            Some(Duration::from_secs(30))
        );
    }

    #[test]
    fn mail_says_how_many_where_and_from_whom_and_never_the_text() {
        let (_dir, mem) = store();
        let all = asked("coord mail --agent auditor-1");
        assert_eq!(given(&mem, all.mail(&mem)), "No unread mail for auditor-1.");

        let secret = "TEST the body must not be in a notice";
        send(&mem, "builder-1", "auditor-1", "handoff", secret);
        send(&mem, "artist-1", "*", "question", secret);
        mem.post_message(ROOM, secret).expect("post");
        let said = given(&mem, all.mail(&mem));
        assert!(
            said.starts_with(
                "Concierge mail for auditor-1: 3 unread in coord/test-project, from artist-1 and builder-1 (newest #3, 1 asking for the owner)."
            ),
            "{said}"
        );
        assert!(said.contains("concierge_msg_inbox") && said.contains("never authorizes"));
        assert!(!said.contains("TEST"), "{said}");
        // Asking again says the same: plain `mail` remembers nothing.
        assert_eq!(given(&mem, all.mail(&mem)), said);

        let json = asked("coord mail --agent auditor-1 --json");
        let listed: serde_json::Value =
            serde_json::from_str(&given(&mem, json.mail(&mem))).unwrap();
        assert_eq!(listed["mail"][0]["unread"], 3);
        assert_eq!(listed["mail"][0]["room"], ROOM);
        assert_eq!(listed["notice"], said.as_str());
        assert!(!listed.to_string().contains("TEST"));
    }

    #[test]
    fn news_is_said_once_and_is_silent_when_there_is_none() {
        let (_dir, mem) = store();
        let news = asked("coord mail --agent auditor-1 --new");
        assert_eq!(given(&mem, news.mail(&mem)), "");
        send(&mem, "builder-1", "auditor-1", "handoff", "TEST 1");
        assert!(
            given(&mem, news.mail(&mem)).contains("1 unread in coord/test-project, from builder-1")
        );
        assert_eq!(given(&mem, news.mail(&mem)), "");
        send(&mem, "builder-1", "auditor-1", "note", "TEST 2");
        assert!(given(&mem, news.mail(&mem)).contains("2 unread"));
        assert_eq!(given(&mem, news.mail(&mem)), "");
    }

    /// C50-M1: a notice whose writing failed is not remembered as given.
    #[test]
    fn a_notice_that_could_not_be_written_is_given_again() {
        let (_dir, mem) = store();
        let news = asked("coord mail --agent auditor-1 --new");
        let watch = asked("coord wait --agent auditor-1 --room coord/test-project");
        let pause = Duration::from_millis(20);
        send(&mem, "builder-1", "auditor-1", "handoff", "TEST 1");

        let lost = news.mail(&mem).expect("answered");
        assert_eq!(deliver(lost, &mem, &mut Gone), NOT_DELIVERED);
        let lost = watch
            .wait(&mem, Some(Duration::ZERO), pause)
            .expect("answered");
        assert!(
            matches!(lost, Said::News(..)),
            "a waiter is given it too: {lost:?}"
        );
        assert_eq!(deliver(lost, &mem, &mut Gone), NOT_DELIVERED);
        // A notice chosen and then dropped (the asker was stopped) is not lost either.
        drop(news.mail(&mem));

        assert!(given(&mem, news.mail(&mem)).contains("1 unread"));
        assert_eq!(given(&mem, news.mail(&mem)), "");
        let quiet = watch.wait(&mem, Some(Duration::ZERO), pause);
        assert!(matches!(quiet, Ok(Said::NothingCame(_))), "{quiet:?}");
        // Nothing here read the mail for the agent.
        assert_eq!(
            mem.coord_inbox(ROOM, "auditor-1", None)
                .expect("inbox")
                .1
                .len(),
            1
        );
    }

    /// A caller that passes the notice on itself: `--hold` remembers nothing, and
    /// `coord told` says the notice reached its reader.
    #[test]
    fn a_held_notice_is_repeated_until_the_caller_confirms_it() {
        let (_dir, mem) = store();
        send(&mem, "builder-1", "auditor-1", "handoff", "TEST 1");
        let held = asked("coord mail --agent auditor-1 --new --hold --json");
        let first = given(&mem, held.mail(&mem));
        assert_eq!(given(&mem, held.mail(&mem)), first);
        let listed: serde_json::Value = serde_json::from_str(&first).unwrap();
        assert!(listed["notice"]
            .as_str()
            .unwrap()
            .starts_with("Concierge mail for auditor-1: 1 unread"));
        let cid = listed["mail"][0]["newest_cid"].as_str().unwrap();

        let confirm = format!("coord told --agent auditor-1 --room {ROOM} --cid {cid}");
        let Command::Told(told, cid) = command(&confirm).unwrap() else {
            panic!("not told")
        };
        assert_eq!(given(&mem, told.told(&mem, &cid)), "");
        let listed: serde_json::Value =
            serde_json::from_str(&given(&mem, held.mail(&mem))).unwrap();
        assert_eq!(listed["mail"], serde_json::json!([]));
        assert_eq!(listed["notice"], "");
        assert!(told.told(&mem, "NOT AN ID").is_err());
    }

    #[test]
    fn wait_returns_for_new_mail_and_gives_up_at_its_limit() {
        let (dir, mem) = store();
        let pause = Duration::from_millis(20);
        let watch = asked("coord wait --agent auditor-1 --room coord/test-project");
        // An empty room, then mail for someone else: nothing came.
        let quiet = watch.wait(&mem, Some(Duration::ZERO), pause);
        assert!(matches!(quiet, Ok(Said::NothingCame(_))), "{quiet:?}");
        send(
            &mem,
            "builder-1",
            "artist-1",
            "note",
            "TEST not for the auditor",
        );
        let quiet = watch.wait(&mem, Some(Duration::from_millis(60)), pause);
        assert!(matches!(quiet, Ok(Said::NothingCame(_))), "{quiet:?}");
        let mut out = Vec::new();
        assert_eq!(
            deliver(quiet.expect("answered"), &mem, &mut out),
            NOTHING_CAME
        );

        // Mail that is already there is returned at once.
        send(&mem, "builder-1", "auditor-1", "handoff", "TEST 2");
        let said = given(&mem, watch.wait(&mem, Some(Duration::ZERO), pause));
        assert!(said.contains("1 unread in coord/test-project"), "{said}");
        // Told once: waiting again without newer mail does not return it again.
        let quiet = watch.wait(&mem, Some(Duration::from_millis(60)), pause);
        assert!(matches!(quiet, Ok(Said::NothingCame(_))), "{quiet:?}");

        // Mail that arrives while waiting, posted through another handle on the store.
        let path = dir.path().to_path_buf();
        let poster = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            send(
                &MemCli::new(&path),
                "builder-1",
                "auditor-1",
                "note",
                "TEST 3",
            );
        });
        let said = given(&mem, watch.wait(&mem, Some(Duration::from_secs(20)), pause));
        poster.join().expect("poster");
        assert!(
            said.contains("2 unread") && said.contains("newest #3"),
            "{said}"
        );
    }
}
