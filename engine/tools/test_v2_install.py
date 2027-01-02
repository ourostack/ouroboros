"""Drive the real binary against a private origin, installation and foreground daemon."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import unittest


ENGINE = Path(__file__).resolve().parents[1]
UPSTREAM = "git@github.com:ourostack/ouroboros.git"


class LocalInstall(unittest.TestCase):
    def setUp(self):
        (ENGINE / "target").mkdir(exist_ok=True)
        scratch = tempfile.TemporaryDirectory(dir=ENGINE / "target")
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.src = self.root / "src"
        self.src.mkdir()
        # The URL goes through the real Git client, but the transport serves only this fixture.
        ssh = self.root / "fixture-ssh"
        ssh.write_text('#!/bin/sh\nexec git upload-pack "$HOME/src"\n')
        ssh.chmod(0o700)
        self.installed = self.root / "bin" / "ouro-v2"
        self.installed.parent.mkdir()
        self.target = ENGINE / "target/install-tests"
        self.built = self.target / "debug/ouro-v2"
        self.env = dict(os.environ, HOME=str(self.root), TMPDIR=str(self.root), GIT_CONFIG_GLOBAL=os.devnull,
                        GIT_CEILING_DIRECTORIES=str(self.root),
                        GIT_SSH=str(ssh), GIT_SSH_VARIANT="ssh", GIT_ALLOW_PROTOCOL="ssh:file",
                        GIT_CONFIG_NOSYSTEM="1", CARGO_HOME=os.getenv("CARGO_HOME", str(Path.home() / ".cargo")),
                        RUSTUP_HOME=os.getenv("RUSTUP_HOME", str(Path.home() / ".rustup")),
                        # These tests need what gets installed, not its speed, and optimizing it took about half the job's
                        # time (#6010). `rust-v2-sim` optimizes the engine's shared crates before a merge; ouro-v2 and the
                        # senses are first optimized after it, by `rust-v2-release`, before anything is published.
                        CARGO_PROFILE_RELEASE_OPT_LEVEL="0", CARGO_PROFILE_RELEASE_LTO="off")
        for var in ("OURO_AGENT_HOME", "OURO_V2_VERSION", "OURO_BUILD_COMMIT", "GIT_DIR", "GIT_WORK_TREE", "GIT_SSH_COMMAND"):
            self.env.pop(var, None)
        self.git("init", "--quiet", "-b", "main")
        self.git("config", "user.name", "Test")
        self.git("config", "user.email", "test@example.invalid")
        self.git("remote", "add", "origin", UPSTREAM)
        engine = self.src / "engine"
        engine.mkdir()
        for name in ("Cargo.toml", "Cargo.lock", "rust-toolchain.toml", "build-commit.rs"):
            shutil.copy(ENGINE / name, engine)
        for name in ("crates", "senses", "words"):
            shutil.copytree(ENGINE / name, engine / name)
        self.git("add", ".")
        self.commit("base")
        self.git("fetch", "--quiet", "origin")

    def run_in_repo(self, *args, check=True):
        env = self.env if args[0] == "git" or "update" in args else dict(self.env, PATH="")
        return subprocess.run(args, cwd=self.src, env=env, check=check,
                              capture_output=True, text=True, timeout=600 if "update" in args else 30)

    def git(self, *args):
        return self.run_in_repo("git", *args).stdout.strip()

    def commit(self, message):
        self.git("commit", "--quiet", "--allow-empty", "-m", message)
        return self.git("rev-parse", "HEAD")

    def build(self, *extra_bins):
        subprocess.run(["cargo", "build", "--quiet", "--locked", "--bin", "ouro-v2",
                        *(arg for name in extra_bins for arg in ("--bin", name)),
                        "--target-dir", self.target], check=True, cwd=self.src / "engine", env=self.env)

    def install(self, *flags):
        return self.run_in_repo(self.built, "update", "--from-main", "--install-dir",
                                self.installed.parent, *flags, check=False)

    def test_shallow_and_source_archive_builds_never_guess_ancestry_from_a_release_label(self):
        old = self.git("rev-parse", "HEAD")
        fork = self.commit("fork point")
        self.commit("fix")
        self.git("clone", "--quiet", "--depth=2", self.src.as_uri(), "../shallow")
        self.src = self.root / "shallow"
        self.git("fetch", "--quiet", "--depth=1", "origin", old)
        self.git("remote", "set-url", "origin", UPSTREAM)
        self.git("config", "user.name", "Test")
        self.git("config", "user.email", "test@example.invalid")
        self.git("checkout", "--quiet", old)
        self.env["OURO_V2_VERSION"] = "v2-alpha.42"
        self.build()
        data = json.loads(self.run_in_repo(self.built, "--version", "--json").stdout)["data"]
        self.assertEqual(data["version"], "v2-alpha.42")
        self.assertEqual(data["commit"], old)
        self.assertIsNone(data["on_main"])
        # This checkout can't tell, but origin can: the install gets as far as building.
        cargo = self.root / "cargo"
        cargo.write_text("#!/bin/sh\nexit 1\n")
        cargo.chmod(0o700)
        env = self.env
        self.env = dict(env, PATH=f"{self.root}:{env['PATH']}")
        self.assertIn("cargo build", self.install().stderr)
        self.env = env
        self.git("checkout", "--quiet", fork)
        self.commit("unmerged")
        self.build()
        data = json.loads(self.run_in_repo(self.built, "--version", "--json").stdout)["data"]
        self.assertIs(data["on_main"], False, "both sides back to the fork are present")
        (self.src / ".git").rename(self.root / "saved-git")
        self.build()
        data = json.loads(self.run_in_repo(self.built, "--version", "--json").stdout)["data"]
        self.assertEqual(data["commit"], "unknown")
        self.assertIsNone(data["on_main"])
        self.assertEqual(self.install().returncode, 1)
        # Container builds get a commit without a checkout, not proof of main ancestry.
        self.env["OURO_BUILD_COMMIT"] = old
        self.build()
        self.assertEqual(self.run_in_repo(self.built, "--version").stdout.strip(),
                         f"ouro-v2 v2-alpha.42 ({old})")
        data = json.loads(self.run_in_repo(self.built, "--version", "--json").stdout)["data"]
        self.assertEqual(data["commit"], old)
        self.assertIsNone(data["on_main"])
        self.assertEqual(self.install().returncode, 1)
        self.assertFalse(self.installed.exists())

    def test_only_a_clean_commit_on_main_can_replace_an_install(self):
        self.installed.write_bytes(b"current")
        self.git("switch", "--quiet", "-c", "topic")
        self.commit("unmerged")
        self.build()
        # A new checkout has no packed refs. Waiting for that file, cargo compiled the engine again at every command (#6620).
        self.assertFalse((self.src / ".git/packed-refs").exists())
        again = subprocess.run(["cargo", "build", "--verbose", "--locked", "--bin", "ouro-v2", "--target-dir", self.target],
                               check=True, cwd=self.src / "engine", env=self.env, capture_output=True, text=True)
        self.assertIn("Fresh ouro-cli ", again.stderr)
        refusal = self.install()
        self.assertEqual(refusal.returncode, 1, refusal.stderr)
        self.assertIn("is not on origin/main", refusal.stderr)
        print(refusal.stderr.strip())
        self.assertEqual(json.loads(self.install("--json").stdout)["error"]["code"], "update_failed")
        self.assertEqual(self.installed.read_bytes(), b"current")
        self.git("switch", "--quiet", "main")
        self.build("sense-imessage")
        sense = self.installed.parent / "sense-imessage"
        previous = self.built.parent / sense.name
        shutil.copy(previous, sense)
        shutil.copy(self.built, self.root / "old-engine")
        old = self.git("rev-parse", "HEAD")
        # Cargo reads package metadata before running the shared build script. Have the
        # fixture restore the manifest at that exact boundary, before the clean stamp.
        crates = self.src / "engine/crates"
        stamp = self.src / "engine/build-commit.rs"
        stamp.write_text(stamp.read_text().replace("fn main() {", """fn main() {
            let saved = Path::new("../../../.git/saved-manifest");
            if saved.exists() { std::fs::rename(saved, "../ouro-cli/Cargo.toml").unwrap(); }
        """, 1))
        entry = crates / "ouro-cli/src/main.rs"
        entry.write_text(entry.read_text().replace("fn main() {", """fn main() {
            eprint!("{}", env!("CARGO_PKG_DESCRIPTION"));
        """, 1))
        # Model a debug caller with an outdated embedded inventory. The checked source tree still ships every sense.
        inventory = crates / "ouro-core/src/build.rs"
        inventory.write_text(inventory.read_text().replace(
            'include_str!("../release-binaries.txt")',
            '(if cfg!(debug_assertions) { "ouro-v2" } else { include_str!("../release-binaries.txt") })'))
        self.git("add", "engine/crates", "engine/build-commit.rs")
        tip = self.commit("fix")
        self.git("fetch", "--quiet", "origin")
        self.git("checkout", "--quiet", tip)
        manifest = crates / "ouro-cli/Cargo.toml"
        shutil.copy2(manifest, self.src / ".git/saved-manifest")
        manifest.write_text(manifest.read_text().replace("[package]", '[package]\ndescription = "stale input"', 1))
        self.build()
        caller = self.run_in_repo(self.built, "--version", "--json")
        self.assertIn("stale input", caller.stderr)
        self.assertIs(json.loads(caller.stdout)["data"]["dirty"], False)
        # Main moves on after this build; what was built still installs.
        moved = self.git("commit-tree", f"{tip}^{{tree}}", "-p", tip, "-m", "moved on")
        self.git("update-ref", "refs/heads/main", moved)
        # An agent on the build being replaced has to end up on the new one.
        shutil.copy(self.root / "old-engine", self.installed)
        stop = self.start_daemon("behind")
        self.env["OURO_AGENT_HOME"] = str(self.root)
        result = self.install("--json")
        del self.env["OURO_AGENT_HOME"]
        stop()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        [restart] = json.loads(result.stdout)["data"]["restarts"]
        self.assertEqual((restart["agent"], restart["behind"]), ("behind", ["daemon"]))
        # No launchd job runs this one, so the answer says how to finish.
        self.assertFalse(restart["restart_submitted"])
        self.assertIn("behind still runs the old daemon", json.loads(result.stdout)["summary"])
        self.assertIn("ouro-v2 restart --agent behind", json.dumps(json.loads(result.stdout)["next"]))
        print(json.loads(result.stdout)["summary"])
        self.assertIn(f"from {tip}, 1 commit behind origin/main", json.loads(result.stdout)["summary"])
        self.assertEqual(json.loads(result.stdout)["data"]["engine"]["commits_behind_main"], 1)
        shipped = (ENGINE / "crates/ouro-core/release-binaries.txt").read_text().split()
        report = json.loads(result.stdout)["data"]
        self.assertCountEqual(report["installed_binaries"], shipped)
        self.assertTrue(report["verified"])
        installed = self.run_in_repo(self.installed, "--version", "--json")
        self.assertNotIn("stale input", installed.stderr, "never publish the caller's cached output")
        data = json.loads(installed.stdout)["data"]
        self.assertEqual(data["commit"], tip)
        self.assertTrue(data["on_main"])
        for name in shipped:
            version = self.run_in_repo(self.installed.parent / name, "--version").stdout.strip()
            self.assertEqual(version, f"{name} {data['version']} ({tip})")
            print(version)
        again = json.loads(self.install("--json").stdout)
        self.assertEqual(again["data"]["installed_binaries"], [], "it already holds this commit")
        self.assertIn(f"already has {tip}, 1 commit behind origin/main", again["summary"])
        if sys.platform == "linux":
            from installed_a2a import check_file_delivery
            check_file_delivery(self, self.installed.parent, self.root)
        self.check_failed_installs(previous)
        self.start_daemon()
        for binary, stale in ((sense, False), (previous, True), (sense.with_suffix(".saved"), False)):
            if stale:
                sense.rename(sense.with_suffix(".saved"))
                shutil.copy(binary, sense)
            elif binary != sense:
                binary.replace(sense)
            for action in ("status", "doctor"):
                args = (self.installed, action, "--bundle", "../lab.ouro")
                result, build = self.ask_for_build(*args)
                self.assertEqual(build["ok"], not stale, build)
                text = self.ask_for_build_text(*args).stdout
                self.assertEqual("older than the daemon" in text, stale, text)
                if stale:
                    self.assertEqual(result.returncode, 3 if action == "doctor" else 0)
                    self.assertEqual(build["sense_issues"], [
                        {"binary": sense.name, "source": "installed", "commit": old, "problem": "older"}
                    ])
                    self.assertIn("sense-imessage", text)
                    self.assertIn("cargo run --locked --bin ouro-v2 -- update --from-main", text)
                    print(build["says"])
        for origin in (".", "git@github.com:fork/ouroboros.git", "https://github.com/ourostack/ouroboros.git.bad"):
            self.git("remote", "set-url", "origin", origin)
            refused = self.install()
            self.assertIn("ourostack/ouroboros", refused.stderr)
            self.assertEqual(refused.returncode, 1)
        self.git("remote", "set-url", "origin", UPSTREAM)
        # No intervening rebuild: an old clean stamp is not sufficient.
        untracked = self.src / "engine/crates/ouro-cli/src/new.rs"
        untracked.write_text("// not in the commit\n")
        self.assertEqual(self.install().returncode, 1)
        untracked.unlink()
        source = self.src / "engine/crates/ouro-cli/src/main.rs"
        with source.open("a") as src:
            src.write("\n// local change\n")
        self.assertEqual(self.install().returncode, 1)
        self.build()
        self.assertEqual(self.install().returncode, 1)
        self.assertFalse(json.loads(self.run_in_repo(self.installed, "-V", "--json").stdout)["data"]["dirty"])

    def check_failed_installs(self, previous):
        # Reuse the real artifacts, injecting one fault after Cargo would normally finish.
        cargo = self.root / "cargo"
        cargo.write_text("""#!/bin/sh
set -eu
dest="$CARGO_TARGET_DIR/release"
mkdir -p "$dest"
cp "$HOME"/good/* "$dest/"
case "$FAULT" in
    missing) rm "$dest/sense-imessage" ;;
    mixed) cp "$HOME/old" "$dest/sense-imessage" ;;
    wrong) cp "$dest/sense-ahp" "$dest/sense-imessage" ;;
    failed) exit 1 ;;
esac
""")
        cargo.chmod(0o700)
        shutil.copy(previous, self.root / "old")
        dest = self.installed.parent
        dest.rename(self.root / "good")
        dest.mkdir()
        self.installed.write_bytes(b"current")
        (dest / "sense-a2a").write_bytes(b"previous")
        (dest / "sense-a2a.bak").write_bytes(b"saved")
        (dest / "sense-voice").mkdir()
        env = self.env
        for fault in ("missing", "mixed", "wrong", "failed", "rollback"):
            self.env = dict(env, FAULT=fault, PATH=f"{self.root}:{env['PATH']}")
            result = self.install("--json")
            self.assertEqual(result.returncode, 1, result.stdout)
            problem = json.loads(result.stdout)["error"]["problem"]
            self.assertIn({"failed": "cargo build", "rollback": "sense-voice"}.get(fault, "sense-imessage"), problem)
            self.assertEqual(self.installed.read_bytes(), b"current")
            self.assertEqual((dest / "sense-a2a").read_bytes(), b"previous")
            self.assertEqual((dest / "sense-a2a.bak").read_bytes(), b"saved")
            self.assertEqual(sorted(p.name for p in dest.iterdir()),
                             ["ouro-v2", "sense-a2a", "sense-a2a.bak", "sense-voice"])
        self.env = env
        shutil.rmtree(dest)
        (self.root / "good").rename(dest)

    def test_doctor_compares_the_daemon_with_its_replacement_even_from_a_third_cli(self):
        self.git("switch", "--quiet", "-c", "topic")
        branch = self.commit("unmerged")
        self.git("switch", "--quiet", "main")
        fix = self.commit("fix")
        self.git("fetch", "--quiet", "origin")
        self.git("switch", "--quiet", "topic")
        self.build()
        shutil.copy(self.built, self.installed)
        self.git("switch", "--quiet", "main")
        self.build()
        self.start_daemon()
        before = self.run_in_repo(self.built, "doctor", "--bundle", "../lab.ouro", "--json", check=False)
        self.assertEqual(before.returncode, 3)
        self.assertEqual(json.loads(before.stdout)["data"]["build"]["missing_commits"], [fix])
        # Reproduce an atomic update: the daemon still runs the previous image.
        staged = self.installed.with_suffix(".new")
        shutil.copy(self.built, staged)
        staged.replace(self.installed)
        other = self.commit("another change")
        self.build()
        for action, code in (("doctor", 3), ("status", 0)):
            args = (self.built, action, "--bundle", "../lab.ouro")
            result = self.ask_for_build_text(*args)
            self.assertEqual(result.returncode, code, result.stdout + result.stderr)
            self.assertIn(branch[:9], result.stdout)
            self.assertIn(fix[:9], result.stdout)
            if action == "doctor":
                print(result.stdout.strip())
            else:
                print(next(line for line in result.stdout.splitlines() if line.startswith("  build:")))
            result, build = self.ask_for_build(*args)
            obj = json.loads(result.stdout)["data"]
            running = {b["binary"]: b["commit"] for b in build["running"]}
            self.assertEqual(running["daemon"], branch)
            self.assertEqual(running["ouro-v2"], other)
            self.assertEqual(build["installed"]["commit"], fix)
            self.assertEqual(build["missing_commits"], [fix])
            self.assertFalse(build["ok"])
            if action == "doctor":
                self.assertFalse(obj["ok"])
                self.assertEqual(sum(line["area"] == "build" for line in obj["lines"]), 1)
            else:
                self.assertTrue(obj["daemon_running"])
                self.assertEqual(obj["engine"]["commit"], branch)

    def ask_for_build(self, *args):
        # `status` leaves `build` out while the daemon is starting or slow to answer.
        deadline = time.monotonic() + 60
        while True:
            result = self.run_in_repo(*args, "--json", check=False)
            build = (json.loads(result.stdout).get("data") or {}).get("build")
            if build is not None:
                return result, build
            self.assertLess(time.monotonic(), deadline, result.stdout + result.stderr)
            time.sleep(0.2)

    def ask_for_build_text(self, *args):
        # `doctor` reports the build even when the daemon doesn't answer; `status` doesn't.
        deadline = time.monotonic() + 60
        while True:
            result = self.run_in_repo(*args, check=False)
            if "status" not in args or "\n  build: " in result.stdout:
                return result
            self.assertLess(time.monotonic(), deadline, result.stdout + result.stderr)
            time.sleep(0.2)

    def start_daemon(self, name="lab"):
        bundle = self.root / f"{name}.ouro"
        (bundle / "psyche").mkdir(parents=True)
        lane = {"provider": "synthetic", "model": "m1"}
        (bundle / "agent.json").write_text(json.dumps({"name": name, "outward": lane,
                                                      "inner": lane, "senses": {"cli": {"enabled": True}}}))
        (bundle / "psyche/SOUL.md").write_text("I answer.")
        child = subprocess.Popen([self.installed, "up", "--bundle", f"../{name}.ouro", "--synthetic",
                                  "--foreground", "--sense-socket", f"../{name}.sock"],
                                 cwd=self.src, env=dict(self.env, PATH=""), stdout=subprocess.DEVNULL)

        def stop():
            if child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()
        self.addCleanup(stop)
        deadline = time.monotonic() + 10
        while not (bundle / "state/daemon.json").exists():
            self.assertIsNone(child.poll(), "daemon exited during startup")
            self.assertLess(time.monotonic(), deadline, "daemon did not start")
            time.sleep(0.05)
        return stop


if __name__ == "__main__":
    unittest.main()
