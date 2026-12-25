import { getAgentName, getAgentRoot } from "../heart/identity"
import { listHomeBundleAgents } from "../heart/daemon/agent-discovery"
import { getDefaultHealthPath, readHealth } from "../heart/daemon/daemon-health"
import { unfinishedRuns } from "../heart/run-ledger"
import { emitNervesEvent } from "../nerves/runtime"
import { DEFAULT_DAEMON_SOCKET_PATH, sendDaemonCommand } from "../heart/daemon/socket-client"
import { withCode, type ToolContext, type ToolDefinition, type ToolErrorCard } from "./tools-base"

/**
 * `restart_runtime` is the agent-callable counterpart to `ouro down && ouro up`.
 *
 * Agents used to ask the human to restart their daemon over BlueBubbles because
 * they had no primitive to do it themselves. With launchctl's KeepAlive policy the
 * daemon auto-respawns on exit, so this tool simply sends `daemon.restart`:
 * the daemon logs the reason, runs its normal stop path, and exits — launchctl
 * brings it back. In dev mode (no launchctl) the daemon just exits; the
 * developer brings it back manually.
 *
 * Note on response delivery: when the daemon exits, the agent's process exits
 * with it. The agent will not see this tool's result — it experiences a fresh
 * boot on the other side. That's the expected UX: "I asked for a restart,
 * I came back fresh."
 */

interface RestartRuntimeArgs {
  reason: string
}

interface ReviveSenseArgs {
  agent?: unknown
  sense: string
  reason: string
}

/** Turns a restart would end, from every agent's run ledger, so it answers while the daemon doesn't. `ouro` chat runs in its own process. */
function whatARestartEnds(): Record<string, unknown> {
  const daemonStartedAt = readHealth(getDefaultHealthPath())?.startedAt ?? null
  const turns = listHomeBundleAgents().flatMap((name) => unfinishedRuns(getAgentRoot(name), daemonStartedAt ?? ""))
    .filter((run) => run.senseOrHabit !== "cli")
    .map(({ agent, triggerType, senseOrHabit, startedAt }) => ({ agent, triggerType, senseOrHabit, startedAt }))
  return { daemonStartedAt, turns }
}

async function restartRuntime(args: RestartRuntimeArgs, agentName: string, ctx?: ToolContext): Promise<string> {
  if (typeof args.reason !== "string" || args.reason.trim().length === 0) {
    return JSON.stringify({ error: "reason is required (one-line audit string)", code: "missing-reason" })
  }
  const reason = args.reason.trim()

  // The agent never sees a restart's reply, so what it would end comes first. With no memory of the turn, the call runs.
  if (ctx?.notesShown && !ctx.notesShown.has("restart_runtime")) {
    ctx.notesShown.add("restart_runtime")
    return JSON.stringify({
      requested: false,
      note: "Nothing has restarted yet. A restart stops every agent's senses and work on this machine: the turns below, plus any background shells and local coding sessions. The turns are those with no recorded ending since the daemon started, so yours may appear, even twice, and one that crashed may too. A failed or missing tool doesn't mean the daemon is down: report it, or use revive_sense for one stuck sense. To restart, call restart_runtime again.",
      ...whatARestartEnds(),
    })
  }

  emitNervesEvent({
    component: "repertoire",
    event: "repertoire.runtime_restart_requested",
    message: "agent requested runtime restart",
    meta: { agent: agentName, reason },
  })

  try {
    const response = await sendDaemonCommand(DEFAULT_DAEMON_SOCKET_PATH, {
      kind: "daemon.restart",
      reason,
      requestedBy: agentName,
    })
    return JSON.stringify({
      requested: response.ok,
      reason,
      detail: response.message ?? response.error ?? "daemon restart requested",
    })
  } catch (error) {
    return JSON.stringify({
      error: "failed to reach daemon socket",
      code: "daemon-unreachable",
      detail: error instanceof Error ? error.message : String(error),
    })
  }
}

async function reviveSense(args: ReviveSenseArgs, agentName: string): Promise<string> {
  if (args.agent !== undefined) {
    return withCode("cross-agent revive is unsupported; revive_sense can only revive this agent's own senses.", "cross-agent-unsupported")
  }
  if (typeof args.sense !== "string" || args.sense.trim().length === 0) {
    return JSON.stringify({ error: "sense is required (for example, 'bluebubbles')", code: "missing-sense" })
  }
  if (typeof args.reason !== "string" || args.reason.trim().length === 0) {
    return JSON.stringify({ error: "reason is required (one-line audit string)", code: "missing-reason" })
  }

  const sense = args.sense.trim()
  const reason = args.reason.trim()

  emitNervesEvent({
    component: "repertoire",
    event: "repertoire.sense_revive_requested",
    message: "agent requested sense revive",
    meta: { agent: agentName, sense, reason },
  })

  try {
    const response = await sendDaemonCommand(DEFAULT_DAEMON_SOCKET_PATH, {
      kind: "daemon.sense_revive",
      agent: agentName,
      sense,
      reason,
    })

    if (!response.ok) {
      if (response.error === "Unknown daemon command kind 'daemon.sense_revive'.") {
        return JSON.stringify({
          error: "daemon does not support this command; try restart_runtime",
          code: "revive-unsupported",
          detail: response.error,
          agent: agentName,
          sense,
        })
      }
      return JSON.stringify({
        error: response.error ?? "daemon failed to revive sense",
        code: "revive-failed",
        agent: agentName,
        sense,
      })
    }

    return JSON.stringify({
      revived: true,
      agent: agentName,
      sense,
      detail: response.message ?? "sense revive requested",
      snapshot: response.data,
    })
  } catch (error) {
    return JSON.stringify({
      error: "failed to reach daemon socket",
      code: "daemon-unreachable",
      detail: error instanceof Error ? error.message : String(error),
      agent: agentName,
      sense,
    })
  }
}

const MISSING_REASON_ERROR: ToolErrorCard = { code: "missing-reason", means: "reason is empty; every restart or revive needs a one-line reason for the audit log.", fix: "Call again with reason saying what is wedged and since when." }
const DAEMON_UNREACHABLE_ERROR: ToolErrorCard = { code: "daemon-unreachable", means: "The daemon's socket didn't answer, so no command reached it.", fix: "Don't retry in a loop; note the problem for the owner, since the daemon may already be down or restarting." }

export const runtimeToolDefinitions: ToolDefinition[] = [
  {
    tool: {
      type: "function",
      function: {
        name: "restart_runtime",
        description:
          "ask my runtime (the daemon hosting me) to restart itself. for when something is wedged — stale state, recovery queue jammed, version mismatch, or i just need a fresh boot. under launchctl the daemon auto-respawns, so i come back on the other side with a clean slate. takes a one-line reason that lands in the audit log. my first call in a turn restarts nothing: it shows the turns a restart would end and when the daemon last started. the same call again restarts, and i will NOT see that response — my process exits with the daemon and i wake up fresh.",
        parameters: {
          type: "object",
          properties: {
            reason: {
              type: "string",
              description: "one-line audit reason (e.g. 'bluebubbles recovery queue wedged for 4h', 'picking up daemon version update').",
            },
          },
          required: ["reason"],
        },
      },
    },
    handler: async (args, ctx) => {
      const agentName = getAgentName()
      return restartRuntime({ reason: args.reason }, agentName, ctx)
    },
    riskProfile: { mutates: "external_side_effect", risk: "high", reason: "restarts the hosting runtime" },
    ax: { id: "tool:restart_runtime", group: "turn-runtime", when: "Pick this only when the daemon itself is wedged for every chat, such as a jammed recovery queue. It restarts every sense, so one failing tool is that tool's error to fix.", effect: "write", errors: [
      MISSING_REASON_ERROR,
      DAEMON_UNREACHABLE_ERROR,
    ] },
  },
  {
    tool: {
      type: "function",
      function: {
        name: "revive_sense",
        description:
          "revive one of my managed senses after it has wedged, or to retry a crashed one now instead of at its next cooldown. this only works for my own senses, requires family trust, and sends the daemon a one-line reason for the audit log. use restart_runtime instead if the daemon is too old to support sense-level revive.",
        parameters: {
          type: "object",
          properties: {
            sense: {
              type: "string",
              description: "managed sense name to revive, for example 'bluebubbles'.",
            },
            reason: {
              type: "string",
              description: "one-line audit reason for the revive request.",
            },
          },
          required: ["sense", "reason"],
        },
      },
    },
    handler: async (args, ctx) => {
      if (ctx?.context?.friend?.trustLevel !== "family") {
        return withCode("revive_sense requires family trust before I can revive runtime senses.", "family-required")
      }
      const agentName = getAgentName()
      return reviveSense({ agent: args.agent, sense: args.sense, reason: args.reason }, agentName)
    },
    riskProfile: { mutates: "external_side_effect", risk: "high", reason: "revives a managed runtime sense" },
    ax: { id: "tool:revive_sense", group: "turn-runtime", when: "Pick this when one of your own senses, such as bluebubbles, is stuck or failed while the rest of the daemon is fine.", effect: "write", errors: [
      { code: "family-required", means: "The person in this conversation isn't family, and only family may revive senses.", fix: "Don't retry; tell the person a family member has to ask for this." },
      { code: "cross-agent-unsupported", means: "agent was passed, but revive_sense only revives this agent's own senses.", fix: "Call again without agent; another agent's sense is revived from that agent." },
      { code: "missing-sense", means: "sense is empty.", fix: "Call again with the sense's name, such as bluebubbles." },
      MISSING_REASON_ERROR,
      { code: "revive-unsupported", means: "The running daemon is too old to revive one sense.", fix: "Use restart_runtime instead, if a restart is justified." },
      { code: "revive-failed", means: "The daemon refused the revive; error gives its reason, such as no sense by that name.", fix: "Check the sense's name in the error and the daemon's status, then report it if the name is right." },
      DAEMON_UNREACHABLE_ERROR,
    ] },
  },
]
