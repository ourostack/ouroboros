import Foundation
import Observation

public struct OuroHTTPResponse: Sendable {
    public let statusCode: Int
    public let data: Data

    public init(statusCode: Int, data: Data) {
        self.statusCode = statusCode
        self.data = data
    }
}

public protocol OuroHTTPTransport: Sendable {
    func send(_ request: URLRequest) async throws -> OuroHTTPResponse
}

public struct URLSessionOuroTransport: OuroHTTPTransport {
    private let session: URLSession

    public init(session: URLSession = .shared) {
        self.session = session
    }

    public func send(_ request: URLRequest) async throws -> OuroHTTPResponse {
        let (data, response) = try await session.data(for: request)
        guard let http = response as? HTTPURLResponse else {
            throw OuroDaemonError.invalidResponse("Something other than Ouro answered on this address. Check that Ouro is running locally.")
        }
        return OuroHTTPResponse(statusCode: http.statusCode, data: data)
    }
}

public enum OuroDaemonError: Error, Equatable, LocalizedError {
    case invalidConfiguration(String)
    case invalidResponse(String)
    /// Nothing answered at Ouro's address: it stopped, or it restarted on a new address.
    case unreachable(address: String)
    /// Ouro took the request but didn't answer within the companion's wait.
    case timedOut(address: String)
    /// Ouro answered with its error envelope, `{"ok":false,"error":{"code":…,"message":…}}`.
    case daemon(status: Int, code: String?, message: String)
    case staleDigest

    /// True when Ouro may have restarted with a new address or token, so the companion should look for it again.
    public var suggestsRediscovery: Bool {
        switch self {
        case .unreachable: true
        case .daemon(let status, _, _): status == 401
        default: false
        }
    }

    public var errorDescription: String? {
        switch self {
        case .invalidConfiguration(let reason), .invalidResponse(let reason):
            return reason
        case .unreachable(let address):
            return "Ouro isn't answering at \(address). Start it with `ouro-v2 up`; the companion reconnects when it's back."
        case .timedOut(let address):
            return "Ouro at \(address) didn't answer in time. It may still be working on this, and anything it finishes appears here."
        case .daemon(let status, let code, let message):
            return Self.describe(status: status, code: code, message: message)
        case .staleDigest:
            return "This checkpoint changed after you reviewed it. Review the new version before deciding."
        }
    }

    static func describe(status: Int, code: String?, message: String) -> String {
        // Ouro's own messages already name their next step ("run `ouro-v2 auth --provider …`"), so they pass
        // through as one sentence rather than gaining a second, generic hint.
        let said = message.trimmingCharacters(in: .whitespacesAndNewlines)
        let capitalized = said.prefix(1).uppercased() + said.dropFirst()
        let sentence = capitalized.isEmpty ? "" : (capitalized.hasSuffix(".") ? capitalized : capitalized + ".")
        switch (status, code) {
        case (401, _):
            return "Ouro didn't accept the companion's access token. Ouro makes a new token each time it starts; reconnect to pick up the current one."
        case (_, "bundle_not_ready"?):
            return "\(sentence) The Overview lists each problem and its fix.".trimmingCharacters(in: .whitespaces)
        case (404, "unknown_action"?), (404, "unknown_view"?), (404, "not_found"?):
            return "This version of Ouro doesn't offer that. \(sentence) Update Ouro, then try again.".replacingOccurrences(of: "  ", with: " ")
        case (503, "sense_host_unavailable"?):
            return "Ouro has no senses connected right now, so it can't send through one."
        default:
            return sentence.isEmpty ? "Ouro answered with HTTP \(status)." : sentence
        }
    }
}

public struct OuroHealth: Codable, Equatable, Sendable {
    public let status: String
    public let agent: String?
    public let engine: OuroEngineInfo?
    public let pid: Int?
    public let uptimeMs: Int64?
    public let paused: Bool?

    enum CodingKeys: String, CodingKey {
        case status, agent, engine, pid, paused
        case uptimeMs = "uptime_ms"
    }

    public init(status: String, agent: String? = nil, engine: OuroEngineInfo? = nil, pid: Int? = nil, uptimeMs: Int64? = nil, paused: Bool? = nil) {
        self.status = status
        self.agent = agent
        self.engine = engine
        self.pid = pid
        self.uptimeMs = uptimeMs
        self.paused = paused
    }
}

/// How many diagnostics of each severity Ouro found in its bundle (`/v1/status` `diagnostics`).
public struct OuroDiagnosticCounts: Codable, Equatable, Sendable {
    public let error: Int
    public let warning: Int
    public let info: Int

    public init(error: Int = 0, warning: Int = 0, info: Int = 0) {
        self.error = error
        self.warning = warning
        self.info = info
    }

    enum CodingKeys: String, CodingKey { case error, warning, info }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        error = try container.decodeIfPresent(Int.self, forKey: .error) ?? 0
        warning = try container.decodeIfPresent(Int.self, forKey: .warning) ?? 0
        info = try container.decodeIfPresent(Int.self, forKey: .info) ?? 0
    }
}

public struct OuroEngineInfo: Codable, Equatable, Sendable {
    public let name: String
    public let version: String

    public init(name: String, version: String) {
        self.name = name
        self.version = version
    }
}

public struct OuroLanesComplete: Codable, Equatable, Sendable {
    public let outward: Bool
    public let inner: Bool

    public init(outward: Bool, inner: Bool) {
        self.outward = outward
        self.inner = inner
    }
}

public struct OuroLaneConfig: Codable, Equatable, Sendable {
    public let provider: String?
    public let model: String?
    public let maxTokens: Int?
    public let effort: String?
    public let thinking: Bool?
    public let complete: Bool?

    enum CodingKeys: String, CodingKey {
        case provider
        case model
        case maxTokens = "max_tokens"
        case effort
        case thinking
        case complete
    }

    public init(
        provider: String? = nil,
        model: String? = nil,
        maxTokens: Int? = nil,
        effort: String? = nil,
        thinking: Bool? = nil,
        complete: Bool? = nil
    ) {
        self.provider = provider
        self.model = model
        self.maxTokens = maxTokens
        self.effort = effort
        self.thinking = thinking
        self.complete = complete
    }
}

public struct OuroLanes: Codable, Equatable, Sendable {
    public let outward: OuroLaneConfig?
    public let inner: OuroLaneConfig?

    public init(outward: OuroLaneConfig? = nil, inner: OuroLaneConfig? = nil) {
        self.outward = outward
        self.inner = inner
    }
}

public struct OuroRuntimeState: Codable, Equatable, Sendable {
    public let dbPresent: Bool
    /// Nil when Ouro couldn't read its records.
    public let records: [String: Int?]?

    enum CodingKeys: String, CodingKey {
        case dbPresent = "db_present"
        case records
    }

    public init(dbPresent: Bool = false, records: [String: Int?]? = [:]) {
        self.dbPresent = dbPresent
        self.records = records
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        dbPresent = try container.decodeIfPresent(Bool.self, forKey: .dbPresent) ?? false
        records = try container.decodeIfPresent([String: Int?].self, forKey: .records)
    }

    public func recordCount(_ kind: String) -> Int? {
        guard let records else { return nil }
        return records[kind] ?? 0
    }
}

public struct OuroMcpServerStatus: Codable, Equatable, Identifiable, Sendable {
    public var id: String { name }
    public let name: String
    public let transport: String
    public let status: String
    public let connected: Bool
    public let toolsCount: Int
    public let tools: [String]?
    public let error: String?

    enum CodingKeys: String, CodingKey {
        case name
        case transport
        case status
        case connected
        case toolsCount = "tools_count"
        case tools
        case error
    }

    public init(
        name: String,
        transport: String = "unknown",
        status: String = "configured",
        connected: Bool = false,
        toolsCount: Int = 0,
        tools: [String]? = nil,
        error: String? = nil
    ) {
        self.name = name
        self.transport = transport
        self.status = status
        self.connected = connected
        self.toolsCount = toolsCount
        self.tools = tools
        self.error = error
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        name = try container.decode(String.self, forKey: .name)
        transport = try container.decodeIfPresent(String.self, forKey: .transport) ?? "unknown"
        status = try container.decodeIfPresent(String.self, forKey: .status) ?? "configured"
        connected = try container.decodeIfPresent(Bool.self, forKey: .connected) ?? false
        toolsCount = try container.decodeIfPresent(Int.self, forKey: .toolsCount) ?? 0
        tools = try container.decodeIfPresent([String].self, forKey: .tools)
        error = try container.decodeIfPresent(String.self, forKey: .error)
    }
}

public struct OuroMcpServersStatus: Codable, Equatable, Sendable {
    public let configured: Int
    public let connected: Int
    public let failed: Int
    public let attempted: Bool
    public let servers: [OuroMcpServerStatus]
    public let diagnostics: [String]

    public init(
        configured: Int = 0,
        connected: Int = 0,
        failed: Int = 0,
        attempted: Bool = false,
        servers: [OuroMcpServerStatus] = [],
        diagnostics: [String] = []
    ) {
        self.configured = configured
        self.connected = connected
        self.failed = failed
        self.attempted = attempted
        self.servers = servers
        self.diagnostics = diagnostics
    }

    enum CodingKeys: String, CodingKey {
        case configured, connected, failed, attempted, servers, diagnostics
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        configured = try container.decodeIfPresent(Int.self, forKey: .configured) ?? 0
        connected = try container.decodeIfPresent(Int.self, forKey: .connected) ?? 0
        failed = try container.decodeIfPresent(Int.self, forKey: .failed) ?? 0
        attempted = try container.decodeIfPresent(Bool.self, forKey: .attempted) ?? false
        servers = try container.decodeIfPresent([OuroMcpServerStatus].self, forKey: .servers) ?? []
        diagnostics = try container.decodeIfPresent([String].self, forKey: .diagnostics) ?? []
    }
}

public struct OuroStatus: Codable, Equatable, Sendable {
    public let status: String
    public let message: String?
    public let agent: String?
    public let ready: Bool?
    public let paused: Bool?
    public let engine: OuroEngineInfo?
    public let lanesComplete: OuroLanesComplete?
    public let lanes: OuroLanes?
    public let skillsCount: Int?
    public let pluginsCount: Int?
    public let pendingApprovals: Int?
    public let runningJobs: Int?
    public let snapshotDirty: Bool?
    public let mcpServers: OuroMcpServersStatus?
    public let state: OuroRuntimeState?
    public let diagnostics: OuroDiagnosticCounts?

    enum CodingKeys: String, CodingKey {
        case status
        case message
        case agent
        case ready
        case paused
        case engine
        case lanesComplete = "lanes_complete"
        case lanes
        case skillsCount = "skills_count"
        case pluginsCount = "plugins_count"
        case pendingApprovals = "pending_approvals"
        case runningJobs = "running_jobs"
        case snapshotDirty = "snapshot_dirty"
        case mcpServers = "mcp_servers"
        case state
        case diagnostics
    }

    public init(
        status: String,
        message: String? = nil,
        agent: String? = nil,
        ready: Bool? = nil,
        paused: Bool? = nil,
        engine: OuroEngineInfo? = nil,
        lanesComplete: OuroLanesComplete? = nil,
        lanes: OuroLanes? = nil,
        skillsCount: Int? = nil,
        pluginsCount: Int? = nil,
        pendingApprovals: Int? = nil,
        runningJobs: Int? = nil,
        snapshotDirty: Bool? = nil,
        mcpServers: OuroMcpServersStatus? = nil,
        state: OuroRuntimeState? = nil,
        diagnostics: OuroDiagnosticCounts? = nil
    ) {
        self.status = status
        self.message = message
        self.agent = agent
        self.ready = ready
        self.paused = paused
        self.engine = engine
        self.lanesComplete = lanesComplete
        self.lanes = lanes
        self.skillsCount = skillsCount
        self.pluginsCount = pluginsCount
        self.pendingApprovals = pendingApprovals
        self.runningJobs = runningJobs
        self.snapshotDirty = snapshotDirty
        self.mcpServers = mcpServers
        self.state = state
        self.diagnostics = diagnostics
    }
}

public struct OuroContinuityItem: Codable, Equatable, Identifiable, Sendable {
    public let id: String
    public let title: String
    public let kind: String
    public let status: String?
    public let schedule: String?
    public let lastRun: String?
    public let summary: String?
    public let dueAt: Date?

    public init(
        id: String,
        title: String,
        kind: String,
        status: String? = nil,
        schedule: String? = nil,
        lastRun: String? = nil,
        summary: String? = nil,
        dueAt: Date? = nil
    ) {
        self.id = id
        self.title = title
        self.kind = kind
        self.status = status
        self.schedule = schedule
        self.lastRun = lastRun
        self.summary = summary
        self.dueAt = dueAt
    }
}

public struct OuroMediaAttachment: Codable, Equatable, Identifiable, Sendable {
    public let id: String
    public let handle: String
    public let mimeType: String
    public let altText: String?
    public let dataURL: String?
    public let filename: String?

    public var isImage: Bool {
        mimeType.lowercased().hasPrefix("image/")
    }

    public var displayLabel: String {
        if let altText, !altText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty { return altText }
        if let filename, !filename.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty { return filename }
        if !handle.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty { return handle }
        return mimeType
    }

    public func decodedImageData() -> Data? {
        guard let dataURL, dataURL.lowercased().hasPrefix("data:") else { return nil }
        guard let commaIndex = dataURL.firstIndex(of: ",") else { return nil }
        let header = String(dataURL[..<commaIndex]).lowercased()
        guard header.contains(";base64") else { return nil }
        let payload = String(dataURL[dataURL.index(after: commaIndex)...]).trimmingCharacters(in: .whitespacesAndNewlines)
        guard let data = Data(base64Encoded: payload), !data.isEmpty else { return nil }
        return data
    }

    public init(
        id: String,
        handle: String,
        mimeType: String,
        altText: String? = nil,
        dataURL: String? = nil,
        filename: String? = nil
    ) {
        self.id = id
        self.handle = handle
        self.mimeType = mimeType
        self.altText = altText
        self.dataURL = dataURL
        self.filename = filename
    }
}

public struct OuroMessage: Codable, Equatable, Identifiable, Sendable {
    public let id: String
    public let role: String
    public let text: String
    public let createdAt: Date?
    public let attachments: [OuroMediaAttachment]
    public let isStreaming: Bool

    enum CodingKeys: String, CodingKey {
        case id, role, text, createdAt, attachments, isStreaming
    }

    public init(
        id: String,
        role: String,
        text: String,
        createdAt: Date? = nil,
        attachments: [OuroMediaAttachment] = [],
        isStreaming: Bool = false
    ) {
        self.id = id
        self.role = role
        self.text = text
        self.createdAt = createdAt
        self.attachments = attachments
        self.isStreaming = isStreaming
    }

    /// Whether there is anything for a person to read or see.
    public var hasContent: Bool {
        !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || !attachments.isEmpty
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        id = try container.decode(String.self, forKey: .id)
        role = try container.decode(String.self, forKey: .role)
        text = try container.decode(String.self, forKey: .text)
        createdAt = try container.decodeIfPresent(Date.self, forKey: .createdAt)
        attachments = try container.decodeIfPresent([OuroMediaAttachment].self, forKey: .attachments) ?? []
        isStreaming = try container.decodeIfPresent(Bool.self, forKey: .isStreaming) ?? false
    }
}

public struct OuroConversation: Codable, Equatable, Identifiable, Sendable {
    public let id: String
    public let title: String
    public var preview: String?
    public var unread: Bool
    public var messages: [OuroMessage]?
    public var updatedAt: Date?

    public init(id: String, title: String, preview: String? = nil, unread: Bool = false, messages: [OuroMessage]? = nil, updatedAt: Date? = nil) {
        self.id = id
        self.title = title
        self.preview = preview
        self.unread = unread
        self.messages = messages
        self.updatedAt = updatedAt
    }
}

public struct OuroObligation: Codable, Equatable, Identifiable, Sendable {
    public let id: String
    public let title: String
    public let status: String?
    public let dueAt: Date?
    public let lane: String?

    public init(id: String, title: String, status: String? = nil, dueAt: Date? = nil, lane: String? = nil) {
        self.id = id
        self.title = title
        self.status = status
        self.dueAt = dueAt
        self.lane = lane
    }
}

/// The page Ouro keeps of what it cares about, its `cares.md` (`cares_page` in `GET /v1/obligations`).
public struct OuroCaresPage: Equatable, Sendable {
    /// What Ouro wrote, in Markdown; `nil` when Ouro didn't send it.
    public let text: String?
    /// Why Ouro couldn't read its own page.
    public let error: String?

    public init(text: String? = nil, error: String? = nil) {
        self.text = text
        self.error = error
    }

    /// What to say instead of the page when there's nothing to read.
    public var note: String? {
        if let error { return "Ouro couldn't read this page: \(error)" }
        guard let text else { return "This version of Ouro doesn't share this page. Update Ouro to read it here." }
        return text.isEmpty ? "Ouro hasn't written anything here yet." : nil
    }
}

public struct OuroContinuitySnapshot: Equatable, Sendable {
    public let obligations: [OuroObligation]
    public let habits: [OuroContinuityItem]
    public let scheduledTasks: [OuroContinuityItem]
    public let episodes: [OuroContinuityItem]
    public let caresPage: OuroCaresPage

    public init(
        obligations: [OuroObligation] = [],
        habits: [OuroContinuityItem] = [],
        scheduledTasks: [OuroContinuityItem] = [],
        episodes: [OuroContinuityItem] = [],
        caresPage: OuroCaresPage = OuroCaresPage()
    ) {
        self.obligations = obligations
        self.habits = habits
        self.scheduledTasks = scheduledTasks
        self.episodes = episodes
        self.caresPage = caresPage
    }
}

public enum OuroSearchCategory {
    public static func from(source: String?, kind: String?) -> String {
        let normalizedKind = (kind ?? "").trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if !normalizedKind.isEmpty {
            if normalizedKind.hasPrefix("obligations") { return "obligations" }
            if normalizedKind == "scheduled_tasks" { return "scheduled" }
            return normalizedKind
        }

        let normalizedSource = (source ?? "").trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if normalizedSource.hasPrefix("desk/diary/") || normalizedSource == "diary" { return "diary" }
        if normalizedSource.hasPrefix("desk/notes/") || normalizedSource == "notes" { return "notes" }
        if normalizedSource.hasPrefix("arc/obligations") { return "obligations" }
        if normalizedSource.hasPrefix("arc/episodes") { return "episodes" }
        if normalizedSource.hasPrefix("arc/cares") { return "cares" }
        if normalizedSource.hasPrefix("arc/habits") { return "habits" }
        if normalizedSource.hasPrefix("arc/scheduled_tasks") { return "scheduled" }
        if normalizedSource.hasPrefix("arc/intentions") { return "intentions" }
        if normalizedSource.hasPrefix("arc/commitments") { return "commitments" }
        return "memory"
    }
}

public struct OuroSearchMatch: Codable, Equatable, Identifiable, Sendable {
    public let id: String
    public let source: String
    public let category: String
    public let snippet: String
    public let line: Int?
    public let kind: String?

    public init(id: String, source: String, category: String, snippet: String, line: Int? = nil, kind: String? = nil) {
        self.id = id
        self.source = source
        self.category = category
        self.snippet = snippet
        self.line = line
        self.kind = kind
    }
}

public struct OuroSearchResponse: Codable, Equatable, Sendable {
    public let query: String
    public let matches: [OuroSearchMatch]
    public let truncated: Bool

    public init(query: String, matches: [OuroSearchMatch], truncated: Bool = false) {
        self.query = query
        self.matches = matches
        self.truncated = truncated
    }
}

/// A sense's own health report, when it sends one (`/v1/senses` `health`).
public struct OuroSenseHealth: Codable, Equatable, Sendable {
    public let status: String
    public let detail: String?

    public init(status: String, detail: String? = nil) {
        self.status = status
        self.detail = detail
    }
}

public struct OuroSense: Codable, Equatable, Identifiable, Sendable {
    public let id: String
    public let name: String
    /// The sense's health status (`needs_config`, `ready`, `running`, `error`) when it reports one;
    /// otherwise `connected`, `configured` (on, not connected) or `disabled`.
    public let status: String
    public var paused: Bool
    public let enabled: Bool
    public let connected: Bool
    public let health: OuroSenseHealth?

    enum CodingKeys: String, CodingKey {
        case id, name, status, paused, enabled, connected, health
    }

    public init(id: String, name: String, status: String, paused: Bool, enabled: Bool = true, connected: Bool = false, health: OuroSenseHealth? = nil) {
        self.id = id
        self.name = name
        self.status = status
        self.paused = paused
        self.enabled = enabled
        self.connected = connected
        self.health = health
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        id = try container.decode(String.self, forKey: .id)
        name = try container.decodeIfPresent(String.self, forKey: .name) ?? id
        status = try container.decodeIfPresent(String.self, forKey: .status) ?? "unknown"
        paused = try container.decodeIfPresent(Bool.self, forKey: .paused) ?? false
        enabled = try container.decodeIfPresent(Bool.self, forKey: .enabled) ?? true
        connected = try container.decodeIfPresent(Bool.self, forKey: .connected) ?? false
        health = try container.decodeIfPresent(OuroSenseHealth.self, forKey: .health)
    }

    /// What the person needs to know about this sense, from the most pressing down.
    public var condition: OuroSenseCondition {
        if paused { return .paused }
        switch status.lowercased() {
        case "error": return .error
        case "needs_config": return .needsSetup
        case "running": return .healthy("Running")
        case "ready": return .healthy("Ready")
        case "connected": return .healthy("Connected")
        case "configured": return .notConnected
        case "disabled": return .off
        default: return .unknown(status.replacingOccurrences(of: "_", with: " ").capitalized)
        }
    }

    /// The sense's own words about its health, or a plain explanation of a state that needs one.
    public var conditionDetail: String? {
        if let detail = health?.detail?.trimmingCharacters(in: .whitespacesAndNewlines), !detail.isEmpty {
            return detail
        }
        switch condition {
        case .notConnected: return "Turned on in agent.json, but its sense isn't connected to Ouro."
        case .needsSetup: return "This sense needs setup before Ouro can use it. `ouro-v2 doctor` says what's missing."
        case .error: return "This sense reported an error. Check `ouro-v2 doctor` for details."
        default: return nil
        }
    }
}

public enum OuroSenseCondition: Equatable, Sendable {
    case paused
    case error
    case needsSetup
    case healthy(String)
    case notConnected
    case off
    case unknown(String)

    public var label: String {
        switch self {
        case .paused: "Paused"
        case .error: "Error"
        case .needsSetup: "Needs setup"
        case .healthy(let label): label
        case .notConnected: "Not connected"
        case .off: "Off"
        case .unknown(let label): label
        }
    }
}

public struct OuroApproval: Codable, Equatable, Identifiable, Sendable {
    public let id: String
    public let title: String
    public let digest: String
    /// Ouro's redacted description of the request; the raw `arguments` are never shown.
    public let summary: String?
    public let tool: String?
    public let sessionID: String?
    public let checkpointID: String?
    public let expiresAtMs: Int64?
    public let minApproverTrust: String?
    public let arguments: JSONValue?

    enum CodingKeys: String, CodingKey {
        case id
        case title
        case digest
        case summary
        case tool
        case sessionID = "session_id"
        case checkpointID = "checkpoint_id"
        case expiresAtMs = "expires_at_ms"
        case minApproverTrust = "min_approver_trust"
        case arguments
    }

    public init(
        id: String,
        title: String,
        digest: String,
        summary: String? = nil,
        tool: String? = nil,
        sessionID: String? = nil,
        checkpointID: String? = nil,
        expiresAtMs: Int64? = nil,
        minApproverTrust: String? = nil,
        arguments: JSONValue? = nil
    ) {
        self.id = id
        self.title = title
        self.digest = digest
        self.summary = summary
        self.tool = tool
        self.sessionID = sessionID
        self.checkpointID = checkpointID
        self.expiresAtMs = expiresAtMs
        self.minApproverTrust = minApproverTrust
        self.arguments = arguments
    }

    public var expiresAt: Date? {
        expiresAtMs.map { Date(timeIntervalSince1970: TimeInterval($0) / 1000) }
    }

    public func isExpired(at now: Date) -> Bool {
        guard let expiresAt else { return false }
        return expiresAt <= now
    }
}

/// The checkpoint a turn stopped at, waiting for the person (`TurnReport.approval`).
public struct OuroCheckpointRequest: Equatable, Sendable {
    public let checkpointID: String
    public let digest: String
    public let tool: String?
    public let expiresAtMs: Int64?
}

/// What came back from one turn: a message, or a decision that resumed a turn (`TurnReport`).
public struct OuroTurnResult: Equatable, Sendable {
    public let status: String
    public let text: String
    public let id: String?
    public let session: String?
    public let checkpoint: OuroCheckpointRequest?
    public let attachments: [OuroMediaAttachment]

    public init(status: String, text: String, id: String? = nil, session: String? = nil, checkpoint: OuroCheckpointRequest? = nil, attachments: [OuroMediaAttachment] = []) {
        self.status = status
        self.text = text
        self.id = id
        self.session = session
        self.checkpoint = checkpoint
        self.attachments = attachments
    }

    public static func parse(_ raw: JSONValue) -> OuroTurnResult {
        guard case .object(let obj) = raw else { return OuroTurnResult(status: "", text: "") }
        var checkpoint: OuroCheckpointRequest?
        if case .object(let approval)? = obj["approval"],
           let checkpointID = OuroDaemonClient.string(approval, "checkpoint_id"),
           let digest = OuroDaemonClient.string(approval, "digest") {
            checkpoint = OuroCheckpointRequest(
                checkpointID: checkpointID,
                digest: digest,
                tool: OuroDaemonClient.string(approval, "tool"),
                expiresAtMs: OuroDaemonClient.int64(approval, "expires_at_ms")
            )
        }
        let id = OuroDaemonClient.string(obj, "id") ?? OuroDaemonClient.string(obj, "inbound_key")
        return OuroTurnResult(
            status: OuroDaemonClient.string(obj, "status") ?? "",
            text: OuroDaemonClient.string(obj, "text") ?? "",
            id: id,
            session: OuroDaemonClient.string(obj, "session"),
            checkpoint: checkpoint,
            attachments: OuroDaemonClient.parseAttachments(obj, messageID: id ?? "turn")
        )
    }

    /// The reply to show in the conversation. A broken loop carries a reason, not a reply.
    public var replyText: String {
        status == "loop_broken" ? "" : text
    }

    /// What the person should know when the turn didn't simply finish; nil when it did.
    public var notice: String? {
        switch status {
        case "completed", "":
            return nil
        case "awaiting_approval":
            return "Ouro is waiting for your approval before it continues."
        case "loop_broken":
            let reason = text.trimmingCharacters(in: .whitespacesAndNewlines)
            return reason.isEmpty ? "Ouro stopped this turn because it was repeating itself." : "Ouro stopped this turn: \(reason)"
        case "cancelled":
            return "This turn was cancelled before Ouro finished."
        case "budget_exceeded":
            return "Ouro stopped this turn because it reached its budget."
        case "timed_out":
            return "Ouro stopped this turn because it ran out of time."
        case "duplicate":
            return "Ouro already handled this message."
        case "in_progress":
            return "Ouro is still working on this message. Its reply will appear here."
        case "abandoned":
            return "Ouro gave up on this turn after repeated failures. Try sending it again."
        default:
            return "Ouro finished this turn with status \u{201C}\(status)\u{201D}."
        }
    }
}

/// The last webhook the iMessage sense turned away, as `doctor` reports it.
public struct OuroWebhookRejection: Equatable, Sendable {
    public let status: Int
    public let path: String
    public let reason: String
    public let atMs: Int64?

    public var at: Date? { atMs.map { Date(timeIntervalSince1970: TimeInterval($0) / 1000) } }
}

/// The iMessage sense's own health, from `doctor`'s `imessage_health` (present only when Ouro could reach it).
public struct OuroIMessageHealth: Equatable, Sendable {
    public let ok: Bool
    public let consecutiveSendFailures: Int
    public let lastError: String?
    public let rejectedWebhooks: Int
    public let lastWebhookRejection: OuroWebhookRejection?
    public let lastInboundMs: Int64?

    public init(ok: Bool, consecutiveSendFailures: Int = 0, lastError: String? = nil, rejectedWebhooks: Int = 0, lastWebhookRejection: OuroWebhookRejection? = nil, lastInboundMs: Int64? = nil) {
        self.ok = ok
        self.consecutiveSendFailures = consecutiveSendFailures
        self.lastError = lastError
        self.rejectedWebhooks = rejectedWebhooks
        self.lastWebhookRejection = lastWebhookRejection
        self.lastInboundMs = lastInboundMs
    }

    static func parse(_ obj: [String: JSONValue]) -> OuroIMessageHealth {
        var rejection: OuroWebhookRejection?
        if case .object(let last)? = obj["last_webhook_rejection"] {
            rejection = OuroWebhookRejection(
                status: OuroDaemonClient.int(last, "status") ?? 0,
                path: OuroDaemonClient.string(last, "path") ?? "",
                reason: OuroDaemonClient.string(last, "reason") ?? "",
                atMs: OuroDaemonClient.int64(last, "at_ms")
            )
        }
        return OuroIMessageHealth(
            ok: OuroDaemonClient.bool(obj, "ok") ?? false,
            consecutiveSendFailures: OuroDaemonClient.int(obj, "consecutive_send_failures") ?? 0,
            lastError: OuroDaemonClient.string(obj, "last_error"),
            rejectedWebhooks: OuroDaemonClient.int(obj, "rejected_webhooks") ?? 0,
            lastWebhookRejection: rejection,
            lastInboundMs: OuroDaemonClient.int64(obj, "last_inbound_ms")
        )
    }
}

/// One finding from Ouro's doctor check: what's wrong, how to repair it, and who does the repair.
public struct OuroDiagnostic: Equatable, Identifiable, Sendable {
    public var id: String { "\(code)|\(message)" }
    /// `error`, `warning` or `info`.
    public let severity: String
    public let code: String
    public let message: String
    /// `agent-runnable`, `human-required` or `human-choice`.
    public let actor: String?
    public let repair: String?

    public init(severity: String, code: String, message: String, actor: String? = nil, repair: String? = nil) {
        self.severity = severity
        self.code = code
        self.message = message
        self.actor = actor
        self.repair = repair
    }

    /// Who does the repair, in the words a person uses for it.
    public var actorLabel: String? {
        switch actor {
        case "agent-runnable"?: "Ouro can fix this"
        case "human-required"?: "Needs you"
        case "human-choice"?: "Your call"
        default: nil
        }
    }

    static func parse(_ obj: [String: JSONValue]) -> OuroDiagnostic? {
        guard let message = OuroDaemonClient.string(obj, "message"), !message.isEmpty else { return nil }
        return OuroDiagnostic(
            severity: OuroDaemonClient.string(obj, "severity") ?? "info",
            code: OuroDaemonClient.string(obj, "code") ?? "",
            message: message,
            actor: OuroDaemonClient.string(obj, "actor"),
            repair: OuroDaemonClient.string(obj, "repair").flatMap { $0.isEmpty ? nil : $0 }
        )
    }
}

/// What `doctor` found that the companion shows (`POST /v1/actions/doctor`).
public struct OuroDoctorReport: Equatable, Sendable {
    public let ok: Bool
    public let imessage: OuroIMessageHealth?
    /// Every finding, most severe first.
    public let diagnostics: [OuroDiagnostic]

    public init(ok: Bool, imessage: OuroIMessageHealth? = nil, diagnostics: [OuroDiagnostic] = []) {
        self.ok = ok
        self.imessage = imessage
        self.diagnostics = diagnostics
    }
}

public enum OuroDecision: String, Codable, Sendable {
    case approve
    case deny
}

public struct OuroEvent: Codable, Sendable {
    public let type: String
    public let data: JSONValue

    public init(type: String, data: JSONValue) {
        self.type = type
        self.data = data
    }
}

public indirect enum JSONValue: Codable, Equatable, Sendable {
    case object([String: JSONValue])
    case array([JSONValue])
    case string(String)
    case number(Double)
    case bool(Bool)
    case null

    public init(from decoder: Decoder) throws {
        let container = try decoder.singleValueContainer()
        if container.decodeNil() { self = .null }
        else if let value = try? container.decode(Bool.self) { self = .bool(value) }
        else if let value = try? container.decode(Double.self) { self = .number(value) }
        else if let value = try? container.decode(String.self) { self = .string(value) }
        else if let value = try? container.decode([String: JSONValue].self) { self = .object(value) }
        else { self = .array(try container.decode([JSONValue].self)) }
    }

    public func encode(to encoder: Encoder) throws {
        var container = encoder.singleValueContainer()
        switch self {
        case .object(let value): try container.encode(value)
        case .array(let value): try container.encode(value)
        case .string(let value): try container.encode(value)
        case .number(let value): try container.encode(value)
        case .bool(let value): try container.encode(value)
        case .null: try container.encodeNil()
        }
    }
}

public struct OuroComposedSurface: Codable, Equatable, Sendable {
    public let version: String
    public let catalogID: String
    public let tree: OuroComposedNode
    public let data: JSONValue?

    enum CodingKeys: String, CodingKey {
        case version
        case catalogID = "catalogId"
        case tree
        case data
    }
}

public struct OuroComposedNode: Codable, Equatable, Sendable {
    public let id: String
    public let component: String
    public let props: JSONValue
    public let children: [OuroComposedNode]
}

public struct OuroComposedResult: Codable, Sendable {
    public let structuredContent: [String: JSONValue]

    public func ouroSurface() throws -> OuroComposedSurface? {
        guard case .object(let object)? = structuredContent["ouro"] else { return nil }
        do {
            let data = try JSONEncoder.ouro.encode(JSONValue.object(object))
            return try JSONDecoder.ouro.decode(OuroComposedSurface.self, from: data)
        } catch {
            throw OuroDaemonError.invalidResponse("structuredContent.ouro did not match the composed UI contract. Ask Ouro to regenerate the view.")
        }
    }
}

private struct SensesEnvelope: Decodable {
    let senses: [OuroSense]
}

private struct ApprovalsEnvelope: Decodable {
    let approvals: [OuroApproval]
}

public struct OuroDaemonClient: Sendable {
    public let baseURL: URL
    private let bearerToken: String
    private let transport: any OuroHTTPTransport

    /// How long a read waits; the daemon's own client waits as long.
    static let readTimeout: TimeInterval = 30
    /// How long a turn, decision or action waits: Ouro answers these only when the turn ends.
    static let turnTimeout: TimeInterval = 300

    public init(baseURL: URL, bearerToken: String, transport: any OuroHTTPTransport = URLSessionOuroTransport()) throws {
        guard Self.isLoopback(baseURL) else {
            throw OuroDaemonError.invalidConfiguration("Use Ouro's loopback address, such as http://127.0.0.1:52011. The companion never connects anywhere else.")
        }
        guard !bearerToken.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw OuroDaemonError.invalidConfiguration("An access token is required. Ouro writes it to its bundle's state/daemon.json when it starts.")
        }
        self.baseURL = baseURL
        self.bearerToken = bearerToken
        self.transport = transport
    }

    /// True for `http://` on this machine's loopback with a port and nothing else.
    public static func isLoopback(_ url: URL) -> Bool {
        guard url.scheme == "http", let host = url.host, url.port != nil,
              url.user == nil, url.password == nil,
              url.path.isEmpty || url.path == "/", url.query == nil, url.fragment == nil else { return false }
        return ["127.0.0.1", "localhost", "::1", "[::1]"].contains(host.lowercased())
    }

    /// `host:port`, as people see it in errors.
    public var address: String {
        "\(baseURL.host ?? "127.0.0.1"):\(baseURL.port.map(String.init) ?? "")"
    }

    /// Whether `other` talks to the same running Ouro with the same token.
    public func isSameDaemon(as other: OuroDaemonClient) -> Bool {
        baseURL == other.baseURL && bearerToken == other.bearerToken
    }

    public func health() async throws -> OuroHealth { try await get("v1/health") }
    public func status() async throws -> OuroStatus { try await get("v1/status") }

    public func conversations() async throws -> [OuroConversation] {
        let raw: JSONValue = try await get("v1/conversations")
        let target: [JSONValue]
        if case .object(let obj) = raw, case .array(let wrapped)? = obj["conversations"] {
            target = wrapped
        } else if case .array(let list) = raw {
            target = list
        } else {
            throw OuroDaemonError.invalidResponse("Ouro's conversation list wasn't in the shape the companion expects. Update Ouro and the companion together.")
        }

        var result: [OuroConversation] = []
        for item in target {
            guard case .object(let obj) = item, let id = Self.string(obj, "id"), !id.isEmpty else {
                throw OuroDaemonError.invalidResponse("A conversation in Ouro's list had no id. Update Ouro and the companion together.")
            }
            let title = Self.string(obj, "title") ?? id
            let preview = Self.string(obj, "preview") ?? Self.string(obj, "last_preview")
            let unread = Self.bool(obj, "unread") ?? false
            var messages: [OuroMessage]? = nil
            if case .array(let messageValues)? = obj["messages"] {
                // Tool calls and tool results carry no text; the person reads the words and the pictures.
                messages = messageValues.enumerated()
                    .map { idx, val in Self.parseMessage(val, fallbackID: "\(id)-m-\(idx)") }
                    .filter(\.hasContent)
            }
            let updatedAt = Self.int64(obj, "updated_at_ms").map { Date(timeIntervalSince1970: TimeInterval($0) / 1000) }
            result.append(OuroConversation(id: id, title: title, preview: preview, unread: unread, messages: messages, updatedAt: updatedAt))
        }
        // Most recent first, as Messages and Mail list them; Ouro lists them by file name.
        return result.enumerated().sorted { lhs, rhs in
            switch (lhs.element.updatedAt, rhs.element.updatedAt) {
            case let (l?, r?) where l != r: return l > r
            case (.some, nil): return true
            case (nil, .some): return false
            default: return lhs.offset < rhs.offset
            }
        }.map(\.element)
    }

    public func continuity() async throws -> OuroContinuitySnapshot {
        let raw: JSONValue = try await get("v1/obligations")
        if case .object(let obj) = raw {
            var obligations: [OuroObligation] = []
            if case .array(let outward)? = obj["outward"] {
                obligations.append(contentsOf: Self.parseObligations(outward, defaultLane: "outward"))
            }
            if case .array(let inner)? = obj["inner"] {
                obligations.append(contentsOf: Self.parseObligations(inner, defaultLane: "inner"))
            }
            if obligations.isEmpty, case .array(let flat)? = obj["obligations"] {
                obligations.append(contentsOf: Self.parseObligations(flat, defaultLane: nil))
            }

            let habits = Self.parseContinuityList(obj["habits"], kind: "habit")
            let scheduled = Self.parseContinuityList(obj["scheduled_tasks"] ?? obj["scheduledTasks"], kind: "scheduled_task")
            let episodes = Self.parseContinuityList(obj["episodes"], kind: "episode")
            var caresPage = OuroCaresPage()
            if case .object(let page)? = obj["cares_page"] {
                caresPage = OuroCaresPage(text: Self.string(page, "text"), error: Self.string(page, "error"))
            }
            return OuroContinuitySnapshot(
                obligations: obligations,
                habits: habits,
                scheduledTasks: scheduled,
                episodes: episodes,
                caresPage: caresPage
            )
        }
        if case .array(let array) = raw {
            return OuroContinuitySnapshot(obligations: Self.parseObligations(array, defaultLane: nil))
        }
        throw OuroDaemonError.invalidResponse("Ouro's obligations weren't in the shape the companion expects. Update Ouro and the companion together.")
    }

    public func obligations() async throws -> [OuroObligation] {
        try await continuity().obligations
    }

    /// Searches the diary, notes and arc records through the declared `search` action (`POST /v1/actions/search`).
    public func search(query: String) async throws -> OuroSearchResponse {
        let trimmed = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            return OuroSearchResponse(query: "", matches: [], truncated: false)
        }
        let raw: JSONValue = try await post("v1/actions/search", body: ["query": trimmed], timeout: Self.readTimeout)
        return Self.parseSearchResponse(raw, fallbackQuery: trimmed)
    }

    public func senses() async throws -> [OuroSense] {
        let data = try await sendRaw("v1/senses", method: "GET", body: Optional<String>.none, timeout: Self.readTimeout)
        if let wrapped = try? JSONDecoder.ouro.decode(SensesEnvelope.self, from: data) {
            return wrapped.senses
        }
        return try decode(data, path: "v1/senses")
    }

    public func approvals() async throws -> [OuroApproval] {
        let data = try await sendRaw("v1/approvals", method: "GET", body: Optional<String>.none, timeout: Self.readTimeout)
        if let wrapped = try? JSONDecoder.ouro.decode(ApprovalsEnvelope.self, from: data) {
            return wrapped.approvals
        }
        return try decode(data, path: "v1/approvals")
    }

    public func composedView(_ view: String) async throws -> JSONValue {
        try await get("v1/composed-ui/\(try Self.segment(view))")
    }

    /// Runs one turn in the conversation and returns when Ouro finishes it. `inboundKey` comes back as the
    /// reply's `id`, here and on the `turn_completed` event, so the two are one message.
    public func sendMessage(conversationID: String, text: String, inboundKey: String) async throws -> OuroTurnResult {
        guard !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw OuroDaemonError.invalidConfiguration("Write a message before sending.")
        }
        let raw: JSONValue = try await post(
            "v1/conversations/\(try Self.segment(conversationID))/messages",
            body: ["text": text, "inbound_key": inboundKey],
            timeout: Self.turnTimeout
        )
        return OuroTurnResult.parse(raw)
    }

    /// Decides a checkpoint with the digest the person reviewed; Ouro resumes the turn and returns its result.
    public func decideApproval(id: String, decision: OuroDecision, digest: String) async throws -> OuroTurnResult {
        let raw: JSONValue = try await post(
            "v1/approvals/\(try Self.segment(id))/decide",
            body: ["decision": decision.rawValue, "digest": digest],
            timeout: Self.turnTimeout
        )
        return OuroTurnResult.parse(raw)
    }

    /// Runs Ouro's read-only `doctor` check, which carries the iMessage sense's own health when Ouro can reach it.
    public func doctor() async throws -> OuroDoctorReport {
        let raw: JSONValue = try await post("v1/actions/doctor", body: [String: String](), timeout: Self.readTimeout)
        guard case .object(let outer) = raw else {
            throw OuroDaemonError.invalidResponse("Ouro's doctor report wasn't in the shape the companion expects. Update Ouro and the companion together.")
        }
        let data: [String: JSONValue]
        if case .object(let inner)? = outer["data"] { data = inner } else { data = outer }
        var imessage: OuroIMessageHealth?
        if case .object(let health)? = data["imessage_health"] {
            imessage = OuroIMessageHealth.parse(health)
        }
        var diagnostics: [OuroDiagnostic] = []
        if case .array(let items)? = data["diagnostics"] {
            for case .object(let item) in items {
                if let diagnostic = OuroDiagnostic.parse(item) { diagnostics.append(diagnostic) }
            }
        }
        let rank = ["error": 0, "warning": 1, "info": 2]
        let ordered = diagnostics.enumerated().sorted { lhs, rhs in
            let (l, r) = (rank[lhs.element.severity] ?? 3, rank[rhs.element.severity] ?? 3)
            return l == r ? lhs.offset < rhs.offset : l < r
        }.map(\.element)
        return OuroDoctorReport(ok: Self.bool(data, "ok") ?? false, imessage: imessage, diagnostics: ordered)
    }

    public func invokeAction<Input: Encodable>(name: String, input: Input) async throws -> JSONValue {
        try await post("v1/actions/\(try Self.segment(name))", body: input, timeout: Self.turnTimeout)
    }

    static func parseObligations(_ values: [JSONValue], defaultLane: String?) -> [OuroObligation] {
        var result: [OuroObligation] = []
        for (idx, item) in values.enumerated() {
            guard case .object(let obj) = item else { continue }
            let body: [String: JSONValue]
            if case .object(let nested)? = obj["body"] {
                body = nested
            } else {
                body = [:]
            }
            let id = Self.string(obj, "id") ?? "obl-\(idx)"
            let title = Self.string(obj, "title")
                ?? Self.string(obj, "summary")
                ?? Self.string(body, "title")
                ?? Self.string(body, "summary")
                ?? id
            let status = Self.string(obj, "status") ?? Self.string(body, "status")
            let dueAt = Self.date(obj, "dueAt")
                ?? Self.date(obj, "due_at")
                ?? Self.date(body, "dueAt")
                ?? Self.date(body, "due_at")
            let lane = Self.string(obj, "lane") ?? defaultLane
            result.append(OuroObligation(id: id, title: title, status: status, dueAt: dueAt, lane: lane))
        }
        return result
    }

    static func parseContinuityList(_ raw: JSONValue?, kind: String) -> [OuroContinuityItem] {
        guard case .array(let array)? = raw else { return [] }
        var result: [OuroContinuityItem] = []
        for (idx, val) in array.enumerated() {
            switch val {
            case .string(let title) where !title.isEmpty:
                result.append(OuroContinuityItem(id: "\(kind)-\(idx + 1)", title: title, kind: kind))
            case .object(let obj):
                let body: [String: JSONValue]
                if case .object(let nested)? = obj["body"] {
                    body = nested
                } else {
                    body = [:]
                }
                let id = Self.string(obj, "id") ?? Self.string(body, "id") ?? "\(kind)-\(idx + 1)"
                let title = Self.string(obj, "title")
                    ?? Self.string(obj, "name")
                    ?? Self.string(obj, "summary")
                    ?? Self.string(body, "title")
                    ?? Self.string(body, "name")
                    ?? Self.string(body, "summary")
                    ?? id
                let status = Self.string(obj, "status") ?? Self.string(body, "status")
                let schedule = Self.string(obj, "cadence")
                    ?? Self.string(obj, "schedule")
                    ?? Self.string(obj, "cron")
                    ?? Self.string(body, "cadence")
                    ?? Self.string(body, "schedule")
                    ?? Self.string(body, "cron")
                let lastRun = Self.string(obj, "last_run")
                    ?? Self.string(obj, "lastRun")
                    ?? Self.string(obj, "next_run")
                    ?? Self.string(obj, "nextRun")
                    ?? Self.string(body, "last_run")
                    ?? Self.string(body, "lastRun")
                    ?? Self.string(body, "next_run")
                    ?? Self.string(body, "nextRun")
                var summary = Self.string(obj, "summary")
                    ?? Self.string(obj, "description")
                    ?? Self.string(body, "summary")
                    ?? Self.string(body, "description")
                if summary == title { summary = nil }
                let dueAt = Self.date(obj, "dueAt")
                    ?? Self.date(obj, "due_at")
                    ?? Self.date(body, "dueAt")
                    ?? Self.date(body, "due_at")
                result.append(OuroContinuityItem(
                    id: id,
                    title: title,
                    kind: kind,
                    status: status,
                    schedule: schedule,
                    lastRun: lastRun,
                    summary: summary,
                    dueAt: dueAt
                ))
            default:
                continue
            }
        }
        return result
    }

    static func parseMessage(_ raw: JSONValue, fallbackID: String) -> OuroMessage {
        guard case .object(let obj) = raw else {
            return OuroMessage(id: fallbackID, role: "assistant", text: "")
        }
        let id = Self.string(obj, "id") ?? Self.string(obj, "inbound_key") ?? fallbackID
        let role = Self.string(obj, "role") ?? "assistant"
        let text = Self.string(obj, "text") ?? Self.string(obj, "message") ?? ""
        let createdAt = Self.date(obj, "createdAt") ?? Self.date(obj, "created_at")
        let attachments = Self.parseAttachments(obj, messageID: id)
        return OuroMessage(id: id, role: role, text: text, createdAt: createdAt, attachments: attachments)
    }

    static func parseAttachments(_ obj: [String: JSONValue], messageID: String) -> [OuroMediaAttachment] {
        var attachments: [OuroMediaAttachment] = []

        func extract(_ value: JSONValue?, requireMediaType: Bool) {
            guard case .array(let array)? = value else { return }
            for (idx, item) in array.enumerated() {
                guard case .object(let itemObj) = item else { continue }
                let type = Self.string(itemObj, "type")?.lowercased()
                if requireMediaType && type != "media" && type != "image" && type != "image_url" {
                    continue
                }
                let mime = Self.string(itemObj, "mime_type")
                    ?? Self.string(itemObj, "mimeType")
                    ?? Self.string(itemObj, "media_type")
                    ?? "application/octet-stream"
                let handle = Self.string(itemObj, "handle")
                    ?? Self.string(itemObj, "url")
                    ?? Self.string(itemObj, "id")
                    ?? ""
                var dataURL = Self.string(itemObj, "data_url") ?? Self.string(itemObj, "dataUrl")
                if dataURL == nil, let base64 = Self.string(itemObj, "base64"), !base64.isEmpty {
                    dataURL = "data:\(mime);base64,\(base64)"
                }
                if dataURL == nil, handle.lowercased().hasPrefix("data:") {
                    dataURL = handle
                }
                let altText = Self.string(itemObj, "alt_text")
                    ?? Self.string(itemObj, "altText")
                    ?? Self.string(itemObj, "alt")
                let filename = Self.string(itemObj, "filename") ?? Self.string(itemObj, "name")
                let attID = Self.string(itemObj, "id") ?? "\(messageID)-att-\(idx)"
                attachments.append(OuroMediaAttachment(
                    id: attID,
                    handle: handle,
                    mimeType: mime,
                    altText: altText,
                    dataURL: dataURL,
                    filename: filename
                ))
            }
        }

        extract(obj["attachments"], requireMediaType: false)
        extract(obj["media"], requireMediaType: false)
        extract(obj["content"], requireMediaType: true)
        extract(obj["blocks"], requireMediaType: true)
        return attachments
    }

    static func parseSearchResponse(_ raw: JSONValue, fallbackQuery: String) -> OuroSearchResponse {
        let root: [String: JSONValue]
        if case .object(let outer) = raw {
            if case .object(let data)? = outer["data"] {
                root = data
            } else {
                root = outer
            }
        } else {
            return OuroSearchResponse(query: fallbackQuery, matches: [], truncated: false)
        }

        let query = Self.string(root, "query") ?? fallbackQuery
        let truncated = Self.bool(root, "truncated") ?? false
        var matches: [OuroSearchMatch] = []
        if case .array(let matchValues)? = root["matches"] {
            for (idx, item) in matchValues.enumerated() {
                guard case .object(let obj) = item else { continue }
                let source = Self.string(obj, "source") ?? "memory"
                let kind = Self.string(obj, "kind")
                let line = Self.int(obj, "line")
                let snippet = Self.string(obj, "snippet") ?? Self.string(obj, "text") ?? ""
                let id = Self.string(obj, "id") ?? "\(source):\(line.map(String.init) ?? "\(idx)")"
                let category = OuroSearchCategory.from(source: source, kind: kind)
                matches.append(OuroSearchMatch(id: id, source: source, category: category, snippet: snippet, line: line, kind: kind))
            }
        }
        return OuroSearchResponse(query: query, matches: matches, truncated: truncated)
    }

    static func string(_ obj: [String: JSONValue], _ key: String) -> String? {
        guard case .string(let val)? = obj[key] else { return nil }
        return val
    }

    static func bool(_ obj: [String: JSONValue], _ key: String) -> Bool? {
        guard case .bool(let val)? = obj[key] else { return nil }
        return val
    }

    static func int(_ obj: [String: JSONValue], _ key: String) -> Int? {
        guard case .number(let val)? = obj[key] else { return nil }
        return Int(val)
    }

    static func date(_ obj: [String: JSONValue], _ key: String) -> Date? {
        guard let text = Self.string(obj, key) else { return nil }
        let fractional = ISO8601DateFormatter()
        fractional.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        if let parsed = fractional.date(from: text) { return parsed }
        let basic = ISO8601DateFormatter()
        basic.formatOptions = [.withInternetDateTime]
        return basic.date(from: text)
    }

    static func stringArray(_ value: JSONValue?) -> [String] {
        guard case .array(let values)? = value else { return [] }
        return values.compactMap {
            if case .string(let text) = $0, !text.isEmpty { return text }
            return nil
        }
    }

    static func int64(_ obj: [String: JSONValue], _ key: String) -> Int64? {
        guard case .number(let val)? = obj[key], val.isFinite else { return nil }
        return Int64(val)
    }

    public func events() -> AsyncThrowingStream<OuroEvent, Error> {
        AsyncThrowingStream { continuation in
            let task = Task {
                do {
                    guard var components = URLComponents(url: baseURL, resolvingAgainstBaseURL: false) else {
                        throw OuroDaemonError.invalidConfiguration("Could not build Ouro's event address.")
                    }
                    components.scheme = "ws"
                    components.path = "/v1/events"
                    guard let url = components.url else {
                        throw OuroDaemonError.invalidConfiguration("Could not build Ouro's event address.")
                    }
                    var request = URLRequest(url: url)
                    request.setValue("Bearer \(bearerToken)", forHTTPHeaderField: "Authorization")
                    let socket = URLSession.shared.webSocketTask(with: request)
                    // A finished turn's event carries its whole report; allow more than the 1 MB default.
                    socket.maximumMessageSize = 16 * 1024 * 1024
                    socket.resume()
                    defer { socket.cancel(with: .goingAway, reason: nil) }
                    while !Task.isCancelled {
                        let message = try await socket.receive()
                        let data: Data
                        switch message {
                        case .data(let bytes): data = bytes
                        case .string(let text): data = Data(text.utf8)
                        @unknown default:
                            throw OuroDaemonError.invalidResponse("Ouro sent an event the companion can't read.")
                        }
                        continuation.yield(try JSONDecoder.ouro.decode(OuroEvent.self, from: data))
                    }
                    continuation.finish()
                } catch {
                    continuation.finish(throwing: error)
                }
            }
            continuation.onTermination = { _ in task.cancel() }
        }
    }

    private func get<T: Decodable>(_ path: String) async throws -> T {
        let data = try await sendRaw(path, method: "GET", body: Optional<String>.none, timeout: Self.readTimeout)
        return try decode(data, path: path)
    }

    private func post<T: Decodable, Body: Encodable>(_ path: String, body: Body, timeout: TimeInterval) async throws -> T {
        let data = try await sendRaw(path, method: "POST", body: body, timeout: timeout)
        return try decode(data, path: path)
    }

    private func sendRaw<Body: Encodable>(_ path: String, method: String, body: Body?, timeout: TimeInterval) async throws -> Data {
        guard let url = URL(string: path, relativeTo: baseURL)?.absoluteURL else {
            throw OuroDaemonError.invalidConfiguration("Could not build Ouro's address for \(path).")
        }
        var request = URLRequest(url: url)
        request.httpMethod = method
        request.timeoutInterval = timeout
        request.setValue("Bearer \(bearerToken)", forHTTPHeaderField: "Authorization")
        if let body {
            request.httpBody = try JSONEncoder.ouro.encode(body)
            request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        }
        let response: OuroHTTPResponse
        do {
            response = try await transport.send(request)
        } catch let error as URLError {
            switch error.code {
            case .cancelled: throw CancellationError()
            case .timedOut: throw OuroDaemonError.timedOut(address: address)
            default: throw OuroDaemonError.unreachable(address: address)
            }
        }
        guard (200..<300).contains(response.statusCode) else {
            throw Self.daemonError(status: response.statusCode, data: response.data)
        }
        return response.data
    }

    /// Reads Ouro's error envelope, `{"ok":false,"error":{"code":…,"message":…}}`, so people see Ouro's words, not JSON.
    static func daemonError(status: Int, data: Data) -> OuroDaemonError {
        if let raw = try? JSONDecoder.ouro.decode(JSONValue.self, from: data),
           case .object(let outer) = raw,
           case .object(let error)? = outer["error"] {
            return .daemon(status: status, code: string(error, "code"), message: string(error, "message") ?? "")
        }
        let text = String(decoding: data.prefix(300), as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
        let message = text.isEmpty || text.hasPrefix("{") || text.hasPrefix("<")
            ? HTTPURLResponse.localizedString(forStatusCode: status).capitalized
            : text
        return .daemon(status: status, code: nil, message: message)
    }

    private func decode<T: Decodable>(_ data: Data, path: String) throws -> T {
        do {
            return try JSONDecoder.ouro.decode(T.self, from: data)
        } catch {
            throw OuroDaemonError.invalidResponse("Ouro's answer for \(path) wasn't in the shape the companion expects. Update Ouro and the companion together.")
        }
    }

    private static func segment(_ value: String) throws -> String {
        guard !value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw OuroDaemonError.invalidConfiguration("A route identifier cannot be empty.")
        }
        guard let encoded = value.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed.subtracting(CharacterSet(charactersIn: "/%?#"))) else {
            throw OuroDaemonError.invalidConfiguration("A route identifier could not be encoded safely.")
        }
        return encoded
    }
}

private extension JSONEncoder {
    static var ouro: JSONEncoder {
        let encoder = JSONEncoder()
        encoder.dateEncodingStrategy = .iso8601
        return encoder
    }
}

private extension JSONDecoder {
    static var ouro: JSONDecoder {
        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .iso8601
        return decoder
    }
}
