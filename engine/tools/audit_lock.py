#!/usr/bin/env python3
"""Fails for a RustSec advisory that a change adds to engine/Cargo.lock, and names the ones main already has.

    python3 engine/tools/audit_lock.py [--base <commit>]

A new advisory for a crate main already uses is main's to fix: ourostack/.github's hourly cargo advisories job opens
that pull request. Failing every open pull request and queue build for it stopped all merges (#4937). Without a base
every advisory fails. engine/.cargo/audit.toml lists the ones to ignore, and the base is judged by its own copy: a
change that stops ignoring an advisory has to fix it.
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


def split(head, base):
    """The advisories in `head` that the change brought, and those the base has, each with its versions.

    A vulnerable version that takes another's place brings nothing, so an update that fixes only some can land.
    """
    new, known = {}, {}
    for name, entry in head.items():
        before = base[name]["versions"] if name in base else set()
        more, gone = entry["versions"] - before, before - entry["versions"]
        brought = more if len(more) > len(gone) else set()
        for found, versions in ((new, brought), (known, entry["versions"] - brought)):
            if versions:
                found[name] = {**entry, "versions": versions}
    return new, known


def describe(advisories):
    return "\n".join(
        f"- {entry['crate']} {' and '.join(sorted(entry['versions']))}: {entry['title']} "
        f"(https://rustsec.org/advisories/{name})"
        for name, entry in sorted(advisories.items())
    )


def audit(engine, scratch, fetched=None):
    """cargo-audit's report on a folder's Cargo.lock by its .cargo/audit.toml, and the advisory database it used.

    Given a database, it fetches nothing.

    cargo-audit has no limit on a whole fetch, so one that hangs is tried again.
    """
    options = ["--no-fetch", "--no-yanked"] if fetched else []
    for attempt in range(1, TRIES + 1):
        # Each try gets its own database: one cut off partway can leave a lock behind.
        database = fetched or Path(tempfile.mkdtemp(dir=scratch)) / "db"
        command = ["cargo-audit", "audit", "--json", "--db", str(database), *options]
        try:
            ran = subprocess.run(command, cwd=engine, capture_output=True, text=True, timeout=AUDIT_SECONDS)
            said, output = ran.stderr, ran.stdout
        except subprocess.TimeoutExpired:
            said, output = f"It was stopped after {AUDIT_SECONDS} seconds.", ""
        try:
            report = json.loads(output)
        except json.JSONDecodeError:
            print(f"::warning::Audit try {attempt} gave no report.\n{said.strip()}", flush=True)
        else:
            # It reads crates.io for yanked crates, and only says here when it can't.
            for line in said.splitlines():
                if "warning" in line or "error" in line:
                    print(f"::warning::{line.strip()}")
            return report, database
        # Past the database, only crates.io can hold it up, and yanked crates are just warnings.
        if (database / "crates").is_dir() and not options:
            options = ["--no-yanked"]
            print("::warning::crates.io is slow, so this audit skips the check for yanked crates.", flush=True)
    print(f"::error::The audit couldn't fetch what it needs in {TRIES} tries. Run this job again.")
    sys.exit(1)


def file_at(commit, path):
    """What GitHub answers for a file at a commit: its text, or None when the commit has no such file."""
    address = f"repos/{REPOSITORY}/contents/{path}?ref={commit}"
    command = ["gh", "api", address, "-H", "Accept: application/vnd.github.raw"]
    said = ""
    for _ in range(TRIES):
        try:
            ran = subprocess.run(command, capture_output=True, text=True, timeout=AUDIT_SECONDS)
        except subprocess.TimeoutExpired:
            said = f"It was stopped after {AUDIT_SECONDS} seconds."
            continue
        if ran.returncode == 0:
            return ran.stdout
        said = ran.stderr
        if "HTTP 404" in said:
            return None
    raise OSError(said.strip())


def engine_at(commit, scratch):
    """A folder with the lockfile and ignore list of a commit, or None when GitHub doesn't give them."""
    try:
        lock, ignored = (file_at(commit, f"engine/{name}") for name in ("Cargo.lock", ".cargo/audit.toml"))
    except OSError as error:
        lock, said = None, str(error)
    else:
        said = f"{commit} has no engine/Cargo.lock."
    if lock is None:
        print(f"::warning::Couldn't read the base's lockfile, so every advisory counts.\n{said}")
        return None
    engine = Path(scratch) / "base"
    (engine / ".cargo").mkdir(parents=True)
    (engine / "Cargo.lock").write_text(lock)
    (engine / ".cargo" / "audit.toml").write_text(ignored or "")
    return engine


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--base", default="", help="the commit this change is on top of")
    commit = parser.parse_args(argv).base
    with tempfile.TemporaryDirectory() as scratch:
        report, database = audit(ENGINE, scratch)
        head = vulnerable(report)
        base_engine = engine_at(commit, scratch) if head and commit else None
        base = vulnerable(audit(base_engine, scratch, database)[0]) if base_engine else {}
    for kind, items in report["warnings"].items():
        for item in items:
            advisory = item.get("advisory")
            about = f": {advisory['title']} (https://rustsec.org/advisories/{advisory['id']})" if advisory else ""
            print(f"::warning::{item['package']['name']} {item['package']['version']} is {kind}{about}")
    new, known = split(head, base)
    if known:
        print(f"Already on the base branch, and fixed there by its own pull request:\n{describe(known)}")
    if new:
        what = "This change adds these RustSec advisories, or stops ignoring them."
        if not base_engine:
            what = "engine/Cargo.lock has RustSec advisories."
        print(f"::error::{what}\n{describe(new)}")
        return 1
    print(f"RustSec audit passed: {'this change adds no advisory' if known else 'no advisories'}.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
