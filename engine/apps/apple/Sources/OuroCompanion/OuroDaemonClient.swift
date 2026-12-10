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
            throw OuroDaemonError.invalidResponse("The daemon returned a non-HTTP response. Check that Ouro is running locally.")
        }
        return OuroHTTPResponse(statusCode: http.statusCode, data: data)
    }
}

public enum OuroDaemonError: Error, Equatable, LocalizedError {
    case invalidConfiguration(String)
    case invalidResponse(String)
    case http(status: Int, body: String)
    case staleDigest

    public var errorDescription: String? {
        switch self {
        case .invalidConfiguration(let reason), .invalidResponse(let reason):
            return reason
        case .http(let status, let body):
            return "Ouro returned HTTP \(status): \(body). Check daemon status and the bearer token, then retry."
        case .staleDigest:
            return "This checkpoint changed after review. Refresh approvals and review the new digest before deciding."
        }
    }
}

public struct OuroHealth: Codable, Equatable, Sendable {
    public let status: String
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
    public let records: [String: Int]

    enum CodingKeys: String, CodingKey {
        case dbPresent = "db_present"
        case records
    }

    public init(dbPresent: Bool = false, records: [String: Int] = [:]) {
        self.dbPresent = dbPresent
        self.records = records
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        dbPresent = try container.decodeIfPresent(Bool.self, forKey: .dbPresent) ?? false
        records = try container.decodeIfPresent([String: Int].self, forKey: .records) ?? [:]
    }

    public func recordCount(_ kind: String) -> Int {
        records[kind] ?? 0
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
        state: OuroRuntimeState? = nil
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
    }
}

public struct OuroSkillInfo: Codable, Equatable, Identifiable, Sendable {
    public var id: String { name }
    public let name: String
    public let description: String?

    public init(name: String, description: String? = nil) {
        self.name = name
        self.description = description
    }
}

public struct OuroPluginInfo: Codable, Equatable, Identifiable, Sendable {
    public var id: String { name }
    public let name: String
    public let version: String?
    public let skills: [String]
    public let mcpServers: [String]

    public init(name: String, version: String? = nil, skills: [String] = [], mcpServers: [String] = []) {
        self.name = name
        self.version = version
        self.skills = skills
        self.mcpServers = mcpServers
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

public struct OuroBundleInfo: Equatable, Sendable {
    public let agent: String?
    public let engineMarker: String?
    public let lanes: OuroLanes?
    public let skills: [OuroSkillInfo]
    public let plugins: [OuroPluginInfo]
    public let habits: [OuroContinuityItem]
    public let scheduledTasks: [OuroContinuityItem]

    public init(
        agent: String? = nil,
        engineMarker: String? = nil,
        lanes: OuroLanes? = nil,
        skills: [OuroSkillInfo] = [],
        plugins: [OuroPluginInfo] = [],
        habits: [OuroContinuityItem] = [],
        scheduledTasks: [OuroContinuityItem] = []
    ) {
        self.agent = agent
        self.engineMarker = engineMarker
        self.lanes = lanes
        self.skills = skills
        self.plugins = plugins
        self.habits = habits
        self.scheduledTasks = scheduledTasks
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

    public init(id: String, title: String, preview: String? = nil, unread: Bool = false, messages: [OuroMessage]? = nil) {
        self.id = id
        self.title = title
        self.preview = preview
        self.unread = unread
        self.messages = messages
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

public struct OuroContinuitySnapshot: Equatable, Sendable {
    public let obligations: [OuroObligation]
    public let habits: [OuroContinuityItem]
    public let scheduledTasks: [OuroContinuityItem]
    public let episodes: [OuroContinuityItem]
    public let cares: [OuroContinuityItem]

    public init(
        obligations: [OuroObligation] = [],
        habits: [OuroContinuityItem] = [],
        scheduledTasks: [OuroContinuityItem] = [],
        episodes: [OuroContinuityItem] = [],
        cares: [OuroContinuityItem] = []
    ) {
        self.obligations = obligations
        self.habits = habits
        self.scheduledTasks = scheduledTasks
        self.episodes = episodes
        self.cares = cares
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

public struct OuroSense: Codable, Equatable, Identifiable, Sendable {
    public let id: String
    public let name: String
    public let status: String
    public var paused: Bool

    public init(id: String, name: String, status: String, paused: Bool) {
        self.id = id
        self.name = name
        self.status = status
        self.paused = paused
    }
}

public struct OuroApproval: Codable, Equatable, Identifiable, Sendable {
    public let id: String
    public let title: String
    public let digest: String
    public let summary: String?
    public let tool: String?
    public let sessionID: String?
    public let expiresAtMs: Int64?

    enum CodingKeys: String, CodingKey {
        case id
        case title
        case digest
        case summary
        case tool
        case sessionID = "session_id"
        case expiresAtMs = "expires_at_ms"
    }

    public init(
        id: String,
        title: String,
        digest: String,
        summary: String? = nil,
        tool: String? = nil,
        sessionID: String? = nil,
        expiresAtMs: Int64? = nil
    ) {
        self.id = id
        self.title = title
        self.digest = digest
        self.summary = summary
        self.tool = tool
        self.sessionID = sessionID
        self.expiresAtMs = expiresAtMs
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
    private let baseURL: URL
    private let bearerToken: String
    private let transport: any OuroHTTPTransport

    public init(baseURL: URL, bearerToken: String, transport: any OuroHTTPTransport = URLSessionOuroTransport()) throws {
        guard baseURL.scheme == "http", baseURL.host == "127.0.0.1", baseURL.port != nil,
              baseURL.path.isEmpty || baseURL.path == "/", baseURL.query == nil, baseURL.fragment == nil else {
            throw OuroDaemonError.invalidConfiguration("Use the daemon's loopback URL, such as http://127.0.0.1:4318.")
        }
        guard !bearerToken.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw OuroDaemonError.invalidConfiguration("A bearer token is required. Load it from the platform's secure credential store.")
        }
        self.baseURL = baseURL
        self.bearerToken = bearerToken
        self.transport = transport
    }

    public func health() async throws -> OuroHealth { try await get("v1/health") }
    public func status() async throws -> OuroStatus { try await get("v1/status") }

    public func bundle() async throws -> OuroBundleInfo? {
        do {
            let raw: JSONValue = try await get("v1/bundle")
            return try Self.parseBundle(raw)
        } catch OuroDaemonError.http(status: 404, _) {
            return nil
        }
    }

    public func conversations() async throws -> [OuroConversation] {
        let raw: JSONValue = try await get("v1/conversations")
        let target: [JSONValue]
        if case .object(let obj) = raw, case .array(let wrapped)? = obj["conversations"] {
            target = wrapped
        } else if case .array(let list) = raw {
            target = list
        } else {
            throw OuroDaemonError.invalidResponse("The response for v1/conversations did not match the companion API contract. Check the daemon version and retry.")
        }

        var result: [OuroConversation] = []
        for item in target {
            guard case .object(let obj) = item, let id = Self.string(obj, "id"), !id.isEmpty else {
                throw OuroDaemonError.invalidResponse("A conversation entry in v1/conversations was missing its id.")
            }
            let title = Self.string(obj, "title") ?? id
            let preview = Self.string(obj, "preview") ?? Self.string(obj, "last_preview")
            let unread = Self.bool(obj, "unread") ?? false
            var messages: [OuroMessage]? = nil
            if case .array(let messageValues)? = obj["messages"] {
                messages = messageValues.enumerated().map { idx, val in
                    Self.parseMessage(val, fallbackID: "\(id)-m-\(idx)")
                }
            }
            result.append(OuroConversation(id: id, title: title, preview: preview, unread: unread, messages: messages))
        }
        return result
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
            let cares = Self.parseContinuityList(obj["cares"], kind: "care")
            return OuroContinuitySnapshot(
                obligations: obligations,
                habits: habits,
                scheduledTasks: scheduled,
                episodes: episodes,
                cares: cares
            )
        }
        if case .array(let array) = raw {
            return OuroContinuitySnapshot(obligations: Self.parseObligations(array, defaultLane: nil))
        }
        throw OuroDaemonError.invalidResponse("The response for v1/obligations did not match the companion API contract. Check the daemon version and retry.")
    }

    public func obligations() async throws -> [OuroObligation] {
        try await continuity().obligations
    }

    public func search(query: String) async throws -> OuroSearchResponse {
        let trimmed = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            return OuroSearchResponse(query: "", matches: [], truncated: false)
        }
        let encodedQuery = Self.queryValue(trimmed)
        let raw: JSONValue
        do {
            raw = try await get("v1/search?q=\(encodedQuery)")
        } catch OuroDaemonError.http(status: 404, _) {
            raw = try await post("v1/actions/search", body: ["query": trimmed])
        }
        return Self.parseSearchResponse(raw, fallbackQuery: trimmed)
    }

    public func senses() async throws -> [OuroSense] {
        let data = try await sendRaw("v1/senses", method: "GET", body: Optional<String>.none)
        if let wrapped = try? JSONDecoder.ouro.decode(SensesEnvelope.self, from: data) {
            return wrapped.senses
        }
        return try decode(data, path: "v1/senses")
    }

    public func approvals() async throws -> [OuroApproval] {
        let data = try await sendRaw("v1/approvals", method: "GET", body: Optional<String>.none)
        if let wrapped = try? JSONDecoder.ouro.decode(ApprovalsEnvelope.self, from: data) {
            return wrapped.approvals
        }
        return try decode(data, path: "v1/approvals")
    }
    public func composedView(_ view: String) async throws -> JSONValue {
        try await get("v1/composed-ui/\(try Self.segment(view))")
    }

    public func sendMessage(conversationID: String, text: String) async throws -> OuroMessage {
        guard !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw OuroDaemonError.invalidConfiguration("Message text cannot be empty.")
        }
        let raw: JSONValue = try await post("v1/conversations/\(try Self.segment(conversationID))/messages", body: ["text": text])
        return Self.parseMessage(raw, fallbackID: "\(conversationID)-reply-\(Int(Date().timeIntervalSince1970 * 1000))")
    }

    public func decideApproval(id: String, decision: OuroDecision, digest: String) async throws -> JSONValue {
        try await post("v1/approvals/\(try Self.segment(id))/decide", body: ["decision": decision.rawValue, "digest": digest])
    }

    public func invokeAction<Input: Encodable>(name: String, input: Input) async throws -> JSONValue {
        try await post("v1/actions/\(try Self.segment(name))", body: input)
    }

    static func parseBundle(_ raw: JSONValue) throws -> OuroBundleInfo {
        guard case .object(let outer) = raw else {
            throw OuroDaemonError.invalidResponse("The response for v1/bundle did not match the companion API contract. Check the daemon version and retry.")
        }
        let root: [String: JSONValue]
        if case .object(let data)? = outer["data"] {
            root = data
        } else {
            root = outer
        }

        let lanes: OuroLanes?
        if case .object(let lanesObj)? = root["lanes"] {
            let outward = Self.parseLane(lanesObj["outward"])
            let inner = Self.parseLane(lanesObj["inner"])
            lanes = (outward != nil || inner != nil) ? OuroLanes(outward: outward, inner: inner) : nil
        } else {
            lanes = nil
        }

        var skills: [OuroSkillInfo] = []
        if case .array(let skillValues)? = root["skills"] {
            for val in skillValues {
                switch val {
                case .string(let name) where !name.isEmpty:
                    skills.append(OuroSkillInfo(name: name))
                case .object(let obj):
                    if let name = Self.string(obj, "name"), !name.isEmpty {
                        skills.append(OuroSkillInfo(name: name, description: Self.string(obj, "description")))
                    }
                default:
                    continue
                }
            }
        }

        var plugins: [OuroPluginInfo] = []
        if case .array(let pluginValues)? = root["plugins"] {
            for val in pluginValues {
                switch val {
                case .string(let name) where !name.isEmpty:
                    plugins.append(OuroPluginInfo(name: name))
                case .object(let obj):
                    if let name = Self.string(obj, "name"), !name.isEmpty {
                        plugins.append(OuroPluginInfo(
                            name: name,
                            version: Self.string(obj, "version"),
                            skills: Self.stringArray(obj["skills"]),
                            mcpServers: Self.stringArray(obj["mcp_servers"] ?? obj["mcpServers"])
                        ))
                    }
                default:
                    continue
                }
            }
        }

        let habits = Self.parseContinuityList(root["habits"], kind: "habit")
        let scheduled = Self.parseContinuityList(
            root["scheduled_tasks"] ?? root["scheduledTasks"] ?? root["tasks"],
            kind: "scheduled_task"
        )

        return OuroBundleInfo(
            agent: Self.string(root, "agent"),
            engineMarker: Self.string(root, "engine_marker") ?? Self.string(root, "engineMarker"),
            lanes: lanes,
            skills: skills,
            plugins: plugins,
            habits: habits,
            scheduledTasks: scheduled
        )
    }

    static func parseLane(_ raw: JSONValue?) -> OuroLaneConfig? {
        guard case .object(let obj)? = raw else { return nil }
        return OuroLaneConfig(
            provider: Self.string(obj, "provider"),
            model: Self.string(obj, "model"),
            maxTokens: Self.int(obj, "max_tokens") ?? Self.int(obj, "maxTokens"),
            effort: Self.string(obj, "effort"),
            thinking: Self.bool(obj, "thinking"),
            complete: Self.bool(obj, "complete")
        )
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

    private static func queryValue(_ value: String) -> String {
        let allowed = CharacterSet.urlQueryAllowed.subtracting(CharacterSet(charactersIn: "&=+#%"))
        return value.addingPercentEncoding(withAllowedCharacters: allowed) ?? value
    }

    public func events() -> AsyncThrowingStream<OuroEvent, Error> {
        AsyncThrowingStream { continuation in
            let task = Task {
                do {
                    guard var components = URLComponents(url: baseURL, resolvingAgainstBaseURL: false) else {
                        throw OuroDaemonError.invalidConfiguration("Could not build the daemon event URL.")
                    }
                    components.scheme = "ws"
                    components.path = "/v1/events"
                    guard let url = components.url else {
                        throw OuroDaemonError.invalidConfiguration("Could not build the daemon event URL.")
                    }
                    var request = URLRequest(url: url)
                    request.setValue("Bearer \(bearerToken)", forHTTPHeaderField: "Authorization")
                    let socket = URLSession.shared.webSocketTask(with: request)
                    socket.resume()
                    defer { socket.cancel(with: .goingAway, reason: nil) }
                    while !Task.isCancelled {
                        let message = try await socket.receive()
                        let data: Data
                        switch message {
                        case .data(let bytes): data = bytes
                        case .string(let text): data = Data(text.utf8)
                        @unknown default:
                            throw OuroDaemonError.invalidResponse("The daemon sent an unsupported WebSocket event.")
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
        try await request(path, method: "GET", body: Optional<String>.none)
    }

    private func post<T: Decodable, Body: Encodable>(_ path: String, body: Body) async throws -> T {
        try await request(path, method: "POST", body: body)
    }

    private func request<T: Decodable, Body: Encodable>(_ path: String, method: String, body: Body?) async throws -> T {
        let data = try await sendRaw(path, method: method, body: body)
        return try decode(data, path: path)
    }

    private func sendRaw<Body: Encodable>(_ path: String, method: String, body: Body?) async throws -> Data {
        guard let url = URL(string: path, relativeTo: baseURL)?.absoluteURL else {
            throw OuroDaemonError.invalidConfiguration("Could not build the daemon API URL.")
        }
        var request = URLRequest(url: url)
        request.httpMethod = method
        request.setValue("Bearer \(bearerToken)", forHTTPHeaderField: "Authorization")
        if let body {
            request.httpBody = try JSONEncoder.ouro.encode(body)
            request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        }
        let response = try await transport.send(request)
        guard (200..<300).contains(response.statusCode) else {
            let body = String(decoding: response.data, as: UTF8.self)
            throw OuroDaemonError.http(status: response.statusCode, body: body)
        }
        return response.data
    }

    private func decode<T: Decodable>(_ data: Data, path: String) throws -> T {
        do {
            return try JSONDecoder.ouro.decode(T.self, from: data)
        } catch {
            throw OuroDaemonError.invalidResponse("The response for \(path) did not match the companion API contract. Check the daemon version and retry.")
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
