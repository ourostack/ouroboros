/** Starts the notes in a tool message, so that shortening the result can leave them whole. */
const NOTES_START = "\n\n[about this call] "
const LONGEST_NOTE = 1_000
/** What a cut through an emoji leaves at the end, which isn't valid text and would be sent again with every later request. */
const HALF_A_CHARACTER = /[\uD800-\uDBFF]$/
/** Room for a note and the engine's own line about the step budget after it. */
const LONGEST_NOTES = 2_000

/** A tool message split into its result and the notes after it, which are empty when there are none. */
export function splitResultNotes(message: string): { result: string; notes: string } {
  const start = message.lastIndexOf(NOTES_START)
  // A result can hold the same words by chance; what follows them is then as long as anything else.
  if (start === -1 || message.length - start > LONGEST_NOTES) return { result: message, notes: "" }
  return { result: message.slice(0, start), notes: message.slice(start) }
}

export interface ResultNotes {
  /** Goes into the call's `ToolContext` as `attachResultNote`. */
  attach: (note: string) => void
  /** The call's context with `attach` in it. A call made without a context stays without one, and gets no notes. */
  into<C extends object | undefined>(context: C): C
  /** The result as the agent reads it: the notes come after it, and a result without notes stays exactly as it is. */
  after(result: string): string
}

/**
 * Collects the product's notes on one tool call for whoever writes the agent's message about it. They stay out of the result
 * itself, because other code parses, measures, checks and delivers that.
 */
export function collectResultNotes(): ResultNotes {
  const notes: string[] = []
  const attach = (note: string): void => { notes.push(note.length > LONGEST_NOTE ? `${note.slice(0, LONGEST_NOTE).replace(HALF_A_CHARACTER, "")}…` : note) }
  return {
    attach,
    into: (context) => context ? { ...context, attachResultNote: attach } : context,
    after: (result) => notes.length === 0 ? result : `${result.trim() ? result : "(no output)"}${NOTES_START}${notes.join("\n\n")}`,
  }
}
