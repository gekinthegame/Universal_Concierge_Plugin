# Antigravity Adapter (Tier-4, observe-only)

Translates **Antigravity IDE** transcript logs into the Universal Concierge Plugin's
host-neutral JSONL stream. **Observe-only** — reads Antigravity's own transcript files,
never proxies traffic or touches API keys (Fidelity Ladder Tier 4).

## What it reads
Antigravity records each session's steps to `~/.gemini/antigravity-ide/brain/<session-uuid>/.system_generated/logs/transcript.jsonl`
(newline-delimited JSON).

| Antigravity record | Concierge event |
|---|---|
| First record | `session_started` |
| `type:"USER_INPUT"`, `content:"<USER_REQUEST>...</USER_REQUEST>"` | `user_prompt {text}` |
| `type:"PLANNER_RESPONSE"`, `content` | `model_response {text}` |
| `type:"PLANNER_RESPONSE"`, `tool_calls:[...]` | `tool_call_started` per tool call |
| Tool steps (e.g. `type:"LIST_DIRECTORY"`) | `tool_call_finished {tool, ok, result_json}` |
| End of file | `session_ended` |

## Use
The app captures these by itself once the harness is attached in the Brain tab. To import
files by hand, such as old ones or ones from another computer:

```sh
concierge-plugin import antigravity ~/.gemini/antigravity-ide/brain/*/.system_generated/logs/transcript.jsonl
```
Records are named by their content, so importing the same file again adds nothing.

## Code and tests
In Rust, in `crates/adapter-antigravity`: `cargo test -p concierge-adapter-antigravity`.
