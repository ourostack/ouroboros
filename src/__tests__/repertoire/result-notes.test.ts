import { describe, expect, it } from "vitest"

import { collectResultNotes, splitResultNotes } from "../../repertoire/result-notes"

describe("notes on a tool's result", () => {
  it("go after the result, which stays exactly as it is without any", () => {
    const notes = collectResultNotes()
    expect(notes.after(" as it was\n")).toBe(" as it was\n")
    expect(notes.after("")).toBe("")
    notes.attach("The release owns it.")
    expect(notes.after("ok")).toBe("ok\n\n[about this call] The release owns it.")
    expect(notes.after("")).toBe("(no output)\n\n[about this call] The release owns it.")
    notes.attach("It is old.")
    expect(notes.after("ok")).toBe("ok\n\n[about this call] The release owns it.\n\nIt is old.")
  })

  it("are collected through the call's context, and a call made without one stays without one", () => {
    const notes = collectResultNotes()
    expect(notes.into(undefined)).toBeUndefined()
    const context: { agentName: string; attachResultNote?: (note: string) => void } = { agentName: "helper" }
    const given = notes.into(context)
    expect(given.agentName).toBe("helper")
    given.attachResultNote!("The release owns it.")
    expect(notes.after("ok")).toBe("ok\n\n[about this call] The release owns it.")
    expect(context).toEqual({ agentName: "helper" })
  })

  it("are cut at a thousand characters each", () => {
    const notes = collectResultNotes()
    notes.attach("n".repeat(1_001))
    expect(notes.after("ok")).toBe(`ok\n\n[about this call] ${"n".repeat(1_000)}…`)
  })

  it("are never cut through the middle of an emoji", () => {
    const notes = collectResultNotes()
    notes.attach(`${"n".repeat(999)}🎬 and more`)
    expect(notes.after("ok")).toBe(`ok\n\n[about this call] ${"n".repeat(999)}…`)
    const whole = collectResultNotes()
    whole.attach(`${"n".repeat(998)}🎬`)
    expect(whole.after("ok")).toBe(`ok\n\n[about this call] ${"n".repeat(998)}🎬`)
  })

  it("can be told apart from the result again, unless what follows is too long to be notes", () => {
    const notes = collectResultNotes()
    notes.attach("The release owns it.")
    expect(splitResultNotes(notes.after("ok"))).toEqual({ result: "ok", notes: "\n\n[about this call] The release owns it." })
    expect(splitResultNotes("ok")).toEqual({ result: "ok", notes: "" })
    const printed = notes.after("ok") + "x".repeat(5_000)
    expect(splitResultNotes(printed)).toEqual({ result: printed, notes: "" })
  })
})
