import semverValid from "semver/functions/valid"
import { emitNervesEvent } from "../../nerves/runtime"
import { readContainerRuntimePolicy } from "../daemon/container-runtime"
import type { TelegramTurnHouse } from "../../eval/transport/telegram-turn"
import type { ToolDefinition } from "../../repertoire/tools-base"
import type {
  ProductStandingPolicy,
  OuroProduct, ProductAcceptanceMarker, ProductTelegramAcceptance, ProductEventSource, ProductPrivilegedEventKind, ProductNotice, ProductIntroduction, ProductOwnerReply, ProductOwnerSession, ProductHabit, ProductSense, ProductSenseReadiness, ProductSenseReadinessInput, ProductSenses, ProductStatusInput, ProductTelegramGateway, ProductTelegramGatewayInput,
  ProductHiddenValue, ProductRelationshipRole, ProductToolCall, ProductToolSelectionInput, ProductTools, ProductTurnContracts, ProductTurnContractsInput, ProductTurnContext, ProductTurnContextInput,
} from "./types"

const RELATIONSHIP_ROLES: readonly ProductRelationshipRole[] = ["owner", "household", "event", "agentPeer"]

/** The seam version this harness runs. A product built for another stops the start. */
export const PRODUCT_SEAM_VERSION = 1

let active: OuroProduct | null = null
// Unit tests run on machines with no image, often with fs mocked; their setup sets this before any module loads, so a
// process that hasn't loaded a product answers as one with no image policy, without reading it.
const TEST_NO_IMAGE_PRODUCT = Symbol.for("ouro.test.noImageProduct")
// Whether this process has settled which product it runs: by an explicit load, or by the first productFor reading the image's policy.
let settled = false

function invalid(modulePath: string, problem: string): Error {
  emitNervesEvent({
    level: "error",
    component: "daemon",
    event: "daemon.product_load_error",
    message: "product module is invalid",
    meta: { modulePath, problem },
  })
  return new Error(`product module ${modulePath} is invalid: ${problem}. Rebuild the image so its product module exports a valid \`product\`.`)
}

function validProduct(value: unknown, modulePath: string): OuroProduct {
  const product = value && typeof value === "object" ? (value as { product?: unknown }).product : undefined
  if (!product || typeof product !== "object") throw invalid(modulePath, "it does not export `product`")
  const { seamVersion, id, version, agents } = product as Record<string, unknown>
  if (seamVersion !== PRODUCT_SEAM_VERSION) throw invalid(modulePath, `it is for seam version ${String(seamVersion)}, and this harness runs version ${PRODUCT_SEAM_VERSION}`)
  if (typeof id !== "string" || !/^[a-z][a-z0-9-]*$/u.test(id)) throw invalid(modulePath, "its id is not a lowercase name")
  if (version !== undefined && (typeof version !== "string" || semverValid(version) !== version)) throw invalid(modulePath, "its version is not a semantic version")
  if (!Array.isArray(agents) || agents.length === 0 || !agents.every((name) => typeof name === "string" && /^[a-z][a-z0-9-]*$/u.test(name))) {
    throw invalid(modulePath, "its agents are not a list of agent names")
  }
  if (new Set(agents).size !== agents.length) throw invalid(modulePath, "its agents list a name twice")
  const tools = (product as { tools?: { definitions?: unknown } }).tools
  if (tools !== undefined) {
    const definitions = tools?.definitions
    if (!Array.isArray(definitions)) throw invalid(modulePath, "its tools have no list of definitions")
    for (const definition of definitions as Array<{ tool?: { function?: { name?: unknown } }; ax?: { id?: unknown } } | null>) {
      const name = definition?.tool?.function?.name
      if (typeof name !== "string" || name.length === 0) throw invalid(modulePath, "one of its tools has no name")
      if (definition!.ax?.id !== `tool:${name}`) throw invalid(modulePath, `its tool ${name} has no Ouro AX card`)
    }
    const names = (definitions as Array<{ tool: { function: { name: string } } }>).map((definition) => definition.tool.function.name)
    if (new Set(names).size !== names.length) throw invalid(modulePath, "its tools list a name twice")
  }
  const { relationships, a2a } = product as { relationships?: Record<string, unknown> | null; a2a?: { delegation?: { tools?: unknown } } }
  if (relationships !== undefined) {
    const ids = RELATIONSHIP_ROLES.map((role) => relationships?.[role])
    if (!ids.every((id) => typeof id === "string" && id.trim().length > 0)) throw invalid(modulePath, `its relationships do not name a profile for each of ${RELATIONSHIP_ROLES.join(", ")}`)
    if (new Set(ids).size !== ids.length) throw invalid(modulePath, "its relationships give one profile two roles")
  }
  if (a2a?.delegation !== undefined && relationships === undefined) throw invalid(modulePath, "it takes delegated commands but its relationships do not say who the owner is")
  const relayed = a2a?.delegation?.tools
  if (relayed !== undefined && !(Array.isArray(relayed) && relayed.every((name) => typeof name === "string" && name.trim().length > 0))) throw invalid(modulePath, "the tools it lets a delegated command use are not a list of tool names")
  const privileged = Object.values((product as { eventSources?: Record<string, ProductEventSource> }).eventSources ?? {}).filter((source) => source.privileged !== undefined)
  // The container mounts one root-owned spool, so one source owns it.
  if (privileged.length > 1) throw invalid(modulePath, "it has more than one privileged event source")
  return product as OuroProduct
}

/**
 * Loads the product module the image names, and makes it the one `productFor` answers with. No path means no product:
 * on a Mac, in dev and in tests nothing loads, and core behaves as it always has. A module that fails to load or is
 * invalid stops the start.
 */
export function loadProduct(modulePath: string | undefined, load: (modulePath: string) => unknown = require): OuroProduct | null {
  active = null
  if (modulePath === undefined) {
    settled = true
    return null
  }
  // A module that fails stays unsettled, so every later productFor in this process fails the same way instead of answering null.
  settled = false
  let loaded: unknown
  try {
    loaded = load(modulePath)
  } catch (error) {
    throw invalid(modulePath, `it did not load (${error instanceof Error ? error.message : String(error)})`)
  }
  active = validProduct(loaded, modulePath)
  settled = true
  emitNervesEvent({
    component: "daemon",
    event: "daemon.product_loaded",
    message: "product module loaded",
    meta: { modulePath, id: active.id, agents: [...active.agents] },
  })
  return active
}

/**
 * Loads the product /opt/ouro/container-runtime.json names (`product`), or none when the file is absent or names none. The
 * daemon calls it first, so a broken product stops the start; every other process (each sense, the agent's own turns, the CLI)
 * settles it on its first `productFor`, so no child can run without the product its image names.
 */
export function loadImageProduct(options: { policyPath?: string; load?: (modulePath: string) => unknown } = {}): OuroProduct | null {
  const policy = readContainerRuntimePolicy(options.policyPath === undefined ? {} : { path: options.policyPath })
  return loadProduct(policy?.product, options.load)
}

function settle(): void {
  if (settled) return
  if ((globalThis as { [TEST_NO_IMAGE_PRODUCT]?: boolean })[TEST_NO_IMAGE_PRODUCT] === true) loadProduct(undefined)
  else loadImageProduct()
}

/** The loaded product when this agent (or a saved record's `agent`) is one of its names, else null. */
export function productFor(agentName: unknown): OuroProduct | null {
  settle()
  return active && typeof agentName === "string" && active.agents.includes(agentName) ? active : null
}

/** The one agent among `agents` that the product runs, or null when there is none or more than one. */
export function productAgentAmong(agents: readonly string[]): string | null {
  const owned = agents.filter((agent) => productFor(agent) !== null)
  return owned.length === 1 ? owned[0]! : null
}

/** The agent responsible for this machine's scheduled work. Never invent a recipient. */
export function schedulerAgentAmong(managed: readonly string[]): string | undefined {
  return productAgentAmong(managed) ?? managed[0]
}

/** The habit the product runs for this agent under this name, or null. Habit names come from bundle files, so only the product's own entries count. */
export function productHabit(agentName: string, habitName: string): ProductHabit | null {
  const habits = productFor(agentName)?.habits
  return habits && Object.hasOwn(habits, habitName) ? habits[habitName]! : null
}

/** The event source the product declares for this agent under this name, or null. Source names come from event records, so only the product's own entries count. */
export function productEventSource(agentName: string, source: string): ProductEventSource | null {
  const sources = productFor(agentName)?.eventSources
  return sources && Object.hasOwn(sources, source) ? sources[source]! : null
}

/** The event source only the root-owned spool may record for, and the events it may leave there, or null when no product here has one. Asked for the whole process: no caller may use the name, whichever agent it gives. */
export function productPrivilegedEventSource(): { source: string; kinds: readonly ProductPrivilegedEventKind[] } | null {
  settle()
  for (const [source, { privileged }] of Object.entries(active?.eventSources ?? {})) if (privileged) return { source, kinds: privileged }
  return null
}

/**
 * The product's part of this turn's tool context (J4), or nothing when the agent has no product or the product adds none.
 * A rejection from the product fails the turn. On a `tolerant` turn it runs without the product's part instead, and says so.
 */
export async function productTurnContext(input: ProductTurnContextInput, options: { tolerant?: boolean } = {}): Promise<ProductTurnContext> {
  const product = productFor(input.agentName)
  if (!product?.turnContext) return {}
  try {
    return await product.turnContext(input)
  } catch (error) {
    emitNervesEvent({
      level: options.tolerant ? "warn" : "error",
      component: "daemon",
      event: "daemon.product_hook_error",
      message: options.tolerant ? "the product's turn context failed, so this turn runs without it" : "the product's turn context failed, so the turn or sense start that asked for it fails",
      meta: { productId: product.id, hook: "turnContext", agent: input.agentName, channel: input.channel, reason: error instanceof Error ? error.message : String(error) },
    })
    if (options.tolerant) return {}
    throw error
  }
}

function hookFailed(product: OuroProduct, hook: string, agent: string, error: unknown, message: string): void {
  emitNervesEvent({
    level: "error",
    component: "daemon",
    event: "daemon.product_hook_error",
    message,
    meta: { productId: product.id, hook, agent, reason: error instanceof Error ? error.message : String(error) },
  })
}

/** The product's own test for an incident that is the whole reason for a Care's risk, or undefined when it has none. */
export function productExplainsCareRisk(agentName: string): OuroProduct["explainsCareRisk"] {
  return productFor(agentName)?.explainsCareRisk
}

/** The owner's standing policy for this agent, or null when its product has none. */
export function productStandingPolicy(agentName: string, agentRoot: string): ProductStandingPolicy | null {
  return productFor(agentName)?.standingPolicy?.(agentRoot) ?? null
}

/** The tools the product adds for this agent's turns (J3), or null when the agent has no product or the product adds none. */
export function productTools(agentName: unknown): ProductTools | null {
  return productFor(agentName)?.tools ?? null
}

/** The loaded product's own tool definitions, whichever agent asks: they are registered for the whole process, as core's are. */
export function productToolDefinitions(): readonly ToolDefinition[] {
  settle()
  return active?.tools?.definitions ?? []
}

/** The capability profile the loaded product gives this role (J3), or undefined when no product here gives people roles. Asked for the whole process, as friend records and profiles carry no agent name. */
export function relationshipProfileId(role: ProductRelationshipRole): string | undefined {
  settle()
  return active?.relationships?.[role]
}

/** The capability profile that holds this role, for a caller that can't go on without one. Throws when no product here gives people roles. */
export function requiredRelationshipProfileId(role: ProductRelationshipRole): string {
  const id = relationshipProfileId(role)
  if (id === undefined) throw new Error(`no product here says which capability profile is the ${role}'s; run this on the product's own image`)
  return id
}

/** Whether a capability profile holds this role. No profile holds one when the product gives none, so a missing product never makes anyone the owner. */
export function hasRelationshipRole(profileId: string | undefined, role: ProductRelationshipRole): boolean {
  return profileId !== undefined && relationshipProfileId(role) === profileId
}

/** Whether the loaded product gives this capability profile any role at all. */
export function isRelationshipProfile(profileId: string | undefined): boolean {
  return RELATIONSHIP_ROLES.some((role) => hasRelationshipRole(profileId, role))
}

/** The tools the product adds to this turn's menu (J3), or none. A throw from the product fails the selection. */
export function productToolSelection(agentName: string | undefined, input: ProductToolSelectionInput): readonly ToolDefinition[] {
  const product = productFor(agentName)
  if (!product?.tools?.select) return []
  try {
    return product.tools.select(input)
  } catch (error) {
    hookFailed(product, "tools.select", agentName!, error, "the product's tool selection failed, so the turn's tools can't be selected")
    throw error
  }
}

/** The saved values the product wants hidden from this agent's conversations; none when it names none. A throw holds the output back. */
export function productHiddenValues(agentName: string, homeOf: () => string): readonly ProductHiddenValue[] {
  const product = productFor(agentName)
  if (!product?.tools?.hiddenValues) return []
  try {
    return product.tools.hiddenValues({ agentName, agentRoot: homeOf() }).map(({ name, value }) => ({ name: String(name), value: String(value) }))
  } catch (error) {
    // Only the kind of error is logged: a parse error quotes the file, which holds the very values to hide.
    hookFailed(product, "tools.hiddenValues", agentName, error instanceof Error ? error.name : "not an Error", "the product's saved values couldn't be read, so a tool's output is held back")
    throw error
  }
}

/**
 * Lets the product look before a call this agent makes, and gives back what asks for its note after it. A throw costs only the
 * note. `hide` takes the saved keys out of the error, which can quote a file.
 */
export function productResultNote(agentName: string, homeOf: () => string, call: Pick<ProductToolCall, "name" | "args">, hide: (text: string) => string): () => string | undefined {
  const product = productFor(agentName)
  const quietly = <T>(ask: () => T): T | undefined => {
    try {
      return ask()
    } catch (error) {
      hookFailed(product!, "tools.resultNote", agentName, hide(error instanceof Error ? error.message : String(error)), "the product's note on a tool's result failed, so the agent gets the result without it")
      return undefined
    }
  }
  const only = <T>(kind: "function" | "string", value: T): T => {
    if (!value || typeof value === kind) return value
    // It may be a promise, and one that fails with nobody listening would end the process.
    void Promise.resolve(value).catch(() => undefined)
    throw new Error(`it gave back something other than a ${kind}`)
  }
  const after = quietly(() => only("function", product?.tools?.resultNote?.({ agentName, agentRoot: homeOf(), name: call.name, args: { ...call.args } })))
  return () => after && quietly(() => only("string", after()))
}

/** The sections the product adds to `query_active_work` for this agent (J7), or null when it adds none. A rejection fails the call. */
export async function productActiveWorkSections(input: ProductStatusInput): Promise<string | null> {
  const product = productFor(input.agentName)
  if (!product?.status) return null
  try {
    return await product.status.activeWorkSections(input)
  } catch (error) {
    hookFailed(product, "status.activeWorkSections", input.agentName, error, "the product's status sections failed, so query_active_work fails")
    throw error
  }
}

/**
 * How this agent's product announces a delegated command to its owner (J8), or null when the agent takes none. A rejection
 * refuses the command, as the A2A server does for any failed notice, and is logged as the product's.
 */
export function productDelegationNotifier(agentName: string): ((notice: ProductNotice) => Promise<void>) | null {
  const product = productFor(agentName)
  const delegation = product?.a2a?.delegation
  if (!delegation) return null
  return async (notice) => {
    try {
      await delegation.notifyPrincipal(agentName, notice)
    } catch (error) {
      hookFailed(product!, "a2a.delegation.notifyPrincipal", agentName, error, "the product's delegated-command notice failed, so the command is refused")
      throw error
    }
  }
}

/** The product's own tools a delegated command may use (J8). None unless it declares them, so a new tool is refused until it does. */
export function productDelegableTools(agentName: string): readonly string[] {
  return productFor(agentName)?.a2a?.delegation?.tools ?? []
}

/** How this agent's product runs one of core's senses (J6), or null when it runs it core's way. */
export function productSense(agentName: unknown, sense: keyof ProductSenses): ProductSense | null {
  return productFor(agentName)?.senses?.[sense] ?? null
}

/** The product's repair line for a sense that isn't set up (J6), or null when core gives it. A throw from the product fails the status. */
export function productSenseRepairHint(agentName: string, sense: keyof ProductSenses): string | null {
  const product = productFor(agentName)
  const own = product?.senses?.[sense]
  if (!own) return null
  try {
    return own.repairHint(agentName)
  } catch (error) {
    hookFailed(product!, "senses.repairHint", agentName, error, "the product's sense repair line failed, so the sense's status can't be read")
    throw error
  }
}

/** The product's judgement of whether a sense is set up (J6), or null when core judges it. A throw from the product fails the status. */
export function productSenseReadiness(agentName: string, sense: keyof ProductSenses, input: ProductSenseReadinessInput): ProductSenseReadiness | null {
  const product = productFor(agentName)
  const own = product?.senses?.[sense]
  if (!own) return null
  try {
    return own.readiness(input)
  } catch (error) {
    hookFailed(product!, "senses.readiness", agentName, error, "the product's sense readiness failed, so the sense's status can't be read")
    throw error
  }
}

/** The name a sense shows for the admitted owner (J6): the product's, or "Owner". A throw from the product fails the turn. */
export function productSenseOwnerName(agentName: string, sense: keyof ProductSenses): string {
  const product = productFor(agentName)
  const own = product?.senses?.[sense]?.ownerName
  if (!own) return "Owner"
  try {
    return own(agentName)
  } catch (error) {
    hookFailed(product!, "senses.ownerName", agentName, error, "the product's owner name failed, so the owner's turn fails")
    throw error
  }
}

/** How the agent introduces itself to the owner's primary agent (J6), or null when core does it. A throw stops the sense's start. */
export function productIntroduction(agentName: string): ProductIntroduction | null {
  const product = productFor(agentName)
  const own = product?.senses?.telegram?.introduction
  if (!own) return null
  try {
    return own(agentName)
  } catch (error) {
    hookFailed(product!, "senses.introduction", agentName, error, "the product's introduction failed, so the Telegram sense can't start")
    throw error
  }
}

/** The text the owner gets for a reply (J6): the product's presentation of it, or the reply unchanged. A throw fails the send. */
export function productSenseOwnerReply(agentName: string, sense: keyof ProductSenses, reply: ProductOwnerReply): string {
  const product = productFor(agentName)
  const own = product?.senses?.[sense]?.presentOwnerReply
  if (!own) return reply.text
  try {
    return own(agentName, reply)
  } catch (error) {
    hookFailed(product!, "senses.presentOwnerReply", agentName, error, "the product's reply presentation failed, so the reply isn't sent")
    throw error
  }
}

/** The personality the agent's Telegram prompt names. */
export function productTelegramPersonality(agentName: string): string {
  return productFor(agentName)?.senses?.telegram?.personality ?? "personality"
}

/** The config keys the agent's product reads by a bare name. */
export function productTopLevelConfigKeys(agentName: string): readonly string[] {
  return productFor(agentName)?.topLevelConfigKeys ?? []
}

/** The product's acceptance run in progress for this agent, or null (no product, or no run). A throw fails the caller. */
export function productAcceptanceMarker(agentName: string): ProductAcceptanceMarker | null {
  const product = productFor(agentName)
  const acceptance = product?.acceptance
  if (!acceptance) return null
  try {
    return acceptance.marker(agentName)
  } catch (error) {
    hookFailed(product!, "acceptance.marker", agentName, error, "the product's acceptance marker can't be read, so the caller fails")
    throw error
  }
}

/** How the product records its owner's Telegram turns in an acceptance run, or null. */
export function productTelegramAcceptance(agentName: string): ProductTelegramAcceptance | null {
  return productFor(agentName)?.acceptance?.telegram ?? null
}

/** The acceptance run's evidence fields for an event: its digest while a run is in progress, nothing otherwise. */
export function productAcceptanceEventMeta(agentName: string): { scenarioHandleDigest: string } | Record<string, never> {
  const marker = productAcceptanceMarker(agentName)
  return marker ? { scenarioHandleDigest: marker.scenarioHandleDigest } : {}
}

/** Runs an approved tool call bound to its approval inside the product's acceptance run; runs it plainly without a product. */
export function productRunAcceptanceApproved<T>(agentName: string, approval: { approvalId: string; argumentDigest: string }, operation: () => T): T {
  const acceptance = productFor(agentName)?.acceptance
  return acceptance ? acceptance.runApproved(approval, operation) : operation()
}

/** The tool calls a turn on the sense must make for the product's own agent (J6), or none. A throw from the product fails the turn. */
export async function productSenseTurnContracts(sense: keyof ProductSenses, input: ProductTurnContractsInput): Promise<ProductTurnContracts> {
  const product = productFor(input.agentName)
  const own = product?.senses?.[sense]?.turnContracts
  if (!own) return { contracts: [] }
  try {
    return await own(input)
  } catch (error) {
    hookFailed(product!, "senses.turnContracts", input.agentName, error, "the product's turn contracts failed, so the turn fails")
    throw error
  }
}

/** Whether the product opens this agent's Telegram through a gateway of its own (J6), so core never looks for a bot token. */
export function productOpensTelegramGateway(agentName: string): boolean {
  return productFor(agentName)?.senses?.telegram?.openGateway !== undefined
}

/** The product's Telegram gateway for this agent (J6), or null when it opens none. A rejection fails the sense's start. */
export async function productTelegramGateway(input: ProductTelegramGatewayInput): Promise<ProductTelegramGateway | null> {
  const product = productFor(input.agentName)
  const own = product?.senses?.telegram?.openGateway
  if (!own) return null
  try {
    return await own(input)
  } catch (error) {
    hookFailed(product!, "senses.openGateway", input.agentName, error, "the product's Telegram gateway can't be opened, so the sense doesn't start")
    throw error
  }
}

/** How the product's agent serves its owner on Telegram (J6), or null when it has no way of its own. A rejection fails the sense's start. */
export async function productTelegramOwnerSession(agentName: string): Promise<ProductOwnerSession | null> {
  const product = productFor(agentName)
  const own = product?.senses?.telegram?.ownerSession
  if (!own) return null
  try {
    return await own(agentName)
  } catch (error) {
    hookFailed(product!, "senses.ownerSession", agentName, error, "the product's owner session can't be built, so the sense doesn't start")
    throw error
  }
}

/** The fake house an eval turn of this agent runs in. Throws when its product has none, because a turn without one could reach a live host. */
export async function productEvalHouse(agentName: string): Promise<TelegramTurnHouse> {
  const product = productFor(agentName)
  if (!product?.evalHouse) throw new Error(`no product here has an eval house for ${agentName}, so its eval turn can't run`)
  return product.evalHouse()
}
