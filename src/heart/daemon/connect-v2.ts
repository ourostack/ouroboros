// `ouro connect` for an agent that runs on ouro-v2. What is connected comes from ouro-v2 itself: v1's vault items and
// runtime config, which the v1 menu reads, say nothing about it.
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { a2aKeyItem } from "../../a2a/vault-key"
import { emitNervesEvent } from "../../nerves/runtime"
import { getCredentialStore } from "../../repertoire/credential-access"
import { getMachineIdentityPath, readMachineIdentity } from "../machine-identity"
import { refreshMachineRuntimeCredentialConfig, refreshRuntimeCredentialConfig } from "../runtime-credentials"
import { agentBundleRoot, askForKey, canAskPerson, connectRefusal, createHumanCommandProgress, currentMachineId, executeConnectProviders, runCommandProgressPhase, runOnV2, v2Missing } from "./cli-exec"
import { normalizeConnectTarget } from "./cli-parse"
import type { ConnectTarget, OuroCliCommand, OuroCliDeps } from "./cli-types"
import { shellArg } from "./mcp-canary"
import { sayOuro, sayOuroIn } from "./say-ouro"
import { renderTerminalWizard, type TerminalWizardItem, type TerminalWizardNextStep } from "./terminal-ui"
import { readJsonObject } from "./v2-bundle"
import { V2_PROVIDERS, v2AuthArgs } from "./v2-daemon"
import { v2Runner } from "./v2-lifecycle"

const GUIDE = "https://github.com/ourostack/ouroboros/blob/main/docs/migrations/v1-to-v2-cutover.md"
const VOICE_GUIDE = `${GUIDE}#36-voice-sense-voice`

/** A channel ouro-v2 talks through: a program of its own, which the guide says how to set up. */
interface Channel {
  target: ConnectTarget
  label: string
  /** What ouro-v2 calls it; iMessage goes by either name. */
  senses: string[]
  guide: string
}

const CHANNELS: Channel[] = [
  { target: "bluebubbles", label: "iMessage", senses: ["imessage", "bluebubbles"], guide: `${GUIDE}#32-imessage-sense-sense-imessage` },
  { target: "teams", label: "Teams", senses: ["teams"], guide: `${GUIDE}#33-thin-teams-sense-sense-teams` },
  { target: "mail", label: "Mail", senses: ["mail"], guide: `${GUIDE}#34-hosted-mail-sense-sense-mail--retiring-embedded-smtp` },
  { target: "telegram", label: "Telegram", senses: ["telegram"], guide: `${GUIDE}#39-telegram-sense-telegram` },
  { target: "voice", label: "Voice", senses: ["voice"], guide: VOICE_GUIDE },
  { target: "a2a", label: "Other agents (A2A)", senses: ["a2a"], guide: `${GUIDE}#35-agent-to-agent-sense-sense-a2a--moving-the-v1-key` },
]

type ConnectCommand = Extract<OuroCliCommand, { kind: "connect" }>

/** How a channel is set up that ouro-v2 sets up itself. */
interface Installer {
  /** The menu's words for it while it is off. */
  off: string
  /** What `ouro connect <channel>` needs besides to set it up again while it is on. */
  again: string
  /** What another run is for once it works, before the command. */
  toChange: string
  /** What that run needs, when it isn't what setting it up again needs. */
  changedBy?: string
  /** What setting it up again needs, before the command. */
  withIt: string
  /** Whether setting it up needs an answer from someone. */
  asks: boolean
  /** Whether this command brings what that needs. */
  given: (command: ConnectCommand) => boolean
  run: (agent: string, command: ConnectCommand, deps: OuroCliDeps) => Promise<string>
  /** What to say of it once it works. */
  about?: (agent: string, deps: OuroCliDeps) => Promise<string>
}

const INSTALLERS: Partial<Record<ConnectTarget, Installer>> = {
  bluebubbles: {
    off: "Off. It needs BlueBubbles (bluebubbles.app), which passes on this Mac's Messages.",
    again: "--api-key-file <path, or /dev/stdin>",
    toChange: "When BlueBubbles' password changes, run",
    withIt: "To set it up again with BlueBubbles' password",
    asks: true,
    given: (command) => command.apiKeyFile !== undefined || command.serverUrl !== undefined || command.port !== undefined,
    run: connectIMessage,
  },
  teams: {
    off: "Off. It needs a bot of its own in Azure (portal.azure.com, Azure Bot).",
    again: "--api-key-file <path, or /dev/stdin>",
    toChange: "To give it a new client secret, run",
    withIt: "To set it up again with its bot's client secret",
    asks: true,
    given: (command) => command.apiKeyFile !== undefined || teamsFlag(command) !== undefined,
    run: connectTeams,
  },
  mail: {
    off: "Off. It gives the agent an address of its own, and needs the mail service's token.",
    again: "--api-key-file <path, or /dev/stdin>",
    toChange: "To change who it may write to, run",
    changedBy: "--may-write <address or domain>, once for each, or `nobody`. That replaces the list. When the mail service's token changes, run it with --api-key-file <path>",
    withIt: "To set it up again with the mail service's token",
    asks: true,
    given: (command) => command.apiKeyFile !== undefined || command.serverUrl !== undefined || command.port !== undefined || mailFlag(command) !== undefined,
    run: connectMail,
    about: async (agent, deps) => `${mailAddress(agent, deps)}${mayWrite(agent, deps)}`,
  },
  voice: {
    off: "Off. It lets people phone the agent, and needs a Twilio number and an OpenAI key.",
    again: "--api-key-file <path, or /dev/stdin>",
    toChange: "To give it a new Twilio auth token or OpenAI key, run",
    withIt: "To set it up again with its Twilio auth token and OpenAI key",
    asks: true,
    given: (command) => command.apiKeyFile !== undefined || voiceFlag(command) !== undefined,
    run: connectVoice,
  },
  telegram: {
    off: "Off. It needs a bot of its own, which @BotFather in Telegram makes.",
    again: "--api-key-file <path, or /dev/stdin>",
    toChange: "To give it another bot, run",
    withIt: "To set it up again with its bot's token",
    asks: true,
    given: (command) => command.apiKeyFile !== undefined,
    run: connectTelegram,
  },
  a2a: {
    off: "Off. It lets other agents write to this one.",
    again: "--public-url <https address that leads here>",
    toChange: "For agents on other machines, or when that address changes, run",
    withIt: "To set it up again",
    asks: false,
    given: (command) => a2aFlag(command) !== undefined,
    run: connectA2A,
    about: a2aCard,
  },
}

/** Where launchd runs its programs, ouro-v2 sets these channels up itself; every other one is still set up by hand. */
function installerFor(channel: Channel): Installer | undefined {
  return process.platform === "darwin" ? INSTALLERS[channel.target] : undefined
}

/** The menu's numbered rows, in order. The numbers, the typed names and the printed commands all come from this list. */
const ROWS: Array<{ target: ConnectTarget; word: string }> = [
  { target: "providers", word: "providers" },
  { target: "search", word: "search" },
  ...CHANNELS.map(({ target }) => ({ target, word: wordFor(target) })),
]

/** The name of a connection in the commands ouro prints. */
function wordFor(target: ConnectTarget): string {
  return target === "bluebubbles" ? "imessage" : target
}

/** `elsewhere` is the other machine that has it, or had it last. */
type Row = Pick<TerminalWizardItem, "status" | "summary" | "command"> & { elsewhere?: string }

interface V2Data {
  lanes?: Array<{ lane: string; provider: string; model: string; answered_ms: number | null; error: string | null; fallback?: boolean; busy?: boolean }>
  unset?: string[]
  /** Each tested provider, with why it wouldn't list its models when it wouldn't. */
  providers?: Array<{ provider: string; error: string | null }>
  diagnostics?: Array<{ severity?: string; code?: string; message?: string }>
  self_healing?: { imessage_probe?: { reachable?: boolean; unproven_for_ms?: number | null } | null }
  senses?: Array<{ id?: string; enabled?: boolean; sense?: string; ok?: boolean | null; code?: string | null; says?: string; fix?: string; runs_on?: string | null; incoming?: "usual" | "quiet" | "unproven" | null; unread?: boolean }>
  configured?: boolean
}

type AskV2 = (...args: string[]) => Promise<{ data: V2Data; problem: string }>

function v2Asker(agent: string, deps: OuroCliDeps): AskV2 {
  const bundleRoot = agentBundleRoot(agent, deps)
  return async (...args) => {
    const line = [...args, "--json", "--bundle", bundleRoot]
    const answer = await v2Runner(deps)(line)
    if (!answer) throw v2Missing(`${agent} runs on ouro-v2`, "its connections can't be read and nothing was changed")
    try {
      const said = JSON.parse(answer.stdout) as { data?: V2Data | null; error?: { problem?: string; message?: string } | null }
      return { data: sayOuroIn(said.data ?? {}, agent), problem: sayOuro(said.error?.problem ?? said.error?.message ?? "", agent) }
    } catch {
      return { data: {}, problem: sayOuro((answer.stderr || answer.stdout).trim(), agent) || `ouro-v2 stopped with exit code ${answer.exitCode} and said nothing` }
    }
  }
}

/** The part of a provider's error that says what is wrong, short enough for a menu row. */
function short(text: string): string {
  const line = text.replace(/\s+/g, " ").replace(/^invalid request or response: /, "").trim()
  return line.length > 110 ? `${line.slice(0, 107)}...` : line
}

/** What doctor says of a channel, as a sentence of its own. */
function sentence(says: string): string {
  return /[.!?]$/.test(says) ? says : `${says}.`
}

async function providersRow(agent: string, ask: AskV2): Promise<Row> {
  const { data, problem } = await ask("models", "--test")
  const lanes = (data.lanes ?? []).filter((lane) => !lane.fallback)
  const name = shellArg(agent)
  if (lanes.length === 0) {
    const old = problem.includes("does not accept --test")
    return old
      ? { status: "needs attention", summary: "Not tested: the ouro-v2 here is too old to test a model.", command: "ouro update" }
      : { status: "needs attention", summary: `Not tested: ${short(problem) || "no lane has a model"}`, command: `ouro auth verify --agent ${name}` }
  }
  const failing = lanes.find((lane) => lane.answered_ms === null)
  if (failing) {
    // A busy provider may turn the listing away too.
    const refused = !failing.busy && data.providers?.some((one) => one.provider === failing.provider && one.error)
    return {
      status: "needs attention",
      summary: `${failing.lane}: ${failing.provider} / ${failing.model} didn't answer: ${short(failing.error ?? "no reason given")}`,
      // A provider that lists its models took the credential, so signing in again wouldn't help. The test names the fix:
      // another model, more credit, or a provider ouro-v2 has.
      command: refused && (V2_PROVIDERS as readonly string[]).includes(failing.provider)
        ? `ouro auth --agent ${name} --provider ${failing.provider}`
        : `ouro models --test --agent ${name} --lane ${failing.lane}`,
    }
  }
  const unset = data.unset?.[0]
  if (unset) return { status: "needs attention", summary: `The ${unset} lane has no model.`, command: `ouro use --agent ${name} --lane ${unset} --provider <provider> --model <model>` }
  return { status: "ready", summary: lanes.map((lane) => `${lane.lane}: ${lane.provider} / ${lane.model} answered just now`).join("; ") }
}

/** Which credentials a web search could use, in the order ouro-v2 tries them (engine/crates/ouro-hands/src/search.rs). */
async function searchSources(ask: AskV2): Promise<string[]> {
  const sources: Array<[string, string]> = [["github-copilot", "its GitHub Copilot sign-in"], ["brave-search", "a Brave Search key"], ["tavily", "a Tavily key"]]
  const kept = await Promise.all(sources.map(async ([provider]) => (await ask("auth", "--provider", provider, "--check")).data.configured === true))
  return sources.filter((_, index) => kept[index]).map(([, label]) => label)
}

async function searchRow(agent: string, ask: AskV2): Promise<Row> {
  const [first, ...rest] = await searchSources(ask)
  if (first) return { status: "attached", summary: `Searches with ${[first, ...rest].join(", then ")}. Not tested just now.` }
  return { status: "not attached", summary: "Finds encyclopedia articles only. A Tavily or Brave Search key adds the whole web.", command: `ouro connect search --agent ${shellArg(agent)}` }
}

/** What ouro-v2 says about each of its channels: whether it is on, and how it is when it is. */
interface Senses {
  on: Set<string>
  checked: Checked[]
  /** Why there is nothing to tell from, when there isn't. */
  unread: string
}

type Checked = NonNullable<V2Data["senses"]>[number] & { unproven?: boolean }

/** iMessage can be connected while BlueBubbles refuses every text, which doctor says outside its list of senses. */
function iMessage(sense: Checked, { diagnostics, self_healing }: V2Data): Checked {
  if (!sense.ok && sense.ok !== null) return sense
  const fault = diagnostics?.find(({ code, severity }) => code?.startsWith("imessage_") && (severity === "warning" || severity === "error"))
  if (fault) return { ...sense, ok: false, runs_on: null, code: fault.code, says: fault.message }
  const probe = self_healing?.imessage_probe
  if (probe?.reachable === false) return { ...sense, unproven: true, says: `${sentence(sense.says!)} Not proven: its health check gave no answer, as while it restarts.` }
  if (typeof probe?.unproven_for_ms === "number") return { ...sense, unproven: true, says: `${sentence(sense.says!)} Not proven yet: no text has come in since it last failed or started.` }
  return sense
}

/** With the ids of one channel, doctor also has that channel try the service it stands for. */
async function readSenses(ask: AskV2, proving: string[] = []): Promise<Senses> {
  const [senses, plain] = await Promise.all([ask("senses"), ask("doctor")])
  const on = new Set((senses.data.senses ?? []).filter((sense) => sense.enabled).map((sense) => sense.id!))
  const tried = proving.find((id) => on.has(id))
  const proven = tried && await ask("doctor", "--sense", tried)
  // An ouro-v2 too old to try one channel still says what it knows.
  const doctor = proven && proven.data.senses ? proven : plain
  return {
    on,
    checked: (doctor.data.senses ?? []).map((sense) => (CHANNELS[0]!.senses.includes(sense.sense!) ? iMessage(sense, doctor.data) : sense)),
    unread: !senses.data.senses ? senses.problem : !doctor.data.senses ? doctor.problem : "",
  }
}

function isOn(names: string[], on: Set<string>): boolean {
  return names.some((name) => on.has(name))
}

/** Whether ouro-v2 has yet to set this channel up here. One that v1 left on under its own name counts too. */
function notSetUp(agent: string, { senses, target }: Channel, { on, unread }: Senses, row: Row & { works: boolean }, deps: OuroCliDeps): boolean {
  if (unread || row.works || row.elsewhere) return false
  // v1 calls Teams, mail and voice by the same names. Only a job here says that ouro-v2 runs one on this Mac.
  return !on.has(senses[0]!) || ((target === "teams" || target === "mail" || target === "voice") && row.command!.startsWith("ouro repair") && !jobHere(`sense-${target}`, agent, deps))
}

/** A channel's state, and whether it needs someone to do something about it. */
function channelRow(agent: string, names: string[], { on, checked, unread }: Senses): Row & { works: boolean } {
  const name = shellArg(agent)
  const doctor = `ouro doctor --agent ${name}`
  if (unread) return { works: false, status: "needs attention", summary: `Couldn't be checked: ${short(unread)}`, command: doctor }
  if (!isOn(names, on)) return { works: false, status: "not attached", summary: "Off." }
  const found = checked.find((sense) => names.includes(sense.sense!))
  if (!found) return { works: false, status: "needs attention", summary: "On, and doctor says nothing about it.", command: doctor }
  if (found.ok && found.runs_on) return { works: true, status: "ready", summary: `Runs on ${found.runs_on}, so leave it off here.`, elsewhere: found.runs_on }
  if (found.ok || (found.ok === null && found.unread && !found.code)) return { works: true, status: found.unproven || found.unread || ["quiet", "unproven"].includes(found.incoming!) ? "attached" : "ready", summary: sentence(found.says!) }
  if (found.code === "daemon_not_running") return { works: false, status: "needs attention", summary: `On, but ${agent} isn't running here.`, command: `ouro up --agent ${name}` }
  // What only a person can put right, as opening the app the channel stands on. Other fixes are commands, which doctor gives.
  const fix = found.code === "sense_probe_failed" && found.fix && !found.fix.includes("ouro-v2") ? ` To fix it, ${sentence(found.fix).replace(/^[A-Z](?=[a-z])/, (letter) => letter.toLowerCase())}` : ""
  // Repair restarts the channel's own job, or the daemon when that has no socket for its channels; doctor alone would only name that repair.
  return { works: false, status: "needs attention", summary: `${sentence(found.says!)}${fix}`, command: ["sense_disconnected", "daemon_has_no_sense_socket"].includes(found.code!) ? `ouro repair --agent ${name}` : doctor, ...(found.runs_on ? { elsewhere: found.runs_on } : {}) }
}

async function readMenu(agent: string, deps: OuroCliDeps): Promise<{ items: TerminalWizardItem[]; others: TerminalWizardItem[] }> {
  const ask = v2Asker(agent, deps)
  const [providers, search, senses] = await Promise.all([providersRow(agent, ask), searchRow(agent, ask), readSenses(ask)])
  const known = new Set(CHANNELS.flatMap((channel) => channel.senses))
  return {
    items: [
      { key: "1", label: "Providers", ...providers },
      { key: "2", label: "Web search", ...search },
      ...CHANNELS.map((channel, index) => {
        const found = channelRow(agent, channel.senses, senses)
        const { works: _works, ...row } = found
        const off = !isOn(channel.senses, senses.on)
        const on = senses.on.has(channel.senses[0]!)
        const installer = installerFor(channel)
        const how = installer
          ? { summary: off ? installer.off : on ? "On, from v1 or another Mac, and not set up here yet." : "It was on in v1, and isn't set up on ouro-v2 yet.", command: `ouro connect ${wordFor(channel.target)} --agent ${shellArg(agent)}` }
          : off ? { summary: `Off. Set up by hand: ${channel.guide}` } : {}
        return { key: String(index + 3), label: channel.label, ...row, ...(notSetUp(agent, channel, senses, found, deps) ? how : {}) }
      }),
    ],
    others: senses.checked.filter((sense) => !known.has(sense.sense!)).map((sense) => {
      const { works: _works, ...row } = channelRow(agent, [sense.sense!], { ...senses, on: new Set([sense.sense!]) })
      return { label: sense.sense!, ...row }
    }),
  }
}

function nextStep(agent: string, items: TerminalWizardItem[]): TerminalWizardNextStep {
  // A stopped agent first, since nothing else can work until it runs; then the rows in order, with search last.
  const wanting = items.filter((item) => item.status === "needs attention")
  // A channel that is off is a choice, so only search is suggested.
  const first = wanting.find((item) => item.command?.startsWith("ouro up")) ?? wanting[0] ?? items.find((item) => item.status === "not attached" && item.label === "Web search")
  if (!first) return { label: "Nothing needs doing", detail: `Nothing ${agent} has turned on is known to be broken.` }
  return { label: first.label, detail: first.summary, command: first.command }
}

const PROMPT = `Choose [1-${ROWS.length}] or type a name: `

async function menu(agent: string, deps: OuroCliDeps): Promise<string> {
  const progress = createHumanCommandProgress(deps, "connect")
  let read: Awaited<ReturnType<typeof readMenu>>
  try {
    read = await runCommandProgressPhase(progress, "checking current connections", () => readMenu(agent, deps), () => "checked")
  } finally {
    progress.end()
  }
  const promptInput = canAskPerson(deps) ? deps.promptInput : undefined
  const { items, others } = read
  const name = shellArg(agent)
  const screen = renderTerminalWizard({
    isTTY: deps.isTTY ?? process.stdout.isTTY === true,
    columns: deps.stdoutColumns ?? process.stdout.columns,
    masthead: { subtitle: "Bring one capability online at a time." },
    title: `Connect ${agent}`,
    nextStep: nextStep(agent, [...items, ...others]),
    sections: [
      { title: "Models and search", items: items.slice(0, 2) },
      { title: "Where people reach it", items: [...items.slice(2), ...others] },
    ],
    footerLines: [`To let ${agent} read this Mac's own Messages: ouro connect-messages --agent ${name}`, ...(promptInput ? ["Press Return to leave."] : [])],
    ...(promptInput ? { prompt: PROMPT } : {}),
  })
  if (!promptInput) {
    const message = [screen, ...ROWS.map(({ word }) => `Run: ouro connect ${word} --agent ${name}`)].join("\n")
    deps.writeStdout(message)
    return message
  }
  const answer = (await promptInput(screen)).trim().toLowerCase()
  const chosen = ROWS[Number(answer) - 1]?.target ?? named(answer)
  if (chosen) return connect(agent, chosen, { kind: "connect" }, deps)
  const message = answer ? `There is no connection called "${answer}", so nothing was changed.` : "Nothing was changed."
  deps.writeStdout(message)
  return message
}

function named(answer: string): ConnectTarget | undefined {
  try {
    return normalizeConnectTarget(answer)
  } catch {
    return undefined
  }
}

/** Hands ouro-v2 the bot's token, which it tests, keeps and starts listening with. It says how that went. */
async function connectTelegram(agent: string, { apiKeyFile: keyFile }: ConnectCommand, deps: OuroCliDeps): Promise<string> {
  const token = await askForKey({
    question: `Bot token for ${agent}, from @BotFather in Telegram (send it /newbot): `,
    noTerminal: `${agent} needs the token of a Telegram bot, which @BotFather in Telegram gives, and there is no terminal to type it in unseen. Put it in a file or pipe it in, and run: ouro connect telegram --agent ${shellArg(agent)} --api-key-file <path, or /dev/stdin>`,
    keyFile,
  }, deps)
  return runOnV2(agent, "senses", ["--connect", "telegram"], "nothing was changed", deps, token)
}

/** Whether a BlueBubbles at `serverUrl` is on this Mac, the only place a password may go. ouro-v2 refuses the same others. */
function onThisMac(serverUrl: string): boolean {
  const { protocol, hostname, username } = URL.parse(serverUrl) ?? {}
  return protocol === "http:" && !username && ["127.0.0.1", "localhost", "[::1]"].includes(hostname!)
}

/** Tries BlueBubbles' password from v1, so it is only asked for when it no longer works. With `sure`, no answer or an odd one counts as no. */
async function stillWorks(serverUrl: string, password: string, sure: boolean, deps: OuroCliDeps): Promise<boolean> {
  /* v8 ignore next -- production default: tests stand in for BlueBubbles @preserve */
  const get = deps.fetchImpl ?? fetch
  try {
    // Origin: 5 seconds, Claude 2026-12-24, for a program on this machine that answers from memory; a guess.
    const { ok, status } = await get(`${serverUrl.replace(/\/+$/, "")}/api/v1/server/info?password=${encodeURIComponent(password)}`, { signal: AbortSignal.timeout(5_000) })
    return sure ? ok : status !== 401 && status !== 403
  } catch {
    return !sure
  }
}

/** Hands ouro-v2 BlueBubbles' password, which it tests, keeps and starts listening with. It says how that went. */
async function connectIMessage(agent: string, command: ConnectCommand, deps: OuroCliDeps): Promise<string> {
  const { imessage } = (readJsonObject(path.join(agentBundleRoot(agent, deps), "agent.json")).senses ?? {}) as { imessage?: { enabled?: unknown; listen?: unknown; port?: unknown } }
  const fresh = imessage?.enabled !== true
  // Where iMessage is on already, a person is asked, and may leave it as it is. With nobody to ask, as after a setup that
  // stopped halfway, v1's password may still be good. v1's addresses are out of date.
  const v1 = fresh || (command.apiKeyFile === undefined && !canAskPerson(deps)) ? await v1MachineConfig(agent, deps) : { config: {}, problem: "" }
  const { bluebubbles: before, bluebubblesChannel: channel } = v1.config as { bluebubbles?: { serverUrl?: string; password?: string }; bluebubblesChannel?: { port?: number } }
  const serverUrl = command.serverUrl ?? (fresh ? before?.serverUrl : undefined)
  // Where ouro-v2 looks when no address is given.
  const asked = serverUrl ?? "http://127.0.0.1:1234"
  // ouro-v2 says best why an address elsewhere won't do and, of an agent that comes from v1, why BlueBubbles gives no answer.
  const kept = command.apiKeyFile === undefined && before?.password && (!onThisMac(asked) || await stillWorks(asked, before.password, !fresh, deps)) ? before.password : undefined
  if (kept) deps.writeStdout(`Using the BlueBubbles password ${agent} had on v1.`)
  const name = shellArg(agent)
  const password = kept ?? await askForKey({
    question: `BlueBubbles password for ${agent}, from BlueBubbles > Settings on this Mac: `,
    noTerminal: `${agent} needs the password of BlueBubbles, which its Settings show, and there is no terminal to type it in unseen. Put it in a file or pipe it in, and run: ouro connect imessage --agent ${name} --api-key-file <path, or /dev/stdin>${v1.problem ? `\nIf ${agent} texted on v1, its vault has the password but can't be read: ${v1.problem} To use that one: ouro vault unlock --agent ${name}` : ""}`,
    keyFile: command.apiKeyFile,
  }, deps)
  const port = command.port ?? (typeof imessage?.port === "number" ? imessage.port : (fresh ? channel?.port : undefined) ?? 18790)
  const listen = command.port === undefined && typeof imessage?.listen === "string" ? imessage.listen : `127.0.0.1:${port}`
  return runOnV2(agent, "senses", ["--connect", "imessage", "--listen", listen, ...(serverUrl ? ["--server-url", serverUrl] : [])], "nothing was changed", deps, password)
}

function teamsFlag(command: ConnectCommand): string | undefined {
  return command.appId !== undefined ? "--app-id" : command.tenant !== undefined ? "--tenant" : a2aFlag(command)
}

/** What agent.json says of Teams: whether it is on, and where ouro-v2 listens for it. v1 never says where. */
function teamsSetting(agent: string, deps: OuroCliDeps): { on: boolean; listen?: string } {
  const { teams } = (readJsonObject(path.join(agentBundleRoot(agent, deps), "agent.json")).senses ?? {}) as { teams?: { enabled?: unknown; listen?: unknown } }
  return { on: teams?.enabled === true, listen: typeof teams?.listen === "string" ? teams.listen : undefined }
}

function homeOf(deps: OuroCliDeps): string {
  return deps.homeDir ?? os.homedir()
}

/** Whether this Mac has a job that runs this channel's program for the agent, whoever wrote it, with `option` when one is given. agent.json can't say: other Macs share it. */
function jobHere(program: string, agent: string, deps: OuroCliDeps, option = ""): boolean {
  const jobs = path.join(homeOf(deps), "Library", "LaunchAgents")
  try {
    return fs.readdirSync(jobs).some((file) => {
      if (!file.endsWith(".plist")) return false
      const job = fs.readFileSync(path.join(jobs, file), "latin1")
      return job.includes(program) && job.includes(`/${agent}.ouro/`) && job.includes(option)
    })
  } catch {
    return false
  }
}

/** The Teams bot the agent had on v1, and why its vault can't be read when it can't. */
async function v1Teams(agent: string, deps: OuroCliDeps): Promise<{ bot: { clientId?: string; clientSecret?: string; tenantId?: string }; port?: number; problem: string }> {
  if (!readJsonObject(path.join(agentBundleRoot(agent, deps), "agent.json")).vault) return { bot: {}, problem: "" }
  const read = await refreshRuntimeCredentialConfig(agent)
  if (!read.ok) return { bot: {}, problem: read.reason === "missing" ? "" : read.error }
  const { teams: bot, teamsChannel: shared } = read.config as { teams?: { clientId?: string; clientSecret?: string; tenantId?: string }; teamsChannel?: { port?: number } }
  if (!bot?.clientId) return { bot: {}, problem: "" }
  const { teamsChannel: here } = (await v1MachineConfig(agent, deps)).config as { teamsChannel?: { port?: number } }
  // 3978 is v1's port when it names none, and where its tunnel leads.
  return { bot, port: here?.port ?? shared?.port ?? 3978, problem: "" }
}

/** Hands ouro-v2 a bot's client secret, which it tests with Microsoft, keeps and starts listening with. It says how that went. */
async function connectTeams(agent: string, command: ConnectCommand, deps: OuroCliDeps): Promise<string> {
  // What isn't given again stays as ouro-v2 has it here.
  const now = jobHere("sense-teams", agent, deps)
  const { on, listen: before } = teamsSetting(agent, deps)
  const v1 = now ? { bot: {}, problem: "" } as Awaited<ReturnType<typeof v1Teams>> : await v1Teams(agent, deps)
  const name = shellArg(agent)
  // Its bot's messages still go to the port it had, which only the vault knows.
  if (v1.problem && on && !before && command.port === undefined) throw connectRefusal("v1-vault-unread", `${agent} was on Teams on v1, and its vault, which has its bot and port, can't be read: ${v1.problem} Nothing was changed. Run: ouro vault unlock --agent ${name}\nTo give it another bot instead, add --port 18791.`)
  const promptInput = deps.promptInput
  const promptSecret = deps.promptSecret
  const asks = canAskPerson(deps) && promptInput !== undefined && promptSecret !== undefined
  if (!now) deps.writeStdout(`Once this works, everyone in the organisation can write to ${agent} in Teams. It treats each of them as an acquaintance until their friend record says more. For your own: ouro friend link ${name} --friend <id> --provider aad --external-id <your object ID, from your page in Entra>`)
  let appId = command.appId ?? v1.bot.clientId
  let tenant = command.tenant ?? v1.bot.tenantId
  const kept = appId === v1.bot.clientId ? v1.bot.clientSecret : undefined
  if (!now && !asks && (!appId || !tenant || (!kept && command.apiKeyFile === undefined))) {
    await askForKey({
      question: "",
      noTerminal: `${agent} needs a Teams bot's application ID, directory (tenant) ID and client secret, from the app's page in the Azure portal, and there is no terminal to type them in. Put the secret's Value in a file or pipe it in, and run: ouro connect teams --agent ${name} --app-id <id> --tenant <id> --api-key-file <path, or /dev/stdin>${v1.problem ? `\nIf ${agent} was on Teams on v1, its vault has them but can't be read: ${v1.problem} To use those: ouro vault unlock --agent ${name}` : ""}`,
    }, { ...deps, promptSecret: undefined })
  }
  if (!now && !appId) appId = (await promptInput!(`Application (client) ID of ${agent}'s bot, from the app's Overview page in the Azure portal: `)).trim()
  if (!now && !tenant) tenant = (await promptInput!("Directory (tenant) ID, from the same page: ")).trim()
  let secret = ""
  if (command.apiKeyFile !== undefined) secret = await askForKey({ question: "", noTerminal: "", keyFile: command.apiKeyFile }, deps)
  else if (asks) {
    const had = now ? " Press Return to keep the one it has." : kept ? " Press Return to keep the one it had on v1." : ""
    secret = (await promptSecret(`Client secret of ${agent}'s bot, the Value under Certificates & secrets.${had} `)).trim() || (kept ?? "")
  } else if (kept) {
    secret = kept
    deps.writeStdout(`Using the bot ${agent} had on v1, with its client secret. For a new secret, add --api-key-file <path, or /dev/stdin>.`)
  }
  const listen = command.port === undefined && before ? before : `127.0.0.1:${command.port ?? v1.port ?? 18791}`
  return runOnV2(agent, "senses", [
    "--connect", "teams", "--listen", listen,
    ...(appId ? ["--app-id", appId] : []),
    ...(tenant ? ["--allowed-tenant", tenant] : []),
    ...(command.a2aPublicUrl ? ["--public-url", command.a2aPublicUrl] : []),
  ], "nothing was changed", deps, secret)
}

const MAIL_SERVICE = "https://mail.ouro.bot"

function mailFlag(command: ConnectCommand): string | undefined {
  return command.rotateMissingMailKeys ? "--rotate-missing-mail-keys" : command.mayWrite !== undefined ? "--may-write" : undefined
}

/** The agent's address, as ouro-v2 keeps it here with the list of who it may write to. */
function mailAddress(agent: string, deps: OuroCliDeps): string {
  const { mailboxAddress } = readJsonObject(path.join(agentBundleRoot(agent, deps), "state", "senses", "mail", "may-write.json"))
  return mailboxAddress ? ` Its address is ${mailboxAddress}.` : ""
}

/** Who the agent may write to, as the list ouro-v2 keeps here says. Nothing when it keeps none. */
function mayWrite(agent: string, deps: OuroCliDeps): string {
  const { allowedRecipients, allowedDomains, enabled, killSwitch } = readJsonObject(path.join(agentBundleRoot(agent, deps), "state", "senses", "mail", "may-write.json")) as { allowedRecipients?: string[]; allowedDomains?: string[]; enabled?: boolean; killSwitch?: boolean }
  if (!Array.isArray(allowedRecipients) || !Array.isArray(allowedDomains)) return ""
  const names = enabled && !killSwitch ? [...allowedRecipients, ...allowedDomains.map((domain) => `anyone at ${domain.replace(/^@/u, "")}`)] : []
  return names.length > 0 ? ` It writes only to ${names.join(", ")}.` : " It writes to nobody."
}

interface V1Mail {
  url?: string
  token?: string
  privateKeys?: Record<string, string>
  policy?: unknown
}

/** The hosted mail the agent had on v1, and why its vault can't be read when it can't. */
async function v1Mail(agent: string, deps: OuroCliDeps): Promise<{ had: V1Mail; problem: string }> {
  if (!readJsonObject(path.join(agentBundleRoot(agent, deps), "agent.json")).vault) return { had: {}, problem: "" }
  const read = await refreshRuntimeCredentialConfig(agent)
  if (!read.ok) return { had: {}, problem: read.reason === "missing" ? "" : read.error }
  const { workSubstrate, mailroom } = read.config as {
    workSubstrate?: { mode?: string; mailControl?: { url?: string; token?: string; adminToken?: string } }
    mailroom?: { privateKeys?: Record<string, string>; autonomousSendPolicy?: unknown }
  }
  // Without the hosted service, v1's mailbox was a folder on one machine, which ouro-v2 doesn't read.
  if (workSubstrate?.mode !== "hosted") return { had: {}, problem: "" }
  const { url, token, adminToken } = workSubstrate.mailControl ?? {}
  return { had: { url, token: url ? token || adminToken : undefined, privateKeys: mailroom?.privateKeys, policy: mailroom?.autonomousSendPolicy }, problem: "" }
}

/** Hands ouro-v2 the mail service's token, with the keys and the list of people the agent had on v1. It says how that went. */
async function connectMail(agent: string, command: ConnectCommand, deps: OuroCliDeps): Promise<string> {
  // What isn't given again stays as ouro-v2 has it here.
  const now = jobHere("sense-mail", agent, deps)
  const { mail } = (readJsonObject(path.join(agentBundleRoot(agent, deps), "agent.json")).senses ?? {}) as { mail?: { enabled?: unknown; health_listen?: unknown } }
  const v1: Awaited<ReturnType<typeof v1Mail>> = now ? { had: {}, problem: "" } : await v1Mail(agent, deps)
  const name = shellArg(agent)
  if (v1.problem && mail?.enabled === true && typeof mail.health_listen !== "string" && !command.rotateMissingMailKeys) {
    throw connectRefusal("v1-vault-unread", `${agent} had mail on v1, and its vault, which has the key that opens its mailbox, can't be read: ${v1.problem} Nothing was changed. Run: ouro vault unlock --agent ${name}\nTo go on without its older mail instead, add --rotate-missing-mail-keys.`)
  }
  // A token only ever goes to the service it was given for.
  const plain = (url: string | undefined) => url?.toLowerCase().replace(/\/+$/u, "")
  const had: V1Mail = command.serverUrl === undefined || plain(command.serverUrl) === plain(v1.had.url) ? v1.had : {}
  const server = command.serverUrl ?? had.url
  const { promptInput, promptSecret } = deps
  const asks = canAskPerson(deps) && promptInput !== undefined && promptSecret !== undefined
  // The token it has still does unless this is about another service, or nothing says what is wrong.
  const keeps = now && command.serverUrl === undefined && (command.port !== undefined || mailFlag(command) !== undefined)
  let token = ""
  if (command.apiKeyFile !== undefined) token = await askForKey({ question: "", noTerminal: "", keyFile: command.apiKeyFile }, deps)
  else if (had.token) {
    deps.writeStdout(`Using the mail ${agent} had on v1.`)
  } else if (asks && !keeps) {
    const saved = (now || command.rotateMissingMailKeys) && command.serverUrl === undefined ? " Press Return to keep the one it has." : ""
    token = (await promptSecret(`Token of the mail service (${server ?? (now ? "the one it uses" : MAIL_SERVICE)}), from whoever runs it.${saved} `)).trim()
  } else if (v1.problem) {
    // ouro-v2 may have a token saved from an earlier try, and says so when it has none.
    deps.writeStdout(`If ${agent} had mail on v1, its vault has the token but can't be read: ${v1.problem} To use that one: ouro vault unlock --agent ${name}`)
  }
  let to = command.mayWrite
  if (to === undefined && !now && !had.policy && asks && !mayWrite(agent, deps)) {
    to = (await promptInput(`Who may ${agent} write to? Addresses, or a domain such as example.com for everyone there, with spaces between. Press Return for nobody yet: `)).trim() || undefined
  }
  // ouro-v2 uses v1's token only when none is given and none is saved from an earlier try.
  const given = had.token || had.privateKeys || had.policy ? JSON.stringify({ token, v1Token: had.token, privateKeys: had.privateKeys, autonomousSendPolicy: had.policy }) : token
  return runOnV2(agent, "senses", [
    "--connect", "mail",
    ...(command.port === undefined ? [] : ["--listen", `127.0.0.1:${command.port}`]),
    ...(server ? ["--server-url", server] : []),
    ...(to ? ["--may-write", to] : []),
    ...(command.rotateMissingMailKeys ? ["--rotate-missing-mail-keys"] : []),
  ], "nothing was changed", deps, given)
}

function voiceFlag(command: ConnectCommand): string | undefined {
  return command.accountSid !== undefined ? "--account-sid" : command.number !== undefined ? "--number" : command.voice !== undefined ? "--voice" : command.speechModel !== undefined ? "--speech-model" : command.realtimeModel !== undefined ? "--realtime-model" : a2aFlag(command)
}

/** The port `ouro-v2` takes calls on when nothing says another, as v1's setup steps named it. */
const VOICE_PORT = 18910

/** The voices OpenAI's realtime models have. v1 could keep a name that isn't one. */
const VOICES = ["alloy", "ash", "ballad", "cedar", "coral", "echo", "marin", "sage", "shimmer", "verse"]

interface PhoneSecrets {
  twilioToken?: string
  openaiKey?: string
}

function unclearSecret(): Error {
  return connectRefusal("phone-secret-unclear", `One of these is neither a Twilio auth token, which is 32 letters and digits, nor an OpenAI API key, which starts with sk-. A Twilio API key won't do. Copy them again: the auth token from the front page of the Twilio console, the key from platform.openai.com. Nothing was sent or saved. An Azure OpenAI key won't do here; to use Azure, follow ${VOICE_GUIDE}`)
}

/** Which of the given words is the Twilio auth token and which the OpenAI key, by their shape, so neither ever goes to the other's service. */
function phoneSecrets(text: string): PhoneSecrets {
  const words = text.split(/\s+/).filter(Boolean)
  const twilioToken = words.find((word) => /^[0-9a-f]{32}$/i.test(word))
  const openaiKey = words.find((word) => /^sk-[\x21-\x7e]+$/.test(word))
  if (words.some((word) => word !== twilioToken && word !== openaiKey)) {
    throw unclearSecret()
  }
  return { twilioToken, openaiKey }
}

interface V1Voice extends PhoneSecrets {
  account?: string
  publicUrl?: string
  port?: number
  voice?: string
  /** Where its number sent calls. */
  was: string[]
}

/** The phone line the agent had on v1, and why its vault can't be read when it can't. */
async function v1Voice(agent: string, deps: OuroCliDeps): Promise<{ had: V1Voice; problem: string }> {
  const none = { was: [] }
  if (!readJsonObject(path.join(agentBundleRoot(agent, deps), "agent.json")).vault) return { had: none, problem: "" }
  const read = await refreshRuntimeCredentialConfig(agent)
  if (!read.ok) return { had: none, problem: read.reason === "missing" ? "" : read.error }
  const { voice, integrations } = read.config as {
    voice?: { twilioAccountSid?: string; twilioAuthToken?: string; openaiRealtimeApiKey?: string; openaiRealtimeVoice?: string }
    integrations?: { openaiApiKey?: string; openaiEmbeddingsApiKey?: string }
  }
  const { voice: here } = (await v1MachineConfig(agent, deps)).config as { voice?: { twilioPublicUrl?: string; twilioBasePath?: string; twilioPort?: number; openaiRealtimeVoice?: string } }
  const publicUrl = here?.twilioPublicUrl?.replace(/\/+$/u, "")
  const speaks = voice?.openaiRealtimeVoice ?? here?.openaiRealtimeVoice
  const { agentScopedTwilioPhoneBasePath } = await import("../../senses/voice/twilio-phone-runtime")
  const basePath = (here?.twilioBasePath || agentScopedTwilioPhoneBasePath(agent)).replace(/^\/*|\/+$/gu, "")
  return {
    had: {
      account: voice?.twilioAccountSid,
      twilioToken: voice?.twilioAuthToken,
      openaiKey: voice?.openaiRealtimeApiKey || integrations?.openaiApiKey || integrations?.openaiEmbeddingsApiKey,
      publicUrl,
      port: here?.twilioPort,
      voice: speaks && VOICES.includes(speaks) ? speaks : undefined,
      // The second is the address v1 used before each agent had one of its own.
      was: publicUrl ? [`${publicUrl}/${basePath}/incoming`, `${publicUrl}/voice/twilio/incoming`] : [],
    },
    problem: "",
  }
}

/** Has ouro-v2 check the phone line and set up what isn't. What isn't given stays as ouro-v2 has it here. */
function setUpVoice(agent: string, listen: string, line: { account?: string; publicUrl?: string; number?: string; voice?: string; speechModel?: string; realtimeModel?: string }, secrets: PhoneSecrets, v1: { was: string[]; keys?: PhoneSecrets }, deps: OuroCliDeps): Promise<string> {
  return runOnV2(agent, "senses", [
    "--connect", "voice", "--listen", listen,
    ...(line.account ? ["--account-sid", line.account] : []),
    ...(line.publicUrl ? ["--public-url", line.publicUrl] : []),
    ...(line.number ? ["--number", line.number] : []),
    ...(line.voice ? ["--voice", line.voice] : []),
    ...(line.speechModel ? ["--speech-model", line.speechModel] : []),
    ...(line.realtimeModel ? ["--realtime-model", line.realtimeModel] : []),
  ], "nothing was changed", deps, JSON.stringify({ ...secrets, v1: v1.keys, was: v1.was }))
}

/** Where the agent takes calls, as its agent.json says. v1 never says it there. */
function voiceSetting(agent: string, deps: OuroCliDeps): { on: boolean; listen?: string } {
  const { voice } = (readJsonObject(path.join(agentBundleRoot(agent, deps), "agent.json")).senses ?? {}) as { voice?: { enabled?: unknown; listen?: unknown } }
  return { on: voice?.enabled === true, listen: typeof voice?.listen === "string" ? voice.listen : undefined }
}

/** Has ouro-v2 look at a phone line that works: whether Twilio and OpenAI still take its keys, and its number still leads here. */
async function recheckVoice(agent: string, deps: OuroCliDeps): Promise<string> {
  const { was } = (await v1Voice(agent, deps)).had
  await setUpVoice(agent, voiceSetting(agent, deps).listen ?? `127.0.0.1:${VOICE_PORT}`, {}, {}, { was }, deps)
  const { toChange, again } = INSTALLERS.voice!
  deps.writeStdout(`${toChange}: ouro connect voice --agent ${shellArg(agent)} ${again}`)
  return ""
}

/** Hands ouro-v2 a Twilio account, an OpenAI key and the address calls come in at. It tests them, starts answering, points the number here and says how that went. */
async function connectVoice(agent: string, command: ConnectCommand, deps: OuroCliDeps): Promise<string> {
  const now = jobHere("sense-voice", agent, deps)
  const { on, listen: before } = voiceSetting(agent, deps)
  const v1 = await v1Voice(agent, deps)
  const name = shellArg(agent)
  if (v1.problem && !now && on && !before && command.port === undefined) {
    throw connectRefusal("v1-vault-unread", `${agent} had a phone line on v1, and its vault, which has its keys and port, can't be read: ${v1.problem} Nothing was changed. Run: ouro vault unlock --agent ${name}\nTo set it up without them instead, add --port ${VOICE_PORT}.`)
  }
  // Once it is set up here, ouro-v2 has everything but the addresses v1's number may still ring.
  const had: V1Voice = now ? { was: v1.had.was } : v1.had
  const { promptInput, promptSecret } = deps
  const asks = canAskPerson(deps) && promptInput !== undefined && promptSecret !== undefined
  const listen = command.port === undefined && before ? before : `127.0.0.1:${command.port ?? had.port ?? VOICE_PORT}`
  const port = listen.slice(listen.lastIndexOf(":") + 1)
  let account = command.accountSid ?? had.account
  let publicUrl = command.a2aPublicUrl ?? had.publicUrl
  // A token opens one account.
  const kept: PhoneSecrets = { twilioToken: account === had.account ? had.twilioToken : undefined, openaiKey: had.openaiKey }
  if (!now && !asks && (!account || !publicUrl || (command.apiKeyFile === undefined && !(kept.twilioToken && kept.openaiKey)))) {
    await askForKey({
      question: "",
      noTerminal: `${agent} needs a Twilio account with a phone number, an OpenAI API key, and an https address that leads to port ${port} of this Mac, and there is no terminal to type them in. For Azure OpenAI, follow ${VOICE_GUIDE} instead. Put the Twilio auth token and the OpenAI key in a file, each on its own line, or pipe them in, and run: ouro connect voice --agent ${name} --account-sid <AC…> --public-url <https address> --api-key-file <path, or /dev/stdin>${v1.problem ? `\nIf ${agent} had a phone line on v1, its vault has them but can't be read: ${v1.problem} To use those: ouro vault unlock --agent ${name}` : ""}`,
    }, { ...deps, promptSecret: undefined })
  }
  if (!now && asks) deps.writeStdout(`People will call ${agent} at a Twilio number, and OpenAI's voice model speaks for it. Both charge for calls. Twilio needs an https address that leads to port ${port} of this Mac: start a tunnel to it first, such as Tailscale Funnel or Cloudflare Tunnel. To use Azure OpenAI instead, follow ${VOICE_GUIDE}`)
  if (!now && !account) account = (await promptInput!("Twilio Account SID, from the front page of the Twilio console (it starts with AC): ")).trim()
  if (!now && !publicUrl) publicUrl = (await promptInput!(`The tunnel's https address, which leads to port ${port}: `)).trim()
  let secrets: PhoneSecrets
  // The keys it has still do, unless this is about another account or nothing says what is wrong.
  const keeps = now && voiceFlag(command) !== undefined && (command.accountSid === undefined || jobHere("sense-voice", agent, deps, command.accountSid))
  if (command.apiKeyFile !== undefined) secrets = phoneSecrets(await askForKey({ question: "", noTerminal: "", keyFile: command.apiKeyFile }, deps))
  else if (asks && !keeps) {
    const or = (old: string | undefined) => now ? " Press Return to keep the one it has." : old ? " Press Return to keep the one it had on v1." : ""
    const typed = [
      await promptSecret(`Twilio auth token, from the same page.${or(kept.twilioToken)} `),
      await promptSecret(`OpenAI API key, from platform.openai.com.${or(kept.openaiKey)} `),
    ]
    // An Azure key can look like a Twilio token.
    if (!typed[0]!.trim() && phoneSecrets(typed[1]!).twilioToken) throw unclearSecret()
    secrets = phoneSecrets(typed.join("\n"))
  } else {
    secrets = {}
    if (!now) deps.writeStdout(`Using the Twilio account and OpenAI key ${agent} had on v1. For new ones, add --api-key-file <path, or /dev/stdin>.`)
  }
  return setUpVoice(agent, listen, { account, publicUrl, number: command.number, voice: command.voice ?? had.voice, speechModel: command.speechModel, realtimeModel: command.realtimeModel }, secrets, { was: had.was, keys: now ? undefined : kept }, deps)
}

function a2aFlag(command: ConnectCommand): string | undefined {
  return command.a2aHost !== undefined ? "--host" : command.port !== undefined ? "--port" : command.a2aPublicUrl !== undefined ? "--public-url" : undefined
}

/** Where the agent listens for other agents now, as its agent.json says. */
export function a2aListen(agent: string, deps: OuroCliDeps): string | undefined {
  const senses = readJsonObject(path.join(agentBundleRoot(agent, deps), "agent.json")).senses as { a2a?: { listen?: unknown } } | undefined
  return typeof senses?.a2a?.listen === "string" ? senses.a2a.listen : undefined
}

/** The card this machine serves for the agent, as it is, with its public address unless only a relay reaches it. Nothing when it doesn't answer here. */
export async function liveA2ACard(agent: string, deps: OuroCliDeps): Promise<{ served: Record<string, unknown>; did: string; address?: string } | undefined> {
  /* v8 ignore next -- production default: tests stand in for the agent's own server @preserve */
  const get = deps.fetchImpl ?? fetch
  const listen = a2aListen(agent, deps)?.replace(/^(0\.0\.0\.0|\[::\]):/, "127.0.0.1:")
  try {
    // Origin: 5 seconds, Claude 2026-12-24, for a program on this machine that answers from memory; a guess.
    const response = await get(`http://${listen}/.well-known/agent-card.json`, { signal: AbortSignal.timeout(5_000) })
    const served = await response.json() as { did?: string; url?: string | null }
    if (!served.did) return undefined
    return { served, did: served.did, ...(served.url ? { address: new URL("/.well-known/agent-card.json", served.url).href } : {}) }
  } catch {
    return undefined
  }
}

function a2aDirections(agent: string, did: string, address?: string): string {
  const share = address ? `Share its card: ${address}.` : `Other agents reach it through its relay, as ${did}.`
  const peer = address ? "--card-url <the other agent's card URL>" : "--did <the other agent's DID> --name <name>"
  return ` ${share} Before another agent can write, add it here: \`ouro a2a onboard --agent ${shellArg(agent)} ${peer}\`.`
}

/** The card to give other agents. */
async function a2aCard(agent: string, deps: OuroCliDeps): Promise<string> {
  const card = await liveA2ACard(agent, deps)
  if (!card) return ""
  return a2aDirections(agent, card.did, card.address)
}

/** What the agent's v1 vault keeps for this machine, and why it can't be read when it can't. Nothing when it has no vault. */
async function v1MachineConfig(agent: string, deps: OuroCliDeps): Promise<{ config: Record<string, unknown>; problem: string }> {
  if (!readJsonObject(path.join(agentBundleRoot(agent, deps), "agent.json")).vault) return { config: {}, problem: "" }
  return readMachineConfig(agent, currentMachineId(deps))
}

async function readMachineConfig(agent: string, machineId: string) {
  const read = await refreshMachineRuntimeCredentialConfig(agent, machineId)
  if (read.ok) return { config: read.config, problem: "" }
  return { config: {}, problem: read.reason === "missing" ? "" : read.error }
}

/** What the vault says of A2A on this machine: its key, and where it listened. */
async function v1A2AConfig(agent: string, machineId?: string, what = `key other agents know ${agent} by`, without = ""): Promise<Record<string, unknown>> {
  if (!machineId) return {}
  const { config, problem } = await readMachineConfig(agent, machineId)
  if (problem) throw new Error(`The ${what} may be in its vault, which can't be read: ${problem} Nothing was changed. Run: ouro vault unlock --agent ${shellArg(agent)}${without}`)
  return config
}

/** A missing machine ID rules out a v1 lookup only when the file really is absent. */
function machineFileAbsent(file: string): boolean {
  try {
    return fs.lstatSync(file, { throwIfNoEntry: false }) === undefined
  } catch {
    return false
  }
}

/** Check only for the item. The sense itself opens it and verifies that its key makes this DID. */
async function requireV2A2AKey(agent: string, did: string, hasVault: boolean, uncheckedMachineFile?: string): Promise<void> {
  const name = shellArg(agent)
  if (hasVault) {
    const item = a2aKeyItem(did)
    try {
      if (await getCredentialStore(agent).get(item)) return
    } catch {
      throw new Error(`Couldn't check for the A2A key for ${did} in ${agent}'s vault. Nothing was changed. Run: ouro vault status --agent ${name}`)
    }
    if (uncheckedMachineFile && !machineFileAbsent(uncheckedMachineFile)) {
      throw new Error(`Couldn't check ${agent}'s v1 A2A key for ${did}: ${uncheckedMachineFile} is unreadable or invalid. Nothing was changed. Restore access to the original machine ID, then retry \`ouro connect a2a\`.`)
    }
  }
  throw new Error(`${agent}'s A2A key for ${did} is missing. Nothing was changed. Restore that same key from a backup or another machine running ${agent}: \`sense-a2a identity --identity-id ${name} --move-key-file <copy of the key file>\`. Then retry \`ouro connect a2a\`.`)
}

/**
 * Has ouro-v2 listen for other agents, under the key they already know this one by. What isn't asked for stays as it is:
 * its address on ouro-v2, or else the one it had on v1.
 */
async function connectA2A(agent: string, command: ConnectCommand, deps: OuroCliDeps): Promise<string> {
  const { keepA2AIdentityForV2 } = await import("../../a2a/identity")
  const { A2A_DEFAULT_HOST, defaultA2APort } = await import("../../a2a/config")
  /* v8 ignore next -- production default: tests give their own home @preserve */
  const home = homeOf(deps)
  const root = agentBundleRoot(agent, deps)
  let hasVault: boolean
  try {
    const config = JSON.parse(fs.readFileSync(path.join(root, "agent.json"), "utf8")) as { vault?: unknown }
    hasVault = Boolean(config.vault)
  } catch {
    throw connectRefusal("a2a-key-unsettled", `Couldn't read ${agent}'s agent.json to check its A2A key. Nothing was changed. Check that file, then run this again.`)
  }
  const machineId = hasVault ? readMachineIdentity(home)?.machineId : undefined
  const readV1 = () => v1A2AConfig(agent, machineId)
  const machineFile = getMachineIdentityPath(home)
  const requireV2 = (did: string) => requireV2A2AKey(agent, did, hasVault, machineId ? undefined : machineFile)
  const { copiedTo, v1Config } = await keepA2AIdentityForV2(agent, root, home, readV1, requireV2)
    .catch((error: Error) => { throw connectRefusal("a2a-key-unsettled", error.message) })
  if (copiedTo) deps.writeStdout(`Copied ${agent}'s A2A key from its vault to ${copiedTo}, so other agents still know it. It stays there whatever comes next.`)
  const listen = a2aListen(agent, deps)
  const without = "\nTo go on without it, give all of --host, --port and --public-url."
  const readSaved = () => v1A2AConfig(agent, machineId, `address other agents reach ${agent} at`, without)
    .catch((error: Error) => { throw connectRefusal("v1-vault-unread", error.message) })
  const allGiven = command.a2aHost !== undefined && command.port !== undefined && command.a2aPublicUrl !== undefined
  if (hasVault && !machineId && !listen && !allGiven && !machineFileAbsent(machineFile)) {
    throw connectRefusal("v1-vault-unread", `The address other agents reach ${agent} at may be in its vault under this machine's ID, and ${machineFile}, which has that ID, is unreadable or invalid. Nothing was changed. Restore that file, then run this again.${without}`)
  }
  const now = listen
    ? { host: listen.slice(0, listen.lastIndexOf(":")), port: listen.slice(listen.lastIndexOf(":") + 1), publicUrl: undefined }
    : ((v1Config ?? (allGiven ? {} : await readSaved())).a2a ?? {}) as { host?: string; port?: number; publicUrl?: string }
  const host = command.a2aHost ?? now.host ?? A2A_DEFAULT_HOST
  const port = command.port ?? now.port ?? defaultA2APort(agent)
  const publicUrl = command.a2aPublicUrl ?? now.publicUrl
  const at = host.includes(":") && !host.startsWith("[") ? `[${host}]` : host
  return runOnV2(agent, "senses", ["--connect", "a2a", "--listen", `${at}:${port}`, ...(publicUrl ? ["--public-url", publicUrl] : [])], copiedTo ? "nothing else was changed" : "nothing was changed", deps)
}

async function connectChannel(agent: string, channel: Channel, command: ConnectCommand, deps: OuroCliDeps): Promise<string> {
  const installer = installerFor(channel)
  if (installer?.given(command)) return installer.run(agent, command, deps)
  const senses = await readSenses(v2Asker(agent, deps), channel.senses)
  const row = channelRow(agent, channel.senses, senses)
  const run = `ouro connect ${wordFor(channel.target)} --agent ${shellArg(agent)}`
  const again = `${run} ${installer?.again}`
  // Its number is set at Twilio, where nothing here sees it change. A line set up by hand has its keys elsewhere.
  if (row.works && !row.elsewhere && channel.target === "voice" && installer && jobHere("sense-voice", agent, deps, "--keychain")) return recheckVoice(agent, deps)
  if (row.works) {
    const about = installer && !row.elsewhere ? `${await installer.about?.(agent, deps) ?? ""} ${installer.toChange}: ${run} ${installer.changedBy ?? installer.again}` : ""
    const message = `${channel.label} is set up. ${row.summary}${about}`
    deps.writeStdout(message)
    return message
  }
  if (senses.unread) throw connectRefusal("sense-not-working", `${channel.label} ${row.summary!.replace(/^C/, "c")} Nothing was changed. Run: ${row.command}`)
  if (installer && notSetUp(agent, channel, senses, row, deps)) return installer.run(agent, command, deps)
  if (!isOn(channel.senses, senses.on)) {
    throw connectRefusal("sense-not-set-up", `${channel.label} is off for ${agent}, which runs on ouro-v2. Setting it up is still done by hand, and nothing was changed. The steps: ${channel.guide}`)
  }
  const down = row.command!.startsWith("ouro up")
  if (installer && !installer.asks && !row.elsewhere && !down) {
    deps.writeStdout(`${channel.label} is on for ${agent} but doesn't work: ${row.summary} Setting it up again.`)
    return installer.run(agent, command, deps)
  }
  if (installer?.asks && canAskPerson(deps) && !down) {
    deps.writeStdout(`${channel.label} is on for ${agent} but doesn't work: ${row.summary} ${row.elsewhere ? `Set it up here only if it is gone from ${row.elsewhere}, or two copies could answer the same person.` : "Setting it up again usually fixes that."} To leave it as it is, press Ctrl-C and run: ${row.command}`)
    return installer.run(agent, command, deps)
  }
  const lines = [`${channel.label} is on for ${agent} but doesn't work: ${row.summary} Nothing was changed.`, `Run: ${row.command}`]
  if (row.command!.startsWith("ouro repair")) {
    lines.push(`If ${agent} has it on another machine, leave it off here. If it was never set up on this one, the steps: ${channel.guide}`)
  }
  if (installer) lines.push(row.elsewhere ? `To set it up here, only if it is gone from ${row.elsewhere}: ${again}` : `${installer.withIt}: ${again}`)
  throw connectRefusal("sense-not-working", lines.join("\n"))
}

/** Who gave out a key that isn't for web search, so it is never sent to a search service. */
const OTHER_KEYS: Array<[RegExp, string]> = [
  [/^pplx-/, "a Perplexity key, which only agents on v1 use"],
  [/^sk-/, "a model provider's key"],
  [/^(gh[a-z]_|github_pat_)/, "a GitHub token"],
]

// Origin: 20 seconds, the wait ouro-v2 gives the same request (DEFAULT_SEARCH_TIMEOUT in engine/crates/ouro-hands/src/search.rs).
const SEARCH_TEST_MS = 20_000

/** Sends one search with the key. A key the service turns down throws; a service that can't be reached is only said. */
async function testSearchKey(tavily: boolean, key: string, service: string, deps: OuroCliDeps): Promise<string> {
  const query = "ouroboros"
  const signal = AbortSignal.timeout(SEARCH_TEST_MS)
  /* v8 ignore next -- production default: tests stand in for the search service @preserve */
  const send = deps.fetchImpl ?? fetch
  let status: number
  try {
    const response = tavily
      ? await send("https://api.tavily.com/search", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ api_key: key, query, max_results: 1, search_depth: "basic" }),
        signal,
      })
      : await send(`https://api.search.brave.com/res/v1/web/search?q=${query}&count=1`, {
        headers: { accept: "application/json", "x-subscription-token": key },
        signal,
      })
    status = response.status
  } catch {
    return `${service} couldn't be reached, so the key is saved without a test.`
  }
  if (status >= 200 && status < 300) return `${service} answered a test search with this key.`
  // Brave answers 422 to a key it can't read.
  if (status === 401 || status === 403 || (!tavily && status === 422)) {
    throw connectRefusal("search-key-refused", `${service} turned this key down (HTTP ${status}), so nothing was saved. Copy it again from the service's own site, then run this again.`)
  }
  return `${service} answered HTTP ${status}, which doesn't say whether the key is good, so it is saved without a test.`
}

async function connectSearch(agent: string, keyFile: string | undefined, deps: OuroCliDeps): Promise<string> {
  const name = shellArg(agent)
  const key = await askForKey({
    question: `Tavily key (tavily.com) or Brave Search key (brave.com/search/api) for ${agent}: `,
    noTerminal: `${agent} searches the web with a Tavily or Brave Search key, and there is no terminal to type it in unseen. Put it in a file or pipe it in, and run: ouro connect search --agent ${name} --api-key-file <path, or /dev/stdin>`,
    keyFile,
  }, deps)
  const other = OTHER_KEYS.find(([shape]) => shape.test(key))
  if (other) throw connectRefusal("search-key-refused", `That looks like ${other[1]}. ${agent} searches with a Tavily key (it starts with tvly-) or a Brave Search key. Nothing was sent or saved.`)
  if (/[^\x21-\x7e]/.test(key)) throw connectRefusal("search-key-refused", "That isn't one key: it has a space, a line break or a character no key has. Copy only the key, then run this again. Nothing was sent or saved.")
  const tavily = key.startsWith("tvly-")
  const service = tavily ? "Tavily" : "Brave Search"
  const tested = await testSearchKey(tavily, key, service, deps)
  let saved = true
  await runOnV2(agent, "auth", v2AuthArgs(tavily ? "tavily" : "brave-search", "stdin"), "the key wasn't saved", {
    ...deps,
    setExitCode: (code) => { saved = false; deps.setExitCode?.(code) },
  }, key)
  if (!saved) {
    const message = `The key wasn't saved; the reason is above. Once that is fixed, run: ouro connect search --agent ${name}`
    deps.writeStdout(message)
    return message
  }
  const sources = await searchSources(v2Asker(agent, deps))
  const order = sources.length > 1 ? ` It searches with ${sources.join(", then ")}, each when the one before fails.` : ""
  const message = `${tested} ${agent} uses it from its next search, on this machine only.${order}`
  deps.writeStdout(message)
  return message
}

const NOT_HERE: Partial<Record<ConnectTarget, (agent: string) => string>> = {
  perplexity: (agent) => `which searches with a Tavily or Brave Search key instead of Perplexity. Run: ouro connect search --agent ${agent}`,
  embeddings: (agent) => `which finds its notes without an embeddings key, so there is nothing to connect. To search them: ouro memory search "<words>" --agent ${agent}`,
  workbench: (agent) => `which Ouro Workbench doesn't connect to. What it can connect: ouro connect --agent ${agent}`,
}

async function connect(agent: string, target: ConnectTarget, command: ConnectCommand, deps: OuroCliDeps): Promise<string> {
  const elsewhere = NOT_HERE[target]
  if (elsewhere) throw connectRefusal("runs-on-v2", `${agent} runs on ouro-v2, ${elsewhere(shellArg(agent))}`)
  if (target === "providers") return executeConnectProviders(agent, deps)
  if (target === "search") return connectSearch(agent, command.apiKeyFile, deps)
  return connectChannel(agent, CHANNELS.find((channel) => channel.target === target)!, command, deps)
}

/** `ouro connect` for an agent on ouro-v2: the menu, or the one connection named. */
export async function connectOnV2(command: ConnectCommand & { agent: string }, deps: OuroCliDeps): Promise<string> {
  const { agent, target } = command
  emitNervesEvent({ component: "daemon", event: "daemon.v2_connect", message: "opened connections for an ouro-v2 agent", meta: { agent, target: target ?? "menu" } })
  // Where a channel is set up by hand, its address is part of that.
  const flag = process.platform === "darwin" ? undefined : mailFlag(command) ?? (command.serverUrl !== undefined ? "--server-url" : command.appId !== undefined || command.tenant !== undefined ? teamsFlag(command) : voiceFlag(command))
  if (flag) throw connectRefusal("v1-only-flag", `${flag} is for setting this up, which on ouro-v2 is done by hand except on a Mac. ${agent} runs on ouro-v2. Nothing was changed. Without it, run: ouro connect ${wordFor(target!)} --agent ${shellArg(agent)}`)
  return target ? connect(agent, target, command, deps) : menu(agent, deps)
}
