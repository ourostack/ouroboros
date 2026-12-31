import Foundation
import Observation

public enum OuroConsent: Equatable, Sendable {
    case read
    case write
    case consequential
    case personOnly
}

public enum OuroActor: Equatable, Sendable {
    case person
    case agent
}

public struct OuroActionDefinition: Sendable {
    public let id: String
    public let consent: OuroConsent
    public let confirmation: String?
    public let personOnlyHow: String?

    public init(id: String, consent: OuroConsent, confirmation: String? = nil, personOnlyHow: String? = nil) {
        self.id = id
        self.consent = consent
        self.confirmation = confirmation
        self.personOnlyHow = personOnlyHow
    }
}

/// The companion's copy of the declared actions in `engine/actions/ouro-v2.actions.mts`.
public enum OuroActionCatalog {
    public static let sendMessage = OuroActionDefinition(id: "send_message", consent: .consequential, confirmation: "Send this message to the conversation?")
    public static let setSensePaused = OuroActionDefinition(id: "set_sense_paused", consent: .write)
    public static let decideCheckpoint = OuroActionDefinition(id: "decide_checkpoint", consent: .consequential, confirmation: "Apply this decision to the checkpoint with the reviewed digest?")
    public static let migrateBundle = OuroActionDefinition(id: "migrate_bundle", consent: .personOnly, personOnlyHow: "Open the Ouro companion and choose Import v1 history.")

    public static func ensureAllowed(_ action: OuroActionDefinition, actor: OuroActor, confirmed: Bool = false) throws {
        if action.consent == .personOnly, actor != .person {
            throw OuroDaemonError.invalidConfiguration("\(action.id) can only be started by the person. \(action.personOnlyHow ?? "")")
        }
        if action.consent == .consequential, (actor != .person || !confirmed) {
            throw OuroDaemonError.invalidConfiguration("\(action.id) needs the person's confirmation: \(action.confirmation ?? action.id)")
        }
    }

    public static func ensureDigest(approval: OuroApproval, reviewedDigest: String) throws {
        guard approval.digest == reviewedDigest else { throw OuroDaemonError.staleDigest }
    }
}

private struct SensePauseInput: Encodable {
    let senseId: String
    let paused: Bool
}

private struct BundleMigrationInput: Encodable {
    let destination: String
}

public struct OuroEventEffect: Equatable, Sendable {
    public let refreshApprovals: Bool
    public let refreshStatus: Bool
    public let refreshConversations: Bool

    public init(refreshApprovals: Bool = false, refreshStatus: Bool = false, refreshConversations: Bool = false) {
        self.refreshApprovals = refreshApprovals
        self.refreshStatus = refreshStatus
        self.refreshConversations = refreshConversations
    }
}

/// Where the lanes' model and effort came from.
public enum OuroLaneSource: Equatable, Sendable {
    /// Ouro reported them itself.
    case daemon
    /// Read from the bundle's agent.json; `changedSinceStart` means the running Ouro still uses earlier settings.
    case agentFile(changedSinceStart: Bool)
    /// Neither: connected by hand to an Ouro whose bundle the companion can't see.
    case unknown
}

@MainActor
@Observable
public final class OuroCompanionState {
    /// Looks for the running Ouro again after it stops answering, because each start gets a new address and token.
    public typealias Rediscover = @Sendable () async -> OuroDaemonClient?
    /// Reads the bundle's lane settings.
    public typealias AgentSettingsLoader = @Sendable () -> OuroAgentSettings?

    /// The actions Ouro runs that change nothing the companion shows; their `action_executed` events need no refresh.
    static let readOnlyActions: Set<String> = ["doctor", "search", "status", "get_status", "inspect_obligations"]
    /// The sense ids whose health `doctor` reports in `imessage_health`.
    static let imessageSenseIDs: Set<String> = ["imessage", "bluebubbles"]

    private var client: OuroDaemonClient
    private let rediscover: Rediscover?
    private let agentSettingsLoader: AgentSettingsLoader?

    public private(set) var status: OuroStatus?
    public private(set) var health: OuroHealth?
    public private(set) var agentSettings: OuroAgentSettings?
    public private(set) var lastRefreshedAt: Date?
    /// `live` while Ouro's event stream is open, `reconnecting` after it drops, `disconnected` before it opens.
    public private(set) var eventStreamStatus: String = "disconnected"
    /// True when the last refresh couldn't reach Ouro at all.
    public private(set) var isOffline = false
    public private(set) var conversations: [OuroConversation] = []
    public private(set) var obligations: [OuroObligation] = []
    public private(set) var habits: [OuroContinuityItem] = []
    public private(set) var scheduledTasks: [OuroContinuityItem] = []
    public private(set) var episodes: [OuroContinuityItem] = []
    /// `nil` until Ouro first answers.
    public private(set) var caresPage: OuroCaresPage?
    public private(set) var senses: [OuroSense] = []
    public private(set) var imessageHealth: OuroIMessageHealth?
    /// The errors and warnings from Ouro's doctor check, most severe first; loaded when Ouro reports any.
    public private(set) var doctorFindings: [OuroDiagnostic] = []
    public private(set) var approvals: [OuroApproval] = []
    public private(set) var decidingApprovalIDs: Set<String> = []
    public private(set) var composedSurface: OuroComposedSurface?
    public private(set) var isLoading = false
    public private(set) var errorMessage: String?
    public private(set) var migrationSummary: String?

    public private(set) var searchQuery: String = ""
    public private(set) var searchMatches: [OuroSearchMatch] = []
    public private(set) var searchTruncated = false
    public private(set) var isSearching = false
    public private(set) var searchError: String?

    private struct Notice {
        let message: OuroMessage
        /// How many of the conversation's own messages come before it.
        let anchor: Int
    }

    private var activeStreams: [String: OuroMessage] = [:]
    private var outgoing: [String: OuroMessage] = [:]
    private var sendTasks: [String: Task<Void, Never>] = [:]
    private var notices: [String: [Notice]] = [:]
    private var localConversations: [String: OuroConversation] = [:]
    private var localUnreadConversationIDs: Set<String> = []
    private var searchTask: Task<Void, Never>?
    private var searchSequence: Int = 0

    public var selectedConversationID: String? {
        didSet {
            if let id = selectedConversationID, localUnreadConversationIDs.remove(id) != nil {
                conversations = conversations.map { conv in
                    guard conv.id == id else { return conv }
                    var updated = conv
                    updated.unread = false
                    return updated
                }
            }
        }
    }

    public var selectedApprovalID: String?

    public var agentName: String? { status?.agent ?? health?.agent }
    public var engineVersion: String? { status?.engine?.version ?? health?.engine?.version }
    public var effectiveLanes: OuroLanes? { status?.lanes ?? agentSettings?.lanes }
    public var laneSource: OuroLaneSource {
        if status?.lanes != nil { return .daemon }
        if let agentSettings { return .agentFile(changedSinceStart: agentSettings.changedSinceStart) }
        return .unknown
    }
    public var skillsCount: Int { status?.skillsCount ?? 0 }
    public var pluginsCount: Int { status?.pluginsCount ?? 0 }
    public var mcpServers: OuroMcpServersStatus? { status?.mcpServers }
    public var isPaused: Bool { status?.paused ?? health?.paused ?? false }
    public var address: String { client.address }

    // Each count is nil when Ouro hasn't answered yet or couldn't read its records, and nothing is listed: unknown, never zero.
    public var obligationsCount: Int? { count(obligations.count, recorded: "obligations", "obligations/inner") }
    public var habitsCount: Int? { count(habits.count, recorded: "habits") }
    public var scheduledTasksCount: Int? { count(scheduledTasks.count, recorded: "scheduled_tasks") }
    public var episodesCount: Int? { count(episodes.count, recorded: "episodes") }

    public var continuityTotalCount: Int? {
        guard let obligationsCount, let habitsCount, let scheduledTasksCount, let episodesCount else { return nil }
        return obligationsCount + habitsCount + scheduledTasksCount + episodesCount
    }

    private func count(_ listed: Int, recorded kinds: String...) -> Int? {
        guard let status else { return listed > 0 ? listed : nil }
        guard let state = status.state else { return listed }
        let recorded = kinds.compactMap(state.recordCount)
        guard recorded.count == kinds.count else { return listed > 0 ? listed : nil }
        return max(listed, recorded.reduce(0, +))
    }

    /// Senses that need the person: an error or missing setup, or a sense that's on but not connected.
    public var sensesNeedingAttention: Int {
        senses.filter { sense in
            switch sense.condition {
            case .error, .needsSetup, .notConnected: true
            default: false
            }
        }.count
    }

    public var selectedApproval: OuroApproval? {
        if let selectedApprovalID, let match = approvals.first(where: { $0.id == selectedApprovalID }) {
            return match
        }
        return approvals.first
    }

    /// The agent bundle's folder, when the companion found Ouro through it.
    public let bundlePath: String?

    public init(client: OuroDaemonClient, bundlePath: String? = nil, rediscover: Rediscover? = nil, agentSettings: AgentSettingsLoader? = nil) {
        self.client = client
        self.bundlePath = bundlePath
        self.rediscover = rediscover
        self.agentSettingsLoader = agentSettings
    }

    public func reportError(_ error: Error) {
        errorMessage = error.localizedDescription
    }

    public func dismissError() {
        errorMessage = nil
    }

    public func isConversationStreaming(_ conversationID: String?) -> Bool {
        guard let conversationID else { return false }
        return activeStreams[conversationID] != nil || sendTasks[conversationID] != nil
    }

    /// Whether the companion itself is waiting on a reply in this conversation, so it can stop waiting.
    public func canStopWaiting(_ conversationID: String?) -> Bool {
        guard let conversationID else { return false }
        return sendTasks[conversationID] != nil
    }

    /// Approvals Ouro is waiting on in this conversation.
    public func approvals(for conversationID: String?) -> [OuroApproval] {
        guard let conversationID else { return [] }
        return approvals.filter { $0.sessionID == conversationID }
    }

    public func messages(for conversationID: String?) -> [OuroMessage] {
        guard let conversationID else { return [] }
        let base = conversations.first(where: { $0.id == conversationID })?.messages ?? []
        let anchored = notices[conversationID] ?? []
        var result: [OuroMessage] = []
        for (index, message) in base.enumerated() {
            result.append(contentsOf: anchored.filter { $0.anchor == index }.map(\.message))
            result.append(message)
        }
        result.append(contentsOf: anchored.filter { $0.anchor >= base.count }.map(\.message))
        if let pending = outgoing[conversationID] { result.append(pending) }
        if let stream = activeStreams[conversationID] { result.append(stream) }
        return result
    }

    // MARK: - Refresh

    public func refresh() async {
        isLoading = true
        defer { isLoading = false }
        do {
            try await load()
        } catch let error as OuroDaemonError where error.suggestsRediscovery {
            if let fresh = await rediscover?(), !fresh.isSameDaemon(as: client) {
                client = fresh
                do {
                    try await load()
                    return
                } catch {
                    markOffline(error)
                    return
                }
            }
            markOffline(error)
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    private func markOffline(_ error: Error) {
        isOffline = true
        eventStreamStatus = eventStreamStatus == "live" ? "reconnecting" : eventStreamStatus
        clearActiveStreams()
        errorMessage = error.localizedDescription
    }

    private nonisolated static func capture<T: Sendable>(_ operation: @escaping @Sendable () async throws -> T) async -> Result<T, any Error> {
        do {
            return .success(try await operation())
        } catch {
            return .failure(error)
        }
    }

    private func load() async throws {
        let client = self.client
        async let statusResult = Self.capture { try await client.status() }
        async let healthResult = Self.capture { try await client.health() }
        async let conversationsResult = Self.capture { try await client.conversations() }
        async let continuityResult = Self.capture { try await client.continuity() }
        async let sensesResult = Self.capture { try await client.senses() }
        async let approvalsResult = Self.capture { try await client.approvals() }
        let (loadedStatus, loadedHealth, loadedConversations, loadedContinuity, loadedSenses, loadedApprovals) = await (
            statusResult, healthResult, conversationsResult, continuityResult, sensesResult, approvalsResult
        )

        // Status is the one Ouro always answers; without it nothing else can be trusted.
        status = try loadedStatus.get()
        isOffline = false
        var failures: [String] = []

        switch loadedHealth {
        case .success(let value): health = value
        case .failure: break
        }
        switch loadedConversations {
        case .success(let value): applyConversations(value)
        case .failure(let error): failures.append("conversations (\(error.localizedDescription))")
        }
        switch loadedContinuity {
        case .success(let value):
            obligations = value.obligations
            habits = value.habits
            scheduledTasks = value.scheduledTasks
            episodes = value.episodes
            caresPage = value.caresPage
        case .failure(let error):
            failures.append("obligations (\(error.localizedDescription))")
        }
        switch loadedSenses {
        case .success(let value): senses = value
        case .failure(let error): failures.append("senses (\(error.localizedDescription))")
        }
        switch loadedApprovals {
        case .success(let value): applyApprovals(value)
        case .failure(let error): failures.append("approvals (\(error.localizedDescription))")
        }

        // doctor lists each problem status only counts, and reaches the iMessage sense's own /health (absent when
        // the sense doesn't answer), so run it only when one of those is there to show.
        let hasIMessage = senses.contains { Self.imessageSenseIDs.contains($0.id.lowercased()) }
        let counts = status?.diagnostics
        if hasIMessage || (counts?.error ?? 0) + (counts?.warning ?? 0) > 0 {
            let report = try? await client.doctor()
            imessageHealth = hasIMessage ? report?.imessage : nil
            doctorFindings = report?.diagnostics.filter { $0.severity == "error" || $0.severity == "warning" } ?? []
        } else {
            imessageHealth = nil
            doctorFindings = []
        }
        agentSettings = agentSettingsLoader?()
        lastRefreshedAt = Date()
        errorMessage = failures.isEmpty ? nil : "Ouro is running, but the companion couldn't load " + failures.joined(separator: "; ") + "."
    }

    private func applyConversations(_ loaded: [OuroConversation]) {
        var merged = loaded.map { conv in
            guard localUnreadConversationIDs.contains(conv.id), conv.id != selectedConversationID else { return conv }
            var copy = conv
            copy.unread = true
            return copy
        }
        // A conversation the person started here exists only on this Mac until its first message lands.
        for (id, local) in localConversations where !merged.contains(where: { $0.id == id }) {
            merged.insert(local, at: 0)
        }
        localConversations = localConversations.filter { id, _ in !loaded.contains(where: { $0.id == id }) }
        conversations = merged
        if selectedConversationID == nil || !conversations.contains(where: { $0.id == selectedConversationID }) {
            selectedConversationID = conversations.first?.id
        }
    }

    private func applyApprovals(_ loaded: [OuroApproval]) {
        let now = Date()
        approvals = loaded.filter { !$0.isExpired(at: now) }
        if selectedApprovalID == nil || !approvals.contains(where: { $0.id == selectedApprovalID }) {
            selectedApprovalID = approvals.first?.id
        }
    }

    public func refreshApprovals() async {
        do {
            applyApprovals(try await client.approvals())
        } catch {
            reportError(error)
        }
    }

    /// Drops approvals whose time ran out while the person was looking; Ouro no longer accepts a decision on them.
    public func pruneExpiredApprovals(now: Date = Date()) {
        let live = approvals.filter { !$0.isExpired(at: now) }
        guard live.count != approvals.count else { return }
        approvals = live
        if let selectedApprovalID, !approvals.contains(where: { $0.id == selectedApprovalID }) {
            self.selectedApprovalID = approvals.first?.id
        }
    }

    // MARK: - Conversations

    /// Opens a conversation with Ouro when there's none yet. Ouro's own `send_message` uses `companion` too.
    public func startConversation() {
        let id = "companion"
        if !conversations.contains(where: { $0.id == id }) {
            let local = OuroConversation(id: id, title: "Companion", messages: [])
            localConversations[id] = local
            conversations.insert(local, at: 0)
        }
        selectedConversationID = id
    }

    /// The person pressed Send on their own words in the composer. That press is their confirmation, so it goes
    /// straight to Ouro; the reply appears in the thread, and `stopWaiting` lets them stop waiting for it.
    public func send(_ text: String) {
        guard let conversationID = selectedConversationID, sendTasks[conversationID] == nil else { return }
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        sendTasks[conversationID] = Task { [weak self] in
            guard let self else { return }
            do {
                _ = try await self.sendMessage(trimmed, to: conversationID, confirmed: true)
            } catch {
                // sendMessage already put the outcome in the thread.
            }
            self.sendTasks[conversationID] = nil
        }
    }

    /// Stops the companion waiting for a reply. Ouro can't cancel a turn once it starts, so the person is told
    /// that its reply still appears here if it finishes.
    public func stopWaiting(_ conversationID: String) {
        sendTasks[conversationID]?.cancel()
    }

    @discardableResult
    public func sendMessage(_ text: String, confirmed: Bool) async throws -> OuroTurnResult {
        guard let selectedConversationID else {
            throw OuroDaemonError.invalidConfiguration("Choose a conversation before sending a message.")
        }
        return try await sendMessage(text, to: selectedConversationID, confirmed: confirmed)
    }

    @discardableResult
    public func sendMessage(_ text: String, to conversationID: String, confirmed: Bool) async throws -> OuroTurnResult {
        try OuroActionCatalog.ensureAllowed(OuroActionCatalog.sendMessage, actor: .person, confirmed: confirmed)
        let inboundKey = "companion:\(UUID().uuidString.lowercased())"
        outgoing[conversationID] = OuroMessage(id: "\(inboundKey):person", role: "user", text: text, createdAt: Date())
        if activeStreams[conversationID] == nil {
            activeStreams[conversationID] = streamingPlaceholder(conversationID)
        }
        do {
            let result = try await client.sendMessage(conversationID: conversationID, text: text, inboundKey: inboundKey)
            finishTurn(conversationID: conversationID, result: result, replyID: result.id ?? inboundKey)
            if result.checkpoint != nil {
                await refreshApprovals()
            }
            return result
        } catch is CancellationError {
            settleOutgoing(conversationID)
            addNotice("Stopped waiting for this reply. Ouro can't cancel a turn once it starts, so if it finishes, its reply appears here.", to: conversationID)
            throw CancellationError()
        } catch OuroDaemonError.timedOut(let address) {
            settleOutgoing(conversationID)
            addNotice("Ouro at \(address) didn't answer within 5 minutes. If it finishes, its reply appears here.", to: conversationID)
            throw OuroDaemonError.timedOut(address: address)
        } catch {
            settleOutgoing(conversationID)
            addNotice("Ouro didn't take this message: \(error.localizedDescription)", to: conversationID)
            throw error
        }
    }

    private func streamingPlaceholder(_ conversationID: String) -> OuroMessage {
        OuroMessage(id: "stream-\(conversationID)", role: "assistant", text: "", createdAt: Date(), attachments: [], isStreaming: true)
    }

    /// Moves the person's message into the thread and ends the "replying" state.
    private func settleOutgoing(_ conversationID: String) {
        activeStreams.removeValue(forKey: conversationID)
        if let pending = outgoing.removeValue(forKey: conversationID) {
            upsertConversationMessage(conversationID: conversationID, message: pending)
        }
    }

    /// One turn finished, from the HTTP reply or its event, whichever comes first: both carry the same id, so the
    /// reply lands once.
    private func finishTurn(conversationID: String, result: OuroTurnResult, replyID id: String) {
        settleOutgoing(conversationID)
        let alreadyShown = conversations.first(where: { $0.id == conversationID })?.messages?.contains(where: { $0.id == id }) ?? false
        let reply = OuroMessage(id: id, role: "assistant", text: result.replyText, createdAt: Date(), attachments: result.attachments)
        if reply.hasContent {
            upsertConversationMessage(conversationID: conversationID, message: reply)
        }
        if !alreadyShown, let notice = result.notice {
            addNotice(notice, to: conversationID, id: "\(id):notice")
        }
    }

    private func addNotice(_ text: String, to conversationID: String, id: String? = nil) {
        let noticeID = id ?? "notice-\(UUID().uuidString.lowercased())"
        var list = notices[conversationID] ?? []
        guard !list.contains(where: { $0.message.id == noticeID }) else { return }
        let anchor = conversations.first(where: { $0.id == conversationID })?.messages?.count ?? 0
        list.append(Notice(message: OuroMessage(id: noticeID, role: "system", text: text, createdAt: Date()), anchor: anchor))
        notices[conversationID] = list
    }

    // MARK: - Search

    public func search(_ query: String) async {
        searchTask?.cancel()
        searchTask = nil
        let trimmed = query.trimmingCharacters(in: .whitespacesAndNewlines)
        searchSequence += 1
        let currentSequence = searchSequence
        await executeSearch(trimmed, sequence: currentSequence)
    }

    public func debouncedSearch(_ query: String, delayMilliseconds: UInt64 = 250) {
        searchTask?.cancel()
        let trimmed = query.trimmingCharacters(in: .whitespacesAndNewlines)
        searchSequence += 1
        let reservedSequence = searchSequence
        searchQuery = trimmed
        searchError = nil
        if trimmed.isEmpty {
            searchMatches = []
            searchTruncated = false
            isSearching = false
            return
        }

        isSearching = true
        searchTask = Task { [weak self] in
            if delayMilliseconds > 0 {
                try? await Task.sleep(for: .milliseconds(Int64(delayMilliseconds)))
            }
            guard !Task.isCancelled, let self, reservedSequence == self.searchSequence else { return }
            await self.executeSearch(trimmed, sequence: reservedSequence)
        }
    }

    private func executeSearch(_ trimmed: String, sequence currentSequence: Int) async {
        searchQuery = trimmed
        searchError = nil

        guard !trimmed.isEmpty else {
            searchMatches = []
            searchTruncated = false
            isSearching = false
            return
        }

        isSearching = true
        do {
            let response = try await client.search(query: trimmed)
            guard currentSequence == searchSequence else { return }
            searchMatches = response.matches
            searchTruncated = response.truncated
            searchError = nil
        } catch is CancellationError {
            // Superseded by a newer query.
        } catch {
            guard currentSequence == searchSequence else { return }
            searchMatches = []
            searchTruncated = false
            searchError = error.localizedDescription
        }
        if currentSequence == searchSequence {
            isSearching = false
        }
    }

    // MARK: - Events

    @discardableResult
    public func applyEvent(_ event: OuroEvent) -> OuroEventEffect {
        let obj: [String: JSONValue]
        if case .object(let dict) = event.data {
            obj = dict
        } else {
            obj = [:]
        }
        let session = OuroDaemonClient.string(obj, "session")
            ?? OuroDaemonClient.string(obj, "conversationId")
            ?? OuroDaemonClient.string(obj, "conversation_id")

        switch event.type {
        case "hello":
            eventStreamStatus = "live"
            isOffline = false
            return OuroEventEffect()

        case "turn_started":
            if let session, !session.isEmpty, activeStreams[session] == nil {
                activeStreams[session] = streamingPlaceholder(session)
            }
            return OuroEventEffect()

        case "turn_delta", "message_delta", "text_delta", "stream_delta":
            // Ouro's Control API doesn't stream text yet; when it does, the reply fills in here as it's written.
            if let session, !session.isEmpty {
                let delta = OuroDaemonClient.string(obj, "delta") ?? OuroDaemonClient.string(obj, "text") ?? ""
                let replace = OuroDaemonClient.bool(obj, "replace") ?? false
                let current = activeStreams[session]
                let nextText = replace ? delta : (current?.text ?? "") + delta
                let newAttachments = OuroDaemonClient.parseAttachments(obj, messageID: "stream-\(session)")
                let mergedAttachments = newAttachments.isEmpty ? (current?.attachments ?? []) : newAttachments
                activeStreams[session] = OuroMessage(
                    id: "stream-\(session)",
                    role: OuroDaemonClient.string(obj, "role") ?? "assistant",
                    text: nextText,
                    createdAt: current?.createdAt ?? Date(),
                    attachments: mergedAttachments,
                    isStreaming: true
                )
            }
            return OuroEventEffect()

        case "turn_completed":
            guard let session, !session.isEmpty else { return OuroEventEffect(refreshStatus: true) }
            let result = OuroTurnResult.parse(event.data)
            finishTurn(conversationID: session, result: result, replyID: result.id ?? "\(session)-done-\(Int(Date().timeIntervalSince1970 * 1000))")
            if session != selectedConversationID {
                localUnreadConversationIDs.insert(session)
                conversations = conversations.map { conv in
                    guard conv.id == session else { return conv }
                    var copy = conv
                    copy.unread = true
                    return copy
                }
            }
            return OuroEventEffect(refreshStatus: true)

        case "approval_required":
            if let session, !session.isEmpty {
                let result = OuroTurnResult.parse(event.data)
                finishTurn(conversationID: session, result: result, replyID: result.id ?? "\(session)-approval")
            }
            return OuroEventEffect(refreshApprovals: true, refreshStatus: true)

        case "approval_decided":
            if let checkpointID = OuroDaemonClient.string(obj, "checkpoint_id") {
                let decided = approvals.first { ($0.checkpointID ?? $0.id) == checkpointID }
                approvals.removeAll { ($0.checkpointID ?? $0.id) == checkpointID }
                if let decided, let session = decided.sessionID {
                    let approved = OuroDaemonClient.bool(obj, "approved") ?? false
                    let tool = decided.tool.map { "`\($0)`" } ?? "a checkpoint"
                    addNotice(approved ? "Approved \(tool)." : "Denied \(tool).", to: session, id: "decision-\(decided.id)")
                    if let raw = obj["result"] {
                        finishTurn(conversationID: session, result: OuroTurnResult.parse(raw), replyID: "decided-\(checkpointID)")
                    }
                }
            }
            return OuroEventEffect(refreshApprovals: true, refreshStatus: true)

        case "pause_changed":
            if let senseID = OuroDaemonClient.string(obj, "senseId"), let paused = OuroDaemonClient.bool(obj, "paused"),
               let index = senses.firstIndex(where: { $0.id == senseID }) {
                senses[index].paused = paused
            }
            return OuroEventEffect(refreshStatus: true)

        case "action_executed":
            let action = OuroDaemonClient.string(obj, "action") ?? ""
            return OuroEventEffect(refreshStatus: !Self.readOnlyActions.contains(action))

        case "shutdown":
            eventStreamStatus = "reconnecting"
            isOffline = true
            clearActiveStreams()
            return OuroEventEffect()

        default:
            return OuroEventEffect()
        }
    }

    public func clearActiveStreams() {
        activeStreams.removeAll()
    }

    public func runEventLoop() async {
        var backoffSeconds: UInt64 = 1
        var reconnected = false
        while !Task.isCancelled {
            do {
                for try await event in client.events() {
                    if Task.isCancelled { return }
                    backoffSeconds = 1
                    let effect = applyEvent(event)
                    if reconnected || effect.refreshStatus {
                        reconnected = false
                        await refresh()
                    } else if effect.refreshApprovals {
                        await refreshApprovals()
                    }
                }
            } catch {
                // Handled below: the stream ended either way.
            }
            if Task.isCancelled { return }
            reconnected = true
            eventStreamStatus = "reconnecting"
            clearActiveStreams()
            // Ouro may have restarted on a new address and token; look before waiting.
            if let fresh = await rediscover?(), !fresh.isSameDaemon(as: client) {
                client = fresh
                backoffSeconds = 1
                await refresh()
                continue
            }
            try? await Task.sleep(for: .seconds(Int64(backoffSeconds)))
            backoffSeconds = min(backoffSeconds * 2, 10)
        }
    }

    // MARK: - Actions

    public func setSensePaused(_ sense: OuroSense, paused: Bool) async throws {
        _ = try await client.invokeAction(name: OuroActionCatalog.setSensePaused.id, input: SensePauseInput(senseId: sense.id, paused: paused))
        guard let index = senses.firstIndex(where: { $0.id == sense.id }) else { return }
        senses[index].paused = paused
        errorMessage = nil
    }

    /// The person pressed Approve or Deny on a checkpoint card. The card shows what Ouro asked for and the digest
    /// they reviewed, so that press is their confirmation.
    public func decide(_ approval: OuroApproval, _ decision: OuroDecision) async {
        do {
            try await decideCheckpoint(approval, decision: decision, reviewedDigest: approval.digest, confirmed: true)
        } catch {
            reportError(error)
        }
    }

    public func decideCheckpoint(_ approval: OuroApproval, decision: OuroDecision, reviewedDigest: String, confirmed: Bool) async throws {
        guard let current = approvals.first(where: { $0.id == approval.id }) else {
            throw OuroDaemonError.staleDigest
        }
        try OuroActionCatalog.ensureDigest(approval: current, reviewedDigest: reviewedDigest)
        try OuroActionCatalog.ensureAllowed(OuroActionCatalog.decideCheckpoint, actor: .person, confirmed: confirmed)
        if current.isExpired(at: Date()) {
            pruneExpiredApprovals()
            throw OuroDaemonError.invalidConfiguration("This checkpoint expired before it was decided, so Ouro won't act on it. Ask Ouro again if it's still needed.")
        }
        guard !decidingApprovalIDs.contains(current.id) else { return }
        decidingApprovalIDs.insert(current.id)
        defer { decidingApprovalIDs.remove(current.id) }
        let result = try await client.decideApproval(id: current.id, decision: decision, digest: reviewedDigest)
        approvals.removeAll { $0.id == approval.id }
        if selectedApprovalID == approval.id {
            selectedApprovalID = approvals.first?.id
        }
        if let session = current.sessionID {
            let tool = current.tool.map { "`\($0)`" } ?? "this step"
            addNotice(decision == .approve ? "You approved \(tool)." : "You denied \(tool).", to: session, id: "decision-\(current.id)")
            finishTurn(conversationID: session, result: result, replyID: "decided-\(current.checkpointID ?? current.id)")
        }
        errorMessage = nil
    }

    /// Imports this bundle's Ouro v1 history into its v2 store, in place (the daemon's `migrate_bundle`).
    public func migrateBundle(destination: String, actor: OuroActor) async throws {
        guard !destination.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw OuroDaemonError.invalidConfiguration("Choose a destination before migrating the bundle.")
        }
        try OuroActionCatalog.ensureAllowed(OuroActionCatalog.migrateBundle, actor: actor)
        let result = try await client.invokeAction(name: OuroActionCatalog.migrateBundle.id, input: BundleMigrationInput(destination: destination))
        if case .object(let obj) = result {
            var summary = OuroDaemonClient.string(obj, "result")
            if summary == nil, case .object(let outcome)? = obj["outcome"] {
                summary = OuroDaemonClient.string(outcome, "summary")
            }
            migrationSummary = summary
        } else {
            migrationSummary = nil
        }
        errorMessage = nil
    }

    public func loadComposedView(_ name: String) async {
        errorMessage = nil
        do {
            let view = try await client.composedView(name)
            let response = try JSONDecoder().decode(OuroComposedResult.self, from: JSONEncoder().encode(view))
            guard let surface = try response.ouroSurface() else {
                throw OuroDaemonError.invalidResponse("Ouro returned no view to draw for \(name). Try another view.")
            }
            composedSurface = surface
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    private func upsertConversationMessage(conversationID: String, message: OuroMessage) {
        guard let index = conversations.firstIndex(where: { $0.id == conversationID }) else {
            conversations.insert(OuroConversation(
                id: conversationID,
                title: conversationID,
                preview: message.text,
                unread: false,
                messages: [message],
                updatedAt: Date()
            ), at: 0)
            return
        }
        var current = conversations[index].messages ?? []
        if let existingIdx = current.firstIndex(where: { $0.id == message.id }) {
            current[existingIdx] = message
        } else {
            current.append(message)
        }
        conversations[index].messages = current
        conversations[index].updatedAt = Date()
        if !message.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            conversations[index].preview = message.text
        }
    }
}
