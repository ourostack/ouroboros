"""Build a trial packet for the wording example, never a production prompt."""

import json
from pathlib import Path
import sys

from test_words import CASES, WORDS, labelled_lines


def variant(arm, before, combined):
    lines = list(labelled_lines(before if arm == "before" else combined, {c["id"] for c in CASES}))
    if arm.startswith("remove:"):
        number = int(arm.removeprefix("remove:"))
        if not 2 <= number <= len(lines) + 1:
            raise ValueError("select one labelled source line of wake.inc")
        del lines[number - 2]
    elif arm not in ("before", "combined"):
        raise ValueError("choose before, combined or remove:<source line>")
    return "".join(text for _, text in lines)


def prepare(arm, selected, before, combined):
    cases = {row["id"]: row for row in CASES if "issue" in row}
    numbers = {case["issue"] for case in cases.values()}
    wanted = sorted(numbers) if selected == "all" else list(map(int, selected.split(",")))
    if not set(wanted) <= numbers or len(wanted) != len(set(wanted)):
        raise ValueError("choose distinct numbered cases or all")
    scenes = []
    for scene in json.loads(Path(__file__).with_name("word_scenes.json").read_text(encoding="utf-8")):
        case = cases[scene["case"]]
        if case["issue"] in wanted:
            scenes.append(dict(scene, number=case["issue"], setting=case["where"], rubric=case["pass"]))
    if {s["number"] for s in scenes} != set(wanted):
        raise ValueError("a selected case has no scene")
    return {"wake": variant(arm, before, combined), "scenes": scenes}


if __name__ == "__main__":
    arm, selected, baseline = sys.argv[1:]
    before = Path(baseline).read_text(encoding="utf-8")
    current = (WORDS / "wake.inc").read_text(encoding="utf-8")
    print(json.dumps(prepare(arm, selected, before, current)))
