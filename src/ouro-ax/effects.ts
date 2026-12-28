export { AGENT_KINDS, agentKindWords, audienceLines, DEFAULT_HEADINGS, DRY_RUN_FLAG, effectAnnotations, isGateSource, namesLine, ONLY_YOU, privateResult, WHY_FLAG, WHY_PLACEHOLDER, whyIn };
export type { AgentKind, Audience, Effect, EffectHeadings };

// The export list comes first because the shadcn CLI drops comments before a file's
// first statement, which would take the JSDoc below with it.

/**
 * Effect classes: a command either touches only the person's own space ("private") or reaches other people
 * ("others"). Help groups commands under those headings, an "others" command takes `--why`, a reason its
 * receipt keeps, and previews its audience, and its result says who can see it. `readOnly` marks reads, which change nothing.
 */
type Effect = "private" | "others";

interface EffectHeadings {
  private: string;
  others: string;
}

const DEFAULT_HEADINGS: EffectHeadings = Object.freeze({ private: "Only you see these", others: "Other people see these" });

/** Who can see an effect, in words a person reads: `{ only: true, who: "only you" }` or the people of a conversation. */
interface Audience {
  only: boolean;
  who: string;
}

const ONLY_YOU: Audience = Object.freeze({ only: true, who: "only you" });

/** The flag an "others" command takes to record its reason. */
const WHY_FLAG = "why";
const WHY_PLACEHOLDER = "<reason and requester, if any>";

/** The reason a call gave, for its receipt, or null when it is blank or left out. */
const whyIn = (input: Readonly<Record<string, unknown>>): string | null => {
  const why = input[WHY_FLAG];
  return typeof why === "string" && why.trim() ? why : null;
};

/** The flag that previews an "others" command's effect and audience without acting. */
const DRY_RUN_FLAG = "dry-run";

/**
 * What kind of agent acts: `as-person` works as the person, so others see the person's name (with a label at most);
 * `own-identity` is a colleague with its own account, so others see it as itself. A tool declares its agents' kinds with
 * `defineCli({ agents })`, and a receipt says which one acted.
 */
const AGENT_KINDS = Object.freeze(["as-person", "own-identity"] as const);
type AgentKind = (typeof AGENT_KINDS)[number];

/** A kind in words a person reads: "works as the person" or "has its own identity". */
function agentKindWords(kind: AgentKind): string {
  return kind === "as-person" ? "works as the person" : "has its own identity";
}

/** MCP tool annotations for an effect, as [the MCP specification](https://modelcontextprotocol.io/specification/2025-06-18/server/tools) defines them. */
function effectAnnotations(effect: Effect, readOnly: boolean): { readOnlyHint: boolean; destructiveHint: boolean; openWorldHint: boolean } {
  return { readOnlyHint: readOnly, destructiveHint: effect === "others", openWorldHint: effect === "others" };
}

/**
 * "Jo Park", "Jo Park and Ana Ruiz", "Jo Park, Ana Ruiz and 3 others".
 *
 * @claim "Ana Ruiz and 3 others" registry/ouro/ax/effects.test.mts verify:testExists(registry/ouro/ax/effects.test.mts::names read as a person would say them)
 */
function namesLine(names: readonly string[], max: number = 2): string {
  if (names.length === 0) return "nobody";
  if (names.length <= max) return names.length === 1 ? names[0]! : `${names.slice(0, -1).join(", ")} and ${names.at(-1)!}`;
  const more = names.length - max;
  return `${names.slice(0, max).join(", ")} and ${more} other${more === 1 ? "" : "s"}`;
}

/**
 * The audience preview an "others" action prints before it runs, and the line its result states.
 * @example audienceLines({ doing: "Sending", done: "Sent", where: '"Design sync"', as: "the person", who: ["Jo Park", "Ana Ruiz"] })
 */
function audienceLines(a: { doing: string; done: string; where: string; as: string; who: readonly string[] | "everyone" }): { preview: string; result: string } {
  const who = a.who === "everyone" ? `Everyone in ${a.where}` : namesLine(a.who);
  return {
    preview: `${a.doing} to ${a.where} as ${a.as}. ${who} will see it.`,
    result: `${a.done} to ${a.where} as ${a.as}. ${who} can see it.`,
  };
}

/**
 * Whether a gate's `source` links to whose decision it is: one HTTPS address of a specific page (a decision record, an
 * issue, a provider's policy), not a bare host and not a sentence.
 *
 * @example isGateSource("https://github.com/acme/call/issues/12") // true
 * @claim "not a bare host and not a sentence" registry/ouro/ax/cli.test.mts verify:testExists(registry/ouro/ax/cli.test.mts::a gate's source is one https link to a page, and defineCli refuses anything else with the fix)
 */
function isGateSource(value: unknown): value is string {
  if (typeof value !== "string" || !value.startsWith("https://") || /\s/.test(value)) return false;
  const url = URL.parse(value);
  return url !== null && !url.username && !url.password && (url.pathname !== "/" || url.hash !== "");
}

/** The result line of a private action: what changed, and that nobody else saw it. */
function privateResult(what: string): string {
  return `${what.replace(/[.\s]+$/, "")}. Only you see it; nothing was sent.`;
}
