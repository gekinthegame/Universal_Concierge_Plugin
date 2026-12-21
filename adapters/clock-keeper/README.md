# Clock keeper

Counts how far each project is, from steps kept in the Concierge store, and publishes the
count under the name `clock/progress`. The Homestead Office shows that as the progress
strip and the wall board. Nobody measures by hand: whoever decides a step's state records
it with this tool, and the tool counts and publishes in the same go.

Asked for by the owner on 2026-12-14 (room messages 118 and 131: "Yes build it", files
"In concierge"). Source only until the owner says to use it on the real store.

## Names in the store

| Name | What it holds |
|---|---|
| `clock/projects` | The register (`clock-projects/2`): the projects in order, each with its step file held inside the register. This one name and one record are the whole state, so a change is published by a single bind, is never half done, and is kept by the store while the name is bound. |
| `clock/progress` | The count (`clock-progress/1`), read by the Office. |
| `clock/health` | Whether the last count worked, and why not. Written only when that changes. |

Step files live inside the register. There is no `clock/steps/...` name and no separate
step record.

### Why they are inside (CK253-R1, 2026-12-14)

The first register (`clock-projects/1`) named each step file by its content id. The store's
cleanup (the Concierge window runs it two minutes after it opens, then daily) keeps what a
name is bound to and what that record links to. A content id written inside a record's JSON
is not a link, and the blob tool offers no way to add one. So the step files were removed
as orphans and every command stopped. Holding them inside the one bound record needs no
link, no extra names and no order of writing to get right.

An old register is still read while its step files exist, and becomes a new one at the next
change. When they are gone:

```
clock_keeper.py recover --by LABEL --words "the owner's words"
```

A step file still readable is carried over as it is. One that is gone is rebuilt from
`clock/progress`, and only when that count was made from exactly the register bound now
(same content id, same generation); otherwise nothing is changed. A rebuilt file says so of
itself (`rebuilt_from`, `lost_file`, and a decision record): names, states and evidence are
as counted; when and by whom each step was last changed, and the earlier decisions, were
lost with the file and are not made up.

## Commands

```
clock_keeper.py seed --by LABEL --words "the owner's words"       start from the measurement bound now
clock_keeper.py set PROJECT N todo|partial|done --by LABEL [--evidence TEXT]
clock_keeper.py status PROJECT active|paused --by LABEL --words "..."
clock_keeper.py note PROJECT --text "the line under the bar" --by LABEL      "" removes it; who and when are kept
clock_keeper.py add-project ID --name NAME --by LABEL --words "..." [--plan TEXT] [--step NAME ...]
clock_keeper.py add-step PROJECT --name NAME --by LABEL --words "..."
clock_keeper.py rename-step PROJECT N --name NAME --by LABEL --words "..."
clock_keeper.py drop-step PROJECT N --by LABEL --words "..."
clock_keeper.py recover --by LABEL --words "..."                  mend an old register whose step files are gone
clock_keeper.py measure        count again; publishes only if something differs
clock_keeper.py show [PROJECT] print the register and steps; writes nothing
clock_keeper.py check          is what is published what the register counts to? writes nothing
```

`partial` and `done` need `--evidence`. It must start with something that can be looked up,
a room clock (`#175`) or a file path with no spaces (`docs/REPORT.md`), then any words, in at
most 120 characters: for example `--evidence "#175 Codex accepts the keeper"`. For `done`, cite
the acceptance or the message carrying the owner's word, not the builder's handoff (the clock
keeper checks this by opening the clock; the tool cannot). Evidence written before this rule,
carried over by `seed`, is kept as it is.
The commands marked with `--words` are the owner's decisions; the words are kept in the
project's step file.

Every command that changes something also counts and publishes, so there is no watcher,
no timer and nothing to install. Running `measure` again at any time is harmless.

## Rules it keeps

- Percent is `(200*done + 100*partial + total) // (2*total)`: a partly done step counts
  half and halves round up. It is the same whole-number sum as the Office
  (`crates/gui/src/office_progress.rs`), so both always show the same figure.
- At most 12 projects, 40 steps a project, 120 characters a name, 256 KiB a file: the
  Office's own limits. The tool refuses to go past them, so nothing is counted that is
  not shown.
- If any file is bad, nothing is published: the last good `clock/progress` stays, the
  command exits 1 with the reason, and `clock/health` says `failing` with that reason.
- An unchanged count is not written again (the time it was measured is not compared).
- A change is refused before anything is committed when the count it leads to would be
  larger than the Office reads, so the register and the count are never left apart by it.
- `check` compares the published count's schema, register content id, generation and
  projects with the register bound now.
- The store program gets 30 seconds for each request, counted from before the request is
  written to it until its answer has been read. If it does not, the command
  stops with the reason, the lock is released and the program it started is ended (asked,
  then terminated, then killed).

## What it cannot do

- Every agent writes to the store with the same key. `--by` and `--words` are what the
  caller typed. They are a record, not proof of who it was.
- One lock file per store (in `CLOCK_KEEPER_STATE`, default
  `~/.local/state/concierge-clock-keeper/`) makes copies of this tool take turns for a
  whole read-check-write. A program that writes these names some other way is not held
  back by it. The tool notices such a change if it lands while it is working, and
  refuses; it cannot notice one that lands between two of its own steps and a moment.
- If the tool is stopped after the register is bound and before the count is, the count
  is one change behind until the next command or `measure`. `check` shows that.
- Only what a name is bound to is kept. Earlier registers and counts are not, and the
  store's cleanup may remove them. The history that stays is what the current register
  carries: each step's last change and each project's last 50 owner decisions.
- The whole register must fit in 256 KiB. Twelve full projects with fifty long decisions
  each could pass that; the change that would do so is refused and nothing is changed.
- `clock/progress` and `clock/health` are separate bound records. A stop between the
  register's bind and the count's leaves the count one change behind, as before.
- The Office does not show `clock/health` yet.

## Environment

- `CONCIERGE_BIN`: the concierge-plugin program (default: on PATH).
- `CONCIERGE_WORKDIR`: the folder whose store is used. When it is not set the store is the
  home folder's (`~/.concierge`), exactly as concierge-plugin chooses; the tool works that
  out once and gives the same folder to the lock and to the store program, so copies
  started from different folders still take turns.
- `CLOCK_KEEPER_STATE`: where the lock files live.

## Checks

```
python3 -m unittest test_clock_keeper -v
CONCIERGE_BIN=/path/to/concierge-plugin python3 -m unittest test_clock_keeper -v
```

The second also runs the real program on a throwaway store in a temporary folder, with six
changes at once.

Cleanup is tested against a stand-in store that removes every record no name is bound to,
which is how the real cleanup treats these records. It has NOT been run against the real
cleanup: no built program on this computer runs it from a command (the window does, and
the `mem` program's `gc`, which is not built here).

## Strict publication (CK264-R2, 2026-12-14)

Each of the three names (`clock/projects`, `clock/progress`, `clock/health`) is published by one
step, `Store.publish`: write the record, then bind the name with the store's strict bind, which
refuses unless the record is in the store and the name is still bound to what this run read. The
store's clean-up cannot run between that check and the write. If the clean-up removed the new
record before the bind, the same record is written and bound again, three times at most.

What a refusal means comes from the store's fixed words:
- `record-missing:` tried again as above;
- `bind-conflict:` something else changed the name; nothing was published; run it again;
- `names-log-uncertain:` the store cannot say whether the name was bound. Run `check` first;
- anything else: the name is bound as it was.

**This keeper does not run against a `concierge-plugin` built before the strict bind.** It asks
the program for its tools once, and stops before binding anything if `concierge.bind` has no
`expect`. Until the newer program is installed (the owner's decision) the bars cannot be updated
with this file.
