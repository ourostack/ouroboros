import { beforeEach, describe, expect, it, vi } from "vitest"
import type { ProductTurnContext } from "../../heart/product/types"
import { useSampleProduct } from "../test-helpers/sample-product"

const mocks = vi.hoisted(() => ({
  runSenseTurn: vi.fn(async () => ({ response: "ok" })),
  houseRuntime: { status: () => [] },
}))

vi.mock("../../senses/shared-turn", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../senses/shared-turn")>()),
  runSenseTurn: mocks.runSenseTurn,
}))
const turn = { peerAgentId: "did:example:peer", peerName: "Peer", sessionKey: "a2a-session", message: "is the house up?" }

describe("the default A2A turn runner", () => {
  useSampleProduct({ turnContext: async ({ agentName, channel }) => ({ agentRoot: `/bundles/${agentName}.ouro`, house: mocks.houseRuntime, askedFor: channel } as ProductTurnContext) })
  beforeEach(() => { mocks.runSenseTurn.mockClear() })

  it("gives a product agent's A2A turn the product's house runtime, so a verified friend's house reads work", async () => {
    const { defaultTurnRunner } = await import("../../a2a/server")
    await expect(defaultTurnRunner({ ...turn, agentName: "caretaker", inboundId: "journal-id" })).resolves.toEqual({ response: "ok" })
    const input = (mocks.runSenseTurn.mock.calls[0] as unknown as [{ channel: string; toolContext: Record<string, unknown> }])[0]
    expect(input.channel).toBe("a2a")
    expect(input).toMatchObject({ ingressRelations: { inboundMessageId: "a2a:journal-id" } })
    expect(input.toolContext).toMatchObject({ house: mocks.houseRuntime, askedFor: "a2a", agentRoot: "/bundles/caretaker.ouro" })
  })

  it("gives another agent's A2A turn no house runtime", async () => {
    const { defaultTurnRunner } = await import("../../a2a/server")
    await defaultTurnRunner({ ...turn, agentName: "slugger" })
    const input = (mocks.runSenseTurn.mock.calls[0] as unknown as [{ toolContext: Record<string, unknown> }])[0]
    expect(input.toolContext.house).toBeUndefined()
  })
})
