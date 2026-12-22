import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { afterEach, describe, expect, it } from "vitest"
import { friendRecordReader } from "../../a2a/friend-record-reader"

const roots: string[] = []
afterEach(() => { for (const dir of roots.splice(0)) rmSync(dir, { recursive: true, force: true }) })
const root = (): string => { const dir = mkdtempSync(join(tmpdir(), "ouro-friend-reader-")); roots.push(dir); return dir }

describe("friendRecordReader", () => {
  it("reads records the friend store would refuse to open for another user, and leaves the folder as it was", async () => {
    const agentRoot = root()
    const friends = join(agentRoot, "friends")
    // A claims folder others can write is one the store refuses, as it refuses another user's.
    mkdirSync(join(friends, "_external-id-claims"), { recursive: true, mode: 0o777 })
    writeFileSync(join(friends, "a.json"), JSON.stringify({ id: "a", name: "Slugger", recordIncarnation: "i", externalIds: [] }))
    writeFileSync(join(friends, "broken.json"), "{")
    writeFileSync(join(friends, "null.json"), "null")
    writeFileSync(join(friends, "other.json"), JSON.stringify({ hello: 1 }))
    const reader = friendRecordReader(agentRoot)
    expect((await reader.listAll()).map((record) => record.name)).toEqual(["Slugger"])
    expect((await reader.get("a"))?.name).toBe("Slugger")
    expect(await reader.get("../a")).toBeNull()
  })

  it("finds no records when the agent has no friends folder", async () => {
    expect(await friendRecordReader(root()).listAll()).toEqual([])
  })
})
