---
name: mac-gui-automation
description: "Drive macOS apps safely through the optional hackamore Agent Plugin 1.0 using accessibility-tree snapshots, idle-gate checks, non-atomic stop-on-failure batches, and protected-app refusals."
allowed-tools: hackamore_screen_read, hackamore_gate_check, hackamore_doctor, hackamore_run, hackamore_agent
---

# macOS GUI Automation (Hackamore)

Use this skill only on macOS hosts where the optional `hackamore` Agent Plugin 1.0 is installed and enabled.

## Workflow

1. **Verify host readiness and the idle gate first.** Run `hackamore_doctor` on first use and `hackamore_gate_check` before driving a foreground window. Never fight a human (`person-active`).
2. **Read the accessibility tree before acting.** Call `hackamore_screen_read` to get exact role/label element paths (`toolbar > button[Back]`) and the narrowed actions valid on that screen. Prefer `layer: "ax"` (`auto`); fall back to `pixels` only for canvases or pre-login KVM screens.
3. **Execute cleanly and handle non-atomic stops.** Call `hackamore_run` with a single step, a multi-step list (`steps` with `until` assertions), or a `journey_file`. Remember that multi-step runs are **not atomic** — they stop at the first refusal or failed assertion and return `completedSteps` plus the current screen state. Inspect `completedSteps` and re-read the screen before retrying.
4. **Never pass raw secrets or bypass protections.** Password prompts, Keychain Access, Passwords, and System Settings security panes stay refused (`hackamore_bypass_protected_app` and `hackamore_grant_accessibility` are `person-only`). Scoped secrets use Keychain item references under `secret_rules` over the AX layer only.
