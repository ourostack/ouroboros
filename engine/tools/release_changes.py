#!/usr/bin/env python3
"""Writes what each v2 release changed, for `ouro-v2` to carry (ourostack/ouroboros#3974).

  release_changes.py <version> <output.json>

The output is {"versions": [{"version": "v2-2.0.4", "changes": ["..."]}, ...]}, newest first:
`version` is HEAD, and every v2-X.Y.Z tag HEAD contains has its own entry. The lines are the
change notes (changes/*.md) added since the release before, without the notes of pull requests
that left the engine's own code alone. It reads names from history and text from the checkout, so a
checkout without file history (`filter: blob:none`) is enough.
"""

import json
import re
import subprocess
import sys
from pathlib import Path

# What goes into the program an agent runs: its source, its dependencies, and what the build reads.
# The sim and eval crates, tests and examples are in no release.
ENGINE = re.compile(
    r"engine/(crates/(?!ouro-(sim|eval)/)|senses/|Cargo\.|rust-toolchain|\.cargo/|build-commit\.rs$)"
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
    """The notes added in since..until, newest first, by pull requests that changed the engine."""
    log = git(
        root, "log", "--first-parent", "--no-renames", "--name-status", "--format=%x00%ct", f"{since}..{until}"
    )
    # The merge queue rebases: a pull request's commits land one after another, in the same second.
    pulls = {}
    for commit in log.split("\0")[1:]:
        second, *files = commit.strip().splitlines()
        notes, engine = pulls.setdefault(second, ([], []))
        for file in filter(None, files):
            status, path = file.split("\t", 1)
            if ENGINE.match(path):
                engine.append(path)
            elif status == "A" and re.fullmatch(r"changes/[^/]+\.md", path) and path != "changes/README.md":
                notes.append(path)
    return [note for notes, engine in pulls.values() if engine for note in notes]


def changes(root, version):
    tags = [t for t in git(root, "tag", "--merged", "HEAD", "--list", "v2-*").split() if RELEASE.fullmatch(t)]
    tags.sort(key=lambda t: [int(n) for n in RELEASE.fullmatch(t).groups()])
    ends = [(tag, tag) for tag in tags if tag != version] + [(version, "HEAD")]
    versions = []
    for (_, since), (name, until) in zip(ends, ends[1:]):
        paths = (Path(root, note) for note in landed(root, since, until))
        # A note removed since then has no say any more.
        text = [line for path in paths if path.is_file() for line in lines(path.read_text(encoding="utf-8", errors="replace"))]
        versions.append({"version": name, "changes": text})
    return {"versions": versions[::-1]}


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    root = Path(__file__).resolve().parents[2]
    found = changes(root, sys.argv[1])
    Path(sys.argv[2]).write_text(json.dumps(found, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
    for entry in found["versions"][:1]:
        print(f"{entry['version']}: {len(entry['changes'])} changes")
