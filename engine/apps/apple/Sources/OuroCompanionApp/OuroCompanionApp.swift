import OuroCompanion
import OuroHX
import SwiftUI

@main
struct OuroCompanionApp: App {
    var body: some Scene {
        WindowGroup {
            CompanionRootView()
        }
    }
}

private struct CompanionRootView: View {
    @State private var token: String
    @State private var state: OuroCompanionState?
    @State private var error: String?
    @State private var isConnecting = false

    init() {
        do {
            _token = State(initialValue: try OuroCredentialStore.load() ?? "")
            _state = State(initialValue: nil)
            _error = State(initialValue: nil)
            _isConnecting = State(initialValue: false)
        } catch {
            _token = State(initialValue: "")
            _state = State(initialValue: nil)
            _error = State(initialValue: error.localizedDescription)
            _isConnecting = State(initialValue: false)
        }
    }

    var body: some View {
        Group {
            if let state {
                OuroCompanionView(state: state)
            } else {
                VStack(alignment: .leading, spacing: 16) {
                    Text("Connect to Ouro").font(.largeTitle.weight(.semibold))
                    Text("Enter the bearer token for your local Ouro daemon. It is stored in this Mac's Keychain.")
                        .foregroundStyle(.secondary)
                    OuroField("Daemon bearer token", required: true) {
                        SecureField("Bearer token", text: $token)
                            .textFieldStyle(.roundedBorder)
                    }
                    if let error {
                        OuroBanner("Couldn't connect", description: error, tone: .destructive)
                    }
                    Button(isConnecting ? "Connecting..." : "Connect") { Task { await connect() } }
                        .keyboardShortcut(.defaultAction)
                        .disabled(isConnecting || token.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }
                .task {
                    if !token.isEmpty { await connect() }
                }
                .padding(32)
                .frame(width: 520, height: 300)
                .ouroTheme(.pearl)
            }
        }
    }

    private func connect() async {
        guard !isConnecting else { return }
        isConnecting = true
        defer { isConnecting = false }
        do {
            let client = try OuroDaemonClient(
                baseURL: URL(string: "http://127.0.0.1:4318")!,
                bearerToken: token
            )
            _ = try await client.health()
            try OuroCredentialStore.save(token)
            state = OuroCompanionState(client: client)
            error = nil
        } catch {
            self.error = error.localizedDescription
        }
    }
}
