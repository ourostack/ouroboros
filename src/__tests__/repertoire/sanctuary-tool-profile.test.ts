import { afterEach, describe, expect, it, vi } from "vitest"
import * as fs from "node:fs"
import { createHash } from "node:crypto"

import { getChannelCapabilities } from "@ouro.bot/friends"
import { resetIdentity, setAgentName } from "../../heart/identity"
import { approvalPolicyForToolName, execTool, getToolsForChannel, resolveToolDefinition, selectToolsForChannel } from "../../repertoire/tools"
import { baseToolDefinitions } from "../../repertoire/tools-base"
import { SANCTUARY_OWNER_ADDITIONS } from "../fixtures/sanctuary-containment"
import { useButlerProduct } from "../test-helpers/butler-product"

// These turns are the Butler's, whose tools come from its product, so the product is loaded as on its image.
useButlerProduct()

// Provided at runtime by the packaged `media` MCP server, not by a native
// definition, so these names are authorized in the profile but only resolve
// when an MCP manager is attached to the turn.
const SANCTUARY_MEDIA_MCP_TOOLS = [
  "media_search", "media_request", "media_request_status",
  "media_diagnose_and_fix", "media_chain_health", "media_play_or_resolve",
  "media_search_now", "media_queue", "media_blocklist_stalled", "media_episodes", "media_monitor", "media_watch_history", "media_indexer_search", "media_release_search", "media_release_grab", "media_blocklist", "media_manual_import", "media_quality_profile", "media_release_profile", "media_fill_missing",
] as const
// The daily house-care sweep and its digest: native tools added to the owner and agent-peer profiles in v17 and v8.
const HOUSE_CARE_TOOLS = ["house_sweep", "house_digest_send"]
// The bundle sync tools: granted to the owner alone in v18; the agent peer does not get them.
const SYNC_TOOLS = ["bundle_push", "bundle_pull_rebase"]
// Reacting and choosing a reply target: shared chat tools added to the owner, household and agent-peer profiles in v21, v6 and v11.
const CHAT_TOOLS = ["react", "set_reply_target"]
// Sending a file reads it from this machine, so it is for the owner and agent peers only: owner v22, agent-peer v12.
const FILE_TOOLS = ["send_file"]
// Added to the owner in v19 with the home tools; the agent peer gets fetch_url alone.
const OWNER_ONLY_HOME_TOOLS = ["ls", "note", "diary_write"]
// Owner v24 and agent peer v14 (observe, the silent end to a reaction turn, joined the owner, household and agent peer in v25, v9 and v15): the prompt lists the owner's skills and says to load them with load_skill, so the owner has it. It reads
// skill markdown the owner could already read with read_file.
const SKILL_TOOLS = ["load_skill"]
const withoutMediaMcp = (names: string[]) => names.filter((name) => !SANCTUARY_MEDIA_MCP_TOOLS.includes(name as typeof SANCTUARY_MEDIA_MCP_TOOLS[number]))

describe("Sanctuary active tool profile", () => {
  afterEach(() => resetIdentity())

  it("ships exactly owner v10 while preserving the complete prior owner and non-owner profiles", () => {
    const packaged = JSON.parse(fs.readFileSync("deploy/unraid/sanctuary.ouro/tool-profiles.json", "utf8"))
    const owner = packaged.profiles["sanctuary-owner"]
    const digest = (value: unknown) => createHash("sha256").update(JSON.stringify(value)).digest("hex")
    expect(owner.version).toBe(27)
    expect(owner.toolNames).toHaveLength(86)
    expect(new Set(owner.toolNames).size).toBe(86)
    expect(owner.toolNames).toEqual(expect.arrayContaining(SKILL_TOOLS))
    expect(owner.toolNames).toEqual(expect.arrayContaining([...CHAT_TOOLS, ...FILE_TOOLS]))
    expect(owner.toolNames).toEqual(expect.arrayContaining([...HOUSE_CARE_TOOLS, ...SYNC_TOOLS]))
    expect(owner.toolNames).toContain("sanctuary_host_execute")
    expect(owner.toolNames).toEqual(expect.arrayContaining(SANCTUARY_OWNER_ADDITIONS))
    expect(owner.toolNames).toEqual(expect.arrayContaining([...SANCTUARY_MEDIA_MCP_TOOLS]))
    expect(digest({ ...owner, version: 7, toolNames: withoutMediaMcp(owner.toolNames).filter((name: string) => name !== "sanctuary_host_execute" && name !== "report_failure" && name !== "observe" && !HOUSE_CARE_TOOLS.includes(name) && !SYNC_TOOLS.includes(name) && !SANCTUARY_OWNER_ADDITIONS.includes(name) && !CHAT_TOOLS.includes(name) && !FILE_TOOLS.includes(name) && !SKILL_TOOLS.includes(name)) })).toBe("19b06666b7f087ceddecc5c0721d4497fdabcb06b3bfee614092f9966bb3f8df")
    const household = packaged.profiles["sanctuary-household"]
    expect(household.toolNames).toEqual(expect.arrayContaining(CHAT_TOOLS))
    expect(household.toolNames).not.toContain("send_file")
    // v7 (spec R12) took unraid_restart_container off the household; v5 had it right after unraid_check_services.
    const withRestart = household.toolNames.flatMap((name: string) => (name === "unraid_check_services" ? [name, "unraid_restart_container"] : [name]))
    // v8 (spec R12b) gave the household the media MCP tools, after everything it had.
    expect(digest({ ...household, version: 5, toolNames: withoutMediaMcp(withRestart).filter((name: string) => name !== "observe" && !CHAT_TOOLS.includes(name)) })).toBe("3e28129c914c45857e2f202ebd225a298354d1636d7a515d8f28818f8bdce19f")
    expect(digest(packaged.profiles["sanctuary-event"])).toBe("84f54acd06d07c42c01bf0da29697c7ad07004df35d3d582cd367476c4404b56")
  })

  it("advertises the exact configured owner Telegram profile without private-only engine helpers", () => {
    setAgentName("sanctuary")
    const packaged = JSON.parse(fs.readFileSync("deploy/unraid/sanctuary.ouro/tool-profiles.json", "utf8"))
    const names = getToolsForChannel(getChannelCapabilities("telegram"), undefined, undefined, new Set(["reasoning-effort"]), undefined, undefined, {
      agentName: "sanctuary",
      relationshipAuthorization: { profileId: "sanctuary-owner", advertisedToolNames: packaged.profiles["sanctuary-owner"].toolNames },
    }).map((tool) => tool.function.name)
    expect(names.toSorted()).toEqual(withoutMediaMcp(packaged.profiles["sanctuary-owner"].toolNames).filter((name: string) => name !== "rest" && name !== "sanctuary_host_execute").toSorted())
    expect(names).toContain("send_message")
    expect(names).toEqual(expect.arrayContaining(SYNC_TOOLS))
    expect(packaged.version).toBe(2)
    expect(packaged.profiles["sanctuary-owner"].version).toBe(27)
    expect(packaged.profiles["sanctuary-household"].version).toBe(9)
    expect(packaged.profiles["sanctuary-event"].version).toBe(4)
    expect(packaged.profiles["sanctuary-owner"].toolNames).toEqual(expect.arrayContaining(names))
    expect(packaged.profiles["sanctuary-owner"].toolNames).toEqual(expect.arrayContaining(["external_event_disposition", "query_active_work", "query_cares", "care_manage", "await_condition", "resolve_await", "cancel_await"]))
    expect(packaged.profiles["sanctuary-owner"].toolNames).toContain("save_friend_note")
    expect(packaged.profiles["sanctuary-household"].toolNames).toContain("save_friend_note")
    for (const profile of ["sanctuary-owner", "sanctuary-household"]) {
      expect(packaged.profiles[profile].toolNames).toEqual(expect.arrayContaining(["list_recent_attachments", "materialize_attachment", "describe_image"]))
    }
    expect(packaged.profiles["sanctuary-household"].toolNames).not.toContain("telegram_contact_manage")
    expect(packaged.profiles["sanctuary-household"].toolNames).not.toContain("sanctuary_get_download_queue")
    expect(packaged.profiles["sanctuary-household"].toolNames).not.toContain("sanctuary_resume_download_queue")
    expect(packaged.profiles["sanctuary-household"].toolNames).not.toContain("sanctuary_get_media_optimization")
    expect(packaged.profiles["sanctuary-household"].toolNames).not.toContain("sanctuary_get_install_state")
    expect(packaged.profiles["sanctuary-event"].toolNames).toContain("sanctuary_get_media_optimization")
    expect(packaged.profiles["sanctuary-event"].toolNames).toContain("sanctuary_get_download_queue")
    expect(packaged.profiles["sanctuary-event"].toolNames).not.toContain("sanctuary_resume_download_queue")
    expect(packaged.profiles["sanctuary-event"].toolNames).not.toContain("sanctuary_get_install_state")
    expect(packaged.profiles["sanctuary-event"].toolNames).toEqual(expect.arrayContaining(["external_event_disposition", "query_cares", "care_manage", "await_condition", "resolve_await", "steward_policy_manage", "rest"]))
    expect(packaged.profiles["sanctuary-event"].toolNames).not.toContain("send_message")
    expect(packaged.profiles["sanctuary-household"].toolNames).not.toContain("ponder")
    expect(packaged.profiles["sanctuary-household"].toolNames).not.toContain("unraid_restart_container")
    expect(names).toEqual(expect.arrayContaining(SANCTUARY_OWNER_ADDITIONS))
    expect(names.filter((name) => ["jellyseerr_request", "sonarr_add", "radarr_add"].includes(name))).toEqual([])
    expect(Object.keys(packaged.profiles)).toEqual(["sanctuary-owner", "sanctuary-household", "sanctuary-event", "sanctuary-agent-peer"])
  })

  it("grants a trusted agent peer the owner's tools except host execution and approval-gated restarts", () => {
    const packaged = JSON.parse(fs.readFileSync("deploy/unraid/sanctuary.ouro/tool-profiles.json", "utf8"))
    const owner = packaged.profiles["sanctuary-owner"]
    const peer = packaged.profiles["sanctuary-agent-peer"]
    expect(peer.version).toBe(17)
    expect(peer.toolNames).toEqual(owner.toolNames.filter((name: string) => name !== "sanctuary_host_execute" && name !== "unraid_restart_container" && !SYNC_TOOLS.includes(name) && !OWNER_ONLY_HOME_TOOLS.includes(name)))
    expect(peer.contextScopes).toEqual(owner.contextScopes)
    expect(peer.effectScopes).toEqual(owner.effectScopes)
  })

  it("offers observe, the silent end to a reaction turn, to the owner, household and agent peer but not the event profile", () => {
    setAgentName("sanctuary")
    const packaged = JSON.parse(fs.readFileSync("deploy/unraid/sanctuary.ouro/tool-profiles.json", "utf8"))
    for (const [id, channel, expected] of [["sanctuary-owner", "telegram", true], ["sanctuary-household", "telegram", true], ["sanctuary-agent-peer", "telegram", true], ["sanctuary-event", "inner", false]] as const) {
      const selection = selectToolsForChannel(getChannelCapabilities(channel), undefined, undefined, new Set(["reasoning-effort"]), undefined, undefined, {
        agentName: "sanctuary", relationshipAuthorization: { profileId: id, advertisedToolNames: packaged.profiles[id].toolNames },
      })
      expect(selection.engine.map((tool) => tool.function.name).includes("observe")).toBe(expected)
    }
  })

  it("offers let_go to the owner and the agent peer only, since it doesn't check whose promise it closes", () => {
    setAgentName("sanctuary")
    const packaged = JSON.parse(fs.readFileSync("deploy/unraid/sanctuary.ouro/tool-profiles.json", "utf8"))
    for (const [id, channel, expected] of [["sanctuary-owner", "telegram", true], ["sanctuary-agent-peer", "a2a", true], ["sanctuary-household", "telegram", false], ["sanctuary-event", "inner", false]] as const) {
      const names = getToolsForChannel(getChannelCapabilities(channel), undefined, undefined, new Set(["reasoning-effort"]), undefined, undefined, {
        agentName: "sanctuary", relationshipAuthorization: { profileId: id, advertisedToolNames: [...packaged.profiles[id].toolNames, "let_go"] },
      }).map((tool) => tool.function.name)
      expect(names.includes("let_go"), id).toBe(expected)
      expect(packaged.profiles[id].toolNames.includes("let_go"), id).toBe(expected)
    }
  })

  it("fails closed for a Sanctuary A2A turn without a relationship profile", () => {
    setAgentName("sanctuary")
    expect(getToolsForChannel(getChannelCapabilities("a2a"), undefined, undefined, new Set(["reasoning-effort"]), undefined, undefined, { agentName: "sanctuary" })).toEqual([])
  })

  it("keeps the unscoped tool set on the Butler's own local channels", () => {
    setAgentName("sanctuary")
    for (const channel of ["cli", "inner"] as const) {
      const names = getToolsForChannel(getChannelCapabilities(channel), undefined, undefined, new Set(["reasoning-effort"]), undefined, undefined, { agentName: "sanctuary" }).map((tool) => tool.function.name)
      expect(names).toContain("shell")
    }
  })

  it("gives a verified agent peer the owner chat menu over A2A without host execution or restarts", () => {
    setAgentName("sanctuary")
    const packaged = JSON.parse(fs.readFileSync("deploy/unraid/sanctuary.ouro/tool-profiles.json", "utf8"))
    const peer = packaged.profiles["sanctuary-agent-peer"]
    const names = getToolsForChannel(getChannelCapabilities("a2a"), undefined, undefined, new Set(["reasoning-effort"]), undefined, undefined, {
      agentName: "sanctuary",
      relationshipAuthorization: { profileId: "sanctuary-agent-peer", advertisedToolNames: peer.toolNames },
    }).map((tool) => tool.function.name)
    expect(names.every((name) => peer.toolNames.includes(name))).toBe(true)
    expect(names).toEqual(expect.arrayContaining(["shell", "read_file", "send_message", "unraid_get_system", "sanctuary_get_download_queue", "steward_policy_manage"]))
    expect(names).not.toContain("sanctuary_host_execute")
    expect(names).not.toContain("unraid_restart_container")
    // The sync tools stay owner-only even when a peer profile names them.
    const widened = getToolsForChannel(getChannelCapabilities("a2a"), undefined, undefined, new Set(["reasoning-effort"]), undefined, undefined, {
      agentName: "sanctuary",
      relationshipAuthorization: { profileId: "sanctuary-agent-peer", advertisedToolNames: [...peer.toolNames, ...SYNC_TOOLS] },
    }).map((tool) => tool.function.name)
    expect(widened.filter((name) => SYNC_TOOLS.includes(name))).toEqual([])
  })

  it("surfaces the packaged media MCP tools to the owner and the household, and nothing else of MCP to the household", () => {
    setAgentName("sanctuary")
    const packaged = JSON.parse(fs.readFileSync("deploy/unraid/sanctuary.ouro/tool-profiles.json", "utf8"))
    const mcpManager = {
      manager: {} as never,
      owner: { agentName: "sanctuary", agentRoot: "/mock/sanctuary.ouro" },
      entries: [{
        server: "media",
        source: "builtin" as const,
        configDigest: "digest",
        generation: 1,
        tools: SANCTUARY_MEDIA_MCP_TOOLS.map((name) => ({ name, description: `${name} description`, inputSchema: { type: "object", properties: {} } })),
      }],
    }
    const resolve = (profile: string, manager: typeof mcpManager = mcpManager, extra: string[] = []) => getToolsForChannel(
      getChannelCapabilities("telegram"), undefined, undefined, new Set(["reasoning-effort"]), manager, undefined,
      { agentName: "sanctuary", relationshipAuthorization: { profileId: profile, advertisedToolNames: [...packaged.profiles[profile].toolNames, ...extra] } },
    ).map((tool) => tool.function.name)

    // The server is named `media` precisely so its tools surface under their own
    // names rather than the `media_media_search` the `{server}_{tool}` rule would
    // otherwise produce — those names are what the packaged profile authorizes.
    const ownerNames = resolve("sanctuary-owner")
    expect(ownerNames).toEqual(expect.arrayContaining([...SANCTUARY_MEDIA_MCP_TOOLS]))
    expect(ownerNames.toSorted()).toEqual(packaged.profiles["sanctuary-owner"].toolNames.filter((name: string) => name !== "rest" && name !== "sanctuary_host_execute").toSorted())

    // Spec R12b: a friend finds media and makes it available, so the household gets the media tools too;
    // their family-only arguments are refused for a friend by mcp-write-guard.
    const householdNames = resolve("sanctuary-household")
    for (const name of SANCTUARY_MEDIA_MCP_TOOLS) {
      expect(packaged.profiles["sanctuary-household"].toolNames).toContain(name)
      expect(packaged.profiles["sanctuary-event"].toolNames).not.toContain(name)
      expect(householdNames).toContain(name)
      expect(resolve("sanctuary-event")).not.toContain(name)
    }

    // Of MCP, the household gets only the Butler's own media server: not another server, and not a media server
    // from anywhere but the bundle, even when its tools' names are slipped into the advertised list.
    const entry = mcpManager.entries[0]!
    const other = { ...mcpManager, entries: [entry, { ...entry, server: "shared", tools: [{ name: "status", description: "Status", inputSchema: { type: "object", properties: {} } }] }] }
    expect(resolve("sanctuary-household", other, ["shared_status"])).not.toContain("shared_status")
    expect(resolve("sanctuary-owner", other, ["shared_status"])).toContain("shared_status")
    const plugin = { ...mcpManager, entries: [{ ...entry, source: "plugin" as never, pluginId: "someone-else" }] }
    for (const name of SANCTUARY_MEDIA_MCP_TOOLS) expect(resolve("sanctuary-household", plugin)).not.toContain(name)

    // Without a manager the same profile resolves none of them, so a failed MCP
    // connection degrades to "tool absent" rather than a broken tool list.
    const withoutManager = getToolsForChannel(
      getChannelCapabilities("telegram"), undefined, undefined, new Set(["reasoning-effort"]), undefined, undefined,
      { agentName: "sanctuary", relationshipAuthorization: { profileId: "sanctuary-owner", advertisedToolNames: packaged.profiles["sanctuary-owner"].toolNames } },
    ).map((tool) => tool.function.name)
    for (const name of SANCTUARY_MEDIA_MCP_TOOLS) expect(withoutManager).not.toContain(name)
  })

  it("resolves every relationship profile from the same canonical Sanctuary definition pool", () => {
    setAgentName("sanctuary")
    const packaged = JSON.parse(fs.readFileSync("deploy/unraid/sanctuary.ouro/tool-profiles.json", "utf8")) as {
      profiles: Record<string, { toolNames: string[] }>
    }
    const resolve = (profile: string) => [...new Set((["telegram", "inner"] as const).flatMap((channel) => {
      const names = getToolsForChannel(getChannelCapabilities(channel), undefined, undefined, new Set(["reasoning-effort"]), undefined, undefined, {
        agentName: "sanctuary",
        relationshipAuthorization: { profileId: profile, advertisedToolNames: packaged.profiles[profile]!.toolNames },
      }).map((tool) => tool.function.name)
      expect(new Set(names).size).toBe(names.length)
      return names
    }))]

    for (const profile of ["sanctuary-owner", "sanctuary-household", "sanctuary-event"]) {
      expect(resolve(profile).toSorted()).toEqual(withoutMediaMcp(packaged.profiles[profile]!.toolNames).filter((name) => name !== "sanctuary_host_execute").toSorted())
    }
    expect(resolve("sanctuary-event")).toEqual(expect.arrayContaining([
      "external_event_disposition",
      "steward_policy_manage",
      "unraid_list_containers",
      "unraid_get_container_logs",
      "unraid_restart_container",
      "rest",
    ]))
    expect(getToolsForChannel(getChannelCapabilities("telegram"), undefined, undefined, undefined, undefined, undefined, {
      agentName: "sanctuary", relationshipAuthorization: { profileId: "sanctuary-household", advertisedToolNames: ["shell", "read_file", "unraid_get_system"] },
    }).map((tool) => tool.function.name))
      .toEqual(["unraid_get_system"])
  })

  it("keeps Telegram contact management owner-only and delegates exact mutations to the live manager", async () => {
    const manager = {
      list: vi.fn(async () => ({ contacts: [], blocked: [] })),
      revoke: vi.fn(async ({ friendId }: { friendId: string }) => ({ revoked: true as const, friendId })),
      unblock: vi.fn(async ({ admissionId }: { admissionId: string }) => ({ unblocked: true as const, admissionId })),
    }
    const base = { signin: async () => undefined, agentName: "testagent", agentRoot: "/mock/testagent.ouro", telegramContactManager: manager,
      relationshipAuthorization: { authorizedContextScopes: [], advertisedToolNames: ["telegram_contact_manage"], authorizeTool: async () => ({ allowed: true as const, receiptId: "owner" }) } } as any
    expect(JSON.parse(await execTool("telegram_contact_manage", { action: "list" }, base))).toMatchObject({ ok: false, code: "owner-only" })
    expect(JSON.parse(await execTool("telegram_contact_manage", { action: "list" }, { ...base, relationshipAuthorization: { ...base.relationshipAuthorization, actor: { friendId: "guest", trustLevel: "friend" } } }))).toMatchObject({ ok: false })
    expect(JSON.parse(await execTool("telegram_contact_manage", { action: "list" }, { ...base, telegramContactManager: undefined, relationshipAuthorization: { ...base.relationshipAuthorization, actor: { friendId: "ari", trustLevel: "family" } } }))).toMatchObject({ ok: false })
    const owner = { ...base, relationshipAuthorization: { ...base.relationshipAuthorization, actor: { friendId: "ari", trustLevel: "family", sessionEventId: "evt-owner" } } }
    expect(JSON.parse(await execTool("telegram_contact_manage", { action: "list" }, owner))).toMatchObject({ ok: true, contacts: [] })
    expect(JSON.parse(await execTool("telegram_contact_manage", { action: "revoke", friendId: "sibling" }, owner))).toMatchObject({ ok: true, revoked: true })
    expect(JSON.parse(await execTool("telegram_contact_manage", { action: "unblock", admissionId: "admission" }, owner))).toMatchObject({ ok: true, unblocked: true })
    expect(JSON.parse(await execTool("telegram_contact_manage", { action: "revoke" }, owner))).toMatchObject({ ok: false })
    expect(JSON.parse(await execTool("telegram_contact_manage", { action: "unblock", admissionId: "   " }, owner))).toMatchObject({ ok: false })
    expect(await execTool("telegram_contact_manage", {}, owner)).toContain("invalid tool arguments")
    expect(JSON.parse(await resolveToolDefinition("telegram_contact_manage")!.handler({}, owner))).toEqual({
      ok: false, error: "Telegram contact management arguments are invalid", code: "invalid-contact-request",
    })
    expect(manager.list).toHaveBeenCalledOnce()
    expect(manager.revoke).toHaveBeenCalledOnce()
    expect(manager.unblock).toHaveBeenCalledOnce()
    expect(resolveToolDefinition("telegram_contact_manage")!.riskProfile!({ action: "list" })).toEqual({ mutates: "none", risk: "low" })
    expect(resolveToolDefinition("telegram_contact_manage")!.riskProfile!({ action: "revoke" })).toMatchObject({ mutates: "durable_state_write", risk: "high" })
    expect(approvalPolicyForToolName("telegram_contact_manage", { action: "revoke" })).toEqual({ kind: "not_required" })
  })

  it("rejects duplicate relationship schemas rather than choosing a definition", () => {
    const original = baseToolDefinitions.find((definition) => definition.tool.function.name === "query_active_work")!
    baseToolDefinitions.push({ ...original, tool: { ...original.tool, function: { ...original.tool.function } } })
    try {
      expect(() => getToolsForChannel(getChannelCapabilities("telegram"), undefined, undefined, undefined, undefined, undefined, {
        agentName: "sanctuary", relationshipAuthorization: { profileId: "sanctuary-owner", advertisedToolNames: ["query_active_work"] },
      })).toThrow(/collision/)
    } finally {
      baseToolDefinitions.pop()
    }
  })

  it("keeps non-Sanctuary Telegram agents on the generic tool profile", () => {
    setAgentName("slugger")
    const names = getToolsForChannel(getChannelCapabilities("telegram")).map((tool) => tool.function.name)

    expect(names).toContain("shell")
    expect(names).toContain("read_file")
    expect(names).not.toContain("unraid_list_containers")
    expect(names).not.toContain("unraid_restart_container")
  })

  it("fails closed to the generic Telegram profile when agent identity is unavailable", () => {
    const names = getToolsForChannel(getChannelCapabilities("telegram")).map((tool) => tool.function.name)

    expect(names).toContain("shell")
    expect(names).not.toContain("unraid_list_containers")
  })

  it("marks restart as sole-call approval-required and all reads as non-mutating", () => {
    expect(approvalPolicyForToolName("unraid_restart_container", { container: "calibre-web" })).toEqual({
      kind: "required",
      policyId: "sanctuary.unraid.restart.v1",
      actionClass: "unraid.container.restart",
      requiresSoleCall: true,
    })
    expect(resolveToolDefinition("unraid_restart_container")?.riskProfile).toMatchObject({ risk: "high", mutates: "external_side_effect" })
    expect(resolveToolDefinition("unraid_list_containers")?.riskProfile).toMatchObject({ risk: "low", mutates: "none" })
    expect(approvalPolicyForToolName("sanctuary_resume_download_queue", {})).toEqual({ kind: "required", policyId: "sanctuary.downloads.resume.v1", actionClass: "sanctuary.downloads.resume", requiresSoleCall: true })
    expect(resolveToolDefinition("sanctuary_get_download_queue")?.riskProfile).toMatchObject({ risk: "low", mutates: "none" })
    expect(resolveToolDefinition("sanctuary_get_install_state")?.riskProfile).toMatchObject({ risk: "low", mutates: "none" })
    expect(resolveToolDefinition("sanctuary_resume_download_queue")?.riskProfile).toMatchObject({ risk: "high", mutates: "external_side_effect" })
  })
})
