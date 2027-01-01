import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"

import { afterEach, beforeEach, describe, expect, it } from "vitest"

const { runQuickGates } = require(path.resolve(__dirname, "../../../scripts/quick-gates.cjs"))

describe("quick gates", () => {
  let folder: string
  beforeEach(() => { folder = fs.mkdtempSync(path.join(os.tmpdir(), "quick-gates-")) })
  afterEach(() => { fs.rmSync(folder, { recursive: true, force: true }) })
  const gate = (name: string, source: string) => fs.writeFileSync(path.join(folder, name), source)

  it("runs the gates after one that fails, and gives each one's own words", () => {
    gate("a.cjs", 'console.error("a.rs:1: who chose this?"); process.exitCode = 1')
    gate("b.cjs", 'console.log("b: pass")')
    gate("c.cjs", 'console.error("c.rs:2: how is it told?"); process.exitCode = 1')
    expect(runQuickGates(["a.cjs", "b.cjs", "c.cjs"], folder)).toEqual({
      ok: false,
      messages: ["b: pass"],
      errors: ["a.rs:1: who chose this?", "c.rs:2: how is it told?"],
    })
  })

  it("fails a gate that ends badly without a word, and names it", () => {
    gate("silent.cjs", "process.exitCode = 3")
    expect(runQuickGates(["silent.cjs"], folder)).toEqual({ ok: false, messages: [], errors: ["silent.cjs: didn't finish"] })
  })
})
