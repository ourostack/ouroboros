import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest"
import { emitNervesEvent } from "../../../nerves/runtime"
import { readRecentAttachments } from "../../../heart/attachments/store"
import { materializeAttachment } from "../../../heart/attachments/materialize"

const testState = vi.hoisted(() => ({
  agentRoot: "",
}))

vi.mock("../../../heart/identity", async () => {
  const actual = await vi.importActual<typeof import("../../../heart/identity")>("../../../heart/identity")
  return {
    ...actual,
    getAgentName: vi.fn(() => "testagent"),
    getAgentRoot: vi.fn(() => testState.agentRoot),
  }
})

vi.mock("fs/promises", async () => {
  const actual = await vi.importActual<typeof import("fs/promises")>("fs/promises")
  return {
    ...actual,
    readFile: vi.fn(),
  }
})

vi.mock("../../../heart/attachments/materialize", async () => {
  const actual = await vi.importActual<typeof import("../../../heart/attachments/materialize")>("../../../heart/attachments/materialize")
  return {
    ...actual,
    materializeAttachment: vi.fn(),
  }
})

const tempDirs: string[] = []

function makeAgentRoot(): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "cli-image-paste-"))
  tempDirs.push(dir)
  testState.agentRoot = dir
  return dir
}

describe("Content block assembly", () => {
  beforeEach(() => {
    vi.resetModules()
    makeAgentRoot()
    emitNervesEvent({
      component: "senses",
      event: "senses.content_block_assembly_test_start",
      message: "Content block assembly test started",
      meta: {},
    })
  })

  afterEach(() => {
    for (const dir of tempDirs.splice(0)) {
      fs.rmSync(dir, { recursive: true, force: true })
    }
  })

  describe("resolveImageContent integration", () => {
    it.each(["darwin", "linux"] as const)("on %s shows conversion failure instead of sending the original iPhone photo or oversized JPEG", async (osName) => {
      const { default: nodeOs } = await import("node:os")
      const platform = vi.spyOn(nodeOs, "platform").mockReturnValue(osName)
      try {
        const fs = await import("fs/promises")
        vi.mocked(fs.readFile).mockResolvedValueOnce(Buffer.from("broken")).mockResolvedValueOnce(Buffer.alloc(5 * 1024 * 1024 + 1))
        vi.mocked(materializeAttachment).mockRejectedValueOnce(new Error("missing tiles")).mockRejectedValueOnce(new Error("damaged JPEG"))
        const { processSubmitInput, resolveImageContent } = await import("../../../senses/cli/image-paste")
        const { text, images } = processSubmitInput("/tmp/phone.HEIC /tmp/large.jpg compare")
        const parts = await resolveImageContent(text, images)
        expect(parts).toHaveLength(1)
        const notice = parts[0].type === "text" && parts[0].text
        expect(notice).toContain("missing tiles")
        expect(notice).toContain("damaged JPEG")
      } finally {
        platform.mockRestore()
      }
    })

    it("produces image_url + text content parts for a single image", async () => {
      const fs = await import("fs/promises")
      vi.mocked(fs.readFile).mockResolvedValue(Buffer.from("fake-png-data"))
      const { resolveImageContent } = await import("../../../senses/cli/image-paste")

      const images = new Map([[1, "/Users/foo/screenshot.png"]])
      const result = await resolveImageContent("[Image #1] describe this", images)

      expect(result).toHaveLength(2)
      expect(result[0].type).toBe("image_url")
      expect(result[1]).toEqual(
        expect.objectContaining({
          type: "text",
          text: expect.stringContaining("[Image #1] describe this"),
        }),
      )
      expect(result[1].type === "text" ? result[1].text : "").toContain("[attachments]")
    })

    it("produces multiple image_url parts for multiple images", async () => {
      const fs = await import("fs/promises")
      vi.mocked(fs.readFile).mockResolvedValue(Buffer.from("fake-data"))
      vi.mocked(materializeAttachment).mockResolvedValue({
        attachmentId: "attachment:cli-local-file:test", variant: "vision_safe", path: "/tmp/test.jpg", displayName: "test.jpg",
      })
      const { resolveImageContent } = await import("../../../senses/cli/image-paste")

      const images = new Map([
        [1, "/Users/foo/a.png"],
        [2, "/Users/foo/b.jpg"],
      ])
      const result = await resolveImageContent("[Image #1] and [Image #2]", images)

      expect(result).toHaveLength(3) // 2 images + 1 text
      expect(result[0].type).toBe("image_url")
      expect(result[1].type).toBe("image_url")
      expect(result[2]).toEqual(
        expect.objectContaining({
          type: "text",
          text: expect.stringContaining("[Image #1] and [Image #2]"),
        }),
      )
      expect(result[2].type === "text" ? result[2].text : "").toContain("[attachments]")
    })

    it("returns text-only when images map is empty (no image paste)", async () => {
      const { resolveImageContent } = await import("../../../senses/cli/image-paste")
      const result = await resolveImageContent("hello world", new Map())
      expect(result).toEqual([{ type: "text", text: "hello world" }])
    })

    it("clears stale images: resolving with empty map after a previous non-empty map", async () => {
      const fs = await import("fs/promises")
      vi.mocked(fs.readFile).mockResolvedValue(Buffer.from("fake-data"))
      const { resolveImageContent } = await import("../../../senses/cli/image-paste")

      // First turn: has images
      const images1 = new Map([[1, "/Users/foo/a.png"]])
      const result1 = await resolveImageContent("[Image #1]", images1)
      expect(result1).toHaveLength(2)

      // Second turn: no images (map cleared per-message)
      const result2 = await resolveImageContent("just text", new Map())
      expect(result2).toEqual([{ type: "text", text: "just text" }])
    })

    it("skips images that fail to read and returns text-only", async () => {
      const fs = await import("fs/promises")
      vi.mocked(fs.readFile).mockRejectedValue(new Error("ENOENT"))
      const { resolveImageContent } = await import("../../../senses/cli/image-paste")

      const images = new Map([[1, "/Users/foo/missing.png"]])
      const result = await resolveImageContent("[Image #1] describe", images)
      expect(result).toEqual([{ type: "text", text: "[Image #1] describe" }])
    })

    it("end-to-end: processSubmitInput -> resolveImageContent", async () => {
      const fs = await import("fs/promises")
      vi.mocked(fs.readFile).mockResolvedValue(Buffer.from("png-bytes"))
      const { processSubmitInput, resolveImageContent } = await import("../../../senses/cli/image-paste")

      // Simulate user drag-drop input
      const input = "/Users/foo/Screenshot\\ 2026.png check this"
      const { text, images } = processSubmitInput(input)
      expect(text).toBe("[Image #1] check this")
      expect(images.size).toBe(1)

      // Resolve into content parts
      const parts = await resolveImageContent(text, images)
      expect(parts).toHaveLength(2)
      expect(parts[0].type).toBe("image_url")
      if (parts[0].type === "image_url") {
        expect(parts[0].image_url.url).toContain("data:image/png;base64,")
      }
      expect(parts[1]).toEqual(
        expect.objectContaining({
          type: "text",
          text: expect.stringContaining("[Image #1] check this"),
        }),
      )
      expect(parts[1].type === "text" ? parts[1].text : "").toContain("[attachments]")
    })

    it("registers shared attachments and appends the attachment block to text", async () => {
      const fs = await import("fs/promises")
      vi.mocked(fs.readFile).mockResolvedValue(Buffer.from("png-bytes"))
      vi.mocked(materializeAttachment).mockResolvedValue({
        attachmentId: "attachment:cli-local-file:test",
        variant: "vision_safe",
        path: "/tmp/normalized.png",
        displayName: "screenshot.png",
        mimeType: "image/png",
        byteCount: 9,
      })
      const { resolveImageContent } = await import("../../../senses/cli/image-paste")

      const parts = await resolveImageContent("[Image #1] check this", new Map([[1, "/Users/foo/screenshot.png"]]))
      const textPart = parts.find((part) => part.type === "text")
      const attachments = readRecentAttachments("testagent", testState.agentRoot)

      expect(textPart).toEqual(
        expect.objectContaining({
          type: "text",
          text: expect.stringContaining("[attachments]"),
        }),
      )
      expect(textPart?.type === "text" ? textPart.text : "").toContain("attachment:cli-local-file:")
      expect(attachments).toHaveLength(1)
      expect(attachments[0]?.id).toContain("attachment:cli-local-file:")
    })
  })
})
