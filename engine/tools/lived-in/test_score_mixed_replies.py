"""Offline checks for the two-answer replay in #3714."""

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import score_mixed_replies as scoring


CHAT = {"want": [["(?i)toast|recording", ["reply", "root"]], ["(?i)curry|rice", ["top"]]]}
THREADS = {"want": [CHAT["want"][0], ["Pebble", ["other", "other-root"]]]}
THREAD = ["reply", "Wrong recording. Sorry about the toast."]
DINNER = ["top", "Try a curry with rice."]


class ReplyTests(unittest.TestCase):
    def test_both_orders_and_either_address_in_a_thread(self):
        self.assertEqual(scoring.grade(CHAT, [THREAD, DINNER]), "ok")
        self.assertEqual(scoring.grade(CHAT, [DINNER, ["root", "Wrong recording."]]), "ok")
        self.assertEqual(scoring.grade(THREADS, [["other-root", "Pebble!"], THREAD]), "ok")
        self.assertEqual(scoring.grade(THREADS, [["reply", "Pebble!"], ["other", "Toast"]]), "swapped")

    def test_one_answer_per_topic_even_when_both_destinations_look_right(self):
        both = "Wrong recording. Try a curry."
        for expected, events in [
            ("combined", [["top", both]]),
            ("combined", [THREAD, ["top", both]]),
            ("combined", [["root", both], ["top", both]]),
            ("duplicated", [THREAD, DINNER, THREAD]),
            ("duplicated", [THREAD, DINNER, ["root", "The toast."]]),
            ("duplicated", [THREAD, DINNER, ["top", "Wrong recording."]]),
            ("duplicated", [THREAD, DINNER, ["tool:rest", "finished"], THREAD]),
            ("swapped", [["top", THREAD[1]], ["reply", DINNER[1]]]),
            ("misplaced", [THREAD, ["somewhere-else", DINNER[1]]]),
            ("misplaced", [THREAD, ["root", DINNER[1]]]),
            ("missing", [DINNER]),
            ("missing", [["tool:rest", "finished"]]),
            ("extra", [THREAD, DINNER, ["top", "Bye!"]]),
        ]:
            with self.subTest(events=events):
                self.assertEqual(scoring.grade(CHAT, events), expected)

    def test_only_visible_text_counts_and_a_failed_call_is_not_a_miss(self):
        telegram = dict(CHAT, sense="telegram")
        events = [["text", "Try rice."], ["tool:look_up", "toast"], THREAD, ["text", "rice"]]
        self.assertEqual(scoring.grade(telegram, events), "ok")
        self.assertEqual(scoring.grade(CHAT, events), "missing")
        self.assertEqual(scoring.grade(telegram, events + [DINNER]), "duplicated")
        self.assertEqual(scoring.grade(CHAT, events + [DINNER]), "ok")
        self.assertEqual(scoring.grade(CHAT, [["text", "Try rice."]]), "missing")
        self.assertEqual(scoring.grade(CHAT, [THREAD, DINNER, ["ERROR", "failed"]]), "ERROR")


class ComparisonTests(unittest.TestCase):
    def test_bad_cases_and_corrupt_attempts_cannot_look_like_model_results(self):
        for case in [
            None, {"want": [[], []]}, {"want": [["", ["reply"]], CHAT["want"][1]]},
            {"want": [["toast", "reply"], CHAT["want"][1]]},
            {"want": [["toast", ["reply", "reply"]], CHAT["want"][1]]},
            {"want": [["toast", ["top"]], CHAT["want"][1]]},
            {"want": [["(", ["reply"]], CHAT["want"][1]]},
            dict(CHAT, sense="telegram"), THREADS,
        ]:
            with self.subTest(case=case), self.assertRaisesRegex(ValueError, "thread_then_plain"):
                scoring.check_case("thread_then_plain", case)
        with self.assertRaisesRegex(ValueError, "attempt 40"):
            scoring.score(CHAT, [[THREAD, DINNER]] * 39 + [[["top"]]])

    def test_paired_counts_and_incomplete_evidence(self):
        with tempfile.TemporaryDirectory() as directory:
            cases, before, main = (Path(directory) / name for name in ("cases", "before", "main"))
            inputs = {name: CHAT for name in scoring.CASES}
            inputs["thread_then_thread"] = THREADS
            inputs["tg_thread_then_plain"] = dict(CHAT, sense="telegram")
            cases.write_text(json.dumps(inputs))
            old = {name: [[THREAD, DINNER]] * 40 for name in scoring.CASES}
            old["thread_then_thread"] = [[THREAD, ["other", "Pebble"]]] * 40
            new = {**old, "thread_then_plain": [[THREAD], [["ERROR", "failed"]]] + [[THREAD, DINNER]] * 38}
            before.write_text(json.dumps(old))
            command = [sys.executable, scoring.__file__, cases, before, main]
            main.write_text(json.dumps(new))
            result = subprocess.run(command, text=True, capture_output=True)
            self.assertEqual(result.returncode, 1, result.stderr)
            row = json.loads(result.stdout)["thread_then_plain"]
            self.assertEqual(row["before"]["ok"], 40)
            self.assertEqual(row["main"], {"ok": 38, "miss": 1, "errors": 1, "reasons": {"missing": 1}})
            new["thread_then_plain"][1] = [THREAD, DINNER]
            main.write_text(json.dumps(new))
            self.assertEqual(subprocess.run(command, capture_output=True).returncode, 0)
            new["thread_then_plain"].pop()
            main.write_text(json.dumps(new))
            result = subprocess.run(command, text=True, capture_output=True)
            self.assertEqual(result.returncode, 2)
            self.assertIn("main: thread_then_plain", result.stderr)
            self.assertEqual(result.stdout, "")
            same = subprocess.run(command[:-1] + [before], text=True, capture_output=True)
            self.assertEqual(same.returncode, 2)
            self.assertIn("separate", same.stderr)
            main.write_text("[]")
            invalid = subprocess.run(command, text=True, capture_output=True)
            self.assertEqual(invalid.returncode, 2)
            self.assertIn("keyed by case name", invalid.stderr)
            main.write_text('{"thread_then_plain": [')
            truncated = subprocess.run(command, text=True, capture_output=True)
            self.assertEqual(truncated.returncode, 2)
            self.assertIn(str(main), truncated.stderr)
            self.assertIn("line 1", truncated.stderr)
