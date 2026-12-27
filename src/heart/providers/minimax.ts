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
    streamTurn(request: ProviderTurnRequest) {
      const params: Record<string, unknown> = {
        messages: request.messages,
        tools: request.activeTools,
        stream: true,
      };
      if (this.model) params.model = this.model;
      if (request.traceId) params.metadata = { trace_id: request.traceId };
      // Asked for a call with no tools to call, MiniMax writes one out as text.
      if (request.toolChoiceRequired && request.activeTools.length > 0) params.tool_choice = "required";
      return streamChatCompletion(
        this.client as OpenAI,
        params,
        request.callbacks,
        request.signal,
        request.eagerSettleStreaming,
        MINIMAX_CALL_MARKS,
      );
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
