import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { afterEach, describe, expect, it, vi } from "vitest"

const { findShortWaits, runCli } = require("../../../scripts/patient-waits-check.cjs")

describe("the check for test waits that give up too soon", () => {
  afterEach(() => { vi.restoreAllMocks() })

  it.each([
    ["a bare number", "await vi.waitFor(check, 5_000)", 5_000],
    ["an option", "await vi.waitUntil(check, { interval: 1, timeout: 2000 })", 2_000],
    ["a name", "const LIMIT = 900\nit('x', async () => { await vi.waitFor(check, { timeout: LIMIT }) })", 900],
    ["options kept under a name", "const options = { timeout: 800 }\nawait vi.waitFor(check, options)", 800],
    ["a product", "await vi.waitFor(check, { timeout: 5 * 1000 })", 5_000],
    ["a short-hand option", "const timeout = 600\nawait vi.waitFor(check, { timeout })", 600],
    ["the shorter of two", "await vi.waitFor(check, slow ? 60_000 : 700)", 700],
  ])("names a short limit written as %s", (_, source, ms) => {
    expect(findShortWaits(source, 30_000)).toEqual([expect.objectContaining({ ms })])
  })

  it.each([
    ["has no limit", "await vi.waitFor(check)\nawait vi.waitFor(check, { interval: 1 })"],
    ["has a limit as long as the shared one", "await vi.waitFor(check, 30_000)"],
    ["is marked", "await expect(vi.waitFor(check, 20)).rejects.toThrow() // meant to run out"],
    ["has a limit it can't read", "await vi.waitFor(check, limitFor(check))"],
    ["is only text", "const source = 'vi.waitFor(check, 20)'"],
  ])("says nothing of a wait that %s", (_, source) => {
    expect(findShortWaits(source, 30_000)).toEqual([])
  })

  it("warns on the line in a pull request, and fails nothing", () => {
    const root = mkdtempSync(join(tmpdir(), "patient-waits-"))
    try {
      mkdirSync(join(root, "src/__tests__/test-helpers"), { recursive: true })
      writeFileSync(join(root, "src/__tests__/test-helpers/patient-waits.ts"), "export const PATIENCE_MS: number = 30 * 1000\n")
      writeFileSync(join(root, "src/__tests__/late.test.ts"), "\nawait vi.waitFor(check, 50)\n")
      const said = vi.spyOn(console, "log").mockImplementation(() => {})
      const exitCode = process.exitCode
      runCli(root, { GITHUB_ACTIONS: "true" })
      expect(said.mock.calls[0][0]).toMatch(/^::warning file=src\/__tests__\/late\.test\.ts,line=2::This wait gives up after 50 ms/)
      expect(process.exitCode).toBe(exitCode)
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  })
})
