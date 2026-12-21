"""Claude App (Claude Desktop) transcript -> host-neutral Envelope translation.

Tier-4 (observe-only): read Claude App's local session JSON/JSONL transcripts.
No proxy, no external keys. Pure mapping. Output shapes match ``crates/core/src/event.rs``.
"""
from __future__ import annotations

import json
import os
import sys
from typing import Any, Dict, Iterable, List, Optional

_MAX_FIELD = 8192

def envelope(host_id: str, session_id: str, ts: str, event_type: str, project_id: Optional[str] = None, reasoning: Optional[Dict[str, Any]] = None, **fields) -> Dict[str, Any]:
    env = {
        "host_id": host_id,
        "session_id": session_id,
        "ts": ts,
        "type": event_type,
    }
    if project_id:
        env["project_id"] = project_id
    if reasoning:
        env["reasoning"] = reasoning
    for key, value in fields.items():
        if value is not None:
            env[key] = value
    return env

def _compact(value: Any) -> Optional[str]:
    if value is None:
        return None
    if isinstance(value, str):
        return value[:_MAX_FIELD]
    try:
        return json.dumps(value, ensure_ascii=False, separators=(",", ":"))[:_MAX_FIELD]
    except (TypeError, ValueError):
        return str(value)[:_MAX_FIELD]

def translate_messages(messages: List[Dict[str, Any]], host_id: str = "claude-app", session_id: str = "claude-app-session", project_id: Optional[str] = None) -> List[Dict[str, Any]]:
    out: List[Dict[str, Any]] = []
    if not messages:
        return out

    initial_ts = messages[0].get("created_at") or messages[0].get("timestamp") or "1970-01-01T00:00:00Z"
    out.append(envelope(host_id, session_id, initial_ts, "session_started", project_id=project_id))

    for msg in messages:
        if not isinstance(msg, dict):
            continue
        ts = msg.get("created_at") or msg.get("timestamp") or initial_ts
        role = msg.get("sender") or msg.get("role") or "unknown"

        pending_reasoning: Optional[Dict[str, Any]] = None

        content = msg.get("content")
        text_val = msg.get("text")

        if isinstance(content, list):
            for block in content:
                if not isinstance(block, dict):
                    continue
                btype = block.get("type")
                if btype == "thinking":
                    thinking_txt = block.get("thinking")
                    if thinking_txt:
                        pending_reasoning = {"text": thinking_txt, "source": "thinking"}
                elif btype == "text":
                    txt = block.get("text")
                    if txt and txt.strip():
                        if role in ("human", "user"):
                            out.append(envelope(host_id, session_id, ts, "user_prompt", project_id=project_id, text=txt))
                        else:
                            out.append(envelope(host_id, session_id, ts, "model_response", project_id=project_id, text=txt, reasoning=pending_reasoning))
                            pending_reasoning = None
                elif btype == "tool_use":
                    tool_name = block.get("name") or "tool"
                    args = block.get("input")
                    out.append(envelope(host_id, session_id, ts, "tool_call_started", project_id=project_id, tool=tool_name, args_json=_compact(args)))
                elif btype == "tool_result":
                    tool_name = block.get("name") or block.get("tool_use_id") or "tool"
                    is_error = bool(block.get("is_error", False))
                    res_content = block.get("content")
                    out.append(envelope(host_id, session_id, ts, "tool_call_finished", project_id=project_id, tool=tool_name, ok=not is_error, result_json=_compact(res_content)))
        elif isinstance(content, str) and content.strip():
            if role in ("human", "user"):
                out.append(envelope(host_id, session_id, ts, "user_prompt", project_id=project_id, text=content))
            else:
                out.append(envelope(host_id, session_id, ts, "model_response", project_id=project_id, text=content))
        elif text_val and text_val.strip():
            if role in ("human", "user"):
                out.append(envelope(host_id, session_id, ts, "user_prompt", project_id=project_id, text=text_val))
            else:
                out.append(envelope(host_id, session_id, ts, "model_response", project_id=project_id, text=text_val))

    final_ts = messages[-1].get("created_at") or messages[-1].get("timestamp") or initial_ts
    out.append(envelope(host_id, session_id, final_ts, "session_ended", project_id=project_id))
    return out

def translate(data: Any, host_id: str = "claude-app", session_id: Optional[str] = None, project_id: Optional[str] = None) -> List[Dict[str, Any]]:
    if isinstance(data, dict):
        sid = session_id or data.get("id") or data.get("uuid") or "claude-app-session"
        pid = project_id or data.get("name") or data.get("title")
        messages = data.get("chat_messages") or data.get("messages") or []
        return translate_messages(messages, host_id=host_id, session_id=sid, project_id=pid)
    elif isinstance(data, list):
        out = []
        for idx, item in enumerate(data):
            if isinstance(item, dict) and ("chat_messages" in item or "messages" in item):
                out.extend(translate(item, host_id=host_id, project_id=project_id))
            elif isinstance(item, dict):
                # Assume list of messages
                sid = session_id or "claude-app-session"
                return translate_messages(data, host_id=host_id, session_id=sid, project_id=project_id)
        return out
    return []

def _main(argv: List[str]) -> int:
    if not argv:
        print("usage: translate.py <transcript.json> [more...] > events.jsonl", file=sys.stderr)
        print("  pipe to: concierge-plugin ingest -", file=sys.stderr)
        return 2
    for path in argv:
        if not os.path.exists(path):
            continue
        with open(path, encoding="utf-8") as fh:
            try:
                data = json.load(fh)
            except Exception as e:
                print(f"error parsing {path}: {e}", file=sys.stderr)
                continue
        events = translate(data)
        for env in events:
            sys.stdout.write(json.dumps(env, ensure_ascii=False) + "\n")
    return 0

if __name__ == "__main__":
    raise SystemExit(_main(sys.argv[1:]))
