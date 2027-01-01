import { execFileSync } from "child_process"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"

import { afterEach, beforeEach, describe, expect, it } from "vitest"

const script = path.resolve(__dirname, "../../../.github/scripts/typescript-checks.cjs")
const { READ, unread } = require(script) as { READ: string[]; unread: (file: string) => boolean }

let repo: string

const git = (...args: string[]): string =>
  execFileSync("git", ["-c", "user.name=t", "-c", "user.email=t@example.com", ...args], { cwd: repo, encoding: "utf8", stdio: "pipe" }).trim()

const commit = (files: Record<string, string | null>): string => {
  for (const [file, text] of Object.entries(files)) {
    const full = path.join(repo, file)
    if (text === null) fs.rmSync(full)
    else {
      fs.mkdirSync(path.dirname(full), { recursive: true })
      fs.writeFileSync(full, text)
    }
  }
  git("add", "-A")
  git("commit", "-qm", "c")
  return git("rev-parse", "HEAD")
}

const changed = (base: string): string => execFileSync(process.execPath, [script, "changed", base], { cwd: repo, encoding: "utf8", stdio: "pipe" }).trim()

describe("which changes the TypeScript checks can skip", { timeout: 30_000 }, () => {
  let base: string

  beforeEach(() => {
    repo = fs.mkdtempSync(path.join(os.tmpdir(), "typescript-checks-"))
    git("init", "-qb", "main")
    base = commit({ "src/a.ts": "a", "engine/crates/x/src/lib.rs": "x", [READ[1]]: "read", "changes/README.md": "how", "changes/old.md": "old" })
  })

  afterEach(() => fs.rmSync(repo, { recursive: true, force: true }))

  it("skips them for the engine and its change notes, and never when a file they read is among the changes", () => {
    commit({ "engine/crates/x/src/lib.rs": "y", "engine/crates/x/src/new.rs": "z", "changes/new.md": "note" })
    expect(changed(base)).toBe("typescript=false")
    commit({ [READ[1]]: "changed" })
    expect(changed(base)).toBe("typescript=true")
  })

  it("runs them when a file they read moved into the engine", () => {
    commit({ "src/a.ts": null, "engine/a.ts": "a" })
    expect(changed(base)).toBe("typescript=true")
  })

  it("runs them for a file outside those two folders, one that only begins like them included", () => {
    commit({ "engineering.md": "x" })
    expect(changed(base)).toBe("typescript=true")
  })

  it("runs them for a test in the engine, which Vitest would pick up", () => {
    commit({ "engine/tools/a.test.mjs": "a" })
    expect(changed(base)).toBe("typescript=true")
  })

  it("runs them when Git can't compare", () => {
    expect(changed("0000000000000000000000000000000000000001")).toBe("typescript=true")
  })

  it("leaves in the checkout exactly the files whose change would run them", () => {
    execFileSync(process.execPath, [script, "leave-out"], { cwd: repo, stdio: "pipe" })
    expect(git("ls-files").split("\n").filter((file) => fs.existsSync(path.join(repo, file)))).toEqual([READ[0], READ[1], "src/a.ts"].sort())
    expect(fs.existsSync(path.join(repo, "engine/crates/x"))).toBe(false)
  })

  it("lists only files the repository has", () => {
    const root = path.resolve(__dirname, "../../..")
    expect(READ.filter((file) => !fs.existsSync(path.join(root, file)))).toEqual([])
    expect(READ.filter(unread)).toEqual([])
  })
})
