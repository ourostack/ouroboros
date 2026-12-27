// The hatch writes a bundle v1's way. This turns a new one into a bundle ouro-v2 runs.
import * as fs from "fs"
import * as path from "path"
import { emitNervesEvent } from "../../nerves/runtime"

type JsonRecord = Record<string, unknown>

function rewriteJson(file: string, change: (value: JsonRecord) => JsonRecord): void {
  const value = JSON.parse(fs.readFileSync(file, "utf-8")) as JsonRecord
  fs.writeFileSync(file, `${JSON.stringify(change(value), null, 2)}\n`, "utf-8")
}

/** Says in `bundle-meta.json` that the bundle is an ouro-v2 agent's, and keeps the rest of it. */
export function markOuroV2(bundleRoot: string): void {
  const file = path.join(bundleRoot, "bundle-meta.json")
  if (!fs.existsSync(file)) fs.writeFileSync(file, "{}\n", "utf-8")
  rewriteJson(file, (meta) => ({ ...meta, engine: "rust-v2" }))
}

/** Marks a new bundle as ouro-v2's: the engine, the names ouro-v2 has for the two lanes, and what this machine alone needs kept out of git: `state/`, which its sync asks for, and Desk's search index. */
export function makeV2Bundle(bundleRoot: string): void {
  rewriteJson(path.join(bundleRoot, "agent.json"), ({ provider: _provider, humanFacing, agentFacing, ...rest }) => ({ ...rest, outward: humanFacing, inner: agentFacing }))
  markOuroV2(bundleRoot)
  fs.writeFileSync(path.join(bundleRoot, ".gitignore"), "state/\ndesk/.state/\n", "utf-8")
  emitNervesEvent({
    component: "daemon",
    event: "daemon.hatch_v2_bundle",
    message: "made the new bundle one that ouro-v2 runs",
    meta: { bundleRoot },
  })
}
