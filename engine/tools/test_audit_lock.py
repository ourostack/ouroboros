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


class AuditLock(unittest.TestCase):
    """Stand-ins for cargo-audit and gh; a line of a lockfile here is an advisory, the crate it is in and its version."""

    def audit(self, head, base=None, ignored=(), base_ignored=(), commit="abc", warnings=None, said="", slow=0, gh=""):
        """The exit code and the output. `slow` audits run out of time, and `gh` is what it says when it fails."""
        with tempfile.TemporaryDirectory() as folder:
            engine = Path(folder)
            (engine / ".cargo").mkdir()
            (engine / "Cargo.lock").write_text("\n".join(head))
            (engine / ".cargo" / "audit.toml").write_text("\n".join(ignored))
            left = {"slow": slow}
            self.commands = []

            def cargo_audit(command, cwd):
                database = Path(command[command.index("--db") + 1])
                (database / "crates").mkdir(parents=True, exist_ok=True)
                if left["slow"]:
                    left["slow"] -= 1
                    raise subprocess.TimeoutExpired(command, 1)
                skip = (Path(cwd) / ".cargo" / "audit.toml").read_text().split()
                found = [line.split() for line in (Path(cwd) / "Cargo.lock").read_text().splitlines()]
                items = [
                    {"advisory": {"id": name, "title": f"About {name}"}, "package": {"name": crate, "version": version}}
                    for name, crate, version in found
                    if name != "none" and name not in skip
                ]
                report = {"vulnerabilities": {"list": items}, "warnings": warnings or {}}
                return subprocess.CompletedProcess(command, 1 if items else 0, json.dumps(report), said)

            def run(command, cwd=None, **_):
                self.commands.append(command)
                if command[0] == "cargo-audit":
                    return cargo_audit(command, cwd)
                if gh:
                    return subprocess.CompletedProcess(command, 1, "", gh)
                lines = base if "Cargo.lock" in command[2] else base_ignored
                return subprocess.CompletedProcess(command, 0, "\n".join(lines), "")

            out = io.StringIO()
            with mock.patch.object(audit_lock, "ENGINE", engine), mock.patch.object(audit_lock.subprocess, "run", run):
                with contextlib.redirect_stdout(out):
                    return audit_lock.main(["--base", commit]), out.getvalue()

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
        self.assertEqual(self.audit([OLDER_HTTP], base=[HTTP])[0], 0)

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

    def test_every_advisory_fails_without_a_base(self):
        self.assertEqual(self.audit([HTTP], commit="")[0], 1)
        for refusal in ("gh: Not Found (HTTP 404)", "gh: Bad Gateway (HTTP 502)"):
            code, said = self.audit([HTTP], gh=refusal)
            self.assertEqual(code, 1)
            self.assertNotIn("This change adds", said)

    def test_a_clean_lockfile_passes_without_asking_for_the_base(self):
        self.assertEqual(self.audit([CLEAN])[0], 0)
        self.assertEqual([command[0] for command in self.commands], ["cargo-audit"])

    def test_every_warning_is_shown_and_fails_nothing(self):
        crate = {"name": "atty", "version": "0.2.14"}
        about = {"id": "RUSTSEC-3", "title": "Unaligned read"}
        warnings = {
            "unsound": [{"kind": "unsound", "package": crate, "advisory": about}],
            "yanked": [{"kind": "yanked", "package": {"name": "zip", "version": "1.0.0"}, "advisory": None}],
        }
        code, said = self.audit([CLEAN], warnings=warnings)
        self.assertEqual(code, 0)
        self.assertIn("::warning::atty 0.2.14 is unsound: Unaligned read", said)
        self.assertIn("::warning::zip 1.0.0 is yanked", said)

    def test_a_check_for_yanked_crates_that_did_not_run_is_said(self):
        code, said = self.audit([CLEAN], said="warning: couldn't open crates.io index")
        self.assertEqual(code, 0)
        self.assertIn("::warning::warning: couldn't open crates.io index", said)
        code, said = self.audit([CLEAN], slow=1)
        self.assertEqual(code, 0)
        self.assertIn("skips the check for yanked crates", said)
        self.assertIn("--no-yanked", self.commands[-1])
        self.assertNotIn("::warning::", self.audit([CLEAN])[1])

    def test_an_audit_that_never_answers_fails(self):
        with self.assertRaises(SystemExit) as stopped:
            self.audit([CLEAN], slow=audit_lock.TRIES)
        self.assertEqual(stopped.exception.code, 1)


if __name__ == "__main__":
    unittest.main()
