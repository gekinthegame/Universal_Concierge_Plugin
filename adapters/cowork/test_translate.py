"""Tests for the Cowork -> host-neutral translation. Run: python3 test_translate.py"""
from __future__ import annotations

import json
import os
import tempfile

import translate as T


def _transcript():
    return [
        {"type": "user", "timestamp": "2026-06-23T10:00:00Z", "sessionId": "s1",
         "cwd": "/Users/x/UCP", "message": {"role": "user", "content": "Build the thing"}},
        {"type": "assistant", "timestamp": "2026-06-23T10:00:01Z", "sessionId": "s1",
         "message": {"role": "assistant", "content": [
             {"type": "thinking", "thinking": "I should write a file"},
             {"type": "text", "text": "Sure, writing it now."},
             {"type": "tool_use", "id": "tu1", "name": "Write",
              "input": {"file_path": "/Users/x/UCP/a.txt", "content": "hi"}},
         ]}},
        {"type": "user", "timestamp": "2026-06-23T10:00:02Z", "sessionId": "s1",
         "message": {"role": "user", "content": [
             {"type": "tool_result", "tool_use_id": "tu1", "content": "ok"}]}},
        {"type": "assistant", "timestamp": "2026-06-23T10:00:03Z", "sessionId": "s1",
         "message": {"role": "assistant", "content": [
             {"type": "tool_use", "id": "tu2", "name": "Read",
              "input": {"file_path": "/Users/x/UCP/a.txt"}}]}},
        {"type": "user", "timestamp": "2026-06-23T10:00:04Z", "sessionId": "s1",
         "message": {"role": "user", "content": [
             {"type": "tool_result", "tool_use_id": "tu2", "content": "hi", "is_error": True}]}},
    ]


def test_event_sequence():
    out = T.translate(_transcript())
    types = [e["type"] for e in out]
    assert types == [
        "session_started", "user_prompt", "model_response", "tool_call_started",
        "tool_call_finished", "file_written", "tool_call_started", "tool_call_finished",
        "file_read", "session_ended",
    ], types


def test_envelope_fields():
    out = T.translate(_transcript())
    assert all(e["host_id"] == "claude-cowork" for e in out)
    assert all(e["session_id"] == "s1" for e in out)
    assert all(e.get("project_id") == "UCP" for e in out)
    start = out[0]
    assert start["cwd"] == "/Users/x/UCP"
    assert out[1]["text"] == "Build the thing"


def test_reasoning_rides_response_and_first_tool():
    out = T.translate(_transcript())
    resp = out[2]
    assert resp["type"] == "model_response" and resp["text"] == "Sure, writing it now."
    assert resp["reasoning"] == {"text": "I should write a file", "source": "thinking"}
    # The tool_use issued in the same message carries the same reasoning.
    started = out[3]
    assert started["type"] == "tool_call_started" and started["tool"] == "Write"
    assert started["reasoning"]["text"] == "I should write a file"
    assert json.loads(started["args_json"])["file_path"] == "/Users/x/UCP/a.txt"


def test_tool_result_pairs_by_id_and_file_events():
    out = T.translate(_transcript())
    write_done = out[4]
    assert write_done["type"] == "tool_call_finished" and write_done["tool"] == "Write"
    assert write_done["ok"] is True and write_done["result_json"] == "ok"
    assert out[5] == {"host_id": "claude-cowork", "session_id": "s1",
                      "ts": "2026-06-23T10:00:02Z", "type": "file_written",
                      "project_id": "UCP", "path": "/Users/x/UCP/a.txt"}
    read_done = out[7]
    assert read_done["type"] == "tool_call_finished" and read_done["tool"] == "Read"
    assert read_done["ok"] is False  # is_error -> ok False
    assert out[8]["type"] == "file_read" and out[8]["path"] == "/Users/x/UCP/a.txt"


def test_file_roundtrip_via_reader():
    """Write the transcript to a .jsonl, read it back, and confirm identical output."""
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "session.jsonl")
        with open(path, "w", encoding="utf-8") as fh:
            for line in _transcript():
                fh.write(json.dumps(line) + "\n")
        from_file = T.translate(T.read_transcript(path))
    from_dicts = T.translate(_transcript())
    assert from_file == from_dicts


def test_plain_string_content_and_meta_lines_ignored():
    lines = [
        {"type": "summary", "summary": "ignored meta line"},
        {"type": "user", "sessionId": "s2", "cwd": "/p", "message": {"role": "user", "content": "hi"}},
        {"type": "assistant", "sessionId": "s2", "message": {"role": "assistant", "content": "hello back"}},
    ]
    out = T.translate(lines)
    assert [e["type"] for e in out] == ["session_started", "user_prompt", "model_response", "session_ended"]
    assert out[2]["text"] == "hello back" and "reasoning" not in out[2]


if __name__ == "__main__":
    tests = [v for k, v in sorted(globals().items()) if k.startswith("test_") and callable(v)]
    passed = 0
    for test in tests:
        test()
        passed += 1
        print(f"  ok  {test.__name__}")
    print(f"\n{passed}/{len(tests)} passed")
