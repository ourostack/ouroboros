// What `ouro a2a identity` has ouro-v2's A2A program do with an agent's key.
import * as fs from "fs"
import * as path from "path"
import { emitNervesEvent } from "../../nerves/runtime"

export interface KnownDids {
  did?: string
  lost?: string
}

export interface KeyRequest {
  known: KnownDids
  /** The agent's folder. */
  root: string
  home: string
  agent: string
  /** The flag and its path if it takes one; left out to change the key. */
  action?: string[]
  /** Flags that name the key. */
  keyArgs: string[]
}

/** The DID the agent publishes and the one it lost the key for, if any; null when the file that names them can't be read. */
export function knownDids(file: string): KnownDids | null {
  if (!fs.existsSync(file)) return {}
  try {
    const { did, lostDid } = JSON.parse(fs.readFileSync(file, "utf-8")) as { did?: unknown; lostDid?: unknown }
    return typeof did === "string" ? { did, ...(typeof lostDid === "string" ? { lost: lostDid } : {}) } : null
  } catch {
    return null
  }
}

/** The arguments of each run of the program, in order; null when the agent has no DID yet and the action needs one. */
export function a2aKeySteps({ known: { did, lost }, root, home, agent, action, keyArgs }: KeyRequest): string[][] | null {
  emitNervesEvent({ component: "daemon", event: "daemon.a2a_key_asked", message: "asked ouro-v2's A2A program to work on an agent's key", meta: { agent, action: action?.[0] ?? "--change-key" } })
  const at = keyArgs.indexOf("--identity-id")
  const id = at < 0 ? agent : keyArgs[at + 1]!
  const key = at < 0 ? ["--identity-id", id, ...keyArgs] : keyArgs
  const run = (...step: string[]): string[] => ["identity", ...step, ...key]
  if (action?.[0] === "--replace-lost-key") return [run("--replace-lost-key", root)]
  // The program refuses a key that isn't one other agents know this one by. An agent that never had a DID can be given its first key.
  if (action?.[0] === "--move-key-file") return [run(...action, ...[did, lost].flatMap((right) => right ? ["--expect-did", right] : []))]
  if (!did) return null
  if (action?.[0] === "--copy-key-to") return [run(...action, "--expect-did", did)]
  const keepOff = run("--keep-off-keychain", did)
  if (action) return [keepOff]
  // ouro-v2 changes only a key it keeps in this folder; `ouro connect a2a` leaves the key in the login keychain.
  const movable = !fs.existsSync(path.join(home, ".ouro-cli", "a2a", "identities", `${id}.identity`))
  return [...(movable ? [keepOff] : []), run("--change-key", root)]
}
