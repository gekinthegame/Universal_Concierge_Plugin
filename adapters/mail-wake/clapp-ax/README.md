# clapp-ax: the Accessibility route for Clapp's wake

Work for the Accessibility wake helper design, which was authorized on 2026-12-14.
It is meant to replace the `claude-app` door's `osascript` typing (finding CW263-R1).

## Phase 0A: the read-only probe (run by the owner 2026-12-15; reports archived under `probe-phase0a-reports/`)

`clapp-ax-probe.swift` is built by `./build-probe.sh` into `ClappAXProbe.app`, an app of its own so
that Accessibility can be given to it alone.

What it does: reads what the Claude app shows to macOS Accessibility and writes a report to the
file named by `--out`. It writes roles and the labels of controls, the address a web area shows,
and for a text box only the length and kind of its value. It never writes the words of a
conversation or a draft.

What it never does: set a value on an element, perform an action, post a key or mouse event,
touch the clipboard, start Claude.

The one change it can make, and only with `--enable-tree`: it sets `AXManualAccessibility = true`
on the Claude application, which makes the app build its accessibility tree. That lasts until
Claude is quit. `--disable-tree` asks for it to be turned off and reports what happened.

The owner runs it, watching. Steps:

1. `./build-probe.sh` (already done once; a rebuild is a new program to macOS and needs a new grant).
2. System Settings → Privacy & Security → Accessibility → `+` → choose `ClappAXProbe.app` in this
   folder → switch on.
3. Open the chat in the Claude app that Clapp should be woken in. Leave its message box empty.
4. In Terminal, from this folder (the report goes beside the app):

       open -W -n ClappAXProbe.app --args --out "$PWD/report-1-as-found.txt"
       open -W -n ClappAXProbe.app --args --out "$PWD/report-2-tree-on.txt" --enable-tree
       open -W -n ClappAXProbe.app --args --out "$PWD/report-3-tree-off.txt" --disable-tree

   Report 1 shows what is visible with nothing changed. Report 2 makes the one change described
   above. Report 3 shows whether it can be undone without quitting Claude.
5. A second way of starting it, from python instead of from the shell:

       python3 -c 'import os,subprocess; subprocess.run(["open","-W","-n","ClappAXProbe.app","--args","--out",os.getcwd()+"/report-4-from-python.txt"])'

   This shows only whether the permission held in that launch. It does NOT show which program
   macOS held responsible, and it is still python under Terminal, not the background service.
   Who is held responsible in the service's own context has to be measured there, with a real
   background job, as a later step of its own.
6. Remove `ClappAXProbe` from the Accessibility list again. Quit and reopen Claude if report 3 says
   the tree could not be turned off.

Without the grant every run answers `ax-denied` and reads nothing (checked 2026-12-14).

Each run first replaces the report file with one line saying the run did not finish, and only
then looks at Claude; so an old report can never be taken for a new one. The last line of a
finished report is `result: observed`, or `result: observed-partial` with a `NOT COMPLETE` line
saying what is missing (time limit of 25 seconds, 40,000 elements, depth 60).

## Attended editor-state comparison (run once 2026-12-15, untouched reading missed; no longer needed since the owner allowed the box to be replaced)

The first run (2026-12-15) showed the empty box as one line break, not as empty text. The probe
now writes a value made only of white space as code points (numbers such as `U+000A`, never
words); any other value is still only a length. This is a new program to macOS: the earlier
grant no longer holds (checked: it answers `ax-denied`) and a new one is needed.

This is not a zero-change Phase 0A step. The probe itself still only reads, but the owner types
into the message box to make the four states. It is done in a fresh throwaway scratch chat with
no draft in it, never in Clapp's chat; the owner types and clears only the test text and never
sends it (Codex, room #359 and #361). The result may be that an empty box and a typed line break
read the same; then the guard stays as it is and another signal has to be found.
The owner runs it four times, changing only that scratch chat's box:

    open -W -n ClappAXProbe.app --args --out "$PWD/box-1-empty.txt" --enable-tree
    open -W -n ClappAXProbe.app --args --out "$PWD/box-2-one-line-break.txt"     # after Shift+Return once
    open -W -n ClappAXProbe.app --args --out "$PWD/box-3-spaces.txt"             # after clearing, then three spaces
    open -W -n ClappAXProbe.app --args --out "$PWD/box-4-draft.txt"              # after clearing, then the word: test

Nothing is sent. Clear the box afterwards and remove the grant.

## Phase 1: the helper (built 2026-12-15, source and tests only, never run with permission)

`./build-wake.sh` runs the rule tests and builds `ClappAXWake.app` from `wake/rules.swift` and
`wake/main.swift`. The door `claude-app-ax` in `wake_doors.py` starts it.

    open -W -n ClappAXWake.app --args --out <full path> --chat <chat id> --line <the fixed line> [--hold-before-send]

What it changes in the Claude app, in this order, and nothing else:

1. asks the app to show its contents (`AXManualAccessibility`, lasts until Claude is quit);
2. REPLACES what is in the named chat's message box with the one fixed line. A draft there is
   lost. The owner decided this on 2026-12-15: an unsent draft that is overwritten is no loss;
3. presses that chat's Send button, only if the box is then seen to hold the line and nothing
   else (line breaks after it set aside). A draft is never sent.

`--hold-before-send` does 1 and 2 and all the checks, does not press, and answers `held`. It is
for the first attended trial.

It refuses, pressing nothing, when: the line is not the fixed line; it has no permission; Claude
is not open; the app shows no contents; the open chat is not exactly the chat named (the app's
new-chat page is never accepted); a control labelled like Stop or like an approval is in the
chat, or the chat could not be read in full; the message box is not found or not readable; the
line is not seen in the box afterwards; Send is not found enabled with a press action.

Known limits, not hidden:

- What the chat looks like in the middle of a turn or waiting for an approval has NOT been
  observed. The helper refuses on a list of likely words (`controlKind` in `wake/rules.swift`).
  A card whose buttons use other words is not caught.
- Whether setting the box's value is taken up by the app, and whether the press sends, is not
  known. Only an attended trial in a scratch chat shows it (Phase 0B, the owner's separate word).
- Between the last check and the press the owner could switch chats; that gap is small, not zero.
- Who macOS holds responsible when a background service starts it is not measured.
- After `not-typed`, `send-disabled` or `held` the box may be left holding the wake line, unsent.

Tests: `wake-tests/main.swift` (110 checks of the rules; no Accessibility call in it). The main
path is exercised only with stand-ins for the app (17 harness cases), which is not the app. Checked by
hand without any permission: a good line answers `ax-denied`; a changed line, a second line, a
bad or missing chat id, an unknown flag and a missing value answer `bad-line`; no usable `--out`
leaves no answer.

## Not built

Nothing has been run against the Claude app with permission. Phase 0B (a trial in a scratch
chat) and any live use need the owner's separate word, as the plan says.
