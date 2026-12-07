/**
 * Shared JSON file store helpers for arc/ modules.
 *
 * obligations.ts, cares.ts, and intentions.ts all use the same pattern:
 * individual JSON files in a directory, with read-all / read-one / write-one
 * operations. This module extracts those patterns.
 */

import * as fs from "fs"
import * as path from "path"
import { randomUUID } from "crypto"
import { writeFileAtomicSync } from "../heart/atomic-file"
import { emitNervesEvent } from "../nerves/runtime"

function reportCorruptRecord(file: string, error: unknown): void {
  emitNervesEvent({
    level: "error",
    component: "engine",
    event: "engine.arc_record_unreadable",
    message: "an arc record could not be read; it is left in place and skipped",
    meta: { file, error: (error as Error).message },
  })
}

/**
 * Generate a timestamped unique ID.
 * @param prefix Optional prefix (e.g. "care", "int"). Omit for plain timestamp IDs.
 */
export function generateTimestampId(prefix?: string): string {
  const timestamp = Date.now()
  const random = randomUUID().replace(/-/g, "").slice(0, 12)
  return prefix ? `${prefix}-${timestamp}-${random}` : `${timestamp}-${random}`
}

/**
 * Read all JSON files from a directory, parse each, and return an array.
 * Skips malformed files, reporting each one. Returns empty array if directory is missing.
 */
export function readJsonDir<T>(dir: string): T[] {
  if (!fs.existsSync(dir)) return []

  let entries: string[]
  try {
    entries = fs.readdirSync(dir)
  } catch {
    /* v8 ignore next -- defensive: readdirSync race after existsSync @preserve */
    return []
  }

  const jsonFiles = entries.filter((entry) => entry.endsWith(".json")).sort()
  const records: T[] = []

  for (const file of jsonFiles) {
    const filePath = path.join(dir, file)
    try {
      records.push(JSON.parse(fs.readFileSync(filePath, "utf-8")) as T)
    } catch (error) {
      reportCorruptRecord(filePath, error)
    }
  }

  return records
}

/**
 * Read a single JSON file by ID from a directory.
 * Returns null if the file doesn't exist; an unparseable file is reported and returns null.
 */
export function readJsonFile<T>(dir: string, id: string): T | null {
  const filePath = path.join(dir, `${id}.json`)
  let raw: string
  try {
    raw = fs.readFileSync(filePath, "utf-8")
  } catch {
    return null
  }
  try {
    return JSON.parse(raw) as T
  } catch (error) {
    reportCorruptRecord(filePath, error)
    return null
  }
}

/**
 * Read a single JSON file by ID, throwing if not found.
 */
export function readJsonFileOrThrow<T>(dir: string, id: string, label: string): T {
  const filePath = path.join(dir, `${id}.json`)
  if (!fs.existsSync(filePath)) {
    throw new Error(`${label} not found: ${id}`)
  }
  return JSON.parse(fs.readFileSync(filePath, "utf-8")) as T
}

/**
 * Write a record to a JSON file all at once, creating the directory if needed.
 */
export function writeJsonFile<T>(dir: string, id: string, record: T): void {
  writeFileAtomicSync(path.join(dir, `${id}.json`), JSON.stringify(record, null, 2))
}

