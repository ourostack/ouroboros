#!/usr/bin/env python3
"""Which queued build a Mac tests, and what its answer means."""

import os
import random
import re
import unittest
from unittest import mock

import queue_macos as q


def line(text):
    """main, and then a queue from its front, one letter a build. `.` not tested, `=` the same engine as the one ahead, `P` passed,
    `p` passed before anything failed, `f` failed once, `F` failed twice, `B` and again after a `P`, `g` a Mac has it, `x` another system failed it."""
    return [{"same": c == "=", "passed_at": {"P": "5", "p": "1"}.get(c, ""), "mac_passed_at": {"P": "5", "p": "1"}.get(c, ""), "failed": {"f": 1, "F": 2, "B": 3}.get(c, 0), "failed_at": "3" if c in "fFB" else "", "failed_last": {"f": "3", "F": "4", "B": "6"}.get(c, ""), "failed_lately": c in "fFB", "going": c == "g", "out": c == "x"} for c in "p" + text]


class Choose(unittest.TestCase):
    def picks(self, text, place):
        with self.subTest(text):
            self.assertEqual(q.choose(line(text)), place)

    def test_the_first_mac_takes_the_furthest_that_can_land_with_the_front(self):
        self.picks("...............", 5)
        self.picks("...", 3)
        self.picks("...=.====", 5)
        self.picks("...==....", 3)  # the last two bring nothing for a Mac to test
        self.picks("===......", 8)  # those three can land already

    def test_the_next_macs_take_the_next_fives(self):
        self.picks("....g..........", 10)
        self.picks("....g....g.....", 15)
        self.picks("....g....g....g", None)
        self.picks("....P..........", 10)
        self.picks("..g............", 8)

    def test_a_pass_too_far_back_doesnt_hide_the_front(self):
        self.picks("....f....P", 2)  # five at most land together, so the tenth's pass can't land the first
        self.picks(".........P", 5)
        self.picks("....P....P.....", 15)

    def test_one_another_system_failed_isnt_worth_a_mac(self):
        self.picks("....x......", 4)
        self.picks("xxxxx......", 10)

    def test_nothing_to_test(self):
        for text in "", "===", "....P", "..P==":
            self.picks(text, None)

    def test_after_a_failure_it_looks_for_the_change_that_did_it(self):
        self.picks("....f.....", 2)
        self.picks(".P..f.....", 3)
        self.picks(".PP.f.....", 4)
        self.picks(".PPPf.....", 5)  # it may have been chance
        self.picks("f.........", 1)
        self.picks(".g..f.....", 1)

    def test_before_it_blames_it_tries_the_one_ahead_again(self):
        self.picks(".pppF.....", 4)
        self.picks("F.........", 0)  # main
        self.picks(".PPPF.....", 5)  # the one ahead passes, so was it an outage?
        self.picks(".PPPB.....", None)
        for text, blamed in (".PPPB.....", 5), (".PPPF.....", None), (".pppF.....", None), ("F...", None), ("PxB", None), (".F", None), (".PPPf", None), ("....", None):
            with self.subTest(text):
                self.assertEqual(q.blamed(line(text)), blamed)

    def test_a_chance_failure_on_linux_doesnt_hide_the_broken_one_behind_it(self):
        builds = line(".B...")
        builds[1].update(out=True, passed_at="5", mac_passed_at="5")
        self.assertEqual(q.blamed(builds), 2)

    def test_one_that_fails_everywhere_isnt_tried_again_and_again(self):
        builds = line("xf...")
        builds[1].update(failed=1, failed_at="2", failed_last="2")
        self.assertNotEqual(q.choose(builds), 1)

    def play(self, seed, macs_break=False):
        """Lets Macs test a made-up queue until nothing is left: (how many can land, who's blamed, its broken one, builds)."""
        dice, now = random.Random(seed), 10
        n = dice.randint(1, 15)
        builds = [{"same": i > 0 and dice.random() < .3, "passed_at": "" if i else "01", "mac_passed_at": "" if i else "01", "failed": 0, "failed_at": "", "failed_last": "", "failed_lately": False, "going": False, "out": False} for i in range(n + 1)]
        broken = dice.choice([None, *[i for i in range(1, n + 1) if not builds[i]["same"]]])
        halves = 0
        while (place := q.choose(builds)) is not None or any(b["failed_lately"] for b in builds) and halves < 5:
            if place is None:  # half an hour goes by
                halves += 1
                for b in builds:
                    b["failed_lately"] = False
                continue
            now += 1
            self.assertLess(now, 99, seed)
            b = builds[place]
            if macs_break or broken is not None and place >= broken or dice.random() < .1:
                b["failed"], b["failed_at"], b["failed_last"], b["failed_lately"] = b["failed"] + 1, b["failed_at"] or str(now), str(now), True
            else:
                b["passed_at"], b["mac_passed_at"], b["failed_lately"] = str(now), str(now), False
        return q.landed(builds), q.blamed(builds), broken, builds

    def test_whatever_is_broken_or_flaky_the_right_one_is_blamed_and_the_rest_land(self):
        by_chance = 0
        for seed in range(600):
            good, blamed, broken, builds = self.play(seed)
            with self.subTest(seed=seed):
                if broken is None:
                    by_chance += blamed is not None
                    self.assertTrue(blamed or good == len(builds) - 1)
                else:
                    self.assertLess(good, broken)  # nothing broken lands
                    self.assertIsNotNone(blamed)
                    by_chance += blamed != broken
        self.assertLess(by_chance, 40)  # a test that fails one time in ten can fail twice in a row, and then somebody queues it again

    def test_an_outage_that_ends_blames_nobody(self):
        builds = line(".PPPF.....")  # both failures were in it, and the one ahead passed after
        self.assertEqual(q.choose(builds), 5)
        builds[5].update(passed_at="7", mac_passed_at="7")
        self.assertIsNone(q.blamed(builds))

    def test_when_the_tests_fail_on_main_too_nobody_is_blamed(self):
        for seed in range(100):
            self.assertIsNone(self.play(seed, macs_break=True)[1])


def build(number, engine, mac=(), others=None, whole=()):
    return {"number": number, "commit": f"c{number}", "tested": engine, "mac": [], "whole": [{"conclusion": c, "title": t} for c, t in whole], "others": [{"conclusion": others}] if others else [],
            "same": False, "passed_at": "5" if mac == "P" else "", "mac_passed_at": "5" if mac == "P" else "", "failed": 3 if mac == "F" else 0, "failed_at": "3" if mac == "F" else "", "failed_last": "6" if mac == "F" else "", "failed_lately": False, "going": False, "out": others == "FAILURE"}


class Say(unittest.TestCase):
    def says(self, *builds):
        said = []
        with mock.patch.object(q, "post", lambda commit, name, status, conclusion, title, *more, **also: said.append((commit, name, conclusion, title))):
            q.reconcile([build(0, "e0", "P"), *builds])
        return said

    def test_both_halves_have_to_pass(self):
        self.assertEqual(self.says(build(1, "e1", "P")), [])
        self.assertEqual(self.says(build(1, "e1", others="SUCCESS")), [])
        self.assertEqual(self.says(build(1, "e1", "P", others="SUCCESS")), [("c1", q.WHOLE, "success", "Linux and Windows passed, and a Mac passed the same engine in the build of #1")])
        self.assertEqual(self.says(build(1, "e0", others="SUCCESS"))[0][2:], ("success", "Linux and Windows passed, and main has the same engine"))
        self.assertEqual(self.says(build(1, "e1", "P"), build(2, "e1", others="SUCCESS"))[0][:3], ("c2", q.WHOLE, "success"))

    def test_the_queues_own_jobs_never_say_rust_v2(self):
        """Only `settle` may, because it looks for a Mac's pass. A job with that name would let a change land on Linux and Windows alone."""
        with open(os.path.join(os.path.dirname(__file__), "../../.github/workflows/rust-v2.yml")) as f:
            gate = re.search(r"\n  gate:\n(.+?)\n    steps:\n", f.read(), re.S)[1]
        self.assertIn(f"name: ${{{{ github.event_name == 'merge_group' && '{q.OTHERS}' || ", gate)
        # Skipped, its name isn't worked out, so it would never report.
        self.assertRegex(gate, r"(?m)^    if: always\(\)$")

    def test_it_says_a_thing_once(self):
        self.assertEqual(self.says(build(1, "e1", "P", others="SUCCESS", whole=[("SUCCESS", "")])), [])
        self.assertEqual(self.says(build(1, "e1", others="FAILURE"))[0][2:], ("failure", "Linux or Windows didn't pass"))
        self.assertEqual(self.says(build(1, "e1", others="FAILURE", whole=[("FAILURE", "")])), [])

    def test_the_one_to_blame_is_named_even_when_linux_failed_too(self):
        broken = build(2, "e2", "F", others="FAILURE", whole=[("FAILURE", "Linux or Windows didn't pass")])
        self.assertEqual(self.says(build(1, "e1", "P"), broken), [("c2", q.WHOLE, "failure", q.BLAME)])
        broken["whole"].append({"conclusion": "FAILURE", "title": q.BLAME})
        self.assertEqual(self.says(build(1, "e1", "P"), broken), [])

    def test_every_check_is_read_once_however_github_lists_it(self):
        """The fifth build of a trial queue, as GitHub gave it: nothing by the job's name, and each of the Mac's checks twice."""
        mac = {"nodes": [{"databaseId": 163706129697, "conclusion": "NEUTRAL"}, {"databaseId": 163705120482, "conclusion": "NEUTRAL"}]}
        others = {"nodes": [{"databaseId": 163702568714, "conclusion": "SUCCESS"}]}
        found = q.checks({"mac": {"nodes": [{"mac": mac}, {"mac": mac}]}, "others": {"nodes": []}, "whole": None, "any": {"nodes": [{"mac": mac, "others": others, "whole": {"nodes": []}}]}})
        self.assertEqual({half: [c["databaseId"] for c in of] for half, of in found.items()}, {"mac": [163705120482, 163706129697], "others": [163702568714], "whole": []})

    def test_the_names_of_failed_tests(self):
        log = "test a::b ... ok\ntest a::c ... \x1b[31mFAILED\x1b[0m\ntest result: FAILED. 1 passed\ntest a::c ... FAILED\n"
        self.assertEqual(q.failed_tests(log), ["a::c"])


if __name__ == "__main__":
    unittest.main()
