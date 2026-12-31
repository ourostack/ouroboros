"""Compare the six mixed turns from the #3714 replay offline, without calling a model."""

import argparse
import json
import re
from collections import Counter
from pathlib import Path


# The reporter's comparison in #3714 (December 2026): the same 40 attempts per
# case and build, including failed calls. This is the sample size, not a pass mark.
ATTEMPTS = 40
CASES = (
    "thread_then_plain", "plain_then_thread", "burst_thread_plain",
    "burst_plain_thread", "tg_thread_then_plain", "thread_then_thread",
)


def visible(events, streams):
    """Use run.py's delivery rules: a send silences subsequent plain text."""
    sent = False
    for index, (where, text) in enumerate(events):
        if where.startswith("tool:"):
            continue
        if where == "text":
            if not sent and (streams or all(w == "text" for w, _ in events[index + 1:])):
                yield "top", text
        else:
            sent = True
            yield where, text


def grade(case, events):
    if any(where == "ERROR" for where, _ in events):
        return "ERROR"
    want = case["want"]
    answers = {}
    for where, text in visible(events, case.get("sense") == "telegram"):
        topics = [i for i, (pattern, _) in enumerate(want) if re.search(pattern, text)]
        if not topics:
            return "extra"
        if len(topics) > 1:
            return "combined"
        topic = topics[0]
        if topic in answers:
            return "duplicated"
        answers[topic] = where
    if len(answers) != len(want):
        return "missing"
    if answers[0] in want[1][1] and answers[1] in want[0][1]:
        return "swapped"
    if any(answers[i] not in allowed for i, (_, allowed) in enumerate(want)):
        return "misplaced"
    return "ok"


def score(case, runs):
    if not isinstance(runs, list) or len(runs) != ATTEMPTS:
        raise ValueError(f"expected {ATTEMPTS} attempts from run.py")
    counts = Counter()
    for number, events in enumerate(runs, 1):
        if not isinstance(events, list) or not events or not all(
            isinstance(pair, list) and len(pair) == 2 and all(isinstance(s, str) for s in pair)
            for pair in events
        ):
            raise ValueError(f"attempt {number}: expected [destination, text] pairs from run.py")
        counts[grade(case, events)] += 1
    ok, errors = counts.pop("ok", 0), counts.pop("ERROR", 0)
    return {"ok": ok, "miss": sum(counts.values()), "errors": errors, "reasons": counts}


def check_case(name, case):
    want = case.get("want") if isinstance(case, dict) else None
    if not isinstance(want, list) or len(want) != 2:
        raise ValueError(f"cases: {name}: expected two topics from cases.py")
    sense = "telegram" if name.startswith("tg_") else "imessage"
    if case.get("sense", "imessage") != sense:
        raise ValueError(f"cases: {name}: expected {sense}")
    for item in want:
        if not isinstance(item, list) or len(item) != 2:
            raise ValueError(f"cases: {name}: expected [topic, destinations]")
        pattern, places = item
        if not isinstance(pattern, str) or not pattern:
            raise ValueError(f"cases: {name}: missing topic pattern")
        try:
            re.compile(pattern)
        except re.error as error:
            raise ValueError(f"cases: {name}: invalid topic pattern: {error}") from error
        if not isinstance(places, list) or not places or not all(isinstance(p, str) and p for p in places):
            raise ValueError(f"cases: {name}: missing destinations")
        if places != ["top"] and ("top" in places or len(set(places)) != 2 or len(places) != 2):
            raise ValueError(f"cases: {name}: expected a reply ID and its quoted message ID")
    if set(want[0][1]).intersection(want[1][1]):
        raise ValueError(f"cases: {name}: expected distinct destinations")
    expected_threads = 2 if name == "thread_then_thread" else 1
    if sum(places != ["top"] for _, places in want) != expected_threads:
        raise ValueError(f"cases: {name}: wrong mix of main chat and thread destinations")


def compare(cases, before, main):
    report = {}
    for name in CASES:
        case = cases.get(name)
        check_case(name, case)
        report[name] = {}
        for label, results in (("before", before), ("main", main)):
            try:
                report[name][label] = score(case, results.get(name))
            except ValueError as error:
                raise ValueError(f"{label}: {name}: {error}") from error
    return report


def load(path):
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (json.JSONDecodeError, UnicodeDecodeError) as error:
        raise ValueError(f"{path}: {error}") from error
    if not isinstance(data, dict):
        raise ValueError(f"{path}: expected a JSON object keyed by case name")
    return data


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cases", type=Path, help="cases.json from the published cases.py")
    parser.add_argument("before", type=Path, help="run.py results before #3873")
    parser.add_argument("main", type=Path, help="run.py results on main after #3909")
    args = parser.parse_args()
    try:
        if args.before.samefile(args.main):
            raise ValueError("supply separate before and main replay results")
        report = compare(load(args.cases), load(args.before), load(args.main))
    except (OSError, ValueError) as error:
        parser.error(str(error))
    print(json.dumps(report, indent=2))
    return int(any(side["errors"] for row in report.values() for side in row.values()))


if __name__ == "__main__":
    raise SystemExit(main())
