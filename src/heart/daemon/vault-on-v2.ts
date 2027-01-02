// `ouro vault ...` for an agent that runs on ouro-v2, which opens the agent's vault itself.
import { emitNervesEvent } from "../../nerves/runtime"
import type { V2_VAULT_COMMANDS } from "./cli-commands/v2"
import { isSensitiveRuntimeConfigKey } from "./cli-exec"
import type { OuroCliDeps, VaultCliCommand } from "./cli-types"
import { runV2Command } from "./v2-daemon"
import { v2Runner } from "./v2-lifecycle"

type Line = [name: (typeof V2_VAULT_COMMANDS)[number], flags: Record<string, string | readonly string[] | true | undefined>, input?: string]

/** What ouro-v2 is asked, or null for a command it doesn't do. The Porkbun commands stay with the DNS setup they are for. */
function lineFor(command: VaultCliCommand): Line | null {
  switch (command.kind) {
    case "vault.status": return ["vault status", { store: command.store }]
    case "vault.config.status": return ["vault config status", { scope: command.scope }]
    case "vault.item.list": return ["vault item list", { prefix: command.prefix }]
    case "vault.item.status": return command.compatibilityAlias ? null : ["vault item status", { item: command.item }]
    case "vault.item.get": return ["vault item get", { item: command.item, "secret-field": command.secretField }]
    case "vault.item.set": return command.compatibilityAlias ? null : ["vault item set", {
      item: command.item, template: command.template, "secret-field": command.secretFields, "secret-stdin": command.secretStdin || undefined, "public-field": command.publicFields, note: command.note,
    }]
    case "vault.config.set": {
      // A name without a dot is one the agent's product knows, and ouro-v2 has no products.
      if (!command.key.includes(".")) return null
      const flags = { key: command.key, scope: command.scope }
      if (command.value === undefined) return ["vault config set", { ...flags, "value-file": command.valueFile }]
      // ouro-v2 takes no secret as an argument, where every process on the machine can read it.
      return isSensitiveRuntimeConfigKey(command.key)
        ? ["vault config set", { ...flags, "value-file": "/dev/stdin" }, command.value]
        : ["vault config set", { ...flags, value: command.value }]
    }
    default: return null
  }
}

/** Whether the ouro-v2 here has the command: an older one doesn't, and `ouro` then does it itself. */
async function hasCommand(name: string, deps: OuroCliDeps): Promise<boolean> {
  const help = await v2Runner(deps)(["help", ...name.split(" "), "--json"])
  if (help?.exitCode !== 0) return false
  try {
    return (JSON.parse(help.stdout) as { name?: unknown }).name === name
  } catch {
    return false
  }
}

/** Has ouro-v2 run `command` on the agent in `bundleRoot`, in this terminal. False when it can't, so `ouro` has to. */
export async function vaultOnV2(command: VaultCliCommand, bundleRoot: string, deps: OuroCliDeps): Promise<boolean> {
  const line = lineFor(command)
  if (!line || !await hasCommand(line[0], deps)) return false
  const [name, flags, input] = line
  // Joined with "=", because a value may itself start with a dash.
  const given = Object.entries(flags).flatMap(([flag, value]) => (value === undefined ? [] : value === true ? [`--${flag}`] : [value].flat().map((one) => `--${flag}=${one}`)))
  emitNervesEvent({ component: "daemon", event: "daemon.vault_command_on_v2", message: "handed a vault command to ouro-v2", meta: { command: name } })
  /* v8 ignore next -- production default: tests stand in for ouro-v2 @preserve */
  const exitCode = await (deps.runV2Command ?? runV2Command)(name, [...name.split(" "), ...given, "--bundle", bundleRoot], ...(input === undefined ? [] : [{ input }]))
  if (exitCode === null) return false
  if (exitCode !== 0) deps.setExitCode?.(exitCode)
  return true
}
