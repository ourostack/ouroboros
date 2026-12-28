import { vi } from "vitest"

// Voice tests, 2026-12-27 (#4032): the merge queue outlasted Vitest's 1s wait and 5s test.
// Use the bridge tests' 10s socket allowance and leave room for setup and successive events.
// These are estimates for a busy runner, not latency targets for a call.
export const VOICE_EVENT_TIMEOUT_MS = 10_000
export const voiceTestOptions = { timeout: 30_000 }

export function waitForVoice(check: () => void | Promise<void>) {
  return vi.waitFor(check, VOICE_EVENT_TIMEOUT_MS)
}
