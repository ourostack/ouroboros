import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { describe, expect, it } from "vitest"
import { foldHeldNotices, handoffWordsForMessage, isCriticalNoticeKey, OWNER_CHAT_HANDOFF_MS, ownerChatHandedOff, readHeldNotices, readReleasedKeys, recordReleasedKeys, writeHeldNotices } from "../../senses/telegram-handoff"

const at = Date.parse("2026-03-04T10:00:00.000Z")
const event = (role: string, content: string, observedAt: string | null = new Date(at).toISOString(), recordedAt = new Date(at).toISOString()) => ({
  id: "e", sequence: 1, role, content, name: null, toolCallId: null, toolCalls: [], attachments: [],
  time: { authoredAt: null, authoredAtSource: "unknown", observedAt, observedAtSource: "ingest", recordedAt, recordedAtSource: "save" },
  relations: { replyToEventId: null, threadRootEventId: null, references: [], toolCallId: null, supersedesEventId: null, redactsEventId: null },
  provenance: { captureKind: "live", legacyVersion: null, sourceMessageIndex: null },
}) as any

describe("ownerChatHandedOff", () => {
  it("is on within the window after the owner hands the chat over, and off after it", () => {
    const events = [event("user", "hi there! I’m going to hand you to my neighbor, Sam."), event("user", "i want a soup recipe")]
    expect(ownerChatHandedOff(events, at + 60_000)).toBe(true)
    expect(ownerChatHandedOff(events, at + OWNER_CHAT_HANDOFF_MS)).toBe(false)
    expect(ownerChatHandedOff([event("user", "say hi to her!", null)], at + 60_000)).toBe(true)
    expect(ownerChatHandedOff([event("user", "passing you over to Sam")], at + 60_000)).toBe(true)
    expect(ownerChatHandedOff([event("user", "handing you off to Sam")], at + 60_000)).toBe(true)
  })

  it("stays on while the handed-off conversation keeps going, and goes off two hours after its last message", () => {
    const later = new Date(at + OWNER_CHAT_HANDOFF_MS).toISOString()
    const events = [event("user", "say hi to her!"), event("assistant", "Hi Sam!", later), event("user", "what goes with lentils?", later)]
    expect(ownerChatHandedOff(events, at + OWNER_CHAT_HANDOFF_MS + 60_000)).toBe(true)
    expect(ownerChatHandedOff(events, at + 2 * OWNER_CHAT_HANDOFF_MS)).toBe(false)
    expect(ownerChatHandedOff([event("user", "say hi to her!", null, "not a date")], at)).toBe(false)
  })

  it("is off with no handoff, or when only the Butler said the words", () => {
    expect(ownerChatHandedOff([], at)).toBe(false)
    expect(ownerChatHandedOff([event("user", "what's up?"), event("assistant", "I'll hand you to Ari")], at)).toBe(false)
  })
})

describe("handoffWordsForMessage", () => {
  const words = "I'm passing you over to my neighbor, Sam. Ask what they want to cook."
  it("gives the owner's own words for the handoff message itself and for what the other person says next", () => {
    expect(handoffWordsForMessage(words, [], at)).toBe(words)
    expect(handoffWordsForMessage("a soup recipe", [event("user", words), event("assistant", "Hi Sam!")], at + 60_000)).toBe(words)
  })

  it("gives nothing once the handoff has lapsed, or when there was none", () => {
    expect(handoffWordsForMessage("morning", [event("user", words)], at + OWNER_CHAT_HANDOFF_MS)).toBeNull()
    expect(handoffWordsForMessage("morning", [event("user", "what's up?")], at)).toBeNull()
  })
})

describe("held notices", () => {
  it("round-trips, and reads a missing or malformed file as empty", () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "held-notices-"))
    const file = path.join(dir, "telegram", "held.json")
    expect(readHeldNotices(file)).toEqual([])
    writeHeldNotices(file, [{ key: "k", text: "t" }])
    expect(readHeldNotices(file)).toEqual([{ key: "k", text: "t" }])
    fs.writeFileSync(file, JSON.stringify([{ key: "k" }, null, { key: "a", text: "b" }]))
    expect(readHeldNotices(file)).toEqual([{ key: "a", text: "b" }])
    fs.writeFileSync(file, JSON.stringify({ not: "a list" }))
    expect(readHeldNotices(file)).toEqual([])
  })
})

describe("notice keys", () => {
  it("treats only failures of the array, disks and parity as critical", () => {
    expect(isCriticalNoticeKey('external-event:["sanctuary-health","disk:Disk:1:smart",2]')).toBe(true)
    expect(isCriticalNoticeKey('external-event:["sanctuary-health","parity:stale-or-failed",1]')).toBe(true)
    expect(isCriticalNoticeKey("owner-notice:disk:array:state")).toBe(true)
    expect(isCriticalNoticeKey('external-event:["sanctuary-health","endpoint:https://media/",1]')).toBe(false)
  })

  it("folds several held notices into one message and leaves a single one alone", () => {
    const one = { key: "a", text: "A." }
    expect(foldHeldNotices([one])).toBe(one)
    const folded = foldHeldNotices([one, { key: "b", text: "B." }])
    expect(folded.text).toBe("Earlier:\n- A.\n- B.")
    expect(folded.key).toMatch(/^held-batch:[0-9a-f]{32}$/u)
  })

  it("remembers keys newest last with where each went, capped at 500, and reads a missing or corrupt file as empty", () => {
    const file = path.join(fs.mkdtempSync(path.join(os.tmpdir(), "released-keys-")), "telegram", "released-held-keys.json")
    expect([...readReleasedKeys(file)]).toEqual([])
    recordReleasedKeys(file, ["a", "b"], "Maple")
    recordReleasedKeys(file, ["a", "c"], "Rowan")
    expect([...readReleasedKeys(file)]).toEqual([["b", "Maple"], ["a", "Rowan"], ["c", "Rowan"]])
    recordReleasedKeys(file, Array.from({ length: 600 }, (_, index) => `k${index}`), "Maple")
    const kept = [...readReleasedKeys(file)]
    expect(kept).toHaveLength(500)
    expect(kept.at(-1)).toEqual(["k599", "Maple"])
    fs.writeFileSync(file, JSON.stringify({ not: "a list" }))
    expect([...readReleasedKeys(file)]).toEqual([])
    // Entries saved before the destination was recorded are plain keys, and stay so when the file is written again.
    fs.writeFileSync(file, JSON.stringify(["old", 7, null, { key: "no destination" }]))
    recordReleasedKeys(file, ["new"], "Maple")
    expect([...readReleasedKeys(file)]).toEqual([["old", null], ["new", "Maple"]])
    fs.writeFileSync(file, "{broken")
    expect([...readReleasedKeys(file)]).toEqual([])
  })
})
