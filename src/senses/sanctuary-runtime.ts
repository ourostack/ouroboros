import * as fs from "node:fs"
import * as path from "node:path"
import { createHash, randomUUID } from "node:crypto"
import { AsyncLocalStorage } from "node:async_hooks"

import { getAgentBundlesRoot, getAgentRoot } from "../heart/identity"
import { isButlerAgent } from "../heart/butler-agent"
import { inspectSanctuaryPackageManagedBundle } from "../heart/daemon/sanctuary-bundle-migration"
import { resolveSanctuaryPackageManagedRoots } from "../heart/daemon/sanctuary-package-management"
import { loadOrCreateMachineIdentity } from "../heart/machine-identity"
import { readMachineRuntimeCredentialConfig, refreshMachineRuntimeCredentialConfig } from "../heart/runtime-credentials"
import { createApprovedUnraidRestartExecutor, type UnraidRestartAttempt } from "../repertoire/unraid-restart"
import { annotateContainers, serviceContainers } from "../repertoire/sanctuary-container-policy"
import { consumeRoutineActionGrant, readStewardPolicy, recoverRoutineActionReceipts, transitionRoutineActionReceipt, withRoutineActionAttempt, withStewardPolicyLease } from "../heart/steward-policy"
import { UnraidClient } from "../repertoire/unraid-client"
import { createUnraidReadTools } from "../repertoire/tools-unraid"
import type { ToolContext } from "../repertoire/tools-base"
import { emitNervesEvent } from "../nerves/runtime"
import { readSanctuaryAcceptanceApproval, readSanctuaryAcceptanceMarker, sanctuaryAcceptanceEventMeta } from "../heart/daemon/sanctuary-acceptance-marker"
import { projectSanctuaryGrounding, sanctuaryGroundingDigest, type SanctuaryToolGrounding } from "./sanctuary-grounding"
import { probeSanctuaryEndpoint } from "./sanctuary-health"
import { readSanctuaryHouse } from "./sanctuary-house"
import { addHouseVocabulary, type WorkLookups } from "../heart/source-grounding"
import { createSanctuarySabClient, sanctuarySabReadUnavailableCode } from "./sanctuary-sab"
import { createSanctuaryMediaOptimizationClient } from "./sanctuary-media-optimization"
import { butlerPackageRoot, butlerPackageVersion } from "../products/butler-package"

const sanctuaryToolReceipts = new AsyncLocalStorage<string[]>()
const sanctuaryToolGroundings = new AsyncLocalStorage<SanctuaryToolGrounding[]>()
const acceptanceLedgerTails = new Map<string, Promise<void>>()

export type SanctuaryExternalEventSource = "sanctuary-health" | "sanctuary-usenet"

function isSanctuaryExternalEventSource(source: string): source is SanctuaryExternalEventSource {
  return source === "sanctuary-health" || source === "sanctuary-usenet"
}

export interface SanctuaryToolReceiptObserver { toolResultDigests: string[]; toolGroundings?: SanctuaryToolGrounding[] }

export async function runWithSanctuaryToolReceiptCollection<T>(operation: () => Promise<T>, observer?: SanctuaryToolReceiptObserver): Promise<{ result: T; toolResultDigests: string[]; toolGroundings?: SanctuaryToolGrounding[] }> {
  const digests = observer?.toolResultDigests ?? []
  const groundings = observer?.toolGroundings ?? []
  const result = await sanctuaryToolReceipts.run(digests, () => sanctuaryToolGroundings.run(groundings, operation))
  return { result, toolResultDigests: [...digests], ...(groundings.length > 0 ? { toolGroundings: structuredClone(groundings) } : {}) }
}

function collectToolResult(result: unknown, toolName?: string): { resultDigest: string; groundingDigest?: string; sourceIdentityDigest?: string; observedAt?: string } {
  const digest = createHash("sha256").update(JSON.stringify(result)).digest("hex")
  sanctuaryToolReceipts.getStore()?.push(digest)
  let facts: Record<string, unknown> | null = null
  try { facts = toolName ? projectSanctuaryGrounding(toolName, result) : null } catch { /* validated tool adapters own malformed-result failure */ }
  if (!facts || (toolName !== "unraid_get_system" && toolName !== "unraid_get_storage")) return { resultDigest: digest }
  const groundingDigest = sanctuaryGroundingDigest(facts)
  const envelope = result as { data?: { sourceIdentityDigest?: unknown } }
  const sourceIdentityDigest = envelope?.data?.sourceIdentityDigest
  if (typeof sourceIdentityDigest !== "string" || !/^[0-9a-f]{64}$/u.test(sourceIdentityDigest)) throw new Error("Sanctuary grounding source identity is invalid")
  const verifiedSourceIdentityDigest = sourceIdentityDigest
  const observedAt = new Date().toISOString()
  sanctuaryToolGroundings.getStore()?.push({ toolName, resultDigest: digest, groundingDigest, sourceIdentityDigest: verifiedSourceIdentityDigest, observedAt, facts })
  return { resultDigest: digest, groundingDigest, sourceIdentityDigest: verifiedSourceIdentityDigest, observedAt }
}

function machineConfig(agentName: string): Record<string, unknown> {
  const result = readMachineRuntimeCredentialConfig(agentName)
  if (!result.ok) throw new Error(`Sanctuary machine runtime config is ${result.reason}`)
  return result.config
}

function required(config: Record<string, unknown>, field: string): string {
  const value = config[field]
  if (typeof value !== "string" || value.trim().length === 0) throw new Error(`Sanctuary ${field} is missing`)
  return value.trim()
}

export async function loadSanctuarySabApiKey(agentName: string): Promise<string> {
  return required(machineConfig(agentName), "sabnzbdApiKey")
}

function requiredObject(config: Record<string, unknown>, field: string): Record<string, unknown> {
  const value = config[field]
  if (!value || typeof value !== "object" || Array.isArray(value)) throw new Error(`Sanctuary ${field} is missing`)
  return value as Record<string, unknown>
}

function requiredPair(config: Record<string, unknown>, field: string): [string, string] {
  const values = required(config, field).split(",").map((value) => value.trim())
  if (values.length !== 2 || new Set(values).size !== 2 || values.some((value) => value.length === 0)) throw new Error(`Sanctuary ${field} must contain exactly two unique IDs`)
  return [values[0]!, values[1]!]
}

const JELLYFIN_DEVICE_ID = /^[a-z0-9][a-z0-9-]{2,127}$/u

/** The Jellyfin device id the restricted user is pinned to: the house's Butler name as a slug, plus "-sanctuary". */
export function sanctuaryJellyfinDeviceId(butlerName: string): string {
  const slug = butlerName.normalize("NFKD").replace(/\p{M}+/gu, "").toLowerCase()
    .replace(/[^a-z0-9]+/gu, "-").replace(/^-+|-+$/gu, "").slice(0, 118).replace(/-+$/u, "")
  return `${slug || "the-butler"}-sanctuary`
}

/** An explicit `jellyfin.deviceId` in machine config wins, so the pin never depends on the house name alone. */
function jellyfinDeviceId(jellyfin: Record<string, unknown>, butlerName: string): string {
  const explicit = jellyfin.deviceId
  if (typeof explicit === "string" && JELLYFIN_DEVICE_ID.test(explicit)) return explicit
  return sanctuaryJellyfinDeviceId(butlerName)
}

function optionalJellyfin(config: Record<string, unknown>, butlerName: string) {
  if (config.jellyfin === undefined) return {}
  const jellyfin = requiredObject(config, "jellyfin")
  return {
    jellyfinDeviceId: jellyfinDeviceId(jellyfin, butlerName),
    jellyfinUserId: required(jellyfin, "userId"),
    jellyfinAccessToken: required(jellyfin, "accessToken"),
    jellyfinFolderIds: requiredPair(jellyfin, "folderIds"),
  }
}

function readinessMissing(agentName: string, field: string): Error {
  return new Error(`[human-required] Sanctuary ${field} is missing; run ouro connect --agent ${agentName} to attach the required machine credential.`)
}

function readinessRequired(config: Record<string, unknown>, agentName: string, field: string, label = field): string {
  const value = config[field]
  if (typeof value !== "string" || value.trim().length === 0) throw readinessMissing(agentName, label)
  return value.trim()
}

function validateSanctuarySourceRuntime(agentName: string, source: SanctuaryExternalEventSource, config: Record<string, unknown>): void {
  readinessRequired(config, agentName, "unraidGraphqlUrl")
  readinessRequired(config, agentName, "unraidReadApiKey")
  if (config.jellyfin !== undefined) {
    if (!config.jellyfin || typeof config.jellyfin !== "object" || Array.isArray(config.jellyfin)) throw readinessMissing(agentName, "jellyfin")
    const jellyfin = config.jellyfin as Record<string, unknown>
    readinessRequired(jellyfin, agentName, "userId", "jellyfin.userId")
    readinessRequired(jellyfin, agentName, "accessToken", "jellyfin.accessToken")
    const folderIds = readinessRequired(jellyfin, agentName, "folderIds", "jellyfin.folderIds").split(",").map((value) => value.trim())
    if (folderIds.length !== 2 || new Set(folderIds).size !== 2 || folderIds.some((value) => value.length === 0)) throw readinessMissing(agentName, "jellyfin.folderIds")
  }
  if (source === "sanctuary-usenet") readinessRequired(config, agentName, "sabnzbdApiKey")
}

export async function ensureSanctuarySourceRuntimeReady(agentName: string, source: string): Promise<void> {
  if (!isSanctuaryExternalEventSource(source)) return
  let current = readMachineRuntimeCredentialConfig(agentName)
  if (!current.ok) {
    const machine = loadOrCreateMachineIdentity()
    current = await refreshMachineRuntimeCredentialConfig(agentName, machine.machineId, { preserveCachedOnFailure: true })
  }
  if (!current.ok) {
    throw new Error(`[agent-runnable] Sanctuary machine runtime credentials are unavailable; retry the machine credential refresh for agent ${agentName} after its vault is unlocked.`)
  }
  validateSanctuarySourceRuntime(agentName, source, current.config)
}

function persistAttempt(filePath: string, attempt: UnraidRestartAttempt): void {
  fs.mkdirSync(path.dirname(filePath), { recursive: true })
  const temporary = `${filePath}.tmp-${process.pid}-${randomUUID()}`
  fs.writeFileSync(temporary, `${JSON.stringify(attempt)}\n`, { mode: 0o600 })
  fs.renameSync(temporary, filePath)
}

async function appendAcceptanceAttempt(agentRoot: string, attempt: UnraidRestartAttempt): Promise<void> {
  if (!attempt.scenarioHandleDigest) return
  const filePath = path.join(agentRoot, "state", "acceptance", "restart-attempts.ndjson")
  const previous = acceptanceLedgerTails.get(filePath) ?? Promise.resolve()
  const current = previous.catch(() => undefined).then(() => {
    fs.mkdirSync(path.dirname(filePath), { recursive: true, mode: 0o700 })
    let existing: string[] = []
    try {
      if (fs.statSync(filePath).size > 4 * 1024 * 1024) throw new Error("restart ledger exceeds its bound")
      existing = fs.readFileSync(filePath, "utf8").split("\n").filter(Boolean)
      if (existing.length > 500 || existing.some((line) => Buffer.byteLength(line) > 8 * 1024)) throw new Error("restart ledger rows exceed their bound")
      for (const line of existing) {
        const value = JSON.parse(line) as Partial<UnraidRestartAttempt>
        if (!value || typeof value !== "object" || !value.container || typeof value.container.id !== "string" || !value.container.id || value.container.id.length > 128
          || typeof value.container.name !== "string" || !value.container.name || value.container.name.length > 128
          || !["attempt_not_started", "attempting", "succeeded", "attempted_or_indeterminate"].includes(String(value.state))
          || typeof value.observedAt !== "string" || !Number.isFinite(Date.parse(value.observedAt)) || new Date(Date.parse(value.observedAt)).toISOString() !== value.observedAt
          || !/^[0-9a-f]{64}$/u.test(String(value.actionDigest)) || !/^[0-9a-f]{64}$/u.test(String(value.argumentDigest))
          || !/^[0-9a-f]{64}$/u.test(String(value.scenarioHandleDigest)) || typeof value.approvalId !== "string" || !value.approvalId || value.approvalId.length > 128
          || typeof value.attemptId !== "string" || !value.attemptId || value.attemptId.length > 128 || typeof value.mutationAcknowledged !== "boolean"
          || (value.afterState !== null && (typeof value.afterState !== "string" || value.afterState.length > 64))) throw new Error("restart ledger row is invalid")
      }
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw new Error("Sanctuary acceptance restart ledger is corrupt", { cause: error })
    }
    const entries = [...existing, JSON.stringify(attempt)].slice(-500)
    const temporary = `${filePath}.tmp-${process.pid}-${randomUUID()}`
    fs.writeFileSync(temporary, `${entries.join("\n")}\n`, { encoding: "utf8", mode: 0o600, flag: "wx" })
    const handle = fs.openSync(temporary, "r")
    try { fs.fsyncSync(handle) } finally { fs.closeSync(handle) }
    fs.renameSync(temporary, filePath)
    fs.chmodSync(filePath, 0o600)
    const directory = fs.openSync(path.dirname(filePath), "r")
    try { fs.fsyncSync(directory) } finally { fs.closeSync(directory) }
  })
  acceptanceLedgerTails.set(filePath, current)
  try { await current } finally { if (acceptanceLedgerTails.get(filePath) === current) acceptanceLedgerTails.delete(filePath) }
}

/**
 * steward.json is agent state, and the container annotation built from it is advisory: the restart path reads the policy itself under its own lease.
 * A busy read is retried once, then the last good policy this process saw is used; with neither, the list is returned unannotated.
 */
const lastGoodPolicy = new Map<string, ReturnType<typeof readStewardPolicy>>()
function currentStewardPolicy(agentRoot: string): ReturnType<typeof readStewardPolicy> | null {
  for (let attempt = 0; attempt < 2; attempt += 1) {
    try {
      const policy = readStewardPolicy(agentRoot)
      lastGoodPolicy.set(agentRoot, policy)
      return policy
    } catch { /* busy or unreadable: retry once, then fall back */ }
  }
  return lastGoodPolicy.get(agentRoot) ?? null
}

/** How the Butler looks a book, show or film up besides the web: the media catalog's tools and the `books` command. */
export const BUTLER_WORK_LOOKUPS: WorkLookups = Object.freeze({
  tools: Object.freeze(["media_search", "media_episodes"]),
  command: /^books\s+(?:get|search|series|library\s+(?:find|search))\b/,
})

/** The Sanctuary profile opts in to the settle-time checks: replies about a work are held to what the turn looked up, "on the shelf" to what a library lookup found, and a brevity request is honored. */
export const SANCTUARY_ANSWER_GATES = { sourceGrounding: BUTLER_WORK_LOOKUPS, brevity: true } as const

export function createSanctuaryToolContext(agentName: string): Pick<ToolContext, "agentRoot" | "sanctuary" | "answerGates"> {
  emitNervesEvent({
    component: "senses",
    event: "senses.sanctuary_runtime_create",
    message: "creating typed Sanctuary tool context",
    meta: { agentName },
  })
  const agentRoot = getAgentRoot(agentName)
  const startupHouse = readSanctuaryHouse(agentRoot)
  addHouseVocabulary([startupHouse.ownerName, startupHouse.butlerName, startupHouse.householdName])
  const initial = machineConfig(agentName)
  const endpoint = required(initial, "unraidGraphqlUrl")
  const readClient = new UnraidClient({ endpoint, apiKey: required(initial, "unraidReadApiKey") })
  const reads = createUnraidReadTools(readClient)
  const sab = createSanctuarySabClient({ loadApiKey: () => loadSanctuarySabApiKey(agentName) })
  const mediaOptimization = createSanctuaryMediaOptimizationClient(optionalJellyfin(initial, startupHouse.butlerName))
  const acceptanceRead = <TArgs extends unknown[], TResult>(toolName: string, read: (...args: TArgs) => Promise<TResult>) => async (...args: TArgs): Promise<TResult> => {
    try {
      const result = await read(...args)
      const receipt = collectToolResult(result, toolName)
      const semantic = result && typeof result === "object" && "ok" in result ? result as { ok?: unknown; error?: { code?: unknown } } : null
      if (semantic?.ok === false) {
        emitNervesEvent({ level: "error", component: "senses", event: "senses.sanctuary_read_receipt_error", message: "Sanctuary live read returned a semantic failure", meta: { toolName, success: false, semanticCode: typeof semantic.error?.code === "string" ? semantic.error.code : "unknown", ...receipt, ...sanctuaryAcceptanceEventMeta(agentName) } })
      } else {
        emitNervesEvent({ component: "senses", event: "senses.sanctuary_read_receipt", message: "Sanctuary live read completed", meta: { toolName, success: true, ...receipt, ...sanctuaryAcceptanceEventMeta(agentName) } })
      }
      return result
    } catch (error) {
      emitNervesEvent({ level: "error", component: "senses", event: "senses.sanctuary_read_receipt_error", message: "Sanctuary live read failed", meta: { toolName, success: false, category: error instanceof Error ? error.name : "unknown", ...sanctuaryAcceptanceEventMeta(agentName) } })
      throw error
    }
  }
  const restart = createApprovedUnraidRestartExecutor({
    endpoint,
    listContainers: reads.listContainers,
    loadWriteApiKey: async () => required(machineConfig(agentName), "unraidWriteApiKey"),
    persistAttempt: async (attempt) => {
      persistAttempt(path.join(agentRoot, "state", "approvals", "unraid-restart-attempt.json"), attempt)
      await appendAcceptanceAttempt(agentRoot, attempt)
    },
    acceptanceScenarioHandleDigest: () => readSanctuaryAcceptanceMarker(agentName)?.scenarioHandleDigest,
    acceptanceApproval: readSanctuaryAcceptanceApproval,
    reserveRoutineAction: (input) => consumeRoutineActionGrant(agentRoot, input),
    transitionRoutineAction: (input) => transitionRoutineActionReceipt(agentRoot, input),
    withRoutineActionAttempt: (reservation, validate, attempt) => withRoutineActionAttempt(agentRoot, reservation, validate, attempt),
    withApprovalPolicyLease: (operation) => withStewardPolicyLease(agentRoot, operation),
  })
  return {
    agentRoot,
    answerGates: SANCTUARY_ANSWER_GATES,
    sanctuary: {
      // The model-facing list carries the steward policy's desired state beside docker's: a container kept stopped on purpose is not a fault. The restart path reads the plain list.
      listContainers: acceptanceRead("unraid_list_containers", async (signal?: AbortSignal) => annotateContainers(signal ? await reads.listContainers(signal) : await reads.listContainers(), currentStewardPolicy(agentRoot), Date.now(), serviceContainers(readSanctuaryHouse(agentRoot)))),
      getContainerLogs: acceptanceRead("unraid_get_container_logs", reads.getContainerLogs),
      getStorage: acceptanceRead("unraid_get_storage", reads.getStorage),
      getDisks: acceptanceRead("unraid_get_disks", reads.getDisks),
      getNotifications: acceptanceRead("unraid_get_notifications", reads.getNotifications),
      getSystem: acceptanceRead("unraid_get_system", reads.getSystem),
      getInstallState: acceptanceRead("sanctuary_get_install_state", async () => inspectSanctuaryPackageManagedBundle({
        ...resolveSanctuaryPackageManagedRoots({ repoRoot: butlerPackageRoot(), bundlesRoot: getAgentBundlesRoot(), ...(isButlerAgent(agentName) ? { agent: agentName } : {}) }),
        runtimePackageVersion: butlerPackageVersion(),
      })),
      checkServices: acceptanceRead("unraid_check_services", async () => {
        const house = readSanctuaryHouse(agentRoot)
        const containersByService = serviceContainers(house)
        const services = await Promise.all(house.publicEndpoints.map(async ({ name, url }) => {
          const container = containersByService[name.charAt(0).toUpperCase() + name.slice(1)]
          return { name, ...(container ? { container } : {}), ...await probeSanctuaryEndpoint(url) }
        }))
        return { ok: true, data: { observedAt: new Date().toISOString(), services, degraded: services.some((service) => !service.ok) } }
      }),
      getDownloadQueue: acceptanceRead("sanctuary_get_download_queue", async () => {
        try { return await sab.readQueue() } catch (error) {
          const code = sanctuarySabReadUnavailableCode(error)
          if (code) return { ok: false, error: { code }, observedAt: new Date().toISOString() }
          throw error
        }
      }),
      getMediaOptimization: acceptanceRead("sanctuary_get_media_optimization", mediaOptimization.read),
      searchMediaCatalog: acceptanceRead("sanctuary_search_media_catalog", mediaOptimization.readCatalog),
      resumeDownloadQueue: async () => {
        try {
          const result = await sab.resumeQueue()
          collectToolResult(result)
          emitNervesEvent({ component: "senses", event: "senses.sanctuary_download_resume_receipt", message: "Sanctuary download queue resume completed", meta: { changed: result.changed, verified: result.verified, receiptDigest: result.receiptDigest } })
          return { ok: true, data: result }
        } catch (error) {
          emitNervesEvent({ level: "error", component: "senses", event: "senses.sanctuary_download_resume_error", message: "Sanctuary download queue resume failed", meta: { category: error instanceof Error ? error.name : "unknown" } })
          throw error
        }
      },
      restartContainer: async (args, execution) => {
        const result = execution ? await restart(args, execution) : await restart(args)
        collectToolResult(result)
        return result
      },
      recoverRoutineActions: () => recoverRoutineActionReceipts(agentRoot, {
        observeTarget: async (target) => {
          const observed = await reads.listContainers()
          if (!observed.ok) throw new Error(observed.error.message)
          const matches = observed.data.containers.filter((container) => container.id === target.id && container.name === target.name)
          if (matches.length !== 1) return { ...target, state: "unknown" }
          return { id: matches[0]!.id, name: matches[0]!.name, state: matches[0]!.state }
        },
      }),
    },
  }
}
