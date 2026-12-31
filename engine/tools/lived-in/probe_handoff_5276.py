"""Probe branch only: run the same synthetic jobs against both published installations."""
import json
from pathlib import Path
import subprocess
import sys
import threading
import time

from run_lived_in import (
    CHAT_GUID, Context, GRACE_SECONDS, Reply, World, chat_writes, evidence_line,
    imessage_turn_key, turn_context_block, wait_until, when_tool_returns,
    when_user_ends_with, when_user_says,
)

RELEASES = [
    ("v2-2.0.329", "88226860c9140b8c3bdf36766959dca3b8323094"),
    ("v2-2.0.378", "d85569f8a17beaafcb2756fac7d2499f9f7e9c89"),
]
REQUEST = "tram-request"
ASK = "Compare the two tram fares."
RESULT = "Tram A costs two euros less."
CHAT = {"sense": "imessage", "conversation_id": CHAT_GUID}
INLINE = {**CHAT, "in_reply_to": REQUEST}


def run_case(bin_dir, case):
    with World(case, Context(bin_dir)) as w:
        w.set_agent_setting("desk", False)
        w.set_agent_setting("autoUpdate", False)
        ready = threading.Event()
        handoff = Reply(tool_name="hand_off", tool_args={
            "job": ASK, "done_when": "Both fares are compared.", "words": ASK,
            "answer_to": INLINE,
        })
        w.model.add_rule("work", when_user_says("This job was handed to you"),
                         Reply(text=RESULT, hold=ready))
        # Copy the address from the actual wake, without substituting the expected route.
        send = Reply(tool_name="send_message")

        def news(request):
            if not when_user_says("A job you handed off is over")(request):
                return False
            line = request.final_text().split("plus `text`: ", 1)[1].splitlines()[0]
            send.tool_args = {**json.loads(line), "text": RESULT}
            return True

        w.model.add_rule("news", news, send)
        w.model.add_rule("started", when_tool_returns('"handed_off"'), Reply(text="On it."))
        told = Reply(text="Told them.")
        if case == "later-thread":
            # The agent's acknowledgement creates a thread after the main-chat request.
            first = Reply(tool_name="send_message", tool_args={**INLINE, "text": "Checking."})
            w.model.add_sequence("receipt", when_tool_returns('"delivered"'), [handoff, told])
        else:
            first = handoff
            w.model.add_rule("receipt", when_tool_returns('"delivered"'), told)
        w.model.add_rule("ask", when_user_ends_with(ASK), first)
        w.start()
        root = "tram-topic" if case == "existing-thread" else None
        if root:
            w.bb.add_inbound(root, "Tram options")
        try:
            assert w.deliver(REQUEST, ASK, thread_originator=root) == 200
            assert w.wait_turn_settled(imessage_turn_key(REQUEST))
            [opened] = w.model.requests_where(lambda req: req.rule == "ask")
            initial = json.loads(evidence_line(turn_context_block(opened.final_text()), "reply_to"))
            assert initial == (INLINE if root else CHAT), initial
            [(body,)] = w.db_rows("SELECT body FROM arc_records WHERE kind = 'hand_offs'")
            saved = json.loads(body)["answer_to"]
            if case == "later-thread":
                assert ("text", CHAT_GUID, REQUEST, "Checking.", 200) in chat_writes(w.bb.snapshot()["calls"])
        finally:
            ready.set()
        assert wait_until(lambda: w.bb.agent_bubbles_with(RESULT), 45), [
            r.rule for r in w.model.requests_where(lambda _: True)
        ]
        time.sleep(GRACE_SECONDS)
        [wake] = w.model.requests_where(lambda req: req.rule == "news")
        assert RESULT in wake.final_text()
        assert send.tool_args == {**saved, "text": RESULT}, send.tool_args
        sent = [call for call in chat_writes(w.bb.snapshot()["calls"]) if call[3] == RESULT]
        assert sent == [("text", CHAT_GUID, saved.get("in_reply_to"), RESULT, 200)], sent
        [bubble] = w.bb.agent_bubbles_with(RESULT)
        assert bubble.reply_to == saved.get("in_reply_to")
        return saved, bubble.reply_to


for version, commit in RELEASES:
    binaries = Path(sys.argv[1]).resolve() / version / "bin"
    identity = subprocess.check_output([binaries / "ouro-v2", "--version"], text=True).strip()
    print(f"### {identity}\n")
    assert identity == f"ouro-v2 {version} ({commit})"
    for scenario in ["copied-main-id", "existing-thread", "later-thread"]:
        address, destination = run_case(binaries, scenario)
        print(f"- {scenario}: copied `{REQUEST}`; saved, instructed and sent once to "
              f"`{destination or 'main chat'}`.")
        expected = CHAT if scenario == "copied-main-id" and version == RELEASES[1][0] else INLINE
        assert address == expected, (scenario, address, expected)
    print()
