import io
import tarfile
import tempfile
import unittest
from pathlib import Path

from mixed_replies import (
    CHAT_GUID, cases, delivered_events, live_request, outcome, targets, unpack,
)


class MixedMomentTests(unittest.TestCase):
    def test_actual_deliveries_not_proposed_sends_are_scored(self):
        messages = cases()["thread_then_plain"][1]
        calls = [{"method": "POST", "path": "/api/v1/message/text",
                  "body": {"chatGuid": CHAT_GUID}, "status": 200}]
        bubbles = [{"reply_to": "a", "text": "The recording was the older draft."},
                   {"reply_to": None, "text": "Cook rice for dinner."}]
        events, errors = delivered_events(bubbles, calls)
        self.assertEqual(outcome(messages, events, errors), "ok")
        self.assertEqual(outcome(messages, [], errors), "missing")
        self.assertEqual(outcome(messages, [events[1], events[0]], errors), "ok")
        self.assertEqual(outcome(messages, [["top", "Recording and dinner."]], []), "combined")
        self.assertEqual(outcome(messages, [events[0], events[0], events[1]], []), "duplicated")
        self.assertEqual(outcome(messages, [["top", events[0][1]], ["a", events[1][1]]], []),
                         "swapped")
        self.assertEqual(outcome(messages, [["elsewhere", events[0][1]], events[1]], []),
                         "misplaced")
        self.assertEqual(outcome(messages, events + [["top", "Unrelated"]], []), "extra")

    def test_failed_send_and_failed_call_are_errors_not_misses(self):
        messages = cases()["thread_then_plain"][1]
        events, errors = delivered_events([], [{"method": "POST", "path": "/api/v1/message/text",
                                               "body": {"chatGuid": CHAT_GUID}, "status": 503}])
        self.assertEqual(outcome(messages, events, errors), "ERROR")
        self.assertEqual(outcome(messages, [], ["provider request failed: 429"]), "ERROR")
        self.assertEqual(outcome(messages, [], []), "missing")

    def test_a_delivery_to_another_chat_cannot_pass(self):
        messages = cases()["thread_then_plain"][1]
        bubbles = [{"reply_to": "a", "text": "Recording."},
                   {"reply_to": None, "text": "Dinner."}]
        events, errors = delivered_events(bubbles, [{"method": "POST",
            "path": "/api/v1/message/text", "body": {"chatGuid": "other-chat"}, "status": 200}])
        self.assertNotEqual(outcome(messages, events, errors), "ok")

    def test_controls_count_one_actual_destination_without_grading_prose(self):
        plain = cases()["control_plain"][1]
        threaded = cases()["control_thread"][1]
        self.assertEqual(outcome(plain, [["top", "Any answer"]], [], True), "ok")
        self.assertEqual(outcome(plain, [["new-thread", "Any answer"]], [], True), "misplaced")
        self.assertEqual(outcome(threaded, [["cat-original", "Any answer"]], [], True), "ok")
        self.assertEqual(outcome(plain, [], [], True), "missing")
        self.assertEqual(outcome(plain, [["top", "A"], ["top", "B"]], [], True), "duplicated")

    def test_live_request_keeps_messages_and_send_schemas_without_other_actions(self):
        send = {"type": "function", "function": {"name": "send_message",
                                               "parameters": {"in_reply_to": "unchanged"}}}
        rest = {"type": "function", "function": {"name": "rest"}}
        body = {"model": "alias", "messages": [{"role": "user", "content": "fiction"}],
                "tools": [send, rest, {"function": {"name": "shell"}}], "stream": True}
        actual = live_request(body, "sonnet")
        self.assertEqual(actual["messages"], body["messages"])
        self.assertEqual(actual["tools"], [send, rest])
        self.assertEqual(len(body["tools"]), 3)

    def test_unsupported_models_are_explicitly_skipped(self):
        selected, skipped = targets({"providerContract": [
            {"provider": "github-copilot", "model": "sonnet", "config": {"token": "fiction"}},
            {"provider": "anthropic", "model": "opus", "config": {"token": "fiction"}},
            {"provider": "copilot", "model": "no-token"},
        ]})
        self.assertEqual([item[0] for item in selected], ["sonnet"])
        self.assertEqual(len(skipped), 2)

    def test_bad_checksum_cannot_extract(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            archive = root / "release.tar.gz"
            archive.write_bytes(b"not an archive")
            sums = root / "SHA256SUMS.txt"
            sums.write_text(f"{'0' * 64}  {archive.name}\n")
            with self.assertRaisesRegex(ValueError, "checksum"):
                unpack(archive, sums, root / "bin")
            self.assertFalse((root / "bin").exists())

    def test_archive_extracts_only_one_regular_copy_of_each_program(self):
        import hashlib

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            archive = root / "release.tar.gz"
            with tarfile.open(archive, "w:gz") as target:
                for name in ("folder/ouro-v2", "folder/sense-imessage", "../../not-extracted"):
                    member = tarfile.TarInfo(name)
                    member.size = 3
                    target.addfile(member, io.BytesIO(b"bin"))
            digest = hashlib.sha256(archive.read_bytes()).hexdigest()
            sums = root / "SHA256SUMS.txt"
            sums.write_text(f"{digest}  {archive.name}\n")
            self.assertEqual(unpack(archive, sums, root / "bin"), digest)
            self.assertEqual({path.name for path in (root / "bin").iterdir()},
                             {"ouro-v2", "sense-imessage"})


if __name__ == "__main__":
    unittest.main()
