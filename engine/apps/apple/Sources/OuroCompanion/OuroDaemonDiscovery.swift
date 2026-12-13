import Foundation

/// What a running `ouro-daemon` writes to `<bundle>/state/daemon.json` (owner-only, 0600) when it starts:
/// the loopback address it bound and the access token it made for this run. Both change on every start.
public struct OuroDaemonDescriptor: Codable, Equatable, Sendable {
    public let pid: Int
    public let addr: String
    public let token: String
    public let agent: String
    public let startedAtMs: Int64
    public let senseSocket: String?

    enum CodingKeys: String, CodingKey {
        case pid, addr, token, agent
        case startedAtMs = "started_at_ms"
        case senseSocket = "sense_socket"
    }

    public init(pid: Int, addr: String, token: String, agent: String, startedAtMs: Int64, senseSocket: String? = nil) {
        self.pid = pid
        self.addr = addr
        self.token = token
        self.agent = agent
        self.startedAtMs = startedAtMs
        self.senseSocket = senseSocket
    }

    /// `http://<addr>` when the address is on this machine's loopback; nil otherwise, so an edited
    /// descriptor can never point the companion at another host.
    public var baseURL: URL? {
        guard let url = URL(string: "http://\(addr)"), OuroDaemonClient.isLoopback(url) else { return nil }
        return url
    }
}

/// One running Ouro found on this Mac.
public struct OuroDiscoveredDaemon: Equatable, Identifiable, Sendable {
    public var id: String { bundleURL.path }
    public let bundleURL: URL
    public let descriptor: OuroDaemonDescriptor

    public init(bundleURL: URL, descriptor: OuroDaemonDescriptor) {
        self.bundleURL = bundleURL
        self.descriptor = descriptor
    }

    public var agent: String { descriptor.agent }

    public func makeClient(transport: any OuroHTTPTransport = URLSessionOuroTransport()) throws -> OuroDaemonClient {
        guard let baseURL = descriptor.baseURL else {
            throw OuroDaemonError.invalidConfiguration("\(agent)'s Ouro listed an address that isn't on this Mac, so the companion won't use it.")
        }
        return try OuroDaemonClient(baseURL: baseURL, bearerToken: descriptor.token, transport: transport)
    }

    /// The bundle's lane settings, read from its agent.json.
    public func agentSettings() -> OuroAgentSettings? {
        OuroAgentSettings.load(bundleURL: bundleURL, daemonStartedAtMs: descriptor.startedAtMs)
    }
}

/// Finds running Ouro daemons the way Ouro's own CLI does: each agent bundle in `~/AgentBundles/<agent>.ouro`
/// names its running daemon in `state/daemon.json`.
public enum OuroDaemonDiscovery {
    public static var defaultBundlesDirectory: URL {
        FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent("AgentBundles", isDirectory: true)
    }

    /// Every bundle under `bundlesDirectory` whose daemon is still running, most recently started first.
    /// `isRunning` checks the descriptor's process id, so a daemon that crashed without cleaning up is skipped.
    public static func discover(
        in bundlesDirectory: URL = defaultBundlesDirectory,
        isRunning: (Int) -> Bool = OuroDaemonDiscovery.processIsRunning
    ) -> [OuroDiscoveredDaemon] {
        bundles(in: bundlesDirectory)
            .compactMap { running(in: $0, isRunning: isRunning) }
            .sorted { $0.descriptor.startedAtMs > $1.descriptor.startedAtMs }
    }

    /// Every agent bundle (`*.ouro` folder) under `bundlesDirectory`, running or not, by name.
    public static func bundles(in bundlesDirectory: URL = defaultBundlesDirectory) -> [URL] {
        let entries = (try? FileManager.default.contentsOfDirectory(
            at: bundlesDirectory,
            includingPropertiesForKeys: [.isDirectoryKey],
            options: [.skipsHiddenFiles]
        )) ?? []
        return entries
            .filter { $0.pathExtension == "ouro" && (try? $0.resourceValues(forKeys: [.isDirectoryKey]).isDirectory) == true }
            .sorted { $0.lastPathComponent.localizedStandardCompare($1.lastPathComponent) == .orderedAscending }
    }

    /// The daemon running for one bundle, read from its `state/daemon.json`; nil when it isn't running.
    /// After a restart this is how the companion finds the new address and token.
    public static func running(
        in bundleURL: URL,
        isRunning: (Int) -> Bool = OuroDaemonDiscovery.processIsRunning
    ) -> OuroDiscoveredDaemon? {
        let descriptorURL = bundleURL.appendingPathComponent("state", isDirectory: true).appendingPathComponent("daemon.json")
        guard let data = try? Data(contentsOf: descriptorURL),
              let descriptor = try? JSONDecoder().decode(OuroDaemonDescriptor.self, from: data),
              descriptor.baseURL != nil,
              !descriptor.token.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
              isRunning(descriptor.pid) else { return nil }
        return OuroDiscoveredDaemon(bundleURL: bundleURL, descriptor: descriptor)
    }

    /// The command that starts Ouro for a bundle, with the bundle under the home folder written as `~/…`.
    public static func startCommand(for bundleURL: URL) -> String {
        "ouro-v2 up --bundle \(shellArgument(for: bundleURL.path))"
    }

    /// A bundle path to type in a terminal: `~/AgentBundles/me.ouro`, or the whole path in quotes when it has
    /// spaces (a shell doesn't expand `~` inside quotes).
    public static func shellArgument(for path: String) -> String {
        let standardized = URL(fileURLWithPath: path, isDirectory: true).standardizedFileURL.path
        if standardized.contains(" ") { return "\"\(standardized)\"" }
        let home = FileManager.default.homeDirectoryForCurrentUser.standardizedFileURL.path
        return standardized.hasPrefix(home + "/") ? "~" + standardized.dropFirst(home.count) : standardized
    }

    public static func processIsRunning(_ pid: Int) -> Bool {
        guard pid > 0, pid <= Int(Int32.max) else { return false }
        if kill(pid_t(pid), 0) == 0 { return true }
        return errno == EPERM
    }
}

/// Each lane's provider, model and reasoning effort, as the bundle's agent.json sets them. Ouro reads agent.json
/// once when it starts, so these are the settings it runs with unless the file changed after that.
public struct OuroAgentSettings: Equatable, Sendable {
    public let lanes: OuroLanes
    /// True when agent.json changed after this Ouro started; the running Ouro still uses the earlier settings.
    public let changedSinceStart: Bool

    public init(lanes: OuroLanes, changedSinceStart: Bool = false) {
        self.lanes = lanes
        self.changedSinceStart = changedSinceStart
    }

    public static func load(bundleURL: URL, daemonStartedAtMs: Int64?) -> OuroAgentSettings? {
        let file = bundleURL.appendingPathComponent("agent.json")
        guard let data = try? Data(contentsOf: file),
              let raw = try? JSONDecoder().decode(JSONValue.self, from: data),
              case .object(let root) = raw else { return nil }
        let lanes = OuroLanes(
            outward: lane(root, key: "outward", legacyKey: "humanFacing"),
            inner: lane(root, key: "inner", legacyKey: "agentFacing")
        )
        var changed = false
        if let daemonStartedAtMs,
           let modified = (try? FileManager.default.attributesOfItem(atPath: file.path))?[.modificationDate] as? Date {
            // A second of slack: the file system and the daemon's clock round differently.
            changed = modified.timeIntervalSince1970 * 1000 > Double(daemonStartedAtMs) + 1000
        }
        return OuroAgentSettings(lanes: lanes, changedSinceStart: changed)
    }

    /// Reads one lane the way Ouro does (`ouro-mind` bundle.rs): the canonical key first, then its legacy alias;
    /// blank provider or model counts as missing; effort is the first of `effort`, `reasoningEffort`,
    /// `reasoning_effort`, and an unrecognised effort is ignored, so the provider's default applies.
    static func lane(_ root: [String: JSONValue], key: String, legacyKey: String) -> OuroLaneConfig? {
        let obj: [String: JSONValue]
        if case .object(let canonical)? = root[key] {
            obj = canonical
        } else if case .object(let legacy)? = root[legacyKey] {
            obj = legacy
        } else {
            return nil
        }
        let provider = nonBlank(obj["provider"])
        let model = nonBlank(obj["model"])
        let rawEffort = ["effort", "reasoningEffort", "reasoning_effort"].lazy.compactMap { obj[$0] }.first
        let effort = rawEffort.flatMap(nonBlank).flatMap(normalizedEffort)
        return OuroLaneConfig(
            provider: provider,
            model: model,
            maxTokens: OuroDaemonClient.int(obj, "maxTokens") ?? OuroDaemonClient.int(obj, "max_tokens"),
            effort: effort,
            complete: provider != nil && model != nil
        )
    }

    /// Ouro's effort names (`ouro-core` `Effort::parse`).
    static func normalizedEffort(_ raw: String) -> String? {
        switch raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
        case "low": "low"
        case "medium": "medium"
        case "high": "high"
        case "xhigh", "x-high", "extra_high": "xhigh"
        case "max": "max"
        default: nil
        }
    }

    private static func nonBlank(_ value: JSONValue?) -> String? {
        guard case .string(let text)? = value else { return nil }
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }
}

public extension OuroLaneConfig {
    /// "claude-opus-4 · high effort", in the words a person uses for it.
    var modelAndEffort: String? {
        guard let model else { return nil }
        return "\(model) · \(effortLabel)"
    }

    var effortLabel: String {
        switch effort {
        case nil: "default effort"
        case "xhigh"?: "extra-high effort"
        case let value?: "\(value) effort"
        }
    }
}
