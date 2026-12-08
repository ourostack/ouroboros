import * as fs from "node:fs"
import * as path from "node:path"
import { createHash } from "node:crypto"
import { emitNervesEvent } from "../nerves/runtime"

/**
 * Inbound A2A messages that name a dedupe key (a `dedupe key:` line, the handoff format every agent uses for items
 * bound for Ari) are taken once per sender, key and ask. A copy with the same key and the same `ask:` line is answered
 * at intake: no new session, no model turn. A changed ask under the same key goes through as new.
 */

/** How long a taken key is remembered, the same window an envelope is accepted in. */
export const INTAKE_DEDUPE_RETENTION_MS = 7 * 24 * 60 * 60_000

export interface IntakeDedupe {
  /** The key and ask hash a message names, or null when it names no dedupe key. */
  identify(sender: string, text: string): { key: string; entry: string; ask: string } | null
  /** Whether this sender's key was already taken with this ask. */
  taken(id: { entry: string; ask: string }): boolean
  take(id: { entry: string; ask: string }): void
  /** A message that failed was not handled, so a resend goes through. */
  forget(id: { entry: string; ask: string }): void
}

const line = (text: string, label: string): string | undefined =>
  text.split("\n").find((entry) => entry.toLowerCase().startsWith(`${label}:`))?.slice(label.length + 1).trim() || undefined

export function openIntakeDedupe(agentRoot: string, now: () => number = Date.now): IntakeDedupe {
  const file = path.join(agentRoot, "state", "a2a", "intake-dedupe.json")
  const read = (): Record<string, { ask: string; at: number }> => {
    try { return JSON.parse(fs.readFileSync(file, "utf8")) } catch { return {} }
  }
  const write = (entries: Record<string, { ask: string; at: number }>): void => {
    fs.mkdirSync(path.dirname(file), { recursive: true })
    fs.writeFileSync(`${file}.tmp`, JSON.stringify(entries))
    fs.renameSync(`${file}.tmp`, file)
  }
  return {
    identify(sender, text) {
      const key = line(text, "dedupe key")
      if (!key) return null
      const ask = createHash("sha256").update(line(text, "ask") ?? text).digest("hex")
      return { key, entry: `${sender}\n${key}`, ask }
    },
    taken({ entry, ask }) {
      const found = read()[entry]
      return found !== undefined && found.ask === ask && now() - found.at < INTAKE_DEDUPE_RETENTION_MS
    },
    take({ entry, ask }) {
      const cutoff = now() - INTAKE_DEDUPE_RETENTION_MS
      const kept = Object.fromEntries(Object.entries(read()).filter(([, value]) => value.at > cutoff))
      write({ ...kept, [entry]: { ask, at: now() } })
      emitNervesEvent({ component: "channels", event: "channel.a2a_intake_dedupe_taken", message: "took an A2A message's dedupe key", meta: { entries: Object.keys(kept).length + 1 } })
    },
    forget({ entry, ask }) {
      const entries = read()
      if (entries[entry]?.ask !== ask) return
      delete entries[entry]
      write(entries)
    },
  }
}
