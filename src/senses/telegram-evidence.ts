import { createHmac } from "node:crypto"
import type { TelegramEvidenceVersion } from "../heart/product/types"
import { emitNervesEvent } from "../nerves/runtime"

/** The signing domains are in records agents already hold, approvals among them, so they never change. */
const TELEGRAM_EVIDENCE_DOMAINS: Record<TelegramEvidenceVersion, string> = {
  v3: "ouroboros.telegram.turn-receipt.v3",
  v4: "ouroboros.telegram.turn-receipt.v4",
}

export function telegramEvidenceDigest(identityKey: string, version: TelegramEvidenceVersion, purpose: string, value: string): string {
  return createHmac("sha256", identityKey).update(`${TELEGRAM_EVIDENCE_DOMAINS[version]}\0${purpose}\0${value}`, "utf8").digest("hex")
}

export function canonicalEvidenceJson(value: unknown): string {
  if (Array.isArray(value)) return `[${value.map(canonicalEvidenceJson).join(",")}]`
  if (value && typeof value === "object") {
    const record = value as Record<string, unknown>
    return `{${Object.keys(record).filter((key) => record[key] !== undefined).sort().map((key) => `${JSON.stringify(key)}:${canonicalEvidenceJson(record[key])}`).join(",")}}`
  }
  const rendered = JSON.stringify(value)
  if (rendered === undefined) throw new Error("Telegram receipt contains an unsupported value")
  return rendered
}

export function telegramLifecycleMac(
  identityKey: string,
  version: TelegramEvidenceVersion,
  event: string,
  meta: Record<string, unknown>,
): string {
  const unsigned = Object.fromEntries(Object.entries(meta).filter(([key]) => key !== "lifecycleMac"))
  return telegramEvidenceDigest(identityKey, version, "audit-lifecycle", canonicalEvidenceJson({ event, meta: unsigned }))
}

export function telegramDroppedUpdateMac(
  identityKey: string,
  version: TelegramEvidenceVersion,
  value: {
    scenarioHandleDigest: string
    updateDigest: string
    senderIdentityDigest: string
    authorizedIdentityDigest: string
    senderDistinct: boolean
    nextOffsetDigest: string
  },
): string {
  return telegramEvidenceDigest(identityKey, version, "unauthorized-drop", canonicalEvidenceJson(value))
}

export function telegramApprovalEvidenceMac(
  identityKey: string,
  event: string,
  meta: Record<string, unknown>,
): string {
  const unsigned = Object.fromEntries(Object.entries(meta).filter(([key]) => key !== "evidenceMac"))
  return telegramEvidenceDigest(identityKey, "v3", "approval-evidence", canonicalEvidenceJson({ event, meta: unsigned }))
}

emitNervesEvent({ component: "senses", event: "senses.telegram_evidence_loaded", message: "Telegram evidence signing loaded", meta: {} })
