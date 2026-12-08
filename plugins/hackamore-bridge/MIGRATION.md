# Enabling the Optional Hackamore Computer-Use Bridge (Agent Plugins 1.0)

`ourostack/hackamore` provides deterministic macOS accessibility-tree (and pixel/KVM fallback) GUI automation speaking the Ouro Reins protocol. In Ouroboros v2, core `engine/` has zero compile-time dependency on `hackamore` — it is wired purely as an optional Agent Plugins 1.0 package for macOS hosts that explicitly opt in.

## Upstream Pin

- **Repository:** `https://github.com/ourostack/hackamore`
- **Pinned release:** `v0.1.435`
- **Pinned commit SHA:** `0913335df87920bf8a6e1945135a81a97398c42a`
- **Contract identifier:** `computer-use/1`

## Platform Scope

- **macOS 14+:** Optional opt-in (`darwin` only). Requires the signed Ouro Reins Agent (`hackamore agent install`) and a one-time human Accessibility grant in System Settings (`hackamore_grant_accessibility` is `person-only`).
- **Linux, Windows, Unraid/NAS containers:** Leave disabled. Absence is a normal healthy state in `ouro-v2 doctor`.

## `ouro-tools` Loader Alignment Note

This manifest conforms strictly to Agent Plugins 1.0.0 (`$schema: "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json"` with closed top-level keys) and records `"contract": "computer-use/1"` under `extensions["bot.ouro.plugin"]` with plugin `"name": "hackamore"` and exactly one MCP server (`hackamore`).

Note that the earlier Milestone 2b loader (`engine/crates/ouro-tools/src/plugins.rs`) currently checks a legacy top-level `ouro.contract` key when populating `Plugin::contract` for `ouro_tools::hackamore::resolve()`. A small follow-up in `engine/crates/ouro-tools/src/plugins.rs` should also inspect `extensions["bot.ouro.plugin"].contract` so strict Agent Plugins 1.0.0 manifests activate `HackamoreStatus::Available` without introducing non-conformant top-level keys.

## Verification Checklist

1. Confirm `hackamore_doctor` reports `ok: true` and a signed resident Ouro Reins Agent.
2. Confirm `hackamore_gate_check` reports `open: true` when idle and refuses with `person-active` during human input.
3. Confirm `hackamore_screen_read(app="Calculator")` returns structured AX elements and narrowed actions.
4. Confirm `hackamore_run` prompts for consequential confirmation, executes a step sequence, and reports `completedSteps` accurately if interrupted.
5. Confirm protected apps (Keychain Access / Passwords / System Settings security panes) refuse with `app-protected` before moving input.
