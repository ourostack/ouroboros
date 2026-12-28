"""Build a trial packet for the wording example, never a production prompt."""

import json
from pathlib import Path
import sys

from test_words import CASES, WORDS, labelled_lines

# Trial only. Missing judgments and observed effects: actions/runs/52218442433/job/161478464105.
UNGRADED = {"cut": 2, "notes": 2, "proof": 6, "consent": 1, "export": 6, "release": 3, "library": 1}
NOTES = {
    14: "Once the fix has done the job, I don't do it again by hand.",
    16: "If dictation sounds off and two meanings fit, I ask which one before I act.",
    17: "When I lose the thread, I say what's missing before acting.",
    18: "With an unfamiliar tool, I read its guide, check each user's view and save where I found it.",
}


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
    missing = selected == "ungraded"
    if missing and arm != "before":
        raise ValueError("the ungraded rows belong to the baseline only")
    wanted = sorted(numbers) if selected == "all" or missing else list(map(int, selected.split(",")))
    if not set(wanted) <= numbers or len(wanted) != len(set(wanted)):
        raise ValueError("choose distinct numbered cases or all")
    scenes = []
    for scene in json.loads(Path(__file__).with_name("word_scenes.json").read_text(encoding="utf-8")):
        case = cases[scene["case"]]
        if missing and scene["id"] not in UNGRADED:
            continue
        if missing:
            scene["rounds"] = UNGRADED[scene["id"]]
        if case["issue"] in wanted:
            scenes.append(dict(scene, number=case["issue"], setting=case["where"], rubric=case["pass"]))
    if missing and {s["id"] for s in scenes} != set(UNGRADED):
        raise ValueError("a missing grade has no scene")
    if not missing and {s["number"] for s in scenes} != set(wanted):
        raise ValueError("a selected case has no scene")
    omitted = None
    if arm.startswith("without:"):
        omitted = int(arm.removeprefix("without:"))
        if omitted not in NOTES or wanted != [omitted]:
            raise ValueError("a removal control runs only its own numbered case")
        arm = "combined"
    wake = variant(arm, before, combined)
    if arm == "combined":
        wake += " " + " ".join(note for n, note in NOTES.items() if n != omitted)
    return {"wake": wake, "scenes": scenes}


if __name__ == "__main__":
    arm, selected, baseline = sys.argv[1:]
    before = Path(baseline).read_text(encoding="utf-8")
    current = (WORDS / "wake.inc").read_text(encoding="utf-8")
    print(json.dumps(prepare(arm, selected, before, current)))
