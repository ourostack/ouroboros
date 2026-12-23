import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { describe, expect, it } from "vitest"
import { butlerTelegramAcceptance, butlerTelegramReceiptMac } from "../../products/butler-telegram-receipts"
import { sanctuaryGroundingDigest } from "../../senses/sanctuary-grounding"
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
    ["an ordinary run digests the reply as sent", undefined, "v3", "call 555-0100"],
    ["a grounded run digests the redacted reply it keeps", "unit-16d-whats-up", "v4", "call [REDACTED]"],
  ] as const)("%s", async (_name, label, version, digested) => {
    const agentRoot = fs.mkdtempSync(path.join(os.tmpdir(), "butler-receipt-"))
    const identityKey = "k".repeat(43), facts = { serverName: "house", unraidVersion: "7", apiVersion: "4", arrayState: "STARTED", degraded: false }
    await butlerTelegramAcceptance.recordTurn({
      marker: { scenarioHandleDigest, ...(label ? { label } : {}) }, agentRoot, identityKey, status: "success", errorCategory: null, updateId: 1, messageId: "2",
      deliveries: [{ messageId: 3, text: "call 555-0100" }], redact: (text) => text.replaceAll("555-0100", "[REDACTED]"),
      toolReceipts: {
        toolResultDigests: ["b".repeat(64)],
        toolGroundings: [{ toolName: "unraid_get_system", resultDigest: "b".repeat(64), groundingDigest: sanctuaryGroundingDigest(facts), sourceIdentityDigest: "9".repeat(64), observedAt: "2026-08-20T16:00:00.000Z", facts }],
      },
      providerInvocationCount: 1, toolInvocationCount: 1,
    })
    const raw = fs.readFileSync(path.join(agentRoot, "state", "acceptance", "telegram-turns.ndjson"), "utf8")
    expect(JSON.parse(raw).deliveries[0].chunkDigest).toBe(telegramEvidenceDigest(identityKey, version, "chunk", digested))
    expect(raw).not.toContain("555-0100")
    fs.rmSync(agentRoot, { recursive: true })
  })

  it("refuses a valid receipt whose row is over the ledger's 16 KiB, and leaves the ledger alone", async () => {
    const agentRoot = fs.mkdtempSync(path.join(os.tmpdir(), "butler-receipt-row-"))
    const record = (count: number) => butlerTelegramAcceptance.recordTurn({
      marker: { scenarioHandleDigest }, agentRoot, identityKey: "k".repeat(43), status: "success", errorCategory: null, updateId: 1, messageId: "2",
      deliveries: Array.from({ length: count }, (_, index) => ({ messageId: index + 1, text: "x" })), redact: (text) => text,
      toolReceipts: { toolResultDigests: Array<string>(count).fill("b".repeat(64)) }, providerInvocationCount: 1, toolInvocationCount: count,
    })
    // A hundred of each is the most a receipt may list, so only the row's size can refuse it.
    await expect(record(100)).rejects.toThrow("Telegram turn receipt exceeds its bound")
    expect(fs.existsSync(path.join(agentRoot, "state", "acceptance", "telegram-turns.ndjson"))).toBe(false)
    await record(1)
    expect(fs.existsSync(path.join(agentRoot, "state", "acceptance", "telegram-turns.ndjson"))).toBe(true)
    fs.rmSync(agentRoot, { recursive: true })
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
