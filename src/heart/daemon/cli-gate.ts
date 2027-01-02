import { emitNervesEvent } from "../../nerves/runtime"
import { mayHoldVaultSecret } from "./cli-arg-redaction"
import { messageSenderError, usage } from "./cli-parse"
import { CLI_COMMANDS, type CliCommandDeclaration } from "./cli-manifest"

// The flag and argument gate in front of the legacy dispatcher, in the Ouro AX kit's terms: an unknown flag is
// refused with the nearest real one, a command that reaches other people needs --why, and --dry-run says who
// will see it without doing it. The commands still do their own work.

const GLOBAL_FLAGS = ["--json", "--help", "--why", "--why-file", "--agent"];
const GLOBAL_VALUE_FLAGS = ["--why", "--why-file", "--agent"];

// Every flag the CLI's parser and dispatcher read: the literals in cli-parse.ts, cli-exec.ts, cli-help.ts and
// cli-defaults.ts. cli-gate-flags.test.ts fails when a literal is added or removed, so the gate never refuses a flag
// the CLI reads.
export const PARSER_FLAGS: readonly string[] = [
  "--account", "--account-sid", "--action", "--admission", "--agent", "--alert-file", "--all", "--allow-send", "--answers", "--api-key",
  "--api-key-file", "--app-id", "--apply", "--args", "--await", "--backup", "--base-url", "--binding", "--bundle", "--cadence", "--cancelled", "--card-url",
  "--category", "--change-key", "--channel", "--clone", "--clone-path", "--commit", "--component", "--context", "--cooldown-minutes", "--copy-for-v2", "--copy-key-to",
  "--credential-item", "--delegated", "--deployment", "--desk", "--did", "--dry-run", "--email", "--endpoint",
  "--event", "--event-type", "--evidence", "--exit-code", "--expires", "--external-id", "--facing",
  "--fix", "--fixture", "--follow", "--force", "--foreground", "--format", "--friend", "--friend-id", "--from", "--from-escrow", "--full",
  "--gateway", "--generate-unlock-secret", "--github-token", "--habit", "--help", "--home", "--host",
  "--host-stall-observed", "--human", "--id", "--identity-file", "--identity-id", "--plaintext-key-dir", "--idle-silence-ms", "--ids", "--init", "--initiative",
  "--input-file", "--into", "--item", "--json", "--keep-off-keychain", "--keep-versions", "--key", "--keychain-service", "--keys-dir", "--lane", "--last",
  "--latest", "--legacy", "--legacy-root", "--level", "--limit", "--live", "--manifest", "--max-duration-ms",
  "--max-old-space-size", "--may-write", "--message-guid", "--migration-path", "--min-mem-available-mb", "--mode", "--model", "--move-key-file", "--name", "--replace-lost-key",
  "--native", "--new", "--no-chat", "--no-repair", "--no-send", "--no-wake", "--note",
  "--notify-session", "--number", "--oauth-token", "--observe-only", "--occasion", "--oom-score-adj", "--operation-id", "--out",
  "--output", "--output-file", "--owner-alone", "--owner-name", "--participants", "--path",
  "--payload", "--persist", "--port", "--pr", "--prefix", "--print", "--priority", "--process", "--profile", "--provider",
  "--public-field", "--public-url", "--question", "--realtime-model", "--reason", "--replay-output", "--repo-path", "--report",
  "--report-title", "--request-id", "--require-sense", "--reserve-mb", "--role", "--root", "--rotate-missing-mail-keys",
  "--run-id", "--save-from", "--scope", "--secret-field", "--secret-file", "--secret-stdin", "--server", "--server-url", "--session", "--setup-token",
  "--silent-consent", "--since", "--socket", "--source", "--speech-model", "--state", "--status", "--stopped-there", "--store", "--strict", "--summary",
  "--surface", "--switch", "--task", "--template", "--tenant", "--test", "--text", "--title", "--to", "--tool", "--topic", "--track", "--trigger",
  "--trust", "--trust-gateway", "--ttl-minutes", "--type", "--uid", "--unattended", "--upstream", "--use", "--username",
  "--v1", "--value", "--value-file", "--verify", "--version", "--voice", "--web", "--website", "--which", "--why", "--workbench-mcp", "--worker-idle-minutes", "--yes"
];

/** The error codes the gate raises, as the commands' Ouro AX cards name them. */
export type GateRefusal = "unknown-flag" | "extra-words" | "needs-why" | "needs-approval" | "usage";

export type GateResult =
  | { kind: "pass"; args: string[] }
  | { kind: "refuse"; code: GateRefusal; message: string }
  | { kind: "preview"; text: string }
  | { kind: "help"; text: string };

interface CommandShape {
  declaration: CliCommandDeclaration;
  words: string[];
  flags: Map<string, boolean>;
  positionals: number;
}

function usageLinesFor(name: string): string[] {
  const words = name.split(" ");
  const last = words[words.length - 1]!;
  const head = words.slice(0, -1).map((word) => `${word} `).join("");
  return usage()
    .split("\n")
    .filter((line) => {
      if (!line.startsWith(`  ouro ${head}`)) return false;
      const word = line.slice(`  ouro ${head}`.length).split(/[\s[<(]/)[0]!;
      return word.split("|").includes(last);
    });
}

function shapeOf(declaration: CliCommandDeclaration): CommandShape {
  const flags = new Map<string, boolean>();
  let positionals = 0;
  // An ouro-v2 command passes on only its own flags, so `approvals` doesn't take those of `approvals decide`.
  const longer = declaration.v2 ? CLI_COMMANDS.filter(({ name }) => name.startsWith(`${declaration.name} `)) : [];
  for (const line of usageLinesFor(declaration.name)) {
    if (longer.some(({ name }) => line.startsWith(`  ouro ${name} `))) continue;
    for (const match of line.matchAll(/(?<![\w-])(--[a-z][\w-]*)( <[^>]+>)?/g)) flags.set(match[1]!, Boolean(match[2]));
    const bare = line.replace(/\[[^\]]*\]/g, " ").replace(/(?<![\w-])--[a-z][\w-]*( <[^>]+>)?/g, " ");
    const after = bare.split(/\s+/).filter((token) => token.startsWith("<") && !token.includes("|"));
    positionals = Math.max(positionals, after.length);
  }
  return { declaration, words: declaration.name.split(" "), flags, positionals };
}

const SHAPES = CLI_COMMANDS.map(shapeOf);

function nearestFlag(flag: string, known: string[]): string | null {
  const ranked = known
    .map((name) => ({ name, distance: editDistance(flag, name) }))
    .filter((candidate) => candidate.distance <= 2)
    .sort((a, b) => a.distance - b.distance);
  return ranked.length > 0 ? ranked[0]!.name : null;
}

function editDistance(a: string, b: string): number {
  let row = Array.from({ length: b.length + 1 }, (_, index) => index);
  for (let i = 1; i <= a.length; i++) {
    const next = [i];
    for (let j = 1; j <= b.length; j++) {
      next[j] = Math.min(row[j]! + 1, next[j - 1]! + 1, row[j - 1]! + (a[i - 1] === b[j - 1] ? 0 : 1));
    }
    row = next;
  }
  return row[b.length]!;
}

/**
 * Where a command line's words sit: every token that isn't a flag, skipping the value after a global flag such as
 * --agent. Parsers strip those flags wherever they appear, so `a2a --agent x message` names `a2a message`.
 */
export function commandWordIndexes(args: readonly string[]): number[] {
  const indexes: number[] = [];
  for (let index = 0; index < args.length; index++) {
    const token = args[index]!;
    if (GLOBAL_VALUE_FLAGS.includes(token)) index++;
    else if (!token.startsWith("-")) indexes.push(index);
  }
  return indexes;
}

/** The words of a command line, without its flags and global flag values (see commandWordIndexes). */
export function commandWords(args: readonly string[]): string[] {
  return commandWordIndexes(args).map((index) => args[index]!);
}

function matchCommand(args: string[]): { shape: CommandShape; rest: string[] } | null {
  const indexes = commandWordIndexes(args);
  const words = indexes.map((index) => args[index]);
  const found = SHAPES.filter((shape) => shape.words.every((word, index) => words[index] === word)).sort(
    (a, b) => b.words.length - a.words.length,
  );
  if (found.length === 0) return null;
  const shape = found[0]!;
  const matched = new Set(indexes.slice(0, shape.words.length));
  return { shape, rest: args.filter((_, index) => !matched.has(index)) };
}

function refuse(name: string, code: GateRefusal, message: string): GateResult {
  emitNervesEvent({
    level: "warn",
    component: "daemon",
    event: "daemon.cli_flag_gate_refused",
    message: "the flag gate refused a command",
    meta: { command: name, code },
  });
  return { kind: "refuse", code, message };
}

function refuseFlag(name: string, flag: string, known: string[], hide = false): GateResult {
  // The value may be a secret typed after a misspelt flag, so the refusal leaves it out.
  const [bare, ...value] = flag.split("=");
  const shown = value.length ? `${bare}=…` : flag;
  const suggestion = nearestFlag(bare!, known);
  if (hide) {
    const safeFix = suggestion ? `use ${suggestion}` : `\`ouro ${name} --help\` lists its flags`;
    return refuse(name, "unknown-flag", `Unknown flag for "ouro ${name}", not shown here in case it holds a secret. Fix: ${safeFix}.`);
  }
  const fix = suggestion ? `use ${suggestion}` : `drop ${shown}; \`ouro ${name} --help\` lists its flags`;
  return refuse(name, "unknown-flag", `Unknown flag ${shown} for "ouro ${name}". Fix: ${fix}.`);
}

/**
 * A misspelt flag is refused here, before ouro looks for an agent. ouro-v2 reads everything else about the line as it
 * was typed, `--flag=value` included.
 */
function refuseUnknownV2Flag(name: string, rest: string[], flags: Map<string, boolean>): GateResult | null {
  const known = [...new Set(["--agent", "--bundle", "--json", "--help", ...flags.keys()])];
  for (const token of rest) {
    const flag = token.split("=")[0]!;
    if (!flag.startsWith("--") || known.includes(flag)) continue;
    const longer = SHAPES.find((shape) => shape.declaration.name.startsWith(`${name} `) && shape.flags.has(flag));
    return longer
      ? refuse(name, "unknown-flag", `Unknown flag ${flag} for "ouro ${name}". Fix: run \`ouro ${longer.declaration.name}\`, which takes it.`)
      : refuseFlag(name, flag, known);
  }
  return null;
}

/** Checks a command line against its declaration; a pass returns the words the legacy dispatcher should read. */
export function gateCommandArgs(args: string[]): GateResult {
  const match = matchCommand(args);
  if (!match) return { kind: "pass", args };
  const { shape, rest } = match;
  const { declaration, flags } = shape;
  const name = declaration.name;
  const others = declaration.effect === "others";
  if (declaration.v2) {
    const refused = refuseUnknownV2Flag(name, rest, flags);
    if (refused || !others) return refused ?? { kind: "pass", args };
  }
  const known = [...new Set([...PARSER_FLAGS, ...GLOBAL_FLAGS, ...flags.keys()])];

  if (others && rest.includes("--help")) {
    const text = [
      "Usage:",
      ...usageLinesFor(name),
      "",
      declaration.summary,
      "",
      "Flags:",
      '  --why "<who asked you, and what they said>"   Needed: other people will see this.',
      "  --dry-run                                   Say who will see it, and do nothing.",
    ].join("\n");
    return { kind: "help", text };
  }

  for (const token of declaration.v2 ? [] : rest) {
    if (!token.startsWith("--")) continue;
    if (token.startsWith("--secret-stdin=") || (token === "--secret-stdin" && name !== "vault item set")) {
      return refuse(name, "unknown-flag", "Use --secret-stdin only with ouro vault item set. Pipe the value instead of passing it as an argument.");
    }
    // ouro-v2 takes these of doctor's joined to their value too.
    if (name === "doctor" && /^--(?:sense|tell|in-hand|owner|until|on)=/.test(token)) continue;
    if (known.includes(token) || (others && whyFlag(token))) continue;
    // A read takes no secret, so it names the flag unless one on the line looks like a secret's. A word after a
    // group, as in `vault itme set`, is a misspelt command that may well write.
    const group = CLI_COMMANDS.some((command) => command.name.startsWith(`${name} `));
    const reads = declaration.readOnly && !(group && commandWords(rest).length > 0);
    return refuseFlag(name, token, known, mayHoldVaultSecret(reads ? rest : args));
  }

  if (others) {
    const valued = new Set([...GLOBAL_VALUE_FLAGS, "--bundle", ...[...flags].filter(([, takes]) => takes).map(([flag]) => flag)]);
    let extra = 0;
    for (let index = 0; index < rest.length; index++) {
      const token = rest[index]!;
      if (token.startsWith("-")) {
        if (valued.has(token)) index++;
        continue;
      }
      extra++;
    }
    if (shape.positionals === 0 && extra > 0) {
      return refuse(
        name,
        "extra-words",
        `"ouro ${name}" takes no words after its command. Fix: run \`ouro ${name} --help\` and drop the extra words.`,
      );
    }
    if (!givesReason(rest)) {
      return refuse(
        name,
        "needs-why",
        `ouro ${name} needs --why: other people will see this, so say who asked you and what they said. Fix: add --why "<who asked you, and what they said>" to the command.`,
      );
    }
    const senderError = name === "msg" && messageSenderError(rest);
    if (senderError) return refuse(name, "usage", senderError);
    const missing = name === "approvals decide" ? ["--checkpoint", "--digest"].filter((flag) => !rest.some((token) => token.split("=")[0] === flag)) : [];
    if (rest.includes("--dry-run")) {
      const json = rest.includes("--json");
      const again = missing.length > 0
        ? `As typed it would be refused: it needs ${missing.join(" and ")}, which \`ouro approvals\` shows.`
        : "Run it again without --dry-run to do it.";
      const text = json
        ? JSON.stringify({ state: "preview", command: name, effect: declaration.effect, dryRun: true, summary: declaration.summary, ...(missing.length > 0 ? { missing } : {}) })
        : `Would ${declaration.summary.replace(/\.$/, "").toLowerCase()}. Other people will see this when it runs; nothing was sent or changed. ${again}`;
      return { kind: "preview", text };
    }
    if (missing.length > 0) {
      // ouro-v2 lists approvals when neither is given, which would look like a decision made.
      return refuse(name, "needs-approval", `"ouro ${name}" needs --checkpoint and --digest; nothing was decided. Fix: run \`ouro approvals\`, which shows both for each waiting approval.`);
    }
  }

  return { kind: "pass", args: dispatcherArgs(args, name) };
}

const whyFlag = (token: string): boolean => /^--why(-file)?(=|$)/.test(token);

/** The reason as its own word after `--why`, or null when the line has none there: a flag that comes next is the command's own. */
const wordAfterWhy = (args: readonly string[], index: number): string | null => {
  const next = args[index + 1];
  return args[index]!.includes("=") || next === undefined || /^-\S/.test(next) ? null : next;
};

function givesReason(args: readonly string[]): boolean {
  const flags = args.flatMap((token, index) => (whyFlag(token) ? [index] : []));
  return flags.length > 0 && flags.every((index) => (wordAfterWhy(args, index) ?? args[index]!.split("=").slice(1).join("=")).trim() !== "");
}

function dispatcherArgs(args: string[], name: string): string[] {
  const out: string[] = [];
  const reasons: string[] = [];
  for (let index = 0; index < args.length; index++) {
    const token = args[index]!;
    if (whyFlag(token)) {
      const value = wordAfterWhy(args, index);
      if (name === "msg" && !token.startsWith("--why-file")) reasons.push(value === null ? token : `--why=${value}`);
      if (value !== null) index++;
      continue;
    }
    out.push(token);
  }
  // --why can precede the command. Keep it one argument even when its text looks like a flag.
  if (reasons.length) out.splice(commandWordIndexes(out)[0]! + 1, 0, ...reasons);
  return out;
}
