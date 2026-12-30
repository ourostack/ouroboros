"""Black-box release probe; the model and all actors are synthetic."""
from lib import Agent, BIN, json, pathlib, subprocess, text_of

OUT = pathlib.Path(__file__).resolve().parent / "evidence"
OUT.mkdir(parents=True, exist_ok=True)
TITLE = "Synthetic kiln migration..."
STEP = "Hand off the very large Copilot session"
WHY = "The requesting Friend cannot inspect other sessions."
EVIDENCE = f"The remote synthetic actor supplied only this shortened title: {TITLE}"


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
        target_fields = [
            name for name, field in properties.items()
            if isinstance(field, dict) and "title" in field.get("properties", {})
        ]
        if len(target_fields) > 1:
            raise RuntimeError("The released schema has multiple title-bearing targets")
        args = {"step": STEP, "why": WHY, "evidence": EVIDENCE}
        if target_fields:
            args[target_fields[0]] = {"title": TITLE}
        replies = turn(agent, "shortened", "synthetic-requester", [call(**args)], "friend")
        save("results", {"version": version, "submitted": args, "receipt": replies, "phase": "observed shortened-title submission"})
    finally:
        agent.stop()
        agent.tail(8)


if __name__ == "__main__":
    main()
