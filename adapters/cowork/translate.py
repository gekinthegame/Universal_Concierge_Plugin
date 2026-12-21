"""Claude Cowork -> host-neutral Envelope translation.

Tier-4 (observe-only): read a Cowork session **transcript** off disk and map it to
the Concierge host-neutral event stream. No proxy, no API keys, never blocks the
session. Output shapes match ``crates/core/src/event.rs`` and the other adapters:

    {"host_id", "session_id", "ts", "type", "project_id"?, <event fields...>}

Cowork runs on the Claude Agent SDK, so its transcript is the same JSON-Lines shape
Claude Code writes — one object per line:

    {"type":"user"|"assistant", "message":{"role", "content": str | [blocks]},
     "timestamp":"ISO-8601", "sessionId":"...", "cwd":"..."}

Content blocks: ``{"type":"text","text"}`` · ``{"type":"thinking","thinking"}`` ·
``{"type":"tool_use","id","name","input"}`` · ``{"type":"tool_result","tool_use_id",
"content","is_error"?}``.

Mapping (one transcript -> ordered envelopes):

    first line                 -> session_started {cwd?}
    user text                  -> user_prompt {text}
    assistant text             -> model_response {text, reasoning?}   (reasoning = thinking)
    assistant tool_use         -> tool_call_started {tool, args_json?, reasoning?}
    user  tool_result          -> tool_call_finished {tool, ok, result_json?}
                                  (+ file_read / file_written for file tools)
    end                        -> session_ended

`tool_result` blocks don't name their tool, so we resolve it by ``tool_use_id`` from
the ``tool_use`` that opened the call (same pairing Claude Code uses). The pure
``translate`` function is I/O-free and unit-tested; ``read_transcript`` is the reader.
"""
from __future__ import annotations

import datetime
import json
import os
from typing import Any, Dict, Iterable, List, Optional, Tuple

HOST_ID = "claude-cowork"

# Agent-SDK file tools -> was the file written (vs. read)? (Mirrors the claude-code adapter.)
FILE_TOOLS = {
    "Read": False,
    "Write": True,
    "Edit": True,
    "MultiEdit": True,
    "NotebookEdit": True,
}

# Cap embedded JSON so a giant tool result never bloats a memory node.
_MAX_FIELD = 8192


def _now() -> str:
    return datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def envelope(host_id, session_id, ts, event_type, project_id=None, **fields):
    """Build a host-neutral envelope; ``None`` fields are omitted."""
    env: Dict[str, Any] = {
        "host_id": host_id,
        "session_id": session_id,
        "ts": ts,
        "type": event_type,
    }
    if project_id:
        env["project_id"] = project_id
    for key, value in fields.items():
        if value is not None:
            env[key] = value
    return env


def project_id(cwd: Optional[str]) -> Optional[str]:
    """A short project label from the working directory's basename."""
    if not cwd:
        return None
    base = os.path.basename(os.path.normpath(cwd))
    return base or None


def reasoning_block(thinking: Optional[str], source: str = "thinking") -> Optional[Dict[str, Any]]:
    """A host-neutral ``reasoning`` object, or ``None`` when there is no thinking.

    ``source`` stays honest: ``"thinking"`` is genuine extended-thinking tokens —
    never label inline preamble as thinking (ADAPTER_CONTRACT.md).
    """
    if not thinking:
        return None
    return {"text": thinking[:_MAX_FIELD], "source": source}


def translate(lines: Iterable[Any], host_id: str = HOST_ID) -> List[Dict[str, Any]]:
    """Map one Cowork transcript (raw JSONL strings or pre-parsed dicts) to ordered
    host-neutral envelopes. Pure: no file or network I/O."""
    out: List[Dict[str, Any]] = []
    session_id: Optional[str] = None
    pid: Optional[str] = None
    cwd: Optional[str] = None
    started = False
    last_ts: Optional[str] = None
    tool_index: Dict[str, Tuple[str, Any]] = {}  # tool_use_id -> (tool_name, tool_input)

    for raw in lines:
        obj = raw if isinstance(raw, dict) else _loads_line(raw)
        if not obj:
            continue
        ts = obj.get("timestamp") or last_ts or _now()
        last_ts = ts
        session_id = obj.get("sessionId") or obj.get("session_id") or session_id or "cowork-session"
        if cwd is None:
            cwd = obj.get("cwd")
            pid = project_id(cwd)

        message = obj.get("message") or {}
        role = obj.get("type") or message.get("role")
        if role not in ("user", "assistant"):
            continue  # system / summary / meta lines carry no captured turn

        if not started:
            out.append(envelope(host_id, session_id, ts, "session_started", project_id=pid, cwd=cwd))
            started = True

        content = message.get("content")

        if role == "user":
            results = _tool_results(content)
            if results:
                for result in results:
                    tid = result.get("tool_use_id")
                    name, inp = tool_index.get(tid, ("tool", None))
                    out.append(envelope(
                        host_id, session_id, ts, "tool_call_finished",
                        project_id=pid, tool=name, ok=not _is_error(result),
                        result_json=_compact(result.get("content")),
                    ))
                    file_event = _file_event(host_id, session_id, ts, name, inp, pid)
                    if file_event:
                        out.append(file_event)
            else:
                text = _text_of(content)
                if text:
                    out.append(envelope(host_id, session_id, ts, "user_prompt", project_id=pid, text=text))

        elif role == "assistant":
            reasoning = reasoning_block(_thinking_of(content))
            text = _text_of(content)
            if text:
                out.append(envelope(
                    host_id, session_id, ts, "model_response",
                    project_id=pid, text=text, reasoning=reasoning,
                ))
            if isinstance(content, list):
                for block in content:
                    if isinstance(block, dict) and block.get("type") == "tool_use":
                        name = block.get("name") or "tool"
                        inp = block.get("input")
                        tid = block.get("id")
                        if tid:
                            tool_index[tid] = (name, inp)
                        out.append(envelope(
                            host_id, session_id, ts, "tool_call_started",
                            project_id=pid, tool=name, args_json=_compact(inp), reasoning=reasoning,
                        ))

    if started:
        out.append(envelope(host_id, session_id, last_ts or _now(), "session_ended", project_id=pid))
    return out


# ── content-block helpers (shared shape with the claude-code adapter) ─────────

def _text_of(content: Any) -> Optional[str]:
    if isinstance(content, str):
        return content or None
    if isinstance(content, list):
        parts = [
            block.get("text") or ""
            for block in content
            if isinstance(block, dict) and block.get("type") == "text"
        ]
        joined = "\n".join(part for part in parts if part)
        return joined or None
    return None


def _thinking_of(content: Any) -> Optional[str]:
    """Join readable extended-thinking blocks; skip encrypted ``redacted_thinking``."""
    if isinstance(content, list):
        parts = [
            block.get("thinking") or ""
            for block in content
            if isinstance(block, dict) and block.get("type") == "thinking"
        ]
        joined = "\n".join(part for part in parts if part)
        return joined or None
    return None


def _tool_results(content: Any) -> List[Dict[str, Any]]:
    if isinstance(content, list):
        return [b for b in content if isinstance(b, dict) and b.get("type") == "tool_result"]
    return []


def _is_error(result: Dict[str, Any]) -> bool:
    if result.get("is_error"):
        return True
    inner = result.get("content")
    if isinstance(inner, dict) and (inner.get("is_error") or inner.get("error")):
        return True
    return False


def _file_event(host_id, session_id, ts, tool, tool_input, pid):
    if tool not in FILE_TOOLS:
        return None
    inp = tool_input or {}
    path = inp.get("file_path") or inp.get("path") or inp.get("notebook_path")
    if not path:
        return None
    etype = "file_written" if FILE_TOOLS[tool] else "file_read"
    return envelope(host_id, session_id, ts, etype, project_id=pid, path=path)


def _compact(value: Any) -> Optional[str]:
    if value is None:
        return None
    if isinstance(value, str):
        return value[:_MAX_FIELD]
    try:
        return json.dumps(value, ensure_ascii=False, separators=(",", ":"))[:_MAX_FIELD]
    except (TypeError, ValueError):
        return str(value)[:_MAX_FIELD]


def _loads_line(line: Any) -> Optional[Dict[str, Any]]:
    if not isinstance(line, str):
        return None
    line = line.strip()
    if not line:
        return None
    try:
        obj = json.loads(line)
        return obj if isinstance(obj, dict) else None
    except (json.JSONDecodeError, ValueError):
        return None


# ── transcript reading (the I/O half) ────────────────────────────────────────

def read_transcript(path: str) -> List[str]:
    """Read a Cowork transcript ``.jsonl`` (one session) into raw lines."""
    with open(path, "r", encoding="utf-8") as handle:
        return handle.readlines()


def _iter_transcripts(path: str) -> List[str]:
    """Resolve ``path`` to a list of transcript files: a file as-is, or every
    ``*.jsonl`` under a directory (most-recent first)."""
    if os.path.isdir(path):
        found = []
        for root, _dirs, files in os.walk(path):
            for name in files:
                if name.endswith(".jsonl"):
                    found.append(os.path.join(root, name))
        found.sort(key=lambda p: os.path.getmtime(p), reverse=True)
        return found
    return [path]


def _default_transcripts() -> Optional[str]:
    """Best-effort default location of Cowork session transcripts. **Confirm against
    your real install** (the path is not yet stable across versions) — pass an explicit
    path or set CONCIERGE_COWORK_TRANSCRIPTS to be sure."""
    env = os.getenv("CONCIERGE_COWORK_TRANSCRIPTS")
    if env and os.path.exists(env):
        return env
    candidates = [
        "~/Library/Application Support/Claude/local-agent-mode-sessions",
        "~/.config/Claude/local-agent-mode-sessions",
    ]
    for candidate in candidates:
        resolved = os.path.expanduser(candidate)
        if os.path.isdir(resolved):
            return resolved
    return None


def _main(argv: List[str]) -> int:
    import sys
    path = argv[0] if argv else _default_transcripts()
    if not path:
        print("usage: translate.py <transcript.jsonl | sessions-dir>", file=sys.stderr)
        print("  (default: Cowork local-agent-mode-sessions; or set CONCIERGE_COWORK_TRANSCRIPTS)", file=sys.stderr)
        print("  pipe to: concierge-plugin ingest -", file=sys.stderr)
        return 2
    for transcript in _iter_transcripts(path):
        try:
            lines = read_transcript(transcript)
        except OSError:
            continue
        for env in translate(lines):
            sys.stdout.write(json.dumps(env, ensure_ascii=False) + "\n")
    return 0


if __name__ == "__main__":
    import sys
    raise SystemExit(_main(sys.argv[1:]))
