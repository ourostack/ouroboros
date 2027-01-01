"""Nonmerging, synthetic-only evaluation of two exact release-source trees."""

import hashlib
import json
import subprocess
import sys
from pathlib import Path


RELEASES = {
    "v2-2.0.591": "11275612a74b2b7844cd3e2a9e1a93fdef4a1dc3",
    "v2-2.0.683": "906d88de1600ccaafbc91b22dcc692c5b063e6ad",
}
CASES = {
    "accepted",
    "refused",
    "unavailable",
    "empty-listing",
    "malformed-listing",
    "policy-denied",
    "rate-limited",
    "timeout",
    "offline",
    "concurrent-reporting-write-isolation",
}
OLD_ADAPTER = """
    fn collect(bundle: &Bundle, creds: &CredentialManager, _: &BuildContext) -> Value {
        let (found, readable) = super::check_with_readable(
            bundle, creds, Ok("fable".into()), |_| panic!("unexpected vault path"),
        );
        let mut data = json!({"vault_provider_copies": readable});
        crate::doctor_fix::add_findings(&mut data, &found);
        data
    }
"""
NEW_ADAPTER = """
    fn collect(bundle: &Bundle, creds: &CredentialManager, ctx: &BuildContext) -> Value {
        let mut data = json!({});
        let found = super::check_copies(
            &mut data, bundle, creds, ctx, Ok("fable".into()),
            |_| panic!("unexpected vault path"),
        );
        crate::doctor_fix::add_findings(&mut data, &found);
        data
    }
"""


def git(root, *args):
    return subprocess.check_output(
        ["git", "-C", str(root), *args], text=True
    ).strip()


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def prepare(root, tag, evidence):
    expected = RELEASES[tag]
    actual = git(root, "rev-parse", "HEAD")
    if actual != expected or git(root, "status", "--porcelain"):
        raise RuntimeError("release checkout must be clean and at the exact recorded commit")
    evidence.mkdir(parents=True, exist_ok=False)
    source = root / "engine/crates/ouro-cli/src/doctor_custody.rs"
    harness_path = Path(__file__).with_name("walk.rs")
    original = source.read_bytes()
    harness = harness_path.read_text(encoding="utf-8")
    harness = harness.replace('"RELEASE_TAG"', json.dumps(tag))
    harness = harness.replace('"RELEASE_COMMIT"', json.dumps(expected))
    old = tag == "v2-2.0.591"
    harness = harness.replace("const OLD: bool = false;", f"const OLD: bool = {str(old).lower()};")
    harness = harness.replace("// RELEASE_ADAPTER", OLD_ADAPTER if old else NEW_ADAPTER)
    source.write_bytes(original + b"\n" + harness.encode("utf-8"))
    changed = git(root, "diff", "--name-only").splitlines()
    if changed != ["engine/crates/ouro-cli/src/doctor_custody.rs"]:
        raise RuntimeError(f"unexpected source delta: {changed}")
    if not source.read_bytes().startswith(original):
        raise RuntimeError("evaluator must only append; production bytes changed")
    manifest = {
        "tag": tag,
        "release_commit": actual,
        "kind": "source-built release code with append-only test module, not an installed archive",
        "probe_commit": git(Path(__file__).resolve().parents[3], "rev-parse", "HEAD"),
        "original_source_sha256": hashlib.sha256(original).hexdigest(),
        "evaluated_source_sha256": digest(source),
        "harness_sha256": digest(harness_path),
        "lockfile_sha256": digest(root / "engine/Cargo.lock"),
        "toolchain_sha256": digest(root / "engine/rust-toolchain.toml"),
        "source_delta": changed,
        "limits": "No real stores, credentials, provider endpoints, sign-in or model services. No installation.",
    }
    (evidence / "source.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    (evidence / "evaluator.rs").write_text(harness, encoding="utf-8")
    print(json.dumps(manifest, indent=2))


def collect(root, tag, evidence):
    log = (evidence / "cargo.log").read_text(encoding="utf-8")
    receipts = []
    retention = []
    for line in log.splitlines():
        if "RECEIPT_3632 " in line:
            receipts.append(json.loads(line.split("RECEIPT_3632 ", 1)[1]))
        if "RETENTION_3632 " in line:
            retention.append(json.loads(line.split("RETENTION_3632 ", 1)[1]))
    (evidence / "observations.json").write_text(
        json.dumps(receipts, indent=2) + "\n", encoding="utf-8"
    )
    if len(receipts) != len(CASES) or {r["case"] for r in receipts} != CASES:
        raise RuntimeError(f"incomplete actual observations: {len(receipts)} receipts")
    if any(r["tag"] != tag or r["release_commit"] != RELEASES[tag] for r in receipts):
        raise RuntimeError("receipt release identity mismatch")
    if len(retention) != 1 or retention[0]["tag"] != tag:
        raise RuntimeError("missing actual refusal-retention observation")
    (evidence / "retention.json").write_text(
        json.dumps(retention[0], indent=2) + "\n", encoding="utf-8"
    )
    if git(root, "diff", "--name-only") != "engine/crates/ouro-cli/src/doctor_custody.rs":
        raise RuntimeError("release tree changed outside the append-only evaluator")
    if "test result: ok." not in log or "2 passed;" not in log:
        raise RuntimeError("the two selected evaluator tests did not both pass")
    summary = [
        f"## {tag}: actual synthetic release-source observations",
        "",
        "Not an installed-release binary, real provider acceptance or automatic-save safety proof.",
        "",
        "| Case | Custody | Backup requests | Lane answers | Reporter saves |",
        "| --- | --- | ---: | ---: | ---: |",
    ]
    for receipt in receipts:
        summary.append(
            f"| {receipt['case']} | {receipt['custody_status']} | "
            f"{receipt['backup_requests']} | {receipt['lane_answers']} | "
            f"{receipt['reporter_saves']} |"
        )
    text = "\n".join(summary) + "\n"
    (evidence / "summary.md").write_text(text, encoding="utf-8")
    print(text)


if __name__ == "__main__":
    mode, root_arg, tag_arg, evidence_arg = sys.argv[1:]
    {"prepare": prepare, "collect": collect}[mode](
        Path(root_arg).resolve(), tag_arg, Path(evidence_arg).resolve()
    )
