"""Self-tests for the lived-in release gate: fakes, helpers and scorecard logic, no binaries.

Run: python3 -m unittest discover -s engine/tools/lived-in
"""

from __future__ import annotations

import base64
import hashlib
import http.server
import io
import json
import os
import re
import shutil
import socket
import sqlite3
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.parse
import urllib.request
import zlib
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

import run_lived_in as li  # noqa: E402


def post_json(url: str, body: Any) -> Tuple[int, Any]:
    return li.http_request("POST", url, body)


def read_sse(url: str, body: Dict[str, Any]) -> Tuple[List[Dict[str, Any]], bool, float]:
    """POSTs a streaming request; returns the decoded events, whether `[DONE]` came, seconds."""
    req = urllib.request.Request(url, data=json.dumps(body).encode(), method="POST")
    req.add_header("Content-Type", "application/json")
    req.add_header("Authorization", "Bearer secret-token-never-recorded")
    started = time.monotonic()
    with li._OPENER.open(req, timeout=10) as resp:
        assert resp.headers.get("Content-Type") == "text/event-stream"
        raw = resp.read().decode()
    events, done = [], False
    for block in raw.split("\n\n"):
        if not block.startswith("data: "):
            continue
        data = block[len("data: "):]
        if data == "[DONE]":
            done = True
        else:
            events.append(json.loads(data))
    return events, done, time.monotonic() - started


class FreePortTests(unittest.TestCase):
    def test_a_port_is_never_one_an_outgoing_connection_could_take_and_a_taken_one_is_skipped(self) -> None:
        taken, free = li.free_port(), li.free_port()
        while free == taken:
            free = li.free_port()
        self.assertTrue(20000 <= taken < 32768 and 20000 <= free < 32768)
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as held:
            held.bind(("127.0.0.1", taken))
            with mock.patch.object(li.random, "sample", return_value=[taken, free]):
                self.assertEqual(li.free_port(), free)
            with mock.patch.object(li.random, "sample", return_value=[taken]):
                with self.assertRaises(li.HarnessError):
                    li.free_port()


class BlueBubblesMockTests(unittest.TestCase):
    def start(self, **kwargs: Any) -> li.BlueBubblesMock:
        bb = li.BlueBubblesMock("pw-123", **kwargs).start()
        self.addCleanup(bb.stop)
        return bb

    def send(self, bb: li.BlueBubblesMock, text: str, temp: str = "ouro:k:0") -> str:
        status, body = post_json(f"{bb.url}/api/v1/message/text?password=pw-123", {
            "chatGuid": li.CHAT_GUID, "tempGuid": temp, "message": text, "method": "private-api"})
        self.assertEqual(status, 200)
        return body["data"]["guid"]

    def edit(self, bb: li.BlueBubblesMock, guid: str, text: str) -> int:
        status, _ = post_json(f"{bb.url}/api/v1/message/{guid}/edit?password=pw-123",
                              {"editedMessage": text, "partIndex": 0})
        return status

    def test_send_creates_a_bubble_and_records_the_call_without_the_password(self) -> None:
        bb = self.start()
        guid = self.send(bb, "Hello there.")
        [bubble] = bb.bubbles
        self.assertEqual((bubble.sender, bubble.guid, bubble.text), ("agent", guid, "Hello there."))
        [call] = bb.calls
        self.assertEqual((call["method"], call["path"], call["status"]),
                         ("POST", "/api/v1/message/text", 200))
        self.assertTrue(call["authorized"])
        self.assertEqual(call["query"], {})
        self.assertNotIn("pw-123", json.dumps(bb.snapshot()))

    def test_a_wrong_password_is_refused_and_never_stored(self) -> None:
        bb = self.start()
        status, _ = post_json(f"{bb.url}/api/v1/message/text?password=guess", {"message": "x"})
        self.assertEqual(status, 401)
        self.assertEqual(bb.bubbles, [])
        self.assertFalse(bb.calls[0]["authorized"])
        self.assertNotIn("guess", json.dumps(bb.snapshot()))

    def test_a_reply_target_lookup_only_finds_matching_messages_from_that_chat(self) -> None:
        bb = self.start()
        bb.add_inbound("plan", "The plan.")
        bb.add_inbound("plan-b", "Another plan.")
        bb.add_inbound("other", "Something else.")
        url = f"{bb.url}/api/v1/message/query?password=pw-123"
        query = {"chatGuid": li.CHAT_GUID, "limit": 10, "with": ["chat"],
                 "where": [{"statement": "message.guid LIKE :prefix", "args": {"prefix": "PLAN%"}}]}
        status, page = post_json(url, query)
        self.assertEqual(status, 200)
        self.assertEqual([row["guid"] for row in page["data"]], ["plan", "plan-b"])
        self.assertEqual(page["metadata"], {"count": 2, "total": 2, "offset": 0, "limit": 10})
        self.assertEqual(page["data"][0]["chats"], [{"guid": li.CHAT_GUID}])
        self.assertEqual([row["originalROWID"] for row in page["data"]], [1, 2])
        _, other = post_json(url, {**query, "chatGuid": "iMessage;-;+12025550199"})
        self.assertEqual(other["data"], [])
        _, short = post_json(url, {**query, "limit": 1})
        self.assertEqual((len(short["data"]), short["metadata"]["total"]), (1, 2))
        for invalid in ({"where": []}, {"limit": 0}, {"with": []}):
            self.assertEqual(post_json(url, {**query, **invalid})[0], 400)

    def test_a_group_lookup_returns_its_participants_and_refuses_an_unknown_chat(self) -> None:
        bb = self.start()
        guid = "iMessage;+;picnic"
        group = {"guid": guid, "participants": [{"address": "+12025550174"}]}
        bb.chats[guid] = group
        url = f"{bb.url}/api/v1/chat/{urllib.parse.quote(guid, safe='')}?password=pw-123&with=participants"
        status, body = li.http_request("GET", url)
        self.assertEqual((status, body["data"]), (200, group))
        self.assertEqual(li.http_request("GET", f"{bb.url}/api/v1/chat/missing?password=pw-123")[0], 404)

    def test_the_message_list_can_be_read_and_is_empty_until_a_scenario_keeps_one(self) -> None:
        bb = self.start()
        url = f"{bb.url}/api/v1/message/query?password=pw-123"
        ask = {"limit": 1, "where": [{"statement": "message.ROWID >= :row", "args": {"row": 0}}]}
        empty = {"count": 0, "total": 0, "offset": 0, "limit": 1}
        status, page = post_json(url, ask)
        self.assertEqual((status, page["data"], page["metadata"]), (200, [], empty))
        bb.history = [{"guid": "late"}]
        self.assertEqual(post_json(url, ask)[1]["data"], [{"guid": "late", "originalROWID": 1}])
        between = {"limit": 200, "where": [{"statement": "message.ROWID >= :row AND message.ROWID <= :end", "args": {"row": 2, "end": 9}}]}
        self.assertEqual(post_json(url, between)[1]["data"], [])

    def test_a_successful_edit_changes_what_the_recipient_sees(self) -> None:
        bb = self.start()
        guid = self.send(bb, "Here is the plan (")
        self.assertEqual(self.edit(bb, guid, "Here is the plan (two items)."), 200)
        self.assertEqual(bb.bubbles[0].text, "Here is the plan (two items).")
        self.assertEqual(bb.bubbles[0].edits_applied, 1)

    def test_a_failed_edit_leaves_the_cut_off_text_on_screen(self) -> None:
        bb = self.start(edit_fault="504")
        guid = self.send(bb, "Here is the plan (")
        self.assertEqual(self.edit(bb, guid, "Here is the plan (two items)."), 504)
        self.assertEqual(bb.bubbles[0].text, "Here is the plan (")
        self.assertEqual(bb.bubbles[0].edits_failed, 1)
        [edit] = bb.calls_where("POST", r"/api/v1/message/[^/]+/edit")
        self.assertEqual((edit["status"], edit["outcome"]), (504, "504"))

    def test_a_stalled_edit_answers_504_only_after_the_stall(self) -> None:
        bb = self.start(edit_fault="stall", edit_stall_s=0.3)
        guid = self.send(bb, "Partial (")
        started = time.monotonic()
        self.assertEqual(self.edit(bb, guid, "Partial (done)."), 504)
        self.assertGreaterEqual(time.monotonic() - started, 0.3)
        self.assertEqual(bb.bubbles[0].text, "Partial (")
        self.assertEqual(bb.calls[-1]["outcome"], "stalled, then 504")

    def test_stopping_wakes_a_stalled_edit(self) -> None:
        bb = li.BlueBubblesMock("pw-123", edit_fault="stall", edit_stall_s=60).start()
        guid = self.send(bb, "Partial (")
        worker = threading.Thread(target=lambda: _swallow(lambda: self.edit(bb, guid, "x")))
        worker.start()
        self.assertTrue(li.wait_until(lambda: bb.calls[-1]["outcome"] == "stalling", 5))
        started = time.monotonic()
        bb.stop()
        worker.join(timeout=10)
        self.assertFalse(worker.is_alive())
        self.assertLess(time.monotonic() - started, 10)

    def test_attachments_download_and_unknown_ones_are_404(self) -> None:
        bb = self.start()
        png = li.synthetic_png()
        bb.serve_attachment("att-1", png, "image/png")
        with li._OPENER.open(f"{bb.url}/api/v1/attachment/att-1/download?password=pw-123") as r:
            self.assertEqual(r.read(), png)
            self.assertEqual(r.headers.get("Content-Type"), "image/png")
        status, _ = li.http_request("GET", f"{bb.url}/api/v1/attachment/nope/download?password=pw-123")
        self.assertEqual(status, 404)
        self.assertEqual(len(bb.calls_where("GET", r"/api/v1/attachment/att-1/download")), 1)

    def test_a_multipart_attachment_send_is_summarized(self) -> None:
        bb = self.start()
        boundary = "ouro-bb-boundary-1"
        parts = []
        for name, value in (("chatGuid", li.CHAT_GUID), ("tempGuid", "ouro:att:k:0"),
                            ("name", "photo.png"), ("method", "private-api")):
            parts.append(f'--{boundary}\r\nContent-Disposition: form-data; name="{name}"\r\n\r\n'
                         f"{value}\r\n".encode())
        parts.append(f'--{boundary}\r\nContent-Disposition: form-data; name="attachment"; '
                     f'filename="photo.png"\r\nContent-Type: image/png\r\n\r\n'.encode()
                     + b"\x89PNGdata\r\n")
        parts.append(f"--{boundary}--\r\n".encode())
        req = urllib.request.Request(f"{bb.url}/api/v1/message/attachment?password=pw-123",
                                     data=b"".join(parts), method="POST")
        req.add_header("Content-Type", f"multipart/form-data; boundary={boundary}")
        with li._OPENER.open(req) as resp:
            self.assertEqual(resp.status, 200)
        body = bb.calls[-1]["body"]
        self.assertEqual(body["fields"]["name"], "photo.png")
        self.assertEqual(body["files"][0]["bytes"], len(b"\x89PNGdata"))
        self.assertEqual(bb.bubbles[-1].kind, "attachment")

    def upload(self, bb: li.BlueBubblesMock, parts: List[bytes]) -> Tuple[int, Any]:
        req = urllib.request.Request(f"{bb.url}/api/v1/message/attachment?password=pw-123",
                                     data=b"".join(parts) + b"--b1--\r\n", method="POST")
        req.add_header("Content-Type", "multipart/form-data; boundary=b1")
        with li._OPENER.open(req) as resp:
            return resp.status, json.loads(resp.read())

    def test_an_upload_keeps_the_files_exact_bytes_out_of_the_call_record(self) -> None:
        bb = self.start()
        png = li.synthetic_png(9, 16)
        status, answer = self.upload(bb, [
            b'--b1\r\nContent-Disposition: form-data; name="tempGuid"\r\n\r\nouro:att:k:0\r\n',
            b'--b1\r\nContent-Disposition: form-data; name="name"\r\n\r\nshot.png\r\n',
            b'--b1\r\nContent-Disposition: form-data; name="attachment"; filename="shot.png"\r\n'
            b"Content-Type: image/png\r\n\r\n" + png + b"\r\n"])
        self.assertEqual(status, 200)
        call = bb.calls[-1]
        self.assertEqual(bb.uploads, {call["seq"]: png})
        [part] = call["body"]["files"]
        self.assertNotIn("data", part)
        self.assertEqual((part["content_type"], part["bytes"]), ("image/png", len(png)))
        self.assertNotIn("PNG", json.dumps(bb.snapshot()))  # the record holds no file bytes
        data = answer["data"]
        self.assertEqual((data["guid"], data["tempGuid"]), (bb.bubbles[-1].guid, "ouro:att:k:0"))
        self.assertEqual(data["attachments"], [{"guid": f"{data['guid']}-file",
                                                "transferName": "shot.png",
                                                "mimeType": "image/png", "totalBytes": len(png)}])
        self.assertEqual((bb.bubbles[-1].kind, bb.bubbles[-1].text),
                         ("attachment", "[attachment shot.png]"))

    def test_an_upload_without_a_file_still_answers(self) -> None:
        bb = self.start()
        status, answer = self.upload(
            bb, [b'--b1\r\nContent-Disposition: form-data; name="chatGuid"\r\n\r\nx\r\n'])
        self.assertEqual(status, 200)
        self.assertEqual(bb.uploads, {bb.calls[-1]["seq"]: b""})
        self.assertEqual(answer["data"]["attachments"], [{
            "guid": f"{answer['data']['guid']}-file", "transferName": "attachment",
            "mimeType": None, "totalBytes": 0}])

    def test_bubbles_after_an_inbound_stop_at_the_next_inbound(self) -> None:
        bb = self.start()
        bb.add_inbound("in-1", "first?")
        self.send(bb, "answer one")
        bb.add_inbound("in-2", "second?")
        self.send(bb, "answer two")
        self.send(bb, "answer two, more")
        self.assertEqual([b.text for b in bb.agent_bubbles_after("in-1")], ["answer one"])
        self.assertEqual([b.text for b in bb.agent_bubbles_after("in-2")],
                         ["answer two", "answer two, more"])
        self.assertEqual(bb.agent_bubbles_after("missing"), [])
        self.assertEqual(len(bb.agent_bubbles_with("  answer   one ")), 1)

    def test_typing_server_info_and_unknown_routes(self) -> None:
        bb = self.start()
        chat = "iMessage%3B-%3B%2B12025550143"
        self.assertEqual(li.http_request("POST", f"{bb.url}/api/v1/chat/{chat}/typing?password=pw-123")[0], 200)
        self.assertEqual(li.http_request("DELETE", f"{bb.url}/api/v1/chat/{chat}/typing?password=pw-123")[0], 200)
        self.assertEqual(li.http_request("GET", f"{bb.url}/api/v1/server/info?password=pw-123")[0], 200)
        self.assertEqual(li.http_request("GET", f"{bb.url}/api/v2/whatever?password=pw-123")[0], 404)
        self.assertEqual(bb.bubbles, [])

    def test_unknown_edit_fault_is_refused(self) -> None:
        with self.assertRaises(ValueError):
            li.BlueBubblesMock("pw", edit_fault="flaky")

    def send_in_background(self, bb: li.BlueBubblesMock, text: str) -> threading.Thread:
        worker = threading.Thread(target=lambda: _swallow(lambda: self.send(bb, text)))
        worker.start()
        self.addCleanup(worker.join, 10)
        return worker

    def test_a_held_send_is_recorded_at_once_and_lands_only_on_release(self) -> None:
        bb = self.start()
        bb.hold_sends = threading.Event()
        worker = self.send_in_background(bb, "On its way.")
        self.assertTrue(li.wait_until(lambda: bb.text_sends_of("On its way."), 5))
        time.sleep(0.2)
        [call] = bb.text_sends_of("  On its   way. ")
        self.assertEqual((call["outcome"], call["status"]), ("holding", None))
        self.assertEqual(bb.bubbles, [])
        bb.hold_sends.set()
        worker.join(5)
        self.assertEqual([b.text for b in bb.bubbles], ["On its way."])
        self.assertEqual((call["outcome"], call["status"]), ("held, then sent", 200))
        self.assertEqual(bb.text_sends_of("something else"), [])

    def test_a_held_send_goes_out_at_the_limit_so_the_sense_never_times_out(self) -> None:
        bb = self.start()
        bb.hold_sends = threading.Event()
        with mock.patch.object(li, "SEND_HOLD_LIMIT_SECONDS", 0.3):
            started = time.monotonic()
            self.send(bb, "Late but whole.")
        self.assertGreaterEqual(time.monotonic() - started, 0.3)
        self.assertEqual(bb.calls[-1]["outcome"], "held past the limit, then sent")
        self.assertLess(li.SEND_HOLD_LIMIT_SECONDS, 15)  # the sense's and daemon's send timeout

    def test_stopping_releases_a_held_send(self) -> None:
        bb = li.BlueBubblesMock("pw-123").start()
        bb.hold_sends = threading.Event()
        worker = self.send_in_background(bb, "x")
        self.assertTrue(li.wait_until(lambda: bb.calls and bb.calls[-1]["outcome"] == "holding", 5))
        started = time.monotonic()
        bb.stop()
        worker.join(10)
        self.assertFalse(worker.is_alive())
        self.assertLess(time.monotonic() - started, 5)


class ModelMockTests(unittest.TestCase):
    def start(self) -> li.ModelMock:
        model = li.ModelMock().start()
        self.addCleanup(model.stop)
        return model

    def ask(self, text: str, **extra: Any) -> Dict[str, Any]:
        return {"model": li.MODEL_ID, "stream": True,
                "messages": [{"role": "system", "content": "be brief"},
                             {"role": "user", "content": text}], **extra}

    def test_a_second_look_is_kept_apart_and_finds_nothing_missing(self) -> None:
        model = self.start()
        model.add_rule("van", li.when_user_says("van"), li.Reply(text="At ten."))
        look = "[2 minutes later]\n" + li.SECOND_LOOK + 'Alex wrote:\n- "is the van back?"\n' \
            + li.SECOND_LOOK_ENDS
        for text in ("is the van back?", look, look + "\n[message 2]\nand the other van?"):
            read_sse(f"{model.url}/chat/completions", self.ask(text))
        self.assertEqual([r.rule for r in model.requests], ["van", "van"])
        self.assertEqual([(r.seq, r.rule) for r in model.second_looks], [(2, "second-look")])
        self.assertIn(b'"name": "rest"', model.second_looks[0].streamed)

    def test_catalog_routes_the_model_to_chat_completions_with_vision(self) -> None:
        model = self.start()
        status, body = li.http_request("GET", f"{model.url}/models")
        self.assertEqual(status, 200)
        [entry] = body["data"]
        self.assertEqual(entry["id"], li.MODEL_ID)
        self.assertEqual(entry["supported_endpoints"], ["/chat/completions"])
        self.assertTrue(entry["capabilities"]["supports"]["vision"])
        self.assertTrue(entry["capabilities"]["supports"]["tool_calls"])

    def test_a_revoked_sign_in_is_refused_everywhere_and_another_is_not(self) -> None:
        model = self.start()
        model.revoked = "old"
        for path, body in (("/models", None), ("/chat/completions", self.ask("hi", stream=False))):
            for token, status in (("old", 401), ("new", 200)):
                request = urllib.request.Request(
                    model.url + path, headers={"Authorization": f"Bearer {token}"},
                    data=None if body is None else json.dumps(body).encode())
                try:
                    with urllib.request.urlopen(request, timeout=10) as answer:
                        got = answer.status
                except urllib.error.HTTPError as refused:
                    with refused:
                        got = refused.code
                self.assertEqual(got, status, f"{path} with the {token} sign-in")
        self.assertEqual((model.refusals, len(model.requests)), (2, 1))

    def test_the_quick_question_about_a_chat_is_answered_apart_from_the_turns(self) -> None:
        model = self.start()
        model.add_rule("plan", li.when_user_says("plan?"), li.Reply(text="The plan."))
        quick = self.ask("The newest message:\nJordan: plan?", stream=False)
        quick["messages"][0]["content"] = "You help Pip judge what the newest message wants."
        for body, answer in ((quick, "A"), (self.ask("plan?", stream=False), "The plan.")):
            _, reply = li.http_request("POST", f"{model.url}/chat/completions", body)
            self.assertEqual(reply["choices"][0]["message"]["content"], answer)
        self.assertEqual((len(model.quick_questions), len(model.asked("plan?"))), (1, 1))

    def test_a_scripted_reply_streams_in_order_and_ends_with_done(self) -> None:
        model = self.start()
        model.add_rule("plan", li.when_user_says("plan?"),
                       li.Reply(chunks=["Here is (", "the plan)."], chunk_delay_s=0.2))
        events, done, seconds = read_sse(f"{model.url}/chat/completions", self.ask("The plan?"))
        text = "".join(e["choices"][0]["delta"].get("content", "") for e in events if e["choices"])
        self.assertEqual(text, "Here is (the plan).")
        self.assertTrue(done)
        self.assertGreaterEqual(seconds, 0.2)
        finishes = [e["choices"][0]["finish_reason"] for e in events if e["choices"]]
        self.assertEqual(finishes[-1], "stop")
        self.assertIn("usage", events[-1])
        [request] = model.requests
        self.assertEqual(request.rule, "plan")
        self.assertNotIn("authorization", request.headers)

    def test_a_tool_call_reply_carries_name_and_json_arguments(self) -> None:
        model = self.start()
        model.add_rule("habit", li.when_user_says("[Habit:"),
                       li.Reply(tool_name="shell", tool_args={"command": "echo ok"}))
        events, done, _ = read_sse(f"{model.url}/chat/completions", self.ask("[Habit: x]"))
        call = events[0]["choices"][0]["delta"]["tool_calls"][0]
        self.assertEqual(call["function"]["name"], "shell")
        self.assertEqual(json.loads(call["function"]["arguments"]), {"command": "echo ok"})
        self.assertEqual(events[1]["choices"][0]["finish_reason"], "tool_calls")
        self.assertTrue(done)

    def test_the_model_streams_thinking_separately_from_its_answer(self) -> None:
        model = self.start()
        model.add_rule("route", li.when_user_says("Where?"),
                       li.Reply(thinking="Read the map.", text="By the gate."))
        events, done, _ = read_sse(f"{model.url}/chat/completions", self.ask("Where?"))
        deltas = [e["choices"][0]["delta"] for e in events if e["choices"]]
        self.assertTrue(done)
        self.assertEqual(deltas[0].get("reasoning_content"), "Read the map.")
        self.assertEqual("".join(d.get("content", "") for d in deltas), "By the gate.")

    def test_a_held_reply_is_recorded_at_once_and_answered_on_release(self) -> None:
        model = self.start()
        held = threading.Event()
        model.add_rule("habit", li.when_user_says("[Habit:"), li.Reply(text="done", hold=held))
        answered: List[Any] = []
        asking = threading.Thread(target=lambda: answered.append(
            read_sse(f"{model.url}/chat/completions", self.ask("[Habit: x]"))))
        asking.start()
        self.assertTrue(li.wait_until(lambda: model.asked("[Habit:"), 5))
        time.sleep(0.2)
        self.assertEqual(answered, [])
        self.assertFalse(model.requests[0].answered)
        held.set()
        asking.join(5)
        [(events, done, seconds)] = answered
        self.assertEqual(events[0]["choices"][0]["delta"]["content"], "done")
        self.assertTrue(done)
        self.assertGreaterEqual(seconds, 0.2)
        self.assertTrue(model.requests[0].answered)

    def test_unmatched_requests_get_the_default_reply_and_are_recorded(self) -> None:
        model = self.start()
        events, _, _ = read_sse(f"{model.url}/chat/completions", self.ask("anything"))
        self.assertEqual(events[0]["choices"][0]["delta"]["content"], "Noted.")
        self.assertEqual(model.requests[0].rule, "default")
        self.assertEqual(len(model.asked("anything")), 1)

    def test_a_non_streaming_request_gets_one_completion(self) -> None:
        model = self.start()
        status, body = post_json(f"{model.url}/chat/completions", self.ask("hi", stream=False))
        self.assertEqual(status, 200)
        self.assertEqual(body["choices"][0]["message"]["content"], "Noted.")

    def test_a_broken_matcher_falls_through_to_the_next_rule(self) -> None:
        model = self.start()
        model.add_rule("broken", lambda r: 1 / 0, li.Reply(text="never"))
        model.add_rule("works", li.when_user_says("hi"), li.Reply(text="hello"))
        events, _, _ = read_sse(f"{model.url}/chat/completions", self.ask("hi"))
        self.assertEqual(events[0]["choices"][0]["delta"]["content"], "hello")

    def test_bad_json_and_unknown_routes(self) -> None:
        model = self.start()
        req = urllib.request.Request(f"{model.url}/chat/completions", data=b"{", method="POST")
        status = None
        try:
            li._OPENER.open(req)
        except urllib.error.HTTPError as err:
            status = err.code
        self.assertEqual(status, 400)
        self.assertEqual(li.http_request("GET", f"{model.url}/v1/other")[0], 404)

    def test_each_request_is_recorded_byte_for_byte(self) -> None:
        model = self.start()
        raw = (b'{"model": "m", "stream": false,\n "messages": [{"role": "system", '
               b'"content": "be brief"},  {"role":"user","content":"hi"}]}')
        req = urllib.request.Request(f"{model.url}/chat/completions", data=raw, method="POST")
        req.add_header("Content-Type", "application/json")
        with li._OPENER.open(req) as resp:
            self.assertEqual(resp.status, 200)
            body = resp.read()
        [request] = model.requests
        self.assertEqual(request.raw, raw)
        self.assertEqual(request.sent_system(), '{"role": "system", "content": "be brief"}')
        self.assertEqual(request.sent_messages()[-1], '{"role":"user","content":"hi"}')
        self.assertEqual((request.status, request.streamed, request.cut), (200, body, False))

    def test_each_streamed_answer_is_recorded_with_its_status_and_bytes(self) -> None:
        model = self.start()
        read_sse(f"{model.url}/chat/completions", self.ask("hi"))
        read_sse(f"{model.url}/chat/completions", self.ask("again"))
        first, second = model.requests
        self.assertEqual(first.status, 200)
        self.assertFalse(first.cut)
        self.assertTrue(first.streamed.startswith(b'data: {"id": "li1"'))
        self.assertTrue(first.streamed.endswith(b"data: [DONE]\n\n"))
        self.assertLessEqual(first.arrived, second.arrived)

    def raw_stream(self, url: str, body: Dict[str, Any]) -> bytes:
        req = urllib.request.Request(url, data=json.dumps(body).encode(), method="POST")
        req.add_header("Content-Type", "application/json")
        with li._OPENER.open(req, timeout=10) as resp:
            self.assertEqual(resp.headers.get("Content-Type"), "text/event-stream")
            return resp.read()

    def test_a_refusal_answers_its_status_headers_and_error_body(self) -> None:
        model = self.start()
        error = {"error": {"message": "slow down", "type": "rate_limit_error"}}
        model.add_rule("busy", li.when_user_says("hi"),
                       li.Reply(status=429, headers={"Retry-After": "1"}, error=error))
        req = urllib.request.Request(f"{model.url}/chat/completions",
                                     data=json.dumps(self.ask("hi")).encode(), method="POST")
        with self.assertRaises(urllib.error.HTTPError) as caught:
            li._OPENER.open(req, timeout=10)
        refused = caught.exception
        body = refused.read()
        refused.close()
        self.assertEqual((refused.code, refused.headers.get("Retry-After")), (429, "1"))
        self.assertEqual(refused.headers.get("Content-Type"), "application/json")
        self.assertEqual(json.loads(body), error)
        [request] = model.requests
        self.assertEqual((request.status, request.streamed, request.cut), (429, body, False))
        # A refusal with no error body of its own still says what it is.
        model.add_rule("down", li.when_user_says("later"), li.Reply(status=503))
        with self.assertRaises(urllib.error.HTTPError) as caught:
            li._OPENER.open(urllib.request.Request(
                f"{model.url}/chat/completions", data=json.dumps(self.ask("later")).encode(),
                method="POST"), timeout=10)
        self.assertEqual(json.loads(caught.exception.read()), {"error": {"message": "HTTP 503"}})
        caught.exception.close()

    def test_a_cut_stream_stops_mid_event_inside_the_tool_calls_arguments(self) -> None:
        model = self.start()
        args = {"path": "notes/x.md", "content": "- one\n- two\n"}
        at = json.dumps(args).index("two")
        model.add_rule("cut", li.when_user_says("hi"),
                       li.Reply(tool_name="write_file", tool_args=args, cut_at=at))
        raw = self.raw_stream(f"{model.url}/chat/completions", self.ask("hi"))
        named, first, tail = raw.split(b"\n\n")
        call = json.loads(named[len(b"data: "):])["choices"][0]["delta"]
        self.assertEqual(call["role"], "assistant")
        self.assertEqual(call["tool_calls"][0]["id"], "call_li1")
        self.assertEqual(call["tool_calls"][0]["function"], {"name": "write_file", "arguments": ""})
        part = json.loads(first[len(b"data: "):])["choices"][0]
        self.assertEqual(part["delta"]["tool_calls"][0]["function"]["arguments"],
                         json.dumps(args)[:at])
        self.assertIsNone(part["finish_reason"])
        # The connection dropped mid-event: the last event's JSON never closes.
        self.assertTrue(tail.startswith(b'data: {"id": "li1"'))
        with self.assertRaises(ValueError):
            json.loads(tail[len(b"data: "):])
        self.assertNotIn(b"[DONE]", raw)
        self.assertNotIn(b'"finish_reason": "', raw)
        [request] = model.requests
        self.assertEqual((request.status, request.streamed, request.cut), (200, raw, True))

    def test_a_cut_stream_always_cuts_inside_the_arguments(self) -> None:
        args = {"a": "b"}
        whole = json.dumps(args)
        for cut_at, kept in ((None, 1), (0, 1), (3, 3), (999, len(whole) - 1)):
            with self.subTest(cut_at=cut_at):
                raw = li.cut_stream(li.Reply(tool_name="t", tool_args=args, cut_at=cut_at), "r")
                first = json.loads(raw.split(b"\n\n")[1][len(b"data: "):])
                sent = first["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"]
                self.assertEqual(sent, whole[:kept])

    def test_a_sequence_answers_each_match_with_its_next_reply_then_the_last(self) -> None:
        model = self.start()
        model.add_sequence("tries", li.when_user_says("hi"),
                           [li.Reply(text="one"), li.Reply(text="two")])
        said = []
        for _ in range(3):
            events, _, _ = read_sse(f"{model.url}/chat/completions", self.ask("hi"))
            said.append(events[0]["choices"][0]["delta"]["content"])
        self.assertEqual(said, ["one", "two", "two"])
        self.assertEqual([r.rule for r in model.requests], ["tries[1]", "tries[2]", "tries[2]"])
        with self.assertRaises(ValueError):
            model.add_sequence("empty", li.when_user_says("x"), [])


class ModelRequestTests(unittest.TestCase):
    def request(self, messages: List[Dict[str, Any]]) -> li.ModelRequest:
        return li.ModelRequest(1, "/chat/completions", {"messages": messages}, {})

    def test_texts_images_and_the_final_message(self) -> None:
        r = self.request([
            {"role": "system", "content": "sys"},
            {"role": "user", "content": "earlier"},
            {"role": "assistant", "content": "reply"},
            {"role": "user", "content": [
                {"type": "text", "text": "now"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAA"}}]},
        ])
        self.assertEqual(r.final_role(), "user")
        self.assertEqual(r.final_text(), "now")
        self.assertEqual(r.prior_texts(), ["sys", "earlier", "reply"])
        self.assertEqual(r.all_texts()[-1], "now")
        self.assertEqual(r.image_urls(), ["data:image/png;base64,AAA"])

    def test_system_text_is_what_the_system_messages_say(self) -> None:
        r = self.request([{"role": "system", "content": 'be "brief"'},
                          {"role": "user", "content": "hi"},
                          {"role": "system", "content": [{"type": "text", "text": "and kind"}]}])
        self.assertEqual(r.system_text(), 'be "brief"\nand kind')
        self.assertEqual(self.request([{"role": "user", "content": "hi"}]).system_text(), "")

    def test_a_skill_named_by_the_user_or_loaded_later_cannot_cover_a_cold_start(self) -> None:
        partial = "Skills\n- skill-management: Manage skills.\n- train-times: Find trains."
        desk = "\n- add-workspace-mcp: Add a server."
        first = self.request([{"role": "system", "content": partial},
                              {"role": "user", "content": desk}])
        later = self.request([{"role": "system", "content": partial + desk}])
        result = li.ScenarioResult("J", li.TITLES["J"])
        li._check_first_request_skills(result, [first, later])
        self.assertFalse(result.passed)
        self.assertIn("add-workspace-mcp", result.checks[0].detail)

    def test_matchers_look_at_the_final_message_only(self) -> None:
        r = self.request([{"role": "user", "content": "plan?"},
                          {"role": "tool", "content": '{"stdout": "ok-token"}'}])
        self.assertFalse(li.when_user_says("plan?")(r))
        self.assertTrue(li.when_tool_returns("ok-token")(r))
        self.assertTrue(li.when_tool_returned()(r))
        empty = self.request([])
        self.assertEqual((empty.final_role(), empty.final_text(), empty.prior_texts()), ("", "", []))
        self.assertEqual(li.message_text({"content": None}), "")

    def test_habit_requests_belong_to_the_current_trigger_not_its_peers(self) -> None:
        ids = (li.KEPT_HABIT, li.PAUSED_HABIT, li.RETIRED_HABIT)
        headings = {h: f"[Habit: {li.HABIT_TITLES[h]} (id: {h})]" for h in ids}
        for current in ids:
            with self.subTest(current=current):
                peers = "\n".join(f'- in flight: "{head}"' for h, head in headings.items()
                                  if h != current)
                text = f"{li.TURN_CONTEXT_OPEN}>\nnow:\n{peers}\n</turn_context>\n" \
                    f"{headings[current]}\nReply with one line."
                request = self.request([{"role": "user", "content": text}])
                self.assertEqual([h for h in ids if li.when_habit_is_asked(h)(request)],
                                 [current])

    def test_habit_mentions_history_tasks_and_other_ids_are_not_current_runs(self) -> None:
        heading = f"[Habit: Kept check (id: {li.KEPT_HABIT})]"
        matches = li.when_habit_is_asked(li.KEPT_HABIT)
        self.assertTrue(matches(self.request([{"role": "user", "content": heading}])))
        context = f"{li.TURN_CONTEXT_OPEN}>\n{heading}\n</turn_context>\n"
        for messages in (
            [],
            [{"role": "user", "content": context}],
            [{"role": "user", "content": context + "Please check the train."}],
            [{"role": "user", "content": context + heading.replace("[Habit:", "[Task:")}],
            [{"role": "user", "content": heading.replace(")]", "-extra)]")}],
            [{"role": "user", "content": f"{li.TURN_CONTEXT_OPEN}>\n{heading}"}],
            [{"role": "user", "content": heading}, {"role": "user", "content": "Now what?"}],
            [{"role": "tool", "content": heading}],
        ):
            with self.subTest(messages=messages):
                self.assertFalse(matches(self.request(messages)))

    def test_a_limit_in_history_or_the_question_does_not_count_for_this_turn(self) -> None:
        words = "Do not call on the train."
        with_limit = {"role": "user", "content": f"{li.TURN_CONTEXT_OPEN}>\n{words}\n</turn_context>\nHi"}
        question = {"role": "user", "content": f"{li.TURN_CONTEXT_OPEN}>\nother\n</turn_context>\n{words}"}
        self.assertTrue(li.told_in_context([self.request([with_limit])], words))
        for requests in ([], [self.request([with_limit, question])],
                         [self.request([with_limit]), self.request([question])]):
            self.assertFalse(li.told_in_context(requests, words))

    def test_follow_ups_must_be_new_in_order_and_beside_the_tool_result(self) -> None:
        read = {"role": "tool", "content": "Doors open at six"}
        words = ["Friday instead", "after seven"]
        both = {"role": "user", "content": "Friday instead\nafter seven"}

        def heard(messages: List[Dict[str, Any]]) -> bool:
            return li.heard_at_next_step(self.request(messages), "Doors open at six", words)

        self.assertTrue(heard([read, both]))
        for messages in ([both], [both, read], [read, {"role": "user", "content": words[0]}],
                         [{"role": "user", "content": words[0]}, read, both],
                         [read, {"role": "user", "content": f"{li.TURN_CONTEXT_OPEN}>\n{both['content']}"}],
                         [read, {"role": "user", "content": "after seven\nFriday instead"}],
                         [read, {"role": "user", "content": "Friday instead\nafter seven\nafter seven"}],
                         [read, {"role": "tool", "content": both["content"]}]):
            self.assertFalse(heard(messages))

    def test_the_reply_address_and_original_must_both_reach_the_current_question(self) -> None:
        address = {"conversation_id": li.CHAT_GUID, "sense": "imessage", "in_reply_to": "question"}
        text = (f"{li.TURN_CONTEXT_OPEN}>\nreply_to: {json.dumps(address)}\nmessage_id: question\n"
                '</turn_context>\n[message question, replying to me: "Tickets" (message news)]\nWhere?')

        def shown(last: str) -> bool:
            return li.has_reply_targets(self.request([{"role": "user", "content": text},
                                                      {"role": "user", "content": last}]),
                                        "news", "question")

        self.assertTrue(shown(text))
        for wrong in ("Where?", text.replace("message news", "message other"),
                      text.replace("message_id: question", "message_id: other"),
                      text.replace('"question"', '"news"'), text.replace(li.CHAT_GUID, "another"),
                      text.replace(json.dumps(address), "{")):
            self.assertFalse(shown(wrong))

    def test_a_rule_for_a_message_skips_an_inline_reply_that_quotes_it(self) -> None:
        first, reply = "Did the plumber confirm?", "Ask for a slot before ten."
        inline = self.request([{"role": "user", "content": first},
                               {"role": "assistant", "content": "Not yet."},
                               {"role": "user",
                                "content": f'[replying to their own message: "{first}"]\n{reply}\n'}])
        self.assertTrue(li.when_user_says(first)(inline))
        self.assertFalse(li.when_user_ends_with(first)(inline))
        self.assertTrue(li.when_user_ends_with(reply)(inline))
        self.assertTrue(li.when_user_ends_with(first)(self.request([{"role": "user",
                                                                     "content": first}])))
        self.assertFalse(li.when_user_ends_with(reply)(self.request(
            [{"role": "user", "content": reply}, {"role": "tool", "content": reply}])))

    def test_a_rule_for_a_message_sees_past_what_became_of_its_key(self) -> None:
        ask = "The vendor key is made-up."
        note = li.KEY_NOT_SAVED + " Tell them what happened briefly."
        self.assertTrue(li.when_user_ends_with(ask)(self.request(
            [{"role": "user", "content": ask + note}])))
        self.assertFalse(li.when_user_ends_with(ask)(self.request(
            [{"role": "user", "content": f"{ask}\nAnd one more thing.{note}"}])))

    def test_a_rule_for_a_message_sees_it_join_a_running_turn(self) -> None:
        older, newer = "Is the archive copied?", "what time's the van?"
        news = "\n[harness: now]\ntime_utc: 2027-01-02T01:19:46Z\nlocal_time: Sat 2 Jan 1:19am"
        joined = self.request([{"role": "user", "content": f"[message b]\n{newer}{news}"}])
        self.assertTrue(li.when_user_ends_with(newer)(joined))
        peers = "\n[harness: now] background, not a message to answer: go on.\n- sent <1m ago"
        self.assertTrue(li.when_user_ends_with(newer)(self.request(
            [{"role": "user", "content": f"[message b]\n{newer}{peers}{news}"}])))
        both = self.request([{"role": "user",
                              "content": f"[message a]\n{older}{news}\n[message b]\n{newer}"}])
        self.assertTrue(li.when_user_ends_with(newer)(both))
        self.assertFalse(li.when_user_ends_with(older)(both))

    def sent(self, raw: bytes) -> li.ModelRequest:
        return li.ModelRequest(1, "/chat/completions", {}, {}, raw=raw)

    def test_what_was_sent_is_read_from_the_bytes_that_arrived(self) -> None:
        system = '{"role": "system", "content": "be \\"brief\\""}'
        r = self.sent(('{"model": "m",\n "messages": [ ' + system + ' ,{"role":"user",'
                       '"content":"hi"}, 1 ], "tools": [{"b": 1}]}').encode())
        self.assertEqual(r.sent()["tools"], '[{"b": 1}]')
        self.assertEqual(r.sent_messages(), [system, '{"role":"user","content":"hi"}', "1"])
        self.assertEqual(r.sent_system(), system)
        self.assertEqual(self.sent(f'{{"messages": [{system}, {system}]}}'.encode()).sent_system(),
                         system + system)
        for raw in (b"", b"\xff", b"[1]", b'{"messages": [1,]}', b'{"messages": "x"}',
                    b'{"messages": {"a": 1}}'):
            with self.subTest(raw=raw):
                unread = self.sent(raw)
                self.assertEqual((unread.sent_messages(), unread.sent_system()), ([], ""))
        self.assertEqual(self.sent(b"[1]").sent(), {})


class HelperTests(unittest.TestCase):
    def test_local_time_can_cross_midnight_while_the_turn_starts(self) -> None:
        zone = "Asia/Kathmandu"
        line = f"Mon 28 Dec 12:00am, night ({zone}, Alex Synthetic's time)"
        start = 1798395299  # 2026-12-27 18:14:59 UTC
        self.assertTrue(li.shows_friend_time(line, zone, start, start + 1))
        for wrong in (None, line.replace("12:00am", "6:15pm"), line.replace("Mon 28", "Sun 27"),
                      line.replace(zone, "UTC"), line.replace("Alex Synthetic", "Jo")):
            self.assertFalse(li.shows_friend_time(wrong, zone, start, start + 1))
        self.assertFalse(li.shows_friend_time(line, zone, start, start))

    def test_the_shared_pin_is_a_find_my_archive_with_synthetic_coordinates(self) -> None:
        data = li.shared_pin("pin")
        self.assertEqual(data["guid"], "pin")
        archive = data["payloadData"]["$objects"]
        url = archive[1]["URL"]["NS.relative"]
        encoded = url.split("FindMyMessagePayloadZippedDataKey=")[1]
        location = json.loads(zlib.decompress(base64.urlsafe_b64decode(encoded + "==="), -15))
        self.assertEqual(location["initialLocation"], {"latitude": 12.3456, "longitude": -65.4321})

    def test_synthetic_png_is_a_valid_png(self) -> None:
        png = li.synthetic_png(4, 3)
        self.assertTrue(png.startswith(b"\x89PNG\r\n\x1a\n"))
        pos, tags = 8, []
        while pos < len(png):
            (length,) = struct.unpack(">I", png[pos:pos + 4])
            tag, data = png[pos + 4:pos + 8], png[pos + 8:pos + 8 + length]
            (crc,) = struct.unpack(">I", png[pos + 8 + length:pos + 12 + length])
            self.assertEqual(crc, zlib.crc32(tag + data) & 0xFFFFFFFF)
            if tag == b"IHDR":
                self.assertEqual(struct.unpack(">II", data[:8]), (4, 3))
            if tag == b"IDAT":
                self.assertEqual(len(zlib.decompress(data)), 3 * (1 + 4 * 3))
            tags.append(tag)
            pos += 12 + length
        self.assertEqual(tags, [b"IHDR", b"IDAT", b"IEND"])

    def test_truncated_bubbles_flags_unfinished_pieces_only(self) -> None:
        full = "Here is the plan (two items): a, and b."
        self.assertEqual(li.truncated_bubbles(["Here is the plan ("], full), ["Here is the plan ("])
        self.assertEqual(li.truncated_bubbles(["Here is the plan"], full), ["Here is the plan"])
        self.assertEqual(li.truncated_bubbles([full, "  " + full + " "], full), [])
        self.assertEqual(li.truncated_bubbles(["Something else entirely."], full), [])
        self.assertEqual(li.truncated_bubbles(["Other text ("], full), ["Other text ("])

    def test_norm_collapses_whitespace(self) -> None:
        self.assertEqual(li.norm("  a\n b\t c "), "a b c")

    def test_parse_multipart_without_a_boundary(self) -> None:
        self.assertEqual(li.parse_multipart(b"x", "text/plain"), {"fields": {}, "files": []})

    def test_parse_multipart_keeps_each_files_type_and_exact_bytes(self) -> None:
        data = b"\x89PNG\r\n\x1a\nbody\r\n"
        body = (b'--b1\r\nContent-Disposition: form-data; name="name"\r\n\r\nshot.png\r\n'
                b'--b1\r\nContent-Disposition: form-data; name="attachment"; filename="shot.png"'
                b"\r\nContent-Type: image/png; charset=binary\r\n\r\n" + data + b"\r\n"
                b'--b1\r\nContent-Disposition: form-data; name="extra"; filename="x.bin"\r\n\r\n'
                b"xyz\r\n--b1--\r\n")
        form = li.parse_multipart(body, 'multipart/form-data; boundary="b1"')
        self.assertEqual(form["fields"], {"name": "shot.png"})
        first, second = form["files"]
        self.assertEqual((first["field"], first["filename"], first["content_type"], first["data"]),
                         ("attachment", "shot.png", "image/png", data))
        self.assertEqual((first["bytes"], first["sha256"]),
                         (len(data), hashlib.sha256(data).hexdigest()))
        self.assertEqual((second["content_type"], second["data"]), ("", b"xyz"))

    def test_raw_json_parts_keep_each_member_and_item_as_sent(self) -> None:
        self.assertEqual(li.raw_json_parts(' { "a" : [1, 2] ,"b":{"c":"d\\"e"}}\n'),
                         {"a": "[1, 2]", "b": '{"c":"d\\"e"}'})
        self.assertEqual(li.raw_json_parts('[ {"x": 1} , "y" ,3 ]'), ['{"x": 1}', '"y"', "3"])
        self.assertEqual((li.raw_json_parts("{}"), li.raw_json_parts(" [ ] ")), ({}, []))
        for bad in ("", "3", '"text"', '{"a": 1,}', "[1,]", '{"a" 1}', "[1 2]", '{"a": 1} x',
                    "[] x", "{1: 2}", "[1", '{"a": 1'):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                li.raw_json_parts(bad)

    def test_the_turn_context_block_and_its_evidence_lines(self) -> None:
        text = (f"{li.TURN_CONTEXT_OPEN}>\ntime_utc: 2026-12-13T10:00:00Z\nsense: imessage\n"
                f"trust: Family\n{li.TURN_CONTEXT_CLOSE}\nIs it on time?")
        block = li.turn_context_block(text)
        self.assertEqual(block, text[:-len("\nIs it on time?")])
        self.assertEqual(li.evidence_line(block, "time_utc"), "2026-12-13T10:00:00Z")
        self.assertEqual(li.evidence_line(block, "trust"), "Family")
        self.assertIsNone(li.evidence_line(block, "sender"))
        self.assertIsNone(li.evidence_line(None, "sense"))
        self.assertIsNone(li.turn_context_block("Is it on time?"))
        self.assertIsNone(li.turn_context_block(f"{li.TURN_CONTEXT_OPEN}> never closed"))

    def test_first_difference_and_byte_summary(self) -> None:
        self.assertEqual(li.first_difference("same", "same"), "identical")
        self.assertEqual(li.first_difference("abcX", "abcY", 2), "byte 3: b'X' vs b'Y'")
        self.assertEqual(li.first_difference("abc", "abcdef", 2), "byte 3: b'' vs b'de'")
        self.assertEqual(li.first_difference("é", "e"), "byte 0: b'\\xc3\\xa9' vs b'e'")
        self.assertEqual(li.byte_summary(None), "nothing")
        self.assertEqual(li.byte_summary(b"abc"),
                         f"3 bytes, sha256 {hashlib.sha256(b'abc').hexdigest()[:12]}")
        self.assertEqual(li.byte_summary("é"),
                         f"2 bytes, sha256 {hashlib.sha256('é'.encode()).hexdigest()[:12]}")

    def test_the_scorecard_readers(self) -> None:
        card = {"schema": li.SELF_HEALING_SCHEMA, "state_db": "present", "healthy": True,
                "incomplete_turns": {"count": 1, "from_senses": 1, "stuck": 0, "abandoned": 0},
                "unresolved_outbound_sends": {"count": 0, "stuck": 0, "unconfirmed": 0},
                "repeated_habit_failures": {"count": 0, "longest_streak": 0},
                "rejected_webhooks": None, "breaches": ["turn_stuck"],
                "senses": {"imessage": {"ok": True}}}
        self.assertEqual(li.text_values({"a": ["x", {"b": "y"}, 3], "c": None}),
                         [("a[0]", "x"), ("a[1].b", "y")])
        self.assertEqual(li.scorecard_text(card), [])
        self.assertEqual(li.scorecard_text({**card, "note": "Alex asked about trains"}),
                         [("note", "Alex asked about trains")])
        # Only a Mac's scorecard has Apple push's state, so no Linux run of the gate sees it.
        rust = (Path(__file__).parents[2]
                / "crates/ouro-daemon/src/nerves/imessage_health.rs").read_text(encoding="utf-8")
        # The whole enum, attributes too: a rename or a new kind of variant changes what it says.
        *named, unknown = (word.capitalize() for word in li.APPLE_PUSH_WORDS)
        self.assertIn("\n".join(['#[serde(rename_all = "snake_case")]', "pub enum ApplePush {",
                                 *(f"    {name}," for name in named),
                                 "    #[serde(other)]", f"    {unknown},", "}"]), rust)
        for word in li.APPLE_PUSH_WORDS:
            with self.subTest(apple_push=word):
                self.assertEqual(
                    li.scorecard_text({**card, "imessage_probe": {"apple_push": word}}), [])
        for path, text in (("apple_push", "Alex asked about trains"), ("note", "quiet")):
            with self.subTest(path=path):
                self.assertEqual(li.scorecard_text({**card, "imessage_probe": {path: text}}),
                                 [(f"imessage_probe.{path}", text)])
        counts = li.scorecard_counts(card)
        self.assertEqual((counts["incomplete_turns"], counts["turns_from_senses"],
                          counts["rejected_webhooks"], counts["breaches"]),
                         (1, 1, None, ["turn_stuck"]))
        self.assertEqual(set(li.scorecard_counts({}).values()), {None})
        self.assertTrue(li.is_count(0, 0))
        for value in (False, None, 1, 0.0, "0"):
            with self.subTest(value=value):
                self.assertFalse(li.is_count(value, 0))

    def test_parse_scenarios(self) -> None:
        self.assertEqual(li.parse_scenarios(None), list(li.SCENARIO_IDS))
        self.assertEqual(li.parse_scenarios(["all"]), list(li.SCENARIO_IDS))
        self.assertEqual(li.parse_scenarios(["c,a", "A"]), ["A", "C"])
        self.assertEqual(li.parse_scenarios(["h", "g", " b "]), ["B", "G", "H"])
        self.assertEqual(li.parse_scenarios(["k,i", "J"]), ["I", "J", "K"])
        self.assertEqual(li.parse_scenarios(["o,l", "N"]), ["L", "N", "O"])
        self.assertEqual(li.parse_scenarios(["p,o", "R"]), ["O", "P", "R"])
        self.assertEqual(li.parse_scenarios(["r", "P"]), ["P", "R"])
        self.assertEqual(li.parse_scenarios(["u,s", "T"]), ["S", "T", "U"])
        self.assertEqual(li.parse_scenarios(["z,w", "X"]), ["W", "X", "Z"])
        self.assertEqual(li.parse_scenarios(["ad,ab,aa,z,ac"]), ["Z", "AA", "AB", "AC", "AD"])
        self.assertEqual(li.parse_scenarios(["af,ae"]), ["AE", "AF"])
        self.assertIs(li.SCENARIOS["AE"], li.scenario_ae)
        self.assertIs(li.SCENARIOS["AF"], li.scenario_af)
        self.assertIs(li.SCENARIOS["AH"], li.scenario_ah)
        with self.assertRaises(ValueError):
            li.parse_scenarios(["Q"])

    def test_every_scenario_is_registered_titled_and_documented(self) -> None:
        self.assertEqual(list(li.SCENARIOS), list(li.SCENARIO_IDS))
        self.assertEqual(list(li.TITLES), list(li.SCENARIO_IDS))
        readme = (Path(li.__file__).parent / "README.md").read_text()
        for sid in li.SCENARIO_IDS:
            self.assertRegex(readme, rf"\n\| {sid} \| ", f"README has no row for scenario {sid}")
        self.assertIn(li.BUILD_COMMAND, readme)

    def test_the_build_command_builds_every_binary_the_gate_runs(self) -> None:
        for name in li.BINARIES:
            self.assertIn(f"--bin {name}", li.BUILD_COMMAND)

    def test_imessage_turn_keys_follow_the_hosts_scheme(self) -> None:
        self.assertEqual(li.imessage_turn_key("li-b-1"), "imessage:imessage:bb:msg:li-b-1")
        self.assertEqual(li.imessage_reaction_key("li-m-tap-1"),
                         "imessage:imessage:bb:reaction:li-m-tap-1")

    def test_a_heart_tapback_is_a_message_of_its_own_on_the_agents_message(self) -> None:
        loved = li.heart_tapback("t-1", "bb-out-2", "Dinner at 6pm.")
        data = loved["data"]
        self.assertEqual(loved["type"], "new-message")
        self.assertEqual((data["guid"], data["text"], data["isFromMe"]),
                         ("t-1", "Loved “Dinner at 6pm.”", False))
        self.assertEqual((data["associatedMessageGuid"], data["associatedMessageType"],
                          data["associatedMessageText"]), ("p:0/bb-out-2", 2000, "Dinner at 6pm."))
        self.assertEqual((data["handle"], data["chats"]), (
            {"address": li.FRIEND_HANDLE},
            [{"guid": li.CHAT_GUID, "participants": [{"address": li.FRIEND_HANDLE}]}]))
        taken_back = li.heart_tapback("t-2", "bb-out-2", "Dinner at 6pm.", removed=True)["data"]
        self.assertEqual((taken_back["text"], taken_back["associatedMessageType"]),
                         ("Removed a heart from “Dinner at 6pm.”", 3000))
        self.assertEqual(li.friend_message("g-1", "hi")["guid"], "g-1")

    def test_markdown_left_and_the_calls_that_show_the_friend_something(self) -> None:
        self.assertEqual(li.markup_left("### Plan\n**Dinner** is in [Docs](https://x.test)"),
                         ["#", "**", "]("])
        self.assertEqual(li.markup_left("Plan\nDinner is in Docs (https://x.test)"), [])
        calls = [{"method": "GET", "path": "/api/v1/server/info"},
                 {"method": "POST", "path": "/api/v1/message/text"},
                 {"method": "POST", "path": "/api/v1/message/bb-out-1/edit"},
                 {"method": "POST", "path": "/api/v1/message/react"},
                 {"method": "POST", "path": "/api/v1/chat/c-1/typing"},
                 {"method": "DELETE", "path": "/api/v1/chat/c-1/typing"},
                 {"method": "POST", "path": "/api/v1/message/query"},
                 {"method": "GET", "path": "/api/v1/attachment/a-1/download"}]
        self.assertEqual([c["path"] for c in li.reply_calls(calls)],
                         [c["path"] for c in calls[1:6]])
        self.assertEqual(li.reply_calls([]), [])

    def test_chat_writes_distinguish_a_misrouted_answer_and_a_failed_reaction(self) -> None:
        answer = {"method": "POST", "path": "/api/v1/message/text", "status": 200,
                  "body": {"chatGuid": li.CHAT_GUID, "message": "Green."}}
        group = {**answer, "body": {**answer["body"], "chatGuid": "iMessage;+;picnic"}}
        heart = {"method": "POST", "path": "/api/v1/message/react", "status": 401,
                 "body": {"chatGuid": li.CHAT_GUID, "reaction": "love", "selectedMessageGuid": "news"}}
        typing = {"method": "POST", "path": "/api/v1/chat/c-1/typing"}
        self.assertEqual(li.chat_writes([typing, answer, group, heart]), [
            ("text", li.CHAT_GUID, None, "Green.", 200),
            ("text", "iMessage;+;picnic", None, "Green.", 200),
            ("react", li.CHAT_GUID, "news", "love", 401),
        ])
        self.assertTrue(li.only_direct_answers([typing, answer], ["Green."]))
        for calls in ([group], [{**answer, "status": 401}], [answer, group], [answer, heart],
                      [{**answer, "body": {**answer["body"], "selectedMessageGuid": "news"}}]):
            self.assertFalse(li.only_direct_answers(calls, ["Green."]))

    def test_read_jsonl(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "records.jsonl"
            self.assertEqual(li.read_jsonl(path), [])
            path.write_text('{"event": "turnStart"}\n\nnot json\n[2]\n')
            self.assertEqual(li.read_jsonl(path), [{"event": "turnStart"}, "not json", [2]])

    def test_the_hooks_record_what_they_are_handed_and_the_start_hook_adds_the_note(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            hooks = li.lived_in_hooks(Path(tmp))["hooks"]
            self.assertEqual([(h["event"], h["matcher"]) for h in hooks],
                             [("turnStart", "imessage"), ("turnEnd", "imessage")])
            for hook, name, says in ((hooks[0], "turn-start.jsonl", li.HOOK_NOTE + "\n"),
                                     (hooks[1], "turn-end.jsonl", "")):
                action = hook["action"]
                for n in (1, 2):
                    ran = subprocess.run([action["command"], *action["args"]],
                                         input=json.dumps({"n": n}), capture_output=True,
                                         text=True, timeout=10, check=True)
                    self.assertEqual(ran.stdout, says)
                self.assertEqual(li.read_jsonl(Path(tmp) / name), [{"n": 1}, {"n": 2}])

    def test_effect_files_are_found_anywhere_in_the_bundle_but_its_state_and_git(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bundle = Path(tmp)
            for rel, text in (("a.txt", "top"), ("notes/a.txt", "deep"), ("state/a.txt", "x"),
                              (".git/a.txt", "y"), ("b.txt", "other")):
                (bundle / rel).parent.mkdir(parents=True, exist_ok=True)
                (bundle / rel).write_text(text)
            self.assertEqual(li.effect_files(bundle, "a.txt"), ["top", "deep"])

    def test_a_takeover_counts_late_by_the_unrounded_time(self) -> None:
        self.assertTrue(li.finished_within(100.0, 340.0, 240.0))
        # 240.04s rounds to 240.0, and is still late.
        self.assertFalse(li.finished_within(100.0, 340.04, 240.0))
        self.assertFalse(li.finished_within(100.0, 400.0, 240.0))

    def test_one_effect_means_one_run_of_the_tool_in_the_whole_world(self) -> None:
        self.assertTrue(li.one_effect({"first": [], "second": ["run 1 by second-copy"]},
                                      "second-copy"))
        repeated = {"first": [], "second": ["run 1 by second-copy", "run 2 by second-copy"]}
        self.assertFalse(li.one_effect(repeated, "second-copy"), "a repeat on one machine")
        both = {"first": ["run 1 by first-copy"], "second": ["run 1 by second-copy"]}
        self.assertFalse(li.one_effect(both, "second-copy"), "a repeat on the other machine")
        self.assertFalse(li.one_effect({"first": [], "second": []}, "second-copy"), "none at all")

    def test_one_machine_waives_nothing_but_the_copies_line(self) -> None:
        def run(exit: int, *red: str) -> Dict[str, Any]:
            lines = [{"area": "lanes", "ok": True}]
            lines += [{"area": a, "ok": False, "says": "`sync` is off in agent.json, so ..."}
                      for a in red]
            return {"exit": exit, "data": {"lines": lines}}

        self.assertTrue(li.one_machine(run(li.DOCTOR_FINDINGS_EXIT, "copies")))
        self.assertFalse(li.one_machine(run(li.DOCTOR_FINDINGS_EXIT, "copies", "a2a")))
        self.assertFalse(li.one_machine(run(li.DOCTOR_FINDINGS_EXIT)))
        self.assertFalse(li.one_machine(run(0, "copies")))
        self.assertEqual(li.red_lines(run(li.DOCTOR_FINDINGS_EXIT, "copies", "a2a")),
                         ["copies: `sync` is off in agent.json, so ...",
                          "a2a: `sync` is off in agent.json, so ..."])

    def test_extra_senses_are_enabled_only_when_asked(self) -> None:
        self.assertEqual(set(li.agent_json(1)["senses"]), {"cli", "imessage"})
        senses = li.agent_json(1, (li.SECOND_SENSE,))["senses"]
        self.assertEqual(senses[li.SECOND_SENSE], {"enabled": True})
        self.assertEqual(senses["imessage"], {"enabled": True, "port": 1})
        self.assertNotIn(li.A2A_SENSE, senses)
        a2a = li.agent_json(1, a2a_port=4242)["senses"]
        self.assertEqual(a2a[li.A2A_SENSE], {"enabled": True, "listen": "127.0.0.1:4242"})
        self.assertNotIn(li.SECOND_SENSE, a2a)
        with tempfile.TemporaryDirectory() as tmp:
            root = li.write_synthetic_bundle(Path(tmp), 7, extra_senses=(li.SECOND_SENSE,),
                                             a2a_port=4242)
            agent = json.loads((root / "agent.json").read_text())
            self.assertTrue(agent["senses"][li.SECOND_SENSE]["enabled"])
            self.assertEqual(agent["senses"][li.A2A_SENSE]["listen"], "127.0.0.1:4242")

    def test_wait_until(self) -> None:
        self.assertTrue(li.wait_until(lambda: True, 0))
        self.assertFalse(li.wait_until(lambda: False, 0.05, 0.01))

    def test_the_synthetic_bundle_holds_only_invented_data(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = li.write_synthetic_bundle(Path(tmp), 45123)
            self.assertEqual(root.name, "synthetic-slugger.ouro")
            agent = json.loads((root / "agent.json").read_text())
            self.assertEqual(agent["name"], li.AGENT_NAME)
            for lane in ("outward", "inner"):
                self.assertEqual(agent[lane], {"provider": "github-copilot", "model": li.MODEL_ID})
            self.assertEqual(agent["senses"]["imessage"], {"enabled": True, "port": 45123})
            meta = json.loads((root / "bundle-meta.json").read_text())
            self.assertEqual(meta["engine"], "rust-v2")
            friend = json.loads((root / "friends" / f"{li.FRIEND_ID}.json").read_text())
            self.assertEqual(friend["externalIds"],
                             [{"provider": "imessage", "externalId": li.FRIEND_HANDLE},
                          {"provider": "aad", "externalId": li.TEAMS_USER}])
            self.assertFalse((root / "habits").exists())
            for name in ("SOUL", "IDENTITY", "LORE", "TACIT", "ASPIRATIONS"):
                self.assertTrue((root / "psyche" / f"{name}.md").is_file())
            text = "".join(p.read_text() for p in root.rglob("*") if p.is_file())
            for address in re.findall(r"[\w.+-]+@[\w.-]+", text):
                self.assertTrue(address.endswith("example.test"), address)
            self.assertIn("555014", li.FRIEND_HANDLE)  # a number reserved for fiction

    def test_habits_are_written_only_when_asked(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = li.write_synthetic_bundle(Path(tmp), 1, {"lived-in-check.md": li.HABIT_FILE})
            habit = (root / "habits" / "lived-in-check.md").read_text()
            self.assertTrue(habit.startswith("---\ntitle: Lived-in check\ncadence: 1h\n"))
            self.assertIn(li.HABIT_COMMAND, habit)

    def world_with_db(self, script: str) -> li.World:
        """A world whose processes never start, with `script` run against its `ouro.db`."""
        world = li.World("t", li.Context(Path("."))).__enter__()
        self.addCleanup(world.__exit__, None, None, None)
        world.state.mkdir(parents=True, exist_ok=True)
        con = sqlite3.connect(str(world.state / "ouro.db"))
        con.executescript(script)
        con.close()
        return world

    def test_the_habit_turn_status_is_its_latest_run(self) -> None:
        world = self.world_with_db(
            "CREATE TABLE turn_attempts (inbound_key TEXT, status TEXT);"
            "INSERT INTO turn_attempts VALUES ('habit:lived-in-check:1000', 'completed'),"
            " ('habit:lived-in-check:2000', 'pending'), ('habit:other:3000', 'running'),"
            " ('bb:msg:x', 'running');")
        self.assertEqual(world.habit_turn_status(li.HABIT_ID), "pending")
        self.assertIsNone(world.habit_turn_status("never-ran"))
        self.assertIsNone(self.world_with_db("").habit_turn_status(li.HABIT_ID))

    JOURNAL = (
        "CREATE TABLE turn_attempts (inbound_key TEXT, status TEXT, attempts INTEGER);"
        "CREATE TABLE side_effect_journal (idempotency_key TEXT, status TEXT, attempts INTEGER);"
        "INSERT INTO turn_attempts VALUES ('imessage:imessage:bb:msg:li-x-1', 'completed', 1),"
        " ('imessage:imessage:bb:msg:li-x-10', 'running', 2);"
        "INSERT INTO side_effect_journal VALUES"
        " ('out:imessage:imessage:bb:msg:li-x-1:2', 'attempted', 1),"
        " ('out:imessage:imessage:bb:msg:li-x-1:1', 'receipt', 1),"
        " ('out:imessage:imessage:bb:msg:li-x-10:1', 'unknown', 3),"
        " ('notice:imessage:imessage:bb:msg:li-x-1:1:1', 'receipt', 1);")

    def test_a_turns_row_and_its_answer_sends_come_from_the_journal(self) -> None:
        world = self.world_with_db(self.JOURNAL)
        key = li.imessage_turn_key("li-x-1")
        self.assertEqual(world.turn(key), {"status": "completed", "attempts": 1})
        self.assertEqual(world.turn_status(li.imessage_turn_key("li-x-10")), "running")
        self.assertIsNone(world.turn(li.imessage_turn_key("never")))
        self.assertIsNone(world.turn_status(li.imessage_turn_key("never")))
        # Only this turn's answers (not li-x-10's, not notices), in key order.
        self.assertEqual([(s["key"][-2:], s["status"], s["attempts"]) for s in world.answer_sends(key)],
                         [(":1", "receipt", 1), (":2", "attempted", 1)])
        empty = self.world_with_db("")
        self.assertIsNone(empty.turn(key))
        self.assertEqual(empty.answer_sends(key), [])

    def test_why_a_turn_last_failed_comes_from_the_journal(self) -> None:
        key, quiet = li.imessage_turn_key("li-x-1"), li.imessage_turn_key("li-x-2")
        world = self.world_with_db(
            "CREATE TABLE turn_attempts (inbound_key TEXT, status TEXT, attempts INTEGER,"
            " last_error TEXT);"
            f"INSERT INTO turn_attempts VALUES ('{key}', 'pending', 1, 'turn failed: rate limited'),"
            f" ('{quiet}', 'running', 1, NULL);")
        self.assertEqual(world.turn_error(key), "turn failed: rate limited")
        self.assertIsNone(world.turn_error(quiet))
        self.assertIsNone(world.turn_error(li.imessage_turn_key("never")))
        # A journal without the column, or without the table, has no error to give.
        self.assertIsNone(self.world_with_db(self.JOURNAL).turn_error(key))
        self.assertIsNone(self.world_with_db("").turn_error(key))

    def test_what_a_sense_handed_the_daemon_comes_from_the_inbound_journal(self) -> None:
        payload = {"sense_id": "imessage", "key": "k-1", "params": {"content_blocks": []}}
        world = self.world_with_db(
            "CREATE TABLE inbound_journal (idempotency_key TEXT, payload TEXT);"
            f"INSERT INTO inbound_journal VALUES ('k-1', '{json.dumps(payload)}'),"
            " ('k-2', 'not json'), ('k-3', '[1]');")
        self.assertEqual(world.inbound("k-1"), payload)
        for key in ("k-2", "k-3", "never"):
            with self.subTest(key=key):
                self.assertIsNone(world.inbound(key))
        self.assertIsNone(self.world_with_db("").inbound("k-1"))

    def test_an_agent_setting_is_written_into_agent_json(self) -> None:
        world = self.world_with_db("")
        world.set_agent_setting("sync", {"enabled": False})
        agent = json.loads((world.bundle / "agent.json").read_text())
        self.assertEqual(agent["sync"], {"enabled": False})
        self.assertEqual(agent["name"], li.AGENT_NAME)

    def test_a_turn_is_settled_once_the_journal_completes_it(self) -> None:
        world = self.world_with_db(self.JOURNAL)
        self.assertTrue(world.wait_turn_settled(li.imessage_turn_key("li-x-1"), 0))
        started = time.monotonic()
        self.assertFalse(world.wait_turn_settled(li.imessage_turn_key("li-x-10"), 0.2))
        self.assertGreaterEqual(time.monotonic() - started, 0.2)

    def test_habit_receipts_are_this_habits_in_run_order(self) -> None:
        receipts = [{"habit_id": li.HABIT_ID, "ran_at_ms": 2, "outcome": "failed"},
                    {"habit_id": "other", "ran_at_ms": 1, "outcome": "completed"},
                    {"habit_id": li.HABIT_ID, "ran_at_ms": 1, "outcome": "completed"}]
        rows = ", ".join(f"('{json.dumps(r)}')" for r in receipts)
        world = self.world_with_db(f"CREATE TABLE habit_receipts (body TEXT);"
                                   f"INSERT INTO habit_receipts VALUES {rows}, ('not json');")
        self.assertEqual([r["outcome"] for r in world.habit_receipts(li.HABIT_ID)],
                         ["completed", "failed"])
        self.assertEqual(self.world_with_db("").habit_receipts(li.HABIT_ID), [])

    def test_each_mcp_server_is_read_from_either_status_answer(self) -> None:
        pinger = {"name": li.MCP_SERVER, "status": "connected", "connected": True, "restarts": 1}
        other = {"name": "other", "status": "down", "connected": False}
        block = {"servers": [other, pinger], "diagnostics": ["mcpServers.other: down"]}
        cli = {"ok": True, "data": {"daemon_running": True, "mcp_servers": block}}
        api = {"daemon_running": True, "mcp_servers": block}
        for status in (cli, api):
            with self.subTest(status=status):
                self.assertEqual(li.mcp_block(status), block)
                self.assertEqual(li.mcp_server(status), pinger)
                self.assertEqual(li.mcp_server(status, "other"), other)
                self.assertEqual(li.mcp_server(status, "never"), {})
        for junk in (None, [], "down", {"data": None}, {"data": {"mcp_servers": []}},
                     {"mcp_servers": {"servers": "pinger"}}, {"mcp_servers": {"servers": [1, None]}}):
            with self.subTest(junk=junk):
                self.assertEqual(li.mcp_server(junk), {})
        self.assertEqual(li.mcp_block({"data": {"mcp_servers": []}}), {})

    def test_pid_alive_asks_the_system_about_real_process_ids_only(self) -> None:
        self.assertTrue(li.pid_alive(os.getpid()))
        for pid in (None, 0, -1, "1", True, 1.0):
            with self.subTest(pid=pid):
                self.assertFalse(li.pid_alive(pid))
        with mock.patch.object(li.os, "kill", side_effect=ProcessLookupError):
            self.assertFalse(li.pid_alive(12345))
        with mock.patch.object(li.os, "kill", side_effect=PermissionError):
            self.assertTrue(li.pid_alive(12345))

    def test_isolated_env_drops_proxies_and_credentials_and_moves_home(self) -> None:
        fake = {"PATH": "/bin", "HTTPS_PROXY": "http://proxy", "http_proxy": "x",
                "OURO_AGENT": "real", "GITHUB_TOKEN": "t", "XDG_CONFIG_HOME": "/c", "LANG": "C"}
        with mock.patch.dict(os.environ, fake, clear=True):
            env = li.isolated_env(Path("/tmp/home-x"))
        self.assertEqual(env["HOME"], "/tmp/home-x")
        self.assertEqual(env["PATH"], "/bin")
        self.assertEqual(env["LANG"], "C")
        for gone in ("HTTPS_PROXY", "http_proxy", "OURO_AGENT", "GITHUB_TOKEN", "XDG_CONFIG_HOME"):
            self.assertNotIn(gone, env)

    def test_the_world_says_it_goes_without_the_job_a_build_mac_hasnt_got(self) -> None:
        with mock.patch.dict(os.environ, HOUSESITTER_CONFIG="/this/macs/own"), li.World("K", li.Context(Path("."))) as world:
            said = json.loads(Path(world.env["HOUSESITTER_CONFIG"]).read_text())
        self.assertEqual(said, {"fleet": {"kind": "work"}})

    def test_the_world_has_a_photo_pair_without_downloading_it(self) -> None:
        with li.World("R", li.Context(Path("."))) as world:
            for tool in ("ffmpeg", "ffprobe"):
                program = world.home / ".local/bin" / tool
                version = subprocess.check_output([program, "-version"], env=world.env, text=True)
                self.assertRegex(version, rf"^{tool} version 7\.1\b")
                self.assertEqual(subprocess.check_output([program, "input"], env=world.env), b"")
        with li.World("photo", li.Context(Path(".")), stub_ffmpeg=False) as world:
            tools = world.home / ".local/bin"
            self.assertTrue((tools / "whisper-cli").is_file())
            for tool in ("ffmpeg", "ffprobe"):
                self.assertFalse((tools / tool).exists())

    def test_temp_roots_fit_a_unix_socket_path(self) -> None:
        with li.World("t", li.Context(Path("."))) as world:
            sock = world.state / "sense.sock"
            self.assertLessEqual(len(str(sock).encode()), li.MAX_SOCKET_PATH_BYTES)

    def test_the_artifacts_dir_gets_a_copy_of_each_world_without_sockets_or_caches(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "worlds"
            out.mkdir()
            world = li.World("Q", li.Context(Path("."), artifacts_dir=out)).__enter__()
            world.state.mkdir(parents=True, exist_ok=True)
            (world.logs / "ouro-v2.log").write_text("daemon synthetic-slugger stopped\n")
            (world.home / ".cache" / "desk").mkdir(parents=True)
            sock = world.state / "s.sock"
            listener = socket.socket(socket.AF_UNIX)
            try:
                listener.bind(str(sock))
                with mock.patch.object(li, "log") as logged:
                    world.__exit__(None, None, None)
            finally:
                listener.close()
            self.assertFalse(world.root.exists())
            kept = out / "Q"
            logged.assert_called_once_with(f"scenario Q: artifacts copied to {kept}")
            self.assertEqual((kept / "logs" / "ouro-v2.log").read_text(),
                             "daemon synthetic-slugger stopped\n")
            self.assertTrue((kept / "synthetic-slugger.ouro" / "agent.json").is_file())
            self.assertFalse((kept / "synthetic-slugger.ouro" / "state" / "s.sock").exists())
            self.assertFalse((kept / "home" / ".cache").exists())
            recorded = json.loads((kept / "artifacts.json").read_text())
            self.assertEqual(set(recorded), {"bluebubbles", "teams", "model_requests", "quick_questions"})

    def test_a_file_removed_while_a_world_is_copied_is_left_out(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            world, kept = Path(tmp) / "world", Path(tmp) / "kept"
            world.mkdir()
            (world / "kept.txt").write_text("here")
            wal = world / "desk.sqlite-wal"
            wal.write_text("")

            def closing(folder: str, names: list) -> list:
                wal.unlink()
                return []

            shutil.copytree(world, kept, ignore=closing, copy_function=li._copy_if_there)
            self.assertEqual([p.name for p in kept.iterdir()], ["kept.txt"])
            with self.assertRaises(FileNotFoundError):
                li._copy_if_there(str(world / "kept.txt"), str(world / "no-folder" / "x"))

    def test_a_missing_binary_is_named_with_the_build_command(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "ouro-v2").write_text("")
            with self.assertRaises(li.HarnessError) as caught:
                li.resolve_bin_dir(tmp)
        message = str(caught.exception)
        self.assertIn("lacks sense-imessage, sense-ahp, sense-a2a, sense-teams", message)
        self.assertIn(li.BUILD_COMMAND, message)

    def test_the_waiting_line_after_tool_results_is_not_the_person(self) -> None:
        line = "[Ari has waited 3 min for your reply; you last wrote to them 47 s ago.]"
        tool = {"role": "tool", "tool_call_id": "c1", "content": "pong-1"}
        r = li.ModelRequest(1, "/chat/completions",
                            {"messages": [tool, {"role": "user", "content": line}]}, {})
        self.assertEqual((r.final_role(), r.final_text()), ("tool", "pong-1"))
        self.assertTrue(li.when_tool_returns("pong-1")(r))
        said = li.ModelRequest(1, "/chat/completions", {"messages": [
            tool, {"role": "user", "content": "Ari has waited long enough"}]}, {})
        self.assertEqual(said.final_role(), "user")

    def test_tool_results_parse_from_json_or_embedded_json(self) -> None:
        self.assertEqual(li._tool_result('{"exit_code": 0}'), {"exit_code": 0})
        self.assertEqual(li._tool_result('result: {"exit_code": 1} done'), {"exit_code": 1})
        self.assertEqual(li._tool_result("refused")["error"], "refused")

    def test_the_hand_written_habit_note_has_no_frontmatter_and_a_heading(self) -> None:
        self.assertFalse(li.NOTE_HABIT.startswith("---"))
        self.assertEqual(li.NOTE_HABIT.splitlines()[0], f"# {li.NOTE_TITLE}")
        self.assertGreater(len(li.NOTE_HABIT.encode()), len(li.NOTE_HABIT))

    def test_a_bundle_snapshot_tells_what_a_command_wrote(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "state" / "sense-tokens").mkdir(parents=True)
            (root / "state" / "sense-tokens").chmod(0o700)
            token = root / "state" / "sense-tokens" / "imessage.token"
            token.write_text("abc\n")
            token.chmod(0o644)
            (root / "link").symlink_to("state")
            before = li.bundle_snapshot(root)
            self.assertEqual(before["state/sense-tokens"], ("dir", 0o700, None))
            self.assertEqual(before["state/sense-tokens/imessage.token"],
                             ("file", 0o644, hashlib.sha256(b"abc\n").hexdigest()))
            self.assertEqual(before["link"][0], "link")
            self.assertEqual(li.snapshot_changes(before, li.bundle_snapshot(root)), [])
            token.chmod(0o600)
            (root / "state" / "media").mkdir()
            (root / "link").unlink()
            after = li.bundle_snapshot(root)
            self.assertEqual(li.snapshot_changes(before, after),
                             ["link", "state/media", "state/sense-tokens/imessage.token"])
            token.write_text("abd\n")
            token.chmod(0o600)
            self.assertEqual(li.snapshot_changes(after, li.bundle_snapshot(root)),
                             ["state/sense-tokens/imessage.token"])

    def test_same_repairs_holds_exactly_the_wanted_repairs_in_any_order(self) -> None:
        want = [{"code": "a", "path": "x"}, {"code": "b", "path": "y", "mode": "0700"}]
        got = [{"code": "b", "path": "y", "mode": "0700", "action": "create_dir"},
               {"code": "a", "path": "x"}]
        self.assertTrue(li.same_repairs(got, want))
        self.assertTrue(li.same_repairs([], []))
        for bad in (got[:1], got + [{"code": "a", "path": "x"}], [got[0], got[0]],
                    [{**got[0], "mode": "0755"}, got[1]], ["a", "b"], None, {"code": "a"}):
            with self.subTest(bad=bad):
                self.assertFalse(li.same_repairs(bad, want))

    def test_frontmatter_over_a_body_kept_byte_for_byte(self) -> None:
        body = li.NOTE_HABIT.encode()
        block = b"---\ntitle: 'Water the plants'\nstatus: paused\n---\n"
        self.assertEqual(li.frontmatter_over(block + body, body),
                         ["title: 'Water the plants'", "status: paused"])
        self.assertEqual(li.frontmatter_over(b"---\n---\n" + body, body), [])
        for text in (body, block + body[:-1], block + body + b"\n", block[:-1] + body,
                     b"title: x\n---\n" + body, block.replace(b"---\n", b"--\n", 1) + body):
            with self.subTest(text=text):
                self.assertIsNone(li.frontmatter_over(text, body))

    def test_diagnostic_codes_are_read_in_order(self) -> None:
        data = {"diagnostics": [{"code": "state_dir_missing"}, "noise",
                                {"code": "habit_frontmatter_missing", "severity": "warning"}]}
        self.assertEqual(li.diagnostic_codes(data),
                         ["state_dir_missing", "habit_frontmatter_missing"])
        self.assertEqual(li.diagnostic_codes({}), [])
        self.assertEqual(li.diagnostic_codes({"diagnostics": None}), [])

    def test_cli_data_dicts_and_telemetry(self) -> None:
        self.assertEqual(li.cli_data({"ok": True, "data": {"count": 1}}), {"count": 1})
        for out in (None, [], {"data": 3}, {"data": None}, {}):
            with self.subTest(out=out):
                self.assertEqual(li.cli_data(out), {})
        self.assertEqual(li.dicts([{"a": 1}, 2, "x", None, {"b": 2}]), [{"a": 1}, {"b": 2}])
        self.assertEqual(li.dicts({"a": 1}), [])
        self.assertEqual(li.dicts(None), [])
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "sense-a2a.log"
            self.assertEqual(li.telemetry(log, "identity_custody"), [])
            log.write_text('{"name": "identity_custody", "attrs": {"store": "plaintext-file"}}\n'
                           "a line that is not JSON\n"
                           '{"name": "peers_loaded", "attrs": {"count": 0}}\n'
                           '{"name": "identity_custody", "attrs": 3}\n[1]\n')
            self.assertEqual(li.telemetry(log, "identity_custody"), [{"store": "plaintext-file"}, {}])

    def test_a_planted_key_is_new_each_run_and_shaped_like_an_anthropic_key(self) -> None:
        first, second = li.planted_key(), li.planted_key()
        self.assertRegex(first, r"^sk-ant-[0-9a-f]{24}$")
        self.assertNotEqual(first, second)
        self.assertIn("{key}", li.PROMISE_ASK)
        self.assertEqual(li.REDACTED_KEY, "[REDACTED:anthropic]")

    def test_shown_secrets_names_each_secret_a_text_shows(self) -> None:
        secrets = {"control token": "ctl-123", "a2a sense token": "a2a-456", "empty": ""}
        self.assertEqual(li.shown_secrets("ok: ctl-123 and a2a-456", secrets),
                         ["control token", "a2a sense token"])
        self.assertEqual(li.shown_secrets("ctl-12 a2a", secrets), [])
        self.assertEqual(li.shown_secrets("", secrets), [])

    def test_the_session_id_and_the_backup_name_are_the_daemons(self) -> None:
        self.assertEqual(li.IMESSAGE_SESSION, "imessage:iMessage;-;+12025550143")
        self.assertTrue(li.BACKUP_NAME.fullmatch("ouro-20261214T100458.640Z.db"))
        for name in ("ouro-20261214T100458Z.db", "ouro-20261214T100458.640Z.db-wal",
                     "ouro.db", "../ouro-20261214T100458.640Z.db"):
            with self.subTest(name=name):
                self.assertIsNone(li.BACKUP_NAME.fullmatch(name))

    TURN_JOURNALS = (
        "CREATE TABLE turn_attempts (inbound_key TEXT, status TEXT, attempts INTEGER);"
        "CREATE TABLE inbound_journal (idempotency_key TEXT, payload TEXT);"
        "CREATE TABLE side_effect_journal (idempotency_key TEXT, status TEXT);"
        "INSERT INTO turn_attempts VALUES ('k-1', 'completed', 1), ('k-10', 'running', 2);"
        "INSERT INTO inbound_journal VALUES ('k-1', '{}'), ('k-10', '{}'), ('k-10', '{}');"
        "INSERT INTO side_effect_journal VALUES ('out:k-1:2', 'attempted'),"
        " ('out:k-1:1', 'receipt'), ('out:k-10:1', 'unknown'), ('notice:k-1:1', 'receipt');")
    TURN_ROWS = {"k-1": {"turn": ["completed", 1], "inbound": 1, "sends": ["receipt", "attempted"]},
                 "k-10": {"turn": ["running", 2], "inbound": 2, "sends": ["unknown"]},
                 "never": {"turn": None, "inbound": 0, "sends": []}}

    def test_journal_rows_are_a_turns_row_its_messages_and_its_answers_sends(self) -> None:
        con = sqlite3.connect(":memory:")
        con.executescript(self.TURN_JOURNALS)
        for key, rows in self.TURN_ROWS.items():
            with self.subTest(key=key):
                self.assertEqual(li.journal_rows(con, key), rows)
        con.close()
        world = self.world_with_db(self.TURN_JOURNALS)
        self.assertEqual(world.journals(list(self.TURN_ROWS)), self.TURN_ROWS)

    def test_a_snapshot_is_read_read_only_and_left_exactly_as_it_was(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            # A name with a space and a `#`, which a SQLite URI must escape.
            path = Path(tmp) / "copy #1.db"
            con = sqlite3.connect(str(path))
            con.executescript(self.TURN_JOURNALS)
            con.close()
            before = li.sha256_file(path)
            snap = li.read_snapshot(path, list(self.TURN_ROWS))
            self.assertEqual(snap, {"integrity": ["ok"],
                                    "tables": ["inbound_journal", "side_effect_journal",
                                               "turn_attempts"],
                                    "journals": self.TURN_ROWS})
            self.assertEqual(li.sha256_file(path), before)
            self.assertEqual(sorted(p.name for p in Path(tmp).iterdir()), ["copy #1.db"])
            self.assertIn("error", li.read_snapshot(Path(tmp) / "missing.db", ["k-1"]))
            junk = Path(tmp) / "junk.db"
            junk.write_bytes(b"not a database" * 100)
            self.assertIn("error", li.read_snapshot(junk, ["k-1"]))
            empty = Path(tmp) / "empty.db"
            sqlite3.connect(str(empty)).close()
            self.assertIn("no such table", li.read_snapshot(empty, ["k-1"])["error"])

    def test_a_snapshot_counts_the_records_it_is_asked_to(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "copy.db"
            con = sqlite3.connect(str(path))
            con.executescript(self.TURN_JOURNALS)
            con.close()
            snap = li.read_snapshot(path, ["k-1"], ("turn_attempts", "inbound_journal", "habits"))
            self.assertEqual(snap["counts"], {"turn_attempts": 2, "inbound_journal": 3,
                                              "habits": None})
            self.assertEqual(snap["integrity"], ["ok"])
            self.assertEqual(sorted(p.name for p in Path(tmp).iterdir()), ["copy.db"])

    def test_record_counts_are_by_table_with_none_for_one_it_lacks(self) -> None:
        con = sqlite3.connect(":memory:")
        con.executescript(self.TURN_JOURNALS)
        self.assertEqual(li.count_records(con, ("side_effect_journal", "habits")),
                         {"side_effect_journal": 4, "habits": None})
        self.assertEqual(li.count_records(con, ()), {})
        con.close()
        world = self.world_with_db(self.TURN_JOURNALS)
        self.assertEqual(world.record_counts(("turn_attempts", "cares")),
                         {"turn_attempts": 2, "cares": None})

    def test_a_habit_row_and_the_turn_keys_come_from_the_store(self) -> None:
        kept = {"id": "kept-check", "status": "active", "source": "habits/kept-check.md"}
        world = self.world_with_db(
            "CREATE TABLE habits (id TEXT PRIMARY KEY, body TEXT);"
            f"INSERT INTO habits VALUES ('kept-check', '{json.dumps(kept)}'),"
            " ('broken', 'not json'), ('listed', '[1]');"
            "CREATE TABLE turn_attempts (inbound_key TEXT, status TEXT);"
            "INSERT INTO turn_attempts VALUES ('habit:b:2', 'completed'),"
            " ('habit:a:1', 'running');")
        self.assertEqual(world.habit_row("kept-check"), kept)
        for habit in ("broken", "listed", "never"):
            with self.subTest(habit=habit):
                self.assertIsNone(world.habit_row(habit))
        self.assertEqual(world.turn_keys(), ["habit:a:1", "habit:b:2"])
        empty = self.world_with_db("")
        self.assertEqual((empty.habit_row("kept-check"), empty.turn_keys()), (None, []))

    def test_a_habit_note_is_frontmatter_over_a_one_line_ask(self) -> None:
        self.assertEqual(li.habit_note("Paused check", "20s", "paused"),
                         "---\ntitle: Paused check\ncadence: 20s\nstatus: paused\n"
                         "pause_reason: Replaced\npause_until: permanent\n---\n"
                         "Reply with one line saying the paused check ran.\n")
        with tempfile.TemporaryDirectory() as tmp:
            note = li.habit_note("Kept check", li.TICK_CADENCE, "active")
            root = li.write_synthetic_bundle(Path(tmp), 1, {"kept-check.md": note})
            self.assertEqual((root / "habits" / "kept-check.md").read_text(), note)

    def test_a_damaged_page_is_the_tables_own_and_ruins_the_copy(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            for size in (4096, 65536):
                with self.subTest(page_size=size):
                    path = Path(tmp) / f"copy-{size}.db"
                    con = sqlite3.connect(str(path))
                    con.execute(f"PRAGMA page_size = {size}")
                    con.executescript(self.TURN_JOURNALS)
                    con.close()
                    raw = path.read_bytes()
                    page = li.table_page(path, "turn_attempts")
                    self.assertIsInstance(page, int)
                    self.assertGreaterEqual(page, 2)
                    damaged = li.damage_page(raw, page)
                    at = (page - 1) * size
                    self.assertEqual(len(damaged), len(raw))
                    self.assertEqual(damaged[at:at + size], b"\xff" * size)
                    self.assertEqual(damaged[:at] + damaged[at + size:],
                                     raw[:at] + raw[at + size:])
                    bad = Path(tmp) / f"damaged-{size}.db"
                    bad.write_bytes(damaged)
                    snap = li.read_snapshot(bad, ["k-1"])
                    self.assertTrue("error" in snap or snap["integrity"] != ["ok"], snap)
                    for wrong in (0, 1, len(raw) // size + 1):
                        with self.assertRaises(li.HarnessError):
                            li.damage_page(raw, wrong)
            self.assertIsNone(li.table_page(path, "habits"))
            self.assertIsNone(li.table_page(Path(tmp) / "missing.db", "turn_attempts"))
            with self.assertRaises(li.HarnessError):
                li.damage_page(b"not a database" * 10, 2)
            # Finding the page wrote nothing beside the copies.
            self.assertEqual(sorted(p.name for p in Path(tmp).iterdir()),
                             ["copy-4096.db", "copy-65536.db", "damaged-4096.db",
                              "damaged-65536.db"])


class LoopScenarioTests(unittest.TestCase):
    """The AF scorecard must not mistake a bounded fallback or a timeout for a loop stop."""

    def run_case(self, warning: bool = True, stops: bool = True,
                 useful: bool = True, closes: bool = True,
                 useful_status: str = "completed") -> Tuple[li.ScenarioResult, Any]:
        with tempfile.TemporaryDirectory() as tmp:
            world = mock.MagicMock()
            world.__enter__.return_value = world
            world.bundle = Path(tmp)
            with mock.patch.object(li, "LoopbackServer"):
                world.model = li.ModelMock()
            world.daemon.pid = 123
            world.daemon.poll.return_value = None
            world.turn.return_value = {"status": "completed", "attempts": 1}

            def drive(body: Dict[str, Any], timeout: float) -> Any:
                loop = body["inbound_key"] == "li-af-loop"
                count = (51 if stops else 71) if loop else (121 if useful else 100)
                content, role = body["message"], "user"
                for n in range(count):
                    request = li.ModelRequest(n, "/chat/completions", {
                        "messages": [{"role": role, "content": content}]}, {})
                    reply = world.model._pick(request)
                    world.model.requests.append(request)
                    if reply.tool_name == "read_file":
                        content = (world.bundle / reply.tool_args["path"]).read_text()
                        if loop and warning and n >= 2:
                            content += (f"\n[same call {n + 1} times this turn; "
                                        "the result has not changed since the last one]")
                        role = "tool"
                data = {"id": body["inbound_key"], "session": body["session"],
                        "status": ("loop_broken" if stops else "completed")
                        if loop else useful_status,
                        "text": ("50 calls in a row repeated earlier ones and got the same results"
                                 if loop and stops else "NO_REPLY")}
                done = li.SseEvent("done", data, 0)
                stream = mock.Mock(status=200)
                stream.wait_closed.return_value = closes
                stream.last.return_value = done
                stream.named.side_effect = lambda name: [done] if name == "done" else []
                stream.snapshot.return_value = [done]
                return stream

            world.stream_turn.side_effect = drive
            with mock.patch.object(li, "World", return_value=world):
                result = li.scenario_af(li.Context(Path(".")))
            return result, world

    def test_real_warning_and_stop_with_all_useful_results_pass(self) -> None:
        result, _ = self.run_case()
        self.assertTrue(result.passed, result.to_json())

    def test_fallback_completion_is_not_a_no_progress_stop(self) -> None:
        result, _ = self.run_case(stops=False)
        self.assertEqual([c.name for c in result.checks if not c.passed],
                         ["unchanged_work_stops_without_fallback"])

    def test_missing_warning_and_truncated_useful_work_fail_their_checks(self) -> None:
        result, _ = self.run_case(warning=False, useful=False)
        self.assertEqual([c.name for c in result.checks if not c.passed],
                         ["model_sees_repeated_call_warning",
                          "changing_results_keep_going_without_a_step_cap"])

    def test_a_deadline_cancels_each_turn_and_cannot_pass(self) -> None:
        result, world = self.run_case(closes=False)
        self.assertFalse(result.passed)
        self.assertEqual(world.control.call_args_list, [
            mock.call("POST", "/v1/turns/cli:li-af-loop/cancel", {}, timeout=5),
            mock.call("POST", "/v1/turns/cli:li-af-useful/cancel", {}, timeout=5)])

    def test_useful_work_must_complete_not_merely_emit_a_terminal_event(self) -> None:
        for status in ("loop_broken", "timed_out", "budget_exceeded", "cancelled"):
            with self.subTest(status=status):
                result, _ = self.run_case(useful_status=status)
                self.assertEqual([c.name for c in result.checks if not c.passed],
                                 ["changing_results_keep_going_without_a_step_cap"])


class RestartScenarioTests(unittest.TestCase):
    def test_an_update_is_tried_from_the_last_release_and_from_this_build(self) -> None:
        for scenario, start in ((li.scenario_ag, "install_release_before"),
                                (li.scenario_ai, "install_this_build")):
            with self.subTest(start=start), tempfile.TemporaryDirectory() as tmp, \
                    mock.patch.object(li.World, "__init__", return_value=None), \
                    mock.patch.object(li.World, "__enter__", lambda w: w), \
                    mock.patch.object(li.World, "__exit__", return_value=None), \
                    mock.patch.object(li.World, start, side_effect=li.HarnessError(start)), \
                    mock.patch.multiple(li.World, create=True, root=Path(tmp),
                                        bundle=Path(tmp), model=mock.Mock(), bb=mock.Mock()):
                with self.assertRaisesRegex(li.HarnessError, start):
                    scenario(li.Context(Path(tmp)))

    def test_this_build_is_installed_as_a_copy_that_can_be_replaced(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bins, world = Path(tmp) / "built", li.World.__new__(li.World)
            bins.mkdir()
            for name in li.BINARIES:
                (bins / name).write_text("#!/bin/sh\necho ouro-v2 v2-test\n")
                (bins / name).chmod(0o755)
            world.root, world.ctx, world._run = Path(tmp), li.Context(bins), mock.Mock()
            world._run.mkdir.side_effect = lambda path: path.mkdir()
            self.assertEqual(world.install_this_build(), "ouro-v2 v2-test")
            self.assertEqual(world._bin("ouro-v2"), str(Path(tmp) / "bin" / "ouro-v2"))
            before = {n: Path(world._bin(n)).stat().st_ino for n in li.BINARIES}
            world.stage_this_build()
            world.install_staged()
            for name in li.BINARIES:
                self.assertNotEqual(Path(world._bin(name)).stat().st_ino, before[name])
                self.assertTrue((bins / name).is_file())

    def test_a_reminder_is_not_a_second_run_but_a_repeated_question_is(self) -> None:
        ask = "Which pier did you say?"
        for repeated in (False, True):
            with self.subTest(repeated=repeated):
                world = mock.MagicMock()
                world.__enter__.return_value = world
                with mock.patch.object(li, "LoopbackServer"):
                    world.model = li.ModelMock()
                texts = [ask, f'No word yet where they wrote it: "{ask}"\nDo I need a ticket?']
                if repeated:
                    texts.append(ask)
                world.model.requests = [
                    li.ModelRequest(n, "/chat/completions",
                                    {"messages": [{"role": "user", "content": text}]}, {})
                    for n, text in enumerate(texts)
                ]
                world.log_tail.return_value = "listening on ws://127.0.0.1:1234"
                world.deliver.return_value = 503
                world.bb.text_sends_of.return_value = [True]
                world.bb.agent_bubbles_with.return_value = [True]
                world.answer_sends.return_value = [{"status": "receipt", "attempts": 1}]
                world.sense.pid, world.second.pid, world.daemon.pid = 1, 2, 3
                launchd = mock.MagicMock()
                launchd.DAEMON = "daemon"
                launchd.restart.side_effect = lambda: (launchd.while_down() or 0, "")
                with mock.patch.object(li, "World", return_value=world), \
                        mock.patch.object(li, "StandInLaunchd", return_value=launchd), \
                        mock.patch.object(li, "WebSocket"), \
                        mock.patch.object(li, "wait_until", side_effect=lambda fn, _: fn()), \
                        mock.patch.object(li.time, "sleep"), mock.patch.object(li.os, "utime"):
                    result = li.scenario_ah(li.Context(Path(".")))
                [check] = [c for c in result.checks
                           if c.name == "a_message_sent_meanwhile_was_answered_once"]
                self.assertEqual(check.passed, not repeated, check.detail)


class TurnStreamTests(unittest.TestCase):
    """Scenario X's reader of the Control API's turn stream, against a stand-in that writes the
    stream a piece at a time."""

    def serve(self, status: int, pieces: List[bytes],
              pause: float = 0.0) -> Tuple[str, List[Dict[str, Any]]]:
        """Answers each POST with `status` and `pieces`, each sent on its own `pause` seconds
        after the last, then closes. Returns its address and what each request carried."""
        seen: List[Dict[str, Any]] = []

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args: Any) -> None:
                pass

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length") or 0)
                seen.append({"path": self.path, "auth": self.headers.get("Authorization"),
                             "accept": self.headers.get("Accept"),
                             "body": json.loads(self.rfile.read(length))})
                self.send_response(status)
                self.send_header("Content-Type", "text/event-stream" if status == 200
                                 else "application/json")
                self.send_header("Connection", "close")
                self.end_headers()
                for n, piece in enumerate(pieces):
                    if n:
                        time.sleep(pause)
                    self.wfile.write(piece)
                    self.wfile.flush()
                self.close_connection = True

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        return f"127.0.0.1:{server.server_address[1]}", seen

    def test_parse_sse_splits_off_whole_events_and_keeps_the_rest(self) -> None:
        raw = (b'event: delta\ndata: {"text": "a"}\n\n'
               b": still working\n\n"
               b"data: one\r\ndata: two\r\n\r\n"
               b'event: done\ndata:{"ok":true}\n\n'
               b"event: empty\n\n"
               b'event: delta\ndata: {"te')
        self.assertEqual(li.parse_sse(raw), (
            [("delta", '{"text": "a"}'), ("message", "one\ntwo"), ("done", '{"ok":true}')],
            b'event: delta\ndata: {"te', 1))
        self.assertEqual(li.parse_sse(b""), ([], b"", 0))
        # A CRLF split between two reads ends the event once the next read joins the rest.
        self.assertEqual(li.parse_sse(b"data: x\r\n\r"), ([], b"data: x\n\r", 0))
        self.assertEqual(li.parse_sse(b"data: x\n\r" + b"\n"), ([("message", "x")], b"", 0))

    def test_each_event_is_read_as_it_arrives_with_when_it_came(self) -> None:
        addr, seen = self.serve(200, [b'event: delta\ndata: {"text": "The 12:40 "}\n\n',
                                      b": still working\n\n",
                                      b'event: delta\ndata: {"text": "it is."}\n\n',
                                      b'event: done\ndata: {"text": "The 12:40 it is."}\n\n'],
                                pause=0.3)
        stream = li.TurnStream(addr, "tok", {"session": "s", "message": "Which train?"})
        self.assertEqual((stream.status, stream.content_type), (200, "text/event-stream"))
        self.assertTrue(stream.wait_for("delta", 5))
        self.assertFalse(stream.closed.is_set(), "the first delta came only at the end")
        self.assertTrue(stream.wait_closed(5))
        self.assertEqual([e.name for e in stream.snapshot()], ["delta", "delta", "done"])
        self.assertEqual(stream.text(), "The 12:40 it is.")
        last = stream.last()
        self.assertEqual(last.data if last else None, {"text": "The 12:40 it is."})
        deltas = stream.named("delta")
        self.assertGreaterEqual(deltas[1].at - deltas[0].at, 0.5)
        self.assertGreaterEqual(stream.closed_at or 0, last.at if last else 1e18)
        self.assertEqual((stream.comments, stream.unfinished, stream.refusal, stream.failure),
                         (1, b"", None, None))
        self.assertEqual(seen, [{"path": "/v1/turns/stream", "auth": "Bearer tok",
                                 "accept": "text/event-stream",
                                 "body": {"session": "s", "message": "Which train?"}}])
        self.assertFalse(stream.wait_for("tool_start", 0.1))

    def test_a_refusal_is_kept_with_its_body_and_no_events(self) -> None:
        for status, body, refusal in ((404, b'{"ok": false, "error": {"code": "not_found"}}',
                                       {"ok": False, "error": {"code": "not_found"}}),
                                      (401, b"no", "no")):
            with self.subTest(status=status):
                addr, _ = self.serve(status, [body])
                stream = li.TurnStream(addr, "tok", {"session": "s"})
                self.assertTrue(stream.wait_closed(5))
                self.assertEqual((stream.status, stream.refusal, stream.snapshot()),
                                 (status, refusal, []))
                self.assertFalse(stream.wait_for("delta", 0.1))
                self.assertIsNone(stream.last())

    def test_a_stream_cut_mid_event_keeps_the_whole_ones_and_the_rest_unfinished(self) -> None:
        addr, _ = self.serve(200, [b'event: delta\ndata: {"text": "a"}\n\n',
                                   b'event: delta\ndata: {"te'], pause=0.1)
        stream = li.TurnStream(addr, "tok", {"session": "s"})
        self.assertTrue(stream.wait_closed(5))
        self.assertEqual(stream.text(), "a")
        self.assertEqual(stream.unfinished, b'event: delta\ndata: {"te')
        self.assertEqual(stream.named("done"), [])

    def test_a_world_streams_a_turn_with_its_daemons_address_and_token(self) -> None:
        addr, seen = self.serve(200, [b'event: done\ndata: {"text": "hi"}\n\n'])
        world = li.World("t", li.Context(Path("."))).__enter__()
        self.addCleanup(world.__exit__, None, None, None)
        with self.assertRaises(OSError):
            world.stream_turn({"session": "s"})
        world.state.mkdir(parents=True, exist_ok=True)
        (world.state / "daemon.json").write_text(json.dumps({"addr": addr, "token": "t-1"}))
        stream = world.stream_turn({"session": "s", "message": "hi"})
        self.assertTrue(stream.wait_closed(5))
        self.assertEqual([e.data for e in stream.named("done")], [{"text": "hi"}])
        self.assertEqual(seen[0]["auth"], "Bearer t-1")


class TeamsMockTests(unittest.TestCase):
    def setUp(self) -> None:
        self.teams = li.TeamsMock()
        self.teams.start()
        self.addCleanup(self.teams.stop)

    def post(self, kind: str, text: str, **info: Any) -> Any:
        activity: Dict[str, Any] = {"type": kind, "text": text}
        if info:
            activity["entities"] = [{"type": "streaminfo", **info}]
        return li.http_request(
            "POST", f"{self.teams.url}/v3/conversations/{li.TEAMS_CHAT}/activities", activity)

    def test_a_stream_grows_one_message_and_closes_it(self) -> None:
        _, opened = self.post("typing", "On", streamType="streaming", streamSequence=1)
        sid = opened["id"]
        self.assertEqual(self.teams.on_screen(), [("agent", "On", True)])
        more = {"streamType": "streaming", "streamId": sid}
        self.assertEqual(self.post("typing", "On it", streamSequence=2, **more)[0], 201)
        for text, number in (("Off", 3), ("On it now", 5)):
            self.assertEqual(self.post("typing", text, streamSequence=number, **more)[0], 403)
        final = {"streamType": "final", "streamId": sid}
        self.assertEqual(self.post("message", "On it.", **final)[0], 201)
        self.assertEqual(self.post("message", "On it.", **final)[0], 403)
        self.assertEqual(self.post("typing", "Hm", streamType="streaming", streamSequence=2)[0], 403)
        self.assertEqual(self.post("typing", "Hm", **final)[0], 403)
        self.assertEqual(self.post("message", "Hm", streamType="final", streamId="gone")[0], 403)
        self.assertEqual(self.teams.on_screen(), [("agent", "On it.", False)])
        self.assertEqual(self.teams.chat[0].seen, ["On", "On it", "On it."])
        self.assertEqual(len(self.teams.refused), 6)

    def test_messages_typing_and_edits(self) -> None:
        self.teams.activity("m1", "hi")
        self.post("typing", "")
        _, sent = self.post("message", "Hello")
        path = f"{self.teams.url}/v3/conversations/{li.TEAMS_CHAT}/activities/{sent['id']}"
        self.assertEqual(li.http_request("PUT", path, {"text": "Hello!"})[0], 201)
        self.assertEqual(self.teams.on_screen(),
                         [("person", "hi", False), ("agent", "Hello!", False)])
        self.assertEqual(li.http_request("GET", f"{self.teams.url}/elsewhere")[0], 404)

    def test_its_tokens_verify_with_the_key_it_publishes(self) -> None:
        def decode(part: str) -> bytes:
            return base64.urlsafe_b64decode(part + "=" * (-len(part) % 4))

        _, meta = li.http_request("GET", f"{self.teams.url}/openid")
        _, keys = li.http_request("GET", meta["jwks_uri"])
        head, body, signature = self.teams.bearer().split(" ")[1].split(".")
        self.assertEqual(json.loads(decode(body))["aud"], li.TEAMS_APP_ID)
        n = int.from_bytes(decode(keys["keys"][0]["n"]), "big")
        opened = pow(int.from_bytes(decode(signature), "big"), 65537, n)
        digest = hashlib.sha256(f"{head}.{body}".encode()).digest()
        self.assertEqual(opened.to_bytes(128, "big")[-32:], digest)
        self.assertEqual(li.http_request("POST", f"{self.teams.url}/token")[1]["expires_in"], 3600)

    def test_a_reply_can_speak_and_then_call_a_tool(self) -> None:
        events = li.completion_events(li.Reply(chunks=["a", "b"], tool_name="t"), "r")
        deltas = [e["choices"][0]["delta"] for e in events if e["choices"]]
        self.assertEqual([d.get("content") for d in deltas], ["a", "b", None, None])
        self.assertEqual(deltas[2]["tool_calls"][0]["function"]["name"], "t")
        self.assertEqual(events[-2]["choices"][0]["finish_reason"], "tool_calls")


class McpServerTests(unittest.TestCase):
    """Scenario P's synthetic MCP server, run as a real process the way ouro-v2 runs it."""

    def start(self, entry: Dict[str, Any]) -> "subprocess.Popen[str]":
        proc = subprocess.Popen([entry["command"], *entry["args"]], stdin=subprocess.PIPE,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

        def stop() -> None:
            if proc.poll() is None:
                proc.kill()
            for stream in (proc.stdin, proc.stdout, proc.stderr):
                try:
                    stream.close()
                except OSError:
                    pass
            proc.wait(10)

        self.addCleanup(stop)
        return proc

    def call(self, proc: "subprocess.Popen[str]", rid: int, method: str,
             params: Optional[Dict[str, Any]] = None) -> Dict[str, Any]:
        message = {"jsonrpc": "2.0", "id": rid, "method": method,
                   **({"params": params} if params is not None else {})}
        proc.stdin.write(json.dumps(message) + "\n")
        proc.stdin.flush()
        return json.loads(proc.stdout.readline())

    def handshake(self, proc: "subprocess.Popen[str]") -> Dict[str, Any]:
        answer = self.call(proc, 1, "initialize", {"protocolVersion": "2025-03-26",
                                                   "capabilities": {},
                                                   "clientInfo": {"name": "t", "version": "0"}})
        proc.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"})
                         + "\n")
        return answer

    def test_its_first_start_answers_one_call_then_crashes_and_the_next_keeps_going(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            here = Path(tmp) / "mcp"
            entry = li.write_mcp_server(here)
            self.assertEqual(entry, {"command": sys.executable,
                                     "args": ["-I", str(here / "pinger.py"), str(here),
                                              str(li.MCP_CRASH_CODE)]})
            first = self.start(entry)
            init = self.handshake(first)["result"]
            self.assertEqual(init["protocolVersion"], "2025-03-26")
            self.assertEqual(init["capabilities"], {"tools": {}})
            [tool] = self.call(first, 2, "tools/list")["result"]["tools"]
            self.assertEqual(tool["name"], "ping")
            self.assertEqual(tool["annotations"], {"readOnlyHint": True})
            self.assertEqual(self.call(first, 3, "ping"), {"jsonrpc": "2.0", "id": 3, "result": {}})
            self.assertEqual(self.call(first, 4, "resources/list")["error"]["code"], -32601)
            first.stdin.write("not json\n")
            pong = self.call(first, 5, "tools/call", {"name": "ping", "arguments": {}})
            self.assertEqual(pong["result"], {"content": [{"type": "text", "text": "pong-1"}],
                                              "isError": False})
            self.assertEqual(first.wait(10), li.MCP_CRASH_CODE)
            self.assertEqual(first.stderr.read(),
                             "lived-in pinger: start 1 crashing after its first call\n")
            second = self.start(entry)
            self.handshake(second)
            pong = self.call(second, 2, "tools/call", {"name": "ping", "arguments": {}})
            self.assertEqual(pong["result"]["content"], [{"type": "text", "text": "pong-2"}])
            self.assertIsNone(second.poll())
            second.stdin.close()
            self.assertEqual(second.wait(10), 0)
            events = li.read_jsonl(here / "events.jsonl")
            self.assertEqual([(e["event"], e["n"]) for e in events],
                             [("start", 1), ("initialize", 1), ("call", 1), ("exit", 1),
                              ("start", 2), ("initialize", 2), ("call", 2), ("stdin_closed", 2)])
            self.assertEqual([(e["pid"], e["ppid"]) for e in events if e["event"] == "start"],
                             [(first.pid, os.getpid()), (second.pid, os.getpid())])
            self.assertEqual([e["answer"] for e in events if e["event"] == "call"],
                             ["pong-1", "pong-2"])
            self.assertEqual(events[3]["code"], li.MCP_CRASH_CODE)


class _WebhookCatcher:
    """Answers every webhook it is posted: 401 when its secret starts with `stale`."""

    def __init__(self) -> None:
        self.seen: List[Tuple[str, Any]] = []

    def handle(self, h: Any, method: str) -> None:
        self.seen.append((h.path, json.loads(li.read_request_body(h))))
        h.send_json(401 if "secret=stale" in h.path else 200, {})


class WorldDoorTests(unittest.TestCase):
    def world(self, script: str = "") -> li.World:
        """A world whose processes never start; its `ouro-v2` is the shell `script`."""
        bin_dir = tempfile.TemporaryDirectory()
        self.addCleanup(bin_dir.cleanup)
        fake = Path(bin_dir.name) / "ouro-v2"
        fake.write_text("#!/bin/sh\n" + script)
        fake.chmod(0o755)
        world = li.World("t", li.Context(Path(bin_dir.name))).__enter__()
        self.addCleanup(world.__exit__, None, None, None)
        return world

    def test_run_cli_runs_ouro_v2_on_the_worlds_bundle_and_reads_its_json(self) -> None:
        world = self.world('printf \'{"args": "%s", "home": "%s"}\\n\' "$*" "$HOME"\n')
        code, parsed, text = world.run_cli("doctor", "--json")
        self.assertEqual(code, 0)
        self.assertEqual(parsed, {"args": f"--bundle {world.bundle} doctor --json",
                                  "home": str(world.home)})
        self.assertEqual(json.loads(text), parsed)
        self.assertEqual((world.logs / "ouro-v2-cli.log").read_text(),
                         f"$ ouro-v2 --bundle <bundle> doctor --json\n{text}[exit 0]\n")

    def test_stop_sense_waits_until_the_daemon_counts_the_sense_gone(self) -> None:
        world = self.world()
        running = mock.Mock(**{"poll.return_value": None})
        with mock.patch.object(world, "daemon", running), \
                mock.patch.object(world, "sense_connected",
                                  side_effect=[True, None, False]) as connected:
            world.sense = mock.Mock()
            world.stop_sense()
            self.assertIsNone(world.sense)
            self.assertEqual(connected.call_count, 3)
            world.sense = mock.Mock()
            world.stop_sense(wait=False)
            self.assertEqual(connected.call_count, 3)

    def test_run_cli_hands_back_other_output_and_logs_each_run(self) -> None:
        world = self.world('echo "no problems found"\necho "warning: x" >&2\nexit 3\n')
        self.assertEqual(world.run_cli("doctor"), (3, None, "no problems found\n"))
        self.assertEqual(world.run_cli("status")[0], 3)
        log = (world.logs / "ouro-v2-cli.log").read_text()
        self.assertEqual(log.count("warning: x\n[exit 3]\n"), 2)
        self.assertIn("$ ouro-v2 --bundle <bundle> status\n", log)
        self.assertNotIn(str(world.bundle), log)

    def test_a_command_that_never_finishes_is_a_harness_error(self) -> None:
        world = self.world("exec sleep 5\n")
        started = time.monotonic()
        with self.assertRaises(li.HarnessError) as caught:
            world.run_cli("doctor", "--json", timeout=0.2)
        self.assertLess(time.monotonic() - started, 4)
        self.assertEqual(str(caught.exception),
                         "`ouro-v2 --bundle <bundle> doctor --json` did not finish within 0.2s")

    def test_the_doctor_run_reads_its_data_and_scorecard(self) -> None:
        card = {"schema": li.SELF_HEALING_SCHEMA, "healthy": True}
        out = json.dumps({"ok": True, "data": {"ok": True, "self_healing": card}})
        run = li._doctor(self.world(f"cat <<'EOF'\n{out}\nEOF\n"))
        self.assertEqual((run["exit"], run["card"], run["data"]["ok"]), (0, card, True))
        self.assertEqual(run["text"], out + "\n")
        self.assertGreaterEqual(run["seconds"], 0)
        for script in ("echo oops\n", "echo '{\"data\": 3}'\n",
                       "echo '{\"data\": {\"self_healing\": []}}'\n"):
            with self.subTest(script=script):
                run = li._doctor(self.world(script))
                self.assertEqual(run["card"], {})
        self.assertEqual(li._doctor(self.world("echo '{\"data\": 3}'\n"))["data"], {})

    def test_the_doctor_fix_run_reads_its_answer_and_its_fix(self) -> None:
        fix = {"dry_run": True, "writes": 0, "planned": [{"code": "state_dir_missing"}]}
        out = json.dumps({"state": "planned", "args": "@", "data": {"ok": True, "fix": fix}})
        world = self.world(f"cat <<'EOF' | sed \"s|@|$*|\"\n{out}\nEOF\n")
        run = li._doctor_fix(world, "--dry-run")
        self.assertEqual((run["exit"], run["fix"], run["out"]["state"]), (0, fix, "planned"))
        self.assertEqual(run["out"]["args"], f"--bundle {world.bundle} doctor --fix --dry-run --json")
        self.assertEqual(run["data"]["ok"], True)
        for script in ("echo oops\n", "echo '{\"data\": 3}'\n", "echo '[1]'\n",
                       "echo '{\"data\": {\"fix\": []}}'\n"):
            with self.subTest(script=script):
                run = li._doctor_fix(self.world(script))
                self.assertEqual(run["fix"], {})
        self.assertEqual(li._doctor_fix(self.world("echo '[1]'\n"))["out"], {})

    def test_webhooks_carry_the_worlds_secret_unless_given_an_old_one(self) -> None:
        world = self.world()
        catcher = _WebhookCatcher()
        server = li.LoopbackServer(catcher)
        server.start()
        self.addCleanup(server.stop)
        world.webhook_port = server.port
        world.webhooks["g-1"] = {"type": "new-message", "data": {"guid": "g-1"}}
        self.assertEqual(world.redeliver("g-1"), 200)
        self.assertEqual(world.post_webhook({"type": "x"}, "stale-1"), 401)
        self.assertEqual(world.webhook_answer({"type": "y"}), (200, {}))
        self.assertEqual(catcher.seen, [
            (f"/bluebubbles-webhook?secret={world.webhook_secret}", world.webhooks["g-1"]),
            ("/bluebubbles-webhook?secret=stale-1", {"type": "x"}),
            (f"/bluebubbles-webhook?secret={world.webhook_secret}", {"type": "y"})])



class _HealthCatcher:
    """Answers `GET /health` like sense-a2a: 403 to a request that came through a proxy."""

    def __init__(self) -> None:
        self.seen: List[Tuple[str, str, Optional[str]]] = []

    def handle(self, h: Any, method: str) -> None:
        proxied = h.headers.get("X-Forwarded-For")
        self.seen.append((method, h.path, proxied))
        h.send_json(403 if proxied else 200, {"ok": not proxied})


class _Security:
    """Stands in for macOS's `security`: records each call and answers from `answers`, keyed by
    the subcommand (exit 0 with no output otherwise)."""

    def __init__(self, **answers: Tuple[int, str, str]) -> None:
        self.answers = {name.replace("_", "-"): answer for name, answer in answers.items()}
        self.calls: List[Tuple[str, ...]] = []

    def __call__(self, *args: str) -> Tuple[int, str, str]:
        self.calls.append(args)
        return self.answers.get(args[0], (0, "", ""))


class A2aWorldTests(unittest.TestCase):
    """Scenario U's doors into a world: sense-a2a's key store, its start and its listener."""

    def world(self, a2a: bool = True, sense_a2a: str = "exec /bin/sleep 30\n") -> li.World:
        """A world whose daemon never starts; its `sense-a2a` is the shell `sense_a2a`."""
        bin_dir = tempfile.TemporaryDirectory()
        self.addCleanup(bin_dir.cleanup)
        fake = Path(bin_dir.name) / "sense-a2a"
        fake.write_text("#!/bin/sh\n" + sense_a2a)
        fake.chmod(0o755)
        world = li.World("t", li.Context(Path(bin_dir.name)), a2a=a2a).__enter__()
        self.addCleanup(world.__exit__, None, None, None)
        return world

    def mint_token(self, world: li.World) -> Path:
        tokens = world.state / "sense-tokens"
        tokens.mkdir(parents=True, exist_ok=True)
        token = tokens / f"{li.A2A_SENSE}.token"
        token.write_text("a2a-token\n")
        return token

    def test_a_world_lists_every_secret_it_holds(self) -> None:
        world = self.world()
        self.assertEqual(json.loads(world.credential_file.read_text())["token"], li.PROVIDER_TOKEN)
        found = world.secrets()
        self.assertEqual(set(found), {"BlueBubbles password", "webhook secret", "provider token"})
        self.assertTrue(found["BlueBubbles password"].startswith("bb-pass-"))
        self.assertEqual(found["webhook secret"], world.webhook_secret)
        self.mint_token(world)
        (world.state / "sense-tokens" / "imessage.token").write_text("imessage-token\n")
        (world.state / "sense-tokens" / "README").write_text("not a token")
        (world.state / "daemon.json").write_text(json.dumps({"token": "control-token", "pid": 1}))
        found = world.secrets()
        self.assertEqual({name: found[name] for name in found if name.endswith(" token")},
                         {"provider token": li.PROVIDER_TOKEN, "control token": "control-token",
                          "a2a sense token": "a2a-token", "imessage sense token": "imessage-token"})

    def test_off_macos_the_key_store_is_a_key_folder_with_no_secret_tool(self) -> None:
        world = self.world()
        with mock.patch.object(li.sys, "platform", "linux"):
            flags, env = world.a2a_key_store()
        self.assertEqual(flags, ["--plaintext-key-dir", str(world.a2a_key_dir)])
        self.assertEqual(env["HOME"], str(world.home))
        self.assertEqual(env["PATH"], str(world.root / "no-keychain-tools"))
        self.assertEqual(list(Path(env["PATH"]).iterdir()), [])
        self.assertIsNone(shutil.which("secret-tool", path=env["PATH"]))
        self.assertNotEqual(world.env["PATH"], env["PATH"])
        self.assertIsNone(world.keychain)

    def test_on_macos_the_key_store_is_the_worlds_own_keychain(self) -> None:
        world = self.world()
        with mock.patch.object(li.sys, "platform", "darwin"), \
                mock.patch.object(world, "make_keychain") as made:
            flags, env = world.a2a_key_store()
        made.assert_called_once_with()
        self.assertEqual(flags, ["--keychain-service", li.A2A_KEYCHAIN_SERVICE])
        self.assertIs(env, world.env)

    def test_security_runs_in_the_worlds_environment(self) -> None:
        world = self.world()
        fake = world.root / "security"
        fake.write_text('#!/bin/sh\necho "  $HOME $*  "\necho " no such keychain " >&2\nexit 7\n')
        fake.chmod(0o755)
        with mock.patch.object(li, "SECURITY", str(fake)):
            self.assertEqual(world.security("default-keychain"),
                             (7, f"{world.home} default-keychain", "no such keychain"))

    def test_the_keychain_is_made_in_the_worlds_home_and_deleted_after(self) -> None:
        world = self.world()
        path = world.home / "Library" / "Keychains" / "login.keychain-db"
        security = _Security(default_keychain=(0, f'"{path}"', ""))
        with mock.patch.object(world, "security", security):
            world.make_keychain()
            world.make_keychain()
            self.assertEqual(world.keychain, path)
            self.assertTrue(path.parent.is_dir())
            [create, settings, default] = security.calls
            self.assertEqual((create[0], create[1], create[3]), ("create-keychain", "-p", str(path)))
            self.assertRegex(create[2], r"^[0-9a-f]{32}$")
            self.assertEqual(settings, ("set-keychain-settings", str(path)))
            self.assertEqual(default, ("default-keychain",))
            world.delete_keychain()
            world.delete_keychain()
        self.assertEqual(security.calls[3:], [("delete-keychain", str(path))])
        self.assertIsNone(world.keychain)

    def test_the_keychain_is_used_only_when_it_is_the_worlds_default(self) -> None:
        cases = {
            "another": (dict(default_keychain=(0, '"/Users/someone/Library/Keychains/'
                                                  'login.keychain-db"', "")),
                        "it names '/Users/someone/Library/Keychains/login.keychain-db'"),
            "none": (dict(default_keychain=(50, "", "A default keychain could not be found.")),
                     "it names 'A default keychain could not be found.'"),
            "settings": (dict(set_keychain_settings=(1, "", "not allowed")),
                         "could not keep the world's keychain unlocked (security exit 1): "
                         "not allowed"),
        }
        for name, (answers, says) in cases.items():
            with self.subTest(name=name):
                world = self.world()
                path = world.home / "Library" / "Keychains" / "login.keychain-db"
                security = _Security(**answers)
                with mock.patch.object(world, "security", security):
                    with self.assertRaises(li.HarnessError) as caught:
                        world.make_keychain()
                    self.assertIn(says, str(caught.exception))
                    # What it made is the world's, so it is deleted all the same.
                    self.assertEqual(world.keychain, path)
                    world.delete_keychain()
                self.assertEqual(security.calls[-1], ("delete-keychain", str(path)))
        world = self.world()
        security = _Security(create_keychain=(48, "", "A keychain with the same name already "
                                                       "exists."))
        with mock.patch.object(world, "security", security):
            with self.assertRaises(li.HarnessError) as caught:
                world.make_keychain()
        self.assertEqual(str(caught.exception), "could not make the world's keychain (security "
                                                "exit 48): A keychain with the same name "
                                                "already exists.")
        self.assertIsNone(world.keychain)
        self.assertEqual(len(security.calls), 1)

    def test_the_seed_is_read_from_the_worlds_store(self) -> None:
        world = self.world()
        self.assertIsNone(world.a2a_seed())
        world._run.mkdir(world.a2a_key_dir)
        key = world.a2a_key_dir / f"{li.AGENT_NAME}.json"
        key.write_text(json.dumps({"version": 1, "did": "did:key:z6Mk", "seed": "c2VlZA"}))
        self.assertEqual(world.a2a_seed(), "c2VlZA")
        for text in ("not json", "[1]", '{"seed": ""}', '{"seed": 3}', "{}"):
            with self.subTest(text=text):
                key.write_text(text)
                self.assertIsNone(world.a2a_seed())
        world.keychain = world.home / "Library" / "Keychains" / "login.keychain-db"
        security = _Security(find_generic_password=(0, "c2VlZA", ""))
        with mock.patch.object(world, "security", security):
            self.assertEqual(world.a2a_seed(), "c2VlZA")
            security.answers["find-generic-password"] = (44, "", "could not be found")
            self.assertIsNone(world.a2a_seed())
            world.delete_keychain()
        self.assertEqual(security.calls[0], ("find-generic-password", "-s",
                                             li.A2A_KEYCHAIN_SERVICE, "-a", li.AGENT_NAME, "-w"))

    def test_sense_a2a_needs_its_port_and_its_token(self) -> None:
        with self.assertRaisesRegex(li.HarnessError, "agent.json has no a2a sense"):
            self.world(a2a=False).start_a2a_sense()
        self.assertIsNone(self.world(a2a=False).a2a_port)
        with self.assertRaisesRegex(li.HarnessError, "did not mint the a2a sense token"):
            self.world().start_a2a_sense()

    def test_sense_a2a_starts_on_the_worlds_socket_port_and_key_store(self) -> None:
        world = self.world(sense_a2a='{ printf "%s\\n" "$@"; printf "PATH=%s\\nHOME=%s\\nEND\\n" '
                                     '"$PATH" "$HOME"; } > "$0.seen"\nexec /bin/sleep 30\n')
        token = self.mint_token(world)
        with mock.patch.object(li.sys, "platform", "linux"), \
                mock.patch.object(world, "sense_connected", return_value=True):
            world.start_a2a_sense(timeout=5)
        seen = world.ctx.bin_dir / "sense-a2a.seen"
        self.assertTrue(li.wait_until(lambda: seen.is_file()
                                      and seen.read_text().endswith("END\n"), 10))
        self.assertEqual(seen.read_text().splitlines(), [
            "--sense-socket", str(world.state / "sense.sock"), "--token-file", str(token),
            "--agent-name", li.AGENT_NAME, "--listen", f"127.0.0.1:{world.a2a_port}",
            "--public-url", f"http://127.0.0.1:{world.a2a_port}",
            "--seen-dir", str(world.state / "senses" / li.A2A_SENSE / "seen"),
            "--plaintext-key-dir", str(world.a2a_key_dir),
            f"PATH={world.root / 'no-keychain-tools'}", f"HOME={world.home}", "END"])
        proc = world.a2a
        self.assertIsNone(proc.poll())
        world.stop_a2a_sense()
        self.assertIsNone(world.a2a)
        self.assertIsNotNone(proc.poll())
        world.stop_a2a_sense()

    def test_a_sense_a2a_that_exits_is_named_with_its_output(self) -> None:
        world = self.world(sense_a2a='echo "sense-a2a: no key store" >&2\nexit 2\n')
        self.mint_token(world)
        with mock.patch.object(li.sys, "platform", "linux"), \
                mock.patch.object(world, "sense_connected", return_value=False):
            with self.assertRaises(li.HarnessError) as caught:
                world.start_a2a_sense(timeout=5)
        self.assertEqual(str(caught.exception), "sense-a2a exited:\nsense-a2a: no key store")

    def test_a2a_get_reads_the_listener_over_loopback(self) -> None:
        world = self.world()
        catcher = _HealthCatcher()
        server = li.LoopbackServer(catcher)
        server.start()
        self.addCleanup(server.stop)
        world.a2a_port = server.port
        self.assertEqual(world.a2a_get("/health"), (200, {"ok": True}))
        self.assertEqual(world.a2a_get("/health", {"X-Forwarded-For": li.PROXIED_FROM}),
                         (403, {"ok": False}))
        self.assertEqual(catcher.seen, [("GET", "/health", None),
                                        ("GET", "/health", li.PROXIED_FROM)])


class ScorecardTests(unittest.TestCase):
    def result(self, sid: str, *checks: bool, error: Optional[str] = None) -> li.ScenarioResult:
        r = li.ScenarioResult(sid, f"scenario {sid}", error=error)
        for i, passed in enumerate(checks):
            r.check(f"check_{i}", passed, "detail")
        return r

    def test_a_scenario_passes_only_with_checks_all_passing_and_no_error(self) -> None:
        self.assertTrue(self.result("A", True, True).passed)
        self.assertFalse(self.result("A", True, False).passed)
        self.assertFalse(self.result("A").passed)
        self.assertFalse(self.result("A", True, error="harness: boom").passed)

    def test_the_scorecard_summarizes_and_serializes(self) -> None:
        card = li.build_scorecard([self.result("A", True), self.result("B", False),
                                   self.result("C", error="harness: no daemon")], "audit",
                                  {"bin_dir": "engine/target/debug"})
        self.assertEqual(card["summary"], {"total": 3, "passed": 1, "failed": 2,
                                           "failed_ids": ["B", "C"]})
        self.assertFalse(card["passed"])
        self.assertEqual(card["scenarios"][2]["error"], "harness: no daemon")
        self.assertNotIn("error", card["scenarios"][0])
        self.assertEqual(json.loads(json.dumps(card)), card)
        self.assertFalse(li.build_scorecard([], "strict")["passed"])

    def test_audit_always_exits_zero_and_strict_fails_on_any_failure(self) -> None:
        failing = li.build_scorecard([self.result("A", False)], "strict")
        passing = li.build_scorecard([self.result("A", True)], "strict")
        self.assertEqual(li.exit_code(failing, "audit"), 0)
        self.assertEqual(li.exit_code(failing, "strict"), 1)
        self.assertEqual(li.exit_code(passing, "strict"), 0)

    def test_run_reports_harness_errors_and_crashes_and_keeps_going(self) -> None:
        def harness_error(ctx: li.Context) -> li.ScenarioResult:
            raise li.HarnessError("daemon never came up")

        def crash(ctx: li.Context) -> li.ScenarioResult:
            raise RuntimeError("boom")

        def fine(ctx: li.Context) -> li.ScenarioResult:
            return self.result("C", True)

        fakes = {"A": harness_error, "B": crash, "C": fine}
        with mock.patch.dict(li.SCENARIOS, fakes), mock.patch.object(li, "log"):
            results = li.run(["A", "B", "C"], li.Context(Path(".")))
        self.assertEqual([r.passed for r in results], [False, False, True])
        self.assertEqual(results[0].error, "harness: daemon never came up")
        self.assertEqual(results[1].error, "RuntimeError: boom")

    def test_a_scenario_that_waits_runs_beside_the_others_and_reports_in_order(self) -> None:
        # A waits for V; run one after the other, A would give up first.
        v_started = threading.Event()

        def waits_for_v(ctx: li.Context) -> li.ScenarioResult:
            return self.result("A", v_started.wait(10))

        def waits(ctx: li.Context) -> li.ScenarioResult:
            v_started.set()
            return self.result("V", True)

        fakes = {"A": waits_for_v, "V": waits, "C": lambda ctx: self.result("C", True)}
        with mock.patch.dict(li.SCENARIOS, fakes), mock.patch.object(li, "log"):
            results = li.run(["A", "C", "V"], li.Context(Path(".")))
        self.assertEqual([(r.id, r.passed) for r in results], [("A", True), ("C", True),
                                                               ("V", True)])

    def test_main_refuses_unknown_scenarios_and_missing_binaries(self) -> None:
        with mock.patch.object(li, "log"):
            self.assertEqual(li.main(["--scenario", "Z", "--bin-dir", "."]), 2)
            with tempfile.TemporaryDirectory() as tmp:
                self.assertEqual(li.main(["--bin-dir", tmp]), 2)

    def test_the_markdown_summary_names_each_scenario_and_every_failed_check(self) -> None:
        failing = li.ScenarioResult("B", "A restart never sends a reply twice")
        failing.check("replied_once", True, "1 reply")
        failing.check("still_one_after_restart", False, "2 reply message(s) 3s after restarting")
        broken = li.ScenarioResult("H", "Another sense reconnecting", error="harness: boom\nlog tail")
        card = li.build_scorecard([self.result("A", True), failing, broken], "strict", {
            "bin_dir": "engine/target/release",
            "ouro-v2": {"sha256_12": "abc123abc123", "version": "ouro-v2 v2-test"},
            "sense-imessage": {"sha256_12": "def456def456"},
            "first_start_seconds": {"ouro-v2": 31.2, "error": "sense-ahp never connected:"}})
        text = li.markdown_summary(card)
        self.assertTrue(text.startswith(
            "### Lived-in release gate: FAILED (1/3 scenarios, strict mode)\n"))
        self.assertIn("`ouro-v2` abc123abc123, `sense-imessage` def456def456, `sense-ahp` ?,"
                      " `sense-a2a` ?, `sense-teams` ? (ouro-v2 v2-test)", text)
        self.assertIn("\nFirst starts, before any scenario: `ouro-v2` 31.2s; failed: sense-ahp never"
                      " connected:\n", text)
        self.assertIn("| A | scenario A | pass |", text)
        self.assertIn("| B | A restart never sends a reply twice | **FAIL** |", text)
        self.assertIn("- **B** `still_one_after_restart`: 2 reply message(s) 3s after restarting",
                      text)
        self.assertNotIn("replied_once", text)
        self.assertIn("- **H** could not run: harness: boom\n", text)
        self.assertNotIn("log tail", text)
        passing = li.markdown_summary(li.build_scorecard([self.result("A", True)], "audit"))
        self.assertIn("passed (1/1 scenarios, audit mode)", passing)
        self.assertNotIn("Failed checks", passing)
        self.assertNotIn("First starts", passing)

    def test_main_appends_the_summary_and_makes_the_artifacts_dir(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bins = Path(tmp)
            for name in li.BINARIES:
                (bins / name).write_text("#!/bin/sh\necho fake 0.0\n")
                (bins / name).chmod(0o755)
            summary = bins / "summary.md"
            summary.write_text("earlier step\n")
            worlds = bins / "out" / "worlds"
            seen: List[li.Context] = []

            def fine(ctx: li.Context) -> li.ScenarioResult:
                seen.append(ctx)
                return self.result("A", True)

            first = {"ouro-v2": 0.4, "sense-imessage": 0.2, "sense-ahp": 0.1}
            with mock.patch.dict(li.SCENARIOS, {"A": fine}), mock.patch.object(li, "log"), \
                    mock.patch.object(li, "warm_up", return_value=first) as warm_up, \
                    mock.patch.object(li, "fetch_desk", return_value=None), \
                    mock.patch("sys.stdout", new_callable=io.StringIO):
                code = li.main(["--scenario", "A", "--bin-dir", tmp, "--summary", str(summary),
                                "--artifacts-dir", str(worlds)])
            self.assertEqual(code, 0)
            warm_up.assert_called_once()
            self.assertTrue(summary.read_text().startswith(
                "earlier step\n### Lived-in release gate: passed (1/1 scenarios, strict mode)"))
            self.assertIn("First starts, before any scenario: `ouro-v2` 0.4s, `sense-imessage` 0.2s,"
                          " `sense-ahp` 0.1s\n", summary.read_text())
            self.assertTrue(worlds.is_dir())
            self.assertEqual(seen[0].artifacts_dir, worlds.resolve())

    def test_main_prints_and_writes_the_scorecard(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bins = Path(tmp)
            for name in li.BINARIES:
                (bins / name).write_text("#!/bin/sh\necho fake 0.0\n")
                (bins / name).chmod(0o755)
            out = bins / "card.json"
            fakes = {"A": lambda ctx: self.result("A", False)}
            first = {"ouro-v2": 0.4, "error": "sense-imessage never connected:"}
            with mock.patch.dict(li.SCENARIOS, fakes), mock.patch.object(li, "log"), \
                    mock.patch.object(li, "warm_up", return_value=first), \
                    mock.patch.object(li, "fetch_desk", return_value=None), \
                    mock.patch("sys.stdout", new_callable=io.StringIO) as stdout:
                code = li.main(["--scenario", "A", "--mode", "strict", "--bin-dir", tmp,
                                "--output", str(out)])
            self.assertEqual(code, 1)
            card = json.loads(stdout.getvalue())
            self.assertEqual(json.loads(out.read_text()), card)
            self.assertEqual(card["build"]["bin_dir"], "(outside the repository)")
            self.assertEqual(card["build"]["ouro-v2"]["version"], "fake 0.0")
            self.assertEqual(card["build"]["first_start_seconds"], first)

    def test_the_warm_up_starts_each_binary_once_with_time_to_spare(self) -> None:
        started: List[Any] = []

        def recorder(name: str) -> Any:
            return lambda world, timeout: started.append((name, timeout, world.label))

        def a2a(world: li.World, timeout: float) -> None:
            agent = json.loads((world.bundle / "agent.json").read_text())
            listen = agent["senses"][li.A2A_SENSE]["listen"]
            self.assertEqual(listen, f"127.0.0.1:{world.a2a_port}")
            started.append(("sense-a2a", timeout, world.label))

        names = ("ouro-v2", "sense-imessage", "sense-ahp", "sense-a2a", "sense-teams")
        with mock.patch.object(li.World, "start_daemon", recorder("ouro-v2")), \
                mock.patch.object(li.World, "start_sense", recorder("sense-imessage")), \
                mock.patch.object(li.World, "start_second_sense", recorder("sense-ahp")), \
                mock.patch.object(li.World, "start_a2a_sense", a2a), \
                mock.patch.object(li.World, "start_teams_sense", recorder("sense-teams")), \
                mock.patch.object(li, "log") as logged:
            seconds = li.warm_up(li.Context(Path(".")))
        self.assertEqual(started, [(name, li.FIRST_START_SECONDS, "warm-up") for name in names])
        self.assertEqual(list(seconds), list(names))
        self.assertEqual(tuple(names), li.BINARIES)
        self.assertTrue(all(isinstance(v, float) and v >= 0 for v in seconds.values()))
        self.assertTrue(logged.call_args[0][0].startswith("first starts: ouro-v2 "))
        self.assertGreater(li.FIRST_START_SECONDS, li.START_SECONDS)

    def test_desk_is_downloaded_once_and_every_world_starts_with_it(self) -> None:
        starts: List[str] = []

        def comes_on_the_second_try(world: li.World, timeout: float) -> None:
            starts.append(world.label)
            release = world.home / li.DESK_CACHE / "abc123" / "desk"
            # A download cut off midway is no Desk.
            half = world.home / li.DESK_CACHE / ".fetch-1-0" / "desk"
            half.mkdir(parents=True)
            (half / ".ouro-desk.json").write_text("{}")
            if len(starts) == 2:
                release.mkdir(parents=True)
                (release / ".ouro-desk.json").write_text("{}")

        ctx = li.Context(Path("."))
        with tempfile.TemporaryDirectory(prefix="w", dir="/tmp") as tmp, \
                mock.patch.dict(os.environ, TMPDIR=tmp), mock.patch.object(li, "log"), \
                mock.patch.object(li, "DESK_FETCH_SECONDS", 0.05), \
                mock.patch.object(li.World, "start_daemon", comes_on_the_second_try):
            self.assertIsNone(li.fetch_desk(ctx, Path(tmp) / "kept"))
            self.assertEqual(starts, ["desk-1", "desk-2"])
            for label in ("A", "B"):
                with li.World(label, ctx) as world:
                    cache = world.home / li.DESK_CACHE
                    self.assertEqual([p.name for p in cache.iterdir()], ["abc123"])
                    self.assertTrue((cache / "abc123/desk/.ouro-desk.json").is_file())

    def test_a_gate_without_desk_says_so_and_runs_no_scenario(self) -> None:
        with tempfile.TemporaryDirectory(prefix="w", dir="/tmp") as tmp:
            for name in li.BINARIES:
                (Path(tmp) / name).write_text("#!/bin/sh\n")
                (Path(tmp) / name).chmod(0o755)
            summary = Path(tmp) / "summary.md"
            scenario = mock.Mock()
            with mock.patch.dict(li.SCENARIOS, {"A": scenario}), \
                    mock.patch.dict(os.environ, TMPDIR=tmp), \
                    mock.patch.object(li, "warm_up", return_value={}), \
                    mock.patch.object(li, "DESK_FETCH_SECONDS", 0.05), \
                    mock.patch.object(li, "why_no_desk", return_value="No answer."), \
                    mock.patch.object(li.World, "start_daemon", lambda world, timeout: None), \
                    mock.patch.object(li, "log") as logged:
                code = li.main(["--scenario", "A", "--bin-dir", tmp, "--summary", str(summary)])
            self.assertEqual(code, 2)
            scenario.assert_not_called()
            self.assertIn("could not download Desk from GitHub", logged.call_args[0][0])
            self.assertIn("could not download Desk from GitHub", summary.read_text())

    def test_no_desk_names_the_network_or_the_build(self) -> None:
        def git(end: Optional[Exception]) -> str:
            with mock.patch.object(li.subprocess, "run", side_effect=[None, end]):
                return li.why_no_desk()

        self.assertIn("(no answer): that is this machine's", git(subprocess.TimeoutExpired("git", 1)))
        refused = subprocess.CalledProcessError(128, "git", stderr="fatal: not our ref abc\n")
        self.assertIn("(fatal: not our ref abc)", git(refused))
        self.assertIn("look at how this build fetches Desk", git(None))


def _swallow(fn: Any) -> None:
    try:
        fn()
    except OSError:
        pass


class BundleOwnerTests(unittest.TestCase):
    def test_the_owner_is_the_one_family_human_with_a_local_id(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bundle = Path(tmp)
            friends = bundle / "friends"
            self.assertIsNone(li.bundle_owner(bundle), "no friends folder, no owner")
            friends.mkdir()

            def write(name: str, record: Any) -> None:
                (friends / name).write_text(json.dumps(record), encoding="utf-8")

            def record(fid: str, kind: str, trust: str, providers: List[str]) -> Dict[str, Any]:
                return {"id": fid, "kind": kind, "trustLevel": trust,
                        "externalIds": [{"provider": p, "externalId": fid} for p in providers]}

            write("a.json", record("owner", "human", "family", ["local", "imessage-handle"]))
            write("b.json", record("sibling", "human", "family", ["imessage-handle"]))
            write("c.json", record("peer", "agent", "family", ["local"]))
            write("d.json", ["not", "a", "record"])
            (friends / "e.json").write_text("{", encoding="utf-8")
            self.assertEqual(li.bundle_owner(bundle), "owner")
            write("f.json", record("other", "human", "family", ["local"]))
            self.assertIsNone(li.bundle_owner(bundle), "two possible owners means no owner")

    def test_the_synthetic_bundle_has_no_owner(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bundle = li.write_synthetic_bundle(Path(tmp), 1)
            self.assertIsNone(li.bundle_owner(bundle))


if __name__ == "__main__":
    unittest.main()
