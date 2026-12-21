# Claude Cowork adapter (Tier-4, observe-only)

Translates a **Claude Cowork** session transcript into the Universal Concierge
Plugin's host-neutral JSONL stream, so Cowork work lands in your IPLD memory like
every other harness. **Observe-only** — it reads a transcript file off disk, never
proxies traffic or touches API keys (Fidelity Ladder Tier 4).

## What it reads

Cowork runs on the Claude Agent SDK, so its transcript is the same JSON-Lines shape
Claude Code writes — one object per line, with the model's text, extended-thinking,
and tool calls:

```
{"type":"user"|"assistant","message":{"role","content": str | [blocks]},
 "timestamp":"ISO-8601","sessionId":"...","cwd":"..."}
```

Content blocks: `text` · `thinking` · `tool_use {id,name,input}` ·
`tool_result {tool_use_id,content,is_error?}`.

| Cowork transcript | Concierge event |
|---|---|
| first line | `session_started {cwd}` |
| user text | `user_prompt {text}` |
| assistant text | `model_response {text, reasoning?}` (reasoning = thinking) |
| assistant `tool_use` | `tool_call_started {tool, args_json, reasoning?}` |
| user `tool_result` | `tool_call_finished {tool, ok, result_json}` |
| `Read` / `Write` / `Edit` / `MultiEdit` / `NotebookEdit` | + `file_read` / `file_written {path}` |
| end | `session_ended` |

`tool_result` blocks don't name their tool, so it's resolved by `tool_use_id` from the
`tool_use` that opened the call — the same pairing Claude Code uses. The model's
extended-thinking rides the `model_response` (and the tool_use issued in the same turn)
as `reasoning = {text, source:"thinking"}`, so the "why" stays with the step.

## Use

```sh
python3 translate.py /path/to/session.jsonl | concierge-plugin ingest -
python3 translate.py /path/to/sessions-dir  | concierge-plugin ingest -   # every *.jsonl
python3 translate.py | concierge-plugin ingest -                          # best-effort default
```

The default location is probed best-effort
(`~/Library/Application Support/Claude/local-agent-mode-sessions`), or set
`CONCIERGE_COWORK_TRANSCRIPTS` to point at your transcripts explicitly.

## Test

```sh
python3 test_translate.py     # 6 tests, incl. a .jsonl round-trip
```

## Note on grounding

Built against the Claude Agent SDK / Claude Code transcript schema (the same format the
`claude-code` adapter parses). Cowork's on-disk transcript **location** is not yet stable
across versions and was not confirmed on the build machine — point `translate.py` at a real
Cowork transcript (or set `CONCIERGE_COWORK_TRANSCRIPTS`) and confirm the path once. The
reader tolerates missing fields and version drift; meta/summary lines are skipped.

## Surfacing it in the Brain tab (follow-on)

This script is the adapter *core*. To make Cowork appear as an attachable harness in the
GUI's Brain tab (alongside Antigravity / Claude Code — "attach to capture into memory"),
the GUI still needs a `cowork` harness row + `/api/cowork/attach|detach|ingest` endpoints
and a transcript-presence check, mirroring the existing harness wiring. Tracked separately.
