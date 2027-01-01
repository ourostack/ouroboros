#!/usr/bin/env python3
"""Runs the pinned cargo on a small workspace, so a toolchain that keeps its notes another way fails here first."""
import subprocess
import tempfile
import unittest
from pathlib import Path

from trim_cargo_cache import own_crates, trim

TOOLCHAIN = Path(__file__).resolve().parents[1] / "rust-toolchain.toml"


class TrimCargoCache(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.write("rust-toolchain.toml", TOOLCHAIN.read_text())
        self.write(".cargo/config.toml", '[source.crates-io]\nreplace-with = "here"\n[source.here]\ndirectory = "vendor"\n')
        self.crate("app", "app", "1.0.0", 'part = { path = "../part" }', "fn main() { part::hello() }", main="main.rs")
        self.crate("part", "part", "1.0.0", 'middle = "1"', "pub fn hello() { middle::hello() }")
        self.write("app/examples/show.rs", "fn main() {}")
        self.write("Cargo.toml", '[workspace]\nmembers = ["app", "part"]\nresolver = "2"\n')
        self.library("middle", "1.0.0", 'leaf = "1"', "pub fn hello() { leaf::hello() }")
        self.write("vendor/middle-1.0.0/build.rs", "fn main() {}")
        self.library("leaf", "1.0.0", "", "pub fn hello() {}")

    def write(self, name, text):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def crate(self, folder, name, version, needs, code, main="lib.rs"):
        self.write(f"{folder}/Cargo.toml", f'[package]\nname = "{name}"\nversion = "{version}"\nedition = "2021"\n[dependencies]\n{needs}\n')
        self.write(f"{folder}/src/{main}", code)

    def library(self, name, version, needs, code):
        self.crate(f"vendor/{name}-{version}", name, version, needs, code)
        self.write(f"vendor/{name}-{version}/.cargo-checksum.json", '{"files":{}}')

    def cargo(self, *args):
        done = subprocess.run(["cargo", *args, "--offline"], cwd=self.root, capture_output=True, text=True)
        self.assertEqual(done.returncode, 0, done.stderr)
        return done.stderr

    def checkout(self):
        """A new checkout's files are new. Returns when it was made."""
        for crate in ("app", "part"):
            for path in (self.root / crate).rglob("*.rs"):
                path.touch()
        return (self.root / "app/examples/show.rs").stat().st_mtime

    def build(self):
        self.cargo("build", "--all-targets")
        self.cargo("build", "--release", "--target-dir", "target/apart")

    def trim(self, began):
        trim(self.root / "target", own_crates(self.root / "Cargo.lock"), began)

    def kept(self, profile):
        folder = self.root / "target" / profile
        self.assertEqual([p.name for p in folder.iterdir() if not p.name.startswith(".")], ["build"])
        return sorted(unit.parent.name for unit in folder.glob("build/*/*"))

    def test_the_next_checkout_compiles_only_our_crates(self):
        began = self.checkout()
        self.build()
        self.trim(began)
        # `middle` is three units: its build script, what running that left, and the library.
        self.assertEqual(self.kept("debug"), ["leaf", "middle", "middle", "middle"])

        self.checkout()
        said = self.cargo("build", "--all-targets", "-v")
        self.assertIn("Fresh leaf", said)
        self.assertIn("Fresh middle", said)
        self.assertEqual({line.split()[1] for line in said.splitlines() if "Compiling" in line}, {"app", "part"})

    def test_a_replaced_library_goes_with_what_was_built_from_it(self):
        self.checkout()
        self.build()
        # Saved untrimmed, as before this rule. Then a run with another Cargo.lock starts from it.
        self.library("leaf", "1.0.1", "", "pub fn hello() {}")
        self.cargo("update", "leaf")
        self.assertIn('name = "leaf"\nversion = "1.0.1"', (self.root / "Cargo.lock").read_text())
        began = self.checkout()
        self.build()
        self.trim(began)
        for profile in ("debug", "apart/release"):
            self.assertEqual(self.kept(profile), ["leaf", "middle", "middle", "middle"])
        self.assertIn("Fresh leaf v1.0.1", self.cargo("build", "-v"))

    def test_it_deletes_nothing_when_this_run_built_none_of_our_crates(self):
        self.checkout()
        self.build()
        with self.assertRaises(SystemExit):
            self.trim(self.checkout())
        self.assertTrue(list(self.root.glob("target/debug/build/app/*")))
        self.assertTrue(list(self.root.glob("target/debug/build/leaf/*")))


if __name__ == "__main__":
    unittest.main()
