import Foundation
import XCTest
@testable import OuroCompanion

actor MockTransport: OuroHTTPTransport {
    private let responses: [String: OuroHTTPResponse]
    private let fallback: OuroHTTPResponse
    private var requests: [URLRequest] = []

    init(_ body: String, statusCode: Int = 200) {
        fallback = OuroHTTPResponse(statusCode: statusCode, data: Data(body.utf8))
        responses = [:]
    }

    init(responses: [String: String], fallback: String = #"{"result":{}}"#) {
        self.responses = responses.mapValues { OuroHTTPResponse(statusCode: 200, data: Data($0.utf8)) }
        self.fallback = OuroHTTPResponse(statusCode: 200, data: Data(fallback.utf8))
    }

    func send(_ request: URLRequest) async throws -> OuroHTTPResponse {
        requests.append(request)
        return responses[request.url?.path ?? ""] ?? fallback
    }

    func recordedRequests() -> [URLRequest] { requests }
}

final class OuroDaemonClientTests: XCTestCase {
    func testHealthDecodesAndUsesBearerAuth() async throws {
        let transport = MockTransport(#"{"status":"ok"}"#)
        let client = try OuroDaemonClient(baseURL: URL(string: "http://127.0.0.1:4318")!, bearerToken: "test-token", transport: transport)

        let health = try await client.health()
        let requests = await transport.recordedRequests()
        let request = try XCTUnwrap(requests.first)

        XCTAssertEqual(health.status, "ok")
        XCTAssertEqual(request.url?.path, "/v1/health")
        XCTAssertEqual(request.value(forHTTPHeaderField: "Authorization"), "Bearer test-token")
    }

    func testSendMessageEncodesWireBodyAndEscapesConversationId() async throws {
        let transport = MockTransport(#"{"id":"m-1","role":"person","text":"Hello"}"#)
        let client = try OuroDaemonClient(baseURL: URL(string: "http://127.0.0.1:4318")!, bearerToken: "token", transport: transport)

        let message = try await client.sendMessage(conversationID: "chat/one", text: "Hello")
        let requests = await transport.recordedRequests()
        let request = try XCTUnwrap(requests.first)

        XCTAssertEqual(message.id, "m-1")
        let url = try XCTUnwrap(request.url)
        XCTAssertEqual(URLComponents(url: url, resolvingAgainstBaseURL: false)?.percentEncodedPath, "/v1/conversations/chat%2Fone/messages")
        XCTAssertEqual(try jsonBody(request)["text"] as? String, "Hello")
    }

    func testApprovalDigestRejectsStaleDecisionBeforeWireCall() async throws {
        let transport = MockTransport(responses: [
            "/v1/health": #"{"status":"ok"}"#,
            "/v1/status": #"{"status":"ready"}"#,
            "/v1/conversations": "[]",
            "/v1/obligations": "[]",
            "/v1/senses": "[]",
            "/v1/approvals": #"[{"id":"approval-1","title":"Review","digest":"new"}]"#,
        ])
        let client = try OuroDaemonClient(baseURL: URL(string: "http://127.0.0.1:4318")!, bearerToken: "token", transport: transport)
        let state = await MainActor.run { OuroCompanionState(client: client) }
        await state.refresh()
        let approval = try await MainActor.run { try XCTUnwrap(state.approvals.first) }

        do {
            try await state.decideCheckpoint(approval, decision: .approve, reviewedDigest: "old", confirmed: true)
            XCTFail("Expected stale digest rejection.")
        } catch {
            XCTAssertEqual(error as? OuroDaemonError, .staleDigest)
        }
        let requests = await transport.recordedRequests()
        XCTAssertFalse(requests.contains { $0.url?.path == "/v1/approvals/approval-1/decide" })
    }

    func testCheckpointDecisionRemovesApprovalOnlyAfterSuccessfulRequest() async throws {
        let transport = MockTransport(responses: [
            "/v1/health": #"{"status":"ok"}"#,
            "/v1/status": #"{"status":"ready"}"#,
            "/v1/conversations": "[]",
            "/v1/obligations": "[]",
            "/v1/senses": "[]",
            "/v1/approvals": #"[{"id":"approval-1","title":"Review","digest":"d1"}]"#,
            "/v1/approvals/approval-1/decide": #"{"accepted":true}"#,
        ])
        let client = try OuroDaemonClient(baseURL: URL(string: "http://127.0.0.1:4318")!, bearerToken: "token", transport: transport)
        let state = await MainActor.run { OuroCompanionState(client: client) }
        await state.refresh()
        let approval = try await MainActor.run { try XCTUnwrap(state.approvals.first) }

        try await state.decideCheckpoint(approval, decision: .approve, reviewedDigest: "d1", confirmed: true)

        let remaining = await MainActor.run { state.approvals }
        let requests = await transport.recordedRequests()
        let request = try XCTUnwrap(requests.last)
        XCTAssertTrue(remaining.isEmpty)
        XCTAssertEqual(request.url?.path, "/v1/approvals/approval-1/decide")
        let body = try jsonBody(request)
        XCTAssertEqual(body["decision"] as? String, "approve")
        XCTAssertEqual(body["digest"] as? String, "d1")
    }

    func testSensePauseUsesSharedActionAndUpdatesStateAfterSuccess() async throws {
        let transport = MockTransport(responses: [
            "/v1/health": #"{"status":"ok"}"#,
            "/v1/status": #"{"status":"ready"}"#,
            "/v1/conversations": "[]",
            "/v1/obligations": "[]",
            "/v1/senses": #"[{"id":"mail","name":"Mail","status":"healthy","paused":false}]"#,
            "/v1/approvals": "[]",
        ])
        let client = try OuroDaemonClient(baseURL: URL(string: "http://127.0.0.1:4318")!, bearerToken: "token", transport: transport)
        let state = await MainActor.run { OuroCompanionState(client: client) }
        await state.refresh()
        let currentSense = await MainActor.run { state.senses.first }
        let sense = try XCTUnwrap(currentSense)

        try await state.setSensePaused(sense, paused: true)

        let updated = await MainActor.run { state.senses.first }
        let requests = await transport.recordedRequests()
        let request = try XCTUnwrap(requests.last)
        XCTAssertEqual(updated?.paused, true)
        XCTAssertEqual(request.url?.path, "/v1/actions/set_sense_paused")
        let body = try jsonBody(request)
        XCTAssertEqual(body["senseId"] as? String, "mail")
        XCTAssertEqual(body["paused"] as? Bool, true)

        try await state.setSensePaused(sense, paused: false)
        let resumed = await MainActor.run { state.senses.first }
        let resumeRequests = await transport.recordedRequests()
        let resumeRequest = try XCTUnwrap(resumeRequests.last)
        XCTAssertEqual(resumed?.paused, false)
        let resumeBody = try jsonBody(resumeRequest)
        XCTAssertEqual(resumeBody["senseId"] as? String, "mail")
        XCTAssertEqual(resumeBody["paused"] as? Bool, false)
    }

    func testClientRequiresLoopbackAndBearerToken() {
        XCTAssertThrowsError(try OuroDaemonClient(baseURL: URL(string: "http://example.com:4318")!, bearerToken: "token"))
        XCTAssertThrowsError(try OuroDaemonClient(baseURL: URL(string: "http://127.0.0.1:4318")!, bearerToken: " "))
    }

    func testComposedResultDecodesStructuredOuroTree() throws {
        let data = Data(#"{"structuredContent":{"ouro":{"version":"1.0","catalogId":"companion","tree":{"id":"root","component":"Text","props":{"text":"Hello"},"children":[]}}}}"#.utf8)

        let result = try JSONDecoder().decode(OuroComposedResult.self, from: data)
        let surface = try XCTUnwrap(result.ouroSurface())

        XCTAssertEqual(surface.catalogID, "companion")
        XCTAssertEqual(surface.tree.component, "Text")
    }

    func testBundleMigrationRequiresPersonAndNonemptyDestination() async throws {
        let transport = MockTransport(#"{"result":{}}"#)
        let client = try OuroDaemonClient(baseURL: URL(string: "http://127.0.0.1:4318")!, bearerToken: "token", transport: transport)
        let state = await MainActor.run { OuroCompanionState(client: client) }

        do {
            try await state.migrateBundle(destination: " ", actor: .person)
            XCTFail("Expected empty destination rejection.")
        } catch {
            XCTAssertTrue((error as? OuroDaemonError)?.localizedDescription.contains("Choose a destination") == true)
        }
        do {
            try await state.migrateBundle(destination: "/new/location", actor: .agent)
            XCTFail("Expected person-only rejection.")
        } catch {
            XCTAssertTrue((error as? OuroDaemonError)?.localizedDescription.contains("only be started by the person") == true)
        }
        let requests = await transport.recordedRequests()
        XCTAssertTrue(requests.isEmpty)
    }

    func testDecodesLiveDaemonEnvelopeShapes() async throws {
        let transport = MockTransport(responses: [
            "/v1/health": #"{"ok":true,"status":"ok","agent":"companion","paused":false}"#,
            "/v1/status": #"{"status":"ready","message":"Agent companion is ready","ready":true}"#,
            "/v1/conversations": #"{"conversations":[{"id":"c1","title":"c1","preview":"hi","unread":false,"messages":[]}]}"#,
            "/v1/obligations": #"{"outward":[{"id":"o1","title":"Follow up","status":"pending"}],"inner":[{"id":"o2","title":"Consolidate","status":"open"}],"total":2}"#,
            "/v1/senses": #"{"paused":false,"senses":[{"id":"teams","name":"teams","status":"configured","paused":false}]}"#,
            "/v1/approvals": #"{"approvals":[{"id":"cp-1","checkpoint_id":"cp-1","title":"Approve send","digest":"abc","summary":"Run send"}]}"#,
        ])
        let client = try OuroDaemonClient(baseURL: URL(string: "http://127.0.0.1:4318")!, bearerToken: "token", transport: transport)
        let state = await MainActor.run { OuroCompanionState(client: client) }

        await state.refresh()

        let (healthStatus, statusText, convCount, oblCount, senseCount, apprCount) = await MainActor.run {
            (state.health?.status, state.status?.status, state.conversations.count, state.obligations.count, state.senses.count, state.approvals.count)
        }
        XCTAssertEqual(healthStatus, "ok")
        XCTAssertEqual(statusText, "ready")
        XCTAssertEqual(convCount, 1)
        XCTAssertEqual(oblCount, 2)
        XCTAssertEqual(senseCount, 1)
        XCTAssertEqual(apprCount, 1)
    }

    private func jsonBody(_ request: URLRequest) throws -> [String: Any] {
        let data = try XCTUnwrap(request.httpBody)
        return try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
    }
}
