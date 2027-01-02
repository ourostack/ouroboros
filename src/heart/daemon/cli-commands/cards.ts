// The error cards many ouro commands share in kind, each written for the one command it sits on, so an agent reads
// that command's own fix. Where each code is raised: `usage`, `no-agent` and `which-agent` in cli-exec, the flag
// refusals in cli-gate, `daemon-down` at cli-exec's daemonDown, the shared-login codes in
// cli-exec's executeVaultSharedLogin. A failure prints its code as its last stderr line.
import type { CliErrorCard } from "../cli-manifest"

/** The flag gate's refusal of a flag this command doesn't take. */
export function unknownFlag(name: string): CliErrorCard {
  return {
    code: "unknown-flag",
    means: `ouro ${name} got a flag no ouro command takes; the refusal suggests the nearest known flag, which may belong to another command.`,
    fix: `Read ouro ${name} --help for the flags this command takes, then retry with one of those.`,
  }
}

/** The name given isn't an agent here, or none was given and the shell couldn't pick one: none on this machine, or several and no prompt. */
export function agentErrors(name: string): CliErrorCard[] {
  return [
    {
      code: "no-agent",
      means: `No agent on this machine has the name given to ouro ${name}, or there is no agent here at all; the text lists the ones that are here.`,
      fix: "Run it again with one of the names in the text. If it lists none, hatch or clone an agent first.",
    },
    {
      code: "which-agent",
      means: `Several agents are on this machine and ouro ${name} can't ask which one from a script.`,
      fix: `Name it: ouro ${name} --agent <name>.`,
    },
  ]
}

/** `ouro <name> --agent` named an agent that isn't on this machine. */
export function unknownAgent(name: string): CliErrorCard {
  return {
    code: "no-agent",
    means: `No agent on this machine has the name given to ouro ${name}; the text lists the ones that are here.`,
    fix: "Run it again with one of the names in the text.",
  }
}

/** The parser refused the words: a required flag or value is missing or malformed. */
export function usageError(name: string, needs: string, fix: string): CliErrorCard {
  return { code: "usage", means: `ouro ${name} ${needs}`, fix }
}

/** The command needs the running daemon and it isn't up. */
export function daemonDown(name: string): CliErrorCard {
  return {
    code: "daemon-down",
    means: `ouro ${name} asks the daemon, and the daemon isn't running on this machine.`,
    fix: `Start it with ouro up, then run ouro ${name} again.`,
  }
}

/** The command uses only what v1 keeps, and the agent runs on ouro-v2: `run` is what to use instead, or a message to it. */
export function runsOnV2(name: string, run?: string): CliErrorCard {
  return {
    code: "runs-on-v2",
    means: `The agent runs on ouro-v2, which doesn't use what ouro ${name} works on.`,
    fix: run ? `Run ouro ${run} --agent <name>.` : 'Ask the agent: ouro msg --to <name> "<message>" --why "<who asked you, and what they said>".',
  }
}

/** ouro-v2 does this for the agent, and isn't installed. */
export function v2Missing(name: string): CliErrorCard {
  return { code: "v2-missing", means: `ouro ${name} is done by the ouro-v2 program, which isn't on PATH or in ~/.local/bin.`, fix: "Run ouro update, which installs it, or follow the address in the text. Then run the command again." }
}

/** Reaching an agent's MCP servers: which agent wasn't clear, or it is on ouro-v2 and that isn't installed. */
export function agentOrV2Errors(name: string): CliErrorCard[] {
  return [...agentErrors(name), v2Missing(name)]
}

/** What only ouro-v2 does was asked of an agent on v1. */
export function needsV2(name: string): CliErrorCard {
  return { code: "needs-v2", means: `ouro ${name} works on ouro-v2 agents, and the agent you named runs on v1.`, fix: "Name an agent that runs on ouro-v2, or run the v1 command when the text gives one." }
}

/** A flag ouro-v2 has no match for, given for an agent that runs there. */
export function v1OnlyFlag(name: string): CliErrorCard {
  return { code: "v1-only-flag", means: `The agent runs on ouro-v2, whose ${name} can't do what the flag named in the text asks.`, fix: `Run ouro ${name} --agent <name> without that flag.` }
}

/** A group's own words, which only print its usage: the subcommand is missing or unknown. */
export function needsSubcommand(name: string, subcommands: string): CliErrorCard {
  return {
    code: "usage",
    means: `ouro ${name} on its own runs nothing; it needs one of its subcommands: ${subcommands}.`,
    fix: `Pick the subcommand for the job and run ouro ${name} <subcommand> --help for its flags.`,
  }
}

/** The command prompts the person (often for a hidden secret), and this shell has no terminal. */
export function needsTerminal(name: string, fix: string): CliErrorCard {
  return {
    code: "needs-terminal",
    means: `ouro ${name} has to ask the person at a prompt, and this shell has no interactive terminal.`,
    fix,
  }
}

/** The gate's refusal of a command other people see when no `--why` is given. */
export function needsWhy(name: string, reaches: string): CliErrorCard {
  return {
    code: "needs-why",
    means: `ouro ${name} ${reaches}, so the gate wants a one-line reason it can record.`,
    fix: `Add --why "<reason>" saying why, then run it again.`,
  }
}

/** The computer's keychain refused to keep or give back the vault unlock secret. */
export function keychainRefused(name: string): CliErrorCard {
  return {
    code: "keychain-refused",
    means: `ouro ${name} got as far as this computer's keychain, which refused it; the message says what blocked it and why.`,
    fix: "Run ouro vault unlock in a terminal on this computer, outside any sandbox, with its owner logged in. A vault this command just made is already there.",
  }
}

/** What can go wrong reading a shared login, card or identity, for the cards of both doors to it. */
export const SHARED_LOGIN_ERRORS = [
  { code: "shared-logins-not-set-up", means: "The agent's vault lacks the items that name its own Bitwarden account; the text names which.", fix: "Save the items the text names with credential_store if you hold their values and have that tool; otherwise ask the person to add them to your vault." },
  { code: "shared-login-not-found", means: "No shared login, card or identity has that name, and no login that host; the text lists what is shared.", fix: "Retry with a name or host from the list, or ask the person to share the one you need." },
  { code: "shared-login-ambiguous", means: "Several shared items match that name or host; the text names them.", fix: "Ask again with one exact name from the text; if two are the same, ask the person to rename one." },
  { code: "shared-logins-read-failed", means: "Bitwarden refused the agent's account or didn't answer; the text gives its answer, such as a rejected API key or master password.", fix: "Retry once if it was a network error; if a saved secret was rejected, ask the person for the current value of the ops/bitwarden item it names." },
]
