import * as fs from "node:fs"
import os from "node:os"
import * as path from "node:path"
import sharp from "sharp"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import { storeDownloadedAttachment } from "../../../heart/attachments/downloaded-store"
import { MAX_VLM_IMAGE_BYTES, normalizeImageForVision } from "../../../heart/attachments/image-normalize"
import { attachmentTurnLines } from "../../../heart/attachments/understand"
import * as optionalPackages from "../../../heart/optional-packages"
import type { ProviderRuntime } from "../../../heart/core"

const { streamTurn } = vi.hoisted(() => ({ streamTurn: vi.fn<ProviderRuntime["streamTurn"]>() }))
vi.mock("../../../heart/core", () => ({
  getProviderRuntime: async () => ({ id: "github-copilot", model: "gpt-6.1-sol", resetTurnState: vi.fn(), streamTurn }),
}))

let agentRoot: string
const agentName = "test"

beforeEach(() => {
  vi.spyOn(os, "platform").mockReturnValue("linux")
  agentRoot = fs.mkdtempSync(path.join(os.tmpdir(), "linux-photos-"))
  streamTurn.mockResolvedValue({ content: "four colors", toolCalls: [], outputItems: [] })
})

afterEach(() => {
  vi.restoreAllMocks()
  streamTurn.mockClear()
  fs.rmSync(agentRoot, { recursive: true, force: true })
})

// The HEIC was made with heif-enc --cut-tiles 128 --rotate-cw 90 from a 360x220
// grid: red and green above blue and yellow. The grid was renumbered to item 8
// and tile 2 made visible, so the first image isn't the primary. The JPEG has the same corners.
async function largeJpeg(): Promise<Buffer> {
  const width = 3600
  const height = 2200
  const pixels = Buffer.alloc(width * height * 3)
  let seed = 1
  for (let index = 0; index < pixels.length; index += 3) {
    seed = (1664525 * seed + 1013904223) >>> 0
    pixels.writeUIntBE(seed >>> 8, index, 3)
  }
  const corner = (left: number, top: number, background: string) => ({
    left, top, input: { create: { width: 240, height: 240, channels: 3 as const, background } },
  })
  const bytes = await sharp(pixels, { raw: { width, height, channels: 3 } })
    .composite([corner(0, 0, "red"), corner(3360, 0, "lime"), corner(0, 1960, "blue"), corner(3360, 1960, "yellow")])
    .withMetadata({ orientation: 6 }).jpeg({ quality: 95 }).toBuffer()
  expect(bytes.length).toBeGreaterThan(MAX_VLM_IMAGE_BYTES)
  return bytes
}

async function receive(buffer: Buffer, mimeType: string, displayName = `photo.${mimeType.split("/")[1]}`) {
  const record = await storeDownloadedAttachment({
    agentRoot, agentName, source: "telegram", sourceId: "photo",
    displayName, mimeType, buffer,
  })
  const lines = await attachmentTurnLines([record], { agentRoot, agentName, timeoutMs: 1000 })
  expect(fs.readFileSync(record.sourceData.localPath).equals(buffer)).toBe(true)
  return lines
}

describe("Linux photo attachments", () => {
  it.each([
    { mime: "image/heic", input: () => fs.readFileSync(path.join(import.meta.dirname, "corners.heic")), width: 220, height: 360 },
    { mime: "image/jpeg", name: "phone.HEIC", input: () => fs.readFileSync(path.join(import.meta.dirname, "corners.heic")), width: 220, height: 360 },
    { mime: "image/png", name: "phone.HEIC", input: () => fs.readFileSync(path.join(import.meta.dirname, "corners.heic")), width: 220, height: 360 },
    { mime: "image/jpeg", input: largeJpeg, width: 1877, height: 3072 },
  ])("sends the whole upright primary photo as JPEG within the byte budget ($mime, case %#)", async ({ mime, name, input, width, height }) => {
    const lines = await receive(await input(), mime, name)
    expect(lines).toContain("[image description: four colors]")
    const content = streamTurn.mock.calls[0][0].messages[0].content
    const image = Array.isArray(content) && content.find(part => part.type === "image_url")
    if (!image || image.type !== "image_url") throw new Error("Missing image in provider request")
    const [prefix, encoded] = image.image_url.url.split(",")
    expect(prefix).toBe("data:image/jpeg;base64")
    const jpeg = Buffer.from(encoded, "base64")
    expect(jpeg.length).toBeLessThanOrEqual(MAX_VLM_IMAGE_BYTES)
    expect((await sharp(jpeg).metadata()).format).toBe("jpeg")
    const { data, info } = await sharp(jpeg).raw().toBuffer({ resolveWithObject: true })
    expect(info).toMatchObject({ width, height, channels: 3 })
    const rgb = (x: number, y: number) => {
      const start = (y * width + x) * 3
      return [...data.subarray(start, start + 3)].map(value => value > 128 ? 1 : 0)
    }
    expect([rgb(16, 16), rgb(width - 17, 16), rgb(16, height - 17), rgb(width - 17, height - 17)])
      .toEqual([[0, 0, 1], [1, 0, 0], [1, 1, 0], [0, 1, 0]])
  })

  it("recognizes an iPhone photo sent as a generic file", async () => {
    const lines = await receive(fs.readFileSync(path.join(import.meta.dirname, "corners.heic")), "application/octet-stream", "photo.HEIC")
    expect(lines).toContain("[image description: four colors]")
  })

  it.each([
    { problem: "unreadable header", buffer: Buffer.from("broken photo"), reason: /unsupported/ },
    { problem: "missing tiles", buffer: fs.readFileSync(path.join(import.meta.dirname, "corners.heic")).subarray(0, 950), reason: /HEIC.*damaged/ },
    { problem: "last tile cut short", buffer: fs.readFileSync(path.join(import.meta.dirname, "corners.heic")).subarray(0, -1), reason: /HEIC.*damaged/ },
  ])("explains $problem without sending the file to the provider", async ({ buffer, reason }) => {
    const lines = await receive(buffer, "image/heic")
    expect(lines.at(-1)).toMatch(/photo\.heic.*could not.*(?:damaged|unsupported).*JPEG or PNG/i)
    expect(lines.at(-1)).toMatch(reason)
    expect(streamTurn).not.toHaveBeenCalled()
  })

  it("distinguishes a missing local codec from a damaged original", async () => {
    vi.doMock("sharp", () => { throw new Error("platform module unavailable") })
    try {
      const lines = await receive(fs.readFileSync(path.join(import.meta.dirname, "corners.heic")), "image/heic")
      expect(lines.at(-1)).toMatch(/could not load.*converter.*reinstall/i)
      const jpeg = await sharp({ create: { width: 16, height: 16, channels: 3, background: "blue" } }).jpeg().toBuffer()
      expect((await receive(jpeg, "image/jpeg")).at(-1)).toMatch(/could not load.*converter.*reinstall/i)
      expect(streamTurn).not.toHaveBeenCalled()
    } finally {
      vi.doUnmock("sharp")
    }
  })

  it("keeps small JPEGs usable on lean installs but never relabels HEIC or sends a cut-off JPEG", async () => {
    const jpeg = await sharp({ create: { width: 32, height: 16, channels: 3, background: "red" } }).jpeg().toBuffer()
    vi.doMock("sharp", () => { throw new Error("Cannot find module 'sharp'") })
    try {
      // Vitest wraps the loader error, so simulate Node's missing-package classification.
      vi.spyOn(optionalPackages, "missingOptionalPackage").mockReturnValue("sharp")
      expect(await receive(jpeg, "image/jpeg")).toContain("[image description: four colors]")
      expect((await receive(jpeg.subarray(0, -8), "image/jpeg")).at(-1)).toMatch(/damaged.*JPEG or PNG/)
      // APP1 can contain another complete JPEG whose end marker is not the main picture's.
      const app1 = Buffer.from([0xff, 0xe1, 0, 0, 0x45, 0x78, 0x69, 0x66, 0, 0])
      app1.writeUInt16BE(jpeg.length + app1.length - 2, 2)
      const withThumbnail = Buffer.concat([jpeg.subarray(0, 2), app1, jpeg, jpeg.subarray(2)])
      expect((await receive(withThumbnail.subarray(0, -8), "image/jpeg")).at(-1)).toMatch(/damaged.*JPEG or PNG/)
      expect((await receive(withThumbnail.subarray(0, 2 + app1.length + jpeg.length), "image/jpeg")).at(-1)).toMatch(/damaged.*JPEG or PNG/)
      const padded = Buffer.concat([withThumbnail.subarray(0, 2), Buffer.from([0xff]), withThumbnail.subarray(2)])
      expect(await receive(padded, "image/jpeg")).toContain("[image description: four colors]")
      withThumbnail.writeUInt16BE(0, 4)
      expect((await receive(withThumbnail, "image/jpeg")).at(-1)).toMatch(/damaged.*JPEG or PNG/)
      const heic = fs.readFileSync(path.join(import.meta.dirname, "corners.heic"))
      expect((await receive(heic, "image/jpeg")).at(-1)).toMatch(/reinstall.*optional/i)
      expect(streamTurn).toHaveBeenCalledTimes(2)
    } finally {
      vi.doUnmock("sharp")
    }
  })

  it.each(["heif_context_read_from_memory", "heif_js_context_get_primary_image_handle"] as const)(
    "does not try a different picture when libheif rejects the file at %s", async (operation) => {
      const { default: heif } = await import("libheif-js/wasm-bundle")
      const context = heif.heif_context_alloc()
      try {
        const error = heif.heif_context_read_from_memory(context, Buffer.from("invalid"))
        vi.spyOn(heif, operation).mockReturnValueOnce(error)
        const lines = await receive(fs.readFileSync(path.join(import.meta.dirname, "corners.heic")), "image/heic")
        expect(lines.at(-1)).toMatch(/HEIC.*damaged/)
        expect(streamTurn).not.toHaveBeenCalled()
      } finally {
        heif.heif_context_free(context)
      }
    },
  )

  it("passes a small JPEG through unchanged but rejects it if its pixel data is cut short", async () => {
    const jpeg = await sharp({ create: { width: 128, height: 128, channels: 3, background: "red" } }).jpeg().toBuffer()
    expect(await receive(jpeg, "image/jpeg")).toContain("[image description: four colors]")
    const content = streamTurn.mock.calls[0][0].messages[0].content
    expect(content).toContainEqual({ type: "image_url", image_url: { url: `data:image/jpeg;base64,${jpeg.toString("base64")}` } })
    const lines = await receive(jpeg.subarray(0, -8), "image/jpeg")
    expect(lines.at(-1)).toMatch(/damaged.*JPEG or PNG/)
    expect(streamTurn).toHaveBeenCalledOnce()
  })

  it("retains transparency and honors a smaller requested edge", async () => {
    const buffer = await sharp({ create: { width: 64, height: 32, channels: 4, background: "transparent" } }).png().toBuffer()
    const attachment = await storeDownloadedAttachment({
      agentRoot, agentName, source: "teams", sourceId: "transparent", displayName: "transparent.png", mimeType: "image/png", buffer,
    })
    const result = await normalizeImageForVision({
      agentRoot, agentName, attachment, sourcePath: attachment.sourceData.localPath, maxEdge: 32,
    })
    expect(await sharp(result.path).metadata()).toMatchObject({ format: "png", width: 32, height: 16, hasAlpha: true })
  })
})
