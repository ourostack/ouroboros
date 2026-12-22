import type OpenAI from "openai";
import { isDeepStrictEqual } from "node:util";
import { toolCandidates } from "./tool-candidates";
import { FIND_TOOLS_NAME } from "./tool-catalog";
import { baseToolDefinitions, editFileReadTracker, routineActionDenied, routineActionRequester, withCode } from "./tools-base";
import type { ToolApprovalPolicy, ToolContext, ToolDefinition, ToolExecutionOutcome, ToolSelection } from "./tools-base";
import { teamsToolDefinitions } from "./tools-teams";
import { CHAT_ACTION_TOOL_CHANNELS, chatToolDefinitions } from "./tools-chat";
import { adoSemanticToolDefinitions } from "./ado-semantic";
import { githubToolDefinitions } from "./tools-github";
import { bundleToolDefinitions } from "./tools-bundle";
import type { ChannelCapabilities, ResolvedContext } from "@ouro.bot/friends"
import { emitNervesEvent } from "../nerves/runtime";
import type { ProviderCapability } from "../heart/core";
import { guardInvocation } from "./guardrails";
import { getAgentRoot } from "../heart/identity";
import { productToolDefinitions, productTools, productToolSelection, hasRelationshipRole } from "../heart/product/active"
import type { ProductToolSelectionContext } from "../heart/product/types"
import { releaseReservedCommerceAuthority, reserveCommerceAuthority } from "../commerce/store";
import { surfaceToolDefinition } from "./tools-surface";
import type { McpTurnView } from "./mcp-manager";
import { McpCallRejectedError, McpToolExecutionError, mcpToolsAsDefinitions } from "./mcp-tools";
import { assertRelationshipToolOwner, freezeToolValue, validateAdvertisedToolArguments } from "./tool-arguments";
import { voiceToolDefinitions } from "./tools-voice";
import { detectDestructivePatterns } from "./shell-sessions";
import { unraidToolDefinitions } from "./tools-unraid";
import { observeTool, ponderTool, restTool, SETTLE_DESCRIPTION, settleTool, speakTool } from "./tools-flow";
import { offersMidTurnSpeech } from "../heart/keep-in-touch";
import { stewardPolicyToolDefinition } from "./tools-steward-policy";
import { houseCareToolDefinitions } from "./tools-house-care";
import { shepherdToolDefinitions, shepherdToolsEnabled } from "./tools-shepherd";
import { mailToolDefinitions, mailToolsEnabled } from "./tools-mail";
import { mailboxToolDefinitions, mailboxToolRefusal } from "../heart/letters/doors-tools";
import { appSessionsToolDefinitions, appSessionsToolsEnabled } from "./tools-app-sessions";
import type { ToolHighRiskMutationKind, ToolRiskProfile } from "./tools-base";
import { inspectRoutineActionGrant } from "../heart/steward-policy";
import { authorizeRoutineActionRequester } from "./relationship-authorization";
import { ApprovalExecutionFailedError } from "../heart/tool-approval";
import { localAudioToolGate, voiceLocalAudioToolDefinition } from "./tools-voice-local";
import { CLI_COMMANDS } from "../heart/daemon/cli-manifest";
import { commandWords } from "../heart/daemon/cli-gate";

function safeGetAgentRoot(): string | undefined {
  try {
    return getAgentRoot()
  } catch {
    return undefined
  }
}

const SANCTUARY_RELATIONSHIP_BASE_TOOLS = new Set([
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

/** Channels a Sanctuary turn can arrive on from the host itself, not from a remote party. */
const SANCTUARY_LOCAL_CHANNELS: ReadonlySet<string> = new Set(["inner", "cli", "mcp"])

export const SANCTUARY_OWNER_ADDITIONS: ReadonlySet<string> = new Set([
  "shell", "shell_status", "shell_tail", "read_file", "write_file", "edit_file", "glob", "grep",
  "web_search", "search_facts", "consult_diary", "consult_notes", "get_friend_note",
  "session_summary", "query_session", "set_reasoning_effort", "restart_runtime", "revive_sense",
  "ls", "fetch_url", "note", "diary_write", "load_skill", "failure_reports",
])

/** The bundle sync tools, granted to the Sanctuary owner alone. */
const SANCTUARY_OWNER_SYNC_TOOLS: ReadonlySet<string> = new Set(["bundle_push", "bundle_pull_rebase"])

// Re-export types and constants used by the rest of the codebase
export { tools, settleTool, observeTool, ponderTool, restTool, speakTool } from "./tools-base";
export type { ToolContext, ToolHandler, ToolDefinition, ToolExecutionOutcome, ToolSelection } from "./tools-base";

/**
 * settle for a turn that may also file await_condition: two more arguments leave a watch behind, filed exactly as
 * await_condition would file it. Offered only where await_condition is, so elsewhere the arguments don't exist.
 * Built from settleTool, so the door is defined once.
 */
export const settleCheckBackTool: OpenAI.ChatCompletionFunctionTool = withCheckBack(settleTool)

function withCheckBack(tool: OpenAI.ChatCompletionFunctionTool): OpenAI.ChatCompletionFunctionTool {
  const variant = structuredClone(tool)
  variant.function.description = `${SETTLE_DESCRIPTION} with check_back_at and condition, it also files an await that wakes at that time, so the follow-up happens without anyone asking again.`
  Object.assign(variant.function.parameters!.properties as Record<string, unknown>, {
    check_back_at: { type: "string", description: "optional: when to look at this again, an ISO time with a zone such as 2026-11-23T15:00:00Z. give condition with it." },
    condition: { type: "string", description: "optional, with check_back_at: one sentence of what to check then." },
  })
  return variant
}

// Re-export surface tool schema for consumers (e.g. heart/core.ts)
export { surfaceToolDef } from "./tools-surface";

// The mailbox group, generated by ouro-actions-tools (actions/generated/mailbox-tools/tools.json): the dispatcher and the
// X-ray know it, and every ordinary turn offers it, so the agent can file a letter only its person can answer.
const mailboxDefinitions = mailboxToolDefinitions()

// All tool definitions in a single registry
const additionalDefinitions: ToolDefinition[] = [...chatToolDefinitions, ...teamsToolDefinitions, ...adoSemanticToolDefinitions, ...githubToolDefinitions, ...bundleToolDefinitions, ...voiceToolDefinitions, ...unraidToolDefinitions, stewardPolicyToolDefinition, ...houseCareToolDefinitions, surfaceToolDefinition, ...shepherdToolDefinitions, ...appSessionsToolDefinitions, ...mailToolDefinitions,
  ...mailboxDefinitions];
const COMMERCE_AUTHORITY_TOOLS = new Set(["stripe_create_card", "flight_hold", "flight_book"])

export class ToolSelectionError extends Error {}

function assertUniqueToolSchemas(tools: readonly OpenAI.ChatCompletionFunctionTool[]): void {
  const seen = new Set<string>()
  for (const tool of tools) {
    if (seen.has(tool.function.name)) {
      emitNervesEvent({
        level: "error", component: "tools", event: "tool.selection_collision",
        message: "tool selection contains an ambiguous name", meta: { name: tool.function.name },
      })
      throw new ToolSelectionError(`tool selection collision: ${tool.function.name}`)
    }
    seen.add(tool.function.name)
  }
}

export function toolSelectionSchemas(selection: ToolSelection): OpenAI.ChatCompletionFunctionTool[] {
  return [...selection.ordinary.map((definition) => definition.tool), ...selection.engine]
}

// Apply a single tool preference to a tool schema, returning a new object.
function applyPreference(tool: OpenAI.ChatCompletionFunctionTool, pref: string): OpenAI.ChatCompletionFunctionTool {
  return {
    ...tool,
    function: {
      ...tool.function,
      description: `${tool.function.description}\n\nfriend preference: ${pref}`,
    },
  };
}

type SelectionContext = Pick<ToolContext, "noSend" | "habitSession" | "autonomousTurnKind" | "delegatedCommand" | "voiceCall" | "allowedEngineTools"> & ProductToolSelectionContext

export function selectToolsForChannel(
  capabilities?: ChannelCapabilities,
  toolPreferences?: Record<string, string>,
  _context?: Pick<ResolvedContext, "friend" | "channel">,
  providerCapabilities?: ReadonlySet<ProviderCapability>,
  mcpManager?: McpTurnView,
  _chatModel?: string,
  context?: SelectionContext,
): ToolSelection {
  const relationship = context?.relationshipAuthorization
  const profileId = relationship?.profileId
  // A product can scope its agent's turns to relationships: every turn that reaches the agent from outside the host
  // (Telegram, A2A, any future remote sense) then gets no tools at all without a known capability profile. Only its
  // own local channels (the inner loop and the host-local CLI/MCP) keep the unscoped tool set.
  const channel = capabilities?.channel
  const remote = channel !== undefined && !SANCTUARY_LOCAL_CHANNELS.has(channel)
  const product = productTools(context?.agentName)
  const sanctuary = (product?.relationshipScoped === true && (relationship !== undefined || remote))
    || profileId !== undefined
  const owner = hasRelationshipRole(profileId, "owner")
  // A trusted peer agent acting for the owner gets the owner's chat tool menu. Host
  // execution and approval-gated routine actions stay Telegram-owner-only: the host
  // tool is only ever added on the Telegram channel, and the peer profile omits them.
  const ownerLike = owner || hasRelationshipRole(profileId, "agentPeer")
  const knownSanctuaryProfile = relationship !== undefined && (ownerLike || hasRelationshipRole(profileId, "household") || hasRelationshipRole(profileId, "event"))
  const mcp = mcpManager ? mcpToolsAsDefinitions(mcpManager) : []
  const native = [...baseToolDefinitions, ...additionalDefinitions]
  const productDefinitions = productToolDefinitions()
  assertUniqueToolSchemas([
    ...native.map((definition) => definition.tool), ...productDefinitions.map((definition) => definition.tool), ...mcp.map((definition) => definition.tool),
    ponderTool, restTool, observeTool, settleTool, speakTool,
  ])
  let ordinary: ToolDefinition[]
  if (sanctuary) {
    ordinary = knownSanctuaryProfile
      ? [
        ...baseToolDefinitions.filter((definition) =>
          SANCTUARY_RELATIONSHIP_BASE_TOOLS.has(definition.tool.function.name)
          || (ownerLike && SANCTUARY_OWNER_ADDITIONS.has(definition.tool.function.name))),
        ...chatToolDefinitions, ...unraidToolDefinitions, stewardPolicyToolDefinition, ...(ownerLike ? houseCareToolDefinitions : []),
        ...(owner ? bundleToolDefinitions.filter((definition) => SANCTUARY_OWNER_SYNC_TOOLS.has(definition.tool.function.name)) : []),
        ...(ownerLike ? mcp : []),
        // A friend gets only the Butler's own media server, and of it only what the profile lists;
        // mcp-write-guard keeps the family-only arguments to family.
        ...(hasRelationshipRole(profileId, "household") ? mcp.filter((definition) => definition.mcpBinding?.server === "media" && definition.mcpBinding.source === "builtin") : []),
      ]
      : []
  } else {
    const available = new Set(capabilities?.availableIntegrations ?? [])
    const integrations = [...teamsToolDefinitions, ...adoSemanticToolDefinitions, ...githubToolDefinitions]
      .filter(() => available.size > 0)
      .filter((definition) => definition.integration ? available.has(definition.integration) : capabilities?.channel === "teams")
      .map((definition) => {
        const preference = definition.integration ? toolPreferences?.[definition.integration] : undefined
        return preference ? { ...definition, tool: applyPreference(definition.tool, preference) } : definition
      })
    ordinary = [
      ...baseToolDefinitions,
      // The Shepherd tools exist only for an agent that turned the sense on in agent.json.
      ...(shepherdToolsEnabled(context?.agentRoot ?? safeGetAgentRoot()) ? shepherdToolDefinitions : []),
      // The app-sessions tools exist only for an agent that turned the sense on in agent.json.
      ...(appSessionsToolsEnabled(context?.agentRoot ?? safeGetAgentRoot()) ? appSessionsToolDefinitions : []),
      // The mail tools exist only for an agent that turned the mail sense on in agent.json.
      ...(mailToolsEnabled(context?.agentRoot ?? safeGetAgentRoot()) ? mailToolDefinitions : []),
      ...chatToolDefinitions,
      ...mailboxDefinitions,
      ...(capabilities?.channel === "voice" ? voiceToolDefinitions : []),
      ...(localAudioToolGate({ ...context, context: _context }).ok ? [voiceLocalAudioToolDefinition] : []),
      ...integrations, ...mcp,
    ]
  }
  const added = productToolSelection(context?.agentName, {
    channel, relationshipScoped: sanctuary, providerCapabilities,
    context: { ...context, context: _context ?? context?.context },
    registered: (name) => native.find((definition) => definition.tool.function.name === name),
  })
  for (const definition of added) {
    const own = productDefinitions.find((candidate) => candidate.tool.function.name === definition.tool.function.name)
    if (!native.includes(definition) && own?.handler !== definition.handler) {
      emitNervesEvent({
        level: "error", component: "tools", event: "tool.product_selection_rejected",
        message: "the product selected a tool that isn't registered", meta: { name: definition.tool.function.name },
      })
      throw new ToolSelectionError(`the product selected a tool that isn't registered: ${definition.tool.function.name}`)
    }
  }
  // A product adds to a turn's menu but never widens one core scoped to nothing: a scoped turn without a known profile gets none.
  if (!sanctuary || knownSanctuaryProfile) ordinary.push(...added)
  const inner = capabilities?.channel === "inner"
  const habit = context?.habitSession
  if (inner) {
    const canSend = habit?.permissionEnvelope.canMessageOutward === true
    ordinary = ordinary.filter((definition) => canSend || definition.tool.function.name !== "send_message")
    if (!habit || canSend) {
      ordinary.push(surfaceToolDefinition)
    }
  }
  ordinary = ordinary.filter((definition) =>
    // Chat actions act in the chat the turn came from, so they need a sense that binds them and a turn that may send.
    (!CHAT_ACTION_TOOL_CHANNELS.has(definition.tool.function.name)
      || (CHAT_ACTION_TOOL_CHANNELS.get(definition.tool.function.name)!.has(capabilities?.channel ?? "") && !context?.noSend && !context?.habitSession && !context?.autonomousTurnKind))
    &&
    (!relationship || relationship.advertisedToolNames.includes(definition.tool.function.name))
    && (!definition.requiredCapability || providerCapabilities?.has(definition.requiredCapability) === true))
  // settle can leave a check-back only where the turn may file await_condition itself.
  const offersCheckBack = ordinary.some((definition) => definition.tool.function.name === "await_condition")
  const engine = [
    ...(context?.noSend ? [] : [ponderTool]),
    ...(inner ? [restTool] : [observeTool, offersCheckBack ? settleCheckBackTool : settleTool]),
    ...(offersMidTurnSpeech(capabilities) ? [speakTool] : []),
  ].filter((tool) => (!sanctuary || knownSanctuaryProfile)
    && (!relationship || relationship.advertisedToolNames.includes(tool.function.name))
    && (!context?.allowedEngineTools || context.allowedEngineTools.includes(tool.function.name)))
  return Object.freeze({
    ordinary: Object.freeze(ordinary.map((definition) => definition.authorize && definition.authorizesRelationship ? definition : Object.freeze({
      ...definition,
      tool: freezeToolValue(structuredClone(definition.tool)),
      ...(definition.riskProfile && typeof definition.riskProfile !== "function"
        ? { riskProfile: freezeToolValue(structuredClone(definition.riskProfile)) } : {}),
      ...(definition.terminalProjection ? { terminalProjection: freezeToolValue(structuredClone(definition.terminalProjection)) } : {}),
    }))),
    engine: Object.freeze(engine.map((tool) => freezeToolValue(tool))),
  })
}

export function getToolsForChannel(...args: Parameters<typeof selectToolsForChannel>): OpenAI.ChatCompletionFunctionTool[] {
  return toolSelectionSchemas(selectToolsForChannel(...args))
}

export function reduceToolSelection(selection: ToolSelection, requested: readonly OpenAI.ChatCompletionFunctionTool[]): ToolSelection {
  assertUniqueToolSchemas(requested)
  const canonical = toolSelectionSchemas(selection)
  for (const tool of requested) {
    const match = canonical.find((candidate) => candidate.function.name === tool.function.name)
    if (!match || !isDeepStrictEqual(match, tool)) {
      emitNervesEvent({
        level: "warn", component: "tools", event: "tool.selection_rejected",
        message: "tool override is not an exact canonical reduction", meta: { name: tool.function.name },
      })
      throw new ToolSelectionError(`tool selection is not a canonical reduction: ${tool.function.name}`)
    }
  }
  const names = new Set(requested.map((tool) => tool.function.name))
  return Object.freeze({ ordinary: Object.freeze(selection.ordinary.filter((definition) => names.has(definition.tool.function.name))), engine: selection.engine })
}

export function resolveToolDefinition(toolName: string, selection?: ToolSelection): ToolDefinition | undefined {
  return (selection?.ordinary ?? [...baseToolDefinitions, ...additionalDefinitions]).find((definition) => definition.tool.function.name === toolName)
}

/** Every in-turn tool definition the harness registers, before any channel or relationship narrows it. */
export function registeredToolDefinitions(): ToolDefinition[] {
  return [...baseToolDefinitions, ...additionalDefinitions, ...productToolDefinitions(), voiceLocalAudioToolDefinition]
}

/** What an unknown tool answers: the real tools its name could mean, else where the real ones are. */
function unknownToolText(name: string, selection?: ToolSelection): string {
  const names = (selection ? toolSelectionSchemas(selection) : registeredToolDefinitions().map((d) => d.tool)).map((tool) => tool.function.name)
  const candidates = toolCandidates(name, names)
  return candidates.length > 0
    ? `unknown: ${name}; did you mean ${candidates.map((candidate) => `"${candidate}"`).join(" or ")}?`
    : names.includes(FIND_TOOLS_NAME)
      ? `unknown: ${name}; no tool has a name close to it, so pick one from this turn's tool list, or call ${FIND_TOOLS_NAME} to search the tools held back from it`
      : `unknown: ${name}; no tool has a name close to it, so pick one from this turn's tool list`
}

export function approvalPolicyForToolName(name: string, args: Record<string, unknown>, selection?: ToolSelection): ToolApprovalPolicy {
  return resolveToolDefinition(name, selection)?.approvalPolicy?.(args) ?? { kind: "not_required" }
}

async function routineActionInvocation(args: Record<string, unknown>, ctx?: ToolContext): Promise<NonNullable<ToolContext["routineActionSelection"]> | null> {
  const agentRoot = ctx?.agentRoot
  const relationship = ctx?.relationshipAuthorization
  const sanctuary = ctx?.sanctuary
  const target = typeof args?.container === "string" ? args.container : ""
  const authorization = await authorizeRoutineActionRequester(ctx, args)
  if (!authorization.allowed) return { kind: "denied", reason: authorization.reason }
  const currentRequester = routineActionRequester(ctx, authorization.requester.kind === "owner_event" ? { friendId: authorization.requester.friendId, target: authorization.requester.target } : undefined)
  if (!ctx || !agentRoot || ctx.agentRoot !== agentRoot || ctx.relationshipAuthorization !== relationship || ctx.sanctuary !== sanctuary
    || args.container !== target || Object.keys(args).length !== 1 || !isDeepStrictEqual(currentRequester, authorization.requester)) return { kind: "denied", reason: "routine request binding changed after authorization" }
  const key = `unraid.restart:${target}`
  const decision = inspectRoutineActionGrant(agentRoot, { key, action: "unraid.container.restart", target, requester: authorization.requester, authorizationVersion: authorization.profileVersion })
  if (!decision.allowed) return decision.approvalFallback ? null : { kind: "denied", reason: decision.reason }
  return Object.freeze({ kind: "standing", agentRoot, key, target, expectedPolicyVersion: decision.policyVersion, expectedDesiredStateVersion: decision.desiredStateVersion, expectedGrantVersion: decision.grantVersion, requester: structuredClone(decision.requester), authorizationVersion: decision.authorizationVersion })
}

export async function classifyApprovalForInvocation(name: string, args: Record<string, unknown>, ctx?: ToolContext): Promise<{
  policy: ToolApprovalPolicy
  routineActionSelection?: NonNullable<ToolContext["routineActionSelection"]>
}> {
  const fallback = approvalPolicyForToolName(name, args, ctx?.toolSelection)
  if (name !== "unraid_restart_container" || fallback.kind !== "required") return { policy: fallback }
  const routineActionSelection = await routineActionInvocation(args, ctx)
  return routineActionSelection ? { policy: { kind: "not_required" }, routineActionSelection } : { policy: fallback }
}

export async function approvalPolicyForInvocation(name: string, args: Record<string, unknown>, ctx?: ToolContext): Promise<ToolApprovalPolicy> {
  // An approval requirement is not execution authority; dispatch needs the full classification.
  return (await classifyApprovalForInvocation(name, args, ctx)).policy
}

/** What an approval-gated call answers where nothing can ask the person, as in a turn with no approval coordinator: the handler never ran. */
export const APPROVAL_UNAVAILABLE_REJECTION = "rejected: this protected tool requires approval, but the approval coordinator is unavailable; the handler was not invoked."

/**
 * For a dispatch path that can't ask the person, such as a voice call: the rejection when this call needs their approval,
 * else null. Every approval-gated tool, the harness's own and a bundle's declared consequential ones, fails closed there
 * (ourostack/ouroboros#1694).
 */
export async function rejectionWithoutApprover(name: string, args: Record<string, unknown>, ctx?: ToolContext): Promise<string | null> {
  return (await approvalPolicyForInvocation(name, args, ctx)).kind === "required" ? APPROVAL_UNAVAILABLE_REJECTION : null
}

const findDefinition = resolveToolDefinition

/** The flags that print ouro's help or version, which run nothing. */
const OURO_INFO_FLAGS = ["-h", "--help", "-v", "--version"]

/**
 * The ouro commands a shell may run without an approval: those whose Ouro AX card in cli-manifest says
 * `effect: "read"`, and the help and version flags. Generated from the cards, never kept by hand.
 */
export function readOnlyOuroShellCommands(): ReadonlySet<string> {
  return new Set([...CLI_COMMANDS.filter((command) => command.ax?.effect === "read").map((command) => command.name), ...OURO_INFO_FLAGS])
}

const READ_ONLY_OURO_SHELL_COMMANDS = readOnlyOuroShellCommands()
const DECLARED_OURO_COMMANDS = CLI_COMMANDS.map((command) => command.name)

function shellTokens(command: string): string[] {
  return command.trim().split(/\s+/).filter(Boolean)
}

/**
 * The declared command a shell line names: the longest declaration its words start with, read past flags as the
 * CLI's gate reads them (see commandWords), so `ouro a2a --agent x message` names `a2a message`. A group's
 * declaration (one with longer declarations under it) followed by any other word names no command, since that word
 * is an undeclared one under the group.
 */
function declaredOuroCommand(args: readonly string[]): string | null {
  if (args.length > 0 && OURO_INFO_FLAGS.includes(args[0]!)) return args[0]!
  const words = commandWords(args)
  for (let length = words.length; length > 0; length--) {
    const name = words.slice(0, length).join(" ")
    if (!DECLARED_OURO_COMMANDS.includes(name)) continue
    const isGroup = DECLARED_OURO_COMMANDS.some((other) => other.startsWith(`${name} `))
    return length < words.length && isGroup ? null : name
  }
  return null
}

/** Where a shell line starts another command: its start, after an operator, or inside a substitution. */
const OURO_AT_COMMAND_POSITION = /(^|&&|\|\||[;|`\n(])\s*ouro(\s|$)/
const SHELL_CHAINING = /&&|\|\||[;|`\n]|\$\(/

function ouroShellRiskReason(command: string): string | null {
  // The read-only check below judges one ouro command; a line that also runs something else isn't one.
  if (OURO_AT_COMMAND_POSITION.test(command) && SHELL_CHAINING.test(command)) {
    return "shell line runs ouro beside other commands; run each ouro command alone so its own card decides."
  }
  const tokens = shellTokens(command)
  if (tokens[0] !== "ouro") return null

  const first = tokens[1] ?? ""
  const declared = declaredOuroCommand(tokens.slice(1))
  if (declared && READ_ONLY_OURO_SHELL_COMMANDS.has(declared)) {
    return null
  }

  const hint = first === "restart_runtime"
    ? " Hint: use the restart_runtime tool instead of shell."
    : ""
  return `ouro CLI command may mutate runtime/config state or be unavailable from shell.${hint}`
}

export function shellRiskProfile(args: Record<string, string>): ToolRiskProfile {
  const command = String(args.command)
  const destructive = detectDestructivePatterns(command)
  if (destructive.length > 0) {
    return { mutates: "external_side_effect", risk: "high", reason: `destructive shell pattern: ${destructive.join(", ")}` }
  }
  const ouroRiskReason = ouroShellRiskReason(command)
  if (ouroRiskReason) {
    return { mutates: "external_side_effect", risk: "high", reason: ouroRiskReason }
  }
  if (/(^|\s)(rm|mv|cp|touch|mkdir|rmdir)\b/.test(command)
    || /(^|\s)(npm|pnpm|yarn)\s+(install|add|remove|update|upgrade)\b/.test(command)
    || /(^|\s)git\s+(add|apply|checkout|clean|commit|merge|pull|push|rebase|reset|restore|switch)\b/.test(command)
    || /(^|\s)(sed\s+-i|perl\s+-pi)\b/.test(command)
    || /(^|\s)(tee|truncate)\b/.test(command)
    || /(^|[^<])>>?\s*\S+/.test(command)) {
    return { mutates: "external_side_effect", risk: "high", reason: "shell command appears to mutate files, packages, git state, or external state" }
  }
  return { mutates: "none", risk: "low" }
}

export function riskProfileForTool(def: ToolDefinition, name: string, args: Record<string, string>): ToolRiskProfile {
  if (name === "shell") return shellRiskProfile(args)
  if (typeof def.riskProfile === "function") return def.riskProfile(args)
  return def.riskProfile ?? riskProfileFromCard(def)
}

/**
 * A tool with no riskProfile is judged by its Ouro AX card, and one with neither is treated as a high-risk change, so a
 * new tool never counts as low risk by omission. The census separately fails a tool that has no card.
 */
function riskProfileFromCard(def: ToolDefinition): ToolRiskProfile {
  const effect = def.ax?.effect
  if (effect === "read") return { mutates: "none", risk: "low" }
  const reason = effect ? `its Ouro AX card says ${effect} and it declares no riskProfile` : "it has no Ouro AX card and declares no riskProfile"
  return { mutates: ["durable_state_write", "external_side_effect"], risk: "high", reason }
}

export function riskProfileForToolName(name: string, args: Record<string, string>, selection?: ToolSelection): ToolRiskProfile | null {
  const def = findDefinition(name, selection)
  return def ? riskProfileForTool(def, name, args) : null
}

function orientationHoldMessage(name: string, profile: Extract<ToolRiskProfile, { risk: "high" }>, reason: string): string {
  return `orientation hold: ${reason} Available: orientation_get plus read-only inspection tools like trip_status, query_session, read_config, read_file, grep, search_facts, consult_diary, and consult_notes. Resolve the referent/correction, then retry ${name} if the action is still correct. Blocked ${mutationKindsFor(profile).join(", ")}. ${profile.reason}.`
}

function mutationKindsFor(profile: Extract<ToolRiskProfile, { risk: "high" }>): ToolHighRiskMutationKind[] {
  const mutates = profile.mutates
  return typeof mutates === "string" ? [mutates] : [...mutates]
}

function orientationPolicyBlocks(
  profile: ToolRiskProfile,
  blockedMutationKinds: readonly string[],
): profile is Extract<ToolRiskProfile, { risk: "high" }> {
  if (profile.risk !== "high") return false
  return mutationKindsFor(profile).some((kind) => blockedMutationKinds.includes(kind))
}

export async function preflightToolCall(name: string, args: Record<string, string>, ctx?: ToolContext): Promise<
  | { kind: "ready"; definition?: ToolDefinition; agentRoot?: string; friendId?: string }
  | { kind: "rejected_before_handler"; text: string; error?: unknown }
> {
  try {
    const selection = ctx?.toolSelection
    const def = findDefinition(name, selection)
    const schema = def?.tool ?? selection?.engine.find((tool) => tool.function.name === name)
    if (!schema) {
      // A person-only action is no tool, but a model that calls it gets its refusal, not an unknown tool.
      const personOnly = mailboxToolRefusal(name)
      if (personOnly) return { kind: "rejected_before_handler", text: personOnly }
      emitNervesEvent({ level: "error", event: "tool.error", component: "tools", message: "unknown or unselected tool requested", meta: { name } })
      return { kind: "rejected_before_handler", text: withCode(unknownToolText(name, selection), "unknown-tool") }
    }
    if (selection || ctx?.relationshipAuthorization) {
      const validation = validateAdvertisedToolArguments(JSON.stringify(args), schema.function.parameters ?? {})
      if (!validation.ok) return { kind: "rejected_before_handler", text: withCode(`invalid tool arguments: ${validation.reason}`, "invalid-arguments") }
    }
    // The schema is public, so a malformed call learns its fix before the tool's own authority is asked.
    if (def?.authorize) await def.authorize(ctx, args)

    assertRelationshipToolOwner(ctx)
    if (name === "unraid_restart_container" && ctx?.routineActionSelection?.kind === "denied") {
      return { kind: "rejected_before_handler", text: routineActionDenied(ctx.routineActionSelection.reason) }
    }
    const relationship = ctx?.relationshipAuthorization
    const decision = def?.authorize && def.authorizesRelationship ? undefined : await relationship?.authorizeTool(name, args)
    if (decision && (!decision.allowed || !relationship!.advertisedToolNames.includes(name)
      || (decision.profileId !== undefined && decision.profileId !== relationship!.profileId))) {
      const reason = decision.allowed ? "current relationship selection changed" : decision.reason
      emitNervesEvent({
        level: "warn", event: "tool.relationship_authorization_block", component: "tools",
        message: "relationship authorization blocked tool execution", meta: { name, reason },
      })
      return { kind: "rejected_before_handler", text: withCode(`relationship authorization required: ${reason}`, "not-allowed") }
    }

    const currentSelection = ctx?.selectCurrentTools?.()
      ?? (def?.authorize && def.authorizesRelationship ? selection
        : relationship?.profileId !== undefined || (relationship && productTools(ctx?.agentName)?.relationshipScoped)
        ? selectToolsForChannel(undefined, undefined, undefined, undefined, undefined, undefined, ctx)
        : undefined)
    const current = currentSelection ? findDefinition(name, currentSelection) : def?.mcpBinding ? def
      : findDefinition(name) ?? productToolDefinitions().find((definition) => definition.tool.function.name === name)
    const currentSchema = current?.tool ?? currentSelection?.engine.find((tool) => tool.function.name === name)
      ?? (!currentSelection ? selection?.engine.find((tool) => tool.function.name === name) : undefined)
    if (!currentSchema || !isDeepStrictEqual(schema, currentSchema)
      || (def && (!current || (def.mcpBinding
        ? !current.mcpBinding || current.mcpBinding.manager !== def.mcpBinding.manager || !isDeepStrictEqual(current.mcpBinding, def.mcpBinding)
        : current.handler !== def.handler)))) {
      emitNervesEvent({
        level: "warn", event: "tool.selection_rejected", component: "tools",
        message: "selected tool is no longer current", meta: { name },
      })
      return { kind: "rejected_before_handler", text: withCode(`rejected: ${name} changed or is no longer available in the current tool selection`, "tool-changed") }
    }
    if (def?.mcpBinding) {
      if (!ctx?.agentName || !ctx.agentRoot) throw new McpCallRejectedError("MCP requires an explicit owner")
      await def.mcpBinding.manager.validateToolBinding(def.mcpBinding, { agentName: ctx.agentName, agentRoot: ctx.agentRoot })
    }
    if (!def) return { kind: "ready" }

    const risk = riskProfileForTool(def, name, args)
    const orientationPolicy = ctx?.orientationFrame?.actionPolicy
    // A family speaker's hold is advice; a relationship-scoped turn (Sanctuary) always enforces it.
    if (orientationPolicy?.mode === "correction_hold" && (!orientationPolicy.advisory || ctx?.relationshipAuthorization)
      && orientationPolicyBlocks(risk, orientationPolicy.blockedMutationKinds)) {
      emitNervesEvent({
        level: "warn", event: "tool.orientation_hold_block", component: "tools",
        message: "orientation hold blocked high-risk tool execution",
        meta: { name, mutates: mutationKindsFor(risk), reason: orientationPolicy.reason },
      })
      return { kind: "rejected_before_handler", text: withCode(orientationHoldMessage(name, risk, orientationPolicy.reason), "orientation-hold") }
    }
    const group = ctx?.context && "isGroupChat" in ctx.context ? ctx.context.isGroupChat : undefined
    const guardContext = {
      readPaths: editFileReadTracker, trustLevel: ctx?.context?.friend?.trustLevel,
      agentRoot: ctx?.agentRoot ?? safeGetAgentRoot(), friendId: ctx?.context?.friend?.id,
      friendKind: ctx?.context?.friend?.kind, channel: ctx?.context?.channel?.channel,
      ...(def?.mcpServer ? { mcpServerName: def.mcpServer } : {}),
      ...(typeof group === "boolean" ? { isGroupChat: group } : {}),
    }
    const guard = guardInvocation(name, args, guardContext)
    if (!guard.allowed) {
      emitNervesEvent({
        level: "warn", event: "tool.guardrail_block", component: "tools",
        message: "guardrail blocked tool execution", meta: { name, reason: guard.reason },
      })
      return { kind: "rejected_before_handler", text: withCode(guard.reason, "guardrail-blocked") }
    }
    return { kind: "ready", definition: def, agentRoot: guardContext.agentRoot, friendId: guardContext.friendId }
  } catch (error) {
    const text = error instanceof Error ? error.message : String(error)
    emitNervesEvent({
      level: "warn", event: "tool.selection_rejected", component: "tools",
      message: "tool preflight failed before execution", meta: { name, reason: text.slice(0, 2000) },
    })
    return { kind: "rejected_before_handler", text: `rejected: ${text.slice(0, 2000)}`, error }
  }
}

export async function executeTool(
  name: string,
  args: Record<string, string>,
  ctx?: ToolContext,
  executor?: (name: string, args: Record<string, string>, ctx?: ToolContext) => Promise<string>,
): Promise<ToolExecutionOutcome> {
  emitNervesEvent({
    event: "tool.start", component: "tools", message: "tool execution started",
    meta: { name, ...(name === "shell" && args.command ? { command: args.command } : {}) },
  })
  const prepared = await preflightToolCall(name, args, ctx)
  if (prepared.kind !== "ready") return prepared
  const def = prepared.definition
  if (!def) return { kind: "rejected_before_handler", text: `rejected: ${name} is owned by the engine` }
  const guardContext = prepared
  const guardArgs = args

  const commerceReservation = COMMERCE_AUTHORITY_TOOLS.has(name) && guardContext.agentRoot
    ? reserveCommerceAuthority({
      agentRoot: guardContext.agentRoot,
      token: guardArgs.commerce_authority,
      toolName: name,
      args: guardArgs,
      friendId: guardContext.friendId,
    })
    : null
  if (commerceReservation && !commerceReservation.ok) {
    emitNervesEvent({
      level: "warn",
      event: "tool.guardrail_block",
      component: "tools",
      message: "guardrail blocked tool execution",
      meta: { name, reason: commerceReservation.reason },
    });
    return { kind: "rejected_before_handler", text: withCode(`commerce authority required: ${commerceReservation.reason}`, "commerce-authority-required") }
  }
  const authorizedContext = ctx
  const toolContext: ToolContext | undefined = commerceReservation?.ok
    ? {
      ...authorizedContext,
      agentRoot: guardContext.agentRoot,
      commerceAuthority: {
        checkoutId: commerceReservation.checkoutId,
        reservationToken: commerceReservation.reservationToken,
      },
    } as ToolContext
    : authorizedContext

  // An MCP tool runs its own owner, argument and connection checks inside its handler; it says when the call goes out.
  if (!def.mcpBinding) await toolContext?.beforeHandler?.()
  try {
    const result = await (executor ? executor(name, args, toolContext) : def.handler(args, toolContext));
    emitNervesEvent({
      event: "tool.end",
      component: "tools",
      message: "tool execution finished",
      meta: { name, success: true },
    });
    return { kind: "handler_succeeded", text: result };
  } catch (error) {
    emitNervesEvent({
      level: "error",
      event: "tool.error",
      component: "tools",
      message: error instanceof Error ? error.message : String(error),
      meta: { name },
    });
    const text = error instanceof Error ? error.message : String(error)
    return {
      kind: error instanceof McpCallRejectedError ? "rejected_before_handler"
        : error instanceof McpToolExecutionError ? error.kind
        : error instanceof ApprovalExecutionFailedError ? "handler_failed"
        : riskProfileForTool(def, name, args).risk === "high" ? "handler_indeterminate" : "handler_failed",
      text: text.slice(0, 2000), error,
    };
  } finally {
    if (commerceReservation?.ok && guardContext.agentRoot) {
      try {
        releaseReservedCommerceAuthority({
          agentRoot: guardContext.agentRoot,
          checkoutId: commerceReservation.checkoutId,
          reservationToken: commerceReservation.reservationToken,
          toolName: name,
          friendId: guardContext.friendId,
        })
      } catch {
        /* v8 ignore next -- external tool result/error should not be masked by best-effort reservation cleanup @preserve */
      }
    }
  }
}

export async function execTool(
  name: string,
  args: Record<string, unknown>,
  ctx?: ToolContext,
  executor?: (name: string, args: Record<string, string>, ctx?: ToolContext) => Promise<string>,
): Promise<string> {
  // Keep the legacy handler type without coercing schema-validated JSON values.
  const result = await executeTool(name, args as Record<string, string>, ctx, executor)
  if ("error" in result && !(result.error instanceof McpToolExecutionError)) throw result.error
  return result.text
}

function summarizeKeyValues(args: Record<string, string>, keys: string[], maxValueLength = 60): string {
  const parts: string[] = []
  for (const key of keys) {
    const raw = args[key]
    if (raw === undefined || raw === null) continue
    const compact = String(raw).replace(/\s+/g, " ").trim()
    if (!compact) continue
    const clipped = compact.length > maxValueLength ? compact.slice(0, maxValueLength) + "..." : compact
    parts.push(`${key}=${clipped}`)
  }
  return parts.join(" ")
}

function summarizeUnknownArgs(args: Record<string, string>): string {
  const keys = Object.keys(args)
  if (keys.length === 0) return ""
  return summarizeKeyValues(args, keys)
}

export function summarizeArgs(name: string, args: Record<string, string>, selection?: ToolSelection): string {
  const def = findDefinition(name, selection);
  if (def && def.summaryKeys !== undefined) {
    return summarizeKeyValues(args, def.summaryKeys);
  }
  return summarizeUnknownArgs(args);
}

/**
 * Build an enriched tool result summary for display on remote channels.
 * For recognized tools, includes result-derived info (diff stats, exit codes, etc.).
 * Falls back to arg-based summary for unrecognized tools.
 */
export function buildToolResultSummary(
  name: string,
  args: Record<string, string>,
  _result: string,
  success: boolean,
  selection?: ToolSelection,
): string {
  switch (name) {
    case "edit_file": {
      if (!success) return summarizeArgs(name, args, selection)
      const addedLines = (args.new_string ?? "").split("\n").length
      const removedLines = (args.old_string ?? "").split("\n").length
      return `+${addedLines} -${removedLines} lines in ${args.path ?? "unknown"}`
    }
    case "shell": {
      const cmd = args.command ?? "?"
      const exitCode = success ? 0 : 1
      return `$ ${cmd} (exit ${exitCode})`
    }
    case "read_file":
      return `path=${args.path ?? "unknown"}`
    case "write_file":
      return `path=${args.path ?? "unknown"}`
    case "glob":
      return `pattern=${args.pattern ?? "?"} ${args.cwd ? `cwd=${args.cwd}` : ""}`.trim()
    case "grep":
      return `pattern=${args.pattern ?? "?"} ${args.path ? `path=${args.path}` : ""}`.trim()
    case "coding_spawn": {
      const taskRef = args.taskRef ?? "unknown"
      const status = success ? "spawned" : "failed"
      return `${taskRef} -> ${status}`
    }
    default:
      return summarizeArgs(name, args, selection)
  }
}
