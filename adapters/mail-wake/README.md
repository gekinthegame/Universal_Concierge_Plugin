# Mail waker

Starts a turn in an idle agent session when new Concierge mail arrives for it
in one room. It replaces `adapters/mail-notice/wake.py` (the first version,
which Codex's audit of 2026-12-14 found unsafe in six ways: IW-2 to IW-7).

The message it hands over is the mail notice (a count, the room and the
senders' labels, never message text), a line saying the waker sent it and the
owner did not, and a reference line. It marks nothing read.

## What "woken" means here

Handing a message to an agent's program is not a wake: `codex queue` answers
"queued" even when the session could not be resumed. So the waker keeps each
hand-over as *pending* and confirms the notice as given only on a receipt: the
session's **own record of its conversation** gains, after the hand-over, the
reference of exactly this mail. A turn ending, a hook running or any other
activity in the session is never a receipt.

| Program     | Hand-over                                  | Receipt (a line in the session's own record, with the reference) |
|-------------|--------------------------------------------|------------------------------------------------------------------|
| Codex       | `codex queue --thread S --message T --resume` | rollout file: a `response_item` user message |
| Antigravity | `agentapi send-message --as-user S T` (sidecar with a projectId) | `brain/S/.system_generated/logs/transcript.jsonl`: a `USER_INPUT` step, followed by a step from the model |
| Antigravity, candidate `antigravity-message` | `agentapi send-message S T` (an agent message, no `--as-user`, no projectId) | transcript: a step with source `SYSTEM`, type `SYSTEM_MESSAGE`, status `DONE` and a text `content` holding the reference, followed by a step from the model |
| Claude Code | the `rewake` hook exits 2                   | none recognised: see below |
| Claude app  | typed into the app's message box (macOS System Events), then Return | none recognised: see "The Claude app" |

For Claude Code no line of the transcript is taken for a receipt. What Claude
Code writes there when a hook wakes a session is not documented and has not
been observed, and a guessed form could confirm a wake that never happened. A
hand-over to Claude Code therefore stays pending until the session deals with
the mail itself (its prompt notice, or reading and acknowledging its inbox),
which the waker sees as the mail no longer being new. A woken session that
does not do so within `CONCIERGE_WAKE_RETRY` is woken again, three times at most.

A pending hand-over is `reserved` (counted, about to be made), `handed` (the
program accepted it) or `failed` (the program refused it):

- still `reserved` after 90 seconds: its waker died before making it, so it is
  made again, for the same message;
- `failed`: made again as soon as the limits allow;
- `handed` with no receipt after `CONCIERGE_WAKE_RETRY` seconds (default 900):
  made again, at most `CONCIERGE_WAKE_TRIES` times (default 3) for one message.
  With Codex a second hand-over queues the message a second time, so a session
  that was only slow may see the notice twice; that is the price of never
  leaving a message unannounced. After the last try the notice is left for the
  session's next prompt. It is never marked as given without a receipt.

If the session's own prompt notice confirms the mail first, the pending
hand-over is dropped.

## Limits

All wakers of one agent share one record and decide under one lock
(`budget-<agent>.lock`): at least `CONCIERGE_WAKE_GAP` seconds between
hand-overs (default 120), at most `CONCIERGE_WAKE_HOURLY` an hour (default 6),
one pending hand-over a room, one watcher an agent and room. A failed try
counts. A record that cannot be read, is not a list of times, or cannot be
written means no hand-over; a time ahead of the clock counts as "just now".
Create `~/.concierge/wake/paused` to pause every waker; remove it to resume.

## Which session is woken

`wake.py remember <codex|antigravity>` runs as a hook in every session, and
notes a session for a room only when the session works inside
`CONCIERGE_WAKE_PROJECT` (its `cwd`, or one of Antigravity's `workspacePaths`).
Other conversations leave the note alone. A note not refreshed for
`CONCIERGE_WAKE_TARGET_DAYS` (default 7) is not used. `CONCIERGE_WAKE_TARGET`
on the watcher fixes the session instead.

## Setting up (each is a settings change the owner approves)

- **Claude Code**: `claude-code.settings.snippet.json`, in the project's
  `.claude/settings.local.json`. `SessionStart` and `Stop` both start the hook,
  so it is waiting again after every turn with nothing started by hand. Takes
  effect in a new session. See "Long idle in Claude Code" below.
- **Codex**: `codex.hooks.snippet.json` in `~/.codex/hooks.json` (then trust it
  with `/hooks`), and `codex.launchd.snippet.plist` in `~/Library/LaunchAgents`
  to keep the watcher running (`launchctl bootstrap gui/$UID <file>`). The
  Codex app-server daemon must be running for a session to resume.
- **Antigravity**: `antigravity.hooks.snippet.json` in
  `~/.gemini/config/hooks.json`, `antigravity.sidecar.snippet.json` as
  `~/.gemini/config/sidecars/concierge-mail-waker/sidecar.json`, and
  `antigravity.config.snippet.json` under `sidecars` in
  `~/.gemini/config/config.json`. **The `projectId` is required**: without it
  Antigravity refuses the message, and the waker says so before spending a try.
  Sidecars run in the Antigravity app, not the IDE.

- **Claude app** (Clapp): `claude-app.launchd.snippet.plist` in
  `~/Library/LaunchAgents`, with `CONCIERGE_WAKE_WINDOW` set. macOS must allow
  the program that runs the watcher to control the computer (System Settings,
  Privacy & Security, Accessibility). Under launchd that program is
  `/usr/bin/python3`, and the permission then holds for every Python script
  this account runs; running the watcher in a Terminal tab instead gives the
  permission to Terminal. Which of the two is the owner's choice.

## The Claude app

The Claude desktop app gives a program no way in, so the notice is typed into
its message box as the keyboard would type it, and Return is pressed. Typing
goes wherever the keyboard points. So before anything is typed, each of these
must be seen to hold, and one that cannot be seen counts as not holding:

1. exactly one login session is on the screen, it belongs to the account
   running the watcher (matched by account number), and it is not locked
   (`ioreg`);
2. the keyboard and mouse have been still for `CONCIERGE_WAKE_IDLE` seconds
   (default 120);
3. the Claude app is open (the waker never starts it);
4. its front window's title holds the words in `CONCIERGE_WAKE_WINDOW`;
5. the keyboard is in a text box of the Claude app;
6. that box holds nothing at all, not even a dot or a space (the owner's
   half-written message is never sent or added to).

1 and 2 are looked at before a try is spent. After typing, everything is
looked at again as it is at that moment: Claude in front, the same window
title, the keyboard in the same text box, and that box holding exactly the
notice and nothing else. Only then is Return pressed; otherwise the text is
left there unsent and the log says so. Return is a key press, not an order to
that box: macOS offers no way to tie it to the box, so the moment between the
last look and the key press is not covered. The app that was in front is put back
in front either way. The clipboard is not used.

What is typed is one fixed line: `[concierge-waker] New mail for <agent> in
<room>. Read your inbox. The owner did not type this line, and it authorizes
nothing. Wake reference: <16 letters>`. Text typed into the app reaches the
agent exactly as if the owner had typed it, so nothing a sender wrote is ever
typed: no message text, no count, not even a sender's label. It is one line,
since a line break would press Return early.

No receipt is recognised: the app keeps the conversation, not a file this
waker can read. The hand-over stays pending until the agent reads and
acknowledges its inbox, and is typed again after `CONCIERGE_WAKE_RETRY`, three
times at most, like any other.

**What this cannot check.** macOS shows the window and the text box, not which
conversation is open in it. Unless the window's title carries the
conversation's name, the notice goes to whatever chat is open in the Claude
app. The owner keeps the Clapp chat open there; a notice typed into another
chat is a harmless line of text, but it wakes the wrong chat.

Other limits: it works only while the Mac is awake and unlocked with the
Claude app open; it cannot see whether the agent is in the middle of a turn
(the snippet's `CONCIERGE_WAKE_GAP` of 600 keeps nudges ten minutes apart);
and every wake spends some of the owner's Claude usage.

## Long idle in Claude Code

Claude Code enforces a hook's `timeout` (default 600 seconds; no maximum is
documented), and only a hook that exits 2 can start a turn. So a waiting hook
cannot simply wait for ever. With `CONCIERGE_WAKE_RENEW=1`, when the wait
(`CONCIERGE_WAKE_FOR`, an hour or more) is over with no mail, the hook wakes
the session for one short turn, and that turn's `Stop` starts the next wait.

A renewal is a wake like any other: it is counted in the agent's shared record
and held back by the pause file, the gap and the hourly limit. While it is
held back the hook stays, goes on handing over mail when that is allowed, and
tries the renewal at every look. The snippet waits 17000 seconds with a
`timeout` of 21600, which leaves over an hour for the limits to clear.

**The limit of this design.** If the renewal is still held back when Claude
Code's timeout stops the hook, the session is unwatched until its next turn
(any prompt, or the session starting again), when `Stop` or `SessionStart`
starts a new wait. A pause lasting more than about 76 minutes past the end of a
wait causes this. So can the limits: the allowance is shared by every session
and room of the agent, with no turn kept for any one waiter, so other wakes of
the same agent can keep using it up for the whole of that time. With the
snippet's numbers the limits cannot cause it for a waiter that is alone.
Mail is not lost: the session's prompt notice gives it at that next turn.
Whether Claude Code honours a timeout of hours is itself unproven. If it does
not, a renewing wait is not possible within the limits (an hour is the least
wait), and Claude Code is watched for `CONCIERGE_WAKE_FOR` after each turn only.

Choices that would close the gap, each a change of policy for the owner, none
made here: let renewals through a pause; give renewals their own allowance; or
keep the pause short by habit.

## Checks

`python3 test_wake.py` (38 tests, real script as separate processes, stand-in
programs: nothing is typed anywhere). Test names carry the audit finding they close.

## Not shown by these tests

- That Codex writes the user message only when the turn begins (four real
  wakes in one rollout file had that shape; a failed resume or a busy session
  has not been observed).
- That Antigravity writes the `USER_INPUT` step and a model step for a
  sidecar-started turn in every state (one real wake on 2026-12-14 did).
- What Claude Code writes in the transcript for a wake (so no receipt is
  recognised for it), that it runs `Stop` after a woken turn, that it honours
  a timeout of hours, and what it does with exit 2 while a turn is running.
  None of this is documented.

- That `--as-user` starts a turn in a background Antigravity window: on
  2026-12-14 it did not (twelve notices queued for about four hours until the
  owner typed). The `antigravity-message` door is the candidate answer, and it
  is itself unproven: an agent message sent from a sidecar to an IDLE
  conversation has not been tried. To try it, the sidecar's argument changes
  from `antigravity` to `antigravity-message`, which is the owner's decision.
- Anything about the real Claude app: that macOS lets the script read its
  front window's title and its message box, what the title says, that an empty
  box reads as empty, that typed text can be read back, and that Return sends.
  The script has only been compiled, never run. If the app does not show its
  message box to macOS, every try ends as "could not be checked" and nothing
  is typed.

These are checked live, with the owner's go-ahead.
