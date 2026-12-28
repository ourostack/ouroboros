import { execFile } from "node:child_process"
import * as fs from "node:fs/promises"
import os from "node:os"
import * as path from "node:path"
import type { Sharp } from "sharp"
import { emitNervesEvent } from "../../nerves/runtime"
import { writeFileAtomic } from "../atomic-file"
import { missingOptionalPackage } from "../optional-packages"
import type { AttachmentRecord } from "./types"

export const MAX_ATTACHMENT_DOWNLOAD_BYTES_IMAGE = 32 * 1024 * 1024
export const MAX_VLM_IMAGE_BYTES = 5 * 1024 * 1024

const SAFE_VLM_MIME_TYPES = new Set(["image/png", "image/jpeg", "image/webp"])
const SIZE_STEPS = [3072, 2560, 2048, 1600, 1280, 1024, 768] as const
const JPEG_QUALITIES = ["best", "90", "80", "70", "60"] as const

function hasContainerHeader(bytes: Buffer): boolean {
  return bytes.toString("latin1", 4, 8) === "ftyp"
}

/** A download header may disagree with the original attachment or its bytes. */
export function needsPhotoCheck(mimeType: string, name: string, bytes: Buffer): boolean {
  return bytes.length > MAX_VLM_IMAGE_BYTES || hasContainerHeader(bytes)
    || /^image\/(?:hei[cf]|jpe?g)\b/i.test(mimeType) || /\.(?:hei[cf]|jpe?g)$/i.test(name)
}

/** Skip length-prefixed headers, including any complete JPEG thumbnail in EXIF. */
function hasJpegScan(bytes: Buffer): boolean {
  let offset = 2 // Start of image
  while (offset + 4 <= bytes.length && bytes[offset] === 0xff) {
    const marker = bytes[offset + 1]
    if (marker === 0xff) {
      offset++ // Padding between markers
      continue
    }
    const length = bytes.readUInt16BE(offset + 2)
    if (length < 2) return false
    offset += 2 + length
    if (marker === 0xda) return bytes.indexOf(Buffer.from([0xff, 0xd9]), offset) > offset
  }
  return false
}

async function canPassThroughOnLinux(sourcePath: string, mimeType: string, name: string): Promise<boolean> {
  if (mimeType === "image/jpeg") {
    const bytes = await fs.readFile(sourcePath)
    const codec = await import("sharp").catch((error) => {
      if (missingOptionalPackage(error) === "sharp") return null
      return missingConverter(error)
    })
    if (!codec) {
      if (bytes[0] !== 0xff || bytes[1] !== 0xd8) return false
      if (!hasJpegScan(bytes)) unreadablePicture(new Error("Incomplete JPEG scan"))
      return true
    }
    const source = codec.default(bytes)
    if ((await source.metadata().catch(unreadablePicture)).format !== "jpeg") return false
    // Reading metadata alone succeeds even when the JPEG ends partway through a scan.
    await source.stats().catch(unreadablePicture)
    return true
  }
  if (/\.(?:hei[cf]|jpe?g)$/i.test(name)) return false
  const file = await fs.open(sourcePath, "r")
  try {
    // ISO BMFF files put the four-byte box type after the four-byte box size.
    const { buffer } = await file.read(Buffer.alloc(8))
    return !hasContainerHeader(buffer)
  } finally {
    await file.close()
  }
}

interface ProbeImageResult {
  hasAlpha: boolean
}

interface ProbeImageInput {
  sourcePath: string
}

interface RasterizeQuickLookInput {
  sourcePath: string
  outputDir: string
}

interface EncodeVariantInput {
  sourcePath: string
  outputDir: string
  targetFormat: "png" | "jpeg"
  maxEdge: number
  quality?: string
}

export interface NormalizeImageForVisionParams {
  attachment: AttachmentRecord
  sourcePath: string
  agentName: string
  agentRoot: string
  maxVlmBytes?: number
  maxEdge?: number
  probeImage?: (input: ProbeImageInput) => Promise<ProbeImageResult>
  rasterizeWithQuickLook?: (input: RasterizeQuickLookInput) => Promise<string>
  encodeVariant?: (input: EncodeVariantInput) => Promise<NormalizeImageForVisionResult>
}

export interface NormalizeImageForVisionResult {
  path: string
  mimeType?: string
  byteCount?: number
}

type EncodedVariant = NormalizeImageForVisionResult & { bytes?: Buffer }

function materializedOutputDir(agentRoot: string, attachmentId: string): string {
  return path.join(agentRoot, "state", "attachments", "materialized", attachmentId.replace(/[:/]/g, "_"))
}

function execFileText(file: string, args: string[]): Promise<string> {
  return new Promise((resolve, reject) => {
    execFile(file, args, (error, stdout = "", stderr = "") => {
      if (error) {
        reject(new Error(stderr.trim() || stdout.trim() || error.message))
        return
      }
      resolve(stdout)
    })
  })
}

async function defaultProbeImage(input: ProbeImageInput): Promise<ProbeImageResult> {
  const output = await execFileText("/usr/bin/sips", ["-g", "hasAlpha", input.sourcePath])
  const hasAlpha = /hasAlpha:\s+(yes|1|true)/i.test(output)
  return { hasAlpha }
}

async function defaultRasterizeWithQuickLook(input: RasterizeQuickLookInput): Promise<string> {
  await fs.mkdir(input.outputDir, { recursive: true })
  await execFileText("/usr/bin/qlmanage", ["-t", "-s", "4096", "-o", input.outputDir, input.sourcePath])
  const entries = await fs.readdir(input.outputDir)
  const candidate = entries
    .filter((entry) => entry.startsWith(path.basename(input.sourcePath, path.extname(input.sourcePath))))
    .sort()[0]
  if (!candidate) {
    throw new Error("Quick Look did not produce a rasterized image")
  }
  return path.join(input.outputDir, candidate)
}

function unreadablePicture(cause: unknown): never {
  throw new Error("Could not read the picture. It may be damaged or in an unsupported format. Ask for a new JPEG or PNG copy.", { cause })
}

function missingConverter(cause: unknown): never {
  throw new Error("Could not load the image converter on Linux. Reinstall the harness with its optional dependencies.", { cause })
}

async function decodePrimaryPhoto(buffer: Buffer) {
  const { default: heif } = await import("libheif-js/wasm-bundle").catch(missingConverter)
  const context = heif.heif_context_alloc()
  try {
    const parsed = heif.heif_context_read_from_memory(context, buffer)
    if (parsed.code !== heif.heif_error_code.heif_error_Ok) throw parsed
    const handle = heif.heif_js_context_get_primary_image_handle(context)
    if ("code" in handle) throw handle
    try {
      const decoded = heif.heif_js_decode_image2(handle, heif.heif_colorspace.heif_colorspace_RGB, heif.heif_chroma.heif_chroma_interleaved_RGBA)
      if ("code" in decoded) throw decoded
      try {
        // A failed tile can be replaced by solid color. The C warning API
        // takes the raw pointer from the pinned Emscripten binding.
        if (heif._heif_image_get_decoding_warnings(decoded.image.$$.ptr, 0, 0, 0)) {
          throw new Error("Incomplete HEIC image")
        }
        const { data, width, height, stride } = decoded.channels[0]
        const pixels = Buffer.alloc(width * height * 4)
        for (let y = 0; y < height; y++) {
          pixels.set(data.subarray(y * stride, y * stride + width * 4), y * width * 4)
        }
        return { pixels, width, height }
      } finally {
        heif.heif_image_release(decoded.image)
      }
    } finally {
      heif.heif_image_handle_release(handle)
    }
  } catch (cause) {
    throw new Error("Could not decode the HEIC photo. Image data may be missing or damaged. Ask for a new JPEG or PNG copy.", { cause })
  } finally {
    heif.heif_context_free(context)
  }
}

async function prepareLinuxImage(sourcePath: string) {
  const { default: sharp } = await import("sharp").catch(missingConverter)
  const source = sharp(sourcePath)
  const { compression, hasAlpha } = await source.metadata().catch(unreadablePicture)
  if (compression !== "hevc") return { image: source.autoOrient(), hasAlpha }

  // Prebuilt sharp can read HEIC headers but not HEVC pixels. libheif assembles
  // the tiles and applies the container rotation, so don't rotate these pixels again.
  const { pixels, width, height } = await decodePrimaryPhoto(await fs.readFile(sourcePath))
  return { image: sharp(pixels, { raw: { width, height, channels: 4 } }), hasAlpha }
}

async function defaultEncodeVariant(input: EncodeVariantInput, image?: Sharp): Promise<EncodedVariant> {
  const extension = input.targetFormat === "png" ? ".png" : ".jpg"
  const basename = path.basename(input.sourcePath, path.extname(input.sourcePath))
  const outputPath = path.join(
    input.outputDir,
    `${basename}-${input.maxEdge}-${input.targetFormat}${input.quality ? `-${input.quality}` : ""}${extension}`,
  )
  const mimeType = `image/${input.targetFormat}`
  if (image) {
    const resized = image.clone().resize(input.maxEdge, input.maxEdge, { fit: "inside", withoutEnlargement: true })
    const encoded = input.targetFormat === "png" ? resized.png()
      : resized.jpeg({ quality: input.quality === "best" ? 100 : Number(input.quality) })
    const bytes = await encoded.toBuffer().catch(unreadablePicture)
    return { path: outputPath, mimeType, byteCount: bytes.length, bytes }
  }
  await fs.mkdir(input.outputDir, { recursive: true })
  const args = [
    "-s",
    "format",
    input.targetFormat,
    ...(input.targetFormat === "jpeg" && input.quality ? ["-s", "formatOptions", input.quality] : []),
    "-Z",
    String(input.maxEdge),
    input.sourcePath,
    "--out",
    outputPath,
  ]
  await execFileText("/usr/bin/sips", args)
  const stats = await fs.stat(outputPath)
  return {
    path: outputPath,
    mimeType,
    byteCount: stats.size,
  }
}

export async function normalizeImageForVision(
  params: NormalizeImageForVisionParams,
): Promise<NormalizeImageForVisionResult> {
  const maxVlmBytes = params.maxVlmBytes ?? MAX_VLM_IMAGE_BYTES
  if (params.maxEdge !== undefined && (!Number.isInteger(params.maxEdge) || params.maxEdge < 1)) {
    throw new Error("Image maximum edge must be a positive integer")
  }
  const originalMimeType = params.attachment.mimeType?.trim().toLowerCase()
  const originalByteCount = params.attachment.byteCount
  const outputDir = materializedOutputDir(params.agentRoot, params.attachment.id)

  if (
    originalMimeType
    && params.maxEdge === undefined
    && SAFE_VLM_MIME_TYPES.has(originalMimeType)
    && typeof originalByteCount === "number"
    && originalByteCount <= maxVlmBytes
    && (os.platform() !== "linux" || await canPassThroughOnLinux(params.sourcePath, originalMimeType, params.attachment.displayName))
  ) {
    emitNervesEvent({
      component: "engine",
      event: "engine.attachment_normalization_passthrough",
      message: "attachment image normalization updated",
      meta: {
      attachmentId: params.attachment.id,
      mimeType: originalMimeType,
      byteCount: originalByteCount,
      },
    })
    return {
      path: path.resolve(params.sourcePath),
      mimeType: originalMimeType,
      byteCount: originalByteCount,
    }
  }

  const probeImage = params.probeImage ?? defaultProbeImage
  const rasterizeWithQuickLook = params.rasterizeWithQuickLook ?? defaultRasterizeWithQuickLook

  let workingSourcePath = path.resolve(params.sourcePath)
  const linux = !params.probeImage && os.platform() === "linux" ? await prepareLinuxImage(workingSourcePath) : undefined
  let probe: ProbeImageResult
  try {
    probe = linux ?? await probeImage({ sourcePath: workingSourcePath })
  } catch {
    emitNervesEvent({
      component: "engine",
      event: "engine.attachment_normalization_rasterize",
      message: "attachment image normalization updated",
      meta: {
        attachmentId: params.attachment.id,
        sourcePath: workingSourcePath,
      },
    })
    workingSourcePath = await rasterizeWithQuickLook({
      sourcePath: workingSourcePath,
      outputDir,
    })
    probe = await probeImage({ sourcePath: workingSourcePath })
  }

  const encodeVariant = params.encodeVariant ?? ((input: EncodeVariantInput) => defaultEncodeVariant(input, linux?.image))
  const targetFormats: Array<"png" | "jpeg"> = probe.hasAlpha ? ["png", "jpeg"] : ["jpeg"]
  const requestedMaxEdge = params.maxEdge
  const sizes = requestedMaxEdge === undefined ? SIZE_STEPS
    : [...new Set([requestedMaxEdge, ...SIZE_STEPS.filter((size) => size < requestedMaxEdge)])]

  for (const targetFormat of targetFormats) {
    for (const maxEdge of sizes) {
      const qualities = targetFormat === "jpeg" ? JPEG_QUALITIES : [undefined]
      for (const quality of qualities) {
        const { bytes, ...variant }: EncodedVariant = await encodeVariant({
          sourcePath: workingSourcePath,
          outputDir,
          targetFormat,
          maxEdge,
          ...(quality ? { quality } : {}),
        })
        if ((variant.byteCount ?? Number.POSITIVE_INFINITY) <= maxVlmBytes) {
          if (bytes) await writeFileAtomic(variant.path, bytes)
          emitNervesEvent({
            component: "engine",
            event: "engine.attachment_normalization_succeeded",
            message: "attachment image normalization updated",
            meta: {
              attachmentId: params.attachment.id,
              sourceMimeType: originalMimeType ?? "unknown",
              outputMimeType: variant.mimeType ?? `image/${targetFormat}`,
              byteCount: variant.byteCount,
              maxEdge,
              quality: quality ?? null,
            },
          })
          return variant
        }
      }
    }
  }

  emitNervesEvent({
    component: "engine",
    event: "engine.attachment_normalization_failed",
    message: "attachment image normalization updated",
    meta: {
      attachmentId: params.attachment.id,
      sourceMimeType: originalMimeType ?? "unknown",
      sourceByteCount: originalByteCount ?? null,
      maxVlmBytes,
    },
  })
  throw new Error(`Attachment ${params.attachment.id} could not be normalized under the VLM byte budget`)
}
