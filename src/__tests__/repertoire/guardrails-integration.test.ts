import { describe, it, expect, vi, beforeEach } from "vitest"
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { execTool } from "../../repertoire/tools"
import type { ToolContext } from "../../repertoire/tools"
import { getChannelCapabilities } from "@ouro.bot/friends"

describe("guardrails integration — full flow", () => {
  it("an acquaintance's shell command is refused", async () => {
    const ctx = {
      signin: async () => undefined,
      context: {
        friend: {
          id: "f1",
          name: "NewPerson",
          trustLevel: "acquaintance",
          externalIds: [],
          tenantMemberships: [],
          toolPreferences: {},
          notes: {},
          createdAt: new Date().toISOString(),
          updatedAt: new Date().toISOString(),
          schemaVersion: 1,
        },
        channel: getChannelCapabilities("teams"),
      },
    } as unknown as ToolContext

    const result = await execTool("shell", { command: "ouro task board" }, ctx)
    expect(result).toContain("shell is only for my family")
  })

  it("runs a family member's shell command", async () => {
    const ctx = {
      signin: async () => undefined,
      context: {
        friend: {
          id: "f1",
          name: "Family",
          trustLevel: "family",
          externalIds: [],
          tenantMemberships: [],
          toolPreferences: {},
          notes: {},
          createdAt: new Date().toISOString(),
          updatedAt: new Date().toISOString(),
          schemaVersion: 1,
        },
        channel: getChannelCapabilities("cli"),
      },
    } as unknown as ToolContext

    const result = await execTool("shell", { command: "echo trusted-test" }, ctx)
    // Should reach handler and execute
    expect(result.trim()).toBe("trusted-test")
  })

  it("lets a habit of the agent's own change who it is, and no other private turn", async () => {
    const agentRoot = fs.mkdtempSync(path.join(os.tmpdir(), "psyche-own-"))
    fs.mkdirSync(path.join(agentRoot, "psyche"))
    const own = {
      signin: async () => undefined,
      agentRoot,
      autonomousTurnKind: "habit",
      context: {
        friend: { id: "self", name: "pip", trustLevel: "family", externalIds: [], tenantMemberships: [], toolPreferences: {}, notes: {}, createdAt: new Date().toISOString(), updatedAt: new Date().toISOString(), schemaVersion: 1 },
        channel: getChannelCapabilities("inner"),
      },
    } as unknown as ToolContext
    const soul = path.join(agentRoot, "psyche", "SOUL.md")
    const write = (over: Record<string, unknown>) => execTool("write_file", { path: soul, content: "I stay." }, { ...own, ...over } as ToolContext)
    try {
      const someoneElse = { ...own.context!, friend: { ...own.context!.friend, id: "f1" } }
      for (const over of [
        { turnOrigin: "socket" },
        { autonomousTurnKind: undefined },
        { autonomousTurnKind: "external-event" },
        // Anyone can wake these two: a peer, the socket, or an event the agent said it would follow up.
        { autonomousTurnKind: "instinct" },
        { autonomousTurnKind: "await" },
        { context: someoneElse },
      ]) {
        expect(await write(over), JSON.stringify(Object.keys(over))).toContain("guardrail-blocked")
      }
      const { isOwnTurn } = await import("../../repertoire/guest-tools")
      expect(isOwnTurn(own)).toBe(true)
      // A turn that wakes for what somebody asked.
      expect(isOwnTurn({ ...own, relationshipAuthorization: {} as ToolContext["relationshipAuthorization"] })).toBe(false)
      expect(isOwnTurn(undefined)).toBe(false)
      expect(await write({})).toContain("psyche edit: I changed psyche/SOUL.md.")
      expect(fs.readFileSync(soul, "utf8")).toBe("I stay.")
    } finally {
      fs.rmSync(agentRoot, { recursive: true, force: true })
    }
  })

  it("the guard sees who is asking and on which channel before a psyche write", async () => {
    const agentRoot = fs.mkdtempSync(path.join(os.tmpdir(), "psyche-gate-"))
    fs.mkdirSync(path.join(agentRoot, "psyche"))
    const ctxOn = (channel: "telegram" | "a2a", kind: "human" | "agent") => ({
      signin: async () => undefined,
      agentRoot,
      context: {
        friend: { id: "f1", name: "Owner", kind, trustLevel: "family", externalIds: [], tenantMemberships: [], toolPreferences: {}, notes: {}, createdAt: new Date().toISOString(), updatedAt: new Date().toISOString(), schemaVersion: 1 },
        channel: getChannelCapabilities(channel),
      },
    }) as unknown as ToolContext
    const soul = path.join(agentRoot, "psyche", "SOUL.md")
    try {
      expect(await execTool("write_file", { path: soul, content: "x" }, ctxOn("a2a", "human"))).toBe("that file is part of me and mine to change, but not in this turn: i change it at my heartbeat or in another habit, or one to one with my owner on Telegram, iMessage or Teams. (code: guardrail-blocked)")
      expect(await execTool("write_file", { path: soul, content: "x" }, ctxOn("telegram", "agent"))).toBe("that file is part of me and mine to change, but not in this turn: i change it at my heartbeat or in another habit, or one to one with my owner on Telegram, iMessage or Teams. (code: guardrail-blocked)")
      expect(await execTool("write_file", { path: soul, content: "x" }, ctxOn("telegram", "human"))).toContain("psyche edit: I changed psyche/SOUL.md.")
    } finally {
      fs.rmSync(agentRoot, { recursive: true, force: true })
    }
  })
})
