# Gemini CLI adapter (Tier-4, observe-only)

Translates **Gemini CLI** chat sessions into the Universal Concierge Plugin's
host-neutral JSONL stream. **Observe-only** — reads Gemini's own session files,
never proxies traffic or touches API keys (Fidelity Ladder Tier 4; Decision 0009).

## What it reads
Gemini CLI records sessions to `~/.gemini/tmp/<project>/chats/session-*.jsonl`
(newline-delimited JSON).

| Gemini record | Concierge event |
|---|---|
| header `{sessionId, startTime, …}` | `session_started` |
| `type:"user"`, `content:[{text}]` | `user_prompt {text}` |
| `type:"gemini"`, `content`, `thoughts` | `model_response {text, reasoning}` (thoughts → `reasoning{source:"thinking"}`) |
| `type:"gemini"`, `toolCalls:[{name,args,result,status}]` | `tool_call_started` + `tool_call_finished` per call |
| `{"$set":…}` stream deltas, `type:"info"` | ignored |

## Use
The app captures these by itself once the harness is attached in the Brain tab. To import
files by hand, such as old ones or ones from another computer:

```sh
concierge-plugin import gemini ~/.gemini/tmp/*/chats/session-*.jsonl
```
Records are named by their content, so importing the same file again adds nothing.

## Code and tests
In Rust, in `crates/adapter-gemini`: `cargo test -p concierge-adapter-gemini`.

Verified against a real session file (0 invalid envelopes).
