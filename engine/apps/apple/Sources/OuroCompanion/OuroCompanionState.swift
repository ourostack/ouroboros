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

public enum OuroActionCatalog {
    public static let sendMessage = OuroActionDefinition(id: "send_message", consent: .consequential, confirmation: "Send this message to the conversation?")
    public static let setSensePaused = OuroActionDefinition(id: "set_sense_paused", consent: .write)
    public static let decideCheckpoint = OuroActionDefinition(id: "decide_checkpoint", consent: .consequential, confirmation: "Apply this decision to the checkpoint with the reviewed digest?")
    public static let migrateBundle = OuroActionDefinition(id: "migrate_bundle", consent: .personOnly, personOnlyHow: "Open the Ouro companion and choose Migrate bundle.")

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

@MainActor
@Observable
public final class OuroCompanionState {
    private let client: OuroDaemonClient

    public private(set) var status: OuroStatus?
    public private(set) var health: OuroHealth?
    public private(set) var bundle: OuroBundleInfo?
    public private(set) var bundleUnavailable = false
    public private(set) var lastRefreshedAt: Date?
    public private(set) var eventStreamStatus: String = "disconnected"
    public private(set) var conversations: [OuroConversation] = []
    public private(set) var obligations: [OuroObligation] = []
    public private(set) var habits: [OuroContinuityItem] = []
    public private(set) var scheduledTasks: [OuroContinuityItem] = []
    public private(set) var episodes: [OuroContinuityItem] = []
    public private(set) var cares: [OuroContinuityItem] = []
    public private(set) var senses: [OuroSense] = []
    public private(set) var approvals: [OuroApproval] = []
    public private(set) var composedSurface: OuroComposedSurface?
    public private(set) var isLoading = false
    public private(set) var errorMessage: String?

    public private(set) var searchQuery: String = ""
    public private(set) var searchMatches: [OuroSearchMatch] = []
    public private(set) var searchTruncated = false
    public private(set) var isSearching = false
    public private(set) var searchError: String?

    private var activeStreams: [String: OuroMessage] = [:]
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

    public var engineVersion: String? { status?.engine?.version }
    public var effectiveLanes: OuroLanes? { status?.lanes ?? bundle?.lanes }
    public var skills: [OuroSkillInfo] { bundle?.skills ?? [] }
    public var plugins: [OuroPluginInfo] { bundle?.plugins ?? [] }
    public var skillsCount: Int { status?.skillsCount ?? skills.count }
    public var mcpServers: OuroMcpServersStatus? { status?.mcpServers }

    public var obligationsCount: Int {
        let recorded = (status?.state?.recordCount("obligations") ?? 0) + (status?.state?.recordCount("obligations/inner") ?? 0)
        return max(obligations.count, recorded)
    }

    public var habitsCount: Int {
        max(habits.count, status?.state?.recordCount("habits") ?? 0)
    }

    public var scheduledTasksCount: Int {
        max(scheduledTasks.count, status?.state?.recordCount("scheduled_tasks") ?? 0)
    }

    public var episodesCount: Int {
        max(episodes.count, status?.state?.recordCount("episodes") ?? 0)
    }

    public var caresCount: Int {
        max(cares.count, status?.state?.recordCount("cares") ?? 0)
    }

    public var continuityTotalCount: Int {
        obligationsCount + habitsCount + scheduledTasksCount + episodesCount + caresCount
    }

    public var selectedApproval: OuroApproval? {
        if let selectedApprovalID, let match = approvals.first(where: { $0.id == selectedApprovalID }) {
            return match
        }
        return approvals.first
    }

    public init(client: OuroDaemonClient) {
        self.client = client
    }

    public func reportError(_ error: Error) {
        errorMessage = error.localizedDescription
    }

    public func isConversationStreaming(_ conversationID: String?) -> Bool {
        guard let conversationID else { return false }
        return activeStreams[conversationID] != nil
    }

    public func messages(for conversationID: String?) -> [OuroMessage] {
        guard let conversationID else { return [] }
        let base = conversations.first(where: { $0.id == conversationID })?.messages ?? []
        if let stream = activeStreams[conversationID] {
            return base + [stream]
        }
        return base
    }

    public func refresh() async {
        isLoading = true
        errorMessage = nil
        defer { isLoading = false }
        do {
            async let nextStatus = client.status()
            async let nextHealth = client.health()
            async let nextBundle = tryLoadBundle()
            async let nextConversations = client.conversations()
            async let nextContinuity = client.continuity()
            async let nextSenses = client.senses()
            async let nextApprovals = client.approvals()

            let (loadedStatus, loadedHealth, loadedBundle, loadedConversations, loadedContinuity, loadedSenses, loadedApprovals) = try await (
                nextStatus,
                nextHealth,
                nextBundle,
                nextConversations,
                nextContinuity,
                nextSenses,
                nextApprovals
            )

            status = loadedStatus
            health = loadedHealth
            bundle = loadedBundle.bundle
            bundleUnavailable = loadedBundle.unavailable
            conversations = loadedConversations.map { conv in
                guard localUnreadConversationIDs.contains(conv.id), conv.id != selectedConversationID else { return conv }
                var copy = conv
                copy.unread = true
                return copy
            }
            obligations = loadedContinuity.obligations
            habits = loadedContinuity.habits.isEmpty ? (loadedBundle.bundle?.habits ?? []) : loadedContinuity.habits
            scheduledTasks = loadedContinuity.scheduledTasks.isEmpty ? (loadedBundle.bundle?.scheduledTasks ?? []) : loadedContinuity.scheduledTasks
            episodes = loadedContinuity.episodes
            cares = loadedContinuity.cares
            senses = loadedSenses
            approvals = loadedApprovals
            lastRefreshedAt = Date()

            if selectedConversationID == nil || !conversations.contains(where: { $0.id == selectedConversationID }) {
                selectedConversationID = conversations.first?.id
            }
            if selectedApprovalID == nil || !approvals.contains(where: { $0.id == selectedApprovalID }) {
                selectedApprovalID = approvals.first?.id
            }
        } catch {
            errorMessage = "\(error.localizedDescription) Run `ouro status` to check the local daemon, then refresh."
        }
    }

    public func refreshApprovals() async {
        do {
            approvals = try await client.approvals()
            if selectedApprovalID == nil || !approvals.contains(where: { $0.id == selectedApprovalID }) {
                selectedApprovalID = approvals.first?.id
            }
        } catch {
            reportError(error)
        }
    }

    public func sendMessage(_ text: String, confirmed: Bool) async throws {
        try OuroActionCatalog.ensureAllowed(OuroActionCatalog.sendMessage, actor: .person, confirmed: confirmed)
        guard let selectedConversationID else {
            throw OuroDaemonError.invalidConfiguration("Choose a conversation before sending a message.")
        }
        do {
            let message = try await client.sendMessage(conversationID: selectedConversationID, text: text)
            activeStreams.removeValue(forKey: selectedConversationID)
            upsertConversationMessage(conversationID: selectedConversationID, message: message)
            errorMessage = nil
        } catch {
            activeStreams.removeValue(forKey: selectedConversationID)
            throw error
        }
    }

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
            return OuroEventEffect()

        case "turn_started":
            if let session, !session.isEmpty {
                if activeStreams[session] == nil {
                    activeStreams[session] = OuroMessage(
                        id: "stream-\(session)",
                        role: "assistant",
                        text: "",
                        createdAt: Date(),
                        attachments: [],
                        isStreaming: true
                    )
                }
            }
            return OuroEventEffect()

        case "turn_delta", "message_delta", "text_delta", "stream_delta":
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
            if let session, !session.isEmpty {
                activeStreams.removeValue(forKey: session)
                let completed = OuroDaemonClient.parseMessage(
                    event.data,
                    fallbackID: "\(session)-done-\(Int(Date().timeIntervalSince1970 * 1000))"
                )
                upsertConversationMessage(conversationID: session, message: completed)
                if session != selectedConversationID {
                    localUnreadConversationIDs.insert(session)
                    conversations = conversations.map { conv in
                        guard conv.id == session else { return conv }
                        var copy = conv
                        copy.unread = true
                        return copy
                    }
                }
            }
            return OuroEventEffect(refreshStatus: true)

        case "approval_required":
            if let session, !session.isEmpty {
                activeStreams.removeValue(forKey: session)
            }
            return OuroEventEffect(refreshApprovals: true, refreshStatus: true)

        case "approval_decided":
            return OuroEventEffect(refreshApprovals: true, refreshStatus: true)

        case "pause_changed", "action_executed":
            return OuroEventEffect(refreshStatus: true)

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
                if Task.isCancelled { return }
                reconnected = true
                eventStreamStatus = "reconnecting"
                clearActiveStreams()
            } catch {
                if Task.isCancelled { return }
                reconnected = true
                eventStreamStatus = "reconnecting"
                clearActiveStreams()
            }
            try? await Task.sleep(for: .seconds(Int64(backoffSeconds)))
            backoffSeconds = min(backoffSeconds * 2, 10)
        }
    }

    public func setSensePaused(_ sense: OuroSense, paused: Bool) async throws {
        _ = try await client.invokeAction(name: OuroActionCatalog.setSensePaused.id, input: SensePauseInput(senseId: sense.id, paused: paused))
        guard let index = senses.firstIndex(where: { $0.id == sense.id }) else { return }
        senses[index].paused = paused
        errorMessage = nil
    }

    public func decideCheckpoint(_ approval: OuroApproval, decision: OuroDecision, reviewedDigest: String, confirmed: Bool) async throws {
        guard let current = approvals.first(where: { $0.id == approval.id }) else {
            throw OuroDaemonError.staleDigest
        }
        try OuroActionCatalog.ensureDigest(approval: current, reviewedDigest: reviewedDigest)
        try OuroActionCatalog.ensureAllowed(OuroActionCatalog.decideCheckpoint, actor: .person, confirmed: confirmed)
        _ = try await client.decideApproval(id: current.id, decision: decision, digest: reviewedDigest)
        approvals.removeAll { $0.id == approval.id }
        if selectedApprovalID == approval.id {
            selectedApprovalID = approvals.first?.id
        }
        errorMessage = nil
    }

    public func migrateBundle(destination: String, actor: OuroActor) async throws {
        guard !destination.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw OuroDaemonError.invalidConfiguration("Choose a destination before migrating the bundle.")
        }
        try OuroActionCatalog.ensureAllowed(OuroActionCatalog.migrateBundle, actor: actor)
        _ = try await client.invokeAction(name: OuroActionCatalog.migrateBundle.id, input: BundleMigrationInput(destination: destination))
        errorMessage = nil
    }

    public func loadComposedView(_ name: String) async {
        errorMessage = nil
        do {
            let view = try await client.composedView(name)
            let response = try JSONDecoder().decode(OuroComposedResult.self, from: JSONEncoder().encode(view))
            guard let surface = try response.ouroSurface() else {
                throw OuroDaemonError.invalidResponse("The daemon returned no structuredContent.ouro tree. Check the composed view name and retry.")
            }
            composedSurface = surface
        } catch {
            errorMessage = "\(error.localizedDescription) Check the composed view name and refresh."
        }
    }

    private func tryLoadBundle() async -> (bundle: OuroBundleInfo?, unavailable: Bool) {
        do {
            let loaded = try await client.bundle()
            return (loaded, loaded == nil)
        } catch {
            return (nil, true)
        }
    }

    private func upsertConversationMessage(conversationID: String, message: OuroMessage) {
        guard let index = conversations.firstIndex(where: { $0.id == conversationID }) else {
            conversations.append(OuroConversation(
                id: conversationID,
                title: conversationID,
                preview: message.text,
                unread: false,
                messages: [message]
            ))
            return
        }
        var current = conversations[index].messages ?? []
        if let existingIdx = current.firstIndex(where: { $0.id == message.id }) {
            current[existingIdx] = message
        } else {
            current.append(message)
        }
        conversations[index].messages = current
        if !message.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            conversations[index].preview = message.text
        }
    }
}
