// The ouro-v2 agents on this machine and the ouro-v2 program, as the v1 CLI sees them.
import { spawn, type ChildProcess } from "child_process"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { StringDecoder } from "string_decoder"
import { emitNervesEvent } from "../../nerves/runtime"
import { isLibraryKind, listAllBundleAgents, type AgentDiscoveryOptions } from "./agent-discovery"
import type { AgentProvider } from "../identity"
import { readJsonObject, runsOnOuroV2 } from "./v2-bundle"

export { findLiveV2Daemon, isV2Bundle, runsOnOuroV2, type LiveV2Daemon } from "./v2-bundle"

/** The providers this CLI and ouro-v2 share (provider_settings in engine/crates/ouro-daemon/src/providers.rs). */
export const V2_PROVIDERS: AgentProvider[] = ["anthropic", "openai-codex", "github-copilot", "minimax"]

export interface OuroCommandLookup {
  homeDir?: string
  searchPath?: string
  platform?: NodeJS.Platform
}

/**
 * How to run `ouro` in the terminal the person is in. A first `npx ouro.bot` adds ouro to the shell's profile, which only
 * new terminals read, so until then its commands need the whole path. That install adds nothing on Windows.
 */
export function ouroHere(lookup: OuroCommandLookup = {}): string {
  const { homeDir = os.homedir(), searchPath = process.env.PATH ?? "", platform = process.platform } = lookup
  if (platform === "win32") return "ouro"
  // npx and npm put node_modules/.bin on the PATH of what they run, and the person's own terminal doesn't have it.
  const dirs = searchPath.split(path.delimiter).filter((dir) => dir && !/[\\/]node_modules[\\/]\.bin[\\/]?$/.test(dir))
  const installed = fs.existsSync(path.join(homeDir, ".ouro-cli", "bin", "ouro"))
  return installed && !dirs.some((dir) => fs.existsSync(path.join(dir, "ouro"))) ? "~/.ouro-cli/bin/ouro" : "ouro"
}

export function hasStartupOwnerFile(bundleRoot: string): boolean {
  return fs.existsSync(path.join(bundleRoot, "state", "daemon.starting.owner"))
}

/**
 * The agents under `bundlesRoot` when all of them run on ouro-v2, so this machine has no use for the v1 daemon; empty
 * when any runs on v1, or there are none. It reads the folders itself: the v1 lists leave out an ouro-v2 agent that is
 * disabled, has no vault, sync or v1 sense, or has an agent.json that doesn't parse, and none of those makes it v1's.
 */
export function agentsOnV2OnlyMachine(bundlesRoot: string, reported?: ReadonlySet<string>): string[] {
  const rows = new Map(listAllBundleAgents({ bundlesRoot }).map((row) => [row.name, row]))
  const v2Agents: string[] = []
  for (const agent of bundleNames(bundlesRoot)) {
    const bundleRoot = path.join(bundlesRoot, `${agent}.ouro`)
    const row = rows.get(agent)
    if (row && isLibraryKind(row.kind)) continue
    if (reported ? reported.has(agent) : runsOnOuroV2(bundleRoot)) v2Agents.push(agent)
    // No row with an agent.json there means it doesn't parse: it may be a v1 agent.
    else if (row ? row.enabled && row.managementBlockedReason === undefined : fs.existsSync(path.join(bundleRoot, "agent.json"))) return []
  }
  return v2Agents
}

/** Whether any agent is under `bundlesRoot`, counting one that is off, not set up yet or whose agent.json doesn't parse. */
export function anyAgentIn(bundlesRoot: string): boolean {
  const libraries = new Set(listAllBundleAgents({ bundlesRoot }).filter((row) => isLibraryKind(row.kind)).map((row) => row.name))
  return bundleNames(bundlesRoot).some((name) => !libraries.has(name) && fs.existsSync(path.join(bundlesRoot, `${name}.ouro`, "agent.json")))
}

/**
 * The agents a person can pick for a command: the ones v1 can run, and every enabled ouro-v2 agent, which needs no vault,
 * sync or v1 sense. The v1 daemon starts from listHomeBundleAgents, which leaves those ouro-v2 agents out. One with no AI
 * behind it gives way to those that have one, as it does in ouro-v2; `--agent` still reaches it.
 */
export function listChoosableAgents(options: AgentDiscoveryOptions & { bundlesRoot: string }): string[] {
  const names = listAllBundleAgents(options)
    .filter((row) => row.enabled && !isLibraryKind(row.kind))
    .filter((row) => row.managementBlockedReason === undefined || runsOnOuroV2(path.join(options.bundlesRoot, `${row.name}.ouro`)))
    .map((row) => row.name)
  const real = names.filter((name) => !hasNoModel(path.join(options.bundlesRoot, `${name}.ouro`)))
  return real.length > 0 ? real : names
}

/** Whether an agent answers from ouro-v2's built-in stand-in, as the one `ouro-v2 up --synthetic` makes does. */
export function hasNoModel(bundleRoot: string): boolean {
  const { outward, humanFacing } = readJsonObject(path.join(bundleRoot, "agent.json")) as Record<string, { provider?: unknown } | undefined>
  return (outward ?? humanFacing)?.provider === "synthetic"
}

/** An ouro-v2 agent whose bundle is on this machine. */
export interface V2Agent {
  name: string
  bundleRoot: string
  enabled: boolean
  /** Whether it has run on this machine, or launchd is meant to run it here. A bundle that was only cloned may belong to an agent running on another machine. */
  here: boolean
  /** A marker alone can't take a bundle away from v1. Only status asks ouro-v2 to verify it. */
  verifyStartup?: boolean
}

/** Every ouro-v2 agent under `bundlesRoot`, with one whose agent.json doesn't parse counted as enabled. */
export function listV2Agents(bundlesRoot: string, homeDir: string = os.homedir(), purpose?: "status"): V2Agent[] {
  const rows = new Map(listAllBundleAgents({ bundlesRoot }).map((row) => [row.name, row]))
  return bundleNames(bundlesRoot).flatMap((name) => {
    const bundleRoot = path.join(bundlesRoot, `${name}.ouro`)
    // listAllBundleAgents leaves out a bundle that is a link to one kept elsewhere.
    const discovered = rows.get(name)
    const row = discovered ?? readJsonObject(path.join(bundleRoot, "agent.json"))
    if (isLibraryKind(row.kind)) return []
    const known = runsOnOuroV2(bundleRoot)
    if (!known && (purpose !== "status" || row.enabled === false || !hasStartupOwnerFile(bundleRoot))) return []
    return [{
      name,
      bundleRoot,
      enabled: row.enabled !== false,
      ...(!known && !discovered?.managementBlockedReason ? { verifyStartup: true } : {}),
      here: [
        path.join(bundleRoot, "state", "ouro.db"),
        path.join(bundleRoot, "state", "daemon.json"),
        path.join(homeDir, "Library", "LaunchAgents", `bot.ouro.v2.${name}.plist`),
      ].some((file) => fs.existsSync(file)),
    }]
  })
}

function bundleNames(bundlesRoot: string): string[] {
  try {
    return fs.readdirSync(bundlesRoot).filter((name) => name.endsWith(".ouro")).map((name) => name.slice(0, -".ouro".length)).sort()
  } catch {
    return []
  }
}

/** Where to look for the ouro-v2 program: the machine it is on, so tests can name another. */
export interface OuroV2Lookup {
  searchPath?: string
  homeDir?: string
  platform?: NodeJS.Platform
}

/** The installed ouro-v2 program, from PATH or else ~/.local/bin, its documented place; null when there is none. */
export function findOuroV2Binary(lookup: OuroV2Lookup = {}): string | null {
  const { searchPath = process.env.PATH ?? "", homeDir = os.homedir(), platform = process.platform } = lookup
  const name = platform === "win32" ? "ouro-v2.exe" : "ouro-v2"
  const dirs = [...searchPath.split(path.delimiter).filter(Boolean), path.join(homeDir, ".local", "bin")]
  return dirs.map((dir) => path.join(dir, name)).find(isExecutableFile) ?? null
}

function isExecutableFile(file: string): boolean {
  try {
    fs.accessSync(file, fs.constants.X_OK)
    return fs.statSync(file).isFile()
  } catch {
    return false
  }
}

/** Opens `ouro-v2 chat` on the bundle in this terminal and resolves with its exit code, or null when ouro-v2 isn't installed. */
export async function startV2Chat(agent: string, bundleRoot: string, lookup: OuroV2Lookup = {}): Promise<number | null> {
  const binary = findOuroV2Binary(lookup)
  if (!binary) return null
  emitNervesEvent({
    component: "daemon",
    event: "daemon.v2_chat_opened",
    message: "handed the chat to ouro-v2",
    meta: { agent, bundleRoot, binary },
  })
  // The chat draws on its output, and says on the other why it couldn't start.
  return await runInTerminal(binary, ["chat", "--bundle", bundleRoot], undefined, { agent, errorsOnly: true, chat: true })
}

/**
 * `ouro-v2 auth` arguments: take the credential from stdin, or from the agent's vault. `ouro` itself takes neither flag.
 * Without "new-in-vault", ouro-v2 keeps an API key of its own that differs from the vault's, and says so.
 */
export function v2AuthArgs(provider: string, from: "stdin" | "vault" | "new-in-vault"): string[] {
  if (from === "stdin") return ["--provider", provider, "--credential-stdin"]
  // An older ouro-v2 knows no --replace, and Copilot's sign-in needs none.
  const replace = from === "new-in-vault" && provider !== "github-copilot" ? ["--replace"] : []
  return ["--provider", provider, "--from-vault", ...replace]
}

/**
 * The ouro-v2 commands whose answers are about the setup and suggest what to type next. The others print what an agent
 * said, remembers or asks approval for, which must reach the reader as it is, so only their errors are said as `ouro`'s.
 */
const SUGGESTS = new Set(["auth", "backup", "cancel", "connect-messages", "doctor", "models", "restart", "rollback", "senses", "vault"])

/** Of those, what is about this computer or several agents, so no one agent is known. */
const OF_NO_AGENT = new Set(["connect-messages", "doctor", "rollback"])

/** What these print belongs to somebody else: the coding tool that reads it, or the tool that was called and failed. */
const NOT_ITS_OWN = /^(?:mcp-serve|acp-serve|mcp call)(?: |$)/

/** Whose answer names `ouro` commands, "" when no agent is known, and whether all of it does or only its errors. */
interface SaysOuro {
  agent: string
  errorsOnly: boolean
  chat?: true
  json?: boolean
  only?: "search" | "undo"
}

function suggestsFor(args: string[]): SaysOuro | undefined {
  if (NOT_ITS_OWN.test(args.slice(0, 2).join(" "))) return undefined
  const bundle = args.includes("--bundle") ? args[args.indexOf("--bundle") + 1] : undefined
  const agent = bundle ? path.basename(bundle, ".ouro") : ""
  const json = args.includes("--json")
  if (agent !== "" && args[0] === "memory" && args[1] === "search") return { agent, errorsOnly: false, json, only: "search" }
  if (agent !== "" && args[0] === "undo-later" && !json) return { agent, errorsOnly: false, only: "undo" }
  // Its answer is a secret for the next command in the pipe, which has to be this process's own output.
  if (args.slice(0, 3).join(" ") === "vault item get") return { agent, errorsOnly: true }
  return { agent, errorsOnly: !SUGGESTS.has(args[0]!) || (agent === "" && !OF_NO_AGENT.has(args[0]!)), json }
}

/**
 * Runs one `ouro-v2` command line in this terminal and resolves with its exit code, or null when ouro-v2 isn't installed.
 * `input` goes to its stdin in place of the terminal's, so a secret stays out of its arguments. `aboutAgent` names the
 * agent for a command that takes no `--bundle`, so its answer can suggest `ouro` commands too.
 */
export async function runV2Command(name: string, args: string[], lookup: OuroV2Lookup & { input?: string; aboutAgent?: string } = {}): Promise<number | null> {
  const binary = findOuroV2Binary(lookup)
  if (!binary) return null
  // The arguments stay out of the log: a memory search's words can be private.
  emitNervesEvent({
    component: "daemon",
    event: "daemon.v2_command_run",
    message: "handed a command to ouro-v2",
    meta: { command: name, binary },
  })
  return await runInTerminal(binary, args, lookup.input, lookup.aboutAgent === undefined ? suggestsFor(args) : { agent: lookup.aboutAgent, errorsOnly: false })
}

/** Runs `sense-a2a`, which every ouro-v2 release installs beside it, in this terminal; null when it isn't there. */
export async function runA2AProgram(args: string[], lookup: OuroV2Lookup = {}): Promise<number | null> {
  const binary = findOuroV2Binary(lookup)
  const program = binary && path.join(path.dirname(binary), `sense-a2a${path.extname(binary)}`)
  if (!program || !isExecutableFile(program)) return null
  emitNervesEvent({ component: "daemon", event: "daemon.a2a_program_run", message: "handed a command to sense-a2a", meta: { command: args[0], program } })
  return await runInTerminal(program, args)
}

/** How a captured `ouro-v2` command ended. */
export interface V2Answer {
  /** Null when it took too long: it was stopped, so what it did is unknown, or left running when that was asked for. */
  exitCode: number | null
  stdout: string
  stderr: string
  /** The folder where one left running goes on writing its output. The system clears old temporary folders. */
  outputDir?: string
}

// Origin: the agent session building #3238 chose 2 minutes on 2026-12-24, so that one stuck agent can't hide the others
// from `ouro status`, `up`, `stop` and `doctor`. A guess with room to spare: ouro-v2's own longest wait for a start is
// 60 seconds (UP_ANSWERS in engine/crates/ouro-cli/src/lib.rs). Raise it if a healthy command ever needs longer.
const V2_ANSWERS_WITHIN_MS = 2 * 60_000

/** How long to wait for an `ouro-v2` command, and what happens to one that takes longer. */
export interface V2Patience {
  withinMs?: number
  /** Let it finish by itself after the wait, even once this process and its launchd job have ended. */
  leaveRunning?: boolean
}

/** Runs one `ouro-v2` command line and resolves with what it printed, or null when ouro-v2 isn't installed. */
export async function captureV2Command(args: string[], lookup: OuroV2Lookup & V2Patience = {}): Promise<V2Answer | null> {
  const binary = findOuroV2Binary(lookup)
  if (!binary) return null
  emitNervesEvent({
    component: "daemon",
    event: "daemon.v2_command_captured",
    message: "asked ouro-v2 and kept its answer",
    meta: { command: args[0], binary },
  })
  // Files, because a daemon that `ouro-v2 up` leaves running could hold a pipe open and keep this waiting.
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-v2-answer-"))
  const out = path.join(dir, "out")
  const err = path.join(dir, "err")
  const outFd = fs.openSync(out, "w", 0o600)
  const errFd = fs.openSync(err, "w", 0o600)
  let leftRunning = false
  try {
    const exitCode = await new Promise<number | null>((resolve, reject) => {
      const child = spawn(binary, args, { stdio: ["ignore", outFd, errFd], detached: lookup.leaveRunning === true })
      const timer = setTimeout(() => {
        leftRunning = lookup.leaveRunning === true
        if (leftRunning) child.unref()
        else child.kill("SIGKILL")
        resolve(null)
      }, lookup.withinMs ?? V2_ANSWERS_WITHIN_MS)
      child.once("error", (error) => {
        clearTimeout(timer)
        reject(error)
      })
      child.once("exit", (code, signal) => {
        clearTimeout(timer)
        resolve(code ?? 128 + os.constants.signals[signal!])
      })
    })
    return { exitCode, stdout: fs.readFileSync(out, "utf-8"), stderr: fs.readFileSync(err, "utf-8"), ...(leftRunning ? { outputDir: dir } : {}) }
  } catch (error) {
    return { exitCode: 126, stdout: "", stderr: `${binary} can't start: ${String(error)}` }
  } finally {
    fs.closeSync(outFd)
    fs.closeSync(errFd)
    if (!leftRunning) {
      fs.rmSync(out)
      fs.rmSync(err)
      fs.rmdirSync(dir)
    }
  }
}

/** Passes `from` on to `to` line by line, with ouro-v2's commands named as `ouro` ones. */
function passOnAsOuro(from: NodeJS.ReadableStream, to: NodeJS.WritableStream, asOuro: (text: string) => string): void {
  const decoder = new StringDecoder("utf-8")
  let line = ""
  from.on("data", (chunk: Buffer) => {
    line += decoder.write(chunk)
    const whole = line.lastIndexOf("\n") + 1
    if (whole > 0) to.write(asOuro(line.slice(0, whole)))
    line = line.slice(whole)
  })
  from.on("end", () => {
    line += decoder.end()
    if (line) to.write(asOuro(line))
  })
}

async function runInTerminal(binary: string, args: string[], input?: string, says?: SaysOuro): Promise<number> {
  let asOuro: ((text: string) => string) | undefined
  let answerAsOuro: ((text: string) => string) | undefined
  if (says) {
    // Loaded here because this file is part of every `ouro` start.
    const { sayOuro, sayOuroInJson, sayOuroOfASearch, sayOuroOfATurn, sayOuroOfAnUndo } = await import("./say-ouro")
    const say = says.chat ? sayOuroOfATurn : sayOuro
    const { commandsHere } = await import("./hatch-prompts")
    const ouro = ouroHere()
    const words = (text: string): string => commandsHere(say(text, says.agent), ouro)
    asOuro = words
    answerAsOuro = says.only === "search" ? (text) => sayOuroOfASearch(text, words, says.json === true) : says.only === "undo" ? (text) => sayOuroOfAnUndo(text, words) : says.json ? (text) => sayOuroInJson(text, words) : words
  }
  let child: ChildProcess | undefined
  // A coding tool stops its server by signalling this process alone, and must not leave ouro-v2 behind.
  const passOn = (signal: NodeJS.Signals): void => { child?.kill(signal) }
  // In a terminal, Ctrl-C reaches both processes. ouro-v2 decides what it means; this one must outlive it to pass on its exit code.
  const onInterrupt = process.stdin.isTTY ? (): void => {} : passOn
  process.on("SIGINT", onInterrupt)
  process.on("SIGTERM", passOn)
  process.on("SIGHUP", passOn)
  try {
    return await new Promise<number>((resolve, reject) => {
      const errors = says ? "pipe" : "inherit"
      child = spawn(binary, args, { stdio: [input === undefined ? "inherit" : "pipe", says?.errorsOnly ? "inherit" : errors, errors] })
      if (answerAsOuro && !says!.errorsOnly) passOnAsOuro(child.stdout!, process.stdout, answerAsOuro)
      if (asOuro) passOnAsOuro(child.stderr!, process.stderr, asOuro)
      // One that ends without reading its input says why itself, and its exit code comes back.
      child.stdin?.on("error", () => {}).end(input)
      child.once("error", reject)
      // "close" comes once its output has been read to the end. Every daemon ouro-v2 starts has its own output, so none holds this one open.
      child.once("close", (code, signal) => resolve(code ?? 128 + os.constants.signals[signal!]))
    })
  } finally {
    process.off("SIGINT", onInterrupt)
    process.off("SIGTERM", passOn)
    process.off("SIGHUP", passOn)
  }
}
