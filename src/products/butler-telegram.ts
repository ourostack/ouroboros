import { createHash } from "node:crypto"

import type { PrivilegedProtectiveAction } from "../heart/external-events/router"
import type { ProductTelegramGateway, ProductTelegramGatewayInput } from "../heart/product/types"
import { readMachineRuntimeCredentialConfig, readRuntimeCredentialConfig } from "../heart/runtime-credentials"
import { emitNervesEvent } from "../nerves/runtime"
import { openSanctuaryResidentAuthority } from "../senses/sanctuary-authority-resident"
import { loadSanctuarySabApiKey } from "../senses/sanctuary-runtime"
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
