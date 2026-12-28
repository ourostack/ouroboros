import AppKit
import ApplicationServices
let args = CommandLine.arguments
let pid = pid_t(args[1])!
NSRunningApplication(processIdentifier: pid)?.activate()
Thread.sleep(forTimeInterval: 0.7)
func attr(_ e: AXUIElement, _ n: String) -> AnyObject? { var v: AnyObject?; AXUIElementCopyAttributeValue(e, n as CFString, &v); return v }
func words(_ e: AXUIElement) -> [String] { ["AXTitle", "AXDescription", "AXValue"].compactMap { attr(e, $0) as? String }.filter { !$0.isEmpty } }
func walk(_ e: AXUIElement, _ depth: Int = 0, _ f: (AXUIElement, String) -> Void) {
    if depth > 60 { return }
    f(e, attr(e, "AXRole") as? String ?? "")
    for c in (attr(e, "AXChildren") as? [AXUIElement]) ?? [] { walk(c, depth + 1, f) }
}
let app = AXUIElementCreateApplication(pid)
print("trusted:", AXIsProcessTrusted())
switch args[2] {
case "key":
    let code: CGKeyCode = args[3] == "5" ? 23 : 15
    for down in [true, false] {
        let ev = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: down)!
        ev.flags = .maskCommand; ev.postToPid(pid)
    }
case "press":
    var hit = false
    walk(app) { e, role in
        if hit || role == "AXStaticText" || role == "AXWindow" { return }
        guard words(e).contains(where: { $0.contains(args[3]) }) else { return }
        if AXUIElementPerformAction(e, "AXPress" as CFString) == .success { hit = true; print("pressed", role) }
    }
    if !hit { print("not found"); exit(1) }
default:
    for w in (attr(app, "AXWindows") as? [AXUIElement]) ?? [] { walk(w) { e, role in let t = words(e); if !t.isEmpty { print(role, t.joined(separator: " | ")) } } }
}
