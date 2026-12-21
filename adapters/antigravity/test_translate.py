"""Tests for the Antigravity transcript -> host-neutral envelope translation.

Self-contained (no pytest): ``python3 test_translate.py``.
"""
from __future__ import annotations

import translate


def run(records, **kw):
    return translate.translate(records, **kw)


REC_USER = {
    "step_index": 0,
    "source": "USER_EXPLICIT",
    "type": "USER_INPUT",
    "status": "DONE",
    "created_at": "2026-06-20T12:38:39Z",
    "content": "<USER_REQUEST>\nWhat do you think?\n</USER_REQUEST>"
}

REC_PLANNER = {
    "step_index": 3,
    "source": "MODEL",
    "type": "PLANNER_RESPONSE",
    "status": "DONE",
    "created_at": "2026-06-20T12:38:40Z",
    "content": "Let's check",
    "tool_calls": [{"name": "list_dir", "args": {"DirectoryPath": "/Users"}, "toolAction": "Listing", "toolSummary": "List"}]
}

REC_TOOL_FINISH = {
    "step_index": 4,
    "source": "MODEL",
    "type": "LIST_DIRECTORY",
    "status": "DONE",
    "created_at": "2026-06-20T12:38:41Z",
    "content": "file1"
}


def test_first_record_starts_session():
    out = run([REC_USER])
    assert out[0]["type"] == "session_started"
    assert out[0]["session_id"] == "antigravity-session"
    assert out[-1]["type"] == "session_ended"


def test_user_prompt_cleaned():
    out = run([REC_USER])
    up = [e for e in out if e["type"] == "user_prompt"][0]
    assert up["text"] == "What do you think?"


def test_planner_response_and_tool_calls():
    out = run([REC_USER, REC_PLANNER])

    started = [e for e in out if e["type"] == "tool_call_started"][0]
    assert started["tool"] == "list_dir"
    assert started["args_json"] == '{"DirectoryPath":"/Users"}'

    resp = [e for e in out if e["type"] == "model_response"][0]
    assert resp["text"] == "Let's check"


def test_tool_finish():
    out = run([REC_USER, REC_PLANNER, REC_TOOL_FINISH])

    finished = [e for e in out if e["type"] == "tool_call_finished"][0]
    assert finished["tool"] == "list_dir"
    assert finished["ok"] is True
    assert finished["result_json"] == "file1"


def test_every_envelope_has_required_keys():
    out = run([REC_USER], project_id="proj")
    for env in out:
        assert {"host_id", "session_id", "ts", "type"} <= set(env)
        assert env["host_id"] == "antigravity"
        assert env.get("project_id") == "proj"


def _main():
    tests = [v for k, v in sorted(globals().items()) if k.startswith("test_")]
    for t in tests:
        t()
        print(f"ok  {t.__name__}")
    print(f"\n{len(tests)} passed")


if __name__ == "__main__":
    _main()
