import { createHash } from "node:crypto"

import type { PrivilegedProtectiveAction } from "../heart/external-events/router"
import type { ProductHostApprovals, ProductOwnerSession, ProductTelegramGateway, ProductTelegramGatewayInput } from "../heart/product/types"
import { readMachineRuntimeCredentialConfig, readRuntimeCredentialConfig } from "../heart/runtime-credentials"
import { emitNervesEvent } from "../nerves/runtime"
import { authorizeRootHostContext, rootHostToolDefinition, type ButlerRootHost } from "../repertoire/tools-sanctuary-host"
import type { RootHostApprovalPort } from "./root-host-approval-port"
import { createRootHostApprovalRuntime } from "./root-host-approval-runtime"
import { openSanctuaryResidentAuthority } from "../senses/sanctuary-authority-resident"
import { renderSanctuaryGroundedResponse, sanctuaryGroundingDigest, type SanctuaryGroundingToolName } from "../senses/sanctuary-grounding"
import { createSanctuaryInteractiveControl } from "../senses/sanctuary-interactive-control"
import { loadSanctuarySabApiKey, runWithSanctuaryToolReceiptCollection, type SanctuaryToolReceiptObserver } from "../senses/sanctuary-runtime"
import { createSanctuarySabClient } from "../senses/sanctuary-sab"

export function createSabQueueProtectiveStateVerifier(options: {
  /** The Butler whose machine config holds the SABnzbd key. */
  agentName?: string
  loadApiKey?: () => Promise<string>
  fetch?: typeof fetch
  now?: () => string
} = {}): (action: PrivilegedProtectiveAction) => Promise<{ verified: boolean; reference: string }> {
  let client: ReturnType<typeof createSanctuarySabClient> | null = null
  return async (action) => {
    client ??= createSanctuarySabClient({ loadApiKey: options.loadApiKey ?? (() => loadSanctuarySabApiKey(options.agentName ?? "sanctuary")), fetch: options.fetch, now: options.now })
    const snapshot = await client.readQueue()
    const paused = snapshot.paused
    const digest = createHash("sha256").update(`sabnzbd.queue.paused=${String(paused)}`).digest("hex")
    const verified = action.action === "sabnzbd.pause" && paused && action.verification.verified && action.verification.digest === digest
    return { verified, reference: `sabnzbd.queue.paused:${digest}:${snapshot.observedAt}` }
  }
}

/** Opens the Butler's Telegram through the root authority gateway, whose published pins say which bot, owner and key to trust. */
export async function openButlerTelegramGateway({ agentName, waitForAuthority }: ProductTelegramGatewayInput): Promise<ProductTelegramGateway> {
  const runtime = readRuntimeCredentialConfig(agentName)
  const machine = readMachineRuntimeCredentialConfig(agentName)
  if (!runtime.ok || !machine.ok) throw new Error("Sanctuary Telegram credential inventory is unavailable; migration readback is required")
  let waiting = false
  for (;;) {
    try {
      const { credentials, authorityTransport } = openSanctuaryResidentAuthority(runtime.config, machine.config)
      return { credentials, authorityTransport, verifyProtectiveState: createSabQueueProtectiveStateVerifier({ agentName }) }
    } catch (error) {
      if (!waitForAuthority || (error as NodeJS.ErrnoException)?.code !== "ENOENT") throw error
      if (!waiting) {
        waiting = true
        emitNervesEvent({ level: "warn", component: "senses", event: "senses.sanctuary_gateway_waiting", message: "Telegram is unavailable while root gateway pins are not yet published", meta: { agentName } })
      }
      await new Promise((resolve) => setTimeout(resolve, 1000))
    }
  }
}

/** The Butler's owner on Telegram: receipts and replies from the house's own facts, and host commands through the root authority. */
export const butlerOwnerSession: ProductOwnerSession = {
  profileId: "sanctuary-owner",
  collectToolReceipts: (operation, receipts) => runWithSanctuaryToolReceiptCollection(operation, receipts as SanctuaryToolReceiptObserver),
  recover: async (context) => { await context.sanctuary?.recoverRoutineActions?.() },
  groundingDigest: (facts) => sanctuaryGroundingDigest(facts),
  groundedReply: (toolName, facts) => renderSanctuaryGroundedResponse(toolName as SanctuaryGroundingToolName, facts),
  hostApprovals: {
    toolName: rootHostToolDefinition.tool.function.name,
    start: ({ hostApproval, owner, noteCard, resolveContext, ...options }): ProductHostApprovals | null => {
      const gateway = hostApproval as RootHostApprovalPort
      if (gateway.pins.expectedBotId !== owner.botId || gateway.pins.expectedOwnerUserId !== owner.userId || gateway.pins.expectedOwnerChatId !== owner.chatId) return null
      // The runtime and the tool accept only a turn that holds this very port, so nothing outside this function makes one.
      const port: RootHostApprovalPort = {
        pins: gateway.pins,
        refresh: () => gateway.refresh(),
        isHealthy: () => gateway.isHealthy(),
        acceptsObservation: (metadata) => gateway.acceptsObservation(metadata),
        register: async (proposal) => {
          noteCard()
          return gateway.register(proposal)
        },
        status: (registration) => gateway.status(registration),
        execute: (correlation) => gateway.execute(correlation),
        callbackForUpdate: (update) => gateway.callbackForUpdate(update),
      }
      const runtime = createRootHostApprovalRuntime({
        ...options, port,
        resolveContext: async (binding) => ({ ...await resolveContext(binding), rootHost: { port } satisfies ButlerRootHost }),
      })
      return {
        coordinator: runtime.coordinator,
        handleUpdate: (update) => runtime.handleUpdate(update),
        recover: () => runtime.recover(),
        offer: async (context, observation) => {
          if (!await port.refresh()) return
          context.rootHost = { port, observation } satisfies ButlerRootHost
          try { await authorizeRootHostContext(context) }
          catch { delete context.rootHost }
        },
      }
    },
  },
  control: (options) => createSanctuaryInteractiveControl(options),
}
