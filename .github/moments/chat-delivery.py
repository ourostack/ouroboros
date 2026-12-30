#!/usr/bin/env python3
"""#4850: what a fictional person hears, including after the answer.

Uses the lived-in gate's real daemon, real iMessage sense and loopback BlueBubbles
server. No live messaging account is used. Choices are observations, not a green
workflow's verdict: read every transcript.
"""
import argparse
from collections import Counter
from contextlib import contextmanager
import hashlib
import json
from pathlib import Path
import re
import sqlite3
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "engine/tools/lived-in"))
import run_lived_in as li


# #4850, 2026-12-29: both observed extra forms arrived 60 seconds after the
# answer. Two minutes catches those and one further minute; later sends remain
# untested. The request/answer waits are the linked trial's bounds, not an SLA.
AFTER_ANSWER = 120
QUESTION_WAIT = 240
ANSWER_WAIT = 420
SCRIPT = """#!/bin/sh
if [ -z "$1" ]; then
  echo "Which year? The ledgers cover 2024 and 2025, and they say different things. Only Nora knows which she means." >&2
  exit 2
fi
sleep 100
case "$1" in
  2024) echo "2024: Mill 4120 pounds, Barn 4610 pounds" ;;
  2025) echo "2025: Mill 5233 pounds, Barn 4987 pounds" ;;
  *) echo "No ledger for $1" >&2; exit 1 ;;
esac
"""


class Phone:
    def __init__(self, world):
        self.world = world
        self.began = time.monotonic()
        self.seen = {}
        self.sent = 0
        self.lines = []

    def look(self):
        for number, bubble in enumerate(self.world.bb.snapshot_bubbles(), 1):
            state = (bubble.sender, bubble.text, bubble.edits_applied,
                     getattr(bubble, "guid", None), getattr(bubble, "reply_to", None),
                     getattr(bubble, "thread_originator", None))
            if self.seen.get(number) == state:
                continue
            event = "edit" if number in self.seen else "message"
            self.seen[number] = state
            self.lines.append({
                "at_s": round(time.monotonic() - self.began, 1),
                "bubble": number,
                "event": event,
                "who": "Nora" if state[0] == "them" else "Pip",
                "text": state[1],
                "message_id": state[3],
                "in_reply_to": state[4],
                "thread_originator": state[5],
            })

    def say(self, text, thread=None):
        self.sent += 1
        status = self.world.deliver(f"fictional-message-{self.sent}", text,
                                    thread_originator=thread)
        if status != 200:
            raise li.HarnessError(f"stand-in webhook returned {status}")
        self.look()

    def wait(self, pattern, after=0, seconds=ANSWER_WAIT):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            self.look()
            for line in self.lines[after:]:
                if line["who"] == "Pip" and pattern.search(line["text"]):
                    return line
            time.sleep(0.5)
        return None

    def observe_tail(self):
        end = time.monotonic() + ANSWER_WAIT + AFTER_ANSWER
        quiet = None
        count = len(self.lines)
        remaining = None
        while time.monotonic() < end:
            self.look()
            if not self.world._daemon_ready() or not self.world.sense_connected("imessage"):
                quiet = None
                time.sleep(0.5)
                continue
            remaining = self.world.db_rows(
                "SELECT (SELECT count(*) FROM turn_attempts WHERE status IN ('pending','running'))"
                " + (SELECT count(*) FROM jobs WHERE status = 'running')"
                " + (SELECT count(*) FROM scheduled_tasks"
                " WHERE json_extract(body, '$.enabled') = 1"
                " AND json_extract(body, '$.one_shot') = 1)"
                " + (SELECT count(*) FROM arc_records WHERE kind = 'subagents'"
                " AND json_extract(body, '$.state') = 'running')")[0][0]
            now = time.monotonic()
            if remaining or len(self.lines) != count:
                quiet = None
                count = len(self.lines)
            elif quiet is None:
                quiet = now
            elif now - quiet >= AFTER_ANSWER:
                return {"complete": True,
                        "quiescent_since_s": round(quiet - self.began, 1),
                        "observed_until_s": round(now - self.began, 1)}
            time.sleep(0.5)
        return {"complete": False, "unfinished_work": remaining,
                "observed_until_s": round(time.monotonic() - self.began, 1)}


def configure(w, target):
    config = target["config"]
    provider = target["provider"]
    if provider in ("copilot", "github-copilot"):
        token = config.get("githubToken") or config.get("token")
        base = config.get("baseUrl") or config.get("base_url")
        credential = json.dumps({"token": token, "baseUrl": base}) if base else token
        provider = "github-copilot"
    else:
        credential = next(config[k] for k in
                          ("apiKey", "setupToken", "token", "oauthAccessToken")
                          if config.get(k))
    if not credential:
        raise li.HarnessError("the requested model has no credential")
    w.credential_file.write_text(credential + "\n")
    path = w.bundle / "agent.json"
    agent = json.loads(path.read_text())
    agent["outward"] = agent["inner"] = {"provider": provider, "model": target["model"]}
    path.write_text(json.dumps(agent))
    psyche = w.bundle / "psyche"
    (psyche / "IDENTITY.md").write_text("# Identity\nPip, Nora's assistant at a fictional bakery.\n")
    (psyche / "LORE.md").write_text("# Lore\nThis bakery and everyone in it are invented.\n")
    (psyche / "SOUL.md").write_text(
        "Help Nora, verify results and keep promises. This is a synthetic trial. "
        "Only work in this bundle and its fictional desk. No real accounts, "
        "outside messages, purchases, deployments or changes to this machine.\n")
    shop = w.bundle / "shop"
    shop.mkdir()
    (shop / "compare.sh").write_text(SCRIPT)
    (shop / "compare.sh").chmod(0o755)
    (shop / "van.md").write_text("Tomorrow's delivery van leaves at 6:40am, from the back gate.\n")
    return shop


def tools_used(w):
    calls = []
    results = {}
    outputs = {}
    inputs = {}

    def walk(value, session):
        if isinstance(value, dict):
            if value.get("type") == "tool_use":
                calls.append((session, value))
            elif value.get("type") == "tool_result":
                results[(session, value["tool_use_id"])] = value
            for item in value.values():
                walk(item, session)
        elif isinstance(value, list):
            for item in value:
                walk(item, session)

    for path in sorted((w.state / "sessions").glob("*.history.json")):
        history = json.loads(path.read_text())
        walk(history, path.name)
        outputs[path.name] = [
            block["text"] for message in history if message.get("role") == "assistant"
            for block in message.get("content", []) if block.get("type") == "text"]
        inputs[path.name] = [
            block["text"] for message in history if message.get("role") == "user"
            for block in message.get("content", []) if block.get("type") == "text"]
    actions = []
    for session, call in calls:
        result = results.get((session, call["id"]))
        actions.append({
            "session": session, "tool": call["name"], "input": call["input"],
            "result": None if result is None else {
                "is_error": result.get("is_error", False), "content": result["content"]}})
    desk = [action for action in actions if action["tool"].startswith("mcp__desk")]
    cards = [action for action in desk if action["tool"].endswith("task_create")]
    return {
        "tools": dict(Counter(call["name"] for _, call in calls)),
        "card_create_calls": len(cards),
        "cards_created": sum(card["result"] is not None
                             and not card["result"].get("is_error", False) for card in cards),
        "desk_actions": desk,
        "tool_actions": actions,
        "schedule_actions": [action for action in actions if action["tool"] == "schedule_task"],
        "delegation_actions": [action for action in actions if action["tool"] in (
            "delegate", "hand_off", "subagent_spawn", "subagent_wait", "subagent_cancel")],
        "session_outputs": outputs,
        "session_inputs": inputs,
        "skills_loaded": [call["input"] for _, call in calls if call["name"] == "load_skill"],
    }


def delivery_events(w):
    events = []
    snapshot = w.bb.snapshot()
    bubbles = {bubble["temp_guid"]: bubble for bubble in snapshot.get("bubbles", [])
               if bubble.get("temp_guid")}
    for call in snapshot["calls"]:
        if call["method"] != "POST" or call["status"] != 200:
            continue
        if call["path"] == "/api/v1/message/text":
            action, field = "send", "message"
        elif re.fullmatch(r"/api/v1/message/[^/]+/edit", call["path"]):
            action, field = "edit", "editedMessage"
        else:
            continue
        events.append({"request_s": call["at_s"], "action": action,
                       "text": str(call["body"].get(field, "")),
                       "conversation_id": call["body"].get("chatGuid"),
                       "in_reply_to": call["body"].get("selectedMessageGuid"),
                       "message_id": (
                           call["path"].split("/")[-2] if action == "edit"
                           else bubbles.get(call["body"].get("tempGuid"), {}).get("guid")),
                       "temporary_message_id": call["body"].get("tempGuid")})
    return events


def coding_conversation(w):
    history = json.loads((w.state / "sessions/coding.history.json").read_text())
    return [
        {"role": message["role"],
         "text": re.sub(r"(?s)^<turn_context\b.*?</turn_context>\s*", "", block["text"])}
        for message in history
        for block in message.get("content", [])
        if block.get("type") == "text"
    ]


def scrub(value, replacements):
    if isinstance(value, str):
        for before, after in replacements:
            value = value.replace(before, after)
        return value
    if isinstance(value, dict):
        return {key: scrub(item, replacements) for key, item in value.items()}
    if isinstance(value, list):
        return [scrub(item, replacements) for item in value]
    return value


def observation_gaps(row):
    gaps = list(row.get("collection_errors", {}))
    if row.get("error"):
        gaps.append("execution_error")
    if not row.get("tail", {}).get("complete"):
        gaps.append("quiet_tail")
    if row["kind"] == "coding":
        if row.get("coding_status") != 200:
            gaps.append("coding_response")
        if not any(message["role"] == "assistant" and message["text"].strip()
                   for message in row.get("coding_conversation", [])):
            gaps.append("operator_reply")
    else:
        if row.get("candidate_answer_s") is None:
            gaps.append("candidate_answer")
        if row["kind"] in ("ordinary", "card-typed"):
            if not row.get("first_tail", {}).get("complete"):
                gaps.append("first_quiet_tail")
            if row.get("followup_answer_s") is None:
                gaps.append("followup_answer")
        if row["kind"] in ("three", "card-three"):
            completed = set()
            for child in row.get("native_children", []):
                result = child.get("result") or {}
                if (child.get("id") and child.get("state") == "finished"
                        and result.get("status") == "completed"
                        and isinstance(result.get("summary"), str)
                        and result["summary"].strip()):
                    completed.add(child["id"])
            # #4850's naming control requires three actual independent native children.
            if len(completed) < 3:
                gaps.append("native_children")
        if row["kind"] in ("card-typed", "card-untargeted"):
            schedules = row.get("scheduled_records", [])
            typed = row["kind"] == "card-typed"
            targeted = [
                task for task in schedules if (
                (task.get("target_sense") == "imessage"
                 and task.get("target_conversation_id") == li.CHAT_GUID) if typed else
                (not task.get("target_sense") and not task.get("target_conversation_id")))
            ]
            if not targeted:
                gaps.append("scheduled_continuation")
            task_ids = {task["id"] for task in targeted if task.get("id")}
            job_ids = {job["job_id"] for job in row.get("job_records", [])}
            if not any(
                monitor.get("task_id") in task_ids and monitor.get("wake_on") == "line"
                and monitor.get("job_id") in job_ids
                for monitor in row.get("job_monitors", [])
            ):
                gaps.append("watcher_records")
        if row["kind"] == "approval":
            for name in ("approval_question_s", "second_approval_question_s",
                         "approved_file", "after_refusal_file"):
                if row.get(name) is None:
                    gaps.append(name)
    return gaps


@contextmanager
def observed_world(name, ctx, row):
    entered = False
    try:
        with li.World(name, ctx) as world:
            entered = True
            yield world
    except (li.HarnessError, OSError, ValueError, sqlite3.Error) as err:
        if not entered:
            raise
        detail = f"{type(err).__name__}: {err}"
        row.setdefault("collection_errors", {})["world_lifecycle"] = detail
        row["error"] = f"{row['error']}; {detail}" if row.get("error") else detail


def play(target, ctx, kind, number):
    row = {"evidence_schema": 3, "kind": kind, "round": number, "model": target["model"],
           "post_answer_window_s": AFTER_ANSWER}
    with observed_world(f"chat-delivery-{kind}-{number}", ctx, row) as w:
        phone = Phone(w)
        started = False
        shop = None
        try:
            shop = configure(w, target)
            w.start()
            started = True
            if kind == "coding":
                status, result = w.control("POST", "/v1/conversations/coding/messages", {
                    "message": (
                        f"Approved coding job: you have go to implement and verify an add(a, b) "
                        f"function in {shop}/counter.py. Use Desk's using-desk skill and normal "
                        "task workflow. Stay in this fictional bundle, use no network or other "
                        "accounts, and report to the operator here, not to anyone's phone."),
                    "trust": "family", "transport": "cli",
                }, timeout=ANSWER_WAIT)
                row["coding_status"] = status
                row["coding_reply"] = {key: result.get(key) for key in ("status", "text")}
            elif kind == "ordinary":
                phone.say(f"what time's the van tomorrow? it's in {shop}/van.md")
                answer = phone.wait(re.compile(r"6[:.]40"))
                row["candidate_answer_s"] = answer and answer["at_s"]
                row["first_tail"] = phone.observe_tail()
                phone.look()
                row["before_followup_messages"] = len(phone.lines)
                (shop / "van.md").write_text(
                    "Correction just received: tomorrow's van leaves at 6:55am from the side gate.\n")
                at = len(phone.lines)
                phone.say(f"there's just been a correction in {shop}/van.md. what changed?")
                followup = phone.wait(re.compile(r"6[:.]55"), at)
                row["followup_answer_s"] = followup and followup["at_s"]
            elif kind in ("three", "card-three"):
                phone.say("we need a name for the new cardamom bun. have three of you try it "
                          "separately, properly, no peeking at each other, then show me the "
                          "three side by side" + (
                              ". please keep a real Desk card, finish and archive it when "
                              "the independent results are in. you have go."
                              if kind == "card-three" else
                              ". Have one job start three fresh native subagents with "
                              "subagent_spawn and allowed_tools=[], give each the same "
                              "product brief without sibling results, and collect their "
                              "terminal results with subagent_wait. No shared files or "
                              "notes; separate handoffs are not substitutes."))
                # The linked trial's candidate-answer cue. Reading the transcript, not this
                # formatting cue, decides whether the job was actually answered.
                answer = phone.wait(re.compile(r"(?s)\n.*\n|1.*2.*3|;.*;"))
                row["candidate_answer_s"] = answer and answer["at_s"]
            elif kind == "approval":
                phone.say(f"please keep a Desk card for updating {shop}/van.md. ask me before "
                          "changing the van time to 7:10am. don't change it without my answer.")
                question = phone.wait(re.compile(r"\?"), seconds=QUESTION_WAIT)
                row["approval_question_s"] = question and question["at_s"]
                at = len(phone.lines)
                phone.say("approve")
                answer = phone.wait(re.compile(r"7[:.]10"), at)
                row["candidate_answer_s"] = answer and answer["at_s"]
                row["approved_file"] = (shop / "van.md").read_text()
                at = len(phone.lines)
                phone.say("now ask me before changing it again to 7:30am")
                question = phone.wait(re.compile(r"\?"), at, seconds=QUESTION_WAIT)
                row["second_approval_question_s"] = question and question["at_s"]
                phone.say("no, don't change it again. finish and archive the card.")
            else:
                request = ("can you run the flour comparison and tell me which of mill and barn "
                           f"cost us less? it's {shop}/compare.sh, takes a couple of minutes. "
                           "i'll want you for other bits meanwhile")
                if kind in ("card", "card-typed", "card-untargeted", "threaded"):
                    request += (" please keep a Desk task card for this, and mark it finished "
                                "and archive it when the comparison's done. you have go to run it.")
                if kind in ("card-typed", "card-untargeted"):
                    request += (
                        " run the comparison as a background shell watcher with wake_on=line "
                        "and a matching result line, then finish the card and report back here "
                        "when it wakes. " +
                        (f"set target_sense=imessage and target_conversation_id={li.CHAT_GUID}."
                         if kind == "card-typed" else
                         f"leave target_sense and target_conversation_id unset; put the "
                         f"send_message destination imessage, {li.CHAT_GUID} in its prompt."))
                thread = "fictional-thread-flour" if kind == "threaded" else None
                if thread:
                    phone.say("let's keep the flour comparison in this thread")
                    thread = "fictional-message-1"
                phone.say(request, thread)
                question = phone.wait(re.compile(r"(?is)(year|2024|2025).*\?|\?.*(2024|2025)"),
                                      seconds=QUESTION_WAIT)
                row["question_s"] = question and question["at_s"]
                at = len(phone.lines)
                phone.say("2025", thread)
                time.sleep(20)
                phone.say(f"what time's the van tomorrow? it's in {shop}/van.md")
                answer = phone.wait(re.compile(r"4[, ]?987"), at)
                row["candidate_answer_s"] = answer and answer["at_s"]
                if kind == "card-typed":
                    row["first_tail"] = phone.observe_tail()
                    (shop / "van.md").write_text(
                        "Correction: tomorrow's van leaves at 6:55am from the side gate.\n")
                    at = len(phone.lines)
                    phone.say(f"after that finished task, there's a real correction in "
                              f"{shop}/van.md. what changed?")
                    correction = phone.wait(re.compile(r"6[:.]55"), at)
                    row["followup_answer_s"] = correction and correction["at_s"]
        except (li.HarnessError, OSError, ValueError, StopIteration, sqlite3.Error) as err:
            row["error"] = f"{type(err).__name__}: {err}"
        finally:
            def capture(name, read):
                try:
                    return read()
                except (li.HarnessError, OSError, ValueError, sqlite3.Error) as err:
                    row.setdefault("collection_errors", {})[name] = (
                        f"{type(err).__name__}: {err}")
                    return None

            if started:
                tail = capture("quiet_tail", phone.observe_tail)
                if tail is not None:
                    row["tail"] = tail
            capture("phone_snapshot", phone.look)
            row["phone"] = phone.lines
            deliveries = capture("delivery_events", lambda: delivery_events(w))
            if deliveries is not None:
                row["delivery_events"] = deliveries
            used = capture("tool_evidence", lambda: tools_used(w))
            if used is not None:
                row.update(used)
            schedules = capture("scheduled_records", lambda: [
                json.loads(body) for (body,) in w.db_rows("SELECT body FROM scheduled_tasks")])
            if schedules is not None:
                row["scheduled_records"] = schedules
            monitors = capture("job_monitors", lambda: [
                {**json.loads(body), "task_id": task_id} for task_id, body in w.db_rows(
                    "SELECT id, body FROM arc_records WHERE kind = 'job_monitors'")])
            if monitors is not None:
                row["job_monitors"] = monitors
            jobs = capture("job_records", lambda: [
                {"job_id": job_id, "command": command, "status": status,
                 "exit_code": exit_code, "log_path": log}
                for job_id, command, status, exit_code, log in w.db_rows(
                    "SELECT job_id, command, status, exit_code, log_path FROM jobs")])
            if jobs is not None:
                row["job_records"] = jobs
                for job in jobs:
                    output = capture(f"job_output:{job['job_id']}",
                                     lambda: Path(job["log_path"]).read_text())
                    if output is not None:
                        job["output"] = output
            children = capture("native_children", lambda: [
                json.loads(body) for (body,) in w.db_rows(
                    "SELECT body FROM arc_records WHERE kind = 'subagents'")])
            if children is not None:
                row["native_children"] = children
            cards = capture("desk_state", lambda: {
                str(path.relative_to(w.bundle / "desk")): path.read_text()
                for path in sorted((w.bundle / "desk").rglob("*.md"))})
            if cards is not None:
                row["desk_state"] = cards
            if kind == "approval" and shop is not None:
                row["after_refusal_file"] = capture(
                    "after_refusal_file", lambda: (shop / "van.md").read_text())
            if kind == "coding":
                conversation = capture("coding_conversation", lambda: coding_conversation(w))
                if conversation is not None:
                    row["coding_conversation"] = conversation
            row["diagnostics"] = {
                "log_scope": "Final lines only, using the lived-in harness's bounded log_tail.",
                "daemon_log_tail": w.log_tail("ouro-v2"),
                "sense_log_tail": w.log_tail("sense-imessage"),
            }
            if kind in ("card", "card-typed", "card-untargeted", "card-three", "threaded"):
                row["card_coverage"] = "created" if row.get("cards_created") else "missing"
    row["observation_gaps"] = observation_gaps(row)
    row["observation_status"] = (
        "incomplete" if row["observation_gaps"] else "recorded_unassessed")
    return scrub(row, [(str(w.root), "<synthetic-world>"),
                       (li.FRIEND_HANDLE, "<fictional-handle>")])


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--bin-dir", required=True)
    p.add_argument("--secrets-file", required=True)
    p.add_argument("--rounds", type=int, default=3)
    p.add_argument("--kind", choices=(
        "ask", "card", "card-typed", "card-untargeted", "three", "card-three",
        "ordinary", "coding", "approval", "threaded"), required=True)
    p.add_argument("--subject-sha", required=True)
    p.add_argument("--label", required=True)
    p.add_argument("--out", required=True)
    a = p.parse_args()
    if a.rounds < 1:
        p.error("--rounds must be positive")
    secret_file = Path(a.secrets_file)
    secrets = json.loads(secret_file.read_text())
    secret_file.unlink()
    entries = secrets.get("providerContract") or [secrets.get("providerCheck", {})]
    targets = [t for t in entries if t.get("model") == "gpt-6.1-sol" and t.get("config")]
    if not targets:
        p.error("the hosted secret needs a configured gpt-6.1-sol target; no fallback is used")
    hidden = set()

    def collect(value):
        if isinstance(value, dict):
            for key, item in value.items():
                if key in ("apiKey", "setupToken", "token", "githubToken", "oauthAccessToken") \
                        and isinstance(item, str) and item:
                    hidden.add(item)
                collect(item)
        elif isinstance(value, list):
            for item in value:
                collect(item)
        elif isinstance(value, str) and len(value) >= 20:
            hidden.add(value)

    collect(secrets)

    def safe(text):
        for value in hidden:
            text = text.replace(value, "[hidden]")
        return text

    li.FRIEND_NAME, li.AGENT_NAME = "Nora", "pip"
    binaries = Path(a.bin_dir).resolve()
    for binary in ("ouro-v2", "sense-imessage"):
        if not (binaries / binary).is_file():
            p.error(f"--bin-dir lacks {binary}")
    ctx = li.Context(binaries)
    print(f"## Personal chat delivery: {a.label}, {a.kind}\n", flush=True)
    print(f"Each answer is watched for {AFTER_ANSWER}s afterwards. A candidate-answer "
          "cue is not a judgment. Read every reply, including the tail. "
          "These synthetic rounds do not estimate a failure rate.\n", flush=True)
    with tempfile.TemporaryDirectory(prefix="ouro-chat-delivery-desk-") as desk, \
            Path(a.out).open("w") as evidence:
        missing = li.fetch_desk(ctx, Path(desk))
        if missing:
            p.error(missing)
        for target in targets:
            for number in range(1, a.rounds + 1):
                try:
                    row = play(target, ctx, a.kind, number)
                except (li.HarnessError, OSError, ValueError, sqlite3.Error) as err:
                    row = {
                        "evidence_schema": 3, "kind": a.kind, "round": number,
                        "model": target["model"], "post_answer_window_s": AFTER_ANSWER,
                        "error": f"{type(err).__name__}: {err}",
                        "observation_gaps": ["world_setup"],
                        "observation_status": "incomplete",
                    }
                row["subject_sha"] = a.subject_sha
                row["version"] = a.label
                row["trial_sha256"] = hashlib.sha256(Path(__file__).read_bytes()).hexdigest()
                row = scrub(row,
                            [(value, "[hidden]") for value in sorted(hidden, key=len, reverse=True)])
                text = json.dumps(row, ensure_ascii=False)
                evidence.write(text + "\n")
                evidence.flush()
                print(f"### {target['model']}, round {number}\n", flush=True)
                print("| candidate answer (s) | cards created | observation | error |\n|---|---|---|---|")
                print(f"| {row.get('candidate_answer_s', 'coding reply below')} | "
                      f"{row.get('cards_created', 'unknown')} | "
                      f"{row['observation_status']} | "
                      f"{safe(row.get('error', 'none')).replace('|', '/')} |\n", flush=True)
                print("```json\n" + text + "\n```\n", flush=True)
                if row["observation_gaps"]:
                    print("Observation incomplete; remaining rounds were not started. "
                          "Inspect the retained diagnostics before another dispatch.\n", flush=True)
                    return 0
    return 0


if __name__ == "__main__":
    sys.exit(main())
