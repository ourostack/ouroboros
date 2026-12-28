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

/** The command that gives an agent a lane agent.json lacks, for a lane named v1's way. */
export function setLaneCommand(agent: string, v1Key: "humanFacing" | "agentFacing"): string {
  return `ouro use --agent ${agent} --lane ${v1Key === "humanFacing" ? "outward" : "inner"} --provider <provider> --model <model>`
}

/** Whether agent.json has a provider lane under either name. */
export function hasLanes(parsed: JsonRecord): boolean {
  return LANE_KEYS.some(({ v1, v2 }) => isRecord(parsed[v1]) || isRecord(parsed[v2]))
}

/** Senses as v1 reads them: ouro-v2 also takes `"teams": true`, and counts an entry without `enabled` as off. */
function withV1Senses(senses: JsonRecord): JsonRecord {
  return Object.fromEntries(Object.entries(senses).map(([name, sense]) => {
    if (typeof sense === "boolean") return [name, { enabled: sense }]
    return [name, isRecord(sense) ? { enabled: false, ...sense } : sense]
  }))
}

/** agent.json as v1 code reads it: each lane under v1's name, taken from ouro-v2's name when the file has that, and
 * for an ouro-v2 agent the senses in v1's shape. */
export function withV1LaneKeys(parsed: JsonRecord, runsOnV2 = hasV2LaneKeys(parsed)): JsonRecord {
  const read = { ...parsed }
  for (const { v1, v2 } of LANE_KEYS) {
    if (isRecord(parsed[v2])) read[v1] = parsed[v2]
  }
  if (runsOnV2 && isRecord(parsed.senses)) {
    read.senses = withV1Senses(parsed.senses)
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
 * A lane the file lacked takes the naming its other lane uses.
 * `senses` stays as it is on disk: the reader drops senses and settings only ouro-v2 knows, such as `senses.imessage`. */
export function writeAgentConfigFile(configPath: string, config: object): void {
  const onDisk = JSON.parse(fs.readFileSync(configPath, "utf-8")) as JsonRecord
  const next: JsonRecord = { ...config, senses: persistedSenses(onDisk.senses) }
  for (const { v1, v2 } of LANE_KEYS) {
    if (!isRecord(onDisk[v2]) && !(hasV2LaneKeys(onDisk) && !(v1 in onDisk))) continue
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
