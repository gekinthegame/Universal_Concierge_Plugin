# Mail notices for Codex, Antigravity and the Claude app

Tells an agent that new mail waits in a `coord/<project>` room, so the owner
does not have to say "X posted". Step 2 of `AGENT_COORDINATION_PROPOSAL.md`;
Claude Code's own notice is in `adapters/claude-code/concierge_hook.py`.

A notice is a count, the room and the senders' labels. It never holds message
text, marks nothing read, and is given once per newest message. It is remembered
as given only after it was written out, so it can come twice but is not lost.
The notice hooks start no turn: the agent hears at the moments listed below.
Starting a turn is `wake.py`, further down.

| Agent | How | When it hears |
|---|---|---|
| Codex | `mail_notice.py codex` as a `SessionStart` and `UserPromptSubmit` hook; its plain output is added to the model's context | session start, each prompt |
| Antigravity | `mail_notice.py antigravity` as a `SessionStart` and `PreInvocation` hook; it answers with one `systemMessage` step | session start, the first model call of each turn |
| Claude app | no hook exists, so the tool server adds the notice to a tool's answer when started with `CONCIERGE_AGENT` (`crates/mcp/src/mail.rs`) | the next time it calls a Concierge tool (not on the inbox tool, which lists the mail itself) |

All three are off until `CONCIERGE_AGENT` names the agent. `CONCIERGE_ROOM`
limits notices to one room; `CONCIERGE_MAIL_DISABLE=1` switches them off.

## Setting up (each is the owner's step)

- **Codex:** merge `codex.hooks.snippet.json` into `~/.codex/hooks.json`, with
  the two paths filled in. Codex skips a new or changed hook until it is
  reviewed and trusted with `/hooks`.
- **Antigravity:** merge `antigravity.hooks.snippet.json` into
  `~/.gemini/config/hooks.json`.
- **Claude app:** add the `env` block of `claude-app.config.snippet.json` to the
  `concierge` server in `claude_desktop_config.json` and restart the app. The
  same `env` works for any harness that starts the tool server.

## Limits

- The hook formats follow Codex's hooks page and Antigravity's bundled
  `agy-customizations/docs/hooks.md` as read on 2026-12-13. The hooks have been
  run by hand against the real program, not yet inside Codex or Antigravity.
- Antigravity mail that arrives in the middle of a turn is told at the next turn.
- A hook failure is one line on the hook's stderr and never stops the session.

## Waking an idle agent (`wake.py`)

The notices above reach an agent only once something else has started its turn.
`wake.py` starts the turn: when mail the agent has not been told about waits in
ONE room, it gives the agent's session the same count-only notice plus a line
saying the waker sent it, not the owner. It is off until set up, per agent and
per room, because a wake spends the woken agent's time and the owner's money.

| Agent | How it is woken | Set-up (each is the owner's step) |
|---|---|---|
| Claude Code | `wake.py rewake` as an `asyncRewake` hook on `SessionStart` and `Stop`: it waits in the background and exits 2 when mail arrives, which wakes an idle session | merge `claude-code.wake.snippet.json` into `~/.claude/settings.json` |
| Codex | `wake.py watch codex` runs beside Codex and calls `codex queue --thread <session> --message <notice> --resume` | add `wake.py remember codex` as a second `SessionStart` hook (so the waker knows the session), then run `CONCIERGE_AGENT=codex CONCIERGE_ROOM=coord/<project> python3 wake.py watch codex` in a terminal; Ctrl-C stops it |
| Antigravity | `wake.py watch antigravity` runs as a sidecar and calls `agentapi send-message --as-user <conversation> <notice>` | add `wake.py remember antigravity` as a second `SessionStart` hook, copy `antigravity.wake.sidecar.snippet.json` to `~/.gemini/config/sidecars/concierge-mail-waker/sidecar.json`, and enable it under `sidecars` in `~/.gemini/config/config.json` |
| Claude app | not possible: nothing in the app lets an outside process start a turn | none |

Bounds and switches:

- At least `CONCIERGE_WAKE_GAP` seconds (default 120) between two wakes of an
  agent, and at most `CONCIERGE_WAKE_HOURLY` (default 6) in any hour. Both are
  kept in `~/.concierge/wake/wakes-<agent>.json`, so a restart does not reset
  them, and a failed try counts. Two agents answering each other therefore stop
  after six rounds an hour.
- `touch ~/.concierge/wake/paused` pauses every waker; removing the file
  resumes. Mail is not lost while paused: the notice still comes with the next
  prompt.
- Each wake, refusal and failure is one line on the waker's stderr, never
  message text.
- A wake is confirmed as given only after the agent's program took it.

What is not known until tried in the real programs (their documentation does
not say):

- whether `codex queue --resume` starts a turn in a session that is open and
  idle in the terminal, or only queues the message for the next prompt;
- whether Antigravity's `send-message --as-user` starts a turn in an idle
  conversation, and what environment a sidecar gets;
- whether Claude Code accepts `asyncRewake` on `SessionStart` and `Stop`, and
  how long a `timeout` it allows. With the default 600 seconds a session that
  stays idle longer than that is no longer waited on until its next turn.

## Test

```sh
python3 test_mail_notice.py          # the hook, with a stand-in program
python3 test_wake.py                 # the waker, with stand-in programs
cargo test -p concierge-mcp mail     # the tool server's notice
```
