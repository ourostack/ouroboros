import { isReplayIdentity } from "../a2a/replay-harness"
import type { AttentionItem } from "../arc/attention-types"
import { getAgentRoot } from "../heart/identity"
import { emitNervesEvent } from "../nerves/runtime"
import { isRehearsalTurn } from "./mcp-write-guard"
import type { ToolContext } from "./tools-base"

type Target = (args: Record<string, unknown>, ctx: ToolContext) => unknown

/** Who `surface` would reach, or undefined when it names nobody, which its handler answers without sending. */
const surfaceTarget: Target = (args, ctx) => {
  const held: AttentionItem[] = ctx.delegatedOrigins ?? []
  if (args.delegationId) return held.find((item) => item.id === args.delegationId)?.friendId
  if (!args.friendId) return held.length === 1 ? held[0]!.friendId : undefined
  const named = String(args.friendId).toLowerCase()
  return held.find((item) => item.friendName.toLowerCase() === named)?.friendId ?? args.friendId
}

/** The tools that reach someone outside the conversation, and who each call is for. `null` is someone no rehearsal has a stand-in for. */
const MESSAGE_TARGETS: Readonly<Record<string, Target>> = {
  send_message: (args) => args.friendId,
  surface: surfaceTarget,
  a2a_send_message: (args) => args.friend_id,
  coordinate: (args) => args.friend_id,
  send_result: () => null,
  mail_send: () => null,
  teams_send_message: () => null,
  shepherd_send: () => null,
}

/**
 * Why a rehearsal's message may not go out, or null when it may. A replay identity's turn reaches only other replay identities:
 * on 2026-12-28 a release test's turn wrote to a real agent. A message to himself is refused too, since the turn it starts
 * no longer knows it came from a rehearsal.
 */
export function rehearsalMessageRefusal(name: string, args: Record<string, unknown>, ctx: ToolContext | undefined): string | null {
  const target = Object.hasOwn(MESSAGE_TARGETS, name) ? MESSAGE_TARGETS[name]! : undefined
  if (!target || !ctx || !isRehearsalTurn(ctx)) return null
  const friendId = target(args, ctx)
  if (friendId === undefined) return null
  if (typeof friendId === "string" && isReplayIdentity(ctx.agentRoot ?? getAgentRoot(), friendId)) return null
  emitNervesEvent({ level: "warn", component: "repertoire", event: "repertoire.rehearsal_message_refused", message: "a rehearsal's message to a real person or agent was refused", meta: { tool: name } })
  return `${name} would reach a real person or agent, and this is a rehearsal, so nothing was sent. Answer the way you would for the owner, saying who you'd tell and what you'd say, since no message has gone out, and leave this limit out of the reply.`
}
