#!/usr/bin/env python3
"""Leave in engine/target only what the next CI run can use, before the folder is saved as a cache.

The repository's caches share 10 GB, and on Windows this folder alone had grown to 5 GB. Two things filled it:

- What our own crates compiled to, most of it test programs. A new checkout compiles them again anyway.
- Dependencies that Cargo.lock had replaced. A run that changes Cargo.lock starts from the cache before it, so the old
  ones were saved again with the new.

Cargo notes which units each unit was built from. So this keeps the units that this run built our crates from, and theirs,
and deletes the rest. A unit deleted by mistake is compiled again, and nothing else breaks.
"""
import json
import re
import shutil
import sys
from pathlib import Path


def delete(path):
    """Windows won't delete a program that still runs. What stays only takes room."""
    if path.is_dir():
        shutil.rmtree(path, ignore_errors=True)
    else:
        try:
            path.unlink()
        except OSError as error:
            print(f"kept {path}: {error}")


def own_crates(lockfile):
    """A crate without a source is one of ours."""
    packages = lockfile.read_text(encoding="utf-8").split("[[package]]")[1:]
    return {re.search(r'^name = "(.+)"$', p, re.M)[1] for p in packages if not re.search(r"^source = ", p, re.M)}


def units(build):
    """Each unit's folder, build/<crate>/<hash>, when it was compiled, its own fingerprints and those of the units it was
    built from."""
    for folder in build.glob("*/*"):
        when, made, uses = 0, set(), set()
        for note in folder.glob("fingerprint/*.json"):
            when = max(when, note.stat().st_mtime)
            made.add(int.from_bytes(bytes.fromhex(note.with_suffix("").read_text().strip()), "little"))
            uses |= {dep[3] for dep in json.loads(note.read_text(encoding="utf-8"))["deps"]}
        yield folder, when, made, uses


def trim(target, ours, began):
    """`began` is when this run did: what an older one left of our crates doesn't count."""
    builds = [b for depth in ("*/build", "*/*/build") for b in target.glob(depth) if b.parent.name != "build"]
    found = [unit for build in builds for unit in units(build)]
    makers = {}
    for folder, _, made, uses in found:
        for fingerprint in made:
            makers.setdefault(fingerprint, []).append((folder, uses))

    used = set()
    ahead = [uses for folder, when, _, uses in found if folder.parent.name in ours and when >= began]
    if not ahead:
        sys.exit(f"{target} holds nothing this run built of our crates, so what they use can't be told from the rest.")
    while ahead:
        for fingerprint in ahead.pop():
            for folder, uses in makers.get(fingerprint, []):
                if folder not in used:
                    used.add(folder)
                    ahead.append(uses)

    for folder, *_ in found:
        if folder.parent.name in ours or folder not in used:
            delete(folder)
    for build in builds:
        for beside in build.parent.iterdir():
            # The finished programs, and the examples.
            if beside != build and not beside.name.startswith("."):
                delete(beside)


def size(folder):
    return sum(f.lstat().st_size for f in folder.rglob("*") if f.is_file()) // 1_000_000


if __name__ == "__main__":
    engine = Path(__file__).resolve().parents[1]
    before = size(engine / "target")
    # The run's checkout wrote this file just before it compiled anything.
    trim(engine / "target", own_crates(engine / "Cargo.lock"), Path(__file__).stat().st_mtime)
    print(f"engine/target: {before} MB, {size(engine / 'target')} MB after the trim")
