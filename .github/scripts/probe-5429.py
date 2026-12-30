"""Compare CRLF coverage using official binaries on a disposable Windows runner."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "engine/tools/lived-in"))
from run_lived_in import MODEL_ID, ModelMock, PROVIDER_TOKEN, Reply, message_text


def require(condition, detail):
    if not condition:
        raise AssertionError(detail)


def observe(binary, label, fixed):
    world = Path(tempfile.mkdtemp(prefix="crlf5429-", dir=os.environ["RUNNER_TEMP"]))
    home = world / "home"
    home.mkdir()
    env = dict(os.environ)
    for key in ("HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA"):
        env[key] = str(home)
    root = world / "fiction.ouro"
    (root / "psyche").mkdir(parents=True)
    (root / "psyche/SOUL.md").write_text("Keep synthetic promises.", encoding="utf-8")
    lane = {"provider": "github-copilot", "model": MODEL_ID}
    (root / "agent.json").write_text(json.dumps({
        "name": "fiction", "desk": False, "outward": lane, "inner": lane,
    }), encoding="utf-8")
    (root / "friends").mkdir()
    (root / "friends/pat.json").write_text(json.dumps({
        "id": "pat", "name": "Pat Synthetic", "trustLevel": "family", "kind": "human",
    }), encoding="utf-8")
    version = subprocess.check_output([str(binary), "--version"], env=env, text=True).strip()
    require(label in version, f"unexpected version: {version}")
    model = ModelMock(Reply(text="Synthetic check received.")).start()
    try:
        credential = world / "provider.json"
        credential.write_text(json.dumps({
            "token": PROVIDER_TOKEN, "base_url": model.url,
        }), encoding="utf-8")

        def turn(message):
            before = len(model.requests)
            result = subprocess.run([
                str(binary), "run-turn", "--local", "--bundle", str(root),
                "--credential-file", str(credential), "--trust", "family",
                "--session", "cli:proof", "--message", message, "--json",
            ], env=env, capture_output=True, text=True, timeout=120)
            require(result.returncode == 0, result.stdout + result.stderr)
            requests = model.requests[before:]
            require(requests, "the loopback model received no request")
            return "\n".join(message_text(m) for m in requests[0].messages)

        turn("Initialize this fictional comparison.")
        db = root / "state/ouro.db"
        ask = {"status": "asked", "origin": {"friendId": "pat"},
               "words": "book the boat and tell Sam", "keptBy": "trips/boat",
               "steps": [{"step": s} for s in ("book", "tell", "missing", "past", "future", "colour")]}
        now = int(time.time() * 1000)
        records = [
            ("obligations", "boat", ask),
            ("scheduled_tasks", "crew", {
                "id": "crew", "title": "Check crew", "prompt": "Check trips/boat#tell-crew",
                "schedule": "once", "status": "watching", "enabled": True, "one_shot": True,
            }),
            ("job_monitors", "crew", {
                "job_id": "fictional-crew-job", "command": "wait", "cwd": str(world),
                "wake_on": "exit", "expires_at_ms": now + 3_600_000,
                "max_wakes": 1, "done": False,
            }),
        ]
        with sqlite3.connect(db) as connection:
            for kind, identifier, body in records:
                if kind == "obligations":
                    connection.execute(
                        "INSERT INTO obligations(lane,id,body,generation) VALUES('outward',?,?,1)",
                        (identifier, json.dumps(body)),
                    )
                elif kind == "scheduled_tasks":
                    connection.execute(
                        "INSERT INTO scheduled_tasks(id,body,generation) VALUES(?,?,1)",
                        (identifier, json.dumps(body)),
                    )
                else:
                    connection.execute(
                        "INSERT INTO arc_records(kind,path,id,body,generation) VALUES(?,?,?,?,1)",
                        (kind, f"probe/{kind}/{identifier}", identifier, json.dumps(body)),
                    )
            original_ask = connection.execute(
                "SELECT body,generation FROM obligations WHERE lane='outward' AND id='boat'"
            ).fetchone()
        card = root / "desk/trips/boat/task.md"
        card.parent.mkdir(parents=True)
        fixture = (
            "---\nstatus: processing\n---\n## Steps\n\n"
            "| Step | Depends on | Repo | State | Evidence |\n|---|---|---|---|---|\n"
            "| book | - | - | delivered | receipt-42 |\n"
            "| tell | book | - | pending | - |\n"
            "| past | - | - | in progress | waits for 2026-01-01 |\n"
            "| future | - | - | in progress | waits for 2030-01-01 |\n"
            "| colour | - | - | in progress | Waiting for Nora to like the colour |\n"
            "| tell-crew | - | - | pending | - |\n"
        )
        boards = []
        for encoding, ending in (("LF", "\n"), ("CRLF", "\r\n"), ("LF-again", "\n")):
            raw = fixture.replace("\n", ending).encode()
            card.write_bytes(raw)
            text = turn(f"Read the fictional board for {encoding}.")
            context = text.rsplit('<turn_context source="harness"', 1)[-1].split("</turn_context>", 1)[0]
            board = "\n".join(line for line in context.splitlines()
                              if "trips/boat" in line or "some cards are unknown" in line)
            require("trips/boat#book: delivered" in board and "receipt-42" in board, board)
            require("check the result, then tick" in board, board)
            covered = fixed or encoding != "CRLF"
            if covered:
                for expected in ("trips/boat#tell: pending; nobody linked",
                                 "0 done, nobody linked: #3 missing;",
                                 '"Check trips/boat#tell-crew" wakes me',
                                 "what this waited for has happened", "waits for 2030-01-01",
                                 "only you can tell whether its wait is over"):
                    require(expected in board, f"missing {expected}: {board}")
                require("coverage unknown" not in board and "some cards are unknown" not in board, board)
            else:
                require("coverage unknown" in board and "some cards are unknown" in board, board)
                require('"Check trips/boat#tell-crew" wakes me' not in board, board)
            require(card.read_bytes() == raw, "reading changed original card bytes")
            with sqlite3.connect(db) as connection:
                saved = connection.execute(
                    "SELECT body,generation FROM obligations WHERE lane='outward' AND id='boat'"
                ).fetchone()
            require(saved == original_ask, "reading changed the ask or automatically ticked a step")
            boards.append(board)
            print(f"\n### {version}: {encoding}\n\n```text\n{board}\n```\n"
                  f"Card SHA-256 unchanged: `{hashlib.sha256(raw).hexdigest()}`. "
                  "Ask body and generation unchanged; zero steps done.", flush=True)
        require(boards[0] == boards[2], "returning to LF did not restore the board")
        if fixed:
            require(boards[0] == boards[1], "LF and CRLF boards differ after the fix")
        return version
    finally:
        model.stop()


if __name__ == "__main__":
    require(sys.platform == "win32" and os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted",
            "This proof runs only on a disposable GitHub-hosted Windows runner.")
    parser = argparse.ArgumentParser()
    parser.add_argument("--before", type=Path, required=True)
    parser.add_argument("--after", type=Path, required=True)
    parser.add_argument("--after-version", required=True)
    parser.add_argument("--baseline-only", action="store_true")
    args = parser.parse_args()
    observe(args.before.resolve(), "v2-2.0.58", False)
    if not args.baseline_only:
        observe(args.after.resolve(), args.after_version, True)
    print("\nPASS: " + ("released baseline reproduced" if args.baseline_only else "released Windows comparison")
          + "; synthetic data and loopback model only.", flush=True)
