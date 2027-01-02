#!/usr/bin/env python3
"""A made-up history: which change notes a v2 release carries."""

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

    def released(self):
        """The two releases that the numbering goes by, four commits apart."""
        self.land({"engine/crates/a/src/main.rs": "66", "changes/before.md": "Before counting."}, tag="v2-2.0.66")
        self.land({"engine/crates/a/src/main.rs": "67", "changes/sixty-seven.md": "Sixty-seven."}, tag="v2-2.0.67")
        self.land({"src/cli.ts": "1", "changes/npm-only.md": "Only the npm package."})
        self.land({"engine/crates/a/src/main.rs": "72"}, {"changes/two-commits.md": "- One.\n- Two,\n  wrapped.\n"}, tag="v2-2.0.72")
        return [
            {"version": "v2-2.0.72", "changes": ["One.", "Two, wrapped."]},
            {"version": "v2-2.0.67", "changes": ["Sixty-seven."]},
        ]

    def test_a_change_is_under_the_number_of_the_commit_that_brought_it(self):
        known = self.released()
        self.land({"engine/crates/a/src/main.rs": "73"}, {"changes/first.md": "First."})
        self.land({"engine/crates/a/tests/a.rs": "1", "engine/README.md": "1", "changes/tests.md": "Only tests."})
        self.land({"engine/crates/a/src/main.rs": "74", "changes/newest.md": "# Heading\n\nNewest."})
        expected = [{"version": "v2-2.0.74", "changes": ["Newest."]}, {"version": "v2-2.0.72", "changes": ["First."]}, *known]
        self.assertEqual(changes(self.root, "v2-2.0.74")["versions"], expected)
        # The same whether or not a release before it has its tag yet, and once it has its own.
        self.git("tag", "v2-2.0.73", "HEAD~1")
        self.git("tag", "v2-2.0.74")
        self.assertEqual(changes(self.root, "v2-2.0.74")["versions"], expected)

    def test_a_release_that_ends_on_no_engine_note_still_has_its_entry(self):
        known = self.released()
        self.land({"engine/README.md": "1"})
        self.assertEqual(changes(self.root, "v2-2.0.71")["versions"], [{"version": "v2-2.0.71", "changes": []}, *known])

    def test_only_what_the_release_is_built_from_counts(self):
        known = self.released()
        self.land({"engine/.cargo/config.toml": "1", "engine/crates/a/tests/a.rs": "1", "changes/build.md": "A build setting."})
        self.land({"engine/crates/a/examples/trial.rs": "1", "changes/example.md": "Only an example."})
        self.land({"engine/crates/a/examples/trial.rs": "2", "engine/crates/a/src/lib.rs": "1", "changes/both.md": "Both."})
        self.land({"engine/crates/ouro-sim/src/lib.rs": "1", "engine/crates/ouro-eval/src/main.rs": "1", "changes/trials.md": "Only trial tools."})
        self.land({"engine/crates/a/skills/hello/SKILL.md": "1", "changes/skill.md": "A built-in skill."})
        self.land({"engine/words/cases.json": "1", "changes/case.md": "Only a case."})
        self.land({"engine/words/chat/a.inc": "1", "changes/words.md": "New words."})
        found = changes(self.root, "v2-2.0.77")["versions"]
        self.assertEqual([entry["changes"] for entry in found], [["New words."], ["A built-in skill."], ["Both."], ["A build setting."], *(k["changes"] for k in known)])

    def test_a_branch_build_without_tags_has_none(self):
        self.assertEqual(changes(self.root, "v2-0.0.0-abc"), {"versions": []})

    def test_a_badly_encoded_note_stops_no_release(self):
        self.released()
        (self.root / "changes/café.md").write_bytes(b"It\x92s here.")
        self.land({"engine/crates/a/src/main.rs": "2"})
        self.assertEqual(changes(self.root, "v2-2.0.71")["versions"][0]["changes"], ["It\ufffds here."])

    def test_paragraphs_and_bullets_are_lines(self):
        self.assertEqual(lines("One\nline.\n\nTwo.\n* Three.\n"), ["One line.", "Two.", "Three."])


if __name__ == "__main__":
    unittest.main()
