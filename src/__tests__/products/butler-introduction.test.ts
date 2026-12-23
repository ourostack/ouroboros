import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

const roots = vi.hoisted(() => ({ agentRoot: "" }))
vi.mock("../../heart/identity", async (importOriginal) => ({ ...await importOriginal<typeof import("../../heart/identity")>(), getAgentRoot: () => roots.agentRoot }))

import { product } from "../../products/butler"

describe("how the Butler introduces himself to the owner's primary agent", () => {
  beforeEach(() => {
    roots.agentRoot = fs.mkdtempSync(path.join(os.tmpdir(), "butler-introduction-"))
    fs.mkdirSync(path.join(roots.agentRoot, "house"))
  })
  afterEach(() => { fs.rmSync(roots.agentRoot, { recursive: true, force: true }) })

  it("uses the owner's name from the household's own settings", () => {
    fs.writeFileSync(path.join(roots.agentRoot, "house", "house.json"), JSON.stringify({ ownerName: "Ada" }))
    expect(product.senses!.telegram!.introduction!("butler")).toEqual({
      name: "the Butler", from: "the Butler (Ada's house server)", owner: "Ada", why: "it is about the house, and the Butler reports to the owner",
    })
  })

  it("names nobody when the household hasn't said who the owner is", () => {
    expect(product.senses!.telegram!.introduction!("butler")).toMatchObject({ from: "the Butler (the owner's house server)", owner: "the owner" })
  })
})
