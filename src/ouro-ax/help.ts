export { commandManifest, DEFAULT_WIDTH, definitionLines, flagLines, groupJson, helpJson, renderCommand, renderGroup, renderOverview, wrap };
export type { CommandManifest, OverviewOptions };

// The export list comes first because the shadcn CLI drops comments before a file's
// first statement, which would take the JSDoc below with it.

import { argUsage, BUILTIN_FLAGS, flagsOf, flagUsage, groupCommands, inputSchema, invocation, usageOf, type Cli, type CommandDef, type JsonSchema } from "./ax-command.ts";
import { agentKindWords, DRY_RUN_FLAG, WHY_FLAG } from "./effects.ts";
import { shellWord } from "./problem.ts";
import { voiceLines } from "./voice.ts";

/**
 * Help from the definitions: a one-screen overview under the two effect headings, each command's details, and the same
 * as JSON (`help --json`), which an agent parses instead of scraping text. Every line is wrapped to `width` columns.
 *
 * @claim "a one-screen overview under the two effect headings" registry/ouro/ax/help.test.mts verify:testExists(registry/ouro/ax/help.test.mts::the overview is the two headings, one line per command, and the exit codes)
 * @claim "Every line is wrapped" registry/ouro/ax/help.test.mts verify:testExists(registry/ouro/ax/help.test.mts::a command's help is generated from its definition, and an others command says so first)
 */
const DEFAULT_WIDTH = 100;

/**
 * Wraps text to `width` columns, every line indented; a word longer than a line stays whole.
 *
 * @claim "every line indented" registry/ouro/ax/help.test.mts verify:testExists(registry/ouro/ax/help.test.mts::wrap keeps long words whole and indents every line)
 */
function wrap(text: string, indent: number, first: number = indent, width: number = DEFAULT_WIDTH): [...string[], string] {
  const lines: string[] = [];
  let line = " ".repeat(first);
  let empty = true;
  for (const word of text.split(/\s+/).filter(Boolean)) {
    if (!empty && line.length + 1 + word.length > width) {
      lines.push(line);
      line = " ".repeat(indent);
      empty = true;
    }
    line += (empty ? "" : " ") + word;
    empty = false;
  }
  return [...lines, line];
}

interface OverviewOptions {
  width?: number;
  /** Added after the "others" heading, such as " (the reason is logged)". */
  othersNote?: string;
  /** Lines after the command lists; defaults to where details are, --json and the exit codes. */
  footer?: readonly string[];
}

const listed = (cli: Cli) => cli.commands.filter((c) => !c.hidden && c !== cli.defaultCommand);

/**
 * Commands of one effect, one per row. A multi-word command ("draft set") shows under its first word once when the CLI
 * gives that word a group summary, and by its whole name otherwise, so no row names a command that does not exist.
 *
 * @claim "by its whole name otherwise" registry/ouro/ax/help.test.mts verify:testExists(registry/ouro/ax/help.test.mts::a multi-word command with no group summary is listed by its whole name, never as its first word)
 */
function rows(cli: Cli, effect: "private" | "others"): { name: string; summary: string }[] {
  const out: { name: string; summary: string }[] = [];
  for (const c of listed(cli).filter((x) => x.effect === effect)) {
    const head = c.name.split(" ")[0]!;
    const group = cli.groups[head];
    const name = group === undefined ? c.name : head;
    if (out.some((r) => r.name === name)) continue;
    out.push({ name, summary: group ?? c.summary });
  }
  return out;
}

/** Prints a row as its name, then its summary in a column that starts after the longest name and wraps under itself. */
function rowLine(all: readonly { name: string }[], width: number) {
  const pad = Math.max(...all.map((r) => r.name.length)) + 2;
  return (r: { name: string; summary: string }) => {
    const [first, ...more] = wrap(r.summary, pad + 3, pad + 3, width);
    return [`  ${r.name.padEnd(pad)} ${first.slice(pad + 3)}`, ...more];
  };
}

/** The words only the person acts on that start with a group's words. */
const groupPersonOnly = (cli: Cli, group: string) => Object.entries(cli.personOnly).filter(([name]) => name.startsWith(`${group} `));

/**
 * A group's help (`help draft`): its summary when the tool gives it one, then each command by its whole name with what
 * it is for, under the overview's headings. An unknown command under a group sends the reader here.
 *
 * @claim "each command by its whole name with what it is for" registry/ouro/ax/help.test.mts verify:testExists(registry/ouro/ax/help.test.mts::a group's help lists its commands by whole name with what each is for, and leaves out hidden ones)
 */
function renderGroup(cli: Cli, group: string, width: number = DEFAULT_WIDTH): string {
  const commands = groupCommands(cli, group.split(" "));
  const line = rowLine(commands, width);
  const under = (effect: "private" | "others", heading: string) => {
    const some = commands.filter((c) => c.effect === effect);
    return some.length ? [heading, ...some.flatMap(line), ""] : [];
  };
  const theirsOnly = groupPersonOnly(cli, group).map(([name]) => name);
  return [
    ...wrap(`${cli.name} ${group}: ${cli.groups[group] ?? "a group of commands."}`, 2, 0, width),
    "",
    ...under("private", cli.headings.private),
    ...under("others", cli.headings.others),
    ...(theirsOnly.length ? [...wrap(`Only the person does these, never you: ${theirsOnly.join(", ")}.`, 0, 0, width), ""] : []),
    `Details: ${cli.name} help ${group} <command>`,
    "",
  ].join("\n");
}

/** A group's help as data: its name, its summary or null, its commands as `help --json` gives them, and its person-only words. */
function groupJson(cli: Cli, group: string) {
  return {
    group,
    summary: cli.groups[group] ?? null,
    commands: groupCommands(cli, group.split(" ")).map((c) => commandManifest(cli, c)),
    personOnly: groupPersonOnly(cli, group).map(([name, p]) => ({ name, reason: p.reason, how: p.how })),
  };
}

/**
 * The overview: what the tool is, the commands under "Only you see these" and "Other people see these", the words only
 * the person acts on, the footer. A heading with no commands under it is left out. A tool defined with `command` shows
 * its one command's usage and summary in place of the command list; a tool with a default command lists the default's
 * usage, arguments and flags under its heading.
 *
 * @claim "A heading with no commands under it is left out" registry/ouro/ax/help.test.mts verify:testExists(registry/ouro/ax/help.test.mts::an overview heading with no commands under it is left out)
 * @claim "the words only the person acts on" registry/ouro/ax/help.test.mts verify:testExists(registry/ouro/ax/help.test.mts::person-only words are listed in the overview and in help --json, with the reason and how the person does it)
 * @claim "shows its one command's usage and summary" registry/ouro/ax/help.test.mts verify:testExists(registry/ouro/ax/help.test.mts::a one-command tool's overview and command help name the tool and its usage, never a command word)
 * @claim "lists the default's usage, arguments and flags" registry/ouro/ax/help.test.mts verify:testExists(registry/ouro/ax/help.test.mts::a default command is listed in the overview under its own heading, with its arguments and flags, and never as a command word)
 */
function renderOverview(cli: Cli, options: OverviewOptions = {}): string {
  const width = options.width ?? DEFAULT_WIDTH;
  const footer = options.footer ?? [...wrap(`Output: --json on every command. ${cli.exits.line()} Errors: one line that says what to do instead.`, 0, 0, width), `Details: ${cli.single ? `${cli.name} --help` : `${cli.name} help <command>`}`];
  if (cli.single) {
    const cmd = cli.commands[0]!;
    const heading = cmd.effect === "others" ? `${cli.headings.others}${options.othersNote ?? ""}` : cli.headings.private;
    return [...cli.about, "", heading, ...columns(usageOf(cli, cmd), cmd.summary, width), "", ...footer, ""].join("\n");
  }
  const mine = rows(cli, "private");
  const theirs = rows(cli, "others");
  const line = rowLine([...mine, ...theirs], width);
  const theirsOnly = Object.keys(cli.personOnly);
  const person = theirsOnly.length ? [...wrap(`Only the person does these, never you: ${theirsOnly.join(", ")}. Why and where: ${cli.name} help --json.`, 0, 0, width), ""] : [];
  const def = cli.defaultCommand;
  const defaultUnder = (effect: "private" | "others") => (def && !def.hidden && def.effect === effect ? defaultLines(cli, def, width) : []);
  const needing = Object.keys(cli.switches).map((name) => ({ name, commands: listed(cli).filter((c) => c.needs === name).map((c) => c.name) })).filter((s) => s.commands.length);
  const switches = needing.length ? [...wrap(`Needs a switch only the person turns on: ${needing.map((s) => `${s.name} (${s.commands.join(", ")})`).join("; ")}. Refused while it is off.`, 0, 0, width), ""] : [];
  const kinds = Object.entries(cli.agents);
  const agents = kinds.length ? [...wrap(`Agents: ${kinds.map(([name, kind]) => `${name} ${agentKindWords(kind)}`).join("; ")}.`, 0, 0, width), ""] : [];
  const section = (heading: string, lines: string[]) => (lines.length ? [heading, ...lines, ""] : []);
  const privateLines = section(cli.headings.private, [...defaultUnder("private"), ...mine.flatMap(line)]);
  const othersLines = section(`${cli.headings.others}${options.othersNote ?? ""}`, [...defaultUnder("others"), ...theirs.flatMap(line)]);
  return [...cli.about, "", ...privateLines, ...othersLines, ...agents, ...switches, ...person, ...footer, ""].join("\n");
}

/** The default command's part of the overview: its usage and summary, then its arguments and flags with what they do. */
function defaultLines(cli: Cli, cmd: CommandDef, width: number): string[] {
  return [...columns(usageOf(cli, cmd), cmd.summary, width), ...argLines(cli, cmd, width), ...flagLines(cli, cmd, width)];
}

const COL = 34;

/**
 * `left` from column 2, `text` from column 34, wrapped.
 *
 * @claim "from column 34" registry/ouro/ax/help.ts verify:fileLine(registry/ouro/ax/help.ts, /const COL = 34;/)
 */
function columns(left: string, text: string, width: number): string[] {
  if (left.length + 4 < COL) {
    const [head, ...more] = wrap(text, COL, COL, width);
    return [`  ${left}`.padEnd(COL) + head.slice(COL), ...more];
  }
  return [...wrap(left, 4, 2, width), ...wrap(text, COL, COL, width)];
}

/** One line per flag: usage on the left, what it does on the right; the built-ins and the tool's own are left out. */
function flagLines(cli: Cli, cmd: CommandDef, width: number = DEFAULT_WIDTH): string[] {
  return Object.entries(flagsOf(cli, cmd))
    .filter(([name]) => !(name in BUILTIN_FLAGS) && (name in (cmd.flags ?? {}) || !(name in cli.globalFlags)))
    .flatMap(([name, spec]) => columns(flagUsage(name, spec), `${spec.description}${spec.default === undefined ? "" : ` (default: ${typeof spec.default === "string" ? shellWord(spec.default) : String(spec.default)})`}${spec.required ? (spec.unless === undefined ? " Required." : ` Required unless ${(typeof spec.unless === "string" ? [spec.unless] : spec.unless).map((u) => `--${u}`).join(" or ")}.`) : ""}${spec.repeat ? " Repeat it for each value." : ""}${spec.stdin ? ' "-" reads it from stdin.' : ""}`, width));
}

/** One line per argument: its usage on the left, what it is on the right. */
function argLines(cli: Cli, cmd: CommandDef, width: number = DEFAULT_WIDTH): string[] {
  return (cmd.args ?? []).flatMap((a) => columns(argUsage(a), `${a.description}${a.source ? ` "${cli.name} ${a.source}" lists them.` : ""}${a.stdin ? ' "-" reads it from stdin.' : ""}`, width));
}

/** The generated part of a command's help: its usage from the definition, its arguments and its flags. */
function definitionLines(cli: Cli, cmd: CommandDef, width: number = DEFAULT_WIDTH): string[] {
  return ["Definition", ...wrap(`${cli.name} ${usageOf(cli, cmd)}`, 4, 2, width), ...argLines(cli, cmd, width), ...flagLines(cli, cmd, width)];
}

/** The tool's own global flags (`--agent`, `--quiet`), a line apiece: the help of a command lists the ones it takes. */
function sharedFlagLines(cli: Cli, cmd: CommandDef, width: number = DEFAULT_WIDTH): string[] {
  const shared = Object.entries(cli.globalFlags).filter(([name]) => !(name in BUILTIN_FLAGS) && !(name in (cmd.flags ?? {})));
  return shared.length ? ["", "Also takes", ...shared.flatMap(([name, spec]) => columns(flagUsage(name, spec), spec.description, width))] : [];
}

/**
 * One command's whole help, from its definition alone, and under it the flags the tool gives every command.
 *
 * @claim "the flags the tool gives every command" registry/ouro/ax/help.test.mts verify:testExists(registry/ouro/ax/help.test.mts::every command's help lists the tool's global flags, so a shared flag is not learned from another command)
 */
function renderCommand(cli: Cli, cmd: CommandDef, width: number = DEFAULT_WIDTH): string {
  const lines = [
    ...(cmd.effect === "others" ? [...wrap(`${cli.headings.others}${WHY_FLAG in flagsOf(cli, cmd) ? `: record the reason with --${WHY_FLAG}` : ""}.`, 0, 0, width), ""] : []),
    ...(cmd.needs !== undefined ? [...wrap(`Needs the ${cmd.needs} switch, which only the person turns on, ${cli.switches[cmd.needs]!.how}. Refused while it is off.`, 0, 0, width), ""] : []),
    ...wrap(`${invocation(cli, cmd)}: ${cmd.summary}`, 2, 0, width),
    "",
    ...definitionLines(cli, cmd, width),
    ...sharedFlagLines(cli, cmd, width),
  ];
  if (cmd.output) lines.push("", "--json", ...wrap(cmd.output, 4, 2, width));
  if (cmd.examples?.length) lines.push("", "Examples", ...cmd.examples.map((x) => `  ${x}`));
  lines.push("", ...wrap(cli.exits.line(), 0, 0, width), "");
  return lines.join("\n");
}

interface CommandManifest {
  name: string;
  aliases: readonly string[];
  effect: "private" | "others";
  whoSees: string;
  protocol?: true;
  readOnly: boolean;
  needsWhy: boolean;
  /** Whether `--dry-run` previews it (an "others" command with a plan()). */
  dryRun: boolean;
  /** Whether a run() executes it; false for a declaration that only documents a command another path runs. */
  runs: boolean;
  summary: string;
  usage: string;
  inputSchema: JsonSchema;
  output: string | null;
  examples: readonly string[];
  hidden: boolean;
  /** The switch the person owns that this command needs on; left out otherwise. */
  needs?: string;
  /**
   * `true` on the word-less command: the one command of a tool defined with `command`, or the default command of one
   * defined with both.
   */
  single?: true;
}

/** One command as data. */
function commandManifest(cli: Cli, cmd: CommandDef): CommandManifest {
  const flags = flagsOf(cli, cmd);
  return {
    name: cmd.name,
    aliases: cmd.aliases ?? [],
    effect: cmd.effect,
    whoSees: cmd.effect === "others" ? cli.headings.others : cli.headings.private,
    readOnly: cmd.readOnly === true,
    needsWhy: flags[WHY_FLAG]?.required === true,
    dryRun: DRY_RUN_FLAG in flags && typeof cmd.plan === "function",
    runs: typeof cmd.run === "function" && cmd.loose !== true,
    summary: cmd.summary,
    usage: `${cli.name} ${usageOf(cli, cmd)}`,
    inputSchema: inputSchema(cli, cmd),
    output: cmd.output ?? null,
    examples: cmd.examples ?? [],
    hidden: cmd.hidden === true,
    ...(cmd.protocol ? { protocol: true as const } : {}),
    ...(cmd.needs !== undefined ? { needs: cmd.needs } : {}),
    ...(cmd === cli.defaultCommand ? { single: true as const } : {}),
  };
}

/**
 * The help as data: the tool, its headings, the commands, the words only the person acts on (`personOnly`: name, reason
 * and how), the exit codes, the tool's fixed voice lines (for a checker
 * that looks for them in an agent's output) and the one error shape.
 */
function helpJson(cli: Cli) {
  return {
    tool: cli.name,
    about: cli.about,
    effects: { private: cli.headings.private, others: cli.headings.others },
    commands: cli.commands.map((c) => commandManifest(cli, c)),
    switches: Object.entries(cli.switches).map(([name, s]) => ({ name, reason: s.reason, how: s.how, commands: cli.commands.filter((c) => c.needs === name).map((c) => c.name), ...(s.source !== undefined ? { source: s.source } : {}) })),
    agents: Object.entries(cli.agents).map(([name, kind]) => ({ name, kind })),
    personOnly: Object.entries(cli.personOnly).map(([name, p]) => ({ name, reason: p.reason, how: p.how, ...(p.source !== undefined ? { source: p.source } : {}) })),
    exitCodes: cli.exits.codes,
    voice: voiceLines(cli.voice),
    errorShape: { error: { code: "<slug>", exit: "<exit code>", thing: "<command or flag>", problem: "<what's wrong>", fix: "<exact code to run instead, or null>", message: "<thing>: <problem>. Fix: <fix>." } },
  };
}
