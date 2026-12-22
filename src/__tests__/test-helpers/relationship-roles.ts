import { afterEach, beforeEach } from "vitest"
import type { ProductRelationships } from "../../heart/product/types"

/** The profile ids the Butler gives each role; a2a/escalation-wiring.test.ts holds the real product to them. */
export const RELATIONSHIP_FIXTURE = {
  owner: "sanctuary-owner",
  household: "sanctuary-household",
  event: "sanctuary-event",
  agentPeer: "sanctuary-agent-peer",
} as const satisfies ProductRelationships

/**
 * Loads, into the module graph the test is using now, a product that only says which profile holds which role. It runs no
 * agent a test would name, so everything else core does is core's own. Returns the unload for that same graph.
 */
export async function loadRelationshipRolesNow(): Promise<() => void> {
  const active = await import("../../heart/product/active")
  active.loadProduct("relationship-roles-fixture", () => ({
    product: { seamVersion: 1, id: "relationship-roles-fixture", agents: ["relationship-roles-fixture"], relationships: RELATIONSHIP_FIXTURE },
  }))
  return () => { active.loadProduct(undefined) }
}

/** Runs each test in the calling file with the roles above, for code that asks what a friend is to the agent. */
export function useRelationshipRoles(): void {
  let unload = (): void => {}
  beforeEach(async () => { unload = await loadRelationshipRolesNow() })
  afterEach(() => { unload() })
}
