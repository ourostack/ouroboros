import { createHash } from "crypto"
import { emitNervesEvent } from "../nerves/runtime"
import { isImageContentPart } from "../mind/token-estimate"

/**
 * How many characters of image data a saved conversation keeps. Past it the oldest images leave until half is left, so
 * a new image seldom changes the cached prompt before it.
 * 4,000,000: Claude 2026-12-23, about 34 screenshots of 2560x1440; measured: with 26.5 MB of them a save aborted a
 * worker started with --max-old-space-size=160, and without them it passed. A guess at what an agent looks back at.
 */
export const SAVED_IMAGE_MAX_CHARS = 4_000_000

const LEFT_OUT = /^\[An older image was left out of this conversation to keep it small\. Take or open it again if you need it\. Image ([0-9a-f]{16})\]$/

function digest(data: string): string {
  return createHash("sha256").update(data, "utf8").digest("hex").slice(0, 16)
}

/** The same value for an image and for the note it left, so a saved message still matches the live one it came from. */
export function imageIdentity(part: Record<string, unknown>): string | null {
  if (isImageContentPart(part)) return digest(JSON.stringify(part))
  return typeof part.text === "string" ? LEFT_OUT.exec(part.text)?.[1] ?? null : null
}

/**
 * Replaces the oldest images in `items`, in place, with a short note once they add up to more than `limit` characters.
 * The newest stays, whatever its size: the agent may not have answered it yet. Returns how many left.
 */
export function leaveOldImages(items: ReadonlyArray<{ content?: unknown }>, limit = SAVED_IMAGE_MAX_CHARS): number {
  const images: Array<{ parts: Record<string, unknown>[]; index: number; data: string }> = []
  let total = 0
  for (const { content } of items) {
    if (!Array.isArray(content)) continue
    content.forEach((part, index) => {
      if (!part || typeof part !== "object" || !isImageContentPart(part)) return
      const data = JSON.stringify(part)
      images.push({ parts: content, index, data })
      total += data.length
    })
  }
  if (total <= limit) return 0
  let left = 0
  for (const { parts, index, data } of images.slice(0, -1)) {
    if (total <= limit / 2) break
    parts[index] = {
      type: "text",
      text: `[An older image was left out of this conversation to keep it small. Take or open it again if you need it. Image ${digest(data)}]`,
    }
    total -= data.length
    left++
  }
  return left
}

/** `leaveOldImages` for a conversation about to be saved, with a line in the log when any left. */
export function leaveOldImagesBeforeSave(items: ReadonlyArray<{ content?: unknown }>): void {
  const left = leaveOldImages(items)
  if (left === 0) return
  emitNervesEvent({
    component: "mind",
    event: "mind.session_images_left_out",
    message: "older images left the saved conversation",
    meta: { left },
  })
}
