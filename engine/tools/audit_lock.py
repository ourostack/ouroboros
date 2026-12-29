#!/usr/bin/env python3
"""Fails for a RustSec advisory that a change adds to engine/Cargo.lock, and names the ones main already has.

    python3 engine/tools/audit_lock.py [--base <commit>]

A new advisory for a crate main already uses is main's to fix: ourostack/.github's hourly cargo advisories job opens
that pull request. Failing every open pull request and queue build for it stopped all merges (#4937). Without a base
every advisory fails. engine/.cargo/audit.toml lists the ones to ignore.
"""

import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

ENGINE = Path(__file__).resolve().parents[1]
REPOSITORY = os.environ.get("GITHUB_REPOSITORY", "ourostack/ouroboros")
# 30 s: an agent 2026-12-28, #4484, six times the slowest of 11 usual runs (2 to 5 s); measured.
AUDIT_SECONDS = 30
TRIES = 3


def vulnerable(report):
    """Each advisory in a cargo-audit report: its crate and title, and the locked versions it covers."""
    found = {}
    for item in report["vulnerabilities"]["list"]:
        advisory = item["advisory"]
        entry = found.setdefault(
            advisory["id"],
            {"crate": item["package"]["name"], "title": advisory["title"], "versions": set()},
        )
        entry["versions"].add(item["package"]["version"])
    return found


def added(head, base):
    """The advisories in `head` that `base` doesn't have, or that cover a further version there.

    A vulnerable version that takes another's place adds nothing, so an update that fixes only some can land.
    """
    new = {}
    for name, entry in head.items():
        before = base[name]["versions"] if name in base else set()
        more, gone = entry["versions"] - before, before - entry["versions"]
        if not before or len(more) > len(gone):
            new[name] = entry
    return new


def describe(advisories):
    return "\n".join(
        f"- {entry['crate']} {' and '.join(sorted(entry['versions']))}: {entry['title']} "
        f"(https://rustsec.org/advisories/{name})"
        for name, entry in sorted(advisories.items())
    )


def audit(lock, scratch, fetched=None):
    """cargo-audit's report on a lockfile, and the advisory database it used. Given a database, it fetches nothing.

    cargo-audit has no limit on a whole fetch, so one that hangs is tried again.
    """
    options = ["--no-fetch", "--no-yanked"] if fetched else []
    for attempt in range(1, TRIES + 1):
        # Each try gets its own database: one cut off partway can leave a lock behind.
        database = fetched or Path(tempfile.mkdtemp(dir=scratch)) / "db"
        command = ["cargo-audit", "audit", "--json", "--file", str(lock), "--db", str(database), *options]
        try:
            ran = subprocess.run(command, cwd=ENGINE, capture_output=True, text=True, timeout=AUDIT_SECONDS)
            said, output = ran.stderr, ran.stdout
        except subprocess.TimeoutExpired:
            said, output = f"It was stopped after {AUDIT_SECONDS} seconds.", ""
        try:
            return json.loads(output), database
        except json.JSONDecodeError:
            print(f"::warning::Audit try {attempt} gave no report.\n{said.strip()}", flush=True)
        # Past the database, only crates.io can hold it up, and yanked crates are just warnings.
        if (database / "crates").is_dir() and not options:
            options = ["--no-yanked"]
            print("::warning::crates.io is slow, so this audit skips the check for yanked crates.", flush=True)
    print(f"::error::The audit couldn't fetch what it needs in {TRIES} tries. Run this job again.")
    sys.exit(1)


def lock_at(commit, scratch):
    """engine/Cargo.lock at a commit, or None when GitHub doesn't give it."""
    path = f"repos/{REPOSITORY}/contents/engine/Cargo.lock?ref={commit}"
    command = ["gh", "api", path, "-H", "Accept: application/vnd.github.raw"]
    said = ""
    for _ in range(TRIES):
        try:
            ran = subprocess.run(command, capture_output=True, text=True, timeout=AUDIT_SECONDS)
        except subprocess.TimeoutExpired:
            said = f"It was stopped after {AUDIT_SECONDS} seconds."
            continue
        if ran.returncode == 0:
            lock = Path(scratch) / "base.lock"
            lock.write_text(ran.stdout)
            return lock
        said = ran.stderr
    print(f"::warning::Couldn't read engine/Cargo.lock at {commit}, so every advisory counts.\n{said.strip()}")
    return None


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--base", default="", help="the commit this change is on top of")
    commit = parser.parse_args(argv).base
    with tempfile.TemporaryDirectory() as scratch:
        report, database = audit(ENGINE / "Cargo.lock", scratch)
        head = vulnerable(report)
        base_lock = lock_at(commit, scratch) if head and commit else None
        base = vulnerable(audit(base_lock, scratch, database)[0]) if base_lock else {}
    for item in report["warnings"].get("yanked", []):
        print(f"::warning::{item['package']['name']} {item['package']['version']} is yanked from crates.io.")
    new = added(head, base)
    known = {name: entry for name, entry in head.items() if name not in new}
    if known:
        print(f"Already on the base branch, and fixed there by its own pull request:\n{describe(known)}")
    if new:
        print(f"::error::{'This change adds' if base_lock else 'engine/Cargo.lock has'} crates with RustSec advisories.")
        print(describe(new))
        return 1
    print(f"RustSec audit passed: {'this change adds no advisory' if known else 'no advisories'}.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
