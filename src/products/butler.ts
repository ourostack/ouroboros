import { butlerPackageRoot, butlerPackageVersion } from "./butler-package"
import { FIXED_USENET_SYSTEM_FAILSAFE } from "../senses/sanctuary-sab"
import * as path from "node:path"

import { BUTLER_AGENT_NAMES } from "../heart/butler-agent"
import { getAgentBundlesRoot, getAgentRoot } from "../heart/identity"
import { readSanctuaryAcceptanceMarker, runWithSanctuaryAcceptanceApproval, type SanctuaryAcceptanceMarker } from "../heart/daemon/sanctuary-acceptance-marker"
import { readSanctuaryHealthCursor, recordSanctuarySchedulerLivenessReceipt } from "../heart/daemon/sanctuary-scheduler-liveness"
import {
  prepareSanctuaryPackageManagedBundle,
  requireSanctuaryPackageManagementDecision,
  resolveSanctuaryPackageManagementActivation,
} from "../heart/daemon/sanctuary-package-management"
import { emitNervesEvent } from "../nerves/runtime"
import type { OuroProduct, ProductHabitRunInput, ProductRelationships, ProductRequiredToolCalls, ProductToolSelectionInput, ProductTurnContracts, ProductTurnContractsInput } from "../heart/product/types"
import type { ToolDefinition } from "../repertoire/tools-base"
import type { ButlerVisibilitySection } from "../repertoire/butler-status"
import { rootHostToolDefinition, selectRootHostTool } from "../repertoire/tools-sanctuary-host"
import { chatToolDefinitions } from "../repertoire/tools-chat"
import { houseCareToolDefinitions } from "../repertoire/tools-house-care"
import { readStewardPolicy } from "../heart/steward-policy"
import { stewardPolicyToolDefinition } from "../repertoire/tools-steward-policy"
import { unraidToolDefinitions } from "../repertoire/tools-unraid"
import { readOrCreateTelegramIdentityKey } from "../senses/telegram-identity-key"
import { DEFAULT_SANCTUARY_HOUSE, readSanctuaryHouse } from "../senses/sanctuary-house"
import { isManagedDockerCareIncidentBinding } from "../senses/sanctuary-full-visibility-contract"
import { presentSanctuaryDownloadCreditReply } from "../senses/sanctuary-download-credit-presentation"
import type { DaemonResponse } from "../heart/daemon/daemon"
import { butlerTelegramAcceptance } from "./butler-telegram-receipts"


/** The acceptance run that proves a cron fire reaches the health sweep (Unit 16f), when one is running. */
function cronFingerprintScenario(agent: string): SanctuaryAcceptanceMarker | null {
  const marker = readSanctuaryAcceptanceMarker(agent)
  return marker?.label === "unit-16f-cron-fingerprint" ? marker : null
}

/**
 * The house check on its schedule: sweep the house, and file what changed as `sanctuary-health` events, which wake the
 * Butler. During the cron-fingerprint acceptance run it also records the liveness receipt that proves the fire was the
 * scheduler's and did no paid work.
 */
// The Butler's runtime is loaded at its first use, not with the product: most processes on the image (each CLI command, the
// scheduler's poke) load the product and never need the runtime.
async function sanctuaryRuntime(): Promise<typeof import("../senses/sanctuary-runtime")> {
  return import("../senses/sanctuary-runtime")
}

async function runSanctuaryHealth(input: ProductHabitRunInput): Promise<DaemonResponse> {
  const schedulerScenario = cronFingerprintScenario(input.agent)
  const agentRoot = path.join(getAgentBundlesRoot(), `${input.agent}.ouro`)
  const before = schedulerScenario ? readSanctuaryHealthCursor(agentRoot) : null
  let providerInvocationCount = 0
  let privateTurnCount = 0
  // Loaded here, not with the product: only this habit needs it.
  const { runSanctuaryHealthHabit } = await import("../senses/sanctuary-health-runner")
  const result = await runSanctuaryHealthHabit(input.agent, {
    submitEvidence: input.submitExternalEvent,
    ...(schedulerScenario ? {
      acceptanceMetrics: {
        onPrivateTurnStart: () => { privateTurnCount += 1 },
        onProviderInvocation: () => { providerInvocationCount += 1 },
      },
    } : {}),
  })
  if (schedulerScenario) {
    const unavailable = "Sanctuary scheduler liveness supervisor provenance is unavailable"
    if (!before || !input.occurrenceId || !input.schedulerOrigin) throw new Error(unavailable)
    const supervisor = input.schedulerSnapshot()
    if (!supervisor) throw new Error(unavailable)
    recordSanctuarySchedulerLivenessReceipt({
      agentRoot,
      trigger: input.trigger,
      occurrenceId: input.occurrenceId,
      runnerId: input.runnerId,
      scenario: schedulerScenario,
      supervisor,
      before,
      providerInvocationCount,
      privateTurnCount,
      schedulerOrigin: input.schedulerOrigin,
      identityKey: readOrCreateTelegramIdentityKey(agentRoot),
    })
  }
  return result
}

export const BUTLER_RELATIONSHIPS = {
  owner: "sanctuary-owner",
  household: "sanctuary-household",
  event: "sanctuary-event",
  agentPeer: "sanctuary-agent-peer",
} as const satisfies ProductRelationships

/**
 * The tool calls the Butler's Telegram turns must make before they answer. The owner's questions about storage, stale
 * Docker care, full visibility, install state and version, and the household's media questions, each have a contract.
 * Everyone else's turns have none. The contract modules load at the turn, not with the
 * product, except full visibility's, which also holds `explainsCareRisk`.
 */
export async function butlerTurnContracts(input: ProductTurnContractsInput): Promise<ProductTurnContracts> {
  const owner = input.profileId === BUTLER_RELATIONSHIPS.owner
  if (!owner && input.profileId !== BUTLER_RELATIONSHIPS.household) return { contracts: [] }
  const [visibility, install, media, storage] = await Promise.all([
    import("../senses/sanctuary-full-visibility-contract"),
    import("../senses/sanctuary-install-state-contract"),
    import("../senses/sanctuary-media-catalog-contract"),
    import("../senses/sanctuary-storage-optimization-contract"),
  ])
  const tools = input.advertisedToolNames
  if (!owner) {
    const mediaCatalog = media.sanctuaryMediaCatalogRequiredToolCalls(input.userMessage, tools)
    return { contracts: mediaCatalog ? [mediaCatalog] : [] }
  }
  // Built in the order Telegram built them, so their obligation events log in the same order.
  const storageOptimization = storage.sanctuaryStorageOptimizationRequiredToolCalls(input.userMessage, tools)
  const staleDockerCare = visibility.sanctuaryStaleDockerCareRequiredToolCalls(input.activeCares, input.careEvidenceNow, tools)
  const fullVisibility = visibility.sanctuaryFullVisibilityRequiredToolCalls(input.userMessage, tools, () => staleDockerCare?.currentRiskClaims() ?? [])
  const contracts = [
    storageOptimization,
    fullVisibility,
    staleDockerCare,
    media.sanctuaryMediaCatalogRequiredToolCalls(input.userMessage, tools),
    install.sanctuaryInstallStateRequiredToolCalls(input.userMessage, tools),
    install.sanctuaryVersionQuestionRequiredToolCalls(input.userMessage, tools),
  ].filter((contract) => contract !== undefined) as ProductRequiredToolCalls[]
  return { contracts, ...(fullVisibility ? { emptyResponseFallback: fullVisibility.emptyResponseFallback } : {}) }
}

/** Core tools every relationship's menu starts from; the profile's own list narrows it. */
const BUTLER_RELATIONSHIP_BASE_TOOLS: ReadonlySet<string> = new Set([
  // The chat actions, which only the chat a turn came from offers.
  ...chatToolDefinitions.map((definition) => definition.tool.function.name),
  "external_event_disposition",
  "query_active_work",
  "save_friend_note",
  "telegram_contact_manage",
  "query_cares",
  "care_manage",
  "await_condition",
  "report_failure",
  "resolve_await",
  "cancel_await",
  "list_recent_attachments",
  "materialize_attachment",
  "describe_image",
  "send_message",
])

/**
 * Sanctuary tool names that the packaged owner profile authorizes but that are
 * supplied at runtime by the packaged `media` MCP server rather than by a native
 * definition. They resolve only when an MCP manager is attached to the turn, so
 * containment audits that select tools without one must exclude them before
 * comparing the profile against the resolved schema list.
 */
export const SANCTUARY_MCP_PROVIDED_TOOLS: ReadonlySet<string> = new Set([
  "media_search", "media_request", "media_request_status",
  "media_diagnose_and_fix", "media_chain_health", "media_play_or_resolve",
  "media_search_now", "media_queue", "media_blocklist_stalled", "media_episodes", "media_monitor", "media_watch_history", "media_indexer_search", "media_release_search", "media_release_grab", "media_blocklist", "media_manual_import", "media_quality_profile", "media_release_profile", "media_fill_missing",
])

/** Core tools only the owner and the agents trusted as family get. */
export const SANCTUARY_OWNER_ADDITIONS: ReadonlySet<string> = new Set([
  "shell", "shell_status", "shell_tail", "read_file", "write_file", "edit_file", "glob", "grep",
  "web_search", "search_facts", "consult_diary", "consult_notes", "get_friend_note",
  "session_summary", "query_session", "set_reasoning_effort", "restart_runtime", "revive_sense",
  "ls", "fetch_url", "note", "diary_write", "load_skill", "failure_reports", "let_go",
])

/** The bundle sync tools, granted to the Sanctuary owner alone. */
const BUTLER_OWNER_SYNC_TOOLS: ReadonlySet<string> = new Set(["bundle_push", "bundle_pull_rebase"])

/** The menu a relationship starts from: the house's tools and the core tools that role may use. Its profile's own tool list then narrows it. */
function relationshipMenu(input: ProductToolSelectionInput, profileId: string | undefined): readonly ToolDefinition[] {
  const owner = profileId === BUTLER_RELATIONSHIPS.owner
  // A trusted peer agent acting for the owner gets the owner's chat tool menu. Host execution and approval-gated routine
  // actions stay Telegram-owner-only: the host tool is only ever added on the Telegram channel, and the peer profile omits them.
  const ownerLike = owner || profileId === BUTLER_RELATIONSHIPS.agentPeer
  const core = (names: ReadonlySet<string>) => input.core.filter((definition) => names.has(definition.tool.function.name))
  // A friend gets only the Butler's own media server, and of it only what the profile lists;
  // mcp-write-guard keeps the family-only arguments to family.
  const friendMcp = profileId === BUTLER_RELATIONSHIPS.household
    ? input.mcp.filter((definition) => definition.mcpBinding?.server === "media" && definition.mcpBinding.source === "builtin") : []
  return [
    ...core(ownerLike ? new Set([...BUTLER_RELATIONSHIP_BASE_TOOLS, ...SANCTUARY_OWNER_ADDITIONS]) : BUTLER_RELATIONSHIP_BASE_TOOLS),
    ...unraidToolDefinitions, stewardPolicyToolDefinition, ...(ownerLike ? houseCareToolDefinitions : []),
    ...(owner ? core(BUTLER_OWNER_SYNC_TOOLS) : []),
    ...(ownerLike ? input.mcp : friendMcp),
  ]
}

/** The Butler's menu for a turn: a relationship's own, the root-host tool in the owner's Telegram chat, and house care on its own private turns. */
export function selectButlerTools(input: ProductToolSelectionInput): readonly ToolDefinition[] {
  // The Butler's own scheduled turns (the daily house-care await) carry no relationship, so they cannot take the owner profile's menu.
  if (!input.relationshipScoped) return input.channel === "inner" ? houseCareToolDefinitions : []
  const menu = relationshipMenu(input, input.context.relationshipAuthorization?.profileId)
  // Offered only when this turn carries the owner's current, verified request; selectRootHostTool says so.
  const hostTool = input.channel === "telegram" ? selectRootHostTool(input.context, input.providerCapabilities) : undefined
  return hostTool ? [...menu, hostTool] : menu
}

/**
 * The Butler, registered with the harness through the product seam. The Unraid image names this module in
 * /opt/ouro/container-runtime.json, so core loads it at runtime and never imports it. Each of the Butler's jobs gets its
 * slot here as it moves behind the seam (M3).
 */
export const product: OuroProduct = {
  seamVersion: 1,
  id: "butler",
  version: butlerPackageVersion(),
  agents: BUTLER_AGENT_NAMES,
  // J2: the packaged starter bundle is checked and migrated into the live bundle before anything starts.
  hostExternalEventRoot: "/mnt/user/appdata/ouro-butler/runtime/.ouro-cli/daemon/external-events",
  startup: (input) => {
    const decision = resolveSanctuaryPackageManagementActivation({ ...input, argv: [...input.argv], repoRoot: butlerPackageRoot(), runtimePackageVersion: butlerPackageVersion() })
    return {
      preflight: () => { requireSanctuaryPackageManagementDecision(decision) },
      prepareManagedBundle: () => { prepareSanctuaryPackageManagedBundle(decision) },
    }
  },
  // J5: events from the house check and the Usenet watch wake the Butler only once its machine credentials are complete.
  eventSources: {
    "sanctuary-health": { ready: async (agent) => { await (await sanctuaryRuntime()).ensureSanctuarySourceRuntimeReady(agent, "sanctuary-health") } },
    "sanctuary-usenet": {
      ready: async (agent) => { await (await sanctuaryRuntime()).ensureSanctuarySourceRuntimeReady(agent, "sanctuary-usenet") },
      // The host's Usenet watch may pause SABnzbd, or say how the news server is doing.
      privileged: [
        { eventType: "usenet.protective_action", action: "sabnzbd.pause", protective: true, failsafeNotice: FIXED_USENET_SYSTEM_FAILSAFE },
        { eventType: "usenet.health_observation", action: "usenet.observe", protective: false, transitionId: /^(?:auth-failed|stalled|recovered|indeterminate):\d{8}T\d{6}Z$/u },
      ],
    },
  },
  // J4: every turn gets the house runtime its tools read, and the answer gates the Butler opts in to.
  turnContext: async ({ agentName }) => (await sanctuaryRuntime()).createSanctuaryToolContext(agentName),
  // J3: the house's tools are the Butler's own, and remote and relationship turns get only the menu it gives that relationship.
  tools: {
    definitions: [rootHostToolDefinition, ...unraidToolDefinitions, stewardPolicyToolDefinition, ...houseCareToolDefinitions],
    relationshipScoped: true,
    select: selectButlerTools,
  },
  // J3: the profiles in the Butler's tool-profiles.json, by role. Live bundles and friend records carry these ids.
  relationships: BUTLER_RELATIONSHIPS,
  // J7: query_active_work adds the Butler's operational status. Loaded at the call: it reads Telegram's and the house's stores.
  explainsCareRisk: isManagedDockerCareIncidentBinding,
  standingPolicy: (agentRoot) => {
    const { version, desiredStates, routineActionGrants } = readStewardPolicy(agentRoot)
    return { version, keys: [...Object.keys(desiredStates), ...Object.keys(routineActionGrants)] }
  },
  status: {
    activeWorkSections: async ({ agentName, section, offset, limit }) => {
      const { formatButlerOperationalVisibility, readButlerOperationalVisibility } = await import("../repertoire/butler-status")
      return formatButlerOperationalVisibility(readButlerOperationalVisibility(getAgentRoot(), agentName), {
        section: section as ButlerVisibilitySection | undefined, offset, limit,
      })
    },
  },
  // J6: the Butler's Telegram holds no bot token. The root authority gateway holds it, so a token in the Butler's own config
  // is the misconfiguration, and both configs must be readable for the gateway to be validated at startup.
  // sanctuary-runtime.ts reads these from the top level of this machine's config.
  topLevelConfigKeys: ["unraidGraphqlUrl", "unraidReadApiKey", "unraidWriteApiKey", "sabnzbdApiKey"],
  senses: {
    telegram: {
      needsMachineConfig: true,
      readiness: ({ runtime, machine }) => runtime.ok && machine.ok
        && !Object.hasOwn(runtime.config, "telegramBotToken") && !Object.hasOwn(machine.config, "telegramBotToken")
        ? { configured: true, detail: "root authority transport; gateway validated at process startup" }
        : { configured: false, detail: "root authority migration requires available tokenless credential inventories" },
      // Loaded at the open, not with the product: it imports the Butler's runtime.
      openGateway: async (input) => (await import("./butler-telegram")).openButlerTelegramGateway(input),
      ownerSession: async () => (await import("./butler-telegram")).butlerOwnerSession,
      repairHint: () => "Agent-runnable: complete or recover the root authority migration; do not restore a resident Telegram token.",
      // The owner's name is the household's own (house/house.json); a household that hasn't named one gets "Owner".
      ownerName: (agentName) => {
        const { ownerName } = readSanctuaryHouse(getAgentRoot(agentName))
        return ownerName === DEFAULT_SANCTUARY_HOUSE.ownerName ? "Owner" : ownerName
      },
      personality: "household-butler personality",
      introduction: (agentName) => {
        const { ownerName } = readSanctuaryHouse(getAgentRoot(agentName))
        return { name: "the Butler", from: `the Butler (${ownerName}'s house server)`, owner: ownerName, why: "it is about the house, and the Butler reports to the owner" }
      },
      // "Why aren't my shows downloading?" gets the household's credit top-up reply, never the downloaders' internals.
      presentOwnerReply: (agentName, { request, text }) =>
        presentSanctuaryDownloadCreditReply(agentName, request === "why aren't my shows downloading?", text),
      // The owner's and the household's questions about the house must be answered from the house's tools, not from memory.
      turnContracts: butlerTurnContracts,
    },
  },
  // J8: the Butler takes delegated commands from peers the operator granted, each announced in the owner's own Telegram
  // chat before it runs (never through the owner route, never held), and files and confirms failure reports.
  a2a: {
    delegation: {
      notifyPrincipal: async (agentName, notice) => {
        const { sendTelegramDelegatedAuditNotice } = await import("../senses/telegram")
        await sendTelegramDelegatedAuditNotice(agentName, { ...notice, signal: AbortSignal.timeout(30_000) })
      },
      // Restarting a container and running a host command are left out: those need the owner himself.
      tools: [
        // See how the house is doing.
        "unraid_list_containers", "unraid_get_container_logs", "unraid_get_storage", "unraid_get_disks", "unraid_get_notifications", "unraid_get_system",
        "unraid_check_services", "sanctuary_get_media_optimization", "sanctuary_search_media_catalog", "sanctuary_get_install_state",
        "sanctuary_get_download_queue", "sanctuary_resume_download_queue", "house_sweep", "house_digest_send", "steward_policy_manage",
        // Media. The write guard holds a relayed command to a friend's rung, so none of these deletes a library file or changes a quality profile.
        // It may clear a dead download.
        "media_search", "media_request", "media_request_status", "media_diagnose_and_fix", "media_chain_health", "media_play_or_resolve", "media_search_now",
        "media_queue", "media_blocklist_stalled", "media_episodes", "media_monitor", "media_watch_history", "media_indexer_search", "media_release_search",
        "media_release_grab", "media_blocklist", "media_manual_import", "media_quality_profile", "media_release_profile", "media_fill_missing",
      ],
    },
    escalation: true,
  },
  // The Butler's live acceptance harness marks a run in its bundle; Telegram records the run's evidence while one is in progress.
  acceptance: {
    marker: (agentName) => readSanctuaryAcceptanceMarker(agentName),
    runApproved: (approval, operation) => runWithSanctuaryAcceptanceApproval(approval, operation),
    telegram: butlerTelegramAcceptance,
  },
  // J5: the house check runs in the daemon, and only Supercronic may fire it on its cron schedule.
  habits: {
    "sanctuary-health": {
      run: runSanctuaryHealth,
      requiresSchedulerAttestation: true,
      attestationScenario: (agent) => cronFingerprintScenario(agent)?.scenarioHandleDigest ?? null,
    },
  },
  evalHouse: async () => (await import("../eval/transport/synthetic-sanctuary")).syntheticSanctuaryHouse(),
}

emitNervesEvent({ component: "daemon", event: "daemon.butler_product_registered", message: "Butler product registered", meta: { agents: [...product.agents] } })
