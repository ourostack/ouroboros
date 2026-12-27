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

  it("buildSystem for acquaintance context includes trust-aware restriction section", async () => {
    vi.resetModules()
    const { toolRestrictionSection } = await import("../../mind/prompt")
    const result = toolRestrictionSection({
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
    })
    expect(result).toContain("tool guardrails")
    expect(result).toMatch(/trust/i)
  })

  it("buildSystem for trusted context adds no restrictions text", async () => {
    vi.resetModules()
    const { toolRestrictionSection } = await import("../../mind/prompt")
    const result = toolRestrictionSection({
      friend: {
        id: "f1",
        name: "TrustedFriend",
        trustLevel: "friend",
        externalIds: [],
        tenantMemberships: [],
        toolPreferences: {},
        notes: {},
        createdAt: new Date().toISOString(),
        updatedAt: new Date().toISOString(),
        schemaVersion: 1,
      },
      channel: getChannelCapabilities("teams"),
    })
    expect(result).toBe("")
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
      expect(await execTool("write_file", { path: soul, content: "x" }, ctxOn("a2a", "human"))).toBe("that file is part of me; I change it when my owner asks me in our own chat. (code: guardrail-blocked)")
      expect(await execTool("write_file", { path: soul, content: "x" }, ctxOn("telegram", "agent"))).toBe("that file is part of me; I change it when my owner asks me in our own chat. (code: guardrail-blocked)")
      expect(await execTool("write_file", { path: soul, content: "x" }, ctxOn("telegram", "human"))).toContain("psyche edit: I changed psyche/SOUL.md.")
    } finally {
      fs.rmSync(agentRoot, { recursive: true, force: true })
    }
  })
})
