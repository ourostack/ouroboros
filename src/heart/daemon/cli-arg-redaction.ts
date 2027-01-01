import { emitNervesEvent } from "../../nerves/runtime"

/** Flags whose next argument is a value the caller may consider secret. */
const VALUE_FLAGS = new Set(["--value", "--secret", "--password", "--token", "--message"])
const MESSAGE_VALUE_FLAGS = new Set([...VALUE_FLAGS, "--from", "--why", "--why-file"])

// On a line for the vault, a secret can sit anywhere: after a misspelt flag, joined to one, or before the command.
// So only what is listed here is shown. This runs before anything else loads, so it keeps its own short lists.
const SHOWN_WORDS = new Set(["help", "memory", "search", "friction", "add", "msg", "run-turn", "vault", "create", "replace", "recover", "unlock", "escrow", "status", "config", "set", "get", "list", "item", "ops", "porkbun", "copies-key", "share", "shared-login", "provider-credential", "a2a-key"])
const VAULT_NAME_FLAGS = new Set(["--agent", "--item", "--secret-field", "--key", "--scope", "--prefix", "--template"])
const VAULT_FLAGS = new Set([...VAULT_NAME_FLAGS, ...MESSAGE_VALUE_FLAGS, "--value-file", "--secret-stdin", "--secret-file", "--public-field", "--note", "--account", "--email", "--server", "--store", "--from-escrow", "--generate-unlock-secret", "--save-from", "--did", "--new", "--website", "--name", "--json", "--help"])

/** Whether a line is for the vault, or looks like one with the command misspelt. */
export const mayHoldVaultSecret = (args: readonly string[]): boolean =>
  args.some((arg, index) => arg === "vault" || (arg === "item" && args[index + 1] === "set") || /^-+sec(?!ret(=|$))/i.test(arg) || /^-+[a-z-]*stdi?n/i.test(arg))

function showVaultArg(arg: string, previous: string | undefined): string {
  if (VAULT_FLAGS.has(arg)) return arg
  if (previous !== undefined && VAULT_NAME_FLAGS.has(previous) && !/^-|=/.test(arg)) return arg
  if (SHOWN_WORDS.has(arg)) return arg
  const flag = arg.split("=", 1)[0]!
  return VAULT_FLAGS.has(flag) ? `${flag}=[redacted]` : "[redacted]"
}

/**
 * A command line that is safe to log: the argument after a value flag, and the value in
 * `--flag=value`, is replaced. `ouro vault config set --value <secret>` is a supported way to
 * store a credential, and the daemon log is not a place for it. What someone searches an agent's memory for is
 * private too, so everything after `memory` but the subcommand's name goes, and so does what it is told with `--message`
 * and what `friction add` records.
 */
export function redactCliArgs(args: readonly string[]): string[] {
  const safe = showableCliArgs(args)
  const redacted = safe.filter((arg, index) => arg !== args[index]).length
  if (redacted > 0) {
    emitNervesEvent({ component: "daemon", event: "daemon.cli_args_redacted", message: "kept command-line values out of the log", meta: { redacted } })
  }
  return safe
}

/** `text` with the password or token left out of each web address in it, such as a git remote's. */
export function withoutSignIn(text: string): string {
  return text.replace(/(\bhttps?:\/\/)[^\s/'"`]*@/gi, "$1")
}

/** The same safe command line, for an error that repeats what was typed. */
export function showableCliArgs(args: readonly string[]): string[] {
  const vault = mayHoldVaultSecret(args)
  // Entry logging runs before validation, even for rejected and previewed messages.
  const valueFlags = args.includes("msg") || args.includes("run-turn") ? MESSAGE_VALUE_FLAGS : VALUE_FLAGS
  const memory = args.indexOf("memory")
  const friction = args.indexOf("friction")
  return args.map((arg, index) => {
    const [flag] = arg.split("=", 1)
    const afterFlag = index > 0 && valueFlags.has(args[index - 1]!)
    const inline = arg.includes("=") && valueFlags.has(flag!)
    const searched = memory !== -1 && index > memory && arg !== "search"
    const recorded = friction !== -1 && index > friction && arg !== "add"
    if (afterFlag || searched || recorded) return "[redacted]"
    if (inline) return `${flag}=[redacted]`
    return withoutSignIn(vault ? showVaultArg(arg, args[index - 1]) : arg)
  })
}
