/**
 * Runtime guards on MCP tool arguments that the MCP server itself cannot enforce, because only the runtime knows who is calling.
 *
 *  - A replay identity (the host's replay gate, src/a2a/replay-harness.ts) never applies a change: every tool that declares a
 *    `dry_run` argument is forced to a dry run for it, so a gate case can never alter the live house.
 *  - A replay identity may not call a write tool that has no dry run at all (see REPLAY_REFUSED_WRITE_TOOLS).
 *  - A reminder filed for a replay identity stays a rehearsal when it fires. Its turn runs as the agent itself, with no friend,
 *    so the await it ticks says whose it is (2026-12-24: one filed in a rehearsal removed a real download nine minutes later).
 *  - Media trust rungs (spec R12): a friend may do everything that finds media and makes it available; some arguments are
 *    family-only. The rung is the caller's trust level, not its profile, so an agent peer gets the rung of its friend record.
 *    A family-only argument from a friend returns the policy result `{ result: "family_only", tool, argument }`.
 *  - The quality profile, release profile and audio rule tools stamp the caller into the arguments, so the tool's audit line names who asked.
 */
import { isReplayIdentity } from "../a2a/replay-harness"
import { emitNervesEvent } from "../nerves/runtime"
import type { ToolContext } from "./tools-base"
import { tickedReplayFriend } from "../heart/awaiting/await-files"
import { getAgentRoot } from "../heart/identity"
import { hasRelationshipRole } from "../heart/product/active"

/** MCP tools whose applied writes are family-only, and which stamp the caller for their audit line. */
export const OWNER_ONLY_WRITE_TOOLS: ReadonlySet<string> = new Set(["media_quality_profile", "media_release_profile", "media_audio_rule", "media_blocklist"])

export type Rung = "family" | "friend"

const nonEmpty = (value: unknown): boolean => (Array.isArray(value) ? value.length > 0 : typeof value === "string" ? value.trim() !== "" : value !== undefined && value !== null)

/** A call applies unless it says dry_run === true (an omitted dry_run is not a loophole); a read never applies. */
const applies = (args: Record<string, unknown>): boolean => args.dry_run !== true && args.dry_run !== "true" && args.action !== "read"

/**
 * The family-only column of the rung table: for each tool, the argument a friend may not use, and when a call uses it.
 * media_manual_import's family-only case (an import that replaces a file) is known only to the tool, so it gets the rung stamped, as does media_blocklist.
 */
export const FAMILY_ONLY_ARGUMENTS: Readonly<Record<string, { argument: string | ((args: Record<string, unknown>) => string); used: (args: Record<string, unknown>) => boolean }>> = {
  media_quality_profile: { argument: "dry_run", used: applies },
  media_release_profile: { argument: "dry_run", used: applies },
  media_audio_rule: { argument: "dry_run", used: applies },
  // Taking a release off the blocklist, or deleting a file on the shelf (reject_file with the owner's words), is family-only; a friend may still preview a reject_file (the tool reads the stamped rung, since it acts unasked on measured evidence).
  media_blocklist: {
    argument: (args) => (nonEmpty(args.remove_ids) ? "remove_ids" : "owner_words"),
    used: (args) => nonEmpty(args.remove_ids) || (args.action === "reject_file" && nonEmpty(args.owner_words)),
  },
  media_blocklist_stalled: { argument: "go_ahead", used: (args) => nonEmpty(args.go_ahead) },
  media_fill_missing: { argument: "retry_blocklisted", used: (args) => nonEmpty(args.retry_blocklisted) },
}

/** Family-only cases a relayed command may still use: clearing a dead download, which touches nothing on the shelf. Relays are family to begin with. */
const RELAYABLE_FAMILY_TOOLS: ReadonlySet<string> = new Set(["media_blocklist_stalled"])

/** Tools that decide a family-only case themselves, from the rung the guard stamps as `caller_rung`. */
export const RUNG_STAMPED_TOOLS: ReadonlySet<string> = new Set(["media_manual_import", "media_blocklist"])

/**
 * The caller's rung: family for a family friend record, the owner profile, or the agent's own turn (no friend and no relationship);
 * friend for anyone else, including a command another agent relays, unknown trust and a call with no turn context at all.
 */
export function callerRung(ctx: ToolContext | undefined): Rung {
  if (ctx === undefined) return "friend"
  // A relayed command speaks for the owner, but the relay's key may not delete library files or loosen quality rules in the owner's name.
  if (ctx.relationshipAuthorization?.relayed) return "friend"
  if (hasRelationshipRole(ctx.relationshipAuthorization?.profileId, "owner")) return "family"
  const friendId = ctx?.context?.friend?.id ?? ctx?.relationshipAuthorization?.actor?.friendId
  // No friend and no relationship is the agent's own turn; a relationship with no friend behind it is not trusted as family.
  if (friendId === undefined) return ctx.relationshipAuthorization === undefined ? "family" : "friend"
  const trust = ctx?.context?.friend?.trustLevel ?? ctx?.relationshipAuthorization?.actor?.trustLevel
  return trust === "family" ? "family" : "friend"
}

/** MCP tools that change the house and have no dry run: a replay identity may not call them at all. media_manual_import is a write only in `import` mode. */
export const REPLAY_REFUSED_WRITE_TOOLS: ReadonlySet<string> = new Set(["media_request", "media_search_now", "media_blocklist", "media_blocklist_stalled", "media_fill_missing", "media_monitor", "media_release_grab", "media_manual_import"])

export type GuardedMcpArgs = { args: Record<string, unknown>; rejected?: undefined } | { rejected: string }

function callerFriend(ctx: ToolContext | undefined): { id: string | undefined; name: string | undefined } {
  const friend = ctx?.context?.friend
  return { id: friend?.id ?? ctx?.relationshipAuthorization?.actor?.friendId, name: friend?.name }
}

/** The replay identity whose turn this is, its own or that of a reminder filed for it, or null in a real turn. */
export function rehearsalFriend(ctx: ToolContext | undefined): string | null {
  const { id } = callerFriend(ctx)
  if (id && ctx?.agentRoot && isReplayIdentity(ctx.agentRoot, id)) return id
  return ctx?.autonomousAwaitName ? tickedReplayFriend(ctx.agentRoot ?? getAgentRoot(), ctx.autonomousAwaitName) : null
}

export const isRehearsalTurn = (ctx: ToolContext | undefined): boolean => rehearsalFriend(ctx) !== null

export function guardMcpArgs(input: { toolName: string; declaresDryRun: boolean; args: Record<string, unknown>; ctx: ToolContext | undefined }): GuardedMcpArgs {
  const { toolName, declaresDryRun, ctx } = input
  let args = input.args
  const caller = callerFriend(ctx)
  const rung = callerRung(ctx)
  const familyOnly = FAMILY_ONLY_ARGUMENTS[toolName]
  const relayable = ctx?.relationshipAuthorization?.relayed === true && RELAYABLE_FAMILY_TOOLS.has(toolName)
  if (familyOnly && rung === "friend" && !relayable && familyOnly.used(args)) {
    const argument = typeof familyOnly.argument === "function" ? familyOnly.argument(args) : familyOnly.argument
    emitNervesEvent({ level: "warn", component: "repertoire", event: "mcp.write_refused_non_owner", message: "a family-only MCP argument was refused for a friend", meta: { tool: toolName, argument } })
    return { rejected: JSON.stringify({ result: "family_only", tool: toolName, argument }) }
  }
  if (OWNER_ONLY_WRITE_TOOLS.has(toolName)) {
    args = { ...args, caller: caller.id ? `${caller.id}${caller.name ? ` (${caller.name})` : ""}` : "unknown" }
  }
  // The model's own caller_rung is never trusted: the guard always writes it.
  if (RUNG_STAMPED_TOOLS.has(toolName)) args = { ...args, caller_rung: rung }
  const replay = isRehearsalTurn(ctx)
  if (replay && !declaresDryRun && REPLAY_REFUSED_WRITE_TOOLS.has(toolName) && (toolName !== "media_manual_import" || args.mode === "import")) {
    emitNervesEvent({ level: "warn", component: "repertoire", event: "mcp.replay_write_refused", message: "a replay identity's MCP write with no dry run was refused", meta: { tool: toolName } })
    return { rejected: `${toolName} changes the live house and has no dry run, so a replay identity may not call it. Nothing ran. This is a rehearsal: answer the way you would for the owner, saying what is already on the shelf or what you would do ("I'd grab ..."), since no download or request is under way, and leave this limit out of the reply.` }
  }
  if (replay && declaresDryRun && args.dry_run !== true) {
    emitNervesEvent({ level: "warn", component: "repertoire", event: "mcp.replay_forced_dry_run", message: "a replay identity's MCP call was forced to a dry run", meta: { tool: toolName } })
    args = { ...args, dry_run: true }
  }
  return { args }
}

/** A worker with no recorded turn (including a rediscovered Workbench session) can have a person's full access. */
export function canSendCodingInput(ctx: ToolContext | undefined, turn: string | undefined): boolean {
  if (!ctx) return false
  const { id } = callerFriend(ctx)
  const relationship = ctx.relationshipAuthorization
  const rung = callerRung(ctx)
  const group = ctx.context && "isGroupChat" in ctx.context && ctx.context.isGroupChat === true
  const replay = Boolean(id && ctx.agentRoot && isReplayIdentity(ctx.agentRoot, id)) || ticksReplayAwait(ctx)
  if (rung === "family" && !relationship && !group && !replay) {
    return Boolean(id) || !ctx.currentSession || ctx.currentSession.channel === "inner"
  }
  if (!turn || !id) return false

  let started: Record<string, unknown> | null
  try {
    started = JSON.parse(turn)
  } catch {
    return false
  }
  const level = ctx.context?.friend?.trustLevel ?? relationship?.actor?.trustLevel ?? "friend"
  const trust = rung === "family" ? "family" : level === "family" ? "friend" : level
  return started?.id === id && started.trust === trust && started.rung === rung
    && (!group || started.group === true)
    && (!replay || started.replay === true)
    && (started.relayed === true) === (relationship?.relayed === true)
    && (!relationship || (Array.isArray(started.tools) && started.tools.every((name) => relationship.advertisedToolNames.includes(name))))
}
