# AutoGPT adapter (Tier-4, one-shot backfill)

Imports an **AutoGPT** run into the Universal Concierge Plugin's host-neutral JSONL
stream — observe-only, no proxy, no keys.

## Where the data is
AutoGPT (classic) drives the model in a loop; each cycle the model returns a
structured JSON response (`thoughts{…}` + `command{name,args}`). Capture those
cycle responses to a file (a JSON array, JSONL, or a run wrapper with a
`history`/`cycles` array). Agent state lives under `data/agents/<name>/` and a
human-readable trace under `logs/` — this adapter reads the **structured JSON**.

## What it does

| AutoGPT field | Concierge event |
|---|---|
| `ai_name` | `memory_recorded` |
| `ai_goals[]` / `task` | `user_prompt {text}` (the human's objective) |
| `thoughts.speak` / `.text` | `model_response {text, reasoning}` |
| ‎ — `reasoning` = `reasoning` + `plan` + `criticism` | |
| `command {name, args}` | `tool_call_started {tool, args_json}` |
| `write_to_file` / `write_file` (with a filename) | + `file_written {path}` |
| `read_file` (with a filename) | + `file_read {path}` |
| `task_complete` / `finish` / `do_nothing` | no tool call |

## Use
```sh
concierge-plugin import autogpt run.json      # an array, one cycle, or {history:[…]}
concierge-plugin import autogpt run.jsonl     # one cycle per line
```
Records are named by their content, so importing the same file again adds nothing.

## Code and tests
In Rust, in `crates/adapter-jsonl/src/chats.rs`: `cargo test -p concierge-adapter-jsonl chats`.

## Grounding note
Built from AutoGPT's documented cycle-response contract (`thoughts.{text,reasoning,
plan,criticism,speak}` + `command.{name,args}`). No local AutoGPT run was on the
build machine to validate against — confirm against your real run; the parser
accepts a JSON array, JSONL, a single cycle, or a `{ai_name, ai_goals, history:[…]}`
wrapper. AutoGPT command names vary by version; file detection covers the common
`write_to_file`/`read_file` set — extend `autogpt_cycle` if yours differ.
