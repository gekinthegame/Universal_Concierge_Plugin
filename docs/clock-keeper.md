# The clock keeper

Counts how far each project is and publishes it under the name `clock/progress`, which the
Homestead Office shows as the progress strip and the wall board. Nobody works out a percentage:
whoever decides a step's state records it, or a rules file says how to count it from the
project's own repository, and the keeper counts and publishes in the same go.

It is part of the Concierge (`crates/core/src/clock`). Nothing else has to be installed, except
`git` on a computer that counts from a repository.

## Names in the store

| Name | What it holds |
|---|---|
| `clock/projects` | The register (`clock-projects/2`): the projects in order, each with its step file inside. One name and one record are the whole state, so a change is published by a single bind, is never half done, and is kept while the name is bound. |
| `clock/progress` | The count, read by the Office. |
| `clock/health` | Whether the last count worked, and why not. Written only when that changes. The Office shows it when it says `failing`. |

Step files are inside the register because the store's clean-up keeps only what a name is bound
to and what that record links to, and an id written inside a record's JSON is not a link. An
older register (`clock-projects/1`) that names separate step files is still read while they
exist, and becomes a new one at the next change. When they are gone, `recover` rebuilds them from
the last count, and only when that count was made from exactly that register.

## Commands

```
concierge-plugin clock set PROJECT N todo|partial|done --by LABEL [--evidence TEXT]
concierge-plugin clock units PROJECT N [--accepted A] [--planned P] [--source TEXT]
                             [--provisional|--final] [--evidence TEXT] --by LABEL
concierge-plugin clock note PROJECT --text TEXT --by LABEL
concierge-plugin clock show [PROJECT]
concierge-plugin clock check
concierge-plugin clock measure
concierge-plugin clock sync [--rules FILE_OR_FOLDER] [--preview]
```

The owner's decisions also take `--words "the owner's own words"`, which are kept with the
project: `status`, `add-project`, `add-step`, `rename-step`, `drop-step`, `seed` and `recover`.
`concierge-plugin clock help` lists them all.

`partial` and `done` need evidence that starts with something that can be looked up: a room clock
(`#175`) or a file (`docs/REPORT.md`), then any words, 120 characters at most.

## Counting from the project itself

A rules file in the store's `clock-rules` folder (`~/.concierge/clock-rules/`) names a project's
git repository and the steps to count from it. See `clock-rules/example.json`. While the
Concierge window is open it counts 15 seconds after opening and every two minutes after that.
With no rules file it does nothing; to turn it off, take the file away.

- `"count": "lessons"`: lessons (`content/lessons/<grade>/<subject>/<lesson>/v<n>/lesson.json`)
  whose newest version on `accepted_ref` is in `format`, out of all the ones on `accepted_ref` and
  `lesson_refs` that match `grade`, `subject` or `lessons`. `expected` gives the number for grades
  not written yet; the total is then provisional.
- `"count": "branches"`: branches named `prefix…` whose work is in `accepted_ref`, out of all of
  them. Only the newest of `x`, `x-v2`, `x-v3` counts, and `ignore` (`*` and `?`) leaves names out.
- `plan`: a phase in the plan's table that no rule counts becomes a step not started, and goes
  again when the plan drops it.

So the percentage falls as well as rises: when lessons are added, when the plan gains a phase, when
a new part is started, and when merged work is taken back out. The note under the bar says by how
much and when.

A counted step cannot be set by hand. A step that rests on a person's judgement (a child tried it,
the owner approved it) has no rule and is recorded with `set`. Only what the repository shows is
counted: work that is not merged, or is kept elsewhere, is not seen.

## Rules it keeps

- Each step counts the same. A step with units counts as its exact fraction, `done` as 1 and
  `partial` as half; halves round up. The Office checks the published number with the same sum.
- At most 12 projects, 40 steps a project, 120 characters a name and 256 KiB in all: the Office's
  own limits. What goes past them is refused, and nothing is changed.
- If anything is bad, nothing is published: the last good count stays and `clock/health` says why.
- An unchanged count is not written again.
- Every name is bound strictly: only if the record is in the store and the name is still bound to
  what this run read. A record the clean-up removed in between is written and bound again, three
  times at most.

## What it cannot do

- Every agent writes to the store with the same key. `--by` and `--words` are what the caller
  typed: a record, not proof of who it was.
- Keepers on one computer take turns. A program that writes these names some other way is not held
  back, but the strict bind notices, and refuses.
- Only what a name is bound to is kept. The history that stays is what the register carries: each
  step's last change and each project's last 50 owner decisions.
