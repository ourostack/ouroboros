import { describe, expect, it, vi } from "vitest"

describe("waits in tests", () => {
  // Longer than Vitest's own second.
  const late = () => {
    const from = performance.now()
    return () => performance.now() - from > 1_300
  }

  it("outlast a stall when the test gives no limit", async () => {
    const [first, second] = [late(), late()]
    await Promise.all([vi.waitFor(() => expect(first()).toBe(true)), vi.waitUntil(second, { interval: 20 })])
  })

  it("keep a limit the test gives", async () => {
    await expect(vi.waitFor(() => expect(false).toBe(true), 20)).rejects.toThrow() // meant to run out
    await expect(vi.waitUntil(() => false, { timeout: 20 })).rejects.toThrow() // meant to run out
  })
})
