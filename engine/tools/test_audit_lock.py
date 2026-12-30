#!/usr/bin/env python3
"""python3 engine/tools/test_audit_lock.py"""

import contextlib
import io
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest import mock

import audit_lock

HTTP = "RUSTSEC-1 http 0.12.0"
OLDER_HTTP = "RUSTSEC-1 http 0.11.0"
ZIP = "RUSTSEC-2 zip 1.0.0"
CLEAN = "none serde 1.0.0"


NO_FETCH = "error: couldn't fetch advisory database: git operation failed: Transport handshake failed"
BAD_IGNORES = "error: cargo-audit fatal error: parse error: TOML parse error at line 1, column 11"
BAD_LOCK = "error: not found: Couldn't load Cargo.lock"
NO_INDEX = "warning: couldn't update crates.io index: registry: failed to request cargo version information"
NOT_CHECKED = "The check for yanked crates didn't finish"
SLOW = "slow"


class AuditLock(unittest.TestCase):
    """Stand-ins for cargo-audit 0.23.0 and gh.

    A line of a lockfile here is an advisory, the crate it is in and its version.
    """

    def audit(self, head, base=None, ignored=(), base_ignored=(), commit="abc", warnings=None, main=None, **fails):
        """The exit code and the output. With `main`, that is a second base, as in the merge queue. For a run by hand
        `commit` is main...abc, `base` where the branch left main and `main` what main has now.

        `fails` holds what goes wrong: `tries`, what each audit says instead of reporting; `base_audit`, the same for
        the base's; `parted`, what gh says when asked where the branch left main; `yanked`, what the check for yanked
        crates says; and `gh`, what gh says. SLOW runs out of time.
        """
        with tempfile.TemporaryDirectory() as folder:
            engine = Path(folder)
            (engine / ".cargo").mkdir()
            (engine / "Cargo.lock").write_text("\n".join(head))
            (engine / ".cargo" / "audit.toml").write_text("\n".join(ignored))
            tries = list(fails.get("tries", ()))
            self.commands = []

            def stops(command, said):
                if said == SLOW:
                    raise subprocess.TimeoutExpired(command, 1)
                return subprocess.CompletedProcess(command, 1, "", said)

            def report(command, cwd):
                if cwd != engine and "base_audit" in fails:
                    return stops(command, fails["base_audit"])
                if tries:
                    return stops(command, tries.pop(0))
                skip = (Path(cwd) / ".cargo" / "audit.toml").read_text().split()
                found = [line.split() for line in (Path(cwd) / "Cargo.lock").read_text().splitlines()]
                items = [
                    {"advisory": {"id": name, "title": f"About {name}"}, "package": {"name": crate, "version": version}}
                    for name, crate, version in found
                    if name != "none" and name not in skip
                ]
                printed = json.dumps({"vulnerabilities": {"list": items}, "warnings": warnings or {}})
                return subprocess.CompletedProcess(command, 1 if items else 0, printed, "")

            def plain_text(command):
                said = fails.get("yanked", "")
                if said == SLOW:
                    return stops(command, said)
                printed = "Crate:     http\nVersion:   0.12.0\nTitle:     Header injection\n\n"
                if not said:
                    printed += "Crate:     futures-util\nVersion:   0.3.30\nWarning:   yanked\n\n"
                said = f"    Updating crates.io index\n{said}\n    Scanning Cargo.lock for vulnerabilities\n"
                return subprocess.CompletedProcess(command, 0, printed, said)

            def run(command, cwd=None, **_):
                self.commands.append(command)
                if command[0] == "cargo-audit":
                    return report(command, cwd) if "--json" in command else plain_text(command)
                if "gh" in fails:
                    return stops(command, fails["gh"])
                if "/compare/" in command[2]:
                    if "parted" in fails:
                        return stops(command, fails["parted"])
                    self.assertIn("/compare/main...abc?", command[2])
                    return subprocess.CompletedProcess(command, 0, "fork\n", "")
                at = command[2].split("?ref=")[1]
                self.assertIn(at, ("main", "fork") if commit == "main...abc" else (commit, "refs/heads/main"))
                lock = main if at in ("main", "refs/heads/main") else base
                lines = lock if "Cargo.lock" in command[2] else base_ignored
                return subprocess.CompletedProcess(command, 0, "\n".join(lines), "")

            out = io.StringIO()
            with mock.patch.object(audit_lock, "ENGINE", engine), mock.patch.object(audit_lock.subprocess, "run", run):
                with contextlib.redirect_stdout(out):
                    second = "" if main is None or commit == "main...abc" else "refs/heads/main"
                    return audit_lock.main(["--base", commit, "--base", second]), out.getvalue()

    def test_an_advisory_the_base_has_passes_and_is_named(self):
        code, said = self.audit([HTTP], base=[HTTP])
        self.assertEqual(code, 0)
        self.assertIn("http 0.12.0: About RUSTSEC-1", said)

    def test_an_added_vulnerable_crate_fails_and_only_it_is_the_error(self):
        code, said = self.audit([HTTP, ZIP], base=[HTTP])
        self.assertEqual(code, 1)
        known, error = said.split("::error::")
        self.assertIn("http 0.12.0", known)
        self.assertIn("zip 1.0.0", error)
        self.assertNotIn("http 0", error)

    def test_a_further_vulnerable_version_is_the_only_one_blamed(self):
        code, said = self.audit([HTTP, OLDER_HTTP], base=[HTTP])
        self.assertEqual(code, 1)
        known, error = said.split("::error::")
        self.assertIn("http 0.12.0:", known)
        self.assertIn("http 0.11.0:", error)
        self.assertNotIn("0.12.0", error)

    def test_a_vulnerable_version_in_anothers_place_passes(self):
        code, said = self.audit([OLDER_HTTP], base=[HTTP])
        self.assertEqual(code, 0)
        self.assertIn("http 0.11.0: About RUSTSEC-1", said)
        self.assertNotIn("Already on the base", said)

    def test_a_change_that_stops_ignoring_an_advisory_has_to_fix_it(self):
        code, said = self.audit([HTTP, ZIP], base=[HTTP, ZIP], base_ignored=["RUSTSEC-2"])
        self.assertEqual(code, 1)
        known, error = said.split("::error::")
        self.assertIn("zip 1.0.0", error)
        self.assertNotIn("zip", known)
        self.assertEqual(self.audit([HTTP], base=[HTTP, ZIP], base_ignored=["RUSTSEC-2"])[0], 0)
        code, said = self.audit([HTTP, ZIP], base=[HTTP, ZIP], ignored=["RUSTSEC-2"], base_ignored=["RUSTSEC-2"])
        self.assertEqual(code, 0)
        self.assertNotIn("zip", said)

    def test_in_the_queue_an_advisory_new_to_main_or_to_the_entry_ahead_fails(self):
        for main, ahead, build, code in (
            ([CLEAN], [HTTP], [HTTP], 1),
            ([HTTP], [CLEAN], [HTTP], 1),
            ([HTTP], [CLEAN], [OLDER_HTTP], 1),
            ([HTTP], [CLEAN], [CLEAN], 0),
            ([HTTP], [HTTP], [HTTP], 0),
            ([HTTP], [HTTP], [OLDER_HTTP], 0),
        ):
            with self.subTest(main=main, ahead=ahead, build=build):
                found, said = self.audit(build, base=ahead, main=main)
                self.assertEqual(found, code)
                self.assertEqual("Already on the base" in said, build == [HTTP] and not code)

    def test_a_run_by_hand_fails_only_for_what_neither_main_nor_where_the_branch_left_it_has(self):
        for left, main, branch, blamed in (
            ([CLEAN], [HTTP], [HTTP], None),
            ([HTTP], [CLEAN], [HTTP], None),
            ([HTTP], [HTTP], [HTTP], None),
            ([HTTP], [CLEAN], [HTTP, ZIP], "zip"),
            ([HTTP], [HTTP], [HTTP, ZIP], "zip"),
            ([OLDER_HTTP], [HTTP], [OLDER_HTTP, HTTP], None),
            ([CLEAN], [CLEAN], [HTTP], "http"),
        ):
            with self.subTest(left=left, main=main, branch=branch):
                code, said = self.audit(branch, commit="main...abc", base=left, main=main)
                self.assertEqual(code, 1 if blamed else 0)
                known, _, error = said.partition("::error::")
                named = [crate for crate in ("http", "zip") if f"- {crate} " in error]
                self.assertEqual(named, [blamed] if blamed else [])
                self.assertEqual("- http " in known, blamed != "http")

    def test_a_run_by_hand_fails_for_a_warning_its_branch_stops_ignoring(self):
        code, _ = self.audit([HTTP], commit="main...abc", base=[HTTP], main=[HTTP], base_ignored=["RUSTSEC-1"])
        self.assertEqual(code, 1)

    def test_every_advisory_fails_a_run_by_hand_when_where_it_left_main_is_unknown(self):
        for refusal in ("gh: Not Found (HTTP 404)", "gh: Bad Gateway (HTTP 502)", SLOW):
            code, said = self.audit([HTTP], commit="main...abc", base=[HTTP], main=[HTTP], parted=refusal)
            self.assertEqual(code, 1)
            self.assertIn("Couldn't find where the branch left main", said)

    def test_every_advisory_fails_without_a_base(self):
        self.assertEqual(self.audit([HTTP], commit="")[0], 1)
        for refusal in ("gh: Not Found (HTTP 404)", "gh: Bad Gateway (HTTP 502)"):
            code, said = self.audit([HTTP], gh=refusal)
            self.assertEqual(code, 1)
            self.assertNotIn("Compared with", said)

    def test_a_clean_lockfile_passes_without_asking_for_the_base(self):
        self.assertEqual(self.audit([CLEAN])[0], 0)
        self.assertEqual([command[0] for command in self.commands], ["cargo-audit"] * 2)

    def test_every_warning_is_shown_and_fails_nothing(self):
        crate = {"name": "atty", "version": "0.2.14"}
        about = {"id": "RUSTSEC-3", "title": "Unaligned read"}
        warnings = {
            "unsound": [{"kind": "unsound", "package": crate, "advisory": about}],
            "unmaintained": [{"kind": "unmaintained", "package": crate, "advisory": about}],
        }
        code, said = self.audit([CLEAN], warnings=warnings)
        self.assertEqual(code, 0)
        self.assertIn("::warning::atty 0.2.14 is unsound: Unaligned read", said)
        self.assertIn("::warning::atty 0.2.14 is unmaintained: Unaligned read", said)

    def test_yanked_crates_are_named_or_the_log_says_they_were_not_checked(self):
        for head, expected in (([CLEAN], 0), ([HTTP], 1)):
            code, said = self.audit(head, commit="")
            self.assertEqual(code, expected)
            self.assertIn("::warning::futures-util 0.3.30 is yanked", said)
            self.assertNotIn("http 0.12.0 is yanked", said)
            self.assertNotIn(NOT_CHECKED, said)
            for fault in (NO_INDEX, SLOW):
                code, said = self.audit(head, commit="", yanked=fault)
                self.assertEqual(code, expected)
                self.assertIn(NOT_CHECKED, said)

    def test_a_file_that_cannot_be_read_is_named_at_once_without_advice_to_run_again(self):
        for fault in (BAD_IGNORES, BAD_LOCK):
            code, said = self.audit([CLEAN], tries=[fault])
            self.assertEqual(code, 1)
            self.assertEqual(len(self.commands), 1)
            self.assertIn(fault, said.split("::error::")[1])
            self.assertNotIn("again", said)
            self.assertNotIn("crates.io", said)

    def test_a_fetch_that_fails_or_hangs_is_tried_again(self):
        for fault in (NO_FETCH, SLOW):
            self.assertEqual(self.audit([CLEAN], tries=[fault])[0], 0)
            code, said = self.audit([CLEAN], tries=[fault] * audit_lock.TRIES)
            self.assertEqual(code, 1)
            self.assertIn("Run this job again", said.split("::error::")[1])
            self.assertNotIn("crates.io", said)

    def test_a_change_can_land_on_a_base_that_cannot_be_audited(self):
        self.assertEqual(self.audit([CLEAN], base=[HTTP], base_audit=BAD_IGNORES)[0], 0)
        code, said = self.audit([HTTP], base=[HTTP], base_audit=BAD_IGNORES)
        self.assertEqual(code, 1)
        self.assertIn("Couldn't audit the base", said)
        self.assertNotIn("Compared with", said)


if __name__ == "__main__":
    unittest.main()
