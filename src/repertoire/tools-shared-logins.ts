import { withCode, type ToolDefinition } from "./tools-base"
import { getAgentName } from "../heart/identity"
import { emitNervesEvent } from "../nerves/runtime"
import { SharedLoginsNotSetUpError, findSharedLogin, listSharedLogins } from "./shared-logins"

function sharingHint(account: string): string {
  return `Nothing is shared with ${account} yet. A person shares a login by moving it from their Bitwarden into a collection of an organization ${account} belongs to.`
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
      const agentName = getAgentName()
      const query = typeof args.login === "string" ? args.login.trim() : ""
      emitNervesEvent({
        component: "repertoire",
        event: "repertoire.shared_login_tool_call",
        message: "shared_login invoked",
        meta: { tool: "shared_login", agentName, lookup: query.length > 0 },
      })
      try {
        if (!query) {
          const { account, logins } = await listSharedLogins(agentName)
          if (logins.length === 0) return sharingHint(account)
          return JSON.stringify({ account, logins, next: "Call shared_login with a login's name or host to get its password." }, null, 2)
        }
        const { account, login, candidates } = await findSharedLogin(agentName, query)
        if (login) return JSON.stringify(login, null, 2)
        if (candidates.length > 1) {
          return withCode(`${candidates.length} shared logins match "${query}": ${candidates.map((c) => JSON.stringify(c.name)).join(", ")}. Call shared_login again with one exact name.`, "shared-login-ambiguous")
        }
        const { logins } = await listSharedLogins(agentName)
        if (logins.length === 0) return withCode(`No shared login matches "${query}". ${sharingHint(account)}`, "shared-login-not-found")
        const shared = logins.map((l) => `${JSON.stringify(l.name)}${l.hosts.length > 0 ? ` (${l.hosts.join(", ")})` : ""}`).join(", ")
        return withCode(`No shared login matches "${query}". Shared with ${account}: ${shared}. If the one you need isn't there, ask the person to share it.`, "shared-login-not-found")
      } catch (err) {
        if (err instanceof SharedLoginsNotSetUpError) return withCode(err.message, "shared-logins-not-set-up")
        return withCode(`Shared logins couldn't be read: ${err instanceof Error ? err.message : String(err)}`, "shared-logins-read-failed")
      }
    },
    summaryKeys: ["login"],
    riskProfile: { mutates: "none", risk: "low", reason: "reads logins shared with the agent; changes nothing" },
    ax: { id: "tool:shared_login", group: "turn-vault", when: "Pick this when you must sign in to a site with an account a person shared with you, such as their GitHub or npm, or to see which logins they shared.", effect: "read", idempotent: true, errors: [
      { code: "guardrail-blocked", means: "The trust guardrail stopped the call: only the agent's family may read shared logins.", fix: "Don't retry here; tell the person this needs a family member, or another conversation." },
      { code: "shared-logins-not-set-up", means: "The agent's vault lacks the items that name its own Bitwarden account; the text names which.", fix: "Save the items the text names with credential_store if you hold their values; otherwise ask the person for the account's email, master password and API key." },
      { code: "shared-login-not-found", means: "No shared login has that name or host; the text lists what is shared.", fix: "Retry with a name or host from the list, or ask the person to share the login you need." },
      { code: "shared-login-ambiguous", means: "Several shared logins match that host; the text names them.", fix: "Call shared_login again with one exact name from the text." },
      { code: "shared-logins-read-failed", means: "The agent's Bitwarden account couldn't be read; the text gives the reason, such as a rejected API key or master password.", fix: "Retry once if it was a network error; if a saved secret was rejected, check the ops/bitwarden items with credential_get and ask the person for the current value." },
    ] },
  },
]
