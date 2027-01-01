// `ouro msg` for the agents that run on ouro-v2: one turn there, and its reply here.
import { emitNervesEvent } from "../../nerves/runtime"
import { v2Missing } from "./cli-exec"
import type { OuroCliCommand, OuroCliDeps } from "./cli-types"
import { shellArg } from "./mcp-canary"
import { sayOuroOfATurn } from "./say-ouro"
import { DEFAULT_DAEMON_STATUS_TIMEOUT_MS } from "./socket-client"
import { findV2Agent, hasBundle, noAgent, v1AgentsHere, v2AgentsHere, v2Runner } from "./v2-lifecycle"

// Origin: the agent session building #3238 chose 45 seconds on 2026-12-24, because Housesitter, the script that calls
// `ouro msg` most, stops it after 60 (src/recovery.mjs there). The turn goes on after the wait, so a wrong guess costs a
// second command and never an answer.
const REPLY_WAIT_MS = 45_000

/** Discover support before sending: retrying a failed turn without the flags could send it twice. */
function turnFlags(stdout: string): string[] {
  let help: unknown
  try {
    help = JSON.parse(stdout)
  } catch {
    // Only JSON.parse is guarded. The caller records any omitted fields before sending.
    return []
  }
  const record = (value: unknown): value is Record<string, unknown> => typeof value === "object" && value !== null
  if (!record(help) || help.tool !== "ouro-v2" || !Array.isArray(help.commands)) return []
  const turn = help.commands.filter(record).find(command => command.name === "run-turn")
  if (!Array.isArray(turn?.flags)) return []
  return turn.flags.filter(record).flatMap(flag => flag.takes_value === true && typeof flag.name === "string" ? [flag.name] : [])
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
  const args = ["run-turn", "--bundle", agent.bundleRoot, "--session", session, `--message=${message}`]
  const run = v2Runner(deps)
  if (command.caller) {
    const help = await run(["help", "--json"], { withinMs: DEFAULT_DAEMON_STATUS_TIMEOUT_MS })
    const flags = help?.exitCode === 0 ? turnFlags(help.stdout) : []
    const omitted: string[] = []
    for (const [flag, value] of [["--from", command.caller.claimedName], ["--why", command.caller.why]] as const) {
      if (!value) continue
      if (flags.includes(flag)) args.push(`${flag}=${value}`)
      else omitted.push(flag)
    }
    if (omitted.length) {
      emitNervesEvent({
        level: "warn",
        component: "daemon",
        event: "daemon.v2_message_context_omitted",
        message: "ouro-v2 did not advertise these run-turn flags; sending the original message without them",
        meta: { omitted, helpExitCode: help?.exitCode },
      })
    }
  }
  const answer = await run(args, { withinMs: REPLY_WAIT_MS, leaveRunning: true })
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
    // A stop for approval prints no words, so it is named here: whoever reads it later must not leave it waiting.
    return {
      text: [
        `Sent. ${agent.name} is still working on it, so don't send it again. This prints how it ended: cat ${shellArg(answer.outputDir!)}/*`,
        `If it says awaiting_approval, a person has to decide first: ouro approvals --agent ${name}`,
      ].join("\n"),
      failed: false,
    }
  }
  if (answer.exitCode !== 0) {
    const why = [answer.stdout, answer.stderr].map((part) => part.trim()).filter(Boolean).join("\n")
    return { text: `No answer from ${agent.name}.\n${sayOuroOfATurn(why, agent.name) || `ouro-v2 stopped with exit code ${answer.exitCode} and said nothing.`}`, failed: true }
  }
  return { text: replyText(agent.name, session, answer.stdout), failed: false }
}

/** What ouro-v2's `<status>: <reply>` means for the sender. */
function replyText(agent: string, session: string, printed: string): string {
  const [, status, reply] = /^(\w+): ?(.*)$/s.exec(printed.trimEnd()) ?? [undefined, "completed", printed.trimEnd()]
  if (status === "completed") return reply || `${agent} finished and had nothing to say.`
  if (status === "awaiting_approval") {
    return `${agent} stopped to ask its person before it goes on. See what it wants to do, and how to decide: ouro approvals --agent ${shellArg(agent)}`
  }
  if (status === "in_progress") {
    return `${agent} has the message and will still answer it, so don't send it again. Read the conversation later: ouro sessions --agent ${shellArg(agent)} --show ${shellArg(session)}`
  }
  return [`${agent}'s turn ended early (${status}).`, reply].filter(Boolean).join("\n")
}
