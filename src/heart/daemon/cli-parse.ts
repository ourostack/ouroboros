/**
 * CLI argument parsing — converts argv into OuroCliCommand objects.
 *
 * Pure functions: no side effects, no daemon communication.
 * Each command group has its own parser; parseOuroCommand dispatches.
 */

import { showableCliArgs } from "./cli-arg-redaction"
import type { ServiceSupervision } from "./linux-service"
import * as fs from "fs"
import * as path from "path"
import valid from "semver/functions/valid"
import type { AgentProvider } from "../identity"
import type { ProviderLane } from "../provider-lanes"
import type { VaultUnlockStoreKind } from "../../repertoire/vault-unlock"
import { isIdentityProvider } from "@ouro.bot/friends/types"
import type { Facing, TrustLevel } from "@ouro.bot/friends"
import type { HatchCredentialsInput } from "../hatch/hatch-flow"
import type { ConnectTarget, DnsWorkflowAction, OuroCliCommand, RsvpCliMode, RsvpCutoverAction, RsvpSmokeMode, RsvpSmokeSurface } from "./cli-types"
import type { VaultItemTemplate } from "./vault-items"
import { getCommandHelp, suggestCommand } from "./cli-help"
import { parseShepherdOperation, SHEPHERD_UUID } from "../shepherd/operations"
import { parseNotifySession } from "../../senses/voice/local-audio-control"
import type { LocalAudioJoinRequest } from "../../senses/voice/local-audio-transport"
import { deskUsage, parseDeskCommand } from "./cli-desk"
import { shellArg } from "./mcp-canary"
import { isHabitRunTrigger } from "../../arc/flight-recorder"
import type { HabitRunTrigger } from "../../arc/flight-recorder"
import type { HabitSummaryWhich } from "../habits/habit-session-summary"
import { DEFAULT_NERVES_PROCESS } from "../../nerves/review/core"
import { isSafePrunableAgentName } from "./prunable-bundle"
import { mailboxUsageLines, parseMailboxCli, readMailboxDoors, type MailboxActionId } from "../letters/doors"
import {
  isVaultItemTemplate,
  normalizePorkbunOpsAccount,
  normalizeVaultItemFieldName,
  normalizeVaultItemName,
  PORKBUN_OPS_COMPATIBILITY_ALIAS,
  PORKBUN_OPS_CREDENTIAL_PREFIX,
  porkbunOpsCredentialItemName,
} from "./vault-items"

// ── Shared helpers ──

export function extractAgentFlag(args: string[]): { agent?: string; rest: string[] } {
  const idx = args.indexOf("--agent")
  if (idx === -1 || idx + 1 >= args.length) return { rest: args }
  const agent = args[idx + 1]
  const rest = [...args.slice(0, idx), ...args.slice(idx + 2)]
  return { agent, rest }
}

const VOICE_USAGE = "Usage: ouro voice join [--agent <name>] [--friend <id>] [--participants <text>] [--occasion <text>] [--mode <conversation>] | ouro voice leave [--agent <name>] | ouro voice status [--agent <name>]"

const VOICE_TEXT_FLAGS: Record<string, "friendId" | "participants" | "occasion" | "ownerName" | "silentConsent"> = {
  "--friend": "friendId",
  "--participants": "participants",
  "--occasion": "occasion",
  "--owner-name": "ownerName",
  "--silent-consent": "silentConsent",
}

function parseVoicePositiveInt(value: string | undefined): number {
  if (!value || !/^[1-9]\d*$/.test(value)) throw new Error(VOICE_USAGE)
  return Number(value)
}

/**
 * File mode hands these paths to sox, which treats a bare `-` as standard input and `-d` or `-t`
 * style words as devices and options. Only a real file path is allowed: absolute after resolving, a
 * regular file for input, and a regular file (or new file) in an existing directory for output.
 */
function validateVoiceFile(flag: string, value: string, kind: "input" | "output"): string {
  const fail = (why: string): never => { throw new Error(`${flag} ${why}. ${VOICE_USAGE}`) }
  if (value.startsWith("-")) return fail("must be a regular file path, not a dash or option")
  const resolved = path.resolve(value)
  const describe = (file: string): fs.Stats | undefined => {
    try { return fs.statSync(file) } catch { return undefined }
  }
  const stat = describe(resolved)
  if (kind === "input") {
    if (!stat) return fail(`file ${resolved} does not exist`)
    if (!stat.isFile()) return fail(`must be a regular file, and ${resolved} is not`)
    return resolved
  }
  if (stat) {
    if (!stat.isFile()) return fail(`must be a regular file, and ${resolved} is not (no devices or directories)`)
    return resolved
  }
  const parent = describe(path.dirname(resolved))
  if (!parent?.isDirectory()) return fail(`needs an existing directory, and ${path.dirname(resolved)} is not one`)
  return resolved
}

/** `ouro voice join|leave|status`: the local audio lane. Device names are never arguments. */
function parseVoiceCommand(args: string[]): OuroCliCommand {
  const [sub, ...flags] = args
  if (sub !== "join" && sub !== "leave" && sub !== "status") throw new Error(VOICE_USAGE)
  const request: LocalAudioJoinRequest = { agentName: "" }
  let agent: string | undefined
  let inputPath: string | undefined
  let outputPath: string | undefined
  for (let i = 0; i < flags.length; i += 1) {
    const flag = flags[i]
    if (flag === "--owner-alone" && sub === "join") {
      request.ownerAlone = true
      continue
    }
    const value = flags[i + 1]
    if (value === undefined || value.startsWith("--")) throw new Error(VOICE_USAGE)
    i += 1
    if (flag === "--agent") {
      agent = value
    } else if (sub !== "join") {
      throw new Error(VOICE_USAGE)
    } else if (flag in VOICE_TEXT_FLAGS) {
      request[VOICE_TEXT_FLAGS[flag]!] = value
    } else if (flag === "--mode") {
      if (value !== "conversation") throw new Error(VOICE_USAGE)
      request.mode = "conversation"
    } else if (flag === "--notify-session") {
      const notify = parseNotifySession(value)
      if (!notify) throw new Error(VOICE_USAGE)
      request.notify = notify
    } else if (flag === "--input-file") {
      inputPath = validateVoiceFile(flag, value, "input")
    } else if (flag === "--output-file") {
      outputPath = validateVoiceFile(flag, value, "output")
    } else if (flag === "--idle-silence-ms") {
      request.idleSilenceMs = parseVoicePositiveInt(value)
    } else if (flag === "--max-duration-ms") {
      request.maxDurationMs = parseVoicePositiveInt(value)
    } else {
      throw new Error(VOICE_USAGE)
    }
  }
  const named = agent ? { agent } : {}
  if (sub !== "join") return { kind: sub === "leave" ? "voice.leave" : "voice.status", ...named }
  if ((inputPath === undefined) !== (outputPath === undefined)) throw new Error(VOICE_USAGE)
  if (inputPath !== undefined && outputPath !== undefined) request.files = { inputPath, outputPath }
  return { kind: "voice.join", ...named, request }
}

const SERVICE_USAGE = "Usage: ouro service install --init <sysv|systemd> [--path <file>] [--print] [--min-mem-available-mb <mb>] [--max-old-space-size <mb>] [--oom-score-adj <-1000..1000>] [--alert-file <file>] [--worker-idle-minutes <min>] | ouro service uninstall"

function parseServiceCommand(args: string[]): OuroCliCommand {
  const [sub, ...rest] = args
  if (sub === "uninstall" && rest.length === 0) return { kind: "service.uninstall" }
  if (sub !== "install") throw new Error(SERVICE_USAGE)
  let init: "sysv" | "systemd" | undefined
  let servicePath: string | undefined
  let print = false
  const supervision: ServiceSupervision = {}
  const integer = (value: string | undefined, min: number, max: number): number | undefined => {
    if (value === undefined || !/^-?\d+$/.test(value)) return undefined
    const parsed = Number(value)
    return parsed >= min && parsed <= max ? parsed : undefined
  }
  for (let index = 0; index < rest.length; index += 1) {
    const token = rest[index]
    const value = rest[index + 1]
    const megabytes = integer(value, 1, 1_048_576)
    const oomScoreAdj = integer(value, -1000, 1000)
    if (token === "--min-mem-available-mb" && megabytes !== undefined && supervision.minMemAvailableMb === undefined) {
      supervision.minMemAvailableMb = megabytes
      index += 1
    } else if (token === "--max-old-space-size" && megabytes !== undefined && supervision.maxOldSpaceMb === undefined) {
      supervision.maxOldSpaceMb = megabytes
      index += 1
    } else if (token === "--oom-score-adj" && oomScoreAdj !== undefined && supervision.oomScoreAdj === undefined) {
      supervision.oomScoreAdj = oomScoreAdj
      index += 1
    } else if (token === "--alert-file" && value && !value.startsWith("--") && supervision.alertFile === undefined) {
      supervision.alertFile = value
      index += 1
    } else if (token === "--worker-idle-minutes" && megabytes !== undefined && supervision.workerIdleMinutes === undefined) {
      supervision.workerIdleMinutes = megabytes
      index += 1
    } else if (token === "--init" && (value === "sysv" || value === "systemd") && init === undefined) {
      init = value
      index += 1
    } else if (token === "--path" && value && !value.startsWith("--") && servicePath === undefined) {
      servicePath = value
      index += 1
    } else if (token === "--print" && !print) {
      print = true
    } else {
      throw new Error(SERVICE_USAGE)
    }
  }
  if (!init) throw new Error(SERVICE_USAGE)
  return { kind: "service.install", init, print, ...(servicePath ? { path: servicePath } : {}), ...(Object.keys(supervision).length > 0 ? { supervision } : {}) }
}

const SELF_UPDATE_USAGE = "Usage: ouro self-update [--unattended] | ouro self-update enable [--full] [--min-mem-available-mb <mb>] [--reserve-mb <mb>] [--keep-versions <n>] | ouro self-update disable | ouro self-update status"

function parseSelfUpdateHostCommand(args: string[]): OuroCliCommand {
  const [action, ...rest] = args
  if (action !== "enable") {
    if (rest.length > 0) throw new Error(SELF_UPDATE_USAGE)
    return action === "disable" ? { kind: "self-update.disable" } : { kind: "self-update.status" }
  }
  const options: { full?: boolean; minMemAvailableMb?: number; reserveMb?: number; keepVersions?: number } = {}
  const megabytes = (value: string | undefined): number | undefined =>
    value !== undefined && /^\d+$/.test(value) && Number(value) <= 1_048_576 ? Number(value) : undefined
  for (let index = 0; index < rest.length; index += 1) {
    const token = rest[index]
    const value = megabytes(rest[index + 1])
    if (token === "--full" && options.full === undefined) {
      options.full = true
    } else if (token === "--min-mem-available-mb" && value !== undefined && options.minMemAvailableMb === undefined) {
      options.minMemAvailableMb = value
      index += 1
    } else if (token === "--reserve-mb" && value !== undefined && options.reserveMb === undefined) {
      options.reserveMb = value
      index += 1
    } else if (token === "--keep-versions" && value !== undefined && value >= 2 && value <= 100 && options.keepVersions === undefined) {
      options.keepVersions = value
      index += 1
    } else {
      throw new Error(SELF_UPDATE_USAGE)
    }
  }
  return { kind: "self-update.enable", ...options }
}

const GIT_USAGE = "Usage: ouro git install [--force] | ouro git status"

function parseGitCommand(args: string[]): OuroCliCommand {
  const [sub, ...rest] = args
  if (sub === "status" && rest.length === 0) return { kind: "git.status" }
  if (sub === "install" && rest.length === 0) return { kind: "git.install", force: false }
  if (sub === "install" && rest.length === 1 && rest[0] === "--force") return { kind: "git.install", force: true }
  throw new Error(GIT_USAGE)
}

function parseLogsCommand(args: string[]): OuroCliCommand {
  if (args.length === 0) return { kind: "daemon.logs" }
  if (args[0] !== "prune") throw new Error("Usage: ouro logs prune [--agent <name>]")

  const tail = args.slice(1)
  const agentFlagCount = tail.filter((token) => token === "--agent").length
  const { agent, rest } = extractAgentFlag(tail)
  if (
    agentFlagCount > 1 ||
    rest.length > 0 ||
    (agentFlagCount === 1 && !agent) ||
    (agent !== undefined && !isSafePrunableAgentName(agent))
  ) {
    throw new Error("Usage: ouro logs prune [--agent <name>]")
  }
  return { kind: "daemon.logs.prune", ...(agent ? { agent } : {}) }
}

export function extractFacingFlag(args: string[]): { facing?: Facing; rest: string[] } {
  const idx = args.indexOf("--facing")
  if (idx === -1 || idx + 1 >= args.length) return { rest: args }
  const value = args[idx + 1]
  if (value !== "human" && value !== "agent") {
    throw new Error(`--facing must be 'human' or 'agent'`)
  }
  const rest = [...args.slice(0, idx), ...args.slice(idx + 2)]
  return { facing: value, rest }
}

export function facingToProviderLane(facing: Facing): ProviderLane {
  return facing === "human" ? "outward" : "inner"
}

function isProviderLane(value: unknown): value is ProviderLane {
  return value === "outward" || value === "inner"
}

function helpCommandName(args: string[]): string | undefined {
  const positional: string[] = []
  for (const arg of args) {
    if (arg === "--help" || arg === "-h") break
    if (arg.startsWith("-")) break
    positional.push(arg)
  }
  return positional.length > 0 ? positional.join(" ") : undefined
}

/** The command a line with --help is about: the longest one its words name, so a search's own words are left out. */
function helpForLine(args: string[]): string | undefined {
  const words = helpCommandName(args[0] === "--agent" ? args.slice(2) : args)?.split(" ") ?? []
  for (let count = words.length; count > 0; count--) {
    const name = words.slice(0, count).join(" ")
    if (getCommandHelp(name)) return name
  }
  return words.length > 0 ? words.join(" ") : undefined
}

function extractLaneFlag(args: string[]): { lane?: ProviderLane; rest: string[] } {
  const idx = args.indexOf("--lane")
  if (idx === -1 || idx + 1 >= args.length) return { rest: args }
  const value = args[idx + 1]
  if (!isProviderLane(value)) {
    throw new Error("--lane must be 'outward' or 'inner'")
  }
  const rest = [...args.slice(0, idx), ...args.slice(idx + 2)]
  return { lane: value, rest }
}

const AGENT_PROVIDERS: readonly AgentProvider[] = ["azure", "anthropic", "minimax", "openai-codex", "github-copilot", "openai-compatible", "openai-compatible-gemini"]

export function isAgentProvider(value: unknown): value is AgentProvider {
  return (AGENT_PROVIDERS as readonly unknown[]).includes(value)
}

function authProvider(value: string | undefined): AgentProvider {
  if (isAgentProvider(value)) return value
  const wrong = value === undefined ? "--provider needs a name." : `Unknown provider \`${value}\`.`
  throw new Error(`${wrong} Use --provider ${AGENT_PROVIDERS.join("|")}.`)
}

function unknownAuthArgument(command: "ouro auth" | "ouro auth verify", word: string): Error {
  if (word === "--agent") return new Error(`--agent needs a name: \`${command} --agent <name>\`.`)
  const instead = isAgentProvider(word)
    ? `Use \`${command} --provider ${word}\`.`
    : `Use \`ouro auth --agent <name> --provider <name>\` to sign in, \`ouro auth verify --agent <name>\` to check a sign-in, or \`ouro auth --help\` for the rest.`
  return new Error(`Unknown argument \`${word}\`. ${instead}`)
}

export function usage(): string {
  return [
    "Usage:",
    "  ouro [up] [--no-repair]",
    "  ouro up [--no-repair] [--latest]",
    "  ouro dev [--repo-path <path>] [--clone [--clone-path <path>]]",
    "  ouro stop|down|status|logs|hatch",
    "  ouro status --agent <name>",
    "  ouro use [--agent <name>] --lane outward|inner --provider <provider> --model <model> [--force]",
    "  ouro check [--agent <name>] --lane outward|inner",
    "  ouro repair [--agent <name>]",
    "  ouro provider refresh [--agent <name>]",
    "  ouro help [<command>] [--json]",
    "  ouro changelog [--from <version>]",
    "  ouro -v|--version",
    "  ouro auth [--agent <name>] [--provider <provider>]",
    "  ouro auth --agent <name> --provider <provider> --api-key-file <path> [--base-url <url>]",
    "  ouro account ensure [--agent <name>] [--rotate-missing-mail-keys]",
    "  ouro connect [providers|search|perplexity|embeddings|teams|imessage|mail|voice|a2a|telegram|workbench] [--agent <name>] [--rotate-missing-mail-keys]",
    "  ouro connect search|telegram [--agent <name>] [--api-key-file <path>]",
    "  ouro mail backfill-indexes [--agent <name>] [--foreground]",
    "  ouro mail sweep-orphans [--agent <name>] [--live]",
    "  ouro mail sync-cache [--agent <name>]",
    "  ouro auth --provider <provider> [--agent <name>] [--credential-stdin] [--second] [--check] [--delete] [--from-vault] [--replace] [--json]",
    "  ouro auth verify [--agent <name>] [--provider <provider>]",
    "  ouro vault create [--agent <name>] --email <email> [--server <url>] [--store <store>]",
    "  ouro vault replace [--agent <name>] [--email <email>] [--server <url>] [--store <store>]",
    "  ouro vault recover [--agent <name>] --from <json> [--from <json>] [--email <email>] [--server <url>] [--store <store>]",
    "  ouro vault unlock [--agent <name>] [--store auto|macos-keychain|windows-dpapi|linux-secret-service|plaintext-file|sealed-file] [--from-escrow <buddy>]",
    "  ouro vault escrow [--agent <name>] [--json]",
    "  ouro vault status [--agent <name>] [--store auto|macos-keychain|windows-dpapi|linux-secret-service|plaintext-file|sealed-file]",
    "  ouro vault config set [--agent <name>] --key <path> [--value <value> | --value-file <path>] [--scope agent|machine]",
    "  ouro vault config status [--agent <name>] [--scope agent|machine|all]",
    "  ouro vault copies-key [--agent <name>] [--new]",
    "  ouro vault share [--agent <name>] --item <path> [--website <url>] [--name <name>]",
    "  ouro vault shared-login [--agent <name>] [--item <name or host>]",
    "  ouro vault provider-credential [--agent <name>] [--save-from <file>]",
    "  ouro vault a2a-key [--agent <name>] (--did <did> | --save-from <file>)",
    "  ouro vault item set [--agent <name>] --item <path> --secret-field <name> [--secret-stdin] [--public-field <key=value>] [--note <text>]",
    "  ouro vault item get --agent <name> --item <path> [--secret-field <name>]",
    "  ouro vault item status [--agent <name>] --item <path>",
    "  ouro vault item list [--agent <name>] [--prefix <path-prefix>]",
    "  ouro vault ops porkbun set [--agent <name>] --account <account>",
    "  ouro vault ops porkbun status [--agent <name>] [--account <account>]",
    "  ouro dns backup|plan|apply|verify|rollback|certificate [--agent <name>] --binding <path> [--output <path>] [--backup <path>] [--yes]",
    "  ouro chat <agent>",
    "  ouro msg --to <agent> --why <reason> [--from <name>] [--session <id>] [--task <ref>] <message>",
    "  ouro event submit [--agent <agent>] --source <source> --type <event-type> --id <provider-id> [--summary <text>] [--evidence <path>] [--payload <path>] [--priority <high|normal|low>] [--no-wake]",
    "  ouro event repair --manifest <path>",
    "  ouro poke <agent> --task <task-id>",
    "  ouro poke <agent> --habit <name> [--trigger poke|launchd|cron|overdue|manual]",
    "  ouro habit list [--agent <name>]",
    "  ouro habit create [--agent <name>] <name> [--cadence <interval>]",
    "  ouro habit runs [--agent <name>] [--limit <n>]",
    "  ouro habit inspect [--agent <name>] <runId>",
    "  ouro habit summary [--agent <name>] (--run-id <id>|--habit <name>|--operation-id <id>) [--which latest|previous|latest-success|latest-failure] [--json]",
    "  ouro habit cancel --agent <name> --habit <name> --evidence <bridge-id>",
    "  ouro habit probe --agent <name> --habit <name> --no-send [--json]",
    "  ouro link <agent> --friend <id> --provider <provider> --external-id <external-id>",
    "  ouro bluebubbles replay [--agent <name>] --message-guid <guid> [--event-type new-message|updated-message] [--json]",
    "  ouro bluebubbles context-smoke [--agent <name>] --message-guid <guid> [--persist] [--json]",
    "  ouro bluebubbles host install|status|repair|remove [--username <name> --uid <uid> --home <path>] [--json]",
    "  ouro bluebubbles host collect --request-id <id> [--json]",
    "  ouro rsvp <doctor|incident|cutover|legacy-render|replay|config|habit|import-legacy|refresh|compare|smoke> ...",
    "  ouro rsvp doctor [--agent <name>] [--strict] [--output <path>] [--json]",
    "  ouro rsvp incident [--agent <name>] [--output <path>] [--json]",
    "  ouro rsvp cutover [--agent <name>] --legacy-root <path> --action check|quarantine-launchd|retire-legacy-send-config [--yes] [--output <path>] [--json]",
    "  ouro rsvp legacy-render --legacy-root <path> [--agent <name>] [--output <path>] [--json]",
    "  ouro rsvp replay [--agent <name>] --fixture <path> [--output <path>] [--json]",
    "  ouro rsvp config import-legacy [--agent <name>] --legacy-root <path> --mode shadow|live [--yes] [--output <path>] [--json]",
    "  ouro rsvp import-legacy [--agent <name>] --legacy-root <path> --mode shadow|live [--yes] [--output <path>] [--json]",
    "  ouro rsvp habit stage [--agent <name>] [--name <rsvp-name>] [--title <title>] [--report-title <title>] --mode shadow|live --cadence '<cron>' [--output <path>] [--json]",
    "  ouro rsvp refresh [--agent <name>] [--habit <rsvp-name>] --mode shadow|live [--no-send|--allow-send] [--output <path>] [--json]",
    "  ouro rsvp compare [--agent <name>] --native <path> --legacy <path> [--output <path>] [--json]",
    "  ouro rsvp smoke [--agent <name>] --mode preflight|live --surface bluebubbles [--question <text>] [--allow-send] [--output <path>] [--replay-output <path>] [--json]",
    "  ouro friend list [--agent <name>]",
    "  ouro friend show <id> [--agent <name>]",
    "  ouro friend create --name <name> [--trust <level>] [--agent <name>]",
    "  ouro friend update <id> [--trust <level>] [--admission <state>] [--initiative <policy>] [--profile <id>] [--agent <name>]",
    "  ouro thoughts [--last <n>] [--json] [--follow] [--agent <name>]",
    "  ouro private decisions [--agent <name>] [--limit <n>] [--json]",
    "  ouro private status [--agent <name>] [--json]",
    "  ouro work card|sentinel [refresh] [--agent <name>] [--format text|json|--json]",
    "  ouro work sentinel refresh [--agent <name>] [--format text|json|--json]",
    "  ouro attention [--agent <name>]",
    "  ouro attention show <id> [--agent <name>]",
    "  ouro attention history [--agent <name>]",
    "  ouro nerves-review [--agent <name>] [--process <name>] [--component <substr>] [--event <substr>] [--level <level>] [--since <duration>] [--limit <n>] [--json]",
    "  ouro friend link <agent> --friend <id> --provider <p> --external-id <eid>",
    "  ouro friend unlink <agent> --friend <id> --provider <p> --external-id <eid>",
    "  ouro friend merge --into <friend-id> <friend-id>... [--agent <name>] [--apply]",
    "  ouro friend dedupe [--agent <name>] [--apply]",
    "  ouro a2a card [--agent <name>] [--base-url <url>] [--json]",
    "  ouro a2a onboard [--agent <name>] (--card-url <url>|--did <did:key> --name <name>) [--trust <level>] [--name <name>]",
    "  ouro a2a serve [--agent <name>] [--host <host>] [--port <port>] [--base-url <url>] [--path <path>]",
    "  ouro gateway serve --keys-dir <dir> [--host <host>] [--port <port>] [--state <path>] [--upstream <url>] [--cooldown-minutes <n>]",
    "  ouro a2a identity [--identity-file <path> | --agent <name> [--copy-for-v2 | --change-key]] [--json]",
    "  ouro a2a identity --agent <name> <--change-key | --keep-off-keychain> [--identity-id <id>] [--keychain-service <name>]",
    "  ouro a2a identity --agent <name> <--replace-lost-key | --move-key-file <path> | --copy-key-to <path>> [--identity-id <id>] [--keychain-service <name>] [--plaintext-key-dir <dir>]",
    "  ouro a2a message --to <card-url> --text <text> [--context <id>] [--delegated] [--identity-file <path>] [--json]",
    "  ouro a2a outbox list --to <card-url> [--since <cursor>] [--identity-file <path>] [--json]",
    "  ouro a2a outbox ack --to <card-url> --ids <id,id,...> [--identity-file <path>] [--json]",
    "  ouro a2a outbox resolve --to <card-url> --report <id> --version <version> --note <text> [--identity-file <path>] [--json]",
    "  ouro a2a relay join <url> [--identity-id <id>] [--keychain-service <name>] [--plaintext-key-dir <dir>] [--agent <name>]",
    "  ouro a2a relay leave [--identity-id <id>] [--keychain-service <name>] [--plaintext-key-dir <dir>] [--agent <name>]",
    "  ouro a2a escalation grant --friend <id> --did <did:key> [--source <text>] [--agent <name>]   (run as root)",
    "  ouro a2a escalation revoke --friend <id> [--agent <name>]   (run as root)",
    "  ouro a2a escalation list [--agent <name>]",
    "  ouro a2a delegated-commands grant --friend <id> --did <did:key> [--expires <ISO date>] [--source <text>] [--agent <name>]   (run as root)",
    "  ouro a2a delegated-commands revoke --friend <id> [--agent <name>]   (run as root)",
    "  ouro a2a delegated-commands list [--json] [--agent <name>]",
    "  ouro whoami [--agent <name>]",
    "  ouro voice join [--agent <name>] [--friend <id>] [--participants <text>] [--occasion <text>] [--mode <conversation>] [--owner-alone] [--owner-name <name>] [--silent-consent <statement>]",
    "  ouro voice leave [--agent <name>]",
    "  ouro voice status [--agent <name>]",
    "  ouro presence join [--agent <name>] [--role <role>] [--name <machine name>]",
    "  ouro presence handoff <sense> <machine> [--agent <name>]",
    "  ouro presence status [--agent <name>] [--json]",
    "  ouro presence failover take|release <sense> [--agent <name>] [--reason <why>]",
    "  ouro presence location <place>",
    "  ouro move <agent> here",
    "  ouro shepherd chat --agent <name> [--session <UUID>] [--web]",
    "  ouro shepherd status --agent <name> [--json]",
    "  ouro shepherd inspect --agent <name> [--id <id>|--cursor <cursor>] [--limit <n>] [--json]",
    "  ouro shepherd pause|resume --agent <name> --expected-revision <n> --request-id <id> --host cmux|herdr --session <id> [--json]",
    "  ouro shepherd mandate grant --agent <name> --expected-revision <n> --request-id <id> --project <path> --task <task> --expires-at <ISO time> [--host cmux|herdr [--session <id> [--instance <id>]]] [--json]",
    "  ouro shepherd mandate revoke --agent <name> --expected-revision <n> --request-id <id> --id <mandate-id> [--json]",
    "  ouro shepherd mandate.grant --agent <name> --expected-revision <n> --request-id <id> --project <path> --task <task> --expires-at <ISO time> [--host cmux|herdr [--session <id> [--instance <id>]]] [--json]   (one-word spelling)",
    "  ouro shepherd mandate.revoke --agent <name> --expected-revision <n> --request-id <id> --id <mandate-id> [--json]   (one-word spelling)",
    "  ouro shepherd reconcile --agent <name> --expected-revision <n> --request-id <id> --id <id> --resolution retired|delivered|archived_uncertain_review|archived_uncertain_delivery [--reason <text>] [--json]",
    "  ouro shepherd maintenance --agent <name> --expected-revision <n> --request-id <id> --destination <path> [--json]",
    "  ouro session list [--agent <name>]",
    "  ouro sessions [<session-id>] [--agent <name>] [--show <session-id>] [--session <session-id>] [--message <message-id>] [--limit <n>] [--json]",
    "  ouro obligations [--agent <name>] [--show <promise-id>] [--status pending|closed|all] [--friend <id or name>] [--to <friend>] [--all] [--limit <n>] [--json]",
    "  ouro flight <number> <date> [--from <airport>] [--to <airport>] [--watch <name>] [--agent <name>] [--json]",
    "  ouro peer-board [--agent <name>] [--json]",
    "  ouro memory search [--agent <name>] <words> [--kind <kind>] [--limit <n>] [--json]",
    "  ouro ax usage [--agent <name>] [--days <n>] [--json]",
    "  ouro bundle inspect [--agent <name>] [--json]",
    "  ouro backup list [--agent <name>] [--json]",
    "  ouro backup verify <file or name> [--agent <name>] [--json]",
    "  ouro backup [--agent <name>] [--keep <n>] [--out <path>] [--json]",
    "  ouro restart [--agent <name>] [--sense <name>] [--json]",
    "  ouro mind [--agent <name>] [--wait <seconds>] [--json]",
    "  ouro undo-later keep [<number>] [--agent <name>] [--json]",
    "  ouro undo-later <command> --what <the change> [--minutes <n>] [--agent <name>] [--json]",
    "  ouro cancel --session <id> [--agent <name>] [--json]",
    "  ouro approvals [--agent <name>] [--json]",
    "  ouro approvals decide --checkpoint <id> --digest <digest> --why <reason> [--deny] [--session <id>] [--lane <outward|inner>] [--trust <stranger|acquaintance|friend|family>] [--agent <name>] [--dry-run] [--json]",
    "  ouro models [--agent <name>] [--use <model> | --test [--second]] [--lane outward|inner|both] [--provider <provider>] [--json]",
    "  ouro senses [--agent <name>] [--pause | --resume | --bring [--stopped-there]] [--json]",
    "  ouro run-turn --message <text> [--from <name>] [--why <reason>] [--session <id>] [--inbound-key <key>] [--lane outward|inner] [--trust stranger|acquaintance|friend|family] [--local] [--agent <name>] [--json]",
    "  ouro time-turns [--count <n>] [--json]",
    "  ouro friction add --component <what> --severity <level> [--evidence <text>] [--suggested-fix <text>] [--fingerprint <id>] [--agent <name>] <what got in the way>",
    "  ouro db compact [--agent <name>] [--retain-days <n>] [--max-rows <n>] [--dry-run] [--apply-history <token>] [--json]",
    "  ouro migrate-arc [--agent <name>] [--export [--prune-stale]] [--json]",
    "  ouro connect-messages [--for <login> | --from <login>] [--json]",
    ...mailboxUsageLines().map((line) => `  ${line}`),
    "  ouro mailbox handle set <person> <handle> [--agent <name>]",
    "  ouro mcp list",
    "  ouro mcp call <server> <tool> [--args '{...}']",
    "  ouro mcp updates <server> --mode <auto|pinned> [--agent <name>] [--json]",
    "  ouro mcp doctor [--agent <name>] [--json]",
    "  ouro mcp canary [--agent <name>] [--json]",
    "  ouro mcp-serve [--agent <name>] [--friend <id>]",
    "  ouro acp-serve [--agent <name>] [--friend-id <id>] [--workbench-mcp [path]] [--observe-only]",
    "  ouro acp-serve [--agent <name>] [--trust <stranger|acquaintance|friend|own|family>] [--lane <outward|inner>]",
    "  ouro update [--check]",
    "  ouro update <installed-version>",
    "  ouro rollback [<version> | v2] [--force]",
    "  ouro version",
    "  ouro clone <remote> [--agent <name>] [--stopped-there]",
    "  ouro sync [--agent <name>]",
    "  ouro doctor [--agent <name>] [--category <name>] [--strict] [--json]",
    "  ouro doctor [--agent <name>] [--probe] [--moved] [--sense <name>] [--json]",
    "  ouro doctor [--all] [--tell <agent>] [--json]",
    "  ouro doctor --agent <name> --in-hand <area> --owner <ref> --until <time> [--on <machine>]",
    "  ouro logs prune [--agent <name>]",
    "  ouro hatch [--agent <name>] [--human <name>] [--provider <provider>] [--answers <json-file>] [--secret-file <path>] [--no-chat]",
    "  ouro self-update [--unattended]",
    "  ouro self-update enable [--full] [--min-mem-available-mb <mb>] [--reserve-mb <mb>] [--keep-versions <n>]",
    "  ouro self-update disable|status",
    "  ouro service install --init sysv|systemd [--path <file>] [--print] [--min-mem-available-mb <mb>] [--max-old-space-size <mb>] [--oom-score-adj <-1000..1000>] [--alert-file <file>] [--worker-idle-minutes <min>]",
    "  ouro service uninstall",
    "  ouro git install [--force]",
    "  ouro git status",
    "  ouro setup --tool claude-code|codex [--agent <name>]",
    "  ouro hook <event> --agent <name>",
    "  ouro plugin install <source> [--agent <name>] [--version <version>]",
    "  ouro plugin list [--agent <name>]",
    "  ouro plugin remove <plugin-id> [--agent <name>]",
    "  ouro migrate-to-desk --agent <name> [--root <path>] [--force] [--dry-run]",
    ...deskUsage().split("\n").filter((line) => line.startsWith("  ouro ")),
  ].join("\n")
}

// ── Per-group parsers ──

/** Check the original neighbors of --from before the gate moves or removes a reason flag. */
export function messageSenderError(args: readonly string[]): string | undefined {
  const index = args.indexOf("--from")
  if (index === -1) return
  const name = args[index + 1]
  if (!name?.trim() || name.startsWith("--") || args.lastIndexOf("--from") !== index) {
    return "Usage: ouro msg takes one --from <name>. Give the sender's name or omit --from."
  }
}

function parseMessageCommand(args: string[]): OuroCliCommand {
  const senderError = messageSenderError(args)
  if (senderError) throw new Error(senderError)
  let to: string | undefined
  let claimedName: string | undefined
  let why: string | undefined
  let sessionId: string | undefined
  let taskRef: string | undefined
  const messageParts: string[] = []

  for (let i = 0; i < args.length; i += 1) {
    const token = args[i]
    if (token === "--to") {
      to = args[i + 1]
      i += 1
      continue
    }
    if (token === "--from") {
      claimedName = args[++i]
      continue
    }
    if (token === "--why" || token.startsWith("--why=")) {
      const value = token === "--why" ? args[++i] : token.slice("--why=".length)
      if (!value?.trim()) throw new Error("Usage: ouro msg needs --why <reason>. Say who asked and what they said.")
      why = why ? `${why}\n${value}` : value
      continue
    }
    if (token === "--session") {
      sessionId = args[i + 1]
      i += 1
      continue
    }
    if (token === "--task") {
      taskRef = args[i + 1]
      i += 1
      continue
    }
    messageParts.push(token)
  }

  const content = messageParts.join(" ")
  if (!to || !content.trim()) throw new Error(`Usage\n${usage()}`)

  return {
    kind: "message.send",
    from: "ouro-cli",
    ...(claimedName || why ? { caller: { claimedName, why } } : {}),
    to,
    content,
    sessionId,
    taskRef,
  }
}

/** The usage of one group's commands, for when its subcommand or a required flag is missing. */
function groupUsage(group: string): string {
  return ["Usage", ...usage().split("\n").filter((line) => line.startsWith(`  ouro ${group} `))].join("\n")
}

function parseEventCommand(args: string[]): OuroCliCommand {
  const sub = args[0]
  if (sub === "repair") {
    if (args.length !== 3 || args[1] !== "--manifest" || !args[2]) throw new Error(groupUsage("event"))
    return { kind: "external.event.repair", manifestPath: args[2] }
  }
  if (sub !== "submit") throw new Error(groupUsage("event"))

  let agent: string | undefined
  let source: string | undefined
  let eventType: string | undefined
  let eventId: string | undefined
  let summary: string | undefined
  const evidence: string[] = []
  let payloadPath: string | undefined
  let priority: string | undefined
  let sessionId: string | undefined
  let taskRef: string | undefined
  let wake = true

  for (let i = 1; i < args.length; i += 1) {
    const token = args[i]
    const value = args[i + 1]
    if (token === "--agent" && value) { agent = value; i += 1; continue }
    if (token === "--source" && value) { source = value; i += 1; continue }
    if (token === "--type" && value) { eventType = value; i += 1; continue }
    if (token === "--id" && value) { eventId = value; i += 1; continue }
    if (token === "--summary" && value) { summary = value; i += 1; continue }
    if (token === "--evidence" && value) { evidence.push(value); i += 1; continue }
    if (token === "--payload" && value) { payloadPath = value; i += 1; continue }
    if (token === "--priority" && value) { priority = value; i += 1; continue }
    if (token === "--session" && value) { sessionId = value; i += 1; continue }
    if (token === "--task" && value) { taskRef = value; i += 1; continue }
    if (token === "--no-wake") { wake = false; continue }
    throw new Error(groupUsage("event"))
  }

  if (!source || !eventType || !eventId) throw new Error(groupUsage("event"))
  if (priority && !["high", "normal", "low"].includes(priority)) throw new Error("--priority must be high, normal, or low")

  return {
    kind: "external.event.submit",
    ...(agent ? { agent } : {}),
    source,
    eventType,
    eventId,
    ...(summary ? { summary } : {}),
    ...(evidence.length > 0 ? { evidence } : {}),
    ...(payloadPath ? { payloadPath } : {}),
    ...(priority ? { priority } : {}),
    ...(sessionId ? { sessionId } : {}),
    ...(taskRef ? { taskRef } : {}),
    wake,
  }
}

function parsePokeCommand(args: string[]): OuroCliCommand {
  const agent = args[0]
  if (!agent) throw new Error(`Usage\n${usage()}`)

  let taskId: string | undefined
  let habitName: string | undefined
  let awaitName: string | undefined
  let trigger: HabitRunTrigger | undefined
  for (let i = 1; i < args.length; i += 1) {
    if (args[i] === "--task") {
      taskId = args[i + 1]
      i += 1
    }
    if (args[i] === "--habit") {
      habitName = args[i + 1]
      i += 1
    }
    if (args[i] === "--await") {
      awaitName = args[i + 1]
      i += 1
    }
    if (args[i] === "--trigger") {
      const rawTrigger = args[i + 1]
      if (!isHabitRunTrigger(rawTrigger)) throw new Error("invalid habit trigger")
      trigger = rawTrigger
      i += 1
    }
  }

  // Priority order: --await > --habit > --task
  if (awaitName) return { kind: "await.poke", agent, awaitName }
  if (habitName) return { kind: "habit.poke", agent, habitName, trigger: trigger ?? "poke" }
  if (trigger) throw new Error(`Usage\n${usage()}`)
  if (!taskId) throw new Error(`Usage\n${usage()}`)
  return { kind: "task.poke", agent, taskId }
}

/**
 * The words of the mailbox group (`ouro mailbox <word>`), each the generated action it runs. They are written out here because the AX census
 * reads a parser's words from its own syntax; doors.test.ts holds them equal to actions/generated/mailbox.
 */
export const MAILBOX_CLI_WORDS = {
  send: "mailbox_send",
  list: "mailbox_list",
  read: "mailbox_read",
  wait: "mailbox_wait",
  withdraw: "mailbox_withdraw",
  deliver: "mailbox_deliver",
} as const satisfies Record<string, MailboxActionId>
const MAILBOX_USAGE_WORDS = Object.keys(MAILBOX_CLI_WORDS).join("|")

/**
 * `ouro mailbox <word>`: each word is a command ouro-actions generated for the mailbox group
 * (actions/generated/mailbox/commands.json), and runs that command's action (src/heart/letters/doors.ts). A
 * person-only word, such as `answer`, is refused with its generated refusal.
 */
function parseMailboxCommand(args: string[]): OuroCliCommand {
  const { agent, rest } = extractAgentFlag(args)
  const sub = rest[0]
  // `handle set` is declared by hand outside the generated group (cli-commands/mailbox-handle.ts).
  if (sub === "handle") {
    const flag = rest.find((word) => word.startsWith("--"))
    if (flag) throw Object.assign(new Error(`ouro mailbox handle set takes no ${flag}; it takes only --agent.`), { code: "unknown-flag" })
    if (rest[1] !== "set" || rest.length !== 4) throw new Error("Usage: ouro mailbox handle set <person> <handle> [--agent <agent>]")
    return { kind: "mailbox.handle.set", person: rest[2]!, handle: rest[3]!, ...(agent ? { agent } : {}) }
  }
  const personOnly = sub === undefined ? undefined : readMailboxDoors().refusals[`mailbox_${sub}`]
  if (personOnly) throw Object.assign(new Error(personOnly.summary), { code: "person-only" })
  if (sub === undefined || !Object.hasOwn(MAILBOX_CLI_WORDS, sub)) {
    throw new Error(`Usage: ouro mailbox ${MAILBOX_USAGE_WORDS}|handle set [--json]`)
  }
  const parsed = parseMailboxCli(sub, rest.slice(1))
  return {
    kind: "mailbox.action", action: parsed.action, input: parsed.input,
    ...(agent ? { agent } : {}), ...(parsed.json ? { json: true as const } : {}), ...(parsed.dryRun ? { dryRun: true as const } : {}),
  }
}

/** A command ouro-v2 does: the agent is read here, and every other word goes to ouro-v2 as typed. */
type V2Command = Extract<OuroCliCommand, { kind: "v2.run" | "v2.read" | "v2.keep" }>

/** Flags with which a command of `ouro`'s own asks for something ouro-v2 alone does, so the whole line goes there. */
const V2_ONLY_FLAGS: Readonly<Record<"auth" | "doctor", RegExp>> = {
  auth: /^--(?:second|check|delete|from-vault|replace|credential-stdin)$/,
  doctor: /^--(?:probe|moved|sense(?:=.*)?)$/,
}

/** What to call the command in an error, such as `doctor --probe`; null when `ouro` does the line itself. */
function v2Only(name: "auth" | "doctor", args: string[]): string | null {
  const flag = args.find((word) => V2_ONLY_FLAGS[name].test(word))
  return flag ? `${name} ${flag.split("=")[0]}` : null
}

/** A command ouro-v2 does that changes nothing. */
function parseV2Read(name: string, args: string[]): V2Command {
  return { ...parseV2Command(name, args), kind: "v2.read" }
}

function parseV2Command(name: string, args: string[]): V2Command {
  const rest: string[] = []
  let agent: string | undefined
  for (let index = 0; index < args.length; index++) {
    const word = args[index]!
    if (word !== "--agent" && !word.startsWith("--agent=")) {
      rest.push(word)
      continue
    }
    agent = word === "--agent" ? args[++index] : word.slice("--agent=".length)
    if (!agent || agent.startsWith("-")) throw new Error(`--agent needs a name. Run: ouro ${name} --agent <name>`)
  }
  return { kind: "v2.run", name, args: rest, ...(agent ? { agent } : {}) }
}

function parseHabitCommand(args: string[]): OuroCliCommand {
  const { agent, rest } = extractAgentFlag(args)

  const sub = rest[0]
  if (sub === "probe") {
    if (args.includes("--allow-send")) {
      throw new Error("habit probe cannot allow send")
    }
    if (
      args.filter((value) => value === "--agent").length !== 1
      || !agent
      || !/^[A-Za-z0-9][A-Za-z0-9._-]*$/.test(agent)
    ) throw new Error("habit probe requires --agent <name>")
    let habitName: string | undefined
    let json = false
    let sawNoSend = false
    const options = rest.slice(1)
    for (let index = 0; index < options.length; index += 1) {
      const option = options[index]
      if (option === "--json") {
        if (json) throw new Error("habit probe received duplicate --json")
        json = true
        continue
      }
      if (option === "--no-send") {
        if (sawNoSend) throw new Error("habit probe received duplicate --no-send")
        sawNoSend = true
        continue
      }
      if (option === "--habit" && options[index + 1]) {
        if (habitName !== undefined) throw new Error("habit probe received duplicate --habit")
        habitName = options[index + 1]
        index += 1
        continue
      }
      throw new Error("Usage: ouro habit probe --agent <name> --habit <name> --no-send [--json]")
    }
    if (!habitName) throw new Error("habit probe requires --habit <name>")
    if (!/^[A-Za-z0-9][A-Za-z0-9._-]*$/.test(habitName)) {
      throw new Error("habit probe requires a valid --habit name")
    }
    return { kind: "habit.probe", agent, habitName, noSend: true, json }
  }
  if (sub === "cancel") {
    if (
      args.filter((value) => value === "--agent").length !== 1
      || !agent
      || !/^[A-Za-z0-9][A-Za-z0-9._-]*$/.test(agent)
    ) {
      throw new Error(`Usage\n${usage()}`)
    }
    let habitName: string | undefined
    let evidenceLocator: string | undefined
    const options = rest.slice(1)
    for (let index = 0; index < options.length; index += 1) {
      const option = options[index]
      const value = options[index + 1]
      if ((option !== "--habit" && option !== "--evidence") || value === undefined) {
        throw new Error(`Usage\n${usage()}`)
      }
      if (option === "--habit") {
        if (habitName !== undefined) throw new Error(`Usage\n${usage()}`)
        habitName = value
      } else {
        if (evidenceLocator !== undefined) throw new Error(`Usage\n${usage()}`)
        evidenceLocator = value
      }
      index += 1
    }
    if (!habitName || !/^[A-Za-z0-9][A-Za-z0-9._-]*$/.test(habitName)) {
      throw new Error("habit cancellation requires a valid --habit name")
    }
    if (
      !evidenceLocator
      || evidenceLocator.startsWith("capture:")
      || !/^[A-Za-z0-9][A-Za-z0-9._-]*$/.test(evidenceLocator)
    ) throw new Error("habit cancellation requires an offline evidence bridge ID")
    return { kind: "habit.cancel", agent, habitName, evidenceLocator }
  }
  if (sub === "list") {
    return { kind: "habit.list", ...(agent ? { agent } : {}), ...(rest.includes("--json") ? { json: true } : {}) }
  }
  if (sub === "create") {
    const nameArgs = rest.slice(1)
    let name: string | undefined
    let cadence: string | undefined
    let json = false
    const positional: string[] = []
    for (let i = 0; i < nameArgs.length; i++) {
      if (nameArgs[i] === "--cadence" && nameArgs[i + 1]) {
        cadence = nameArgs[++i]
        continue
      }
      /* v8 ignore start -- defensive: --agent already extracted by extractAgentFlag; guard prevents regression if parsing flow changes @preserve */
      if (nameArgs[i] === "--agent" && nameArgs[i + 1]) {
        i++ // skip --agent value (already extracted)
        continue
      }
      /* v8 ignore stop */
      if (nameArgs[i] === "--json") {
        json = true
        continue
      }
      positional.push(nameArgs[i])
    }
    name = positional[0]
    if (!name) throw new Error(`Usage\n${usage()}`)
    return { kind: "habit.create", name, ...(agent ? { agent } : {}), ...(cadence ? { cadence } : {}), ...(json ? { json } : {}) }
  }
  if (sub === "runs") {
    let limit = 20
    const options = rest.slice(1)
    for (let i = 0; i < options.length; i += 1) {
      if (options[i] !== "--limit" || !options[i + 1]) throw new Error(`Usage\n${usage()}`)
      const parsedLimit = Number.parseInt(options[i + 1]!, 10)
      if (!Number.isInteger(parsedLimit) || String(parsedLimit) !== options[i + 1] || parsedLimit < 1 || parsedLimit > 100) {
        throw new Error("--limit must be an integer between 1 and 100")
      }
      limit = parsedLimit
      i += 1
    }
    return { kind: "habit.runs", ...(agent ? { agent } : {}), limit }
  }
  if (sub === "inspect") {
    const positional = rest.slice(1)
    if (positional.length !== 1 || !positional[0]) throw new Error(`Usage\n${usage()}`)
    return { kind: "habit.inspect", ...(agent ? { agent } : {}), runId: positional[0] }
  }
  if (sub === "summary") {
    let runId: string | undefined
    let habitName: string | undefined
    let operationId: string | undefined
    let which: HabitSummaryWhich | undefined
    let json = false
    const options = rest.slice(1)
    for (let i = 0; i < options.length; i += 1) {
      const option = options[i]
      if (option === "--json") {
        json = true
        continue
      }
      if ((option === "--run-id" || option === "--habit" || option === "--operation-id" || option === "--which") && options[i + 1]) {
        const value = options[++i]!
        if (option === "--run-id") runId = value
        if (option === "--habit") habitName = value
        if (option === "--operation-id") operationId = value
        if (option === "--which") {
          if (!["latest", "previous", "latest-success", "latest-failure"].includes(value)) {
            throw new Error("--which must be latest, previous, latest-success, or latest-failure")
          }
          which = value as HabitSummaryWhich
        }
        continue
      }
      throw new Error(`Usage\n${usage()}`)
    }
    if (runId !== undefined && (habitName !== undefined || operationId !== undefined || which !== undefined)) {
      throw new Error("--run-id cannot be combined with --habit, --operation-id, or --which")
    }
    if (runId === undefined && habitName === undefined && operationId === undefined) {
      throw new Error("provide --run-id, --habit, or --operation-id")
    }
    return {
      kind: "habit.summary",
      ...(agent ? { agent } : {}),
      ...(runId ? { runId } : {}),
      ...(habitName ? { habitName } : {}),
      ...(operationId ? { operationId } : {}),
      ...(which ? { which } : {}),
      json,
    }
  }

  throw new Error(`Usage\n${usage()}`)
}

function parseLinkCommand(args: string[], kind: "friend.link" | "friend.unlink" = "friend.link"): OuroCliCommand {
  const agent = args[0]
  if (!agent) throw new Error(`Usage\n${usage()}`)

  let friendId: string | undefined
  let providerRaw: string | undefined
  let externalId: string | undefined
  for (let i = 1; i < args.length; i += 1) {
    const token = args[i]
    if (token === "--friend") {
      friendId = args[i + 1]
      i += 1
      continue
    }
    if (token === "--provider") {
      providerRaw = args[i + 1]
      i += 1
      continue
    }
    if (token === "--external-id") {
      externalId = args[i + 1]
      i += 1
      continue
    }
  }

  if (!friendId || !providerRaw || !externalId) {
    throw new Error(`Usage\n${usage()}`)
  }
  if (!isIdentityProvider(providerRaw)) {
    throw new Error(`Unknown identity provider '${providerRaw}'. Use aad|local|teams-conversation|imessage-handle|email-address|telegram-user|a2a-agent.`)
  }

  return {
    kind,
    agent,
    friendId,
    provider: providerRaw,
    externalId,
  } as OuroCliCommand
}

function parseHatchCommand(args: string[]): OuroCliCommand {
  let agentName: string | undefined
  let humanName: string | undefined
  let providerRaw: string | undefined
  let migrationPath: string | undefined
  let answersFile: string | undefined
  let secretFile: string | undefined
  let noChat = false
  const credentials: HatchCredentialsInput = {}

  for (let i = 0; i < args.length; i += 1) {
    const token = args[i]
    if (token === "--agent") {
      agentName = args[i + 1]
      i += 1
      continue
    }
    if (token === "--human") {
      humanName = args[i + 1]
      i += 1
      continue
    }
    if (token === "--provider") {
      providerRaw = args[i + 1]
      i += 1
      continue
    }
    if (token === "--setup-token") {
      credentials.setupToken = args[i + 1]
      i += 1
      continue
    }
    if (token === "--oauth-token") {
      credentials.oauthAccessToken = args[i + 1]
      i += 1
      continue
    }
    if (token === "--api-key") {
      credentials.apiKey = args[i + 1]
      i += 1
      continue
    }
    if (token === "--endpoint") {
      credentials.endpoint = args[i + 1]
      i += 1
      continue
    }
    if (token === "--deployment") {
      credentials.deployment = args[i + 1]
      i += 1
      continue
    }
    if (token === "--github-token") {
      credentials.githubToken = args[i + 1]
      i += 1
      continue
    }
    if (token === "--base-url") {
      credentials.baseUrl = args[i + 1]
      i += 1
      continue
    }
    if (token === "--migration-path") {
      migrationPath = args[i + 1]
      i += 1
      continue
    }
    // Unattended hatch: answers (including provider credentials) and the vault unlock secret come from files, never argv.
    if (token === "--answers" || token === "--secret-file") {
      const value = args[i + 1]
      if (!value || value.startsWith("--")) throw new Error(`${token} requires a path (use /dev/stdin or /dev/fd/<n> to pipe it).`)
      if (token === "--answers") answersFile = value
      else secretFile = value
      i += 1
      continue
    }
    if (token === "--no-chat") {
      noChat = true
      continue
    }
  }

  if (providerRaw && !isAgentProvider(providerRaw)) {
    throw new Error("Unknown provider. Use azure|anthropic|minimax|openai-codex|github-copilot.")
  }
  const provider = providerRaw && isAgentProvider(providerRaw) ? providerRaw : undefined

  return {
    kind: "hatch.start",
    agentName,
    humanName,
    provider,
    credentials: Object.keys(credentials).length > 0 ? credentials : undefined,
    migrationPath,
    ...(answersFile ? { answersFile } : {}),
    ...(secretFile ? { secretFile } : {}),
    ...(noChat ? { noChat: true } : {}),
  }
}

function parseAuthCommand(args: string[]): OuroCliCommand {
  const forV2 = v2Only("auth", args)
  if (forV2) return parseV2Command(forV2, ["auth", ...args])
  const first = args[0]
  // Support both positional (`auth verify`) and flag (`auth --verify`) forms
  if (first === "verify" || first === "--verify") {
    const { agent, rest } = extractAgentFlag(args.slice(1))
    let provider: AgentProvider | undefined
    /* v8 ignore start -- provider flag parsing: branches tested via CLI parsing tests @preserve */
    for (let i = 0; i < rest.length; i += 1) {
      if (rest[i] === "--provider") {
        provider = authProvider(rest[i + 1])
        i += 1
        continue
      }
      throw unknownAuthArgument("ouro auth verify", rest[i])
    }
    /* v8 ignore stop */
    return {
      kind: "auth.verify",
      ...(agent ? { agent } : {}),
      ...(provider ? { provider } : {}),
    }
  }
  const { agent, rest } = extractAgentFlag(args)
  let provider: AgentProvider | undefined
  let apiKeyFile: string | undefined
  let baseUrl: string | undefined
  for (let i = 0; i < rest.length; i += 1) {
    if (rest[i] === "--provider") {
      provider = authProvider(rest[i + 1])
      i += 1
      continue
    }
    // The API key itself is read from a file (or /dev/stdin), never from argv, so it stays out of
    // shell history and process listings.
    if (rest[i] === "--api-key-file" || rest[i] === "--base-url") {
      const value = rest[i + 1]
      if (!value || value.startsWith("--")) throw new Error(`${rest[i]} requires a value.`)
      if (rest[i] === "--api-key-file") apiKeyFile = value
      else baseUrl = value
      i += 1
      continue
    }
    throw unknownAuthArgument("ouro auth", rest[i])
  }
  if (baseUrl && provider !== "anthropic") throw new Error("--base-url is only for --provider anthropic (API-key mode).")
  if (apiKeyFile && !provider) throw new Error("--api-key-file needs --provider, which says whose key it is.")
  if (baseUrl && !apiKeyFile) throw new Error("--base-url requires --api-key-file.")
  if (baseUrl && !/^https?:\/\//.test(baseUrl)) throw new Error("--base-url must be an http(s) URL.")
  return {
    kind: "auth.run",
    ...(agent ? { agent } : {}),
    ...(provider ? { provider } : {}),
    ...(apiKeyFile ? { apiKeyFile } : {}),
    ...(baseUrl ? { baseUrl } : {}),
  }
}

function isVaultUnlockStoreKind(value: unknown): value is VaultUnlockStoreKind {
  return value === "auto" || value === "macos-keychain" || value === "windows-dpapi" || value === "linux-secret-service" || value === "plaintext-file" || value === "sealed-file"
}

function parseVaultA2AKeyCommand(args: string[]): OuroCliCommand {
  const { agent, rest } = extractAgentFlag(args)
  const value = rest[1]?.trim()
  if ((rest[0] !== "--did" && rest[0] !== "--save-from") || !value || rest.length > 2) throw new Error("Usage: ouro vault a2a-key [--agent <name>] (--did <did> | --save-from <file>)")
  return { kind: "vault.a2a-key", ...(agent ? { agent } : {}), ...(rest[0] === "--did" ? { did: value } : { saveFrom: value }) }
}

function parseVaultCommand(args: string[]): OuroCliCommand {
  const sub = args[0]
  if (sub === "config") return parseVaultConfigCommand(args.slice(1))
  if (sub === "copies-key") return parseVaultCopiesKeyCommand(args.slice(1))
  if (sub === "escrow") return parseVaultEscrowCommand(args.slice(1))
  if (sub === "share") return parseVaultShareCommand(args.slice(1))
  if (sub === "shared-login") return parseVaultSharedLoginCommand(args.slice(1))
  if (sub === "provider-credential") return parseVaultProviderCredentialCommand(args.slice(1))
  if (sub === "a2a-key") return parseVaultA2AKeyCommand(args.slice(1))
  if (sub === "item") return parseVaultItemCommand(args.slice(1))
  if (sub === "ops") return parseVaultOpsCommand(args.slice(1))
  const { agent, rest } = extractAgentFlag(args.slice(1))
  let email: string | undefined
  let serverUrl: string | undefined
  let store: VaultUnlockStoreKind | undefined
  let generateUnlockSecret = false
  let secretFile: string | undefined
  let fromEscrow: string | undefined
  const sources: string[] = []

  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i]
    if (token === "--email") {
      email = rest[i + 1]
      i += 1
      continue
    }
    if (token === "--server") {
      serverUrl = rest[i + 1]
      i += 1
      continue
    }
    if (token === "--store") {
      const value = rest[i + 1]
      if (!isVaultUnlockStoreKind(value)) {
        throw new Error("vault --store must be auto|macos-keychain|windows-dpapi|linux-secret-service|plaintext-file|sealed-file")
      }
      store = value
      i += 1
      continue
    }
    if (token === "--from") {
      if (sub !== "recover") {
        throw new Error("--from is only valid with `ouro vault recover`; use `ouro vault replace` when there is no JSON export to import.")
      }
      const value = rest[i + 1]
      if (!value) throw new Error("Usage: ouro vault recover [--agent <name>] --from <json> [--from <json> ...]")
      sources.push(value)
      i += 1
      continue
    }
    if (token === "--from-escrow" && sub === "unlock") {
      const value = rest[i + 1]
      if (!value || value.startsWith("--") || fromEscrow !== undefined) throw new Error("Usage: ouro vault unlock [--agent <name>] --from-escrow <buddy>")
      fromEscrow = value
      i += 1
      continue
    }
    if (token === "--generate-unlock-secret") {
      generateUnlockSecret = true
      continue
    }
    // The unlock secret is read from a file (or /dev/stdin, /dev/fd/N), never from argv.
    if (token === "--secret-file" && sub !== "status") {
      const value = rest[i + 1]
      if (!value || value.startsWith("--") || secretFile !== undefined) throw new Error("--secret-file requires one path (use /dev/stdin to pipe the secret).")
      secretFile = value
      i += 1
      continue
    }
    throw new Error("Usage: ouro vault create|replace|recover|unlock|status [--agent <name>]")
  }

  if (sub !== "create" && sub !== "replace" && sub !== "recover" && sub !== "unlock" && sub !== "status") {
    throw new Error("Usage: ouro vault create|replace|recover|unlock|status [--agent <name>]")
  }
  if (sub === "create") {
    return {
      kind: "vault.create",
      ...(agent ? { agent } : {}),
      ...(email ? { email } : {}),
      ...(serverUrl ? { serverUrl } : {}),
      ...(store ? { store } : {}),
      ...(generateUnlockSecret ? { generateUnlockSecret: true } : {}),
      ...(secretFile ? { secretFile } : {}),
    }
  }
  if (sub === "replace") {
    return {
      kind: "vault.replace",
      ...(agent ? { agent } : {}),
      ...(email ? { email } : {}),
      ...(serverUrl ? { serverUrl } : {}),
      ...(store ? { store } : {}),
      ...(generateUnlockSecret ? { generateUnlockSecret: true } : {}),
      ...(secretFile ? { secretFile } : {}),
    }
  }
  if (sub === "recover") {
    if (sources.length === 0) {
      throw new Error("Usage: ouro vault recover [--agent <name>] --from <json> [--from <json> ...]")
    }
    return {
      kind: "vault.recover",
      ...(agent ? { agent } : {}),
      sources,
      ...(email ? { email } : {}),
      ...(serverUrl ? { serverUrl } : {}),
      ...(store ? { store } : {}),
      ...(generateUnlockSecret ? { generateUnlockSecret: true } : {}),
      ...(secretFile ? { secretFile } : {}),
    }
  }
  if (sub === "unlock") {
    if (fromEscrow && secretFile) throw new Error("ouro vault unlock takes --from-escrow or --secret-file, not both: the secret comes from one place.")
    return { kind: "vault.unlock", ...(agent ? { agent } : {}), ...(store ? { store } : {}), ...(secretFile ? { secretFile } : {}), ...(fromEscrow ? { fromEscrow } : {}) }
  }
  return { kind: "vault.status", ...(agent ? { agent } : {}), ...(store ? { store } : {}) }
}

function parseVaultCopiesKeyCommand(args: string[]): OuroCliCommand {
  const { agent, rest } = extractAgentFlag(args)
  const fresh = rest[0] === "--new"
  if (rest.length > (fresh ? 1 : 0)) throw new Error("Usage: ouro vault copies-key [--agent <name>] [--new]")
  return { kind: "vault.copies-key", ...(agent ? { agent } : {}), ...(fresh ? { fresh } : {}) }
}

function parseVaultEscrowCommand(args: string[]): OuroCliCommand {
  const { agent, rest } = extractAgentFlag(args)
  const json = rest[0] === "--json"
  if (rest.length > (json ? 1 : 0)) throw new Error("Usage: ouro vault escrow [--agent <name>] [--json]")
  return { kind: "vault.escrow", ...(agent ? { agent } : {}), ...(json ? { json } : {}) }
}

function parseVaultShareCommand(args: string[]): OuroCliCommand {
  const { agent, rest } = extractAgentFlag(args)
  const given: Record<string, string> = {}
  for (let i = 0; i < rest.length; i += 2) given[rest[i]!] = rest[i + 1]?.trim() ?? ""
  const { "--item": item, "--website": website, "--name": name, ...unknown } = given
  if (!item || website === "" || name === "" || Object.keys(unknown).length > 0) throw new Error("Usage: ouro vault share [--agent <name>] --item <path> [--website <url>] [--name <name>]")
  return { kind: "vault.share", ...(agent ? { agent } : {}), item, ...(website ? { website } : {}), ...(name ? { name } : {}) }
}

function parseVaultProviderCredentialCommand(args: string[]): OuroCliCommand {
  const { agent, rest } = extractAgentFlag(args)
  const saveFrom = rest[0] === "--save-from" ? rest[1]?.trim() : undefined
  if (rest.length > 0 && (!saveFrom || rest.length > 2)) throw new Error("Usage: ouro vault provider-credential [--agent <name>] [--save-from <file>]")
  return { kind: "vault.provider-credential", ...(agent ? { agent } : {}), ...(saveFrom ? { saveFrom } : {}) }
}

function parseVaultSharedLoginCommand(args: string[]): OuroCliCommand {
  const { agent, rest } = extractAgentFlag(args)
  const item = rest[0] === "--item" ? rest[1]?.trim() : undefined
  if (rest.length > 0 && (!item || rest.length > 2)) throw new Error("Usage: ouro vault shared-login [--agent <name>] [--item <name or host>]")
  return { kind: "vault.shared-login", ...(agent ? { agent } : {}), ...(item ? { item } : {}) }
}

function parseVaultItemCommand(args: string[]): OuroCliCommand {
  const action = args[0]
  if (action === "get") {
    const usage = "Usage: ouro vault item get --agent <name> --item <path> [--secret-field <name>] | your-command"
    const flags = new Map<string, string>()
    for (let i = 1; i < args.length; i += 2) {
      const flag = args[i]!
      const value = args[i + 1]?.trim()
      if (!["--agent", "--item", "--secret-field"].includes(flag) || flags.has(flag) || !value || value.startsWith("--")) throw new Error(usage)
      flags.set(flag, value)
    }
    const agent = flags.get("--agent")
    if (!agent || !/^[A-Za-z0-9][A-Za-z0-9 ._-]*$/.test(agent) || !flags.has("--item")) throw new Error(usage)
    const item = normalizeVaultItemName(flags.get("--item"))
    const field = flags.get("--secret-field")
    return { kind: "vault.item.get", agent, item, ...(field ? { secretField: normalizeVaultItemFieldName(field) } : {}) }
  }
  if (action !== "set" && action !== "status" && action !== "list") {
    throw new Error("Usage: ouro vault item set|status|list|get [--agent <name>] --item <path>")
  }

  const secretStdin = args.includes("--secret-stdin")
  if (secretStdin) {
    if (action !== "set" || args.indexOf("--secret-stdin") !== args.lastIndexOf("--secret-stdin")) {
      throw new Error("Use --secret-stdin once on ouro vault item set.")
    }
    // The other flags all take values. Don't let a missing one swallow the opt-in or become the destination.
    if (args.some((arg, i) => arg.startsWith("--") && arg !== "--secret-stdin" && args[i + 1]?.startsWith("--"))) {
      throw new Error("With --secret-stdin, supply a value for each other flag. Run ouro vault item set --help.")
    }
  }
  const { agent, rest } = extractAgentFlag(args.slice(1))
  let item: string | undefined
  let prefix: string | undefined
  let template: VaultItemTemplate | undefined
  let note: string | undefined
  const secretFields: string[] = []
  const publicFields: string[] = []

  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i]
    if (token === "--secret-stdin") continue
    if (token === "--item") {
      if (secretStdin && item) throw new Error("--secret-stdin requires exactly one --item <path>.")
      item = normalizeVaultItemName(rest[i + 1])
      i += 1
      continue
    }
    if (token === "--prefix") {
      const value = rest[i + 1]?.trim() ?? ""
      if (!value || /[\r\n\t]/.test(value) || value.startsWith("/")) {
        throw new Error("Vault item prefix must be non-empty, relative, and free of control characters.")
      }
      prefix = value
      i += 1
      continue
    }
    if (token === "--template") {
      const value = rest[i + 1]
      if (!isVaultItemTemplate(value)) {
        throw new Error("vault item --template must be porkbun-api")
      }
      template = value
      i += 1
      continue
    }
    if (token === "--secret-field") {
      secretFields.push(normalizeVaultItemFieldName(rest[i + 1]))
      i += 1
      continue
    }
    if (token === "--public-field") {
      const value = rest[i + 1]?.trim() ?? ""
      const separator = value.indexOf("=")
      if (separator <= 0 || separator === value.length - 1) {
        throw new Error("vault item --public-field must be key=value")
      }
      normalizeVaultItemFieldName(value.slice(0, separator))
      publicFields.push(value)
      i += 1
      continue
    }
    if (token === "--note") {
      note = rest[i + 1] ?? ""
      i += 1
      continue
    }
    throw new Error(`Usage: ouro vault item ${action} [--agent <name>] --item <path>`)
  }

  if (action === "list") {
    return { kind: "vault.item.list", ...(agent ? { agent } : {}), ...(prefix ? { prefix } : {}) }
  }
  if (!item) throw new Error(`Usage: ouro vault item ${action} [--agent <name>] --item <path>`)
  if (action === "status") {
    return { kind: "vault.item.status", ...(agent ? { agent } : {}), item }
  }
  if (secretStdin && (template || prefix || secretFields.length !== 1 || publicFields.some((field) => field.split("=", 1)[0].trim() === secretFields[0]))) {
    throw new Error("--secret-stdin requires one --secret-field <name>, separate from any public fields. Omit --template and --prefix.")
  }
  if (!template && secretFields.length === 0) {
    throw new Error("ouro vault item set requires --secret-field or --template")
  }
  return {
    kind: "vault.item.set",
    ...(agent ? { agent } : {}),
    item,
    ...(template ? { template } : {}),
    ...(secretStdin ? { secretStdin } : {}),
    ...(secretFields.length > 0 ? { secretFields } : {}),
    ...(publicFields.length > 0 ? { publicFields } : {}),
    ...(note !== undefined ? { note } : {}),
  }
}

function parseVaultOpsCommand(args: string[]): OuroCliCommand {
  const provider = args[0]
  const action = args[1]
  if (provider !== "porkbun") {
    throw new Error("Usage: ouro vault ops porkbun set|status [--agent <name>] [--account <account>]")
  }
  if (action !== "set" && action !== "status") {
    throw new Error("Usage: ouro vault ops porkbun set|status [--agent <name>] [--account <account>]")
  }

  const { agent, rest } = extractAgentFlag(args.slice(2))
  let account: string | undefined
  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i]
    if (token === "--account") {
      account = normalizePorkbunOpsAccount(rest[i + 1])
      i += 1
      continue
    }
    throw new Error(`Usage: ouro vault ops porkbun ${action} [--agent <name>] [--account <account>]`)
  }

  if (action === "set") {
    if (!account) throw new Error("Usage: ouro vault ops porkbun set [--agent <name>] --account <account>")
    return {
      kind: "vault.item.set",
      ...(agent ? { agent } : {}),
      item: porkbunOpsCredentialItemName(account),
      template: "porkbun-api",
      compatibilityAlias: PORKBUN_OPS_COMPATIBILITY_ALIAS,
    }
  }
  if (account) {
    return {
      kind: "vault.item.status",
      ...(agent ? { agent } : {}),
      item: porkbunOpsCredentialItemName(account),
      compatibilityAlias: PORKBUN_OPS_COMPATIBILITY_ALIAS,
    }
  }
  return {
    kind: "vault.item.list",
    ...(agent ? { agent } : {}),
    prefix: PORKBUN_OPS_CREDENTIAL_PREFIX,
    compatibilityAlias: PORKBUN_OPS_COMPATIBILITY_ALIAS,
  }
}

function isDnsWorkflowAction(value: unknown): value is DnsWorkflowAction {
  return value === "backup" || value === "plan" || value === "apply" || value === "verify" || value === "rollback" || value === "certificate"
}

function normalizeWorkflowPath(value: string | undefined, label: string): string {
  const trimmed = value?.trim() ?? ""
  if (!trimmed || /[\r\n\t]/.test(trimmed)) {
    throw new Error(`${label} must be a non-empty path without control characters.`)
  }
  return trimmed
}

function parseDnsCommand(args: string[]): OuroCliCommand {
  const action = args[0]
  if (!isDnsWorkflowAction(action)) {
    throw new Error("Usage: ouro dns backup|plan|apply|verify|rollback|certificate [--agent <name>] --binding <path>")
  }
  const { agent, rest } = extractAgentFlag(args.slice(1))
  let bindingPath: string | undefined
  let outputPath: string | undefined
  let backupPath: string | undefined
  let yes = false
  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i]
    if (token === "--binding") {
      bindingPath = normalizeWorkflowPath(rest[i + 1], "dns --binding")
      i += 1
      continue
    }
    if (token === "--output") {
      outputPath = normalizeWorkflowPath(rest[i + 1], "dns --output")
      i += 1
      continue
    }
    if (token === "--backup") {
      backupPath = normalizeWorkflowPath(rest[i + 1], "dns --backup")
      i += 1
      continue
    }
    if (token === "--yes") {
      yes = true
      continue
    }
    if (token === "--credential-item") {
      throw new Error("credential item belongs in the DNS workflow binding")
    }
    throw new Error(`Usage: ouro dns ${action} [--agent <name>] --binding <path>`)
  }
  if (!bindingPath) {
    throw new Error(`Usage: ouro dns ${action} [--agent <name>] --binding <path>`)
  }
  if (action === "apply" && !yes) {
    throw new Error("dns apply requires --yes after a reviewed dry-run")
  }
  if (action === "rollback") {
    if (!backupPath) throw new Error("dns rollback requires --backup <path>")
    if (!yes) throw new Error("dns rollback requires --yes after choosing a backup")
  }
  return {
    kind: "dns.workflow",
    action,
    ...(agent ? { agent } : {}),
    bindingPath,
    ...(outputPath ? { outputPath } : {}),
    ...(backupPath ? { backupPath } : {}),
    ...(yes ? { yes: true } : {}),
  }
}

function parseVaultConfigCommand(args: string[]): OuroCliCommand {
  const sub = args[0]
  const { agent, rest } = extractAgentFlag(args.slice(1))
  let key: string | undefined
  let value: string | undefined
  let valueFile: string | undefined
  let scope: "agent" | "machine" | "all" | undefined

  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i]
    if (token === "--value-file") {
      valueFile = rest[i + 1] ?? ""
      i += 1
      continue
    }
    if (token === "--key") {
      key = rest[i + 1]
      i += 1
      continue
    }
    if (token === "--value") {
      value = rest[i + 1]
      i += 1
      continue
    }
    if (token === "--scope") {
      const raw = rest[i + 1]
      if (raw !== "agent" && raw !== "machine" && raw !== "all") {
        throw new Error("vault config --scope must be agent, machine, or all")
      }
      scope = raw
      i += 1
      continue
    }
    throw new Error("Usage: ouro vault config set [--agent <name>] --key <path> [--value <value>] OR ouro vault config status [--agent <name>]")
  }

  if (sub !== "set" && sub !== "status") {
    throw new Error("Usage: ouro vault config set [--agent <name>] --key <path> [--value <value>] OR ouro vault config status [--agent <name>]")
  }
  if (sub === "status") {
    if (key || value || valueFile) {
      throw new Error("Usage: ouro vault config status [--agent <name>]")
    }
    return { kind: "vault.config.status", ...(agent ? { agent } : {}), ...(scope ? { scope } : {}) }
  }
  if (scope === "all") throw new Error("vault config --scope all is only valid for status")
  if (!key) {
    throw new Error("Usage: ouro vault config set [--agent <name>] --key <path> [--value <value> | --value-file <path>]")
  }
  if (value !== undefined && valueFile !== undefined) throw new Error("vault config set takes --value or --value-file, not both")
  if (valueFile !== undefined && !valueFile) throw new Error("vault config set --value-file needs a path (use /dev/stdin to pipe the value)")
  return { kind: "vault.config.set", ...(agent ? { agent } : {}), key, ...(value !== undefined ? { value } : {}), ...(valueFile !== undefined ? { valueFile } : {}), ...(scope ? { scope } : {}) }
}

export function normalizeConnectTarget(value: string | undefined): ConnectTarget | undefined {
  if (!value) return undefined
  if (value === "providers" || value === "provider" || value === "auth") return "providers"
  if (value === "search" || value === "web-search") return "search"
  if (value === "perplexity" || value === "perplexity-search") return "perplexity"
  if (value === "embeddings" || value === "embedding" || value === "memory" || value === "note-search" || value === "notes") return "embeddings"
  if (value === "teams" || value === "msteams" || value === "microsoft-teams") return "teams"
  if (value === "bluebubbles" || value === "imessage" || value === "messages") return "bluebubbles"
  if (value === "mail" || value === "email" || value === "mailroom") return "mail"
  if (value === "voice" || value === "audio" || value === "speech") return "voice"
  if (value === "a2a" || value === "agent2agent" || value === "agent-to-agent") return "a2a"
  if (value === "telegram") return "telegram"
  if (value === "workbench" || value === "ouro-workbench" || value === "terminal-workbench") return "workbench"
  throw new Error("Usage: ouro connect [providers|search|perplexity|embeddings|teams|imessage|mail|voice|a2a|telegram|workbench] [--agent <name>]")
}

function extractRotateMissingMailKeysFlag(args: string[]): { rest: string[]; rotateMissingMailKeys: boolean } {
  const rest = args.filter((token) => token !== "--rotate-missing-mail-keys")
  return { rest, rotateMissingMailKeys: rest.length !== args.length }
}

// Where a channel listens, its address on the web (for A2A the one its card advertises, D-038), where BlueBubbles or the mail service answers, which Teams bot, who gets its mail, and the phone line it answers.
function extractAddressFlags(args: string[]): { rest: string[]; host?: string; port?: number; publicUrl?: string; serverUrl?: string; appId?: string; tenant?: string; mayWrite?: string; accountSid?: string; number?: string; voice?: string; speechModel?: string; realtimeModel?: string } {
  const rest: string[] = []
  const flags: { host?: string; port?: number; publicUrl?: string; serverUrl?: string; appId?: string; tenant?: string; mayWrite?: string; accountSid?: string; number?: string; voice?: string; speechModel?: string; realtimeModel?: string } = {}
  for (let i = 0; i < args.length; i += 1) {
    const value = args[i + 1]
    if (args[i] === "--host" && value) { flags.host = value; i += 1; continue }
    if (args[i] === "--app-id" && value) { flags.appId = value; i += 1; continue }
    if (args[i] === "--may-write" && value) { flags.mayWrite = flags.mayWrite === undefined ? value : `${flags.mayWrite} ${value}`; i += 1; continue }
    if (args[i] === "--account-sid" && value) { flags.accountSid = value; i += 1; continue }
    if (args[i] === "--number" && value) { flags.number = value; i += 1; continue }
    if (args[i] === "--voice" && value) { flags.voice = value; i += 1; continue }
    if (args[i] === "--speech-model" && value) { flags.speechModel = value; i += 1; continue }
    if (args[i] === "--realtime-model" && value) { flags.realtimeModel = value; i += 1; continue }
    if (args[i] === "--tenant" && value) { flags.tenant = value; i += 1; continue }
    if (args[i] === "--server-url" && value) { flags.serverUrl = value; i += 1; continue }
    if (args[i] === "--public-url" && value) {
      const url = new URL(value)
      if (url.protocol !== "http:" && url.protocol !== "https:") throw new Error("A2A public URL must be http(s)")
      flags.publicUrl = value.replace(/\/+$/u, "")
      i += 1
      continue
    }
    if (args[i] === "--port" && value) {
      const port = Number(value)
      if (!Number.isInteger(port) || port < 1 || port > 65535) throw new Error("--port must be 1-65535")
      flags.port = port
      i += 1
      continue
    }
    rest.push(args[i]!)
  }
  return { rest, ...flags }
}

function extractApiKeyFileFlag(args: string[]): { rest: string[]; apiKeyFile?: string } {
  const at = args.indexOf("--api-key-file")
  if (at < 0) return { rest: args }
  const apiKeyFile = args[at + 1]
  if (!apiKeyFile || apiKeyFile.startsWith("--")) throw new Error("--api-key-file needs a path (use /dev/stdin to pipe the key)")
  return { rest: [...args.slice(0, at), ...args.slice(at + 2)], apiKeyFile }
}

function parseConnectCommand(args: string[]): OuroCliCommand {
  const usageText = "Usage: ouro connect [providers|search|perplexity|embeddings|teams|imessage|mail|voice|a2a|telegram|workbench] [--agent <name>] [--rotate-missing-mail-keys] [search|telegram|imessage|teams|mail|voice: --api-key-file <path>] [imessage: --server-url <url> --port <port>] [a2a: --host <address> --port <port> --public-url <url>] [teams: --app-id <id> --tenant <id> --port <port> --public-url <url>] [mail: --may-write <address, domain or nobody> --server-url <url> --port <port>] [voice: --account-sid <AC…> --public-url <url> --number <number> --voice <name> --speech-model <model> --realtime-model <model> --port <port>]"
  const { agent, rest: afterAgent } = extractAgentFlag(args)
  const address = extractAddressFlags(afterAgent)
  const keyFlag = extractApiKeyFileFlag(address.rest)
  const mailFlags = extractRotateMissingMailKeysFlag(keyFlag.rest)
  if (mailFlags.rest.length > 1) throw new Error(usageText)
  const target = normalizeConnectTarget(mailFlags.rest[0])
  if (mailFlags.rotateMissingMailKeys && target !== "mail") {
    throw new Error("--rotate-missing-mail-keys requires `ouro connect mail`.")
  }
  if (address.host !== undefined && target !== "a2a") throw new Error("--host requires `ouro connect a2a`.")
  if (address.publicUrl !== undefined && target !== "a2a" && target !== "teams" && target !== "voice") throw new Error("--public-url requires `ouro connect a2a`, `ouro connect teams` or `ouro connect voice`.")
  if (address.port !== undefined && target !== "a2a" && target !== "bluebubbles" && target !== "teams" && target !== "mail" && target !== "voice") throw new Error("--port requires `ouro connect a2a`, `ouro connect imessage`, `ouro connect teams`, `ouro connect mail` or `ouro connect voice`.")
  if ((address.accountSid !== undefined || address.number !== undefined || address.voice !== undefined || address.speechModel !== undefined || address.realtimeModel !== undefined) && target !== "voice") throw new Error("--account-sid, --number, --voice, --speech-model and --realtime-model require `ouro connect voice`.")
  if ((address.appId !== undefined || address.tenant !== undefined) && target !== "teams") throw new Error("--app-id and --tenant require `ouro connect teams`.")
  if (address.serverUrl !== undefined && target !== "bluebubbles" && target !== "mail") throw new Error("--server-url requires `ouro connect imessage` or `ouro connect mail`.")
  if (address.mayWrite !== undefined && target !== "mail") throw new Error("--may-write requires `ouro connect mail`.")
  if (keyFlag.apiKeyFile !== undefined && target !== "search" && target !== "telegram" && target !== "bluebubbles" && target !== "teams" && target !== "mail" && target !== "voice") throw new Error("--api-key-file requires `ouro connect search`, `ouro connect telegram`, `ouro connect imessage`, `ouro connect teams`, `ouro connect mail` or `ouro connect voice`.")
  return {
    kind: "connect",
    ...(keyFlag.apiKeyFile !== undefined ? { apiKeyFile: keyFlag.apiKeyFile } : {}),
    ...(agent ? { agent } : {}),
    ...(target ? { target } : {}),
    ...(address.host !== undefined ? { a2aHost: address.host } : {}),
    ...(address.port !== undefined ? { port: address.port } : {}),
    ...(address.publicUrl !== undefined ? { a2aPublicUrl: address.publicUrl } : {}),
    ...(address.serverUrl !== undefined ? { serverUrl: address.serverUrl } : {}),
    ...(address.appId !== undefined ? { appId: address.appId } : {}),
    ...(address.tenant !== undefined ? { tenant: address.tenant } : {}),
    ...(address.mayWrite !== undefined ? { mayWrite: address.mayWrite } : {}),
    ...(address.accountSid !== undefined ? { accountSid: address.accountSid } : {}),
    ...(address.number !== undefined ? { number: address.number } : {}),
    ...(address.voice !== undefined ? { voice: address.voice } : {}),
    ...(address.speechModel !== undefined ? { speechModel: address.speechModel } : {}),
    ...(address.realtimeModel !== undefined ? { realtimeModel: address.realtimeModel } : {}),
    ...(mailFlags.rotateMissingMailKeys ? { rotateMissingMailKeys: true } : {}),
  }
}

function parseMailCommand(args: string[]): OuroCliCommand {
  const [sub, ...subArgs] = args
  const usageText = "Usage: ouro mail backfill-indexes [--agent <name>] [--foreground]\n       ouro mail sync-cache [--agent <name>]\n       ouro mail sweep-orphans [--agent <name>] [--live]"
  if (sub === "sweep-orphans") {
    const { agent, rest } = extractAgentFlag(subArgs)
    if (rest.some((token) => token !== "--live")) throw new Error(usageText)
    return { kind: "mail.sweep-orphans", ...(agent ? { agent } : {}), ...(rest.length > 0 ? { live: true } : {}) }
  }
  if (sub === "sync-cache") {
    const agentFlagCount = subArgs.filter((token) => token === "--agent").length
    const { agent, rest } = extractAgentFlag(subArgs)
    if (
      agentFlagCount > 1 ||
      rest.length > 0 ||
      (agentFlagCount === 1 && (!agent || agent.trim().length === 0 || agent.trim().startsWith("--")))
    ) {
      throw new Error("Usage: ouro mail sync-cache [--agent <name>]")
    }
    return { kind: "mail.sync-cache", ...(agent ? { agent } : {}) }
  }
  if (sub === "backfill-indexes") {
    const { agent, rest } = extractAgentFlag(subArgs)
    let foreground = false
    let operationId: string | undefined
    for (let i = 0; i < rest.length; i += 1) {
      const token = rest[i]
      if (token === "--foreground") {
        foreground = true
        continue
      }
      if (token === "--operation-id" && rest[i + 1]) {
        operationId = rest[++i]
        continue
      }
      throw new Error(usageText)
    }
    return {
      kind: "mail.backfill-indexes",
      ...(agent ? { agent } : {}),
      ...(foreground ? { foreground: true } : {}),
      ...(operationId ? { operationId } : {}),
    }
  }
  throw new Error(usageText)
}

function parseAccountCommand(args: string[]): OuroCliCommand {
  const [sub, ...subArgs] = args
  const usageText = "Usage: ouro account ensure [--agent <name>] [--rotate-missing-mail-keys]"
  if (sub !== "ensure") {
    throw new Error(usageText)
  }
  const { agent, rest: afterAgent } = extractAgentFlag(subArgs)
  const mailFlags = extractRotateMissingMailKeysFlag(afterAgent)
  if (mailFlags.rest.length > 0) throw new Error(usageText)
  return {
    kind: "account.ensure",
    ...(agent ? { agent } : {}),
    ...(mailFlags.rotateMissingMailKeys ? { rotateMissingMailKeys: true } : {}),
  }
}

function parseProviderUseCommand(args: string[]): OuroCliCommand {
  const { agent, rest: afterAgent } = extractAgentFlag(args)
  const { facing, rest: afterFacing } = extractFacingFlag(afterAgent)
  const { lane, rest } = extractLaneFlag(afterFacing)
  let provider: AgentProvider | undefined
  let model: string | undefined
  let force = false

  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i]
    if (token === "--provider") {
      const value = rest[i + 1]
      if (!isAgentProvider(value)) throw new Error("Usage: ouro use [--agent <name>] --lane outward|inner --provider <provider> --model <model>")
      provider = value
      i += 1
      continue
    }
    if (token === "--model") {
      model = rest[i + 1]
      i += 1
      continue
    }
    if (token === "--force") {
      force = true
      continue
    }
    throw new Error("Usage: ouro use [--agent <name>] --lane outward|inner --provider <provider> --model <model> [--force]")
  }

  const resolvedLane = lane ?? (facing ? facingToProviderLane(facing) : undefined)
  if (!resolvedLane || !provider || !model) {
    throw new Error("Usage: ouro use [--agent <name>] --lane outward|inner --provider <provider> --model <model> [--force]")
  }
  return {
    kind: "provider.use",
    ...(agent ? { agent } : {}),
    lane: resolvedLane,
    provider,
    model,
    ...(force ? { force: true } : {}),
    ...(facing ? { legacyFacing: facing } : {}),
  }
}

function parseProviderCheckCommand(args: string[]): OuroCliCommand {
  const { agent, rest: afterAgent } = extractAgentFlag(args)
  const { facing, rest: afterFacing } = extractFacingFlag(afterAgent)
  const { lane, rest } = extractLaneFlag(afterFacing)
  const resolvedLane = lane ?? (facing ? facingToProviderLane(facing) : undefined)
  if (!resolvedLane || rest.length > 0) {
    throw new Error("Usage: ouro check [--agent <name>] --lane outward|inner")
  }
  return {
    kind: "provider.check",
    ...(agent ? { agent } : {}),
    lane: resolvedLane,
    ...(facing ? { legacyFacing: facing } : {}),
  }
}

function parseProviderCommand(args: string[]): OuroCliCommand {
  const sub = args[0]
  const { agent, rest } = extractAgentFlag(args.slice(1))
  if (sub === "refresh" && rest.length === 0) {
    return { kind: "provider.refresh", ...(agent ? { agent } : {}) }
  }
  throw new Error("Usage: ouro provider refresh [--agent <name>]")
}

function parseSessionCommand(args: string[]): OuroCliCommand {
  const { agent, rest: cleaned } = extractAgentFlag(args)
  const [sub] = cleaned
  if (!sub) throw new Error(`Usage\n${usage()}`)

  if (sub === "list") return { kind: "session.list", ...(agent ? { agent } : {}), ...(cleaned.includes("--json") ? { json: true } : {}) }

  throw new Error(`Usage\n${usage()}`)
}

function parseAttentionCommand(args: string[]): OuroCliCommand {
  const { agent, rest: cleaned } = extractAgentFlag(args)
  const sub = cleaned[0]
  if (sub === "show" && cleaned[1]) {
    return { kind: "attention.show", id: cleaned[1], ...(agent ? { agent } : {}) }
  }
  if (sub === "history") {
    return { kind: "attention.history", ...(agent ? { agent } : {}) }
  }
  return { kind: "attention.list", ...(agent ? { agent } : {}) }
}

function parseWorkFormat(args: string[], usageText: string): "text" | "json" {
  let format: "text" | "json" = "text"
  for (let i = 0; i < args.length; i += 1) {
    if (args[i] === "--json") {
      format = "json"
      continue
    }
    if (args[i] === "--format" && args[i + 1]) {
      const value = args[++i]
      if (value !== "text" && value !== "json") {
        throw new Error("--format must be text or json")
      }
      format = value
      continue
    }
    throw new Error(usageText)
  }
  return format
}

function parseWorkCommand(args: string[]): OuroCliCommand {
  const { agent, rest: cleaned } = extractAgentFlag(args)
  const sub = cleaned[0]
  if (sub === "sentinel") {
    const refresh = cleaned[1] === "refresh"
    const usageText = "Usage: ouro work sentinel [refresh] [--agent <name>] [--format text|json|--json]"
    const format = parseWorkFormat(cleaned.slice(refresh ? 2 : 1), usageText)
    return {
      kind: refresh ? "work.sentinel.refresh" : "work.sentinel",
      ...(agent ? { agent } : {}),
      ...(format !== "text" ? { format } : {}),
    }
  }

  if (sub !== "card") {
    throw new Error("Usage: ouro work card|sentinel [refresh] [--agent <name>] [--format text|json|--json]")
  }

  const format = parseWorkFormat(cleaned.slice(1), `Usage: ouro work ${sub} [--agent <name>] [--format text|json|--json]`)
  return { kind: "work.card", ...(agent ? { agent } : {}), ...(format !== "text" ? { format } : {}) }
}

function parseThoughtsCommand(args: string[]): OuroCliCommand {
  const { agent, rest: cleaned } = extractAgentFlag(args)
  let last: number | undefined
  let json = false
  let follow = false
  for (let i = 0; i < cleaned.length; i++) {
    if (cleaned[i] === "--last" && i + 1 < cleaned.length) {
      last = Number.parseInt(cleaned[i + 1], 10)
      i++
    }
    if (cleaned[i] === "--json") json = true
    if (cleaned[i] === "--follow" || cleaned[i] === "-f") follow = true
  }
  return { kind: "thoughts", ...(agent ? { agent } : {}), ...(last ? { last } : {}), ...(json ? { json } : {}), ...(follow ? { follow } : {}) }
}

function parseFriendCommand(args: string[]): OuroCliCommand {
  const { agent, rest: cleaned } = extractAgentFlag(args)
  const [sub, ...rest] = cleaned
  if (!sub) throw new Error(groupUsage("friend"))

  if (sub === "list") return { kind: "friend.list", ...(agent ? { agent } : {}) }

  if (sub === "show") {
    const friendId = rest[0]
    if (!friendId) throw new Error(groupUsage("friend"))
    return { kind: "friend.show", friendId, ...(agent ? { agent } : {}) }
  }

  if (sub === "create") {
    let name: string | undefined
    let trustLevel: string | undefined
    for (let i = 0; i < rest.length; i++) {
      if (rest[i] === "--name" && rest[i + 1]) {
        name = rest[i + 1]
        i += 1
      } else if (rest[i] === "--trust" && rest[i + 1]) {
        trustLevel = rest[i + 1]
        i += 1
      }
    }
    if (!name) throw new Error(groupUsage("friend"))
    return {
      kind: "friend.create",
      name,
      ...(trustLevel ? { trustLevel } : {}),
      ...(agent ? { agent } : {}),
    }
  }

  if (sub === "update") {
    const friendId = rest[0]
    const usage = "Usage: ouro friend update <id> [--trust <stranger|acquaintance|friend|family>] [--admission <unverified|active|revoked>] [--initiative <none|reactive_only|request_follow_up_only|proactive>] [--profile <capability-profile-id>]"
    if (!friendId) throw new Error(usage)
    // Every relationship field an owner provisions, not just trust (D-039).
    const choices: Record<string, { key: string; values?: readonly string[] }> = {
      "--trust": { key: "trustLevel", values: ["stranger", "acquaintance", "friend", "family"] },
      "--admission": { key: "admissionState", values: ["unverified", "active", "revoked"] },
      "--initiative": { key: "initiativePolicy", values: ["none", "reactive_only", "request_follow_up_only", "proactive"] },
      "--profile": { key: "capabilityProfileId" },
    }
    const fields: Record<string, string> = {}
    for (let i = 1; i < rest.length; i += 2) {
      const choice = choices[rest[i]!]
      const value = rest[i + 1]
      if (!choice || !value || (choice.values && !choice.values.includes(value))) throw new Error(usage)
      fields[choice.key] = value
    }
    if (Object.keys(fields).length === 0) throw new Error(usage)
    return {
      kind: "friend.update" as const,
      friendId,
      ...fields,
      ...(agent ? { agent } : {}),
    } as OuroCliCommand
  }

  if (sub === "link") {
    // Without an explicit identity, `link` issues a code the person sends from the new account.
    if (!rest.includes("--provider") && !rest.includes("--external-id") && (agent || rest[0]?.startsWith("--"))) {
      return parseFriendLinkCodeCommand(rest, agent)
    }
    return parseLinkCommand(agent ? [agent, ...rest] : rest, "friend.link")
  }
  if (sub === "unlink") return parseLinkCommand(agent ? [agent, ...rest] : rest, "friend.unlink")

  if (sub === "merge") {
    const usage = "Usage: ouro friend merge --into <friend-id> <friend-id>... [--agent <name>] [--apply]"
    let targetId: string | undefined
    let apply = false
    const sourceIds: string[] = []
    for (let i = 0; i < rest.length; i += 1) {
      const token = rest[i]!
      if (token === "--into") {
        targetId = rest[i + 1]
        i += 1
      } else if (token === "--apply") {
        apply = true
      } else if (token.startsWith("--")) {
        throw new Error(usage)
      } else {
        sourceIds.push(token)
      }
    }
    if (!targetId || sourceIds.length === 0) throw new Error(usage)
    return { kind: "friend.merge", targetId, sourceIds, apply, ...(agent ? { agent } : {}) }
  }

  if (sub === "dedupe") {
    const usage = "Usage: ouro friend dedupe [--agent <name>] [--apply]"
    if (rest.some((token) => token !== "--apply")) throw new Error(usage)
    return { kind: "friend.dedupe", apply: rest.includes("--apply"), ...(agent ? { agent } : {}) }
  }

  throw new Error(groupUsage("friend"))
}

const FRIEND_LINK_CODE_USAGE = "Usage: ouro friend link --agent <name> [--channel <teams|bluebubbles|telegram|mail|voice|mcp|cli>] [--friend <friend-id>] [--ttl-minutes <n>]"
const LINK_CODE_CHANNELS = ["cli", "teams", "bluebubbles", "mail", "voice", "a2a", "mcp", "telegram"] as const

function parseFriendLinkCodeCommand(rest: string[], agent: string | undefined): OuroCliCommand {
  let friendId: string | undefined
  let channel: (typeof LINK_CODE_CHANNELS)[number] | undefined
  let ttlMinutes: number | undefined
  for (let i = 0; i < rest.length; i += 2) {
    const token = rest[i]
    const value = rest[i + 1]
    if (!value) throw new Error(FRIEND_LINK_CODE_USAGE)
    if (token === "--friend") friendId = value
    else if (token === "--channel" && (LINK_CODE_CHANNELS as readonly string[]).includes(value)) channel = value as typeof channel
    else if (token === "--ttl-minutes" && /^[1-9][0-9]*$/.test(value)) ttlMinutes = Number(value)
    else throw new Error(FRIEND_LINK_CODE_USAGE)
  }
  return {
    kind: "friend.linkCode",
    ...(agent ? { agent } : {}),
    ...(friendId ? { friendId } : {}),
    ...(channel ? { channel } : {}),
    ...(ttlMinutes ? { ttlMinutes } : {}),
  }
}

function parseA2ACommand(args: string[]): OuroCliCommand {
  const { agent, rest: cleaned } = extractAgentFlag(args)
  const [sub, ...rest] = cleaned
  if (sub === "card") {
    let baseUrl: string | undefined
    let json = false
    for (let i = 0; i < rest.length; i += 1) {
      if (rest[i] === "--base-url" && rest[i + 1]) {
        baseUrl = rest[++i]
        continue
      }
      if (rest[i] === "--json") {
        json = true
        continue
      }
      throw new Error("Usage: ouro a2a card [--agent <name>] [--base-url <url>] [--json]")
    }
    return { kind: "a2a.card", ...(agent ? { agent } : {}), ...(baseUrl ? { baseUrl } : {}), ...(json ? { json: true } : {}) }
  }

  if (sub === "identity") {
    const usageText = "Usage: ouro a2a identity [--identity-file <path> | --agent <name> [--copy-for-v2 | --change-key]] [--json] | ouro a2a identity --agent <name> <--change-key | --keep-off-keychain> [--identity-id <id>] [--keychain-service <name>] | ouro a2a identity --agent <name> <--replace-lost-key | --move-key-file <path> | --copy-key-to <path>> [--identity-id <id>] [--keychain-service <name>] [--plaintext-key-dir <dir>]"
    let identityFile: string | undefined
    let copyForV2 = false
    let changeKey = false
    let json = false
    const keyActions: string[][] = []
    const keyArgs: string[] = []
    for (let i = 0; i < rest.length; i += 1) {
      const value = rest[i + 1]?.startsWith("--") ? undefined : rest[i + 1]
      if (rest[i] === "--keep-off-keychain" || rest[i] === "--replace-lost-key") { keyActions.push([rest[i]!]); continue }
      if (value && (rest[i] === "--move-key-file" || rest[i] === "--copy-key-to")) { keyActions.push([rest[i]!, value]); i += 1; continue }
      if (value && ["--identity-id", "--keychain-service", "--plaintext-key-dir"].includes(rest[i]!)) { keyArgs.push(rest[i]!, value); i += 1; continue }
      if (rest[i] === "--identity-file" && rest[i + 1]) { identityFile = rest[++i]; continue }
      if (rest[i] === "--copy-for-v2") { copyForV2 = true; continue }
      if (rest[i] === "--change-key") { changeKey = true; continue }
      if (rest[i] === "--json") { json = true; continue }
      throw new Error(usageText)
    }
    const actions = keyActions.length + Number(copyForV2) + Number(changeKey)
    if (agent ? identityFile || actions > 1 : actions > 0) throw new Error(usageText)
    if ((keyActions.length > 0 && json) || (keyArgs.length > 0 && (copyForV2 || actions === 0))) throw new Error(usageText)
    if (keyArgs.includes("--plaintext-key-dir") && (changeKey || keyActions[0]?.[0] === "--keep-off-keychain")) throw new Error(usageText)
    return { kind: "a2a.identity", ...(agent ? { agent } : {}), ...(copyForV2 ? { copyForV2: true } : {}), ...(changeKey ? { changeKey: true } : {}), ...(keyActions[0] ? { keyAction: keyActions[0] } : {}), ...(keyArgs.length > 0 ? { keyArgs } : {}), ...(identityFile ? { identityFile } : {}), ...(json ? { json: true } : {}) }
  }

  if (sub === "message") {
    const usageText = "Usage: ouro a2a message --to <card-url> --text <text> [--context <id>] [--delegated] [--identity-file <path>] [--json]"
    let to: string | undefined
    let text: string | undefined
    let conversationId: string | undefined
    let identityFile: string | undefined
    let json = false
    let delegated = false
    for (let i = 0; i < rest.length; i += 1) {
      if (rest[i] === "--to" && rest[i + 1]) { to = rest[++i]; continue }
      if (rest[i] === "--delegated") { delegated = true; continue }
      if (rest[i] === "--text" && rest[i + 1]) { text = rest[++i]; continue }
      if (rest[i] === "--context" && rest[i + 1]) { conversationId = rest[++i]; continue }
      if (rest[i] === "--identity-file" && rest[i + 1]) { identityFile = rest[++i]; continue }
      if (rest[i] === "--json") { json = true; continue }
      throw new Error(usageText)
    }
    if (!to || !text) throw new Error(usageText)
    return { kind: "a2a.message", to, text, ...(conversationId ? { conversationId } : {}), ...(delegated ? { delegated: true } : {}), ...(identityFile ? { identityFile } : {}), ...(json ? { json: true } : {}) }
  }

  if (sub === "outbox") {
    const usageText = "Usage: ouro a2a outbox <list|ack|resolve> --to <card-url> [--since <cursor>] [--ids <id,id,...>] [--report <id> --version <version> --note <text>] [--identity-file <path>] [--json]"
    const action = rest[0]
    if (action !== "list" && action !== "ack" && action !== "resolve") throw new Error(usageText)
    const values: Record<string, string> = {}
    let json = false
    for (let i = 1; i < rest.length; i += 1) {
      if (rest[i] === "--json") { json = true; continue }
      const flag = rest[i]!
      if (["--to", "--since", "--ids", "--report", "--version", "--note", "--identity-file"].includes(flag) && rest[i + 1]) { values[flag] = rest[++i]!; continue }
      throw new Error(usageText)
    }
    const allowed: Record<typeof action, string[]> = { list: ["--to", "--since", "--identity-file"], ack: ["--to", "--ids", "--identity-file"], resolve: ["--to", "--report", "--version", "--note", "--identity-file"] }
    const required: Record<typeof action, string[]> = { list: ["--to"], ack: ["--to", "--ids"], resolve: ["--to", "--report", "--version", "--note"] }
    if (Object.keys(values).some((flag) => !allowed[action].includes(flag)) || required[action].some((flag) => !values[flag])) throw new Error(usageText)
    const ids = values["--ids"]?.split(",").map((id) => id.trim()).filter(Boolean)
    if (action === "ack" && (!ids || ids.length === 0)) throw new Error(usageText)
    return {
      kind: "a2a.outbox", action, to: values["--to"]!,
      ...(values["--since"] ? { since: values["--since"] } : {}),
      ...(action === "ack" ? { ids: ids! } : {}),
      ...(values["--report"] ? { reportId: values["--report"] } : {}),
      ...(values["--version"] ? { version: values["--version"] } : {}),
      ...(values["--note"] ? { note: values["--note"] } : {}),
      ...(values["--identity-file"] ? { identityFile: values["--identity-file"] } : {}),
      ...(json ? { json: true } : {}),
    }
  }

  if (sub === "relay") {
    const key = "[--identity-id <id>] [--keychain-service <name>] [--plaintext-key-dir <dir>] [--agent <name>]"
    const usageText = `Usage: ouro a2a relay join <url> ${key} | ouro a2a relay leave ${key}`
    const words: string[] = []
    const keyArgs: string[] = []
    for (let i = 0; i < rest.length; i += 1) {
      const value = rest[i + 1]
      if (["--identity-id", "--keychain-service", "--plaintext-key-dir"].includes(rest[i]!) && value && !value.startsWith("--")) { keyArgs.push(rest[i]!, value); i += 1; continue }
      if (rest[i]!.startsWith("--")) throw new Error(usageText)
      words.push(rest[i]!)
    }
    const [action, join] = words
    if (!(action === "join" && words.length === 2) && !(action === "leave" && words.length === 1)) throw new Error(usageText)
    return { kind: "a2a.relay", keyArgs, ...(agent ? { agent } : {}), ...(join ? { join } : {}) }
  }

  if (sub === "escalation") {
    const usageText = "Usage: ouro a2a escalation grant --friend <id> --did <did:key> [--source <text>] [--agent <name>] | ouro a2a escalation revoke --friend <id> [--agent <name>] | ouro a2a escalation list [--agent <name>]"
    const action = rest[0]
    if (action !== "grant" && action !== "revoke" && action !== "list") throw new Error(usageText)
    let friendId: string | undefined
    let source: string | undefined
    let did: string | undefined
    for (let i = 1; i < rest.length; i += 1) {
      if (rest[i] === "--friend" && rest[i + 1]) { friendId = rest[++i]; continue }
      if (rest[i] === "--source" && rest[i + 1]) { source = rest[++i]; continue }
      if (rest[i] === "--did" && rest[i + 1]) { did = rest[++i]; continue }
      throw new Error(usageText)
    }
    if ((action === "list") === Boolean(friendId) || ((source || did) && action !== "grant") || (action === "grant" && !did)) throw new Error(usageText)
    return { kind: "a2a.escalation", action, ...(agent ? { agent } : {}), ...(friendId ? { friendId } : {}), ...(did ? { did } : {}), ...(source ? { source } : {}) }
  }

  if (sub === "delegated-commands") {
    const usageText = "Usage: ouro a2a delegated-commands grant --friend <id> --did <did:key> [--expires <ISO date>] [--source <text>] [--agent <name>] | ouro a2a delegated-commands revoke --friend <id> [--agent <name>] | ouro a2a delegated-commands list [--json] [--agent <name>]"
    const action = rest[0]
    if (action !== "grant" && action !== "revoke" && action !== "list") throw new Error(usageText)
    const values: Record<string, string> = {}
    let json = false
    for (let i = 1; i < rest.length; i += 1) {
      if (rest[i] === "--json") { json = true; continue }
      if (["--friend", "--did", "--expires", "--source"].includes(rest[i]) && rest[i + 1]) { values[rest[i]] = rest[++i]; continue }
      throw new Error(usageText)
    }
    const allowed: Record<typeof action, string[]> = { grant: ["--friend", "--did", "--expires", "--source"], revoke: ["--friend"], list: [] }
    const required: Record<typeof action, string[]> = { grant: ["--friend", "--did"], revoke: ["--friend"], list: [] }
    if (Object.keys(values).some((flag) => !allowed[action].includes(flag)) || required[action].some((flag) => !values[flag]) || (json && action !== "list")) throw new Error(usageText)
    return {
      kind: "a2a.delegatedCommands", action, ...(agent ? { agent } : {}),
      ...(values["--friend"] ? { friendId: values["--friend"] } : {}),
      ...(values["--did"] ? { did: values["--did"] } : {}),
      ...(values["--expires"] ? { expires: values["--expires"] } : {}),
      ...(values["--source"] ? { source: values["--source"] } : {}),
      ...(json ? { json: true } : {}),
    }
  }

  if (sub === "onboard") {
    let cardUrl: string | undefined
    let did: string | undefined
    let trustLevel: TrustLevel | undefined
    let name: string | undefined
    const VALID_TRUST_LEVELS = new Set(["stranger", "acquaintance", "friend", "family"])
    for (let i = 0; i < rest.length; i += 1) {
      if (rest[i] === "--card-url" && rest[i + 1]) {
        cardUrl = rest[++i]
        continue
      }
      if (rest[i] === "--did" && rest[i + 1]) {
        did = rest[++i]
        continue
      }
      if (rest[i] === "--trust" && rest[i + 1]) {
        const raw = rest[++i]
        if (!VALID_TRUST_LEVELS.has(raw)) throw new Error("Usage: ouro a2a onboard [--agent <name>] (--card-url <url>|--did <did:key> --name <name>) [--trust <stranger|acquaintance|friend|family>] [--name <name>]")
        trustLevel = raw as TrustLevel
        continue
      }
      if (rest[i] === "--name" && rest[i + 1]) {
        name = rest[++i]
        continue
      }
      throw new Error("Usage: ouro a2a onboard [--agent <name>] (--card-url <url>|--did <did:key> --name <name>) [--trust <level>] [--name <name>]")
    }
    // A client that serves no card (a coding harness) is onboarded by its did:key alone.
    if (!cardUrl === !did || (did && !name)) throw new Error("Usage: ouro a2a onboard [--agent <name>] (--card-url <url>|--did <did:key> --name <name>) [--trust <level>] [--name <name>]")
    return { kind: "a2a.onboard", ...(cardUrl ? { cardUrl } : { did: did! }), ...(agent ? { agent } : {}), ...(trustLevel ? { trustLevel } : {}), ...(name ? { name } : {}) }
  }

  if (sub === "serve") {
    let host: string | undefined
    let port: number | undefined
    let baseUrl: string | undefined
    let path: string | undefined
    for (let i = 0; i < rest.length; i += 1) {
      if (rest[i] === "--host" && rest[i + 1]) {
        host = rest[++i]
        continue
      }
      if (rest[i] === "--port" && rest[i + 1]) {
        const rawPort = Number.parseInt(rest[++i], 10)
        if (!Number.isInteger(rawPort) || rawPort < 1 || rawPort > 65535) throw new Error("A2A port must be 1-65535")
        port = rawPort
        continue
      }
      if (rest[i] === "--base-url" && rest[i + 1]) {
        baseUrl = rest[++i]
        continue
      }
      if (rest[i] === "--path" && rest[i + 1]) {
        path = rest[++i]
        continue
      }
      throw new Error("Usage: ouro a2a serve [--agent <name>] [--host <host>] [--port <port>] [--base-url <url>] [--path <path>]")
    }
    return { kind: "a2a.serve", ...(agent ? { agent } : {}), ...(host ? { host } : {}), ...(port ? { port } : {}), ...(baseUrl ? { baseUrl } : {}), ...(path ? { path } : {}) }
  }

  throw new Error("Usage: ouro a2a card|onboard|serve|message|identity|outbox|relay|escalation|delegated-commands ...")
}

const GATEWAY_SERVE_USAGE = "Usage: ouro gateway serve --keys-dir <dir> [--host <host>] [--port <port>] [--state <path>] [--upstream <url>] [--cooldown-minutes <n>]"

function parseGatewayCommand(args: string[]): OuroCliCommand {
  const [sub, ...rest] = args
  if (sub !== "serve") throw new Error(GATEWAY_SERVE_USAGE)
  let keysDir: string | undefined
  let host: string | undefined
  let port: number | undefined
  let statePath: string | undefined
  let upstream: string | undefined
  let cooldownMinutes: number | undefined
  for (let i = 0; i < rest.length; i += 1) {
    const flag = rest[i]
    const value = rest[i + 1]
    if (!value || value.startsWith("--")) throw new Error(GATEWAY_SERVE_USAGE)
    i += 1
    if (flag === "--keys-dir") keysDir = value
    else if (flag === "--host") host = value
    else if (flag === "--state") statePath = value
    else if (flag === "--upstream") {
      if (!/^https?:\/\//.test(value)) throw new Error("--upstream must be an http(s) URL")
      upstream = value
    } else if (flag === "--port") {
      const parsed = Number(value)
      if (!Number.isInteger(parsed) || parsed < 0 || parsed > 65535) throw new Error("Gateway port must be 0-65535")
      port = parsed
    } else if (flag === "--cooldown-minutes") {
      const parsed = Number(value)
      if (!Number.isFinite(parsed) || parsed <= 0) throw new Error("--cooldown-minutes must be a positive number")
      cooldownMinutes = parsed
    } else throw new Error(GATEWAY_SERVE_USAGE)
  }
  if (!keysDir) throw new Error(GATEWAY_SERVE_USAGE)
  return {
    kind: "gateway.serve",
    keysDir,
    ...(host ? { host } : {}),
    ...(port !== undefined ? { port } : {}),
    ...(statePath ? { statePath } : {}),
    ...(upstream ? { upstream } : {}),
    ...(cooldownMinutes !== undefined ? { cooldownMinutes } : {}),
  }
}

function parseMcpCommand(args: string[]): OuroCliCommand {
  const { agent, rest: cleaned } = extractAgentFlag(args)
  const [sub, ...rest] = cleaned
  if (!sub) throw new Error(`Usage\n${usage()}`)

  // Only ouro-v2 has a machine-readable answer; an agent on v1 gets the text.
  const json = rest.some((word, at) => word === "--json" && rest[at - 1] !== "--args") ? { json: true } : {}
  if (sub === "updates") return { ...parseV2Command("mcp updates", ["mcp", "updates", ...rest]), ...(agent ? { agent } : {}) }
  if (sub === "list") return { kind: "mcp.list", ...(agent ? { agent } : {}), ...json }

  if (sub === "call") {
    const server = rest[0]
    const tool = rest[1]
    if (!server || !tool) throw new Error(`Usage\n${usage()}`)

    const argsIdx = rest.indexOf("--args")
    const mcpArgs = argsIdx !== -1 && rest[argsIdx + 1] ? rest[argsIdx + 1] : undefined

    return { kind: "mcp.call", server, tool, ...(mcpArgs ? { args: mcpArgs } : {}), ...(agent ? { agent } : {}), ...json }
  }

  if (sub === "canary") {
    let socketOverride: string | undefined
    let json = false
    const requiredSenses: string[] = []
    for (let i = 0; i < rest.length; i++) {
      if (rest[i] === "--socket" && rest[i + 1]) {
        socketOverride = rest[++i]
        continue
      }
      if (rest[i] === "--require-sense" && rest[i + 1]) {
        requiredSenses.push(rest[++i])
        continue
      }
      if (rest[i] === "--json") {
        json = true
        continue
      }
    }
    if (rest.includes("--agent")) throw new Error("mcp canary requires a name after --agent")
    return {
      kind: "mcp.canary",
      ...(agent ? { agent } : {}),
      ...(socketOverride ? { socketOverride } : {}),
      ...(requiredSenses.length > 0 ? { requiredSenses } : {}),
      ...(json ? { json: true } : {}),
    }
  }

  if (sub === "doctor") {
    let socketOverride: string | undefined
    let json = false
    let hostStallObserved = false
    for (let i = 0; i < rest.length; i++) {
      if (rest[i] === "--socket") {
        if (!rest[i + 1]) throw new Error("mcp doctor requires a value after --socket")
        socketOverride = rest[++i]
        continue
      }
      if (rest[i] === "--json") {
        json = true
        continue
      }
      if (rest[i] === "--host-stall-observed") {
        hostStallObserved = true
        continue
      }
      throw new Error(`Unknown mcp doctor flag: ${rest[i]}`)
    }
    return {
      kind: "mcp.doctor",
      ...(agent ? { agent } : {}),
      ...(socketOverride ? { socketOverride } : {}),
      ...(json ? { json: true } : {}),
      ...(hostStallObserved ? { hostStallObserved: true } : {}),
    }
  }

  throw new Error(`Usage\n${usage()}`)
}

export function inferAgentNameFromRemote(remote: string): string {
  // Remove trailing slash
  let name = remote.replace(/\/+$/, "")
  // Handle SSH URLs (git@host:user/repo) — extract after last / or :
  const lastSlash = name.lastIndexOf("/")
  const lastColon = name.lastIndexOf(":")
  const lastSep = Math.max(lastSlash, lastColon)
  if (lastSep !== -1) {
    name = name.slice(lastSep + 1)
  }
  // Strip .git suffix
  name = name.replace(/\.git$/, "")
  // Strip .ouro suffix
  name = name.replace(/\.ouro$/, "")
  return name
}

function parseCloneCommand(args: string[]): OuroCliCommand {
  const { agent, rest } = extractAgentFlag(args)
  const stoppedThere = rest.includes("--stopped-there")
  const remote = rest.find((word) => word !== "--stopped-there")
  if (!remote) {
    throw new Error("clone requires a remote URL.\nUsage: ouro clone <remote> [--agent <name>] [--stopped-there]")
  }
  return { kind: "clone", remote, ...(agent ? { agent } : {}), ...(stoppedThere ? { stoppedThere: true as const } : {}) }
}

function parseSyncCommand(args: string[]): OuroCliCommand {
  const { agent, rest } = extractAgentFlag(args)
  if (rest.length > 0) throw new Error("Usage: ouro sync [--agent <name>]")
  return agent ? { kind: "sync", agent } : { kind: "sync" }
}

export function parseMcpServeCommand(args: string[]): OuroCliCommand & { socketOverride?: string } {
  let agent: string | undefined
  let friendId: string | undefined
  let socketOverride: string | undefined
  // Optional runtime Workbench MCP injection. The path is OPTIONAL: when a
  // concrete path follows the flag it is carried verbatim; when the flag stands
  // alone (or is immediately followed by another `--flag`) it is a boolean
  // opt-in and the daemon self-discovers the installed OuroWorkbenchMCP binary.
  let workbenchMcp: string | true | undefined
  for (let i = 0; i < args.length; i++) {
    if (args[i] === "--agent") {
      if (!args[i + 1] || args[i + 1]!.startsWith("--")) throw new Error("mcp-serve requires a name after --agent")
      agent = args[++i]
      continue
    }
    if (args[i] === "--friend" && args[i + 1]) { friendId = args[++i]; continue }
    if (args[i] === "--socket" && args[i + 1]) { socketOverride = args[++i]; continue }
    if (args[i] === "--workbench-mcp") {
      const next = args[i + 1]
      if (next && !next.startsWith("--")) { workbenchMcp = args[++i] }
      else { workbenchMcp = true }
      continue
    }

  }
  return {
    kind: "mcp-serve",
    ...(agent ? { agent } : {}),
    ...(friendId ? { friendId } : {}),
    ...(socketOverride ? { socketOverride } : {}),
    ...(workbenchMcp !== undefined ? { workbenchMcp } : {}),
  }
}

export function parseAcpServeCommand(args: string[]): OuroCliCommand {
  const usage = "Usage: ouro acp-serve [--agent <name>] [--friend-id <id>] [--socket <path>] [--workbench-mcp [path]] [--observe-only] [--trust <stranger|acquaintance|friend|own|family>] [--lane <outward|inner>]"
  const choices: Record<string, string[]> = { "--trust": ["stranger", "acquaintance", "friend", "own", "family"], "--lane": ["outward", "inner"] }
  const chosen: { trust?: string; lane?: string } = {}
  let agent: string | undefined
  let friendId: string | undefined
  let socketOverride: string | undefined
  let workbenchMcp: string | true | undefined
  let observeOnly = false
  for (let i = 0; i < args.length; i++) {
    const token = args[i]
    if (token === "--workbench-mcp") {
      const next = args[i + 1]
      if (next && !next.startsWith("--")) workbenchMcp = args[++i]
      else workbenchMcp = true
      continue
    }
    if (token === "--observe-only") {
      observeOnly = true
      continue
    }
    const next = args[i + 1]
    if (Object.hasOwn(choices, token)) {
      if (!choices[token].includes(next)) throw new Error(`${token} takes one of: ${choices[token].join(", ")}\n${usage}`)
      chosen[token === "--trust" ? "trust" : "lane"] = next
      i += 1
      continue
    }
    if (token === "--agent" || token === "--friend-id" || token === "--socket") {
      if (!next || next.startsWith("--")) throw new Error(`${token} requires a value\n${usage}`)
      if (token === "--agent") agent = next
      else if (token === "--friend-id") friendId = next
      else socketOverride = next
      i += 1
      continue
    }
    throw new Error(usage)
  }
  if (agent && !/^[A-Za-z0-9][A-Za-z0-9._-]*$/.test(agent)) throw new Error("acp-serve requires a safe agent name")
  return {
    kind: "acp-serve",
    ...(agent ? { agent } : {}),
    ...(friendId ? { friendId } : {}),
    ...(socketOverride ? { socketOverride } : {}),
    ...(workbenchMcp !== undefined ? { workbenchMcp } : {}),
    ...(observeOnly ? { observeOnly: true } : {}),
    ...chosen,
  }
}

function parseSetupCommand(args: string[]): OuroCliCommand {
  let tool: string | undefined
  let agent: string | undefined
  for (let i = 0; i < args.length; i++) {
    if (args[i] === "--tool" && args[i + 1]) { tool = args[++i]; continue }
    if (args[i] === "--agent" && args[i + 1]) { agent = args[++i]; continue }
  }
  if (args.includes("--agent") && !agent) throw new Error("setup requires --agent <name>")
  if (!tool) throw new Error("setup requires --tool (claude-code | codex)")
  if (tool !== "claude-code" && tool !== "codex") throw new Error(`Unknown tool: ${tool}. Supported: claude-code, codex`)
  return { kind: "setup", tool, ...(agent ? { agent } : {}) }
}

function parsePluginCommand(args: string[]): OuroCliCommand {
  const subcommand = args[0]
  if (!subcommand) {
    throw new Error(
      "plugin requires a subcommand: install <source> | list | remove <pluginId>",
    )
  }
  let agent: string | undefined
  let version: string | undefined
  const positional: string[] = []
  for (let i = 1; i < args.length; i++) {
    if (args[i] === "--agent" && args[i + 1]) { agent = args[++i]; continue }
    if (args[i] === "--version" && args[i + 1]) { version = args[++i]; continue }
    positional.push(args[i])
  }
  if (subcommand === "install") {
    const source = positional[0]
    if (!source) {
      throw new Error(
        "plugin install requires a source (e.g. github:ourostack/desk:plugins/desk)",
      )
    }
    return {
      kind: "plugin.install",
      source,
      ...(agent ? { agent } : {}),
      ...(version ? { version } : {}),
    }
  }
  if (subcommand === "list") {
    return { kind: "plugin.list", ...(agent ? { agent } : {}) }
  }
  if (subcommand === "remove") {
    const pluginId = positional[0]
    if (!pluginId) {
      throw new Error("plugin remove requires a plugin id")
    }
    return {
      kind: "plugin.remove",
      pluginId,
      ...(agent ? { agent } : {}),
    }
  }
  throw new Error(
    `Unknown plugin subcommand: ${subcommand}. Supported: install | list | remove`,
  )
}

function parseMigrateToDeskCommand(args: string[]): OuroCliCommand {
  let agent: string | undefined
  let root: string | undefined
  let force = false
  let dryRun = false

  for (let i = 0; i < args.length; i += 1) {
    const token = args[i]
    if (token === "--agent" && args[i + 1]) {
      agent = args[++i]
      continue
    }
    if (token === "--root" && args[i + 1]) {
      root = args[++i]
      continue
    }
    if (token === "--force") {
      force = true
      continue
    }
    if (token === "--dry-run") {
      dryRun = true
      continue
    }
    throw new Error(
      "Usage: ouro migrate-to-desk --agent <name> [--root <path>] [--force] [--dry-run]",
    )
  }

  if (!agent) {
    throw new Error(
      "Usage: ouro migrate-to-desk --agent <name> [--root <path>] [--force] [--dry-run]",
    )
  }
  return {
    kind: "migrate-to-desk",
    agent,
    ...(root ? { root } : {}),
    ...(force ? { force: true } : {}),
    ...(dryRun ? { dryRun: true } : {}),
  }
}

function parseBlueBubblesCommand(args: string[]): OuroCliCommand {
  const subcommand = args[0]
  if (subcommand === "host") {
    const action = args[1]
    const usageText = "Usage: ouro bluebubbles host <install|status|repair|remove|collect> [--username <name> --uid <uid> --home <path>] [--request-id <id>] [--json]"
    if (action === "collect") {
      let requestId: string | undefined
      let json = false
      for (let index = 2; index < args.length; index += 1) {
        if (args[index] === "--request-id" && args[index + 1]) {
          requestId = args[++index]
        } else if (args[index] === "--json") {
          json = true
        } else {
          throw new Error(usageText)
        }
      }
      if (!requestId) throw new Error(`${usageText}\ncollect requires --request-id <id>`)
      return { kind: "bluebubbles.host.collect", requestId, ...(json ? { json: true } : {}) }
    }
    if (action !== "install" && action !== "status" && action !== "repair" && action !== "remove") {
      throw new Error(usageText)
    }
    let username: string | undefined
    let uid: number | undefined
    let homeDir: string | undefined
    let json = false
    for (let index = 2; index < args.length; index += 1) {
      const token = args[index]
      if (token === "--username" && args[index + 1]) username = args[++index]
      else if (token === "--uid" && args[index + 1]) {
        const value = Number(args[++index])
        if (!Number.isInteger(value)) throw new Error(`${usageText}\n--uid must be an integer`)
        uid = value
      } else if (token === "--home" && args[index + 1]) homeDir = args[++index]
      else if (token === "--json") json = true
      else throw new Error(usageText)
    }
    const targetFields = [username, uid, homeDir].filter((value) => value !== undefined).length
    if (targetFields !== 0 && targetFields !== 3) {
      throw new Error(`${usageText}\ncross-user setup requires --username, --uid, and --home together`)
    }
    return {
      kind: "bluebubbles.host",
      action,
      ...(targetFields === 3 ? { target: { username: username!, uid: uid!, homeDir: homeDir! } } : {}),
      ...(json ? { json: true } : {}),
    }
  }
  if (subcommand !== "replay" && subcommand !== "context-smoke") {
    throw new Error(`Usage\n${usage()}`)
  }

  let agent: string | undefined
  let messageGuid: string | undefined
  let eventType: "new-message" | "updated-message" = "new-message"
  let persist = false
  let json = false

  for (let i = 1; i < args.length; i += 1) {
    if (args[i] === "--agent" && args[i + 1]) {
      agent = args[++i]
      continue
    }
    if (args[i] === "--message-guid" && args[i + 1]) {
      messageGuid = args[++i]
      continue
    }
    if (args[i] === "--event-type" && args[i + 1]) {
      const candidate = args[++i]
      if (candidate !== "new-message" && candidate !== "updated-message") {
        throw new Error("bluebubbles replay --event-type must be new-message or updated-message")
      }
      eventType = candidate
      continue
    }
    if (args[i] === "--persist") {
      persist = true
      continue
    }
    if (args[i] === "--json") {
      json = true
      continue
    }
  }

  if (!messageGuid) throw new Error(`bluebubbles ${subcommand} requires --message-guid <guid>`)
  if (subcommand === "context-smoke") {
    return {
      kind: "bluebubbles.context-smoke",
      ...(agent ? { agent } : {}),
      messageGuid,
      ...(persist ? { persist: true } : {}),
      ...(json ? { json: true } : {}),
    }
  }
  return {
    kind: "bluebubbles.replay",
    ...(agent ? { agent } : {}),
    messageGuid,
    eventType,
    ...(json ? { json: true } : {}),
  }
}

const RSVP_USAGE = "Usage: ouro rsvp <doctor|incident|cutover|legacy-render|replay|config|habit|import-legacy|refresh|compare|smoke> ..."

function isRsvpMode(value: unknown): value is RsvpCliMode {
  return value === "shadow" || value === "live"
}

function isRsvpCutoverAction(value: unknown): value is RsvpCutoverAction {
  return value === "check" || value === "quarantine-launchd" || value === "retire-legacy-send-config"
}

function isRsvpSmokeMode(value: unknown): value is RsvpSmokeMode {
  return value === "preflight" || value === "live"
}

function isRsvpSmokeSurface(value: unknown): value is RsvpSmokeSurface {
  return value === "bluebubbles"
}

function rsvpPath(value: string, label: string): string {
  const trimmed = value.trim()
  if (!trimmed || /[\r\n\t]/.test(trimmed)) throw new Error(`rsvp ${label} requires a non-empty path`)
  return trimmed
}

function rsvpText(value: string, label: string): string {
  const trimmed = value.trim()
  if (!trimmed || /[\r\n\t]/.test(trimmed)) throw new Error(`rsvp ${label} requires non-empty text`)
  return trimmed
}

function rsvpHabitName(value: string, label: string): string {
  const trimmed = rsvpText(value, label)
  if (!/^[A-Za-z0-9][A-Za-z0-9_-]*$/.test(trimmed) || !trimmed.startsWith("rsvp-")) {
    throw new Error(`rsvp ${label} must start with rsvp- and contain only letters, numbers, underscores, or hyphens`)
  }
  return trimmed
}

function validRsvpCronCadence(value: string): boolean {
  const fields = value.trim().split(/\s+/)
  return fields.length === 5 && fields.every((field) => field.length > 0)
}

function parseRsvpCommand(args: string[]): OuroCliCommand {
  const subcommand = args[0]
  if (!subcommand) throw new Error(RSVP_USAGE)

  if (subcommand === "config") {
    const nested = args[1]
    if (nested !== "import-legacy") throw new Error("Usage: ouro rsvp config import-legacy [--agent <name>] --legacy-root <path> --mode shadow|live [--yes] [--output <path>] [--json]")
    return parseRsvpImportLegacyCommand(args.slice(2), "rsvp.config.import-legacy")
  }

  if (subcommand === "habit") {
    const nested = args[1]
    if (nested !== "stage") throw new Error("Usage: ouro rsvp habit stage [--agent <name>] [--name <rsvp-name>] [--title <title>] [--report-title <title>] --mode shadow|live --cadence '<cron>' [--output <path>] [--json]")
    return parseRsvpHabitStageCommand(args.slice(2))
  }

  if (subcommand === "doctor") return parseRsvpDoctorCommand(args.slice(1))
  if (subcommand === "incident") return parseRsvpIncidentCommand(args.slice(1))
  if (subcommand === "cutover") return parseRsvpCutoverCommand(args.slice(1))
  if (subcommand === "legacy-render") return parseRsvpLegacyRenderCommand(args.slice(1))
  if (subcommand === "replay") return parseRsvpReplayCommand(args.slice(1))
  if (subcommand === "import-legacy") return parseRsvpImportLegacyCommand(args.slice(1), "rsvp.import-legacy")
  if (subcommand === "refresh") return parseRsvpRefreshCommand(args.slice(1))
  if (subcommand === "compare") return parseRsvpCompareCommand(args.slice(1))
  if (subcommand === "smoke") return parseRsvpSmokeCommand(args.slice(1))

  throw new Error(RSVP_USAGE)
}

function parseRsvpDoctorCommand(args: string[]): OuroCliCommand {
  const { agent, rest } = extractAgentFlag(args)
  let json = false
  let strict = false
  let outputPath: string | undefined
  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i]
    if (token === "--json") { json = true; continue }
    if (token === "--strict") { strict = true; continue }
    if (token === "--output" && rest[i + 1]) { outputPath = rsvpPath(rest[++i], "--output"); continue }
    throw new Error("Usage: ouro rsvp doctor [--agent <name>] [--strict] [--output <path>] [--json]")
  }
  return {
    kind: "rsvp.doctor",
    ...(agent ? { agent } : {}),
    ...(json ? { json: true } : {}),
    ...(strict ? { strict: true } : {}),
    ...(outputPath ? { outputPath } : {}),
  }
}

function parseRsvpIncidentCommand(args: string[]): OuroCliCommand {
  const { agent, rest } = extractAgentFlag(args)
  let json = false
  let outputPath: string | undefined
  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i]
    if (token === "--json") { json = true; continue }
    if (token === "--output" && rest[i + 1]) { outputPath = rsvpPath(rest[++i], "--output"); continue }
    throw new Error("Usage: ouro rsvp incident [--agent <name>] [--output <path>] [--json]")
  }
  return {
    kind: "rsvp.incident",
    ...(agent ? { agent } : {}),
    ...(json ? { json: true } : {}),
    ...(outputPath ? { outputPath } : {}),
  }
}

function parseRsvpCutoverCommand(args: string[]): OuroCliCommand {
  const { agent, rest } = extractAgentFlag(args)
  let legacyRoot: string | undefined
  let action: RsvpCutoverAction | undefined
  let yes = false
  let json = false
  let outputPath: string | undefined
  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i]
    if (token === "--legacy-root" && rest[i + 1]) { legacyRoot = rsvpPath(rest[++i], "--legacy-root"); continue }
    if (token === "--action" && rest[i + 1]) {
      const value = rest[++i]
      if (!isRsvpCutoverAction(value)) throw new Error("rsvp cutover --action must be check, quarantine-launchd, or retire-legacy-send-config")
      action = value
      continue
    }
    if (token === "--yes") { yes = true; continue }
    if (token === "--json") { json = true; continue }
    if (token === "--output" && rest[i + 1]) { outputPath = rsvpPath(rest[++i], "--output"); continue }
    throw new Error("Usage: ouro rsvp cutover [--agent <name>] --legacy-root <path> --action check|quarantine-launchd|retire-legacy-send-config [--yes] [--output <path>] [--json]")
  }
  if (!legacyRoot) throw new Error("rsvp cutover requires --legacy-root <path>")
  if (!action) throw new Error("rsvp cutover requires --action check|quarantine-launchd|retire-legacy-send-config")
  return {
    kind: "rsvp.cutover",
    ...(agent ? { agent } : {}),
    legacyRoot,
    action,
    ...(yes ? { yes: true } : {}),
    ...(json ? { json: true } : {}),
    ...(outputPath ? { outputPath } : {}),
  }
}

function parseRsvpLegacyRenderCommand(args: string[]): OuroCliCommand {
  const { agent, rest } = extractAgentFlag(args)
  let legacyRoot: string | undefined
  let json = false
  let outputPath: string | undefined
  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i]
    if (token === "--legacy-root" && rest[i + 1]) { legacyRoot = rsvpPath(rest[++i], "--legacy-root"); continue }
    if (token === "--json") { json = true; continue }
    if (token === "--output" && rest[i + 1]) { outputPath = rsvpPath(rest[++i], "--output"); continue }
    throw new Error("Usage: ouro rsvp legacy-render --legacy-root <path> [--agent <name>] [--output <path>] [--json]")
  }
  if (!legacyRoot) throw new Error("rsvp legacy-render requires --legacy-root <path>")
  return {
    kind: "rsvp.legacy-render",
    ...(agent ? { agent } : {}),
    legacyRoot,
    ...(json ? { json: true } : {}),
    ...(outputPath ? { outputPath } : {}),
  }
}

function parseRsvpReplayCommand(args: string[]): OuroCliCommand {
  const { agent, rest } = extractAgentFlag(args)
  let fixturePath: string | undefined
  let json = false
  let outputPath: string | undefined
  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i]
    if (token === "--fixture" && rest[i + 1]) { fixturePath = rsvpPath(rest[++i], "--fixture"); continue }
    if (token === "--json") { json = true; continue }
    if (token === "--output" && rest[i + 1]) { outputPath = rsvpPath(rest[++i], "--output"); continue }
    throw new Error("Usage: ouro rsvp replay [--agent <name>] --fixture <path> [--output <path>] [--json]")
  }
  if (!fixturePath) throw new Error("rsvp replay requires --fixture <path>")
  return {
    kind: "rsvp.replay",
    ...(agent ? { agent } : {}),
    fixturePath,
    ...(json ? { json: true } : {}),
    ...(outputPath ? { outputPath } : {}),
  }
}

function parseRsvpImportLegacyCommand(args: string[], kind: "rsvp.config.import-legacy" | "rsvp.import-legacy"): OuroCliCommand {
  const { agent, rest } = extractAgentFlag(args)
  let legacyRoot: string | undefined
  let mode: RsvpCliMode | undefined
  let yes = false
  let json = false
  let outputPath: string | undefined
  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i]
    if (token === "--legacy-root" && rest[i + 1]) { legacyRoot = rsvpPath(rest[++i], "--legacy-root"); continue }
    if (token === "--mode" && rest[i + 1]) {
      const value = rest[++i]
      if (!isRsvpMode(value)) throw new Error("rsvp import-legacy --mode must be shadow or live")
      mode = value
      continue
    }
    if (token === "--yes") { yes = true; continue }
    if (token === "--json") { json = true; continue }
    if (token === "--output" && rest[i + 1]) { outputPath = rsvpPath(rest[++i], "--output"); continue }
    throw new Error("Usage: ouro rsvp config import-legacy [--agent <name>] --legacy-root <path> --mode shadow|live [--yes] [--output <path>] [--json]")
  }
  if (!legacyRoot) throw new Error("rsvp import-legacy requires --legacy-root <path>")
  if (!mode) throw new Error("rsvp import-legacy requires --mode shadow|live")
  return {
    kind,
    ...(agent ? { agent } : {}),
    legacyRoot,
    mode,
    ...(yes ? { yes: true } : {}),
    ...(json ? { json: true } : {}),
    ...(outputPath ? { outputPath } : {}),
  }
}

function parseRsvpHabitStageCommand(args: string[]): OuroCliCommand {
  const { agent, rest } = extractAgentFlag(args)
  let habitName: string | undefined
  let title: string | undefined
  let reportTitle: string | undefined
  let mode: RsvpCliMode | undefined
  let cadence: string | undefined
  let json = false
  let outputPath: string | undefined
  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i]
    if (token === "--mode" && rest[i + 1]) {
      const value = rest[++i]
      if (!isRsvpMode(value)) throw new Error("rsvp habit stage --mode must be shadow or live")
      mode = value
      continue
    }
    if (token === "--name" && rest[i + 1]) { habitName = rsvpHabitName(rest[++i], "--name"); continue }
    if (token === "--title" && rest[i + 1]) { title = rsvpText(rest[++i], "--title"); continue }
    if (token === "--report-title" && rest[i + 1]) { reportTitle = rsvpText(rest[++i], "--report-title"); continue }
    if (token === "--cadence" && rest[i + 1]) { cadence = rest[++i]; continue }
    if (token === "--json") { json = true; continue }
    if (token === "--output" && rest[i + 1]) { outputPath = rsvpPath(rest[++i], "--output"); continue }
    throw new Error("Usage: ouro rsvp habit stage [--agent <name>] [--name <rsvp-name>] [--title <title>] [--report-title <title>] --mode shadow|live --cadence '<cron>' [--output <path>] [--json]")
  }
  if (!mode) throw new Error("rsvp habit stage requires --mode shadow|live")
  if (!cadence || !validRsvpCronCadence(cadence)) throw new Error("rsvp habit stage --cadence must be a five-field cron cadence")
  return {
    kind: "rsvp.habit.stage",
    ...(agent ? { agent } : {}),
    ...(habitName ? { habitName } : {}),
    ...(title ? { title } : {}),
    ...(reportTitle ? { reportTitle } : {}),
    mode,
    cadence,
    ...(json ? { json: true } : {}),
    ...(outputPath ? { outputPath } : {}),
  }
}

function parseRsvpRefreshCommand(args: string[]): OuroCliCommand {
  const { agent, rest } = extractAgentFlag(args)
  let habitName: string | undefined
  let mode: RsvpCliMode = "shadow"
  let noSend = false
  let allowSend = false
  let json = false
  let outputPath: string | undefined
  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i]
    if (token === "--mode" && rest[i + 1]) {
      const value = rest[++i]
      if (!isRsvpMode(value)) throw new Error("rsvp refresh --mode must be shadow or live")
      mode = value
      continue
    }
    if (token === "--habit" && rest[i + 1]) { habitName = rsvpHabitName(rest[++i], "--habit"); continue }
    if (token === "--no-send") { noSend = true; continue }
    if (token === "--allow-send") { allowSend = true; continue }
    if (token === "--json") { json = true; continue }
    if (token === "--output" && rest[i + 1]) { outputPath = rsvpPath(rest[++i], "--output"); continue }
    throw new Error("Usage: ouro rsvp refresh [--agent <name>] [--habit <rsvp-name>] --mode shadow|live [--no-send|--allow-send] [--output <path>] [--json]")
  }
  if (noSend && allowSend) throw new Error("rsvp refresh cannot combine --allow-send and --no-send")
  if (mode === "shadow" && allowSend) throw new Error("rsvp refresh --mode shadow cannot use --allow-send; use --no-send or omit send flags")
  if (mode === "live" && !allowSend) throw new Error("rsvp refresh --mode live requires --allow-send, or use --no-send for a dry run")
  return {
    kind: "rsvp.refresh",
    ...(agent ? { agent } : {}),
    ...(habitName ? { habitName } : {}),
    mode,
    ...(noSend ? { noSend: true } : {}),
    ...(allowSend ? { allowSend: true } : {}),
    ...(json ? { json: true } : {}),
    ...(outputPath ? { outputPath } : {}),
  }
}

function parseRsvpCompareCommand(args: string[]): OuroCliCommand {
  const { agent, rest } = extractAgentFlag(args)
  let nativePath: string | undefined
  let legacyPath: string | undefined
  let json = false
  let outputPath: string | undefined
  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i]
    if (token === "--native" && rest[i + 1]) { nativePath = rsvpPath(rest[++i], "--native"); continue }
    if (token === "--legacy" && rest[i + 1]) { legacyPath = rsvpPath(rest[++i], "--legacy"); continue }
    if (token === "--json") { json = true; continue }
    if (token === "--output" && rest[i + 1]) { outputPath = rsvpPath(rest[++i], "--output"); continue }
    throw new Error("Usage: ouro rsvp compare [--agent <name>] --native <path> --legacy <path> [--output <path>] [--json]")
  }
  if (!nativePath) throw new Error("rsvp compare requires --native <path>")
  if (!legacyPath) throw new Error("rsvp compare requires --legacy <path>")
  return {
    kind: "rsvp.compare",
    ...(agent ? { agent } : {}),
    nativePath,
    legacyPath,
    ...(json ? { json: true } : {}),
    ...(outputPath ? { outputPath } : {}),
  }
}

function parseRsvpSmokeCommand(args: string[]): OuroCliCommand {
  const { agent, rest } = extractAgentFlag(args)
  let mode: RsvpSmokeMode = "preflight"
  let surface: RsvpSmokeSurface | undefined
  let question: string | undefined
  let allowSend = false
  let json = false
  let outputPath: string | undefined
  let replayOutputPath: string | undefined
  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i]
    if (token === "--mode" && rest[i + 1]) {
      const value = rest[++i]
      if (!isRsvpSmokeMode(value)) throw new Error("rsvp smoke --mode must be preflight or live")
      mode = value
      continue
    }
    if (token === "--surface" && rest[i + 1]) {
      const value = rest[++i]
      if (!isRsvpSmokeSurface(value)) throw new Error("rsvp smoke --surface must be bluebubbles")
      surface = value
      continue
    }
    if (token === "--question" && rest[i + 1]) { question = rest[++i]; continue }
    if (token === "--allow-send") { allowSend = true; continue }
    if (token === "--json") { json = true; continue }
    if (token === "--output" && rest[i + 1]) { outputPath = rsvpPath(rest[++i], "--output"); continue }
    if (token === "--replay-output" && rest[i + 1]) { replayOutputPath = rsvpPath(rest[++i], "--replay-output"); continue }
    throw new Error("Usage: ouro rsvp smoke [--agent <name>] --mode preflight|live --surface bluebubbles [--question <text>] [--allow-send] [--output <path>] [--replay-output <path>] [--json]")
  }
  if (!surface) throw new Error("rsvp smoke requires --surface bluebubbles")
  if (mode === "live" && !allowSend) throw new Error("rsvp smoke --mode live requires --allow-send")
  return {
    kind: "rsvp.smoke",
    ...(agent ? { agent } : {}),
    mode,
    surface,
    ...(question ? { question } : {}),
    ...(allowSend ? { allowSend: true } : {}),
    ...(json ? { json: true } : {}),
    ...(outputPath ? { outputPath } : {}),
    ...(replayOutputPath ? { replayOutputPath } : {}),
  }
}

function parseNervesReviewCommand(args: string[]): OuroCliCommand {
  const { agent, rest } = extractAgentFlag(args)
  let processName = DEFAULT_NERVES_PROCESS
  let component: string | undefined
  let event: string | undefined
  let level: string | undefined
  let since: string | undefined
  let limit: number | undefined
  let json = false

  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i]
    const next = rest[i + 1]
    if (token === "--json") {
      json = true
      continue
    }
    if ((token === "--process" || token === "--component" || token === "--event" || token === "--level" || token === "--since" || token === "--limit") && next) {
      if (token === "--process") processName = next
      if (token === "--component") component = next
      if (token === "--event") event = next
      if (token === "--level") level = next
      if (token === "--since") since = next
      if (token === "--limit") {
        const parsed = Number.parseInt(next, 10)
        if (!Number.isInteger(parsed) || String(parsed) !== next || parsed < 1 || parsed > 1000) {
          throw new Error("--limit must be an integer between 1 and 1000")
        }
        limit = parsed
      }
      i += 1
      continue
    }
    throw new Error(`Usage\n${usage()}`)
  }

  return {
    kind: "nerves-review",
    ...(agent ? { agent } : {}),
    process: processName,
    ...(component ? { component } : {}),
    ...(event ? { event } : {}),
    ...(level ? { level } : {}),
    ...(since ? { since } : {}),
    ...(limit ? { limit } : {}),
    json,
  }
}

function parsePrivateCommand(args: string[]): OuroCliCommand {
  const [subcommand] = args
  if (subcommand === "status") {
    const { agent, rest } = extractAgentFlag(args.slice(1))
    let json = false
    for (const token of rest) {
      if (token === "--json") {
        json = true
      } else {
        throw new Error("Usage: ouro private status [--agent <name>] [--json]")
      }
    }
    return { kind: "private.status", ...(agent ? { agent } : {}), json }
  }
  if (subcommand !== "decisions") {
    throw new Error("Usage: ouro private decisions [--agent <name>] [--limit <n>] [--json] OR ouro private status [--agent <name>] [--json]")
  }

  const { agent, rest } = extractAgentFlag(args.slice(1))
  let limit = 20
  let json = false

  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i]
    const next = rest[i + 1]
    if (token === "--json") {
      json = true
      continue
    }
    if (token === "--limit" && next) {
      const parsed = Number.parseInt(next, 10)
      if (!Number.isInteger(parsed) || String(parsed) !== next || parsed < 1 || parsed > 1000) {
        throw new Error("private decisions --limit must be an integer between 1 and 1000")
      }
      limit = parsed
      i += 1
      continue
    }
    throw new Error("Usage: ouro private decisions [--agent <name>] [--limit <n>] [--json]")
  }

  return {
    kind: "private.decisions",
    ...(agent ? { agent } : {}),
    limit,
    json,
  }
}

// ── Removed commands ──

/** Commands that are gone and what does each job now; `%` is where the agent's name goes. The first match wins. */
const REMOVED_COMMANDS: readonly { was: string; run: string }[] = [
  { was: "auth switch", run: "use% --lane <outward|inner> --provider <provider> --model <model>" },
  { was: "config models", run: "models%" },
  { was: "config model", run: "use% --lane <outward|inner> --provider <provider> --model <model>" },
  { was: "config", run: "use% --lane <outward|inner> --provider <provider> --model <model>" },
  { was: "inner", run: "private status%" },
  { was: "provider check", run: "check% --lane <outward|inner>" },
  { was: "versions", run: "version" },
  { was: "work gauntlet", run: "work sentinel%" },
  { was: "task new", run: "desk task new <track>/<slug>%" },
  { was: "task done", run: "desk task done <track>/<slug> --pr <url>%" },
  { was: "task archive", run: "desk task archive <track>/<slug>%" },
  { was: "task show", run: "desk task show <track>/<slug>%" },
  { was: "task", run: "desk task list%" },
]

function refuseRemovedCommand(args: string[]): void {
  const { agent, rest } = extractAgentFlag(args)
  const words = rest.filter((token) => token !== "--help" && token !== "-h")
  if (words[0] === "help") words.shift()
  const typed = `${words.map((word) => (word === "--switch" ? "switch" : word)).join(" ")} `
  const removed = REMOVED_COMMANDS.find(({ was }) => typed.startsWith(`${was} `))
  if (!removed) return
  const run = removed.run.replace("%", agent ? ` --agent ${agent}` : "")
  throw Object.assign(new Error(`\`ouro ${removed.was}\` was removed. Run this instead: ouro ${run}`), { code: "unknown-door" })
}

// ── Main dispatch ──

export function parseOuroCommand(args: string[]): OuroCliCommand {
  const [head, second] = args
  if (!head) return { kind: "daemon.up" }
  refuseRemovedCommand(args)

  // ── help command ──
  if (head === "help") {
    const command = helpCommandName(args.slice(1))
    return command ? { kind: "help", command } : { kind: "help" }
  }

  // ── per-command --help ──
  if (args.includes("--help") || args.includes("-h")) {
    const command = helpForLine(args)
    return command ? { kind: "help", command } : { kind: "help" }
  }

  if (head === "--agent" && second) {
    const [verb = "up", ...rest] = args.slice(2)
    // Dropping the name here would start, stop, check or repair every agent.
    if (["up", "stop", "down", "status", "doctor", "repair"].includes(verb) && !rest.some((token) => token.startsWith("--agent"))) {
      return parseOuroCommand([verb, "--agent", second, ...rest])
    }
    const command = parseOuroCommand(args.slice(2))
    return command.kind === "v2.run" || command.kind === "v2.read" || command.kind === "v2.keep" ? { ...command, agent: command.agent ?? second } : command
  }

  // `ouro backup --agent <name> list`: the subcommand comes next, whichever side of the name it is on.
  if (["memory", "ax", "bundle", "backup", "friction", "db", "approvals", "auth", "undo-later"].includes(head) && second?.startsWith("--agent")) {
    let next = 1
    while (args[next]?.startsWith("--agent")) next += args[next] === "--agent" ? 2 : 1
    const word = args[next]
    if (word && !word.startsWith("-")) return parseOuroCommand([head, word, ...args.slice(1, next), ...args.slice(next + 1)])
  }

  if (head === "sessions") return parseV2Read("sessions", args)
  if (head === "obligations") return parseV2Read("obligations", args)
  if (head === "flight") return parseV2Read("flight", args)
  if (head === "peer-board") return parseV2Read("peer-board", args)
  if (head === "memory") {
    if (second === "search") return parseV2Read("memory search", args)
    throw new Error("Usage: ouro memory search <words> --agent <name>")
  }
  if (head === "ax") {
    if (second === "usage") return parseV2Read("ax usage", args)
    throw new Error("Usage: ouro ax usage --agent <name>")
  }
  if (head === "bundle") {
    if (second === "inspect") return parseV2Read("bundle inspect", args)
    throw new Error("Usage: ouro bundle inspect --agent <name>")
  }
  if (head === "backup") {
    if (second === "list") return parseV2Read("backup list", args)
    if (second === "verify") return parseV2Read("backup verify", args)
    return parseV2Command("backup", args)
  }
  if (head === "restart") return parseV2Command("restart", args)
  if (head === "mind") return parseV2Command("mind", args)
  if (head === "undo-later") {
    if (second === "keep") return { ...parseV2Command("undo-later keep", args), kind: "v2.keep" }
    return parseV2Command("undo-later", args)
  }
  if (head === "cancel") return parseV2Command("cancel", args)
  if (head === "models") return parseV2Command("models", args)
  if (head === "senses") return parseV2Command("senses", args)
  if (head === "approvals") {
    // ouro-v2 lists and decides with one command; here deciding has its own, which says why.
    if (second === "decide") return parseV2Command("approvals decide", ["approvals", ...args.slice(2)])
    return parseV2Read("approvals", args)
  }
  if (head === "run-turn") return parseV2Command("run-turn", args)
  if (head === "time-turns") return { kind: "v2.run", name: "time-turns", args }
  if (head === "migrate-arc") return parseV2Command("migrate-arc", args)
  if (head === "friction") {
    if (second === "add") return parseV2Command("friction add", args)
    throw new Error("Usage: ouro friction add --component <what> --severity <level> --agent <name> <what got in the way>")
  }
  if (head === "db") {
    if (second === "compact") return parseV2Command("db compact", args)
    throw new Error("Usage: ouro db compact --agent <name>")
  }
  if (head === "connect-messages") return { kind: "v2.run", name: "connect-messages", args }

  if (head === "hook") {
    const hookArgs = args.slice(1)
    let event: string | undefined
    let hookAgent: string | undefined
    for (let i = 0; i < hookArgs.length; i++) {
      if (hookArgs[i] === "--agent" && hookArgs[i + 1]) { hookAgent = hookArgs[++i]; continue }
      /* v8 ignore start -- false branch: extra positional args after event are ignored */
      if (!event) { event = hookArgs[i] }
      /* v8 ignore stop */
    }
    if (!event) throw new Error("hook requires an event name (session-start, stop, post-tool-use)")
    if (!hookAgent) throw new Error("hook requires --agent <name>")
    return { kind: "hook", event, agent: hookAgent }
  }
  if (head === "up") {
    const noRepair = args.includes("--no-repair")
    const latest = args.includes("--latest")
    const { agent, rest } = extractAgentFlag(args.slice(1))
    // A dropped word would start more than was asked: `ouro up ada` would start every agent.
    if (agent === "" || rest.some((token) => token !== "--no-repair" && token !== "--latest")) throw new Error("Usage: ouro up [--agent <name>] [--no-repair] [--latest]")
    return {
      kind: "daemon.up",
      ...(agent ? { agent } : {}),
      ...(noRepair ? { noRepair: true } : {}),
      ...(latest ? { latest: true } : {}),
    }
  }
  if (head === "dev") {
    const devArgs = args.slice(1)
    let repoPath: string | undefined
    let clone = false
    let clonePath: string | undefined
    for (let i = 0; i < devArgs.length; i++) {
      if (devArgs[i] === "--repo-path" && devArgs[i + 1]) { repoPath = devArgs[++i]; continue }
      if (devArgs[i] === "--clone") { clone = true; continue }
      if (devArgs[i] === "--clone-path" && devArgs[i + 1]) { clonePath = devArgs[++i]; continue }
    }
    return { kind: "daemon.dev", repoPath, clone, clonePath }
  }
  if (head === "rollback") {
    const rest = args.slice(1)
    const force = rest.includes("--force")
    const words = rest.filter((arg) => arg !== "--force")
    const [word] = words
    // `ouro` releases are numbered 0.1.0-alpha.N and ouro-v2's v2-2.0.N, so the version says which program goes back.
    const version = word && /^(v2|v2-.+|\d+\.\d+\.\d+(-[\w.-]+)?)$/.test(word) ? word : undefined
    if (words.length > 1 || (word && !version)) throw new Error("Usage: ouro rollback [<version> | v2] [--force], with a version such as 0.1.0-alpha.250 for ouro or v2-2.0.1 for ouro-v2, or v2 for the build ouro-v2 had before")
    return { kind: "rollback", ...(version ? { version } : {}), ...(force ? { force: true } : {}) }
  }
  if (head === "version") {
    if (args.length > 1) throw new Error("Usage: ouro version")
    return { kind: "version" }
  }
  if (head === "presence") {
    const usage = "Usage: ouro presence join [--agent <name>] [--role <role>] [--name <machine name>] | ouro presence handoff <sense> <machine> [--agent <name>] | ouro presence status [--agent <name>] [--json] | ouro presence failover take|release <sense> [--agent <name>] [--reason <why>] | ouro presence location <home|office|…>"
    const { agent, rest } = extractAgentFlag(args.slice(1))
    const [sub, ...tail] = rest
    if (sub === "location") {
      // A flag such as --json is no place, and would be saved as one.
      if (tail.length !== 1 || !tail[0] || tail[0].startsWith("-")) throw new Error(usage)
      return { kind: "presence.location", location: tail[0] }
    }
    const named = agent ? { agent } : {}
    if (sub === "status" && tail.length === 0) return { kind: "presence.status", ...named }
    if (sub === "status" && tail.length === 1 && tail[0] === "--json") return { kind: "presence.status", ...named, json: true }
    if (sub === "handoff" && tail.length === 2) return { kind: "presence.handoff", ...named, sense: tail[0], machine: tail[1] }
    if (sub === "failover" && (tail[0] === "take" || tail[0] === "release") && tail[1]) {
      const [action, sense, ...options] = tail as ["take" | "release", string, ...string[]]
      if (options.length === 0) return { kind: "presence.failover", ...named, action, sense }
      if (action === "take" && options.length === 2 && options[0] === "--reason" && options[1]) return { kind: "presence.failover", ...named, action, sense, reason: options[1] }
      throw new Error(usage)
    }
    if (sub === "join") {
      const command: { kind: "presence.join"; agent?: string; role?: string; name?: string } = { kind: "presence.join", ...named }
      for (let i = 0; i < tail.length; i++) {
        const value = tail[i + 1]
        if ((tail[i] === "--role" || tail[i] === "--name") && value) {
          command[tail[i] === "--role" ? "role" : "name"] = value
          i++
          continue
        }
        throw new Error(usage)
      }
      return command
    }
    throw new Error(usage)
  }
  if (head === "move") {
    if (args.length !== 3 || !second || args[2] !== "here") throw new Error("Usage: ouro move <agent> here")
    return { kind: "agent.move", agent: second }
  }
  if (head === "update") {
    // Not a plain literal, which would put it in PARSER_FLAGS: `ouro dev --check` would then pass the gate and start a build.
    if (args.length === 2 && second && valid(second) === second) return { kind: "update", version: second }
    const isCheck = (token: string) => /^--check$/.test(token)
    if (!args.slice(1).every(isCheck)) throw new Error("Usage: ouro update [--check] | ouro update <installed-version>")
    return { kind: "update", ...(args.length > 1 ? { check: true as const } : {}) }
  }
  if (head === "self-update") {
    const rest = args.slice(1)
    if (rest[0] === "enable" || rest[0] === "disable" || rest[0] === "status") return parseSelfUpdateHostCommand(rest)
    const unknown = rest.filter((token) => token !== "--unattended")
    if (unknown.length > 0) throw new Error(SELF_UPDATE_USAGE)
    return { kind: "self-update", ...(rest.includes("--unattended") ? { unattended: true } : {}) }
  }
  if (head === "stop" || head === "down") {
    const { agent, rest } = extractAgentFlag(args.slice(1))
    const all = rest.includes("--all")
    const v1 = rest.includes("--v1")
    // A dropped word would stop another agent: `ouro stop bea` would stop ada when only ada runs.
    const unknown = rest.some((token) => token !== "--all" && token !== "--v1")
    if (agent === "" || unknown || Number(agent !== undefined) + Number(all) + Number(v1) > 1) throw new Error("Usage: ouro stop [--agent <name> | --v1 | --all]")
    return { kind: "daemon.stop", ...(agent ? { agent } : {}), ...(all ? { all: true as const } : {}), ...(v1 ? { v1: true as const } : {}) }
  }
  if (head === "status") {
    const { agent, rest } = extractAgentFlag(args.slice(1))
    const json = rest.includes("--json")
    const unknown = rest.filter((token) => token !== "--json")
    if (agent) {
      if (unknown.length > 0) throw new Error("Usage: ouro status [--agent <name>] [--json]")
      return { kind: "provider.status", agent, ...(json ? { json: true } : {}) }
    }
    if (unknown.length > 0) throw new Error("Usage: ouro status [--agent <name>] [--json]")
    return { kind: "daemon.status", ...(json ? { json: true } : {}) }
  }
  if (head === "use") return parseProviderUseCommand(args.slice(1))
  if (head === "check") return parseProviderCheckCommand(args.slice(1))
  if (head === "repair") {
    const { agent, rest } = extractAgentFlag(args.slice(1))
    if (rest.length > 0) throw new Error("Usage: ouro repair [--agent <name>]")
    return agent ? { kind: "repair", agent } : { kind: "repair" }
  }
  if (head === "provider") return parseProviderCommand(args.slice(1))
  if (head === "mail") return parseMailCommand(args.slice(1))
  if (head === "dns") return parseDnsCommand(args.slice(1))
  if (head === "logs") return parseLogsCommand(args.slice(1))
  if (head === "hatch") return parseHatchCommand(args.slice(1))
  if (head === "auth") return parseAuthCommand(args.slice(1))
  if (head === "account") return parseAccountCommand(args.slice(1))
  if (head === "connect") return parseConnectCommand(args.slice(1))
  if (head === "vault") return parseVaultCommand(args.slice(1))
  if (head === "habit") return parseHabitCommand(args.slice(1))
  if (head === "mailbox") return parseMailboxCommand(args.slice(1))
  if (head === "desk") return parseDeskCommand(args.slice(1))
  if (head === "migrate-to-desk") return parseMigrateToDeskCommand(args.slice(1))
  if (head === "friend") return parseFriendCommand(args.slice(1))
  if (head === "a2a") return parseA2ACommand(args.slice(1))
  if (head === "gateway") return parseGatewayCommand(args.slice(1))
  if (head === "mcp") return parseMcpCommand(args.slice(1))
  if (head === "shepherd") {
    const usage = "Usage: ouro shepherd chat --agent <name> [--session <UUID>] [--web]"
    if (args[1] !== "chat") return parseShepherdOperation(args.slice(1))
    const values = new Map<string, string>()
    for (let i = 2; i < args.length; i += 1) {
      const flag = args[i]!
      if (flag === "--web" && !values.has(flag)) { values.set(flag, "true"); continue }
      const value = args[i + 1]
      if (!["--agent", "--session"].includes(flag) || values.has(flag) || !value || value.startsWith("--")) throw new Error(usage)
      values.set(flag, value)
      i += 1
    }
    const agent = values.get("--agent")
    const session = values.get("--session")
    if (!agent || !/^[A-Za-z0-9][A-Za-z0-9._-]*$/.test(agent) || (session !== undefined && !SHEPHERD_UUID.test(session))) throw new Error(usage)
    return { kind: "shepherd.chat", agent, ...(session ? { session } : {}), ...(values.has("--web") ? { web: true } : {}) }
  }
  if (head === "voice") return parseVoiceCommand(args.slice(1))
  if (head === "whoami") {
    const { agent } = extractAgentFlag(args.slice(1))
    return { kind: "whoami", ...(agent ? { agent } : {}) }
  }
  if (head === "session") return parseSessionCommand(args.slice(1))
  if (head === "changelog") {
    const sliced = args.slice(1)
    const { agent, rest: remaining } = extractAgentFlag(sliced)
    let from: string | undefined
    const fromIdx = remaining.indexOf("--from")
    if (fromIdx !== -1 && remaining[fromIdx + 1]) {
      from = remaining[fromIdx + 1]
    }
    return { kind: "changelog", ...(from ? { from } : {}), ...(agent ? { agent } : {}) }
  }
  if (head === "thoughts") return parseThoughtsCommand(args.slice(1))
  if (head === "private") return parsePrivateCommand(args.slice(1))
  if (head === "attention") return parseAttentionCommand(args.slice(1))
  if (head === "work") return parseWorkCommand(args.slice(1))
  if (head === "chat") {
    if (!second) return { kind: "chat.connect", agent: "" }
    return { kind: "chat.connect", agent: second }
  }
  if (head === "msg") return parseMessageCommand(args.slice(1))
  if (head === "event") return parseEventCommand(args.slice(1))
  if (head === "poke") return parsePokeCommand(args.slice(1))
  if (head === "nerves-review") return parseNervesReviewCommand(args.slice(1))
  if (head === "service") return parseServiceCommand(args.slice(1))
  if (head === "git") return parseGitCommand(args.slice(1))
  if (head === "link") return parseLinkCommand(args.slice(1))
  if (head === "acp-serve") return parseAcpServeCommand(args.slice(1))
  if (head === "mcp-serve") return parseMcpServeCommand(args.slice(1))
  if (head === "setup") return parseSetupCommand(args.slice(1))
  if (head === "plugin") return parsePluginCommand(args.slice(1))
  if (head === "clone") return parseCloneCommand(args.slice(1))
  if (head === "sync") return parseSyncCommand(args.slice(1))
  if (head === "doctor") {
    const tail = args.slice(1)
    if (tail.includes("--fix")) {
      const { agent } = extractAgentFlag(tail)
      throw new Error(`ouro doctor only checks, so nothing was changed. To fix what it finds, run: ouro repair${agent ? ` --agent ${shellArg(agent)}` : ""}`)
    }
    const fleet = tail.find((word) => /^--(?:all|tell|in-hand|owner|until|on)(?:=|$)/.test(word))?.split("=")[0]
    const deeper = v2Only("doctor", tail)
    if (fleet || deeper) {
      const beside = ["--category", "--strict"].find((flag) => tail.some((word) => word === flag || word.startsWith(`${flag}=`)))
      if (beside) throw Object.assign(new Error(`${beside} is for Ouro's own checks, and --probe, --moved, --sense, --all, --tell and --in-hand are about agents. Run: ouro doctor --agent <name> --probe`), { code: "usage" })
      if (fleet) return { ...parseV2Command(`doctor ${fleet}`, args), kind: "v2.run", fleet: true }
      return parseV2Read(deeper!, args)
    }
    const json = tail.includes("--json")
    const hasCategoryFlag = tail.includes("--category")
    const hasStrictFlag = tail.includes("--strict")
    let category: string | undefined
    let strict = false
    for (let i = 0; i < tail.length; i++) {
      if (tail[i] === "--category" && typeof tail[i + 1] === "string") {
        category = tail[i + 1]
      } else if (tail[i] === "--strict") {
        strict = true
      }
    }
    const command: Extract<OuroCliCommand, { kind: "doctor" }> = { kind: "doctor" }
    const { agent } = extractAgentFlag(tail)
    if (agent) command.agent = agent
    if (category !== undefined) command.category = category
    if (strict) command.strict = true
    // --json default is only emitted for "plain" doctor invocations.
    // CI variants (--strict, --category) omit it; consumers go through doctorResult directly.
    if (!hasCategoryFlag && !hasStrictFlag) command.json = json
    return command
  }
  if (head === "bluebubbles") return parseBlueBubblesCommand(args.slice(1))
  if (head === "rsvp") return parseRsvpCommand(args.slice(1))

  const suggestion = suggestCommand(head)
  const hint = suggestion ? ` Did you mean '${suggestion}'?` : ""
  // The CLI's unknown-door card (cli-manifest.ts serverErrors) names this answer.
  throw Object.assign(new Error(`Unknown command '${showableCliArgs(args).join(" ")}'.${hint}\n${usage()}`), { code: "unknown-door" })
}
