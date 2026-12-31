// ouro-v2 names its own commands in what it prints, because a machine such as the v2 container has no `ouro`. Someone
// who typed `ouro` is told the `ouro` command that does the same job.
import * as path from "path"
import { emitNervesEvent } from "../../nerves/runtime"
import { shellArg } from "./mcp-canary"
import { V2_COMMANDS } from "./cli-commands/v2"

/** What a command is called under `ouro`, given the words after its name; null when `ouro` has nothing that does the same. */
type Translate = (rest: string, agent: string) => string | null

const alone = (build: (agent: string) => string): Translate => (rest, agent) => (rest === "" ? build(agent) : null)

const RENAMED: Readonly<Record<string, Translate>> = {
  "auth": (rest, agent) => {
    // A search key goes in through `ouro connect search`. GitHub Copilot signs in, so it takes no piped credential.
    const [, provider, piped] = /^--provider (anthropic|openai-codex|github-copilot|minimax)( --credential-stdin)?$/.exec(rest) ?? []
    if (!provider || (piped && provider === "github-copilot")) return null
    return `ouro auth --agent ${agent} --provider ${provider}${piped ? " --api-key-file /dev/stdin" : ""}`
  },
  "chat": alone((agent) => `ouro chat ${agent}`),
  "connect-messages": alone(() => "ouro connect-messages"),
  "doctor": (rest, agent) => {
    if (rest === "") return `ouro doctor --agent ${agent}`
    return rest === "--fix" || rest === "--fix --probe" ? `ouro repair --agent ${agent}` : null
  },
  // It names its file, and an agent only inside it.
  "hatch": (rest) => (/^--answers \S/.test(rest) ? `ouro hatch ${rest}` : null),
  "down": alone((agent) => `ouro stop --agent ${agent}`),
  "status": alone((agent) => `ouro status --agent ${agent}`),
  "time-turns": (rest) => `ouro time-turns ${rest}`.trimEnd(),
  "up": alone((agent) => `ouro up --agent ${agent}`),
  "update": (rest) => (rest === "" || rest === "--check" ? `ouro update ${rest}`.trimEnd() : null),
}

const SAME = new Set(V2_COMMANDS.filter((command) => command.v2 === "agent").map((command) => command.name))

const WORD = /(?:'[^']*'|\\.|[^\s'\\])+/g

/** The agent ouro-v2's own examples name, such as `ouro-v2 cancel --agent me --session cli --json`. */
const EXAMPLE_AGENT = "me"

function asOuro(typed: string, agent: string): string | null {
  const words: string[] = typed.match(WORD) ?? []
  let named = shellArg(agent)
  for (const flag of ["--agent", "--bundle"]) {
    const at = words.indexOf(flag)
    if (at < 0) continue
    const [, value] = words.splice(at, 2)
    if (value === undefined) return null
    const example = value === EXAMPLE_AGENT || path.basename(value) === `${EXAMPLE_AGENT}.ouro`
    if (example) continue
    if (flag === "--agent") named = value
    else if (path.basename(value.replaceAll("'", "")) !== `${agent}.ouro`) return null
  }
  const two = words.slice(0, 2).join(" ")
  const name = SAME.has(two) ? two : words[0] ?? ""
  const rest = words.slice(name.split(" ").length).join(" ")
  if (SAME.has(name)) return `ouro ${name}${rest && ` ${rest}`} --agent ${named}`
  // These put other things in their JSON than ouro-v2 does, so a line that says what to look for there would be wrong.
  if (words.includes("--json")) return null
  return RENAMED[name]?.(rest, named) ?? null
}

/** `text` from ouro-v2 about `agent`, with each command it suggests given as the `ouro` one that does the same. */
export function sayOuro(text: string, agent: string): string {
  let changed = 0
  const swap = (whole: string, before: string, typed: string, after: string): string => {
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
      if (!/(?:^| )--provider github-copilot(?: |$)/.test(command) || !/(?:^| )--credential-stdin(?: |$)/.test(command)) return whole
      const instead = asOuro(command.slice("ouro-v2 ".length).replace(/(?:^| )--credential-stdin(?= |$)/, ""), agent)
      if (instead === null) return whole
      changed += 1
      return `sign in with \`${instead}\``
    })
    // "`…` there" and "`…` on attic" are for another machine, which may be a container without `ouro`.
    .replace(/(`)ouro-v2 ([^`\n]+)(`)(?! (?:there|on)\b)/g, swap)
    .replace(/(: )ouro-v2 ([^`\n]+?)(\.?)$/gm, swap)
  if (changed > 0) {
    emitNervesEvent({ component: "daemon", event: "daemon.v2_commands_said_as_ouro", message: "named ouro commands in ouro-v2's answer", meta: { agent, changed } })
  }
  return said
}
