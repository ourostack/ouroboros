/** Starts the notes in a tool message, so that shortening the result can leave them whole. */
const NOTES_START = "\n\n[about this call] "
const LONGEST_KEPT = 4_000

/** A tool message split into its result and the notes after it, which are empty when there are none. */
export function splitResultNotes(message: string): { result: string; notes: string } {
  const start = message.lastIndexOf(NOTES_START)
  // A result can hold the same words by chance; what follows them is then as long as anything else.
  if (start === -1 || message.length - start > LONGEST_KEPT) return { result: message, notes: "" }
  return { result: message.slice(0, start), notes: message.slice(start) }
}

export interface ResultNotes {
  /** Goes into the call's `ToolContext` as `attachResultNote`. */
  attach: (note: string) => void
  /** The result as the agent reads it: the notes come after it, and a result without notes stays exactly as it is. */
  after(result: string): string
}

/**
 * Collects the product's notes on one tool call for whoever writes the agent's message about it. They stay out of the result
 * itself, because other code parses, measures, checks and delivers that.
 */
export function collectResultNotes(): ResultNotes {
  const notes: string[] = []
  return {
    attach: (note) => { notes.push(note) },
    after: (result) => notes.length === 0 ? result : `${result.trim() ? result : "(no output)"}${NOTES_START}${notes.join("\n\n")}`,
  }
}
