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
    after: (result) => notes.length === 0 ? result : [result.trim() ? result : "(no output)", ...notes].join("\n\n"),
  }
}
