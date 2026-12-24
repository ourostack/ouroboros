/**
 * The household agent the eval's cases run as: a product with a persona and nothing behind it. It has no tools of its
 * own, no gateway and no host, so a run measures the harness and the books CLI. It offers fewer tools than the Media Server
 * Butler did, so its scores start a new baseline: do not compare them with runs recorded while he was the agent. Its
 * bundle is `bundle/` here, a copy of the Media Server Butler's public starter bundle taken when he moved to
 * his own repository; his names (`sanctuary`, `sanctuary-owner`) stay because every recorded run carries them.
 *
 * The eval's agent image names this module in /opt/ouro/container-runtime.json (deploy/eval/container-runtime.json).
 */
import type { OuroProduct, ProductOwnerSession, ProductToolSelectionInput } from "../../heart/product/types"
import { emitNervesEvent } from "../../nerves/runtime"

/** The profile's own list decides what each turn is offered, from the harness's tools and what its MCP servers bring. */
function selectTools(input: ProductToolSelectionInput) {
  return input.relationshipScoped ? [...input.core, ...input.mcp] : []
}

/**
 * The settle-time checks the recorded runs had: a reply about a work is held to what the turn looked up (the `books`
 * command counts as a lookup; no media tool is offered here), and a request to be brief is honoured.
 */
const answerGates = { sourceGrounding: { command: /^books\s+(?:get|search|series|library\s+(?:find|search))\b/ }, brevity: true }

/**
 * Without an owner session a turn is an ordinary Telegram turn, with no answer checks and no approvals, and a run would
 * measure that instead of the owner's turn. There is no host here, so it offers no host commands and grounds no reply.
 */
const ownerSession: ProductOwnerSession = {
  profileId: "sanctuary-owner",
  collectToolReceipts: async (operation) => ({ result: await operation() }),
  groundedReply: (toolName) => { throw new Error(`the eval house has no grounded reply for ${toolName}`) },
  hostApprovals: { toolName: "no_host_command_tool", start: () => null },
  control: () => { throw new Error("the eval house has no local owner control") },
}

export const product: OuroProduct = {
  seamVersion: 1,
  id: "eval-house",
  agents: ["sanctuary"],
  tools: { definitions: [], relationshipScoped: true, select: selectTools },
  relationships: { owner: "sanctuary-owner", household: "sanctuary-household", event: "sanctuary-event", agentPeer: "sanctuary-agent-peer" },
  senses: { telegram: {
    needsMachineConfig: false,
    readiness: () => ({ configured: true, detail: "the eval drives the sense itself" }),
    repairHint: () => "Nothing to repair: the eval drives this sense itself.",
    ownerSession: async () => ownerSession,
    personality: "household-butler personality",
  } },
  evalHouse: async () => ({ agentName: "sanctuary", ownerProfileId: "sanctuary-owner", toolContext: { answerGates } }),
}

emitNervesEvent({ component: "eval", event: "eval.house_product_registered", message: "eval house product registered", meta: { agents: [...product.agents] } })
