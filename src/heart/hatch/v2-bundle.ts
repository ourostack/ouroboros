// The hatch writes a bundle v1's way. This turns a new one into a bundle ouro-v2 runs.
import { randomUUID } from "node:crypto"
import * as fs from "fs"
import * as path from "path"
import { emitNervesEvent } from "../../nerves/runtime"
import { writeFileAtomicSync, writeJsonAtomicSync } from "../atomic-file"

type JsonRecord = Record<string, unknown>

function readJson(file: string): JsonRecord {
  return JSON.parse(fs.readFileSync(file, "utf-8")) as JsonRecord
}

/** Says in `bundle-meta.json` that the bundle is an ouro-v2 agent's, and keeps the rest of it. */
export function markOuroV2(bundleRoot: string): void {
  const meta = path.join(bundleRoot, "bundle-meta.json")
  writeJsonAtomicSync(meta, { ...(fs.existsSync(meta) ? readJson(meta) : {}), engine: "rust-v2" })
}

/** Marks a new bundle as ouro-v2's: the engine, the names ouro-v2 has for the two lanes, and what this machine alone needs kept out of git: `state/`, which its sync asks for, and Desk's search index. */
export function makeV2Bundle(bundleRoot: string): void {
  markOuroV2(bundleRoot)
  fs.writeFileSync(path.join(bundleRoot, ".gitignore"), "state/\ndesk/.state/\n", "utf-8")
  const config = path.join(bundleRoot, "agent.json")
  const { provider: _provider, humanFacing, agentFacing, ...rest } = readJson(config)
  const enabled = `${JSON.stringify({ ...rest, outward: humanFacing, inner: agentFacing, enabled: true }, null, 2)}\n`
  // Keep the bytes until GitHub confirms the copy. An offline retry must not upload later edits.
  const files = Object.fromEntries(fs.readdirSync(bundleRoot, { recursive: true, withFileTypes: true })
    .filter((entry) => entry.isFile())
    .map((entry) => path.relative(bundleRoot, path.join(entry.parentPath, entry.name)).split(path.sep).join("/"))
    .filter((file) => file === ".gitignore" || (/\.(jsonl?|md)$/i.test(file) && !file.split("/").some((part) => part.toLowerCase() === "state" || part.startsWith("."))))
    .map((file) => [file, file === "agent.json" ? Buffer.from(enabled).toString("base64") : fs.readFileSync(path.join(bundleRoot, file), "base64")]))
  const state = path.join(bundleRoot, "state")
  fs.mkdirSync(state, { recursive: true, mode: 0o700 })
  writeJsonAtomicSync(path.join(state, "first-backup.json"), { name: `ouro-${randomUUID()}`, attempt: randomUUID(), files }, { createOnly: true })
  writeFileAtomicSync(config, enabled)
  emitNervesEvent({
    component: "daemon",
    event: "daemon.hatch_v2_bundle",
    message: "made the new bundle one that ouro-v2 runs",
    meta: { bundleRoot },
  })
}
