import * as fs from "node:fs"
import * as path from "node:path"
import { describe, expect, it } from "vitest"

/**
 * M3's ratchet: core harness files must stop importing Butler code. Butler code is any file under src/ whose path names
 * the Butler (`sanctuary` or `butler`, which includes src/heart/butler-agent.ts) or sits under src/products/, plus
 * the image's own checks in BUTLER_CONTAINER_FILES. Every other file under src/ is core.
 *
 * ALLOWED is empty: core imports no Butler code, and it stays that way. Core reaches the Butler through the product seam.
 */
const ALLOWED: Record<string, readonly string[]> = {}

const SRC = path.resolve(process.cwd(), "src")

/** The Butler image's own healthcheck and mount audit. Only that image and its host scripts run them; their paths stay until the Butler has its own repo. */
const BUTLER_CONTAINER_FILES = new Set(["heart/daemon/container-healthcheck", "heart/daemon/container-spec-auditor", "heart/daemon/container-spec-auditor-main"])

/** The house's tools: the Butler's, under names from before it had its own product. Only the Butler imports them; they move with it to its own repo. */
const BUTLER_TOOL_FILES = new Set(["repertoire/house-sweep", "repertoire/tools-house-care", "repertoire/tools-steward-policy", "repertoire/tools-unraid", "repertoire/unraid-client", "repertoire/unraid-restart", "repertoire/unraid-restart-requester"])

function isButlerCode(relative: string): boolean {
  return /sanctuary|butler/i.test(relative) || relative.startsWith("products/") || BUTLER_CONTAINER_FILES.has(relative) || BUTLER_TOOL_FILES.has(relative)
}

function sourceFiles(dir: string): string[] {
  return fs.readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const full = path.join(dir, entry.name)
    if (entry.isDirectory()) return entry.name === "__tests__" ? [] : sourceFiles(full)
    return entry.name.endsWith(".ts") && !entry.name.endsWith(".d.ts") ? [full] : []
  })
}

function moduleId(file: string): string {
  return path.relative(SRC, file).split(path.sep).join("/").replace(/\.ts$/, "")
}

function resolveImport(fromFile: string, specifier: string): string | null {
  const base = path.resolve(path.dirname(fromFile), specifier.replace(/\.js$/, ""))
  for (const candidate of [`${base}.ts`, path.join(base, "index.ts")]) {
    if (fs.existsSync(candidate)) return candidate
  }
  return null
}

const IMPORT = /(?:\bfrom\s+|\bimport\s*\(\s*|\brequire\s*\(\s*|^\s*import\s+)["'](\.{1,2}\/[^"']+)["']/gm

function coreImportsOfButlerCode(): Record<string, string[]> {
  const found: Record<string, string[]> = {}
  for (const file of sourceFiles(SRC)) {
    const id = moduleId(file)
    if (isButlerCode(id)) continue
    const targets = new Set<string>()
    for (const match of fs.readFileSync(file, "utf-8").matchAll(IMPORT)) {
      const target = resolveImport(file, match[1]!)
      if (target && isButlerCode(moduleId(target))) targets.add(moduleId(target))
    }
    if (targets.size > 0) found[id] = [...targets].sort()
  }
  return found
}

describe("core harness files and Butler code (M3)", () => {
  it("no core file reads the Butler's field on the tool context", () => {
    const readers = sourceFiles(SRC).filter((file) => !isButlerCode(moduleId(file)) && /[?!\w)\]]\.sanctuary\b/.test(fs.readFileSync(file, "utf-8"))).map(moduleId)
    expect(readers, "Core carries the product's tool context without reading it. Give the product a hook instead.").toEqual([])
  })

  const actual = coreImportsOfButlerCode()

  it("no core file gains an import of Butler code", () => {
    const added = Object.entries(actual).flatMap(([core, targets]) =>
      targets.filter((target) => !(ALLOWED[core] ?? []).includes(target)).map((target) => `${core} -> ${target}`))
    expect(added, "Core must reach Butler code through the product seam, not an import. Move the job behind the seam instead.").toEqual([])
  })

  it("lists only imports that still exist, so the list shrinks as they go", () => {
    const gone = Object.entries(ALLOWED).flatMap(([core, targets]) =>
      targets.filter((target) => !(actual[core] ?? []).includes(target)).map((target) => `${core} -> ${target}`))
    expect(gone, "These imports are gone: delete their lines from ALLOWED.").toEqual([])
  })

  it("finds imports in every form core uses", () => {
    expect(isButlerCode("heart/butler-agent")).toBe(true)
    expect(isButlerCode("senses/sanctuary-usenet")).toBe(true)
    expect(isButlerCode("products/butler")).toBe(true)
    expect(isButlerCode("heart/daemon/daemon")).toBe(false)
    const samples = [
      `import { x } from "./a"`,
      `export { y } from "../b"`,
      `const m = await import("./c")`,
      `const n = require("./d.js")`,
      `import "./e"`,
      `import fs from "node:fs"`,
    ].join("\n")
    expect([...samples.matchAll(IMPORT)].map((match) => match[1])).toEqual(["./a", "../b", "./c", "./d.js", "./e"])
  })
})

/** Butler code whose file names don't say so yet. It moves behind the product's tools next, and its line goes with it. */
const BUTLER_CODE_WITH_CORE_NAMES = ["eval/transport/telegram-turn", "heart/steward-policy"]

describe("core harness files and the Butler's relationship profiles (M3)", () => {
  const PROFILE = /["'`]sanctuary-(?:owner|household|event|agent-peer)["'`]|startsWith\(["']sanctuary-["']\)/u
  const naming = sourceFiles(SRC).filter((file) => !isButlerCode(moduleId(file)) && PROFILE.test(fs.readFileSync(file, "utf-8"))).map(moduleId).sort()

  it("core asks the product for a role and never names a Butler profile", () => {
    expect(naming, "Ask relationshipProfileId(role) or hasRelationshipRole(profileId, role) from heart/product/active.").toEqual(BUTLER_CODE_WITH_CORE_NAMES)
  })
})
