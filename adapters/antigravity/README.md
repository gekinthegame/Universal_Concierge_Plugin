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
```sh
python3 translate.py ~/.gemini/antigravity-ide/brain/*/.system_generated/logs/transcript.jsonl | concierge-plugin ingest -
```
Content-addressed ingest de-dupes by CID, so re-runs are safe.

## Test
```sh
python3 test_translate.py     # 5 self-contained unit tests
```
