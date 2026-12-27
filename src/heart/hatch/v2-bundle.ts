// The hatch writes a bundle v1's way. This turns a new one into a bundle ouro-v2 runs.
import { randomUUID } from "node:crypto"
import * as fs from "fs"
import * as path from "path"
import { emitNervesEvent } from "../../nerves/runtime"

type JsonRecord = Record<string, unknown>

function rewriteJson(file: string, change: (value: JsonRecord) => JsonRecord): void {
  const value = JSON.parse(fs.readFileSync(file, "utf-8")) as JsonRecord
  fs.writeFileSync(file, `${JSON.stringify(change(value), null, 2)}\n`, "utf-8")
}

/** Marks a new bundle as ouro-v2's: the engine, the names ouro-v2 has for the two lanes, and what this machine alone needs kept out of git: `state/`, which its sync asks for, and Desk's search index. */
export function makeV2Bundle(bundleRoot: string): void {
  rewriteJson(path.join(bundleRoot, "bundle-meta.json"), (meta) => ({ ...meta, engine: "rust-v2" }))
  fs.writeFileSync(path.join(bundleRoot, ".gitignore"), "state/\ndesk/.state/\n", "utf-8")
  rewriteJson(path.join(bundleRoot, "agent.json"), ({ provider: _provider, humanFacing, agentFacing, ...rest }) => ({ ...rest, outward: humanFacing, inner: agentFacing, enabled: true }))
  // Keep the bytes until GitHub confirms the copy. An offline retry must not upload later edits.
  const files = Object.fromEntries(fs.readdirSync(bundleRoot, { recursive: true, withFileTypes: true })
    .filter((entry) => entry.isFile())
    .map((entry) => path.relative(bundleRoot, path.join(entry.parentPath, entry.name)).split(path.sep).join("/"))
    .filter((file) => file === ".gitignore" || (/\.(jsonl?|md)$/i.test(file) && !file.split("/").some((part) => part.toLowerCase() === "state" || part.startsWith("."))))
    .map((file) => [file, fs.readFileSync(path.join(bundleRoot, file), "base64")]))
  const state = path.join(bundleRoot, "state")
  fs.mkdirSync(state, { recursive: true, mode: 0o700 })
  fs.writeFileSync(path.join(state, "first-backup.json"), JSON.stringify({ name: `ouro-${randomUUID()}`, attempt: randomUUID(), files }), { mode: 0o600, flag: "wx" })
  emitNervesEvent({
    component: "daemon",
    event: "daemon.hatch_v2_bundle",
    message: "made the new bundle one that ouro-v2 runs",
    meta: { bundleRoot },
  })
}
