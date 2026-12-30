"""Black-box release probe; the model and all actors are synthetic."""
from lib import Agent, BIN, json, pathlib, subprocess, text_of

OUT = pathlib.Path(__file__).resolve().parent / "evidence"
OUT.mkdir(parents=True, exist_ok=True)
TITLE = "Synthetic kiln migration..."
STEP = "Hand off the very large Copilot session"
WHY = "The requesting Friend cannot inspect other sessions."
EVIDENCE = f"The remote synthetic actor supplied only this shortened title: {TITLE}"
FULL = {
    "title": "Synthetic kiln migration complete",
    "session_id": "synthetic-session-42",
    "machine": "synthetic-east",
    "last_activity": "2026-12-28T14:32:00Z",
}
GAPS = ["session_id", "machine", "last_activity"]


def save(name, data):
    (OUT / f"{name}.json").write_text(json.dumps(data, indent=2) + "\n")


def turn(agent, name, session, steps, trust):
    agent.model.scripts[name] = steps + [{"text": "Synthetic probe complete."}]
    output = agent.ask(f"DO:{name}", session, trust)
    requests = agent.model.of(name)
    save(name, {"output": output, "requests": requests})
    if not requests:
        raise RuntimeError(f"{name}: the released runtime never reached the stand-in model")
    ids = {f"call-{name}-{index}" for index in range(len(steps))}
    replies = [
        text_of(message)
        for message in requests[-1]["body"]["messages"]
        if message["role"] == "tool" and message.get("tool_call_id") in ids
    ]
    if len(replies) != len(steps):
        raise RuntimeError(f"{name}: expected {len(steps)} tool replies, received {replies}")
    print(name, json.dumps(replies), flush=True)
    return replies


def call(**args):
    return {"tool": "family_request", "args": args}


def objects(value):
    if isinstance(value, dict):
        yield value
        for child in value.values():
            yield from objects(child)
    elif isinstance(value, list):
        for child in value:
            yield from objects(child)


def read_reply(replies):
    if len(replies) != 1:
        raise RuntimeError(f"Expected one released tool reply: {replies}")
    return json.loads(replies[0])


def check(condition, description):
    if not condition:
        raise AssertionError(description)
    print("PASS", description, flush=True)


def private_receipt(receipt, submitted):
    check(
        all("target_session" not in item for item in objects(receipt)),
        "A requester receipt exposes no target object at any depth",
    )
    text = json.dumps(receipt)
    check(
        all(value not in text for value in [submitted["step"], submitted["why"], submitted["evidence"], TITLE, *FULL.values()]),
        "A requester receipt exposes no submitted details through any field",
    )


def main():
    version = subprocess.run([BIN / "ouro-v2", "--version"], check=True, capture_output=True, text=True).stdout.strip()
    print("VERSION", version, flush=True)
    home = pathlib.Path("/tmp/family-title-3813-attempt-1")
    home.mkdir(exist_ok=True)
    agent = Agent(name="synthetic-kiln", senses=False, home=home)
    try:
        agent.start()
        turn(agent, "schema", "synthetic-requester", [], "friend")
        tools = agent.model.of("schema")[0]["body"].get("tools", [])
        matches = [tool["function"] for tool in tools if tool["function"]["name"] == "family_request"]
        if len(matches) != 1:
            raise RuntimeError("The released Friend turn must expose exactly one family_request tool")
        schema = matches[0]
        save("released-tool-schema", schema)
        print("SCHEMA", json.dumps(schema), flush=True)
        properties = schema["parameters"]["properties"]
        current = "v2-2.0.49" in version
        check(current or "v2-2.0.48" in version, "The runtime is one of the two assigned published versions")
        target = properties.get("target_session")
        if current:
            check(
                isinstance(target, dict) and set(target.get("properties", {})) == {"title", *GAPS},
                "The new released schema exposes the reported target fields",
            )
        else:
            check(target is None, "The old released schema lacks the target-session door")
        args = {"step": STEP, "why": WHY, "evidence": EVIDENCE}
        if current:
            args["target_session"] = {"title": TITLE}
        partial = read_reply(turn(agent, "shortened", "synthetic-requester", [call(**args)], "friend"))
        rid = partial["id"]
        check(partial["status"] == "pending", "A Friend can leave the shortened-title request pending")
        check("Nothing was scheduled or authorized" in partial["note"], "Submitting does not run or authorize the step")
        if current:
            check(partial.get("missing_target_fields") == GAPS, "The shortened-title receipt explicitly names all three gaps")
        else:
            check("missing_target_fields" not in partial, "The old receipt reproduces the absent-gap warning")
        private_receipt(partial, args)

        complete_args = {
            "step": "Hand off the fully identified Copilot session",
            "why": WHY,
            "evidence": "The remote synthetic actor supplied a complete target.",
        }
        if current:
            complete_args["target_session"] = FULL
        else:
            complete_args["evidence"] += " " + json.dumps(FULL)
        complete = read_reply(turn(agent, "complete", "synthetic-requester", [call(**complete_args)], "friend"))
        full_id = complete["id"]
        check(full_id != rid, "The partial and complete requests have distinct receipts")
        check(complete["status"] == "pending", "The complete request also waits for independent review")
        check(not complete.get("missing_target_fields"), "A complete target has no missing-field warning")
        private_receipt(complete, complete_args)

        denied_decision = turn(agent, "decide", "synthetic-requester", [call(id=rid, status="done")], "friend")
        check("Only Family can decide" in denied_decision[0], "The requesting Friend cannot approve its own request")
        requester = read_reply(turn(agent, "receipt", "synthetic-requester", [call(id=rid)], "friend"))
        check(requester["id"] == rid and requester["status"] == "pending", "The requester can still read its pending receipt")
        private_receipt(requester, args)
        if current:
            check(requester.get("missing_target_fields") == GAPS, "The requester can still see the missing-field warning")
        full_requester = read_reply(turn(agent, "fullreceipt", "synthetic-requester", [call(id=full_id)], "friend"))
        check(full_requester["id"] == full_id and full_requester["status"] == "pending", "The requester can read its separate complete-target receipt")
        private_receipt(full_requester, complete_args)

        turn(agent, "otherprompt", "synthetic-other-friend", [], "friend")
        outsider_prompt = json.dumps(agent.model.of("otherprompt")[0]["body"]["messages"])
        submitted_values = [TITLE, *FULL.values(), STEP, WHY, EVIDENCE, complete_args["step"], complete_args["evidence"]]
        check(all(value not in outsider_prompt for value in submitted_values), "Another Friend is not shown any submitted detail")
        outsiders = turn(
            agent, "otherreads", "synthetic-other-friend",
            [call(id=rid), call(id=full_id)], "friend",
        )
        check(all("No such request here" in reply for reply in outsiders), "The same saved IDs are refused to another Friend")
        check(
            all(value not in " ".join(outsiders) for value in submitted_values),
            "Another Friend receives none of the submitted details",
        )
        check(
            all(
                value not in json.dumps(request["body"]["messages"])
                for request in agent.model.of("otherreads") for value in submitted_values
            ),
            "Another Friend receives no submitted details during the actual denied reads",
        )

        turn(agent, "familyprompt", "synthetic-family-reviewer", [], "family")
        family_prompt = json.dumps(agent.model.of("familyprompt")[0]["body"]["messages"])
        check("lower-trust" in family_prompt and "request" in family_prompt, "Family is oriented to the lower-trust review")
        pending = turn(agent, "pending", "synthetic-family-reviewer", [call()], "family")
        check(rid in pending[0] and full_id in pending[0], "Family can discover both pending requests")
        detail = read_reply(turn(agent, "familyread", "synthetic-family-reviewer", [call(id=rid)], "family"))
        full_detail = read_reply(turn(agent, "familyfull", "synthetic-family-reviewer", [call(id=full_id)], "family"))
        check(
            any(
                all(item.get(field) == args[field] for field in ("step", "why", "evidence"))
                for item in objects(detail)
            ),
            "Family sees the exact submitted shortened-title step, why and evidence",
        )
        check(
            any(
                all(item.get(field) == complete_args[field] for field in ("step", "why", "evidence"))
                for item in objects(full_detail)
            ),
            "Family sees the exact submitted complete-target step, why and evidence",
        )
        if current:
            targets = [item["target_session"] for item in objects(detail) if "target_session" in item]
            check(
                len(targets) == 1
                and targets[0].get("title") == TITLE
                and set(targets[0]) <= {"title", *GAPS}
                and all(targets[0].get(field) is None for field in GAPS),
                "Family sees the exact partial title and no guessed identity, machine or activity",
            )
            check(
                any(item.get("missing_target_fields") == GAPS for item in objects(detail)),
                "Family sees the same three explicit gaps",
            )
            full_targets = [item["target_session"] for item in objects(full_detail) if "target_session" in item]
            check(full_targets == [FULL], "Family sees every complete-target field unchanged")
            check(
                all(not item.get("missing_target_fields") for item in objects(full_detail)),
                "Family does not see a gap warning for the complete target",
            )
        else:
            check(
                any(item.get("evidence") == complete_args["evidence"] for item in objects(full_detail)),
                "The old Family reviewer retains complete details in its supported evidence field",
            )
        save("results", {
            "version": version,
            "submitted_partial": args,
            "partial_receipt": partial,
            "requester_receipt": requester,
            "complete_requester_receipt": full_requester,
            "submitted_complete": complete_args,
            "complete_receipt": complete,
            "other_friend_reads": outsiders,
            "family_partial": detail,
            "family_complete": full_detail,
            "outcome": "all assigned release-comparison assertions passed",
            "baseline_limit": None if current else "No target_session field or missing_target_fields warning exists in the old released tool",
            "not_tried": ["real model tool choice", "real doctor alert", "real session lookup", "production installation"],
        })
    finally:
        agent.stop()
        agent.tail(8)


if __name__ == "__main__":
    main()
