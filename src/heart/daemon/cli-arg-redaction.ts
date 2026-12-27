import { emitNervesEvent } from "../../nerves/runtime"

/** Flags whose next argument is a value the caller may consider secret. */
const VALUE_FLAGS = new Set(["--value", "--secret", "--password", "--token", "--message"])
const MESSAGE_VALUE_FLAGS = new Set([...VALUE_FLAGS, "--from", "--why", "--why-file"])

/**
 * A command line that is safe to log: the argument after a value flag, and the value in
 * `--flag=value`, is replaced. `ouro vault config set --value <secret>` is a supported way to
 * store a credential, and the daemon log is not a place for it. What someone searches an agent's memory for is
 * private too, so everything after `memory` but the subcommand's name goes, and so does what it is told with `--message`
 * and what `friction add` records.
 */
export function redactCliArgs(args: readonly string[]): string[] {
  let redacted = 0
  // Entry logging runs before validation, even for rejected and previewed messages.
  const valueFlags = args.includes("msg") || args.includes("run-turn") ? MESSAGE_VALUE_FLAGS : VALUE_FLAGS
  const memory = args.indexOf("memory")
  const friction = args.indexOf("friction")
  const safe = args.map((arg, index) => {
    const [flag] = arg.split("=", 1)
    // --secret-stdin takes no value, but don't log one supplied by mistake.
    const previous = args[index - 1]
    const afterFlag = previous !== undefined && (valueFlags.has(previous) || (previous === "--secret-stdin" && !arg.startsWith("--")))
    const inline = arg.includes("=") && (valueFlags.has(flag!) || flag === "--secret-stdin")
    const searched = memory !== -1 && index > memory && arg !== "search"
    const recorded = friction !== -1 && index > friction && arg !== "add"
    if (afterFlag || inline || searched || recorded) redacted += 1
    return afterFlag || searched || recorded ? "[redacted]" : inline ? `${flag}=[redacted]` : arg
  })
  if (redacted > 0) {
    emitNervesEvent({ component: "daemon", event: "daemon.cli_args_redacted", message: "kept command-line values out of the log", meta: { redacted } })
  }
  return safe
}
