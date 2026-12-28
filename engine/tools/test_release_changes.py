#!/usr/bin/env python3
"""A made-up history: which change notes each v2 release carries."""

import subprocess
import tempfile
import unittest
from pathlib import Path

from release_changes import changes, lines


class ReleaseChanges(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.second = 1_700_000_000
        self.git("init", "-q", "-b", "main")
        self.land({"engine/crates/a/src/main.rs": "0"})

    def git(self, *args):
        when = f"{self.second} +0000"
        who = {"NAME": "Fixture", "EMAIL": "fixture@example.invalid", "DATE": when}
        env = {f"GIT_{role}_{key}": value for role in ("AUTHOR", "COMMITTER") for key, value in who.items()}
        env.update(GIT_CONFIG_GLOBAL="/dev/null", GIT_CONFIG_SYSTEM="/dev/null", PATH="/usr/bin:/bin:/usr/local/bin")
        subprocess.run(["git", "-C", str(self.root), *args], check=True, env=env)

    def land(self, *commits, tag=None):
        """One pull request, rebased onto main."""
        self.second += 60
        for files in commits:
            for name, text in files.items():
                path = self.root / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(text, encoding="utf-8")
            self.git("add", "-A")
            self.git("commit", "-qm", "change")
        if tag:
            self.git("tag", tag)

    def test_each_release_has_the_engine_notes_since_the_one_before(self):
        self.land({"engine/crates/a/src/main.rs": "1", "changes/before.md": "Before counting."}, tag="v2-2.0.0")
        self.land({"engine/crates/a/src/main.rs": "2", "changes/nine.md": "Nine."}, tag="v2-2.0.9")
        self.land({"src/cli.ts": "1", "changes/npm-only.md": "Only the npm package."})
        self.land({"engine/crates/a/src/main.rs": "3"}, {"changes/two-commits.md": "- One.\n- Two,\n  wrapped.\n"}, tag="v2-2.0.10")
        self.land({"engine/crates/a/tests/a.rs": "1", "engine/README.md": "1", "changes/tests.md": "Only tests."})
        self.git("tag", "v2-dryrun")
        self.land({"engine/crates/a/src/main.rs": "4", "changes/newest.md": "# Heading\n\nNewest."})
        expected = [
            {"version": "v2-2.0.11", "changes": ["Newest."]},
            {"version": "v2-2.0.10", "changes": ["One.", "Two, wrapped."]},
            {"version": "v2-2.0.9", "changes": ["Nine."]},
        ]
        self.assertEqual(changes(self.root, "v2-2.0.11")["versions"], expected)
        # The same once the release job has tagged it.
        self.git("tag", "v2-2.0.11")
        self.assertEqual(changes(self.root, "v2-2.0.11")["versions"], expected)

    def test_a_branch_build_without_tags_has_none(self):
        self.assertEqual(changes(self.root, "v2-0.0.0-abc"), {"versions": []})

    def test_a_badly_encoded_note_stops_no_release(self):
        self.land({"engine/crates/a/src/main.rs": "1"}, tag="v2-2.0.0")
        (self.root / "changes").mkdir()
        (self.root / "changes/café.md").write_bytes(b"It\x92s here.")
        self.land({"engine/crates/a/src/main.rs": "2"})
        self.assertEqual(changes(self.root, "v2-2.0.1")["versions"][0]["changes"], ["It\ufffds here."])

    def test_paragraphs_and_bullets_are_lines(self):
        self.assertEqual(lines("One\nline.\n\nTwo.\n* Three.\n"), ["One line.", "Two.", "Three."])


if __name__ == "__main__":
    unittest.main()
