// Reads where one person is from the Find My app of the login session this runs in, through
// macOS Accessibility: the words come exact, nothing moves the mouse, and Find My may sit behind
// other windows. It needs the Accessibility grant, for Find My only, and no Screen Recording.
// It does three things there: opens the person's details, closes them, and gets past the "What's
// New" sheets Find My shows after a macOS update. The details also hold "Share" and "Remove", so
// it presses buttons only by the names below.
import AppKit

struct Failure: Error { let why: String }

let bundle = "com.apple.findmy"
/// One handle or name: numbers by every digit when both carry a country code, else by the last ten.
func same(_ a: String, _ b: String) -> Bool {
    let (x, y) = (a.filter(\.isNumber), b.filter(\.isNumber))
    if a.contains("@") || x.count < 10 { return a.lowercased() == b.lowercased() }
    return a.hasPrefix("+") && b.hasPrefix("+") ? x == y : x.suffix(10) == y.suffix(10)
}

func value(_ e: AXUIElement, _ key: String) -> AnyObject? {
    var v: CFTypeRef?
    return AXUIElementCopyAttributeValue(e, key as CFString, &v) == .success ? v : nil
}
func id(_ e: AXUIElement) -> String { value(e, "AXIdentifier") as? String ?? "" }
func words(_ e: AXUIElement) -> String { value(e, "AXDescription") as? String ?? "" }
func all(_ e: AXUIElement) -> [AXUIElement] { [e] + (value(e, "AXChildren") as? [AXUIElement] ?? []).flatMap(all) }

/// Another person's Find My may be on the display: only ever open one that is off it, or the
/// asking account's own.
func mayOpen() throws {
    let session = CGSessionCopyCurrentDictionary() as? [String: Any]
    guard asker == getuid() || session?[kCGSessionOnConsoleKey as String] as? Bool == false
    else { throw Failure(why: "its login session is someone else's and is on the display") }
}

/// `who` is the person's handles; `name`, what they may be shown as instead when they are a contact.
func locate(_ who: [String], _ name: String, until end: Date) async throws -> [String: String] {
    try mayOpen()
    guard AXIsProcessTrusted() else { throw Failure(why: "it isn't allowed to control Find My: \(grant)") }
    let c = NSWorkspace.OpenConfiguration(); c.activates = false
    let app = try await NSWorkspace.shared.openApplication(at: NSWorkspace.shared.urlForApplication(withBundleIdentifier: bundle)!, configuration: c)
    let find = AXUIElementCreateApplication(app.processIdentifier)
    // What is on screen stays out of the errors: it is other people's names and places.
    var seen = (place: "", since: Date()), listed = Date.distantFuture, why = "Find My has no window open", tries = who.makeIterator()
    while Date() < end {
        try await Task.sleep(for: .milliseconds(500))
        let shown = (value(find, "AXWindows") as? [AXUIElement] ?? []).flatMap(all)
        if shown.isEmpty { continue }
        if let close = shown.first(where: { id($0) == "Close" }) {
            why = "it lists them but showed no place"
            let text = { (key: String) in shown.first { id($0) == key }.map(words) ?? "" }
            // The heading is a group; its text is the first one with words.
            let head = shown.first { id($0) == "PrimaryLabel" }.flatMap { all($0).map(words).first { !$0.isEmpty } } ?? ""
            let (place, status) = (text("SecondaryLabel"), text("TertiaryLabel"))
            let handle = who.contains { same($0, head) }
            guard handle || (!name.isEmpty && same(name, head)) else { AXUIElementPerformAction(close, kAXPressAction as CFString); continue }
            // A place gets finer as it loads (the town, then the building): take it once it has held.
            if place != seen.place { seen = (place, Date()) }
            guard !place.isEmpty, !status.isEmpty, Date().timeIntervalSince(seen.since) > 3 else { continue }
            AXUIElementPerformAction(close, kAXPressAction as CFString)
            return ["who": head, "matched_by": handle ? "number or email" : "name only", "place": place, "status": status,
                    "read_at": ISO8601DateFormatter().string(from: Date())]
        }
        // Find My's own welcome sheets, after an update, hide the list until they are answered.
        if let past = ["Not Now", "Continue"].lazy.compactMap({ name in shown.first { words($0) == name && value($0, "AXRole") as? String == "AXButton" } }).first {
            why = "a What's New sheet covers its list of people"
            AXUIElementPerformAction(past, kAXPressAction as CFString)
            continue
        }
        why = "its list of people did not load"
        let rows = shown.filter { id($0) == "ListEntityRow" }
        // "Name · 16 mi · ...", with a plain or a no-break space before each dot.
        let title = { (e: AXUIElement) in words(e).components(separatedBy: "·")[0].trimmingCharacters(in: .whitespaces) }
        let named = rows.filter { !name.isEmpty && same(name, title($0)) }
        guard let row = rows.first(where: { r in who.contains { same($0, title(r)) } }) ?? named.first else {
            guard !rows.isEmpty else { continue }
            // It draws everyone within seconds of the first.
            listed = min(listed, Date())
            why = "they are not in its list of people who share with you"
            if Date().timeIntervalSince(listed) > 5 { break }
            continue
        }
        if named.count > 1, !who.contains(where: { same($0, title(row)) }) { throw Failure(why: "it lists more than one person by that name") }
        why = "it lists them but their details did not open"
        var actions: CFArray?
        AXUIElementCopyActionNames(row, &actions)
        if let open = (actions as? [String])?.first(where: { $0.hasPrefix("Name:Open Details\n") }) { AXUIElementPerformAction(row, open as CFString) }
        // A row offers its details only once picked, and the link picks it by the handle they share from.
        else if let next = tries.next() ?? { tries = who.makeIterator(); return tries.next() }() {
            try await NSWorkspace.shared.open(URL(string: "findmyfriends://friend/" + next.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed)!)!, configuration: c)
        }
        try await Task.sleep(for: .seconds(1))
    }
    throw Failure(why: why)
}
let grant = "add ouro-find-my for Find My, Always, in System Settings > Privacy & Security > System & App Protection Override (Accessibility before macOS 27)"

/// Quits Find My, which grows past 2 GB in two hours when left open (measured 2026-12-22), and
/// waits for it to go, so the next request in line never opens one that is closing. It ignores
/// being asked while the details are still sliding shut, so ask until it goes.
func quit() async {
    for _ in 0..<20 {
        let running = NSRunningApplication.runningApplications(withBundleIdentifier: bundle)
        if running.isEmpty { return }
        running.forEach { $0.terminate() }
        try? await Task.sleep(for: .milliseconds(250))
    }
}

func say(_ out: [String: String]) {
    print(String(data: try! JSONSerialization.data(withJSONObject: out, options: [.sortedKeys, .withoutEscapingSlashes]), encoding: .utf8)!)
    fflush(stdout)
}
func answer(_ out: [String: String]) -> Never { say(out); exit(out["error"] == nil ? 0 : 1) }

_ = NSApplication.shared
let args = CommandLine.arguments.dropFirst()
let asker = args.last.flatMap(uid_t.init)
// launchd hands over one connection as stdin. The socket's group is every person on the Mac, so
// only the account named at install, the one the agent runs as, is answered.
var (uid, gid) = (uid_t.max, gid_t.max)
guard args.first == "--for", let asker, getpeereid(0, &uid, &gid) == 0, uid == asker
else { answer(["error": "it answers only the account it was installed for"]) }
// The person's name (may be empty), then their phone numbers and emails, tab-separated.
let request = (readLine() ?? "").split(separator: "\t", omittingEmptySubsequences: false).map(String.init)
// The asker (READER_WAIT in src/find_my.rs) waits 60 seconds: stop looking at 50, whatever was
// ahead in line, and end at 55 even if the system never answers.
let end = Date().addingTimeInterval(50)
DispatchQueue.main.asyncAfter(deadline: .now() + 55) { answer(["error": "it did not answer in time; try again"]) }
Task {
    do {
        guard request.count > 1, !request[1].isEmpty else { throw Failure(why: "it was asked for nobody") }
        // One at a time: the first to finish quits Find My.
        let turn = open(NSTemporaryDirectory() + "ouro-find-my.turn", O_CREAT | O_RDWR, 0o600)
        while flock(turn, LOCK_EX | LOCK_NB) != 0 {
            guard Date() < end else { throw Failure(why: "it is busy with another request; try again") }
            try await Task.sleep(for: .milliseconds(500))
        }
        do { say(try await locate(Array(request.dropFirst()), request[0], until: end)) } catch {
            say(["error": (error as? Failure)?.why ?? error.localizedDescription])
        }
        await quit()
        exit(0)
    } catch { answer(["error": (error as? Failure)?.why ?? error.localizedDescription]) }
}
RunLoop.main.run()
