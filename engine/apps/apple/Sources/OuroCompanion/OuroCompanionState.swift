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

@MainActor
@Observable
public final class OuroCompanionState {
    private let client: OuroDaemonClient

    public private(set) var status: OuroStatus?
    public private(set) var health: OuroHealth?
    public private(set) var conversations: [OuroConversation] = []
    public private(set) var obligations: [OuroObligation] = []
    public private(set) var senses: [OuroSense] = []
    public private(set) var approvals: [OuroApproval] = []
    public private(set) var composedSurface: OuroComposedSurface?
    public private(set) var isLoading = false
    public private(set) var errorMessage: String?
    public var selectedConversationID: String?

    public init(client: OuroDaemonClient) {
        self.client = client
    }

    public func reportError(_ error: Error) {
        errorMessage = error.localizedDescription
    }

    public func refresh() async {
        isLoading = true
        errorMessage = nil
        defer { isLoading = false }
        do {
            async let nextStatus = client.status()
            async let nextHealth = client.health()
            async let nextConversations = client.conversations()
            async let nextObligations = client.obligations()
            async let nextSenses = client.senses()
            async let nextApprovals = client.approvals()
            (status, health, conversations, obligations, senses, approvals) = try await (
                nextStatus,
                nextHealth,
                nextConversations,
                nextObligations,
                nextSenses,
                nextApprovals
            )
            if selectedConversationID == nil { selectedConversationID = conversations.first?.id }
        } catch {
            errorMessage = "\(error.localizedDescription) Run `ouro status` to check the local daemon, then refresh."
        }
    }

    public func sendMessage(_ text: String, confirmed: Bool) async throws {
        try OuroActionCatalog.ensureAllowed(OuroActionCatalog.sendMessage, actor: .person, confirmed: confirmed)
        guard let selectedConversationID else {
            throw OuroDaemonError.invalidConfiguration("Choose a conversation before sending a message.")
        }
        let message = try await client.sendMessage(conversationID: selectedConversationID, text: text)
        guard let index = conversations.firstIndex(where: { $0.id == selectedConversationID }) else { return }
        conversations[index].messages = (conversations[index].messages ?? []) + [message]
        conversations[index].preview = message.text
        errorMessage = nil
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
}
