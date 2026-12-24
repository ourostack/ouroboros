import { describe, expect, it, vi } from "vitest"
import type { ToolContext } from "../../repertoire/tools-base"
import { telegramContactToolDefinition as tool } from "../../repertoire/tools-telegram-contacts"

function turn(trustLevel: "family" | "friend" | null) {
  const manager = {
    list: vi.fn(async () => ({ contacts: [], blocked: [] })),
    revoke: vi.fn(async ({ friendId }: { friendId: string }) => ({ revoked: true as const, friendId })),
    unblock: vi.fn(async ({ admissionId }: { admissionId: string }) => ({ unblocked: true as const, admissionId })),
  }
  const context = { telegramContactManager: manager, ...(trustLevel ? { relationshipAuthorization: { actor: { friendId: "owner", trustLevel } } } : {}) } as unknown as ToolContext
  return { manager, call: async (args: Record<string, string>, ctx: ToolContext | undefined = context) => JSON.parse(await tool.handler(args, ctx) as string), context }
}

describe("telegram_contact_manage", () => {
  it("lists, revokes one exact contact and unblocks one exact request for the owner", async () => {
    const { manager, call } = turn("family")
    expect(await call({ action: "list" })).toEqual({ ok: true, contacts: [], blocked: [] })
    expect(await call({ action: "revoke", friendId: "sam" })).toEqual({ ok: true, revoked: true, friendId: "sam" })
    expect(await call({ action: "unblock", admissionId: "adm-1" })).toEqual({ ok: true, unblocked: true, admissionId: "adm-1" })
    expect(manager.list).toHaveBeenCalledWith({ actorFriendId: "owner" })
    expect(manager.revoke).toHaveBeenCalledWith({ actorFriendId: "owner", friendId: "sam" })
    expect(manager.unblock).toHaveBeenCalledWith({ actorFriendId: "owner", admissionId: "adm-1" })
  })

  it("does nothing for a friend, a turn with no relationship, or a chat with no contact manager", async () => {
    for (const trust of ["friend", null] as const) {
      const { manager, call } = turn(trust)
      expect(await call({ action: "revoke", friendId: "sam" })).toMatchObject({ ok: false, code: "owner-only" })
      expect(manager.revoke).not.toHaveBeenCalled()
    }
    const { call, context } = turn("family")
    expect(await call({ action: "list" }, { ...context, telegramContactManager: undefined })).toMatchObject({ ok: false, code: "owner-only" })
    expect(JSON.parse(await tool.handler({ action: "list" }, undefined) as string)).toMatchObject({ code: "owner-only" })
  })

  it.each([{}, { action: "revoke" }, { action: "revoke", friendId: " " }, { action: "unblock" }, { action: "unblock", admissionId: " " }, { action: "purge" }])("refuses %j and changes nothing", async (args) => {
    const { manager, call } = turn("family")
    expect(await call(args as Record<string, string>)).toMatchObject({ ok: false, code: "invalid-contact-request" })
    expect(manager.revoke).not.toHaveBeenCalled()
    expect(manager.unblock).not.toHaveBeenCalled()
  })

  it("calls a change high risk and a list none, and needs no second approval", () => {
    const risk = tool.riskProfile as (args: Record<string, string>) => unknown
    expect(risk({ action: "list" })).toEqual({ mutates: "none", risk: "low" })
    expect(risk({ action: "revoke" })).toMatchObject({ mutates: "durable_state_write", risk: "high" })
    expect(tool.approvalPolicy!({}, undefined as never)).toEqual({ kind: "not_required" })
  })
})
