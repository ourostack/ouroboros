import OpenAI from "openai";
import { getMinimaxConfig, type MinimaxProviderConfig } from "../config";
import { emitNervesEvent } from "../../nerves/runtime";
import type { ProviderErrorClassification, ProviderRuntime, ProviderTurnRequest } from "../core";
import { classifyHttpError } from "./error-classification";

/**
 * Canonical MiniMax chat-completions base URL. Exported so the BlueBubbles
 * VLM fallback (which targets a sibling endpoint under the same host) can
 * derive its URL from one source of truth instead of hard-coding.
 */
export const MINIMAX_PROVIDER_BASE_URL = "https://api.minimaxi.chat/v1"

// MiniMax says a request failed with a code in `base_resp`, and its documentation shows that on an HTTP 200, so the code decides
// and not the status (https://platform.minimax.io/docs/api-reference/errorcode, read 2026-12-29).
const CODES: ReadonlyMap<number, ProviderErrorClassification> = new Map([
  ...[1008, 2053, 2056, 2067].map((code) => [code, "usage-limit"] as const),
  ...[1004, 2049].map((code) => [code, "auth-failure"] as const),
  ...[1002, 1039, 1041, 1045, 2045, 2046, 2047, 2062].map((code) => [code, "rate-limit"] as const),
  ...[1000, 1001, 1024, 1033, 2064, 2066].map((code) => [code, "server-error"] as const),
])
// The same failure can come as an `error` object, which has the words and perhaps no code.
const SPENT_BALANCE = /insufficient[ _](?:account[ _])?(?:balance|credit)/i

/** A failure MiniMax wrote into a reply. `status` and `headers` are the reply's own, and absent when it came as a success. */
class MinimaxRefusal extends Error {
  readonly status?: number
  readonly headers?: Headers
  constructor(message: string, readonly refusalCode?: number, failed?: Response) {
    super(message)
    this.status = failed?.status
    this.headers = failed?.headers
  }
}

/** Carries a refusal out of the client, which wraps whatever its fetch throws and reads "timeout" in the words as its own. */
class RefusedReply extends Error {
  constructor(readonly refusal: MinimaxRefusal) { super("MiniMax refused the request") }
}

function throwIfRefused(reply: unknown, response?: Response): void {
  const { base_resp: base, error } = (reply ?? {}) as { base_resp?: { status_code?: unknown; status_msg?: unknown } | null; error?: { message?: unknown } | string | null }
  const code = Number(base?.status_code ?? 0)
  if (code !== 0) throw new MinimaxRefusal(`${base!.status_msg || "MiniMax refused the request"} (${code})`, code, response?.ok ? undefined : response)
  // With a failed status the client reads this one itself.
  if (error && response?.ok) throw new MinimaxRefusal(typeof error === "string" ? error : String(error.message ?? JSON.stringify(error)))
}

/** The client drops a JSON reply it asked to have streamed, and the body of a failed one with no `error` in it. So read both first. */
const fetchReply: typeof fetch = async (input, init) => {
  const response = await fetch(input, init)
  if (response.ok && String(response.headers.get("content-type")).includes("text/event-stream")) return response
  const text = await response.clone().text()
  // A failed reply can still be written as a stream, one `data:` line for each piece.
  for (const piece of [text, ...text.split("\n").filter((line) => line.startsWith("data:")).map((line) => line.slice(5))]) {
    let reply: unknown
    try { reply = JSON.parse(piece) } catch { continue }
    try { throwIfRefused(reply, response) } catch (refusal) { throw new RefusedReply(refusal as MinimaxRefusal) }
  }
  return response
}

function unwrapRefusal(error: unknown): never {
  const cause = (error as { cause?: unknown }).cause
  throw cause instanceof RefusedReply ? cause.refusal : error
}

export function classifyMinimaxError(error: Error): ProviderErrorClassification {
  const known = CODES.get((error as MinimaxRefusal).refusalCode ?? 0)
  if (known) return known
  if (SPENT_BALANCE.test(error.message)) return "usage-limit"
  return classifyHttpError(error)
}
import { MINIMAX_CALL_MARKS } from "../printed-tool-calls";
import { streamChatCompletion } from "../streaming";
import { getModelCapabilities } from "../model-capabilities";

// MiniMax plans between tool calls and expects its own thinking back with each result, or it starts the plan over
// (https://platform.minimax.io/docs/guides/text-m2-function-call). In two sets of five runs each way of one question, sending it
// back cut the median time to an answer by half and by a third; it did not lower the number of calls.
// Kept in memory only, by the step's first tool call (MiniMax's call ids are 24 random hex characters), until the turn ends. It is
// shared by every runtime because a retry builds a new one in the middle of a turn.
const thinkingByCall = new Map<string, string>();
type Messages = ProviderTurnRequest["messages"];
const callOf = (message: Messages[number]) => (message.role === "assistant" ? message.tool_calls?.[0]?.id ?? "" : "");
const forgetThinking = (messages: Messages) => { for (const message of messages) thinkingByCall.delete(callOf(message)); };

export function createMinimaxProviderRuntime(model: string, minimaxConfig: MinimaxProviderConfig = getMinimaxConfig()): ProviderRuntime {
  emitNervesEvent({
    component: "engine",
    event: "engine.provider_init",
    message: "minimax provider init",
    meta: { provider: "minimax" },
  });
  if (!minimaxConfig.apiKey) {
    throw new Error(
      "provider 'minimax' is selected but minimax.apiKey is missing in the agent vault. Run `ouro auth --agent <agent> --provider minimax`.",
    );
  }
  // Registry consulted; MiniMax models return empty defaults (no capabilities to derive)
  getModelCapabilities(model);

  const client = new OpenAI({
    apiKey: minimaxConfig.apiKey,
    baseURL: MINIMAX_PROVIDER_BASE_URL,
    maxRetries: 0,
    fetch: fetchReply,
  });
  return {
    id: "minimax",
    model,
    client,
    capabilities: new Set(),
    resetTurnState(_messages: OpenAI.ChatCompletionMessageParam[]): void {
      // No provider-owned turn state for chat-completions providers.
    },
    appendToolOutput(_callId: string, _output: string): void {
      // Chat-completions providers rely on canonical messages only.
    },
    async streamTurn(request: ProviderTurnRequest) {
      const params: Record<string, unknown> = {
        messages: request.messages.map((message) => {
          const thinking = thinkingByCall.get(callOf(message));
          return thinking ? { ...message, reasoning_content: thinking } : message;
        }),
        tools: request.activeTools,
        stream: true,
        // Thinking comes in its own field instead of as <think> text inside the answer.
        reasoning_split: true,
      };
      if (this.model) params.model = this.model;
      if (request.traceId) params.metadata = { trace_id: request.traceId };
      // Asked for a call with no tools to call, MiniMax writes one out as text.
      if (request.toolChoiceRequired && request.activeTools.length > 0) params.tool_choice = "required";
      let thinking = "";
      const result = await streamChatCompletion(
        this.client as OpenAI,
        params,
        { ...request.callbacks, onReasoningChunk: (text) => { thinking += text; request.callbacks.onReasoningChunk(text); } },
        request.signal,
        request.eagerSettleStreaming,
        MINIMAX_CALL_MARKS,
        throwIfRefused,
      ).catch(unwrapRefusal).catch((error: unknown) => {
        // Refused as sent, perhaps for being too long: the retry goes without the thinking.
        if ((error as { status?: unknown }).status === 400) forgetThinking(request.messages);
        throw error;
      });
      const [first] = result.toolCalls;
      if (!first || first.name === "settle" || first.name === "rest") forgetThinking(request.messages);
      else if (thinking) thinkingByCall.set(first.id, thinking);
      // The loop asks again when a reply is only thinking, and knows one by its <think> text.
      if (!first && !result.content && thinking) return { ...result, content: `<think>${thinking}</think>` };
      return result;
    },
    /* v8 ignore start -- ping: tested via provider-ping.test.ts @preserve */
    async ping(signal?: AbortSignal): Promise<void> {
      await (this.client as OpenAI).chat.completions.create(
        { model: this.model, max_tokens: 1, messages: [{ role: "user", content: "ping" }] },
        { signal },
      ).catch(unwrapRefusal)
    },
    /* v8 ignore stop */
    classifyError(error: Error): ProviderErrorClassification {
      return classifyMinimaxError(error);
    },
  };
}
