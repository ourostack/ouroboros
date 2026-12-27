"""Check the case beside each compiled string. This does not grade model behaviour."""

import json
from pathlib import Path
import re
import unittest


ENGINE = Path(__file__).resolve().parents[1]
WORDS = ENGINE / "words"
CASES = json.loads(Path(__file__).with_name("word_cases.json").read_text(encoding="utf-8"))
BASELINE = {"lookup", "exact", "password", "group", "waiting"}


def labelled_lines(source, cases):
    """Only Rust string literals and concat!, so case labels never reach the reader."""
    lines = source.splitlines()
    joined = lines[:1] == ["concat!("] and lines[-1:] == [")"]
    if (not joined and len(lines) != 1) or (joined and len(lines) == 2):
        raise ValueError("expected one labelled string or concat! of labelled strings")
    for n, line in enumerate(lines[1:-1] if joined else lines, 2 if joined else 1):
        match = re.fullmatch(r'\s*/\* ([a-z0-9-]+) \*/ (".*")' + ("," if joined else ""), line)
        if not match or match[1] not in cases:
            raise ValueError(f"line {n}: name a case from tools/word_cases.json beside the words")
        yield match[1], json.loads(match[2])


def read_words(source, cases):
    return "".join(text for _, text in labelled_lines(source, cases))


class WordCases(unittest.TestCase):
    def test_fictional_trials_cover_the_baseline_and_each_open_question(self):
        self.assertEqual(len(CASES), len({c["id"] for c in CASES}))
        # The numbered trials and settings come from ouroboros#3803.
        trials = [c for c in CASES if "issue" in c]
        self.assertEqual(sorted(c["issue"] for c in trials), list(range(1, 19)))
        self.assertEqual({c["where"] for c in trials}, {"direct", "company", "club", "solo"})
        for case in CASES:
            self.assertTrue(case["given"].strip() and case["pass"].strip(), case)

    def test_wake_keeps_the_baseline_and_the_exceptions_from_3790(self):
        wake = (WORDS / "wake.inc").read_text(encoding="utf-8")
        labels = {label for label, text in labelled_lines(wake, {c["id"] for c in CASES}) if text.strip()}
        required = BASELINE | {"repair", "harm", "waiting-job", "typo"}
        self.assertFalse(required - labels, f"missing wake cases: {required - labels}")

    def test_every_line_names_a_case(self):
        cases = {c["id"] for c in CASES}
        self.assertTrue((WORDS / "wake.inc").is_file(), "missing wake instructions")
        for path in WORDS.rglob("*"):
            if path.is_file():
                with self.subTest(file=path.relative_to(WORDS)):
                    self.assertTrue(read_words(path.read_text(encoding="utf-8"), cases).strip())

    def test_missing_or_invented_cases_fail_even_in_the_middle(self):
        for bad in ['"extra",', '/* invented */ "extra",', '/* lookup */ "one", "extra",']:
            source = f'concat!(\n/* lookup */ "first",\n{bad}\n/* exact */ "last",\n)'
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                read_words(source, {"lookup", "exact"})


if __name__ == "__main__":
    unittest.main()
