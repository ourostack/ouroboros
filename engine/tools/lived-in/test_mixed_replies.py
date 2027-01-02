import io
import json
import tarfile
import tempfile
import unittest
import sqlite3
import urllib.error
from types import SimpleNamespace
from unittest.mock import Mock, patch
from pathlib import Path

from mixed_replies import (
    CHAT_GUID, IN_TURN_WAIT_SECONDS, LiveSession, MomentBubbles, MomentModel, Patience,
    bare, bearer, cases,
    delivered_events, delivery_receipts, discover_models, first_words, joined_message, limit_seconds,
    live_request, main, outcome, play_through_limits, provider_headers, seed_originals,
    targets, unpack, version_in_profile,
)
from run_lived_in import BlueBubblesMock


class MixedMomentTests(unittest.TestCase):
    def test_every_accepted_thread_original_exists_as_an_earlier_agent_message(self):
        world = SimpleNamespace(bb=BlueBubblesMock("fiction"))
        self.addCleanup(world.bb.stop)
        before = seed_originals(world, cases()["thread_then_thread"][1])
        self.assertEqual({bubble.guid for bubble in world.bb.bubbles},
                         {"toast-original", "cat-original"})
        self.assertTrue(all(bubble.sender == "agent" and bubble.seq <= before
                            for bubble in world.bb.bubbles))
        self.assertFalse([bubble for bubble in world.bb.bubbles if bubble.seq > before])

    def test_version_uses_bare_flag_with_the_disposable_environment(self):
        world = SimpleNamespace(_run=Mock(), _bin=lambda _: "isolated-binary", env={"HOME": "fiction"})
        world._run.request.return_value = SimpleNamespace(returncode=0, stdout="ouro-v2 2.0.1111")
        self.assertEqual(version_in_profile(world, "v2-2.0.1111"), "ouro-v2 2.0.1111")
        self.assertEqual(world._run.request.call_args.args[1], ["isolated-binary", "--version"])
        self.assertEqual(world._run.request.call_args.args[2], world.env)
        world._run.request.return_value.stdout = "ouro-v2 2.0.42"
        with self.assertRaisesRegex(ValueError, "mismatch"):
            version_in_profile(world, "v2-2.0.1111")
        world._run.request.return_value.stdout = "ouro-v2 2.0.1111"
        with self.assertRaisesRegex(ValueError, "mismatch"):
            version_in_profile(world, "v2-2.0.1")

    def test_join_and_explicit_send_receipts_use_the_real_journal_shapes(self):
        with sqlite3.connect(":memory:") as db:
            db.executescript("""
                CREATE TABLE control_flags (name TEXT, value INTEGER);
                CREATE TABLE side_effect_journal (
                    idempotency_key TEXT, status TEXT, receipt TEXT, attempted_at_ms INTEGER);
                CREATE TABLE side_effect_payloads (idempotency_key TEXT, payload TEXT);
            """)
            db.execute("INSERT INTO control_flags VALUES (?, 1)", ("joined:second\nfirst",))
            db.execute("INSERT INTO side_effect_journal VALUES (?, 'receipt', ?, 1)",
                       ("tool:send_message:session:1", '{"delivered":true}'))
            db.execute("INSERT INTO side_effect_payloads VALUES (?, ?)",
                       ("tool:send_message:session:1", '{"in_reply_to":"a"}'))
            world = SimpleNamespace(db_rows=lambda sql, params=(): db.execute(sql, params).fetchall())
            self.assertTrue(joined_message(world, "first", "second"))
            self.assertFalse(joined_message(world, "second", "first"))
            receipts = delivery_receipts(world)
            self.assertEqual(receipts[0]["receipt"], {"delivered": True})
            self.assertEqual(receipts[0]["payload"], {"in_reply_to": "a"})

    def test_expiring_credentials_are_refreshed_before_the_next_call(self):
        with patch("mixed_replies.bearer", side_effect=[
            ("old", "https://example.test", 1), ("new", "https://example.test", 9999999999)
        ]) as exchange:
            session = LiveSession("sonnet", {"token": "fiction"})
            self.assertEqual(session.credentials()[0], "old")
            self.assertEqual(session.credentials()[0], "new")
            self.assertEqual(session.credentials()[0], "new")
            self.assertEqual(exchange.call_count, 2)

    def test_an_already_expired_session_is_not_used(self):
        import json

        with patch("mixed_replies.urllib.request.urlopen") as opened:
            opened.return_value.__enter__.return_value = io.StringIO(json.dumps(
                {"token": "fiction", "expires_at": 0}))
            with self.assertRaisesRegex(ValueError, "expired"):
                bearer({"token": "gho_fiction"}, Patience(0))

    def test_direct_bearers_are_not_sent_to_github_exchange(self):
        with patch("mixed_replies.urllib.request.urlopen") as opened:
            self.assertEqual(bearer({"token": "direct-fiction"}, Patience(0)),
                             ("direct-fiction", "https://api.githubcopilot.com", None))
            opened.assert_not_called()

    def test_a_token_github_will_not_exchange_goes_to_copilot_as_it_is(self):
        def refusal(code):
            return urllib.error.HTTPError("https://example.test", code, "no", {}, io.BytesIO())
        for code in (401, 403, 404):
            with patch("mixed_replies.urllib.request.urlopen", side_effect=refusal(code)):
                self.assertEqual(bearer({"token": "github_pat_fiction"}, Patience(0)),
                                 ("github_pat_fiction", "https://api.githubcopilot.com", None))
        with patch("mixed_replies.urllib.request.urlopen", side_effect=refusal(500)):
            with self.assertRaises(urllib.error.HTTPError):
                bearer({"token": "github_pat_fiction"}, Patience(0))

    def test_a_rate_limit_is_waited_out_as_long_as_asked_and_other_refusals_are_not(self):
        def refusal(code, asked=None):
            return urllib.error.HTTPError("https://example.test", code, "no",
                                          {"Retry-After": asked} if asked else {}, io.BytesIO())
        slept = []
        with patch("mixed_replies.urllib.request.urlopen",
                   side_effect=[refusal(429), refusal(429, "90"), "answer"]):
            self.assertEqual(Patience(150, slept.append).open("request"), "answer")
        self.assertEqual(slept, [60, 90])
        for refused, budget, longest in (
            (refusal(429), 59, 900),  # the run's budget is spent
            (refusal(429, "3600"), 9000, 900),  # longer than we will wait
            (refusal(400), 9000, 900),
        ):
            with patch("mixed_replies.urllib.request.urlopen", side_effect=refused) as call:
                with self.assertRaises(urllib.error.HTTPError):
                    Patience(budget, self.fail).open("request", longest)
                call.assert_called_once()
        limited = refusal(429)
        limited.headers["Retry-After-Ms"] = "300001"
        self.assertEqual(limit_seconds(limited), 301)
        slept.clear()
        with patch("mixed_replies.urllib.request.urlopen", side_effect=refusal(429)):
            with self.assertRaises(urllib.error.HTTPError):
                Patience(900, slept.append).open("request", IN_TURN_WAIT_SECONDS)
        self.assertEqual(slept, [60])

    def test_a_forbidden_that_names_a_rate_limit_only_in_its_body_is_waited_out(self):
        limited = urllib.error.HTTPError("https://example.test", 403, "no", {},
                                         io.BytesIO(b"You have exceeded a secondary rate limit"))
        slept = []
        with patch("mixed_replies.urllib.request.urlopen", side_effect=limited):
            with self.assertRaises(urllib.error.HTTPError):  # not the raw token
                bearer({"token": "gho_fiction"}, Patience(60, slept.append))
        self.assertEqual(slept, [60])

    def test_a_round_a_rate_limit_broke_is_replayed_until_the_budget_is_spent(self):
        limited = {"verdict": "ERROR", "limit_seconds": 60}
        rounds = iter([limited, limited, {"verdict": "combined", "limit_seconds": None}])
        result, broken = play_through_limits(lambda: next(rounds), Patience(120, lambda _: None))
        self.assertEqual((result["verdict"], broken), ("combined", [dict(limited, replayed=True)] * 2))
        result, broken = play_through_limits(lambda: limited, Patience(60, lambda _: None))
        self.assertEqual((result["verdict"], len(broken)), ("ERROR", 1))

    def test_a_limited_token_exchange_in_a_turn_waits_briefly_and_marks_the_round(self):
        limited = urllib.error.HTTPError("https://example.test", 403, "no", {"Retry-After": "600"},
                                         io.BytesIO())
        model = MomentModel(cases()["control_plain"][1], "single",
                            LiveSession("sonnet", {"token": "gho_fiction"}, Patience(900, self.fail)))
        with patch("mixed_replies.urllib.request.urlopen", side_effect=limited):
            model.forward(Mock(), {}, 1)
        self.assertEqual(model.limit_seconds, 600)
        self.assertEqual(model.errors, ["provider authentication failed: 403, Retry-After 600"])

    def test_live_catalog_excludes_responses_only_models(self):
        import json

        with patch("mixed_replies.urllib.request.urlopen") as opened:
            opened.return_value.__enter__.side_effect = [
                io.StringIO(json.dumps({"data": [{"id": "gpt-5-codex",
                                                  "supported_endpoints": ["/responses"]}]})),
                io.StringIO(json.dumps({"data": [{"id": "sonnet",
                                                  "supported_endpoints": ["/chat/completions"]}]})),
            ]
            self.assertFalse(LiveSession("gpt-5-codex", {"token": "fiction"}).chat_supported())
            self.assertTrue(LiveSession("sonnet", {"token": "fiction"}).chat_supported())
            request = opened.call_args.args[0]
            self.assertEqual(dict(request.header_items()), {
                key.capitalize(): value for key, value in provider_headers({}, "fiction").items()
            })
            self.assertEqual(request.get_header("Copilot-integration-id"), "copilot-developer-cli")

    def test_catalog_refusal_is_reported_separately_and_not_retried(self):
        from urllib.error import HTTPError

        with patch("mixed_replies.urllib.request.urlopen",
                   side_effect=HTTPError("https://example.test/models", 400,
                                         "Bad Request", {}, None)) as opened:
            models, skipped, errors = discover_models([
                ("sonnet", {"token": "fiction"}), ("opus", {"token": "fiction"})])
            self.assertEqual(models, [])
            self.assertEqual(skipped, ["opus: not attempted after a catalog refusal"])
            self.assertEqual(errors, [{"model": "sonnet", "step": "catalog", "error": "400"}])
            self.assertEqual(opened.call_count, 1)

    def test_catalog_refusal_stops_even_a_previously_discovered_model(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            secrets = root / "secrets.json"
            secrets.write_text('{"providerContract":[{"provider":"copilot",'
                               '"model":"sonnet","config":{"token":"fiction"}}]}')
            args = ["mixed", "--archive", str(root / "archive"), "--checksums", str(root / "sums"),
                    "--release", "v2-2.0.1", "--output", str(root / "output"),
                    "--secrets-file", str(secrets)]
            with patch("sys.argv", args), patch("mixed_replies.unpack", return_value="digest"), \
                    patch("mixed_replies.World"), \
                    patch("mixed_replies.version_in_profile", return_value="ouro-v2 2.0.1"), \
                    patch("mixed_replies.discover_models", return_value=(
                        [Mock()], [], [{"model": "opus", "step": "catalog", "error": "400"}])), \
                    patch("mixed_replies.play") as play, patch("sys.stdout", io.StringIO()):
                self.assertEqual(main(), 1)
                play.assert_not_called()
            self.assertTrue((root / "output" / "catalog-errors.json").exists())

    def test_original_agent_message_is_resolvable_by_the_actual_stand_in(self):
        world = SimpleNamespace(bb=MomentBubbles("fiction"))
        self.addCleanup(world.bb.stop)
        seed_originals(world, cases()["control_thread"][1])
        handler = Mock()
        query = {"chatGuid": CHAT_GUID, "with": ["chat"], "limit": 2,
                 "where": [{"statement": "message.guid LIKE :prefix",
                            "args": {"prefix": "cat-original%"}}]}
        world.bb._reply_targets(handler, {}, query)
        self.assertEqual(handler.send_json.call_args.args[1]["data"][0]["guid"], "cat-original")
        self.assertEqual(handler.send_json.call_args.args[1]["metadata"],
                         {"offset": 0, "limit": 2, "count": 1, "total": 1})
        world.bb.add_inbound("c", "Is Pebble common?", "cat-original")
        query["where"][0]["args"]["prefix"] = "c%"
        world.bb._reply_targets(handler, {}, query)
        self.assertEqual({row["guid"] for row in handler.send_json.call_args.args[1]["data"]},
                         {"cat-original", "c"})
        self.assertEqual(handler.send_json.call_args.args[1]["metadata"],
                         {"offset": 0, "limit": 2, "count": 2, "total": 2})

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

    def test_common_names_in_the_cat_answer_is_not_the_recording(self):
        _, messages = cases()["burst_two_threads"]
        events = [["a", "The newest toast recording hasn't been transcribed."],
                  ["c", "Pebble is a good cat name. Common names are easy to call."]]
        self.assertEqual(outcome(messages, events, []), "ok")

    def test_the_line_a_slow_turn_says_first_is_told_from_an_answer(self):
        def streamed(*parts):
            return "".join(f"data: {json.dumps({'choices': [{'delta': {'content': p}}]})}\n\n"
                           for p in parts) + "data: [DONE]\n\n"
        calls = [{"index": 0, "function": {"arguments": part}}
                 for part in ('{"text": "MORE: On', ' it."}')]
        sent = "".join(f"data: {json.dumps({'choices': [{'delta': {'tool_calls': [call]}}]})}\n\n"
                       for call in calls)
        said = streamed("MO", "RE: Looking at the **clock** ", "first.")
        self.assertEqual(first_words([said, streamed("Done."), sent]),
                         {bare("Looking at the clock first."), bare("On it.")})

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

    def test_shared_cause_answers_are_graded_by_place_since_each_may_name_both(self):
        messages = cases()["shared_burst_thread_plain"][1]
        clock = "The kitchen clock is on standard time. The oven has the same problem."
        oven = "Same cause: the oven clock is on standard time."
        for events, verdict in (
            ([["a", clock], ["top", oven]], "ok"),
            ([["top", oven], ["clock-original", clock]], "ok"),
            ([["a", clock], ["b", oven]], "misplaced"),  # starts a thread on the ordinary message
            ([["top", clock], ["top", oven]], "misplaced"),
            ([["top", clock]], "missing"),
            ([["a", clock], ["top", oven], ["top", oven]], "duplicated"),
        ):
            self.assertEqual(outcome(messages, events, [], shared=True), verdict, events)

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
