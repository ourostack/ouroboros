// `ouro msg` for the agents that run on ouro-v2: one turn there, and its reply here.
import { emitNervesEvent } from "../../nerves/runtime"
import { v2Missing } from "./cli-exec"
import type { OuroCliCommand, OuroCliDeps } from "./cli-types"
import { shellArg } from "./mcp-canary"
import { findV2Agent, hasBundle, noAgent, v1AgentsHere, v2AgentsHere, v2Runner } from "./v2-lifecycle"

// Origin: the agent session building #3238 chose 45 seconds on 2026-12-24, because Housesitter, the script that calls
// `ouro msg` most, stops it after 60 (src/recovery.mjs there). The turn goes on after the wait, so a wrong guess costs a
// second command and never an answer.
const REPLY_WAIT_MS = 45_000

interface TurnResult {
  status?: string
  text?: string
  approval?: { tool?: string; checkpoint_id?: string; digest?: string } | null
}

/** Sends the message to the ouro-v2 agent it names and says what came back; null when its messages go through the v1 daemon. */
export async function sendToV2Agent(command: Extract<OuroCliCommand, { kind: "message.send" }>, deps: OuroCliDeps): Promise<{ text: string; failed: boolean } | null> {
  const v2Agents = v2AgentsHere(deps)
  const v1Agents = v1AgentsHere(deps, v2Agents)
  const agent = findV2Agent(command.to, v2Agents, v1Agents)
  if (!agent) {
    if (v2Agents.length === 0 || v1Agents.includes(command.to) || hasBundle(command.to, deps)) return null
    throw noAgent(command.to, v2Agents, v1Agents)
  }
  const name = shellArg(agent.name)
  if (!agent.here) {
    // A turn here would start a second copy of an agent that may be running on another machine.
    throw Object.assign(
      new Error(`${agent.name} hasn't run on this machine, so nothing was sent. If this is where it should run, start it, then send this again: ouro up --agent ${name}`),
      { code: "no-agent" },
    )
  }

  const session = command.sessionId ?? "cli"
  const message = command.taskRef ? `${command.content}\n\nTask: ${command.taskRef}` : command.content
  // `--message=` because ouro-v2 would read a message that starts with `--` as a flag of its own.
  const args = ["run-turn", "--json", "--bundle", agent.bundleRoot, "--session", session, `--message=${message}`]
  const answer = await v2Runner(deps)(args, { withinMs: REPLY_WAIT_MS, leaveRunning: true })
  if (!answer) {
    throw v2Missing(`${agent.name} runs on ouro-v2`, "nothing was sent", `run-turn --bundle ${shellArg(agent.bundleRoot)} --message "<message>"`)
  }
  emitNervesEvent({
    component: "daemon",
    event: "daemon.v2_message_sent",
    message: "sent a message to an ouro-v2 agent",
    meta: { agent: agent.name, exitCode: answer.exitCode },
  })

  if (answer.exitCode === null) {
    return {
      text: `Sent. ${agent.name} is still working on it. Read the reply when it's done: ouro sessions --agent ${name} --show ${shellArg(session)}`,
      failed: false,
    }
  }
  const outcome = parsed(answer.stdout)
  if (answer.exitCode !== 0) {
    const { problem, fix } = outcome?.error ?? {}
    const why = problem ? [problem, fix && `Fix: ${fix}`].filter(Boolean).join("\n") : [answer.stdout, answer.stderr].map((part) => part.trim()).filter(Boolean).join("\n")
    return { text: `${agent.name} got the message, but its turn failed.\n${why || `ouro-v2 stopped with exit code ${answer.exitCode} and said nothing.`}`, failed: true }
  }
  return { text: outcome?.data ? replyText(agent.name, outcome.data) : answer.stdout.trim(), failed: false }
}

function parsed(stdout: string): { data?: TurnResult; error?: { problem?: string; fix?: string } } | null {
  try {
    return JSON.parse(stdout) as { data?: TurnResult; error?: { problem?: string; fix?: string } }
  } catch {
    return null
  }
}

function replyText(agent: string, turn: TurnResult): string {
  if (turn.approval) {
    return [
      `${agent} stopped to ask before it runs ${turn.approval.tool}. See what it would do: ouro approvals --agent ${shellArg(agent)}`,
      "Its person decides; the list gives the checkpoint and digest that `ouro approvals decide` needs.",
    ].join("\n")
  }
  if (turn.status === "completed") return turn.text || `${agent} finished and had nothing to say.`
  return [`${agent}'s turn ended early (${turn.status}).`, turn.text].filter(Boolean).join("\n")
}
