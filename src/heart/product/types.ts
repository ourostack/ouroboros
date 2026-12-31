import type { HabitRunTrigger } from "../../arc/flight-recorder"
import type { DaemonResponse } from "../daemon/daemon"
import type { SchedulerOrigin } from "../daemon/scheduler-attestation"
import type { SupercronicSupervisorSnapshot } from "../daemon/supercronic-supervisor"
import type { ExternalEventInput, PrivilegedProtectiveAction } from "../external-events/router"
import type { ToolContext, ToolDefinition } from "../../repertoire/tools-base"
import type { ProviderCapability, RunAgentOptions } from "../core"
import type { CareIncidentBinding, CareRecord } from "../../arc/cares"
import type { TelegramTurnHouse } from "../../eval/transport/telegram-turn"
import type { ApprovalCoordinator } from "../core"
import type { TelegramApprovalTransport, TelegramAuthorityTransportMetadata, TelegramGatewaySenseCredentials, TelegramGatewayTransport, TelegramUpdate } from "../../senses/telegram-client"

/**
 * The product seam: how a product built on the harness (the Butler is the first) tells core what it adds, so core files
 * never import product code. The image names the product's module in /opt/ouro/container-runtime.json (`product`); each
 * entry point loads it, and core asks `productFor(agentName)` for the job at hand. Each job gets one optional slot here,
 * added in the change that moves that job behind the seam.
 */
export interface OuroProduct {
  /** The seam version this product was built for; the harness refuses any other (see PRODUCT_SEAM_VERSION). */
  seamVersion: 1
  /** Static id for logs and error text. Never compared with agent names. */
  id: string
  /** The product's own running version, read once when its module loads. Leave it out when the product has no version apart from the harness's. */
  version?: string
  /** The names this product's agent answers to: its current name first, then former ones. */
  agents: readonly [string, ...string[]]
  /**
   * Prepares the product's bundle when the daemon starts (J2). Called once, before the daemon starts anything, with what
   * the daemon knows about this start. `preflight` runs before and again after container credential bootstrap, and
   * `prepareManagedBundle` runs between them; a throw from either stops the start with the error's message.
   */
  startup?(input: ProductStartupInput): ProductStartup
  /** The daemon's external-events folder as the product's host sees it, for repair steps someone follows outside the container. */
  hostExternalEventRoot?: string
  /**
   * Habits the daemon runs itself instead of waking the agent (J5), by habit name. A poke or cron fire of one of these
   * habits for this product's agent runs `run`, and the daemon records the run as it records any habit's.
   */
  habits?: Readonly<Record<string, ProductHabit>>
  /**
   * External-event sources whose events need the product's runtime ready before they wake the agent (J5), by source name.
   * The daemon checks `ready` before it claims a source's events, and the agent's process again before it runs one; a throw
   * holds the events, unclaimed, with the error's message as the repair line.
   */
  eventSources?: Readonly<Record<string, ProductEventSource>>
  /**
   * What a turn of this product's agent gets in its tool context (J4): the product's runtime for its tools, and the answer
   * gates it opts in to. Called for each private and A2A turn, and once when the Telegram sense starts. A rejection fails the turn (or the sense's start), except on an ordinary private turn (not one of the
   * product's own events), which runs without it so a gap in the product's config can't stop the agent from waking.
   */
  turnContext?(input: ProductTurnContextInput): Promise<ProductTurnContext>
  /** The product's tools, and the turns of its agent that get them (J3). */
  tools?: ProductTools
  /**
   * Whether an incident is the whole reason for a system Care's risk. Resolving such an incident, when it is the Care's
   * last open one, may clear the risk and close the Care; any other leaves the risk for the agent to review.
   */
  explainsCareRisk?(incident: CareIncidentBinding): boolean
  /**
   * The owner's standing policy as it is now, for an external event's disposition that says it follows one: the policy's
   * version and the keys it has something to say about. A throw refuses the disposition.
   */
  standingPolicy?(agentRoot: string): ProductStandingPolicy
  /** What the agent reads about itself (J7). */
  status?: ProductStatus
  /**
   * The capability profiles this product gives people by their role (J3), as `tool-profiles.json` and friend records name
   * them. Core asks for a role, never for a profile by name. One profile can't hold two roles. Without it, a friend's
   * profile gives them no role, and only the tools the profile lists.
   */
  relationships?: ProductRelationships
  /** Config the product reads by a bare name, such as a key to the house's server. Every other config key is a dotted path. */
  topLevelConfigKeys?: readonly string[]
  /** Core senses the product runs its own way (J6). */
  senses?: ProductSenses
  /** What the product's agent does for other agents over A2A beyond conversation (J8). */
  a2a?: ProductA2A
  /** The live acceptance run the product's own harness may have started, which core's senses record evidence for. */
  acceptance?: ProductAcceptance
  /** The fake house an eval turn of the product's agent runs in, so nothing reaches a live host. Used only in the eval sandbox. */
  evalHouse?(): Promise<TelegramTurnHouse>
}

/**
 * What someone is to the agent: `owner`, whom it works for; `household`, a friend the owner admitted; `event`, a turn an
 * external event started for the owner; `agentPeer`, another agent trusted as family.
 */
export type ProductRelationshipRole = "owner" | "household" | "event" | "agentPeer"

/** The capability profile id behind each role. */
export type ProductRelationships = Readonly<Record<ProductRelationshipRole, string>>

export interface ProductA2A {
  /**
   * Accept delegated commands from peers the operator granted. A delegated command runs on the owner's menu, and core
   * announces each one through `notifyPrincipal` before it runs; a rejection refuses the command. Needs `relationships`,
   * which say who the owner is.
   */
  delegation?: {
    notifyPrincipal(agentName: string, notice: ProductNotice): Promise<void>
    /**
     * The product's own tools a delegated command may use, by name, on top of core's. A relay key can be copied or misused,
     * so leave out anything that restarts, deletes or runs commands. A tool that isn't named is refused.
     */
    tools?: readonly string[]
  }
  /** File failure reports from escalation peers, and confirm each one to the owner once the running version carries its fix. */
  escalation?: boolean
}

export interface ProductStandingPolicy {
  version: number
  keys: readonly string[]
}

/** A notice for the owner: its id keeps a retry from sending it twice. */
export interface ProductNotice {
  noticeId: string
  text: string
}

/** The acceptance run in progress, as core's senses need it: its handle's digest and, when it has one, its label. */
export interface ProductAcceptanceMarker {
  scenarioHandleDigest: string
  label?: string
}

export interface ProductAcceptance {
  /** The run in progress for this agent, or null. A marker that can't be read throws. */
  marker(agentName: string): ProductAcceptanceMarker | null
  /** Runs an approved tool call inside the run, bound to its approval, so the run's evidence can name it. */
  runApproved<T>(approval: { approvalId: string; argumentDigest: string }, operation: () => T): T
  /** How a run records the owner's Telegram turns. Without it, core still signs a turn's events, as v3, and writes no receipt. */
  telegram?: ProductTelegramAcceptance
}

/** Which signing domain evidence uses. Both are in stored records, so neither changes. */
export type TelegramEvidenceVersion = "v3" | "v4"

export interface ProductTelegramAcceptance {
  /** The signing domain this run's evidence uses. */
  evidenceVersion(marker: ProductAcceptanceMarker): TelegramEvidenceVersion
  /** The one tool whose facts must answer this message in this run, in place of the model's own words, or null. */
  answeringTool(marker: ProductAcceptanceMarker, message: string): string | null
  /** Records what one finished turn did. A throw is logged and never reaches the owner. */
  recordTurn(turn: ProductTelegramTurnEvidence): Promise<void>
}

export interface ProductTelegramTurnEvidence {
  marker: ProductAcceptanceMarker
  /** The folder that holds the run's evidence: the agent's bundle. */
  agentRoot: string
  /** The key the sense signs its evidence with. */
  identityKey: string
  status: "success" | "error"
  errorCategory: string | null
  updateId: number
  messageId: string
  /** What the owner was sent, in order. */
  deliveries: ReadonlyArray<{ messageId: number; text: string }>
  /** Takes the sense's private values out of a text. */
  redact(text: string): string
  toolReceipts: ProductToolReceipts
  providerInvocationCount: number
  toolInvocationCount: number
}

export interface ProductSenses {
  telegram?: ProductTelegramSense
}

export interface ProductTelegramSense extends ProductSense {
  /**
   * Opens Telegram through a gateway that holds the bot token, instead of core reading a token from the agent's config.
   * With `waitForAuthority` it waits for a gateway that hasn't started yet; without it, that is a rejection.
   */
  openGateway?(input: ProductTelegramGatewayInput): Promise<ProductTelegramGateway>
  /**
   * How the product's agent serves its owner on Telegram. With it, core builds the owner's approvals, acceptance evidence
   * and tool context for the sense; without it, a turn is an ordinary Telegram turn.
   */
  ownerSession?(agentName: string): Promise<ProductOwnerSession>
  /** The kind of personality the agent may show in a reply, as its prompt says it: "household-butler personality". */
  personality?: string
  /** How the agent introduces itself to the owner's primary agent when it sends the owner's notices there. */
  introduction?(agentName: string): ProductIntroduction
}

/** The words that tell another agent whose notice it is relaying. */
export interface ProductIntroduction {
  /** What the owner calls the agent, mid-sentence: "the Butler". */
  name: string
  /** Who the notice is from. */
  from: string
  /** What the owner is called. */
  owner: string
  /**
   * Why every notice is for the owner. Leave it out unless it is true of each one: a reason that fits all of them tells
   * the owner nothing about the one in front of them.
   */
  why?: string
}

export interface ProductOwnerSession {
  /** The relationship profile that makes a friend this agent's owner. */
  profileId: string
  /** Runs a turn and records, on `receipts`, the digest of every tool result it used and the facts a reply may rest on. */
  collectToolReceipts<T>(operation: () => Promise<T>, receipts: ProductToolReceipts): Promise<{ result: T }>
  /** The reply to send for one tool's facts, in place of the model's own words. */
  groundedReply(toolName: string, facts: Record<string, unknown>): string
  /** Commands on the host, each approved by the owner through the gateway. */
  hostApprovals: {
    /** The tool whose calls these approvals decide; core's own approvals decide every other tool's. */
    toolName: string
    /** Null when the gateway isn't pinned to this owner, so the sense offers no host commands. */
    start(options: ProductHostApprovalOptions): ProductHostApprovals | null
  }
  /** A local door that acts as the owner in an acceptance run. */
  control(options: ProductOwnerControlOptions): { start(): Promise<void>; stop(): Promise<void> }
  /** Settles work the last run left unfinished, before the sense takes messages. The sense starts anyway when this fails. */
  recover?(context: ProductTurnContext): Promise<void>
}

export interface ProductToolReceipts {
  toolResultDigests: string[]
  toolGroundings?: ProductToolGrounding[]
}

export interface ProductToolGrounding {
  toolName: string
  resultDigest: string
  groundingDigest: string
  sourceIdentityDigest: string
  observedAt: string
  facts: Record<string, unknown>
}

/** Which session a host command was asked for in, so an approval that comes later resumes that one. */
export interface ProductHostApprovalBinding {
  agentRoot: string
  friendId: string
  requestId: string
  sessionEventId: string
  sessionKey: string
  sessionPath: string
}

export interface ProductHostApprovalOptions {
  agentRoot: string
  /** The gateway's own `hostApproval`, as the product's `openGateway` returned it. */
  hostApproval: object
  owner: { botId: string; userId: string; chatId: string }
  /** Called before the gateway sends an approval card, because the card counts as a reply to the owner's message. */
  noteCard(): void
  effectBarrier(): void
  approvalCoordinatorFactory(context: { sessionPath: string; baseSessionRevision: string }): ApprovalCoordinator
  /** The owner's current tool context for a bound session; rejects when the session is no longer the owner's. */
  resolveContext(binding: ProductHostApprovalBinding): Promise<ToolContext>
  deliver(text: string, approvalId: string): Promise<void>
}

export interface ProductHostApprovals {
  coordinator(context: { sessionPath: string; baseSessionRevision: string }): ApprovalCoordinator
  /** Settles a tap on an approval card; false when the update isn't one of its own. */
  handleUpdate(update: TelegramUpdate): Promise<boolean>
  /** Finishes approvals a restart interrupted. */
  recover(): Promise<void>
  /** Offers host commands on this owner turn, or leaves the context as it is when the gateway can't vouch for the turn. */
  offer(context: ToolContext, observation: TelegramAuthorityTransportMetadata): Promise<void>
}

export interface ProductOwnerControlOptions {
  agentRoot: string
  transport: TelegramApprovalTransport
  authorizedUserId: string
  authorizedChatId: string
  runRequest<T>(operation: () => T | Promise<T>): Promise<T>
}

export interface ProductTelegramGatewayInput {
  agentName: string
  waitForAuthority: boolean
}

export interface ProductTelegramGateway {
  credentials: TelegramGatewaySenseCredentials
  authorityTransport: TelegramGatewayTransport
  /** Checks that a protective action still holds. With it, the sense sends the fixed failsafe notice for the actions it verifies. */
  verifyProtectiveState?(action: PrivilegedProtectiveAction): Promise<{ verified: boolean; reference: string }>
}

/**
 * How a product's agent sets up one of core's senses. The daemon's sense status and the prompt's both judge readiness
 * here, so they can't disagree.
 */
export interface ProductSense {
  /** Whether the sense reads this machine's config (`runtime/machines/<machine-id>/config`) as well as the portable one. */
  needsMachineConfig: boolean
  /** Whether the sense is set up, from the agent's two runtime configs. */
  readiness(input: ProductSenseReadinessInput): ProductSenseReadiness
  /** The repair line for a sense that isn't set up. */
  repairHint(agentName: string): string
  /** The name the sense shows for the admitted owner, when the product knows it. Core says "Owner" otherwise. */
  ownerName?(agentName: string): string
  /** The text the owner actually gets for a reply to their request; core sends the reply unchanged otherwise. */
  presentOwnerReply?(agentName: string, reply: ProductOwnerReply): string
  /** The tool calls a turn on the sense must make before it may answer, for the product's own relationships. */
  turnContracts?(input: ProductTurnContractsInput): Promise<ProductTurnContracts>
}

/** What a turn's contracts are chosen from: who is asking (their relationship profile), what they asked and what the turn may call. */
export interface ProductTurnContractsInput {
  agentName: string
  profileId: string | undefined
  userMessage: string
  advertisedToolNames: readonly string[]
  activeCares: readonly CareRecord[]
  careEvidenceNow: number
}

/** One contract a turn must satisfy, in core's required-tool-calls shape. */
export type ProductRequiredToolCalls = NonNullable<RunAgentOptions["requiredToolCalls"]>

export interface ProductTurnContracts {
  /** Core combines them: the turn must satisfy every one. */
  contracts: ProductRequiredToolCalls[]
  /** What to send when the model's answer comes back empty, when a contract has one. */
  emptyResponseFallback?: () => string | undefined
}

/** A reply about to go to the owner, and the request it answers (normalised: NFKC, trimmed, lower case). */
export interface ProductOwnerReply {
  request: string | null
  text: string
}

export interface ProductSenseReadinessInput {
  /** The portable runtime config: whether it could be read, and what it holds ({} when it couldn't). */
  runtime: { ok: boolean; config: Record<string, unknown> }
  /** This machine's runtime config, the same way. */
  machine: { ok: boolean; config: Record<string, unknown> }
}

export interface ProductSenseReadiness {
  configured: boolean
  /** What the status shows: how the sense runs when it's set up, or what is missing when it isn't. */
  detail: string
}

export interface ProductTools {
  /**
   * The product's own tools. Core registers them while the product is loaded, so the collision check, the tool manifests
   * and the Ouro AX X-ray see them, but a turn is offered one only when `select` returns it.
   */
  definitions: readonly ToolDefinition[]
  /**
   * Whether this agent's turns are scoped to a relationship whenever one is known, and whenever the turn comes from outside
   * the host (any channel but inner, cli and mcp): such a turn gets only what `select` returns for it, and no tools at
   * all unless its profile holds one of the product's `relationships`.
   */
  relationshipScoped?: boolean
  /**
   * Tools for this turn's menu, before core's filters (chat-action channels, the relationship's advertised names, provider
   * capabilities). A turn scoped to a relationship starts with none, so this is its whole menu; any other turn keeps core's
   * own and gets these too. Return only registered definitions: from `input.core` or `input.mcp`, or one of `definitions`,
   * or a copy of a core tool or your own with the same handler. Anything else stops the selection. A copy takes the place of
   * the tool it copies. Of a core tool's copy only the description counts, so it can say what the tool reaches on this
   * machine. Keep the words the same while that is the same: a call is refused when its tool changed after it was offered.
   */
  select?(input: ProductToolSelectionInput): readonly ToolDefinition[]
  /**
   * The saved keys and passwords that must never reach a conversation. Core hides each one in what any tool gives back, and in
   * the copy `shell` saves of a long output, and puts `[hidden: <name>; read it into a variable]` there instead. The command
   * itself still gets the real one. A value that could be an ordinary word (under 8 characters, or a word under 16) is hidden
   * only right after a label such as `password=`. Asked before and after each call, so read them fresh each time. When this
   * throws, the tool's whole output is held back, so return an empty list when nothing is saved yet.
   */
  hiddenValues?(input: { agentName: string; agentRoot: string }): readonly ProductHiddenValue[]
  /**
   * What the agent should know about a call it makes, for core's tools too: for example, that the file it edited comes with your
   * release, which will put its own copy back. Asked just before the tool runs. Return undefined when the call is none of your
   * concern, or a callback that core asks once the call has ended, however it ended: compare what you see then with what you saw
   * before, because a tool can fail after it changed something and can say in plain text that it changed nothing. Core shows the
   * note to the agent after the result, and to nobody else: whatever reads the result, a person included, gets it without the
   * note. Answer fast, and not with a promise, in at most 1,000 characters: the rest is cut. A throw is only logged, and the call
   * goes on without a note. The note is about this call alone, so say nothing in it about a change you missed earlier. Three
   * kinds of change go without one: whatever happens after the call has ended, such as by a background command or a coding session
   * it started; by a call that waited for somebody's approval; and by the tools the engine answers itself, such as `settle` and
   * `speak`, which never ask.
   */
  resultNote?(call: ProductToolCall): (() => string | undefined) | undefined
}

export interface ProductToolCall {
  agentName: string
  agentRoot: string
  /** The tool's name, such as `edit_file`. */
  name: string
  args: Readonly<Record<string, string>>
}

export interface ProductHiddenValue {
  /** Which key it is, in words that help the agent find it, such as `Sonarr's API key`. The agent sees this. */
  name: string
  value: string
}

export interface ProductToolSelectionInput {
  /** The channel the turn runs in, when it has one. */
  channel: string | undefined
  /** Whether core scoped this turn to a relationship (see `relationshipScoped`). */
  relationshipScoped: boolean
  providerCapabilities: ReadonlySet<ProviderCapability> | undefined
  context: ProductToolSelectionContext
  /** Every tool core registers, in menu order. */
  core: readonly ToolDefinition[]
  /** The tools of the MCP servers connected to this turn. */
  mcp: readonly ToolDefinition[]
}

export type ProductToolSelectionContext = Pick<ToolContext, "agentName" | "agentRoot" | "rootHost" | "context" | "currentSession" | "currentExternalEvent"> & {
  relationshipAuthorization?: Pick<NonNullable<ToolContext["relationshipAuthorization"]>, "profileId" | "advertisedToolNames"> & Partial<NonNullable<ToolContext["relationshipAuthorization"]>>
}

export interface ProductStatus {
  /** Sections `query_active_work` adds after the live world-state, for this agent. A rejection fails the tool call. */
  activeWorkSections(input: ProductStatusInput): Promise<string>
}

export interface ProductStatusInput {
  agentName: string
  /** The section the call asked for; the product says what its sections are. */
  section?: string
  offset: number
  limit: number
}

export interface ProductTurnContextInput {
  agentName: string
  /** The sense the turn runs in: "telegram", "a2a" or "inner" for a private turn. */
  channel: string
  /** The source of the external event the turn handles, when it handles one. */
  externalEventSource?: string
}

/**
 * What a product adds to the tool context for its own tools. Core declares nothing here: the product adds its fields with
 * `declare module`, and core only carries them from `turnContext` to the tools.
 */
// eslint-disable-next-line @typescript-eslint/no-empty-object-type -- the product fills it in
export interface ProductToolContext {}

/** The part of a turn's tool context a product supplies. */
export type ProductTurnContext = Partial<Pick<ToolContext, "agentRoot" | "answerGates">> & ProductToolContext

export interface ProductEventSource {
  ready(agentName: string): Promise<void>
  /**
   * The events this source may leave in the root-owned spool, when it is the product's one privileged source. Core then takes its
   * events only from that spool, each at most once, and refuses them from any other caller.
   */
  privileged?: readonly ProductPrivilegedEventKind[]
}

/** One kind of event the product's host watch may leave in the root-owned spool. Anything else there is refused. */
export interface ProductPrivilegedEventKind {
  eventType: string
  action: string
  /** Whether the host already acted to protect the machine, so the event carries the proof of it. Otherwise it only reports what it saw. */
  protective: boolean
  /** The transition ids this kind may carry; any bounded id when left out. An observation whose id starts `recovered:` closes its incident. */
  transitionId?: RegExp
  /**
   * For a protective kind: the exact words the owner gets on Telegram when the agent could not handle the event itself. Core sends
   * them once, only after the product confirms the protection still holds. Without them the owner is not told this way.
   */
  failsafeNotice?: string
}

export interface ProductHabit {
  /** Runs the habit; the response is the poke's. A throw records the run as failed with the error's message. */
  run(input: ProductHabitRunInput): Promise<DaemonResponse>
  /**
   * Whether a cron fire must prove it came from the container's scheduler (Supercronic). Core keeps the proof: it signs the
   * cron poke's process ancestry, checks it in the daemon, consumes each fire once, and refuses an unproven cron poke.
   */
  requiresSchedulerAttestation: boolean
  /** The acceptance scenario an attested fire binds to now, or null when none is running. Core signs it into the fire and checks it on arrival. */
  attestationScenario?(agentName: string): string | null
}

/** What the daemon gives a product habit's run. */
export interface ProductHabitRunInput {
  agent: string
  habitName: string
  trigger: HabitRunTrigger
  occurrenceId?: string
  /** This run's id, as its habit-run receipt records it. */
  runnerId: string
  /** The authenticated scheduler fire that started this run, on an attested cron fire only. */
  schedulerOrigin?: SchedulerOrigin
  /** The daemon's attested snapshot of the Supercronic it supervises for this agent, or null when it runs none. */
  schedulerSnapshot(): SupercronicSupervisorSnapshot | null
  /** Files an external event through the daemon, as `external.event.submit`; throws when the daemon refuses it. */
  submitExternalEvent(input: ExternalEventInput): Promise<{ shouldWake: boolean }>
}

/** What the daemon knows about this start when it asks the product to prepare. */
export interface ProductStartupInput {
  mode: "dev" | "production"
  /** The daemon's own argv, which carries the ENTRYPOINT's `--package-managed-agent`. */
  argv: readonly string[]
  /** The bundles homed on this machine. */
  managedAgents: readonly string[]
  bundlesRoot: string
}

export interface ProductStartup {
  preflight(): void
  prepareManagedBundle(): void
}

/** What a product module exports. */
export interface OuroProductModule {
  product: OuroProduct
}
