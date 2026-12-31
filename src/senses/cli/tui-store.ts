/**
 * TUI Store — mutable external state for the OuroTui component.
 *
 * Tracks two buckets:
 *   1. completedMessages — fed to Ink's <Static>, rendered once
 *   2. live — current turn state, re-renders on change
 *
 * ZERO business logic. Just state + notify.
 */
import { pickPhrase, getPhrases } from "../../mind/phrases"
import { formatKick, formatError } from "../../mind/format"
import type { CompletedMessage, LiveState } from "./ouro-tui"
import type { ChannelCallbacks } from "../../heart/core"
import { emitNervesEvent } from "../../nerves/runtime"

type Listener = () => void

export class TuiStore {
  private _completed: CompletedMessage[] = []
  private _live: LiveState = {
    streamingText: "",
    loading: false,
    spinnerPhrase: "",
    spinnerPhrasePool: [],
    activeTool: null,
    errorMessage: null,
    kickMessage: null,
    inputSuppressed: false,
  }
  private _spinnerStart = 0
  private _hadTool = false
  private _errorIsPassing = false
  private _turnId = 0
  private _listeners = new Set<Listener>()
  private _headerShown = false
  private _inputHistory: string[] = []
  private _queuedInputs: string[] = []
  private _paused = false

  get completedMessages(): readonly CompletedMessage[] { return this._completed }
  get live(): Readonly<LiveState> { return this._live }
  get headerShown(): boolean { return this._headerShown }
  get inputHistory(): readonly string[] { return this._inputHistory }
  get queuedInputs(): readonly string[] { return this._queuedInputs }
  /** True while a hidden terminal prompt has the terminal (no live area, no input box). */
  get paused(): boolean { return this._paused }

  /** Elapsed seconds since spinner started — computed on demand, not stored */
  getElapsed(): number {
    if (this._live.loading && this._spinnerStart > 0) {
      return Math.floor((Date.now() - this._spinnerStart) / 1000)
    }
    return 0
  }

  subscribe(fn: Listener): () => void {
    this._listeners.add(fn)
    return () => { this._listeners.delete(fn) }
  }

  private notify(): void {
    for (const fn of this._listeners) fn()
  }

  // ─── Called by business logic (via callbacks) ───

  modelStart(): void {
    const phrases = getPhrases()
    const pool = this._hadTool ? phrases.followup : phrases.thinking
    this._live = {
      ...this._live,
      loading: true,
      spinnerPhrase: pickPhrase(pool),
      spinnerPhrasePool: pool,
      streamingText: "",
      activeTool: null,
      errorMessage: null,
      kickMessage: null,
    }
    this._spinnerStart = Date.now()
    this._turnId++
    this.notify()
  }

  appendText(text: string): void {
    this._live = {
      ...this._live,
      loading: false,
      streamingText: this._live.streamingText + text,
    }
    this.notify()
  }

  clearText(): void {
    this._live = { ...this._live, streamingText: "" }
    this.notify()
  }

  toolStart(name: string, args: Record<string, string>): void {
    this._hadTool = true
    // Before showing tool in-progress, commit any buffered streaming text
    // so it doesn't disappear when the live area switches to tool display.
    // A settle's text is the reply itself: it can still be turned down and cleared, so it waits for toolEnd.
    if (name !== "settle") this.keepStreamedText()
    this._live = {
      ...this._live,
      loading: true,
      activeTool: { name, args },
      spinnerPhrase: pickPhrase(getPhrases().tool),
      spinnerPhrasePool: getPhrases().tool,
    }
    this._spinnerStart = Date.now()
    this.notify()
  }

  toolEnd(name: string, argSummary: string, success: boolean): void {
    // These two say their words to the person, and the next model step clears what isn't kept.
    if (success && (name === "settle" || name === "speak")) this.keepStreamedText()
    // Move tool result to completed messages (so it renders via Static)
    this._completed = [...this._completed, {
      id: `tool-${this._turnId}-${Date.now()}`,
      role: "tool" as const,
      content: "",
      toolCalls: [{ name, argSummary, success }],
    }]
    this._live = {
      ...this._live,
      loading: false,
      activeTool: null,
    }
    this.notify()
  }

  /** A passing error, such as a retry notice, goes when the turn ends. Any other is kept in the chat then. */
  setError(msg: string, passing = false): void {
    this._errorIsPassing = passing
    this._live = { ...this._live, loading: false, errorMessage: msg }
    this.notify()
  }

  setKick(): void {
    this._live = { ...this._live, loading: false, kickMessage: formatKick() }
    this.notify()
  }

  pause(): void {
    this._paused = true
    this.notify()
  }

  resume(): void {
    this._paused = false
    this.notify()
  }

  suppressInput(): void {
    this._live = { ...this._live, inputSuppressed: true }
    this.notify()
  }

  restoreInput(): void {
    this._live = { ...this._live, inputSuppressed: false }
    this.notify()
  }

  /** Moves the streaming text to completed messages, clearing it at once so it never shows twice. The caller notifies. */
  private keepStreamedText(): void {
    if (this._live.streamingText.trim()) {
      this._completed = [...this._completed, {
        id: `asst-${this._turnId}-${Date.now()}`,
        role: "assistant",
        content: this._live.streamingText.trim(),
      }]
    }
    this._live = { ...this._live, streamingText: "" }
  }

  /** Ends the turn: its streamed text, and the error it ended with, become completed messages. */
  commitAssistantMessage(): void {
    this.keepStreamedText()
    if (this._live.errorMessage && !this._errorIsPassing) {
      this._completed = [...this._completed, { id: `error-${this._turnId}-${Date.now()}`, role: "error", content: this._live.errorMessage }]
    }
    this._live = {
      ...this._live,
      loading: false,
      activeTool: null,
      errorMessage: null,
      kickMessage: null,
    }
    this.notify()
  }

  /** Add a user message to completed (for display) AND input history */
  addUserMessage(text: string): void {
    if (this._completed.length === 0) {
      this._headerShown = false
    }
    this._completed = [...this._completed, {
      id: `user-${Date.now()}`,
      role: "user",
      content: text,
    }]
    this._inputHistory.push(text)
    this.notify()
  }

  /** Add text to input history only (no completed message, no notify). Used by ESC-to-clear. */
  addToHistoryOnly(text: string): void {
    this._inputHistory.push(text)
  }

  /** Seed input history from previous session messages (display only, no rendering) */
  seedHistory(texts: string[]): void {
    this._inputHistory.push(...texts)
  }

  /** Push previous session exchanges as normal user/assistant messages (for resume display) */
  addResumeMessages(exchanges: Array<{ role: "user" | "assistant"; content: string }>): void {
    if (exchanges.length === 0) {
      this.notify()
      return
    }
    const msgs: CompletedMessage[] = exchanges.map((ex, i) => ({
      id: `resume-${i}`,
      role: ex.role,
      content: ex.content,
    }))
    this._completed = [...msgs, ...this._completed]
    this.notify()
  }

  // ─── Queued input display ────────────────────────────────────────

  enqueueInput(text: string): void {
    this._queuedInputs.push(text)
    this.notify()
  }

  dequeueInput(text: string): void {
    const idx = this._queuedInputs.indexOf(text)
    if (idx !== -1) {
      this._queuedInputs.splice(idx, 1)
    }
    this.notify()
  }

  popAllQueuedForEditing(): string[] {
    const copy = [...this._queuedInputs]
    this._queuedInputs = []
    this.notify()
    return copy
  }

  clearQueue(): void {
    this._queuedInputs = []
    this.notify()
  }
}

// ─── Callbacks factory ──────────────────────────────────────────────

export function createTuiCallbacks(store: TuiStore): ChannelCallbacks & { flushMarkdown(): void } {
  emitNervesEvent({
    component: "senses",
    event: "senses.tui_callbacks_created",
    message: "TUI callbacks created",
    meta: {},
  })

  return {
    settleOutputMode: "retractable_buffer",
    onModelStart: () => { store.modelStart() },
    onModelStreamStart: () => {},
    onClearText: () => { store.clearText() },
    onTextChunk: (text: string) => { store.appendText(text) },
    onReasoningChunk: () => {},
    onToolStart: (name: string, args: Record<string, string>) => { store.toolStart(name, args) },
    onToolEnd: (name: string, argSummary: string, success: boolean) => { store.toolEnd(name, argSummary, success) },
    onError: (error: Error, severity: "transient" | "terminal") => {
      if (severity === "terminal") store.setError(formatError(error))
      else store.setError(error.message, true)
    },
    onKick: () => { store.setKick() },
    flushMarkdown: () => { store.commitAssistantMessage() },
  }
}
