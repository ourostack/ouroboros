// agent.json names each provider lane one of two ways: v1 uses `humanFacing`/`agentFacing`, ouro-v2 uses
// `outward`/`inner` and only falls back to v1's names (parse_lane in engine/crates/ouro-mind/src/bundle.rs).
// The v1 CLI works on both kinds of agent, so it reads through this file and writes each lane back under its own name.
import * as fs from "fs"
import { emitNervesEvent } from "../nerves/runtime"

const LANE_KEYS = [
  { v1: "humanFacing", v2: "outward" },
  { v1: "agentFacing", v2: "inner" },
] as const

type JsonRecord = Record<string, unknown>

function isRecord(value: unknown): value is JsonRecord {
  return typeof value === "object" && value !== null && !Array.isArray(value)
}

/** Whether agent.json names a lane the ouro-v2 way. */
export function hasV2LaneKeys(parsed: JsonRecord): boolean {
  return LANE_KEYS.some(({ v2 }) => isRecord(parsed[v2]))
}

/** agent.json as v1 code reads it: each lane under v1's name, taken from ouro-v2's name when the file has that. */
export function withV1LaneKeys(parsed: JsonRecord): JsonRecord {
  const read = { ...parsed }
  for (const { v1, v2 } of LANE_KEYS) {
    if (isRecord(parsed[v2])) read[v1] = parsed[v2]
  }
  return read
}

/** The file's own senses, without the disabled Workbench entry older versions left behind. */
function persistedSenses(senses: unknown): unknown {
  if (!isRecord(senses) || !isRecord(senses.workbench) || senses.workbench.enabled === true) return senses
  const { workbench: _workbench, ...rest } = senses
  return rest
}

/** Write a config read through `withV1LaneKeys`, changing each lane under every name the file already had for it.
 * `senses` stays as it is on disk: the reader drops senses and settings only ouro-v2 knows, such as `senses.imessage`. */
export function writeAgentConfigFile(configPath: string, config: object): void {
  const onDisk = JSON.parse(fs.readFileSync(configPath, "utf-8")) as JsonRecord
  const next: JsonRecord = { ...config, senses: persistedSenses(onDisk.senses) }
  for (const { v1, v2 } of LANE_KEYS) {
    if (!isRecord(onDisk[v2])) continue
    const changed = JSON.stringify(next[v1]) !== JSON.stringify(onDisk[v2])
    next[v2] = next[v1]
    if (!(v1 in onDisk)) delete next[v1]
    else if (!changed) next[v1] = onDisk[v1]
  }
  fs.writeFileSync(configPath, `${JSON.stringify(next, null, 2)}\n`, "utf-8")
  emitNervesEvent({
    component: "config/identity",
    event: "config_identity.agent_config_written",
    message: "wrote agent.json",
    meta: { configPath },
  })
}
