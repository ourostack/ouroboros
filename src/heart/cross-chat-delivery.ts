import type { PendingMessage } from "../mind/pending"
import type { Channel } from "@ouro.bot/friends"
import { isTrustedLevel, type TrustLevel } from "@ouro.bot/friends/types"
import { emitNervesEvent } from "../nerves/runtime"

export type CrossChatDeliveryIntent = "generic_outreach" | "explicit_cross_chat"

export interface CrossChatDeliveryRequest {
  friendId: string
  channel: string
  key: string
  content: string
  requestId?: string
  /** Stable identity for retry-safe direct delivery of one durable return. */
  deliveryId?: string
  /** "asked_owner": the content is a question for the owner, so an owner-notice deliverer addresses the owner directly. */
  noticeKind?: "asked_owner"
  intent: CrossChatDeliveryIntent
  authorizingSession?: {
    friendId: string
    channel: string
    key: string
    trustLevel?: TrustLevel
  }
}

/** Settled, but nothing was sent this time: this chat already has the words, a guard kept them back, or they wait while notices are paused. `detail` says why. */
export type CrossChatNotSent = "repeated" | "withheld" | "paused"

/** Where an owner notice ended up: the owner's own chat, the owner's main agent, waiting to go to either, or nowhere. */
export type OwnerReach = "owner" | "main_agent" | "held" | "dropped"

export interface CrossChatDeliveryResult {
  status: "delivered_now" | "queued_for_later" | "blocked" | "failed"
  detail: string
  rawStatus?: CrossChatDirectDeliveryResult["status"] | "queued_for_later"
  notSent?: CrossChatNotSent
  /** Set for an owner notice, which counts as handed over even while the owner doesn't have it. */
  reached?: OwnerReach
}

export interface CrossChatDirectDeliveryResult {
  /** "forwarded": handed to the machine that runs the channel, which sends it; nothing is queued here. */
  status: "delivered_now" | "unavailable" | "blocked" | "failed" | "forwarded"
  detail: string
  notSent?: CrossChatNotSent
  reached?: OwnerReach
}

export interface CrossChatDeliveryDeps {
  agentName: string
  queuePending: (message: PendingMessage) => void
  deliverers?: Partial<Record<Channel, (request: CrossChatDeliveryRequest) => Promise<CrossChatDirectDeliveryResult>>>
  now?: () => number
}

function buildPendingEnvelope(request: CrossChatDeliveryRequest, agentName: string, now: number): PendingMessage {
  return {
    from: agentName,
    friendId: request.friendId,
    channel: request.channel,
    key: request.key,
    content: request.content,
    ...(request.requestId ? { requestId: request.requestId } : {}),
    timestamp: now,
  }
}

function queueForLater(
  request: CrossChatDeliveryRequest,
  deps: CrossChatDeliveryDeps,
  detail: string,
  rawStatus: CrossChatDeliveryResult["rawStatus"] = "queued_for_later",
): CrossChatDeliveryResult {
  deps.queuePending(buildPendingEnvelope(request, deps.agentName, (deps.now ?? Date.now)()))
  return {
    status: "queued_for_later",
    detail,
    ...(rawStatus !== "queued_for_later" ? { rawStatus } : {}),
  }
}

function isExplicitlyAuthorized(request: CrossChatDeliveryRequest): boolean {
  return request.intent === "explicit_cross_chat"
    && Boolean(request.authorizingSession)
    && isTrustedLevel(request.authorizingSession?.trustLevel)
}

export async function deliverCrossChatMessage(
  request: CrossChatDeliveryRequest,
  deps: CrossChatDeliveryDeps,
): Promise<CrossChatDeliveryResult> {
  emitNervesEvent({
    component: "engine",
    event: "engine.cross_chat_delivery_start",
    message: "resolving cross-chat delivery",
    meta: {
      friendId: request.friendId,
      channel: request.channel,
      key: request.key,
      intent: request.intent,
      authorizingTrustLevel: request.authorizingSession?.trustLevel ?? null,
    },
  })

  if (!isExplicitlyAuthorized(request) && request.intent !== "generic_outreach") {
    const result = {
      status: "blocked",
      detail: "cross-chat delivery requires a trusted asking session or generic outreach intent",
    } satisfies CrossChatDeliveryResult
    emitNervesEvent({
      level: "warn",
      component: "engine",
      event: "engine.cross_chat_delivery_end",
      message: "blocked cross-chat delivery",
      meta: {
        friendId: request.friendId,
        channel: request.channel,
        key: request.key,
        status: result.status,
      },
    })
    return result
  }

  const deliverer = deps.deliverers?.[request.channel as Channel]
  if (!deliverer) {
    const result = queueForLater(
      request,
      deps,
      "live delivery unavailable right now; queued for the next active turn",
    )
    emitNervesEvent({
      component: "engine",
      event: "engine.cross_chat_delivery_end",
      message: "queued explicit cross-chat delivery because no live deliverer was available",
      meta: {
        friendId: request.friendId,
        channel: request.channel,
        key: request.key,
        status: result.status,
      },
    })
    return result
  }

  try {
    const direct = await deliverer(request)
    if (direct.status === "delivered_now" || direct.status === "blocked" || direct.status === "failed") {
      const result = {
        status: direct.status,
        detail: direct.detail,
        ...(direct.notSent ? { notSent: direct.notSent } : {}),
        ...(direct.reached ? { reached: direct.reached } : {}),
      } satisfies CrossChatDeliveryResult
      emitNervesEvent({
        level: result.status === "failed" ? "error" : result.status === "blocked" ? "warn" : "info",
        component: "engine",
        event: "engine.cross_chat_delivery_end",
        message: "completed direct cross-chat delivery resolution",
        meta: {
          friendId: request.friendId,
          channel: request.channel,
          key: request.key,
          status: result.status,
        },
      })
      return result
    }

    if (direct.status === "forwarded") {
      const result = {
        status: "queued_for_later",
        detail: direct.detail,
        rawStatus: "forwarded",
      } satisfies CrossChatDeliveryResult
      emitNervesEvent({
        component: "engine",
        event: "engine.cross_chat_delivery_end",
        message: "forwarded cross-chat delivery to the machine that runs the channel",
        meta: {
          friendId: request.friendId,
          channel: request.channel,
          key: request.key,
          status: result.status,
          rawStatus: result.rawStatus,
        },
      })
      return result
    }

    const result = queueForLater(
      request,
      deps,
      direct.detail.trim() || "live delivery unavailable right now; queued for the next active turn",
      direct.status,
    )
    emitNervesEvent({
      component: "engine",
      event: "engine.cross_chat_delivery_end",
      message: "queued explicit cross-chat delivery after adapter reported unavailability",
      meta: {
        friendId: request.friendId,
        channel: request.channel,
        key: request.key,
        status: result.status,
      },
    })
    return result
  } catch (error) {
    const result = {
      status: "failed",
      detail: error instanceof Error ? error.message : String(error),
    } satisfies CrossChatDeliveryResult
    emitNervesEvent({
      level: "error",
      component: "engine",
      event: "engine.cross_chat_delivery_end",
      message: "cross-chat delivery threw unexpectedly",
      meta: {
        friendId: request.friendId,
        channel: request.channel,
        key: request.key,
        status: result.status,
        reason: result.detail,
      },
    })
    return result
  }
}
