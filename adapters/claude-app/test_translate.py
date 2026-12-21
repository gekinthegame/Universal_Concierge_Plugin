"""Unit tests for Claude App (Claude Desktop) python adapter translation."""
import unittest
from translate import translate, translate_messages

class TestClaudeAppTranslate(unittest.TestCase):

    def test_basic_conversation_translation(self):
        data = {
            "id": "conv-101",
            "name": "Design Session",
            "chat_messages": [
                {
                    "sender": "human",
                    "created_at": "2026-10-07T12:00:00Z",
                    "text": "Hello Claude!"
                },
                {
                    "sender": "assistant",
                    "created_at": "2026-10-07T12:00:02Z",
                    "content": [
                        {"type": "thinking", "thinking": "Pondering reply"},
                        {"type": "text", "text": "Hello human!"}
                    ]
                }
            ]
        }

        events = translate(data)
        self.assertEqual(len(events), 4) # session_started, user_prompt, model_response, session_ended
        self.assertEqual(events[0]["type"], "session_started")
        self.assertEqual(events[1]["type"], "user_prompt")
        self.assertEqual(events[1]["text"], "Hello Claude!")
        self.assertEqual(events[2]["type"], "model_response")
        self.assertEqual(events[2]["text"], "Hello human!")
        self.assertEqual(events[2]["reasoning"]["text"], "Pondering reply")
        self.assertEqual(events[3]["type"], "session_ended")

    def test_tool_use_translation(self):
        messages = [
            {
                "sender": "human",
                "timestamp": "2026-10-07T12:00:00Z",
                "text": "Run analysis"
            },
            {
                "sender": "assistant",
                "timestamp": "2026-10-07T12:00:03Z",
                "content": [
                    {"type": "tool_use", "name": "run_script", "input": {"file": "analyze.py"}},
                    {"type": "tool_result", "name": "run_script", "content": "Done", "is_error": False}
                ]
            }
        ]

        events = translate_messages(messages, session_id="test-tool-session")
        self.assertEqual(len(events), 5) # session_started, user_prompt, tool_call_started, tool_call_finished, session_ended
        self.assertEqual(events[2]["type"], "tool_call_started")
        self.assertEqual(events[2]["tool"], "run_script")
        self.assertEqual(events[3]["type"], "tool_call_finished")
        self.assertTrue(events[3]["ok"])

if __name__ == "__main__":
    unittest.main()
