"""Real CLI and system dialogs, only on a disposable hosted Mac."""
import os
import json
import pathlib
import re
import signal
import shlex
import subprocess
import sys
import time
import uuid

root = pathlib.Path.cwd()
commit = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
assert commit == sys.argv[1], f"wrong source commit: {commit}"
print(f"VERIFIED SOURCE COMMIT {commit}", flush=True)
temp = pathlib.Path(os.environ["RUNNER_TEMP"]) / "issue-5023"
temp.mkdir()
evidence = temp / "evidence"
evidence.mkdir()
home = pathlib.Path.home()
keychain_name = "ouro-proof-" + uuid.uuid4().hex[:8]
keychain = temp / (keychain_name + ".keychain-db")
password = "Disposable-proof-only1!"
command = ["node", str(root / "dist/heart/daemon/ouro-entry.js"), "a2a", "identity", "--json"]
process = None
children = []
owned_dialogs = {}
command_dialogs = {}
trace = temp / "security-calls.txt"
wrapper = temp / "security"
wrapper.write_text("#!/bin/bash\nprintf '%s\\n' \"$1\" >> " + shlex.quote(str(trace))
                   + "\nexec /usr/bin/security \"$@\"\n")
wrapper.chmod(0o700)
identity_env = dict(os.environ, PATH=str(temp) + os.pathsep + os.environ["PATH"])


def check(condition, message):
    print(("PASS " if condition else "FAIL ") + message, flush=True)
    if not condition:
        raise AssertionError(message)


def security(*args):
    return subprocess.run(["security", *map(str, args)], capture_output=True, text=True, timeout=15)


def compile_swift(name, source):
    file = temp / (name + ".swift")
    file.write_text(source)
    output = temp / name
    subprocess.run(["swiftc", "-suppress-warnings", "-o", str(output), str(file)], check=True, timeout=90)
    return output


windows = compile_swift("windows", """
import CoreGraphics
import Foundation
let windows = CGWindowListCopyWindowInfo([.optionOnScreenOnly], kCGNullWindowID) as! [[String: Any]]
let prompts = windows.filter {
    let owner = $0["kCGWindowOwnerName"] as? String ?? ""
    return owner.contains("SecurityAgent") || owner.contains("CoreAuthUI")
}
let ids = prompts.map { ["id": $0["kCGWindowNumber"] as! Int, "pid": $0["kCGWindowOwnerPID"] as! Int] }
let data = try! JSONSerialization.data(withJSONObject: ids)
print(String(data: data, encoding: .utf8)!)
""")
control = compile_swift("control", """
import ApplicationServices
import Foundation
enum ProofError: Error { case denied, missing, ambiguous, failed }
func value(_ element: AXUIElement, _ name: String) -> CFTypeRef? {
    var result: CFTypeRef?
    guard AXUIElementCopyAttributeValue(element, name as CFString, &result) == .success else { return nil }
    return result
}
func descendants(_ element: AXUIElement) -> [AXUIElement] {
    let children = value(element, kAXChildrenAttribute) as? [AXUIElement] ?? []
    return [element] + children.flatMap { descendants($0) }
}
guard AXIsProcessTrusted() else {
    print("BLOCKED: disposable runner does not already allow accessibility control; no permission requested")
    throw ProofError.denied
}
let app = AXUIElementCreateApplication(pid_t(CommandLine.arguments[1])!)
let windows = value(app, kAXWindowsAttribute) as? [AXUIElement] ?? []
let matched = windows.filter { window in
    descendants(window).contains { element in
        [kAXTitleAttribute, kAXValueAttribute, kAXDescriptionAttribute].contains { name in
            (value(element, name) as? String ?? "").components(separatedBy: .whitespacesAndNewlines)
                .joined().contains(CommandLine.arguments[2])
        }
    }
}
guard matched.count == 1 else { throw ProofError.ambiguous }
let window = matched[0]
let elements = descendants(window)
let button: AXUIElement
if CommandLine.arguments[3] == "cancel" {
    let buttons = elements.filter {
        (value($0, kAXRoleAttribute) as? String) == kAXButtonRole &&
        (value($0, kAXTitleAttribute) as? String) == "Cancel"
    }
    guard buttons.count == 1 else { throw ProofError.ambiguous }
    button = buttons[0]
} else {
    let fields = elements.filter {
        (value($0, kAXSubroleAttribute) as? String) == kAXSecureTextFieldSubrole
    }
    guard fields.count == 1 else { throw ProofError.ambiguous }
    guard AXUIElementSetAttributeValue(fields[0], kAXValueAttribute as CFString,
                                      CommandLine.arguments[4] as CFString) == .success
          else { throw ProofError.failed }
    guard let defaultButton = value(window, kAXDefaultButtonAttribute) else { throw ProofError.missing }
    guard CFGetTypeID(defaultButton) == AXUIElementGetTypeID() else { throw ProofError.failed }
    button = unsafeBitCast(defaultButton, to: AXUIElement.self)
}
guard AXUIElementPerformAction(button, kAXPressAction as CFString) == .success else { throw ProofError.failed }
""")
recognize = compile_swift("recognize", """
import Foundation
import Vision
let request = VNRecognizeTextRequest()
request.recognitionLevel = .accurate
try VNImageRequestHandler(url: URL(fileURLWithPath: CommandLine.arguments[1])).perform([request])
print((request.results ?? []).compactMap { $0.topCandidates(1).first?.string }.joined(separator: "\\n"))
""")

def dialog_info():
    return json.loads(subprocess.check_output([str(windows)], text=True, timeout=10))

def dialog_ids():
    return {window["id"] for window in dialog_info()}


def dialogs():
    return len(dialog_ids())


def remember_prompt(child):
    if child.poll() is None:
        for window in dialog_info():
            if window["id"] not in owned_dialogs:
                verify_dialog(window)
                owned_dialogs[window["id"]] = window["pid"]
            command_dialogs[child.pid].add(window["id"])


def verify_dialog(window):
    if not (evidence / f"dialog-{window['id']}-context.png").exists():
        capture(f"dialog-{window['id']}-context")
    shot = evidence / f"dialog-{window['id']}.png"
    subprocess.run(["screencapture", "-x", "-l", str(window["id"]), str(shot)],
                   check=True, capture_output=True, timeout=10)
    text = subprocess.check_output([str(recognize), str(shot)], text=True, timeout=15)
    check(names_keychain(text, keychain_name), "native dialog names only this disposable keychain")


def names_keychain(text, name):
    pattern = r"wantstousethe[\"'\u201c\u2018]" + re.escape(name) + r"[\"'\u201d\u2019]keychain"
    return re.search(pattern, re.sub(r"\s+", "", text)) is not None


check(names_keychain('security wants to use the "ouro-\nproof-62e3bfc1" keychain.', "ouro-proof-62e3bfc1"),
      "recorded native line-wrap names the exact fixture keychain")
check(not names_keychain('security wants to use the "ouro-proof-different" keychain.', "ouro-proof-62e3bfc1"),
      "another native keychain name is not accepted")
check(not names_keychain('ouro-proof-\n62e3bfc1', "ouro-proof-62e3bfc1"),
      "unrelated text fragments cannot establish a native keychain name")


def target_dialog():
    current = dialog_info()
    check(len(current) == 1, "exactly one disposable dialog is targeted")
    window = current[0]
    check(owned_dialogs.get(window["id"]) == window["pid"], "dialog window and owner match own observation")
    verify_dialog(window)
    return str(window["pid"])


def cancel_owned():
    subprocess.run([str(control), target_dialog(), keychain_name, "cancel"],
                   check=True, timeout=10)


def observe(child, seconds):
    end = time.monotonic() + seconds
    while child.poll() is None and time.monotonic() < end:
        remember_prompt(child)
        time.sleep(0.02)


def capture(name):
    result = subprocess.run(["screencapture", "-x", str(evidence / f"{name}.png")],
                            capture_output=True, text=True, timeout=10)
    check(result.returncode == 0, f"captured real disposable Mac surface: {name}")


def report_reason(stdout, stderr):
    detail = (stdout + stderr)[-1500:]
    for directory in (root, temp, home):
        detail = detail.replace(str(directory), "<disposable-runner>")
    print("CLI reason: " + detail, flush=True)


def identity(quiet=False):
    started = time.monotonic()
    if quiet and trace.exists():
        trace.unlink()
    child = pending()
    peak = dialogs()
    while child.poll() is None and time.monotonic() - started < 45:
        if not quiet:
            remember_prompt(child)
        if quiet:
            peak = max(peak, dialogs())
        time.sleep(0.02)
    stdout, stderr = finish(child, timeout=1)
    result = subprocess.CompletedProcess(command, child.returncode, stdout, stderr)
    elapsed = time.monotonic() - started
    found = re.search(r"did:key:\w+", result.stdout)
    print(f"identity exit={result.returncode} elapsed={elapsed:.2f}s", flush=True)
    if result.returncode:
        report_reason(result.stdout, result.stderr)
    if quiet:
        check(peak == 0, "no authentication dialog sampled throughout locked-copy command")
        calls = trace.read_text().splitlines() if trace.exists() else []
        check(not calls,
              "durable exec trace proves no potentially interactive security command ran")
    return result, found[0] if found else None, elapsed


def remove_copy():
    copies = list((home / ".ouro-cli/vault-unlock-sealed").glob("*.sealed"))
    check(len(copies) == 1, "one disposable sealed copy exists")
    copies[0].unlink()


def pending(args=None):
    check(dialogs() == 0, "no unrelated authentication dialog before starting own command")
    child = subprocess.Popen(command if args is None else args, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                             text=True, start_new_session=True, env=identity_env)
    children.append(child)
    command_dialogs[child.pid] = set()
    return child


def terminate(child):
    # A separate session keeps descendants attributable even when the Node leader has exited.
    processes = subprocess.check_output(["ps", "-axo", "pid=,pgid="], text=True, timeout=10)
    members = [int(pid) for pid, group in (line.split() for line in processes.splitlines())
               if int(group) == child.pid]
    live = []
    for pid in members:
        try:
            if os.getpgid(pid) == child.pid:
                live.append(pid)
        except ProcessLookupError:
            pass
    if live:
        try:
            os.killpg(child.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    child.communicate(timeout=5)


def finish(child, timeout=35):
    try:
        observe(child, timeout)
        return child.communicate(timeout=1)
    except subprocess.TimeoutExpired:
        terminate(child)
        raise


check(dialogs() == 0, "fresh runner has no authentication dialog to touch")
check(security("create-keychain", "-p", password, keychain).returncode == 0, "created throwaway keychain")
try:
    file = home / ".ouro-cli/a2a/client-identity.json"
    check(not file.exists(), "fresh runner has no existing identity to touch")
    check(security("set-keychain-settings", keychain).returncode == 0, "configured throwaway keychain")
    check(security("default-keychain", "-s", keychain).returncode == 0, "selected throwaway default")
    check(security("list-keychains", "-s", keychain).returncode == 0, "isolated search list")
    check(security("unlock-keychain", "-p", password, keychain).returncode == 0, "unlocked")
    result, did, _ = identity()
    check(result.returncode == 0 and did is not None, "created disposable identity")
    before = file.read_bytes()
    check(b'"seed"' not in before, "identity file has no signing seed")
    check(dialogs() == 0, "no initial authentication dialogs")
    check(security("lock-keychain", keychain).returncode == 0, "locked with copy")
    for _ in range(3):
        result, found, elapsed = identity(quiet=True)
        check(result.returncode == 0 and found == did, "locked copy retains original DID")
        check(file.read_bytes() == before, "identity file unchanged")
        check(elapsed < 5, "copy result does not wait for unlock")
        check(dialogs() == 0, "no authentication dialog with copy")
    capture("locked-with-copy-no-dialog")

    remove_copy()
    process = pending()
    observe(process, 8)
    check(dialogs() > 0, "without copy macOS gives an unlock opportunity")
    remember_prompt(process)
    capture("no-copy-unlock-opportunity")
    subprocess.run([str(control), target_dialog(), keychain_name, "unlock", password],
                   check=True, timeout=10)
    stdout, stderr = finish(process)
    check(process.returncode == 0 and did in stdout, "password entry recovers original DID")
    time.sleep(2)
    check(dialogs() == 0, "successful unlock closes dialog")
    capture("successful-unlock-no-dialog")

    remove_copy()
    check(security("lock-keychain", keychain).returncode == 0, "locked without copy for Cancel")
    moved = re.fullmatch(r"macos-keychain \(service (\S+), account (.+)\)", json.loads(before)["movedTo"])
    check(moved is not None, "identity names the native keychain item to compare")
    native = pending(["/usr/bin/security", "find-generic-password", "-s", moved[1], "-a", moved[2], "-w"])
    observe(native, 8)
    check(dialogs() > 0, "first-party baseline has a real unlock dialog")
    remember_prompt(native)
    capture("native-before-cancel")
    cancel_owned()
    native_stdout, native_stderr = finish(native)
    check(native.returncode == 128, "first-party Cancel returns its native cancellation status")
    native_reason = native_stderr.strip() or native_stdout.strip() or f"exit {native.returncode}"
    print(f"NATIVE CANCEL exit={native.returncode}; diagnostic={'present' if native_stderr.strip() or native_stdout.strip() else 'empty'}",
          flush=True)
    time.sleep(2)
    check(dialogs() == 0, "first-party Cancel closes its real dialog")
    check(file.read_bytes() == before, "first-party baseline leaves identity unchanged")
    check(security("lock-keychain", keychain).returncode == 0, "locked again for the command's Cancel")
    process = pending()
    observe(process, 8)
    check(dialogs() > 0, "Cancel case has a real unlock dialog")
    remember_prompt(process)
    capture("no-copy-before-cancel")
    cancel_owned()
    stdout, stderr = finish(process)
    report_reason(stdout, stderr)
    check(process.returncode != 0, "Cancel ends command without success")
    check(native_reason in stdout + stderr, "Cancel preserves the observed first-party diagnostic or exit status")
    check("Blocked by the person at this Mac" in stdout + stderr, "Cancel explains actor and repair")
    check(file.read_bytes() == before, "Cancel neither replaces nor mints identity")
    time.sleep(2)
    check(dialogs() == 0, "Cancel closes real dialog")
    capture("canceled-no-dialog")

    check(security("lock-keychain", keychain).returncode == 0, "locked without copy for timeout")
    result, found, elapsed = identity()
    check(bool(command_dialogs[children[-1].pid]), "timeout case had a verified native unlock opportunity")
    check(result.returncode != 0 and "did not respond" in result.stdout + result.stderr, "no-copy timeout reports failure")
    check(found is None and file.read_bytes() == before, "timeout neither replaces nor mints identity")
    check(29 <= elapsed < 40, "bounded no-copy unlock opportunity")
    check("Cancel closes it" in result.stdout + result.stderr, "timeout explains leftover system dialog")
    print(f"OBSERVED dialogs after no-copy timeout: {dialogs()}", flush=True)
    capture("no-copy-after-timeout")
    remaining = dialog_ids()
    if remaining:
        check(remaining.issubset(owned_dialogs), "only identified disposable dialogs may be canceled")
        cancel_owned()
        time.sleep(2)
    check(dialogs() == 0, "dismissed only disposable leftover dialog")
finally:
    cleanup_errors = []
    try:
        for child in children:
            try:
                terminate(child)
            except subprocess.TimeoutExpired as error:
                cleanup_errors.append(error)
        if dialogs() > 0:
            check(dialog_ids().issubset(owned_dialogs), "leftover dialog belongs to disposable command")
            cancel_owned()
            time.sleep(2)
        check(dialogs() == 0, "no disposable authentication dialog survives cleanup")
    finally:
        try:
            security("unlock-keychain", "-p", password, keychain)
        finally:
            check(security("delete-keychain", keychain).returncode == 0, "deleted only disposable keychain")
    if cleanup_errors:
        raise cleanup_errors[0]
