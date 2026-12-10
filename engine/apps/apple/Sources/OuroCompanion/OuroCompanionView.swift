#if canImport(AppKit)
import AppKit
#endif
import OuroHX
import SwiftUI

public struct OuroCompanionView: View {
    private enum Page: String, Hashable {
        case overview = "Overview"
        case conversations = "Conversations"
        case continuity = "Continuity"
        case search = "Search"
        case senses = "Senses"
        case approvals = "Approvals"
        case bundle = "Bundle migration"
        case composed = "Composed view"
    }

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
    @State private var conversationTab: ConversationFilterTab = .all
    @State private var continuityTab: ContinuityTab = .obligations
    @State private var composedViewName: ComposedViewName = .status
    @State private var draft = ""
    @State private var conversationFilter = ""
    @State private var searchInput = ""
    @State private var migrationDestination = ""
    @State private var pendingConfirmation: PendingConfirmation?

    public init(state: OuroCompanionState) {
        _state = State(initialValue: state)
    }

    public var body: some View {
        let unreadCount = state.conversations.filter(\.unread).count
        HStack(spacing: 0) {
            OuroSidebar("Main navigation", selection: $page, sections: [
                OuroSidebarSection("Workspace", items: [
                    OuroSidebarItem("Overview", id: .overview, systemImage: "waveform.path"),
                    OuroSidebarItem("Conversations", id: .conversations, systemImage: "bubble.left.and.bubble.right", badge: unreadCount > 0 ? "\(unreadCount)" : nil),
                    OuroSidebarItem("Continuity", id: .continuity, systemImage: "list.bullet.rectangle", badge: state.continuityTotalCount > 0 ? "\(state.continuityTotalCount)" : nil),
                    OuroSidebarItem("Search", id: .search, systemImage: "magnifyingglass"),
                    OuroSidebarItem("Senses", id: .senses, systemImage: "antenna.radiowaves.left.and.right"),
                    OuroSidebarItem("Approvals", id: .approvals, systemImage: "checkmark.shield", badge: state.approvals.isEmpty ? nil : "\(state.approvals.count)"),
                ]),
                OuroSidebarSection("Tools", items: [
                    OuroSidebarItem("Bundle migration", id: .bundle, systemImage: "arrow.triangle.2.circlepath"),
                    OuroSidebarItem("Composed view", id: .composed, systemImage: "rectangle.3.group"),
                ]),
            ]) {
                HStack(spacing: 8) {
                    Text(state.status?.agent.map { "Ouro · \($0)" } ?? "Ouro").font(.headline)
                    OuroBadge(streamBadgeLabel, tone: streamBadgeTone, variant: .soft)
                }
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
        .frame(minWidth: 920, minHeight: 620)
        .ouroTheme(.pearl)
        .task { await state.refresh() }
        .task { await state.runEventLoop() }
        .task {
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(30))
                if !Task.isCancelled && !state.isLoading && pendingConfirmation == nil {
                    await state.refresh()
                }
            }
        }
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

    private var streamBadgeLabel: String {
        switch state.eventStreamStatus {
        case "live": "Live"
        case "reconnecting": "Reconnecting"
        default: "Polling"
        }
    }

    private var streamBadgeTone: OuroTone {
        switch state.eventStreamStatus {
        case "live": .success
        case "reconnecting": .warning
        default: .secondary
        }
    }

    // MARK: - Overview (Runtime & Extensions Inspector)

    private var overview: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 18) {
                OuroPageHeader(
                    state.status?.agent.map { "Ouro · \($0)" } ?? "Ouro",
                    description: state.status?.message ?? "Local companion for your personal agent."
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
                    }
                }

                // Summary status badges
                HStack(spacing: 8) {
                    OuroBadge(
                        state.health?.status ?? "Not connected",
                        systemImage: "circle.fill",
                        tone: state.health?.status.lowercased() == "ok" ? .success : .warning,
                        variant: .soft
                    )
                    OuroBadge(
                        state.engineVersion.map { "Engine \($0)" } ?? "Engine —",
                        systemImage: "cpu",
                        tone: .primary,
                        variant: .soft
                    )
                    if let mcp = state.mcpServers {
                        OuroBadge(
                            "MCP \(mcp.connected)/\(mcp.configured) connected",
                            systemImage: "cable.connector",
                            tone: mcp.failed > 0 ? .warning : (mcp.connected > 0 ? .success : .secondary),
                            variant: .soft
                        )
                    } else {
                        OuroBadge("MCP none", systemImage: "cable.connector", tone: .secondary, variant: .soft)
                    }
                    OuroBadge(
                        "Skills \(state.skillsCount)",
                        systemImage: "sparkles",
                        tone: .secondary,
                        variant: .soft
                    )
                    if !state.approvals.isEmpty {
                        OuroButton("Review \(state.approvals.count) approval(s)", tone: .warning, variant: .soft, size: .sm) {
                            page = .approvals
                        }
                    }
                }

                // Runtime & Lanes card
                OuroCard("Runtime & lanes", description: "Daemon version, active lanes, and model configuration.") {
                    VStack(alignment: .leading, spacing: 10) {
                        factRow("Engine", state.status?.engine.map { "\($0.name) \($0.version)" } ?? "Unknown")
                        factRow("State", runtimeStateLabel)
                        factRow("Outward lane", laneSummary(state.effectiveLanes?.outward, completeFlag: state.status?.lanesComplete?.outward))
                        factRow("Inner lane", laneSummary(state.effectiveLanes?.inner, completeFlag: state.status?.lanesComplete?.inner))
                        factRow("Running jobs", "\(state.status?.runningJobs ?? 0)")
                        if state.effectiveLanes == nil && state.bundleUnavailable {
                            Text("Model and effort details become available when the daemon exposes /v1/bundle.")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                    }
                }

                // MCP Servers card
                OuroCard("MCP servers", description: "Configured external tool servers and live diagnostics.") {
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
                            OuroEmptyState("No MCP servers configured", systemImage: "cable.connector", description: "Configured MCP servers from your bundle will appear here with transport and tool counts.")
                        }
                    }
                }

                // Skills & Plugins card
                OuroCard("Skills & plugins", description: "Installed capabilities loaded from your agent bundle.") {
                    VStack(alignment: .leading, spacing: 12) {
                        if !state.skills.isEmpty {
                            OuroItemGroup("Skills (\(state.skills.count))", variant: .divided) {
                                ForEach(state.skills) { skill in
                                    OuroItem(skill.name, description: skill.description)
                                }
                            }
                        } else if state.skillsCount > 0 && state.bundleUnavailable {
                            Text("\(state.skillsCount) skill(s) installed. Connect a daemon exposing /v1/bundle to list individual skill names here.")
                                .font(.callout)
                                .foregroundStyle(.secondary)
                        } else {
                            OuroEmptyState("No skills installed", systemImage: "sparkles", description: "Add skills to your agent bundle to see them here.")
                        }

                        if !state.plugins.isEmpty {
                            OuroItemGroup("Plugins (\(state.plugins.count))", variant: .divided) {
                                ForEach(state.plugins) { plugin in
                                    OuroItem(plugin.name, description: pluginDescription(plugin))
                                }
                            }
                        }
                    }
                }
            }
            .padding(.bottom, 16)
        }
    }

    private var runtimeStateLabel: String {
        if state.status?.paused == true { return "Paused" }
        if state.status?.ready == false { return "Needs attention" }
        return (state.status?.status ?? "Unknown").capitalized
    }

    private func laneSummary(_ lane: OuroLaneConfig?, completeFlag: Bool?) -> String {
        if let lane {
            var parts: [String] = []
            if lane.provider != nil || lane.model != nil {
                parts.append("\(lane.provider ?? "?")/\(lane.model ?? "?")")
            }
            if let effort = lane.effort, !effort.isEmpty {
                parts.append("effort: \(effort)")
            }
            if lane.thinking == true {
                parts.append("thinking")
            }
            if lane.complete == false {
                parts.append("incomplete")
            }
            if !parts.isEmpty {
                return parts.joined(separator: " · ")
            }
        }
        if let completeFlag {
            return completeFlag ? "Configured" : "Incomplete"
        }
        return "Not configured"
    }

    private func pluginDescription(_ plugin: OuroPluginInfo) -> String? {
        var parts: [String] = []
        if let version = plugin.version, !version.isEmpty { parts.append("v\(version)") }
        if !plugin.skills.isEmpty { parts.append("\(plugin.skills.count) skill(s)") }
        if !plugin.mcpServers.isEmpty { parts.append("\(plugin.mcpServers.count) MCP") }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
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

    // MARK: - Conversations (Streaming + Markdown + Image Attachments)

    private var conversations: some View {
        let unreadCount = state.conversations.filter(\.unread).count
        let filtered = state.conversations.filter { conv in
            (conversationTab == .all || conv.unread) &&
            (conversationFilter.isEmpty || conv.title.localizedCaseInsensitiveContains(conversationFilter))
        }
        return VStack(alignment: .leading, spacing: 14) {
            OuroPageHeader("Conversations", description: "Read replies, view image attachments, and send messages.")
            OuroTabs("Conversation filter", selection: $conversationTab, tabs: [
                OuroTab("All (\(state.conversations.count))", value: .all),
                OuroTab("Unread (\(unreadCount))", value: .unread),
            ]) { _ in
                EmptyView()
            }
            OuroTextField(
                "Filter conversations",
                text: $conversationFilter,
                placeholder: "Filter by conversation title",
                type: .search,
                hideLabel: true,
                clearable: true
            )
            if filtered.isEmpty {
                OuroEmptyState(
                    conversationTab == .unread ? "All caught up" : "No conversations found",
                    systemImage: "bubble.left",
                    description: conversationTab == .unread ? "No unread conversations right now." : "Try clearing your filter or start a conversation."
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
                let messages = state.messages(for: conversation.id)
                OuroMessageList("Conversation with \(conversation.title)") {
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
                    }
                }
                OuroComposer(
                    "Message \(conversation.title)",
                    text: $draft,
                    placeholder: "Write a message",
                    isResponding: state.isConversationStreaming(conversation.id)
                ) { text in
                    pendingConfirmation = .message(text)
                }
            } else {
                OuroEmptyState("Choose a conversation", systemImage: "bubble.left", description: "Select a conversation to read or send messages.")
            }
        }
    }

    // MARK: - Continuity (Habits, Obligations, Scheduled Tasks, Episodes & Cares)

    private var continuity: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                OuroPageHeader("Personal continuity", description: "Obligations, habits, scheduled tasks, cares, and recent episodes.") {
                    if state.isLoading {
                        OuroSpinner(label: "Refreshing continuity", size: .sm)
                    }
                }

                HStack(spacing: 8) {
                    OuroBadge("Obligations \(state.obligationsCount)", tone: .primary, variant: .soft)
                    OuroBadge("Habits \(state.habitsCount)", tone: .secondary, variant: .soft)
                    OuroBadge("Scheduled \(state.scheduledTasksCount)", tone: .secondary, variant: .soft)
                    OuroBadge("Episodes \(state.episodesCount)", tone: .secondary, variant: .soft)
                    OuroBadge("Cares \(state.caresCount)", tone: .secondary, variant: .soft)
                }

                OuroTabs("Continuity sections", selection: $continuityTab, tabs: [
                    OuroTab("Obligations", value: .obligations),
                    OuroTab("Habits & schedule", value: .habits),
                    OuroTab("Cares & episodes", value: .cares),
                ]) { tab in
                    switch tab {
                    case .obligations:
                        if state.obligations.isEmpty {
                            OuroEmptyState("No open obligations", systemImage: "checkmark.circle", description: "Tracked outward and inner obligations will appear here.")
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
                                description: "Recurring personal routines tracked by Ouro.",
                                items: state.habits,
                                totalCount: state.habitsCount,
                                emptyTitle: "No habits configured",
                                emptyImage: "repeat",
                                unavailableSingular: "habit"
                            )
                            continuityCard(
                                title: "Scheduled tasks",
                                description: "Upcoming timed tasks and reminders.",
                                items: state.scheduledTasks,
                                totalCount: state.scheduledTasksCount,
                                emptyTitle: "No scheduled tasks",
                                emptyImage: "calendar.badge.clock",
                                unavailableSingular: "scheduled task"
                            )
                        }
                    case .cares:
                        VStack(alignment: .leading, spacing: 14) {
                            continuityCard(
                                title: "Cares",
                                description: "People, projects, and active priorities.",
                                items: state.cares,
                                totalCount: state.caresCount,
                                emptyTitle: "No cares recorded",
                                emptyImage: "heart",
                                unavailableSingular: "care"
                            )
                            continuityCard(
                                title: "Episodes",
                                description: "Recent lived moments and milestones.",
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

    private func continuityCard(
        title: String,
        description: String,
        items: [OuroContinuityItem],
        totalCount: Int,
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
            } else if totalCount > 0 {
                Text("\(totalCount) \(unavailableSingular)(s) recorded in the daemon store. Individual item details are not exposed by this daemon version yet.")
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

    // MARK: - Interactive Memory & Diary Search

    private var searchView: some View {
        VStack(alignment: .leading, spacing: 14) {
            OuroPageHeader("Memory & diary search", description: "Search diary entries, notes, obligations, and episodes.")
            OuroTextField(
                "Search memory",
                text: $searchInput,
                placeholder: "Search diary, notes, obligations, episodes…",
                description: "Results update automatically as you type.",
                type: .search,
                clearable: true,
                onSubmit: { Task { await state.search(searchInput) } }
            )
            .onChange(of: searchInput) { _, next in
                state.debouncedSearch(next)
            }

            if let searchError = state.searchError {
                OuroBanner("Search failed", description: searchError, tone: .destructive)
            } else if state.isSearching {
                HStack(spacing: 8) {
                    OuroSpinner(label: "Searching memory", size: .sm)
                    Text("Searching \"\(state.searchQuery)\"…").foregroundStyle(.secondary)
                }
            } else if state.searchQuery.isEmpty {
                OuroEmptyState(
                    "Search what Ouro remembers",
                    systemImage: "magnifyingglass",
                    description: "Type a word or phrase to search across diary entries, notes, obligations, and episodes."
                )
            } else if state.searchMatches.isEmpty {
                OuroEmptyState(
                    "No matches for \"\(state.searchQuery)\"",
                    systemImage: "magnifyingglass",
                    description: "Try a shorter phrase or different keyword."
                )
            } else {
                Text(state.searchTruncated
                     ? "Showing first \(state.searchMatches.count) match(es) (more results truncated)."
                     : "Found \(state.searchMatches.count) match(es).")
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
                OuroPageHeader("Senses", description: "Pause or resume local integrations without calling a model.")
                if state.senses.isEmpty {
                    OuroEmptyState("No senses configured", systemImage: "antenna.radiowaves.left.and.right", description: "Configured senses for this agent will appear here.")
                } else {
                    ForEach(state.senses) { sense in
                        OuroCard(sense.name, description: "Sense ID: \(sense.id)", size: .sm, content: {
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
                        }, action: {
                            OuroBadge(sense.paused ? "Paused" : sense.status, tone: sense.paused ? .warning : .success, variant: .soft)
                        })
                    }
                }
            }
        }
    }

    // MARK: - Approvals (Digest-Bound Cards + Scoped Keyboard Shortcuts)

    private var approvals: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                OuroPageHeader(
                    "Approvals",
                    description: "Select a checkpoint card and verify its digest before approving (⌘↩) or denying (⌘⌫)."
                )
                if state.approvals.isEmpty {
                    OuroEmptyState(
                        "No checkpoints need review",
                        systemImage: "checkmark.shield",
                        description: "Sensitive tool actions awaiting your confirmation will appear here with their digest."
                    )
                } else {
                    ForEach(state.approvals) { approval in
                        let isSelected = state.selectedApproval?.id == approval.id
                        let shortcutsEnabled = (page == .approvals) && isSelected && (pendingConfirmation == nil)
                        OuroCard(approval.title, size: .sm, content: {
                            VStack(alignment: .leading, spacing: 10) {
                                HStack(spacing: 8) {
                                    if isSelected {
                                        OuroBadge("Selected · ⌘↩ / ⌘⌫", tone: .primary, variant: .soft)
                                    }
                                    if let tool = approval.tool, !tool.isEmpty {
                                        OuroBadge(tool, tone: .warning, variant: .soft)
                                    }
                                    if let session = approval.sessionID, !session.isEmpty {
                                        OuroBadge("Session: \(session)", tone: .secondary, variant: .outline)
                                    }
                                }
                                Text(approval.summary ?? "Review the checkpoint contents before deciding.")
                                Text("Digest: \(approval.digest)")
                                    .font(.caption.monospaced())
                                    .foregroundStyle(.secondary)
                                    .textSelection(.enabled)
                                HStack(spacing: 8) {
                                    OuroButton("Approve", tone: .primary, variant: .solid, size: .sm) {
                                        state.selectedApprovalID = approval.id
                                        pendingConfirmation = .checkpoint(approval, .approve)
                                    }
                                    .optionalKeyboardShortcut(shortcutsEnabled ? KeyboardShortcut(.return, modifiers: .command) : nil)

                                    OuroButton("Deny", tone: .destructive, variant: .outline, size: .sm, role: .destructive) {
                                        state.selectedApprovalID = approval.id
                                        pendingConfirmation = .checkpoint(approval, .deny)
                                    }
                                    .optionalKeyboardShortcut(shortcutsEnabled ? KeyboardShortcut(.delete, modifiers: .command) : nil)

                                    OuroButton("Copy digest", systemImage: "doc.on.doc", tone: .secondary, variant: .outline, size: .sm) {
                                        copyToPasteboard(approval.digest)
                                    }
                                    if state.approvals.count > 1 && !isSelected {
                                        OuroButton("Select", tone: .secondary, variant: .plain, size: .sm) {
                                            state.selectedApprovalID = approval.id
                                        }
                                    }
                                }
                            }
                            .accessibilityElement(children: .contain)
                        })
                    }
                }
            }
        }
    }

    private func copyToPasteboard(_ value: String) {
        #if canImport(AppKit)
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(value, forType: .string)
        #endif
    }

    // MARK: - Bundle Migration

    private var bundleMigration: some View {
        VStack(alignment: .leading, spacing: 16) {
            OuroPageHeader("Migrate bundle", description: "Choose where this agent bundle will move.")
            OuroCard("Migration destination", description: "Bundle migration changes where durable state lives and is always started by you.") {
                VStack(alignment: .leading, spacing: 12) {
                    OuroTextField(
                        "Destination",
                        text: $migrationDestination,
                        placeholder: "/path/to/new/location"
                    )
                    OuroButton("Migrate bundle", tone: .destructive, variant: .solid) {
                        pendingConfirmation = .bundle(migrationDestination)
                    }
                }
            }
            Spacer()
        }
    }

    // MARK: - Composed View

    private var composed: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                OuroPageHeader("Composed view", description: "Views rendered from the local Ouro daemon's structured UI tree.")
                OuroTabs("Daemon composed view", selection: $composedViewName, tabs: ComposedViewName.allCases.map {
                    OuroTab($0.title, value: $0)
                }) { _ in
                    EmptyView()
                }
                OuroButton("Load \(composedViewName.title.lowercased()) view", tone: .primary, variant: .outline) {
                    Task { await state.loadComposedView(composedViewName.rawValue) }
                }
                if let surface = state.composedSurface {
                    OuroCard("Catalog: \(surface.catalogID)") {
                        ComposedNodeView(node: surface.tree)
                    }
                } else {
                    OuroEmptyState("No composed view loaded", systemImage: "rectangle.3.group", description: "Choose a daemon view above and load it.")
                }
            }
        }
    }

    // MARK: - Confirmation Sheet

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
                    inlineMarkdown(String(line.dropFirst(4))).font(.subheadline.weight(.semibold))
                } else if line.hasPrefix("## ") {
                    inlineMarkdown(String(line.dropFirst(3))).font(.headline)
                } else if line.hasPrefix("# ") {
                    inlineMarkdown(String(line.dropFirst(2))).font(.title3.weight(.semibold))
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
