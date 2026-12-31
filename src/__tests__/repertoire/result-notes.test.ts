import { describe, expect, it } from "vitest"

import { collectResultNotes } from "../../repertoire/result-notes"

describe("notes on a tool's result", () => {
  it("go after the result, which stays exactly as it is without any", () => {
    const notes = collectResultNotes()
    expect(notes.after(" as it was\n")).toBe(" as it was\n")
    expect(notes.after("")).toBe("")
    notes.attach("The release owns it.")
    expect(notes.after("ok")).toBe("ok\n\nThe release owns it.")
    expect(notes.after("")).toBe("(no output)\n\nThe release owns it.")
  })
})
