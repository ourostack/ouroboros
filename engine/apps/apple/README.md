# Ouro Companion for macOS

The SwiftUI companion talks only to the local `ouro-daemon` Control API at `127.0.0.1`. It uses bearer authentication, keeps the token in macOS Keychain, and does not read the daemon's files or database.

The UI uses Ouro HX navigation, page header, card, conversation, message, composer, confirmation, badge, banner, tabs, table, item group, spinner, empty state, switch, and text field components. VoiceOver names, keyboard navigation, native light/dark appearance, and confirmed consequential actions come from the controls and the companion view.

Requires macOS 15 or later and Swift 6.1 or later. From this directory:

```sh
swift test
swift run OuroCompanionApp
```

On first launch, paste the bearer token provided by the local daemon setup; Connect verifies `/v1/health` before storing it in Keychain. The app reads `/v1/health`, `/v1/status`, `/v1/bundle` (optional), `/v1/conversations`, `/v1/obligations`, `/v1/search` (with fallback to `/v1/actions/search`), `/v1/senses`, `/v1/approvals`, and `/v1/composed-ui/:view`, listens on `/v1/events` for live streaming and state updates, and writes through the documented message, decision, and named-action routes. Checkpoint decisions are rejected locally if the digest changed since review. Bundle migration is offered only as a person-started, confirmed action.

The matching loopback Control API route handlers and `WS /v1/events` stream live in [`engine/crates/ouro-daemon/src/control_api.rs`](../../crates/ouro-daemon/src/control_api.rs) (started with `ouro-v2 up`). The Swift package tests run offline against a synthetic HTTP transport for deterministic CI execution.
