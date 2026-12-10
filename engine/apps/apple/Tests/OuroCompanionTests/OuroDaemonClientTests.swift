import Foundation
import XCTest
@testable import OuroCompanion

actor MockTransport: OuroHTTPTransport {
    private let handler: @Sendable (URLRequest) -> OuroHTTPResponse
    private var requests: [URLRequest] = []

    init(_ body: String, statusCode: Int = 200) {
        let response = OuroHTTPResponse(statusCode: statusCode, data: Data(body.utf8))
        self.handler = { _ in response }
    }

    init(responses: [String: String], fallback: String = #"{"result":{}}"#) {
        let map = responses.mapValues { OuroHTTPResponse(statusCode: 200, data: Data($0.utf8)) }
        let fallbackResponse = OuroHTTPResponse(statusCode: 200, data: Data(fallback.utf8))
        self.handler = { request in
            map[request.url?.path ?? ""] ?? fallbackResponse
        }
    }

    init(handler: @escaping @Sendable (URLRequest) -> OuroHTTPResponse) {
        self.handler = handler
    }

    func send(_ request: URLRequest) async throws -> OuroHTTPResponse {
        requests.append(request)
        return handler(request)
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

    func testRefreshDecodesV2Alpha5StatusAndHandlesMissingBundleGracefully() async throws {
        let transport = MockTransport { request in
            switch request.url?.path {
            case "/v1/health":
                return OuroHTTPResponse(statusCode: 200, data: Data(#"{"ok":true,"status":"ok","agent":"companion"}"#.utf8))
            case "/v1/status":
                return OuroHTTPResponse(statusCode: 200, data: Data(#"""
                {
                  "status":"ready",
                  "message":"Agent `companion` is ready.",
                  "engine":{"name":"ouroboros-v2","version":"2.0.0-alpha.5"},
                  "agent":"companion",
                  "ready":true,
                  "paused":false,
                  "lanes_complete":{"outward":true,"inner":true},
                  "skills_count":4,
                  "plugins_count":1,
                  "state":{"db_present":true,"records":{"obligations":1,"obligations/inner":1,"habits":3,"scheduled_tasks":2,"episodes":5,"cares":2}},
                  "mcp_servers":{
                    "configured":2,
                    "connected":1,
                    "failed":1,
                    "attempted":true,
                    "servers":[
                      {"name":"github","transport":"stdio","status":"connected","connected":true,"tools_count":12,"tools":["mcp__github__list_issues"]},
                      {"name":"browser","transport":"http","status":"failed","connected":false,"tools_count":0,"error":"connection refused"}
                    ],
                    "diagnostics":["browser: connection refused"]
                  }
                }
                """#.utf8))
            case "/v1/bundle":
                return OuroHTTPResponse(statusCode: 404, data: Data(#"{"ok":false,"error":{"code":"not_found"}}"#.utf8))
            case "/v1/conversations":
                return OuroHTTPResponse(statusCode: 200, data: Data(#"{"conversations":[]}"#.utf8))
            case "/v1/obligations":
                return OuroHTTPResponse(statusCode: 200, data: Data(#"{"outward":[{"id":"o1","title":"Reply to Ari","status":"open"}],"inner":[{"id":"o2","title":"Consolidate diary","status":"pending"}],"total":2}"#.utf8))
            case "/v1/senses":
                return OuroHTTPResponse(statusCode: 200, data: Data(#"{"paused":false,"senses":[]}"#.utf8))
            case "/v1/approvals":
                return OuroHTTPResponse(statusCode: 200, data: Data(#"{"approvals":[]}"#.utf8))
            default:
                return OuroHTTPResponse(statusCode: 200, data: Data("{}".utf8))
            }
        }

        let client = try OuroDaemonClient(baseURL: URL(string: "http://127.0.0.1:4318")!, bearerToken: "token", transport: transport)
        let state = await MainActor.run { OuroCompanionState(client: client) }
        await state.refresh()

        await MainActor.run {
            XCTAssertNil(state.errorMessage)
            XCTAssertTrue(state.bundleUnavailable)
            XCTAssertEqual(state.engineVersion, "2.0.0-alpha.5")
            XCTAssertEqual(state.skillsCount, 4)
            XCTAssertEqual(state.mcpServers?.configured, 2)
            XCTAssertEqual(state.mcpServers?.connected, 1)
            XCTAssertEqual(state.mcpServers?.failed, 1)
            XCTAssertEqual(state.mcpServers?.servers.count, 2)
            XCTAssertEqual(state.mcpServers?.servers.first?.toolsCount, 12)
            XCTAssertEqual(state.mcpServers?.diagnostics.count, 1)
            XCTAssertEqual(state.obligationsCount, 2)
            XCTAssertEqual(state.obligations.first?.lane, "outward")
            XCTAssertEqual(state.obligations.last?.lane, "inner")
            XCTAssertEqual(state.habitsCount, 3)
            XCTAssertEqual(state.scheduledTasksCount, 2)
            XCTAssertEqual(state.episodesCount, 5)
            XCTAssertEqual(state.caresCount, 2)
            XCTAssertTrue(state.habits.isEmpty)
        }
    }

    func testRefreshDecodesV2Alpha6BundleLanesSkillsAndContinuityItems() async throws {
        let transport = MockTransport { request in
            switch request.url?.path {
            case "/v1/health":
                return OuroHTTPResponse(statusCode: 200, data: Data(#"{"status":"ok"}"#.utf8))
            case "/v1/status":
                return OuroHTTPResponse(statusCode: 200, data: Data(#"{"status":"ready","engine":{"name":"ouroboros-v2","version":"2.0.0-alpha.6"},"skills_count":2}"#.utf8))
            case "/v1/bundle":
                return OuroHTTPResponse(statusCode: 200, data: Data(#"""
                {
                  "agent":"companion",
                  "engine_marker":"v2",
                  "lanes":{
                    "outward":{"provider":"anthropic","model":"claude-sonnet-4","effort":"medium","thinking":true,"complete":true},
                    "inner":{"provider":"anthropic","model":"claude-haiku-4","effort":"low","thinking":false,"complete":true}
                  },
                  "skills":["skill-management",{"name":"calendar","description":"Manage calendar events"}],
                  "plugins":[{"name":"core","version":"1.2.0","skills":["calendar"],"mcp_servers":["github"]}],
                  "habits":[{"id":"h1","title":"Morning briefing","cadence":"daily","status":"active","last_run":"2026-12-10T08:00:00Z"},"Evening check-in"],
                  "scheduled_tasks":[{"id":"st1","title":"Send weekly summary","schedule":"0 9 * * 1","status":"scheduled"}]
                }
                """#.utf8))
            case "/v1/conversations":
                return OuroHTTPResponse(statusCode: 200, data: Data(#"{"conversations":[]}"#.utf8))
            case "/v1/obligations":
                return OuroHTTPResponse(statusCode: 200, data: Data(#"""
                {
                  "outward":[{"id":"o1","title":"Draft memo","status":"open"}],
                  "inner":[],
                  "episodes":[{"id":"ep1","title":"Shipped alpha.5","summary":"Completed release verification"}],
                  "cares":[{"id":"c1","title":"Ari's launch prep","status":"active"}]
                }
                """#.utf8))
            case "/v1/senses":
                return OuroHTTPResponse(statusCode: 200, data: Data(#"{"senses":[]}"#.utf8))
            case "/v1/approvals":
                return OuroHTTPResponse(statusCode: 200, data: Data(#"{"approvals":[]}"#.utf8))
            default:
                return OuroHTTPResponse(statusCode: 200, data: Data("{}".utf8))
            }
        }

        let client = try OuroDaemonClient(baseURL: URL(string: "http://127.0.0.1:4318")!, bearerToken: "token", transport: transport)
        let state = await MainActor.run { OuroCompanionState(client: client) }
        await state.refresh()

        await MainActor.run {
            XCTAssertFalse(state.bundleUnavailable)
            XCTAssertEqual(state.effectiveLanes?.outward?.model, "claude-sonnet-4")
            XCTAssertEqual(state.effectiveLanes?.outward?.effort, "medium")
            XCTAssertEqual(state.effectiveLanes?.inner?.model, "claude-haiku-4")
            XCTAssertEqual(state.skills.count, 2)
            XCTAssertEqual(state.skills.first?.name, "skill-management")
            XCTAssertEqual(state.skills.last?.description, "Manage calendar events")
            XCTAssertEqual(state.plugins.count, 1)
            XCTAssertEqual(state.habits.count, 2)
            XCTAssertEqual(state.habits.first?.schedule, "daily")
            XCTAssertEqual(state.habits.last?.title, "Evening check-in")
            XCTAssertEqual(state.scheduledTasks.count, 1)
            XCTAssertEqual(state.scheduledTasks.first?.schedule, "0 9 * * 1")
            XCTAssertEqual(state.episodes.count, 1)
            XCTAssertEqual(state.cares.count, 1)
        }
    }

    func testSearchUsesV1SearchAndFallsBackToActionOn404Only() async throws {
        let fallbackTransport = MockTransport { request in
            switch request.url?.path {
            case "/v1/search":
                return OuroHTTPResponse(statusCode: 404, data: Data(#"{"ok":false}"#.utf8))
            case "/v1/actions/search":
                return OuroHTTPResponse(statusCode: 200, data: Data(#"""
                {
                  "ok":true,
                  "action":"search",
                  "data":{
                    "query":"launch",
                    "truncated":true,
                    "matches":[
                      {"source":"desk/diary/2026-12-09.md","line":12,"snippet":"Launch checklist reviewed"},
                      {"source":"desk/notes/roadmap.md","line":3,"snippet":"Notes for launch"},
                      {"source":"arc/obligations/obl-1","id":"obl-1","kind":"obligations","snippet":"Follow up on launch"},
                      {"source":"arc/episodes/ep-1","id":"ep-1","kind":"episodes","snippet":"Launch dry run"}
                    ]
                  }
                }
                """#.utf8))
            default:
                return OuroHTTPResponse(statusCode: 200, data: Data("{}".utf8))
            }
        }

        let client = try OuroDaemonClient(baseURL: URL(string: "http://127.0.0.1:4318")!, bearerToken: "token", transport: fallbackTransport)
        let state = await MainActor.run { OuroCompanionState(client: client) }
        await state.search("launch")

        let requests = await fallbackTransport.recordedRequests()
        XCTAssertEqual(requests.map { "\($0.httpMethod ?? "") \($0.url?.path ?? "")" }, ["GET /v1/search", "POST /v1/actions/search"])
        await MainActor.run {
            XCTAssertNil(state.searchError)
            XCTAssertTrue(state.searchTruncated)
            XCTAssertEqual(state.searchMatches.count, 4)
            XCTAssertEqual(state.searchMatches[0].category, "diary")
            XCTAssertEqual(state.searchMatches[0].line, 12)
            XCTAssertEqual(state.searchMatches[1].category, "notes")
            XCTAssertEqual(state.searchMatches[2].category, "obligations")
            XCTAssertEqual(state.searchMatches[3].category, "episodes")
        }

        // Non-404 error must NOT fall back to /v1/actions/search
        let errorTransport = MockTransport("boom", statusCode: 500)
        let errorClient = try OuroDaemonClient(baseURL: URL(string: "http://127.0.0.1:4318")!, bearerToken: "token", transport: errorTransport)
        let errorState = await MainActor.run { OuroCompanionState(client: errorClient) }
        await errorState.search("launch")

        let errorRequests = await errorTransport.recordedRequests()
        XCTAssertEqual(errorRequests.map { $0.url?.path ?? "" }, ["/v1/search"])
        await MainActor.run {
            XCTAssertNotNil(errorState.searchError)
            XCTAssertTrue(errorState.searchMatches.isEmpty)
        }

        await state.search("   ")
        await MainActor.run {
            XCTAssertTrue(state.searchMatches.isEmpty)
            XCTAssertFalse(state.searchTruncated)
            XCTAssertNil(state.searchError)
        }
    }

    func testStreamingEventsUpdateInPlaceReconcileCompletionAndDecodeMediaAttachments() async throws {
        let tinyPngBase64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+X2ZkAAAAASUVORK5CYII="
        let convBody = """
        {
          "conversations":[
            {
              "id":"c1",
              "title":"Primary",
              "messages":[
                {
                  "id":"m1",
                  "role":"assistant",
                  "text":"Here is the screenshot.",
                  "content":[{"type":"media","handle":"img-1","mime_type":"image/png","alt_text":"Home view","data_url":"data:image/png;base64,\(tinyPngBase64)"}]
                }
              ]
            },
            {"id":"c2","title":"Background","messages":[]}
          ]
        }
        """
        let transport = MockTransport(responses: [
            "/v1/health": #"{"status":"ok"}"#,
            "/v1/status": #"{"status":"ready"}"#,
            "/v1/conversations": convBody,
            "/v1/obligations": #"{"outward":[],"inner":[]}"#,
            "/v1/senses": #"{"senses":[]}"#,
            "/v1/approvals": #"{"approvals":[]}"#,
        ])

        let client = try OuroDaemonClient(baseURL: URL(string: "http://127.0.0.1:4318")!, bearerToken: "token", transport: transport)
        let state = await MainActor.run { OuroCompanionState(client: client) }
        await state.refresh()

        await MainActor.run {
            let messages = state.messages(for: "c1")
            XCTAssertEqual(messages.count, 1)
            let att = messages.first?.attachments.first
            XCTAssertEqual(att?.isImage, true)
            XCTAssertEqual(att?.displayLabel, "Home view")
            XCTAssertNotNil(att?.decodedImageData())

            _ = state.applyEvent(OuroEvent(type: "turn_started", data: .object(["session": .string("c1")])))
            XCTAssertTrue(state.isConversationStreaming("c1"))
            XCTAssertEqual(state.messages(for: "c1").last?.id, "stream-c1")
            XCTAssertEqual(state.messages(for: "c1").last?.isStreaming, true)

            _ = state.applyEvent(OuroEvent(type: "turn_delta", data: .object(["session": .string("c1"), "delta": .string("Hello ")])))
            _ = state.applyEvent(OuroEvent(type: "turn_delta", data: .object(["session": .string("c1"), "delta": .string("world!")])))
            XCTAssertEqual(state.messages(for: "c1").count, 2)
            XCTAssertEqual(state.messages(for: "c1").last?.id, "stream-c1")
            XCTAssertEqual(state.messages(for: "c1").last?.text, "Hello world!")

            _ = state.applyEvent(OuroEvent(type: "turn_completed", data: .object([
                "id": .string("done-1"),
                "session": .string("c1"),
                "role": .string("assistant"),
                "text": .string("Hello world!"),
            ])))
            XCTAssertFalse(state.isConversationStreaming("c1"))
            XCTAssertEqual(state.messages(for: "c1").count, 2)
            XCTAssertEqual(state.messages(for: "c1").last?.id, "done-1")

            _ = state.applyEvent(OuroEvent(type: "turn_completed", data: .object([
                "id": .string("bg-1"),
                "session": .string("c2"),
                "role": .string("assistant"),
                "text": .string("Ping"),
            ])))
            XCTAssertEqual(state.conversations.first(where: { $0.id == "c2" })?.unread, true)
            state.selectedConversationID = "c2"
            XCTAssertEqual(state.conversations.first(where: { $0.id == "c2" })?.unread, false)

            _ = state.applyEvent(OuroEvent(type: "turn_started", data: .object(["session": .string("c2")])))
            let effect = state.applyEvent(OuroEvent(type: "approval_required", data: .object(["session": .string("c2")])))
            XCTAssertFalse(state.isConversationStreaming("c2"))
            XCTAssertTrue(effect.refreshApprovals)
        }
    }

    private func jsonBody(_ request: URLRequest) throws -> [String: Any] {
        let data = try XCTUnwrap(request.httpBody)
        return try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
    }
}
