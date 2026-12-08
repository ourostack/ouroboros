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

public struct OuroStatus: Codable, Equatable, Sendable {
    public let status: String
    public let message: String?

    public init(status: String, message: String? = nil) {
        self.status = status
        self.message = message
    }
}

public struct OuroMessage: Codable, Equatable, Identifiable, Sendable {
    public let id: String
    public let role: String
    public let text: String
    public let createdAt: Date?

    public init(id: String, role: String, text: String, createdAt: Date? = nil) {
        self.id = id
        self.role = role
        self.text = text
        self.createdAt = createdAt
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

    public init(id: String, title: String, status: String? = nil, dueAt: Date? = nil) {
        self.id = id
        self.title = title
        self.status = status
        self.dueAt = dueAt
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

    public init(id: String, title: String, digest: String, summary: String? = nil) {
        self.id = id
        self.title = title
        self.digest = digest
        self.summary = summary
    }
}

public enum OuroDecision: String, Codable, Sendable {
    case approve
    case deny
}

public struct OuroEvent: Codable, Sendable {
    public let type: String
    public let data: JSONValue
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

private struct ConversationsEnvelope: Decodable {
    let conversations: [OuroConversation]
}

private struct ObligationsEnvelope: Decodable {
    let outward: [OuroObligation]?
    let inner: [OuroObligation]?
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

    public func conversations() async throws -> [OuroConversation] {
        let data = try await sendRaw("v1/conversations", method: "GET", body: Optional<String>.none)
        if let wrapped = try? JSONDecoder.ouro.decode(ConversationsEnvelope.self, from: data) {
            return wrapped.conversations
        }
        return try decode(data, path: "v1/conversations")
    }

    public func obligations() async throws -> [OuroObligation] {
        let data = try await sendRaw("v1/obligations", method: "GET", body: Optional<String>.none)
        if let wrapped = try? JSONDecoder.ouro.decode(ObligationsEnvelope.self, from: data),
           wrapped.outward != nil || wrapped.inner != nil {
            return (wrapped.outward ?? []) + (wrapped.inner ?? [])
        }
        return try decode(data, path: "v1/obligations")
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
        return try await post("v1/conversations/\(try Self.segment(conversationID))/messages", body: ["text": text])
    }

    public func decideApproval(id: String, decision: OuroDecision, digest: String) async throws -> JSONValue {
        try await post("v1/approvals/\(try Self.segment(id))/decide", body: ["decision": decision.rawValue, "digest": digest])
    }

    public func invokeAction<Input: Encodable>(name: String, input: Input) async throws -> JSONValue {
        try await post("v1/actions/\(try Self.segment(name))", body: input)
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
