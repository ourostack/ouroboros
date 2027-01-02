import Foundation
import XCTest
@testable import OuroCompanion

actor MockTransport: OuroHTTPTransport {
    typealias Handler = @Sendable (URLRequest) async throws -> OuroHTTPResponse
    private let handler: Handler
    private var requests: [URLRequest] = []

    init(_ body: String, statusCode: Int = 200) {
        let response = OuroHTTPResponse(statusCode: statusCode, data: Data(body.utf8))
        self.handler = { _ in response }
    }

    init(handler: @escaping Handler) {
        self.handler = handler
    }

    func send(_ request: URLRequest) async throws -> OuroHTTPResponse {
        requests.append(request)
        return try await handler(request)
    }

    func recordedRequests() -> [URLRequest] { requests }
}

/// The live daemon's answers to the companion's refresh, as `ouro-daemon`'s Control API shapes them.
private func liveRoutes(_ overrides: [String: String] = [:]) -> [String: String] {
    var routes = [
        "/v1/health": #"{"ok":true,"status":"ok","engine":{"name":"ouroboros-v2","version":"2.0.0"},"agent":"companion","pid":42,"uptime_ms":3600000,"paused":false}"#,
        "/v1/status": #"{"status":"ready","message":"Agent `companion` is ready.","agent":"companion","ready":true,"paused":false}"#,
        "/v1/conversations": #"{"conversations":[]}"#,
        "/v1/obligations": #"{"outward":[],"inner":[],"total":0}"#,
        "/v1/senses": #"{"paused":false,"senses":[]}"#,
        "/v1/approvals": #"{"approvals":[]}"#,
    ]
    routes.merge(overrides) { _, new in new }
    return routes
}

/// A transport that answers `liveRoutes`, lets `handle` answer first, and returns the daemon's 404 envelope otherwise.
private func routed(
    _ overrides: [String: String] = [:],
    handle: (@Sendable (URLRequest) async throws -> OuroHTTPResponse?)? = nil
) -> MockTransport {
    let routes = liveRoutes(overrides)
    return MockTransport { request in
        if let handle, let response = try await handle(request) { return response }
        if let body = routes[request.url?.path ?? ""] {
            return OuroHTTPResponse(statusCode: 200, data: Data(body.utf8))
        }
        return OuroHTTPResponse(statusCode: 404, data: Data(#"{"ok":false,"error":{"code":"not_found","message":"no route"}}"#.utf8))
    }
}

private func makeClient(_ transport: MockTransport, port: Int = 4318, token: String = "token") throws -> OuroDaemonClient {
    try OuroDaemonClient(baseURL: URL(string: "http://127.0.0.1:\(port)")!, bearerToken: token, transport: transport)
}

private func inboundKey(_ request: URLRequest) throws -> String {
    let body = try JSONSerialization.jsonObject(with: request.httpBody ?? Data()) as? [String: Any]
    return body?["inbound_key"] as? String ?? ""
}

private func jsonBody(_ request: URLRequest) throws -> [String: Any] {
    let data = try XCTUnwrap(request.httpBody)
    return try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
}

private func waitUntil(timeout: TimeInterval = 5, _ condition: () async -> Bool) async throws {
    let deadline = Date().addingTimeInterval(timeout)
    while Date() < deadline {
        if await condition() { return }
        try await Task.sleep(for: .milliseconds(20))
    }
    XCTFail("The condition didn't hold within \(timeout) seconds.")
}

private func temporaryDirectory(_ name: String) throws -> URL {
    let url = FileManager.default.temporaryDirectory.appendingPathComponent("\(name)-\(UUID().uuidString)", isDirectory: true)
    try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
    return url
}

final class OuroDaemonClientTests: XCTestCase {
    // MARK: - Contract

    func testHealthDecodesLiveShapeAndUsesBearerAuth() async throws {
        let transport = MockTransport(liveRoutes()["/v1/health"]!)
        let client = try makeClient(transport, token: "test-token")

        let health = try await client.health()
        let requests = await transport.recordedRequests()
        let request = try XCTUnwrap(requests.first)

        XCTAssertEqual(health.status, "ok")
        XCTAssertEqual(health.agent, "companion")
        XCTAssertEqual(health.engine?.version, "2.0.0")
        XCTAssertEqual(health.uptimeMs, 3_600_000)
        XCTAssertEqual(health.paused, false)
        XCTAssertEqual(request.url?.path, "/v1/health")
        XCTAssertEqual(request.value(forHTTPHeaderField: "Authorization"), "Bearer test-token")
        XCTAssertEqual(request.timeoutInterval, 30)
    }

    func testClientRequiresLoopbackAndBearerToken() throws {
        XCTAssertThrowsError(try OuroDaemonClient(baseURL: URL(string: "http://example.com:4318")!, bearerToken: "token"))
        XCTAssertThrowsError(try OuroDaemonClient(baseURL: URL(string: "http://10.0.0.5:4318")!, bearerToken: "token"))
        XCTAssertThrowsError(try OuroDaemonClient(baseURL: URL(string: "https://127.0.0.1:4318")!, bearerToken: "token"))
        XCTAssertThrowsError(try OuroDaemonClient(baseURL: URL(string: "http://127.0.0.1:4318/v1")!, bearerToken: "token"))
        XCTAssertThrowsError(try OuroDaemonClient(baseURL: URL(string: "http://127.0.0.1:4318")!, bearerToken: " "))
        XCTAssertNoThrow(try OuroDaemonClient(baseURL: URL(string: "http://localhost:50123")!, bearerToken: "token"))
        XCTAssertNoThrow(try OuroDaemonClient(baseURL: URL(string: "http://[::1]:50123")!, bearerToken: "token"))
    }

    func testSendMessagePostsTextWithInboundKeyAndReadsTheTurnReport() async throws {
        let transport = MockTransport(#"{"status":"completed","text":"Hello back","session":"chat/one","role":"assistant"}"#)
        let client = try makeClient(transport)

        let result = try await client.sendMessage(conversationID: "chat/one", text: "Hello", inboundKey: "companion:k1")
        let requests = await transport.recordedRequests()
        let request = try XCTUnwrap(requests.first)

        XCTAssertEqual(result.status, "completed")
        XCTAssertEqual(result.replyText, "Hello back")
        XCTAssertNil(result.notice)
        let url = try XCTUnwrap(request.url)
        XCTAssertEqual(URLComponents(url: url, resolvingAgainstBaseURL: false)?.percentEncodedPath, "/v1/conversations/chat%2Fone/messages")
        XCTAssertEqual(request.httpMethod, "POST")
        // A turn runs while the request is open, so the companion waits for it far longer than for a read.
        XCTAssertEqual(request.timeoutInterval, 300)
        let body = try jsonBody(request)
        XCTAssertEqual(body["text"] as? String, "Hello")
        XCTAssertEqual(body["inbound_key"] as? String, "companion:k1")
    }

    func testTurnStatusesBecomePlainNotices() {
        XCTAssertNil(OuroTurnResult(status: "completed", text: "Hi").notice)

        let broken = OuroTurnResult.parse(.object(["status": .string("loop_broken"), "text": .string("the same tool call repeated 3 times")]))
        XCTAssertEqual(broken.replyText, "")
        XCTAssertEqual(broken.notice, "Ouro stopped this turn: the same tool call repeated 3 times")

        let waiting = OuroTurnResult.parse(.object([
            "status": .string("awaiting_approval"),
            "text": .string(""),
            "inbound_key": .string("k2"),
            "approval": .object([
                "checkpoint_id": .string("cp-1"),
                "digest": .string("d1"),
                "tool": .string("send_mail"),
                "expires_at_ms": .number(1_900_000_000_000),
            ]),
        ]))
        XCTAssertEqual(waiting.id, "k2")
        XCTAssertEqual(waiting.checkpoint?.checkpointID, "cp-1")
        XCTAssertEqual(waiting.checkpoint?.tool, "send_mail")
        XCTAssertEqual(waiting.notice, "Ouro is waiting for your approval before it continues.")
        XCTAssertEqual(OuroTurnResult(status: "budget_exceeded", text: "").notice, "Ouro stopped this turn because it reached its budget.")
    }

    func testErrorEnvelopeBecomesOurosOwnSentence() {
        func described(_ status: Int, _ body: String) -> OuroDaemonError {
            OuroDaemonClient.daemonError(status: status, data: Data(body.utf8))
        }
        let unauthorized = described(401, #"{"ok":false,"error":{"code":"unauthorized","message":"missing or invalid bearer token"}}"#)
        XCTAssertTrue(unauthorized.localizedDescription.contains("new token each time it starts"))
        XCTAssertTrue(unauthorized.suggestsRediscovery)

        let paused = described(409, #"{"ok":false,"error":{"code":"sense_paused","message":"sense `imessage` is paused"}}"#)
        XCTAssertEqual(paused.localizedDescription, "Sense `imessage` is paused.")
        XCTAssertFalse(paused.suggestsRediscovery)

        // Ouro's message already names its fix, so it isn't repeated.
        let credential = described(400, #"{"ok":false,"error":{"code":"credential_required","message":"provider `anthropic` needs a credential; run `ouro-v2 auth --provider anthropic`"}}"#)
        XCTAssertEqual(credential.localizedDescription, "Provider `anthropic` needs a credential; run `ouro-v2 auth --provider anthropic`.")

        let notReady = described(409, #"{"ok":false,"error":{"code":"bundle_not_ready","message":"bundle has 2 blocking problem(s); run `ouro-v2 doctor`"}}"#)
        XCTAssertEqual(notReady.localizedDescription, "Bundle has 2 blocking problem(s); run `ouro-v2 doctor`. The Overview lists each problem and its fix.")

        let missing = described(404, #"{"ok":false,"error":{"code":"not_found","message":"no route for GET /v1/bundle"}}"#)
        XCTAssertTrue(missing.localizedDescription.hasPrefix("This version of Ouro doesn't offer that."))

        let noSenses = described(503, #"{"ok":false,"error":{"code":"sense_host_unavailable","message":"no sense host is active on this daemon"}}"#)
        XCTAssertEqual(noSenses.localizedDescription, "Ouro has no senses connected right now, so it can't send through one.")

        XCTAssertEqual(described(502, "<html>bad gateway</html>").localizedDescription, "Bad Gateway.")
        XCTAssertEqual(OuroDaemonError.unreachable(address: "127.0.0.1:1").suggestsRediscovery, true)
    }

    func testComposedResultDecodesStructuredOuroTree() throws {
        let data = Data(#"{"structuredContent":{"ouro":{"version":"1.0","catalogId":"companion","tree":{"id":"root","component":"Text","props":{"text":"Hello"},"children":[]}}}}"#.utf8)

        let result = try JSONDecoder().decode(OuroComposedResult.self, from: data)
        let surface = try XCTUnwrap(result.ouroSurface())

        XCTAssertEqual(surface.catalogID, "companion")
        XCTAssertEqual(surface.tree.component, "Text")
    }

    // MARK: - Finding Ouro

    func testDiscoveryFindsRunningOuroFromBundleStateAndSkipsStaleOnes() throws {
        let root = try temporaryDirectory("ouro-discovery")
        defer { try? FileManager.default.removeItem(at: root) }
        func bundle(_ name: String, descriptor: String?) throws {
            let state = root.appendingPathComponent(name, isDirectory: true).appendingPathComponent("state", isDirectory: true)
            try FileManager.default.createDirectory(at: state, withIntermediateDirectories: true)
            if let descriptor {
                try Data(descriptor.utf8).write(to: state.appendingPathComponent("daemon.json"))
            }
        }
        try bundle("alpha.ouro", descriptor: #"{"pid":101,"addr":"127.0.0.1:50001","token":"t-alpha","agent":"alpha","started_at_ms":2000}"#)
        try bundle("beta.ouro", descriptor: #"{"pid":102,"addr":"127.0.0.1:50002","token":"t-beta","agent":"beta","started_at_ms":3000,"sense_socket":"/tmp/beta.sock"}"#)
        try bundle("crashed.ouro", descriptor: #"{"pid":999,"addr":"127.0.0.1:50003","token":"t","agent":"crashed","started_at_ms":4000}"#)
        try bundle("remote.ouro", descriptor: #"{"pid":103,"addr":"10.0.0.5:50004","token":"t","agent":"remote","started_at_ms":5000}"#)
        try bundle("tokenless.ouro", descriptor: #"{"pid":104,"addr":"127.0.0.1:50005","token":" ","agent":"tokenless","started_at_ms":6000}"#)
        try bundle("idle.ouro", descriptor: nil)
        try bundle("not-a-bundle", descriptor: #"{"pid":101,"addr":"127.0.0.1:50006","token":"t","agent":"x","started_at_ms":7000}"#)
        let alive: (Int) -> Bool = { [101, 102, 103, 104].contains($0) }

        let found = OuroDaemonDiscovery.discover(in: root, isRunning: alive)

        XCTAssertEqual(found.map(\.agent), ["beta", "alpha"], "most recently started first; crashed, remote and tokenless are skipped")
        XCTAssertEqual(found.first?.descriptor.senseSocket, "/tmp/beta.sock")
        XCTAssertEqual(
            OuroDaemonDiscovery.bundles(in: root).map(\.lastPathComponent),
            ["alpha.ouro", "beta.ouro", "crashed.ouro", "idle.ouro", "remote.ouro", "tokenless.ouro"]
        )
        XCTAssertNil(OuroDaemonDiscovery.running(in: root.appendingPathComponent("idle.ouro"), isRunning: alive))
        let alpha = try XCTUnwrap(OuroDaemonDiscovery.running(in: root.appendingPathComponent("alpha.ouro"), isRunning: alive))
        XCTAssertEqual(try alpha.makeClient().address, "127.0.0.1:50001")
        XCTAssertTrue(OuroDaemonDiscovery.processIsRunning(Int(ProcessInfo.processInfo.processIdentifier)))
        XCTAssertFalse(OuroDaemonDiscovery.processIsRunning(0))
    }

    func testStartCommandNamesTheBundle() {
        let home = FileManager.default.homeDirectoryForCurrentUser
        XCTAssertEqual(
            OuroDaemonDiscovery.startCommand(for: home.appendingPathComponent("AgentBundles/me.ouro", isDirectory: true)),
            "ouro-v2 up --bundle ~/AgentBundles/me.ouro"
        )
        XCTAssertEqual(
            OuroDaemonDiscovery.startCommand(for: URL(fileURLWithPath: "/Volumes/Work Drive/me.ouro", isDirectory: true)),
            #"ouro-v2 up --bundle "/Volumes/Work Drive/me.ouro""#
        )
        // A shell doesn't expand ~ inside quotes, so a home path with spaces is written out in full.
        let spaced = home.appendingPathComponent("Agent Bundles/me.ouro", isDirectory: true)
        XCTAssertEqual(
            OuroDaemonDiscovery.startCommand(for: spaced),
            "ouro-v2 up --bundle \"\(spaced.standardizedFileURL.path)\""
        )
        XCTAssertEqual(OuroDaemonDiscovery.shellArgument(for: home.appendingPathComponent("AgentBundles/me.ouro").path), "~/AgentBundles/me.ouro")
    }

    func testAgentSettingsReadLanesTheWayOuroDoes() throws {
        let bundle = try temporaryDirectory("me.ouro")
        defer { try? FileManager.default.removeItem(at: bundle) }
        let agentFile = bundle.appendingPathComponent("agent.json")
        try Data(#"{"name":"me","outward":{"provider":"anthropic","model":"claude-opus-4","effort":"X-High"},"agentFacing":{"provider":"openai","model":"gpt-5","reasoning_effort":"low"}}"#.utf8).write(to: agentFile)

        let settings = try XCTUnwrap(OuroAgentSettings.load(bundleURL: bundle, daemonStartedAtMs: nil))
        XCTAssertEqual(settings.lanes.outward?.model, "claude-opus-4")
        XCTAssertEqual(settings.lanes.outward?.effort, "xhigh")
        XCTAssertEqual(settings.lanes.outward?.modelAndEffort, "claude-opus-4 · extra-high effort")
        XCTAssertEqual(settings.lanes.inner?.provider, "openai", "the legacy agentFacing key still names the inner lane")
        XCTAssertEqual(settings.lanes.inner?.modelAndEffort, "gpt-5 · low effort")
        XCTAssertEqual(settings.lanes.inner?.complete, true)
        XCTAssertFalse(settings.changedSinceStart)

        // An effort Ouro doesn't know is ignored, so the provider's default applies; a blank model is missing.
        try Data(#"{"outward":{"provider":"anthropic","model":"claude-opus-4","effort":"turbo"},"inner":{"provider":"openai","model":" "}}"#.utf8).write(to: agentFile)
        let lenient = try XCTUnwrap(OuroAgentSettings.load(bundleURL: bundle, daemonStartedAtMs: nil))
        XCTAssertNil(lenient.lanes.outward?.effort)
        XCTAssertEqual(lenient.lanes.outward?.modelAndEffort, "claude-opus-4 · default effort")
        XCTAssertNil(lenient.lanes.inner?.modelAndEffort)
        XCTAssertEqual(lenient.lanes.inner?.complete, false)

        // Ouro reads agent.json once, at start: an edit after that isn't what it runs with.
        let startedLongAgo: Int64 = 1_000
        XCTAssertEqual(OuroAgentSettings.load(bundleURL: bundle, daemonStartedAtMs: startedLongAgo)?.changedSinceStart, true)
        let startedJustNow = Int64(Date().timeIntervalSince1970 * 1000) + 60_000
        XCTAssertEqual(OuroAgentSettings.load(bundleURL: bundle, daemonStartedAtMs: startedJustNow)?.changedSinceStart, false)
        XCTAssertNil(OuroAgentSettings.load(bundleURL: bundle.appendingPathComponent("missing"), daemonStartedAtMs: nil))
    }

    func testRefreshFollowsOuroToItsNewAddressAfterARestart() async throws {
        let gone = MockTransport { _ in throw URLError(.cannotConnectToHost) }
        let old = try makeClient(gone, port: 4318, token: "old")
        let fresh = try makeClient(routed(), port: 50123, token: "new")
        let state = await MainActor.run { OuroCompanionState(client: old, rediscover: { fresh }) }

        await state.refresh()

        await MainActor.run {
            XCTAssertFalse(state.isOffline)
            XCTAssertNil(state.errorMessage)
            XCTAssertEqual(state.address, "127.0.0.1:50123")
            XCTAssertEqual(state.status?.status, "ready")
        }
    }

    func testRefreshSaysOuroIsNotRunningWhenNothingAnswers() async throws {
        let gone = MockTransport { _ in throw URLError(.cannotConnectToHost) }
        let state = await MainActor.run { OuroCompanionState(client: try! makeClient(gone), rediscover: { nil }) }

        await state.refresh()

        await MainActor.run {
            XCTAssertTrue(state.isOffline)
            XCTAssertEqual(state.errorMessage, "Ouro isn't answering at 127.0.0.1:4318. Start it with `ouro-v2 up`; the companion reconnects when it's back.")
        }
    }

    // MARK: - Overview

    func testCountsOuroCouldNotReadAreUnknownNotZero() async throws {
        let transport = routed([
            "/v1/status": #"{"status":"partial","message":"Partly read.","agent":"companion","ready":false,"paused":null,"pending_approvals":null,"running_jobs":null,"state":{"db_present":null,"records":null,"read_error":"too slow","unread":["records"]}}"#,
            "/v1/obligations": #"{"outward":[{"id":"o1","title":"Reply to Ari","status":"open"}],"inner":[],"total":1}"#,
        ])
        let state = await MainActor.run { OuroCompanionState(client: try! makeClient(transport)) }
        await MainActor.run {
            XCTAssertNil(state.obligationsCount, "nothing has answered yet")
            XCTAssertNil(state.continuityTotalCount)
        }
        await state.refresh()

        await MainActor.run {
            XCTAssertEqual(state.status?.status, "partial")
            XCTAssertNil(state.status?.state?.dbPresent)
            XCTAssertEqual(state.obligationsCount, 1)
            XCTAssertNil(state.habitsCount)
            XCTAssertNil(state.episodesCount)
            XCTAssertNil(state.continuityTotalCount)
        }
        let current = await MainActor.run { state.status?.state }
        let runtime = try XCTUnwrap(current)
        let encoded = try XCTUnwrap(JSONSerialization.jsonObject(with: JSONEncoder().encode(runtime)) as? [String: Any])
        XCTAssertNil(encoded["db_present"])
    }

    func testPartialRecordCountsKeepMeasuredValuesBesideUnknownValues() async throws {
        let transport = routed([
            "/v1/status": #"{"status":"partial","message":"Partly read.","agent":"companion","ready":false,"state":{"db_present":true,"records":{"obligations":7,"cares":null},"read_error":"too slow","unread":["records.cares"]}}"#,
        ])
        let status = try await makeClient(transport).status()
        XCTAssertEqual(status.state?.recordCount("obligations"), 7)
        XCTAssertNil(status.state?.recordCount("cares"))
    }

    func testRefreshDecodesLiveStatusRuntimeAndContinuity() async throws {
        let transport = routed([
            "/v1/status": #"""
            {
              "status":"ready",
              "message":"Agent `companion` is ready.",
              "engine":{"name":"ouroboros-v2","version":"2.0.0-alpha.5"},
              "agent":"companion",
              "ready":true,
              "paused":false,
              "lanes_complete":{"outward":true,"inner":false},
              "skills_count":4,
              "plugins_count":1,
              "pending_approvals":0,
              "running_jobs":2,
              "diagnostics":{"error":0,"warning":0,"info":3},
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
            """#,
            "/v1/obligations": #"{"outward":[{"id":"o1","title":"Reply to Ari","status":"open"}],"inner":[{"id":"o2","title":"Consolidate diary","status":"pending"}],"total":2}"#,
        ])
        let state = await MainActor.run { OuroCompanionState(client: try! makeClient(transport)) }
        await state.refresh()

        await MainActor.run {
            XCTAssertNil(state.errorMessage)
            XCTAssertEqual(state.agentName, "companion")
            XCTAssertEqual(state.engineVersion, "2.0.0-alpha.5")
            XCTAssertEqual(state.health?.uptimeMs, 3_600_000)
            XCTAssertEqual(state.status?.lanesComplete?.inner, false)
            XCTAssertEqual(state.status?.runningJobs, 2)
            XCTAssertEqual(state.status?.diagnostics, OuroDiagnosticCounts(error: 0, warning: 0, info: 3))
            XCTAssertEqual(state.skillsCount, 4)
            XCTAssertEqual(state.pluginsCount, 1)
            XCTAssertEqual(state.mcpServers?.servers.count, 2)
            XCTAssertEqual(state.mcpServers?.servers.first?.toolsCount, 12)
            XCTAssertEqual(state.mcpServers?.diagnostics.count, 1)
            XCTAssertEqual(state.obligationsCount, 2)
            XCTAssertEqual(state.obligations.first?.lane, "outward")
            XCTAssertEqual(state.obligations.last?.lane, "inner")
            XCTAssertEqual(state.habitsCount, 3)
            XCTAssertEqual(state.scheduledTasksCount, 2)
            XCTAssertEqual(state.episodesCount, 5)
            // Old care records are closed; what Ouro cares about is its page, which this Ouro doesn't send.
            XCTAssertEqual(state.continuityTotalCount, 12)
            XCTAssertEqual(state.caresPage, OuroCaresPage())
            XCTAssertTrue(state.habits.isEmpty)
            // Ouro doesn't report its model, and this state has no bundle to read it from.
            XCTAssertNil(state.effectiveLanes)
            XCTAssertEqual(state.laneSource, .unknown)
            XCTAssertTrue(state.doctorFindings.isEmpty)
        }
        let requests = await transport.recordedRequests()
        XCTAssertFalse(requests.contains { $0.url?.path == "/v1/actions/doctor" }, "no findings and no iMessage sense, so no doctor run")
        XCTAssertFalse(requests.contains { $0.url?.path == "/v1/bundle" })
    }

    func testCaresPageShowsWhatOuroWroteOrSaysWhyNot() async throws {
        func page(_ json: String) async throws -> OuroCaresPage {
            try await makeClient(routed(["/v1/obligations": #"{"outward":[],"inner":[],"total":0\#(json)}"#])).continuity().caresPage
        }
        let written = try await page(##","cares_page":{"text":"# Bikes\n\n- The blue one"}"##)
        XCTAssertEqual(written.text, "# Bikes\n\n- The blue one")
        XCTAssertNil(written.note)
        let empty = try await page(#","cares_page":{"text":""}"#)
        XCTAssertEqual(empty.note, "Ouro hasn't written anything here yet.")
        let unread = try await page(#","cares_page":{"error":"permission denied"}"#)
        XCTAssertEqual(unread.note, "Ouro couldn't read this page: permission denied")
        let older = try await page("")
        XCTAssertEqual(older.note, "This version of Ouro doesn't share this page. Update Ouro to read it here.")
    }

    func testModelAndEffortComeFromTheBundleAndSayWhenTheyChanged() async throws {
        let settings = OuroAgentSettings(
            lanes: OuroLanes(outward: OuroLaneConfig(provider: "anthropic", model: "claude-opus-4", effort: "high", complete: true)),
            changedSinceStart: true
        )
        let state = await MainActor.run { OuroCompanionState(client: try! makeClient(routed()), bundlePath: "/tmp/me.ouro", agentSettings: { settings }) }

        await state.refresh()

        await MainActor.run {
            XCTAssertEqual(state.effectiveLanes?.outward?.modelAndEffort, "claude-opus-4 · high effort")
            XCTAssertNil(state.effectiveLanes?.inner)
            XCTAssertEqual(state.laneSource, .agentFile(changedSinceStart: true))
            XCTAssertEqual(state.bundlePath, "/tmp/me.ouro")
        }
    }

    func testDecodesLiveDaemonEnvelopeShapes() async throws {
        let transport = routed([
            "/v1/conversations": #"{"conversations":[{"id":"c1","title":"c1","preview":"hi","unread":false,"messages":[]}]}"#,
            "/v1/obligations": #"{"outward":[{"id":"o1","title":"Follow up","status":"pending"}],"inner":[{"id":"o2","title":"Consolidate","status":"open"}],"total":2}"#,
            "/v1/senses": #"{"paused":false,"senses":[{"id":"teams","name":"teams","status":"configured","paused":false,"enabled":true,"connected":false,"health":null}]}"#,
            "/v1/approvals": #"{"approvals":[{"id":"cp-1","checkpoint_id":"cp-1","title":"Approve send","digest":"abc","summary":"Run send"}]}"#,
        ])
        let state = await MainActor.run { OuroCompanionState(client: try! makeClient(transport)) }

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

    func testOneFailingListDoesNotHideTheRest() async throws {
        let transport = routed { request in
            guard request.url?.path == "/v1/obligations" else { return nil }
            return OuroHTTPResponse(statusCode: 500, data: Data(#"{"ok":false,"error":{"code":"arc_store_error","message":"database is locked"}}"#.utf8))
        }
        let state = await MainActor.run { OuroCompanionState(client: try! makeClient(transport)) }

        await state.refresh()

        await MainActor.run {
            XCTAssertFalse(state.isOffline)
            XCTAssertEqual(state.status?.status, "ready")
            XCTAssertEqual(state.errorMessage, "Ouro is running, but the companion couldn't load obligations (Database is locked.).")
        }
    }

    // MARK: - Senses

    func testSenseBadgesShowEachSensesHealthAndIMessageRejectedWebhooks() async throws {
        let transport = routed([
            "/v1/status": #"{"status":"ready","diagnostics":{"error":1,"warning":1,"info":1}}"#,
            "/v1/senses": #"""
            {"paused":false,"senses":[
              {"id":"imessage","name":"imessage","status":"running","paused":false,"enabled":true,"connected":true,"health":{"status":"running","detail":null}},
              {"id":"voice","name":"voice","status":"needs_config","paused":false,"enabled":true,"connected":true,"health":{"status":"needs_config","detail":"no live media actuator: calls are refused, and speech and call control return unavailable"}},
              {"id":"mail","name":"mail","status":"error","paused":false,"enabled":true,"connected":true,"health":{"status":"error","detail":"IMAP login failed"}},
              {"id":"teams","name":"teams","status":"configured","paused":false,"enabled":true,"connected":false,"health":null},
              {"id":"cli","name":"cli","status":"connected","paused":true,"enabled":true,"connected":true,"health":null},
              {"id":"telegram","name":"telegram","status":"disabled","paused":false,"enabled":false,"connected":false,"health":null}
            ]}
            """#,
        ]) { request in
            guard request.url?.path == "/v1/actions/doctor" else { return nil }
            return OuroHTTPResponse(statusCode: 200, data: Data(#"""
            {"ok":true,"action":"doctor","data":{
              "ok":false,
              "checks":[{"check":"imessage_sense_health","ok":false}],
              "diagnostics":[
                {"severity":"info","code":"legacy_lane_alias","message":"agent.json uses humanFacing","actor":"agent-runnable","repair":"Rename it to outward"},
                {"severity":"warning","code":"imessage_webhook_rejected","message":"BlueBubbles webhooks were turned away 3 times","actor":"human-required","repair":"Check the webhook password in BlueBubbles"},
                {"severity":"error","code":"lane_missing","message":"The inner lane has no provider and model","actor":"human-choice","repair":"Run `ouro use --lane inner`"}
              ],
              "imessage_health":{"url":"http://127.0.0.1:1234","reachable":true,"ok":false,"consecutive_send_failures":2,"last_error":"timed out","rejected_webhooks":3,
                "last_webhook_rejection":{"status":401,"path":"/webhook","reason":"wrong password","at_ms":1765000000000}}
            }}
            """#.utf8))
        }
        let state = await MainActor.run { OuroCompanionState(client: try! makeClient(transport)) }

        await state.refresh()

        await MainActor.run {
            XCTAssertEqual(state.senses.map(\.condition.label), ["Running", "Needs setup", "Error", "Not connected", "Paused", "Off"])
            XCTAssertEqual(state.senses[1].conditionDetail, "no live media actuator: calls are refused, and speech and call control return unavailable")
            XCTAssertEqual(state.senses[2].conditionDetail, "IMAP login failed")
            XCTAssertEqual(state.senses[3].conditionDetail, "Turned on in agent.json, but its sense isn't connected to Ouro.")
            XCTAssertEqual(state.sensesNeedingAttention, 3)
            XCTAssertEqual(state.imessageHealth?.ok, false)
            XCTAssertEqual(state.imessageHealth?.rejectedWebhooks, 3)
            XCTAssertEqual(state.imessageHealth?.lastWebhookRejection?.reason, "wrong password")
            XCTAssertEqual(state.imessageHealth?.lastWebhookRejection?.status, 401)
            XCTAssertEqual(state.imessageHealth?.consecutiveSendFailures, 2)
            XCTAssertEqual(state.imessageHealth?.lastError, "timed out")
            // Errors first, then warnings; info stays out of the way.
            XCTAssertEqual(state.doctorFindings.map(\.code), ["lane_missing", "imessage_webhook_rejected"])
            XCTAssertEqual(state.doctorFindings.map { $0.actorLabel ?? "" }, ["Your call", "Needs you"])
        }
    }

    func testSensePauseUsesSharedActionAndUpdatesStateAfterSuccess() async throws {
        let transport = routed([
            "/v1/senses": #"{"paused":false,"senses":[{"id":"mail","name":"Mail","status":"running","paused":false,"enabled":true,"connected":true}]}"#,
            "/v1/actions/set_sense_paused": #"{"ok":true,"action":"set_sense_paused"}"#,
        ])
        let state = await MainActor.run { OuroCompanionState(client: try! makeClient(transport)) }
        await state.refresh()
        let currentSense = await MainActor.run { state.senses.first }
        let sense = try XCTUnwrap(currentSense)

        try await state.setSensePaused(sense, paused: true)

        let updated = await MainActor.run { state.senses.first }
        let requests = await transport.recordedRequests()
        let request = try XCTUnwrap(requests.last)
        XCTAssertEqual(updated?.paused, true)
        XCTAssertEqual(updated?.condition, .paused)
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

    // MARK: - Approvals

    func testApprovalDigestRejectsStaleDecisionBeforeWireCall() async throws {
        let transport = routed(["/v1/approvals": #"{"approvals":[{"id":"approval-1","checkpoint_id":"approval-1","title":"Review","digest":"new"}]}"#])
        let state = await MainActor.run { OuroCompanionState(client: try! makeClient(transport)) }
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

    func testOneTapApprovalDecidesWithTheReviewedDigestAndShowsTheResultInTheThread() async throws {
        let transport = routed([
            "/v1/conversations": #"{"conversations":[{"id":"c1","title":"Ari","messages":[]}]}"#,
            "/v1/approvals": #"{"approvals":[{"id":"cp-1","checkpoint_id":"cp-1","title":"Send the email to Sam","summary":"send_mail to sam@example.com","tool":"send_mail","session_id":"c1","digest":"d1","expires_at_ms":4102444800000,"min_approver_trust":"family","arguments":{"to":"sam@example.com"}}]}"#,
            "/v1/approvals/cp-1/decide": #"{"status":"completed","text":"Sent it to Sam."}"#,
        ])
        let state = await MainActor.run { OuroCompanionState(client: try! makeClient(transport)) }
        await state.refresh()
        let approval = try await MainActor.run { try XCTUnwrap(state.approvals.first) }
        await MainActor.run {
            XCTAssertEqual(state.approvals(for: "c1").map(\.id), ["cp-1"])
            XCTAssertEqual(approval.minApproverTrust, "family")
            XCTAssertNotNil(approval.expiresAt)
        }

        await state.decide(approval, .approve)

        let requests = await transport.recordedRequests()
        let request = try XCTUnwrap(requests.last)
        XCTAssertEqual(request.url?.path, "/v1/approvals/cp-1/decide")
        let body = try jsonBody(request)
        XCTAssertEqual(body["decision"] as? String, "approve")
        XCTAssertEqual(body["digest"] as? String, "d1")
        await MainActor.run {
            XCTAssertNil(state.errorMessage)
            XCTAssertTrue(state.approvals.isEmpty)
            XCTAssertTrue(state.decidingApprovalIDs.isEmpty)
            let thread = state.messages(for: "c1")
            XCTAssertEqual(thread.map(\.text), ["You approved `send_mail`.", "Sent it to Sam."])

            // The same decision's event lands after the HTTP reply: nothing doubles.
            _ = state.applyEvent(OuroEvent(type: "approval_decided", data: .object([
                "checkpoint_id": .string("cp-1"),
                "approved": .bool(true),
                "result": .object(["status": .string("completed"), "text": .string("Sent it to Sam.")]),
            ])))
            XCTAssertEqual(state.messages(for: "c1").count, 2)
        }
    }

    func testExpiredApprovalsDropOutAndCannotBeDecided() async throws {
        let past = Int64(Date().addingTimeInterval(-60).timeIntervalSince1970 * 1000)
        let soon = Int64(Date().addingTimeInterval(2).timeIntervalSince1970 * 1000)
        let transport = routed(["/v1/approvals": #"{"approvals":[{"id":"old","title":"Old","digest":"a","expires_at_ms":\#(past)},{"id":"soon","title":"Soon","digest":"b","expires_at_ms":\#(soon)}]}"#])
        let state = await MainActor.run { OuroCompanionState(client: try! makeClient(transport)) }
        await state.refresh()

        let ids = await MainActor.run { state.approvals.map(\.id) }
        XCTAssertEqual(ids, ["soon"])
        await MainActor.run {
            state.pruneExpiredApprovals(now: Date().addingTimeInterval(10))
            XCTAssertTrue(state.approvals.isEmpty)
            XCTAssertNil(state.selectedApprovalID)
        }
    }

    // MARK: - Conversations

    func testSendShowsYourMessageThenOuroReplyOnceEvenWhenItsEventArrivesToo() async throws {
        let transport = routed(["/v1/conversations": #"{"conversations":[{"id":"c1","title":"Ari","messages":[]}]}"#]) { request in
            guard request.url?.path == "/v1/conversations/c1/messages" else { return nil }
            let key = try inboundKey(request)
            return OuroHTTPResponse(statusCode: 200, data: Data(#"{"status":"completed","text":"Hi Ari","id":"\#(key)","session":"c1","role":"assistant"}"#.utf8))
        }
        let state = await MainActor.run { OuroCompanionState(client: try! makeClient(transport)) }
        await state.refresh()

        let result = try await state.sendMessage("Hello", to: "c1", confirmed: true)

        let requests = await transport.recordedRequests()
        let sent = try XCTUnwrap(requests.last)
        XCTAssertTrue(try inboundKey(sent).hasPrefix("companion:"))
        XCTAssertEqual(result.id, try inboundKey(sent))
        await MainActor.run {
            XCTAssertEqual(state.messages(for: "c1").map(\.role), ["user", "assistant"])
            XCTAssertEqual(state.messages(for: "c1").map(\.text), ["Hello", "Hi Ari"])
            XCTAssertFalse(state.isConversationStreaming("c1"))

            _ = state.applyEvent(OuroEvent(type: "turn_completed", data: .object([
                "id": .string(result.id ?? ""),
                "session": .string("c1"),
                "role": .string("assistant"),
                "status": .string("completed"),
                "text": .string("Hi Ari"),
            ])))
            XCTAssertEqual(state.messages(for: "c1").count, 2)
        }
    }

    func testATurnThatDoesNotFinishSaysWhyInThread() async throws {
        let transport = routed(["/v1/conversations": #"{"conversations":[{"id":"c1","title":"Ari","messages":[]}]}"#]) { request in
            guard request.url?.path == "/v1/conversations/c1/messages" else { return nil }
            return OuroHTTPResponse(statusCode: 200, data: Data(#"{"status":"loop_broken","text":"the same tool call repeated 3 times"}"#.utf8))
        }
        let state = await MainActor.run { OuroCompanionState(client: try! makeClient(transport)) }
        await state.refresh()

        try await state.sendMessage("Hello", to: "c1", confirmed: true)

        await MainActor.run {
            let thread = state.messages(for: "c1")
            XCTAssertEqual(thread.map(\.role), ["user", "system"])
            XCTAssertEqual(thread.last?.text, "Ouro stopped this turn: the same tool call repeated 3 times")
        }
    }

    func testARefusedMessageStaysInTheThreadWithOurosReason() async throws {
        let transport = routed(["/v1/conversations": #"{"conversations":[{"id":"c1","title":"Ari","messages":[]}]}"#]) { request in
            guard request.url?.path == "/v1/conversations/c1/messages" else { return nil }
            return OuroHTTPResponse(statusCode: 409, data: Data(#"{"ok":false,"error":{"code":"lane_incomplete","message":"lane `outward` has no provider and model; run `ouro use` for that lane"}}"#.utf8))
        }
        let state = await MainActor.run { OuroCompanionState(client: try! makeClient(transport)) }
        await state.refresh()

        do {
            try await state.sendMessage("Hello", to: "c1", confirmed: true)
            XCTFail("Expected Ouro's refusal.")
        } catch {}

        await MainActor.run {
            let thread = state.messages(for: "c1")
            XCTAssertEqual(thread.first?.text, "Hello")
            XCTAssertEqual(thread.last?.text, "Ouro didn't take this message: Lane `outward` has no provider and model; run `ouro use` for that lane.")
            XCTAssertFalse(state.isConversationStreaming("c1"))
        }
    }

    func testStopWaitingCancelsTheRequestAndSaysOuroMayStillReply() async throws {
        let transport = routed(["/v1/conversations": #"{"conversations":[{"id":"c1","title":"Ari","messages":[]}]}"#]) { request in
            guard request.url?.path == "/v1/conversations/c1/messages" else { return nil }
            try await Task.sleep(for: .seconds(30))
            return OuroHTTPResponse(statusCode: 200, data: Data(#"{"status":"completed","text":"late"}"#.utf8))
        }
        let state = await MainActor.run { OuroCompanionState(client: try! makeClient(transport)) }
        await state.refresh()
        await MainActor.run {
            state.selectedConversationID = "c1"
            state.send("Hello")
            XCTAssertTrue(state.canStopWaiting("c1"))
            XCTAssertTrue(state.isConversationStreaming("c1"))
        }
        try await waitUntil { await transport.recordedRequests().contains { $0.url?.path == "/v1/conversations/c1/messages" } }

        await MainActor.run { state.stopWaiting("c1") }
        try await waitUntil { await MainActor.run { !state.canStopWaiting("c1") } }

        await MainActor.run {
            let thread = state.messages(for: "c1")
            XCTAssertEqual(thread.map(\.role), ["user", "system"])
            XCTAssertEqual(thread.first?.text, "Hello")
            XCTAssertEqual(thread.last?.text, "Stopped waiting for this reply. Ouro can't cancel a turn once it starts, so if it finishes, its reply appears here.")
            XCTAssertFalse(state.isConversationStreaming("c1"))
        }
    }

    func testStartConversationOpensALocalThreadUntilOuroListsIt() async throws {
        let state = await MainActor.run { OuroCompanionState(client: try! makeClient(routed())) }
        await state.refresh()

        await MainActor.run {
            state.startConversation()
            XCTAssertEqual(state.selectedConversationID, "companion")
            XCTAssertEqual(state.conversations.first?.title, "Companion")
        }
        await state.refresh()
        let kept = await MainActor.run { state.conversations.map(\.id) }
        XCTAssertEqual(kept, ["companion"], "a refresh keeps the conversation the person just started")
    }

    func testConversationsListMostRecentFirstAndHideToolOnlyMessages() async throws {
        let transport = routed(["/v1/conversations": #"""
        {"conversations":[
          {"id":"older","title":"Older","updated_at_ms":1000,"messages":[]},
          {"id":"newer","title":"Newer","updated_at_ms":2000,"messages":[
            {"id":"m1","role":"assistant","text":""},
            {"id":"m2","role":"assistant","text":"Done."}
          ]}
        ]}
        """#])
        let state = await MainActor.run { OuroCompanionState(client: try! makeClient(transport)) }

        await state.refresh()

        await MainActor.run {
            XCTAssertEqual(state.conversations.map(\.id), ["newer", "older"])
            XCTAssertEqual(state.messages(for: "newer").map(\.id), ["m2"])
        }
    }

    func testEventsUpdateTheThreadAndMarkOtherConversationsUnread() async throws {
        let tinyPngBase64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+X2ZkAAAAASUVORK5CYII="
        let transport = routed(["/v1/conversations": """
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
        """])
        let state = await MainActor.run { OuroCompanionState(client: try! makeClient(transport)) }
        await state.refresh()

        await MainActor.run {
            let messages = state.messages(for: "c1")
            XCTAssertEqual(messages.count, 1)
            let att = messages.first?.attachments.first
            XCTAssertEqual(att?.isImage, true)
            XCTAssertEqual(att?.displayLabel, "Home view")
            XCTAssertNotNil(att?.decodedImageData())

            XCTAssertFalse(state.applyEvent(OuroEvent(type: "hello", data: .object([:]))).refreshStatus)
            XCTAssertEqual(state.eventStreamStatus, "live")

            _ = state.applyEvent(OuroEvent(type: "turn_started", data: .object(["session": .string("c1"), "lane": .string("outward")])))
            XCTAssertTrue(state.isConversationStreaming("c1"))
            XCTAssertFalse(state.canStopWaiting("c1"), "a turn another sense started can't be stopped from here")
            XCTAssertEqual(state.messages(for: "c1").last?.id, "stream-c1")
            XCTAssertEqual(state.messages(for: "c1").last?.isStreaming, true)

            // When Ouro streams text, it fills in the reply as it's written.
            _ = state.applyEvent(OuroEvent(type: "turn_delta", data: .object(["session": .string("c1"), "delta": .string("Hello ")])))
            _ = state.applyEvent(OuroEvent(type: "turn_delta", data: .object(["session": .string("c1"), "delta": .string("world!")])))
            XCTAssertEqual(state.messages(for: "c1").last?.text, "Hello world!")

            let completed = state.applyEvent(OuroEvent(type: "turn_completed", data: .object([
                "id": .string("done-1"),
                "session": .string("c1"),
                "role": .string("assistant"),
                "status": .string("completed"),
                "text": .string("Hello world!"),
            ])))
            XCTAssertTrue(completed.refreshStatus)
            XCTAssertFalse(state.isConversationStreaming("c1"))
            XCTAssertEqual(state.messages(for: "c1").map(\.id), ["m1", "done-1"])

            _ = state.applyEvent(OuroEvent(type: "turn_completed", data: .object([
                "id": .string("bg-1"),
                "session": .string("c2"),
                "role": .string("assistant"),
                "status": .string("completed"),
                "text": .string("Ping"),
            ])))
            XCTAssertEqual(state.conversations.first(where: { $0.id == "c2" })?.unread, true)
            state.selectedConversationID = "c2"
            XCTAssertEqual(state.conversations.first(where: { $0.id == "c2" })?.unread, false)

            _ = state.applyEvent(OuroEvent(type: "turn_started", data: .object(["session": .string("c2")])))
            let effect = state.applyEvent(OuroEvent(type: "approval_required", data: .object([
                "session": .string("c2"),
                "status": .string("awaiting_approval"),
                "text": .string(""),
            ])))
            XCTAssertFalse(state.isConversationStreaming("c2"))
            XCTAssertTrue(effect.refreshApprovals)
            XCTAssertEqual(state.messages(for: "c2").last?.text, "Ouro is waiting for your approval before it continues.")

            _ = state.applyEvent(OuroEvent(type: "turn_started", data: .object(["session": .string("c1")])))
            _ = state.applyEvent(OuroEvent(type: "shutdown", data: .object([:])))
            XCTAssertTrue(state.isOffline)
            XCTAssertFalse(state.isConversationStreaming("c1"))
        }
    }

    func testOnlyActionsThatChangeSomethingTriggerARefresh() async throws {
        let state = await MainActor.run { OuroCompanionState(client: try! makeClient(routed())) }
        await MainActor.run {
            // doctor and search publish action_executed too; refreshing on them would run doctor again, forever.
            for action in ["doctor", "search", "status", "get_status", "inspect_obligations"] {
                XCTAssertFalse(state.applyEvent(OuroEvent(type: "action_executed", data: .object(["action": .string(action), "state": .string("done")]))).refreshStatus, action)
            }
            XCTAssertTrue(state.applyEvent(OuroEvent(type: "action_executed", data: .object(["action": .string("set_sense_paused")]))).refreshStatus)
            XCTAssertTrue(state.applyEvent(OuroEvent(type: "pause_changed", data: .object(["paused": .bool(true)]))).refreshStatus)
        }
    }

    // MARK: - Search

    func testSearchPostsToTheSearchActionAndReportsErrors() async throws {
        let transport = routed { request in
            guard request.url?.path == "/v1/actions/search" else { return nil }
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
        }
        let state = await MainActor.run { OuroCompanionState(client: try! makeClient(transport)) }

        await state.search("launch")

        let requests = await transport.recordedRequests()
        XCTAssertEqual(requests.map { "\($0.httpMethod ?? "") \($0.url?.path ?? "")" }, ["POST /v1/actions/search"])
        XCTAssertEqual(try jsonBody(XCTUnwrap(requests.first))["query"] as? String, "launch")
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

        let errorTransport = MockTransport(#"{"ok":false,"error":{"code":"invalid_action_input","message":"query must not be empty"}}"#, statusCode: 400)
        let errorState = await MainActor.run { OuroCompanionState(client: try! makeClient(errorTransport)) }
        await errorState.search("launch")

        let errorRequests = await errorTransport.recordedRequests()
        XCTAssertEqual(errorRequests.map { $0.url?.path ?? "" }, ["/v1/actions/search"])
        await MainActor.run {
            XCTAssertEqual(errorState.searchError, "Query must not be empty.")
            XCTAssertTrue(errorState.searchMatches.isEmpty)
        }

        await state.search("   ")
        await MainActor.run {
            XCTAssertTrue(state.searchMatches.isEmpty)
            XCTAssertFalse(state.searchTruncated)
            XCTAssertNil(state.searchError)
        }
    }

    // MARK: - Import v1 history

    func testBundleMigrationRequiresPersonAndNonemptyDestination() async throws {
        let transport = MockTransport(#"{"result":{}}"#)
        let state = await MainActor.run { OuroCompanionState(client: try! makeClient(transport)) }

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

    func testBundleMigrationShowsOurosSummary() async throws {
        let transport = MockTransport(#"{"ok":true,"action":"migrate_bundle","result":"Imported 12 new record(s); 1 quarantined.","outcome":{"summary":"Imported v1 arc records."}}"#)
        let state = await MainActor.run { OuroCompanionState(client: try! makeClient(transport), bundlePath: "/Users/me/AgentBundles/me.ouro") }

        try await state.migrateBundle(destination: "/Users/me/AgentBundles/me.ouro", actor: .person)

        let requests = await transport.recordedRequests()
        XCTAssertEqual(requests.first?.url?.path, "/v1/actions/migrate_bundle")
        XCTAssertEqual(try jsonBody(XCTUnwrap(requests.first))["destination"] as? String, "/Users/me/AgentBundles/me.ouro")
        let summary = await MainActor.run { state.migrationSummary }
        XCTAssertEqual(summary, "Imported 12 new record(s); 1 quarantined.")
    }
}
