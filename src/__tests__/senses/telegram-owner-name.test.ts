import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, describe, expect, it, vi } from "vitest"

const root = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-owner-"))
vi.mock("../../heart/identity", async (importOriginal) => ({
  ...await importOriginal<typeof import("../../heart/identity")>(),
  getAgentRoot: (agentName: string) => path.join(root, `${agentName}.ouro`),
}))

import { ownerDisplayName } from "../../senses/telegram"
import { loadProduct } from "../../heart/product/active"
import { useSampleProduct } from "../test-helpers/sample-product"

function nameOwner(agentName: string, ownerName: string): void {
  fs.mkdirSync(path.join(root, `${agentName}.ouro`, "house"), { recursive: true })
  fs.writeFileSync(path.join(root, `${agentName}.ouro`, "house", "house.json"), JSON.stringify({ ownerName }))
}

afterEach(() => { for (const agent of ["caretaker", "slugger"]) fs.rmSync(path.join(root, `${agent}.ouro`), { recursive: true, force: true }) })

describe("Telegram owner display name, for a product's agent", () => {
  useSampleProduct()

  it("uses the name the product gives, not one core reads itself", () => {
    nameOwner("caretaker", "Ada")
    expect(ownerDisplayName("caretaker")).toBe("Sam")
  })
})

describe("Telegram owner display name, for an agent with no product", () => {
  afterEach(() => { loadProduct(undefined) })

  it("says Owner, whatever a house config in its bundle says", () => {
    nameOwner("slugger", "Ada")
    expect(ownerDisplayName("slugger")).toBe("Owner")
  })
})
