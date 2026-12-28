// What a new person is asked and told while they set up their first agent.
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { emitNervesEvent } from "../../nerves/runtime"
import { PROVIDER_CREDENTIALS, type AgentProvider } from "../identity"

/** The providers this CLI and ouro-v2 share (provider_settings in engine/crates/ouro-daemon/src/providers.rs). */
export const V2_PROVIDERS: AgentProvider[] = ["anthropic", "openai-codex", "github-copilot", "minimax"]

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

export interface OuroCommandLookup {
  homeDir?: string
  searchPath?: string
  platform?: NodeJS.Platform
}

/**
 * How to run `ouro` in the terminal the person is in. A first `npx ouro.bot` adds ouro to the shell's profile, which only
 * new terminals read, so until then its commands need the whole path.
 */
export function ouroHere(lookup: OuroCommandLookup = {}): string {
  const { homeDir = os.homedir(), searchPath = process.env.PATH ?? "", platform = process.platform } = lookup
  const file = platform === "win32" ? "ouro.cmd" : "ouro"
  const installed = path.join(homeDir, ".ouro-cli", "bin", file)
  // npx and npm put node_modules/.bin on the PATH of what they run, and the person's own terminal doesn't have it.
  const dirs = searchPath.split(path.delimiter).filter((dir) => dir && !/[\\/]node_modules[\\/]\.bin[\\/]?$/.test(dir))
  if (!fs.existsSync(installed) || dirs.some((dir) => fs.existsSync(path.join(dir, file)))) return "ouro"
  return platform === "win32" ? `"${installed}"` : "~/.ouro-cli/bin/ouro"
}
