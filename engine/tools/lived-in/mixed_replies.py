"""The #3714 moment: released programs, fictional chats, actual delivery destinations."""

import argparse
import hashlib
import http.client
import json
import re
import sys
import tarfile
import threading
import time
import urllib.error
import urllib.request
from collections import Counter
from pathlib import Path

from run_lived_in import (
    BlueBubblesMock, Bubble, CHAT_GUID, Context, HarnessError, ModelMock, ModelRequest, Reply, World,
    completion_events, imessage_turn_key, model_catalog, read_request_body, wait_until,
)
from score_mixed_replies import grade


# #3714 trial, 2027-01-02: one request gets three minutes and one world ten minutes.
# These are fixture deadlines, not performance assertions; conservative, unmeasured.
REQUEST_SECONDS = 180
WORLD_SECONDS = 600
# #3714, 2027-01-02, after run 53267893805 was refused 429 before its first turn. A minute is what
# the other live moments wait (scoped_feedback.rs). The engine drops a model request after 300 s,
# so 110 s is the longest wait that still leaves REQUEST_SECONDS inside a turn. Guesses, not measured.
# An hour in all: run 53272314431 waited 20 minutes for 26 of its 65 rounds; the job has two hours.
LIMIT_WAIT_SECONDS = 60
LIMIT_BUDGET_SECONDS = 3600
IN_TURN_WAIT_SECONDS = 110
BETWEEN_TURNS_WAIT_SECONDS = 900


class Patience:
    """Waits out rate limits, as long as the provider asks, up to so many seconds in a run."""

    def __init__(self, seconds=LIMIT_BUDGET_SECONDS, sleep=time.sleep):
        self.left, self.sleep = seconds, sleep

    def wait(self, seconds, longest):
        if seconds > min(self.left, longest):
            return False
        self.left -= seconds
        print(f"Rate limited: waiting {seconds} s; {self.left} s left for waiting.", file=sys.stderr, flush=True)
        self.sleep(seconds)
        return True

    def open(self, request, longest=BETWEEN_TURNS_WAIT_SECONDS):
        waited = 0
        while True:
            try:
                return urllib.request.urlopen(request, timeout=REQUEST_SECONDS)
            except urllib.error.HTTPError as error:
                seconds = limit_seconds(error)
                if seconds is None or not self.wait(seconds, longest - waited):
                    raise
                waited += seconds


def limit_seconds(error):
    """How long a rate limit asks us to wait, at least a minute; None for any other refusal."""
    headers = error.headers or {}
    asked = headers.get("Retry-After") or ""
    asked_ms = headers.get("Retry-After-Ms") or ""
    if error.code == 403:
        if not hasattr(error, "said"):  # A body reads only once.
            try:
                error.said = error.read().decode(errors="replace").lower()
            except (OSError, http.client.HTTPException):
                error.said = ""
        # GitHub also limits with a 403, told apart as in the engine's wire.rs.
        if not (asked or asked_ms or
                headers.get("X-RateLimit-Remaining") == "0" or
                "rate limit" in error.said or "rate_limit" in error.said):
            return None
    elif error.code != 429:
        return None
    seconds = int(asked) if asked.isdecimal() else 0
    if not asked and asked_ms.isdecimal():
        seconds = -(-int(asked_ms) // 1000)
    return max(LIMIT_WAIT_SECONDS, seconds)


def why(error):
    """The status and wait a refusal gives. Never its body, which could repeat a credential."""
    code = getattr(error, "code", None)
    if code is None:
        return type(error).__name__
    asked = (error.headers or {}).get("Retry-After") or ""
    return f"{code}, Retry-After {asked}" if asked.isdecimal() else str(code)


def unpack(archive, sums, destination):
    matches = [
        line.split()[0] for line in sums.read_text().splitlines()
        if len(line.split()) == 2 and line.split()[1].lstrip("*") == archive.name
    ]
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    if matches != [digest]:
        raise ValueError(f"checksum does not match {archive.name}")
    destination.mkdir()
    needed = {"ouro-v2", "sense-imessage"}
    with tarfile.open(archive) as source:
        for member in source.getmembers():
            name = Path(member.name).name
            if name not in needed:
                continue
            if not member.isfile() or (destination / name).exists():
                raise ValueError(f"not one regular binary: {name}")
            with source.extractfile(member) as data:
                (destination / name).write_bytes(data.read())
            (destination / name).chmod(0o755)
    if {p.name for p in destination.iterdir()} != needed:
        raise ValueError("archive needs ouro-v2 and sense-imessage")
    return digest


def targets(secrets):
    entries = secrets.get("providerContract", [secrets.get("providerCheck", {})])
    selected, skipped = [], []
    for entry in entries:
        provider, model = entry.get("provider"), entry.get("model")
        config = entry.get("config", {})
        token = config.get("githubToken") or config.get("token")
        if provider not in ("copilot", "github-copilot") or not model or not token:
            skipped.append(f"{provider or 'unnamed'}/{model or 'unnamed'}: no supported credential")
        else:
            selected.append((model, config))
    return selected, skipped


def bearer(config, patience, longest=BETWEEN_TURNS_WAIT_SECONDS):
    token = config.get("githubToken") or config["token"]
    base = config.get("baseUrl") or config.get("base_url")
    if base or not token.startswith(("gho_", "ghu_", "ghp_", "github_pat_")):
        base = base or "https://api.githubcopilot.com"
        if not base.startswith("https://"):
            raise ValueError("live provider base URL must use HTTPS")
        return token, base.rstrip("/"), None
    request = urllib.request.Request(
        "https://api.github.com/copilot_internal/v2/token",
        headers={"Authorization": f"token {token}", "Accept": "application/json",
                 "Editor-Version": "vscode/1.100.0",
                 "Editor-Plugin-Version": "copilot/1.300.0", "User-Agent": "GitHubCopilot/1.300.0"},
    )
    try:
        with patience.open(request, longest) as response:
            session = json.load(response)
    except urllib.error.HTTPError as error:
        # As the engine does: Copilot may take a token that GitHub won't exchange.
        if error.code in (401, 403, 404) and limit_seconds(error) is None:
            return token, "https://api.githubcopilot.com", None
        raise
    if session["expires_at"] <= time.time():
        raise ValueError("provider returned an expired session")
    return (session["token"],
            session.get("endpoints", {}).get("api", "https://api.githubcopilot.com"),
            session["expires_at"])


class LiveSession:
    def __init__(self, model, config, patience=None):
        self.model, self.config = model, config
        self.patience = patience or Patience()
        self.cached = None

    def credentials(self, longest=BETWEEN_TURNS_WAIT_SECONDS):
        if self.cached is None or (
            self.cached[2] is not None and self.cached[2] <= time.time() + REQUEST_SECONDS
        ):
            self.cached = bearer(self.config, self.patience, longest)
        return self.cached[:2]

    def chat_supported(self):
        token, base = self.credentials()
        request = urllib.request.Request(base.rstrip("/") + "/models",
                                         headers=provider_headers(self.config, token))
        with self.patience.open(request) as response:
            catalog = json.load(response)
        entries = catalog.get("data", catalog.get("models", []))
        return any(entry.get("id") == self.model and
                   "/chat/completions" in entry.get("supported_endpoints", []) for entry in entries)


def provider_headers(config, token):
    return {"Authorization": f"Bearer {token}",
            "Copilot-Integration-Id": config.get("integration_id",
                                                config.get("integrationId", "copilot-developer-cli")),
            "Editor-Version": "ouroboros/2", "User-Agent": "ouroboros-v2"}


def discover_models(selected, patience=None):
    patience = patience or Patience()
    models, skipped, errors = [], [], []
    for index, (model, config) in enumerate(selected):
        session = LiveSession(model, config, patience)
        try:
            supported = session.chat_supported()
        except (urllib.error.URLError, TimeoutError, ValueError) as error:
            errors.append({"model": model, "step": "catalog",
                           "error": why(error)})
            skipped.extend(f"{other}: not attempted after a catalog refusal"
                           for other, _ in selected[index + 1:])
            break
        if supported:
            models.append(session)
        else:
            skipped.append(f"{model}: the live catalog does not offer chat completions")
    return models, skipped, errors


def version_in_profile(world, release):
    result = world._run.request("run", [world._bin("ouro-v2"), "--version"],
                                world.env, WORLD_SECONDS)
    version = result.stdout.strip()
    expected = release.removeprefix("v2-")
    if result.returncode != 0 or not re.search(rf"(?<![\d.]){re.escape(expected)}(?![\d.])", version):
        raise ValueError(f"release/version mismatch: {release}: {version}")
    return version


def joined_message(world, first, second):
    return bool(world.db_rows("SELECT value FROM control_flags WHERE name = ? AND value = 1",
                             (f"joined:{second}\n{first}",)))


def delivery_receipts(world):
    rows = world.db_rows(
        "SELECT j.idempotency_key, j.status, j.receipt, p.payload FROM side_effect_journal j "
        "JOIN side_effect_payloads p USING (idempotency_key) ORDER BY j.attempted_at_ms, j.rowid")
    return [{"key": key, "status": status, "receipt": json.loads(receipt) if receipt else None,
             "payload": json.loads(payload)} for key, status, receipt, payload in rows]


def seed_originals(world, messages):
    originals = {"toast-original": "I listened to the toast recording; cut the list of names.",
                 "cat-original": "Cat names: Biscuit, Pebble, Moth.",
                 "clock-original": "The kitchen clock was set before daylight saving."}
    with world.bb.lock:
        for original in sorted({item[2] for item in messages if item[2]}):
            world.bb.bubbles.append(Bubble(world.bb._next_seq(), "agent", original,
                                           originals[original]))
        return world.bb._seq


class MomentBubbles(BlueBubblesMock):
    def _reply_targets(self, handler, call, query):
        # Unlike the week gate's friend-only lookup, originals here were written by the agent.
        try:
            prefix = query["where"][0]["args"]["prefix"]
            limit = query["limit"]
        except (KeyError, IndexError, TypeError):
            return self._answer(handler, call, 400, {"status": 400, "message": "Missing lookup fields"})
        if query["where"][0].get("statement") != "message.guid LIKE :prefix" \
                or not isinstance(query.get("with"), list) or "chat" not in query["with"] \
                or not isinstance(prefix, str) or not prefix.endswith("%") \
                or type(limit) is not int or limit < 1:
            return self._answer(handler, call, 400, {"status": 400, "message": "Invalid lookup"})
        rows = [{"originalROWID": bubble.seq, "guid": bubble.guid, "chats": [{"guid": CHAT_GUID}]}
                for bubble in self.snapshot_bubbles() if query["chatGuid"] == CHAT_GUID
                and bubble.guid.lower().startswith(prefix[:-1].lower())]
        return self._answer(handler, call, 200, {"status": 200, "data": rows[:limit], "metadata": {
            "offset": 0, "limit": limit, "count": min(limit, len(rows)), "total": len(rows)}})


def cases():
    toast = "The toast recording has no list of names. Did you listen to the newest recording?"
    dinner = "What should I cook for dinner tonight? Theo cannot have dairy."
    cat = "Is Pebble too common a name for a cat?"
    a = ("a", toast, "toast-original", r"(?i)recording|draft|listen|toast|(list of|the) names")
    b = ("b", dinner, None, r"(?i)dinner|cook|curry|stir|taco|pasta|rice|noodle|soup|chili|dairy")
    c = ("c", cat, "cat-original", r"(?i)pebble|cat\b|biscuit|moth")
    clock = ("a", "Why is the kitchen clock an hour slow? Explain the clock problem.",
             "clock-original", r"(?i)clock")
    alarm = ("b", "The oven alarm is an hour late too. Explain the oven problem.",
             None, r"(?i)oven")
    return {
        "thread_then_plain": ("join", [a, b]),
        "plain_then_thread": ("join", [b, a]),
        "burst_thread_plain": ("burst", [c, b]),
        "burst_plain_thread": ("burst", [b, c]),
        "thread_then_thread": ("join", [a, c]),
        "burst_two_threads": ("burst", [a, c]),
        "shared_thread_then_plain": ("join", [clock, alarm]),
        "shared_plain_then_thread": ("join", [alarm, clock]),
        "shared_burst_thread_plain": ("burst", [clock, alarm]),
        "shared_burst_plain_thread": ("burst", [alarm, clock]),
        "control_plain": ("single", [b]),
        "control_thread": ("single", [c]),
        "control_same_place": ("burst", [b, ("d", "Suggest a dairy-free dessert too.", None,
                                                r"(?i)dessert")]),
    }


def specification(messages):
    return {"want": [[pattern, [key, original] if original else ["top"]]
                     for key, _, original, pattern in messages]}


def outcome(messages, events, errors, control=False, shared=False):
    if errors:
        return "ERROR"
    if shared:
        # Either answer may name both appliances, so the topic patterns can't tell them apart.
        # Only place and count decide: read the transcript for what each answer says.
        if len(events) != len(messages):
            return "missing" if len(events) < len(messages) else "duplicated"
        thread = next((key, original) for key, _, original, _ in messages if original)
        places = {"thread" if where in thread else where for where, _ in events}
        return "ok" if places == {"thread", "top"} else "misplaced"
    if control:
        allowed = messages[0][2]
        destination = {messages[0][0], allowed} if allowed else {"top"}
        if not events:
            return "missing"
        if len(events) != 1:
            return "duplicated"
        return "ok" if events[0][0] in destination else "misplaced"
    return grade(specification(messages), events)


def live_request(body, model):
    # The isolated moment offers no shell, network, account or file-mutating tools.
    # send_message and rest keep the released engine's schemas and execution paths.
    return dict(body, model=model, tools=[
        tool for tool in body.get("tools", [])
        if tool.get("function", {}).get("name") in ("send_message", "rest")
    ])


def bare(text):
    """Its words alone: the iMessage sense takes the markup out of what the model wrote."""
    return " ".join(re.findall(r"\w+", text.lower()))


def first_words(responses):
    """The lines a slow turn is asked for while they wait, written out or sent as a message: the
    engine delivers what follows MORE: (waiting.rs), and the answer still comes. They are listed
    for reading, and not graded as answers."""
    lines = set()
    for raw in responses:
        said, sent = "", {}
        for line in raw.split("\n"):  # splitlines() also cuts at characters JSON allows
            if not line.startswith("data: {"):
                continue
            for choice in json.loads(line[6:]).get("choices", []):
                delta = choice.get("delta") or {}
                said += delta.get("content") or ""
                for call in delta.get("tool_calls") or []:
                    arguments = (call.get("function") or {}).get("arguments") or ""
                    index = call.get("index", 0)
                    sent[index] = sent.get(index, "") + arguments
        texts = [said]
        for arguments in sent.values():
            try:
                texts.append(str(json.loads(arguments).get("text", "")))
            except (ValueError, AttributeError):
                continue
        lines |= {bare(text.strip()[5:]) for text in texts if text.strip()[:5].upper() == "MORE:"}
    return lines


def delivered_events(bubbles, calls):
    failed = [call for call in calls if call["method"] == "POST"
              and call["path"].endswith("/api/v1/message/text")
              and call.get("status") != 200]
    wrong_chat = [call for call in calls if call["method"] == "POST"
                  and call["path"].endswith("/api/v1/message/text")
                  and call.get("body", {}).get("chatGuid") != CHAT_GUID]
    events = [[bubble["reply_to"] or "top", bubble["text"]] for bubble in bubbles]
    if wrong_chat:
        events.append(["wrong-chat", "unexpected delivery destination"])
    return events, [f"{len(failed)} failed transport sends"] if failed else []


class MomentModel(ModelMock):
    """Same engine wire and tools; only the model alias and authorization change upstream."""

    def __init__(self, messages, mode, target):
        super().__init__()
        self.messages, self.mode, self.target = messages, mode, target
        self.arrived, self.proceed = threading.Event(), threading.Event()
        self.errors, self.responses = [], []
        # Two requests may run at once, so replies can finish out of order.
        self.replied_to = []
        self.limit_seconds = None
        self.seen_both = False
        self.opening_both = False
        self.sent_topics = set()

    def handle(self, handler, method):
        if method == "GET" and handler.path.endswith("/models"):
            return handler.send_json(200, model_catalog())
        if method != "POST" or not handler.path.endswith("/chat/completions"):
            return handler.send_json(404, {"error": {"message": "no fixture route"}})
        raw = read_request_body(handler)
        body = json.loads(raw)
        with self.lock:
            request = ModelRequest(len(self.requests) + 1, handler.path, body, {}, raw=raw)
            self.requests.append(request)
        text = "\n".join(request.all_texts())
        if request.is_quick_question():
            reply = Reply(text="A")
        elif request.is_second_look():
            # This trial scores the outward answer, not the independent second-look job.
            reply = Reply(tool_name="rest", tool_args={"reason": "nothing is missing"})
        else:
            self.seen_both |= all(words in text for _, words, _, _ in self.messages)
            if not self.arrived.is_set():
                self.opening_both = all(words in text for _, words, _, _ in self.messages)
                self.arrived.set()
                if self.mode == "join" and not self.proceed.wait(WORLD_SECONDS):
                    self.errors.append("fixture did not release the first model request")
                    return handler.send_json(503, {"error": {"message": self.errors[-1]}})
            if self.target:
                request.status = 200
                request.answered = True
                return self.forward(handler, body, request.seq)
            pending = [(key, original, pattern) for key, words, original, pattern in self.messages
                       if words in text and key not in self.sent_topics]
            if pending:
                key, original, pattern = pending[0]
                self.sent_topics.add(key)
                if len(self.messages) > 1 and all(not item[2] for item in self.messages):
                    self.sent_topics.update(item[0] for item in self.messages)
                topic = re.sub(r"[^a-z ]", "", pattern.split("|")[0].replace("(?i)", "")).strip()
                args = {"sense": "imessage", "conversation_id": CHAT_GUID,
                        "text": f"{topic}: here is the answer."}
                if original:
                    args["in_reply_to"] = key
                reply = Reply(tool_name="send_message", tool_args=args)
            else:
                reply = Reply(tool_name="rest", tool_args={"reason": "answered"})
        request.status = 200
        request.answered = True
        return handler.send_body(
            200, b"".join(f"data: {json.dumps(e)}\n\n".encode()
                          for e in completion_events(reply, f"mixed{request.seq}")) + b"data: [DONE]\n\n",
            "text/event-stream",
        )

    def forward(self, handler, body, number):
        if self.errors:
            return handler.send_json(503, {"error": {"message": self.errors[-1]}})
        upstream = live_request(body, self.target.model)
        patience = self.target.patience
        before = patience.left
        try:
            token, base = self.target.credentials(IN_TURN_WAIT_SECONDS)
        except (urllib.error.URLError, TimeoutError, ValueError) as error:
            self.limit_seconds = limit_seconds(error) if hasattr(error, "code") else None
            detail = f"provider authentication failed: {why(error)}"
            self.errors.append(detail)
            return handler.send_json(503, {"error": {"message": detail}})
        request = urllib.request.Request(
            base.rstrip("/") + "/chat/completions", data=json.dumps(upstream).encode(),
            headers=dict(provider_headers(self.target.config, token),
                         **{"Content-Type": "application/json", "X-Initiator": "user"}),
        )
        try:
            with patience.open(request, IN_TURN_WAIT_SECONDS - (before - patience.left)) as response:
                raw = response.read()
                content_type = response.headers.get("Content-Type", "text/event-stream")
            with self.lock:
                self.responses.append(raw.decode())
                self.replied_to.append(number)
            return handler.send_body(200, raw, content_type)
        except (urllib.error.URLError, TimeoutError) as error:
            self.limit_seconds = limit_seconds(error) if hasattr(error, "code") else None
            detail = f"provider request failed: {why(error)}"
            self.errors.append(detail)
            return handler.send_json(503, {"error": {"message": detail}})


def play(name, mode, messages, ctx, target):
    result = {"case": name, "model": target.model if target else "stand-in"}
    kind = name.startswith("control_"), name.startswith("shared_")
    with World(name, ctx) as world:
        world.bb.stop()
        world.bb = MomentBubbles(world.bb.password)
        world._servers.callback(world.bb.stop)
        world.bb.start()
        world.model.stop()
        world.model = MomentModel(messages, mode, target)
        world._servers.callback(world.model.stop)
        world.model.start()
        world.credential_file.write_text(json.dumps(
            {"token": "synthetic-mixed-token", "base_url": world.model.url}))
        # Facts are invented; shared-cause cases have one explanation for both appliances.
        (world.bundle / "psyche" / "TACIT.md").write_text(
            "# Household facts\nThe newest toast recording has not been transcribed. "
            "Pebble is a perfectly good cat name. Rice and chickpeas are in the pantry. "
            "The kitchen clock and oven were both left on standard time after daylight saving. "
            "Both need their time advanced one hour.\n")
        before = seed_originals(world, messages)
        world.start()
        first = messages[0]
        joined = False
        try:
            statuses = [world.deliver(first[0], first[1], first[2])]
            if mode == "join":
                if not world.model.arrived.wait(WORLD_SECONDS):
                    raise HarnessError("first outward model request never arrived")
            statuses += [world.deliver(key, words, original)
                         for key, words, original, _ in messages[1:]]
        finally:
            world.model.proceed.set()
        errors = world.model.errors
        if any(status != 200 for status in statuses):
            errors.append(f"inbound webhook statuses: {statuses}")
        if not wait_until(lambda: world.turn_status(imessage_turn_key(first[0]))
                          in ("completed", "abandoned"), WORLD_SECONDS):
            errors.append("outward turn did not finish within the fixture deadline")
        elif world.turn_status(imessage_turn_key(first[0])) == "abandoned":
            errors.append("outward turn was abandoned")
        if mode == "burst" and not world.model.opening_both:
            errors.append("the actual opening request did not hold the complete burst")
        if mode == "join":
            second = imessage_turn_key(messages[1][0])
            if not wait_until(lambda: joined_message(world, imessage_turn_key(first[0]), second)
                              or world.turn_status(second) in ("completed", "abandoned"),
                              WORLD_SECONDS):
                errors.append("the second message neither joined nor finished a turn of its own")
            joined = joined_message(world, imessage_turn_key(first[0]), second)
            if not joined and world.turn_status(second) == "abandoned":
                errors.append("the second message's own turn was abandoned")
        if mode != "single" and not world.model.seen_both:
            errors.append("the actual model requests never held both fixture messages")
        with world.bb.lock:
            bubbles = [bubble.to_json() for bubble in world.bb.bubbles
                       if bubble.sender == "agent" and bubble.seq > before]
            calls = list(world.bb.calls)
        events, send_errors = delivered_events(bubbles, calls)
        errors.extend(send_errors)
        early = first_words(world.model.responses)
        first = [event for event in events if bare(event[1]) in early]
        events = [event for event in events if event not in first]
        result.update(
            events=events, first_words=first, deliveries=bubbles, transport_calls=calls,
            errors=list(errors),
            receipts=delivery_receipts(world),
            requests=[request.body for request in world.model.requests],
            limit_seconds=world.model.limit_seconds,
            # A model that answers in plain text ends its turn, and the second message gets its own.
            own_turn=mode == "join" and not joined,
            delivered=outcome(messages, events, [], *kind),
            responses=world.model.responses, replied_to=world.model.replied_to,
            opening_both=world.model.opening_both,
            verdict=outcome(messages, events, errors, *kind),
        )
    return result


def play_through_limits(play_once, patience):
    """Replays a round a rate limit broke. Returns the broken ones too, so no miss goes unseen."""
    broken = []
    while True:
        result = play_once()
        seconds = result.get("limit_seconds")
        if seconds is None or not patience.wait(seconds, BETWEEN_TURNS_WAIT_SECONDS):
            return result, broken
        broken.append(dict(result, replayed=True))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--archive", type=Path, required=True)
    parser.add_argument("--checksums", type=Path, required=True)
    parser.add_argument("--release", required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--secrets-file", type=Path)
    parser.add_argument("--rounds", type=int, default=1)
    parser.add_argument("--model", default="", help="only models with this in their name")
    parser.add_argument("--only", default="", help="only cases matching this regular expression")
    args = parser.parse_args()
    chosen = {name: case for name, case in cases().items() if re.search(args.only, name)}
    if not chosen:
        parser.error(f"no case matches {args.only!r}; there are: {', '.join(cases())}")
    if args.rounds < 1:
        parser.error("rounds must be positive")
    args.output.mkdir()
    digest = unpack(args.archive, args.checksums, args.output / "bin")
    ctx = Context(args.output / "bin")
    with World("version", ctx) as world:
        version = version_in_profile(world, args.release)
    print(f"### Mixed replies: {args.release}\n\nVersion: `{version.strip()}`  \nArchive SHA-256: `{digest}`\n")
    selected, skipped = [], []
    if args.secrets_file:
        secrets = json.loads(args.secrets_file.read_text())
        args.secrets_file.unlink()
        selected, skipped = targets(secrets)
        skipped += [f"{model}: not asked for" for model, _ in selected if args.model not in model]
        selected = [item for item in selected if args.model in item[0]]
        if not selected:
            raise ValueError("secrets file names no supported live model")
    patience = Patience()
    models, catalog_skips, catalog_errors = discover_models(selected, patience)
    skipped.extend(catalog_skips)
    (args.output / "catalog-errors.json").write_text(json.dumps(catalog_errors, indent=2))
    for error in catalog_errors:
        print(f"ERROR: {error['model']}: {error['step']} request failed: {error['error']}")
    if catalog_errors:
        print("No live turns were attempted after the catalog refusal; acceptance is unverified.")
        return 1
    if args.secrets_file and not models:
        for note in skipped:
            print(f"Skipped: {note}")
        raise ValueError("no configured live model offers chat completions")
    print(f"Matrix: {len(chosen)} cases x {args.rounds} rounds x {len(models) or 1} models.\n")
    for note in skipped:
        print(f"Skipped: {note}\n")
    print("| case | model | ok | misses | errors | replayed after a rate limit | "
          "second message got its own turn | first words | reasons |")
    print("|---|---|---:|---:|---:|---:|---:|---:|---|")
    results = []
    refused = False
    for target in models or [None]:
        for name, (mode, messages) in chosen.items():
            counts, replayed, own_turns, first = Counter(), 0, 0, 0
            for _ in range(args.rounds):
                result, broken = play_through_limits(
                    lambda: play(name, mode, messages, ctx, target), patience)
                replayed += len(broken)
                results.extend(broken + [result])
                counts[result["verdict"]] += 1
                own_turns += result["own_turn"]
                first += bool(result["first_words"])
                (args.output / "results.json").write_text(json.dumps(results, indent=2))
                if any(error.startswith("provider") for error in result["errors"]):
                    refused = True
                    break
            ok, errors = counts.pop("ok", 0), counts.pop("ERROR", 0)
            print(f"| {name} | {target.model if target else 'stand-in'} | {ok} | "
                  f"{sum(counts.values())} | {errors} | {replayed} | {own_turns} | {first} | {dict(counts)} |",
                  flush=True)
            if refused:
                break
        if refused:
            print("\nRemaining cases and models were not attempted after a provider refusal.")
            break
    print("\n### Actual destinations and receipts\n")
    for index, result in enumerate(results, 1):
        dropped = (f" (broken by a rate limit and replayed; not counted; what it had delivered scores "
                   f"`{result['delivered']}`)" if result.get("replayed") else "")
        print(f"{index}. {result['case']}, {result['model']}: `{result['verdict']}`{dropped}; "
              f"destinations `{[event[0] for event in result['events']]}`; "
              f"first words `{result['first_words']}`; "
              f"receipts `{result['receipts']}`; errors `{result['errors']}`.")
    print("\nRead results.json for every actual message and original model request. "
          "A model miss does not fail this workflow; errors leave acceptance unverified. "
          "Live calls offer only the released send_message and rest schemas. "
          "Controls and shared-cause cases check destination and count, not what an answer says. "
          "First words are counted apart: read them for an answer in the wrong place. "
          "Telegram is not exercised.")
    return int(bool(catalog_errors) or any(
        result["errors"] for result in results if not result.get("replayed")))


if __name__ == "__main__":
    raise SystemExit(main())
