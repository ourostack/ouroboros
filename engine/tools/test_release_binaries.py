"""Start native, isolated executables through the release verification door."""

import importlib.util
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tempfile
import textwrap
import unittest
from unittest import mock


SCRIPT = Path(__file__).with_name("package-release.py")
spec = importlib.util.spec_from_file_location("package_release", SCRIPT)
release = importlib.util.module_from_spec(spec)
spec.loader.exec_module(release)
VERSION = "v2-dryrun"
COMMIT = "1234567890abcdef1234567890abcdef12345678"
NAMES = (Path(__file__).parents[1] / "crates/ouro-core/release-binaries.txt").read_text().split()


class ReleaseBinaries(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.scratch = tempfile.TemporaryDirectory(prefix="ouro-release-native-")
        cls.addClassCleanup(cls.scratch.cleanup)
        root = Path(cls.scratch.name)
        source = root / "fixture.rs"
        source.write_text(r'''
fn main() {
    assert_eq!(std::env::args().nth(1).as_deref(), Some("--version"));
    let exe = std::env::current_exe().unwrap();
    let name = exe.file_stem().unwrap().to_str().unwrap();
    let output = std::fs::read_to_string(exe.with_extension("reply"))
        .unwrap_or_else(|_| format!("{} v2-dryrun (1234567890abcdef1234567890abcdef12345678)", name));
    if output == "crash" { panic!("synthetic startup crash"); }
    if output == "hang" { std::thread::sleep(std::time::Duration::from_secs(60)); }
    print!("{}\r\n", output);
}
''')
        cls.fixture = root / ("fixture.exe" if os.name == "nt" else "fixture")
        subprocess.run(["rustc", source, "-o", cls.fixture], check=True, timeout=60)

    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory(prefix="ouro-release-bin space-")
        self.addCleanup(self.scratch.cleanup)
        self.directory = Path(self.scratch.name)
        for name in NAMES:
            shutil.copy2(self.fixture, self.binary(name))

    def binary(self, name):
        return self.directory / (name + ".exe" if os.name == "nt" else name)

    def door(self):
        return subprocess.run(
            [sys.executable, "-B", SCRIPT, "verify-binaries", "--bin-dir", self.directory,
             "--version", VERSION, "--commit", COMMIT],
            capture_output=True, text=True, timeout=60,
        )

    def test_every_shipped_program_starts_with_its_own_identity(self):
        result = self.door()
        self.assertEqual(result.returncode, 0, result.stderr)
        for name in NAMES:
            self.assertIn(f"{name} {VERSION} ({COMMIT})", result.stdout)

    def test_each_missing_crashing_or_misidentified_program_fails_the_gate(self):
        for name in NAMES:
            binary = self.binary(name)
            for failure, output in (
                ("missing", None),
                ("crash", "crash"),
                ("identity", f"other {VERSION} ({COMMIT})"),
                ("version", f"{name} v2-wrong ({COMMIT})"),
                ("commit", f"{name} {VERSION} (wrong)"),
                ("extra output", f"{name} {VERSION} ({COMMIT})\nunexpected"),
                ("blank line", f"{name} {VERSION} ({COMMIT})\n"),
            ):
                with self.subTest(binary=name, failure=failure):
                    if output is None:
                        binary.unlink()
                    else:
                        binary.with_suffix(".reply").write_text(output)
                    result = self.door()
                    self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                    self.assertIn(name, result.stderr)
                    if failure == "crash":
                        self.assertIn("synthetic startup crash", result.stderr)
                    shutil.copy2(self.fixture, binary)
                    binary.with_suffix(".reply").unlink(missing_ok=True)

    def test_an_invalid_executable_fails_even_when_the_file_exists(self):
        self.binary("sense-mail").write_bytes(b"not an executable")
        result = self.door()
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("sense-mail", result.stderr)

    @unittest.skipIf(os.name == "nt", "Windows does not use Unix executable permissions")
    def test_a_non_executable_program_fails(self):
        self.binary("sense-telegram").chmod(0o600)
        result = self.door()
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("sense-telegram", result.stderr)

    def test_a_hanging_program_is_stopped_and_fails(self):
        self.binary("sense-voice").with_suffix(".reply").write_text("hang")
        with mock.patch.object(release, "VERSION_TIMEOUT_SECONDS", 0.2):
            with self.assertRaisesRegex(RuntimeError, "sense-voice.*timed out"):
                release.verify_binaries(self.directory, VERSION, COMMIT)

    @unittest.skipUnless(sys.platform == "darwin", "Exercises the Mac runner's real file command")
    def test_the_mac_gate_rejects_an_arm_binary_in_the_intel_package(self):
        workflow = (Path(__file__).parents[2] / ".github/workflows/rust-v2-release.yml").read_text()
        mac = workflow.split("\n  build-macos:\n", 1)[1]
        smoke = mac.split("      - name: Smoke-verify binaries\n", 1)[1]
        prefix = smoke.split("        run: |\n", 1)[1].split("          for t in ", 1)[0]
        inventory = self.directory / "engine/crates/ouro-core/release-binaries.txt"
        inventory.parent.mkdir(parents=True)
        inventory.write_text(" ".join(NAMES) + "\n")
        target = self.directory / "engine/target"
        binaries = target / "x86_64-apple-darwin/release"
        binaries.mkdir(parents=True)
        ahead = (Path(__file__).with_name("release_ahead_macos.sh")).read_text()
        setup = "INTEL=x86_64-apple-darwin\nread -ra BINS < " + ahead.split("\nread -ra BINS < ", 1)[1].split("\n", 1)[0]
        kind = next(line for line in ahead.splitlines() if "grep x86_64" in line)
        # Minimal Mach-O headers let the runner's file command identify the real CPU type.
        for cpu, subtype, accepted in ((0x01000007, 3, True), (0x0100000C, 0, False)):
            with self.subTest(cpu=cpu):
                header = struct.pack("<IiiIIIII", 0xFEEDFACF, cpu, subtype, 2, 0, 0, 0, 0)
                for name in NAMES:
                    (binaries / name).write_bytes(header)
                for gate, cwd in ((textwrap.dedent(prefix), target), (setup + "\n" + kind, self.directory)):
                    result = subprocess.run(
                        ["bash", "-e", "-o", "pipefail", "-c", gate],
                        cwd=cwd, capture_output=True, text=True, timeout=30,
                    )
                    self.assertEqual(result.returncode == 0, accepted, result.stdout + result.stderr)

    @unittest.skipUnless(sys.platform == "darwin", "Exercises the Mac queue's native startup gate")
    def test_the_mac_queue_starts_every_program_and_rejects_a_wrong_identity_or_missing_notes(self):
        ahead = Path(__file__).with_name("release_ahead_macos.sh").read_text()
        gate = "verify() {" + ahead.split("\nverify() {", 1)[1].split("\n}\n", 1)[0] + '\n}\nverify "$OUT"'
        commit = subprocess.run(["git", "rev-parse", "HEAD"], check=True, capture_output=True, text=True).stdout.strip()
        for name in NAMES:
            self.binary(name).with_suffix(".reply").write_text(f"{name} {VERSION} ({commit})")
        env = dict(os.environ, OUT=str(self.directory), OURO_V2_VERSION=VERSION)

        def verify():
            return subprocess.run(
                ["bash", "-e", "-o", "pipefail", "-c", gate],
                cwd=Path(__file__).parents[2], env=env, capture_output=True, text=True, timeout=30,
            )

        result = verify()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("ouro-v2 carries no change notes", result.stderr)

        # A real ouro-v2 has its change notes compiled in.
        with self.binary("ouro-v2").open("ab") as program:
            program.write(f'"version": "{VERSION}"'.encode())
        result = verify()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        self.binary("sense-mail").with_suffix(".reply").write_text(f"other {VERSION} ({commit})")
        result = verify()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("sense-mail", result.stderr)


if __name__ == "__main__":
    unittest.main()
