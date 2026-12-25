import * as crypto from "crypto"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { emitNervesEvent } from "../nerves/runtime"
import { writeJsonAtomicSync } from "./atomic-file"
import { openDatabase } from "./sqlite"

export interface MachineIdentity {
  schemaVersion: 1
  machineId: string
  createdAt: string
  updatedAt: string
  hostnameAliases: string[]
}

export interface MachineIdentityDeps {
  homeDir?: string
  now?: () => Date
  hostname?: () => string
  randomId?: () => string
}

function nowIso(deps: MachineIdentityDeps): string {
  return (deps.now?.() ?? new Date()).toISOString()
}

function currentHostname(deps: MachineIdentityDeps): string {
  return (deps.hostname?.() ?? os.hostname()).trim()
}

function defaultRandomId(): string {
  return `machine_${crypto.randomUUID()}`
}

function normalizeAliases(value: unknown): string[] {
  if (!Array.isArray(value)) return []
  const aliases: string[] = []
  for (const alias of value) {
    if (typeof alias !== "string") continue
    const trimmed = alias.trim()
    if (trimmed && !aliases.includes(trimmed)) aliases.push(trimmed)
  }
  return aliases
}

function nonEmptyId(value: unknown): string | undefined {
  return typeof value === "string" ? value.trim() || undefined : undefined
}

function validDate(value: unknown): string | undefined {
  return typeof value === "string" && Number.isFinite(Date.parse(value)) ? value : undefined
}

function parseMachineIdentity(text: string, fallbackDate: () => string): { identity: MachineIdentity; needsRepair: boolean } | null {
  let value: unknown
  try {
    value = JSON.parse(text)
  } catch {
    return null
  }
  if (!value || typeof value !== "object" || Array.isArray(value)) return null
  const record = value as Record<string, unknown>
  const machineId = nonEmptyId(record.machineId) ?? nonEmptyId(record.machine_id)
  if (!machineId) return null

  // Early v2 files have no dates. The ID, not its metadata, owns machine-scoped state.
  const updatedAt = validDate(record.updatedAt) ?? fallbackDate()
  const createdAt = validDate(record.createdAt) ?? updatedAt
  return {
    identity: { schemaVersion: 1, machineId, createdAt, updatedAt, hostnameAliases: normalizeAliases(record.hostnameAliases) },
    needsRepair: record.schemaVersion !== 1 || record.machineId !== machineId ||
      record.createdAt !== createdAt || record.updatedAt !== updatedAt || !Array.isArray(record.hostnameAliases),
  }
}

export function getMachineIdentityPath(homeDir: string = os.homedir()): string {
  return path.join(homeDir, ".ouro-cli", "machine.json")
}

/**
 * Read this machine's identity without creating or repairing it. Returns null
 * when the file is missing or invalid. Use this on read-only paths (status,
 * agent discovery) so looking never writes; the daemon creates the identity.
 */
export function readMachineIdentity(homeDir: string = os.homedir()): MachineIdentity | null {
  const machinePath = getMachineIdentityPath(homeDir)
  try {
    return parseMachineIdentity(fs.readFileSync(machinePath, "utf-8"), () => fs.statSync(machinePath).mtime.toISOString())?.identity ?? null
  } catch {
    return null
  }
}

function createMachineIdentity(machinePath: string, hostname: string, deps: MachineIdentityDeps, createOnly: boolean): MachineIdentity {
  const timestamp = nowIso(deps)
  const identity: MachineIdentity = {
    schemaVersion: 1,
    machineId: (deps.randomId?.() ?? defaultRandomId()).trim() || defaultRandomId(),
    createdAt: timestamp,
    updatedAt: timestamp,
    hostnameAliases: hostname ? [hostname] : [],
  }
  fs.mkdirSync(path.dirname(machinePath), { recursive: true, mode: 0o700 })
  writeJsonAtomicSync(machinePath, identity, { createOnly })
  emitNervesEvent({
    component: "config/identity",
    event: "config.machine_identity_created",
    message: "created stable machine identity",
    meta: { machineId: identity.machineId },
  })
  return identity
}

export function loadOrCreateMachineIdentity(deps: MachineIdentityDeps = {}): MachineIdentity {
  const homeDir = deps.homeDir ?? os.homedir()
  const machinePath = getMachineIdentityPath(homeDir)
  const hostname = currentHostname(deps)

  let text: string
  try {
    text = fs.readFileSync(machinePath, "utf-8")
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error
    try {
      return createMachineIdentity(machinePath, hostname, deps, true)
    } catch (createError) {
      if ((createError as NodeJS.ErrnoException).code !== "EEXIST") throw createError
      text = fs.readFileSync(machinePath, "utf-8")
    }
  }

  const parsed = parseMachineIdentity(text, () => nowIso(deps))
  if (parsed && !parsed.needsRepair && (!hostname || parsed.identity.hostnameAliases.includes(hostname))) {
    return loadedIdentity(parsed.identity)
  }

  // Both runtimes take the same SQLite write lock for repairs. It holds no identity data
  // and the OS releases it if a writer dies. Only the read under the lock can authorize a write.
  const lock = openDatabase(`${machinePath}.lock`)
  try {
    return lock.transaction(() => repairMachineIdentity(machinePath, hostname, deps)).immediate()
  } finally {
    lock.close()
  }
}

function repairMachineIdentity(machinePath: string, hostname: string, deps: MachineIdentityDeps): MachineIdentity {
  const parsed = parseMachineIdentity(fs.readFileSync(machinePath, "utf-8"), () => nowIso(deps))
  if (!parsed) {
    emitNervesEvent({
      level: "warn",
      component: "config/identity",
      event: "config.machine_identity_invalid",
      message: "machine identity file is invalid; replacing it",
      meta: { path: machinePath },
    })
    return createMachineIdentity(machinePath, hostname, deps, false)
  }

  const { identity, needsRepair } = parsed
  if (hostname && !identity.hostnameAliases.includes(hostname)) {
    identity.hostnameAliases.push(hostname)
    if (!needsRepair) identity.updatedAt = nowIso(deps)
    writeJsonAtomicSync(machinePath, identity)
    emitNervesEvent({
      component: "config/identity",
      event: "config.machine_identity_alias_added",
      message: "recorded hostname alias for stable machine identity",
      meta: { machineId: identity.machineId, hostname },
    })
    return identity
  }

  if (needsRepair) writeJsonAtomicSync(machinePath, identity)
  return loadedIdentity(identity)
}

function loadedIdentity(identity: MachineIdentity): MachineIdentity {
  emitNervesEvent({
    component: "config/identity",
    event: "config.machine_identity_loaded",
    message: "loaded stable machine identity",
    meta: { machineId: identity.machineId },
  })
  return identity
}
