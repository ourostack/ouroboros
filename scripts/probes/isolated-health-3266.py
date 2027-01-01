"""Independent reporting-only walk of two official releases, without signed traffic.

The real released daemon and Teams sense run in separate synthetic homes. Control
API turns reach fictional loopback models; no Bot Framework activity is signed,
no copy note is signed, and no address is offered or changed. This can prove
refusal reporting, not Teams ingress, address handoff or an installed deployment.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import time
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "engine" / "tools" / "lived-in"))
import run_lived_in as li

li.MODEL_ID = "fictional-health-model-3266"
COMMITS = {
    "705": "24654da115f84a51f8133aac391d6b6a8055a34c",
    "720": "377ea25f7ca9d75c730056eb1fd6b5ac6c93b860",
}
# Evaluator, 2027-01-01: allow four published 15-second heartbeats, not a
# product limit; healthy/refused/recovered states must actually be observed.
OBSERVE_SECONDS = 60
START = time.monotonic()


def save(path: Path, data: Any) -> None:
    path.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")


def wait_for(label: str, predicate: Any) -> Any:
    deadline = time.monotonic() + OBSERVE_SECONDS
    while True:
        value = predicate()
        if value:
            return value
        if time.monotonic() >= deadline:
            raise RuntimeError(f"{label}: not observed after {OBSERVE_SECONDS} seconds")
        time.sleep(0.2)


class TeamsStandIn:
    """Unsigned loopback token/metadata endpoint; no external connector calls."""

    def __init__(self) -> None:
        self.server = li.LoopbackServer(self)
        self.calls: list[dict[str, str]] = []

    def handle(self, handler: Any, method: str) -> None:
        self.calls.append({"method": method, "path": handler.path})
        if handler.path == "/token":
            handler.send_json(200, {"access_token": "fictional-token", "expires_in": 3600})
        elif handler.path == "/openid":
            handler.send_json(200, {"jwks_uri": f"{self.server.url}/keys"})
        elif handler.path == "/keys":
            handler.send_json(200, {"keys": []})
        else:
            handler.send_json(404, {"error": "No signed activities or connector sends in this proof."})


class Copy:
    def __init__(self, label: str, root: Path, bins: Path, output: Path) -> None:
        self.label, self.root, self.bins = label, root, bins
        self.output = output / label
        self.output.mkdir()
        self.home = root / "home"
        self.bundle = root / "fictional-health-3266.ouro"
        self.state = self.bundle / "state"
        self.home.mkdir(parents=True)
        self.bundle.mkdir()
        self.model = li.ModelMock(li.Reply(text=f"Fictional {label} answered."))
        self.teams = TeamsStandIn()
        self.port = li.free_port()
        self.env = {k: os.environ[k] for k in ("PATH", "LANG", "LC_ALL") if k in os.environ}
        self.env.update({
            "HOME": str(self.home),
            "XDG_CONFIG_HOME": str(self.home / ".config"),
            "XDG_DATA_HOME": str(self.home / ".local" / "share"),
            "NO_PROXY": "127.0.0.1,localhost",
            "no_proxy": "127.0.0.1,localhost",
        })
        self.processes: list[tuple[subprocess.Popen[Any], Any, list[str]]] = []
        self.streams: list[Any] = []
        self.created: list[str] = [str(self.root), str(self.output)]
        self.agent = {
            "name": "fictional-health-3266",
            "outward": {"provider": "github-copilot", "model": li.MODEL_ID},
            "inner": {"provider": "github-copilot", "model": li.MODEL_ID},
            "senses": {
                "cli": {"enabled": True},
                "teams": {"enabled": True, "listen": f"127.0.0.1:{self.port}"},
            },
            "vault": {"serverUrl": "https://vault.example.test", "email": "fixture@example.test"},
        }
        save(self.bundle / "agent.json", self.agent)
        self.agent_hash = self.config_hash()

    def config_hash(self) -> str:
        return hashlib.sha256((self.bundle / "agent.json").read_bytes()).hexdigest()

    def spawn(self, name: str, args: list[str]) -> subprocess.Popen[Any]:
        command = [str(self.bins / name), *args]
        log = (self.output / f"{name}.log").open("a", encoding="utf-8")
        child = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=log,
                                 stderr=subprocess.STDOUT, env=self.env, cwd=self.root)
        self.processes.append((child, log, command))
        save(self.output / "processes.json", [
            {"pid": p.pid, "command": c, "deadline_seconds": 12 * 60}
            for p, _, c in self.processes
        ])
        return child

    def descriptor(self) -> dict[str, Any] | None:
        path = self.state / "daemon.json"
        if not path.exists():
            return None
        return json.loads(path.read_text())

    def control(self, method: str, path: str, body: Any = None) -> tuple[int, Any]:
        desc = self.descriptor()
        if desc is None or desc["pid"] != self.daemon.pid:
            raise RuntimeError("Descriptor does not identify our owned daemon.")
        return li.http_request(method, f"http://{desc['addr']}{path}", body,
                               {"Authorization": f"Bearer {desc['token']}"}, timeout=5)

    def ready(self) -> bool:
        if self.daemon.poll() is not None:
            raise RuntimeError(f"{self.label}: released daemon exited during startup")
        desc = self.descriptor()
        if desc is None or desc.get("pid") != self.daemon.pid:
            return False
        try:
            status, body = self.control("GET", "/v1/health")
        except OSError:
            return False
        return status == 200 and body.get("ok") is True

    def start(self) -> None:
        self.model.start()
        self.teams.server.start()
        self.credential = self.root / "fictional-credential.json"
        save(self.credential, {"token": "fictional-model-token", "base_url": self.model.url})
        self.start_processes()

    def start_processes(self) -> None:
        self.daemon = self.spawn("ouro-v2", [
            "up", "--foreground", "--bundle", str(self.bundle),
            "--credential-file", str(self.credential),
        ])
        wait_for(f"{self.label} daemon startup", self.ready)
        token = self.state / "sense-tokens" / "teams.token"
        wait_for(f"{self.label} sense token", token.exists)
        secret = self.root / "fictional-teams-secret"
        secret.write_text("fictional-not-an-account\n")
        self.sense = self.spawn("sense-teams", [
            "--sense-socket", str(self.state / "sense.sock"),
            "--token-file", str(token),
            "--listen", f"127.0.0.1:{self.port}",
            "--app-id", "11111111-2222-4333-8444-555555555555",
            "--app-secret-file", str(secret),
            "--token-url", f"{self.teams.server.url}/token",
            "--openid-url", f"{self.teams.server.url}/openid",
            "--staging-dir", str(self.state / "teams-staging"),
            "--allow-loopback-http",
        ])
        wait_for(f"{self.label} Teams sense connected", self.connected)

    def restart_fixture(self) -> None:
        stopped = []
        for child in (self.sense, self.daemon):
            if child.poll() is None:
                child.terminate()
            child.wait(timeout=20)
            stopped.append({"pid": child.pid, "exit_code": child.returncode})
        save(self.output / "recovery-restart.json", stopped)
        self.start_processes()

    def connected(self) -> bool:
        if self.sense.poll() is not None:
            raise RuntimeError(f"{self.label}: released Teams sense exited")
        status, body = self.control("GET", "/v1/senses")
        return status == 200 and any(
            s.get("id") == "teams" and s.get("connected") for s in body.get("senses", [])
        )

    def health(self) -> dict[str, Any]:
        status, body = li.http_request("GET", f"http://127.0.0.1:{self.port}/health", timeout=5)
        return {"http_status": status, "body": body, "elapsed_seconds": time.monotonic() - START}

    def doctor(self, phase: str) -> dict[str, Any]:
        command = [str(self.bins / "ouro-v2"), "--bundle", str(self.bundle), "doctor", "--json"]
        result = subprocess.run(command, stdin=subprocess.DEVNULL, capture_output=True,
                                text=True, env=self.env, cwd=self.root, timeout=OBSERVE_SECONDS)
        (self.output / f"doctor-{phase}.txt").write_text(result.stdout + result.stderr)
        data = {"exit_code": result.returncode, "data": json.loads(result.stdout)}
        save(self.output / f"doctor-{phase}.json", data)
        lines = data["data"]["data"]["lines"]
        return {"exit_code": result.returncode,
                "teams_line": next(line for line in lines if line["area"] == "teams")}

    def save_turn(self, key: str, stream: Any) -> None:
        save(self.output / f"turn-{key}.json", {
            "http_status": stream.status, "refusal": stream.refusal, "failure": stream.failure,
            "closed": stream.closed.is_set(),
            "events": [{"name": e.name, "data": e.data} for e in stream.snapshot()],
            "text": stream.text(),
        })

    def journal(self, key: str) -> Any:
        with sqlite3.connect(f"file:{self.state / 'ouro.db'}?mode=ro", uri=True) as db:
            return db.execute(
                "SELECT status, attempts, last_error FROM turn_attempts WHERE inbound_key = ?", (key,)
            ).fetchall()

    def turn(self, key: str, wait: bool = True) -> Any:
        desc = self.descriptor()
        if desc is None:
            raise RuntimeError("No daemon descriptor for the turn.")
        stream = li.TurnStream(desc["addr"], desc["token"], {
            "session": f"cli:synthetic-{self.label}", "message": f"Fictional request {key}.",
            "inbound_key": key,
        }, timeout=OBSERVE_SECONDS)
        self.streams.append(stream)
        if wait and not stream.wait_closed(OBSERVE_SECONDS):
            self.control("POST", f"/v1/turns/cli:synthetic-{self.label}/cancel", {})
            raise RuntimeError(f"{key}: control turn did not close")
        self.save_turn(key, stream)
        return stream

    def close(self) -> None:
        cleanup = []
        for child, log, command in reversed(self.processes):
            # Popen retains the exact owned process identity; never stop by a name.
            if child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=20)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait(timeout=20)
            log.close()
            cleanup.append({"pid": child.pid, "command": command, "exit_code": child.returncode})
        self.model.stop()
        self.teams.server.stop()
        save(self.output / "cleanup.json", cleanup)
        save(self.output / "model-requests.json", [
            {"seq": r.seq, "model": r.body.get("model"), "status": r.status,
             "rule": r.rule, "final_text": r.final_text()}
            for r in self.model.requests
        ])
        save(self.output / "stand-in-calls.json", self.teams.calls)
        save(self.output / "created-paths.json", self.created + [
            str(p) for p in self.root.rglob("*")
        ])


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--version", choices=COMMITS, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    output = args.output.resolve()
    candidates = list((output / "release").rglob("ouro-v2"))
    if len(candidates) != 1:
        raise RuntimeError(f"Expected one official executable, found {len(candidates)}")
    bins = candidates[0].parent
    identities = {}
    for name in ("ouro-v2", "sense-teams"):
        result = subprocess.run([str(bins / name), "--version"], capture_output=True,
                                text=True, timeout=30, check=True)
        identities[name] = result.stdout.strip()
        save(output / "identities.json", identities)
        if f"2.0.{args.version}" not in result.stdout or COMMITS[args.version][:8] not in result.stdout:
            raise RuntimeError(f"Wrong official program identity: {identities[name]}")
    save(output / "identities.json", identities)
    root = Path(f"/tmp/ouro-health-3266-{args.version}")
    root.mkdir()
    copies = []
    report: dict[str, Any] = {
        "version": f"v2-2.0.{args.version}", "release_commit": COMMITS[args.version],
        "identities": identities, "scope": __doc__, "observations": {},
    }
    save(output / "report.json", report)
    try:
        for label in ("refused", "neighbor"):
            copy = Copy(label, root / label, bins, output)
            copies.append(copy)
            copy.start()
        refused, neighbor = copies
        observations = report["observations"]
        observations["initial"] = [c.health() for c in copies]
        observations["initial_doctor"] = [c.doctor("initial") for c in copies]
        initial_turns = [c.turn(f"{c.label}-initial") for c in copies]
        report["initial_answers"] = [s.text() for s in initial_turns]
        refused.model.default = li.Reply(status=401, error={
            "error": {"message": "Fictional model refused this synthetic sign-in."}
        })
        report["fault_started_seconds"] = time.monotonic() - START
        fault = refused.turn("refused-fault", wait=False)
        report["refused_turn"] = {"status": fault.status, "text": fault.text()}
        wait_for("actual model HTTP 401", lambda: any(r.status == 401 for r in refused.model.requests))
        # The old reporting fault must remain observable across two heartbeats.
        # Evaluator, 2027-01-01: 32 s exceeds two published 15 s heartbeats.
        if args.version == "705":
            time.sleep(32)
        else:
            wait_for("refused-copy HTTP 503", lambda: refused.health()["http_status"] == 503)
        observations["refused"] = refused.health()
        observations["refused_doctor"] = refused.doctor("refused")
        report["waiting_journal"] = refused.journal("refused-fault")
        refused.save_turn("refused-fault-waiting", fault)
        answer = neighbor.turn("neighbor-during-refusal")
        report["neighbor_answer"] = answer.text()
        observations["neighbor_during_refusal"] = neighbor.health()
        observations["neighbor_doctor"] = neighbor.doctor("during-refusal")
        observations["refused_after_neighbor"] = refused.health()
        refused.model.default = li.Reply(text="Fictional refused copy recovered.")
        report["recovery_control"] = (
            "Restart only this disposable daemon and sense with the same fictional inline "
            "credential and unchanged bundle; replay the original inbound key. This is not "
            "real account renewal. reload_credential requires a stored credential, which "
            "this no-vault fixture deliberately does not have."
        )
        refused.restart_fixture()
        if not fault.wait_closed(OBSERVE_SECONDS):
            raise RuntimeError("The old control stream did not close after its owned daemon exited.")
        refused.save_turn("refused-fault-before-restart", fault)
        wait_for("original journal completion after disposable restart", lambda: (
            rows if (rows := refused.journal("refused-fault")) and rows[0][0] == "completed" else None
        ))
        calls_before_replay = len(refused.model.requests)
        resumed = refused.turn("refused-fault")
        refused.save_turn("refused-fault-recovered", resumed)
        report["original_recovery_answer"] = resumed.text()
        report["recovered_journal"] = refused.journal("refused-fault")
        report["original_replay"] = {
            "done_statuses": [e.data.get("status") for e in resumed.named("done")],
            "model_calls_before": calls_before_replay,
            "model_calls_after": len(refused.model.requests),
        }
        original_successes = [
            r for r in refused.model.requests
            if r.status == 200 and li.when_user_ends_with("Fictional request refused-fault.")(r)
        ]
        report["original_successful_model_answers"] = len(original_successes)
        recovered = refused.turn("refused-recovered")
        report["recovery_answer"] = recovered.text()
        wait_for("recovered-copy HTTP 200", lambda: refused.health()["http_status"] == 200)
        observations["recovered"] = refused.health()
        observations["recovered_doctor"] = refused.doctor("recovered")
        report["config_unchanged"] = [c.config_hash() == c.agent_hash for c in copies]
        report["actual_stream_done_counts"] = {
            "neighbor": len(answer.named("done")), "recovered": len(recovered.named("done")),
            "original_waiting": len(resumed.named("done")),
        }
        report["finished_at_utc"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
        report["elapsed_seconds"] = time.monotonic() - START
        report["checks"] = {
            "initial_healthy": all(h["http_status"] == 200 for h in observations["initial"]),
            "initial_actual_answers": all(report["initial_answers"]),
            "neighbor_stays_healthy": observations["neighbor_during_refusal"]["http_status"] == 200,
            "neighbor_actual_answer": bool(report["neighbor_answer"]),
            "recovery_actual_answer": bool(report["recovery_answer"]),
            "recovery_once": report["actual_stream_done_counts"]["recovered"] == 1,
            "original_journal_completed": (
                len(report["recovered_journal"]) == 1
                and report["recovered_journal"][0][0] == "completed"
                and report["original_successful_model_answers"] == 1
            ),
            "original_replay_deduplicated": (
                report["original_replay"]["done_statuses"] == ["duplicate"]
                and report["original_replay"]["model_calls_before"]
                == report["original_replay"]["model_calls_after"]
            ),
            "neighbor_doctor_teams_healthy": observations["neighbor_doctor"]["teams_line"]["ok"] is True,
            "recovered_doctor_teams_healthy": observations["recovered_doctor"]["teams_line"]["ok"] is True,
            "config_unchanged": all(report["config_unchanged"]),
        }
        body = observations["refused"]["body"]
        if args.version == "720":
            line = observations["refused_doctor"]["teams_line"]
            report["checks"].update({
                "refused_only_503": observations["refused"]["http_status"] == 503,
                "model_login_rejected": body.get("model_login_rejected") is True,
                "connected_transport_preserved": body.get("connected") is True and body.get("teams_ok") is True,
                "recovery_clears_rejection": observations["recovered"]["body"].get("model_login_rejected") is False,
                "doctor_refused_teams_red": line["ok"] is False,
                "doctor_sign_in_advice": (
                    "auth" in (line.get("fix") or "")
                    and "fictional-health-3266" in (line.get("fix") or "")
                ),
            })
        else:
            report["checks"]["old_false_healthy_reproduced"] = (
                observations["refused"]["http_status"] == 200 and body.get("ok") is True
            )
            report["checks"]["old_doctor_false_green"] = (
                observations["refused_doctor"]["teams_line"]["ok"] is True
            )
        return 0 if all(report["checks"].values()) else 1
    except Exception as error:
        report["fixture_or_product_failure"] = f"{type(error).__name__}: {error}"
        raise
    finally:
        try:
            for copy in reversed(copies):
                copy.close()
        finally:
            save(output / "report.json", report)
            print(json.dumps(report, indent=2))
            summary = os.environ.get("GITHUB_STEP_SUMMARY")
            if summary:
                with open(summary, "a", encoding="utf-8") as stream:
                    stream.write(f"## Official {report['version']}\n\n")
                    stream.write(f"Commit `{report['release_commit']}`. ")
                    stream.write("Actual daemon/Teams health and Doctor receipts are in the artifact. ")
                    stream.write("No signed ingress, address handoff, real account or shared installation.\n\n")
                    stream.write("```json\n" + json.dumps(report.get("checks", report), indent=2) + "\n```\n")


if __name__ == "__main__":
    raise SystemExit(main())
