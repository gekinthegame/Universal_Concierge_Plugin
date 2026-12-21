//! `coord telegram-post`, `telegram-status`, `telegram-setup` and `telegram-close`:
//! the commands of the way in for what the owner sends from their phone.
//!
//! `telegram-post` is the only one the bridge uses to post. It reads one update
//! as JSON on standard input, so neither the words nor the bridge's key are ever
//! on a command line. `telegram-setup` is the owner's step: it runs only at a
//! terminal and asks the owner to type the room's name.
//!
//! None of this proves Telegram sent anything. The set-up is an allowlist and
//! the key shows the caller is the bridge the owner set up; a program running as
//! this computer's user can read that key or change the store's files.

use super::*;

use std::io::{BufRead, IsTerminal, Read, Write};

use concierge_core::{TelegramIngress, TelegramSay};

pub(super) const USAGE: &str = "       concierge-plugin coord telegram-post   (one update as JSON on standard input)
       concierge-plugin coord telegram-status
       concierge-plugin coord telegram-setup --room coord/<project> --bot-id <n> --user-id <n> --key-hash <sha-256 hex>
       concierge-plugin coord telegram-close";
/// The most bytes of one update read from standard input.
const MAX_UPDATE: u64 = 64 * 1024;

/// One update, as the bridge writes it.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    room: String,
    generation: u64,
    bot_id: u64,
    update_id: u64,
    chat_id: i64,
    user_id: u64,
    key: String,
    to: Vec<String>,
    #[serde(rename = "type")]
    kind: String,
    body: String,
    #[serde(default)]
    reply_to: Option<String>,
}

/// The `coord telegram-…` command in `args`, run; `None` when it is not one.
pub(super) fn cmd_coord_telegram(args: &[String]) -> Option<ExitCode> {
    let name = args.get(1).map(String::as_str)?;
    let rest = args.get(2..).unwrap_or(&[]);
    let done = match name {
        "telegram-post" if rest.is_empty() => {
            let mut text = String::new();
            let read = std::io::stdin()
                .take(MAX_UPDATE + 1)
                .read_to_string(&mut text);
            read.map_err(|e| format!("the update could not be read: {}", e.kind()))
                .and_then(|_| post(&MemCli::new(workdir()), &text))
        }
        "telegram-status" if rest.is_empty() => status(&MemCli::new(workdir())),
        "telegram-close" if rest.is_empty() => close(&MemCli::new(workdir())),
        "telegram-setup" => {
            let at_terminal = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
            setup(&MemCli::new(workdir()), rest, at_terminal, |question| {
                eprint!("{question}");
                let _ = std::io::stderr().flush();
                let mut typed = String::new();
                let _ = std::io::stdin().lock().read_line(&mut typed);
                typed
            })
        }
        "telegram-post" | "telegram-status" | "telegram-close" => {
            Err(format!("`coord {name}` takes no options\n{USAGE}"))
        }
        _ => return None,
    };
    Some(match done {
        Ok(said) => {
            println!("{said}");
            ExitCode::SUCCESS
        }
        Err(why) => {
            eprintln!("{why}");
            ExitCode::from(2)
        }
    })
}

/// Post the update in `text`. The answer is JSON: the message's id, whether it
/// was recorded, and whether it was already in the room.
fn post(mem: &MemCli, text: &str) -> Result<String, String> {
    if text.len() as u64 > MAX_UPDATE {
        return Err(format!("an update is at most {MAX_UPDATE} bytes"));
    }
    // What is wrong with the JSON is said without repeating it: it holds the key.
    let update: Update = serde_json::from_str(text).map_err(|e| {
        format!(
            "the update is not the JSON this command reads (line {}, column {})",
            e.line(),
            e.column()
        )
    })?;
    let say = TelegramSay {
        room: &update.room,
        generation: update.generation,
        bot_id: update.bot_id,
        update_id: update.update_id,
        chat_id: update.chat_id,
        user_id: update.user_id,
        key: &update.key,
        to: &update.to,
        kind: &update.kind,
        body: &update.body,
        reply_to: update.reply_to.as_deref(),
    };
    let sent = mem
        .coord_send_from_telegram(&say)
        .map_err(|e| e.to_string())?;
    let answer =
        serde_json::json!({ "cid": sent.cid, "recorded": sent.recorded, "repeat": sent.repeat });
    Ok(answer.to_string())
}

/// What the way in is set up for, without the key's hash.
fn status(mem: &MemCli) -> Result<String, String> {
    let answer = match mem.coord_telegram_ingress().map_err(|e| e.to_string())? {
        Some(ingress) => serde_json::json!({
            "set_up": true,
            "generation": ingress.generation,
            "room": ingress.room,
            "bot_id": ingress.bot_id,
            "user_id": ingress.user_id,
            "chat_id": ingress.chat_id,
        }),
        None => serde_json::json!({ "set_up": false }),
    };
    Ok(answer.to_string())
}

fn close(mem: &MemCli) -> Result<String, String> {
    let was_open = mem.coord_telegram_close().map_err(|e| e.to_string())?;
    Ok(match was_open {
        true => "The Telegram way in is closed. Nothing more is taken from the phone.",
        false => "The Telegram way in was not set up; nothing changed.",
    }
    .to_string())
}

/// The owner's step. `ask` shows a question and returns what was typed.
fn setup(
    mem: &MemCli,
    given: &[String],
    at_terminal: bool,
    ask: impl FnOnce(&str) -> String,
) -> Result<String, String> {
    let (room, bot_id, user_id, key_hash) = setup_options(given)?;
    if !at_terminal {
        return Err(
            "`coord telegram-setup` is the owner's step: the owner runs it themselves in a terminal. Nothing was changed."
                .to_string(),
        );
    }
    let question = format!(
        "This lets the Telegram bridge on this computer post messages as the owner.\n  room: {room}\n  bot: {bot_id}\n  your Telegram account: {user_id}\nAnything now set up is replaced. Type the room's name to go ahead: "
    );
    if ask(&question).trim() != room {
        return Err("That was not the room's name. Nothing was changed.".to_string());
    }
    let ingress: TelegramIngress = mem
        .coord_telegram_setup(room, bot_id, user_id, key_hash)
        .map_err(|e| e.to_string())?;
    Ok(format!(
        "The Telegram way in is set up for {} (set-up number {}).",
        ingress.room, ingress.generation
    ))
}

fn setup_options(given: &[String]) -> Result<(&str, u64, u64, &str), String> {
    const NAMES: [&str; 4] = ["--room", "--bot-id", "--user-id", "--key-hash"];
    let mut values: [Option<&str>; 4] = [None; 4];
    let mut rest = given.iter().map(String::as_str);
    while let Some(name) = rest.next() {
        let at = NAMES.iter().position(|known| *known == name);
        let at = at.ok_or_else(|| format!("`{name}` is not an option of this command\n{USAGE}"))?;
        let value = rest.next().filter(|value| !value.starts_with("--"));
        if values[at].is_some() || value.is_none() {
            return Err(format!("{name} is given once, with a value\n{USAGE}"));
        }
        values[at] = value;
    }
    let number = |at: usize| {
        let text = values[at].ok_or(USAGE)?;
        text.parse::<u64>()
            .map_err(|_| format!("{} must be a whole number", NAMES[at]))
    };
    Ok((
        values[0].ok_or(USAGE)?,
        number(1)?,
        number(2)?,
        values[3].ok_or(USAGE)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOM: &str = "coord/test-project";
    const KEY: &str = "TEST-bridge-key-0123456789abcdefghij";
    fn store() -> (tempfile::TempDir, MemCli) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mem = MemCli::new(dir.path());
        (dir, mem)
    }

    fn words(text: &str) -> Vec<String> {
        text.split(' ').map(str::to_string).collect()
    }

    fn update(update_id: u64, body: &str) -> serde_json::Value {
        serde_json::json!({
            "room": ROOM, "generation": 1, "bot_id": 7001, "update_id": update_id,
            "chat_id": 4242, "user_id": 4242, "key": KEY, "to": ["*"], "type": "note", "body": body,
        })
    }

    fn options() -> Vec<String> {
        words(&format!(
            "--room {ROOM} --bot-id 7001 --user-id 4242 --key-hash {}",
            sha256_of(KEY)
        ))
    }

    fn sha256_of(text: &str) -> String {
        // The CLI crate has no hashing of its own; the bridge computes this. For
        // the tests, ask the system tool, with the text on its standard input.
        use std::io::Write as _;
        use std::process::{Command, Stdio};
        let mut child = Command::new("shasum")
            .args(["-a", "256"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("shasum");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(text.as_bytes())
            .expect("write");
        let out = child.wait_with_output().expect("shasum output");
        String::from_utf8_lossy(&out.stdout)[..64].to_string()
    }

    fn set_up(mem: &MemCli) {
        let said = setup(mem, &options(), true, |_| format!("{ROOM}\n")).expect("setup");
        assert!(said.contains("set-up number 1"), "{said}");
    }

    #[test]
    fn set_up_is_the_owners_step_at_a_terminal_with_the_rooms_name_typed() {
        let (_dir, mem) = store();
        let not_asked = |_: &str| panic!("asked without a terminal");
        let why = setup(&mem, &options(), false, not_asked).unwrap_err();
        assert!(why.contains("the owner's step"), "{why}");
        for typed in ["", "yes\n", "coord/another-project\n"] {
            let why = setup(&mem, &options(), true, |_| typed.to_string()).unwrap_err();
            assert!(why.contains("Nothing was changed"), "{why}");
        }
        assert_eq!(status(&mem).unwrap(), r#"{"set_up":false}"#);
        // The question names what is being allowed.
        let mut shown = String::new();
        setup(&mem, &options(), true, |question| {
            shown = question.to_string();
            format!("{ROOM}\n")
        })
        .unwrap();
        assert!(shown.contains(ROOM) && shown.contains("7001") && shown.contains("4242"));
        let now: serde_json::Value = serde_json::from_str(&status(&mem).unwrap()).unwrap();
        assert_eq!(now["set_up"], true);
        assert_eq!(
            (now["generation"].as_u64(), now["room"].as_str()),
            (Some(1), Some(ROOM))
        );
        // The status never shows the key's hash.
        assert!(now.get("key_hash").is_none());
        for bad in [
            "--room",
            "--room coord/test-project --bot-id x --user-id 1 --key-hash aa",
            "--room coord/test-project --room coord/test-project",
            "--agent claude",
            "--room coord/test-project --bot-id 1 --user-id 2",
        ] {
            assert!(
                setup(&mem, &words(bad), true, |_| ROOM.to_string()).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_posted_update_is_answered_with_its_message_and_a_repeat_with_the_same_one() {
        let (_dir, mem) = store();
        let why = post(&mem, &update(1, "TEST").to_string()).unwrap_err();
        assert!(why.contains("not set up"), "{why}");
        set_up(&mem);
        let first: serde_json::Value =
            serde_json::from_str(&post(&mem, &update(1, "TEST hello").to_string()).unwrap())
                .unwrap();
        assert_eq!(
            (first["recorded"].as_bool(), first["repeat"].as_bool()),
            (Some(true), Some(false))
        );
        let again: serde_json::Value =
            serde_json::from_str(&post(&mem, &update(1, "TEST hello").to_string()).unwrap())
                .unwrap();
        assert_eq!(
            (again["cid"].as_str(), again["repeat"].as_bool()),
            (first["cid"].as_str(), Some(true))
        );
        let thread = mem.coord_thread(ROOM, 0).unwrap();
        assert_eq!(thread.len(), 1);
        assert_eq!(thread[0].owner_sent.as_deref(), Some("telegram"));
        assert_eq!(thread[0].from.as_deref(), Some("owner"));
        // Closing stops it.
        assert!(close(&mem).unwrap().contains("is closed"));
        assert!(close(&mem).unwrap().contains("was not set up"));
        assert!(post(&mem, &update(2, "TEST").to_string())
            .unwrap_err()
            .contains("not set up"));
    }

    #[test]
    fn what_is_not_one_update_is_refused_without_repeating_the_key() {
        let (_dir, mem) = store();
        set_up(&mem);
        let mut extra = update(1, "TEST");
        extra["from"] = "codex".into();
        let mut no_key = update(1, "TEST");
        no_key.as_object_mut().expect("an object").remove("key");
        let mut wrong_key = update(1, "TEST");
        wrong_key["key"] = "TEST-another-key-0123456789abcdefghij".into();
        let long = update(1, &"x".repeat(MAX_UPDATE as usize));
        let half = format!("{{\"key\":\"{KEY}\",");
        for bad in [
            extra.to_string(),
            no_key.to_string(),
            wrong_key.to_string(),
            long.to_string(),
            half,
            String::new(),
        ] {
            let why = post(&mem, &bad).unwrap_err();
            assert!(!why.contains(KEY) && !why.contains("another-key"), "{why}");
        }
        assert!(mem.coord_thread(ROOM, 0).expect("a room").is_empty());
    }

    #[test]
    fn only_the_telegram_commands_are_taken_here() {
        assert!(cmd_coord_telegram(&words("coord mail --agent claude")).is_none());
        assert!(cmd_coord_telegram(&words("coord")).is_none());
    }
}
