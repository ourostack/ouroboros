#!/usr/bin/env python3
"""Writes what each v2 release changed, for `ouro-v2` to carry (ourostack/ouroboros#3974).

  release_changes.py <version> <output.json>

The output is {"versions": [{"version": "v2-2.0.4", "changes": ["..."]}, ...]}, newest first:
`version` is HEAD. The lines are the change notes (changes/*.md) of pull requests that changed the
engine's own code. Each is under the version its own commit is numbered (release_mac.py), whether or
not that was released, because a release can be built before the one before it has its tag. Up to
v2-2.0.72, the last release numbered another way, they are under the release that brought them. It
reads names from history and text from the checkout, so a checkout without file history (`filter: blob:none`) is
enough.
"""

import json
import re
import subprocess
import sys
from pathlib import Path

from release_mac import COUNTS_FROM

# The last release numbered before release_mac.py was. The next one is over v2-2.0.200.
BY_TAG = "v2-2.0.72"

# What goes into the program an agent runs: its source, its dependencies, and what the build reads.
# The sim and eval crates, tests and examples are in no release.
ENGINE = re.compile(
    r"engine/(crates/(?!ouro-(sim|eval)/)|senses/|words/.*\.inc$|Cargo\.|rust-toolchain|\.cargo/|build-commit\.rs$)"
    r"(?!.*(\b|_)(tests?|examples|benches)(/|\.rs$))"
)
RELEASE = re.compile(r"v2-(\d+)\.(\d+)\.(\d+)")


def git(root, *args):
    return subprocess.run(
        ["git", "-C", str(root), "-c", "core.quotePath=false", *args], capture_output=True, text=True, encoding="utf-8", check=True
    ).stdout


def lines(note):
    """A note's paragraphs and bullets, one line each, as scripts/release-version.cjs reads them."""
    found, open_line = [], False
    for line in map(str.strip, note.splitlines()):
        bullet = re.match(r"[-*]\s+(.*)", line)
        if not line or line.startswith("#"):
            open_line = False
        elif bullet or not open_line:
            found.append(bullet[1] if bullet else line)
            open_line = True
        else:
            found[-1] += " " + line
    return found


def landed(root, since, until):
    """What pull requests that changed the engine added in since..until, newest first: how many commits
    of it follow the pull request, and its notes."""
    log = git(
        root, "log", "--first-parent", "--no-renames", "--name-status", "--format=%x00%ct", f"{since}..{until}"
    )
    # The merge queue rebases: a pull request's commits land one after another, in the same second.
    pulls = {}
    for after, commit in enumerate(log.split("\0")[1:]):
        second, *files = commit.strip().splitlines()
        _, notes, engine = pulls.setdefault(second, (after, [], []))
        for file in filter(None, files):
            status, path = file.split("\t", 1)
            if ENGINE.match(path):
                engine.append(path)
            elif status == "A" and re.fullmatch(r"changes/[^/]+\.md", path) and path != "changes/README.md":
                notes.append(path)
    return [(after, notes) for after, notes, engine in pulls.values() if engine and notes]


def number(tag):
    return [int(n) for n in RELEASE.fullmatch(tag).groups()]


def changes(root, version):
    def text(notes):
        paths = (Path(root, note) for note in notes)
        # A note removed since then has no say any more.
        return [line for path in paths if path.is_file() for line in lines(path.read_text(encoding="utf-8", errors="replace"))]

    tags = [t for t in git(root, "tag", "--merged", "HEAD", "--list", "v2-*").split() if RELEASE.fullmatch(t)]
    tags = sorted((t for t in tags if number(t) <= number(BY_TAG)), key=number)
    if not {COUNTS_FROM, BY_TAG} <= set(tags):
        return {"versions": []}
    versions = [
        {"version": name, "changes": [line for _, notes in landed(root, since, name) for line in text(notes)]}
        for since, name in zip(tags, tags[1:])
    ]
    major, minor, patch = number(COUNTS_FROM)
    # `main` has no merge commits, so each commit's number is one more than its parent's.
    last = patch + int(git(root, "rev-list", "--count", f"{COUNTS_FROM}..HEAD"))
    for after, notes in reversed(landed(root, BY_TAG, "HEAD")):
        versions.append({"version": f"v2-{major}.{minor}.{last - after}", "changes": text(notes)})
    if not versions or versions[-1]["version"] != version:
        versions.append({"version": version, "changes": []})
    return {"versions": versions[::-1]}


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    root = Path(__file__).resolve().parents[2]
    found = changes(root, sys.argv[1])
    Path(sys.argv[2]).write_text(json.dumps(found, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
    print(f"{sys.argv[1]}: {sum(len(entry['changes']) for entry in found['versions'])} changes since the first release")
