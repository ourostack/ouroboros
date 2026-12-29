"""Disposable-runner proof: no real credentials, keychains, or identities."""
import json
import os
import pathlib
import re
import subprocess
import time

root = pathlib.Path.cwd()
temp = pathlib.Path(os.environ["RUNNER_TEMP"]) / "issue-5023"
temp.mkdir()
home = pathlib.Path.home()
env = dict(os.environ)
keychain = temp / "proof.keychain-db"
password = "Disposable-proof-only1!"


def security(*args):
    return subprocess.run(
        ["security", *map(str, args)], capture_output=True, text=True, timeout=15
    )


def check(condition, message):
    print(("PASS " if condition else "FAIL ") + message, flush=True)
    if not condition:
        raise AssertionError(message)


def identity():
    started = time.monotonic()
    result = subprocess.run(
        ["node", str(root / "dist/heart/daemon/ouro-entry.js"),
         "a2a", "identity", "--json"],
        env=env, capture_output=True, text=True, timeout=45,
    )
    elapsed = time.monotonic() - started
    match = re.search(r"did:key:\w+", result.stdout)
    print(f"identity exit={result.returncode} elapsed={elapsed:.2f}s", flush=True)
    if result.returncode:
        detail = (result.stdout + result.stderr)[-1500:]
        for directory in (root, temp, home):
            detail = detail.replace(str(directory), "<disposable-runner>")
        print("CLI reason: " + detail, flush=True)
    return result, match[0] if match else None, elapsed


def compile_swift(name, source):
    file = temp / (name + ".swift")
    file.write_text(source)
    subprocess.run(["swiftc", "-suppress-warnings", "-o", str(temp / name), str(file)],
                   check=True)
    return temp / name


window_counter = compile_swift("windows", """
import CoreGraphics
let windows = CGWindowListCopyWindowInfo([.optionOnScreenOnly], kCGNullWindowID) as! [[String: Any]]
let prompts = windows.filter {
    let owner = $0["kCGWindowOwnerName"] as? String ?? ""
    return owner.contains("SecurityAgent") || owner.contains("CoreAuthUI")
}
print(prompts.count)
""")
typer = compile_swift("type", """
import CoreGraphics
import Foundation
for unit in CommandLine.arguments[1].utf16 {
    var character = unit
    for down in [true, false] {
        let event = CGEvent(keyboardEventSource: nil, virtualKey: 0, keyDown: down)!
        event.keyboardSetUnicodeString(stringLength: 1, unicodeString: &character)
        event.post(tap: .cghidEventTap)
        usleep(30000)
    }
}
for down in [true, false] {
    CGEvent(keyboardEventSource: nil, virtualKey: 36, keyDown: down)!.post(tap: .cghidEventTap)
    usleep(30000)
}
""")


def dialogs():
    return int(subprocess.check_output([str(window_counter)], text=True).strip())


def remove_copy():
    directory = home / ".ouro-cli/vault-unlock-sealed"
    copies = list(directory.glob("*.sealed"))
    check(len(copies) == 1, "one disposable sealed copy exists before removal")
    copies[0].unlink()
    check(not list(directory.glob("*.sealed")), "no sealed copy remains")


check(security("create-keychain", "-p", password, keychain).returncode == 0,
      "created throwaway keychain")
try:
    check(not (home / ".ouro-cli/a2a/client-identity.json").exists(),
          "fresh runner has no existing identity to touch")
    check(security("set-keychain-settings", keychain).returncode == 0, "configured throwaway keychain")
    check(security("default-keychain", "-s", keychain).returncode == 0, "selected throwaway default")
    check(security("list-keychains", "-s", keychain).returncode == 0, "isolated search list")
    check(security("unlock-keychain", "-p", password, keychain).returncode == 0, "unlocked")
    result, did, _ = identity()
    check(result.returncode == 0 and did is not None, "created disposable identity")
    identity_file = home / ".ouro-cli/a2a/client-identity.json"
    before = identity_file.read_bytes()
    check(b'"seed"' not in before, "identity file contains no signing seed")
    check(dialogs() == 0, "no initial authentication dialogs")
    check(security("lock-keychain", keychain).returncode == 0, "locked")
    for attempt in range(3):
        result, found, elapsed = identity()
        check(result.returncode == 0 and found == did, "locked read keeps original DID")
        check(identity_file.read_bytes() == before, "identity file unchanged")
        check(elapsed < 5, "sealed-copy result does not wait for unlock")
        check(dialogs() == 0, "no authentication dialog after sealed-copy read")

    remove_copy()
    command = ["node", str(root / "dist/heart/daemon/ouro-entry.js"), "a2a", "identity", "--json"]
    process = subprocess.Popen(command, env=env, stdout=subprocess.PIPE,
                               stderr=subprocess.PIPE, text=True)
    time.sleep(8)
    check(dialogs() > 0, "without a copy macOS gives someone an unlock dialog")
    subprocess.run([str(typer), password], check=True, capture_output=True)
    stdout, stderr = process.communicate(timeout=35)
    check(process.returncode == 0 and did in stdout, "password entered into dialog recovers original DID")
    time.sleep(2)
    check(dialogs() == 0, "successful unlock dismisses dialog")

    # A successful recovery makes a new copy. Remove it again before the timeout case.
    remove_copy()
    check(security("lock-keychain", keychain).returncode == 0, "locked again without a copy")
    result, found, elapsed = identity()
    check(result.returncode != 0 and "did not respond" in result.stdout + result.stderr,
          "unanswered no-copy request reports timeout")
    check(found is None and identity_file.read_bytes() == before, "timeout neither replaces nor mints identity")
    check(29 <= elapsed < 40, "no-copy request has bounded unlock opportunity")
    print(f"OBSERVED dialogs after no-copy timeout: {dialogs()}", flush=True)
finally:
    # Only the keychain created for this disposable runner is touched.
    security("unlock-keychain", "-p", password, keychain)
    security("delete-keychain", keychain)
