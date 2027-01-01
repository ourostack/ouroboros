import type OpenAI from "openai";
import type { Integration, ResolvedContext, FriendStore } from "@ouro.bot/friends"
import type { BridgeRecord, BridgeSessionRef } from "../heart/bridges/store";
import type { ActiveWorkFrame } from "../heart/active-work";
import type { FlightRecorderProducedRef, HabitPermissionEnvelope, HabitSurfaceAttempt } from "../arc/flight-recorder";
import type { RsvpHabitRuntimePolicy } from "../rsvp/habit-policy";
import type { ApprovalOwnerBinding } from "../heart/approval-store";
import type { ProductToolContext } from "../heart/product/types";
import type { McpToolBinding } from "./mcp-manager";

import { fileToolDefinitions } from "./tools-files";
import { shellToolDefinitions } from "./tools-shell";
import { webToolDefinitions } from "./tools-web";
import { notesToolDefinitions } from "./tools-notes";
import { recordToolDefinitions } from "./tools-record";
import { bridgeToolDefinitions } from "./tools-bridge";
import { sessionToolDefinitions } from "./tools-session";
import { continuityToolDefinitions } from "./tools-continuity";
import { configToolDefinitions } from "./tools-config";
import { codingToolDefinitions } from "./coding/tools"
import { credentialToolDefinitions } from "./tools-credential"
import { vaultToolDefinitions } from "./tools-vault"
import { sharedLoginToolDefinitions } from "./tools-shared-logins"
import { travelToolDefinitions } from "./tools-travel";
import { userProfileToolDefinitions } from "./tools-user-profile";
import { stripeToolDefinitions } from "./tools-stripe";
import { flightToolDefinitions } from "./tools-flight";
import { attachmentToolDefinitions } from "./tools-attachments";
import { tripToolDefinitions } from "./tools-trip"
import { a2aToolDefinitions } from "./tools-a2a"
import { commerceToolDefinitions } from "./tools-commerce"
import { awaitingToolDefinitions } from "./tools-awaiting"
import { failureReportsToolDefinition, reportFailureToolDefinition } from "./tools-escalation"
import { obligationToolDefinitions } from "./tools-obligations"
import { evolutionToolDefinitions } from "./tools-evolution"
import { runtimeToolDefinitions } from "./tools-runtime"
import { orientationToolDefinitions } from "./tools-orientation"
import { rsvpToolDefinitions } from "./tools-rsvp"
import { habitToolDefinitions } from "./tools-habits"
import { telegramContactToolDefinition } from "./tools-telegram-contacts"
import { friendLinkToolDefinition } from "./tools-friend-link"
import type { OrientationFrame } from "../heart/orientation-frame"
// Re-export flow tools for consumers that import them from tools-base
export { ponderTool, observeTool, settleTool, restTool, speakTool } from "./tools-flow";

// Re-export renderInnerProgressStatus for consumers
export { renderInnerProgressStatus } from "./tools-session";
export { routineActionDenied, SELF_FRIEND_ID } from "./relationship-authorization";

export interface CodingFeedbackTarget {
  send: (message: string) => Promise<void>;
}

/** Where the agent's reply lands: where the app would put it, in the main chat, or as a reply to one message. */
export type ReplyTargetSelection =
  | { target: "current_lane" }
  | { target: "top_level" }
  | { target: "thread"; messageId: string }

/** What the agent asks for; a thread reply without a message answers the message that started the turn. */
export type ReplyTargetRequest =
  | { target: "current_lane" }
  | { target: "top_level" }
  | { target: "thread"; messageId?: string }

/**
 * What the agent can do in the chat this turn came from. Each sense binds it per turn; a missing method means the app
 * can't. A left-out message id means the message that started the turn.
 */
export interface ChatActions {
  react?: (emoji: string, messageId?: string) => Promise<string>;
  setReplyTarget?: (request: ReplyTargetRequest) => string;
  /** Sends a local file into this chat; resolves to what the agent should hear about it, and throws if it didn't go. */
  sendFile?: (path: string, caption: string) => Promise<string>;
}

/** A sense's own chat actions, which always name the message. */
export interface SenseChatActions {
  react?: (emoji: string, messageId: string) => Promise<string>;
  setReplyTarget?: (selection: ReplyTargetSelection) => string;
  sendFile?: ChatActions["sendFile"];
}

export interface VoiceCallAudioRequest {
  source?: "tone" | "url" | "file";
  url?: string;
  path?: string;
  label?: string;
  toneHz?: number;
  durationMs?: number;
}

export interface VoiceCallAudioResult {
  label: string;
  durationMs: number;
  toolResult?: string;
}

export interface VoiceCallControl {
  requestEnd: (reason?: string) => Promise<void> | void;
  playAudio?: (request: VoiceCallAudioRequest) => Promise<VoiceCallAudioResult> | VoiceCallAudioResult;
}

export interface HabitSessionToolContext {
  runId?: string;
  habitName?: string;
  sessionPath?: string;
  pendingDir?: string;
  permissionEnvelope: HabitPermissionEnvelope;
  rsvpPolicy?: RsvpHabitRuntimePolicy;
  friendStore?: FriendStore;
  recordProducedRef?: (ref: FlightRecorderProducedRef) => void;
  recordSurfaceAttempt?: (attempt: HabitSurfaceAttempt) => void;
  recordError?: (error: string) => void;
  readonly noSend?: true;
}

/** An image a tool returns alongside its text result (base64 data, not a data URL). */
export interface ToolResultImage {
  data: string
  mimeType: string
}

export interface ToolContext extends ProductToolContext {
  /** The current turn's lifetime, not the lifetime of an explicitly backgrounded job. */
  readonly signal?: AbortSignal;
  /** Set by the engine for one tool call: hands images from the result to the model. */
  attachToolImages?: (images: ToolResultImage[]) => void;
  /** Set by whoever writes the agent's message for one tool call: takes the product's note on it, which goes after the result there and nowhere else. */
  attachResultNote?: (note: string) => void;
  /** Set by the engine for one tool call: called once every guard has passed, just before the handler runs. */
  beforeHandler?: () => void | Promise<void>;
  /** Tools whose "before you do this" note this turn has already shown; core starts one set per turn. */
  readonly notesShown?: Set<string>;
  /** A validated immutable terminal locator, not relationship authority. */
  readonly currentShepherdSurface?: import("../senses/shepherd/surface").ShepherdSession;
  /** Trusted turn-local subtraction from the normal engine menu; never grants a tool. */
  readonly allowedEngineTools?: readonly string[];
  graphToken?: string;
  adoToken?: string;
  githubToken?: string;
  /** Connections whose sign-in the sense knows cannot start, with the reason to tell the person. */
  oauthUnavailable?: Readonly<Record<string, string>>;
  /** Logical OAuth services whose adapter can actually start sign-in this turn; a no-op signin is not capability. */
  oauthAvailable?: readonly string[];
  signin: (connectionName: string) => Promise<string | undefined>;
  context?: ResolvedContext;
  friendStore?: FriendStore;
  summarize?: (transcript: string, instruction: string) => Promise<string>;
  codingFeedback?: CodingFeedbackTarget;
  tenantId?: string;
  // Bot Framework API client for proactive messaging (Teams channel only).
  // Provides conversations.create() and conversations.activities().create().
  // Uses `unknown` wrapper to avoid coupling to @microsoft/teams.api types.
  botApi?: {
    id: string;
    conversations: unknown;
  };
  chatActions?: ChatActions;
  currentSession?: BridgeSessionRef;
  /**
   * Set only by the private runtime for a turn that is ticking exactly one await. The inbound pipeline replaces
   * `currentSession` with the private-runtime session, so this carries the await's own relationship binding instead.
   */
  readonly awaitTick?: Readonly<{ awaitName: string; friendId: string; channel: string; key: string; requestId: string | null }>;
  activeBridges?: BridgeRecord[];
  activeWorkFrame?: ActiveWorkFrame;
  supportedReasoningEfforts?: readonly string[];
  setReasoningEffort?: (level: string) => void;
  delegatedOrigins?: import("../arc/attention-types").AttentionItem[];
  voiceCall?: VoiceCallControl;
  orientationFrame?: OrientationFrame;
  /** Immutable locator for the durable v1 capture that started this turn. */
  readonly currentIngressEvidence?: Readonly<{
    schemaVersion: 1;
    provider: "bluebubbles";
    captureKeyHash: string;
  }>;
  readonly currentExternalEvent?: Readonly<import("../heart/external-events/router").ExternalEventLeaseContext>;
  readonly externalEventAuthority?: Readonly<{
    authorizeDisposition(input: {
      event: import("../heart/external-events/router").ExternalEventLeaseContext;
      classification: string;
      decision: string;
      stewardPolicy: import("../heart/external-events/router").ExternalEventDisposition["stewardPolicy"];
      nextWake: string;
      wakeAt: string | null;
      awaitId: string | null;
      careId: string | null;
      actionRefs: string[];
      verificationRefs: string[];
    }): { allowed: boolean; reason: string };
    recordCommittedDisposition?(event: import("../heart/external-events/router").ExternalEventLeaseContext): void;
  }>;
  readonly externalEventEffects?: Readonly<{
    /** relatedEvents are the rest of the dispatched batch; one owner message speaks for the whole batch. */
    deliverOwnerDecision(input: {
      source: string; eventId: string; generation: number; text: string;
      relatedEvents: Array<{ source: string; eventId: string; generation: number }>;
    }): Promise<import("../heart/external-events/router").ExternalEventOwnerMessage>;
  }>;
  /** Irrevocable per-turn capability reduction used by transport-safe probes. */
  readonly noSend?: true;
  habitSession?: HabitSessionToolContext;
  /** Set only on autonomous private-runtime turns (no person present); absent on owner-initiated turns. */
  /** The name of the await this turn ticks, set by the private runtime for every await turn (relationship or system). */
  readonly autonomousAwaitName?: string;
  /** The private wake has seen this watch and all peer corrections to it. */
  readonly awaitNoteIsCurrent?: (file: import("../heart/awaiting/await-parser").AwaitFile) => boolean;
  readonly autonomousTurnKind?: "await" | "habit" | "external-event" | "instinct" | "scheduler";
  /**
   * Where the turn came from, set by the code that starts it and never by a caller: "sense-ingress" for a person's
   * message a sense received (BlueBubbles), "socket" for a turn a daemon socket client asked for (agent.senseTurn,
   * agent.ask, MCP send_message). The socket's caller picks its own friendId and channel, so nothing that must know a
   * person is present may trust those on a "socket" turn (mailbox design §3.4).
   */
  readonly turnOrigin?: "sense-ingress" | "socket";
  daemonSocketPath?: string;
  agentName?: string;
  agentRoot?: string;
  /** The product's own way to its host for this turn. Opaque to core: the product sets it, reads it and owns its shape. */
  rootHost?: object;
  readonly toolSelection?: ToolSelection;
  readonly selectCurrentTools?: () => ToolSelection;
  currentUserMessage?: string;
  /** Exact attachments bound to the current ingress; when present, attachment tools fail closed outside it. */
  attachmentIds?: readonly string[];
  /** Relationship-scoped capability envelope: advertise narrowly, then revalidate at execution. */
  relationshipAuthorization?: {
    readonly requestId?: string;
    readonly profileId?: string;
    /** Another agent's key asked for this turn in the owner's name (see RelationshipAuthorizationEvaluator). */
    readonly relayed?: boolean;
    readonly resolveCurrent?: () => Promise<NonNullable<ToolContext["relationshipAuthorization"]>>;
    authorizedContextScopes: readonly string[];
    advertisedToolNames: readonly string[];
    authorizeTool(name: string, args: Record<string, string>): { allowed: true; receiptId: string; profileVersion?: number; friendId?: string; profileId?: string; requestId?: string | null } | { allowed: false; reason: string } | Promise<{ allowed: true; receiptId: string; profileVersion?: number; friendId?: string; profileId?: string; requestId?: string | null } | { allowed: false; reason: string }>;
    readonly actor?: Readonly<{ friendId: string; trustLevel: import("@ouro.bot/friends").TrustLevel; sessionEventId: string }>;
  };
  /** Delivery checks on settle answers, opted in by the product. `sourceGrounding` names its own ways to look a work up. Absent means off. */
  answerGates?: { sourceGrounding?: import("../heart/source-grounding").WorkLookups; brevity?: boolean };
  /** Set only by the A2A server after it admitted a delegated principal command. */
  readonly delegatedCommand?: Readonly<import("../a2a/delegated-command").DelegatedCommandContext>;
  commerceAuthority?: {
    checkoutId: string;
    reservationToken: string;
  };
  /** Immutable standing-policy selection made before this exact tool dispatch. The requester's shape is the product's own. */
  routineActionSelection?: Readonly<
    | { kind: "standing"; agentRoot: string; key: string; target: string; expectedPolicyVersion: number; expectedDesiredStateVersion: number; expectedGrantVersion: number; requester: object; authorizationVersion: number }
    | { kind: "denied"; reason: string }
  >;
  /** Set by core only while it runs a call the owner approved, for a tool that declares `ownerApproval`: what the approval is bound to. */
  ownerApproval?: Readonly<{
    approvalId: string;
    agentRoot: string;
    sessionPath: string;
    ownerBinding: Readonly<ApprovalOwnerBinding>;
    argumentDigest: string;
    target: Readonly<{ id: string; name: string }>;
  }>;
  telegramContactManager?: {
    list(input: { actorFriendId: string }): Promise<{ contacts: unknown[]; blocked: unknown[] }>;
    revoke(input: { actorFriendId: string; friendId: string }): Promise<{ revoked: true; friendId: string }>;
    unblock(input: { actorFriendId: string; admissionId: string }): Promise<{ unblocked: true; admissionId: string }>;
  };
}

export { withCode } from "./tool-error-code";

export type ToolHandler = (args: Record<string, string>, ctx?: ToolContext) => string | Promise<string>;
export type ToolMutationKind = "none" | "private_attention_write" | "durable_state_write" | "external_side_effect"
export type ToolHighRiskMutationKind = Exclude<ToolMutationKind, "none">

export type ToolRiskProfile =
  | { mutates: "none"; risk: "low"; reason?: string }
  | { mutates: ToolHighRiskMutationKind | readonly ToolHighRiskMutationKind[]; risk: "high"; reason: string }

export type ToolRiskProfileResolver = (args: Record<string, string>) => ToolRiskProfile

export type ToolApprovalPolicy =
  | { kind: "not_required" }
  | {
      kind: "required"
      policyId: string
      actionClass: string
      requiresSoleCall: true
    }

/**
 * For a tool whose Telegram approval counts only for the request the owner made it in. Core binds the approval to that request and
 * checks again, before the call runs, that the owner, the session and the request are still the same; the tool says who may
 * ask and what exactly the call acts on. Core refuses the call when either can't be answered.
 * A frontend's approvals bind no request, so they don't run this check; the tool's handler must hold there by itself.
 */
export interface ToolOwnerApproval {
  /**
   * Checks the live request against the owner's current relationship. Without `binding`, answers what to bind a new
   * approval to; with it, allows only the request that binding names.
   */
  authorize(args: Record<string, unknown>, ctx: ToolContext | undefined, binding?: Readonly<ApprovalOwnerBinding>): Promise<{ allowed: true; binding: ApprovalOwnerBinding } | { allowed: false; reason: string }>
  /** The one thing the approved call acts on, as it is now. */
  resolveTarget(args: Record<string, unknown>, ctx: ToolContext): Promise<{ ok: true; target: { id: string; name: string } } | { ok: false; reason: string }>
}

export type ToolApprovalPolicyResolver = (args: Record<string, unknown>) => ToolApprovalPolicy

/** What can go wrong at a tool, as the model reads it: the census's `ErrorCard`. */
export interface ToolErrorCard {
  code: string;
  means: string;
  fix: string;
}

/**
 * A tool's Ouro AX declaration: the census's `DoorCard`, with the tool's id `tool:<name>`. `when` says when a model
 * should pick this tool over its neighbours; `effect` is its consent class, and `consequential` is for exactly the
 * tools with an `approvalPolicy`, whose `confirm` is the approval question, with `<argument>` where the call's own goes. A bare schema with no definition (an
 * engine tool) keeps its card in its module's exported `toolCards` list instead.
 */
export interface ToolDoorCard {
  id: `tool:${string}`;
  group: string;
  /**
   * One line of 6 to 200 characters saying when to pick this over its neighbours, with at least three words that aren't
   * in its name or description, and none of "always", "never", "do not", "use this whenever" or "you must".
   * `npm run check:cards` checks it.
   */
  when: string;
  effect: "read" | "write" | "consequential" | "person-only";
  errors: readonly ToolErrorCard[];
  destructive?: true;
  idempotent?: true;
  confirm?: string;
  /** The decision, issue or policy that asked for this tool's approval step; the Ouro AX X-ray's `tools.approval-source` reads it. */
  approvalSource?: string;
  eager?: true;
}

export interface ToolDefinition {
  tool: OpenAI.ChatCompletionFunctionTool;
  /** The tool's Ouro AX card, which the AX census checks (ax/census.config.json). */
  ax: ToolDoorCard;
  handler: ToolHandler;
  integration?: Integration;
  requiredCapability?: import("../heart/core").ProviderCapability;
  summaryKeys?: string[];
  riskProfile?: ToolRiskProfile | ToolRiskProfileResolver;
  approvalPolicy?: ToolApprovalPolicyResolver;
  /**
   * For a tool that needs approval: whether a standing grant already covers this exact call. A standing selection runs it
   * without asking, a denied one refuses it without asking, and null asks for the approval as usual.
   */
  standingGrant?(args: Record<string, unknown>, ctx?: ToolContext): Promise<ToolContext["routineActionSelection"] | null>;
  /**
   * For a tool that needs approval: checks that an approved call's result shows the effect the person approved. A throw
   * of `ApprovalExecutionFailedError` records the call as failed, with the error's message.
   */
  verifyApproved?(result: string): void;
  /** For a tool that needs approval: binds each Telegram approval to the owner's own request, checked again before the call runs. */
  ownerApproval?: ToolOwnerApproval;
  terminalProjection?: {
    mode: "verbatim";
    requiresSoleCall: true;
  };
  /** For first-class MCP tools: the server this tool belongs to. */
  mcpServer?: string;
  mcpBinding?: McpToolBinding;
  /**
   * For an MCP tool whose server or name says it only looks things up. It decides only whether a repeated call counts as
   * getting somewhere, never what the tool may do: the server's word isn't trusted for that, so `riskProfile` stays as it is.
   */
  looksUp?: true;
  /**
   * The tool's own admission check. The dispatcher calls it after the arguments pass the advertised schema and before
   * relationship authorization and the handler, and a throw rejects the call before the handler, with the error's message.
   */
  authorize?(ctx: ToolContext | undefined, args: Record<string, unknown>): Promise<void>;
  /**
   * Set only on a tool whose `authorize` also authorizes the turn's relationship itself (the root-host tool, whose
   * authorization records the relationship's receipt and binds to the selected definition). The dispatcher then doesn't
   * ask the relationship again, checks the call against the turn's own selection instead of a fresh one, and a selection
   * keeps the very definition it was given (not a frozen copy). It needs `authorize`; without it nothing changes.
   */
  authorizesRelationship?: true;
}

export interface ToolSelection {
  readonly ordinary: readonly ToolDefinition[];
  readonly engine: readonly OpenAI.ChatCompletionFunctionTool[];
}

export type ToolExecutionOutcome =
  | { kind: "handler_succeeded"; text: string }
  | { kind: "rejected_before_handler" | "handler_failed" | "handler_indeterminate"; text: string; error?: unknown };

// Combined base tool definitions — assembled from category modules.
// Order preserved: files, shell, notes, bridge, session, continuity, config, coding.
export const baseToolDefinitions: ToolDefinition[] = [
  ...fileToolDefinitions,
  ...shellToolDefinitions,
  ...webToolDefinitions,
  ...notesToolDefinitions,
  ...recordToolDefinitions,
  ...bridgeToolDefinitions,
  ...sessionToolDefinitions,
  ...continuityToolDefinitions,
  ...configToolDefinitions,
  ...codingToolDefinitions,
  ...credentialToolDefinitions,
  ...vaultToolDefinitions,
  ...sharedLoginToolDefinitions,
  ...travelToolDefinitions,
  ...userProfileToolDefinitions,
  ...stripeToolDefinitions,
  ...flightToolDefinitions,
  ...attachmentToolDefinitions,
  ...tripToolDefinitions,
  ...a2aToolDefinitions,
  ...commerceToolDefinitions,
  ...awaitingToolDefinitions,
  reportFailureToolDefinition,
  failureReportsToolDefinition,
  ...obligationToolDefinitions,
  ...evolutionToolDefinitions,
  ...orientationToolDefinitions,
  ...runtimeToolDefinitions,
  ...rsvpToolDefinitions,
  ...habitToolDefinitions,
  telegramContactToolDefinition,
  friendLinkToolDefinition,
];

// Convenience array of just the tool schemas (no handler/integration metadata).
// Used by consumers that need the OpenAI function-tool format.
export const tools: OpenAI.ChatCompletionFunctionTool[] = baseToolDefinitions.map((d) => d.tool);
