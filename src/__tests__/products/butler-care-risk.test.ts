import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import { createCare } from "../../arc/cares"
import { useButlerProduct } from "../test-helpers/butler-product"

let root = ""
let agent = "butler"
vi.mock("../../heart/identity", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../heart/identity")>()),
  getAgentRoot: () => root,
  getAgentName: () => agent,
}))

const { continuityToolDefinitions } = await import("../../repertoire/tools-continuity")
const alert = { source: "sanctuary-health::Docker_critical_image_disk_utilization", incidentKey: "docker-image-disk-100pct-20260831T1427Z", classifiedRevision: "a".repeat(64) }

/** Closes a Care's only incident through the tool the agent uses, and returns the Care it answers with. */
async function close(incident: typeof alert): Promise<{ status: string }> {
  const care = createCare(root, {
    label: "Docker image disk", why: "writes fail", kind: "system", status: "active", salience: "high", steward: "mine", currentRisk: "full", nextCheckAt: null,
    relatedFriendIds: [], relatedAgentIds: [], relatedObligationIds: [], relatedEpisodeIds: [], incidentBindings: [incident],
  })
  const tool = continuityToolDefinitions.find((definition) => definition.tool.function.name === "care_manage")!
  return JSON.parse(await tool.handler({ action: "resolve_incident", id: care.id, source: incident.source, incidentKey: incident.incidentKey, expectedUpdatedAt: care.updatedAt, currentRisk: "" }) as string)
}

describe("the Butler's Docker disk alert explains its Care's risk", () => {
  useButlerProduct()
  beforeEach(() => {
    agent = "butler"
    root = fs.mkdtempSync(path.join(os.tmpdir(), "butler-care-"))
  })
  afterEach(() => fs.rmSync(root, { recursive: true, force: true }))

  it("closes the Care with the alert, and with no other incident", async () => {
    expect((await close(alert)).status).toBe("resolved")
    for (const other of [{ ...alert, source: "guard" }, { ...alert, incidentKey: "docker" }, { ...alert, classifiedRevision: "rev" }, { ...alert, correlationKey: "books" }]) {
      expect((await close(other)).status).toBe("active")
    }
  })

  it("leaves the Care open for an agent the Butler's product doesn't run", async () => {
    agent = "slugger"
    expect((await close(alert)).status).toBe("active")
  })
})
