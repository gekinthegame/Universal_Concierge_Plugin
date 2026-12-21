"""Antigravity transcript -> host-neutral Envelope translation.

Tier-4 (observe-only): read Antigravity's local transcript JSONL, no proxy, no keys.
Pure mapping. Output shapes match ``crates/core/src/event.rs``.
"""
from __future__ import annotations

import json
import os
import re
from typing import Any, Dict, Iterable, List, Optional

_MAX_FIELD = 8192

STEP_TYPE_TO_TOOL = {
    "LIST_DIRECTORY": "list_dir",
    "VIEW_FILE": "view_file",
    "RUN_COMMAND": "run_command",
    "SEARCH_WEB": "search_web",
    "REPLACE_FILE_CONTENT": "replace_file_content",
    "WRITE_TO_FILE": "write_to_file",
    "MULTI_REPLACE_FILE_CONTENT": "multi_replace_file_content",
    "BROWSER_SUBAGENT": "browser_subagent",
    "GENERATE_IMAGE": "generate_image",
    "READ_URL_CONTENT": "read_url_content",
    "ASK_QUESTION": "ask_question",
    "ASK_PERMISSION": "ask_permission",
    "SCHEDULE": "schedule",
    "MANAGE_TASK": "manage_task",
    "LIST_PERMISSIONS": "list_permissions",
}

def envelope(host_id, session_id, ts, event_type, project_id=None, **fields):
    env = {"host_id": host_id, "session_id": session_id, "ts": ts, "type": event_type}
    if project_id:
        env["project_id"] = project_id
    for key, value in fields.items():
        if value is not None:
            env[key] = value
    return env

def clean_user_prompt(content: str) -> str:
    match = re.search(r"<USER_REQUEST>(.*?)</USER_REQUEST>", content, re.DOTALL)
    if match:
        return match.group(1).strip()
    return content.strip()

def _compact(value: Any) -> Optional[str]:
    if value is None:
        return None
    if isinstance(value, str):
        return value[:_MAX_FIELD]
    try:
        return json.dumps(value, ensure_ascii=False, separators=(",", ":"))[:_MAX_FIELD]
    except (TypeError, ValueError):
        return str(value)[:_MAX_FIELD]

def translate(records: Iterable[Dict[str, Any]], host_id: str = "antigravity",
              session_id: Optional[str] = None,
              project_id: Optional[str] = None) -> List[Dict[str, Any]]:
    out: List[Dict[str, Any]] = []
    sid = session_id or "antigravity-session"
    pid = project_id
    started = False

    # First record's timestamp opens the session
    first_record = None
    for r in records:
        if isinstance(r, dict):
            first_record = r
            break

    if first_record:
        ts = first_record.get("created_at") or "1970-01-01T00:00:00Z"
        out.append(envelope(host_id, sid, ts, "session_started", project_id=pid))
        started = True

    for rec in records:
        if not isinstance(rec, dict):
            continue
        ts = rec.get("created_at") or "1970-01-01T00:00:00Z"
        kind = rec.get("type")

        if kind == "USER_INPUT":
            content = rec.get("content")
            if content:
                cleaned = clean_user_prompt(content)
                out.append(envelope(host_id, sid, ts, "user_prompt", project_id=pid, text=cleaned))
        elif kind == "PLANNER_RESPONSE":
            tool_calls = rec.get("tool_calls")
            if isinstance(tool_calls, list):
                for call in tool_calls:
                    name = call.get("name") or "tool"
                    args = call.get("args")
                    out.append(envelope(host_id, sid, ts, "tool_call_started", project_id=pid, tool=name,
                                        args_json=_compact(args)))
            content = rec.get("content")
            if content and content.strip():
                out.append(envelope(host_id, sid, ts, "model_response", project_id=pid, text=content))
        else:
            if kind in STEP_TYPE_TO_TOOL:
                tool_name = STEP_TYPE_TO_TOOL[kind]
                status = rec.get("status")
                ok = status == "DONE"
                result_json = rec.get("content")
                out.append(envelope(host_id, sid, ts, "tool_call_finished", project_id=pid, tool=tool_name,
                                    ok=ok, result_json=_compact(result_json)))

    if started:
        out.append(envelope(host_id, sid, "1970-01-01T00:00:00Z", "session_ended", project_id=pid))
    return out

def _main(argv: List[str]) -> int:
    import sys
    if not argv:
        print("usage: translate.py <transcript.jsonl> [more...]  > events.jsonl", file=sys.stderr)
        print("  pipe to: concierge-plugin ingest -", file=sys.stderr)
        return 2
    for path in argv:
        records = []
        with open(path, encoding="utf-8") as fh:
            for line in fh:
                line = line.strip()
                if not line:
                    continue
                try:
                    records.append(json.loads(line))
                except (json.JSONDecodeError, ValueError):
                    continue
        session_id = None
        # Extract session uuid from path if possible (path matches .../brain/<session-uuid>/...)
        parts = os.path.normpath(path).split(os.sep)
        if "brain" in parts:
            i = parts.index("brain")
            if i + 1 < len(parts):
                session_id = f"antigravity-{parts[i + 1]}"

        for env in translate(records, session_id=session_id):
            sys.stdout.write(json.dumps(env, ensure_ascii=False) + "\n")
    return 0

if __name__ == "__main__":
    import sys
    raise SystemExit(_main(sys.argv[1:]))
