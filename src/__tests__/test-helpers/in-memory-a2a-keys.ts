import { vi } from "vitest"

/**
 * No test may reach this machine's real keychain, so A2A keys live in a map here. It hangs off globalThis so a key outlives
 * `vi.resetModules()`, as a keychain item outlives a process. The key store's own test unmocks this.
 */
vi.mock("../../a2a/key-store", () => {
  const shared = globalThis as { __testA2AKeys?: Map<string, string> }
  const keys = (shared.__testA2AKeys ??= new Map())
  const slotAt = (describe: string) => ({
    kind: "macos-keychain",
    describe,
    read: () => keys.get(describe) ?? null,
    add: (seed: string) => { keys.set(describe, seed) },
  })
  return {
    a2aKeySlot: (account: string) => slotAt(`macos-keychain (service bot.ouro.a2a, account ${account})`),
    a2aKeySlotAt: (described: string) => described.startsWith("macos-keychain ") ? slotAt(described) : null,
  }
})
