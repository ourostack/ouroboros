import * as fs from "fs"
import * as path from "path"
import { emitNervesEvent } from "../../nerves/runtime"
import type { OuroCliCommand } from "../daemon/cli-types"

type SubmittedEvent = Omit<Extract<OuroCliCommand, { kind: "external.event.submit" }>, "kind" | "agent">

// 16 MB: twice the size at which ouro-v2 moves the same log aside (ROTATE_BYTES in engine/crates/ouro-daemon/src/senses/events.rs),
// so this only happens where ouro-v2 writes no events itself, and the two never move it at the same moment.
const MOVE_ASIDE_BYTES = 16 * 1024 * 1024

/** The event as ouro-v2 writes every event: one line, `<source> <subject> <what happened>`. */
function eventLine(event: SubmittedEvent): string {
  return [
    event.source,
    event.eventType,
    event.summary,
    event.priority && `priority ${event.priority}`,
    event.payloadPath && `payload ${path.resolve(event.payloadPath)}`,
    ...(event.evidence ?? []).map((file) => `evidence ${path.resolve(file)}`),
    `(id ${event.eventId})`,
  ].filter(Boolean).join(" ").replace(/\s+/g, " ")
    // A line that ends in "(late, from <time>)" is an old event to ouro-v2, and wakes no watch set since.
    .replaceAll("(late, from ", "(late from ")
}

/**
 * Adds an event to the log an ouro-v2 agent's watches read, and says what was written; `added` is false when the same
 * line is already there, as after an adapter's retry. It needs no daemon: one that is down reads the line when it starts.
 */
export function addV2Event(bundleRoot: string, event: SubmittedEvent): { line: string; added: boolean } {
  const log = path.join(bundleRoot, "state", "events", "events.log")
  const line = eventLine(event)
  const read = (file: string): string => fs.existsSync(file) ? fs.readFileSync(file, "utf-8") : ""
  const current = read(log)
  const added = ![current, read(`${log}.1`)].some((text) => `\n${text}`.includes(`\n${line}\n`))
  if (added) {
    fs.mkdirSync(path.dirname(log), { recursive: true })
    if (fs.existsSync(log) && fs.statSync(log).size >= MOVE_ASIDE_BYTES) fs.renameSync(log, `${log}.1`)
    // A crash can leave half a line, which would swallow this one.
    fs.appendFileSync(log, `${current && !current.endsWith("\n") ? "\n" : ""}${line}\n`)
  }
  emitNervesEvent({ component: "daemon", event: "daemon.v2_event_added", message: "handed an event to an ouro-v2 agent", meta: { source: event.source, eventType: event.eventType, added } })
  return { line, added }
}
