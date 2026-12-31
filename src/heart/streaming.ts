import { heldBackForMark, printedCallAt } from "./printed-tool-calls";
import type OpenAI from "openai";
import { emitNervesEvent } from "../nerves/runtime";
import type { ChannelCallbacks } from "./core";
import { NoChoicesError } from "./providers/error-classification";

export interface UsageData {
  input_tokens: number;
  /** The part of input_tokens the provider served from its prompt cache, when it reports one (priced lower). */
  cached_input_tokens?: number;
  output_tokens: number;
  reasoning_tokens: number;
  total_tokens: number;
}

// Azure Responses API item types (SDK doesn't export these)
// Anthropic thinking block types are also included for cross-provider compatibility
export type ResponseItem =
  | { type: "reasoning"; id: string; summary: { text: string; type: string }[]; encrypted_content?: string }
  | { type: "message"; id?: string; role: "assistant"; content: { type: string; text: string }[] }
  | { type: "function_call"; call_id: string; name: string; arguments: string; status: string }
  | { type: "function_call_output"; call_id: string; output: string }
  | { type: "thinking"; thinking: string; signature: string }
  | { type: "redacted_thinking"; data: string }
  | { role: "user"; content: string | Array<Record<string, unknown>> }
  | { role: "assistant"; content: string };

// Azure Responses API streaming event (untyped in SDK — use a flexible record)
interface ResponseStreamEvent {
  type: string;
  delta?: string;
  item?: Record<string, unknown>;
  response?: Record<string, unknown> & { error?: { message?: unknown } };
}

// Azure Responses API usage shape
interface ResponseUsage {
  input_tokens: number;
  input_tokens_details?: { cached_tokens?: number };
  output_tokens: number;
  output_tokens_details?: { reasoning_tokens?: number };
  total_tokens: number;
}

// MiniMax streaming delta (has reasoning_content not in OpenAI SDK types)
interface StreamDelta {
  content?: string;
  reasoning_content?: string;
  tool_calls?: Array<{ index: number; id?: string; function?: { name?: string; arguments?: string } }>;
}

export type ProviderFinishReason = "stop" | "length" | "incomplete" | "content_filter" | "tool_calls" | "function_call" | "unknown";

export interface TurnResult {
  content: string;
  toolCalls: { id: string; name: string; arguments: string }[];
  outputItems: ResponseItem[];
  usage?: UsageData;
  /** Provider control metadata only; refusal text is not retained. */
  termination?: { finishReason: ProviderFinishReason | null; refused: boolean };
  settleStreamed?: boolean;
  /** The text held a tool call the model wrote out instead of making; `content` ends where it began. */
  printedToolCall?: boolean;
  settleFinalization?: SettleParserFinishResult;
}

export type SettleParserErrorCode = "incomplete_settle_arguments" | "invalid_settle_arguments";

export type SettleParserFinishResult =
  | { ok: true; answer: string }
  | { ok: false; errorCode: SettleParserErrorCode };

export class SettleFinalizationCallbackError extends Error {
  readonly retryable = false;
  readonly cause: Error;

  constructor(cause: unknown) {
    const normalized = cause instanceof Error ? cause : new Error(String(cause));
    super(`settle finalization callback failed: ${normalized.message}`);
    this.name = "SettleFinalizationCallbackError";
    this.cause = normalized;
  }
}

type JsonContainer = "array" | "object";
type AnswerKeyState = "none" | "after_key" | "after_colon";
type AnswerDecodeState = "normal" | "escape" | "unicode";

function isJsonWhitespace(character: string): boolean {
  return character === " " || character === "\t" || character === "\n" || character === "\r";
}

function isHighSurrogate(character: string): boolean {
  const code = character.charCodeAt(0);
  return code >= 0xD800 && code <= 0xDBFF;
}

function isLowSurrogate(character: string): boolean {
  const code = character.charCodeAt(0);
  return code >= 0xDC00 && code <= 0xDFFF;
}

// Incremental JSON string decoder for the top-level `answer` property in
// streamed settle arguments. JSON.parse remains the terminal authority; this
// state machine exists only to emit validated string units before EOF.
export class SettleParser {
  private rawArguments = "";
  private _active = false;
  private _complete = false;
  private invalid = false;
  private terminalResult: SettleParserFinishResult | undefined;

  private containers: JsonContainer[] = [];
  private rootLastSignificant = "";
  private scanInString = false;
  private scanEscape = false;
  private scanStringRaw = "";
  private scanStringIsRootKey = false;
  private answerKeyState: AnswerKeyState = "none";

  private decodeState: AnswerDecodeState = "normal";
  private unicodeDigits = "";
  private pendingHighSurrogate = "";
  private decodedAnswer = "";

  get active(): boolean { return this._active; }
  get complete(): boolean { return this._complete; }

  process(delta: string): string {
    if (this.terminalResult) return "";
    this.rawArguments += delta;
    if (this._complete || this.invalid) return "";

    let out = "";
    for (let i = 0; i < delta.length; i++) {
      const ch = delta[i];
      if (this._active) {
        out += this.processAnswerCharacter(ch);
      } else {
        this.scanForTopLevelAnswer(ch);
      }
      if (this._complete || this.invalid) break;
    }
    return out;
  }

  finish(): SettleParserFinishResult {
    if (this.terminalResult) return this.terminalResult;

    if (this.invalid) {
      return this.setTerminalFailure("invalid_settle_arguments");
    }

    let parsed: unknown;
    try {
      parsed = JSON.parse(this.rawArguments);
    } catch (error) {
      const errorCode = this.isIncompleteAtEof(error)
        ? "incomplete_settle_arguments"
        : "invalid_settle_arguments";
      return this.setTerminalFailure(errorCode);
    }

    if (
      typeof parsed !== "object"
      || parsed === null
      || Array.isArray(parsed)
      || typeof (parsed as Record<string, unknown>).answer !== "string"
      || !this._active
      || !this._complete
    ) {
      return this.setTerminalFailure("invalid_settle_arguments");
    }

    const answer = (parsed as { answer: string }).answer;
    if (answer !== this.decodedAnswer) {
      return this.setTerminalFailure("invalid_settle_arguments");
    }

    this.terminalResult = { ok: true, answer };
    return this.terminalResult;
  }

  private scanForTopLevelAnswer(character: string): void {
    if (this.scanInString) {
      if (this.scanEscape) {
        this.scanStringRaw += character;
        this.scanEscape = false;
        return;
      }
      if (character === "\\") {
        this.scanStringRaw += character;
        this.scanEscape = true;
        return;
      }
      if (character !== '"') {
        this.scanStringRaw += character;
        return;
      }

      this.scanInString = false;
      this.rootLastSignificant = '"';
      if (this.scanStringIsRootKey) {
        try {
          if (JSON.parse(`"${this.scanStringRaw}"`) === "answer") {
            this.answerKeyState = "after_key";
          }
        } catch {
          this.invalid = true;
        }
      }
      this.scanStringRaw = "";
      this.scanStringIsRootKey = false;
      return;
    }

    if (this.answerKeyState === "after_key") {
      if (isJsonWhitespace(character)) return;
      if (character === ":") {
        this.answerKeyState = "after_colon";
        this.rootLastSignificant = character;
        return;
      }
      this.invalid = true;
      return;
    }

    if (this.answerKeyState === "after_colon") {
      if (isJsonWhitespace(character)) return;
      this.answerKeyState = "none";
      if (character === '"') {
        this._active = true;
        this.rootLastSignificant = "value";
        return;
      }
    }

    if (isJsonWhitespace(character)) return;

    const atRootObject = this.containers.length === 1 && this.containers[0] === "object";
    if (character === '"') {
      this.scanInString = true;
      this.scanEscape = false;
      this.scanStringRaw = "";
      this.scanStringIsRootKey = atRootObject
        && (this.rootLastSignificant === "{" || this.rootLastSignificant === ",");
      return;
    }

    if (character === "{" || character === "[") {
      if (atRootObject) this.rootLastSignificant = "value";
      this.containers.push(character === "{" ? "object" : "array");
      if (this.containers.length === 1 && character === "{") {
        this.rootLastSignificant = character;
      }
      return;
    }

    if (character === "}" || character === "]") {
      const expected = character === "}" ? "object" : "array";
      if (this.containers.at(-1) !== expected) {
        this.invalid = true;
        return;
      }
      this.containers.pop();
      if (this.containers.length === 1 && this.containers[0] === "object") {
        this.rootLastSignificant = "value";
      }
      return;
    }

    if (atRootObject) this.rootLastSignificant = character;
  }

  private processAnswerCharacter(character: string): string {
    if (this.decodeState === "unicode") {
      if (!/^[0-9A-Fa-f]$/.test(character)) {
        this.invalid = true;
        return "";
      }
      this.unicodeDigits += character;
      if (this.unicodeDigits.length < 4) return "";
      const decoded = String.fromCharCode(Number.parseInt(this.unicodeDigits, 16));
      this.unicodeDigits = "";
      this.decodeState = "normal";
      return this.appendDecodedUnit(decoded);
    }

    if (this.decodeState === "escape") {
      this.decodeState = "normal";
      switch (character) {
        case '"': return this.appendDecodedUnit('"');
        case "\\": return this.appendDecodedUnit("\\");
        case "/": return this.appendDecodedUnit("/");
        case "b": return this.appendDecodedUnit("\b");
        case "f": return this.appendDecodedUnit("\f");
        case "n": return this.appendDecodedUnit("\n");
        case "r": return this.appendDecodedUnit("\r");
        case "t": return this.appendDecodedUnit("\t");
        case "u":
          this.decodeState = "unicode";
          return "";
        default:
          this.invalid = true;
          return "";
      }
    }

    if (character === "\\") {
      this.decodeState = "escape";
      return "";
    }
    if (character === '"') {
      const trailing = this.flushPendingHighSurrogate();
      this._complete = true;
      return trailing;
    }
    if (character.charCodeAt(0) <= 0x1F) {
      this.invalid = true;
      return "";
    }
    return this.appendDecodedUnit(character);
  }

  private appendDecodedUnit(character: string): string {
    let out = "";
    if (this.pendingHighSurrogate) {
      if (isLowSurrogate(character)) {
        const pair = this.pendingHighSurrogate + character;
        this.pendingHighSurrogate = "";
        this.decodedAnswer += pair;
        return pair;
      }
      out = this.flushPendingHighSurrogate();
    }

    if (isHighSurrogate(character)) {
      this.pendingHighSurrogate = character;
      return out;
    }

    this.decodedAnswer += character;
    return out + character;
  }

  private flushPendingHighSurrogate(): string {
    if (!this.pendingHighSurrogate) return "";
    const pending = this.pendingHighSurrogate;
    this.pendingHighSurrogate = "";
    this.decodedAnswer += pending;
    return pending;
  }

  private isIncompleteAtEof(error: unknown): boolean {
    if (this._active && !this._complete) return true;
    if (this.rawArguments.length === 0) return true;
    if (!(error instanceof SyntaxError)) return false;
    if (/Unexpected end|Unterminated string/i.test(error.message)) return true;
    const position = /position (\d+)/i.exec(error.message);
    return position ? Number(position[1]) >= this.rawArguments.length : false;
  }

  private setTerminalFailure(errorCode: SettleParserErrorCode): SettleParserFinishResult {
    this.terminalResult = { ok: false, errorCode };
    return this.terminalResult;
  }
}

// Shared helper: wraps SettleParser with onClearText + onTextChunk wiring.
// Used by all streaming providers (Chat Completions, Responses API, Anthropic)
// so the eager-match settle streaming pattern lives in one place.
export class SettleStreamer {
  private parser = new SettleParser();
  private _detected = false;
  private _streamed = false;
  private callbacks: ChannelCallbacks;
  private enabled: boolean;
  private mode: "retractable_buffer" | "final_only";
  private observedArguments = "";
  private eagerAnswer = "";
  // The end of the answer so far that may be the start of a printed tool call.
  private heldAnswer = "";
  private printed = false;
  private terminalResult: SettleParserFinishResult | undefined;
  private cancelled = false;

  constructor(callbacks: ChannelCallbacks, enabled = true, private readonly callMarks: readonly string[] = []) {
    this.callbacks = callbacks;
    this.enabled = enabled;
    // Production callback owners declare their mode explicitly. Retain the
    // historical retractable default for third-party/in-test callback objects.
    this.mode = callbacks.settleOutputMode ?? "retractable_buffer";
  }

  get detected(): boolean { return this._detected; }
  get streamed(): boolean { return this._streamed; }

  /** Mark settle as detected. Calls onClearText on the callbacks. */
  activate(): void {
    if (!this.enabled) return;
    if (this._detected) return;
    this._detected = true;
    if (this.mode === "retractable_buffer") this.callbacks.onClearText?.();
  }

  /** Feed an argument delta through the parser. Emits text via onTextChunk. */
  processDelta(delta: string): void {
    if (!this.enabled) return;
    if (!this._detected) return;
    if (this.cancelled || this.terminalResult) return;
    this.observedArguments += delta;
    const text = this.parser.process(delta);
    if (text && this.mode === "retractable_buffer") this.show(text, false);
  }

  /** Text a caller can't take back goes out only once it is known not to begin a printed tool call. */
  private show(text: string, last: boolean): void {
    if (this.printed) return;
    const waiting = this.heldAnswer + text;
    const mark = printedCallAt(waiting, this.callMarks, this.eagerAnswer);
    this.printed = mark !== -1;
    const upTo = this.printed ? mark : waiting.length - (last ? 0 : heldBackForMark(waiting, this.callMarks));
    this.heldAnswer = waiting.slice(upTo);
    if (upTo === 0) return;
    this.callbacks.onTextChunk(waiting.slice(0, upTo));
    this.eagerAnswer += waiting.slice(0, upTo);
  }

  /** Validate the completed provider arguments exactly once, then commit or
   * retract callback-visible output according to the callback owner's mode. */
  finish(completedArguments: string): SettleParserFinishResult | undefined {
    if (!this.enabled || !this._detected || this.cancelled) return undefined;
    if (this.terminalResult) return this.terminalResult;

    let finalSuffix = "";
    let replacedObservedArguments = false;
    if (completedArguments.startsWith(this.observedArguments)) {
      const suffix = completedArguments.slice(this.observedArguments.length);
      this.observedArguments = completedArguments;
      finalSuffix = this.parser.process(suffix);
    } else {
      // A provider may normalize or replace its streamed argument fragments in
      // the completed tool call. Re-parse that one authoritative final value;
      // any eager output from the divergent fragment is retracted below.
      replacedObservedArguments = true;
      this.parser = new SettleParser();
      this.observedArguments = completedArguments;
      finalSuffix = this.parser.process(completedArguments);
    }

    const result = this.parser.finish();
    // Cache before invoking callbacks: a callback failure must never make a
    // repeated finish parse or commit the answer again.
    this.terminalResult = result;

    if (!result.ok) {
      if (this.mode === "retractable_buffer") this.callbacks.onClearText?.();
      return result;
    }

    if (this.mode === "retractable_buffer") {
      if (replacedObservedArguments) {
        this.callbacks.onClearText?.();
        this.eagerAnswer = this.heldAnswer = "";
        this.printed = false;
        this.show(result.answer, true);
      } else {
        this.show(finalSuffix, true);
      }
      this._streamed = true;
    }
    return result;
  }

  /** Cancel a partial provider stream without terminal parsing or commit. */
  cancel(): void {
    if (!this.enabled || !this._detected || this.cancelled || this.terminalResult) return;
    this.cancelled = true;
    if (this.mode === "retractable_buffer" && this.eagerAnswer) {
      this.callbacks.onClearText?.();
    }
  }
}

export function finalizeSettleStream(
  streamer: SettleStreamer,
  completedArguments: string,
): SettleParserFinishResult | undefined {
  try {
    return streamer.finish(completedArguments);
  } catch (error) {
    throw new SettleFinalizationCallbackError(error);
  }
}

/** Holds ordinary provider text until a final-only response is known not to be
 * an invalid settle. Retractable callback owners continue receiving deltas. */
export class ProviderTextOutput {
  private bufferedText = "";
  private readonly deferred: boolean;
  private suppressed = false;

  constructor(private readonly callbacks: ChannelCallbacks) {
    this.deferred = callbacks.settleOutputMode === "final_only";
  }

  emit(text: string): void {
    if (this.suppressed) return;
    if (this.deferred) {
      this.bufferedText += text;
    } else {
      this.callbacks.onTextChunk(text);
    }
  }

  suppress(): void {
    this.bufferedText = "";
    this.suppressed = true;
  }

  discard(): void {
    this.bufferedText = "";
  }

  flush(): void {
    if (!this.bufferedText) return;
    const text = this.bufferedText;
    this.bufferedText = "";
    this.callbacks.onTextChunk(text);
  }
}

// Assistant message with optional reasoning items and phase (persisted through sessions)
export interface AssistantMessageWithReasoning extends OpenAI.ChatCompletionAssistantMessageParam {
  _reasoning_items?: ResponseItem[];
  phase?: "commentary" | "settle";
}

export const RESPONSES_FUNCTION_CALL_OUTPUT_CAP = 200_000;

export function truncateResponsesFunctionCallOutput(output: string, maxChars = RESPONSES_FUNCTION_CALL_OUTPUT_CAP): string {
  if (output.length <= maxChars) return output;
  const marker = `\n\n[truncated — function_call_output exceeded ${maxChars} chars; original length ${output.length} chars]\n\n`;
  const remainingBudget = Math.max(0, maxChars - marker.length);
  const headLength = Math.ceil(remainingBudget * 0.75);
  const tailLength = Math.max(0, remainingBudget - headLength);
  return `${output.slice(0, headLength)}${marker}${output.slice(-tailLength)}`;
}

function toResponsesUserContent(
  content: OpenAI.ChatCompletionUserMessageParam["content"],
): string | Array<Record<string, unknown>> {
  if (typeof content === "string") {
    return content
  }
  if (!Array.isArray(content)) {
    return ""
  }

  const parts: Array<Record<string, unknown>> = []
  for (const part of content) {
    if (!part || typeof part !== "object") {
      continue
    }

    if (part.type === "text" && typeof part.text === "string") {
      parts.push({ type: "input_text", text: part.text })
      continue
    }

    if (part.type === "image_url") {
      const imageUrl = typeof part.image_url?.url === "string" ? part.image_url.url : ""
      if (!imageUrl) continue
      parts.push({
        type: "input_image",
        image_url: imageUrl,
        detail: part.image_url?.detail ?? "auto",
      })
      continue
    }

    if (
      part.type === "input_audio" &&
      typeof part.input_audio?.data === "string" &&
      (part.input_audio.format === "mp3" || part.input_audio.format === "wav")
    ) {
      parts.push({
        type: "input_audio",
        input_audio: {
          data: part.input_audio.data,
          format: part.input_audio.format,
        },
      })
      continue
    }

    if (part.type === "file") {
      const fileRecord: Record<string, unknown> = { type: "input_file" }
      if (typeof part.file?.file_data === "string") fileRecord.file_data = part.file.file_data
      if (typeof part.file?.file_id === "string") fileRecord.file_id = part.file.file_id
      if (typeof part.file?.filename === "string") fileRecord.filename = part.file.filename
      if (typeof part.file?.file_data === "string" || typeof part.file?.file_id === "string") {
        parts.push(fileRecord)
      }
    }
  }

  return parts.length > 0 ? parts : ""
}

/**
 * A tool call as every provider takes it. The history keeps a refused call exactly as the model made it, broken arguments and
 * all, but one such call 400s each later request: Claude on Copilot wants arguments that are a JSON object, and GPT-4.1 a name
 * of letters, digits, _ and - (tried 2026-12-24). The refusal beside the call says what was wrong with it.
 */
export function sendableToolCall(call: OpenAI.ChatCompletionMessageToolCall): OpenAI.ChatCompletionMessageToolCall {
  if (call.type !== "function") return call
  const fn = sendableToolFunction(call.function)
  return fn === call.function ? call : { ...call, function: fn }
}

type ToolFunction = OpenAI.ChatCompletionMessageFunctionToolCall["function"]

export function sendableToolFunction(fn: ToolFunction): ToolFunction {
  const name = fn.name.replace(/[^a-zA-Z0-9_-]/g, "_") || "unnamed"
  let args = "{}"
  try {
    const parsed: unknown = JSON.parse(fn.arguments)
    if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) args = fn.arguments
  } catch { /* unparseable arguments go out as {} */ }
  return name === fn.name && args === fn.arguments ? fn : { ...fn, name, arguments: args }
}

export function toResponsesInput(
  messages: OpenAI.ChatCompletionMessageParam[],
): { instructions: string; input: ResponseItem[] } {
  const instructionParts: string[] = [];
  const input: ResponseItem[] = [];

  for (const msg of messages) {
    if (msg.role === "system") {
      const sys = msg as OpenAI.ChatCompletionSystemMessageParam;
      const content = (typeof sys.content === "string" ? sys.content : "").trim();
      if (content) instructionParts.push(content);
      continue;
    }

    if (msg.role === "user") {
      const u = msg as OpenAI.ChatCompletionUserMessageParam;
      input.push({ role: "user", content: toResponsesUserContent(u.content) });
      continue;
    }

    if (msg.role === "assistant") {
      const a = msg as AssistantMessageWithReasoning;
      // Restore reasoning items before content (matching API item order)
      if (a._reasoning_items) {
        for (const ri of a._reasoning_items) {
          input.push(ri);
        }
      }
      if (a.content) {
        const assistantItem: Record<string, unknown> = { role: "assistant", content: typeof a.content === "string" ? a.content : "" };
        if (a.phase) assistantItem.phase = a.phase;
        input.push(assistantItem as ResponseItem);
      }
      if (a.tool_calls) {
        for (const tc of a.tool_calls.map(sendableToolCall)) {
          /* v8 ignore next -- type narrowing: OpenAI SDK only emits function tool_calls @preserve */
          if (tc.type !== "function") continue;
          input.push({
            type: "function_call",
            call_id: tc.id,
            name: tc.function.name,
            arguments: tc.function.arguments,
            status: "completed",
          });
        }
      }
      continue;
    }

    if (msg.role === "tool") {
      const t = msg as OpenAI.ChatCompletionToolMessageParam;
      input.push({
        type: "function_call_output",
        call_id: t.tool_call_id,
        output: truncateResponsesFunctionCallOutput(typeof t.content === "string" ? t.content : ""),
      });
      continue;
    }
  }

  return { instructions: instructionParts.join("\n\n"), input };
}

export function toResponsesTools(
  ccTools: OpenAI.ChatCompletionFunctionTool[],
): { type: "function"; name: string; description: string | null; parameters: Record<string, unknown> | null; strict: boolean }[] {
  return ccTools.map((t) => ({
    type: "function" as const,
    name: t.function.name,
    description: t.function.description ?? null,
    parameters: (t.function.parameters as Record<string, unknown>) ?? null,
    // A tool that asks for strict schemas keeps it; every other tool is sent non-strict, as before.
    strict: t.function.strict ?? false,
  }));
}

/** Providers send an empty string for a tool called with no arguments; every reader expects a JSON object. */
export function toolArgumentsOrEmptyObject(raw: string): string {
  return raw.trim() === "" ? "{}" : raw
}

export async function streamChatCompletion(
  client: OpenAI,
  createParams: Record<string, unknown>,
  callbacks: ChannelCallbacks,
  signal?: AbortSignal,
  eagerSettleStreaming = true,
  /** The provider's own markup for a tool call. Text from the first mark on is never shown. */
  callMarks: readonly string[] = [],
  /** Throws when a chunk says the provider failed in some way of its own. */
  checkChunk?: (chunk: unknown) => void,
): Promise<TurnResult> {
  emitNervesEvent({
    component: "engine",
    event: "engine.stream_start",
    message: "chat completion stream start",
    meta: {},
  });
  // Request usage data in the final streaming chunk
  createParams.stream_options = { include_usage: true };
  const response = await client.chat.completions.create(
    createParams as unknown as OpenAI.ChatCompletionCreateParams & { stream: true },
    signal ? { signal } : {},
  ) as AsyncIterable<OpenAI.ChatCompletionChunk>;

  let content = "";
  let toolCalls: Record<
    number,
    { id: string; name: string; arguments: string }
  > = {};
  let streamStarted = false;
  let sawChoice = false;
  let usage: UsageData | undefined;
  let finishReason: ProviderFinishReason | null = null;
  let refused = false;
  const answerStreamer = new SettleStreamer(callbacks, eagerSettleStreaming, callMarks);
  const textOutput = new ProviderTextOutput(callbacks);

  // State machine for parsing inline <think> tags (MiniMax pattern)
  let contentBuf = "";
  let inThinkTag = false;
  const OPEN_TAG = "<think>";
  const CLOSE_TAG = "</think>";
  // Where in `content` the model began to write a tool call out as text; everything from there on is dropped.
  let printedFrom = -1;
  let shownText = "";
  const emitText = (text: string): void => {
    shownText += text;
    if (text) textOutput.emit(text);
  };

  function processContentBuf(flush: boolean): void {
    while (contentBuf.length > 0) {
      if (printedFrom !== -1) {
        contentBuf = "";
      } else if (inThinkTag) {
        const end = contentBuf.indexOf(CLOSE_TAG);
        if (end !== -1) {
          const reasoning = contentBuf.slice(0, end);
          if (reasoning) callbacks.onReasoningChunk(reasoning);
          contentBuf = contentBuf.slice(end + CLOSE_TAG.length);
          inThinkTag = false;
        } else {
          // Check if buffer ends with a partial </think> prefix
          if (!flush) {
            let retain = 0;
            for (let i = 1; i < CLOSE_TAG.length && i <= contentBuf.length; i++) {
              if (contentBuf.endsWith(CLOSE_TAG.slice(0, i))) retain = i;
            }
            if (retain > 0) {
              const reasoning = contentBuf.slice(0, -retain);
              if (reasoning) callbacks.onReasoningChunk(reasoning);
              contentBuf = contentBuf.slice(-retain);
              return;
            }
          }
          // All reasoning, flush it
          callbacks.onReasoningChunk(contentBuf);
          contentBuf = "";
        }
      } else {
        const start = contentBuf.indexOf(OPEN_TAG);
        const mark = printedCallAt(contentBuf, callMarks, shownText);
        if (mark !== -1 && (start === -1 || mark < start)) {
          emitText(contentBuf.slice(0, mark));
          printedFrom = content.length - contentBuf.length + mark;
          contentBuf = "";
        } else if (start !== -1) {
          emitText(contentBuf.slice(0, start));
          contentBuf = contentBuf.slice(start + OPEN_TAG.length);
          inThinkTag = true;
        } else {
          // The buffer may end with the first characters of a <think> tag or a mark: hold them until the rest arrives.
          const retain = flush ? 0 : heldBackForMark(contentBuf, callMarks, [OPEN_TAG]);
          emitText(contentBuf.slice(0, contentBuf.length - retain));
          contentBuf = contentBuf.slice(contentBuf.length - retain);
          if (retain > 0) return;
        }
      }
    }
  }

  try {
    for await (const chunk of response) {
      if (signal?.aborted) break;
      checkChunk?.(chunk);
    // Capture usage from final chunk (sent when stream_options.include_usage is true)
    if (chunk.usage) {
      const u = chunk.usage;
      const cached = u.prompt_tokens_details?.cached_tokens;
      usage = {
        input_tokens: u.prompt_tokens,
        // Some OpenAI-compatible gateways send null; only a number is a reported count.
        ...(typeof cached === "number" ? { cached_input_tokens: cached } : {}),
        output_tokens: u.completion_tokens,
        reasoning_tokens: u.completion_tokens_details?.reasoning_tokens ?? 0,
        total_tokens: u.total_tokens,
      };
    }
      const choice = chunk.choices?.[0];
      if (choice) sawChoice = true;
      if (choice?.finish_reason != null) {
        let reason: ProviderFinishReason;
        switch (choice.finish_reason) {
          case "stop": case "length": case "content_filter": case "tool_calls": case "function_call":
            reason = choice.finish_reason;
            break;
          default:
            reason = "unknown";
        }
        if (finishReason === null || finishReason === "stop" || reason === "content_filter") finishReason = reason;
      }
      if (choice?.delta?.refusal) refused = true;
      const d = choice?.delta as StreamDelta | undefined;
      if (!d) continue;

    // Handle reasoning_content (Azure AI models like DeepSeek-R1)
      if (d.reasoning_content) {
        if (!streamStarted) {
          callbacks.onModelStreamStart();
          streamStarted = true;
        }
        callbacks.onReasoningChunk(d.reasoning_content);
      }

      if (d.content) {
        if (!streamStarted) {
          callbacks.onModelStreamStart();
          streamStarted = true;
        }
        content += d.content;
        contentBuf += d.content;
        processContentBuf(false);
      }
      if (d.tool_calls) {
        for (const tc of d.tool_calls) {
          if (!toolCalls[tc.index])
            toolCalls[tc.index] = {
              id: tc.id ?? "",
              name: tc.function?.name ?? "",
              arguments: "",
            };
          if (tc.id) toolCalls[tc.index].id = tc.id;
          if (tc.function?.name) {
            toolCalls[tc.index].name = tc.function.name;
            // Detect settle tool call on first name delta.
            // Count calls rather than assuming a sole tool arrives at index 0.
            // Mixed calls are rejected by core.ts.
            if (tc.function.name === "settle" && !answerStreamer.detected
                && Object.keys(toolCalls).length === 1) {
              answerStreamer.activate();
              textOutput.suppress();
            }
          }
          if (tc.function?.arguments) {
            toolCalls[tc.index].arguments += tc.function.arguments;
            // Feed settle argument deltas to the parser for progressive
            // streaming, but only when it appears to be the sole tool call.
            if (answerStreamer.detected && toolCalls[tc.index].name === "settle"
                && Object.keys(toolCalls).length === 1) {
              answerStreamer.processDelta(tc.function.arguments);
            }
          }
        }
      }
    }
    if (!sawChoice && !signal?.aborted) throw new NoChoicesError();
  } catch (error) {
    textOutput.discard();
    answerStreamer.cancel();
    throw error;
  }
  // Flush any remaining buffer at end of stream
  if (contentBuf) processContentBuf(true);

  const completedToolCalls = Object.values(toolCalls).map((call) => ({ ...call, arguments: toolArgumentsOrEmptyObject(call.arguments) }));
  let settleFinalization: SettleParserFinishResult | undefined;
  if (signal?.aborted) {
    textOutput.discard();
    answerStreamer.cancel();
  } else if (
    completedToolCalls.length === 1
    && completedToolCalls[0].name === "settle"
    && answerStreamer.detected
  ) {
    textOutput.discard();
    settleFinalization = finalizeSettleStream(answerStreamer, completedToolCalls[0].arguments);
  } else {
    answerStreamer.cancel();
    textOutput.flush();
  }

  return {
    content: printedFrom === -1 ? content : content.slice(0, printedFrom),
    toolCalls: completedToolCalls,
    outputItems: [],
    usage,
    ...(finishReason !== null || refused ? { termination: { finishReason, refused } } : {}),
    settleStreamed: answerStreamer.streamed,
    ...(printedFrom === -1 ? {} : { printedToolCall: true }),
    ...(settleFinalization ? { settleFinalization } : {}),
  };
}

export async function streamResponsesApi(
  client: OpenAI,
  createParams: Record<string, unknown>,
  callbacks: ChannelCallbacks,
  signal?: AbortSignal,
  eagerSettleStreaming = true,
): Promise<TurnResult> {
  emitNervesEvent({
    component: "engine",
    event: "engine.stream_start",
    message: "responses API stream start",
    meta: {},
  });
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- Azure Responses API not in OpenAI SDK types
  const response = await (client as any).responses.create(
    createParams,
    signal ? { signal } : {},
  ) as AsyncIterable<ResponseStreamEvent>;

  let content = "";
  let streamStarted = false;
  const toolCalls: { id: string; name: string; arguments: string }[] = [];
  const outputItems: ResponseItem[] = [];
  let incomplete = false;
  let currentToolCall: { call_id: string; name: string; arguments: string } | null = null;
  let usage: UsageData | undefined;
  const answerStreamer = new SettleStreamer(callbacks, eagerSettleStreaming);
  const textOutput = new ProviderTextOutput(callbacks);
  let functionCallCount = 0;

  try {
    for await (const event of response) {
      if (signal?.aborted) break;

      switch (event.type) {
      case "response.output_text.delta":
      case "response.reasoning_summary_text.delta": {
        if (!streamStarted) {
          callbacks.onModelStreamStart();
          streamStarted = true;
        }
        const delta = String(event.delta);
        if (event.type === "response.output_text.delta") {
          textOutput.emit(delta);
          content += delta;
        } else {
          callbacks.onReasoningChunk(delta);
        }
        break;
      }
      case "response.output_item.added": {
        if (event.item?.type === "function_call") {
          functionCallCount++;
          currentToolCall = {
            call_id: String(event.item.call_id),
            name: String(event.item.name),
            arguments: "",
          };
          // Detect settle function call -- clear any streamed noise.
          // Only activate when this is the first (and so far only) function call.
          // Mixed calls are rejected by core.ts; no need to stream their args.
          if (String(event.item.name) === "settle" && functionCallCount === 1) {
            answerStreamer.activate();
            textOutput.suppress();
          }
        }
        break;
      }
      case "response.function_call_arguments.delta": {
        if (currentToolCall) {
          currentToolCall.arguments += event.delta;
          // Feed settle argument deltas to the parser for progressive
          // streaming, but only when it appears to be the sole function call.
          if (answerStreamer.detected && currentToolCall.name === "settle"
              && functionCallCount === 1) {
            answerStreamer.processDelta(String(event.delta));
          }
        }
        break;
      }
      case "response.output_item.done": {
        outputItems.push(event.item as ResponseItem);
        if (event.item?.type === "function_call") {
          toolCalls.push({
            id: String(event.item.call_id),
            name: String(event.item.name),
            arguments: toolArgumentsOrEmptyObject(String(event.item.arguments)),
          });
          currentToolCall = null;
        }
        break;
      }
      case "response.failed":
      case "response.incomplete":
      case "response.completed":
      case "response.done": {
        if (event.type === "response.failed" || event.response?.status === "failed") {
          const message = event.response?.error?.message;
          throw new Error(`Responses API failed: ${typeof message === "string" ? message : "without error details"}`);
        }
        if (event.type === "response.incomplete" || event.response?.status === "incomplete") incomplete = true;
        const u = event.response?.usage as ResponseUsage | undefined;
        if (u) {
          const cached = u.input_tokens_details?.cached_tokens;
          usage = {
            input_tokens: u.input_tokens,
            ...(typeof cached === "number" ? { cached_input_tokens: cached } : {}),
            output_tokens: u.output_tokens,
            reasoning_tokens: u.output_tokens_details?.reasoning_tokens ?? 0,
            total_tokens: u.total_tokens,
          };
        }
        break;
      }
        default:
          // Unknown/unhandled events silently ignored
          break;
      }
    }
  } catch (error) {
    textOutput.discard();
    answerStreamer.cancel();
    throw error;
  }

  let settleFinalization: SettleParserFinishResult | undefined;
  if (signal?.aborted) {
    textOutput.discard();
    answerStreamer.cancel();
  } else {
    if (toolCalls.length === 0 && functionCallCount === 1 && currentToolCall?.name === "settle") {
      toolCalls.push({
        id: currentToolCall.call_id,
        name: currentToolCall.name,
        arguments: currentToolCall.arguments,
      });
      currentToolCall = null;
    }
    const completedSettle = toolCalls.length === 1 && toolCalls[0].name === "settle"
      ? toolCalls[0]
      : undefined;
    if (completedSettle && answerStreamer.detected) {
      textOutput.discard();
      settleFinalization = finalizeSettleStream(answerStreamer, completedSettle.arguments);
    } else {
      answerStreamer.cancel();
      textOutput.flush();
    }
  }

  return {
    content,
    toolCalls,
    outputItems,
    usage,
    ...(incomplete ? { termination: { finishReason: "incomplete" as const, refused: false } } : {}),
    settleStreamed: answerStreamer.streamed,
    ...(settleFinalization ? { settleFinalization } : {}),
  };
}
