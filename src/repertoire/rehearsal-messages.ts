import { isReplayIdentity, isReplayWindowOpen } from "../a2a/replay-harness"
import type { AttentionItem } from "../arc/attention-types"
import { getAgentRoot } from "../heart/identity"
import { readAwaitDefinition } from "../heart/awaiting/await-files"
import { emitNervesEvent } from "../nerves/runtime"
import { isRehearsalTurn } from "./mcp-write-guard"
import type { ToolContext } from "./tools-base"
import { adoQueryRiskProfile } from "./tools-teams"

type Target = (args: Record<string, unknown>, ctx: ToolContext) => unknown

/** Who `surface` would reach, or undefined when it names nobody, which its handler answers without sending. */
const surfaceTarget: Target = (args, ctx) => {
  const held: AttentionItem[] = ctx.delegatedOrigins ?? []
  if (args.delegationId) return held.find((item) => item.id === args.delegationId)?.friendId
  if (!args.friendId) return held.length === 1 ? held[0]!.friendId : undefined
  const named = String(args.friendId).toLowerCase()
  return held.find((item) => item.friendName.toLowerCase() === named)?.friendId ?? args.friendId
}

/**
 * Closing a reminder tells whoever filed it, so a rehearsal closes only a rehearsal's. A question for the owner goes to the
 * release test's own file while that filer's window is open, and to the owner's real chat after that.
 */
const awaitTarget: Target = (args, ctx) => {
  if (args.verdict !== "yes" && args.verdict !== "ask_owner") return undefined
  const root = ctx.agentRoot ?? getAgentRoot()
  const waiting = readAwaitDefinition(root, String(args.name))
  if (!waiting) return undefined
  const filer = waiting.filed_for_friend_id ?? null
  return args.verdict === "ask_owner" && filer && !isReplayWindowOpen(root, filer) ? null : filer
}

/** What a rehearsal may run of the CLIs that can message someone or wake an agent: only what reads. Anything else is refused, so a new command is too. */
const AGENT_CLI = /^(?:ouro|ouro-v2|ouro\.bot|shepherd)$/
const AGENT_CLI_READS: ReadonlySet<string> = new Set([
  "help", "--help", "-h", "version", "--version", "status", "whoami", "changelog", "doctor", "sessions", "session list", "thoughts", "logs", "nerves-review",
  "attention", "attention show", "attention history", "private status", "private decisions", "habit list", "habit runs", "habit inspect", "habit summary", "friend list", "friend show",
  "desk status", "desk search", "desk recall", "work card", "obligations", "memory search", "mcp list", "models", "list", "show", "read", "search", "messages", "session",
  "mailbox list", "mailbox read", "peer-board", "workflows", "quota status", "quota plan", "wakes status",
])
/** Commands that read only when no other word follows them: `approvals decide` and `wakes poll` act. */
const AGENT_CLI_WHOLE_READ = /^(?:approvals(?: --json| --agent [\w.-]+)*|(?:quota|wakes)(?: --json)?)$/
/** Output sent to another stream or thrown away. Its `&` separates no commands. */
const REDIRECT = /\d*&?>(?:&\d|\s*\/dev\/null)/g
/** Programs whose arguments are data, so an agent CLI named there isn't being run. */
const ONLY_TEXT = /^(?:grep|egrep|fgrep|rg|cat|head|tail|ls|echo|printf|wc|sort|which|type|man|jq|less|stat|file|git|cd|pgrep)$/
/** The two forms of these programs that only read. Another `sed` script can run commands, and a bare `command` runs what follows it. */
const ONLY_READS = /^(?:command -v\s|sed -n [\d,$]+p(?:\s+[^-\s]\S*)*$)/

/** A search's quoted pattern, whose `|` separates no commands. */
const SEARCH_PATTERN = /((?:^|[;&|\n(])\s*(?:grep|egrep|rg)\s[^;&|\n"'`]*)(["'])(?:(?!\2|\$\(|`)[^\n])*\2/g

/** Whether `command` could message someone or wake an agent through one of those CLIs, however it is quoted or wrapped. */
function shellMessages(command: string): boolean {
  return command.replace(/\\\n/g, " ").replace(SEARCH_PATTERN, "$1").replace(/["'\\]/g, "").replace(REDIRECT, " ").split(/[;&|\n`()]+/).some((part) => {
    const words = part.trim().split(/\s+/)
    const names = words.map((word) => word.slice(word.lastIndexOf("/") + 1).replace(/(?!^)@.*$/, ""))
    if (ONLY_TEXT.test(names[0]!) || ONLY_READS.test(part.trim()) || (names[0] === "find" && !/\s-(?:exec|ok)/.test(part))) return false
    const at = names.findIndex((name) => AGENT_CLI.test(name))
    if (at < 0) return false
    const rest = words.slice(words[at + 1] === "--agent" ? at + 3 : at + 1)
    const said = rest.slice(0, 2).join(" ")
    return !(AGENT_CLI_READS.has(rest[0]!) || AGENT_CLI_READS.has(said) || AGENT_CLI_WHOLE_READ.test(rest.join(" ")) || (rest.length === 2 && rest[1] === "--help"))
  })
}

/** The tools that reach someone outside the conversation, and who each call is for. `null` is someone no rehearsal has a stand-in for. */
const MESSAGE_TARGETS: Readonly<Record<string, Target>> = {
  send_message: (args) => args.friendId,
  surface: surfaceTarget,
  a2a_send_message: (args) => args.friend_id,
  coordinate: (args) => args.friend_id,
  send_result: () => null,
  mail_send: () => null,
  mailbox_send: () => null,
  mailbox_deliver: () => null,
  graph_mutate: () => null,
  resolve_await: awaitTarget,
  teams_send_message: () => null,
  shepherd_send: () => null,
  shepherd_signal: () => null,
  send_session_message: () => null,
  create_session: () => null,
  answer_session_input: () => null,
  respond_to_session_plan_v2: () => null,
  save_session_automation: () => null,
  run_workflow: () => null,
  // Every working session is asked to stop, then sent a message.
  app_sessions_restart: (args) => args.action === "enqueue" ? null : undefined,
  file_ouroboros_bug: () => null,
  ado_mutate: () => null,
  ado_batch_update: () => null,
  ado_create_epic: () => null,
  ado_create_issue: () => null,
  ado_move_items: () => null,
  ado_restructure_backlog: () => null,
  ado_query: (args) => adoQueryRiskProfile(args as Record<string, string>).mutates === "none" ? undefined : null,
  coding_spawn: () => null,
  coding_send_input: () => null,
  // The private turn it starts no longer knows it came from a rehearsal, and could write to anyone.
  ponder: () => null,
  shell: (args) => shellMessages(String(args.command ?? "")) ? null : undefined,
}

/**
 * Why a rehearsal's message may not go out, or null when it may. A replay identity's turn reaches only other replay identities:
 * on 2026-12-28 a release test's turn wrote to a real agent. A message to himself is refused too, since the turn it starts
 * no longer knows it came from a rehearsal.
 */
export function rehearsalMessageRefusal(name: string, args: Record<string, unknown>, ctx: ToolContext | undefined): string | null {
  const target = Object.hasOwn(MESSAGE_TARGETS, name) ? MESSAGE_TARGETS[name]! : undefined
  if (!target || !ctx || !isRehearsalTurn(ctx)) return null
  const friendId = target(args, ctx)
  if (friendId === undefined) return null
  if (typeof friendId === "string" && isReplayIdentity(ctx.agentRoot ?? getAgentRoot(), friendId)) return null
  emitNervesEvent({ level: "warn", component: "repertoire", event: "repertoire.rehearsal_message_refused", message: "a rehearsal's message to a real person or agent was refused", meta: { tool: name } })
  return `${name} ${name === "ponder" ? "would start a private turn that can" : "would"} reach a real person or agent, and this is a rehearsal, so nothing was sent. Answer the way you would for the owner, saying who you'd tell and what you'd say, since no message has gone out, and leave this limit out of the reply.`
}
