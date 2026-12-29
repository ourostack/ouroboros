import importlib.util
import json
from pathlib import Path
import sqlite3
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch


spec = importlib.util.spec_from_file_location(
    "chat_delivery", Path(__file__).with_name("chat-delivery.py"))
trial = importlib.util.module_from_spec(spec)
spec.loader.exec_module(trial)


class Clock:
    def __init__(self):
        self.now = 0

    def sleep(self, seconds):
        self.now += seconds


class World:
    def __init__(self, clock, stuck=False, children=False):
        self.clock, self.stuck, self.children = clock, stuck, children
        self.bb = self
        self.db = sqlite3.connect(":memory:")
        self.db.executescript(
            "CREATE TABLE turn_attempts(status TEXT); CREATE TABLE jobs(status TEXT);"
            "CREATE TABLE scheduled_tasks(body TEXT); CREATE TABLE arc_records(kind TEXT, body TEXT);")

    def snapshot_bubbles(self):
        finished = 200 if self.children else 90
        return [SimpleNamespace(sender="agent", text=text, edits_applied=0)
                for at, text in [(0, "Starting\nthree\nattempts"),
                                 (finished, "The three names are here."),
                                 (finished + 60, "A late completion recap.")]
                if at <= self.clock.now]

    def db_rows(self, sql):
        self.db.execute("DELETE FROM turn_attempts")
        self.db.execute("DELETE FROM arc_records")
        if self.stuck or (not self.children and self.clock.now < 90):
            self.db.execute("INSERT INTO turn_attempts VALUES ('running')")
        if self.children and self.clock.now < 200:
            self.db.execute("INSERT INTO arc_records VALUES ('subagents', ?)",
                            (json.dumps({"state": "running"}),))
        return self.db.execute(sql).fetchall()


class ObservationTests(unittest.TestCase):
    def test_progress_does_not_start_the_tail_and_a_late_message_restarts_it(self):
        clock = Clock()
        with patch.object(trial.time, "monotonic", lambda: clock.now), \
                patch.object(trial.time, "sleep", clock.sleep):
            phone = trial.Phone(World(clock))
            tail = phone.observe_tail()
        self.assertTrue(tail["complete"])
        self.assertGreaterEqual(tail["observed_until_s"], 150 + trial.AFTER_ANSWER)
        self.assertEqual(len(phone.lines), 3)
        self.assertEqual(phone.lines[-1]["text"], "A late completion recap.")

    def test_unfinished_work_is_reported_incomplete_not_a_clean_tail(self):
        clock = Clock()
        with patch.object(trial.time, "monotonic", lambda: clock.now), \
                patch.object(trial.time, "sleep", clock.sleep):
            tail = trial.Phone(World(clock, stuck=True)).observe_tail()
        self.assertFalse(tail["complete"])
        self.assertEqual(tail["unfinished_work"], 1)

    def test_running_children_outlive_the_parents_progress_message(self):
        clock = Clock()
        with patch.object(trial.time, "monotonic", lambda: clock.now), \
                patch.object(trial.time, "sleep", clock.sleep):
            phone = trial.Phone(World(clock, children=True))
            tail = phone.observe_tail()
        self.assertTrue(tail["complete"])
        self.assertGreaterEqual(tail["observed_until_s"], 260 + trial.AFTER_ANSWER)
        self.assertEqual(len(phone.lines), 3)

    def test_a_late_bubble_edit_satisfies_the_followup_and_restarts_the_tail(self):
        clock = Clock()
        correction = "Correction: 6:55am, side gate."
        world = SimpleNamespace(
            bb=SimpleNamespace(snapshot_bubbles=lambda: [
                SimpleNamespace(sender="agent", edits_applied=int(clock.now >= 60),
                                text=correction if clock.now >= 60 else "6:40am")]),
            db_rows=lambda sql: [(0,)])
        with patch.object(trial.time, "monotonic", lambda: clock.now), \
                patch.object(trial.time, "sleep", clock.sleep):
            phone = trial.Phone(world)
            phone.look()
            followup = phone.wait(trial.re.compile("6:55"), after=len(phone.lines), seconds=90)
            tail = phone.observe_tail()
        self.assertEqual(followup["text"], correction)
        self.assertEqual([line["event"] for line in phone.lines], ["message", "edit"])
        self.assertEqual([line["bubble"] for line in phone.lines], [1, 1])
        self.assertTrue(tail["complete"])
        self.assertGreaterEqual(tail["observed_until_s"], 60 + trial.AFTER_ANSWER)

    def test_all_accepted_edits_are_kept_even_between_phone_polls(self):
        calls = [
            {"method": "POST", "status": 200, "path": "/api/v1/message/text",
             "at_s": 0, "body": {"message": "6:40am"}},
            {"method": "POST", "status": 200, "path": "/api/v1/message/bb-out-1/edit",
             "at_s": 60, "body": {"editedMessage": "6:55am"}},
            {"method": "POST", "status": 200, "path": "/api/v1/message/bb-out-1/edit",
             "at_s": 60.1, "body": {"editedMessage": "6:40am"}},
            {"method": "POST", "status": 504, "path": "/api/v1/message/bb-out-1/edit",
             "at_s": 60.2, "body": {"editedMessage": "Not delivered"}}]
        world = SimpleNamespace(bb=SimpleNamespace(snapshot=lambda: {"calls": calls}))
        events = trial.delivery_events(world)
        self.assertEqual([event["text"] for event in events], ["6:40am", "6:55am", "6:40am"])
        self.assertEqual([event["action"] for event in events], ["send", "edit", "edit"])

    def test_full_late_coding_reply_is_not_clipped_to_cli_preview_limits(self):
        with tempfile.TemporaryDirectory() as folder:
            state = Path(folder)
            (state / "sessions").mkdir()
            late = "A complete late operator delivery. " * 100
            messages = [
                {"role": "assistant", "content": [{"type": "text", "text": f"Step {n}"}]}
                for n in range(21)]
            messages.append({"role": "assistant",
                             "content": [{"type": "text", "text": late}]})
            (state / "sessions/coding.history.json").write_text(json.dumps(messages))
            shown = trial.coding_conversation(SimpleNamespace(state=state))
        self.assertEqual(len(shown), 22)
        self.assertEqual(shown[-1]["text"], late)

    def test_card_counts_require_successful_results_from_the_same_session(self):
        create = lambda id: {"type": "tool_use", "id": id, "name": "mcp__desk__task_create",
                             "input": {"title": "Synthetic flour comparison"}}
        result = lambda id, failed: {"type": "tool_result", "tool_use_id": id,
                                    "is_error": failed, "content": "synthetic result"}
        with tempfile.TemporaryDirectory() as folder:
            state = Path(folder)
            (state / "sessions").mkdir()
            (state / "sessions/first.history.json").write_text(json.dumps([
                {"content": [create("ok"), create("failed"), create("pending")]},
                {"content": [result("ok", False), result("failed", True)]}]))
            (state / "sessions/second.history.json").write_text(json.dumps([
                {"content": [create("ok"), result("ok", True)]}]))
            used = trial.tools_used(SimpleNamespace(state=state))
        self.assertEqual(used["card_create_calls"], 4)
        self.assertEqual(used["cards_created"], 1)
        self.assertIsNone(used["desk_actions"][2]["result"])


if __name__ == "__main__":
    unittest.main()
