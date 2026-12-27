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

// MiniMax documents code 1008, "insufficient balance", but not the HTTP status that carries it, so the words decide
// (https://platform.minimax.io/docs/api-reference/errorcode).
const SPENT_BALANCE = /insufficient[ _](?:account[ _])?(?:balance|credit)/i

export function classifyMinimaxError(error: Error): ProviderErrorClassification {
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
      ).catch((error: unknown) => {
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
      )
    },
    /* v8 ignore stop */
    classifyError(error: Error): ProviderErrorClassification {
      return classifyMinimaxError(error);
    },
  };
}
