#!/usr/bin/env python3
"""Fails for a RustSec advisory that a change adds to engine/Cargo.lock, and names the ones main already has.

    python3 engine/tools/audit_lock.py [--base <commit or branch>]...

A new advisory for a crate main already uses is main's to fix: ourostack/.github's hourly cargo advisories job opens
that pull request. Failing every open pull request and queue build for it stopped all merges (#4937). Given more than
one base, it fails for an advisory that is new compared with any of them. The base main...<commit> is for a branch that
may be behind: it fails only for an advisory that neither main has now nor the commit where the branch left it had.
Without a base every advisory fails. engine/.cargo/audit.toml lists the ones to ignore, and the base is judged by its
own copy: a change that stops ignoring an advisory has to fix it.
"""

import argparse
import json
import os
from pathlib import Path
import re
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
    """The advisories in `head` in three parts, each with its versions: new ones, ones that only took the place of
    another vulnerable version, and ones the base has.

    The second kind passes, so an update that fixes only some can land.
    """
    new, swapped, known = {}, {}, {}
    for name, entry in head.items():
        before = base[name]["versions"] if name in base else set()
        more, gone = entry["versions"] - before, before - entry["versions"]
        for found, versions in (
            (new if len(more) > len(gone) else swapped, more),
            (known, entry["versions"] & before),
        ):
            if versions:
                found[name] = {**entry, "versions": versions}
    return new, swapped, known


def combine(head, parts, how):
    """Several `split`s of `head` as one. By set.union what is new in any of them is new, by set.intersection only what
    is new in all.
    """
    new, swapped, known = {}, {}, {}
    for name, entry in head.items():
        added, moved = (
            [part[kind][name]["versions"] if name in part[kind] else set() for part in parts] for kind in (0, 1)
        )
        lacking = how(*(one | other for one, other in zip(added, moved)))
        added = how(*added)
        for found, versions in ((new, added), (swapped, lacking - added), (known, entry["versions"] - lacking)):
            if versions:
                found[name] = {**entry, "versions": versions}
    return new, swapped, known


def describe(advisories):
    return "\n".join(
        f"- {entry['crate']} {' and '.join(sorted(entry['versions']))}: {entry['title']} "
        f"(https://rustsec.org/advisories/{name})"
        for name, entry in sorted(advisories.items())
    )


class Unfinished(Exception):
    """Why an audit gave no report."""


def cargo_audit(engine, *options):
    """What cargo-audit printed and what it said on stderr, for a folder's Cargo.lock by its .cargo/audit.toml.

    It has no limit on a whole fetch, so one that hangs is stopped here.
    """
    ran = subprocess.run(
        ["cargo-audit", "audit", *options], cwd=engine, capture_output=True, text=True, timeout=AUDIT_SECONDS
    )
    return ran.stdout, ran.stderr.strip()


def audit(engine, scratch, fetched=None):
    """cargo-audit's report on a folder, and the advisory database it used. Given a database, it fetches nothing."""
    for attempt in range(1, TRIES + 1):
        # Each try gets its own database: one cut off partway can leave a lock behind.
        database = fetched or Path(tempfile.mkdtemp(dir=scratch)) / "db"
        options = ["--json", "--no-yanked", "--db", str(database), *(["--no-fetch"] if fetched else [])]
        try:
            printed, said = cargo_audit(engine, *options)
        except subprocess.TimeoutExpired:
            said = f"It was stopped after {AUDIT_SECONDS} seconds."
        else:
            try:
                return json.loads(printed), database
            except json.JSONDecodeError:
                if "couldn't fetch advisory database" not in said:
                    raise Unfinished(f"cargo-audit couldn't check Cargo.lock by .cargo/audit.toml.\n{said}") from None
        print(f"::warning::Audit try {attempt} gave no report.\n{said}", flush=True)
    raise Unfinished(f"The audit didn't finish in {TRIES} tries. Run this job again.")


def warn_of_yanked(engine, database):
    """Names the yanked crates, and says so when that check didn't finish.

    Only cargo-audit's plain text tells whether it could read crates.io, so this is a run of its own.
    """
    try:
        printed, said = cargo_audit(engine, "--color", "never", "--db", str(database))
    except subprocess.TimeoutExpired:
        printed, said = "", f"It was stopped after {AUDIT_SECONDS} seconds."
    for crate, version in re.findall(r"^Crate: +(\S+)\nVersion: +(\S+)\nWarning: +yanked$", printed, re.MULTILINE):
        print(f"::warning::{crate} {version} is yanked")
    failed = [line for line in said.splitlines() if "couldn't" in line]
    if failed or "Scanning" not in said:
        why = "\n".join(failed) or said
        print(f"::warning::The check for yanked crates didn't finish, so some may go unnamed here.\n{why}")


def ask_github(address, *options):
    """What GitHub answers for an address in this repository, or None when it has no such thing."""
    command = ["gh", "api", f"repos/{REPOSITORY}/{address}", *options]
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


def where_they_parted(commits):
    """The commit where the two in `main...<commit>` parted."""
    found = ask_github(f"compare/{commits}?per_page=1", "--jq", ".merge_base_commit.sha")
    if not (found and found.strip()):
        raise OSError(f"GitHub doesn't say where {commits} parted.")
    return found.strip()


def file_at(commit, path):
    return ask_github(f"contents/{path}?ref={commit}", "-H", "Accept: application/vnd.github.raw")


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
    engine = Path(tempfile.mkdtemp(dir=scratch)) / "base"
    (engine / ".cargo").mkdir(parents=True)
    (engine / "Cargo.lock").write_text(lock)
    (engine / ".cargo" / "audit.toml").write_text(ignored or "")
    return engine


class Unread(Exception):
    """A base that gave no lockfile, or no audit. Why is printed already."""


def split_by(head, base, scratch, database):
    """`split` by a --base."""
    commits = [base]
    if "..." in base:
        try:
            commits = [base.split("...")[0], where_they_parted(base)]
        except OSError as error:
            print(f"::warning::Couldn't find where the branch left main, so every advisory counts.\n{error}")
            raise Unread from None
    parts = []
    for commit in commits:
        engine = engine_at(commit, scratch)
        if not engine:
            raise Unread
        try:
            parts.append(split(head, vulnerable(audit(engine, scratch, database)[0])))
        except Unfinished as why:
            print(f"::warning::Couldn't audit the base, so every advisory counts.\n{why}")
            raise Unread from None
    return combine(head, parts, set.intersection)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument(
        "--base", action="append", default=[], help="a commit, a branch or main...<commit>; an empty one is skipped"
    )
    bases = list(dict.fromkeys(filter(None, parser.parse_args(argv).base)))
    with tempfile.TemporaryDirectory() as scratch:
        try:
            report, database = audit(ENGINE, scratch)
        except Unfinished as why:
            print(f"::error::{why}")
            return 1
        head = vulnerable(report)
        try:
            parts = [split_by(head, base, scratch, database) for base in bases] if head else []
        except Unread:
            parts = []
        warn_of_yanked(ENGINE, database)
    for kind, items in report["warnings"].items():
        for item in items:
            advisory = item.get("advisory")
            about = f": {advisory['title']} (https://rustsec.org/advisories/{advisory['id']})" if advisory else ""
            print(f"::warning::{item['package']['name']} {item['package']['version']} is {kind}{about}")
    new, swapped, known = combine(head, parts, set.union) if parts else (head, {}, {})
    if known:
        print(f"Already on the base branch, and fixed there by its own pull request:\n{describe(known)}")
    if swapped:
        print(f"In place of another vulnerable version on the base branch, so let through:\n{describe(swapped)}")
    if new:
        compared = " and ".join(bases)
        what = f"Compared with {compared}, engine/Cargo.lock has these new RustSec advisories, or stops ignoring them."
        if not parts:
            what = "engine/Cargo.lock has RustSec advisories."
        print(f"::error::{what}\n{describe(new)}")
        return 1
    print(f"RustSec audit passed: {'no new advisory' if head else 'no advisories'}.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
