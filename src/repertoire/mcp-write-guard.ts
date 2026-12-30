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
 *
 * A turn's shell passes on whose turn it is as OURO_TURN, and `ouro mcp call` from there meets the same guard. That prevents
 * mistakes. It isn't a security wall: a command can change its own environment.
 */
import { createPublicKey, verify } from "node:crypto"
import * as fs from "node:fs"
import type { TrustLevel } from "@ouro.bot/friends"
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

/** `familyOnly` is the argument a refusal is about, when a family member could use it. */
export type GuardedMcpArgs = { args: Record<string, unknown>; rejected?: undefined } | { rejected: string; familyOnly?: string }

function callerFriend(ctx: ToolContext | undefined): { id: string | undefined; name: string | undefined } {
  const friend = ctx?.context?.friend
  return { id: friend?.id ?? ctx?.relationshipAuthorization?.actor?.friendId, name: friend?.name }
}

function ticksReplayAwait(ctx: ToolContext | undefined): boolean {
  return Boolean(ctx?.autonomousAwaitName) && tickedReplayFriend(ctx!.agentRoot ?? getAgentRoot(), ctx!.autonomousAwaitName) !== null
}

/** What the guard needs to know about the turn a call belongs to. */
interface TurnCaller {
  /** `own` is the agent's own turn. ouro-v2 reads this field too (`Trust::of_shell` in engine/crates/ouro-core/src/exec.rs). */
  trust: TrustLevel | "own"
  rung: Rung
  relayed?: boolean
  replay?: boolean
  group?: boolean
  /** The only tools the turn's relationship may use, when it has one. */
  tools?: readonly string[]
  id?: string
  name?: string
  /** When the shell command these details went to is stopped, in epoch milliseconds. */
  until?: number
  /** Where ouro-v2 writes a later `until` when a pause or the computer's sleep moves it, and the key it signs that with, so the command can't write its own. */
  moved?: { file: string; key: string }
}

function turnCaller(ctx: ToolContext | undefined): TurnCaller {
  const { id, name } = callerFriend(ctx)
  const rung = callerRung(ctx)
  const relationship = ctx?.relationshipAuthorization
  const level = ctx?.context?.friend?.trustLevel ?? relationship?.actor?.trustLevel ?? "friend"
  const own = id === undefined && relationship === undefined
  return {
    trust: rung === "family" ? (own ? "own" : "family") : level === "family" ? "friend" : level,
    rung, id, name,
    relayed: relationship?.relayed,
    tools: relationship?.advertisedToolNames,
    replay: Boolean(id && ctx?.agentRoot && isReplayIdentity(ctx.agentRoot, id)) || ticksReplayAwait(ctx),
    group: ctx?.context && "isGroupChat" in ctx.context ? ctx.context.isGroupChat === true : undefined,
  }
}

/** The environment variable a turn's shell passes its TurnCaller on in. */
export const TURN_ENV = "OURO_TURN"

/** The environment of a command that `ctx`'s turn runs, which Ouro stops after `timeoutMs`; none or 0 is no limit. */
export function turnEnv(ctx: ToolContext | undefined, timeoutMs?: number): NodeJS.ProcessEnv {
  return { ...process.env, [TURN_ENV]: JSON.stringify({ ...turnCaller(ctx), until: timeoutMs ? Date.now() + timeoutMs : undefined }) }
}

/** The later limit that `moved` leads to, or 0 unless ouro-v2 signed it (engine/crates/ouro-core/src/shell_limit.rs reads and writes it too). */
function movedUntil(moved: TurnCaller["moved"]): number {
  try {
    // A pipe put in its place would hold the daemon up, so it is opened without waiting and only a small file is read.
    const file = fs.openSync(moved!.file, fs.constants.O_RDONLY | fs.constants.O_NONBLOCK | fs.constants.O_NOFOLLOW)
    try {
      const found = fs.fstatSync(file)
      if (!found.isFile() || found.size > 1024) return 0
      const { until, signature } = JSON.parse(fs.readFileSync(file, "utf8")) as { until: number; signature: string }
      const key = createPublicKey({ key: { kty: "OKP", crv: "Ed25519", x: moved!.key }, format: "jwk" })
      return verify(null, Buffer.from(`ouro shell until ${until}`), key, Buffer.from(signature, "base64url")) ? until : 0
    } finally { fs.closeSync(file) }
  } catch { return 0 /* missing or broken: the first limit stands */ }
}

/** Reads what turnEnv or ouro-v2 wrote. Details that are broken, or whose command should have ended, count as a friend at most. */
function readTurn(turn: string): TurnCaller & { stale: boolean } {
  let said: Partial<TurnCaller> = {}
  try { said = JSON.parse(turn) ?? said } catch { /* broken: nothing in it is known */ }
  const low = said.trust === "stranger" || said.trust === "acquaintance" || said.trust === "friend" ? said.trust : undefined
  const high = said.trust === "family" || said.trust === "own"
  const stale = !(low || high) || (said.until !== undefined && !(said.until > Date.now()) && !(typeof said.until === "number" && movedUntil(said.moved) > Date.now()))
  const trust = stale || !high ? low ?? "friend" : said.trust!
  return { ...said, stale, trust, rung: trust === "family" || (trust === "own" && said.rung === "family") ? "family" : "friend" }
}

export const declaresDryRun = (schema: object | undefined): boolean =>
  Object.hasOwn(((schema as { properties?: object } | undefined)?.properties ?? {}), "dry_run")

/** What a tool call in a turn is checked for, for `ouro mcp call` from that turn's shell: `turn` is its OURO_TURN. */
export async function guardShellMcpCall(input: { turn: string; server: string; tool: string; surfacedName: string; inputSchema: object | undefined; args: Record<string, unknown> }): Promise<GuardedMcpArgs> {
  // Loaded here so starting the daemon doesn't load it.
  const { guardInvocation } = await import("./guardrails")
  const caller = readTurn(input.turn)
  const named = `${input.server}/${input.tool}`
  const whose = caller.stale
    ? `The details of whose turn this shell belongs to (${TURN_ENV}) are broken or out of date, so the call counts as a friend's. To use your turn's own trust, run it in a new shell call. A person whose terminal an agent opened can quit it, open it again themselves and run this there.`
    : `A call from a turn's shell has that turn's trust, which here is ${caller.trust}.`
  const door = guardInvocation(input.surfacedName, {}, { mcpServerName: input.server, isGroupChat: caller.group, trustLevel: caller.trust === "own" ? "family" : caller.trust })
  if (!door.allowed) return { rejected: `${named} did not run: ${door.reason} ${whose}` }
  if (caller.tools && !caller.tools.includes(input.surfacedName)) {
    return { rejected: `${named} did not run, because this shell's turn may not use ${input.surfacedName}: its relationship's profile doesn't list it. ${whose} The owner can ask for it in their own chat with you.` }
  }
  const guarded = guardMcpArgs({ toolName: input.tool, declaresDryRun: declaresDryRun(input.inputSchema), args: input.args, caller })
  // An ouro-v2 agent's tools aren't described here, and one with no dry run would ignore dry_run and act for real.
  if (guarded.rejected === undefined && caller.replay && input.inputSchema === undefined) {
    return { rejected: `${named} did not run: this is a rehearsal, and from this shell nothing can tell whether an ouro-v2 agent's tool would change something for real. Say what you would do instead.` }
  }
  if (guarded.rejected === undefined || guarded.familyOnly === undefined) return guarded
  const [what, fix] = guarded.familyOnly === "dry_run" ? ["run it for real", "pass dry_run: true to preview it"] : [`use its ${guarded.familyOnly} argument`, "leave that argument out"]
  return { rejected: `${named} did not run, because only family may ${what}. ${whose} You can also ${fix}, or have someone with family trust ask for it in their own chat with you.` }
}

export function guardMcpArgs(input: { toolName: string; declaresDryRun: boolean; args: Record<string, unknown> } & ({ ctx: ToolContext | undefined } | { caller: TurnCaller })): GuardedMcpArgs {
  const { toolName, declaresDryRun } = input
  let args = input.args
  const caller = "caller" in input ? input.caller : turnCaller(input.ctx)
  const { rung, replay } = caller
  const familyOnly = FAMILY_ONLY_ARGUMENTS[toolName]
  const relayable = caller.relayed === true && RELAYABLE_FAMILY_TOOLS.has(toolName)
  if (familyOnly && rung === "friend" && !relayable && familyOnly.used(args)) {
    const argument = typeof familyOnly.argument === "function" ? familyOnly.argument(args) : familyOnly.argument
    emitNervesEvent({ level: "warn", component: "repertoire", event: "mcp.write_refused_non_owner", message: "a family-only MCP argument was refused for a friend", meta: { tool: toolName, argument } })
    return { rejected: JSON.stringify({ result: "family_only", tool: toolName, argument }), familyOnly: argument }
  }
  if (OWNER_ONLY_WRITE_TOOLS.has(toolName)) {
    args = { ...args, caller: caller.id ? `${caller.id}${caller.name ? ` (${caller.name})` : ""}` : "unknown" }
  }
  // The model's own caller_rung is never trusted: the guard always writes it.
  if (RUNG_STAMPED_TOOLS.has(toolName)) args = { ...args, caller_rung: rung }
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
