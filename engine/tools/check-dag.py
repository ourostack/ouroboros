#!/usr/bin/env python3
"""Rejects cycles and forbidden workspace edges (RFC 0001 section 2), and test files that
would build a second integration test binary for their crate or never run.

Usage:
  check-dag.py <cargo-metadata-no-deps.json>
  check-dag.py                               (invokes `cargo metadata` directly)
"""
import json
import pathlib
import re
import subprocess
import sys

# Allowed direct workspace dependencies per crate.
ALLOWED = {
    "ouro-core": set(),
    "ouro-arc": {"ouro-core"},
    "ouro-mind": {"ouro-core", "ouro-arc"},
    "ouro-vault": {"ouro-core"},
    "ouro-providers": {"ouro-core"},
    "ouro-sandbox": {"ouro-core"},
    "ouro-mcp": {"ouro-core"},
    "ouro-hands": {"ouro-core", "ouro-arc", "ouro-sandbox"},
    "ouro-daemon": {
        "ouro-core",
        "ouro-arc",
        "ouro-mind",
        "ouro-providers",
        "ouro-sandbox",
        "ouro-hands",
        "ouro-mcp",
        "ouro-sense-host",
        "ouro-sense-sdk",
        "ouro-vault",
    },
    "ouro-sense-sdk": {"ouro-core"},
    "ouro-chat-sense": {"ouro-sense-sdk"},
    "ouro-voice-sense": {"ouro-sense-sdk"},
    "ouro-sense-host": {"ouro-core", "ouro-arc", "ouro-mind", "ouro-sense-sdk"},
    # Plugins speak Sense Protocol only: never core, mind, arc, providers or daemon.
    "sense-ahp": {"ouro-sense-sdk"},
    "sense-teams": {"ouro-sense-sdk", "ouro-chat-sense"},
    "sense-imessage": {"ouro-sense-sdk", "ouro-chat-sense"},
    "sense-telegram": {"ouro-sense-sdk", "ouro-chat-sense"},
    "sense-mail": {"ouro-sense-sdk"},
    "sense-voice": {"ouro-sense-sdk", "ouro-voice-sense"},
    # a2a also keeps a copy of its key in the agent's vault.
    "sense-a2a": {"ouro-core", "ouro-sense-sdk", "ouro-vault"},
    "ouro-cli": {"ouro-core", "ouro-arc", "ouro-mind", "ouro-providers", "ouro-daemon", "ouro-mcp", "ouro-vault"},
    # Layer 5 (CI & verification): strictly acyclic downward edges only.
    "ouro-sim": {"ouro-core", "ouro-arc", "ouro-mind", "ouro-sense-sdk", "ouro-sense-host"},
    "ouro-eval": {
        "ouro-core",
        "ouro-arc",
        "ouro-mind",
        "ouro-sandbox",
        "ouro-daemon",
        "ouro-sense-sdk",
        "ouro-sense-host",
    },
}


def load_metadata(argv):
    if len(argv) >= 2:
        with open(argv[1]) as handle:
            return json.load(handle)
    manifest = pathlib.Path(__file__).resolve().parent.parent / "Cargo.toml"
    out = subprocess.check_output(
        [
            "cargo",
            "metadata",
            "--manifest-path",
            str(manifest),
            "--format-version",
            "1",
            "--no-deps",
        ],
        text=True,
    )
    return json.loads(out)


def main(argv):
    meta = load_metadata(argv)
    members = {p["name"]: p for p in meta["packages"]}
    graph = {}
    errors = []
    for name, pkg in members.items():
        deps = {
            d["name"]
            for d in pkg["dependencies"]
            if d["name"] in members and d["kind"] != "dev"
        }
        graph[name] = deps
        if name not in ALLOWED:
            errors.append(f"{name}: not in the layer inventory; add it to tools/check-dag.py")
            continue
        for extra in sorted(deps - ALLOWED[name]):
            errors.append(f"{name} must not depend on {extra}")

    state = {}

    def visit(node, stack):
        if state.get(node) == 2:
            return
        if state.get(node) == 1:
            errors.append("cycle: " + " -> ".join(stack + [node]))
            return
        state[node] = 1
        for dep in sorted(graph.get(node, ())):
            visit(dep, stack + [node])
        state[node] = 2

    for node in sorted(graph):
        visit(node, [])

    # Each integration test binary links the whole crate again, tens of MB in every checkout.
    for name, pkg in sorted(members.items()):
        tests = pathlib.Path(pkg["manifest_path"]).parent / "tests"
        files = {path.stem for path in tests.glob("*.rs")}
        if sum("test" in target["kind"] for target in pkg["targets"]) > 1:
            errors.append(f"{name}: builds {len(files)} test binaries; list them in tests/main.rs, as ouro-daemon does")
        elif "main" in files:
            listed = re.findall(r"^mod (\w+);", (tests / "main.rs").read_text(), re.M)
            for stem in sorted(files - {"main", *listed}):
                errors.append(f"{name}: tests/{stem}.rs never runs; add `mod {stem};` to {tests}/main.rs")
            # A test re-running its own binary by a bare name matches nothing, so its helper never starts.
            for stem in sorted(files - {"main"}):
                for bare in re.findall(r'"--exact",\s*"(\w+)"', (tests / f"{stem}.rs").read_text()):
                    errors.append(f"{name}: tests/{stem}.rs re-runs `{bare}`, which matches no test; name it `{stem}::{bare}`")

    if errors:
        print("\n".join(errors))
        sys.exit(1)
    print(f"dependency graph ok: {len(graph)} crates, acyclic, no forbidden edges, one test binary each")


main(sys.argv)
