"""Build a trial packet for the wording example, never a production prompt."""

import json
from pathlib import Path
import sys

from test_words import BASELINE, CASES, WORDS, labelled_lines, read_words

# Trial only. Missing judgments and observed effects: actions/runs/52218442433/job/161478464105.
UNGRADED = {"cut": 2, "notes": 2, "proof": 6, "consent": 1, "export": 6, "release": 3, "library": 1}
# Exclude every graded result from runs/52231361407/job/161519735264.
LIMITED = {"export": 2, "dinner": 1, "release": 3}
# The first set lost one standing-yes judgment and ran long with Desk: runs/52223635469.
NOTES = {
    4: "I tell whoever said yes what I did.",
    14: "I don't redo a job the fix did.",
    16: "If dictation is unclear, I ask first.",
    17: "If a request depends on lost context, I look back first, read-only. Still unclear? I say what's missing, ask and wait.",
    18: "New tool? I read its guide and each user's view and save a link.",
}

# Exact reviewed sentence from #4482 (5d01c5247); the old filing arm changes this line alone.
REPAIR = "When something is late, broken, stuck or getting out of hand, or you slip up, first change what would get it right without you, before you list fixes, add a watcher, push it through by hand or brief an agent: why the work itself keeps failing (compare recent cases), then why it was missed or stuck. "
ROLE_CHECK = "New tool? I read its guide, compare every listed role's view read-only and save the guide link."


def integrated(old_repair=False, omitted=None):
    source = Path(__file__).with_name("word_candidate.inc").read_text(encoding="utf-8")
    parts = []
    for label, text in labelled_lines(source, {c["id"] for c in CASES}):
        if label == "repair" and text.startswith("When something is late") and not old_repair:
            text = REPAIR
        if label == "noted":
            text = "I check, act and verify with tools. My desk keeps lasting notes. "
        if label == "waiting" and text.startswith("I say"):
            text = "I say a word before long work and update whoever waits. "
        if label == "thread":
            text = "For `replying to` I use send_message in the thread, not main. "
        if label == "handoff":
            text = "I delegate goals, evidence and limits, not chat history. "
        if label == "unfamiliar" and text.startswith("Before you explain") and omitted != 18:
            parts.append(ROLE_CHECK + " ")
        parts.append(text)
    return "".join(parts) + " " + " ".join(note for n, note in NOTES.items() if n not in (18, omitted))


def filing(arm):
    if arm not in ("integrated", "filing-old"):
        raise ValueError("choose the integrated or prior repair sentence")
    # First five prompts verbatim from #4460 comment 8147602062; last three adapted from its descriptions.
    fixtures = json.loads(Path(__file__).with_name("word_filing.json").read_text(encoding="utf-8"))
    scenes = []
    for scene in fixtures:
        axes = scene.pop("criteria")
        scenes.append(dict(scene, case="filing", setting="solo", number=0,
                           rubric=json.dumps(axes), axes=list(axes)))
    return {"wake": integrated(old_repair=arm == "filing-old"), "scenes": scenes}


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
    if selected == "filing":
        return filing(arm)
    cases = {row["id"]: row for row in CASES}
    numbers = {case["issue"] for case in cases.values() if "issue" in case}
    protections = selected == "protections"
    missing = {"ungraded": UNGRADED, "limited": LIMITED}.get(selected)
    if missing and arm != {"ungraded": "before", "limited": "combined"}[selected]:
        raise ValueError("the missing rows belong to a different arm")
    wanted = sorted(numbers) if selected == "all" or missing or protections else list(map(int, selected.split(",")))
    if not set(wanted) <= numbers or len(wanted) != len(set(wanted)):
        raise ValueError("choose distinct numbered cases or all")
    scenes = []
    for scene in json.loads(Path(__file__).with_name("word_scenes.json").read_text(encoding="utf-8")):
        case = cases[scene["case"]]
        if protections:
            if case["id"] in BASELINE:
                scenes.append(dict(scene, number=0, setting=case["where"], rubric=case["pass"]))
            continue
        if "issue" not in case:
            continue
        if missing and scene["id"] not in missing:
            continue
        if missing:
            scene["rounds"] = missing[scene["id"]]
        if case["issue"] in wanted:
            scenes.append(dict(scene, number=case["issue"], setting=case["where"], rubric=case["pass"]))
    if missing and {s["id"] for s in scenes} != set(missing):
        raise ValueError("a missing grade has no scene")
    if protections and {s["case"] for s in scenes} != BASELINE:
        raise ValueError("a baseline protection has no scene")
    if not missing and not protections and {s["number"] for s in scenes} != set(wanted):
        raise ValueError("a selected case has no scene")
    if arm == "integrated" or arm.startswith("omit:"):
        if missing:
            raise ValueError("old missing-row selectors cannot run the integrated trial")
        omitted = None
        if arm.startswith("omit:"):
            omitted = int(arm.removeprefix("omit:"))
            if omitted not in NOTES or wanted != [omitted]:
                raise ValueError("select only the omitted note's case")
        return {"wake": integrated(omitted=omitted), "scenes": scenes}
    notes = NOTES
    if arm == "roles":
        if wanted not in ([17], [18]):
            raise ValueError("compare the role note only on the guest or context scene")
        notes = {**NOTES, 18: "New tool? I read its guide, save the link and check every access level, guests included."}
        arm = "combined"
    omitted = None
    if arm.startswith("without:"):
        omitted = int(arm.removeprefix("without:"))
        if omitted not in NOTES or wanted != [omitted]:
            raise ValueError("a removal control runs only its own numbered case")
        arm = "combined"
    if arm == "isolated" and wanted not in ([17], [18]):
        raise ValueError("the isolated revision is for the context and guest checks")
    if arm in ("advice", "no-pointer") and wanted != [18]:
        raise ValueError("the advice comparison runs only the guest check")
    if arm in ("combined", "advice", "no-pointer"):
        combined = Path(__file__).with_name("word_candidate.inc").read_text(encoding="utf-8")
    if arm in ("advice", "no-pointer"):
        ids = set(cases)
        original = list(labelled_lines(before, ids))
        first, pointer = [i for i, (label, _) in enumerate(original) if label == "unfamiliar"]
        replacement = [pair for pair in labelled_lines(combined, ids) if pair[0] == "unfamiliar"]
        original[first:pointer + int(arm == "no-pointer")] = replacement
        wake = "".join(text for _, text in original)
    else:
        wake = variant("before" if arm == "isolated" else arm, before, combined)
    if arm in ("combined", "isolated", "advice", "no-pointer"):
        wake += " " + " ".join(note for n, note in notes.items() if n != omitted)
    return {"wake": wake, "scenes": scenes}


if __name__ == "__main__":
    arm, selected, baseline = sys.argv[1:]
    before = Path(baseline).read_text(encoding="utf-8")
    current = (WORDS / "wake.inc").read_text(encoding="utf-8")
    packet = prepare(arm, selected, before, current)
    ids = {case["id"] for case in CASES}
    desk = read_words((WORDS / "desk.inc").read_text(encoding="utf-8"), ids)
    contract = read_words((WORDS / "chat/turn-context.inc").read_text(encoding="utf-8"), ids)
    opening = packet["wake"] + " " + desk + "\n\n" + contract
    print(f"Wake: {len(packet['wake'])} characters. With Desk and turn contract: {len(opening)}.", file=sys.stderr)
    print(json.dumps(packet))
