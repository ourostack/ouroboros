import OuroCompanion
import OuroHX
import SwiftUI
import UniformTypeIdentifiers

@main
struct OuroCompanionApp: App {
    var body: some Scene {
        WindowGroup("Ouro") {
            CompanionRootView()
        }
        .commands {
            OuroCompanionMenuCommands()
            AgentCommands()
        }
    }
}

/// "Choose Agent…" in the File menu, for the focused window.
private struct ChooseAgentAction {
    let run: @MainActor () -> Void
}

extension FocusedValues {
    @Entry fileprivate var ouroChooseAgent: ChooseAgentAction?
}

private struct AgentCommands: Commands {
    @FocusedValue(\.ouroChooseAgent) private var chooseAgent

    var body: some Commands {
        CommandGroup(after: .newItem) {
            Button("Choose Agent…") { chooseAgent?.run() }
                .keyboardShortcut("o", modifiers: [.command, .shift])
                .disabled(chooseAgent == nil)
        }
    }
}

/// Finds the Ouro running on this Mac and connects to it. Each agent bundle names its running Ouro, with the
/// address and access token it made for this run, in `state/daemon.json`; reading it there means the companion
/// follows Ouro across restarts and never stores a token of its own.
private struct CompanionRootView: View {
    @State private var state: OuroCompanionState?
    @State private var running: [OuroDiscoveredDaemon] = []
    @State private var idle: [URL] = []
    @State private var hasLooked = false
    @State private var choosing = false
    @State private var connectingID: String?
    @State private var failed: Set<String> = []
    @State private var connectError: String?
    @State private var pickingBundle = false
    @AppStorage("lastBundlePath") private var lastBundlePath = ""

    var body: some View {
        if let state {
            OuroCompanionView(state: state)
                .id(ObjectIdentifier(state))
                .focusedSceneValue(\.ouroChooseAgent, ChooseAgentAction { chooseAgent() })
        } else {
            connectView
                .task(id: choosing) { await watch() }
        }
    }

    // MARK: - Looking for Ouro

    private var connectView: some View {
        VStack(alignment: .leading, spacing: 18) {
            Text("Ouro")
                .font(.largeTitle.weight(.semibold))
            if let connectError {
                OuroBanner("Couldn't connect", description: connectError, tone: .destructive, onDismiss: { self.connectError = nil })
            }
            if !hasLooked {
                OuroSpinner(label: "Looking for Ouro on this Mac", size: .sm)
            } else if running.isEmpty {
                notRunning
            } else if running.count > 1 || choosing || connectingID == nil {
                chooser
            } else {
                OuroSpinner(label: "Connecting to \(running.first?.agent ?? "Ouro")", size: .sm)
            }
            Spacer(minLength: 0)
            HStack(spacing: 8) {
                OuroButton("Open a Bundle…", systemImage: "folder", tone: .secondary, variant: .outline, size: .sm) {
                    pickingBundle = true
                }
                .help("Connect to an agent whose bundle isn't in ~/AgentBundles")
                Spacer()
                if choosing {
                    Text("Choose an agent to connect to.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                } else {
                    Text("Looking again every few seconds.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
        }
        .padding(32)
        .frame(minWidth: 560, idealWidth: 620, minHeight: 380, idealHeight: 440, alignment: .topLeading)
        .ouroTheme(.pearl)
        .fileImporter(isPresented: $pickingBundle, allowedContentTypes: [.folder]) { result in
            guard case .success(let url) = result else { return }
            guard url.pathExtension == "ouro" else {
                connectError = "That folder isn't an agent bundle. Choose a folder whose name ends in .ouro."
                return
            }
            lastBundlePath = url.standardizedFileURL.path
            choosing = false
            Task { await look() }
        }
    }

    private var notRunning: some View {
        VStack(alignment: .leading, spacing: 14) {
            OuroEmptyState(
                "Ouro isn't running",
                systemImage: "moon.zzz",
                description: idle.isEmpty
                    ? "There are no agent bundles in ~/AgentBundles. Open a bundle kept somewhere else, or set up an agent with Ouro first."
                    : "Start it in Terminal, and the companion connects as soon as it's up."
            )
            ForEach(idle.prefix(4), id: \.self) { bundle in
                let command = OuroDaemonDiscovery.startCommand(for: bundle)
                HStack(spacing: 8) {
                    Text(command)
                        .font(.callout.monospaced())
                        .textSelection(.enabled)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    Spacer()
                    OuroButton("Copy", systemImage: "doc.on.doc", tone: .secondary, variant: .plain, size: .sm) {
                        NSPasteboard.general.clearContents()
                        NSPasteboard.general.setString(command, forType: .string)
                    }
                    .accessibilityLabel("Copy the command that starts \(bundle.deletingPathExtension().lastPathComponent)")
                }
            }
        }
    }

    private var chooser: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text(running.count == 1 ? "One agent is running on this Mac." : "\(running.count) agents are running on this Mac.")
                .foregroundStyle(.secondary)
            OuroItemGroup("Running agents", variant: .outline) {
                ForEach(running) { daemon in
                    OuroItem(daemon.agent, description: startedDescription(daemon), systemImage: "circle.hexagongrid") {
                        OuroButton("Connect", tone: .primary, variant: .solid, size: .sm, loading: connectingID == daemon.id) {
                            Task { await connect(daemon) }
                        }
                        .disabled(connectingID != nil)
                    }
                }
            }
        }
    }

    private func startedDescription(_ daemon: OuroDiscoveredDaemon) -> String {
        let started = Date(timeIntervalSince1970: TimeInterval(daemon.descriptor.startedAtMs) / 1000)
        return "Started \(started.formatted(.relative(presentation: .named))) · \(daemon.descriptor.addr)"
    }

    // MARK: - Connecting

    /// Looks for Ouro every few seconds until the companion is connected, so starting Ouro is all it takes.
    private func watch() async {
        while !Task.isCancelled, state == nil {
            await look()
            if state != nil { return }
            try? await Task.sleep(for: .seconds(2))
        }
    }

    private func look() async {
        let remembered = lastBundlePath.isEmpty ? nil : URL(fileURLWithPath: lastBundlePath, isDirectory: true)
        let found = await Task.detached { Self.scan(including: remembered) }.value
        running = found.running
        idle = found.idle
        hasLooked = true
        guard !choosing, connectingID == nil, state == nil else { return }
        // Connect by itself to the agent used last time, or to the only one running; a daemon that already
        // refused is skipped until it restarts.
        let candidates = running.filter { !failed.contains(Self.attemptKey($0)) }
        if let last = candidates.first(where: { $0.bundleURL.standardizedFileURL.path == lastBundlePath }) {
            await connect(last)
        } else if running.count == 1, let only = candidates.first {
            await connect(only)
        }
    }

    private func connect(_ daemon: OuroDiscoveredDaemon) async {
        guard connectingID == nil else { return }
        connectingID = daemon.id
        defer { connectingID = nil }
        do {
            let client = try daemon.makeClient()
            _ = try await client.health()
            let bundleURL = daemon.bundleURL
            state = OuroCompanionState(
                client: client,
                bundlePath: bundleURL.path,
                rediscover: {
                    await Task.detached { try? OuroDaemonDiscovery.running(in: bundleURL)?.makeClient() }.value
                },
                agentSettings: {
                    OuroDaemonDiscovery.running(in: bundleURL)?.agentSettings()
                        ?? OuroAgentSettings.load(bundleURL: bundleURL, daemonStartedAtMs: nil)
                }
            )
            lastBundlePath = bundleURL.standardizedFileURL.path
            choosing = false
            connectError = nil
        } catch {
            failed.insert(Self.attemptKey(daemon))
            connectError = "\(daemon.agent): \(error.localizedDescription)"
        }
    }

    private func chooseAgent() {
        state = nil
        connectError = nil
        choosing = true
    }

    private static func attemptKey(_ daemon: OuroDiscoveredDaemon) -> String {
        "\(daemon.bundleURL.standardizedFileURL.path)|\(daemon.descriptor.startedAtMs)"
    }

    private nonisolated static func scan(including remembered: URL?) -> (running: [OuroDiscoveredDaemon], idle: [URL]) {
        var bundles = OuroDaemonDiscovery.bundles()
        if let remembered,
           !bundles.contains(where: { $0.standardizedFileURL == remembered.standardizedFileURL }),
           FileManager.default.fileExists(atPath: remembered.path) {
            bundles.append(remembered)
        }
        var running: [OuroDiscoveredDaemon] = []
        var idle: [URL] = []
        for bundle in bundles {
            if let daemon = OuroDaemonDiscovery.running(in: bundle) {
                running.append(daemon)
            } else {
                idle.append(bundle)
            }
        }
        running.sort { $0.descriptor.startedAtMs > $1.descriptor.startedAtMs }
        return (running, idle)
    }
}
