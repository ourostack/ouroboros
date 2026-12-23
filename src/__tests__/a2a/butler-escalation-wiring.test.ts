import { afterEach, describe, expect, it, onTestFinished, vi } from "vitest"
import { delegationOptionsFor, escalationOptionsFor } from "../../a2a/escalation-wiring"
import { loadProduct } from "../../heart/product/active"
import { product as butlerProduct } from "../../products/butler"
import { BUTLER_PRODUCT_PATH } from "../test-helpers/butler-product"
import { RELATIONSHIP_FIXTURE } from "../test-helpers/relationship-roles"

/** His own version: his releases carry the fixes his owner is told about. */
const RUNNING_VERSION = butlerProduct.version

describe("the Butler's escalation wiring", () => {
  afterEach(() => { loadProduct(undefined) })

  it("gives the Butler delegation, announced in the owner's own Telegram chat with a timeout, and escalation, under both its names", async () => {
    const sendTelegramDelegatedAuditNotice = vi.fn().mockResolvedValue(undefined)
    vi.doMock("../../senses/telegram", () => ({ sendTelegramDelegatedAuditNotice }))
    onTestFinished(() => { vi.doUnmock("../../senses/telegram") })
    const timeout = vi.spyOn(AbortSignal, "timeout")
    loadProduct(BUTLER_PRODUCT_PATH, () => ({ product: butlerProduct }))
    expect(butlerProduct.relationships).toEqual(RELATIONSHIP_FIXTURE)
    for (const name of ["butler", "sanctuary"]) {
      expect(delegationOptionsFor(name).delegation).toMatchObject({ principalProfileId: "sanctuary-owner", productTools: butlerProduct.a2a!.delegation!.tools })
      expect(escalationOptionsFor(name, vi.fn()).escalation?.runningVersion).toBe(RUNNING_VERSION)
      await delegationOptionsFor(name).delegation!.notifyPrincipal({ noticeId: "n", text: "t" })
      expect(sendTelegramDelegatedAuditNotice).toHaveBeenLastCalledWith(name, expect.objectContaining({ noticeId: "n", text: "t", signal: expect.any(AbortSignal) }))
      // Thirty seconds to reach the owner's chat: a shorter bound refuses every delegated command as notice_failed.
      expect(timeout).toHaveBeenLastCalledWith(30_000)
    }
    timeout.mockRestore()
  })

  it("confirms the Butler's failure reports through the owner-notice sender it is given, and no other agent's", async () => {
    loadProduct(BUTLER_PRODUCT_PATH, () => ({ product: butlerProduct }))
    const send = vi.fn().mockResolvedValue(undefined)
    const options = escalationOptionsFor("sanctuary", send)
    expect(options.escalation?.runningVersion).toBe(RUNNING_VERSION)
    await options.escalation!.notifyOwner({ noticeId: "n", text: "t" })
    expect(send).toHaveBeenCalledWith({ noticeId: "n", text: "t" })
    expect(escalationOptionsFor("slugger", send)).toEqual({})
    // The Butler's name after the rename (M2) wires the same way.
    expect(escalationOptionsFor("butler", send).escalation?.runningVersion).toBe(RUNNING_VERSION)
  })
})
