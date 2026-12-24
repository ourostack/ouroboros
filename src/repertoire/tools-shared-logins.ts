import type { ToolDefinition } from "./tools-base"
import { withCode } from "./tool-error-code"
import type { NativeVaultReaderDeps } from "./bitwarden-native"
import { getAgentName } from "../heart/identity"
import { emitNervesEvent } from "../nerves/runtime"
import { SHARED_LOGIN_ERRORS } from "../heart/daemon/cli-commands/cards"
import { SharedLoginsNotSetUpError, findSharedLogin, aboutShared, listSharedLogins, sharedLabel } from "./shared-logins"

function sharingHint(account: string): string {
  return `Nothing is shared with ${account} yet. A person shares a login, card or identity by moving it from their Bitwarden into a collection of an organization ${account} belongs to.`
}

type SharedLoginFailure = "shared-logins-not-set-up" | "shared-login-not-found" | "shared-login-ambiguous" | "shared-logins-read-failed"

/**
 * What `shared_login` answers, here and through `ouro vault shared-login`, which the v2 tool runs:
 * the list for a blank `login`, else that one item with its password or fields. `code` marks a failure.
 */
export async function readSharedLogin(agentName: string, login: string, deps?: NativeVaultReaderDeps): Promise<{ text: string; code?: SharedLoginFailure }> {
  const query = login.trim()
  emitNervesEvent({
    component: "repertoire",
    event: "repertoire.shared_login_tool_call",
    message: "shared_login invoked",
    meta: { tool: "shared_login", agentName, lookup: query.length > 0 },
  })
  try {
    if (!query) {
      const { account, organizations, items } = await listSharedLogins(agentName, deps)
      const next = items.length === 0 ? sharingHint(account) : "Ask again with an item's name, or a login's host, to get its password or fields."
      return { text: JSON.stringify({ account, organizations, items, next }, null, 2) }
    }
    const { account, login: found, candidates } = await findSharedLogin(agentName, query, deps)
    if (found) return { text: JSON.stringify(found, null, 2) }
    if (candidates.length > 1) {
      return { text: `${candidates.length} shared items match "${query}": ${candidates.map((c) => JSON.stringify(sharedLabel(c))).join(", ")}. Ask again with one exact name; if two are the same, ask the person to rename one, since only they can sign in to their Bitwarden.`, code: "shared-login-ambiguous" }
    }
    const { items } = await listSharedLogins(agentName, deps)
    if (items.length === 0) return { text: `No shared item matches "${query}". ${sharingHint(account)}`, code: "shared-login-not-found" }
    const shared = items.map((item) => {
      const about = item.hosts?.join(", ") || aboutShared(item)
      return JSON.stringify(item.name) + (about ? ` (${about})` : "")
    }).join(", ")
    return { text: `No shared item matches "${query}". Shared with ${account}: ${shared}. If the one you need isn't there, ask the person to share it: only they can sign in to their Bitwarden.`, code: "shared-login-not-found" }
  } catch (err) {
    if (err instanceof SharedLoginsNotSetUpError) return { text: err.message, code: "shared-logins-not-set-up" }
    return { text: `Shared logins couldn't be read: ${err instanceof Error ? err.message : String(err)}`, code: "shared-logins-read-failed" }
  }
}

export const sharedLoginToolDefinitions: ToolDefinition[] = [
  {
    tool: {
      type: "function",
      function: {
        name: "shared_login",
        description:
          "Read a login, payment card or identity (name, address) a person shared with you from their Bitwarden. Leave login out to list what is shared, without secrets. Give login (an item name, or a login's host such as 'github.com') to get that one: a login with its password, to sign in to that site as them; a card with its number, expiry and code, to pay only for what its person asked you to buy; an identity with its fields. Read-only; shared items can't be changed here. Don't repeat a password, card or ID number in a message, note or file.",
        parameters: {
          type: "object",
          properties: {
            login: {
              type: "string",
              description: "Optional name of a login, card or identity, or a login's site host (e.g. 'npmjs.com' or 'https://github.com/login'). Omit to list everything shared.",
            },
          },
        },
      },
    },
    handler: async (args) => {
      const { text, code } = await readSharedLogin(getAgentName(), typeof args.login === "string" ? args.login : "")
      return code ? withCode(text, code) : text
    },
    summaryKeys: ["login"],
    riskProfile: { mutates: "none", risk: "low", reason: "reads logins, cards and identities shared with the agent; changes nothing" },
    ax: { id: "tool:shared_login", group: "turn-vault", when: "Pick this to sign in to a site with an account a person shared with you, such as their GitHub or npm, to pay with a card or fill in an address they shared, or to see what they shared.", effect: "read", idempotent: true, errors: [
      { code: "guardrail-blocked", means: "The trust guardrail stopped the call: only the agent's family may read what people share.", fix: "Don't retry here; tell the person this needs a family member, or another conversation." },
      ...SHARED_LOGIN_ERRORS,
    ] },
  },
]
