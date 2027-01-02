# Aider adapter (Tier-4, one-shot backfill)

Imports an **Aider** session transcript into the Universal Concierge Plugin's
host-neutral JSONL stream — observe-only, no proxy, no keys.

## Where the data is
Aider appends a Markdown transcript to **`.aider.chat.history.md`** in the repo
you run it in (also `~/.aider.chat.history.md` for some setups).

## What it does
Parses the Markdown by line prefix (per aider's `io.py append_chat_history`):

| Aider line | Concierge event |
|---|---|
| `# aider chat started at <ts>` | new `session_started` (+ `session_ended` for the previous one) |
| `#### <text>` (consecutive lines merge) | `user_prompt {text}` |
| unprefixed prose / code blocks | `model_response {text}` |
| `> Applied edit to <path>` | `file_written {path}` |
| other `> …` console lines (tokens, warnings) | skipped |

## Use
The app captures these by itself once the harness is attached in the Brain tab. To import
files by hand, such as old ones or ones from another computer:

```sh
concierge-plugin import aider /path/to/repo/.aider.chat.history.md
```
Records are named by their content, so importing the same file again adds nothing.

## Code and tests
In Rust, in `crates/adapter-aider`: `cargo test -p concierge-adapter-aider`.

## Grounding note
Built from aider's documented history format (`# aider chat started at`, `#### `
user prefix, `> ` blockquoted console lines), confirmed against aider's `io.py`
source. No local `.aider.chat.history.md` was on the build machine to validate
against — confirm against your real transcript; the parser tolerates blank lines,
missing timestamps, and multiple sessions per file.
