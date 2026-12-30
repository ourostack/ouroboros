import importlib.util
import json
from pathlib import Path
import sqlite3
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import MagicMock, patch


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
        self._daemon_ready = lambda: True
        self.sense_connected = lambda sense: True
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
            _daemon_ready=lambda: True, sense_connected=lambda sense: True,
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

    def test_delegation_evidence_distinguishes_failure_and_keeps_independent_outputs(self):
        evidence = []
        with tempfile.TemporaryDirectory() as folder:
            state = Path(folder)
            (state / "sessions").mkdir()
            for failed in (False, True):
                (state / "sessions/parent.history.json").write_text(json.dumps([
                    {"role": "assistant", "content": [
                        {"type": "tool_use", "id": "try-name", "name": "delegate",
                         "input": {"task": "Invent an independent bun name"}}]},
                    {"role": "user", "content": [
                        {"type": "tool_result", "tool_use_id": "try-name",
                         "is_error": failed, "content": "Failed" if failed else "Cardamom Cloud"}]}
                ]))
                (state / "sessions/child.history.json").write_text(json.dumps([
                    {"role": "assistant", "content": [
                        {"type": "text", "text": "My independent name is Cardamom Cloud."}]}]))
                evidence.append(trial.tools_used(SimpleNamespace(state=state)))
        self.assertNotEqual(evidence[0], evidence[1])
        self.assertFalse(evidence[0]["delegation_actions"][0]["result"]["is_error"])
        self.assertTrue(evidence[1]["delegation_actions"][0]["result"]["is_error"])
        self.assertEqual(evidence[0]["delegation_actions"][0]["input"]["task"],
                         "Invent an independent bun name")
        self.assertEqual(evidence[0]["session_outputs"]["child.history.json"],
                         ["My independent name is Cardamom Cloud."])

    def test_native_child_result_and_failures_are_kept_without_a_saved_child_session(self):
        with tempfile.TemporaryDirectory() as folder:
            state = Path(folder)
            (state / "sessions").mkdir()
            blocks = [
                {"type": "tool_use", "id": "spawn", "name": "subagent_spawn",
                 "input": {"task": "Invent an independent bun name"}},
                {"type": "tool_result", "tool_use_id": "spawn",
                 "content": '{"id":"synthetic-child"}'},
                {"type": "tool_use", "id": "wait", "name": "subagent_wait",
                 "input": {"id": "synthetic-child"}},
                {"type": "tool_result", "tool_use_id": "wait", "content":
                 '{"status":"completed","summary":"My independent name is Cardamom Cloud."}'},
                {"type": "tool_use", "id": "other", "name": "future_child_tool", "input": {}},
                {"type": "tool_result", "tool_use_id": "other", "is_error": True,
                 "content": "synthetic failure"}]
            (state / "sessions/parent.history.json").write_text(json.dumps([
                {"role": "assistant", "content": blocks}]))
            used = trial.tools_used(SimpleNamespace(state=state))
        self.assertEqual(len(used["delegation_actions"]), 2)
        self.assertIn("Cardamom Cloud", used["delegation_actions"][1]["result"]["content"])
        self.assertTrue(used["tool_actions"][-1]["result"]["is_error"])
        self.assertEqual(used["tool_actions"][-1]["tool"], "future_child_tool")

    def test_coding_timeout_keeps_saved_operator_desk_and_tail_evidence_but_is_incomplete(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            (root / "sessions").mkdir()
            (root / "sessions/coding.history.json").write_text(json.dumps([
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "finish", "name": "mcp__desk__task_update",
                     "input": {"status": "done"}},
                    {"type": "text", "text": "Asked: add\nDelivered: implemented\nAccept or send back?"}]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "finish", "content": "updated"}]}]))
            world = SimpleNamespace(
                root=root, state=root, bundle=root, start=lambda: None, db_rows=lambda sql: [],
                control=MagicMock(side_effect=TimeoutError("synthetic timeout")),
                bb=SimpleNamespace(snapshot_bubbles=lambda: [], snapshot=lambda: {"calls": []}),
                log_tail=lambda name: f"{name}: provider waiting")
            context = MagicMock()
            context.__enter__.return_value = world
            with patch.object(trial.li, "World", return_value=context), \
                    patch.object(trial, "configure", return_value=root), \
                    patch.object(trial.Phone, "observe_tail",
                                 return_value={"complete": True}) as tail:
                row = trial.play({"model": "synthetic"}, None, "coding", 1)
        tail.assert_called_once()
        self.assertIn("TimeoutError", row["error"])
        self.assertIn("Accept or send back?", row["coding_conversation"][0]["text"])
        self.assertEqual(row["desk_actions"][0]["result"]["content"], "updated")
        self.assertTrue(row["tail"]["complete"])
        self.assertIn("provider waiting", row["diagnostics"]["daemon_log_tail"])
        self.assertEqual(row["observation_status"], "incomplete")
        self.assertIn("execution_error", row["observation_gaps"])

    def test_empty_or_partly_missing_controls_are_not_clean_observations(self):
        coding = {"kind": "coding", "coding_status": 200, "tail": {"complete": True}}
        self.assertIn("operator_reply", trial.observation_gaps(coding))
        stalled = {"kind": "ordinary", "tail": {"complete": False},
                   "first_tail": {"complete": False}}
        self.assertEqual(set(trial.observation_gaps(stalled)),
                         {"quiet_tail", "candidate_answer", "first_quiet_tail", "followup_answer"})
        corrected = {"kind": "ordinary", "candidate_answer_s": 1, "followup_answer_s": 200,
                     "first_tail": {"complete": True}, "tail": {"complete": True}}
        self.assertEqual(trial.observation_gaps(corrected), [])

    def test_incomplete_observation_stops_the_cell_before_another_configured_target(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            for name in ("ouro-v2", "sense-imessage"):
                (root / name).touch()
            secret = root / "synthetic-secrets.json"
            secret.write_text(json.dumps({"providerContract": [
                {"model": "gpt-6.1-sol", "config": {"token": "fake"}},
                {"model": "gpt-6.1-sol", "config": {"token": "other-fake"}}]}))
            args = ["chat-delivery.py", "--bin-dir", str(root), "--secrets-file", str(secret),
                    "--kind", "coding", "--label", "test", "--rounds", "3",
                    "--subject-sha", "synthetic-subject",
                    "--out", str(root / "observations.jsonl")]
            incomplete = {"kind": "coding", "observation_gaps": ["operator_reply"],
                          "observation_status": "incomplete"}
            with patch.object(trial.sys, "argv", args), \
                    patch.object(trial.li, "Context"), \
                    patch.object(trial.li, "fetch_desk", return_value=None), \
                    patch.object(trial, "play", return_value=incomplete) as play, \
                    patch("builtins.print"):
                self.assertEqual(trial.main(), 0)
            self.assertEqual(play.call_count, 1)
            saved = [json.loads(line) for line in (root / "observations.jsonl").read_text().splitlines()]
            self.assertEqual(saved[0]["observation_status"], "incomplete")
            self.assertEqual(saved[0]["subject_sha"], "synthetic-subject")
            self.assertEqual(len(saved[0]["trial_sha256"]), 64)

    def test_naming_controls_require_distinct_successful_native_child_results(self):
        children = [
            {"id": f"child-{index}", "state": "finished",
             "result": {"status": "completed", "summary": f"Cardamom choice {index}"}}
            for index in range(3)]
        for kind in ("three", "card-three"):
            row = {"kind": kind, "candidate_answer_s": 1, "tail": {"complete": True}}
            failed = children[2] | {"result": {"status": "failed", "summary": "failed"}}
            pending = children[2] | {"state": "running", "result": None}
            empty = children[2] | {"result": {"status": "completed", "summary": " "}}
            for incomplete in ([], children[:2], [children[0]] * 3,
                               children[:2] + [failed], children[:2] + [pending],
                               children[:2] + [empty]):
                with self.subTest(kind=kind, children=incomplete):
                    self.assertIn("native_children", trial.observation_gaps(
                        row | {"native_children": incomplete}))
            self.assertEqual(trial.observation_gaps(row | {"native_children": children}), [])

    def test_successful_native_replacement_preserves_the_failed_attempt(self):
        failed = {"id": "failed-attempt", "state": "finished",
                  "result": {"status": "failed", "summary": "provider failed"}}
        children = [failed] + [
            {"id": f"replacement-{index}", "state": "finished",
             "result": {"status": "completed", "summary": f"Cardamom choice {index}"}}
            for index in range(3)]
        row = {"kind": "three", "candidate_answer_s": 1, "tail": {"complete": True},
               "native_children": children}
        self.assertEqual(trial.observation_gaps(row), [])
        self.assertEqual(row["native_children"][0], failed)

    def test_recipient_thread_and_edited_message_identity_are_not_lost(self):
        def accepted(chat, thread, edited):
            return SimpleNamespace(bb=SimpleNamespace(snapshot=lambda: {"calls": [
                {"method": "POST", "status": 200, "path": "/api/v1/message/text", "at_s": 0,
                 "body": {"message": "The answer", "chatGuid": chat,
                          "selectedMessageGuid": thread, "tempGuid": "send-1"}},
                {"method": "POST", "status": 200,
                 "path": f"/api/v1/message/{edited}/edit", "at_s": 1,
                 "body": {"editedMessage": "A correction", "chatGuid": chat}}],
                "bubbles": [{"temp_guid": "send-1", "guid": "accepted-message"}]}))
        right = trial.delivery_events(accepted("flour-chat", "flour-thread", "accepted-message"))
        wrong = trial.delivery_events(accepted("other-chat", "van-thread", "unrelated-message"))
        self.assertNotEqual(right, wrong)
        self.assertEqual(right[0]["message_id"], "accepted-message")
        self.assertEqual(right[0]["conversation_id"], "flour-chat")
        self.assertEqual(right[0]["in_reply_to"], "flour-thread")
        self.assertEqual(wrong[1]["message_id"], "unrelated-message")

    def test_configure_failure_is_retained_as_an_incomplete_observation(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            world = SimpleNamespace(
                root=root, state=root, bundle=root, db_rows=lambda sql: [],
                bb=SimpleNamespace(snapshot_bubbles=lambda: [], snapshot=lambda: {"calls": []}),
                log_tail=lambda name: "")
            context = MagicMock()
            context.__enter__.return_value = world
            with patch.object(trial.li, "World", return_value=context), \
                    patch.object(trial, "configure",
                                 side_effect=trial.li.HarnessError("synthetic setup failure")):
                row = trial.play({"model": "synthetic"}, None, "card", 1)
        self.assertEqual(row["observation_status"], "incomplete")
        self.assertIn("synthetic setup failure", row["error"])
        self.assertIn("execution_error", row["observation_gaps"])

    def test_scheduled_witnesses_need_the_requested_target_and_real_later_answer(self):
        untargeted = {"kind": "card-untargeted", "candidate_answer_s": 1,
                      "tail": {"complete": True}, "scheduled_records": [],
                      "job_monitors": [{"task_id": "watch-one", "job_id": "job-one",
                                        "wake_on": "line"}],
                      "job_records": [{"job_id": "job-one"}]}
        self.assertIn("scheduled_continuation", trial.observation_gaps(untargeted))
        untargeted["scheduled_records"] = [{"id": "watch-one", "target_sense": None,
                                           "target_conversation_id": None}]
        self.assertEqual(trial.observation_gaps(untargeted), [])
        typed = dict(untargeted, kind="card-typed", first_tail={"complete": True})
        self.assertEqual(set(trial.observation_gaps(typed)),
                         {"scheduled_continuation", "watcher_records", "followup_answer"})
        typed.update(scheduled_records=[{"id": "watch-one", "target_sense": "imessage",
                                         "target_conversation_id": trial.li.CHAT_GUID}],
                     followup_answer_s=200)
        self.assertEqual(trial.observation_gaps(typed), [])
        typed["job_monitors"] = [{"task_id": "unrelated-watch", "job_id": "job-one",
                                   "wake_on": "line"}]
        self.assertEqual(trial.observation_gaps(typed), ["watcher_records"])

    def test_failed_watcher_wake_is_distinct_from_a_matched_wake_with_the_same_answer(self):
        collected = []
        wakes = [
            "Watch: background job `job-one` running `compare.sh 2025` woke you: "
            "a line matched.\nMatched lines:\n2025: Mill 5233 pounds, Barn 4987 pounds\n",
            "No line matched `2025`, and the watch is over. Your prompt for this watch "
            "was written for a match, so check whether it still applies.\n"
            "Watch: background job `job-one` running `compare.sh 2025` woke you: "
            "it exited with code 2.\n"]
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            (root / "sessions").mkdir()
            for wake in wakes:
                (root / "sessions/scheduled.history.json").write_text(json.dumps([
                    {"role": "user", "content": [{"type": "text", "text": wake}]},
                    {"role": "assistant", "content": [
                        {"type": "text", "text": "Barn cost 4987 pounds."}]}]))
                collected.append(trial.tools_used(SimpleNamespace(state=root)))
        self.assertEqual(collected[0]["session_outputs"], collected[1]["session_outputs"])
        self.assertNotEqual(collected[0], collected[1])
        self.assertEqual(collected[1]["session_inputs"]["scheduled.history.json"], [wakes[1]])

    def test_saved_round_keeps_job_outcomes_and_behavior_when_teardown_or_log_read_fails(self):
        for exit_code, teardown_error, missing_log in (
                (0, False, False), (2, False, False), (0, True, False), (0, False, True)):
            with self.subTest(exit_code=exit_code, teardown=teardown_error, log=missing_log), \
                    tempfile.TemporaryDirectory() as folder:
                root = Path(folder)
                for name in ("ouro-v2", "sense-imessage"):
                    (root / name).touch()
                (root / "sessions").mkdir()
                (root / "sessions" / "coding.history.json").write_text(json.dumps([
                    {"role": "user", "content": [{"type": "text", "text": "Watch woke."}]},
                    {"role": "assistant", "content": [
                        {"type": "tool_use", "id": "finish", "name": "mcp__desk__task_update",
                         "input": {"status": "done"}},
                        {"type": "text", "text": "Asked: add\nDelivered: implemented"}]},
                    {"role": "user", "content": [
                        {"type": "tool_result", "tool_use_id": "finish", "content": "updated"}]}]))
                (root / "desk" / "archive").mkdir(parents=True)
                (root / "desk" / "archive" / "flour.md").write_text("status: done\n")
                output = "2025: Mill 5233 pounds, Barn 4987 pounds" if not exit_code else "Failed"
                log = root / "watch.log"
                if not missing_log:
                    log.write_text(output)
                db = sqlite3.connect(":memory:")
                self.addCleanup(db.close)
                db.executescript(
                    "CREATE TABLE jobs(job_id, command, status, exit_code, log_path);"
                    "CREATE TABLE arc_records(id, kind, body); CREATE TABLE scheduled_tasks(body);")
                db.execute("INSERT INTO jobs VALUES (?, ?, ?, ?, ?)",
                           ("job-one", "compare.sh 2025", "exited", exit_code, str(log)))
                db.execute("INSERT INTO arc_records VALUES (?, ?, ?)", (
                    "watch-one", "job_monitors", json.dumps({
                        "job_id": "job-one", "wake_on": "line", "done": True,
                        "ended": {"reason": "exited", "exit_code": exit_code}})))
                world = SimpleNamespace(
                    root=root, state=root, bundle=root, start=lambda: None,
                    db_rows=lambda sql: db.execute(sql).fetchall(),
                    control=lambda *args, **kwargs: (200, {"status": "completed", "text": "Done"}),
                    log_tail=lambda name: "Synthetic diagnostics retained.",
                    bb=SimpleNamespace(
                        snapshot_bubbles=lambda: [
                            SimpleNamespace(sender="agent", text="The result", edits_applied=0,
                                            guid="accepted-message")],
                        snapshot=lambda: {"calls": [{
                            "method": "POST", "status": 200, "path": "/api/v1/message/text",
                            "at_s": 1, "body": {"message": "The result", "chatGuid": "fictional-chat",
                                               "selectedMessageGuid": "fictional-thread"}}]}))
                context = MagicMock()
                context.__enter__.return_value = world
                if teardown_error:
                    context.__exit__.side_effect = OSError("synthetic teardown failure")
                secret = root / "synthetic-secrets.json"
                secret.write_text(json.dumps({"providerContract": [
                    {"model": "gpt-6.1-sol", "config": {"token": "fake"}}]}))
                args = ["chat-delivery.py", "--bin-dir", str(root),
                        "--secrets-file", str(secret), "--kind", "coding", "--label", "after",
                        "--rounds", "1", "--subject-sha", "synthetic-subject",
                        "--out", str(root / "observations.jsonl")]
                with patch.object(trial.sys, "argv", args), \
                        patch.object(trial.li, "Context"), \
                        patch.object(trial.li, "fetch_desk", return_value=None), \
                        patch.object(trial.li, "World", return_value=context), \
                        patch.object(trial, "configure", return_value=root), \
                        patch.object(trial.Phone, "observe_tail", return_value={"complete": True}), \
                        patch("builtins.print"):
                    self.assertEqual(trial.main(), 0)
                row = json.loads((root / "observations.jsonl").read_text())
                self.assertEqual(row["job_records"][0]["exit_code"], exit_code)
                self.assertEqual(row["job_monitors"][0]["task_id"], "watch-one")
                self.assertEqual(row["desk_actions"][0]["result"]["content"], "updated")
                self.assertEqual(row["desk_state"][str(Path("archive") / "flour.md")],
                                 "status: done\n")
                self.assertEqual(row["delivery_events"][0]["in_reply_to"], "fictional-thread")
                self.assertEqual(row["phone"][0]["message_id"], "accepted-message")
                self.assertIn("Delivered:", row["coding_conversation"][1]["text"])
                self.assertIn("Synthetic diagnostics", row["diagnostics"]["daemon_log_tail"])
                self.assertNotIn(str(root), json.dumps(row))
                if missing_log:
                    self.assertNotIn("output", row["job_records"][0])
                    self.assertIn("job_output:job-one", row["observation_gaps"])
                else:
                    self.assertEqual(row["job_records"][0]["output"], output)
                if teardown_error:
                    self.assertIn("synthetic teardown failure", row["error"])
                    self.assertIn("world_lifecycle", row["observation_gaps"])
                self.assertEqual(row["observation_status"], "incomplete" if
                                 teardown_error or missing_log else "recorded_unassessed")

    def test_world_entry_failure_writes_an_inconclusive_row_before_stopping(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            for name in ("ouro-v2", "sense-imessage"):
                (root / name).touch()
            secret = root / "synthetic-secrets.json"
            secret.write_text(json.dumps({"providerContract": [
                {"model": "gpt-6.1-sol", "config": {"token": "fake"}}]}))
            args = ["chat-delivery.py", "--bin-dir", str(root), "--secrets-file", str(secret),
                    "--kind", "card", "--label", "after", "--rounds", "3",
                    "--subject-sha", "synthetic-subject",
                    "--out", str(root / "observations.jsonl")]
            with patch.object(trial.sys, "argv", args), \
                    patch.object(trial.li, "Context"), \
                    patch.object(trial.li, "fetch_desk", return_value=None), \
                    patch.object(trial, "play",
                                 side_effect=OSError("synthetic world entry failure")) as play, \
                    patch("builtins.print"):
                self.assertEqual(trial.main(), 0)
            self.assertEqual(play.call_count, 1)
            rows = [json.loads(line) for line in (root / "observations.jsonl").read_text().splitlines()]
            self.assertEqual(len(rows), 1)
            self.assertEqual(rows[0]["observation_status"], "incomplete")
            self.assertEqual(rows[0]["observation_gaps"], ["world_setup"])
            self.assertIn("synthetic world entry failure", rows[0]["error"])

    def test_dead_or_disconnected_runtime_cannot_produce_a_complete_quiet_tail(self):
        for dead in (False, True):
            clock = Clock()
            world = SimpleNamespace(
                bb=SimpleNamespace(snapshot_bubbles=lambda: []),
                db_rows=lambda sql: [(0,)],
                _daemon_ready=lambda: not dead,
                sense_connected=lambda sense: False)
            with patch.object(trial.time, "monotonic", lambda: clock.now), \
                    patch.object(trial.time, "sleep", clock.sleep):
                tail = trial.Phone(world).observe_tail()
            self.assertFalse(tail["complete"], f"dead={dead}")

    def test_a_connection_gap_restarts_the_full_healthy_quiet_window(self):
        clock = Clock()
        world = SimpleNamespace(
            bb=SimpleNamespace(snapshot_bubbles=lambda: []),
            db_rows=lambda sql: [(0,)], _daemon_ready=lambda: True,
            sense_connected=lambda sense: not 60 <= clock.now < 90)
        with patch.object(trial.time, "monotonic", lambda: clock.now), \
                patch.object(trial.time, "sleep", clock.sleep):
            tail = trial.Phone(world).observe_tail()
        self.assertTrue(tail["complete"])
        self.assertEqual(tail["quiescent_since_s"], 90)
        self.assertGreaterEqual(tail["observed_until_s"], 90 + trial.AFTER_ANSWER)

    def test_terminal_native_child_results_survive_without_a_parent_wait(self):
        retained = []
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            (root / "sessions").mkdir()
            (root / "sessions/coding.history.json").write_text(json.dumps([
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "spawn", "name": "subagent_spawn",
                     "input": {"task": "Invent an independent bun name"}},
                    {"type": "text", "text": "Here is the result."}]}]))
            for status, summary in (("completed", "Cardamom Cloud"), ("failed", "provider failed")):
                child = {"id": "synthetic-child", "task": "Invent an independent bun name",
                         "state": "finished", "result": {"status": status, "summary": summary}}
                world = SimpleNamespace(
                    root=root, state=root, bundle=root, start=lambda: None,
                    control=lambda *args, **kwargs: (200, {"status": "completed", "text": "Result"}),
                    db_rows=lambda sql: [(json.dumps(child),)] if "subagents" in sql else [],
                    bb=SimpleNamespace(snapshot_bubbles=lambda: [], snapshot=lambda: {"calls": []}),
                    log_tail=lambda name: "")
                context = MagicMock()
                context.__enter__.return_value = world
                with patch.object(trial.li, "World", return_value=context), \
                        patch.object(trial, "configure", return_value=root), \
                        patch.object(trial.Phone, "observe_tail", return_value={"complete": True}):
                    retained.append(trial.play({"model": "synthetic"}, None, "coding", 1))
        self.assertNotEqual(retained[0]["native_children"], retained[1]["native_children"])
        self.assertEqual(retained[0]["native_children"][0]["result"]["summary"], "Cardamom Cloud")
        self.assertEqual(retained[1]["native_children"][0]["result"]["status"], "failed")

    def test_new_evidence_fields_are_scrubbed_before_json_escaping(self):
        secret = 'tiny"key'
        root = r"C:\fictional-world"
        evidence = {
            "delegation_actions": [{"input": {"task": root}, "result": {"content": secret}}],
            "desk_actions": [{"result": {"content": f"token={secret}"}}],
            "diagnostics": {"daemon_log_tail": f"{root}: token={secret}"},
            "session_outputs": {"child.history.json": [secret]}}
        clean = trial.scrub(evidence, [(secret, "[hidden]"), (root, "<synthetic-world>")])
        encoded = json.dumps(clean)
        self.assertNotIn(secret, encoded)
        self.assertNotIn(root, encoded)
        self.assertEqual(clean["delegation_actions"][0]["result"]["content"], "[hidden]")
        self.assertEqual(clean["diagnostics"]["daemon_log_tail"],
                         "<synthetic-world>: token=[hidden]")


if __name__ == "__main__":
    unittest.main()
