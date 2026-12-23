import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, describe, expect, it, vi } from "vitest"

const { productionLock, stripDevelopmentTools } = require(path.resolve(__dirname, "../../../scripts/production-lock.cjs"))
const { packCurrentRepo } = require(path.resolve(__dirname, "../../../scripts/package-e2e.cjs"))

const lock = () => ({
  name: "p",
  version: "1.0.0",
  packages: {
    "": { name: "p", dependencies: { kept: "1" }, devDependencies: { tool: "1" } },
    "node_modules/kept": { version: "1.0.0" },
    "node_modules/maybe": { version: "1.0.0", optional: true },
    "node_modules/shared": { version: "1.0.0", devOptional: true },
    "node_modules/tool": { version: "1.0.0", dev: true },
    "node_modules/tool-darwin": { version: "1.0.0", dev: true, optional: true, os: ["darwin"] },
  },
})

describe("the package npm serves", () => {
  const folders: string[] = []
  afterEach(() => { for (const folder of folders.splice(0)) fs.rmSync(folder, { recursive: true, force: true }) })
  function checkout(): string {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "production-lock-"))
    folders.push(root)
    fs.writeFileSync(path.join(root, "package.json"), JSON.stringify({ name: "p", dependencies: { kept: "1" }, devDependencies: { tool: "1" } }))
    fs.writeFileSync(path.join(root, "npm-shrinkwrap.json"), JSON.stringify(lock()))
    return root
  }
  const read = (root: string) => ["package.json", "npm-shrinkwrap.json"].map((name) => fs.readFileSync(path.join(root, name), "utf8"))

  it("lists no development tool, and keeps what an optional package also needs", () => {
    expect(productionLock(lock())).toEqual({
      name: "p",
      version: "1.0.0",
      packages: {
        "": { name: "p", dependencies: { kept: "1" } },
        "node_modules/kept": { version: "1.0.0" },
        "node_modules/maybe": { version: "1.0.0", optional: true },
        "node_modules/shared": { version: "1.0.0", optional: true },
      },
    })
  })

  it("is packed from stripped files, which are then put back", () => {
    const root = checkout()
    const before = read(root)
    let packed: string[] = []
    const deps = { mkdtempSync: () => path.join(root, "out"), tmpdir: () => root, rmSync: vi.fn(), execFileSync: () => { packed = read(root); return "p-1.0.0.tgz\n" } }
    expect(packCurrentRepo(deps, root).tarballPath).toBe(path.join(root, "out", "p-1.0.0.tgz"))
    expect(packed.join()).not.toContain("tool")
    expect(read(root)).toEqual(before)

    expect(() => packCurrentRepo({ ...deps, execFileSync: () => { throw new Error("pack failed") } }, root)).toThrow("pack failed")
    expect(read(root)).toEqual(before)
  })

  it("keeps every production package this repository's lockfile lists, and none of its development tools", () => {
    const repo = path.resolve(__dirname, "../../..")
    const whole = JSON.parse(fs.readFileSync(path.join(repo, "npm-shrinkwrap.json"), "utf8"))
    const names = Object.keys(productionLock(whole).packages)
    expect(names).toEqual(Object.keys(whole.packages).filter((name) => !whole.packages[name].dev))
    expect(names).not.toContain("node_modules/vitest")
    expect(names).toContain("node_modules/better-sqlite3")
  })

  it("is stripped in the release job, just before it is published", () => {
    const workflow = fs.readFileSync(path.resolve(__dirname, "../../../.github/workflows/coverage.yml"), "utf8")
    expect(workflow).toMatch(/run: node scripts\/production-lock\.cjs\n\n {6}- name: Publish @ouro\.bot\/cli\n/u)
    const root = checkout()
    stripDevelopmentTools(root)
    expect(read(root).join()).not.toContain("tool")
  })
})
