#!/usr/bin/env python3
"""Which queued build a Mac tests, and what its answer means."""

import os
import random
import re
import subprocess
import tempfile
import time
import unittest
from unittest import mock

import queue_macos as q


def line(text):
    """main, and then a queue from its front, one letter a build. `.` not tested, `=` the same engine as the one ahead, `P` passed,
    `p` passed before anything failed, `f` failed once, `F` failed twice, `B` and again after a `P`, `g` a Mac has it, `x` another system failed it."""
    return [{"same": c == "=", "passed_at": {"P": "5", "p": "1"}.get(c, ""), "mac_passed_at": {"P": "5", "p": "1"}.get(c, ""), "failed": {"f": 1, "F": 2, "B": 3}.get(c, 0), "failed_at": "3" if c in "fFB" else "", "failed_last": {"f": "3", "F": "4", "B": "6"}.get(c, ""), "failed_until": {"f": "3", "F": "4", "B": "6"}.get(c, ""), "failed_lately": c in "fFB", "going": c == "g", "out": c == "x"} for c in "p" + text]


# Queues short enough to read. What it does with the real limit is in `Pieces`.
@mock.patch.object(q, "LANDS", 5)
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

    def test_a_pass_that_cant_land_leaves_the_ones_ahead_to_test(self):
        """A Mac passed the fifth, and then another required check failed there."""
        builds = line("....P.....")
        builds[5]["out"] = True
        self.assertEqual(q.landed(builds), 0)
        self.assertEqual(q.choose(builds), 4)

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

    def test_when_the_first_with_an_engine_cant_land_one_behind_it_is_tested(self):
        self.picks("x====", 5)
        self.picks("x=======..", 5)  # the last one that lands with the front
        self.picks("x====.....", 5)
        builds = line("x====")
        builds[1].update(passed_at="5", mac_passed_at="5")
        self.assertIsNone(q.choose(builds))  # that pass counts for the others

    def test_one_the_same_as_main_that_cant_land_doesnt_move_the_front(self):
        builds = line("=.....")
        builds[1]["out"] = True
        self.assertEqual(q.choose(builds), 5)

    def test_a_mac_on_a_build_that_cant_land_covers_nobody(self):
        builds = line("....g.....")
        builds[5]["out"] = True
        self.assertEqual(q.choose(builds), 4)

    def play(self, seed, macs_break=False, out=0):
        """Lets Macs test a made-up queue until nothing is left: (how many can land, who's blamed, its broken one, builds)."""
        dice, now = random.Random(seed), 10
        n = dice.randint(1, 15)
        builds = [{"same": i > 0 and dice.random() < .3, "passed_at": "" if i else "01", "mac_passed_at": "" if i else "01", "failed": 0, "failed_at": "", "failed_last": "", "failed_until": "", "failed_lately": False, "going": False, "out": False} for i in range(n + 1)]
        broken = dice.choice([None, *[i for i in range(1, n + 1) if not builds[i]["same"]]])
        for b in builds[1:]:
            b["out"] = dice.random() < out
        for b in builds[1:next((i for i in range(1, n + 1) if not builds[i]["same"]), n + 1)]:
            b["passed_at"] = "01"  # `settle` passes the ones with main's engine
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
                b["failed"], b["failed_at"], b["failed_last"], b["failed_until"], b["failed_lately"] = b["failed"] + 1, b["failed_at"] or str(now), str(now), str(now), True
            else:
                b["passed_at"], b["mac_passed_at"], b["failed_lately"] = str(now), str(now), False
                for step in 1, -1:  # `settle` passes the ones with the same engine
                    k = place + (step == 1)
                    while 0 < k < len(builds) and builds[k]["same"]:
                        other = builds[k if step == 1 else k - 1]
                        other["passed_at"] = other["passed_at"] or str(now)
                        k += step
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

    def test_with_other_checks_failing_the_right_one_is_still_blamed_and_the_front_lands(self):
        wrong = found = 0
        for seed in range(2000):
            good, blamed, broken, builds = self.play(seed, out=.25)
            with self.subTest(seed=seed):
                fine = [i for i in range(1, broken or len(builds)) if not builds[i]["out"]]
                self.assertLess(good, broken or len(builds))
                waits = [i for i in fine if good < i <= good + q.LANDS]
                self.assertTrue(blamed or not waits, "one that could land with the front still waits")
                # Where none behind the broken one could land anyway, nobody needs to know which it is.
                if broken and any(not b["out"] for b in builds[broken:good + q.LANDS + 1]):
                    found += 1
                    self.assertIsNotNone(blamed)
                    wrong += blamed != broken
        self.assertGreater(found, 500)
        self.assertLess(wrong, found * .1)

    def test_an_outage_that_ends_blames_nobody(self):
        builds = line(".PPPF.....")  # both failures were in it, and the one ahead passed after
        self.assertEqual(q.choose(builds), 5)
        builds[5].update(passed_at="7", mac_passed_at="7")
        self.assertIsNone(q.blamed(builds))

    def test_when_the_tests_fail_on_main_too_nobody_is_blamed(self):
        for seed in range(100):
            self.assertIsNone(self.play(seed, macs_break=True)[1])


class Pieces(unittest.TestCase):
    def queue(self, *texts):
        """main and a queue, one text a build, a letter for each piece: `.` not tested, `P` passed, `f` and `F` failed once and
        twice, `g` a Mac has it. `=` alone is the same engine as the one ahead, and `x` in front is one another system failed.
        The last letter of a text stands for the pieces after it as well."""
        builds, engine = [], 0
        for i, text in enumerate(["P" * q.PIECES, *texts]):
            engine += i > 0 and text != "="
            letters = text.lstrip("x") if text != "=" else "." * q.PIECES
            pieces = [{k: b[k] for k in ("mac_passed_at", "failed", "failed_at", "failed_last", "failed_until", "failed_lately", "going")} for b in line(letters.ljust(q.PIECES, letters[-1]))[1:]]
            builds.append({"number": i, "commit": f"c{i}", "tested": engine, "same": text == "=", "said_at": "", "pieces": pieces, "out": text[0] == "x"})
        return q.whole(builds)

    def test_macs_share_the_furthest_build_that_lands_with_the_front(self):
        self.assertEqual(q.pick(self.queue(*["." * 8] * 5)), (5, 0))
        self.assertEqual(q.pick(self.queue(*["." * 8] * 4, "gg......")), (5, 2))
        self.assertEqual(q.pick(self.queue(*["." * 8] * 4, "gggggggg")), None)
        self.assertEqual(q.pick(self.queue(*["." * 8] * 4, "gggggggg", *["." * 8] * 5)), (10, 0))
        self.assertEqual(len(q.picks(self.queue(*["." * 8] * 4, "gggPPP.."), 3 * q.PIECES)), q.PIECES - 6)

    def test_what_has_begun_is_finished_before_a_new_one_joins(self):
        """The fifth was tested halfway when the first landed and a sixth came."""
        self.assertEqual(q.pick(self.queue(*["." * 8] * 3, "PPPPg...", "." * 8)), (4, 5))

    def test_it_lands_only_when_every_piece_passed(self):
        self.assertEqual(q.landed(self.queue("." * 8, "PPPPPPP.")), 0)
        self.assertEqual(q.landed(self.queue("." * 8, "PPPPPPPP")), 2)
        self.assertEqual(q.landed(self.queue("PPPP....", "=")), 0)
        halves = self.queue("PPPP....", "=")
        for piece in halves[2]["pieces"][4:]:
            piece["mac_passed_at"] = "5"
        self.assertEqual(q.landed(q.whole(halves)), 2)  # the same engine, so the halves make one

    def test_a_failed_piece_is_tried_again_at_once_and_alone(self):
        self.assertEqual(q.pick(self.queue("." * 8, "." * 8, "PPfPPPPP")), (3, 2))
        self.assertEqual(q.pick(self.queue("." * 8, "." * 8, "PPFPPPPP"))[1], 2)  # and then that piece finds the change
        self.assertLess(q.pick(self.queue("." * 8, "." * 8, "PPFPPPPP"))[0], 3)

    def replay(self, fails):
        """#5863 on 1 January 2027: at the front, piece 5 failed, the rest passed, and main had passed it before. Three Macs are free, and
        each round is one test. fails(place, round) is whether that one fails: (rounds after the first failure, who's blamed)."""
        builds = self.queue("PPPPfPPP", *["." * q.PIECES] * 14)
        for piece in builds[0]["pieces"]:
            piece["mac_passed_at"] = "01"
        builds[1]["pieces"][4].update(failed_at="10", failed_last="05", failed_until="10")
        for now in range(1, 9):
            took = []
            while len(took) < 3 and (found := q.pick(q.whole(builds))) and found[0] < 2:
                builds[found[0]]["pieces"][found[1]]["going"] = True
                took.append(found)
            if not took:
                return now - 1, q.at_fault(builds)
            for i, k in took:
                piece = builds[i]["pieces"][k]
                piece["going"] = False
                if fails(i, now):
                    piece.update(failed=piece["failed"] + 1, failed_at=piece["failed_at"] or f"{now}9", failed_last=f"{now}1", failed_until=f"{now}9", failed_lately=True)
                else:
                    piece.update(mac_passed_at=f"{now}9", failed_lately=False)
        self.fail("never ends")

    def test_a_change_that_breaks_its_tests_at_the_front_is_blamed_a_round_sooner(self):
        self.assertEqual(self.replay(lambda place, _: place == 1), (2, 1))  # it took three (#6537)

    def test_broken_macs_still_blame_nobody(self):
        self.assertIsNone(self.replay(lambda *_: True)[1])
        # They were mended while both were being tested, in time for the build ahead only.
        self.assertEqual(self.replay(lambda place, now: place == 1 and now == 1), (2, None))

    def test_an_outage_during_the_overlap_doesnt_delay_the_blame_by_half_an_hour(self):
        self.assertEqual(self.replay(lambda place, now: place == 1 or now == 1), (3, 1))

    def test_the_build_ahead_is_tried_early_only_where_that_can_help(self):
        for texts, place, early in (("." * 8, "PPfPPPPP"), 2, True), (("." * 8, "." * 8, "PPfPPPPP"), 3, False), (("x" + "." * 8, "="), 2, False):
            with self.subTest(texts):
                builds = self.queue(*texts)
                builds[place]["pieces"][2].update(failed=1, failed_at="3", failed_last="3", failed_until="3", going=True)
                self.assertEqual(q.pick(builds) == (place - 1, 2), early)

    def test_the_others_go_on_where_the_failed_piece_passed(self):
        self.assertEqual(q.pick(self.queue("." * 8, "..P.....", "PPFPPPPP"))[0], 2)

    def test_a_piece_of_another_number_of_pieces_says_nothing(self):
        checks = [{"externalId": e} for e in ("7:1/3", f"8:1/{q.PIECES}", None, "9", f"10:2/{q.PIECES}")]
        self.assertEqual([c["externalId"][0] for c in q.of_piece(checks, 0)], ["8"])

    def test_a_failure_a_later_build_passed_holds_nothing_up(self):
        """The first failed a piece twice, and meanwhile the second passed it."""
        builds = self.queue("FPPPPPPP", "PP......")
        self.assertEqual(q.pick(builds), (2, 2))
        self.assertEqual(len(q.picks(builds, 3 * q.PIECES)), q.PIECES - 2)

    def test_macs_that_look_together_take_different_pieces(self):
        builds, env = self.queue(*["." * 8] * 5), {"GITHUB_RUN_ID": "12"}
        builds[5]["mac"], builds[5]["pieces"][0]["going"] = [{"externalId": f"11:1/{q.PIECES}", "status": "IN_PROGRESS", "conclusion": None}], True
        for b in builds[:5]:
            b["mac"] = []
        with mock.patch.object(q, "macs", lambda *_: [{"id": i} for i in (14, 12, 13, 11)]), mock.patch.dict(os.environ, env):
            self.assertEqual(q.share(builds, False), ((5, 1), True))
            os.environ["GITHUB_RUN_ID"] = "14"
            self.assertEqual(q.share(builds, False), ((5, 3), True))

    def test_a_mac_never_tries_again_what_it_failed_itself(self):
        """One bad Mac would otherwise blame a good change by itself, and nobody else would get the retry while it slept."""
        builds = self.queue("fPPPPPPP")
        for b in builds:
            b["mac"] = []
        builds[1]["mac"] = [{"externalId": f"11:1/{q.PIECES}", "status": "COMPLETED", "conclusion": "NEUTRAL"}]
        with mock.patch.object(q, "macs", lambda *_: [{"id": 11}, {"id": 12}, {"id": 13}]):
            for run, awake, takes in ("11", True, None), ("12", False, (1, 0)), ("13", False, None), ("13", True, (1, 0)):
                with self.subTest(run=run, awake=awake), mock.patch.dict(os.environ, GITHUB_RUN_ID=run):
                    self.assertEqual(q.share(builds, awake)[0], takes)
            # It can try the build ahead, but only once another Mac has the retry. Else two failures could be enough to blame.
            builds[0]["pieces"][0]["mac_passed_at"] = "1"
            with mock.patch.dict(os.environ, GITHUB_RUN_ID="11"):
                self.assertIsNone(q.share(q.whole(builds), True)[0])
                builds[1]["pieces"][0]["going"] = True
                self.assertEqual(q.share(builds, True)[0], (0, 0))

    def test_more_macs_than_one_build_needs_dont_all_wait(self):
        nothing = self.queue("PPPPPPPP")
        for b in nothing:
            b["mac"] = []
        with mock.patch.object(q, "macs", lambda *_: [{"id": i} for i in range(1, q.PIECES + 3)]):
            stay = {}
            for run in range(1, q.PIECES + 3):
                with mock.patch.dict(os.environ, GITHUB_RUN_ID=str(run)):
                    stay[run] = q.share(nothing, False)[1]
        self.assertEqual([run for run, stays in stay.items() if not stays], [1, 2])

    def test_no_macs_are_kept_for_an_empty_queue(self):
        self.assertEqual(self.asked(self.queue()), (0, 0))

    def test_a_mac_that_cant_be_made_ready_gives_its_piece_back(self):
        tried = []
        def clean(_):
            tried.append(1)
            raise OSError("no room")
        with mock.patch.multiple(q, look=lambda _: ([build(0, "e0", "P"), build(1, "e1")], (1, 0), True), show=lambda _: None, own_title=lambda: q.TITLE, this_job=lambda: 7, post=lambda *_, **__: 1, clean=clean), \
                mock.patch("time.sleep", lambda _: None), mock.patch("shutil.which", lambda _: "there"), mock.patch("shutil.disk_usage", lambda *_: mock.Mock(free=2**40)), mock.patch.dict(os.environ, RUNNER_TEMP="/tmp"):
            self.assertRaises(OSError, q.work, 1, ["tests"])
        self.assertEqual(len(tried), 4)

    def test_a_run_from_before_there_were_pieces_takes_none(self):
        with mock.patch("shutil.which", lambda _: None), mock.patch.object(q, "look", side_effect=AssertionError):
            q.work(1, ["tests"])

    def test_a_run_asked_for_with_another_number_of_pieces_takes_none(self):
        with mock.patch("shutil.which", lambda _: "there"), mock.patch.object(q, "own_title", lambda: f"a Mac for the merge queue, {q.PIECES - 2} pieces"), mock.patch.object(q, "look", side_effect=AssertionError):
            q.work(1, ["tests"])

    def test_a_mac_that_hangs_loses_its_piece(self):
        for minutes, going in (5, True), (q.LONGEST + 20, False):
            began = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() - minutes * 60))
            check = {"databaseId": 1, "externalId": f"7:1/{q.PIECES}", "status": "IN_PROGRESS", "conclusion": None, "startedAt": began, "completedAt": None, "title": ""}
            queue = [{"number": i, "state": "", "commit": f"c{i}", "mac": [check] if i else [], "others": [], "whole": []} for i in range(2)]
            with mock.patch.multiple(q, macs=lambda *_: [{"id": 7}], commits=lambda: queue, fetch=lambda *_: None, tested=lambda commit: commit):
                self.assertEqual(q.read()[1]["pieces"][0]["going"], going)

    def test_a_check_written_twice_doesnt_keep_its_piece(self):
        """GitHub made the first and didn't say so, so a second was made, and only that one ended."""
        check = lambda i, status, conclusion: {"databaseId": i, "externalId": f"7:1/{q.PIECES}", "status": status, "conclusion": conclusion, "startedAt": "2", "completedAt": "3" if conclusion else None, "title": ""}
        queue = [{"number": i, "state": "", "commit": f"c{i}", "mac": [], "others": [], "whole": []} for i in range(2)]
        queue[1]["mac"] = [check(1, "IN_PROGRESS", None), check(2, "COMPLETED", "NEUTRAL")]
        with mock.patch.multiple(q, macs=lambda *_: [{"id": 7}], commits=lambda: queue, fetch=lambda *_: None, tested=lambda commit: commit):
            self.assertFalse(q.read()[1]["pieces"][0]["going"])

    def test_only_macs_that_run_this_tool_count(self):
        with open(os.path.join(os.path.dirname(__file__), "../../.github/workflows/rust-v2-macos.yml")) as f:
            self.assertIn(f"\nrun-name: {q.TITLE}\n", f.read())
        runs = [{"id": 1, "display_title": q.TITLE}, {"id": 2, "display_title": "rust-v2-macos"}]
        with mock.patch.object(q, "api", lambda _: {"workflow_runs": runs}), mock.patch.dict(os.environ, GITHUB_REPOSITORY="o/r", ASK_FROM="main"):
            self.assertEqual([r["id"] for r in q.macs("queued")], [1])

    def test_a_pass_on_the_same_engine_clears_a_build(self):
        builds = self.queue("PPPPPPPP", "BPPPPPPP", "=")
        self.assertEqual(q.at_fault(builds), 2)
        builds[3]["pieces"][0]["mac_passed_at"] = "5"
        self.assertIsNone(q.at_fault(builds))

    def asked(self, builds, here=(), in_line=0):
        """How many Macs all of a queue's builds ask for, when they ask at the same moment."""
        runs = {"in_progress": [{"id": i, "minutes": m} for i, m in enumerate(here)], "queued": [{"id": 90 + i} for i in range(in_line)], "pending": []}
        with mock.patch.multiple(q, macs=lambda status, *_: runs[status], minutes_here=lambda r: r["minutes"]):
            return sum(q.ask(builds, b["commit"])[0] for b in builds[1:]), q.ask(builds, None)[0]

    def test_builds_that_ask_together_dont_ask_twice(self):
        fifteen = self.queue(*["." * 8] * 15)
        self.assertEqual(self.asked(fifteen), (q.PIECES, q.PIECES))  # one build, the last, stands for them all
        with mock.patch.object(q, "LANDS", 5):
            self.assertEqual(self.asked(fifteen), (q.IN_LINE, q.IN_LINE))
            self.assertEqual(self.asked(fifteen, in_line=q.IN_LINE), (0, 0))

    def test_a_mac_for_each_piece_lands_a_full_queue_with_one_build(self):
        builds = self.queue(*["." * q.PIECES] * 15)
        for piece in builds[0]["pieces"]:
            piece["mac_passed_at"] = "01"
        q.whole(builds)
        for _ in range(q.PIECES):
            place, k = q.pick(builds)
            self.assertEqual(place, 15)
            builds[place]["pieces"][k]["going"] = True
        for piece in builds[15]["pieces"]:
            piece.update(going=False, mac_passed_at="02")
        q.whole(builds)
        self.assertEqual(q.landed(builds), 15)
        self.assertEqual(self.asked(self.queue(*["." * 8] * 5), here=[5] * q.PIECES), (0, 0))

    def test_one_builds_worth_of_macs_is_kept_and_replaced_in_time(self):
        nothing = self.queue("PPPPPPPP")
        self.assertEqual(self.asked(nothing), (q.PIECES, q.PIECES))
        self.assertEqual(self.asked(nothing, here=[5] * q.PIECES), (0, 0))
        self.assertEqual(self.asked(nothing, here=[5] * (q.PIECES - 3) + [170] * 3), (3, 3))

    def test_a_piece_isnt_taken_for_the_whole_by_an_older_mac(self):
        self.assertNotEqual(q.MAC.removesuffix(" (trial)"), "rust-v2 on macOS")

    def play(self, seed, flaky=.02, out=0.0):
        """A Mac for each piece on a made-up queue, each piece five minutes: (landed, blamed, broken, builds, minutes until that's known).
        A failure's last time is when that try began, as in `read`."""
        dice = random.Random(seed)
        n = dice.randint(1, 20)
        builds = self.queue(*["=" if dice.random() < .2 else "." * q.PIECES for _ in range(n)])
        for piece in builds[0]["pieces"]:
            piece["mac_passed_at"] = "01"
        q.whole(builds)
        for b in builds[1:]:
            b["out"] = dice.random() < out
        broken = dice.choice([None, *[i for i in range(1, n + 1) if not builds[i]["same"]]])
        where = dice.sample(range(q.PIECES), dice.choice([1, 1, 2, q.PIECES]))
        now, idle = 10, 0
        while idle < 7:
            took = []
            while len(took) < q.PIECES and (found := q.pick(builds)):
                piece = builds[found[0]]["pieces"][found[1]]
                self.assertFalse(piece["going"])
                piece["going"] = True
                took.append(found)
            now += 1
            idle = 0 if took else idle + 1
            self.assertLess(now, 99, (seed, "never ends"))
            for i, k in took:
                piece = builds[i]["pieces"][k]
                bad = broken is not None and i >= broken and k in where or dice.random() < flaky
                piece.update(going=False, failed_lately=bad)
                if bad:
                    piece.update(failed=piece["failed"] + 1, failed_at=piece["failed_at"] or f"{now * 2:03}", failed_last=f"{now * 2 - 1:03}", failed_until=f"{now * 2:03}")
                else:
                    piece["mac_passed_at"] = f"{now * 2:03}"
            if not took:
                for b in builds:
                    for piece in b["pieces"]:
                        piece["failed_lately"] = False
            q.whole(builds)
            if q.at_fault(builds) is not None:
                break
        return q.landed(builds), q.at_fault(builds), broken, builds, (now - 10 - idle) * 5

    def test_with_pieces_too_the_right_one_is_blamed_and_nothing_broken_lands(self):
        wrong, slow = 0, []
        for seed in range(150):
            good, blamed, broken, builds, minutes = self.play(seed)
            with self.subTest(seed=seed):
                self.assertLess(good, broken or len(builds))
                if broken is None:
                    self.assertTrue(blamed or good == len(builds) - 1)
                else:
                    self.assertIsNotNone(blamed)
                wrong += blamed not in (None, broken)
                slow.append(minutes)
        self.assertLess(wrong, 8)

    def test_with_pieces_and_other_checks_failing_the_front_still_lands(self):
        for seed in range(150):
            good, blamed, broken, builds, _ = self.play(seed, out=.25)
            with self.subTest(seed=seed):
                self.assertLess(good, broken or len(builds))
                waits = [i for i in range(good + 1, min(good + q.LANDS + 1, broken or len(builds))) if not builds[i]["out"]]
                self.assertTrue(blamed or not waits, "one that could land with the front still waits")

    def test_together_the_pieces_run_every_test_once(self):
        ran = {}
        with tempfile.TemporaryDirectory() as temp:
            for tool in "cargo", "rustup", "codesign", "python3":
                with open(os.path.join(temp, tool), "w") as f:
                    f.write(f'#!/bin/bash\necho "RAN {tool} $*"\n[[ -z "${{BREAKS:-}}" || "$*" != *"$BREAKS"* ]]\n')
                os.chmod(os.path.join(temp, tool), 0o755)
            root = os.path.abspath(os.path.join(os.path.dirname(__file__), "../.."))
            env = {k: v for k, v in os.environ.items() if k not in ("RUNNER_ENVIRONMENT", "PIECE")} | {"PATH": f"{temp}:{os.environ['PATH']}"}
            for piece in None, "1/1", *[f"{k + 1}/{q.PIECES}" for k in range(q.PIECES)]:
                said = subprocess.run(["bash", "engine/tools/queue_macos_tests.sh"], cwd=root, env=env | ({"PIECE": piece} if piece else {}), capture_output=True, text=True, check=True).stdout
                ran[piece] = [line for line in said.splitlines() if line.startswith(("RAN cargo", "RAN python3"))]
            compiles = subprocess.run(["bash", "engine/tools/queue_macos_tests.sh"], cwd=root, env=env | {"PIECE": f"0/{q.PIECES}"}, capture_output=True, text=True, check=True).stdout
            self.assertEqual([line for line in compiles.splitlines() if line.startswith("RAN cargo")], ["RAN cargo nextest run --workspace --locked --no-run"])
            # The gate's failure is the piece's (#6164).
            failed = subprocess.run(["bash", "engine/tools/queue_macos_tests.sh"], cwd=root, env=env | {"PIECE": f"{q.PIECES}/{q.PIECES}", "BREAKS": "run_lived_in"}, capture_output=True, text=True)
        self.assertEqual(ran["1/1"], ran[None])
        cut = [re.search(r"nextest run --workspace --locked .*--partition hash:(\d+)/(\d+)$", ran[f"{k + 1}/{q.PIECES}"][0]).groups() for k in range(q.PIECES - 1)]
        self.assertEqual(cut, [(str(k + 1), str(q.PIECES - 1)) for k in range(q.PIECES - 1)])
        gate = "RAN python3 tools/lived-in/run_lived_in.py --mode strict --bin-dir target/debug"
        # The gate's piece does nothing else (#6223), and the other pieces share the rest.
        self.assertEqual([line.split(" --bin=")[0] for line in ran[f"{q.PIECES}/{q.PIECES}"]], ["RAN cargo build --locked", gate])
        pieces = [line for k in range(q.PIECES) for line in ran[f"{k + 1}/{q.PIECES}"][k < q.PIECES - 1:]]
        whole = ["RAN cargo test --locked --workspace --doc" if line == "RAN cargo test --locked --workspace" else line for line in ran[None]]
        self.assertEqual(sorted(pieces), sorted(whole))
        # They replace the login keychain, so nothing comes after them.
        for of in ran.values():
            self.assertFalse([line for line in of[:-1] if "--run-ignored only" in line])
        self.assertEqual(failed.returncode, 1, failed.stderr)
        steps = failed.stdout.splitlines()
        self.assertIn("run_lived_in.py", steps[-1])  # nothing after it ran
        self.assertTrue(steps[-2].startswith("RAN codesign --force --options runtime"), steps[-2])


def here(path):
    with open(os.path.join(os.path.dirname(__file__), path)) as f:
        return f.read()


def build(number, engine, mac=(), others=None, whole=()):
    piece = {"mac_passed_at": "5" if mac == "P" else "", "failed": 3 if mac == "F" else 0, "failed_at": "3" if mac == "F" else "", "failed_last": "6" if mac == "F" else "", "failed_until": "6" if mac == "F" else "", "failed_lately": False, "going": False}
    return {"number": number, "commit": f"c{number}", "tested": engine, "mac": [], "said_at": "", "pieces": [dict(piece) for _ in range(q.PIECES)], "whole": [{"conclusion": c, "title": t} for c, t in whole], "others": [{"conclusion": others}] if others else [],
            "same": False, "passed_at": "5" if mac == "P" else "", "out": others == "FAILURE"}


class GiveWay(unittest.TestCase):
    """Releases 1 and 2 were asked for before the way to release changed, 3 and 4 after. 9 is one that failed."""

    def setUp(self):
        self.macs = {n: "queued" for n in (1, 2, 3, 4)}
        self.ways = {1: "old", 2: "old", 3: "new", 4: "new", 9: "old"}
        self.waiting, self.failed_at, self.failed_job = [1, 2, 3, 4], "05", q.MAC_RELEASE
        self.ended = []

    def api(self, path):
        if "/jobs" in path:
            n = int(re.search(r"runs/(\d+)/", path)[1])
            if n == 9:
                return {"jobs": [{"name": self.failed_job, "status": "completed", "conclusion": "failure", "completed_at": self.failed_at}]}
            return {"jobs": [{"name": q.MAC_RELEASE, "status": self.macs[n], "conclusion": None, "completed_at": None}]}
        if "/releases?" in path:
            return [{"tag_name": "v1-9", "published_at": "08"}, {"tag_name": "v2-2.0.1", "published_at": "04"}]
        return {"workflow_runs": [{"id": n, "head_sha": str(n), "updated_at": "09"} for n in ([9] if "status=failure" in path else self.waiting)]}

    def run_(self, *command):
        if command[0] == "git":
            return self.ways[int(command[2])]
        self.ended.append(int(re.search(r"runs/(\d+)/cancel", command[-1])[1]))

    def ends(self):
        self.ended = []
        with mock.patch.multiple(q, api=self.api, fetch=lambda *_: None, run=self.run_), mock.patch.dict(os.environ, GITHUB_REPOSITORY="o/r"), mock.patch("builtins.print"):
            q.end_releases("4")
        return self.ended

    def test_releases_that_would_fail_again_leave_their_places_to_one_that_can_build_the_newest(self):
        self.assertEqual(self.ends(), [1, 2])

    def test_they_stay_while_what_they_build_hasnt_failed(self):
        self.failed_at = "03"  # before the last release, in a run that ended after it
        self.assertEqual(self.ends(), [])
        self.failed_at, self.failed_job = "05", "build (windows)"
        self.assertEqual(self.ends(), [])
        self.failed_job = q.MAC_RELEASE
        for way in "new", "a third":  # then the older one may be all that still works
            self.ways[9] = way
            self.assertEqual(self.ends(), [])

    def test_only_those_of_the_way_that_failed_go(self):
        self.ways[2] = "a third"
        self.assertEqual(self.ends(), [1])

    def test_they_stay_until_one_that_can_build_the_newest_waits_for_its_mac(self):
        self.waiting = [1, 2]
        self.assertEqual(self.ends(), [])
        self.waiting, self.macs[3], self.macs[4] = [1, 2, 3, 4], "in_progress", "completed"
        self.assertEqual(self.ends(), [])

    def test_one_whose_mac_has_come_goes_on(self):
        self.macs[1], self.macs[2] = "in_progress", "completed"
        self.assertEqual(self.ends(), [])

    def test_a_failed_look_doesnt_fail_the_asking(self):
        self.ways = {}
        self.assertEqual(self.ends(), [])
        with mock.patch.object(q, "give_way", mock.Mock(side_effect=subprocess.CalledProcessError(1, "gh", stderr="no"))), mock.patch("builtins.print"):
            q.end_releases("4")

    def test_with_none_waiting_nothing_goes(self):
        self.waiting = []
        self.assertEqual(self.ends(), [])

    def test_it_goes_by_what_a_release_goes_by(self):
        """`why_not` in release_mac.py compares these two before it builds a commit newer than its own."""
        with open(os.path.join(os.path.dirname(os.path.abspath(q.__file__)), "release_mac.py")) as file:
            said = file.read()
        self.assertIn('f".github/workflows/{WORKFLOW}", "engine/tools/release_mac.py"]', said)
        self.assertIn(f'WORKFLOW = "{q.RELEASES}"', said)
        self.assertIn(f'"{q.MAC_RELEASE}"', said)
        self.assertEqual(q.ITS_WAY, (f".github/workflows/{q.RELEASES}", "engine/tools/release_mac.py"))


class Say(unittest.TestCase):
    def says(self, *builds):
        said = []
        with mock.patch.object(q, "post", lambda commit, name, status, conclusion, title, *more, **also: said.append((commit, name, conclusion, title))):
            q.reconcile([build(0, "e0", "P"), *builds])
        return said

    def test_both_halves_have_to_pass(self):
        self.assertEqual(self.says(build(1, "e1", "P")), [])
        self.assertEqual(self.says(build(1, "e1", others="SUCCESS")), [])
        self.assertEqual(self.says(build(1, "e1", "P", others="SUCCESS")), [("c1", q.WHOLE, "success", "Linux and Windows passed, and Macs passed all of the same engine")])
        self.assertEqual(self.says(build(1, "e0", others="SUCCESS"))[0][2:], ("success", "Linux and Windows passed, and main has the same engine"))
        self.assertEqual(self.says(build(1, "e1", "P"), build(2, "e1", others="SUCCESS"))[0][:3], ("c2", q.WHOLE, "success"))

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

    def test_no_job_in_the_queue_says_rust_v2(self):
        """Only `settle` may, because it looks for a Mac's pass. A job with that name would let a change land on Linux and Windows
        alone, also when it's skipped."""
        workflow = here("../../.github/workflows/rust-v2.yml")
        names = [name.strip("'\"") for name in re.findall(r"(?m)^    name: (.+)$", workflow)]
        self.assertNotRegex(workflow, r"(?m)^  rust-v2:")
        self.assertFalse([name for name in names if name == q.WHOLE or f"'{q.WHOLE}'" in name])
        job = re.search(r"\n  others:\n(.+?)(?=\n  \w+:\n|\Z)", workflow, re.S)[1]
        self.assertIn(f"name: {q.OTHERS}\n", job)
        # What's tested mustn't bring the tool that says it passed.
        self.assertEqual(re.findall(r"uses: (.+)", job), ["actions/checkout@v6"] * 2)
        self.assertEqual(re.findall(r"(?m)^        with: (.+)", job), ["&main-tools", "*main-tools"])
        self.assertEqual(re.findall(r"git fetch .+", job), ["git fetch --quiet --depth=1 --filter=blob:none origin main && git checkout --quiet --detach FETCH_HEAD || echo \"Going on with main's tools from the start of this job.\""])
        self.assertIn("ref: main\n", job)
        self.assertEqual(re.findall(r"queue_macos\.py (\w+)", job), ["ask", "settle"])
        self.assertEqual(workflow.count("checks: write"), 1)

    def test_the_mac_runs_what_a_build_of_its_own_ran(self):
        self.assertRegex(here("queue_macos_tests.sh"), r"(?m)^ *cargo test --locked --workspace$")
        self.assertRegex(here("queue_macos_tests.sh"), r"(?m)^set -euo pipefail$")
        ran, runs = (re.sub(r"\s+", " ", here(path).replace("\\\n", " ")) for path in ("../../.github/workflows/rust-v2.yml", "queue_macos_tests.sh"))
        self.assertIn(re.search(r"cargo --config 'env\.LIBSQLITE3.+? --exact", ran)[0], runs)
        # Linux checks a Mac's code for the queue too, so its Macs don't (#6323).
        mac_code = re.search(r" mac-code: (.+?) steps: .+? run: (cargo clippy .+?) mac-code-at-once: (.+?) #", ran)
        self.assertIn(" if: needs.changes.outputs.engine == 'true' ", mac_code[1])
        self.assertEqual(mac_code[2].strip(), "cargo clippy --workspace --all-targets --locked --target aarch64-apple-darwin -- -D warnings")
        self.assertRegex(mac_code[3], r" if: github\.event_name == 'merge_group' .* steps: \*mac-code-steps$")
        self.assertNotIn("cargo clippy", runs)
        # The same tests, named to cargo-nextest, which has them compiled already.
        for tests, here_named in ("-p ouro-daemon --locked sign_ins -- --ignored", "package(ouro-daemon) & test(/^sign_ins::/)"), ("-p ouro-vault --locked -- --ignored", "package(ouro-vault)"):
            self.assertIn(tests, ran)
            self.assertRegex(runs, rf"--run-ignored only -E '[^']*{re.escape(here_named)}")

    def test_what_the_checks_on_a_build_mean(self):
        def look(state="AWAITING_CHECKS", mac=(), others=(), whole=()):
            made = lambda found: [{"databaseId": i, "status": "COMPLETED", "conclusion": c, "completedAt": f"2026-12-31T0{i}:00:00Z", "startedAt": f"2026-12-31T0{i}:00:00Z", "title": t, "externalId": f"7:1/{q.PIECES}"} for i, (c, t) in enumerate(found)]
            queue = [{"number": 0, "state": "", "commit": "c0", "mac": [], "others": [], "whole": []}, {"number": 1, "state": state, "commit": "c1", "mac": made(mac), "others": made(others), "whole": made(whole)}]
            with mock.patch.multiple(q, macs=lambda *_: [], commits=lambda: queue, fetch=lambda *_: None, tested=lambda commit: commit):
                return q.read()[1]
        self.assertTrue(look(mac=[("SUCCESS", "")])["pieces"][0]["mac_passed_at"])
        for conclusion in "NEUTRAL", "CANCELLED", "FAILURE", "TIMED_OUT":
            self.assertFalse(look(mac=[(conclusion, "")])["passed_at"], conclusion)
        self.assertEqual(look(mac=[("NEUTRAL", ""), ("CANCELLED", "")])["pieces"][0]["failed"], 1)
        self.assertFalse(look(others=[("SUCCESS", "")])["out"])
        for conclusion in "FAILURE", "CANCELLED", "SKIPPED":
            self.assertTrue(look(others=[(conclusion, "")])["out"], conclusion)
        self.assertTrue(look("UNMERGEABLE", mac=[("SUCCESS", "")], others=[("SUCCESS", "")])["out"])
        # It can't land because of this tool's own word: it waits to be taken out, or for a Mac after Windows passed on a rerun.
        self.assertFalse(look("UNMERGEABLE", whole=[("FAILURE", q.BLAME)])["out"])
        self.assertFalse(look("UNMERGEABLE", others=[("FAILURE", ""), ("SUCCESS", "")], whole=[("FAILURE", "Linux or Windows didn't pass")])["out"])
        self.assertTrue(look("UNMERGEABLE", whole=[("FAILURE", q.BLAME), ("SUCCESS", "")])["out"])
        self.assertIn("engine", q.TESTED)

    def test_only_tests_that_passed_say_so(self):
        said = {}
        for passed in True, False, None:
            posted, places = [], iter([(1, 0), (1, 0), None])
            with mock.patch.multiple(q, read=lambda: [build(0, "e0", "P"), build(1, "e1")], show=lambda *_: None, reconcile=lambda *_: None, clean=lambda _: None, share=lambda *_: (next(places), False), own_title=lambda: q.TITLE, this_job=lambda: 7,
                                     test=lambda *args: passed if args[-1] != f"0/{q.PIECES}" else True, post=lambda commit, name, status, conclusion=None, *more, **also: posted.append((commit, name, conclusion))), \
                    mock.patch("shutil.which", lambda _: "there"), mock.patch("shutil.disk_usage", lambda *_: mock.Mock(free=2**40)), tempfile.TemporaryDirectory() as temp, mock.patch.dict(os.environ, RUNNER_TEMP=temp, GITHUB_RUN_ID="7"):
                open(os.path.join(temp, "tests.log"), "w").close()
                q.work(1, ["tests"])
            said[passed] = posted[-1]
        self.assertEqual(said, {True: ("c1", q.MAC, "success"), False: ("c1", q.MAC, "neutral"), None: ("c1", q.MAC, "cancelled")})

    def works(self, places, free=2**40, answers=lambda piece: True):
        """What a Mac does with the pieces it's offered, one after another."""
        did, places = [], iter([*places, None])
        def test(commit, command, log, piece):
            did.append(piece.split("/")[0])
            return answers(piece)
        with mock.patch.multiple(q, look=lambda _: ([build(0, "e0", "P"), build(1, "e1")], next(places), False), show=lambda *_: None, clean=lambda _: None, own_title=lambda: q.TITLE, this_job=lambda: 7, test=test,
                                 post=lambda commit, name, status, *_, **__: did.append("takes") if status == "in_progress" else None), \
                mock.patch("shutil.which", lambda _: "there"), mock.patch("shutil.rmtree", lambda *_, **__: did.append("clears")), mock.patch("shutil.disk_usage", lambda *_: mock.Mock(free=free)), \
                tempfile.TemporaryDirectory() as temp, mock.patch.dict(os.environ, RUNNER_TEMP=temp):
            open(os.path.join(temp, "tests.log"), "w").close()
            q.work(1, ["tests"])
            return did[:]

    def test_a_new_mac_compiles_before_it_takes_a_piece(self):
        self.assertEqual(self.works([(1, 0), (1, 2), (1, 3)]), ["0", "takes", "3", "takes", "4"])
        last = str(q.PIECES)
        self.assertEqual(self.works([(1, q.PIECES - 1), (1, 0), (1, 0)]), ["takes", last, "0", "takes", "1"])
        # Its build left the queue before it was compiled.
        left = iter([None, True, True])
        self.assertEqual(self.works([(1, 0)] * 3, answers=lambda _: next(left)), ["0", "0", "takes", "1"])
        # The piece says that it doesn't compile.
        self.assertEqual(self.works([(1, 0)] * 2, answers=lambda _: False), ["0", "takes", "1"])

    def test_a_mac_with_too_little_room_still_takes_pieces(self):
        self.assertEqual(self.works([(1, 0)] * 4, free=0), ["clears", "0", "takes", "1", "clears", "0", "takes", "1"])

    def test_the_tests_decide_and_dont_get_the_token(self):
        with tempfile.TemporaryDirectory() as temp, mock.patch.object(q, "clean", lambda _: None), mock.patch.dict(os.environ, GH_TOKEN="made-up", GITHUB_TOKEN="made-up"):
            log = os.path.join(temp, "log")
            self.assertTrue(q.test("c1", ["true"], log, "1/8"))
            self.assertFalse(q.test("c1", ["false"], log, "1/8"))
            self.assertTrue(q.test("c1", ["bash", "-c", 'test -z "${GH_TOKEN:-}${GITHUB_TOKEN:-}"'], log, "1/8"))

    def test_the_names_of_failed_tests(self):
        log = "test a::b ... ok\ntest a::c ... \x1b[31mFAILED\x1b[0m\ntest result: FAILED. 1 passed\ntest a::c ... FAILED\n"
        self.assertEqual(q.failed_tests(log), ["a::c"])
        log = "        PASS [   0.1s] (1/9) ouro-core a::b\n  TRY 1 FAIL [   0.1s] (2/9) ouro-core a::c\n        \x1b[31mFAIL\x1b[0m [  12.0s] ( 3/99) ouro-daemon::ouro-daemon copies::d\n     SIGABRT [   0.1s] ouro-core a::e\n"
        self.assertEqual(q.failed_tests(log), ["a::c", "copies::d", "a::e"])
        log = "[lived-in] scenario J: PASS in 3.1s\n[lived-in] scenario K: FAIL in 12.0s (doctor_is_green)\n[lived-in] error: could not download Desk\n"
        self.assertEqual(q.failed_tests(log), ["scenario K: FAIL in 12.0s (doctor_is_green)", "error: could not download Desk"])


if __name__ == "__main__":
    unittest.main()
