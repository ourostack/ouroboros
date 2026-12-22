// Reads where one person is from the Find My app of the login session this runs in.
// It clicks two things only: the person's "…" and the detail sheet's close button.
// The sheet also holds "Share" and "Remove", so nothing inside it is ever clicked.
import AppKit
import ScreenCaptureKit
import Vision

struct Failure: Error { let why: String }
struct Line { let text: String; let box: CGRect }

let bundle = "com.apple.findmy"
/// One handle or name: numbers by every digit when both carry a country code, else by the last ten.
func same(_ a: String, _ b: String) -> Bool {
    let (x, y) = (a.filter(\.isNumber), b.filter(\.isNumber))
    if a.contains("@") || x.count < 10 { return a.lowercased() == b.lowercased() }
    return a.hasPrefix("+") && b.hasPrefix("+") ? x == y : x.suffix(10) == y.suffix(10)
}

func capture() async throws -> (SCWindow, CGImage) {
    let all = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: false)
    guard let w = all.windows.first(where: { $0.owningApplication?.bundleIdentifier == bundle && $0.title == "Find My" })
    else { throw Failure(why: "Find My has no window open") }
    let c = SCStreamConfiguration()
    (c.width, c.height, c.showsCursor) = (Int(w.frame.width) * 2, Int(w.frame.height) * 2, false)
    return (w, try await SCScreenshotManager.captureImage(contentFilter: SCContentFilter(desktopIndependentWindow: w), configuration: c))
}

/// Text in `area` of the window, in window points.
func read(_ image: CGImage, _ area: CGRect, _ level: VNRequestTextRecognitionLevel = .fast) throws -> [Line] {
    guard let part = image.cropping(to: area.applying(.init(scaleX: 2, y: 2))) else { return [] }
    let q = VNRecognizeTextRequest()
    (q.recognitionLevel, q.usesLanguageCorrection) = (level, false)
    try VNImageRequestHandler(cgImage: part).perform([q])
    return (q.results ?? []).compactMap { r in
        guard let t = r.topCandidates(1).first else { return nil }
        let b = r.boundingBox
        return Line(text: t.string, box: CGRect(x: area.minX + b.minX * area.width, y: area.minY + (1 - b.maxY) * area.height,
                                                width: b.width * area.width, height: b.height * area.height))
    }.sorted { $0.box.minY < $1.box.minY }
}

/// The first accurate read compiles a model, once per program and account: minutes on a busy
/// Mac, lost if the process ends early. So it runs in its own process, and until it is done
/// a read takes the quick text, which misspells accented names.
let ready = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask)[0].appending(path: "ouro-find-my.ready")
func warm() throws {
    let lock = open(ready.path + ".lock", O_CREAT | O_RDWR, 0o600)
    guard flock(lock, LOCK_EX | LOCK_NB) == 0 else { return }
    let c = CGContext(data: nil, width: 400, height: 80, bitsPerComponent: 8, bytesPerRow: 0, space: CGColorSpaceCreateDeviceRGB(),
                      bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
    let text = CTLineCreateWithAttributedString(NSAttributedString(string: "Springfield 220", attributes: [.font: NSFont.systemFont(ofSize: 40), .foregroundColor: NSColor.white]))
    c.textPosition = CGPoint(x: 10, y: 20); CTLineDraw(text, c)
    _ = try read(c.makeImage()!, CGRect(x: 0, y: 0, width: 200, height: 40), .accurate)
    try ProcessInfo.processInfo.operatingSystemVersionString.write(to: ready, atomically: true, encoding: .utf8)
}
func isWarm() -> Bool {
    if (try? String(contentsOf: ready, encoding: .utf8)) == ProcessInfo.processInfo.operatingSystemVersionString { return true }
    let p = Process()
    (p.executableURL, p.arguments) = (Bundle.main.executableURL, ["--warm"])
    // Not this request's connection, which would stay open until the model is compiled.
    (p.standardInput, p.standardOutput, p.standardError) = (FileHandle.nullDevice, FileHandle.nullDevice, FileHandle.nullDevice)
    try? p.run()
    return false
}

/// Another person's Find My may be on the display: only ever drive one that is off it.
func offDisplay() throws {
    let session = CGSessionCopyCurrentDictionary() as? [String: Any]
    guard session?[kCGSessionOnConsoleKey as String] as? Bool == false else { throw Failure(why: "its login session is on the display") }
}

func click(_ w: SCWindow, _ x: CGFloat, _ y: CGFloat) throws {
    try offDisplay()
    let at = CGPoint(x: w.frame.minX + x, y: w.frame.minY + y)
    let shown = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID) as? [[String: Any]] ?? []
    let top = shown.first { ($0[kCGWindowLayer as String] as? Int) == 0
        && CGRect(dictionaryRepresentation: $0[kCGWindowBounds as String] as! CFDictionary)!.contains(at) }
    guard top?[kCGWindowOwnerPID as String] as? Int32 == w.owningApplication?.processID
    else { throw Failure(why: "another window covers Find My") }
    for t in [CGEventType.mouseMoved, .leftMouseDown, .leftMouseUp] {
        CGEvent(mouseEventSource: nil, mouseType: t, mouseCursorPosition: at, mouseButton: .left)?.post(tap: .cgSessionEventTap)
        usleep(t == .mouseMoved ? 500_000 : 150_000)
    }
}

/// `who` is the person's handles; `name`, what they may be shown as instead when they are a contact.
func locate(_ who: [String], _ name: String, until end: Date) async throws -> [String: String] {
    try offDisplay()
    let c = NSWorkspace.OpenConfiguration(); c.activates = true
    try await NSWorkspace.shared.open(URL(string: "findmyfriends://friend/" + who[0].addingPercentEncoding(withAllowedCharacters: .urlPathAllowed)!)!, configuration: c)
    let byHandle = { (l: Line) in who.contains { same($0, l.text) } }
    let byName = { (l: Line) in !name.isEmpty && same(name, l.text) }
    // 15 seconds is enough for a list to draw everyone in it: a whole read takes 6, 8 on a busy
    // Mac (measured 2026-12-22).
    let drawn = Date().addingTimeInterval(15)
    // What is on screen stays out of the errors: it is other people's names and places.
    var clicked = Date.distantPast, last = [String](), why = "its list of people did not load"
    while Date() < end {
        try await Task.sleep(for: .seconds(1))
        let w: SCWindow, image: CGImage
        // Just launched, it has no window yet.
        do { (w, image) = try await capture() } catch { why = (error as? Failure)?.why ?? error.localizedDescription; continue }
        let sheet = CGRect(x: (w.frame.width - 620) / 2, y: 55, width: 560, height: 420)
        let lines = try read(image, sheet)
        if lines.contains(where: { $0.text == "Notify Me" || $0.text == "My Location" || $0.text == "Directions" }) {
            let head = CGRect(x: sheet.minX, y: 55, width: 560, height: 90)
            var top = try read(image, head)
            // The sheet slides in: take it once two reads in a row agree.
            if top.map(\.text) != last { last = top.map(\.text); continue }
            let exact = isWarm() // still reads an odd letter wrong: "Orléans" comes back "Orleans"
            if exact { top = try read(image, head, .accurate) }
            let handle = top.first.map(byHandle) == true
            let done = top.count >= 3 && (handle || top.first.map(byName) == true)
            // A place once read stands, even if the sheet can't be closed.
            do { try click(w, w.frame.width / 2 + 281, 80) } catch { if !done { throw error } }
            (clicked, last) = (.distantPast, [])
            if done {
                return ["who": top[0].text, "matched_by": handle ? "number or email" : "name only",
                        "place": top.dropFirst().dropLast().map(\.text).joined(separator: ", "), "status": top.last!.text,
                        "spelling": exact ? "good" : "rough", "read_at": ISO8601DateFormatter().string(from: Date())]
            }
            why = "it lists them but showed no place"
            continue
        }
        // In a narrow window the sheet reaches under the "…", where a click could land on "Share" or
        // "Remove". It then covers the "Me" tab too, so go on only while that tab shows.
        let tabs = try read(image, CGRect(x: 0, y: 52, width: 310, height: 34)).map(\.text).joined(separator: " ")
        guard tabs.split(separator: " ").last == "Me" else { why = "its list of people is not showing"; continue }
        let list = try read(image, CGRect(x: 0, y: 125, width: 275, height: w.frame.height - 125))
        let named = list.filter(byName)
        if let row = list.first(where: byHandle) ?? named.first {
            if named.count > 1, !byHandle(row) { throw Failure(why: "it lists more than one person by that name") }
            why = "it lists them but showed no place"
            guard Date().timeIntervalSince(clicked) > 8 else { continue }
            NSRunningApplication.runningApplications(withBundleIdentifier: bundle).first?.activate()
            try click(w, 294, row.box.midY)
            clicked = Date()
        } else if list.count > 1, clicked == .distantPast {
            why = "they are not in its list of people who share with you"
            if Date() > drawn { break }
        }
    }
    throw Failure(why: why)
}

/// Quits Find My, which grows past 2 GB in two hours when left open (measured 2026-12-22), and
/// waits for it to go, so the next request in line never opens one that is closing.
func quit() async {
    let running = NSRunningApplication.runningApplications(withBundleIdentifier: bundle)
    running.forEach { $0.terminate() }
    for _ in 0..<20 where running.contains(where: { !$0.isTerminated }) { try? await Task.sleep(for: .milliseconds(250)) }
}

func say(_ out: [String: String]) {
    print(String(data: try! JSONSerialization.data(withJSONObject: out, options: [.sortedKeys, .withoutEscapingSlashes]), encoding: .utf8)!)
    fflush(stdout)
}
func answer(_ out: [String: String]) -> Never { say(out); exit(out["error"] == nil ? 0 : 1) }

_ = NSApplication.shared
let args = CommandLine.arguments.dropFirst()
if args.first == "--warm" { try warm(); exit(0) }
// launchd hands over one connection as stdin. The socket's group is every person on the Mac, so
// only the account named at install, the one the agent runs as, is answered.
var (uid, gid) = (uid_t.max, gid_t.max)
guard args.first == "--for", let asker = args.last.flatMap(uid_t.init), getpeereid(0, &uid, &gid) == 0, uid == asker
else { answer(["error": "it answers only the account it was installed for"]) }
// The person's name (may be empty), then their phone numbers and emails, tab-separated.
let request = (readLine() ?? "").split(separator: "\t", omittingEmptySubsequences: false).map(String.init)
// The asker (READER_WAIT in src/find_my.rs) waits 60 seconds: stop clicking at 50, whatever was
// ahead in line, and end at 55 even if the system never answers.
let end = Date().addingTimeInterval(50)
DispatchQueue.main.asyncAfter(deadline: .now() + 55) { answer(["error": "it did not answer in time; try again"]) }
Task {
    do {
        guard request.count > 1, !request[1].isEmpty else { throw Failure(why: "it was asked for nobody") }
        // One at a time: two readers would click over each other.
        let turn = open(ready.path + ".turn", O_CREAT | O_RDWR, 0o600)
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
