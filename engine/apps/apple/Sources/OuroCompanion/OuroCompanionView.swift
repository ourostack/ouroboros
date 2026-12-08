import OuroHX
import SwiftUI

public struct OuroCompanionView: View {
    private enum Page: String, Hashable {
        case overview = "Overview"
        case conversations = "Conversations"
        case obligations = "Obligations"
        case senses = "Senses"
        case approvals = "Approvals"
        case bundle = "Bundle migration"
        case composed = "Composed view"
    }

    private enum SummaryTab: String, Hashable {
        case status = "Status"
        case attention = "Needs attention"
    }

    private enum PendingConfirmation: Identifiable {
        case message(String)
        case checkpoint(OuroApproval, OuroDecision)
        case bundle(String)

        var id: String {
            switch self {
            case .message: "message"
            case .checkpoint(let approval, let decision): "\(approval.id)-\(decision.rawValue)"
            case .bundle: "bundle"
            }
        }
    }

    @State private var state: OuroCompanionState
    @State private var page: Page? = .overview
    @State private var summaryTab: SummaryTab = .status
    @State private var draft = ""
    @State private var conversationFilter = ""
    @State private var migrationDestination = ""
    @State private var pendingConfirmation: PendingConfirmation?

    public init(state: OuroCompanionState) {
        _state = State(initialValue: state)
    }

    public var body: some View {
        HStack(spacing: 0) {
            OuroSidebar("Main navigation", selection: $page, sections: [
                OuroSidebarSection(items: [
                    OuroSidebarItem("Overview", id: .overview, systemImage: "waveform.path"),
                    OuroSidebarItem("Conversations", id: .conversations, systemImage: "bubble.left.and.bubble.right"),
                    OuroSidebarItem("Obligations", id: .obligations, systemImage: "list.bullet"),
                    OuroSidebarItem("Senses", id: .senses, systemImage: "antenna.radiowaves.left.and.right"),
                    OuroSidebarItem("Approvals", id: .approvals, systemImage: "checkmark.shield", badge: state.approvals.isEmpty ? nil : "\(state.approvals.count)"),
                    OuroSidebarItem("Bundle migration", id: .bundle, systemImage: "arrow.triangle.2.circlepath"),
                    OuroSidebarItem("Composed view", id: .composed, systemImage: "rectangle.3.group"),
                ]),
            ]) {
                Text("Ouro").font(.headline)
            }
            Divider()
            VStack(alignment: .leading, spacing: 12) {
                if let error = state.errorMessage {
                    OuroBanner("Couldn't complete that action", description: error, tone: .destructive)
                }
                pageContent
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
            .padding(24)
        }
        .frame(minWidth: 850, minHeight: 580)
        .ouroTheme(.pearl)
        .task { await state.refresh() }
        .sheet(item: $pendingConfirmation) { pending in
            confirmation(for: pending)
        }
    }

    @ViewBuilder
    private var pageContent: some View {
        switch page ?? .overview {
        case .overview:
            overview
        case .conversations:
            conversations
        case .obligations:
            obligations
        case .senses:
            senses
        case .approvals:
            approvals
        case .bundle:
            bundleMigration
        case .composed:
            composed
        }
    }

    private var overview: some View {
        VStack(alignment: .leading, spacing: 20) {
            heading("Ouro", subtitle: "Local companion")
            OuroTabs("Ouro status", selection: $summaryTab, tabs: [
                OuroTab("Status", value: .status),
                OuroTab("Needs attention", value: .attention),
            ]) { selection in
                switch selection {
                case .status:
                    VStack(alignment: .leading, spacing: 12) {
                        HStack {
                            Text("Daemon")
                            Spacer()
                            OuroBadge(state.health?.status ?? "Not connected", systemImage: "circle.fill")
                        }
                        Text(state.status?.message ?? "Status updates come from the local Ouro daemon.")
                        Button("Refresh status") { Task { await state.refresh() } }
                    }
                    .accessibilityElement(children: .contain)
                case .attention:
                    VStack(alignment: .leading, spacing: 12) {
                        Text("\(state.approvals.count) checkpoints need review")
                        Text("\(state.obligations.count) obligations are being tracked")
                        Button("Review checkpoints") { page = .approvals }
                    }
                }
            }
            Spacer()
        }
    }

    private var conversations: some View {
        VStack(alignment: .leading, spacing: 14) {
            heading("Conversations", subtitle: "Read and send messages")
            OuroField("Filter conversations", description: "Search the conversations shown here.") {
                TextField("Filter conversations", text: $conversationFilter)
                    .textFieldStyle(.roundedBorder)
            }
            let filtered = state.conversations.filter {
                conversationFilter.isEmpty || $0.title.localizedCaseInsensitiveContains(conversationFilter)
            }
            OuroConversationList("Conversations", items: filtered.map {
                OuroConversation($0.title, id: $0.id, preview: $0.preview, unread: $0.unread)
            }, selection: Binding(
                get: { state.selectedConversationID },
                set: { state.selectedConversationID = $0 }
            ))
            if let conversation = state.conversations.first(where: { $0.id == state.selectedConversationID }) {
                OuroMessageList("Conversation with \(conversation.title)") {
                    ForEach(conversation.messages ?? []) { message in
                        OuroMessage(role: OuroMessageRole(rawValue: message.role) ?? .assistant, name: message.role) {
                            Text(message.text)
                        }
                        .accessibilityLabel("\(message.role): \(message.text)")
                    }
                }
                OuroComposer("Message \(conversation.title)", text: $draft, placeholder: "Write a message") { text in
                    pendingConfirmation = .message(text)
                }
            } else {
                ContentUnavailableView("Choose a conversation", systemImage: "bubble.left", description: Text("Select a conversation to read or send messages."))
            }
        }
    }

    private var obligations: some View {
        VStack(alignment: .leading, spacing: 16) {
            heading("Obligations", subtitle: "Things Ouro is tracking")
            OuroTable("Tracked obligations", columns: [
                OuroTableColumn("Obligation", key: "title") { $0.title },
                OuroTableColumn("Status", key: "status") { $0.status ?? "Open" },
                OuroTableColumn("Due", key: "dueAt") { $0.dueAt?.formatted(date: .abbreviated, time: .omitted) ?? "No due date" },
            ], rows: state.obligations)
            Spacer()
        }
    }

    private var senses: some View {
        VStack(alignment: .leading, spacing: 16) {
            heading("Senses", subtitle: "Pause or resume local integrations")
            ForEach(state.senses) { sense in
                HStack {
                    VStack(alignment: .leading, spacing: 4) {
                        Text(sense.name).font(.headline)
                        Text(sense.status).foregroundStyle(.secondary)
                    }
                    Spacer()
                    OuroSwitch("Pause \(sense.name)", isOn: Binding(
                        get: { sense.paused },
                        set: { paused in
                            Task {
                                do {
                                    try await state.setSensePaused(sense, paused: paused)
                                } catch {
                                    state.reportError(error)
                                }
                            }
                        }
                    ))
                }
            }
            Spacer()
        }
    }

    private var approvals: some View {
        VStack(alignment: .leading, spacing: 16) {
            heading("Approvals", subtitle: "Review the checkpoint digest before deciding")
            if state.approvals.isEmpty {
                ContentUnavailableView("No checkpoints need review", systemImage: "checkmark.shield")
            } else {
                List(state.approvals) { approval in
                    VStack(alignment: .leading, spacing: 8) {
                        Text(approval.title).font(.headline)
                        Text(approval.summary ?? "Review the checkpoint contents before deciding.")
                        Text("Digest: \(approval.digest)").font(.caption.monospaced()).textSelection(.enabled)
                        HStack {
                            Button("Approve") { pendingConfirmation = .checkpoint(approval, .approve) }
                            Button("Deny", role: .destructive) { pendingConfirmation = .checkpoint(approval, .deny) }
                        }
                    }
                    .padding(.vertical, 8)
                    .accessibilityElement(children: .contain)
                }
                .listStyle(.plain)
            }
            Spacer()
        }
    }

    private var bundleMigration: some View {
        VStack(alignment: .leading, spacing: 16) {
            heading("Migrate bundle", subtitle: "Choose where this agent bundle will move")
            OuroField("Migration destination", description: "Bundle migration is started by you.") {
                TextField("Destination", text: $migrationDestination)
                    .textFieldStyle(.roundedBorder)
            }
            Button("Migrate bundle") {
                pendingConfirmation = .bundle(migrationDestination)
            }
            Spacer()
        }
    }

    private var composed: some View {
        VStack(alignment: .leading, spacing: 16) {
            heading("Composed view", subtitle: "A view supplied by the local Ouro daemon")
            Button("Load composed view") { Task { await state.loadComposedView("overview") } }
            if let surface = state.composedSurface {
                Text("Catalog: \(surface.catalogID)").font(.caption)
                ComposedNodeView(node: surface.tree)
            } else {
                ContentUnavailableView("No composed view loaded", systemImage: "rectangle.3.group", description: Text("Load the local daemon's overview view."))
            }
            Spacer()
        }
    }

    @ViewBuilder
    private func confirmation(for pending: PendingConfirmation) -> some View {
        switch pending {
        case .message(let text):
            OuroConfirmDialog("Send message", description: text, confirmLabel: "Send", onCancel: { pendingConfirmation = nil }) {
                Task {
                    do {
                        try await state.sendMessage(text, confirmed: true)
                        draft = ""
                        pendingConfirmation = nil
                    } catch {
                        state.reportError(error)
                        pendingConfirmation = nil
                    }
                }

                private struct ComposedNodeView: View {
                    let node: OuroComposedNode

                    var body: some View {
                        VStack(alignment: .leading, spacing: 8) {
                            Text(node.component).font(.headline)
                            if case .object(let properties) = node.props {
                                ForEach(properties.keys.sorted(), id: \.self) { key in
                                    if let value = properties[key] {
                                        Text("\(key): \(display(value))")
                                            .accessibilityLabel("\(key), \(display(value))")
                                    }
                                }
                            }
                            ForEach(node.children, id: \.id) { child in
                                ComposedNodeView(node: child).padding(.leading, 16)
                            }
                        }
                        .accessibilityElement(children: .contain)
                    }

                    private func display(_ value: JSONValue) -> String {
                        switch value {
                        case .object(let values): "{\(values.keys.sorted().joined(separator: ", "))}"
                        case .array(let values): "\(values.count) items"
                        case .string(let text): text
                        case .number(let number): "\(number)"
                        case .bool(let value): value ? "Yes" : "No"
                        case .null: "Not set"
                        }
                    }
                }
            }
            .padding(24)
        case .checkpoint(let approval, let decision):
            OuroConfirmDialog(decision == .approve ? "Approve checkpoint?" : "Deny checkpoint?", description: "Digest: \(approval.digest)", confirmLabel: decision == .approve ? "Approve" : "Deny", tone: decision == .deny ? .destructive : .primary, onCancel: { pendingConfirmation = nil }) {
                Task {
                    do {
                        try await state.decideCheckpoint(approval, decision: decision, reviewedDigest: approval.digest, confirmed: true)
                        pendingConfirmation = nil
                    } catch {
                        state.reportError(error)
                        pendingConfirmation = nil
                    }
                }
            }
            .padding(24)
        case .bundle(let destination):
            OuroConfirmDialog("Migrate bundle?", description: "Move this agent bundle to \(destination). This can only be started by you.", confirmLabel: "Migrate", tone: .destructive, onCancel: { pendingConfirmation = nil }) {
                Task {
                    do {
                        try await state.migrateBundle(destination: destination, actor: .person)
                        migrationDestination = ""
                        pendingConfirmation = nil
                    } catch {
                        state.reportError(error)
                        pendingConfirmation = nil
                    }
                }
            }
            .padding(24)
        }
    }

    private func heading(_ title: String, subtitle: String) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(title).font(.largeTitle.weight(.semibold))
            Text(subtitle).foregroundStyle(.secondary)
        }
        .accessibilityElement(children: .combine)
    }
}
