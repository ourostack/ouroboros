import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import type OpenAI from "openai"

vi.mock("../../heart/config", async (original) => ({
  ...(await original<typeof import("../../heart/config")>()),
  getContextConfig: () => ({ maxTokens: 1_000_000, contextMargin: 20 }),
}))

import { SAVED_IMAGE_MAX_CHARS, imageIdentity, leaveOldImages } from "../../heart/saved-images"
import { loadSession, postTurnPersist, postTurnTrim } from "../../mind/context"

type Message = OpenAI.ChatCompletionMessageParam

const picture = (n: number, chars = 1_000_000) => ({
  type: "image_url" as const,
  image_url: { url: `data:image/jpeg;base64,${String(n).padStart(8, "0")}${"A".repeat(chars)}` },
})
const looked = (n: number): Message[] => [
  { role: "user", content: [{ type: "text", text: `screenshot ${n}` }, picture(n)] },
  { role: "assistant", content: `saw ${n}` },
]
const images = (messages: Message[]) => messages.flatMap((message) => (Array.isArray(message.content) ? message.content : []))
  .filter((part) => part.type === "image_url").length

describe("images in a saved conversation", () => {
  let dir: string
  let file: string
  beforeEach(() => {
    dir = fs.mkdtempSync(path.join(os.tmpdir(), "saved-images-"))
    file = path.join(dir, "dialog.json")
  })
  afterEach(() => fs.rmSync(dir, { recursive: true, force: true }))
  const save = (messages: Message[]) => postTurnPersist(file, postTurnTrim(messages))

  it("stay as they are while they are within the limit", () => {
    const items = [{ content: [picture(1, 10), picture(2, 10)] }, { content: "words" }, { content: null }, { content: [null, 3] }]
    const before = JSON.stringify(items)
    expect(leaveOldImages(items)).toBe(0)
    expect(JSON.stringify(items)).toBe(before)
  })

  it("leave oldest first until half the limit is left, and the newest stays whatever its size", () => {
    const items = [1, 2, 3, 4, 5, 6].map((n) => ({ content: [{ type: "text", text: `${n}` }, picture(n, 100)] as Record<string, unknown>[] }))
    expect(leaveOldImages(items, 5 * JSON.stringify(picture(1, 100)).length)).toBe(4)
    expect(items.map((item) => item.content[1]!.type)).toEqual(["text", "text", "text", "text", "image_url", "image_url"])
    expect(items.map((item) => item.content[0]!.text)).toEqual(["1", "2", "3", "4", "5", "6"])
    expect(leaveOldImages([{ content: [picture(5, 100)] }], 10)).toBe(0)
  })

  it("can be told apart, and from words, once they have left", () => {
    const [a, b] = [picture(1, 100), picture(2, 100)]
    const parts: Record<string, unknown>[] = [{ ...a }, { ...b }]
    leaveOldImages([{ content: parts }], 10)
    expect(imageIdentity(parts[0]!)).toBe(imageIdentity(a))
    expect(imageIdentity(a)).not.toBe(imageIdentity(b))
    expect(imageIdentity({ type: "text", text: "hello" })).toBeNull()
    expect(imageIdentity({ type: "file" })).toBeNull()
  })

  it("do not make a conversation save its messages twice, whether the live copy still has them or not", () => {
    const live: Message[] = []
    for (let n = 1; n <= 9; n++) {
      live.push(...looked(n))
      const events = save(live)
      expect(events).toHaveLength(n * 2)
      expect(images(live)).toBeLessThanOrEqual(4)
    }
    const whole = Array.from({ length: 9 }, (_, i) => looked(i + 1)).flat()
    expect(save([...whole, { role: "user", content: "and now?" }])).toHaveLength(19)
    const saved = loadSession(file)!
    expect(saved.messages.map((message) => (typeof message.content === "string" ? message.content : (message.content![0] as { text: string }).text)))
      .toEqual([...Array.from({ length: 9 }, (_, i) => [`screenshot ${i + 1}`, `saw ${i + 1}`]).flat(), "and now?"])
    expect(fs.statSync(file).size).toBeLessThan(SAVED_IMAGE_MAX_CHARS + 100_000)
  })

  it("leave a file that was saved with too many, at its next save", () => {
    save([{ role: "user", content: "hello" }, { role: "assistant", content: "hi" }])
    const envelope = JSON.parse(fs.readFileSync(file, "utf8"))
    const [asked, answered] = envelope.events
    envelope.events = Array.from({ length: 30 }, (_, i) => ({
      ...(i % 2 ? answered : asked), id: `evt-${String(i + 1).padStart(6, "0")}`, sequence: i + 1,
      content: i % 2 ? `saw ${i}` : [{ type: "text", text: `screenshot ${i}` }, picture(i)],
    }))
    envelope.projection.eventIds = envelope.events.map((event: { id: string }) => event.id)
    fs.writeFileSync(file, JSON.stringify(envelope))
    const before = fs.statSync(file).size
    const session = loadSession(file)!
    const events = save([...session.messages, { role: "user", content: "next" }])
    expect(events.map((event) => event.id)).toEqual([...envelope.projection.eventIds, "evt-000031"])
    expect(before).toBeGreaterThan(15_000_000)
    expect(fs.statSync(file).size).toBeLessThan(SAVED_IMAGE_MAX_CHARS)
  })
})
