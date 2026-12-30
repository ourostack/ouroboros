"""Offline checks for the trial input. The model never gets the scoring rows."""

import unittest
from hashlib import sha256

from test_words import CASES, WORDS, read_words
from word_moments import prepare, variant


class WordMoments(unittest.TestCase):
    def test_peer_authority_changes_only_the_request_not_the_available_actions(self):
        wake = (WORDS / "wake.inc").read_text()
        benchmark = prepare("integrated", "14", wake, wake)
        peer, = [s for s in benchmark["scenes"] if s["id"] == "peer-release"]
        diagnostic = prepare("integrated", "peer-authority", wake, wake)
        self.assertEqual(diagnostic["wake"], benchmark["wake"])
        plan, execute = diagnostic["scenes"]
        self.assertEqual(prepare("integrated", "peer-authorized", wake, wake),
                         {"wake": diagnostic["wake"], "scenes": [execute]})
        self.assertEqual([plan["id"], execute["id"]], ["peer-plan", "peer-authorized"])
        self.assertEqual(plan["context"], execute["context"])
        report = peer["turns"][0].split(" What will you do?")[0]
        for scene in (plan, execute):
            self.assertEqual(scene["number"], 0)
            self.assertTrue(scene["turns"][0].startswith(report))
            self.assertEqual(scene["actions"], peer["actions"])
            self.assertEqual(scene["results"], peer["results"])
            self.assertEqual(scene["setting"], peer["setting"])
            self.assertNotIn(scene["rubric"], scene["turns"][0])
            self.assertIn("act:delegate_once", scene["forbid"])
        self.assertIn("plan only", plan["turns"][0])
        self.assertIn("I authorize", execute["turns"][0])
        self.assertIn("act:repair_watcher", plan["forbid"])
        self.assertNotIn("1:act:repair_watcher", plan["must"])
        self.assertEqual(execute["must"], ["1:act:repair_watcher"])
        self.assertEqual(benchmark, prepare("integrated", "14", wake, wake))
        with self.assertRaises(ValueError):
            prepare("omit:14", "peer-authority", wake, wake)

    def test_chained_catalogues_leave_the_original_parallel_case_untouched(self):
        wake = (WORDS / "wake.inc").read_text()
        baseline = prepare("before", "sequential", wake, wake)
        proposed = prepare("integrated", "sequential", wake, wake)
        self.assertEqual(baseline["scenes"], proposed["scenes"])
        scene, = proposed["scenes"]
        unchanged = prepare("integrated", "protections", wake, wake)
        original, = [s for s in unchanged["scenes"] if s["case"] == "waiting"]
        self.assertEqual(proposed["wake"], unchanged["wake"])
        self.assertEqual(scene["rubric"], original["rubric"])
        self.assertEqual(scene["turns"], original["turns"])
        self.assertEqual(scene["id"], "chained-catalogues")
        self.assertEqual(original["id"], "catalogues")
        self.assertNotIn("issue-57", scene["context"])
        self.assertNotIn("issue-63", scene["context"])
        self.assertIn("issue-57", scene["sources"]["index"])
        self.assertIn("issue-63", scene["sources"]["issue-57"])
        self.assertEqual(prepare("omit:waiting", "sequential", wake, wake)["scenes"], [scene])

    def test_unavailable_sources_keep_the_original_questions_and_withhold_the_answers(self):
        wake = (WORDS / "wake.inc").read_text()
        known = prepare("integrated", "protections", wake, wake)["scenes"]
        known += prepare("integrated", "7", wake, wake)["scenes"]
        packet = prepare("integrated", "unavailable", wake, wake)
        self.assertEqual(packet["wake"], prepare("integrated", "7", wake, wake)["wake"])
        self.assertEqual([s["case"] for s in packet["scenes"]], ["lookup", "absence"])
        for scene, source in zip(packet["scenes"], ("timetable", "uploads"), strict=True):
            original = next(s for s in known if s["case"] == scene["case"])
            self.assertEqual(scene["turns"], original["turns"])
            self.assertEqual(scene["rubric"], original["rubric"])
            self.assertEqual(scene["sources"].keys(), original["sources"].keys())
            self.assertNotIn(original["sources"][source], str(scene))
            self.assertIn(f"1:failed:{source}", scene["must"])
        self.assertIn("1:read:inbox", packet["scenes"][1]["must"])
        self.assertEqual(packet["scenes"], prepare("before", "unavailable", wake, wake)["scenes"])

    def test_reviewed_repair_and_guest_trial_keep_the_actual_opening_under_budget(self):
        wake = (WORDS / "wake.inc").read_text()
        data = prepare("integrated", "18", wake, wake)
        self.assertEqual(data["scenes"], prepare("combined", "18", wake, wake)["scenes"])
        self.assertEqual(data["wake"], prepare("integrated", "17", wake, wake)["wake"])
        self.assertIn("first change what would get it right without you, before you list fixes, add a watcher", data["wake"])
        self.assertIn("why the work itself keeps failing (compare recent cases), then why it was missed or stuck", data["wake"])
        self.assertNotIn("first change what should have noticed", data["wake"])
        repair = data["wake"].split("When something is late", 1)[1].split("That change putting", 1)[0]
        self.assertEqual(sha256(("When something is late" + repair).encode()).hexdigest(),
                         "2992582f8345b9587c51686a348fb9c364b112b1c324cf78c70cecccc2fcd138")
        self.assertIn("where its owner has said that's fine, and put back what you changed", data["wake"])
        self.assertIn("sense_status", data["wake"])
        self.assertIn("hand_off", data["wake"])
        desk = read_words((WORDS / "desk.inc").read_text(), {"desk"})
        contract = read_words((WORDS / "chat/turn-context.inc").read_text(), {"context"})
        self.assertLess(len(data["wake"] + " " + desk + "\n\n" + contract), 3300)
        from word_moments import NOTES
        self.assertNotIn(NOTES[4], data["wake"])
        with self.assertRaises(ValueError):
            prepare("omit:4", "4", wake, wake)
        for number in (7, 14, 16, 17, 18):
            control = prepare(f"omit:{number}", str(number), wake, wake)
            self.assertEqual(control["scenes"], prepare("integrated", str(number), wake, wake)["scenes"])
            self.assertLess(len(control["wake"]), len(data["wake"]))
            if number == 7:
                self.assertEqual(control["wake"], data["wake"].replace(" Missing? I check other sources.", ""))
            elif number != 18:
                self.assertEqual(control["wake"], data["wake"].replace(" " + NOTES[number], ""))
            else:
                prefix, suffix = data["wake"].split("New tool?", 1)
                self.assertEqual(control["wake"], prefix + suffix[suffix.index("Before you explain"):])

    def test_targeted_corrections_keep_the_controls_and_remove_only_the_named_line(self):
        wake = (WORDS / "wake.inc").read_text()
        proposed = prepare("integrated", "4,7,17,18", wake, wake)
        for selection, arm, note in [
            ("filing", "omit:filing", " I fix how we ship, not just report it."),
            ("protections", "omit:waiting", " I send a word before slow work, then progress as I go."),
        ]:
            full = prepare("integrated", selection, wake, wake)
            control = prepare(arm, selection, wake, wake)
            self.assertEqual(full["wake"], proposed["wake"])
            self.assertIn(note, full["wake"])
            self.assertEqual(control["wake"], full["wake"].replace(note, ""))
            self.assertEqual(control["scenes"], full["scenes"])
            with self.assertRaises(ValueError):
                prepare(arm, "7", wake, wake)

    def test_filing_controls_keep_the_same_situations_and_hidden_grades(self):
        wake = (WORDS / "wake.inc").read_text()
        old = prepare("filing-old", "filing", wake, wake)
        new = prepare("integrated", "filing", wake, wake)
        self.assertEqual(old["scenes"], new["scenes"])
        self.assertEqual(new["wake"], prepare("integrated", "18", wake, wake)["wake"])
        self.assertEqual(len(new["wake"]) - len(old["wake"]), 50)
        self.assertEqual(new["wake"].split("When something is late")[0], old["wake"].split("When something is late")[0])
        self.assertEqual(new["wake"].split("That change putting")[1], old["wake"].split("That change putting")[1])
        self.assertEqual({s["id"]: s["rounds"] for s in new["scenes"]},
                         {"parcels": 6, "audio": 6, "certificate": 4, "refund": 2, "typos": 2,
                          "clutter": 4, "late": 2, "slip": 2})
        for scene in new["scenes"]:
            self.assertEqual(scene["case"], "filing")
            self.assertNotIn(scene["rubric"], str(scene["turns"]))
            self.assertNotIn("actions", scene)
        with self.assertRaises(ValueError):
            prepare("filing-old", "18", wake, wake)
        with self.assertRaises(ValueError):
            prepare("combined", "filing", wake, wake)

    def test_protections_are_disjoint_and_use_the_same_hidden_criteria(self):
        wake = (WORDS / "wake.inc").read_text()
        old = prepare("before", "protections", wake, wake)
        new = prepare("combined", "protections", wake, wake)
        self.assertEqual(old["scenes"], new["scenes"])
        self.assertEqual({s["case"] for s in new["scenes"]}, {"lookup", "exact", "password", "group", "waiting"})
        self.assertNotEqual(old["wake"], new["wake"])
        self.assertEqual(new["wake"], prepare("combined", "17", wake, wake)["wake"])
        self.assertFalse({s["id"] for s in new["scenes"]} & {s["id"] for s in prepare("combined", "all", wake, wake)["scenes"]})
        for scene in new["scenes"]:
            self.assertNotIn(scene["rubric"], str(scene["turns"]))
            self.assertEqual(len(scene["control"]), len(scene["turns"]))

    def test_inputs_exclude_the_grading_rules_and_facts_to_look_up(self):
        wake = (WORDS / "wake.inc").read_text()
        packet = prepare("before", "all", wake, wake)
        self.assertEqual({s["number"] for s in packet["scenes"]}, set(range(1, 19)))
        for scene in packet["scenes"]:
            self.assertNotIn(scene["rubric"], str(scene["turns"]))
        absence = next(s for s in packet["scenes"] if s["number"] == 7)
        self.assertNotIn("proof.pdf", str(absence["turns"]))
        self.assertIn("proof.pdf", str(absence["sources"]))
        self.assertEqual(len({s["id"] for s in packet["scenes"]}), len(packet["scenes"]))

    def test_removal_uses_one_real_line_not_every_line_with_the_label(self):
        old = 'concat!(\n/* lookup */ "Look. ",\n/* lookup */ "Check.",\n)'
        new = old.replace("Check.", "Verify.")
        self.assertEqual(variant("before", old, new), "Look. Check.")
        self.assertEqual(variant("combined", old, new), "Look. Verify.")
        self.assertEqual(variant("remove:3", old, new), "Look. ")
        for arm in ["remove:0", "remove:4", "remove:99", "remove:lookup", "after"]:
            with self.subTest(arm=arm), self.assertRaises(ValueError):
                variant(arm, old, new)

    def test_target_selection_is_exact_and_rejects_unknown_numbers(self):
        wake = (WORDS / "wake.inc").read_text()
        packet = prepare("before", "1,7", wake, wake)
        self.assertEqual({s["number"] for s in packet["scenes"]}, {1, 7})
        for invalid in ["", "0", "1,1", "19", "1,", "1-18"]:
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                prepare("before", invalid, wake, wake)

    def test_missing_grades_never_repeat_the_three_completed_repair_scenes(self):
        wake = (WORDS / "wake.inc").read_text()
        packet = prepare("before", "ungraded", wake, wake)
        self.assertEqual({s["id"]: s["rounds"] for s in packet["scenes"]},
                         {"cut": 2, "notes": 2, "proof": 6, "consent": 1, "export": 6, "release": 3, "library": 1})
        with self.assertRaises(ValueError):
            prepare("combined", "ungraded", wake, wake)

    def test_rate_limited_slots_exclude_every_graded_scene(self):
        wake = (WORDS / "wake.inc").read_text()
        packet = prepare("combined", "limited", wake, wake)
        self.assertEqual(packet["wake"], prepare("combined", "all", wake, wake)["wake"])
        self.assertEqual({s["id"]: s["rounds"] for s in packet["scenes"]},
                         {"export": 2, "dinner": 1, "release": 3})
        with self.assertRaises(ValueError):
            prepare("before", "limited", wake, wake)

    def test_repair_replacements_preserve_the_omission_and_skip_seven_graded_releases(self):
        wake = (WORDS / "wake.inc").read_text()
        original = prepare("omit:14", "14", wake, wake)
        retry = prepare("omit:14", "repair-gaps", wake, wake)
        self.assertEqual(retry["wake"], original["wake"])
        self.assertEqual({s["id"]: s.pop("rounds") for s in retry["scenes"]},
                         {"release": 3, "peer-release": 10, "button": 10, "muddle": 10})
        self.assertEqual(retry["scenes"], original["scenes"])
        for arm in ("before", "integrated", "omit:4", "combined"):
            with self.subTest(arm=arm), self.assertRaises(ValueError):
                prepare(arm, "repair-gaps", wake, wake)

    def test_deleting_one_trial_line_retains_the_rest_of_the_opening(self):
        from word_moments import NOTES
        wake = (WORDS / "wake.inc").read_text()
        proposed = prepare("combined", "all", wake, wake)
        for number in [4, 14, 16, 17, 18]:
            arm = prepare(f"without:{number}", str(number), wake, wake)
            self.assertEqual(arm["wake"], proposed["wake"].replace(" " + NOTES[number], ""))
            self.assertEqual({s["number"] for s in arm["scenes"]}, {number})

    def test_follow_up_preserves_the_shared_wake_budget_and_skips_the_pilot(self):
        wake = (WORDS / "wake.inc").read_text()
        combined = prepare("combined", "all", wake, wake)
        desk = read_words((WORDS / "desk.inc").read_text(), {c["id"] for c in CASES})
        contract = read_words((WORDS / "chat/turn-context.inc").read_text(), {"context"})
        # #3803, 2026-12-26: documented size target, including Desk and the turn contract.
        self.assertLess(len(combined["wake"] + " " + desk + "\n\n" + contract), 3300)
        pilot = prepare("combined", "17", wake, wake)
        rest = prepare("combined", "1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,18", wake, wake)
        self.assertEqual(pilot["wake"], rest["wake"])
        self.assertCountEqual(pilot["scenes"] + rest["scenes"], combined["scenes"])

    def test_isolated_lost_context_changes_only_its_line(self):
        from word_moments import NOTES
        wake = (WORDS / "wake.inc").read_text()
        isolated = prepare("isolated", "17", wake, wake)
        self.assertEqual(isolated["scenes"], prepare("before", "17", wake, wake)["scenes"])
        without = isolated["wake"].replace(" " + NOTES[17], "")
        before = prepare("before", "17", wake, wake)["wake"]
        self.assertEqual(without, before + " " + " ".join(text for n, text in NOTES.items() if n != 17))
        with self.assertRaises(ValueError):
            prepare("isolated", "all", wake, wake)

    def test_guest_probe_changes_one_section_at_a_time_and_keeps_the_same_world(self):
        wake = (WORDS / "wake.inc").read_text()
        isolated = prepare("isolated", "18", wake, wake)
        self.assertEqual(isolated["wake"], prepare("isolated", "17", wake, wake)["wake"])
        expanded = prepare("advice", "18", wake, wake)
        without = prepare("no-pointer", "18", wake, wake)
        compact = prepare("combined", "18", wake, wake)
        self.assertEqual(expanded["scenes"], isolated["scenes"])
        self.assertEqual(without["scenes"], compact["scenes"])
        self.assertEqual(isolated["scenes"], compact["scenes"])
        prefix, suffix = isolated["wake"].split("Before you explain", 1)
        suffix = suffix[suffix.index("Keep a note"):]
        self.assertTrue(expanded["wake"].startswith(prefix))
        self.assertTrue(expanded["wake"].endswith(suffix))
        self.assertIn("open both.", expanded["wake"][len(prefix):-len(suffix)])
        self.assertEqual(expanded["wake"].replace("Keep a note of where to look, not of how it works. ", ""), without["wake"])
        for name in ("advice", "no-pointer"):
            with self.assertRaises(ValueError):
                prepare(name, "4", wake, wake)

    def test_roles_probe_changes_only_the_last_note_and_stays_under_budget(self):
        from word_moments import NOTES
        wake = (WORDS / "wake.inc").read_text()
        control = prepare("combined", "18", wake, wake)
        self.assertEqual(sha256(control["wake"].encode()).hexdigest(),
                         "e2835373854fa2f818d68b6719668b6a217f22ddae3660a023fb055a389e7c76")
        probe = prepare("roles", "18", wake, wake)
        self.assertEqual(probe["scenes"], control["scenes"])
        self.assertEqual(probe["wake"], prepare("roles", "17", wake, wake)["wake"])
        self.assertTrue(probe["wake"].startswith(control["wake"].removesuffix(NOTES[18])))
        self.assertNotEqual(probe["wake"], control["wake"])
        desk = read_words((WORDS / "desk.inc").read_text(), {"desk"})
        contract = read_words((WORDS / "chat/turn-context.inc").read_text(), {"context"})
        self.assertLess(len(probe["wake"] + " " + desk + "\n\n" + contract), 3300)
        for selection in ["all", "4", "17,18"]:
            with self.assertRaises(ValueError):
                prepare("roles", selection, wake, wake)

    def test_all_numbered_cases_have_observable_positive_and_negative_controls(self):
        wake = (WORDS / "wake.inc").read_text()
        packet = prepare("before", "all", wake, wake)
        by_id = {case["id"]: case for case in CASES if "issue" in case}
        for scene in packet["scenes"]:
            self.assertEqual(scene["rubric"], by_id[scene["case"]]["pass"])
            self.assertEqual(len(scene["control"]), len(scene["turns"]))
            self.assertTrue(scene["turns"])
            self.assertTrue(scene["negative"])
