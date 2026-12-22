import { execFileSync } from "child_process"
import * as fs from "fs"
import * as path from "path"
import { describe, expect, it } from "vitest"
import { emitNervesEvent } from "../../nerves/runtime"

const repoRoot = path.resolve(__dirname, "../../..")

/** These read the status while they hold the bundle's sync lock, so no sync runs beside them. */
const HOLDS_THE_SYNC_LOCK = ["src/heart/sync.ts", "src/heart/daemon/agent-home.ts"]

describe("git status readers", () => {
  it("never take git's index lock, which a sync beside them needs", () => {
    emitNervesEvent({ component: "heart", event: "heart.git_status_readers_checked", message: "checked git status readers", meta: {} })
    const files = execFileSync("git", ["ls-files", "src/*.ts"], { cwd: repoRoot, encoding: "utf-8" })
      .split("\n")
      .filter((file) => file && !file.startsWith("src/__tests__/") && !HOLDS_THE_SYNC_LOCK.includes(file) && fs.existsSync(path.join(repoRoot, file)))
    const plain = files.filter((file) => /\[\s*"status",\s*"(--porcelain|--short|-s)/.test(fs.readFileSync(path.join(repoRoot, file), "utf-8")))
    expect(plain, "pass \"--no-optional-locks\" before \"status\"").toEqual([])
  })
})
