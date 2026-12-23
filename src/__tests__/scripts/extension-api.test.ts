import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, describe, expect, it, vi } from "vitest"

interface Names { values: string[]; types: string[] }
const { main, readImports } = require(path.resolve(process.cwd(), "scripts/extension-api.cjs")) as {
  main(args: string[], repoRoot?: string, write?: (text: string) => void): number
  readImports(repoRoot?: string): Record<string, Names>
}
const { runExtensionApiSmoke, typecheckSource } = require(path.resolve(process.cwd(), "scripts/extension-api-smoke.cjs")) as {
  runExtensionApiSmoke(input: { installDir: string; contract: Record<string, Names>; env: NodeJS.ProcessEnv }, deps: Record<string, unknown>): { ok: boolean; output: string; message: string }
  typecheckSource(contract: Record<string, Names>): string
}

const folders: string[] = []
function repo(files: Record<string, string>): string {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-extension-api-"))
  folders.push(root)
  for (const [name, text] of Object.entries({ "package.json": JSON.stringify({ name: "x", exports: { ".": "./dist/main.js" } }), "docs/.keep": "", ...files })) {
    fs.mkdirSync(path.dirname(path.join(root, name)), { recursive: true })
    fs.writeFileSync(path.join(root, name), text)
  }
  return root
}
afterEach(() => { for (const folder of folders.splice(0)) fs.rmSync(folder, { recursive: true, force: true }) })

describe("the modules a product may import (docs/extension-api.json)", () => {
  it("lists exactly what the Butler's code imports, and package.json opens exactly those", () => {
    const said: string[] = []
    expect(main([], process.cwd(), (text) => said.push(text)), said.join("")).toBe(0)
  })

  it("reads every form of import, and leaves out the product's own files", () => {
    const root = repo({
      "src/heart/core.ts": "export const a = 1; export type B = string; export type C = string",
      "src/heart/late.ts": "export const late = 1",
      "src/heart/shape.ts": "export interface Shape { x: number }",
      "src/heart/open.ts": "export interface Open {}",
      "src/heart/unused.ts": "export const unused = 1",
      "src/mind/index.ts": "export const m = 1",
      "src/products/other.ts": "export const other = 1",
      "src/products/butler.ts": `
        import { a, type B } from "../heart/core.js"
        import type { C } from "../heart/core"
        import { other } from "./other"
        import { getChannelCapabilities } from "@ouro.bot/friends"
        export { m } from "../mind"
        import fs from "node:fs"
        declare module "../heart/open" { interface Open { y?: number } }
        export type S = import("../heart/shape").Shape
        export const later = async () => { const { late: renamed } = await import("../heart/late"); return [renamed, (await import("../heart/late")).later] }
        void [a, other, fs, getChannelCapabilities]`,
    })
    expect(readImports(root)).toEqual({
      "extension/friends": { values: ["getChannelCapabilities"], types: [] },
      "heart/core": { values: ["a"], types: ["B", "C"] },
      "heart/late": { values: ["late", "later"], types: [] },
      "heart/open": { values: [], types: [] },
      "heart/shape": { values: [], types: ["Shape"] },
      "mind/index": { values: ["m"], types: [] },
    })
  })

  it("refuses an import of a whole module, which the list can't describe", () => {
    const root = repo({ "src/heart/core.ts": "export const a = 1", "src/products/butler.ts": `import * as core from "../heart/core"; void core` })
    expect(() => readImports(root)).toThrow("name what it uses")
    const later = repo({ "src/heart/core.ts": "export const a = 1", "src/products/butler.ts": `export const core = () => import("../heart/core")` })
    expect(() => readImports(later)).toThrow("without naming what it uses")
  })

  it("fails with the command to run when an import is new, and that command fixes it", () => {
    const root = repo({ "src/heart/core.ts": "export const a = 1", "src/products/butler.ts": `import { a } from "../heart/core"; void a` })
    const said: string[] = []
    expect(main([], root, (text) => said.push(text))).toBe(1)
    expect(said.join("")).toContain("docs/extension-api.json and package.json")
    expect(said.join("")).toContain("node scripts/extension-api.cjs --write")
    expect(main(["--write"], root, () => undefined)).toBe(0)
    expect(JSON.parse(fs.readFileSync(path.join(root, "package.json"), "utf8")).exports).toEqual({
      ".": "./dist/main.js",
      "./heart/core": { types: "./dist/heart/core.d.ts", default: "./dist/heart/core.js" },
    })
    expect(main([], root, () => undefined)).toBe(0)
  })
})

describe("the type declarations the package ships", () => {
  it("keeps what an open module leads to, through imports, re-exports and import types, and deletes the rest", () => {
    const root = repo({
      "docs/extension-api.json": JSON.stringify({ "heart/open": { values: [], types: [] } }),
      "dist/heart/open.d.ts": `import type { A } from "./a"; export * from "../mind"; export declare const b: import("./b.js").B; import type OpenAI from "openai"; export type { A, OpenAI }`,
      "dist/heart/a.d.ts": `export type A = 1`,
      "dist/heart/b.d.ts": `export type B = 1`,
      "dist/heart/closed.d.ts": `export type C = 1`,
      "dist/heart/closed.js": "",
      "dist/mind/index.d.ts": `export type M = 1`,
    })
    const said: string[] = []
    expect(main(["--prune-types"], root, (text) => said.push(text))).toBe(0)
    expect(said.join("")).toContain("kept 4 type declarations, removed 1")
    expect(fs.readdirSync(path.join(root, "dist", "heart")).sort()).toEqual(["a.d.ts", "b.d.ts", "closed.js", "open.d.ts"])
  })
})

describe("the packed package's extension check", () => {
  const contract = { "heart/core": { values: ["a"], types: ["B"] } }

  it("compiles against every name in the list", () => {
    const source = typecheckSource(contract)
    expect(source).toContain(`import { a as m0_a } from "@ouro.bot/cli/heart/core"`)
    expect(source).toContain(`import type { B as m0_B } from "@ouro.bot/cli/heart/core"`)
  })

  it("passes only when the installed package compiles and runs", () => {
    const outputs = ["", "extension api verified\n", "", "", new Error("exit 2")]
    const deps = { execPath: "node", resolveTsc: () => "tsc", typeRoots: "/types", execFileSync: vi.fn(() => {
      const next = outputs.shift()
      if (next instanceof Error) throw Object.assign(next, { stdout: "TS2305: no exported member" })
      return next
    }) }
    const run = () => runExtensionApiSmoke({ installDir: repo({}), contract, env: {} }, deps)
    expect(run().ok).toBe(true)
    expect(run().ok).toBe(false)
    expect(run()).toMatchObject({ ok: false, output: "TS2305: no exported member" })
  })
})
