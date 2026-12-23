import { describe, expect, it } from "vitest"
import { butlerTelegramAcceptance, butlerTelegramReceiptMac } from "../../products/butler-telegram-receipts"
import { telegramApprovalEvidenceMac, telegramDroppedUpdateMac, telegramEvidenceDigest, telegramLifecycleMac } from "../../senses/telegram-evidence"

const scenarioHandleDigest = "a".repeat(64)

describe("the Butler's Telegram receipts", () => {
  it("signs exactly as alpha.2663 did, so approvals and receipts already on disk still verify", () => {
    const key = "k".repeat(43)
    const meta = { b: [1, null], a: "x", skip: undefined, evidenceMac: "e", lifecycleMac: "l", receiptMac: "r" }
    const drop = { scenarioHandleDigest: "1", updateDigest: "2", senderIdentityDigest: "3", authorizedIdentityDigest: "4", senderDistinct: true, nextOffsetDigest: "5" }
    // Computed by alpha.2663's own functions.
    expect([
      telegramEvidenceDigest(key, "v3", "p", "v"),
      telegramEvidenceDigest(key, "v4", "p", "v"),
      butlerTelegramReceiptMac(key, meta),
      telegramLifecycleMac(key, "v4", "e", meta),
      telegramDroppedUpdateMac(key, "v3", drop),
      telegramApprovalEvidenceMac(key, "e", meta),
    ]).toEqual([
      "57b92f34f9f1ab8da5cfb0bf30a00030a7dd6627922ab9c8a8390e70666b2e3a",
      "2998c3793ae4fc3c9e90707c8c76601b8b30d1b750bdd3a0619b3513d49708f3",
      "6be0ad17a9e087e25cc02e6c8c65eb2ce092457ab565dd9f67e4386a433bdf59",
      "9963afd34b16340c66023af1e3b721d0b4a68bd18e8562e3722c816d71c44b20",
      "a7818da5b59a99482e293232b796e799ee4fcf1965d9ce288a9df9321983dc3a",
      "d4b16ed0e13e472d53ef16dfd2986e4366073622eca5c1bbe5769dea876f7995",
    ])
  })

  it.each([
    ["unit-16d-whats-up", " What’s up? ", "unraid_get_system"],
    ["unit-16d-whats-up", "status", "unraid_get_system"],
    ["unit-16d-1-space", "How much storage is left?", "unraid_get_storage"],
    ["unit-16d-1-space", "how are the books?", null],
    ["another run", "status", null],
  ])("in run %s, %j is answered from %s", (label, message, tool) => {
    expect(butlerTelegramAcceptance.answeringTool({ scenarioHandleDigest, label }, message)).toBe(tool)
  })
})
