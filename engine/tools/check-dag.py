#!/usr/bin/env python3
"""Rejects cycles and forbidden workspace edges (RFC 0001 section 2), and tests that would build
a second integration test binary for their crate or not run at all.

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
    "sense-a2a": {"ouro-sense-sdk"},
    "ouro-cli": {"ouro-core", "ouro-arc", "ouro-mind", "ouro-providers", "ouro-daemon", "ouro-mcp"},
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

    # Each file directly in tests/ links the whole crate again, tens of MB per checkout.
    for name, pkg in sorted(members.items()):
        tests = [pathlib.Path(t["src_path"]) for t in pkg["targets"] if "test" in t["kind"]]
        if len(tests) > 1:
            errors.append(
                f"{name}: {len(tests)} integration test binaries; move each file in tests/ to "
                f"tests/{name}/ and add its `mod` line to tests/{name}/main.rs"
            )
        for main_rs in (t for t in tests if t.name == "main.rs"):
            declared = set(re.findall(r"^mod (\w+);", main_rs.read_text(), re.M)) | {"main"}
            for path in sorted(main_rs.parent.glob("*.rs")):
                if path.stem not in declared:
                    errors.append(f"{name}: {path.name} never runs; add its `mod` line to {main_rs}")

    if errors:
        print("\n".join(errors))
        sys.exit(1)
    print(f"dependency graph ok: {len(graph)} crates, acyclic, no forbidden edges, one test binary each")


main(sys.argv)
