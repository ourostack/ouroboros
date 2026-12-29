#!/usr/bin/env python3
"""python3 engine/tools/test_audit_lock.py"""

import contextlib
import io
from pathlib import Path
import unittest
from unittest import mock

import audit_lock


def report(*found):
    """A cargo-audit report of (advisory, crate, version)."""
    items = [
        {"advisory": {"id": name, "title": f"About {name}"}, "package": {"name": crate, "version": version}}
        for name, crate, version in found
    ]
    return {"vulnerabilities": {"list": items}, "warnings": {}}


HTTP = ("RUSTSEC-1", "http", "0.12.0")
OLDER_HTTP = ("RUSTSEC-1", "http", "0.11.0")
ZIP = ("RUSTSEC-2", "zip", "1.0.0")


class AuditLock(unittest.TestCase):
    def audit(self, head, base, commit="abc"):
        """The exit code and what was printed; a base of None is one GitHub didn't give."""
        base_lock = None if base is None else Path("base.lock")
        reports = {audit_lock.ENGINE / "Cargo.lock": head, base_lock: base}
        said = io.StringIO()
        with (
            mock.patch.object(audit_lock, "audit", lambda lock, *_: (reports[lock], None)),
            mock.patch.object(audit_lock, "lock_at", lambda *_: base_lock),
            contextlib.redirect_stdout(said),
        ):
            return audit_lock.main(["--base", commit]), said.getvalue()

    def test_an_advisory_the_base_has_passes_and_is_named(self):
        code, said = self.audit(report(HTTP), report(HTTP))
        self.assertEqual(code, 0)
        self.assertIn("http 0.12.0: About RUSTSEC-1", said)

    def test_an_added_vulnerable_crate_fails_and_only_it_is_the_error(self):
        code, said = self.audit(report(HTTP, ZIP), report(HTTP))
        self.assertEqual(code, 1)
        error = said.split("::error::")[1]
        self.assertIn("zip 1.0.0", error)
        self.assertNotIn("http 0.12.0", error)

    def test_a_further_vulnerable_version_fails_and_a_swapped_one_passes(self):
        self.assertEqual(self.audit(report(HTTP, OLDER_HTTP), report(HTTP))[0], 1)
        self.assertEqual(self.audit(report(OLDER_HTTP), report(HTTP))[0], 0)

    def test_every_advisory_fails_without_a_base(self):
        self.assertEqual(self.audit(report(HTTP), None)[0], 1)
        self.assertEqual(self.audit(report(HTTP), report(HTTP), commit="")[0], 1)

    def test_no_advisories_passes(self):
        self.assertEqual(self.audit(report(), None)[0], 0)


if __name__ == "__main__":
    unittest.main()
