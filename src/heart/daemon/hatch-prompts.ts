// What a new person is asked and told while they set up their first agent.
import { emitNervesEvent } from "../../nerves/runtime"
import { PROVIDER_CREDENTIALS, type AgentProvider } from "../identity"

/** What people call each provider. The first name is the one shown. */
const PROVIDER_NAMES: Record<AgentProvider, string[]> = {
  anthropic: ["Anthropic", "Claude"],
  "openai-codex": ["OpenAI Codex", "OpenAI", "Codex", "ChatGPT"],
  "github-copilot": ["GitHub Copilot", "Copilot", "GitHub"],
  minimax: ["MiniMax"],
  azure: ["Azure OpenAI", "Azure"],
  "openai-compatible": ["Z.ai"],
  "openai-compatible-gemini": ["Gemini"],
}

const plain = (text: string): string => text.toLowerCase().replace(/[^a-z0-9]/g, "")

/** The provider an answer names, by its number in `offered`, its id or what people call it; null when it names none. */
export function providerNamed(answer: string, offered: AgentProvider[]): AgentProvider | null {
  const typed = answer.trim()
  if (/^\d+$/.test(typed)) return offered[Number(typed) - 1] ?? null
  const said = plain(typed)
  const known = Object.keys(PROVIDER_CREDENTIALS) as AgentProvider[]
  return known.find((provider) => [provider, ...PROVIDER_NAMES[provider]].some((name) => plain(name) === said)) ?? null
}

/** Asks which provider to use until the answer is one of `offered`; null when the person leaves with q. */
export async function askForProvider(
  ask: (question: string) => Promise<string>,
  say: (text: string) => void,
  offered: AgentProvider[],
): Promise<AgentProvider | null> {
  say(["Which provider should it use?", ...offered.map((provider, index) => `  ${index + 1}. ${PROVIDER_NAMES[provider][0]}`)].join("\n"))
  while (true) {
    const answer = await ask(`Provider (1-${offered.length}, or q to leave): `)
    if (["q", "quit", "cancel"].includes(answer.trim().toLowerCase())) return null
    const provider = providerNamed(answer, offered)
    if (provider && offered.includes(provider)) {
      emitNervesEvent({ component: "daemon", event: "daemon.hatch_provider_picked", message: "a provider was picked for a new agent", meta: { provider } })
      return provider
    }
    if (answer.trim()) say(`"${answer.trim()}" isn't one of these. Type a number from the list, or a name such as ${PROVIDER_NAMES[offered[0]!][0]}.`)
  }
}

/** Asks until `problem` finds nothing wrong with the answer; null when the person leaves with q. */
export async function askUntil(
  ask: (question: string) => Promise<string>,
  say: (text: string) => void,
  question: string,
  problem: (answer: string) => string | null,
): Promise<string | null> {
  while (true) {
    const answer = (await ask(question)).trim()
    if (["q", "quit", "cancel"].includes(answer.toLowerCase())) return null
    const wrong = problem(answer)
    if (!wrong) return answer
    say(`${wrong} Try again, or type q to leave.`)
  }
}

/** `text` with the `ouro` commands it suggests given as `ouro` runs here. "`…` there" and "`…` on each of them" are for another computer. */
export function commandsHere(text: string, ouro: string): string {
  return text.replace(/(^|[`\s(])ouro (?=(?:approvals|auth|backup|cancel|chat|clone|connect|connect-messages|doctor|git|hatch|logs|models|repair|restart|senses|status|stop|up|update|use|vault)(?![\w-]))(?![^`\n]*` (?:there|on)\b)/gm, (_whole, before: string) => `${before}${ouro} `)
}
