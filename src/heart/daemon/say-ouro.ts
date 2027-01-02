// ouro-v2 names its own commands in what it prints, because a machine such as the v2 container has no `ouro`. Someone
// who typed `ouro` is told the `ouro` command that does the same job.
import * as path from "path"
import { emitNervesEvent } from "../../nerves/runtime"
import { shellArg } from "./mcp-canary"
import { V2_COMMANDS, V2_VAULT_COMMANDS } from "./cli-commands/v2"

/** What a command is called under `ouro`, given the words after its name; null when `ouro` has nothing that does the same. */
type Translate = (rest: string, agent: string) => string | null

const alone = (build: (agent: string) => string): Translate => (rest, agent) => (rest === "" ? build(agent) : null)

const RENAMED: Readonly<Record<string, Translate>> = {
  "auth": (rest, agent) => {
    // A search key goes in through `ouro connect search`. GitHub Copilot signs in, so it takes no piped credential.
    if (rest === "") return `ouro auth --agent ${agent} --provider <provider>`
    const [, provider, piped] = /^--provider (anthropic|openai-codex|github-copilot|minimax)( --credential-stdin)?$/.exec(rest) ?? []
    if (!provider || (piped && provider === "github-copilot")) return null
    return `ouro auth --agent ${agent} --provider ${provider}${piped ? " --api-key-file /dev/stdin" : ""}`
  },
  "chat": alone((agent) => `ouro chat ${agent}`),
  "connect-messages": (rest) => (/^(?:--for|--from)?(?: \S+)?$/.test(rest) ? `ouro connect-messages ${rest}`.trimEnd() : null),
  "doctor": (rest, agent) => {
    if (rest === "") return `ouro doctor --agent ${agent}`
    return rest === "--fix" || rest === "--fix --probe" ? `ouro repair --agent ${agent}` : null
  },
  "mcp": (rest, agent) => (/^(?:list|call)(?: |$)/.test(rest) ? `ouro mcp ${rest} --agent ${agent}` : null),
  // It names its file, and an agent only inside it. `ouro hatch` has no sign-in by code.
  "hatch": (rest) => (/^--answers \S/.test(rest) && !/ --sign-in( |$)/.test(rest) ? `ouro hatch ${rest}` : null),
  "down": alone((agent) => `ouro stop --agent ${agent}`),
  "rollback": alone(() => "ouro rollback v2"),
  "status": alone((agent) => `ouro status --agent ${agent}`),
  "time-turns": (rest) => `ouro time-turns ${rest}`.trimEnd(),
  "up": alone((agent) => `ouro up --agent ${agent}`),
  "update": (rest) => {
    const tag = /^--version (\S+)$/.exec(rest)?.[1]
    // "<v2-tag>" stands for the newest release, which a plain update installs.
    if (tag) return tag === "<v2-tag>" ? "ouro update" : `ouro rollback ${tag}`
    return rest === "" || rest === "--check" ? `ouro update ${rest}`.trimEnd() : null
  },
}

/** What `ouro`'s own command of that name passes on to ouro-v2 as typed (V2_ONLY_FLAGS in cli-parse.ts). */
const HANDED_OVER: Readonly<Record<string, RegExp>> = {
  auth: /^--provider \S+(?: --(?:second|check|delete|from-vault|replace|credential-stdin|json))+$/,
  doctor: /^(?:--probe|--moved|--sense \S+)(?: --json)?$/,
}

const SAME = new Set<string>([...V2_COMMANDS.filter((command) => command.v2 === "agent").map((command) => command.name), ...V2_VAULT_COMMANDS])

const WORD = /(?:'[^']*'|\\.|[^\s'\\])+/g

/** The agent ouro-v2's own examples name, such as `ouro-v2 cancel --agent me --session cli --json`. */
const EXAMPLE_AGENT = "me"

/** With no `agent` known, only what names its own agent or needs none is said. */
function asOuro(typed: string, agent: string): string | null {
  const instead = asOuroFor(typed, agent)
  return agent === "" && instead?.split(" ").includes("''") ? null : instead
}

function asOuroFor(typed: string, agent: string): string | null {
  // It names its remote, and `ouro` takes the same flags.
  if (typed.startsWith("clone ")) return `ouro ${typed}`
  // The name comes in the words after it.
  if (typed === "down --agent") return "ouro stop --agent"
  const words: string[] = typed.match(WORD) ?? []
  const pipe = words.indexOf("|")
  if (pipe > 0) {
    const instead = asOuroFor(words.slice(0, pipe).join(" "), agent)
    return instead && `${instead} ${words.slice(pipe).join(" ")}`
  }
  let named = shellArg(agent)
  for (const flag of ["--agent", "--bundle"]) {
    const at = words.indexOf(flag)
    if (at < 0) continue
    const [, value] = words.splice(at, 2)
    if (value === undefined) return null
    const example = value === EXAMPLE_AGENT || path.basename(value) === `${EXAMPLE_AGENT}.ouro`
    if (example) continue
    if (flag === "--agent") named = value
    else {
      const bundle = value.replaceAll("'", "")
      // `ouro doctor --all` is about several agents, and names each one here by its folder.
      const here = agent === "" ? /\/AgentBundles\/([^/]+)\.ouro$/.exec(bundle)?.[1] : undefined
      if (here) named = shellArg(here)
      else if (path.basename(bundle) !== `${agent}.ouro`) return null
    }
  }
  const name = [3, 2].map((count) => words.slice(0, count).join(" ")).find((start) => SAME.has(start)) ?? words[0] ?? ""
  const rest = words.slice(name.split(" ").length).join(" ")
  if (RENAMED[name] && rest === "--help") return `ouro ${name === "down" ? "stop" : name} --help`
  if (SAME.has(name)) return `ouro ${name}${rest && ` ${rest}`} --agent ${named}`
  if (name === "doctor" && /^(?:--probe )?--all(?: --tell [^-]\S*)?(?: --json)?$|^--tell [^-]\S*(?: --json)?$/.test(rest)) return `ouro doctor ${rest}`
  if (name === "doctor" && /(?:^| )--in-hand [^-]/.test(rest)) return `ouro doctor --agent ${named} ${rest}`
  const renamed = words.includes("--json") ? undefined : RENAMED[name]?.(rest, named)
  if (renamed) return renamed
  if (HANDED_OVER[name]?.test(rest)) return `ouro ${name} --agent ${named} ${rest}`
  // `ouro` puts other things in its JSON than ouro-v2 does, so a line that says what to look for there would be wrong.
  // Its status for one agent holds all of ouro-v2's, and with --probe its doctor gives ouro-v2's own answer, which has all that one has.
  if (name === "status" && rest === "--json") return `ouro status --agent ${named} --json`
  return name === "doctor" && rest === "--json" ? `ouro doctor --agent ${named} --probe --json` : null
}

/** `text` from ouro-v2 about `agent`, with each command it suggests given as the `ouro` one that does the same. */
export function sayOuro(text: string, agent: string): string {
  let changed = 0
  // A line about several agents ends with the machine when it is another one, which may have no `ouro`.
  const elsewhere = (at: number, all: string): boolean => agent === "" && / \(on [^()\n]+\)[.;]?$/.test(all.slice(at).split("\n")[0]!)
  const swap = (whole: string, before: string, typed: string, after: string, at: number, all: string): string => {
    if (elsewhere(at, all)) return whole
    const instead = asOuro(typed, agent)
    if (instead === null) return whole
    changed += 1
    return `${before}${instead}${after}`
  }
  const said = text
    // A daemon that didn't start. `ouro` starts none in the foreground, and its doctor says what is wrong without JSON.
    .replace(/`ouro-v2 (doctor --bundle [^`\n]+) --json` or `ouro-v2 up [^`\n]*--foreground` to inspect startup/g, (whole, typed: string) => {
      const instead = asOuro(typed, agent)
      if (instead === null) return whole
      changed += 1
      return `\`${instead}\` to see why`
    })
    .replace(/(?:sign in with `ouro auth [^`\n]+`, or )?(?:pipe (?:the|its) credential into|store the credential with) `(ouro-v2 auth [^`\n]+)`/g, (whole, command: string) => {
      // The one in reserve comes from another app or account, so it is piped in.
      if (/ --second(?: |$)/.test(command)) return whole
      if (!/(?:^| )--provider github-copilot(?: |$)/.test(command) || !/(?:^| )--credential-stdin(?: |$)/.test(command)) return whole
      const instead = asOuro(command.slice("ouro-v2 ".length).replace(/(?:^| )--credential-stdin(?= |$)/, ""), agent)
      if (instead === null) return whole
      changed += 1
      return `sign in with \`${instead}\``
    })
    // `ouro update` finds the newest release and the daemon's folder itself.
    .replace(/run `ouro-v2 update --check --json`, install data\.latest_version with `ouro-v2 update --version <tag> --install-dir <daemon directory>`/g, (whole, at: number, all: string) => {
      if (elsewhere(at, all)) return whole
      changed += 1
      return "run `ouro update`"
    })
    // `ouro` finds the agent's folder by its name.
    .replace(/point --bundle at a \.ouro directory containing agent\.json, e\.g\. `ouro-v2 status --bundle [^`\n]+`/g, () => {
      changed += 1
      return "name an agent that is here: `ouro status` lists them"
    })
    // `ouro repair` shows each repair as it makes it, and has no rehearsal.
    .replace(/`ouro-v2 doctor [^`\n]*--fix --dry-run` lists them, (`ouro-v2 doctor [^`\n]*--fix` makes them)/g, "$1")
    // "`…` there" and "`…` on attic" are for another machine, which may be a container without `ouro`.
    .replace(/(`)ouro-v2 ([^`\n]+)(`)(?! (?:there|on)\b)/g, swap)
    .replace(/(: )ouro-v2 ([^`\n]+?)(\.?)$/gm, swap)
    .replace(/`ouro-v2 (up|update)`( there| on (?:its machine|[\w.-]*\w))/g, "`ouro $1`$2 (in a container, `ouro-v2 $1`)")
  if (changed > 0) {
    emitNervesEvent({ component: "daemon", event: "daemon.v2_commands_said_as_ouro", message: "named ouro commands in ouro-v2's answer", meta: { agent, changed } })
  }
  return said
}

/** `sayOuro` for what stops `ouro chat` and `ouro msg`, which take a credential only from what the agent has. */
export function sayOuroOfATurn(text: string, agent: string): string {
  return sayOuro(text.replace(/, pass `--credential-stdin`, or use `--synthetic`/g, ""), agent)
}

const JSON_WORDS: ReadonlySet<string> = new Set(["fix", "repair", "says", "message", "error", "problem", "why", "command"])

/** A memory search, which prints people's own words: only the command that shows a message whole is said as `ouro`'s. */
export function sayOuroOfASearch(text: string, say: (words: string) => string, json: boolean): string {
  if (json) return sayOuroInJson(text, say, new Set(["whole"]))
  return text.replace(/^( {6}whole: )(ouro-v2 .+)$/gm, (_line, before: string, command: string) => `${before}${say(`\`${command}\``).slice(1, -1)}`)
}

/** What `undo-later` says, which quotes the change in the person's words: only its own command is said as `ouro`'s. */
export function sayOuroOfAnUndo(text: string, say: (words: string) => string): string {
  return text.replace(/`ouro-v2 undo-later keep [^`\n]+`/g, say)
}

/** ouro-v2's JSON as it printed it, with `say` applied to its own words and to the commands it suggests next. */
export function sayOuroInJson(text: string, say: (words: string) => string, keys = JSON_WORDS): string {
  return text.replace(/"(\w+)"(\s*:\s*)("(?:[^"\\\u0000-\u001f]|\\(?:["\\/bfnrt]|u[0-9a-fA-F]{4}))*")/g, (whole, key: string, gap: string, value: string) => {
    if (!keys.has(key)) return whole
    const was = JSON.parse(value) as string
    const now = key === "command" || key === "whole" ? say(`\`${was}\``).slice(1, -1) : say(was)
    return now === was ? whole : `"${key}"${gap}${JSON.stringify(now)}`
  })
}

/** Where ouro-v2's JSON has its own words. Others hold what somebody else wrote, such as a task's title or a server's output. */
const ITS_WORDS = new Set(["fix", "repair", "says", "message", "error", "problem", "why"])

/** One of ouro-v2's JSON answers, with its own words in it said as sayOuro says them. */
export function sayOuroIn<T>(value: T, agent: string, key = ""): T {
  if (typeof value === "string") return (ITS_WORDS.has(key) ? sayOuro(value, agent) : value) as T
  if (Array.isArray(value)) return value.map((one: unknown) => sayOuroIn(one, agent, key)) as T
  if (typeof value !== "object" || value === null) return value
  return Object.fromEntries(Object.entries(value).map(([name, one]) => [name, sayOuroIn(one, agent, name)])) as T
}
