import OpenAI from "openai";
import {
  getContextConfig,
} from "./config";
import { loadAgentConfig } from "./identity";
import { learnContextWindow } from "./model-limits";
import { sourceGroundingFinding, type TurnToolRecord } from "./source-grounding";
import { briefStyleRequested, briefStyleViolation, savedCommunicationPreference } from "./reply-style";
import { FIND_TOOLS_NAME, buildToolCatalog, formatFindToolsReply, formatLoadedDoors, namesLoadedInHistory, partitionCatalog, recordFindTools, searchCatalog } from "../repertoire/tool-catalog";
import { isGuest } from "../repertoire/guest-tools";
import { findToolsSkillNote } from "../repertoire/skill-search";
import { declaredTools } from "../repertoire/skill-summaries";
import { APPROVAL_UNAVAILABLE_REJECTION, approvalPolicyForToolName, classifyApprovalForInvocation, executeTool, preflightToolCall, summarizeArgs, buildToolResultSummary, selectToolsForChannel, reduceToolSelection, ToolSelectionError, riskProfileForToolName, resolveToolDefinition, turnAdmitsTool } from "../repertoire/tools";
import { collectResultNotes, splitResultNotes } from "../repertoire/result-notes";
import { shellCommandLooksUp } from "../repertoire/guardrails";
import type { HabitSessionToolContext, ToolContext, ToolResultImage, ToolSelection } from "../repertoire/tools-base";
import { withCode } from "../repertoire/tools-base";
import { FLOW_TOOL_REFUSALS, SETTLE_CHECK_BACK_CADENCE } from "../repertoire/tools-flow";
import { heldCallsNotRun, heldCallsReminder, listHeldCalls, neverRan, NEVER_RAN_RESULT, type PausedHeldCalls } from "./held-calls";
import { createKeepInTouch, isHeldWork, offersMidTurnSpeech, type KeepInTouch } from "./keep-in-touch";
import { buildToolImagesMessage, canModelSeeToolImages, TOOL_IMAGES_INTRO, toolImagesNote, type ToolCallImages } from "./tool-images";
import { digestJson, validateAdvertisedToolArguments } from "../repertoire/tool-arguments";
import { shellCommandOnlyReads } from "../repertoire/guardrails";
import type { ApprovalContinuationClaim, ApprovalRecord, JsonObject } from "./approval-store";
import { APPROVAL_TERMINAL_TEXT, DIRECT_REPLY_DELIVERED, materializeApprovalTerminal, PROVIDER_NOTE, STEP_LIMIT_AUTO_CONTINUE_PROMPT } from "./session-events";
import { digestApprovalToolDefinition, NO_ACTION_TAKEN } from "./tool-approval";
import type { ApprovalSuspensionCheckpoint } from "./tool-approval";
import { getChannelCapabilities, channelToFacing, type Facing } from "@ouro.bot/friends"
import type { AssistantMessageWithReasoning, ResponseItem } from "./streaming";
import { sendableToolCall, sendableToolFunction, SettleFinalizationCallbackError } from "./streaming";
import { emitNervesEvent } from "../nerves/runtime";
import type { TurnResult } from "./streaming";
import type { UsageData } from "../mind/context";

export type ToolCallBoundaryCall = { id: string; name: string; arguments: string }
export type ToolCallBoundaryReceipt = { name: string; reason: "profile_excluded" | "invalid_arguments" | "dependency_rejected" | "dispatched"; globallyResolvable: boolean; invoked: boolean; sideEffect: boolean }

// 64 characters: Copilot 2026-12-27, keep a refusal quote to one tool name; derived from OpenAI's documented name limit.
const REFUSAL_QUOTE_LIMIT = 64

function refusedCallReplayNote(call: ToolCallBoundaryCall, callableNames: ReadonlySet<string>): string {
  const replay = sendableToolFunction(call)
  let note = ""
  // Neither field is trusted. Only repeat a name we offered (possibly qualified with functions.) or bare JSON punctuation.
  if (call.name !== replay.name) {
    const known = callableNames.has(call.name) || callableNames.has(call.name.replace(/^functions\./, ""))
    note += known && call.name.length <= REFUSAL_QUOTE_LIMIT
      ? `\nOriginal tool name: ${JSON.stringify(call.name)} (replayed as ${JSON.stringify(replay.name)}).`
      : "\nThe replay uses a substitute tool name."
  }
  if (call.arguments !== replay.arguments) {
    note += call.arguments.length <= REFUSAL_QUOTE_LIMIT && /^[{}[\],:]*$/.test(call.arguments)
      ? `\nOriginal arguments: ${JSON.stringify(call.arguments)} (replayed as ${JSON.stringify(replay.arguments)}).`
      : "\nThe replay uses substitute arguments."
  }
  return note
}

export function validateToolCallBatchAtProductionBoundary(calls: ToolCallBoundaryCall[], activeTools: OpenAI.ChatCompletionFunctionTool[]) {
  const callIdCounts = new Map<string, number>()
  for (const call of calls) callIdCounts.set(call.id, (callIdCounts.get(call.id) ?? 0) + 1)
  return calls.map((call) => {
    if (callIdCounts.get(call.id)! !== 1) return { call, error: "duplicate tool call id" } as const
    const advertised = activeTools.find((tool) => tool.function.name === call.name)
    if (!advertised || !advertised.function.parameters || typeof advertised.function.parameters !== "object") return { call, error: "tool was not advertised with a valid argument schema" } as const
    const validated = validateAdvertisedToolArguments(call.arguments, advertised.function.parameters)
    return validated.ok ? { call, advertised, validated: validated.value } as const : { call, error: validated.reason } as const
  })
}

import { trimMessages } from "../mind/context";
import { estimateTokensForMessages, isImageContentPart, learnTokenScale, tokenScale } from "../mind/token-estimate";
import { withdrawDeferredReturn } from "../mind/pending";
import {
  applyPromptBudget,
  assessRequiredPromptEvidenceBudget,
  type RequiredPromptEvidence,
} from "../mind/prompt-budget";
import { buildSystem, flattenSystemPrompt, pendingMessageLine } from "../mind/prompt";
import type { BuildSystemOptions, SystemPrompt } from "../mind/prompt";
import type { McpTurnView } from "../repertoire/mcp-manager";
import { TurnToolServers } from "./turn-tool-servers";
import type { Channel } from "../mind/prompt";
import { createKeptNotesJudge, injectKeptNotes } from "./kept-notes";
import { extractProviderErrorDetails, summarizeProviderError } from "./providers/error-classification";
import { createAnthropicProviderRuntime } from "./providers/anthropic";
import { createAzureProviderRuntime } from "./providers/azure";
import { createMinimaxProviderRuntime } from "./providers/minimax";
import { createOpenAICodexProviderRuntime } from "./providers/openai-codex";
import { createGithubCopilotProviderRuntime } from "./providers/github-copilot";
import { createOpenAICompatibleProviderRuntime } from "./providers/openai-compatible";
import type { SteeringFollowUpEffect } from "./turn-coordinator";
import type { ActiveWorkFrame } from "./active-work";
import {
  buildOrientationFrame,
  renderOrientationFrame,
  type OrientationFrame,
} from "./orientation-frame";
import type { DelegationDecision } from "./delegation";
import type { InnerJob } from "./daemon/thoughts";
import { getAgentName, getAgentRoot } from "./identity";
import { requestPrivateWake } from "./daemon/socket-client";
import { createObligation, createReturnObligation, generateObligationId, readReturnObligation } from "../arc/obligations";
import { createToolLoopState, detectToolLoop, recordToolOutcome } from "./tool-loop";
import { advancePonderPacket, createPonderPacket, findHarnessFrictionPacket, revisePonderPacket, type PonderPacket, type PonderPacketKind } from "../arc/packets";
import { createToolFrictionLedger, rewriteToolResultForModel } from "./tool-friction";
import { fitToolOutputForModel } from "./tool-output-budget";
import { shieldDelegatedBanner } from "../a2a/delegated-command";
import { getDefaultModelForProvider, getProviderModelMismatchMessage } from "./provider-models";
import {
  readProviderCredentialRecord,
  refreshProviderCredentialPool,
  type ProviderCredentialRecord,
} from "./provider-credentials";
import type { ProviderLane } from "./provider-lanes";
import { readProviderLaneReadiness, recordProviderLaneReadiness, type ProviderReadinessCacheLookup } from "./provider-readiness-cache";
import {
  coolDownProviderEntry,
  fallsBackOn,
  chainMayRecoverSoon,
  firstReadyChainIndex,
  nextReadyChainIndex,
  noteProviderChainFailed,
  waitsOnAPerson,
  noteProviderServed,
  providerFallbackChain,
  type ProviderChainEntry,
} from "./provider-fallback";
import { printedCallCorrection } from "./printed-tool-calls";
import { resolveHabitReturnRoute } from "./habits/habit-session";
import {
  ProviderAttemptAbortError,
  runProviderAttempt,
} from "./provider-attempt";
import type { AgentProviderVisibility } from "./provider-visibility";
import { refreshOpenAICodexProviderCredentials } from "./providers/openai-codex-token";
import { TurnTally, emitTurnSummary, tallyToolEnds } from "./turn-summary";

export type ProviderId = "azure" | "anthropic" | "minimax" | "openai-codex" | "github-copilot" | "openai-compatible" | "openai-compatible-gemini";

export type ProviderCapability = "reasoning-effort" | "phase-annotation" | "approval-continuation";

export type ProviderErrorClassification =
  | "auth-failure"
  | "usage-limit"
  | "rate-limit"
  | "server-error"
  | "network-error"
  | "unknown";

export interface CompletionMetadata {
  answer: string;
  intent: "complete" | "blocked" | "direct_reply";
}

export type SettleOutputMode = "retractable_buffer" | "final_only";

export interface ProviderRuntime {
  id: ProviderId;
  model: string;
  client: unknown;
  capabilities: ReadonlySet<ProviderCapability>;
  supportedReasoningEfforts?: readonly string[];
  streamTurn(request: ProviderTurnRequest): Promise<TurnResult>;
  appendToolOutput(callId: string, output: string): void;
  resetTurnState(messages: OpenAI.ChatCompletionMessageParam[]): void;
  /** The provider's own report of this model's context window, when it has one. */
  fetchContextWindow?(signal?: AbortSignal): Promise<number | undefined>;
  /** Minimal API call to verify credentials work. Throws on failure. */
  ping(signal?: AbortSignal): Promise<void>;
  classifyError(error: Error): ProviderErrorClassification;
}

export interface ProviderTurnRequest {
  messages: OpenAI.ChatCompletionMessageParam[];
  activeTools: OpenAI.ChatCompletionFunctionTool[];
  callbacks: ChannelCallbacks;
  signal?: AbortSignal;
  traceId?: string;
  toolChoiceRequired?: boolean;
  reasoningEffort?: string;
  eagerSettleStreaming?: boolean;
  /**
   * Every door the catalog held back this step, loaded or not. A provider with native deferral (Anthropic) sends them
   * all, marked deferred, so its tool list stays the same all conversation; others ignore it and send `activeTools`.
   */
  deferredTools?: OpenAI.ChatCompletionFunctionTool[];
  /** Structured system prompt for providers that support cache_control (e.g. Anthropic). */
  systemPrompt?: SystemPrompt;
}

interface ProviderRegistry {
  resolve(provider: ProviderId, model: string, credential: ProviderCredentialRecord, owner?: RuntimeAgentScope): ProviderRuntime | null;
}

/** The agent a runtime bills for; a github-copilot account pool keeps its state and switch log per agent. */
interface RuntimeAgentScope {
  agentName: string;
  agentRoot: string;
}

interface ProviderRuntimeFactoryCache {
  fingerprint: string;
  create: () => ProviderRuntime | null;
}

// Cache only immutable provider construction inputs. ProviderRuntime owns
// mutable per-turn state (for example Responses nativeInput), so every caller
// must receive a fresh instance even when its binding fingerprint is unchanged.
const _providerRuntimeFactories: Record<Facing, ProviderRuntimeFactoryCache | null> = {
  human: null,
  agent: null,
};

interface RuntimeProviderBinding {
  lane: ProviderLane;
  provider: ProviderId;
  model: string;
}

type RuntimeOwner = NonNullable<Parameters<typeof loadAgentConfig>[0]>

interface RuntimeReadinessContext {
  lookup: ProviderReadinessCacheLookup;
  secrets: string[];
}

const runtimeReadinessContexts = new WeakMap<ProviderRuntime, RuntimeReadinessContext>();

function providerLaneForFacing(facing: Facing): ProviderLane {
  return facing === "human" ? "outward" : "inner";
}

function resolveRuntimeProviderBinding(facing: Facing, owner?: RuntimeOwner): RuntimeProviderBinding {
  const lane = providerLaneForFacing(facing);
  const config = loadAgentConfig(owner);
  const facingConfig = facing === "human" ? config.humanFacing : config.agentFacing;
  return { lane, provider: facingConfig.provider, model: facingConfig.model };
}

async function getProviderRuntimeFingerprint(facing: Facing, owner?: RuntimeOwner): Promise<{ binding: RuntimeProviderBinding; fingerprint: string; credential: ProviderCredentialRecord }> {
  const agentName = owner?.agentName ?? getAgentName();
  const binding = resolveRuntimeProviderBinding(facing, owner);
  const credential = await readProviderCredentialRecord(agentName, binding.provider);
  if (!credential.ok) {
    throw new Error([
      `${binding.lane} provider ${binding.provider} (${binding.model}) has no credentials for ${agentName}.`,
      credential.error,
      `Run \`ouro auth --agent ${agentName} --provider ${binding.provider}\`.`,
    ].join("\n"));
  }
  let record = credential.record;
  if (binding.provider === "openai-codex") {
    const refresh = await refreshOpenAICodexProviderCredentials(agentName, {
      record,
      reason: "runtime-init",
    });
    if (refresh.ok) {
      record = refresh.record;
    }
  }
  return {
    binding,
    fingerprint: JSON.stringify({
      ...(owner ? { agentName: owner.agentName, agentRoot: owner.agentRoot } : {}),
      lane: binding.lane,
      provider: binding.provider,
      model: binding.model,
      credentialRevision: record.revision,
    }),
    credential: record,
  };
}

export function createProviderRegistry(): ProviderRegistry {
  return {
    resolve(provider: ProviderId, model: string, credential: ProviderCredentialRecord, owner?: RuntimeAgentScope): ProviderRuntime | null {
      const providerConfig = { ...credential.config, ...credential.credentials };
      switch (provider) {
        case "azure":
          return createAzureProviderRuntime(model, providerConfig as unknown as Parameters<typeof createAzureProviderRuntime>[1]);
        case "anthropic":
          return createAnthropicProviderRuntime(model, providerConfig as unknown as Parameters<typeof createAnthropicProviderRuntime>[1]);
        case "minimax":
          return createMinimaxProviderRuntime(model, providerConfig as unknown as Parameters<typeof createMinimaxProviderRuntime>[1]);
        case "openai-codex":
          return createOpenAICodexProviderRuntime(model, providerConfig as unknown as Parameters<typeof createOpenAICodexProviderRuntime>[1]);
        case "github-copilot":
          return createGithubCopilotProviderRuntime(model, providerConfig as unknown as Parameters<typeof createGithubCopilotProviderRuntime>[1], owner);
        case "openai-compatible":
        case "openai-compatible-gemini":
          return createOpenAICompatibleProviderRuntime(provider, model, providerConfig as unknown as Parameters<typeof createOpenAICompatibleProviderRuntime>[2]);
      }
    },
  };
}

export async function getProviderRuntime(facing: Facing = "human", owner?: RuntimeOwner): Promise<ProviderRuntime> {
  const scope = owner ? { agentName: owner.agentName, agentRoot: owner.agentRoot } : undefined
  let runtime: ProviderRuntime | null = null;
  let readinessContext!: RuntimeReadinessContext;
  try {
    const { binding, fingerprint, credential } = await getProviderRuntimeFingerprint(facing, scope);
    const agentName = scope?.agentName ?? getAgentName();
    readinessContext = {
      lookup: { ...binding, agentName, agentRoot: scope?.agentRoot ?? getAgentRoot(agentName), credentialRevision: credential.revision },
      secrets: Object.values(credential.credentials).filter((value): value is string => typeof value === "string"),
    };
    const cached = _providerRuntimeFactories[facing];
    if (!cached || cached.fingerprint !== fingerprint) {
      const agentName = scope?.agentName ?? getAgentName();
      const runtimeOwner = { agentName, agentRoot: scope?.agentRoot ?? getAgentRoot(agentName) };
      const create = () => createProviderRegistry().resolve(binding.provider, binding.model, credential, runtimeOwner);
      runtime = create();
      _providerRuntimeFactories[facing] = runtime ? { fingerprint, create } : null;
    } else {
      runtime = cached.create();
    }
  } catch (error) {
    const msg = error instanceof Error ? error.message : String(error);
    emitNervesEvent({
      level: "error",
      event: "engine.provider_init_error",
      component: "engine",
      message: msg,
      meta: { facing },
    });
    // eslint-disable-next-line no-console -- pre-boot guard: provider init failure
    console.error(`\n[fatal] ${msg}\n`);
    throw error instanceof Error ? error : new Error(msg);
  }

  if (!runtime) {
    const msg = "provider runtime could not be initialized.";
    emitNervesEvent({
      level: "error",
      event: "engine.provider_init_error",
      component: "engine",
      message: msg,
      meta: { facing },
    });
    // eslint-disable-next-line no-console -- pre-boot guard: provider init failure
    console.error(`\n[fatal] ${msg}\n`);
    throw new Error(msg);
  }
  await learnContextWindow(runtime);
  // The shared tool loop supplies approval continuation to every provider adapter.
  const readyRuntime = { ...runtime, capabilities: new Set([...runtime.capabilities, "approval-continuation" as const]) };
  runtimeReadinessContexts.set(readyRuntime, readinessContext);
  return readyRuntime;
}

/** A runtime for one entry of an agent's provider fallback chain, built fresh from its vault credentials. */
async function getChainEntryRuntime(entry: ProviderChainEntry, owner?: RuntimeOwner): Promise<ProviderRuntime> {
  const agentName = owner?.agentName ?? getAgentName();
  const credential = await readProviderCredentialRecord(agentName, entry.provider);
  if (!credential.ok) throw new Error(`${entry.provider} (${entry.model}) has no credentials for ${agentName}: ${credential.error}`);
  const runtimeOwner = { agentName, agentRoot: owner?.agentRoot ?? getAgentRoot(agentName) };
  const runtime = createProviderRegistry().resolve(entry.provider, entry.model, credential.record, runtimeOwner);
  /* v8 ignore next -- defensive: the registry resolves every provider id @preserve */
  if (!runtime) throw new Error(`${entry.provider} (${entry.model}) runtime could not be initialized.`);
  await learnContextWindow(runtime);
  return { ...runtime, capabilities: new Set([...runtime.capabilities, "approval-continuation"]) };
}

// Called after getProviderRuntime has loaded the same agent.json, so a bad config has already failed the turn.
function resolveTurnFallbackChain(facing: Facing, owner?: RuntimeOwner): ProviderChainEntry[] {
  return providerFallbackChain(loadAgentConfig(owner), providerLaneForFacing(facing));
}

/**
 * Clear cached provider construction inputs so the next access re-reads them
 * from current config. Runtime instances are always per-caller and are never
 * shared across turns.
 */
export function resetProviderRuntime(): void {
  _providerRuntimeFactories.human = null;
  _providerRuntimeFactories.agent = null;
}

export function getModel(facing: Facing = "human"): string {
  return resolveRuntimeProviderBinding(facing).model;
}

export function getProvider(facing: Facing = "human"): ProviderId {
  return resolveRuntimeProviderBinding(facing).provider;
}

export function createSummarize(facing: Facing = "human"): (transcript: string, instruction: string) => Promise<string> {
  return async (transcript: string, instruction: string): Promise<string> => {
    const runtime = await getProviderRuntime(facing)
    const client = runtime.client as OpenAI
    const response = await client.chat.completions.create({
      model: runtime.model,
      messages: [
        { role: "system", content: instruction },
        { role: "user", content: transcript },
      ],
      max_tokens: 500,
    })
    return response.choices?.[0]?.message?.content ?? transcript
  }
}

export function getProviderDisplayLabel(facing: Facing = "human"): string {
  const binding = resolveRuntimeProviderBinding(facing);
  const provider = binding.provider;
  const model = binding.model || "unknown";
  const providerLabelBuilders: Record<ProviderId, () => string> = {
    azure: () => {
      return `azure openai (model: ${model})`
    },
    anthropic: () => `anthropic (${model})`,
    minimax: () => `minimax (${model})`,
    "openai-codex": () => `openai codex (${model})`,
    /* v8 ignore next -- branch: tested via display label unit test @preserve */
    "github-copilot": () => `github copilot (${model})`,
    "openai-compatible": () => `z.ai openai-compatible (${model})`,
    "openai-compatible-gemini": () => `gemini openai-compatible (${model})`,
  };
  return providerLabelBuilders[provider]();
}


export interface ChannelCallbacks {
  onModelStart(): void;
  onModelStreamStart(): void;
  onTextChunk(text: string): void;
  onReasoningChunk(text: string): void;
  onToolStart(name: string, args: Record<string, string>): void;
  /** Called just before a call reaches its handler (or, for speak and ponder, its engine-side effect). A call
   *  refused before then (bad arguments, a guard, no approval path) or a find_tools lookup gets onToolStart and
   *  onToolEnd but never this, so a sense can tell a turn that acted from one that only tried to. */
  onToolDispatch?(name: string): void | Promise<void>;
  onToolEnd(name: string, summary: string, success: boolean): void;
  /** Called after each tool result is pushed to messages. Use for incremental session persistence. */
  onToolResult?(messages: OpenAI.ChatCompletionMessageParam[]): void;
  onError(error: Error, severity: "transient" | "terminal"): void;
  /** Controls whether a streamed settle answer may enter a callback-owned,
   * retractable buffer before its completed JSON arguments are validated. */
  settleOutputMode?: SettleOutputMode;
  onKick?(): void;
  // Clear any buffered text accumulated during streaming. Called before emitting
  // the settle answer so streamed noise (e.g. refusal text) is discarded.
  onClearText?(): void;
  /** Deliver any buffered output to the friend now. Called by the `speak` tool
   *  to push mid-turn messages immediately rather than waiting for the natural
   *  end-of-turn flush. Senses with no buffering (e.g. CLI) implement as noop.
   *
   *  Contract: best-effort delivery. THROWS if the message could not be delivered
   *  through any available path (e.g. Teams when both stream emit AND sendMessage
   *  fallback fail; BlueBubbles when client.sendText rejects). The engine catches
   *  these throws to mark the speak tool call as failed and tell the agent the
   *  message did NOT reach the friend — preventing the agent from assuming
   *  silent success when delivery actually failed. */
  flushNow?(): void | Promise<void>;
}

type HabitBufferedCallbackEvent =
  | { kind: "stream-start" }
  | { kind: "text"; text: string }
  | { kind: "reasoning"; text: string }
  | { kind: "clear" }
  | { kind: "flush" };

export interface HabitCallbackBuffer {
  callbacks: ChannelCallbacks;
  flush(): Promise<void>;
  discard(): void;
}

function createCallbackBuffer(
  callbacks: ChannelCallbacks,
  mode: "all" | "text-only",
): HabitCallbackBuffer {
  const events: HabitBufferedCallbackEvent[] = [];
  const bufferedCallbacks: ChannelCallbacks = {
    ...callbacks,
    onTextChunk: (text) => { events.push({ kind: "text", text }) },
    onClearText: () => { events.push({ kind: "clear" }) },
    flushNow: () => { events.push({ kind: "flush" }) },
  };
  if (mode === "all") {
    bufferedCallbacks.onModelStreamStart = () => { events.push({ kind: "stream-start" }) };
    bufferedCallbacks.onReasoningChunk = (text) => { events.push({ kind: "reasoning", text }) };
  }
  return {
    callbacks: bufferedCallbacks,
    async flush(): Promise<void> {
      for (const event of events.splice(0)) {
        switch (event.kind) {
          case "stream-start":
            callbacks.onModelStreamStart();
            break;
          case "text":
            callbacks.onTextChunk(event.text);
            break;
          case "reasoning":
            callbacks.onReasoningChunk(event.text);
            break;
          case "clear":
            callbacks.onClearText?.();
            break;
          case "flush":
            await callbacks.flushNow?.();
            break;
        }
      }
    },
    discard(): void {
      events.splice(0);
    },
  };
}

export function createHabitCallbackBuffer(callbacks: ChannelCallbacks): HabitCallbackBuffer {
  return createCallbackBuffer(callbacks, "all");
}

function createFinalOnlyTextBuffer(callbacks: ChannelCallbacks): HabitCallbackBuffer {
  return createCallbackBuffer(callbacks, "text-only");
}

export interface RunAgentOptions {
  /** Set when this turn goes on after an approval: what the paused part of it passed on. `messages` counts back from the end of the history. */
  pausedHeldCalls?: PausedHeldCalls;
  toolChoiceRequired?: boolean;
  /** Turn-local reads that must actually reach their handlers before any terminal response can complete. */
  requiredToolCalls?: {
    names: readonly string[];
    retryMessage: string;
    requireSuccessfulResults?: boolean;
    validateRequiredToolResult?: (name: string, result: string, args: Record<string, string>) => boolean;
    validateToolCallBeforeDispatch?: (name: string, args: Record<string, string>) => string | undefined;
    requiredToolCallsAfterResult?: (name: string, args: Record<string, string>, result: string) => readonly string[];
    validateTerminalAnswer?: (answer: string) => string | undefined;
  };
  toolContext?: ToolContext;
  traceId?: string;
  bridgeContext?: string;
  currentSessionKey?: string;
  currentObligation?: string;
  mustResolveBeforeHandoff?: boolean;
  hasQueuedFollowUp?: boolean;
  activeWorkFrame?: ActiveWorkFrame;
  delegationDecision?: DelegationDecision;
  drainSteeringFollowUps?: () => Array<{ text: string; effect?: SteeringFollowUpEffect }>;
  /** Whether a message is waiting for `drainSteeringFollowUps`. Asked before each tool call, so "stop" reaches the agent before its next action even when it asked for several at once. */
  isFollowUpWaiting?: () => boolean;
  setMustResolveBeforeHandoff?: (value: boolean) => void;
  tools?: OpenAI.ChatCompletionFunctionTool[];
  /** `tools` is everything the turn's relationship allows, so tools it allows from a server that starts late join it too. */
  lateServersJoinTools?: boolean;
  /** Hard provider and execution boundary for turns that may not use any tool, including terminal helpers. */
  hardDisableTools?: boolean;
  execTool?: (name: string, args: Record<string, string>, ctx?: ToolContext) => Promise<string>;
  /** Production batch-boundary observations. Emitted by the same runAgent path that authorizes and dispatches tools. */
  toolBoundaryObserver?: (receipt: ToolCallBoundaryReceipt) => void;
  /** Exact provider runtime injection for bounded production-path acceptance probes. */
  providerRuntimeOverride?: ProviderRuntime;
  mcpManager?: McpTurnView;
  /** When true, the observe tool is available in 1:1 chats (normally group-only).
   *  Used for reaction/feedback signals where silence is natural even in DMs. */
  isReactionSignal?: boolean;
  /** Pending messages from other sessions/private runtime, rendered in system prompt. */
  pendingMessages?: BuildSystemOptions["pendingMessages"];
  /** Acknowledge only advisories that reached a successful provider request, not a fallback prompt. */
  onAdvisoriesDelivered?: () => void;
  /** Rendered start-of-turn packet for continuity-aware prompt. */
  startOfTurnPacket?: string;
  /** Skip pre-model kept-note judging for latency-critical live senses. */
  skipKeptNotes?: boolean;
  /** Safe provider/model/readiness view for this machine. */
  providerVisibility?: AgentProviderVisibility;
  /** Structured orientation frame for the current inbound turn. */
  orientationFrame?: OrientationFrame;
  /** Structured continuity control; user text never sets this flag. */
  resumePriorWork?: boolean;
  /** Habit-session policy envelope for private habit turns. */
  habitSession?: HabitSessionToolContext;
  /** Content-free same-turn context packet ids linked to this provider run. */
  contextPacketIds?: string[];
  /** Identity-bearing current-turn objects that prompt budgeting may never clone or drop. */
  requiredPromptEvidence?: RequiredPromptEvidence;
  /** Prompt-only evidence system objects that system refresh must preserve, but budgeting may drop. */
  promptOnlyEvidenceMessages?: readonly OpenAI.ChatCompletionMessageParam[];
  /**
   * Receives the exact generated assistant/tool tail after core has finished
   * all prompt-only rewrites and trimming. The callback is deliberately
   * adapter-facing: callers can stage generated state without trying to infer
   * it from a provider input array whose prefix core is allowed to replace.
   */
  captureGeneratedMessages?: (messages: OpenAI.ChatCompletionMessageParam[]) => void;
  approvalCoordinator?: ApprovalCoordinator;

  // ── Pre-read state from TurnContext ─────────────────────────────
  /** Whether the daemon socket is alive. When provided, skips the fs check. */
  daemonRunning?: boolean;
  /** Pre-read sense status lines. When provided, skips local derivation. */
  senseStatusLines?: string[];
  /** Pre-read bundle-meta.json. When provided, skips the fs read. */
  bundleMeta?: import("../mind/bundle-manifest").BundleMeta | null;
  /** Pre-read daemon health state. When provided, skips the health file read. */
  daemonHealth?: import("./daemon/daemon-health").DaemonHealthState | null;
  /** Pre-read Arc flight-recorder resume. When provided, renders deterministic continuation state. */
  flightRecorderResume?: import("../arc/flight-recorder").FlightRecorderResume;
}

/** Base per-turn provider-call budget. Grows for as long as tool calls keep making progress: a turn that is getting somewhere is never stopped for its length. */
export const MAX_PROVIDER_ITERATIONS = 8
/** How many provider calls each progress-earned extension adds. */
export const STEP_BUDGET_EXTENSION = 4
/**
 * Tools that tell someone something. A turn whose step budget is used up may still use these for a few steps, so it never
 * says that a report or a message went when it did not.
 */
const DELIVERY_TOOLS = new Set(["report_failure", "speak", "surface", "send_message", "send_file", "mail_send", "teams_send_message"])
/** 3: the butler-sanctuary lane, 2026-12-27, room for a mixed step and a badly filled-in try before the good one; guess, not measured. */
const WRAP_UP_REPORT_TRIES = 3
/** 3: this repo's #5267 lane, 2026-12-30, one step each to speak, to make a held call and to answer; reasoned, not measured. */
const HELD_CALL_STEPS = 3
/** 2: the same lane and day, copied from NO_TOOL_CALL_MAX_RETRIES, which bounds the same kind of empty reply; guess, not measured. */
const HELD_ANSWER_MAX_RETRIES = 2
const DELIVERIES_ONLY = "not executed: the step budget for this turn is used up, so only a report or a message still goes through. send that alone, without other calls beside it, or finish the turn."

const STEP_BUDGET_REPORT_INSTRUCTION = "the step budget for this turn is used up: the last few steps brought nothing new. do not call any more work tools; none of the tool calls in your last message were executed. call settle now with a short progress report: what is done (with evidence from tool results above), what is still in flight, and what you will do next. say you can continue where you left off when the conversation resumes."
/** How few tool-running steps a turn has left before the model is told, so it finishes the asked-for change before the stop. */
export const STEP_BUDGET_NOTICE_AT = 2

/**
 * The note on a batch's last tool result once the turn is near its step budget: how many more steps can run tools, whether
 * more are earned, and what to do with them. `left` counts the steps that will run tools if no further call makes progress.
 */
export function stepBudgetNotice(left: number, wrapUpTool: "settle" | "rest"): string {
  if (left <= 0) return `[step budget] that was the last step in this turn that can run tools. call ${wrapUpTool} now: what is done (with evidence from the results above), what is still open, and what you will do next.`
  const steps = left === 1 ? "at most 1 more step" : `at most ${left} more steps`
  return `[step budget] ${steps} in this turn can run tools; more come as soon as a new call succeeds. finish what was asked first (a change or a send you have ready), leave extra checks for later, then call ${wrapUpTool}.`
}

const STEP_BUDGET_REST_INSTRUCTION = "the step budget for this turn is used up: the last few steps brought nothing new. do not call any more work tools; none of the tool calls in your last message were executed. call rest now with a short note: what is done, what is still open, and what to pick up next time."

/**
 * How many times a turn may put its last report, counting the first, before it ends with the engine's own words instead.
 * 3 tries: ourostack/ouroboros#4581's worker 12-28, one to report and two to put right what the refusals named; guess, not measured
 */
export const LAST_REPORT_TRIES = 3
/** `messages` are the tools that can still tell someone something. */
const lastReportOnly = (tool: "settle" | "rest", messages: readonly string[]): string => `the step budget for this turn is used up, so the tools for more work are closed. call ${tool} now with what is done and what is still open.${messages.length > 0 ? ` if someone is owed a message, send it first: ${messages.join(", ")} still go${messages.length === 1 ? "es" : ""} through, with no other call beside it. then call ${tool}.` : ""}`
const lastReportAgain = (tool: "settle" | "rest", messages: readonly string[]): string => `your last call was turned down for the reason above, and nobody has seen it. ${lastReportOnly(tool, messages)} put right what you can in the report itself.`

export interface ApprovalProposalRequest {
  toolCall: OpenAI.ChatCompletionMessageToolCall
  arguments: JsonObject
  preCallMessages: OpenAI.ChatCompletionMessageParam[]
  frozenAssistantMessage: OpenAI.ChatCompletionAssistantMessageParam
  schemaDigest: string
  toolDigest: string
  policyDigest: string
  policyId: string
  actionClass: string
  /** Exact in-memory execution context used to classify this proposal. Never persisted. */
  liveToolContext?: ToolContext
  /** Set when a call held in this turn hasn't run or an answer went back over one. Saved with the checkpoint. */
  heldCalls?: PausedHeldCalls
}

export interface ApprovalCoordinator {
  propose(request: ApprovalProposalRequest): Promise<{
    approvalId: string
    checkpointDigest: string
    suspendedSessionRevision: string
  }>
}

export interface ApprovalSuspensionResult {
  approvalId: string
  toolCallId: string
  checkpointDigest: string
  suspendedSessionRevision: string
}

export interface ResumeApprovalContinuationOptions {
  record: Pick<ApprovalRecord, "approvalId" | "toolCallId" | "state" | "result">
  checkpoint: ApprovalSuspensionCheckpoint
  currentSessionRevision: string
  sessionMessages: OpenAI.ChatCompletionMessageParam[]
  callbacks: Partial<ChannelCallbacks>
  channel?: Channel
  runAgent: (
    messages: OpenAI.ChatCompletionMessageParam[],
    callbacks: ChannelCallbacks,
    channel?: Channel,
    signal?: AbortSignal,
    options?: RunAgentOptions,
  ) => Promise<{ usage?: UsageData; outcome: RunAgentOutcome; completion?: CompletionMetadata; suspension?: ApprovalSuspensionResult }>
  persist: (messages: OpenAI.ChatCompletionMessageParam[], result?: { usage?: UsageData; outcome: RunAgentOutcome }) => void | Promise<void>
  deliver: (text: string) => void | Promise<void>
  claimContinuation: () => Pick<ApprovalContinuationClaim, "claimed" | "interruptedAfterAttempt"> & { record: Pick<ApprovalContinuationClaim["record"], "continuationState"> }
  markContinuationMaterialized: () => void | Promise<void>
  markContinuationAttempted: () => void | Promise<void>
  completeContinuation: () => void | Promise<void>
  runAgentOptions?: RunAgentOptions
  revalidate?: () => Promise<RunAgentOptions | null>
  signal?: AbortSignal
  materializedApprovalIds?: string[]
  repairOrphans?: (messages: OpenAI.ChatCompletionMessageParam[]) => void
  execute?: (...args: unknown[]) => unknown
}

function continuationCallbacks(callbacks: Partial<ChannelCallbacks>, text: { value: string }, deliver: (text: string) => void | Promise<void>): ChannelCallbacks {
  const noop = () => undefined
  return {
    onModelStart: callbacks.onModelStart ?? noop,
    onModelStreamStart: callbacks.onModelStreamStart ?? noop,
    onTextChunk: (chunk) => {
      text.value += chunk
      callbacks.onTextChunk?.(chunk)
    },
    onReasoningChunk: callbacks.onReasoningChunk ?? noop,
    onToolStart: callbacks.onToolStart ?? noop,
    ...(callbacks.onToolDispatch ? { onToolDispatch: callbacks.onToolDispatch } : {}),
    onToolEnd: callbacks.onToolEnd ?? noop,
    onError: callbacks.onError ?? noop,
    onClearText: () => {
      text.value = ""
      callbacks.onClearText?.()
    },
    // A speak is its own message: the caller's sense sends it, or the continuation does.
    flushNow: async () => {
      const spoken = text.value.trim()
      text.value = ""
      if (callbacks.flushNow) await callbacks.flushNow()
      else if (spoken) await deliver(spoken)
    },
    ...(callbacks.settleOutputMode ? { settleOutputMode: callbacks.settleOutputMode } : {}),
  }
}

export async function resumeApprovalContinuation(options: ResumeApprovalContinuationOptions): Promise<{
  outcome: RunAgentOutcome | "already_continued" | "terminal_notice"
  messages: OpenAI.ChatCompletionMessageParam[]
  suspension?: ApprovalSuspensionResult
}> {
  const claim = options.claimContinuation()
  if (!claim.claimed) {
    if (claim.interruptedAfterAttempt) {
      const notice = "the approval continuation was interrupted after provider work began; its outcome is indeterminate and it will not be retried automatically"
      await options.deliver(notice)
      emitNervesEvent({
        level: "error",
        component: "engine",
        event: "engine.approval_continuation_indeterminate",
        message: "approval continuation interrupted after provider attempt",
        meta: { approvalId: options.record.approvalId, continuationState: claim.record.continuationState },
      })
      return { outcome: "terminal_notice", messages: structuredClone(options.sessionMessages) }
    }
    emitNervesEvent({
      component: "engine",
      event: "engine.approval_continuation_duplicate",
      message: "approval continuation was already consumed",
      meta: { approvalId: options.record.approvalId },
    })
    return { outcome: "already_continued", messages: structuredClone(options.sessionMessages) }
  }
  const materialized = materializeApprovalTerminal({
    messages: options.sessionMessages,
    checkpoint: options.checkpoint,
    record: options.record,
    currentSessionRevision: options.currentSessionRevision,
    materializedApprovalIds: options.materializedApprovalIds,
  })
  const recoveredMaterialization = claim.record.continuationState === "materialized"
  if (!recoveredMaterialization) {
    await options.persist(materialized.messages)
    await options.markContinuationMaterialized()
  }
  const currentOptions = options.revalidate ? await options.revalidate()
    : options.runAgentOptions?.toolContext?.relationshipAuthorization ? null : options.runAgentOptions
  if (!materialized.resumeProvider || currentOptions === null) {
    if (currentOptions === null) emitNervesEvent({
      level: "warn", component: "engine", event: "engine.approval_continuation_authority_block",
      message: "approval continuation has no current relationship authority",
      meta: { approvalId: options.record.approvalId, state: options.record.state },
    })
    const effect = options.record.state === "succeeded" ? "the approved action completed"
      : options.record.state === "failed" ? "the approved action failed" : "the protected action was not executed"
    await options.deliver(materialized.directNotice ?? `${effect}; current relationship access is unavailable, so no model continuation was run`)
    await options.completeContinuation()
    return { outcome: "terminal_notice", messages: materialized.messages }
  }

  const outward = { value: "" }
  const callbacks = continuationCallbacks(options.callbacks, outward, options.deliver)
  await options.markContinuationAttempted()
  const heldCalls = options.checkpoint.heldCalls
  const result = await options.runAgent(
    materialized.messages,
    callbacks,
    options.channel,
    options.signal,
    // The approved call and its result, 2 messages, follow the ones saved before it.
    heldCalls ? { ...currentOptions, pausedHeldCalls: { ...heldCalls, messages: heldCalls.messages + 2 } } : currentOptions,
  )
  if (result.outcome === "suspended") {
    await options.completeContinuation()
    return { outcome: result.outcome, messages: materialized.messages, suspension: result.suspension }
  }
  await options.persist(materialized.messages, result)
  if (outward.value) await options.deliver(outward.value)
  await options.completeContinuation()
  emitNervesEvent({
    component: "engine",
    event: "engine.approval_continuation_completed",
    message: "approval continuation completed through existing provider loop",
    meta: { approvalId: options.record.approvalId, outcome: result.outcome },
  })
  return { outcome: result.outcome, messages: materialized.messages }
}

/**
 * Strip <think>...</think> blocks for the violation-detection check at the
 * end of a streaming turn. Used to tell legitimate text-only responses
 * apart from the MiniMax-M2.7 "only thinking, no tool call" violation
 * shape. Mirrors the more thorough stripThinkBlocks helper in
 * senses/shared-turn.ts (which is for operator-facing output) — kept
 * inline here to avoid pulling senses/ into the core module's import graph.
 */
function stripThinkBlocksForViolationCheck(input: string): string {
  let out = input
  for (;;) {
    const open = out.indexOf("<think>")
    if (open === -1) break
    const close = out.indexOf("</think>", open + "<think>".length)
    if (close === -1) {
      out = out.slice(0, open)
      break
    }
    out = out.slice(0, open) + out.slice(close + "</think>".length)
  }
  return out.trim()
}

/** Who a send was for: its friendId, or for a surface addressed only by delegationId, that held thought. */
const surfaceFriendKey = (record: TurnToolRecord): string => {
  const friendId = (record.args.friendId ?? "").trim().toLowerCase()
  return friendId || (record.args.delegationId ? `delegation:${record.args.delegationId.trim()}` : "")
}
const isUnsentSurface = (record: TurnToolRecord): boolean =>
  record.name === "surface" && /\(code: surface-not-sent\)$/u.test(record.result)
/** A surface or send_message that reached the friend now, or may have (unconfirmed). */
const reachedSurfaceFriend = (record: TurnToolRecord): boolean =>
  (record.name === "surface" && /^(?:delivered|forwarded|unconfirmed)\b/u.test(record.result))
  || (record.name === "send_message" && /^delivered now$/mu.test(record.result) && !/\(code: [a-z0-9-]+\)$/u.test(record.result))

/**
 * This turn's newest surface result that came back not sent (it ends with the surface-not-sent code), among the
 * friends no later surface or send_message reached. Rest uses it to say once that the person was not told.
 */
export function unsentSurfaceResult(records: TurnToolRecord[]): string | null {
  const unsent = new Map<string, string>()
  for (const record of records) {
    const friend = surfaceFriendKey(record)
    if (isUnsentSurface(record)) {
      unsent.delete(friend)
      unsent.set(friend, record.result)
    } else if (reachedSurfaceFriend(record)) {
      unsent.delete(friend)
    }
  }
  return [...unsent.values()].at(-1) ?? null
}

/**
 * The ACT: lines of this turn's shell results with no later send that reached someone, was queued, or was kept back (its
 * reply already said so). A habit's scan prints them for work it did or found that a person must hear about, so rest says once that nobody was told.
 */
export function unansweredActLines(records: TurnToolRecord[]): string | null {
  let lines: string[] = []
  for (const record of records) {
    const answered = reachedSurfaceFriend(record)
      || (record.name === "send_message" && /^(?:queued for later|not sent now)$/mu.test(record.result))
      || (record.name === "surface" && /^(?:repeated|withheld|queued)\b/u.test(record.result))
    if (answered) lines = []
    else if (record.name === "shell") lines.push(...record.result.split("\n").map((line) => line.trim()).filter((line) => line.startsWith("ACT:")))
  }
  return lines.length > 0 ? lines.join("\n") : null
}

const sameWords = (left: string | undefined, right: string | undefined): boolean => {
  const words = (text: string | undefined): string => (text ?? "").trim().replace(/\s+/gu, " ").toLowerCase()
  return words(left) !== "" && words(left) === words(right)
}

/**
 * When the newest record reached a friend with the same words as surfaces to that friend saved earlier this turn,
 * those saved copies are now redundant. Different words leave the saved copy alone, since that news has not reached
 * them. A surface addressed only by delegationId names no friend and is left alone.
 */
export function surfacesReachedLater(records: TurnToolRecord[]): Array<{ friendId: string; content: string }> {
  const latest = records.at(-1)
  if (!latest || !reachedSurfaceFriend(latest) || !latest.args.friendId?.trim()) return []
  const said = latest.args.content
  let saved: Array<{ friendId: string; content: string }> = []
  for (const record of records.slice(0, -1)) {
    if (surfaceFriendKey(record) !== surfaceFriendKey(latest)) continue
    if (isUnsentSurface(record) && sameWords(record.args.content, said)) saved.push({ friendId: record.args.friendId!.trim(), content: record.args.content! })
    else if (reachedSurfaceFriend(record) && sameWords(record.args.content, said)) saved = []
  }
  return saved
}

function hasFreshPendingWork(options?: RunAgentOptions): boolean {
  const pendingMessages = options?.pendingMessages
  if (!Array.isArray(pendingMessages)) return false
  return pendingMessages.some((message) =>
    !message?.advisory && typeof message?.content === "string"
    && message.content.trim().length > 0,
  )
}

function recordBlockedHabitSurfaceAttempts(
  habitSession: HabitSessionToolContext | undefined,
  toolCalls: Array<{ name: string; arguments: string }>,
  reason: string,
): void {
  if (toolCalls.some((call) => call.name !== "send_message" && call.name !== "surface")) {
    habitSession?.recordError?.(`blocked habit tool batch: ${reason}`)
  }
  if (!habitSession?.recordSurfaceAttempt) return
  for (const call of toolCalls) {
    if (call.name !== "send_message" && call.name !== "surface") continue
    // The canonical pre-batch schema gate guarantees object arguments here.
    const args = JSON.parse(call.arguments) as Record<string, string>
    habitSession.recordSurfaceAttempt({
      recipient: String(args.friendId ?? args.delegationId ?? "unknown"),
      channel: String(args.channel ?? call.name),
      reason: "blocked",
      result: "blocked",
      rawStatus: "blocked",
      error: reason,
    })
  }
}

async function habitToolBatchBlockReason(
  habitSession: HabitSessionToolContext | undefined,
  toolCalls: Array<{ name: string; arguments: string }>,
  delegatedOrigins: ToolContext["delegatedOrigins"] | undefined,
): Promise<string | null> {
  if (!habitSession) return null
  // A habit has the agent's normal tools. Only messaging outward is bounded, by the habit's return routes.
  for (const call of toolCalls) {
    if (call.name !== "send_message" && call.name !== "surface") continue
    if (habitSession.permissionEnvelope.deniedTools.includes(call.name)) return `habit tool '${call.name}' is denied by this habit session`
    // The canonical pre-batch schema gate guarantees object arguments here.
    const args = JSON.parse(call.arguments) as Record<string, string>
    const route = await resolveHabitReturnRoute({
      agentRoot: getAgentRoot(),
      envelope: habitSession.permissionEnvelope,
      toolName: call.name,
      args,
      friendStore: habitSession.friendStore,
      delegatedOrigins,
    })
    if (!route.allowed) return route.reason
  }
  return null
}

export type RunAgentOutcome =
  | "settled"
  | "suspended"
  | "blocked"
  | "superseded"
  | "aborted"
  | "errored"
  | "observed"
  | "rested";

/** Channels whose sense delivers `speak` mid-turn (see `offersMidTurnSpeech`).
 *  The private runtime has `ponder`; MCP returns synchronously; mail is batch. */
export function isChatStyleChannel(channel: string): boolean {
  return offersMidTurnSpeech(getChannelCapabilities(channel));
}

function bindCurrentIngressEvidenceLocator(
  toolList: OpenAI.ChatCompletionFunctionTool[],
  evidence: ToolContext["currentIngressEvidence"],
): OpenAI.ChatCompletionFunctionTool[] {
  if (
    !evidence
    || evidence.schemaVersion !== 1
    || evidence.provider !== "bluebubbles"
    || !/^[a-f0-9]{64}$/.test(evidence.captureKeyHash)
  ) return toolList
  const locator = `capture:${evidence.captureKeyHash}`
  return toolList.map((tool) => {
    if (tool.function.name !== "habit_cancel") return tool
    const parameters = tool.function.parameters as Record<string, unknown>
    const properties = parameters.properties as Record<string, Record<string, unknown>>
    return {
      ...tool,
      function: {
        ...tool.function,
        parameters: {
          ...parameters,
          properties: {
            ...properties,
            evidence: {
              ...properties.evidence,
              enum: [locator],
            },
          },
        },
      },
    }
  })
}

// Sole-call tools must be the only tool call in a turn. When they appear
// alongside other tools, the sole-call tool is rejected with this message.
const SOLE_CALL_REJECTION: Record<string, string> = {
  settle: FLOW_TOOL_REFUSALS.settleAlone,
  observe: FLOW_TOOL_REFUSALS.observeAlone,
  rest: FLOW_TOOL_REFUSALS.restAlone,
};

type SettleIntent = "complete" | "blocked" | "direct_reply";

type PonderAction = "create" | "revise";

interface ParsedPonderArgs {
  action?: PonderAction
  kind?: PonderPacketKind
  packet_id?: string
  follows_packet_id?: string
  objective?: string
  summary?: string
  success_criteria?: string
  payload_json?: string
  thought?: string
  say?: string
}

function parseSettlePayload(argumentsText: string): { answer: string; intent?: SettleIntent } {
  const parsed = JSON.parse(argumentsText) as Record<string, unknown>;
  // Provider finalization validates settle.answer as a string before this
  // terminal handling path. Keep this parser focused on projection instead
  // of carrying an unreachable second shape check.
  const answer = parsed.answer as string;
  const rawIntent = parsed.intent;
  const intent = rawIntent === "complete" || rawIntent === "blocked" || rawIntent === "direct_reply"
    ? rawIntent
    : undefined;
  return { answer, intent };
}

function parsePonderPayload(argumentsText: string): ParsedPonderArgs {
  // The canonical pre-batch schema gate guarantees a valid object payload.
  return JSON.parse(argumentsText) as ParsedPonderArgs
}

function parseSuccessCriteria(raw: string | undefined): string[] | null {
  if (typeof raw !== "string") return null
  const criteria = raw
    .split("\n")
    .map((line) => line.replace(/^\s*[-*]\s*/, "").trim())
    .filter((line) => line.length > 0)
  return criteria.length > 0 ? criteria : null
}

function parsePacketPayload(raw: string | undefined): Record<string, unknown> | null {
  if (typeof raw !== "string") return null
  try {
    const parsed = JSON.parse(raw)
    return parsed && typeof parsed === "object" && !Array.isArray(parsed)
      ? parsed as Record<string, unknown>
      : null
  } catch {
    return null
  }
}

function normalizeLegacyPonderArgs(parsed: ParsedPonderArgs): ParsedPonderArgs {
  if (typeof parsed.thought !== "string" || parsed.thought.trim().length === 0) {
    return parsed
  }

  return {
    action: "create",
    kind: "reflection",
    objective: parsed.thought.trim(),
    summary: typeof parsed.say === "string" ? parsed.say.trim() : "",
    success_criteria: "- preserve the thread for later work",
    payload_json: "{}",
  }
}

function messageContentText(content: unknown): string {
  if (typeof content === "string") return content
  if (!Array.isArray(content)) return ""
  return content
    .map((part) => {
      if (typeof part === "string") return part
      if (!part || typeof part !== "object") return ""
      const maybeText = (part as { text?: unknown }).text
      return typeof maybeText === "string" ? maybeText : ""
    })
    .filter(Boolean)
    .join("\n")
}

type HistoricalFailedEffect = { name: string; fingerprint: string; arguments: string }

const LAPSED_APPROVAL_RESULTS = new Set([
  APPROVAL_TERMINAL_TEXT.expired,
  APPROVAL_TERMINAL_TEXT.drifted,
  APPROVAL_TERMINAL_TEXT.abandoned_before_attempt,
])

/** Approved, or left waiting for approval, but the change itself was never tried. */
function approvalEndedWithoutTrying(content: string): boolean {
  return LAPSED_APPROVAL_RESULTS.has(content) || content.startsWith(NO_ACTION_TAKEN)
}

function toolResultIndicatesFailure(content: string): boolean {
  const normalized = content.trim().toLowerCase()
  return normalized.startsWith("error:")
    || normalized.startsWith("invalid tool arguments:")
    || normalized.startsWith("unknown:")
    || normalized.startsWith("relationship authorization required:")
    || normalized.startsWith("orientation hold:")
    || normalized.startsWith("commerce authority required:")
    || normalized.startsWith("blocked:")
    || normalized.startsWith("rejected:")
}

/** How a tool that returns its failure as text, instead of throwing it, ends that text. */
const FAILURE_CODE = /\(code: [a-z0-9-]+\)$/

/** Whether an answer that came back normally says its call failed. What shell and read_file return is a command's or a file's own words, so a log that starts with "error:" is still a log. */
function answerSaysItFailed(toolName: string, result: string): boolean {
  if (FAILURE_CODE.test(result)) return true
  if (toolName === "shell" || toolName === "read_file") return false
  if (toolResultIndicatesFailure(result)) return true
  try {
    return (JSON.parse(result) as { ok?: unknown } | null)?.ok === false
  } catch {
    return false
  }
}

function requiredToolResultSucceeded(name: string, content: string, args: Record<string, string>, validate?: (name: string, result: string, args: Record<string, string>) => boolean): boolean {
  if (toolResultIndicatesFailure(content)) return false
  return validate?.(name, content, args) ?? true
}

type ToolRefusal = {
  reason: "profile_excluded" | "invalid_arguments" | "authorization" | "dependency_rejected" | "inadmissible"
  text: string
}

const UNPROVEN_DEPENDENCY: ToolRefusal = {
  reason: "dependency_rejected",
  text: "another call was refused and this call may depend on it. Check the prerequisite before retrying this call separately.",
}

// A batch has no dependency graph. After the turn's explicit prerequisite checks, only
// a declared read can proceed beside a refusal. Never guess about changes or sends.
function independentRead(name: string, args: Record<string, string>, selection: ToolSelection): boolean {
  return name === FIND_TOOLS_NAME || (resolveToolDefinition(name, selection)?.ax?.effect === "read"
    && riskProfileForToolName(name, args, selection)?.mutates === "none")
}

function effectFingerprint(name: string, rawArguments: string, selection: ToolSelection): string | null {
  let args: Record<string, string>
  try {
    const parsed: unknown = JSON.parse(rawArguments)
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return null
    args = { ...parsed as Record<string, string> }
  } catch {
    return null
  }
  const profile = riskProfileForToolName(name, args, selection)
  if (!profile || profile.mutates === "none") return null
  // Every shell command has a changing profile; one that plainly only reads changed nothing, even when it failed.
  if (name === "shell" && shellCommandOnlyReads(String(args.command))) return null
  delete args.expectedVersion
  return digestJson({ name, args })
}

/** Tools that speak to someone or end the turn: held back until an earlier failed change has run or another has. */
const TELLS_OR_ENDS = new Set(["settle", "rest", "speak", "observe"])

/** Why a call that does something else is not run while an earlier failed change is forced. */
function becauseOfEarlierFailure(effects: HistoricalFailedEffect[]): string {
  const failed = effects.map((effect) => `${effect.name} ${truncateToolArguments(effect.arguments)}`).join("; ")
  return withCode(`a change failed earlier in this chat and has not succeeded since: ${failed}. Retry it exactly, or, if the person now wants something else, make that change now. The turn can end once a change has run.`, "earlier-change-failed")
}

function truncateToolArguments(raw: string): string {
  return raw.length > 300 ? `${raw.slice(0, 297)}...` : raw
}

function historicalFailedEffectsForExactRepeatedRequest(messages: OpenAI.ChatCompletionMessageParam[], selection: ToolSelection): HistoricalFailedEffect[] {
  const userRequests: Array<{ index: number; text: string }> = []
  for (let index = 0; index < messages.length; index += 1) {
    const message = messages[index]
    if (message?.role !== "user") continue
    const text = messageContentText(message.content).replace(/\s+/g, " ").trim()
    // The harness saved these in the middle of a request's work; what fails after them is still that request's.
    if (!text || text === STEP_LIMIT_AUTO_CONTINUE_PROMPT || text.startsWith(TOOL_IMAGES_INTRO) || PROVIDER_NOTE.test(text)) continue
    userRequests.push({ index, text })
  }
  const current = userRequests.at(-1)
  if (!current) return []
  const prior = userRequests.slice(0, -1).find((request) => request.text === current.text)
  if (!prior) return []

  const effectsByCallId = new Map<string, HistoricalFailedEffect>()
  const failedEffects = new Map<string, HistoricalFailedEffect>()
  const failedBefore = new Set<string>()
  // Scan through the end: an effect the approval runtime already ran after the current request (the owner tapped
  // Approve) is resolved by its success. A failure after the current request never adds a new forced effect.
  for (let index = prior.index + 1; index < messages.length; index += 1) {
    if (index === current.index) continue
    const message = messages[index]
    if (message?.role === "assistant" && Array.isArray(message.tool_calls)) {
      for (const call of message.tool_calls) {
        if (call.type !== "function" || !call.id || !call.function.name) continue
        const fingerprint = effectFingerprint(call.function.name, call.function.arguments, selection)
        if (fingerprint) effectsByCallId.set(call.id, { name: call.function.name, fingerprint, arguments: call.function.arguments })
      }
      continue
    }
    if (message?.role !== "tool") continue
    const content = messageContentText(message.content)
    const effect = effectsByCallId.get(message.tool_call_id)
    if (!effect || NEVER_RAN_RESULT.test(content)) continue
    // Older turns saved the guard's coded reason or the standing permission's JSON, sometimes with a budget note.
    if (/ \(code: guardrail-blocked\)(?:$|\n\n\[step budget\])/.test(content)
      || content.startsWith('{"ok":false,"error":{"code":"routine_action_denied",')) continue
    // Another request's failure is not owed here: saving a card must not be held up by a bell that broke in between.
    const askedFor = userRequests.findLast((request) => request.index < index)!.text
    if (askedFor !== current.text && toolResultIndicatesFailure(content)) continue
    if (toolResultIndicatesFailure(content)) {
      if (index < current.index) {
        failedEffects.set(effect.fingerprint, effect)
        failedBefore.add(effect.fingerprint)
      }
    } else if (!approvalEndedWithoutTrying(content)) {
      // A different change the owner approved or refused for the current request is what the same words meant this time.
      if (index > current.index && !failedBefore.has(effect.fingerprint)) return []
      // A lapse leaves the earlier failure alone. A denial or a possible execution must end forced retries.
      failedEffects.delete(effect.fingerprint)
      if (index < current.index) failedBefore.delete(effect.fingerprint)
    }
  }
  return [...failedEffects.values()]
}

const ANSWER_GATE_MAX_REJECTIONS = 2
/** Brevity is retried once; after that the reply goes out as written, because a real draft beats another lap. */
const ANSWER_STYLE_MAX_RETRIES = 1

function privateGateNote(reason: string): string {
  return `[private runtime note, not from the person: do not mention, quote or acknowledge it. your draft was not sent and the person has not seen it, so send the whole corrected reply as if it were your first, never as a correction or follow-up] ${reason}`
}

/** A reply that talks about the runtime's correction (its formatting rules, the retry itself) instead of answering the person. */
/** An answer that offers to file a report instead of filing it ("tell me and i'll file the request", the Butler, 2026-12-24). */
const OFFERS_A_REPORT = /\b(?:i(?:['\u2019]ll| will| can| could)|(?:want|like) me to|(?:should|shall|can) i)\s+(?:also\s+|then\s+)?(?:file|report)\b/i
/** An answer that says the agent has no tool for something: the gap a report is for, whether or not it searched first. The Butler
 * turned a request down this way in his first step twice, with no search and no report (2026-12-24). */
const SAYS_NO_TOOL = /(?<!\byou )\b(?:(?:have|got) no|lack|(?:don['\u2019]?t|do not) have (?:a|an|any))\b[^.;:!?\n]{0,60}?\b(?:tools?|controls?)\b/i
const GATE_NOTE_ECHO = /\b(?:markdown|bold\s+(?:section\s+)?labels?|section\s+labels?|question\s+at\s+the\s+end|closing\s+question|settle\s+again|rewrite\s+the\s+reply|cap\s+it|runtime\s+note|private\s+note)\b/i

/** The settle call as delivered, so the history holds what the person got rather than a draft the runtime replaced. */
function withSettleAnswer(msg: OpenAI.ChatCompletionAssistantMessageParam, settleArgs: Record<string, string>, answer: string): OpenAI.ChatCompletionAssistantMessageParam {
  const call = msg.tool_calls![0] as OpenAI.ChatCompletionMessageFunctionToolCall
  const args = { ...settleArgs, answer }
  return { ...msg, tool_calls: [{ ...call, function: { ...call.function, arguments: JSON.stringify(args) } }, ...msg.tool_calls!.slice(1)] }
}

function userTexts(messages: OpenAI.ChatCompletionMessageParam[]): string[] {
  return messages.filter((message) => message.role === "user").map((message) => messageContentText(message.content))
}

/** What earlier turns already said or read: assistant replies and tool results before the latest user message. Names in them are not new to this turn. */
function priorTurnsText(messages: OpenAI.ChatCompletionMessageParam[]): string {
  const latest = messages.findLastIndex((message) => message.role === "user")
  return messages.slice(0, Math.max(latest, 0)).filter((message) => message.role === "assistant" || message.role === "tool").map((message) => messageContentText(message.content)).join("\n")
}

function latestUserMessageText(messages: OpenAI.ChatCompletionMessageParam[]): string {
  for (let i = messages.length - 1; i >= 0; i -= 1) {
    const message = messages[i]
    if (message?.role !== "user") continue
    const text = messageContentText(message.content).trim()
    if (text.length > 0) return text
  }
  return ""
}

function truncatePonderDelegatedContent(value: string): string {
  return value.length > 120 ? `${value.slice(0, 117)}...` : value
}

function buildPonderDelegatedContent(input: {
  objective: string
  summary: string
  sourceRequest: string
}): string {
  const primary = (input.summary || input.objective).trim()
  const sourceRequest = input.sourceRequest.trim()
  if (!sourceRequest || sourceRequest === primary || sourceRequest === input.objective.trim()) {
    return truncatePonderDelegatedContent(primary)
  }
  return truncatePonderDelegatedContent(`${primary}\nsource request: ${sourceRequest}`)
}

function looksLikePrivateReturnRequest(text: string): boolean {
  const normalized = text.toLowerCase()
  return /\b(private|privately|private-attention|think|reflect|reflection)\b/.test(normalized)
    && /\b(return|bring back|come back|surface|report back)\b/.test(normalized)
}

function extractPrivateReturnHeldTokens(text: string): string[] {
  const tokens = new Set<string>()
  for (const match of text.matchAll(/\b[A-Z][A-Z0-9]*(?:_[A-Z0-9]+){2,}\b/g)) {
    const token = match[0]
    if (token.length >= 8) tokens.add(token)
  }
  return [...tokens]
}

function privateReturnAckLeakError(answer: string | undefined, heldTokens: ReadonlySet<string>): string | null {
  if (!answer || heldTokens.size === 0) return null
  for (const token of heldTokens) {
    if (answer.includes(token)) {
      return "private return is queued; do not repeat private markers or requested private-return content in the outward acknowledgement. Say only that the private pass is queued and will return when ready."
    }
  }
  return null
}

function claimsPrivateReturnQueued(answer: string | undefined): boolean {
  if (!answer) return false
  const normalized = answer.toLowerCase().replace(/\u2019/g, "'")
  const negation = /\b(?:can't|cannot|won't|not|never|nothing|no|haven't|hasn't|isn't|wasn't|don't|didn't|wouldn't|shouldn't|neither|nor)\b/
  return normalized.split(/[;.!?]|\b(?:but|although|though)\b|,\s*(?=(?:i|it|the|private|inner)\b)|\band\s+(?=(?:i|it|the|private|inner)\b)/).some((clause) => {
    const promise = /\b(?:queued|queue|will return|return when|when .*complete|when .*completes)\b/.exec(clause)
    const beforePromise = promise ? clause.slice(0, promise.index) : clause
    return !negation.test(beforePromise)
      && /\b(queued|queue|will return|return when|when .*complete|when .*completes|private pass|private runtime completes|inner dialog completes|later)\b/.test(clause)
      && /\b(private|inner|return|queued|later)\b/.test(clause)
  })
}

/** For a step without `ponder`: answer now, but allow for a later step to reopen it. */
function nothingQueuedThisStep(canAwait: boolean): string {
  const wait = canAwait ? " or file await_condition if something has to happen first;" : ""
  return `no private work was queued. say what you can do for them now, or plainly that you can't do it;${wait} if a later step offers ponder, create its packet before promising a private return; then settle without saying it is queued.`
}

/** "(or a, b)" from the ways to end this turn that it was really offered, or nothing when there are none. */
function otherWaysToEnd(names: readonly string[], offered: ReadonlySet<string>, separator: string): string {
  const usable = names.filter((name) => offered.has(name))
  return usable.length > 0 ? ` (or ${usable.join(separator)})` : ""
}

/** Holds whatever was queued before: in an earlier turn, or before this one paused for an approval. */
const PONDER_CLOSED = "ponder is closed for the rest of this turn, and you've queued nothing with it since the turn started or last resumed. If private work is still queued from before, you can say so. If not, say plainly that no private work was queued, and what you can tell them now."
const ANSWER_SPEAKS_OF_PRIVATE_WORK = `your answer wasn't sent, because it speaks of private work. ${PONDER_CLOSED} If your answer already fits that, or it only means a check-back you file with it, send it again as it is.`

function privateReturnMissingPonderError(input: {
  latestUserRequest: string
  answer: string
  sawPonder: boolean
  /** What a step without `ponder` is told, or null for a step that has it. */
  withoutPonder: string | null
  /** Whether ponder is closed from this step on. Asked only about a claim, because asking may extend the step budget. */
  ponderClosed: () => boolean
}): string | null {
  if (input.sawPonder) return null
  if (!looksLikePrivateReturnRequest(input.latestUserRequest)) return null
  if (!claimsPrivateReturnQueued(input.answer)) return null
  if (input.ponderClosed()) return ANSWER_SPEAKS_OF_PRIVATE_WORK
  if (input.withoutPonder !== null) return input.withoutPonder
  return "private-return acknowledgement claimed work was queued, but no ponder packet was created this turn. If ponder is available on your next step, call ponder(action=create, ...) first so the return has a packet, return obligation, and private-runtime wake; then settle with only a queued acknowledgement. If it is not available, do not call it or claim the work is queued: answer honestly now. If a later step offers ponder, create its packet before promising a private return."
}

function activeReturnObligationId(agentName: string, obligationId: string | undefined): string | null {
  if (!obligationId) return null
  const obligation = readReturnObligation(agentName, obligationId)
  return obligation?.status === "queued" || obligation?.status === "running" ? obligationId : null
}

function ponderReturnSessionId(packet: PonderPacket): string {
  const origin = packet.origin
  if (!origin) return "unknown/unknown/unknown"
  return `${origin.friendId}/${origin.channel}/${origin.key}`
}

function buildPonderReturnPrivateWakeOptions(input: {
  agentName: string
  packet: PonderPacket
  returnObligationId: string
}) {
  const sessionId = ponderReturnSessionId(input.packet)
  return {
    reason: "ponder return obligation private attention",
    triggerSource: "ponder-return-obligation",
    budgetClass: "interactive",
    idempotencyKey: `ponder-return:${input.agentName}:${input.returnObligationId}:${input.packet.id}:${sessionId}`,
    originRefs: [
      { kind: "tool", id: "ponder" },
      { kind: "ponder-packet", id: input.packet.id },
      { kind: "return-obligation", id: input.returnObligationId },
      { kind: "session", id: sessionId },
    ],
  }
}

export function buildPonderResult(
  packet: PonderPacket,
  action: "created" | "revised",
  returnObligationId: string | null,
): string {
  return JSON.stringify({
    ok: true,
    packet_id: packet.id,
    action,
    status: packet.status,
    return_obligation_id: returnObligationId,
    private_return_contract: returnObligationId
      ? "queued for private-runtime attention; do not present the requested private answer as complete in this same outward turn. if you answer now, only say the private pass is queued and will return when ready."
      : null,
  }, null, 2)
}

/** Returns true when a tool call queries external state (GitHub, npm registry). */
export function isExternalStateQuery(toolName: string, args: Record<string, unknown>): boolean {
  if (toolName !== "shell") return false;
  const cmd = String(args.command ?? "");
  return /\bgh\s+(pr|run|api|issue)\b/.test(cmd) || /\bnpm\s+(view|info|show)\b/.test(cmd);
}

const SETTLE_CONTENT_MISMATCH_MIN_CHARS = 40

// Markdown markers and smart punctuation differ between a reply and its settle copy without changing it.
const normalizeForSettleComparison = (text: string): string =>
  text.replace(/[*_`>#~]/g, "").replace(/[\u2018\u2019]/g, "'").replace(/[\u201c\u201d]/g, '"').replace(/[\u2013\u2014]/g, "-").replace(/\s+/g, " ").trim().toLowerCase()

/**
 * Only `settle.answer` reaches the friend; assistant message text in the same
 * message does not. When a model writes its real reply as message text and puts
 * something else (often a third-person recap) in the answer, the friend gets the
 * recap. Ask once for the reply to be resent as the answer. Short preambles and
 * text the answer already contains (or that contains the answer) pass.
 */
export function settleContentMismatchError(content: unknown, answer: string): string | null {
  if (typeof content !== "string") return null
  const text = normalizeForSettleComparison(content)
  if (text.length < SETTLE_CONTENT_MISMATCH_MIN_CHARS) return null
  const reply = normalizeForSettleComparison(answer)
  if (reply.includes(text) || text.includes(reply)) return null
  return "only settle.answer reaches the person; the message text you wrote alongside it does not. if that text is your reply, call settle again with the complete reply, in your own voice, as answer. if it was only working notes, call settle again with the same answer."
}

export function getSettleRetryError(
  mustResolveBeforeHandoff: boolean,
  intent: SettleIntent | undefined,
  sawSteeringFollowUp: boolean,
  _delegationDecision?: DelegationDecision,
  sawSendMessageSelf?: boolean,
  sawPonder?: boolean,
  _sawQuerySession?: boolean,
  currentObligation?: string | null,
  innerJob?: InnerJob,
  _sawExternalStateQuery?: boolean,
  offersPonder = true,
): string | null {
  // Delegation adherence removed: the delegation decision is surfaced in the
  // system prompt as a suggestion. Hard-gating settle caused infinite
  // rejection loops where the agent couldn't respond to the user at all.
  // The agent is free to follow or ignore the delegation hint.
  // 2. Pending obligation not addressed. The work is the agent's own, maybe nothing to do with this person, so a turn
  // without ponder answers them: refused, it could only burn its steps and leave them with nothing.
  if (offersPonder && innerJob?.obligationStatus === "pending" && !sawSendMessageSelf && !sawPonder) {
    return "you're still holding something from an earlier conversation -- someone is waiting for your answer. finish the thought first, or ponder to keep working on it privately.";
  }
  // 3. mustResolveBeforeHandoff + missing intent
  if (mustResolveBeforeHandoff && !intent) {
    return "your settle is missing required intent. when you must keep going until done or blocked, call settle again with answer plus intent=complete, blocked, or direct_reply.";
  }
  // 4. mustResolveBeforeHandoff + direct_reply without follow-up
  if (mustResolveBeforeHandoff && intent === "direct_reply" && !sawSteeringFollowUp) {
    return "your settle used intent=direct_reply without a newer steering follow-up. continue the unresolved work, or call settle again with intent=complete or blocked when appropriate.";
  }
  // 5. mustResolveBeforeHandoff + complete while a live return loop is still active
  if (mustResolveBeforeHandoff && intent === "complete" && currentObligation && !sawSteeringFollowUp) {
    return "you still owe the live session a visible return on this work. don't end the turn yet — continue until you've brought back the external-state update, or use intent=blocked with the concrete blocker.";
  }
  return null;
}


function upsertSystemPrompt(
  messages: OpenAI.ChatCompletionMessageParam[],
  systemText: string,
  protectedSystemMessages: readonly OpenAI.ChatCompletionMessageParam[] = [],
): void {
  const systemMessage: OpenAI.ChatCompletionSystemMessageParam = { role: "system", content: systemText };
  const protectedMessages = new Set(protectedSystemMessages.filter((message) => message.role === "system"));
  if (messages[0]?.role === "system" && !protectedMessages.has(messages[0])) {
    messages[0] = systemMessage;
  } else {
    messages.unshift(systemMessage);
  }
}

/**
 * A prompt refresh failure must not revive any generated text from an older
 * turn or release. Even the nominally stable region contains actor-scoped trust,
 * tool, and channel context, so it is not safe to reconstruct. Fail closed to a
 * neutral base and put the freshly derived trigger first.
 */
function repairFallbackSystemPrompt(
  orientationFrame: OrientationFrame,
): string {
  return `${renderOrientationFrame(orientationFrame)}\n\nYou are a helpful assistant.`;
}

// Remove orphan tool_calls from the last assistant message and any
// trailing tool-result messages that lack a matching tool_call.
// This keeps the conversation valid after an abort or tool-loop limit.
export function stripLastToolCalls(
  messages: OpenAI.ChatCompletionMessageParam[],
): void {
  // Pop any trailing tool-result messages
  while (messages.length && messages[messages.length - 1].role === "tool") {
    messages.pop();
  }
  // Strip tool_calls from the last assistant message
  const last = messages[messages.length - 1];
  if (last?.role === "assistant") {
    const asst = last as OpenAI.ChatCompletionAssistantMessageParam;
    if (asst.tool_calls) {
      delete asst.tool_calls;
      // If the assistant message is now empty, remove it entirely
      if (!asst.content) messages.pop();
    }
  }
}

// Roles that end a tool-result scan. When scanning forward from an assistant
// message, stop at the next assistant or user message (tool results must be
// adjacent to their originating assistant message).
const TOOL_SCAN_BOUNDARY_ROLES: ReadonlySet<string> = new Set(["assistant", "user"])

type UserContent = OpenAI.ChatCompletionUserMessageParam["content"];

function joinUserContent(left: UserContent, right: UserContent): UserContent {
  if (typeof left === "string" && typeof right === "string") return `${left}\n${right}`;
  const leftParts = typeof left === "string" ? [{ type: "text" as const, text: left }] : [...left];
  const rightParts = typeof right === "string" ? [{ type: "text" as const, text: right }] : [...right];
  const last = leftParts.at(-1);
  const first = rightParts[0];
  if (last?.type === "text" && first?.type === "text") {
    return [...leftParts.slice(0, -1), { ...last, text: `${last.text}\n${first.text}` }, ...rightParts.slice(1)];
  }
  return [...leftParts, ...rightParts];
}

// Each message a person sends stays its own line. Two user messages in a row (a burst that arrived while a turn ran,
// a steering follow-up, a turn that ended without a reply) would otherwise reach the model run together: Claude's API
// merges adjacent same-role turns with no separator, so two texts would read as "the paperback^from a friend".
// This builds the request for providers that read `messages` (Anthropic, chat completions); Responses-API providers
// build their input from the unjoined messages, where each stays a separate item. The session keeps every message as it was.
// A system message between two user messages (a sense's context note before the newest one) doesn't keep them apart:
// Claude's API lifts system messages out, so the two would still meet. The note moves ahead of the joined message.
export function joinAdjacentUserMessages(
  messages: OpenAI.ChatCompletionMessageParam[],
): OpenAI.ChatCompletionMessageParam[] {
  const joined: OpenAI.ChatCompletionMessageParam[] = [];
  for (const message of messages) {
    let previousIndex = joined.length - 1;
    while (previousIndex >= 0 && joined[previousIndex]!.role === "system") previousIndex--;
    const previous = joined[previousIndex];
    if (message.role === "user" && previous?.role === "user") {
      joined.splice(previousIndex, 1);
      joined.push({ ...previous, content: joinUserContent(previous.content, message.content) });
    } else {
      joined.push(message);
    }
  }
  return joined;
}

// Repair orphaned tool_calls and tool results anywhere in the message history.
// 1. If an assistant message has tool_calls but missing tool results, inject synthetic error results.
// 2. If a tool result's tool_call_id doesn't match any tool_calls in a preceding assistant message, remove it.
// This prevents 400 errors from the API after an aborted turn.
//
// Position-aware: a tool result is orphaned when its tool_call_id hasn't been
// defined by an assistant message AT THIS POSITION yet. MiniMax-M2.7 reuses
// canonical tool_call_ids across turns, so the global-set check that this
// function used previously kept misordered tool results that MiniMax then
// rejected with error 2013 ("tool result's tool id not found"). Walking
// in order matches what MiniMax actually enforces.
export function repairOrphanedToolCalls(
  messages: OpenAI.ChatCompletionMessageParam[],
): void {
  // Pass 1: walk in order, accumulate seen tool_call_ids per-position, and
  // mark tool results for removal if their id hasn't been defined yet.
  const seenCallIds = new Set<string>();
  const removeIndices: number[] = [];
  for (let i = 0; i < messages.length; i++) {
    const msg = messages[i];
    if (msg.role === "assistant") {
      const asst = msg as OpenAI.ChatCompletionAssistantMessageParam;
      if (asst.tool_calls) {
        for (const tc of asst.tool_calls) seenCallIds.add(tc.id);
      }
      continue;
    }
    if (msg.role === "tool") {
      const toolMsg = msg as OpenAI.ChatCompletionToolMessageParam;
      if (!seenCallIds.has(toolMsg.tool_call_id)) {
        removeIndices.push(i);
      }
    }
  }
  // Splice from the end so earlier indices stay valid.
  for (let i = removeIndices.length - 1; i >= 0; i--) {
    messages.splice(removeIndices[i]!, 1);
  }

  // Pass 3: inject synthetic results for tool_calls missing their tool results
  for (let i = 0; i < messages.length; i++) {
    const msg = messages[i];
    if (msg.role !== "assistant") continue;
    const asst = msg as OpenAI.ChatCompletionAssistantMessageParam;
    if (!asst.tool_calls || asst.tool_calls.length === 0) continue;

    // Collect tool result IDs that follow this assistant message
    const resultIds = new Set<string>();
    for (let j = i + 1; j < messages.length; j++) {
      const following = messages[j];
      if (following.role === "tool") {
        resultIds.add((following as OpenAI.ChatCompletionToolMessageParam).tool_call_id);
      } else if (TOOL_SCAN_BOUNDARY_ROLES.has(following.role)) {
        break;
      }
    }

    const missing = asst.tool_calls.filter((tc) => !resultIds.has(tc.id));
    if (missing.length > 0) {
      // AX rule: the agent must see what happened. Don't say "interrupted"
      // — that's vague. Tell them the result was lost, possible causes,
      // and what to do next.
      const syntheticResults: OpenAI.ChatCompletionToolMessageParam[] = missing.map((tc) => ({
        role: "tool" as const,
        tool_call_id: tc.id,
        content: "error: this tool call's result was lost — the previous turn ended before the tool finished (provider rejection, daemon interrupt, or the tool itself errored). if the work needs to be done, retry the tool call now.",
      }));
      let insertAt = i + 1;
      while (insertAt < messages.length && messages[insertAt].role === "tool") insertAt++;
      messages.splice(insertAt, 0, ...syntheticResults);
    }
  }
}

// Detect context overflow errors from Azure or MiniMax
function isContextOverflow(err: unknown): boolean {
  if (!(err instanceof Error)) return false;
  const code = (err as NodeJS.ErrnoException).code;
  const msg = err.message || "";
  if (code === "context_length_exceeded") return true;
  // 413: the request body is too big, which images replayed from earlier turns can do well inside the token window.
  if ((err as { status?: unknown }).status === 413) return true;
  if (msg.includes("context_length_exceeded")) return true;
  if (msg.includes("context window exceeds limit")) return true;
  return false;
}

// The provider refused the request itself (a 400 that is not a context overflow): something in what the runtime sent, not
// an outage. The agent gets one corrected retry instead of the turn failing (a replayed reasoning signature, a gap in tool results).
export function isRejectedRequest(err: unknown): boolean {
  return err instanceof Error && (err as { status?: unknown }).status === 400 && !isContextOverflow(err)
}

// Reasoning blocks replayed from earlier turns are the agent's private scratch, and a provider may refuse their signatures.
// The current turn's own blocks stay: the provider needs them to continue tool use within the turn.
export function dropReplayedReasoning(
  messages: OpenAI.ChatCompletionMessageParam[],
  keepFrom: number,
): OpenAI.ChatCompletionMessageParam[] {
  return messages.map((message, index) => {
    if (index >= keepFrom || message.role !== "assistant") return message
    const record = message as unknown as Record<string, unknown>
    if (!("_thinking_blocks" in record) && !("_reasoning_items" in record)) return message
    const { _thinking_blocks: _thinking, _reasoning_items: _reasoning, ...rest } = record
    return rest as unknown as OpenAI.ChatCompletionMessageParam
  })
}

// Images from earlier turns were seen when they arrived; an overflow retry sends a note in their place, not their bytes again.
export function dropReplayedImages(
  messages: OpenAI.ChatCompletionMessageParam[],
  keepFrom: number,
): OpenAI.ChatCompletionMessageParam[] {
  return messages.map((message, index) => {
    if (index >= keepFrom || !Array.isArray(message.content) || !message.content.some((part) => isImageContentPart(part))) return message
    const content = message.content.map((part) => isImageContentPart(part) ? { type: "text" as const, text: "[an image you saw in an earlier turn, not sent again]" } : part)
    return { ...message, content } as OpenAI.ChatCompletionMessageParam
  })
}

// A provider's gateway refuses a request body over a size limit with 413, however few tokens it holds: images count for
// few tokens and many bytes. Copilot accepted 4.75 MiB and refused 5 MiB for every model probed (2026-12-05), so its
// requests stay under 4 MB. Other providers' limits are far higher; the default only stops a runaway body.
const PROVIDER_MAX_REQUEST_BYTES: Partial<Record<ProviderId, number>> = { "github-copilot": 4_000_000 }
const DEFAULT_MAX_REQUEST_BYTES = 30_000_000
// The smallest request a run of 413s shrinks the budget to before the turn gives up.
const MIN_REQUEST_BYTES = 65_536

export function maxRequestBytes(provider: ProviderId): number {
  return PROVIDER_MAX_REQUEST_BYTES[provider] ?? DEFAULT_MAX_REQUEST_BYTES
}

export function requestBytes(value: unknown): number {
  return Buffer.byteLength(JSON.stringify(value) ?? "", "utf8")
}

const IMAGE_NOT_SENT = "[an image you saw earlier, not sent again to keep the request under the provider's size limit]"
const OLDER_HISTORY_NOT_SENT = "[older conversation not sent this time to keep the request under the provider's size limit]"

export interface FittedRequest {
  messages: OpenAI.ChatCompletionMessageParam[]
  imagesDropped: number
  messagesDropped: number
  resultsShortened: number
  bytes: number
}

/**
 * Fit a request under a byte budget so the provider never answers 413. In order, until it fits: images from earlier turns
 * (oldest first), the oldest history before the current turn (a tool result goes with its call), images in the current
 * turn (oldest first), then the longest tool results in the current turn, cut to fit. The current user message's text
 * and the system prompt are always sent.
 */
export function fitRequestBytes(
  input: OpenAI.ChatCompletionMessageParam[],
  budget: number,
  keepFrom: number,
): FittedRequest {
  let messages = [...input]
  let current = Math.max(0, Math.min(keepFrom, messages.length))
  // Kept as a running sum (a message's JSON plus its comma), so fitting a long history stays linear.
  let bytes = 2 + messages.reduce((sum, message) => sum + requestBytes(message) + 1, 0)
  const replace = (index: number, next: OpenAI.ChatCompletionMessageParam): void => {
    bytes += requestBytes(next) - requestBytes(messages[index])
    messages[index] = next
  }
  const fitted = { imagesDropped: 0, messagesDropped: 0, resultsShortened: 0 }
  const done = (): FittedRequest => ({ messages, ...fitted, bytes })
  if (bytes <= budget) return done()

  const dropImages = (from: number, to: number): void => {
    for (let index = from; index < to && bytes > budget; index++) {
      const message = messages[index]
      if (!Array.isArray(message.content) || !message.content.some((part) => isImageContentPart(part))) continue
      const content = message.content.map((part) => isImageContentPart(part) ? { type: "text" as const, text: IMAGE_NOT_SENT } : part)
      fitted.imagesDropped += message.content.filter((part) => isImageContentPart(part)).length
      replace(index, { ...message, content } as OpenAI.ChatCompletionMessageParam)
    }
  }

  dropImages(0, current)

  // Oldest history first, never the system prompt; an assistant's tool results leave with it.
  let notedAt = -1
  while (bytes > budget) {
    const first = messages.findIndex((message, index) => index < current && index !== notedAt && message.role !== "system")
    if (first === -1) break
    let end = first + 1
    while (end < current && messages[end].role === "tool") end++
    for (const removed of messages.splice(first, end - first)) bytes -= requestBytes(removed) + 1
    fitted.messagesDropped += end - first
    current -= end - first
    if (notedAt === -1) {
      const note: OpenAI.ChatCompletionMessageParam = { role: "user", content: OLDER_HISTORY_NOT_SENT }
      messages.splice(first, 0, note)
      bytes += requestBytes(note) + 1
      notedAt = first
      current += 1
    }
  }

  dropImages(current, messages.length)

  // Last: the current turn's own tool results, longest first, cut to what fits.
  // The product's notes after them stay whole, unless the request can't fit with them.
  const shortenResults = (split: (content: string) => { result: string; notes: string }): void => {
    while (bytes > budget) {
      let longest = -1
      let parts = { result: "", notes: "" }
      for (let index = current; index < messages.length; index++) {
        const message = messages[index]
        if (message.role !== "tool" || typeof message.content !== "string") continue
        const candidate = split(message.content)
        if (longest === -1 || candidate.result.length > parts.result.length) [longest, parts] = [index, candidate]
      }
      if (longest === -1) break
      const { result, notes } = parts
      const keep = Math.max(0, result.length - (bytes - budget) - 200)
      const shortened = `${result.slice(0, keep)}\n[result cut here: the rest was ${result.length - keep} characters, over the provider's request size limit]`
      if (shortened.length >= result.length) break
      replace(longest, { ...messages[longest], content: `${shortened}${notes}` } as OpenAI.ChatCompletionToolMessageParam)
      fitted.resultsShortened += 1
    }
  }
  shortenResults(splitResultNotes)
  shortenResults((content) => ({ result: content, notes: "" }))
  return done()
}

const RETRY_LABELS: Record<ProviderErrorClassification, string> = {
  "auth-failure": "auth error",
  "usage-limit": "usage limit",
  "rate-limit": "rate limited",
  "server-error": "server error",
  "network-error": "network error",
  "unknown": "error",
};

function waitForProviderRetry(delayMs: number, signal?: AbortSignal): Promise<void> {
  if (!signal) {
    return new Promise((resolve) => {
      setTimeout(resolve, delayMs)
    })
  }

  return new Promise((resolve, reject) => {
    let timer: ReturnType<typeof setTimeout>
    const onAbort = (): void => {
      clearTimeout(timer)
      reject(new ProviderAttemptAbortError())
    }
    timer = setTimeout(() => {
      signal.removeEventListener("abort", onAbort)
      resolve()
    }, delayMs)

    if (signal.aborted) {
      onAbort()
      return
    }

    signal.addEventListener("abort", onAbort, { once: true })
  })
}

function buildAuthFailureGuidance(provider: ProviderId, model: string, agentName: string, detail: string): string {
  const mismatch = getProviderModelMismatchMessage(provider, model)
  const modelLabel = model
    ? mismatch
      ? `${provider} [configured model: ${model}]`
      : `${provider} (${model})`
    : provider
  const lines = [`${modelLabel} authentication failed.`]
  const cleanDetail = detail.replace(/\s+/g, " ").trim()
  if (cleanDetail) lines.push(`provider detail: ${cleanDetail.length > 300 ? `${cleanDetail.slice(0, 297)}...` : cleanDetail}`)

  lines.push("")
  lines.push("To keep using this provider:")
  lines.push(`  1. Run \`ouro auth --agent ${agentName} --provider ${provider}\``)

  if (mismatch) {
    const defaultModel = getDefaultModelForProvider(provider)
    lines.push("")
    lines.push("Config warning:")
    lines.push(`  - ${mismatch}`)
    lines.push("  - Repair the configured model with:")
    lines.push(`    \`ouro use --agent ${agentName} --lane outward --provider ${provider} --model ${defaultModel}\``)
    lines.push(`    \`ouro use --agent ${agentName} --lane inner --provider ${provider} --model ${defaultModel}\``)
  }

  lines.push("")
  lines.push(`To use another configured provider instead, run \`ouro use --agent ${agentName} --lane <outward|inner> --provider <provider> --model <model>\`.`)
  return lines.join("\n")
}

type RunAgentResult = { usage?: UsageData; outcome: RunAgentOutcome; completion?: CompletionMetadata; suspension?: ApprovalSuspensionResult; error?: Error; errorClassification?: ProviderErrorClassification; askingAgainWontHelp?: boolean }

/** The window in estimated tokens: the budget counts characters ÷ 4, so shrink it by what the provider measured those to be worth. */
function budgetWindow(model: string): number {
  return Math.floor(getContextConfig(model).maxTokens / tokenScale(model))
}

export async function runAgent(
  messages: OpenAI.ChatCompletionMessageParam[],
  callbacks: ChannelCallbacks,
  channel?: Channel,
  signal?: AbortSignal,
  options?: RunAgentOptions,
): Promise<RunAgentResult> {
  // engine.turn_summary (counts only; see turn-summary.ts) is emitted once however the turn ends, a throw included.
  const turnTally = new TurnTally();
  let result: RunAgentResult | undefined;
  try {
    result = await runCountedTurn(turnTally, messages, tallyToolEnds(callbacks, turnTally), channel, signal, options);
    return result;
  } finally {
    emitTurnSummary(turnTally, {
      channel,
      outcome: result?.outcome ?? "errored",
      errorClass: result ? result.errorClassification ?? "none" : "unknown",
      traceId: options?.traceId,
    });
  }
}

/** A turn's text reaches a sense as one stream, and this marks where each message in it ends: at a tool step, and once
 *  a speak is delivered. A sense that streams has already shown the last message, so the next starts a new paragraph.
 *  A sense that can't stream drops narration it never sent, so the answer goes out on its own. */
function messageBoundaries(callbacks: ChannelCallbacks, streams: boolean): { callbacks: ChannelCallbacks; endStep(): void } {
  let wrote = false
  let breakNext = false
  const ended = (): void => { breakNext = streams && wrote }
  const bounded = new Proxy(callbacks, {
    get(target, property, receiver) {
      const value = Reflect.get(target, property, receiver)
      if (property === "onTextChunk") {
        return (text: string): void => {
          value.call(target, breakNext && text ? `\n\n${text}` : text)
          if (text) { wrote = true; breakNext = false }
        }
      }
      if (property !== "flushNow" || typeof value !== "function") return value
      return async (): Promise<void> => { await value.call(target); ended() }
    },
  })
  return {
    callbacks: bounded,
    endStep: () => { if (streams) ended(); else callbacks.onClearText?.() },
  }
}

async function runCountedTurn(
  turnTally: TurnTally,
  messages: OpenAI.ChatCompletionMessageParam[],
  unboundedCallbacks: ChannelCallbacks,
  channel?: Channel,
  signal?: AbortSignal,
  options?: RunAgentOptions,
): Promise<RunAgentResult> {
  const boundaries = messageBoundaries(unboundedCallbacks, !channel || getChannelCapabilities(channel).supportsStreaming)
  const callbacks = boundaries.callbacks
  const generatedMessages: OpenAI.ChatCompletionMessageParam[] = [];
  let nextAttemptControls: OpenAI.ChatCompletionMessageParam[] = [];
  let rejectedAttempt: OpenAI.ChatCompletionMessageParam[] = [];
  const pushGenerated = (...next: OpenAI.ChatCompletionMessageParam[]): void => {
    messages.push(...next);
    generatedMessages.push(...structuredClone(next));
    if (rejectedAttempt.length > 0) {
      rejectedAttempt = [];
      providerRuntime.resetTurnState(messages);
    }
  };
  const facing = channelToFacing(channel);
  const owner = options?.toolContext?.agentName && options.toolContext.agentRoot
    ? { agentName: options.toolContext.agentName, agentRoot: options.toolContext.agentRoot }
    : undefined
  // Automatic fallback (opt-in via agent.json providerFallback): start on the first chain entry not cooling down.
  let providerRuntime: ProviderRuntime = options?.providerRuntimeOverride ?? await getProviderRuntime(facing, owner);
  turnTally.route(providerRuntime.id, providerRuntime.model);
  const fallbackChain = options?.providerRuntimeOverride ? [] : resolveTurnFallbackChain(facing, owner);
  const fallbackRoot = () => owner?.agentRoot ?? getAgentRoot();
  let chainIndex = 0;
  let readinessContext = runtimeReadinessContexts.get(providerRuntime);
  const recordReadiness = (status: "ready" | "failed", error?: Error, backup?: ProviderChainEntry): void => {
    if (chainIndex === 0) readinessContext = runtimeReadinessContexts.get(providerRuntime);
    if (!readinessContext) return;
    const { lookup, secrets } = readinessContext;
    try {
      const previous = readProviderLaneReadiness(lookup);
      const redacted = error && secrets.reduce((message, secret) => secret ? message.replaceAll(secret, "[redacted]") : message, error.message);
      const reason = redacted
        ? extractProviderErrorDetails(new Error(redacted)).bodyExcerpt
        : previous?.status === "failed" ? previous.error : "primary provider is cooling down";
      recordProviderLaneReadiness({
        ...lookup,
        status,
        checkedAt: new Date().toISOString(),
        ...(status === "failed" ? { error: reason, ...(backup ? { backup } : {}) } : {}),
      });
    } catch (error) {
      emitNervesEvent({
        level: "error", component: "engine", event: "engine.provider_readiness_error",
        message: "could not save the provider outcome for status",
        meta: { agentName: lookup.agentName, lane: lookup.lane, error: String(error) },
      });
    }
  };
  const switchToChainEntry = async (from: number, firstCandidate: number | null, reason: { classification: ProviderErrorClassification; error: Error } | null): Promise<boolean> => {
    for (let candidate = firstCandidate; candidate !== null; candidate = nextReadyChainIndex(fallbackRoot(), fallbackChain, candidate)) {
      try {
        providerRuntime = await getChainEntryRuntime(fallbackChain[candidate], owner);
        turnTally.route(providerRuntime.id, providerRuntime.model);
        chainIndex = candidate;
        emitNervesEvent({
          level: "warn",
          component: "engine",
          event: "engine.provider_fallback",
          message: reason ? "provider failed with an error the agent cannot fix; the turn carries on with the next provider" : "turn starts on a fallback provider while the primary cools down",
          meta: {
            lane: providerLaneForFacing(facing),
            fromProvider: fallbackChain[from].provider,
            fromModel: fallbackChain[from].model,
            toProvider: fallbackChain[candidate].provider,
            toModel: fallbackChain[candidate].model,
            classification: reason?.classification ?? "cooling-down",
            ...(reason ? { error: reason.error.message.slice(0, 200) } : {}),
          },
        });
        return true;
      } catch (error) {
        recordReadiness("failed");
        coolDownProviderEntry(fallbackRoot(), fallbackChain[candidate], "auth-failure", error instanceof Error ? error : /* v8 ignore next @preserve */ new Error(String(error)));
        emitNervesEvent({
          level: "warn",
          component: "engine",
          event: "engine.provider_fallback_unavailable",
          message: "fallback provider could not be built; trying the next one",
          meta: { provider: fallbackChain[candidate].provider, model: fallbackChain[candidate].model, error: error instanceof Error ? error.message : /* v8 ignore next @preserve */ String(error) },
        });
      }
    }
    return false;
  };
  if (fallbackChain.length > 0) {
    const startIndex = firstReadyChainIndex(fallbackRoot(), fallbackChain);
    if (startIndex > 0) await switchToChainEntry(0, startIndex, null);
  }
  const rebuildCurrentRuntime = (): Promise<ProviderRuntime> => chainIndex === 0
    ? getProviderRuntime(facing, owner)
    : getChainEntryRuntime(fallbackChain[chainIndex], owner);
  // Read before the turn: a bench that ends while it runs still means the next ask may work.
  let providerMayRecoverSoon = fallbackChain.length > 0 && chainMayRecoverSoon(fallbackRoot(), fallbackChain);
  const fallBackAfterTerminalError = async (error: Error, classification: ProviderErrorClassification): Promise<boolean> => {
    recordReadiness("failed", chainIndex === 0 ? error : undefined);
    if (fallbackChain.length === 0 || !fallsBackOn(classification)) return false;
    coolDownProviderEntry(fallbackRoot(), fallbackChain[chainIndex], classification, error);
    // Read again: another chat may have benched an entry for an outage since this turn began.
    if (!waitsOnAPerson(classification) || chainMayRecoverSoon(fallbackRoot(), fallbackChain)) providerMayRecoverSoon = true;
    const from = chainIndex;
    if (!await switchToChainEntry(from, nextReadyChainIndex(fallbackRoot(), fallbackChain, from), { classification, error })) return false;
    providerRuntime.resetTurnState(messages);
    return true;
  };
  let servedAt: number | undefined;
  const provider = providerRuntime.id;
  const toolChoiceRequired = options?.hardDisableTools ? false : options?.toolChoiceRequired ?? true;
  const traceId = options?.traceId;
  const turnStartedAt = Date.now();
  // Null where nobody is waiting on a reply.
  let keepInTouch: KeepInTouch | null = null;
  let keepInTouchBuilt = false;
  emitNervesEvent({
    event: "engine.turn_start",
    trace_id: traceId,
    component: "engine",
    message: "runAgent turn started",
    meta: { channel: channel ?? "unknown", provider },
  });

  // Per-turn friend refresh: re-read friend record from disk for fresh context
  const friendStore = options?.toolContext?.friendStore;
  const friendId = options?.toolContext?.context?.friend?.id;
  let currentContext = options?.toolContext?.context;

  if (friendStore && friendId) {
    const freshFriend = await friendStore.get(friendId);
    if (freshFriend) {
      currentContext = { ...currentContext!, friend: freshFriend };
    }
  }

  const turnOrientationFrame = options?.orientationFrame
    ?? (channel ? buildOrientationFrame({ channel, messages }) : undefined);

  if (options?.requiredPromptEvidence) {
    let structuralFloor
    try {
      structuralFloor = assessRequiredPromptEvidenceBudget({
        messages,
        requiredPromptEvidence: options.requiredPromptEvidence,
        provider: providerRuntime.id,
        model: providerRuntime.model,
        contextWindowTokens: budgetWindow(providerRuntime.model),
      });
    } catch (error) {
      const invalidEvidenceError = error instanceof Error ? error : new Error(String(error));
      callbacks.onError(invalidEvidenceError, "terminal");
      options.captureGeneratedMessages?.([]);
      emitNervesEvent({
        event: "engine.turn_end",
        trace_id: traceId,
        component: "engine",
        message: "runAgent turn completed",
        meta: { done: true, sawPonder: false, sawQuerySession: false, sawBridgeManage: false },
      });
      return {
        outcome: "errored",
        error: invalidEvidenceError,
        errorClassification: "unknown",
      };
    }
    if (structuralFloor.status === "required_evidence_over_budget") {
      const budgetError = new Error(
        `required_evidence_over_budget: required current-turn evidence needs ${structuralFloor.estimatedTokens} tokens but the provider input limit is ${structuralFloor.budget.inputTokenLimit}`,
      );
      callbacks.onError(budgetError, "terminal");
      options.captureGeneratedMessages?.([]);
      emitNervesEvent({
        event: "engine.turn_end",
        trace_id: traceId,
        component: "engine",
        message: "runAgent turn completed",
        meta: { done: true, sawPonder: false, sawQuerySession: false, sawBridgeManage: false },
      });
      return {
        outcome: "errored",
        error: budgetError,
        errorClassification: "unknown",
      };
    }
  }

  // Refresh system prompt at start of each turn when channel is provided.
  // If refresh fails, retain only a recognised stable prefix (or inject a
  // minimal safe fallback) so stale dynamic state cannot regain authority.
  let structuredSystemPrompt: SystemPrompt | undefined;
  if (channel) {
    try {
      const buildSystemOptions = {
        ...options,
        relationshipContextScopes: options?.toolContext?.relationshipAuthorization?.authorizedContextScopes,
        relationshipProfileId: options?.toolContext?.relationshipAuthorization?.profileId,
        orientationFrame: turnOrientationFrame,
        ...(options?.toolContext?.delegatedCommand ? { delegatedCommand: options.toolContext.delegatedCommand } : {}),
        resumePriorWork: options?.resumePriorWork === true,
        providerCapabilities: providerRuntime.capabilities,
        supportedReasoningEfforts: providerRuntime.supportedReasoningEfforts,
      };
      const refreshed = await buildSystem(channel, buildSystemOptions, currentContext);
      structuredSystemPrompt = refreshed;
      upsertSystemPrompt(
        messages,
        flattenSystemPrompt(refreshed),
        [
          ...(options?.promptOnlyEvidenceMessages ?? []),
          ...(options?.requiredPromptEvidence?.verifiedPredecessorMessage
            ? [options.requiredPromptEvidence.verifiedPredecessorMessage]
            : []),
        ],
      );
    } catch (error) {
      const hadExistingSystemPrompt = messages[0]?.role === "system" && typeof messages[0].content === "string";
      const fallback = repairFallbackSystemPrompt(
        turnOrientationFrame!,
      );
      upsertSystemPrompt(
        messages,
        fallback,
        [
          ...(options?.promptOnlyEvidenceMessages ?? []),
          ...(options?.requiredPromptEvidence?.verifiedPredecessorMessage
            ? [options.requiredPromptEvidence.verifiedPredecessorMessage]
            : []),
        ],
      );
      emitNervesEvent({
        level: "warn",
        event: "mind.step_error",
        trace_id: traceId,
        component: "mind",
        message: "buildSystem refresh failed; using fallback prompt",
        meta: {
          channel,
          reason: error instanceof Error ? error.message : String(error),
          used_existing_prompt: hadExistingSystemPrompt,
        },
      });
    }
  }

  // My diary is never searched for someone below family.
  const guestTurn = isGuest(currentContext?.friend)
  if (channel && !guestTurn && options?.skipKeptNotes !== true) {
    await injectKeptNotes(messages, {
      channel,
      friend: currentContext?.friend,
      judge: async (input) => createKeptNotesJudge(await getProviderRuntime("agent", owner), signal)(input),
      signal,
      traceId,
    });
  }

  let done = false;
  let lastUsage: UsageData | undefined;
  let overflowRetried = false;
  // The share of the provider's request size limit this turn may use; each 413 halves it, and later steps keep it.
  let requestByteScale = 1;
  // After a 413, images from earlier turns stay out of every later request this turn: they were seen when they arrived.
  let replayedImagesOff = false;
  let lastRequestBytes = 0;
  let rejectedRequestRetried = false;
  let replayedReasoningDropped = false;
  let outcome: RunAgentOutcome = "settled";
  let completion: CompletionMetadata | undefined;
  let suspension: ApprovalSuspensionResult | undefined;
  let terminalError: Error | undefined;
  let terminalErrorClassification: ProviderErrorClassification | undefined;
  let sawSteeringFollowUp = false;
  let mustResolveBeforeHandoffActive = options?.mustResolveBeforeHandoff === true;
  let currentReasoningEffort = "medium";
  let sawSendMessageSelf = false;
  let sawPonder = false;
  let sawSettleContentMismatch = false;
  // What the agent was last asked about a report it skipped: to search for a tool first, or to file.
  let reportNudge: "search" | "file" | null = null;
  // A find_tools search nothing has followed up: no skill answered it and no tool has run since. A search that loaded tools
  // counts too: asked for a thermostat it loads await_condition and glob, so only a tool that then runs shows it helped.
  let searchLeftUnused = false;
  let sawQuerySession = false;
  let sawBridgeManage = false;
  let sawExternalStateQuery = false;
  const turnToolRecords: TurnToolRecord[] = [];
  // The engine pushes its own user messages mid-turn (steering, retry nudges); the person's turn ends where this one began.
  const turnStartLength = messages.length;
  let groundingRejections = 0; let brevityRejections = 0;
  let lastRealDraft: string | null = null;
  const privateReturnHeldTokens = new Set<string>();
  let askedAboutPrivateWork = false
  // Once-per-turn flag for the fresh-work rest gate. Without this, an agent
  // that called rest, was told "fresh work arrived", processed the items,
  // and called rest again would get the same message forever — the gate
  // condition is read from the turn-start snapshot of pendingMessages,
  // which doesn't update mid-turn. The agent only needs to be told once;
  // after that, repeated rest attempts mean they've acknowledged.
  let freshWorkGateFired = false;
  // Once-per-turn flag for the unsent-surface rest gate: the agent is told once
  // that a person it meant to tell was not reached; a second rest is its answer.
  let surfaceNotSentGateFired = false;
  let actGateFired = false;
  // Counter for no-tool-call violations. MiniMax reasoning models occasionally
  // emit only a <think>...</think> block and stop, without any tool call — even
  // when tool_choice is set to "required". Private-return requests also need
  // a hard no-tool guard: a text-only "queued" acknowledgement is false unless
  // a ponder packet created the return obligation in this turn.
  let noToolCallRetries = 0;
  const latestPrivateReturnRequest = (): string | undefined => {
    const requests = [
      latestUserMessageText(messages.slice(0, turnStartLength)),
      ...messages.slice(turnStartLength).filter((message) => message.role === "user").map((message) => messageContentText(message.content)),
    ]
    return requests.findLast(looksLikePrivateReturnRequest)
  }
  const NO_TOOL_CALL_MAX_RETRIES = 2;
  let unresolvedHistoricalEffects: HistoricalFailedEffect[] = [];
  let historicalToolFailureRetries = 0;
  // Set once a different call was refused while an earlier failed change was forced. From then on every tool is offered except
  // those in TELLS_OR_ENDS, until a change succeeds or a different one runs: the same words can ask for something new.
  let refusedAnotherChange = false;
  let providerIterations = 0;
  // Adaptive step budget: starts at the base, grows while tool calls make progress.
  let stepBudget = MAX_PROVIDER_ITERATIONS;
  // The iteration whose tool calls last made progress. The budget grows when any of the last few iterations did, so one
  // step without progress at the boundary (a speak, a check that exits 1, a rejected call) does not end a working turn.
  let lastProgressIteration = 0;
  const progressedRecently = (): boolean => lastProgressIteration > 0 && lastProgressIteration >= providerIterations - STEP_BUDGET_EXTENSION
  let stepReportIteration: number | null = null;
  // Steps taken past the budget to send a report or a message, since the budget last grew. At most STEP_BUDGET_EXTENSION.
  let deliverySteps = 0;
  // The one tool a turn may call after its step budget is used up: settle for conversations, rest for private turns.
  let stepReportTool: "settle" | "rest" = "settle";
  // Before that last call the agent may file a failure report: a turn that got stuck often has one to file.
  let wrapUpReportTries = 0;
  const mayReportInWrapUp = () => wrapUpReportTries < WRAP_UP_REPORT_TRIES
  // Once a closing call was refused, the refusal may ask for a message, so messages go through too, within the same few steps.
  let mayMessageInWrapUp = false
  const goesThroughInWrapUp = (name: string): boolean => name === "report_failure"
    ? mayReportInWrapUp()
    : mayMessageInWrapUp && deliverySteps < STEP_BUDGET_EXTENSION && DELIVERY_TOOLS.has(name)
  // Set on the step that spends the last message, so the next request says so even when that step was refused.
  let messagesSpentNote: string | null = null
  // The message tools this step had, held back ones among them.
  let messageToolNames: readonly string[] = []
  // A sole call's contract becomes advisory after two rejections. A batch must never
  // spend that allowance or treat another call as proof of an unmet prerequisite.
  const requiredDispatchRejectionCounts = new Map<string, number>();
  /** Ends the turn when an earlier failed change never ran again: whatever the agent says, nobody may read it as done. */
  const endWithoutConfirming = (toolNames: string[]): void => {
    const blockedAnswer = "I stopped without confirming the change that failed earlier, so it may not be done."
    emitNervesEvent({
      level: "warn",
      component: "engine",
      event: "engine.historical_tool_failure_retry",
      message: "unresolved historical effect exhausted deterministic tool-call retries; failing closed",
      meta: { provider: providerRuntime.id, model: providerRuntime.model, toolNames, cap: NO_TOOL_CALL_MAX_RETRIES },
    });
    pushGenerated({ role: "assistant", content: blockedAnswer })
    callbacks.onTextChunk(blockedAnswer)
    completion = { answer: blockedAnswer, intent: "blocked" }
    outcome = "blocked"
  }
  const budgetExhausted = (): boolean => {
    if (providerIterations < stepBudget) return false
    if (progressedRecently()) {
      stepBudget += STEP_BUDGET_EXTENSION
      deliverySteps = 0
      emitNervesEvent({ component: "engine", event: "engine.step_budget_extended", message: "tool progress extended the per-turn step budget", meta: { stepBudget } })
      return providerIterations >= stepBudget
    }
    return true
  }
  // After this iteration's calls: how many later steps will run tools if nothing more makes progress, told to the model
  // once that is STEP_BUDGET_NOTICE_AT or fewer, so a prepared change is not cut off by a stop it never saw coming.
  const nearBudgetNotice = (toolNames: ReadonlySet<string>): string | null => {
    // The next boundary is the first later step that reaches the budget; it extends only if this or an earlier step's
    // progress still falls in its window, and a second extension is never earned without new progress.
    const boundary = Math.max(providerIterations + 1, stepBudget)
    const grows = lastProgressIteration > 0 && lastProgressIteration >= boundary - STEP_BUDGET_EXTENSION
    const budget = grows ? stepBudget + STEP_BUDGET_EXTENSION : stepBudget
    const left = Math.max(0, budget - providerIterations - 1)
    if (left > STEP_BUDGET_NOTICE_AT) return null
    const wrapUpTool = toolNames.has("settle") ? "settle" : toolNames.has("rest") ? "rest" : null
    if (!wrapUpTool) return null
    return stepBudgetNotice(left, wrapUpTool)
  }
  // Adds the note, when there is one, to the last result the model gets for this step's batch.
  const withBudgetNote = (content: string, isLast: boolean, toolNames: ReadonlySet<string>): string => {
    const note = isLast && stepReportIteration === null ? nearBudgetNotice(toolNames) : null
    return note ? `${content}\n\n${note}` : content
  }
  const requiredToolCallNames = [...new Set(options?.requiredToolCalls?.names ?? [])];
  const dispatchedRequiredToolCalls = new Set<string>();
  const closesTurn = (calls: readonly { name: string }[]): boolean => calls.length === 1 && (calls[0].name === "settle" || calls[0].name === "rest")
  const isClosing = (assistant: OpenAI.ChatCompletionAssistantMessageParam): boolean =>
    closesTurn((assistant.tool_calls ?? []).map((call) => (call as OpenAI.ChatCompletionMessageFunctionToolCall).function))
  let lastReportsTurnedDown = 0
  const ponderClosed = (): boolean => budgetNoteToolNames.has("ponder") && (stepReportIteration !== null || budgetExhausted())
  /** Closes the tools for more work from the next step on. The one that reports stays, and those that tell someone something. */
  const startLastReport = (): void => {
    const tool = budgetNoteToolNames.has("settle") ? "settle" : budgetNoteToolNames.has("rest") ? "rest" : null
    if (!tool) throw new Error(`provider iteration limit exhausted at response ${providerIterations} with no way to report`)
    stepReportIteration = providerIterations + 1
    stepReportTool = tool
    mayMessageInWrapUp = true
    turnTally.stepBudgetExhausted()
    emitNervesEvent({ level: "warn", component: "engine", event: "engine.step_budget_exhausted", message: `step budget used up at a closing call; requesting a ${tool} progress report`, meta: { stepBudget, providerIterations } })
  }
  /**
   * What to tell the agent next when the step it was just refused on was, or now must be, its last report; null when it still
   * has other steps. A closing call skips the budget check, so one that kept being turned down would otherwise go round for ever.
   */
  const lastReportAfterRefusal = (assistant: OpenAI.ChatCompletionAssistantMessageParam): string | null => {
    if (stepReportIteration === null) {
      if (!isClosing(assistant) || !budgetExhausted()) return null
      startLastReport()
    } else {
      if (providerIterations < stepReportIteration) return null
      lastReportsTurnedDown += 1
      if (lastReportsTurnedDown >= LAST_REPORT_TRIES) {
        if (heldAnswerWentBack) {
          endWithoutHeldAnswer()
          return null
        }
        throw new Error(`provider iteration limit exhausted at response ${providerIterations}: the progress report was turned down ${lastReportsTurnedDown} times`)
      }
      stepReportIteration = providerIterations + 1
      mayMessageInWrapUp = true
    }
    return lastReportAgain(stepReportTool, messageToolNames.filter(goesThroughInWrapUp))
  }
  /**
   * Why an answer that speaks of private work goes back, or null. While ponder is open the agent can still make its promise true,
   * so a false one never goes out. A turn that can't use ponder is asked only once: the wording match is loose ("later" is enough),
   * and with ponder closed only the agent can tell a false promise from the truth about work queued earlier. What it sends after
   * that goes out. A turn that never had ponder isn't asked about its last report.
   */
  const privateReturnNudge = (answer: string, withoutPonder: string | null): string | null => {
    if (!budgetNoteToolNames.has("ponder") && stepReportIteration !== null) return null
    const refusal = privateReturnMissingPonderError({ latestUserRequest: latestPrivateReturnRequest() ?? "", answer, sawPonder, withoutPonder, ponderClosed })
    if (refusal === null || (refusal !== withoutPonder && refusal !== ANSWER_SPEAKS_OF_PRIVATE_WORK)) return refusal
    if (askedAboutPrivateWork) return null
    askedAboutPrivateWork = true
    // Being asked costs a last report none of its tries, or the asking could cost the person the answer.
    if (stepReportIteration !== null) lastReportsTurnedDown -= 1
    return refusal
  }
  const rejectAttempt = (assistant: OpenAI.ChatCompletionAssistantMessageParam, controls: OpenAI.ChatCompletionMessageParam[]): void => {
    const again = lastReportAfterRefusal(assistant) ?? messagesSpentNote
    rejectedAttempt = [structuredClone(assistant)]
    nextAttemptControls = again ? [...controls, { role: "user", content: again }] : controls
  }
  // Answer gates run only for agents that opt in (ToolContext.answerGates), on every reply the person would receive: a settle answer
  // and a plain-text reply with no tool call alike (alpha.886 replay: a plain-text reply skipped them and an invented cast went out).
  // A request-specific contract (options.requiredToolCalls) already validates its own terminal answer. Each gate has its own bounded
  // retry, and none spends the last provider iteration.
  // A rejected reply never reaches the person, and neither does the runtime's note about it: the retry gets the reason as a private
  // note, and a retry that only talks about that note is replaced by the last real draft (2026-10-11: "got it. dummy bad, no markdown,
  // no question at the end. just plain answer, cap it." went to Sam).
  // The runtime never writes into the reply itself: a draft that still fails once its retries are spent goes out as the agent wrote it
  // (2026-12-01: prefixed lines like "I haven't checked the library for that yet" reached Ari, and the Butler had to call them nonsense).
  // `replacement` is the text to deliver instead of the answer; null delivers the answer as is.
  const answerGateVerdict = (answer: string, intent?: string): { error: string | null; replacement: string | null } => {
    if (lastRealDraft !== null && GATE_NOTE_ECHO.test(answer)) {
      emitNervesEvent({ level: "warn", component: "engine", event: "engine.answer_gate_echo_replaced", message: "a retry talked about the runtime's note instead of answering; delivering the last real draft", meta: { length: answer.length } })
      return { error: null, replacement: lastRealDraft }
    }
    const error = answerGateCheck(answer, intent)
    if (error) lastRealDraft = answer
    return { error: error ? privateGateNote(error) : null, replacement: null }
  }
  const answerGateCheck = (answer: string, intent: string | undefined): string | null => {
    const gates = options?.requiredToolCalls ? undefined : options?.toolContext?.answerGates
    const retriesLeft = providerIterations < stepBudget - 1
    let groundingError: string | null = null
    const grounding = gates?.sourceGrounding && groundingRejections < ANSWER_GATE_MAX_REJECTIONS && retriesLeft
      ? sourceGroundingFinding({ answer, userText: userTexts(messages).join("\n"), latestUserText: latestUserMessageText(messages.slice(0, turnStartLength)), knownText: priorTurnsText(messages.slice(0, turnStartLength)), tools: turnToolRecords, lookups: gates.sourceGrounding })
      : null
    if (grounding) {
      groundingRejections += 1
      groundingError = grounding.message
      emitNervesEvent({ level: "warn", component: "engine", event: "engine.answer_gate_rejected", message: "answer named things from a work that the turn did not look up; sending the model back", meta: { gate: "source_grounding", rejection: groundingRejections, cap: ANSWER_GATE_MAX_REJECTIONS, lookupsRun: grounding.lookups } })
    }
    let brevityError: string | null = null
    if (!groundingError && gates?.brevity && !options?.toolContext?.context?.isGroupChat && brevityRejections < ANSWER_STYLE_MAX_RETRIES && retriesLeft
      && briefStyleRequested(userTexts(messages), savedCommunicationPreference(options?.toolContext?.context?.friend))) {
      brevityError = briefStyleViolation(answer, intent)
      if (brevityError) {
        brevityRejections += 1
        emitNervesEvent({ level: "warn", component: "engine", event: "engine.answer_gate_rejected", message: "answer broke the person's brevity request; sending the model back", meta: { gate: "brevity", rejection: brevityRejections, cap: ANSWER_STYLE_MAX_RETRIES } })
      }
    }
    return groundingError ?? brevityError
  }
  /** Why an answer goes back for a report_failure it skipped, or null. Holds a settle and a plain-text reply alike. It goes back
   * once, or once more when it was told to search first and the search led to nothing: the Butler did just that, then said no
   * again with nothing left to ask him for the report (2026-12-25). */
  const unfiledReportNudge = (answer: string, intent: string | undefined, offered: ReadonlyArray<{ function: { name: string } }>): string | null => {
    const offersReport = OFFERS_A_REPORT.test(answer)
    const saysNoTool = SAYS_NO_TOOL.test(answer)
    if (!(intent === "blocked" || searchLeftUnused || offersReport || saysNoTool) || reportNudge === "file" || (reportNudge === "search" && !searchLeftUnused) || providerIterations >= stepBudget - 2
      || !offered.some((tool) => tool.function.name === "report_failure") || turnToolRecords.some((record) => record.name === "report_failure")) return null
    reportNudge = saysNoTool && !offersReport && !searchLeftUnused ? "search" : "file"
    emitNervesEvent({ level: "warn", component: "engine", event: "engine.settle_blocked_without_report", message: "answer at a tool gap with report_failure unused; sending it back", meta: { asked: reportNudge, intent: intent ?? null, searched: searchLeftUnused, offered: offersReport, saysNoTool } })
    if (offersReport) return FLOW_TOOL_REFUSALS.answerOffersReport
    // The empty search is the plainest evidence, so its note comes before the blocked one, which allows for waiting on the person.
    if (searchLeftUnused) return FLOW_TOOL_REFUSALS.settleSearchedWithoutReport
    return reportNudge === "search" ? FLOW_TOOL_REFUSALS.answerSaysNoTool : FLOW_TOOL_REFUSALS.settleBlockedWithoutReport
  }
  // The holds the agent has already been told about.
  const heldCallsAsked = new WeakSet<object>()
  const heldCallsFrom = Math.max(0, messages.length - (options?.pausedHeldCalls?.messages ?? 0))
  let offeredTools: ToolSelection | undefined
  const heldCallsOwed = () => heldCallsNotRun(messages.slice(heldCallsFrom), (name, args) =>
    // The shell's risk profile only knows a few risky commands, and most MCP tools have a changing one, so what only looks is asked first.
    name === "shell" ? !shellCommandLooksUp(String(args.command))
      : !resolveToolDefinition(name, offeredTools)?.looksUp && riskProfileForToolName(name, args, offeredTools)?.mutates !== "none")
  // An answer went back over a held call. Until another ends the turn, or a speak comes after the last piece of work, the person
  // has been told nothing that takes its place.
  let heldAnswerWentBack = options?.pausedHeldCalls?.answerOwed ?? false
  let spokeAfterWork = false
  let heldAnswerRetries = 0
  // A draft from before a held call was dealt with may be untrue by the time another answer comes, so it never replaces one.
  let callsWereHeld = options?.pausedHeldCalls !== undefined
  let noteEchoAsked = false
  const dropDraftFromBeforeHold = (): void => { if (callsWereHeld) lastRealDraft = null }
  /** With no draft left to send instead, a reply that talks about the runtime's note goes back once. An honest one can be sent again. */
  const noteEchoNudge = (answer: string): string | null => {
    if (!heldAnswerWentBack || noteEchoAsked || lastRealDraft !== null || stepReportIteration !== null || !GATE_NOTE_ECHO.test(answer)) return null
    noteEchoAsked = true
    spokeAfterWork = false
    leaveRoomToAnswer()
    return FLOW_TOOL_REFUSALS.answerEchoesNote
  }
  const heldAnswerOwed = (): boolean => heldAnswerWentBack && !spokeAfterWork
  // Asking mustn't cost the turn its answer: it leaves room to make the call and to answer, however late the turn is.
  const leaveRoomToAnswer = (): void => { stepBudget = Math.max(stepBudget, providerIterations + HELD_CALL_STEPS) }
  /** Why a turn about to end goes back while calls held in it never ran, or null. The last progress report can't go back. */
  const heldCallNudge = (ending: "answer" | "silence"): string | null => {
    const reminder = stepReportIteration === null ? heldCallsReminder(heldCallsOwed(), heldCallsAsked) : null
    if (!reminder) return null
    if (ending === "answer") {
      heldAnswerWentBack = true
      spokeAfterWork = false
    }
    leaveRoomToAnswer()
    return FLOW_TOOL_REFUSALS[reminder.overtaken ? "overtakenCallsNotRun" : "heldCallsNotRun"](reminder.calls, ending)
  }
  /** Why a turn can't end in silence yet, or null. */
  const silentEndNudge = (): string | null => {
    if (!heldAnswerOwed()) return heldCallNudge("silence")
    if (stepReportIteration !== null || heldAnswerRetries >= HELD_ANSWER_MAX_RETRIES) return null
    heldAnswerRetries += 1
    leaveRoomToAnswer()
    emitNervesEvent({ level: "warn", component: "engine", event: "engine.held_answer_still_owed", message: "turn about to end in silence after its answer went back; asking for one", meta: { attempt: heldAnswerRetries, cap: HELD_ANSWER_MAX_RETRIES } })
    return FLOW_TOOL_REFUSALS.heldAnswerStillOwed
  }
  /** Ends a turn that gave no answer it could send after its first went back. The draft may be untrue, so it never goes out in place of one. */
  const endWithoutHeldAnswer = (): void => {
    const blockedAnswer = "I stopped before I'd finished, so what you asked for may not be done."
    emitNervesEvent({ level: "error", component: "engine", event: "engine.held_answer_never_came", message: "the agent gave no answer after its first went back; telling the person the work may not be done", meta: { attempts: heldAnswerRetries } })
    callbacks.onClearText?.()
    pushGenerated({ role: "assistant", content: blockedAnswer })
    callbacks.onTextChunk(blockedAnswer)
    completion = { answer: blockedAnswer, intent: "blocked" }
    outcome = "blocked"
    done = true
  }
  // The tools this step offered, so a whole-batch rejection can carry the step-budget note too.
  let budgetNoteToolNames: ReadonlySet<string> = new Set()
  const refusalResults = (assistant: OpenAI.ChatCompletionAssistantMessageParam, reasons: string[]): OpenAI.ChatCompletionToolMessageParam[] => {
    const calls = assistant.tool_calls!
    return calls.map((call, index) => ({
      role: "tool", tool_call_id: call.id, content: withBudgetNote(reasons[index]!, index === calls.length - 1, budgetNoteToolNames),
    }))
  }
  const rejectToolBatch = (assistant: OpenAI.ChatCompletionAssistantMessageParam, reasons: string[]): void =>
    rejectAttempt(assistant, refusalResults(assistant, reasons))
  // A refused call stays in the history with its answer. Dropped after one step, the agent that reported the refusal finds no
  // call when it looks back and decides it made it up (2026-12-24: Housesitter confessed six times to calls it had really made).
  // Two stay out. A refused settle's draft reached nobody, and kept, it would read as something the agent had said. Calls that
  // share an id would make a provider refuse every later request.
  const keepRefusedToolBatch = (assistant: OpenAI.ChatCompletionAssistantMessageParam, reasons: string[]): void => {
    const calls = assistant.tool_calls!
    const settles = calls.some((call) => call.type === "function" && call.function.name === "settle")
    if (settles || new Set(calls.map((call) => call.id)).size < calls.length) rejectToolBatch(assistant, reasons)
    // Text written beside the call was held back with it, so only the call is kept.
    else {
      const results = refusalResults(assistant, reasons)
      pushGenerated({ ...assistant, content: null }, ...results)
      const again = lastReportAfterRefusal(assistant)
      if (again) nextAttemptControls = [{ role: "user", content: again }]
      // A provider that keeps its own copy of the turn has the call but not its answer, and would refuse the next request.
      providerRuntime.resetTurnState(messages)
    }
  }
  const pendingRequiredToolCalls = (): { missing: string[]; message: string } | null => {
    const missing = requiredToolCallNames.filter((name) => !dispatchedRequiredToolCalls.has(name));
    return missing.length > 0
      ? { missing, message: `${options!.requiredToolCalls!.retryMessage} Missing required tool calls: ${missing.join(", ")}.` }
      : null;
  };
  const queueRequiredCorrection = (assistant: OpenAI.ChatCompletionAssistantMessageParam, message: string, limitContext: string): void => {
    // A report has its own tries once the budget is used up, but none can make up for a required call: the tools are closed.
    const reporting = stepReportIteration !== null || isClosing(assistant)
    if ((stepReportIteration !== null || budgetExhausted()) && (!reporting || pendingRequiredToolCalls())) {
      // The answer that went back could have gone out, so asking about it never ends the turn in an error.
      if (heldAnswerWentBack) return endWithoutHeldAnswer()
      throw new Error(`provider iteration limit exhausted at response ${stepBudget} ${limitContext}`)
    }
    // A rejected tool call (settle, a terminal tool) is answered by its own tool result, so the agent reads why and corrects course.
    if (assistant.tool_calls?.length) rejectToolBatch(assistant, assistant.tool_calls.map(() => message))
    else rejectAttempt(assistant, [{ role: "user", content: message }])
  }
  const toolLoopState = createToolLoopState();
  const toolFrictionLedger = createToolFrictionLedger();
  const finishTerminalProviderError = (error: Error, classification: ProviderErrorClassification): void => {
    terminalError = error;
    terminalErrorClassification = classification;

    /* v8 ignore start — auth-failure guidance: tested via provider error classification tests @preserve */
    if (terminalErrorClassification === "auth-failure") {
      const agentName = getAgentName()
      const currentProvider = providerRuntime.id
      callbacks.onError(new Error(buildAuthFailureGuidance(
        currentProvider,
        providerRuntime.model,
        agentName,
        terminalError.message,
      )), "terminal")
    } else {
      callbacks.onError(terminalError, "terminal");
    }
    /* v8 ignore stop */

    const errorDetails = extractProviderErrorDetails(terminalError);
    emitNervesEvent({
      level: "error",
      event: "engine.error",
      trace_id: traceId,
      component: "engine",
      message: terminalError.message,
      meta: {
        provider: providerRuntime.id,
        model: providerRuntime.model,
        errorClassification: terminalErrorClassification,
        ...(errorDetails.status !== undefined ? { httpStatus: errorDetails.status } : {}),
        ...(errorDetails.bodyExcerpt ? { bodyExcerpt: errorDetails.bodyExcerpt } : {}),
        summary: summarizeProviderError(
          terminalError,
          terminalErrorClassification,
          providerRuntime.id,
          providerRuntime.model,
        ),
      },
    });
    // Only legacy input can still contain unaccepted calls. Generated output
    // has crossed acceptance; a later provider failure cannot revoke effects.
    if (generatedMessages.length === 0) stripLastToolCalls(messages);
    outcome = "errored";
    done = true;
  };
  // Prevent MaxListenersExceeded warning — each iteration adds a listener
  try { require("events").setMaxListeners(50, signal); } catch { /* unsupported */ }

  try {
  const toolPreferences = currentContext?.friend?.toolPreferences;
  const filterTrustedTools = (tools: OpenAI.ChatCompletionFunctionTool[], selected: ToolSelection) => tools.filter((tool) =>
    !selected.engine.some((engine) => engine.function.name === tool.function.name)
    && (channel !== "inner" || !["send_message", "surface"].includes(tool.function.name)
      || selected.ordinary.some((definition) => definition.tool.function.name === tool.function.name)))
  const channelCapabilities = channel ? getChannelCapabilities(channel) : undefined
  // A caller that hands the turn its own tool list has already chosen the menu, so a late server adds to it only when it says so.
  const toolServers = new TurnToolServers(options?.mcpManager, (fits) =>
    !options?.hardDisableTools && (options?.tools === undefined || options.lateServersJoinTools === true) && turnAdmitsTool(fits, channelCapabilities, options?.toolContext))
  const selectCurrentTools = (): ToolSelection => {
    if (options?.hardDisableTools) return Object.freeze({ ordinary: Object.freeze([]), engine: Object.freeze([]) })
    const selected = selectToolsForChannel(
      channelCapabilities, toolPreferences, currentContext,
      providerRuntime.capabilities, toolServers.view, providerRuntime.model,
      { ...options?.toolContext, ...(options?.habitSession ? { habitSession: options.habitSession } : {}) },
    )
    const ordinary = options?.tools !== undefined && !options.toolContext?.relationshipAuthorization
      ? filterTrustedTools(options.tools, selected).flatMap((tool) => {
        const definition = resolveToolDefinition(tool.function.name, selected) ?? resolveToolDefinition(tool.function.name)
        return definition ? [{ ...definition, tool }] : []
      })
      : selected.ordinary
    const bound = bindCurrentIngressEvidenceLocator(ordinary.map((definition) => definition.tool), options?.toolContext?.currentIngressEvidence)
    return Object.freeze({
      ordinary: Object.freeze(ordinary.map((definition, index) => definition.tool === bound[index]
        ? definition : Object.freeze({ ...definition, tool: bound[index]! }))),
      engine: selected.engine,
    })
  }
  const relationship = options?.toolContext?.relationshipAuthorization
  const relationshipToolNames = relationship?.advertisedToolNames
  const offerTools = (begun: boolean) => {
    let selection = selectCurrentTools()
    if (!options?.hardDisableTools && options?.tools !== undefined && relationship) {
      const callers = new Set(options.tools.map((tool) => tool.function.name))
      // The caller's list was checked word for word when the turn began. A product may have reworded a tool since, which must not end the turn.
      selection = reduceToolSelection(selection, !begun ? options.tools
        : selection.ordinary.filter((definition) => toolServers.joinedLate(definition.mcpServer) || callers.has(definition.tool.function.name)).map((definition) => definition.tool))
    }
    const unbound = !options?.hardDisableTools && !relationship && options?.tools
      ? filterTrustedTools(options.tools, selection)
      : selection.ordinary.map((definition) => definition.tool)
    return {
      selection,
      base: bindCurrentIngressEvidenceLocator(
        relationshipToolNames ? unbound.filter((tool) => relationshipToolNames.includes(tool.function.name)) : unbound,
        options?.toolContext?.currentIngressEvidence,
      ),
      definitions: new Map(selection.ordinary.map((definition) => [definition.tool.function.name, definition])),
    }
  }
  let { selection: toolSelection, base: baseTools, definitions: ordinaryDefinitionsByName } = offerTools(false)
  offeredTools = toolSelection
  // Augment tool context with reasoning effort controls from provider
  const baseToolContext: ToolContext = options?.toolContext
    ?? { signin: async () => undefined, ...(turnOrientationFrame ? { orientationFrame: turnOrientationFrame } : {}) }
  const habitSession = options?.habitSession ?? baseToolContext?.habitSession
  const augmentedToolContext: ToolContext & { toolSelection: ToolSelection } = {
        ...baseToolContext,
        signal,
        supportedReasoningEfforts: providerRuntime.supportedReasoningEfforts,
        setReasoningEffort: (level: string) => { currentReasoningEffort = level; },
        activeWorkFrame: options?.activeWorkFrame,
        orientationFrame: turnOrientationFrame ?? baseToolContext.orientationFrame,
        ...(habitSession ? { habitSession } : {}),
        toolSelection,
        selectCurrentTools,
        notesShown: new Set(),
      };
  const trustedToolContext = options?.toolContext || turnOrientationFrame || habitSession || signal ? augmentedToolContext : undefined
  // For one call: executeTool calls beforeHandler only once its guards pass, just before the handler runs.
  const withDispatchNotice = (context: ToolContext, name: string): ToolContext => ({
    ...context,
    beforeHandler: () => callbacks.onToolDispatch?.(name),
  })
  unresolvedHistoricalEffects = historicalFailedEffectsForExactRepeatedRequest(messages, toolSelection)
  const failedEarlier = new Set(unresolvedHistoricalEffects.map((effect) => effect.fingerprint))

  // Rebase provider-owned turn state from canonical messages at user-turn start.
  // This prevents stale provider caches from replaying prior-turn context.
  providerRuntime.resetTurnState(messages);

  const loadedDeferredTools: string[] = []
  // A server that came up after the turn began brings its tools into it.
  const takeUpLateTools = (): void => {
    ({ selection: toolSelection, base: baseTools, definitions: ordinaryDefinitionsByName } = offerTools(true))
    augmentedToolContext.toolSelection = toolSelection
    offeredTools = toolSelection
  }
  let toolServerNoteSent = false
    while (!done) {
    if (toolServers.refresh()) takeUpLateTools()
    if (await toolServers.waitFor(requiredToolCallNames, signal)) takeUpLateTools()
    // Channel-based tool filtering:
    // - Private runtime: exclude send_message (delivery via surface), observe (no one to observe)
    // - All outward channels (1:1, group, reaction): observe available
    //
    // ponder, settle/rest, surface, and observe are always assembled based on channel context.
    // ponder is available in ALL channels (outer: think privately, inner: keep turning).
    // Private runtime gets restTool instead of settleTool (rest = end turn, gated by attention queue).
    // toolChoiceRequired only controls whether tool_choice: "required" is set in the API call.
    const isPrivateRuntimeChannel = channel === "inner";
    const unscopedOrdinaryActiveTools = [
        ...baseTools,
        ...toolSelection.engine,
      ];
    const scopedOrdinaryActiveTools = relationshipToolNames
      ? unscopedOrdinaryActiveTools.filter((tool) => relationshipToolNames.includes(tool.function.name))
      : unscopedOrdinaryActiveTools
    // The catalog narrows only what is advertised; the scoped list above is still the authority on what may exist.
    // Doors whose card isn't eager wait for find_tools (or a skill that declares them).
    // A caller that hands the turn its own tool list has already chosen the menu, so only the default selection defers.
    const deferralPossible = !options?.hardDisableTools && options?.tools === undefined
    const deferralKeep = new Set(requiredToolCallNames)
    for (const effect of unresolvedHistoricalEffects) deferralKeep.add(effect.name)
    const toolCatalog = buildToolCatalog(scopedOrdinaryActiveTools.map((tool) => {
      const definition = ordinaryDefinitionsByName.get(tool.function.name)
      return { tool, ax: definition?.ax, mcpServer: definition?.mcpServer }
    }))
    const deferralPool = deferralPossible ? partitionCatalog(scopedOrdinaryActiveTools, toolCatalog, [], deferralKeep).deferred : []
    const deferralHistory = deferralPossible ? namesLoadedInHistory(messages, new Set(deferralPool.map((tool) => tool.function.name))) : []
    const ordinaryActiveTools = deferralPossible
      ? partitionCatalog(scopedOrdinaryActiveTools, toolCatalog, [...new Set([...loadedDeferredTools, ...deferralHistory])], deferralKeep).active
      : scopedOrdinaryActiveTools
    const candidateActiveTools = options?.hardDisableTools
      ? []
      : ordinaryActiveTools;
    const candidateToolNames = new Set(candidateActiveTools.map((tool) => tool.function.name))
    // await_condition usually waits behind find_tools, but calling it by name works, so ask the full list.
    const nothingQueued = nothingQueuedThisStep(scopedOrdinaryActiveTools.some((tool) => tool.function.name === "await_condition"))
    turnTally.offer(candidateActiveTools, deferralPool, ordinaryDefinitionsByName)
    budgetNoteToolNames = candidateToolNames
    const messageTools = [...candidateActiveTools, ...deferralPool.filter((tool) => !candidateToolNames.has(tool.function.name))].filter((tool) => DELIVERY_TOOLS.has(tool.function.name))
    messageToolNames = messageTools.map((tool) => tool.function.name)
    const unadvertisedRequiredTool = requiredToolCallNames.find((name) => !candidateToolNames.has(name))
    if (unadvertisedRequiredTool && !signal?.aborted) {
      emitNervesEvent({ level: "error", component: "engine", event: "engine.required_tool_unadvertised", message: "required tool is not advertised for the active channel", meta: { toolName: unadvertisedRequiredTool, channel: String(channel) } })
      throw new Error(`required tool is not advertised for this channel: ${unadvertisedRequiredTool}`)
    }
    const forcedHistoricalToolNames = new Set(
      unresolvedHistoricalEffects
        .map((effect) => effect.name)
        .filter((name) => candidateToolNames.has(name)),
    )
    const forcingHistoricalEffect = forcedHistoricalToolNames.size > 0
    const activeTools = stepReportIteration !== null
      ? [...new Set([...candidateActiveTools, ...messageTools])].filter((tool) => tool.function.name === stepReportTool || goesThroughInWrapUp(tool.function.name))
      : forcingHistoricalEffect
      ? candidateActiveTools.filter((tool) => refusedAnotherChange
        ? !TELLS_OR_ENDS.has(tool.function.name)
        : forcedHistoricalToolNames.has(tool.function.name))
      : candidateActiveTools
    const activeToolNames = new Set(activeTools.map((tool) => tool.function.name));
    const offersPonder = activeToolNames.has("ponder")
    const steeringFollowUps = options?.drainSteeringFollowUps?.() ?? [];
    if (steeringFollowUps.length > 0) {
      const hasSupersedingFollowUp = steeringFollowUps.some((followUp) => followUp.effect === "clear_and_supersede");
      if (hasSupersedingFollowUp) {
        mustResolveBeforeHandoffActive = false;
        options?.setMustResolveBeforeHandoff?.(false);
        outcome = "superseded";
        break;
      }
      if (steeringFollowUps.some((followUp) => followUp.effect === "set_no_handoff")) {
        mustResolveBeforeHandoffActive = true;
        options?.setMustResolveBeforeHandoff?.(true);
      }
      sawSteeringFollowUp = true;
      for (const followUp of steeringFollowUps) {
        messages.push({ role: "user", content: followUp.text });
      }
      providerRuntime.resetTurnState(messages);
    }
    // Yield so pending I/O (stdin Ctrl-C) can be processed between iterations
    await new Promise((r) => setImmediate(r));
    if (signal?.aborted) {
      outcome = "aborted";
      break;
    }
    try {
      const budgetOptions = {
        requiredPromptEvidence: options?.requiredPromptEvidence,
        provider: providerRuntime.id,
        model: providerRuntime.model,
        contextWindowTokens: budgetWindow(providerRuntime.model),
      }
      const canonicalBudget = applyPromptBudget({ ...budgetOptions, messages })
      const currentUserMessage = budgetOptions.requiredPromptEvidence?.currentUserMessage
        ?? canonicalBudget.messages.findLast((message) => message.role === "user")
      // Keep retry controls attached to the genuine request, not to canonical history.
      const corrected = rejectedAttempt.length > 0 || nextAttemptControls.length > 0
      let attemptMessages = corrected
        ? [...applyPromptBudget({
            ...budgetOptions,
            requiredPromptEvidence: budgetOptions.requiredPromptEvidence ?? (currentUserMessage ? { currentUserMessage } : undefined),
            messages: [...canonicalBudget.messages, ...rejectedAttempt, ...nextAttemptControls],
          }).messages]
        : [...canonicalBudget.messages]
      // Whatever path built this request, every tool call reaches the provider with a result: a gap the runtime left must
      // never 400 the turn and leave the agent unable to answer.
      repairOrphanedToolCalls(attemptMessages)
      attemptMessages = attemptMessages.map((message) => message.role === "assistant" && message.tool_calls
        ? { ...message, tool_calls: message.tool_calls.map(sendableToolCall) }
        : message)
      const currentTurnStart = (): number => currentUserMessage ? Math.max(0, attemptMessages.indexOf(currentUserMessage)) : 0
      if (replayedReasoningDropped) attemptMessages = dropReplayedReasoning(attemptMessages, currentTurnStart())
      // Sent with each request while it holds and never kept, so the history has no stale word about a server.
      const toolServerNote = toolServers.note(ordinaryDefinitionsByName, stepReportIteration !== null)
      if (toolServerNote) attemptMessages.push({ role: "user", content: toolServerNote })
      // A last report can't go back over a held call, so each request for it names every one that hasn't run, asked about before or
      // not. A report_failure filed first drops the instruction that came with the stop.
      const heldAtLastReport = stepReportIteration === null ? [] : heldCallsOwed()
      if (heldAtLastReport.length > 0) attemptMessages.push({ role: "user", content: FLOW_TOOL_REFUSALS.heldCallsAtLastReport(listHeldCalls(heldAtLastReport)) })
      if (corrected || canonicalBudget.status !== "within_budget" || replayedReasoningDropped || toolServerNote || toolServerNoteSent || heldAtLastReport.length > 0) providerRuntime.resetTurnState(attemptMessages)
      const turnCallbackBufferRef: { current: HabitCallbackBuffer | null } = { current: null };
      const callProviderTurn = async (): Promise<TurnResult> => {
        callbacks.onModelStart();
        turnCallbackBufferRef.current = habitSession
          ? createHabitCallbackBuffer(callbacks)
          : callbacks.settleOutputMode === "final_only" || relationship !== undefined
            ? createFinalOnlyTextBuffer(callbacks)
            : null;
        // Every request fits the provider's size limit before it leaves: a 413 must never end the turn.
        const fixedBytes = requestBytes(activeTools) + requestBytes(deferralPool) + requestBytes(structuredSystemPrompt) + 16_384
        const byteBudget = Math.max(0, Math.floor(maxRequestBytes(providerRuntime.id) * requestByteScale) - fixedBytes)
        if (replayedImagesOff) attemptMessages = dropReplayedImages(attemptMessages, currentTurnStart())
        const fittedRequest = fitRequestBytes(attemptMessages, byteBudget, currentTurnStart())
        lastRequestBytes = fittedRequest.bytes + fixedBytes
        if (fittedRequest.imagesDropped + fittedRequest.messagesDropped + fittedRequest.resultsShortened > 0) {
          attemptMessages = fittedRequest.messages
          providerRuntime.resetTurnState(attemptMessages)
          emitNervesEvent({ level: "info", component: "engine", event: "engine.request_bytes_fitted", message: "fitted the request under the provider's size limit", meta: { provider: providerRuntime.id, model: providerRuntime.model, budget: byteBudget, bytes: fittedRequest.bytes, imagesDropped: fittedRequest.imagesDropped, messagesDropped: fittedRequest.messagesDropped, resultsShortened: fittedRequest.resultsShortened, scale: requestByteScale } })
        }
        try {
          const requestMessages = joinAdjacentUserMessages(attemptMessages)
          const result = await providerRuntime.streamTurn({
            messages: requestMessages,
            activeTools,
            // A step narrowed to one tool (a step report, a forced repeat) sends no held-back doors either.
            ...(deferralPool.length > 0 && activeTools === candidateActiveTools ? { deferredTools: deferralPool } : {}),
            callbacks: turnCallbackBufferRef.current?.callbacks ?? callbacks,
            signal,
            traceId,
            toolChoiceRequired: options?.hardDisableTools ? false : forcingHistoricalEffect || toolChoiceRequired,
            reasoningEffort: currentReasoningEffort,
            eagerSettleStreaming: true,
            systemPrompt: structuredSystemPrompt,
          });
          if (options?.onAdvisoriesDelivered && structuredSystemPrompt && !signal?.aborted) {
            const system = requestMessages.find((message) => message.role === "system")?.content
            const advisories = options.pendingMessages?.filter((message) => message.advisory)
            if (typeof system === "string" && advisories?.length && advisories.every((message) => system.includes(pendingMessageLine(message)))) {
              options.onAdvisoriesDelivered()
            }
          }
          return result
        } catch (error) {
          turnCallbackBufferRef.current?.discard();
          turnCallbackBufferRef.current = null;
          if (signal?.aborted) throw new ProviderAttemptAbortError()
          throw error
        }
      }

      const callProviderTurnWithOverflowRecovery = async (): Promise<TurnResult> => {
        try {
          return await callProviderTurn()
        } catch (error) {
          if (error instanceof ProviderAttemptAbortError) throw error
          // 413 is about bytes, not tokens: leave out earlier turns' images, then halve what this turn sends, until it fits.
          if ((error as { status?: unknown }).status === 413 && (!replayedImagesOff || lastRequestBytes / 2 >= MIN_REQUEST_BYTES)) {
            if (replayedImagesOff) requestByteScale = Math.min(requestByteScale / 2, lastRequestBytes / 2 / maxRequestBytes(providerRuntime.id))
            replayedImagesOff = true
            emitNervesEvent({ level: "warn", component: "engine", event: "engine.request_too_large_retry", message: "provider refused the request as too large; retrying under a smaller size budget", meta: { provider: providerRuntime.id, model: providerRuntime.model, scale: requestByteScale } })
            callbacks.onError(new Error("request too large, sending less history and retrying..."), "transient");
            return callProviderTurnWithOverflowRecovery()
          }
          // A provider may refuse an oversized request with a bare 400 (Copilot does): at half the window or more, treat it as one unless it says why.
          const refusedLarge = isRejectedRequest(error) && providerRuntime.classifyError(error as Error) === "unknown" && estimateTokensForMessages(attemptMessages) * 2 >= getContextConfig(providerRuntime.model).maxTokens
          if ((isContextOverflow(error) || refusedLarge) && !overflowRetried) {
            overflowRetried = true;
            const protectedStart = currentUserMessage ? Math.max(0, attemptMessages.indexOf(currentUserMessage)) : 0
            const currentAttempt = attemptMessages.slice(protectedStart)
            const overflowMessages = attemptMessages.slice(0, protectedStart).map((message) => message.role === "assistant" ? { ...message } : message)
            stripLastToolCalls(overflowMessages);
            overflowMessages.push(...currentAttempt)
            const { maxTokens, contextMargin } = getContextConfig(providerRuntime.model);
            const trimmed = trimMessages(overflowMessages, maxTokens, contextMargin, maxTokens * 2);
            const requiredEvidence = options?.requiredPromptEvidence;
            const requiredMessages = new Set<OpenAI.ChatCompletionMessageParam>([
              ...(requiredEvidence?.verifiedPredecessorMessage ? [requiredEvidence.verifiedPredecessorMessage] : []),
              ...currentAttempt,
            ]);
            const trimmedMessages = new Set(trimmed);
            attemptMessages = requiredMessages.size === 0
              ? trimmed
              : overflowMessages.filter((message) => trimmedMessages.has(message) || requiredMessages.has(message));
            attemptMessages = dropReplayedImages(attemptMessages, currentTurnStart());
            providerRuntime.resetTurnState(attemptMessages);
            callbacks.onError(new Error("context trimmed, retrying..."), "transient");
            return callProviderTurn()
          }
          // A 400 for spent credit, a refused key or a busy provider is not a malformed request: correcting history cannot fix it.
          if (isRejectedRequest(error) && !rejectedRequestRetried && providerRuntime.classifyError(error as Error) === "unknown") {
            // Never leave the agent unable to answer: correct what the runtime sent, tell the agent why, and let it carry on.
            rejectedRequestRetried = true;
            replayedReasoningDropped = true;
            const detail = (error as Error).message
            attemptMessages = dropReplayedReasoning(attemptMessages, currentTurnStart())
            repairOrphanedToolCalls(attemptMessages)
            attemptMessages = [...attemptMessages, {
              role: "user",
              content: `[runtime] The provider refused my last request (${detail}). The runtime dropped reasoning replayed from earlier turns and closed any tool call left without a result. I carry on with the turn from here.`,
            }]
            providerRuntime.resetTurnState(attemptMessages);
            emitNervesEvent({ level: "warn", component: "engine", event: "engine.rejected_request_recovered", message: "provider refused the request; retrying once with corrected history", meta: { provider: providerRuntime.id, model: providerRuntime.model, detail: String(detail).slice(0, 300) } })
            callbacks.onError(new Error("provider refused the request, correcting and retrying..."), "transient");
            return callProviderTurn()
          }
          throw error
        }
      }

      const attempt = await runProviderAttempt({
        operation: "turn",
        provider: providerRuntime.id,
        model: providerRuntime.model,
        run: callProviderTurnWithOverflowRecovery,
        classifyError: (error) => providerRuntime.classifyError(error),
        // Spent credit will not come back in seconds: move straight to the next provider when one is ready.
        shouldRetry: (classification) => classification !== "usage-limit" || fallbackChain.length === 0 || nextReadyChainIndex(fallbackRoot(), fallbackChain, chainIndex) === null,
        onRetry: async (record, maxAttempts) => {
          const delayMs = record.delayMs as number
          const seconds = delayMs / 1000
          const cause = RETRY_LABELS[record.classification as ProviderErrorClassification]
          try {
            const agentName = owner?.agentName ?? getAgentName()
            if (record.provider === "openai-codex" && record.classification === "auth-failure") {
              await refreshOpenAICodexProviderCredentials(agentName, {
                force: true,
                reason: "turn-auth-failure",
              })
            }
            await refreshProviderCredentialPool(agentName, {
              preserveCachedOnFailure: true,
              providers: [record.provider],
            })
            _providerRuntimeFactories[facing] = null
            providerRuntime = await rebuildCurrentRuntime()
            providerRuntime.resetTurnState(attemptMessages)
          } catch (refreshError) {
            emitNervesEvent({
              level: "warn",
              component: "engine",
              event: "engine.provider_retry_refresh_failed",
              message: "provider credential refresh failed during retry",
              meta: { provider: record.provider, model: record.model, reason: refreshError instanceof Error ? refreshError.message : String(refreshError) },
            })
          }
          callbacks.onError(new Error(`${cause}, retrying in ${seconds}s (${record.attempt}/${maxAttempts})...`), "transient");
        },
        sleep: async (delayMs) => {
          await waitForProviderRetry(delayMs, signal)
          providerRuntime.resetTurnState(attemptMessages);
        },
      });

      if (!attempt.ok) {
        if (await fallBackAfterTerminalError(attempt.error, attempt.classification)) continue;
        finishTerminalProviderError(attempt.error, attempt.classification);
        continue;
      }

      const result = attempt.value;
      servedAt = Date.now();
      recordReadiness(chainIndex === 0 ? "ready" : "failed", undefined, chainIndex > 0 ? fallbackChain[chainIndex] : undefined);
      toolServerNoteSent = toolServerNote !== null
      toolServers.told()
      let reportNotAlone = false
      let calledClosedTool = false
      nextAttemptControls = [];
      messagesSpentNote = null
      providerIterations += 1
      turnTally.step(result.usage, providerRuntime.id, providerRuntime.model)
      if (stepReportIteration !== null) {
        // Only the report is left: a settle or rest, which gets a few tries. Telling someone something comes before it.
        const telling = result.toolCalls.filter((call) => goesThroughInWrapUp(call.name)).map((call) => call.name)
        const reports = telling.length > 0
        if (reports) {
          if (telling.includes("report_failure")) wrapUpReportTries += 1
          if (telling.some((name) => name !== "report_failure")) deliverySteps += 1
          stepReportIteration = providerIterations + 1
          reportNotAlone = telling.length < result.toolCalls.length || (telling.length > 1 && telling.includes("report_failure"))
          // The step that spends the last message says so, or the agent would go on sending what no longer goes through.
          if (mayMessageInWrapUp && deliverySteps >= STEP_BUDGET_EXTENSION && telling.some((name) => name !== "report_failure")) {
            messagesSpentNote = `no more messages go through this turn; whatever is still held stays held for the next one. ${lastReportOnly(stepReportTool, [])}`
            nextAttemptControls = [{ role: "user", content: messagesSpentNote }]
          }
        }
        const settledReport = reports || closesTurn(result.toolCalls)
        // A refusal can itself ask for more work, so once one closed the tools, calling one costs a try and not the whole report.
        calledClosedTool = mayMessageInWrapUp && result.toolCalls.length > 0 && !settledReport
        if (providerIterations > stepReportIteration || (result.toolCalls.length > 0 && !settledReport && !calledClosedTool)) {
          if (heldAnswerWentBack) {
            turnCallbackBufferRef.current?.discard()
            endWithoutHeldAnswer()
            continue
          }
          throw new Error(`provider iteration limit exhausted at response ${providerIterations} before the progress report settled`)
        }
      }
      const streamCallbackBuffer = turnCallbackBufferRef.current;
      turnCallbackBufferRef.current = null;

      // Track usage from the latest API call
      if (result.usage) lastUsage = result.usage;
      if (result.usage) learnTokenScale(providerRuntime.model, result.usage.input_tokens, estimateTokensForMessages(attemptMessages));

      // SHARED: build CC-format assistant message from TurnResult
      const msg: OpenAI.ChatCompletionAssistantMessageParam = {
        role: "assistant",
      };
      // Persist assistant content WITHOUT inline <think>...</think> blocks.
      // Reasoning content already routed through onReasoningChunk for live
      // surfacing and persisted separately as `_reasoning_items` for
      // providers that support a reasoning channel; saving it inline AND
      // alongside tool_calls causes MiniMax to reject the replayed turn
      // with "tool result's tool id not found" (error code 2013) because
      // it can't reconcile reasoning-with-tools in the same assistant
      // message. Strip aggressively at persist so the next replay is
      // clean; preserve the original reasoning trace on the message via
      // `_inline_reasoning` so debug/audit paths can still see it.
      if (result.content) {
        const stripped = stripThinkBlocksForViolationCheck(result.content);
        if (stripped.length > 0) msg.content = stripped;
        if (stripped.length !== result.content.length) {
          (msg as unknown as Record<string, unknown>)._inline_reasoning = result.content;
          emitNervesEvent({
            level: "info",
            component: "engine",
            event: "engine.inline_reasoning_stripped",
            message: "stripped inline <think> blocks from persisted assistant message; preserved on _inline_reasoning",
            meta: {
              provider: providerRuntime.id,
              model: providerRuntime.model,
              originalLength: result.content.length,
              strippedLength: stripped.length,
            },
          });
        }
      }
      if (result.toolCalls.length)
        msg.tool_calls = result.toolCalls.map((tc) => ({
          id: tc.id,
          type: "function" as const,
          function: { name: tc.name, arguments: tc.arguments },
        }));
      // Store reasoning items from the API response on the assistant message
      // so they persist through session save/load and can be restored in toResponsesInput
      const reasoningItems = result.outputItems.filter((item): item is ResponseItem & { type: "reasoning" } => "type" in item && item.type === "reasoning");
      if (reasoningItems.length > 0) {
        (msg as AssistantMessageWithReasoning)._reasoning_items = reasoningItems;
      }
      // Store thinking blocks (Anthropic) on the assistant message for round-tripping
      const thinkingItems = result.outputItems.filter((item) =>
        "type" in item && (item.type === "thinking" || item.type === "redacted_thinking"));
      if (thinkingItems.length > 0) {
        (msg as unknown as Record<string, unknown>)._thinking_blocks = thinkingItems;
      }
      const printedCall = printedCallCorrection(result, providerRuntime.id, activeTools.length > 0)
      if (printedCall) {
        streamCallbackBuffer?.discard();
        callbacks.onClearText?.();
        if (noToolCallRetries >= NO_TOOL_CALL_MAX_RETRIES) {
          if (!heldAnswerWentBack) throw new Error("the model kept writing its tool calls out as text instead of making them")
          endWithoutHeldAnswer();
          continue;
        }
        noToolCallRetries++;
        // A provider refuses an assistant message with nothing in it.
        if (!msg.content && !msg.tool_calls) msg.content = "(nothing was sent)";
        queueRequiredCorrection(msg, printedCall, "after a tool call written as text");
        continue;
      }
      // A call to a missing server's tool waits for that server's next start, and runs if it brings the tool.
      const offeredNames = new Set([...activeToolNames, ...deferralPool.map((tool) => tool.function.name)])
      const missingServerFor = (name: string) => offeredNames.has(name) || resolveToolDefinition(name) ? undefined : toolServers.serverFor(name)
      const admitsUnloaded = activeTools === candidateActiveTools || (stepReportIteration === null && refusedAnotherChange)
      const lateNames = admitsUnloaded ? result.toolCalls.map((call) => call.name).filter((name) => missingServerFor(name)) : []
      const calledLate: OpenAI.ChatCompletionFunctionTool[] = []
      if (lateNames.length > 0) {
        if (await toolServers.waitFor(lateNames, signal)) {
          takeUpLateTools()
          calledLate.push(...baseTools.filter((tool) => lateNames.includes(tool.function.name)))
          for (const tool of calledLate) loadedDeferredTools.push(tool.function.name)
        }
        if (signal?.aborted) {
          streamCallbackBuffer?.discard()
          continue
        }
      }
      // Coming up on the turn's last step must not cost a server the call that waited for it. It gets a few steps, because the
      // call may first be held until the person has been spoken to.
      const lateServers = result.toolCalls.map((call) => ordinaryDefinitionsByName.get(call.name)?.mcpServer).filter((server) => toolServers.joinedLate(server))
      if (stepReportIteration === null && lateServers.length > 0 && budgetExhausted() && lateServers.some((server) => toolServers.takeFirstCall(server))) {
        stepBudget = providerIterations + STEP_BUDGET_EXTENSION
        deliverySteps = 0
      }
      if (result.settleFinalization && !result.settleFinalization.ok) {
        // An unparseable settle is the agent's own output: nothing reached anyone, so the agent reads why and settles again.
        // Retractable callbacks have already cleared; core-owned callback buffers are discarded with the attempt.
        streamCallbackBuffer?.discard();
        queueRequiredCorrection(msg, `settle was not delivered: its arguments did not parse (${result.settleFinalization.errorCode}). Call settle again with valid JSON arguments.`, "after an unparseable settle");
        continue;
      }
      if (calledClosedTool) {
        streamCallbackBuffer?.discard()
        // Cleared first: the refusal can end the turn with an answer of its own.
        callbacks.onClearText?.()
        rejectToolBatch(msg, result.toolCalls.map((call) => call.name === stepReportTool
          ? `not executed: call ${stepReportTool} without other calls beside it.`
          : "not executed: the step budget for this turn is used up, and this tool is closed until the next turn."))
        continue
      }
      if (reportNotAlone) {
        streamCallbackBuffer?.discard()
        // This step may have spent the last such call, so say only what the next one can still do.
        const stillGo = result.toolCalls.map((call) => call.name).filter(goesThroughInWrapUp)
        const next = stillGo.includes("report_failure") ? `call report_failure alone, then ${stepReportTool} in the next step`
          : stillGo.length > 0 ? `send the message without other calls beside it, then ${stepReportTool} in the next step`
          : `no more of these go through this turn. call ${stepReportTool} alone in the next step`
        rejectToolBatch(msg, result.toolCalls.map(() => `not executed: ${next}.`))
        callbacks.onClearText?.()
        continue
      }
      const settlingNow = result.toolCalls.length === 1 && (result.toolCalls[0].name === "settle" || result.toolCalls[0].name === "rest") && activeToolNames.has(result.toolCalls[0].name)
      const usedUp = stepReportIteration === null && result.toolCalls.length > 0 && !settlingNow && budgetExhausted()
      const deliversPastBudget = usedUp && deliverySteps < STEP_BUDGET_EXTENSION && result.toolCalls.some((call) => DELIVERY_TOOLS.has(call.name))
      if (deliversPastBudget) deliverySteps += 1
      if (deliversPastBudget && !result.toolCalls.every((call) => DELIVERY_TOOLS.has(call.name))) {
        streamCallbackBuffer?.discard()
        rejectToolBatch(msg, result.toolCalls.map(() => DELIVERIES_ONLY))
        callbacks.onClearText?.()
        continue
      }
      if (usedUp && !deliversPastBudget) {
        if (forcingHistoricalEffect) {
          streamCallbackBuffer?.discard()
          callbacks.onClearText?.()
          turnTally.stepBudgetExhausted()
          endWithoutConfirming([...forcedHistoricalToolNames])
          done = true
          continue
        }
        const wrapUpTool = candidateToolNames.has("settle") ? "settle" : candidateToolNames.has("rest") ? "rest" : null
        if (!wrapUpTool) {
          throw new Error(`provider iteration limit exhausted at response ${stepBudget} before tool execution`)
        }
        // Do not error into the reply: give the model one settle-only (or rest-only) call to report progress.
        streamCallbackBuffer?.discard()
        stepReportIteration = providerIterations + 1
        stepReportTool = wrapUpTool
        rejectAttempt(msg, [
          ...result.toolCalls.map((tc) => ({ role: "tool" as const, tool_call_id: tc.id, content: "not executed: the step budget for this turn is used up." })),
          { role: "user", content: `${wrapUpTool === "settle" ? STEP_BUDGET_REPORT_INSTRUCTION : STEP_BUDGET_REST_INSTRUCTION}${candidateToolNames.has("report_failure") ? " if something is broken and you have not reported it, call report_failure first, alone; it still goes through." : ""}` },
        ])
        callbacks.onClearText?.()
        turnTally.stepBudgetExhausted()
        emitNervesEvent({ level: "warn", component: "engine", event: "engine.step_budget_exhausted", message: `step budget used up; requesting a ${wrapUpTool}-only progress report`, meta: { stepBudget, providerIterations } })
        continue
      }
      // Phase annotation for Codex provider
      const hasPhaseAnnotation = providerRuntime.capabilities.has("phase-annotation");
      const isSoleSettle = result.toolCalls.length === 1 && result.toolCalls[0].name === "settle";

      if (hasPhaseAnnotation) {
        (msg as AssistantMessageWithReasoning).phase = isSoleSettle ? "settle" : "commentary";
      }

      // Detect the MiniMax "only-thinking, no tool call" violation: no tool
      // calls returned, and the content is empty after stripping
      // <think>...</think> blocks. This is a narrow check — legitimate
      // content-only responses (text without think tags, or text outside
      // think tags) still flow through the original "no tool calls →
      // accept as-is" path so existing channels and tests are unaffected.
      const onlyThinkContent = !result.toolCalls.length
        && typeof result.content === "string"
        && stripThinkBlocksForViolationCheck(result.content).length === 0
        && result.content.length > 0;
      const nextStep = providerIterations + 1
      const nextStepCanWork = nextStep < stepBudget
        || (lastProgressIteration > 0 && lastProgressIteration >= nextStep - STEP_BUDGET_EXTENSION)
      const withoutPonder = offersPonder && stepReportIteration === null && nextStepCanWork ? null : nothingQueued

      if (!result.toolCalls.length) {
        if (forcingHistoricalEffect) {
          streamCallbackBuffer?.discard();
          callbacks.onClearText?.();
          const retryableHistoricalTools = [...forcedHistoricalToolNames]
          if (historicalToolFailureRetries >= NO_TOOL_CALL_MAX_RETRIES) {
            endWithoutConfirming(retryableHistoricalTools)
            done = true
            continue
          }
          historicalToolFailureRetries += 1
          emitNervesEvent({
            level: "warn",
            component: "engine",
            event: "engine.historical_tool_failure_retry",
            message: "unresolved historical effect returned no tool call; forcing another exact-effect attempt",
            meta: {
              provider: providerRuntime.id,
              model: providerRuntime.model,
              toolNames: retryableHistoricalTools,
              attempt: historicalToolFailureRetries,
              cap: NO_TOOL_CALL_MAX_RETRIES,
            },
          });
          // This refusal lets messages through, so an effect that is itself a message can still be tried again.
          if (stepReportIteration !== null) mayMessageInWrapUp = true
          const stillSent = retryableHistoricalTools.filter(goesThroughInWrapUp)
          const closed = retryableHistoricalTools.filter((name) => !stillSent.includes(name))
          rejectAttempt(msg, [{
            role: "user",
            content: stepReportIteration !== null
              ? [
                closed.length > 0 ? `this exact request failed before through ${closed.join(", ")}, and that change is still unconfirmed. It can't be tried again in this turn. Say plainly that it isn't confirmed; don't report it as done.` : "",
                stillSent.length > 0 ? `what failed before through ${stillSent.join(", ")} can still be sent in this turn: send exactly that again, and don't report it as done unless it succeeds.` : "",
              ].filter(Boolean).join(" ")
              : `this exact request previously reached a tool that is advertised again now. Its unresolved historical effect is through ${retryableHistoricalTools.join(", ")}. Read current state if needed, then retry the exact failed effect. Do not report completion until the effect succeeds.`,
          }]);
          continue;
        }
        const requiredToolCallsGate = pendingRequiredToolCalls();
        if (requiredToolCallsGate) {
          streamCallbackBuffer?.discard();
          callbacks.onClearText?.();
          queueRequiredCorrection(msg, requiredToolCallsGate.message, "before required tool calls completed")
          emitNervesEvent({
            level: "warn",
            component: "engine",
            event: "engine.required_tool_calls_pending",
            message: "terminal response rejected until required tool handlers dispatch",
            meta: { missingToolNames: requiredToolCallsGate.missing },
          });
          continue;
        }
        const requiredAnswerRejection = options?.requiredToolCalls?.validateTerminalAnswer?.(String(msg.content ?? ""))
        if (requiredAnswerRejection) {
          streamCallbackBuffer?.discard()
          callbacks.onClearText?.()
          queueRequiredCorrection(msg, requiredAnswerRejection, "before required terminal answer validation completed")
          emitNervesEvent({ level: "warn", component: "engine", event: "engine.required_tool_answer_rejected", message: "unsupported terminal answer rejected after required reads", meta: { answerLength: String(msg.content ?? "").length } })
          continue
        }
        // Last of these checks: it asks once, so only an answer the agent is asked about may use that up.
        // For the same reason a turn without ponder isn't asked once its retries are gone: its answer goes out as written.
        const privateReturnTextAckRetryError = offersPonder || noToolCallRetries < NO_TOOL_CALL_MAX_RETRIES
          ? privateReturnNudge(stripThinkBlocksForViolationCheck(result.content), withoutPonder)
          : null
        if (privateReturnTextAckRetryError) {
          streamCallbackBuffer?.discard();
          callbacks.onClearText?.();
          if (privateReturnTextAckRetryError === ANSWER_SPEAKS_OF_PRIVATE_WORK) {
            rejectAttempt(msg, [{ role: "user", content: privateGateNote(privateReturnTextAckRetryError) }])
            continue
          }
          if (noToolCallRetries < NO_TOOL_CALL_MAX_RETRIES) {
            noToolCallRetries++;
            emitNervesEvent({
              level: "warn",
              component: "engine",
              event: "engine.no_tool_call_retry",
              message: "model returned a text-only private-return acknowledgement without ponder; retrying with corrective nudge",
              meta: {
                attempt: noToolCallRetries,
                cap: NO_TOOL_CALL_MAX_RETRIES,
                provider: providerRuntime.id,
                model: providerRuntime.model,
                reason: "private_return_missing_ponder",
                contentLength: result.content.length,
              },
            });
            rejectAttempt(msg, [{
              role: "user",
              content: withoutPonder === null
                ? `${privateReturnTextAckRetryError} Emit the ponder(action=create, ...) tool call now, or ask a blocking clarification without saying the private work is queued.`
                : privateReturnTextAckRetryError,
            }]);
            continue;
          }

          const blockedAnswer = "I haven't started separate work on this, so don't expect a follow-up from this message.";
          emitNervesEvent({
            level: "error",
            component: "engine",
            event: "engine.private_return_missing_ponder_blocked",
            message: "private-return text acknowledgement skipped ponder through the retry cap; failing closed",
            meta: {
              cap: NO_TOOL_CALL_MAX_RETRIES,
              provider: providerRuntime.id,
              model: providerRuntime.model,
              contentLength: result.content.length,
            },
          });
          pushGenerated({ role: "assistant", content: blockedAnswer });
          callbacks.onTextChunk(blockedAnswer);
          completion = { answer: blockedAnswer, intent: "blocked" };
          outcome = "blocked";
          done = true;
          continue;
        }
        if (onlyThinkContent && toolChoiceRequired && noToolCallRetries < NO_TOOL_CALL_MAX_RETRIES) {
          streamCallbackBuffer?.discard();
          // Provider-level violation: tool_choice was required, model emitted
          // only a <think>...</think> block (or empty content) with no tool
          // call. Retry with a corrective nudge up to NO_TOOL_CALL_MAX_RETRIES
          // times. After cap, accept as-is (the readback path strips think
          // tags and surfaces a clear diagnostic).
          noToolCallRetries++;
          emitNervesEvent({
            level: "warn",
            component: "engine",
            event: "engine.no_tool_call_retry",
            message: "model returned only <think> content with no tool call despite tool_choice=required; retrying with corrective nudge",
            meta: {
              attempt: noToolCallRetries,
              cap: NO_TOOL_CALL_MAX_RETRIES,
              provider: providerRuntime.id,
              model: providerRuntime.model,
              contentLength: result.content!.length,
            },
          });
          rejectAttempt(msg, [{
            role: "user",
            content: isPrivateRuntimeChannel
              ? augmentedToolContext?.noSend === true
                ? "no tool was called this turn. this is an immutable no-send turn; call rest now without creating a continuation."
                : `no tool was called this turn. you must end every turn by calling rest${otherWaysToEnd(["surface", "ponder"], activeToolNames, ", ")}. emit the tool call now.`
              : `no tool was called this turn. you must end every turn by calling settle with your answer${otherWaysToEnd(["ponder", "observe"], activeToolNames, "/")}. emit the tool call now.`,
          }]);
          continue;
        }
        // A plain-text reply reaches the person just as a settle answer does, so the answer gates hold it too.
        const textAnswer = isPrivateRuntimeChannel ? "" : stripThinkBlocksForViolationCheck(result.content).trim()
        // An empty reply ends the turn too, and what the agent said before it stands.
        const textHeldNudge = isPrivateRuntimeChannel ? null : textAnswer ? heldCallNudge("answer") ?? noteEchoNudge(textAnswer) : silentEndNudge()
        if (textHeldNudge) {
          // A provider refuses an assistant message with nothing in it.
          if (!msg.content) msg.content = "(nothing was sent)"
          streamCallbackBuffer?.discard();
          callbacks.onClearText?.();
          rejectAttempt(msg, [{ role: "user", content: textAnswer ? privateGateNote(textHeldNudge) : textHeldNudge }]);
          continue;
        }
        if (!textAnswer && heldAnswerOwed()) {
          streamCallbackBuffer?.discard();
          endWithoutHeldAnswer();
          continue;
        }
        const textVerdict = textAnswer ? answerGateVerdict(textAnswer) : null
        if (textVerdict?.error) {
          streamCallbackBuffer?.discard();
          callbacks.onClearText?.();
          rejectAttempt(msg, [{ role: "user", content: textVerdict.error }]);
          continue;
        }
        // A polite no in plain text skips settle, so the report it owes is asked for here too.
        const textReportNudge = textAnswer && !textVerdict?.replacement ? unfiledReportNudge(textAnswer, undefined, scopedOrdinaryActiveTools) : null
        if (textReportNudge) {
          streamCallbackBuffer?.discard();
          callbacks.onClearText?.();
          rejectAttempt(msg, [{ role: "user", content: privateGateNote(textReportNudge) }]);
          continue;
        }
        if (textVerdict?.replacement) {
          streamCallbackBuffer?.discard();
          callbacks.onClearText?.();
          callbacks.onTextChunk(textVerdict.replacement);
          pushGenerated({ ...msg, content: textVerdict.replacement });
          done = true;
          continue;
        }
        // Legitimate text-only response, or cap reached — accept as-is.
        await streamCallbackBuffer?.flush();
        pushGenerated(msg);
        done = true;
      } else {
        // Reset the retry counter on any successful tool call.
        noToolCallRetries = 0;
        const preCallMessages = structuredClone(messages.filter((message) => message.role !== "system"))
        // A held-back door called by name (find_tools's description lists every one) counts as found: it is checked
        // against its own schema, runs, and stays loaded. A step narrowed to one tool admits none.
        const calledHeldBack = admitsUnloaded
          ? deferralPool.filter((tool) => !activeToolNames.has(tool.function.name) && result.toolCalls.some((call) => call.name === tool.function.name))
          : []
        // Not advertised means not yet loaded, so each is new to the loaded list.
        for (const tool of calledHeldBack) loadedDeferredTools.push(tool.function.name)
        const callableTools = [...activeTools, ...calledHeldBack, ...calledLate]
        const callableToolNames = new Set(callableTools.map((tool) => tool.function.name))
        const validatedCalls = validateToolCallBatchAtProductionBoundary(result.toolCalls, callableTools)
        const refusals = new Map<ToolCallBoundaryCall, ToolRefusal>()
        // A tool whose server is still starting counts as another change too: once refused, the next call to it waits for the server.
        const refusedForEarlierFailure = new Set(forcingHistoricalEffect && stepReportIteration === null
          ? result.toolCalls.filter(({ name }) => !callableToolNames.has(name)
            && ([...candidateActiveTools, ...deferralPool].some((tool) => tool.function.name === name) || (!refusedAnotherChange && missingServerFor(name) !== undefined)))
          : [])
        if (refusedForEarlierFailure.size > 0) refusedAnotherChange = true
        const validCalls = validatedCalls.flatMap((entry) => {
          if (!("error" in entry)) return [entry]
          const { name, id } = entry.call
          const note = refusedCallReplayNote(entry.call, callableToolNames)
          if (!callableToolNames.has(name)) {
            const missingServer = missingServerFor(name)
            refusals.set(entry.call, {
              reason: "profile_excluded",
              text: refusedForEarlierFailure.has(entry.call)
                ? neverRan(becauseOfEarlierFailure(unresolvedHistoricalEffects))
                : missingServer
                ? withCode(`${toolServers.refusal(missingServer)}${note}`, "server-not-up")
                : withCode(`rejected: this tool was not advertised for this channel; no handler was executed.${note}`, "unknown-tool"),
            })
            emitNervesEvent({
              level: "warn",
              component: "engine",
              event: "engine.unadvertised_tool_blocked",
              message: "blocked an unadvertised tool call before execution",
              meta: { channel: String(channel), toolName: name },
            })
          } else {
            refusals.set(entry.call, {
              reason: "invalid_arguments",
              text: withCode(`invalid tool arguments: ${entry.error}${note}`, "invalid-arguments"),
            })
            emitNervesEvent({
              level: "warn",
              component: "engine",
              event: "engine.tool_arguments_rejected",
              message: "tool call rejected before execution because arguments were invalid",
              meta: { toolCallId: id, toolName: name },
            })
          }
          return []
        })
        const validatedCallArguments = new Map(validCalls.map((entry) => [
          entry.call,
          entry.validated.arguments as Record<string, string>,
        ]))
        // Report in provider order, not the order in which the gates happened to reject calls.
        const reportRefusal = (call: ToolCallBoundaryCall): string | undefined => {
          const refusal = refusals.get(call)
          if (!refusal) return undefined
          const { name } = call
          const { reason, text } = refusal
          if (reason === "dependency_rejected" || reason === "inadmissible") {
            const args = validatedCallArguments.get(call)!
            callbacks.onToolStart(name, args)
            callbacks.onToolEnd(name, summarizeArgs(name, args, toolSelection), false)
          } else {
            turnTally.rejected(name)
          }
          if (reason === "dependency_rejected") {
            emitNervesEvent({
              level: "warn", component: "engine", event: "engine.required_tool_dispatch_rejected",
              message: "tool dependency rejected before handler dispatch", meta: { toolName: name },
            })
          }
          if (reason !== "authorization" && reason !== "inadmissible") {
            options?.toolBoundaryObserver?.({
              name, reason, globallyResolvable: typeof resolveToolDefinition(name)?.handler === "function",
              invoked: false, sideEffect: false,
            })
          }
          return reason === "dependency_rejected" || reason === "inadmissible" ? neverRan(text) : text
        }
        // Whether the next step can still make such a call. Past the budget only a few steps of messages are left, before the report and during it.
        const messageStepsLeft = stepReportIteration === null && !deliversPastBudget ? Infinity : STEP_BUDGET_EXTENSION - deliverySteps
        const goesThroughNext = (name: string): boolean => stepReportIteration === null ? messageStepsLeft > 0 : goesThroughInWrapUp(name)
        const sendAgain = (how: string): string => result.toolCalls.some((call) => goesThroughNext(call.name)) ? ` ${how}` : ""
        const refusalTexts = (fallback: string) => result.toolCalls.map((call) => reportRefusal(call) ?? (refusals.size ? neverRan(fallback) : fallback))
        // Duplicate ids cannot be paired with results, even if a third call has a unique id.
        if (new Set(result.toolCalls.map((call) => call.id)).size < result.toolCalls.length) {
          streamCallbackBuffer?.discard()
          rejectToolBatch(msg, refusalTexts(`rejected: duplicate tool call id in this batch.${sendAgain("Retry with distinct ids.")}`))
          continue
        }
        for (const entry of validCalls) {
          if (entry.call.name === FIND_TOOLS_NAME) continue
          if (!relationship && !toolSelection.engine.some((tool) => tool.function.name === entry.call.name)) continue
          const prepared = await preflightToolCall(entry.call.name, validatedCallArguments.get(entry.call)!, augmentedToolContext)
          if (prepared.kind !== "ready") refusals.set(entry.call, { reason: "authorization", text: neverRan(prepared.text) })
        }
        // Schema and authorization refusals stay in history. A wholly rejected retry
        // for the loop or prerequisite guards remains local to the provider attempt.
        const rejectRefused = refusals.size ? keepRefusedToolBatch : rejectToolBatch
        const stopRefusedBatch = (): boolean => {
          if (!refusals.size || (!habitSession && refusals.size < result.toolCalls.length)) return false
          streamCallbackBuffer?.discard()
          rejectRefused(msg, refusalTexts(`rejected: another call in this habit step was refused.${sendAgain("Retry this call separately.")}`))
          return true
        }
        if (stopRefusedBatch()) continue
        const habitBlockReason = await habitToolBatchBlockReason(
          habitSession,
          result.toolCalls,
          augmentedToolContext?.delegatedOrigins,
        )
        if (habitBlockReason) {
          streamCallbackBuffer?.discard();
          recordBlockedHabitSurfaceAttempts(habitSession, result.toolCalls, habitBlockReason)
          const blockedOutput = `blocked: ${habitBlockReason}. No tool side effects from this assistant message were executed.`
          keepRefusedToolBatch(msg, result.toolCalls.map(() => blockedOutput))
          emitNervesEvent({
            level: "warn",
            component: "engine",
            event: "engine.habit_tool_batch_blocked",
            message: "habit tool batch blocked before side effects",
            meta: { reason: habitBlockReason, toolCalls: result.toolCalls.map((call) => call.name) },
          })
          continue
        }
        const soleViolation = result.toolCalls.length > 1
          ? result.toolCalls.find((call) => Object.hasOwn(SOLE_CALL_REJECTION, call.name) || resolveToolDefinition(call.name, toolSelection)?.terminalProjection?.requiresSoleCall === true)
          : undefined
        if (soleViolation) {
          streamCallbackBuffer?.discard()
          const reason = SOLE_CALL_REJECTION[soleViolation.name] ?? `rejected: ${soleViolation.name} must be the only tool call.`
          rejectRefused(msg, refusalTexts(reason))
          continue
        }
        const soleTerminalCall = result.toolCalls.length === 1
          ? result.toolCalls[0]
          : null
        const soleTerminalProjection = soleTerminalCall
          ? resolveToolDefinition(soleTerminalCall.name, toolSelection)?.terminalProjection
          : undefined
        if (soleTerminalCall && soleTerminalProjection?.mode === "verbatim") {
          const terminalArgs = validatedCallArguments.get(soleTerminalCall)!
          // The tool's receipt is the whole answer, so prose written beside the call never reaches the person with it.
          streamCallbackBuffer?.discard()
          callbacks.onClearText?.()
          callbacks.onToolStart(soleTerminalCall.name, terminalArgs)
          let terminalResult: string
          let terminalSucceeded = false
          let terminalRefused = false
          const terminalNotes = collectResultNotes()
          try {
            if (options?.execTool && !relationship) {
              await callbacks.onToolDispatch?.(soleTerminalCall.name)
              terminalResult = await options.execTool(soleTerminalCall.name, terminalArgs, terminalNotes.into(trustedToolContext))
              terminalSucceeded = true
            } else {
              const execution = await executeTool(soleTerminalCall.name, terminalArgs, terminalNotes.into(withDispatchNotice(augmentedToolContext, soleTerminalCall.name)), options?.execTool)
              terminalResult = "error" in execution
                ? `error: ${execution.error instanceof Error ? execution.error.message : String(execution.error)}`
                : execution.text
              terminalSucceeded = execution.kind === "handler_succeeded"
              terminalRefused = execution.kind === "rejected_before_handler"
            }
          } catch (error) {
            terminalResult = error instanceof Error ? `error: ${error.message}` : `error: ${String(error)}`
          }
          callbacks.onToolEnd(
            soleTerminalCall.name,
            summarizeArgs(soleTerminalCall.name, terminalArgs, toolSelection),
            terminalSucceeded,
          )
          pushGenerated(msg)
          const shieldedTerminalResult = shieldDelegatedBanner(terminalResult)
          const receipt = terminalNotes.after(terminalRefused ? neverRan(shieldedTerminalResult) : shieldedTerminalResult)
          pushGenerated({ role: "tool", tool_call_id: soleTerminalCall.id, content: receipt })
          providerRuntime.appendToolOutput(soleTerminalCall.id, receipt)
          callbacks.onTextChunk(terminalResult)
          completion = { answer: terminalResult, intent: terminalSucceeded ? "complete" : "blocked" }
          outcome = terminalSucceeded ? "settled" : "blocked"
          done = true
          continue
        }
        // Check for settle sole call: intercept before tool execution
        if (isSoleSettle) {
          const settleArgs = validatedCallArguments.get(result.toolCalls[0])!
          callbacks.onToolStart("settle", settleArgs);
          const requiredToolCallsGate = pendingRequiredToolCalls();
          if (requiredToolCallsGate) {
            streamCallbackBuffer?.discard();
            callbacks.onToolEnd("settle", summarizeArgs("settle", settleArgs, toolSelection), false);
            callbacks.onClearText?.();
            queueRequiredCorrection(msg, requiredToolCallsGate.message, "before required tool calls completed")
            emitNervesEvent({
              level: "warn",
              component: "engine",
              event: "engine.required_tool_calls_pending",
              message: "settle rejected until required tool handlers dispatch",
              meta: { missingToolNames: requiredToolCallsGate.missing },
            });
            continue;
          }
          // Private-runtime attention queue gate: reject settle if items remain
          const attentionQueue = augmentedToolContext?.delegatedOrigins;
          if (isPrivateRuntimeChannel && attentionQueue && attentionQueue.length > 0) {
            streamCallbackBuffer?.discard();
            callbacks.onToolEnd("settle", summarizeArgs("settle", settleArgs, toolSelection), false);
            callbacks.onClearText?.();
            const gateMessage = FLOW_TOOL_REFUSALS.settleHeldWork;
            rejectToolBatch(msg, [gateMessage]);
            continue;
          }

          // Extract answer from the tool call arguments.
          // Supports: {"answer":"text","intent":"..."} or "text" (JSON string).
          const { answer, intent } = parseSettlePayload(result.toolCalls[0].arguments);
          const requiredAnswerRejection = options?.requiredToolCalls?.validateTerminalAnswer?.(answer)
          if (requiredAnswerRejection) {
            streamCallbackBuffer?.discard()
            callbacks.onToolEnd("settle", summarizeArgs("settle", settleArgs, toolSelection), false)
            callbacks.onClearText?.()
            queueRequiredCorrection(msg, requiredAnswerRejection, "before required terminal answer validation completed")
            emitNervesEvent({ level: "warn", component: "engine", event: "engine.required_tool_answer_rejected", message: "unsupported settle answer rejected after required reads", meta: { answerLength: answer.length } })
            continue
          }

          // Private-runtime settle: no CompletionMetadata, "(settled)" ack
          if (isPrivateRuntimeChannel) {
            streamCallbackBuffer?.discard();
            callbacks.onToolEnd("settle", summarizeArgs("settle", settleArgs, toolSelection), true);
            pushGenerated(msg);
            const settled = "(settled)";
            pushGenerated({ role: "tool", tool_call_id: result.toolCalls[0].id, content: settled });
            providerRuntime.appendToolOutput(result.toolCalls[0].id, settled);
            outcome = "settled";
            done = true;
            continue;
          }

          // The provider finalizer has already established a top-level string
          // answer before ordinary settle handling reaches this point.
          const deliveredAnswer = answer as string
          // Before the other gates: they keep the draft they turn down as one that may still go out, and this one may be untrue.
          const skipsHeldCalls = heldCallNudge("answer") ?? noteEchoNudge(deliveredAnswer)
          // Never spend the last provider iteration on this optional retry: delivering the recap beats delivering nothing.
          const contentMismatch = skipsHeldCalls !== null || sawSettleContentMismatch || providerIterations >= stepBudget - 1 ? null : settleContentMismatchError(msg.content, deliveredAnswer)
          if (contentMismatch) {
            sawSettleContentMismatch = true
            emitNervesEvent({ level: "warn", component: "engine", event: "engine.settle_content_mismatch", message: "settle answer differs from the reply text written beside it; asking once for the reply as the answer", meta: { answerLength: deliveredAnswer.length, contentLength: (msg.content as string).length } })
          }
          const { error: answerGateError, replacement } = skipsHeldCalls === null ? answerGateVerdict(deliveredAnswer, intent) : { error: null, replacement: null }
          // A gap with no report ends at a polite no and fails the same way next time (#1660), so a blocked settle with
          // report_failure on offer and unused is asked once, and only while there are iterations left to file it: a reply beats none.
          // A settle straight after a tool search that led to nothing is the same gap, even when it calls the polite no complete.
          const blockedWithoutReport = contentMismatch || skipsHeldCalls ? null : unfiledReportNudge(deliveredAnswer, intent, scopedOrdinaryActiveTools)
          const retryError = skipsHeldCalls
            ?? contentMismatch
            ?? blockedWithoutReport
            ?? answerGateError
            ?? privateReturnAckLeakError(deliveredAnswer, privateReturnHeldTokens)
            ?? privateReturnNudge(deliveredAnswer, withoutPonder)
            ?? getSettleRetryError(
              mustResolveBeforeHandoffActive,
              intent,
              sawSteeringFollowUp,
              options?.delegationDecision,
              sawSendMessageSelf,
              sawPonder,
              sawQuerySession,
              options?.currentObligation ?? null,
              options?.activeWorkFrame?.inner?.job,
              sawExternalStateQuery,
              // This step's tools: ponder is closed on the last step, so nobody could act on being told to use it there.
              activeToolNames.has("ponder"),
            )
          const validDirectReply = mustResolveBeforeHandoffActive && intent === "direct_reply" && sawSteeringFollowUp;

          // A check-back is filed only once every gate has passed, through await_condition itself, so it is bound and
          // permitted exactly as that tool would be. If it can't be filed, nothing is sent and the model is told why.
          let checkBackError: string | null = null
          let checkBackFiled: { name: string; at: string } | null = null
          if (retryError === null && (settleArgs.check_back_at !== undefined || settleArgs.condition !== undefined)) {
            // The schema gate has already made both strings when present.
            const at = (settleArgs.check_back_at ?? "").trim()
            const condition = (settleArgs.condition ?? "").trim()
            if (!at || !condition) {
              checkBackError = FLOW_TOOL_REFUSALS.settleCheckBackIncomplete
            } else {
              const awaitArgs = { name: `check-back-${Date.now().toString(36)}`, condition, cadence: SETTLE_CHECK_BACK_CADENCE, wake_at: at }
              let filedText: string
              try {
                if (options?.execTool && !relationship) {
                  filedText = await options.execTool("await_condition", awaitArgs, trustedToolContext)
                } else {
                  // A failed execution's text is its error, which reads below as the reason.
                  filedText = (await executeTool("await_condition", awaitArgs, augmentedToolContext, options?.execTool)).text
                }
              } catch (error) {
                filedText = JSON.stringify({ error: error instanceof Error ? error.message : String(error) })
              }
              let parsed: { filed?: unknown; error?: unknown } = {}
              try { parsed = JSON.parse(filedText) as typeof parsed } catch { parsed = { error: filedText } }
              if (parsed.filed === awaitArgs.name) {
                checkBackFiled = { name: awaitArgs.name, at }
              } else {
                checkBackError = FLOW_TOOL_REFUSALS.settleCheckBackNotFiled(typeof parsed.error === "string" ? parsed.error : "await_condition gave no receipt")
              }
            }
            emitNervesEvent({
              level: checkBackError ? "warn" : "info",
              component: "engine",
              event: "engine.settle_check_back",
              message: "settle asked to leave a check-back",
              meta: { filed: checkBackFiled !== null },
            })
          }

          if (retryError === null && checkBackError === null) {
            const finalAnswer = replacement ?? deliveredAnswer
            const rewritten = replacement !== null
            try {
              if (rewritten && result.settleStreamed) callbacks.onClearText?.()
              if (rewritten || !result.settleStreamed) {
                const acceptedOutputCallbacks = streamCallbackBuffer?.callbacks ?? callbacks
                acceptedOutputCallbacks.onTextChunk(finalAnswer)
              }
              await streamCallbackBuffer?.flush()
            } catch (error) {
              callbacks.onToolEnd("settle", summarizeArgs("settle", settleArgs, toolSelection), false)
              streamCallbackBuffer?.discard()
              finishTerminalProviderError(
                new SettleFinalizationCallbackError(error),
                "unknown",
              )
              continue
            }
            callbacks.onToolEnd("settle", summarizeArgs("settle", settleArgs, toolSelection), true);
            heldAnswerWentBack = false
            completion = {
              answer: finalAnswer,
              intent: validDirectReply ? "direct_reply" : intent === "blocked" ? "blocked" : "complete",
            };
            // Retractable owners already hold the validated answer. Final-only
            // owners receive it here, after every semantic continuation gate.
            pushGenerated(rewritten ? withSettleAnswer(msg, settleArgs, finalAnswer) : msg);
            if (validDirectReply && (stepReportIteration !== null || budgetExhausted())) {
              const delivered = "(delivered)";
              pushGenerated({ role: "tool", tool_call_id: result.toolCalls[0].id, content: delivered });
              providerRuntime.appendToolOutput(result.toolCalls[0].id, delivered);
              // The person has this answer, but it doesn't say where their job stands, so the turn still owes its report.
              if (stepReportIteration === null) startLastReport()
              else lastReportAfterRefusal(msg)
              nextAttemptControls = [{ role: "user", content: lastReportOnly(stepReportTool, messageToolNames.filter(goesThroughInWrapUp)) }]
            } else if (validDirectReply) {
              pushGenerated({ role: "tool", tool_call_id: result.toolCalls[0].id, content: DIRECT_REPLY_DELIVERED });
              providerRuntime.appendToolOutput(result.toolCalls[0].id, DIRECT_REPLY_DELIVERED);
            } else {
              // A2A only writes its HTTP reply after this turn returns. Settling isn't a delivery receipt.
              const status = channel === "a2a" ? "reply prepared; delivery unconfirmed" : "delivered"
              const ack = checkBackFiled ? `(${status}; check-back ${checkBackFiled.name} filed for ${checkBackFiled.at})` : `(${status})`;
              pushGenerated({ role: "tool", tool_call_id: result.toolCalls[0].id, content: ack });
              providerRuntime.appendToolOutput(result.toolCalls[0].id, ack);
              outcome = intent === "blocked" ? "blocked" : "settled";
              done = true;
            }
          } else {
            // The payload is structurally final, but a semantic continuation
            // gate rejected it. Return that exact gate reason to the model.
            streamCallbackBuffer?.discard();
            callbacks.onToolEnd("settle", summarizeArgs("settle", settleArgs, toolSelection), false);
            callbacks.onClearText?.();
            rejectToolBatch(msg, [(retryError ?? checkBackError)!]);
          }
          continue;
        }

        // Check for observe sole call: intercept before tool execution
        const isSoleObserve = result.toolCalls.length === 1 && result.toolCalls[0].name === "observe";
        if (isSoleObserve) {
          streamCallbackBuffer?.discard();
          const observeArgs = validatedCallArguments.get(result.toolCalls[0])!
          let reason: string | undefined;
          if (typeof observeArgs?.reason === "string") reason = observeArgs.reason;
          callbacks.onToolStart("observe", observeArgs);
          const observeHeldNudge = silentEndNudge()
          if (observeHeldNudge) {
            callbacks.onToolEnd("observe", summarizeArgs("observe", observeArgs, toolSelection), false);
            rejectToolBatch(msg, [observeHeldNudge]);
            continue;
          }
          if (heldAnswerOwed()) {
            callbacks.onToolEnd("observe", summarizeArgs("observe", observeArgs, toolSelection), false);
            endWithoutHeldAnswer();
            continue;
          }
          emitNervesEvent({
            component: "engine",
            event: "engine.observe",
            message: "agent observed without responding",
            meta: { ...(reason ? { reason } : {}) },
          });
          callbacks.onToolEnd("observe", summarizeArgs("observe", observeArgs, toolSelection), true);
          pushGenerated(msg);
          const silenced = "(silenced)";
          pushGenerated({ role: "tool", tool_call_id: result.toolCalls[0].id, content: silenced });
          providerRuntime.appendToolOutput(result.toolCalls[0].id, silenced);
          outcome = "observed";
          done = true;
          continue;
        }

        // Check for rest sole call: intercept before tool execution
        const isSoleRest = result.toolCalls.length === 1 && result.toolCalls[0].name === "rest";
        if (isSoleRest) {
          streamCallbackBuffer?.discard();
          const restArgs = validatedCallArguments.get(result.toolCalls[0])!
          callbacks.onToolStart("rest", restArgs);

          // Attention queue gate: reject rest if items remain
          // A budget wrap-up rest is final: held work and fresh messages wait for the next turn.
          const wrappingUp = stepReportIteration !== null;
          const attentionQueue = augmentedToolContext?.delegatedOrigins;
          if (!wrappingUp && attentionQueue && attentionQueue.length > 0) {
            callbacks.onToolEnd("rest", summarizeArgs("rest", restArgs, toolSelection), false);
            const gateMessage = FLOW_TOOL_REFUSALS.restHeldWork;
            rejectToolBatch(msg, [gateMessage]);
            continue;
          }

          if (!wrappingUp && hasFreshPendingWork(options) && !freshWorkGateFired) {
            freshWorkGateFired = true;
            callbacks.onToolEnd("rest", summarizeArgs("rest", restArgs, toolSelection), false);
            const gateMessage = FLOW_TOOL_REFUSALS.restFreshWork;
            rejectToolBatch(msg, [gateMessage]);
            emitNervesEvent({
              level: "info",
              component: "engine",
              event: "engine.fresh_work_gate_fired",
              message: "rest deferred once because pending work arrived this turn; agent has been notified",
              meta: { pendingCount: options!.pendingMessages!.length },
            });
            continue;
          }

          const unsentSurface = !wrappingUp && !surfaceNotSentGateFired ? unsentSurfaceResult(turnToolRecords) : null;
          if (unsentSurface) {
            surfaceNotSentGateFired = true;
            callbacks.onToolEnd("rest", summarizeArgs("rest", restArgs, toolSelection), false);
            rejectToolBatch(msg, [FLOW_TOOL_REFUSALS.restSurfaceNotSent(unsentSurface)]);
            emitNervesEvent({
              level: "info",
              component: "engine",
              event: "engine.surface_not_sent_gate_fired",
              message: "rest deferred once because a surface this turn was not sent; agent has been notified",
              meta: {},
            });
            continue;
          }

          const actLines = !wrappingUp && !actGateFired ? unansweredActLines(turnToolRecords) : null;
          if (actLines) {
            actGateFired = true;
            callbacks.onToolEnd("rest", summarizeArgs("rest", restArgs, toolSelection), false);
            rejectToolBatch(msg, [FLOW_TOOL_REFUSALS.restActUnanswered(actLines)]);
            emitNervesEvent({
              level: "info",
              component: "engine",
              event: "engine.act_gate_fired",
              message: "rest deferred once because a tool printed ACT: lines and nobody was told; agent has been notified",
              meta: { lines: actLines.split("\n").length },
            });
            continue;
          }

          callbacks.onToolEnd("rest", summarizeArgs("rest", restArgs, toolSelection), true);
          pushGenerated(msg);
          const ack = "(resting)";
          pushGenerated({ role: "tool", tool_call_id: result.toolCalls[0].id, content: ack });
          providerRuntime.appendToolOutput(result.toolCalls[0].id, ack);

          emitNervesEvent({
            component: "engine",
            event: "engine.rested",
            message: "resting until next heartbeat",
            meta: { ...(typeof restArgs?.status === "string" ? { status: restArgs.status } : {}) },
          });

          outcome = "rested";
          done = true;
          continue;
        }

        // Built at the first batch that offers speak: a step narrowed to other tools (a forced retry) waits for a later one.
        if (!keepInTouchBuilt && activeToolNames.has("speak")) {
          keepInTouchBuilt = true
          const turnContext = augmentedToolContext
          keepInTouch = createKeepInTouch({
            channel,
            speakOffered: true,
            answersAPerson: !isPrivateRuntimeChannel && !turnContext.noSend && !habitSession && !turnContext.autonomousTurnKind
              && !options?.isReactionSignal && !turnContext.context?.isGroupChat,
            startedAt: turnStartedAt,
          })
        }
        for (const entry of validCalls) {
          if (refusals.has(entry.call)) continue
          const args = validatedCallArguments.get(entry.call)!
          const rejection = options?.requiredToolCalls?.validateToolCallBeforeDispatch?.(entry.call.name, args)
          if (!rejection) continue
          const rejectionKey = `${entry.call.name}\0${rejection}`
          const priorRejections = requiredDispatchRejectionCounts.get(rejectionKey) ?? 0
          if (priorRejections >= 2 && result.toolCalls.length === 1) {
            emitNervesEvent({
              level: "warn", component: "engine", event: "engine.required_tool_dispatch_advisory",
              message: "required tool dependency rejected twice this turn; letting the call through",
              meta: { toolName: entry.call.name },
            })
            continue
          }
          if (result.toolCalls.length === 1) requiredDispatchRejectionCounts.set(rejectionKey, priorRejections + 1)
          // The allowance above counts only a call sent alone, so a refusal in a batch says how to get there.
          const text = result.toolCalls.length === 1 ? rejection : `${rejection} Send this call on its own when you retry it.`
          refusals.set(entry.call, { reason: "dependency_rejected", text })
        }
        let anotherChange = false
        for (const entry of validCalls) {
          if (refusals.has(entry.call)) continue
          const args = validatedCallArguments.get(entry.call)!
          const fingerprint = effectFingerprint(entry.call.name, entry.call.arguments, toolSelection)
          // Past the step budget the failed effect's tool may be closed, so a message no longer waits for it.
          if (messageStepsLeft === Infinity && forcingHistoricalEffect && !refusedAnotherChange && fingerprint && !unresolvedHistoricalEffects.some((effect) => effect.fingerprint === fingerprint)) {
            anotherChange = true
            refusals.set(entry.call, { reason: "inadmissible", text: becauseOfEarlierFailure(unresolvedHistoricalEffects) })
          } else if (entry.call.name === "send_message" && args.friendId === "self" && !isPrivateRuntimeChannel && looksLikePrivateReturnRequest(latestUserMessageText(messages))) {
            refusals.set(entry.call, { reason: "inadmissible", text: messageStepsLeft === Infinity && !activeToolNames.has("ponder") ? nothingQueued : !candidateToolNames.has("ponder") ? nothingQueuedThisStep(false) : "private-return requests must use ponder, not send_message(friendId=self). " + (messageStepsLeft === Infinity
              ? "Create a typed ponder packet with the marker/source request preserved, then only acknowledge that the private pass is queued."
              : sawPonder
                ? "ponder is closed for the rest of this turn, but what you already gave it in this turn stays queued, so you can say that."
                : PONDER_CLOSED) })
          } else if (entry.call.name !== "speak" && entry.call.name !== "ponder") {
            const loop = detectToolLoop(toolLoopState, entry.call.name, args)
            if (loop.stuck) {
              refusals.set(entry.call, { reason: "inadmissible", text: `loop guard: ${loop.message}` })
            }
          }
        }
        if (anotherChange) refusedAnotherChange = true
        if (stopRefusedBatch()) continue
        const runsBesideRefusal = (call: ToolCallBoundaryCall): boolean =>
          !refusals.has(call) && independentRead(call.name, validatedCallArguments.get(call)!, toolSelection)
        // Judge the calls that will run. Beside a refusal that is only the independent reads: a speak sent with them is held too.
        const runnableCalls = refusals.size ? validCalls.map((entry) => entry.call).filter(runsBesideRefusal) : result.toolCalls
        // A held message needs two more steps, one to speak and one to send it again. With fewer it would be lost, so it goes
        // through; the report follows at once.
        const keepInTouchHold = messageStepsLeft < 2 ? null : keepInTouch?.hold(runnableCalls.map((call) => call.name)) ?? null
        if (keepInTouchHold) {
          // The person has waited long enough: nothing runs until the agent tells them something in its own words.
          streamCallbackBuffer?.discard()
          const reason = keepInTouchHold.kind === "ack"
            ? FLOW_TOOL_REFUSALS.speakFirstAck(Math.round(keepInTouchHold.quietMs / 1000))
            : FLOW_TOOL_REFUSALS.speakFirstUpdate(Math.round(keepInTouchHold.quietMs / 60_000))
          callsWereHeld = true
          dropDraftFromBeforeHold()
          // Kept, so the agent can still see after it speaks that these calls were held and never ran.
          keepRefusedToolBatch(msg, refusalTexts(refusals.size ? reason.replace("make these calls again", "resend only the calls that weren't refused") : neverRan(reason)))
          continue
        }
        const approvalCalls = await Promise.all(validCalls.map(async (entry) => {
          // A protected call still cannot share a step. Never look up a standing grant for a refused batch.
          const classification = refusals.size
            ? { policy: approvalPolicyForToolName(entry.call.name, entry.validated.arguments, toolSelection) }
            : await classifyApprovalForInvocation(entry.call.name, entry.validated.arguments, augmentedToolContext)
          return {
            ...entry,
            ...classification,
          }
        }))
        const protectedCall = approvalCalls.find((entry) => entry.policy.kind === "required")
        if (protectedCall && result.toolCalls.length !== 1) {
          streamCallbackBuffer?.discard()
          rejectRefused(msg, refusalTexts("rejected: approval-eligible tool must be the sole call; no call in this batch was executed."))
          emitNervesEvent({
            level: "warn",
            component: "engine",
            event: "engine.approval_mixed_batch_rejected",
            message: "protected tool batch rejected before every handler",
            meta: { toolCallCount: result.toolCalls.length, protectedToolName: protectedCall.call.name },
          })
          continue
        }
        // With a message waiting, nobody is asked to approve: the loop below holds the call and the agent reads first.
        if (protectedCall && protectedCall.policy.kind === "required" && !options?.isFollowUpWaiting?.()) {
          if (!options?.approvalCoordinator) {
            streamCallbackBuffer?.discard()
            const rejection = APPROVAL_UNAVAILABLE_REJECTION
            rejectToolBatch(msg, [rejection])
            emitNervesEvent({
              level: "warn",
              component: "engine",
              event: "engine.approval_coordinator_unavailable",
              message: "protected tool failed closed before handler execution",
              meta: { toolName: protectedCall.call.name, toolCallId: protectedCall.call.id },
            })
            continue
          }
          streamCallbackBuffer?.discard()
          const toolDigest = digestApprovalToolDefinition(
            resolveToolDefinition(protectedCall.call.name, toolSelection)!,
            protectedCall.validated.schemaDigest,
            protectedCall.policy.policyId,
          )
          const policyDigest = digestJson({
            policyId: protectedCall.policy.policyId,
            actionClass: protectedCall.policy.actionClass,
            classification: "required",
          })
          const committed = await options.approvalCoordinator.propose({
            toolCall: structuredClone(msg.tool_calls![0]!),
            arguments: structuredClone(protectedCall.validated.arguments),
            preCallMessages,
            frozenAssistantMessage: structuredClone(msg),
            schemaDigest: protectedCall.validated.schemaDigest,
            toolDigest,
            policyDigest,
            policyId: protectedCall.policy.policyId,
            actionClass: protectedCall.policy.actionClass,
            liveToolContext: augmentedToolContext,
            // Counted as preCallMessages is, without the system prompt.
            // The approved call runs after anything the agent has said, so an answer that went back is owed again.
            ...(heldAnswerWentBack || heldCallsOwed().length > 0
              ? { heldCalls: { messages: messages.slice(heldCallsFrom).filter((message) => message.role !== "system").length, answerOwed: heldAnswerWentBack } }
              : {}),
          })
          pushGenerated(msg)
          suspension = {
            approvalId: committed.approvalId,
            toolCallId: protectedCall.call.id,
            checkpointDigest: committed.checkpointDigest,
            suspendedSessionRevision: committed.suspendedSessionRevision,
          }
          outcome = "suspended"
          done = true
          emitNervesEvent({
            component: "engine",
            event: "engine.approval_turn_suspended",
            message: "agent turn suspended before protected tool execution",
            meta: { approvalId: committed.approvalId, toolCallId: protectedCall.call.id },
          })
          continue
        }

        const holdUnlessIndependent = (call: ToolCallBoundaryCall) => {
          if (!refusals.has(call) && !runsBesideRefusal(call)) refusals.set(call, UNPROVEN_DEPENDENCY)
        }
        if (refusals.size) {
          for (const { call } of validCalls) holdUnlessIndependent(call)
          if (stopRefusedBatch()) continue
          streamCallbackBuffer?.discard()
          msg.content = null
        } else {
          await streamCallbackBuffer?.flush()
        }
        boundaries.endStep()
        pushGenerated(msg);
        const batchToolImages: ToolCallImages[] = [];
        let refusedAtDispatch = false
        const isLastCall = (tc: object): boolean => tc === result.toolCalls[result.toolCalls.length - 1]
        for (const tc of result.toolCalls) {
          // executeTool rechecks the binding and current authority immediately before invocation.
          if (refusedAtDispatch) holdUnlessIndependent(tc)
          // A stopped turn starts nothing more, but a refused call still gets its answer: session repair would call it lost work to retry.
          if (signal?.aborted && !refusals.has(tc)) continue
          const refusal = reportRefusal(tc)
          if (refusal !== undefined) {
            const content = withBudgetNote(refusal, isLastCall(tc), candidateToolNames)
            pushGenerated({ role: "tool", tool_call_id: tc.id, content })
            providerRuntime.appendToolOutput(tc.id, content)
            callbacks.onToolResult?.(messages)
            continue
          }
          if (options?.isFollowUpWaiting?.()) {
            pushGenerated({ role: "tool", tool_call_id: tc.id, content: FLOW_TOOL_REFUSALS.newerMessageFirst })
            if (heldCallsOwed().some((entry) => entry.overtaken)) {
              callsWereHeld = true
              dropDraftFromBeforeHold()
            }
            providerRuntime.appendToolOutput(tc.id, FLOW_TOOL_REFUSALS.newerMessageFirst)
            emitNervesEvent({ component: "engine", event: "engine.tool_call_held_for_message", message: "a tool call was not run because a newer message arrived first", meta: { name: tc.name } })
            continue
          }
          const args = validatedCallArguments.get(tc)!
          const currentEffectFingerprint = effectFingerprint(tc.name, tc.arguments, toolSelection)
          if (tc.name === "send_message" && args.friendId === "self") {
            sawSendMessageSelf = true;
          }
          if (tc.name === FIND_TOOLS_NAME) {
            // The pre-batch schema gate guarantees a string query.
            const query = args.query as string
            callbacks.onToolStart(FIND_TOOLS_NAME, { query })
            const matchedNames = searchCatalog(toolCatalog, deferralPool, query)
            const matched = deferralPool.filter((tool) => matchedNames.includes(tool.function.name))
              .sort((a, b) => matchedNames.indexOf(a.function.name) - matchedNames.indexOf(b.function.name))
            const newDoors = matchedNames.some((name) => !loadedDeferredTools.includes(name))
            for (const name of matchedNames) if (!loadedDeferredTools.includes(name)) loadedDeferredTools.push(name)
            turnTally.findTools(matched.map((tool) => tool.function.name))
            // A job a bundle does with a command its skill documents has no door to find; the skill's section answers.
            const skills = findToolsSkillNote(query, activeToolNames)
            searchLeftUnused = skills.hits === 0
            const reply = formatFindToolsReply(matched, skills.note)
            // A search that finds the same doors again got nowhere.
            const newAnswer = recordToolOutcome(toolLoopState, FIND_TOOLS_NAME, args, reply, matched.length > 0 || skills.hits > 0, false)
            if (newDoors || (matched.length === 0 && newAnswer)) lastProgressIteration = providerIterations
            const found = withBudgetNote(reply, isLastCall(tc), candidateToolNames)
            pushGenerated({ role: "tool", tool_call_id: tc.id, content: found })
            providerRuntime.appendToolOutput(tc.id, found)
            // onToolEnd's success means a door was loaded; a skill-only reply loaded none, but is still progress.
            callbacks.onToolEnd(FIND_TOOLS_NAME, query, matched.length > 0)
            recordFindTools({ query, matched: matched.length, deferred: deferralPool.length, skills: skills.hits })
            continue
          }
          if (tc.name === "speak") {
            // The canonical pre-batch schema gate guarantees a required string.
            const speakArgs = JSON.parse(tc.arguments) as { message: string };
            const speakMessage = speakArgs.message;
            const argSummary = summarizeArgs("speak", { message: speakMessage }, toolSelection);
            callbacks.onToolStart("speak", { message: speakMessage });
            if (speakMessage.trim().length === 0) {
              const err = withBudgetNote(FLOW_TOOL_REFUSALS.speakEmpty, isLastCall(tc), candidateToolNames);
              callbacks.onToolEnd("speak", argSummary, false);
              pushGenerated({ role: "tool", tool_call_id: tc.id, content: err });
              providerRuntime.appendToolOutput(tc.id, err);
              emitNervesEvent({
                level: "warn",
                component: "engine",
                event: "engine.speak_invalid",
                message: "speak rejected: missing or empty message",
                meta: {},
              });
              continue;
            }
            await callbacks.onToolDispatch?.("speak");
            callbacks.onTextChunk(speakMessage);
            let speakDeliveryError: Error | null = null;
            try {
              await callbacks.flushNow?.();
            } catch (err) {
              speakDeliveryError = err instanceof Error ? err : new Error(String(err));
            }
            if (speakDeliveryError) {
              keepInTouch?.undeliverable();
              callbacks.onToolEnd("speak", argSummary, false);
              const failMsg = withBudgetNote(FLOW_TOOL_REFUSALS.speakNotDelivered(speakDeliveryError.message), isLastCall(tc), candidateToolNames);
              pushGenerated({ role: "tool", tool_call_id: tc.id, content: failMsg });
              providerRuntime.appendToolOutput(tc.id, failMsg);
              emitNervesEvent({
                level: "error",
                component: "engine",
                event: "engine.speak_delivery_failed",
                message: "speak delivery failed",
                meta: { error: speakDeliveryError.message, messageLength: speakMessage.length },
              });
              continue;
            }
            keepInTouch?.spoke();
            spokeAfterWork = true
            callbacks.onToolEnd("speak", argSummary, true);
            const ack = withBudgetNote("(spoken)", isLastCall(tc), candidateToolNames);
            pushGenerated({ role: "tool", tool_call_id: tc.id, content: ack });
            providerRuntime.appendToolOutput(tc.id, ack);
            emitNervesEvent({
              component: "engine",
              event: "engine.speak",
              message: "agent spoke mid-turn",
              meta: { messageLength: speakMessage.length },
            });
            continue;
          }
          if (tc.name === "ponder") {
            const parsedArgs = normalizeLegacyPonderArgs(parsePonderPayload(tc.arguments));
            const argSummary = summarizeArgs(tc.name, parsedArgs as Record<string, string>, toolSelection);
            callbacks.onToolStart(tc.name, parsedArgs as Record<string, string>);
            await callbacks.onToolDispatch?.(tc.name);
            let toolResult: string;
            let success = false;

            try {
              const action = parsedArgs.action ?? "create";
              const currentSession = augmentedToolContext?.currentSession;
              const currentOrigin = currentSession
                ? { friendId: currentSession.friendId, channel: currentSession.channel, key: currentSession.key }
                : undefined;
              const isInnerChannel = currentOrigin?.friendId === "self" && currentOrigin?.channel === "inner";
              const shouldCreateReturnObligation = !!currentOrigin && !isInnerChannel;
              const attentionQueue = augmentedToolContext?.delegatedOrigins ?? [];
              const successCriteria = parseSuccessCriteria(parsedArgs.success_criteria);
              const payload = parsePacketPayload(parsedArgs.payload_json);

              let packet: PonderPacket;
              let returnObligationId: string | null = null;
              let resultAction: "created" | "revised" = "created";
              let privateReturnSourceRequest = "";

              if (action === "create") {
                if (isInnerChannel && attentionQueue.length > 0) {
                  throw new Error(FLOW_TOOL_REFUSALS.ponderHeldWork)
                }
                const kind = parsedArgs.kind;
                const objective = typeof parsedArgs.objective === "string" ? parsedArgs.objective.trim() : "";
                const summary = typeof parsedArgs.summary === "string" ? parsedArgs.summary.trim() : "";
                const sourceRequest = currentOrigin && !isInnerChannel
                  ? latestPrivateReturnRequest() ?? latestUserMessageText(messages)
                  : "";
                privateReturnSourceRequest = sourceRequest;

                if (!kind || !objective || !successCriteria || !payload) {
                  throw new Error(FLOW_TOOL_REFUSALS.ponderCreateIncomplete)
                }
                const packetPayload = sourceRequest
                  ? { ...payload, sourceRequest }
                  : payload
                const createLinkedReturnObligation = (id: string, packetId: string): void => {
                  createReturnObligation(getAgentName(), {
                    id,
                    origin: currentOrigin as NonNullable<typeof currentOrigin>,
                    status: "queued",
                    delegatedContent: buildPonderDelegatedContent({ summary, objective, sourceRequest }),
                    packetId,
                    createdAt: Date.now(),
                  });
                }

                const agentRoot = getAgentRoot();
                let relatedObligationId: string | undefined;
                if (currentOrigin && !isInnerChannel) {
                  try {
                    const obligation = createObligation(agentRoot, {
                      origin: currentOrigin,
                      content: objective,
                    });
                    relatedObligationId = obligation.id;
                  } catch {
                    relatedObligationId = undefined;
                  }
                }

                const frictionSignature = kind === "harness_friction" && typeof packetPayload.frictionSignature === "string"
                  ? packetPayload.frictionSignature
                  : null;
                const existing = frictionSignature && currentOrigin
                  ? findHarnessFrictionPacket(agentRoot, currentOrigin, frictionSignature)
                  : null;

                if (existing) {
                  resultAction = "revised";
                  const existingActiveReturnId = shouldCreateReturnObligation
                    ? activeReturnObligationId(getAgentName(), existing.relatedReturnObligationId)
                    : null;
                  returnObligationId = existingActiveReturnId
                    ?? (shouldCreateReturnObligation ? generateObligationId(Date.now()) : null);
                  packet = existing.status === "drafting"
                    ? revisePonderPacket(agentRoot, existing.id, {
                        kind,
                        objective,
                        summary,
                        successCriteria,
                        payload: packetPayload,
                      })
                    : existing;
                  if (returnObligationId && returnObligationId !== existing.relatedReturnObligationId) {
                    packet = advancePonderPacket(agentRoot, packet.id, { relatedReturnObligationId: returnObligationId })
                    createLinkedReturnObligation(returnObligationId, packet.id)
                  }
                } else {
                  returnObligationId = shouldCreateReturnObligation ? generateObligationId(Date.now()) : null;
                  packet = createPonderPacket(agentRoot, {
                    kind,
                    objective,
                    summary,
                    successCriteria,
                    ...(currentOrigin ? { origin: currentOrigin } : {}),
                    ...(relatedObligationId ? { relatedObligationId } : {}),
                    ...(returnObligationId ? { relatedReturnObligationId: returnObligationId } : {}),
                    ...(parsedArgs.follows_packet_id ? { followsPacketId: parsedArgs.follows_packet_id } : {}),
                    payload: packetPayload,
                  });

                  if (returnObligationId) {
                    createLinkedReturnObligation(returnObligationId, packet.id)
                  }
                }
              } else {
                const packetId = typeof parsedArgs.packet_id === "string" ? parsedArgs.packet_id.trim() : "";
                const kind = parsedArgs.kind;
                const objective = typeof parsedArgs.objective === "string" ? parsedArgs.objective.trim() : "";
                const summary = typeof parsedArgs.summary === "string" ? parsedArgs.summary.trim() : "";
                if (!packetId || !kind || !objective || !successCriteria || !payload) {
                  throw new Error(FLOW_TOOL_REFUSALS.ponderReviseIncomplete)
                }
                packet = revisePonderPacket(getAgentRoot(), packetId, {
                  kind,
                  objective,
                  summary,
                  successCriteria,
                  payload,
                });
                returnObligationId = packet.relatedReturnObligationId
                  && !(packet.origin?.friendId === "self" && packet.origin.channel === "inner")
                  ? packet.relatedReturnObligationId
                  : null;
                resultAction = "revised";
              }

              if (returnObligationId) {
                for (const token of extractPrivateReturnHeldTokens(privateReturnSourceRequest)) {
                  privateReturnHeldTokens.add(token)
                }
                const agentName = getAgentName()
                await requestPrivateWake(
                  agentName,
                  augmentedToolContext?.daemonSocketPath,
                  buildPonderReturnPrivateWakeOptions({ agentName, packet, returnObligationId }),
                ).catch(() => undefined)
              }
              sawPonder = true;
              toolResult = buildPonderResult(packet, resultAction, returnObligationId);
              success = true;
              // A saved packet is the different change the person may have meant.
              if (refusedAnotherChange) unresolvedHistoricalEffects = [];

              emitNervesEvent({
                component: "engine",
                event: "engine.ponder_packet",
                message: "ponder packet touched",
                meta: {
                  action: resultAction,
                  packetId: packet.id,
                  kind: packet.kind,
                  status: packet.status,
                },
              });
            } catch (error) {
              toolResult = error instanceof Error ? error.message : String(error);
            }

            callbacks.onToolEnd(tc.name, argSummary, success);
            const shieldedToolResult = withBudgetNote(shieldDelegatedBanner(toolResult), isLastCall(tc), candidateToolNames);
            pushGenerated({ role: "tool", tool_call_id: tc.id, content: shieldedToolResult });
            providerRuntime.appendToolOutput(tc.id, shieldedToolResult);
            continue;
          }
          /* v8 ignore next -- flag tested via truth-check integration tests @preserve */
          if (tc.name === "query_session") sawQuerySession = true;
          /* v8 ignore next -- flag tested via truth-check integration tests @preserve */
          if (tc.name === "bridge_manage") sawBridgeManage = true;
          /* v8 ignore next -- flag tested via truth-check integration tests @preserve */
          if (isExternalStateQuery(tc.name, args)) sawExternalStateQuery = true;
          callbacks.onToolStart(tc.name, args);
          let toolResult: string;
          let success: boolean;
          // Only an explicit pre-handler refusal proves nothing ran. An exception leaves dispatch unknown.
          let invoked: boolean | undefined;
          const toolImages: ToolResultImage[] = [];
          const resultNotes = collectResultNotes();
          const withToolImageSink = (context: ToolContext | undefined): ToolContext | undefined => context
            ? { ...context, attachToolImages: (images: ToolResultImage[]) => { toolImages.push(...images) }, attachResultNote: resultNotes.attach }
            : context;
          try {
            const routineActionSelection = approvalCalls.find((entry) => entry.call.id === tc.id)?.routineActionSelection
            const executionToolContext = routineActionSelection && augmentedToolContext ? { ...augmentedToolContext, routineActionSelection } : augmentedToolContext
            if (options?.execTool && !relationship) {
              invoked = true
              await callbacks.onToolDispatch?.(tc.name)
              toolResult = await options.execTool(tc.name, args, withToolImageSink(trustedToolContext))
              success = true
            } else {
              const execution = await executeTool(tc.name, args, withToolImageSink(withDispatchNotice(executionToolContext, tc.name)), options?.execTool)
              invoked = execution.kind !== "rejected_before_handler"
              if (!invoked) refusedAtDispatch = true
              success = execution.kind === "handler_succeeded"
              toolResult = "error" in execution ? `error: ${execution.error}` : execution.text
            }
          } catch (e) {
            toolResult = `error: ${e}`;
            success = false;
          }
          if (success && tc.name === "load_skill") {
            // A skill names the doors its steps use; they load with it so the agent needn't find them one by one.
            const declared = declaredTools(toolResult)
            const skillDoors = deferralPool.filter((tool) => declared.includes(tool.function.name))
            for (const tool of skillDoors) if (!loadedDeferredTools.includes(tool.function.name)) loadedDeferredTools.push(tool.function.name)
            if (skillDoors.length > 0) toolResult = `${toolResult}\n\n${formatLoadedDoors(skillDoors)}`
          }
          if (success && toolImages.length > 0) {
            const visible = canModelSeeToolImages(providerRuntime.model)
            toolResult = `${toolResult}${toolResult ? "\n\n" : ""}${toolImagesNote(toolImages.length, providerRuntime.model, visible)}`
            if (visible) batchToolImages.push({ toolName: tc.name, callId: tc.id, images: toolImages })
          }
          if (invoked && requiredToolCallNames.includes(tc.name) && !options?.requiredToolCalls?.requireSuccessfulResults) dispatchedRequiredToolCalls.add(tc.name);
          if (invoked) toolServers.takeFirstCall(ordinaryDefinitionsByName.get(tc.name)?.mcpServer)
          turnToolRecords.push({ name: tc.name, args, result: toolResult });
          if (isHeldWork(tc.name)) {
            spokeAfterWork = false
            dropDraftFromBeforeHold()
          }
          searchLeftUnused = false;
          for (const saved of surfacesReachedLater(turnToolRecords)) {
            try { withdrawDeferredReturn(getAgentName(), saved.friendId, saved.content) } catch { /* a stale saved copy only repeats the news */ }
          }
          const dispatchedDefinition = resolveToolDefinition(tc.name, toolSelection)
          const resolvedRiskProfile = dispatchedDefinition?.riskProfile
          const toolRiskProfile = typeof resolvedRiskProfile === "function" ? resolvedRiskProfile(args) : resolvedRiskProfile
          // A low-risk profile can still change state; the card's effect says whether it does.
          const changesState = toolRiskProfile?.mutates !== "none" || (dispatchedDefinition?.ax !== undefined && dispatchedDefinition.ax.effect !== "read")
          const fittedResult = shieldDelegatedBanner(fitToolOutputForModel(tc.name, rewriteToolResultForModel(tc.name, toolResult, toolFrictionLedger)));
          // Only the profile counts here: a mail read's card says "write" because the read is logged, and it is still a lookup.
          // Every shell command and most MCP tools have a changing profile; one that says or shows it only looks is a lookup too.
          const bringsChange = toolRiskProfile?.mutates !== "none" && !dispatchedDefinition?.looksUp && !(tc.name === "shell" && shellCommandLooksUp(String(args.command)))
          if (recordToolOutcome(toolLoopState, tc.name, args, fittedResult, success, bringsChange, answerSaysItFailed(tc.name, toolResult), toolResult)) lastProgressIteration = providerIterations
          // A refused report comes back as text with an error code; only one that was filed or saved ends the tries.
          if (success && stepReportIteration !== null && tc.name === "report_failure" && !FAILURE_CODE.test(toolResult)) wrapUpReportTries = WRAP_UP_REPORT_TRIES
          const modelResult = withBudgetNote(resultNotes.after(invoked === false ? neverRan(fittedResult) : fittedResult), isLastCall(tc), candidateToolNames)
          pushGenerated({ role: "tool", tool_call_id: tc.id, content: modelResult });
          providerRuntime.appendToolOutput(tc.id, modelResult);
          if (!success) augmentedToolContext?.habitSession?.recordError?.(toolResult);
          const validatedRequiredResult = success && requiredToolCallNames.includes(tc.name) && options?.requiredToolCalls?.requireSuccessfulResults
            ? requiredToolResultSucceeded(tc.name, toolResult, args, options.requiredToolCalls.validateRequiredToolResult)
            : false
          if (validatedRequiredResult) {
            dispatchedRequiredToolCalls.add(tc.name)
            for (const requiredName of options?.requiredToolCalls?.requiredToolCallsAfterResult?.(tc.name, args, toolResult) ?? []) {
              if (!candidateToolNames.has(requiredName)) {
                emitNervesEvent({ level: "error", component: "engine", event: "engine.required_tool_unadvertised", message: "dependent required tool is not advertised for the active channel", meta: { toolName: requiredName, channel: String(channel) } })
                throw new Error(`dependent required tool is not advertised for this channel: ${requiredName}`)
              }
              if (!requiredToolCallNames.includes(requiredName)) requiredToolCallNames.push(requiredName)
            }
          }
          if (invoked && refusedAnotherChange && currentEffectFingerprint && !failedEarlier.has(currentEffectFingerprint)) unresolvedHistoricalEffects = []
          if (success && currentEffectFingerprint && !toolResultIndicatesFailure(toolResult)) {
            unresolvedHistoricalEffects = unresolvedHistoricalEffects.filter(
              (effect) => effect.fingerprint !== currentEffectFingerprint,
            )
          }
          options?.toolBoundaryObserver?.({
            name: tc.name,
            reason: "dispatched",
            globallyResolvable: typeof dispatchedDefinition?.handler === "function",
            invoked: invoked === true,
            sideEffect: success && changesState,
          })
          callbacks.onToolEnd(tc.name, buildToolResultSummary(tc.name, args, modelResult, success, toolSelection), success);
          callbacks.onToolResult?.(messages);
        }
        if ((batchToolImages.length > 0 || refusals.size) && !signal?.aborted) {
          if (batchToolImages.length > 0) pushGenerated(buildToolImagesMessage(batchToolImages));
          // Rebuild native input with images, sendable calls and no discarded draft.
          providerRuntime.resetTurnState(messages);
        }
      }
    } catch (e) {
      // Abort is not an error — just stop cleanly
      if (e instanceof ProviderAttemptAbortError || signal?.aborted) {
        if (generatedMessages.length === 0) stripLastToolCalls(messages);
        outcome = "aborted";
        break;
      }
      const errorForClassification = e instanceof Error ? e : /* v8 ignore next -- defensive @preserve */ new Error(String(e))
      let providerClassification: ProviderErrorClassification
      try {
        providerClassification = providerRuntime.classifyError(errorForClassification)
      } catch {
        /* v8 ignore next -- defensive: classifyError should not throw @preserve */
        providerClassification = "unknown"
      }
      finishTerminalProviderError(errorForClassification, providerClassification);
    }
    }
  } catch (error) {
    if (!(error instanceof ToolSelectionError)) throw error
    finishTerminalProviderError(error, "unknown")
  } finally {
    nextAttemptControls = []
    rejectedAttempt = []
    providerRuntime.resetTurnState(messages)
  }
  options?.captureGeneratedMessages?.(structuredClone(generatedMessages));
  if (servedAt !== undefined && !terminalError) {
    const chain = fallbackChain.length > 0 ? fallbackChain : [{ provider: providerRuntime.id, model: providerRuntime.model }];
    try {
      await noteProviderServed({
        agentName: owner?.agentName ?? getAgentName(),
        agentRoot: fallbackRoot(),
        lane: providerLaneForFacing(facing),
        chain,
        index: fallbackChain.length > 0 ? chainIndex : 0,
        now: servedAt,
      });
    /* v8 ignore next 3 -- defensive: attribution must never fail a turn that already answered @preserve */
    } catch {
      // The answer stands; attribution is best effort.
    }
  } else if (terminalErrorClassification && fallbackChain.length > 0 && fallsBackOn(terminalErrorClassification)) {
    await noteProviderChainFailed({ agentName: owner?.agentName ?? getAgentName(), agentRoot: fallbackRoot(), chain: fallbackChain });
  }
  emitNervesEvent({
    event: "engine.turn_end",
    trace_id: traceId,
    component: "engine",
    message: "runAgent turn completed",
    meta: { done, sawPonder, sawQuerySession, sawBridgeManage },
  });
  const askingAgainWontHelp = terminalErrorClassification !== undefined && waitsOnAPerson(terminalErrorClassification) && !providerMayRecoverSoon
  return {
    usage: lastUsage,
    outcome,
    completion,
    ...(suspension ? { suspension } : {}),
    ...(terminalError ? { error: terminalError, errorClassification: terminalErrorClassification } : {}),
    ...(askingAgainWontHelp ? { askingAgainWontHelp } : {}),
  };
}
