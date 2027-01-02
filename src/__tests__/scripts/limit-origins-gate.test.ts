import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { execFileSync } from "node:child_process"

import { afterEach, describe, expect, it, vi } from "vitest"

const { checkLimits, findLimits, runCli, shrink, unowned } = require(
  path.resolve(__dirname, "../../../scripts/limit-origins-gate.cjs"),
)

const ORIGIN = "// 15 min: Ari 12-22, above the longest shell call; guess, not measured"
const names = (source: string, file = "a.rs") => unowned(findLimits(file, source)).map((limit: { name: string }) => limit.name)

describe("limit origins gate", () => {
  afterEach(() => { vi.restoreAllMocks() })

  it("finds a limit by its constant's name, in Rust and TypeScript", () => {
    expect(names("pub const MAX_WAKES: u64 = 100;\nconst GIT_LIMIT: Duration = X;\nstatic TOKEN_BUDGET: u32 = 9;\nconst RETRIES: u8 = 3;"))
      .toEqual(["MAX_WAKES", "GIT_LIMIT", "TOKEN_BUDGET"])
    expect(names("export const MAX_TURNS = 48\nconst FILE_CAP = 2", "a.ts")).toEqual(["MAX_TURNS", "FILE_CAP"])
  })

  it("finds a limit filled in for a value nobody gave", () => {
    expect(names("let max_steps = given.unwrap_or(24);")).toEqual(["fallback 24"])
    expect(names("let steps = given\n    .get(\"max_steps\")\n    .unwrap_or(DEFAULT_STEPS);")).toEqual(["fallback DEFAULT_STEPS"])
    expect(names("let budget = given.unwrap_or_default();")).toEqual(["fallback default"])
    expect(names("let timeout = given.unwrap_or_else(|| 300);")).toEqual(["fallback 300"])
    expect(names("impl Default for Scope {\n    fn default() -> Self {\n        Self {\n            max_tokens: Some(160_000),\n            name: 12,\n        }\n    }\n}\nlet max_tokens: 5,"))
      .toEqual(["Scope.max_tokens"])
    expect(names("fn default_max_steps() -> u32 {\n    24\n}")).toEqual(["default_max_steps"])
  })

  it("leaves alone what limits nothing", () => {
    expect(names([
      "let max_ms = u64::try_from(x).unwrap_or(u64::MAX);",
      "let count = seen.unwrap_or(12);",
      "let attempts = seen.unwrap_or(0);",
      "let limit = found.unwrap_or(STATUS_IDLE);",
      "let label = max_label.trim().unwrap_or_default();",
      "// const MAX_IN_A_COMMENT: u8 = 2;",
      "#[cfg(test)]",
      "mod tests {",
      "    const MAX_IN_A_TEST: u8 = 2;",
      "}",
    ].join("\n"))).toEqual([])
  })

  it("accepts an origin beside the limit, above it, or on the constant it uses", () => {
    expect(names(`const MAX_WAIT: u64 = 15; ${ORIGIN}`)).toEqual([])
    expect(names(`/// How long to wait.\n${ORIGIN}\n#[allow(dead_code)]\nconst MAX_WAIT: u64 = 15;`)).toEqual([])
    expect(names(`/**\n * 48: Ari 2026-12-22, one per half hour;\n * measured on Slugger\n */\nconst MAX_WAIT = 48`, "a.ts")).toEqual([])
    expect(names(`${ORIGIN}\nconst MAX_WAIT: u64 = 15;\nlet timeout = given.unwrap_or(crate::MAX_WAIT);`)).toEqual([])
  })

  it("refuses an origin that leaves out who, when, why or how sure", () => {
    for (const comment of [
      "// The longest wait.",
      "// 15 min: 12-22, above the longest call; guess",
      "// 15 min: Ari, above the longest call; guess",
      "// 15 min: Ari 12-22; guess",
      "// 15 min: Ari 12-22, above the longest call",
    ]) expect(names(`${comment}\nconst MAX_WAIT: u64 = 15;`), comment).toEqual(["MAX_WAIT"])
  })

  it("reads files with Windows line endings the same", () => {
    expect(names(`${ORIGIN}\r\nconst MAX_WAIT: u64 = 15;\r\n`)).toEqual([])
    expect(names("impl Default for Scope {\r\n            max_tokens: Some(160_000),\r\n}\r\nlet max_tokens: 5,\r\n")).toEqual(["Scope.max_tokens"])
  })

  it("fails a new limit and a settled one still listed, and never lets the list grow", () => {
    const limits = findLimits("a.rs", "const MAX_A: u8 = 2;\nconst MAX_B: u8 = 2;")
    expect(checkLimits(limits, { "a.rs": { MAX_A: 1, MAX_B: 1 } })).toEqual({ errors: [], left: 2 })
    expect(checkLimits(limits, { "a.rs": { MAX_A: 1 } }).errors)
      .toEqual(["a.rs:2: MAX_B: who chose this? If nobody, delete it."])
    const stale = { "a.rs": { MAX_A: 2 }, "gone.rs": { MAX_C: 1 } }
    expect(checkLimits(limits, stale).errors).toHaveLength(3)
    expect(shrink(limits, stale)).toEqual({ "a.rs": { MAX_A: 1 } })
  })

  it("passes, shrinks and fails from the command line", () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "limit-origins-"))
    const list = path.join(root, "docs/unowned-limits.json")
    const code = path.join(root, "engine/a.rs")
    fs.mkdirSync(path.dirname(list))
    fs.mkdirSync(path.dirname(code))
    fs.writeFileSync(code, "const MAX_A: u8 = 2;\n")
    fs.writeFileSync(list, JSON.stringify({ "engine/a.rs": { MAX_A: 1, MAX_OLD: 1 } }))
    execFileSync("git", ["init", "-q"], { cwd: root })
    execFileSync("git", ["add", "."], { cwd: root })
    const said: string[] = []
    vi.spyOn(console, "log").mockImplementation((line) => { said.push(line) })
    vi.spyOn(console, "error").mockImplementation((line) => { said.push(line) })

    expect(runCli([], root)).toBe(1)
    expect(said.join("\n")).toContain("MAX_OLD is settled")
    expect(runCli(["--write"], root)).toBe(0)
    expect(JSON.parse(fs.readFileSync(list, "utf8"))).toEqual({ "engine/a.rs": { MAX_A: 1 } })
    fs.appendFileSync(code, "const MAX_NEW: u8 = 2;\n")
    expect(runCli(["--write"], root)).toBe(1)
    expect(said.join("\n")).toContain("MAX_NEW: who chose this? If nobody, delete it.")
    fs.rmSync(root, { recursive: true })
  })
})
