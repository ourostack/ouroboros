import * as fs from "node:fs"
import * as path from "node:path"
import { isDeepStrictEqual } from "node:util"
import { afterEach, beforeEach } from "vitest"
import type { ProductOwnerSession, ProductRelationships, ProductToolSelectionInput, ProductTools, OuroProduct } from "../../heart/product/types"
import type { ApprovalOwnerBinding } from "../../heart/approval-store"
import { ApprovalExecutionFailedError } from "../../heart/tool-approval"
import type { ToolContext, ToolDefinition, ToolOwnerApproval } from "../../repertoire/tools-base"
import packagedProfiles from "../fixtures/sample-product/bundle.ouro/tool-profiles.json"

/**
 * A small house-keeping product, for tests of what core does when an image runs one. It fills the same slots a real
 * product does (tools, relationships, a gateway sense, delegation), with nothing behind them.
 */

/** Where a sample image names this product's module. */
export const SAMPLE_PRODUCT_PATH = "/opt/sample/dist/product.js"

/** The sample product's starter bundle: an agent.json, a psyche and one tool profile for each role. */
export const SAMPLE_BUNDLE = path.resolve(__dirname, "../fixtures/sample-product/bundle.ouro")

export const SAMPLE_RELATIONSHIPS = {
  owner: "sample-owner", household: "sample-household", event: "sample-event", agentPeer: "sample-agent-peer",
} as const satisfies ProductRelationships

export function sampleToolProfiles(): { version: number; profiles: Record<string, { version: number; toolNames: string[]; contextScopes: string[]; effectScopes: string[] }> } {
  return JSON.parse(fs.readFileSync(path.join(SAMPLE_BUNDLE, "tool-profiles.json"), "utf8"))
}

function tool(name: string, description: string, more: Partial<ToolDefinition> = {}): ToolDefinition {
  return {
    tool: { type: "function", function: { name, description, parameters: { type: "object", properties: {}, additionalProperties: false } } },
    ax: { id: `tool:${name}`, group: "turn-sample", effect: "read", when: `Pick this to ${description.charAt(0).toLowerCase()}${description.slice(1)}`, errors: [] },
    handler: () => JSON.stringify({ ok: true }),
    ...more,
  } as ToolDefinition
}

/** A read, a change the owner approves, a host command only the owner's own chat gets, and a private-turn chore. */
export const houseStatusTool = tool("house_status", "Read how the house is doing.", { riskProfile: { risk: "low", mutates: "none", reason: "reads the house's state" } } as Partial<ToolDefinition>)
export const houseRestartTool = tool("house_restart", "Restart one thing in the house.", {
  approvalPolicy: () => ({ kind: "required", policyId: "sample.restart.v1", actionClass: "sample_restart", requiresSoleCall: true }),
  riskProfile: { risk: "high", mutates: "external_side_effect", reason: "restarts something in the house" },
} as Partial<ToolDefinition>)
export const houseHostTool = tool("house_host_execute", "Run one approved command on the house server.")
export const houseChoreTool = tool("house_chore", "Do the daily chore.")

function selectSampleTools(input: ProductToolSelectionInput): readonly ToolDefinition[] {
  if (!input.relationshipScoped) return input.channel === "inner" ? [houseChoreTool] : []
  const profileId = input.context.relationshipAuthorization?.profileId
  const ownerLike = profileId === SAMPLE_RELATIONSHIPS.owner || profileId === SAMPLE_RELATIONSHIPS.agentPeer
  return [...input.core, houseStatusTool, houseRestartTool, ...(ownerLike ? [houseChoreTool, ...input.mcp] : input.mcp.filter((definition) => definition.mcpBinding?.source === "builtin"))]
}

/** The house an owner-approved restart acts on, as a test sets it. Tests put it in the tool context as `house`. */
export interface SampleHouse {
  /** What has exactly this name now, or null. */
  find(name: string): Promise<{ id: string; name: string } | null>
  restart(name: string): Promise<unknown>
  /** Runs in the handler before it checks the owner's request one last time. */
  beforeRestart?(): Promise<void>
  /** The owner's standing word on this restart; none asks for an approval. */
  standing?: ToolContext["routineActionSelection"]
}

const houseOf = (ctx: ToolContext | undefined): SampleHouse | undefined => (ctx as { house?: SampleHouse } | undefined)?.house

const ownerRequest: ToolOwnerApproval["authorize"] = async (args, ctx, binding) => {
  const relationship = ctx?.relationshipAuthorization
  const actor = relationship?.actor
  const session = ctx?.currentSession
  if (!relationship?.requestId || !actor || session?.friendId !== actor.friendId || relationship.profileId !== SAMPLE_RELATIONSHIPS.owner) return { allowed: false, reason: "only the owner's own request can be approved" }
  const receipt = await Promise.resolve(relationship.authorizeTool("house_restart", args as Record<string, string>))
    .catch(() => ({ allowed: false as const, reason: "the owner's authority is unavailable" }))
  if (!receipt.allowed) return { allowed: false, reason: receipt.reason }
  const live = { friendId: actor.friendId, requestId: relationship.requestId, sessionEventId: actor.sessionEventId, sessionKey: session.key, profileVersion: receipt.profileVersion } as ApprovalOwnerBinding
  if (receipt.profileId !== relationship.profileId || (binding && !isDeepStrictEqual(live, { ...binding }))) return { allowed: false, reason: "the owner's request changed" }
  return { allowed: true, binding: live }
}

/** `house_restart` as a product that binds each approval to the owner's own request declares it: every approval hook core has. */
export const ownerRestartTool: ToolDefinition = {
  ...houseRestartTool,
  tool: { type: "function", function: { name: "house_restart", description: "Restart one thing in the house.", parameters: { type: "object", properties: { container: { type: "string" } }, required: ["container"], additionalProperties: false } } },
  ax: { ...houseRestartTool.ax!, effect: "consequential", confirm: "Restart <container>?" },
  standingGrant: async (_args, ctx) => houseOf(ctx)?.standing ?? null,
  ownerApproval: {
    authorize: ownerRequest,
    resolveTarget: async (args, ctx) => {
      const target = await houseOf(ctx)!.find(String(args.container))
      return target ? { ok: true, target } : { ok: false, reason: "nothing here has that name" }
    },
  },
  handler: async (args, ctx) => {
    await houseOf(ctx)?.beforeRestart?.()
    const current = ctx?.ownerApproval ? await ownerRequest(args, ctx, ctx.ownerApproval.ownerBinding) : { allowed: false as const, reason: "a restart needs the owner's approval" }
    return JSON.stringify(current.allowed ? await houseOf(ctx)!.restart(String(args.container)) : { ok: false, error: current.reason })
  },
  verifyApproved: (result) => {
    if ((JSON.parse(result) as { ok?: unknown }).ok !== true) throw new ApprovalExecutionFailedError("the restart did not happen")
  },
}

/** The sample product's tools with `ownerRestartTool` as its restart. */
export const ownerRestartTools: ProductTools = {
  definitions: [houseHostTool, houseStatusTool, ownerRestartTool, houseChoreTool],
  relationshipScoped: true,
  select: (input) => selectSampleTools(input).map((definition) => definition === houseRestartTool ? ownerRestartTool : definition),
}

/** An owner session that records nothing and has no host commands. */
export const sampleOwnerSession: ProductOwnerSession = {
  profileId: SAMPLE_RELATIONSHIPS.owner,
  collectToolReceipts: async (operation) => ({ result: await operation() }),
  groundedReply: (toolName, facts) => `${toolName}: ${JSON.stringify(facts)}`,
  hostApprovals: { toolName: houseHostTool.tool.function.name, start: () => null },
  control: () => ({ start: async () => undefined, stop: async () => undefined }),
}

export const sampleProduct: OuroProduct = {
  seamVersion: 1,
  id: "sample",
  version: "3.2.1",
  agents: ["caretaker", "old-caretaker"],
  hostExternalEventRoot: "/srv/sample/external-events",
  eventSources: {
    "house-health": { ready: async () => undefined },
    "house-watch": {
      ready: async () => undefined,
      privileged: [
        { eventType: "watch.protective_action", action: "downloads.pause", protective: true, failsafeNotice: "Downloads are paused to protect the account." },
        { eventType: "watch.observation", action: "watch.observe", protective: false, transitionId: /^(?:failing|stalled|unknown|recovered):\d{8}T\d{6}Z$/u },
      ],
    },
  },
  tools: { definitions: [houseHostTool, houseStatusTool, houseRestartTool, houseChoreTool], relationshipScoped: true, select: selectSampleTools },
  relationships: SAMPLE_RELATIONSHIPS,
  topLevelConfigKeys: ["houseApiKey"],
  status: { activeWorkSections: async ({ section, offset, limit }) => `sample status ${section ?? "all"} ${offset}+${limit}` },
  senses: {
    telegram: {
      needsMachineConfig: true,
      readiness: ({ runtime, machine }) => runtime.ok && machine.ok
        ? { configured: true, detail: "sample gateway" }
        : { configured: false, detail: "the sample gateway needs both configs" },
      ownerSession: async () => sampleOwnerSession,
      repairHint: () => "Agent-runnable: start the sample gateway.",
      ownerName: () => "Sam",
      personality: "caretaker personality",
      introduction: () => ({ name: "the Caretaker", from: "the Caretaker (Sam's house)", owner: "Sam", why: "it is about the house" }),
    },
  },
  a2a: { delegation: { notifyPrincipal: async () => undefined, tools: ["house_status", "house_chore"] }, escalation: true },
}

/**
 * The sample tools under a stricter rule: a household friend or an event turn gets only what the packaged profile lists,
 * whatever the turn's own list says.
 */
export const sampleToolsWithCeiling: NonNullable<OuroProduct["tools"]> = {
  ...sampleProduct.tools!,
  select: (input) => {
    const profileId = input.context.relationshipAuthorization?.profileId
    const offered = selectSampleTools(input)
    if (profileId !== SAMPLE_RELATIONSHIPS.household && profileId !== SAMPLE_RELATIONSHIPS.event) return offered
    const listed: readonly string[] = packagedProfiles.profiles[profileId].toolNames
    return offered.filter((definition) => listed.includes(definition.tool.function.name))
  },
}

/** The sample gateway holds the bot token, so a token in the agent's own config (even an empty one) means the sense isn't set up. */
export const tokenlessTelegram: Partial<OuroProduct> = {
  senses: { telegram: {
    ...sampleProduct.senses!.telegram!,
    readiness: ({ runtime, machine }) => runtime.ok && machine.ok
      && !Object.hasOwn(runtime.config, "telegramBotToken") && !Object.hasOwn(machine.config, "telegramBotToken")
      ? { configured: true, detail: "sample gateway" }
      : { configured: false, detail: "the sample gateway needs both configs, without a token" },
  } },
}

/** Runs each test in the calling file with the sample product loaded, as its image would. */
export function useSampleProduct(changes: Partial<OuroProduct> = {}): void {
  // Imported when the test starts, not with the file: a test file that mocks nerves/runtime has set its mock up by then.
  beforeEach(async () => {
    const { loadProduct } = await import("../../heart/product/active")
    loadProduct(SAMPLE_PRODUCT_PATH, () => ({ product: { ...sampleProduct, ...changes } }))
  })
  afterEach(async () => { (await import("../../heart/product/active")).loadProduct(undefined) })
}

/** Loads the sample product into the module graph the test is using now. Returns the unload for that same graph. */
export async function loadSampleProductNow(changes: Partial<OuroProduct> = {}): Promise<() => void> {
  const active = await import("../../heart/product/active")
  active.loadProduct(SAMPLE_PRODUCT_PATH, () => ({ product: { ...sampleProduct, ...changes } }))
  return () => { active.loadProduct(undefined) }
}
