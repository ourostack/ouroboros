// `ouro up`, `status`, `doctor` and `stop` for the agents that run on ouro-v2. ouro-v2 does the work, one agent at a
// time; this decides which agents a command means and says what happened to each, so one that fails doesn't hide the rest.
import * as fs from "fs"
import * as path from "path"
import { emitNervesEvent } from "../../nerves/runtime"
import { getAgentBundlesRoot, type AgentProvider } from "../identity"
import { v2Missing } from "./cli-exec"
import type { OuroCliDeps } from "./cli-types"
import type { DoctorCategory, DoctorCheck } from "./doctor-types"
import { shellArg } from "./mcp-canary"
import { sayOuro, sayOuroIn } from "./say-ouro"
import { agentsOnV2OnlyMachine, captureV2Command, findLiveV2Daemon, hasStartupOwnerFile, listChoosableAgents, listV2Agents, type V2Agent, type V2Answer, type V2Patience } from "./v2-daemon"

type V2Verb = "up" | "down" | "status" | "doctor"

export function bundlesRootOf(deps: OuroCliDeps): string {
  return deps.bundlesRoot ?? getAgentBundlesRoot()
}

export function v2AgentsHere(deps: OuroCliDeps, purpose?: "status"): V2Agent[] {
  return listV2Agents(bundlesRootOf(deps), deps.homeDir, purpose)
}

export function v1AgentsHere(deps: OuroCliDeps, v2Agents: V2Agent[]): string[] {
  const onV2 = new Set(v2Agents.map(({ name }) => name))
  return listChoosableAgents({ bundlesRoot: bundlesRootOf(deps) }).filter((name) => !onV2.has(name))
}

function codedError(code: string, message: string): Error {
  return Object.assign(new Error(message), { code })
}

/** The ouro-v2 agent `name`. A Mac's disk finds `ada.ouro` for "Ada", so v1 would take that name for one of its own. */
export function findV2Agent(name: string, v2Agents: V2Agent[], v1Agents: string[]): V2Agent | undefined {
  const exact = v2Agents.find((agent) => agent.name === name)
  if (exact || v1Agents.includes(name)) return exact
  return v2Agents.find((agent) => agent.name.toLowerCase() === name.toLowerCase())
}

export function hasBundle(name: string, deps: OuroCliDeps): boolean {
  return fs.existsSync(path.join(bundlesRootOf(deps), `${name}.ouro`))
}

export function noAgent(name: string, v2Agents: V2Agent[], v1Agents: string[]): Error {
  const names = [...v2Agents.map((agent) => agent.name), ...v1Agents].sort()
  return codedError("no-agent", `There is no agent named ${name} to run here. ${names.length > 0 ? `Agents here: ${names.join(", ")}.` : "There are no agents here."}`)
}

/** The ouro-v2 agent `name`, or null when it runs on v1; fails when no agent of that name can run here. */
function namedV2Agent(name: string, v2Agents: V2Agent[], v1Agents: string[], deps: OuroCliDeps): V2Agent | null {
  const found = findV2Agent(name, v2Agents, v1Agents)
  if (found) return found
  // v1's own commands also help an agent that isn't set up enough to run yet.
  if (v1Agents.includes(name) || (v2Agents.length === 0 && hasBundle(name, deps))) return null
  throw noAgent(name, v2Agents, v1Agents)
}

/** Asks ouro-v2 about one agent, and fails when ouro-v2 isn't installed. */
async function askV2(verb: V2Verb, agent: V2Agent, deps: OuroCliDeps, json = false): Promise<V2Answer> {
  const answer = await v2Runner(deps)([verb, ...(json ? ["--json"] : []), "--bundle", agent.bundleRoot])
  if (!answer) throw v2Missing(`${agent.name} runs on ouro-v2`, `\`ouro\` can't reach it`)
  return answer
}

/** What runs an ouro-v2 command and keeps its answer. */
export function v2Runner(deps: OuroCliDeps): NonNullable<OuroCliDeps["captureV2Command"]> {
  // The switch keeps a test that gives no stand-in away from a real agent on the machine that runs it.
  const real = (globalThis as Record<symbol, unknown>)[Symbol.for("ouro.test.noRealOuroV2")] ? async () => null : (args: string[], patience?: V2Patience) => captureV2Command(args, patience)
  return deps.captureV2Command ?? real
}

/** Refuses to make an agent on a Linux machine where ouro-v2 says it couldn't keep the agent's key. */
export async function refuseIfV2CannotKeepAKey(provider: AgentProvider, deps: OuroCliDeps): Promise<void> {
  if ((deps.platform ?? process.platform) !== "linux") return
  const answer = await v2Runner(deps)(["auth", "--provider", provider, "--can-keep", "--json"])
  let error: { code?: string; problem?: string } | undefined
  try {
    error = (JSON.parse(answer?.stderr || answer?.stdout || "{}") as { error?: typeof error }).error
  } catch {
    // An ouro-v2 from before --can-keep says so in words; saving the key then tells how it went.
  }
  if (error?.code !== "credential_error") return
  throw codedError("key-not-kept", `An agent made here couldn't start: ${error.problem}. Nothing was changed. Once that is fixed, run ouro hatch again.`)
}

function printed(answer: V2Answer, agent: V2Agent): string {
  return sayOuro([answer.stdout, answer.stderr].map((text) => text.trim()).filter(Boolean).join("\n"), agent.name)
}

/** What to say when ouro-v2 didn't do what was asked. */
function failure(agent: V2Agent, answer: V2Answer): string {
  // `--probe` shows ouro-v2's own words as they come, which `ouro up`, `stop` and `status` keep until it ends.
  const look = `ouro doctor --agent ${shellArg(agent.name)} --probe`
  if (answer.exitCode === null) return `ouro-v2 didn't answer in time, so whether ${agent.name} runs is unknown. See how it is: ${look}`
  return printed(answer, agent) || `ouro-v2 stopped with exit code ${answer.exitCode} and said nothing. See how it is: ${look}`
}

function indent(text: string): string {
  return text.split("\n").map((line) => `  ${line}`).join("\n")
}

function startIt(agent: V2Agent): string {
  return `ouro up --agent ${shellArg(agent.name)}`
}

/** Why an agent isn't expected to run on this machine, or null when it is. */
function notExpected(agent: V2Agent): string | null {
  if (!agent.enabled) return `${agent.name}: disabled`
  if (!agent.here) return `${agent.name}: hasn't run on this machine. Start it here: ${startIt(agent)}`
  return null
}

type StartProgress = Record<"startPhase" | "completePhase" | "failPhase", (label: string) => void>

/**
 * Starts the ouro-v2 agents `ouro up` means and says how each went; null when there are none. `leaveV1Alone` is set when
 * no v1 agent needs `ouro up` to go on: the v1 daemon would run no agent, and its launchd job can replace ouro-v2's.
 */
export async function startV2Agents(
  named: string | undefined,
  deps: OuroCliDeps,
  progress: StartProgress,
): Promise<{ text: string; leaveV1Alone: boolean } | null> {
  const all = v2AgentsHere(deps)
  if (named !== undefined) {
    const v1Agents = v1AgentsHere(deps, all)
    const agent = namedV2Agent(named, all, v1Agents, deps)
    if (agent) return { text: await startOne(agent, deps, progress), leaveV1Alone: true }
    const sharing = v1Agents.filter((name) => name !== named)
    return sharing.length > 0 && v1Agents.includes(named)
      ? { text: `${named} runs on v1, which starts every v1 agent here together: ${[named, ...sharing].sort().join(", ")}.`, leaveV1Alone: false }
      : null
  }
  const unattended = process.env.OURO_UNATTENDED === "1"
  const v2Only = agentsOnV2OnlyMachine(bundlesRootOf(deps)).length > 0
  const v1DaemonAlive = v2Only && await deps.checkSocketAlive(deps.socketPath)
  // An update pass restarts the v1 daemon it found running through this command, and waits for it to answer on the new
  // version. Leaving it on the old one would make the pass roll the release back, and every later one too.
  const updatePass = v1DaemonAlive && unattended
  if (v2Only) {
    emitNervesEvent({
      component: "daemon",
      event: "daemon.up_v2_only_machine",
      message: updatePass ? "every agent runs on ouro-v2, but an update restarts the v1 daemon it found running" : "every agent runs on ouro-v2, so ouro up left the v1 daemon alone",
      meta: { agents: all.map(({ name }) => name), v1DaemonAlive, updatePass },
    })
  }
  if (all.length === 0 || updatePass) return null
  const lines: string[] = []
  if (unattended) {
    // ouro-v2 updates and restarts its own agents. One that was stopped on purpose stays stopped.
    lines.push(`Left as they were, because this is an unattended update: ${all.map(({ name }) => name).join(", ")}.`)
  } else {
    for (const agent of all) lines.push(notExpected(agent) ?? await startOne(agent, deps, progress))
    if (v2Only) lines.push("If something seems off: ouro doctor")
  }
  if (v1DaemonAlive) lines.push("Ouro's v1 daemon is still running here, and no agent on this machine uses it. Stop it: ouro stop --v1")
  return { text: lines.join("\n"), leaveV1Alone: v2Only }
}

async function startOne(agent: V2Agent, deps: OuroCliDeps, progress: StartProgress): Promise<string> {
  const label = `starting ${agent.name}`
  progress.startPhase(label)
  let why: string
  try {
    const answer = await askV2("up", agent, deps)
    if (answer.exitCode === 0) {
      progress.completePhase(label)
      return printed(answer, agent) || `${agent.name}: started`
    }
    why = failure(agent, answer)
  } catch (error) {
    why = (error as Error).message
  }
  progress.failPhase(label)
  deps.setExitCode?.(1)
  return `${agent.name}: couldn't start.\n${indent(why)}`
}

const RUNNING = "is running"

/** What an agent with no live `daemon.json` is doing, or null when it has stopped. A leftover owner file proves nothing, so ouro-v2 is asked. */
async function stillHeld(agent: V2Agent, deps: OuroCliDeps): Promise<string | null> {
  if (!hasStartupOwnerFile(agent.bundleRoot)) return null
  const answer = await v2Runner(deps)(["status", "--json", "--bundle", agent.bundleRoot])
  const data = answer?.exitCode === 0 ? jsonData(answer.stdout) : null
  if (!data) return "couldn't be checked, so whether it runs is unknown"
  if (data.status === "starting" || data.status === "stopping") return `is ${data.status}`
  if (data.daemon_running !== true) return null
  return data.status === "not_answering" ? "is running but not answering" : RUNNING
}

interface AgentStatus {
  text: string
  json: Record<string, unknown>
  /** Whether it is meant to run on this machine. */
  expected: boolean
}

async function statusOf(agent: V2Agent, deps: OuroCliDeps, json: boolean): Promise<AgentStatus | null> {
  const running = findLiveV2Daemon(agent.bundleRoot) !== null
  const absent = running ? null : notExpected(agent)
  const skipped = absent ? { text: absent, json: { agent: agent.name, running: false, enabled: agent.enabled, here: agent.here }, expected: false } : null
  // On a first start, only ouro-v2 can verify that the process named beside the lock still owns it.
  if (skipped && !agent.verifyStartup && ((!agent.enabled && !agent.here) || !hasStartupOwnerFile(agent.bundleRoot))) return skipped
  const failed = (why: string, known: boolean): AgentStatus | null => {
    if (agent.verifyStartup) return null
    deps.setExitCode?.(1)
    return {
      text: `${agent.name}: couldn't be checked.\n${indent(why)}`,
      json: { agent: agent.name, running: known ? running : null, enabled: agent.enabled, here: agent.here, error: why },
      expected: true,
    }
  }
  try {
    const answer = await askV2("status", agent, deps, json)
    const partial = answer.exitCode === 1 ? partialStatus(answer, json) : null
    if (answer.exitCode !== 0 && partial === null) return failed(failure(agent, answer), answer.exitCode !== null)
    const stdout = partial ?? answer.stdout
    const told = (status: AgentStatus): AgentStatus => {
      if (partial !== null) deps.setExitCode?.(1)
      return status
    }
    if (json) {
      const data = jsonData(stdout)
      if (!data) return failed(`ouro-v2's answer made no sense. Ask again: ouro status --agent ${shellArg(agent.name)}`, true)
      const starting = data.status === "starting"
      if (agent.verifyStartup && !starting && data.daemon_running !== true) return null
      const live = !starting && (running || data.daemon_running === true)
      if (skipped && !starting && !live) return skipped
      return told({ text: "", json: { ...sayOuroIn(data, agent.name), agent: agent.name, running: live, enabled: agent.enabled, here: agent.here || starting || live }, expected: true })
    }
    // For a stopped agent, its first line and how to start it are said here in ouro's own words.
    const [headline, ...rest] = stdout.trimEnd().split("\n")
    const details = rest.filter((line) => !line.startsWith("  start it: "))
    const reported = running || /: daemon is (starting|stopping|not_answering)$/.test(headline!) || headline!.includes(" (daemon ")
    if (agent.verifyStartup && !reported) return null
    if (skipped && !reported) return skipped
    const first = reported || partial !== null ? headline! : `${agent.name}: stopped. Start it: ${startIt(agent)}`
    return told({ text: sayOuro([first, ...details].join("\n"), agent.name), json: {}, expected: true })
  } catch (error) {
    return failed((error as Error).message, true)
  }
}

/** The status ouro-v2 gives, with exit 1, when it couldn't read all of it; null when it gave an error instead. */
function partialStatus({ stdout, stderr }: V2Answer, json: boolean): string | null {
  // Its text goes to stderr, because it exits 1.
  if (!json) return /^agent .+: [^]*/m.exec(stderr)?.[0] ?? null
  return jsonData(stdout) !== null && (JSON.parse(stdout) as { state?: unknown }).state === "uncertain" ? stdout : null
}

/** The `data` of ouro-v2's JSON answer, or null when it isn't one. */
export function jsonData(stdout: string): Record<string, unknown> | null {
  try {
    const { data } = JSON.parse(stdout) as { data?: unknown }
    return typeof data === "object" ? data as Record<string, unknown> | null : null
  } catch {
    return null
  }
}

/** `ouro status --agent <name>` for an ouro-v2 agent, printed; null for any other. */
export async function v2AgentStatus(name: string, json: boolean, deps: OuroCliDeps): Promise<string | null> {
  const all = v2AgentsHere(deps, "status")
  const v1Agents = v1AgentsHere(deps, all)
  const agent = findV2Agent(name, all, v1Agents)
  if (!agent) {
    if (all.length === 0 || hasBundle(name, deps)) return null
    throw noAgent(name, all, v1Agents)
  }
  const status = await statusOf(agent, deps, json)
  if (!status) return null
  const text = json ? JSON.stringify(status.json, null, 2) : status.text
  deps.writeStdout(text)
  return text
}

/** Ask each candidate once. Where v1 also has agents, add the same verified replies to its answer. */
export async function v2MachineStatus(json: boolean, deps: OuroCliDeps, withUpdateLine: (text: string) => string): Promise<string | ((v1: string) => string)> {
  const agents = v2AgentsHere(deps, "status")
  const answers = await Promise.all(agents.map((agent) => statusOf(agent, deps, json)))
  const reported = new Set(agents.filter((_, i) => answers[i]).map((agent) => agent.name))
  const statuses = answers.filter((answer) => answer !== null)
  if (agentsOnV2OnlyMachine(bundlesRootOf(deps), reported).length === 0) {
    return (v1) => {
      if (statuses.length === 0) return v1
      if (json) return JSON.stringify({ ...JSON.parse(v1) as Record<string, unknown>, v2Agents: statuses.map((status) => status.json) }, null, 2)
      return [v1.trimEnd(), ...statuses.map((status) => status.text)].join("\n\n")
    }
  }
  if (json) {
    const expected = statuses.filter((status) => status.expected)
    const ok = expected.length > 0 && expected.every((status) => status.json.running === true && status.json.status !== "stopping")
    return JSON.stringify({ ok, v2Agents: statuses.map((status) => status.json) }, null, 2)
  }
  const lines = statuses.map((status) => status.text)
  if (await deps.checkSocketAlive(deps.socketPath)) lines.push("Ouro's v1 daemon is still running here, and no agent on this machine uses it. Stop it: ouro stop --v1")
  return withUpdateLine(lines.join("\n"))
}

/** What the ouro-v2 agents here add to `ouro doctor`, and which v1 checks still say something; null when only v1's do. */
export async function v2DoctorScope(
  named: string | undefined,
  category: string | undefined,
  deps: OuroCliDeps,
): Promise<{ checks: "all" | "cli" | "none"; agents: string[]; categories: DoctorCategory[] } | null> {
  const all = v2AgentsHere(deps)
  const agents = all.map(({ name }) => name)
  if (named !== undefined) {
    const agent = namedV2Agent(named, all, v1AgentsHere(deps, all), deps)
    return agent ? { checks: "none", agents, categories: [await doctorCategory(agent, deps)] } : all.length > 0 ? { checks: "all", agents, categories: [] } : null
  }
  if (all.length === 0) return null
  // Every category is one of v1's checks.
  if (category) return { checks: "all", agents, categories: [] }
  const v2Only = agentsOnV2OnlyMachine(bundlesRootOf(deps)).length > 0
  const categories = await Promise.all(all.map(async (agent): Promise<DoctorCategory> => {
    const absent = findLiveV2Daemon(agent.bundleRoot) ? null : notExpected(agent)
    if (absent) return { name: agent.name, checks: [{ label: absent.slice(agent.name.length + 2), status: "pass" }] }
    return await doctorCategory(agent, deps)
  }))
  return { checks: v2Only ? "cli" : "all", agents, categories }
}

/**
 * The ouro-v2 agents `ouro repair` means, and why it leaves the others alone. The agent named is repaired even when it is
 * off or hasn't run here; `named` for an agent on v1 gives none.
 */
export function v2RepairScope(named: string | undefined, deps: OuroCliDeps): { repair: V2Agent[]; skipped: string[] } {
  const all = v2AgentsHere(deps)
  if (named !== undefined) {
    const v1 = v1AgentsHere(deps, all)
    const agent = findV2Agent(named, all, v1)
    // v1's repair also explains an agent it can't read, and answers for any name where it runs every agent.
    if (!agent && all.length > 0 && !hasBundle(named, deps)) throw noAgent(named, all, v1)
    return { repair: agent ? [agent] : [], skipped: [] }
  }
  const absent = new Map(all.map((agent) => [agent, findLiveV2Daemon(agent.bundleRoot) ? null : notExpected(agent)]))
  return { repair: all.filter((agent) => absent.get(agent) === null), skipped: [...absent.values()].filter((why) => why !== null) }
}

/** ouro-v2 says nothing of an agent being stopped; null for one that runs or is turned off. */
export async function v2StoppedLine(agent: V2Agent, deps: OuroCliDeps): Promise<string | null> {
  if (!agent.enabled || findLiveV2Daemon(agent.bundleRoot)) return null
  const held = await stillHeld(agent, deps)
  if (held === RUNNING) return null
  return held ? `${agent.name} ${held}.` : `${agent.name} is stopped. Start it: ${startIt(agent)}`
}

/** Has ouro-v2 make its safe repairs, try each model and sense, and print the command for everything left. */
export function v2RepairLine(bundleRoot: string): string[] {
  return ["doctor", "--fix", "--probe", "--bundle", bundleRoot]
}

async function doctorCategory(agent: V2Agent, deps: OuroCliDeps): Promise<DoctorCategory> {
  let why: string
  try {
    // It exits 3 when something is wrong, and still answers in full.
    const answer = await askV2("doctor", agent, deps, true)
    const lines = doctorLines(answer.stdout, agent.name)
    if (lines) {
      // ouro-v2 checks a stopped agent's settings and says nothing of it being stopped.
      const held = findLiveV2Daemon(agent.bundleRoot) ? RUNNING : await stillHeld(agent, deps)
      const daemon: DoctorCheck[] = held === RUNNING ? []
        : [held ? { label: held, status: "warn" } : { label: "stopped", status: "warn", detail: `Start it: ${startIt(agent)}` }]
      return { name: agent.name, checks: [...daemon, ...lines] }
    }
    why = failure(agent, answer)
  } catch (error) {
    why = (error as Error).message
  }
  deps.setExitCode?.(1)
  return { name: agent.name, checks: [{ label: "ouro-v2 doctor", status: "fail", detail: why }] }
}

function doctorLines(stdout: string, agent: string): DoctorCheck[] | null {
  const lines = jsonData(stdout)?.lines
  if (!Array.isArray(lines)) return null
  return (lines as Array<{ area: string; ok: boolean; says: string; fix?: string | null }>)
    .map(({ area, ok, says, fix }) => ({ label: area, status: ok ? "pass" : "fail", detail: sayOuro(fix && !ok ? `${says.replace(/\.?$/, ".")} Fix: ${fix}` : says, agent) }))
}

const V1_SHARED = "the v1 daemon"

/**
 * Stops the ouro-v2 agents `ouro stop` means and says how each went, with `stopV1` set when the v1 daemon should stop
 * too; null when only the v1 daemon is meant. When several things run it asks which, so nobody stops one by surprise.
 */
export async function stopV2Agents(
  command: { agent?: string; all?: true; v1?: true },
  deps: OuroCliDeps,
): Promise<{ text: string; stopV1: boolean } | null> {
  if (command.v1) return null
  const all = v2AgentsHere(deps)
  const v1Agents = v1AgentsHere(deps, all)
  if (command.agent !== undefined) {
    const agent = namedV2Agent(command.agent, all, v1Agents, deps)
    if (agent) return { text: await stopAll([agent], deps), stopV1: false }
    if (!v1Agents.includes(command.agent)) throw noAgent(command.agent, all, v1Agents)
    if (v1Agents.length > 1) {
      throw codedError("which-agent", `${command.agent} shares the v1 daemon with ${v1Agents.filter((name) => name !== command.agent).join(", ")}, so it can't stop alone. Stop them all: ouro stop --v1`)
    }
    return null
  }
  const here = all.filter((agent) => agent.here)
  if (here.length === 0) return null
  const live = here.filter((agent) => findLiveV2Daemon(agent.bundleRoot) !== null)
  const v1Alive = await deps.checkSocketAlive(deps.socketPath)
  let chosen: { agents: V2Agent[]; v1: boolean }
  if (command.all) chosen = { agents: here, v1: v1Alive || deps.v1JobLoaded?.() === true }
  // Its daemon may be gone only for a moment: launchd starts one that keeps crashing again and again.
  else if (here.length === 1 && !v1Alive) chosen = { agents: here, v1: false }
  else if (live.length + Number(v1Alive) === 0) {
    const held = (await Promise.all(here.map(async (agent) => ({ agent, why: await stillHeld(agent, deps) })))).filter(({ why }) => why)
    const now = held.length > 0 ? held.map(({ agent, why }) => `${agent.name} ${why}.`).join(" ") : "Nothing is running here."
    return { text: `${now} To keep one that keeps crashing from starting again, name it: ouro stop --agent <${here.map(({ name }) => name).join("|")}>`, stopV1: false }
  }
  else if (live.length + Number(v1Alive) === 1) chosen = { agents: live, v1: v1Alive }
  else chosen = await askWhich(live, v1Alive, v1Agents, deps)
  if (chosen.agents.length === 0) return null
  return { text: await stopAll(chosen.agents, deps), stopV1: chosen.v1 }
}

async function stopAll(agents: V2Agent[], deps: OuroCliDeps): Promise<string> {
  const lines: string[] = []
  const stopped: V2Agent[] = []
  for (const agent of agents) {
    const { text, ok } = await stopOne(agent, deps)
    lines.push(text)
    if (ok) stopped.push(agent)
  }
  if (stopped.length === 1) lines.push(`Start ${stopped[0]!.name} again: ${startIt(stopped[0]!)}`)
  if (stopped.length > 1) lines.push("Start them again: ouro up")
  return lines.join("\n")
}

async function askWhich(live: V2Agent[], v1Alive: boolean, v1Agents: string[], deps: OuroCliDeps): Promise<{ agents: V2Agent[]; v1: boolean }> {
  const v1Label = `${V1_SHARED}${v1Agents.length > 0 ? `, which runs ${v1Agents.join(", ")}` : ""}`
  const choices = [
    ...live.map((agent) => ({ label: agent.name, words: [agent.name], run: `ouro stop --agent ${shellArg(agent.name)}`, agents: [agent], v1: false })),
    ...(v1Alive ? [{ label: v1Label, words: ["v1", ...v1Agents], run: "ouro stop --v1", agents: [], v1: true }] : []),
    { label: "all of them", words: ["all"], run: "ouro stop --all", agents: live, v1: v1Alive },
  ]
  const commands = choices.map(({ label, run }) => `  ${run}   stops ${label}`).join("\n")
  if (!deps.promptInput || deps.canAskPerson?.() === false) throw codedError("which-agent", `Several things run here, so nothing was stopped. Run one of these:\n${commands}`)
  const answer = (await deps.promptInput([
    "Which should stop?",
    ...choices.map(({ label }, index) => `${index + 1}. ${label}`),
    `Choose [1-${choices.length}] or type a name: `,
  ].join("\n"))).trim().toLowerCase()
  const chosen = choices.find(({ words }, index) => answer === String(index + 1) || words.some((word) => word.toLowerCase() === answer))
  if (!chosen) throw codedError("which-agent", `That isn't one of them, so nothing was stopped. Run one of these:\n${commands}`)
  return chosen
}

async function stopOne(agent: V2Agent, deps: OuroCliDeps): Promise<{ text: string; ok: boolean }> {
  let why: string
  try {
    const answer = await askV2("down", agent, deps)
    if (answer.exitCode === 0) return { text: printed(answer, agent) || `${agent.name}: stopped`, ok: true }
    why = failure(agent, answer)
  } catch (error) {
    why = (error as Error).message
  }
  deps.setExitCode?.(1)
  return { text: `${agent.name}: couldn't stop.\n${indent(why)}`, ok: false }
}
