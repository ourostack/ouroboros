import type { A2ATransport, A2AMessage as FriendsA2AMessage } from "@ouro.bot/friends/a2a-client"
import { emitNervesEvent } from "../nerves/runtime"
import { A2AHttpStatusError, A2ARpcError, postA2AMessageEnvelope } from "./client"

/** Failures that prove the request never reached the peer's agent. */
const NOT_SENT_CODES = new Set(["ECONNREFUSED", "ENOTFOUND", "EAI_AGAIN", "EHOSTUNREACH", "ENETUNREACH", "UND_ERR_CONNECT_TIMEOUT"])

function causeCodes(error: Error): string[] {
  const cause = error.cause as { code?: unknown; errors?: Array<{ code?: unknown }> } | undefined
  const codes = [cause?.code, ...(cause?.errors ?? []).map((inner) => inner.code)]
  return codes.filter((code): code is string => typeof code === "string")
}

/** Gateway answers that can come after the request reached the agent: a bad gateway after the agent failed mid-turn,
 * a gateway timeout, and Cloudflare's origin errors and timeouts. */
const MAY_HAVE_ARRIVED_STATUSES = new Set([502, 504, 520, 521, 522, 523, 524])

/** True when the direct attempt certainly did not reach the agent: a refused or unroutable connection, or a reply from
 * something other than the agent (a tunnel or proxy page, except a gateway answer that can follow a delivery). */
function certainlyNotArrived(error: unknown): boolean {
  if (error instanceof A2AHttpStatusError) return !error.deliveryUncertain && !MAY_HAVE_ARRIVED_STATUSES.has(error.status)
  /* v8 ignore next -- fetch only throws Error instances @preserve */
  if (!(error instanceof Error)) return false
  const codes = causeCodes(error)
  return codes.length > 0 && codes.every((code) => NOT_SENT_CODES.has(code))
}

/** The dependency seams for the harness A2A transport. */
export interface MakeA2ATransportInput {
  /** Injectable so tests never hit the network. */
  fetchImpl?: typeof fetch
  /** This agent's own card address, so a peer that refuses it can say which DID it has for that address. */
  senderCardUrl?: string
}

/** The peer could not be reached. `certainlyNotDelivered` is true when sending again cannot deliver it twice. */
export class A2AUnreachableError extends Error {
  readonly certainlyNotDelivered: boolean
  constructor(message: string, certainlyNotDelivered: boolean) {
    super(message)
    this.certainlyNotDelivered = certainlyNotDelivered
  }
}

/** The not-wired marker for rungs friends may name but the harness does not deliver on (a relay, the git mailbox). */
const NOT_WIRED = "A2A transport is not wired for this rung; the harness only delivers direct"

function describe(error: unknown): string {
  /* v8 ignore next -- fetch only throws Error instances @preserve */
  if (!(error instanceof Error)) return String(error)
  const code = (error.cause as { code?: unknown } | undefined)?.code
  return typeof code === "string" ? `${error.message} (${code})` : error.message
}

/**
 * Build the harness `A2ATransport` (the outbound seam friends' `sendShare` calls). The direct rung HTTP-POSTs the
 * sealed message to the peer's endpoint as a JSON-RPC `message/send`. A JSON-RPC answer, result or error, means the
 * peer was reached and decided. Anything else (a refused connection, a timeout, a tunnel or proxy page) means the
 * peer is not there, and an `A2AUnreachableError` says whether the message may have arrived anyway.
 */
export function makeA2ATransport(input: MakeA2ATransportInput = {}): A2ATransport {
  return {
    async send(target: { rung: "direct" | "relay" | "mailbox"; address: string }, message: FriendsA2AMessage): Promise<void> {
      if (target.rung !== "direct") {
        emitNervesEvent({
          component: "channels",
          event: "channel.a2a_transport_not_wired",
          message: "refused A2A transport over a rung the harness does not deliver on",
          meta: { rung: target.rung, address: target.address },
        })
        throw new Error(`${NOT_WIRED} (rung: ${target.rung})`)
      }
      emitNervesEvent({
        component: "channels",
        event: "channel.a2a_transport_direct_send",
        message: "delivering sealed A2A message over the direct rung",
        meta: { address: target.address },
      })
      try {
        await postA2AMessageEnvelope({
          endpointUrl: target.address,
          message: input.senderCardUrl ? { ...message, metadata: { senderCardUrl: input.senderCardUrl } } as FriendsA2AMessage : message,
          ...(input.fetchImpl ? { fetchImpl: input.fetchImpl } : {}),
        })
      } catch (error) {
        if (error instanceof A2ARpcError) throw error
        const certainlyNotDelivered = certainlyNotArrived(error)
        throw new A2AUnreachableError(`${describe(error)}; ${certainlyNotDelivered ? "it was not delivered" : "it may not have been delivered"}`, certainlyNotDelivered)
      }
    },
  }
}
