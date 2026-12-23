// The ouro commands ouro-v2 does: ouro picks the agent and its bundle, and ouro-v2 reads the flags, prints and exits.
// v2-commands.test.ts checks each one against ouro-v2's own table (engine/crates/ouro-cli/src/lib.rs).
import type { CliCommandDeclaration, CliErrorCard } from "../cli-manifest"
import { needsSubcommand, unknownFlag } from "./cards"

function v2Errors(name: string): CliErrorCard[] {
  return [
    { code: "no-agent", means: `ouro ${name} found no agent to read: none here runs on ouro-v2, or none has the name you gave; the text says which.`, fix: "Name an agent the text lists with --agent <name>." },
    { code: "which-agent", means: `Several agents here run on ouro-v2 and ouro ${name} can't ask which one from a script.`, fix: `Name it: ouro ${name} --agent <name>.` },
    { code: "needs-v2", means: `ouro ${name} reads what ouro-v2 keeps, and the agent you named runs on v1.`, fix: "Name an agent that runs on ouro-v2; the text lists the ones here." },
    v2Missing(name),
  ]
}

function v2Missing(name: string): CliErrorCard {
  return { code: "v2-missing", means: `ouro ${name} is done by the ouro-v2 program, which isn't on PATH or in ~/.local/bin.`, fix: "Install ouro-v2 from the address in the text, then run the command again." }
}

export const V2_COMMANDS: readonly CliCommandDeclaration[] = [
  { name: "sessions", v2: "agent", effect: "private", readOnly: true, summary: "List an agent's saved conversations, or show one's messages.", example: "sessions --limit 5", ax: { id: "cli:sessions", group: "friends", effect: "read", when: "Read back what was said in an ouro-v2 agent's conversations: list them, then --show one or print a single --message whole.", errors: v2Errors("sessions") } },
  { name: "obligations", v2: "agent", effect: "private", readOnly: true, summary: "List the promises an agent made.", example: "obligations --status all", ax: { id: "cli:obligations", group: "mind", effect: "read", when: "Check what an ouro-v2 agent still owes people, or what it promised one --friend and already closed.", errors: v2Errors("obligations") } },
  { name: "memory search", v2: "agent", effect: "private", readOnly: true, summary: "Search what an agent remembers.", example: "memory search coffee order", ax: { id: "cli:memory search", group: "mind", effect: "read", when: "Find what an ouro-v2 agent remembers about some words, as its own recall_memory tool would.", errors: v2Errors("memory search") } },
  { name: "ax usage", v2: "agent", effect: "private", readOnly: true, summary: "Show how an agent used its tools and commands.", example: "ax usage --days 7", ax: { id: "cli:ax usage", group: "diagnostics", effect: "read", when: "See which tools, commands and skills an ouro-v2 agent uses, retries or leaves unused, counted over some days.", errors: v2Errors("ax usage") } },
  { name: "bundle inspect", v2: "agent", effect: "private", readOnly: true, summary: "Show what an agent's bundle holds.", example: "bundle inspect", ax: { id: "cli:bundle inspect", group: "diagnostics", effect: "read", when: "Check how ouro-v2 reads one agent's bundle: its lanes and models, senses, habits, skills and plugins.", errors: v2Errors("bundle inspect") } },
  { name: "backup list", v2: "agent", effect: "private", readOnly: true, summary: "List an agent's backups.", example: "backup list", ax: { id: "cli:backup list", group: "diagnostics", effect: "read", when: "Find an ouro-v2 agent's database backups, newest first, with their dates and sizes.", errors: v2Errors("backup list") } },
  { name: "backup verify", v2: "agent-if-one", effect: "private", readOnly: true, summary: "Check that a backup is sound.", example: "backup verify ouro.db", ax: { id: "cli:backup verify", group: "diagnostics", effect: "read", when: "Confirm one ouro-v2 backup file is intact before you rely on it or restore from it.", errors: v2Errors("backup verify").filter((error) => error.code !== "which-agent") } },
  { name: "memory", effect: "private", readOnly: true, summary: "The commands for what an agent remembers.", ax: { id: "cli:memory", group: "mind", effect: "read", when: "Names the memory helper; today only search, which finds what an ouro-v2 agent remembers about some words.", errors: [needsSubcommand("memory", "search"), unknownFlag("memory")] } },
  { name: "ax", effect: "private", readOnly: true, summary: "The commands for how an agent works with its tools.", ax: { id: "cli:ax", group: "diagnostics", effect: "read", when: "Names the agent-experience helper; today only usage, which counts what an ouro-v2 agent used.", errors: [needsSubcommand("ax", "usage"), unknownFlag("ax")] } },
  { name: "bundle", effect: "private", readOnly: true, summary: "The commands for an agent's bundle.", ax: { id: "cli:bundle", group: "diagnostics", effect: "read", when: "Names the bundle helper; today only inspect, which shows how ouro-v2 reads one agent's bundle.", errors: [needsSubcommand("bundle", "inspect"), unknownFlag("bundle")] } },
  { name: "backup", effect: "private", readOnly: true, summary: "The commands for an agent's backups.", ax: { id: "cli:backup", group: "diagnostics", effect: "read", when: "Names the two ways to look at an ouro-v2 agent's backups: list finds them, verify checks one.", errors: [needsSubcommand("backup", "list, verify"), unknownFlag("backup")] } },
]
