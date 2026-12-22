import type { ToolDefinition } from "./tools-base"
import { withCode } from "./tool-error-code"
import { getAgentName } from "../heart/identity"
import { emitNervesEvent } from "../nerves/runtime"
import { SHARED_LOGIN_ERRORS } from "../heart/daemon/cli-commands/cards"
import { SharedLoginsNotSetUpError, findSharedLogin, listSharedLogins, loginLabel } from "./shared-logins"

function sharingHint(account: string): string {
  return `Nothing is shared with ${account} yet. A person shares a login by moving it from their Bitwarden into a collection of an organization ${account} belongs to.`
}

type SharedLoginFailure = "shared-logins-not-set-up" | "shared-login-not-found" | "shared-login-ambiguous" | "shared-logins-read-failed"

/**
 * What `shared_login` answers, here and through `ouro vault shared-login`, which the v2 tool runs:
 * the list for a blank `login`, else that one login with its password. `code` marks a failure.
 */
export async function readSharedLogin(agentName: string, login: string): Promise<{ text: string; code?: SharedLoginFailure }> {
  const query = login.trim()
  emitNervesEvent({
    component: "repertoire",
    event: "repertoire.shared_login_tool_call",
    message: "shared_login invoked",
    meta: { tool: "shared_login", agentName, lookup: query.length > 0 },
  })
  try {
    if (!query) {
      const { account, organizations, logins } = await listSharedLogins(agentName)
      const next = logins.length === 0 ? sharingHint(account) : "Ask again with a login's name or host to get its password."
      return { text: JSON.stringify({ account, organizations, logins, next }, null, 2) }
    }
    const { account, login: found, candidates } = await findSharedLogin(agentName, query)
    if (found) return { text: JSON.stringify(found, null, 2) }
    if (candidates.length > 1) {
      return { text: `${candidates.length} shared logins match "${query}": ${candidates.map((c) => JSON.stringify(loginLabel(c))).join(", ")}. Ask again with one exact name.`, code: "shared-login-ambiguous" }
    }
    const { logins } = await listSharedLogins(agentName)
    if (logins.length === 0) return { text: `No shared login matches "${query}". ${sharingHint(account)}`, code: "shared-login-not-found" }
    const shared = logins.map((l) => `${JSON.stringify(l.name)}${l.hosts.length > 0 ? ` (${l.hosts.join(", ")})` : ""}`).join(", ")
    return { text: `No shared login matches "${query}". Shared with ${account}: ${shared}. If the one you need isn't there, ask the person to share it.`, code: "shared-login-not-found" }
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
          "Read a login a person shared with you from their Bitwarden, to sign in to that site as them. Leave login out to list what is shared (names, hosts and usernames, no passwords). Give login (an item name or a host such as 'github.com') to get that one login with its password. Read-only; shared logins can't be changed here. Use the password only to sign in: don't repeat it in a message, note or file.",
        parameters: {
          type: "object",
          properties: {
            login: {
              type: "string",
              description: "Optional item name or site host (e.g. 'npmjs.com' or 'https://github.com/login'). Omit to list every shared login.",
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
    riskProfile: { mutates: "none", risk: "low", reason: "reads logins shared with the agent; changes nothing" },
    ax: { id: "tool:shared_login", group: "turn-vault", when: "Pick this to sign in to a site with an account a person shared with you, such as their GitHub or npm, or to see which logins they shared.", effect: "read", idempotent: true, errors: [
      { code: "guardrail-blocked", means: "The trust guardrail stopped the call: only the agent's family may read shared logins.", fix: "Don't retry here; tell the person this needs a family member, or another conversation." },
      ...SHARED_LOGIN_ERRORS,
    ] },
  },
]
