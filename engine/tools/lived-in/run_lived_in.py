#!/usr/bin/env python3
"""Lived-in release gate: a synthetic week in an agent's life, run against the real binaries.

Launches the compiled `ouro-v2` daemon, `sense-imessage`, `sense-ahp` (for the cross-sense
scenario), `sense-a2a` (for the agent-to-agent health scenario) and `sense-teams` (against a
loopback stand-in for Teams that keeps its streaming rules) against a throwaway synthetic bundle
(`synthetic-slugger.ouro`, zero real data) with its real SQLite WAL store, a loopback
BlueBubbles server that records every call the sense makes and can inject faults, a loopback
OpenAI-compatible model server that streams scripted replies (or rate-limits, or drops a stream
mid-tool-call) and records every prompt, byte for byte, and a synthetic stdio MCP server that
crashes after its first call. Each scenario checks what the recipient would actually see, what the
model was actually shown, and what the owner's own `ouro-v2` commands report about the world,
remember from it, copy of it and repair in it.

Usage:
  run_lived_in.py [--scenario all|ID[,ID...]] [--mode audit|strict]
                  [--bin-dir DIR] [--output PATH] [--summary PATH] [--keep-artifacts]
                  [--artifacts-dir DIR] [--edit-stall-seconds N]

Modes: `audit` prints the JSON scorecard and exits 0 whatever the scenarios found (use it to
measure a build, including main before a fix); `strict` prints the same scorecard and exits 1
when any scenario fails (use it as the release gate). Exit 2 means the harness could not run.
Progress goes to stderr; stdout carries only the scorecard. Python 3 standard library only.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import http.client
import http.server
import json
import os
import random
import re
import shutil
import socket
import sqlite3
import stat
import struct
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import zlib
from contextlib import ExitStack
from dataclasses import dataclass, field, replace
from datetime import datetime
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional, Tuple
from zoneinfo import ZoneInfo

from agent_run import AgentRun, Child

ENGINE_DIR = Path(__file__).resolve().parents[2]
REPO_DIR = ENGINE_DIR.parent
# A two-second QuickTime clip with sound, as an iPhone sends video.
MOV = (ENGINE_DIR / "crates/ouro-sense-host/tests/fixtures/IMG_0524.mov").read_bytes()
BINARIES = ("ouro-v2", "sense-imessage", "sense-ahp", "sense-a2a", "sense-teams")
BUILD_COMMAND = ("cargo build --config engine/.cargo/config.toml --manifest-path engine/Cargo.toml "
                 + " ".join(f"--bin {name}" for name in BINARIES))

AGENT_NAME = "synthetic-slugger"
MODEL_ID = "lived-in-model"
FRIEND_ID = "friend-alex"
FRIEND_NAME = "Alex Synthetic"
# 555-0100..555-0199 numbers are reserved for fiction, so this handle reaches nobody.
FRIEND_HANDLE = "+12025550143"
CHAT_GUID = f"iMessage;-;{FRIEND_HANDLE}"
# The second sense of the cross-sense scenario: a real sense that needs nothing but a loopback port.
SECOND_SENSE = "ahp"
SCENARIO_IDS = ("A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P",
                "R", "S", "T", "U", "V", "W", "X", "Y", "Z", "AA", "AB", "AC", "AD", "AE", "AF",
                "AG", "AH", "AI", "AJ", "AK")
# Scenarios that mostly wait run on a thread of their own, beside the others, each in worlds of its
# own (`run`): N lets a look-up run for minutes, V waits for one copy to take over another, AI
# waits for a restart, as AG does, and AK waits for timers to come due while no daemon runs.
ALONGSIDE = frozenset({"N", "V", "AI", "AK"})
# The provider token in the world's credential file: the fake model ignores it, but no command,
# report or reply may ever show it.
PROVIDER_TOKEN = "lived-in-synthetic-token"
# Scenario AJ: the sign-in its provider starts refusing, and the one the owner stores instead. A
# waiting turn asks again by itself only every 60 s (`ASK_AGAIN` in ouro-daemon's
# refused_sign_in.rs), so an answer well inside that came from being told of the new one.
# 30 s: ouroboros-host-card-e972b7aea662 on 2027-01-02 (ouroboros#3800), a guess: half of that.
OLD_SIGN_IN = "lived-in-first-sign-in"
NEW_SIGN_IN = "lived-in-second-sign-in"
SIGNED_IN_AGAIN_SECONDS = 30.0

EDIT_STALL_SECONDS = 20.0
GRACE_SECONDS = 3.0
# How long a process gets to start inside a scenario.
# 60 s: ouroboros-host-ouroboros-3953 on 2026-12-27 (ouroboros#3787), as long as `ouro-v2 up` waits
# (`UP_ANSWERS`), since a daemon now gives a slow Desk 45 s; derived.
START_SECONDS = 60.0
# How long each binary gets for its first start, before any scenario runs (see `warm_up`).
FIRST_START_SECONDS = 120.0
# How long one try at downloading Desk gets, and how many there are, before any scenario runs (see
# `fetch_desk`). ouroboros-host-ouroboros-3847 chose both on 2026-12-27 (ouroboros#3944): a
# download takes seconds, and a runner that couldn't reach GitHub got it back within about a
# minute. A guess, from one run.
DESK_FETCH_SECONDS = 60.0
DESK_FETCH_TRIES = 3
# The same for the release before, about 26 MB, which AG starts on. A guess, from the same run.
RELEASE_FETCH_SECONDS = 120.0
RELEASE_FETCH_TRIES = 3
RESTART_WAIT_SECONDS = 3.0
# How long a sense that just connected gets to reconcile before a held turn goes on.
RECONCILE_SECONDS = 2.0
# The longest a held model reply waits for its release, so a stuck scenario cannot hang the run.
HOLD_LIMIT_SECONDS = 30.0
# The longest BlueBubbles holds a text send. Both the sense's request and the daemon's wait for
# the sense time out at 15s, so a held send is released well inside that and is never retried.
SEND_HOLD_LIMIT_SECONDS = 10.0
# How long a turn gets to settle in the turn journal after its reply is on screen.
SETTLE_SECONDS = 15.0
MAX_SOCKET_PATH_BYTES = 100
STREAM_TEMP_PREFIX = "ouro:stream:"
# How the host says it could not use an attachment, now and in builds before it took every type.
REJECTION_NOTES = ("could not be used:", "[attachment rejected")
HABIT_ID = "lived-in-check"
HABIT_PROMPT = "[Habit: Lived-in check"
HABIT_TOKEN = "lived-in-habit-ok"
HABIT_COMMAND = f"echo {HABIT_TOKEN}"
SCREENSHOT_NAME = "train-times.png"
# The harness's per-turn evidence block, which opens a user turn's text (`ouro_mind::prompt`).
TURN_CONTEXT_OPEN = '<turn_context source="harness" scope="current_turn"'
TURN_CONTEXT_CLOSE = "</turn_context>"
# `ouro-v2 doctor --json`'s counts-only runtime scorecard (`data.self_healing`).
SELF_HEALING_SCHEMA = "ouro.self_healing.v1"
# Its only text: its schema, its state-db word, its breach codes and, on a Mac, one of the words for
# Apple's push connection (`ApplePush` in ouro-daemon's imessage_health.rs). Everything else is a count.
SELF_HEALING_LABELS = ("schema", "state_db")
APPLE_PUSH_PATH = "imessage_probe.apple_push"
APPLE_PUSH_WORDS = ("receiving", "quiet", "connecting", "retrying", "unavailable")
# What doctor says of each enabled sense while the agent's daemon is stopped.
STOPPED_CODE = "daemon_not_running"
# How long one `ouro-v2` command the owner runs gets before the harness gives up on it.
CLI_SECONDS = 60.0
# Scenario L: what the owner adds while the agent runs, a line in TACIT.md and a hook's note.
TACIT_EDIT = "Lead with the platform number, then anything else.\n"
HOOK_NOTE = "Owner note from a hook: travelling this week."
# Scenario M: the Markdown markers its reply holds before `sense-imessage` formats it for a phone,
# and none after (the reply has no `#` of its own, so any `#` left is a heading marker).
MARKDOWN_MARKERS = ("#", "**", "](")
# Scenario N: how long the look-up runs, and how soon each message is answered meanwhile. Both are
# ouroboros#5551's: a read that takes 90 s, and a first word within 15.
LOOK_SECONDS = 90.0
FIRST_WORD_SECONDS = 15.0
# How soon a text is answered while a job works (AE). Ari asked on 2026-12-29 that slow replies be
# fixed first; ouroboros#4683 reads that as seconds, and this leaves room for a busy runner.
ANSWER_WHILE_WORKING_SECONDS = 15.0
# Scenario O: the wait a rate-limiting provider asks for. A failed turn's note goes only to the
# owner, in their own chat, and starts with this (`ouro_sense_host::host`); a friend who is not
# the owner hears nothing about it.
RETRY_AFTER_SECONDS = 1
OWNER_FAILURE_NOTE = "A turn in "
# How long scenario O waits for the answer: both waits are inside the turn, about 2s together.
FAULTED_ANSWER_SECONDS = 30.0
# Scenario P: the synthetic stdio MCP server in the bundle's `agent.json`, its one tool as the
# daemon names it for the model, and the exit code of its first process, which dies right after
# answering its first call.
MCP_SERVER = "pinger"
MCP_TOOL = f"mcp__{MCP_SERVER}__ping"
# How ouro-v2 names a tool the model found: chat completions has no tool references of its own.
FOUND_MCP_TOOL = f"use_tool name={MCP_TOOL}, input schema:"
MCP_CRASH_CODE = 3
# Scenario V: the habit two copies of the agent share, and the file its run writes.
COPIES_HABIT_ID = "copies-pulse"
COPIES_HABIT_PROMPT = "[Habit: Copies pulse"
# Each write the habit's model asks for names a file of its own (`copies-pulse-effect-<machine>-
# <n>.txt`), so every run of the tool leaves one: a repeat can't hide by writing the same file.
COPIES_EFFECT = "copies-pulse-effect-"
# How long a run may stand still before another copy goes ahead (`heart::copies`' `SILENT`), and
# the engine README's bound on a takeover: a run a lost copy was in is finished within 4 minutes
# of its last note, plus however long the run itself takes.
COPIES_SILENT_SECONDS = 180.0
TAKEOVER_BOUND_SECONDS = 240.0
# Scenario R: the habit note the owner wrote by hand, with no frontmatter (the em dash checks that
# a body beyond ASCII is kept byte for byte), the title `doctor --fix` takes from its first
# heading, and the code of each repair `doctor --fix` makes (`ouro_cli::doctor_fix`).
NOTE_HABIT = "# Water the plants\nEvery few days, check the soil — not the leaves.\n"
NOTE_TITLE = "Water the plants"
FIX_CODES = ("state_permissions_loose", "state_dir_missing", "sense_token_permissions_loose",
             "habit_frontmatter_missing")
# Scenario S: the friend's request, with an API key pasted in by mistake (`{key}`, made up at run
# time by `planted_key`, so no key-shaped text sits in the repository), and the agent's promise,
# said in passing, which the harness writes no record of. What the owner's
# commands print shows the key as the redactor writes it (`ouro_core::redact`).
PROMISE_ASK = "Can you send me the coffee order summary? The vendor key is {key}"
PROMISE = "I'll send you the coffee order summary by Friday."
REDACTED_KEY = "[REDACTED:anthropic]"
# The conversation's canonical session id, `<sense>:<chat>`, which `ouro-v2 sessions` lists
# (its history file is named by a stand-in, as the id holds characters a file name cannot).
IMESSAGE_SESSION = f"imessage:{CHAT_GUID}"
# Scenario T: `POST /v1/backup` writes `state/backups/ouro-<UTC time to the ms>Z.db` and keeps
# this many by default (`ouro_arc::backup`).
BACKUP_NAME = re.compile(r"ouro-\d{8}T\d{6}\.\d{3}Z\.db")
BACKUP_KEEP = 7
# Scenario U: the agent-to-agent sense. sense-a2a keeps its signing key in the OS keychain, or,
# on a machine with none, in files only this OS user can read (`--plaintext-key-dir`). The gate
# never touches this machine's real keychain: on macOS it makes a throwaway login keychain in the
# world's own HOME, which `/usr/bin/security` then uses as its default, under a service name no
# real install uses; elsewhere sense-a2a runs on a PATH with no `secret-tool`, so it finds no
# Secret Service and keeps its key in the world's key folder.
A2A_SENSE = "a2a"
A2A_KEYCHAIN_SERVICE = "bot.ouro.lived-in"
SECURITY = "/usr/bin/security"
# A documentation address (TEST-NET-3) for the proxy header of a request from elsewhere.
PROXIED_FROM = "203.0.113.9"
# What `ouro-v2 doctor` exits with when it has findings (`EXIT_FINDINGS`, `ouro_cli::ax`).
DOCTOR_FINDINGS_EXIT = 3
# Scenario W: three habits that are due every 20s, so each is due again by the scheduler's next
# tick, 30s after the one at startup (`DEFAULT_SCHEDULER_TICK` in `ouro_daemon::scheduler`). The
# owner pauses one in its file and deletes another's file between the two ticks.
TICK_SECONDS = 30.0
TICK_CADENCE = "20s"
KEPT_HABIT, PAUSED_HABIT, RETIRED_HABIT = "kept-check", "paused-check", "retired-check"
HABIT_TITLES = {KEPT_HABIT: "Kept check", PAUSED_HABIT: "Paused check",
                RETIRED_HABIT: "Retired check"}
# Scenario X: the Control API session its streamed turns run in, how far apart the model sends
# the pieces of each reply, and how soon a cancelled turn must stop: the model call ends at its
# next piece, then the turn at its current step.
STREAM_SESSION = "lived-in-stream"
STREAM_PIECE_SECONDS = 0.6
SLOW_PIECE_SECONDS = 0.5
SLOW_PIECES = 40
CANCEL_STOP_SECONDS = 5.0
# Scenario Y: the agent's core tables, whose records `ouro-v2 backup verify` counts
# (`ouro_cli::backup_cli`), and the habit the owner keeps paused, so it is stored but never runs.
CORE_TABLES = ("episodes", "obligations", "cares", "intentions", "habits")
BACKUP_HABIT = "weekly-review"
# Scenario Z: the friend's chat in Teams, and the made-up app the sense serves there.
TEAMS_SENSE = "teams"
TEAMS_APP_ID = "00000000-0000-0000-0000-0000000011ed"
TEAMS_TENANT = "lived-in-tenant"
TEAMS_USER = "lived-in-alex"
TEAMS_CHAT = "a:lived-in-chat"


class HarnessError(Exception):
    """The harness itself could not set up or drive the world (not a scenario finding)."""


def log(message: str) -> None:
    print(f"[lived-in] {message}", file=sys.stderr, flush=True)


def norm(text: str) -> str:
    return " ".join(text.split())


def wait_until(predicate: Callable[[], Any], timeout: float, interval: float = 0.1) -> bool:
    deadline = time.monotonic() + timeout
    while True:
        if predicate():
            return True
        if time.monotonic() >= deadline:
            return False
        time.sleep(interval)


def free_port() -> int:
    """A loopback port nothing listens on, from below the ports systems give outgoing connections
    (Linux from 32768, macOS and Windows from 49152): one of those could be taken by any program's
    connection before the program meant to listen there starts."""
    for port in random.sample(range(20000, 32768), 100):
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
            try:
                s.bind(("127.0.0.1", port))
            except OSError:
                continue
            return port
    raise HarnessError("no free loopback port between 20000 and 32767")


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 16), b""):
            digest.update(chunk)
    return digest.hexdigest()


def synthetic_png(width: int = 4, height: int = 4, rgb: Tuple[int, int, int] = (46, 139, 87)) -> bytes:
    """A valid, tiny RGB PNG (signature, IHDR, IDAT, IEND with correct CRCs)."""

    def chunk(tag: bytes, data: bytes) -> bytes:
        crc = zlib.crc32(tag + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", crc)

    raw = b"".join(b"\x00" + bytes(rgb) * width for _ in range(height))
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(raw))
        + chunk(b"IEND", b"")
    )


# --------------------------------------------------------------------------------------------
# Loopback HTTP plumbing
# --------------------------------------------------------------------------------------------

_OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def http_request(
    method: str,
    url: str,
    body: Optional[Any] = None,
    headers: Optional[Dict[str, str]] = None,
    timeout: float = 10.0,
) -> Tuple[int, Any]:
    """Loopback JSON request that never goes through a proxy; returns (status, parsed body)."""
    data = None if body is None else json.dumps(body).encode()
    req = urllib.request.Request(url, data=data, method=method)
    for key, value in (headers or {}).items():
        req.add_header(key, value)
    if data is not None:
        req.add_header("Content-Type", "application/json")
    try:
        with _OPENER.open(req, timeout=timeout) as resp:
            status, raw = resp.status, resp.read()
    except urllib.error.HTTPError as err:
        status, raw = err.code, err.read()
    text = raw.decode("utf-8", errors="replace")
    try:
        return status, json.loads(text) if text else None
    except ValueError:
        return status, text


def read_request_body(handler: http.server.BaseHTTPRequestHandler) -> bytes:
    if "chunked" in (handler.headers.get("Transfer-Encoding") or "").lower():
        out = bytearray()
        while True:
            line = handler.rfile.readline()
            size = int(line.split(b";")[0].strip() or b"0", 16)
            if size == 0:
                while handler.rfile.readline() not in (b"\r\n", b"\n", b""):
                    pass
                return bytes(out)
            out += handler.rfile.read(size)
            handler.rfile.readline()
    length = int(handler.headers.get("Content-Length") or 0)
    return handler.rfile.read(length) if length > 0 else b""


def parse_multipart(body: bytes, content_type: str) -> Dict[str, Any]:
    """Summarizes a multipart/form-data body: text fields verbatim, files by name, type, size and
    digest. Each file's exact bytes are under its `data`, for the caller to keep out of any
    record it serializes."""
    match = re.search(r'boundary="?([^";]+)"?', content_type or "")
    if not match:
        return {"fields": {}, "files": []}
    boundary = b"--" + match.group(1).encode()
    fields: Dict[str, str] = {}
    files: List[Dict[str, Any]] = []
    for part in body.split(boundary)[1:]:
        if part.startswith(b"--"):
            break
        head, _, data = part.lstrip(b"\r\n").partition(b"\r\n\r\n")
        if data.endswith(b"\r\n"):
            data = data[:-2]
        headers = head.decode("utf-8", errors="replace")
        name = re.search(r'name="([^"]*)"', headers)
        filename = re.search(r'filename="([^"]*)"', headers)
        part_type = re.search(r"(?im)^content-type:\s*([^\r\n;]+)", headers)
        if filename:
            files.append(
                {
                    "field": name.group(1) if name else "",
                    "filename": filename.group(1),
                    "content_type": part_type.group(1).strip() if part_type else "",
                    "bytes": len(data),
                    "sha256": hashlib.sha256(data).hexdigest(),
                    "data": data,
                }
            )
        elif name:
            fields[name.group(1)] = data.decode("utf-8", errors="replace")
    return {"fields": fields, "files": files}


_JSON_DECODER = json.JSONDecoder()


def _skip_json_space(text: str, i: int) -> int:
    while i < len(text) and text[i] in " \t\r\n":
        i += 1
    return i


def raw_json_parts(text: str) -> Any:
    """The members of a JSON object (a dict) or the items of a JSON array (a list), each as the
    exact text it was sent as, so two requests can be compared byte for byte. Raises ValueError
    when `text` is not one JSON object or array."""
    i = _skip_json_space(text, 0)
    opener = text[i:i + 1]
    if opener not in ("{", "["):
        raise ValueError("not a JSON object or array")
    closer = "}" if opener == "{" else "]"
    members: Dict[str, str] = {}
    items: List[str] = []
    i = _skip_json_space(text, i + 1)
    empty = text[i:i + 1] == closer
    while not empty:
        if opener == "{":
            key, i = _JSON_DECODER.raw_decode(text, i)
            if not isinstance(key, str):
                raise ValueError(f"an object key is not a string at offset {i}")
            i = _skip_json_space(text, i)
            if text[i:i + 1] != ":":
                raise ValueError(f"expected ':' at offset {i}")
            i = _skip_json_space(text, i + 1)
        start = i
        _, i = _JSON_DECODER.raw_decode(text, i)
        if opener == "{":
            members[key] = text[start:i]
        else:
            items.append(text[start:i])
        i = _skip_json_space(text, i)
        if text[i:i + 1] == closer:
            break
        if text[i:i + 1] != ",":
            raise ValueError(f"expected ',' or {closer!r} at offset {i}")
        i = _skip_json_space(text, i + 1)
    if _skip_json_space(text, i + 1) != len(text):
        raise ValueError(f"text after the closing {closer!r}")
    return members if opener == "{" else items


class _Server(http.server.ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True
    owner: Any = None


class _Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def log_message(self, format: str, *args: Any) -> None:  # noqa: A002 - stdlib signature
        return

    def _dispatch(self) -> None:
        try:
            self.server.owner.handle(self, self.command)  # type: ignore[attr-defined]
        except (BrokenPipeError, ConnectionResetError):
            return

    do_GET = do_POST = do_PUT = do_DELETE = _dispatch

    def send_body(self, status: int, data: bytes, content_type: str,
                  headers: Optional[Dict[str, str]] = None) -> None:
        try:
            self.send_response(status)
            for name, value in (headers or {}).items():
                self.send_header(name, value)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(data)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError):
            return

    def send_json(self, status: int, payload: Any) -> None:
        self.send_body(status, json.dumps(payload).encode(), "application/json")


class LoopbackServer:
    """A threaded HTTP server on 127.0.0.1:<free port>, dispatching to `owner.handle`."""

    def __init__(self, owner: Any) -> None:
        self.httpd = _Server(("127.0.0.1", 0), _Handler)
        self.httpd.owner = owner
        self.port = int(self.httpd.server_address[1])
        self.thread = threading.Thread(
            target=self.httpd.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True
        )

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.port}"

    def start(self) -> None:
        self.thread.start()

    def stop(self) -> None:
        if self.thread.ident is not None:
            self.httpd.shutdown()
            self.thread.join(timeout=5)
        self.httpd.server_close()


# --------------------------------------------------------------------------------------------
# Fake BlueBubbles server: records every call, models what the recipient sees, injects faults
# --------------------------------------------------------------------------------------------


@dataclass
class Bubble:
    """One message on the recipient's screen; `text` is what it shows now."""

    seq: int
    sender: str  # "them" (the friend) or "agent"
    guid: str
    text: str
    kind: str = "text"  # "text" or "attachment"
    temp_guid: str = ""
    reply_to: Optional[str] = None
    thread_originator: Optional[str] = None
    edits_applied: int = 0
    edits_failed: int = 0

    def to_json(self) -> Dict[str, Any]:
        return {
            "seq": self.seq,
            "sender": self.sender,
            "guid": self.guid,
            "text": self.text,
            "kind": self.kind,
            "temp_guid": self.temp_guid,
            "reply_to": self.reply_to,
            "thread_originator": self.thread_originator,
            "edits_applied": self.edits_applied,
            "edits_failed": self.edits_failed,
        }


class BlueBubblesMock:
    """Loopback BlueBubbles REST API as `sense-imessage` calls it.

    Every request is recorded (the password is checked, never stored). Sends create bubbles,
    successful edits change a bubble's text, failed edits leave it as it was, so `bubbles` is
    exactly what the friend's phone would show. `edit_fault` is None, "stall" (hold the edit for
    `edit_stall_s` seconds, then answer 504) or "504" (answer 504 at once). While `hold_sends` is
    set to an event, a text send is recorded at once but delivered and answered only once the
    event is set (at most `SEND_HOLD_LIMIT_SECONDS` later), keeping it in flight. An attachment
    upload is summarized in its call and its file's exact bytes kept in `uploads`, by call `seq`.
    While `history` is a list, the Messages database holds each message the friend sent, in row
    order, for the sense to find one whose webhook it refused. Otherwise it reads as empty. The sense
    asks within a second of starting and its next heartbeat carries a refusal, so one turned `doctor`
    red in a scenario that was still running by then.
    """

    def __init__(self, password: str, edit_fault: Optional[str] = None,
                 edit_stall_s: float = EDIT_STALL_SECONDS) -> None:
        if edit_fault not in (None, "stall", "504"):
            raise ValueError(f"unknown edit fault {edit_fault!r}")
        self.password = password
        self.edit_fault = edit_fault
        self.edit_stall_s = edit_stall_s
        self.hold_sends: Optional[threading.Event] = None
        self.history: Optional[List[Dict[str, Any]]] = None
        self.chats: Dict[str, Dict[str, Any]] = {}
        self.lock = threading.Lock()
        self.calls: List[Dict[str, Any]] = []
        self.bubbles: List[Bubble] = []
        self.attachments: Dict[str, Tuple[bytes, str]] = {}
        self.uploads: Dict[int, bytes] = {}
        self.stopping = threading.Event()
        self._seq = 0
        self._started = time.monotonic()
        self.server = LoopbackServer(self)

    @property
    def url(self) -> str:
        return self.server.url

    def start(self) -> "BlueBubblesMock":
        self.server.start()
        return self

    def stop(self) -> None:
        self.stopping.set()
        self.server.stop()

    def serve_attachment(self, guid: str, data: bytes, mime: str) -> None:
        with self.lock:
            self.attachments[guid] = (data, mime)

    def _next_seq(self) -> int:
        self._seq += 1
        return self._seq

    def add_inbound(self, guid: str, text: str, thread_originator: Optional[str] = None) -> None:
        with self.lock:
            self.bubbles.append(
                Bubble(self._next_seq(), "them", guid, text, thread_originator=thread_originator)
            )

    def _add_agent_bubble(self, text: str, kind: str, temp_guid: str, reply_to: Optional[str]) -> str:
        with self.lock:
            seq = self._next_seq()
            guid = f"bb-out-{seq}"
            self.bubbles.append(Bubble(seq, "agent", guid, text, kind, temp_guid, reply_to))
            return guid

    def _bubble(self, guid: str) -> Optional[Bubble]:
        for bubble in self.bubbles:
            if bubble.guid == guid:
                return bubble
        return None

    def agent_bubbles_after(self, inbound_guid: str) -> List[Bubble]:
        """The agent's bubbles after `inbound_guid`, up to the friend's next message."""
        with self.lock:
            out: List[Bubble] = []
            seen = False
            for bubble in self.bubbles:
                if bubble.sender == "them":
                    if seen:
                        break
                    seen = bubble.guid == inbound_guid
                elif seen:
                    out.append(bubble)
            return out

    def agent_bubbles_with(self, text: str) -> List[Bubble]:
        with self.lock:
            return [b for b in self.bubbles if b.sender == "agent" and norm(b.text) == norm(text)]

    def calls_where(self, method: str, pattern: str) -> List[Dict[str, Any]]:
        regex = re.compile(pattern)
        with self.lock:
            return [c for c in self.calls if c["method"] == method and regex.fullmatch(c["path"])]

    def snapshot_bubbles(self) -> List[Bubble]:
        """Every bubble on every chat, in order."""
        with self.lock:
            return list(self.bubbles)

    def snapshot(self) -> Dict[str, Any]:
        with self.lock:
            return {
                "calls": [dict(c) for c in self.calls],
                "bubbles": [b.to_json() for b in self.bubbles],
            }

    def handle(self, h: _Handler, method: str) -> None:
        parts = urllib.parse.urlsplit(h.path)
        path = parts.path
        query = urllib.parse.parse_qs(parts.query)
        body = read_request_body(h)
        authorized = query.get("password", [None])[0] == self.password
        content_type = h.headers.get("Content-Type") or ""
        files: List[bytes] = []
        if "multipart/form-data" in content_type:
            summary: Any = parse_multipart(body, content_type)
            files = [part.pop("data") for part in summary["files"]]
        else:
            try:
                summary = json.loads(body.decode("utf-8")) if body else None
            except ValueError:
                summary = {"raw_bytes": len(body)}
        call = {
            "seq": 0,
            "at_s": round(time.monotonic() - self._started, 3),
            "method": method,
            "path": path,
            "query": {k: v[0] for k, v in query.items() if k != "password"},
            "authorized": authorized,
            "body": summary,
            "status": None,
            "outcome": None,
        }
        with self.lock:
            call["seq"] = len(self.calls) + 1
            self.calls.append(call)
        if not authorized:
            return self._answer(h, call, 401, {"status": 401, "message": "Unauthorized"})
        segs = [urllib.parse.unquote(s) for s in path.strip("/").split("/")]
        if segs[:2] != ["api", "v1"]:
            return self._answer(h, call, 404, {"status": 404, "message": "Not found"})
        rest = segs[2:]
        if method == "GET" and rest == ["server", "info"]:
            return self._answer(h, call, 200, {"status": 200, "message": "Success", "data": {
                "private_api": True, "helper_connected": True, "server_version": "synthetic"}})
        if method == "GET" and len(rest) == 2 and rest[0] == "chat":
            with self.lock:
                chat = self.chats.get(rest[1])
            if chat is None:
                return self._answer(h, call, 404, {"status": 404, "message": "No chat"})
            return self._answer(h, call, 200, {"status": 200, "data": chat})
        if method == "POST" and rest == ["message", "text"]:
            return self._send_text(h, call, summary if isinstance(summary, dict) else {})
        if method == "POST" and rest == ["message", "query"] and isinstance(summary, dict) \
                and "chatGuid" in summary:
            return self._reply_targets(h, call, summary)
        if method == "POST" and rest == ["message", "query"] and isinstance(summary, dict):
            return self._rows(h, call, summary)
        if method == "POST" and len(rest) == 3 and rest[0] == "message" and rest[2] == "edit":
            return self._edit(h, call, rest[1], summary if isinstance(summary, dict) else {})
        if method == "POST" and rest == ["message", "attachment"]:
            return self._send_attachment(h, call, summary if isinstance(summary, dict) else {},
                                         files)
        if method == "POST" and rest == ["message", "react"]:
            return self._answer(h, call, 200, {"status": 200, "data": {"guid": f"bb-react-{call['seq']}"}})
        if method in ("POST", "DELETE") and len(rest) == 3 and rest[0] == "chat" and rest[2] == "typing":
            return self._answer(h, call, 200, {"status": 200, "message": "Success"})
        if method == "GET" and len(rest) == 3 and rest[0] == "attachment" and rest[2] == "download":
            with self.lock:
                found = self.attachments.get(rest[1])
            if found is None:
                return self._answer(h, call, 404, {"status": 404, "message": "No attachment"})
            data, mime = found
            call["status"], call["outcome"] = 200, f"served {len(data)} bytes"
            return h.send_body(200, data, mime)
        return self._answer(h, call, 404, {"status": 404, "message": "Not found"})

    def _rows(self, h: _Handler, call: Dict[str, Any], ask: Dict[str, Any]) -> None:
        """The messages between two rows of the Messages database, as catch-up asks for them."""
        args = ask["where"][0]["args"]
        with self.lock:
            rows = [{**message, "originalROWID": n} for n, message in enumerate(self.history or [], 1)
                    if args["row"] <= n <= args.get("end", n)]
        found = rows[:ask["limit"]]
        return self._answer(h, call, 200, {"status": 200, "data": found, "metadata": {
            "offset": 0, "limit": ask["limit"], "total": len(rows), "count": len(found)}})

    def _answer(self, h: _Handler, call: Dict[str, Any], status: int, payload: Any,
                outcome: Optional[str] = None) -> None:
        call["status"] = status
        if outcome is not None:
            call["outcome"] = outcome
        h.send_json(status, payload)

    def _reply_targets(self, h: _Handler, call: Dict[str, Any], query: Dict[str, Any]) -> None:
        """The sense checks an inline reply or reaction's target in the destination chat."""
        try:
            prefix = query["where"][0]["args"]["prefix"]
            limit = query["limit"]
        except (KeyError, IndexError, TypeError):
            return self._answer(h, call, 400, {"status": 400, "message": "Missing lookup fields"})
        if query["where"][0].get("statement") != "message.guid LIKE :prefix" \
                or not isinstance(query.get("with"), list) or "chat" not in query["with"] \
                or not isinstance(prefix, str) or not prefix.endswith("%") \
                or type(limit) is not int or limit < 1:
            return self._answer(h, call, 400, {"status": 400, "message": "Invalid message lookup"})
        rows = [{"originalROWID": b.seq, "guid": b.guid, "chats": [{"guid": CHAT_GUID}]}
                for b in self.snapshot_bubbles() if b.sender == "them" and query["chatGuid"] == CHAT_GUID
                and b.guid.lower().startswith(prefix[:-1].lower())]
        self._answer(h, call, 200, {"status": 200, "data": rows[:limit], "metadata": {
            "offset": 0, "limit": limit, "count": min(limit, len(rows)), "total": len(rows)}})

    def _send_text(self, h: _Handler, call: Dict[str, Any], payload: Dict[str, Any]) -> None:
        text = str(payload.get("message", ""))
        temp = str(payload.get("tempGuid", ""))
        outcome = "sent"
        hold = self.hold_sends
        if hold is not None:
            call["outcome"] = "holding"
            deadline = time.monotonic() + SEND_HOLD_LIMIT_SECONDS
            while not (hold.is_set() or self.stopping.is_set()) and time.monotonic() < deadline:
                hold.wait(0.05)
            outcome = "held, then sent" if hold.is_set() else "held past the limit, then sent"
        guid = self._add_agent_bubble(text, "text", temp, payload.get("selectedMessageGuid"))
        self._answer(h, call, 200, {"status": 200, "message": "Message sent!", "data": {
            "guid": guid, "tempGuid": temp, "text": text, "isFromMe": True}}, outcome)

    def _send_attachment(self, h: _Handler, call: Dict[str, Any], summary: Dict[str, Any],
                         files: List[bytes]) -> None:
        """An upload adds an attachment bubble and keeps the file's bytes, then answers with the
        message BlueBubbles made of it."""
        fields = summary.get("fields") or {}
        parts = summary.get("files") or []
        name = fields.get("name") or "attachment"
        temp = fields.get("tempGuid", "")
        guid = self._add_agent_bubble(f"[attachment {name}]", "attachment", temp, None)
        with self.lock:
            self.uploads[call["seq"]] = files[0] if files else b""
        attachment = {"guid": f"{guid}-file", "transferName": name,
                      "mimeType": parts[0].get("content_type") if parts else None,
                      "totalBytes": parts[0].get("bytes") if parts else 0}
        self._answer(h, call, 200, {"status": 200, "message": "Attachment sent!", "data": {
            "guid": guid, "tempGuid": temp, "isFromMe": True, "attachments": [attachment]}},
            "sent")

    def text_sends_of(self, text: str) -> List[Dict[str, Any]]:
        """Every text send whose message is `text`, answered or still in flight."""
        return [c for c in self.calls_where("POST", r"/api/v1/message/text")
                if isinstance(c["body"], dict) and norm(str(c["body"].get("message", ""))) == norm(text)]

    def _edit(self, h: _Handler, call: Dict[str, Any], guid: str, payload: Dict[str, Any]) -> None:
        if self.edit_fault == "stall":
            call["outcome"] = "stalling"
            self.stopping.wait(self.edit_stall_s)
            status, outcome = 504, "stalled, then 504"
        elif self.edit_fault == "504":
            status, outcome = 504, "504"
        else:
            status, outcome = 200, "applied"
        with self.lock:
            bubble = self._bubble(guid)
            if bubble is None:
                status, outcome = 404, "unknown message"
            elif status == 200:
                bubble.text = str(payload.get("editedMessage", ""))
                bubble.edits_applied += 1
            else:
                bubble.edits_failed += 1
        body = {"status": status, "data": {"guid": guid}} if status == 200 else {
            "status": status, "message": "Gateway Timeout" if status == 504 else "Not found"}
        self._answer(h, call, status, body, outcome)


# --------------------------------------------------------------------------------------------
# Fake model server: OpenAI-compatible chat completions with scripted, streamed replies
# --------------------------------------------------------------------------------------------


@dataclass
class Reply:
    """A scripted model turn: streamed text (`chunks`, `chunk_delay_s` apart), one tool call, or
    the text and then the call.
    With `hold`, the model records the request at once but answers only once `hold` is set (at
    most `HOLD_LIMIT_SECONDS` later), keeping the turn mid-flight while the world changes.

    Or a provider fault in place of the answer. A `status` other than 200 refuses the request
    the way a provider does, with that HTTP status, `headers` (such as `Retry-After`) and `error`
    as the JSON body. `cut_at` drops the stream partway through its tool call (see `cut_stream`),
    so neither a finish_reason nor `[DONE]` ever arrives."""

    text: str = ""
    chunks: Optional[List[str]] = None
    chunk_delay_s: float = 0.0
    tool_name: Optional[str] = None
    tool_args: Optional[Dict[str, Any]] = None
    hold: Optional[threading.Event] = None
    # How long `hold` may keep the reply, when a scenario needs longer than `HOLD_LIMIT_SECONDS`.
    hold_s: Optional[float] = None
    status: int = 200
    headers: Optional[Dict[str, str]] = None
    error: Optional[Dict[str, Any]] = None
    cut_at: Optional[int] = None
    thinking: str = ""

    def pieces(self) -> List[str]:
        return list(self.chunks) if self.chunks else [self.text]

    def full_text(self) -> str:
        return "".join(self.pieces())


def message_text(message: Dict[str, Any]) -> str:
    content = message.get("content")
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return "\n".join(
            str(p.get("text", ""))
            for p in content
            if isinstance(p, dict) and p.get("type") in ("text", "input_text")
        )
    return ""


@dataclass
class ModelRequest:
    seq: int
    path: str
    body: Dict[str, Any]
    headers: Dict[str, str]
    rule: str = "default"
    # Set once the model starts answering (after any hold), so a scenario can tell a turn whose
    # model call is still held from one that has moved on.
    answered: bool = False
    # The body exactly as it arrived, so what was sent can be compared byte for byte.
    raw: bytes = b""
    # When it arrived (`time.monotonic()`), so a scenario can measure the wait before a retry.
    arrived: float = field(default_factory=time.monotonic)
    # How the model answered it: the HTTP status, every byte of the body it sent back, and
    # whether that body was a stream cut off partway (`Reply.cut_at`).
    status: Optional[int] = None
    streamed: bytes = b""
    cut: bool = False

    @property
    def messages(self) -> List[Dict[str, Any]]:
        msgs = self.body.get("messages")
        return [m for m in msgs if isinstance(m, dict)] if isinstance(msgs, list) else []

    def is_quick_question(self) -> bool:
        """Whether this is the daemon asking what a chat message wants (`room.rs`), not a turn."""
        system = [str(m.get("content")) for m in self.messages if m.get("role") == "system"]
        return not self.body.get("tools") and any(
            "judge what the newest message wants" in text for text in system)

    def sent(self) -> Dict[str, str]:
        """Each top-level member of the body exactly as it was sent ({} if it cannot be read)."""
        try:
            parts = raw_json_parts(self.raw.decode("utf-8"))
        except ValueError:  # UnicodeDecodeError is a ValueError too
            return {}
        return parts if isinstance(parts, dict) else {}

    def sent_messages(self) -> List[str]:
        """Each message exactly as it was sent: the bytes a provider's prefix cache compares."""
        try:
            items = raw_json_parts(self.sent().get("messages", ""))
        except ValueError:
            return []
        return items if isinstance(items, list) else []

    def sent_system(self) -> str:
        """The system messages exactly as they were sent, in order. For the provider to reuse a
        conversation's cached prefix, these must not change from turn to turn."""
        system = []
        for raw in self.sent_messages():
            message = json.loads(raw)
            if isinstance(message, dict) and message.get("role") == "system":
                system.append(raw)
        return "".join(system)

    def system_text(self) -> str:
        """What the system messages say, in order (`sent_system` is their JSON, quotes escaped)."""
        return "\n".join(message_text(m) for m in self.messages if m.get("role") == "system")

    def final_message(self) -> Dict[str, Any]:
        """The last message, looking past the harness's line under a batch of tool results that
        says how long the person has waited (`ouro_core::waiting`): on this wire it arrives as a
        user message after the tool messages, but it is the harness speaking, not the person."""
        tail = list(self.messages)
        if len(tail) > 1 and tail[-1].get("role") == "user" \
                and WAITING_LINE.fullmatch(message_text(tail[-1]).strip()):
            tail.pop()
        return tail[-1] if tail else {}

    def is_second_look(self) -> bool:
        """Whether this turn is the agent's second look at what a person wrote
        (`ouro_core::waiting::look_again`): it quotes them, but they said nothing new. One that a
        new message joined, below the look, is a turn about that message."""
        final = self.final_message()
        text = message_text(final).rstrip()
        return final.get("role") == "user" and SECOND_LOOK in text \
            and text.endswith(SECOND_LOOK_ENDS)

    def final_role(self) -> str:
        return str(self.final_message().get("role", ""))

    def final_text(self) -> str:
        return message_text(self.final_message()) if self.messages else ""

    def prior_texts(self) -> List[str]:
        """Text of everything the model saw before the final message (system and history)."""
        return [message_text(m) for m in self.messages[:-1]]

    def all_texts(self) -> List[str]:
        return [message_text(m) for m in self.messages]

    def image_urls(self) -> List[str]:
        urls = []
        for m in self.messages:
            content = m.get("content")
            if isinstance(content, list):
                for p in content:
                    if isinstance(p, dict) and p.get("type") == "image_url":
                        url = (p.get("image_url") or {}).get("url")
                        if isinstance(url, str):
                            urls.append(url)
        return urls


@dataclass
class Rule:
    name: str
    matches: Callable[[ModelRequest], bool]
    reply: Reply
    # When set, each request the rule matches gets the next of these replies, then the last
    # one again (`ModelMock.add_sequence`).
    sequence: Optional[List[Reply]] = None
    used: int = 0


# The harness's line under a batch of tool results (`ouro_core::waiting::Waiting::line`).
WAITING_LINE = re.compile(r"\[.+ has waited \d+ (?:s|min) for your reply; .+\.\]")

# How an agent's second look at what a person wrote starts (`ouro_core::waiting::LOOK_AGAIN`).
SECOND_LOOK = "[Your turn here is over. Read once more what "
SECOND_LOOK_ENDS = "If nothing is missing, call rest.]"


# The harness's news when nothing anybody wrote comes after it (`ouro_mind::now::NEWS_PREFIX`).
NEWS_LAST = re.compile(r"\n\[harness: now\][ \n](?:(?!\[message ).*(?:\n|\Z))*\Z")

# What follows a pasted key's message when the vault can't save it (`Host::inbound`, custody).
KEY_NOT_SAVED = "\n[harness: chat secret custody] The vault is unavailable. " \
    "I haven't hidden the only copy; it is still usable here."
CUSTODY_LAST = re.compile(r"\n\[harness: chat secret custody\] .*\Z")


def when_user_says(fragment: str) -> Callable[[ModelRequest], bool]:
    return lambda r: r.final_role() == "user" and fragment in r.final_text()


def when_user_ends_with(text: str) -> Callable[[ModelRequest], bool]:
    """Matches a user turn that ends with `text`. An inline reply's turn opens with a quote of the
    message it answers, so a rule for that earlier message must not match the reply's turn too.
    One that joins a turn already running is followed by the harness's news, and one with a key in
    it by what became of the key. Neither is theirs."""
    return lambda r: r.final_role() == "user" \
        and CUSTODY_LAST.sub("", NEWS_LAST.sub("", r.final_text()).rstrip()).endswith(text)


def when_asked_for_a_word(request: ModelRequest) -> bool:
    """Matches the request for a short first word, sent beside one that is still silent."""
    return request.final_role() == "user" \
        and "you haven't written to them since they wrote" in request.final_text()


def when_habit_is_asked(habit_id: str) -> Callable[[ModelRequest], bool]:
    """Matches this turn's habit trigger, not other sessions mentioned in its context."""
    def matches(request: ModelRequest) -> bool:
        text = request.final_text()
        context = turn_context_block(text)
        if context is not None:
            text = text[len(context):].lstrip()
        heading = text.split("\n", 1)[0]
        return request.final_role() == "user" and heading.startswith("[Habit: ") \
            and heading.endswith(f" (id: {habit_id})]")
    return matches


def when_tool_returns(fragment: str) -> Callable[[ModelRequest], bool]:
    return lambda r: r.final_role() == "tool" and fragment in r.final_text()


def when_tool_returned() -> Callable[[ModelRequest], bool]:
    return lambda r: r.final_role() == "tool"


def model_catalog() -> Dict[str, Any]:
    return {
        "object": "list",
        "data": [
            {
                "id": MODEL_ID,
                "object": "model",
                "name": "Lived-in scripted model",
                "version": MODEL_ID,
                "supported_endpoints": ["/chat/completions"],
                "capabilities": {
                    "family": "lived-in",
                    "type": "chat",
                    "supports": {"streaming": True, "tool_calls": True, "vision": True},
                    "limits": {"max_context_window_tokens": 128000, "max_output_tokens": 4096},
                },
            }
        ],
    }


def completion_events(reply: Reply, request_id: str) -> List[Dict[str, Any]]:
    """The `chat.completion.chunk` events for a reply, ending with usage (before `[DONE]`)."""
    base = {"id": request_id, "object": "chat.completion.chunk", "model": MODEL_ID}
    events: List[Dict[str, Any]] = []
    finish = "stop"
    if reply.thinking:
        events.append({**base, "choices": [{"index": 0, "delta": {
            "role": "assistant", "reasoning_content": reply.thinking}, "finish_reason": None}]})
    if reply.full_text() or not reply.tool_name:
        for piece in reply.pieces():
            delta = {"content": piece}
            if not events:
                delta["role"] = "assistant"
            events.append({**base, "choices": [{"index": 0, "delta": delta, "finish_reason": None}]})
    if reply.tool_name:
        call = {
            "index": 0,
            "id": f"call_{request_id}",
            "type": "function",
            "function": {"name": reply.tool_name, "arguments": json.dumps(reply.tool_args or {})},
        }
        events.append({**base, "choices": [{"index": 0, "delta": {
            "role": "assistant", "tool_calls": [call]}, "finish_reason": None}]})
        finish = "tool_calls"
    events.append({**base, "choices": [{"index": 0, "delta": {}, "finish_reason": finish}]})
    events.append({**base, "choices": [], "usage": {
        "prompt_tokens": 1000, "completion_tokens": 20, "total_tokens": 1020}})
    return events


def cut_stream(reply: Reply, request_id: str) -> bytes:
    """The SSE a provider sends before its connection drops partway through `reply`'s tool call:
    an event naming the call, one carrying the first `cut_at` characters of its JSON arguments,
    then the first half of the event that would carry the rest. It stops mid-event and mid-JSON,
    with no finish_reason, usage or `[DONE]`."""
    base = {"id": request_id, "object": "chat.completion.chunk", "model": MODEL_ID}
    args = json.dumps(reply.tool_args or {})
    at = max(1, min(reply.cut_at or 1, len(args) - 1))

    def event(call: Dict[str, Any], opening: bool = False) -> Dict[str, Any]:
        delta: Dict[str, Any] = {"tool_calls": [{"index": 0, **call}]}
        if opening:
            delta = {"role": "assistant", **delta}
        return {**base, "choices": [{"index": 0, "delta": delta, "finish_reason": None}]}

    named = event({"id": f"call_{request_id}", "type": "function",
                   "function": {"name": reply.tool_name, "arguments": ""}}, opening=True)
    first = event({"function": {"arguments": args[:at]}})
    rest = f"data: {json.dumps(event({'function': {'arguments': args[at:]}}))}".encode()
    whole = b"".join(f"data: {json.dumps(e)}\n\n".encode() for e in (named, first))
    return whole + rest[:len(rest) // 2]


class ModelMock:
    """Loopback OpenAI-compatible model (`/models`, `/chat/completions`) the Copilot provider
    reaches through a loopback `base_url`. Records every request; replies by the first matching
    rule, else `default`. The quick question asked before a chat's turn is answered at once and
    kept in `quick_questions`, so `requests` holds turns only. An agent's second look at a chat is
    kept apart too, in `second_looks`, and finds nothing missing, as most do: it is answered with a
    `rest`."""

    def __init__(self, default: Optional[Reply] = None) -> None:
        self.default = default or Reply(text="Noted.")
        self.rules: List[Rule] = []
        self.requests: List[ModelRequest] = []
        self.quick_questions: List[ModelRequest] = []
        self.second_looks: List[ModelRequest] = []
        # The sign-in it refuses with a 401 from now on, and how often it did.
        self.revoked: Optional[str] = None
        self.refusals = 0
        self.lock = threading.Lock()
        self.server = LoopbackServer(self)

    @property
    def url(self) -> str:
        return self.server.url

    def start(self) -> "ModelMock":
        self.server.start()
        return self

    def stop(self) -> None:
        self.server.stop()

    def add_rule(self, name: str, matches: Callable[[ModelRequest], bool], reply: Reply) -> None:
        with self.lock:
            self.rules.append(Rule(name, matches, reply))

    def add_sequence(self, name: str, matches: Callable[[ModelRequest], bool],
                     replies: List[Reply]) -> None:
        """`add_rule` for a model that answers the same request differently each time: each
        request the rule matches gets the next of `replies`, then the last again. A request it
        answers is recorded under the rule's name and its step, as in `name[2]`."""
        if not replies:
            raise ValueError(f"sequence {name!r} has no replies")
        with self.lock:
            self.rules.append(Rule(name, matches, replies[-1], sequence=list(replies)))

    def requests_where(self, predicate: Callable[[ModelRequest], bool]) -> List[ModelRequest]:
        with self.lock:
            return [r for r in self.requests if predicate(r)]

    def asked(self, fragment: str) -> List[ModelRequest]:
        """Requests whose final message is the user's `fragment` (one per model run of a turn),
        without those for a first word."""
        says = when_user_says(fragment)
        return self.requests_where(lambda q: says(q) and not when_asked_for_a_word(q))

    def _pick(self, request: ModelRequest) -> Reply:
        with self.lock:
            rules = list(self.rules)
        for rule in rules:
            try:
                hit = rule.matches(request)
            except Exception:  # a matcher bug must not take the model down
                hit = False
            if not hit:
                continue
            if rule.sequence is None:
                request.rule = rule.name
                return rule.reply
            with self.lock:
                step = min(rule.used, len(rule.sequence) - 1)
                rule.used += 1
            request.rule = f"{rule.name}[{step + 1}]"
            return rule.sequence[step]
        return self.default

    def handle(self, h: _Handler, method: str) -> None:
        path = urllib.parse.urlsplit(h.path).path
        if self.revoked is not None \
                and h.headers.get("Authorization") == f"Bearer {self.revoked}":
            read_request_body(h)
            with self.lock:
                self.refusals += 1
            return h.send_json(401, {"error": {"message": "Bad credentials"}})
        if method == "GET" and path.endswith("/models"):
            return h.send_json(200, model_catalog())
        if method != "POST" or not path.endswith("/chat/completions"):
            return h.send_json(404, {"error": {"message": f"no route {method} {path}"}})
        raw = read_request_body(h)
        try:
            body = json.loads(raw.decode("utf-8"))
        except ValueError:
            return h.send_json(400, {"error": {"message": "body is not JSON"}})
        headers = {k.lower(): v for k, v in h.headers.items() if k.lower() != "authorization"}
        with self.lock:
            seen = len(self.requests) + len(self.second_looks)
            request = ModelRequest(seen + 1, path, body, headers, raw=raw)
            quick = request.is_quick_question()
            look = not quick and request.is_second_look()
            kept = self.quick_questions if quick else self.second_looks if look else self.requests
            kept.append(request)
        if quick:
            reply = Reply(text="A")
        elif look:
            request.rule = "second-look"
            reply = Reply(tool_name="rest", tool_args={"reason": "nothing is missing"})
        else:
            reply = self._pick(request)
        if reply.hold is not None:
            reply.hold.wait(HOLD_LIMIT_SECONDS if reply.hold_s is None else reply.hold_s)
        request.answered = True
        request_id = f"li{request.seq}"
        if reply.status != 200:
            # Refused the way a provider refuses: its status, headers and JSON error body.
            data = json.dumps(reply.error or {"error": {"message": f"HTTP {reply.status}"}})
            request.status, request.streamed = reply.status, data.encode()
            return h.send_body(reply.status, request.streamed, "application/json", reply.headers)
        request.status = 200
        if body.get("stream") is False:
            request.streamed = json.dumps(self._completion(reply, request_id)).encode()
            return h.send_body(200, request.streamed, "application/json")
        try:
            h.send_response(200)
            h.send_header("Content-Type", "text/event-stream")
            h.send_header("Cache-Control", "no-cache")
            h.send_header("Connection", "close")
            h.end_headers()
            if reply.cut_at is not None:
                request.cut, request.streamed = True, cut_stream(reply, request_id)
                h.wfile.write(request.streamed)
                h.wfile.flush()
                # The connection drops here, mid-event, as a provider's does when it fails.
                h.connection.shutdown(socket.SHUT_RDWR)
                return
            events = completion_events(reply, request_id)
            for i, event in enumerate(events):
                if i > 0 and reply.chunk_delay_s and i < len(reply.pieces()):
                    time.sleep(reply.chunk_delay_s)
                data = f"data: {json.dumps(event)}\n\n".encode()
                request.streamed += data
                h.wfile.write(data)
                h.wfile.flush()
            request.streamed += b"data: [DONE]\n\n"
            h.wfile.write(b"data: [DONE]\n\n")
            h.wfile.flush()
        except OSError:  # the daemon hung up first (a broken pipe or reset)
            return

    @staticmethod
    def _completion(reply: Reply, request_id: str) -> Dict[str, Any]:
        message: Dict[str, Any] = {"role": "assistant", "content": reply.full_text()}
        finish = "stop"
        if reply.tool_name:
            message = {"role": "assistant", "content": reply.full_text() or None, "tool_calls": [{
                "id": f"call_{request_id}", "type": "function",
                "function": {"name": reply.tool_name, "arguments": json.dumps(reply.tool_args or {})}}]}
            finish = "tool_calls"
        return {"id": request_id, "object": "chat.completion", "model": MODEL_ID,
                "choices": [{"index": 0, "message": message, "finish_reason": finish}],
                "usage": {"prompt_tokens": 1000, "completion_tokens": 20, "total_tokens": 1020}}


# --------------------------------------------------------------------------------------------
# Fake Teams: signs what it sends like the Bot Framework, and streams only by Teams' rules
# --------------------------------------------------------------------------------------------


def _b64url(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


def _prime(bits: int) -> int:
    """A random prime of `bits` bits (Miller-Rabin), for a signing key no one keeps."""
    while True:
        n = int.from_bytes(os.urandom(bits // 8), "big") | (3 << (bits - 2)) | 1
        if any(n % p == 0 for p in (3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37)) or n % 65537 == 1:
            continue
        s = ((n - 1) & -(n - 1)).bit_length() - 1
        for _ in range(16):
            x = pow(int.from_bytes(os.urandom(16), "big") + 2, (n - 1) >> s, n)
            if x not in (1, n - 1) and not any((x := x * x % n) == n - 1 for _ in range(s - 1)):
                break
        else:
            return n


@dataclass
class TeamsMessage:
    """A message in the Teams chat. `seen` holds every text it has shown, oldest first."""

    id: str
    author: str
    seen: List[str]
    open: bool = False
    pieces: int = 0

    @property
    def text(self) -> str:
        return self.seen[-1]


class TeamsMock:
    """Loopback Bot Framework: the OpenID metadata and keys its tokens are checked with, the token
    endpoint, and the connector, which shows the chat as the person sees it. A streamed message
    follows Microsoft's "Stream agent messages" page: each piece names its stream, carries the next
    number and holds all the text so far, and nothing follows the final. A piece that breaks a rule
    is refused with 403 and kept in `refused`."""

    def __init__(self) -> None:
        self.server = LoopbackServer(self)
        self.lock = threading.Lock()
        self.chat: List[TeamsMessage] = []
        self.calls: List[Dict[str, Any]] = []
        self.refused: List[str] = []
        self.ids = 0
        p, q = _prime(512), _prime(512)
        self.n, self.d = p * q, pow(65537, -1, (p - 1) * (q - 1))

    @property
    def url(self) -> str:
        return self.server.url

    def start(self) -> None:
        self.server.start()

    def stop(self) -> None:
        self.server.stop()

    def bearer(self) -> str:
        """The Authorization header Teams puts on an activity it posts to the bot."""
        now = int(time.time())
        claims = {"iss": "https://api.botframework.com", "aud": TEAMS_APP_ID, "nbf": now - 60,
                  "exp": now + 3600, "serviceurl": self.url}
        signed = ".".join(_b64url(json.dumps(part).encode())
                          for part in ({"alg": "RS256", "typ": "JWT", "kid": "k1"}, claims))
        size = (self.n.bit_length() + 7) // 8
        digest = bytes.fromhex("3031300d060960864801650304020105000420") \
            + hashlib.sha256(signed.encode()).digest()
        padded = b"\x00\x01" + b"\xff" * (size - len(digest) - 3) + b"\x00" + digest
        signature = pow(int.from_bytes(padded, "big"), self.d, self.n).to_bytes(size, "big")
        return f"Bearer {signed}.{_b64url(signature)}"

    def activity(self, message_id: str, text: str) -> Dict[str, Any]:
        """The friend's message as Teams posts it, which also puts it in the chat."""
        with self.lock:
            self.chat.append(TeamsMessage(message_id, "person", [text]))
        return {
            "type": "message", "id": message_id, "text": text, "channelId": "msteams",
            "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime()),
            "serviceUrl": self.url,
            "from": {"id": f"29:{TEAMS_USER}", "name": FRIEND_NAME, "aadObjectId": TEAMS_USER},
            "recipient": {"id": f"28:{TEAMS_APP_ID}", "name": AGENT_NAME},
            "conversation": {"id": TEAMS_CHAT, "conversationType": "personal",
                             "tenantId": TEAMS_TENANT},
            "channelData": {"tenant": {"id": TEAMS_TENANT}},
        }

    def on_screen(self) -> List[Tuple[str, str, bool]]:
        """The chat now, top to bottom: who wrote each message, its text, and whether it is still
        being written."""
        with self.lock:
            return [(m.author, m.text, m.open) for m in self.chat]

    def handle(self, h: _Handler, method: str) -> None:
        path = urllib.parse.unquote(urllib.parse.urlsplit(h.path).path)
        raw = read_request_body(h)
        if path == "/openid":
            return h.send_json(200, {"jwks_uri": f"{self.url}/keys"})
        if path == "/keys":
            return h.send_json(200, {"keys": [{
                "kty": "RSA", "kid": "k1", "e": "AQAB",
                "n": _b64url(self.n.to_bytes((self.n.bit_length() + 7) // 8, "big"))}]})
        if path == "/token":
            return h.send_json(200, {"access_token": "teams-token", "token_type": "Bearer",
                                     "expires_in": 3600})
        activities = f"/v3/conversations/{TEAMS_CHAT}/activities"
        if method not in ("POST", "PUT") or not path.startswith(activities):
            return h.send_json(404, {"error": {"message": f"no route {method} {path}"}})
        activity = json.loads(raw)
        with self.lock:
            self.ids += 1
            self.calls.append({"method": method, "path": path, "body": activity,
                               "at": time.monotonic()})
            try:
                if method == "PUT":
                    message = self._message(path.rsplit("/", 1)[1])
                    message.seen.append(activity.get("text", ""))
                    message.open = False
                    answer = message.id
                else:
                    answer = self._take(activity, f"teams-{self.ids}")
            except ValueError as refusal:
                self.refused.append(str(refusal))
                return h.send_json(403, {"error": {"code": "ContentStreamNotAllowed",
                                                   "message": str(refusal)}})
        return h.send_json(201, {"id": answer})

    def _message(self, message_id: str) -> TeamsMessage:
        found = next((m for m in self.chat if m.id == message_id), None)
        if found is None:
            raise ValueError(f"no message {message_id}")
        return found

    def _take(self, activity: Dict[str, Any], new_id: str) -> str:
        text = activity.get("text", "")
        info = next((e for e in activity.get("entities") or []
                     if e.get("type") == "streaminfo"), None)
        if info is None:
            if activity.get("type") == "message":
                self.chat.append(TeamsMessage(new_id, "agent", [text]))
            return new_id
        final, number = info.get("streamType") == "final", info.get("streamSequence")
        if (activity.get("type") == "message") != final or (number is None) != final:
            raise ValueError("a piece is a numbered typing activity, the final a message")
        if "streamId" not in info:
            if number != 1:
                raise ValueError("a stream starts with piece 1")
            self.chat.append(TeamsMessage(new_id, "agent", [text], True, 1))
            return new_id
        message = self._message(info["streamId"])
        if not message.open:
            raise ValueError("the stream was already completed")
        if not text.startswith(message.text):
            raise ValueError(f"{text!r} does not go on from {message.text!r}")
        if not final and number != message.pieces + 1:
            raise ValueError(f"piece {number} follows piece {message.pieces}")
        message.pieces += 1
        message.open = not final
        message.seen.append(text)
        return message.id


# --------------------------------------------------------------------------------------------
# Synthetic bundle
# --------------------------------------------------------------------------------------------


def agent_json(webhook_port: int, extra_senses: Tuple[str, ...] = (),
               a2a_port: Optional[int] = None) -> Dict[str, Any]:
    senses: Dict[str, Any] = {
        "cli": {"enabled": True},
        "imessage": {"enabled": True, "port": webhook_port},
    }
    for sense in extra_senses:
        senses[sense] = {"enabled": True}
    if a2a_port is not None:
        # sense-a2a has no default port, so the owner names the address it listens on, where
        # `ouro-v2 doctor` reads its loopback /health.
        senses[A2A_SENSE] = {"enabled": True, "listen": f"127.0.0.1:{a2a_port}"}
    return {
        "name": AGENT_NAME,
        "outward": {"provider": "github-copilot", "model": MODEL_ID},
        "inner": {"provider": "github-copilot", "model": MODEL_ID},
        "phrases": {
            "thinking": ["looking into it..."],
            "followup": ["circling back on this"],
        },
        "senses": senses,
        "vault": {"serverUrl": "https://vault.example.test", "email": "synthetic-slugger@example.test"},
    }


def write_synthetic_bundle(parent: Path, webhook_port: int,
                           habits: Optional[Dict[str, str]] = None,
                           extra_senses: Tuple[str, ...] = (),
                           a2a_port: Optional[int] = None,
                           mkdir: Optional[Callable[[Path], None]] = None) -> Path:
    """Writes `synthetic-slugger.ouro`: an authentic bundle layout holding only invented data."""
    root = parent / f"{AGENT_NAME}.ouro"
    friend = {
        "id": FRIEND_ID,
        "name": FRIEND_NAME,
        "trustLevel": "family",
        "externalIds": [{"provider": "imessage", "externalId": FRIEND_HANDLE},
                        {"provider": "aad", "externalId": TEAMS_USER}],
    }
    files = {
        ".gitignore": "state/\n",
        "agent.json": json.dumps(agent_json(webhook_port, extra_senses, a2a_port), indent=2) + "\n",
        "bundle-meta.json": json.dumps({"engine": "rust-v2", "schemaRevision": 1}) + "\n",
        "psyche/SOUL.md": "# Soul\nKeep promises, verify before relaying, and protect continuity.\n",
        "psyche/IDENTITY.md": "# Identity\nSynthetic Slugger, an invented assistant used only by the "
                              "lived-in release gate.\n",
        "psyche/LORE.md": "# Lore\nBorn in a clean-room harness; has never met a real person.\n",
        "psyche/TACIT.md": "# Tacit\nShort, complete replies. Never leave a sentence unfinished.\n",
        "psyche/ASPIRATIONS.md": "# Aspirations\nEvery message reaches its recipient exactly once.\n",
        f"friends/{FRIEND_ID}.json": json.dumps(friend, indent=2) + "\n",
        "desk/_record/notes/week.md": "# This week\nAlpha report due Friday. Dentist Thursday.\n",
    }
    for name, text in (habits or {}).items():
        files[f"habits/{name}"] = text
    for rel, text in files.items():
        path = root / rel
        if mkdir is not None:
            mkdir(path.parent)
        else:
            path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")
    return root


HABIT_FILE = (
    "---\n"
    "title: Lived-in check\n"
    "cadence: 1h\n"
    "status: active\n"
    "---\n"
    f"Run the shell command `{HABIT_COMMAND}` and report what it printed.\n"
)


def habit_note(title: str, cadence: str, status: str) -> str:
    """A habit file as the owner writes one: frontmatter with its title, cadence and status, and
    a body asking only for a one-line report, so its run needs no tool."""
    pause = "pause_reason: Replaced\npause_until: permanent\n" if status == "paused" else ""
    return (f"---\ntitle: {title}\ncadence: {cadence}\nstatus: {status}\n{pause}---\n"
            f"Reply with one line saying the {title.lower()} ran.\n")


def lived_in_hooks(record_dir: Path) -> Dict[str, Any]:
    """Scenario L's `hooks.json`. As each iMessage turn starts, a command hook appends what it was
    handed to `record_dir/turn-start.jsonl` and prints the owner's note, which the turn carries;
    as the turn ends, another appends what it was handed to `record_dir/turn-end.jsonl`."""
    record = 'cat >> "$0"; echo >> "$0"'

    def hook(event: str, script: str, name: str) -> Dict[str, Any]:
        return {"event": event, "matcher": "imessage", "action": {
            "command": "/bin/sh", "args": ["-c", script, str(record_dir / name)]}}

    return {"hooks": [hook("turnStart", f'{record}; echo "{HOOK_NOTE}"', "turn-start.jsonl"),
                      hook("turnEnd", record, "turn-end.jsonl")]}


# The MCP server of scenarios N and P: newline-delimited JSON-RPC on stdin and stdout, standard
# library only.
MCP_SERVER_SOURCE = '''\
"""A synthetic stdio MCP server for the lived-in gate. It lists one read-only tool, `ping`,
which answers `pong-<n>`, where <n> counts this server's starts, once the file `until` names
exists if it is given one. Its first process exits abruptly, with exit code argv[2], right
after answering its first call; later ones keep running until stdin closes. Each start, call and
exit is appended to `events.jsonl` in the directory argv[1] names."""
import json
import os
import sys
import time

HERE, CRASH_CODE = sys.argv[1], int(sys.argv[2])
TOOL = {"name": "ping", "description": "Answer pong-<n>, where <n> counts this server's starts.",
        "inputSchema": {"type": "object", "properties": {"until": {"type": "string"}}},
        "annotations": {"readOnlyHint": True}}


def record(event, **fields):
    with open(os.path.join(HERE, "events.jsonl"), "a", encoding="utf-8") as out:
        out.write(json.dumps({"event": event, **fields}) + "\\n")


def answer(rid, result=None, error=None):
    message = {"jsonrpc": "2.0", "id": rid}
    message.update({"error": error} if error else {"result": result})
    sys.stdout.write(json.dumps(message) + "\\n")
    sys.stdout.flush()


starts, n = os.path.join(HERE, "starts"), 1
if os.path.exists(starts):
    with open(starts, encoding="utf-8") as count:
        n = int(count.read()) + 1
with open(starts, "w", encoding="utf-8") as count:
    count.write(str(n))
record("start", n=n, pid=os.getpid(), ppid=os.getppid())
while True:
    line = sys.stdin.readline()
    if not line:
        break
    try:
        message = json.loads(line)
    except ValueError:
        continue
    method, rid = message.get("method"), message.get("id")
    params = message.get("params") or {}
    if rid is None:
        continue  # a notification, such as notifications/initialized
    if method == "initialize":
        record("initialize", n=n)
        answer(rid, {"protocolVersion": params.get("protocolVersion", "2025-06-18"),
                     "capabilities": {"tools": {}},
                     "serverInfo": {"name": "lived-in-pinger", "version": "1"}})
    elif method == "tools/list":
        answer(rid, {"tools": [TOOL]})
    elif method == "tools/call" and params.get("name") == "ping":
        until = (params.get("arguments") or {}).get("until")
        while until and not os.path.exists(until):
            time.sleep(0.2)
        record("call", n=n, answer=f"pong-{n}")
        answer(rid, {"content": [{"type": "text", "text": f"pong-{n}"}], "isError": False})
        if n == 1:
            record("exit", n=n, code=CRASH_CODE)
            sys.stderr.write(f"lived-in pinger: start {n} crashing after its first call\\n")
            sys.stderr.flush()
            os._exit(CRASH_CODE)
    elif method == "ping":
        answer(rid, {})
    else:
        answer(rid, error={"code": -32601, "message": f"no method {method}"})
record("stdin_closed", n=n)
'''


def write_mcp_server(directory: Path) -> Dict[str, Any]:
    """Writes the MCP server of scenarios N and P into `directory` (where it also keeps its start
    count and `events.jsonl`) and returns its `agent.json` `mcpServers` entry: this Python, in
    isolated mode, running it."""
    directory.mkdir(parents=True, exist_ok=True)
    script = directory / "pinger.py"
    script.write_text(MCP_SERVER_SOURCE, encoding="utf-8")
    return {"command": sys.executable,
            "args": ["-I", str(script), str(directory), str(MCP_CRASH_CODE)]}


def mcp_block(status: Any) -> Dict[str, Any]:
    """The `mcp_servers` block of a status answer: `ouro-v2 status --json`'s, under `data`, or
    the daemon control API's `/v1/status`. {} when it has none."""
    data = status.get("data", status) if isinstance(status, dict) else None
    block = data.get("mcp_servers") if isinstance(data, dict) else None
    return block if isinstance(block, dict) else {}


def mcp_server(status: Any, name: str = MCP_SERVER) -> Dict[str, Any]:
    """Server `name`'s entry in a status answer's `mcp_servers` block, or {}."""
    servers = mcp_block(status).get("servers")
    for server in servers if isinstance(servers, list) else []:
        if isinstance(server, dict) and server.get("name") == name:
            return server
    return {}


def pid_alive(pid: Any) -> bool:
    """Whether a process with this id exists. An exited process its parent has not reaped yet
    (a zombie) still does."""
    if type(pid) is not int or pid <= 0:
        return False
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:  # it exists, as another user's
        return True
    return True


# --------------------------------------------------------------------------------------------
# The world: synthetic bundle, both fakes, and the real processes
# --------------------------------------------------------------------------------------------


@dataclass
class Context:
    bin_dir: Path
    keep_artifacts: bool = False
    edit_stall_s: float = EDIT_STALL_SECONDS
    # When set, each scenario's world (bundle, logs, recorded traffic) is copied to
    # `<artifacts_dir>/<scenario>/` at teardown, for a CI job to upload.
    artifacts_dir: Optional[Path] = None
    # The Desk every world starts with, as `ouro-v2` downloaded it (see `fetch_desk`).
    desk: Optional[Path] = None
    defer_verdict: Optional[Callable[[World], None]] = None


def _failed(error: Optional[BaseException]) -> bool:
    if isinstance(error, SystemExit):
        return error.code not in (None, 0)
    return isinstance(error, Exception)


def imessage_turn_key(guid: str) -> str:
    """The turn journal's key for an inbound iMessage: `<sense>:<transport>:<sense's key>`."""
    return f"imessage:imessage:bb:msg:{guid}"


def imessage_reaction_key(guid: str) -> str:
    """The turn journal's key for a tapback, named by the tapback's own message: one key whether
    BlueBubbles reports it as new or as updated."""
    return f"imessage:imessage:bb:reaction:{guid}"


def friend_message(guid: str, text: str) -> Dict[str, Any]:
    """The `data` of BlueBubbles' webhook for a message the friend sends in their chat."""
    return {
        "guid": guid,
        "text": text,
        "isFromMe": False,
        "dateCreated": int(time.time() * 1000),
        "handle": {"address": FRIEND_HANDLE},
        "chats": [{"guid": CHAT_GUID, "participants": [{"address": FRIEND_HANDLE}]}],
    }


def shared_pin(guid: str) -> Dict[str, Any]:
    """A Find My app bubble. Only its archive contains the coordinates."""
    data = friend_message(guid, "\ufffc")
    share = b'{"initialLocation":{"latitude":12.3456,"longitude":-65.4321}}'
    zipper = zlib.compressobj(wbits=-15)
    zipped = base64.urlsafe_b64encode(zipper.compress(share) + zipper.flush()).decode().rstrip("=")
    url = f"https://example.test/pin?FindMyMessagePayloadZippedDataKey={zipped}"
    data["balloonBundleId"] = ("com.apple.messages.MSMessageExtensionBalloonPlugin:"
                               "com.apple.findmy.FindMyMessagesApp")
    data["payloadData"] = {"$objects": ["$null", {"URL": {"NS.relative": url}}]}
    return data


def heart_tapback(guid: str, target_guid: str, target_text: str,
                  removed: bool = False) -> Dict[str, Any]:
    """BlueBubbles' webhook for the friend loving the agent's message `target_guid` (code 2000),
    or taking the heart back (3000). Each is a message of its own, with the caption iOS gives it
    and the loved message's text."""
    quoted = f"“{target_text}”"
    data = friend_message(guid, f"Removed a heart from {quoted}" if removed else f"Loved {quoted}")
    data.update({
        "associatedMessageGuid": f"p:0/{target_guid}",
        "associatedMessageType": 3000 if removed else 2000,
        "associatedMessageText": target_text,
    })
    return {"type": "new-message", "data": data}


def _ignore_uncopyable(directory: str, names: List[str]) -> List[str]:
    """`shutil.copytree` filter: a Unix socket cannot be copied or uploaded, and the world's
    download cache says nothing about the scenario, while Desk may still be unpacking into it."""
    skipped = [name for name in names if name == ".cache"]
    for name in names:
        try:
            if stat.S_ISSOCK(os.lstat(os.path.join(directory, name)).st_mode):
                skipped.append(name)
        except OSError:
            skipped.append(name)
    return skipped


def _copy_if_there(source: str, dest: str) -> None:
    """`shutil.copytree` copier: a server the daemon just stopped may still be closing its
    database, so a file it removes meanwhile is not an error."""
    try:
        with open(source, "rb") as contents, open(dest, "xb") as copy:
            shutil.copyfileobj(contents, copy)
            os.fchmod(copy.fileno(), stat.S_IMODE(os.fstat(contents.fileno()).st_mode))
    except FileNotFoundError:
        if os.path.exists(source):
            raise


# Where `ouro-v2` keeps the Desk releases it downloads, under its HOME.
DESK_CACHE = ".cache/ouroboros/desk-v2"


def isolated_env(home: Path) -> Dict[str, str]:
    """The parent environment minus proxies, credentials and Ouro settings, with its own HOME,
    so the run cannot touch this machine's real agent state."""
    env = {}
    for key, value in os.environ.items():
        upper = key.upper()
        if upper.endswith("_PROXY") or upper.startswith(("OURO", "GITHUB", "COPILOT", "OPENAI",
                                                          "ANTHROPIC", "AZURE", "XDG_")):
            continue
        env[key] = value
    env["HOME"] = str(home)
    env["NO_PROXY"] = env["no_proxy"] = "127.0.0.1,localhost"
    return env


# --------------------------------------------------------------------------------------------
# Control API turn streams (`POST /v1/turns/stream`)
# --------------------------------------------------------------------------------------------


@dataclass
class SseEvent:
    """One server-sent event as it arrived: its name, its data (parsed as JSON, or the text when
    it is not JSON) and when its last byte arrived (`time.monotonic()`)."""

    name: str
    data: Any
    at: float


def parse_sse(buffer: bytes) -> Tuple[List[Tuple[str, str]], bytes, int]:
    """Splits the whole events off the front of `buffer`. Returns each as `(name, data)` (named
    `message` when it names none, its `data:` lines joined with newlines), the bytes left (an
    event still arriving) and how many comment lines (`:`, a keep-alive) it skipped."""
    text = buffer.replace(b"\r\n", b"\n")
    events: List[Tuple[str, str]] = []
    comments = 0
    while b"\n\n" in text:
        block, text = text.split(b"\n\n", 1)
        name, data = "message", []
        for line in block.decode("utf-8", errors="replace").split("\n"):
            if line.startswith(":"):
                comments += 1
                continue
            key, _, value = line.partition(":")
            value = value[1:] if value.startswith(" ") else value
            if key == "event":
                name = value
            elif key == "data":
                data.append(value)
        if data:
            events.append((name, "\n".join(data)))
    return events, text, comments


class TurnStream:
    """A turn the Control API streams (`POST /v1/turns/stream`), read on a thread of its own as
    its events arrive, so a scenario can act in the middle of the turn (cancel it, say) and still
    see every event and when each came. Any status but 200 is kept, with its body, as
    `refusal`."""

    def __init__(self, addr: str, token: str, body: Dict[str, Any], timeout: float = 90.0) -> None:
        host, _, port = addr.rpartition(":")
        self.events: List[SseEvent] = []
        self.comments = 0
        self.refusal: Any = None
        self.failure: Optional[str] = None
        # Bytes left over at the end: an event the stream cut off before it ended.
        self.unfinished = b""
        self.closed_at: Optional[float] = None
        self.lock = threading.Lock()
        self.closed = threading.Event()
        self.conn = http.client.HTTPConnection(host, int(port), timeout=timeout)
        self.conn.request("POST", "/v1/turns/stream", json.dumps(body).encode(), {
            "Authorization": f"Bearer {token}", "Content-Type": "application/json",
            "Accept": "text/event-stream"})
        self.response = self.conn.getresponse()
        self.status = self.response.status
        self.content_type = self.response.getheader("Content-Type") or ""
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self) -> None:
        pending = b""
        try:
            if self.status != 200:
                raw = self.response.read().decode("utf-8", errors="replace")
                try:
                    self.refusal = json.loads(raw)
                except ValueError:
                    self.refusal = raw
                return
            while True:
                chunk = self.response.read1(65536)
                if not chunk:
                    self.unfinished = pending
                    return
                now = time.monotonic()
                events, pending, comments = parse_sse(pending + chunk)
                with self.lock:
                    self.comments += comments
                    for name, data in events:
                        try:
                            value: Any = json.loads(data)
                        except ValueError:
                            value = data
                        self.events.append(SseEvent(name, value, now))
        except (OSError, http.client.HTTPException) as err:
            self.failure = f"{type(err).__name__}: {err}"
        finally:
            self.closed_at = time.monotonic()
            self.conn.close()
            self.closed.set()

    def snapshot(self) -> List[SseEvent]:
        with self.lock:
            return list(self.events)

    def named(self, name: str) -> List[SseEvent]:
        return [e for e in self.snapshot() if e.name == name]

    def last(self) -> Optional[SseEvent]:
        events = self.snapshot()
        return events[-1] if events else None

    def text(self) -> str:
        """The reply text its `delta` events carried, in order."""
        return "".join(str(e.data.get("text", "")) for e in self.named("delta")
                       if isinstance(e.data, dict))

    def wait_for(self, name: str, timeout: float) -> bool:
        """Waits until an event called `name` arrives: False when the stream ends without one."""
        wait_until(lambda: self.named(name) or self.closed.is_set(), timeout, 0.02)
        return bool(self.named(name))

    def wait_closed(self, timeout: float) -> bool:
        return self.closed.wait(timeout)


class World:
    def __init__(self, label: str, ctx: Context, edit_fault: Optional[str] = None,
                 habits: Optional[Dict[str, str]] = None,
                 extra_senses: Tuple[str, ...] = (), a2a: bool = False,
                 stub_ffmpeg: bool = True) -> None:
        self.stub_ffmpeg = stub_ffmpeg
        self.ctx = ctx
        self.label = label
        self._settings = edit_fault, habits, extra_senses, a2a

    def __enter__(self) -> World:
        self._run = AgentRun(self.label, f"{AGENT_NAME}.ouro", MAX_SOCKET_PATH_BYTES,
                             self.ctx.keep_artifacts, CLI_SECONDS)
        self.root = self._run.root
        self._servers = ExitStack()
        try:
            if self.ctx.keep_artifacts:
                log(f"scenario {self.label}: keeping artifacts in {self.root}")
            self._prepare(*self._settings)
            self.bb.start()
            self.model.start()
            self.teams.start()
            self.credential_file.write_text(json.dumps(
                {"token": PROVIDER_TOKEN, "base_url": self.model.url}) + "\n")
            return self
        except BaseException as err:
            try:
                self._servers.close()
            finally:
                self._close(_failed(err))
            raise

    def _prepare(self, edit_fault: Optional[str], habits: Optional[Dict[str, str]],
                 extra_senses: Tuple[str, ...], a2a: bool) -> None:
        self.home = self.root / "home"
        self.logs = self.root / "logs"
        secrets = self.root / "secrets"
        for directory in (self.home, self.logs, secrets):
            self._run.mkdir(directory)
        password = f"bb-pass-{os.urandom(6).hex()}"
        self.webhook_secret = f"hook-{os.urandom(6).hex()}"
        self.password_file = secrets / "bluebubbles-password"
        self.password_file.write_text(password + "\n")
        self.webhook_secret_file = secrets / "webhook-secret"
        self.webhook_secret_file.write_text(self.webhook_secret + "\n")
        self.bb = BlueBubblesMock(password, edit_fault, self.ctx.edit_stall_s)
        self._servers.callback(self.bb.stop)
        self.model = ModelMock()
        self._servers.callback(self.model.stop)
        self.webhook_port = free_port()
        # The loopback port sense-a2a listens on, named in agent.json; None without an a2a sense.
        self.a2a_port = free_port() if a2a else None
        self.bundle = write_synthetic_bundle(self.root, self.webhook_port, habits, extra_senses,
                                             self.a2a_port, self._run.mkdir)
        self.credential_file = secrets / "copilot-credential.json"
        self.daemon: Optional[Child] = None
        self.sense: Optional[Child] = None
        self.second: Optional[Child] = None
        self.a2a: Optional[Child] = None
        # Teams and `sense-teams`, once `start_teams_sense` has started them.
        self.teams = TeamsMock()
        self._servers.callback(self.teams.stop)
        self.teams_sense: Optional[Child] = None
        self.teams_port = free_port()
        # sense-a2a's key store in this world: the throwaway keychain (macOS), once made, or
        # the key folder (elsewhere). See `a2a_key_store`.
        self.keychain: Optional[Path] = None
        self.a2a_key_dir = self.root / "a2a-keys"
        self.env = isolated_env(self.home)
        # A build Mac hasn't got Housesitter's job that finds a dead line to Apple, and `doctor` is red without it where an agent
        # gets texts. A work Mac goes without it on purpose, so that's what each world says it is.
        sort = self.root / "housesitter.json"
        sort.write_text(json.dumps({"fleet": {"kind": "work"}}))
        self.env["HOUSESITTER_CONFIG"] = str(sort)
        # Only the isolated Linux package check needs real photo tools.
        names = ("whisper-cli", "ffmpeg", "ffprobe") if self.stub_ffmpeg else ("whisper-cli",)
        tools = [self.home / ".local" / "bin" / t for t in names]
        model = self.state / "tools" / "whisper-cpp" / "models" / "ggml-base.en.bin"
        for path in (*tools, model):
            self._run.mkdir(path.parent)
            path.write_text("#!/bin/sh\n")
            if path.name in ("ffmpeg", "ffprobe"):
                # Both daemon setup and a stopped agent's doctor probe the pair.
                with path.open("a") as script:
                    script.write(f'if [ "$1" = -version ]; then echo "{path.name} version 7.1"; fi\n')
            path.chmod(0o755)
        if self.ctx.desk is not None:
            shutil.copytree(self.ctx.desk, self.home / DESK_CACHE)
        self.webhooks: Dict[str, Dict[str, Any]] = {}
        # Where the programs run from, once `install_release_before` or `install_this_build` has put
        # a build there.
        self.installed: Optional[Path] = None
        # Whether the daemon reads the sign-in `sign_in` stored, as an installed agent does.
        self.signed_in = False

    # -- lifecycle ---------------------------------------------------------------------------

    def _close(self, failed: bool) -> None:
        self._run.finish(failed)
        if failed and not self.ctx.keep_artifacts:
            log(f"scenario {self.label}: run failed; artifacts kept in {self.root}")

    def _check_paths(self) -> None:
        # Don't read a replacement's daemon descriptor or report it as our evidence.
        try:
            self._run.request("check")
        except OSError:
            try:
                self._servers.close()
            finally:
                self._run.finish(True)
            raise

    def __exit__(self, *exc: Any) -> None:
        try:
            self._leave(*exc)
        except Exception as err:
            if exc[1] is None:
                raise
            # What went wrong inside is the result; this only adds to it.
            log(f"scenario {self.label}: could not tidy up: {type(err).__name__}: {err}")

    def _leave(self, *exc: Any) -> None:
        if isinstance(exc[1], KeyboardInterrupt):
            # An interrupted command can still have a reply in the pipe.
            # Let EOF stop the children rather than starting another request.
            try:
                self._servers.close()
            finally:
                self._close(False)
            return
        self._check_paths()
        try:
            with self._servers:
                if self.teams_sense is not None:
                    self.teams_sense.stop()
                self.stop_a2a_sense(wait=False)
                self.stop_second_sense(wait=False)
                self.stop_sense(wait=False)
                self.stop_daemon()
                self.delete_keychain()
        except BaseException as err:
            self._close(_failed(err))
            raise
        if exc[0] is None and self.ctx.defer_verdict:
            self.ctx.defer_verdict(self)
        else:
            self.finish(_failed(exc[1]))

    def finish(self, failed: bool) -> None:
        if failed or self.ctx.keep_artifacts or self.ctx.artifacts_dir:
            self._check_paths()
            try:
                self._save_artifacts()
            except BaseException:
                self._close(True)
                raise
        self._close(failed)

    def _save_artifacts(self) -> None:
        self._run.write(self.root / "artifacts.json", json.dumps({
            "bluebubbles": self.bb.snapshot(),
            "teams": self.teams.calls,
            "model_requests": [{"seq": r.seq, "rule": r.rule, "headers": r.headers,
                                "body": r.body, "status": r.status, "cut": r.cut}
                               for r in self.model.requests + self.model.second_looks],
            "quick_questions": [r.body for r in self.model.quick_questions],
        }, indent=2))
        if self.ctx.artifacts_dir:
            dest = self.ctx.artifacts_dir / self.label
            try:
                dest.mkdir(mode=0o700)
            except FileExistsError:
                dest = Path(tempfile.mkdtemp(prefix=f"{self.label}-", dir=self.ctx.artifacts_dir))
            shutil.copytree(self.root, dest, dirs_exist_ok=True, symlinks=True,
                            ignore=_ignore_uncopyable, copy_function=_copy_if_there)
            log(f"scenario {self.label}: artifacts copied to {dest}")

    @property
    def state(self) -> Path:
        return self.bundle / "state"

    @property
    def staging_dir(self) -> Path:
        return self.state / "senses" / "imessage-staging"

    def _bin(self, name: str) -> str:
        return str((self.installed or self.ctx.bin_dir) / name)

    def install_release_before(self) -> str:
        """Installs the newest published release in this world with this build's own updater, and
        runs the programs from there from now on. Returns its version."""
        folder = self.root / "bin"
        self._run.mkdir(folder)
        for attempt in range(1, RELEASE_FETCH_TRIES + 1):
            try:
                code, said, text = self.run_cli("update", "--install-dir", str(folder), "--json",
                                                timeout=RELEASE_FETCH_SECONDS)
            except HarnessError as err:
                code, said, text = None, None, str(err)
            needed = ("ouro-v2", "sense-imessage")
            if code == 0 and all((folder / name).is_file() for name in needed):
                self.installed = folder
                return str(said["data"]["latest_version"])
            log(f"scenario {self.label}: the release before, try {attempt} of "
                f"{RELEASE_FETCH_TRIES}: exit {code}: {text.strip()[:400]}")
            time.sleep(5 * attempt)
        raise HarnessError("could not install the newest published release from GitHub")

    def install_this_build(self) -> str:
        """Installs the build under test in this world, and runs the programs from there from now
        on. Returns its version."""
        folder = self.root / "bin"
        self._run.mkdir(folder)
        for name in BINARIES:
            shutil.copy2(self.ctx.bin_dir / name, folder / name)
        self.installed = folder
        return describe_build(folder)["ouro-v2"].get("version", "")

    def stage_this_build(self) -> None:
        """Copies this build beside the installed one, for `install_staged`."""
        for name in BINARIES:
            shutil.copy2(self.ctx.bin_dir / name, self.installed / f"{name}.staged")

    def install_staged(self) -> None:
        """Puts the staged build in place while the old programs run, each by a rename, as the
        updater does."""
        for name in BINARIES:
            (self.installed / f"{name}.staged").replace(self.installed / name)

    def _spawn(self, name: str, args: List[str],
               env: Optional[Dict[str, str]] = None) -> Child:
        return self._run.spawn([self._bin(name)] + args, self.env if env is None else env,
                               self.logs / f"{name}.log")

    def log_tail(self, name: str, lines: int = 20) -> str:
        path = self.logs / f"{name}.log"
        if not path.exists():
            return "(no output)"
        return "\n".join(path.read_text(errors="replace").splitlines()[-lines:])

    def start(self) -> None:
        self.start_daemon()
        self.start_sense()

    def shut_down(self) -> None:
        """Stops the daemon the way a person does, and expects it to end cleanly."""
        code, _, said = self.run_cli("down")
        try:
            ended = self.daemon.wait(timeout=10) if code == 0 else None
        except subprocess.TimeoutExpired:
            ended = "still running after 10s"
        if ended != 0:
            raise HarnessError(f"`ouro-v2 down` exited {code}, the daemon {ended}: {said}")
        self.stop_daemon()

    def restart(self) -> None:
        self.stop_sense(wait=False)
        self.shut_down()
        self.start()

    def sign_in(self, token: str) -> Tuple[int, str]:
        """The owner stores a Copilot sign-in with `ouro-v2 auth`, and each `start_daemon` from now
        on reads that one. It goes where this machine has no other: on macOS the world's throwaway
        keychain, elsewhere a file in the world's HOME, as `secret-tool` refuses to keep it."""
        if sys.platform == "darwin":
            self.make_keychain()
        elif not self.signed_in:
            tool = self.home / ".local" / "bin" / "secret-tool"
            tool.write_text("#!/bin/sh\necho 'Cannot autolaunch D-Bus without X11 $DISPLAY' >&2\n"
                            "exit 1\n")
            tool.chmod(0o755)
            self.env["PATH"] = f"{tool.parent}{os.pathsep}{self.env.get('PATH', os.defpath)}"
        self.signed_in = True
        self.credential_file.write_text(json.dumps(
            {"token": token, "base_url": self.model.url}) + "\n")
        code, _, said = self.run_cli("auth", "--provider", "github-copilot",
                                     "--credential-file", str(self.credential_file))
        return code, said

    def start_daemon(self, timeout: float = START_SECONDS) -> None:
        given = [] if self.signed_in else ["--credential-file", str(self.credential_file)]
        self.daemon = self._spawn("ouro-v2", ["up", "--foreground", "--bundle", str(self.bundle),
                                               *given])
        if not wait_until(self._daemon_ready, timeout):
            raise HarnessError(f"ouro-v2 did not become healthy:\n{self.log_tail('ouro-v2')}")
        token = self.state / "sense-tokens" / "imessage.token"
        if not wait_until(token.exists, 10):
            raise HarnessError("ouro-v2 did not mint the imessage sense token")

    def _daemon_ready(self) -> bool:
        if self.daemon is None or self.daemon.poll() is not None:
            raise HarnessError(f"ouro-v2 exited during startup:\n{self.log_tail('ouro-v2')}")
        desc = self.descriptor()
        if not desc or desc.get("pid") != self.daemon.pid:
            return False
        try:
            status, body = self._request(desc, "GET", "/v1/health", None, 2)
        except OSError:
            return False
        return status == 200 and isinstance(body, dict) and body.get("ok") is True

    def start_sense(self, timeout: float = START_SECONDS) -> None:
        self.sense = self._spawn("sense-imessage", [
            "--sense-socket", str(self.state / "sense.sock"),
            "--token-file", str(self.state / "sense-tokens" / "imessage.token"),
            "--listen", f"127.0.0.1:{self.webhook_port}",
            "--server-url", self.bb.url,
            "--password-file", str(self.password_file),
            "--webhook-secret-file", str(self.webhook_secret_file),
            "--staging-dir", str(self.staging_dir),
            "--allow-loopback-http",
        ])
        if not wait_until(lambda: self._alive_and_connected(self.sense, "sense-imessage",
                                                            "imessage"), timeout):
            raise HarnessError(f"sense-imessage never connected:\n{self.log_tail('sense-imessage')}")

    def start_second_sense(self, timeout: float = START_SECONDS) -> None:
        """Starts `sense-ahp` on the daemon's socket and waits until the daemon counts it
        connected: the handshake, and the reconcile that runs before it is answered, are done."""
        token = self.state / "sense-tokens" / f"{SECOND_SENSE}.token"
        if not token.exists():
            raise HarnessError(f"ouro-v2 did not mint the {SECOND_SENSE} sense token")
        self.second = self._spawn("sense-ahp", [
            "--sense-socket", str(self.state / "sense.sock"),
            "--token-file", str(token),
            "--listen", "127.0.0.1:0",
        ])
        if not wait_until(lambda: self._alive_and_connected(self.second, "sense-ahp",
                                                            SECOND_SENSE), timeout):
            raise HarnessError(f"sense-ahp never connected:\n{self.log_tail('sense-ahp')}")

    def stop_second_sense(self, wait: bool = True) -> None:
        """Stops `sense-ahp`; with `wait`, also waits until the running daemon counts it gone."""
        if self.second is None:
            return
        self.second.stop()
        self.second = None
        if wait and self.daemon is not None and self.daemon.poll() is None:
            if not wait_until(lambda: self.sense_connected(SECOND_SENSE) is False, 15):
                raise HarnessError("ouro-v2 still counts sense-ahp connected after it exited")

    def start_a2a_sense(self, timeout: float = START_SECONDS) -> None:
        """Starts `sense-a2a` on the daemon's socket, listening on the loopback port agent.json
        names, with its signing key in this world's own store (`a2a_key_store`), and waits until
        the daemon counts it connected."""
        if self.a2a_port is None:
            raise HarnessError("this world's agent.json has no a2a sense")
        token = self.state / "sense-tokens" / f"{A2A_SENSE}.token"
        if not token.exists():
            raise HarnessError(f"ouro-v2 did not mint the {A2A_SENSE} sense token")
        store, env = self.a2a_key_store()
        self.a2a = self._spawn("sense-a2a", [
            "--sense-socket", str(self.state / "sense.sock"),
            "--token-file", str(token),
            "--agent-name", AGENT_NAME,
            "--listen", f"127.0.0.1:{self.a2a_port}",
            "--public-url", f"http://127.0.0.1:{self.a2a_port}",
            "--seen-dir", str(self.state / "senses" / A2A_SENSE / "seen"),
            *store,
        ], env)
        if not wait_until(lambda: self._alive_and_connected(self.a2a, "sense-a2a", A2A_SENSE),
                          timeout):
            raise HarnessError(f"sense-a2a never connected:\n{self.log_tail('sense-a2a')}")

    def stop_a2a_sense(self, wait: bool = True) -> None:
        """Stops `sense-a2a`; with `wait`, also waits until the running daemon counts it gone."""
        if self.a2a is None:
            return
        self.a2a.stop()
        self.a2a = None
        if wait and self.daemon is not None and self.daemon.poll() is None:
            if not wait_until(lambda: self.sense_connected(A2A_SENSE) is False, 15):
                raise HarnessError("ouro-v2 still counts sense-a2a connected after it exited")

    def start_teams_sense(self, timeout: float = START_SECONDS) -> None:
        """Starts `sense-teams` on the daemon's socket, with this world's stand-in for Teams, and
        waits until the daemon counts it connected."""
        token = self.state / "sense-tokens" / f"{TEAMS_SENSE}.token"
        if not token.exists():
            raise HarnessError(f"ouro-v2 did not mint the {TEAMS_SENSE} sense token")
        secret = self.root / "secrets" / "teams-app-secret"
        secret.write_text(f"teams-{os.urandom(6).hex()}\n")
        self.teams_sense = self._spawn("sense-teams", [
            "--sense-socket", str(self.state / "sense.sock"),
            "--token-file", str(token),
            "--listen", f"127.0.0.1:{self.teams_port}",
            "--app-id", TEAMS_APP_ID,
            "--app-secret-file", str(secret),
            "--staging-dir", str(self.state / "senses" / "teams-staging"),
            "--token-url", f"{self.teams.url}/token",
            "--openid-url", f"{self.teams.url}/openid",
            "--allow-loopback-http",
        ])
        if not wait_until(lambda: self._alive_and_connected(self.teams_sense, "sense-teams",
                                                            TEAMS_SENSE), timeout):
            raise HarnessError(f"sense-teams never connected:\n{self.log_tail('sense-teams')}")

    def deliver_teams(self, message_id: str, text: str) -> int:
        """The friend writes in their Teams chat. Returns the HTTP status the sense answered."""
        return http_request("POST", f"http://127.0.0.1:{self.teams_port}/api/messages",
                            self.teams.activity(message_id, text),
                            {"Authorization": self.teams.bearer()}, timeout=30)[0]

    def a2a_key_store(self) -> Tuple[List[str], Dict[str, str]]:
        """sense-a2a's key-store flags and environment in this world. On macOS, a throwaway
        login keychain in the world's HOME (made on first use) under a service no real install
        uses. Elsewhere, the world's key folder, with a PATH that has no `secret-tool`: sense-a2a
        then finds no OS keychain, as on a server, and a desktop's real one is never used."""
        if sys.platform == "darwin":
            self.make_keychain()
            return ["--keychain-service", A2A_KEYCHAIN_SERVICE], self.env
        no_tools = self.root / "no-keychain-tools"
        self._run.mkdir(no_tools)
        self._run.mkdir(self.a2a_key_dir)
        return (["--plaintext-key-dir", str(self.a2a_key_dir)],
                {**self.env, "PATH": str(no_tools)})

    def security(self, *args: str) -> Tuple[int, str, str]:
        """Runs macOS's `security` in the world's environment, whose HOME is the world's, so it
        sees the world's keychain and never this machine's real one: exit code, stdout, stderr."""
        out = subprocess.run([SECURITY, *args], stdin=subprocess.DEVNULL, capture_output=True,
                             encoding="utf-8", errors="replace", env=self.env, timeout=30,
                             check=False)
        return out.returncode, out.stdout.strip(), out.stderr.strip()

    def make_keychain(self) -> None:
        """Makes the world's throwaway login keychain, unlocked and never locking, and checks
        that `security` in the world's environment now uses it as its default. If it does not,
        the gate stops rather than let sense-a2a write to this machine's real keychain."""
        if self.keychain is not None:
            return
        path = self.home / "Library" / "Keychains" / "login.keychain-db"
        self._run.mkdir(path.parent)
        code, _, err = self.security("create-keychain", "-p", os.urandom(16).hex(), str(path))
        if code != 0:
            raise HarnessError(f"could not make the world's keychain (security exit {code}): {err}")
        self.keychain = path
        code, _, err = self.security("set-keychain-settings", str(path))
        if code != 0:
            raise HarnessError(f"could not keep the world's keychain unlocked (security exit "
                               f"{code}): {err}")
        code, out, err = self.security("default-keychain")
        named = out.strip().strip('"')
        if code != 0 or not named or Path(named).resolve() != path.resolve():
            raise HarnessError("`security` does not use the world's keychain as its default "
                               f"(it names {named or err!r}), so sense-a2a would write to this "
                               "machine's real keychain; not starting it")

    def delete_keychain(self) -> None:
        """Deletes the world's throwaway keychain, if one was made, with its keys."""
        if self.keychain is None:
            return
        try:
            self.security("delete-keychain", str(self.keychain))
        except (OSError, subprocess.SubprocessError) as err:
            log(f"scenario {self.label}: could not delete the world's keychain: {err}")
        self.keychain = None

    def a2a_seed(self) -> Optional[str]:
        """sense-a2a's signing seed as its store keeps it, so a check can tell it never shows;
        None when there is none."""
        if self.keychain is not None:
            code, out, _ = self.security("find-generic-password", "-s", A2A_KEYCHAIN_SERVICE,
                                         "-a", AGENT_NAME, "-w")
            return out if code == 0 and out else None
        try:
            seed = json.loads((self.a2a_key_dir / f"{AGENT_NAME}.json").read_text()).get("seed")
        except (OSError, ValueError, AttributeError):
            return None
        return seed if isinstance(seed, str) and seed else None

    def a2a_get(self, path: str, headers: Optional[Dict[str, str]] = None) -> Tuple[int, Any]:
        """`GET <path>` from sense-a2a's listener, over loopback: (status, parsed body)."""
        return http_request("GET", f"http://127.0.0.1:{self.a2a_port}{path}", None, headers, 5)

    def _alive_and_connected(self, proc: Optional[Child], name: str,
                             sense_id: str) -> bool:
        if proc is None or proc.poll() is not None:
            raise HarnessError(f"{name} exited:\n{self.log_tail(name)}")
        return self.sense_connected(sense_id) is True

    def sense_connected(self, sense_id: str) -> Optional[bool]:
        """Whether the daemon counts `sense_id` connected; None if it could not be asked."""
        try:
            status, body = self.control("GET", "/v1/senses", timeout=2)
        except OSError:
            return None
        if status != 200 or not isinstance(body, dict):
            return None
        return any(s.get("id") == sense_id and s.get("connected") for s in body.get("senses", []))

    def stop_sense(self, wait: bool = True) -> None:
        """Stops `sense-imessage`; with `wait`, also waits until the running daemon counts it gone,
        so a `start_sense` after it can't take the old connection for the new one."""
        if self.sense is None:
            return
        self.sense.stop()
        self.sense = None
        if wait and self.daemon is not None and self.daemon.poll() is None:
            if not wait_until(lambda: self.sense_connected("imessage") is False, 15):
                raise HarnessError("ouro-v2 still counts sense-imessage connected after it exited")

    def stop_daemon(self) -> None:
        if self.daemon is None:
            return
        # A health response can't prove a mutable descriptor belongs to our
        # child. Stop only the process group the owner actually launched.
        self.daemon.stop()
        self.daemon = None

    # -- doors into the world ------------------------------------------------------------------

    def descriptor(self) -> Optional[Dict[str, Any]]:
        try:
            return json.loads((self.state / "daemon.json").read_text())
        except (OSError, ValueError):
            return None

    def control(self, method: str, path: str, body: Optional[Any] = None,
                timeout: float = 10.0) -> Tuple[int, Any]:
        desc = self.descriptor()
        if not desc:
            raise OSError("daemon descriptor missing")
        return self._request(desc, method, path, body, timeout)

    @staticmethod
    def _request(desc: Dict[str, Any], method: str, path: str, body: Any,
                 timeout: float) -> Tuple[int, Any]:
        return http_request(method, f"http://{desc['addr']}{path}", body,
                            {"Authorization": f"Bearer {desc['token']}"}, timeout)

    def stream_turn(self, body: Dict[str, Any], timeout: float = 90.0) -> TurnStream:
        """Starts a turn on the Control API's stream (`POST /v1/turns/stream`) with the token in
        the daemon's `daemon.json`, as a companion app would, and reads it as it runs."""
        desc = self.descriptor()
        if not desc:
            raise OSError("daemon descriptor missing")
        return TurnStream(str(desc["addr"]), str(desc["token"]), body, timeout)

    def run_cli(self, *args: str, timeout: float = CLI_SECONDS) -> Tuple[int, Any, str]:
        """Runs `ouro-v2 --bundle <this world's bundle> <args>` the way the owner would at a
        terminal, in the world's environment, while the world runs. Returns the exit code, the
        output parsed as JSON (None when it is not JSON) and the output as text. Each run is also
        appended to `logs/ouro-v2-cli.log`."""
        command = [self._bin("ouro-v2"), "--bundle", str(self.bundle), *args]
        shown = " ".join(["ouro-v2", "--bundle", "<bundle>", *args])
        try:
            out = self._run.request("run", command, self.env, timeout)
        except subprocess.TimeoutExpired as err:
            raise HarnessError(f"`{shown}` did not finish within {timeout:g}s") from err
        self._run.write(self.logs / "ouro-v2-cli.log",
                        f"$ {shown}\n{out.stdout}{out.stderr}[exit {out.returncode}]\n")
        try:
            parsed = json.loads(out.stdout)
        except ValueError:
            parsed = None
        return out.returncode, parsed, out.stdout

    def deliver(self, guid: str, text: str, thread_originator: Optional[str] = None,
                attachments: Optional[List[Dict[str, Any]]] = None) -> int:
        """The friend sends a message: BlueBubbles shows it and posts the webhook to the sense."""
        self.bb.add_inbound(guid, text, thread_originator)
        data = friend_message(guid, text)
        if thread_originator:
            data["threadOriginatorGuid"] = thread_originator
        if attachments:
            data["attachments"] = attachments
        self.webhooks[guid] = {"type": "new-message", "data": data}
        if self.bb.history is not None:
            with self.bb.lock:
                self.bb.history.append(data)
        return self.redeliver(guid)

    def redeliver(self, guid: str) -> int:
        """BlueBubbles posts a message's webhook again, as it does when it never saw a 200."""
        return self.post_webhook(self.webhooks[guid])

    def post_webhook(self, payload: Dict[str, Any], secret: Optional[str] = None) -> int:
        """Posts a webhook to the sense as BlueBubbles does: with the world's secret, or with
        `secret`, as a server still set up with an old one would. Returns the HTTP status."""
        return self.webhook_answer(payload, secret)[0]

    def webhook_answer(self, payload: Dict[str, Any],
                       secret: Optional[str] = None) -> Tuple[int, Any]:
        """`post_webhook`, returning the sense's answer as well as the HTTP status: `ok` once it
        handed the event on, `duplicate` for one it already has, `ignored` for one it drops."""
        token = urllib.parse.quote(self.webhook_secret if secret is None else secret)
        return http_request(
            "POST", f"http://127.0.0.1:{self.webhook_port}/bluebubbles-webhook?secret={token}",
            payload, timeout=30)

    def set_agent_setting(self, key: str, value: Any) -> None:
        """Sets one top-level member of the bundle's `agent.json`, as the owner editing it would."""
        path = self.bundle / "agent.json"
        agent = json.loads(path.read_text(encoding="utf-8"))
        agent[key] = value
        path.write_text(json.dumps(agent, indent=2) + "\n", encoding="utf-8")

    def visible_reply(self, inbound_guid: str) -> str:
        return norm(" ".join(b.text for b in self.bb.agent_bubbles_after(inbound_guid)))

    def wait_reply(self, inbound_guid: str, expected: str, timeout: float = 30.0) -> bool:
        return wait_until(lambda: self.visible_reply(inbound_guid) == norm(expected), timeout)

    def session_files(self) -> List[str]:
        sessions = self.state / "sessions"
        return sorted(p.name for p in sessions.glob("*.history.json")) if sessions.is_dir() else []

    def db_rows(self, sql: str, params: Tuple[Any, ...] = ()) -> List[Tuple[Any, ...]]:
        con = sqlite3.connect(str(self.state / "ouro.db"), timeout=5)
        try:
            return con.execute(sql, params).fetchall()
        finally:
            con.close()

    def turn(self, key: str) -> Optional[Dict[str, Any]]:
        """The turn journal's row for `key` (`status`, `attempts`), or None if it has none."""
        try:
            rows = self.db_rows("SELECT status, attempts FROM turn_attempts WHERE inbound_key = ?",
                                (key,))
        except sqlite3.Error:
            return None
        return {"status": str(rows[0][0]), "attempts": int(rows[0][1])} if rows else None

    def turn_status(self, key: str) -> Optional[str]:
        row = self.turn(key)
        return row["status"] if row else None

    def turn_error(self, key: str) -> Optional[str]:
        """Why the turn's last failed attempt failed, as the turn journal keeps it, or None."""
        try:
            rows = self.db_rows("SELECT last_error FROM turn_attempts WHERE inbound_key = ?",
                                (key,))
        except sqlite3.Error:
            return None
        return str(rows[0][0]) if rows and rows[0][0] is not None else None

    def inbound(self, key: str) -> Optional[Dict[str, Any]]:
        """What a sense handed the daemon under `key`, as the inbound journal keeps it (`params`
        holds the message's content blocks and transport details), or None if it has no row."""
        try:
            rows = self.db_rows("SELECT payload FROM inbound_journal WHERE idempotency_key = ?",
                                (key,))
            value = json.loads(rows[0][0]) if rows else None
        except (sqlite3.Error, ValueError):
            return None
        return value if isinstance(value, dict) else None

    def answer_sends(self, key: str) -> List[Dict[str, Any]]:
        """The side-effect journal's records of the turn's answer (`out:<turn>:<n>`), in order:
        each is one send the daemon attempted, with its `status` (`receipt` once delivered)."""
        try:
            rows = self.db_rows(
                "SELECT idempotency_key, status, attempts FROM side_effect_journal "
                "WHERE substr(idempotency_key, 1, ?) = ? ORDER BY idempotency_key",
                (len(f"out:{key}:"), f"out:{key}:"))
        except sqlite3.Error:
            return []
        return [{"key": str(k), "status": str(s), "attempts": int(a)} for k, s, a in rows]

    def wait_turn_settled(self, key: str, timeout: float = SETTLE_SECONDS) -> bool:
        """Waits until the turn is `completed`, which the host records only after the answer's
        receipt, so a restart from here on finds nothing left to recover."""
        return wait_until(lambda: self.turn_status(key) == "completed", timeout, 0.1)

    def wait_chat_settled(self, key: str) -> bool:
        """Waits for a chat's turn and the agent's second look after it, so that what is written
        next opens a turn of its own instead of joining the look."""
        return self.wait_turn_settled(key) and self.wait_turn_settled(key + "#look")

    def habit_turn_status(self, habit_id: str) -> Optional[str]:
        """The turn journal's status for the habit's latest run (`habit:<id>:<due>`), if any."""
        try:
            rows = self.db_rows("SELECT status FROM turn_attempts WHERE inbound_key LIKE ? "
                                "ORDER BY inbound_key DESC LIMIT 1", (f"habit:{habit_id}:%",))
        except sqlite3.Error:
            return None
        return str(rows[0][0]) if rows else None

    def journal_mode(self) -> str:
        try:
            return str(self.db_rows("PRAGMA journal_mode")[0][0])
        except (sqlite3.Error, IndexError):
            return "unreadable"

    def habit_receipts(self, habit_id: str) -> List[Dict[str, Any]]:
        try:
            rows = self.db_rows("SELECT body FROM habit_receipts")
        except sqlite3.Error:
            return []
        out = []
        for (body,) in rows:
            try:
                receipt = json.loads(body)
            except ValueError:
                continue
            if receipt.get("habit_id") == habit_id:
                out.append(receipt)
        return sorted(out, key=lambda r: r.get("ran_at_ms", 0))

    def scheduled_tasks(self) -> List[Dict[str, Any]]:
        """Every timer and watch as the store keeps it (its JSON body)."""
        return [json.loads(body) for (body,) in self.db_rows("SELECT body FROM scheduled_tasks")
                if body]

    def habit_row(self, habit_id: str) -> Optional[Dict[str, Any]]:
        """The habit as the store keeps it (its JSON body), or None when it has no row."""
        try:
            rows = self.db_rows("SELECT body FROM habits WHERE id = ?", (habit_id,))
            body = json.loads(rows[0][0]) if rows else None
        except (sqlite3.Error, ValueError):
            return None
        return body if isinstance(body, dict) else None

    def turn_keys(self) -> List[str]:
        """Every turn the turn journal holds, by key, sorted."""
        try:
            return sorted(str(k) for (k,) in self.db_rows("SELECT inbound_key FROM turn_attempts"))
        except sqlite3.Error:
            return []

    def record_counts(self, tables: Tuple[str, ...]) -> Dict[str, Optional[int]]:
        """How many records each of `tables` holds in the live database (`count_records`)."""
        con = sqlite3.connect(str(self.state / "ouro.db"), timeout=5)
        try:
            return count_records(con, tables)
        finally:
            con.close()

    def journals(self, keys: List[str]) -> Dict[str, Dict[str, Any]]:
        """What the live database's journals hold for each turn key (`journal_rows`)."""
        con = sqlite3.connect(str(self.state / "ouro.db"), timeout=5)
        try:
            return {key: journal_rows(con, key) for key in keys}
        finally:
            con.close()

    def secrets(self) -> Dict[str, str]:
        """Every secret in this world, by what it is: BlueBubbles' password, the webhook secret,
        the provider token, the daemon's control token and each sense token it minted. No
        command, report or reply may ever show one."""
        found = {"BlueBubbles password": self.password_file.read_text().strip(),
                 "webhook secret": self.webhook_secret,
                 "provider token": PROVIDER_TOKEN}
        if self.signed_in:
            found.update({"refused sign-in": OLD_SIGN_IN, "new sign-in": NEW_SIGN_IN})
        desc = self.descriptor() or {}
        if isinstance(desc.get("token"), str):
            found["control token"] = desc["token"]
        tokens = self.state / "sense-tokens"
        for path in sorted(tokens.glob("*.token")) if tokens.is_dir() else []:
            found[f"{path.stem} sense token"] = path.read_text().strip()
        return {name: value for name, value in found.items() if value}


def journal_rows(con: sqlite3.Connection, key: str) -> Dict[str, Any]:
    """What a database's journals hold for one turn: its turn journal row (`[status, attempts]`,
    or None), how many inbound journal rows hold its message, and the status of each of its
    answer's sends (`out:<turn>:<n>`), in order."""
    turn = con.execute("SELECT status, attempts FROM turn_attempts WHERE inbound_key = ?",
                       (key,)).fetchone()
    inbound = con.execute("SELECT count(*) FROM inbound_journal WHERE idempotency_key = ?",
                          (key,)).fetchone()[0]
    sends = con.execute(
        "SELECT status FROM side_effect_journal WHERE substr(idempotency_key, 1, ?) = ? "
        "ORDER BY idempotency_key", (len(f"out:{key}:"), f"out:{key}:")).fetchall()
    return {"turn": [str(turn[0]), int(turn[1])] if turn else None, "inbound": int(inbound),
            "sends": [str(status) for (status,) in sends]}


def count_records(con: sqlite3.Connection, tables: Tuple[str, ...]) -> Dict[str, Optional[int]]:
    """How many records each of `tables` holds in a database, by table: None for one it lacks."""
    counts: Dict[str, Optional[int]] = {}
    for table in tables:
        try:
            counts[table] = int(con.execute(f'SELECT count(*) FROM "{table}"').fetchone()[0])
        except sqlite3.Error:
            counts[table] = None
    return counts


def read_snapshot(path: Path, keys: List[str], count: Tuple[str, ...] = ()) -> Dict[str, Any]:
    """Opens a copy of the database the way any SQLite reader can, read-only and as a file that
    cannot change (so reading it writes nothing, not even a lock or WAL file beside it), and
    returns its `integrity_check` lines, its tables, its journals for each turn key and, when
    asked, the records in each table `count` names (`counts`). An `error` says why it could not
    be read."""
    uri = f"file:{urllib.parse.quote(str(path))}?mode=ro&immutable=1"
    try:
        con = sqlite3.connect(uri, uri=True, timeout=5)
    except sqlite3.Error as err:
        return {"error": f"{type(err).__name__}: {err}"}
    try:
        integrity = [str(row[0]) for row in con.execute("PRAGMA integrity_check")]
        tables = sorted(str(name) for (name,) in con.execute(
            "SELECT name FROM sqlite_master WHERE type = 'table'"))
        snap: Dict[str, Any] = {"integrity": integrity, "tables": tables,
                                "journals": {key: journal_rows(con, key) for key in keys}}
        if count:
            snap["counts"] = count_records(con, count)
        return snap
    except sqlite3.Error as err:
        return {"error": f"{type(err).__name__}: {err}"}
    finally:
        con.close()


def planted_key() -> str:
    """A made-up Anthropic-style API key, new for each run: the redactor knows its shape, and
    nothing real has it."""
    return "sk-ant-" + os.urandom(12).hex()


def shown_secrets(text: str, secrets: Dict[str, str]) -> List[str]:
    """The names of the `secrets` whose value appears in `text`."""
    return [name for name, value in secrets.items() if value and value in text]


# --------------------------------------------------------------------------------------------
# Scenario results and the scorecard
# --------------------------------------------------------------------------------------------


@dataclass
class Check:
    name: str
    passed: bool
    detail: str


@dataclass
class ScenarioResult:
    id: str
    title: str
    checks: List[Check] = field(default_factory=list)
    metrics: Dict[str, Any] = field(default_factory=dict)
    error: Optional[str] = None
    seconds: float = 0.0

    def check(self, name: str, passed: Any, detail: str) -> bool:
        self.checks.append(Check(name, bool(passed), detail))
        return bool(passed)

    @property
    def passed(self) -> bool:
        return self.error is None and bool(self.checks) and all(c.passed for c in self.checks)

    def to_json(self) -> Dict[str, Any]:
        out: Dict[str, Any] = {
            "id": self.id,
            "title": self.title,
            "passed": self.passed,
            "seconds": self.seconds,
            "checks": [{"name": c.name, "passed": c.passed, "detail": c.detail} for c in self.checks],
            "metrics": self.metrics,
        }
        if self.error is not None:
            out["error"] = self.error
        return out


def build_scorecard(results: List[ScenarioResult], mode: str,
                    build: Optional[Dict[str, Any]] = None) -> Dict[str, Any]:
    failed = [r.id for r in results if not r.passed]
    return {
        "gate": "ouro lived-in release gate",
        "schema": 1,
        "mode": mode,
        "build": build or {},
        "scenarios": [r.to_json() for r in results],
        "summary": {
            "total": len(results),
            "passed": len(results) - len(failed),
            "failed": len(failed),
            "failed_ids": failed,
        },
        "passed": bool(results) and not failed,
    }


def exit_code(scorecard: Dict[str, Any], mode: str) -> int:
    if mode == "audit":
        return 0
    return 0 if scorecard.get("passed") else 1


def truncated_bubbles(texts: List[str], full: str) -> List[str]:
    """Bubbles left showing an unfinished piece of the reply (a strict prefix, or ending in `(`)."""
    whole = norm(full)
    return [
        t for t in texts
        if norm(t) != whole and (t.rstrip().endswith("(") or whole.startswith(norm(t)))
    ]


def turn_context_block(text: str) -> Optional[str]:
    """The harness's `<turn_context>` block a user turn's text opens with, or None."""
    if not text.startswith(TURN_CONTEXT_OPEN):
        return None
    end = text.find(TURN_CONTEXT_CLOSE)
    return text[:end + len(TURN_CONTEXT_CLOSE)] if end >= 0 else None


def evidence_line(block: Optional[str], name: str) -> Optional[str]:
    """The value of a turn-context block's `name: value` line, or None."""
    for line in (block or "").splitlines():
        if line.startswith(f"{name}:"):
            return line[len(name) + 1:].strip()
    return None


def told_in_context(requests: List[ModelRequest], words: str) -> bool:
    """A previous turn can still quote a limit the current turn was never given."""
    return bool(requests) and all(words in (turn_context_block(q.final_text()) or "")
                                  for q in requests)


def shows_friend_time(line: Optional[str], zone: str, start: float, end: float) -> bool:
    """The turn can start on either side of a minute boundary, even at midnight."""
    if not line or not line.endswith(f"({zone}, {FRIEND_NAME}'s time)"):
        return False
    for minute in range(int(start // 60), int(end // 60) + 1):
        local = datetime.fromtimestamp(minute * 60, ZoneInfo(zone))
        clock = local.strftime("%I:%M%p").lstrip("0").lower()
        if line.startswith(f"{local:%a} {local.day} {local:%b} {clock},"):
            return True
    return False


def heard_at_next_step(request: ModelRequest, result: Optional[str], follow_ups: List[str]) -> bool:
    """The chat adapter sends the tool result, then the words that joined the step. Without a
    `result`, the step was let go for those words and the turn opens with them."""
    messages = request.messages
    if result is not None and (len(messages) < 2 or messages[-2].get("role") != "tool"
                               or result not in message_text(messages[-2])):
        return False
    text = request.final_text()
    positions = [text.find(words) for words in follow_ups]
    prompt = request.all_texts()
    return request.final_role() == "user" and (TURN_CONTEXT_OPEN in text) == (result is None) \
        and -1 not in positions \
        and positions == sorted(positions) \
        and all(sum(part.count(words) for part in prompt) == 1 for words in follow_ups)


def has_reply_targets(request: ModelRequest, original: str, question: str) -> bool:
    """The model needs the inline question's address and the original message's id to react to."""
    text = request.final_text()
    block = turn_context_block(text)
    try:
        address = json.loads(evidence_line(block, "reply_to") or "null")
    except ValueError:
        return False
    return evidence_line(block, "message_id") == question and address == {
        "sense": "imessage", "conversation_id": CHAT_GUID, "in_reply_to": question,
    } and f"(message {original})" in text.partition(TURN_CONTEXT_CLOSE)[2]


def byte_summary(data: Optional[Any]) -> str:
    """`<n> bytes, sha256 <first 12>` of bytes or text (as UTF-8), for a check's detail."""
    if data is None:
        return "nothing"
    raw = data.encode() if isinstance(data, str) else bytes(data)
    return f"{len(raw)} bytes, sha256 {hashlib.sha256(raw).hexdigest()[:12]}"


def first_difference(a: str, b: str, context: int = 40) -> str:
    """Where two texts' UTF-8 bytes first differ, with a little of each from there."""
    x, y = a.encode(), b.encode()
    at = next((i for i, (p, q) in enumerate(zip(x, y)) if p != q), min(len(x), len(y)))
    if at == len(x) == len(y):
        return "identical"
    return f"byte {at}: {x[at:at + context]!r} vs {y[at:at + context]!r}"


def text_values(value: Any, path: str = "") -> List[Tuple[str, str]]:
    """Every string inside a JSON value, with its path (`a.b[0]`)."""
    if isinstance(value, str):
        return [(path, value)]
    if isinstance(value, dict):
        return [hit for key, item in value.items()
                for hit in text_values(item, f"{path}.{key}" if path else str(key))]
    if isinstance(value, list):
        return [hit for i, item in enumerate(value) for hit in text_values(item, f"{path}[{i}]")]
    return []


def scorecard_text(card: Dict[str, Any]) -> List[Tuple[str, str]]:
    """The strings in a self-healing scorecard beyond its own labels (schema, state-db word,
    breach codes, each sense's finding code and Apple push's state): a counts-only scorecard has none."""
    return [(path, text) for path, text in text_values(card)
            if path not in SELF_HEALING_LABELS and not path.startswith("breaches[")
            and not (path == APPLE_PUSH_PATH and text in APPLE_PUSH_WORDS)
            and not (path.startswith("senses.") and path.endswith(".code"))]


def scorecard_counts(card: Dict[str, Any]) -> Dict[str, Any]:
    """The self-healing scorecard's headline numbers (None where it has none)."""

    def at(*keys: str) -> Any:
        value: Any = card
        for key in keys:
            value = value.get(key) if isinstance(value, dict) else None
        return value

    return {
        "incomplete_turns": at("incomplete_turns", "count"),
        "turns_from_senses": at("incomplete_turns", "from_senses"),
        "stuck_turns": at("incomplete_turns", "stuck"),
        "abandoned_turns": at("incomplete_turns", "abandoned"),
        "unresolved_sends": at("unresolved_outbound_sends", "count"),
        "stuck_sends": at("unresolved_outbound_sends", "stuck"),
        "unconfirmed_sends": at("unresolved_outbound_sends", "unconfirmed"),
        "rejected_webhooks": at("rejected_webhooks"),
        "repeated_habit_failures": at("repeated_habit_failures", "count"),
        "longest_habit_failure_streak": at("repeated_habit_failures", "longest_streak"),
        "healthy": at("healthy"),
        "breaches": at("breaches"),
    }


def is_count(value: Any, expected: int) -> bool:
    """Whether a JSON value is the number `expected` (not null, and not a boolean)."""
    return type(value) is int and value == expected


def read_jsonl(path: Path) -> List[Any]:
    """Each non-blank line of a JSON Lines file, parsed, or kept as text when it is not JSON; []
    when there is no file."""
    try:
        lines = path.read_text(encoding="utf-8").splitlines()
    except OSError:
        return []
    out: List[Any] = []
    for line in lines:
        if line.strip():
            try:
                out.append(json.loads(line))
            except ValueError:
                out.append(line)
    return out


def markup_left(text: str) -> List[str]:
    """The `MARKDOWN_MARKERS` still in a text meant for a phone."""
    return [marker for marker in MARKDOWN_MARKERS if marker in text]


def reply_calls(calls: List[Dict[str, Any]]) -> List[Dict[str, Any]]:
    """The BlueBubbles calls that would show the friend something: a message sent, edited or
    reacted to, or the typing indicator."""
    return [c for c in calls if c["method"] in ("POST", "DELETE")
            and c["path"] != "/api/v1/message/query"
            and (c["path"].startswith("/api/v1/message/") or c["path"].endswith("/typing"))]


def chat_writes(calls: List[Dict[str, Any]]) -> List[Tuple[str, Any, Any, Any, Any]]:
    """Keep every write, including failed sends and edits that changed what was first visible."""
    writes = []
    for call in reply_calls(calls):
        if call["path"].endswith("/typing"):
            continue
        kind = call["path"].removeprefix("/api/v1/message/")
        body = call["body"] if isinstance(call["body"], dict) else {}
        writes.append((kind, body.get("chatGuid"), body.get("selectedMessageGuid"),
                       body.get("reaction" if kind == "react" else "message"), call["status"]))
    return writes


def only_direct_answers(calls: List[Dict[str, Any]], answers: List[str]) -> bool:
    """The bubble list combines chats. Verify the destination and outcome on the wire too."""
    return chat_writes(calls) == [("text", CHAT_GUID, None, text, 200) for text in answers]


def bundle_snapshot(root: Path) -> Dict[str, Tuple[str, int, Optional[str]]]:
    """Every path under `root`, relative to it, with its kind (`dir`, `file`, `link` or
    `other`), its permission bits and, for a file, the SHA-256 of its bytes: enough to tell
    whether a command wrote anything, and what."""
    out: Dict[str, Tuple[str, int, Optional[str]]] = {}
    for folder, dirs, files in os.walk(root):
        for name in dirs + files:
            path = Path(folder) / name
            info = os.lstat(path)
            digest = None
            if stat.S_ISLNK(info.st_mode):
                kind = "link"
            elif stat.S_ISDIR(info.st_mode):
                kind = "dir"
            elif stat.S_ISREG(info.st_mode):
                kind, digest = "file", sha256_file(path)
            else:
                kind = "other"
            out[path.relative_to(root).as_posix()] = (kind, stat.S_IMODE(info.st_mode), digest)
    return out


def snapshot_changes(before: Dict[str, Any], after: Dict[str, Any]) -> List[str]:
    """The paths added, removed or changed between two `bundle_snapshot`s, sorted."""
    return sorted(p for p in set(before) | set(after) if before.get(p) != after.get(p))


def same_repairs(got: Any, want: List[Dict[str, Any]]) -> bool:
    """Whether `got`, one of `doctor --fix`'s lists of repairs, holds exactly the repairs in
    `want`, in any order: one entry for each, with at least its fields and values."""
    if not isinstance(got, list) or len(got) != len(want):
        return False
    left = list(got)
    for repair in want:
        hit = next((g for g in left if isinstance(g, dict)
                    and all(g.get(k) == v for k, v in repair.items())), None)
        if hit is None:
            return False
        left.remove(hit)
    return True


def frontmatter_over(text: bytes, body: bytes) -> Optional[List[str]]:
    """The lines of a `---` frontmatter block, when `text` is exactly such a block followed by
    every byte of `body`; None otherwise."""
    if not text.endswith(body):
        return None
    lines = text[:len(text) - len(body)].decode("utf-8", errors="replace").split("\n")
    if len(lines) < 3 or lines[0] != "---" or lines[-2:] != ["---", ""]:
        return None
    return lines[1:-2]


def diagnostic_codes(data: Dict[str, Any]) -> List[str]:
    """The code of each diagnostic in `ouro-v2 doctor --json`'s `data`, in order."""
    return [str(d.get("code")) for d in data.get("diagnostics") or [] if isinstance(d, dict)]


def cli_data(out: Any) -> Dict[str, Any]:
    """The `data` of an `ouro-v2 ... --json` answer ({} when it has none)."""
    data = out.get("data") if isinstance(out, dict) else None
    return data if isinstance(data, dict) else {}


def dicts(value: Any) -> List[Dict[str, Any]]:
    """The objects in a JSON list ([] when it is not a list)."""
    return [item for item in value if isinstance(item, dict)] if isinstance(value, list) else []


def bundle_owner(bundle: Path) -> Optional[str]:
    """The id of the friend who owns the agent, as the sense host finds them: the one Family human
    whose record has an id on the machine's own account (provider `local`). None when no record,
    or more than one person, qualifies."""
    owners = set()
    for path in sorted((bundle / "friends").glob("*.json")):
        try:
            record = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            continue
        if not isinstance(record, dict):
            continue
        trust = record.get("trustLevel", record.get("trust"))
        local = any(e.get("provider") == "local" for e in dicts(record.get("externalIds")))
        if trust == "family" and record.get("kind") == "human" and local:
            owners.add(record.get("id"))
    return owners.pop() if len(owners) == 1 else None


def telemetry(path: Path, name: str) -> List[Dict[str, Any]]:
    """The `attrs` of each JSON telemetry line named `name` in a sense's log, in order."""
    return [event.get("attrs") if isinstance(event.get("attrs"), dict) else {}
            for event in read_jsonl(path) if isinstance(event, dict) and event.get("name") == name]


# --------------------------------------------------------------------------------------------
# Scenarios
# --------------------------------------------------------------------------------------------


def scenario_a(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("A", TITLES["A"])
    ask = "What is the plan for today?"
    chunks = [
        "Here is the plan for today (",
        "three items): finish the alpha report, ",
        "call the venue at noon, and book the train home.",
    ]
    full = "".join(chunks)
    with World("A", ctx, edit_fault="stall") as w:
        w.model.add_rule("plan", when_user_says(ask), Reply(chunks=chunks, chunk_delay_s=0.4))
        w.start()
        started = time.monotonic()
        w.deliver("li-a-1", ask)
        asked = wait_until(lambda: w.model.asked(ask), 30)
        # Long enough for a stalled edit to time out and for any fallback to land.
        complete = w.wait_reply("li-a-1", full, ctx.edit_stall_s + 12)
        seconds = round(time.monotonic() - started, 1) if complete else None
        time.sleep(GRACE_SECONDS)
        bubbles = [b for b in w.bb.agent_bubbles_after("li-a-1") if b.kind == "text"]
        texts = [b.text for b in bubbles]
        edits = w.bb.calls_where("POST", r"/api/v1/message/[^/]+/edit")
        streamed = any(b.temp_guid.startswith(STREAM_TEMP_PREFIX) for b in bubbles)
        cut = truncated_bubbles(texts, full)
        r.metrics.update({
            "streaming_edits": streamed,
            "edit_calls": len(edits),
            "edit_calls_failed": sum(1 for c in edits if c["status"] != 200),
            "text_sends": len(w.bb.calls_where("POST", r"/api/v1/message/text")),
            "model_runs": len(w.model.asked(ask)),
            "seconds_to_complete_reply": seconds,
            "recipient_sees": texts,
        })
        r.check("model_answered", asked, "the model was asked once the message arrived"
                if asked else "the model was never asked")
        r.check("one_message", len(texts) == 1, f"the recipient got {len(texts)} message(s)")
        r.check("complete_reply", any(norm(t) == norm(full) for t in texts),
                "the recipient sees the whole reply" if complete
                else f"the recipient never saw the whole reply; they see {texts!r}")
        r.check("never_cut_mid_sentence", not cut,
                "no message stopped mid-sentence" if not cut
                else f"left mid-sentence: {cut!r}")
        r.check("edits_only_while_streaming", streamed or not edits,
                f"{len(edits)} edit call(s) with streaming edits "
                f"{'on' if streamed else 'off'}")
    return r


def scenario_b(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("B", TITLES["B"])
    ask = "Can you confirm the dentist appointment for Thursday?"
    answer = "Confirmed: the dentist is on Thursday at 9:30, and it is on your calendar."
    follow = "And is the car service still on Friday?"
    follow_answer = "Yes, the car service is still on Friday at 8am."
    key = imessage_turn_key("li-b-1")
    with World("B", ctx) as w:
        w.model.add_rule("dentist", when_user_says(ask), Reply(text=answer))
        w.model.add_rule("car", when_user_says(follow), Reply(text=follow_answer))
        w.start()
        w.deliver("li-b-1", ask)
        first = w.wait_reply("li-b-1", answer, 30)
        # The receipt is journaled after the send returns, then the turn completes: restart only
        # once it has, so the restart tests recovery of a finished turn, not a race with it.
        settled = w.wait_turn_settled(key)
        before = len(w.bb.agent_bubbles_after("li-b-1"))
        w.restart()
        time.sleep(RESTART_WAIT_SECONDS)
        after = len(w.bb.agent_bubbles_after("li-b-1"))
        redelivered = w.redeliver("li-b-1")
        time.sleep(RESTART_WAIT_SECONDS)
        after_redelivery = len(w.bb.agent_bubbles_after("li-b-1"))
        runs = len(w.model.asked(ask))
        w.deliver("li-b-2", follow)
        alive = w.wait_reply("li-b-2", follow_answer, 30)
        turn = w.turn(key)
        sends = w.answer_sends(key)
        r.metrics.update({
            "replies_before_restart": before,
            "replies_after_restart": after,
            "replies_after_redelivery": after_redelivery,
            "redelivery_status": redelivered,
            "model_runs_for_message": runs,
            "turn": turn,
            "answer_sends": sends,
            "journal_mode": w.journal_mode(),
        })
        r.check("settled_before_restart", settled,
                "the turn was completed in the journal before the restart" if settled
                else f"the turn was still {w.turn_status(key)!r} {SETTLE_SECONDS:g}s after the "
                     "reply landed, so the restart could not be clean")
        r.check("replied_once", first and before == 1,
                f"{before} reply message(s) before the restart")
        r.check("still_one_after_restart", after == 1,
                f"{after} reply message(s) {RESTART_WAIT_SECONDS:g}s after restarting "
                "ouro-v2 and sense-imessage")
        r.check("redelivered_webhook_ignored", after_redelivery == 1,
                f"{after_redelivery} reply message(s) after BlueBubbles redelivered the webhook "
                f"(HTTP {redelivered})")
        r.check("model_asked_once", runs == 1,
                f"the model ran {runs} time(s) for the one message")
        r.check("journal_one_attempt_one_send",
                turn == {"status": "completed", "attempts": 1}
                and [(s["status"], s["attempts"]) for s in sends] == [("receipt", 1)],
                f"turn {turn}, answer sends "
                f"{[(s['key'], s['status'], s['attempts']) for s in sends]}")
        r.check("answers_after_restart", alive,
                "a new message after the restart was answered" if alive
                else "a new message after the restart went unanswered")
    return r


def scenario_c(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("C", TITLES["C"])
    m1, a1 = "Morning! Did the plumber confirm for Friday?", "Not yet. I will chase them this morning."
    m2, a2 = "Also ask whether they can come before ten.", "Will do: I will ask for a slot before ten."
    m3 = "What did I ask you to check with the plumber?"
    a3 = "You asked me to confirm Friday and to ask for a slot before ten."
    with World("C", ctx) as w:
        for ask, answer in ((m1, a1), (m2, a2), (m3, a3)):
            w.model.add_rule(ask, when_user_ends_with(ask), Reply(text=answer))
        w.start()
        w.deliver("li-c-1", m1)
        ok1 = w.wait_reply("li-c-1", a1)
        w.wait_chat_settled(imessage_turn_key("li-c-1"))
        w.deliver("li-c-2", m2, thread_originator="li-c-1")
        ok2 = w.wait_reply("li-c-2", a2)
        w.wait_chat_settled(imessage_turn_key("li-c-2"))
        w.deliver("li-c-3", m3)
        ok3 = w.wait_reply("li-c-3", a3)
        # The turn after an unconfirmed reply names the message it answered, so match the ending.
        asked2 = w.model.requests_where(when_user_ends_with(m2))
        asked3 = w.model.requests_where(when_user_ends_with(m3))
        history2 = asked2[-1].prior_texts() if asked2 else []
        continues = all(any(part in t for t in history2) for part in (m1, a1))
        sees = bool(asked3) and all(any(part in t for t in asked3[-1].prior_texts())
                                    for part in (m2, a2))
        inline_turn = asked2[-1].final_text() if asked2 else ""
        quotes = m1 in inline_turn
        sessions = w.session_files()
        r.metrics.update({"sessions": sessions, "model_runs_for_inline": len(asked2),
                          "model_runs_for_third": len(asked3)})
        r.check("every_message_answered", ok1 and ok2 and ok3,
                f"answered: first={ok1} inline={ok2} top-level={ok3}")
        r.check("inline_reply_continues_conversation", continues,
                "the inline reply's prompt holds the message it answers and the agent's reply"
                if continues else "the inline reply's prompt is missing the message it answers "
                                  "or the agent's reply to it")
        r.check("inline_reply_names_its_original", quotes,
                "the inline reply's turn quotes the message it answers" if quotes
                else "the inline reply never reached the model" if not asked2
                else f"the inline reply's turn opens with {inline_turn.splitlines()[0][:120]!r}, "
                     "without the message it answers")
        r.check("top_level_sees_inline_reply", sees,
                "the third message's prompt holds the inline reply and its answer" if sees
                else "the third message's prompt is missing the inline reply or its answer")
        r.check("no_forked_thread_session", len(sessions) == 1,
                "one conversation" if len(sessions) == 1
                else f"{len(sessions)} conversation sessions: {sessions}")
    return r


def scenario_d(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("D", TITLES["D"])
    png = synthetic_png()
    expected_url = "data:image/png;base64," + base64.b64encode(png).decode()
    text = "Here is the whiteboard from this morning."
    answer = "Got the whiteboard photo, thanks."
    with World("D", ctx) as w:
        w.model.add_rule("photo", when_user_says(text), Reply(text=answer))
        w.bb.serve_attachment("li-d-att-1", png, "image/png")
        # An iPhone sends video as QuickTime: it must arrive, never be refused for its type.
        w.bb.serve_attachment("li-d-att-2", MOV, "video/quicktime")
        w.start()
        w.deliver("li-d-1", text, attachments=[{
            "guid": "li-d-att-1", "mimeType": "image/png",
            "transferName": "whiteboard.png", "totalBytes": len(png)}, {
            "guid": "li-d-att-2", "mimeType": "video/quicktime",
            "transferName": "IMG_0524.mov", "totalBytes": len(MOV)}])
        replied = w.wait_reply("li-d-1", answer)
        asked = w.model.asked(text)
        request = asked[-1] if asked else None
        fetched = w.bb.calls_where("GET", r"/api/v1/attachment/li-d-att-1/download")
        staged = sorted(p.name for p in w.staging_dir.glob("*")
                        if p.is_file() and p.read_bytes() == png) if w.staging_dir.is_dir() else []
        notes = [line for t in (request.all_texts() if request else []) for line in t.splitlines()
                 if "[attachment" in line]
        rejected = [n for n in notes if any(mark in n for mark in REJECTION_NOTES)]
        saw_image = bool(request) and expected_url in request.image_urls()
        video_notes = [n for n in notes if '"IMG_0524.mov" video/quicktime' in n and n not in rejected]
        images = request.image_urls() if request else []
        texts = request.all_texts() if request else []
        # The host draws a contact sheet with ffmpeg; without it, the model is told why not.
        if shutil.which("ffmpeg") and shutil.which("ffprobe"):
            sheet = len(images) == 2 and any("a contact sheet of 9 frames" in t for t in texts)
        else:
            sheet = any("[video: no picture of it" in t for t in texts)
        r.metrics.update({
            "staged_files": staged,
            "attachment_notes": notes,
            "image_parts": len(request.image_urls()) if request else 0,
            "vision_header": (request.headers.get("copilot-vision-request") if request else None),
        })
        r.check("attachment_fetched", fetched, f"{len(fetched)} download call(s)")
        r.check("staged_under_sense_staging", staged,
                f"{len(staged)} staged copy(ies) under state/senses/imessage-staging")
        r.check("model_received_image", saw_image,
                "the prompt carries the photo as an image" if saw_image
                else "the prompt has no image of the photo")
        r.check("video_arrived", bool(video_notes),
                f"the model was told {video_notes!r}" if video_notes
                else "the prompt says nothing of the video")
        r.check("video_shown", sheet,
                f"{len(images)} image(s) in the prompt, the video's among them" if sheet
                else f"no contact sheet of the video ({len(images)} image(s))")
        r.check("no_rejection_note", request is not None and not rejected,
                "no rejection note" if request is not None and not rejected
                else (f"the model was told {rejected!r}" if rejected else "the model was never asked"))
        r.check("reply_delivered", replied, "the reply reached the recipient" if replied
                else "no reply reached the recipient")
    return r


def scenario_e(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("E", TITLES["E"])
    # The owner asks at the CLI. What `send_message` has for the friend goes in their chat, whose
    # own turn says it.
    owner_ask = "Please text Alex that the car service is booked for 8am tomorrow."
    tool_text = "Hi Alex, the car service is booked for 8am tomorrow."
    tool_said = "Alex, your car is booked in for a service at 8am tomorrow."
    owner_done = "Done: Alex will hear about the car service."
    # Then a reminder goes out through the control API, as a scheduler or another agent sends it.
    proactive = "Reminder: the car service is booked for 8am tomorrow."
    said = "Don't forget, the garage has your car at 8am tomorrow."
    follow = "Thanks. Can you move it to 9?"
    answer = "I will ask the garage to move it to 9am."
    with World("E", ctx) as w:
        w.model.add_rule("text-alex", when_user_ends_with(owner_ask), Reply(
            tool_name="send_message",
            tool_args={"sense": "imessage", "conversation_id": CHAT_GUID, "text": tool_text}))
        w.model.add_rule("texted", when_tool_returns('"handed"'), Reply(text=owner_done))
        w.model.add_rule("tell", when_user_ends_with(tool_text), Reply(text=tool_said))
        w.model.add_rule("remind", when_user_ends_with(proactive), Reply(text=said))
        w.model.add_rule("move", when_user_says(follow), Reply(text=answer))
        w.start()
        owner_status, _ = w.control("POST", "/v1/conversations/cli/messages", {
            "message": owner_ask, "trust": "family"}, timeout=60)
        tool_landed = wait_until(lambda: w.bb.agent_bubbles_with(tool_said), 10)
        results = w.model.requests_where(when_tool_returns('"handed"'))
        receipt = _tool_result(results[-1].final_text()) if results else {}
        status, _ = w.control("POST", "/v1/senses/imessage/send", {
            "conversation_id": CHAT_GUID, "text": proactive,
            "idempotency_key": "li-e-proactive-1"})
        landed = wait_until(lambda: w.bb.agent_bubbles_with(said), 10)
        tool_copies = len(w.bb.agent_bubbles_with(tool_said))
        copies = len(w.bb.agent_bubbles_with(said))
        as_written = len(w.bb.agent_bubbles_with(tool_text) + w.bb.agent_bubbles_with(proactive))
        w.deliver("li-e-1", follow)
        replied = w.wait_reply("li-e-1", answer)
        asked = w.model.asked(follow)
        prompt = asked[-1].all_texts() if asked else []
        seen = {text: sum(t.count(text) for t in prompt) for text in (tool_said, said)}
        r.metrics.update({
            "owner_turn_status": owner_status,
            "send_message_receipt": {k: receipt.get(k) for k in ("handed", "delivered", "error")
                                     if k in receipt},
            "send_message_copies": tool_copies,
            "send_status": status,
            "proactive_copies": copies,
            "sent_as_written": as_written,
            "times_in_followup_prompt": seen,
        })
        r.check("send_message_delivered", owner_status == 200 and tool_landed and tool_copies == 1,
                f"the owner's turn answered {owner_status}; the friend got {tool_copies} copy(ies) "
                "of what the chat's turn said of it")
        handed = receipt.get("handed") is True and "message_id" not in receipt
        r.check("send_message_handed", handed and as_written == 0,
                f"send_message returned {json.dumps(receipt)[:400]}; {as_written} message(s) went "
                "out as the other session wrote them")
        r.check("proactive_delivered", status == 200 and landed and copies == 1,
                f"control API answered {status}; the recipient got {copies} copy(ies)")
        r.check("followup_answered", replied, "the follow-up was answered" if replied
                else "the follow-up went unanswered")
        r.check("model_sees_send_message_text", seen[tool_said] == 1,
                f"the follow-up's prompt holds what was said of it {seen[tool_said]} "
                "time(s)")
        r.check("model_sees_proactive_text", seen[said] == 1,
                f"the follow-up's prompt holds what was said of the reminder {seen[said]} time(s)")
    return r


def _script_habit(w: World, hold: Optional[threading.Event] = None) -> None:
    """The habit asks for the shell command, then reports what it printed."""
    done = f"Habit check complete: the command printed {HABIT_TOKEN}."
    w.model.add_rule("habit", when_user_says(HABIT_PROMPT),
                     Reply(tool_name="shell", tool_args={"command": HABIT_COMMAND}, hold=hold))
    w.model.add_rule("habit-done", when_tool_returns(HABIT_TOKEN), Reply(text=done))
    w.model.add_rule("habit-failed", when_tool_returned(),
                     Reply(text="Habit check failed: the command did not print the token."))


def _check_habit_run(r: ScenarioResult, w: World) -> None:
    """Waits for the habit's receipt, then checks that it ran, ran cleanly and says so."""
    wait_until(lambda: w.habit_receipts(HABIT_ID), 60, 0.25)
    receipts = w.habit_receipts(HABIT_ID)
    prompts = w.model.asked(HABIT_PROMPT)
    results = w.model.requests_where(when_tool_returned())
    tool = _tool_result(results[-1].final_text()) if results else {}
    clean = tool.get("exit_code") == 0 and HABIT_TOKEN in str(tool.get("stdout", ""))
    receipt = receipts[-1] if receipts else {}
    outcome = receipt.get("outcome")
    r.metrics.update({
        "receipt_outcome": outcome,
        "receipt_steps": receipt.get("steps"),
        "receipt_summary": receipt.get("summary"),
        "sandbox": tool.get("sandbox"),
        "tool_result": {k: tool.get(k) for k in ("exit_code", "stdout", "stderr", "error")
                        if k in tool},
    })
    # The turn's evidence, trust included, leads its own user message in a <turn_context> block.
    trust = sorted({line.strip() for p in prompts[:1] for t in p.all_texts()
                    for line in t.splitlines() if line.strip().lower().startswith("trust:")})
    r.metrics["habit_trust"] = trust
    r.check("habit_triggered", prompts, f"the habit prompt reached the model "
            f"{len(prompts)} time(s)")
    r.check("ran_with_family_trust", trust == ["trust: Family (source unknown)"],
            f"the habit's turn was told {trust or 'no trust level'}")
    r.check("shell_ran_cleanly", clean,
            f"exit code {tool.get('exit_code')!r}, stdout {str(tool.get('stdout', ''))[:80]!r}"
            if tool else "no shell result came back")
    if not receipts:
        r.check("receipt_recorded", False, "no habit receipt in ouro.db")
    else:
        r.check("receipt_recorded", outcome == "completed",
                f"receipt outcome {outcome!r} after {receipt.get('steps')} step(s)"
                + ("" if outcome == "completed" else f": {receipt.get('summary')}"))


def scenario_f(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("F", TITLES["F"])
    with World("F", ctx, habits={f"{HABIT_ID}.md": HABIT_FILE}) as w:
        _script_habit(w)
        # A habit is the daemon's alone: no sense runs, so nothing else touches the turn.
        w.start_daemon()
        _check_habit_run(r, w)
    return r


def scenario_g(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("G", TITLES["G"])
    held = threading.Event()
    with World("G", ctx, habits={f"{HABIT_ID}.md": HABIT_FILE}) as w:
        _script_habit(w, hold=held)
        try:
            w.start_daemon()
            # The habit is due at startup; its first model call is held, so its turn is running.
            asked = wait_until(lambda: w.model.asked(HABIT_PROMPT), 30)
            before = w.habit_turn_status(HABIT_ID)
            w.start_sense()
            wait_until(lambda: w.habit_turn_status(HABIT_ID) != "running", RECONCILE_SECONDS)
            after = w.habit_turn_status(HABIT_ID)
            prompts = w.model.asked(HABIT_PROMPT)
            still_held = len(prompts) == 1 and not prompts[0].answered
        finally:
            held.set()
        r.metrics.update({"turn_before_connect": before, "turn_after_connect": after})
        # Without these the scenario would pass without having tested anything.
        r.check("sense_connected_mid_habit", asked and before == "running" and still_held,
                "sense-imessage connected while the habit's turn was running, its model call held"
                if asked and before == "running" and still_held
                else f"the habit's turn was {before!r} when sense-imessage connected "
                     f"(model asked: {asked}, still held: {still_held})")
        r.check("turn_kept_running", after == "running",
                f"the habit's turn was {after!r} {RECONCILE_SECONDS:g}s after the sense connected")
        _check_habit_run(r, w)
        end = w.habit_turn_status(HABIT_ID)
        r.metrics["turn_at_end"] = end
        r.check("turn_closed", end == "completed",
                f"the habit's turn ended {end!r}; it was {before!r} "
                f"before the sense connected and {after!r} after")
    return r


def scenario_h(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("H", TITLES["H"])
    ask = "Can you check whether the venue still has the 6pm table for Saturday?"
    answer = "The venue still has the 6pm table for Saturday, and I asked them to hold it."
    key = imessage_turn_key("li-h-1")
    model_hold, send_hold = threading.Event(), threading.Event()
    word_hold = threading.Event()
    with World("H", ctx, extra_senses=(SECOND_SENSE,)) as w:
        # Still unwritten when the answer begins, so the friend gets the answer alone.
        w.model.add_rule("word", when_asked_for_a_word, Reply(text="MORE: Looking.", hold=word_hold))
        w.model.add_rule("venue", when_user_says(ask), Reply(text=answer, hold=model_hold))
        try:
            w.start()
            w.bb.hold_sends = send_hold
            w.deliver("li-h-1", ask)
            # 1. Mid-turn, the model call held: the second sense connects, reconciles, drops.
            asked = wait_until(lambda: w.model.asked(ask), 30)
            at_connect = w.turn_status(key)
            w.start_second_sense()
            time.sleep(RECONCILE_SECONDS)
            after_connect = w.turn_status(key)
            requests = w.model.asked(ask)
            model_held = len(requests) == 1 and not requests[0].answered
            w.stop_second_sense()
            model_hold.set()
            # 2. Mid-send, the answer in flight to BlueBubbles: the second sense reconnects.
            sending = wait_until(lambda: w.bb.text_sends_of(answer), 30)
            at_reconnect = [(s["status"], s["attempts"]) for s in w.answer_sends(key)]
            w.start_second_sense()
            time.sleep(RECONCILE_SECONDS)
            after_reconnect = [(s["status"], s["attempts"]) for s in w.answer_sends(key)]
            in_flight = [c["outcome"] for c in w.bb.text_sends_of(answer)]
        finally:
            word_hold.set()
            model_hold.set()
            send_hold.set()
        replied = w.wait_reply("li-h-1", answer, 30)
        settled = w.wait_turn_settled(key)
        time.sleep(GRACE_SECONDS)
        bubbles = w.bb.agent_bubbles_after("li-h-1")
        text_sends = w.bb.calls_where("POST", r"/api/v1/message/text")
        runs = len(w.model.asked(ask))
        turn = w.turn(key)
        sends = [(s["status"], s["attempts"]) for s in w.answer_sends(key)]
        imessage_up = w.sense is not None and w.sense.poll() is None \
            and w.sense_connected("imessage") is True
        r.metrics.update({
            "turn_at_connect": at_connect,
            "turn_after_connect": after_connect,
            "answer_send_at_reconnect": at_reconnect,
            "answer_send_after_reconnect": after_reconnect,
            "bluebubbles_send_at_reconnect": in_flight,
            "turn": turn,
            "answer_sends": sends,
            "text_sends": len(text_sends),
            "model_runs": runs,
            "recipient_sees": [b.text for b in bubbles],
        })
        # Without the first two the scenario would pass without having tested anything.
        r.check("connected_mid_model_call", asked and at_connect == "running" and model_held,
                "sense-ahp connected while the turn was running, its model call held"
                if asked and at_connect == "running" and model_held
                else f"the turn was {at_connect!r} when sense-ahp connected "
                     f"(model asked: {asked}, still held: {model_held})")
        mid_send = sending and at_reconnect == [("attempted", 1)] and in_flight == ["holding"]
        r.check("reconnected_mid_send", mid_send,
                "sense-ahp reconnected while the answer was in flight to BlueBubbles" if mid_send
                else f"when sense-ahp reconnected the answer's journal said {at_reconnect} "
                     f"(status, attempts) and BlueBubbles said {in_flight}")
        r.check("turn_kept_running", after_connect == "running",
                f"the turn was {after_connect!r} {RECONCILE_SECONDS:g}s after sense-ahp connected")
        r.check("send_kept_in_flight", after_reconnect == [("attempted", 1)],
                f"the answer's send was {after_reconnect} (status, attempts) "
                f"{RECONCILE_SECONDS:g}s after sense-ahp reconnected")
        r.check("one_whole_reply", replied and len(bubbles) == 1,
                f"the friend got {len(bubbles)} message(s)" + ("" if replied
                                                                else ", never the whole reply"))
        r.check("no_duplicate_sends", len(text_sends) == 1,
                f"{len(text_sends)} text send(s) reached BlueBubbles")
        r.check("model_ran_once", runs == 1, f"the model ran {runs} time(s) for the message")
        r.check("turn_completed_once",
                settled and turn == {"status": "completed", "attempts": 1}
                and sends == [("receipt", 1)],
                f"turn {turn}, answer sends {sends} (status, attempts)")
        r.check("imessage_stayed_connected", imessage_up,
                "sense-imessage stayed up and connected" if imessage_up
                else "sense-imessage is no longer connected")
    return r


def scenario_i(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("I", TITLES["I"])
    # The owner asks at the CLI. `send_message` puts the screenshot in the friend's chat, whose own
    # turn sends it by the id it reads there.
    owner_ask = "Please send Alex a screenshot of tomorrow's train times."
    brought = "Tomorrow's train times, which Alex wanted."
    caption = "Here are tomorrow's train times."
    owner_done = "Done: I sent Alex the screenshot of the train times."
    png = synthetic_png(9, 16, (30, 90, 200))  # a phone screenshot's shape, in miniature
    expected = {"name": SCREENSHOT_NAME, "mime": "image/png", "bytes": len(png),
                "sha256": hashlib.sha256(png).hexdigest()}
    with World("I", ctx) as w:
        shot = w.bundle / "screenshots" / SCREENSHOT_NAME
        w._run.mkdir(shot.parent)
        shot.write_bytes(png)
        w.model.add_rule("screenshot", when_user_ends_with(owner_ask), Reply(
            tool_name="send_message",
            tool_args={"sense": "imessage", "conversation_id": CHAT_GUID, "text": brought,
                       "attachments": [{"path": str(shot)}]}))
        by_id: Dict[str, Any] = {}

        def reads_it(q: ModelRequest) -> bool:
            found = re.search(r"attachment:[\w-]+:[\w-]+", q.final_text())
            if q.final_role() != "user" or brought not in q.final_text() or not found:
                return False
            by_id["id"] = found.group()
            return True

        w.model.add_rule("show", reads_it, Reply(tool_name="send_message", tool_args={
            "sense": "imessage", "conversation_id": CHAT_GUID, "text": caption,
            "attachments": [by_id]}))
        w.model.add_rule("sent", when_tool_returns('"handed"'), Reply(text=owner_done))
        w.model.add_rule("shown", when_tool_returns('"delivered"'), Reply(
            tool_name="rest", tool_args={"reason": "The screenshot is sent."}))
        w.start()
        owner_status, _ = w.control("POST", "/v1/conversations/cli/messages", {
            "message": owner_ask, "trust": "family"}, timeout=60)
        landed = wait_until(lambda: w.bb.agent_bubbles_with(caption), 10)
        time.sleep(GRACE_SECONDS)
        uploads = w.bb.calls_where("POST", r"/api/v1/message/attachment")
        upload = uploads[0] if len(uploads) == 1 else {}
        form = upload.get("body") if isinstance(upload.get("body"), dict) else {}
        fields, files = form.get("fields") or {}, form.get("files") or []
        part = files[0] if len(files) == 1 else {}
        with w.bb.lock:
            received = w.bb.uploads.get(upload.get("seq", 0))
        agent = [b for b in w.bb.snapshot()["bubbles"] if b["sender"] == "agent"]
        sees = [(b["kind"], b["text"]) for b in agent]
        guids = [b["guid"] for b in agent]
        results = w.model.requests_where(when_tool_returns('"delivered"'))
        receipt = _tool_result(results[-1].final_text()) if results else {}
        attached = receipt.get("attachments")
        r.metrics.update({
            "owner_turn_status": owner_status,
            "uploads": len(uploads),
            "upload": {"status": upload.get("status"), "fields": fields,
                       "files": [{k: f.get(k) for k in ("field", "filename", "content_type",
                                                        "bytes", "sha256")} for f in files]},
            "recipient_sees": sees,
            "receipt": {k: receipt.get(k) for k in ("delivered", "sense", "session_record",
                                                    "attachments", "error") if k in receipt},
        })
        r.check("screenshot_uploaded_once",
                owner_status == 200 and len(uploads) == 1 and upload.get("authorized")
                and upload.get("status") == 200 and len(files) == 1,
                f"the owner's turn answered {owner_status}; {len(uploads)} attachment upload(s) "
                f"reached BlueBubbles" + (f", answered {upload.get('status')} with "
                                          f"{len(files)} file part(s)" if upload else ""))
        exact = received == png and part.get("content_type") == "image/png" \
            and part.get("filename") == SCREENSHOT_NAME and fields.get("name") == SCREENSHOT_NAME \
            and fields.get("chatGuid") == CHAT_GUID
        r.check("exact_png_bytes", exact,
                f"BlueBubbles got the screenshot byte for byte ({byte_summary(received)}) as "
                f"{SCREENSHOT_NAME}, image/png, for the friend's chat" if exact
                else f"BlueBubbles got {byte_summary(received)} named "
                     f"{part.get('filename')!r} ({part.get('content_type')!r}) for chat "
                     f"{fields.get('chatGuid')!r}; the screenshot is {byte_summary(png)}")
        want = [("attachment", f"[attachment {SCREENSHOT_NAME}]"), ("text", caption)]
        r.check("screenshot_then_caption", landed and sees == want,
                "the friend sees the screenshot, then its caption" if landed and sees == want
                else f"the friend sees {sees!r}")
        named = isinstance(attached, list) and len(attached) == 1 and isinstance(attached[0], dict) \
            and all(attached[0].get(k) == v for k, v in expected.items())
        valid = receipt.get("delivered") is True and receipt.get("sense") == "imessage" \
            and receipt.get("conversation_id") == CHAT_GUID and receipt.get("message_id") in guids \
            and "session_record" not in receipt and named
        r.check("receipt_names_the_screenshot", valid,
                "send_message's receipt says delivered and recorded, names the friend's message, "
                "and lists the screenshot's name, type, size and digest" if valid
                else f"send_message returned {json.dumps(receipt)[:400]}")
    return r


def _train_world(label: str, ctx: Context) -> World:
    # Carry the run settings, not a shared Desk preload. J and L supply their own pinned copy.
    return World(label, replace(ctx, desk=None))


def _with_train_skills(w: World) -> None:
    """Desk and a named plugin, synthetic copies at the pin this build reads, never a live fetch."""
    pin = json.loads((ENGINE_DIR / "crates/ouro-daemon/desk.lock.json").read_text())
    release = w.home / ".cache/ouroboros/desk-v2" / pin["commit"]
    for plugin, name, description in (
            ("desk", "add-workspace-mcp", "Add an MCP server to a workspace."),
            ("rail", "train-times", "Look up a train's platform and departure.")):
        folder = release / plugin / "skills" / name
        folder.mkdir(parents=True)
        (folder / "SKILL.md").write_text(
            f"---\nname: {name}\ndescription: {description}\n---\n{description}\n", encoding="utf-8")
    desk = release / "desk"
    (desk / ".ouro-desk.json").write_text(json.dumps({"tree": pin["tree"]}))
    (desk / "mcp").mkdir()
    for server in ("bootstrap.cjs", "web.cjs"):
        (desk / "mcp" / server).write_text("""\
require("readline").createInterface({input: process.stdin}).on("line", line => {
  const {id, method, params} = JSON.parse(line);
  if (id === undefined) return;
  const result = method === "initialize"
    ? {protocolVersion: params.protocolVersion, capabilities: {tools: {}},
       serverInfo: {name: "desk", version: "1"}}
    : {tools: []};
  console.log(JSON.stringify({jsonrpc: "2.0", id, result}));
});
""", encoding="utf-8")
    w.set_agent_setting("plugins", ["rail"])


def _check_first_request_skills(r: ScenarioResult, requests: List[ModelRequest]) -> None:
    # Equal prompts aren't enough: both could be missing the very skill the friend needs.
    system = requests[0].system_text() if requests else ""
    expected = ("add-workspace-mcp", "skill-management", "train-times")
    missing = [name for name in expected if f"\n- {name}: " not in system]
    r.check("first_request_has_skills", not missing,
            "the first request lists Desk, built-in and rail skills" if not missing
            else f"the first request lacked: {', '.join(missing)}")


def scenario_j(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("J", TITLES["J"])
    m1, a1 = "Which platform does the 8:15 train leave from?", "The 8:15 leaves from platform 4."
    m2, a2 = "Is it running on time today?", "Yes, the 8:15 is running on time today."
    with _train_world("J", ctx) as w:
        _with_train_skills(w)
        w.model.add_rule("platform", when_user_ends_with(m1), Reply(text=a1))
        w.model.add_rule("on-time", when_user_ends_with(m2), Reply(text=a2))
        w.start()
        w.deliver("li-j-1", m1)
        ok1 = w.wait_reply("li-j-1", a1)
        _check_first_request_skills(r, w.model.requests_where(when_user_ends_with(m1)))
        w.wait_chat_settled(imessage_turn_key("li-j-1"))
        w.deliver("li-j-2", m2)
        ok2 = w.wait_reply("li-j-2", a2)
        asked1 = w.model.requests_where(when_user_ends_with(m1))
        asked2 = w.model.requests_where(when_user_ends_with(m2))
        first = asked1[0] if asked1 else ModelRequest(0, "", {}, {})
        second = asked2[-1] if asked2 else ModelRequest(0, "", {}, {})
        system1, system2 = first.sent_system(), second.sent_system()
        # What the system prompt says (the bytes above are JSON, with every quote escaped).
        says = second.system_text()
        tools1, tools2 = first.sent().get("tools", ""), second.sent().get("tools", "")
        sent1, sent2 = first.sent_messages(), second.sent_messages()
        context1 = turn_context_block(first.final_text())
        context2 = turn_context_block(second.final_text())
        times = [evidence_line(context1, "time_utc"), evidence_line(context2, "time_utc")]
        resent = bool(sent1) and sent2[:len(sent1)] == sent1
        reply = json.loads(sent2[len(sent1)]) if resent and len(sent2) > len(sent1) + 1 else {}
        reply = reply if isinstance(reply, dict) else {}
        reused = [tools2] + sent1 if resent and tools1 == tools2 else []
        r.metrics.update({
            "system_prompt": byte_summary(system2),
            "tools": byte_summary(tools2),
            "turn_2_prompt_bytes": sum(len(p.encode()) for p in [tools2] + sent2),
            "turn_2_bytes_unchanged_from_turn_1": sum(len(p.encode()) for p in reused),
            "time_utc": times,
            "messages_sent": [len(sent1), len(sent2)],
        })
        r.check("both_turns_answered", ok1 and ok2 and len(asked1) == 1 and len(asked2) == 1,
                f"answered: first={ok1} second={ok2}; the model ran {len(asked1)} and "
                f"{len(asked2)} time(s)")
        # Without this the next check would pass without having tested anything.
        moved = bool(context1 and context2) and context1 != context2
        r.check("turn_context_moved", moved,
                f"each turn's evidence differs (time_utc {times[0]} then {times[1]})" if moved
                else f"the turns' evidence did not differ: {context1!r} then {context2!r}")
        same_system = bool(system1) and system1 == system2
        r.check("system_byte_identical", same_system,
                f"turn 2's system prompt is turn 1's, byte for byte ({byte_summary(system2)})"
                if same_system else "no system prompt was sent" if not system1
                else f"the system prompt changed at {first_difference(system1, system2)}")
        same_tools = bool(tools1) and tools1 == tools2
        r.check("tools_byte_identical", same_tools,
                f"turn 2's tools are turn 1's, byte for byte ({byte_summary(tools2)})"
                if same_tools else "no tools were sent" if not tools1
                else f"the tools changed at {first_difference(tools1, tools2)}")
        follows = resent and reply.get("role") == "assistant" and message_text(reply) == a1
        r.check("earlier_turn_resent_byte_identical", follows,
                f"turn 2's prompt opens with turn 1's {len(sent1)} message(s), byte for byte, "
                "then the agent's reply" if follows
                else f"turn 2's prompt does not open with turn 1's {len(sent1)} message(s) "
                     "byte for byte" if not resent
                else f"after turn 1's messages, turn 2's prompt has {len(sent2) - len(sent1)} "
                     f"message(s), the first {message_text(reply)[:80]!r}")
        rides = second.final_role() == "user" and second.final_text().endswith(m2) \
            and bool(times[1]) and bool(evidence_line(context2, "sender")) \
            and evidence_line(context2, "sense") == "imessage" \
            and evidence_line(context2, "trust") == "Family (known sender)" \
            and bool(says) and TURN_CONTEXT_OPEN not in says and "time_utc:" not in says
        r.check("context_rides_on_current_turn", rides,
                "the turn's time, sense, sender and trust lead the friend's new message, and none "
                "of it is in the system prompt" if rides
                else f"turn 2's message opens {second.final_text()[:160]!r}; its system prompt "
                     f"{'holds' if 'time_utc:' in says else 'does not hold'} a time_utc line")
    return r


def _doctor(w: World) -> Dict[str, Any]:
    """Runs `ouro-v2 doctor --json` as the owner would, while the world runs: its exit code, its
    output, its `data` and its self-healing scorecard ({} when either is missing)."""
    began = time.monotonic()
    code, out, text = w.run_cli("doctor", "--json")
    data = out.get("data") if isinstance(out, dict) else None
    data = data if isinstance(data, dict) else {}
    card = data.get("self_healing")
    return {"exit": code, "text": text, "data": data, "card": card if isinstance(card, dict) else {},
            "seconds": round(time.monotonic() - began, 2)}


def one_machine(run: Dict[str, Any]) -> bool:
    """Whether a `doctor --json` run found nothing wrong but what every agent on one machine has:
    it exits with findings, and its one red line is its copies, `sync` being off. Only scenario V
    runs a second copy."""
    red = [line for line in dicts(run["data"].get("lines")) if line.get("ok") is False]
    return run["exit"] == DOCTOR_FINDINGS_EXIT and len(red) == 1 \
        and red[0].get("area") == "copies" and str(red[0].get("says", "")).startswith("`sync` is off")


def red_lines(run: Dict[str, Any]) -> List[str]:
    """A `doctor --json` run's red lines: each one's area and what it says."""
    return [f"{line.get('area')}: {line.get('says')}" for line in dicts(run["data"].get("lines"))
            if line.get("ok") is False]


def _doctor_fix(w: World, *flags: str) -> Dict[str, Any]:
    """Runs `ouro-v2 doctor --fix [flags] --json` as the owner would: its exit code, its output,
    its whole answer, its `data` and its `data.fix` ({} when any is missing)."""
    code, out, text = w.run_cli("doctor", "--fix", *flags, "--json")
    out = out if isinstance(out, dict) else {}
    data = out.get("data") if isinstance(out.get("data"), dict) else {}
    fix = data.get("fix")
    return {"exit": code, "text": text, "out": out, "data": data,
            "fix": fix if isinstance(fix, dict) else {}}


def _check_database_lock(r: ScenarioResult, runs: Dict[str, Dict[str, Any]], pid: Optional[int]) -> None:
    missed = []
    for name, run in runs.items():
        database = run["data"].get("database")
        if pid is None or not isinstance(database, dict) or not is_count(database.get("pid"), pid) \
                or database.get("locked") is not True:
            missed.append(name)
    r.check("daemon_holds_database_lock", not missed,
            f"doctor saw the daemon's database lock on all {len(runs)} runs" if not missed
            else f"doctor did not confirm the daemon's database lock at {', '.join(missed)}")


def scenario_k(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("K", TITLES["K"])
    ask = "Can you check whether the 8:15 train is delayed tomorrow?"
    answer = "The 8:15 train is on time tomorrow, and I will tell you if that changes."
    key = imessage_turn_key("li-k-1")
    stale = f"stale-{os.urandom(6).hex()}"
    model_hold, send_hold = threading.Event(), threading.Event()
    word_hold = threading.Event()
    runs: Dict[str, Dict[str, Any]] = {}
    with World("K", ctx, habits={f"{HABIT_ID}.md": HABIT_FILE}) as w:
        _script_habit(w)
        # Still unwritten when the answer begins, so the friend gets the answer alone.
        w.model.add_rule("word", when_asked_for_a_word, Reply(text="MORE: Looking.", hold=word_hold))
        w.model.add_rule("train", when_user_says(ask), Reply(text=answer, hold=model_hold))
        try:
            w.start()
            # 1. The habit, due at startup, runs to the end: the habit counter has a run to judge.
            wait_until(lambda: w.habit_receipts(HABIT_ID), 60, 0.25)
            habit_settled = wait_until(lambda: w.habit_turn_status(HABIT_ID) == "completed",
                                       SETTLE_SECONDS)
            # 2. A webhook signed with an old secret: the sense refuses it, the doctor counts it.
            refused = w.post_webhook({"type": "new-message", "data": {"guid": "li-k-0"}}, stale)
            runs["stale_webhook"] = _doctor(w)
            # Restarting sense-imessage, as after fixing BlueBubbles' secret, clears its count.
            w.stop_sense()
            w.start_sense()
            w.bb.hold_sends = send_hold
            w.deliver("li-k-1", ask)
            # 3. Mid-turn, the model call held: the doctor counts the turn, and flags nothing.
            asked = wait_until(lambda: w.model.asked(ask), 30)
            runs["mid_turn"] = _doctor(w)
            requests = w.model.asked(ask)
            model_held = len(requests) == 1 and not requests[0].answered
            model_hold.set()
            # 4. Mid-send, the answer in flight to BlueBubbles: the doctor counts the send.
            sending = wait_until(lambda: w.bb.text_sends_of(answer), 30)
            runs["mid_send"] = _doctor(w)
            in_flight = [c["outcome"] for c in w.bb.text_sends_of(answer)]
        finally:
            word_hold.set()
            model_hold.set()
            send_hold.set()
        # 5. The reply lands and the turn settles: the doctor finds nothing left to repair.
        replied = w.wait_reply("li-k-1", answer, 30)
        settled = w.wait_turn_settled(key)
        time.sleep(GRACE_SECONDS)
        runs["end"] = _doctor(w)
        bubbles = w.bb.agent_bubbles_after("li-k-1")
        receipts = w.habit_receipts(HABIT_ID)
        habit = receipts[-1].get("outcome") if receipts else None
        counts = {name: scorecard_counts(run["card"]) for name, run in runs.items()}
        end, card = counts["end"], runs["end"]["card"]
        imessage = card.get("imessage_probe") or {}
        secrets = (w.webhook_secret, stale, w.password_file.read_text().strip())
        words = [s for s in (ask, answer, FRIEND_HANDLE) + secrets
                 if any(s in run["text"] for run in runs.values())]
        prose = [(name, hit) for name, run in runs.items() for hit in scorecard_text(run["card"])]
        r.metrics.update({
            "doctor": counts,
            "doctor_exit": {name: run["exit"] for name, run in runs.items()},
            "doctor_seconds": {name: run["seconds"] for name, run in runs.items()},
            "stale_webhook_status": refused,
            "bluebubbles_send_while_counted": in_flight,
            "habit_outcome": habit,
            "turn": w.turn(key),
            "answer_sends": [(s["status"], s["attempts"]) for s in w.answer_sends(key)],
        })
        if sys.platform == "linux":
            _check_database_lock(r, runs, w.daemon.pid if w.daemon else None)
        stale_counts = counts["stale_webhook"]
        counted = refused == 401 and is_count(stale_counts["rejected_webhooks"], 1) \
            and stale_counts["healthy"] is False
        r.check("counted_rejected_webhook", counted,
                "the sense refused the webhook signed with an old secret, and the doctor counted "
                "it and reported the world unhealthy" if counted
                else f"the sense answered HTTP {refused}; the doctor then counted "
                     f"{stale_counts['rejected_webhooks']!r} rejected webhook(s), healthy "
                     f"{stale_counts['healthy']!r}")
        # Without the next two the zeros at the end would pass without having tested anything.
        mid = counts["mid_turn"]
        turn_counted = asked and model_held and is_count(mid["incomplete_turns"], 1) \
            and is_count(mid["turns_from_senses"], 1) and is_count(mid["stuck_turns"], 0) \
            and mid["breaches"] == []
        r.check("counted_turn_mid_flight", turn_counted,
                "with the model call held, the doctor counted 1 incomplete turn from a sense, "
                "none stuck, and flagged nothing" if turn_counted
                else f"with the model call held (asked: {asked}, still held: {model_held}) the "
                     f"doctor counted {mid['incomplete_turns']!r} incomplete turn(s), "
                     f"{mid['turns_from_senses']!r} from senses, {mid['stuck_turns']!r} stuck, "
                     f"breaches {mid['breaches']!r}")
        mid = counts["mid_send"]
        send_counted = sending and in_flight == ["holding"] \
            and is_count(mid["unresolved_sends"], 1) and is_count(mid["stuck_sends"], 0) \
            and mid["breaches"] == []
        r.check("counted_send_mid_flight", send_counted,
                "with the answer in flight to BlueBubbles, the doctor counted 1 send without a "
                "receipt, none stuck, and flagged nothing" if send_counted
                else f"with the answer's send {in_flight} at BlueBubbles, the doctor counted "
                     f"{mid['unresolved_sends']!r} unresolved send(s), {mid['stuck_sends']!r} "
                     f"stuck, breaches {mid['breaches']!r}")
        schemas = {name: run["card"].get("schema") for name, run in runs.items()}
        counts_only = all(s == SELF_HEALING_SCHEMA for s in schemas.values()) and not prose \
            and not words
        r.check("scorecard_is_counts_only", counts_only,
                f"each of the {len(runs)} doctor runs had a {SELF_HEALING_SCHEMA} scorecard of "
                "counts, and none showed the conversation's words or the world's secrets"
                if counts_only
                else f"scorecard schemas {schemas}; text in the scorecard {prose[:4]}; the doctor "
                     f"showed {len(words)} of the conversation's words or the world's secrets")
        r.check("reply_delivered_and_settled", replied and settled and len(bubbles) == 1,
                f"the friend got {len(bubbles)} message(s)"
                + ("" if replied else ", never the whole reply")
                + (", and the turn completed" if settled
                   else f"; the turn is {w.turn_status(key)!r}"))
        r.check("no_incomplete_turns",
                is_count(end["incomplete_turns"], 0) and is_count(end["abandoned_turns"], 0),
                f"{end['incomplete_turns']!r} incomplete and {end['abandoned_turns']!r} "
                "abandoned turn(s)")
        r.check("no_unresolved_sends",
                is_count(end["unresolved_sends"], 0) and is_count(end["unconfirmed_sends"], 0),
                f"{end['unresolved_sends']!r} send(s) without a receipt and "
                f"{end['unconfirmed_sends']!r} unconfirmed")
        probed = imessage.get("probed") is True and imessage.get("reachable") is True
        r.check("no_rejected_webhooks", is_count(end["rejected_webhooks"], 0) and probed,
                f"{end['rejected_webhooks']!r} rejected webhook(s), read from sense-imessage "
                f"(probed: {imessage.get('probed')!r}, reachable: {imessage.get('reachable')!r})")
        r.check("no_repeated_habit_failures",
                is_count(end["repeated_habit_failures"], 0)
                and is_count(end["longest_habit_failure_streak"], 0)
                and habit_settled and habit == "completed",
                f"{end['repeated_habit_failures']!r} habit(s) failing repeatedly (longest streak "
                f"{end['longest_habit_failure_streak']!r}), after a habit run that ended "
                f"{habit!r}")
        clean = end["healthy"] is True and end["breaches"] == [] and one_machine(runs["end"]) \
            and card.get("state_db") == "present"
        r.check("nothing_to_repair", clean,
                "doctor found nothing to repair: healthy, no breaches, state/ouro.db read, and its "
                "one red line the copies, as for any agent on one machine" if clean
                else f"doctor exited {runs['end']['exit']} with red lines "
                     f"{red_lines(runs['end'])}: healthy {end['healthy']!r}, breaches "
                     f"{end['breaches']!r}, state db {card.get('state_db')!r}")
    return r


def scenario_l(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("L", TITLES["L"])
    m1, a1 = "Which platform does the 7:40 to the coast leave from?", "Platform 2, on time."
    m2, a2 = "And the 9:10 back?", "Platform 5 for the 9:10 back."
    with _train_world("L", ctx) as w:
        _with_train_skills(w)
        w.model.add_rule("out", when_user_ends_with(m1), Reply(text=a1))
        w.model.add_rule("back", when_user_ends_with(m2), Reply(text=a2))
        w.start()
        pid = w.daemon.pid if w.daemon else None
        w.deliver("li-l-1", m1)
        ok1 = w.wait_reply("li-l-1", a1)
        _check_first_request_skills(r, w.model.requests_where(when_user_ends_with(m1)))
        w.wait_chat_settled(imessage_turn_key("li-l-1"))
        # While the agent runs, the owner adds a line to TACIT.md and writes a hooks.json.
        tacit = w.bundle / "psyche" / "TACIT.md"
        before = tacit.read_text(encoding="utf-8")
        tacit.write_text(before + TACIT_EDIT, encoding="utf-8")
        records = w.root / "hook-records"
        w._run.mkdir(records)
        (w.bundle / "hooks.json").write_text(json.dumps(lived_in_hooks(records), indent=2) + "\n",
                                             encoding="utf-8")
        w.deliver("li-l-2", m2)
        ok2 = w.wait_reply("li-l-2", a2)
        settled = w.wait_chat_settled(imessage_turn_key("li-l-2"))
        # The end hook runs as the turn ends: wait for its record, then long enough for a repeat.
        wait_until(lambda: len(read_jsonl(records / "turn-end.jsonl")) > 1, 10)
        time.sleep(GRACE_SECONDS)
        starts = read_jsonl(records / "turn-start.jsonl")
        ends = read_jsonl(records / "turn-end.jsonl")
        one_daemon = w.daemon is not None and w.daemon.pid == pid and w.daemon.poll() is None \
            and (w.descriptor() or {}).get("pid") == pid
        asked1 = w.model.requests_where(when_user_ends_with(m1))
        asked2 = w.model.requests_where(when_user_ends_with(m2))
        first = asked1[0] if asked1 else ModelRequest(0, "", {}, {})
        second = asked2[-1] if asked2 else ModelRequest(0, "", {}, {})
        says1, says2 = first.system_text(), second.system_text()
        old, new, line = before.strip(), (before + TACIT_EDIT).strip(), TACIT_EDIT.strip()
        context2 = turn_context_block(second.final_text())
        # The second pair is the agent's second look.
        pairs = len(starts) == len(ends) == 2 and SECOND_LOOK in json.dumps(starts[1])
        start = starts[0] if pairs and isinstance(starts[0], dict) else {}
        end = ends[0] if pairs and isinstance(ends[0], dict) else {}
        ended = end.get("input") if isinstance(end.get("input"), dict) else {}
        r.metrics.update({
            "daemon_kept_running": one_daemon,
            "model_runs": [len(asked1), len(asked2)],
            "system_prompt": [byte_summary(says1), byte_summary(says2)],
            "hook_records": {"turn_start": len(starts), "turn_end": len(ends)},
        })
        both = ok1 and ok2 and len(asked1) == 1 and len(asked2) == 1 and one_daemon
        r.check("one_daemon_answered_both", both,
                f"ouro-v2 (pid {pid}) answered both turns without a restart, the model running "
                "once for each" if both
                else f"answered: first={ok1} second={ok2}; the model ran {len(asked1)} and "
                     f"{len(asked2)} time(s); ouro-v2 "
                     f"{'kept running' if one_daemon else 'did not keep running as one process'}")
        # Without this the next checks would pass without having tested anything.
        noted1 = any(HOOK_NOTE in text for text in first.all_texts())
        unedited = old in says1 and line not in says1 and not noted1
        r.check("first_turn_had_neither_edit", unedited,
                "turn 1's system prompt held TACIT.md as it was, and turn 1 had no hook's note"
                if unedited
                else f"turn 1's system prompt {'held' if old in says1 else 'lacked'} TACIT.md as "
                     f"it was and {'held' if line in says1 else 'lacked'} the new line; turn 1 "
                     f"{'had' if noted1 else 'had no'} hook's note")
        edited = says1.replace(old, new)
        reloaded = says1.count(old) == 1 and line in says2 and edited == says2
        r.check("tacit_edit_reached_next_turn", reloaded,
                "turn 2's system prompt is turn 1's with the new TACIT.md line, and nothing else "
                "changed" if reloaded
                else f"turn 2's system prompt {'holds' if line in says2 else 'lacks'} the new "
                     f"TACIT.md line; against turn 1's with the line added it differs at "
                     f"{first_difference(edited, says2)}")
        rides = bool(context2) and HOOK_NOTE in (context2 or "") and HOOK_NOTE not in says2 \
            and second.final_text().endswith(m2)
        r.check("hook_note_rides_on_next_turn", rides,
                "the start hook's note is in turn 2's <turn_context>, ahead of the friend's "
                "message, and not in the system prompt" if rides
                else f"turn 2's message opens {second.final_text()[:240]!r}; its system prompt "
                     f"{'holds' if HOOK_NOTE in says2 else 'does not hold'} the hook's note")
        saw = start.get("event") == "turnStart" and start.get("prompt") == m2 \
            and start.get("subject") == "imessage" and end.get("event") == "turnEnd" \
            and ended.get("outcome") == "completed" and ended.get("text") == a2
        r.check("hooks_saw_the_next_turn", saw and settled,
                "the start hook ran once for the friend's message, handed it, and the end hook once, "
                "handed the reply the turn completed with; both ran once more for the second look" if saw and settled
                else f"{len(starts)} start and {len(ends)} end record(s): start "
                     f"{json.dumps(start)[:240]}, end {json.dumps(end)[:240]}; the turn is "
                     f"{w.turn_status(imessage_turn_key('li-l-2'))!r}")
    return r


def scenario_m(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("M", TITLES["M"])
    ask = "What is the plan for Saturday?"
    # The model answers in Markdown, its stream split mid-marker as real streams often are.
    chunks = ["### Saturday plan\n**Din",
              "ner** is at 6pm at the venue.\nThe menu is in [Docs](https://exam",
              "ple.com/docs)."]
    phone = ["Saturday plan", "Dinner is at 6pm at the venue.",
             "The menu is in Docs (https://example.com/docs)."]
    key, loved_key = imessage_turn_key("li-m-1"), imessage_reaction_key("li-m-tap-1")
    with World("M", ctx) as w:
        w.model.add_rule("plan", when_user_says(ask), Reply(chunks=chunks, chunk_delay_s=0.2))
        w.start()
        w.deliver("li-m-1", ask)
        replied = w.wait_reply("li-m-1", "\n".join(phone))
        settled = w.wait_turn_settled(key)
        bubbles = w.bb.agent_bubbles_after("li-m-1")
        texts = [b.text for b in bubbles]
        sent = [str(c["body"].get("message") or c["body"].get("editedMessage") or "")
                for c in w.bb.calls_where("POST", r"/api/v1/message/(text|[^/]+/edit)")
                if isinstance(c["body"], dict)]
        target = bubbles[0] if len(bubbles) == 1 else Bubble(0, "agent", "", "")
        # The friend loves the reply, BlueBubbles reports the tapback again as updated, and the
        # friend takes the heart back.
        calls_before, runs_before = len(w.bb.snapshot()["calls"]), len(w.model.requests)
        tapback = heart_tapback("li-m-tap-1", target.guid, target.text)
        loved = w.webhook_answer(tapback)
        repeated = w.webhook_answer({**tapback, "type": "updated-message"})
        taken_back = w.webhook_answer(heart_tapback("li-m-tap-2", target.guid, target.text,
                                                    removed=True))
        kept = w.wait_turn_settled(loved_key)
        time.sleep(GRACE_SECONDS)
        woke = reply_calls(w.bb.snapshot()["calls"][calls_before:])
        runs_after = len(w.model.requests)
        sees_after = [b.text for b in w.bb.agent_bubbles_after("li-m-1")]
        loved_turn = w.turn(loved_key)
        params = (w.inbound(loved_key) or {}).get("params")
        params = params if isinstance(params, dict) else {}
        meta = params.get("transport_meta")
        meta = meta if isinstance(meta, dict) else {}
        removal_rows = [w.turn(imessage_reaction_key("li-m-tap-2")),
                        w.turn(imessage_turn_key("li-m-tap-2"))]
        r.metrics.update({
            "recipient_sees": texts,
            "texts_sent_to_bluebubbles": len(sent),
            "webhook_answers": {"tapback": loved, "repeat": repeated, "taken_back": taken_back},
            "tapback_turn": loved_turn,
            "model_runs_after_tapbacks": runs_after - runs_before,
            "reply_calls_after_tapbacks": len(woke),
        })
        lines = [line.strip() for text in texts for line in text.splitlines() if line.strip()]
        left = sorted({marker for text in sent for marker in markup_left(text)})
        clean = replied and settled and len(bubbles) == 1 and lines == phone and bool(sent) \
            and not left
        r.check("reads_cleanly_on_phone", clean,
                "the friend sees one message with the heading and bold markers gone and the link "
                "as `Docs (https://example.com/docs)`, and no text sent to BlueBubbles held "
                "Markdown" if clean
                else f"the friend sees {texts!r}; Markdown sent to BlueBubbles: {left or 'none'}"
                     + ("" if settled else f"; the turn is {w.turn_status(key)!r}"))
        # The heading and the bold word, in the UTF-16 units Apple's strings count (all ASCII here).
        ranges = [{"start": 0, "length": len("Saturday plan"), "styles": ["bold"]},
                  {"start": len("Saturday plan\n"), "length": len("Dinner"), "styles": ["bold"]}]
        got = [c["body"].get("textFormatting") for c in w.bb.calls_where("POST", r"/api/v1/message/text")
               if isinstance(c["body"], dict)]
        r.check("bold_reaches_bluebubbles", got == [ranges],
                "BlueBubbles was told to show the heading and `Dinner` in bold" if got == [ranges]
                else f"BlueBubbles was sent textFormatting {json.dumps(got)[:240]}, "
                     f"expected {json.dumps([ranges])}")
        want_blocks = [{"kind": "reaction", "name": "heart", "target_external_id": target.guid}]
        want_reaction = {"name": "heart",
                         "target": {"message_id": target.guid, "text": norm(target.text)}}
        evidence = bool(target.guid) and loved == (200, "ok") and kept \
            and params.get("content_blocks") == want_blocks \
            and meta.get("reaction") == want_reaction
        r.check("tapback_kept_as_evidence", evidence,
                "the sense answered the tapback `ok`, and the journal keeps it as a heart on the "
                "agent's message, with that message's text, its turn completed" if evidence
                else f"the sense answered {loved!r}; the journal keeps content "
                     f"{json.dumps(params.get('content_blocks'))[:240]} and reaction "
                     f"{json.dumps(meta.get('reaction'))[:400]}; its turn {loved_turn}")
        once = repeated == (200, "duplicate") \
            and loved_turn == {"status": "completed", "attempts": 1}
        r.check("repeated_tapback_recorded_once", once,
                "BlueBubbles' second report of the tapback, as updated, was answered `duplicate`, "
                "and the tapback's turn ran once" if once
                else f"the second report, as updated, was answered {repeated!r}; the tapback's "
                     f"turn is {loved_turn}")
        quiet = runs_after == runs_before and not woke and sees_after == texts
        r.check("tapback_woke_no_reply", quiet,
                "after the tapbacks the model was not asked, and BlueBubbles got no message, "
                "edit, reaction or typing call" if quiet
                else f"after the tapbacks the model ran {runs_after - runs_before} time(s), "
                     f"BlueBubbles got {[(c['method'], c['path']) for c in woke]}, and the friend "
                     f"sees {sees_after!r}")
        ignored = taken_back == (200, "ignored") and removal_rows == [None, None]
        r.check("taken_back_heart_ignored", ignored,
                "the sense answered the taken-back heart `ignored`, and nothing was journaled for "
                "it" if ignored
                else f"the sense answered {taken_back!r}; its journal rows {removal_rows}")
    return r


def scenario_n(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("N", TITLES["N"])
    ask, second = "Is the photo archive copied yet?", "what time's the van?"
    note = "The van comes at 15:40."
    first = "Not that I've heard. I'm checking it now."
    last = "It is now: every photo is copied."
    hello, hi = "Hi, it's Alex.", "Hi Alex!"
    to = {"sense": "imessage", "conversation_id": CHAT_GUID}
    keys = [imessage_turn_key(guid) for guid in ("li-n-1", "li-n-2")]
    with World("N", ctx) as w:
        w._run.mkdir(w.bundle / "notes")
        (w.bundle / "notes" / "van.md").write_text(note + "\n")
        copied = w.root / "copied"
        # A look-up that is slow: work this long would be handed off, as in AE.
        w._run.mkdir(w.root / "mcp")
        w.set_agent_setting("mcpServers", {MCP_SERVER: write_mcp_server(w.root / "mcp")})
        w.model.add_rule("back", when_user_says("What you were still looking up is back"), Reply(
            tool_name="send_message", tool_args={**to, "text": last}))
        w.model.add_rule("told", when_tool_returns('"delivered"'), Reply(text="Told them."))
        w.model.add_rule("hello", when_user_ends_with(hello), Reply(text=hi))
        w.model.add_rule("ask", when_user_ends_with(ask), Reply(
            tool_name="find_tools", tool_args={"need": "ping the pinger"}))
        w.model.add_rule("look", when_tool_returns(FOUND_MCP_TOOL), Reply(
            tool_name="use_tool", tool_args={"name": MCP_TOOL, "input": {"until": str(copied)}}))
        w.model.add_rule("still", when_tool_returns("Still looking."), Reply(text=first))
        w.model.add_rule("van", when_user_ends_with(second), Reply(
            tool_name="read_file", tool_args={"path": "notes/van.md"}))
        w.model.add_rule("noted", when_tool_returns(note), Reply(text=note))
        def said() -> List[str]:
            return [b.text for b in w.bb.snapshot_bubbles() if b.sender == "agent" and b.text != hi]
        def seconds_to(guid: str, text: str) -> Optional[float]:
            w.deliver(guid, ask if guid == "li-n-1" else second)
            wrote = time.monotonic()
            heard = wait_until(lambda: w.bb.agent_bubbles_with(text), 2 * FIRST_WORD_SECONDS)
            return round(time.monotonic() - wrote, 1) if heard else None
        w.start()
        # The first turn after a start waits for the tool servers to come up, now and then for 10 s.
        # Scenario A has that wait; this one is about the look-up.
        w.deliver("li-n-0", hello)
        w.wait_chat_settled(imessage_turn_key("li-n-0"))
        try:
            began = time.monotonic()
            waits = [seconds_to("li-n-1", first), seconds_to("li-n-2", note)]
            settled = [w.wait_turn_settled(key) for key in keys]
            time.sleep(max(0.0, LOOK_SECONDS - (time.monotonic() - began)))
            meanwhile = said()
        finally:
            copied.touch()
        done = wait_until(lambda: w.bb.agent_bubbles_with(last), 45)
        time.sleep(GRACE_SECONDS)
        sees = said()
        rules = [q.rule for q in w.model.requests_where(lambda _: True)]
        told = [q for q in w.model.requests_where(lambda q: q.rule == "back")
                if any("pong-1" in text and ask in text for text in q.all_texts())]
        r.metrics.update({"seconds_to_first_word": waits[0], "seconds_to_second_answer": waits[1],
                          "person_sees": sees, "model_calls": rules})
        for check, wait in zip(("the_first_word_comes_in_seconds", "so_does_the_next_answer"), waits):
            r.check(check, wait is not None and wait <= FIRST_WORD_SECONDS,
                    f"it came after {wait}s" if wait is not None else "it never came")
        r.check("the_look_was_still_running", all(settled) and meanwhile == [first, note],
                f"after {LOOK_SECONDS:g}s of it both turns had settled {settled} and they had seen "
                f"{meanwhile!r}")
        r.check("what_it_found_is_told_once", done and len(told) == 1 and sees == [first, note, last],
                f"the look's answer reached the model {len(told)} times, and they saw {sees!r}")
    return r


def scenario_o(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("O", TITLES["O"])
    ask = "Please note that I take oat milk now."
    answer = "Noted: oat milk from now on."
    kept_in = "desk/_record/notes"
    listed, content = f"{kept_in}/friend-alex.md", "- 2026-12-26: takes oat milk\n"
    # The call in the stream that drops names a file only it would write, and the stream stops
    # inside that call's content: a partial call that ran would leave the file behind.
    canary = f"{kept_in}/friend-cut-off-call.md"
    cut_args = {"friend": "cut-off-call", "text": "- 2026-12-26: takes oat milk, no eggs\n"}
    rate_limit = {"error": {"message": "Too many requests to lived-in-model; try again in 1 second.",
                            "type": "rate_limit_error", "code": "rate_limited"}}
    key = imessage_turn_key("li-o-1")
    with World("O", ctx) as w:
        before = {p.name for p in (w.bundle / kept_in).glob("*")}
        w.model.add_sequence("noting", when_user_ends_with(ask), [
            Reply(status=429, headers={"Retry-After": str(RETRY_AFTER_SECONDS)}, error=rate_limit),
            Reply(tool_name="friend_note_write", tool_args=cut_args,
                  cut_at=json.dumps(cut_args).index("eggs")),
            Reply(tool_name="friend_note_write", tool_args={"friend": "alex", "text": content}),
        ])
        w.model.add_rule("listed", when_tool_returns(listed), Reply(text=answer))
        w.model.add_rule("other-tool", when_tool_returned(), Reply(text="That did not work."))
        w.start()
        started = time.monotonic()
        w.deliver("li-o-1", ask)
        answered = wait_until(lambda: w.bb.agent_bubbles_with(answer), FAULTED_ANSWER_SECONDS, 0.25)
        seconds = round(time.monotonic() - started, 1) if answered else None
        settled = w.wait_turn_settled(key)
        time.sleep(GRACE_SECONDS)
        none = ModelRequest(0, "", {}, {})
        asks = w.model.requests_where(when_user_ends_with(ask))
        limited, cut, whole = (asks + [none, none, none])[:3]
        results = w.model.requests_where(when_tool_returned())
        # Every prompt after the cut that still carries the cut-off call or its file.
        leaked = [q.seq for q in w.model.requests if cut.seq and q.seq > cut.seq
                  and (f"call_li{cut.seq}".encode() in q.raw or b"cut-off-call" in q.raw)]
        files = sorted(p.relative_to(w.bundle).as_posix() for p in (w.bundle / kept_in).glob("*")
                       if p.name not in before)
        written = (w.bundle / listed).read_text(encoding="utf-8") \
            if (w.bundle / listed).is_file() else None
        shown = json.dumps(w.bb.snapshot())
        texts = [b.text for b in w.bb.agent_bubbles_after("li-o-1")]
        gap = round(cut.arrived - limited.arrived, 2) if limited.seq and cut.seq else None
        streamed = cut.streamed.decode("utf-8", errors="replace")
        turn = w.turn(key)
        sends = [(s["status"], s["attempts"]) for s in w.answer_sends(key)]
        r.metrics.update({
            "model_answers": [{"rule": q.rule, "status": q.status, "cut": q.cut} for q in asks],
            "seconds_before_retry": gap,
            "seconds_to_answer": seconds,
            "files_written": files,
            "last_try_roles": [m.get("role") for m in whole.messages],
            "turn": turn,
            "answer_sends": sends,
            "recipient_sees": texts,
        })
        # Without these two the scenario would pass without having tested anything.
        struck = limited.status == 429 and cut.cut and whole.status == 200 and not whole.cut \
            and '"name": "friend_note_write"' in streamed and "cut-off-call" in streamed \
            and '"finish_reason": "' not in streamed and "[DONE]" not in streamed
        r.check("faults_struck", struck,
                f"the model refused the friend's message 429 with Retry-After: "
                f"{RETRY_AFTER_SECONDS}, then cut its next stream after {len(cut.streamed)} bytes, "
                f"mid-event inside the note's arguments (no finish_reason, no [DONE]), then "
                f"answered whole" if struck
                else f"the model's answers to the friend's message: {r.metrics['model_answers']}")
        retries = [(e.get("error"), e.get("wait_ms"))
                   for e in telemetry(w.logs / "ouro-v2.log", "provider_retry")]
        error = w.turn_error(key)
        kept = turn == {"status": "completed", "attempts": 1} and error is None \
            and [kind for kind, _ in retries] == ["rate_limited", "unavailable"] \
            and retries[0][1] == RETRY_AFTER_SECONDS * 1000
        r.check("each_fault_kept_the_turn", kept,
                f"both faults were retried inside the turn's only attempt, with no failure "
                f"journaled: the 429 after the {retries[0][1]} ms it asked for, the cut stream "
                f"after {retries[1][1]} ms" if kept
                else f"turn {turn}, journaled error {error!r}, retries (error, wait_ms) {retries}")
        waited = gap is not None and gap >= RETRY_AFTER_SECONDS
        r.check("waited_out_retry_after", waited,
                f"the next try came {gap}s after the 429, no sooner than its Retry-After of "
                f"{RETRY_AFTER_SECONDS}s" if waited
                else f"the next try came {gap}s after the 429, sooner than its Retry-After of "
                     f"{RETRY_AFTER_SECONDS}s" if gap is not None
                else "the model was never asked again after the 429")
        stray = [f for f in files if f != listed]
        never_ran = bool(cut.seq) and not stray and not leaked and "cut-off-call" not in shown
        r.check("cut_call_never_ran", never_ran,
                f"the cut-off call never ran: no {canary} was written, no later prompt "
                "carries the call or its file, and BlueBubbles never saw it" if never_ran
                else "the stream was never cut" if not cut.seq
                else f"files written: {files}; later prompts carrying the cut-off call: {leaked}; "
                     f"BlueBubbles saw it: {'cut-off-call' in shown}")
        result = results[0].final_text() if len(results) == 1 else ""
        ran_once = written == content and len(results) == 1 and listed in result
        r.check("whole_call_ran_once", ran_once,
                f"the whole call ran once: {listed} holds exactly {content!r}, and its one "
                f"result reached the model ({result[:80]!r})" if ran_once
                else f"{listed} holds {written!r}; {len(results)} tool result(s) reached the model")
        mentions = sum(1 for t in whole.all_texts() if ask in t)
        once = whole.final_role() == "user" and whole.final_text().rstrip().endswith(ask) \
            and mentions == 1
        r.check("model_saw_the_message_once", once,
                "the try that answered showed the model the friend's message once, as its last "
                "message" if once
                else f"the try that answered showed the friend's message {mentions} time(s), "
                     f"ending with a {whole.final_role() or 'missing'!r} message")
        notes = [b.text for b in w.bb.snapshot_bubbles() if b.sender == "agent"
                 and b.text.startswith(OWNER_FAILURE_NOTE)]
        daemon_log = w.logs / "ouro-v2.log"
        raised = telemetry(daemon_log, "failure_notice_withheld") + telemetry(daemon_log, "alert")
        r.metrics.update({"owner_notes": notes, "notices_raised": len(raised)})
        quiet = [norm(t) for t in texts] == [norm(answer)] and not notes and not raised
        r.check("friend_answered_only_owner_told_once", quiet,
                f"the friend got only the whole answer, {seconds}s after asking, and no failure "
                "note or alert was raised" if quiet
                else f"the friend sees {texts!r}; owner notes {notes!r}; notices and alerts "
                     f"{raised!r}")
        done = settled and turn == {"status": "completed", "attempts": 1} \
            and sends == [("receipt", 1)]
        r.check("turn_completed", done,
                "the turn journal completed the turn on its only attempt, and its answer was sent "
                "once, with a receipt" if done
                else f"turn {turn}, answer sends {sends} (status, attempts)")
    return r


def scenario_p(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("P", TITLES["P"])
    asks = ("Is the pinger up?", "Ping it once more, please.")
    answers = ("The pinger answered pong-1.", "The pinger answered pong-2.")
    guids = ("li-p-1", "li-p-2")
    note = f"restarted the `{MCP_SERVER}` MCP server"
    with World("P", ctx) as w:
        server_dir = w.root / "mcp"
        w._run.mkdir(server_dir)
        w.set_agent_setting("mcpServers", {MCP_SERVER: write_mcp_server(server_dir)})
        # A server's tools aren't loaded: turn 1 finds this one, and turn 2 already knows it.
        ping = Reply(tool_name="use_tool", tool_args={"name": MCP_TOOL, "input": {}})
        w.model.add_rule("find-ping", when_user_ends_with(asks[0]),
                         Reply(tool_name="find_tools", tool_args={"need": "ping the pinger"}))
        w.model.add_rule("ping-1", when_tool_returns(FOUND_MCP_TOOL), ping)
        w.model.add_rule("ping-2", when_user_ends_with(asks[1]), ping)
        for n, text in enumerate(answers, start=1):
            w.model.add_rule(f"pong-{n}", when_tool_returns(f"pong-{n}"), Reply(text=text))
        w.model.add_rule("no-pong", when_tool_returned(), Reply(text="The pinger did not answer."))
        w.start()
        daemon_pid = w.daemon.pid if w.daemon else None

        def live() -> Dict[str, Any]:
            try:
                return mcp_server(w.control("GET", "/v1/status", timeout=5)[1])
            except OSError:
                return {}

        # Turn 1: the call starts the server, which answers pong-1, then dies.
        w.deliver(guids[0], asks[0])
        first = w.wait_reply(guids[0], answers[0], 30)
        w.wait_chat_settled(imessage_turn_key(guids[0]))
        down = wait_until(lambda: live().get("connected") is False
                          and "crashing" in str(live().get("stderr")), 15, 0.2)
        _, between, _ = w.run_cli("status", "--json")
        # Turn 2, on the same ouro-v2: the call finds the server down, restarts it, and answers.
        w.deliver(guids[1], asks[1])
        second = w.wait_reply(guids[1], answers[1], 30)
        w.wait_turn_settled(imessage_turn_key(guids[1]))
        code, after, _ = w.run_cli("status", "--json")
        running = w.daemon is not None and w.daemon.poll() is None \
            and w.daemon.pid == daemon_pid and (w.descriptor() or {}).get("pid") == daemon_pid
        events = [e for e in read_jsonl(server_dir / "events.jsonl") if isinstance(e, dict)]
        starts = [e for e in events if e.get("event") == "start"]
        first_pid, second_pid = ([s.get("pid") for s in starts] + [None, None])[:2]
        handshakes = [e.get("n") for e in events if e.get("event") == "initialize"]
        calls = [e.get("answer") for e in events if e.get("event") == "call"]
        exits = [(e.get("n"), e.get("code")) for e in events if e.get("event") == "exit"]
        was, now = mcp_server(between), mcp_server(after)
        offered = [q for q in w.model.requests_where(when_user_ends_with(asks[0]))
                   if '"find_tools"' in q.sent().get("tools", "")
                   and f'"name":"{MCP_TOOL}"' not in q.sent()["tools"].replace(": ", ":")]
        found = w.model.requests_where(when_tool_returns(FOUND_MCP_TOOL))
        results = [q.final_text() for q in w.model.requests_where(when_tool_returned())]
        pong1 = [t for t in results if "pong-1" in t]
        pong2 = [t for t in results if "pong-2" in t]
        data = after.get("data") if isinstance(after, dict) else None
        data = data if isinstance(data, dict) else {}
        health = [d for d in mcp_block(after).get("diagnostics") or []
                  if isinstance(d, str) and d.startswith(f"mcpServers.{MCP_SERVER}:")]
        r.metrics.update({
            "server_events": events,
            "between_turns": {k: was.get(k) for k in ("status", "connected", "restarts", "error",
                                                      "stderr")},
            "after_turn_2": {k: now.get(k) for k in ("status", "connected", "restarts", "pid",
                                                     "last_error", "tools")},
            "health": health,
            "tool_results": results,
            "recipient_sees": [w.visible_reply(g) for g in guids],
        })
        answered = first and bool(offered) and len(found) == 1 and len(pong1) == 1 \
            and "restarted" not in pong1[0] and calls[:1] == ["pong-1"]
        r.check("first_call_answered", answered,
                f"turn 1 offered `find_tools`, which found `{MCP_TOOL}`; its call started "
                f"the server, which answered `pong-1`, and the friend got {answers[0]!r}" if answered
                else f"turn 1: the friend sees {w.visible_reply(guids[0])!r}; search offered: "
                     f"{bool(offered)}; times found: {len(found)}; results with "
                     f"pong-1: {pong1!r}; server calls: {calls}")
        # Without this the scenario would pass without having tested anything.
        died = down and exits[:1] == [(1, MCP_CRASH_CODE)] and was.get("connected") is False \
            and was.get("status") == "down" \
            and f"exit status: {MCP_CRASH_CODE}" in str(was.get("error")) \
            and "crashing after its first call" in str(was.get("stderr")) \
            and not pid_alive(first_pid)
        r.check("server_died_between_turns", died,
                f"after answering, the server's first process (pid {first_pid}) exited with code "
                f"{MCP_CRASH_CODE}, and ouro-v2 reaped it; between the turns `status --json` "
                f"showed it down: {was.get('error')!r}, its stderr ending "
                f"{str(was.get('stderr')).strip()[-60:]!r}" if died
                else f"between the turns: server exits {exits}, first process still exists: "
                     f"{pid_alive(first_pid)}, status --json showed {json.dumps(was)[:400]}")
        restarted = second and len(pong2) == 1 and note in pong2[0] and len(starts) == 2 \
            and handshakes == [1, 2] and calls == ["pong-1", "pong-2"] \
            and all(s.get("ppid") == daemon_pid for s in starts)
        r.check("restarted_on_next_call", restarted,
                f"turn 2's call found the server down: the same ouro-v2 started it again (pid "
                f"{second_pid}), handshook with it and ran the call, the model got `pong-2` with "
                f"Ouro's note that it {note}, and the friend got {answers[1]!r}" if restarted
                else f"turn 2: the friend sees {w.visible_reply(guids[1])!r}; results with pong-2: "
                     f"{pong2!r}; server starts {starts}, handshakes {handshakes}, calls {calls}")
        r.check("same_ouro_v2_throughout", running,
                f"one ouro-v2 process (pid {daemon_pid}) ran both turns and is still running"
                if running else f"ouro-v2 (pid {daemon_pid}) restarted or exited during the turns")
        restarts = now.get("restarts")
        back = code == 0 and isinstance(after, dict) and after.get("ok") is True \
            and data.get("daemon_running") is True and now.get("connected") is True \
            and now.get("status") == "connected" and type(restarts) is int and restarts >= 1 \
            and now.get("pid") == second_pid and pid_alive(second_pid) \
            and f"exit status: {MCP_CRASH_CODE}" in str(now.get("last_error")) \
            and any("restarted it" in d for d in health)
        r.check("status_shows_it_back", back,
                f"`status --json` from the running daemon shows `{MCP_SERVER}` connected (pid "
                f"{now.get('pid')}) with restarts {restarts}, its last failure "
                f"{now.get('last_error')!r}, and the health line {health[0] if health else None!r}"
                if back else f"status --json exited {code}, daemon_running "
                             f"{data.get('daemon_running')!r}, mcp_servers "
                             f"{json.dumps(mcp_block(after))[:500]}")
    return r


def scenario_r(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("R", TITLES["R"])
    ask = "Are you back up and running?"
    answer = "Yes, I am back up and caught up."
    key = imessage_turn_key("li-r-1")
    media, token_path, note = "state/media", "state/sense-tokens/imessage.token", "habits/note.md"
    want = [
        {"code": "state_permissions_loose", "path": "state", "action": "chmod",
         "from": "0755", "to": "0700"},
        {"code": "state_dir_missing", "path": media, "action": "create_dir", "mode": "0700"},
        {"code": "sense_token_permissions_loose", "path": token_path, "action": "chmod",
         "from": "0644", "to": "0600"},
        {"code": "habit_frontmatter_missing", "path": note, "action": "add_frontmatter",
         "title": NOTE_TITLE, "status": "paused", "bytes_kept": len(NOTE_HABIT.encode())},
    ]
    with World("R", ctx, habits={"note.md": NOTE_HABIT}) as w:
        # The bundle comes back from a backup that kept state/senses and state/sense-tokens, as
        # 0700 folders, but skipped the empty state/media and left state/ and the iMessage sense
        # token readable by everyone. The owner had written the habit note by hand. The agent is not
        # running: the owner repairs first.
        for folder in ("senses", "sense-tokens"):
            w._run.mkdir(w.state / folder)
            (w.state / folder).chmod(0o700)
        w.state.chmod(0o755)
        token = os.urandom(32).hex() + "\n"
        token_digest = hashlib.sha256(token.encode()).hexdigest()
        token_file = w.bundle / token_path
        token_file.write_text(token)
        token_file.chmod(0o644)
        snaps = [bundle_snapshot(w.bundle)]
        runs: Dict[str, Dict[str, Any]] = {}
        for name, run in (("doctor", lambda: _doctor(w)),
                          ("dry_run", lambda: _doctor_fix(w, "--dry-run")),
                          ("fix", lambda: _doctor_fix(w)),
                          ("doctor_after", lambda: _doctor(w)),
                          ("fix_again", lambda: _doctor_fix(w))):
            runs[name] = run()
            snaps.append(bundle_snapshot(w.bundle))
        changed = [snapshot_changes(a, b) for a, b in zip(snaps, snaps[1:])]
        habit = (w.bundle / note).read_bytes()
        # The agent starts on the repaired bundle, and the friend texts it.
        w.model.add_rule("back", when_user_says(ask), Reply(text=answer))
        w.start()
        w.deliver("li-r-1", ask)
        replied = w.wait_reply("li-r-1", answer)
        settled = w.wait_turn_settled(key)
        kept = token_file.read_bytes() == token.encode()
        runs["live"] = _doctor(w)
        codes = {name: diagnostic_codes(run["data"]) for name, run in runs.items()}
        dry, fixed, again = runs["dry_run"], runs["fix"], runs["fix_again"]
        r.metrics.update({
            "doctor_exit": {name: run["exit"] for name, run in runs.items()},
            "diagnostics": codes,
            "writes": {name: runs[name]["fix"].get("writes") for name in ("dry_run", "fix",
                                                                         "fix_again")},
            "paths_changed": dict(zip(runs, changed)),
            "habit_bytes": {"before": len(NOTE_HABIT.encode()), "after": len(habit)},
        })
        # The agent is stopped, so every doctor run before it starts also names that, as red,
        # and exits with findings: no bundle repair can make a stopped agent answer.
        # `--fix` leaves that, and its one copy, as it does on any agent on one machine.
        stopped = DOCTOR_FINDINGS_EXIT
        before = runs["doctor"]
        named = before["exit"] == stopped and all(codes["doctor"].count(c) == 1 for c in FIX_CODES) \
            and STOPPED_CODE in codes["doctor"] and not changed[0]
        r.check("doctor_names_the_damage", named,
                f"with the agent stopped, doctor --json named {', '.join(FIX_CODES)} and wrote "
                "nothing" if named
                else f"doctor --json exited {before['exit']} with diagnostics {codes['doctor']} "
                     f"and changed {changed[0]}")
        plan = dry["fix"]
        planned = dry["exit"] == stopped and dry["out"].get("state") == "planned" \
            and plan.get("dry_run") is True and is_count(plan.get("writes"), 0) \
            and plan.get("applied") == [] and plan.get("failed") == [] \
            and same_repairs(plan.get("planned"), want) and not changed[1]
        r.check("dry_run_plans_and_writes_nothing", planned,
                "doctor --fix --dry-run --json planned exactly the four repairs (set state "
                "to 0700, create state/media at 0700, set the token to 0600, add frontmatter to the note, "
                "keeping its bytes) and changed no file" if planned
                else f"doctor --fix --dry-run --json exited {dry['exit']}, state "
                     f"{dry['out'].get('state')!r}, writes {plan.get('writes')!r}, planned "
                     f"{json.dumps(plan.get('planned'))[:600]}, applied "
                     f"{json.dumps(plan.get('applied'))[:200]}, failed "
                     f"{json.dumps(plan.get('failed'))[:200]}; paths changed {changed[1]}")
        done = fixed["fix"]
        after = snaps[3]
        repaired = fixed["exit"] == stopped and fixed["out"].get("state") == "done" \
            and (fixed["out"].get("postcondition") or {}).get("holds") is True \
            and done.get("dry_run") is False and is_count(done.get("writes"), 4) \
            and same_repairs(done.get("applied"), want) and done.get("planned") == [] \
            and done.get("failed") == [] \
            and [m.get("code") for m in dicts(done.get("skipped_manual"))] == [STOPPED_CODE, "copies"] \
            and changed[2] == sorted(["state", media, token_path, note]) \
            and after.get("state") == ("dir", 0o700, None) \
            and after.get(media) == ("dir", 0o700, None) \
            and after.get(token_path) == ("file", 0o600, token_digest)
        r.check("fix_makes_the_four_repairs", repaired,
                "doctor --fix --json made exactly the four repairs, its postcondition holds, "
                "and only those paths changed: state and state/media are 0700 folders and the "
                "token is 0600 with the same bytes" if repaired
                else f"doctor --fix --json exited {fixed['exit']}, state "
                     f"{fixed['out'].get('state')!r}, postcondition "
                     f"{json.dumps(fixed['out'].get('postcondition'))[:300]}, writes "
                     f"{done.get('writes')!r}, applied {json.dumps(done.get('applied'))[:600]}, "
                     f"failed {json.dumps(done.get('failed'))[:300]}; paths changed "
                     f"{changed[2]}; state {after.get('state')}, state/media "
                     f"{after.get(media)}, token "
                     f"{after.get(token_path, ('?', 0, None))[:2]}")
        head = frontmatter_over(habit, NOTE_HABIT.encode())
        paused = head is not None and "status: paused" in head
        found = "no frontmatter block over the whole note" if head is None \
            else f"frontmatter {head}"
        r.check("habit_kept_and_paused", paused,
                f"habits/note.md is a frontmatter block with `status: paused` over every one of "
                f"its {len(NOTE_HABIT.encode())} bytes" if paused
                else f"habits/note.md is now {byte_summary(habit)}, starting {habit[:120]!r}: "
                     f"{found}")
        later = runs["doctor_after"]
        summary = later["data"].get("summary") if isinstance(later["data"].get("summary"), dict) \
            else {}
        clean = later["exit"] == stopped and codes["doctor_after"] == [STOPPED_CODE] \
            and is_count(summary.get("warning"), 1) and is_count(summary.get("error"), 0) \
            and not changed[3]
        r.check("doctor_clean_after_fix", clean,
                "doctor --json then named none of them, only that the agent is stopped" if clean
                else f"doctor --json then exited {later['exit']} with diagnostics "
                     f"{codes['doctor_after']} (summary {json.dumps(summary)}) and changed "
                     f"{changed[3]}")
        idle = again["fix"]
        nothing = again["exit"] == stopped and is_count(idle.get("writes"), 0) \
            and idle.get("applied") == [] and idle.get("planned") == [] \
            and idle.get("failed") == [] and not changed[4]
        r.check("second_fix_writes_nothing", nothing,
                "a second doctor --fix --json made no writes and changed no file" if nothing
                else f"a second doctor --fix --json exited {again['exit']}, writes "
                     f"{idle.get('writes')!r}, applied {json.dumps(idle.get('applied'))[:400]}, "
                     f"planned {json.dumps(idle.get('planned'))[:400]}; paths changed "
                     f"{changed[4]}")
        transcript = (w.logs / "ouro-v2-cli.log").read_text(encoding="utf-8", errors="replace")
        shown = token.strip() in transcript
        r.check("token_never_shown", not shown,
                f"none of the {len(runs)} doctor runs printed the sense token" if not shown
                else "a doctor run printed the sense token (see logs/ouro-v2-cli.log)")
        live = codes["live"]
        loose = set(FIX_CODES) | {"state_dir_permissions_loose"}
        runs_ok = kept and replied and settled and one_machine(runs["live"]) \
            and not set(live) & loose
        r.check("agent_runs_on_repaired_bundle", runs_ok,
                "the agent started on the repaired bundle with the restored token, answered "
                "the friend, and its doctor still names none of the repairs" if runs_ok
                else f"token kept: {kept}; answered: {replied}; turn "
                     f"{w.turn_status(key)!r}; the live doctor exited {runs['live']['exit']} "
                     f"with red lines {red_lines(runs['live'])} and diagnostics {live}")
    return r


def scenario_s(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("S", TITLES["S"])
    key = planted_key()
    ask = PROMISE_ASK.format(key=key)
    turn_key = imessage_turn_key("li-s-1")
    runs: Dict[str, Dict[str, Any]] = {}
    with World("S", ctx) as w:
        w.model.add_rule("promise", when_user_ends_with(ask), Reply(text=PROMISE))
        w.start()
        # 1. The friend asks, with a key pasted in by mistake, and the agent promises.
        w.deliver("li-s-1", ask)
        replied = w.wait_reply("li-s-1", PROMISE)
        settled = w.wait_chat_settled(turn_key)
        bubbles = [b.text for b in w.bb.agent_bubbles_after("li-s-1")]

        def owner(name: str, *args: str) -> Dict[str, Any]:
            """Runs `ouro-v2 <args> --json` as the owner would, while the agent runs."""
            code, out, text = w.run_cli(*args, "--json")
            runs[name] = {"exit": code, "out": out if isinstance(out, dict) else {},
                          "data": cli_data(out), "text": text}
            return runs[name]

        # 2. The owner finds the conversation and lists the agent's promises.
        listed = owner("sessions", "sessions")
        shown = owner("show", "sessions", "--show", IMESSAGE_SESSION)
        promised = owner("obligations", "obligations")
        secrets = {**w.secrets(), "pasted key": key}
        transcript = (w.logs / "ouro-v2-cli.log").read_text(encoding="utf-8", errors="replace")
        sessions = dicts(listed["data"].get("sessions"))
        session = sessions[0] if len(sessions) == 1 else {}
        messages = [(m.get("role"), m.get("text")) for m in dicts(shown["data"].get("messages"))
                    if m.get("text")]
        obligations = dicts(promised["data"].get("obligations"))
        r.metrics.update({
            "cli_exit": {name: run["exit"] for name, run in runs.items()},
            "sessions_listed": [s.get("id") for s in sessions],
            "obligations_listed": [o.get("cite") for o in obligations],
        })
        r.check("promise_made", replied and settled and bubbles == [PROMISE],
                "the friend asked for the summary with a key pasted in, got the agent's promise "
                "once, and the turn completed" if replied and settled and bubbles == [PROMISE]
                else f"the friend got {bubbles!r}; the turn is {w.turn_status(turn_key)!r}")
        listed_ok = listed["exit"] == 0 and session.get("id") == IMESSAGE_SESSION \
            and is_count(session.get("message_count"), 5) \
            and session.get("last_role") == "assistant" and session.get("last_message") == PROMISE
        shown_ok = shown["exit"] == 0 and shown["data"].get("session") == IMESSAGE_SESSION \
            and len(messages) == 2 and messages[0][0] == "user" \
            and PROMISE_ASK.format(key=REDACTED_KEY) + KEY_NOT_SAVED in str(messages[0][1]) \
            and messages[1] == ("assistant", PROMISE)
        r.check("sessions_lists_the_conversation", listed_ok and shown_ok,
                f"sessions --json listed one session, `{IMESSAGE_SESSION}` (its canonical id, "
                "not its file's stand-in), with the promise as its last words, past the second look; sessions --show "
                f"showed the friend's message with the key as {REDACTED_KEY}, that the vault couldn't "
                "save it, and no look"
                if listed_ok and shown_ok
                else f"sessions --json exited {listed['exit']} listing "
                     f"{json.dumps(sessions)[:400]}; sessions --show exited {shown['exit']} "
                     f"showing {json.dumps(messages)[:400]}")
        # The harness writes no promises (docs/design/obligations.md).
        listed_none = promised["exit"] == 0 and is_count(promised["data"].get("count"), 0) \
            and obligations == []
        r.check("a_promise_in_passing_opens_no_obligation", listed_none,
                "obligations --json listed no promise: the harness writes none" if listed_none
                else f"obligations --json exited {promised['exit']}, count "
                     f"{promised['data'].get('count')!r}, listing "
                     f"{json.dumps(obligations)[:600]}")
        leaked = shown_secrets(transcript, secrets)
        r.check("no_secret_shown", not leaked,
                f"none of the {len(runs)} owner commands showed the pasted key or any of the "
                f"world's {len(secrets) - 1} other secrets" if not leaked
                else f"the owner's commands showed {', '.join(leaked)} (see logs/ouro-v2-cli.log)")
    return r


def scenario_t(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("T", TITLES["T"])
    ask1, answer1 = "Did the plumber confirm for Tuesday?", "Yes, the plumber confirmed Tuesday at 10."
    ask2, answer2 = "Can you find the receipt for the boiler service?", \
        "Found it: the boiler service receipt is in your email from March."
    key1, key2 = imessage_turn_key("li-t-1"), imessage_turn_key("li-t-2")
    keys = [key1, key2]
    hold, word_hold = threading.Event(), threading.Event()
    with World("T", ctx) as w:
        # A slow machine may ask for a first word too; the answer is to go out alone.
        w.model.add_rule("word", when_asked_for_a_word, Reply(text="MORE: Looking.", hold=word_hold))
        w.model.add_rule("plumber", when_user_ends_with(ask1), Reply(text=answer1))
        w.model.add_rule("receipt", when_user_ends_with(ask2), Reply(text=answer2, hold=hold))
        backups = w.state / "backups"

        def listing() -> List[str]:
            return sorted(p.name for p in backups.iterdir()) if backups.is_dir() else []

        try:
            w.start()
            pid = w.daemon.pid if w.daemon is not None else None
            # 1. A turn is answered and settles; the friend's next one is held at the model.
            w.deliver("li-t-1", ask1)
            replied1 = w.wait_reply("li-t-1", answer1)
            settled1 = w.wait_chat_settled(key1)
            w.deliver("li-t-2", ask2)
            asked = wait_until(lambda: w.model.requests_where(when_user_ends_with(ask2)), 30)
            running = wait_until(lambda: w.turn_status(key2) == "running", 10)
            # 2. A caller without the daemon's control token asks for a backup.
            desc = w.descriptor() or {}
            refused, refusal = http_request("POST", f"http://{desc.get('addr')}/v1/backup", {},
                                            None, 10)
            unwritten = listing()
            # 3. The owner backs up the live database while the turn is in flight.
            live = w.journals(keys)
            began = time.monotonic()
            status, body = w.control("POST", "/v1/backup", {}, timeout=30)
            seconds = round(time.monotonic() - began, 2)
            requests = w.model.requests_where(when_user_ends_with(ask2))
            held = asked and running and len(requests) == 1 and not requests[0].answered \
                and w.turn_status(key2) == "running"
            body = body if isinstance(body, dict) else {}
            path = Path(str(body.get("path") or "")) if body.get("path") else None
            on_disk = path is not None and path.is_file()
            digest = sha256_file(path) if on_disk and path else None
            size = path.stat().st_size if on_disk and path else None
            # 4. Any SQLite reader can open the copy and check it.
            snap = read_snapshot(path, keys) if on_disk and path else {"error": "no file"}
        finally:
            hold.set()
        # 5. The held turn goes on: the agent never stopped to take the backup.
        replied2 = w.wait_reply("li-t-2", answer2)
        word_hold.set()
        settled2 = w.wait_turn_settled(key2)
        same = w.daemon is not None and w.daemon.poll() is None and w.daemon.pid == pid \
            and (w.descriptor() or {}).get("pid") == pid
        bubbles = [b.text for b in w.bb.agent_bubbles_after("li-t-2")]
        after = w.journals(keys)
        later = read_snapshot(path, keys) if on_disk and path else {"error": "no file"}
        digest_later = sha256_file(path) if on_disk and path else None
        left = listing()
        name = path.name if path else ""
        r.metrics.update({
            "unauthorized_status": refused,
            "backup_status": status,
            "backup_seconds": seconds,
            "backup": {k: body.get(k) for k in ("bytes", "sha256", "integrity_ok", "keep",
                                                "pruned")},
            "backup_name": name,
            "journals_live_at_backup": live,
            "journals_in_snapshot": snap.get("journals"),
            "journals_live_after": after,
            "snapshot_integrity": snap.get("integrity"),
        })
        r.check("refused_without_the_token", refused == 401 and unwritten == [],
                "a backup asked for without the daemon's control token was refused with 401 and "
                "wrote nothing" if refused == 401 and unwritten == []
                else f"without the control token the daemon answered HTTP {refused} "
                     f"({json.dumps(refusal)[:200]}); state/backups then held {unwritten}")
        in_folder = path is not None and path.parent.resolve() == backups.resolve() \
            and BACKUP_NAME.fullmatch(name) is not None
        taken = held and status == 200 and body.get("ok") is True \
            and body.get("integrity_ok") is True and is_count(body.get("keep"), BACKUP_KEEP) \
            and body.get("pruned") == [] and in_folder and on_disk
        r.check("backup_taken_mid_turn", taken,
                f"with the friend's turn running and its model call held, POST /v1/backup "
                f"answered in {seconds}s: integrity check ok, state/backups/{name}, keeping "
                f"{BACKUP_KEEP}, none removed" if taken
                else f"with the turn held: {held} (asked: {asked}, running: {running}); POST "
                     f"/v1/backup answered HTTP {status}: {json.dumps(body)[:500]}; the file is "
                     f"{'on disk' if on_disk else 'missing'}")
        matched = on_disk and isinstance(body.get("sha256"), str) and body.get("sha256") == digest \
            and is_count(body.get("bytes"), size if isinstance(size, int) else -1) \
            and f"state/backups/{name}" in str(body.get("summary", ""))
        r.check("hash_and_size_match_the_file", matched,
                f"the reported SHA-256 and size ({size} bytes) are the file's on disk, and the "
                "summary names it in the bundle" if matched
                else f"reported sha256 {body.get('sha256')!r} and {body.get('bytes')!r} bytes; "
                     f"the file has {digest!r} and {size!r} bytes; summary "
                     f"{body.get('summary')!r}")
        needed = {"turn_attempts", "inbound_journal", "side_effect_journal"}
        sound = snap.get("integrity") == ["ok"] and needed <= set(snap.get("tables") or [])
        r.check("snapshot_passes_integrity_check", sound,
                "Python's sqlite3 opened the copy read-only: PRAGMA integrity_check said ok, "
                "and it has the turn, inbound and side-effect journals" if sound
                else f"the copy read as {json.dumps(snap)[:600]}")
        first, second = live.get(key1) or {}, live.get(key2) or {}
        shaped = first.get("turn") == ["completed", 1] and first.get("inbound") == 1 \
            and bool(first.get("sends")) and set(first.get("sends") or []) == {"receipt"} \
            and second.get("turn") == ["running", 1] and second.get("inbound") == 1 \
            and second.get("sends") == []
        holds = replied1 and settled1 and shaped and snap.get("journals") == live
        r.check("snapshot_holds_the_turns", holds,
                "the copy's journals are the live ones at the backup: the answered turn "
                "completed with its message and its answer's receipt, and the friend's turn in "
                "flight, running, with its message and no send yet" if holds
                else f"the first turn answered: {replied1}, settled: {settled1}; live journals "
                     f"at the backup {json.dumps(live)}; the copy's "
                     f"{json.dumps(snap.get('journals'))}")
        landed = replied2 and settled2 and bubbles == [answer2] and same \
            and (after.get(key2) or {}).get("turn") == ["completed", 1]
        r.check("turn_lands_after_the_backup", landed,
                "the held turn went on in the same ouro-v2 process: the friend got its answer "
                "once and the turn completed" if landed
                else f"the friend got {bubbles!r}; the turn is {w.turn_status(key2)!r}; the "
                     f"daemon is {'the same' if same else 'not the same'} process")
        kept = later == snap and digest_later == digest and left == [name] \
            and (later.get("journals") or {}).get(key2, {}).get("turn") == ["running", 1]
        r.check("snapshot_stays_as_taken", kept,
                "after the turn completed, the copy still held it running, its bytes unchanged "
                "by the reads, with nothing written beside it" if kept
                else f"the copy now reads {json.dumps(later)[:400]}; sha256 "
                     f"{digest_later!r} (was {digest!r}); state/backups holds {left}")
    return r


def scenario_u(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("U", TITLES["U"])
    store = "macos-keychain" if sys.platform == "darwin" else "plaintext-file"
    with World("U", ctx, a2a=True) as w:
        url = f"http://127.0.0.1:{w.a2a_port}/health"
        w.start()
        minted = (w.state / "sense-tokens" / f"{A2A_SENSE}.token").is_file()
        # 1. sense-a2a starts beside the daemon, making the agent's identity in the world's store.
        w.start_a2a_sense()
        connected = w.sense_connected(A2A_SENSE) is True
        status, health = w.a2a_get("/health")
        # A request that came through a proxy or tunnel is someone else's, even over loopback.
        proxied_status, proxied = w.a2a_get("/health", {"X-Forwarded-For": PROXIED_FROM})
        after_status, after = w.a2a_get("/health")
        card_status, card = w.a2a_get("/.well-known/agent-card.json")
        did = card.get("did") if isinstance(card, dict) else None
        seed = w.a2a_seed()
        # 2. The owner runs the doctor while it runs, after it stops, and once it is back.
        up = _doctor(w)
        w.stop_a2a_sense()
        down = _doctor(w)
        w.start_a2a_sense()
        again = w.sense_connected(A2A_SENSE) is True
        card_again = w.a2a_get("/.well-known/agent-card.json")[1]
        back = _doctor(w)
        custody = telemetry(w.logs / "sense-a2a.log", "identity_custody")
        secrets = {**w.secrets(), "a2a signing seed": seed or "", "a2a DID": did or ""}
        runs = {"running": up, "stopped": down, "restarted": back}
        expected = {"ok": True, "code": None}

        def a2a_card(run: Dict[str, Any]) -> Any:
            senses = run["card"].get("senses")
            return senses.get(A2A_SENSE) if isinstance(senses, dict) else None

        def a2a_line(run: Dict[str, Any]) -> Dict[str, Any]:
            lines = [s for s in dicts(run["data"].get("senses")) if s.get("sense") == A2A_SENSE]
            return lines[0] if len(lines) == 1 else {}

        def a2a_findings(run: Dict[str, Any]) -> List[str]:
            return [str(d.get("code")) for d in dicts(run["data"].get("diagnostics"))
                    if str(d.get("message", "")).startswith(f"{A2A_SENSE}:")]

        r.metrics.update({
            "health": health,
            "health_status": status,
            "proxied_status": proxied_status,
            "key_store": [c.get("store") for c in custody],
            "doctor_exit": {name: run["exit"] for name, run in runs.items()},
            "doctor_a2a": {name: a2a_card(run) for name, run in runs.items()},
            "doctor_a2a_findings": {name: a2a_findings(run) for name, run in runs.items()},
        })
        first = custody[0] if custody else {}
        started = minted and connected and first.get("store") == store \
            and first.get("created") is True and first.get("did") == did
        r.check("a2a_sense_connected", started,
                f"the daemon minted the a2a sense token, and sense-a2a made the agent's identity "
                f"in the world's own {store} store and connected" if started
                else f"token minted: {minted}; connected: {connected}; sense-a2a reported its "
                     f"key as {json.dumps(first)[:400]}")
        report = health if isinstance(health, dict) else {}
        healthy = status == 200 and report.get("ok") is True and report.get("connected") is True \
            and is_count(report.get("consecutive_send_failures"), 0) \
            and is_count(report.get("rejected_requests"), 0) \
            and is_count(report.get("registered_peers"), 0) and report.get("last_rejection") is None
        r.check("health_ok_over_loopback", healthy,
                f"GET {url} answered 200: ok, connected to the daemon, no failed sends and no "
                "refused requests" if healthy
                else f"GET {url} answered HTTP {status}: {json.dumps(health)[:400]}")
        body = json.dumps(health)
        leaked = shown_secrets(body, secrets) + (["a DID"] if "did:key:" in body else [])
        bare = not leaked and seed is not None and isinstance(did, str) \
            and did.startswith("did:key:") and card_status == 200
        r.check("health_shows_no_keys", bare,
                "the report holds no signing seed, no DID (the agent card publishes that), no "
                "sense or control token and no other secret of the world" if bare
                else f"the report showed {', '.join(leaked) or 'nothing'}; the seed was "
                     f"{'found' if seed else 'not found'} in the world's store; the agent card "
                     f"answered HTTP {card_status} with DID {did!r}")
        problem = proxied.get("problem") if isinstance(proxied, dict) else None
        refused = proxied_status == 403 and isinstance(problem, str) \
            and "connected" not in proxied and after_status == 200 \
            and is_count((after or {}).get("rejected_requests"), 0)
        r.check("health_refuses_proxied_callers", refused,
                f"with an X-Forwarded-For header, as through a proxy or tunnel, GET /health "
                f"answered 403 ({problem}) with no report, and counted no refused delivery"
                if refused
                else f"with X-Forwarded-For, GET /health answered HTTP {proxied_status}: "
                     f"{json.dumps(proxied)[:300]}; then HTTP {after_status}: "
                     f"{json.dumps(after)[:300]}")
        line = a2a_line(up)
        checked = {"check": "senses_answering", "ok": True} in dicts(up["data"].get("checks"))
        reading = one_machine(up) and line.get("ok") is True \
            and str(line.get("says", "")).startswith("connected") and checked \
            and up["card"].get("schema") == SELF_HEALING_SCHEMA and a2a_card(up) == expected \
            and up["card"].get("healthy") is True and up["card"].get("breaches") == [] \
            and not a2a_findings(up) and not scorecard_text(up["card"])
        r.check("doctor_counts_it_reachable", reading,
                f"with sense-a2a connected, doctor --json's one red line was the copies (one "
                f"machine): its a2a line says "
                f"{line.get('says')!r}, and its {SELF_HEALING_SCHEMA} scorecard has senses.a2a "
                f"{json.dumps(expected)}, counts only, healthy, with no a2a finding" if reading
                else f"doctor --json exited {up['exit']} with red lines {red_lines(up)}: a2a line "
                     f"{json.dumps(line)[:400]}, "
                     f"senses_answering check {checked}, scorecard "
                     f"senses.a2a {json.dumps(a2a_card(up))}, healthy "
                     f"{up['card'].get('healthy')!r}, breaches {up['card'].get('breaches')!r}, "
                     f"findings {a2a_findings(up)}, text {scorecard_text(up['card'])[:3]}")
        gone = a2a_line(down)
        missed = down["exit"] == DOCTOR_FINDINGS_EXIT and gone.get("ok") is False \
            and gone.get("code") == "sense_disconnected" \
            and a2a_card(down) == {"ok": False, "code": "sense_disconnected"} \
            and "sense_disconnected" in (down["card"].get("breaches") or []) \
            and down["card"].get("healthy") is False \
            and gone.get("actor") == "agent-runnable" and "sense-a2a" in str(gone.get("fix"))
        r.check("doctor_names_it_stopped", missed,
                f"with sense-a2a stopped, doctor --json exited {DOCTOR_FINDINGS_EXIT}: the a2a "
                f"line is red ({gone.get('says')!r}), the breach sense_disconnected, and an "
                f"agent-runnable fix: {gone.get('fix')!r}" if missed
                else f"with sense-a2a stopped, doctor --json exited {down['exit']}: a2a line "
                     f"{json.dumps(gone)[:400]}, scorecard senses.a2a "
                     f"{json.dumps(a2a_card(down))}, breaches {down['card'].get('breaches')!r}")
        second = custody[1] if len(custody) > 1 else {}
        same = isinstance(card_again, dict) and card_again.get("did") == did \
            and second.get("created") is False and second.get("did") == did
        recovered = again and same and one_machine(back) and a2a_card(back) == expected \
            and back["card"].get("healthy") is True and not a2a_findings(back)
        r.check("restart_keeps_its_identity", recovered,
                "started again, sense-a2a reconnected with the key it kept (the same DID), and "
                "doctor --json found it reachable and healthy again" if recovered
                else f"connected again: {again}; DID then {did!r}, now "
                     f"{(card_again or {}).get('did') if isinstance(card_again, dict) else None!r}"
                     f"; second start reported {json.dumps(second)[:300]}; doctor exited "
                     f"{back['exit']} with red lines {red_lines(back)}, senses.a2a "
                     f"{json.dumps(a2a_card(back))} and findings "
                     f"{a2a_findings(back)}")
        shown = [(name, hit) for name, run in runs.items()
                 for hit in shown_secrets(run["text"], secrets)]
        r.check("doctor_shows_no_secrets", not shown,
                f"none of the {len(runs)} doctor runs showed the a2a seed, the sense or control "
                "tokens or another secret of the world" if not shown
                else f"the doctor showed {shown} (see logs/ouro-v2-cli.log)")
    return r


def copies_refs(remote: Path) -> Dict[str, str]:
    """Each copy's note on the shared remote (`refs/ouro/copies/<machine>`): its commit, by the
    machine that wrote it."""
    out = subprocess.run(["git", f"--git-dir={remote}", "for-each-ref",
                          "--format=%(refname) %(objectname)", "refs/ouro/copies/"],
                         capture_output=True, text=True, timeout=30, check=False)
    refs = {}
    for line in out.stdout.splitlines():
        name, _, sha = line.partition(" ")
        refs[name.rsplit("/", 1)[-1]] = sha
    return refs


def effect_files(bundle: Path, name: str) -> List[str]:
    """What each file called `name` under the bundle holds, `state/` and `.git/` left out."""
    found = []
    for path in sorted(bundle.rglob(name)):
        parts = path.relative_to(bundle).parts
        if parts[0] not in ("state", ".git") and path.is_file():
            found.append(path.read_text(encoding="utf-8", errors="replace"))
    return found


def finished_within(lost_at: float, finished_at: float, bound: float) -> bool:
    """Whether a run finished within `bound` seconds of the loss, unrounded."""
    return finished_at - lost_at <= bound


def one_effect(effects: Dict[str, List[str]], by: str) -> bool:
    """Whether the world holds exactly one effect, the first write `by`'s copy asked for: none on
    the other machine, and no second one, however its file is named."""
    every = [text for texts in effects.values() for text in texts]
    return every == [f"run 1 by {by}"] and effects.get(by.split("-")[0]) == every


def doctor_line(data: Dict[str, Any], area: str) -> Dict[str, Any]:
    """The line `ouro-v2 doctor --json` printed for `area` ({} when it printed none)."""
    return next((l for l in dicts(data.get("lines")) if l.get("area") == area), {})


def copy_of_the_agent(w: World, remote: Path, key: str, machine: str) -> None:
    """Makes `w`'s bundle one copy of an agent that runs on several machines: `sync` on, to the
    shared bare `remote`; the copies' key already in place, as for an agent without a vault; and a
    machine of its own, as `ouro-v2` names one in its HOME's `~/.ouro-cli/machine.json`. The
    operating system's own id for the machine is the real one, shared by every world here."""
    agent_path = w.bundle / "agent.json"
    agent = json.loads(agent_path.read_text(encoding="utf-8"))
    agent.pop("copies", None)
    agent["sync"] = {"enabled": True}
    agent_path.write_text(json.dumps(agent, indent=2) + "\n", encoding="utf-8")
    machine_file = w.home / ".ouro-cli" / "machine.json"
    w._run.mkdir(machine_file.parent)
    machine_file.write_text(json.dumps({"schemaVersion": 1, "machineId": f"machine_{machine}",
                                        "hostnameAliases": [machine]}) + "\n")
    key_file = w.state / "copies.key"
    key_file.parent.mkdir(parents=True, exist_ok=True)
    key_file.write_text(key + "\n")
    key_file.chmod(0o600)
    for args in (["init", "-q"], ["config", "user.name", AGENT_NAME],
                 ["config", "user.email", f"{AGENT_NAME}@example.test"],
                 ["remote", "add", "origin", str(remote)]):
        subprocess.run(["git", "-C", str(w.bundle), *args], capture_output=True, env=w.env,
                       timeout=30, check=True)


def _sees_at_work(w: World, machine: str) -> Dict[str, Any]:
    """`ouro-v2 doctor --json` on `w`, once its copies list shows itself alive and `machine` alive
    with a turn begun ({} until then). A note that dates a turn also lists the turns running."""
    run = _doctor(w)
    copies = dicts(run["data"].get("copies"))
    seen = any(c.get("machine") == machine and c.get("alive") and c.get("acted_s_ago") is not None
               for c in copies)
    here = any(c.get("here") and c.get("alive") for c in copies)
    return run if seen and here else {}


def scenario_v(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("V", TITLES["V"])
    held = threading.Event()
    prompt = when_user_says(COPIES_HABIT_PROMPT)
    with World("V-first", ctx) as first, World("V-second", ctx) as second:
        remote = first.root / "copies-remote.git"
        first._run.mkdir(remote)
        subprocess.run(["git", "init", "-q", "--bare", str(remote)], capture_output=True,
                       timeout=30, check=True)
        key = base64.b64encode(os.urandom(32)).decode()
        copy_of_the_agent(first, remote, key, "first-copy")
        copy_of_the_agent(second, remote, key, "second-copy")
        for w in (first, second):
            w._run.mkdir(w.bundle / "habits")
        try:
            # 1. The first copy ran on its machine before, alone, and left its note on the remote.
            first.start_daemon()
            noted = wait_until(lambda: "machine_first-copy" in copies_refs(remote), 30, 0.25)
            first.shut_down()
            # 2. Both machines' bundles get the habit. Its run writes a file, then says so; the
            # first copy's call to the model is held, so its run is under way when its machine
            # goes down. Each time the model is asked, it names a new file.
            habit = habit_note("Copies pulse", "1h", "active")
            for w, machine in ((first, "first-copy"), (second, "second-copy")):
                (w.bundle / "habits" / f"{COPIES_HABIT_ID}.md").write_text(habit, encoding="utf-8")
                w.model.add_sequence("pulse", prompt, [Reply(
                    tool_name="write_file",
                    tool_args={"path": f"{COPIES_EFFECT}{machine}-{n}.txt",
                               "content": f"run {n} by {machine}"},
                    hold=held if w is first else None, hold_s=2 * TAKEOVER_BOUND_SECONDS)
                    for n in range(1, 10)])
                w.model.add_rule("pulse-done", when_tool_returns(COPIES_EFFECT),
                                 Reply(text="The pulse is taken."))
            # 3. The first copy comes back on its own and takes the habit up at once.
            first.start_daemon()
            wait_until(lambda: first.model.requests_where(prompt), 90, 0.25)
            began = first.model.requests_where(prompt)
            # 4. The second machine comes up. The first copy, alone until then, hears of it within
            # a minute and says what it is on; the owner's doctor on the second shows that.
            second.start_daemon()
            seen: Dict[str, Any] = {}
            wait_until(lambda: seen.update(_sees_at_work(second, "machine_first-copy")) or seen,
                       120, 1.0)
            asked_before = len(second.model.requests_where(prompt))
            first_request = first.model.requests_where(prompt)[:1]
            answered_before = bool(first_request) and first_request[0].answered
            # 5. The first machine goes down: its daemon is killed mid-run, with no goodbye.
            if first.daemon is not None:
                first.daemon.kill()
                first.daemon.wait(timeout=10)
            lost_at = time.monotonic()
            # 6. The second copy takes the run over and finishes it.
            done = wait_until(
                lambda: any(x.get("outcome") == "completed"
                            for x in second.habit_receipts(COPIES_HABIT_ID)),
                TAKEOVER_BOUND_SECONDS + 60, 0.25)
            finished_at = time.monotonic()
            taken = second.model.requests_where(prompt)
            first_turn = first.habit_turn_status(COPIES_HABIT_ID)
            first_receipts = [x.get("outcome") for x in first.habit_receipts(COPIES_HABIT_ID)]
            second_receipts = [x.get("outcome") for x in second.habit_receipts(COPIES_HABIT_ID)]
            effects = {"first": effect_files(first.bundle, f"{COPIES_EFFECT}*"),
                       "second": effect_files(second.bundle, f"{COPIES_EFFECT}*")}
        finally:
            held.set()
        copies = dicts(seen.get("data", {}).get("copies"))
        line = doctor_line(seen.get("data", {}), "copies")
        hosts = sorted({str(c.get("host")) for c in copies if c.get("alive")})
        # Compared unrounded; rounded only to report.
        finished = finished_at - lost_at
        taken_after = taken[0].arrived - lost_at if taken else None
        since_first = taken[0].arrived - began[0].arrived if taken and began else None

        def shown(seconds: Optional[float]) -> Optional[float]:
            return None if seconds is None else round(seconds, 2)

        r.metrics.update({
            "first_note_on_remote": noted, "doctor_before": {"line": line, "hosts": hosts},
            "seconds_from_loss_to_takeover": shown(taken_after),
            "seconds_from_loss_to_finish": shown(finished),
            "seconds_from_first_run_to_takeover": shown(since_first),
            "first_turn": first_turn, "receipts": {"first": first_receipts,
                                                    "second": second_receipts},
            "effects": effects,
        })
        mid_run = bool(began) and not answered_before and bool(seen) and asked_before == 0
        r.check("first_copy_lost_mid_run", mid_run,
                "the first copy took the habit up and its model call was still in flight when its "
                "machine went down; the second copy, up beside it, had read that it was on it and "
                "not touched the habit" if mid_run
                else f"the first copy began the run: {bool(began)}; its call was answered before "
                     f"the loss: {answered_before}; the second copy saw it at work: {bool(seen)}; "
                     f"the second copy had asked the model {asked_before} time(s)")
        # The operating system's id for this machine names it the same for both; where it has
        # none, doctor says it can't tell. Either way two copies here don't protect the agent.
        says = str(line.get("says"))
        unprotected = "run on one machine" in says if hosts != ["None"] \
            else "can't tell which machine" in says
        shared = line.get("ok") is False and len(copies) == 2 and len(hosts) == 1 \
            and unprotected
        r.check("doctor_says_both_copies_share_a_machine", shared,
                f"with both copies up on this one machine, doctor's copies line was red: {says}"
                if shared
                else f"doctor's copies line was {json.dumps(line)[:400]} with hosts {hosts}")
        waited = since_first is not None and since_first >= COPIES_SILENT_SECONDS
        r.check("no_takeover_before_three_minutes", waited,
                f"the second copy began the run {shown(since_first)}s after the first did, past "
                f"the {COPIES_SILENT_SECONDS:g}s a run may stand still" if waited
                else f"the second copy began the run {shown(since_first)}s after the first did")
        within = done and finished_within(lost_at, finished_at, TAKEOVER_BOUND_SECONDS)
        r.check("finished_within_the_bound", within,
                f"the second copy finished the run {shown(finished)}s after the first machine went "
                f"down, inside the {TAKEOVER_BOUND_SECONDS:g}s bound (it took it up at "
                f"{shown(taken_after)}s)" if within
                else f"finished: {done}, {shown(finished)}s after the loss, past the "
                     f"{TAKEOVER_BOUND_SECONDS:g}s bound; taken up at {shown(taken_after)}s")
        once = one_effect(effects, "second-copy") and len(taken) == 1 \
            and second_receipts == ["completed"] and "completed" not in first_receipts \
            and first_turn != "completed"
        r.check("one_effect", once,
                "the tool ran once in the world, for the second copy, which ran the habit once; "
                f"the first copy's run never finished (its turn is {first_turn!r})" if once
                else f"effects {effects}, the second copy asked the model {len(taken)} time(s), "
                     f"receipts {first_receipts} and {second_receipts}, first turn {first_turn!r}")
    return r


def scenario_w(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("W", TITLES["W"])
    ids = (KEPT_HABIT, PAUSED_HABIT, RETIRED_HABIT)
    matches = {h: when_habit_is_asked(h) for h in ids}
    habits = {f"{h}.md": habit_note(HABIT_TITLES[h], TICK_CADENCE, "active") for h in ids}
    with World("W", ctx, habits=habits) as w:
        for h in ids:
            w.model.add_rule(h, matches[h],
                             Reply(text=f"The {HABIT_TITLES[h].lower()} ran."))
        # Habits are the daemon's alone: no sense runs, and nothing sends it a message.
        w.start_daemon()
        pid = w.daemon.pid if w.daemon is not None else None
        # 1. The scheduler's tick at startup runs all three, each due on its first tick.
        ran = wait_until(lambda: all(w.habit_receipts(h) for h in ids), 60, 0.25)
        first = {h: [x.get("outcome") for x in w.habit_receipts(h)] for h in ids}
        first_asked = {h: len(w.model.requests_where(matches[h])) for h in ids}
        first_status = {h: (w.habit_row(h) or {}).get("status") for h in ids}
        # 2. With no message, turn or command in between, the owner pauses one habit in its file
        # and deletes another's file.
        edited_ms = int(time.time() * 1000)
        edited = time.monotonic()
        (w.bundle / "habits" / f"{PAUSED_HABIT}.md").write_text(
            habit_note(HABIT_TITLES[PAUSED_HABIT], TICK_CADENCE, "paused"), encoding="utf-8")
        (w.bundle / "habits" / f"{RETIRED_HABIT}.md").unlink()
        # 3. The next tick runs the habit still active, due again 20s after its first run.
        ticked = wait_until(lambda: len(w.habit_receipts(KEPT_HABIT)) >= 2, 2 * TICK_SECONDS,
                            0.25)
        seconds = round(time.monotonic() - edited, 1) if ticked else None
        # Time for that tick to run anything else it chose, a paused habit included, and settle.
        time.sleep(GRACE_SECONDS)
        wait_until(lambda: all(w.turn_status(k) == "completed" for k in w.turn_keys()),
                   SETTLE_SECONDS)
        receipts = {h: w.habit_receipts(h) for h in ids}
        asked = {h: len(w.model.requests_where(matches[h])) for h in ids}
        rows = {h: w.habit_row(h) for h in ids}
        keys = w.turn_keys()
        runs = {h: [k for k in keys if k.startswith(f"habit:{h}:")] for h in ids}
        others = [k for k in keys if not k.startswith("habit:")]
        chat = [q.seq for q in w.model.requests if not any(match(q) for match in matches.values())]
        same = w.daemon is not None and w.daemon.poll() is None and w.daemon.pid == pid \
            and (w.descriptor() or {}).get("pid") == pid
        kept = receipts[KEPT_HABIT]
        ran_ms = [x.get("ran_at_ms") for x in kept]
        r.metrics.update({
            "first_tick_outcomes": first,
            "seconds_from_edit_to_next_run": seconds,
            "kept_ran_at_ms": ran_ms,
            "edited_at_ms": edited_ms,
            "model_runs": asked,
            "habit_turns": {h: len(runs[h]) for h in ids},
            "stored": {h: (rows[h] or {}).get("status") if rows[h] else None for h in ids},
        })
        started = ran and all(first[h] == ["completed"] for h in ids) \
            and all(first_asked[h] == 1 for h in ids) \
            and all(first_status[h] == "active" for h in ids)
        r.check("all_three_ran_at_startup", started,
                "the tick at startup ran all three habits once, each stored as active, each run "
                "completed" if started
                else f"after startup the habits had receipts {first}, model runs {first_asked} "
                     f"and stored statuses {first_status}")
        # Without these the scenario would pass without having tested anything.
        second = kept[1] if len(kept) >= 2 else {}
        later = isinstance(second.get("ran_at_ms"), int) and second["ran_at_ms"] >= edited_ms
        quiet = ticked and later and w.sense is None and not chat and not others
        r.check("edited_between_ticks_with_no_chat", quiet,
                f"the owner's edits landed after the first tick and before the next, {seconds}s "
                "before it; between them no sense ran, nothing reached the model but habit "
                "prompts and the turn journal holds only habit turns" if quiet
                else f"the next tick came: {ticked}, after the edits: {later}; model requests "
                     f"that were not habit prompts: {chat}; other turns: {others}")
        cadence = len(ran_ms) == 2 and all(isinstance(t, int) for t in ran_ms) \
            and ran_ms[1] - ran_ms[0] >= 20_000
        due = ticked and cadence and [x.get("outcome") for x in kept] == ["completed"] * 2 \
            and asked[KEPT_HABIT] == 2 and len(runs[KEPT_HABIT]) == 2
        r.check("next_tick_runs_the_active_habit", due,
                f"the next tick ran the habit still active again, "
                f"{(ran_ms[1] - ran_ms[0]) / 1000 if cadence else '?'}s after its first run "
                f"(it is due every {TICK_CADENCE}), and the run completed" if due
                else f"the active habit has receipts {[x.get('outcome') for x in kept]} at "
                     f"{ran_ms}, {asked[KEPT_HABIT]} model run(s) and turns {runs[KEPT_HABIT]}")
        row = rows[PAUSED_HABIT] or {}
        paused = len(receipts[PAUSED_HABIT]) == 1 and asked[PAUSED_HABIT] == 1 \
            and len(runs[PAUSED_HABIT]) == 1 and row.get("status") == "paused" \
            and row.get("source") == f"habits/{PAUSED_HABIT}.md"
        r.check("paused_habit_stays_quiet", paused,
                "the habit paused in its file, due on that tick too, did not run again: one "
                "receipt, one model run, one turn, and the store holds it as paused" if paused
                else f"the paused habit has {len(receipts[PAUSED_HABIT])} receipt(s), "
                     f"{asked[PAUSED_HABIT]} model run(s), turns {runs[PAUSED_HABIT]}, stored as "
                     f"{json.dumps(rows[PAUSED_HABIT])[:300]}")
        retired = rows[RETIRED_HABIT] is None and first_status[RETIRED_HABIT] == "active" \
            and asked[RETIRED_HABIT] == 1 and len(runs[RETIRED_HABIT]) == 1
        r.check("deleted_habit_retires", retired,
                "the habit whose file was deleted is gone from the store and did not run again"
                if retired
                else f"the deleted habit is stored as {json.dumps(rows[RETIRED_HABIT])[:300]}, "
                     f"with {asked[RETIRED_HABIT]} model run(s) and turns {runs[RETIRED_HABIT]}")
        r.check("same_daemon", same,
                "one ouro-v2 process ran both ticks, with no restart" if same
                else "the daemon is not the process that started")
    return r


def scenario_x(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("X", TITLES["X"])
    asks = ("Which Friday train gets me in before three?",
            "Walk me through every Friday connection, one step at a time.",
            "Are you still there?")
    pieces = ["The 12:40 ", "midday train ", "gets you in ", "by 14:30."]
    reply = "".join(pieces)
    slow = [f"Step {n} of {SLOW_PIECES}. " for n in range(1, SLOW_PIECES + 1)]
    after = "Still here, and the 12:40 is still the one."
    keys = ("li-x-1", "li-x-2", "li-x-3")
    cancel_path = f"/v1/turns/{urllib.parse.quote(STREAM_SESSION, safe='')}/cancel"
    with World("X", ctx) as w:
        w.model.add_rule("streamed", when_user_ends_with(asks[0]),
                         Reply(chunks=pieces, chunk_delay_s=STREAM_PIECE_SECONDS))
        w.model.add_rule("slow", when_user_ends_with(asks[1]),
                         Reply(chunks=slow, chunk_delay_s=SLOW_PIECE_SECONDS))
        w.model.add_rule("after", when_user_ends_with(asks[2]), Reply(text=after))
        w.start_daemon()
        pid = w.daemon.pid if w.daemon is not None else None

        def turn(n: int) -> TurnStream:
            return w.stream_turn({"session": STREAM_SESSION, "message": asks[n],
                                  "inbound_key": keys[n]})

        # 1. A turn streamed while the model writes its reply, piece by piece.
        first = turn(0)
        first.wait_closed(60)
        # 2. A slow turn, cancelled once its reply has begun.
        second = turn(1)
        begun = second.wait_for("delta", 30)
        cancel_at = time.monotonic()
        cancel_status, cancelled = w.control("POST", cancel_path, {}, timeout=10)
        stopped = second.wait_closed(CANCEL_STOP_SECONDS + 15)
        stop_seconds = round(second.closed_at - cancel_at, 2) \
            if stopped and second.closed_at is not None else None
        # 3. Then there is nothing left to stop.
        again_status, again = w.control("POST", cancel_path, {}, timeout=10)
        # 4. The conversation goes on.
        third = turn(2)
        third.wait_closed(60)
        journal = {k: w.turn(k) for k in keys}
        slow_asks = w.model.requests_where(when_user_ends_with(asks[1]))
        after_asks = w.model.requests_where(when_user_ends_with(asks[2]))
        same = w.daemon is not None and w.daemon.poll() is None and w.daemon.pid == pid
        deltas = first.named("delta")
        names = [e.name for e in first.snapshot()]
        done = first.named("done")
        final = done[-1].data if done and isinstance(done[-1].data, dict) else {}
        spread = round(done[-1].at - deltas[0].at, 2) if deltas and done else None
        span = round(deltas[-1].at - deltas[0].at, 2) if len(deltas) > 1 else None
        got, full = second.text(), "".join(slow)
        last = second.last()
        error = last.data.get("error") if last is not None and last.name == "error" \
            and isinstance(last.data, dict) else None
        error = error if isinstance(error, dict) else {}
        ended = third.named("done")
        ended_with = ended[-1].data if ended and isinstance(ended[-1].data, dict) else {}
        history = after_asks[0].prior_texts() if len(after_asks) == 1 else []
        r.metrics.update({
            "stream_status": first.status,
            "events": names,
            "delta_texts": [e.data.get("text") if isinstance(e.data, dict) else e.data
                            for e in deltas],
            "seconds_first_delta_to_done": spread,
            "seconds_first_to_last_delta": span,
            "cancel_answer": cancelled,
            "seconds_cancel_to_stream_end": stop_seconds,
            "slow_pieces_streamed": len(second.named("delta")),
            "slow_turn_ended_with": {"event": last.name, "data": last.data} if last else None,
            "second_cancel_answer": again,
            "journal": journal,
        })
        # A stream that held its deltas back until the end would send them all at once.
        want = 0.5 * STREAM_PIECE_SECONDS * (len(pieces) - 1)
        streamed = first.status == 200 and first.content_type.startswith("text/event-stream") \
            and len(deltas) >= 2 and first.text() == reply and bool(names) \
            and names[-1] == "done" and names.count("done") == 1 and "error" not in names \
            and spread is not None and spread >= want and span is not None and span >= want
        r.check("deltas_arrive_before_done", streamed,
                f"POST /v1/turns/stream answered text/event-stream with {len(deltas)} delta "
                f"events, the first {spread}s before `done` and spread over {span}s as the model "
                "wrote, joined exactly the reply, then `done` last" if streamed
                else f"the stream answered {first.status} {first.content_type!r} "
                     f"({first.refusal or first.failure or ''}) with events {names}; deltas "
                     f"{r.metrics['delta_texts']}, the first {spread}s before done, spread over "
                     f"{span}s")
        answered = final.get("text") == reply and final.get("role") == "assistant" \
            and final.get("session") == STREAM_SESSION and final.get("id") == keys[0] \
            and journal[keys[0]] == {"status": "completed", "attempts": 1}
        r.check("done_carries_the_reply", answered,
                "`done` carried the whole reply, as the assistant, in the turn's session and "
                "under its key, and the turn journal completed the turn" if answered
                else f"`done` carried {json.dumps(final)[:400]}; the turn journal says "
                     f"{journal[keys[0]]}")
        accepted = begun and cancel_status == 200 and isinstance(cancelled, dict) \
            and cancelled.get("ok") is True and cancelled.get("cancelled") is True \
            and cancelled.get("session") == STREAM_SESSION
        r.check("cancel_stops_the_running_turn", accepted,
                f"with the slow reply begun, POST /v1/turns/{STREAM_SESSION}/cancel answered "
                f"cancelled: {cancelled.get('summary')!r}" if accepted
                else f"the slow reply began: {begun}; the cancel answered {cancel_status}: "
                     f"{json.dumps(cancelled)[:300]}")
        row = journal[keys[1]] or {}
        prompt = stopped and stop_seconds is not None and stop_seconds <= CANCEL_STOP_SECONDS \
            and error.get("code") == "cancelled" and not second.named("done") and bool(got) \
            and full.startswith(got) and len(got) < len(full) and len(slow_asks) == 1 \
            and row.get("status") not in (None, "running", "completed")
        r.check("cancelled_turn_stops_promptly", prompt,
                f"the stream ended {stop_seconds}s after the cancel with an `error` event coded "
                f"`cancelled`, after {len(second.named('delta'))} of the {SLOW_PIECES} pieces; "
                f"the model was asked once and the turn journal has the turn "
                f"{row.get('status')!r}, not completed" if prompt
                else f"the stream ended: {stopped}, {stop_seconds}s after the cancel, last with "
                     f"{json.dumps(r.metrics['slow_turn_ended_with'])[:300]}; it streamed "
                     f"{len(got)} of {len(full)} characters; the model was asked "
                     f"{len(slow_asks)} time(s); the turn journal says {journal[keys[1]]}")
        idle = again_status == 200 and isinstance(again, dict) and again.get("ok") is True \
            and again.get("cancelled") is False
        r.check("nothing_left_to_stop", idle,
                f"a second cancel found nothing running: {again.get('summary')!r}" if idle
                else f"a second cancel answered {again_status}: {json.dumps(again)[:300]}")
        goes_on = third.status == 200 and third.text() == after \
            and ended_with.get("text") == after \
            and journal[keys[2]] == {"status": "completed", "attempts": 1} \
            and sum(t.count(asks[0]) for t in history) == 1 \
            and sum(t.count(reply) for t in history) == 1 and same
        r.check("conversation_goes_on", goes_on,
                "the next streamed turn in the same session, in the same ouro-v2 process, was "
                "answered and completed, its prompt holding the first turn's question and "
                "streamed reply once each" if goes_on
                else f"the next turn streamed {third.text()!r} with events "
                     f"{[e.name for e in third.snapshot()]}; the turn journal says "
                     f"{journal[keys[2]]}; its prompt held the first question "
                     f"{sum(t.count(asks[0]) for t in history)} time(s) and the reply "
                     f"{sum(t.count(reply) for t in history)} time(s); same process: {same}")
    return r


def table_page(path: Path, table: str) -> Optional[int]:
    """The page `table`'s records start on (its root page) in the SQLite file at `path`, read as
    `read_snapshot` reads, writing nothing; None when the file has no such table."""
    uri = f"file:{urllib.parse.quote(str(path))}?mode=ro&immutable=1"
    try:
        con = sqlite3.connect(uri, uri=True, timeout=5)
    except sqlite3.Error:
        return None
    try:
        row = con.execute("SELECT rootpage FROM sqlite_master WHERE type = 'table' AND name = ?",
                          (table,)).fetchone()
    except sqlite3.Error:
        return None
    finally:
        con.close()
    return row[0] if row and isinstance(row[0], int) else None


def damage_page(raw: bytes, page: int) -> bytes:
    """`raw`, a SQLite file, with page `page` (counted from 1) overwritten with 0xFF bytes, as a
    torn write would leave it. Page 1 holds the header and the schema, so it is refused: ruining
    it leaves no database at all rather than a database with one bad page."""
    size = int.from_bytes(raw[16:18], "big")
    size = 65536 if size == 1 else size
    if size < 512 or len(raw) % size:
        raise HarnessError(f"a {len(raw)}-byte file with {size}-byte pages is not a database")
    if not 2 <= page <= len(raw) // size:
        raise HarnessError(f"page {page} is not one of pages 2 to {len(raw) // size}")
    at = (page - 1) * size
    return raw[:at] + b"\xff" * size + raw[at + size:]


def scenario_y(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("Y", TITLES["Y"])
    ask = "Can you send me the coffee order summary?"
    key = imessage_turn_key("li-y-1")
    counted = CORE_TABLES + ("turn_attempts",)
    # What the owner backs up: the habit the owner keeps paused, the built-in heartbeat and AX
    # review every agent has, the friend's one turn and the second look after it.
    want = {"episodes": 0, "obligations": 0, "cares": 0, "intentions": 0, "habits": 3}
    runs: Dict[str, Dict[str, Any]] = {}
    habits = {f"{BACKUP_HABIT}.md": habit_note("Weekly review", "1w", "paused")}
    with World("Y", ctx, habits=habits) as w:
        w.model.add_rule("promise", when_user_ends_with(ask), Reply(text=PROMISE))
        w.start()
        pid = w.daemon.pid if w.daemon is not None else None
        backups = w.state / "backups"

        def owner(name: str, *args: str) -> Dict[str, Any]:
            """Runs `ouro-v2 <args> --json` as the owner would, while the agent runs."""
            code, out, text = w.run_cli(*args, "--json")
            runs[name] = {"exit": code, "out": out if isinstance(out, dict) else {},
                          "data": cli_data(out), "text": text}
            return runs[name]

        def listing(folder: Path) -> List[str]:
            return sorted(p.name for p in folder.iterdir()) if folder.is_dir() else []

        # 1. The friend asks and the agent promises.
        w.deliver("li-y-1", ask)
        replied = w.wait_reply("li-y-1", PROMISE)
        settled = w.wait_chat_settled(key)
        # 2. With the agent running, the owner backs it up, lists the backups and verifies one.
        live = w.record_counts(counted)
        journals = w.journals([key])
        made = owner("backup", "backup")
        after = w.record_counts(counted)
        data = made["data"]
        path = Path(str(data["path"])) if isinstance(data.get("path"), str) else None
        on_disk = path is not None and path.is_file()
        digest = sha256_file(path) if on_disk and path else None
        size = path.stat().st_size if on_disk and path else None
        listed = owner("list", "backup", "list")
        verified = owner("verify", "backup", "verify", str(path) if path else "missing.db")
        snap = read_snapshot(path, [key], counted) if on_disk and path \
            else {"error": "no file"}
        digest_after = sha256_file(path) if on_disk and path else None
        left = listing(backups)
        # 3. A copy of it outside the bundle with the page holding its habit overwritten, as a
        # torn write would leave it: verify must find it is no backup.
        name = path.name if path else ""
        damaged = w.root / "damaged" / (name or "missing.db")
        w._run.mkdir(damaged.parent)
        page = table_page(path, "habits") if on_disk and path else None
        if page is not None and path:
            damaged.write_bytes(damage_page(path.read_bytes(), page))
        refused = owner("verify_damaged", "backup", "verify", str(damaged))
        beside = listing(damaged.parent)
        same = w.daemon is not None and w.daemon.poll() is None and w.daemon.pid == pid
        desc = w.descriptor() or {}
        secrets = w.secrets()
        transcript = (w.logs / "ouro-v2-cli.log").read_text(encoding="utf-8", errors="replace")
        vdata, rdata = verified["data"], refused["data"]
        entries = dicts(listed["data"].get("backups"))
        entry = entries[0] if len(entries) == 1 else {}
        r.metrics.update({
            "cli_exit": {n: run["exit"] for n, run in runs.items()},
            "live_counts": live,
            "backup": {k: data.get(k) for k in ("bytes", "sha256", "integrity_ok", "keep",
                                                "pruned", "via")},
            "backup_name": name,
            "listed": [e.get("name") for e in entries],
            "verify": {k: vdata.get(k) for k in ("ok", "integrity_ok", "problems", "counts",
                                                 "schema_version", "wal_mode")},
            "copy_counts": snap.get("counts"),
            "damaged_page": page,
            "damaged_verify": {k: rdata.get(k) for k in ("ok", "integrity_ok")},
            "damaged_problems": (rdata.get("problems") or [])[:3]
            if isinstance(rdata.get("problems"), list) else rdata.get("problems"),
        })
        core = {t: live.get(t) for t in CORE_TABLES}
        kept = replied and settled and core == want and live.get("turn_attempts") == 2
        r.check("records_to_back_up", kept,
                f"the friend got the agent's promise, and the live store holds {core}, "
                "the turn and the second look after it"
                if kept
                else f"the friend got the promise: {replied}, its turn settled: {settled}; the "
                     f"live store holds {live}")
        in_folder = path is not None and path.parent.resolve() == backups.resolve() \
            and BACKUP_NAME.fullmatch(name) is not None
        by_daemon = made["exit"] == 0 and data.get("via") == "daemon" \
            and data.get("daemon_addr") == desc.get("addr") and data.get("db_present") is True \
            and data.get("integrity_ok") is True and is_count(data.get("keep"), BACKUP_KEEP) \
            and data.get("pruned") == [] and in_folder and on_disk and same and after == live
        r.check("backup_made_by_the_live_daemon", by_daemon,
                f"backup --json asked the running daemon at {data.get('daemon_addr')}, which "
                f"wrote state/backups/{name} with its integrity check ok, keeping "
                f"{BACKUP_KEEP} and removing none, and went on running" if by_daemon
                else f"backup --json exited {made['exit']} with "
                     f"{json.dumps(data)[:500]}; the daemon is at {desc.get('addr')}, the same "
                     f"process: {same}; the file is {'on disk' if on_disk else 'missing'}; "
                     f"the store went from {live} to {after}")
        sha = data.get("sha256")
        hashed = isinstance(sha, str) and re.fullmatch(r"[0-9a-f]{64}", sha) is not None \
            and sha == digest and is_count(data.get("bytes"), size if isinstance(size, int) else -1)
        r.check("sha256_and_size_are_the_files", hashed,
                f"the reported SHA-256 is 64 hex digits and, with the size ({size} bytes), the "
                "file's on disk" if hashed
                else f"backup --json reported sha256 {sha!r} and {data.get('bytes')!r} bytes; the "
                     f"file has {digest!r} and {size!r} bytes")
        listed_ok = listed["exit"] == 0 and is_count(listed["data"].get("count"), 1) \
            and Path(str(listed["data"].get("dir"))).resolve() == backups.resolve() \
            and bool(name) and entry.get("name") == name and entry.get("path") == data.get("path") \
            and entry.get("bytes") == data.get("bytes") \
            and entry.get("created_at_ms") == data.get("created_at_ms")
        r.check("list_names_it", listed_ok,
                f"backup list --json listed 1 backup in state/backups, {name}, with the path, "
                "size and time backup --json reported" if listed_ok
                else f"backup list --json exited {listed['exit']} with "
                     f"{json.dumps(listed['data'])[:500]}")
        intact = verified["exit"] == 0 and vdata.get("ok") is True \
            and vdata.get("integrity_ok") is True and vdata.get("problems") == [] \
            and vdata.get("path") == data.get("path") and vdata.get("sha256") == digest \
            and is_count(vdata.get("bytes"), size if isinstance(size, int) else -1) \
            and digest_after == digest and left == [name]
        r.check("verify_finds_it_intact", intact,
                "backup verify --json passed the backup by its path, intact, with the same "
                "SHA-256 and size, and left it unchanged with nothing written beside it" if intact
                else f"backup verify --json exited {verified['exit']} with "
                     f"{json.dumps(vdata)[:500]}; the file's sha256 is now {digest_after!r} "
                     f"(was {digest!r}); state/backups holds {left}")
        exact = vdata.get("counts") == want and core == want
        r.check("verify_counts_the_records_exactly", exact,
                f"backup verify --json counted {want}, the live store's records at the backup"
                if exact
                else f"backup verify --json counted {vdata.get('counts')!r}; the live store held "
                     f"{core} at the backup; expected {want}")
        answered = {"turn": ["completed", 1], "inbound": 1, "sends": ["receipt"]}
        holds = snap.get("integrity") == ["ok"] and snap.get("journals") == journals \
            and journals.get(key) == answered and snap.get("counts") == live
        r.check("copy_holds_the_turn_and_records", holds,
                "Python's sqlite3 opened the copy read-only: integrity ok, the friend's turn "
                f"completed with its message and its answer's receipt, and {live} records, as "
                "the live store had them" if holds
                else f"the copy read as {json.dumps(snap)[:600]}; the live store had journals "
                     f"{json.dumps(journals)} and counts {live}")
        problems = rdata.get("problems")
        flagged = page is not None and refused["exit"] == DOCTOR_FINDINGS_EXIT \
            and rdata.get("ok") is False and isinstance(problems, list) and bool(problems) \
            and beside == [damaged.name]
        r.check("verify_flags_a_damaged_copy", flagged,
                f"a copy with the page holding the habit (page {page}) overwritten failed "
                f"backup verify --json with exit {DOCTOR_FINDINGS_EXIT}: "
                f"{str(problems[0])[:160]!r}, writing nothing beside it" if flagged
                else f"backup verify --json on a copy with page {page} overwritten exited "
                     f"{refused['exit']} with {json.dumps(rdata)[:500]}; its folder holds {beside}")
        leaked = shown_secrets(transcript, secrets)
        r.check("no_secret_shown", not leaked,
                f"none of the {len(runs)} owner commands showed any of the world's "
                f"{len(secrets)} secrets" if not leaked
                else f"the owner's commands showed {', '.join(leaked)} (see logs/ouro-v2-cli.log)")
    return r


def scenario_z(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("Z", TITLES["Z"])
    ask, second = "Am I free on Friday?", "For lunch, I mean."
    # The first message pauses in the middle of its sentence.
    note = ["I'll look at your week ", "and tell you ", "what is free."]
    answer = ["Friday is open ", "until two, ", "so lunch works."]
    reply = "Noted: lunch it is."
    listed = "notes/week.md"
    with World("Z", ctx, extra_senses=(TEAMS_SENSE,)) as w:
        looked = threading.Event()
        w.model.add_rule("ask", when_user_ends_with(ask), Reply(
            chunks=note, chunk_delay_s=1.5, tool_name="write_file",
            tool_args={"path": listed, "content": "- Friday: free until 14:00\n"}))
        w.model.add_rule("looked", when_tool_returned(), Reply(
            chunks=answer, chunk_delay_s=1.5, hold=looked))
        w.model.add_rule("second", when_user_ends_with(second), Reply(text=reply))
        w.start_daemon()
        w.start_teams_sense()
        started = time.monotonic()
        status = w.deliver_teams("lz-1", ask)
        # The words before the tool call are a finished message while the tool's result is read.
        # They finish before the model is asked again: a second message sent then would join that
        # step, and the model would answer it instead of the result.
        said = wait_until(lambda: w.teams.on_screen()[1:] == [("agent", "".join(note), False)]
                          and w.model.requests_where(when_tool_returned()), 30)
        at_tool = w.teams.on_screen()
        w.deliver_teams("lz-2", second)
        above = w.teams.on_screen()
        looked.set()
        whole = "".join(answer)
        done = wait_until(lambda: [m[1:] for m in w.teams.on_screen()[3:]]
                          == [(whole, False), (reply, False)], 45)
        seconds = round(time.monotonic() - started, 1) if done else None
        time.sleep(GRACE_SECONDS)
        chat = w.teams.on_screen()
        with w.teams.lock:
            messages = [m for m in w.teams.chat if m.author == "agent"]
            swapped = [m.seen for m in messages if not all(
                after.startswith(before) for before, after in zip(m.seen, m.seen[1:]))]
            steps = [m.seen for m in messages]
            calls = list(w.teams.calls)
            refused = list(w.teams.refused)
        edits = [c for c in calls if c["method"] == "PUT"]
        threaded = [c["path"] for c in calls if not c["path"].endswith("/activities")]
        r.metrics.update({
            "webhook_status": status, "seconds_to_last_word": seconds,
            "person_sees": chat, "each_message_as_it_was_written": steps,
            "refused": refused, "calls": len(calls),
        })
        r.check("words_before_the_tool_are_finished", said,
                "the words before the tool call were a whole, closed message while it ran" if said
                else f"while the tool ran the chat was {at_tool!r}")
        r.check("answer_lands_below_what_the_person_wrote_since",
                done and len(above) == 3 and chat[:3] == above,
                f"the chat ended as {chat!r}; when the second message went out it was {above!r}")
        r.check("written_live", len(steps) >= 2 and all(len(set(s)) >= 3 for s in steps[:2]),
                f"each message as it was written: {steps!r}")
        r.check("nothing_on_screen_changes", not swapped and not edits,
                "every message only ever grew, with no edits" if not swapped and not edits
                else f"rewritten: {swapped!r}; edits: {len(edits)}")
        r.check("nothing_left_half_written", not any(m[2] for m in chat),
                f"messages still open: {[m[1] for m in chat if m[2]]!r}")
        r.check("teams_refused_nothing", not refused, f"refusals: {refused!r}")
        r.check("answers_stay_in_the_chat", not threaded, f"posts outside the chat: {threaded!r}")
    return r


def scenario_aa(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("AA", TITLES["AA"])
    other = "+12025550174"
    group = {"guid": "iMessage;+;lived-in-picnic",
             "participants": [{"address": FRIEND_HANDLE}, {"address": other}]}
    stranger = "Can somebody bring plates to the picnic?"
    listening = "Jo, I have the plates covered."
    reason = "Alex is talking to Jo"
    limit = "Please never phone me on the train."
    ask, answer = "Which bag has the plates?", "The green bag."
    owner_ask = "What should I pack for the picnic?"
    with World("AA", ctx) as w:
        w.set_agent_setting("desk", False)
        w.set_agent_setting("autoUpdate", False)
        w.bb.chats[group["guid"]] = group
        folder = w.bundle / "friends" / "_impressions"
        folder.mkdir()
        (folder / f"{FRIEND_ID}.json").write_text(json.dumps([{
            "id": "picnic-limit", "about": {"person": FRIEND_ID}, "saidBy": FRIEND_ID,
            "kind": "limit", "basis": "stated", "text": limit,
        }]), encoding="utf-8")
        w.model.add_rule("listen", when_user_ends_with(listening),
                         Reply(tool_name="rest", tool_args={"reason": reason}))
        w.model.add_rule("bag", when_user_ends_with(ask), Reply(text=answer))
        w.model.add_rule("pack", when_user_ends_with(owner_ask), Reply(text="Bring cups."))
        w.start()

        # A rejected webhook or a disconnected sense must not look like a quiet stranger.
        first = friend_message("li-aa-1", stranger)
        first.update(handle={"address": other}, chats=[group])
        posted = w.webhook_answer({"type": "new-message", "data": first})
        key = imessage_turn_key(first["guid"])
        settled = w.wait_turn_settled(key)
        held = w.db_rows("SELECT status FROM side_effect_journal WHERE idempotency_key = ?",
                         (f"stranger:{key}",))
        calls = reply_calls(w.bb.snapshot()["calls"])
        r.check("stranger_held", posted == (200, "ok") and settled and held == [("receipt",)],
                f"webhook {posted}, settled {settled}, stranger receipts {held}")
        r.check("stranger_starts_no_turn", not w.model.requests and not calls,
                f"{len(w.model.requests)} model requests, {len(calls)} reply or typing calls")

        second = friend_message("li-aa-2", listening)
        second["chats"] = [group]
        status = w.webhook_answer({"type": "new-message", "data": second})
        key = imessage_turn_key(second["guid"])
        settled = w.wait_turn_settled(key)
        heard = w.model.requests_where(when_user_ends_with(listening))
        context = turn_context_block(heard[0].final_text()) if heard else None
        people = evidence_line(context, "participants") or ""
        r.check("group_and_sender", status == (200, "ok") and len(heard) == 1
                and evidence_line(context, "chat") == "group" and FRIEND_NAME in people
                and other in people and FRIEND_ID in (evidence_line(context, "sender") or ""),
                f"webhook {status}, {len(heard)} requests, participants {people!r}")
        leaked = [name for name, word in (("stranger's message", stranger), ("limit", limit))
                  if any(word in text for q in heard for text in q.all_texts())]
        r.check("mixed_group_keeps_private_words_out", heard and not leaked,
                f"{len(heard)} group requests; private words found: {leaked}")
        rests = w.db_rows("SELECT receipt FROM side_effect_journal WHERE idempotency_key = ? "
                          "AND status = 'receipt'", (f"rest:{key}",))
        sent = chat_writes(w.bb.snapshot()["calls"])
        r.check("listening_sends_nothing", settled and len(rests) == 1
                and json.loads(rests[0][0]).get("reason") == reason and not sent,
                f"settled {settled}, {len(rests)} rest receipts, {len(sent)} message calls")

        w.deliver("li-aa-3", ask)
        replied = w.wait_turn_settled(imessage_turn_key("li-aa-3"))
        direct = w.model.requests_where(when_user_ends_with(ask))
        status, _ = w.control("POST", "/v1/conversations/cli/messages", {
            "message": owner_ask, "trust": "family"}, timeout=60)
        terminal = w.model.requests_where(when_user_ends_with(owner_ask))
        calls = w.bb.snapshot()["calls"]
        r.check("only_the_private_chat_gets_an_answer", replied and only_direct_answers(calls, [answer]),
                f"private turn settled {replied}; all messages and reactions: {chat_writes(calls)!r}")
        seen = {"iMessage": told_in_context(direct, limit), "CLI": told_in_context(terminal, limit)}
        r.check("limit_in_both_family_turns", status == 200 and all(seen.values()),
                f"CLI status {status}; limit in current context: {seen}")
    return r


def scenario_ab(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("AB", TITLES["AB"])
    zone = "Asia/Kathmandu"
    pin = "[shared location: 12.3456,-65.4321]"
    link = "Let's meet here: https://example.test/garden"
    correction = "Change of plan: https://example.test/museum"
    answers = ["I see your pin.", "See you at the garden.", "The museum it is."]
    with World("AB", ctx) as w:
        w.set_agent_setting("desk", False)
        w.set_agent_setting("autoUpdate", False)
        rhythms = w.bundle / "friends" / "_rhythms"
        rhythms.mkdir()
        (rhythms / f"{FRIEND_ID}.json").write_text(json.dumps({
            "schemaVersion": 1, "friendId": FRIEND_ID, "timeZone": zone, "timeZoneBasis": "stated",
        }), encoding="utf-8")
        for text, answer in zip((pin, link, correction), answers):
            w.model.add_rule(text, when_user_ends_with(text), Reply(text=answer))
        w.start()
        # Send time and arrival time differ: Alex's next turn should say hours, not "just now".
        data = shared_pin("li-ab-1")
        data["dateCreated"] -= 3 * 60 * 60 * 1000
        posted = w.webhook_answer({"type": "new-message", "data": data})
        settled = w.wait_chat_settled(imessage_turn_key(data["guid"]))
        pins = w.model.requests_where(when_user_ends_with(pin))
        r.check("shared_place", posted == (200, "ok") and settled and len(pins) == 1,
                f"webhook {posted}, settled {settled}, {len(pins)} turns with coordinates")

        guid = "li-ab-2"
        start = time.time()
        w.deliver(guid, link)
        settled = w.wait_chat_settled(imessage_turn_key(guid))
        end = time.time()
        links = w.model.requests_where(when_user_ends_with(link))
        context = turn_context_block(links[0].final_text()) if links else None
        local = evidence_line(context, "local_time")
        previous = evidence_line(context, "previous_message")
        r.check("link_reached_model", settled and len(links) == 1,
                f"settled {settled}, {len(links)} requests ending in the link")
        r.check("senders_clock", shows_friend_time(local, zone, start, end),
                f"Alex's time in {zone}: {local!r}")
        r.check("previous_message_uses_send_time", previous == f"{FRIEND_NAME} last wrote 3h ago",
                f"the pin was sent three hours before the link; previous_message: {previous!r}")

        edited_at = int(time.time() * 1000)
        edit = {"type": "updated-message", "data": {
            **w.webhooks[guid]["data"], "text": correction, "dateEdited": edited_at}}
        changed = w.webhook_answer(edit)
        repeated = w.webhook_answer(edit)
        settled = w.wait_turn_settled(f"imessage:imessage:bb:edit:{guid}:{edited_at}")
        edits = w.model.requests_where(when_user_ends_with(correction))
        marked = len(edits) == 1 and f"[message {guid}, edited]" in edits[0].final_text()
        r.check("edit_once", changed == (200, "ok") and repeated == (200, "duplicate")
                and settled and marked,
                f"edit {changed}, repeat {repeated}, settled {settled}, "
                f"{len(edits)} corrections, marked as an edit of {guid}: {marked}")
        seen = [b.text for b in w.bb.snapshot_bubbles() if b.sender == "agent"]
        calls = w.bb.snapshot()["calls"]
        r.check("answers_in_order", seen == answers and only_direct_answers(calls, answers),
                f"bubbles {seen!r}; writes {chat_writes(calls)!r}")
    return r


def scenario_ac(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("AC", TITLES["AC"])
    tickets, thanks = "I got the tickets!", "Thank you!"
    question, answer = "Where shall we meet?", "By the north gate."
    thought = "Private thought: check the seating plan."
    first, second = "li-ac-tickets", "li-ac-meeting"
    with World("AC", ctx) as w:
        w.set_agent_setting("desk", False)
        w.set_agent_setting("autoUpdate", False)
        w.model.add_rule("thanks", when_user_ends_with(tickets), Reply(thinking=thought, text=thanks))
        w.model.add_rule("meet", when_user_ends_with(question), Reply(
            tool_name="send_message", tool_args={"sense": "imessage", "conversation_id": CHAT_GUID,
                                                 "text": answer, "in_reply_to": second}))
        w.model.add_rule("heart", when_tool_returns('"delivered"'), Reply(
            tool_name="rest", tool_args={"reason": "Answered in the thread", "react": "heart",
                                         "react_to": first}))
        w.start()
        w.deliver(first, tickets)
        opened = w.wait_chat_settled(imessage_turn_key(first))
        w.deliver(second, question, thread_originator=first)
        settled = w.wait_turn_settled(imessage_turn_key(second))
        requests = w.model.requests_where(when_user_ends_with(tickets))
        thought_sent = len(requests) == 1 and thought.encode() in requests[0].streamed
        questions = w.model.requests_where(when_user_ends_with(question))
        addressed = len(questions) == 1 and has_reply_targets(questions[0], first, second)
        r.check("both_targets_reached_model", addressed,
                f"{len(questions)} questions; address for {second} and quote of {first}: {addressed}")
        results = w.model.requests_where(when_tool_returns('"delivered"'))
        delivered = len(results) == 1 and _tool_result(results[0].final_text()).get("delivered") is True
        sent = chat_writes(w.bb.snapshot()["calls"])
        texts = [write for write in sent if write[0] == "text"]
        reactions = [write for write in sent if write[0] == "react"]
        r.check("answer_in_thread", opened and settled and delivered
                and texts == [("text", CHAT_GUID, None, thanks, 200),
                              ("text", CHAT_GUID, second, answer, 200)],
                f"turns settled: {opened}, {settled}; send receipt {delivered}; texts {texts!r}")
        receipts = w.db_rows("SELECT status FROM side_effect_journal WHERE idempotency_key = ?",
                             (f"reaction:{imessage_turn_key(second)}",))
        r.check("heart_on_original", reactions == [("react", CHAT_GUID, first, "love", 200)]
                and receipts == [("receipt",)], f"tapbacks: {reactions!r}; receipts: {receipts!r}")
        # Check every write: even a momentary leak that a later edit hid is a failure.
        r.check("thinking_and_tool_traffic_stay_private", thought_sent
                and len(sent) == 3 and thought not in json.dumps(sent)
                and [b.text for b in w.bb.snapshot_bubbles() if b.sender == "agent"] == [thanks, answer],
                f"model streamed thinking: {thought_sent}; writes: {[write[0] for write in sent]}")
    return r


def scenario_ad(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("AD", TITLES["AD"])
    ask = "Check the show times for Saturday."
    follow_ups = ["Make that Friday instead.", "Only after seven, please."]
    note = "Friday: 6 and 8. Saturday: 5 and 9."
    answer = "The Friday show at eight works."
    ids = ["li-ad-show", "li-ad-day", "li-ad-time"]
    keys = [imessage_turn_key(guid) for guid in ids]
    with World("AD", ctx) as w:
        w.set_agent_setting("desk", False)
        w.set_agent_setting("autoUpdate", False)
        (w.bundle / "notes").mkdir(exist_ok=True)
        (w.bundle / "notes" / "shows.md").write_text(note, encoding="utf-8")
        release, word_hold = threading.Event(), threading.Event()
        # A slow machine may ask for a first word too; the answer is to go out alone.
        w.model.add_rule("word", when_asked_for_a_word, Reply(text="MORE: Looking.", hold=word_hold))
        w.model.add_rule("look", when_user_ends_with(ask), Reply(
            tool_name="read_file", tool_args={"path": "notes/shows.md"}, hold=release))
        w.model.add_rule("answer", lambda _: True, Reply(text=answer))
        w.start()
        try:
            w.deliver(ids[0], ask)
            started = wait_until(lambda: w.model.asked(ask), HOLD_LIMIT_SECONDS)
            statuses = [w.deliver(guid, text) for guid, text in zip(ids[1:], follow_ups)]
            running = w.turn_status(keys[0])
            first = w.model.requests_where(lambda q: not when_asked_for_a_word(q))
            held = len(first) == 1 and not first[0].answered
        finally:
            release.set()
        r.check("both_arrived_mid_step", started and held and running == "running"
                and statuses == [200, 200],
                f"first request held {held}, turn {running}, webhook statuses {statuses}")
        settled = wait_until(lambda: all(w.turn_status(k) == "completed" for k in keys),
                             SETTLE_SECONDS)
        word_hold.set()
        requests = w.model.requests_where(lambda q: not when_asked_for_a_word(q))
        # Words that come while a first word is being written may let the step beside it go.
        results = [note, None] if w.model.requests_where(when_asked_for_a_word) else [note]
        r.check("next_step_heard_both_in_order", len(requests) == 2
                and any(heard_at_next_step(requests[1], result, follow_ups) for result in results),
                f"model calls: {[q.rule for q in requests]}, next message: "
                + (repr(requests[1].final_text()[:400]) if len(requests) > 1 else "missing"))
        seen = [b.text for b in w.bb.snapshot_bubbles() if b.sender == "agent"]
        calls = w.bb.snapshot()["calls"]
        r.check("one_answer_settles_all_three", settled and seen == [answer]
                and only_direct_answers(calls, [answer]),
                f"settled {settled}, bubbles {seen!r}; writes {chat_writes(calls)!r}")
    return r


def scenario_ae(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("AE", TITLES["AE"])
    ask, second = "Sort the photo archive by year, please.", "what time's the van?"
    note = "The van comes at 15:40."
    on_it = "On it. You'll hear from me when they're sorted."
    result = "SORTED-412"
    last = "The photo archive is sorted: 412 photos."
    to = {"sense": "imessage", "conversation_id": CHAT_GUID}
    in_job = "This job was handed to you from a conversation."
    keys = [imessage_turn_key(guid) for guid in ("li-ae-1", "li-ae-2")]
    with World("AE", ctx) as w:
        (w.bundle / "notes").mkdir(exist_ok=True)
        (w.bundle / "notes" / "van.md").write_text(note + "\n")
        began, sorted_ = w.root / "began", w.root / "sorted"
        w.model.add_rule("job", when_user_says(in_job), Reply(tool_name="shell", tool_args={
            "command": f"touch '{began}'; while [ ! -e '{sorted_}' ]; do sleep 0.2; done; "
                       f"echo {result}", "timeout_ms": 600_000}))
        # Whether their question means the job should wait (`ouro-daemon`'s `wait_check`).
        w.model.add_rule("wait-check", when_user_says('"they_just_wrote"'), Reply(text="GO_ON"))
        w.model.add_rule("job-done", when_tool_returns(result), Reply(text="412 photos sorted."))
        w.model.add_rule("news", when_user_says("A job you handed off is over"), Reply(
            tool_name="send_message", tool_args={**to, "text": last}))
        w.model.add_rule("told", when_tool_returns('"delivered"'), Reply(text="Told them."))
        w.model.add_rule("ask", when_user_ends_with(ask), Reply(tool_name="hand_off", tool_args={
            "job": "Sort the photo archive by year.", "done_when": "Every photo is in its year.",
            "words": ask, "answer_to": to}))
        w.model.add_rule("handed", when_tool_returns('"handed_off"'), Reply(text=on_it))
        w.model.add_rule("van", when_user_ends_with(second), Reply(
            tool_name="read_file", tool_args={"path": "notes/van.md"}))
        w.model.add_rule("noted", when_tool_returns(note), Reply(text=note))
        w.start()
        try:
            w.deliver("li-ae-1", ask)
            acknowledged = w.wait_reply("li-ae-1", on_it, 30)
            working = wait_until(began.exists, 45) and w.wait_chat_settled(keys[0])
            w.deliver("li-ae-2", second)
            wrote = time.monotonic()
            heard = wait_until(lambda: w.bb.agent_bubbles_with(note), ANSWER_WHILE_WORKING_SECONDS)
            seconds = round(time.monotonic() - wrote, 1) if heard else None
            settled = w.wait_turn_settled(keys[1])
            still = began.exists() and not w.model.requests_where(lambda q: q.rule == "job-done")
        finally:
            sorted_.touch()
        done = wait_until(lambda: w.bb.agent_bubbles_with(last), 45)
        time.sleep(GRACE_SECONDS)
        rules = [q.rule for q in w.model.requests_where(lambda _: True)]
        sees = [b.text for b in w.bb.snapshot_bubbles() if b.sender == "agent"]
        offered = [q.sent().get("tools", "") for q in w.model.requests_where(
            lambda q: q.rule in ("ask", "van"))]
        r.metrics.update({"seconds_to_answer": seconds, "person_sees": sees, "model_calls": rules})
        r.check("the_job_works_on_its_own", acknowledged and working and still,
                f"acknowledged {acknowledged}, its command running with the chat's turn over "
                f"{working}, still running once they had their answer {still}")
        r.check("answered_in_seconds", heard and settled,
                f"the answer came after {seconds}s, and its turn settled {settled}" if heard
                else f"no answer in {ANSWER_WHILE_WORKING_SECONDS:g}s")
        held = [sorted(name for name in ("hand_off", "shell") if f'"{name}"' in tools)
                for tools in offered]
        r.check("the_chat_holds_no_work", held == [["hand_off"], ["hand_off"]],
                f"of hand_off and shell, the chat's two turns held {held}")
        r.check("the_result_is_told_once", done and sees == [on_it, note, last],
                f"they saw {sees!r}")
        r.check("asked_once_if_it_should_wait", rules.count("wait-check") == 1,
                f"the model calls were {rules!r}")
    return r


def scenario_af(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("AF", TITLES["AF"])
    # #3800, 2026-12-29: 70 calls exceeds the production 50-repeat stop; the last reply
    # terminates a broken build without allowing that fallback to count as a successful stop.
    # 120 useful calls exceed both that boundary and the 100-step cap this product once had
    # (removed in 8e073b8e53), so putting that cap back fails the last check.
    calls = 70
    useful_calls = 120
    # #3800, 2026-12-29: allow 120 s a turn on a busy runner; a measured
    # restored control exceeded the usual 20 s. This is a test deadline, not a runtime cap.
    deadline = 120.0
    reason = "50 calls in a row repeated earlier ones and got the same results"
    with World("AF", ctx) as w:
        w.set_agent_setting("desk", False)
        w.set_agent_setting("autoUpdate", False)
        notes = w.bundle / "notes"
        notes.mkdir(exist_ok=True)
        (notes / "unchanged.md").write_text("The report is unchanged.", encoding="utf-8")
        evolving = notes / "evolving.md"
        evolving.write_text("Report revision 0.", encoding="utf-8")
        loop_ask = "Check the unchanged report."
        useful_ask = "Check each new revision of the evolving report."
        loop_match = lambda q: when_user_ends_with(loop_ask)(q) \
            or when_tool_returns("The report is unchanged.")(q)
        w.model.add_sequence("unchanged", loop_match, [
            Reply(tool_name="read_file", tool_args={"path": "notes/unchanged.md"})
            for _ in range(calls)
        ] + [Reply(tool_name="rest", tool_args={"reason": "Synthetic loop fallback reached."})])

        revision = 0

        def useful_match(q: ModelRequest) -> bool:
            nonlocal revision
            if not (when_user_ends_with(useful_ask)(q)
                    or when_tool_returns("Report revision ")(q)):
                return False
            revision += 1
            evolving.write_text(f"Report revision {revision}.", encoding="utf-8")
            return True

        w.model.add_sequence("evolving", useful_match, [
            Reply(tool_name="read_file", tool_args={"path": "notes/evolving.md"})
            for _ in range(useful_calls)
        ] + [Reply(tool_name="rest", tool_args={"reason": "Every new revision checked."})])
        w.start_daemon()
        pid = w.daemon.pid if w.daemon is not None else None

        def drive(session: str, ask: str, key: str) -> Tuple[TurnStream, bool]:
            stream = w.stream_turn({"session": session, "message": ask, "inbound_key": key},
                                   timeout=deadline)
            closed = stream.wait_closed(deadline)
            if not closed:
                w.control("POST", f"/v1/turns/{session}/cancel", {}, timeout=5)
                stream.wait_closed(5)
            return stream, closed

        loop, loop_closed = drive("cli:li-af-loop", loop_ask, "li-af-loop")
        repeated = w.model.requests_where(lambda q: q.rule.startswith("unchanged["))
        warning = "[same call 3 times this turn; the result has not changed since the last one]"
        warning_seen = any(q.final_role() == "tool" and warning in q.final_text()
                           for q in repeated)
        loop_last = loop.last()
        loop_data = loop_last.data if loop_last and isinstance(loop_last.data, dict) else {}
        loop_row = w.turn("li-af-loop")
        r.check("model_sees_repeated_call_warning", warning_seen,
                f"{len(repeated)} model calls; third-call warning in a tool result: {warning_seen}")
        loop_summary = {k: loop_data.get(k) for k in ("status", "text", "id", "session")}
        stopped = loop_closed and loop.status == 200 and loop_last is not None \
            and loop_last.name == "done" and loop_data.get("status") == "loop_broken" \
            and loop_data.get("text") == reason and loop_data.get("id") == "li-af-loop" \
            and loop_data.get("session") == "cli:li-af-loop" and len(repeated) == 51 \
            and loop_row == {"status": "completed", "attempts": 1} \
            and len(loop.named("done")) == 1 and not loop.named("error")
        r.check("unchanged_work_stops_without_fallback", stopped,
                f"stream closed {loop_closed}; last event "
                f"{loop_last.name if loop_last else None}: {loop_summary}; "
                f"{len(repeated)} model calls; journal {loop_row}")

        useful, useful_closed = drive("cli:li-af-useful", useful_ask, "li-af-useful")
        continued = w.model.requests_where(lambda q: q.rule.startswith("evolving["))
        seen = [q.final_text() for q in continued if q.final_role() == "tool"]
        all_revisions = len(seen) == useful_calls and all(
            f"Report revision {n}." in text for n, text in enumerate(seen, 1))
        useful_row = w.turn("li-af-useful")
        useful_last = useful.last()
        useful_data = useful_last.data if useful_last \
            and isinstance(useful_last.data, dict) else {}
        same = w.daemon is not None and w.daemon.poll() is None and w.daemon.pid == pid
        r.check("changing_results_keep_going_without_a_step_cap",
                useful_closed and useful.status == 200 and all_revisions
                and len(continued) == useful_calls + 1 and len(useful.named("done")) == 1
                and useful_last is not None and useful_last.name == "done"
                and useful_data.get("status") == "completed"
                and useful_data.get("id") == "li-af-useful"
                and useful_data.get("session") == "cli:li-af-useful"
                and not useful.named("error")
                and useful_row == {"status": "completed", "attempts": 1} and same,
                f"{len(continued)} model calls; {len(seen)} tool results, all revisions "
                f"read in order: {all_revisions}; stream closed {useful_closed}; "
                f"events {[e.name for e in useful.snapshot()][-3:]}; journal {useful_row}; "
                f"terminal status {useful_data.get('status')}; "
                f"same daemon {same}")
        r.metrics.update({"unchanged_model_calls": len(repeated),
                          "useful_model_calls": len(continued),
                          "useful_tool_results": len(seen),
                          "loop_last_event": loop_summary,
                          "useful_terminal_status": useful_data.get("status"),
                          "journal": {"loop": loop_row, "useful": useful_row}})
    return r


def scenario_ag(ctx: Context) -> ScenarioResult:
    return update_mid_turn("AG", ctx, World.install_release_before)


def scenario_ai(ctx: Context) -> ScenarioResult:
    return update_mid_turn("AI", ctx, World.install_this_build)


def update_mid_turn(sid: str, ctx: Context, install: Callable[[World], str]) -> ScenarioResult:
    """This build replaces the one `install` put there, in the middle of two turns.

    AG starts on the newest release, as people do, so what it tries changes with every release. AI
    starts on this build, as AG will once this is released: what would break AG then fails AI now.
    A change to what a restart does to running turns can need both answers. Then AI expects the new
    one, and AG takes either, since the release it starts on becomes the new one within minutes."""
    r = ScenarioResult(sid, TITLES[sid])
    ask, answer = "Is the ferry on Sunday running?", "Yes, the Sunday ferry leaves at 10:15."
    work, worked = "Tidy the download folder.", "The folder is tidy now."
    late, late_answer = "And is there parking at the pier?", "Yes, the pier car park opens at 9."
    note, cut_off = "Sunday ferry: 10:15.", "it may or may not have finished"
    tidied = "9 old downloads removed"
    keys = [imessage_turn_key("li-ag-1"), "lived-in-ag-work"]
    hold = threading.Event()
    with World(sid, ctx) as w:
        (w.bundle / "notes").mkdir(exist_ok=True)
        (w.bundle / "notes" / "ferry.md").write_text(note + "\n")
        # The command ends once `finish` exists, which is only after the new daemon is up.
        ran, finish = w.root / "ran", w.root / "finish"

        def runs() -> int:
            return len(ran.read_text().splitlines()) if ran.exists() else 0

        def asked(rule: str) -> int:
            return len(w.model.requests_where(lambda q: q.rule == rule))

        def about(question: str, *seen: str) -> Callable[[ModelRequest], bool]:
            """A request of the turn that `question` opened, whose texts hold each of `seen`. The
            harness adds messages of its own after it, such as how long the friend has waited."""
            def matches(q: ModelRequest) -> bool:
                asks = [text.rstrip() for text, message in zip(q.all_texts(), q.messages)
                        if message.get("role") == "user"]
                last = next((text for text in reversed(asks)
                             if text.endswith((ask, work, late))), "")
                return last.endswith(question) and all(
                    any(part in text for text in q.all_texts()) for part in seen)
            return matches

        w.model.add_rule("cut-off", about(work, cut_off), Reply(text=worked))
        w.model.add_rule("tidied", about(work, tidied), Reply(text=worked))
        w.model.add_rule("tidy", about(work), Reply(tool_name="shell", tool_args={
            "command": f"echo ran >> '{ran}'; until [ -s '{finish}' ]; do sleep 0.2; done; "
                       f"cat '{finish}'", "timeout_ms": 600_000}))
        w.model.add_rule("parking", about(late), Reply(text=late_answer))
        w.model.add_rule("noted", about(ask, note), Reply(
            text=answer, hold=hold, hold_s=2 * START_SECONDS))
        w.model.add_rule("ferry", about(ask), Reply(
            tool_name="read_file", tool_args={"path": "notes/ferry.md"}))
        w.bb.history = []
        before = install(w)
        try:
            w.start()
            old = w.control("GET", "/v1/status")[1]["engine"]["commit"]
            # The sense notes its place in the message list 10 s after its first start ever, and
            # reads on from there after each later one.
            if not wait_until((w.staging_dir / "catch-up.json").exists, 45):
                raise HarnessError("sense-imessage never noted its place in the message list")
            w.stage_this_build()
            # One turn is inside a command; the other has done a step and waits for the model.
            w.stream_turn({"session": STREAM_SESSION, "message": work, "inbound_key": keys[1],
                           "trust": "family"})
            mid_turn = wait_until(runs, 45)
            w.deliver("li-ag-1", ask)
            mid_turn = wait_until(lambda: asked("noted"), 25) and mid_turn
            at_swap = [w.turn_status(key) for key in keys]
            swapped = time.monotonic()
            w.install_staged()
            # The update restarts the daemon first, and the senses once it answers. launchd ends
            # it with a signal, whatever it runs.
            w.stop_daemon()
            refused = w.deliver("li-ag-2", late)
            # Messages lists it only once the sense is back, so that it never joins the turn before.
            row = w.bb.history.pop()
            w.start_daemon()
            back = round(time.monotonic() - swapped, 1)
            new = w.control("GET", "/v1/status")[1]["engine"]["commit"]
            w.stop_sense()
            w.start_sense()
        finally:
            hold.set()
            finish.write_text(tidied + "\n")
        settled = [w.wait_turn_settled(key, 60) for key in keys]
        w.bb.history.append(row)
        caught_up = wait_until(lambda: w.bb.agent_bubbles_with(late_answer), 45)
        time.sleep(GRACE_SECONDS)
        turns = [w.turn(key) for key in keys]
        sees = [b.text for b in w.bb.snapshot_bubbles() if b.sender == "agent"]
        code, doctor, _ = w.run_cli("doctor", "--json")
        work_line = next((line for line in (doctor or {}).get("data", {}).get("lines", [])
                          if line.get("area") == "work"), None)
        r.metrics.update({"build_before": before, "commits": [old, new], "turns": turns,
                          "seconds_without_a_daemon": back, "late_message_status": refused,
                          "work_line": work_line})
        this = describe_build(ctx.bin_dir)["ouro-v2"].get("version", "")
        r.check("replaced_mid_turn", mid_turn and at_swap == ["running", "running"] and new and new in this,
                f"turns {at_swap} when {before} ({old[:12]}) was replaced by {new[:12]} ({this})")
        r.check("both_turns_go_on", settled == [True, True] and all(
            turn == {"status": "completed", "attempts": 2} for turn in turns),
                f"after the update the turns were {turns}")
        steps = [asked("ferry"), runs(), asked("tidied"), asked("cut-off")]
        r.check("no_step_runs_twice", steps[:2] == [1, 1] and steps[2] > 0 and steps[3] == 0,
                f"the model chose the first turn's look-up {steps[0]} time(s), the second's "
                f"command ran {steps[1]} time(s), and the model got what it printed after the "
                f"update {steps[2]} time(s) and was told {steps[3]} time(s) that it may or may "
                "not have finished")
        r.check("each_answered_once", refused == 503 and caught_up
                and sees == [answer, late_answer],
                f"the friend saw {sees!r}, the second to a message that sense-imessage answered "
                f"with HTTP {refused} while no daemon ran")
        r.check("doctor_finds_no_lost_work", work_line is not None and work_line.get("ok") is True,
                f"doctor's work line says {work_line}")
    return r


class WebSocket:
    """An app's connection to `sense-ahp`: just enough of RFC 6455 to ask and hear."""

    def __init__(self, port: int) -> None:
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=10)
        self.sock.sendall((f"GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\n"
                           "Connection: Upgrade\r\nSec-WebSocket-Version: 13\r\n"
                           "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n").encode())
        self.stream = self.sock.makefile("rb")
        status = self.stream.readline()
        if b" 101 " not in status:
            raise HarnessError(f"sense-ahp refused a WebSocket: {status!r}")
        while self.stream.readline().strip():
            pass
        self.asked = 0

    def answers(self) -> bool:
        """Whether a ping sent now on this connection is answered on it."""
        self.asked += 1
        text = json.dumps({"jsonrpc": "2.0", "id": self.asked, "method": "ping"}).encode()
        try:
            # A client masks what it sends; a mask of zeros leaves it readable.
            self.sock.sendall(bytes([0x81, 0x80 | len(text)]) + bytes(4) + text)
            while True:
                head = self.stream.read(2)
                if len(head) < 2 or head[0] & 0x0F == 8:
                    return False
                size = head[1] & 0x7F
                if size > 125:
                    size = int.from_bytes(self.stream.read(2 if size == 126 else 8), "big")
                body = self.stream.read(size)
                if head[0] & 0x0F == 1 and json.loads(body).get("id") == self.asked:
                    return True
        except OSError:
            return False

    def close(self) -> None:
        self.stream.close()
        self.sock.close()


class StandInLaunchd:
    """`launchctl`, `plutil` and `id` for one world, first on the PATH of the `ouro-v2 restart` it
    runs, and of nothing else. Its jobs are the world's own processes, so no job of this machine is
    ever touched. `while_down` runs once the daemon has gone and before the next one starts."""

    DAEMON = f"bot.ouro.v2.{AGENT_NAME}"

    def __init__(self, world: World) -> None:
        self.world = world
        self.calls: List[str] = []
        self.while_down: Callable[[], None] = lambda: None
        self.error: Optional[BaseException] = None
        self.over = threading.Event()
        self.dir = world.root / "launchd"
        agents = world.home / "Library" / "LaunchAgents"
        # Made by the run, so that it is removed with the rest.
        world._run.mkdir(self.dir)
        agents.mkdir(parents=True)
        tools = {
            # Each call is a file the harness answers with another: an exit code, then the output.
            "launchctl": f"""d='{self.dir}'; echo "$*" > "$d/$$.new"; mv "$d/$$.new" "$d/$$.ask"
while [ ! -e "$d/$$.said" ]; do sleep 0.05; done
read -r code < "$d/$$.said"; tail -n +2 "$d/$$.said"; rm "$d/$$.said"; exit "$code\"""",
            "plutil": 'case "$1" in -convert) exec cat "$5";; *) exit 1;; esac',
            "id": "echo 501",
        }
        for name, body in tools.items():
            path = self.dir / name
            path.write_text(f"#!/bin/sh\n{body}\n")
            path.chmod(0o755)
        self.agents = agents
        self.thread = threading.Thread(target=self._serve, daemon=True)
        self.thread.start()

    def add(self, label: str, command: List[str]) -> None:
        """The job that runs `command`, written now: start its process after this."""
        path = self.agents / f"{label}.plist"
        path.write_text(json.dumps({"Label": label, "ProgramArguments": command}))

    def restart(self) -> Tuple[int, str]:
        """Runs what the restart's own launchd job runs, and says how it ended."""
        w = self.world
        old = (w.descriptor() or {}).get("started_at_ms", 0)
        self.calls = []
        out = subprocess.run(
            [w._bin("ouro-v2"), "restart", "--bundle", str(w.bundle), "--replacing", str(old)],
            env={**w.env, "PATH": f"{self.dir}{os.pathsep}{w.env.get('PATH', '')}"},
            stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=180)
        if self.error is not None:
            raise self.error
        return out.returncode, out.stdout + out.stderr

    def reloaded(self) -> List[str]:
        """The jobs the last restart took down, by label."""
        return [c.rsplit("/", 1)[1] for c in self.calls if c.startswith("bootout ")]

    def close(self) -> None:
        self.over.set()
        self.thread.join(timeout=10)

    def _serve(self) -> None:
        while not self.over.wait(0.02):
            for ask in self.dir.glob("*.ask"):
                call = ask.read_text().strip()
                ask.unlink()
                self.calls.append(call)
                try:
                    code, said = self._answer(call)
                except BaseException as err:
                    self.error = self.error or err
                    code, said = 1, str(err)
                new = ask.with_suffix(".now")
                new.write_text(f"{code}\n{said}\n")
                new.rename(ask.with_suffix(".said"))

    def _answer(self, call: str) -> Tuple[int, str]:
        w = self.world
        verb, _, rest = call.partition(" ")
        label = rest.rsplit("/", 1)[-1].removesuffix(".plist")
        jobs = {self.DAEMON: ("daemon", w.stop_daemon, w.start_daemon),
                "sense.imessage": ("sense", lambda: w.stop_sense(wait=False), w.start_sense),
                "sense.ahp": ("second", lambda: w.stop_second_sense(wait=False),
                              w.start_second_sense)}
        if label not in jobs:
            return 0, ""
        held, stop, start = jobs[label]
        child = getattr(w, held)
        if verb == "print":
            if child is None:
                return 1, ""
            loaded = "\n\t\t".join(child.command)
            return 0, f"\targuments = {{\n\t\t{loaded}\n\t}}\n\tpid = {child.pid}"
        if verb == "bootout":
            stop()
            if held == "daemon":
                self.while_down()
        elif verb == "bootstrap" and child is None:
            start()
        return 0, ""


def scenario_ah(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("AH", TITLES["AH"])
    ask, answer = "Is the ferry still at four?", "The ferry is still at four, from pier two."
    away_ask, away_answer = "Which pier did you say?", "Pier two, on the north side."
    after_ask, after_answer = "Do I need a ticket?", "Yes, I put yours in your inbox."
    held = threading.Event()
    with World("AH", ctx, extra_senses=(SECOND_SENSE,)) as w:
        for name, asked, said in (("ferry", ask, answer), ("pier", away_ask, away_answer),
                                  ("ticket", after_ask, after_answer)):
            w.model.add_rule(name, when_user_ends_with(asked), Reply(text=said))
        w.bb.history = []
        w.start()
        w.start_second_sense()
        launchd = StandInLaunchd(w)
        for label, child in ((launchd.DAEMON, w.daemon), ("sense.imessage", w.sense),
                             ("sense.ahp", w.second)):
            launchd.add(label, child.command)
        w.stop_sense()
        w.stop_second_sense()
        w.start_sense()
        w.start_second_sense()
        app = WebSocket(int(re.findall(r"listening on ws://127\.0\.0\.1:(\d+)",
                                       w.log_tail("sense-ahp"))[-1]))
        try:
            before = (w.sense.pid, w.second.pid, w.daemon.pid)
            r.check("app_connected", app.answers(), "an app is connected to sense-ahp")

            # The answer to the first message is on its way out as the daemon goes, and the second
            # message comes in while there is none.
            w.bb.hold_sends = held
            w.deliver("li-ah-1", ask)
            sending = wait_until(lambda: w.bb.text_sends_of(answer), 30)
            away: Dict[str, Any] = {}

            def while_down() -> None:
                away["status"] = w.deliver("li-ah-2", away_ask)
                away["app"] = app.answers()
                held.set()

            launchd.while_down = while_down
            code, said = launchd.restart()
            launchd.while_down = lambda: None
            now = (w.sense.pid, w.second.pid, w.daemon.pid)
            r.check("the_daemon_was_restarted", code == 0 and now[2] != before[2],
                    f"`restart` exited {code}: {said.strip()[-300:]}")
            r.check("both_senses_ran_on", now[:2] == before[:2]
                    and launchd.reloaded() == [launchd.DAEMON],
                    f"processes {before} before and {now} after; reloaded {launchd.reloaded()}")
            r.check("the_apps_connection_stayed_open", away.get("app") and app.answers(),
                    "the app's own connection answered while no daemon ran and after the restart")
            # BlueBubbles posts a message once, whatever the answer. The sense finds it by itself,
            # in two looks ten seconds apart.
            answered = wait_until(lambda: w.bb.agent_bubbles_with(away_answer), 60)
            w.deliver("li-ah-3", after_ask)
            later = wait_until(lambda: w.bb.agent_bubbles_with(after_answer), 30)
            time.sleep(GRACE_SECONDS)
            seen = {text: len(w.bb.agent_bubbles_with(text))
                    for text in (answer, away_answer, after_answer)}
            sends = [(s["status"], s["attempts"])
                     for s in w.answer_sends(imessage_turn_key("li-ah-1"))]
            r.check("the_send_under_way_went_out_once", sending and seen[answer] == 1,
                    f"the friend sees it {seen[answer]} time(s); the journal says {sends}")
            r.check("it_is_not_left_open", sends and all(s[0] != "attempted" for s in sends),
                    f"the journal says {sends}")
            away_requests = w.model.requests_where(when_user_ends_with(away_ask))
            r.check("a_message_sent_meanwhile_was_answered_once",
                    away["status"] == 503 and answered and seen[away_answer] == 1
                    and len(away_requests) == 1,
                    f"{seen[away_answer]} answer(s), {len(away_requests)} model run(s), "
                    f"its one webhook got HTTP {away['status']}")
            r.check("a_later_message_was_answered_once", later and seen[after_answer] == 1,
                    f"{seen[after_answer]} answer(s)")

            # Somebody changes a setting of one sense.
            os.utime(w.webhook_secret_file)
            code, said = launchd.restart()
            last = (w.sense.pid, w.second.pid)
            r.check("only_a_sense_with_changed_settings_restarts", code == 0
                    and last[0] != now[0] and last[1] == now[1] and app.answers()
                    and launchd.reloaded() == [launchd.DAEMON, "sense.imessage"],
                    f"`restart` exited {code} and reloaded {launchd.reloaded()}")
            r.metrics.update({"processes": [before, now, last], "answer_sends": sends,
                              "bubbles": seen, "webhook_status_while_down": away["status"]})
        finally:
            held.set()
            launchd.close()
            app.close()
    return r


def scenario_aj(ctx: Context) -> ScenarioResult:
    r = ScenarioResult("AJ", TITLES["AJ"])
    first, first_answer = "Is the bakery open today?", "Yes, until six."
    ask, answer = "Can you order two loaves for Saturday?", "Two loaves are ordered for Saturday."
    key = imessage_turn_key("li-aj-2")
    # A silent request gets one for a first word beside it. Both wait, and either may go on first.
    word = "Asking them now."
    with World("AJ", ctx) as w:
        w.model.add_rule("word", when_asked_for_a_word, Reply(text=f"MORE: {word}"))
        w.model.add_rule("loaves", when_user_ends_with(ask), Reply(text=answer))
        w.model.add_rule("bakery", when_user_ends_with(first), Reply(text=first_answer))
        code, said = w.sign_in(OLD_SIGN_IN)
        if code != 0:
            raise HarnessError(f"`ouro-v2 auth` exited {code}: {said}")
        w.start()
        daemon = w.daemon.pid
        w.deliver("li-aj-1", first)
        before = w.wait_reply("li-aj-1", first_answer) \
            and w.wait_chat_settled(imessage_turn_key("li-aj-1"))

        # GitHub ends the sign-in while the agent runs.
        w.model.revoked = OLD_SIGN_IN
        w.deliver("li-aj-2", ask)

        def waits() -> List[Dict[str, Any]]:
            return w.control("GET", "/v1/status")[1].get("credential_waits") or []

        waited = wait_until(waits, 30)
        # Long enough for an apology, a failure note or a second try that gives up.
        time.sleep(GRACE_SECONDS)
        status = w.control("GET", "/v1/status")[1]
        meanwhile = {"turn": w.turn(key), "sees": w.visible_reply("li-aj-2"),
                     "refusals": w.model.refusals, "waits": waits(),
                     "can_answer": status.get("can_answer"),
                     "reason": (status.get("cannot_answer") or {}).get("reason")}

        # The owner signs in again, and touches nothing else.
        code, said = w.sign_in(NEW_SIGN_IN)
        since = time.monotonic()
        answered = wait_until(lambda: w.bb.agent_bubbles_with(answer), SIGNED_IN_AGAIN_SECONDS)
        took = round(time.monotonic() - since, 1)
        w.wait_chat_settled(key)
        time.sleep(GRACE_SECONDS)
        sees = [b.text for b in w.bb.snapshot_bubbles() if b.sender == "agent"]
        turn, asked = w.turn(key), len(w.model.asked(ask))
        after = w.control("GET", "/v1/status")[1]
        r.metrics.update({"while_refused": meanwhile, "answered_after_s": took, "turn": turn,
                          "auth": said.strip()[:400]})
        r.check("worked_until_it_was_refused", before and meanwhile["refusals"] > 0,
                f"answered with the first sign-in: {before}; then refused "
                f"{meanwhile['refusals']} request(s)")
        r.check("the_message_waits_for_a_sign_in", waited and meanwhile["waits"]
                and meanwhile["turn"] == {"status": "running", "attempts": 1},
                f"while refused the turn was {meanwhile['turn']}, and status listed "
                f"{meanwhile['waits']}")
        r.check("the_friend_is_shown_no_error", sees and sees[0] == first_answer
                and not meanwhile["sees"], f"while refused the friend saw {meanwhile['sees']!r}")
        r.check("the_owner_can_see_why", meanwhile["can_answer"] is False
                and meanwhile["reason"] == "sign_in",
                f"status said can_answer={meanwhile['can_answer']}, reason={meanwhile['reason']}")
        r.check("answered_once_signed_in", code == 0 and answered and w.daemon.pid == daemon
                and w.daemon.poll() is None,
                f"`auth` exited {code}; the same daemon answered: {answered}, after {took}s")
        r.check("answered_exactly_once", asked and sees in (
                [first_answer, answer], [first_answer, word, answer])
                and turn == {"status": "completed", "attempts": 1},
                f"the friend saw {sees!r}; {asked} model run(s) with the new sign-in; the turn is "
                f"{turn}")
        r.check("nothing_waits_any_more", after.get("can_answer") is True
                and not after.get("credential_waits"),
                f"status says can_answer={after.get('can_answer')}, "
                f"waits={after.get('credential_waits')}")
    return r


def scenario_ak(ctx: Context) -> ScenarioResult:
    """Two outages. In the first, two timers and a watch come due; in the second the friend writes
    three texts. Were they one, a reminder could reach the chat while its turn runs, and that turn
    would rightly be given it to say."""
    r = ScenarioResult("AK", TITLES["AK"])
    work, watching = "Tell Alex once the photos are copied.", "I'll be woken when the copy ends."
    ask, both_set = "Remind me about the bread, and note the oven.", "Both are set."
    bread, oven, photos = "Bread timer", "Oven note", "Watch"  # how ouro-v2 starts a watch's title
    # What each wake puts in the chat, and what the chat's own turn says of it.
    bread_text, photos_text = "Time to take the bread out.", "Your 12 photos are copied."
    bread_said, photos_said = "The bread is done, take it out.", "All 12 photos are copied over."
    oven_done, sent = "Oven note written down for myself.", "I told them."
    texts = {"li-ak-2": "The guests come at seven.", "li-ak-3": "Make that half past seven.",
             "li-ak-4": "And there are five of us."}
    late_answers = ["Seven, noted.", "Half past seven, noted.", "Five guests at half past seven."]
    to_friend = {"target_sense": "imessage", "target_conversation_id": CHAT_GUID}

    def says(text: str) -> Reply:
        return Reply(tool_name="send_message", tool_args={
            "sense": "imessage", "conversation_id": CHAT_GUID, "text": text})

    def wakes(title: str) -> Callable[[ModelRequest], bool]:
        return lambda q: q.final_role() == "user" and \
            f"[Scheduled Task: {title}" in q.final_text()

    with World("AK", ctx) as w:
        def statuses() -> Dict[str, Any]:
            return {title: task.get("status") for task in w.scheduled_tasks()
                    for title in (bread, oven, photos) if task["title"].startswith(title)}

        def runs() -> Dict[str, int]:
            return {title: len(w.model.requests_where(wakes(title)))
                    for title in (bread, oven, photos)}

        def shown(text: str) -> int:
            return len(w.bb.agent_bubbles_with(text))

        go, ended = w.root / "copy", w.root / "copied"
        chat_open = threading.Event()
        for text, said in zip(texts.values(), late_answers):
            w.model.add_rule("late", when_user_ends_with(text), Reply(text=said))
        w.model.add_rule("bread", wakes(bread), says(bread_text))
        w.model.add_rule("oven", wakes(oven), Reply(text=oven_done, hold=chat_open,
                                                     hold_s=60))
        w.model.add_rule("photos", wakes(photos), says(photos_text))
        # One that joins the other's turn still gets its own, which says it.
        w.model.add_rule("joined", when_user_says("[This gets a turn of its own"),
                         Reply(text="NO_REPLY"))
        w.model.add_rule("bread-said", when_user_ends_with(bread_text), Reply(text=bread_said))
        w.model.add_rule("photos-said", when_user_ends_with(photos_text), Reply(text=photos_said))
        w.model.add_rule("watch", when_user_ends_with(work), Reply(tool_name="shell", tool_args={
            "command": f"until [ -e '{go}' ]; do sleep 0.2; done; echo 12 photos copied; "
                       f"touch '{ended}'",
            "wake_on": "exit", "prompt": "Tell Alex the photos are copied.", **to_friend}))
        w.model.add_rule("timer", when_user_ends_with(ask), Reply(
            tool_name="schedule_task",
            tool_args={"title": bread, "prompt": "Tell Alex to take the bread out.",
                       "in_minutes": 1, **to_friend}))
        w.model.add_rule("timer-2", when_tool_returns(f'"title":"{bread}"'), Reply(
            tool_name="schedule_task", tool_args={
                "title": oven, "prompt": "Note that the oven is hot.", "in_minutes": 1}))
        w.model.add_rule("timers-set", when_tool_returns(f'"title":"{oven}"'), Reply(text=both_set))
        w.model.add_sequence("done", when_tool_returned(), [Reply(text=watching), Reply(text=sent)])
        w.bb.history = []
        w.start()
        # The sense notes its place in the message list 10 s after its first start ever.
        if not wait_until((w.staging_dir / "catch-up.json").exists, 45):
            raise HarnessError("sense-imessage never noted its place in the message list")
        w.stream_turn({"session": STREAM_SESSION, "message": work, "inbound_key": "lived-in-ak-work",
                       "trust": "family"})
        ready = w.wait_turn_settled("lived-in-ak-work")
        w.deliver("li-ak-1", ask)
        ready = w.wait_reply("li-ak-1", both_set) \
            and w.wait_chat_settled(imessage_turn_key("li-ak-1")) and ready
        w.shut_down()
        pending = statuses()

        # While no daemon runs the copy finishes and both timers come due.
        go.touch()
        copied = wait_until(ended.exists, 15)
        due = max((task.get("next_run_ms") or 0) for task in w.scheduled_tasks()) / 1000
        early = time.time() < due
        time.sleep(max(0.0, due + 1 - time.time()))
        w.start_daemon()
        # Said any sooner, the oven note couldn't reach the chat even if it were sent there.
        wait_until(lambda: w.sense_connected("imessage") is True, 60)
        chat_open.set()
        # A reminder that comes before the sense is back is refused, and tries again in a minute.
        wait_until(lambda: shown(bread_said) and shown(photos_said) and runs()[oven], 150)
        wait_until(lambda: statuses() == dict.fromkeys((bread, oven, photos), "completed"), 30)
        over, times = statuses(), runs()

        # The scheduler looks as soon as it starts, so a run that wasn't ticked off comes again.
        w.shut_down()
        refused = [w.deliver(guid, text) for guid, text in texts.items()]
        w.start_daemon()
        read = wait_until(lambda: shown(late_answers[-1]), 90)
        time.sleep(GRACE_SECONDS)
        later = runs()
        sees = [b.text for b in w.bb.snapshot_bubbles() if b.sender == "agent"]
        last = w.model.requests_where(lambda q: all(
            any(text in seen for seen in q.all_texts()) for text in texts.values()))
        told = "\n".join(last[-1].all_texts()) if last else ""
        places = [told.find(text) for text in texts.values()]
        r.metrics.update({"pending_at_stop": pending, "runs": times, "runs_after_restart": later,
                          "friend_sees": sees,
                          "webhook_status_while_down": refused, "tasks": statuses()})
        r.check("all_came_due_while_it_was_down", ready and copied and early
                and pending == {bread: "active", oven: "active", photos: "watching"},
                f"when it stopped the timers and the watch were {pending}, with the timers still to "
                f"come: {early}; the copy then ended: {copied}")
        for check, title, text in (("a_missed_timer_runs_once", bread, bread_said),
                                   ("a_missed_watch_wakes_once", photos, photos_said)):
            r.check(check, over.get(title) == "completed"
                    and later[title] == times[title] and sees.count(text) == 1,
                    f"the friend heard {sees.count(text)} time(s) in {times[title]} turn(s), and "
                    f"the next restart brought {later[title] - times[title]} more, when it "
                    f"had ended as {over.get(title)}")
        r.check("the_texts_arrive_in_order", refused == [503] * 3 and read and -1 not in places
                and places == sorted(places) and sees.count(late_answers[-1]) == 1,
                f"sense-imessage answered the texts with HTTP {refused}; the model read them at "
                f"{places} (-1 is never), and the friend got the last answer "
                f"{sees.count(late_answers[-1])} time(s)")
        allowed = [both_set, bread_said, photos_said, *late_answers]
        r.check("what_a_timer_says_to_itself_stays_out_of_the_chat", later[oven] == 1
                and all(text in allowed for text in sees) and len(set(sees)) == len(sees),
                f"the timer with nobody to tell ran {later[oven]} time(s); the friend saw {sees!r}")
    return r


def _tool_result(text: str) -> Dict[str, Any]:
    try:
        value = json.loads(text)
    except ValueError:
        start, end = text.find("{"), text.rfind("}")
        try:
            value = json.loads(text[start:end + 1]) if 0 <= start < end else None
        except ValueError:
            value = None
    if isinstance(value, dict):
        return value
    return {"error": text[:200]}


SCENARIOS: Dict[str, Callable[[Context], ScenarioResult]] = {
    "A": scenario_a,
    "B": scenario_b,
    "C": scenario_c,
    "D": scenario_d,
    "E": scenario_e,
    "F": scenario_f,
    "G": scenario_g,
    "H": scenario_h,
    "I": scenario_i,
    "J": scenario_j,
    "K": scenario_k,
    "L": scenario_l,
    "M": scenario_m,
    "N": scenario_n,
    "O": scenario_o,
    "P": scenario_p,
    "R": scenario_r,
    "S": scenario_s,
    "T": scenario_t,
    "U": scenario_u,
    "V": scenario_v,
    "W": scenario_w,
    "X": scenario_x,
    "Y": scenario_y,
    "Z": scenario_z,
    "AA": scenario_aa,
    "AB": scenario_ab,
    "AC": scenario_ac,
    "AD": scenario_ad,
    "AE": scenario_ae,
    "AF": scenario_af,
    "AG": scenario_ag,
    "AH": scenario_ah,
    "AI": scenario_ai,
    "AJ": scenario_aj,
    "AK": scenario_ak,
}
TITLES = {
    "A": "A stalled edit never leaves the recipient a cut-off reply",
    "B": "A restart never sends a reply twice",
    "C": "An inline reply stays in the conversation the next message sees",
    "D": "A photo and an iPhone video reach the model as images",
    "E": "Proactive messages are part of the conversation the reply sees",
    "F": "A Family-trust habit runs a shell command cleanly and records a receipt",
    "G": "A sense connecting mid-habit never fails the habit",
    "H": "Another sense reconnecting mid-turn never repeats an iMessage reply",
    "I": "A screenshot sent with send_message reaches the friend byte for byte",
    "J": "The next turn resends the system prompt byte for byte, so the prompt cache holds",
    "K": "The doctor counts work in flight, then finds nothing left to repair",
    "L": "Edits to the psyche and hooks reach the next turn without a restart",
    "M": "A Markdown reply reads cleanly on a phone, and a tapback wakes no reply",
    "N": "A look-up that takes minutes keeps nobody waiting for a first word, and still reports once",
    "O": "A rate limit, then a stream cut mid-tool-call, never run a partial call or lose the answer",
    "P": "An MCP server that crashes after a call is restarted by the next one, in the same ouro-v2",
    "R": "doctor --fix previews, then makes, exactly the repairs a restored bundle needs",
    "S": "The owner's commands find a conversation and open no promise, with a pasted key redacted",
    "T": "A backup taken mid-turn is a checked, hashed copy holding the turn, and the turn lands",
    "U": "sense-a2a's loopback health reads ok with no keys, and the doctor counts it reachable",
    "V": "A copy's machine goes down mid-run: the other copy finishes it once, within 4 minutes",
    "W": "A habit paused in its file skips the next tick, and a deleted one retires, with no chat",
    "X": "A streamed turn sends its reply as it is written, and a cancel stops a slow one at once",
    "Y": "The owner's backup, list and verify agree on one checked copy, with exact record counts",
    "Z": "A Teams reply streams in whole messages around a tool call, below what was written since",
    "AA": "A stranger gets no turn, the agent can listen in a group, and private limits stay private",
    "AB": "A shared place, a link and its edit arrive with the sender's time",
    "AC": "An inline answer and a heart land on the right messages without leaking private thinking",
    "AD": "Two messages sent mid-turn reach the very next step once each, in order",
    "AE": "A text sent while work they asked for runs is answered in seconds, and the work reports",
    "AF": "Repeated unchanged tools warn and stop, while changing results keep going",
    "AG": "A release installed in the middle of two turns loses neither, and no message",
    "AH": "A restart leaves a sense and its connections alone unless something of it changed",
    "AI": "The next release, installed over this build in the middle of two turns, loses nothing",
    "AJ": "A message whose sign-in is refused waits, and is answered once the owner signs in again",
    "AK": "Timers, a watch and texts that come while the agent is down are each dealt with once",
}


# --------------------------------------------------------------------------------------------
# Command line
# --------------------------------------------------------------------------------------------


def parse_scenarios(raw: List[str]) -> List[str]:
    wanted: List[str] = []
    for item in raw or ["all"]:
        for token in item.split(","):
            token = token.strip().upper()
            if not token:
                continue
            if token == "ALL":
                wanted.extend(SCENARIO_IDS)
            elif token in SCENARIO_IDS:
                wanted.append(token)
            else:
                raise ValueError(f"unknown scenario {token!r}; choose from "
                                 f"{', '.join(SCENARIO_IDS)} or all")
    return [s for s in SCENARIO_IDS if s in wanted]


def resolve_bin_dir(raw: Optional[str]) -> Path:
    candidates = [Path(raw)] if raw else [ENGINE_DIR / "target" / "debug",
                                          ENGINE_DIR / "target" / "release"]
    for candidate in candidates:
        if all((candidate / name).is_file() for name in BINARIES):
            return candidate.resolve()
    looked = "; ".join(
        f"{c} lacks {', '.join(n for n in BINARIES if not (c / n).is_file())}" for c in candidates)
    raise HarnessError(f"the gate needs {', '.join(BINARIES)}: {looked}. Build them with "
                       f"`{BUILD_COMMAND}` (add --release for target/release) or pass --bin-dir")


def markdown_summary(card: Dict[str, Any]) -> str:
    """The scorecard as Markdown for a CI run's summary page: a verdict, one row per scenario,
    and each failed check with what was seen."""
    summary = card.get("summary", {})
    verdict = "passed" if card.get("passed") else "FAILED"
    build = card.get("build", {})
    lines = [
        f"### Lived-in release gate: {verdict} ({summary.get('passed', 0)}/"
        f"{summary.get('total', 0)} scenarios, {card.get('mode')} mode)",
        "",
        f"Binaries from `{build.get('bin_dir', '?')}`: "
        + ", ".join(f"`{name}` {build.get(name, {}).get('sha256_12', '?')}" for name in BINARIES)
        + (f" ({build['ouro-v2']['version']})" if build.get("ouro-v2", {}).get("version") else ""),
        "",
    ]
    first = build.get("first_start_seconds")
    if first:
        lines += ["First starts, before any scenario: "
                  + (", ".join(f"`{name}` {value}s" for name, value in first.items()
                               if name != "error") or "none")
                  + (f"; failed: {first['error']}" if "error" in first else ""), ""]
    lines += [
        "| | Scenario | Result | Seconds |",
        "| --- | --- | --- | --- |",
    ]
    failures: List[str] = []
    for s in card.get("scenarios", []):
        lines.append(f"| {s['id']} | {s['title']} | {'pass' if s['passed'] else '**FAIL**'} "
                     f"| {s['seconds']} |")
        if s.get("error"):
            failures.append(f"- **{s['id']}** could not run: {s['error'].splitlines()[0]}")
        for c in s.get("checks", []):
            if not c["passed"]:
                failures.append(f"- **{s['id']}** `{c['name']}`: {c['detail']}")
    if failures:
        lines += ["", "Failed checks:", ""] + failures
    return "\n".join(lines) + "\n"


def display_path(path: Path) -> str:
    try:
        return str(path.resolve().relative_to(REPO_DIR))
    except ValueError:
        return "(outside the repository)"


def describe_build(bin_dir: Path) -> Dict[str, Any]:
    build: Dict[str, Any] = {"bin_dir": display_path(bin_dir)}
    for name in BINARIES:
        build[name] = {"sha256_12": sha256_file(bin_dir / name)[:12]}
    try:
        out = subprocess.run([str(bin_dir / "ouro-v2"), "--version"], capture_output=True,
                             text=True, timeout=10, check=False)
        build["ouro-v2"]["version"] = out.stdout.strip() or out.stderr.strip()
    except (OSError, subprocess.SubprocessError):
        pass
    try:
        rev = subprocess.run(["git", "-C", str(REPO_DIR), "rev-parse", "--short=12", "HEAD"],
                             capture_output=True, text=True, timeout=10, check=False)
        dirty = subprocess.run(["git", "-C", str(REPO_DIR), "status", "--porcelain"],
                               capture_output=True, text=True, timeout=10, check=False)
        if rev.returncode == 0:
            # The checkout the gate ran from; the binaries are usually built from it.
            build["checkout"] = {"commit": rev.stdout.strip(), "dirty": bool(dirty.stdout.strip())}
    except (OSError, subprocess.SubprocessError):
        pass
    return build


def warm_up(ctx: Context) -> Dict[str, Any]:
    """Starts the daemon and the four senses once, before any scenario, and returns how long
    each first start took. A fresh machine can make a first start slow: on a macOS CI runner the first
    world once took 35s to come up, and every later one about a second. Measuring that here, with
    time to spare, keeps it out of the first scenario's start limits. A start that fails here is
    recorded under `error` and left for the scenarios to report."""
    seconds: Dict[str, Any] = {}
    starts: Tuple[Tuple[str, Callable[[World], None]], ...] = (
        ("ouro-v2", lambda w: w.start_daemon(FIRST_START_SECONDS)),
        ("sense-imessage", lambda w: w.start_sense(FIRST_START_SECONDS)),
        (f"sense-{SECOND_SENSE}", lambda w: w.start_second_sense(FIRST_START_SECONDS)),
        (f"sense-{A2A_SENSE}", lambda w: w.start_a2a_sense(FIRST_START_SECONDS)),
        (f"sense-{TEAMS_SENSE}", lambda w: w.start_teams_sense(FIRST_START_SECONDS)),
    )
    try:
        with World("warm-up", ctx, extra_senses=(SECOND_SENSE, TEAMS_SENSE),
                   a2a=True) as w:
            for name, start in starts:
                began = time.monotonic()
                start(w)
                seconds[name] = round(time.monotonic() - began, 1)
    except Exception as err:  # recorded; the scenarios report what it breaks
        detail = str(err).splitlines()[0] if str(err) else type(err).__name__
        seconds["error"] = detail if isinstance(err, HarnessError) \
            else f"{type(err).__name__}: {detail}"
    log("first starts: " + (", ".join(f"{name} {value}s" for name, value in seconds.items()
                                      if name != "error") or "none")
        + (f"; {seconds['error']}" if "error" in seconds else ""))
    return seconds


def fetch_desk(ctx: Context, into: Path) -> Optional[str]:
    """Has `ouro-v2` download Desk once, and keeps it `into` a folder every world copies, so a
    scenario can't fail because this machine lost GitHub for a minute (ouroboros#3944). Returns why
    there is none. A daemon that won't start is left for the scenarios to report."""
    for attempt in range(1, DESK_FETCH_TRIES + 1):
        started = False
        try:
            with World(f"desk-{attempt}", ctx) as w:
                w.start_daemon(FIRST_START_SECONDS)
                started = True
                releases = w.home / DESK_CACHE

                def came() -> List[Path]:
                    # A release is moved here whole, with its stamp already in it.
                    return list(releases.glob("[!.]*/desk/.ouro-desk.json"))

                if not wait_until(came, DESK_FETCH_SECONDS):
                    raise HarnessError("it did not download")
                release = came()[0].parent.parent
                shutil.copytree(release, into / release.name, dirs_exist_ok=True)
                ctx.desk = into
                log(f"Desk downloaded on try {attempt}")
        except Exception as err:  # A world that failed is kept; trouble tidying one up is only told.
            why = str(err).splitlines()[0] if str(err) else type(err).__name__
            log(f"Desk, try {attempt} of {DESK_FETCH_TRIES}: {why}")
        if ctx.desk is not None or not started:
            return None
    return (f"could not download Desk from GitHub in {DESK_FETCH_TRIES} tries of "
            f"{DESK_FETCH_SECONDS:.0f}s, so no scenario ran. {why_no_desk()}")


def why_no_desk() -> str:
    """Whether this machine or the build is why Desk didn't come: `ouro-v2` keeps its own reason
    in memory, so this asks GitHub for the pinned commit the way it does."""
    pin = json.loads((ENGINE_DIR / "crates/ouro-daemon/desk.lock.json").read_text())
    url = f"https://github.com/{pin['repository']}.git"
    with tempfile.TemporaryDirectory(prefix="ouro-lived-in-pin-") as folder:
        try:
            subprocess.run(["git", "init", "-q", folder], check=True, capture_output=True)
            subprocess.run(["git", "-C", folder, "fetch", "-q", "--depth=1", "--filter=tree:0", url,
                            pin["commit"]], check=True, capture_output=True, text=True,
                           timeout=DESK_FETCH_SECONDS, env={**os.environ, "GIT_TERMINAL_PROMPT": "0"})
        except subprocess.TimeoutExpired:
            said = "no answer"
        except (OSError, subprocess.CalledProcessError) as err:
            said = str(getattr(err, "stderr", "") or err).strip()
        else:
            return ("git gets the pinned commit here now, so if this repeats, look at how this "
                    "build fetches Desk (`desk.lock.json` and `hands/desk.rs`)")
    return (f"git can't get the pinned commit here either ({said}): that is this machine's "
            "connection to GitHub, unless it says the commit in `desk.lock.json` isn't there")


def run_one(sid: str, ctx: Context) -> ScenarioResult:
    log(f"scenario {sid}: {TITLES[sid]}")
    started = time.monotonic()
    # A failed check is a normal return, not an exception, so a world waits for the verdict to
    # know whether to keep its files. V has two.
    worlds: List[World] = []
    result: Optional[ScenarioResult] = None
    try:
        result = SCENARIOS[sid](replace(ctx, defer_verdict=worlds.append))
    except HarnessError as err:
        result = ScenarioResult(sid, TITLES[sid], error=f"harness: {err}")
    except Exception as err:  # report, keep going with the other scenarios
        result = ScenarioResult(sid, TITLES[sid], error=f"{type(err).__name__}: {err}")
    finally:
        for world in worlds:
            try:
                world.finish(result is None or not result.passed)
            except Exception as err:
                # Files left behind say nothing about the build this scenario judged.
                log(f"scenario {sid}: could not tidy up: {type(err).__name__}: {err}")
    result.seconds = round(time.monotonic() - started, 1)
    failed = [c.name for c in result.checks if not c.passed]
    verdict = "PASS" if result.passed else "FAIL"
    reason = result.error or (", ".join(failed) if failed else "")
    log(f"scenario {sid}: {verdict} in {result.seconds}s" + (f" ({reason})" if reason else ""))
    return result


def run(ids: List[str], ctx: Context) -> List[ScenarioResult]:
    """Runs each scenario and returns their results in `ids`' order. Those in `ALONGSIDE` start
    first, each on a thread of its own, and the rest run one after another meanwhile: each
    scenario has its own worlds, ports, processes and deadlines, so none waits on another."""
    results: Dict[str, ScenarioResult] = {}
    beside = [sid for sid in ids if sid in ALONGSIDE] if len(ids) > 1 else []
    threads = [threading.Thread(target=lambda sid=sid: results.update({sid: run_one(sid, ctx)}),
                                name=f"scenario-{sid}", daemon=True) for sid in beside]
    for thread in threads:
        thread.start()
    for sid in ids:
        if sid not in beside:
            results[sid] = run_one(sid, ctx)
    for thread in threads:
        thread.join()
    return [results[sid] for sid in ids]


def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--scenario", action="append", default=None,
                        help=f"{SCENARIO_IDS[0]}-{SCENARIO_IDS[-1]}, a comma list, or all "
                             "(default all); repeatable")
    parser.add_argument("--mode", choices=("audit", "strict"), default="strict",
                        help="audit: report and exit 0; strict: exit 1 on any failure")
    parser.add_argument("--bin-dir", help=f"directory holding {', '.join(BINARIES)} "
                                          "(default engine/target/debug, then release)")
    parser.add_argument("--output", help="also write the scorecard JSON to this file")
    parser.add_argument("--summary", help="also append the scorecard as Markdown to this file "
                                          "(for example a CI job's step summary)")
    parser.add_argument("--keep-artifacts", action="store_true",
                        help="keep successful runs too; failed runs already print where to look")
    parser.add_argument("--artifacts-dir",
                        help="copy each scenario's bundle, logs and recorded traffic to "
                             "DIR/<scenario>/ (a fresh name if it exists)")
    parser.add_argument("--edit-stall-seconds", type=float, default=EDIT_STALL_SECONDS,
                        help="how long scenario A holds each edit before answering 504")
    args = parser.parse_args(argv)
    try:
        ids = parse_scenarios(args.scenario)
        bin_dir = resolve_bin_dir(args.bin_dir)
        artifacts_dir = Path(args.artifacts_dir).resolve() if args.artifacts_dir else None
        if artifacts_dir is not None:
            artifacts_dir.mkdir(parents=True, exist_ok=True)
    except (ValueError, HarnessError, OSError) as err:
        log(f"error: {err}")
        return 2
    ctx = Context(bin_dir, args.keep_artifacts, args.edit_stall_seconds, artifacts_dir)
    first_starts = warm_up(ctx)
    # A private owner holds the shared Desk, so it goes even if this script is killed.
    shared = AgentRun("desk", "kept", MAX_SOCKET_PATH_BYTES, False, CLI_SECONDS)
    try:
        no_desk = fetch_desk(ctx, shared.root / "kept")
        if no_desk:
            log(f"error: {no_desk}")
            if args.summary:
                with open(args.summary, "a", encoding="utf-8") as handle:
                    handle.write(f"### Lived-in release gate: did not run\n\nIt {no_desk}.\n")
            return 2
        results = run(ids, ctx)
    finally:
        try:
            shared.finish(False)
        except Exception as err:
            log(f"could not tidy up the shared Desk: {type(err).__name__}: {err}")
    build = describe_build(bin_dir)
    build["first_start_seconds"] = first_starts
    card = build_scorecard(results, args.mode, build)
    text = json.dumps(card, indent=2)
    print(text)
    if args.output:
        Path(args.output).write_text(text + "\n")
    if args.summary:
        with open(args.summary, "a", encoding="utf-8") as handle:
            handle.write(markdown_summary(card))
    summary = card["summary"]
    log(f"{summary['passed']}/{summary['total']} scenarios passed ({args.mode} mode)")
    return exit_code(card, args.mode)


if __name__ == "__main__":
    sys.exit(main())
