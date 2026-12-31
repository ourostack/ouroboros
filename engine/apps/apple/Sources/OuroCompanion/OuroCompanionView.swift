#if canImport(AppKit)
import AppKit
#endif
import OuroHX
import SwiftUI

/// The companion's pages, in sidebar order; ⌘1 through ⌘6 open the first six.
public enum OuroCompanionPage: String, CaseIterable, Hashable, Sendable {
    case overview
    case conversations
    case approvals
    case senses
    case continuity
    case search
    case bundle
    case composed

    public var title: String {
        switch self {
        case .overview: "Overview"
        case .conversations: "Conversations"
        case .approvals: "Approvals"
        case .senses: "Senses"
        case .continuity: "Continuity"
        case .search: "Search"
        case .bundle: "Import v1 history"
        case .composed: "Composed view"
        }
    }

    public var systemImage: String {
        switch self {
        case .overview: "waveform.path"
        case .conversations: "bubble.left.and.bubble.right"
        case .approvals: "checkmark.shield"
        case .senses: "antenna.radiowaves.left.and.right"
        case .continuity: "list.bullet.rectangle"
        case .search: "magnifyingglass"
        case .bundle: "arrow.triangle.2.circlepath"
        case .composed: "rectangle.3.group"
        }
    }

    /// The digit that opens this page with ⌘, for the pages people use daily.
    public var shortcutDigit: Character? {
        switch self {
        case .overview: "1"
        case .conversations: "2"
        case .approvals: "3"
        case .senses: "4"
        case .continuity: "5"
        case .search: "6"
        case .bundle, .composed: nil
        }
    }
}

/// What the app's menu bar can do in the focused companion window.
public struct OuroCompanionCommands {
    public let refresh: @MainActor () -> Void
    public let show: @MainActor (OuroCompanionPage) -> Void
}

extension FocusedValues {
    @Entry public var ouroCompanionCommands: OuroCompanionCommands?
}

/// The View menu's Refresh (⌘R), Find (⌘F) and page items (⌘1 to ⌘6), for the focused companion window.
public struct OuroCompanionMenuCommands: Commands {
    @FocusedValue(\.ouroCompanionCommands) private var commands

    public init() {}

    public var body: some Commands {
        CommandGroup(after: .sidebar) {
            Button("Refresh") { commands?.refresh() }
                .keyboardShortcut("r", modifiers: .command)
                .disabled(commands == nil)
            Button("Search Ouro's Memory") { commands?.show(.search) }
                .keyboardShortcut("f", modifiers: .command)
                .disabled(commands == nil)
            Divider()
            ForEach(OuroCompanionPage.allCases.filter { $0.shortcutDigit != nil }, id: \.self) { page in
                Button(page.title) { commands?.show(page) }
                    .keyboardShortcut(KeyEquivalent(page.shortcutDigit ?? "0"), modifiers: .command)
                    .disabled(commands == nil)
            }
            Divider()
        }
    }
}

public struct OuroCompanionView: View {
    private enum ConversationFilterTab: String, Hashable {
        case all = "All"
        case unread = "Unread"
    }

    private enum ContinuityTab: String, Hashable {
        case obligations = "Obligations"
        case habits = "Habits & schedule"
        case cares = "Cares & episodes"
    }

    private enum ComposedViewName: String, Hashable, CaseIterable {
        case status
        case conversations
        case obligations
        case senses
        case approvals
        case doctor

        var title: String {
            rawValue.capitalized
        }
    }

    @State private var state: OuroCompanionState
    @State private var page: OuroCompanionPage? = .overview
    @State private var conversationTab: ConversationFilterTab = .all
    @State private var continuityTab: ContinuityTab = .obligations
    @State private var composedViewName: ComposedViewName = .status
    @State private var draft = ""
    @State private var conversationFilter = ""
    @State private var searchInput = ""
    @State private var confirmingMigration = false
    @State private var isMigrating = false

    public init(state: OuroCompanionState) {
        _state = State(initialValue: state)
    }

    public var body: some View {
        let unreadCount = state.conversations.filter(\.unread).count
        HStack(spacing: 0) {
            OuroSidebar("Main navigation", selection: $page, sections: [
                OuroSidebarSection("Workspace", items: [
                    sidebarItem(.overview),
                    sidebarItem(.conversations, badge: unreadCount > 0 ? "\(unreadCount)" : nil),
                    sidebarItem(.approvals, badge: state.approvals.isEmpty ? nil : "\(state.approvals.count)"),
                    sidebarItem(.senses, badge: state.sensesNeedingAttention > 0 ? "\(state.sensesNeedingAttention)" : nil),
                    sidebarItem(.continuity, badge: state.continuityTotalCount.flatMap { $0 > 0 ? "\($0)" : nil }),
                    sidebarItem(.search),
                ]),
                OuroSidebarSection("Tools", items: [
                    sidebarItem(.bundle),
                    sidebarItem(.composed),
                ]),
            ]) {
                HStack(spacing: 8) {
                    Text(state.agentName.map { "Ouro · \($0)" } ?? "Ouro").font(.headline)
                    OuroBadge(connectionLabel, tone: connectionTone, variant: .soft)
                        .accessibilityLabel("Connection: \(connectionLabel)")
                }
            }
            Divider()
            VStack(alignment: .leading, spacing: 12) {
                if state.isOffline {
                    OuroBanner(
                        "Ouro isn't answering",
                        description: state.errorMessage ?? "The companion lost its connection to Ouro at \(state.address).",
                        tone: .destructive
                    ) {
                        OuroButton("Try again", systemImage: "arrow.clockwise", tone: .secondary, variant: .outline, size: .sm, loading: state.isLoading) {
                            Task { await state.refresh() }
                        }
                    }
                } else if let error = state.errorMessage {
                    OuroBanner("That didn't work", description: error, tone: .warning, onDismiss: { state.dismissError() })
                }
                pageContent
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
            .padding(24)
        }
        .frame(minWidth: 920, minHeight: 620)
        .ouroTheme(.pearl)
        .focusedSceneValue(\.ouroCompanionCommands, OuroCompanionCommands(
            refresh: { Task { await state.refresh() } },
            show: { page = $0 }
        ))
        .task { await state.refresh() }
        .task { await state.runEventLoop() }
        .task {
            // The event stream carries changes as they happen; this catches what it doesn't, such as replies
            // to other senses and approvals that expire.
            var tick = 0
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(5))
                if Task.isCancelled { return }
                state.pruneExpiredApprovals()
                tick += 1
                if tick % 6 == 0, !state.isLoading {
                    await state.refresh()
                }
            }
        }
        .sheet(isPresented: $confirmingMigration) {
            migrationConfirmation
        }
    }

    private func sidebarItem(_ item: OuroCompanionPage, badge: String? = nil) -> OuroSidebarItem<OuroCompanionPage> {
        OuroSidebarItem(item.title, id: item, systemImage: item.systemImage, badge: badge)
    }

    @ViewBuilder
    private var pageContent: some View {
        switch page ?? .overview {
        case .overview:
            overview
        case .conversations:
            conversations
        case .continuity:
            continuity
        case .search:
            searchView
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

    private var connectionLabel: String {
        if state.isOffline { return "Offline" }
        switch state.eventStreamStatus {
        case "live": return "Live"
        case "reconnecting": return "Reconnecting"
        default: return state.lastRefreshedAt == nil ? "Connecting" : "Not live"
        }
    }

    private var connectionTone: OuroTone {
        if state.isOffline { return .destructive }
        switch state.eventStreamStatus {
        case "live": return .success
        case "reconnecting": return .warning
        default: return .secondary
        }
    }

    // MARK: - Overview

    private var overview: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 18) {
                OuroPageHeader(
                    state.agentName.map { "Ouro · \($0)" } ?? "Ouro",
                    description: state.status?.message ?? (state.lastRefreshedAt == nil ? "Connecting to Ouro…" : "Your local Ouro.")
                ) {
                    HStack(spacing: 8) {
                        if let updated = state.lastRefreshedAt {
                            Text("Updated \(updated.formatted(date: .omitted, time: .shortened))")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        OuroButton("Refresh", systemImage: "arrow.clockwise", tone: .secondary, variant: .outline, size: .sm, loading: state.isLoading) {
                            Task { await state.refresh() }
                        }
                        .help("Refresh (⌘R)")
                    }
                }

                if state.status == nil {
                    if state.isLoading || state.lastRefreshedAt == nil {
                        OuroSpinner(label: "Loading Ouro's status", size: .sm)
                    }
                } else {
                    HStack(spacing: 8) {
                        OuroBadge(runtimeStateLabel, systemImage: "circle.fill", tone: runtimeStateTone, variant: .soft)
                        if let outward = state.effectiveLanes?.outward, let summary = outward.modelAndEffort {
                            OuroBadge(summary, systemImage: "cpu", tone: .primary, variant: .soft)
                                .accessibilityLabel("Replies use \(summary)")
                        }
                        if !state.approvals.isEmpty {
                            OuroButton("Review \(state.approvals.count) approval\(state.approvals.count == 1 ? "" : "s")", tone: .warning, variant: .soft, size: .sm) {
                                page = .approvals
                            }
                        }
                        if state.sensesNeedingAttention > 0 {
                            OuroButton("\(state.sensesNeedingAttention) sense\(state.sensesNeedingAttention == 1 ? "" : "s") need\(state.sensesNeedingAttention == 1 ? "s" : "") attention", tone: .warning, variant: .soft, size: .sm) {
                                page = .senses
                            }
                        }
                    }

                    findingsCard
                    modelCard
                    runtimeCard
                    mcpCard
                }
            }
            .padding(.bottom, 16)
        }
    }

    private var modelCard: some View {
        OuroCard("Model & effort", description: "Ouro answers people on its outward lane and thinks on its inner lane.") {
            VStack(alignment: .leading, spacing: 10) {
                factRow("Outward", laneSummary(state.effectiveLanes?.outward, complete: state.status?.lanesComplete?.outward))
                factRow("Inner", laneSummary(state.effectiveLanes?.inner, complete: state.status?.lanesComplete?.inner))
                switch state.laneSource {
                case .daemon:
                    EmptyView()
                case .agentFile(let changedSinceStart):
                    if changedSinceStart {
                        OuroBanner(
                            "agent.json changed after Ouro started",
                            description: "Ouro still runs with the settings it read at startup. Restart it with `ouro-v2 up` to use these.",
                            tone: .warning
                        )
                    } else {
                        Text("From this agent's agent.json, which Ouro read when it started.")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                case .unknown:
                    Text("Ouro doesn't report its model over its API. Connect through its bundle in ~/AgentBundles to see it here.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
        }
    }

    /// "3 skills, 1 plugin", from the counts Ouro reports; empty when it reports neither.
    private var extensions: [String] {
        [
            state.status?.skillsCount.map { "\($0) skill\($0 == 1 ? "" : "s")" },
            state.status?.pluginsCount.map { "\($0) plugin\($0 == 1 ? "" : "s")" },
        ].compactMap { $0 }
    }

    private var runtimeCard: some View {
        OuroCard("Runtime", description: "What's running and what's loaded.") {
            VStack(alignment: .leading, spacing: 10) {
                factRow("Engine", state.status?.engine.map { "\($0.name) \($0.version)" } ?? "Unknown")
                if let uptime = state.health?.uptimeMs {
                    factRow("Running for", Duration.milliseconds(uptime).formatted(.units(allowed: [.days, .hours, .minutes], width: .wide, maximumUnitCount: 2)))
                }
                factRow("Address", state.address)
                // Only what Ouro reports: a fact it leaves out is left out here, never shown as zero.
                if let jobs = state.status?.runningJobs {
                    factRow("Background jobs", "\(jobs) running")
                }
                if !extensions.isEmpty {
                    factRow("Extensions", extensions.joined(separator: ", "))
                }
                if let bundle = state.bundlePath {
                    factRow("Bundle", bundle)
                }
            }
        }
    }

    @ViewBuilder
    private var findingsCard: some View {
        let counts = state.status?.diagnostics ?? OuroDiagnosticCounts()
        if counts.error + counts.warning > 0 || !state.doctorFindings.isEmpty {
            OuroCard(diagnosticsTitle(counts, findings: state.doctorFindings), description: "From Ouro's doctor check of this agent's bundle.") {
                if state.doctorFindings.isEmpty {
                    Text("Run \(doctorCommand) to see each one and how to fix it.")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                } else {
                    OuroItemGroup("Doctor findings", variant: .divided) {
                        ForEach(state.doctorFindings) { finding in
                            OuroItem(finding.message, description: finding.repair) {
                                HStack(spacing: 6) {
                                    if let actor = finding.actorLabel {
                                        OuroBadge(actor, tone: .secondary, variant: .outline)
                                    }
                                    OuroBadge(finding.severity == "error" ? "Problem" : "Warning", tone: finding.severity == "error" ? .destructive : .warning, variant: .soft)
                                }
                            }
                            .accessibilityElement(children: .combine)
                        }
                    }
                }
            }
        }
    }

    private var doctorCommand: String {
        state.bundlePath.map { "`ouro-v2 doctor --bundle \(OuroDaemonDiscovery.shellArgument(for: $0))`" } ?? "`ouro-v2 doctor` in this agent's bundle"
    }

    private var mcpCard: some View {
        OuroCard("MCP servers", description: "Tool servers this agent's bundle configures.") {
            VStack(alignment: .leading, spacing: 12) {
                if let mcp = state.mcpServers, !mcp.servers.isEmpty {
                    OuroTable("MCP servers", columns: [
                        OuroTableColumn("Server", key: "name") { $0.name },
                        OuroTableColumn("Transport", key: "transport") { $0.transport },
                        OuroTableColumn("Status", key: "status") { server in
                            if server.connected { return "Connected" }
                            if let err = server.error, !err.isEmpty { return "Failed (\(err))" }
                            return server.status.capitalized
                        },
                        OuroTableColumn("Tools", key: "tools", align: .end) { "\($0.toolsCount)" },
                    ], rows: mcp.servers, dense: true)
                    if !mcp.diagnostics.isEmpty {
                        OuroBanner("MCP diagnostics", description: mcp.diagnostics.joined(separator: "\n"), tone: .warning)
                    }
                } else if let mcp = state.mcpServers, !mcp.diagnostics.isEmpty {
                    OuroBanner("MCP diagnostics", description: mcp.diagnostics.joined(separator: "\n"), tone: .warning)
                } else {
                    OuroEmptyState("No MCP servers", systemImage: "cable.connector", description: "This agent's bundle doesn't configure any tool servers.")
                }
            }
        }
    }

    private func diagnosticsTitle(_ counts: OuroDiagnosticCounts, findings: [OuroDiagnostic]) -> String {
        // The doctor's list is the fuller one: it also covers the senses it probes.
        let errors = findings.isEmpty ? counts.error : findings.filter { $0.severity == "error" }.count
        let warnings = findings.isEmpty ? counts.warning : findings.filter { $0.severity == "warning" }.count
        var parts: [String] = []
        if errors > 0 { parts.append("\(errors) problem\(errors == 1 ? "" : "s")") }
        if warnings > 0 { parts.append("\(warnings) warning\(warnings == 1 ? "" : "s")") }
        return "Ouro found " + parts.joined(separator: " and ")
    }

    private var runtimeStateLabel: String {
        if state.isPaused { return "Paused" }
        switch state.status?.status {
        case "ready"?: return "Running"
        case "needs_attention"?: return "Needs attention"
        case let other?: return other.replacingOccurrences(of: "_", with: " ").capitalized
        case nil: return "Unknown"
        }
    }

    private var runtimeStateTone: OuroTone {
        if state.isPaused { return .warning }
        switch state.status?.status {
        case "ready"?: return .success
        case "needs_attention"?: return .destructive
        default: return .secondary
        }
    }

    private func laneSummary(_ lane: OuroLaneConfig?, complete: Bool?) -> String {
        if let lane, let summary = lane.modelAndEffort {
            let provider = lane.provider.map { " (\($0))" } ?? ""
            return summary + provider
        }
        if let complete {
            return complete ? "Set up" : "Not set up: choose a provider and model with `ouro use`"
        }
        return "Unknown"
    }

    private func factRow(_ term: String, _ detail: String) -> some View {
        HStack(alignment: .firstTextBaseline) {
            Text(term)
                .foregroundStyle(.secondary)
                .frame(width: 130, alignment: .leading)
            Text(detail)
                .textSelection(.enabled)
            Spacer()
        }
        .accessibilityElement(children: .combine)
    }

    // MARK: - Conversations

    private var conversations: some View {
        let unreadCount = state.conversations.filter(\.unread).count
        let filtered = state.conversations.filter { conv in
            (conversationTab == .all || conv.unread) &&
            (conversationFilter.isEmpty || conv.title.localizedCaseInsensitiveContains(conversationFilter))
        }
        return VStack(alignment: .leading, spacing: 14) {
            OuroPageHeader("Conversations", description: conversationsDescription)
            if state.conversations.isEmpty {
                if state.lastRefreshedAt == nil {
                    OuroSpinner(label: "Loading conversations", size: .sm)
                } else {
                    OuroEmptyState(
                        "No conversations yet",
                        systemImage: "bubble.left.and.bubble.right",
                        description: "Conversations Ouro has had appear here. Start one to talk to Ouro from this Mac."
                    ) {
                        OuroButton("Start a conversation", systemImage: "square.and.pencil", tone: .primary, variant: .solid, size: .sm) {
                            state.startConversation()
                        }
                    }
                }
            } else {
                OuroTabs("Conversation filter", selection: $conversationTab, tabs: [
                    OuroTab("All (\(state.conversations.count))", value: .all),
                    OuroTab("Unread (\(unreadCount))", value: .unread),
                ]) { _ in
                    EmptyView()
                }
                OuroTextField(
                    "Filter conversations",
                    text: $conversationFilter,
                    placeholder: "Filter by conversation",
                    type: .search,
                    hideLabel: true,
                    clearable: true
                )
                if filtered.isEmpty {
                    OuroEmptyState(
                        conversationTab == .unread ? "All caught up" : "No matching conversations",
                        systemImage: "bubble.left",
                        description: conversationTab == .unread ? "Nothing unread right now." : "Clear the filter to see every conversation."
                    )
                } else {
                    OuroConversationList("Conversations", items: filtered.map {
                        OuroHX.OuroConversation<String>($0.title, id: $0.id, preview: $0.preview, unread: $0.unread)
                    }, selection: Binding(
                        get: { state.selectedConversationID },
                        set: { state.selectedConversationID = $0 }
                    ))
                }
                if let conversation = state.conversations.first(where: { $0.id == state.selectedConversationID }) {
                    thread(conversation)
                } else {
                    OuroEmptyState("Choose a conversation", systemImage: "bubble.left", description: "Select a conversation to read it or reply.")
                }
            }
        }
    }

    private var conversationsDescription: String {
        if let summary = state.effectiveLanes?.outward?.modelAndEffort {
            return "Ouro replies with \(summary)."
        }
        return "Read Ouro's conversations and reply."
    }

    @ViewBuilder
    private func thread(_ conversation: OuroConversation) -> some View {
        let messages = state.messages(for: conversation.id)
        let pending = state.approvals(for: conversation.id)
        OuroMessageList("Conversation with \(conversation.title)") {
            if messages.isEmpty {
                Text("No messages yet. Write to Ouro below.")
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, alignment: .center)
                    .padding(.vertical, 24)
            }
            ForEach(Array(messages.enumerated()), id: \.element.id) { index, message in
                let role = messageRole(message.role)
                let name: String? = role == .user ? "You" : role == .assistant ? "Ouro" : nil
                let continued = index > 0 && messages[index - 1].role.lowercased() == message.role.lowercased()
                let timeLabel = message.createdAt?.formatted(date: .omitted, time: .shortened)
                OuroHX.OuroMessage(
                    role: role,
                    name: name,
                    time: timeLabel,
                    streaming: message.isStreaming,
                    continued: continued
                ) {
                    VStack(alignment: .leading, spacing: 8) {
                        if !message.text.isEmpty {
                            MarkdownMessageView(text: message.text)
                        }
                        if !message.attachments.isEmpty {
                            AttachmentStripView(attachments: message.attachments)
                        }
                    }
                }
                .accessibilityLabel(message.isStreaming && message.text.isEmpty ? "Ouro is replying" : "\(name ?? "Note"): \(message.text)")
            }
            ForEach(pending) { approval in
                approvalCard(approval, inConversation: true)
            }
        }
        OuroComposer(
            "Message \(conversation.title)",
            text: $draft,
            placeholder: "Message Ouro",
            sendDisabledReason: state.isOffline ? "Ouro isn't answering right now." : nil,
            isResponding: state.isConversationStreaming(conversation.id),
            onStop: state.canStopWaiting(conversation.id) ? { state.stopWaiting(conversation.id) } : nil
        ) { text in
            state.send(text)
            draft = ""
        }
    }

    // MARK: - Continuity

    private var continuity: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                OuroPageHeader("Continuity", description: "What Ouro is keeping track of: obligations, habits, scheduled tasks, cares and recent episodes.") {
                    if state.isLoading {
                        OuroSpinner(label: "Refreshing continuity", size: .sm)
                    }
                }

                HStack(spacing: 8) {
                    OuroBadge("Obligations \(countOrUnknown(state.obligationsCount))", tone: .primary, variant: .soft)
                    OuroBadge("Habits \(countOrUnknown(state.habitsCount))", tone: .secondary, variant: .soft)
                    OuroBadge("Scheduled \(countOrUnknown(state.scheduledTasksCount))", tone: .secondary, variant: .soft)
                    OuroBadge("Episodes \(countOrUnknown(state.episodesCount))", tone: .secondary, variant: .soft)
                }

                OuroTabs("Continuity sections", selection: $continuityTab, tabs: [
                    OuroTab("Obligations", value: .obligations),
                    OuroTab("Habits & schedule", value: .habits),
                    OuroTab("Cares & episodes", value: .cares),
                ]) { tab in
                    switch tab {
                    case .obligations:
                        if state.obligationsCount == nil {
                            unreadNote("obligation")
                        } else if state.obligations.isEmpty {
                            OuroEmptyState("No older promises", systemImage: "checkmark.circle", description: "Promises kept by older versions of Ouro appear here. What people ask for now is on Ouro's desk cards.")
                        } else {
                            OuroTable("Tracked obligations", columns: [
                                OuroTableColumn("Obligation", key: "title") { $0.title },
                                OuroTableColumn("Lane", key: "lane") { ($0.lane ?? "outward").capitalized },
                                OuroTableColumn("Status", key: "status") { ($0.status ?? "open").capitalized },
                                OuroTableColumn("Due", key: "dueAt") { $0.dueAt?.formatted(date: .abbreviated, time: .omitted) ?? "No due date" },
                            ], rows: state.obligations)
                        }
                    case .habits:
                        VStack(alignment: .leading, spacing: 14) {
                            continuityCard(
                                title: "Habits",
                                description: "Routines Ouro keeps.",
                                items: state.habits,
                                totalCount: state.habitsCount,
                                emptyTitle: "No habits",
                                emptyImage: "repeat",
                                unavailableSingular: "habit"
                            )
                            continuityCard(
                                title: "Scheduled tasks",
                                description: "Timed tasks and reminders.",
                                items: state.scheduledTasks,
                                totalCount: state.scheduledTasksCount,
                                emptyTitle: "No scheduled tasks",
                                emptyImage: "calendar.badge.clock",
                                unavailableSingular: "scheduled task"
                            )
                        }
                    case .cares:
                        VStack(alignment: .leading, spacing: 14) {
                            OuroCard("What Ouro cares about", description: "Ouro's own page. Only Ouro writes it.") {
                                if let note = state.caresPage == nil ? (state.isLoading ? "Loading this page." : "This page didn't load. Refresh to try again.") : state.caresPage?.note {
                                    Text(note)
                                        .font(.callout)
                                        .foregroundStyle(.secondary)
                                } else {
                                    MarkdownMessageView(text: state.caresPage?.text ?? "")
                                        .frame(maxWidth: .infinity, alignment: .leading)
                                }
                            }
                            continuityCard(
                                title: "Episodes",
                                description: "Recent moments Ouro remembers.",
                                items: state.episodes,
                                totalCount: state.episodesCount,
                                emptyTitle: "No episodes recorded",
                                emptyImage: "clock.arrow.circlepath",
                                unavailableSingular: "episode"
                            )
                        }
                    }
                }
            }
            .padding(.bottom, 16)
        }
    }

    private func countOrUnknown(_ count: Int?) -> String { count.map(String.init) ?? "unknown" }

    private func unreadNote(_ singular: String) -> some View {
        Text(state.status == nil ? "Ouro hasn't sent its \(singular)s yet." : "Ouro couldn't read its \(singular)s. Refresh to try again.")
            .font(.callout)
            .foregroundStyle(.secondary)
    }

    private func continuityCard(
        title: String,
        description: String,
        items: [OuroContinuityItem],
        totalCount: Int?,
        emptyTitle: String,
        emptyImage: String,
        unavailableSingular: String
    ) -> some View {
        OuroCard(title, description: description) {
            if !items.isEmpty {
                OuroItemGroup(title, variant: .divided) {
                    ForEach(items) { item in
                        OuroItem(item.title, description: continuityItemDescription(item))
                    }
                }
            } else if totalCount == nil {
                unreadNote(unavailableSingular)
            } else if let totalCount, totalCount > 0 {
                Text("Ouro has \(totalCount) \(unavailableSingular)\(totalCount == 1 ? "" : "s") recorded. This version of Ouro doesn't list them over its API yet.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            } else {
                OuroEmptyState(emptyTitle, systemImage: emptyImage)
            }
        }
    }

    private func continuityItemDescription(_ item: OuroContinuityItem) -> String? {
        var parts: [String] = []
        if let schedule = item.schedule, !schedule.isEmpty { parts.append(schedule) }
        if let status = item.status, !status.isEmpty { parts.append(status.capitalized) }
        if let lastRun = item.lastRun, !lastRun.isEmpty { parts.append("Last: \(lastRun)") }
        if let due = item.dueAt { parts.append("Due \(due.formatted(date: .abbreviated, time: .omitted))") }
        if let summary = item.summary, !summary.isEmpty { parts.append(summary) }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }

    // MARK: - Search

    private var searchView: some View {
        VStack(alignment: .leading, spacing: 14) {
            OuroPageHeader("Search", description: "Search Ouro's diary, notes, obligations and episodes.")
            OuroTextField(
                "Search Ouro's memory",
                text: $searchInput,
                placeholder: "Search the diary, notes, obligations, episodes…",
                description: "Results update as you type.",
                type: .search,
                clearable: true,
                onSubmit: { Task { await state.search(searchInput) } }
            )
            .onChange(of: searchInput) { _, next in
                state.debouncedSearch(next)
            }

            if let searchError = state.searchError {
                OuroBanner("Search didn't work", description: searchError, tone: .destructive)
            } else if state.isSearching {
                HStack(spacing: 8) {
                    OuroSpinner(label: "Searching", size: .sm)
                    Text("Searching for \u{201C}\(state.searchQuery)\u{201D}…").foregroundStyle(.secondary)
                }
            } else if state.searchQuery.isEmpty {
                OuroEmptyState(
                    "Search what Ouro remembers",
                    systemImage: "magnifyingglass",
                    description: "Type a word or phrase to search the diary, notes, obligations and episodes."
                )
            } else if state.searchMatches.isEmpty {
                OuroEmptyState(
                    "No matches for \u{201C}\(state.searchQuery)\u{201D}",
                    systemImage: "magnifyingglass",
                    description: "Try a shorter phrase or a different word."
                )
            } else {
                Text(state.searchTruncated
                     ? "Showing the first \(state.searchMatches.count) matches; there are more."
                     : "\(state.searchMatches.count) match\(state.searchMatches.count == 1 ? "" : "es").")
                    .font(.caption)
                    .foregroundStyle(.secondary)

                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 10) {
                        ForEach(state.searchMatches) { match in
                            OuroCard(variant: .outline, size: .sm) {
                                VStack(alignment: .leading, spacing: 6) {
                                    HStack(spacing: 8) {
                                        OuroBadge(match.category, tone: searchCategoryTone(match.category), variant: .soft)
                                        Text(match.line.map { "\(match.source):\($0)" } ?? match.source)
                                            .font(.caption.monospaced())
                                            .foregroundStyle(.secondary)
                                        Spacer()
                                    }
                                    Text(match.snippet)
                                        .font(.body)
                                        .textSelection(.enabled)
                                }
                            }
                            .accessibilityElement(children: .combine)
                        }
                    }
                }
            }
            Spacer()
        }
    }

    private func searchCategoryTone(_ category: String) -> OuroTone {
        switch category {
        case "diary", "cares": .primary
        case "obligations": .warning
        case "episodes": .success
        default: .secondary
        }
    }

    // MARK: - Senses

    private var senses: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                OuroPageHeader("Senses", description: "How Ouro hears and speaks: each sense's health, and a switch to pause it.")
                if state.senses.isEmpty {
                    if state.lastRefreshedAt == nil {
                        OuroSpinner(label: "Loading senses", size: .sm)
                    } else {
                        OuroEmptyState("No senses set up", systemImage: "antenna.radiowaves.left.and.right", description: "Senses turned on in this agent's agent.json appear here.")
                    }
                } else {
                    ForEach(state.senses) { sense in
                        senseCard(sense)
                    }
                }
            }
        }
    }

    private func senseCard(_ sense: OuroSense) -> some View {
        let condition = sense.condition
        let imessage = OuroCompanionState.imessageSenseIDs.contains(sense.id.lowercased()) ? state.imessageHealth : nil
        return OuroCard(sense.name, description: sense.name == sense.id ? nil : sense.id, size: .sm, content: {
            VStack(alignment: .leading, spacing: 10) {
                if let detail = sense.conditionDetail {
                    Text(detail)
                        .font(.callout)
                        .foregroundStyle(condition == .error ? AnyShapeStyle(.red) : AnyShapeStyle(.secondary))
                        .textSelection(.enabled)
                }
                if let imessage {
                    imessageDetails(imessage)
                }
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
                ), description: sense.paused ? "Ouro isn't using this sense until you resume it." : nil)
            }
        }, action: {
            HStack(spacing: 6) {
                if let imessage, imessage.rejectedWebhooks > 0 {
                    OuroBadge("\(imessage.rejectedWebhooks) webhook\(imessage.rejectedWebhooks == 1 ? "" : "s") rejected", systemImage: "exclamationmark.triangle", tone: .warning, variant: .soft)
                }
                OuroBadge(condition.label, tone: senseTone(condition, imessage: imessage), variant: .soft)
            }
            .accessibilityElement(children: .combine)
            .accessibilityLabel("\(sense.name): \(condition.label)")
        })
    }

    @ViewBuilder
    private func imessageDetails(_ health: OuroIMessageHealth) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            if health.consecutiveSendFailures > 0 {
                Text("\(health.consecutiveSendFailures == 1 ? "The last send" : "The last \(health.consecutiveSendFailures) sends") failed\(health.lastError.map { ": \($0)" } ?? ".")")
                    .font(.callout)
            }
            if health.rejectedWebhooks > 0 {
                if let last = health.lastWebhookRejection {
                    Text("Turned away \(health.rejectedWebhooks) incoming webhook\(health.rejectedWebhooks == 1 ? "" : "s"). Last: HTTP \(last.status) on \(last.path), \(last.reason)\(last.at.map { " (\($0.formatted(.relative(presentation: .named))))" } ?? "").")
                        .font(.callout)
                } else {
                    Text("Turned away \(health.rejectedWebhooks) incoming webhook\(health.rejectedWebhooks == 1 ? "" : "s").")
                        .font(.callout)
                }
                Text("Messages from those webhooks didn't reach Ouro. Check the BlueBubbles webhook URL and password.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
        .textSelection(.enabled)
    }

    private func senseTone(_ condition: OuroSenseCondition, imessage: OuroIMessageHealth?) -> OuroTone {
        if let imessage, !imessage.ok, case .healthy = condition { return .warning }
        switch condition {
        case .error: return .destructive
        case .paused, .needsSetup, .notConnected: return .warning
        case .healthy: return .success
        case .off, .unknown: return .secondary
        }
    }

    // MARK: - Approvals

    private var approvals: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                OuroPageHeader(
                    "Approvals",
                    description: "Ouro asks before steps that need your go-ahead, such as tools that change things. Approve or Deny decides at once; ⌘↩ and ⌘⌫ decide the selected card."
                )
                if state.approvals.isEmpty {
                    OuroEmptyState(
                        "Nothing waiting for you",
                        systemImage: "checkmark.shield",
                        description: "When Ouro needs your go-ahead, the request appears here with exactly what it wants to do."
                    )
                } else {
                    ForEach(state.approvals) { approval in
                        approvalCard(approval, inConversation: false)
                    }
                }
            }
        }
    }

    /// One checkpoint, showing what Ouro asked to do and the digest it's bound to. Approve and Deny decide it in one
    /// press: this card is the review, so there's no second dialog.
    private func approvalCard(_ approval: OuroApproval, inConversation: Bool) -> some View {
        let isSelected = !inConversation && state.selectedApproval?.id == approval.id
        let shortcutsEnabled = page == .approvals && isSelected
        let deciding = state.decidingApprovalIDs.contains(approval.id)
        return OuroCard(approval.title, size: .sm, content: {
            VStack(alignment: .leading, spacing: 10) {
                HStack(spacing: 8) {
                    if let tool = approval.tool, !tool.isEmpty {
                        OuroBadge(tool, systemImage: "wrench.and.screwdriver", tone: .warning, variant: .soft)
                    }
                    if !inConversation, let session = approval.sessionID, !session.isEmpty {
                        OuroBadge("In \(session)", tone: .secondary, variant: .outline)
                    }
                    if let expiresAt = approval.expiresAt {
                        Text("Expires \(expiresAt, style: .relative)")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
                Text(approval.summary ?? "Ouro wants to run \(approval.tool ?? "a step") and is waiting for you.")
                    .textSelection(.enabled)
                Text("Digest \(approval.digest)")
                    .font(.caption.monospaced())
                    .foregroundStyle(.secondary)
                    .textSelection(.enabled)
                    .accessibilityLabel("Digest \(approval.digest)")
                HStack(spacing: 8) {
                    OuroButton("Approve", systemImage: "checkmark", tone: .primary, variant: .solid, size: .sm, loading: deciding) {
                        state.selectedApprovalID = approval.id
                        Task { await state.decide(approval, .approve) }
                    }
                    .disabled(deciding)
                    .optionalKeyboardShortcut(shortcutsEnabled ? KeyboardShortcut(.return, modifiers: .command) : nil)
                    .help(shortcutsEnabled ? "Approve (⌘↩)" : "Approve")

                    OuroButton("Deny", systemImage: "xmark", tone: .destructive, variant: .outline, size: .sm, role: .destructive) {
                        state.selectedApprovalID = approval.id
                        Task { await state.decide(approval, .deny) }
                    }
                    .disabled(deciding)
                    .optionalKeyboardShortcut(shortcutsEnabled ? KeyboardShortcut(.delete, modifiers: .command) : nil)
                    .help(shortcutsEnabled ? "Deny (⌘⌫)" : "Deny")

                    OuroButton("Copy digest", systemImage: "doc.on.doc", tone: .secondary, variant: .plain, size: .sm) {
                        copyToPasteboard(approval.digest)
                    }
                    if !inConversation && state.approvals.count > 1 && !isSelected {
                        OuroButton("Select", tone: .secondary, variant: .plain, size: .sm) {
                            state.selectedApprovalID = approval.id
                        }
                    }
                }
            }
            .accessibilityElement(children: .contain)
            .accessibilityLabel("Approval: \(approval.title)")
        }, action: {
            if isSelected && state.approvals.count > 1 {
                OuroBadge("Selected", tone: .primary, variant: .soft)
            }
        })
    }

    private func copyToPasteboard(_ value: String) {
        #if canImport(AppKit)
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(value, forType: .string)
        #endif
    }

    // MARK: - Import v1 history (migrate_bundle)

    private var bundleMigration: some View {
        VStack(alignment: .leading, spacing: 16) {
            OuroPageHeader("Import v1 history", description: "Bring this agent's Ouro v1 records into Ouro v2, in place.")
            OuroCard(
                "Import from Ouro v1",
                description: "Ouro copies the obligations, habits, cares, episodes and other records it kept as v1 into this bundle's v2 store, then saves fresh snapshots. Records already imported are skipped, and any it can't read are set aside, not deleted."
            ) {
                VStack(alignment: .leading, spacing: 12) {
                    if let bundlePath = state.bundlePath {
                        factRow("Bundle", bundlePath)
                    }
                    OuroButton("Import v1 history…", systemImage: "square.and.arrow.down", tone: .primary, variant: .solid, loading: isMigrating) {
                        confirmingMigration = true
                    }
                    .disabled(isMigrating)
                    if let summary = state.migrationSummary {
                        OuroBanner("Import finished", description: summary, tone: .success)
                    }
                }
            }
            Spacer()
        }
    }

    private var migrationConfirmation: some View {
        OuroConfirmDialog(
            "Import v1 history?",
            description: "Ouro imports this agent's v1 records into its v2 store. Only you can start this.",
            confirmLabel: "Import",
            tone: .primary,
            onCancel: { confirmingMigration = false }
        ) {
            confirmingMigration = false
            isMigrating = true
            Task {
                do {
                    try await state.migrateBundle(destination: state.bundlePath ?? state.agentName ?? "this bundle", actor: .person)
                } catch {
                    state.reportError(error)
                }
                isMigrating = false
            }
        }
        .padding(24)
    }

    // MARK: - Composed View

    private var composed: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                OuroPageHeader("Composed view", description: "Views Ouro composes itself, drawn from its structured UI tree.")
                OuroTabs("Ouro's composed view", selection: $composedViewName, tabs: ComposedViewName.allCases.map {
                    OuroTab($0.title, value: $0)
                }) { _ in
                    EmptyView()
                }
                OuroButton("Load the \(composedViewName.title.lowercased()) view", tone: .primary, variant: .outline) {
                    Task { await state.loadComposedView(composedViewName.rawValue) }
                }
                if let surface = state.composedSurface {
                    OuroCard("Catalog: \(surface.catalogID)") {
                        ComposedNodeView(node: surface.tree)
                    }
                } else {
                    OuroEmptyState("No view loaded", systemImage: "rectangle.3.group", description: "Choose one of Ouro's views above and load it.")
                }
            }
        }
    }

    private func messageRole(_ role: String) -> OuroHX.OuroMessageRole {
        switch role.lowercased() {
        case "person", "user": .user
        case "system": .system
        default: .assistant
        }
    }
}

private extension View {
    @ViewBuilder
    func optionalKeyboardShortcut(_ shortcut: KeyboardShortcut?) -> some View {
        if let shortcut {
            self.keyboardShortcut(shortcut)
        } else {
            self
        }
    }
}

private struct MarkdownMessageView: View {
    let text: String

    var body: some View {
        let lines = text.replacingOccurrences(of: "\r\n", with: "\n").split(separator: "\n", omittingEmptySubsequences: false)
        VStack(alignment: .leading, spacing: 4) {
            ForEach(Array(lines.enumerated()), id: \.offset) { _, rawLine in
                let line = String(rawLine)
                if line.hasPrefix("### ") {
                    inlineMarkdown(String(line.dropFirst(4))).font(.subheadline.weight(.semibold)).accessibilityAddTraits(.isHeader)
                } else if line.hasPrefix("## ") {
                    inlineMarkdown(String(line.dropFirst(3))).font(.headline).accessibilityAddTraits(.isHeader)
                } else if line.hasPrefix("# ") {
                    inlineMarkdown(String(line.dropFirst(2))).font(.title3.weight(.semibold)).accessibilityAddTraits(.isHeader)
                } else if line.hasPrefix("- ") || line.hasPrefix("* ") {
                    HStack(alignment: .firstTextBaseline, spacing: 6) {
                        Text("•")
                        inlineMarkdown(String(line.dropFirst(2)))
                    }
                } else if line.isEmpty {
                    Spacer().frame(height: 4)
                } else {
                    inlineMarkdown(line)
                }
            }
        }
        .textSelection(.enabled)
    }

    private func inlineMarkdown(_ value: String) -> Text {
        if let attributed = try? AttributedString(
            markdown: value,
            options: AttributedString.MarkdownParsingOptions(interpretedSyntax: .inlineOnlyPreservingWhitespace)
        ) {
            return Text(attributed)
        }
        return Text(value)
    }
}

private struct AttachmentStripView: View {
    let attachments: [OuroMediaAttachment]

    var body: some View {
        HStack(alignment: .top, spacing: 10) {
            ForEach(attachments) { attachment in
                OuroCard(variant: .outline, size: .sm) {
                    VStack(alignment: .leading, spacing: 6) {
                        #if canImport(AppKit)
                        if attachment.isImage,
                           let data = attachment.decodedImageData(),
                           let nsImage = NSImage(data: data) {
                            Image(nsImage: nsImage)
                                .resizable()
                                .aspectRatio(contentMode: .fill)
                                .frame(width: 160, height: 104)
                                .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
                                .accessibilityLabel(attachment.displayLabel)
                        }
                        #endif
                        HStack(spacing: 6) {
                            OuroBadge(
                                attachment.isImage ? "Image" : "Attachment",
                                systemImage: attachment.isImage ? "photo" : "paperclip",
                                tone: .primary,
                                variant: .soft
                            )
                            OuroBadge(attachment.mimeType, tone: .secondary, variant: .outline)
                        }
                        Text(attachment.displayLabel)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .lineLimit(2)
                    }
                }
            }
        }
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
